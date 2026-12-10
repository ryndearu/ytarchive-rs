use super::*;

fn video(id: &str) -> InputUrl {
    InputUrl::Video { id: id.into() }
}

fn channel(url: &str) -> InputUrl {
    InputUrl::Channel { live_url: url.into() }
}

#[test]
fn video_urls() {
    assert_eq!(parse_input_url("https://www.youtube.com/watch?v=abc&t=1").unwrap(), video("abc"));
    assert_eq!(parse_input_url("https://m.youtube.com/watch?v=abc").unwrap(), video("abc"));
    assert_eq!(parse_input_url("https://youtu.be/abc?si=x").unwrap(), video("abc"));
    assert_eq!(parse_input_url("https://youtu.be/abc/extra").unwrap(), video("abc"));
    assert_eq!(parse_input_url("https://youtube.com/live/abc?feature=share").unwrap(), video("abc"));
    assert_eq!(parse_input_url("https://youtube.com/live/abc/extra").unwrap(), video("abc"));
    assert_eq!(parse_input_url("https://youtube.com/shorts/abc").unwrap(), video("abc"));
    assert_eq!(parse_input_url("https://youtube.com/shorts/abc/extra").unwrap(), video("abc"));
    assert!(parse_input_url("https://youtube.com/watch?x=1").is_err());
    assert!(parse_input_url("https://example.com/watch?v=abc").is_err());
    assert!(parse_input_url("not a url").is_err());
}

#[test]
fn channel_urls() {
    assert_eq!(
        parse_input_url("https://www.youtube.com/@LofiGirl").unwrap(),
        channel("https://www.youtube.com/@LofiGirl/live")
    );
    assert_eq!(
        parse_input_url("https://www.youtube.com/@LofiGirl/streams").unwrap(),
        channel("https://www.youtube.com/@LofiGirl/live")
    );
    assert_eq!(
        parse_input_url("https://www.youtube.com/channel/UC123/videos?x=1").unwrap(),
        channel("https://www.youtube.com/channel/UC123/live")
    );
    assert_eq!(parse_input_url("https://youtube.com/c/Name/").unwrap(), channel("https://www.youtube.com/c/Name/live"));
    assert_eq!(
        parse_input_url("https://m.youtube.com/@LofiGirl").unwrap(),
        channel("https://www.youtube.com/@LofiGirl/live")
    );
    assert_eq!(
        parse_input_url("http://youtube.com/@LofiGirl").unwrap(),
        channel("https://www.youtube.com/@LofiGirl/live")
    );
}

#[test]
fn googlevideo_urls() {
    let cases = [
        (
            "query",
            "https://rr1---sn-x.googlevideo.com/videoplayback?id=abc.1&itag=299&noclen=1&sq=40&x=%2F",
            "https://rr1---sn-x.googlevideo.com/videoplayback?id=abc.1&itag=299&noclen=1&x=%2F&sq=1",
        ),
        (
            "path",
            "https://rr1---sn-x.googlevideo.com/videoplayback/id/abc.1/itag/299/noclen/1/sq/40",
            "https://rr1---sn-x.googlevideo.com/videoplayback/id/abc.1/itag/299/noclen/1/sq/1",
        ),
    ];
    for (name, raw, first) in cases {
        match parse_input_url(raw).unwrap() {
            InputUrl::GoogleVideo(input) => {
                assert_eq!((input.id.as_str(), input.itag), ("abc", 299), "{name}");
                assert_eq!(input.url.for_seq(1), first, "{name}");
            }
            other => panic!("{name}: {other:?}"),
        }
    }
}

#[test]
fn gvideo_validation() {
    let audio = "https://r.googlevideo.com/videoplayback?itag=140&noclen=1";
    let video = "https://r.googlevideo.com/videoplayback?itag=299&noclen=1";
    assert!(parse_gvideo_url(audio, DataType::Audio).is_ok());
    assert!(parse_gvideo_url(audio, DataType::Video).is_err());
    assert!(parse_gvideo_url(video, DataType::Audio).is_err());
    assert!(parse_gvideo_url("https://r.googlevideo.com/videoplayback?itag=299&clen=5", DataType::Video).is_err());
    assert!(parse_gvideo_url("https://example.com/?itag=299&noclen=1", DataType::Video).is_err());
    let path_style = "https://r.googlevideo.com/videoplayback/expire/1700000000/itag/299/noclen/1";
    let (url, itag) = parse_gvideo_url(path_style, DataType::Video).unwrap();
    assert_eq!((itag, url.expires_at()), (299, Some(1_700_000_000)), "path-style");
}
