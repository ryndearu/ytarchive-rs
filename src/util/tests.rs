#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::test_http::TestDir;

#[test]
fn atomic_write_replaces_and_leaves_no_temp_file() {
    let dir = TestDir::new("atomic");
    let file = dir.join("x.state");
    write_atomic(&file, b"old", 0o644).unwrap();
    write_atomic(&file, b"new", 0o644).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"new");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    #[cfg(unix)]
    {
        write_atomic(&file, b"newer", 0o600).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    }

    // A failed write keeps the old contents and leaves no temp file.
    let blocked = dir.join("y.state");
    fs::create_dir(dir.join("y.state.tmp")).unwrap();
    fs::write(&blocked, b"old").unwrap();
    assert!(write_atomic(&blocked, b"new", 0o644).is_err());
    assert_eq!(fs::read(&blocked).unwrap(), b"old");
}

#[test]
fn files_move_together_or_not_at_all() {
    let dir = TestDir::new("move");
    let (audio, video, missing) = (dir.join("a.ts"), dir.join("v.ts"), dir.join("missing.ts"));
    fs::write(&audio, b"audio").unwrap();
    fs::write(&video, b"video").unwrap();
    let (moved_audio, moved_video) = (dir.join("a-moved.ts"), dir.join("v-moved.ts"));
    let cancel = CancellationToken::new();

    let no_folder = dir.join("no-such-folder").join("v.ts");
    let failing = [(audio.clone(), moved_audio.clone()), (video.clone(), no_folder)];
    assert!(move_together(&failing, 0o644, &cancel).is_err());
    assert_eq!(fs::read(&audio).unwrap(), b"audio", "moved back");
    assert!(!moved_audio.exists());

    let files = [(audio.clone(), moved_audio.clone()), (missing, dir.join("m.ts")), (video, moved_video.clone())];
    move_together(&files, 0o644, &cancel).unwrap();
    assert!(!audio.exists());
    assert_eq!(fs::read(&moved_audio).unwrap(), b"audio");
    assert_eq!(fs::read(&moved_video).unwrap(), b"video");
}
