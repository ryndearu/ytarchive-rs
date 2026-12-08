//! `--recover-private`: recovering fragments after a stream goes private or
//! unavailable mid-download (idea from livestream_dl). Download URLs that were already handed out keep
//! working for a while (until their `expire` time, usually about 6 hours
//! after they were issued), even when the watch page no longer gives out new
//! ones. So instead of giving up, every missing fragment is retried in rounds
//! with every URL the session has used, until all are stored, the URLs expire,
//! or rounds stop making progress. Needs SQLite storage, since recovered
//! fragments arrive out of order.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::mpsc;

use super::db_sink::DbSink;
use super::fragment::{X_HEAD_SEQNUM, content_type, fragment_request, header_u64, unix_now};
use super::sink::Event;
use crate::error::Result;
use crate::http::{drain, read_body, without_query};
use crate::session::Session;
use crate::stream_meta::local_unix_timestamp;
use crate::types::{DataType, FragData, Fragment, FragmentUrl};
use crate::util::sleep_wall_clock;
use crate::{log_debug, log_info, log_warn};

/// Time between rounds. livestream_dl waits a few minutes too: right after
/// a stream goes private, requests tend to fail and later ones succeed.
#[cfg(not(test))]
const ROUND_INTERVAL: Duration = Duration::from_secs(5 * 60);
#[cfg(test)]
const ROUND_INTERVAL: Duration = Duration::from_millis(20);
/// Rounds in a row without recovering anything before giving up (an hour).
const MAX_IDLE_ROUNDS: u32 = 12;

/// Fragments `start..` up to the head (and before `end`, from
/// `--capture-duration`) that the download should have.
#[derive(Debug, Clone, Copy)]
pub struct Span {
    pub start: u64,
    /// Newest known fragment.
    pub head: u64,
    pub end: Option<u64>,
}

impl Span {
    fn limit(&self) -> u64 {
        self.end.map_or(self.head, |end| end.min(self.head))
    }

    /// Returns `(unstored, missing_count)` in a single pass over `start..limit()`.
    /// The last two before `head` of an ended stream are tried (`unstored`)
    /// without counting toward `missing_count`.
    fn targets_and_missing(&self, stored: &HashSet<u64>) -> (Vec<u64>, usize) {
        let mut unstored = Vec::new();
        let mut missing_count = 0usize;
        for sequence in self.start..self.limit() {
            if !stored.contains(&sequence) {
                unstored.push(sequence);
                if sequence + 2 < self.head {
                    missing_count += 1;
                }
            }
        }
        (unstored, missing_count)
    }

    /// Not stored and really missing: the last two before the head of an
    /// ended stream were often never created (see `continue_fragment_download`),
    /// so they're tried but not required. While the stream is `live`, every
    /// one before the head exists.
    pub fn missing(&self, stored: &HashSet<u64>, live: bool) -> Vec<u64> {
        (self.start..self.limit())
            .filter(|sequence| !stored.contains(sequence) && (live || sequence + 2 < self.head))
            .collect()
    }
}

/// The URLs that haven't expired.
fn usable(urls: Vec<FragmentUrl>) -> Vec<FragmentUrl> {
    let now = unix_now();
    urls.into_iter().filter(|url| !url.is_expired(now)).collect()
}

/// Until when (Unix seconds) at least one of `urls` works; `u64::MAX` for
/// URLs without an `expire` parameter, `None` if all have expired.
fn usable_until(urls: &[FragmentUrl]) -> Option<u64> {
    let now = unix_now();
    urls.iter().filter(|url| !url.is_expired(now)).map(|url| url.expires_at().unwrap_or(u64::MAX)).max()
}

/// Local time for Unix seconds, for messages.
pub fn local_time(unix: u64) -> String {
    local_unix_timestamp(i64::try_from(unix).unwrap_or(i64::MAX))
}

/// For a stopped `--sqlite` download, finds fragments after `span_start` that
/// were still in flight behind newer stored fragments and appends them to `skipped`.
pub(super) async fn append_stopped_holes(database: &DbSink, span_start: u64, skipped: &mut Vec<u64>, name: &str) {
    match database.stored_async().await {
        Ok(stored) => {
            let newest = stored.iter().copied().max().unwrap_or(span_start);
            let given_up: HashSet<u64> = skipped.iter().copied().collect();
            let holes: Vec<u64> = (span_start..newest)
                .filter(|sequence| !stored.contains(sequence) && !given_up.contains(sequence))
                .collect();
            if !holes.is_empty() {
                log_warn!("{name}: {} fragment(s) were still downloading when stopped", holes.len());
            }
            skipped.extend(holes);
        }
        Err(error) => log_warn!("{name}: Error reading stored fragments: {error}"),
    }
}

/// Tries `seq` once with each non-expired URL, starting at `preferred`: the one
/// that last worked, so dead URLs aren't tried first for every fragment.
async fn fetch(session: &Session, urls: &[FragmentUrl], seq: u64, preferred: &AtomicUsize) -> Option<Fragment> {
    let start = preferred.load(Ordering::Relaxed) % urls.len().max(1);
    let now = unix_now();
    for (index, url) in urls.iter().enumerate().cycle().skip(start).take(urls.len()) {
        if session.is_stopping() {
            break;
        }
        if url.is_expired(now) {
            continue;
        }
        let response = tokio::select! {
            biased;
            _ = session.cancel.cancelled() => break,
            result = fragment_request(session, url, seq).send() => result,
        };
        let resp = match response {
            Ok(response) if response.status().is_success() => response,
            Ok(response) => {
                log_debug!("Recovery of fragment {seq}: HTTP {}", response.status());
                drain(&session.cancel, response).await;
                continue;
            }
            Err(error) => {
                log_debug!("Recovery of fragment {seq}: {}", without_query(error));
                continue;
            }
        };
        let head = header_u64(resp.headers(), &X_HEAD_SEQNUM);
        let mime_type = content_type(resp.headers());
        let body = tokio::select! {
            biased;
            _ = session.cancel.cancelled() => break,
            result = read_body(resp) => match result {
                Ok(body) => body,
                Err(error) => {
                    log_debug!("Recovery of fragment {seq}: {}", without_query(error));
                    continue;
                }
            },
        };
        if !body.is_empty() {
            preferred.store(index, Ordering::Relaxed);
            let data = FragData::Memory(body);
            return Some(Fragment { seq, x_head_seqnum: head, data, mime_type });
        }
    }
    None
}

/// Runs recovery rounds for `span`, storing fragments in `database` and
/// updating `stored` in place. `on_stored` gets `(bytes, head)` for each
/// fragment stored. Returns the span with the newest known head.
pub async fn recover(
    session: &Arc<Session>,
    data_type: DataType,
    database: &mut DbSink,
    mut span: Span,
    stored: &mut HashSet<u64>,
    mut on_stored: impl FnMut(u64, u64),
) -> Result<Span> {
    let name = format!("{}-recovery", data_type.as_str());
    let threads = session.opts.threads.max(1);
    let (mut round, mut idle) = (0usize, 0u32);
    loop {
        let (targets, missing_count) = span.targets_and_missing(stored);
        if missing_count == 0 {
            if round > 0 {
                log_info!("{name}: All missing fragments were recovered");
            }
            break;
        }
        if round > 0 {
            if idle >= MAX_IDLE_ROUNDS {
                log_warn!("{name}: Nothing was recovered in {idle} rounds; giving up on {missing_count} fragment(s)");
                break;
            }
            if session.usable_until(data_type, unix_now()).is_some()
                && !sleep_wall_clock(&session.cancel, ROUND_INTERVAL).await
            {
                break;
            }
        }
        let urls = usable(session.known_urls(data_type));
        if urls.is_empty() {
            log_warn!("{name}: The download URLs have expired; {missing_count} fragment(s) can't be recovered");
            break;
        }
        if round == 0 {
            let until = usable_until(&urls).filter(|&time| time != u64::MAX);
            let until = until.map_or(String::new(), |time| format!(" (they work until about {})", local_time(time)));
            log_warn!(
                "{name}: The stream is no longer available. Trying to recover {missing_count} missing fragment(s) with the download URLs already in use{until}"
            );
        }
        round += 1;

        log_debug!("{name}: Round {round}: {} fragment(s), {} URL(s)", targets.len(), urls.len());
        let urls = Arc::new(urls);
        let targets = Arc::new(targets);
        let cursor = Arc::new(AtomicUsize::new(0));
        // Starts at a different URL each round.
        let preferred = Arc::new(AtomicUsize::new(round - 1));
        let worker_count = threads.min(targets.len());
        let (sender, mut receiver) = mpsc::channel::<Fragment>(worker_count * 2);
        let mut workers = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            workers.push(tokio::spawn({
                let session = session.clone();
                let urls = urls.clone();
                let targets = targets.clone();
                let cursor = cursor.clone();
                let preferred = preferred.clone();
                let sender = sender.clone();
                async move {
                    while !session.is_stopping() {
                        let index = cursor.fetch_add(1, Ordering::Relaxed);
                        let Some(&seq) = targets.get(index) else { break };
                        if let Some(frag) = fetch(&session, &urls, seq, &preferred).await
                            && sender.send(frag).await.is_err()
                        {
                            break;
                        }
                    }
                }
            }));
        }
        drop(sender);

        let mut recovered = 0u64;
        let mut store_err = None;
        while let Some(frag) = receiver.recv().await {
            let seq = frag.seq;
            if let Some(head_seq) = frag.x_head_seqnum {
                span.head = span.head.max(head_seq);
            }
            match database.push(seq, Some(frag)).await {
                Ok(events) => {
                    for event in events {
                        if let Event::Wrote(bytes) = event {
                            stored.insert(seq);
                            recovered += 1;
                            on_stored(bytes, span.head);
                        }
                    }
                }
                Err(error) => {
                    store_err = Some(error);
                    break;
                }
            }
        }
        drop(receiver);
        for worker in workers {
            if let Err(error) = worker.await {
                log_warn!("{name}: A recovery task stopped unexpectedly: {error}");
            }
        }
        if let Some(error) = store_err {
            return Err(error);
        }
        if session.is_stopping() {
            break;
        }
        if recovered > 0 {
            idle = 0;
            log_info!("{name}: Recovered {recovered} fragment(s) in round {round}");
        } else {
            idle += 1;
        }
    }
    Ok(span)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_targets() {
        let span = Span { start: 2, head: 10, end: None };
        let stored = HashSet::from([2, 3, 5]);
        let (unstored, missing_count) = span.targets_and_missing(&stored);
        assert_eq!(unstored, [4, 6, 7, 8, 9]);
        assert_eq!(missing_count, 3);
        // 8 and 9 are within two of the head: tried, not required.
        assert_eq!(span.missing(&stored, false), [4, 6, 7]);
        assert_eq!(span.missing(&stored, true), [4, 6, 7, 8, 9], "still live");
        let capped = Span { end: Some(6), ..span };
        assert_eq!(capped.targets_and_missing(&stored), (vec![4], 1));
    }
}
