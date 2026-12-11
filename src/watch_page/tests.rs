use super::*;

const WATCH_HTML: &str = r#"<html><head>
<link rel="canonical" href="https://www.youtube.com/watch?v=vid123">
<script>var other = {"a":1};</script>
<script nonce="x">var ytInitialPlayerResponse = {"playabilityStatus":{"status":"OK","liveStreamability":{"liveStreamabilityRenderer":{"videoId":"vid123"}}},"videoDetails":{"videoId":"vid123","title":"T","author":"A","isLiveContent":true,"shortDescription":"};x"},"microformat":{"playerMicroformatRenderer":{"liveBroadcastDetails":{"isLiveNow":true,"startTimestamp":"2026-11-07T01:02:03+00:00"},"publishDate":"2026-11-07"}},"streamingData":{"adaptiveFormats":[{"itag":140,"url":"https://r/x?noclen=1","targetDurationSec":5}]}};var meta = 1;</script>
<script>var ytInitialData = {"x":1};</script>
</head></html>"#;

#[test]
fn extracts_player_response() {
    let player_response = parse_player_response_bytes(WATCH_HTML.as_bytes()).unwrap();
    assert_eq!(player_response.playability_status.status, "OK");
    assert_eq!(player_response.video_details.video_id, "vid123");
    // A `};` inside a string doesn't end the object early.
    assert_eq!(player_response.video_details.short_description, "};x");
    assert!(player_response.microformat.player_microformat_renderer.live_broadcast_details.is_live_now);
    assert_eq!(player_response.streaming_data.adaptive_formats.first().unwrap().target_duration_sec, 5.0);
    assert_eq!(video_id_from_watch_page_bytes(WATCH_HTML.as_bytes()).as_deref(), Some("vid123"));

    assert!(parse_player_response_bytes(b"<html></html>").is_err());
    assert!(parse_player_response_bytes(b"<script>var ytInitialPlayerResponse = null;</script>").is_err());
    assert_eq!(video_id_from_watch_page_bytes(b"<html>"), None);
}

#[derive(Clone, Copy)]
enum Layout {
    VideoRenderer,
    Lockup,
}

fn item_in(layout: Layout, id: &str, live: bool, members: bool) -> serde_json::Value {
    let content = match layout {
        Layout::VideoRenderer => serde_json::json!({"videoRenderer":{
            "videoId": id,
            "thumbnailOverlays": [{"thumbnailOverlayTimeStatusRenderer":{"style": if live {"LIVE"} else {"DEFAULT"}}}],
            "badges": if members { serde_json::json!([{"metadataBadgeRenderer":{"style":"BADGE_STYLE_TYPE_MEMBERS_ONLY"}}]) } else { serde_json::json!([]) }
        }}),
        Layout::Lockup => serde_json::json!({"lockupViewModel":{
            "contentId": id,
            "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
            "contentImage": {"thumbnailViewModel": {"overlays": [{"thumbnailBottomOverlayViewModel": {"badges": [
                {"thumbnailBadgeViewModel": {"badgeStyle": if live {"THUMBNAIL_OVERLAY_BADGE_STYLE_LIVE"} else {"THUMBNAIL_OVERLAY_BADGE_STYLE_DEFAULT"}}}
            ]}}]}},
            "metadata": {"lockupMetadataViewModel": {"metadata": {"contentMetadataViewModel": {"metadataRows": [
                {"badges": if members { serde_json::json!([{"badgeViewModel":{"badgeStyle":"BADGE_MEMBERS_ONLY"}}]) } else { serde_json::json!([]) }}
            ]}}}}
        }}),
    };
    serde_json::json!({"richItemRenderer":{"content": content}})
}

fn initial_data(items: Vec<serde_json::Value>) -> YtInitialData {
    serde_json::from_value(serde_json::json!({"contents":{"twoColumnBrowseResultsRenderer":{"tabs":[
        {"tabRenderer":{"endpoint":{"commandMetadata":{"webCommandMetadata":{"url":"/@x/videos"}}}}},
        {"tabRenderer":{"endpoint":{"commandMetadata":{"webCommandMetadata":{"url":"/@x/streams"}}},
         "content":{"richGridRenderer":{"contents": items}}}}
    ]}}}))
    .unwrap()
}

#[test]
fn finds_live_stream() {
    let empty = HashSet::new();
    let skip = HashSet::from(["b".to_string()]);
    for layout in [Layout::VideoRenderer, Layout::Lockup] {
        let item = |id, live, members| item_in(layout, id, live, members);
        let data = initial_data(vec![item("a", false, false), item("b", true, false), item("c", true, true)]);
        let members_first = initial_data(vec![item("m", true, true), item("p", true, false), item("n", false, false)]);
        let cases = [
            ("any", &data, MembersFilter::Any, &empty, Some("b")),
            ("members only", &data, MembersFilter::Only, &empty, Some("c")),
            ("skipped", &data, MembersFilter::Any, &skip, Some("c")),
            ("no cookies", &members_first, MembersFilter::Exclude, &empty, Some("p")),
            ("cookies", &members_first, MembersFilter::Any, &empty, Some("m")),
        ];
        for (case, data, members, skip_ids, expected) in cases {
            let expected = expected.map(|id| format!("https://www.youtube.com/watch?v={id}"));
            let layout_name = match layout {
                Layout::VideoRenderer => "videoRenderer",
                Layout::Lockup => "lockupViewModel",
            };
            assert_eq!(newest_live_stream(data, members, skip_ids), expected, "case {case} ({layout_name})");
        }
    }

    // Only the first five items on /streams are checked.
    let mut items: Vec<_> = (0..5).map(|number| item_in(Layout::Lockup, &number.to_string(), false, false)).collect();
    items.push(item_in(Layout::Lockup, "late", true, false));
    assert_eq!(newest_live_stream(&initial_data(items), MembersFilter::Any, &empty), None);
}
