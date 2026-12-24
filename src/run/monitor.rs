use std::collections::{HashMap, HashSet};
use std::future;
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{Id, JoinError, JoinSet, LocalSet};
use tokio_util::sync::CancellationToken;

use super::download::{Report, download};
use crate::http::Http;
use crate::input_url::InputUrl;
use crate::interrupt::Interrupt;
use crate::log::for_stream;
use crate::prepare::{PrepareOutcome, Prepared, prepare};
use crate::types::{DEFAULT_MONITOR_SECS, Options};
use crate::util::{Backoff, clock_now, sleep_wall_clock};
use crate::{log_debug, log_error, log_general, log_info, log_warn};

/// Failures in a row before a stream has to wait for its next try.
const MAX_FAILURES: u32 = 2;
/// What stopped it, like a full disk, may be fixed by then.
const FAILED_PAUSE: Duration = Duration::from_secs(30 * 60);

/// What a look at the channel found.
enum Found<Stream> {
    Stream(String, Stream),
    /// A stream that can't be downloaded.
    Unusable(String),
    Nothing,
    /// The channel doesn't exist.
    NoChannel,
    /// The channel, or the stream live on it, couldn't be looked up.
    Failed,
}

struct Recorded {
    code: i32,
    saved: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Finished,
    Retry,
    Paused,
}

#[derive(Default)]
struct Failures {
    count: u32,
    /// Skipped until then.
    paused_until: Option<SystemTime>,
}

struct Monitor<'a> {
    interrupt: &'a Interrupt,
    /// Most streams to record at once; it looks for more only below that.
    limit: usize,
    /// Recorded. Go re-ran /live right after a stream ended and could
    /// download the same stream again.
    done: HashSet<String>,
    failures: HashMap<String, Failures>,
    recording: HashMap<Id, String>,
    /// Highest exit code of the downloads that an interrupt stopped.
    stopped_code: Option<i32>,
}

impl<'a> Monitor<'a> {
    fn new(interrupt: &'a Interrupt, limit: usize) -> Self {
        Self {
            interrupt,
            limit,
            done: HashSet::new(),
            failures: HashMap::new(),
            recording: HashMap::new(),
            stopped_code: None,
        }
    }

    fn ended(&mut self, ended: Result<(Id, Recorded), JoinError>) -> Option<Outcome> {
        let (task, recorded) = ended.unwrap_or_else(|error| {
            log_error!("A download stopped unexpectedly: {error}");
            (error.id(), Recorded { code: 1, saved: false })
        });
        let id = self.recording.remove(&task)?;
        if self.interrupt.is_set() {
            self.stopped_code = self.stopped_code.max(Some(recorded.code));
            return None;
        }
        Some(self.report(id, recorded))
    }

    fn report(&mut self, id: String, recorded: Recorded) -> Outcome {
        let code = recorded.code;
        // A failed mux keeps the .ts files; downloading again would start
        // over and only fail the same way.
        if code == 0 || recorded.saved {
            if code == 0 {
                log_general!("Finished with {id}; continuing to monitor the channel.");
            } else {
                log_warn!(
                    "{id} was downloaded but not muxed completely (exit code {code}); its .ts files were kept. Continuing to monitor the channel."
                );
            }
            self.failures.remove(&id);
            self.done.insert(id);
            return Outcome::Finished;
        }
        let failures = self.failures.entry(id.clone()).or_default();
        failures.count += 1;
        if failures.count < MAX_FAILURES {
            log_warn!("{id} could not be recorded; continuing to monitor the channel.");
            return Outcome::Retry;
        }
        log_warn!(
            "{id} could not be recorded {} times; not trying it again for {} minutes. Continuing to monitor the channel.",
            failures.count,
            FAILED_PAUSE.as_secs() / 60
        );
        failures.paused_until = SystemTime::now().checked_add(FAILED_PAUSE);
        Outcome::Paused
    }

    /// Streams a search at `now` passes over, and when the first of them may
    /// be tried again.
    fn skips(&self, now: SystemTime) -> (HashSet<String>, Option<Duration>) {
        let mut ids: HashSet<String> = self.done.iter().chain(self.recording.values()).cloned().collect();
        let mut next_try: Option<Duration> = None;
        for (id, failures) in &self.failures {
            let left = failures.paused_until.and_then(|until| until.duration_since(now).ok());
            if let Some(left) = left.filter(|left| !left.is_zero()) {
                ids.insert(id.clone());
                next_try = Some(next_try.map_or(left, |next| next.min(left)));
            }
        }
        (ids, next_try)
    }

    /// Looks for streams with `search` and records each with `record` until
    /// interrupted; `record` also gets a permit to drop once it only muxes.
    /// While `limit` streams record, one that starts and ends is missed.
    /// Returns the exit code. Needs a `LocalSet`.
    async fn watch<Stream, Searching, Recording>(
        mut self,
        interval: Duration,
        search: impl Fn(HashSet<String>, CancellationToken) -> Searching,
        record: impl Fn(Stream, CancellationToken, Option<OwnedSemaphorePermit>) -> Recording,
    ) -> i32
    where
        Searching: Future<Output = Found<Stream>>,
        Recording: Future<Output = Recorded> + 'static,
    {
        let interrupt = self.interrupt;
        let mut downloads = JoinSet::new();
        let slots = Arc::new(Semaphore::new(self.limit));
        let mut backoff = Backoff::default();
        let mut channel_found = false;
        while !interrupt.is_set() {
            let (started_wall, started_mono) = clock_now();
            let cancel = interrupt.child_token();
            let (skip_ids, next_try) = self.skips(started_wall);
            let mut searching = pin!(search(skip_ids.clone(), cancel.clone()));
            // A search can wait on the channel for days, and it skips the
            // same streams all along.
            let searched = cancel.clone();
            let mut pause_over = pin!(async move {
                match next_try {
                    Some(left) => sleep_wall_clock(&searched, left).await,
                    None => future::pending().await,
                }
            });
            let found = loop {
                tokio::select! {
                    biased;
                    Some(ended) = downloads.join_next_with_id() => {
                        if matches!(self.ended(ended), Some(Outcome::Retry | Outcome::Paused)) {
                            cancel.cancel();
                        }
                    }
                    found = &mut searching => break found,
                    _ = &mut pause_over, if !cancel.is_cancelled() => cancel.cancel(),
                }
            };
            if interrupt.is_set() {
                break;
            }
            if !cancel.is_cancelled() && !matches!(found, Found::Failed | Found::NoChannel) {
                backoff.reset();
                channel_found = true;
            }
            match found {
                _ if cancel.is_cancelled() => {}
                Found::Stream(id, _) if skip_ids.contains(&id) => {
                    log_info!("{id} was already downloaded or failed before; not downloading it now");
                }
                Found::Stream(id, stream) => {
                    // Only this loop takes slots, and it searches only with
                    // one free.
                    let slot = slots.clone().try_acquire_owned().ok();
                    let task = downloads.spawn_local(for_stream(&id, record(stream, cancel, slot)));
                    self.recording.insert(task.id(), id);
                }
                Found::Unusable(id) => {
                    self.report(id, Recorded { code: 1, saved: false });
                }
                Found::Nothing => {}
                // Mistyped, so waiting won't help.
                Found::NoChannel if !channel_found => return 1,
                Found::Failed | Found::NoChannel => backoff.failed(None),
            }
            if self.limit > 1 && slots.available_permits() == 0 {
                log_general!(
                    "Recording {} streams, the most allowed (--simultaneous-streams N raises it); looking for more once one ends.",
                    self.limit
                );
            }
            loop {
                tokio::select! {
                    biased;
                    Some(ended) = downloads.join_next_with_id() => {
                        self.ended(ended);
                    }
                    _ = slots.acquire() => break,
                }
            }

            let elapsed = started_wall.elapsed().unwrap_or(Duration::ZERO).max(started_mono.elapsed());
            let rest = backoff.wait(interval).saturating_sub(elapsed);
            if rest.is_zero() {
                continue;
            }
            log_debug!("Waiting {} seconds before checking the channel again", rest.as_secs());
            let mut waiting = pin!(interrupt.sleep(rest));
            loop {
                tokio::select! {
                    biased;
                    Some(ended) = downloads.join_next_with_id() => {
                        self.ended(ended);
                    }
                    _ = &mut waiting => break,
                }
            }
        }
        while let Some(ended) = downloads.join_next_with_id().await {
            self.ended(ended);
        }
        self.stopped_code.unwrap_or_else(|| interrupt.cancel_code())
    }
}

/// `--monitor-channel`: records the channel's streams until interrupted, one
/// at a time or with `--simultaneous-streams` together. Returns the exit code.
pub(super) async fn monitor(opts: Arc<Options>, http: Http, input: InputUrl, interrupt: Arc<Interrupt>) -> i32 {
    let interval = opts.retry_stream.unwrap_or(Duration::from_secs(DEFAULT_MONITOR_SECS));
    let search = async |skip_ids: HashSet<String>, cancel: CancellationToken| match prepare(
        &opts, &http, &cancel, &input, &skip_ids,
    )
    .await
    {
        PrepareOutcome::Ready(prepared) => Found::Stream(prepared.video_id.clone(), prepared),
        PrepareOutcome::Skipped => Found::Nothing,
        PrepareOutcome::NoChannel => Found::NoChannel,
        PrepareOutcome::Failed { id, .. } => id.map_or(Found::Failed, Found::Unusable),
    };
    let record = |prepared: Box<Prepared>, cancel: CancellationToken, slot| {
        let (opts, http, interrupt) = (opts.clone(), http.clone(), interrupt.clone());
        async move {
            let mut report = Report { slot, ..Default::default() };
            let code = download(opts, http, cancel, *prepared, interrupt, &mut report).await;
            Recorded { code, saved: report.saved }
        }
    };
    let monitor = Monitor::new(&interrupt, opts.simultaneous_streams.unwrap_or(1));
    LocalSet::new().run_until(monitor.watch(interval, search, record)).await
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;

    #[tokio::test]
    async fn records_no_more_streams_at_once_than_the_limit() {
        for (limit, muxing) in [(1, false), (2, false), (3, false), (1, true)] {
            let interrupt = Interrupt::for_test(0);
            let (started, running, most) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
            let search = async |_, _| Found::Stream(format!("stream{}", started.get()), ());
            let record = |(), _, slot| {
                started.set(started.get() + 1);
                running.set(running.get() + 1);
                most.set(most.get().max(running.get()));
                let running = running.clone();
                async move {
                    let slot: Option<OwnedSemaphorePermit> = slot;
                    // Dropped here when it only muxes.
                    let slot = slot.filter(|_| !muxing);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    drop(slot);
                    running.set(running.get() - 1);
                    Recorded { code: 0, saved: true }
                }
            };
            let watching = Monitor::new(&interrupt, limit).watch(Duration::from_millis(1), search, record);
            let stopped = tokio::time::timeout(Duration::from_millis(300), LocalSet::new().run_until(watching)).await;
            assert!(stopped.is_err(), "limit {limit}: monitoring goes on");
            if muxing {
                assert!(most.get() > limit, "one that only muxes doesn't count");
            } else {
                assert_eq!(most.get(), limit, "limit {limit}");
            }
            assert!(started.get() > limit, "limit {limit}: another one starts once one ends");
        }
    }
}
