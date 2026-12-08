use super::*;
use crate::test_http::TestDir;

#[tokio::test]
async fn writes_with_mode() {
    let dir = TestDir::new("fs");
    let file = dir.join("x.bin");
    write_file_with_mode(&file, b"hello", 0o600).await.unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"hello");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    }
}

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
        use std::os::unix::fs::PermissionsExt;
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
fn move_replaces_the_destination_and_skips_a_missing_source() {
    let dir = TestDir::new("move");
    let (source, destination) = (dir.join("a.ts"), dir.join("b.ts"));
    fs::write(&source, b"data").unwrap();
    fs::write(&destination, b"stale").unwrap();
    let cancel = CancellationToken::new();
    try_move(&source, &destination, 0o644, &cancel).unwrap();
    assert!(!source.exists());
    assert_eq!(fs::read(&destination).unwrap(), b"data");
    try_move(&source, &destination, 0o644, &cancel).unwrap();
    assert_eq!(fs::read(&destination).unwrap(), b"data");
}
