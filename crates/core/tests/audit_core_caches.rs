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
