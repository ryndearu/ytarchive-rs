use super::*;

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
