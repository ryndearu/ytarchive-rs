use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{OffsetDateTime, UtcOffset};

use crate::input_url::watch_url;
use crate::types::{FormatInfo, MetaInfo, PlayerResponse, YtdlpExtraction, new_format_info};
use crate::util::{format_python_map, to_local};

/// Default metadata; values are output templates.
pub fn default_metadata(overrides: &[(String, String)]) -> MetaInfo {
    let mut metadata: MetaInfo = [
        ("title", "%(title)s"),
        ("artist", "%(channel)s"),
        ("date", "%(upload_date)s"),
        // Players and media libraries sort by it.
        ("creation_time", "%(start_utc)s"),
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

/// `YYYYMMDDhhmmss` in local time. Go used UTC.
fn local_stamp(date_time: OffsetDateTime) -> Option<String> {
    to_local(date_time).format(format_description!("[year][month][day][hour][minute][second]")).ok()
}

/// `local_stamp` of a timestamp in YouTube's page, e.g.
/// `2026-11-07T01:02:03+00:00`. A date without a time stays as written.
fn local_stamp_of(text: &str) -> String {
    OffsetDateTime::parse(text.trim(), &Rfc3339)
        .ok()
        .and_then(local_stamp)
        .unwrap_or_else(|| text.chars().filter(char::is_ascii_digit).take(14).collect())
}

/// `2026-11-07T01:02:03Z`, as ffmpeg wants a `creation_time`.
fn utc_stamp(date_time: OffsetDateTime) -> Option<String> {
    date_time.to_offset(UtcOffset::UTC).truncate_to_second().format(&Rfc3339).ok()
}

/// `YYYYMMDD` in local time.
fn local_date(unix: i64) -> Option<String> {
    let stamp = local_stamp(OffsetDateTime::from_unix_timestamp(unix).ok()?)?;
    stamp.get(..8).map(str::to_string)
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

/// From the watch page player response. Dates come from the broadcast start.
pub fn format_info_from_player_response(response: PlayerResponse) -> FormatInfo {
    let mut format_info = new_format_info();
    let details = response.video_details;
    let pmfr = response.microformat.player_microformat_renderer;

    let start_timestamp = &pmfr.live_broadcast_details.start_timestamp;
    let start_utc = OffsetDateTime::parse(start_timestamp.trim(), &Rfc3339).ok().and_then(utc_stamp);
    format_info.insert("start_utc".into(), start_utc.unwrap_or_default());
    let start = local_stamp_of(start_timestamp);
    let start_date = start.get(..8).unwrap_or("").to_string();
    let publish_date = local_stamp_of(&pmfr.publish_date).get(..8).unwrap_or("").to_string();
    // Without a start time (not started yet), the date comes from the
    // publish date, as with yt-dlp's upload date.
    let upload_date = if start_date.is_empty() { publish_date.clone() } else { start_date.clone() };
    set_date_parts(&mut format_info, &upload_date);
    if let Some(time) = start.get(8..14) {
        set_time_parts(&mut format_info, time);
    }

    format_info.insert("url".into(), watch_url(&details.video_id));
    format_info.insert("id".into(), details.video_id);
    format_info.insert("title".into(), trim_owned(details.title));
    format_info.insert("channel_id".into(), details.channel_id);
    format_info.insert("channel".into(), details.author);
    format_info.insert("upload_date".into(), upload_date);
    format_info.insert("start_date".into(), start_date);
    format_info.insert("publish_date".into(), publish_date);
    format_info.insert("description".into(), trim_owned(details.short_description));
    format_info
}

/// From yt-dlp, with the same dates as from the watch page.
pub fn format_info_from_ytdlp(info: YtdlpExtraction, page_url: String) -> FormatInfo {
    let mut format_info = new_format_info();
    let start_time = info.start_unix.and_then(|unix| OffsetDateTime::from_unix_timestamp(unix).ok());
    format_info.insert("start_utc".into(), start_time.and_then(utc_stamp).unwrap_or_default());
    let start = start_time.and_then(local_stamp).unwrap_or_default();
    let start_date = start.get(..8).unwrap_or("").to_string();
    if let Some(time) = start.get(8..14) {
        set_time_parts(&mut format_info, time);
    }
    let published = info.published_unix.and_then(local_date).unwrap_or(info.upload_date);
    let upload_date = if start_date.is_empty() { published.clone() } else { start_date.clone() };
    let publish_date = if published.is_empty() { start_date.clone() } else { published };
    set_date_parts(&mut format_info, &upload_date);

    format_info.insert("id".into(), info.id);
    format_info.insert("url".into(), page_url);
    format_info.insert("title".into(), trim_owned(info.title));
    format_info.insert("channel_id".into(), info.channel_id);
    format_info.insert("channel".into(), info.channel);
    format_info.insert("upload_date".into(), upload_date);
    format_info.insert("start_date".into(), start_date);
    format_info.insert("publish_date".into(), publish_date);
    format_info.insert("description".into(), trim_owned(info.description));
    format_info
}

/// RFC 3339 timestamp converted to local time; unparsable input is returned as-is.
pub fn local_timestamp(rfc3339: &str) -> String {
    let text = rfc3339.trim();
    OffsetDateTime::parse(text, &Rfc3339).ok().and_then(format_local).unwrap_or_else(|| text.to_string())
}

pub fn local_unix_timestamp(unix: i64) -> String {
    OffsetDateTime::from_unix_timestamp(unix).ok().and_then(format_local).unwrap_or_default()
}

fn format_local(date_time: OffsetDateTime) -> Option<String> {
    to_local(date_time).truncate_to_second().format(&Rfc3339).ok()
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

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
        let start = to_local(datetime!(2026-11-07 01:02:03 UTC));
        assert_eq!(format_info["upload_date"], format!("202611{:02}", start.day()));
        assert_eq!(
            (format_info["year"].as_str(), format_info["month"].as_str(), format_info["day"].as_str()),
            ("2026", "11", format!("{:02}", start.day()).as_str())
        );
        let (hours, minutes) = (format!("{:02}", start.hour()), format!("{:02}", start.minute()));
        assert_eq!(format_info["start_time"], format!("{hours}{minutes}03"));
        assert_eq!(
            (format_info["hours"].as_str(), format_info["minutes"].as_str(), format_info["seconds"].as_str()),
            (hours.as_str(), minutes.as_str(), "03")
        );
        let published = format!("202611{:02}", to_local(datetime!(2026-11-07 04:00 UTC)).day());
        assert_eq!(format_info["publish_date"], published);
        assert_eq!(format_info["description"], "d");

        // Missing start timestamp: empty dates, no panic.
        let format_info = format_info_from_player_response(PlayerResponse::default());
        assert_eq!(format_info["upload_date"], "");
        assert_eq!(format_info["start_time"], "");

        // Not started: the publish date stands in.
        let mut not_started = sample_response();
        not_started.microformat.player_microformat_renderer.live_broadcast_details.start_timestamp.clear();
        let format_info = format_info_from_player_response(not_started);
        assert_eq!((format_info["upload_date"].as_str(), format_info["start_date"].as_str()), (&*published, ""));
        assert_eq!(format_info["year"], "2026");
    }

    #[test]
    fn metadata() {
        let format_info = format_info_from_player_response(sample_response());
        let meta = default_metadata(&[("artist".into(), "Someone".into()), ("bad".into(), "%(nope)s".into())]);
        let metadata = apply_metadata(&meta, &format_info);
        assert_eq!(metadata["title"], "T");
        assert_eq!(metadata["creation_time"], "2026-11-07T01:02:03Z");
        assert_eq!(metadata["artist"], "Someone");
        assert_eq!(metadata["comment"], "https://www.youtube.com/watch?v=vid\n\nd");
        assert_eq!(metadata["bad"], "%(nope)s");
    }
}
