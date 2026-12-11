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
    assert_eq!((format_info["upload_date"].as_str(), format_info["publish_date"].as_str()), ("20251107", "20251107"));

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
