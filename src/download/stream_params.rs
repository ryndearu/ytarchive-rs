//! What `download_stream` takes and returns.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use super::sink::PendingExport;
use crate::types::{DataType, DownloadState, ProgressInfo, SavedDownload};

pub struct StreamParams {
    pub data_type: DataType,
    /// The `.ts` file fragments end up in.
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
    pub capture_duration: Option<Duration>,
    /// Delay between attempts of a failing fragment.
    pub retry_sleep: Duration,
    pub progress: mpsc::UnboundedSender<ProgressInfo>,
    /// Stored in the SQLite database for retrying in a later run.
    pub saved: Option<Arc<SavedDownload>>,
    /// `saved` has no page metadata (direct googlevideo URLs), so it doesn't
    /// replace what an earlier run saved.
    pub saved_is_bare: bool,
    /// See `MEMORY_LIMIT`.
    pub memory_limit: u64,
    /// True when `data_file` lives in an owned `{video_id}__*` temp dir, so
    /// resuming can adopt an existing `.f{itag}` file under an older title/`-o`.
    pub adopt_renamed: bool,
}

/// With `--no-frag-files`, fragments downloaded past a missing one wait in
/// memory. Once this many bytes wait, no more are started until the missing
/// one arrives or is given up on. Go had no limit.
pub const MEMORY_LIMIT: u64 = 256 * 1024 * 1024;

#[derive(Debug)]
pub struct StreamOutcome {
    pub state: DownloadState,
    /// Fragments that could not be downloaded and were skipped.
    pub skipped: Vec<u64>,
    /// Set when fragments are missing but a later run can retry them (the
    /// database has a download URL that hasn't expired): until when, in
    /// Unix seconds (`u64::MAX` if the URLs don't say).
    pub retry_until: Option<u64>,
    /// Deferred SQLite export, run by `Finish` once all streams succeed (and
    /// past Ctrl-C prompts).
    pub pending_export: Option<PendingExport>,
}
