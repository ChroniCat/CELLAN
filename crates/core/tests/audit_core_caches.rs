//! Wave 2a regression tests for Core Caches, Criteria Indexes, Compiled Fast-Paths & Dependency Graph:
//! - DA-11 (`compiled.rs`): 3-arg `AVERAGEIF` expanded `sum_range` dependencies (incl. spill & incremental recalc)
//! - DA-10 (`deps.rs`): `LET`/`LAMBDA` locals never shadow Defined Name dependencies
//! - PIU-4 (`deps.rs`): Bare Excel Table refs (`Table1`) record static `#Data` dependencies
//! - CA-1 / CA-2 / CA-10 / CA-25 (`criteria_ranges.rs`, `conditional_index.rs`, `lookup_cache.rs`):
//!   array criteria lifting, finite numeric parsing, untrimmed criteria, `=`/`<>`/`""`, blank crit -> 0,
//!   typed Bool/Error criteria, 15-digit criteria equality (`1E-17 != 0`, `1+EPS = 1`), and `~` wildcard escaping.

use sheetcore::formula::{self, deps::{Deps, Rect, refs_of}, FValue};
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::table::Table;

fn set_num(wb: &mut Workbook, si: usize, r: u32, c: u32, n: f64) {
    wb.sheets[si].set(r, c, Cell { value: Value::Number(n), formula: None });
}

fn set_txt(wb: &mut Workbook, si: usize, r: u32, c: u32, s: &str) {
    wb.sheets[si].set(r, c, Cell { value: Value::Text(s.into()), formula: None });
}

fn set_bool(wb: &mut Workbook, si: usize, r: u32, c: u32, b: bool) {
    wb.sheets[si].set(r, c, Cell { value: Value::Bool(b), formula: None });
}

fn set_err(wb: &mut Workbook, si: usize, r: u32, c: u32, e: formula::ErrKind) {
    wb.sheets[si].set(r, c, Cell { value: Value::Error(e), formula: None });
}

fn set_f(wb: &mut Workbook, si: usize, r: u32, c: u32, f: &str) {
    wb.sheets[si].set(r, c, Cell { value: Value::Empty, formula: Some(f.into()) });
}

// ---------------------------------------------------------------------------
// DA-11: compiled.rs `summarize_template_refs` must mark 3-arg AVERAGEIF Complex
// ---------------------------------------------------------------------------

#[test]
fn da11_averageif_3arg_anchor_expansion_tracks_spills_and_incremental_deps() {
    let mut wb = Workbook::new_blank();
    for r in 0..5u32 {
        set_num(&mut wb, 0, r, 0, (r + 1) as f64); // A1:A5 = 1..5
    }
    // B1 spills 5 rows: {10; 20; 30; 40; 50}
    set_f(&mut wb, 0, 0, 1, "=SEQUENCE(5,1,10,10)");
    // C1 uses 3-arg AVERAGEIF with single-cell anchor B1 (must expand to B1:B5!)
    set_f(&mut wb, 0, 0, 2, "=AVERAGEIF(A1:A5,\">0\",B1)");
    formula::recalc_all(&mut wb);
    assert_eq!(wb.sheets[0].value(0, 2), Value::Number(30.0));

    // Static refs must include full B1:B5, not just B1:B1
    let rects = refs_of(&wb, 0, "=AVERAGEIF(A1:A5,\">0\",B1)");
    assert!(
        rects.contains(&Rect { sheet: 0, r1: 0, c1: 1, r2: 4, c2: 1 }),
        "expected expanded B1:B5 rect in AVERAGEIF refs, got {rects:?}"
    );

    // Replace B1:B5 with literal values and verify incremental recalc tracks edits in B4 (row 3)
    let mut wb2 = Workbook::new_blank();
    for r in 0..5u32 {
        set_num(&mut wb2, 0, r, 0, (r + 1) as f64);
        set_num(&mut wb2, 0, r, 1, (r + 1) as f64 * 10.0);
    }
    set_f(&mut wb2, 0, 0, 2, "=AVERAGEIF(A1:A5,\">0\",B1)");
    formula::recalc_all(&mut wb2);
    assert_eq!(wb2.sheets[0].value(0, 2), Value::Number(30.0));

    let deps = Deps::build(&wb2);
    set_num(&mut wb2, 0, 3, 1, 90.0); // B4: 40 -> 90 (+50 -> avg 30 -> 40)
    let recalculated = formula::recalc_dirty(&mut wb2, &deps, &[(0, 3, 1)]);
    assert_eq!(recalculated, 1, "AVERAGEIF must recalculate when expanded B4 changes");
    assert_eq!(wb2.sheets[0].value(0, 2), Value::Number(40.0));
}

// ---------------------------------------------------------------------------
// DA-10: deps.rs `Walker::definition` must clear `self.bound` around Defined Names
// ---------------------------------------------------------------------------

#[test]
fn da10_let_locals_do_not_drop_defined_name_dependencies() {
    let mut wb = Workbook::new_blank();
    set_num(&mut wb, 0, 0, 1, 5.0); // B1 = 5
    wb.names.push(("Rate".into(), None, "=Sheet1!$B$1".into()));
    wb.names.push(("Price".into(), None, "=Rate*2".into()));

    // Inside `LET(Rate, 999, Price)`, `Price` is lexically scoped to workbook `Rate` (= $B$1).
    let rects = refs_of(&wb, 0, "=LET(Rate,999,Price)");
    assert!(
        rects.contains(&Rect { sheet: 0, r1: 0, c1: 1, r2: 0, c2: 1 }),
        "expected $B$1 dependency through Price -> Rate, got {rects:?}"
    );

    // Case-insensitive LET local `rate` must also NOT shadow workbook `Rate` inside `Price`!
    let rects_ci = refs_of(&wb, 0, "=LET(rate,999,Price)");
    assert!(
        rects_ci.contains(&Rect { sheet: 0, r1: 0, c1: 1, r2: 0, c2: 1 }),
        "expected $B$1 dependency through Price -> Rate (case-insensitive local), got {rects_ci:?}"
    );

    // Directly shadowed local `LET(Price, 999, price)` should NOT depend on $B$1.
    let rects_shadowed = refs_of(&wb, 0, "=LET(Price,999,price)");
    assert!(
        !rects_shadowed.contains(&Rect { sheet: 0, r1: 0, c1: 1, r2: 0, c2: 1 }),
        "direct local Price shadow should not pull $B$1, got {rects_shadowed:?}"
    );

    // Incremental dependency graph must mark C1 dirty when B1 is edited.
    set_f(&mut wb, 0, 0, 2, "=LET(Rate,999,Price)");
    let deps = Deps::build(&wb);
    set_num(&mut wb, 0, 0, 1, 7.0);
    let dirty = formula::recalc_dirty(&mut wb, &deps, &[(0, 0, 1)]);
    assert_eq!(dirty, 1, "C1 (=LET(Rate,999,Price)) must be marked dirty when B1 changes");
}

#[test]
fn referenced_cells_do_not_inherit_let_or_lambda_bindings() {
    let dir = tempfile::tempdir().unwrap();
    for (case, formula_text) in [
        "=LET(Rate,999,B1)",
        "=LAMBDA(Rate,B1)(999)",
        "=LET(Rate,999,B1+Rate-999)",
        "=LET(Rate,999,fnx,LAMBDA(arg,arg+Rate),fnx(B1)-999)",
    ].into_iter().enumerate() {
        let mut wb = Workbook::new_blank();
        wb.names.push(("Rate".into(), None, "Sheet1!$D$1".into()));
        set_num(&mut wb, 0, 0, 3, 5.0);
        set_f(&mut wb, 0, 0, 0, formula_text);
        set_f(&mut wb, 0, 0, 1, "=Rate*2");
        // Two levels deep the evaluator switches to the explicit dependency stack.
        set_f(&mut wb, 0, 0, 2, "=LET(Rate,123,A1)");
        set_f(&mut wb, 0, 0, 4, "=LET(Rate,456,SUM(A1:C1))");
        for order in [[0, 1, 2, 4], [1, 2, 0, 4], [2, 1, 4, 0], [4, 2, 0, 1]] {
            let mut calc = formula::Calc::new(&wb);
            for col in order {
                let expected = if col == 4 { 30.0 } else { 10.0 };
                assert_eq!(calc.cell_value(0, 0, col), FValue::Number(expected),
                    "{formula_text} order {order:?}, column {col}");
            }
        }
        formula::recalc_all_force(&mut wb);
        for col in 0..=2 {
            assert_eq!(wb.sheet(0).value(0, col), Value::Number(10.0), "{formula_text}");
        }
        assert_eq!(wb.sheet(0).value(0, 4), Value::Number(30.0));
        let deps = Deps::build(&wb);
        set_num(&mut wb, 0, 0, 3, 7.0);
        assert_eq!(formula::recalc_dirty(&mut wb, &deps, &[(0, 0, 3)]), 4);
        for col in 0..=2 {
            assert_eq!(wb.sheet(0).value(0, col), Value::Number(14.0), "{formula_text}");
        }
        assert_eq!(wb.sheet(0).value(0, 4), Value::Number(42.0));

        let path = dir.path().join(format!("binding-{case}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        let mut stored = sheetcore::xlsx::load(&path).unwrap();
        for force in [false, true] {
            if force {
                formula::recalc_all_force(&mut stored);
            }
            for col in 0..=2 {
                assert_eq!(stored.sheet(0).value(0, col), Value::Number(14.0),
                    "{formula_text} force={force}, column {col}");
            }
            assert_eq!(stored.sheet(0).value(0, 4), Value::Number(42.0), "{formula_text}");
        }
    }
}

fn name_scope_fixture(reverse: bool, indexed: bool) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "First".into();
    wb.sheets.push(Sheet::new("Second"));
    set_num(&mut wb, 0, 0, 0, 10.0);
    set_num(&mut wb, 0, 1, 0, 99.0);
    wb.names.extend([
        ("Rate".into(), None, "First!$A$1".into()),
        ("Rate".into(), Some(0), "First!$A$2".into()),
        ("GlobalDoubleRate".into(), None, "Rate*2".into()),
    ]);
    if indexed {
        wb.names.extend([
            ("Alias".into(), None, "GlobalDoubleRate".into()),
            ("LocalDouble".into(), Some(0), "Rate*2".into()),
        ]);
    }
    if reverse {
        wb.names.reverse();
    }
    for si in 0..2 {
        set_f(&mut wb, si, 2, 1, "=Rate");
        set_f(&mut wb, si, 3, 1, "=GlobalDoubleRate");
    }
    wb
}

fn check_name_scope(wb: &mut Workbook, context: &str) {
    formula::recalc_all_force(wb);
    let check = |wb: &Workbook, global, local| {
        assert_eq!(wb.sheet(0).value(2, 1), Value::Number(local), "{context}");
        assert_eq!(wb.sheet(1).value(2, 1), Value::Number(global), "{context}");
        for si in 0..2 {
            assert_eq!(wb.sheet(si).value(3, 1), Value::Number(global * 2.0), "{context} {si}");
        }
    };
    check(wb, 10.0, 99.0);
    let deps = Deps::build(wb);
    assert!(!deps.requires_full_recalc());
    assert_eq!(deps.closure(&[(0, 0, 0)]), [(0, 3, 1), (1, 3, 1), (1, 2, 1)].into_iter().collect(), "{context}");
    assert_eq!(deps.closure(&[(0, 1, 0)]), [(0, 2, 1)].into_iter().collect(), "{context}");
    set_num(wb, 0, 0, 0, 42.0);
    assert_eq!(formula::recalc_dirty(wb, &deps, &[(0, 0, 0)]), 3);
    check(wb, 42.0, 99.0);
    set_num(wb, 0, 1, 0, 11.0);
    assert_eq!(formula::recalc_dirty(wb, &deps, &[(0, 1, 0)]), 1);
    check(wb, 42.0, 11.0);
    formula::recalc_all_force(wb);
    check(wb, 42.0, 11.0);
}

#[test]
fn definition_owner_controls_values_and_dirty_dependencies_through_xls_and_xlsx() {
    let dir = tempfile::tempdir().unwrap();
    for reverse in [false, true] {
        for indexed in [false, true] {
            let mut wb = name_scope_fixture(reverse, indexed);
            formula::recalc_all_force(&mut wb);
            for ext in ["xls", "xlsx"] {
                let label = format!("scope-{reverse}-{indexed}.{ext}");
                let path = dir.path().join(&label);
                let mut reopened = if ext == "xls" {
                    sheetcore::xls_write::write(&path, &wb).unwrap();
                    sheetcore::xls_read::load(&path).unwrap()
                } else {
                    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
                    sheetcore::xlsx::load(&path).unwrap()
                };
                assert_eq!(reopened.sheet(0).value(2, 1), Value::Number(99.0), "{label}");
                assert_eq!(reopened.sheet(0).value(3, 1), Value::Number(20.0), "{label}");
                check_name_scope(&mut reopened, &label);
            }
            check_name_scope(&mut wb, "in memory");
        }
    }
}

#[test]
fn indirect_local_lambda_keeps_its_sheet_and_evaluates_arguments_at_the_call_site() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "First".into();
    wb.sheets.push(Sheet::new("Second"));
    set_num(&mut wb, 0, 0, 0, 10.0);
    set_num(&mut wb, 1, 0, 0, 99.0);
    wb.names.extend([
        ("Rate".into(), Some(0), "$A$1".into()),
        ("Scale".into(), Some(0), "LAMBDA(x,x*Rate)".into()),
        ("Rate".into(), Some(1), "$A$1".into()),
    ]);
    let bodies = [
        "=First!Scale(2)",
        "=LET(fun,First!Scale,fun(2))",
        "=SUM(MAP({2},First!Scale))",
        "=LET(fun,First!Scale,fun(A1))",
        "=First!Scale(A1)",
    ];
    for (row, body) in bodies.iter().enumerate() {
        set_f(&mut wb, 1, row as u32, 2, body);
    }
    let check = |wb: &Workbook, first: f64, second: f64| {
        for (row, body) in bodies.iter().enumerate() {
            let factor = if row < 3 { 2.0 } else { second };
            assert_eq!(wb.sheet(1).value(row as u32, 2), Value::Number(first * factor), "{body}");
        }
    };
    formula::recalc_all_force(&mut wb);
    check(&wb, 10.0, 99.0);
    let deps = Deps::build(&wb);
    assert!(!deps.requires_full_recalc());
    let on_first = deps.closure(&[(0, 0, 0)]);
    let on_second = deps.closure(&[(1, 0, 0)]);
    for row in 0..5 {
        assert!(on_first.contains(&(1, row, 2)), "{row}: {on_first:?}");
        assert_eq!(on_second.contains(&(1, row, 2)), row >= 3, "{row}: {on_second:?}");
    }
    set_num(&mut wb, 0, 0, 0, 7.0);
    formula::recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]);
    check(&wb, 7.0, 99.0);
    set_num(&mut wb, 1, 0, 0, 31.0);
    formula::recalc_dirty(&mut wb, &deps, &[(1, 0, 0)]);
    check(&wb, 7.0, 31.0);
    formula::recalc_all_force(&mut wb);
    check(&wb, 7.0, 31.0);
}

#[test]
fn global_local_qualified_and_captured_names_stay_distinct_in_one_calculation() {
    for reverse in [false, true] {
        let mut wb = name_scope_fixture(reverse, true);
        wb.names.extend([
            // Sheet-qualified names are supported in OOXML; the BIFF writer
            // explicitly rejects them in name definitions.
            ("ExplicitLocal".into(), None, "First!Rate".into()),
            ("RateRef".into(), None, "Rate".into()),
            ("ScaleByRate".into(), None, "LAMBDA(x,x*Rate)".into()),
            ("CellRate".into(), None, "First!$B$3".into()),
        ]);
        let cases = [
            ("=Alias", 20.0),
            ("=LocalDouble", 198.0),
            ("=ExplicitLocal", 99.0),
            ("=LET(Rate,5,Alias+Rate)", 25.0),
            ("=SUM(RateRef)", 10.0),
            ("=IF(ISREF(RateRef),AREAS(RateRef),0)", 1.0),
            ("=ROW(RateRef)", 1.0),
            ("=ScaleByRate(3)", 30.0),
            ("=SUM(MAP({1,2},ScaleByRate))", 30.0),
            ("=CellRate", 99.0),
            ("=LET(Rate,500,ScaleByRate(3)+Rate)", 530.0),
        ];
        for (r, (body, _)) in cases.iter().enumerate() {
            set_f(&mut wb, 0, r as u32, 3, body);
        }
        formula::recalc_all_force(&mut wb);
        for (r, (body, expected)) in cases.iter().enumerate() {
            assert_eq!(wb.sheet(0).value(r as u32, 3), Value::Number(*expected), "{body} {reverse}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("local-name.xlsx");
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        let mut reopened = sheetcore::xlsx::load(&path).unwrap();
        formula::recalc_all_force(&mut reopened);
        assert_eq!(reopened.sheet(0).value(2, 3), Value::Number(99.0));
    }
}

// ---------------------------------------------------------------------------
// PIU-4: deps.rs bare table names (`Table1`) record static `#Data` dependencies
// ---------------------------------------------------------------------------

#[test]
fn piu4_bare_table_name_records_static_data_rect_dependencies() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets[0].tables.push(Table {
        name: "SalesTbl".into(),
        display: "SalesDisplay".into(),
        range: (1, 0, 5, 2), // A2:C6 (header row 1, data rows 2..=4, totals row 5)
        columns: vec!["Item".into(), "Qty".into(), "Amt".into()],
        header_row: true,
        totals_row: true,
        ..Default::default()
    });
    for r in 2..=4u32 {
        set_num(&mut wb, 0, r, 1, 10.0);
        set_num(&mut wb, 0, r, 2, 100.0);
    }
    wb.sheets.push(Sheet::new("Summary"));

    // Both same-sheet and cross-sheet bare table refs must resolve to `#Data` (rows 2..=4, cols 0..=2)
    let expected = Rect { sheet: 0, r1: 2, c1: 0, r2: 4, c2: 2 };
    for (si, src) in [
        (0, "=SUM(SalesTbl)"),
        (0, "=ROWS(SalesTbl)"),
        (1, "=SUM(SalesTbl)"),
        (1, "=SUM(salesdisplay)"),
    ] {
        let rects = refs_of(&wb, si, src);
        assert!(
            rects.contains(&expected),
            "expected #Data rect {expected:?} for {src} on sheet {si}, got {rects:?}"
        );
    }

    // Verify `Deps::build` marks a bare table consumer dirty when a data cell changes,
    // and does NOT mark it dirty when an unrelated cell outside the table changes.
    set_f(&mut wb, 1, 0, 0, "=SUM(SalesTbl)");
    let deps = Deps::build(&wb);
    let hit = formula::recalc_dirty(&mut wb, &deps, &[(0, 3, 2)]);
    assert_eq!(hit, 1, "editing a cell inside SalesTbl #Data must recalc Summary!A1");
    let miss = formula::recalc_dirty(&mut wb, &deps, &[(0, 10, 10)]);
    assert_eq!(miss, 0, "editing an unrelated cell outside SalesTbl must not recalc Summary!A1");
}

// ---------------------------------------------------------------------------
// CA-1 / CA-2 / CA-10 / CA-25: sparse computed ranges (`criteria_ranges.rs`)
// ---------------------------------------------------------------------------

#[test]
fn ca1_ca2_ca10_ca25_sparse_computed_criteria_semantics() {
    // 1. CA-1: array criteria lifting on sparse computed OFFSET range
    let mut wb = Workbook::new_blank();
    for (r, (k, v)) in [("a", 10.0), ("b", 20.0), ("a", 30.0), ("c", 40.0)]
        .into_iter()
        .enumerate()
    {
        set_txt(&mut wb, 0, r as u32, 0, k);
        set_num(&mut wb, 0, r as u32, 1, v);
    }
    let lifted = formula::eval_formula(
        &wb,
        0,
        r#"=SUMIF(OFFSET(A1,0,0,4,1),{"a","b"},OFFSET(B1,0,0,4,1))"#,
    );
    match lifted {
        FValue::Array(arr) => {
            assert_eq!((arr.rows, arr.cols), (1, 2));
            assert_eq!(arr.get(0, 0), FValue::number(40.0));
            assert_eq!(arr.get(0, 1), FValue::number(20.0));
        }
        other => panic!("expected 1x2 lifted SUMIF array, got {other:?}"),
    }

    // 2. CA-2: non-finite text ("INF", "NaN", "1e309"), "=" vs "<>" vs "", blank crit -> 0,
    // untrimmed space " ", typed Bool & Error criteria, CA-10 exact IEEE, CA-25 `~` escape!
    let mut wb2 = Workbook::new_blank();
    set_txt(&mut wb2, 0, 0, 0, "INF");
    set_txt(&mut wb2, 0, 1, 0, "NaN");
    set_num(&mut wb2, 0, 2, 0, 10.0);
    set_txt(&mut wb2, 0, 3, 0, "1e309");
    assert_eq!(formula::eval_formula(&wb2, 0, r#"=COUNTIF(OFFSET(A1,0,0,4,1),"INF")"#), FValue::number(1.0));
    assert_eq!(formula::eval_formula(&wb2, 0, r#"=COUNTIF(OFFSET(A1,0,0,4,1),"NaN")"#), FValue::number(1.0));
    assert_eq!(formula::eval_formula(&wb2, 0, r#"=COUNTIF(OFFSET(A1,0,0,4,1),"<>NaN")"#), FValue::number(3.0));
    assert_eq!(formula::eval_formula(&wb2, 0, r#"=COUNTIF(OFFSET(A1,0,0,4,1),"1e309")"#), FValue::number(1.0));

    // "=" (EmptyOnly) vs "<>" (NonEmpty incl. "") vs "" (BlankOrEmptyStr)
    let mut wb3 = Workbook::new_blank();
    // A1 blank, A2 = "", A3 = "x"
    set_txt(&mut wb3, 0, 1, 0, "");
    set_txt(&mut wb3, 0, 2, 0, "x");
    assert_eq!(formula::eval_formula(&wb3, 0, r#"=COUNTIF(OFFSET(A1,0,0,3,1),"=")"#), FValue::number(1.0));
    assert_eq!(formula::eval_formula(&wb3, 0, r#"=COUNTIF(OFFSET(A1,0,0,3,1),"<>")"#), FValue::number(2.0));
    assert_eq!(formula::eval_formula(&wb3, 0, r#"=COUNTIF(OFFSET(A1,0,0,3,1),"")"#), FValue::number(2.0));

    // Blank cell criterion (B1 blank) coerces to 0
    let mut wb4 = Workbook::new_blank();
    set_num(&mut wb4, 0, 0, 0, 0.0);
    set_txt(&mut wb4, 0, 1, 0, "");
    // A3 blank, B1 blank
    assert_eq!(formula::eval_formula(&wb4, 0, "=COUNTIF(OFFSET(A1,0,0,3,1),B1)"), FValue::number(1.0));

    // Untrimmed space criterion " "
    let mut wb5 = Workbook::new_blank();
    set_txt(&mut wb5, 0, 0, 0, " ");
    set_num(&mut wb5, 0, 0, 1, 10.0);
    set_num(&mut wb5, 0, 1, 1, 20.0); // A2 is blank
    assert_eq!(
        formula::eval_formula(&wb5, 0, r#"=SUMIF(OFFSET(A1,0,0,2,1)," ",OFFSET(B1,0,0,2,1))"#),
        FValue::number(10.0)
    );

    // Typed Bool & Error criteria never match plain text
    let mut wb6 = Workbook::new_blank();
    set_err(&mut wb6, 0, 0, 0, formula::ErrKind::Na);
    set_txt(&mut wb6, 0, 1, 0, "#N/A");
    set_bool(&mut wb6, 0, 2, 0, true);
    set_txt(&mut wb6, 0, 3, 0, "TRUE");
    assert_eq!(formula::eval_formula(&wb6, 0, "=COUNTIF(OFFSET(A1,0,0,2,1),#N/A)"), FValue::number(1.0));
    assert_eq!(formula::eval_formula(&wb6, 0, "=COUNTIF(OFFSET(A3,0,0,2,1),TRUE)"), FValue::number(1.0));
    assert_eq!(formula::eval_formula(&wb6, 0, r#"=COUNTIF(OFFSET(A3,0,0,2,1),"TRUE")"#), FValue::number(1.0));

    // CA-10 criteria precision (1E-17 != 0, 1 + EPS = 1) & CA-25 `~` escape on non-wildcard char
    let mut wb7 = Workbook::new_blank();
    set_num(&mut wb7, 0, 0, 0, 1e-17);
    set_num(&mut wb7, 0, 1, 0, 0.0);
    set_num(&mut wb7, 0, 2, 0, 1.0 + f64::EPSILON);
    set_txt(&mut wb7, 0, 3, 0, "a~b");
    set_txt(&mut wb7, 0, 4, 0, "ab");
    assert_eq!(formula::eval_formula(&wb7, 0, "=COUNTIF(OFFSET(A1,0,0,2,1),0)"), FValue::number(1.0));
    assert_eq!(formula::eval_formula(&wb7, 0, r#"=COUNTIF(OFFSET(A1,0,0,2,1),"<>0")"#), FValue::number(1.0));
    assert_eq!(formula::eval_formula(&wb7, 0, "=COUNTIF(OFFSET(A1,0,0,3,1),1)"), FValue::number(1.0));
    assert_eq!(formula::eval_formula(&wb7, 0, r#"=COUNTIF(OFFSET(A4,0,0,2,1),"a~b")"#), FValue::number(1.0));
}

#[test]
fn ca10_indexed_ordered_and_match_criteria_use_15_decimal_digits() {
    let mut wb = Workbook::new_blank();
    for r in 0..300u32 {
        let k = match r {
            0 => 1e-17,
            1 => 0.0,
            2 => 1.0 + f64::EPSILON,
            3 => 1.0,
            _ => (r % 10 + 2) as f64,
        };
        set_num(&mut wb, 0, r, 0, k);
        set_num(&mut wb, 0, r, 1, 1.0);
    }
    // Exercises OrderedCriteria (`<>0`, `<>1`) & MatchIndexes (`=0`, `=1`) over >=256 rows
    assert_eq!(formula::eval_formula(&wb, 0, r#"=COUNTIFS(A1:A300,"=0")"#), FValue::number(1.0));
    assert_eq!(formula::eval_formula(&wb, 0, r#"=COUNTIFS(A1:A300,"<>0")"#), FValue::number(299.0));
    assert_eq!(formula::eval_formula(&wb, 0, r#"=SUMIFS(B1:B300,A1:A300,"<>0")"#), FValue::number(299.0));
    assert_eq!(formula::eval_formula(&wb, 0, r#"=COUNTIFS(A1:A300,"=1")"#), FValue::number(2.0));
    assert_eq!(formula::eval_formula(&wb, 0, r#"=SUMIFS(B1:B300,A1:A300,"<>1")"#), FValue::number(298.0));
}

#[test]
fn declared_cache_refreshes_shadowed_workbook_name_and_its_dependents_only() {
    use sheetcore::formula::deps::OpenRecalc;

    for reverse in [false, true] {
        for indexed in [false, true] {
            for shadowed in [false, true] {
                let mut wb = name_scope_fixture(reverse, indexed);
                if !shadowed {
                    // Keep the same name count and ordering in both lookup paths.
                    for (name, owner, _) in &mut wb.names {
                        if name == "Rate" && *owner == Some(0) {
                            *name = "OtherRate".into();
                        }
                    }
                }
                set_f(&mut wb, 0, 3, 2, "=B4+1");
                set_f(&mut wb, 1, 3, 2, "=First!C4+1");
                // Reconstruct the imported cache without evaluating any formula first.
                // A producer that captured First!Rate inside GlobalDoubleRate saved 198.
                let old = if shadowed { 198.0 } else { 20.0 };
                let direct = if shadowed { 99.0 } else { 10.0 };
                for (si, row, col, value) in [
                    (0, 2, 1, direct),
                    (0, 3, 1, old),
                    (0, 3, 2, old + 1.0),
                    (1, 2, 1, 10.0),
                    (1, 3, 1, 20.0),
                    (1, 3, 2, old + 2.0),
                ] {
                    wb.sheets[si].set_formula_cache(row, col, Value::Number(value));
                }
                let (mut deps, plan) = Deps::plan_loaded_formula_cache(&wb, Vec::new());
                if !shadowed {
                    assert_eq!(plan, OpenRecalc::Reuse, "reverse={reverse}, indexed={indexed}");
                    continue;
                }
                // First!B3 is correctly local. The exact same B4 formula on Second
                // has no local shadow. Only First!B4 needs to seed the closure.
                assert_eq!(
                    plan,
                    OpenRecalc::Dirty(vec![(0, 3, 1)]),
                    "reverse={reverse}, indexed={indexed}"
                );
                let OpenRecalc::Dirty(seeds) = plan else { unreachable!() };
                assert_eq!(formula::recalc_dirty(&mut wb, &deps, &seeds), 3);
                deps.mark_computed_baseline(&wb);
                let check = |wb: &Workbook, local: f64, global: f64| {
                    assert_eq!(wb.sheet(0).value(2, 1), Value::Number(local));
                    assert_eq!(wb.sheet(1).value(2, 1), Value::Number(global));
                    for si in 0..2 {
                        assert_eq!(wb.sheet(si).value(3, 1), Value::Number(global * 2.0));
                        assert_eq!(
                            wb.sheet(si).value(3, 2),
                            Value::Number(global * 2.0 + 1.0 + si as f64)
                        );
                    }
                };
                check(&wb, 99.0, 10.0);
                set_num(&mut wb, 0, 1, 0, 11.0);
                assert_eq!(formula::recalc_dirty(&mut wb, &deps, &[(0, 1, 0)]), 1);
                check(&wb, 11.0, 10.0);
                set_num(&mut wb, 0, 0, 0, 42.0);
                assert_eq!(formula::recalc_dirty(&mut wb, &deps, &[(0, 0, 0)]), 5);
                check(&wb, 11.0, 42.0);
            }
        }
    }
}

#[test]
fn declared_cache_rechecks_references_shadowed_by_a_callers_lexical_binding() {
    use sheetcore::formula::deps::OpenRecalc;

    for formula_text in ["=LET(Rate,999,B1)", "=LAMBDA(Rate,B1)(999)"] {
        let mut wb = Workbook::new_blank();
        wb.names.push(("Rate".into(), None, "Sheet1!$D$1".into()));
        wb.names.push(("Tax".into(), None, "17".into()));
        set_num(&mut wb, 0, 0, 3, 5.0);
        for (col, expr, value) in [
            (0, formula_text, 1998.0),
            (1, "=Rate*2", 1998.0),
            (2, "=A1+B1", 3996.0),
            (4, "=Tax", 17.0),
        ] {
            set_f(&mut wb, 0, 0, col, expr);
            wb.sheets[0].set_formula_cache(0, col, Value::Number(value));
        }
        let (deps, plan) = Deps::plan_loaded_formula_cache(&wb, vec![]);
        let OpenRecalc::Dirty(seeds) = plan else { panic!("{formula_text}: {plan:?}") };
        assert!(seeds.contains(&(0, 0, 1)), "{seeds:?}");
        assert_eq!(formula::recalc_dirty(&mut wb, &deps, &seeds), 3);
        for (col, result) in [(0, 10.0), (1, 10.0), (2, 20.0), (4, 17.0)] {
            assert_eq!(wb.sheet(0).value(0, col), Value::Number(result), "{formula_text}");
        }
    }
}

#[test]
fn declared_cache_follows_another_sheets_local_name_through_shared_inputs() {
    use sheetcore::formula::deps::OpenRecalc;
    for indexed in [false, true] {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Second"));
        wb.names.push(("rate".into(), Some(1), "Second!$D$1".into()));
        if indexed {
            for i in 0..5 {
                wb.names.push((format!("Other_{i}"), None, "7".into()));
            }
        }
        set_num(&mut wb, 1, 0, 3, 5.0);
        for (si, col, expr, old) in [
            (0, 0, "=LET(Rate,999,SUM(Second!A1:A2))", 3996.0),
            (1, 0, "=B1*2", 3996.0),
            (1, 1, "=Rate*2", 1998.0),
            (0, 4, "=LET(Rate,9,Rate*2)", 18.0),
        ] {
            set_f(&mut wb, si, 0, col, expr);
            wb.sheets[si].set_formula_cache(0, col, Value::Number(old));
        }
        let (deps, plan) = Deps::plan_loaded_formula_cache(&wb, vec![]);
        assert_eq!(plan, OpenRecalc::Dirty(vec![(1, 0, 1)]));
        let OpenRecalc::Dirty(seeds) = plan else { unreachable!() };
        assert_eq!(formula::recalc_dirty(&mut wb, &deps, &seeds), 3);
        assert_eq!(wb.sheet(0).value(0, 0), Value::Number(20.0));
        assert_eq!(wb.sheet(1).value(0, 0), Value::Number(20.0));
        assert_eq!(wb.sheet(1).value(0, 1), Value::Number(10.0));
        assert_eq!(wb.sheet(0).value(0, 4), Value::Number(18.0));
    }
}

#[test]
fn declared_cache_bounds_lexical_shadow_checks_for_whole_column_inputs() {
    use sheetcore::formula::deps::OpenRecalc;
    let mut wb = Workbook::new_blank();
    wb.names.push(("Rate".into(), None, "5".into()));
    set_f(&mut wb, 0, 0, 0, "=LET(Rate,999,SUM(B:B))");
    wb.sheets[0].set_formula_cache(0, 0, Value::Number(1998.0));
    set_f(&mut wb, 0, 100_000, 1, "=Rate*2");
    wb.sheets[0].set_formula_cache(100_000, 1, Value::Number(1998.0));
    // A terminal name with a constant body has no outgoing cell edges.
    // Repeat over the open-closure limit to cover the bounded fallback.
    for rows in [0, 65_536] {
        for row in 0..rows {
            set_f(&mut wb, 0, row, 1, "=1");
            wb.sheets[0].set_formula_cache(row, 1, Value::Number(1.0));
        }
        wb.sheets[0].set_formula_cache(0, 0, Value::Number(f64::from(rows) + 1998.0));
        let (_, plan) = Deps::plan_loaded_formula_cache(&wb, vec![]);
        assert_eq!(plan, OpenRecalc::Dirty(vec![(0, 100_000, 1)]));
    }
}

#[test]
fn declared_cache_rechecks_lexical_names_in_saved_xlsx_syntax() {
    use sheetcore::formula::deps::OpenRecalc;
    let dir = tempfile::tempdir().unwrap();
    for (case, expr) in ["=LET(Rate,999,B1)", "=LAMBDA(Rate,B1)(999)"]
        .into_iter()
        .enumerate()
    {
        let path = dir.path().join(format!("colliding-name-{case}.xlsx"));
        let mut wb = Workbook::new_blank();
        wb.names.push(("Rate".into(), None, "5".into()));
        for (col, text, old) in [
            (0, expr, 1998.0),
            (1, "=Rate*2", 1998.0),
            (2, "=B1+1", 1999.0),
        ] {
            set_f(&mut wb, 0, 0, col, text);
            wb.sheets[0].set_formula_cache(0, col, Value::Number(old));
        }
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        // Reproduce a producer claiming a complete calculation, leaving the
        // serialized parameter prefixes and every old cached result intact.
        let xml = String::from_utf8(sheetcore::xlsx::read_part(&path, "xl/workbook.xml").unwrap())
            .unwrap();
        let start = xml.find("<calcPr ").unwrap();
        let end = start + xml[start..].find("/>").unwrap() + 2;
        let mut declared = xml;
        declared.replace_range(start..end, r#"<calcPr calcId="191029"/>"#);
        sheetcore::patch::append_entry(&path, "xl/workbook.xml", declared.as_bytes()).unwrap();
        let (mut wb, diag) = sheetcore::xlsx::load_diag(&path).unwrap();
        assert!(
            diag.open_formula_cache.declared_current
                && diag.open_formula_cache.dirty_formulas.is_empty()
        );
        assert!(!wb.calc_pending && !wb.calc_manual);
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(1998.0));
        let (deps, plan) = Deps::plan_loaded_formula_cache(&wb, vec![]);
        assert_eq!(
            plan,
            OpenRecalc::Dirty(vec![(0, 0, 1)]),
            "{:?}",
            wb.sheet(0).get(0, 0)
        );
        let OpenRecalc::Dirty(seeds) = plan else {
            unreachable!()
        };
        assert_eq!(formula::recalc_dirty(&mut wb, &deps, &seeds), 3);
        for (col, result) in [(0, 10.0), (1, 10.0), (2, 11.0)] {
            assert_eq!(wb.sheet(0).value(0, col), Value::Number(result), "{expr}");
        }
    }
}

fn a09_apply_open_plan(wb: &mut Workbook) -> (&'static str, usize) {
    use sheetcore::formula::deps::OpenRecalc;
    assert!(!wb.calc_manual && !wb.calc_pending && !wb.load_incomplete);
    let (mut deps, plan) = Deps::plan_loaded_formula_cache(wb, Vec::new());
    match plan {
        OpenRecalc::Reuse => ("reuse", 0),
        OpenRecalc::Dirty(seeds) => {
            formula::recalc_dirty(wb, &deps, &seeds);
            deps.mark_computed_baseline(wb);
            ("dirty", seeds.len())
        }
        OpenRecalc::Full => {
            formula::recalc_all_force(wb);
            ("full", 0)
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum A09IndirectInput {
    Literal,
    Alias,
    Cell,
}

fn a09_indirect_owner(qualified: bool) {
    a09_check_indirect_input(A09IndirectInput::Literal, qualified);
}

fn a09_check_indirect_input(input: A09IndirectInput, qualified: bool) {
    for reverse in [false, true] {
        for indexed in [false, true] {
            let mut wb = name_scope_fixture(reverse, indexed);
            let target = if qualified { "First!Rate" } else { "Rate" };
            let expr = match input {
                A09IndirectInput::Literal => format!(r#"INDIRECT("{target}")*2"#),
                A09IndirectInput::Alias => {
                    // The alias itself is unambiguous. Only its definition can bind the wrong Rate.
                    wb.names.push(("RateAlias".into(), None, target.into()));
                    r#"INDIRECT("RateAlias")*2"#.to_string()
                }
                A09IndirectInput::Cell => {
                    set_txt(&mut wb, 0, 0, 3, target);
                    "INDIRECT(First!$D$1)*2".to_string()
                }
            };
            assert_eq!(wb.names.len() > 4, indexed);
            let definition = wb
                .names
                .iter_mut()
                .find(|(name, owner, _)| name == "GlobalDoubleRate" && owner.is_none())
                .unwrap();
            definition.2 = expr;
            // First!B3 directly reads the local 99, Second!B3 reads the global 10.
            // The old producer cached 198 at First!B4 in both cases.
            let old_second = if qualified { 198.0 } else { 20.0 };
            for (si, local, old) in [(0, 99.0, 198.0), (1, 10.0, old_second)] {
                set_f(&mut wb, si, 3, 2, "=B4+1");
                for (r, c, value) in [(2, 1, local), (3, 1, old), (3, 2, old + 1.0)] {
                    wb.sheets[si].set_formula_cache(r, c, Value::Number(value));
                }
            }
            let values = |book: &Workbook| {
                [0, 1].map(|si| [(2, 1), (3, 1), (3, 2)].map(|(r, c)| book.sheet(si).value(r, c)))
            };
            let expected = |first: f64, second: f64| {
                [
                    [99.0, first, first + 1.0].map(Value::Number),
                    [10.0, second, second + 1.0].map(Value::Number),
                ]
            };
            let before = values(&wb);
            assert_eq!(before, expected(198.0, old_second));
            let plan = a09_apply_open_plan(&mut wb);
            let opened = values(&wb);
            formula::recalc_all_force(&mut wb);
            let forced = values(&wb);
            eprintln!(
                "input={input:?} target={target} reverse={reverse} indexed={indexed} before={before:?} plan={plan:?} opened={opened:?} forced={forced:?}"
            );
            let correct = if qualified { 198.0 } else { 20.0 };
            assert_eq!(
                forced,
                expected(correct, correct),
                "F9 for {input:?} {target}"
            );
            assert_eq!(
                opened, forced,
                "automatic open disagrees with F9 for {input:?} {target}, plan={plan:?}"
            );
            if !qualified {
                assert_ne!(plan.0, "reuse", "{input:?} {target}");
            } else if !matches!(input, A09IndirectInput::Cell) {
                // A statically explicit sheet cannot capture the caller's Rate.
                // For computed text this check permits conservative recalculation.
                assert_eq!(plan, ("reuse", 0), "{input:?} {target}");
            }
        }
    }
}

#[test]
fn declared_cache_indirect_alias_walks_the_aliased_definition_before_reuse() {
    for qualified in [true, false] {
        a09_check_indirect_input(A09IndirectInput::Alias, qualified);
    }
}

#[test]
fn declared_cache_indirect_cell_text_rechecks_a_possible_definition_shadow() {
    for qualified in [true, false] {
        a09_check_indirect_input(A09IndirectInput::Cell, qualified);
    }
}

#[test]
fn declared_cache_indirect_in_global_definition_rechecks_shadow_and_downstream() {
    a09_indirect_owner(false);
}

#[test]
fn declared_cache_indirect_explicit_sheet_keeps_local_rate_on_both_sheets() {
    a09_indirect_owner(true);
}

// Same producer difference as completed_xlsx_refreshes_shadowed_name_and_downstream_without_forcing_ordinary_names.
// A spreadsheet without TEXTBEFORE legitimately stored 99, while a forced recalculation gives 10.
const A09_LEGACY_TAX: &str = r#"IFERROR(LEN(_xlfn.TEXTBEFORE("0123456789 x"," ")),99)"#;

#[test]
fn declared_cache_lexical_shadow_rechecks_matching_reader_but_keeps_unrelated_named_input() {
    for matching in [true, false] {
        let mut wb = Workbook::new_blank();
        wb.names.extend([
            ("CodeRate".into(), None, "5".into()),
            ("Tax".into(), None, A09_LEGACY_TAX.into()),
        ]);
        let input = if matching { "=CodeRate" } else { "=Tax" };
        let old = if matching { 999.0 } else { 99.0 };
        for (col, formula_text, cached) in [
            (0, "=LET(CodeRate,999,B1+CodeRate-999)", old),
            (1, input, old),
            (2, "=A1+B1", old * 2.0),
        ] {
            set_f(&mut wb, 0, 0, col, formula_text);
            wb.sheets[0].set_formula_cache(0, col, Value::Number(cached));
        }
        let row = |b: &Workbook| [0, 1, 2].map(|c| b.sheet(0).value(0, c));
        let expected = |n: f64| [n, n, n * 2.0].map(Value::Number);
        let before = row(&wb);
        assert_eq!(before, expected(old));
        let plan = a09_apply_open_plan(&mut wb);
        let opened = row(&wb);
        formula::recalc_all_force(&mut wb);
        let forced = row(&wb);
        eprintln!(
            "input={input} before={before:?} plan={plan:?} opened={opened:?} forced={forced:?}"
        );
        assert_eq!(forced, expected(if matching { 5.0 } else { 10.0 }));
        assert_eq!(
            opened,
            expected(if matching { 5.0 } else { 99.0 }),
            "input={input}, plan={plan:?}"
        );
        if !matching {
            assert_eq!(plan, ("reuse", 0));
        }
    }
}

#[test]
fn declared_cache_let_input_observes_only_bindings_live_at_the_reference() {
    // Use a fresh book per case. Otherwise the real dirty B1 in a positive
    // case could hide the unnecessary recalculation in the initializer control.
    for (expr, shadow_live) in [
        ("=LET(CodeRate,999,B1+CodeRate-999)", true),
        ("=LET(CodeRate,999,saved,B1,saved+CodeRate-999)", true),
        ("=LET(CodeRate,B1,CodeRate)", false),
        ("=LET(saved,B1,CodeRate,999,saved+CodeRate-999)", false),
    ] {
        let mut wb = Workbook::new_blank();
        wb.names
            .push(("CodeRate".into(), None, A09_LEGACY_TAX.into()));
        let old = if shadow_live { 999.0 } else { 99.0 };
        for (col, text, cached) in [
            (0, expr, old),
            (1, "=CodeRate", old),
            (2, "=A1+B1", old * 2.0),
        ] {
            set_f(&mut wb, 0, 0, col, text);
            wb.sheets[0].set_formula_cache(0, col, Value::Number(cached));
        }
        let row = |b: &Workbook| [0, 1, 2].map(|c| b.sheet(0).value(0, c));
        let expected = |n: f64| [n, n, n * 2.0].map(Value::Number);
        let before = row(&wb);
        assert_eq!(before, expected(old));
        let plan = a09_apply_open_plan(&mut wb);
        let opened = row(&wb);
        formula::recalc_all_force(&mut wb);
        let forced = row(&wb);
        eprintln!(
            "expr={expr} before={before:?} plan={plan:?} opened={opened:?} forced={forced:?}"
        );
        assert_eq!(forced, expected(10.0), "F9 for {expr}");
        if shadow_live {
            assert_eq!(opened, forced, "{expr}, plan={plan:?}");
            assert_eq!(plan, ("dirty", 1), "{expr}");
        } else {
            assert_eq!(opened, before, "{expr}, plan={plan:?}");
            assert_eq!(plan, ("reuse", 0), "{expr}");
        }
    }
}

fn a09_adjacent_column_fixture(two_ranges: bool) {
    let mut wb = Workbook::new_blank();
    wb.names.extend([
        ("CodeRate".into(), None, "5".into()),
        ("Tax".into(), None, A09_LEGACY_TAX.into()),
    ]);
    set_num(&mut wb, 0, 0, 1, 7.0);
    set_num(&mut wb, 0, 1, 1, 2.0);
    let (adjacent, expr) = if two_ranges {
        (4, "=LET(CodeRate,999,SUM(B:B)+SUM(D:D)+CodeRate-999)")
    } else {
        (2, "=LET(CodeRate,999,SUM(B:B)+CodeRate-999)")
    };
    set_f(&mut wb, 0, 0, 0, expr);
    wb.sheets[0].set_formula_cache(0, 0, Value::Number(9.0));
    let mut populated = 0;
    for rows in [65_535, 65_536] {
        for r in populated..rows {
            let (text, cached) = if r == 0 {
                ("=Tax", 99.0)
            } else if two_ranges && r == 1 {
                // E2 has the colliding spelling but is unreachable. A forced
                // calculation changes its legitimate producer cache from 104 to 15.
                ("=CodeRate+Tax", 104.0)
            } else {
                ("=CodeRate*2", 10.0)
            };
            set_f(&mut wb, 0, r, adjacent, text);
            wb.sheets[0].set_formula_cache(r, adjacent, Value::Number(cached));
        }
        populated = rows;
        let sample = |b: &Workbook| {
            [(0, 0), (0, adjacent), (1, adjacent), (rows - 1, adjacent)]
                .map(|(r, c)| b.sheet(0).value(r, c))
        };
        let before = sample(&wb);
        let witness = if two_ranges { 104.0 } else { 10.0 };
        assert_eq!(before, [9.0, 99.0, witness, 10.0].map(Value::Number));
        let plan = a09_apply_open_plan(&mut wb);
        let opened = sample(&wb);
        eprintln!("expr={expr} rows={rows} before={before:?} plan={plan:?} opened={opened:?}");
        if rows == 65_536 {
            formula::recalc_all_force(&mut wb);
            let forced = sample(&wb);
            let forced_witness = if two_ranges { 15.0 } else { 10.0 };
            eprintln!("expr={expr} rows={rows} forced={forced:?}");
            assert_eq!(forced, [9.0, 10.0, forced_witness, 10.0].map(Value::Number));
        }
        assert_eq!(
            opened, before,
            "unrelated cache changed at rows={rows}, plan={plan:?}"
        );
        assert_eq!(plan, ("reuse", 0), "rows={rows}");
    }
}

#[test]
fn declared_cache_whole_column_excludes_65536_unrelated_named_formulas_in_adjacent_column() {
    a09_adjacent_column_fixture(false);
}

#[test]
fn declared_cache_two_whole_columns_skip_65536_named_formulas_outside_both_ranges() {
    a09_adjacent_column_fixture(true);
}

#[test]
fn optional_lambda_keeps_shadowed_sum_at_declaration_and_call() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("optional.xlsx");
    let mut w = Workbook::new_blank();
    for (i, form) in [
        "=LAMBDA(SUM,SUM(3))(LAMBDA([x],x*2))",
        "=LAMBDA(SUM,SUM(3))(LAMBDA(x,x*2))",
        "=LAMBDA(twice,twice(3))(LAMBDA([x],x*2))",
        "=LET(SUM,LAMBDA([x],x*2),SUM(3))",
        "=LAMBDA(SUM,SUM(3))(LAMBDA([x],IF(ISOMITTED(x),0,x*2)))",
        "=SUM(3)",
    ]
    .into_iter()
    .enumerate()
    {
        set_f(&mut w, 0, i as u32, 0, form);
    }
    let verify = |w: &Workbook| {
        for i in 0..6 {
            assert!(w.sheet(0).formula_of(i, 0).is_some());
            assert_eq!(
                w.sheet(0).value(i, 0),
                Value::Number(if i == 5 { 3. } else { 6. }),
                "row {i}"
            );
        }
    };
    formula::recalc_all_force(&mut w);
    verify(&w);
    sheetcore::xlsx::save_atomic(&path, &w).unwrap();
    let xml = String::from_utf8(
        sheetcore::fixups::read_part_file(&path, "xl/worksheets/sheet1.xml").unwrap(),
    )
    .unwrap();
    let first = xml.split("</f>").next().unwrap();
    assert!(first.contains("_xlpm.SUM,_xlpm.SUM(3)"), "{first}");
    assert!(xml.contains(">SUM(3)</f>"));
    let mut read = sheetcore::xlsx::load(&path).unwrap();
    verify(&read);
    formula::recalc_all_force(&mut read);
    verify(&read);
}

#[test]
fn isref_and_row_obey_local_index_before_and_after_xlsx() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shadow-index.xlsx");
    let mut w = Workbook::new_blank();
    set_num(&mut w, 0, 0, 25, 123.);
    for (i, f) in [
        "=LET(INDEX,LAMBDA(x,y,7),ISREF(INDEX(Z1,1)))",
        "=LET(INDEX,LAMBDA(x,y,7),INDEX(Z1,1))",
        "=LET(Other,LAMBDA(x,y,7),ISREF(Other(Z1,1)))",
        "=ISREF(INDEX(Z1,1))",
        "=LET(INDEX,LAMBDA(x,y,7),ROW(INDEX(Z1,1)))",
        "=LET(INDEX,LAMBDA(x,y,7),SUM(INDEX(Z1,1)))",
        "=INDEX(Z1,1)+A2",
        "=A7+1",
        "=LET(INDEX,LAMBDA(x,y,x),ISREF(INDEX(Z1,1)))",
        "=LET(INDEX,LAMBDA(x,y,x),ROW(INDEX(Z1,1)))",
        "=LET(Other,LAMBDA(x,y,x),ISREF(Other(Z1,1)))",
    ]
    .into_iter()
    .enumerate()
    {
        set_f(&mut w, 0, i as u32, 0, f);
    }
    let verify = |w: &Workbook, base: f64| {
        let s = w.sheet(0);
        for (i, v) in [
            Value::Bool(false),
            Value::Number(7.),
            Value::Bool(false),
            Value::Bool(true),
            Value::Error(formula::ErrKind::Ref),
            Value::Number(7.),
            Value::Number(base + 7.),
            Value::Number(base + 8.),
            Value::Bool(true),
            Value::Number(1.),
            Value::Bool(true),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(s.value(i as u32, 0), v, "row {}", i + 1);
        }
    };
    formula::recalc_all_force(&mut w);
    verify(&w, 123.);
    sheetcore::xlsx::save_atomic(&path, &w).unwrap();
    let mut read = sheetcore::xlsx::load(&path).unwrap();
    verify(&read, 123.);
    formula::recalc_all_force(&mut read);
    verify(&read, 123.);
    let deps = Deps::build_after_recalc(&read);
    let affected = deps.closure(&[(0, 0, 25)]);
    assert!(affected.contains(&(0, 6, 0)) && affected.contains(&(0, 7, 0)));
    set_num(&mut read, 0, 0, 25, 19.);
    let n = formula::recalc_dirty(&mut read, &deps, &[(0, 0, 25)]);
    assert!(n >= 2);
    verify(&read, 19.);
    formula::recalc_all_force(&mut read);
    verify(&read, 19.);
}

fn assert_cf_scalar_rules_and_print(date_cases: bool) {
    use sheetcore::{cf::*, model::DateSystem, print, xlsx};
    let temp = tempfile::tempdir().unwrap();
    for sys in [DateSystem::D1900, DateSystem::D1904] {
        let mut w = Workbook::new_blank();
        w.date_system = sys;
        let date = |y| Value::Number(formula::date_to_serial_in(sys, y, 1, 1).unwrap());
        let cases = if date_cases {
            vec![
                (date(2026), "DATE(2026,1,1)", true),
                (date(1926), "DATE(26,1,1)", true),
                (date(2026), "date(2026,1,1)", true),
                (date(1927), "DATE(26,1,1)", false),
            ]
        } else {
            vec![
                (Value::text("AB"), r#""A"&"B""#, true),
                (Value::text("A\"B"), r#""A""B""#, true),
                (Value::text("AB"), r#""AB""#, true),
                (Value::text("A\"\"B"), r#""A""B""#, false),
            ]
        };
        let s = &mut w.sheets[0];
        s.cf.dxfs.push(Dxf {
            fill: Some([255, 0, 0]),
            ..Default::default()
        });
        for (i, (v, f, _)) in cases.iter().enumerate() {
            let r = i as u32;
            s.set(
                r,
                0,
                Cell {
                    value: v.clone(),
                    formula: None,
                },
            );
            let kind = CfKind::CellIs {
                op: CfOp::Equal,
                a: (*f).into(),
                b: String::new(),
                dxf: 0,
            };
            s.cf.blocks.push(CfBlock {
                ranges: vec![(r, 0, r, 0)],
                rules: vec![CfRule {
                    kind,
                    priority: r + 1,
                    stop: false,
                }],
                pivot: false,
            });
        }
        s.cf_dirty = true;
        let path = temp.path().join(format!("cell-is-{sys:?}.xlsx"));
        xlsx::save_atomic(&path, &w).unwrap();
        let read = xlsx::load(&path).unwrap();
        for w in [&w, &read] {
            assert_eq!(w.date_system, sys);
            let s = w.sheet(0);
            let mut st = CfStats::default();
            compute_stats(&s.cf, s, &mut st);
            for (i, (_, expr, expected)) in cases.iter().enumerate() {
                let value = |f: &str| match formula::eval_formula(w, 0, &format!("={f}")) {
                    FValue::Text(t) => Value::Text(t),
                    FValue::Number(n) => Value::Number(n),
                    v => panic!("unexpected threshold {f}: {v:?}"),
                };
                let r = i as u32;
                assert_eq!(s.value(r, 0) == value(expr), *expected, "{sys:?} {expr}");
                let overlay =
                    overlay_at_with_eval_in(&s.cf, &st, s, r, 0, |f, _, _| Some(value(f)), sys);
                assert_eq!(overlay.fill.is_some(), *expected, "{sys:?} {expr}");
            }
            let layout = print::paginate(s, &print::effective_page_setup(w, 0));
            let page = print::page_ops(w, 0, &layout, 0);
            assert_eq!(
                page.rects
                    .iter()
                    .filter(|rect| rect.4 == [255, 0, 0])
                    .count(),
                3
            );
        }
    }
}
#[test]
fn cell_is_date_uses_workbook_epoch_and_excel_short_year_in_grid_and_print() {
    assert_cf_scalar_rules_and_print(true);
}
#[test]
fn cell_is_text_distinguishes_concatenation_escaping_and_plain_literal() {
    assert_cf_scalar_rules_and_print(false);
}

#[test]
fn real_quoted_tab_references_at_filter_tail_are_detail_rows() {
    use sheetcore::sort_filter::expanded_ordinary_autofilter_range as expanded;
    for (tab, expr, last) in [
        ("SUBTOTAL(1)", "='SUBTOTAL(1)'!A1", 2),
        ("AGGREGATE(1)", "='AGGREGATE(1)'!A1", 2),
        ("O'SUBTOTAL(1)", "='O''SUBTOTAL(1)'!A1", 2),
        ("Data", "=Data!A1", 2),
        ("Data", r#"=LEN("SUBTOTAL(1)")"#, 2),
        ("Data", "=SUBTOTAL(9,B2:B2)", 1),
        ("Data", "=AGGREGATE(9,0,B2:B2)", 1),
    ] {
        let mut w = Workbook::new_blank();
        w.sheets.push(Sheet::new(tab));
        set_num(&mut w, 1, 0, 0, 99.);
        set_txt(&mut w, 0, 0, 0, "key");
        set_txt(&mut w, 0, 0, 1, "amt");
        set_txt(&mut w, 0, 1, 0, "A");
        set_num(&mut w, 0, 1, 1, 2.);
        assert_eq!(expanded(w.sheet(0), (0, 0, 1, 1), &[]), (0, 0, 1, 1));
        set_txt(&mut w, 0, 2, 0, "B");
        set_f(&mut w, 0, 2, 1, expr);
        formula::recalc_all_force(&mut w);
        if expr.contains('!') {
            assert_eq!(w.sheet(0).value(2, 1), Value::Number(99.), "{expr}");
        }
        assert_eq!(
            expanded(w.sheet(0), (0, 0, 1, 1), &[]),
            (0, 0, last, 1),
            "{expr}"
        );
    }
}

#[test]
fn break_repeated_external_interval_inside_a_name_preserves_other_links() {
    use sheetcore::{
        xlinks::{ExternalBook, break_link_with_undo},
        xlsx,
    };
    let dir = tempfile::tempdir().unwrap();
    for (i, range) in ["[1]Data!A1:A3", "[1]Data!A1:[1]Data!A3"]
        .into_iter()
        .enumerate()
    {
        let mut w = Workbook::new_blank();
        for (index, name, base) in [(1, "prices.xlsx", 1.), (2, "other.xlsx", 81.)] {
            let mut book = ExternalBook {
                index,
                target: name.into(),
                sheets: vec!["Data".into()],
                refreshed: true,
                ..Default::default()
            };
            for r in 0..3 {
                book.cache.insert((0, r, 0), Value::Number(base + r as f64));
            }
            w.links.push(book);
        }
        w.names
            .push(("Total".into(), None, format!("SUM({range})")));
        w.names_dirty = true;
        set_f(&mut w, 0, 0, 0, "=Total");
        set_f(&mut w, 0, 0, 1, &format!("=SUM({range})"));
        set_f(&mut w, 0, 0, 2, "=[2]Data!A1");
        let path = dir.path().join(format!("before-{i}.xlsx"));
        w.path = Some(path.clone());
        let check = |w: &mut Workbook, remaining: usize| {
            formula::recalc_all_force(w);
            assert_eq!(w.links.len(), remaining);
            assert_eq!(
                w.sheet(0).value(0, 0),
                Value::Number(6.),
                "{range} {:?}",
                w.names
            );
            assert_eq!(w.sheet(0).value(0, 1), Value::Number(6.));
            assert_eq!(w.sheet(0).value(0, 2), Value::Number(81.));
            assert!(
                w.sheet(0)
                    .formula_of(0, 2)
                    .unwrap()
                    .contains(&format!("[{remaining}]"))
            );
            assert!(!w.names[0].2.contains("#REF!"));
            if remaining == 1 {
                assert!(!w.names[0].2.contains("[1]"));
            }
        };
        check(&mut w, 2);
        xlsx::save_atomic(&path, &w).unwrap();
        let mut w = xlsx::load(&path).unwrap();
        check(&mut w, 2);
        let change = break_link_with_undo(&mut w, 0).unwrap();
        check(&mut w, 1);
        let out = dir.path().join(format!("after-{i}.xlsx"));
        xlsx::save_atomic(&out, &w).unwrap();
        check(&mut xlsx::load(&out).unwrap(), 1);
        change.apply(&mut w, false);
        check(&mut w, 2);
        change.apply(&mut w, true);
        check(&mut w, 1);
    }
}
