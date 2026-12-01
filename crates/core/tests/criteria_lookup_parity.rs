use sheetcore::formula::{self, ErrKind, FValue};
use sheetcore::model::{Cell, Value, Workbook};

fn put(wb: &mut Workbook, row: u32, col: u32, value: Value) {
    wb.sheets[0].set(
        row,
        col,
        Cell {
            value,
            formula: None,
        },
    );
}

fn value(wb: &Workbook, f: &str) -> FValue {
    formula::eval_formula(wb, 0, f)
}

#[test]
fn financial_criteria_use_decimal_precision_without_changing_exact_lookups() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("=0.1+0.2".into()),
        },
    );
    put(&mut wb, 1, 0, Value::Number(0.3));
    put(&mut wb, 0, 1, Value::Number(100.0));
    put(&mut wb, 1, 1, Value::Number(200.0));
    for r in 2..300 {
        put(&mut wb, r, 0, Value::Number(0.0));
    }
    formula::recalc_all(&mut wb);
    for n in [2, 300] {
        let a = format!("A1:A{n}");
        let b = format!("B1:B{n}");
        for (f, expected) in [
            (format!("=SUMIF({a},0.3,{b})"), 300.),
            (format!("=SUMIF({a},\">0.3\",{b})"), 0.),
            (format!("=SUMIFS({b},{a},\"<=0.3\")"), 300.),
            (format!("=COUNTIFS({a},0.3,{b},\">0\")"), 2.),
            (format!("=COUNTIF({a},0.3)"), 2.),
            (format!("=INDEX({b},MATCH(0.3,{a},0))"), 200.),
            (format!("=XLOOKUP(0.3,{a},{b})"), 200.),
            (format!("=XLOOKUP(0.3,{a},{b},,1)"), 200.),
            (format!("=XLOOKUP(0.3,{a},{b},,-1)"), 200.),
            (format!("=XLOOKUP(0.3,{a},{b},,2)"), 200.),
        ] {
            assert_eq!(value(&wb, &f), FValue::Number(expected), "{f}");
        }
    }
}

#[test]
fn empty_threshold_and_long_criteria_are_distinct_from_missing_matches() {
    let mut wb = Workbook::new_blank();
    put(&mut wb, 0, 0, Value::Text("已审核".into()));
    put(&mut wb, 1, 0, Value::Text("待审核".into()));
    put(&mut wb, 0, 1, Value::Number(100.));
    put(&mut wb, 1, 1, Value::Number(200.));
    let err = FValue::Error(ErrKind::Value);
    for n in [2, 300] {
        let a = format!("A1:A{n}");
        let b = format!("B1:B{n}");
        for f in [
            format!("=COUNTIF({a},\">\"&C1)"),
            format!("=SUMIFS({b},{a},\">=\"&C1)"),
            format!("=SUMIF({a},\">\"&C1,{b})"),
        ] {
            assert_eq!(value(&wb, &f), FValue::Number(0.), "{f}");
        }
        for f in [
            format!("=COUNTIF({a},REPT(\"😀\",128))"),
            format!("=SUMIF({a},REPT(\"中\",256),{b})"),
            format!("=COUNTIFS({a},REPT(\"a\",256))"),
            format!("=SUMIFS({b},{a},REPT(\"a\",256))"),
            format!("=MATCH(REPT(\"a\",256),{a},0)"),
            format!("=VLOOKUP(REPT(\"a\",256),A1:B{n},2,0)"),
        ] {
            assert_eq!(value(&wb, &f), err, "{f}");
        }
    }
    assert_eq!(
        value(&wb, "=COUNTIF(A1:A2,REPT(\"中\",255))"),
        FValue::Number(0.)
    );
    let f = "=COUNTIF(A1:A2,IF({1,0},REPT(\"a\",256),\"已审核\"))";
    let FValue::Array(result) = value(&wb, f) else {
        panic!("expected two results");
    };
    assert_eq!(result.get(0, 0), err);
    assert_eq!(result.get(0, 1), FValue::Number(1.0));
}

#[cfg(windows)]
#[test]
fn chinese_order_and_width_sensitive_legacy_lookup_match_excel() {
    let mut wb = Workbook::new_blank();
    put(&mut wb, 0, 0, Value::Text("中".into()));
    put(&mut wb, 1, 0, Value::Text("国".into()));
    put(&mut wb, 0, 1, Value::Number(100.0));
    put(&mut wb, 1, 1, Value::Number(200.0));
    for n in [2, 300] {
        let f = format!("=SUMIF(A1:A{n},\">国\",B1:B{n})");
        assert_eq!(value(&wb, &f), FValue::Number(100.0), "{f}");
    }
    put(&mut wb, 0, 0, Value::Text("ABC".into()));
    put(&mut wb, 1, 0, Value::Text("ＡＢＣ".into()));
    for (f, expected) in [
        ("=XLOOKUP(\"ＡＢＣ\",A1:A2,B1:B2)", 100.),
        ("=XLOOKUP(\"ABC\",A1:A2,B1:B2,,0,-1)", 200.),
        ("=VLOOKUP(\"ＡＢＣ\",A1:B2,2,0)", 200.),
        ("=MATCH(\"ＡＢＣ\",A1:A2,0)", 2.),
        ("=COUNTIF(A1:A2,\"ＡＢＣ\")", 1.),
        ("=XLOOKUP(\"ＡＢＣ\",{\"ABC\";\"ＡＢＣ\"},{100;200})", 100.),
    ] {
        assert_eq!(value(&wb, f), FValue::Number(expected), "{f}");
    }
}

#[cfg(windows)]
#[test]
fn indexed_text_criteria_preserve_collation_and_source_order() {
    let mut wb = Workbook::new_blank();
    for (r, k, n) in [
        (0, "é", 10.),
        (1, "e\u{301}", 20.),
        (2, "ss", 40.),
        (3, "ß", 80.),
    ] {
        put(&mut wb, r, 0, Value::Text(k.into()));
        put(&mut wb, r, 1, Value::Number(n));
    }
    put(&mut wb, 299, 0, Value::Text("x".into()));
    for n in [4, 300] {
        for (formula, expected) in [
            (format!("=SUMIF(A1:A{n},\"é\",B1:B{n})"), 30.0),
            (format!("=COUNTIFS(A1:A{n},\"é\",B1:B{n},\">0\")"), 2.0),
            (format!("=SUMIFS(B1:B{n},A1:A{n},\"SS\")"), 120.0),
            (format!("=SUMIFS(B1:B{n},A1:A{n},\"<>ß\")"), 30.0),
        ] {
            assert_eq!(value(&wb, &formula), FValue::Number(expected), "{formula}");
        }
    }
}

#[test]
fn partial_dates_reach_the_same_serial_in_conditions_and_values() {
    let mut wb = Workbook::new_blank();
    for (r, day, amount) in [(0, 1, 100.), (1, 10, 200.)] {
        wb.sheets[0].set(
            r,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(format!("=DATE(YEAR(TODAY()),1,{day})").into()),
            },
        );
        put(&mut wb, r, 1, Value::Number(amount));
    }
    formula::recalc_all(&mut wb);
    assert_eq!(
        value(&wb, "=SUMIF(A1:A2,\"1/1\",B1:B2)"),
        FValue::Number(100.)
    );
    assert_eq!(
        value(&wb, "=COUNTIFS(A1:A2,\">1月1日\")"),
        FValue::Number(1.)
    );
}
