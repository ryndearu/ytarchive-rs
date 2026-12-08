//! Where downloaded fragments are stored: the in-order `.ts` writer
//! (default) or the SQLite store (`--sqlite`).

mod files;
mod ts;

use std::collections::HashSet;
use std::fmt;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};

#[cfg(test)]
use bytes::Bytes;
use tokio::task::spawn_blocking;

#[cfg(test)]
pub(super) use files::keep_existing_db;
use files::{adopt_renamed_storage, blocking, keep_existing_data, keep_existing_db as set_aside_db};
pub use ts::{TsSink, fragment_bytes, remove_frag_file, remove_frag_files};

use super::db_sink::{DbSink, MetaUpdate, db_path};
use crate::error::Result;
use crate::types::{DownloadState, Fragment};
#[cfg(test)]
use crate::types::{FragData, FragmentMime};
use crate::{log_debug, log_info, log_warn};

/// What happened to fragments handed to a sink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// A fragment was stored; bytes stored.
    Wrote(u64),
    /// This sequence was given up on.
    Gap(u64),
}

pub enum Sink {
    Ts(Box<TsSink>),
    Db(DbSink, PathBuf),
}

/// An opened sink plus where downloading starts and what to skip.
pub struct Opened {
    pub sink: Sink,
    pub cur: u64,
    pub skip: HashSet<u64>,
    /// State after reconciling with what's on disk.
    pub state: DownloadState,
}

impl Opened {
    /// Moves a resumed start up to `earliest`, the oldest fragment YouTube
    /// still serves; older ones would 404 forever while the stream is live.
    /// A `.ts` download counts the range as skipped. Returns the first
    /// skipped sequence not already stored and how many weren't stored,
    /// `None` if nothing was lost.
    pub fn skip_before(&mut self, earliest: u64) -> Option<(u64, u64)> {
        if self.cur >= earliest {
            return None;
        }
        // Counted from the stored set, not the range: an old resume can be
        // millions of fragments behind.
        let range = self.cur..earliest;
        let stored = self.skip.iter().filter(|sequence| range.contains(sequence)).count() as u64;
        let lost = (earliest - self.cur) - stored;
        let first_lost = (lost > 0).then(|| {
            let first = range.clone().find(|sequence| !self.skip.contains(sequence)).unwrap_or(self.cur);
            (first, lost)
        });
        // Nothing hands these out any more.
        self.skip.retain(|&sequence| sequence >= earliest);
        if let Sink::Ts(sink) = &mut self.sink {
            self.state.skipped += earliest - self.cur;
            sink.skip_to(earliest);
        }
        self.cur = earliest;
        first_lost
    }
}

/// Opens storage for `data_file`, resuming if `state` says there is
/// something to resume. `fresh_start` is the sequence for a new download.
/// When `adopt_renamed` is true (an owned `{id}__*` temp dir), an existing
/// `.f{itag}.sqlite` or `.f{itag}.ts` under an older filename is renamed to
/// match `data_file` before resuming.
pub async fn open(
    sqlite: bool,
    data_file: &Path,
    mut state: DownloadState,
    fresh_start: impl FnOnce() -> u64,
    mode: u32,
    adopt_renamed: bool,
    name: &str,
) -> Result<Opened> {
    let database_path = db_path(data_file);
    if state.fragments > 0 && adopt_renamed && !database_path.exists() && !data_file.exists() {
        blocking({
            let (data_file, database_path, name) = (data_file.to_path_buf(), database_path.clone(), name.to_string());
            move || adopt_renamed_storage(&data_file, &database_path, &name)
        })
        .await?;
    }
    // A download is resumed in the storage it was started with, whatever
    // the flags say now: a .ts download isn't replaced by an empty
    // database's export (e.g. when rerun with --recover-private), and a
    // database isn't ignored.
    let database_exists = (state.fragments > 0 || sqlite) && database_path.exists();
    let resume_db = state.fragments > 0 && database_exists;
    let resume_ts = state.fragments > 0 && !database_exists && data_file.exists();
    if resume_ts && let Some((sink, cur)) = TsSink::resume(data_file, &state, name).await? {
        if sqlite {
            log_info!("{name}: Resuming {} without SQLite, as it was started", data_file.display());
        }
        return Ok(Opened { sink: Sink::Ts(Box::new(sink)), cur, skip: Default::default(), state });
    }
    if resume_db && !sqlite {
        log_info!("{name}: Resuming {} with SQLite, as it was started", data_file.display());
    }
    if resume_db || sqlite {
        if resume_ts {
            // The .ts couldn't be resumed: the export would overwrite it.
            keep_existing_data(data_file, name).await?;
        }
        let mut sink = DbSink::open_async(database_path.clone(), mode).await?;
        let (skip, fragments, size, cur) = if resume_db {
            let (skip, size) = sink.stored_and_size_async(state.fragments as usize).await?;
            let fragments = skip.len() as u64;
            if fragments > 0 {
                log_info!("{name}: Resuming from {}: {fragments} fragment(s) stored", sink.path().display());
                (skip, fragments, size, state.start_frag)
            } else {
                let start = fresh_start();
                state.start_frag = start;
                (skip, 0, 0, start)
            }
        } else {
            if database_exists && sink.has_segments_async().await? {
                // Unresumable database (e.g. reused temp dir whose state has 0
                // fragments): set it aside rather than splicing two runs.
                drop(sink);
                set_aside_db(&database_path, name).await?;
                sink = DbSink::open_async(database_path, mode).await?;
            }
            let start = fresh_start();
            state.start_frag = start;
            (HashSet::new(), 0, 0, start)
        };
        state.fragments = fragments;
        state.size = size;
        return Ok(Opened { sink: Sink::Db(sink, data_file.to_path_buf()), cur, skip, state });
    }

    let temp_dir = mem::take(&mut state.temp_dir);
    state = DownloadState { temp_dir, file: state.file, ..Default::default() };
    let start = fresh_start();
    state.start_frag = start;
    keep_existing_data(data_file, name).await?;
    let sink = TsSink::create(data_file, start, mode).await?;
    Ok(Opened { sink: Sink::Ts(Box::new(sink)), cur: start, skip: Default::default(), state })
}

/// A SQLite database ready to export to `.ts`, deferred until all streams finish.
pub struct PendingExport {
    database: DbSink,
    out: PathBuf,
    name: String,
    mode: u32,
    no_close_checkpoint: bool,
}

impl fmt::Debug for PendingExport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("PendingExport").field("out", &self.out).finish_non_exhaustive()
    }
}

impl PendingExport {
    pub fn out(&self) -> &Path {
        &self.out
    }

    /// Skips SQLite's WAL checkpoint on close after a successful export when
    /// the caller is about to delete the database files.
    pub fn skip_close_checkpoint(&mut self) {
        self.no_close_checkpoint = true;
    }

    #[cfg(test)]
    pub async fn for_test(database_path: &Path, out: PathBuf) -> Self {
        let mut database = DbSink::open(database_path, 0o644).unwrap();
        let frag = Fragment {
            seq: 0,
            x_head_seqnum: None,
            data: FragData::Memory(Bytes::from_static(b"frag")),
            mime_type: FragmentMime::VideoWebm,
        };
        database.push(0, Some(frag)).await.unwrap();
        Self { database, out, name: "audio".into(), mode: 0o644, no_close_checkpoint: false }
    }

    pub async fn export(self) -> Result<()> {
        let database_path = self.database.path().to_path_buf();
        let target = self.out.clone();
        let mode = self.mode;
        let no_close_checkpoint = self.no_close_checkpoint;
        let database = self.database;
        // The export copies the whole stream; on a runtime thread it
        // would hold up the other stream's download.
        let exported = spawn_blocking(move || {
            let res = database.export(&target, mode);
            if res.is_ok() && no_close_checkpoint {
                database.disable_close_checkpoint();
            }
            res
        })
        .await
        .unwrap_or_else(|error| Err(io::Error::other(error).into()));
        let (count, bytes) = exported.inspect_err(|error| {
            log_warn!("{}: Failed to export {} to {}: {error}", self.name, database_path.display(), self.out.display());
        })?;
        log_debug!("{}: Exported {count} fragment(s), {bytes} bytes to {}", self.name, self.out.display());
        Ok(())
    }
}

impl Sink {
    pub fn is_db(&self) -> bool {
        matches!(self, Sink::Db(..))
    }

    /// Bytes of downloaded fragments held in memory until an earlier one
    /// arrives. The database stores each fragment at once.
    pub fn waiting_bytes(&self) -> u64 {
        match self {
            Sink::Ts(ts_sink) => ts_sink.waiting_bytes,
            Sink::Db(..) => 0,
        }
    }

    pub async fn push_ts_batch(&mut self, items: Vec<(u64, Option<Fragment>)>) -> Result<Vec<Event>> {
        match self {
            Sink::Ts(ts_sink) => Ok(ts_sink.push_batch(items).await?),
            Sink::Db(..) => Ok(Vec::new()),
        }
    }

    pub async fn push(&mut self, seq: u64, frag: Option<Fragment>, meta: MetaUpdate) -> Result<Vec<Event>> {
        match self {
            Sink::Ts(ts_sink) => Ok(ts_sink.push_batch(vec![(seq, frag)]).await?),
            Sink::Db(database, _) => database.push_with_meta(seq, frag, meta).await,
        }
    }

    /// Finalizes storage; for SQLite, returns a `PendingExport` so exporting
    /// waits until every stream finishes without storage errors (and past
    /// Ctrl-C prompts).
    pub async fn finish(self, name: &str, mode: u32) -> Result<Option<PendingExport>> {
        match self {
            Sink::Ts(ts_sink) => {
                let leftover = ts_sink.finish().await?;
                if leftover > 0 {
                    log_debug!("{name}: {leftover} downloaded fragment(s) after a gap were not written");
                }
                Ok(None)
            }
            Sink::Db(database, out) => {
                Ok(Some(PendingExport { database, out, name: name.to_string(), mode, no_close_checkpoint: false }))
            }
        }
    }

    /// Cleans up buffered fragment files on abort without exporting SQLite.
    pub async fn abort(self) {
        if let Sink::Ts(mut ts_sink) = self {
            remove_frag_files(mem::take(&mut ts_sink.pending).into_values().flatten()).await;
            drop(ts_sink.file);
        }
    }
}

#[cfg(test)]
mod tests;
