//! In-order `.ts` writer (default storage): appends fragments in sequence
//! order, buffering out-of-order arrivals in memory or as temp files.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::mem;
use std::path::{Path, PathBuf};

use bytes::Bytes;
use tokio::task::spawn_blocking;

use super::Event;
use crate::mp4_atoms::write_for_concat;
use crate::types::{DownloadState, FragData, Fragment};
use crate::util::{apply_file_mode, remove_file_with_retry};
use crate::{log_debug, log_info, log_warn};

/// Default storage: fragments appended in sequence order to the `.ts` file;
/// out-of-order arrivals wait in memory (or as temp files) until their turn.
pub struct TsSink {
    pub(super) file: Option<File>,
    pub(super) path: PathBuf,
    next_write: u64,
    /// True once at least one fragment has been written, so only the first
    /// written fragment keeps its `ftyp` box even if `start_frag` was skipped.
    wrote_any: bool,
    pub(super) pending: BTreeMap<u64, Option<Fragment>>,
    /// Bytes of `pending` held in memory (fragment files don't count).
    pub(super) waiting_bytes: u64,
}

fn memory_bytes(entry: Option<&Fragment>) -> u64 {
    match entry.map(|fragment| &fragment.data) {
        Some(FragData::Memory(bytes)) => bytes.len() as u64,
        _ => 0,
    }
}

pub async fn fragment_bytes(data: &FragData) -> io::Result<Bytes> {
    match data {
        // Shares the downloaded buffer instead of copying it.
        FragData::Memory(bytes) => Ok(bytes.clone()),
        FragData::File(path) => {
            let path = path.clone();
            spawn_blocking(move || fs::read(&path).map(Bytes::from))
                .await
                .unwrap_or_else(|error| Err(io::Error::other(error)))
        }
    }
}

/// `remove_frag_file` for many fragments, on one blocking thread.
pub async fn remove_frag_files(fragments: impl IntoIterator<Item = Fragment>) {
    let paths: Vec<PathBuf> = fragments
        .into_iter()
        .filter_map(|fragment| match fragment.data {
            FragData::File(path) => Some(path),
            FragData::Memory(_) => None,
        })
        .collect();
    if paths.is_empty() {
        return;
    }
    let removed = spawn_blocking(move || {
        for path in paths {
            delete_frag_path(&path);
        }
    })
    .await;
    if let Err(error) = removed {
        log_debug!("Could not delete fragment files: {error}");
    }
}

fn delete_frag_path(path: &Path) {
    if let Err(error) = remove_file_with_retry(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        log_debug!("Could not delete the fragment file {}: {error}", path.display());
    }
}

pub async fn remove_frag_file(data: &FragData) {
    let FragData::File(path) = data else {
        return;
    };
    let removed = spawn_blocking({
        let path = path.clone();
        move || delete_frag_path(&path)
    })
    .await;
    if let Err(error) = removed {
        log_debug!("Could not delete the fragment file {}: {error}", path.display());
    }
}

fn write_batch(
    mut file: File,
    batch: Vec<(u64, Option<Fragment>)>,
    mut wrote_any: bool,
) -> (File, bool, Vec<Event>, Option<(u64, io::Error)>) {
    let mut events = Vec::with_capacity(batch.len());
    for (seq, entry) in batch {
        let Some(frag) = entry else {
            events.push(Event::Gap(seq));
            continue;
        };
        let written = match &frag.data {
            FragData::Memory(raw) => write_for_concat(&mut file, raw, frag.mime_type.is_mp4(), !wrote_any),
            FragData::File(path) => {
                let res = fs::read(path)
                    .and_then(|raw| write_for_concat(&mut file, &raw, frag.mime_type.is_mp4(), !wrote_any));
                delete_frag_path(path);
                res
            }
        };
        match written {
            Ok(bytes) => {
                wrote_any = true;
                events.push(Event::Wrote(bytes));
            }
            Err(error) => return (file, wrote_any, events, Some((seq, error))),
        }
    }
    (file, wrote_any, events, None)
}

impl TsSink {
    /// Continues the file from `state` if it is consistent, else returns
    /// `None` so the caller starts fresh.
    pub async fn resume(path: &Path, state: &DownloadState, name: &str) -> io::Result<Option<(Self, u64)>> {
        let size = state.size;
        let opened = spawn_blocking({
            let path = path.to_path_buf();
            move || -> io::Result<Option<File>> {
                let mut file = match OpenOptions::new().write(true).open(&path) {
                    Ok(file) => file,
                    Err(error) => return Err(error),
                };
                let len = file.metadata()?.len();
                if len < size {
                    return Ok(None);
                }
                if len > size {
                    // Drop anything written after the last saved state.
                    file.set_len(size)?;
                }
                file.seek(SeekFrom::End(0))?;
                Ok(Some(file))
            }
        })
        .await
        .unwrap_or_else(|error| Err(io::Error::other(error)));

        match opened {
            Ok(Some(file)) => {
                let cur = state.start_frag + state.fragments + state.skipped;
                log_info!("{name}: Resuming download from sequence {cur}");
                Ok(Some((Self::new(file, path, cur, state.fragments > 0), cur)))
            }
            Ok(None) => {
                log_warn!("{name}: {} is smaller than the saved state; starting from the beginning", path.display());
                Ok(None)
            }
            Err(error) => {
                log_warn!("{name}: Failed to open {} to resume download: {error}", path.display());
                log_warn!("{name}: Will start from the beginning");
                Ok(None)
            }
        }
    }

    pub async fn create(path: &Path, start: u64, mode: u32) -> io::Result<Self> {
        let file = spawn_blocking({
            let path = path.to_path_buf();
            move || -> io::Result<File> {
                let file = File::create(&path)?;
                apply_file_mode(&file, &path, mode);
                Ok(file)
            }
        })
        .await
        .unwrap_or_else(|error| Err(io::Error::other(error)))?;
        Ok(Self::new(file, path, start, false))
    }

    fn new(file: File, path: &Path, next_write: u64, wrote_any: bool) -> Self {
        Self {
            file: Some(file),
            path: path.to_path_buf(),
            next_write,
            wrote_any,
            pending: BTreeMap::new(),
            waiting_bytes: 0,
        }
    }

    /// Only before anything is pushed.
    pub fn skip_to(&mut self, sequence: u64) {
        self.next_write = sequence;
    }

    /// Queues `frag` (`None` = given up) and writes everything now in order.
    #[cfg(test)]
    pub async fn push(&mut self, seq: u64, frag: Option<Fragment>) -> io::Result<Vec<Event>> {
        self.push_batch(vec![(seq, frag)]).await
    }

    /// Queues `items` and writes all contiguous in-order fragments in a single
    /// blocking I/O hop.
    pub async fn push_batch(&mut self, items: Vec<(u64, Option<Fragment>)>) -> io::Result<Vec<Event>> {
        let mut batch = Vec::with_capacity(items.len());
        for (seq, frag) in items {
            // Fast path: in-order arrival with nothing queued skips BTreeMap entirely.
            if seq == self.next_write && self.pending.is_empty() {
                batch.push((seq, frag));
                self.next_write += 1;
                continue;
            }
            self.waiting_bytes += memory_bytes(frag.as_ref());
            if let Some(replaced) = self.pending.insert(seq, frag) {
                self.waiting_bytes = self.waiting_bytes.saturating_sub(memory_bytes(replaced.as_ref()));
            }
            while let Some(entry) = self.pending.remove(&self.next_write) {
                self.waiting_bytes = self.waiting_bytes.saturating_sub(memory_bytes(entry.as_ref()));
                batch.push((self.next_write, entry));
                self.next_write += 1;
            }
        }
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        if batch.iter().all(|(_, entry)| entry.is_none()) {
            return Ok(batch.into_iter().map(|(seq, _)| Event::Gap(seq)).collect());
        }
        let file = self.file.take().ok_or_else(|| io::Error::other("ts file already closed"))?;
        let wrote_any = self.wrote_any;
        let (file, wrote_any, events, err) =
            spawn_blocking(move || write_batch(file, batch, wrote_any)).await.map_err(io::Error::other)?;
        self.file = Some(file);
        self.wrote_any = wrote_any;
        if let Some((failed_seq, error)) = err {
            log_warn!("Error writing fragment {failed_seq} to {}: {error}", self.path.display());
            return Err(error);
        }
        Ok(events)
    }

    /// Finishes writing; returns how many downloaded fragments never got
    /// written (stuck behind a gap when the download stopped).
    pub async fn finish(mut self) -> io::Result<usize> {
        let leftover: Vec<Fragment> = mem::take(&mut self.pending).into_values().flatten().collect();
        let count = leftover.len();
        remove_frag_files(leftover).await;
        drop(self.file);
        Ok(count)
    }
}
