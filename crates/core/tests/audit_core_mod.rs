//! Wave 2b (`codex/fix-core-mod`) comprehensive integration tests for ALL P0/P1/P2
//! `crates/core/src/formula/mod.rs` fixes from consolidated audit #13.

use sheetcore::formula::{eval_formula, recalc_all_force, ErrKind, FValue};
use sheetcore::model::{Cell, CellRef, Sheet, Value, Workbook};
use sheetcore::table::Table;
use sheetcore::xlinks::{ExternalBook, ExternalCache};

fn eval_at(wb: &Workbook, si: usize, r: u32, c: u32, src: &str) -> Value {
    let mut copy = wb.clone();
    copy.sheets[si].set(r, c, f(src));
    recalc_all_force(&mut copy);
    copy.sheets[si].value(r, c)
}

fn make_ext_book(index: usize, name: &str) -> ExternalBook {
    ExternalBook {
        index,
        part: format!("xl/externalLinks/externalLink{index}.xml"),
        target: name.into(),
        abs: None,
        sheets: vec!["Sheet1".into()],
        defined_names: vec![],
        cache: ExternalCache::new(),
        refreshed: true,
    }
}

fn num(v: f64) -> Cell {
    Cell { value: Value::Number(v), formula: None }
}
fn txt(s: &str) -> Cell {
    Cell { value: Value::Text(s.into()), formula: None }
}
fn f(s: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(s.into()) }
}

fn as_array(v: FValue) -> (usize, usize, Vec<FValue>) {
    match v {
        FValue::Array(a) => (a.rows, a.cols, a.data.as_ref().clone()),
        other => panic!("expected Array, got {other:?}"),
    }
}

// ============================================================================
// Track 1: Parser & Lexer (PIU-1, PIU-6, PIU-12, PIU-19, DA-7, LR-23, DA-19)
// ============================================================================

#[test]
fn track1_lexer_and_parser_fixes() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Sheet1".into();
    wb.sheets[0].set(0, 4, f("=SEQUENCE(3)")); // E1:E3 = 1,2,3
    wb.sheets[0].set(0, 0, num(10.0));
    wb.sheets[0].set(1, 0, num(20.0));
    wb.sheets[0].set(2, 0, num(30.0));
    wb.sheets[0].set(0, 1, num(1.0));
    wb.sheets[0].set(1, 1, num(2.0));
    wb.sheets[0].set(2, 1, num(3.0));
    wb.sheets[0].set(0, 2, num(100.0));
    wb.sheets[0].set(1, 2, num(200.0));
    wb.sheets[0].set(2, 2, num(300.0));
    wb.sheets[0].set(0, 3, num(5.0));
    wb.sheets[0].set(1, 3, num(6.0));
    wb.sheets[0].set(2, 3, num(7.0));

    let mut s2 = Sheet::new("Sheet2");
    s2.set(0, 0, num(1.0));
    s2.set(1, 0, num(2.0));
    s2.set(2, 0, num(3.0));
    s2.set(3, 0, num(4.0));
    s2.set(4, 0, num(5.0));
    wb.sheets.push(s2);

    let mut st = Sheet::new("TRUE");
    st.set(0, 0, num(777.0));
    wb.sheets.push(st);
    let mut sf = Sheet::new("FALSE");
    sf.set(0, 0, num(888.0));
    wb.sheets.push(sf);

    recalc_all_force(&mut wb);

    // PIU-1: `=E1#/2` and `=#N/A/2`
    let (r, c, vals) = as_array(eval_formula(&wb, 0, "=E1#/2"));
    assert_eq!((r, c), (3, 1));
    assert_eq!(vals, vec![FValue::Number(0.5), FValue::Number(1.0), FValue::Number(1.5)]);
    assert_eq!(eval_formula(&wb, 0, "=#N/A/2"), FValue::Error(ErrKind::Na));

    // PIU-6: `Sheet2!A1:Sheet2!A3`, `Sheet2!A1:INDEX(...)`, mismatched sheets -> #REF!
    assert_eq!(eval_formula(&wb, 0, "=SUM(Sheet2!A1:Sheet2!A3)"), FValue::Number(6.0));
    assert_eq!(eval_formula(&wb, 0, "=SUM(Sheet2!A1:INDEX(Sheet2!A1:A5,3))"), FValue::Number(6.0));
    assert_eq!(eval_formula(&wb, 0, "=SUM(A1:Sheet1!A3)"), FValue::Number(60.0));
    assert_eq!(eval_formula(&wb, 0, "=SUM(Sheet1!A1:Sheet2!A3)"), FValue::Error(ErrKind::Ref));

    // PIU-12: quoted `'TRUE'!A1`/`'FALSE'!A1` & unary `+` in array constants
    assert_eq!(eval_formula(&wb, 0, "='TRUE'!A1"), FValue::Number(777.0));
    assert_eq!(eval_formula(&wb, 0, "='FALSE'!A1"), FValue::Number(888.0));
    assert_eq!(
        as_array(eval_formula(&wb, 0, "={+1,+2;+3,-4}")),
        (2, 2, vec![FValue::Number(1.0), FValue::Number(2.0), FValue::Number(3.0), FValue::Number(-4.0)])
    );

    // PIU-19: jagged array constant rejected with #VALUE!
    assert_eq!(eval_formula(&wb, 0, "={1,2;3}"), FValue::Error(ErrKind::Value));

    // DA-7 parser: empty args in immediate lambda call
    assert_eq!(
        eval_formula(&wb, 0, "=LAMBDA(x,y,IF(ISOMITTED(x),y,x+y))(,5)"),
        FValue::Number(5.0)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=LAMBDA(x,y,IF(ISOMITTED(y),x,x+y))(5,)"),
        FValue::Number(5.0)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=LAMBDA(x,y,AND(ISOMITTED(x),ISOMITTED(y)))(,)"),
        FValue::Bool(true)
    );

    // LR-23: space intersection with RHS func, LHS spill, parens, ref-func LHS
    assert_eq!(eval_formula(&wb, 0, "=SUM(A1:C3 INDEX(A1:C3,2,0))"), FValue::Number(222.0));
    assert_eq!(eval_formula(&wb, 0, "=SUM(E1# E2:E5)"), FValue::Number(5.0));
    assert_eq!(eval_formula(&wb, 0, "=SUM((D1:D3) (D2:D3))"), FValue::Number(13.0));
    assert_eq!(eval_formula(&wb, 0, "=SUM(INDEX(A1:C3,2,0) (B1:B3))"), FValue::Number(2.0));

    // DA-19 parser: `@A1:A5%` binds `@` tighter than `%`
    assert_eq!(eval_at(&wb, 0, 1, 5, "=@A1:A3%"), Value::Number(0.2));
}

// ============================================================================
// Track 2: Lookup, Reference & Indexing (LR-1..29, PIU-4)
// ============================================================================

#[test]
fn track2_vlookup_hlookup_match_lifting_and_blank_semantics() {
    let mut wb = Workbook::new_blank();
    // A1:C3 = {"a",10,100; "b",20,200; "c",30,300}
    wb.sheets[0].set(0, 0, txt("a"));
    wb.sheets[0].set(0, 1, num(10.0));
    wb.sheets[0].set(0, 2, num(100.0));
    wb.sheets[0].set(1, 0, txt("b"));
    wb.sheets[0].set(1, 1, num(20.0));
    wb.sheets[0].set(1, 2, num(200.0));
    wb.sheets[0].set(2, 0, txt("c"));
    wb.sheets[0].set(2, 1, num(30.0));
    wb.sheets[0].set(2, 2, num(300.0));
    // E1:E2 = {"a"; "c"}
    wb.sheets[0].set(0, 4, txt("a"));
    wb.sheets[0].set(1, 4, txt("c"));

    // LR-1: array lifting on lookup_value and col_index_num
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=VLOOKUP(E1:E2,A1:C3,2,FALSE)")),
        (2, 1, vec![FValue::Number(10.0), FValue::Number(30.0)])
    );
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=VLOOKUP(\"a\",A1:C3,{2,3},FALSE)")),
        (1, 2, vec![FValue::Number(10.0), FValue::Number(100.0)])
    );
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=MATCH(E1:E2,A1:A3,0)")),
        (2, 1, vec![FValue::Number(1.0), FValue::Number(3.0)])
    );

    // LR-8: MATCH rejects 2D lookup_array with #N/A
    assert_eq!(eval_formula(&wb, 0, "=MATCH(10,A1:B2,0)"), FValue::Error(ErrKind::Na));
    assert_eq!(eval_formula(&wb, 0, "=MATCH(2,{1,2;3,4},0)"), FValue::Error(ErrKind::Na));

    // LR-10: whole-row / whole-col col_idx beyond used sheet bounds returns Empty (0), not #REF!
    assert_eq!(eval_formula(&wb, 0, "=VLOOKUP(\"a\",1:2,10,FALSE)"), FValue::Empty);
    assert_eq!(eval_formula(&wb, 0, "=HLOOKUP(\"a\",A:B,10,FALSE)"), FValue::Empty);

    // LR-15: VLOOKUP col_idx/range_lookup validation & MATCH trailing empty arg
    assert_eq!(eval_formula(&wb, 0, "=VLOOKUP(\"a\",A1:C3,0,FALSE)"), FValue::Error(ErrKind::Value));
    assert_eq!(eval_formula(&wb, 0, "=VLOOKUP(\"a\",A1:C3,\"bad\",FALSE)"), FValue::Error(ErrKind::Value));
    assert_eq!(eval_formula(&wb, 0, "=VLOOKUP(\"a\",A1:C3,2,\"bad\")"), FValue::Error(ErrKind::Value));
    assert_eq!(eval_formula(&wb, 0, "=VLOOKUP(\"a\",A1:C3,2,1/0)"), FValue::Error(ErrKind::Div0));
    assert_eq!(eval_formula(&wb, 0, "=VLOOKUP(\"a\",A1:C3,4,FALSE)"), FValue::Error(ErrKind::Ref));

    // LR-2: blank key coerces to 0 and never matches blank table cells
    let mut wb2 = Workbook::new_blank();
    wb2.sheets[0].set(0, 0, num(0.0));
    wb2.sheets[0].set(0, 1, txt("zero"));
    wb2.sheets[0].set(1, 0, num(1.0));
    wb2.sheets[0].set(1, 1, txt("one"));
    assert_eq!(eval_formula(&wb2, 0, "=VLOOKUP(E1,A1:B2,2,FALSE)"), FValue::Text("zero".into()));
    assert_eq!(eval_formula(&wb2, 0, "=MATCH(E1,A1:A2,0)"), FValue::Number(1.0));

    let mut wb3 = Workbook::new_blank();
    wb3.sheets[0].set(0, 0, num(1.0));
    wb3.sheets[0].set(0, 1, txt("one"));
    // A2 is blank, B2 = "BLANK"
    wb3.sheets[0].set(1, 1, txt("BLANK"));
    wb3.sheets[0].set(2, 0, num(2.0));
    wb3.sheets[0].set(2, 1, txt("two"));
    assert_eq!(eval_formula(&wb3, 0, "=VLOOKUP(E1,A1:B3,2,FALSE)"), FValue::Error(ErrKind::Na));
    assert_eq!(eval_formula(&wb3, 0, "=MATCH(\"\",OFFSET(A1,0,0,3,1),0)"), FValue::Error(ErrKind::Na));
    // LR-15: MATCH(2, A1:A3, ) uses 0 (exact) -> 3 (even when A2 is blank / unsorted)
    assert_eq!(eval_formula(&wb3, 0, "=MATCH(2,A1:A3,)"), FValue::Number(3.0));
}

#[test]
fn track2_choose_index_row_rows_union_and_ext_clamping() {
    let mut wb = Workbook::new_blank();
    for r in 0..4u32 {
        for c in 0..3u32 {
            wb.sheets[0].set(r, c, num((r * 3 + c + 1) as f64));
        }
    }
    // LR-4 & LR-29: CHOOSE full range return, array index lifting, out-of-range #VALUE!, lazy eval
    assert_eq!(eval_formula(&wb, 0, "=SUM(CHOOSE(1,A1:A3,B1:B3))"), FValue::Number(12.0));
    assert_eq!(
        eval_formula(&wb, 0, "=VLOOKUP(5,CHOOSE({1,2},B1:B3,A1:A3),2,FALSE)"),
        FValue::Number(4.0)
    );
    assert_eq!(eval_formula(&wb, 0, "=CHOOSE(5,\"a\",\"b\")"), FValue::Error(ErrKind::Value));
    assert_eq!(eval_formula(&wb, 0, "=CHOOSE(0,\"a\",\"b\")"), FValue::Error(ErrKind::Value));
    assert_eq!(eval_formula(&wb, 0, "=CHOOSE(1,\"ok\",1/0)"), FValue::Text("ok".into()));
    assert_eq!(eval_formula(&wb, 0, "=SUM(A1:CHOOSE(0,B1,C1))"), FValue::Error(ErrKind::Value));

    // LR-5: ROW/COLUMN return arrays on static ranges & validate sheet
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=ROW(A1:A4)")),
        (4, 1, vec![FValue::Number(1.0), FValue::Number(2.0), FValue::Number(3.0), FValue::Number(4.0)])
    );
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=ROW(A3:A1)")),
        (3, 1, vec![FValue::Number(1.0), FValue::Number(2.0), FValue::Number(3.0)])
    );
    assert_eq!(eval_formula(&wb, 0, "=ROW(NoSheet!A1)"), FValue::Error(ErrKind::Ref));
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=COLUMN(A1:C1)")),
        (1, 3, vec![FValue::Number(1.0), FValue::Number(2.0), FValue::Number(3.0)])
    );

    // LR-6: ROWS/COLUMNS uncropped dims & error propagation
    assert_eq!(eval_formula(&wb, 0, "=ROWS(A:A)"), FValue::Number(1_048_576.0));
    assert_eq!(eval_formula(&wb, 0, "=COLUMNS(1:1)"), FValue::Number(16_384.0));
    assert_eq!(eval_formula(&wb, 0, "=ROWS(1/0)"), FValue::Error(ErrKind::Div0));
    assert_eq!(eval_formula(&wb, 0, "=ROWS(NoSheet!A1:A5)"), FValue::Error(ErrKind::Ref));

    // LR-7, LR-13, LR-14: INDEX array lifting, 2D 2-arg #REF!, trailing empty col, 4-arg area_num
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=INDEX(A1:C4,{1;3},{2,3})")),
        (2, 2, vec![FValue::Number(2.0), FValue::Number(3.0), FValue::Number(8.0), FValue::Number(9.0)])
    );
    assert_eq!(eval_formula(&wb, 0, "=INDEX(A1:C3,2)"), FValue::Error(ErrKind::Ref));
    assert_eq!(eval_formula(&wb, 0, "=INDEX(A1:C3,0)"), FValue::Error(ErrKind::Ref));
    assert_eq!(eval_formula(&wb, 0, "=INDEX(A1:C1,3,)"), FValue::Error(ErrKind::Ref));
    assert_eq!(eval_formula(&wb, 0, "=INDEX(A1:C1,3)"), FValue::Number(3.0));
    assert_eq!(eval_formula(&wb, 0, "=INDEX(A1:B2,1,1,2)"), FValue::Error(ErrKind::Ref));
    assert_eq!(eval_formula(&wb, 0, "=INDEX(A1:B2,1,1,0)"), FValue::Error(ErrKind::Value));
    assert_eq!(eval_formula(&wb, 0, "=INDEX((A1:B2,B3:C4),2,1)"), FValue::Number(4.0));
    assert_eq!(eval_formula(&wb, 0, "=INDEX((A1:B2,B3:C4),2,1,2)"), FValue::Number(11.0));
    assert_eq!(eval_formula(&wb, 0, "=INDEX((A1:B2,B3:C4),2,1,)"), FValue::Error(ErrKind::Value));

    // LR-9: Union operator stays single Arg in LARGE/RANK, standalone union -> #VALUE!
    assert_eq!(eval_formula(&wb, 0, "=LARGE((A1:A2,C1:C2),2)"), FValue::Number(4.0));
    assert_eq!(eval_formula(&wb, 0, "=RANK(4,(A1:A2,C1:C2))"), FValue::Number(2.0));
    assert_eq!(eval_formula(&wb, 0, "=(A1:A2,C1:C2)"), FValue::Error(ErrKind::Value));

    // LR-11 & LR-29: External workbook out-of-bounds clamping & refreshed-empty book
    let mut link = make_ext_book(1, "Data.xlsx");
    link.cache.insert((0, 0, 0), Value::Text("Target".into()));
    wb.links.push(link);
    assert_eq!(
        eval_formula(&wb, 0, "=MATCH(\"Target\",[1]Sheet1!A100:A300000,0)"),
        FValue::Error(ErrKind::Na)
    );
    let empty_link = make_ext_book(2, "Empty.xlsx");
    wb.links.push(empty_link);
    assert_eq!(
        eval_formula(&wb, 0, "=MATCH(\"Target\",[2]Sheet1!A1:A10,0)"),
        FValue::Error(ErrKind::Na)
    );
}

#[test]
fn track2_refs_indirect_address_areas_xlookup_tables_and_3d_rejection() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Sheet1".into();
    wb.sheets[0].set(0, 0, f("=1/0")); // A1 = #DIV/0!
    wb.sheets[0].set(0, 1, num(10.0));
    wb.sheets[0].set(1, 1, num(20.0));
    wb.sheets[0].set(2, 1, num(30.0));
    wb.sheets[0].set(0, 2, txt("a"));
    wb.sheets[0].set(1, 2, txt("b"));
    wb.sheets[0].set(2, 2, txt("c"));
    wb.sheets[0].set(0, 4, f("=SEQUENCE(3)")); // E1# = {1;2;3}
    wb.sheets[0].set(0, 5, f("=FILTER(B1:B3,B1:B3>999,\"none\")")); // F1# scalar dynamic
    wb.sheets[0].set(0, 6, f("=IF(FALSE,SEQUENCE(3),42)")); // G1# scalar dynamic
    wb.sheets[0].set(0, 7, num(99.0)); // H1 plain cell

    // Excel Table1 at J1:K4 (header row J1:K1, data J2:K4)
    wb.sheets[0].set(0, 9, txt("Item"));
    wb.sheets[0].set(0, 10, txt("Amt"));
    wb.sheets[0].set(1, 9, txt("x"));
    wb.sheets[0].set(1, 10, num(11.0));
    wb.sheets[0].set(2, 9, txt("y"));
    wb.sheets[0].set(2, 10, num(22.0));
    wb.sheets[0].set(3, 9, txt("z"));
    wb.sheets[0].set(3, 10, num(33.0));
    wb.sheets[0].tables.push(Table {
        name: "Table1".into(),
        display: "Table1".into(),
        range: (0, 9, 3, 10),
        columns: vec!["Item".into(), "Amt".into()],
        column_ids: vec![1, 2],
        header_row: true,
        totals_row: false,
        style_name: "TableStyleMedium2".into(),
        totals_fns: vec![],
        calculated_columns: Default::default(),
        filter: None,
    });
    wb.names.push(("MyCell".into(), None, "=Sheet1!$B$2".into()));

    let mut q1 = Sheet::new("Q1!Sales");
    q1.set(0, 0, num(123.0));
    wb.sheets.push(q1);
    let mut bobs = Sheet::new("Bob's");
    bobs.set(0, 0, num(456.0));
    wb.sheets.push(bobs);

    recalc_all_force(&mut wb);

    // LR-16: ISREF checks reference validity without collapsing to value; IF/CHOOSE ref return
    assert_eq!(eval_formula(&wb, 0, "=ISREF(INDIRECT(\"A1\"))"), FValue::Bool(true));
    assert_eq!(eval_formula(&wb, 0, "=ISREF(INDEX({1,2,3},2))"), FValue::Bool(false));
    assert_eq!(eval_formula(&wb, 0, "=ISREF(IF(TRUE,A1,B1))"), FValue::Bool(true));
    assert_eq!(eval_formula(&wb, 0, "=ISREF(CHOOSE(1,A1,B1))"), FValue::Bool(true));
    assert_eq!(eval_formula(&wb, 0, "=ISREF((A1,B1))"), FValue::Bool(true));
    assert_eq!(eval_formula(&wb, 0, "=SUM(B1:IF(B1>0,B3,B2))"), FValue::Number(60.0));

    // LR-17: spill # on scalar dynamic formulas vs non-spill cells
    assert_eq!(eval_formula(&wb, 0, "=F1#"), FValue::Text("none".into()));
    assert_eq!(eval_formula(&wb, 0, "=ISREF(F1#)"), FValue::Bool(true));
    assert_eq!(eval_formula(&wb, 0, "=G1#"), FValue::Number(42.0));
    assert_eq!(eval_formula(&wb, 0, "=ROW(H1#)"), FValue::Error(ErrKind::Ref));
    assert_eq!(eval_formula(&wb, 0, "=ISREF(H1#)"), FValue::Bool(false));

    // LR-18: INDIRECT spill #, quoted !/' sheet names, R1C1 defined name, rejected Sheet1!A1:Sheet1!A3
    assert_eq!(eval_formula(&wb, 0, "=SUM(INDIRECT(\"E1#\"))"), FValue::Number(6.0));
    assert_eq!(eval_formula(&wb, 0, "=INDIRECT(\"'Q1!Sales'!A1\")"), FValue::Number(123.0));
    assert_eq!(eval_formula(&wb, 0, "=INDIRECT(\"'Bob''s'!A1\")"), FValue::Number(456.0));
    assert_eq!(eval_formula(&wb, 0, "=INDIRECT(\"MyCell\",FALSE)"), FValue::Number(20.0));
    assert_eq!(eval_formula(&wb, 0, "=SUM(INDIRECT(\"Sheet1!B1:Sheet1!B3\"))"), FValue::Error(ErrKind::Ref));

    // LR-19 & LR-29: ADDRESS quoting & array lifting
    assert_eq!(
        eval_formula(&wb, 0, "=ADDRESS(1,1,1,TRUE,\"Sheet 2\")"),
        FValue::Text("'Sheet 2'!$A$1".into())
    );
    assert_eq!(
        eval_formula(&wb, 0, "=ADDRESS(1,1,1,TRUE,\"Bob's\")"),
        FValue::Text("'Bob''s'!$A$1".into())
    );
    assert_eq!(
        eval_formula(&wb, 0, "=ADDRESS(1,1,1,TRUE,\"2024-Q1\")"),
        FValue::Text("'2024-Q1'!$A$1".into())
    );
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=ADDRESS({1;2},{1,2})")),
        (
            2,
            2,
            vec![
                FValue::Text("$A$1".into()),
                FValue::Text("$B$1".into()),
                FValue::Text("$A$2".into()),
                FValue::Text("$B$2".into()),
            ]
        )
    );

    // LR-20 & TDF-13: ISFORMULA / FORMULATEXT ranges, dynamic refs, spill tails, 3D rejection
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=ISFORMULA(E1:E3)")),
        (3, 1, vec![FValue::Bool(true), FValue::Bool(false), FValue::Bool(false)])
    );
    assert_eq!(eval_formula(&wb, 0, "=ISFORMULA(INDIRECT(\"E1\"))"), FValue::Bool(true));
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=FORMULATEXT(E1:E2)")),
        (2, 1, vec![FValue::Text("=SEQUENCE(3)".into()), FValue::Error(ErrKind::Na)])
    );
    assert_eq!(eval_formula(&wb, 0, "=FORMULATEXT(INDIRECT(\"E1\"))"), FValue::Text("=SEQUENCE(3)".into()));
    assert_eq!(eval_formula(&wb, 0, "=ISFORMULA('Sheet1:Bob''s'!A1)"), FValue::Error(ErrKind::Value));

    // LR-21: AREAS nested unions, names, dynamic refs, ref validation
    assert_eq!(eval_formula(&wb, 0, "=AREAS((A1,(B1,C1)))"), FValue::Number(3.0));
    assert_eq!(eval_formula(&wb, 0, "=AREAS(MyCell)"), FValue::Number(1.0));
    assert_eq!(eval_formula(&wb, 0, "=AREAS(OFFSET(A1,0,0,2,2))"), FValue::Number(1.0));
    assert_eq!(eval_formula(&wb, 0, "=AREAS(NoSheet!A1)"), FValue::Error(ErrKind::Ref));
    assert_eq!(eval_formula(&wb, 0, "=AREAS(A1:A2 C1:C2)"), FValue::Error(ErrKind::Null));
    assert_eq!(eval_formula(&wb, 0, "=AREAS(123)"), FValue::Error(ErrKind::Value));

    // PIU-4: bare Table1 and Table1[]
    assert_eq!(eval_formula(&wb, 0, "=SUM(Table1)"), FValue::Number(66.0));
    assert_eq!(eval_formula(&wb, 0, "=ROWS(Table1)"), FValue::Number(3.0));
    assert_eq!(eval_formula(&wb, 0, "=ISREF(Table1)"), FValue::Bool(true));
    assert_eq!(eval_formula(&wb, 0, "=SUM(Table1[])"), FValue::Number(66.0));

    // LR-25 & LR-29: XLOOKUP with INDIRECT whole-col, XMATCH mode lifting, ref-mode dim check
    assert_eq!(eval_formula(&wb, 0, "=XLOOKUP(\"b\",C:C,INDIRECT(\"B:B\"))"), FValue::Number(20.0));
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=XMATCH(25,B1:B3,{-1,1})")),
        (1, 2, vec![FValue::Number(2.0), FValue::Number(3.0)])
    );
    assert_eq!(
        eval_formula(&wb, 0, "=SUM(B1:XLOOKUP(\"miss\",C1:C3,B1:B5))"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=XLOOKUP(\"a\",C:C,TAKE(B:B,2))"),
        FValue::Error(ErrKind::Value)
    );

    // LR-26: non-3D functions reject 3D refs with #VALUE!
    assert_eq!(eval_formula(&wb, 0, "=ROW('Sheet1:Bob''s'!A1)"), FValue::Error(ErrKind::Value));
    assert_eq!(eval_formula(&wb, 0, "=ROWS('Sheet1:Bob''s'!A1:A5)"), FValue::Error(ErrKind::Value));
    assert_eq!(
        eval_formula(&wb, 0, "=VLOOKUP(\"a\",'Sheet1:Bob''s'!A1:B2,2,FALSE)"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval_formula(&wb, 0, "=COUNTIF('Sheet1:Bob''s'!A1:A2,1)"),
        FValue::Error(ErrKind::Value)
    );
}

// ============================================================================
// Track 3: Criteria, Aggregates & Scalar Lifting (CA-1..25, TDF-24, TDF-27)
// ============================================================================

#[test]
fn track3_criteria_lifting_typed_semantics_and_aggregates() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, txt("a"));
    wb.sheets[0].set(1, 0, txt("b"));
    wb.sheets[0].set(2, 0, txt("a"));
    wb.sheets[0].set(3, 0, txt("c"));
    wb.sheets[0].set(0, 1, num(10.0));
    wb.sheets[0].set(1, 1, num(20.0));
    wb.sheets[0].set(2, 1, num(30.0));
    wb.sheets[0].set(3, 1, num(40.0));
    wb.sheets[0].set(0, 4, txt("a"));
    wb.sheets[0].set(1, 4, txt("b"));

    // CA-1: array criteria lifting in COUNTIF / SUMIF / SUMIFS / COUNTIFS
    assert_eq!(eval_formula(&wb, 0, "=SUM(COUNTIF(A1:A4,{\"a\",\"b\"}))"), FValue::Number(3.0));
    assert_eq!(eval_formula(&wb, 0, "=SUM(SUMIFS(B1:B4,A1:A4,{\"a\",\"b\"}))"), FValue::Number(60.0));
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=SUMIFS(B1:B4,A1:A4,E1:E2)")),
        (2, 1, vec![FValue::Number(40.0), FValue::Number(20.0)])
    );

    // CA-1 + CA-2 on >= 256 rows (exercises SharedCondColumn / MatchIndexes / lookup_many_typed_lazy)
    let mut big = Workbook::new_blank();
    for r in 0..300u32 {
        big.sheets[0].set(r, 0, if r % 3 == 0 { txt("a") } else if r % 3 == 1 { txt("b") } else { txt("c") });
        big.sheets[0].set(r, 1, num(1.0));
    }
    big.sheets[0].set(0, 2, Cell { value: Value::Error(ErrKind::Na), formula: None });
    big.sheets[0].set(1, 2, txt("#N/A"));
    big.sheets[0].set(2, 2, Cell { value: Value::Bool(true), formula: None });
    big.sheets[0].set(3, 2, txt("TRUE"));
    big.sheets[0].set(4, 2, num(1e-17));
    big.sheets[0].set(5, 2, num(0.0));
    assert_eq!(
        as_array(eval_formula(&big, 0, "=SUMIFS(B1:B300,A1:A300,{\"a\",\"b\"})")),
        (1, 2, vec![FValue::Number(100.0), FValue::Number(100.0)])
    );
    // Typed error / bool / 1E-17 exact criteria on >= 256-row column
    assert_eq!(eval_formula(&big, 0, "=COUNTIF(C1:C300,#N/A)"), FValue::Number(1.0));
    assert_eq!(eval_formula(&big, 0, "=COUNTIF(C1:C300,\"#N/A\")"), FValue::Number(1.0));
    assert_eq!(eval_formula(&big, 0, "=COUNTIF(C1:C300,TRUE)"), FValue::Number(1.0));
    assert_eq!(eval_formula(&big, 0, "=COUNTIF(C1:C300,\"TRUE\")"), FValue::Number(1.0));
    assert_eq!(eval_formula(&big, 0, "=COUNTIF(C1:C300,0)"), FValue::Number(1.0));
    assert_eq!(eval_formula(&big, 0, "=COUNTIFS(C1:C300,#N/A)"), FValue::Number(1.0));

    // CA-4 & CA-24: multi-arg streamed agg scalar coercion + COUNTA omitted + SUBTOTAL ref check
    let mut agg_wb = Workbook::new_blank();
    for r in 0..300u32 {
        agg_wb.sheets[0].set(r, 0, num(1.0));
    }
    assert_eq!(
        eval_formula(&agg_wb, 0, "=AVERAGE(A1:A300,TRUE,\"123\",\"abc\")"),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval_formula(&agg_wb, 0, "=COUNT(A1:A300,TRUE,\"5\",\"3.14\",\"abc\")"),
        FValue::Number(303.0)
    );
    assert_eq!(eval_formula(&agg_wb, 0, "=COUNTA(1,,3)"), FValue::Number(3.0));
    assert_eq!(eval_formula(&agg_wb, 0, "=COUNTA(A1:A300,,3)"), FValue::Number(302.0));
    assert_eq!(eval_formula(&agg_wb, 0, "=SUBTOTAL(9,1,2)"), FValue::Error(ErrKind::Value));

    // CA-5: try_stream_sumproduct propagates error on unallocated partner page
    let mut sp_wb = Workbook::new_blank();
    sp_wb.sheets[0].set(0, 0, num(1.0));
    sp_wb.sheets[0].set(0, 1, num(2.0));
    sp_wb.sheets[0].set(259, 1, f("=1/0")); // page 1 in col B, col A page 1 unallocated
    recalc_all_force(&mut sp_wb);
    assert_eq!(
        eval_formula(&sp_wb, 0, "=SUMPRODUCT(A1:A300,B1:B300)"),
        FValue::Error(ErrKind::Div0)
    );
}

#[test]
fn track3_cross_sheet_cropping_unique_db_and_scalar_lifting() {
    // CA-12: cross-sheet whole-column cropping & UNIQUE(A:A) stability & SUMPRODUCT scalar reject
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Sheet1".into();
    wb.sheets[0].set(0, 0, num(1.0));
    wb.sheets[0].set(1, 0, num(2.0));
    wb.sheets[0].set(2, 0, num(3.0));
    let mut s2 = Sheet::new("Sheet2");
    s2.set(0, 0, num(1.0));
    s2.set(1, 0, num(2.0));
    s2.set(2, 0, num(3.0));
    s2.set(3, 0, num(0.0));
    s2.set(4, 0, num(0.0));
    wb.sheets.push(s2);

    assert_eq!(
        as_array(eval_formula(&wb, 0, "=FILTER(Sheet1!A:A,Sheet2!A:A>0)")),
        (3, 1, vec![FValue::Number(1.0), FValue::Number(2.0), FValue::Number(3.0)])
    );
    assert_eq!(eval_formula(&wb, 0, "=SUMPRODUCT(Sheet1!A:A,Sheet2!A:A)"), FValue::Number(14.0));
    assert_eq!(eval_formula(&wb, 0, "=SUMPRODUCT(A1:A3,2)"), FValue::Error(ErrKind::Value));

    // UNIQUE(A:A) independent of formula row (B1 vs C5)
    let mut uwb = Workbook::new_blank();
    uwb.sheets[0].set(0, 0, txt("x"));
    uwb.sheets[0].set(1, 0, txt("y"));
    uwb.sheets[0].set(0, 1, f("=UNIQUE(A:A)")); // B1
    recalc_all_force(&mut uwb);
    assert_eq!(uwb.sheets[0].value(0, 1), Value::Text("x".into()));
    assert_eq!(uwb.sheets[0].value(1, 1), Value::Text("y".into()));
    assert_eq!(uwb.sheets[0].value(2, 1), Value::Number(0.0));

    let mut uwb2 = Workbook::new_blank();
    uwb2.sheets[0].set(0, 0, txt("x"));
    uwb2.sheets[0].set(1, 0, txt("y"));
    uwb2.sheets[0].set(4, 2, f("=UNIQUE(A:A)")); // C5
    recalc_all_force(&mut uwb2);
    assert_eq!(uwb2.sheets[0].value(4, 2), Value::Text("x".into()));
    assert_eq!(uwb2.sheets[0].value(5, 2), Value::Text("y".into()));
    assert_eq!(uwb2.sheets[0].value(6, 2), Value::Number(0.0));

    // CA-18: DB formula criteria prefix matching + omitted field + error propagation
    let mut db_wb = Workbook::new_blank();
    db_wb.sheets[0].set(0, 0, txt("Name"));
    db_wb.sheets[0].set(0, 1, txt("Val"));
    db_wb.sheets[0].set(1, 0, txt("Apple"));
    db_wb.sheets[0].set(1, 1, num(10.0));
    db_wb.sheets[0].set(2, 0, txt("Apricot"));
    db_wb.sheets[0].set(2, 1, num(20.0));
    db_wb.sheets[0].set(3, 0, txt("Banana"));
    db_wb.sheets[0].set(3, 1, num(30.0));
    // Criteria in D1:E2: D1="Name", D2="Ap" (prefix), E1="", E2==B2>5 (formula criterion)
    db_wb.sheets[0].set(0, 3, txt("Name"));
    db_wb.sheets[0].set(1, 3, txt("Ap"));
    db_wb.sheets[0].set(1, 4, f("=B2>5"));
    recalc_all_force(&mut db_wb);
    assert_eq!(eval_formula(&db_wb, 0, "=DSUM(A1:B4,\"Val\",D1:E2)"), FValue::Number(30.0));
    assert_eq!(eval_formula(&db_wb, 0, "=DCOUNT(A1:B4,,D1:E2)"), FValue::Number(2.0));

    // TDF-24, CA-25, DA-24, TDF-27: scalar lifting tables & N/T range non-lifting
    let (r, c, vals) = as_array(eval_formula(&wb, 0, "=BITAND({7;5},3)"));
    assert_eq!((r, c), (2, 1));
    assert_eq!(vals, vec![FValue::Number(3.0), FValue::Number(1.0)]);
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=TEXTBEFORE({\"a-1\";\"b-2\"},\"-\")")),
        (2, 1, vec![FValue::Text("a".into()), FValue::Text("b".into())])
    );
    let (r, c, pmt_vals) = as_array(eval_formula(&wb, 0, "=ROUND(PMT(0.05,{10;20},-1000),2)"));
    assert_eq!((r, c), (2, 1));
    assert_eq!(pmt_vals, vec![FValue::Number(129.5), FValue::Number(80.24)]);
    // TDF-27: N(range) / T(range) scalar, N({array}) / T({array}) spills
    assert_eq!(eval_formula(&wb, 0, "=N(A1:A3)"), FValue::Number(1.0));
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=N({1;2;3})")),
        (3, 1, vec![FValue::Number(1.0), FValue::Number(2.0), FValue::Number(3.0)])
    );
}

// ============================================================================
// Track 4: Dynamic Arrays, Lambda, Logic, Info & Write-Back
// ============================================================================

#[test]
fn track4_broadcast_lambda_let_logic_info_and_implicit() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Sheet1".into();
    wb.sheets[0].set(0, 0, num(1.0));
    wb.sheets[0].set(1, 0, num(2.0));
    wb.sheets[0].set(2, 0, num(3.0));
    wb.sheets[0].set(0, 1, num(5.0));
    wb.sheets[0].set(1, 1, num(6.0));
    wb.sheets[0].set(0, 2, f("=1/0")); // C1 = #DIV/0!
    wb.sheets[0].set(0, 3, f("=SEQUENCE(3)")); // D1#
    wb.names.push(("Rate".into(), None, "=Sheet1!$B$1".into()));
    wb.names.push(("Price".into(), None, "=Rate*2".into()));
    wb.names.push(("ColA".into(), None, "=Sheet1!$A$1:$A$3".into()));

    let mut s2 = Sheet::new("Sheet2");
    s2.set(2, 1, num(99.0)); // Sheet2!B3
    wb.sheets.push(s2);
    recalc_all_force(&mut wb);

    // DA-4 & TDF-27: #N/A-padded broadcast in binary, IF, IFERROR
    assert_eq!(
        as_array(eval_formula(&wb, 0, "={1;2;3}+{10;20}")),
        (3, 1, vec![FValue::Number(11.0), FValue::Number(22.0), FValue::Error(ErrKind::Na)])
    );
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=IF({TRUE;FALSE;TRUE},{10;20},{100;200;300})")),
        (3, 1, vec![FValue::Number(10.0), FValue::Number(200.0), FValue::Error(ErrKind::Na)])
    );
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=IF({FALSE,FALSE},{1;2},0)")),
        (2, 2, vec![FValue::Number(0.0); 4])
    );
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=IFERROR({1;2},{10,20})")),
        (2, 2, vec![FValue::Number(1.0), FValue::Number(1.0), FValue::Number(2.0), FValue::Number(2.0)])
    );
    assert_eq!(eval_formula(&wb, 0, "=IFERROR(1,{10,20})"), FValue::Number(1.0));

    // DA-6 & DA-28: nested array -> #CALC!, REDUCE allows array, eta-reduced builtins
    assert_eq!(eval_formula(&wb, 0, "=BYROW(A1:B2,LAMBDA(r,r*2))"), FValue::Error(ErrKind::Calc));
    assert_eq!(eval_formula(&wb, 0, "=MAP({2;3},LAMBDA(x,SEQUENCE(x)))"), FValue::Error(ErrKind::Calc));
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=REDUCE(0,{1,2},LAMBDA(a,b,SEQUENCE(2)))")),
        (2, 1, vec![FValue::Number(1.0), FValue::Number(2.0)])
    );
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=BYROW(A1:B2,SUM)")),
        (2, 1, vec![FValue::Number(6.0), FValue::Number(8.0)])
    );
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=BYCOL(A1:B2,AVERAGE)")),
        (1, 2, vec![FValue::Number(1.5), FValue::Number(5.5)])
    );

    // DA-7: ISOMITTED distinguishes blank cell from omitted arg
    assert_eq!(eval_formula(&wb, 0, "=LAMBDA(x,ISOMITTED(x))(Z99)"), FValue::Bool(false));
    assert_eq!(eval_formula(&wb, 0, "=LAMBDA(x,ISOMITTED(x))()"), FValue::Error(ErrKind::Value));

    // DA-10: lexical scoping of Defined Names inside LET
    assert_eq!(eval_formula(&wb, 0, "=LET(Rate,999,Price)"), FValue::Number(10.0));

    // DA-21 & DA-30: LET reference identity, arity validation, BYROW 1x1 error, lambda shadowing
    assert_eq!(eval_formula(&wb, 0, "=LET(r,A1:A3,ISREF(r))"), FValue::Bool(true));
    assert_eq!(eval_formula(&wb, 0, "=LET(r,A1:A3,SUM(OFFSET(r,0,0,2,1)))"), FValue::Number(3.0));
    assert_eq!(eval_formula(&wb, 0, "=LET(x,1,y,2)"), FValue::Error(ErrKind::Value));
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=BYROW(C1,LAMBDA(r,ISERROR(r)))")),
        (1, 1, vec![FValue::Bool(true)])
    );
    assert_eq!(eval_formula(&wb, 0, "=LET(row,LAMBDA(x,x*2),row(5))"), FValue::Number(10.0));

    // DA-19: `@` implicit intersection on spill, name, OFFSET, INDEX, INDIRECT, cross-sheet 2D
    assert_eq!(eval_at(&wb, 0, 1, 5, "=@D1#"), Value::Number(2.0));
    assert_eq!(eval_at(&wb, 0, 1, 5, "=@ColA"), Value::Number(2.0));
    assert_eq!(eval_at(&wb, 0, 1, 5, "=@OFFSET(A1,0,0,3,1)"), Value::Number(2.0));
    assert_eq!(eval_at(&wb, 0, 1, 5, "=@INDIRECT(\"A1:A3\")"), Value::Number(2.0));
    assert_eq!(eval_at(&wb, 1, 1, 0, "=@Sheet1!A1:B2"), Value::Number(2.0));

    // TDF-1: IFS & SWITCH lifting, SWITCH error propagation and lazy short-circuiting
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=IFS(A1:A3=1,\"a\",A1:A3=2,\"b\",TRUE,\"c\")")),
        (3, 1, vec![FValue::Text("a".into()), FValue::Text("b".into()), FValue::Text("c".into())])
    );
    assert_eq!(
        as_array(eval_formula(&wb, 0, "=SWITCH(A1:A3,1,\"a\",2,\"b\",\"c\")")),
        (3, 1, vec![FValue::Text("a".into()), FValue::Text("b".into()), FValue::Text("c".into())])
    );
    assert_eq!(eval_formula(&wb, 0, "=SWITCH(1/0,1,\"a\",\"fb\")"), FValue::Error(ErrKind::Div0));
    assert_eq!(eval_formula(&wb, 0, "=SWITCH(1,1,\"ok\",1/0,\"bad\")"), FValue::Text("ok".into()));

    // TDF-13, TDF-26, TDF-28: SHEET / SHEETS / CELL / INFO
    assert_eq!(eval_formula(&wb, 0, "=SHEET(\"Sheet2\")"), FValue::Number(2.0));
    assert_eq!(eval_formula(&wb, 0, "=SHEET(\"NoSuch\")"), FValue::Error(ErrKind::Na));
    assert_eq!(eval_formula(&wb, 0, "=SHEET(INDIRECT(\"Sheet2!A1\"))"), FValue::Number(2.0));
    assert_eq!(eval_formula(&wb, 0, "=SHEETS(INDIRECT(\"Sheet2!A1\"))"), FValue::Number(1.0));
    assert_eq!(eval_formula(&wb, 0, "=CELL(\"address\",Sheet2!B3)"), FValue::Text("Sheet2!$B$3".into()));
    assert_eq!(eval_formula(&wb, 0, "=CELL(\"color\",A1)"), FValue::Number(0.0));
    assert_eq!(eval_formula(&wb, 0, "=CELL(\"protect\",A1)"), FValue::Number(1.0));
    assert_eq!(eval_formula(&wb, 0, "=CELL(\"format\",A1)"), FValue::Text("G".into()));
    assert_eq!(eval_formula(&wb, 0, "=CELL(1/0,A1)"), FValue::Error(ErrKind::Div0));
    assert_eq!(eval_formula(&wb, 0, "=CELL(\"row\",INDIRECT(\"B5\"))"), FValue::Number(5.0));
    assert_eq!(eval_formula(&wb, 0, "=INFO(1/0)"), FValue::Error(ErrKind::Div0));
}

#[test]
fn track4_write_back_empty_zero_lambda_calc_merges_tables_and_legacy_cse() {
    // DA-9: Formula cell & spilled cell Empty -> 0 materialization, while in-expression stays Empty
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, num(1.0));
    // A2 blank
    wb.sheets[0].set(2, 0, num(3.0));
    wb.sheets[0].set(0, 1, f("=A1:A3")); // B1:B3 spills {1;0;3}
    wb.sheets[0].set(0, 2, f("=ISBLANK(B2)"));
    wb.sheets[0].set(1, 2, f("=COUNT(B1:B3)"));
    wb.sheets[0].set(2, 2, f("=IF(FALSE,1,)")); // C3 stores 0
    wb.sheets[0].set(3, 2, f("=ISBLANK(C3)"));
    wb.sheets[0].set(4, 2, f("=ISBLANK(IF(FALSE,1,))")); // in-expression TRUE
    wb.sheets[0].set(5, 2, f("=IF(FALSE,1,)&\"x\"")); // in-expression "x"
    wb.sheets[0].set(6, 2, f("=LAMBDA(x,x+1)")); // DA-21: uncalled LAMBDA -> Value::Error(Calc)
    recalc_all_force(&mut wb);

    assert_eq!(wb.sheets[0].value(1, 1), Value::Number(0.0));
    assert_eq!(wb.sheets[0].value(0, 2), Value::Bool(false));
    assert_eq!(wb.sheets[0].value(1, 2), Value::Number(3.0));
    assert_eq!(wb.sheets[0].value(2, 2), Value::Number(0.0));
    assert_eq!(wb.sheets[0].value(3, 2), Value::Bool(false));
    assert_eq!(wb.sheets[0].value(4, 2), Value::Bool(true));
    assert_eq!(wb.sheets[0].value(5, 2), Value::Text("x".into()));
    assert_eq!(wb.sheets[0].value(6, 2), Value::Error(ErrKind::Calc));

    // Second spill crossing B2 (formerly blank) must trigger #SPILL!
    wb.sheets[0].set(1, 0, f("=SEQUENCE(1,3)"));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(1, 0), Value::Error(ErrKind::Spill));

    // DA-26: dynamic spill overlapping merged cells or Excel Table -> #SPILL!
    let mut wb_blk = Workbook::new_blank();
    wb_blk.sheets[0].merges.merge_range(1, 0, 2, 1); // A2:B3 merged
    wb_blk.sheets[0].set(0, 0, f("=SEQUENCE(3)")); // tries to spill into A2:A3 -> #SPILL!
    wb_blk.sheets[0].tables.push(Table {
        name: "T1".into(),
        display: "T1".into(),
        range: (0, 4, 3, 5), // E1:F4
        columns: vec!["A".into(), "B".into()],
        column_ids: vec![1, 2],
        header_row: true,
        totals_row: false,
        style_name: "TableStyleMedium2".into(),
        totals_fns: vec![],
        calculated_columns: Default::default(),
        filter: None,
    });
    wb_blk.sheets[0].set(1, 4, f("=SEQUENCE(2)")); // inside Excel Table -> #SPILL!
    recalc_all_force(&mut wb_blk);
    assert_eq!(wb_blk.sheets[0].value(0, 0), Value::Error(ErrKind::Spill));
    assert_eq!(wb_blk.sheets[0].value(1, 4), Value::Error(ErrKind::Spill));

    // DA-26: legacy CSE `sheet.arrays` clips larger result & pads smaller with #N/A
    let mut wb_cse = Workbook::new_blank();
    wb_cse.sheets[0].set(0, 0, f("=SEQUENCE(5,1)"));
    wb_cse.sheets[0].arrays.push((CellRef::new(0, 0), (0, 0, 2, 0))); // fixed 3x1 A1:A3
    wb_cse.sheets[0].set(0, 2, f("={1;2}"));
    wb_cse.sheets[0].arrays.push((CellRef::new(0, 2), (0, 2, 3, 3))); // fixed 4x2 C1:D4
    recalc_all_force(&mut wb_cse);
    assert_eq!(wb_cse.sheets[0].value(0, 0), Value::Number(1.0));
    assert_eq!(wb_cse.sheets[0].value(2, 0), Value::Number(3.0));
    assert_eq!(wb_cse.sheets[0].value(3, 0), Value::Empty, "CSE must not spill past A3");
    assert_eq!(wb_cse.sheets[0].value(0, 2), Value::Number(1.0));
    assert_eq!(wb_cse.sheets[0].value(0, 3), Value::Number(1.0));
    assert_eq!(wb_cse.sheets[0].value(1, 2), Value::Number(2.0));
    assert_eq!(wb_cse.sheets[0].value(1, 3), Value::Number(2.0));
    assert_eq!(wb_cse.sheets[0].value(2, 2), Value::Error(ErrKind::Na));
    assert_eq!(wb_cse.sheets[0].value(3, 3), Value::Error(ErrKind::Na));
}
