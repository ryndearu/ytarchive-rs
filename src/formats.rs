use std::collections::HashMap;

use crate::console::{explain, read_answer};
use crate::error::{Error, Result};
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

pub fn quality_list_string(qualities: &[&str]) -> String {
    let mut text: String = qualities.iter().map(|quality| format!("{quality}, ")).collect();
    text.push_str(DEFAULT_QUALITY);
    text
}

fn height(label: &str) -> Option<u32> {
    label.split_once('p')?.0.parse().ok()
}

/// The height in `max1080p` (the best up to 1080p, at any frame rate).
fn height_limit(quality: &str) -> Option<u32> {
    let label = quality.strip_prefix("max")?;
    itags_for_label(label).and_then(|_| height(label))
}

/// Splits `1080p60/720p/best` into valid labels (lowercased). `best`,
/// `audio`, and limits pass through; unknown labels are dropped.
pub fn parse_quality_selection(quality: &str) -> Vec<String> {
    let known = all_qualities();
    quality
        .trim()
        .to_lowercase()
        .split('/')
        .map(str::trim)
        .filter(|quality| {
            matches!(*quality, "best" | "audio") || known.contains(quality) || height_limit(quality).is_some()
        })
        .map(String::from)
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

/// Codecs the stream offers for `label`, in default order.
pub fn codecs_for_label(urls: &UrlMap, label: &str) -> Vec<VideoCodec> {
    let Some(itags) = itags_for_label(label) else {
        return Vec::new();
    };
    BEST_CODEC_ORDER
        .into_iter()
        .filter(|&codec| !(codec == VideoCodec::Av1 && av1_ambiguous(label, itags, urls)))
        .filter(|&codec| urls.contains_key(&itag_for(itags, codec)))
        .collect()
}

/// Labels available in `urls`, always starting with `audio_only`.
pub fn available_qualities(urls: &UrlMap) -> Vec<&'static str> {
    let mut out = vec!["audio_only"];
    for (label, _) in VIDEO_QUALITIES.iter().skip(1) {
        if !codecs_for_label(urls, label).is_empty() {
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
    let available: Vec<&'static str> =
        available_qualities(urls).into_iter().filter(|quality| !(video_only && *quality == "audio_only")).collect();
    let audio_url = if video_only { None } else { urls.get(&AUDIO_ITAG).cloned() };

    for quality in selected {
        let order = codecs.unwrap_or(&BEST_CODEC_ORDER);
        let quality = quality.trim();
        let label = match quality {
            "best" => *available.last()?,
            "audio" => "audio_only",
            _ => {
                let limit = height_limit(quality);
                // Go took `1080p` for unavailable when only 1080p60 was
                // offered, and `best`, which can be 4K, instead.
                let same_height = || available.iter().find(|label| label.strip_suffix("60") == Some(quality));
                let within = |limit| {
                    available.iter().rev().find(|label| height(label).is_some_and(|label_height| label_height <= limit))
                };
                let found = match limit {
                    Some(limit) => within(limit),
                    None => available.iter().find(|label| **label == quality).or_else(same_height),
                };
                found.copied().unwrap_or(quality)
            }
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
                audio_url: urls.get(&AUDIO_ITAG).cloned(),
                video_url: None,
            });
        }
        let offered = codecs_for_label(urls, label);
        log_debug!(
            "Codec priority order for {label}: {}",
            order.iter().map(|codec| codec.name()).collect::<Vec<_>>().join(", ")
        );
        if let Some(&codec) = order.iter().find(|candidate| offered.contains(candidate)) {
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

/// What to record when the stream offers none of `selected`: the quality
/// nearest to the first one with a height, lower ones first, or `best`.
fn nearest_quality(urls: &UrlMap, selected: &[String]) -> &'static str {
    let wanted = selected.iter().find_map(|quality| height(quality.strip_prefix("max").unwrap_or(quality)));
    let Some(wanted) = wanted else { return DEFAULT_QUALITY };
    let qualities = available_qualities(urls);
    let lower = qualities.iter().rev().find(|label| height(label).is_some_and(|height| height <= wanted));
    let higher = || qualities.iter().find(|label| height(label).is_some());
    lower.or_else(higher).copied().unwrap_or(DEFAULT_QUALITY)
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
        explain(
            "Since you are going to wait for the stream, you must pre-emptively select a video quality.\n\
             There is no way to know which qualities will be available before the stream starts, so a list of all possible stream qualities will be presented.\n\
             You can use youtube-dl style selection (slash-delimited first to last preference). Default is 'best'\n",
        );
    }
    explain(&format!("Available video qualities: {}", quality_list_string(qualities)));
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
        explain("No valid qualities selected");
        invalid = true;
    }
}

/// Picks formats from `selected`, prompting for a quality when nothing was
/// given. If none of the given qualities are available, the nearest one is
/// used without asking. The codec is never asked for: `codecs` (from the CLI) or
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
        // with nobody watching.
        None => {
            let nearest = nearest_quality(urls, &selected);
            log_general!("The qualities you selected ended up unavailable for this stream; using {nearest} instead");
            try_select(urls, &[nearest.into()], codecs, video_only)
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

#[cfg(test)]
mod tests {
    use VideoCodec::*;

    use super::*;
    use crate::types::complete_codec_order;

    fn urls(itags: &[u32]) -> UrlMap {
        itags
            .iter()
            .map(|itag| {
                (*itag, FragmentUrl::with_sq_param(&format!("https://r.googlevideo.com/v?itag={itag}&noclen=1")))
            })
            .collect()
    }

    fn sel(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn parse_and_available_qualities() {
        assert_eq!(parse_quality_selection(" 1080P60 / bogus/720p/best"), ["1080p60", "720p", "best"]);
        assert_eq!(parse_quality_selection("audio/max1080p/max999p/maxaudio_only/max"), ["audio", "max1080p"]);
        assert!(parse_quality_selection("nope").is_empty());

        // 720p h264+vp9, 1080p60 vp9, 399 AV1; 399 alone also counts for 1080p60.
        assert_eq!(available_qualities(&urls(&[140, 136, 247, 303, 399])), ["audio_only", "720p", "1080p", "1080p60"]);
        assert_eq!(available_qualities(&urls(&[140, 399])), ["audio_only", "1080p", "1080p60"]);
    }

    #[test]
    fn quality_and_codec_selection() {
        let h264 = complete_codec_order(&[H264]);
        for (case, itags, wanted, codecs, expected) in [
            ("best+h264", &[140u32, 136, 247, 398][..], &["best"][..], Some(h264), Some(("720p", Some(H264)))),
            ("best+fallback-codec", &[140, 136, 248], &["best"], Some(h264), Some(("1080p", Some(Vp9)))),
            ("default-vp9", &[140, 136, 247], &["720p"], None, Some(("720p", Some(Vp9)))),
            ("default-h264", &[140, 136], &["720p"], None, Some(("720p", Some(H264)))),
            ("av1-no-60fps-when-base", &[140, 136, 398], &["720p60"], None, None),
            ("av1-60fps-fallback", &[140, 136, 398], &["720p60", "720p"], None, Some(("720p", Some(Av1)))),
            ("60fps-of-that-height", &[140, 136, 299, 401], &["1080p", "best"], None, Some(("1080p60", Some(H264)))),
            ("limit", &[140, 136, 299, 401], &["max1080p"], None, Some(("1080p60", Some(H264)))),
            ("limit-below", &[140, 136, 401], &["max1080p60"], None, Some(("720p", Some(H264)))),
            ("nothing-within-limit", &[140, 401], &["max480p"], None, None),
        ] {
            let got = try_select(&urls(itags), &sel(wanted), codecs.as_ref().map(<[VideoCodec; 3]>::as_slice), false)
                .map(|selection| (selection.label, selection.codec));
            assert_eq!(got, expected.map(|(label, codec)| (label.to_string(), codec)), "{case}");
        }

        let itags = urls(&[140, 160, 136, 401]);
        for (wanted, expected) in [(&["720p60"][..], "720p"), (&["1440p", "480p"], "720p"), (&["max480p"], "144p")] {
            assert_eq!(nearest_quality(&itags, &sel(wanted)), expected, "{wanted:?}");
        }
        assert_eq!(nearest_quality(&urls(&[140, 136, 401]), &sel(&["max480p"])), "720p");
    }

    #[test]
    fn audio_only_video_only_and_fixed_selection() {
        let offered = urls(&[140, 136]);
        let selection = try_select(&offered, &sel(&["audio"]), None, false).unwrap();
        assert!(selection.is_audio_only() && selection.audio_url.is_some() && validate(&selection, false).is_ok());

        let selection = try_select(&offered, &sel(&["720p"]), None, true).unwrap();
        assert!(
            selection.audio_url.is_none() && validate(&selection, true).is_ok() && validate(&selection, false).is_err()
        );

        assert!(try_select(&offered, &sel(&["audio_only"]), None, true).is_none());
        let selection = try_select(&offered, &sel(&["audio", "720p"]), None, true).unwrap();
        assert_eq!(selection.label, "720p");
        assert!(selection.audio_url.is_none());
        assert!(try_select(&urls(&[140]), &sel(&["best"]), None, true).is_none());
        assert!(validate(&try_select(&urls(&[140]), &sel(&["audio"]), None, false).unwrap(), true).is_err());

        let offered = urls(&[140, 299]);
        let fixed = select_fixed(&offered, Some(299), false);
        assert!(fixed.video_url.is_some() && fixed.audio_url.is_some() && validate(&fixed, false).is_ok());
        assert!(validate(&select_fixed(&offered, Some(137), false), false).is_err());
        let audio_fixed = select_fixed(&offered, None, false);
        assert!(audio_fixed.is_audio_only() && validate(&audio_fixed, false).is_ok());
    }
}
