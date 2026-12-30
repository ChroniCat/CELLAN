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
        for n in [512, 4096, 8192] {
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
