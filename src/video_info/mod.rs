mod channel;
mod player;
mod wait;
mod watch_mode;
mod ytdlp_mode;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use tokio_util::sync::CancellationToken;

use crate::formats::{self, UrlMap};
use crate::http::Http;
use crate::input_url::InputUrl;
use crate::live_from::{is_offset, looks_back};
use crate::stream_meta::{apply_metadata, default_metadata};
use crate::types::{
    Action, DEFAULT_POLL_SECS, DEFAULT_TARGET_DURATION_SECS, FormatInfo, FormatSelection, MetaInfo, Options,
    VideoCodec, new_format_info,
};
use crate::util::{Backoff, clock_now, elapsed_at_least, sleep_or_cancel};
use crate::{log_error, log_general, log_info, log_warn};

/// Minimum time between two extractions; little changes faster than this.
const MIN_UPDATE_INTERVAL: Duration = Duration::from_secs(DEFAULT_POLL_SECS);
const MAX_RETRIES: u32 = 3;
const RETRY_DELAY: Duration = Duration::from_secs(2);
/// Before believing that a stream being recorded went away.
#[cfg(not(test))]
const SECOND_LOOK_DELAY: Duration = Duration::from_secs(20);
#[cfg(test)]
const SECOND_LOOK_DELAY: Duration = Duration::from_millis(20);

const ENDED_MESSAGE: &str = "Livestream has already ended; its live download no longer exists. Use yt-dlp instead.";

pub struct Extractor {
    pub opts: Arc<Options>,
    pub http: Http,
    pub cancel: CancellationToken,

    /// Page to query: a watch URL, or a channel's /live URL until resolved.
    pub page_url: String,
    pub is_channel: bool,
    pub channel_url: Option<String>,
    pub members_only: bool,
    pub video_id: String,
    /// Video IDs already recorded by `--monitor-channel`, skipped before yt-dlp.
    pub skip_ids: HashSet<String>,
    /// `skip_ids` plus live streams found unusable while waiting on the
    /// channel, passed over when picking one from /streams.
    pub(super) channel_skip_ids: HashSet<String>,
    /// Live streams whose status can still change (e.g. `UNPLAYABLE` as it
    /// starts), skipped for the given number of further channel polls.
    pub(super) channel_skip_polls: HashMap<String, u32>,
    pub skipped_already_recorded: bool,
    /// The stream found on the channel was passed over; look up the
    /// channel again (a loop, not recursion, since a temporary skip can
    /// repeat for hours).
    recheck_channel: bool,
    /// YouTube has no such channel (already logged).
    pub channel_missing: bool,
    /// For bot checks that yt-dlp runs into while waiting on a channel.
    pub(super) blocked_backoff: Backoff,
    /// The last lookup failed on a network or server error that may pass,
    /// so `--monitor-channel` doesn't count it against the stream.
    pub transient_failure: bool,

    pub wait: Action,
    /// Poll interval while waiting; `None` = use the scheduled start time.
    pub retry_secs: Option<u64>,
    /// Qualities from the CLI (or prompted while waiting).
    pub selected: Vec<String>,
    /// Codec preference from the CLI; `None` = default order.
    pub codecs: Option<[VideoCodec; 3]>,
    /// Video itag once chosen: `Some(None)` = audio only. Later refreshes
    /// reuse it instead of selecting again.
    pub fixed_itag: Option<Option<u32>>,

    printed_info: Option<(String, String)>,
    pub(super) reported_unusable: HashSet<(String, String)>,
    pub in_progress: bool,
    pub live: bool,
    pub unavailable: bool,
    /// Both clocks, so a suspend (e.g. during `--start-delay`) counts as
    /// time passed and doesn't block the next extraction.
    last_updated: Option<(SystemTime, Instant)>,

    pub target_duration: u32,
    pub last_sq: Option<u64>,
    pub format_info: FormatInfo,
    pub metadata: MetaInfo,
    pub thumbnail: String,
}

impl Extractor {
    pub fn new(
        opts: Arc<Options>,
        http: Http,
        cancel: CancellationToken,
        input: &InputUrl,
        skip_ids: &HashSet<String>,
    ) -> Self {
        let (is_channel, video_id) = match input {
            InputUrl::Channel { .. } => (true, String::new()),
            InputUrl::Video { id } => (false, id.clone()),
        };
        let selected = opts.quality.as_deref().map(formats::parse_quality_selection).unwrap_or_default();
        Self {
            page_url: input.page_url(),
            is_channel,
            channel_url: is_channel.then(|| input.page_url()),
            members_only: opts.members_only && is_channel,
            video_id,
            skip_ids: skip_ids.clone(),
            channel_skip_ids: skip_ids.clone(),
            channel_skip_polls: HashMap::new(),
            skipped_already_recorded: false,
            recheck_channel: false,
            channel_missing: false,
            blocked_backoff: Backoff::default(),
            transient_failure: false,
            wait: opts.wait,
            retry_secs: opts.retry_stream.map(|duration| duration.as_secs()),
            selected,
            codecs: opts.codecs,
            fixed_itag: opts.audio_only.then_some(None),
            printed_info: None,
            reported_unusable: HashSet::new(),
            in_progress: false,
            live: false,
            unavailable: false,
            last_updated: None,
            target_duration: DEFAULT_TARGET_DURATION_SECS,
            last_sq: None,
            format_info: new_format_info(),
            metadata: default_metadata(&opts.metadata_overrides),
            thumbnail: String::new(),
            opts,
            http,
            cancel,
        }
    }

    /// Whether extraction may run now: not within the cooldown after the
    /// last one, and the stream isn't unavailable.
    pub fn due(&self) -> bool {
        !self.unavailable
            && !self.cancel.is_cancelled()
            && self.last_updated.is_none_or(|updated| elapsed_at_least(updated, MIN_UPDATE_INTERVAL))
    }

    /// Before waiting for a scheduled stream, ask for the quality so nobody
    /// needs to be around when it starts.
    /// `false` if no valid quality was given (see `prompt_quality`).
    #[must_use]
    async fn ask_ahead(&mut self) -> bool {
        if self.selected.is_empty() && self.fixed_itag.is_none() {
            let qualities = formats::selectable_qualities(self.opts.video_only);
            let Some(selected) = formats::prompt_quality(&qualities, true).await else {
                log_error!("No valid quality was given.");
                return false;
            };
            self.selected = selected;
        }
        true
    }

    fn print_info(&mut self, channel: &str, title: &str) {
        if self.in_progress || channel.is_empty() || title.is_empty() {
            return;
        }
        if self
            .printed_info
            .as_ref()
            .is_some_and(|(prev_channel, prev_title)| prev_channel == channel && prev_title == title)
        {
            return;
        }
        log_general!("Channel: {channel}");
        log_general!("Video Title: {title}");
        self.printed_info = Some((channel.to_string(), title.to_string()));
    }

    /// A stream that hasn't started has nothing to seek into; `30m` is
    /// often meant as `--start-delay 30m`.
    pub(super) fn reject_live_from_offset(&self) -> bool {
        if self.opts.live_from.as_deref().is_some_and(is_offset) && !self.starts_at_earliest() {
            log_error!(
                "Option --live-from with a duration or time is not valid for a scheduled stream. Use --start-delay to start later."
            );
            return true;
        }
        false
    }

    /// Whether a `--live-from -30m` from before the stream began means its
    /// beginning: with `--monitor-channel` and `--simultaneous-streams`, an
    /// error would only leave out a stream that has just started.
    pub fn starts_at_earliest(&self) -> bool {
        (self.opts.monitor_channel || self.opts.simultaneous_streams.is_some())
            && self.channel_url.is_some()
            && self.opts.live_from.as_deref().is_some_and(looks_back)
    }

    /// Fetches stream info and selects download URLs (probing `X-Head-Seqnum`
    /// when needed). Returns `None` if nothing usable was found, it's too soon
    /// since the last update, or the user chose not to wait; check `live` /
    /// `unavailable` afterwards.
    pub async fn get_video_info(&mut self) -> Option<FormatSelection> {
        self.fetch_video_info(true).await
    }

    /// Refreshes download URLs for an in-progress stream without probing
    /// `X-Head-Seqnum`.
    pub async fn refresh_urls(&mut self) -> Option<FormatSelection> {
        self.fetch_video_info(false).await
    }

    async fn look_up(&mut self, probe_head: bool) -> Option<FormatSelection> {
        loop {
            let selection = if self.opts.ytdlp_info {
                self.get_video_info_ytdlp(probe_head).await
            } else {
                self.get_video_info_player_response(probe_head).await
            };
            if !std::mem::take(&mut self.recheck_channel) {
                return selection;
            }
        }
    }

    async fn fetch_video_info(&mut self, probe_head: bool) -> Option<FormatSelection> {
        self.transient_failure = false;
        if !self.due() {
            return None;
        }
        let (in_progress, live) = (self.in_progress, self.live);
        let mut selection = self.look_up(probe_head).await;
        // Go believed the first answer, so one brief error page or wrong
        // status ended the recording of a stream that went on.
        if in_progress && (self.unavailable || (live && !self.live)) && !self.cancel.is_cancelled() {
            let seconds = SECOND_LOOK_DELAY.as_secs();
            if self.unavailable {
                log_warn!("The stream seems to be unavailable; checking once more in {seconds} seconds");
            } else {
                log_info!("The stream seems to have ended; checking once more in {seconds} seconds");
            }
            if sleep_or_cancel(&self.cancel, SECOND_LOOK_DELAY).await {
                (self.unavailable, self.live) = (false, live);
                selection = self.look_up(probe_head).await.or(selection);
            }
        }
        // A failed extraction can take minutes, and the workers queued on the
        // refresh lock would each run another one right away.
        self.last_updated = Some(clock_now());
        selection
    }

    pub(super) fn apply_timing(&mut self, last_sq: Option<u64>, target_duration: u32) {
        if let Some(sequence) = last_sq {
            self.last_sq = Some(sequence);
        }
        if target_duration > 0 {
            self.target_duration = target_duration;
        }
    }

    pub(super) fn finish_selection(
        &mut self,
        sel: &FormatSelection,
        format_info: FormatInfo,
        thumbnail: String,
        live: bool,
    ) {
        self.format_info = format_info;
        sel.describe(&mut self.format_info);
        self.metadata = apply_metadata(&default_metadata(&self.opts.metadata_overrides), &self.format_info);
        self.thumbnail = thumbnail;
        self.in_progress = true;
        self.live = live;
        self.channel_skip_ids.clear();
        self.channel_skip_polls.clear();
        self.reported_unusable.clear();
    }

    /// Chooses formats: interactively the first time, then the same itag on
    /// later refreshes. With `partial`, one of audio and video is enough.
    pub(super) async fn select(&mut self, urls: &UrlMap, partial: bool) -> Option<FormatSelection> {
        if urls.is_empty() {
            log_error!("No download URLs found");
            return None;
        }
        let video_only = self.opts.video_only;
        let sel = match self.fixed_itag {
            Some(itag) => formats::select_fixed(urls, itag, video_only),
            // Kept until a stream passes: a channel wait may pass this one
            // over and select again for the next.
            None => formats::select_interactive(
                urls,
                self.selected.clone(),
                self.codecs.as_ref().map(<[VideoCodec; 3]>::as_slice),
                video_only,
            )
            .await
            .inspect_err(|error| log_error!("{error}"))
            .ok()?,
        };
        if let Err(error) = formats::validate(&sel, video_only) {
            if partial && (sel.audio_url.is_some() || sel.video_url.is_some()) {
                log_warn!("Only some download URLs could be refreshed: {error}");
                return Some(sel);
            }
            log_error!("{error}");
            return None;
        }
        if self.fixed_itag.is_none() {
            self.fixed_itag = Some(sel.video_itag);
            self.selected.clear();
        }
        Some(sel)
    }
}
