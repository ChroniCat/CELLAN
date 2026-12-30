#![cfg(test)]
use super::*;

thread_local! { pub(super) static SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[test]
fn m5p2b_724_unique_appends_amortize_rescans_but_enforce_hard_limit() {
    use sheetcore::sync::Peer;
    let _env = crate::test_env::TestEnv::new("outbox-amortize");
    let mut peer = Peer::new(1);
    let mut outbox = CollabOutbox::new();
    let cell = sheetcore::Cell {
        formula: None,
        value: sheetcore::Value::Number(22.),
    };
    let all: Vec<_> = (0..=264u32)
        .map(|r| peer.local_set_shared(0, r, 0, &cell))
        .collect();
    outbox.enqueue_cells(2, "one", all[..256].to_vec());
    assert_eq!(outbox.enforce_capacity(256, 264), OutboxCapacityOutcome::Ok);
    SCANS.with(|v| v.set(0));
    for op in &all[256..264] {
        outbox.enqueue_cells(2, "one", vec![op.clone()]);
        match outbox.enforce_capacity(256, 264) {
            OutboxCapacityOutcome::Compacted { removed_ops: 0 } => (),
            OutboxCapacityOutcome::Ok => (),
            other => panic!("distinct operations must survive: {other:?}"),
        }
    }
    let scans = SCANS.with(|v| v.replace(0));
    outbox.enqueue_cells(2, "one", vec![all[264].clone()]);
    assert_eq!(
        outbox.enforce_capacity(256, 264),
        OutboxCapacityOutcome::Overflowed {
            pending_ops: 265,
            max_ops: 264
        }
    );
    assert_eq!(outbox.pending_ops(), 265);
    assert_eq!(
        SCANS.with(|v| v.replace(0)),
        1,
        "the hard cap always rechecks"
    );
    let mut seen = Vec::new();
    outbox.drain_matching(2, "one", None, |payload| {
        if let OutboxPayload::Cells(ops) = payload {
            seen.extend(ops.iter().map(|o| o.ts));
        }
        Ok(())
    });
    assert_eq!(seen, all.iter().map(|o| o.ts).collect::<Vec<_>>());
    assert_eq!(outbox.pending_ops(), 0);
    // Draining a prior session must not postpone the next session's first
    // scan. A repeated coordinate at the hard cap can still be compacted.
    outbox.enqueue_cells(3, "two", all[..257].to_vec());
    assert_eq!(
        outbox.enforce_capacity(256, 257),
        OutboxCapacityOutcome::Compacted { removed_ops: 0 }
    );
    outbox.enqueue_cells(3, "two", vec![peer.local_set_shared(0, 50, 0, &cell)]);
    assert_eq!(
        outbox.enforce_capacity(256, 257),
        OutboxCapacityOutcome::Compacted { removed_ops: 1 }
    );
    assert_eq!(outbox.pending_ops(), 257);
    eprintln!("eight appends scans={scans}");
    assert!(
        (1..=2).contains(&scans),
        "rescans for eight distinct appends={scans}"
    );
}
