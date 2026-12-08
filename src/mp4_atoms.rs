//! Top-level MP4 box ("atom") scanning and removal. ffmpeg rejects
//! concatenated fragments that repeat `sidx` (and, since 6.1, `ftyp`), so
//! those are stripped before writing.

use std::io::{self, Write};

/// Offset and length of each top-level box, in file order.
#[cfg(test)]
pub fn atoms(data: &[u8]) -> Vec<(&str, usize, usize)> {
    let mut out = Vec::new();
    let mut ofs = 0usize;
    while let Some((size, name)) = data.get(ofs..ofs + 8).and_then(|header| header.split_first_chunk::<4>()) {
        let len = u32::from_be_bytes(*size) as usize;
        // len 0 ("to end of file") and len 1 (64-bit size) aren't used in
        // these fragments; stop rather than loop forever as Go could.
        if len < 8 || ofs + len > data.len() {
            break;
        }
        out.push((std::str::from_utf8(name).unwrap_or(""), ofs, len));
        ofs += len;
    }
    out
}

/// Writes `data` without `sidx` (and without `ftyp` when `!first`) if `is_mp4`,
/// without copying the fragment first. Returns the bytes written.
pub fn write_for_concat(out: &mut impl Write, data: &[u8], is_mp4: bool, first: bool) -> io::Result<u64> {
    if !is_mp4 {
        out.write_all(data)?;
        return Ok(data.len() as u64);
    }
    let mut written = 0u64;
    let mut pos = 0usize;
    let mut ofs = 0usize;
    while let Some((size, name)) = data.get(ofs..ofs + 8).and_then(|header| header.split_first_chunk::<4>()) {
        let len = u32::from_be_bytes(*size) as usize;
        if len < 8 || ofs + len > data.len() {
            break;
        }
        if name == b"sidx" || (!first && name == b"ftyp") {
            if ofs > pos {
                let part = data.get(pos..ofs).unwrap_or_default();
                out.write_all(part)?;
                written += part.len() as u64;
            }
            pos = ofs + len;
        }
        ofs += len;
    }
    let tail = data.get(pos..).unwrap_or_default();
    if !tail.is_empty() {
        out.write_all(tail)?;
        written += tail.len() as u64;
    }
    Ok(written)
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

    fn strip(data: &[u8], is_mp4: bool, first: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let written = write_for_concat(&mut out, data, is_mp4, first).unwrap();
        assert_eq!(written, out.len() as u64);
        out
    }

    #[test]
    fn removes_boxes() {
        let data = [mp4_box("ftyp", b"iso6"), mp4_box("sidx", b"xx"), mp4_box("moof", b"m"), mp4_box("mdat", b"data")]
            .concat();
        assert_eq!(strip(&data, true, false), [mp4_box("moof", b"m"), mp4_box("mdat", b"data")].concat());
        assert_eq!(
            strip(&data, true, true),
            [mp4_box("ftyp", b"iso6"), mp4_box("moof", b"m"), mp4_box("mdat", b"data")].concat()
        );
        assert_eq!(strip(&data, false, false), data);
    }

    #[test]
    fn malformed_input_is_left_alone() {
        let zero_len = [0u8, 0, 0, 0, b's', b'i', b'd', b'x', 1, 2, 3];
        assert_eq!(strip(&zero_len, true, true), zero_len);
        let truncated = [0u8, 0, 0, 99, b's', b'i', b'd', b'x'];
        assert_eq!(strip(&truncated, true, true), truncated);
        assert!(strip(&[], true, true).is_empty());
    }
}
