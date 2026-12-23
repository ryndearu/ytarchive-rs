use std::borrow::Cow;

use crate::error::{Error, Result};
use crate::types::{AUDIO_ITAG, DataType, FragmentUrl, gvideo_param};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleVideoInput {
    pub id: String,
    pub itag: u32,
    pub url: FragmentUrl,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputUrl {
    /// A specific video: watch, youtu.be, /live/ID, /shorts/ID, /embed/ID.
    Video { id: String },
    /// A channel; `live_url` is the channel's `/live` page, which resolves to
    /// whatever the channel is currently streaming or has scheduled.
    Channel { live_url: String },
    /// A direct googlevideo fragment URL.
    GoogleVideo(Box<GoogleVideoInput>),
}

impl InputUrl {
    pub fn page_url(&self) -> String {
        match self {
            InputUrl::Video { id } => watch_url(id),
            InputUrl::Channel { live_url } => live_url.clone(),
            InputUrl::GoogleVideo(input) => watch_url(&input.id),
        }
    }
}

pub fn watch_url(video_id: &str) -> String {
    format!("https://www.youtube.com/watch?v={video_id}")
}

const CHANNEL_PREFIXES: &[&str] = &["/channel/", "/c/", "/user/", "/@"];
const VIDEO_ID_LEN: usize = 11;

fn is_video_id(text: &str) -> bool {
    text.len() == VIDEO_ID_LEN && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Looking up a mistyped or cut-off ID would fail only after several tries.
fn video(id: &str) -> Result<InputUrl> {
    if is_video_id(id) {
        return Ok(InputUrl::Video { id: id.to_string() });
    }
    Err(Error::InvalidArg(format!(
        "'{id}' is not a video ID, which has {VIDEO_ID_LEN} characters (letters, digits, '-', and '_')"
    )))
}

/// The full URL for a short form: `@name`, a video ID, or a YouTube URL
/// without `https://`.
fn complete_url(raw: &str) -> Cow<'_, str> {
    let host = raw.split(['/', '?']).next().unwrap_or("").to_ascii_lowercase();
    if raw.starts_with('@') {
        Cow::Owned(format!("https://www.youtube.com/{raw}"))
    } else if host == "youtube.com" || host == "youtu.be" || host.ends_with(".youtube.com") {
        Cow::Owned(format!("https://{raw}"))
    } else if is_video_id(raw) {
        Cow::Owned(watch_url(raw))
    } else {
        Cow::Borrowed(raw)
    }
}

pub fn parse_input_url(raw: &str) -> Result<InputUrl> {
    let raw = &*complete_url(raw.trim());
    let parsed =
        reqwest::Url::parse(raw).map_err(|error| Error::InvalidArg(format!("invalid URL '{raw}': {error}")))?;
    let host = parsed.host_str().unwrap_or("");
    let host = host.strip_prefix("www.").or_else(|| host.strip_prefix("m.")).unwrap_or(host);
    let path = parsed.path();
    let lower_path = path.to_ascii_lowercase();

    if host == "youtube.com" {
        if lower_path.starts_with("/watch") {
            let id = query_param(&parsed, "v")
                .filter(|value| !value.is_empty())
                .ok_or_else(|| Error::InvalidArg("youtube URL missing video ID".into()))?;
            return video(&id);
        }
        if CHANNEL_PREFIXES.iter().any(|prefix| lower_path.starts_with(prefix)) {
            // Keep only the channel part (/@name, /channel/ID, ...) and append /live,
            // dropping sub pages like /streams or /videos. Normalize the origin to
            // desktop HTTPS so mobile links (m.youtube.com) still serve desktop /streams.
            let mut segs = path.trim_matches('/').split('/');
            let first = segs.next().unwrap_or("");
            let name = if first.starts_with('@') { first.get(1..) } else { segs.next() }.unwrap_or("");
            if name.is_empty() {
                return Err(Error::InvalidArg("youtube channel URL is missing a handle or channel ID".into()));
            }
            let channel_path = if first.starts_with('@') { format!("/{first}") } else { format!("/{first}/{name}") };
            return Ok(InputUrl::Channel { live_url: format!("https://www.youtube.com{channel_path}/live") });
        }
        // An embedded player for whatever the channel streams, not a video ID.
        if lower_path.trim_end_matches('/') == "/embed/live_stream" {
            let channel = query_param(&parsed, "channel")
                .filter(|value| !value.is_empty())
                .ok_or_else(|| Error::InvalidArg("youtube embed URL is missing the channel ID".into()))?;
            return Ok(InputUrl::Channel { live_url: format!("https://www.youtube.com/channel/{channel}/live") });
        }
        for prefix in ["/live/", "/shorts/", "/embed/"] {
            if lower_path.starts_with(prefix) {
                let id = path
                    .get(prefix.len()..)
                    .and_then(|rest| rest.trim_start_matches('/').split('/').next())
                    .unwrap_or("");
                if id.is_empty() {
                    break;
                }
                return video(id);
            }
        }
    } else if host == "youtu.be" {
        let id = path.trim_start_matches('/').split('/').next().unwrap_or("");
        if !id.is_empty() {
            return video(id);
        }
    } else if host.ends_with(".googlevideo.com") {
        let itag = parse_itag(&parsed)?;
        let data_type = if itag == AUDIO_ITAG { DataType::Audio } else { DataType::Video };
        let (url, itag) = parse_gvideo_url(raw, data_type)?;
        let id = gvideo_param(&parsed, "id").unwrap_or_default();
        // The id parameter looks like `VIDEOID.N`.
        let id = id.rsplit_once('.').map_or(id.as_ref(), |(value, _)| value);
        // It becomes part of file and folder names.
        let id = id.replace(|character: char| !character.is_ascii_alphanumeric() && character != '-', "_");
        return Ok(InputUrl::GoogleVideo(Box::new(GoogleVideoInput { id, itag, url })));
    }

    Err(Error::InvalidArg("the provided URL is not a known valid YouTube URL".into()))
}

pub fn parse_gvideo_url(raw: &str, data_type: DataType) -> Result<(FragmentUrl, u32)> {
    let parsed = reqwest::Url::parse(raw.trim())
        .map_err(|error| Error::InvalidArg(format!("error parsing Google Video URL: {error}")))?;
    let host = parsed.host_str().unwrap_or("");
    if !host.ends_with(".googlevideo.com") {
        return Err(Error::InvalidArg("not a Google Video URL".into()));
    }
    let itag = parse_itag(&parsed)?;
    if gvideo_param(&parsed, "noclen").is_none() {
        return Err(Error::InvalidArg("given Google Video URL is not for a fragmented stream".into()));
    }
    match data_type {
        DataType::Audio if itag != AUDIO_ITAG => Err(Error::InvalidArg(
            "given audio URL does not have the audio itag; make sure you set the correct URL(s)".into(),
        )),
        DataType::Video if itag == AUDIO_ITAG => Err(Error::InvalidArg(
            "given video URL has the audio itag set; make sure you set the correct URL(s)".into(),
        )),
        _ => Ok((FragmentUrl::with_sq_param(raw.trim()), itag)),
    }
}

fn parse_itag(url: &reqwest::Url) -> Result<u32> {
    gvideo_param(url, "itag")
        .and_then(|text| text.parse().ok())
        .filter(|itag| *itag > 0)
        .ok_or_else(|| Error::InvalidArg("error parsing itag parameter of Google Video URL".into()))
}

fn query_param(url: &reqwest::Url, key: &str) -> Option<String> {
    url.query_pairs().find(|(name, _)| name == key).map(|(_, value)| value.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(id: &str) -> InputUrl {
        InputUrl::Video { id: id.into() }
    }

    fn channel(url: &str) -> InputUrl {
        InputUrl::Channel { live_url: url.into() }
    }

    #[test]
    fn video_urls() {
        for url in [
            "https://www.youtube.com/watch?v=a1b2-C3_d4e&t=1",
            "https://m.youtube.com/watch?v=a1b2-C3_d4e",
            "https://youtu.be/a1b2-C3_d4e/extra?si=x",
            "https://youtube.com/live/a1b2-C3_d4e/extra?feature=share",
            "https://youtube.com/shorts/a1b2-C3_d4e",
            "www.youtube.com/embed/a1b2-C3_d4e?rel=0",
            "a1b2-C3_d4e",
        ] {
            assert_eq!(parse_input_url(url).unwrap(), video("a1b2-C3_d4e"), "{url}");
        }
        assert!(parse_input_url("https://youtu.be/a1b2-C3_d4").is_err(), "cut off");
        assert!(parse_input_url("https://youtube.com/watch?v=a1b2-C3.d4e").is_err());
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
        assert_eq!(parse_input_url("@LofiGirl").unwrap(), channel("https://www.youtube.com/@LofiGirl/live"));
        assert_eq!(
            parse_input_url("https://www.youtube.com/@LofiGirl/streams").unwrap(),
            channel("https://www.youtube.com/@LofiGirl/live")
        );
        assert_eq!(
            parse_input_url("https://www.youtube.com/channel/UC123/videos?x=1").unwrap(),
            channel("https://www.youtube.com/channel/UC123/live")
        );
        assert_eq!(
            parse_input_url("https://youtube.com/c/Name/").unwrap(),
            channel("https://www.youtube.com/c/Name/live")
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
}
