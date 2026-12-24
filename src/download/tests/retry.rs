use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use super::super::fragment::{RetryDecision, continue_fragment_download};
use super::*;
use crate::input_url::InputUrl;
use crate::log::spawn_for_stream;
use crate::types::{DEFAULT_FRAG_MAX_TRIES, FragThreadState, StreamProgress};
use crate::video_info::Extractor;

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
    spawn_for_stream({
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

/// Nothing else downloads to show that these are dead: one thread, or
/// every thread waiting for expired fragments.
#[tokio::test]
async fn dead_live_fragments_are_skipped_when_nothing_else_downloads() {
    let expired: Vec<u64> = (50..=80).collect();
    let cases = [
        ("one", vec![50], 1, 2, vec![50]),
        ("expired, unlimited tries", expired.clone(), 1, 0, (50..=85).collect()),
        ("expired, 4 threads", expired, 4, 2, (50..=85).collect::<Vec<u64>>()),
    ];
    for (name, failing, threads, frag_max_tries, skipped) in cases {
        let url = serve(200, failing).await;
        let dir = temp_dir(&format!("dead-{threads}-{frag_max_tries}-{}", skipped.len()));
        let session = session_for(Options { frag_max_tries, ..opts(threads, true) }, &url, true);
        let (mut stream_params, _rx) = params(&dir, 200, DownloadState::default());
        stream_params.start_sq = Some(40);
        stream_params.capture_duration = Some(Duration::from_secs(100));
        stream_params.retry_sleep = Duration::from_millis(1);
        let out = timeout(Duration::from_secs(60), download_stream(session, stream_params)).await.expect(name).unwrap();
        assert_eq!(out.skipped, skipped, "{name}");
        assert_output(&dir.join("out.f140.ts"), (40..140).filter(|sequence| !skipped.contains(sequence)));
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
        assert_output(&dir.join("out.f140.ts"), (0..=6).filter(|sequence| !skipped.contains(sequence)));
    }
}

/// The path and options of a program that answers like yt-dlp for a stream
/// that ended, with `url` for the audio.
fn fake_ytdlp(dir: &Path, url: &str) -> (String, Vec<String>) {
    let format = format!(r#"{{"format_id":"140","url":"{url}","protocol":"http_dash_segments"}}"#);
    let answer = format!(r#"{{"id":"vid","live_status":"post_live","formats":[{format}]}}"#);
    if cfg!(windows) {
        fs::write(dir.join("answer.json"), answer).unwrap();
        let script = dir.join("yt-dlp.cmd");
        fs::write(&script, "@type \"%~dp0answer.json\"").unwrap();
        (script.to_str().unwrap().into(), Vec::new())
    } else {
        // Running a file just written can fail while another test starts a
        // program ("Text file busy"); `echo` prints the answer among the
        // other arguments, on a line of its own.
        ("echo".into(), vec![format!("\n{answer}\n")])
    }
}

#[tokio::test]
async fn refreshed_url_is_retried_after_403_or_no_answer() {
    let cases = [(false, "", 2, 2), (false, "&expire=1", 2, 1), (false, "", 10, 3), (true, "", 10, 3)];
    for (broken_body, query, frag_max_tries, want_requests) in cases {
        let requests = Arc::new(AtomicU64::new(0));
        let on_request: OnForbidden = Arc::new({
            let requests = requests.clone();
            move || {
                requests.fetch_add(1, Ordering::Relaxed);
            }
        });
        let old_url = if broken_body {
            let addr = test_http::serve(move |_| {
                on_request();
                let answer =
                    b"HTTP/1.1 200 OK\r\ncontent-type: video/mp4\r\ntransfer-encoding: chunked\r\n\r\nbroken\r\n";
                async move { Some(answer.to_vec()) }
            })
            .await;
            fragment_url(addr)
        } else {
            serve_until(5, vec![], 0, Some(on_request)).await + query
        };
        let fresh_url = serve(5, vec![]).await;
        let dir = temp_dir("refresh-403-ended");
        let (ytdlp_path, ytdlp_opts) = fake_ytdlp(&dir, &fresh_url);
        let options =
            Options { frag_max_tries, ytdlp_info: true, ytdlp_path, ytdlp_opts, audio_only: true, ..opts(1, false) };
        let options = Arc::new(options);
        let input = InputUrl::Video { id: "vid".into() };
        let mut extractor =
            Extractor::new(options.clone(), test_http::client(), CancellationToken::new(), &input, &HashSet::new());
        extractor.in_progress = true;
        let old = Some(FragmentUrl::with_sq_param(&old_url));
        let session = Session::for_test_with(options, old, false, Some(extractor));
        let out = download_quickly(session, &dir, 5).await;
        assert_complete(&out, &dir, 6);
        let name = format!("broken body: {broken_body}, {query:?}, {frag_max_tries} tries");
        assert_eq!(requests.load(Ordering::Relaxed), want_requests, "{name}");
    }
}
