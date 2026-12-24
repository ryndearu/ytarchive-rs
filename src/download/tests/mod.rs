mod recovery;
mod resume;
mod retry;
mod sqlite;

use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::mpsc;

use super::*;
use crate::session::Session;
use crate::test_http;
use crate::test_http::TestDir;
use crate::types::{DataType, DownloadState, FragData, Fragment, FragmentMime, FragmentUrl, Options, ProgressInfo};

fn mp4_box(name: &str, payload: &[u8]) -> Vec<u8> {
    let mut bytes = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    bytes.extend_from_slice(name.as_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

fn fragment_body(seq: u64) -> Vec<u8> {
    [
        mp4_box("ftyp", b"iso6"),
        mp4_box("sidx", b"index"),
        mp4_box("moof", &seq.to_be_bytes()),
        mp4_box("mdat", format!("data{seq}").as_bytes()),
    ]
    .concat()
}

/// Bytes expected in the output for `seq` (first fragment keeps `ftyp`).
fn expected(seq: u64, first: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    if first {
        bytes.extend(mp4_box("ftyp", b"iso6"));
    }
    bytes.extend(mp4_box("moof", &seq.to_be_bytes()));
    bytes.extend(mp4_box("mdat", format!("data{seq}").as_bytes()));
    bytes
}

/// Serves fragments `0..=head`; `fail` lists sequences that always 500.
async fn serve(head: u64, fail: Vec<u64>) -> String {
    serve_until(head, fail, u64::MAX, None).await
}

/// Called by the fake server on its first 403.
type OnForbidden = Arc<dyn Fn() + Send + Sync>;

/// Like `serve`, but sequences from `forbidden` on get 403, as for a stream
/// that went private.
async fn serve_until(head: u64, fail: Vec<u64>, forbidden: u64, on_forbidden: Option<OnForbidden>) -> String {
    serve_observed(head, fail, forbidden, on_forbidden, None).await
}

/// Called by the fake server with the sequence of every request.
type OnRequest = Arc<dyn Fn(u64) + Send + Sync>;

async fn serve_observed(
    head: u64,
    fail: Vec<u64>,
    forbidden: u64,
    on_forbidden: Option<OnForbidden>,
    on_request: Option<OnRequest>,
) -> String {
    let addr = test_http::serve(move |request| {
        let seq = request_sequence(&request);
        if let Some(callback) = &on_request {
            callback(seq);
        }
        let (status, body) = if seq >= forbidden && seq != u64::MAX {
            if let Some(callback) = &on_forbidden {
                callback();
            }
            ("403 Forbidden", Vec::new())
        } else if fail.contains(&seq) {
            ("500 Internal Server Error", Vec::new())
        } else if seq > head {
            ("404 Not Found", Vec::new())
        } else {
            ("200 OK", fragment_body(seq))
        };
        let response = fragment_response(status, head, &body);
        async move { Some(response) }
    })
    .await;
    fragment_url(addr)
}

/// The `sq` of a request to the fake server; `u64::MAX` without one.
fn request_sequence(request: &str) -> u64 {
    test_http::path(request).rsplit("sq=").next().and_then(|text| text.parse().ok()).unwrap_or(u64::MAX)
}

fn fragment_response(status: &str, head: u64, body: &[u8]) -> Vec<u8> {
    test_http::response(status, &format!("content-type: video/mp4\r\nx-head-seqnum: {head}\r\n"), body)
}

fn fragment_url(addr: SocketAddr) -> String {
    format!("http://{addr}/videoplayback?itag=140&noclen=1")
}

fn temp_dir(tag: &str) -> TestDir {
    TestDir::new(&format!("dl-{tag}"))
}

fn params(dir: &Path, last_sq: u64, state: DownloadState) -> (StreamParams, mpsc::UnboundedReceiver<ProgressInfo>) {
    let (sender, receiver) = mpsc::unbounded_channel();
    (
        StreamParams {
            data_type: DataType::Audio,
            data_file: dir.join("out.f140.ts"),
            frag_prefix: dir.join("out.f140"),
            state,
            state_file: Some(dir.join("out.f140.state")),
            last_sq: Some(last_sq),
            start_sq: None,
            oldest_sq: None,
            capture_duration: None,
            capture_end: None,
            retry_sleep: Duration::from_millis(10),
            progress: sender,
            saved: None,
            saved_is_bare: false,
            memory_limit: MEMORY_LIMIT,
            adopt_renamed: true,
        },
        receiver,
    )
}

/// The fragment count of each progress message sent so far.
fn progress_counts(receiver: &mut mpsc::UnboundedReceiver<ProgressInfo>) -> Vec<u64> {
    std::iter::from_fn(|| receiver.try_recv().ok()).map(|progress| progress.fragments).collect()
}

fn opts(threads: usize, frag_files: bool) -> Options {
    Options { threads, frag_max_tries: 2, frag_files, file_mode: 0o644, ..Default::default() }
}

fn session_for(options: Options, url: &str, live: bool) -> Arc<Session> {
    Session::for_test(options, Some(FragmentUrl::with_sq_param(url)), live)
}

/// Downloads up to `head` into `dir` with 1 ms retries; a download that
/// doesn't end within 10 s fails the test.
async fn download_quickly(session: Arc<Session>, dir: &Path, head: u64) -> StreamOutcome {
    let (mut stream_params, _receiver) = params(dir, head, DownloadState::default());
    stream_params.retry_sleep = Duration::from_millis(1);
    tokio::time::timeout(Duration::from_secs(10), download_stream(session, stream_params))
        .await
        .expect("download hangs")
        .unwrap()
}

fn assert_complete(out: &StreamOutcome, dir: &Path, fragments: u64) {
    assert!(out.skipped.is_empty(), "{:?}", out.skipped);
    assert_eq!(out.state.fragments, fragments);
    assert_output(&dir.join("out.f140.ts"), 0..fragments);
}

/// The output after storing `sequences` in order; the first keeps `ftyp`.
fn expected_file(sequences: impl IntoIterator<Item = u64>) -> Vec<u8> {
    sequences.into_iter().enumerate().flat_map(|(index, sequence)| expected(sequence, index == 0)).collect()
}

fn assert_output(path: &Path, sequences: impl IntoIterator<Item = u64>) {
    assert_eq!(fs::read(path).unwrap(), expected_file(sequences), "{}", path.display());
}

/// A database already holding `sequences`, as an earlier run leaves it.
async fn stored_database(path: &Path, sequences: impl IntoIterator<Item = u64>) {
    let mut database = DbSink::open(path).unwrap();
    for seq in sequences {
        let data = FragData::Memory(bytes::Bytes::from(fragment_body(seq)));
        let fragment = Fragment { seq, x_head_seqnum: None, data, mime_type: FragmentMime::VideoMp4 };
        database.push(seq, Some(fragment)).await.unwrap();
    }
}

/// Makes inserts into the database fail, like a full disk; `when` is an
/// optional SQL `WHEN` clause.
fn fail_inserts(path: &Path, when: &str) {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .execute_batch(&format!(
            "CREATE TRIGGER fail_insert BEFORE INSERT ON segments {when} BEGIN
                 SELECT RAISE(ABORT, 'database or disk is full');
             END;"
        ))
        .unwrap();
}

/// A server whose fragments from `forbidden` on get 403; the first 403 calls
/// `on_forbidden` with the session registered in the returned cell.
async fn forbidden_from(
    head: u64,
    forbidden: u64,
    on_forbidden: fn(&Session),
) -> (String, Arc<OnceLock<Arc<Session>>>) {
    let cell: Arc<OnceLock<Arc<Session>>> = Arc::default();
    let callback: OnForbidden = Arc::new({
        let cell = cell.clone();
        move || {
            if let Some(session) = cell.get() {
                on_forbidden(session);
            }
        }
    });
    (serve_until(head, vec![], forbidden, Some(callback)).await, cell)
}

#[tokio::test]
async fn downloads_ended_stream_in_order() {
    for frag_files in [false, true] {
        let url = serve(20, vec![]).await;
        let dir = temp_dir(&format!("order-{frag_files}"));
        let session = session_for(opts(4, frag_files), &url, false);
        let (stream_params, mut receiver) = params(&dir, 20, DownloadState::default());
        let out = download_stream(session, stream_params).await.unwrap();

        assert_output(&dir.join("out.f140.ts"), 0..=20);
        assert_eq!(out.state.fragments, 21);
        assert_eq!(out.state.size, expected_file(0..=20).len() as u64);
        assert!(out.skipped.is_empty());

        assert_eq!(progress_counts(&mut receiver).len(), 21);
        let saved = load_state(&dir.join("out.f140.state")).unwrap();
        assert_eq!(saved.fragments, 21);
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".frag"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }
}

#[tokio::test]
async fn skips_permanently_failing_fragment() {
    // A skipped first fragment still leaves `ftyp` at the start. The last two
    // may not exist, so they aren't reported.
    for (failing, skipped) in [(3, vec![3]), (0, vec![0]), (15, vec![])] {
        let url = serve(15, vec![failing]).await;
        let dir = temp_dir(&format!("skip-{failing}"));
        let (stream_params, _rx) = params(&dir, 15, DownloadState::default());
        let out = download_stream(session_for(opts(3, false), &url, false), stream_params).await.unwrap();
        assert_eq!(out.skipped, skipped, "{failing}");
        assert_output(&dir.join("out.f140.ts"), (0..=15).filter(|sequence| *sequence != failing));
    }
}

#[tokio::test]
async fn capture_duration_and_start_sq() {
    // Normal start_sq, and one older than the 7-day seek window (clamped).
    // Target duration is 1s in tests: 1s = 1 fragment, window = 7d fragments.
    let week = 7 * 24 * 3600;
    for (name, head, start_sq, secs, want_start, want_end) in
        [("mid", 100, 50, 5, 50, 55), ("clamped", week + 3, 0, 2, 3, 5)]
    {
        let url = serve(head, vec![]).await;
        let dir = temp_dir(&format!("capture-{name}"));
        let (mut stream_params, _rx) = params(&dir, head, DownloadState::default());
        stream_params.start_sq = Some(start_sq);
        stream_params.capture_duration = Some(Duration::from_secs(secs));
        let out = download_stream(session_for(opts(2, false), &url, true), stream_params).await.unwrap();
        assert_eq!(out.state.start_frag, want_start, "{name}");
        assert_output(&dir.join("out.f140.ts"), want_start..want_end);
    }
}

/// YouTube serves less than the 7-day window; an outage doesn't count.
#[tokio::test]
async fn starts_at_the_oldest_fragment_served() {
    for (name, gone_before, status, expected) in [
        ("served", 0, "404 Not Found", None),
        ("gone", 437, "404 Not Found", Some(442)),
        ("outage", 1001, "503 Service Unavailable", None),
    ] {
        let addr = test_http::serve(move |request| {
            let seq = request_sequence(&request);
            let (status, body) = if seq < gone_before { (status, vec![]) } else { ("200 OK", fragment_body(seq)) };
            let response = fragment_response(status, 1000, &body);
            async move { Some(response) }
        })
        .await;
        let session = session_for(opts(1, false), &fragment_url(addr), true);
        let oldest_sq = oldest_served(&session, 0, 1000).await;
        assert_eq!(oldest_sq, expected, "{name}");
        if let Some(oldest) = expected {
            let dir = temp_dir("oldest");
            let (mut stream_params, _rx) = params(&dir, 1000, DownloadState::default());
            stream_params.oldest_sq = oldest_sq;
            stream_params.capture_duration = Some(Duration::from_secs(3));
            download_stream(session, stream_params).await.unwrap();
            assert_output(&dir.join("out.f140.ts"), oldest..oldest + 3);
        }
    }
}
