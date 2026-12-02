//! Transport schedules are simulated. Merging, rollback, lease decisions and
//! both negotiated operation encodings use the production implementations.
use sheetcore::sync::{
    LockOutcome, LockTable, Msg, Op, Peer, decode_msg_compact, encode_msg_compact,
};
use sheetcore::{Cell, Value, Workbook};
use std::collections::BTreeMap;
#[path = "support/stress.rs"]
mod stress;
use stress::Rng;

type Key = (usize, u32, u32);
type Ledger = BTreeMap<Key, Op>;

fn key(op: &Op) -> Key {
    (op.sheet, op.row, op.col)
}

fn state(peer: &Peer) -> Ledger {
    peer.snapshot()
        .into_iter()
        .map(|op| (key(&op), op))
        .collect()
}

fn cell(rng: &mut Rng, serial: usize) -> Cell {
    match rng.below(5) {
        0 => Cell::default(),
        1 => Cell {
            value: Value::Text(format!("金额 {serial}").into()),
            formula: None,
        },
        2 => Cell {
            value: Value::Number(serial as f64),
            formula: Some(format!("={serial}").into()),
        },
        _ => Cell {
            value: Value::Number(serial as f64),
            formula: None,
        },
    }
}

fn deliver(node: &mut Peer, msg: &Msg, compact: bool) {
    let msg = if compact {
        decode_msg_compact(&encode_msg_compact(msg)).expect("compact roundtrip")
    } else {
        serde_json::from_slice(&serde_json::to_vec(msg).unwrap()).expect("text roundtrip")
    };
    match msg {
        Msg::Op(op) => {
            node.apply(op);
        }
        Msg::SnapshotChunk { ops, .. } => {
            node.merge_snapshot(ops);
        }
        _ => unreachable!(),
    }
}

struct Delivery {
    to: usize,
    msg: Msg,
}

fn flush(queue: &mut Vec<Delivery>, nodes: &mut [Peer], rng: &mut Rng) {
    while !queue.is_empty() {
        let packet = queue.swap_remove(rng.below(queue.len()));
        deliver(&mut nodes[packet.to], &packet.msg, packet.to % 2 == 0);
    }
}

#[test]
fn concurrent_edits_match_acknowledged_operations_across_rejoin_and_handoff() {
    let steps = stress::count("CELLAN_STRESS_STEPS", 32);
    for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 4) {
        let mut rng = Rng::new(seed);
        let count = 3 + rng.below(3);
        let mut nodes: Vec<_> = (0..count).map(|i| Peer::new(i as u32 + 1)).collect();
        let mut host = 0;
        let mut book = Workbook::new_blank();
        book.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Text("初始".into()),
                formula: None,
            },
        );
        nodes[host].seed_workbook(&book);
        let seed_op = Op {
            sheet: 0,
            row: 0,
            col: 0,
            ts: 1,
            site: 1,
            value: sheetcore::sync::ValueWire::Text("初始".into()),
            formula: None,
        };
        let mut ledger = BTreeMap::from([(key(&seed_op), seed_op.clone())]);
        for guest in nodes.iter_mut().skip(1) {
            guest.merge_snapshot(vec![seed_op.clone()]);
        }
        let mut queue = Vec::new();
        // Packets lost on the first send are retried at the next catch-up.
        let mut retries = Vec::new();
        let mut locks = LockTable::new(5);
        let mut leases = BTreeMap::<Key, (u32, u64)>::new();
        let mut offline = None;

        for step in 0..steps {
            let now = step as u64;
            locks.expire(now);
            leases.retain(|_, (_, until)| *until > now);
            if step % 23 == 6 {
                offline = Some((host + 1) % count);
            }
            if step % 23 == 9 {
                if let Some(joiner) = offline.take() {
                    // A fresh replica receives a snapshot captured now while
                    // older outstanding operations and new writes are in flight.
                    let site = nodes[joiner].site;
                    nodes[joiner] = Peer::new(site);
                    let base = nodes[host].snapshot();
                    let chunks = base.chunks(3);
                    let last = chunks.len().saturating_sub(1);
                    for (i, chunk) in chunks.enumerate() {
                        queue.push(Delivery {
                            to: joiner,
                            msg: Msg::SnapshotChunk {
                                ops: chunk.to_vec(),
                                last: i == last,
                            },
                        });
                    }
                    // The welcome watermark advances the joining site's clock
                    // before its first local write, even with chunks pending.
                    nodes[joiner].clock = nodes[host].clock;
                }
            }
            let active: Vec<_> = (0..count)
                .filter(|&i| i != host && Some(i) != offline)
                .collect();
            let base = (0, rng.below(5) as u32, rng.below(3) as u32);
            let first = rng.below(active.len());
            let owner = nodes[active[first]].site;
            if step % 3 == 0 {
                let result = locks.request(base.0, base.1, base.2, owner, "editor", now);
                let old = leases.get(&base).copied();
                let allowed = old.is_none_or(|(who, _)| who == owner);
                assert_eq!(!matches!(result, LockOutcome::Denied { .. }), allowed);
                if allowed {
                    leases.insert(base, (owner, now + 5));
                }
            }
            let mut proposed = Vec::new();
            for j in 0..active.len().min(2) {
                let i = active[(first + j) % active.len()];
                let mut k = base;
                if j == 1 && rng.below(2) == 0 {
                    k.2 += 1;
                }
                let op = nodes[i].local_set(k.0, k.1, k.2, &cell(&mut rng, step * count + i));
                proposed.push((i, op));
            }
            if rng.below(2) == 0 {
                proposed.reverse();
            }
            for (sender, op) in proposed {
                let k = key(&op);
                let denied = leases.get(&k).is_some_and(|(site, _)| *site != op.site);
                let held = locks.holder_other(k.0, k.1, k.2, op.site, now).is_some();
                assert_eq!(held, denied, "lease seed={seed} step={step}");
                let wins = ledger
                    .get(&k)
                    .is_none_or(|old| (op.ts, op.site) > (old.ts, old.site));
                let accepted = !held && nodes[host].apply(op.clone());
                assert_eq!(accepted, !denied && wins, "ack seed={seed} step={step}");
                if accepted {
                    ledger.insert(k, op.clone());
                    for i in 0..count {
                        if i == host {
                            continue;
                        }
                        let packet = Delivery {
                            to: i,
                            msg: Msg::Op(op.clone()),
                        };
                        if rng.below(5) == 0 {
                            retries.push(packet);
                        } else {
                            queue.push(packet);
                        }
                        if rng.below(3) == 0 {
                            queue.push(Delivery {
                                to: i,
                                msg: Msg::Op(op.clone()),
                            });
                        }
                    }
                } else {
                    let current = nodes[host].cells.get(&k).map(|v| (*v).clone());
                    nodes[sender].force_cell(k.0, k.1, k.2, current);
                }
            }
            assert_eq!(state(&nodes[host]), ledger, "host seed={seed} step={step}");
            let budget = rng.below(queue.len() + 1);
            for _ in 0..budget {
                let packet = queue.swap_remove(rng.below(queue.len()));
                if Some(packet.to) == offline {
                    retries.push(packet);
                } else {
                    deliver(&mut nodes[packet.to], &packet.msg, packet.to % 2 == 0);
                }
            }
            if step % 23 == 22 {
                // A graceful handoff catches up just the incoming host. Older
                // broadcasts to the other replicas can arrive after its new edits.
                let candidate = (host + 1) % count;
                let mut catchup: Vec<_> = queue.extract_if(.., |p| p.to == candidate).collect();
                catchup.extend(retries.extract_if(.., |p| p.to == candidate));
                flush(&mut catchup, &mut nodes, &mut rng);
                assert_eq!(state(&nodes[candidate]), ledger, "handoff seed={seed} step={step}");
                host = candidate;
                locks = LockTable::new(5);
                leases.clear();
            }
        }
        queue.append(&mut retries);
        flush(&mut queue, &mut nodes, &mut rng);
        for node in nodes {
            assert_eq!(state(&node), ledger, "seed={seed}, site={}", node.site);
            let mut view = Workbook::new_blank();
            node.apply_all_to_workbook(&mut view);
            let expected_cells = ledger
                .values()
                .filter(|op| {
                    op.formula.is_some() || !matches!(op.value, sheetcore::sync::ValueWire::Empty)
                })
                .count();
            assert_eq!(view.sheet(0).len(), expected_cells, "seed={seed}");
            for (k, op) in &ledger {
                assert_eq!(view.sheet(k.0).value(k.1, k.2), Value::from(&op.value));
                assert_eq!(view.sheet(k.0).formula_of(k.1, k.2), op.formula.as_deref());
            }
        }
    }
}

#[test]
fn late_join_remaps_extended_cell_and_axis_styles() {
    use sheetcore::style::CellStyle;
    let mut host = Workbook::new_blank();
    let quoted = host.styles.intern_with_quote(CellStyle::default(), true);
    assert_ne!(quoted, 0);
    host.sheets[0].set_style_loaded(4, 5, quoted);
    host.sheets[0].set_row_style_loaded(4, quoted);
    host.sheets[0].set_col_style_loaded(5, quoted);
    let mut joiner = Workbook::new_blank();
    joiner.styles.intern(CellStyle {
        bold: true,
        ..Default::default()
    });
    sheetcore::sync::install_guest_snapshot_into_workbook(
        &mut joiner,
        host.sheets,
        host.styles,
        false,
        &[],
    );
    let sheet = &joiner.sheets[0];
    for id in [
        sheet.style_of(4, 5),
        sheet.row_styles[&4],
        sheet.col_styles[&5],
    ] {
        assert!(joiner.styles.quote_of(id), "remapping lost quotePrefix");
    }
}

#[test]
fn incomplete_compact_messages_are_not_delivered() {
    let seeds = stress::count("CELLAN_STRESS_SEEDS", 4);
    let steps = stress::count("CELLAN_STRESS_STEPS", 24);
    for seed in 0..seeds {
        let mut rng = Rng::new(seed);
        let mut sender = Peer::new(1);
        for step in 0..steps {
            let op = sender.local_set(0, step as u32 % 5, 0, &cell(&mut rng, step));
            let msg = match step % 3 {
                0 => Msg::Op(op),
                1 => Msg::Ops { ops: vec![op] },
                _ => Msg::SnapshotChunk {
                    ops: vec![op],
                    last: true,
                },
            };
            let encoded = encode_msg_compact(&msg);
            let cut = rng.below(encoded.len());
            assert!(
                decode_msg_compact(&encoded[..cut]).is_none(),
                "seed={seed} step={step}"
            );
            let mut extra = encoded.clone();
            extra.push(0);
            assert!(
                decode_msg_compact(&extra).is_none(),
                "seed={seed} step={step}"
            );
            assert!(decode_msg_compact(&encoded).is_some());
        }
    }
}
