#![cfg(test)]

use super::*;
use crate::{
    data_tools::{SortKey, SortMode, sort_multi},
    formula::{self, FValue, functions::*},
    model::DateSystem,
    sort_filter::{wildcard_match_ci, *},
    style::CellStyle,
};

#[test]
fn m5p2a_l_35_near_zero_selects_the_same_section_in_cells_and_text() {
    for (n, fmt, expected) in [
        (1e-16, "[=0]0;[>0]0.00E+00;0", "1.00E-16"),
        (1e-16, "[>0]0.00E+00;[=0]0;0", "1.00E-16"),
        (-1e-16, "[=0]0;[<0]0.00E+00;0", "-1.00E-16"),
        (1e-16, "[<>0]0.00E+00;0", "1.00E-16"),
        (0., "[<>0]0.00E+00;0", "0"),
    ] {
        assert_eq!(
            crate::style::format_value(&Value::Number(n), fmt),
            expected,
            "fmt={fmt}"
        );
        let mut w = Workbook::new_blank();
        put(&mut w, 0, 0, Value::Number(n));
        assert_eq!(
            formula::eval_formula(&w, 0, &format!("=TEXT(A1,\"{fmt}\")")).display(),
            expected
        );
        assert_eq!(crate::style::displayed_precision(n, fmt), n);
    }
}

#[test]
fn m5p2a_l_56_missing_year_uses_the_same_local_day_as_today() {
    for (utc, offset, y) in [
        (1767198600, 28800, 2026),
        (1767231000, -18000, 2025),
        (1767268800, 0, 2026),
    ] {
        with_clock_at(utc, offset, || {
            for sys in [DateSystem::D1900, DateSystem::D1904] {
                for raw in ["1/1", "1月1日", "2013-01-01"] {
                    let year = if raw.starts_with("2013") { 2013 } else { y };
                    let expected = date_to_serial_in(sys, year, 1, 1).unwrap();
                    assert_eq!(
                        crate::input_parse::parse_cell_input(raw, "General", sys).value,
                        Value::Number(expected),
                        "{raw}, {offset}"
                    );
                }
            }
        });
    }
}

#[test]
fn m5p2a_l_118_unique_compares_the_underlying_utf16_units() {
    let mut w = Workbook::new_blank();
    w.compatibility_version = 1;
    for (r, i) in [(0, 1), (1, 2)] {
        formula::set_formula(
            w.sheet_mut(0),
            r,
            0,
            &format!("=MID(\"😀\",{i},1)"),
            FValue::Empty,
        );
    }
    formula::recalc_all_force(&mut w);
    assert_eq!(
        formula::eval_formula(&w, 0, "=EXACT(A1,A2)").display(),
        "FALSE"
    );
    for f in ["=ROWS(UNIQUE(A1:A2))", "=ROWS(UNIQUE(A1:A2,,TRUE))"] {
        assert_eq!(formula::eval_formula(&w, 0, f).display(), "2", "{f}");
    }
    formula::set_formula(w.sheet_mut(0), 2, 0, "=A1", FValue::Empty);
    formula::recalc_all_force(&mut w);
    assert_eq!(
        formula::eval_formula(&w, 0, "=ROWS(UNIQUE(A1:A3,,TRUE))").display(),
        "1"
    );
}

fn sort_three(values: [Value; 3], mode: SortMode, expected: [&str; 3]) {
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 2, 0],
        [1, 0, 2],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        for asc in [true, false] {
            let mut w = Workbook::new_blank();
            for (r, i) in order.into_iter().enumerate() {
                put(&mut w, r as u32, 0, values[i].clone());
            }
            let key = SortKey {
                col: 0,
                asc,
                ignore_case: true,
                mode: mode.clone(),
            };
            sort_multi(w.sheet_mut(0), (0, 0, 2, 0), &[key], false);
            let out = [0, 1, 2].map(|r| w.sheet(0).value(r, 0).display());
            let mut want = expected;
            if !asc {
                want.reverse();
            }
            assert_eq!(out, want, "order={order:?}");
        }
    }
}
#[test]
fn m5p2a_l_161_stroke_order_is_transitive_with_zero_ideograph() {
    let order = ["〇", "一", "阿"];
    let mut w = Workbook::new_blank();
    let mut expected = Vec::new();
    for r in 0..32772 {
        let s = ["一", "〇", "阿", "神"][r % 4];
        put(&mut w, r as u32, 0, Value::text(s));
        expected.push(s);
    }
    expected.sort_by(|a, b| crate::collate::cmp_stroke(a, b));
    let key = SortKey {
        col: 0,
        asc: true,
        ignore_case: true,
        mode: SortMode::Stroke,
    };
    sort_multi(
        w.sheet_mut(0),
        (0, 0, expected.len() as u32 - 1, 0),
        &[key],
        false,
    );
    for (r, s) in expected.into_iter().enumerate() {
        assert_eq!(w.sheet(0).value(r as u32, 0), Value::text(s));
    }
    sort_three(order.map(Value::text), SortMode::Stroke, order);
    for (a, b) in [("〇", "一"), ("一", "阿"), ("〇", "阿")] {
        assert!(crate::collate::cmp_stroke(a, b).is_lt());
    }
}
#[test]
fn m5p2a_l_1308_custom_order_applies_to_booleans_and_text_together() {
    let order = ["TRUE", "X", "FALSE"];
    for v in [
        order.map(Value::text),
        [Value::Bool(true), Value::text("X"), Value::Bool(false)],
    ] {
        sort_three(v, SortMode::Custom(order.map(String::from).to_vec()), order);
    }
}
#[test]
fn m5p2a_l_418_explicit_color_filter_includes_late_styles_on_empty_cells() {
    for row in [2, 89, 999_999] {
        let mut w = Workbook::new_blank();
        let red = w.styles.intern(CellStyle {
            fill: Some([200, 0, 0]),
            ..Default::default()
        });
        let green = w.styles.intern(CellStyle {
            fill: Some([0, 200, 0]),
            ..Default::default()
        });
        put(&mut w, 0, 0, Value::text("Amount"));
        put(&mut w, 1, 0, Value::Number(2.));
        w.sheet_mut(0).set_style(1, 0, red);
        w.sheet_mut(0).set_style(row, 0, green);
        let mut f = Filter::new(0, 0, if row > 100 { 1_048_575 } else { 99 }, 0);
        f.color_filters
            .insert(0, ColorFilter::Fill(Some([200, 0, 0])));
        let meta =
            collect_column_dates_and_colors(w.sheet(0), &w.styles, w.date_system, f.range, 0);
        assert!(
            meta.fill_colors.contains(&Some([0, 200, 0])),
            "row={row} {:?}",
            meta.fill_colors
        );
        let hidden = f.hidden_row_intervals_in_workbook(&w, 0);
        assert!(hidden.contains(&row));
        assert!(!hidden.contains(&1));
    }
}
#[test]
fn m5p2a_l_433_weeks_change_on_sunday_in_both_date_systems() {
    for (sys, today) in [(DateSystem::D1900, 44927i64), (DateSystem::D1904, 43465i64)] {
        with_clock_at(1_672_531_200, 0, || {
            let mut w = Workbook::new_blank();
            w.date_system = sys;
            let mut f = Filter::new(0, 0, 23, 0);
            for r in 1..=23 {
                put(
                    &mut w,
                    r,
                    0,
                    Value::Number((today + i64::from(r) - 9) as f64 + 0.75),
                );
            }
            for (mode, first) in [
                (DynamicFilter::LastWeek, 2),
                (DynamicFilter::ThisWeek, 9),
                (DynamicFilter::NextWeek, 16),
            ] {
                f.dynamic_filters.insert(0, mode);
                let hidden = f.hidden_row_intervals_in_workbook(&w, 0);
                for r in 1..=23 {
                    assert_eq!(
                        hidden.contains(&r),
                        !(first..first + 7).contains(&r),
                        "{sys:?} {mode:?} {r}"
                    );
                }
            }
        });
        for shift in 0..7 {
            for (f, d) in [
                (DynamicFilter::LastWeek, -7),
                (DynamicFilter::ThisWeek, 0),
                (DynamicFilter::NextWeek, 7),
            ] {
                assert_eq!(
                    f.date_serial_range(today + shift, sys),
                    Some((today + d, today + d + 6)),
                    "{sys:?} shift={shift}"
                );
            }
        }
    }
}
#[test]
fn m5p2a_l_444_nonfinite_spellings_compare_as_text_not_numbers() {
    for (a, b, same) in [
        ("NaN", "NaN", true),
        ("nan", "NaN", true),
        ("1e309", "2e309", false),
        ("1e3", "1000", true),
        ("01", "1", true),
        ("3", "4", false),
        ("INF", "INFINITY", false),
    ] {
        for (op, want) in [(CmpOp::Eq, same), (CmpOp::Ne, !same)] {
            let c = Criterion::new(op, a);
            assert_eq!(
                CompiledCriterion::new(&c).matches_value(&Value::text(b)),
                want,
                "{a} {op:?} {b}"
            );
        }
    }
}
#[test]
fn m5p2a_l_463_replacements_span_complete_original_characters() {
    use crate::search::*;
    for (s, q, want) in [
        ("İ", "i", "X"),
        ("ΟΣ", "ος", "X"),
        ("İ", "İ", "X"),
        ("i", "i", "X"),
        ("ΓΣ", "γς", "X"),
        ("1İ2İ", "i", "1X2X"),
    ] {
        let mut w = Workbook::new_blank();
        put(&mut w, 0, 0, Value::text(s));
        let opts = SearchOpts::default();
        assert!(CompiledSearch::new(&w, Some(0), &[], q, &opts).matches_cell(&w, 0, 0, 0));
        assert_eq!(CompiledReplace::new(q, "X", &opts).replace(s), want, "{s}");
    }
}
#[test]
fn m5p2a_l_481_wildcard_question_mark_counts_source_characters() {
    for (text, single) in [
        ("İ", true),
        ("X", true),
        ("甲", true),
        ("i\u{307}", false),
        ("售价", false),
    ] {
        assert_eq!(wildcard_match_ci(text, "?"), single, "{text}");
        assert_eq!(wildcard_match_ci(text, "??"), !single);
        assert!(wildcard_match_ci(text, "*?"));
    }
    assert!(wildcard_match_ci("İX", "?X"));
    assert!(wildcard_match_ci("İ", "i\u{307}"));
}
#[test]
fn m5p2a_l_1280_reconciliation_does_not_apply_amount_tolerance_to_dates() {
    use crate::{reconcile::*, sheet_split::detect_layout};
    for ms in [0, 1, 3, 4, 5] {
        let mut w = Workbook::new_blank();
        w.sheets = vec![Sheet::new("A"), Sheet::new("B")];
        let sid = w.styles.intern(CellStyle {
            format: "hh:mm:ss.000".into(),
            ..Default::default()
        });
        for (i, sh) in w.sheets.iter_mut().enumerate() {
            for (r, c, value) in [
                (0, 0, Value::text("ID")),
                (0, 1, Value::text("Time")),
                (1, 0, Value::text("E1")),
                (
                    1,
                    1,
                    Value::Number(45000. + ms as f64 * i as f64 / 86400000.),
                ),
            ] {
                sh.set(
                    r,
                    c,
                    Cell {
                        value,
                        formula: None,
                    },
                );
            }
            sh.set_style(1, 1, sid);
        }
        let r = ReconcileRequest {
            layouts: [0, 1].map(|i| detect_layout(&w.sheets[i], (0, 0)).unwrap()),
            keys: vec![(0, 0)],
            columns: vec![(1, 1)],
            tolerance: 0.,
        };
        let p = plan_reconcile(&w, [0, 1], &r, &|| false).unwrap();
        assert_eq!(p.paired, 1);
        assert_eq!(p.issues() > 0, ms > 0, "ms={ms}");
        if ms > 0 {
            assert_eq!(p.reports[0].value(1, 4), Value::Empty);
        }
    }
}
