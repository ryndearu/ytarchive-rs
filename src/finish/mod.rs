mod merge;

use std::iter;
use std::mem;
use std::path::{Path, PathBuf};

use tokio_util::sync::CancellationToken;

use crate::console::read_yes_no;
use crate::download::{PendingExport, local_time};
use crate::input_url::watch_url;
use crate::interrupt::Interrupt;
use crate::log::{spawn_blocking, stream_label};
use crate::mux::{self, MuxCommand, MuxExit, mux_file_contents};
use crate::output::{OutputPlan, remove_stream_files};
use crate::types::{Action, Options, PerType};
use crate::util::{move_together, off_thread, try_delete_all, write_file_with_mode};
use crate::{log_error, log_warn};

#[derive(Debug, Clone)]
pub struct Moved {
    pub temp: PathBuf,
    pub dest: PathBuf,
}

pub struct Finish<'a> {
    pub opts: &'a Options,
    pub plan: &'a OutputPlan,
    pub video_id: &'a str,
    pub audio_ts: Option<Moved>,
    pub video_ts: Option<Moved>,
    pub thumbnail: Option<Moved>,
    pub description: Option<Moved>,
    pub mux_file: Moved,
    pub mux: MuxCommand,
    pub audio_mux: Option<MuxCommand>,
    pub state_files: Vec<PathBuf>,
    /// Fragment counts, for the audio/video mismatch warning.
    pub audio_frags: Option<u64>,
    pub video_frags: Option<u64>,
    /// Fragments that couldn't be downloaded, for the summary.
    pub missing: PerType<u64>,
    pub target_duration: u32,
    /// Fragments are missing but can be retried by running again until
    /// this time (Unix seconds, `u64::MAX` if unknown): keep the temp dir
    /// with the database, and the state files that lead to it (always saved:
    /// `--recover-private` can't be combined with `--disable-save-state`).
    pub keep_for_retry: Option<u64>,
    /// Another kept stream in the temp dir was skipped (`--no-audio`/`--no-video`),
    /// so cleanup must leave the temp folder intact.
    pub keep_other_streams: bool,
    /// A retry of a kept download stored no new fragment: its earlier
    /// output is already as complete, so nothing is exported or muxed.
    pub recovered_nothing: bool,
    /// The file name of that output, `None` if an older version made it.
    pub earlier_name: Option<String>,
    /// Set once the data is in the final folder, even if muxing then fails:
    /// running again would start over, or (kept for a retry) only retry the
    /// missing fragments.
    pub saved: bool,
    /// Deferred SQLite exports when interrupted so cancel prompts run first.
    pub pending_exports: Vec<PendingExport>,
    /// Shared signal state, used to cancel ffmpeg if interrupted during muxing.
    pub interrupt: Option<&'a Interrupt>,
    /// The user chose to merge after a Ctrl-C, so the signal already set in
    /// `interrupt` doesn't stop the merge.
    pub merge_confirmed: bool,
}

async fn decide(action: Action, question: &str) -> Option<bool> {
    match action {
        Action::Do => Some(true),
        Action::DoNot => Some(false),
        Action::Ask => read_yes_no(&format!("\n{}{question}", stream_label())).await,
    }
}

impl Finish<'_> {
    /// Returns the exported `.ts` files, `None` if an export failed.
    async fn export_pending(&mut self) -> Option<Vec<PathBuf>> {
        let mut exported: Vec<PathBuf> = Vec::new();
        for pending in mem::take(&mut self.pending_exports) {
            let out = pending.out().to_path_buf();
            if let Err(error) = pending.export().await {
                log_error!("Failed to export downloaded data: {error}");
                // Free any earlier stream's exported .ts so a full disk isn't
                // left holding duplicates of the SQLite databases.
                try_delete_all(exported).await;
                return None;
            }
            exported.push(out);
        }
        Some(exported)
    }

    /// Where ffmpeg writes `output` until it's complete: cut off by a crash,
    /// it would look finished. Named after the temp folder, which a resumed
    /// run uses again, so it replaces the part left by such a crash.
    fn part_of(&self, output: &Path) -> PathBuf {
        let plan = self.plan;
        let folder = plan.temp_dir.file_name().filter(|_| plan.owns_temp_dir(self.video_id));
        let mut name = folder.unwrap_or(plan.file_name.as_ref()).to_os_string();
        name.push(".part.");
        name.push(output.extension().unwrap_or_default());
        plan.final_dir.join(name)
    }

    /// Runs `command` with `part_of` its output, which exists afterwards only
    /// if ffmpeg exits with 0.
    async fn mux_to_part(&self, command: &MuxCommand, cancel: &CancellationToken) -> (MuxExit, PathBuf) {
        let part = self.part_of(&command.output);
        // ffmpeg doesn't replace a file.
        try_delete_all(vec![part.clone()]).await;
        let mut command = command.clone();
        let output = command.output.clone();
        command.rename(&output, &part);
        let exit = mux::execute(&self.opts.ffmpeg_path, &command.args, cancel).await;
        if exit != MuxExit::Code(0) {
            try_delete_all(vec![part.clone()]).await;
        }
        (exit, part)
    }

    /// Gives this recording's files the first of `name`, `name-1`, `name-2`, …
    /// that none of them has yet. Go replaced the `.ts` files of an earlier
    /// recording with the same name. Chosen only now, since other recordings
    /// can end during a long download.
    async fn choose_name(&mut self) {
        let plan = self.plan;
        let moved = [&self.audio_ts, &self.video_ts, &self.thumbnail, &self.description].into_iter().flatten();
        let moved: Vec<Moved> = moved.chain([&self.mux_file]).cloned().collect();
        let outputs: Vec<PathBuf> =
            iter::once(&self.mux).chain(&self.audio_mux).map(|mux| mux.output.clone()).collect();
        let checked_plan = plan.clone();
        let find_free = move || {
            let is_free = |number: &u32| {
                let free = |file: &Moved| {
                    let path = checked_plan.numbered(&file.dest, *number);
                    // Without a temp dir, our own files are already there.
                    path == file.temp || !path.exists()
                };
                moved.iter().all(free) && outputs.iter().all(|output| !checked_plan.numbered(output, *number).exists())
            };
            (0..u32::MAX).find(is_free).unwrap_or(0)
        };
        let number = spawn_blocking(find_free).await.unwrap_or_else(|error| {
            log_error!("Looking for a free file name stopped unexpectedly: {error}");
            0
        });
        if number == 0 {
            return;
        }

        let mut commands: Vec<&mut MuxCommand> = iter::once(&mut self.mux).chain(&mut self.audio_mux).collect();
        let files = [&mut self.audio_ts, &mut self.video_ts, &mut self.thumbnail, &mut self.description];
        for file in files.into_iter().flatten().chain([&mut self.mux_file]) {
            let dest = plan.numbered(&file.dest, number);
            for command in &mut commands {
                command.rename(&file.dest, &dest);
            }
            file.dest = dest;
        }
        for command in commands {
            let output = command.output.clone();
            command.rename(&output, &plan.numbered(&output, number));
        }
        self.write_mux_file(&self.mux_file.temp, Some(&self.mux), self.audio_mux.as_ref()).await;
    }

    async fn write_mux_file(&self, path: &Path, mux: Option<&MuxCommand>, audio_mux: Option<&MuxCommand>) {
        let Some(first) = mux.or(audio_mux) else {
            return;
        };
        let rest = audio_mux.filter(|_| mux.is_some());
        let command = mux_file_contents(&self.opts.ffmpeg_path, first, rest);
        if let Err(error) = write_file_with_mode(path, command, self.opts.file_mode).await {
            log_warn!("Failed to update the mux file: {error}");
        }
    }

    /// Moves everything to the final folder. False if a move failed, which
    /// leaves everything in the temp dir. `exported` are the files made from
    /// the databases.
    async fn move_all(&mut self, exported: &[PathBuf]) -> bool {
        self.choose_name().await;
        let files = [&self.audio_ts, &self.video_ts, &self.thumbnail, &self.description].into_iter().flatten();
        let files: Vec<(PathBuf, PathBuf)> =
            files.chain([&self.mux_file]).map(|file| (file.temp.clone(), file.dest.clone())).collect();
        let ok = self.move_files(files).await;
        if !ok {
            // The databases stay for the resume, which exports again.
            try_delete_all(exported.to_vec()).await;
        }
        ok
    }

    /// Moves all of them or none. A missing one is skipped.
    async fn move_files(&self, files: Vec<(PathBuf, PathBuf)>) -> bool {
        // A signal from before (a merge or save the user chose) doesn't stop
        // the moves; only a new one does.
        let cancel = match self.interrupt {
            Some(interrupt) if !interrupt.is_set() => interrupt.child_token(),
            _ => CancellationToken::new(),
        };
        let mode = self.opts.file_mode;
        // A move to another filesystem copies the whole file.
        let result = spawn_blocking(move || move_together(&files, mode, &cancel)).await;
        matches!(result, Ok(Ok(())))
    }

    async fn delete_state_files(&self) {
        if !self.opts.disable_save_state {
            try_delete_all(self.state_files.clone()).await;
        }
    }

    /// Where unmerged files were left. Without state files a later run
    /// can't resume them.
    fn files_left(&self) -> String {
        let dir = self.plan.temp_dir.display();
        if self.opts.disable_save_state {
            format!("Files were left in {dir} (no state was saved, so they can't be resumed).")
        } else {
            format!("Files were left in {dir} to resume later.")
        }
    }

    async fn cleanup_or_keep(&self, moves_ok: bool) {
        let Some(until) = self.keep_for_retry else {
            self.cleanup_temp(moves_ok).await;
            return;
        };
        let until = if until == u64::MAX {
            String::new()
        } else {
            format!(" (before about {}, when the download URLs expire)", local_time(until))
        };
        log_warn!(
            "Some fragments are still missing. The downloaded data was kept in {} so they can be retried: run the same command again with {}{until}.",
            self.plan.temp_dir.display(),
            watch_url(self.video_id)
        );
        log_warn!("Delete that folder if you don't want to retry.");
    }

    /// `merged`: the files were moved to `final_dir`, so in a temp dir that
    /// is `final_dir` they are outputs now.
    async fn remove_temp_dir(&self, merged: bool) {
        let ts = self.ts_in_temp();
        let (plan, video_id) = (self.plan.clone(), self.video_id.to_string());
        let keep_other_streams = self.keep_other_streams;
        // The thumbnail stays for the other stream's retry.
        let thumbnail = self.thumbnail.as_ref().filter(|_| !keep_other_streams);
        let extra: Vec<PathBuf> = thumbnail
            .into_iter()
            .chain(&self.description)
            .chain([&self.mux_file])
            .map(|moved| moved.temp.clone())
            .collect();
        off_thread(move || {
            if plan.owns_temp_dir(&video_id) {
                if keep_other_streams {
                    plan.remove_stream_temp_files(&video_id, &ts, &extra);
                } else {
                    plan.remove_temp_dir(&video_id);
                }
            } else if merged {
                // Data went to a folder we can't delete (e.g. `final_dir` after
                // the temp dir couldn't be created): delete only our own files.
                remove_stream_files(&ts, &["sqlite", "sqlite-wal", "sqlite-shm"], &[]);
            } else {
                remove_stream_files(&ts, &["ts", "sqlite", "sqlite-wal", "sqlite-shm"], &extra);
            }
        })
        .await;
    }

    fn ts_in_temp(&self) -> Vec<PathBuf> {
        self.audio_ts.iter().chain(&self.video_ts).map(|moved| moved.temp.clone()).collect()
    }

    async fn cleanup_temp(&self, moves_ok: bool) {
        if moves_ok {
            self.remove_temp_dir(true).await;
        } else {
            log_error!("The files could not be moved to {}. {}", self.plan.final_dir.display(), self.files_left());
        }
    }

    /// A stream's storage couldn't be opened, written to, or exported. Go
    /// still said "Download Finished" and ran ffmpeg; this doesn't merge,
    /// which would move the data away from its resume state and delete that
    /// state. With nothing downloaded (now or by an earlier run) the files are
    /// removed, otherwise left for resuming once the cause is fixed. Returns
    /// the exit code.
    pub async fn on_storage_error(&mut self, had_data: bool) -> i32 {
        self.pending_exports.clear();
        if had_data {
            log_error!("Not merging because a download's data couldn't be stored. {}", self.files_left());
        } else {
            // Also a first fragment that couldn't be written, or a worker that
            // panicked before any was.
            log_error!("Nothing was downloaded because a download's storage failed.");
            self.remove_temp_dir(false).await;
            self.delete_state_files().await;
        }
        1
    }

    pub async fn on_terminate(&mut self) -> i32 {
        if self.total_frags() == 0 {
            log_warn!("Termination signal received before any fragment was downloaded.");
            self.discard_empty().await;
            return 143;
        }
        self.pending_exports.clear();
        log_warn!("Termination signal received. {}", self.files_left());
        143
    }

    fn total_frags(&self) -> u64 {
        self.audio_frags.into_iter().chain(self.video_frags).sum()
    }

    /// Cleans up after a download that stored nothing, keeping only what a
    /// `--recover-private` retry needs.
    async fn discard_empty(&mut self) {
        self.pending_exports.clear();
        if self.keep_for_retry.is_some() {
            self.cleanup_or_keep(true).await;
        } else {
            self.remove_temp_dir(false).await;
            self.delete_state_files().await;
        }
    }

    fn keep_for_resume(&mut self) -> i32 {
        self.pending_exports.clear();
        log_warn!("No answer could be read because stdin is closed. {}", self.files_left());
        2
    }

    /// Handles a user interrupt. Returns `Some(exit code)` if done, `None`
    /// if the user chose to merge what was downloaded.
    pub async fn on_cancel(&mut self) -> Option<i32> {
        // Nothing to merge or save, so there's nothing to ask; --merge would
        // otherwise report "No fragments were downloaded" and exit 1.
        if self.total_frags() == 0 {
            log_warn!("Download stopped before any fragment was downloaded.");
            self.discard_empty().await;
            return Some(2);
        }
        let options = self.opts;
        let Some(merge) = decide(
            options.merge_on_cancel,
            "Download stopped prematurely. Would you like to merge the currently downloaded data?",
        )
        .await
        else {
            return Some(self.keep_for_resume());
        };
        if merge {
            return None;
        }
        let Some(save_files) = decide(options.save_files_on_cancel, "Would you like to save any created files?").await
        else {
            return Some(self.keep_for_resume());
        };
        let save_state = if save_files {
            false
        } else {
            let Some(answer) =
                decide(options.save_state_on_cancel, "Would you like to leave files to resume downloading later?")
                    .await
            else {
                return Some(self.keep_for_resume());
            };
            answer
        };

        if save_files {
            let Some(exported) = self.export_pending().await else {
                log_error!("Not deleting temporary files because exporting failed. {}", self.files_left());
                return Some(1);
            };
            let ok = self.move_all(&exported).await;
            // A --recover-private download with fragments still missing stays
            // for a retry, as after a merge.
            self.cleanup_or_keep(ok).await;
            if ok && self.keep_for_retry.is_none() {
                self.delete_state_files().await;
            }
            return Some(if ok { 2 } else { 1 });
        } else {
            self.pending_exports.clear();
            if !save_state {
                self.remove_temp_dir(false).await;
                self.delete_state_files().await;
            }
        }
        Some(2)
    }
}

#[cfg(test)]
mod tests;
