#![cfg(test)]
use super::{FValue, MAX_MASK_CACHE_BYTES, MAX_MASK_CACHE_ENTRIES};
use crate::{
    Cell, Value, Workbook,
    formula::{Calc, compile_at},
};

#[test]
fn m5p2b_145_hit_only_mask_queue_is_bounded_while_the_results_keep_growing() {
    let mut w = Workbook::new_blank();
    for r in 0..256 {
        w.sheet_mut(0).set(
            r,
            0,
            Cell {
                value: Value::text("A"),
                formula: None,
            },
        );
        w.sheet_mut(0).set(
            r,
            1,
            Cell {
                value: Value::Number(2.),
                formula: None,
            },
        );
    }
    for f in ["COUNTIFS", "SUMIFS"] {
        for n in [8192, 512, 4096, 65_536] {
            let first = if f == "COUNTIFS" { "" } else { "B1:B256," };
            let formula = format!(r#"{f}({first}A1:A256,IF(SEQUENCE({n}),"A*","X"))"#);
            let ast = compile_at(&formula, 0, 0).unwrap();
            let mut c = Calc::new(&w);
            let FValue::Array(arr) = c.eval_node(&ast, 0) else {
                panic!("{formula}")
            };
            assert_eq!(arr.data.len(), n);
            let want = FValue::Number(if f == "COUNTIFS" { 256. } else { 512. });
            assert!(arr.data.iter().all(|v| *v == want));
            let cache = &c.match_indexes;
            assert_eq!(cache.typed_masks.len(), 1);
            let q = &cache.typed_mask_order;
            assert!(
                q.len() <= MAX_MASK_CACHE_ENTRIES * 4,
                "{formula}, {} live masks, {} queued, capacity={}",
                cache.typed_masks.len(),
                q.len(),
                q.capacity()
            );
            assert_eq!(q.len(), 1);
            eprintln!(
                "#145 f={f} n={n} queue={} capacity={}",
                q.len(),
                q.capacity()
            );
            let bytes = q.capacity() * std::mem::size_of_val(q.front().expect("one live mask"))
                + cache.typed_masks_bytes;
            assert!(bytes <= MAX_MASK_CACHE_BYTES, "{bytes} retained bytes");
        }
    }
}

#[test]
fn m5p2b_145_literal_mask_hits_cannot_fill_an_unbounded_access_log() {
    let mut cache = super::MatchIndexes::default();
    let range = (0, 0, 0, 255, 0);
    let bits: std::sync::Arc<[u64]> = vec![u64::MAX; 4].into();
    cache.put_mask(range, "A*".into(), bits.clone());
    for _ in 0..8192 {
        let hit = cache.get_mask(range, "A*").unwrap();
        assert!(std::sync::Arc::ptr_eq(&hit, &bits));
    }
    assert_eq!(cache.masks.len(), 1);
    assert!(
        cache.mask_order.len() <= 4 * MAX_MASK_CACHE_ENTRIES,
        "queued={}",
        cache.mask_order.len()
    );
}

#[test]
fn m5p2b_145_alternating_hits_keep_the_recent_keys_and_evict_old_masks_under_budget() {
    let mut cache = super::MatchIndexes::default();
    let range = (0, 0, 0, 255, 0);
    let bits: std::sync::Arc<[u64]> = vec![u64::MAX; 4].into();
    for i in 0..MAX_MASK_CACHE_ENTRIES {
        cache.put_mask(range, i.to_string(), bits.clone());
    }
    for _ in 0..4096 {
        for pat in ["0", "1"] {
            assert!(cache.get_mask(range, pat).is_some());
        }
    }
    assert!(cache.mask_order.len() <= 4 * MAX_MASK_CACHE_ENTRIES);
    cache.put_mask(range, "new".into(), bits);
    assert!(cache.get_mask(range, "0").is_some());
    assert!(cache.get_mask(range, "1").is_some());
    assert!(cache.get_mask(range, "2").is_none());
    let mut cache = super::MatchIndexes::default();
    for i in 0..65 {
        cache.put_mask(range, i.to_string(), vec![u64::MAX; 16384].into());
    }
    let queue =
        cache.mask_order.capacity() * std::mem::size_of_val(cache.mask_order.front().unwrap());
    assert!(cache.masks_bytes + queue <= MAX_MASK_CACHE_BYTES);
    assert!(cache.get_mask(range, "64").is_some());
    assert!(cache.get_mask(range, "1").is_none());
}
