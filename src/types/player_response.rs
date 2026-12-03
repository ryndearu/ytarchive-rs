//! `ytInitialPlayerResponse` / `ytInitialData` from YouTube pages, trimmed to
//! the fields used. Every field defaults so partial responses still parse.

use serde::Deserialize;

pub const PLAYABLE_OK: &str = "OK";
pub const PLAYABLE_OFFLINE: &str = "LIVE_STREAM_OFFLINE";
pub const PLAYABLE_UNPLAYABLE: &str = "UNPLAYABLE";
pub const PLAYABLE_ERROR: &str = "ERROR";

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PlayerResponse {
    pub response_context: ResponseContext,
    pub playability_status: PlayabilityStatus,
    pub streaming_data: StreamingData,
    pub video_details: VideoDetails,
    pub microformat: Microformat,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ResponseContext {
    pub main_app_web_response_context: MainAppWebResponseContext,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MainAppWebResponseContext {
    pub logged_out: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PlayabilityStatus {
    pub status: String,
    pub reason: String,
    pub live_streamability: LiveStreamability,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LiveStreamability {
    pub live_streamability_renderer: LiveStreamabilityRenderer,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LiveStreamabilityRenderer {
    pub video_id: String,
    pub offline_slate: OfflineSlate,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OfflineSlate {
    pub live_stream_offline_slate_renderer: OfflineSlateRenderer,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OfflineSlateRenderer {
    /// Unix seconds as a string.
    pub scheduled_start_time: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct StreamingData {
    pub adaptive_formats: Vec<AdaptiveFormat>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AdaptiveFormat {
    pub target_duration_sec: f64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VideoDetails {
    pub video_id: String,
    pub title: String,
    pub channel_id: String,
    pub short_description: String,
    pub author: String,
    pub is_live_content: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Microformat {
    pub player_microformat_renderer: PlayerMicroformatRenderer,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PlayerMicroformatRenderer {
    pub thumbnail: Thumbnails,
    pub live_broadcast_details: LiveBroadcastDetails,
    /// `YYYY-MM-DD...`
    pub publish_date: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Thumbnails {
    pub thumbnails: Vec<Thumbnail>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Thumbnail {
    pub url: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LiveBroadcastDetails {
    pub is_live_now: bool,
    /// RFC 3339.
    pub start_timestamp: String,
    pub end_timestamp: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct YtInitialData {
    pub contents: InitialDataContents,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InitialDataContents {
    pub two_column_browse_results_renderer: TwoColumnBrowseResults,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TwoColumnBrowseResults {
    pub tabs: Vec<Tab>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Tab {
    pub tab_renderer: TabRenderer,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct TabRenderer {
    pub endpoint: Endpoint,
    pub content: TabContent,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Endpoint {
    pub command_metadata: CommandMetadata,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CommandMetadata {
    pub web_command_metadata: WebCommandMetadata,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct WebCommandMetadata {
    pub url: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TabContent {
    pub rich_grid_renderer: RichGridRenderer,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct RichGridRenderer {
    pub contents: Vec<RichGridContent>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RichGridContent {
    pub rich_item_renderer: RichItemRenderer,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct RichItemRenderer {
    pub content: RichItemContent,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RichItemContent {
    /// The older layout; YouTube now sends `lockup_view_model` instead.
    pub video_renderer: VideoRenderer,
    pub lockup_view_model: LockupViewModel,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LockupViewModel {
    pub content_id: String,
    pub content_image: LockupImage,
    pub metadata: LockupMetadata,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LockupImage {
    pub thumbnail_view_model: ThumbnailViewModel,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ThumbnailViewModel {
    pub overlays: Vec<ThumbnailViewOverlay>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ThumbnailViewOverlay {
    pub thumbnail_bottom_overlay_view_model: BottomOverlay,
    pub thumbnail_overlay_badge_view_model: OverlayBadges,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct BottomOverlay {
    pub badges: Vec<ThumbnailBadge>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OverlayBadges {
    pub thumbnail_badges: Vec<ThumbnailBadge>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ThumbnailBadge {
    pub thumbnail_badge_view_model: BadgeStyle,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LockupMetadata {
    pub lockup_metadata_view_model: LockupMetadataViewModel,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LockupMetadataViewModel {
    pub metadata: LockupMetadataContent,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LockupMetadataContent {
    pub content_metadata_view_model: ContentMetadataViewModel,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ContentMetadataViewModel {
    pub metadata_rows: Vec<MetadataRow>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct MetadataRow {
    pub badges: Vec<MetadataBadge>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MetadataBadge {
    pub badge_view_model: BadgeStyle,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct BadgeStyle {
    pub badge_style: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VideoRenderer {
    pub video_id: String,
    pub thumbnail_overlays: Vec<ThumbnailOverlay>,
    pub badges: Vec<Badge>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ThumbnailOverlay {
    pub thumbnail_overlay_time_status_renderer: StyleHolder,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Badge {
    pub metadata_badge_renderer: StyleHolder,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct StyleHolder {
    pub style: String,
}
