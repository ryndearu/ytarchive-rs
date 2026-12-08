use std::fs;

use super::*;
use crate::test_http::TestDir;
use crate::types::{FragData, FragmentMime};

fn frag(seq: u64, body: &[u8]) -> Fragment {
    Fragment {
        seq,
        x_head_seqnum: None,
        data: FragData::Memory(bytes::Bytes::copy_from_slice(body)),
        mime_type: FragmentMime::VideoWebm,
    }
}

#[tokio::test]
async fn stores_out_of_order_and_exports_in_order() {
    let dir = TestDir::new("db");
    let database_path = db_path(&dir.join("x.f140.ts"));
    assert!(database_path.ends_with("x.f140.sqlite"));

    let mut sink = DbSink::open(&database_path, 0o644).unwrap();
    for seq in [3u64, 1, 2] {
        let events = sink.push(seq, Some(frag(seq, format!("<{seq}>").as_bytes()))).await.unwrap();
        assert!(matches!(events[..], [Event::Wrote(3)]));
    }
    assert!(matches!(sink.push(4, None).await.unwrap()[..], [Event::Gap(4)]));
    drop(sink);

    // Reopen: data persisted, duplicates replaced.
    let mut sink = DbSink::open(&database_path, 0o644).unwrap();
    assert_eq!(sink.stored_async().await.unwrap(), HashSet::from([1, 2, 3]));
    sink.push(2, Some(frag(2, b"<2>"))).await.unwrap();
    assert_eq!(sink.stored_and_size_async().await.unwrap(), (HashSet::from([1, 2, 3]), 9));

    let out = dir.join("x.f140.ts");
    assert_eq!(sink.export(&out, 0o644).unwrap(), (3, 9));
    assert_eq!(fs::read(&out).unwrap(), b"<1><2><3>");

    let first = FragmentUrl::with_sq_param("https://a/videoplayback?itag=140");
    let second = FragmentUrl::with_sq_param("https://b/videoplayback?itag=140");
    sink.save_urls(&[first.clone(), second.clone()]).unwrap();
    sink.save_urls(std::slice::from_ref(&first)).unwrap();
    assert_eq!(sink.urls().unwrap(), [first, second]);
    assert_eq!(sink.meta("head").unwrap(), None);
    sink.set_meta("head", "9").unwrap();
    sink.set_meta("head", "10").unwrap();
    assert_eq!(sink.meta("head").unwrap().as_deref(), Some("10"));
}

#[tokio::test]
async fn export_strips_boxes_from_small_and_streamed_rows() {
    fn mp4_box(name: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        [&((payload.len() + 8) as u32).to_be_bytes()[..], name, payload].concat()
    }
    let large: Vec<u8> = (0..3 * 1024 * 1024 + 7).map(|index| (index % 251) as u8).collect();
    let small = [mp4_box(b"ftyp", b"iso6"), mp4_box(b"sidx", b"s"), mp4_box(b"mdat", b"first")].concat();
    let big =
        [mp4_box(b"ftyp", b"iso6"), mp4_box(b"sidx", b"s"), mp4_box(b"moof", b"m"), mp4_box(b"mdat", &large)].concat();
    let dir = TestDir::new("db-stream");
    let mut sink = DbSink::open(&dir.join("x.sqlite"), 0o644).unwrap();
    for (seq, body) in [(1, &small), (2, &big)] {
        let fragment = Fragment { mime_type: FragmentMime::VideoMp4, ..frag(seq, body) };
        sink.push(seq, Some(fragment)).await.unwrap();
    }

    let out = dir.join("x.ts");
    let expected =
        [mp4_box(b"ftyp", b"iso6"), mp4_box(b"mdat", b"first"), mp4_box(b"moof", b"m"), mp4_box(b"mdat", &large)]
            .concat();
    assert_eq!(sink.export(&out, 0o644).unwrap(), (2, expected.len() as u64));
    assert!(fs::read(&out).unwrap() == expected);
}

#[tokio::test]
async fn empty_meta_update_keeps_saved_meta() {
    let dir = TestDir::new("db-meta");
    let mut sink = DbSink::open(&dir.join("x.f140.sqlite"), 0o644).unwrap();
    let url = FragmentUrl::with_sq_param("https://r1/videoplayback?itag=140");

    sink.push_with_meta(1, Some(frag(1, b"<1>")), MetaUpdate { head: Some(42), urls: vec![url.clone()] })
        .await
        .unwrap();
    sink.push_with_meta(2, Some(frag(2, b"<2>")), MetaUpdate::default()).await.unwrap();
    assert_eq!(sink.meta("head").unwrap().as_deref(), Some("42"));
    assert_eq!(sink.urls().unwrap(), [url]);
}

#[test]
fn read_kept_recovers_wal_without_shm() {
    let base = TestDir::new("db-wal");
    let live_dir = base.join("live");
    let crash_dir = base.join("crash");
    fs::create_dir_all(&live_dir).unwrap();
    fs::create_dir_all(&crash_dir).unwrap();

    let db = live_dir.join("stream.f140.sqlite");
    let sink = DbSink::open(&db, 0o644).unwrap();
    let saved = SavedDownload { video_id: "vid123".into(), target_duration: 5, ..Default::default() };
    sink.set_meta("download", &serde_json::to_string(&saved).unwrap()).unwrap();
    sink.set_meta("head", "42").unwrap();
    let url = FragmentUrl::with_sq_param("https://r.googlevideo.com/v?itag=140&noclen=1");
    sink.save_urls(std::slice::from_ref(&url)).unwrap();

    // Copy the DB and its uncheckpointed -wal without -shm (simulating a crash).
    fs::copy(&db, crash_dir.join("stream.f140.sqlite")).unwrap();
    fs::copy(wal_path(&db), crash_dir.join("stream.f140.sqlite-wal")).unwrap();
    drop(sink);

    let kept = read_kept(&crash_dir, 140).expect("should recover kept metadata from WAL");
    assert_eq!(kept.info.video_id, "vid123");
    assert_eq!(kept.head, Some(42));
    assert_eq!(kept.urls, [url]);
}
