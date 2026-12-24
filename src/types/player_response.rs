//! Every field defaults so partial responses still parse.

use std::fmt;
use std::marker::PhantomData;

use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, IgnoredAny, SeqAccess, Visitor};

pub const PLAYABLE_OK: &str = "OK";
pub const PLAYABLE_OFFLINE: &str = "LIVE_STREAM_OFFLINE";
pub const PLAYABLE_UNPLAYABLE: &str = "UNPLAYABLE";
pub const PLAYABLE_ERROR: &str = "ERROR";

/// Deserializes only the first element of a JSON array, skipping the rest
/// without allocating or parsing their fields.
#[derive(Debug)]
pub struct FirstOnly<T>(Option<T>);

impl<T> Default for FirstOnly<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> FirstOnly<T> {
    pub fn first(&self) -> Option<&T> {
        self.0.as_ref()
    }

    pub fn into_first(self) -> Option<T> {
        self.0
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for FirstOnly<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FirstVisitor<T>(PhantomData<T>);
        impl<'de, T: DeserializeOwned> Visitor<'de> for FirstVisitor<T> {
            type Value = FirstOnly<T>;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a sequence")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let first = seq.next_element::<T>()?;
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(FirstOnly(first))
            }
        }
        deserializer.deserialize_seq(FirstVisitor(PhantomData))
    }
}

macro_rules! wrap {
    ($($(#[$meta:meta])* $name:ident { $field:ident : $ty:ty }),* $(,)?) => {
        $(
            $(#[$meta])*
            #[derive(Debug, Default, Deserialize)]
            #[serde(rename_all = "camelCase", default)]
            pub struct $name {
                pub $field: $ty,
            }
        )*
    };
}

wrap! {
    ResponseContext { main_app_web_response_context: MainAppWebResponseContext },
    MainAppWebResponseContext { logged_out: bool },
    LiveStreamability { live_streamability_renderer: LiveStreamabilityRenderer },
    OfflineSlate { live_stream_offline_slate_renderer: OfflineSlateRenderer },
    /// Unix seconds as a string.
    OfflineSlateRenderer { scheduled_start_time: String },
    StreamingData { adaptive_formats: FirstOnly<AdaptiveFormat> },
    AdaptiveFormat { target_duration_sec: f64 },
    Microformat { player_microformat_renderer: PlayerMicroformatRenderer },
    Thumbnails { thumbnails: FirstOnly<Thumbnail> },
    Thumbnail { url: String },
    InitialDataContents { two_column_browse_results_renderer: TwoColumnBrowseResults },
    TwoColumnBrowseResults { tabs: Vec<Tab> },
    Tab { tab_renderer: TabRenderer },
    Endpoint { command_metadata: CommandMetadata },
    CommandMetadata { web_command_metadata: WebCommandMetadata },
    WebCommandMetadata { url: String },
    TabContent { rich_grid_renderer: RichGridRenderer },
    RichGridRenderer { contents: Vec<RichGridContent> },
    RichGridContent { rich_item_renderer: RichItemRenderer },
    RichItemRenderer { content: RichItemContent },
    LockupImage { thumbnail_view_model: ThumbnailViewModel },
    ThumbnailViewModel { overlays: Vec<ThumbnailViewOverlay> },
    BottomOverlay { badges: Vec<ThumbnailBadge> },
    OverlayBadges { thumbnail_badges: Vec<ThumbnailBadge> },
    ThumbnailBadge { thumbnail_badge_view_model: LockupBadge },
    LockupMetadata { lockup_metadata_view_model: LockupMetadataViewModel },
    LockupMetadataViewModel { metadata: LockupMetadataContent },
    LockupMetadataContent { content_metadata_view_model: ContentMetadataViewModel },
    ContentMetadataViewModel { metadata_rows: Vec<MetadataRow> },
    MetadataRow { badges: Vec<MetadataBadge> },
    MetadataBadge { badge_view_model: LockupBadge },
    LockupBadge { badge_style: LockupBadgeStyle },
    ThumbnailOverlay { thumbnail_overlay_time_status_renderer: VideoBadge },
    Badge { metadata_badge_renderer: VideoBadge },
    VideoBadge { style: VideoBadgeStyle },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum LockupBadgeStyle {
    #[serde(rename = "BADGE_MEMBERS_ONLY")]
    MembersOnly,
    #[serde(rename = "THUMBNAIL_OVERLAY_BADGE_STYLE_LIVE")]
    Live,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum VideoBadgeStyle {
    #[serde(rename = "LIVE")]
    Live,
    #[serde(rename = "BADGE_STYLE_TYPE_MEMBERS_ONLY")]
    MembersOnly,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct YtInitialData {
    pub response_context: ResponseContext,
    pub contents: InitialDataContents,
}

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
pub struct PlayabilityStatus {
    pub status: String,
    pub reason: String,
    pub live_streamability: LiveStreamability,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LiveStreamabilityRenderer {
    pub video_id: String,
    pub offline_slate: OfflineSlate,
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
pub struct PlayerMicroformatRenderer {
    pub thumbnail: Thumbnails,
    pub live_broadcast_details: LiveBroadcastDetails,
    /// `YYYY-MM-DD...`
    pub publish_date: String,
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
pub struct TabRenderer {
    pub endpoint: Endpoint,
    pub content: TabContent,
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
pub struct ThumbnailViewOverlay {
    pub thumbnail_bottom_overlay_view_model: BottomOverlay,
    pub thumbnail_overlay_badge_view_model: OverlayBadges,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VideoRenderer {
    pub video_id: String,
    pub thumbnail_overlays: Vec<ThumbnailOverlay>,
    pub badges: Vec<Badge>,
}
