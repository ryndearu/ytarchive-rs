//! The scheduled background URL refresh.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use tokio::task::JoinHandle;

use super::Session;
use crate::error::Result;
use crate::types::{AUDIO_ITAG, DataType, LiveStatus, URL_REFRESH_INTERVAL_SECS, YtdlpExtraction};
use crate::util::{clock_now, elapsed_at_least, lock};
use crate::{log_debug, log_warn, ytdlp};

const REFRESH_CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// A failed scheduled refresh is tried again this soon rather than after
/// another full interval, by which time the URLs would have expired.
const FAILED_REFRESH_RETRY: Duration = Duration::from_secs(5 * 60);

impl Session {
    /// Background task replacing URLs every 5 hours (before they expire)
    /// without pausing downloads. A failed refresh keeps the current URLs.
    pub fn spawn_periodic_refresh(self: &Arc<Self>) -> Option<JoinHandle<()>> {
        self.extractor.as_ref()?;
        Some(tokio::spawn({
            let session = Arc::clone(self);
            async move {
                let interval = Duration::from_secs(URL_REFRESH_INTERVAL_SECS);
                let mut failed_at: Option<(SystemTime, Instant)> = None;
                loop {
                    tokio::select! {
                        biased;
                        _ = session.cancel.cancelled() => return,
                        _ = tokio::time::sleep(REFRESH_CHECK_INTERVAL) => {}
                    }
                    if session.is_unavailable() {
                        return;
                    }
                    let (need_audio, need_video) = session.periodic_refresh_targets();
                    if !need_audio && !need_video {
                        return;
                    }
                    let last = *lock(&session.last_url_refresh);
                    if !elapsed_at_least(last, interval) {
                        failed_at = None;
                        continue;
                    }
                    if failed_at.is_some_and(|at| !elapsed_at_least(at, FAILED_REFRESH_RETRY)) {
                        continue;
                    }
                    failed_at = if session.periodic_refresh_once().await { None } else { Some(clock_now()) };
                }
            }
        }))
    }

    fn periodic_refresh_targets(&self) -> (bool, bool) {
        let need_audio = !self.opts.video_only && self.has_url(DataType::Audio) && !self.is_finished(DataType::Audio);
        let need_video =
            self.video_itag.is_some() && self.has_url(DataType::Video) && !self.is_finished(DataType::Video);
        (need_audio, need_video)
    }

    /// Returns `false` if the refresh failed and should be tried again soon.
    async fn periodic_refresh_once(&self) -> bool {
        let Some(mutex) = &self.extractor else { return true };
        // Don't overlap with a retry-triggered refresh.
        let Ok(mut extractor) = mutex.try_lock() else { return true };
        if self.is_stopping() || self.is_unavailable() {
            return true;
        }
        let (need_audio, need_video) = self.periodic_refresh_targets();
        if !need_audio && !need_video {
            return true;
        }
        log_debug!("Refreshing download URLs in background (5-hour interval)");
        let info = ytdlp::extract_urls(&self.opts, &self.page_url, true, &self.cancel).await;
        if self.is_stopping() || self.is_unavailable() {
            return true;
        }
        let applied = self.apply_periodic_refresh(info);
        // A later retry refresh that fails copies `extractor.live` back into
        // the session, which would mark the ended stream live (or the
        // private one available) again.
        if !self.is_live() {
            extractor.live = false;
        }
        extractor.unavailable |= self.is_unavailable();
        applied
    }

    pub(crate) fn apply_periodic_refresh(&self, info: Result<YtdlpExtraction>) -> bool {
        let (need_audio, need_video) = self.periodic_refresh_targets();
        if !need_audio && !need_video {
            return true;
        }
        let info = match info {
            Ok(info) => info,
            Err(error) if ytdlp::is_ended_error(&error) => {
                log_debug!("Scheduled URL refresh: the stream ended: {error}");
                self.live.store(false, Ordering::Relaxed);
                return true;
            }
            Err(error) if ytdlp::is_permanent_error(&error) => {
                log_warn!("Scheduled URL refresh: the stream can no longer be downloaded: {error}");
                self.live.store(false, Ordering::Relaxed);
                self.set_unavailable();
                return true;
            }
            Err(error) => {
                log_warn!(
                    "Scheduled URL refresh failed ({error}); continuing with existing URLs and trying again in {} minutes",
                    FAILED_REFRESH_RETRY.as_secs() / 60
                );
                return false;
            }
        };
        let fresh = |itag: u32| info.urls.get(&itag).filter(|url| url.is_fragmented()).cloned();
        let audio_url = need_audio.then(|| fresh(AUDIO_ITAG)).flatten();
        let video_url = need_video.then(|| self.video_itag.and_then(fresh)).flatten();
        let audio_ok = !need_audio || audio_url.is_some();
        let video_ok = !need_video || video_url.is_some();
        let applied_any = audio_url.is_some() || video_url.is_some();
        if let Some(url) = audio_url {
            self.set_url(DataType::Audio, Some(url));
        }
        if let Some(url) = video_url {
            self.set_url(DataType::Video, Some(url));
        }
        if audio_ok && video_ok {
            *lock(&self.last_url_refresh) = clock_now();
            return true;
        }
        if matches!(info.live_status, LiveStatus::WasLive | LiveStatus::PostLive | LiveStatus::NotLive)
            && info.urls.is_empty()
        {
            self.live.store(false, Ordering::Relaxed);
            *lock(&self.last_url_refresh) = clock_now();
            log_debug!("Scheduled URL refresh saw stream ended without live URLs; stopping periodic retries");
            return true;
        }
        let detail = if applied_any {
            "Scheduled URL refresh only partially refreshed active URLs"
        } else {
            "Scheduled URL refresh failed"
        };
        log_warn!(
            "{detail}; continuing with existing URLs and trying again in {} minutes",
            FAILED_REFRESH_RETRY.as_secs() / 60
        );
        false
    }
}
