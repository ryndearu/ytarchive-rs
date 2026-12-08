//! Top-level MP4 box ("atom") scanning and removal. ffmpeg rejects
//! concatenated fragments that repeat `sidx` (and, since 6.1, `ftyp`), so
//! those are stripped before writing.

use std::convert::Infallible;
use std::io::{self, Write};
use std::ops::Range;

/// Offset and length of each top-level box, in file order.
#[cfg(test)]
pub fn atoms(data: &[u8]) -> Vec<(&str, usize, usize)> {
    scan(data.len(), |ofs| data.get(ofs..ofs + 8)?.first_chunk().copied())
        .into_iter()
        .filter_map(|(_, ofs, len)| Some((std::str::from_utf8(data.get(ofs + 4..ofs + 8)?).unwrap_or(""), ofs, len)))
        .collect()
}

/// Top-level boxes of `total` bytes, reading each 8-byte box header with
/// `header_at`, so the data doesn't have to be in memory.
fn scan(total: usize, mut header_at: impl FnMut(usize) -> Option<[u8; 8]>) -> Vec<([u8; 4], usize, usize)> {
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
    let boxes = if names.is_empty() { Vec::new() } else { scan(total, header_at) };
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

/// Returns `data` without the named top-level boxes.
pub fn remove_atoms(data: &[u8], names: &[&str]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let Ok(()) = write_without(data, names, |part| {
        out.extend_from_slice(part);
        Ok::<_, Infallible>(())
    });
    out
}

/// Boxes to strip from a fragment: `sidx` always, `ftyp` except on the
/// first fragment written. `None` if it isn't MP4.
fn concat_strip(mime_type: &str, first: bool) -> Option<&'static [&'static str]> {
    // A blank MIME type is assumed to be MP4.
    if !(mime_type.ends_with("/mp4") || mime_type.is_empty()) {
        return None;
    }
    Some(if first { &["sidx"] } else { &["sidx", "ftyp"] })
}

pub fn strip_for_concat(data: &[u8], mime_type: &str, first: bool) -> Option<Vec<u8>> {
    concat_strip(mime_type, first).map(|names| remove_atoms(data, names))
}

/// Writes what `strip_for_concat` would return, without copying the
/// fragment first. Returns the bytes written.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(name: &str, payload: &[u8]) -> Vec<u8> {
        let mut bytes = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(name.as_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    fn sample() -> Vec<u8> {
        [mp4_box("ftyp", b"iso6"), mp4_box("sidx", b"xx"), mp4_box("moof", b"m"), mp4_box("mdat", b"data")].concat()
    }

    #[test]
    fn removes_boxes() {
        let data = sample();
        assert_eq!(
            strip_for_concat(&data, "video/mp4", false).unwrap(),
            [mp4_box("moof", b"m"), mp4_box("mdat", b"data")].concat()
        );
        assert_eq!(
            strip_for_concat(&data, "", true).unwrap(),
            [mp4_box("ftyp", b"iso6"), mp4_box("moof", b"m"), mp4_box("mdat", b"data")].concat()
        );
        assert!(strip_for_concat(&data, "video/webm", false).is_none());
    }

    #[test]
    fn malformed_input_is_left_alone() {
        let zero_len = [0u8, 0, 0, 0, b's', b'i', b'd', b'x', 1, 2, 3];
        assert_eq!(remove_atoms(&zero_len, &["sidx"]), zero_len);
        let truncated = [0u8, 0, 0, 99, b's', b'i', b'd', b'x'];
        assert_eq!(remove_atoms(&truncated, &["sidx"]), truncated);
        assert!(remove_atoms(&[], &["sidx"]).is_empty());
    }
}
