//! Download URLs already handed out keep working until their `expire` time
//! (usually about 6 hours after issue), even when the watch page no longer
//! gives out new ones. Needs SQLite: recovered fragments arrive out of order.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use reqwest::StatusCode;
use tokio::task::JoinSet;

use super::db_sink::DbSink;
use super::fragment::{content_type, fragment_request, not_media, unix_now};
use super::sink::Event;
use crate::error::Result;
use crate::http::{drain, header_u64, read_body, without_query};
use crate::log::spawn_in_set;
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
/// Fragments refused with 403 in a row that end a round.
const REFUSED_LIMIT: u32 = 20;

/// Fragments `start..` up to the head (and before `end`, from
/// `--capture-duration`) that the download should have.
#[derive(Debug, Clone, Copy)]
pub struct Span {
    pub start: u64,
    pub head: u64,
    pub end: Option<u64>,
}

impl Span {
    /// Not stored yet, with the head itself: like the two before it, it's
    /// tried but not required.
    fn unstored(&self, stored: &HashSet<u64>) -> Vec<u64> {
        let after_head = self.head.saturating_add(1);
        let end = self.end.map_or(after_head, |end| end.min(after_head));
        (self.start..end).filter(|sequence| !stored.contains(sequence)).collect()
    }

    fn limit(&self) -> u64 {
        self.end.map_or(self.head, |end| end.min(self.head))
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

fn usable(urls: Vec<FragmentUrl>) -> Vec<FragmentUrl> {
    let now = unix_now();
    urls.into_iter().filter(|url| !url.is_expired(now)).collect()
}

/// Until when (Unix seconds) at least one of `urls` works; `u64::MAX` for
/// URLs without an `expire` parameter, `None` if all have expired.
pub fn usable_until(urls: &[FragmentUrl]) -> Option<u64> {
    usable(urls.to_vec()).iter().map(|url| url.expires_at().unwrap_or(u64::MAX)).max()
}

pub fn local_time(unix: u64) -> String {
    local_unix_timestamp(i64::try_from(unix).unwrap_or(i64::MAX))
}

enum Fetched {
    Fragment(Fragment),
    /// Every URL answered 403.
    Refused,
    Failed,
}

/// Tries `seq` once with each URL, starting at `preferred`: the one that
/// last worked, so dead URLs aren't tried first for every fragment.
async fn fetch(
    session: Arc<Session>,
    urls: Arc<Vec<FragmentUrl>>,
    seq: u64,
    preferred: Arc<AtomicUsize>,
) -> (u64, Fetched) {
    let mut refusals = 0;
    let start = preferred.load(Ordering::Relaxed) % urls.len().max(1);
    for (index, url) in urls.iter().enumerate().cycle().skip(start).take(urls.len()) {
        if session.is_stopping() {
            break;
        }
        let response = tokio::select! {
            biased;
            _ = session.cancel.cancelled() => break,
            result = fragment_request(&session, url, seq).send() => result,
        };
        let resp = match response {
            Ok(response) if response.status().is_success() => response,
            Ok(response) => {
                log_debug!("Recovery of fragment {seq}: HTTP {}", response.status());
                refusals += usize::from(response.status() == StatusCode::FORBIDDEN);
                drain(&session.cancel, response).await;
                continue;
            }
            Err(error) => {
                log_debug!("Recovery of fragment {seq}: {}", without_query(error));
                continue;
            }
        };
        let head = header_u64(resp.headers(), "x-head-seqnum");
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
        if body.is_empty() {
            continue;
        }
        if !mime_type.is_media(&body) {
            log_debug!("Recovery of fragment {seq}: {}", not_media(&mime_type, &body));
            continue;
        }
        preferred.store(index, Ordering::Relaxed);
        let data = FragData::Memory(body);
        return (seq, Fetched::Fragment(Fragment { seq, x_head_seqnum: head, data, mime_type }));
    }
    (seq, if refusals == urls.len() { Fetched::Refused } else { Fetched::Failed })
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
        let missing = span.missing(stored, false);
        if missing.is_empty() {
            if round > 0 {
                log_info!("{name}: All missing fragments were recovered");
            }
            break;
        }
        if round > 0 {
            if idle >= MAX_IDLE_ROUNDS {
                log_warn!("{name}: Nothing was recovered in {idle} rounds; giving up on {} fragment(s)", missing.len());
                break;
            }
            if !usable(session.known_urls(data_type)).is_empty()
                && !sleep_wall_clock(&session.cancel, ROUND_INTERVAL).await
            {
                break;
            }
        }
        let urls = usable(session.known_urls(data_type));
        if urls.is_empty() {
            log_warn!("{name}: The download URLs have expired; {} fragment(s) can't be recovered", missing.len());
            break;
        }
        if round == 0 {
            let until = usable_until(&urls).filter(|&time| time != u64::MAX);
            let until = until.map_or(String::new(), |time| format!(" (they work until about {})", local_time(time)));
            log_warn!(
                "{name}: The stream is no longer available. Trying to recover {} missing fragment(s) with the download URLs already in use{until}",
                missing.len()
            );
        }
        round += 1;

        let targets = span.unstored(stored);
        log_debug!("{name}: Round {round}: {} fragment(s), {} URL(s)", targets.len(), urls.len());
        let urls = Arc::new(urls);
        // Starts at a different URL each round.
        let preferred = Arc::new(AtomicUsize::new(round - 1));
        let mut queue = targets.into_iter();
        let mut tasks = JoinSet::new();
        let mut recovered = 0u64;
        let mut refill = |tasks: &mut JoinSet<_>| {
            while tasks.len() < threads
                && !session.is_stopping()
                && let Some(seq) = queue.next()
            {
                spawn_in_set(tasks, fetch(session.clone(), urls.clone(), seq, preferred.clone()));
            }
        };
        // Stops early while the URLs are refused: a long recording can miss
        // thousands of fragments.
        let mut refused_in_a_row = 0;
        refill(&mut tasks);
        while let Some(fetched) = tasks.join_next().await {
            refused_in_a_row = if matches!(fetched, Ok((_, Fetched::Refused))) { refused_in_a_row + 1 } else { 0 };
            if refused_in_a_row == REFUSED_LIMIT {
                log_debug!("{name}: {REFUSED_LIMIT} fragments in a row were refused (HTTP 403); not trying the rest");
            }
            // Before storing, so the next fetch runs during the write.
            if refused_in_a_row < REFUSED_LIMIT {
                refill(&mut tasks);
            }
            let (seq, frag) = match fetched {
                Ok((seq, Fetched::Fragment(frag))) => (seq, frag),
                Ok((_, Fetched::Refused | Fetched::Failed)) => continue,
                Err(error) => {
                    log_warn!("{name}: A recovery task stopped unexpectedly: {error}");
                    continue;
                }
            };
            if let Some(head_seq) = frag.x_head_seqnum {
                span.head = span.head.max(head_seq);
            }
            for event in database.push(seq, Some(frag)).await? {
                if let Event::Wrote(bytes) = event {
                    stored.insert(seq);
                    recovered += 1;
                    on_stored(bytes, span.head);
                }
            }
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
