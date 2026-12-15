//! In-order `.ts` writer (default storage): appends fragments in sequence
//! order, buffering out-of-order arrivals in memory or as temp files, and
//! stripping the MP4 boxes that keep fragments from concatenating.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, SeekFrom, Write};
use std::mem;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use tokio::io::AsyncSeekExt;
use tokio::task::spawn_blocking;

use super::Event;
use crate::types::{DownloadState, FragData, Fragment};
use crate::util::{apply_mode, remove_file_with_retry};
use crate::{log_debug, log_info, log_warn};

/// Default storage: fragments appended in sequence order to the `.ts` file;
/// out-of-order arrivals wait in memory (or as temp files) until their turn.
pub struct TsSink {
    /// Written only on the blocking pool, unbuffered, so a write error is
    /// reported for the fragment that caused it.
    file: Arc<File>,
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
        FragData::File(path) => Ok(tokio::fs::read(path).await?.into()),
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
            if let Err(error) = remove_file_with_retry(&path)
                && error.kind() != io::ErrorKind::NotFound
            {
                log_debug!("Could not delete the fragment file {}: {error}", path.display());
            }
        }
    })
    .await;
    if let Err(error) = removed {
        log_debug!("Could not delete fragment files: {error}");
    }
}

pub async fn remove_frag_file(data: &FragData) {
    let FragData::File(path) = data else {
        return;
    };
    let removed = spawn_blocking({
        let path = path.clone();
        move || remove_file_with_retry(&path)
    })
    .await
    .unwrap_or_else(|error| Err(io::Error::other(error)));
    if let Err(error) = removed
        && error.kind() != io::ErrorKind::NotFound
    {
        log_debug!("Could not delete the fragment file {}: {error}", path.display());
    }
}

impl TsSink {
    /// Continues the file from `state` if it is consistent, else returns
    /// `None` so the caller starts fresh.
    pub async fn resume(path: &Path, state: &DownloadState, name: &str) -> io::Result<Option<(Self, u64)>> {
        match tokio::fs::OpenOptions::new().read(true).write(true).open(path).await {
            Ok(mut file) => {
                if file.metadata().await?.len() < state.size {
                    log_warn!(
                        "{name}: {} is smaller than the saved state; starting from the beginning",
                        path.display()
                    );
                    return Ok(None);
                }
                // Drop anything written after the last saved state.
                file.set_len(state.size).await?;
                file.seek(SeekFrom::End(0)).await?;
                let cur = state.start_frag + state.fragments + state.skipped;
                log_info!("{name}: Resuming download from sequence {cur}");
                Ok(Some((Self::new(file.into_std().await, path, cur, state.fragments > 0), cur)))
            }
            Err(error) => {
                log_warn!("{name}: Failed to open {} to resume download: {error}", path.display());
                log_warn!("{name}: Will start from the beginning");
                Ok(None)
            }
        }
    }

    pub async fn create(path: &Path, start: u64, mode: u32) -> io::Result<Self> {
        let file = tokio::fs::File::create(path).await?;
        apply_mode(path, mode);
        Ok(Self::new(file.into_std().await, path, start, false))
    }

    fn new(file: File, path: &Path, next_write: u64, wrote_any: bool) -> Self {
        Self {
            file: Arc::new(file),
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
    pub async fn push(&mut self, seq: u64, frag: Option<Fragment>) -> io::Result<Vec<Event>> {
        self.waiting_bytes += memory_bytes(frag.as_ref());
        if let Some(replaced) = self.pending.insert(seq, frag) {
            self.waiting_bytes = self.waiting_bytes.saturating_sub(memory_bytes(replaced.as_ref()));
        }
        let mut events = Vec::new();
        while let Some(entry) = self.pending.remove(&self.next_write) {
            self.waiting_bytes = self.waiting_bytes.saturating_sub(memory_bytes(entry.as_ref()));
            let Some(frag) = entry else {
                events.push(Event::Gap(self.next_write));
                self.next_write += 1;
                continue;
            };
            let written = spawn_blocking({
                let file = Arc::clone(&self.file);
                let data = frag.data.clone();
                let mime_type = frag.mime_type.clone();
                let first = !self.wrote_any;
                move || {
                    let read;
                    let bytes = match &data {
                        FragData::Memory(bytes) => bytes.as_ref(),
                        FragData::File(path) => {
                            read = std::fs::read(path)?;
                            read.as_slice()
                        }
                    };
                    write_for_concat(&mut &*file, bytes, mime_type.as_str(), first)
                }
            })
            .await
            .unwrap_or_else(|error| Err(io::Error::other(error)));
            remove_frag_file(&frag.data).await;
            match written {
                Ok(bytes) => {
                    self.wrote_any = true;
                    events.push(Event::Wrote(bytes));
                }
                Err(error) => {
                    log_warn!("Error writing fragment {} to {}: {error}", self.next_write, self.path.display());
                    return Err(error);
                }
            }
            self.next_write += 1;
        }
        Ok(events)
    }

    /// Flushes; returns how many downloaded fragments never got written
    /// (stuck behind a gap when the download stopped).
    pub async fn finish(mut self) -> io::Result<usize> {
        let leftover: Vec<Fragment> = mem::take(&mut self.pending).into_values().flatten().collect();
        let count = leftover.len();
        remove_frag_files(leftover).await;
        Ok(count)
    }
}

/// Top-level MP4 boxes of `total` bytes, reading each 8-byte box header with
/// `header_at`, so the data doesn't have to be in memory.
fn scan_boxes(total: usize, mut header_at: impl FnMut(usize) -> Option<[u8; 8]>) -> Vec<([u8; 4], usize, usize)> {
    let mut out = Vec::new();
    let mut ofs = 0usize;
    while ofs + 8 <= total
        && let Some(header) = header_at(ofs)
    {
        let (size, name) = header.split_at(4);
        let len = size.try_into().map_or(0, u32::from_be_bytes) as usize;
        // len 0 ("to end of file") and len 1 (64-bit size) aren't used in
        // these fragments; stop rather than loop forever as Go could.
        if len < 8 || ofs + len > total {
            break;
        }
        // A non-UTF-8 name (e.g. `©nam`) can't be one we strip, but the
        // boxes after it still can.
        out.push((name.try_into().unwrap_or_default(), ofs, len));
        ofs += len;
    }
    out
}

/// The byte ranges of `total` bytes that remain without the named top-level
/// boxes.
fn kept_ranges(total: usize, names: &[&str], header_at: impl FnMut(usize) -> Option<[u8; 8]>) -> Vec<Range<usize>> {
    let mut kept = Vec::new();
    let mut pos = 0;
    let boxes = if names.is_empty() { Vec::new() } else { scan_boxes(total, header_at) };
    for (name, ofs, len) in boxes {
        if names.iter().any(|wanted| wanted.as_bytes() == name) {
            if ofs > pos {
                kept.push(pos..ofs);
            }
            pos = ofs + len;
        }
    }
    kept.push(pos..total);
    kept
}

/// Passes `data` to `write` in parts, without the named top-level boxes.
fn write_without<E>(data: &[u8], names: &[&str], mut write: impl FnMut(&[u8]) -> Result<(), E>) -> Result<(), E> {
    for range in kept_ranges(data.len(), names, |ofs| data.get(ofs..ofs + 8)?.first_chunk().copied()) {
        write(data.get(range).unwrap_or_default())?;
    }
    Ok(())
}

/// Boxes to strip from a fragment: `sidx` always, `ftyp` except on the
/// first fragment written, because ffmpeg rejects concatenated fragments
/// that repeat `sidx` (and, since 6.1, `ftyp`). `None` if it isn't MP4.
fn concat_strip(mime_type: &str, first: bool) -> Option<&'static [&'static str]> {
    // A blank MIME type is assumed to be MP4.
    if !(mime_type.ends_with("/mp4") || mime_type.is_empty()) {
        return None;
    }
    Some(if first { &["sidx"] } else { &["sidx", "ftyp"] })
}

/// Writes `data` without the boxes `concat_strip` names, in parts, so the
/// fragment is never copied. Returns the bytes written.
pub fn write_for_concat(out: &mut impl Write, data: &[u8], mime_type: &str, first: bool) -> io::Result<u64> {
    let mut written = 0;
    write_without(data, concat_strip(mime_type, first).unwrap_or_default(), |part| {
        written += part.len() as u64;
        out.write_all(part)
    })?;
    Ok(written)
}

/// The byte ranges `write_for_concat` would write, for a fragment of `total`
/// bytes read in parts through `header_at`.
pub fn concat_ranges(
    total: usize,
    mime_type: &str,
    first: bool,
    header_at: impl FnMut(usize) -> Option<[u8; 8]>,
) -> Vec<Range<usize>> {
    kept_ranges(total, concat_strip(mime_type, first).unwrap_or_default(), header_at)
}
