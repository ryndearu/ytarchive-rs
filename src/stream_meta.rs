//! Filename-template values (`FormatInfo`) and file metadata (`MetaInfo`).

use chrono::{DateTime, Local, Utc};

use crate::types::{FormatInfo, MetaInfo, PlayerResponse, YtdlpExtraction, new_format_info};
use crate::util::format_python_map;

/// Default metadata; values are output templates.
pub fn default_metadata(overrides: &[(String, String)]) -> MetaInfo {
    let mut metadata: MetaInfo = [
        ("title", "%(title)s"),
        ("artist", "%(channel)s"),
        ("date", "%(upload_date)s"),
        ("comment", "%(url)s\n\n%(description)s"),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_string(), value.to_string()))
    .collect();
    for (key, value) in overrides {
        metadata.insert(key.clone(), value.clone());
    }
    metadata
}

/// Expands each metadata template; values that fail to expand stay as-is.
pub fn apply_metadata(meta: &MetaInfo, format_info: &FormatInfo) -> MetaInfo {
    meta.iter()
        .map(|(key, value)| (key.clone(), format_python_map(value, format_info).unwrap_or_else(|_| value.clone())))
        .collect()
}

fn take_digits<const N: usize>(text: &str) -> ([u8; N], usize) {
    let mut buf = [0u8; N];
    let mut len = 0usize;
    for byte in text.bytes().filter(u8::is_ascii_digit) {
        if let Some(slot) = buf.get_mut(len) {
            *slot = byte;
            len += 1;
        } else {
            break;
        }
    }
    (buf, len)
}

fn trim_owned(text: String) -> String {
    let trimmed = text.trim();
    if trimmed.len() == text.len() { text } else { trimmed.to_string() }
}

fn set_date_parts(format_info: &mut FormatInfo, date8: &str) {
    if let (Some(year), Some(month), Some(day)) = (date8.get(..4), date8.get(4..6), date8.get(6..8)) {
        format_info.insert("year".into(), year.into());
        format_info.insert("month".into(), month.into());
        format_info.insert("day".into(), day.into());
    }
}

fn set_time_parts(format_info: &mut FormatInfo, time6: &str) {
    if let (Some(start_time), Some(hours), Some(minutes), Some(seconds)) =
        (time6.get(..6), time6.get(..2), time6.get(2..4), time6.get(4..6))
    {
        format_info.insert("start_time".into(), start_time.into());
        format_info.insert("hours".into(), hours.into());
        format_info.insert("minutes".into(), minutes.into());
        format_info.insert("seconds".into(), seconds.into());
    }
}

/// From the watch page player response. Dates come from the broadcast start
/// timestamp as written by YouTube (no timezone conversion, as in Go).
pub fn format_info_from_player_response(response: PlayerResponse) -> FormatInfo {
    let mut format_info = new_format_info();
    let details = response.video_details;
    let pmfr = response.microformat.player_microformat_renderer;

    // "2026-11-07T01:02:03+00:00" -> date 20261107, time 010203
    let (start_buf, start_len) = take_digits::<14>(&pmfr.live_broadcast_details.start_timestamp);
    let start_digits = std::str::from_utf8(start_buf.get(..start_len).unwrap_or_default()).unwrap_or("");
    let start_date = start_digits.get(..8).unwrap_or("").to_string();
    let (pub_buf, pub_len) = take_digits::<8>(&pmfr.publish_date);
    let publish_date = std::str::from_utf8(pub_buf.get(..pub_len).unwrap_or_default()).unwrap_or("").to_string();
    // Without a start time (not started yet), the date comes from the
    // publish date, as with yt-dlp's upload date.
    let upload_date = if start_date.is_empty() { publish_date.clone() } else { start_date.clone() };
    set_date_parts(&mut format_info, &upload_date);
    if let Some(time) = start_digits.get(8..14) {
        set_time_parts(&mut format_info, time);
    }

    let url = format!("https://www.youtube.com/watch?v={}", details.video_id);
    format_info.insert("id".into(), details.video_id);
    format_info.insert("url".into(), url);
    format_info.insert("title".into(), trim_owned(details.title));
    format_info.insert("channel_id".into(), details.channel_id);
    format_info.insert("channel".into(), details.author);
    format_info.insert("upload_date".into(), upload_date);
    format_info.insert("start_date".into(), start_date);
    format_info.insert("publish_date".into(), publish_date);
    format_info.insert("description".into(), trim_owned(details.short_description));
    format_info
}

/// From yt-dlp. Start date/time are derived from the unix start time in UTC.
pub fn format_info_from_ytdlp(info: YtdlpExtraction, page_url: String) -> FormatInfo {
    let mut format_info = new_format_info();
    let start = info.start_unix.and_then(|time| DateTime::<Utc>::from_timestamp(time, 0));
    let start_date = match start {
        Some(date_time) => {
            let stamped = date_time.format("%Y%m%d%H%M%S").to_string();
            if let Some(time) = stamped.get(8..14) {
                set_time_parts(&mut format_info, time);
            }
            stamped.get(..8).unwrap_or("").to_string()
        }
        None => String::new(),
    };
    // Without a start time, the date parts still come from the upload date.
    if start_date.is_empty() {
        let (date_buf, date_len) = take_digits::<8>(&info.upload_date);
        let date_str = std::str::from_utf8(date_buf.get(..date_len).unwrap_or_default()).unwrap_or("");
        set_date_parts(&mut format_info, date_str);
    } else {
        set_date_parts(&mut format_info, &start_date);
    }

    format_info.insert("id".into(), info.id);
    format_info.insert("url".into(), page_url);
    format_info.insert("title".into(), trim_owned(info.title));
    format_info.insert("channel_id".into(), info.channel_id);
    format_info.insert("channel".into(), info.channel);
    // yt-dlp can leave upload_date null for a live stream; the watch-page
    // path uses the start date as well.
    let upload_date = if info.upload_date.is_empty() { start_date.clone() } else { info.upload_date };
    format_info.insert("upload_date".into(), upload_date.clone());
    format_info.insert("start_date".into(), start_date);
    format_info.insert("publish_date".into(), upload_date);
    format_info.insert("description".into(), trim_owned(info.description));
    format_info
}

/// RFC 3339 timestamp converted to local time; unparsable input is returned as-is.
pub fn local_timestamp(rfc3339: &str) -> String {
    let text = rfc3339.trim();
    DateTime::parse_from_rfc3339(text)
        .map(|time| time.with_timezone(&Local).to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|_| text.to_string())
}

pub fn local_unix_timestamp(unix: i64) -> String {
    DateTime::<Utc>::from_timestamp(unix, 0)
        .map(|time| time.with_timezone(&Local).to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_response() -> PlayerResponse {
        serde_json::from_value(serde_json::json!({
            "videoDetails": {"videoId":"vid","title":" T ","channelId":"UC1","author":"Chan","shortDescription":" d "},
            "microformat": {"playerMicroformatRenderer": {
                "liveBroadcastDetails": {"startTimestamp":"2026-11-07T01:02:03+00:00"},
                "publishDate": "2026-11-06T20:00:00-08:00"
            }}
        }))
        .unwrap()
    }

    #[test]
    fn from_player_response() {
        let format_info = format_info_from_player_response(sample_response());
        assert_eq!(format_info["id"], "vid");
        assert_eq!(format_info["url"], "https://www.youtube.com/watch?v=vid");
        assert_eq!(format_info["title"], "T");
        assert_eq!(format_info["channel"], "Chan");
        assert_eq!(format_info["upload_date"], "20261107");
        assert_eq!(
            (format_info["year"].as_str(), format_info["month"].as_str(), format_info["day"].as_str()),
            ("2026", "11", "07")
        );
        assert_eq!(format_info["start_time"], "010203");
        assert_eq!(
            (format_info["hours"].as_str(), format_info["minutes"].as_str(), format_info["seconds"].as_str()),
            ("01", "02", "03")
        );
        assert_eq!(format_info["publish_date"], "20261106");
        assert_eq!(format_info["description"], "d");

        // Missing start timestamp: empty dates, no panic.
        let format_info = format_info_from_player_response(PlayerResponse::default());
        assert_eq!(format_info["upload_date"], "");
        assert_eq!(format_info["start_time"], "");

        // Not started: the publish date stands in.
        let mut not_started = sample_response();
        not_started.microformat.player_microformat_renderer.live_broadcast_details.start_timestamp.clear();
        let format_info = format_info_from_player_response(not_started);
        assert_eq!((format_info["upload_date"].as_str(), format_info["start_date"].as_str()), ("20261106", ""));
        assert_eq!(format_info["year"], "2026");
    }

    #[test]
    fn from_ytdlp() {
        let info = YtdlpExtraction {
            id: "vid".into(),
            title: "T".into(),
            upload_date: "20261106".into(),
            start_unix: Some(1_762_477_323), // 2025-11-07T01:02:03Z
            ..Default::default()
        };
        let format_info = format_info_from_ytdlp(info.clone(), "https://www.youtube.com/watch?v=vid".into());
        assert_eq!(format_info["start_date"], "20251107");
        assert_eq!(format_info["start_time"], "010203");
        assert_eq!(format_info["upload_date"], "20261106");
        assert_eq!(format_info["publish_date"], "20261106");
        assert_eq!(format_info["year"], "2025");

        // No upload date: the start date stands in for it.
        let no_upload = YtdlpExtraction { upload_date: String::new(), ..info.clone() };
        let format_info = format_info_from_ytdlp(no_upload, String::new());
        assert_eq!(
            (format_info["upload_date"].as_str(), format_info["publish_date"].as_str()),
            ("20251107", "20251107")
        );

        // No start time: the date parts come from the upload date.
        let format_info = format_info_from_ytdlp(YtdlpExtraction { start_unix: None, ..info }, String::new());
        assert_eq!(format_info["start_date"], "");
        assert_eq!(
            (format_info["year"].as_str(), format_info["month"].as_str(), format_info["day"].as_str()),
            ("2026", "11", "06")
        );
    }

    #[test]
    fn metadata() {
        let format_info = format_info_from_player_response(sample_response());
        let meta = default_metadata(&[("artist".into(), "Someone".into()), ("bad".into(), "%(nope)s".into())]);
        let metadata = apply_metadata(&meta, &format_info);
        assert_eq!(metadata["title"], "T");
        assert_eq!(metadata["artist"], "Someone");
        assert_eq!(metadata["comment"], "https://www.youtube.com/watch?v=vid\n\nd");
        assert_eq!(metadata["bad"], "%(nope)s");
    }
}
