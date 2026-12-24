use std::fs;

use super::sqlite::sqlite_opts;
use super::*;
use crate::types::StorageMode;

#[tokio::test]
async fn keeps_data_that_has_no_usable_state() {
    for storage in [StorageMode::DirectTs, StorageMode::Sqlite] {
        let dir = temp_dir(&format!("keep-old-{storage:?}"));
        let url = serve(6, vec![]).await;
        if storage == StorageMode::Sqlite {
            stored_database(&dir.join("out.f140.sqlite"), [0]).await;
        } else {
            fs::write(dir.join("out.f140.ts"), b"earlier download").unwrap();
        }
        let (mut stream_params, _receiver) = params(&dir, 6, DownloadState::default());
        stream_params.start_sq = Some(4);
        let options = if storage == StorageMode::Sqlite { sqlite_opts(1) } else { opts(2, false) };
        let out = download_stream(session_for(options, &url, false), stream_params).await.unwrap();

        assert_eq!((out.state.start_frag, out.state.fragments), (4, 3), "{storage:?}");
        if storage == StorageMode::Sqlite {
            assert!(dir.join("out.f140.sqlite.old").exists(), "old database should be kept as .old");
            out.pending_export.unwrap().export().await.unwrap();
        } else {
            assert_eq!(fs::read(dir.join("out.f140.ts.old")).unwrap(), b"earlier download");
        }
        assert_output(&dir.join("out.f140.ts"), 4..=6);
    }
}

#[tokio::test]
async fn resumes_from_saved_state() {
    // Extra data after what the state covers must be dropped, and a file
    // saved under an earlier title is picked up under the new one.
    for (old_name, new_name, trailing) in
        [("out", "out", &b"partial-garbage"[..]), ("old-title", "new-title", &b""[..])]
    {
        let url = serve(10, vec![]).await;
        let dir = temp_dir(&format!("resume-{new_name}"));
        let first = expected_file(0..4);
        fs::write(dir.join(format!("{old_name}.f140.ts")), [&first[..], trailing].concat()).unwrap();
        let state = DownloadState { start_frag: 0, fragments: 4, size: first.len() as u64, ..Default::default() };

        let (mut stream_params, mut receiver) = params(&dir, 10, state);
        stream_params.data_file = dir.join(format!("{new_name}.f140.ts"));
        let out = download_stream(session_for(opts(2, false), &url, false), stream_params).await.unwrap();
        assert_output(&dir.join(format!("{new_name}.f140.ts")), 0..=10);
        assert!(old_name == new_name || !dir.join(format!("{old_name}.f140.ts")).exists());
        assert_eq!(out.state.fragments, 11);
        assert_eq!(progress_counts(&mut receiver), [4, 1, 1, 1, 1, 1, 1, 1]);
    }
}

#[tokio::test]
async fn resume_after_skipped_fragment_does_not_duplicate() {
    let dir = temp_dir("resume-skipped");

    // First run: fragment 2 permanently fails and is skipped out of 0..=5.
    let url = serve(5, vec![2]).await;
    let (mut stream_params, _rx) = params(&dir, 5, DownloadState::default());
    stream_params.retry_sleep = Duration::from_millis(1);
    let first = download_stream(session_for(opts(2, false), &url, false), stream_params).await.unwrap();
    assert_eq!(first.skipped, [2]);
    assert_eq!(first.state.fragments, 5);
    assert_eq!(first.state.skipped, 1);

    let saved = load_state(&dir.join("out.f140.state")).unwrap();
    assert_eq!(saved.skipped, 1);

    // Go state files without `Skipped` must still deserialize with `skipped == 0`.
    let legacy: DownloadState =
        serde_json::from_str(r#"{"StartFrag":0,"Fragments":3,"Size":100,"TempDir":""}"#).unwrap();
    assert_eq!(legacy.skipped, 0);

    // Resume to head 7: must start at 6 (not 5) so fragment 5 isn't duplicated.
    let url = serve(7, vec![]).await;
    let (mut stream_params, _rx) = params(&dir, 7, saved);
    stream_params.retry_sleep = Duration::from_millis(1);
    let second = download_stream(session_for(opts(2, false), &url, false), stream_params).await.unwrap();
    assert_eq!(second.state.fragments, 7);
    assert_output(&dir.join("out.f140.ts"), (0..8).filter(|sequence| *sequence != 2));
}
