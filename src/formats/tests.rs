use VideoCodec::*;

use super::*;
use crate::types::complete_codec_order;

fn urls(itags: &[u32]) -> UrlMap {
    itags
        .iter()
        .map(|itag| (*itag, FragmentUrl::with_sq_param(&format!("https://r.googlevideo.com/v?itag={itag}&noclen=1"))))
        .collect()
}

fn sel(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

#[test]
fn parse_and_available_qualities() {
    assert_eq!(parse_quality_selection(" 1080P60 / bogus/720p/best"), ["1080p60", "720p", "best"]);
    assert_eq!(parse_quality_selection("audio"), ["audio"]);
    assert!(parse_quality_selection("nope").is_empty());
    assert_eq!(quality_list_string(&["audio_only", "720p"]), "audio_only, 720p, best");

    // 720p h264+vp9, 1080p60 vp9, 399 AV1; 399 alone also counts for 1080p60.
    assert_eq!(available_qualities(&urls(&[140, 136, 247, 303, 399])), ["audio_only", "720p", "1080p", "1080p60"]);
    assert_eq!(available_qualities(&urls(&[140, 399])), ["audio_only", "1080p", "1080p60"]);

    let offered = urls(&[140, 136, 247, 398, 303]);
    assert_eq!(codecs_for_label(&offered, "720p"), [Av1, Vp9, H264]);
    assert_eq!(codecs_for_label(&offered, "720p60"), Vec::<VideoCodec>::new());
    assert_eq!(codecs_for_label(&offered, "1080p60"), [Vp9]);
    assert!(codecs_for_label(&offered, "nope").is_empty());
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
    ] {
        let got = try_select(&urls(itags), &sel(wanted), codecs.as_ref().map(<[VideoCodec; 3]>::as_slice), false)
            .map(|selection| (selection.label, selection.codec));
        assert_eq!(got, expected.map(|(label, codec)| (label.to_string(), codec)), "{case}");
    }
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

    // --no-audio skips audio_only and fails if no video formats are offered.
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

#[tokio::test]
async fn interactive_selection_and_fallbacks() {
    let offered = urls(&[140, 136, 247, 398]);
    let selection = select_interactive(&offered, sel(&["720p"]), None, false).await.unwrap();
    assert_eq!(selection.video_itag, Some(398));
    let codecs = complete_codec_order(&[Vp9]);
    let selection = select_interactive(&offered, sel(&["720p"]), Some(&codecs), false).await.unwrap();
    assert_eq!(selection.codec, Some(Vp9));

    // Would block on stdin if it prompted.
    assert!(matches!(select_interactive(&urls(&[140, 9999]), Vec::new(), None, true).await, Err(Error::NoUrls(_))));

    let selection = select_interactive(&urls(&[140, 136, 247]), sel(&["1080p"]), None, false).await.unwrap();
    assert_eq!((selection.label.as_str(), selection.codec), ("720p", Some(Vp9)));
}
