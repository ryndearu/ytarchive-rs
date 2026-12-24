use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::error::Result;
use crate::http::Http;
use crate::log::spawn_for_stream;
use crate::types::{
    AUDIO_ITAG, DataType, FormatSelection, FragmentUrl, LiveStatus, Options, PerType, URL_REFRESH_INTERVAL_SECS,
    YtdlpExtraction,
};
use crate::util::{clock_now, elapsed_at_least, lock};
use crate::video_info::Extractor;
use crate::{log_debug, log_warn, ytdlp};

pub struct Session {
    pub opts: Arc<Options>,
    pub http: Http,
    pub cancel: CancellationToken,
    /// `None` for a kept download, whose stream can't be looked up anymore.
    extractor: Option<tokio::sync::Mutex<Extractor>>,
    page_url: String,
    video_itag: Option<u32>,
    live: AtomicBool,
    unavailable: AtomicBool,
    /// The last scheduled refresh said that the stream is over: ended or
    /// unavailable.
    seems_over: AtomicBool,
    target_duration: AtomicU32,
    urls: PerType<Mutex<Option<FragmentUrl>>>,
    /// Every URL used so far, oldest first. Recovery tries them all, since
    /// a URL from an earlier refresh may still work when a newer one doesn't.
    known: PerType<Mutex<Vec<FragmentUrl>>>,
    finished: PerType<AtomicBool>,
    /// Both clocks at the last URL refresh so system sleep/suspend counts
    /// toward the 5-hour interval while backward clock jumps cannot stall it.
    last_url_refresh: Mutex<(SystemTime, Instant)>,
}

impl Session {
    pub fn new(
        opts: Arc<Options>,
        http: Http,
        cancel: CancellationToken,
        extractor: Option<Extractor>,
        sel: &FormatSelection,
        live: bool,
        target_duration: u32,
    ) -> Arc<Self> {
        let page_url = extractor.as_ref().map(|inner| inner.page_url.clone()).unwrap_or_default();
        let session = Self {
            opts,
            http,
            cancel,
            extractor: extractor.map(tokio::sync::Mutex::new),
            page_url,
            video_itag: sel.video_itag,
            live: AtomicBool::new(live),
            unavailable: AtomicBool::new(false),
            seems_over: AtomicBool::new(false),
            target_duration: AtomicU32::new(target_duration.max(1)),
            urls: PerType::default(),
            known: PerType::default(),
            finished: PerType::default(),
            last_url_refresh: Mutex::new(clock_now()),
        };
        session.apply_selection(sel);
        Arc::new(session)
    }

    /// A stream without a new URL keeps the current one. Returns whether none
    /// had to.
    fn apply_selection(&self, sel: &FormatSelection) -> bool {
        let mut complete = true;
        for (data_type, url) in [(DataType::Audio, &sel.audio_url), (DataType::Video, &sel.video_url)] {
            match url {
                Some(url) => self.set_url(data_type, url.clone()),
                None => complete &= !self.has_url(data_type),
            }
        }
        complete
    }

    fn set_url(&self, data_type: DataType, url: FragmentUrl) {
        self.remember(data_type, &url);
        *lock(self.urls.get(data_type)) = Some(url);
    }

    pub fn remember(&self, data_type: DataType, url: &FragmentUrl) {
        let mut known = lock(self.known.get(data_type));
        if !known.contains(url) {
            known.push(url.clone());
        }
    }

    /// Prepends URLs saved by an earlier run, which are older than the ones
    /// this run obtained.
    pub fn remember_older(&self, data_type: DataType, older: Vec<FragmentUrl>) {
        let mut known = lock(self.known.get(data_type));
        let mut combined: Vec<FragmentUrl> = Vec::with_capacity(older.len() + known.len());
        for url in older {
            if !known.contains(&url) && !combined.contains(&url) {
                combined.push(url);
            }
        }
        combined.extend(known.drain(..));
        *known = combined;
    }

    pub fn url(&self, data_type: DataType) -> Option<FragmentUrl> {
        lock(self.urls.get(data_type)).clone()
    }

    fn has_url(&self, data_type: DataType) -> bool {
        lock(self.urls.get(data_type)).is_some()
    }

    fn url_is(&self, data_type: DataType, url: &FragmentUrl) -> bool {
        lock(self.urls.get(data_type)).as_ref() == Some(url)
    }

    fn has_url_other_than(&self, data_type: DataType, old: &FragmentUrl) -> bool {
        lock(self.urls.get(data_type)).as_ref().is_some_and(|url| url != old)
    }

    /// Every URL used for `data_type`, newest first.
    pub fn known_urls(&self, data_type: DataType) -> Vec<FragmentUrl> {
        lock(self.known.get(data_type)).iter().rev().cloned().collect()
    }

    /// Every URL used for `data_type`, oldest first (matching SQLite `urls` rowid order).
    pub fn known_urls_oldest_first(&self, data_type: DataType) -> Vec<FragmentUrl> {
        lock(self.known.get(data_type)).clone()
    }

    pub fn known_url_count(&self, data_type: DataType) -> usize {
        lock(self.known.get(data_type)).len()
    }

    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::Relaxed)
    }

    /// What a refresh finding the stream ended would do.
    #[cfg(test)]
    pub fn set_live(&self, live: bool) {
        self.live.store(live, Ordering::Relaxed);
    }

    pub fn is_unavailable(&self) -> bool {
        self.unavailable.load(Ordering::Relaxed)
    }

    pub fn set_unavailable(&self) {
        self.unavailable.store(true, Ordering::Relaxed);
    }

    pub fn target_duration(&self) -> u32 {
        self.target_duration.load(Ordering::Relaxed)
    }

    pub fn is_finished(&self, data_type: DataType) -> bool {
        self.finished.get(data_type).load(Ordering::Relaxed)
    }

    pub fn set_finished(&self, data_type: DataType) {
        self.finished.get(data_type).store(true, Ordering::Relaxed);
    }

    pub fn is_stopping(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Stops all downloads (Ctrl-C, fatal write errors, capture end).
    pub fn stop(&self) {
        self.cancel.cancel();
        self.set_finished(DataType::Audio);
        self.set_finished(DataType::Video);
    }

    /// Re-runs extraction to update live status and URLs.
    async fn run_refresh(&self, extractor: &mut Extractor) {
        let sel = extractor.refresh_urls().await;
        self.live.store(extractor.live, Ordering::Relaxed);
        self.unavailable.store(extractor.unavailable, Ordering::Relaxed);
        if extractor.target_duration > 0 {
            self.target_duration.store(extractor.target_duration, Ordering::Relaxed);
        }
        if sel.is_some_and(|sel| self.apply_selection(&sel)) {
            *lock(&self.last_url_refresh) = clock_now();
        }
    }

    /// Refreshes unless another worker already replaced `current`. Waits for
    /// an in-flight refresh rather than skipping and burning retries on the
    /// old URL. Returns whether `data_type` now has a different URL.
    pub async fn refresh_url_if_unchanged(&self, data_type: DataType, current: &FragmentUrl) -> bool {
        if !self.url_is(data_type, current) {
            return self.has_url(data_type);
        }
        let Some(mutex) = &self.extractor else {
            return false;
        };
        if self.is_unavailable() {
            return false;
        }
        let mut extractor = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return false,
            guard = mutex.lock() => guard,
        };
        if self.url_is(data_type, current) && !self.is_unavailable() && extractor.due() {
            log_debug!("{}: Attempting to retrieve a new download URL", data_type.as_str());
            self.run_refresh(&mut extractor).await;
        }
        self.has_url_other_than(data_type, current)
    }

    #[cfg(test)]
    pub fn for_test(opts: Options, audio: Option<FragmentUrl>, live: bool) -> Arc<Self> {
        Self::for_test_with(Arc::new(opts), audio, live, None)
    }

    #[cfg(test)]
    pub fn for_test_with(
        opts: Arc<Options>,
        audio: Option<FragmentUrl>,
        live: bool,
        extractor: Option<Extractor>,
    ) -> Arc<Self> {
        let sel = FormatSelection {
            label: "audio_only".into(),
            codec: None,
            video_itag: None,
            audio_url: audio,
            video_url: None,
        };
        let http = if opts.proxy.is_none() && opts.ip_version == crate::types::IpVersion::Any {
            crate::test_http::client()
        } else {
            Http::new(&opts, Default::default()).unwrap()
        };
        Self::new(opts, http, CancellationToken::new(), extractor, &sel, live, 1)
    }
}

const REFRESH_CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// A failed scheduled refresh is tried again this soon rather than after
/// another full interval, by which time the URLs would have expired.
const FAILED_REFRESH_RETRY: Duration = Duration::from_secs(5 * 60);

impl Session {
    /// Background task replacing URLs every 5 hours (before they expire)
    /// without pausing downloads. A failed refresh keeps the current URLs.
    pub fn spawn_periodic_refresh(self: &Arc<Self>) -> Option<JoinHandle<()>> {
        self.extractor.as_ref()?;
        Some(spawn_for_stream({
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

    /// A stream is believed to be over only the second time in a row: the URLs
    /// in use still work, and one brief error ended the recording of a stream
    /// that went on. Returns whether to believe it now.
    fn is_over(&self, reason: &str) -> bool {
        if !self.is_live() || self.seems_over.swap(true, Ordering::Relaxed) {
            return true;
        }
        log_warn!(
            "Scheduled URL refresh: the stream seems to be over ({reason}); checking once more in {} minutes",
            FAILED_REFRESH_RETRY.as_secs() / 60
        );
        false
    }

    pub(crate) fn apply_periodic_refresh(&self, info: Result<YtdlpExtraction>) -> bool {
        let (need_audio, need_video) = self.periodic_refresh_targets();
        if !need_audio && !need_video {
            return true;
        }
        let info = match info {
            Ok(info) => info,
            Err(error)
                if (ytdlp::is_ended_error(&error) || ytdlp::is_permanent_error(&error))
                    && !self.is_over(&error.to_string()) =>
            {
                return false;
            }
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
            self.set_url(DataType::Audio, url);
        }
        if let Some(url) = video_url {
            self.set_url(DataType::Video, url);
        }
        if audio_ok && video_ok {
            self.seems_over.store(false, Ordering::Relaxed);
            *lock(&self.last_url_refresh) = clock_now();
            return true;
        }
        if matches!(info.live_status, LiveStatus::WasLive | LiveStatus::PostLive | LiveStatus::NotLive)
            && info.urls.is_empty()
        {
            if !self.is_over("no live URLs") {
                return false;
            }
            self.live.store(false, Ordering::Relaxed);
            *lock(&self.last_url_refresh) = clock_now();
            log_debug!("Scheduled URL refresh saw stream ended without live URLs; stopping periodic retries");
            return true;
        }
        self.seems_over.store(false, Ordering::Relaxed);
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::test_http;
    use crate::types::{DataType, FormatSelection, FragmentUrl, LiveStatus, Options, YtdlpExtraction};

    fn session_with_audio_and_video() -> Arc<Session> {
        let opts = Arc::new(Options::default());
        let selection = FormatSelection {
            label: "1080p60".into(),
            codec: None,
            video_itag: Some(299),
            audio_url: Some(FragmentUrl::with_sq_param("https://old/a?itag=140&noclen=1")),
            video_url: Some(FragmentUrl::with_sq_param("https://old/v?itag=299&noclen=1")),
        };
        Session::new(opts, test_http::client(), CancellationToken::new(), None, &selection, true, 5)
    }

    #[test]
    fn periodic_refresh_updates_urls_and_handles_finished_or_ended_streams() {
        for (case, finish_audio, update_video, live_status, expect_stop, expect_live, expect_new_video) in [
            ("partial", false, true, LiveStatus::IsLive, false, true, true),
            ("finished-audio", true, true, LiveStatus::IsLive, true, true, true),
            ("ended", false, false, LiveStatus::WasLive, true, false, false),
        ] {
            let session = session_with_audio_and_video();
            if finish_audio {
                session.set_finished(DataType::Audio);
            }
            let mut urls = HashMap::new();
            if update_video {
                urls.insert(299, FragmentUrl::with_sq_param("https://new/v?itag=299&noclen=1"));
            }
            let info = YtdlpExtraction { urls, live_status, ..Default::default() };
            if case == "ended" {
                assert!(!session.apply_periodic_refresh(Ok(info.clone())), "{case}: believed the second time");
                assert!(session.is_live(), "{case}");
            }
            assert_eq!(session.apply_periodic_refresh(Ok(info)), expect_stop, "{case}");
            assert_eq!(session.is_live(), expect_live, "{case}");
            assert_eq!(
                session.url(DataType::Audio).unwrap().for_seq(1),
                "https://old/a?itag=140&noclen=1&sq=1",
                "{case}"
            );
            let expected_video = if expect_new_video {
                "https://new/v?itag=299&noclen=1&sq=1"
            } else {
                "https://old/v?itag=299&noclen=1&sq=1"
            };
            assert_eq!(session.url(DataType::Video).unwrap().for_seq(1), expected_video, "{case}");
        }

        // Only the second refusal in a row ends the recording.
        let session = session_with_audio_and_video();
        let refused = || Err(ytdlp::failure("ERROR: [youtube] x: Video unavailable"));
        assert!(!session.apply_periodic_refresh(refused()));
        assert!(session.is_live() && !session.is_unavailable());
        assert!(session.apply_periodic_refresh(refused()));
        assert!(!session.is_live() && session.is_unavailable());
    }
}
