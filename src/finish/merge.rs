//! The normal end of a download: moving files into place and muxing.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use tokio::task::spawn_blocking;
use tokio_util::sync::CancellationToken;

use super::Finish;
use crate::download::{db_path, mark_merged};
use crate::interrupt::Interrupt;
use crate::mux::{self, MuxCommand, MuxExit};
use crate::output::remove_stream_files;
use crate::util::{apply_mode, try_delete, write_atomic, write_file_with_mode};
use crate::{log_debug, log_error, log_general, log_warn};

/// Copies a small file whole or not at all: a retry reuses any file it
/// finds, and a cut-off image would break its mux.
pub(super) async fn keep_copy(from: &Path, to: &Path, mode: u32) -> io::Result<()> {
    let from = from.to_path_buf();
    let to = to.to_path_buf();
    spawn_blocking(move || {
        let data = fs::read(&from)?;
        write_atomic(&to, &data, mode)
    })
    .await
    .map_err(io::Error::other)?
}

pub(super) enum MuxRun {
    Ok,
    Cancelled { main_ok: bool, audio_started: bool },
    Failed { code: i32, audio_code: i32 },
}

impl Finish<'_> {
    pub(super) fn delete_exported_databases(&self) {
        let ts: Vec<&Path> = self.audio_ts.iter().chain(&self.video_ts).map(|moved| moved.temp.as_path()).collect();
        remove_stream_files(&ts, &["sqlite", "sqlite-wal", "sqlite-shm"], &[]);
    }

    pub(super) async fn preserve_retry_thumbnail(&self) {
        // A retry run reuses it: the thumbnail URL often 404s once the stream
        // is private. That includes the run for another kept stream.
        if (self.retry_until().is_some() || self.keep_other_streams)
            && let Some(thumbnail) = &self.thumbnail
            && !thumbnail.temp.exists()
            && let Err(error) = keep_copy(&thumbnail.dest, &thumbnail.temp, self.opts.file_mode).await
        {
            log_debug!("Could not keep the thumbnail for a retry: {error}");
        }
    }

    pub(super) fn cancel_code(&self) -> i32 {
        self.interrupt.map_or(2, Interrupt::cancel_code)
    }

    pub(super) fn mux_cancel_token(&self) -> CancellationToken {
        // When merging after a user Ctrl-C, the shared token is already
        // cancelled; only cancel muxing on a fresh signal.
        match self.interrupt {
            Some(interrupt) if !self.merge_confirmed => interrupt.child_token(),
            _ => CancellationToken::new(),
        }
    }

    pub(super) async fn run_mux(
        &self,
        main_args: &[String],
        audio_args: Option<&[String]>,
        mux_cancel: &CancellationToken,
    ) -> MuxRun {
        let options = self.opts;
        log_general!("Muxing final file...");
        let code = match mux::execute(&options.ffmpeg_path, main_args, mux_cancel).await {
            MuxExit::Cancelled => {
                log_warn!(
                    "Muxing interrupted; keeping .ts files. The ffmpeg command was written to {}",
                    self.mux_file.dest.display()
                );
                try_delete(&self.mux.output);
                return MuxRun::Cancelled { main_ok: false, audio_started: false };
            }
            MuxExit::Code(code) => code,
        };
        if code == 0 {
            apply_mode(&self.mux.output, options.file_mode);
            log_general!("Final file: {}", self.mux.output.display());
        } else {
            log_error!("ffmpeg returned code {code}. Something must have gone wrong with ffmpeg.");
        }
        let mut audio_code = 0;
        // -1: ffmpeg couldn't be started, so it wouldn't start for audio either.
        if let Some(audio_mux) = self.audio_mux.as_ref().filter(|_| code != -1) {
            log_general!("Creating separate audio file...");
            let run_audio = audio_args.unwrap_or(&audio_mux.args);
            audio_code = match mux::execute(&options.ffmpeg_path, run_audio, mux_cancel).await {
                MuxExit::Cancelled => {
                    log_warn!(
                        "Muxing interrupted; keeping .ts files. The ffmpeg command was written to {}",
                        self.mux_file.dest.display()
                    );
                    try_delete(&audio_mux.output);
                    return MuxRun::Cancelled { main_ok: code == 0, audio_started: true };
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
        if code == 0 && audio_code == 0 { MuxRun::Ok } else { MuxRun::Failed { code, audio_code } }
    }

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

        // Go kept the output name it chose before the download started.
        let mut output_changed = self.mux.refresh_unused_output();
        if let Some(audio_mux) = &mut self.audio_mux {
            output_changed |= audio_mux.refresh_unused_output();
        }

        if !options.keep_ts_files && !options.write_mux_file {
            return self.finish_direct(output_changed, !exported.is_empty()).await;
        }

        let mux_file = Some(self.mux_file.clone());
        let moves_ok =
            self.move_all(&[&self.audio_ts, &self.video_ts, &self.thumbnail, &self.description, &mux_file]).await;
        self.saved = moves_ok;
        if self.retry_until().is_none() && moves_ok {
            self.delete_state_files();
            if !exported.is_empty() {
                self.delete_exported_databases();
            }
        }
        self.preserve_retry_thumbnail().await;

        if output_changed {
            self.rewrite_mux_file(Some(&self.mux), self.audio_mux.as_ref()).await;
        }

        let mut to_delete = vec![self.mux_file.dest.clone()];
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

        let mux_cancel = self.mux_cancel_token();
        match self.run_mux(&self.mux.args, None, &mux_cancel).await {
            MuxRun::Cancelled { main_ok, audio_started } => {
                if audio_started {
                    self.rewrite_mux_file((!main_ok).then_some(&self.mux), self.audio_mux.as_ref()).await;
                }
                self.cleanup_or_keep(moves_ok);
                self.cancel_code()
            }
            MuxRun::Failed { code, audio_code } => {
                log_error!("The .ts files will not be deleted in case the final file is broken.");
                let failed_audio = self.audio_mux.as_ref().filter(|_| audio_code != 0 || code == -1);
                if self.audio_mux.is_some() && (code == 0 || audio_code == 0) {
                    self.rewrite_mux_file((code != 0).then_some(&self.mux), failed_audio).await;
                }
                log_error!("The ffmpeg command(s) were written to {}", self.mux_file.dest.display());
                self.cleanup_or_keep(moves_ok);
                if code != 0 { code } else { audio_code }
            }
            MuxRun::Ok => {
                self.cleanup_or_keep(moves_ok);
                self.mark_merged().await;
                for file in &to_delete {
                    try_delete(file);
                }
                0
            }
        }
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
    pub(super) async fn rewrite_mux_file(&self, mux: Option<&MuxCommand>, audio_mux: Option<&MuxCommand>) {
        let Some(first) = mux.or(audio_mux) else {
            return;
        };
        let rest = audio_mux.filter(|_| mux.is_some());
        let command = mux::mux_file_contents(&self.opts.ffmpeg_path, first, rest);
        if let Err(error) = write_file_with_mode(&self.mux_file.dest, command, self.opts.file_mode).await {
            log_warn!("Failed to update the mux file: {error}");
        }
    }

    /// A Ctrl-C or termination signal that came after the download ended,
    /// not one whose merge the user already chose.
    fn fresh_interrupt(&self) -> Option<&Interrupt> {
        self.interrupt.filter(|interrupt| interrupt.is_set() && !self.merge_confirmed)
    }

    pub(super) async fn mark_merged(&self) {
        if self.retry_until().is_none() {
            return;
        }
        let streams = [(&self.audio_ts, self.audio_frags), (&self.video_ts, self.video_frags)];
        let databases: Vec<(PathBuf, u64)> = streams
            .into_iter()
            .filter_map(|(moved, fragments)| Some((db_path(&moved.as_ref()?.temp), fragments?)))
            .collect();
        let marked = spawn_blocking(move || {
            for (database, fragments) in databases {
                if let Err(error) = mark_merged(&database, fragments) {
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
