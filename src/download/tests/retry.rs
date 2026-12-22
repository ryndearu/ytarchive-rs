use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use tokio::time::{sleep, timeout};

use super::super::fragment::{RetryDecision, continue_fragment_download, retry_delay};
use super::*;
use crate::types::{DEFAULT_FRAG_MAX_TRIES, FragThreadState, StreamProgress};

fn moved(downloaded: u64) -> StreamProgress {
    StreamProgress { downloaded, ..Default::default() }
}

fn exhausted(state: &mut FragThreadState) {
    state.tries = 2;
}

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
            sleep(Duration::from_millis(80)).await;
            session.set_live(false);
        }
    });
    let out = download_stream(session, stream_params).await.unwrap();

    assert_output(&dir.join("out.f140.ts"), 0..=10);
    assert_eq!(out.state.fragments, 11);
    assert!(out.skipped.is_empty(), "{:?}", out.skipped);
}

#[tokio::test]
async fn expired_urls_on_ended_or_unavailable_stream() {
    // Fragments from 5 on get 403 after the stream ends: partial file is kept.
    {
        let (url, cell) = forbidden_from(12, 5, |session| session.set_live(false)).await;
        let dir = temp_dir("expired");
        let session = session_for(opts(2, false), &url, true);
        cell.set(session.clone()).ok().unwrap();
        let (stream_params, _rx) = params(&dir, 12, DownloadState::default());
        let out = download_stream(session, stream_params).await.unwrap();
        assert_output(&dir.join("out.f140.ts"), 0..5);
        assert_eq!(out.state.fragments, 5);
        // Everything after the refused URL, not only what was tried.
        assert_eq!(out.skipped, [5, 6, 7, 8, 9]);
        assert_eq!(load_state(&dir.join("out.f140.state")).unwrap().fragments, 5);
    }
    // Expired URL on an unavailable stream is tried once.
    {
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
    }
}

#[tokio::test]
async fn a_stream_that_ends_while_its_fragments_fail_keeps_the_partial_file() {
    let url = serve(12, (5..=12).collect()).await;
    let dir = temp_dir("ends-blocked");
    let session = session_for(opts(2, false), &url, true);
    let (mut stream_params, _rx) = params(&dir, 12, DownloadState::default());
    stream_params.retry_sleep = Duration::from_millis(1);
    tokio::spawn({
        let session = session.clone();
        async move {
            sleep(Duration::from_millis(40)).await;
            session.set_live(false);
        }
    });
    let out = timeout(Duration::from_secs(30), download_stream(session, stream_params))
        .await
        .expect("download hangs")
        .unwrap();

    assert_output(&dir.join("out.f140.ts"), 0..5);
    assert_eq!(out.state.fragments, 5);
    // 10 and 11 are within two of the head: taken as never created.
    assert_eq!(out.skipped, [5, 6, 7, 8, 9]);
    assert_eq!(load_state(&dir.join("out.f140.state")).unwrap().fragments, 5);
}

#[test]
fn continue_download_live() {
    // Retried forever while nothing else downloads; given up once others move on.
    let session = Session::for_test(opts(2, false), None, true);
    let mut state = FragThreadState::new("audio1", DataType::Audio, Duration::from_millis(10));
    state.reset_for(3, Some(100), 4);
    for _ in 0..20 {
        exhausted(&mut state);
        assert_eq!(continue_fragment_download(&session, &mut state, moved(4)), RetryDecision::Retry);
        assert_eq!(state.tries, 0);
    }
    for downloaded in [20, 40, 60] {
        exhausted(&mut state);
        assert_eq!(continue_fragment_download(&session, &mut state, moved(downloaded)), RetryDecision::Retry);
    }
    exhausted(&mut state);
    assert_eq!(continue_fragment_download(&session, &mut state, moved(80)), RetryDecision::GiveUp);
    assert!(!session.is_finished(DataType::Audio));

    // Live outage rounds leave the extra rounds for after the stream ends.
    let session = Session::for_test(opts(2, false), None, true);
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

    // `--retry-frags 0` still gives up after a capture has handed out its last fragment.
    let session = Session::for_test(Options { frag_max_tries: 0, ..opts(1, false) }, None, true);
    state.reset_for(59, Some(100), 4);
    let capture_done = StreamProgress { capture_done: true, held: true, ..Default::default() };
    let mut last = RetryDecision::Retry;
    for _ in 0..4 {
        state.tries = DEFAULT_FRAG_MAX_TRIES;
        last = continue_fragment_download(&session, &mut state, capture_done);
    }
    assert_eq!(last, RetryDecision::GiveUp);
    state.tries = DEFAULT_FRAG_MAX_TRIES;
    let still_capturing = StreamProgress { held: true, ..Default::default() };
    assert_eq!(continue_fragment_download(&session, &mut state, still_capturing), RetryDecision::Retry);
}

#[test]
fn continue_download_ended() {
    // Distance is judged against the current max_seq seen by other workers.
    let session = Session::for_test(opts(2, false), None, false);
    let mut state = FragThreadState::new("audio1", DataType::Audio, Duration::from_millis(10));
    state.reset_for(9, Some(10), 0);
    exhausted(&mut state);
    assert_eq!(
        continue_fragment_download(
            &session,
            &mut state,
            StreamProgress { downloaded: 40, max_seq: Some(50), ..Default::default() }
        ),
        RetryDecision::Retry
    );
    assert_eq!(state.max_seq, Some(50));
    assert!(!session.is_finished(DataType::Audio));

    // Unlimited retries stop on near-head end-of-stream and on 403.
    let session = Session::for_test(Options { frag_max_tries: 0, ..opts(1, false) }, None, false);
    state.reset_for(9, Some(10), 0);
    state.tries = 10;
    assert_eq!(continue_fragment_download(&session, &mut state, moved(0)), RetryDecision::EndOfStream);
    state.reset_for(2, Some(10), 0);
    state.tries = 10;
    assert_eq!(continue_fragment_download(&session, &mut state, moved(0)), RetryDecision::Retry);
    state.is_403 = true;
    assert_eq!(continue_fragment_download(&session, &mut state, moved(0)), RetryDecision::GiveUp);
    assert!(session.is_finished(DataType::Audio));
}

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
}

#[tokio::test]
async fn stuck_fragments_do_not_keep_a_capture_from_finishing() {
    let cases: [(&str, Vec<u64>, usize); 2] = [("middle", vec![50, 55], 4), ("last", vec![59], 1)];
    for (name, failing, threads) in cases {
        let url = serve(200, failing.clone()).await;
        let dir = temp_dir(&format!("capture-stuck-{name}"));
        let session = session_for(opts(threads, true), &url, true);
        let (mut stream_params, _rx) = params(&dir, 200, DownloadState::default());
        stream_params.start_sq = Some(0);
        stream_params.capture_duration = Some(Duration::from_secs(60));
        stream_params.retry_sleep = Duration::from_millis(1);
        let out = timeout(Duration::from_secs(30), download_stream(session, stream_params)).await.expect(name).unwrap();
        assert_eq!(out.skipped, failing, "{name}");
        assert_eq!(out.state.fragments, 60 - failing.len() as u64, "{name}");
    }
}

#[tokio::test]
async fn fragments_waiting_in_memory_are_limited() {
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

    let ahead = ahead.load(Ordering::SeqCst);
    assert!(ahead <= 3 + 6 + 12, "{ahead}");
    assert_eq!(out.skipped, [3]);
    assert_output(&dir.join("out.f140.ts"), (0..60).filter(|sequence| *sequence != 3));
}

/// A login page sent with 200 is retried like an error, not stored.
#[tokio::test]
async fn a_response_that_is_not_media_is_retried() {
    for (name, always, skipped) in [("once", false, vec![]), ("always", true, vec![2])] {
        let attempts = AtomicUsize::new(0);
        let addr = test_http::serve(move |request| {
            let seq = request_sequence(&request);
            let response = if seq == 2 && (attempts.fetch_add(1, Ordering::SeqCst) == 0 || always) {
                test_http::response("200 OK", "content-type: text/html\r\n", b"<!DOCTYPE html><html>login</html>")
            } else {
                fragment_response("200 OK", 6, &fragment_body(seq))
            };
            async move { Some(response) }
        })
        .await;
        let dir = temp_dir(&format!("not-media-{name}"));
        let out = download_quickly(session_for(opts(2, false), &fragment_url(addr), false), &dir, 6).await;
        assert_eq!(out.skipped, skipped, "{name}");
        assert_output(&dir.join("out.f140.ts"), (0..6).filter(|sequence| !skipped.contains(sequence)));
    }
}

#[test]
fn waits_longer_after_repeated_server_failures() {
    let mut state = FragThreadState::new("audio1", DataType::Audio, Duration::from_secs(2));
    for (step, retry_after, expected) in
        [(0, None, 2), (3, None, 8), (30, None, 15), (30, Some(40), 40), (30, Some(3600), 60), (30, Some(0), 2)]
    {
        state.backoff_step = step;
        state.retry_after = retry_after.map(Duration::from_secs);
        assert_eq!(retry_delay(&state), Duration::from_secs(expected), "step {step} after {retry_after:?}");
    }
}

#[tokio::test]
async fn refreshed_url_is_retried_after_403_on_ended_stream() {
    for (query, frag_max_tries, forbidden_count) in [("", 2, 2), ("&expire=1", 2, 1), ("", 10, 3)] {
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
            Options { frag_max_tries, ..opts(1, false) },
            Some(FragmentUrl::with_sq_param(&expired_url)),
            false,
            Arc::new({
                let fresh = FragmentUrl::with_sq_param(&fresh_url);
                move || Some(fresh.clone())
            }),
        );
        let out = download_quickly(session, &dir, 5).await;
        assert_complete(&out, &dir, 5);
        assert_eq!(forbidden.load(Ordering::Relaxed), forbidden_count, "{query:?}, {frag_max_tries} tries");
    }
}

#[tokio::test]
async fn near_head_errors_on_ended_and_unavailable_streams() {
    // Non-403 near head does not get extra refresh rounds.
    {
        let attempts = Arc::new(AtomicUsize::new(0));
        let on_request: OnRequest = Arc::new({
            let attempts = attempts.clone();
            move |sequence| {
                if sequence == 4 {
                    attempts.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        let server_url = serve_status(5, vec![4], "503 Service Unavailable", Some(on_request)).await;
        let dir = temp_dir("refresh-503-ended");
        let refresh_id = AtomicUsize::new(0);
        let session = Session::for_test_with_refresh(
            opts(1, false),
            Some(FragmentUrl::with_sq_param(&server_url)),
            false,
            Arc::new(move || {
                let generation = refresh_id.fetch_add(1, Ordering::SeqCst) + 1;
                Some(FragmentUrl::with_sq_param(&format!("{server_url}&refresh={generation}")))
            }),
        );
        let out = download_quickly(session, &dir, 5).await;
        assert_eq!(out.state.fragments, 4);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    // Near-head 404 does not abort a sibling worker retrying an earlier fragment.
    {
        let head = 10u64;
        let seq2_attempts = Arc::new(AtomicUsize::new(0));
        let seen_404 = Arc::new(tokio::sync::Notify::new());
        let addr = test_http::serve(move |request| {
            let seq = request_sequence(&request);
            let seq2_attempts = seq2_attempts.clone();
            let seen_404 = seen_404.clone();
            async move {
                let (status, body) = if seq == 9 {
                    seen_404.notify_waiters();
                    ("404 Not Found", Vec::new())
                } else if seq == 2 && seq2_attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    timeout(Duration::from_secs(5), seen_404.notified()).await.unwrap();
                    ("500 Internal Server Error", Vec::new())
                } else {
                    ("200 OK", fragment_body(seq))
                };
                Some(fragment_response(status, head, &body))
            }
        })
        .await;
        let dir = temp_dir("near-head-404");
        let out = download_quickly(session_for(opts(2, false), &fragment_url(addr), false), &dir, head).await;
        assert_complete(&out, &dir, 9);
    }

    // Live unavailable stream still ends on near-head non-403.
    {
        let url = serve(5, vec![]).await;
        let dir = temp_dir("live-unavailable-404");
        let session = session_for(opts(2, false), &url, true);
        session.set_unavailable();
        let out = download_quickly(session, &dir, 5).await;
        assert_complete(&out, &dir, 6);
    }

    // Near-head transport error retries on an ended stream.
    {
        let head = 5u64;
        let seq4_attempts = AtomicUsize::new(0);
        let addr = test_http::serve(move |request| {
            let sequence = request_sequence(&request);
            let response = (sequence != 4 || seq4_attempts.fetch_add(1, Ordering::SeqCst) > 0)
                .then(|| fragment_response("200 OK", head, &fragment_body(sequence)));
            async move { response }
        })
        .await;
        let dir = temp_dir("near-head-transport");
        let out = download_quickly(session_for(opts(2, false), &fragment_url(addr), false), &dir, head).await;
        assert_complete(&out, &dir, 5);
    }
}
