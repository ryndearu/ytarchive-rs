use super::*;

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
}

#[test]
fn units_reject() {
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
