mod db_sink;
mod fragment;
mod oldest;
mod recovery;
mod sink;
mod stream;
#[cfg(test)]
mod tests;
mod worker;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::error::Result;
use crate::log::{spawn_blocking, spawn_for_stream};
use crate::log_warn;
use crate::types::{DataType, DownloadState, ProgressInfo, SavedDownload};
use crate::util::write_atomic;

#[cfg(test)]
pub use db_sink::DbSink;
pub use db_sink::{EarlierMerge, KeptStream, db_path, mark_merged, read_kept};
pub use oldest::oldest_served;
pub use recovery::local_time;
pub use sink::PendingExport;
pub use stream::download_stream;

pub struct StreamParams {
    pub data_type: DataType,
    pub data_file: PathBuf,
    /// Prefix for temp fragment files (`{prefix}.frag{seq}.ts`).
    pub frag_prefix: PathBuf,
    /// Resume state; `fragments > 0` means a previous run can be continued.
    pub state: DownloadState,
    /// Where to persist `state` (`None` with `--disable-save-state`).
    pub state_file: Option<PathBuf>,
    pub last_sq: Option<u64>,
    /// From `--live-from` / `--start-delay`.
    pub start_sq: Option<u64>,
    /// Set when YouTube serves less than the 7-day window (`oldest_served`).
    /// The same for audio and video, so they start together.
    pub oldest_sq: Option<u64>,
    pub capture_duration: Option<Duration>,
    /// Shared by audio and video, so they end together.
    pub capture_until: Option<Arc<CaptureUntil>>,
    pub retry_sleep: Duration,
    pub progress: mpsc::UnboundedSender<ProgressInfo>,
    /// Stored in the SQLite database for retrying in a later run.
    pub saved: Option<Arc<SavedDownload>>,
    pub memory_limit: u64,
    /// True when `data_file` lives in an owned `{video_id}__*` temp dir, so
    /// resuming can adopt an existing `.f{itag}` file under an older title/`-o`.
    pub adopt_renamed: bool,
}

/// With `--no-frag-files`, fragments downloaded past a missing one wait in
/// memory. Once this many bytes wait, no more are started until the missing
/// one arrives or is given up on. Go had no limit.
pub const MEMORY_LIMIT: u64 = 256 * 1024 * 1024;

/// The end set with `--capture-until`. Found once the clock shows the time:
/// counted ahead in fragments, it would be off after a break in the stream, or
/// with an old or unknown position.
#[derive(Debug)]
pub struct CaptureUntil {
    at: SystemTime,
    end: OnceLock<u64>,
}

impl CaptureUntil {
    pub fn new(at: SystemTime) -> Self {
        Self { at, end: OnceLock::new() }
    }

    /// The first fragment to leave out, `None` before the time. `head` is the
    /// stream's newest fragment now.
    fn end(&self, head: u64) -> Option<u64> {
        // One more, as a worker of the other stream may be on it already.
        (SystemTime::now() >= self.at).then(|| *self.end.get_or_init(|| head.saturating_add(2)))
    }
}

#[derive(Debug)]
pub struct StreamOutcome {
    pub state: DownloadState,
    pub skipped: Vec<u64>,
    /// Those, and the ones an earlier run left out of the `.ts` file.
    pub missing: u64,
    /// Set when fragments are missing but a later run can retry them (the
    /// database has a download URL that hasn't expired): until when, in
    /// Unix seconds (`u64::MAX` if the URLs don't say).
    pub retry_until: Option<u64>,
    /// Deferred SQLite export, run by `Finish` once all streams succeed (and
    /// past Ctrl-C prompts).
    pub pending_export: Option<PendingExport>,
}

/// Saves a stream's resume state file on a blocking thread, so a slow disk
/// doesn't hold up the download. Only the newest state is written: while one
/// save runs, later ones replace each other. The file can be behind the
/// stored data but never ahead of it, and resuming cuts the data file back to
/// what the state says.
pub struct StateSaver {
    sender: watch::Sender<Option<Vec<u8>>>,
    task: JoinHandle<()>,
}

impl StateSaver {
    pub fn start(path: PathBuf, mode: u32) -> Self {
        let (sender, mut receiver) = watch::channel(None::<Vec<u8>>);
        let task = spawn_for_stream(async move {
            while receiver.changed().await.is_ok() {
                let Some(data) = receiver.borrow_and_update().clone() else { continue };
                let written = spawn_blocking({
                    let path = path.clone();
                    move || write_atomic(&path, &data, mode)
                })
                .await
                .unwrap_or_else(|error| Err(io::Error::other(error)));
                if let Err(error) = written {
                    log_warn!("Error when saving state: {error}");
                }
            }
        });
        Self { sender, task }
    }

    pub fn save(&self, state: &DownloadState) {
        match serde_json::to_vec(state) {
            Ok(data) => {
                self.sender.send_replace(Some(data));
            }
            Err(error) => log_warn!("Error when saving state: {error}"),
        }
    }

    /// Waits until the last state given to `save` is on disk.
    pub async fn finish(self) {
        drop(self.sender);
        if let Err(error) = self.task.await {
            log_warn!("Error when saving state: {error}");
        }
    }
}

#[cfg(test)]
pub fn load_state(path: &Path) -> Option<DownloadState> {
    read_state(path).ok().flatten()
}

/// Loads a saved state file. `Ok(None)` if there is none.
pub fn read_state(path: &Path) -> Result<Option<DownloadState>> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut state: DownloadState = serde_json::from_slice(&data)?;
    state.file = path.to_path_buf();
    Ok(Some(state))
}
