use std::fs;
use std::path::Path;

use super::*;
use crate::download::DbSink;
use crate::mux::{self, MuxInput};
use crate::test_http::TestDir;

/// A finished audio download with a thumbnail in a temp folder, and its
/// state file.
fn downloaded(name: &str) -> (TestDir, OutputPlan, PathBuf) {
    let dir = TestDir::new(&format!("finish-{name}"));
    let final_dir = dir.path().to_path_buf();
    let temp_dir = final_dir.join("vid__1a2b");
    fs::create_dir_all(&temp_dir).unwrap();
    let plan = OutputPlan { final_dir: final_dir.clone(), file_name: "out".into(), temp_dir };
    let state_file = final_dir.join("vid.f140.state");
    fs::write(&state_file, b"{}").unwrap();
    fs::write(plan.temp(".f140.ts"), b"audio").unwrap();
    fs::write(plan.temp(".jpg"), b"thumbnail").unwrap();
    (dir, plan, state_file)
}

fn finish_of<'a>(opts: &'a Options, plan: &'a OutputPlan, state_file: &Path) -> Finish<'a> {
    let moved = |suffix: &str| Moved { temp: plan.temp(suffix), dest: plan.final_path(suffix) };
    let audio = plan.final_path(".f140.ts");
    let final_dir = &plan.final_dir;
    Finish {
        opts,
        plan,
        video_id: "vid",
        audio_ts: Some(moved(".f140.ts")),
        video_ts: Some(moved(".f299.ts")),
        thumbnail: Some(moved(".jpg")),
        description: None,
        mux_file: moved(".ffmpeg.txt"),
        mux: mux::ffmpeg_args(&MuxInput {
            audio: Some(&audio),
            video: None,
            thumbnail: None,
            mkv: false,
            metadata: None,
            out_dir: final_dir,
            file_name: "out",
        }),
        audio_mux: None,
        state_files: vec![state_file.to_path_buf()],
        audio_frags: Some(1),
        video_frags: None,
        keep_for_retry: None,
        keep_other_streams: false,
        recovered_nothing: false,
        earlier_name: None,
        saved: false,
        pending_exports: Vec::new(),
        interrupt: None,
        merge_confirmed: false,
    }
}

/// Ctrl-C with "keep the files": the downloaded data and thumbnail move
/// to the final folder, a file that was never created is skipped, and the
/// temp folder and state file stay only when kept for a retry.
#[tokio::test]
async fn cancel_keeping_files_moves_them_and_cleans_up() {
    for keep_for_retry in [None, Some(u64::MAX)] {
        let name = format!("cancel-keep-{}", keep_for_retry.is_some());
        let (_dir, plan, state_file) = downloaded(&name);
        if keep_for_retry.is_some() {
            fs::write(plan.temp(".f140.sqlite"), b"database").unwrap();
        }
        let opts = Options { merge_on_cancel: Action::DoNot, save_files_on_cancel: Action::Do, ..Default::default() };
        let mut finish = finish_of(&opts, &plan, &state_file);
        finish.keep_for_retry = keep_for_retry;

        assert_eq!(finish.on_cancel().await, Some(2), "{name}");
        assert_eq!(fs::read(plan.final_path(".f140.ts")).unwrap(), b"audio", "{name}");
        assert_eq!(fs::read(plan.final_path(".jpg")).unwrap(), b"thumbnail", "{name}");
        assert!(!plan.final_path(".f299.ts").exists(), "{name}");
        let kept = keep_for_retry.is_some();
        assert_eq!(plan.temp_dir.exists(), kept, "{name}");
        assert_eq!(state_file.exists(), kept, "{name}");
        assert_eq!(plan.temp(".f140.sqlite").exists(), kept, "{name}");
    }
}

/// A storage error after data was stored leaves the data and its state
/// where a later run resumes from; with nothing stored, both are removed.
#[tokio::test]
async fn storage_error_keeps_what_can_be_resumed() {
    let (_dir, plan, state_file) = downloaded("storage");
    let opts = Options::default();
    let mut finish = finish_of(&opts, &plan, &state_file);

    assert_eq!(finish.on_storage_error(true).await, 1);
    assert_eq!(fs::read(plan.temp(".f140.ts")).unwrap(), b"audio");
    assert!(state_file.exists());
    assert!(!plan.final_path(".f140.ts").exists());

    assert_eq!(finish.on_storage_error(false).await, 1);
    assert!(!plan.temp_dir.exists());
    assert!(!state_file.exists());
}

/// With the temp dir fallen back to `final_dir`, cleanup deletes only this
/// run's files: the databases after a merge, every temp file on discard.
#[tokio::test]
async fn cleanup_in_final_dir_deletes_only_our_files() {
    for merged in [true, false] {
        let (_dir, mut plan, state_file) = downloaded(&format!("final-dir-{merged}"));
        fs::remove_dir_all(&plan.temp_dir).unwrap();
        plan.temp_dir = plan.final_dir.clone();
        for suffix in [".f140.ts", ".f140.sqlite", ".f140.sqlite-wal", ".jpg", ".ffmpeg.txt"] {
            fs::write(plan.temp(suffix), b"x").unwrap();
        }
        fs::write(plan.final_dir.join("other.mp4"), b"x").unwrap();
        let opts = Options { write_mux_file: true, ..Default::default() };
        let mut finish = finish_of(&opts, &plan, &state_file);

        let code = if merged { finish.finish().await } else { finish.on_storage_error(false).await };
        assert_eq!(code, if merged { 0 } else { 1 }, "merged {merged}");
        assert!(!plan.temp(".f140.sqlite").exists(), "merged {merged}");
        assert!(!plan.temp(".f140.sqlite-wal").exists(), "merged {merged}");
        assert_eq!(plan.temp(".f140.ts").exists(), merged, "merged {merged}");
        assert_eq!(plan.temp(".jpg").exists(), merged, "merged {merged}");
        assert!(plan.final_dir.join("other.mp4").exists(), "merged {merged}");
    }
}

#[tokio::test]
async fn cancel_discard_skips_pending_sqlite_export() {
    let (_dir, plan, state_file) = downloaded("cancel-discard-db");
    fs::remove_file(plan.temp(".f140.ts")).unwrap();
    let pending = PendingExport::for_test(&plan.temp(".f140.sqlite"), plan.temp(".f140.ts")).await;
    let opts = Options {
        merge_on_cancel: Action::DoNot,
        save_files_on_cancel: Action::DoNot,
        save_state_on_cancel: Action::DoNot,
        ..Default::default()
    };
    let mut finish = finish_of(&opts, &plan, &state_file);
    finish.pending_exports.push(pending);

    assert_eq!(finish.on_cancel().await, Some(2));
    assert!(!plan.temp(".f140.ts").exists(), "discarded cancel must not export .ts");
    assert!(!plan.final_path(".f140.ts").exists());
    assert!(!plan.temp_dir.exists());
    assert!(!state_file.exists());
}

/// All files of a recording get the same free name, also in the commands,
/// so an earlier recording's files aren't replaced.
#[tokio::test]
async fn earlier_recordings_with_the_same_name_are_kept() {
    let (_dir, plan, state_file) = downloaded("same-name");
    fs::write(plan.temp(".f299.ts"), b"video").unwrap();
    let audio = plan.final_path(".f140.ts");
    let video = plan.final_path(".f299.ts");
    let main_mux = mux::ffmpeg_args(&MuxInput {
        audio: Some(&audio),
        video: Some(&video),
        thumbnail: None,
        mkv: false,
        metadata: None,
        out_dir: &plan.final_dir,
        file_name: "out",
    });
    let audio_mux = mux::ffmpeg_args(&MuxInput {
        audio: Some(&audio),
        video: None,
        thumbnail: None,
        mkv: false,
        metadata: None,
        out_dir: &plan.final_dir,
        file_name: "out",
    });
    let initial = mux::mux_file_contents("ffmpeg", &main_mux, Some(&audio_mux));
    fs::write(plan.temp(".ffmpeg.txt"), &initial).unwrap();
    // One earlier recording was merged; the next left its data.
    fs::write(plan.final_path(".m4a"), b"existing").unwrap();
    for number in 1..12 {
        fs::write(plan.final_path(&format!("-{number}.f140.ts")), b"existing").unwrap();
    }

    let opts = Options {
        write_mux_file: true,
        separate_audio: true,
        ffmpeg_path: "ffmpeg".into(),
        file_mode: 0o644,
        ..Default::default()
    };
    let mut finish = finish_of(&opts, &plan, &state_file);
    finish.mux = main_mux;
    finish.audio_mux = Some(audio_mux);

    assert_eq!(finish.finish().await, 0);
    let written = fs::read_to_string(plan.final_path("-12.ffmpeg.txt")).unwrap();
    let lines: Vec<&str> = written.lines().collect();
    assert_eq!(lines.len(), 2, "{written}");
    for part in ["out-12.f140.ts", "out-12.f299.ts", "out-12.mp4"] {
        assert!(lines[0].contains(part), "{part}: {written}");
    }
    assert!(lines[1].contains("out-12.f140.ts") && lines[1].contains("out-12.m4a"), "{written}");
    assert_eq!(fs::read(plan.final_path("-12.f140.ts")).unwrap(), b"audio");
    assert_eq!(fs::read(plan.final_path("-12.jpg")).unwrap(), b"thumbnail");
    assert_eq!(fs::read(plan.final_path("-1.f140.ts")).unwrap(), b"existing");
    assert!(!plan.final_path(".f140.ts").exists());
}

#[tokio::test]
async fn failed_second_sqlite_export_removes_first_exported_ts() {
    let (_dir, plan, state_file) = downloaded("export-partial-cleanup");
    fs::remove_file(plan.temp(".f140.ts")).unwrap();
    let first_out = plan.temp(".f140.ts");
    let blocked_out = plan.temp(".f299.ts");
    // A directory at the export target forces File::create to fail.
    fs::create_dir(&blocked_out).unwrap();
    let first = PendingExport::for_test(&plan.temp(".f140.sqlite"), first_out.clone()).await;
    let second = PendingExport::for_test(&plan.temp(".f299.sqlite"), blocked_out).await;

    let opts = Options::default();
    let mut finish = finish_of(&opts, &plan, &state_file);
    finish.pending_exports.push(first);
    finish.pending_exports.push(second);

    assert_eq!(finish.finish().await, 1);
    assert!(!first_out.exists(), "earlier exported .ts must be deleted when a later export fails");
    assert!(plan.temp(".f140.sqlite").exists());
    assert!(plan.temp(".f299.sqlite").exists());
    assert!(state_file.exists());
}

#[tokio::test]
async fn finish_skips_muxing_when_move_fails() {
    let (_dir, plan, state_file) = downloaded("move-fail-skip-mux");
    let opts = Options { ffmpeg_path: "nonexistent-ffmpeg-binary".into(), ..Default::default() };
    let mut finish = finish_of(&opts, &plan, &state_file);
    let no_folder = plan.final_dir.join("no-such-folder").join("out.jpg");
    finish.thumbnail = Some(Moved { temp: plan.temp(".jpg"), dest: no_folder });

    assert_eq!(finish.finish().await, 1);
    assert!(plan.temp(".f140.ts").exists(), "moved back, so a later run resumes it");
    assert!(state_file.exists(), "state file must remain intact after failed move");
    assert!(!finish.saved, "a later run must resume");
}

/// A failed mux after the data moved is still saved, also when it was kept
/// for retrying: the channel monitor must not download it again.
#[tokio::test]
async fn failed_mux_after_moving_counts_as_saved() {
    for keep_for_retry in [None, Some(u64::MAX)] {
        let name = format!("mux-fail-saved-{}", keep_for_retry.is_some());
        let (_dir, plan, state_file) = downloaded(&name);
        let opts = Options { ffmpeg_path: "nonexistent-ffmpeg-binary".into(), ..Default::default() };
        let mut finish = finish_of(&opts, &plan, &state_file);
        finish.keep_for_retry = keep_for_retry;

        assert_eq!(finish.finish().await, 1, "{name}");
        assert!(finish.saved, "{name}");
        assert_eq!(fs::read(plan.final_path(".f140.ts")).unwrap(), b"audio", "{name}");
        assert_eq!(state_file.exists(), keep_for_retry.is_some(), "{name}: state kept only for a retry");
    }
}

/// ffmpeg exits with 0 after stopping at data it can't read. The downloaded
/// data is then the only complete copy, so it stays.
#[tokio::test]
async fn output_cut_short_keeps_the_ts_files() {
    let (_dir, plan, state_file) = downloaded("cut-short");
    // Exits with 0 whatever the arguments, and writes nothing.
    let program = if cfg!(windows) { "cmd" } else { "true" };
    let opts = Options { ffmpeg_path: program.into(), ..Default::default() };
    fs::write(plan.temp(".f140.ts"), [0; 80_000]).unwrap();
    let mut finish = finish_of(&opts, &plan, &state_file);
    assert_eq!(finish.finish().await, 1);
    assert!(finish.saved, "the monitor must not download it again");
    assert_eq!(fs::metadata(plan.final_path(".f140.ts")).unwrap().len(), 80_000);

    // Sizes of real streams (12 fragments of 5 s each), then of cut ones.
    let output = plan.final_path(".mp4");
    let input = plan.final_path(".f299.ts");
    for (name, downloaded, muxed, cut) in [
        ("audio", 983_046, 971_258, false),
        ("144p", 518_182, 495_424, false),
        ("144p still picture", 132_201, 109_467, false),
        ("audio cut", 983_046, 700_000, true),
        ("144p cut", 518_182, 250_000, true),
    ] {
        fs::write(plan.final_path(".f299.ts"), vec![0; downloaded]).unwrap();
        fs::write(&output, vec![0; muxed]).unwrap();
        assert_eq!(merge::cut_short(&output, vec![input.clone()], 12).await, cut, "{name}");
    }
}

#[tokio::test]
async fn terminate_keeps_temp_files_and_state_files() {
    let (_dir, plan, state_file) = downloaded("terminate");
    let pending = PendingExport::for_test(&plan.temp(".f140.sqlite"), plan.temp(".f140.ts.exported")).await;
    let opts = Options::default();
    let mut finish = finish_of(&opts, &plan, &state_file);
    finish.pending_exports.push(pending);

    assert_eq!(finish.on_terminate().await, 143);
    assert!(plan.temp_dir.exists());
    assert_eq!(fs::read(plan.temp(".f140.ts")).unwrap(), b"audio");
    assert!(state_file.exists());
    assert!(!plan.temp(".f140.ts.exported").exists());
    assert!(!plan.final_path(".f140.ts").exists());
}

/// A retry that recovered nothing neither exports nor muxes a duplicate;
/// it keeps the data only while the URLs can still be retried. Without the
/// earlier output (moved, deleted, or another format asked for), it merges.
#[tokio::test]
async fn retry_that_recovered_nothing_skips_export_and_mux() {
    let opts = Options { ffmpeg_path: "nonexistent-ffmpeg-binary".into(), ..Default::default() };
    let (_dir, plan, state_file) = downloaded("recovered-nothing-gone");
    let pending = PendingExport::for_test(&plan.temp(".f140.sqlite"), plan.temp(".f140.ts.exported")).await;
    let mut finish = finish_of(&opts, &plan, &state_file);
    finish.recovered_nothing = true;
    finish.pending_exports.push(pending);
    finish.finish().await;
    assert!(plan.final_path(".f140.ts").exists(), "the earlier output is gone, so this run merges");

    for keep_for_retry in [None, Some(u64::MAX)] {
        let name = format!("recovered-nothing-{}", keep_for_retry.is_some());
        let (_dir, plan, state_file) = downloaded(&name);
        let pending = PendingExport::for_test(&plan.temp(".f140.sqlite"), plan.temp(".f140.ts.exported")).await;
        let mut finish = finish_of(&opts, &plan, &state_file);
        finish.recovered_nothing = true;
        finish.keep_for_retry = keep_for_retry;
        finish.pending_exports.push(pending);
        // The earlier output got a number, as another recording had the name.
        finish.earlier_name = Some("out-2".into());
        fs::write(plan.final_path("-2.m4a"), b"earlier").unwrap();

        assert_eq!(finish.finish().await, 1, "{name}");
        assert!(!plan.temp(".f140.ts.exported").exists(), "{name}: must not export SQLite");
        assert!(!plan.final_path(".f140.ts").exists(), "{name}: must not move files");
        let kept = keep_for_retry.is_some();
        assert_eq!(plan.temp_dir.exists(), kept, "{name}: temp dir kept only for a retry");
        assert_eq!(state_file.exists(), kept, "{name}: state file kept only for a retry");
    }
}

/// A signal after the download ended but before merging: the `.ts` just
/// exported from the database is deleted, and the rest stays for a resume.
#[tokio::test]
async fn signal_before_merging_keeps_the_resume() {
    for (code, expected) in [(130, 2), (143, 143)] {
        let name = format!("fresh-interrupt-{code}");
        let (_dir, plan, state_file) = downloaded(&name);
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
    }
}

#[tokio::test]
async fn zero_fragments_skip_mux_and_keep_only_what_a_retry_needs() {
    let ends = ["finish", "cancel", "terminate"];
    let cases = ends.iter().flat_map(|end| [(None, *end), (Some(u64::MAX), *end)]);
    for (keep_for_retry, end) in cases {
        let name = format!("zero-frags-{}-{end}", keep_for_retry.is_some());
        let (_dir, plan, state_file) = downloaded(&name);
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
            "terminate" => (Some(finish.on_terminate().await), 143),
            _ => (Some(finish.finish().await), 1),
        };
        assert_eq!(code, Some(expected), "{name}");
        assert!(!plan.temp(".f140.ts.exported").exists(), "{name}: must not export SQLite");
        assert!(!plan.final_path(".f140.ts").exists(), "{name}: must not move files");
        let kept = keep_for_retry.is_some();
        assert_eq!(plan.temp(".f140.sqlite").exists(), kept, "{name}: database kept for a retry");
        assert_eq!(plan.temp_dir.exists(), kept, "{name}: temp dir kept only for a retry");
        assert_eq!(state_file.exists(), kept, "{name}: state file kept only for a retry");
    }
}

#[tokio::test]
async fn keeps_temp_dir_when_other_kept_stream_was_skipped() {
    for cancel in [false, true] {
        let (_dir, plan, state_file) = downloaded(if cancel { "keep-other-cancel" } else { "keep-other-finish" });
        fs::write(plan.temp(".f140.sqlite"), b"processed-audio").unwrap();
        fs::write(plan.temp(".f140.sqlite-wal"), b"processed-wal").unwrap();
        fs::write(plan.temp(".f299.sqlite"), b"kept-video").unwrap();
        let opts = if cancel {
            Options {
                merge_on_cancel: Action::DoNot,
                save_files_on_cancel: Action::DoNot,
                save_state_on_cancel: Action::DoNot,
                ..Default::default()
            }
        } else {
            Options { write_mux_file: true, file_mode: 0o644, ..Default::default() }
        };
        let mut finish = finish_of(&opts, &plan, &state_file);
        finish.video_ts = None;
        finish.keep_other_streams = true;
        if cancel {
            assert_eq!(finish.on_cancel().await, Some(2));
        } else {
            assert_eq!(finish.finish().await, 0);
        }
        assert!(plan.temp_dir.exists(), "cancel {cancel}");
        assert!(!plan.temp(".f140.ts").exists(), "cancel {cancel}");
        assert!(!plan.temp(".f140.sqlite").exists(), "cancel {cancel}");
        assert!(!plan.temp(".f140.sqlite-wal").exists(), "cancel {cancel}");
        assert_eq!(fs::read(plan.temp(".f299.sqlite")).unwrap(), b"kept-video", "cancel {cancel}");
        assert_eq!(fs::read(plan.temp(".jpg")).unwrap(), b"thumbnail", "cancel {cancel}: kept for other stream");
        assert!(!state_file.exists(), "cancel {cancel}");
    }
}

/// Kept for retrying missing fragments: a copy of the thumbnail stays in
/// the temp folder for the next run, and the database records the merge.
#[tokio::test]
async fn kept_for_retry_keeps_a_thumbnail_copy() {
    for succeeded in [true, false] {
        let (_dir, plan, state_file) = downloaded(if succeeded { "retry-thumbnail" } else { "retry-mux-failed" });
        drop(DbSink::open(&plan.temp(".f140.sqlite"), 0o644).unwrap());
        let opts = if succeeded {
            Options { write_mux_file: true, write_thumbnail: true, file_mode: 0o644, ..Default::default() }
        } else {
            Options { ffmpeg_path: "ytarchive-rs-no-such-ffmpeg".into(), ..Default::default() }
        };
        let mut finish = finish_of(&opts, &plan, &state_file);
        finish.video_ts = None;
        finish.keep_for_retry = Some(u64::MAX);
        assert_eq!(finish.finish().await, if succeeded { 0 } else { 1 }, "succeeded {succeeded}");
        if succeeded {
            assert_eq!(fs::read(plan.final_path(".jpg")).unwrap(), b"thumbnail");
            assert_eq!(fs::read(plan.temp(".jpg")).unwrap(), b"thumbnail");
            assert!(state_file.exists());
        }
        let database = DbSink::open(&plan.temp(".f140.sqlite"), 0o644).unwrap();
        assert_eq!(database.meta("merged").unwrap().as_deref(), succeeded.then_some("1"), "succeeded {succeeded}");
    }
}
