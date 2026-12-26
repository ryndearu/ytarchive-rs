use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use serde::de::DeserializeOwned;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::http::{Http, may_pass};
use crate::input_url::watch_url;
use crate::types::player_response::{LockupBadgeStyle, ResponseContext, RichGridContent, VideoBadgeStyle};
use crate::types::{PlayerResponse, RichItemContent, YtInitialData};
use crate::{log, log_debug, log_warn};

pub const PLAYER_RESPONSE_DECL: &str = "var ytInitialPlayerResponse =";
pub const INITIAL_DATA_DECL: &str = "var ytInitialData =";
const CANONICAL_WATCH_LINK: &[u8] = br#"<link rel="canonical" href="https://www.youtube.com/watch?v="#;

/// Which `/streams` items count, by their members-only badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MembersFilter {
    Only,
    /// No cookies: a members-only stream can't be played.
    Exclude,
    Any,
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let first = *needle.first()?;
    let mut pos = 0;
    while let Some(rest) = haystack.get(pos..) {
        let offset = rest.iter().position(|&byte| byte == first)?;
        let at = pos + offset;
        if haystack.get(at..at + needle.len()) == Some(needle) {
            return Some(at);
        }
        pos = at + 1;
    }
    None
}

/// Finds the JSON object assigned by `decl` in raw HTML bytes and deserializes
/// it in a single pass without validating or copying the rest of the page.
fn parse_assigned_json<T: DeserializeOwned>(html: &[u8], decl: &[u8]) -> Option<serde_json::Result<T>> {
    let decl_at = find_bytes(html, decl)?;
    let rest = html.get(decl_at + decl.len()..)?;
    let start = rest.iter().position(|byte| !byte.is_ascii_whitespace())?;
    let trimmed = rest.get(start..)?;
    if trimmed.first() != Some(&b'{') {
        return None;
    }
    // Stops at the object's end, so the rest of the page isn't checked.
    Some(T::deserialize(&mut serde_json::Deserializer::from_slice(trimmed)))
}

/// Gets a page up to the end of its player response, or whole if it has none.
/// What follows on a watch page is more than half of the data and comes later.
async fn get_player_page(http: &Http, url: &str, cancel: &CancellationToken) -> Result<Bytes> {
    let mut wanted = [PLAYER_RESPONSE_DECL.as_bytes(), b"</script>"].into_iter().peekable();
    let mut searched = 0;
    http.get_bytes_until(url, cancel, |page| {
        while let Some(needle) = wanted.peek() {
            let Some(at) = page.get(searched..).and_then(|rest| find_bytes(rest, needle)) else {
                // Its start may be there already.
                searched = searched.max(page.len().saturating_sub(needle.len()));
                return false;
            };
            searched += at;
            wanted.next();
        }
        true
    })
    .await
}

pub fn parse_player_response_bytes(html: &[u8]) -> Result<PlayerResponse> {
    let result = parse_assigned_json(html, PLAYER_RESPONSE_DECL.as_bytes())
        .ok_or_else(|| Error::BadPage("unable to find the player response in the watch page".into()))?;
    Ok(result?)
}

/// Warns once if YouTube doesn't accept the cookies as a login. Otherwise that
/// shows only when a members-only stream starts.
pub fn warn_if_signed_out(http: &Http, context: &ResponseContext) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if http.has_cookies && context.main_app_web_response_context.logged_out && !WARNED.swap(true, Ordering::Relaxed) {
        log::finish_inline();
        log_warn!(
            "YouTube treats you as signed out despite the cookies file, so members-only and age-restricted streams won't work. Export the file again."
        );
    }
}

/// Video id from the page's canonical link (used when the page came from a
/// channel's /live URL and `video_details.video_id` is empty).
pub fn video_id_from_watch_page_bytes(html: &[u8]) -> Option<String> {
    let start = find_bytes(html, CANONICAL_WATCH_LINK)? + CANONICAL_WATCH_LINK.len();
    let rest = html.get(start..)?;
    let end = rest.iter().position(|&byte| byte == b'"')?;
    let id = std::str::from_utf8(rest.get(..end)?).ok()?;
    (!id.is_empty()).then(|| id.to_string())
}

/// Whether this is a channel's page, which `/live` shows while nothing is live
/// or scheduled.
fn is_channel_page(html: &[u8]) -> bool {
    matches!(
        parse_assigned_json::<YtInitialData>(html, INITIAL_DATA_DECL.as_bytes()),
        Some(Ok(data)) if !data.contents.two_column_browse_results_renderer.tabs.is_empty()
    )
}

/// The entries of the /streams tab; empty if the channel has none.
fn streams_tab(data: &YtInitialData) -> &[RichGridContent] {
    data.contents
        .two_column_browse_results_renderer
        .tabs
        .iter()
        .rev()
        .find(|tab| tab.tab_renderer.endpoint.command_metadata.web_command_metadata.url.ends_with("/streams"))
        .map_or(&[], |tab| &tab.tab_renderer.content.rich_grid_renderer.contents)
}

/// Watch URL of the first currently-live item on a channel's /streams tab not
/// in `skip_ids` that `members` lets through.
pub fn newest_live_stream(data: &YtInitialData, members: MembersFilter, skip_ids: &HashSet<String>) -> Option<String> {
    streams_tab(data)
        .iter()
        .filter_map(|content| stream_item(&content.rich_item_renderer.content))
        .filter(|item| item.live && !skip_ids.contains(item.id))
        .find(|item| match members {
            MembersFilter::Only => item.members(),
            MembersFilter::Exclude => !item.members(),
            MembersFilter::Any => true,
        })
        .map(|item| watch_url(item.id))
}

struct StreamItem<'a> {
    id: &'a str,
    live: bool,
    content: &'a RichItemContent,
}

impl StreamItem<'_> {
    fn members(&self) -> bool {
        let metadata = &self.content.lockup_view_model.metadata.lockup_metadata_view_model.metadata;
        metadata
            .content_metadata_view_model
            .metadata_rows
            .iter()
            .flat_map(|row| &row.badges)
            .any(|badge| badge.badge_view_model.badge_style == LockupBadgeStyle::MembersOnly)
            || self
                .content
                .video_renderer
                .badges
                .iter()
                .any(|badge| badge.metadata_badge_renderer.style == VideoBadgeStyle::MembersOnly)
    }
}

/// Reads either `/streams` layout; `None` for an item that isn't a video.
fn stream_item(content: &RichItemContent) -> Option<StreamItem<'_>> {
    let lockup = &content.lockup_view_model;
    if !lockup.content_id.is_empty() {
        let live = lockup.content_image.thumbnail_view_model.overlays.iter().any(|overlay| {
            overlay
                .thumbnail_bottom_overlay_view_model
                .badges
                .iter()
                .chain(&overlay.thumbnail_overlay_badge_view_model.thumbnail_badges)
                .any(|badge| badge.thumbnail_badge_view_model.badge_style == LockupBadgeStyle::Live)
        });
        return Some(StreamItem { id: &lockup.content_id, live, content });
    }
    let video = &content.video_renderer;
    if video.video_id.is_empty() {
        return None;
    }
    let live = video
        .thumbnail_overlays
        .iter()
        .any(|overlay| overlay.thumbnail_overlay_time_status_renderer.style == VideoBadgeStyle::Live);
    Some(StreamItem { id: &video.video_id, live, content })
}

enum StreamsPage {
    /// The watch URL of a live stream.
    Live(String),
    NoneLive,
    /// The channel has no such tab, or it's empty.
    NoStreams,
}

async fn fetch_streams_page(
    http: &Http,
    live_url: &str,
    members: MembersFilter,
    skip_ids: &HashSet<String>,
    cancel: &CancellationToken,
) -> Result<StreamsPage> {
    let streams_url =
        live_url.strip_suffix("/live").map(|base| format!("{base}/streams")).unwrap_or_else(|| live_url.to_string());
    let html = http.get_bytes_cancellable(&streams_url, cancel).await?;
    // Not "no stream": --members-only would wait on it silently forever.
    let Some(parsed) = parse_assigned_json::<YtInitialData>(&html, INITIAL_DATA_DECL.as_bytes()) else {
        return Err(Error::BadPage(format!("{streams_url} has no channel data")));
    };
    let data =
        parsed.map_err(|error| Error::BadPage(format!("could not read the channel data of {streams_url}: {error}")))?;
    warn_if_signed_out(http, &data.response_context);
    Ok(match newest_live_stream(&data, members, skip_ids) {
        Some(url) => StreamsPage::Live(url),
        None if streams_tab(&data).is_empty() => StreamsPage::NoStreams,
        None => StreamsPage::NoneLive,
    })
}

/// HTML bytes for the stream's watch page, and whether it is one (`false` for a
/// channel's /live page). For channel URLs, a live item on the /streams tab
/// is preferred; members-only mode never falls back to /live, and without
/// `check_live` only a channel whose /streams tab can't tell does.
pub async fn get_video_html(
    http: &Http,
    page_url: &str,
    is_channel: bool,
    members: MembersFilter,
    skip_ids: &HashSet<String>,
    check_live: bool,
    cancel: &CancellationToken,
) -> Result<(Bytes, bool)> {
    let members_only = members == MembersFilter::Only;
    if is_channel {
        match fetch_streams_page(http, page_url, members, skip_ids, cancel).await {
            Ok(StreamsPage::Live(stream_url)) => match get_player_page(http, &stream_url, cancel).await {
                Ok(page) => return Ok((page, true)),
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                // /live may show another stream, one that's already recording:
                // that would end the search for more.
                Err(error) if members_only || may_pass(&error) => {
                    log_debug!("Failed to retrieve {stream_url}: {error}");
                    return Err(error);
                }
                Err(error) => log_debug!("Failed to retrieve {stream_url}: {error}"),
            },
            Ok(StreamsPage::NoneLive) if !check_live && !members_only => return Err(Error::NoLiveStream),
            Ok(StreamsPage::NoneLive | StreamsPage::NoStreams) => {}
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            // The same, and asking right after would only prolong a rate
            // limit, and lose its `Retry-After`.
            Err(error) if members_only || may_pass(&error) => {
                log_debug!("Failed to check /streams for {page_url}: {error}");
                return Err(error);
            }
            Err(error) => log_debug!("Failed to check /streams for {page_url}: {error}"),
        }
    }
    if members_only {
        return Err(Error::NoMembersStream);
    }
    match get_player_page(http, page_url, cancel).await {
        Ok(page)
            if is_channel && find_bytes(&page, PLAYER_RESPONSE_DECL.as_bytes()).is_none() && is_channel_page(&page) =>
        {
            Err(Error::NoLiveStream)
        }
        Ok(page) => Ok((page, !is_channel)),
        Err(error) => {
            if !matches!(error, Error::Cancelled) {
                log_debug!("Failed to retrieve {page_url}: {error}");
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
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
            let members_first =
                initial_data(vec![item("m", true, true), item("p", true, false), item("n", false, false)]);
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

        // Go stopped after 5 entries.
        let mut items: Vec<_> =
            (0..29).map(|number| item_in(Layout::Lockup, &number.to_string(), false, false)).collect();
        items.push(item_in(Layout::Lockup, "late", true, false));
        let found = newest_live_stream(&initial_data(items), MembersFilter::Any, &empty);
        assert_eq!(found.as_deref(), Some("https://www.youtube.com/watch?v=late"));
    }
}
