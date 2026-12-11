//! Classifies the URL given on the command line.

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
    /// A specific video: watch, youtu.be, /live/ID, /shorts/ID.
    Video { id: String },
    /// A channel; `live_url` is the channel's `/live` page, which resolves to
    /// whatever the channel is currently streaming or has scheduled.
    Channel { live_url: String },
    /// A direct googlevideo fragment URL.
    GoogleVideo(Box<GoogleVideoInput>),
}

impl InputUrl {
    /// URL to hand to yt-dlp / fetch the watch page with.
    pub fn page_url(&self) -> String {
        match self {
            InputUrl::Video { id } => format!("https://www.youtube.com/watch?v={id}"),
            InputUrl::Channel { live_url } => live_url.clone(),
            InputUrl::GoogleVideo(input) => format!("https://www.youtube.com/watch?v={}", input.id),
        }
    }
}

const CHANNEL_PREFIXES: &[&str] = &["/channel/", "/c/", "/user/", "/@"];

pub fn parse_input_url(raw: &str) -> Result<InputUrl> {
    let raw = raw.trim();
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
            return Ok(InputUrl::Video { id });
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
        for prefix in ["/live/", "/shorts/"] {
            if lower_path.starts_with(prefix) {
                let id = path
                    .get(prefix.len()..)
                    .and_then(|rest| rest.trim_start_matches('/').split('/').next())
                    .unwrap_or("")
                    .to_string();
                if id.is_empty() {
                    break;
                }
                return Ok(InputUrl::Video { id });
            }
        }
    } else if host == "youtu.be" {
        let id = path.trim_start_matches('/').split('/').next().unwrap_or("").to_string();
        if !id.is_empty() {
            return Ok(InputUrl::Video { id });
        }
    } else if host.ends_with(".googlevideo.com") {
        let itag = parse_itag(&parsed)?;
        let data_type = if itag == AUDIO_ITAG { DataType::Audio } else { DataType::Video };
        let (url, itag) = parse_gvideo_url(raw, data_type)?;
        let id = gvideo_param(&parsed, "id").unwrap_or_default();
        // The id parameter looks like `VIDEOID.N`.
        let id = id.rsplit_once('.').map_or(id.as_ref(), |(value, _)| value).to_string();
        return Ok(InputUrl::GoogleVideo(Box::new(GoogleVideoInput { id, itag, url })));
    }

    Err(Error::InvalidArg("the provided URL is not a known valid YouTube URL".into()))
}

/// Validates a googlevideo fragment URL for `data_type` and returns it as a
/// fragment template plus its itag.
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
mod tests;
