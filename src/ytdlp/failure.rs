use crate::error::{Error, YtdlpFailure};

/// Parts of yt-dlp's messages, in lower case. The first match counts: the
/// message of a rate limit starts with "Video unavailable" too.
const FAILURES: &[(YtdlpFailure, &[&str])] = &[
    (YtdlpFailure::Blocked, &["not a bot", "try again later", "rate-limited", "captcha challenge"]),
    (YtdlpFailure::Ended, &["this live event has ended", "this live stream recording is not available"]),
    (
        YtdlpFailure::Refused,
        &[
            "private video",
            "this video is private",
            "requires payment to watch",
            "blocked it in your country",
            "on copyright grounds",
            "video unavailable",
            "available to this channel's members",
            "members-only content",
            "has been removed",
            "account associated with this video has been terminated",
            "unsupported url",
            "available in your country",
            "sign in to confirm your age",
            "this video is no longer available",
            "copyright claim",
        ],
    ),
    (YtdlpFailure::Offline, &["not currently live", "not live", "no live", "live event will begin"]),
    (
        YtdlpFailure::NoFormats,
        &["no video formats found", "requested format is not available", "the page needs to be reloaded"],
    ),
    (
        YtdlpFailure::Passing,
        &[
            "timed out",
            "unable to download webpage",
            "unable to download api page",
            "could not resolve host",
            "max retries exceeded",
            "host is unreachable",
            "broken pipe",
            "failed to resolve",
            "temporary failure in name resolution",
            "connection refused",
            "connection reset",
            "network is unreachable",
            "no route to host",
            "getaddrinfo failed",
            "name or service not known",
            "nodename nor servname",
            "eof occurred",
            "unexpected_eof",
            "remotedisconnected",
            "connection aborted",
            "proxyerror",
            "incompleteread",
            "incomplete read",
            "http error 5",
            "http error 429",
            // Empty or cut-off output, still there after retries.
            "no json in yt-dlp output",
        ],
    ),
];

fn kind_of(message: &str) -> YtdlpFailure {
    let lower = message.to_ascii_lowercase();
    let found = FAILURES.iter().find(|(_, needles)| needles.iter().any(|needle| lower.contains(needle)));
    found.map_or(YtdlpFailure::Other, |(kind, _)| *kind)
}

/// The only place that reads yt-dlp's messages.
pub fn failure(message: impl Into<String>) -> Error {
    let message = message.into();
    Error::Ytdlp { kind: kind_of(&message), message }
}

/// Whether YouTube's `reason` on a page is about this computer, not the
/// stream; yt-dlp repeats the same texts.
pub fn is_temporary_block(reason: &str) -> bool {
    kind_of(reason) == YtdlpFailure::Blocked
}

/// yt-dlp's answer won't change on a retry (e.g. a private video), so
/// `--recover-private` can take over without waiting.
pub fn is_permanent_error(error: &Error) -> bool {
    matches!(error, Error::Ytdlp { kind: YtdlpFailure::Ended | YtdlpFailure::Refused, .. })
}

/// A permanent error that means the stream ended, not that it went private.
pub fn is_ended_error(error: &Error) -> bool {
    matches!(error, Error::Ytdlp { kind: YtdlpFailure::Ended, .. })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_errors() {
        let cases = [
            ("ERROR: [youtube] x: Private video. Sign in if you've been granted access to this video", true),
            ("ERROR: [youtube] x: Video unavailable", true),
            ("ERROR: [youtube] x: This video is available to this channel's members on level: Tier 1", true),
            ("ERROR: Unsupported URL: https://example.com", true),
            ("ERROR: [youtube] x: The uploader has not made this video available in your country", true),
            ("ERROR: [youtube] x: Sign in to confirm your age. This video may be inappropriate for some users.", true),
            ("ERROR: [youtube] x: This video is no longer available due to a copyright claim by y", true),
            ("ERROR: [youtube] x: This video is private", true),
            ("ERROR: [youtube] x: This video requires payment to watch", true),
            ("ERROR: [youtube] x: The uploader has blocked it in your country on copyright grounds", true),
            ("ERROR: [youtube] x: Unable to download webpage: timed out", false),
            ("ERROR: [youtube] x: HTTP Error 503: Service Unavailable", false),
            ("ERROR: [youtube] x: Video unavailable. This content isn't available, try again later.", false),
        ];
        for (message, permanent) in cases {
            assert_eq!(is_permanent_error(&failure(message)), permanent, "{message}");
            assert!(!is_ended_error(&failure(message)), "{message}");
        }
        for reason in ["This live event has ended.", "This live stream recording is not available."] {
            let ended = failure(format!("ERROR: [youtube] x: {reason}"));
            assert!(is_permanent_error(&ended) && is_ended_error(&ended), "not retried, nor private: {reason}");
        }
    }
}
