//! Regressions for problems found while re-reviewing the 39 canvas/media fixes.
use crate::ocr_shapes_media_roundtrip_fixes::{read_part_str, sheet_vm_map, write_place_in_cell_xlsx};
use sheetcore::canvas_sync::CanvasObjectsPatch;
use sheetcore::cell_shift_patch::CellShiftPatch;
use sheetcore::cells::Shift as CellShiftDir;
use sheetcore::chart_write::chart_xml_for_test;
use sheetcore::charts::{Chart, ChartKind, ErrorBar, ErrorBarDir, ErrorBarKind, LabelOpts, Series, refresh_chart_from_sheets};
use sheetcore::data_tools::{MultiSortPlan, SortKey, plan_large_sort_multi, plan_remove_duplicates, plan_sort_multi};
use sheetcore::formula::ErrKind;
use sheetcore::model::{Cell, CellRef, Sheet, Value, Workbook};
use sheetcore::pic::Picture;
use sheetcore::sheet_ops::rename_sheet;
use sheetcore::structural::{CellShift, Structural, apply_structural_wb};
use sheetcore::textbox::TextBox;
use sheetcore::tx::{CellWrite, SheetTabIntent, TxIntent, WorkbookTx};
use sheetcore::undo::{Action, UndoStack};
use sheetcore::xlsx;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
    0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00,
    0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18,
    0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

fn text(s: &str) -> Cell {
    Cell { value: Value::text(s), formula: None }
}

fn num(v: f64) -> Cell {
    Cell { value: Value::Number(v), formula: None }
}

fn vm(wb: &Workbook, row: u32) -> Option<u32> {
    wb.sheets[0].rich_vm.get(&CellRef::new(row, 0)).copied()
}

/// A1:A3 hold pictures placed in cells (vm 1, 2, 3).
fn picture_cells(dir: &Path) -> (PathBuf, Workbook) {
    let path = dir.join("cells.xlsx");
    write_place_in_cell_xlsx(&path);
    let wb = xlsx::load(&path).unwrap();
    assert_eq!((vm(&wb, 0), vm(&wb, 1), vm(&wb, 2)), (Some(1), Some(2), Some(3)));
    (path, wb)
}

fn clear_a1(wb: &mut Workbook, stack: &mut UndoStack) {
    let write = CellWrite::cell(0, 0, Cell::default());
    stack.push_tx(WorkbookTx::execute(wb, TxIntent::from_cell_batch(0, vec![write]), (0, 0, 0)).unwrap());
}

#[test]
fn undoing_the_deletion_of_a_picture_cell_brings_the_picture_back() {
    let dir = tempfile::tempdir().unwrap();
    let (path, mut wb) = picture_cells(dir.path());
    let mut stack = UndoStack::new();
    clear_a1(&mut wb, &mut stack);
    assert_eq!(vm(&wb, 0), None);
    stack.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(vm(&wb, 0), Some(1));

    // The same with a save in between.
    stack.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    receipt.adopt_document(&mut wb, &path, true);
    assert_eq!(sheet_vm_map(&path).get("A1"), None);
    stack.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!(sheet_vm_map(&path).get("A1"), Some(&1));

    // Other content in the cell never picks the picture up.
    wb.sheets[0].set(0, 0, text("替换"));
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!(sheet_vm_map(&path).get("A1"), None);
}

#[test]
fn undoing_a_sort_or_dedupe_puts_picture_cells_back() {
    let dir = tempfile::tempdir().unwrap();
    let (_, base) = picture_cells(dir.path());
    let action = |deltas| Action { label: "排序".into(), deltas, focus: (0, 0, 0), snap_before: None, snap_after: None, by_site: 0, shapes: None, pictures: None, merges: None, refresh_sizes: None };

    let mut wb = base.clone();
    for (row, key) in [3.0, 1.0, 2.0].into_iter().enumerate() {
        wb.sheets[0].set(row as u32, 1, num(key));
    }
    let changes = plan_sort_multi(&wb.sheets[0], 0, (0, 0, 2, 1), &[SortKey::text(1, true)], false).unwrap();
    changes.apply(&mut wb.sheets[0]);
    assert_eq!((vm(&wb, 0), vm(&wb, 1), vm(&wb, 2)), (Some(2), Some(3), Some(1)));
    let mut stack = UndoStack::new();
    stack.push_with_notes(action(changes.deltas), Some(changes.notes));
    stack.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!((vm(&wb, 0), vm(&wb, 1), vm(&wb, 2)), (Some(1), Some(2), Some(3)));
    stack.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!((vm(&wb, 0), vm(&wb, 1), vm(&wb, 2)), (Some(2), Some(3), Some(1)));

    let mut wb = base;
    for (row, key) in [7.0, 7.0, 8.0].into_iter().enumerate() {
        wb.sheets[0].set(row as u32, 1, num(key));
    }
    let changes = plan_remove_duplicates(&wb.sheets[0], 0, (0, 0, 2, 1), &[1], false);
    changes.apply(&mut wb.sheets[0]);
    assert_eq!((vm(&wb, 0), vm(&wb, 1), vm(&wb, 2)), (Some(1), Some(3), None));
    let mut stack = UndoStack::new();
    stack.push_with_notes(action(changes.deltas), Some(changes.notes));
    stack.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!((vm(&wb, 0), vm(&wb, 1), vm(&wb, 2)), (Some(1), Some(2), Some(3)));
}

#[test]
fn a_large_prepared_sort_moves_picture_cells_with_their_rows() {
    let rows = 25_000u32;
    let mut live = Sheet::new("S");
    for row in 0..rows {
        live.set(row, 0, num(f64::from(rows - row)));
        live.set(row, 1, text(&format!("r{row}")));
    }
    live.set(0, 1, Cell { value: Value::Error(ErrKind::Value), formula: None });
    live.rich_vm.insert(CellRef::new(0, 1), 5);
    let source = live.clone();
    let mut prepared = source.clone();
    match plan_large_sort_multi(&source, 0, (0, 0, rows - 1, 1), &[SortKey::text(0, true)], false).unwrap() {
        MultiSortPlan::Compact(sort) => {
            let notes = sort.plan_notes(&source);
            sort.apply_to_sheet_with_sample(&mut prepared, 0);
            assert!(!notes.is_empty());
        }
        MultiSortPlan::Cells(changes) => changes.apply(&mut prepared),
    }
    assert_eq!(prepared.rich_vm.get(&CellRef::new(rows - 1, 1)), Some(&5), "{:?}", prepared.rich_vm);
    assert!(live.matches_reorder_source(&source));
    live.rebase_reorder_changes(&source, &mut prepared, (0, 0, rows - 1, 1));
    live.take_reorder_changes(&mut prepared);
    assert_eq!(live.rich_vm.get(&CellRef::new(rows - 1, 1)), Some(&5));
    assert_eq!(live.rich_vm.len(), 1);
}

#[test]
fn shape_text_keeps_escaped_characters_and_line_breaks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("text.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].textboxes.push(TextBox { id: 2, name: "说明".into(), text: "A&B <C> \"D\"".into(), ..TextBox::default() });
    wb.sheets[0].textboxes_dirty = true;
    xlsx::save(&path, &wb).unwrap();
    assert_eq!(xlsx::load(&path).unwrap().sheets[0].textboxes[0].text, "A&B <C> \"D\"");
}

fn drawing_part(path: &Path) -> String {
    sheetcore::fixups::parts(path)
        .into_iter()
        .find(|p| p.starts_with("xl/drawings/drawing") && p.ends_with(".xml"))
        .unwrap()
}

/// Saved workbook whose only picture has a red border, which `Picture` does not model.
fn bordered_picture(path: &Path) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].pictures.push(Picture {
        rect: (0, 0, 2, 2),
        part: sheetcore::pic_write::memory_part(PNG_1X1, "png"),
        data: Some(Arc::new(PNG_1X1.to_vec())),
        ext: "png".into(),
        name: "图".into(),
        ..Default::default()
    });
    wb.sheets[0].pictures_dirty = true;
    xlsx::save(path, &wb).unwrap();
    let drawing = drawing_part(path);
    let xml = read_part_str(path, &drawing);
    let end = xml.find("</xdr:spPr>").unwrap();
    let xml = format!(r#"{}<a:ln w="38100"><a:solidFill><a:srgbClr val="FF0000"/></a:solidFill></a:ln>{}"#, &xml[..end], &xml[end..]);
    sheetcore::fixups::write_parts(path, &[(drawing, xml.into_bytes())]).unwrap();
    xlsx::load(path).unwrap()
}

#[test]
fn undoing_a_picture_deletion_keeps_its_border() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("border.xlsx");
    let mut wb = bordered_picture(&path);
    let mut stack = UndoStack::new();
    let delete = TxIntent::DeleteCanvasObjects { sheet: 0, charts: vec![], pictures: vec![0], shapes: vec![] };
    stack.push_tx(WorkbookTx::execute(&mut wb, delete, (0, 0, 0)).unwrap());
    stack.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!(xlsx::load(&path).unwrap().sheets[0].pictures.len(), 1);
    let xml = read_part_str(&path, &drawing_part(&path));
    assert!(xml.contains(r#"<a:ln w="38100">"#), "{xml}");
}

#[test]
fn undoing_a_saved_picture_deletion_brings_its_border_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("border-saved.xlsx");
    let mut wb = bordered_picture(&path);
    let mut stack = UndoStack::new();
    let delete = TxIntent::DeleteCanvasObjects { sheet: 0, charts: vec![], pictures: vec![0], shapes: vec![] };
    stack.push_tx(WorkbookTx::execute(&mut wb, delete, (0, 0, 0)).unwrap());
    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    receipt.adopt_document(&mut wb, &path, true);
    assert!(xlsx::load(&path).unwrap().sheets[0].pictures.is_empty());

    stack.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!(xlsx::load(&path).unwrap().sheets[0].pictures.len(), 1);
    let xml = read_part_str(&path, &drawing_part(&path));
    assert!(xml.contains(r#"<a:ln w="38100">"#), "{xml}");
}

#[test]
fn moving_a_waterfall_chart_from_excel_keeps_its_choice_and_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("advanced.xlsx");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/c19/advanced.xlsx");
    std::fs::copy(source, &path).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    let (si, ci) = wb
        .sheets
        .iter()
        .enumerate()
        .find_map(|(si, sh)| sh.charts.iter().position(|c| c.is_chartex).map(|ci| (si, ci)))
        .unwrap();
    let drawing = wb.sheets[si].charts[ci].drawing.clone();
    let before = read_part_str(&path, &drawing);
    let mut after = wb.sheets[si].charts.to_vec();
    after[ci].anchor = (4, 4, 24, 12);
    let patch = CanvasObjectsPatch::prepare_charts(&wb, si, &after, &[], "移动图表").unwrap();
    WorkbookTx::execute(&mut wb, TxIntent::from_canvas_objects(Arc::new(patch), true), (0, 0, 0)).unwrap();
    xlsx::save_atomic(&path, &wb).unwrap();
    let xml = read_part_str(&path, &drawing);
    roxmltree::Document::parse(&xml).unwrap();
    assert_ne!(before, xml);
    for tag in ["mc:Choice", "mc:Fallback", "mc:AlternateContent"] {
        assert_eq!(xml.matches(&format!("<{tag}")).count(), before.matches(&format!("<{tag}")).count(), "{tag}");
        assert_eq!(xml.matches(&format!("</{tag}>")).count(), before.matches(&format!("</{tag}>")).count(), "{tag}");
    }
    let reopened = xlsx::load(&path).unwrap();
    assert!(reopened.sheets[si].charts[ci].is_chartex);
    assert_eq!(reopened.sheets[si].charts[ci].anchor, (4, 4, 24, 12));
}

fn custom_bars(plus: &str, minus: &str) -> String {
    format!(
        r#"<c:errBars><c:errDir val="y"/><c:errBarType val="both"/><c:errValType val="cust"/><c:plus><c:numRef><c:f>{plus}</c:f></c:numRef></c:plus><c:minus><c:numRef><c:f>{minus}</c:f></c:numRef></c:minus></c:errBars>"#
    )
}

/// Saved workbook with one column chart whose series carry custom error bars in C and D.
fn error_bar_book(path: &Path) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    for row in 1..4u32 {
        wb.sheets[0].set(row, 0, text("类"));
        for col in 1..5u32 {
            wb.sheets[0].set(row, col, num(f64::from(row * col)));
        }
    }
    let series = |name: &str, val: &str, plus: &str, minus: &str| Series {
        name: name.into(),
        cat_ref: "Data!$A$2:$A$4".into(),
        val_ref: val.into(),
        vals: vec![1.0, 2.0, 3.0],
        raw_custom_err_bars: vec![custom_bars(plus, minus)],
        ..Series::default()
    };
    wb.sheets[0].charts.push(Chart {
        kind: ChartKind::Column,
        anchor: (6, 6, 20, 14),
        series: vec![
            series("甲", "Data!$B$2:$B$4", "Data!$C$2:$C$4", "Data!$D$2:$D$4"),
            series("乙", "Data!$E$2:$E$4", "Data!$D$2:$D$4", "Data!$C$2:$C$4"),
        ],
        ..Chart::default()
    });
    wb.sheets[0].charts_dirty = true;
    xlsx::save(path, &wb).unwrap();
    let wb = xlsx::load(path).unwrap();
    assert_eq!(wb.sheets[0].charts[0].series.iter().map(|s| s.raw_custom_err_bars.len()).collect::<Vec<_>>(), [1, 1]);
    wb
}

fn bar_ranges(path: &Path, part: &str) -> Vec<(String, String)> {
    let xml = read_part_str(path, part);
    let doc = roxmltree::Document::parse(&xml).unwrap();
    let range = |bars: roxmltree::Node, side: &str| {
        let side = bars.children().find(|n| n.tag_name().name() == side).unwrap();
        side.descendants().find(|n| n.tag_name().name() == "f").unwrap().text().unwrap().to_string()
    };
    doc.descendants()
        .filter(|n| n.tag_name().name() == "errBars")
        .map(|bars| (range(bars, "plus"), range(bars, "minus")))
        .collect()
}

#[test]
fn error_bar_ranges_side_by_side_do_not_run_into_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bars.xlsx");
    let mut wb = error_bar_book(&path);
    let part = wb.sheets[0].charts[0].part.clone();
    let col = |c: &str| format!("Data!${c}$2:${c}$4");

    // C becomes D and D becomes E: replacing text one after another would give E, E.
    apply_structural_wb(&mut wb, 0, &Structural::InsertCols { at: 1, n: 1 });
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!(bar_ranges(&path, &part), [(col("D"), col("E")), (col("E"), col("D"))]);
}

#[test]
fn renaming_a_sheet_follows_error_bar_ranges_and_undo_restores_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bars.xlsx");
    let mut wb = error_bar_book(&path);
    let part = wb.sheets[0].charts[0].part.clone();
    let mut stack = UndoStack::new();
    let rename = SheetTabIntent::Rename { index: 0, name: "二季度".into() };
    stack.push_tx(WorkbookTx::execute(&mut wb, TxIntent::from_sheet_tab(rename), (0, 0, 0)).unwrap());
    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    receipt.adopt_document(&mut wb, &path, true);
    assert_eq!(bar_ranges(&path, &part)[0].0, "'二季度'!$C$2:$C$4");
    stack.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_eq!(bar_ranges(&path, &part)[0].0, "Data!$C$2:$C$4");
}

#[test]
fn removing_or_reordering_series_keeps_each_ones_error_bars() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bars.xlsx");
    let base = error_bar_book(&path);
    let part = base.sheets[0].charts[0].part.clone();
    let save = |edit: fn(&mut Chart)| {
        let mut wb = base.clone();
        let mut after = wb.sheets[0].charts.to_vec();
        edit(&mut after[0]);
        let patch = CanvasObjectsPatch::prepare_charts(&wb, 0, &after, &[], "改系列").unwrap();
        WorkbookTx::execute(&mut wb, TxIntent::from_canvas_objects(Arc::new(patch), true), (0, 0, 0)).unwrap();
        let out = dir.path().join("edited.xlsx");
        std::fs::copy(&path, &out).unwrap();
        xlsx::save_atomic(&out, &wb).unwrap();
        bar_ranges(&out, &part)
    };
    let pair = |a: &str, b: &str| (format!("Data!${a}$2:${a}$4"), format!("Data!${b}$2:${b}$4"));
    assert_eq!(save(|ch| ch.series.swap(0, 1)), [pair("D", "C"), pair("C", "D")]);
    assert_eq!(save(|ch| drop(ch.series.remove(0))), [pair("D", "C")]);
}

#[test]
fn choosing_a_simple_error_bar_replaces_the_custom_one() {
    let mut ch = Chart {
        kind: ChartKind::Column,
        series: vec![Series { name: "甲".into(), cats: vec!["a".into()], vals: vec![1.0], ..Series::default() }],
        ..Chart::default()
    };
    ch.series[0].raw_custom_err_bars = vec![custom_bars("Data!$C$2:$C$4", "Data!$D$2:$D$4")];
    ch.series[0].error_bars = Some(ErrorBar { kind: ErrorBarKind::Percent(5.0), dir: ErrorBarDir::Both, color: None });
    let xml = chart_xml_for_test(&ch);
    assert_eq!(xml.matches("<c:errBars>").count(), 1, "{xml}");
    assert!(!xml.contains(r#"<c:errValType val="cust"/>"#), "{xml}");
}

#[test]
fn label_positions_a_chart_type_does_not_know_are_not_written() {
    let xml = |kind, position: &str| {
        chart_xml_for_test(&Chart {
            kind,
            show_labels: true,
            label_opts: LabelOpts { position: position.into(), ..LabelOpts::default() },
            series: vec![Series { name: "甲".into(), cats: vec!["a".into()], vals: vec![1.0], ..Series::default() }],
            ..Chart::default()
        })
    };
    assert!(xml(ChartKind::Pie, "bestFit").contains(r#"<c:dLblPos val="bestFit"/>"#));
    assert!(xml(ChartKind::Column, "bestFit").contains(r#"<c:dLblPos val="outEnd"/>"#));
    assert!(xml(ChartKind::ColumnStacked, "outEnd").contains(r#"<c:dLblPos val="inEnd"/>"#));
    assert!(xml(ChartKind::Line, "outEnd").contains(r#"<c:dLblPos val="t"/>"#));
    for kind in [ChartKind::Area, ChartKind::Doughnut, ChartKind::Radar] {
        assert!(!xml(kind, "ctr").contains("dLblPos"), "{kind:?}");
    }
}

#[test]
fn refreshing_keeps_cached_points_of_names_and_other_workbooks() {
    let wb = Workbook::new_blank();
    let mut ch = Chart {
        kind: ChartKind::Column,
        series: ["[1]Source!$B$2:$B$3", "销售额", "#REF!"]
            .map(|val| Series { name: "甲".into(), val_ref: val.into(), vals: vec![1.0, 2.0], ..Series::default() })
            .into(),
        ..Chart::default()
    };
    refresh_chart_from_sheets(&mut ch, &wb.sheets, 0, Some(&wb.styles), wb.date_system);
    assert_eq!(ch.series.iter().map(|s| s.vals.len()).collect::<Vec<_>>(), [2, 2, 0]);
}

#[test]
fn a_book_that_already_lost_a_picture_can_still_be_saved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lost.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].pictures.push(Picture {
        rect: (0, 0, 2, 2),
        part: sheetcore::pic_write::memory_part(PNG_1X1, "png"),
        data: Some(Arc::new(PNG_1X1.to_vec())),
        ext: "png".into(),
        name: "图".into(),
        ..Default::default()
    });
    wb.sheets[0].pictures_dirty = true;
    xlsx::save(&path, &wb).unwrap();
    // Rewrite the package without the media file.
    let broken = dir.path().join("broken.xlsx");
    let mut from = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
    let mut to = zip::ZipWriter::new(std::fs::File::create(&broken).unwrap());
    for i in 0..from.len() {
        let entry = from.by_index_raw(i).unwrap();
        if !entry.name().unwrap().starts_with("xl/media/") {
            to.raw_copy_file(entry).unwrap();
        }
    }
    to.finish().unwrap();
    let mut wb = xlsx::load(&broken).unwrap();
    assert!(wb.unhydrated_picture_parts().is_empty());
    wb.sheets[0].set(5, 5, text("新内容"));
    xlsx::save_atomic(&broken, &wb).unwrap();
    assert_eq!(xlsx::load(&broken).unwrap().sheets[0].value(5, 5), Value::text("新内容"));
}

#[test]
fn a_pivot_chart_naming_its_own_file_follows_a_sheet_rename() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "透视".into();
    wb.links.push(sheetcore::xlinks::ExternalBook { index: 1, target: "Other.xlsx".into(), ..Default::default() });
    for source in ["[Book1.xlsx]透视!数据透视表1", "[Other.xlsx]透视!数据透视表1"] {
        wb.sheets[0].charts.push(Chart { pivot_source: source.into(), ..Chart::default() });
    }
    assert!(rename_sheet(&mut wb, 0, "汇总"));
    assert!(wb.sheets[0].charts[0].pivot_source.contains("汇总"), "{}", wb.sheets[0].charts[0].pivot_source);
    assert_eq!(wb.sheets[0].charts[1].pivot_source, "[Other.xlsx]透视!数据透视表1");
}

#[test]
fn edits_from_older_clients_do_not_erase_fields_they_do_not_know() {
    let dir = tempfile::tempdir().unwrap();
    let mut wb = error_bar_book(&dir.path().join("bars.xlsx"));
    wb.sheets[0].textboxes.push(TextBox {
        id: 9,
        name: "链接".into(),
        textlink: "Data!$A$2".into(),
        macro_name: "Run".into(),
        ..TextBox::default()
    });

    let mut boxes = wb.sheets[0].textboxes.to_vec();
    boxes[0].text = "新文字".into();
    let mut patch = CanvasObjectsPatch::prepare_textboxes(&wb, 0, &boxes, "改文字").unwrap();
    let diff = patch.canvas_sheets[0].textboxes.as_mut().unwrap();
    for shape in diff.before.iter_mut().chain(&mut diff.after) {
        shape.textlink.clear();
        shape.macro_name.clear();
    }
    let patch = Arc::new(patch.canonical_forward(&wb).expect("older shape edit is accepted"));
    WorkbookTx::execute(&mut wb, TxIntent::from_canvas_objects(patch.clone(), true), (0, 0, 0)).unwrap();
    let shape = &wb.sheets[0].textboxes[0];
    assert_eq!((&*shape.text, &*shape.textlink, &*shape.macro_name), ("新文字", "Data!$A$2", "Run"));
    // Rooms undo by applying the committed patch backwards.
    assert!(patch.apply(&mut wb, false));
    let shape = &wb.sheets[0].textboxes[0];
    assert_eq!((&*shape.text, &*shape.textlink, &*shape.macro_name), ("", "Data!$A$2", "Run"));

    let mut charts = wb.sheets[0].charts.to_vec();
    charts[0].title = "新标题".into();
    let mut patch = CanvasObjectsPatch::prepare_charts(&wb, 0, &charts, &[], "改标题").unwrap();
    let diff = patch.canvas_sheets[0].charts.as_mut().unwrap();
    for series in diff.before.iter_mut().chain(&mut diff.after).flat_map(|c| &mut c.series) {
        series.raw_custom_err_bars.clear();
        series.raw_ser_ext.clear();
    }
    let patch = Arc::new(patch.canonical_forward(&wb).expect("older chart edit is accepted"));
    WorkbookTx::execute(&mut wb, TxIntent::from_canvas_objects(patch, true), (0, 0, 0)).unwrap();
    assert_eq!(wb.sheets[0].charts[0].title, "新标题");
    assert!(wb.sheets[0].charts[0].series.iter().all(|s| s.raw_custom_err_bars.len() == 1));

    let shift = CellShift::new((0, 2, 0, 3), CellShiftDir::Vertical, true);
    let mut patch = CellShiftPatch::prepare(&wb, 0, shift).unwrap();
    assert!(!patch.charts.is_empty());
    for change in &mut patch.charts {
        for series in change.before.series.iter_mut().chain(&mut change.after.series) {
            series.raw_custom_err_bars.clear();
            series.raw_ser_ext.clear();
        }
    }
    let patch = patch.canonical_forward(&wb).expect("older cell shift is accepted");
    assert!(patch.apply(&mut wb, true));
    assert!(wb.sheets[0].charts[0].series[0].raw_custom_err_bars[0].contains("Data!$C$3:$C$5"));
}

#[test]
fn two_level_categories_of_a_chart_by_rows_are_read_column_by_column() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "S".into();
    for (col, (year, quarter)) in [("2025", "Q1"), ("2025", "Q2"), ("2026", "Q1")].into_iter().enumerate() {
        let col = col as u32 + 1;
        wb.sheets[0].set(0, col, text(year));
        wb.sheets[0].set(1, col, text(quarter));
        wb.sheets[0].set(2, col, num(f64::from(col)));
    }
    let mut ch = Chart {
        kind: ChartKind::Column,
        series: vec![Series { cat_ref: "S!$B$1:$D$2".into(), val_ref: "S!$B$3:$D$3".into(), ..Series::default() }],
        ..Chart::default()
    };
    refresh_chart_from_sheets(&mut ch, &wb.sheets, 0, Some(&wb.styles), wb.date_system);
    assert_eq!(ch.series[0].cats, ["2025 Q1", "2025 Q2", "2026 Q1"]);
    assert_eq!(ch.series[0].vals, [1.0, 2.0, 3.0]);
}
