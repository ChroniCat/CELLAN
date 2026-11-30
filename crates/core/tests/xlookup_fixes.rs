use sheetcore::formula::{deps::Deps, recalc_all, recalc_dirty, ErrKind};
use sheetcore::model::{Cell, Sheet, Value, Workbook};

fn num(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}

fn txt(s: &str) -> Cell {
    Cell { value: Value::Text(s.into()), formula: None }
}

fn boolean(b: bool) -> Cell {
    Cell { value: Value::Bool(b), formula: None }
}

fn fml(s: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(s.into()) }
}

#[test]
fn xlookup_array_lookup_value_spills_1d_2d_and_nested() {
    let mut wb = Workbook::new_blank();
    let s = wb.sheet_mut(0);
    // Table A1:C5
    let rows = [
        (10.0, "v1", 100.0),
        (20.0, "v2", 200.0),
        (30.0, "v3", 300.0),
        (40.0, "v4", 400.0),
        (50.0, "v5", 500.0),
    ];
    for (i, (k, v, n)) in rows.iter().enumerate() {
        let r = i as u32;
        s.set(r, 0, num(*k));
        s.set(r, 1, txt(v));
        s.set(r, 2, num(*n));
    }
    // Lookup keys in E1:E3 = [10, 30, 99]
    s.set(0, 4, num(10.0));
    s.set(1, 4, num(30.0));
    s.set(2, 4, num(99.0));
    // Fallback array M1:M3 = ["m1", "m2", "m3"]
    s.set(0, 12, txt("m1"));
    s.set(1, 12, txt("m2"));
    s.set(2, 12, txt("m3"));

    // 1) 1D vertical range lookup_value -> spills F1:F3
    s.set(0, 5, fml("=XLOOKUP(E1:E3,A1:A5,B1:B5,\"MISS\")"));
    // 2) 1D horizontal literal lookup_value -> spills G1:I1
    s.set(0, 6, fml("=XLOOKUP({10,20,99},A1:A5,B1:B5,\"MISS\")"));
    // 3) 2D literal lookup_value -> spills G3:H4
    s.set(2, 6, fml("=XLOOKUP({10,20;30,99},A1:A5,B1:B5,\"MISS\")"));
    // 4) SUM(XLOOKUP(range, ...)) -> scalar sum in F5
    s.set(4, 5, fml("=SUM(XLOOKUP(E1:E3,A1:A5,C1:C5,0))"));
    // 5) Array lookup_value + multi-col return_array -> takes first col (spills J1:J2)
    s.set(0, 9, fml("=XLOOKUP({10;50},A1:A5,B1:C5)"));
    // 6) Per-element error propagation in array lookup_value -> spills K1:K3
    s.set(0, 10, fml("=XLOOKUP({10;#N/A;30},A1:A5,B1:B5,\"MISS\")"));
    // 7) Array lookup_value + multi-cell array if_not_found -> missed cell is #VALUE! (L1:L3)
    s.set(0, 11, fml("=XLOOKUP(E1:E3,A1:A5,B1:B5,M1:M3)"));
    // 8) XMATCH array lookup_value -> spills N1:N3 and O1:P2
    s.set(0, 13, fml("=XMATCH({10;20;99},A1:A5,0)"));
    s.set(0, 14, fml("=XMATCH({10,20;30,99},A1:A5,0)"));
    // 9) Spill reference lookup_value (Q1 = UNIQUE(E1:E3), R1 = XLOOKUP(Q1#, ...))
    s.set(0, 16, fml("=UNIQUE(E1:E3)"));
    s.set(0, 17, fml("=XLOOKUP(Q1#,A1:A5,B1:B5,\"MISS\")"));

    // 10) Horizontal lookup with array lookup_value + multi-row return_array (rows 10..12)
    s.set(10, 0, txt("h1"));
    s.set(10, 1, txt("h2"));
    s.set(10, 2, txt("h3"));
    s.set(11, 0, num(1.0));
    s.set(11, 1, num(2.0));
    s.set(11, 2, num(3.0));
    s.set(12, 0, num(10.0));
    s.set(12, 1, num(20.0));
    s.set(12, 2, num(30.0));
    s.set(14, 0, fml("=XLOOKUP({\"h1\",\"h3\"},A11:C11,A12:C13)"));

    recalc_all(&mut wb);
    let s = wb.sheet(0);

    // 1) F1:F3
    assert_eq!(s.value(0, 5), Value::Text("v1".into()));
    assert_eq!(s.value(1, 5), Value::Text("v3".into()));
    assert_eq!(s.value(2, 5), Value::Text("MISS".into()));
    // 2) G1:I1
    assert_eq!(s.value(0, 6), Value::Text("v1".into()));
    assert_eq!(s.value(0, 7), Value::Text("v2".into()));
    assert_eq!(s.value(0, 8), Value::Text("MISS".into()));
    // 3) G3:H4
    assert_eq!(s.value(2, 6), Value::Text("v1".into()));
    assert_eq!(s.value(2, 7), Value::Text("v2".into()));
    assert_eq!(s.value(3, 6), Value::Text("v3".into()));
    assert_eq!(s.value(3, 7), Value::Text("MISS".into()));
    // 4) F5 = 100 + 300 + 0
    assert_eq!(s.value(4, 5), Value::Number(400.0));
    // 5) J1:J2 (takes col 0 of B1:C5, does NOT spill into col K)
    assert_eq!(s.value(0, 9), Value::Text("v1".into()));
    assert_eq!(s.value(1, 9), Value::Text("v5".into()));
    // 6) K1:K3
    assert_eq!(s.value(0, 10), Value::Text("v1".into()));
    assert_eq!(s.value(1, 10), Value::Error(ErrKind::Na));
    assert_eq!(s.value(2, 10), Value::Text("v3".into()));
    // 7) L1:L3
    assert_eq!(s.value(0, 11), Value::Text("v1".into()));
    assert_eq!(s.value(1, 11), Value::Text("v3".into()));
    assert_eq!(s.value(2, 11), Value::Error(ErrKind::Value));
    // 8) XMATCH spills
    assert_eq!(s.value(0, 13), Value::Number(1.0));
    assert_eq!(s.value(1, 13), Value::Number(2.0));
    assert_eq!(s.value(2, 13), Value::Error(ErrKind::Na));
    assert_eq!(s.value(0, 14), Value::Number(1.0));
    assert_eq!(s.value(0, 15), Value::Number(2.0));
    assert_eq!(s.value(1, 14), Value::Number(3.0));
    assert_eq!(s.value(1, 15), Value::Error(ErrKind::Na));
    // 9) Spill ref Q1# -> R1:R3
    assert_eq!(s.value(0, 17), Value::Text("v1".into()));
    assert_eq!(s.value(1, 17), Value::Text("v3".into()));
    assert_eq!(s.value(2, 17), Value::Text("MISS".into()));
    // 10) Horizontal array key + multi-row return -> row 0 only (A15:B15)
    assert_eq!(s.value(14, 0), Value::Number(1.0));
    assert_eq!(s.value(14, 1), Value::Number(3.0));
    assert_eq!(s.value(15, 0), Value::Empty);
}

#[test]
fn xlookup_blank_key_and_whole_column_row_tails() {
    let mut wb = Workbook::new_blank();
    let s = wb.sheet_mut(0);
    // Col A: A1=0, A2="", A3=10, A4=20, A5=30; A6 is Empty, B6="row6_hit"
    s.set(0, 0, num(0.0));
    s.set(1, 0, txt(""));
    s.set(2, 0, num(10.0));
    s.set(3, 0, num(20.0));
    s.set(4, 0, num(30.0));
    s.set(0, 1, txt("zero"));
    s.set(1, 1, txt("emptystr"));
    s.set(2, 1, txt("r3"));
    s.set(3, 1, txt("r4"));
    s.set(4, 1, txt("r5"));
    s.set(5, 1, txt("row6_hit")); // B6 corresponds to first blank A6!

    // Z1 (col 25) is strictly Empty
    // 1) Whole-column forward blank key hits A6 -> returns B6 = "row6_hit"
    s.set(0, 4, fml("=XLOOKUP(Z1,A:A,B:B,\"nf\")"));
    // 2) Whole-column reverse blank key hits A1048576 -> returns Empty (NOT "nf", NOT "row6_hit")
    s.set(1, 4, fml("=XLOOKUP(Z1,A:A,B:B,\"nf\",0,-1)"));
    // 3) Whole-column binary asc/desc blank key (verified against Excel 16):
    //    asc (2) hits first blank A6 -> "row6_hit" (XMATCH = 6);
    //    desc (-2) hits last blank A1048576 -> Empty (XMATCH = 1048576)
    s.set(2, 4, fml("=XLOOKUP(Z1,A:A,B:B,\"nf\",0,2)"));
    s.set(3, 4, fml("=XLOOKUP(Z1,A:A,B:B,\"nf\",0,-2)"));
    s.set(2, 5, fml("=XMATCH(Z1,A:A,0,2)"));
    s.set(3, 5, fml("=XMATCH(Z1,A:A,0,-2)"));
    // In total order Number < Text("") < Bool < Empty:
    // - 999 next-larger in A:A hits A2 ("") -> row 2 ("emptystr")
    // - TRUE next-larger in A:A hits Empty -> row 6 ("row6_hit") forward, 1048576 reverse!
    s.set(4, 5, fml("=XMATCH(999,A:A,1,-1)"));
    s.set(5, 5, fml("=XMATCH(TRUE,A:A,1,-1)"));
    // 4) Blank key NEVER matches 0 or "" in finite range A1:A5
    s.set(4, 4, fml("=XLOOKUP(Z1,A1:A5,B1:B5,\"nf\")"));
    // 5) Blank key matches blank cell A6 in finite range A1:A6 -> "row6_hit"
    s.set(5, 4, fml("=XLOOKUP(Z1,A1:A6,B1:B6,\"nf\")"));
    // 6) match_mode=1 (next larger) in whole-column A:A:
    //    key=999 hits A2 ("") -> "emptystr"; key=TRUE hits A6 (Empty) -> "row6_hit"
    s.set(6, 4, fml("=XLOOKUP(999,A:A,B:B,\"nf\",1)"));
    s.set(6, 5, fml("=XLOOKUP(TRUE,A:A,B:B,\"nf\",1)"));
    // 7) match_mode=1 in finite range A3:A5 (all numbers <= 30, no blank) -> "nf"
    s.set(7, 4, fml("=XLOOKUP(999,A3:A5,B3:B5,\"nf\",1)"));
    // 8) match_mode=1 reverse search_mode=-1 in finite range A3:A6 -> hits A6 ("row6_hit")
    s.set(8, 4, fml("=XLOOKUP(999,A3:A6,B3:B6,\"nf\",1,-1)"));
    // 9) Whole-row blank key forward & reverse on rows 10..11 (1-based 11:11 / 12:12)
    s.set(10, 0, num(1.0));
    s.set(10, 1, num(2.0));
    s.set(11, 0, txt("c1"));
    s.set(11, 1, txt("c2"));
    s.set(11, 2, txt("col3_hit")); // C12 corresponds to blank C11
    s.set(9, 4, fml("=XLOOKUP(Z1,11:11,12:12,\"nf\")"));
    s.set(10, 4, fml("=XLOOKUP(Z1,11:11,12:12,\"nf\",0,-1)"));

    recalc_all(&mut wb);
    let s = wb.sheet(0);

    assert_eq!(s.value(0, 4), Value::Text("row6_hit".into()));
    // DA-9 (Excel 16): formula cells returning blank target cells store 0 in the grid (NOT "nf"/"row6_hit").
    assert_eq!(s.value(1, 4), Value::Number(0.0));
    assert_eq!(s.value(2, 4), Value::Text("row6_hit".into()));
    assert_eq!(s.value(3, 4), Value::Number(0.0));
    assert_eq!(s.value(2, 5), Value::Number(6.0));
    assert_eq!(s.value(3, 5), Value::Number(1_048_576.0));
    assert_eq!(s.value(4, 5), Value::Number(2.0));
    assert_eq!(s.value(5, 5), Value::Number(1_048_576.0));
    assert_eq!(s.value(4, 4), Value::Text("nf".into()));
    assert_eq!(s.value(5, 4), Value::Text("row6_hit".into()));
    assert_eq!(s.value(6, 4), Value::Text("emptystr".into()));
    assert_eq!(s.value(6, 5), Value::Text("row6_hit".into()));
    assert_eq!(s.value(7, 4), Value::Text("nf".into()));
    assert_eq!(s.value(8, 4), Value::Text("row6_hit".into()));
    assert_eq!(s.value(9, 4), Value::Text("col3_hit".into()));
    assert_eq!(s.value(10, 4), Value::Number(0.0));
}

#[test]
fn xlookup_and_xmatch_total_order_approx_and_binary() {
    let mut wb = Workbook::new_blank();
    let s = wb.sheet_mut(0);
    // Ascending mixed-type table in A1:B7: Number < Text < Bool < Empty
    s.set(0, 0, num(10.0));
    s.set(1, 0, num(20.0));
    s.set(2, 0, txt("apple"));
    s.set(3, 0, txt("banana"));
    s.set(4, 0, boolean(false));
    s.set(5, 0, boolean(true));
    // A7 is Empty
    for i in 0..7u32 {
        s.set(i, 1, num((i + 1) as f64));
    }

    // Linear cross-type match_mode=-1 & 1
    s.set(0, 3, fml("=XLOOKUP(\"apricot\",A1:A7,B1:B7,\"nf\",-1)")); // 3 ("apple")
    s.set(1, 3, fml("=XLOOKUP(\"aaa\",A1:A7,B1:B7,\"nf\",-1)")); // 2 (20 < "aaa")
    s.set(2, 3, fml("=XLOOKUP(999,A1:A7,B1:B7,\"nf\",1)")); // 3 (999 < "apple")
    s.set(3, 3, fml("=XLOOKUP(\"zzz\",A1:A7,B1:B7,\"nf\",1)")); // 5 ("zzz" < FALSE)
    s.set(4, 3, fml("=XLOOKUP(TRUE,A1:A7,B1:B7,\"nf\",1)")); // 6 (exact TRUE)
    s.set(5, 3, fml("=XLOOKUP(TRUE,A1:A5,B1:B5,\"nf\",-1)")); // 5 (FALSE < TRUE)
    // Binary search asc (search_mode=2) across mixed types
    s.set(6, 3, fml("=XLOOKUP(\"apple\",A1:A7,B1:B7,\"nf\",0,2)")); // 3
    s.set(7, 3, fml("=XLOOKUP(TRUE,A1:A7,B1:B7,\"nf\",0,2)")); // 6
    s.set(8, 3, fml("=XLOOKUP(\"aaa\",A1:A7,B1:B7,\"nf\",-1,2)")); // 2
    s.set(9, 3, fml("=XLOOKUP(999,A1:A7,B1:B7,\"nf\",1,2)")); // 3
    s.set(10, 3, fml("=XMATCH(\"cat\",A1:A7,-1,2)")); // 4 ("banana")
    s.set(11, 3, fml("=XMATCH(999,A1:A7,1,2)")); // 3 ("apple")

    // Descending binary search with duplicates in E1:F4: [30, 20, 20, 10]
    s.set(0, 4, num(30.0));
    s.set(1, 4, num(20.0));
    s.set(2, 4, num(20.0));
    s.set(3, 4, num(10.0));
    for i in 0..4u32 {
        s.set(i, 5, num((i + 1) as f64));
    }
    s.set(0, 6, fml("=XLOOKUP(20,E1:E4,F1:F4,\"nf\",0,-2)")); // Excel 16 descending binary search hits last duplicate -> 3
    s.set(1, 6, fml("=XLOOKUP(25,E1:E4,F1:F4,\"nf\",-1,-2)")); // next smaller <= 25 -> 20
    s.set(2, 6, fml("=XLOOKUP(25,E1:E4,F1:F4,\"nf\",1,-2)")); // next larger >= 25 -> 30 (1)

    // Mixed types with error cell skipped during binary search in H1:I4
    s.set(0, 7, num(10.0));
    s.set(1, 7, Cell { value: Value::Error(ErrKind::Na), formula: None });
    s.set(2, 7, txt("apple"));
    s.set(3, 7, boolean(true));
    for i in 0..4u32 {
        s.set(i, 8, num((i + 1) as f64));
    }
    s.set(0, 9, fml("=XLOOKUP(\"apple\",H1:H4,I1:I4,\"nf\",0,2)")); // 3
    s.set(1, 9, fml("=XLOOKUP(\"cat\",H1:H4,I1:I4,\"nf\",-1,2)")); // 3
    s.set(2, 9, fml("=XLOOKUP(TRUE,H1:H4,I1:I4,\"nf\",0,2)")); // 4

    // Legacy MATCH/VLOOKUP must still keep same-type approximate semantics (NOT cross-type)
    s.set(4, 9, fml("=MATCH(\"aaa\",A1:A4,1)")); // no text <= "aaa" -> #N/A
    s.set(5, 9, fml("=VLOOKUP(\"aaa\",A1:B4,2,TRUE)")); // #N/A

    recalc_all(&mut wb);
    let s = wb.sheet(0);

    assert_eq!(s.value(0, 3), Value::Number(3.0));
    assert_eq!(s.value(1, 3), Value::Number(2.0));
    assert_eq!(s.value(2, 3), Value::Number(3.0));
    assert_eq!(s.value(3, 3), Value::Number(5.0));
    assert_eq!(s.value(4, 3), Value::Number(6.0));
    assert_eq!(s.value(5, 3), Value::Number(5.0));
    assert_eq!(s.value(6, 3), Value::Number(3.0));
    assert_eq!(s.value(7, 3), Value::Number(6.0));
    assert_eq!(s.value(8, 3), Value::Number(2.0));
    assert_eq!(s.value(9, 3), Value::Number(3.0));
    assert_eq!(s.value(10, 3), Value::Number(4.0));
    assert_eq!(s.value(11, 3), Value::Number(3.0));

    assert_eq!(s.value(0, 6), Value::Number(3.0));
    assert!(matches!(s.value(1, 6), Value::Number(v) if v == 2.0 || v == 3.0));
    assert_eq!(s.value(2, 6), Value::Number(1.0));

    assert_eq!(s.value(0, 9), Value::Number(3.0));
    assert_eq!(s.value(1, 9), Value::Number(3.0));
    assert_eq!(s.value(2, 9), Value::Number(4.0));
    assert_eq!(s.value(4, 9), Value::Error(ErrKind::Na));
    assert_eq!(s.value(5, 9), Value::Error(ErrKind::Na));
}

#[test]
fn xlookup_computed_arrays_multi_condition_and_text_lifting() {
    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("DataSheet"));
    wb.sheets.push(Sheet::new("PriceSheet"));

    // Sheet1 data
    {
        let s = wb.sheet_mut(0);
        // A1:C4 multi-condition data
        let data = [
            ("华东", "苹果", 101.0),
            ("华东", "香蕉", 102.0),
            ("华北", "苹果", 201.0),
            ("华北", "香蕉", 202.0),
        ];
        for (i, (reg, prod, val)) in data.iter().enumerate() {
            let r = i as u32;
            s.set(r, 0, txt(reg));
            s.set(r, 1, txt(prod));
            s.set(r, 2, num(*val));
        }
        // D1:E4 messy text & numeric strings for text-function lifting
        s.set(0, 3, txt("  AbC  "));
        s.set(1, 3, txt("  pro_item "));
        s.set(2, 3, txt("20"));
        s.set(3, 3, txt("x_y"));
        for i in 0..4u32 {
            s.set(i, 4, num((i + 1) as f64 * 10.0));
        }
        // F1:F3 numbers for TEXT lifting
        s.set(0, 5, num(10.0));
        s.set(1, 5, num(20.0));
        s.set(2, 5, num(30.0));

        // 1) Multi-condition concat (finite & whole-column!)
        s.set(0, 7, fml("=XLOOKUP(\"华北\"&\"苹果\",A1:A4&B1:B4,C1:C4)"));
        s.set(1, 7, fml("=XLOOKUP(\"华东\"&\"香蕉\",A:A&B:B,C:C)"));
        // 2) Multi-condition boolean product
        s.set(2, 7, fml("=XLOOKUP(1,(A1:A4=\"华北\")*(B1:B4=\"香蕉\"),C1:C4)"));
        // 3) Text & info function array lifting
        s.set(3, 7, fml("=XLOOKUP(\"AbC\",TRIM(D1:D4),E1:E4)"));
        s.set(4, 7, fml("=XLOOKUP(\"20\",TEXT(F1:F3,\"0\"),E1:E3)"));
        s.set(5, 7, fml("=XLOOKUP(\"PR\",UPPER(LEFT(TRIM(D1:D4),2)),E1:E4)"));
        s.set(6, 7, fml("=XLOOKUP(20,VALUE(D3:D3),E3:E3)"));
        s.set(7, 7, fml("=XLOOKUP(TRUE,EXACT(TRIM(D1:D4),\"AbC\"),E1:E4)"));
        s.set(8, 7, fml("=XLOOKUP(TRUE,ISNUMBER(SEARCH(\"pro\",D1:D4)),E1:E4)"));
        s.set(9, 7, fml("=XLOOKUP(\"x-y\",SUBSTITUTE(D1:D4,\"_\",\"-\"),E1:E4)"));
        s.set(10, 7, fml("=XLOOKUP(TRUE,NOT(ISBLANK(D1:D4)),E1:E4)"));
        // 4) Cross-sheet whole-column computed array vs different sheet whole-column return
        s.set(11, 7, fml("=XLOOKUP(\"S2\"&\"K2\",DataSheet!A:A&DataSheet!B:B,PriceSheet!C:C)"));
    }
    // DataSheet & PriceSheet
    {
        let s2 = wb.sheet_mut(1);
        s2.set(0, 0, txt("S2"));
        s2.set(0, 1, txt("K1"));
        s2.set(1, 0, txt("S2"));
        s2.set(1, 1, txt("K2"));
        let s3 = wb.sheet_mut(2);
        s3.set(0, 2, num(88.0));
        s3.set(1, 2, num(99.5));
    }

    recalc_all(&mut wb);
    let s = wb.sheet(0);

    assert_eq!(s.value(0, 7), Value::Number(201.0));
    assert_eq!(s.value(1, 7), Value::Number(102.0));
    assert_eq!(s.value(2, 7), Value::Number(202.0));
    assert_eq!(s.value(3, 7), Value::Number(10.0));
    assert_eq!(s.value(4, 7), Value::Number(20.0));
    assert_eq!(s.value(5, 7), Value::Number(20.0));
    assert_eq!(s.value(6, 7), Value::Number(30.0));
    assert_eq!(s.value(7, 7), Value::Number(10.0));
    assert_eq!(s.value(8, 7), Value::Number(20.0));
    assert_eq!(s.value(9, 7), Value::Number(40.0));
    assert_eq!(s.value(10, 7), Value::Number(10.0));
    assert_eq!(s.value(11, 7), Value::Number(99.5));
}

#[test]
fn xlookup_params_short_circuit_and_nested_2d() {
    let mut wb = Workbook::new_blank();
    let s = wb.sheet_mut(0);
    // 2D matrix A1:D4
    s.set(0, 1, txt("Jan"));
    s.set(0, 2, txt("Feb"));
    s.set(0, 3, txt("Mar"));
    s.set(1, 0, txt("Item1"));
    s.set(1, 1, num(11.0));
    s.set(1, 2, num(12.0));
    s.set(1, 3, num(13.0));
    s.set(2, 0, txt("Item2"));
    s.set(2, 1, num(21.0));
    s.set(2, 2, num(22.0));
    s.set(2, 3, num(23.0));
    s.set(3, 0, txt("Item3"));
    s.set(3, 1, num(31.0));
    s.set(3, 2, num(32.0));
    s.set(3, 3, num(33.0));

    // Z1 is blank
    // 1) Blank cell Z1 as if_not_found -> Empty (NOT #N/A), on both direct and computed paths
    s.set(0, 5, fml("=XLOOKUP(\"missing\",A2:A4,B2:B4,Z1)"));
    s.set(1, 5, fml("=XLOOKUP(\"missing\",A2:A4&\"\",B2:B4,Z1)"));
    // 2) Omitted if_not_found -> #N/A
    s.set(2, 5, fml("=XLOOKUP(\"missing\",A2:A4,B2:B4,,0)"));
    // 3) Blank cell Z1 as search_mode -> #VALUE!; as match_mode -> 0 (exact)
    s.set(3, 5, fml("=XLOOKUP(\"Item1\",A2:A4,B2:B4,\"nf\",0,Z1)"));
    s.set(4, 5, fml("=XLOOKUP(\"Item2\",A2:A4,B2:B4,\"nf\",Z1,1)"));
    // 4) Short-circuit if_not_found (1/0 must not trigger on hit, both direct and computed)
    s.set(5, 5, fml("=XLOOKUP(\"Item1\",A2:A4,B2:B4,1/0)"));
    s.set(6, 5, fml("=XLOOKUP(\"Item1\",A2:A4&\"\",B2:B4,1/0)"));
    // 5) Dynamic return_array dimension mismatch -> #VALUE!
    s.set(7, 5, fml("=XLOOKUP(\"Item1\",A2:A4,B2:B3+0)"));
    // 6) Nested 2D XLOOKUP (hit and inner #N/A error propagation)
    s.set(8, 5, fml("=XLOOKUP(\"Feb\",B1:D1,XLOOKUP(\"Item2\",A2:A4,B2:D4))"));
    s.set(9, 5, fml("=XLOOKUP(\"Feb\",B1:D1,XLOOKUP(\"NoSuch\",A2:A4,B2:D4))"));
    // 7) 1x1 computed lookup_array with multi-col and multi-row return_array
    s.set(11, 5, fml("=XLOOKUP(\"Item1\",A2:A2&\"\",B2:D2)")); // 1x3 spill -> F12:H12
    s.set(13, 5, fml("=XLOOKUP(\"Jan\",B1:B1&\"\",B2:B4)")); // 3x1 spill -> F14:F16

    recalc_all(&mut wb);
    let s = wb.sheet(0);

    // DA-9 (Excel 16): blank cell Z1 returned from a formula cell materializes as 0 (NOT #N/A).
    assert_eq!(s.value(0, 5), Value::Number(0.0));
    assert_eq!(s.value(1, 5), Value::Number(0.0));
    assert_eq!(s.value(2, 5), Value::Error(ErrKind::Na));
    assert_eq!(s.value(3, 5), Value::Error(ErrKind::Value));
    assert_eq!(s.value(4, 5), Value::Number(21.0));
    assert_eq!(s.value(5, 5), Value::Number(11.0));
    assert_eq!(s.value(6, 5), Value::Number(11.0));
    assert_eq!(s.value(7, 5), Value::Error(ErrKind::Value));
    assert_eq!(s.value(8, 5), Value::Number(22.0));
    assert_eq!(s.value(9, 5), Value::Error(ErrKind::Na));
    assert_eq!(s.value(11, 5), Value::Number(11.0));
    assert_eq!(s.value(11, 6), Value::Number(12.0));
    assert_eq!(s.value(11, 7), Value::Number(13.0));
    assert_eq!(s.value(13, 5), Value::Number(11.0));
    assert_eq!(s.value(14, 5), Value::Number(21.0));
    assert_eq!(s.value(15, 5), Value::Number(31.0));
}

#[test]
fn xlookup_reference_return_semantics() {
    let mut wb = Workbook::new_blank();
    let s = wb.sheet_mut(0);
    let labels = ["A", "B", "C", "D", "E"];
    for (i, k) in labels.iter().enumerate() {
        let r = i as u32;
        s.set(r, 0, txt(k));
        s.set(r, 1, num((i + 1) as f64 * 10.0)); // B1:B5 = 10, 20, 30, 40, 50
        s.set(r, 2, num((i + 1) as f64 * 100.0));
        s.set(r, 3, num((i + 1) as f64 * 1000.0));
    }

    // 1) Range operator `:` with XLOOKUP
    s.set(0, 5, fml("=SUM(B1:XLOOKUP(\"C\",A1:A5,B1:B5))")); // 10+20+30 = 60
    s.set(1, 5, fml("=SUM(XLOOKUP(\"B\",A1:A5,B1:B5):XLOOKUP(\"D\",A1:A5,B1:B5))")); // 20+30+40 = 90
    // 2) OFFSET(XLOOKUP(...), 1, 0)
    s.set(2, 5, fml("=OFFSET(XLOOKUP(\"B\",A1:A5,B1:B5),1,0)")); // B3 = 30
    // 3) ROW / COLUMN scalar & multi-cell spill
    s.set(3, 5, fml("=ROW(XLOOKUP(\"C\",A1:A5,B1:B5))")); // 3
    s.set(4, 5, fml("=COLUMN(XLOOKUP(\"C\",A1:A5,B1:B5))")); // 2
    s.set(5, 5, fml("=COLUMN(XLOOKUP(\"C\",A1:A5,B1:D5))")); // spills F6:H6 = [2, 3, 4]
    // 4) ISREF exact Excel 16 rules
    s.set(7, 5, fml("=ISREF(XLOOKUP(\"C\",A1:A5,B1:B5))")); // TRUE
    s.set(8, 5, fml("=ISREF(XLOOKUP(\"C\",A1:A5,B1:D5))")); // TRUE
    s.set(9, 5, fml("=ISREF(XLOOKUP(\"ZZ\",A1:A5,B1:B5,\"nf\"))")); // FALSE (literal fallback)
    s.set(10, 5, fml("=ISREF(XLOOKUP(\"ZZ\",A1:A5,B1:B5,Z1))")); // TRUE (cell ref fallback)
    s.set(11, 5, fml("=ISREF(XLOOKUP(10,{10,20},{\"a\",\"b\"}))")); // FALSE (const array return)
    s.set(12, 5, fml("=ISREF(XLOOKUP({\"A\";\"B\"},A1:A5,B1:B5))")); // FALSE (array lookup_value)
    s.set(13, 5, fml("=ISREF(XLOOKUP(\"C\",A1:A5,B1:B5+0))")); // FALSE (computed return array)

    recalc_all(&mut wb);
    let s = wb.sheet(0);

    assert_eq!(s.value(0, 5), Value::Number(60.0));
    assert_eq!(s.value(1, 5), Value::Number(90.0));
    assert_eq!(s.value(2, 5), Value::Number(30.0));
    assert_eq!(s.value(3, 5), Value::Number(3.0));
    assert_eq!(s.value(4, 5), Value::Number(2.0));
    assert_eq!(s.value(5, 5), Value::Number(2.0));
    assert_eq!(s.value(5, 6), Value::Number(3.0));
    assert_eq!(s.value(5, 7), Value::Number(4.0));
    assert_eq!(s.value(7, 5), Value::Bool(true));
    assert_eq!(s.value(8, 5), Value::Bool(true));
    assert_eq!(s.value(9, 5), Value::Bool(false));
    assert_eq!(s.value(10, 5), Value::Bool(true));
    assert_eq!(s.value(11, 5), Value::Bool(false));
    assert_eq!(s.value(12, 5), Value::Bool(false));
    assert_eq!(s.value(13, 5), Value::Bool(false));
}

#[test]
fn xlookup_incremental_recalc_dirty_updates_and_spills() {
    let mut wb = Workbook::new_blank();
    let s = wb.sheet_mut(0);
    s.set(0, 0, txt("A"));
    s.set(1, 0, txt("B"));
    s.set(2, 0, txt("C"));
    s.set(0, 1, num(10.0));
    s.set(1, 1, num(20.0));
    s.set(2, 1, num(30.0));
    s.set(0, 2, num(100.0));
    s.set(1, 2, num(200.0));
    s.set(2, 2, num(300.0));

    // Keys in E1:E2
    s.set(0, 4, txt("A"));
    s.set(1, 4, txt("C"));

    // Array-key spill in F1:F2
    s.set(0, 5, fml("=XLOOKUP(E1:E2,A:A,B:B,0)"));
    // Multi-col spill in G1:H1
    s.set(0, 6, fml("=XLOOKUP(E1,A1:A3,B1:C3)"));
    // Reference-returning range sum in G3
    s.set(2, 6, fml("=SUM(B1:XLOOKUP(E2,A1:A3,B1:B3))"));

    recalc_all(&mut wb);
    assert_eq!(wb.sheet(0).value(0, 5), Value::Number(10.0));
    assert_eq!(wb.sheet(0).value(1, 5), Value::Number(30.0));
    assert_eq!(wb.sheet(0).value(0, 6), Value::Number(10.0));
    assert_eq!(wb.sheet(0).value(0, 7), Value::Number(100.0));
    assert_eq!(wb.sheet(0).value(2, 6), Value::Number(60.0));

    let deps = Deps::build(&wb);
    // Update return value B3 = 35 and key E1 = "B", then run incremental recalc_dirty
    wb.sheet_mut(0).set(2, 1, num(35.0));
    wb.sheet_mut(0).set(0, 4, txt("B"));
    recalc_dirty(&mut wb, &deps, &[(0, 2, 1), (0, 0, 4)]);

    let s = wb.sheet(0);
    assert_eq!(s.value(0, 5), Value::Number(20.0));
    assert_eq!(s.value(1, 5), Value::Number(35.0));
    assert_eq!(s.value(0, 6), Value::Number(20.0));
    assert_eq!(s.value(0, 7), Value::Number(200.0));
    assert_eq!(s.value(2, 6), Value::Number(65.0));
}
