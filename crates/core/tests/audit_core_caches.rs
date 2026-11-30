//! Wave 2a regression tests for Core Caches, Criteria Indexes, Compiled Fast-Paths & Dependency Graph:
//! - DA-11 (`compiled.rs`): 3-arg `AVERAGEIF` expanded `sum_range` dependencies (incl. spill & incremental recalc)
//! - DA-10 (`deps.rs`): `LET`/`LAMBDA` locals never shadow Defined Name dependencies
//! - PIU-4 (`deps.rs`): Bare Excel Table refs (`Table1`) record static `#Data` dependencies
//! - CA-1 / CA-2 / CA-10 / CA-25 (`criteria_ranges.rs`, `conditional_index.rs`, `lookup_cache.rs`):
//!   array criteria lifting, finite numeric parsing, untrimmed criteria, `=`/`<>`/`""`, blank crit -> 0,
//!   typed Bool/Error criteria, exact IEEE equality (`1E-17 != 0`, `1+EPS != 1`), and `~` wildcard escaping.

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

    // CA-10 exact IEEE (1E-17 != 0, 1 + EPS != 1) & CA-25 `~` escape on non-wildcard char
    let mut wb7 = Workbook::new_blank();
    set_num(&mut wb7, 0, 0, 0, 1e-17);
    set_num(&mut wb7, 0, 1, 0, 0.0);
    set_num(&mut wb7, 0, 2, 0, 1.0 + f64::EPSILON);
    set_txt(&mut wb7, 0, 3, 0, "a~b");
    set_txt(&mut wb7, 0, 4, 0, "ab");
    assert_eq!(formula::eval_formula(&wb7, 0, "=COUNTIF(OFFSET(A1,0,0,2,1),0)"), FValue::number(1.0));
    assert_eq!(formula::eval_formula(&wb7, 0, r#"=COUNTIF(OFFSET(A1,0,0,2,1),"<>0")"#), FValue::number(1.0));
    assert_eq!(formula::eval_formula(&wb7, 0, "=COUNTIF(OFFSET(A1,0,0,3,1),1)"), FValue::number(0.0));
    assert_eq!(formula::eval_formula(&wb7, 0, r#"=COUNTIF(OFFSET(A4,0,0,2,1),"a~b")"#), FValue::number(1.0));
}

#[test]
fn ca10_indexed_ordered_and_match_criteria_reject_1e17_as_zero_and_1_plus_eps_as_1() {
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
    assert_eq!(formula::eval_formula(&wb, 0, r#"=COUNTIFS(A1:A300,"=1")"#), FValue::number(1.0));
    assert_eq!(formula::eval_formula(&wb, 0, r#"=SUMIFS(B1:B300,A1:A300,"<>1")"#), FValue::number(299.0));
}
