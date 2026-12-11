use super::*;
use crate::test_http::TestDir;

/// Saves faster than the disk replace each other, and `finish` leaves the
/// newest one on disk.
#[tokio::test]
async fn finish_writes_the_newest_state() {
    let dir = TestDir::new("state-saver");
    let path = dir.join("abc.f140.state");
    let saver = StateSaver::start(path.clone(), 0o644);
    for fragments in 1..=1000 {
        saver.save(&DownloadState { fragments, ..Default::default() });
    }
    saver.finish().await;
    assert_eq!(load_state(&path).unwrap().fragments, 1000);
    assert!(!dir.join("abc.f140.state.tmp").exists(), "no temporary file is left");
}
