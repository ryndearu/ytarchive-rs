//! Direct-from-temp muxing path (`!keep_ts_files && !write_mux_file`): runs
//! ffmpeg directly against `.ts`/`.jpg` in `temp_dir` and moves raw files to
//! `final_dir` only if ffmpeg is missing, fails, or is cancelled.

use std::path::Path;

use super::Finish;
use super::merge::{MuxRun, keep_copy};
use crate::mux;
use crate::util::try_delete;
use crate::{log_error, log_warn};

impl Finish<'_> {
    /// Runs `ffmpeg` directly against temp files, avoiding a cross-device copy
    /// of large `.ts` files. Falls back to moving `.ts` and `.ffmpeg.txt` to
    /// `final_dir` if `ffmpeg` is missing, fails, or is cancelled.
    pub(super) async fn finish_direct(&mut self, output_changed: bool, exported_any: bool) -> i32 {
        let options = self.opts;
        if self.retry_until().is_none() && exported_any {
            // Free database space before ffmpeg creates the muxed output.
            self.delete_exported_databases();
        }
        if !mux::program_exists(&options.ffmpeg_path) {
            log_error!(
                "{} not found. Please install ffmpeg or provide a location using --ffmpeg-path",
                options.ffmpeg_path
            );
            self.fallback_move_for_manual_mux(output_changed, true, self.audio_mux.is_some()).await;
            return 1;
        }

        let input_pairs: Vec<(&Path, &Path)> = self
            .audio_ts
            .iter()
            .chain(&self.video_ts)
            .chain(&self.thumbnail)
            .filter(|moved| moved.temp != moved.dest)
            .map(|moved| (moved.dest.as_path(), moved.temp.as_path()))
            .collect();
        let main_args = (!input_pairs.is_empty()).then(|| self.mux.args_with_inputs(&input_pairs));
        let audio_args = self
            .audio_mux
            .as_ref()
            .filter(|_| !input_pairs.is_empty())
            .map(|audio_mux| audio_mux.args_with_inputs(&input_pairs));
        let mux_cancel = self.mux_cancel_token();

        match self.run_mux(main_args.as_deref().unwrap_or(&self.mux.args), audio_args.as_deref(), &mux_cancel).await {
            MuxRun::Cancelled { main_ok, audio_started } => {
                let rewrite = output_changed || audio_started;
                self.fallback_move_for_manual_mux(rewrite, !main_ok, self.audio_mux.is_some()).await;
                return self.cancel_code();
            }
            MuxRun::Failed { code, audio_code } => {
                log_error!("The .ts files will not be deleted in case the final file is broken.");
                let keep_audio = self.audio_mux.is_some() && (audio_code != 0 || code == -1);
                let rewrite = output_changed || (self.audio_mux.is_some() && (code == 0 || audio_code == 0));
                self.fallback_move_for_manual_mux(rewrite, code != 0, keep_audio).await;
                log_error!("The ffmpeg command(s) were written to {}", self.mux_file.dest.display());
                return if code != 0 { code } else { audio_code };
            }
            MuxRun::Ok => {}
        }

        // Mux succeeded directly from temp: move only requested sidecars.
        let mut sidecar_ok = self.move_all(&[&self.description]).await;
        if options.write_thumbnail
            && let Some(thumbnail) = &self.thumbnail
            && thumbnail.temp != thumbnail.dest
        {
            if self.retry_until().is_some() || self.keep_other_streams {
                if let Err(error) = keep_copy(&thumbnail.temp, &thumbnail.dest, options.file_mode).await {
                    log_warn!("Error copying thumbnail to {}: {error}", thumbnail.dest.display());
                    sidecar_ok = false;
                }
            } else {
                sidecar_ok &= self.move_all(&[&self.thumbnail]).await;
            }
        }
        self.saved = true;
        self.mark_merged().await;
        if self.retry_until().is_none() {
            self.delete_state_files();
        }
        // When temp_dir is kept (retry or fallback to final_dir), remove temp
        // .ts/.ffmpeg.txt (and unkept thumbnail) so stale files aren't left behind.
        if self.retry_until().is_some() || !self.plan.owns_temp_dir(self.video_id) {
            for moved in self.audio_ts.iter().chain(&self.video_ts) {
                try_delete(&moved.temp);
            }
            try_delete(&self.mux_file.temp);
            if !options.write_thumbnail
                && self.retry_until().is_none()
                && !self.keep_other_streams
                && let Some(moved) = &self.thumbnail
            {
                try_delete(&moved.temp);
            }
        }
        self.cleanup_or_keep(sidecar_ok);
        0
    }

    /// Moves raw files and `.ffmpeg.txt` to `final_dir` after a missing,
    /// failed, or cancelled direct mux.
    async fn fallback_move_for_manual_mux(&mut self, rewrite_mux: bool, include_main: bool, include_audio: bool) {
        let mux_file = Some(self.mux_file.clone());
        let moves_ok =
            self.move_all(&[&self.audio_ts, &self.video_ts, &self.thumbnail, &self.description, &mux_file]).await;
        self.saved = moves_ok;
        if moves_ok {
            if self.retry_until().is_none() {
                self.delete_state_files();
            }
            if rewrite_mux {
                self.rewrite_mux_file(
                    include_main.then_some(&self.mux),
                    self.audio_mux.as_ref().filter(|_| include_audio),
                )
                .await;
            }
        }
        self.preserve_retry_thumbnail().await;
        self.cleanup_or_keep(moves_ok);
    }
}
