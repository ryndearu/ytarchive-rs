use std::fs;

use rusqlite::Connection;

use super::*;
use crate::error::Error;
use crate::types::StorageMode;

pub(super) fn sqlite_opts(threads: usize) -> Options {
    Options { storage: StorageMode::Sqlite, ..opts(threads, true) }
}

#[tokio::test]
async fn sqlite_resume_fills_gap() {
    // The second run also has a new title: the database follows the name.
    for (old_name, new_name) in [("out", "out"), ("old-title", "new-title")] {
        let dir = temp_dir(&format!("sqlite-resume-{new_name}"));

        // First run: fragment 3 always fails and is skipped.
        let url = serve(10, vec![3]).await;
        let (mut stream_params, _rx) = params(&dir, 10, DownloadState::default());
        stream_params.data_file = dir.join(format!("{old_name}.f140.ts"));
        let first = download_stream(session_for(sqlite_opts(2), &url, false), stream_params).await.unwrap();
        assert_eq!(first.skipped, [3]);
        assert_eq!(first.state.fragments, 9);
        assert!(dir.join(format!("{old_name}.f140.sqlite")).exists());
        // Dropping PendingExport closes the DB without exporting yet.
        drop(first.pending_export);
        assert!(
            !fs::read_dir(&dir).unwrap().any(|entry| entry.unwrap().file_name().to_string_lossy().contains(".frag"))
        );

        // Second run against a healthy server resumes from the saved state and
        // only needs the missing fragment.
        let url = serve(10, vec![]).await;
        let saved = load_state(&dir.join("out.f140.state")).unwrap();
        let (mut stream_params, mut receiver) = params(&dir, 10, saved);
        stream_params.data_file = dir.join(format!("{new_name}.f140.ts"));
        let second = download_stream(session_for(sqlite_opts(2), &url, false), stream_params).await.unwrap();
        assert!(second.skipped.is_empty());
        assert_eq!(second.state.fragments, 10);
        // The 9 stored fragments, then only the gap downloaded again.
        assert_eq!(progress_counts(&mut receiver), [9, 1]);
        assert!(old_name == new_name || !dir.join(format!("{old_name}.f140.sqlite")).exists());
        assert!(dir.join(format!("{new_name}.f140.sqlite")).exists());

        second.pending_export.unwrap().export().await.unwrap();
        assert_output(&dir.join(format!("{new_name}.f140.ts")), 0..10);
    }
}

#[tokio::test]
async fn sqlite_mid_download_write_failure_resumes_cleanly() {
    let dir = temp_dir("sqlite-full-resume");
    let database_path = dir.join("out.f140.sqlite");
    stored_database(&database_path, []).await;
    fail_inserts(&database_path, "WHEN NEW.seq >= 3");

    // First run stores fragments 0..3, then fails on fragment 3.
    let url = serve(6, vec![]).await;
    let session = session_for(sqlite_opts(1), &url, false);
    let (stream_params, _rx) = params(&dir, 6, DownloadState::default());
    let err = download_stream(session.clone(), stream_params).await.unwrap_err();
    assert!(matches!(err, Error::Sqlite(_)), "{err}");
    assert!(session.is_stopping());
    assert!(!dir.join("out.f140.ts").exists(), "failed download must not export .ts");
    let saved = load_state(&dir.join("out.f140.state")).unwrap();
    assert_eq!(saved.fragments, 3);

    // Space freed: drop the trigger and resume; only fragments 3..6 are fetched.
    let conn = Connection::open(&database_path).unwrap();
    conn.execute_batch("DROP TRIGGER fail_insert;").unwrap();
    drop(conn);

    let (stream_params, mut receiver) = params(&dir, 6, saved);
    let resumed = download_stream(session_for(sqlite_opts(1), &url, false), stream_params).await.unwrap();
    assert_eq!(resumed.state.fragments, 6);
    assert_eq!(progress_counts(&mut receiver), [3, 1, 1, 1]);

    resumed.pending_export.unwrap().export().await.unwrap();
    assert_output(&dir.join("out.f140.ts"), 0..6);
}
