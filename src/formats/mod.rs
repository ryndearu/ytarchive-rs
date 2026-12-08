//! Quality parsing and audio/video format selection.

#[cfg(test)]
mod tests;

use std::collections::HashMap;

use crate::error::{Error, Result};
use crate::prompt::read_answer;
use crate::types::{
    AUDIO_ITAG, BEST_CODEC_ORDER, FormatSelection, FragmentUrl, VIDEO_QUALITIES, VideoCodec, VideoItag, itags_for_label,
};
use crate::{log_debug, log_general, log_warn};

pub const DEFAULT_QUALITY: &str = "best";

pub type UrlMap = HashMap<u32, FragmentUrl>;

/// All labels from the itag table, lowest first (used while waiting, when
/// nothing is known about the stream yet).
pub fn all_qualities() -> Vec<&'static str> {
    VIDEO_QUALITIES.iter().map(|(line, _)| *line).collect()
}

/// All quality labels selectable by the user, omitting `audio_only` when
/// `--no-audio` (`video_only`) is active.
pub fn selectable_qualities(video_only: bool) -> Vec<&'static str> {
    let mut out = all_qualities();
    if video_only {
        out.retain(|quality| *quality != "audio_only");
    }
    out
}

/// `a, b, c, best`
pub fn quality_list_string(qualities: &[&str]) -> String {
    let cap = qualities.iter().map(|quality| quality.len() + 2).sum::<usize>() + DEFAULT_QUALITY.len();
    let mut text = String::with_capacity(cap);
    for quality in qualities {
        text.push_str(quality);
        text.push_str(", ");
    }
    text.push_str(DEFAULT_QUALITY);
    text
}

/// Splits `1080p60/720p/best` into valid labels (lowercased). `best` and
/// `audio` pass through; unknown labels are dropped.
pub fn parse_quality_selection(quality: &str) -> Vec<String> {
    quality
        .trim()
        .split('/')
        .map(str::trim)
        .filter_map(|part| {
            if part.eq_ignore_ascii_case("best") {
                return Some("best".to_string());
            }
            if part.eq_ignore_ascii_case("audio") {
                return Some("audio".to_string());
            }
            VIDEO_QUALITIES.iter().find(|(label, _)| label.eq_ignore_ascii_case(part)).map(|(label, _)| (*label).into())
        })
        .collect()
}

/// 60fps labels share their AV1 itag with the base quality (AV1 itags don't
/// encode frame rate). If the base quality has H264/VP9, an AV1 match for the
/// 60fps label is really the 30fps stream, so treat it as unavailable.
fn av1_ambiguous(label: &str, itags: VideoItag, urls: &UrlMap) -> bool {
    let Some(base_label) = label.strip_suffix("60") else {
        return false;
    };
    let Some(base) = itags_for_label(base_label) else {
        return false;
    };
    base.av1 == itags.av1 && (urls.contains_key(&base.h264) || urls.contains_key(&base.vp9))
}

fn itag_for(itags: VideoItag, codec: VideoCodec) -> u32 {
    match codec {
        VideoCodec::Av1 => itags.av1,
        VideoCodec::Vp9 => itags.vp9,
        VideoCodec::H264 => itags.h264,
    }
}

fn has_codec(urls: &UrlMap, label: &str, itags: VideoItag, codec: VideoCodec) -> bool {
    !(codec == VideoCodec::Av1 && av1_ambiguous(label, itags, urls)) && urls.contains_key(&itag_for(itags, codec))
}

/// Codecs the stream offers for `label`, in default order.
#[cfg(test)]
pub fn codecs_for_label(urls: &UrlMap, label: &str) -> Vec<VideoCodec> {
    let Some(itags) = itags_for_label(label) else {
        return Vec::new();
    };
    BEST_CODEC_ORDER.into_iter().filter(|&codec| has_codec(urls, label, itags, codec)).collect()
}

/// Labels available in `urls`, always starting with `audio_only`.
pub fn available_qualities(urls: &UrlMap) -> Vec<&'static str> {
    let mut out = vec!["audio_only"];
    for &(label, itags) in VIDEO_QUALITIES.iter().skip(1) {
        if BEST_CODEC_ORDER.into_iter().any(|codec| has_codec(urls, label, itags, codec)) {
            out.push(label);
        }
    }
    out
}

/// First of `selected` that is available. The codec comes from `codecs`
/// (the user's order) or, if `None`, `BEST_CODEC_ORDER`. Returns `None` if none are available.
pub fn try_select(
    urls: &UrlMap,
    selected: &[String],
    codecs: Option<&[VideoCodec]>,
    video_only: bool,
) -> Option<FormatSelection> {
    let best_label = || {
        VIDEO_QUALITIES
            .iter()
            .skip(1)
            .rev()
            .find(|&&(label, itags)| BEST_CODEC_ORDER.into_iter().any(|codec| has_codec(urls, label, itags, codec)))
            .map(|&(label, _)| label)
            .or_else(|| (!video_only).then_some("audio_only"))
    };
    let audio_url = if video_only { None } else { urls.get(&AUDIO_ITAG).cloned() };
    let order = codecs.unwrap_or(&BEST_CODEC_ORDER);

    for quality in selected {
        let label = match quality.trim() {
            "best" => best_label()?,
            "audio" => "audio_only",
            other => other,
        };
        let Some(itags) = itags_for_label(label) else {
            continue;
        };
        if label == "audio_only" {
            if video_only {
                continue;
            }
            return Some(FormatSelection {
                label: label.into(),
                codec: None,
                video_itag: None,
                audio_url,
                video_url: None,
            });
        }
        log_debug!(
            "Codec priority order for {label}: {}",
            order.iter().map(|codec| codec.name()).collect::<Vec<_>>().join(", ")
        );
        if let Some(&codec) = order.iter().find(|&&candidate| has_codec(urls, label, itags, candidate)) {
            let itag = itag_for(itags, codec);
            return Some(FormatSelection {
                label: label.into(),
                codec: Some(codec),
                video_itag: Some(itag),
                audio_url,
                video_url: urls.get(&itag).cloned(),
            });
        }
    }
    None
}

/// Selection when the video itag is already fixed (googlevideo URL input or
/// `--no-video`). `video_itag == None` means audio only.
pub fn select_fixed(urls: &UrlMap, video_itag: Option<u32>, video_only: bool) -> FormatSelection {
    let fragmented = |itag: &u32| urls.get(itag).filter(|url| url.is_fragmented()).cloned();
    FormatSelection {
        label: if video_itag.is_none() { "audio_only".into() } else { String::new() },
        codec: None,
        video_itag,
        audio_url: if video_only { None } else { fragmented(&AUDIO_ITAG) },
        video_url: video_itag.as_ref().and_then(fragmented),
    }
}

/// Ensures the URLs needed for the requested streams are present.
pub fn validate(sel: &FormatSelection, video_only: bool) -> Result<()> {
    if video_only && sel.is_audio_only() {
        return Err(Error::NoUrls("video".into()));
    }
    if !video_only && !sel.is_audio_only() && sel.audio_url.is_none() {
        return Err(Error::NoUrls("audio".into()));
    }
    if sel.is_audio_only() && sel.audio_url.is_none() {
        return Err(Error::NoUrls("audio".into()));
    }
    if !sel.is_audio_only() && sel.video_url.is_none() {
        return Err(Error::NoUrls("video".into()));
    }
    Ok(())
}

/// Prompts until the user enters at least one valid quality. `None` when
/// stdin closes after an invalid answer: `best` isn't what was asked for.
/// `waiting`: the stream hasn't started, so every possible quality is offered.
pub async fn prompt_quality(qualities: &[&str], waiting: bool) -> Option<Vec<String>> {
    if waiting {
        println!(
            "Since you are going to wait for the stream, you must pre-emptively select a video quality.\n\
             There is no way to know which qualities will be available before the stream starts, so a list of all possible stream qualities will be presented.\n\
             You can use youtube-dl style selection (slash-delimited first to last preference). Default is 'best'\n"
        );
    }
    println!("Available video qualities: {}", quality_list_string(qualities));
    let mut invalid = false;
    loop {
        let quality = match read_answer("Enter desired video quality: ").await {
            Some(quality) if !quality.is_empty() => quality,
            None if invalid => return None,
            _ => DEFAULT_QUALITY.into(),
        };
        let sel = parse_quality_selection(&quality);
        if !sel.is_empty() {
            return Some(sel);
        }
        println!("No valid qualities selected");
        invalid = true;
    }
}

/// Picks formats from `selected`, prompting for a quality when nothing was
/// given. If none of the given qualities are available, `best` is used
/// without asking. The codec is never asked for: `codecs` (from the CLI) or
/// the default order is used.
pub async fn select_interactive(
    urls: &UrlMap,
    mut selected: Vec<String>,
    codecs: Option<&[VideoCodec]>,
    video_only: bool,
) -> Result<FormatSelection> {
    if urls.is_empty() {
        return Err(Error::NoUrls("this stream".into()));
    }
    if selected.is_empty() {
        let mut offered = available_qualities(urls);
        if video_only {
            offered.retain(|quality| *quality != "audio_only");
            // Nothing the prompt could offer would work.
            if offered.is_empty() {
                return Err(Error::NoUrls("video".into()));
            }
        }
        selected = prompt_quality(&offered, false)
            .await
            .ok_or_else(|| Error::InvalidArg("no valid quality was given".into()))?;
    }
    let sel = match try_select(urls, &selected, codecs, video_only) {
        Some(sel) => sel,
        // Go asked again here, which stalls a download chosen ahead of time
        // with nobody watching; fall back to the default instead.
        None => {
            log_general!(
                "The qualities you selected ended up unavailable for this stream; using {DEFAULT_QUALITY} instead"
            );
            try_select(urls, &[DEFAULT_QUALITY.into()], codecs, video_only)
                .ok_or_else(|| Error::NoUrls("this stream".into()))?
        }
    };
    if let Some(codec) = sel.codec {
        log_general!("Selected quality: {} ({})", sel.label, codec.name());
    } else if sel.is_audio_only() {
        // e.g. `best` when every video format offered has an unknown itag.
        if !selected.iter().any(|quality| matches!(quality.as_str(), "audio" | "audio_only")) {
            log_warn!("No known video format was found for this stream; downloading audio only");
        }
        log_general!("Selected quality: {}", sel.label);
    }
    Ok(sel)
}
