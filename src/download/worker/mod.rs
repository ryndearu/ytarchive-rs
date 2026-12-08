//! A fragment download worker: takes sequence numbers from the dispatcher
//! and sends the results to the stream's writer.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::mem;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::error::SendError;
use tokio::sync::{Notify, mpsc};

use super::fragment::{FragOutcome, download_fragment};
use super::sink::remove_frag_file;
use crate::error::Error;
use crate::log_debug;
use crate::session::Session;
use crate::types::{DataType, FragThreadState, Fragment, StreamProgress};
use crate::util::lock;

const NO_SEQ: u64 = u64::MAX;

pub(super) fn new_max_seq_atomic(initial: Option<u64>) -> Arc<AtomicU64> {
    Arc::new(AtomicU64::new(initial.unwrap_or(NO_SEQ)))
}

pub(super) fn load_max_seq(atomic: &AtomicU64) -> Option<u64> {
    let value = atomic.load(Ordering::Relaxed);
    (value != NO_SEQ).then_some(value)
}

/// Hands out sequence numbers to workers, never running more than one
/// fragment past the newest known one.
#[derive(Debug)]
pub(super) struct Dispatch {
    pub next: u64,
    pub max_seq: Option<u64>,
    /// Lock-free mirror of `max_seq` (`NO_SEQ` = `None`).
    pub max_seq_atomic: Arc<AtomicU64>,
    pub end_seq: Option<u64>,
    /// Sequence at or after which an ended stream stopped having fragments.
    pub stop_from: Option<u64>,
    pub in_flight: usize,
    /// Fragments downloaded so far; shows a worker stuck on one fragment
    /// that the others are still getting through.
    pub downloaded: u64,
    /// Already stored (SQLite resume).
    pub skip: HashSet<u64>,
    /// Bytes of downloaded fragments the writer holds in memory behind a
    /// missing one, and how many are allowed before no more are started.
    pub waiting_bytes: u64,
    pub memory_limit: u64,
    /// Given up on at an end-of-stream stop; reported missing only once the
    /// stop holds, and handed out again if a newer head lifts it.
    pub ended: Vec<u64>,
    pub retry: Vec<u64>,
    /// Wakes waiting workers when something `take` checks changes.
    pub wake: Arc<Notify>,
}

enum Take {
    Seq(u64, Option<u64>),
    Wait,
    Done,
}

impl Dispatch {
    fn skip_stored(&mut self) {
        while self.skip.remove(&self.next) {
            self.next += 1;
        }
    }

    fn take(&mut self, live: bool) -> Take {
        if let Some(seq) = self.retry.pop() {
            self.in_flight += 1;
            return Take::Seq(seq, self.max_seq);
        }
        self.skip_stored();
        // A fragment still in flight can bring a newer head that lifts the
        // stop or raises `max_seq`, so the other workers wait for it.
        let ended = |dispatch: &Self| if dispatch.in_flight > 0 { Take::Wait } else { Take::Done };
        if self.end_seq.is_some_and(|end| self.next >= end) {
            let take = ended(self);
            // Idle workers ask again each time another one finishes.
            if matches!(take, Take::Done) {
                log_debug!("Reached the maximum duration specified by --capture-duration.");
            }
            return take;
        }
        if self.stop_from.is_some_and(|stop| self.next >= stop) {
            return ended(self);
        }
        if let Some(max) = self.max_seq {
            if !live && self.next >= max {
                return ended(self);
            }
            if self.next > max + 1 && self.in_flight > 0 {
                return Take::Wait;
            }
        }
        // The missing fragment was handed out before these, so it is in
        // flight or already on its way to the writer; waiting can't deadlock.
        if self.held() && self.in_flight > 0 {
            return Take::Wait;
        }
        let seq = self.next;
        self.next += 1;
        // Stored fragments after this one count as done now, or a capture
        // whose last missing fragment is stuck never looks finished while
        // its only worker retries it.
        self.skip_stored();
        self.in_flight += 1;
        Take::Seq(seq, self.max_seq)
    }

    fn held(&self) -> bool {
        self.waiting_bytes >= self.memory_limit
    }

    /// Updates `waiting_bytes`; returns `true` if waiting workers should be woken
    /// (call `wake.notify_waiters()` after dropping the lock).
    pub fn set_waiting_bytes(&mut self, bytes: u64) -> bool {
        let was_held = self.held();
        self.waiting_bytes = bytes;
        was_held && !self.held()
    }

    fn progress(&self) -> StreamProgress {
        // With --capture-duration the other workers stop at the last
        // fragment, so nothing else downloads to show that the ones still
        // being tried are stuck.
        let none_left = self.end_seq.is_some_and(|end| self.next >= end);
        StreamProgress {
            downloaded: self.downloaded,
            held: self.held() || none_left,
            capture_done: none_left,
            max_seq: self.max_seq,
        }
    }

    /// A head reported since `seq` was handed out may already show that
    /// fragments after it exist.
    fn stop_from(&mut self, seq: u64) {
        if self.max_seq.is_some_and(|max| seq.saturating_add(2) < max) {
            self.retry.push(seq);
            return;
        }
        self.stop_from = Some(self.stop_from.map_or(seq, |prev| prev.min(seq)));
        self.ended.push(seq);
    }

    fn complete(&mut self, downloaded: bool, head: Option<u64>) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.downloaded += u64::from(downloaded);
        let _ = self.see_head(head);
    }

    /// Records a head from any response; returns `true` if `max_seq` advanced.
    fn see_head(&mut self, head: Option<u64>) -> bool {
        let Some(head_seq) = head else { return false };
        if self.max_seq.is_some_and(|max| max >= head_seq) {
            return false;
        }
        self.max_seq = Some(head_seq);
        self.max_seq_atomic.store(head_seq, Ordering::Relaxed);
        // The stop was judged near an older head; this one shows that
        // fragments after it exist.
        if self.stop_from.is_some_and(|stop| stop.saturating_add(2) < head_seq) {
            self.stop_from = None;
            self.retry.append(&mut self.ended);
        }
        true
    }
}

pub(super) enum Msg {
    Done(Fragment),
    /// Given up on; the sink skips it instead of stalling forever.
    Missing(u64),
    /// Writing a temp fragment file failed (e.g. disk full).
    StorageError(u64, Error),
}

pub(super) async fn worker(
    session: Arc<Session>,
    data_type: DataType,
    name: String,
    dispatch: Arc<Mutex<Dispatch>>,
    sender: mpsc::Sender<Msg>,
    frag_prefix: Option<PathBuf>,
    retry_sleep: Duration,
) {
    let mut state = FragThreadState::new(name.clone(), data_type, retry_sleep);
    // Built from the OS string, as `display()` would mangle a non-UTF-8 path.
    let frag_prefix = frag_prefix.map(|path| {
        let mut prefix = path.into_os_string();
        prefix.push(".frag");
        prefix
    });
    let mut frag_suffix = String::with_capacity(24);
    let (wake, max_seq_atomic) = {
        let guard = lock(&dispatch);
        (guard.wake.clone(), guard.max_seq_atomic.clone())
    };
    loop {
        if session.is_stopping() || session.is_finished(data_type) {
            break;
        }
        let woken = wake.notified();
        tokio::pin!(woken);
        let (take, downloaded) = {
            let mut dispatch = lock(&dispatch);
            let take = dispatch.take(session.is_live());
            if matches!(take, Take::Wait) {
                // Registered under the lock, so a notify right after still wakes us.
                woken.as_mut().enable();
            }
            (take, dispatch.downloaded)
        };
        let (seq, max) = match take {
            // Only this worker stops. Go marked the whole stream finished here,
            // which made other workers abandon fragments they were retrying.
            Take::Done => {
                log_debug!("{name}: Stream is finished and highest sequence reached");
                let ended = mem::take(&mut lock(&dispatch).ended);
                for seq in ended {
                    if sender.send(Msg::Missing(seq)).await.is_err() {
                        break;
                    }
                }
                break;
            }
            Take::Wait => {
                tokio::select! {
                    biased;
                    _ = session.cancel.cancelled() => break,
                    () = woken => continue,
                }
            }
            Take::Seq(seq, max) => (seq, max),
        };
        state.reset_for(seq, max, downloaded);
        let frag_file = frag_prefix.as_ref().map(|prefix| {
            frag_suffix.clear();
            let Ok(()) = write!(&mut frag_suffix, "{seq}.ts") else {
                return PathBuf::from(prefix);
            };
            let mut full = OsString::with_capacity(prefix.len() + frag_suffix.len());
            full.push(prefix);
            full.push(&frag_suffix);
            PathBuf::from(full)
        });
        let outcome = download_fragment(
            &session,
            &mut state,
            frag_file,
            &max_seq_atomic,
            &|head| {
                let advanced = lock(&dispatch).see_head(Some(head));
                if advanced {
                    wake.notify_waiters();
                }
            },
            &|| lock(&dispatch).progress(),
        )
        .await;
        let (downloaded, head, end_at) = match &outcome {
            FragOutcome::Downloaded(fragment) => (true, fragment.x_head_seqnum, None),
            FragOutcome::EndOfStream => (false, None, Some(seq)),
            FragOutcome::Missing | FragOutcome::Stopped | FragOutcome::StorageError(..) => (false, None, None),
        };
        {
            let mut dispatch = lock(&dispatch);
            if let Some(stop) = end_at {
                dispatch.stop_from(stop);
            }
            dispatch.complete(downloaded, head);
        }
        wake.notify_waiters();
        let is_storage_error = matches!(outcome, FragOutcome::StorageError(..));
        let msg = match outcome {
            FragOutcome::Downloaded(fragment) => Msg::Done(fragment),
            FragOutcome::EndOfStream => continue,
            FragOutcome::Missing => Msg::Missing(seq),
            FragOutcome::Stopped => break,
            FragOutcome::StorageError(error) => Msg::StorageError(seq, error),
        };
        match sender.send(msg).await {
            Ok(()) if !is_storage_error => {}
            Ok(()) => break,
            // The writer stopped (storage error), so nothing else deletes
            // this fragment's temp file.
            Err(SendError(unsent)) => {
                if let Msg::Done(fragment) = unsent {
                    remove_frag_file(&fragment.data).await;
                }
                break;
            }
        }
    }
    log_debug!("{name}: exiting");
}

#[cfg(test)]
mod tests;
