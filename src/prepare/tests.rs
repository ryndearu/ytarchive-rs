use super::*;
use crate::download::{DbSink, mark_merged};
use crate::types::{DownloadState, SavedDownload};

#[test]
fn finds_state_files_of_the_video() {
    let dir = std::env::temp_dir().join(format!("ytarchive-rs-kept-{}", std::process::id()));
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    fs::create_dir_all(&dir).unwrap();
    for name in ["abc.f299.state", "abc.f140.state", "abcd.f1.state", "abc.f140.state.bak", "abc.fx.state"] {
        fs::write(dir.join(name), b"{}").unwrap();
    }
    assert_eq!(state_itags(&dir, "abc"), [140, 299]);
    assert!(state_itags(&dir, "zzz").is_empty());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn prepared_from_kept_honors_stream_filters() {
    let dir = std::env::temp_dir().join(format!("ytarchive-rs-kept-filters-{}", std::process::id()));
    if dir.exists() {
        fs::remove_dir_all(&dir).unwrap();
    }
    let stream_dir = dir.join("stream");
    fs::create_dir_all(&stream_dir).unwrap();

    let saved = SavedDownload {
        video_id: "vid1".into(),
        label: "1080p60".into(),
        video_itag: Some(299),
        target_duration: 5,
        ..Default::default()
    };
    let download_json = serde_json::to_string(&saved).unwrap();
    // As an earlier audio-only retry leaves the audio database.
    let audio_only_saved = SavedDownload { label: "audio_only".into(), video_itag: None, ..saved };
    let audio_json = serde_json::to_string(&audio_only_saved).unwrap();
    let state_bytes = serde_json::to_vec(&DownloadState {
        start_frag: 0,
        fragments: 3,
        size: 100,
        temp_dir: stream_dir.clone(),
        ..Default::default()
    })
    .unwrap();

    for itag in [140u32, 299] {
        let db = DbSink::open(&stream_dir.join(format!("out.f{itag}.sqlite")), 0o644).unwrap();
        db.set_meta("download", if itag == 140 { &audio_json } else { &download_json }).unwrap();
        db.set_meta("head", "10").unwrap();
        let raw_url = format!("https://r.googlevideo.com/videoplayback?itag={itag}&noclen=1");
        db.save_urls(&[FragmentUrl::with_sq_param(&raw_url)]).unwrap();
        fs::write(dir.join(format!("vid1.f{itag}.state")), &state_bytes).unwrap();
    }
    // Only the audio stream was merged with all 3 fragments.
    mark_merged(&stream_dir.join("out.f140.sqlite"), 3).unwrap();
    mark_merged(&stream_dir.join("out.f299.sqlite"), 2).unwrap();

    let cases = [
        ("both", false, false, None, true, true, Some(299), "1080p60", false, false),
        ("video_only", true, false, None, false, true, Some(299), "1080p60", true, false),
        ("audio_only", false, true, None, true, false, None, "audio_only", true, true),
        ("audio quality", false, false, Some("audio_only"), true, false, None, "audio_only", true, true),
        ("audio or best", false, false, Some("audio/best"), true, true, Some(299), "1080p60", false, false),
    ];
    for (
        name,
        video_only,
        audio_only,
        quality,
        want_audio,
        want_video,
        want_itag,
        want_label,
        want_other,
        want_merged,
    ) in cases
    {
        let options = Options {
            recover_private: true,
            temp_dir: Some(dir.clone()),
            video_only,
            audio_only,
            quality: quality.map(String::from),
            ..Default::default()
        };
        let prepared = prepared_from_kept(&options, "vid1").unwrap_or_else(|| panic!("{name}: expected Some"));
        assert_eq!(prepared.sel.audio_url.is_some(), want_audio, "{name}");
        assert_eq!(prepared.sel.video_url.is_some(), want_video, "{name}");
        assert_eq!(prepared.sel.video_itag, want_itag, "{name}");
        assert_eq!(prepared.sel.label, want_label, "{name}");
        assert_eq!(prepared.kept_other_stream, want_other, "{name}");
        assert_eq!(prepared.merged_before, want_merged, "{name}");
    }

    // The same check while the stream can still be looked up.
    let state: DownloadState = serde_json::from_slice(&state_bytes).unwrap();
    let states = [state.clone(), state];
    assert!(merged_before(&states[..1], &[140]), "audio merged");
    assert!(!merged_before(&states, &[140, 299]), "video merged with fewer fragments");

    fs::remove_file(dir.join("vid1.f299.state")).unwrap();
    let audio_only =
        Options { recover_private: true, temp_dir: Some(dir.clone()), audio_only: true, ..Default::default() };
    let prepared = prepared_from_kept(&audio_only, "vid1").unwrap();
    assert!(!prepared.kept_other_stream);
    let video_only =
        Options { recover_private: true, temp_dir: Some(dir.clone()), video_only: true, ..Default::default() };
    assert!(prepared_from_kept(&video_only, "vid1").is_none());
    fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn direct_url_uses_only_metadata_overrides() {
    let options = Arc::new(Options {
        audio_only: true,
        metadata_overrides: vec![("title".into(), "Stream %(id)s".into())],
        ..Default::default()
    });
    let http = Http::new(&options, Default::default()).unwrap();
    let url = FragmentUrl::with_sq_param("https://r.googlevideo.com/videoplayback?itag=140&noclen=1");
    let input = InputUrl::GoogleVideo { id: "vid1".into(), itag: 140, url };
    let outcome = prepare(&options, &http, &CancellationToken::new(), &input, &HashSet::new()).await;
    let PrepareOutcome::Ready(prepared) = outcome else { panic!("expected Ready") };
    let expected: MetaInfo = [("title".to_string(), "Stream vid1".to_string())].into();
    assert_eq!(prepared.metadata, expected);
}

#[tokio::test]
async fn gvideo_selection_rejects_invalid_flag_without_prompting() {
    let options = Options { audio_url: Some("https://example.com/bad".into()), ..Default::default() };
    let input_url = FragmentUrl::with_sq_param("https://r.googlevideo.com/videoplayback?itag=299&noclen=1");
    assert!(gvideo_selection(&options, 299, input_url).await.is_none());
}
