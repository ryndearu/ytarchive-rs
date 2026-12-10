use super::*;

#[test]
fn seekable() {
    assert_eq!(seekable_start_sq(100, 5), 0);
    let week_frags = LIVE_MAXIMUM_SEEKABLE_SECS / 5;
    assert_eq!(seekable_start_sq(week_frags + 50, 5), 50);
    assert_eq!(seekable_start_sq(100, 0), 0);
}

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
