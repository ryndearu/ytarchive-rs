//! What `download_stream` takes and returns.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use super::sink::PendingExport;
use crate::live_from::seekable_start_sq;
use crate::types::{DataType, DownloadState, ProgressInfo};
use crate::{log_debug, log_warn};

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
    /// Pre-serialized `SavedDownload` JSON stored in SQLite for later retries.
    pub saved: Option<Arc<str>>,
    /// `saved` has no page metadata (direct googlevideo URLs), so it doesn't
    /// replace what an earlier run saved.
    pub saved_is_bare: bool,
    /// See `MEMORY_LIMIT`.
    pub memory_limit: u64,
    /// True when `data_file` lives in an owned `{video_id}__*` temp dir, so
    /// resuming can adopt an existing `.f{itag}` file under an older title/`-o`.
    pub adopt_renamed: bool,
}

impl StreamParams {
    /// Where a fresh download starts: `--live-from`/`--start-delay`, else the
    /// beginning (or as far back as YouTube still serves).
    pub(super) fn fresh_start(&self, target_duration: u32) -> u64 {
        let name = self.data_type.as_str();
        let earliest = self.last_sq.map_or(0, |last| seekable_start_sq(last, target_duration));
        // A resumed sibling's start can be older than the 7-day window by now.
        if let Some(start) = self.start_sq.filter(|&start| start >= earliest) {
            log_debug!("{name}: Starting from sequence {start} (latest is {:?})", self.last_sq);
            return start;
        }
        if earliest > 0 {
            log_warn!(
                "{name}: YT only retains the livestream 7 days past for seeking, starting from sequence {earliest} (latest is {:?})",
                self.last_sq
            );
        }
        earliest
    }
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
