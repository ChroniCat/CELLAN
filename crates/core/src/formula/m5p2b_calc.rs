#![cfg(test)]
use super::{Calc, CompositeLookupKey, ErrKind, FValue, SharedCalcCaches, eval_formula, parse};
use crate::{Cell, Value, Workbook, capacity::expansion_cost::observe};

fn put(w: &mut Workbook, r: u32, c: u32, value: Value) {
    w.sheet_mut(0).set(
        r,
        c,
        Cell {
            value,
            formula: None,
        },
    );
}

#[test]
fn m5p2b_67_wildcard_suffix_is_exhausted_once() {
    let mut w = Workbook::new_blank();
    for (f, unit, width) in [
        ("SEARCH", "中", 1),
        ("SEARCH", "a", 1),
        ("SEARCHB", "a", 1),
        ("SEARCHB", "中", 2),
    ] {
        for n in [1024usize, 256, 512] {
            put(&mut w, 0, 0, Value::text(unit.repeat(n)));
            let formula = format!(r#"={f}("*Due",A1)"#);
            let (value, work) = observe(None, || eval_formula(&w, 0, &formula));
            assert_eq!(value, FValue::Error(ErrKind::Value));
            let steps = work.get("wildcard.transitions");
            eprintln!("#67 f={f} unit={unit} n={n} steps={steps}");
            assert!(
                steps <= 8 * n * width + 16,
                "{f} {unit} n={n}, steps={steps}"
            );
        }
        put(&mut w, 0, 0, Value::text("ab~abXabbc"));
        for (pattern, expected) in [
            ("a*b*c", FValue::Number(1.)),
            ("b*~?b", FValue::Error(ErrKind::Value)),
            ("a*X*bc", FValue::Number(1.)),
        ] {
            let formula = format!(r#"={f}("{pattern}",A1)"#);
            assert_eq!(eval_formula(&w, 0, &formula), expected);
        }
        put(&mut w, 0, 0, Value::text(format!("{unit}{unit}*Due")));
        for (pattern, start, expected) in [
            ("~*Due", 1, 2 * width + 1),
            ("*Due", 1 + width, 1 + width),
            ("Due", 1, 2 * width + 2),
        ] {
            let formula = format!(r#"={f}("{pattern}",A1,{start})"#);
            assert_eq!(
                eval_formula(&w, 0, &formula),
                FValue::Number(expected as f64),
                "{formula}"
            );
        }
    }
}

#[test]
fn m5p2b_81_duplicate_criteria_accumulate_once_per_row_without_reordering() {
    let n = 512u32;
    for classes in [1, 8, n] {
        let mut w = Workbook::new_blank();
        for r in 0..n {
            put(&mut w, r, 0, Value::Number(((r * 13) % classes + 1) as f64));
            put(&mut w, r, 1, Value::Number((r + 1) as f64));
        }
        for sum in [false, true] {
            let formula = if sum {
                format!("SUMIF(A:A,A1:A{n},B:B)")
            } else {
                format!("COUNTIF(A:A,A1:A{n})")
            };
            let ast = parse(&formula).unwrap();
            let (value, work) = observe(None, || Calc::new(&w).eval_node(&ast, 0));
            let FValue::Array(arr) = value else {
                panic!("{formula}")
            };
            assert_eq!(arr.data.len(), n as usize);
            for r in 0..n {
                let count = n / classes;
                let expected = if sum {
                    (r % classes + 1) * count + classes * (count - 1) * count / 2
                } else {
                    count
                };
                assert_eq!(
                    arr.data[r as usize],
                    FValue::Number(expected as f64),
                    "{formula} row {r}"
                );
            }
            let updates = work.get("criteria.updates");
            eprintln!("#81 f={formula} classes={classes} updates={updates}");
            assert!(
                (1..=n as usize).contains(&updates),
                "{formula}, {classes} keys, {updates} updates"
            );
        }
    }
}

#[test]
fn m5p2b_83_cancelled_or_expired_lookup_cannot_publish_at_any_page_offset() {
    use std::{sync::atomic::AtomicBool, time::Instant};
    let mut w = Workbook::new_blank();
    for r in 0..9000 {
        put(&mut w, r, 0, Value::Number(1.));
        put(&mut w, r, 1, Value::Number(2.));
    }
    for r in [1i64, 0, 255, 256, 257] {
        for n in [8193i64, 4095, 4096, 4097] {
            let key: CompositeLookupKey = (0..2).map(|c| (0, r, c, r + n - 1, c)).collect();
            for expire in [false, true] {
                let shared = SharedCalcCaches::default();
                let stop = AtomicBool::new(true);
                let mut calc = Calc::new(&w);
                calc.shared = Some(&shared);
                if expire {
                    calc.deadline = Some(Instant::now())
                } else {
                    calc.cancel = Some(&stop)
                }
                let built = calc.build_composite_lookup_index(&key).is_some();
                let cached = shared.get_composite_lookup(&key).is_some();
                assert!(
                    !built
                        && calc.aborted
                        && !cached
                        && !calc.composite_lookup_index.contains_key(&key),
                    "row={r}, n={n}, expiry={expire}, returned={built}, aborted={}, published={cached}",
                    calc.aborted
                );
            }
        }
        let shared = SharedCalcCaches::default();
        let key: CompositeLookupKey = (0..2).map(|c| (0, r, c, r + 8192, c)).collect();
        let mut calc = Calc::new(&w);
        calc.shared = Some(&shared);
        assert!(calc.build_composite_lookup_index(&key).is_some());
        assert!(shared.get_composite_lookup(&key).is_some());
        let stop = AtomicBool::new(true);
        calc.cancel = Some(&stop);
        assert!(calc.build_composite_lookup_index(&key).is_none());
        assert!(calc.aborted);
        let (first, last) = (r + 1, r + 8193);
        let expr = parse(&format!(
            "XMATCH(1,(A{first}:A{last}=1)*(B{first}:B{last}=2),0,1)"
        ))
        .unwrap();
        let mut calc = Calc::new(&w);
        assert_eq!(calc.eval_node(&expr, 0), FValue::Number(1.));
        assert!(!calc.aborted);
    }
}

#[test]
fn m5p2b_117_sort_does_not_rebuild_a_key_for_each_repeated_index() {
    let w = Workbook::new_blank();
    for horizontal in [false, true] {
        for repeats in [256, 32, 1] {
            let data = if horizontal {
                "SEQUENCE(1,512,512,-1)"
            } else {
                "SEQUENCE(512,1,512,-1)"
            };
            let f = format!(
                "=SORT({data},SEQUENCE({repeats},1,1,0),1,{})",
                if horizontal { "TRUE" } else { "FALSE" }
            );
            let (value, work) = observe(None, || eval_formula(&w, 0, &f));
            let FValue::Array(result) = value else {
                panic!("{f}")
            };
            assert_eq!(result.data.len(), 512);
            for (i, v) in result.data.iter().enumerate() {
                assert_eq!(*v, FValue::Number((i + 1) as f64));
            }
            let keys = work.get("sort.elements");
            eprintln!("#117 horizontal={horizontal} repeats={repeats} keys={keys}");
            assert!((1..=512).contains(&keys), "{f}, {keys} retained elements");
        }
    }
    assert_eq!(
        eval_formula(&w, 0, "=SORT({3;2;1},{1;1},{1;0})"),
        FValue::Error(ErrKind::Value)
    );
    let FValue::Array(result) = eval_formula(&w, 0, "=SORT({3,2;1,4;1,3;1,2},{1;1;2},{1;-1;1})")
    else {
        panic!()
    };
    assert_eq!(
        &result.data[..],
        &[1., 2., 1., 3., 1., 4., 3., 2.].map(FValue::Number)
    );
}

#[test]
fn m5p2b_83_stop_after_lock_or_mid_page_prevents_caching() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut w = Workbook::new_blank();
    for r in 0..9000 {
        put(&mut w, r, 0, Value::Number((r % 17) as f64));
        put(&mut w, r, 1, Value::Number(2.));
    }
    for r in [0i64, 1, 257] {
        let key: CompositeLookupKey = (0..2).map(|c| (0, r, c, r + 8192, c)).collect();
        for offset in [0, 256, 8192] {
            let stop = AtomicBool::new(false);
            let shared = SharedCalcCaches::default();
            let mut calc = Calc::new(&w);
            calc.shared = Some(&shared);
            calc.cancel = Some(&stop);
            let (built, work) = observe(Some(("lookup.stop_at", offset)), || {
                calc.build_composite_lookup_index(&key).is_some()
            });
            assert!(
                stop.load(Ordering::Relaxed),
                "test did not reach requested stop"
            );
            assert!(
                !built && calc.aborted,
                "row={r}, offset={offset}, built={built}"
            );
            assert!(shared.get_composite_lookup(&key).is_none());
            assert!(!calc.composite_lookup_index.contains_key(&key));
            assert!(work.get("lookup.rows") <= offset + 4096);
            eprintln!(
                "#83 row={r} offset={offset} visited={}",
                work.get("lookup.rows")
            );
        }
    }
}

#[test]
fn m5p2b_81_criteria_reuse_preserves_blanks_text_errors_and_scalar_order() {
    let mut w = Workbook::new_blank();
    put(&mut w, 0, 0, Value::Number(2.));
    put(&mut w, 0, 1, Value::Number(11.));
    put(&mut w, 1, 0, Value::text("2"));
    put(&mut w, 1, 1, Value::Number(5.));
    put(&mut w, 2, 1, Value::Number(17.));
    put(&mut w, 3, 0, Value::Number(3.));
    put(&mut w, 3, 1, Value::Error(ErrKind::Div0));
    put(&mut w, 4, 0, Value::Error(ErrKind::Na));
    put(&mut w, 4, 1, Value::Number(13.));
    for r in 0..32 {
        let v = match r % 4 {
            0 => Value::Number(3.),
            1 => Value::text(""),
            2 => Value::Number(2.),
            _ => Value::text("#N/A"),
        };
        put(&mut w, r, 2, v);
    }
    for sum in [false, true] {
        let f = |criteria: &str| {
            if sum {
                format!("=SUMIF(A:A,{criteria},B:B)")
            } else {
                format!("=COUNTIF(A:A,{criteria})")
            }
        };
        let expected: Vec<_> = (1..=4)
            .map(|i| eval_formula(&w, 0, &f(&format!("C{i}"))))
            .collect();
        if sum {
            assert_eq!(expected[0], FValue::Error(ErrKind::Div0));
        }
        let FValue::Array(values) = eval_formula(&w, 0, &f("C1:C32")) else {
            panic!()
        };
        assert_eq!(values.data.len(), 32);
        for (i, v) in values.data.iter().enumerate() {
            assert_eq!(*v, expected[i % 4], "sum={sum} at {i}");
        }
    }
}

#[test]
fn m5p2b_117_repeated_columns_keep_first_direction_with_and_without_precomputed_keys() {
    let mut w = Workbook::new_blank();
    for r in 0..16 {
        if r % 5 != 0 {
            let v = match r % 4 {
                0 => Value::text("乙"),
                1 => Value::text("甲"),
                2 => Value::Error(ErrKind::Na),
                _ => Value::Bool(true),
            };
            put(&mut w, r, 0, v);
        }
        put(&mut w, r, 1, Value::Number(r as f64));
    }
    for rows in [15usize, 16] {
        let expected = eval_formula(&w, 0, &format!("=SORT(A1:B{rows},{{1;2}},{{1;-1}})"));
        let formula = format!("=SORT(A1:B{rows},{{1;1;2}},{{1;-1;-1}})");
        let (normal, metrics) = observe(None, || eval_formula(&w, 0, &formula));
        let (limited, work) = observe(Some(("sort.tables", 1)), || eval_formula(&w, 0, &formula));
        assert!(matches!(expected, FValue::Array(_)));
        assert_eq!(normal, expected);
        assert_eq!(limited, expected);
        assert_eq!(
            metrics.get("sort.elements"),
            if rows == 15 { 0 } else { 2 * rows }
        );
        assert_eq!(work.get("sort.elements"), 0);
    }
}
