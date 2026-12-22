use sheetcore::{Cell, Sheet, Value, Workbook};
use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::{compute_table, write_table_styled, PivotTableModel};
use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use sheetcore::structural::{Structural, apply_structural_wb};
use sheetcore::undo::{UndoStack, snapshot_structure};

fn number(n: f64) -> Cell { Cell { value: Value::Number(n), formula: None } }

fn apply(wb: &mut Workbook, undo: &mut UndoStack, op: Structural) {
    let before = snapshot_structure(wb, 0, &op);
    apply_structural_wb(wb, 0, &op);
    let after = before.capture_after(wb);
    undo.push_structure(op.label(), before, after, (0, 0, 0));
}

fn coordinates(wb: &Workbook, idx: usize) -> ((u32, u32, u32, u32), Option<u32>, Option<u32>, Option<u32>, (u32, u32, u32, u32)) {
    let p = &wb.pivots[idx];
    (
        p.spec.source,
        p.spec.rows.first().map(|f| f.col),
        p.spec.cols.first().map(|f| f.col),
        p.spec.values.first().map(|f| f.col),
        p.rect,
    )
}

fn seed() -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("Unchanged"));
    let spec = PivotSpec2 {
        source: (0, 1, 4, 4),
        rows: vec![AxisField::plain(1)],
        cols: vec![AxisField::plain(2)],
        values: vec![ValueField {
            col: 4,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: Vec::new(),
        layout: PivotLayout::default(),
    };
    let mut p0 = PivotTableModel::new(
        "Value".into(),
        wb.sheets[0].name.clone(),
        Some(wb.sheets[0].identity),
        0,
        (8, 1),
        spec.clone(),
    );
    p0.rect = (8, 1, 11, 3);
    p0.last_meta.rect = p0.rect;
    wb.pivots.push(p0);

    let mut p1 = PivotTableModel::new(
        "Other".into(),
        wb.sheets[1].name.clone(),
        Some(wb.sheets[1].identity),
        1,
        (8, 1),
        spec,
    );
    p1.rect = (8, 1, 11, 3);
    p1.last_meta.rect = p1.rect;
    wb.pivots.push(p1);
    wb
}

#[test]
fn inserting_columns_moves_fields_and_output_and_undo_restores_them() {
    let mut wb = seed();
    let original = coordinates(&wb, 0);
    let other = coordinates(&wb, 1);
    let mut undo = UndoStack::new();
    apply(&mut wb, &mut undo, Structural::InsertCols { at: 0, n: 2 });
    let moved = ((0, 3, 4, 6), Some(3), Some(4), Some(6), (8, 3, 11, 5));
    assert_eq!(coordinates(&wb, 0), moved);
    assert_eq!(coordinates(&wb, 1), other);
    undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(coordinates(&wb, 0), original);
    undo.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(coordinates(&wb, 0), moved);
}

#[test]
fn deleting_an_unused_source_column_preserves_field_identity_and_output() {
    let mut wb = seed();
    let original = coordinates(&wb, 0);
    let mut undo = UndoStack::new();
    apply(&mut wb, &mut undo, Structural::DeleteCols { at: 3, n: 1 });
    assert_eq!(coordinates(&wb, 0), ((0, 1, 4, 3), Some(1), Some(2), Some(3), (8, 1, 11, 2)));
    undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(coordinates(&wb, 0), original);
}

#[test]
fn row_edits_move_output_and_source_independently_with_undo() {
    let mut wb = seed();
    let original = coordinates(&wb, 0);
    let mut undo = UndoStack::new();
    apply(&mut wb, &mut undo, Structural::InsertRows { at: 2, n: 2 });
    assert_eq!(coordinates(&wb, 0), ((0, 1, 6, 4), Some(1), Some(2), Some(4), (10, 1, 13, 3)));
    apply(&mut wb, &mut undo, Structural::DeleteRows { at: 7, n: 1 });
    assert_eq!(coordinates(&wb, 0), ((0, 1, 6, 4), Some(1), Some(2), Some(4), (9, 1, 12, 3)));
    undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(coordinates(&wb, 0), original);
}

#[test]
fn deleting_a_field_or_complete_region_updates_only_that_pivot_and_undo_restores_it() {
    // Deleting individual field columns drops only that field and keeps the model editable; undo restores it.
    for (col, expected_after) in [
        (1, ((0, 1, 4, 3), None, Some(1), Some(3), (8, 1, 11, 2))),
        (2, ((0, 1, 4, 3), Some(1), None, Some(3), (8, 1, 11, 2))),
        (4, ((0, 1, 4, 3), Some(1), Some(2), None, (8, 1, 11, 3))),
    ] {
        let mut wb = seed();
        let original = coordinates(&wb, 0);
        let other = coordinates(&wb, 1);
        let mut undo = UndoStack::new();
        apply(&mut wb, &mut undo, Structural::DeleteCols { at: col, n: 1 });
        assert_eq!(wb.pivots.len(), 2);
        assert_eq!(coordinates(&wb, 0), expected_after);
        assert_eq!(coordinates(&wb, 1), other);
        undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(coordinates(&wb, 0), original);
        assert_eq!(coordinates(&wb, 1), other);
        undo.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(coordinates(&wb, 0), expected_after);
    }

    // Deleting the complete source or complete output region removes ONLY that pivot; undo/redo restores/removes it.
    for op in [
        Structural::DeleteCols { at: 1, n: 4 },
        Structural::DeleteRows { at: 0, n: 5 },
        Structural::DeleteRows { at: 8, n: 4 },
    ] {
        let mut wb = seed();
        let original = coordinates(&wb, 0);
        let other = coordinates(&wb, 1);
        let mut undo = UndoStack::new();
        apply(&mut wb, &mut undo, op);
        assert_eq!(wb.pivots.len(), 1);
        assert_eq!(wb.pivots[0].target_sheet, 1);
        assert_eq!(coordinates(&wb, 0), other);
        undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(wb.pivots.len(), 2);
        assert_eq!(coordinates(&wb, 0), original);
        assert_eq!(coordinates(&wb, 1), other);
        undo.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        assert_eq!(wb.pivots.len(), 1);
        assert_eq!(wb.pivots[0].target_sheet, 1);
    }
}

#[test]
fn saved_pending_pivot_moves_source_fields_and_output_then_undo_restores_both() {
    let dir = std::env::temp_dir().join(format!("pivot_structure_save_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("pivot.xlsx");
    let mut wb = Workbook::new_blank();
    for row in 0..4 {
        wb.sheets[0].set(row, 0, number(row as f64));
        wb.sheets[0].set(row, 1, number(10.0));
    }
    let spec = PivotSpec2 {
        source: (0, 0, 3, 1),
        rows: vec![AxisField::plain(0)],
        cols: Vec::new(),
        values: vec![ValueField {
            col: 1,
            agg: Agg::Sum,
            label: Some("Value".into()),
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: Vec::new(),
        layout: PivotLayout::default(),
    };
    let mut model = PivotTableModel::new(
        "PT1".into(),
        wb.sheets[0].name.clone(),
        Some(wb.sheets[0].identity),
        0,
        (6, 3),
        spec,
    );
    let computed = compute_table(&wb.sheets[0], &model);
    let rect = write_table_styled(&mut wb.sheets[0], &mut wb.styles, (6, 3), &computed, &model);
    model.rect = rect;
    model.last_meta = computed.meta;
    wb.pivots.push(model);
    let save = |wb: &mut Workbook| {
        sheetcore::xlsx::save_atomic_with_receipt(&path, wb).unwrap().apply_to(wb);
        wb.path = Some(path.clone());
    };
    let source_and_location = || {
        let parts = sheetcore::fixups::parts(&path);
        let read = |prefix: &str| {
            let part = parts.iter().find(|p| p.starts_with(prefix) && p.ends_with(".xml")).unwrap();
            String::from_utf8(sheetcore::fixups::read_part_file(&path, part).unwrap()).unwrap()
        };
        (read("xl/pivotCache/pivotCacheDefinition"), read("xl/pivotTables/pivotTable"))
    };
    save(&mut wb);
    let mut undo = UndoStack::new();
    apply(&mut wb, &mut undo, Structural::InsertCols { at: 0, n: 2 });
    apply(&mut wb, &mut undo, Structural::InsertRows { at: 0, n: 1 });
    for _ in 0..2 {
        save(&mut wb);
        let (source, table) = source_and_location();
        assert!(source.contains("ref=\"C2:D5\""), "{source}");
        assert!(table.contains("<location ref=\"F8:G12\""), "{table}");
        assert!(table.contains("<field x=\"0\"/>"), "{table}");
        assert!(table.contains("fld=\"1\""), "{table}");
    }
    undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    for _ in 0..2 {
        save(&mut wb);
        let (source, table) = source_and_location();
        assert!(source.contains("ref=\"A1:B4\""), "{source}");
        assert!(table.contains("<location ref=\"D7:E11\""), "{table}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn deleting_source_region_saves_without_attachment_and_undo_restores_it_on_disk() {
    let dir = std::env::temp_dir().join(format!("pivot_structure_delete_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("pivot.xlsx");
    let mut wb = Workbook::new_blank();
    for row in 0..4 {
        wb.sheets[0].set(row, 0, number(row as f64));
        wb.sheets[0].set(row, 1, number(10.0));
    }
    let spec = PivotSpec2 {
        source: (0, 0, 3, 1),
        rows: vec![AxisField::plain(0)],
        cols: Vec::new(),
        values: vec![ValueField {
            col: 1,
            agg: Agg::Sum,
            label: Some("Value".into()),
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: Vec::new(),
        layout: PivotLayout::default(),
    };
    let mut model = PivotTableModel::new(
        "PTDel".into(),
        wb.sheets[0].name.clone(),
        Some(wb.sheets[0].identity),
        0,
        (6, 3),
        spec,
    );
    let computed = compute_table(&wb.sheets[0], &model);
    let rect = write_table_styled(&mut wb.sheets[0], &mut wb.styles, (6, 3), &computed, &model);
    model.rect = rect;
    model.last_meta = computed.meta;
    wb.pivots.push(model);
    let save = |wb: &mut Workbook| {
        sheetcore::xlsx::save_atomic_with_receipt(&path, wb).unwrap().apply_to(wb);
        wb.path = Some(path.clone());
    };
    let tables = || sheetcore::fixups::parts(&path).into_iter()
        .filter(|p| p.starts_with("xl/pivotTables/pivotTable") && p.ends_with(".xml"))
        .count();
    save(&mut wb);
    assert_eq!(tables(), 1);
    let mut undo = UndoStack::new();
    apply(&mut wb, &mut undo, Structural::DeleteCols { at: 0, n: 2 });
    assert!(wb.pivots.is_empty());
    assert_ne!(wb.sheets[0].value(7, 1), Value::Empty, "remaining ordinary summary values stay visible");
    save(&mut wb);
    assert_eq!(tables(), 0);
    undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(wb.pivots.len(), 1);
    assert_eq!(wb.pivots[0].rect, rect);
    for _ in 0..2 { save(&mut wb); assert_eq!(tables(), 1); }
    let parts = sheetcore::fixups::parts(&path);
    let cache = parts.iter().find(|p| p.starts_with("xl/pivotCache/pivotCacheDefinition") && p.ends_with(".xml")).unwrap();
    let xml = String::from_utf8(sheetcore::fixups::read_part_file(&path, cache).unwrap()).unwrap();
    assert!(xml.contains("ref=\"A1:B4\""), "{xml}");
    undo.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    save(&mut wb);
    assert_eq!(tables(), 0);
    std::fs::remove_dir_all(dir).unwrap();
}

fn add_saved_pivot_fixture(wb: &mut Workbook) -> (u32, u32, u32, u32) {
    for row in 0..4 {
        wb.sheets[0].set(row, 0, number(row as f64));
        wb.sheets[0].set(row, 1, number(10.0));
    }
    let spec = PivotSpec2 {
        source: (0, 0, 3, 1),
        rows: vec![AxisField::plain(0)],
        cols: Vec::new(),
        values: vec![ValueField {
            col: 1,
            agg: Agg::Sum,
            label: Some("Value".into()),
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: Vec::new(),
        layout: PivotLayout::default(),
    };
    let mut model = PivotTableModel::new(
        "PTDel".into(),
        wb.sheets[0].name.clone(),
        Some(wb.sheets[0].identity),
        0,
        (6, 3),
        spec,
    );
    let computed = compute_table(&wb.sheets[0], &model);
    let rect = write_table_styled(&mut wb.sheets[0], &mut wb.styles, (6, 3), &computed, &model);
    model.rect = rect;
    model.last_meta = computed.meta;
    wb.pivots.push(model);
    rect
}

/// 盘上每张透视表的（数据源引用, 输出区域）。
fn disk_pivot_refs(path: &std::path::Path) -> Vec<(String, String)> {
    let quoted = |xml: &str, key: &str| {
        let at = xml.find(key).unwrap_or_else(|| panic!("{key} missing: {xml}")) + key.len();
        xml[at..].split('"').next().unwrap().to_owned()
    };
    let read = |part: &str| {
        String::from_utf8(sheetcore::fixups::read_part_file(path, part).unwrap()).unwrap()
    };
    let mut parts = sheetcore::fixups::parts(path);
    parts.sort();
    let tables: Vec<_> = parts.iter().filter(|p| p.starts_with("xl/pivotTables/pivotTable") && p.ends_with(".xml")).collect();
    let caches: Vec<_> = parts.iter().filter(|p| p.starts_with("xl/pivotCache/pivotCacheDefinition") && p.ends_with(".xml")).collect();
    assert_eq!(tables.len(), caches.len(), "fixture pivots each own one cache: {parts:?}");
    tables.iter().map(|table| {
        let rels = read(&format!("xl/pivotTables/_rels/{}.rels", table.rsplit('/').next().unwrap()));
        let cache = quoted(&rels, "pivotCache/");
        (quoted(&read(&format!("xl/pivotCache/{cache}")), "<worksheetSource ref=\""), quoted(&read(table), "<location ref=\""))
    }).collect()
}

/// 新建透视表后做行列编辑，保存回执会给实时模型补登部件路径并清除 `modified`。
/// 这些只是落盘记录，不是用户改动，保存后仍须能撤销和重做。
#[test]
fn structural_edits_on_a_never_saved_pivot_stay_undoable_after_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pivot.xlsx");
    let mut wb = Workbook::new_blank();
    let rect = add_saved_pivot_fixture(&mut wb);
    let save = |wb: &mut Workbook| {
        sheetcore::xlsx::save_atomic_with_receipt(&path, wb).unwrap().apply_to(wb);
        wb.path = Some(path.clone());
    };
    let mut undo = UndoStack::new();
    apply(&mut wb, &mut undo, Structural::InsertRows { at: 0, n: 2 });
    assert!(wb.pivots[0].imported_part.is_none());
    save(&mut wb);
    assert!(wb.pivots[0].imported_part.is_some());
    undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("save must not block structural undo");
    assert_eq!(wb.pivots[0].rect, rect);
    assert_eq!(wb.pivots[0].spec.source, (0, 0, 3, 1));
    save(&mut wb);
    assert_eq!(disk_pivot_refs(&path), vec![("A1:B4".to_owned(), "D7:E11".to_owned())]);
    undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("save must not block structural redo");
    save(&mut wb);
    assert_eq!(disk_pivot_refs(&path), vec![("A3:B6".to_owned(), "D9:E13".to_owned())]);
}

/// 从文件导入的透视表同样如此：保存后撤销、重做行编辑，磁盘上的引用随之更新。
#[test]
fn structural_edits_on_an_imported_pivot_stay_undoable_after_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("imported.xlsx");
    let mut wb = Workbook::new_blank();
    let rect = add_saved_pivot_fixture(&mut wb);
    let model = wb.pivots.pop().unwrap();
    sheetcore::xlsx::save(&path, &wb).unwrap();
    sheetcore::pivot_xml::attach_model_wb(&path, &wb, &model).unwrap();
    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(wb.pivots.len(), 1);
    let save = |wb: &mut Workbook| {
        sheetcore::xlsx::save_atomic_with_receipt(&path, wb).unwrap().apply_to(wb);
    };
    let original = vec![("A1:B4".to_owned(), "D7:E11".to_owned())];
    let mut undo = UndoStack::new();
    apply(&mut wb, &mut undo, Structural::DeleteCols { at: 0, n: 2 });
    assert!(wb.pivots.is_empty());
    save(&mut wb);
    assert!(disk_pivot_refs(&path).is_empty());
    undo.undo_workbook(&mut wb, |_, _, _, _| true).expect("save must not block restoring the pivot");
    assert_eq!(wb.pivots[0].rect, rect);
    for _ in 0..2 {
        save(&mut wb);
        assert_eq!(disk_pivot_refs(&path), original);
    }
    undo.redo_workbook(&mut wb, |_, _, _, _| true).expect("save must not block redo");
    save(&mut wb);
    assert!(disk_pivot_refs(&path).is_empty());
    undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    save(&mut wb);
    assert_eq!(disk_pivot_refs(&path), original);
    assert_eq!(sheetcore::xlsx::load(&path).unwrap().pivots.len(), 1);
}

/// 保存之后又改了透视表定义，就是真正的冲突，结构撤销仍须拒绝且不改动工作簿。
#[test]
fn structural_undo_still_rejects_a_pivot_changed_after_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pivot.xlsx");
    let mut wb = Workbook::new_blank();
    add_saved_pivot_fixture(&mut wb);
    let mut undo = UndoStack::new();
    apply(&mut wb, &mut undo, Structural::InsertRows { at: 0, n: 2 });
    sheetcore::xlsx::save_atomic_with_receipt(&path, &wb).unwrap().apply_to(&mut wb);
    wb.pivots[0].spec.values[0].agg = Agg::Count;
    let live = wb.pivots.clone();
    assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
    assert_eq!(wb.pivots, live);
    assert_eq!(undo.depth(), (1, 0));
}
