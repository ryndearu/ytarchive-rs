use std::collections::{HashMap, HashSet};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::task::{Id, JoinError, JoinSet, LocalSet};
use tokio_util::sync::CancellationToken;

use super::download::download;
use crate::http::Http;
use crate::input_url::InputUrl;
use crate::interrupt::Interrupt;
use crate::log::for_stream;
use crate::prepare::{PrepareOutcome, Prepared, prepare};
use crate::types::{DEFAULT_MONITOR_SECS, Options};
use crate::util::clock_now;
use crate::{log_debug, log_error, log_general, log_info, log_warn};

const MAX_FAILURES: u32 = 2;

/// What a look at the channel found.
enum Found<Stream> {
    Stream(String, Stream),
    /// A stream that can't be downloaded.
    Unusable(String),
    Nothing,
}

struct Recorded {
    code: i32,
    /// The data reached the final folder (see `Finish::saved`), even if
    /// muxing failed.
    saved: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Finished,
    Retry,
    GaveUp,
}

struct Monitor<'a> {
    interrupt: &'a Interrupt,
    /// Most streams to record at once; it looks for more only below that.
    limit: usize,
    /// Recorded, or given up on. Go re-ran /live right after a stream ended
    /// and could download the same stream again.
    done: HashSet<String>,
    failures: HashMap<String, u32>,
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
        let failures = self.failures.entry(id.clone()).or_insert(0);
        *failures += 1;
        if *failures < MAX_FAILURES {
            log_warn!("Download of {id} exited with code {code}; continuing to monitor the channel.");
            return Outcome::Retry;
        }
        log_warn!("Giving up on {id} after {failures} failed attempts; continuing to monitor the channel.");
        self.failures.remove(&id);
        self.done.insert(id);
        Outcome::GaveUp
    }

    /// Looks for streams with `search` and records each with `record` until
    /// interrupted. While `limit` streams record, one that starts and ends
    /// is missed. Returns the exit code. Needs a `LocalSet`.
    async fn watch<Stream, Searching, Recording>(
        mut self,
        interval: Duration,
        search: impl Fn(HashSet<String>, CancellationToken) -> Searching,
        record: impl Fn(Stream, CancellationToken) -> Recording,
    ) -> i32
    where
        Searching: Future<Output = Found<Stream>>,
        Recording: Future<Output = Recorded> + 'static,
    {
        let interrupt = self.interrupt;
        let mut downloads = JoinSet::new();
        while !interrupt.is_set() {
            let (started_wall, started_mono) = clock_now();
            let cancel = interrupt.child_token();
            let skip_ids: HashSet<String> = self.done.iter().chain(self.recording.values()).cloned().collect();
            let mut searching = pin!(search(skip_ids.clone(), cancel.clone()));
            let found = loop {
                tokio::select! {
                    biased;
                    Some(ended) = downloads.join_next_with_id() => {
                        // This search still skips it, so start another one.
                        if self.ended(ended) == Some(Outcome::Retry) {
                            cancel.cancel();
                        }
                    }
                    found = &mut searching => break found,
                }
            };
            if interrupt.is_set() {
                break;
            }
            match found {
                _ if cancel.is_cancelled() => {}
                Found::Stream(id, _) if skip_ids.contains(&id) => {
                    log_info!("{id} was already downloaded; not downloading it again");
                }
                Found::Stream(id, stream) => {
                    let task = downloads.spawn_local(for_stream(&id, record(stream, cancel)));
                    self.recording.insert(task.id(), id);
                }
                Found::Unusable(id) => {
                    self.report(id, Recorded { code: 1, saved: false });
                }
                Found::Nothing => {}
            }
            if self.limit > 1 && self.recording.len() >= self.limit {
                log_general!(
                    "Recording {} streams, the most allowed (--simultaneous-streams N raises it); looking for more once one ends.",
                    self.limit
                );
            }
            while self.recording.len() >= self.limit
                && let Some(ended) = downloads.join_next_with_id().await
            {
                self.ended(ended);
            }

            let elapsed = started_wall.elapsed().unwrap_or(Duration::ZERO).max(started_mono.elapsed());
            let rest = interval.saturating_sub(elapsed);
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
        PrepareOutcome::Failed { id, .. } => id.map_or(Found::Nothing, Found::Unusable),
    };
    let record = |prepared: Box<Prepared>, cancel: CancellationToken| {
        let (opts, http, interrupt) = (opts.clone(), http.clone(), interrupt.clone());
        async move {
            let mut saved = false;
            let code = download(opts, http, cancel, *prepared, interrupt, &mut saved).await;
            Recorded { code, saved }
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
        for limit in [1, 2, 3] {
            let interrupt = Interrupt::for_test(0);
            let (started, running, most) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
            let search = async |_, _| Found::Stream(format!("stream{}", started.get()), ());
            let record = |(), _| {
                started.set(started.get() + 1);
                running.set(running.get() + 1);
                most.set(most.get().max(running.get()));
                let running = running.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    running.set(running.get() - 1);
                    Recorded { code: 0, saved: true }
                }
            };
            let watching = Monitor::new(&interrupt, limit).watch(Duration::from_millis(1), search, record);
            let stopped = tokio::time::timeout(Duration::from_millis(300), LocalSet::new().run_until(watching)).await;
            assert!(stopped.is_err(), "limit {limit}: monitoring goes on");
            assert_eq!(most.get(), limit, "limit {limit}");
            assert!(started.get() > limit, "limit {limit}: another one starts once one ends");
        }
    }
}
