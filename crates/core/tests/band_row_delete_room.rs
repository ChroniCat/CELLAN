//! 列带批量删除的协作补丁：各成员重放结果一致、可撤销重做、内容已变时拒绝，
//! 以及宿主影子状态与真实工作簿同步。
use std::sync::Arc;

use sheetcore::band_delete::BandRowIntervals;
use sheetcore::layout::HiddenIndices;
use sheetcore::model::{Cell, CellRef, Sheet, Value, Workbook};
use sheetcore::notes::Note;
use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::PivotTableModel;
use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use sheetcore::room_tx::{DeleteBandRowsPatch, RoomTxPatch};
use sheetcore::sort_filter::Filter;
use sheetcore::style::CellStyle;
use sheetcore::sync::{BaselineBook, CellShiftPhase, Op, Peer, StructuralBatch, ValueWire};
use sheetcore::tx::{TxIntent, TxPatch, WorkbookTx};

type Rect = (u32, u32, u32, u32);
/// 首尾两行都不在删除之列，删除后区域引用可以按行映射原样恢复。
const ROWS: u32 = 601;

fn num(v: f64) -> Cell {
    Cell { value: Value::Number(v), formula: None }
}

fn text(v: &str) -> Cell {
    Cell { value: Value::Text(v.into()), formula: None }
}

fn formula(f: String) -> Cell {
    Cell { value: Value::Empty, formula: Some(f.into()) }
}

fn note(r: u32, c: u32, text: &str) -> Note {
    Note { r, c, text: text.into(), author: String::new() }
}

/// 一张筛选中的台账：A–D 列参与删除，F 列是表外备注，另一张表引用台账并放着透视表。
fn ledger() -> (Workbook, Vec<Rect>) {
    let mut wb = Workbook::new_blank();
    let mut report = Sheet::new("Report");
    let name = wb.sheets[0].name.clone();
    let bold = wb.styles.intern(CellStyle { bold: true, ..Default::default() });
    let sh = &mut wb.sheets[0];
    for (c, h) in ["组", "数量", "单价", "金额"].iter().enumerate() {
        sh.set(0, c as u32, text(h));
    }
    for r in 1..=ROWS {
        sh.set(r, 0, text(if r % 3 == 0 { "删" } else { "留" }));
        sh.set(r, 1, num(f64::from(r) / 4.0));
        sh.set(r, 2, num(f64::from(r % 17)));
        sh.set(r, 3, formula(format!("=B{0}*C{0}", r + 1)));
        sh.set(r, 5, text(&format!("表外{r}")));
        if r % 5 == 0 {
            sh.set_style(r, 3, bold);
        }
        if r % 4 == 0 {
            report.set(r, 0, formula(format!("={name}!D{}", r + 1)));
        }
    }
    sh.set(ROWS + 2, 3, formula(format!("=SUM(D2:D{})", ROWS + 1)));
    for r in [3u32, 4, 300, 301] {
        sh.notes.insert(CellRef::new(r, 1), note(r, 1, &format!("批注{r}")));
    }
    sh.merges.push((ROWS + 4, 0, ROWS + 5, 1));
    sh.filter = Some(Filter {
        range: (0, 0, ROWS, 3),
        allows: std::iter::once((0, std::iter::once("删".to_string()).collect())).collect(),
        criteria: Default::default(),
        date_groups: Default::default(),
        color_filters: Default::default(),
        multi_color_filters: Default::default(),
        top_filters: Default::default(),
        dynamic_filters: Default::default(),
    });
    let hidden = (1..=ROWS).filter(|r| r % 3 != 0).map(|r| (r, r));
    sh.hidden_rows = HiddenIndices::from_intervals(hidden);
    let identity = sh.identity;
    wb.sheets.push(report);
    wb.names.push(("Amounts".into(), None, format!("{name}!$D$2:$D${}", ROWS + 1)));
    let spec = PivotSpec2 {
        source: (0, 0, ROWS, 3),
        rows: vec![AxisField::plain(0)],
        cols: Vec::new(),
        values: vec![ValueField {
            col: 3,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: Vec::new(),
        layout: PivotLayout::default(),
    };
    let mut p = PivotTableModel::new("Pivot1".into(), name, Some(identity), 1, (2, 4), spec);
    p.rect = (2, 4, 5, 5);
    wb.pivots.push(p);
    let visible = (1..=ROWS).filter(|r| r % 3 == 0).map(|r| (r, 0, r, 3)).collect();
    (wb, visible)
}

fn snapshot(wb: &Workbook) -> Vec<String> {
    let mut out = Vec::new();
    for sheet in &wb.sheets {
        for (key, cell, _) in sheet.iter_with_styles() {
            let style = wb.styles.get(sheet.style_of(key.row, key.col));
            let cell = cell.map(|c| c.to_cell());
            out.push(format!("{} {key:?} {cell:?} {style:?}", sheet.name));
        }
        let mut notes: Vec<_> =
            sheet.notes.iter().map(|(k, n)| format!("{k:?} {} {} {}", n.r, n.c, n.text)).collect();
        notes.sort();
        out.extend(notes);
        let merges: Vec<Rect> = sheet.merges.iter().copied().collect();
        out.push(format!("{merges:?} {:?}", sheet.filter.as_ref().map(|f| f.range)));
        out.push(format!("{:?}", sheet.hidden_rows.intervals()));
    }
    out.push(format!("{:?}", wb.names));
    let pivots = wb.pivots.iter().map(|p| (p.spec.source, p.rect, p.anchor));
    out.push(format!("{:?}", pivots.collect::<Vec<_>>()));
    out
}

fn assert_same(left: &Workbook, right: &[String]) {
    let left = snapshot(left);
    for (a, b) in left.iter().zip(right) {
        assert_eq!(a, b);
    }
    assert_eq!(left.len(), right.len());
}

/// 经过线上编码再还原的补丁，和各成员实际收到的一致。
fn prepare(wb: &Workbook, rects: &[Rect]) -> DeleteBandRowsPatch {
    let bands = BandRowIntervals::from_rects(rects);
    let patch = DeleteBandRowsPatch::prepare(wb, 0, bands, "").unwrap();
    let room = RoomTxPatch::from(patch.clone());
    let wire = serde_json::to_vec(&room).unwrap();
    assert_eq!(serde_json::from_slice::<RoomTxPatch>(&wire).unwrap(), room);
    // 本地历史使用不带标签的编码，不能被其他补丁类型抢先认领。
    let wire = serde_json::to_vec(&TxPatch::from(patch.clone())).unwrap();
    assert_eq!(serde_json::from_slice::<TxPatch>(&wire).unwrap(), TxPatch::from(patch.clone()));
    patch
}

#[test]
fn room_patch_replays_the_offline_delete_with_undo_and_redo() {
    let (wb, visible) = ledger();
    let before = snapshot(&wb);
    let mut offline = wb.clone();
    let bands = BandRowIntervals::from_rects(&visible);
    WorkbookTx::execute(&mut offline, TxIntent::from_delete_band_row_intervals(0, bands), (0, 0, 0))
        .unwrap();
    let after = snapshot(&offline);

    let patch = prepare(&wb, &visible);
    assert!(patch.is_reversible());
    // 只带被删的格和确实还原不了的引用，不随搬动的格数增长。
    let deleted = visible.len() * 4;
    let undo = patch.undo.as_deref().unwrap();
    assert!(undo.restored_cells.len() <= deleted + ROWS as usize / 12 + 1, "{}", undo.restored_cells.len());
    assert!(undo.hidden_rows.is_none() && undo.names.is_none() && undo.filter.is_none());
    assert!(undo.pivots.is_none());

    let mut member = wb.clone();
    for _ in 0..2 {
        assert!(patch.apply(&mut member, true));
        assert_same(&member, &after);
        assert!(!patch.matches(&member, true));
        assert!(patch.apply(&mut member, false));
        assert_same(&member, &before);
    }
}

#[test]
fn room_patch_undo_restores_objects_removed_with_the_rows() {
    let (mut wb, _) = ledger();
    // 标题行一并删除会取消筛选，整个报表区删除会移除透视表，合并区域也在删除范围内。
    wb.sheets[0].merges.push((7, 0, 8, 1));
    wb.pivots[0].target_sheet = 0;
    wb.pivots[0].rect = (20, 0, 22, 1);
    wb.pivots[0].anchor = (20, 0);
    let before = snapshot(&wb);
    let patch = prepare(&wb, &[(0, 0, 0, 3), (7, 0, 8, 3), (20, 0, 22, 3), (ROWS - 1, 0, ROWS, 3)]);
    assert!(patch.apply(&mut wb, true));
    assert!(wb.sheets[0].filter.is_none());
    assert!(wb.pivots.is_empty());
    assert_eq!(wb.sheets[0].merges.len(), 1);
    assert!(patch.apply(&mut wb, false));
    assert_same(&wb, &before);
}

#[test]
fn room_patch_rejects_content_changed_by_another_member() {
    let (wb, visible) = ledger();
    let patch = prepare(&wb, &visible);

    let mut edited = wb.clone();
    edited.sheets[0].set(6, 1, num(9999.0));
    assert!(patch.canonical_forward(&edited).is_none());
    assert!(patch.check_conflicts(&edited, true).is_ok());

    // 留下来的行被改过不妨碍删除，新内容随行上移。
    let mut moved = wb.clone();
    moved.sheets[0].set(7, 1, num(777.0));
    let canonical = patch.canonical_forward(&moved).unwrap();
    assert!(canonical.apply(&mut moved, true));
    assert_eq!(moved.sheets[0].value(5, 1), Value::Number(777.0));

    // 引用已断开的公式被改写后，撤销会覆盖新公式，必须拒绝。
    let mut done = wb.clone();
    assert!(patch.apply(&mut done, true));
    let (si, r, c) = patch.formula_guard_coords(false)[0];
    done.sheets[si].set(r, c, formula("=1+1".into()));
    let kept = snapshot(&done);
    assert!(!patch.apply(&mut done, false));
    assert_same(&done, &kept);

    // 撤销后又改过被恢复的格，重做同样拒绝。
    let mut redo = wb.clone();
    assert!(patch.apply(&mut redo, true) && patch.apply(&mut redo, false));
    redo.sheets[0].set(3, 1, num(-1.0));
    assert!(!patch.matches(&redo, true));

    // 表名变化说明结构已变。
    let mut renamed = wb.clone();
    renamed.sheets[1].name = "Other".into();
    assert!(!patch.can_install(&renamed));
    assert!(!patch.apply_committed(&mut renamed, true));
}

#[test]
fn room_patch_undo_is_refused_when_it_would_cut_new_objects() {
    let (wb, visible) = ledger();
    let patch = prepare(&wb, &visible);
    let mut done = wb.clone();
    assert!(patch.apply(&mut done, true));
    // 第 3 行原来在合并区域中间，插回空行会把它切开。
    done.sheets[0].merges.push((1, 0, 3, 1));
    assert!(patch.check_conflicts(&done, false).unwrap_err().contains("合并"));
    done.sheets[0].merges.pop();
    done.sheets[0].set(sheetcore::sync::MAX_ROWS - 1, 0, num(1.0));
    assert!(patch.check_conflicts(&done, false).unwrap_err().contains("边界"));
}

#[test]
fn room_patch_validates_untrusted_wire_bands() {
    let (wb, visible) = ledger();
    let good = prepare(&wb, &visible);
    let broken: [Vec<BandRowIntervals>; 7] = [
        vec![],
        vec![BandRowIntervals { cols: (0, 3), rows: vec![] }],
        vec![BandRowIntervals { cols: (3, 0), rows: vec![(1, 1)] }],
        vec![BandRowIntervals { cols: (0, 3), rows: vec![(5, 4)] }],
        vec![BandRowIntervals { cols: (0, 3), rows: vec![(5, 5), (3, 3)] }],
        vec![BandRowIntervals { cols: (0, 3), rows: vec![(1, sheetcore::sync::MAX_ROWS)] }],
        vec![
            BandRowIntervals { cols: (0, 3), rows: vec![(1, 1)] },
            BandRowIntervals { cols: (2, 4), rows: vec![(1, 1)] },
        ],
    ];
    for bands in broken {
        let patch = DeleteBandRowsPatch { bands: bands.clone(), ..good.clone() };
        assert!(!patch.wire_valid(), "{bands:?}");
        assert!(!patch.matches(&wb, true));
    }
    assert!(good.wire_valid());
    assert!(!DeleteBandRowsPatch { sheet: 7, ..good }.wire_valid());
}

/// 超过撤销上限时不把内容塞进网络包，删除照常执行，撤销明确拒绝。
#[test]
fn room_patch_without_room_for_undo_still_deletes() {
    let mut wb = Workbook::new_blank();
    let rows = 30_000u32;
    for r in 0..rows {
        for c in 0..14 {
            wb.sheets[0].set(r, c, num(f64::from(r)));
        }
    }
    let rects: Vec<Rect> = (0..rows).filter(|r| r % 2 == 1).map(|r| (r, 0, r, 13)).collect();
    let patch = prepare(&wb, &rects);
    assert!(!patch.is_reversible());
    assert!(serde_json::to_vec(&patch).unwrap().len() < 400_000);
    assert!(patch.apply(&mut wb, true));
    assert_eq!(wb.sheets[0].value(rows / 2 - 1, 0), Value::Number(f64::from(rows - 2)));
    assert_eq!(wb.sheets[0].value(rows / 2, 0), Value::Empty);
    assert!(patch.check_conflicts(&wb, false).unwrap_err().contains("不支持撤销"));
    assert!(!patch.apply_committed(&mut wb, false));
}

/// 主持人用基准快照加增量向新成员补发内容，两者都必须跟着列带移动。
#[test]
fn room_shadow_state_follows_the_workbook_through_delete_and_undo() {
    let (wb, visible) = ledger();
    let names: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
    let mut base = BaselineBook::from_workbook(1, &wb);
    // 排队中的整行操作要先落定，列带位移才能接着执行。
    let insert = sheetcore::structural::Structural::InsertRows { at: ROWS + 3, n: 2 };
    base.shift_structural(0, &insert);
    let mut live = wb.clone();
    sheetcore::structural::apply_structural_wb(&mut live, 0, &insert);

    let mut peer = Peer::new(2);
    let op = |row: u32, col: u32, f: Option<String>| Op {
        site: 2,
        sheet: 0,
        row,
        col,
        ts: 10,
        value: ValueWire::Number(1.0),
        formula: f.map(Arc::from),
    };
    peer.apply(op(3, 0, None));
    peer.apply(op(7, 0, None));
    peer.apply(op(7, 5, None));
    peer.apply(op(700, 8, Some(format!("=SUM(D2:D{})+D8+F8", ROWS + 1))));

    let bands = BandRowIntervals::from_rects(&visible);
    let patch = DeleteBandRowsPatch::prepare(&live, 0, bands.clone(), "").unwrap();
    for forward in [true, false] {
        let batch = patch.structural_batch(forward);
        base.shift_structural_batch(0, &batch);
        peer.shift_structural_batch_for_source(&names, 0, &batch, false);
        assert!(patch.apply(&mut live, forward));
        base.apply_restored_cells_batch(&patch.style_palette, patch.restored_cells(forward));
        for (si, sheet) in live.sheets.iter().enumerate() {
            let mut cells = 0usize;
            base.for_each_sheet_cell_try(si, |r, c, cell| {
                cells += 1;
                assert_eq!(cell.formula, sheet.get(r, c).unwrap().formula, "{si} {r} {c}");
                assert!(cell.formula.is_some() || cell.value == sheet.value(r, c), "{si} {r} {c}");
                true
            });
            assert_eq!(cells, sheet.len());
            for (k, sid) in sheet.styles.iter_rect((0, 0, ROWS + 10, 10)) {
                let style = base.cell_style(si, k.row, k.col);
                assert_eq!(style.as_ref(), Some(live.styles.get(sid)), "{si} {k:?}");
            }
        }
        if forward {
            assert!(peer.cells.get(&(0, 3, 0)).is_none(), "第 4 行已删除");
            assert_eq!(peer.cells.get(&(0, 5, 0)).unwrap().row, 5);
            assert_eq!(peer.cells.get(&(0, 7, 5)).unwrap().row, 7, "列带以外不动");
            let total = peer.cells.get(&(0, 700, 8)).unwrap();
            assert_eq!(total.formula.as_deref(), Some("=SUM(D2:D402)+D6+F8"));
        } else {
            assert_eq!(peer.cells.get(&(0, 7, 0)).unwrap().row, 7);
            let total = peer.cells.get(&(0, 700, 8)).unwrap();
            assert_eq!(total.formula.as_deref(), Some("=SUM(D2:D602)+D8+F8"));
        }
    }
    let restored = patch.cell_ops(2, 100, CellShiftPhase::Undo);
    assert_eq!(restored.len(), patch.cell_op_count_for_phase(false));
    assert!(patch.cell_ops(2, 100, CellShiftPhase::Redo).is_empty());

    let batch = StructuralBatch::from_band_rows(&bands, true);
    assert_eq!(batch.map_merge_rect((4, 0, 5, 1)), Some((3, 0, 4, 1)));
    assert_eq!(batch.map_merge_rect((4, 5, 5, 6)), Some((4, 5, 5, 6)));
}

/// 10 万行 × 20 列、33,333 段。`--ignored --nocapture` 单独实测补丁各阶段。
#[test]
#[ignore]
fn measure_room_patch_for_100k_rows() {
    for deleted_every in [3u32, 12] {
        let rows = 100_000u32;
        let mut wb = Workbook::new_blank();
        for r in 1..=rows {
            for c in 0..17u32 {
                wb.sheets[0].set(r, c, num(f64::from((r + c) % 1009)));
            }
            for c in 17..20u32 {
                wb.sheets[0].set(r, c, formula(format!("=A{0}*B{0}+{c}", r + 1)));
            }
        }
        let rects: Vec<Rect> =
            (1..=rows).filter(|r| r % deleted_every == 0).map(|r| (r, 0, r, 19)).collect();
        let mut base = BaselineBook::from_workbook(1, &wb);
        let clock = std::time::Instant::now();
        let bands = BandRowIntervals::from_rects(&rects);
        let patch = DeleteBandRowsPatch::prepare(&wb, 0, bands, "").unwrap();
        println!("{} 段 prepare {:?} 可撤销 {}", rects.len(), clock.elapsed(), patch.is_reversible());
        let clock = std::time::Instant::now();
        let wire = serde_json::to_vec(&patch).unwrap();
        println!("  encode {:?} {} KiB", clock.elapsed(), wire.len() / 1024);
        let clock = std::time::Instant::now();
        assert!(patch.matches(&wb, true));
        println!("  matches {:?}", clock.elapsed());
        let clock = std::time::Instant::now();
        assert!(patch.apply_committed(&mut wb, true));
        println!("  apply {:?}", clock.elapsed());
        let clock = std::time::Instant::now();
        base.shift_structural_batch(0, &patch.structural_batch(true));
        println!("  baseline {:?}", clock.elapsed());
        if patch.is_reversible() {
            let clock = std::time::Instant::now();
            assert!(patch.apply(&mut wb, false));
            println!("  undo {:?}", clock.elapsed());
        }
    }
}
