use super::*;

#[test]
fn tracker_retries_once_then_gives_up() {
    let mut tracker = MonitorTracker::default();
    assert_eq!(tracker.record_result("ok".into(), 0), MonitorOutcome::Finished);
    assert!(tracker.recorded().contains("ok"));

    assert_eq!(tracker.record_result("bad".into(), 1), MonitorOutcome::Retry);
    assert!(!tracker.recorded().contains("bad"));
    assert_eq!(tracker.record_result("bad".into(), 1), MonitorOutcome::GaveUp(2));
    assert!(tracker.recorded().contains("bad"));

    assert_eq!(tracker.record_result("flaky".into(), 1), MonitorOutcome::Retry);
    assert_eq!(tracker.record_result("flaky".into(), 0), MonitorOutcome::Finished);
    assert!(tracker.recorded().contains("flaky"));
}
