use super::*;

#[test]
fn span_targets() {
    let span = Span { start: 2, head: 10, end: None };
    let stored = HashSet::from([2, 3, 5]);
    assert_eq!(span.unstored(&stored), [4, 6, 7, 8, 9]);
    // 8 and 9 are within two of the head: tried, not required.
    assert_eq!(span.missing(&stored, false), [4, 6, 7]);
    assert_eq!(span.missing(&stored, true), [4, 6, 7, 8, 9], "still live");
    let capped = Span { end: Some(6), ..span };
    assert_eq!(capped.unstored(&stored), [4]);
}
