use super::*;

#[test]
fn sq_param() {
    let url = FragmentUrl::with_sq_param("https://x.googlevideo.com/videoplayback?itag=140&noclen=1&sq=55&a=%2F");
    assert_eq!(url.for_seq(7), "https://x.googlevideo.com/videoplayback?itag=140&noclen=1&a=%2F&sq=7");
    assert_eq!(url.base(), "https://x.googlevideo.com/videoplayback?itag=140&noclen=1&a=%2F");
    assert_eq!(url.referer().and_then(|value| value.to_str().ok()), Some("https://x.googlevideo.com/"));
    assert!(url.is_fragmented());

    let path_style = "https://x.googlevideo.com/videoplayback/expire/1700000000/itag/299/sq/40/noclen/1?a=b&sq=3";
    let url = FragmentUrl::with_sq_param(path_style);
    assert_eq!(
        url.for_seq(7),
        "https://x.googlevideo.com/videoplayback/expire/1700000000/itag/299/noclen/1/sq/7?a=b",
        "path style"
    );
    assert_eq!(url.base(), "https://x.googlevideo.com/videoplayback/expire/1700000000/itag/299/noclen/1?a=b");
    assert_eq!(url.expires_at(), Some(1_700_000_000), "path style");
    assert!(url.is_fragmented(), "path style");
}

#[test]
fn expiry() {
    let url = FragmentUrl::with_sq_param("https://h/videoplayback?expire=1700000000&itag=140");
    assert_eq!(url.expires_at(), Some(1_700_000_000));
    assert!(!url.is_expired(1_699_999_999));
    assert!(url.is_expired(1_700_000_000));
    let never = FragmentUrl::with_sq_param("https://h/videoplayback?itag=140");
    assert_eq!(never.expires_at(), None);
}
