use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use tokio_util::sync::CancellationToken;

use super::Finish;
use crate::download::{EarlierMerge, db_path, mark_merged};
use crate::interrupt::Interrupt;
use crate::log::spawn_blocking;
use crate::mux::{self, MuxExit};
use crate::output::remove_stream_files;
use crate::util::{
    apply_mode, format_size, off_thread, seconds_to_duration_and_time_str, try_delete_all, write_atomic,
};
use crate::{log_debug, log_error, log_general, log_warn};

/// Copies a small file whole or not at all: a retry reuses any file it
/// finds, and a cut-off image would break its mux.
async fn keep_copy(from: &Path, to: &Path, mode: u32) -> io::Result<()> {
    let data = tokio::fs::read(from).await?;
    let to = to.to_path_buf();
    spawn_blocking(move || write_atomic(&to, &data, mode)).await.map_err(io::Error::other)?
}

/// Smallest plausible size of a muxed file, in percent of the media in its
/// inputs.
const MIN_OUTPUT_PERCENT: u64 = 80;
/// Audio and video end at slightly different fragments in a complete recording
/// too.
const EXPECTED_FRAGMENT_DIFFERENCE: u64 = 2;
/// Headers of one fragment, which muxing drops. Measured at up to 1.9 KB for
/// 30 fps: a sixth of a 144p stream of a still picture. 60 fps needs more.
const FRAGMENT_HEADERS: u64 = 4096;

/// Whether `output` is too small to hold the `fragments` in `inputs`: ffmpeg
/// stops at data it can't read, yet exits with 0 and says nothing.
pub(super) async fn cut_short(output: &Path, inputs: Vec<PathBuf>, fragments: u64) -> bool {
    let checked_output = output.to_path_buf();
    let sizes = spawn_blocking(move || {
        let size = |path: &PathBuf| fs::metadata(path).map_or(0, |metadata| metadata.len());
        (size(&checked_output), inputs.iter().map(size).sum::<u64>())
    });
    let (written, downloaded) = match sizes.await {
        Ok(sizes) => sizes,
        Err(error) => {
            log_error!("Checking the size of {} stopped unexpectedly: {error}", output.display());
            return true;
        }
    };
    let media = downloaded.saturating_sub(fragments.saturating_mul(FRAGMENT_HEADERS));
    let cut = written.saturating_mul(100) < media.saturating_mul(MIN_OUTPUT_PERCENT);
    if cut {
        log_error!(
            "{} has only {} of the {} downloaded, so part of the stream is probably missing from it.",
            output.display(),
            format_size(written),
            format_size(downloaded)
        );
    }
    cut
}

impl Finish<'_> {
    /// Returns the exit code.
    pub async fn finish(&mut self) -> i32 {
        if self.total_frags() == 0 {
            log_error!("No fragments were downloaded.");
            self.discard_empty().await;
            return 1;
        }
        if self.recovered_nothing && self.earlier_output_exists() {
            log_error!("No missing fragment was recovered; the earlier output is unchanged.");
            self.pending_exports.clear();
            if self.keep_for_retry.is_some() {
                self.cleanup_or_keep(true).await;
            } else {
                // The earlier run merged: files outside our temp dir are outputs.
                self.remove_temp_dir(true).await;
                self.delete_state_files().await;
            }
            return 1;
        }
        let Some(exported) = self.export_pending().await else {
            return self.on_storage_error(true).await;
        };
        if let Some(interrupt) = self.fresh_interrupt() {
            // The databases stay for the resume, which exports again.
            try_delete_all(exported).await;
            log_warn!("Interrupted before merging. {}", self.files_left());
            return interrupt.cancel_code();
        }
        let options = self.opts;
        log_general!("Download Finished");

        if let (Some(audio), Some(value)) = (self.audio_frags, self.video_frags)
            && audio.abs_diff(value) > EXPECTED_FRAGMENT_DIFFERENCE
        {
            log_warn!("Mismatched number of video ({value}) and audio ({audio}) fragments.");
            log_warn!("The files should still be mergeable but data might be missing.");
        }

        let moves_ok = self.move_all(&exported).await;
        self.saved = moves_ok;
        if self.keep_for_retry.is_none() && moves_ok {
            self.delete_state_files().await;
            // Nothing reads the databases again, so they don't hold disk
            // space next to the exported data and ffmpeg's output.
            if !exported.is_empty() {
                let ts = self.ts_in_temp();
                off_thread(move || remove_stream_files(&ts, &["sqlite", "sqlite-wal", "sqlite-shm"], &[])).await;
            }
        }
        // A retry run reuses it: the thumbnail URL often 404s once the stream
        // is private. That includes the run for another kept stream. After a
        // failed move it's still in place.
        if (self.keep_for_retry.is_some() || self.keep_other_streams)
            && let Some(thumbnail) = &self.thumbnail
            && !thumbnail.temp.exists()
            && let Err(error) = keep_copy(&thumbnail.dest, &thumbnail.temp, options.file_mode).await
        {
            log_debug!("Could not keep the thumbnail for a retry: {error}");
        }

        let mut to_delete = vec![self.mux_file.dest.clone()];
        if !options.keep_ts_files {
            to_delete.extend(self.audio_ts.iter().chain(&self.video_ts).map(|moved| moved.dest.clone()));
        }
        if !options.write_thumbnail {
            to_delete.extend(self.thumbnail.iter().map(|moved| moved.dest.clone()));
        }

        if options.write_mux_file {
            if moves_ok {
                self.mark_merged().await;
            }
            self.cleanup_or_keep(moves_ok).await;
            return if moves_ok { self.fresh_interrupt().map_or(0, Interrupt::cancel_code) } else { 1 };
        }
        // Also one that stopped a move to another drive.
        if let Some(interrupt) = self.fresh_interrupt() {
            if moves_ok {
                log_warn!(
                    "Interrupted before muxing. The ffmpeg command was written to {}",
                    self.mux_file.dest.display()
                );
            } else {
                log_warn!("Interrupted while moving files to {}.", self.plan.final_dir.display());
            }
            self.cleanup_or_keep(moves_ok).await;
            return interrupt.cancel_code();
        }
        if !moves_ok {
            log_error!("Not muxing because moving downloaded files failed.");
            self.cleanup_or_keep(false).await;
            return 1;
        }

        if !mux::program_exists(&options.ffmpeg_path) {
            log_error!(
                "{} not found. Please install ffmpeg or provide a location using --ffmpeg-path",
                options.ffmpeg_path
            );
            self.cleanup_or_keep(moves_ok).await;
            return 1;
        }

        let (mux, audio_mux) = (&self.mux, self.audio_mux.as_ref());
        // When merging after a user Ctrl-C, the shared token is already
        // cancelled; only cancel muxing on a fresh signal.
        let mux_cancel = match self.interrupt {
            Some(interrupt) if !self.merge_confirmed => interrupt.child_token(),
            _ => CancellationToken::new(),
        };
        let cancel_code = || self.interrupt.map_or(2, Interrupt::cancel_code);

        log_general!("Muxing final file...");
        let (exit, part) = self.mux_to_part(mux, &mux_cancel).await;
        let mut code = match exit {
            MuxExit::Cancelled => {
                log_warn!(
                    "Muxing interrupted; keeping .ts files. The ffmpeg command was written to {}",
                    self.mux_file.dest.display()
                );
                self.cleanup_or_keep(moves_ok).await;
                return cancel_code();
            }
            MuxExit::Code(code) => code,
        };
        if code == 0 && !self.name_output(part, &mux.output).await {
            code = 1;
        } else if code == 0 {
            // ffmpeg creates the final files with the default mode, so apply
            // --file-permissions afterwards. Go never did.
            apply_mode(&mux.output, options.file_mode);
            log_general!("Final file: {}", mux.output.display());
            let inputs = self.audio_ts.iter().chain(&self.video_ts).map(|moved| moved.dest.clone()).collect();
            if cut_short(&mux.output, inputs, self.total_frags()).await {
                code = 1;
            } else {
                self.log_summary(&mux.output).await;
            }
        } else {
            log_error!("ffmpeg returned code {code}. Something must have gone wrong with ffmpeg.");
        }
        let mut audio_code = 0;
        // -1: ffmpeg couldn't be started, so it wouldn't start for the audio
        // file either.
        if let Some(audio_mux) = audio_mux.filter(|_| code != -1) {
            log_general!("Creating separate audio file...");
            let (exit, part) = self.mux_to_part(audio_mux, &mux_cancel).await;
            audio_code = match exit {
                MuxExit::Cancelled => {
                    log_warn!(
                        "Muxing interrupted; keeping .ts files. The ffmpeg command was written to {}",
                        self.mux_file.dest.display()
                    );
                    self.write_mux_file(&self.mux_file.dest, (code != 0).then_some(mux), Some(audio_mux)).await;
                    self.cleanup_or_keep(moves_ok).await;
                    return cancel_code();
                }
                MuxExit::Code(audio_code) => audio_code,
            };
            if audio_code == 0 && !self.name_output(part, &audio_mux.output).await {
                audio_code = 1;
            } else if audio_code == 0 {
                apply_mode(&audio_mux.output, options.file_mode);
                log_general!("Final audio file: {}", audio_mux.output.display());
                let inputs = self.audio_ts.iter().map(|moved| moved.dest.clone()).collect();
                if cut_short(&audio_mux.output, inputs, self.audio_frags.unwrap_or(0)).await {
                    audio_code = 1;
                }
            } else {
                log_error!("ffmpeg returned code {audio_code} for the separate audio file.");
            }
        }
        if code != 0 || audio_code != 0 {
            log_error!("The .ts files will not be deleted in case the final file is broken.");
            // Only the commands still to run, so rerunning one doesn't
            // fail on a file that was created.
            let failed_audio = audio_mux.filter(|_| audio_code != 0 || code == -1);
            if audio_mux.is_some() && (code == 0 || audio_code == 0) {
                self.write_mux_file(&self.mux_file.dest, (code != 0).then_some(mux), failed_audio).await;
            }
            log_error!("The ffmpeg command(s) were written to {}", self.mux_file.dest.display());
        }

        self.cleanup_or_keep(moves_ok).await;
        if code != 0 {
            return code;
        }
        if audio_code != 0 {
            return audio_code;
        }
        // Only after muxing: a retry that recovers nothing skips muxing, so
        // its earlier output must exist.
        self.mark_merged().await;
        try_delete_all(to_delete).await;
        0
    }

    /// Gives a complete mux its final name; false if that failed.
    async fn name_output(&self, part: PathBuf, output: &Path) -> bool {
        // ffmpeg, which wrote to this name directly in Go, doesn't replace a
        // file, but a move does.
        let free = !output.exists();
        if free && self.move_files(vec![(part.clone(), output.to_path_buf())]).await {
            return true;
        }
        let reason = if free { "it couldn't be renamed" } else { "a file of that name appeared meanwhile" };
        log_error!("{} stays under this name instead of {}: {reason}.", part.display(), output.display());
        false
    }

    /// Go left the user to find gaps in the lines above, which can be hours of
    /// output ago.
    async fn log_summary(&self, output: &Path) {
        let size = tokio::fs::metadata(output).await.map_or(0, |metadata| metadata.len());
        let fragments = self.video_frags.max(self.audio_frags).unwrap_or(0);
        let length = seconds_to_duration_and_time_str(fragments.saturating_mul(self.target_duration.into()));
        let gaps = match (self.missing.video, self.missing.audio) {
            (0, 0) => "no fragments missing".into(),
            (video, audio) => format!("{video} video and {audio} audio fragment(s) missing"),
        };
        log_general!("Recorded about {length}, {}, {gaps}.", format_size(size));
    }

    /// Whether what an earlier merge made is still there. If it was moved or
    /// deleted, or this run's options name other files, merging again
    /// recreates it.
    fn earlier_output_exists(&self) -> bool {
        let number = match &self.earlier_name {
            Some(name) => self.plan.number_of(name),
            None => Some(0),
        };
        let Some(number) = number else { return false };
        let exists = |path: &Path| self.plan.numbered(path, number).exists();
        if self.opts.write_mux_file {
            return exists(&self.mux_file.dest);
        }
        exists(&self.mux.output) && self.audio_mux.as_ref().is_none_or(|audio_mux| exists(&audio_mux.output))
    }

    /// A Ctrl-C or termination signal that came after the download ended,
    /// not one whose merge the user already chose.
    fn fresh_interrupt(&self) -> Option<&Interrupt> {
        self.interrupt.filter(|interrupt| interrupt.is_set() && !self.merge_confirmed)
    }

    async fn mark_merged(&self) {
        if self.keep_for_retry.is_none() {
            return;
        }
        let streams = [(&self.audio_ts, self.audio_frags), (&self.video_ts, self.video_frags)];
        let databases: Vec<(PathBuf, u64)> = streams
            .into_iter()
            .filter_map(|(moved, fragments)| Some((db_path(&moved.as_ref()?.temp), fragments?)))
            .collect();
        let name = self.mux.output.file_stem().map(|name| name.to_string_lossy().into_owned());
        let marked = spawn_blocking(move || {
            for (database, fragments) in databases {
                let merge = EarlierMerge { fragments, name: name.clone() };
                if let Err(error) = mark_merged(&database, &merge) {
                    log_debug!("Could not record the merge in {}: {error}", database.display());
                }
            }
        })
        .await;
        if let Err(error) = marked {
            log_debug!("Could not record the merge: {error}");
        }
    }
}
