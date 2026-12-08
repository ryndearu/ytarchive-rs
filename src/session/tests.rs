use std::collections::HashMap;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use super::*;
use crate::error::Error;
use crate::test_http;
use crate::types::{DataType, FormatSelection, FragmentUrl, LiveStatus, Options, YtdlpExtraction};

fn session_with_audio_and_video() -> Arc<Session> {
    let opts = Arc::new(Options::default());
    let selection = FormatSelection {
        label: "1080p60".into(),
        codec: None,
        video_itag: Some(299),
        audio_url: Some(FragmentUrl::with_sq_param("https://old/a?itag=140&noclen=1")),
        video_url: Some(FragmentUrl::with_sq_param("https://old/v?itag=299&noclen=1")),
    };
    Session::new(opts, test_http::client(), CancellationToken::new(), None, &selection, true, 5)
}

#[test]
fn periodic_refresh_updates_urls_and_handles_finished_or_ended_streams() {
    for (case, finish_audio, update_video, live_status, expect_stop, expect_live, expect_new_video) in [
        ("partial", false, true, LiveStatus::IsLive, false, true, true),
        ("finished-audio", true, true, LiveStatus::IsLive, true, true, true),
        ("ended", false, false, LiveStatus::WasLive, true, false, false),
    ] {
        let session = session_with_audio_and_video();
        if finish_audio {
            session.set_finished(DataType::Audio);
        }
        let mut urls = HashMap::new();
        if update_video {
            urls.insert(299, FragmentUrl::with_sq_param("https://new/v?itag=299&noclen=1"));
        }
        let info = YtdlpExtraction { urls, live_status, ..Default::default() };
        assert_eq!(session.apply_periodic_refresh(Ok(info)), expect_stop, "{case}");
        assert_eq!(session.is_live(), expect_live, "{case}");
        assert_eq!(session.url(DataType::Audio).unwrap().for_seq(1), "https://old/a?itag=140&noclen=1&sq=1", "{case}");
        let expected_video = if expect_new_video {
            "https://new/v?itag=299&noclen=1&sq=1"
        } else {
            "https://old/v?itag=299&noclen=1&sq=1"
        };
        assert_eq!(session.url(DataType::Video).unwrap().for_seq(1), expected_video, "{case}");
    }
}

#[test]
fn periodic_refresh_failures() {
    let session = session_with_audio_and_video();
    assert!(!session.apply_periodic_refresh(Err(Error::Ytdlp("ERROR: timed out".into()))), "transient");
    assert!(session.is_live() && !session.is_unavailable(), "transient");
    assert!(session.apply_periodic_refresh(Err(Error::Ytdlp("ERROR: [youtube] x: Private video".into()))), "private");
    assert!(!session.is_live() && session.is_unavailable(), "private");
}
