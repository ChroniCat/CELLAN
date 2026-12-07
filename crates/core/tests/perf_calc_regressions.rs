use sheetcore::cf::{
    self, CfBlock, CfKind, CfRule, CfSheet, CfStats, Dxf, RuleIndex, compute_stats,
    parse_cf_blocks, parse_dxfs, xml_has_cf_ext,
};
use sheetcore::formula::{
    self, Calc, FValue, RuleFormulas, deps::{Deps, OpenRecalc}, eval_cell, recalc_all_force,
    recalc_dirty, set_formula,
};
use sheetcore::structural::{Structural, apply_structural_wb};
use sheetcore::undo::{Action, CellDelta, UndoStack, snapshot_structure};
use sheetcore::xlinks::{ExternalBook, ExternalCache};
use sheetcore::{Cell, CellRef, Sheet, Value, Workbook};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

fn num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

fn txt(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

#[test]
fn sparse_filter_and_sumproduct_match_naive_across_edges() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    // Populate only 4 rows across a 300,001-row sparse range (F=5, G=6, H=7, I=8, B=1).
    sh.set(0, 5, num(10.0));
    sh.set(0, 6, txt("ok"));
    sh.set(0, 7, num(100.0));
    sh.set(0, 8, txt("r1"));

    sh.set(5, 5, num(-3.0));
    sh.set(5, 6, txt("ok"));
    sh.set(5, 7, num(50.0));
    sh.set(5, 8, txt("r6"));

    sh.set(299_999, 5, num(25.0));
    sh.set(299_999, 6, txt("no"));
    sh.set(299_999, 7, num(200.0));
    sh.set(299_999, 8, txt("r300000"));

    sh.set(300_000, 5, num(7.0));
    sh.set(300_000, 6, txt("ok"));
    sh.set(300_000, 7, num(300.0));
    sh.set(300_000, 8, txt("r300001"));

    sh.set(299_997, 1, txt("row_299998"));
    sh.set(299_998, 1, txt("row_299999"));
    sh.set(299_999, 1, txt("row_300000"));

    let mut calc = Calc::new(&wb);
    let f_gt0 = calc.eval_node(&formula::parse("FILTER(F1:I300001, F1:F300001>0)").unwrap(), 0);
    assert!(
        calc.range_reads() < 100,
        "sparse FILTER should read only occupied/matched cells, got {}",
        calc.range_reads()
    );
    match f_gt0 {
        FValue::Array(arr) => {
            assert_eq!((arr.rows, arr.cols), (3, 4));
            assert_eq!(arr.get(0, 0), FValue::number(10.0));
            assert_eq!(arr.get(1, 0), FValue::number(25.0));
            assert_eq!(arr.get(2, 0), FValue::number(7.0));
            assert_eq!(arr.get(2, 3), FValue::Text("r300001".into()));
        }
        other => panic!("expected 3x4 array, got {other:?}"),
    }

    // Compound sparse AND predicate: (F>0)*(G="ok") -> rows 0 and 300000.
    let f_and = calc.eval_node(
        &formula::parse(r#"FILTER(F1:I300001, (F1:F300001>0)*(G1:G300001="ok"))"#).unwrap(),
        0,
    );
    match f_and {
        FValue::Array(arr) => {
            assert_eq!((arr.rows, arr.cols), (2, 4));
            assert_eq!(arr.get(0, 2), FValue::number(100.0));
            assert_eq!(arr.get(1, 2), FValue::number(300.0));
        }
        other => panic!("expected 2x4 array, got {other:?}"),
    }

    // Empty match fallback.
    let f_none = calc.eval_node(
        &formula::parse(r#"FILTER(F1:I300001, F1:F300001>999999, "NONE")"#).unwrap(),
        0,
    );
    assert_eq!(f_none, FValue::Text("NONE".into()));

    // ROW() sparse filter without 300k array materialization.
    let before_reads = calc.range_reads();
    let f_row = calc.eval_node(
        &formula::parse("ROWS(FILTER(B1:B300000, ROW(B1:B300000)=299999))").unwrap(),
        0,
    );
    assert_eq!(f_row, FValue::number(1.0));
    assert!(calc.range_reads() - before_reads <= 4);

    let f_row_band = calc.eval_node(
        &formula::parse("FILTER(B1:B300000, (ROW(B1:B300000)>=299998)*(ROW(B1:B300000)<=300000))")
            .unwrap(),
        0,
    );
    match f_row_band {
        FValue::Array(arr) => {
            assert_eq!((arr.rows, arr.cols), (3, 1));
            assert_eq!(arr.get(0, 0), FValue::Text("row_299998".into()));
            assert_eq!(arr.get(1, 0), FValue::Text("row_299999".into()));
            assert_eq!(arr.get(2, 0), FValue::Text("row_300000".into()));
        }
        other => panic!("expected 3x1 array, got {other:?}"),
    }

    // Sparse SUMPRODUCT (single-arg, empty-true =0, and 2-arg computed).
    let before_reads = calc.range_reads();
    assert_eq!(
        calc.eval_node(&formula::parse("SUMPRODUCT(--(F1:F300001>0))").unwrap(), 0),
        FValue::number(3.0)
    );
    assert_eq!(
        calc.eval_node(&formula::parse("SUMPRODUCT(--(F1:F300001=0))").unwrap(), 0),
        FValue::number(300_001.0 - 4.0)
    );
    assert_eq!(
        calc.eval_node(
            &formula::parse("SUMPRODUCT(--(F1:F300001>0), H1:H300001)").unwrap(),
            0
        ),
        FValue::number(600.0)
    );
    assert!(calc.range_reads() - before_reads < 100);
    drop(calc);

    // Error propagation & row-order error precedence on sparse ranges.
    wb.sheet_mut(0).set(
        1,
        5,
        Cell {
            value: Value::Error(formula::ErrKind::Div0),
            formula: None,
        },
    );
    {
        let mut calc_err = Calc::new(&wb);
        assert_eq!(
            calc_err.eval_node(&formula::parse("FILTER(F1:I300001, F1:F300001>0)").unwrap(), 0),
            FValue::Error(formula::ErrKind::Div0)
        );
        assert_eq!(
            calc_err.eval_node(&formula::parse("SUMPRODUCT(--(F1:F300001>0))").unwrap(), 0),
            FValue::Error(formula::ErrKind::Div0)
        );
    }
    // Row 0 has F1=10 (valid), row 1 has #DIV/0!, row 2 is empty (1/0 -> #DIV/0!).
    // Putting #NAME? at row 1 must win over row 2's default #DIV/0!.
    wb.sheet_mut(0).set(
        1,
        5,
        Cell {
            value: Value::Error(formula::ErrKind::Name),
            formula: None,
        },
    );
    let mut calc_prec = Calc::new(&wb);
    assert_eq!(
        calc_prec.eval_node(&formula::parse("SUMPRODUCT(1/F1:F300001)").unwrap(), 0),
        FValue::Error(formula::ErrKind::Name)
    );
}

#[test]
fn recalc_pass0_local_spill_convergence_matches_fresh_second_pass() {
    let mut wb = Workbook::new_blank();
    // 500 unrelated scalar formulas to exercise the `< 50% affected` local convergence path.
    for r in 0..500u32 {
        wb.sheet_mut(0).set(r, 10, num((r + 1) as f64));
        set_formula(wb.sheet_mut(0), r, 11, &format!("=K{}*2", r + 1), FValue::Empty);
    }
    // 3-hop dynamic array spill chain:
    // A1 spills A1:A3 = {1,2,3} -> B1 = SUM(A2:A3) = 5 -> C1 = SEQUENCE(B1) -> D1 = SUM(C2:C5) = 14
    set_formula(wb.sheet_mut(0), 0, 0, "=SEQUENCE(3)", FValue::Empty);
    set_formula(wb.sheet_mut(0), 0, 1, "=SUM(A2:A3)", FValue::Empty);
    set_formula(wb.sheet_mut(0), 0, 2, "=SEQUENCE(B1)", FValue::Empty);
    set_formula(wb.sheet_mut(0), 0, 3, "=SUM(C2:C5)", FValue::Empty);
    // Dynamic INDIRECT reader of a hop-2 spill tail + dependent scalar formula.
    wb.sheet_mut(0).set(0, 4, txt("C4"));
    set_formula(wb.sheet_mut(0), 0, 5, "=INDIRECT(E1)", FValue::Empty);
    set_formula(wb.sheet_mut(0), 0, 6, "=F1*10", FValue::Empty);
    // Static obstruction causing #SPILL! on H1.
    set_formula(wb.sheet_mut(0), 0, 7, "=SEQUENCE(3)", FValue::Empty);
    wb.sheet_mut(0).set(1, 7, txt("blocker"));

    recalc_all_force(&mut wb);
    let snapshot_pass0 = wb.clone();
    // A second full recalc must be a fixed point (no cell value changes!).
    recalc_all_force(&mut wb);

    assert_eq!(snapshot_pass0.sheet(0).value(0, 1), Value::Number(5.0));
    assert_eq!(snapshot_pass0.sheet(0).value(0, 3), Value::Number(14.0));
    assert_eq!(snapshot_pass0.sheet(0).value(0, 5), Value::Number(4.0));
    assert_eq!(snapshot_pass0.sheet(0).value(0, 6), Value::Number(40.0));
    assert_eq!(
        snapshot_pass0.sheet(0).value(0, 7),
        Value::Error(formula::ErrKind::Spill)
    );
    for (k, cell) in snapshot_pass0.sheet(0).iter() {
        assert_eq!(
            wb.sheet(0).value(k.row, k.col),
            cell.value,
            "mismatch after second full pass at ({},{})",
            k.row,
            k.col
        );
    }
}

#[test]
fn structural_undo_offline_and_collab_and_bulk_cow_range_clear() {
    let mut wb = Workbook::new_blank();
    for r in 0..6_000u32 {
        wb.sheet_mut(0).set(r, 0, num(r as f64));
        wb.sheet_mut(0).set(r, 1, txt(if r % 2 == 0 { "even" } else { "odd" }));
        wb.sheet_mut(0).set(r, 2, num((r * 3) as f64));
    }
    set_formula(wb.sheet_mut(0), 2, 3, "=A3+C3", FValue::Number(8.0));
    set_formula(wb.sheet_mut(0), 100, 3, "=A101+C101", FValue::Number(400.0));
    let original = wb.clone();

    // 1. Offline structural undo/redo (`site == 0`, > 4096 cells -> fast bitmask cleared + capped touched).
    let op = Structural::InsertRows { at: 5, n: 1 };
    let before = snapshot_structure(&wb, 0, &op);
    apply_structural_wb(&mut wb, 0, &op);
    let after = before.capture_after(&wb);
    let mut offline = UndoStack::new();
    offline.push_structure("插入行", before, after, (0, 5, 0));

    let u = offline.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert!(u.structural);
    assert!(u.touched.len() <= 2_001);
    assert!(u.touched_count() >= 2_001);
    // Last shifted row 6000 must be recorded in `cleared` for delta-save fidelity.
    assert!(wb.sheet(0).cleared.contains(&CellRef::new(6_000, 0)));
    assert_eq!(wb.sheet(0).len(), original.sheet(0).len());
    for r in [0, 4, 5, 100, 5_999] {
        assert_eq!(wb.sheet(0).get(r, 0), original.sheet(0).get(r, 0));
        assert_eq!(wb.sheet(0).get(r, 1), original.sheet(0).get(r, 1));
    }
    assert_eq!(wb.sheet(0).get(100, 3), original.sheet(0).get(100, 3));

    let r_ev = offline.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert!(r_ev.structural);
    assert_eq!(wb.sheet(0).value(5, 0), Value::Empty);
    assert_eq!(wb.sheet(0).value(6, 0), Value::Number(5.0));
    assert_eq!(wb.sheet(0).value(6_000, 0), Value::Number(5_999.0));

    // Undoing again after an unrelated input edit must be rejected by CellHistory::matches.
    wb.sheet_mut(0).set(5_000, 0, num(-1.0));
    assert!(offline.undo_workbook(&mut wb, |_, _, _, _| true).is_none());

    // 2. Collab structural undo (`site != 0`) must still report full `touched`.
    let mut wb_collab = original.clone();
    let before_c = snapshot_structure(&wb_collab, 0, &op);
    apply_structural_wb(&mut wb_collab, 0, &op);
    let after_c = before_c.capture_after(&wb_collab);
    let mut collab = UndoStack::new();
    collab.set_site(2);
    collab.push_structure("插入行", before_c, after_c, (0, 5, 0));
    let u_c = collab.undo_workbook(&mut wb_collab, |_, _, _, _| true).unwrap();
    assert!(
        u_c.touched.len() > 10_000,
        "collab structural undo must preserve full touched list, got {}",
        u_c.touched.len()
    );

    // 3. Bulk CowBatch `RangeClear` via `Action` (> COW_BATCH_THRESHOLD) with 1 peer conflict.
    let mut wb_clear = original.clone();
    let mut deltas = Vec::with_capacity(6_000);
    for r in 0..2_000u32 {
        for c in 0..3u32 {
            let before_cell = wb_clear.sheet(0).get(r, c).unwrap().into_owned();
            deltas.push(CellDelta {
                sheet: 0,
                row: r,
                col: c,
                before: before_cell,
                after: Cell::default(),
                before_style: 0,
                after_style: 0,
                dynamic: None,
            });
            wb_clear.sheet_mut(0).remove(r, c);
        }
    }
    let mut clear_stack = UndoStack::new();
    clear_stack.push(Action {
        label: "清空区域".into(),
        deltas,
        focus: (0, 0, 0),
        snap_before: None,
        snap_after: None,
        by_site: 0,
        shapes: None,
        pictures: None,
        merges: None,
        refresh_sizes: None,
    });
    // Simulate a peer edit on (10, 1) before undo.
    wb_clear.sheet_mut(0).set(10, 1, txt("peer"));
    let u_cl = clear_stack
        .undo(&mut wb_clear.sheets, |_, _, _, _| true)
        .unwrap();
    assert_eq!(u_cl.skipped, 1);
    assert_eq!(u_cl.touched.len(), 5_999);
    assert_eq!(wb_clear.sheet(0).value(10, 1), Value::Text("peer".into()));
    assert_eq!(wb_clear.sheet(0).value(0, 0), Value::Number(0.0));
    assert_eq!(wb_clear.sheet(0).value(1_999, 2), Value::Number(5_997.0));

    let r_cl = clear_stack
        .redo(&mut wb_clear.sheets, |_, _, _, _| true)
        .unwrap();
    assert_eq!(r_cl.skipped, 0);
    assert_eq!(r_cl.touched.len(), 5_999);
    assert_eq!(wb_clear.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(wb_clear.sheet(0).value(10, 1), Value::Text("peer".into()));
    assert!(wb_clear.sheet(0).cleared.contains(&CellRef::new(0, 0)));
}

#[test]
fn deps_cached_baseline_with_links_indirect_and_isolated_cse_arrays() {
    // 1. Cached baseline with external link + INDIRECT stays Reuse & supports_structural.
    let mut wb = Workbook::new_blank();
    let mut cache = BTreeMap::new();
    cache.insert((0, 0, 0), Value::Number(42.0));
    wb.links.push(ExternalBook {
        index: 1,
        part: "xl/externalLinks/externalLink1.xml".into(),
        target: "ext.xlsx".into(),
        abs: None,
        sheets: vec!["Sheet1".into()],
        defined_names: Vec::new(),
        cache: ExternalCache::from_map(cache),
        refreshed: false,
    });
    wb.sheet_mut(0).set(0, 0, num(10.0));
    wb.sheet_mut(0).set(1, 0, num(20.0));
    set_formula(wb.sheet_mut(0), 0, 1, "=SUM(A1:A2)", FValue::number(30.0));
    set_formula(wb.sheet_mut(0), 1, 1, "=[1]Sheet1!A1+A1", FValue::number(52.0));
    set_formula(wb.sheet_mut(0), 2, 1, r#"=INDIRECT("A1")"#, FValue::number(10.0));

    let (deps_open, plan) = Deps::build_for_cached_open(&wb, Vec::new());
    assert_eq!(plan, OpenRecalc::Reuse);
    assert!(deps_open.supports_structural(&wb));

    let deps = Deps::build_with_cached_baseline(&wb, true);
    assert!(deps.supports_structural(&wb));

    // 2. Unrelated sheet with legacy CSE array allows structural recalc on Sheet 0,
    //    while safely returning None when editing the CSE sheet itself.
    wb.sheets.push(Sheet::new("CseSheet"));
    set_formula(wb.sheet_mut(1), 0, 0, "=SEQUENCE(2)", FValue::number(1.0));
    wb.sheet_mut(1).set(1, 0, num(2.0));
    wb.sheet_mut(1).arrays.push((CellRef::new(0, 0), (0, 0, 1, 0)));
    let deps_cse = Deps::build_with_cached_baseline(&wb, true);
    assert!(deps_cse.supports_structural(&wb));

    let op0 = Structural::InsertRows { at: 0, n: 1 };
    let mut wb0 = wb.clone();
    apply_structural_wb(&mut wb0, 0, &op0);
    let next0 = deps_cse.recalc_structural(&mut wb0, 0, &op0, &AtomicBool::new(false));
    assert!(
        next0.is_some(),
        "structural edit on non-CSE sheet should use incremental recalc"
    );

    let mut wb1 = wb.clone();
    apply_structural_wb(&mut wb1, 1, &op0);
    let next1 = deps_cse.recalc_structural(&mut wb1, 1, &op0, &AtomicBool::new(false));
    assert!(
        next1.is_none(),
        "structural edit on sheet containing legacy CSE arrays must fall back"
    );
}

#[test]
fn cf_x_prefixed_xml_dxfs_rule_formulas_and_cached_calc() {
    let sheet_xml = r#"<x:worksheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
        <x:conditionalFormatting sqref="A1:B5">
            <x:cfRule type="expression" dxfId="0" priority="1">
                <x:formula>$A1="PASS"</x:formula>
            </x:cfRule>
            <x:cfRule type="cellIs" operator="greaterThan" dxfId="1" priority="2">
                <x:formula>10</x:formula>
            </x:cfRule>
        </x:conditionalFormatting>
    </x:worksheet>"#;
    assert!(!xml_has_cf_ext(sheet_xml));
    let blocks = parse_cf_blocks(sheet_xml);
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].rules.len(), 2);
    assert!(matches!(
        &blocks[0].rules[0].kind,
        CfKind::Expr { formula, dxf: 0 } if formula == r#"$A1="PASS""#
    ));

    let sheet_with_ext = format!(
        "{sheet_xml}<x:extLst><x14:conditionalFormattings><x14:conditionalFormatting><x14:cfRule type=\"dataBar\" priority=\"1\"/></x14:conditionalFormatting></x14:conditionalFormattings></x:extLst>"
    );
    assert!(xml_has_cf_ext(&sheet_with_ext));
    let blocks_ext = parse_cf_blocks(&sheet_with_ext);
    assert_eq!(blocks_ext.len(), 1);
    assert_eq!(blocks_ext[0].rules.len(), 2);

    let styles_xml = r#"<x:styleSheet xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
        <x:dxfs count="1">
            <x:dxf>
                <x:font><x:name val="Arial"/><x:b/><x:color rgb="FF112233"/></x:font>
                <x:fill><x:patternFill><x:bgColor rgb="FFE0F0E0"/></x:patternFill></x:fill>
                <x:border><x:left style="thin"><x:color rgb="FF445566"/></x:left></x:border>
            </x:dxf>
        </x:dxfs>
    </x:styleSheet>"#;
    let dxfs = parse_dxfs(styles_xml);
    assert_eq!(dxfs.len(), 1);
    assert_eq!(dxfs[0].font.as_deref(), Some("Arial"));
    assert!(dxfs[0].bold);
    assert_eq!(dxfs[0].color, Some([0x11, 0x22, 0x33]));
    assert_eq!(dxfs[0].fill, Some([0xe0, 0xf0, 0xe0]));
    assert_eq!(
        dxfs[0].border.as_ref().unwrap().sides[0],
        Some(("thin".into(), [0x44, 0x55, 0x66]))
    );

    // RuleFormulas AST caching parity vs text shift_formula + parse.
    let mut rf = RuleFormulas::default();
    for src in [
        r#"$H5="PASS""#,
        r#"ISNUMBER(SEARCH("REVIEW",$H5))"#,
        "Sheet1!$A1>0",
        "SUM(A:A)>0",
    ] {
        for (dr, dc) in [(0, 0), (5, 0), (12, 3)] {
            let fast = rf.shifted(src, dr, dc).unwrap();
            let ref_node = formula::parse(&cf::shift_formula(src, dr, dc)).unwrap();
            assert_eq!(fast, ref_node, "mismatch for {src} shifted ({dr},{dc})");
        }
    }

    // Calc::new_cached reads formula caches without recomputing referenced formula cells.
    let mut wb = Workbook::new_blank();
    set_formula(wb.sheet_mut(0), 0, 7, "=1/0", FValue::Text("PASS".into()));
    let node = rf.shifted(r#"$H1="PASS""#, 0, 0).unwrap();
    wb.sheet_mut(0).cf = CfSheet {
        blocks: vec![CfBlock {
            ranges: vec![(0, 0, 0, 3)],
            rules: vec![CfRule {
                kind: CfKind::Expr {
                    formula: r#"$H1="PASS""#.into(),
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        }],
        dxfs: vec![Dxf {
            fill: Some([10, 20, 30]),
            ..Default::default()
        }],
        unknown_ext: false,
        dxf_unsupported: false,
    };
    let mut cached_calc = Calc::new_cached(&wb);
    assert_eq!(cached_calc.eval_node_at(&node, 0, (0, 0)), FValue::Bool(true));

    // Confirm CF overlay works seamlessly with RuleIndex + RuleFormulas + Calc::new_cached.
    let mut stats = CfStats::default();
    compute_stats(&wb.sheet(0).cf, wb.sheet(0), &mut stats);
    let idx = RuleIndex::new(&wb.sheet(0).cf);
    let rr = idx.row(&wb.sheet(0).cf, 0);
    let ov = rr.overlay_at_with_eval(&stats, wb.sheet(0), 2, |f, dr, dc| {
        let n = rf.shifted(f, dr, dc).ok()?;
        Some(formula::from_fvalue(&cached_calc.eval_node_at(&n, 0, (0, 2))))
    });
    assert_eq!(ov.fill, Some([10, 20, 30]));
}

#[test]
fn self_column_vlookup_dirty_recalc_matches_full() {
    let mut wb = Workbook::new_blank();
    // Base lookup rows 0..10 in B:C.
    for r in 0..10u32 {
        wb.sheet_mut(0).set(r, 1, txt(&format!("K{r}")));
        wb.sheet_mut(0).set(r, 2, num((r + 1) as f64 * 100.0));
    }
    // 250 self-column VLOOKUP formulas in column C referencing B:C.
    for r in 10..260u32 {
        let key_idx = r % 10;
        wb.sheet_mut(0).set(r, 1, txt(&format!("K{key_idx}")));
        set_formula(
            wb.sheet_mut(0),
            r,
            2,
            &format!("=VLOOKUP(B{}, B:C, 2, FALSE)", r + 1),
            FValue::Empty,
        );
    }
    recalc_all_force(&mut wb);
    let deps = Deps::build_after_recalc(&wb);

    // Edit C1 (K0 value) from 100 -> 999 and verify dirty recalc matches full recalc.
    wb.sheet_mut(0).set(0, 2, num(999.0));
    let mut oracle = wb.clone();
    recalc_all_force(&mut oracle);

    let evaluated = recalc_dirty(&mut wb, &deps, &[(0, 0, 2)]);
    assert!(evaluated >= 250);
    for r in 10..260u32 {
        assert_eq!(
            wb.sheet(0).value(r, 2),
            oracle.sheet(0).value(r, 2),
            "mismatch at row {r}"
        );
    }
    assert_eq!(eval_cell(&wb, 0, 10, 2), FValue::number(999.0));
}
