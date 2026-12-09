//! Regression tests for Issue 01:
//! Workbook-scoped Defined Names (`scope == None`) with sheetless cell/area references
//! use 3D references through the same-sheet SUPBOOK and its unscoped XTI.
//! NAME must never contain PtgRefN/PtgAreaN (MS-XLS §2.5.198.21).
//! Sheet-scoped Defined Names (`scope == Some(i)`) MUST keep emitting 3D tokens bound to sheet `i`.

use sheetcore::{
    Cell, Sheet, Value, Workbook, cfb, formula,
    xls_formula::{DecodedExternSheet, parse_externsheet, parse_name_record},
    xls_write, xlsx,
};
use std::path::Path;

fn num(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn fml(s: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(s.into()),
    }
}

struct RawNameRecord {
    name: String,
    itab: u16,
    rgce: Vec<u8>,
    rgcb: Vec<u8>,
}

fn read_globals_names_and_externs(path: &Path) -> (Vec<RawNameRecord>, Vec<DecodedExternSheet>) {
    let stream = cfb::read_workbook_stream_file(path).expect("read /Workbook stream");
    let mut names = Vec::new();
    let mut externs = Vec::new();
    let mut p = 0usize;
    while p + 4 <= stream.len() {
        let typ = u16::from_le_bytes([stream[p], stream[p + 1]]);
        let len = u16::from_le_bytes([stream[p + 2], stream[p + 3]]) as usize;
        let body_start = p + 4;
        let body_end = body_start + len;
        assert!(body_end <= stream.len(), "truncated BIFF8 record 0x{typ:04X}");
        let body = &stream[body_start..body_end];
        if typ == 0x000A {
            break; // EOF of Workbook Globals
        }
        if typ == 0x0017 {
            parse_externsheet(body, &mut externs);
        } else if typ == 0x0018 {
            if let Some(dn) = parse_name_record(body) {
                let cch = usize::from(body[3]);
                let cce = u16::from_le_bytes([body[4], body[5]]) as usize;
                let wide = (body[14] & 1) != 0;
                let rgce_start = 15 + cch * if wide { 2 } else { 1 };
                let rgce = body[rgce_start..rgce_start + cce].to_vec();
                let rgcb = body[rgce_start + cce..].to_vec();
                names.push(RawNameRecord {
                    name: dn.name,
                    itab: dn.scope_sheet,
                    rgce,
                    rgcb,
                });
            }
        }
        p = body_end;
    }
    (names, externs)
}

#[test]
fn workbook_scoped_sheetless_ref_and_area_recalc_across_sheets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("issue01_workbook_scope.xls");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "First".into();
    wb.sheets[0].set(0, 0, num(100.0)); // A1
    wb.sheets[0].set(1, 0, num(50.0)); // A2
    wb.sheets[0].set(0, 2, num(2.0)); // C1
    wb.sheets[0].set(1, 2, num(3.0)); // C2
    wb.sheets[0].set(0, 1, fml("=TotalBase*2")); // B1 -> 200
    wb.sheets[0].set(1, 1, fml("=TotalArea")); // B2 -> 150
    wb.sheets[0].set(2, 1, fml("=TotalValExpr")); // B3 -> 300
    wb.sheets[0].set(3, 1, fml("=TotalProd")); // B4 -> 100*2 + 50*3 = 350
    wb.sheets[0].set(4, 1, fml("=SUM(TotalBareArea)")); // B5 -> 150

    let mut second = Sheet::new("Second");
    second.set(0, 0, num(300.0)); // A1
    second.set(1, 0, num(70.0)); // A2
    second.set(0, 2, num(4.0)); // C1
    second.set(1, 2, num(5.0)); // C2
    second.set(0, 1, fml("=TotalBase*2")); // B1 -> 600
    second.set(1, 1, fml("=TotalArea")); // B2 -> 370
    second.set(2, 1, fml("=TotalValExpr")); // B3 -> 900
    second.set(3, 1, fml("=TotalProd")); // B4 -> 300*4 + 70*5 = 1550
    second.set(4, 1, fml("=SUM(TotalBareArea)")); // B5 -> 370
    wb.sheets.push(second);

    wb.names.push(("TotalBase".into(), None, "$A$1".into()));
    wb.names.push(("TotalArea".into(), None, "SUM($A$1:$A$2)".into()));
    wb.names.push(("TotalValExpr".into(), None, "$A$1*3".into()));
    wb.names
        .push(("TotalProd".into(), None, "SUMPRODUCT($A$1:$A$2,$C$1:$C$2)".into()));
    wb.names.push(("TotalBareArea".into(), None, "$A$1:$A$2".into()));

    assert!(
        xls_write::compatibility_warnings(&wb).is_empty(),
        "valid workbook-scoped sheetless names must not emit false warnings: {:?}",
        xls_write::compatibility_warnings(&wb)
    );

    formula::recalc_all(&mut wb);
    assert_eq!(wb.sheets[0].value(0, 1), Value::Number(200.0));
    assert_eq!(wb.sheets[1].value(0, 1), Value::Number(600.0));
    assert_eq!(wb.sheets[0].value(1, 1), Value::Number(150.0));
    assert_eq!(wb.sheets[1].value(1, 1), Value::Number(370.0));
    assert_eq!(wb.sheets[0].value(2, 1), Value::Number(300.0));
    assert_eq!(wb.sheets[1].value(2, 1), Value::Number(900.0));
    assert_eq!(wb.sheets[0].value(3, 1), Value::Number(350.0));
    assert_eq!(wb.sheets[1].value(3, 1), Value::Number(1550.0));
    assert_eq!(wb.sheets[0].value(4, 1), Value::Number(150.0));
    assert_eq!(wb.sheets[1].value(4, 1), Value::Number(370.0));

    xls_write::write(&path, &wb).expect("write .xls");

    // All five names share one same-sheet XTI, regardless of token class.
    let (raw_names, raw_externs) = read_globals_names_and_externs(&path);
    assert_eq!(raw_externs, [DecodedExternSheet {
        supbook: 1, first_sheet: -2, last_sheet: -2,
    }]);
    let by_name = |n: &str| -> &RawNameRecord {
        raw_names
            .iter()
            .find(|r| r.name == n)
            .unwrap_or_else(|| panic!("missing NAME record {n}"))
    };

    let tb = by_name("TotalBase");
    assert_eq!(tb.itab, 0);
    assert_eq!(tb.rgce, vec![0x3A, 0, 0, 0x00, 0x00, 0x00, 0x00], "TotalBase must emit PtgRef3dR (0x3A)");

    let ta = by_name("TotalArea");
    assert_eq!(ta.itab, 0);
    assert_eq!(ta.rgce[0], 0x3B, "TotalArea must emit PtgArea3dR (0x3B)");

    let tv = by_name("TotalValExpr");
    assert_eq!(tv.itab, 0);
    assert_eq!(tv.rgce[0], 0x5A, "TotalValExpr must emit PtgRef3dV (0x5A)");

    let tp = by_name("TotalProd");
    assert_eq!(tp.itab, 0);
    assert_eq!(tp.rgce[0], 0x7B, "TotalProd arg0 must emit PtgArea3dA (0x7B)");
    assert_eq!(tp.rgce[11], 0x7B, "TotalProd arg1 must emit PtgArea3dA (0x7B)");

    let tba = by_name("TotalBareArea");
    assert_eq!(tba.itab, 0);
    assert_eq!(tba.rgce[0], 0x3B, "TotalBareArea must emit PtgArea3dR (0x3B)");

    // 2. Reopen via xlsx::load_diag, verify same-sheet SUPBOOK is not flagged as an external/add-in
    //    reference, wb.names stays sheetless, and recalc_all preserves cross-sheet values
    let (mut loaded, diag) = xlsx::load_diag(&path).expect("reload .xls");
    assert!(
        !diag.problems.iter().any(|p| {
            p.what == "原生部件未完整建模"
                || p.detail.contains("外部")
                || p.detail.contains("加载项")
        }),
        "workbook-scoped sheetless NAME (.xls with same-sheet SUPBOOK) must not be flagged as an external/add-in link: {:?}",
        diag.problems
    );
    assert_eq!(
        loaded.names,
        vec![
            ("TotalBase".into(), None, "$A$1".into()),
            ("TotalArea".into(), None, "SUM($A$1:$A$2)".into()),
            ("TotalValExpr".into(), None, "$A$1*3".into()),
            ("TotalProd".into(), None, "SUMPRODUCT($A$1:$A$2,$C$1:$C$2)".into()),
            ("TotalBareArea".into(), None, "$A$1:$A$2".into()),
        ]
    );

    formula::recalc_all(&mut loaded);
    assert_eq!(loaded.sheets[0].value(0, 1), Value::Number(200.0));
    assert_eq!(loaded.sheets[1].value(0, 1), Value::Number(600.0));
    assert_eq!(loaded.sheets[0].value(1, 1), Value::Number(150.0));
    assert_eq!(loaded.sheets[1].value(1, 1), Value::Number(370.0));
    assert_eq!(loaded.sheets[0].value(2, 1), Value::Number(300.0));
    assert_eq!(loaded.sheets[1].value(2, 1), Value::Number(900.0));
    assert_eq!(loaded.sheets[0].value(3, 1), Value::Number(350.0));
    assert_eq!(loaded.sheets[1].value(3, 1), Value::Number(1550.0));
    assert_eq!(loaded.sheets[0].value(4, 1), Value::Number(150.0));
    assert_eq!(loaded.sheets[1].value(4, 1), Value::Number(370.0));

    // Mutate inputs on both sheets so recalc genuinely recomputes rather than reusing cached values
    loaded.sheets[0].set(0, 0, num(110.0));
    loaded.sheets[1].set(0, 0, num(500.0));
    formula::recalc_all(&mut loaded);
    assert_eq!(loaded.sheets[0].value(0, 1), Value::Number(220.0));
    assert_eq!(loaded.sheets[1].value(0, 1), Value::Number(1000.0));
    assert_eq!(loaded.sheets[0].value(1, 1), Value::Number(160.0));
    assert_eq!(loaded.sheets[1].value(1, 1), Value::Number(570.0));
    assert_eq!(loaded.sheets[0].value(2, 1), Value::Number(330.0));
    assert_eq!(loaded.sheets[1].value(2, 1), Value::Number(1500.0));
    assert_eq!(loaded.sheets[0].value(3, 1), Value::Number(370.0));
    assert_eq!(loaded.sheets[1].value(3, 1), Value::Number(2350.0));
    assert_eq!(loaded.sheets[0].value(4, 1), Value::Number(160.0));
    assert_eq!(loaded.sheets[1].value(4, 1), Value::Number(570.0));

    // 3. Second save/reload cycle remains identical
    let path2 = dir.path().join("issue01_workbook_scope_round2.xls");
    xls_write::write(&path2, &loaded).expect("second write .xls");
    let mut loaded2 = xlsx::load(&path2).expect("second reload .xls");
    assert_eq!(loaded2.names[0], ("TotalBase".into(), None, "$A$1".into()));
    formula::recalc_all(&mut loaded2);
    assert_eq!(loaded2.sheets[0].value(0, 1), Value::Number(220.0));
    assert_eq!(loaded2.sheets[1].value(0, 1), Value::Number(1000.0));
}

#[test]
fn workbook_scoped_relative_and_mixed_refs_keep_their_values_at_any_caller() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("issue01_relative_refs.xls");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "First".into();
    wb.sheets[0].set(0, 0, num(10.0)); // A1
    wb.sheets[0].set(1, 0, num(20.0)); // A2
    wb.sheets[0].set(0, 1, num(30.0)); // B1
    wb.sheets[0].set(1, 1, num(40.0)); // B2
    wb.sheets[0].set(2, 1, num(50.0)); // B3
    wb.sheets[0].set(4, 0, fml("=RelCell"));
    wb.sheets[0].set(4, 1, fml("=RelOffset"));
    wb.sheets[0].set(4, 2, fml("=MixedRowRel"));
    wb.sheets[0].set(4, 3, fml("=MixedColRel"));
    wb.sheets[0].set(4, 4, fml("=SUM(RelArea)"));
    wb.sheets[0].set(4, 5, fml("=RelAreaSum"));

    let mut second = Sheet::new("Second");
    second.set(0, 0, num(100.0)); // A1
    second.set(1, 0, num(200.0)); // A2
    second.set(0, 1, num(300.0)); // B1
    second.set(1, 1, num(400.0)); // B2
    second.set(2, 1, num(500.0)); // B3
    second.set(4, 0, fml("=RelCell"));
    second.set(4, 1, fml("=RelOffset"));
    second.set(4, 2, fml("=MixedRowRel"));
    second.set(4, 3, fml("=MixedColRel"));
    second.set(4, 4, fml("=SUM(RelArea)"));
    second.set(4, 5, fml("=RelAreaSum"));
    wb.sheets.push(second);

    wb.names.push(("RelCell".into(), None, "A1".into()));
    wb.names.push(("RelOffset".into(), None, "B3".into()));
    wb.names.push(("MixedRowRel".into(), None, "$A2".into()));
    wb.names.push(("MixedColRel".into(), None, "B$1".into()));
    wb.names.push(("RelArea".into(), None, "A1:B2".into()));
    wb.names.push(("RelAreaSum".into(), None, "SUM(A1:A2)".into()));

    formula::recalc_all(&mut wb);
    xls_write::write(&path, &wb).expect("write relative refs .xls");

    let (raw_names, raw_externs) = read_globals_names_and_externs(&path);
    assert_eq!(raw_externs, [DecodedExternSheet {
        supbook: 1, first_sheet: -2, last_sheet: -2,
    }]);
    let find = |n: &str| raw_names.iter().find(|r| r.name == n).unwrap();
    // Excel treats relative NAME bits as offsets from each calling cell.
    // The exported coordinates are anchored, but the sheet is still dynamic.
    assert_eq!(find("RelCell").rgce, vec![0x3A, 0, 0, 0x00, 0x00, 0x00, 0x00]);
    assert_eq!(find("RelOffset").rgce, vec![0x3A, 0, 0, 0x02, 0x00, 0x01, 0x00]);
    assert_eq!(find("MixedRowRel").rgce, vec![0x3A, 0, 0, 0x01, 0x00, 0x00, 0x00]);
    assert_eq!(find("MixedColRel").rgce, vec![0x3A, 0, 0, 0x00, 0x00, 0x01, 0x00]);
    assert_eq!(
        find("RelArea").rgce,
        vec![0x3B, 0, 0, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00]
    );
    assert_eq!(find("RelAreaSum").rgce[0], 0x3B);

    let mut loaded = xlsx::load(&path).expect("reload relative refs .xls");
    assert_eq!(
        loaded.names,
        vec![
            ("RelCell".into(), None, "$A$1".into()),
            ("RelOffset".into(), None, "$B$3".into()),
            ("MixedRowRel".into(), None, "$A$2".into()),
            ("MixedColRel".into(), None, "$B$1".into()),
            ("RelArea".into(), None, "$A$1:$B$2".into()),
            ("RelAreaSum".into(), None, "SUM($A$1:$A$2)".into()),
        ]
    );

    formula::recalc_all(&mut loaded);
    assert_eq!(loaded.sheets[0].value(4, 0), Value::Number(10.0));
    assert_eq!(loaded.sheets[0].value(4, 1), Value::Number(50.0));
    assert_eq!(loaded.sheets[0].value(4, 2), Value::Number(20.0));
    assert_eq!(loaded.sheets[0].value(4, 3), Value::Number(30.0));
    assert_eq!(loaded.sheets[0].value(4, 4), Value::Number(100.0));
    assert_eq!(loaded.sheets[0].value(4, 5), Value::Number(30.0));

    assert_eq!(loaded.sheets[1].value(4, 0), Value::Number(100.0));
    assert_eq!(loaded.sheets[1].value(4, 1), Value::Number(500.0));
    assert_eq!(loaded.sheets[1].value(4, 2), Value::Number(200.0));
    assert_eq!(loaded.sheets[1].value(4, 3), Value::Number(300.0));
    assert_eq!(loaded.sheets[1].value(4, 4), Value::Number(1000.0));
    assert_eq!(loaded.sheets[1].value(4, 5), Value::Number(300.0));
}

#[test]
fn sheet_scoped_name_keeps_3d_ref_bound_to_owning_sheet_alongside_workbook_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("issue01_mixed_scopes.xls");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "First".into();
    wb.sheets[0].set(0, 0, num(10.0)); // A1
    wb.sheets[0].set(1, 0, num(20.0)); // A2
    wb.sheets[0].set(0, 1, fml("=GlobalBase"));
    wb.sheets[0].set(1, 1, fml("=ExplicitSecond"));
    wb.sheets[0].set(2, 1, fml("=Rate"));

    let mut second = Sheet::new("Second");
    second.set(0, 0, num(70.0)); // A1
    second.set(1, 0, num(80.0)); // A2
    second.set(0, 1, fml("=GlobalBase"));
    second.set(1, 1, fml("=LocalBase"));
    second.set(2, 1, fml("=SUM(LocalArea)"));
    second.set(3, 1, fml("=GlobalDoubleRate"));
    wb.sheets.push(second);

    // Order deliberately places Sheet-0-scoped Rate BEFORE workbook-scoped Rate!
    wb.names.push(("Rate".into(), Some(0), "99".into())); // idx 1
    wb.names.push(("Rate".into(), None, "10".into())); // idx 2
    wb.names.push(("GlobalDoubleRate".into(), None, "Rate*2".into())); // idx 3 -> must reference idx 2!
    wb.names.push(("GlobalBase".into(), None, "$A$1".into())); // idx 4 -> PtgRef3dR
    wb.names.push(("ExplicitSecond".into(), None, "Second!$A$1".into())); // idx 5 -> PtgRef3dR(Second)
    wb.names.push(("LocalBase".into(), Some(1), "$A$1".into())); // idx 6 -> PtgRef3dR(Second)
    wb.names.push(("LocalArea".into(), Some(1), "$A$1:$A$2".into())); // idx 7 -> PtgArea3dR(Second)

    formula::recalc_all(&mut wb);
    xls_write::write(&path, &wb).expect("write mixed scopes .xls");

    let (raw_names, raw_externs) = read_globals_names_and_externs(&path);
    let find = |n: &str, itab: u16| {
        raw_names
            .iter()
            .find(|r| r.name == n && r.itab == itab)
            .unwrap_or_else(|| panic!("missing NAME {n} (itab={itab})"))
    };

    let global = &find("GlobalBase", 0).rgce;
    assert_eq!(global[0], 0x3A);
    let global_xti = raw_externs[u16::from_le_bytes([global[1], global[2]]) as usize];
    assert_eq!((global_xti.supbook, global_xti.first_sheet, global_xti.last_sheet), (1, -2, -2));

    // GlobalDoubleRate points PtgNameV (0x43) to idx=2 (workbook Rate), never idx=1 (First!Rate)
    let gdr = find("GlobalDoubleRate", 0);
    assert_eq!(gdr.rgce[0], 0x43);
    assert_eq!(u16::from_le_bytes([gdr.rgce[1], gdr.rgce[2]]), 2);

    // Sheet-scoped LocalBase & LocalArea keep 3D tokens bound to Sheet 1 (Second)
    let lb = find("LocalBase", 2);
    assert_eq!(lb.rgce[0], 0x3A);
    let lb_ixti = u16::from_le_bytes([lb.rgce[1], lb.rgce[2]]) as usize;
    assert_eq!((raw_externs[lb_ixti].first_sheet, raw_externs[lb_ixti].last_sheet), (1, 1));

    let la = find("LocalArea", 2);
    assert_eq!(la.rgce[0], 0x3B);
    let la_ixti = u16::from_le_bytes([la.rgce[1], la.rgce[2]]) as usize;
    assert_eq!((raw_externs[la_ixti].first_sheet, raw_externs[la_ixti].last_sheet), (1, 1));

    // Explicitly sheet-qualified workbook-scoped name keeps 3D token bound to Sheet 1 (Second)
    let es = find("ExplicitSecond", 0);
    assert_eq!(es.rgce[0], 0x3A);
    let es_ixti = u16::from_le_bytes([es.rgce[1], es.rgce[2]]) as usize;
    assert_eq!((raw_externs[es_ixti].first_sheet, raw_externs[es_ixti].last_sheet), (1, 1));

    // Reopen and recalculate
    let mut loaded = xlsx::load(&path).expect("reload mixed scopes .xls");
    formula::recalc_all(&mut loaded);
    assert_eq!(loaded.sheets[0].value(0, 1), Value::Number(10.0)); // GlobalBase on First
    assert_eq!(loaded.sheets[0].value(1, 1), Value::Number(70.0)); // ExplicitSecond on First
    assert_eq!(loaded.sheets[0].value(2, 1), Value::Number(99.0)); // First's local Rate
    assert_eq!(loaded.sheets[1].value(0, 1), Value::Number(70.0)); // GlobalBase on Second
    assert_eq!(loaded.sheets[1].value(1, 1), Value::Number(70.0)); // LocalBase on Second
    assert_eq!(loaded.sheets[1].value(2, 1), Value::Number(150.0)); // SUM(LocalArea) on Second
    assert_eq!(loaded.sheets[1].value(3, 1), Value::Number(20.0)); // GlobalDoubleRate on Second
}

#[test]
fn defined_name_array_constant_roundtrip_preserves_rgcb() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("issue01_name_array.xls");

    let mut wb = Workbook::new_blank();
    wb.names.push(("ConstArr".into(), None, "{1,2;3,4}".into()));
    wb.names.push(("ConstArrSum".into(), None, "SUM({10,20;30,40})".into()));
    wb.sheets[0].set(0, 0, fml("=SUM(ConstArr)"));
    wb.sheets[0].set(1, 0, fml("=ConstArrSum"));

    assert!(xls_write::compatibility_warnings(&wb).is_empty());
    formula::recalc_all(&mut wb);
    xls_write::write(&path, &wb).expect("write array constant name .xls");

    let (raw_names, _) = read_globals_names_and_externs(&path);
    assert!(!raw_names[0].rgcb.is_empty(), "NAME array constant must persist rgcb");

    let mut loaded = xlsx::load(&path).expect("reload array constant name .xls");
    assert_eq!(loaded.names[0], ("ConstArr".into(), None, "{1,2;3,4}".into()));
    assert_eq!(loaded.names[1], ("ConstArrSum".into(), None, "SUM({10,20;30,40})".into()));
    formula::recalc_all(&mut loaded);
    assert_eq!(loaded.sheets[0].value(0, 0), Value::Number(10.0));
    assert_eq!(loaded.sheets[0].value(1, 0), Value::Number(100.0));
}

#[test]
fn compatibility_warnings_flags_unencodable_and_unparseable_defined_names() {
    let dir = tempfile::tempdir().unwrap();

    // Baseline valid workbook has no warnings
    let mut clean = Workbook::new_blank();
    clean.sheets[0].name = "First".into();
    clean.sheets.push(Sheet::new("Second"));
    clean.names.push(("TotalBase".into(), None, "$A$1".into()));
    clean.names.push(("LocalArea".into(), Some(1), "$B$2:$B$3".into()));
    assert!(
        xls_write::compatibility_warnings(&clean).is_empty(),
        "valid defined names must not warn: {:?}",
        xls_write::compatibility_warnings(&clean)
    );

    // 1. ScopedName (unsupported in BIFF8 writer)
    let mut wb_scoped = clean.clone();
    wb_scoped.names.push(("CrossLocal".into(), None, "Second!LocalArea".into()));
    let warns = xls_write::compatibility_warnings(&wb_scoped);
    assert!(
        warns.iter().any(|w| w.contains("定义名称") && w.contains("CrossLocal")),
        "expected compatibility warning for ScopedName, got: {warns:?}"
    );
    assert!(
        xls_write::write(&dir.path().join("scoped.xls"), &wb_scoped).is_err(),
        "ScopedName must fail xls_write"
    );

    // 2. Unparseable syntax (previously silently skipped at xls_write.rs:1813 with zero warning)
    let mut wb_broken = clean.clone();
    wb_broken.names.push(("BrokenSyntax".into(), None, "=1+(".into()));
    let warns = xls_write::compatibility_warnings(&wb_broken);
    assert!(
        warns.iter().any(|w| w.contains("定义名称") && w.contains("BrokenSyntax")),
        "expected compatibility warning for unparseable name, got: {warns:?}"
    );

    // 3. Spill ref / out-of-bounds ref
    let mut wb_spill = clean.clone();
    wb_spill.names.push(("SpillName".into(), None, "=A1#".into()));
    wb_spill.names.push(("OobName".into(), None, "=$A$70000".into()));
    let warns = xls_write::compatibility_warnings(&wb_spill);
    assert!(
        warns
            .iter()
            .any(|w| w.contains("定义名称") && w.contains("SpillName") && w.contains("OobName")),
        "expected compatibility warning for SpillName & OobName, got: {warns:?}"
    );

    // 4. Workbook-scoped name referencing sheet-local-only name
    let mut wb_local_ref = clean.clone();
    wb_local_ref.names.push(("GlobalRefLocal".into(), None, "SUM(LocalArea)".into()));
    let warns = xls_write::compatibility_warnings(&wb_local_ref);
    assert!(
        warns.iter().any(|w| w.contains("定义名称") && w.contains("GlobalRefLocal")),
        "expected warning for workbook name referencing sheet-local-only name, got: {warns:?}"
    );
    assert!(
        xls_write::write(&dir.path().join("local_ref.xls"), &wb_local_ref).is_err(),
        "workbook name referencing sheet-local-only name must not silently bind to one sheet"
    );

    // 5. Invalid sheet scope index
    let mut wb_bad_scope = clean.clone();
    wb_bad_scope.names.push(("GhostScope".into(), Some(9), "$A$1".into()));
    let warns = xls_write::compatibility_warnings(&wb_bad_scope);
    assert!(
        warns.iter().any(|w| w.contains("定义名称") && w.contains("GhostScope")),
        "expected warning for out-of-bounds sheet scope, got: {warns:?}"
    );
    assert!(
        xls_write::write(&dir.path().join("bad_scope.xls"), &wb_bad_scope).is_err(),
        "out-of-bounds sheet scope must fail xls_write"
    );
}
