use super::sqlite::sqlite_opts;
use super::*;
use crate::types::SavedDownload;

fn recovery_opts(threads: usize) -> Options {
    Options { recover_private: true, ..sqlite_opts(threads) }
}

/// A session whose URL stops working at `private_from` while the stream goes
/// private (as a refresh finding it private would mark it). With `older`, a
/// URL from an earlier refresh that still serves everything is remembered.
async fn going_private(options: Options, head: u64, private_from: u64, older: bool) -> (Arc<Session>, String) {
    let (url, cell) = forbidden_from(head, private_from, Session::set_unavailable).await;
    let session = session_for(options, &url, false);
    if older {
        session.remember(DataType::Audio, &FragmentUrl::with_sq_param(&serve(head, vec![]).await));
    }
    cell.set(session.clone()).ok().unwrap();
    (session, url)
}

#[tokio::test]
async fn recovers_fragments_after_the_stream_goes_private() {
    for frag_max_tries in [2, 0] {
        let dir = temp_dir(&format!("recover-{frag_max_tries}"));
        let options = Options { frag_max_tries, ..recovery_opts(2) };
        let (session, _) = going_private(options, 12, 5, true).await;
        let out = download_quickly(session, &dir, 12).await;
        assert!(out.skipped.is_empty(), "tries {frag_max_tries}: {:?}", out.skipped);
        assert_eq!(out.retry_until, None, "tries {frag_max_tries}");
        assert_eq!(out.state.fragments, 13, "tries {frag_max_tries}");
        out.pending_export.unwrap().export().await.unwrap();
        assert_output(&dir.join("out.f140.ts"), 0..=12);
    }
}

#[tokio::test]
async fn recovery_gives_up_and_a_later_run_retries() {
    let dir = temp_dir("recover-later");
    let saved = Arc::new(SavedDownload {
        video_id: "abc".into(),
        label: "audio_only".into(),
        target_duration: 1,
        ..Default::default()
    });

    // First run: nothing works after fragment 5, so recovery gives up.
    let (session, url) = going_private(recovery_opts(2), 12, 5, false).await;
    let (mut stream_params, _rx) = params(&dir, 12, DownloadState::default());
    stream_params.saved = Some(saved.clone());
    let out = download_stream(session, stream_params).await.unwrap();
    // 10 and 11 are within two of the head (12), so they don't count.
    assert_eq!(out.skipped, [5, 6, 7, 8, 9]);
    // The fake server's URLs have no expire parameter.
    assert_eq!(out.retry_until, Some(u64::MAX));
    out.pending_export.unwrap().export().await.unwrap();
    assert_output(&dir.join("out.f140.ts"), 0..5);

    let kept = read_kept(&dir, 140).unwrap();
    assert_eq!(kept.info, *saved);
    assert_eq!(kept.head, Some(12));
    assert_eq!(kept.urls, [FragmentUrl::with_sq_param(&url)]);

    // Later run, the stream still can't be looked up and the head probe
    // failed: straight to recovery up to the saved head, where a working URL
    // now fetches only the missing fragments.
    let working = serve(12, vec![]).await;
    let session = session_for(recovery_opts(2), &working, false);
    session.set_unavailable();
    let state = load_state(&dir.join("out.f140.state")).unwrap();
    let (mut stream_params, mut receiver) = params(&dir, 12, state);
    stream_params.last_sq = None;
    let out = download_stream(session, stream_params).await.unwrap();
    assert!(out.skipped.is_empty(), "{:?}", out.skipped);
    // 0..=4 were stored; 5..=12 are fetched again, nothing else.
    assert_eq!(progress_counts(&mut receiver), [5, 1, 1, 1, 1, 1, 1, 1, 1]);
    out.pending_export.unwrap().export().await.unwrap();
    assert_output(&dir.join("out.f140.ts"), 0..=12);
}
