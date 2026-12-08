//! When to retry a failed fragment, give up on it, or end the stream, and
//! how long to wait between attempts.

use std::time::Duration;

use crate::session::Session;
use crate::types::{DEFAULT_FRAG_MAX_TRIES, FragThreadState, StreamProgress};
use crate::{log_debug, log_warn};

/// The longest wait between attempts that backing off can reach (a longer
/// fragment duration or `Retry-After` still applies).
const MAX_BACKOFF: Duration = Duration::from_secs(15);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
/// A fragment of a live stream is given up on after its tries ran out this
/// many times, each time with other fragments downloaded meanwhile, and at
/// least `STUCK_BEHIND` of them since it was first tried.
const STUCK_ROUNDS: u32 = 4;
const STUCK_BEHIND: u64 = 30;

/// Whether a live fragment whose tries just ran out is stuck: it keeps
/// failing while the rest of the stream downloads. A connection or server
/// outage stops every fragment, so it never counts.
fn stuck_while_live(state: &mut FragThreadState, progress: StreamProgress) -> bool {
    // A held stream downloads nothing new, so the fragment would be retried
    // forever with everything waiting on it. Something must still have
    // downloaded since it was first tried: in an outage nothing has.
    if progress.held || progress.downloaded > state.downloaded_at_round {
        state.stuck_rounds += 1;
    }
    state.downloaded_at_round = progress.downloaded;
    let behind = progress.downloaded.saturating_sub(state.downloaded_at_start);
    // Once a capture's last fragment has started, nothing else may ever
    // download, and an outage can't be told apart: give up after the rounds.
    let enough = if progress.capture_done {
        0
    } else if progress.held {
        1
    } else {
        STUCK_BEHIND
    };
    state.stuck_rounds >= STUCK_ROUNDS && behind >= enough
}

/// Decision after a failed fragment attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    Retry,
    /// Give up on this fragment only; the stream continues.
    GiveUp,
    /// Stop handing out this sequence and later ones without aborting workers
    /// still retrying earlier fragments.
    EndOfStream,
}

/// Whether to keep retrying after a failed attempt. When the per-fragment
/// try limit is hit: while live and available, start over (unless only this
/// fragment is failing); once the stream has ended or gone unavailable, give
/// up (or allow a few extra rounds for fragments well behind the head, or end
/// the stream near the head).
#[cfg(test)]
pub fn continue_fragment_download(
    session: &Session,
    state: &mut FragThreadState,
    progress: StreamProgress,
) -> RetryDecision {
    continue_fragment_download_lazy(session, state, || progress)
}

/// Evaluates `progress` only once tries reach the round limit, avoiding locking
/// the dispatcher on every intermediate retry.
pub(super) fn continue_fragment_download_lazy(
    session: &Session,
    state: &mut FragThreadState,
    progress: impl FnOnce() -> StreamProgress,
) -> RetryDecision {
    if session.is_finished(state.data_type) {
        return RetryDecision::GiveUp;
    }
    let max = session.opts.frag_max_tries;
    if max > 0 && state.tries < max {
        return RetryDecision::Retry;
    }
    if max == 0 && (state.tries == 0 || !state.tries.is_multiple_of(DEFAULT_FRAG_MAX_TRIES)) {
        return RetryDecision::Retry;
    }
    let progress = progress();
    if max == 0 && session.is_live() && !session.is_unavailable() && !progress.capture_done {
        return RetryDecision::Retry;
    }

    if max > 0 {
        log_debug!("{}: Fragment {}: {}/{max} retries", state.name, state.seq, state.tries);
    } else {
        log_debug!("{}: Fragment {}: {} retries (unlimited)", state.name, state.seq, state.tries);
    }

    if session.is_live() && !session.is_unavailable() {
        // Go retried forever here, so one fragment YouTube never serves
        // kept everything after it waiting (in memory or fragment files)
        // until the stream ended.
        if stuck_while_live(state, progress) {
            log_debug!("{}: Fragment {}: giving up, the rest of the stream is downloading", state.name, state.seq);
            return RetryDecision::GiveUp;
        }
        log_debug!("{}: Fragment {}: Stream still live, continuing download attempt", state.name, state.seq);
        state.tries = 0;
        return RetryDecision::Retry;
    }

    if state.is_403 {
        return give_up_forbidden(session, state);
    }

    // The "near the head" checks in this file differ by one from each other
    // (`<` here, `>` after an HTTP 404). Each is Go's comparison (util.go),
    // kept as it was.
    // Refresh from the stream's latest known head so a fragment that started
    // retrying while live doesn't judge distance against a stale sequence.
    state.max_seq = state.max_seq.max(progress.max_seq);
    let behind_head = state.max_seq.is_some_and(|max| state.seq + 2 < max);
    if behind_head {
        if max == 0 {
            return RetryDecision::Retry;
        }
        // Go counted these rounds down on every exhausted round, live ones
        // included, so a fragment that failed while live had none left.
        if state.full_retries > 0 {
            log_debug!("{}: More than two fragments away from the highest known fragment", state.name);
            log_debug!("{}: Will try grabbing the fragment {} more times", state.name, state.full_retries);
            state.full_retries -= 1;
            // Go didn't reset the count here, so its loop exited immediately
            // and the fragment was dropped without the extra attempts.
            state.tries = 0;
            return RetryDecision::Retry;
        }
        // Give up on this fragment only. Go marked the whole stream finished
        // here, silently dropping everything after one bad fragment.
        return RetryDecision::GiveUp;
    }

    // Within two of the head after the stream ended or went unavailable: it
    // was probably never created. Stop only this sequence and later ones so
    // workers still retrying earlier fragments can finish.
    RetryDecision::EndOfStream
}

/// Ends the stream after 403s that a new URL can't fix.
pub(super) fn give_up_forbidden(session: &Session, state: &FragThreadState) -> RetryDecision {
    if session.is_unavailable() {
        log_warn!(
            "{}: Download link likely expired and stream is privated or members only, cannot continue download",
            state.name
        );
    } else {
        log_warn!("{}: Download link has likely expired and the stream has probably finished processing.", state.name);
        log_warn!("{}: You might want to use yt-dlp to download instead.", state.name);
    }
    session.set_finished(state.data_type);
    RetryDecision::GiveUp
}

/// How long to wait before the next attempt: the fragment duration, as in
/// Go, doubled for each failure in a row that says the server is unreachable
/// or overloaded (Go kept the same pace), or what `Retry-After` asked for.
pub(super) fn retry_delay(state: &FragThreadState) -> Duration {
    if let Some(asked) = state.retry_after {
        return asked.min(MAX_RETRY_AFTER).max(state.sleep);
    }
    let doublings = state.backoff_step.saturating_sub(1).min(8);
    state.sleep.saturating_mul(1 << doublings).min(MAX_BACKOFF).max(state.sleep)
}
