//! Sequence-number math for `--live-from`, `--start-delay`, and the 7-day
//! seek window, and the duration (`1d8h10m`, `-30m`) and time (`12:30:05`)
//! strings they take, parsed like Go's str2duration and hhmmss.

use std::time::Duration;

use crate::error::{Error, Result};
use crate::types::LIVE_MAXIMUM_SEEKABLE_SECS;
use crate::util::seconds_to_duration_and_time_str;

/// Where to start downloading, and a message describing it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveFrom {
    pub start_sq: u64,
    pub message: String,
}

/// Earliest sequence YouTube still serves for a stream at `last_sq`.
pub fn seekable_start_sq(last_sq: u64, target_duration: u32) -> u64 {
    if target_duration == 0 {
        return 0;
    }
    last_sq.saturating_sub(LIVE_MAXIMUM_SEEKABLE_SECS / u64::from(target_duration))
}

/// Number of fragments covering `secs`, rounded up to whole fragments.
fn frags_for(secs: u64, target_duration: u32) -> u64 {
    secs.div_ceil(u64::from(target_duration.max(1)))
}

fn parse_unsigned(value: &str) -> Option<Duration> {
    parse_duration_units(value)
        .filter(|parsed| !parsed.negative)
        .map(|parsed| parsed.duration)
        .or_else(|| parse_time_string(value))
}

fn parse_live_from(value: &str) -> Result<Option<(bool, Duration)>> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("now") {
        return Ok(None);
    }
    let (negative, body) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed),
    };
    let dur = parse_unsigned(body).ok_or_else(|| {
        Error::InvalidArg(format!("--live-from: unable to parse '{value}' as either a duration or a time string"))
    })?;
    if negative && dur.as_secs() > LIVE_MAXIMUM_SEEKABLE_SECS {
        return Err(Error::InvalidArg(format!(
            "invalid duration specified '{value}' (maximum video seek time is {} days)",
            LIVE_MAXIMUM_SEEKABLE_SECS / 86_400
        )));
    }
    Ok(Some((negative, dur)))
}

/// Validates `--live-from` syntax and the 7-day seek bound for negative offsets.
pub fn validate_live_from(value: &str) -> Result<()> {
    parse_live_from(value).map(|_| ())
}

/// Whether `value` points anywhere but the stream start or `now`.
pub fn is_offset(value: &str) -> bool {
    matches!(parse_live_from(value), Ok(Some((_, duration))) if !duration.is_zero())
}

/// Resolves `--live-from` (`now`, `-DURATION`, or `DURATION`/time string)
/// against the current stream position.
pub fn resolve_live_from(value: &str, last_sq: u64, target_duration: u32) -> Result<LiveFrom> {
    let target = u64::from(target_duration.max(1));
    let Some((negative, dur)) = parse_live_from(value)? else {
        return Ok(LiveFrom { start_sq: last_sq, message: "Starting download from current time".into() });
    };
    let frags = frags_for(dur.as_secs(), target_duration);
    let rounded_secs = frags.saturating_mul(target);
    let live_for = || seconds_to_duration_and_time_str(last_sq.saturating_mul(target));

    if negative {
        if frags > last_sq {
            return Err(Error::InvalidArg(format!(
                "invalid duration specified; the stream has not been live for that long [live for {}]",
                live_for()
            )));
        }
        return Ok(LiveFrom {
            start_sq: last_sq - frags,
            message: format!("Jumping back {rounded_secs} seconds from now, and starting to download from that time."),
        });
    }

    if last_sq < frags {
        return Err(Error::InvalidArg(format!(
            "invalid duration specified; the stream has not been live for that long [live for {}]",
            live_for()
        )));
    }
    // Go compared a fragment count against a number of seconds here; compare
    // sequence numbers instead.
    let earliest = seekable_start_sq(last_sq, target_duration);
    if frags < earliest {
        return Err(Error::InvalidArg(format!(
            "YT only retains the livestream 7 days past for seeking; you must specify a --live-from value between {} and {}",
            seconds_to_duration_and_time_str(earliest.saturating_mul(target)),
            live_for()
        )));
    }
    Ok(LiveFrom {
        start_sq: frags,
        message: format!(
            "Starting from stream time '{}' and grabbing '{}' of content (and counting).",
            seconds_to_duration_and_time_str(frags.saturating_mul(target)),
            seconds_to_duration_and_time_str((last_sq - frags).saturating_mul(target))
        ),
    })
}

/// `--start-delay`: the sequence to start at and how long to wait first,
/// both rounded up to whole fragments.
pub fn start_delay(delay: Duration, last_sq: u64, target_duration: u32) -> (u64, Duration) {
    let frags = frags_for(delay.as_secs(), target_duration);
    let wait = frags.saturating_mul(u64::from(target_duration.max(1)));
    (last_sq.saturating_add(frags), Duration::from_secs(wait))
}

/// A duration with a sign, for `--live-from` which may seek backwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignedDuration {
    pub negative: bool,
    pub duration: Duration,
}

/// Parses `[-+]<num><unit>...` with units w, d, h, m, s, ms, us/µs, ns.
/// Fractions are allowed (`1.5h`). `"0"` is accepted on its own.
pub fn parse_duration_units(input: &str) -> Option<SignedDuration> {
    let text = input.trim();
    let (negative, mut rest) = if let Some(stripped) = text.strip_prefix('-') {
        (true, stripped)
    } else if let Some(stripped) = text.strip_prefix('+') {
        (false, stripped)
    } else {
        (false, text)
    };
    if rest == "0" {
        return Some(SignedDuration { negative, duration: Duration::ZERO });
    }
    if rest.is_empty() {
        return None;
    }

    let mut total_nanos: f64 = 0.0;
    while !rest.is_empty() {
        let num_end =
            rest.find(|character: char| !(character.is_ascii_digit() || character == '.')).unwrap_or(rest.len());
        if num_end == 0 {
            return None;
        }
        let (num_str, after_num) = rest.split_at_checked(num_end)?;
        let value: f64 = num_str.parse().ok()?;
        rest = after_num;

        let unit_end =
            rest.find(|character: char| character.is_ascii_digit() || character == '.').unwrap_or(rest.len());
        let (unit, after_unit) = rest.split_at_checked(unit_end)?;
        rest = after_unit;

        let nanos_per_unit: f64 = match unit {
            "ns" => 1.0,
            "us" | "µs" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 60e9,
            "h" => 3600e9,
            "d" => 86_400e9,
            "w" => 604_800e9,
            _ => return None,
        };
        total_nanos += value * nanos_per_unit;
    }

    if !total_nanos.is_finite() || total_nanos > u64::MAX as f64 {
        return None;
    }
    Some(SignedDuration { negative, duration: Duration::from_nanos(total_nanos as u64) })
}

/// Parses `HH:MM:SS`, `MM:SS`, or `SS` into a duration.
pub fn parse_time_string(input: &str) -> Option<Duration> {
    let parts: Vec<&str> = input.trim().split(':').collect();
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    let mut secs: u64 = 0;
    for (index, part) in parts.iter().enumerate() {
        let value: u64 = part.parse().ok()?;
        // Minutes/seconds after the first component must be < 60.
        if index > 0 && value >= 60 {
            return None;
        }
        secs = secs.checked_mul(60)?.checked_add(value)?;
    }
    Some(Duration::from_secs(secs))
}

/// Duration string or time string; must be non-negative.
/// Used by `--capture-duration` and `--start-delay`.
pub fn parse_duration_or_time(flag: &str, input: &str) -> Result<Duration> {
    if let Some(parsed) = parse_duration_units(input) {
        if parsed.negative && !parsed.duration.is_zero() {
            return Err(Error::InvalidArg(format!("{flag} cannot be negative: {input}")));
        }
        return Ok(parsed.duration);
    }
    parse_time_string(input).ok_or_else(|| {
        Error::InvalidArg(format!(
            "{flag}: unable to parse '{input}' as either a duration (e.g. 1h30m) or a time string (e.g. 01:30:00)"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_start() {
        // Older than the 7-day window.
        let past_window = LIVE_MAXIMUM_SEEKABLE_SECS / 5 + 1000;
        let cases = [
            ("NOW", 500, Some(500)),
            // 61s rounds up to 13 fragments of 5s.
            ("-61s", 500, Some(487)),
            ("-00:10:00", 500, Some(380)),
            ("-1h", 100, None),
            ("-8d", 10_000_000, None),
            ("10m", 500, Some(120)),
            ("00:00:05", 500, Some(1)),
            ("1h", 100, None),
            ("1m", past_window, None),
            ("garbage", 500, None),
        ];
        for (input, last, expected) in cases {
            let start = resolve_live_from(input, last, 5).ok().map(|live_from| live_from.start_sq);
            assert_eq!(start, expected, "{input} at {last}");
        }
        assert!(resolve_live_from("-61s", 500, 5).unwrap().message.contains("65 seconds"));
    }

    #[test]
    fn delay() {
        assert_eq!(start_delay(Duration::from_secs(12), 100, 5), (103, Duration::from_secs(15)));
        assert_eq!(start_delay(Duration::ZERO, 100, 5), (100, Duration::ZERO));
    }

    fn secs(text: &str) -> Option<(bool, u64)> {
        parse_duration_units(text).map(|parsed| (parsed.negative, parsed.duration.as_secs()))
    }

    #[test]
    fn units() {
        assert_eq!(secs("1d8h10m"), Some((false, 86_400 + 8 * 3600 + 600)));
        assert_eq!(secs("-30m"), Some((true, 1800)));
        assert_eq!(secs("+1.5h"), Some((false, 5400)));
        assert_eq!(secs("2w"), Some((false, 1_209_600)));
        assert_eq!(secs("0"), Some((false, 0)));
        assert_eq!(parse_duration_units("1s500ms").unwrap().duration, Duration::from_millis(1500));
        for bad in ["", "-", "10", "h", "1x", "1h-2m", "12:30"] {
            assert_eq!(secs(bad), None, "{bad}");
        }
    }

    #[test]
    fn time_strings() {
        assert_eq!(parse_time_string("12:30:05"), Some(Duration::from_secs(45_005)));
        assert_eq!(parse_time_string("30:05"), Some(Duration::from_secs(1805)));
        assert_eq!(parse_time_string("90"), Some(Duration::from_secs(90)));
        assert_eq!(parse_time_string("100:00:00"), Some(Duration::from_secs(360_000)));
        assert_eq!(parse_time_string("1:60:00"), None);
        assert_eq!(parse_time_string("1::00"), None);
        assert_eq!(parse_time_string("1:2:3:4"), None);
    }

    #[test]
    fn combined() {
        assert_eq!(parse_duration_or_time("x", "1h").unwrap(), Duration::from_secs(3600));
        assert_eq!(parse_duration_or_time("x", "01:00:00").unwrap(), Duration::from_secs(3600));
        assert!(parse_duration_or_time("x", "-1h").is_err());
        assert!(parse_duration_or_time("x", "abc").is_err());
    }
}
