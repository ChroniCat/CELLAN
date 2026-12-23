//! 按列带批量删除单元格（下方上移）：与逐段 `CellShift` 的结果对照、透视表与筛选的处理、
//! 撤销重做、文件往返，以及大数据量耗时。
use sheetcore::band_delete::BandRowIntervals;
use sheetcore::cells::Shift;
use sheetcore::layout::HiddenIndices;
use sheetcore::model::{Cell, CellRef, Sheet, Value, Workbook};
use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::PivotTableModel;
use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use sheetcore::sort_filter::Filter;
use sheetcore::structural::{CellShift, CellShiftConflict};
use sheetcore::style::CellStyle;
use sheetcore::tx::{TxError, TxIntent, WorkbookTx};
use sheetcore::undo::UndoStack;

type Rect = (u32, u32, u32, u32);

fn num(v: f64) -> Cell {
    Cell { value: Value::Number(v), formula: None }
}

fn text(v: &str) -> Cell {
    Cell { value: Value::Text(v.into()), formula: None }
}

fn formula(f: String) -> Cell {
    Cell { value: Value::Empty, formula: Some(f.into()) }
}

fn autofilter(range: Rect) -> Filter {
    Filter {
        range,
        allows: Default::default(),
        criteria: Default::default(),
        date_groups: Default::default(),
        color_filters: Default::default(),
        multi_color_filters: Default::default(),
        top_filters: Default::default(),
        dynamic_filters: Default::default(),
    }
}

fn pivot(wb: &Workbook, source: Rect, target: usize, rect: Rect) -> PivotTableModel {
    let spec = PivotSpec2 {
        source,
        rows: vec![AxisField::plain(source.1)],
        cols: Vec::new(),
        values: vec![ValueField {
            col: source.1 + 1,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: Vec::new(),
        layout: PivotLayout::default(),
    };
    let sheet = &wb.sheets[0];
    let mut p = PivotTableModel::new(
        "Pivot1".into(),
        sheet.name.clone(),
        Some(sheet.identity),
        target,
        (rect.0, rect.1),
        spec,
    );
    p.rect = rect;
    p
}

fn delete(wb: &mut Workbook, rects: &[Rect]) -> Result<UndoStack, TxError> {
    let intent = TxIntent::from_delete_band_row_intervals(0, BandRowIntervals::from_rects(rects));
    let commit = WorkbookTx::execute(wb, intent, (0, 0, 0))?;
    let mut undo = UndoStack::default();
    undo.push_tx(commit);
    Ok(undo)
}

fn column(sheet: &Sheet, col: u32, rows: std::ops::Range<u32>) -> Vec<Value> {
    rows.map(|r| sheet.value(r, col)).collect()
}

/// 全部可见内容的文本快照，用来比较两本工作簿或同一本的前后状态。
fn snapshot(wb: &Workbook) -> Vec<String> {
    let mut out = Vec::new();
    for sheet in &wb.sheets {
        for (key, cell, _) in sheet.iter_with_styles() {
            let cell = cell.map(|c| c.to_cell());
            let style = wb.styles.get(sheet.style_of(key.row, key.col));
            out.push(format!("{} {key:?} {cell:?} {style:?}", sheet.name));
        }
        let mut notes: Vec<_> = sheet
            .notes
            .iter()
            .map(|(k, n)| format!("{k:?} {} {} {}", n.r, n.c, n.text))
            .collect();
        notes.sort();
        out.extend(notes);
        let mut merges: Vec<Rect> = sheet.merges.iter().copied().collect();
        merges.sort_unstable();
        out.push(format!("{merges:?} {:?} {:?}", sheet.cf.blocks, sheet.dv));
        out.push(format!("{:?} {:?}", sheet.filter.as_ref().map(|f| f.range), sheet.hidden_rows));
    }
    out.push(format!("{:?}", wb.names));
    out.push(format!(
        "{:?}",
        wb.pivots.iter().map(|p| (p.spec.source, p.rect, p.anchor)).collect::<Vec<_>>()
    ));
    out
}

/// 各类引用、两种公式存储、分段样式都有，且跨多个 256 行分页。
fn mixed_workbook() -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("Report"));
    let name = wb.sheets[0].name.clone();
    let bold = wb.styles.intern(CellStyle { bold: true, ..Default::default() });
    let italic = wb.styles.intern(CellStyle { italic: true, ..Default::default() });
    for r in 0..900u32 {
        let n = r + 1;
        let sh = &mut wb.sheets[0];
        sh.set(r, 0, num(f64::from(r)));
        sh.set(r, 1, text(&format!("t{}", r % 37)));
        if r % 5 != 0 {
            sh.set(r, 2, num(f64::from(r) / 4.0));
        }
        sh.set(r, 3, formula(format!("=A{n}*2+$C$3")));
        sh.set(r, 4, formula(format!("=SUM(A{n}:D{})", n + 3)));
        sh.set(r, 6, formula(format!("=A{n}+E{n}")));
        if r % 3 == 0 {
            sh.set_style(r, 1, bold);
        }
        sh.set_style(r, 2, italic);
        if r % 7 == 0 {
            wb.sheets[1].set(r, 0, formula(format!("={name}!A{n}+{name}!G{n}")));
            wb.sheets[1].set(r, 1, formula(format!("=SUM({name}!$A$1:$D${n})")));
        }
    }
    for r in [4u32, 300, 301, 640] {
        let note = sheetcore::notes::Note {
            r,
            c: 1,
            text: format!("note {r}"),
            author: String::new(),
        };
        wb.sheets[0].notes.insert(CellRef::new(r, 1), note);
    }
    wb.sheets[0].merges.push((700, 1, 701, 2));
    wb.names.push(("Block".into(), None, format!("{name}!$A$1:$E$900")));
    wb.names.push(("Partial".into(), None, format!("{name}!$D$10:$G$20")));
    wb
}

#[test]
fn batch_band_delete_matches_sequential_single_shifts() {
    // 单行、跨分页、整页以及相邻区间，两个列带的区间各不相同。
    let mut rects: Vec<Rect> = (0..200).map(|i| (3 + i * 3, 0, 3 + i * 3, 3)).collect();
    rects.extend([(250, 5, 260, 6), (512, 5, 767, 6), (768, 5, 768, 6), (10, 5, 10, 6)]);
    let bands = BandRowIntervals::from_rects(&rects);
    assert_eq!(bands.len(), 2);
    assert_eq!(bands[1].rows, vec![(10, 10), (250, 260), (512, 768)]);

    // 重新打开的工作簿用共享公式存储，和逐格写入的公式走不同的改写路径。
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.xlsx");
    sheetcore::xlsx::save(&path, &mixed_workbook()).unwrap();
    for wb in [mixed_workbook(), sheetcore::xlsx::load(&path).unwrap()] {
        assert_batch_matches_sequential(wb, &rects, &bands);
    }
}

fn assert_batch_matches_sequential(mut batch: Workbook, rects: &[Rect], bands: &[BandRowIntervals]) {
    let mut sequential = batch.clone();
    for band in bands {
        for &(lo, hi) in band.rows.iter().rev() {
            let op = CellShift::new((lo, band.cols.0, hi, band.cols.1), Shift::Vertical, false);
            assert!(op.apply(&mut sequential, 0));
        }
    }
    let before = snapshot(&batch);
    let mut undo = delete(&mut batch, rects).unwrap();
    let after = snapshot(&batch);
    for (a, b) in after.iter().zip(&snapshot(&sequential)) {
        assert_eq!(a, b);
    }
    assert_eq!(after.len(), snapshot(&sequential).len());
    assert_eq!(batch.sheets[0].len(), sequential.sheets[0].len());

    assert!(undo.undo_workbook(&mut batch, |_, _, _, _| true).is_some());
    assert_eq!(snapshot(&batch), before);
    assert!(undo.redo_workbook(&mut batch, |_, _, _, _| true).is_some());
    assert_eq!(snapshot(&batch), after);
}

/// A 列为分组、B 列为数值、C 列为备注。标题在第 1 行，奇数数据行被筛掉。
fn filtered_source(rows: u32) -> (Workbook, Vec<Rect>) {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    for (c, h) in ["组", "金额", "备注"].iter().enumerate() {
        sh.set(0, c as u32, text(h));
    }
    for r in 1..=rows {
        sh.set(r, 0, text(if r % 2 == 0 { "删" } else { "留" }));
        sh.set(r, 1, num(f64::from(r)));
        sh.set(r, 2, text(&format!("行{r}")));
    }
    sh.set(rows + 2, 1, text("表外"));
    let mut filter = autofilter((0, 0, rows, 2));
    filter.allows.insert(0, std::iter::once("删".to_string()).collect());
    sh.filter = Some(filter);
    sh.hidden_rows =
        HiddenIndices::from_intervals((1..=rows).filter(|r| r % 2 == 1).map(|r| (r, r)));
    let visible = (1..=rows).filter(|r| r % 2 == 0).map(|r| (r, 0, r, 2)).collect();
    (wb, visible)
}

#[test]
fn visible_cells_delete_shrinks_filter_and_pivot_source_with_undo_and_reopen() {
    let (mut wb, visible) = filtered_source(600);
    wb.sheets.push(Sheet::new("Pivot"));
    let p = pivot(&wb, (0, 0, 600, 2), 1, (2, 0, 5, 1));
    wb.pivots.push(p);
    let before = snapshot(&wb);

    let mut undo = delete(&mut wb, &visible).unwrap();
    let sh = &wb.sheets[0];
    assert_eq!(sh.value(0, 1), Value::Text("金额".into()));
    let kept: Vec<Value> = (0..300).map(|i| Value::Number(f64::from(i * 2 + 1))).collect();
    assert_eq!(column(sh, 1, 1..301), kept);
    assert_eq!(sh.value(301, 1), Value::Empty);
    assert_eq!(sh.value(302, 1), Value::Text("表外".into()));
    // 剩下的都是未命中条件的行，继续隐藏。腾出的行恢复显示。
    assert_eq!(sh.filter.as_ref().unwrap().range, (0, 0, 300, 2));
    assert_eq!(sh.hidden_rows.intervals(), &[(1, 300)]);
    assert_eq!(wb.pivots[0].spec.source, (0, 0, 300, 2));
    assert_eq!(wb.pivots[0].rect, (2, 0, 5, 1));
    assert!(wb.pivots[0].modified);

    let after = snapshot(&wb);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("visible.xlsx");
    sheetcore::xlsx::save(&path, &wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(column(&reopened.sheets[0], 1, 1..301), kept);
    assert_eq!(reopened.sheets[0].filter.as_ref().unwrap().range, (0, 0, 300, 2));
    assert_eq!(reopened.sheets[0].hidden_rows.intervals(), &[(1, 300)]);
    assert_eq!(reopened.pivots[0].spec.source, (0, 0, 300, 2));

    assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(snapshot(&wb), before);
    assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(snapshot(&wb), after);

    // 重新打开的透视表带原始部件，再删一次也要写回新的数据源。
    let mut wb = reopened;
    wb.sheets[0].hidden_rows.clear();
    delete(&mut wb, &[(1, 0, 100, 2), (151, 0, 200, 2)]).unwrap();
    assert_eq!(wb.pivots[0].spec.source, (0, 0, 150, 2));
    let again = dir.path().join("again.xlsx");
    sheetcore::xlsx::save(&again, &wb).unwrap();
    let reopened = sheetcore::xlsx::load(&again).unwrap();
    assert_eq!(reopened.pivots[0].spec.source, (0, 0, 150, 2));
    assert_eq!(reopened.sheets[0].value(1, 1), Value::Number(201.0));
}

/// `.xls` 的两种保存方式：整本重写要带上收缩后的筛选范围、隐藏行和跨表公式；
/// 原包增量写回同样如此（CELLAN 写出的表没有 `INDEX` 索引），并保留文件里的其他流。
#[test]
fn xls_round_trips_or_refuses_without_touching_the_file() {
    use std::io::Write;
    let (mut seed, visible) = filtered_source(40);
    let name = seed.sheets[0].name.clone();
    seed.sheets.push(Sheet::new("Sum"));
    seed.sheets[1].set(0, 0, formula(format!("=SUM({name}!B2:B41)")));
    sheetcore::formula::recalc_all(&mut seed);
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.xls");
    sheetcore::xls_write::write(&plain, &seed).unwrap();
    let native = dir.path().join("native.xls");
    std::fs::copy(&plain, &native).unwrap();
    {
        // 附带一个需要保留的流，重新打开后才会走原包增量写回。
        let mut file = cfb::open_rw(&native).unwrap();
        file.create_storage("/MsoDataStore").unwrap();
        file.create_stream("/MsoDataStore/Item1").unwrap().write_all(b"keep").unwrap();
        file.flush().unwrap();
    }

    let check = |wb: &Workbook, kept: &[f64]| {
        let sh = &wb.sheets[0];
        let rows = kept.len() as u32;
        let expected: Vec<Value> = kept.iter().copied().map(Value::Number).collect();
        assert_eq!(column(sh, 1, 1..rows + 1), expected);
        assert_eq!(sh.value(rows + 1, 1), Value::Empty);
        assert_eq!(sh.value(rows + 2, 1), Value::Text("表外".into()));
        assert_eq!(sh.filter.as_ref().unwrap().range, (0, 0, rows, 2));
        assert_eq!(sh.hidden_rows.intervals(), &[(1, rows)]);
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(kept.iter().sum()));
        assert_eq!(
            wb.sheets[1].formula_of(0, 0).map(|f| f.to_string()),
            Some(format!("=SUM({name}!B2:B{})", rows + 1))
        );
    };
    let mut kept: Vec<f64> = (0..20).map(|i| f64::from(i * 2 + 1)).collect();
    let mut wb = sheetcore::xlsx::load(&plain).unwrap();
    assert!(wb.biff8_source.is_none());
    delete(&mut wb, &visible).unwrap();
    sheetcore::formula::recalc_all(&mut wb);
    check(&wb, &kept);
    sheetcore::xlsx::save(&plain, &wb).unwrap();
    let mut wb = sheetcore::xlsx::load(&plain).unwrap();
    check(&wb, &kept);
    delete(&mut wb, &[(2, 0, 3, 2), (6, 0, 6, 2)]).unwrap();
    sheetcore::formula::recalc_all(&mut wb);
    kept.remove(5);
    kept.drain(1..3);
    sheetcore::xlsx::save(&plain, &wb).unwrap();
    check(&sheetcore::xlsx::load(&plain).unwrap(), &kept);

    let mut wb = sheetcore::xlsx::load(&native).unwrap();
    assert!(wb.biff8_source.is_some());
    delete(&mut wb, &visible).unwrap();
    sheetcore::formula::recalc_all(&mut wb);
    let kept: Vec<f64> = (0..20).map(|i| f64::from(i * 2 + 1)).collect();
    check(&wb, &kept);
    sheetcore::xlsx::save(&native, &wb).unwrap();
    let mut back = sheetcore::xlsx::load(&native).unwrap();
    sheetcore::formula::recalc_all_force(&mut back);
    check(&back, &kept);
    let mut stream = Vec::new();
    let mut file = cfb::open(&native).unwrap();
    std::io::Read::read_to_end(&mut file.open_stream("/MsoDataStore/Item1").unwrap(), &mut stream).unwrap();
    assert_eq!(stream, b"keep");
}

#[test]
fn partial_width_delete_keeps_source_and_filter_addresses() {
    let (mut wb, _) = filtered_source(20);
    let p = pivot(&wb, (0, 0, 20, 2), 0, (0, 6, 5, 7));
    wb.pivots.push(p);
    let hidden = wb.sheets[0].hidden_rows.clone();
    delete(&mut wb, &[(2, 1, 2, 1), (4, 1, 4, 1)]).unwrap();
    assert_eq!(column(&wb.sheets[0], 1, 1..4), vec![1.0, 3.0, 5.0].into_iter().map(Value::Number).collect::<Vec<_>>());
    assert_eq!(wb.sheets[0].value(4, 2), Value::Text("行4".into()));
    assert_eq!(wb.pivots[0].spec.source, (0, 0, 20, 2));
    assert_eq!(wb.sheets[0].filter.as_ref().unwrap().range, (0, 0, 20, 2));
    assert_eq!(wb.sheets[0].hidden_rows, hidden);

    // 只删部分列的标题会让筛选按钮与列错位，仍然拒绝且不改动任何内容。
    let before = snapshot(&wb);
    assert_eq!(
        delete(&mut wb, &[(0, 1, 0, 1)]).err(),
        Some(TxError::Conflict(CellShiftConflict::AutoFilter))
    );
    assert_eq!(snapshot(&wb), before);
}

#[test]
fn whole_column_source_and_fully_deleted_source_keep_the_pivot() {
    let (mut wb, _) = filtered_source(20);
    let max = sheetcore::sync::MAX_ROWS - 1;
    let whole = pivot(&wb, (0, 0, max, 2), 0, (0, 6, 5, 7));
    let exact = pivot(&wb, (0, 0, 20, 2), 0, (10, 6, 15, 7));
    wb.pivots.extend([whole, exact]);
    delete(&mut wb, &[(0, 0, 20, 2)]).unwrap();
    assert_eq!(wb.pivots.len(), 2);
    assert_eq!(wb.pivots[0].spec.source, (0, 0, max, 2));
    assert_eq!(wb.pivots[1].spec.source, (0, 0, 20, 2));
    // 标题行被删，筛选随之取消。
    assert!(wb.sheets[0].filter.is_none());
    assert!(wb.sheets[0].hidden_rows.is_empty());
}

#[test]
fn pivot_report_moves_whole_and_is_never_split() {
    let (mut wb, _) = filtered_source(20);
    wb.sheets[0].filter = None;
    wb.sheets[0].hidden_rows.clear();
    let p = pivot(&wb, (0, 0, 20, 2), 0, (30, 0, 35, 1));
    wb.pivots.push(p);
    let before = snapshot(&wb);

    // 列带只盖住报表的一列，或删掉报表中的一行，都会切开报表。
    for rects in [vec![(2, 0, 2, 0)], vec![(2, 0, 2, 2), (32, 0, 32, 2)]] {
        assert_eq!(
            delete(&mut wb, &rects).err(),
            Some(TxError::Conflict(CellShiftConflict::Pivot))
        );
        assert_eq!(snapshot(&wb), before);
    }

    let mut undo = delete(&mut wb, &[(2, 0, 3, 2), (6, 0, 6, 2)]).unwrap();
    assert_eq!(wb.pivots[0].rect, (27, 0, 32, 1));
    assert_eq!(wb.pivots[0].anchor, (27, 0));
    assert_eq!(wb.pivots[0].spec.source, (0, 0, 17, 2));
    assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(snapshot(&wb), before);
}

#[test]
fn objects_that_cannot_be_split_reject_without_changes() {
    let mut wb = mixed_workbook();
    let before = snapshot(&wb);
    // 合并区 B701:C702 只删一行。
    assert_eq!(
        delete(&mut wb, &[(5, 0, 5, 3), (700, 0, 700, 3)]).err(),
        Some(TxError::Conflict(CellShiftConflict::PartialMerge))
    );
    assert_eq!(snapshot(&wb), before);
    // 合并区整块删除或整块上移可以执行。
    delete(&mut wb, &[(5, 0, 5, 3), (700, 0, 701, 3)]).unwrap();
    assert!(wb.sheets[0].merges.is_empty());

    wb.sheets[0].arrays.push((CellRef::new(40, 1), (40, 1, 41, 1)));
    assert_eq!(
        delete(&mut wb, &[(5, 0, 5, 3)]).err(),
        Some(TxError::Conflict(CellShiftConflict::ArrayOrSpill))
    );
    assert_eq!(delete(&mut wb, &[]).err(), Some(TxError::NoOp));
}

/// 10 万行 × 20 列、每隔一行删一行。`--ignored --nocapture` 单独实测。
#[test]
#[ignore]
fn measure_100k_rows_half_visible() {
    let rows = 100_000u32;
    let mut wb = Workbook::new_blank();
    let money = wb.styles.intern(CellStyle { bold: true, ..Default::default() });
    let sh = &mut wb.sheets[0];
    for c in 0..20u32 {
        sh.set(0, c, text(&format!("列{c}")));
        for r in 1..=rows {
            let cell = match c {
                0..=9 => num(f64::from(r * 7 % 1009)),
                10..=16 => text(&format!("文本{}", (r + c) % 500)),
                _ => formula(format!("=A{0}*B{0}+{c}", r + 1)),
            };
            sh.set(r, c, cell);
            if (r / 3 + c) % 4 == 0 {
                sh.set_style(r, c, money);
            }
        }
    }
    sh.filter = Some(autofilter((0, 0, rows, 19)));
    sh.hidden_rows = HiddenIndices::from_intervals((1..=rows).filter(|r| r % 2 == 1).map(|r| (r, r)));
    let p = pivot(&wb, (0, 0, rows, 19), 0, (0, 30, 5, 31));
    wb.pivots.push(p);
    let visible: Vec<Rect> = (1..=rows).filter(|r| r % 2 == 0).map(|r| (r, 0, r, 19)).collect();

    let start = std::time::Instant::now();
    let bands = BandRowIntervals::from_rects(&visible);
    let intent = TxIntent::from_delete_band_row_intervals(0, bands);
    WorkbookTx::preflight(&wb, &intent).unwrap();
    println!("preflight {:?}", start.elapsed());
    let start = std::time::Instant::now();
    let commit = WorkbookTx::execute(&mut wb, intent, (0, 0, 0)).unwrap();
    println!("execute   {:?}", start.elapsed());
    let mut undo = UndoStack::default();
    undo.push_tx(commit);
    let start = std::time::Instant::now();
    assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    println!("undo      {:?}", start.elapsed());
    let start = std::time::Instant::now();
    assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    println!("redo      {:?}", start.elapsed());
    assert_eq!(wb.pivots[0].spec.source, (0, 0, rows / 2, 19));
    assert_eq!(wb.sheets[0].value(rows / 2 + 1, 0), Value::Empty);
}
