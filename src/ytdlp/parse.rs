use serde::Deserialize;

#[cfg(test)]
use super::PROBE_ATTEMPTS;
use super::failure::failure;
use crate::error::Result;
use crate::log_debug;
use crate::types::{FragmentUrl, LiveStatus, YtdlpExtraction, YtdlpFormat, YtdlpRawInfo, codec_of, is_fragmented};

/// Parses the first JSON object in yt-dlp's output, skipping any leading
/// non-JSON lines. Anything after the object (e.g. further playlist entries)
/// is ignored.
pub(super) fn parse_output(stdout: &str) -> Result<YtdlpRawInfo> {
    // split_inclusive keeps line endings, so offsets stay exact with CRLF too.
    let start = stdout
        .split_inclusive('\n')
        .scan(0usize, |offset, line| {
            let at = *offset;
            *offset += line.len();
            Some((at, line))
        })
        .find(|(_, line)| line.trim_start().starts_with('{'))
        .map(|(at, _)| at)
        .ok_or_else(|| failure("no JSON in yt-dlp output"))?;
    let json_tail = stdout.get(start..).ok_or_else(|| failure("no JSON in yt-dlp output"))?;
    // Stops at the object's end, so output after it is ignored.
    Ok(YtdlpRawInfo::deserialize(&mut serde_json::Deserializer::from_str(json_tail))?)
}

/// Adaptive fragment URLs: plain googlevideo `noclen` URLs delivered as DASH
/// segments, not manifest-based (HLS/DASH manifest) formats.
fn is_adaptive_format(format: &YtdlpFormat) -> bool {
    let Some(url) = format.url.as_deref() else {
        return false;
    };
    is_fragmented(url)
        && format.manifest_url.as_deref().is_none_or(str::is_empty)
        && matches!(format.protocol.as_deref(), Some("http_dash_segments" | "http_dash_segments_generator"))
}

/// Converts raw yt-dlp output into an extraction, without network access.
/// Returns up to `PROBE_ATTEMPTS` adaptive format URLs for sequence probing.
#[cfg(test)]
fn to_extraction(raw: YtdlpRawInfo) -> (YtdlpExtraction, Vec<String>) {
    to_extraction_with_probes(raw, PROBE_ATTEMPTS as usize)
}

pub(super) fn to_extraction_with_probes(raw: YtdlpRawInfo, max_probes: usize) -> (YtdlpExtraction, Vec<String>) {
    let live_status = LiveStatus::parse(raw.live_status.as_deref().unwrap_or(""));
    // An upcoming stream's `timestamp` is when it was created, not a start.
    let timestamp = raw.timestamp.filter(|_| live_status != LiveStatus::IsUpcoming);
    let start_unix = raw.release_timestamp.filter(|time| *time > 0).or(timestamp.filter(|time| *time > 0));

    let mut info = YtdlpExtraction {
        id: raw.id.unwrap_or_default(),
        title: raw.title.unwrap_or_default().trim().to_string(),
        channel_id: raw.channel_id.unwrap_or_default(),
        channel: raw.channel.unwrap_or_default(),
        description: raw.description.unwrap_or_default(),
        thumbnail: raw.thumbnail.unwrap_or_default(),
        upload_date: raw.upload_date.unwrap_or_default(),
        published_unix: raw.timestamp.filter(|time| *time > 0),
        start_unix,
        live_status,
        is_live: raw.is_live.unwrap_or(false) || live_status == LiveStatus::IsLive,
        ..Default::default()
    };

    let mut probe_urls = Vec::with_capacity(max_probes);
    let mut exact_itags: Vec<u32> = Vec::new();
    let mut fallback_target = 0u32;
    for format in raw.formats.unwrap_or_default() {
        let Some(itag) = format.itag() else { continue };
        let duration = format
            .target_duration
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
            .map(|seconds| (seconds.round() as u32).max(1));
        if !is_adaptive_format(&format) {
            if fallback_target == 0
                && let Some(target) = duration
            {
                fallback_target = target;
            }
            continue;
        }
        if info.target_duration == 0
            && let Some(target) = duration
        {
            info.target_duration = target;
        }
        if let Some(vcodec) = format.vcodec.as_deref().filter(|vcodec| *vcodec != "none")
            && codec_of(itag).is_none()
        {
            log_debug!("Unknown video format {itag} ({vcodec}, {}p), not offered", format.height.unwrap_or(0));
        }
        let exact = !format.format_id.contains('-');
        let url = format.url.unwrap_or_default();
        if probe_urls.len() < max_probes && !probe_urls.contains(&url) {
            probe_urls.push(url.clone());
        }
        if exact {
            if !exact_itags.contains(&itag) {
                exact_itags.push(itag);
            }
            info.urls.insert(itag, FragmentUrl::with_sq_param(&url));
        } else if !exact_itags.contains(&itag) {
            // Preserve last-suffixed-format-wins when no exact format_id exists.
            info.urls.insert(itag, FragmentUrl::with_sq_param(&url));
        }
    }
    if info.target_duration == 0 {
        info.target_duration = fallback_target;
    }
    if !info.urls.is_empty() {
        log_debug!("Loaded {} adaptive format URLs from yt-dlp", info.urls.len());
    }
    (info, probe_urls)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"WARNING: something
{"id":"abc123","title":" My Stream ","channel_id":"UC1","channel":"Chan","description":"d","thumbnail":"https://i/t.jpg","upload_date":"20261107","release_timestamp":1762500000,"timestamp":null,"live_status":"is_live","is_live":null,"formats":[
 {"format_id":"140-drc","url":"https://r1.googlevideo.com/videoplayback?itag=140&noclen=1&sq=9","protocol":"http_dash_segments","manifest_url":null,"target_duration":5.0},
 {"format_id":"299","url":"https://r1.googlevideo.com/videoplayback?itag=299&noclen=1","protocol":"http_dash_segments_generator","manifest_url":null,"target_duration":null},
 {"format_id":"95","url":"https://manifest.googlevideo.com/x.m3u8","protocol":"m3u8_native","manifest_url":"https://m/x.m3u8","target_duration":null},
 {"format_id":"303","url":"https://r1.googlevideo.com/videoplayback?itag=303&noclen=1","protocol":"http_dash_segments","manifest_url":"https://m/mpd","target_duration":null},
 {"format_id":"sb0","url":null,"protocol":"mhtml","manifest_url":null,"target_duration":null}
]}"#;

    #[test]
    fn parses_sample() {
        let (info, probe_urls) = to_extraction(parse_output(SAMPLE).unwrap());
        assert_eq!(info.id, "abc123");
        assert_eq!(info.title, "My Stream");
        assert!(info.is_live);
        assert_eq!(info.live_status, LiveStatus::IsLive);
        assert_eq!(info.start_unix, Some(1_762_500_000));
        assert_eq!(info.target_duration, 5);

        let mut itags: Vec<_> = info.urls.keys().copied().collect();
        itags.sort();
        assert_eq!(itags, [140, 299]);
        assert_eq!(info.urls[&140].for_seq(3), "https://r1.googlevideo.com/videoplayback?itag=140&noclen=1&sq=3");
        assert_eq!(
            probe_urls,
            [
                "https://r1.googlevideo.com/videoplayback?itag=140&noclen=1&sq=9",
                "https://r1.googlevideo.com/videoplayback?itag=299&noclen=1",
            ]
        );
    }
}
