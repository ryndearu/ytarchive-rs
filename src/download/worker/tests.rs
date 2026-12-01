use super::*;

fn dispatch(next: u64, max_seq: u64) -> Dispatch {
    Dispatch {
        next,
        max_seq: Some(max_seq),
        end_seq: None,
        stop_from: None,
        in_flight: 0,
        downloaded: 0,
        skip: HashSet::new(),
        waiting_bytes: 0,
        memory_limit: u64::MAX,
    }
}

/// A worker hit end-of-stream at 101 against a stale head (100), then a
/// slower one reported head 105: the tail still downloads.
#[test]
fn newer_head_lifts_a_stale_stop() {
    for (name, head, want_stop) in [("far past", 105, None), ("still near", 103, Some(101))] {
        let mut dispatch = dispatch(102, 100);
        dispatch.in_flight = 1;
        dispatch.stop_from(101);
        dispatch.complete(true, Some(head));
        assert_eq!(dispatch.stop_from, want_stop, "{name}");
        assert_eq!(matches!(dispatch.take(false), Take::Seq(102, _)), want_stop.is_none(), "{name}");
    }
}
