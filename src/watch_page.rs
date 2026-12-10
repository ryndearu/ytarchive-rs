//! Scraping YouTube watch/channel pages for embedded JSON
//! (`ytInitialPlayerResponse`, `ytInitialData`).

use std::collections::HashSet;

use bytes::Bytes;
use serde::de::DeserializeOwned;
#[cfg(test)]
use serde::de::IgnoredAny;
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};
use crate::http::Http;
use crate::log_debug;
use crate::types::player_response::{LockupBadgeStyle, VideoBadgeStyle};
use crate::types::{PlayerResponse, RichItemContent, YtInitialData};

pub const PLAYER_RESPONSE_DECL: &str = "var ytInitialPlayerResponse =";
pub const INITIAL_DATA_DECL: &str = "var ytInitialData =";
const CANONICAL_WATCH_LINK: &[u8] = br#"<link rel="canonical" href="https://www.youtube.com/watch?v="#;
/// Membership streams are near the top; don't scan the whole /streams tab.
const MAX_STREAM_ITEM_CHECK: usize = 5;

/// Which `/streams` items count, by their members-only badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MembersFilter {
    /// `--members-only`.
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

/// Returns the JSON object assigned by `decl` inside a `<script>`.
#[cfg(test)]
pub fn extract_json<'a>(html: &'a str, decl: &str) -> Option<&'a str> {
    let decl_at = html.find(decl)?;
    // The parser stops at the object's end, so the script's end needn't be found.
    let trimmed = html.get(decl_at + decl.len()..)?.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let mut stream = serde_json::Deserializer::from_str(trimmed).into_iter::<IgnoredAny>();
    match stream.next() {
        Some(Ok(IgnoredAny)) => trimmed.get(..stream.byte_offset()),
        _ => None,
    }
}

pub fn parse_player_response_bytes(html: &[u8]) -> Result<PlayerResponse> {
    let result = parse_assigned_json(html, PLAYER_RESPONSE_DECL.as_bytes())
        .ok_or_else(|| Error::InvalidFormat("unable to find the player response in the watch page".into()))?;
    Ok(result?)
}

#[cfg(test)]
pub fn parse_player_response(html: &str) -> Result<PlayerResponse> {
    parse_player_response_bytes(html.as_bytes())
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

#[cfg(test)]
pub fn video_id_from_watch_page(html: &str) -> Option<String> {
    video_id_from_watch_page_bytes(html.as_bytes())
}

/// Watch URL of the first currently-live item on a channel's /streams tab not
/// in `skip_ids` that `members` lets through.
pub fn newest_live_stream(data: &YtInitialData, members: MembersFilter, skip_ids: &HashSet<String>) -> Option<String> {
    let contents = data
        .contents
        .two_column_browse_results_renderer
        .tabs
        .iter()
        .rev()
        .find(|tab| tab.tab_renderer.endpoint.command_metadata.web_command_metadata.url.ends_with("/streams"))
        .map(|tab| &tab.tab_renderer.content.rich_grid_renderer.contents)?;

    contents
        .iter()
        .take(MAX_STREAM_ITEM_CHECK)
        .filter_map(|content| stream_item(&content.rich_item_renderer.content))
        .filter(|item| item.live && !skip_ids.contains(item.id))
        .find(|item| match members {
            MembersFilter::Only => item.members(),
            MembersFilter::Exclude => !item.members(),
            MembersFilter::Any => true,
        })
        .map(|item| format!("https://www.youtube.com/watch?v={}", item.id))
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

/// Looks for a live stream on the /streams tab of a channel's /live URL.
pub async fn fetch_newest_live_stream(
    http: &Http,
    live_url: &str,
    members: MembersFilter,
    skip_ids: &HashSet<String>,
    cancel: &CancellationToken,
) -> Result<Option<String>> {
    let streams_url =
        live_url.strip_suffix("/live").map(|base| format!("{base}/streams")).unwrap_or_else(|| live_url.to_string());
    let html = http.get_bytes_cancellable(&streams_url, cancel).await?;
    // Not "no stream": --members-only would wait on it silently forever.
    let Some(parsed) = parse_assigned_json::<YtInitialData>(&html, INITIAL_DATA_DECL.as_bytes()) else {
        return Err(Error::BadPage(format!("{streams_url} has no channel data")));
    };
    let data =
        parsed.map_err(|error| Error::BadPage(format!("could not read the channel data of {streams_url}: {error}")))?;
    Ok(newest_live_stream(&data, members, skip_ids))
}

/// HTML bytes for the stream's watch page, and whether it is one (`false` for a
/// channel's /live page). For channel URLs, a live item on the /streams tab
/// is preferred; members-only mode never falls back to /live.
pub async fn get_video_html(
    http: &Http,
    page_url: &str,
    is_channel: bool,
    members: MembersFilter,
    skip_ids: &HashSet<String>,
    cancel: &CancellationToken,
) -> Result<(Bytes, bool)> {
    let members_only = members == MembersFilter::Only;
    if is_channel {
        match fetch_newest_live_stream(http, page_url, members, skip_ids, cancel).await {
            Ok(Some(stream_url)) => match http.get_bytes_cancellable(&stream_url, cancel).await {
                Ok(page) => return Ok((page, true)),
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(error) if members_only => {
                    log_debug!("Failed to retrieve {stream_url}: {error}");
                    return Err(error);
                }
                Err(error) => log_debug!("Failed to retrieve {stream_url}: {error}"),
            },
            Ok(None) => {}
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(error) if members_only => {
                log_debug!("Failed to check /streams for {page_url}: {error}");
                return Err(error);
            }
            Err(error) => log_debug!("Failed to check /streams for {page_url}: {error}"),
        }
    }
    if members_only {
        return Err(Error::NoMembersStream);
    }
    match http.get_bytes_cancellable(page_url, cancel).await {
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
mod tests;
