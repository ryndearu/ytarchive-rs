//! State shared by all download tasks of one stream: current fragment URLs,
//! live/unavailable/finished flags, and URL refreshing.

mod periodic;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use tokio_util::sync::CancellationToken;

use crate::http::Http;
use crate::log_debug;
use crate::types::{DataType, FormatSelection, FragmentUrl, Options, PerType};
use crate::util::{clock_now, lock};
use crate::video_info::Extractor;

#[cfg(test)]
type RefreshHook = Arc<dyn Fn() -> Option<FragmentUrl> + Send + Sync>;

pub struct Session {
    pub opts: Arc<Options>,
    pub http: Http,
    pub cancel: CancellationToken,
    /// `None` for direct googlevideo URLs, which can't be refreshed.
    extractor: Option<tokio::sync::Mutex<Extractor>>,
    page_url: String,
    video_itag: Option<u32>,
    live: AtomicBool,
    unavailable: AtomicBool,
    target_duration: AtomicU32,
    urls: PerType<Mutex<Option<Arc<FragmentUrl>>>>,
    /// Every URL used so far, oldest first. Recovery tries them all, since
    /// a URL from an earlier refresh may still work when a newer one doesn't.
    known: PerType<Mutex<Vec<FragmentUrl>>>,
    known_count: PerType<AtomicUsize>,
    finished: PerType<AtomicBool>,
    /// Both clocks at the last URL refresh so system sleep/suspend counts
    /// toward the 5-hour interval while backward clock jumps cannot stall it.
    last_url_refresh: Mutex<(SystemTime, Instant)>,
    #[cfg(test)]
    on_refresh: Option<RefreshHook>,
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
            target_duration: AtomicU32::new(target_duration.max(1)),
            urls: PerType::default(),
            known: PerType::default(),
            known_count: PerType::default(),
            finished: PerType::default(),
            last_url_refresh: Mutex::new(clock_now()),
            #[cfg(test)]
            on_refresh: None,
        };
        session.apply_selection(sel);
        Arc::new(session)
    }

    fn apply_selection(&self, sel: &FormatSelection) {
        self.set_url(DataType::Audio, sel.audio_url.clone());
        self.set_url(DataType::Video, sel.video_url.clone());
    }

    fn set_url(&self, data_type: DataType, url: Option<FragmentUrl>) {
        if self.opts.recover_private
            && let Some(new_url) = &url
        {
            self.remember(data_type, new_url);
        }
        *lock(self.urls.get(data_type)) = url.map(Arc::new);
    }

    /// Adds `url` to the URLs recovery can use.
    pub fn remember(&self, data_type: DataType, url: &FragmentUrl) {
        let mut known = lock(self.known.get(data_type));
        if !known.contains(url) {
            known.push(url.clone());
            self.known_count.get(data_type).store(known.len(), Ordering::Relaxed);
        }
    }

    /// Prepends URLs saved by an earlier run, which are older than the ones
    /// this run obtained.
    pub fn remember_older(&self, data_type: DataType, older: Vec<FragmentUrl>) {
        if older.is_empty() {
            return;
        }
        let mut known = lock(self.known.get(data_type));
        let mut combined: Vec<FragmentUrl> = Vec::with_capacity(older.len() + known.len());
        for url in older {
            if !known.contains(&url) && !combined.contains(&url) {
                combined.push(url);
            }
        }
        combined.extend(known.drain(..));
        self.known_count.get(data_type).store(combined.len(), Ordering::Relaxed);
        *known = combined;
    }

    pub fn url(&self, data_type: DataType) -> Option<Arc<FragmentUrl>> {
        lock(self.urls.get(data_type)).clone()
    }

    fn has_url(&self, data_type: DataType) -> bool {
        lock(self.urls.get(data_type)).is_some()
    }

    fn url_is(&self, data_type: DataType, url: &FragmentUrl) -> bool {
        lock(self.urls.get(data_type)).as_deref() == Some(url)
    }

    /// Whether `data_type` has a URL other than `old`.
    fn has_url_other_than(&self, data_type: DataType, old: &FragmentUrl) -> bool {
        lock(self.urls.get(data_type)).as_deref().is_some_and(|url| url != old)
    }

    /// Every URL used for `data_type`, newest first.
    pub fn known_urls(&self, data_type: DataType) -> Vec<FragmentUrl> {
        lock(self.known.get(data_type)).iter().rev().cloned().collect()
    }

    /// Every URL used for `data_type`, oldest first (matching SQLite `urls` rowid order).
    pub fn known_urls_oldest_first(&self, data_type: DataType) -> Vec<FragmentUrl> {
        lock(self.known.get(data_type)).clone()
    }

    /// Number of distinct URLs recorded for `data_type`.
    pub fn known_url_count(&self, data_type: DataType) -> usize {
        self.known_count.get(data_type).load(Ordering::Relaxed)
    }

    /// Until when (Unix seconds) at least one known URL works; `u64::MAX` for
    /// URLs without an `expire` parameter, `None` if all have expired.
    pub fn usable_until(&self, data_type: DataType, now: u64) -> Option<u64> {
        lock(self.known.get(data_type))
            .iter()
            .filter(|url| !url.is_expired(now))
            .map(|url| url.expires_at().unwrap_or(u64::MAX))
            .max()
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

    /// Re-runs extraction to update live status and URLs. Returns whether new
    /// URLs were applied.
    async fn run_refresh(&self, extractor: &mut Extractor) -> bool {
        let sel = extractor.refresh_urls().await;
        self.live.store(extractor.live, Ordering::Relaxed);
        self.unavailable.store(extractor.unavailable, Ordering::Relaxed);
        if extractor.target_duration > 0 {
            self.target_duration.store(extractor.target_duration, Ordering::Relaxed);
        }
        match sel {
            Some(sel) => {
                self.apply_selection(&sel);
                *lock(&self.last_url_refresh) = clock_now();
                true
            }
            None => false,
        }
    }

    /// Refreshes unless another worker already replaced `current`. Waits for
    /// an in-flight refresh rather than skipping and burning retries on the
    /// old URL. Returns whether `data_type` now has a different URL.
    pub async fn refresh_url_if_unchanged(&self, data_type: DataType, current: &FragmentUrl) -> bool {
        if !self.url_is(data_type, current) {
            return self.has_url(data_type);
        }
        #[cfg(test)]
        if let Some(hook) = &self.on_refresh {
            if let Some(url) = hook() {
                self.set_url(data_type, Some(url));
                *lock(&self.last_url_refresh) = clock_now();
            }
            return self.has_url_other_than(data_type, current);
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

    /// Session for tests: fixed URLs, no extractor.
    #[cfg(test)]
    pub fn for_test(opts: Options, audio: Option<FragmentUrl>, live: bool) -> Arc<Self> {
        Self::for_test_inner(opts, audio, live, None)
    }

    #[cfg(test)]
    pub fn for_test_with_refresh(
        opts: Options,
        audio: Option<FragmentUrl>,
        live: bool,
        on_refresh: RefreshHook,
    ) -> Arc<Self> {
        Self::for_test_inner(opts, audio, live, Some(on_refresh))
    }

    #[cfg(test)]
    fn for_test_inner(
        opts: Options,
        audio: Option<FragmentUrl>,
        live: bool,
        on_refresh: Option<RefreshHook>,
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
        let session = Self {
            opts: Arc::new(opts),
            http,
            cancel: CancellationToken::new(),
            extractor: None,
            page_url: String::new(),
            video_itag: sel.video_itag,
            live: AtomicBool::new(live),
            unavailable: AtomicBool::new(false),
            target_duration: AtomicU32::new(1),
            urls: PerType::default(),
            known: PerType::default(),
            known_count: PerType::default(),
            finished: PerType::default(),
            last_url_refresh: Mutex::new(clock_now()),
            on_refresh,
        };
        session.apply_selection(&sel);
        Arc::new(session)
    }
}
