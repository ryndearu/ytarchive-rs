//! The normal end of a download: moving files into place and muxing.

use std::io;
use std::path::Path;

use tokio::task::spawn_blocking;
use tokio_util::sync::CancellationToken;

use super::Finish;
use crate::download::{db_path, mark_merged};
use crate::interrupt::Interrupt;
use crate::mux::{self, MuxCommand, MuxExit};
use crate::util::{apply_mode, try_delete, write_atomic, write_file_with_mode};
use crate::{log_debug, log_error, log_general, log_warn};

/// Copies a small file whole or not at all: a retry reuses any file it
/// finds, and a cut-off image would break its mux.
async fn keep_copy(from: &Path, to: &Path, mode: u32) -> io::Result<()> {
    let data = tokio::fs::read(from).await?;
    let to = to.to_path_buf();
    spawn_blocking(move || write_atomic(&to, &data, mode)).await.map_err(io::Error::other)?
}

impl Finish<'_> {
    /// Moves files into place and muxes. Returns the exit code.
    pub async fn finish(&mut self) -> i32 {
        if self.total_frags() == 0 {
            log_error!("No fragments were downloaded.");
            self.discard_empty();
            return 1;
        }
        if self.recovered_nothing && self.earlier_output_exists() {
            log_error!("No missing fragment was recovered; the earlier output is unchanged.");
            self.pending_exports.clear();
            if self.retry_until().is_some() {
                self.cleanup_or_keep(true);
            } else {
                // The earlier run merged: files outside our temp dir are outputs.
                self.remove_temp_dir(true);
                self.delete_state_files();
            }
            return 1;
        }
        let Some(exported) = self.export_pending().await else {
            return self.on_storage_error(true);
        };
        if let Some(interrupt) = self.fresh_interrupt() {
            // The databases stay for the resume, which exports again.
            for path in &exported {
                try_delete(path);
            }
            log_warn!("Interrupted before merging. {}", self.files_left());
            return interrupt.cancel_code();
        }
        let options = self.opts;
        log_general!("Download Finished");

        if let (Some(audio), Some(value)) = (self.audio_frags, self.video_frags)
            && audio != value
        {
            log_warn!("Mismatched number of video ({value}) and audio ({audio}) fragments.");
            log_warn!("The files should still be mergeable but data might be missing.");
        }

        let mux_file = Some(self.mux_file.clone());
        let moves_ok =
            self.move_all(&[&self.audio_ts, &self.video_ts, &self.thumbnail, &self.description, &mux_file]).await;
        self.saved = moves_ok;
        if self.retry_until().is_none() && moves_ok {
            self.delete_state_files();
        }
        // A retry run reuses it: the thumbnail URL often 404s once the stream
        // is private. That includes the run for another kept stream. A
        // thumbnail whose move failed is still in place, and its destination
        // may be partial.
        if (self.retry_until().is_some() || self.keep_other_streams)
            && let Some(thumbnail) = &self.thumbnail
            && !thumbnail.temp.exists()
            && let Err(error) = keep_copy(&thumbnail.dest, &thumbnail.temp, options.file_mode).await
        {
            log_debug!("Could not keep the thumbnail for a retry: {error}");
        }

        // Go kept the output name it chose before the download started.
        let mux = self.mux.with_unused_output();
        let audio_mux = self.audio_mux.as_ref().map(MuxCommand::with_unused_output);
        let output_changed = mux.output != self.mux.output
            || audio_mux.as_ref().zip(self.audio_mux.as_ref()).is_some_and(|(next, prev)| next.output != prev.output);
        if output_changed {
            let command = mux::mux_file_contents(&options.ffmpeg_path, &mux, audio_mux.as_ref());
            if let Err(error) = write_file_with_mode(&self.mux_file.dest, command.as_bytes(), options.file_mode).await {
                log_warn!("Failed to update the mux file: {error}");
            }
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
            self.cleanup_or_keep(moves_ok);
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
                log_warn!(
                    "Interrupted while moving files to {}; the rest were left in {}.",
                    self.plan.final_dir.display(),
                    self.plan.temp_dir.display()
                );
            }
            self.cleanup_or_keep(moves_ok);
            return interrupt.cancel_code();
        }
        if !moves_ok {
            log_error!("Not muxing because moving downloaded files failed.");
            self.cleanup_or_keep(false);
            return 1;
        }

        if !mux::program_exists(&options.ffmpeg_path) {
            log_error!(
                "{} not found. Please install ffmpeg or provide a location using --ffmpeg-path",
                options.ffmpeg_path
            );
            self.cleanup_or_keep(moves_ok);
            return 1;
        }

        // Go ran ffmpeg anyway; it refuses to overwrite and only reports
        // an exit code.
        let outputs = std::iter::once(&mux).chain(&audio_mux);
        if let Some(taken) = outputs.map(|command| &command.output).find(|output| output.exists()) {
            log_error!(
                "Not muxing: {} and every numbered name before it already exist. Move or delete one of them.",
                taken.display()
            );
            log_error!("The .ts files were kept. The ffmpeg command was written to {}", self.mux_file.dest.display());
            self.cleanup_or_keep(moves_ok);
            return 1;
        }

        // When merging after a user Ctrl-C, the shared token is already
        // cancelled; only cancel muxing on a fresh signal.
        let mux_cancel = match self.interrupt {
            Some(interrupt) if !self.merge_confirmed => interrupt.child_token(),
            _ => CancellationToken::new(),
        };
        let cancel_code = || self.interrupt.map_or(2, Interrupt::cancel_code);

        log_general!("Muxing final file...");
        let code = match mux::execute(&options.ffmpeg_path, &mux.args, &mux_cancel).await {
            MuxExit::Cancelled => {
                log_warn!(
                    "Muxing interrupted; keeping .ts files. The ffmpeg command was written to {}",
                    self.mux_file.dest.display()
                );
                try_delete(&mux.output);
                self.cleanup_or_keep(moves_ok);
                return cancel_code();
            }
            MuxExit::Code(code) => code,
        };
        if code == 0 {
            // ffmpeg creates the final files with the default mode, so apply
            // --file-permissions afterwards. Go never did.
            apply_mode(&mux.output, options.file_mode);
            log_general!("Final file: {}", mux.output.display());
        } else {
            log_error!("ffmpeg returned code {code}. Something must have gone wrong with ffmpeg.");
        }
        let mut audio_code = 0;
        // -1: ffmpeg couldn't be started, so it wouldn't start for the audio
        // file either.
        if let Some(audio_mux) = audio_mux.as_ref().filter(|_| code != -1) {
            log_general!("Creating separate audio file...");
            audio_code = match mux::execute(&options.ffmpeg_path, &audio_mux.args, &mux_cancel).await {
                MuxExit::Cancelled => {
                    log_warn!(
                        "Muxing interrupted; keeping .ts files. The ffmpeg command was written to {}",
                        self.mux_file.dest.display()
                    );
                    try_delete(&audio_mux.output);
                    self.rewrite_mux_file((code != 0).then_some(&mux), Some(audio_mux)).await;
                    self.cleanup_or_keep(moves_ok);
                    return cancel_code();
                }
                MuxExit::Code(audio_code) => audio_code,
            };
            if audio_code == 0 {
                apply_mode(&audio_mux.output, options.file_mode);
                log_general!("Final audio file: {}", audio_mux.output.display());
            } else {
                log_error!("ffmpeg returned code {audio_code} for the separate audio file.");
            }
        }
        if code != 0 || audio_code != 0 {
            log_error!("The .ts files will not be deleted in case the final file is broken.");
            // Only the commands still to run, so rerunning one doesn't
            // fail on a file that was created.
            let failed_audio = audio_mux.as_ref().filter(|_| audio_code != 0 || code == -1);
            if audio_mux.is_some() && (code == 0 || audio_code == 0) {
                self.rewrite_mux_file((code != 0).then_some(&mux), failed_audio).await;
            }
            log_error!("The ffmpeg command(s) were written to {}", self.mux_file.dest.display());
        }

        self.cleanup_or_keep(moves_ok);
        if code != 0 {
            return code;
        }
        if audio_code != 0 {
            return audio_code;
        }
        // Only after muxing: a retry that recovers nothing skips muxing, so
        // its earlier output must exist.
        self.mark_merged().await;
        for file in &to_delete {
            try_delete(file);
        }
        0
    }

    /// Whether what an earlier merge made is still there. If it was moved or
    /// deleted, or this run's options name other files, merging again
    /// recreates it.
    fn earlier_output_exists(&self) -> bool {
        if self.opts.write_mux_file {
            return self.mux_file.dest.exists();
        }
        self.mux.output.exists() && self.audio_mux.as_ref().is_none_or(|audio_mux| audio_mux.output.exists())
    }

    /// Leaves only the given commands in the moved mux file.
    async fn rewrite_mux_file(&self, mux: Option<&MuxCommand>, audio_mux: Option<&MuxCommand>) {
        let Some(first) = mux.or(audio_mux) else {
            return;
        };
        let rest = audio_mux.filter(|_| mux.is_some());
        let command = mux::mux_file_contents(&self.opts.ffmpeg_path, first, rest);
        if let Err(error) = write_file_with_mode(&self.mux_file.dest, command.as_bytes(), self.opts.file_mode).await {
            log_warn!("Failed to update the mux file: {error}");
        }
    }

    /// A Ctrl-C or termination signal that came after the download ended,
    /// not one whose merge the user already chose.
    fn fresh_interrupt(&self) -> Option<&Interrupt> {
        self.interrupt.filter(|interrupt| interrupt.is_set() && !self.merge_confirmed)
    }

    async fn mark_merged(&self) {
        if self.retry_until().is_none() {
            return;
        }
        let streams = [(&self.audio_ts, self.audio_frags), (&self.video_ts, self.video_frags)];
        for (moved, fragments) in streams {
            let (Some(moved), Some(fragments)) = (moved, fragments) else {
                continue;
            };
            let database = db_path(&moved.temp);
            let error = match spawn_blocking(move || mark_merged(&database, fragments)).await {
                Ok(Ok(())) => continue,
                Ok(Err(error)) => error.to_string(),
                Err(error) => error.to_string(),
            };
            log_debug!("Could not record the merge in {}: {error}", db_path(&moved.temp).display());
        }
    }
}
