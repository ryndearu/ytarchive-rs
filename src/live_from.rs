//! Durations and time strings are parsed like Go's str2duration and hhmmss.

use std::time::Duration;

use time::macros::format_description;
use time::{Date, OffsetDateTime, PrimitiveDateTime, Time};

use crate::error::{Error, Result};
use crate::types::{CaptureEnd, LIVE_MAXIMUM_SEEKABLE_SECS};
use crate::util::{seconds_to_duration_and_time_str, to_local};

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

fn frags_for(secs: u64, target_duration: u32) -> u64 {
    secs.div_ceil(u64::from(target_duration.max(1)))
}

fn parse_unsigned(value: &str) -> Option<Duration> {
    parse_duration_units(value)
        .filter(|parsed| !parsed.negative)
        .map(|parsed| parsed.duration)
        .or_else(|| parse_time_string(value))
}

/// `T20:30` or `T20:30:15`. The `T` (from ISO 8601) is needed because `20:30`
/// is 20 minutes and 30 seconds, as in Go.
fn parse_clock(value: &str) -> Option<Time> {
    let clock = value.strip_prefix(['T', 't'])?;
    Time::parse(clock, format_description!("[hour padding:none]:[minute]:[second]"))
        .or_else(|_| Time::parse(clock, format_description!("[hour padding:none]:[minute]")))
        .ok()
}

/// `2026-12-31 22:00`, also with a `T` between and with seconds.
fn parse_date_time(value: &str) -> Option<PrimitiveDateTime> {
    let (date, time) = value.split_once(['T', 't', ' '])?;
    let date = Date::parse(date, format_description!("[year]-[month]-[day]")).ok()?;
    Some(date.with_time(parse_clock(&format!("T{}", time.trim()))?))
}

/// Takes `date_time` as local. `now` is, too.
fn at_local(date_time: PrimitiveDateTime, now: OffsetDateTime) -> OffsetDateTime {
    let date_time = date_time.assume_offset(now.offset());
    // Summer time may start or end in between.
    date_time.replace_offset(to_local(date_time).offset())
}

/// How long ago it last was `clock`. `now` is local.
fn since_clock(clock: Time, now: OffsetDateTime) -> Duration {
    let today = now.replace_time(clock);
    let last = if today > now { today - time::Duration::DAY } else { today };
    // Summer time may have started or ended since.
    let last = last.replace_offset(to_local(last).offset());
    (now - last).try_into().unwrap_or_default()
}

/// How long until `end`, zero for a date that has passed. `now` is local.
pub fn until_end(end: CaptureEnd, now: OffsetDateTime) -> Duration {
    let next = match end {
        CaptureEnd::Clock(clock) => {
            let today = now.replace_time(clock);
            if today <= now { today + time::Duration::DAY } else { today }
        }
        CaptureEnd::Date(date_time) => return (at_local(date_time, now) - now).try_into().unwrap_or_default(),
    };
    // Summer time may start or end before.
    let next = next.replace_offset(to_local(next).offset());
    (next - now).try_into().unwrap_or_default()
}

/// A clock time, also after a date; its `T` isn't needed, as durations aren't
/// accepted.
pub fn parse_capture_until(value: &str) -> Result<CaptureEnd> {
    let trimmed = value.trim();
    let clock = |text: &str| parse_clock(text).or_else(|| parse_clock(&format!("T{text}")));
    let parsed = clock(trimmed).map(CaptureEnd::Clock).or_else(|| parse_date_time(trimmed).map(CaptureEnd::Date));
    parsed.ok_or_else(|| {
        Error::InvalidArg(format!(
            "--capture-until: '{value}' is not a clock time like 22:00 or a date and time like 2026-12-31 22:00"
        ))
    })
}

/// The flag means "back from now".
fn parse_live_from(value: &str) -> Result<Option<(bool, Duration)>> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("now") {
        return Ok(None);
    }
    if let Some(clock) = parse_clock(trimmed) {
        return Ok(Some((true, since_clock(clock, to_local(OffsetDateTime::now_utc())))));
    }
    if let Some(date_time) = parse_date_time(trimmed) {
        return Ok(Some((true, since_date(date_time).try_into().unwrap_or_default())));
    }
    let (negative, body) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed),
    };
    let dur = parse_unsigned(body).ok_or_else(|| {
        Error::InvalidArg(format!("--live-from: unable to parse '{value}' as a duration (-30m), a time string (01:30:00), a clock time (T20:30), or a date and time (2026-12-24 20:30)"))
    })?;
    if negative && dur.as_secs() > LIVE_MAXIMUM_SEEKABLE_SECS {
        return Err(Error::InvalidArg(format!(
            "invalid duration specified '{value}' (maximum video seek time is {} days)",
            LIVE_MAXIMUM_SEEKABLE_SECS / 86_400
        )));
    }
    Ok(Some((negative, dur)))
}

/// How long ago it was, negative if it's still to come.
fn since_date(date_time: PrimitiveDateTime) -> time::Duration {
    let now = to_local(OffsetDateTime::now_utc());
    now - at_local(date_time, now)
}

/// Validates `--live-from` syntax and the 7-day seek bound for negative offsets.
pub fn validate_live_from(value: &str) -> Result<()> {
    // Only here: a date gets older than that while a channel is monitored.
    if let Some(date_time) = parse_date_time(value.trim()) {
        let since = since_date(date_time);
        if since.is_negative() {
            return Err(Error::InvalidArg(format!("the --live-from date '{value}' is still to come")));
        }
        if since.whole_seconds().unsigned_abs() > LIVE_MAXIMUM_SEEKABLE_SECS {
            return Err(Error::InvalidArg(format!(
                "the --live-from date '{value}' is more than {} days ago, the most YouTube keeps",
                LIVE_MAXIMUM_SEEKABLE_SECS / 86_400
            )));
        }
    }
    parse_live_from(value).map(|_| ())
}

/// Whether `value` points anywhere but the stream start or `now`.
pub fn is_offset(value: &str) -> bool {
    matches!(parse_live_from(value), Ok(Some((_, duration))) if !duration.is_zero())
}

/// Whether `value` counts back from now, like `-30m`, `T20:30`, or a date.
pub fn looks_back(value: &str) -> bool {
    matches!(parse_live_from(value), Ok(Some((true, _))))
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
    fn clock_times() {
        let now = to_local(OffsetDateTime::now_utc()).replace_time(time::macros::time!(12:00));
        // Not `T12:30`: summer time can start or end in the day before.
        for (input, expected) in [("T11:30", Some(1800)), ("T12:00", Some(0))] {
            let since = parse_clock(input).map(|clock| since_clock(clock, now).as_secs());
            assert_eq!(since, expected, "{input}");
        }
        let (today, yesterday) = (now.date(), now.date().previous_day().unwrap());
        for (input, expected) in
            [("12:30", 1800), (&format!("{today}T15:00:01"), 10_801), (&format!("{yesterday} 12:30"), 0)]
        {
            assert_eq!(until_end(parse_capture_until(input).unwrap(), now).as_secs(), expected, "{input}");
        }
        let start = resolve_live_from(&format!("{yesterday} 00:00"), 1_000_000, 5).unwrap().start_sq;
        assert!((1_000_000 - 2 * 86_400 / 5 - 720..1_000_000).contains(&start), "{start}");
    }
}
