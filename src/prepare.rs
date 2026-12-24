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

use crate::download::{EarlierMerge, KeptStream, read_kept, read_state};
use crate::formats::parse_quality_selection;
use crate::http::Http;
use crate::input_url::InputUrl;
use crate::output::state_file;
use crate::types::{AUDIO_ITAG, DownloadState, FormatInfo, FormatSelection, MetaInfo, Options};
use crate::video_info::Extractor;
use crate::{log_general, log_warn};

pub struct Prepared {
    /// `None` for a kept download (`unavailable`).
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
    /// YouTube has no such channel (already logged).
    NoChannel,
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
    let mut extractor = Extractor::new(opts.clone(), http.clone(), cancel.clone(), input, skip_ids);
    let Some(sel) = extractor.get_video_info().await else {
        return if extractor.skipped_already_recorded {
            PrepareOutcome::Skipped
        } else if extractor.channel_missing {
            PrepareOutcome::NoChannel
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
