use std::ffi::OsString;
use std::time::Duration;

use clap::Parser;

use super::*;
use crate::error::Result;
use crate::types::{Action, Options};

const VIDEO: &str = "https://youtu.be/abcdefghijk";

fn os_args(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn opts(args: &[&str]) -> Result<Options> {
    Cli::try_parse_from(normalize_args(os_args(args))).expect("clap parse").into_options()
}

#[test]
fn retry_stream_clamping() {
    let options = opts(&["y", "-r", "5", VIDEO]).unwrap();
    assert_eq!(options.retry_stream, Some(Duration::from_secs(15)));
    let channel = "https://www.youtube.com/@chan";
    let options = opts(&["y", "--monitor-channel", "-r", "20", channel, "best"]).unwrap();
    assert_eq!(options.retry_stream, Some(Duration::from_secs(60)));
    assert_eq!(options.merge_on_cancel, Action::Do);
    assert_eq!(options.simultaneous_streams, None);
    let options = opts(&["y", "--monitor-channel", "--simultaneous-streams", "--no-merge", channel, "best"]).unwrap();
    assert_eq!(options.merge_on_cancel, Action::DoNot);
    assert_eq!(options.simultaneous_streams, Some(3));
    for number in [&["--simultaneous-streams", "5"][..], &["-simultaneous-streams", "5"], &["--simultaneous-streams=5"]]
    {
        let options = opts(&[&["y"], number, &[channel, "best"]].concat()).unwrap();
        assert_eq!(options.simultaneous_streams, Some(5), "{number:?}");
        assert_eq!(options.url.as_deref(), Some(channel), "{number:?}");
    }
    let options = opts(&["y", "--simultaneous-streams", "-monitor-channel", channel, "best"]).unwrap();
    assert!(options.monitor_channel && options.simultaneous_streams == Some(3));
    let options = opts(&["y", "--monitor-channel", "-r", "20", VIDEO, "best"]).unwrap();
    assert_eq!(options.retry_stream, Some(Duration::from_secs(20)));
    assert_eq!(options.merge_on_cancel, Action::Ask);
}

#[test]
fn validation_errors() {
    assert!(opts(&["y", "--monitor-channel", VIDEO]).is_err());
    assert!(opts(&["y", "--monitor-channel", "--no-video", VIDEO]).is_ok());
    assert!(opts(&["y", "--simultaneous-streams", VIDEO]).is_err());
    assert!(Cli::try_parse_from(["y", "--simultaneous-streams=0", VIDEO, "best"]).is_err());
    assert!(opts(&["y", "--simultaneous-streams", VIDEO, "best"]).is_ok());
    assert!(opts(&["y", "-n", "-r", "60", VIDEO]).is_err());
    assert!(opts(&["y", "-n", "--monitor-channel", "@chan", "best"]).is_err());
    assert!(opts(&["y", "--start-delay", "1m", "--live-from", "now", VIDEO]).is_err());
    assert!(opts(&["y", "--metadata", "novalue", VIDEO]).is_err());
    assert!(opts(&["y", "--ytdlp-info", "--members-only", VIDEO]).is_err());
    assert!(opts(&["y", "--ytdlp-info", "--monitor-channel", VIDEO, "best"]).is_ok());
    assert!(opts(&["y", "--ytdlp-info", "--simultaneous-streams", VIDEO, "best"]).is_err());
    assert!(opts(&["y", "--capture-duration", "0s", VIDEO]).is_err());
    assert!(opts(&["y", "--capture-until", "25:00", VIDEO]).is_err());
    assert!(opts(&["y", "--start-delay", "0s", VIDEO]).is_err());
    assert!(opts(&["y", "--live-from", "-8d", VIDEO]).is_err());
    assert!(opts(&["y", "--ytdlp-opts", "--cookies \"unclosed", VIDEO]).is_err());
    assert!(opts(&["y", "--recover-private", "--disable-save-state", VIDEO]).is_err());
    assert!(opts(&["y", VIDEO, "4k/1080"]).is_err());
    assert!(opts(&["y", VIDEO, "4k/720p"]).is_ok(), "one known label is enough");
    assert!(opts(&["y", "--no-audio", VIDEO, "audio_only"]).is_err());
    assert!(opts(&["y", "--no-audio", VIDEO, "audio/720p"]).is_ok(), "a video label is enough");
    assert!(Cli::try_parse_from(os_args(&["y", "--proxy", "ftp://x"])).is_err());
    assert!(Cli::try_parse_from(os_args(&["y", "-fp", "999"])).is_err());
}
