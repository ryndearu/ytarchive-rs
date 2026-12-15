//! Writes the stored fragments in order to the `.ts` file.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use rusqlite::blob::Blob;
use rusqlite::types::ValueRef;
use rusqlite::{MAIN_DB, params};

use super::DbSink;
use crate::download::sink::{concat_ranges, write_for_concat};
use crate::error::Result;
use crate::log_debug;
use crate::util::{apply_mode, lock, remove_file_with_retry};

/// Smaller than most fragments, so `BufWriter` writes them directly instead of
/// copying them into its buffer first (1 MiB was 7–13% slower).
const EXPORT_BUFFER: usize = 128 * 1024;

/// Larger rows are read in parts: loading one whole makes SQLite allocate and
/// fill a buffer its size for every fragment.
const STREAM_ABOVE: i64 = 1024 * 1024;

impl DbSink {
    /// Writes all stored fragments in order to `out` (replacing it). The
    /// first fragment keeps its `ftyp` box. Returns (fragments, bytes).
    /// Deletes a partial `out` if writing fails.
    pub fn export(&self, out: &Path, mode: u32) -> Result<(u64, u64)> {
        let res = self.write_export(out, mode);
        if res.is_err()
            && let Err(error) = remove_file_with_retry(out)
            && error.kind() != io::ErrorKind::NotFound
        {
            log_debug!("Could not delete the partial export {}: {error}", out.display());
        }
        res
    }

    fn write_export(&self, out: &Path, mode: u32) -> Result<(u64, u64)> {
        let mut file = BufWriter::with_capacity(EXPORT_BUFFER, File::create(out)?);
        apply_mode(out, mode);
        let conn = lock(&self.conn);
        // `data` is NULL for rows to stream; `length` doesn't read the blob.
        let mut stmt =
            conn.prepare("SELECT seq, mime, CASE WHEN length(data) <= ?1 THEN data END FROM segments ORDER BY seq")?;
        let mut rows = stmt.query(params![STREAM_ABOVE])?;
        let mut blob: Option<Blob> = None;
        let mut chunk = vec![0u8; EXPORT_BUFFER];
        let (mut count, mut bytes) = (0u64, 0u64);
        while let Some(row) = rows.next()? {
            // Borrowed from SQLite's row buffer: no copy per fragment.
            let mime = row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
            let first = count == 0;
            bytes += match row.get_ref(2)? {
                ValueRef::Blob(raw) => write_for_concat(&mut file, raw, mime, first)?,
                _ => {
                    let seq: i64 = row.get(0)?;
                    let reader = match blob.as_mut() {
                        Some(open) => {
                            open.reopen(seq)?;
                            open
                        }
                        None => blob.insert(conn.blob_open(MAIN_DB, "segments", "data", seq, true)?),
                    };
                    write_blob(&mut file, reader, mime, first, &mut chunk)?
                }
            };
            count += 1;
        }
        file.flush()?;
        Ok((count, bytes))
    }
}

/// `write_for_concat` for a row read in `chunk`-sized parts.
fn write_blob(out: &mut impl Write, blob: &Blob, mime: &str, first: bool, chunk: &mut [u8]) -> Result<u64> {
    let ranges = concat_ranges(blob.len(), mime, first, |ofs| {
        let mut header = [0u8; 8];
        blob.read_at_exact(&mut header, ofs).ok().map(|()| header)
    });
    let mut written = 0;
    for range in ranges {
        let mut pos = range.start;
        while pos < range.end {
            let Some(part) = chunk.get_mut(..(range.end - pos).min(EXPORT_BUFFER)) else { break };
            blob.read_at_exact(part, pos)?;
            out.write_all(part)?;
            pos += part.len();
            written += part.len() as u64;
        }
    }
    Ok(written)
}
