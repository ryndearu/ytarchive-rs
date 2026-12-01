use std::fs;

use super::*;

/// A `.ts` resumed after YouTube stopped serving its next fragments starts
/// at the oldest one it still serves, counting the rest as skipped.
#[tokio::test]
async fn resumed_start_skips_expired_fragments() {
    let dir = std::env::temp_dir().join(format!("ytarchive-rs-sink-skip-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let data_file = dir.join("out.f140.ts");
    fs::write(&data_file, b"abc").unwrap();
    let state = DownloadState { start_frag: 0, fragments: 3, size: 3, ..Default::default() };
    let mut opened = open(false, &data_file, state, || 0, 0o644, false, "audio").await.unwrap();
    assert_eq!(opened.cur, 3);
    assert_eq!(opened.skip_before(10), Some((3, 7)));
    assert_eq!((opened.cur, opened.state.skipped), (10, 7));
    assert_eq!(opened.skip_before(5), None);
    let Sink::Ts(sink) = &mut opened.sink else { panic!("expected a .ts sink") };
    assert_eq!(sink.push(10, None).await.unwrap(), [Event::Gap(10)]);
    drop(opened);
    fs::remove_dir_all(&dir).unwrap();
}

/// A resumed database only reports expired fragments it doesn't hold.
#[tokio::test]
async fn resumed_database_skips_only_unstored_fragments() {
    let dir = std::env::temp_dir().join(format!("ytarchive-rs-sink-skip-db-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let data_file = dir.join("out.f140.ts");
    let database = DbSink::open_async(db_path(&data_file), 0o644).await.unwrap();
    let skip = HashSet::from([0, 1, 2, 4]);
    let mut opened = Opened { sink: Sink::Db(database, data_file), cur: 0, skip, state: DownloadState::default() };
    assert_eq!(opened.skip_before(3), None, "all stored");
    assert_eq!(opened.skip_before(6), Some((3, 2)), "3 and 5 lost");
    assert_eq!((opened.cur, opened.state.skipped), (6, 0));
    drop(opened);
    fs::remove_dir_all(&dir).unwrap();
}
