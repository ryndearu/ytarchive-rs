//! Retrying fragments: streams that end or expire mid-download, backing
//! off, and giving up on a fragment that is stuck on a live stream.

mod near_head;

use std::fs;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use tokio::time::{sleep, timeout};

use super::super::retry::{RetryDecision, continue_fragment_download, retry_delay};
use super::*;
use crate::types::{DEFAULT_FRAG_MAX_TRIES, FragThreadState, StreamProgress};

#[tokio::test]
async fn a_stream_that_ends_mid_download_is_finished() {
    let url = serve(10, vec![]).await;
    let dir = temp_dir("ends");
    let session = session_for(opts(2, false), &url, true);
    let (stream_params, _rx) = params(&dir, 10, DownloadState::default());
    // While live the workers keep asking for fragment 11, which never comes.
    tokio::spawn({
        let session = session.clone();
        async move {
            sleep(Duration::from_millis(150)).await;
            session.set_live(false);
        }
    });
    let out = download_stream(session, stream_params).await.unwrap();

    assert_output(&dir.join("out.f140.ts"), 0..=10);
    assert_eq!(out.state.fragments, 11);
    assert!(out.skipped.is_empty(), "{:?}", out.skipped);
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn expired_urls_on_an_ended_stream_keep_the_partial_file() {
    // Fragments from 5 on get 403, and by then the stream has ended: the
    // tries run out and what was downloaded is kept.
    let (url, cell) = forbidden_from(12, 5, |session| session.set_live(false)).await;
    let dir = temp_dir("expired");
    let session = session_for(opts(2, false), &url, true);
    cell.set(session.clone()).ok().unwrap();
    let (stream_params, _rx) = params(&dir, 12, DownloadState::default());
    let out = download_stream(session, stream_params).await.unwrap();

    assert_output(&dir.join("out.f140.ts"), 0..5);
    assert_eq!(out.state.fragments, 5);
    assert_eq!(load_state(&dir.join("out.f140.state")).unwrap().fragments, 5);
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn an_expired_url_on_an_unavailable_stream_is_tried_once() {
    let forbidden = Arc::new(AtomicU64::new(0));
    let on_forbidden: OnForbidden = Arc::new({
        let forbidden = forbidden.clone();
        move || {
            forbidden.fetch_add(1, Ordering::Relaxed);
        }
    });
    let url = serve_until(5, vec![], 0, Some(on_forbidden)).await + "&expire=1";
    let dir = temp_dir("expired-unavailable");
    let session = session_for(Options { frag_max_tries: 10, ..opts(1, false) }, &url, false);
    session.set_unavailable();
    let out = download_quickly(session, &dir, 5).await;

    assert_eq!(out.state.fragments, 0);
    assert_eq!(forbidden.load(Ordering::Relaxed), 1);
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_stream_that_ends_while_its_fragments_fail_keeps_the_partial_file() {
    // Fragments from 5 on get 500. While live that is an outage and they are
    // retried without limit; once the stream has ended the tries run out,
    // and the download finishes normally (exit code 0 after muxing, as in
    // Go) with what it has.
    let url = serve(12, (5..=12).collect()).await;
    let dir = temp_dir("ends-blocked");
    let session = session_for(opts(2, false), &url, true);
    let (mut stream_params, _rx) = params(&dir, 12, DownloadState::default());
    stream_params.retry_sleep = Duration::from_millis(1);
    tokio::spawn({
        let session = session.clone();
        async move {
            sleep(Duration::from_millis(50)).await;
            session.set_live(false);
        }
    });
    let download = download_stream(session, stream_params);
    let out = timeout(Duration::from_secs(30), download).await.expect("download hangs").unwrap();

    assert_output(&dir.join("out.f140.ts"), 0..5);
    assert_eq!(out.state.fragments, 5);
    // 10 and 11 are within two of the head: taken as never created.
    assert_eq!(out.skipped, [5, 6, 7, 8, 9]);
    assert_eq!(load_state(&dir.join("out.f140.state")).unwrap().fragments, 5);
    fs::remove_dir_all(&dir).unwrap();
}

/// A live fragment whose tries (2 in these tests) have just run out.
fn exhausted(state: &mut FragThreadState) {
    state.tries = 2;
}

#[tokio::test]
async fn a_live_fragment_is_given_up_only_while_the_rest_downloads() {
    let session = Session::for_test(opts(2, false), None, true);
    let mut state = FragThreadState::new("audio1", DataType::Audio, Duration::from_millis(10));
    state.reset_for(3, Some(100), 4);

    // Nothing else downloads either (an outage): retried forever, as in Go.
    for _ in 0..20 {
        exhausted(&mut state);
        assert_eq!(continue_fragment_download(&session, &mut state, moved(4)), RetryDecision::Retry);
        assert_eq!(state.tries, 0);
    }
    // The rest of the stream moves on, round after round.
    for downloaded in [20, 40, 60] {
        exhausted(&mut state);
        assert_eq!(continue_fragment_download(&session, &mut state, moved(downloaded)), RetryDecision::Retry);
    }
    exhausted(&mut state);
    assert_eq!(continue_fragment_download(&session, &mut state, moved(80)), RetryDecision::GiveUp);
    // Only this fragment is dropped; the stream goes on.
    assert!(!session.is_finished(DataType::Audio));
}

/// The fragment after the head keeps failing while the head moves on: the
/// heads in its error and empty responses let the others go past it, so it's
/// given up on instead of holding the download.
#[tokio::test]
async fn a_failing_fragment_at_the_head_does_not_hold_a_live_download() {
    let head = Arc::new(AtomicU64::new(4));
    let addr = test_http::serve({
        let head = head.clone();
        move |request| {
            let seq = request_sequence(&request);
            if seq == 5 {
                head.store(100, Ordering::Relaxed);
            }
            let current = head.load(Ordering::Relaxed);
            let (status, body) = match seq {
                5 => ("503 Service Unavailable", Vec::new()),
                // Not created yet, as googlevideo answers with 204.
                _ if seq > current => ("204 No Content", Vec::new()),
                _ => ("200 OK", fragment_body(seq)),
            };
            let response = fragment_response(status, current, &body);
            async move { Some(response) }
        }
    })
    .await;
    let dir = temp_dir("failing-head");
    let session = session_for(opts(2, false), &fragment_url(addr), true);
    let (mut stream_params, _rx) = params(&dir, 4, DownloadState::default());
    stream_params.retry_sleep = Duration::from_millis(1);
    stream_params.start_sq = Some(0);
    stream_params.capture_duration = Some(Duration::from_secs(60));
    let out = timeout(Duration::from_secs(10), download_stream(session, stream_params)).await.expect("held").unwrap();
    assert_eq!(out.skipped, [5]);
    fs::remove_dir_all(&dir).unwrap();
}

/// `--retry-frags 0` retries a live fragment forever, but not once a capture
/// has handed out its last fragment: then it's given up after the rounds.
#[test]
fn unlimited_retries_end_with_the_capture() {
    let session = Session::for_test(Options { frag_max_tries: 0, ..opts(1, false) }, None, true);
    let mut state = FragThreadState::new("audio1", DataType::Audio, Duration::from_millis(10));
    state.reset_for(59, Some(100), 4);
    let capture_done = StreamProgress { capture_done: true, held: true, ..Default::default() };
    let mut decisions = Vec::new();
    for _ in 0..4 {
        state.tries = DEFAULT_FRAG_MAX_TRIES;
        decisions.push(continue_fragment_download(&session, &mut state, capture_done));
    }
    assert_eq!(decisions.last(), Some(&RetryDecision::GiveUp), "{decisions:?}");
    state.tries = DEFAULT_FRAG_MAX_TRIES;
    let still_capturing = StreamProgress { held: true, ..Default::default() };
    assert_eq!(continue_fragment_download(&session, &mut state, still_capturing), RetryDecision::Retry);
}

#[test]
fn live_rounds_leave_the_extra_rounds_for_after_the_stream_ends() {
    let session = Session::for_test(opts(2, false), None, true);
    let mut state = FragThreadState::new("audio1", DataType::Audio, Duration::from_millis(10));
    state.reset_for(3, Some(100), 4);
    for _ in 0..5 {
        exhausted(&mut state);
        assert_eq!(continue_fragment_download(&session, &mut state, moved(4)), RetryDecision::Retry);
    }
    session.set_live(false);
    for round in 1..=3 {
        exhausted(&mut state);
        assert_eq!(continue_fragment_download(&session, &mut state, moved(4)), RetryDecision::Retry, "round {round}");
    }
    exhausted(&mut state);
    assert_eq!(continue_fragment_download(&session, &mut state, moved(4)), RetryDecision::GiveUp);
}

fn moved(downloaded: u64) -> StreamProgress {
    StreamProgress { downloaded, ..Default::default() }
}

#[tokio::test]
async fn stuck_fragments_do_not_keep_a_capture_from_finishing() {
    // After the capture's last fragment (59) has started, nothing else
    // downloads to count against the ones that never arrive.
    let cases: [(&str, Vec<u64>, usize); 2] = [("middle", vec![50, 55], 4), ("last", vec![59], 1)];
    for (name, failing, threads) in cases {
        let url = serve(200, failing.clone()).await;
        let dir = temp_dir(&format!("capture-stuck-{name}"));
        let session = session_for(opts(threads, true), &url, true);
        let (mut stream_params, _rx) = params(&dir, 200, DownloadState::default());
        stream_params.start_sq = Some(0);
        stream_params.capture_duration = Some(Duration::from_secs(60));
        stream_params.retry_sleep = Duration::from_millis(1);
        let download = download_stream(session, stream_params);
        let out = timeout(Duration::from_secs(30), download).await.expect(name).unwrap();

        assert_eq!(out.skipped, failing, "{name}");
        assert_eq!(out.state.fragments, 60 - failing.len() as u64, "{name}");
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[tokio::test]
async fn fragments_waiting_in_memory_are_limited() {
    // Fragment 3 never downloads. The requests for it stop when it is given
    // up on; `ahead` is the newest fragment asked for by then.
    let newest = Arc::new(AtomicU64::new(0));
    let ahead = Arc::new(AtomicU64::new(0));
    let on_request: OnRequest = Arc::new({
        let (newest, ahead) = (newest.clone(), ahead.clone());
        move |sequence| {
            let seen = newest.fetch_max(sequence, Ordering::SeqCst).max(sequence);
            if sequence == 3 {
                ahead.store(seen, Ordering::SeqCst);
            }
        }
    });
    let url = serve_observed(200, vec![3], u64::MAX, None, Some(on_request)).await;
    let dir = temp_dir("memory-limit");
    let session = session_for(opts(4, false), &url, true);
    let (mut stream_params, _rx) = params(&dir, 200, DownloadState::default());
    stream_params.start_sq = Some(0);
    stream_params.capture_duration = Some(Duration::from_secs(60));
    stream_params.retry_sleep = Duration::from_millis(1);
    stream_params.memory_limit = 6 * fragment_body(4).len() as u64;
    let out = download_stream(session, stream_params).await.unwrap();

    // Six waiting fragments, plus what the workers and the channel to the
    // writer hold. Without the limit all 60 are downloaded long before.
    let ahead = ahead.load(Ordering::SeqCst);
    assert!(ahead <= 3 + 6 + 12, "{ahead}");
    assert_eq!(out.skipped, [3]);
    assert_output(&dir.join("out.f140.ts"), (0..60).filter(|sequence| *sequence != 3));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn waits_longer_after_repeated_server_failures() {
    let mut state = FragThreadState::new("audio1", DataType::Audio, Duration::from_secs(2));
    assert_eq!(retry_delay(&state), Duration::from_secs(2));
    state.backoff_step = 3;
    assert_eq!(retry_delay(&state), Duration::from_secs(8));
    state.backoff_step = 30;
    assert_eq!(retry_delay(&state), Duration::from_secs(15));
    // Retry-After wins, within limits, and never shortens the usual wait.
    state.retry_after = Some(Duration::from_secs(40));
    assert_eq!(retry_delay(&state), Duration::from_secs(40));
    state.retry_after = Some(Duration::from_secs(3600));
    assert_eq!(retry_delay(&state), Duration::from_secs(60));
    state.retry_after = Some(Duration::ZERO);
    assert_eq!(retry_delay(&state), Duration::from_secs(2));
}

#[tokio::test]
async fn refreshed_url_is_retried_after_403_on_ended_stream() {
    // An `expire` in the past refreshes on the first 403, not after every try.
    for (query, forbidden_count) in [("", 2), ("&expire=1", 1)] {
        let forbidden = Arc::new(AtomicU64::new(0));
        let on_forbidden: OnForbidden = Arc::new({
            let forbidden = forbidden.clone();
            move || {
                forbidden.fetch_add(1, Ordering::Relaxed);
            }
        });
        let expired_url = serve_until(5, vec![], 0, Some(on_forbidden)).await + query;
        let fresh_url = serve(5, vec![]).await;
        let dir = temp_dir("refresh-403-ended");
        let session = Session::for_test_with_refresh(
            opts(1, false),
            Some(FragmentUrl::with_sq_param(&expired_url)),
            false,
            Arc::new({
                let fresh = FragmentUrl::with_sq_param(&fresh_url);
                move || Some(fresh.clone())
            }),
        );
        let out = download_quickly(session, &dir, 5).await;
        assert_complete(&out, &dir, 5);
        assert_eq!(forbidden.load(Ordering::Relaxed), forbidden_count, "{query:?}");
        fs::remove_dir_all(&dir).unwrap();
    }
}
