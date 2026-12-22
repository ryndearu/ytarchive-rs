//! A kept download is run again after its stream can no longer be looked up
//! (it went private, or its live download is gone). With --recover-private,
//! when a download ends with fragments missing, its database is kept with the
//! stream info and the download URLs (see `Finish::keep_for_retry`); running
//! the same command again finds it through the state files and retries only
//! the missing fragments, while the URLs still work.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::console::{explain, get_user_input};
use crate::download::{EarlierMerge, KeptStream, read_kept, read_state};
use crate::error::Error;
use crate::formats::parse_quality_selection;
use crate::http::Http;
use crate::input_url::{InputUrl, parse_gvideo_url};
use crate::output::state_file;
use crate::stream_meta::apply_metadata;
use crate::types::{
    AUDIO_ITAG, DEFAULT_TARGET_DURATION_SECS, DataType, DownloadState, FormatInfo, FormatSelection, FragmentUrl,
    MetaInfo, Options, new_format_info,
};
use crate::video_info::Extractor;
use crate::{log_error, log_general, log_warn};

pub struct Prepared {
    /// `None` for direct googlevideo URLs.
    pub extractor: Option<Extractor>,
    pub sel: FormatSelection,
    pub video_id: String,
    pub live: bool,
    pub last_sq: Option<u64>,
    pub target_duration: u32,
    pub format_info: FormatInfo,
    pub metadata: MetaInfo,
    pub thumbnail_url: String,
    /// Rebuilt from a kept download because the stream can no longer be
    /// looked up; missing fragments go straight to recovery.
    pub unavailable: bool,
    /// Another stream's kept database remains in the temp dir (excluded by
    /// `--no-audio`/`--no-video`), so cleanup must not delete that folder.
    pub kept_other_stream: bool,
}

pub enum PrepareOutcome {
    Ready(Box<Prepared>),
    /// Resolved to a stream in `skip_ids`: recorded or being recorded.
    Skipped,
    /// Nothing downloadable was found (already logged). `id`: the stream's ID
    /// once one was resolved, so `--monitor-channel` counts the failure.
    /// `transient`: the lookup failed on an error that may pass.
    Failed {
        id: Option<String>,
        transient: bool,
    },
}

pub async fn prepare(
    opts: &Arc<Options>,
    http: &Http,
    cancel: &CancellationToken,
    input: &InputUrl,
    skip_ids: &HashSet<String>,
) -> PrepareOutcome {
    if let InputUrl::GoogleVideo(gvideo) = input {
        let Some(sel) = gvideo_selection(opts, gvideo.itag, gvideo.url.clone()).await else {
            return PrepareOutcome::Failed { id: None, transient: false };
        };
        let mut format_info = new_format_info();
        format_info.insert("id".into(), gvideo.id.clone());
        format_info.insert("url".into(), input.page_url());
        // No page to take defaults from: only what the user gave.
        let overrides: MetaInfo = opts.metadata_overrides.iter().cloned().collect();
        let metadata = apply_metadata(&overrides, &format_info);
        return PrepareOutcome::Ready(Box::new(Prepared {
            extractor: None,
            sel,
            video_id: gvideo.id.clone(),
            live: false,
            last_sq: None,
            target_duration: DEFAULT_TARGET_DURATION_SECS,
            format_info,
            metadata,
            thumbnail_url: String::new(),
            unavailable: false,
            kept_other_stream: false,
        }));
    }

    let mut extractor = Extractor::new(opts.clone(), http.clone(), cancel.clone(), input, skip_ids);
    let Some(sel) = extractor.get_video_info().await else {
        return if extractor.skipped_already_recorded {
            PrepareOutcome::Skipped
        } else {
            // A failure that may pass doesn't count against the stream.
            let transient = extractor.transient_failure;
            PrepareOutcome::Failed { id: Some(extractor.video_id).filter(|id| !id.is_empty() && !transient), transient }
        };
    };
    PrepareOutcome::Ready(Box::new(Prepared {
        sel,
        video_id: extractor.video_id.clone(),
        live: extractor.live,
        last_sq: extractor.last_sq,
        target_duration: extractor.target_duration,
        format_info: std::mem::take(&mut extractor.format_info),
        metadata: std::mem::take(&mut extractor.metadata),
        thumbnail_url: std::mem::take(&mut extractor.thumbnail),
        unavailable: false,
        kept_other_stream: false,
        extractor: Some(extractor),
    }))
}

async fn prompt_url(data_type: DataType) -> Option<(FragmentUrl, u32)> {
    loop {
        let raw = get_user_input(&format!("Please enter the {} url, or nothing to skip: ", data_type.as_str())).await;
        if raw.is_empty() {
            return None;
        }
        match parse_gvideo_url(&raw, data_type) {
            Ok(video) => return Some(video),
            Err(error) => explain(&error.to_string()),
        }
    }
}

fn from_flag(raw: Option<&str>, data_type: DataType) -> Result<Option<(FragmentUrl, u32)>, Error> {
    raw.map(|value| {
        parse_gvideo_url(value, data_type).inspect_err(|error| log_error!("--{}-url: {error}", data_type.as_str()))
    })
    .transpose()
}

/// Prompts for the other stream's URL if only one was given.
async fn gvideo_selection(opts: &Options, input_itag: u32, input_url: FragmentUrl) -> Option<FormatSelection> {
    let mut audio = from_flag(opts.audio_url.as_deref(), DataType::Audio).ok()?;
    let mut video = from_flag(opts.video_url.as_deref(), DataType::Video).ok()?;
    if input_itag == AUDIO_ITAG {
        audio.get_or_insert((input_url, input_itag));
    } else {
        video.get_or_insert((input_url, input_itag));
    }

    if audio.is_none() && !opts.video_only {
        audio = prompt_url(DataType::Audio).await;
    }
    if video.is_none() && !opts.audio_only {
        video = prompt_url(DataType::Video).await;
    }
    if opts.video_only {
        audio = None;
    }
    if opts.audio_only {
        video = None;
    }
    if audio.is_none() && video.is_none() {
        log_error!("Neither an audio nor a video URL was given.");
        return None;
    }
    Some(FormatSelection {
        label: String::new(),
        codec: None,
        video_itag: video.as_ref().map(|pair| pair.1),
        audio_url: audio.map(|pair| pair.0),
        video_url: video.map(|pair| pair.0),
    })
}

fn state_itags(dir: &Path, video_id: &str) -> Vec<u32> {
    let prefix = format!("{video_id}.f");
    let Ok(entries) = fs::read_dir(if dir.as_os_str().is_empty() { Path::new(".") } else { dir }) else {
        return Vec::new();
    };
    let mut itags: Vec<u32> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            name.to_str()?.strip_prefix(&prefix)?.strip_suffix(".state")?.parse().ok()
        })
        .collect();
    itags.sort_unstable();
    itags
}

/// A retried kept download of `video_id`: every stream (`states` in `itags`
/// order) was merged by an earlier run with at least the fragments its state
/// counts, into the same output. Returns that merge with the fragments of
/// all streams, which recovering nothing more leaves complete.
pub fn merged_before(states: &[DownloadState], itags: &[u32], video_id: &str) -> Option<EarlierMerge> {
    let mut whole: Option<EarlierMerge> = None;
    for (state, &itag) in states.iter().zip(itags) {
        if state.fragments == 0 || !state.temp_dir.is_dir() {
            return None;
        }
        let mut merged = read_kept(&state.temp_dir, itag)
            .filter(|kept_stream| kept_stream.info.video_id == video_id)?
            .merged
            .filter(|merged| merged.fragments >= state.fragments)?;
        if let Some(others) = whole {
            if others.name != merged.name {
                return None;
            }
            merged.fragments += others.fragments;
        }
        whole = Some(merged);
    }
    whole
}

/// Rebuilds what `download` needs from a download of `video_id` that was
/// kept for retrying. `None` if there is none, or without --recover-private.
pub fn prepared_from_kept(opts: &Options, video_id: &str) -> Option<Prepared> {
    if !opts.recover_private {
        return None;
    }
    let dir = opts.temp_dir.clone().unwrap_or_default();
    let mut kept: Vec<(u32, KeptStream)> = Vec::new();
    let mut temp_dir = PathBuf::new();
    for itag in state_itags(&dir, video_id) {
        let path = state_file(opts, video_id, itag);
        let state = match read_state(&path) {
            Ok(Some(state)) => state,
            Ok(None) => continue,
            Err(error) => {
                log_warn!("Could not read {} ({error}); not retrying from it.", path.display());
                continue;
            }
        };
        if state.fragments == 0 || !state.temp_dir.is_dir() {
            continue;
        }
        if let Some(kept_stream) = read_kept(&state.temp_dir, itag).filter(|found| found.info.video_id == video_id) {
            temp_dir = state.temp_dir;
            kept.push((itag, kept_stream));
        }
    }
    let mut info = kept.first()?.1.info.clone();
    // The newest URL of each stream; recovery tries the others too.
    let url = |itag: u32| {
        kept.iter()
            .find(|(kept_itag, _)| *kept_itag == itag)
            .and_then(|(_, kept_stream)| kept_stream.urls.last().cloned())
    };
    let audio_url = (!opts.video_only).then(|| url(AUDIO_ITAG)).flatten();
    // A quality of only `audio`/`audio_only` asks for no video, like --no-video.
    let audio_quality = opts.quality.as_deref().is_some_and(|quality| {
        let selections = parse_quality_selection(quality);
        !selections.is_empty()
            && selections.iter().all(|selection| matches!(selection.as_str(), "audio" | "audio_only"))
    });
    // From the video stream's own database: an audio-only retry rewrites the
    // audio one without the video itag.
    let kept_video = kept
        .iter()
        .find(|(itag, _)| *itag != AUDIO_ITAG)
        .map(|(itag, kept_stream)| (*itag, kept_stream.info.label.clone()));
    let video_url =
        (!opts.audio_only && !audio_quality).then(|| kept_video.as_ref().and_then(|(itag, _)| url(*itag))).flatten();
    if audio_url.is_none() && video_url.is_none() {
        return None;
    }
    let video_itag = video_url.as_ref().and(kept_video.as_ref().map(|(itag, _)| *itag));
    let kept_other_stream =
        kept.iter().any(|(itag, _)| !((*itag == AUDIO_ITAG && audio_url.is_some()) || Some(*itag) == video_itag));
    log_general!(
        "The stream can no longer be looked up; retrying the missing fragments of the download kept in {}",
        temp_dir.display()
    );
    let sel = FormatSelection {
        label: match &kept_video {
            Some((_, label)) if video_url.is_some() => label.clone(),
            _ => "audio_only".into(),
        },
        codec: None,
        video_itag,
        audio_url,
        video_url,
    };
    // Older databases lack these keys.
    sel.describe(&mut info.format_info);
    Some(Prepared {
        extractor: None,
        sel,
        video_id: video_id.to_string(),
        live: false,
        last_sq: kept.iter().filter_map(|(_, kept_stream)| kept_stream.head).max(),
        target_duration: info.target_duration,
        format_info: info.format_info,
        metadata: info.metadata,
        thumbnail_url: info.thumbnail_url,
        unavailable: true,
        kept_other_stream,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::download::{DbSink, mark_merged};
    use crate::test_http::TestDir;
    use crate::types::{DownloadState, SavedDownload};

    #[test]
    fn prepared_from_kept_honors_stream_filters() {
        let dir = TestDir::new("kept-filters");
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
        // Stray state files for other videos or invalid suffixes are ignored.
        for stray in ["vid10.f1.state", "vid1.f140.state.bak", "vid1.fx.state"] {
            fs::write(dir.join(stray), b"{}").unwrap();
        }
        // Only the audio stream was merged with all 3 fragments.
        let merge = |fragments, name: &str| EarlierMerge { fragments, name: Some(name.into()) };
        mark_merged(&stream_dir.join("out.f140.sqlite"), &merge(3, "out")).unwrap();
        mark_merged(&stream_dir.join("out.f299.sqlite"), &merge(2, "out")).unwrap();

        let cases = [
            ("both", false, false, None, true, true, Some(299), "1080p60", false),
            ("video_only", true, false, None, false, true, Some(299), "1080p60", true),
            ("audio_only", false, true, None, true, false, None, "audio_only", true),
            ("audio quality", false, false, Some("audio_only"), true, false, None, "audio_only", true),
            ("audio or best", false, false, Some("audio/best"), true, true, Some(299), "1080p60", false),
        ];
        for (name, video_only, audio_only, quality, want_audio, want_video, want_itag, want_label, want_other) in cases
        {
            let options = Options {
                recover_private: true,
                temp_dir: Some(dir.path().to_path_buf()),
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
            assert_eq!(prepared.format_info["quality"], want_label, "{name}");
            assert_eq!(prepared.format_info["codec"], if want_video { "h264" } else { "aac" }, "{name}");
            assert_eq!(prepared.kept_other_stream, want_other, "{name}");
        }

        let state: DownloadState = serde_json::from_slice(&state_bytes).unwrap();
        let states = [state.clone(), state];
        assert_eq!(merged_before(&states[..1], &[140], "vid1"), Some(merge(3, "out")), "audio merged");
        assert_eq!(merged_before(&states, &[140, 299], "vid1"), None, "video merged with fewer fragments");
        assert_eq!(merged_before(&states[..1], &[140], "other"), None, "another video's database");
        mark_merged(&stream_dir.join("out.f299.sqlite"), &merge(4, "out-1")).unwrap();
        assert_eq!(merged_before(&states, &[140, 299], "vid1"), None, "no output has both");
        mark_merged(&stream_dir.join("out.f299.sqlite"), &merge(4, "out")).unwrap();
        assert_eq!(merged_before(&states, &[140, 299], "vid1"), Some(merge(7, "out")), "both merged");

        fs::remove_file(dir.join("vid1.f299.state")).unwrap();
        let audio_only = Options {
            recover_private: true,
            temp_dir: Some(dir.path().to_path_buf()),
            audio_only: true,
            ..Default::default()
        };
        let prepared = prepared_from_kept(&audio_only, "vid1").unwrap();
        assert!(!prepared.kept_other_stream);
        let video_only = Options {
            recover_private: true,
            temp_dir: Some(dir.path().to_path_buf()),
            video_only: true,
            ..Default::default()
        };
        assert!(prepared_from_kept(&video_only, "vid1").is_none());
    }

    #[tokio::test]
    async fn gvideo_selection_rejects_invalid_flag_without_prompting() {
        let options = Options { audio_url: Some("https://example.com/bad".into()), ..Default::default() };
        let input_url = FragmentUrl::with_sq_param("https://r.googlevideo.com/videoplayback?itag=299&noclen=1");
        assert!(gvideo_selection(&options, 299, input_url).await.is_none());
    }
}
