use std::collections::{BTreeSet, HashSet};
use std::ffi::OsString;
use std::iter;
use std::mem;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use tokio::sync::mpsc::error::SendError;
use tokio::sync::{Notify, mpsc};

use super::CaptureUntil;
use super::fragment::{FragOutcome, download_fragment};
use super::sink::remove_frag_file;
use crate::error::Error;
use crate::log_debug;
use crate::session::Session;
use crate::types::{DataType, FragThreadState, Fragment, StreamProgress};
use crate::util::lock;

/// Hands out sequence numbers to workers, never running more than one
/// fragment past the newest known one.
#[derive(Debug)]
pub(super) struct Dispatch {
    pub next: u64,
    pub max_seq: Option<u64>,
    pub end_seq: Option<u64>,
    /// Sets `end_seq` once its time has come, unless `--capture-duration` ends
    /// earlier.
    pub capture_until: Option<Arc<CaptureUntil>>,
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
    /// Every fragment before this one went to the writer (stored or given
    /// up on); `delivered_ahead` holds the later ones that did.
    pub delivered: u64,
    pub delivered_ahead: BTreeSet<u64>,
    /// YouTube no longer serves the fragments before this one.
    pub gone_before: u64,
    /// Wakes waiting workers when something `take` checks changes.
    pub wake: Arc<Notify>,
}

enum Take {
    Seq(u64, Option<u64>),
    Wait,
    Done,
}

impl Dispatch {
    pub fn new(next: u64, max_seq: Option<u64>, memory_limit: u64) -> Self {
        Self {
            next,
            max_seq,
            end_seq: None,
            capture_until: None,
            stop_from: None,
            in_flight: 0,
            downloaded: 0,
            skip: HashSet::new(),
            waiting_bytes: 0,
            memory_limit,
            ended: Vec::new(),
            retry: Vec::new(),
            delivered: next,
            delivered_ahead: BTreeSet::new(),
            gone_before: 0,
            wake: Arc::default(),
        }
    }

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
                log_debug!("Reached the end set with --capture-duration or --capture-until.");
            }
            return take;
        }
        if self.stop_from.is_some_and(|stop| self.next >= stop) {
            return ended(self);
        }
        if let Some(max) = self.max_seq {
            // Go left out this last one, and the one before it when the
            // stream had ended before the download began.
            if !live && self.next > max {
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

    pub fn set_waiting_bytes(&mut self, bytes: u64) {
        let was_held = self.held();
        self.waiting_bytes = bytes;
        if was_held && !self.held() {
            self.wake.notify_waiters();
        }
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
            gone_before: self.gone_before,
            newer_served: false,
        }
    }

    /// Continues at `sequence`, before which YouTube serves nothing any
    /// more. Returns the fragments this leaves out.
    fn skip_gone(&mut self, sequence: u64) -> Vec<u64> {
        self.gone_before = self.gone_before.max(sequence);
        let until = sequence.min(self.end_seq.unwrap_or(u64::MAX));
        let lost = (self.next..until).filter(|gone| !self.skip.remove(gone)).collect();
        self.next = self.next.max(until);
        lost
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

    fn deliver(&mut self, seq: u64) {
        if seq != self.delivered {
            if seq > self.delivered {
                self.delivered_ahead.insert(seq);
            }
            return;
        }
        self.delivered += 1;
        while self.delivered_ahead.remove(&self.delivered) {
            self.delivered += 1;
        }
    }

    fn complete(&mut self, downloaded: bool, head: Option<u64>) {
        self.wake.notify_waiters();
        self.in_flight = self.in_flight.saturating_sub(1);
        self.downloaded += u64::from(downloaded);
        // Without a head in the answer, the newest one seen has to do, or
        // --capture-until would never end.
        self.see_head(head.or(self.max_seq.filter(|_| downloaded)));
    }

    /// Records a head from any response, waking waiting workers when it's new.
    fn see_head(&mut self, head: Option<u64>) {
        let Some(head_seq) = head else { return };
        if let Some(end) = self.capture_until.as_ref().and_then(|capture| capture.end(head_seq))
            && self.end_seq.is_none_or(|earlier| end < earlier)
        {
            self.end_seq = Some(end);
            self.wake.notify_waiters();
        }
        if self.max_seq.is_some_and(|max| max >= head_seq) {
            return;
        }
        self.max_seq = Some(head_seq);
        // The stop was judged near an older head; this one shows that
        // fragments after it exist.
        if self.stop_from.is_some_and(|stop| stop.saturating_add(2) < head_seq) {
            self.stop_from = None;
            self.retry.append(&mut self.ended);
        }
        self.wake.notify_waiters();
    }
}

pub(super) enum Msg {
    Done(Fragment),
    /// Given up on; the sink skips it instead of stalling forever.
    Missing(u64),
    /// These expired; each one's `Missing` follows.
    Gone(Vec<u64>),
    /// Writing a temp fragment file failed (e.g. disk full).
    StorageError(u64, Error),
}

/// Stops both downloads when a worker or a download task panics. A worker's
/// lost fragment counts as in flight forever, so the other workers would wait
/// for it without end.
pub(super) struct StopOnPanic(pub(super) Arc<Session>);

impl Drop for StopOnPanic {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.stop();
        }
    }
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
    let _stop_on_panic = StopOnPanic(session.clone());
    let mut state = FragThreadState::new(name.clone(), data_type, retry_sleep);
    // Built from the OS string, as `display()` would mangle a non-UTF-8 path.
    let frag_prefix = frag_prefix.map(|path| {
        let mut prefix = path.into_os_string();
        prefix.push(".frag");
        prefix
    });
    let wake = lock(&dispatch).wake.clone();
    loop {
        if session.is_stopping() || session.is_finished(data_type) {
            break;
        }
        let (take, downloaded, woken) = {
            let mut dispatch = lock(&dispatch);
            // Created under the lock, so a change made right after still
            // wakes this worker.
            let woken = wake.notified();
            (dispatch.take(session.is_live()), dispatch.downloaded, woken)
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
        // Asked once the body arrives. With every earlier fragment already
        // sent to the writer, this one can't wait behind a missing one, only
        // behind storage (bounded by the channel), so it stays in memory.
        let frag_file = || {
            let prefix = frag_prefix.as_ref()?;
            if lock(&dispatch).delivered == seq {
                return None;
            }
            let mut name = OsString::with_capacity(prefix.len() + 24);
            name.push(prefix);
            name.push(seq.to_string());
            name.push(".ts");
            Some(PathBuf::from(name))
        };
        let outcome = download_fragment(&session, &mut state, &frag_file, &|head| {
            let mut dispatch = lock(&dispatch);
            dispatch.see_head(head);
            dispatch.progress()
        })
        .await;
        let (downloaded, head, end_at) = match &outcome {
            FragOutcome::Downloaded(fragment) => (true, fragment.x_head_seqnum, None),
            FragOutcome::EndOfStream => (false, None, Some(seq)),
            FragOutcome::Missing | FragOutcome::Gone(_) | FragOutcome::Stopped | FragOutcome::StorageError(..) => {
                (false, None, None)
            }
        };
        let mut lost = Vec::new();
        {
            let mut dispatch = lock(&dispatch);
            if let FragOutcome::Gone(sequence) = outcome {
                lost.push(seq);
                lost.extend(dispatch.skip_gone(sequence));
                if frag_prefix.is_some() {
                    lost.iter().for_each(|gone| dispatch.deliver(*gone));
                }
            }
            if let Some(stop) = end_at {
                dispatch.stop_from(stop);
            }
            // Only temp files need it. A resumed database never delivers its
            // stored fragments, so `delivered_ahead` would grow until the end.
            if frag_prefix.is_some() && matches!(outcome, FragOutcome::Downloaded(_) | FragOutcome::Missing) {
                dispatch.deliver(seq);
            }
            dispatch.complete(downloaded, head);
        }
        let is_storage_error = matches!(outcome, FragOutcome::StorageError(..));
        let msg = match outcome {
            FragOutcome::Downloaded(fragment) => Msg::Done(fragment),
            FragOutcome::EndOfStream => continue,
            FragOutcome::Missing => Msg::Missing(seq),
            FragOutcome::Gone(_) => {
                let messages = iter::once(Msg::Gone(lost.clone())).chain(lost.into_iter().map(Msg::Missing));
                for message in messages {
                    if sender.send(message).await.is_err() {
                        break;
                    }
                }
                continue;
            }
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
mod tests {
    use super::*;

    fn dispatch(next: u64, max_seq: u64) -> Dispatch {
        Dispatch::new(next, Some(max_seq), u64::MAX)
    }

    /// A worker hit end-of-stream at 101 against a stale head (100), then a
    /// slower one reported head 105 (before or after it ended): 101 is tried
    /// again and the tail still downloads.
    #[test]
    fn newer_head_lifts_a_stale_stop() {
        let cases =
            [("far past", 105, false, None), ("head first", 105, true, None), ("still near", 103, false, Some(101))];
        for (name, head, head_first, want_stop) in cases {
            let mut dispatch = dispatch(102, 100);
            dispatch.in_flight = 2;
            if head_first {
                dispatch.complete(true, Some(head));
                dispatch.stop_from(101);
            } else {
                dispatch.stop_from(101);
                dispatch.complete(true, Some(head));
            }
            dispatch.in_flight = 0;
            assert_eq!(dispatch.stop_from, want_stop, "{name}");
            assert_eq!(dispatch.ended.is_empty(), want_stop.is_none(), "{name}");
            assert_eq!(matches!(dispatch.take(false), Take::Seq(101, _)), want_stop.is_none(), "{name}");
        }
    }

    /// Past the stop, the head of an ended stream, or the --capture-duration
    /// end, workers wait while a fragment that may bring a newer head is in
    /// flight, then finish.
    #[test]
    fn ended_waits_for_fragments_in_flight() {
        let cases = [("stop", 101, Some(101), None), ("head", 100, None, None), ("capture end", 200, None, Some(101))];
        for (name, max_seq, stop_from, end_seq) in cases {
            let mut dispatch = dispatch(101, max_seq);
            dispatch.stop_from = stop_from;
            dispatch.end_seq = end_seq;
            dispatch.in_flight = 1;
            assert!(matches!(dispatch.take(false), Take::Wait), "{name}");
            dispatch.complete(true, None);
            assert!(matches!(dispatch.take(false), Take::Done), "{name}");
        }
    }
}
