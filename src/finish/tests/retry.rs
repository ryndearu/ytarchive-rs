//! Downloads kept for a `--recover-private` retry.

use std::fs;

use super::*;
use crate::download::DbSink;

/// A retry that recovered nothing neither exports nor muxes a duplicate;
/// it keeps the data only while the URLs can still be retried. Without the
/// earlier output (moved, deleted, or another format asked for), it merges.
#[tokio::test]
async fn retry_that_recovered_nothing_skips_export_and_mux() {
    let (plan, state_file) = downloaded("recovered-nothing-gone");
    let pending = PendingExport::for_test(&plan.temp(".f140.sqlite"), plan.temp(".f140.ts.exported")).await;
    let opts = Options { ffmpeg_path: "nonexistent-ffmpeg-binary".into(), ..Default::default() };
    let mut finish = finish_of(&opts, &plan, &state_file);
    finish.recovered_nothing = true;
    finish.pending_exports.push(pending);
    finish.finish().await;
    assert!(plan.final_path(".f140.ts").exists(), "the earlier output is gone, so this run merges");
    fs::remove_dir_all(&plan.final_dir).unwrap();

    for keep_for_retry in [None, Some(u64::MAX)] {
        let name = format!("recovered-nothing-{}", keep_for_retry.is_some());
        let (plan, state_file) = downloaded(&name);
        let pending = PendingExport::for_test(&plan.temp(".f140.sqlite"), plan.temp(".f140.ts.exported")).await;
        let mut finish = finish_of(&opts, &plan, &state_file);
        finish.recovered_nothing = true;
        finish.keep_for_retry = keep_for_retry;
        finish.pending_exports.push(pending);
        fs::write(&finish.mux.output, b"earlier").unwrap();

        assert_eq!(finish.finish().await, 1, "{name}");
        assert!(!plan.temp(".f140.ts.exported").exists(), "{name}: must not export SQLite");
        assert!(!plan.final_path(".f140.ts").exists(), "{name}: must not move files");
        let kept = keep_for_retry.is_some();
        assert_eq!(plan.temp_dir.exists(), kept, "{name}: temp dir kept only for a retry");
        assert_eq!(state_file.exists(), kept, "{name}: state file kept only for a retry");
        fs::remove_dir_all(&plan.final_dir).unwrap();
    }
}

/// Ctrl-C with "keep the files" while fragments can still be recovered
/// moves the files but keeps the database and state for a retry.
#[tokio::test]
async fn cancel_keeping_files_keeps_what_a_retry_needs() {
    let (plan, state_file) = downloaded("cancel-keep-retry");
    fs::write(plan.temp(".f140.sqlite"), b"database").unwrap();
    let opts = Options { merge_on_cancel: Action::DoNot, save_files_on_cancel: Action::Do, ..Default::default() };
    let mut finish = finish_of(&opts, &plan, &state_file);
    finish.keep_for_retry = Some(u64::MAX);

    assert_eq!(finish.on_cancel().await, Some(2));
    assert!(plan.final_path(".f140.ts").exists());
    assert!(plan.temp(".f140.sqlite").exists() && state_file.exists());
    fs::remove_dir_all(&plan.final_dir).unwrap();
}

/// A signal after the download ended but before merging: the `.ts` just
/// exported from the database is deleted, and the rest stays for a resume.
#[tokio::test]
async fn signal_before_merging_keeps_the_resume() {
    for (code, expected) in [(130, 2), (143, 143)] {
        let name = format!("fresh-interrupt-{code}");
        let (plan, state_file) = downloaded(&name);
        let pending = PendingExport::for_test(&plan.temp(".f140.sqlite"), plan.temp(".f140.ts.exported")).await;
        let interrupt = Interrupt::for_test(code);
        let opts = Options::default();
        let mut finish = finish_of(&opts, &plan, &state_file);
        finish.interrupt = Some(&interrupt);
        finish.pending_exports.push(pending);

        assert_eq!(finish.finish().await, expected, "{name}");
        assert!(!plan.temp(".f140.ts.exported").exists(), "{name}: export deleted");
        assert!(plan.temp(".f140.sqlite").exists() && state_file.exists(), "{name}: resume kept");
        assert!(!plan.final_path(".f140.ts").exists(), "{name}: nothing moved");
        fs::remove_dir_all(&plan.final_dir).unwrap();
    }
}

#[tokio::test]
async fn zero_fragments_skip_mux_and_keep_only_what_a_retry_needs() {
    // A Ctrl-C with --merge doesn't report a failure: nothing was asked for yet.
    let ends = ["finish", "cancel", "terminate"];
    let cases = ends.iter().flat_map(|end| [(None, *end), (Some(u64::MAX), *end)]);
    for (keep_for_retry, end) in cases {
        let name = format!("zero-frags-{}-{end}", keep_for_retry.is_some());
        let (plan, state_file) = downloaded(&name);
        let pending = PendingExport::for_test(&plan.temp(".f140.sqlite"), plan.temp(".f140.ts.exported")).await;
        let opts = Options {
            ffmpeg_path: "nonexistent-ffmpeg-binary".into(),
            merge_on_cancel: Action::Do,
            ..Default::default()
        };
        let mut finish = finish_of(&opts, &plan, &state_file);
        finish.audio_frags = Some(0);
        finish.video_frags = Some(0);
        finish.keep_for_retry = keep_for_retry;
        finish.pending_exports.push(pending);

        let (code, expected) = match end {
            "cancel" => (finish.on_cancel().await, 2),
            "terminate" => (Some(finish.on_terminate()), 143),
            _ => (Some(finish.finish().await), 1),
        };
        assert_eq!(code, Some(expected), "{name}");
        assert!(!plan.temp(".f140.ts.exported").exists(), "{name}: must not export SQLite");
        assert!(!plan.final_path(".f140.ts").exists(), "{name}: must not move files");
        let kept = keep_for_retry.is_some();
        assert_eq!(plan.temp(".f140.sqlite").exists(), kept, "{name}: database kept for a retry");
        assert_eq!(plan.temp_dir.exists(), kept, "{name}: temp dir kept only for a retry");
        assert_eq!(state_file.exists(), kept, "{name}: state file kept only for a retry");
        fs::remove_dir_all(&plan.final_dir).unwrap();
    }
}

#[tokio::test]
async fn keeps_temp_dir_when_other_kept_stream_was_skipped() {
    let (plan, state_file) = downloaded("keep-other-finish");
    fs::write(plan.temp(".f140.sqlite"), b"processed-audio").unwrap();
    fs::write(plan.temp(".f140.sqlite-wal"), b"processed-wal").unwrap();
    fs::write(plan.temp(".f299.sqlite"), b"kept-video").unwrap();
    let opts = Options { write_mux_file: true, file_mode: 0o644, ..Default::default() };
    let mut finish = finish_of(&opts, &plan, &state_file);
    finish.video_ts = None;
    finish.keep_other_streams = true;
    assert_eq!(finish.finish().await, 0);
    assert!(plan.temp_dir.exists());
    assert!(!plan.temp(".f140.ts").exists());
    assert!(!plan.temp(".f140.sqlite").exists());
    assert!(!plan.temp(".f140.sqlite-wal").exists());
    assert_eq!(fs::read(plan.temp(".f299.sqlite")).unwrap(), b"kept-video");
    assert_eq!(fs::read(plan.temp(".jpg")).unwrap(), b"thumbnail", "kept for the other stream's retry");
    assert!(!state_file.exists());
    fs::remove_dir_all(&plan.final_dir).unwrap();

    let (plan, state_file) = downloaded("keep-other-cancel");
    fs::write(plan.temp(".f140.sqlite"), b"processed-audio").unwrap();
    fs::write(plan.temp(".f140.sqlite-wal"), b"processed-wal").unwrap();
    fs::write(plan.temp(".f299.sqlite"), b"kept-video").unwrap();
    let opts = Options {
        merge_on_cancel: Action::DoNot,
        save_files_on_cancel: Action::DoNot,
        save_state_on_cancel: Action::DoNot,
        ..Default::default()
    };
    let mut finish = finish_of(&opts, &plan, &state_file);
    finish.video_ts = None;
    finish.keep_other_streams = true;
    assert_eq!(finish.on_cancel().await, Some(2));
    assert!(plan.temp_dir.exists());
    assert!(!plan.temp(".f140.ts").exists());
    assert!(!plan.temp(".f140.sqlite").exists());
    assert!(!plan.temp(".f140.sqlite-wal").exists());
    assert_eq!(fs::read(plan.temp(".jpg")).unwrap(), b"thumbnail", "kept for the other stream's retry");
    assert_eq!(fs::read(plan.temp(".f299.sqlite")).unwrap(), b"kept-video");
    assert!(!state_file.exists());
    fs::remove_dir_all(&plan.final_dir).unwrap();
}

/// Kept for retrying missing fragments: a copy of the thumbnail stays in
/// the temp folder for the next run, and the database records the merge.
#[tokio::test]
async fn kept_for_retry_keeps_a_thumbnail_copy() {
    let (plan, state_file) = downloaded("retry-thumbnail");
    drop(DbSink::open(&plan.temp(".f140.sqlite"), 0o644).unwrap());
    let opts = Options { write_mux_file: true, write_thumbnail: true, file_mode: 0o644, ..Default::default() };
    let mut finish = finish_of(&opts, &plan, &state_file);
    finish.video_ts = None;
    finish.keep_for_retry = Some(u64::MAX);
    assert_eq!(finish.finish().await, 0);
    assert_eq!(fs::read(plan.final_path(".jpg")).unwrap(), b"thumbnail");
    assert_eq!(fs::read(plan.temp(".jpg")).unwrap(), b"thumbnail");
    assert!(state_file.exists());
    let database = DbSink::open(&plan.temp(".f140.sqlite"), 0o644).unwrap();
    assert_eq!(database.meta("merged").unwrap().as_deref(), Some("1"));
    drop(database);
    fs::remove_dir_all(&plan.final_dir).unwrap();

    // A failed mux isn't a merge: the next retry must mux again.
    let (plan, state_file) = downloaded("retry-mux-failed");
    drop(DbSink::open(&plan.temp(".f140.sqlite"), 0o644).unwrap());
    let opts = Options { ffmpeg_path: "ytarchive-rs-no-such-ffmpeg".into(), ..Default::default() };
    let mut finish = finish_of(&opts, &plan, &state_file);
    finish.video_ts = None;
    finish.keep_for_retry = Some(u64::MAX);
    assert_eq!(finish.finish().await, 1);
    let database = DbSink::open(&plan.temp(".f140.sqlite"), 0o644).unwrap();
    assert_eq!(database.meta("merged").unwrap(), None);
    drop(database);
    fs::remove_dir_all(&plan.final_dir).unwrap();
}
