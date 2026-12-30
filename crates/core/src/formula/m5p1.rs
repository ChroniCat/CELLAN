//! Results that must not depend on which evaluation path a formula takes.
use super::*;
use crate::model::Value;
use std::time::{Duration, Instant};

pub(crate) fn num(v: f64) -> Cell {
    Cell { value: Value::Number(v), formula: None }
}

pub(crate) fn text(v: &str) -> Cell {
    Cell { value: Value::text(v), formula: None }
}

pub(crate) fn formula(v: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(v.into()) }
}

/// Runs the named test in a process of its own, so that a hang or an abort fails only this test.
/// Returns whether the caller is that process and has to run the body.
pub(crate) fn isolated(name: &str, limit: Duration) -> bool {
    const CHILD: &str = "CELLAN_TEST_ISOLATED";
    if std::env::var(CHILD).is_ok_and(|v| v == name) {
        return true;
    }
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("out.txt");
    let out = std::fs::File::create(&log).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--test-threads=1", "--color=never", "--nocapture"])
        .env(CHILD, name)
        .stdout(out.try_clone().unwrap())
        .stderr(out)
        .spawn()
        .unwrap();
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let log = std::fs::read_to_string(&log).unwrap_or_default();
    match status {
        None => panic!("not finished after {limit:?}\n{log}"),
        Some(s) => assert!(s.success() && log.contains("1 passed; 0 failed;"), "{s}\n{log}"),
    }
    false
}

fn show(v: &Value) -> String {
    format!("{v:?}")
}

pub(crate) fn reopen(wb: &Workbook) -> Workbook {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("book.xlsx");
    crate::xlsx::save(&path, wb).unwrap();
    crate::xlsx::load(&path).unwrap()
}

/// Checks the cells after a full recalculation, a parallel one, an incremental one that starts
/// at `seed`, a save and reopen with the stored results, a recalculation of the reopened file,
/// and by evaluating each formula on its own. Reports every difference at once.
pub(crate) fn check_everywhere(
    wb: &Workbook,
    seed: (usize, u32, u32),
    want: &[(usize, u32, u32, Value)],
) {
    let mut bad = Vec::new();
    let mut check = |step: &str, wb: &Workbook| {
        for (s, r, c, v) in want {
            let got = wb.sheet(*s).value(*r, *c);
            if show(&got) != show(v) {
                let src = wb.sheet(*s).formula_of(*r, *c).map(|f| f.to_string());
                bad.push(format!("{step}: {src:?} gives {got:?}, expected {v:?}"));
            }
        }
    };
    let mut full = wb.clone();
    recalc_all_force(&mut full);
    check("full", &full);

    let mut wide = wb.clone();
    let mut other = crate::Sheet::new("Filler");
    for r in 0..2_600 {
        other.set(r, 0, formula("=1+1"));
    }
    wide.sheets.push(other);
    recalc_all_force(&mut wide);
    check("parallel", &wide);

    let graph = deps::Deps::build_after_recalc(&full);
    let mut part = full.clone();
    let old = part.sheet(seed.0).get(seed.1, seed.2).as_deref().cloned();
    part.sheet_mut(seed.0).set(seed.1, seed.2, text("changed"));
    recalc_dirty(&mut part, &graph, &[seed]);
    match old {
        Some(cell) => part.sheet_mut(seed.0).set(seed.1, seed.2, cell),
        None => part.sheet_mut(seed.0).set(seed.1, seed.2, Cell::default()),
    }
    recalc_dirty(&mut part, &graph, &[seed]);
    check("incremental", &part);

    let mut disk = reopen(&full);
    check("reopened", &disk);
    recalc_all_force(&mut disk);
    check("reopened and recalculated", &disk);

    for (s, r, c, v) in want {
        let src = full.sheet(*s).formula_of(*r, *c).unwrap().to_string();
        let shared = SharedCalcCaches::default();
        for with_shared in [false, true] {
            let mut calc = Calc::new(&full);
            if with_shared {
                calc.shared = Some(&shared);
            }
            let node = compile_at(src.trim_start_matches('='), *r, *c).unwrap();
            // A formula cell stores the blank it reads as zero.
            let got = match from_fvalue(&calc.eval_node_at(&node, *s, (*r, *c)).scalar()) {
                Value::Empty => Value::Number(0.0),
                v => v,
            };
            if show(&got) != show(v) {
                bad.push(format!("direct {with_shared}: {src} gives {got:?}, expected {v:?}"));
            }
        }
    }
    assert!(bad.is_empty(), "{} differences\n{}", bad.len(), bad.join("\n"));
}

fn near(v: &FValue, want: f64, tol: f64) -> bool {
    matches!(v, FValue::Number(n) if (n - want).abs() <= tol * want.abs().max(1.0))
}

#[test]
fn m5p1_79_omitted_arguments_count_the_same_at_every_range_size() {
    let mut wb = Workbook::new_blank();
    let mut want = Vec::new();
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, num(5.0));
    sh.set(0, 1, num(-5.0));
    sh.set(0, 2, num(3100.0));
    sh.set(0, 3, num(-2010.0));
    let mut row = 100;
    for n in [63, 64, 65] {
        for (src, v) in [
            (format!("=COUNT(A1:A{n},,9)"), 3.0),
            (format!("=MIN(A1:A{n},,9)"), 0.0),
            (format!("=MAX(B1:B{n},,B1)"), 0.0),
            (format!("=MAX(B1:B{n},,-9)"), 0.0),
            (format!("=AVERAGE(A1:A{n},,10)"), 5.0),
            (format!("=SUM(A1:A{n},,9)"), 14.0),
            (format!("=COUNTA(A1:A{n},,9)"), 3.0),
            // A reference to a blank cell is not an omitted argument.
            (format!("=COUNT(A1:A{n},K1,9)"), 2.0),
            (format!("=MIN(A1:A{n},K1,9)"), 5.0),
            (format!("=MAX(B1:B{n},K1,B1)"), -5.0),
            (format!("=AVERAGE(A1:A{n},K1,9)"), 7.0),
            (format!("=COUNTA(A1:A{n},K1,9)"), 2.0),
            (format!("=COUNT(C1:C{n},,9)"), 3.0),
            (format!("=MIN(C1:C{n},,4500)"), 0.0),
            (format!("=MAX(D1:D{n},,D1)"), 0.0),
            (format!("=COUNT(C1:C{n},K1,9)"), 2.0),
            (format!("=COUNT(A1:A{n},)"), 2.0),
            (format!("=MIN(,A1:A{n})"), 0.0),
        ] {
            sh.set(row, 6, formula(&src));
            want.push((0, row, 6, Value::Number(v)));
            row += 1;
        }
    }
    check_everywhere(&wb, (0, 0, 0), &want);
}

#[test]
fn m5p1_87_adding_zero_terms_never_changes_a_dot_product() {
    let mut wb = Workbook::new_blank();
    let mut want = Vec::new();
    let sh = wb.sheet_mut(0);
    // A:B hold zeros below the terms, C:D stay blank. E is a third factor of 1.
    for r in 0..512 {
        for c in [0, 1] {
            sh.set(r, c, num(0.0));
        }
        sh.set(r, 4, num(1.0));
    }
    for (r, a, b) in [(0, 1e8, 1e8), (1, -1e8, 1e8), (8, 1.0, 1.0)] {
        for c in [0, 2] {
            sh.set(r, c, num(a));
            sh.set(r, c + 1, num(b));
        }
    }
    let mut row = 600;
    for n in [127, 128, 129, 255, 256, 257, 512] {
        for src in [
            format!("=SUMPRODUCT(A1:A{n},B1:B{n})"),
            format!("=SUMPRODUCT(C1:C{n},D1:D{n})"),
            format!("=SUMPRODUCT(A1:A{n},B1:B{n},E1:E{n})"),
            format!("=SUMPRODUCT(A1:A{n}*B1:B{n})"),
            format!("=SUMPRODUCT((E1:E{n}=1)*A1:A{n}*B1:B{n})"),
        ] {
            sh.set(row, 6, formula(&src));
            want.push((0, row, 6, Value::Number(1.0)));
            row += 1;
        }
    }
    // The same terms after a first page that leaves a running total.
    sh.set(300, 7, num(1e16));
    sh.set(300, 8, num(1.0));
    for r in 301..340 {
        sh.set(r, 7, num(if r == 301 { -1e16 } else if r == 309 { 1.0 } else { 0.0 }));
        sh.set(r, 8, num(1.0));
        sh.set(r, 9, num(1.0));
    }
    sh.set(300, 9, num(1.0));
    sh.set(row, 6, formula("=SUMPRODUCT(H1:H512,I1:I512)"));
    want.push((0, row, 6, Value::Number(1.0)));
    sh.set(row + 1, 6, formula("=SUMPRODUCT(H1:H512,I1:I512,J1:J512)"));
    want.push((0, row + 1, 6, Value::Number(1.0)));
    row += 2;
    for n in [15u32, 16, 17] {
        let last = crate::model::col_label(20 + n - 1);
        for k in 0..n {
            let v = match k {
                0 => 1e8,
                1 => -1e8,
                8 => 1.0,
                _ => 0.0,
            };
            sh.set(20 + n, 20 + k, num(v));
            sh.set(100 + k, 19 + n, num(if k < 2 { 1e8 } else { f64::from(u8::from(k == 8)) }));
        }
        let col = crate::model::col_label(19 + n);
        let src = format!("=INDEX(MMULT(U{0}:{last}{0},{col}101:{col}{1}),1,1)", 21 + n, 100 + n);
        sh.set(row, 6, formula(&src));
        want.push((0, row, 6, Value::Number(1.0)));
        row += 1;
    }
    check_everywhere(&wb, (0, 0, 0), &want);
}

#[test]
fn m5p1_87_long_products_follow_the_row_order() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for (scale, digits) in [(1.0, 0), (0.01, 2), (1e14, 0), (1e-9, 3)] {
        for n in [1usize, 7, 8, 128, 255, 256, 257, 1000, 10_000] {
            let mut wb = Workbook::new_blank();
            let sh = wb.sheet_mut(0);
            let (mut two, mut three) = (0.0, 0.0);
            for r in 0..n {
                let mut v = || {
                    let x = (next() % 2_000_001) as f64 - 1_000_000.0;
                    if digits == 0 { x * scale } else { (x * scale * 1e3).round() / 1e3 }
                };
                let (a, b, c) = (v(), (next() % 97) as f64 / 8.0, (next() % 11) as f64);
                sh.set(r as u32, 0, num(a));
                sh.set(r as u32, 1, num(b));
                sh.set(r as u32, 2, num(c));
                two += a * b;
                three += a * b * c;
            }
            for (src, want) in [
                (format!("=SUMPRODUCT(A1:A{n},B1:B{n})"), two),
                (format!("=SUMPRODUCT(A1:A{n},B1:B{n},C1:C{n})"), three),
            ] {
                assert_eq!(show(&from_fvalue(&eval_formula(&wb, 0, &src))), show(&Value::Number(want)), "{src}");
            }
        }
    }
}

#[test]
fn m5p1_89_lookup_over_computed_keys_reports_a_cycle_instead_of_hanging() {
    if !isolated(
        "formula::m5p1::m5p1_89_lookup_over_computed_keys_reports_a_cycle_instead_of_hanging",
        Duration::from_secs(60),
    ) {
        return;
    }
    let circular = Value::Error(ErrKind::Circular);
    let key = |c: &str| format!("=XMATCH(\"X\",UPPER(${c}$1:${c}$2),0)");
    let book = |b1: &str| {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, formula(&key("B")));
        sh.set(0, 1, formula(b1));
        sh.set(1, 1, text("x"));
        sh.set(1, 2, text("x"));
        wb
    };
    for (b1, a, b) in [
        ("=1".to_string(), Value::Number(2.0), Value::Number(1.0)),
        (key("C"), Value::Number(2.0), Value::Number(2.0)),
        ("=B1".to_string(), Value::Number(2.0), circular.clone()),
    ] {
        let mut wb = book(&b1);
        recalc_all_force(&mut wb);
        assert_eq!((wb.sheet(0).value(0, 0), wb.sheet(0).value(0, 1)), (a, b), "{b1}");
    }
    // Both cells ask for the same index while the second one is part of the keys. The circular
    // cell is reported and counts as an error among the keys, as in a lookup over plain cells.
    let mut plain = book("=XMATCH(\"X\",$B$1:$B$2,0)");
    recalc_all_force(&mut plain);
    let mut wb = book(&key("B"));
    let cells = |wb: &Workbook| (wb.sheet(0).value(0, 0), wb.sheet(0).value(0, 1));
    recalc_all_force(&mut wb);
    for step in 0..3 {
        assert_eq!(cells(&wb), cells(&plain), "{step}");
        assert!(wb.runtime_cycles_on_sheet(0).contains(&(0, 1)), "{step}");
        assert_eq!(wb.runtime_cycles_on_sheet(0), plain.runtime_cycles_on_sheet(0), "{step}");
        if step == 0 {
            recalc_all_force(&mut wb);
        } else {
            let graph = deps::Deps::build_after_recalc(&wb);
            recalc_dirty(&mut wb, &graph, &[(0, 1, 1)]);
        }
    }
    // Breaking the cycle brings both results back.
    wb.sheet_mut(0).set(0, 1, num(7.0));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheet(0).value(0, 0), Value::Number(2.0));
    assert!(wb.runtime_cycles_on_sheet(0).is_empty());

    // A ring of more columns than there are build locks, so that different keys share a lock.
    let wide = 160u32;
    for form in ["UPPER({c}$1:{c}$2)", "{c}$1:{c}$2&\"\"", "LOWER({c}$1:{c}$2)&\"-\"&{c}$1:{c}$2"] {
        let mut ring = Workbook::new_blank();
        let sh = ring.sheet_mut(0);
        for c in 0..wide {
            let next = crate::model::col_label((c + 1) % wide);
            let keys = form.replace("{c}", &format!("${next}"));
            sh.set(0, c, formula(&format!("=XMATCH(\"x*\",{keys},0)")));
            sh.set(1, c, text("x"));
        }
        recalc_all_force(&mut ring);
        assert!((0..wide).all(|c| !matches!(ring.sheet(0).value(0, c), Value::Empty)), "{form}");
    }

    // Conditional sums read computed columns the same way.
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for r in 0..400u32 {
        sh.set(r, 0, text(["x1", "y1"][r as usize % 2]));
        sh.set(r, 1, num(1.0));
    }
    for r in [3, 5] {
        sh.set(r, 0, formula("=\"y\"&SUMPRODUCT((LEFT($A$1:$A$400,1)=\"x\")*$B$1:$B$400)"));
    }
    for r in 0..4 {
        sh.set(r, 4, formula("=SUMPRODUCT((LEFT($A$1:$A$400,1)=\"x\")*$B$1:$B$400)"));
    }
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheet(0).value(3, 0), circular);

    // A cancelled pass leaves the locks free for the next one.
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for r in 0..9_000u32 {
        sh.set(r, 1, text(&format!("k{r}")));
    }
    for r in 0..3_000u32 {
        sh.set(r, 0, formula(&format!("=XMATCH(\"K{r}\",UPPER($B$1:$B$9000),0)")));
    }
    let graph = deps::Deps::build(&wb);
    let stop = std::sync::atomic::AtomicBool::new(true);
    assert!(!recalc_dirty_cancelable(&mut wb.clone(), &graph, &[(0, 0, 1)], &stop));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheet(0).value(2_999, 0), Value::Number(3_000.0));
}

fn linked(cells: &[(u32, u32, f64)]) -> Workbook {
    let mut wb = Workbook::new_blank();
    let mut link = crate::xlinks::ExternalBook {
        index: 1,
        target: "numbers.xlsx".into(),
        sheets: vec!["Data".into()],
        defined_names: vec![("Rates".into(), None, "Data!$A$1:$A$3".into())],
        refreshed: true,
        ..Default::default()
    };
    let mut local = crate::Sheet::new("Data");
    for &(r, c, v) in cells {
        link.cache.insert((0, r, c), Value::Number(v));
        local.set(r, c, num(v));
    }
    wb.sheets.push(local);
    wb.links.push(link);
    wb
}

#[test]
fn m5p1_95_implicit_intersection_reads_the_external_cell_on_the_formula_row() {
    let mut cells = vec![(0, 0, 10.0), (1, 0, 20.0), (2, 0, 30.0)];
    cells.extend([(1, 5, 140.0), (2, 5, 150.0), (3, 5, 160.0)]);
    cells.extend([(9, 1, 160.0), (9, 2, 170.0), (9, 3, 180.0)]);
    let mut wb = linked(&cells);
    let mut want = Vec::new();
    let sh = wb.sheet_mut(0);
    let none = Value::Error(ErrKind::Value);
    let n = Value::Number;
    let mut col = 6;
    for (src, values) in [
        ("@{b}Data!A1:A3", [n(10.0), n(20.0), n(30.0), none.clone(), none.clone()]),
        ("SINGLE({b}Data!A1:A3)", [n(10.0), n(20.0), n(30.0), none.clone(), none.clone()]),
        ("@{b}Data!F2:F4", [none.clone(), n(140.0), n(150.0), n(160.0), none.clone()]),
        ("@{b}Data!A2", [n(20.0), n(20.0), n(20.0), n(20.0), n(20.0)]),
        ("@{b}Data!A2:A2", [n(20.0), n(20.0), n(20.0), n(20.0), n(20.0)]),
        ("@{b}Data!A1:B3", [none.clone(), none.clone(), none.clone(), none.clone(), none.clone()]),
        ("@{b}Data!A:A", [n(10.0), n(20.0), n(30.0), n(0.0), n(0.0)]),
        ("SUM(@{b}Data!A1:A3,5)", [n(15.0), n(25.0), n(35.0), none.clone(), none.clone()]),
    ] {
        for book in ["", "[1]"] {
            for (r, v) in values.iter().enumerate() {
                sh.set(r as u32, col, formula(&format!("={}", src.replace("{b}", book))));
                want.push((0, r as u32, col, v.clone()));
            }
            col += 1;
        }
    }
    for (r, v) in [n(10.0), n(20.0), n(30.0), none.clone()].into_iter().enumerate() {
        sh.set(r as u32, col, formula("=@[1]!Rates"));
        want.push((0, r as u32, col, v));
    }
    // Horizontal ranges intersect with the formula's column.
    for (c, v) in [none.clone(), n(160.0), n(170.0), n(180.0), none.clone()].into_iter().enumerate() {
        for (r, book) in [(30, ""), (31, "[1]")] {
            sh.set(r, c as u32, formula(&format!("=@{book}Data!B10:D10")));
            want.push((0, r, c as u32, v.clone()));
        }
    }
    check_everywhere(&wb, (0, 60, 0), &want);
}

#[test]
fn m5p1_97_lookups_use_the_array_that_iferror_returns() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for (r, c, v) in [(0, 2, 1.0), (0, 3, 999.0), (1, 2, 2.0), (1, 3, 888.0), (0, 7, 5.0)] {
        sh.set(r, c, num(v));
    }
    sh.set(1, 7, Cell { value: Value::Error(ErrKind::Na), formula: None });
    let mut want = Vec::new();
    for (row, (src, v)) in [
        ("=VLOOKUP(1,IFERROR({1,100;2,200},C1:D2),2,FALSE)", 100.0),
        ("=VLOOKUP(1,IFNA({1,100;2,200},C1:D2),2,FALSE)", 100.0),
        ("=VLOOKUP(1,IFERROR(1/0,C1:D2),2,FALSE)", 999.0),
        ("=VLOOKUP(1,IFNA(NA(),C1:D2),2,FALSE)", 999.0),
        ("=VLOOKUP(1,IFERROR(C1:D2,{1,100}),2,FALSE)", 999.0),
        ("=HLOOKUP(100,IFERROR({1,100;2,200},C1:D2),2,FALSE)", 200.0),
        ("=MATCH(100,IFERROR({100;200},D1:D2),0)", 1.0),
        ("=MATCH(888,IFERROR({100;200}/0,D1:D2),0)", 2.0),
        ("=ROWS(IFERROR(7,C1:C2))", 1.0),
        ("=ROWS(IFERROR(1/0,C1:C2))", 2.0),
        ("=ROWS(IFERROR(C1:C2,7))", 2.0),
        // Only the failing item of the first argument is replaced.
        ("=MATCH(888,IFNA(H1:H2,D1:D2),0)", 2.0),
        ("=MATCH(5,IFNA(H1:H2,D1:D2),0)", 1.0),
        ("=VLOOKUP(2,IFERROR(C1:D2*1,0),2,FALSE)", 888.0),
        ("=MATCH(2,IFERROR(IFERROR(1/0,C1:C2),0),0)", 2.0),
        ("=SUM(OFFSET(IFERROR(C1,D1),0,1,2,1))", 1_887.0),
    ]
    .into_iter()
    .enumerate()
    {
        sh.set(row as u32 + 10, 10, formula(src));
        want.push((0, row as u32 + 10, 10, Value::Number(v)));
    }
    sh.set(40, 10, formula("=VLOOKUP(1,IFERROR(1/0,2/0),2,FALSE)"));
    want.push((0, 40, 10, Value::Error(ErrKind::Div0)));
    // An array has no address, whether it comes from IFERROR or is written out.
    sh.set(41, 10, formula("=OFFSET(IFERROR({1;2},C1:C2),0,0)"));
    let FValue::Error(e) = eval_formula(&Workbook::new_blank(), 0, "=OFFSET({1;2},0,0)") else {
        panic!()
    };
    want.push((0, 41, 10, Value::Error(e)));
    check_everywhere(&wb, (0, 0, 7), &want);
    // A random first argument has one value for the test, the shape and the lookup.
    for _ in 0..200 {
        let got = eval_formula(
            &wb,
            0,
            "=VLOOKUP(1,IFERROR(IF(RAND()<0.5,1/0,{1,100}),C1:D2),2,FALSE)",
        );
        assert!(near(&got, 100.0, 0.0) || near(&got, 999.0, 0.0), "{got:?}");
    }
}

#[test]
fn m5p1_100_a_whole_column_name_lines_up_like_the_column_itself() {
    let mut wb = Workbook::new_blank();
    wb.sheets.push(crate::Sheet::new("Sheet2"));
    wb.sheets.push(crate::Sheet::new("Sheet3"));
    wb.names.push(("Amount".into(), None, "Sheet1!$A:$A".into()));
    wb.names.push(("Local".into(), Some(2), "Sheet1!$A:$A".into()));
    wb.names.push(("Line".into(), None, "Sheet1!$1:$1".into()));
    wb.sheets[0].set(0, 0, num(7.0));
    for i in 0..3 {
        wb.sheets[1].set(i, 0, num(1.0));
        wb.sheets[1].set(0, i, num(1.0));
    }
    let mut want = Vec::new();
    for (i, (src, v)) in [
        ("=SUM(IF(Sheet2!A:A>0,Amount,0))", 7.0),
        ("=SUM(IF(Sheet2!A:A>0,Sheet1!$A:$A,0))", 7.0),
        ("=SUM(IF(Sheet2!A:A>0,Local,0))", 7.0),
        ("=SUM(IF(Sheet2!A:A>0,Sheet3!Local,0))", 7.0),
        ("=SUM(IF(Sheet2!1:1>0,Line,0))", 7.0),
        ("=SUM(IF(Amount>0,Sheet2!A:A,0))", 1.0),
        ("=SUM((Sheet2!A:A>0)*Amount)", 7.0),
        ("=SUMPRODUCT((Sheet2!A:A>0)*Amount)", 7.0),
        ("=COUNT(IF(Sheet2!A:A>0,Amount))", 1.0),
    ]
    .into_iter()
    .enumerate()
    {
        wb.sheets[2].set(i as u32, 4, formula(src));
        want.push((2, i as u32, 4, Value::Number(v)));
    }
    check_everywhere(&wb, (1, 0, 0), &want);
    // Data in another column of the named sheet has no influence.
    wb.sheets[0].set(2, 5, num(3.0));
    check_everywhere(&wb, (0, 2, 5), &want);
}

#[test]
fn m5p1_109_running_results_over_long_blank_ranges_keep_one_result_per_cell() {
    if !isolated(
        "formula::m5p1::m5p1_109_running_results_over_long_blank_ranges_keep_one_result_per_cell",
        Duration::from_secs(120),
    ) {
        return;
    }
    let mut wb = Workbook::new_blank();
    let scan = "SCAN(0,{r},LAMBDA(a,v,a+1))";
    let total = |n: f64| n * (n + 1.0) / 2.0;
    let eval = |wb: &Workbook, src: &str| {
        let started = Instant::now();
        let v = eval_formula(wb, 0, src);
        eprintln!("{src} {:?} {:?}", v.clone().scalar(), started.elapsed());
        v
    };
    for data in 0..3 {
        // Blank, then one value near the top, then one value in the middle as well.
        if data == 1 {
            wb.sheet_mut(0).set(4, 0, num(1.0));
        } else if data == 2 {
            wb.sheet_mut(0).set(150_000, 0, num(1.0));
        }
        for last in [201u32, 200_001, 200_002, 210_000] {
            let n = f64::from(last - 1);
            let s = scan.replace("{r}", &format!("A2:A{last}"));
            assert_eq!(eval(&wb, &format!("=ROWS({s})")), FValue::Number(n), "{data} {last}");
            assert_eq!(eval(&wb, &format!("=SUM({s})")), FValue::Number(total(n)), "{data} {last}");
            assert_eq!(
                eval(&wb, &format!("=SUM(BYCOL({s},LAMBDA(y,SUM(y))))")),
                FValue::Number(total(n)),
                "{data} {last}"
            );
            if data != 1 {
                assert_eq!(
                    eval(&wb, &format!("=SUM(BYROW({s},LAMBDA(y,SUM(y))))")),
                    FValue::Number(total(n)),
                    "{data} {last}"
                );
            }
        }
    }
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).set(4, 0, num(1.0));
    for (src, want) in [
        ("=ROWS(MAP(A2:A200002,LAMBDA(v,1)))", 200_001.0),
        ("=SUM(MAP(A2:A200002,LAMBDA(v,1)))", 200_001.0),
        ("=ROWS(BYROW(A2:A200002,LAMBDA(v,1)))", 200_001.0),
        ("=SUM(BYROW(A2:A200002,LAMBDA(v,1)))", 200_001.0),
        ("=COLUMNS(BYCOL(A2:XFD2,LAMBDA(v,1)))", 16_384.0),
        ("=SUM(BYCOL(A2:XFD2,LAMBDA(v,1)))", 16_384.0),
        ("=SUM(BYCOL(A2:A200002,LAMBDA(v,ROWS(v))))", 200_001.0),
        ("=SUM(SCAN(0,A2:B200002,LAMBDA(a,v,1)))", 400_002.0),
        ("=INDEX(SCAN(0,A2:A200002,LAMBDA(a,v,a+v)),200001,1)", 1.0),
    ] {
        assert_eq!(eval(&wb, src), FValue::Number(want), "{src}");
    }
    // Whole columns are still worked through as far as they are used, and never crash.
    for blank in [true, false] {
        let mut wb = Workbook::new_blank();
        if !blank {
            wb.sheet_mut(0).set(4, 0, num(1.0));
        }
        for f in ["BYROW", "BYCOL"] {
            for r in ["A:A", "A2:A1048576", "A:C"] {
                let s = scan.replace("{r}", r);
                let got = eval(&wb, &format!("=SUM({f}({s},LAMBDA(y,SUM(y))))"));
                assert!(matches!(got, FValue::Number(n) if n >= 1.0) || matches!(got, FValue::Error(_)), "{got:?}");
                eval(&wb, &format!("=SUM({f}({r},LAMBDA(y,SUM(y))))"));
            }
        }
    }
    wb.sheet_mut(0).set(0, 2, formula("=SUM(BYROW(SCAN(0,A2:A200002,LAMBDA(a,v,a+1)),LAMBDA(y,SUM(y))))"));
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheet(0).value(0, 2), Value::Number(total(200_001.0)));
    let mut disk = reopen(&wb);
    assert_eq!(disk.sheet(0).value(0, 2), Value::Number(total(200_001.0)));
    recalc_all_force(&mut disk);
    assert_eq!(disk.sheet(0).value(0, 2), Value::Number(total(200_001.0)));
}

#[test]
fn m5p1_112_xirr_finds_the_rate_from_any_first_guess() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for (r, (d, v)) in [(30_000.0, 0.0), (44_600.0, -100.0), (44_965.0, 110.0)].into_iter().enumerate() {
        sh.set(r as u32, 0, num(v));
        sh.set(r as u32, 1, num(d));
    }
    let mut bad = Vec::new();
    for guess in ["", ",0.1", ",0.8", ",1", ",1.2", ",2", ",5", ",-0.5", ",0"] {
        for src in [
            format!("=XIRR({{0;-100;110}},{{30000;44600;44965}}{guess})"),
            format!("=XIRR({{-100;110}},{{44600;44965}}{guess})"),
            format!("=XIRR(A1:A3,B1:B3{guess})"),
            format!("=XIRR(A2:A3,B2:B3{guess})"),
            format!("=XIRR({{0;0;-1E9;1.1E9}},{{1;2;44600;44965}}{guess})"),
            // Sixty years between the payments.
            format!("=XIRR({{-100;30448.164}},{{1;21901}}{guess})"),
        ] {
            let got = eval_formula(&wb, 0, &src);
            if !near(&got, 0.1, 1e-7) {
                bad.push(format!("{src} {got:?}"));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    // Payments of one sign have no rate, and a rate beyond the range is an error, not the guess.
    for src in [
        "=XIRR({0;100;110},{30000;44600;44965})",
        "=XIRR({0;0;0},{30000;44600;44965},0.3)",
    ] {
        assert_eq!(eval_formula(&wb, 0, src), FValue::Error(ErrKind::Num), "{src}");
    }
    wb.sheet_mut(0).set(0, 3, formula("=ROUND(XIRR(A1:A3,B1:B3,5),6)"));
    wb.sheet_mut(0).set(1, 3, formula("=ROUND(XIRR(A2:A3,B2:B3,5),6)"));
    check_everywhere(&wb, (0, 1, 0), &[(0, 0, 3, Value::Number(0.1)), (0, 1, 3, Value::Number(0.1))]);
}

#[test]
fn m5p1_113_many_lookup_keys_get_the_computed_return_value_past_the_last_used_row() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Report".into();
    wb.sheets.push(crate::Sheet::new("Source"));
    wb.sheets.push(crate::Sheet::new("Totals"));
    wb.sheets[1].set(0, 0, text("first"));
    wb.sheets[1].set(9, 0, text("id"));
    wb.sheets[2].set(0, 1, num(1.0));
    // The same layout along a row.
    wb.sheets[1].set(20, 0, text("first"));
    wb.sheets[1].set(20, 9, text("id"));
    wb.sheets[2].set(1, 0, num(1.0));
    let mut want = Vec::new();
    for (i, (src, v)) in [
        ("=SUM(XLOOKUP({\"id\",\"first\"},Source!A:A,Totals!B:B+7))", 15.0),
        ("=SUM(XLOOKUP({\"id\";\"first\"},Source!A:A,Totals!B:B+7))", 15.0),
        ("=SUM(XLOOKUP({\"id\";\"id\"},Source!A:A,Totals!B:B+7))", 14.0),
        ("=XLOOKUP(\"id\",Source!A:A,Totals!B:B+7)", 7.0),
        ("=INDEX(XLOOKUP({\"id\";\"first\"},Source!A:A,Totals!B:B+7),1)", 7.0),
        ("=SUM(XLOOKUP({\"id\";\"first\"},Source!A1:A10,Totals!B1:B10+7))", 15.0),
        ("=SUM(XLOOKUP({\"id\";\"first\"},Source!A:A,7+Totals!B:B))", 15.0),
        ("=SUM(XLOOKUP({\"id\";\"first\"},Source!A:A,IF(Totals!B:B>0,3,4)))", 7.0),
        ("=SUM(XLOOKUP({\"id\";\"first\"},Source!A:A,-(Totals!B:B+7)*2))", -30.0),
        ("=SUM(XLOOKUP({\"id\";\"first\"},Source!A:A,Totals!B:B))", 1.0),
        ("=SUM(XLOOKUP({\"id\";\"none\"},Source!A:A,Totals!B:B+7,100))", 107.0),
        ("=SUM(XLOOKUP({\"id\";\"first\"},Source!21:21,Totals!2:2+7))", 15.0),
        ("=XLOOKUP(\"id\",Source!21:21,Totals!2:2+7)", 7.0),
    ]
    .into_iter()
    .enumerate()
    {
        wb.sheets[0].set(i as u32, 0, formula(src));
        want.push((0, i as u32, 0, Value::Number(v)));
    }
    check_everywhere(&wb, (2, 0, 1), &want);
    // An unrelated value further down or to the right changes nothing.
    wb.sheets[2].set(9, 5, num(3.0));
    wb.sheets[2].set(30, 30, num(3.0));
    check_everywhere(&wb, (2, 9, 5), &want);
    // The same lookup with the match further below the used rows.
    let mut wb = Workbook::new_blank();
    wb.sheets.push(crate::Sheet::new("Source"));
    wb.sheets.push(crate::Sheet::new("Totals"));
    wb.sheets[1].set(0, 0, text("first"));
    wb.sheets[1].set(99, 0, text("id"));
    wb.sheets[2].set(0, 1, num(31.0));
    wb.sheets[0].set(0, 0, formula("=SUM(XLOOKUP({\"id\",\"first\"},Source!A:A,Totals!B:B+10))"));
    check_everywhere(&wb, (2, 0, 1), &[(0, 0, 0, Value::Number(51.0))]);
}

#[test]
fn m5p1_153_conditional_products_multiply_and_add_row_by_row() {
    let mut wb = Workbook::new_blank();
    let mut want = Vec::new();
    {
        let sh = wb.sheet_mut(0);
        for r in 0..256u32 {
            sh.set(r, 0, num(f64::from(u8::from(r < 3))));
            for c in 1..=4 {
                sh.set(r, c, num(0.0));
            }
            sh.set(r, 5, num(1.0));
            sh.set(r, 6, num(0.0));
            sh.set(r, 7, num(f64::from(r)));
        }
        for (r, v) in [1e13, 0.1, -1e13].into_iter().enumerate() {
            sh.set(r as u32, 1, num(v));
        }
        for (r, v) in [1e15, 0.1, -1e15].into_iter().enumerate() {
            sh.set(r as u32, 2, num(v));
        }
        for (r, v) in [1e12, 0.1, -1e12].into_iter().enumerate() {
            sh.set(r as u32, 3, num(v));
        }
        sh.set(0, 4, num(1e307));
        sh.set(0, 6, num(1e-307));
    }
    let n = |v: f64| Value::Number(v);
    let over = Value::Error(ErrKind::Num);
    let dense = |vals: [f64; 3], k: f64| {
        let mut t = 0.0;
        for v in vals {
            t += v * k * 1.0;
        }
        t
    };
    let tenth = |k: f64| 1e307 * k * 1e-307;
    let mut row = 0;
    for last in [255u32, 256, 257, 258, 400] {
        for (src, v) in [
            ("=SUMPRODUCT((A1:A{n}=1)*B1:B{n}*100*F1:F{n})", n(dense([1e13, 0.1, -1e13], 100.0))),
            ("=SUMPRODUCT((A1:A{n}=1)*B1:B{n}*F1:F{n}*100)", n(dense([1e13, 0.1, -1e13], 100.0))),
            ("=SUMPRODUCT(100*(A1:A{n}=1)*B1:B{n}*F1:F{n})", n(dense([1e13, 0.1, -1e13], 100.0))),
            ("=SUMPRODUCT(--(A1:A{n}=1),B1:B{n}*100,F1:F{n})", n(dense([1e13, 0.1, -1e13], 100.0))),
            ("=SUMPRODUCT((A1:A{n}=1)*(H1:H{n}<=2)*B1:B{n}*100*F1:F{n})", n(dense([1e13, 0.1, -1e13], 100.0))),
            ("=SUMPRODUCT((A1:A{n}=1)*C1:C{n}*100*F1:F{n})", n(dense([1e15, 0.1, -1e15], 100.0))),
            ("=SUMPRODUCT((A1:A{n}=1)*D1:D{n}*100*F1:F{n})", n(dense([1e12, 0.1, -1e12], 100.0))),
            ("=SUMPRODUCT((A1:A{n}=1)*D1:D{n}*$J$1*F1:F{n})", n(dense([1e12, 0.1, -1e12], 100.0))),
            // Leaving the range of numbers on the way is an error, whatever follows.
            ("=SUMPRODUCT((A1:A{n}=1)*E1:E{n}*100*G1:G{n})", over.clone()),
            ("=SUMPRODUCT((A1:A{n}=1)*E1:E{n}*1E12*G1:G{n})", over.clone()),
            ("=SUMPRODUCT((A1:A{n}=1)*E1:E{n}*G1:G{n}*100)", n(1e307 * 1e-307 * 100.0)),
            ("=SUMPRODUCT((A1:A{n}=1)*E1:E{n}*(1E12*G1:G{n}))", n(1e307 * (1e12 * 1e-307))),
        ] {
            wb.sheet_mut(0).set(row, 12, formula(&src.replace("{n}", &last.to_string())));
            // The same formula again, so that it may use what the first one prepared.
            wb.sheet_mut(0).set(row, 13, formula(&src.replace("{n}", &last.to_string())));
            want.push((0, row, 12, v.clone()));
            want.push((0, row, 13, v));
            row += 1;
        }
    }
    let _ = tenth;
    wb.sheet_mut(0).set(0, 9, num(100.0));
    check_everywhere(&wb, (0, 0, 0), &want);
}

#[test]
fn m5p1_153_every_conditional_product_path_matches_a_plain_loop() {
    let mut state = 0x1234_5678_9abc_def1u64;
    let mut next = |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    let rows = 700u32;
    for round in 0..6 {
        let mut wb = Workbook::new_blank();
        let mut data = Vec::new();
        for r in 0..rows {
            let key = f64::from(next(5) as u32);
            let day = f64::from(next(40) as u32) + if round == 5 { 0.25 } else { 0.0 };
            let amount = match round {
                0 => f64::from(next(2_000) as u32) - 1_000.0,
                1 => (next(2_000_000) as f64 - 1_000_000.0) / 100.0,
                2 => (next(9) as f64 - 4.0) * 10f64.powi(next(26) as i32 - 9),
                _ => (next(2_000_000) as f64 - 1_000_000.0) / 7.0,
            };
            let rate = [1.0, 0.13, 7.0, 1e-3][next(4) as usize];
            let sh = wb.sheet_mut(0);
            sh.set(r, 0, num(key));
            sh.set(r, 1, num(day));
            // Every fifth amount is missing.
            if r % 5 != 0 || round < 3 {
                sh.set(r, 2, num(amount));
                data.push((key, day, amount, rate));
            } else {
                data.push((key, day, 0.0, rate));
            }
            sh.set(r, 3, num(rate));
        }
        type Row = (f64, f64, f64, f64);
        let cases: Vec<(String, Box<dyn Fn(&Row) -> Option<f64>>)> = (0..5)
            .flat_map(|k| {
                let k = f64::from(k);
                let v: Vec<(String, Box<dyn Fn(&Row) -> Option<f64>>)> = vec![
                    (format!("(A1:A{{n}}={k})*C1:C{{n}}*0.07"), Box::new(move |d| (d.0 == k).then(|| d.2 * 0.07))),
                    (format!("(A1:A{{n}}={k})*0.07*C1:C{{n}}*D1:D{{n}}"), Box::new(move |d| (d.0 == k).then(|| 0.07 * d.2 * d.3))),
                    (format!("--(A1:A{{n}}={k}),C1:C{{n}},D1:D{{n}}"), Box::new(move |d| (d.0 == k).then(|| d.2 * d.3))),
                    (format!("(A1:A{{n}}={k})*(C1:C{{n}}*D1:D{{n}})*-3"), Box::new(move |d| (d.0 == k).then(|| d.2 * d.3 * -3.0))),
                    (format!("(A1:A{{n}}={k})*(B1:B{{n}}>=7)*(B1:B{{n}}<30)*C1:C{{n}}"), Box::new(move |d| (d.0 == k && d.1 >= 7.0 && d.1 < 30.0).then(|| d.2))),
                    (format!("(A1:A{{n}}={k})*(B1:B{{n}}<>9)*C1:C{{n}}*D1:D{{n}}*0.3"), Box::new(move |d| (d.0 == k && d.1 != 9.0).then(|| d.2 * d.3 * 0.3))),
                    (format!("(A1:A{{n}}={k})*0.1"), Box::new(move |d| (d.0 == k).then(|| 0.1))),
                ];
                v
            })
            .collect();
        for last in [rows, rows + 777] {
            let shared = SharedCalcCaches::default();
            let mut calc = Calc::new(&wb);
            calc.shared = Some(&shared);
            for (src, row_value) in &cases {
                let mut want = 0.0;
                for d in &data {
                    want += row_value(d).unwrap_or(0.0);
                }
                // Blank rows equal 0 in a comparison.
                if src.contains("=0)*0.1") {
                    for _ in rows..last {
                        want += 0.1;
                    }
                }
                let src = format!("SUMPRODUCT({})", src.replace("{n}", &last.to_string()));
                let node = parse(&src).unwrap();
                for _ in 0..2 {
                    assert_eq!(show(&from_fvalue(&calc.eval_node(&node, 0))), show(&Value::Number(want)), "{round} {src}");
                }
                assert_eq!(show(&from_fvalue(&Calc::new(&wb).eval_node(&node, 0))), show(&Value::Number(want)), "{round} {src}");
            }
        }
    }
}
