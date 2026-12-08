//! Where downloaded fragments are stored: the in-order `.ts` writer
//! (default) or the SQLite store (`--sqlite`).

mod ts;

use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};

#[cfg(test)]
use bytes::Bytes;
use tokio::io::AsyncWriteExt;
use tokio::task::spawn_blocking;

pub use ts::{TsSink, fragment_bytes, remove_frag_file, remove_frag_files};

use super::db_sink::{DbSink, MetaUpdate, db_path};
use crate::error::Result;
use crate::types::{DownloadState, Fragment};
#[cfg(test)]
use crate::types::{FragData, FragmentMime};
use crate::util::{remove_file_with_retry, rename_with_retry, rename_with_retry_async};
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
    Ts(TsSink),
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

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Extracts `.f{itag}` from a `{base}.f{itag}.ts` data file path.
fn itag_suffix(data_file: &Path) -> Option<String> {
    let stem = data_file.file_stem()?.to_str()?;
    let (_, itag) = stem.rsplit_once(".f")?;
    (!itag.is_empty() && itag.bytes().all(|byte| byte.is_ascii_digit())).then(|| format!(".f{itag}"))
}

/// For each of `suffixes`, the sole file in `dir` whose name ends with it;
/// `None` if none or several match. One pass over the folder.
fn find_unique_by_suffix(dir: &Path, suffixes: [&str; 2]) -> io::Result<[Option<PathBuf>; 2]> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok([None, None]),
        Err(error) => return Err(error),
    };
    let mut found: [(usize, Option<PathBuf>); 2] = Default::default();
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();
        for (suffix, (count, path)) in suffixes.iter().zip(&mut found) {
            if file_name.ends_with(suffix) && entry.file_type().is_ok_and(|kind| kind.is_file()) {
                *count += 1;
                *path = Some(entry.path());
            }
        }
    }
    Ok(found.map(|(count, path)| path.filter(|_| count == 1)))
}

/// Renames SQLite `-wal` and `-shm` sidecars alongside a moved database,
/// removing any stale destination sidecar when the source has none.
fn rename_db_sidecars(from: &Path, to: &Path, name: &str) -> io::Result<()> {
    for suffix in ["-wal", "-shm"] {
        let sidecar_path = with_suffix(from, suffix);
        let dest_sidecar = with_suffix(to, suffix);
        match rename_with_retry(&sidecar_path, &dest_sidecar) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Remove any stale sidecar from an earlier file so SQLite
                // never replays an unrelated WAL onto the moved DB.
                if let Err(remove_error) = remove_file_with_retry(&dest_sidecar)
                    && remove_error.kind() != io::ErrorKind::NotFound
                {
                    log_debug!("{name}: Could not delete stale {}: {remove_error}", dest_sidecar.display());
                }
            }
            Err(error) => {
                log_warn!("{name}: Could not move {}: {error}", sidecar_path.display());
                return Err(error);
            }
        }
    }
    Ok(())
}

/// When resuming inside an owned temp dir after the stream title or `-o`
/// template changed, renames the existing `*.f{itag}.sqlite` (plus sidecars)
/// or `*.f{itag}.ts` to the new base name so resuming continues instead of
/// starting over.
fn adopt_renamed_storage(data_file: &Path, database_path: &Path, name: &str) -> io::Result<()> {
    let (Some(dir), Some(itag)) = (data_file.parent(), itag_suffix(data_file)) else {
        return Ok(());
    };
    let [database, data] = find_unique_by_suffix(dir, [&format!("{itag}.sqlite"), &format!("{itag}.ts")])?;
    if let Some(found) = database {
        rename_with_retry(&found, database_path)?;
        rename_db_sidecars(&found, database_path, name)?;
        log_info!(
            "{name}: Found previous database {} under a different name; resuming as {}",
            found.display(),
            database_path.display()
        );
        return Ok(());
    }
    if let Some(found) = data {
        rename_with_retry(&found, data_file)?;
        log_info!(
            "{name}: Found previous data file {} under a different name; resuming as {}",
            found.display(),
            data_file.display()
        );
    }
    Ok(())
}

/// Runs blocking file work off the async threads.
async fn blocking(work: impl FnOnce() -> io::Result<()> + Send + 'static) -> io::Result<()> {
    spawn_blocking(work).await.unwrap_or_else(|error| Err(io::Error::other(error)))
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
    let database_exists = database_path.exists();
    let resume_db = state.fragments > 0 && database_exists;
    let resume_ts = state.fragments > 0 && !database_exists && data_file.exists();
    if resume_ts && let Some((sink, cur)) = TsSink::resume(data_file, &state, name).await? {
        if sqlite {
            log_info!("{name}: Resuming {} without SQLite, as it was started", data_file.display());
        }
        return Ok(Opened { sink: Sink::Ts(sink), cur, skip: Default::default(), state });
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
        let (mut skip, mut size) = sink.stored_and_size_async().await?;
        let mut fragments = skip.len() as u64;
        let cur = if fragments > 0 && state.fragments > 0 {
            log_info!("{name}: Resuming from {}: {fragments} fragment(s) stored", sink.path().display());
            state.start_frag
        } else {
            if fragments > 0 {
                // Unresumable database (e.g. reused temp dir whose state has 0
                // fragments): set it aside rather than splicing two runs.
                drop(sink);
                keep_existing_db(&database_path, name).await?;
                sink = DbSink::open_async(database_path, mode).await?;
                skip.clear();
                fragments = 0;
                size = 0;
            }
            let start = fresh_start();
            state.start_frag = start;
            start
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
    Ok(Opened { sink: Sink::Ts(sink), cur: start, skip: Default::default(), state })
}

/// Data that can't be resumed (its state file is missing, unreadable, or
/// doesn't match) is set aside as `{file}.old` rather than overwritten by
/// the new download. That only happens in a folder that is reused: the
/// other stream's state was still good, or the file is shorter than its
/// state says. With no usable state at all the run gets a new folder, and
/// the old one is left as it is.
async fn keep_existing_data(data_file: &Path, name: &str) -> io::Result<Option<PathBuf>> {
    let has_data = tokio::fs::metadata(data_file).await.is_ok_and(|metadata| metadata.len() > 0);
    if !has_data {
        return Ok(None);
    }
    let old_file = with_suffix(data_file, ".old");
    rename_with_retry_async(data_file.to_path_buf(), old_file.clone()).await?;
    log_warn!("{name}: {} has data that can't be resumed; kept it as {}", data_file.display(), old_file.display());
    Ok(Some(old_file))
}

pub(super) async fn keep_existing_db(database_path: &Path, name: &str) -> io::Result<()> {
    let Some(old_file) = keep_existing_data(database_path, name).await? else {
        return Ok(());
    };
    blocking({
        let (database_path, name) = (database_path.to_path_buf(), name.to_string());
        move || rename_db_sidecars(&database_path, &old_file, &name)
    })
    .await
}

/// A SQLite database ready to export to `.ts`, deferred until all streams finish.
pub struct PendingExport {
    database: DbSink,
    out: PathBuf,
    name: String,
    mode: u32,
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
        Self { database, out, name: "audio".into(), mode: 0o644 }
    }

    pub async fn export(self) -> Result<()> {
        let database_path = self.database.path().to_path_buf();
        let target = self.out.clone();
        let mode = self.mode;
        let database = self.database;
        // The export copies the whole stream; on a runtime thread it
        // would hold up the other stream's download.
        let exported = spawn_blocking(move || database.export(&target, mode))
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

    pub async fn push(&mut self, seq: u64, frag: Option<Fragment>, meta: MetaUpdate) -> Result<Vec<Event>> {
        match self {
            Sink::Ts(ts_sink) => Ok(ts_sink.push(seq, frag).await?),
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
            Sink::Db(database, out) => Ok(Some(PendingExport { database, out, name: name.to_string(), mode })),
        }
    }

    /// Cleans up buffered fragment files on abort without exporting SQLite.
    pub async fn abort(self) {
        if let Sink::Ts(mut ts_sink) = self {
            remove_frag_files(mem::take(&mut ts_sink.pending).into_values().flatten()).await;
            if let Err(error) = ts_sink.file.flush().await {
                log_debug!("Could not flush {} after storage error: {error}", ts_sink.path.display());
            }
        }
    }
}

#[cfg(test)]
mod tests;
