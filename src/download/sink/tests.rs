use std::fs;

use super::*;
use crate::test_http::TestDir;

/// A `.ts` resumed after YouTube stopped serving its next fragments starts
/// at the oldest one it still serves, counting the rest as skipped.
#[tokio::test]
async fn resumed_start_skips_expired_fragments() {
    let dir = TestDir::new("sink-skip");
    let data_file = dir.join("out.f140.ts");
    fs::write(&data_file, b"abc").unwrap();
    let state = DownloadState { start_frag: 0, fragments: 3, size: 3, ..Default::default() };
    let mut opened = open(false, &data_file, state, || 0, 0o644, false, "audio").await.unwrap();
    assert_eq!(opened.cur, 3);
    assert_eq!(opened.skip_before(10), Some((3, 7)));
    assert_eq!((opened.cur, opened.state.skipped), (10, 7));
    assert_eq!(opened.skip_before(5), None);
    let Sink::Ts(sink) = &mut opened.sink else { panic!("expected a .ts sink") };
    assert_eq!(sink.push(10, None).await.unwrap(), [Event::Gap(10)]);
}

fn mp4_box(name: &str, payload: &[u8]) -> Vec<u8> {
    let mut bytes = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    bytes.extend_from_slice(name.as_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn concat(data: &[u8], mime_type: &str, first: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let written = write_for_concat(&mut out, data, mime_type, first).unwrap();
    assert_eq!(written, out.len() as u64);
    out
}

#[test]
fn removes_boxes() {
    let data =
        [mp4_box("ftyp", b"iso6"), mp4_box("sidx", b"xx"), mp4_box("moof", b"m"), mp4_box("mdat", b"data")].concat();
    assert_eq!(concat(&data, "video/mp4", false), [mp4_box("moof", b"m"), mp4_box("mdat", b"data")].concat());
    assert_eq!(
        concat(&data, "", true),
        [mp4_box("ftyp", b"iso6"), mp4_box("moof", b"m"), mp4_box("mdat", b"data")].concat()
    );
    assert_eq!(concat(&data, "video/webm", false), data);
}

#[test]
fn malformed_input_is_left_alone() {
    let zero_len = [0u8, 0, 0, 0, b's', b'i', b'd', b'x', 1, 2, 3];
    assert_eq!(concat(&zero_len, "video/mp4", true), zero_len);
    let truncated = [0u8, 0, 0, 99, b's', b'i', b'd', b'x'];
    assert_eq!(concat(&truncated, "video/mp4", true), truncated);
    assert!(concat(&[], "video/mp4", true).is_empty());
}
