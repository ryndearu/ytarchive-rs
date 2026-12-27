use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use super::*;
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

static NOT_INTERRUPTED: LazyLock<Interrupt> = LazyLock::new(|| Interrupt::for_test(0));

/// An `--ffmpeg-path` that exits with 0 whatever the arguments, and writes
/// nothing.
fn idle_ffmpeg(dir: &Path) -> String {
    if cfg!(windows) {
        let script = dir.join("ffmpeg.cmd");
        fs::write(&script, "@exit /b 0").unwrap();
        script.to_str().unwrap().to_string()
    } else {
        "true".into()
    }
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
        missing: PerType::default(),
        target_duration: 5,
        keep_for_retry: None,
        keep_other_streams: false,
        recovered_nothing: false,
        earlier_name: None,
        saved: false,
        pending_exports: Vec::new(),
        interrupt: &NOT_INTERRUPTED,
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
        let (dir, mut plan, state_file) = downloaded(&format!("final-dir-{merged}"));
        fs::remove_dir_all(&plan.temp_dir).unwrap();
        plan.temp_dir = plan.final_dir.clone();
        for suffix in [".f140.ts", ".f140.sqlite", ".f140.sqlite-wal", ".jpg"] {
            fs::write(plan.temp(suffix), b"x").unwrap();
        }
        fs::write(plan.final_dir.join("other.mp4"), b"x").unwrap();
        let opts = Options {
            ffmpeg_path: idle_ffmpeg(&dir),
            keep_ts_files: true,
            write_thumbnail: true,
            ..Default::default()
        };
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

/// All files of a recording get the same free name, also in the commands,
/// so an earlier recording's files aren't replaced.
#[tokio::test]
async fn earlier_recordings_with_the_same_name_are_kept() {
    let (dir, plan, state_file) = downloaded("same-name");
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
    // One earlier recording was merged; the next left its data.
    fs::write(plan.final_path(".m4a"), b"existing").unwrap();
    for number in 1..12 {
        fs::write(plan.final_path(&format!("-{number}.f140.ts")), b"existing").unwrap();
    }

    let opts = Options {
        separate_audio: true,
        keep_ts_files: true,
        write_thumbnail: true,
        ffmpeg_path: idle_ffmpeg(&dir),
        file_mode: 0o644,
        ..Default::default()
    };
    let mut finish = finish_of(&opts, &plan, &state_file);
    finish.mux = main_mux;
    finish.audio_mux = Some(audio_mux);

    assert_eq!(finish.finish().await, 0);
    let argument = |suffix: &str| plan.final_path(suffix).into_os_string();
    for suffix in ["-12.f140.ts", "-12.f299.ts", "-12.mp4"] {
        assert!(finish.mux.args.contains(&argument(suffix)), "{suffix}: {:?}", finish.mux.args);
    }
    let audio_args = &finish.audio_mux.as_ref().unwrap().args;
    assert!(audio_args.contains(&argument("-12.f140.ts")) && audio_args.contains(&argument("-12.m4a")));
    assert_eq!(fs::read(plan.final_path("-12.f140.ts")).unwrap(), b"audio");
    assert_eq!(fs::read(plan.final_path("-12.jpg")).unwrap(), b"thumbnail");
    assert_eq!(fs::read(plan.final_path("-1.f140.ts")).unwrap(), b"existing");
    assert!(!plan.final_path(".f140.ts").exists());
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

/// With the temp folder on another drive, a mux that fails leaves everything
/// for the usual way, which copies the data first.
#[tokio::test]
async fn failed_mux_from_the_temp_folder_changes_nothing() {
    let (dir, plan, state_file) = downloaded("mux-from-temp");
    let opts = Options { ffmpeg_path: idle_ffmpeg(&dir), ..Default::default() };
    fs::write(plan.temp(".f140.ts"), [0; 80_000]).unwrap();
    let mut finish = finish_of(&opts, &plan, &state_file);
    assert_eq!(finish.mux_directly(&mut None).await, None);
    assert!(!finish.saved && state_file.exists());
    assert!(plan.temp(".f140.ts").exists() && plan.temp(".jpg").exists());
    assert!(!plan.final_path(".f140.ts").exists() && !plan.final_path(".jpg").exists());
}

/// ffmpeg exits with 0 after stopping at data it can't read. The downloaded
/// data is then the only complete copy, so it stays.
#[tokio::test]
async fn output_cut_short_keeps_the_ts_files() {
    let (dir, plan, state_file) = downloaded("cut-short");
    let opts = Options { ffmpeg_path: idle_ffmpeg(&dir), ..Default::default() };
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
        assert_eq!(merge::cut_short(&output, vec![input.clone()], 0, 12).await, cut, "{name}");
    }
}
