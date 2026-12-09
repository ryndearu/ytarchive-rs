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
        ended: Vec::new(),
        retry: Vec::new(),
        delivered: next,
        delivered_ahead: BTreeSet::new(),
        wake: Arc::default(),
    }
}

/// A worker hit end-of-stream at 101 against a stale head (100), then a
/// slower one reported head 105 (before or after it ended): 101 is tried
/// again and the tail still downloads.
#[test]
fn newer_head_lifts_a_stale_stop() {
    let cases =
        [("far past", 105, false, None), ("head first", 105, true, None), ("still near", 103, false, Some(101))];
    for (name, head, head_first, want_stop) in cases {
        let mut dispatch = dispatch(102, 100);
        dispatch.in_flight = 2;
        if head_first {
            dispatch.complete(true, Some(head));
            dispatch.stop_from(101);
        } else {
            dispatch.stop_from(101);
            dispatch.complete(true, Some(head));
        }
        dispatch.in_flight = 0;
        assert_eq!(dispatch.stop_from, want_stop, "{name}");
        assert_eq!(dispatch.ended.is_empty(), want_stop.is_none(), "{name}");
        assert_eq!(matches!(dispatch.take(false), Take::Seq(101, _)), want_stop.is_none(), "{name}");
    }
}

/// Past the stop, the head of an ended stream, or the --capture-duration
/// end, workers wait while a fragment that may bring a newer head is in
/// flight, then finish.
#[test]
fn ended_waits_for_fragments_in_flight() {
    let cases = [("stop", 101, Some(101), None), ("head", 101, None, None), ("capture end", 200, None, Some(101))];
    for (name, max_seq, stop_from, end_seq) in cases {
        let mut dispatch = dispatch(101, max_seq);
        dispatch.stop_from = stop_from;
        dispatch.end_seq = end_seq;
        dispatch.in_flight = 1;
        assert!(matches!(dispatch.take(false), Take::Wait), "{name}");
        dispatch.complete(true, None);
        assert!(matches!(dispatch.take(false), Take::Done), "{name}");
    }
}

/// Only a fragment with every earlier one delivered skips the temp file.
#[test]
fn delivered_follows_the_first_undelivered_fragment() {
    let mut dispatch = dispatch(10, 100);
    dispatch.deliver(12);
    dispatch.deliver(11);
    assert_eq!(dispatch.delivered, 10, "behind a gap");
    dispatch.deliver(10);
    assert_eq!(dispatch.delivered, 13, "gap filled");
    assert!(dispatch.delivered_ahead.is_empty());
}
