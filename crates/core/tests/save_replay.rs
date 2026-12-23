use sheetcore::{Cell, Sheet, Value, Workbook, xlsx, structural::{apply_structural_wb, Structural}};
use std::path::{Path, PathBuf};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("native_save_replay_{}_{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn file(&self, name: &str) -> PathBuf { self.0.join(name) }
}
impl Drop for Fixture { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
fn number(n: f64) -> Cell { Cell { value: Value::Number(n), formula: None } }
fn save(path: &Path, wb: &mut Workbook) {
    xlsx::save_atomic_with_receipt(path, wb).unwrap().apply_to(wb);
    wb.path = Some(path.to_owned());
}
fn xml(path: &Path, part: &str) -> String {
    String::from_utf8(sheetcore::fixups::read_part_file(path, part).unwrap()).unwrap()
}
const PNG: &[u8] = &[0x89,0x50,0x4e,0x47,0x0d,0x0a,0x1a,0x0a,0,0,0,0x0d,0x49,0x48,0x44,0x52,0,0,0,1,0,0,0,1,8,4,0,0,0,0xb5,0x1c,0x0c,2,0,0,0,0x0b,0x49,0x44,0x41,0x54,0x78,0xda,0x63,0xfc,0xff,0x1f,0,3,3,2,0,0xef,0xb2,0x47,0x9b,0,0,0,0,0x49,0x45,0x4e,0x44,0xae,0x42,0x60,0x82];

#[test]
fn first_save_receipt_preserves_a_picture_inserted_before_later_saves() {
    let f = Fixture::new();
    let path = f.file("pictures.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, number(1.));
    save(&path, &mut wb);
    assert!(wb.sheets[0].source_part.is_some());
    let before = std::fs::read(&path).unwrap();
    let anchor = (0, 1, 2, 3);
    wb.sheets[0].pictures.push(sheetcore::pic::Picture {
        rect: anchor,
        part: sheetcore::pic_write::memory_part(PNG, "png"),
        data: Some(std::sync::Arc::new(PNG.to_vec())),
        ext: "png".into(),
        name: "图片 1".into(),
        ..Default::default()
    });
    wb.sheets[0].pictures_dirty = true;
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let assert_picture = |path: &Path| {
        let saved = xlsx::load(path).unwrap();
        let pictures = &saved.sheets[0].pictures;
        assert_eq!(pictures.len(), 1);
        assert_eq!(pictures[0].rect, anchor);
        assert_eq!(sheetcore::fixups::read_part_file(path, &pictures[0].part).unwrap(), PNG);
    };
    for _ in 0..3 {
        save(&path, &mut wb);
        assert_picture(&path);
    }
    let copy = f.file("save-as.xlsx");
    save(&copy, &mut wb);
    save(&copy, &mut wb);
    assert_picture(&copy);
}

#[test]
fn picture_added_to_disk_after_first_receipt_survives_a_conflicting_save() {
    let f = Fixture::new();
    let path = f.file("shared-picture.xlsx");
    let mut wb = Workbook::new_blank();
    save(&path, &mut wb);
    sheetcore::pic_write::insert_picture(&path, "Sheet1", PNG, "png", 0, 1).unwrap();
    let external = std::fs::read(&path).unwrap();

    wb.sheets[0].set(0, 0, number(42.));
    let error = xlsx::save_atomic_with_receipt(&path, &wb).unwrap_err();
    assert!(error.to_string().contains("其他进程"), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), external);
    let disk = xlsx::load(&path).unwrap();
    assert_eq!(disk.sheets[0].pictures.len(), 1);
    assert_eq!(sheetcore::fixups::read_part_file(&path, &disk.sheets[0].pictures[0].part).unwrap(), PNG);
    assert_eq!(disk.sheets[0].value(0, 0), Value::Empty);

    let copy = f.file("local-copy.xlsx");
    save(&copy, &mut wb);
    let local = xlsx::load(&copy).unwrap();
    assert_eq!(local.sheets[0].value(0, 0), Value::Number(42.));
    assert!(local.sheets[0].pictures.is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), external);
}

#[test]
fn chart_receipt_keeps_changes_made_after_the_save_snapshot() {
    use sheetcore::{chart_write, charts, Sheet};
    let f = Fixture::new();
    let path = f.file("in-flight-charts.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("Forecast"));
    for sheet in &mut wb.sheets {
        sheet.set(1, 0, number(1.));
        sheet.set(1, 1, number(10.));
        sheet.set(2, 1, number(20.));
    }
    save(&path, &mut wb);
    for sheet in &wb.sheets {
        let chart = chart_write::chart_from_selection(
            sheet, &sheet.name, (0, 0, 2, 1), "Income", charts::ChartKind::Column,
        );
        chart_write::insert_chart(&path, &sheet.name, &chart).unwrap();
    }
    let mut live = xlsx::load(&path).unwrap();
    let insert = Structural::InsertRows { at: 1, n: 1 };
    apply_structural_wb(&mut live, 0, &insert);
    let snapshot = live.clone();
    apply_structural_wb(&mut live, 0, &insert);
    apply_structural_wb(&mut live, 1, &insert);
    live.sheets[0].charts[0].anchor.0 += 1;
    let expected: Vec<_> = live.sheets.iter().map(|sheet| {
        let chart = &sheet.charts[0];
        (chart.series[0].val_ref.clone(), chart.anchor)
    }).collect();
    let receipt = xlsx::save_atomic_with_receipt(&path, &snapshot).unwrap();
    receipt.apply_to(&mut live);
    for sheet in &live.sheets {
        assert!(sheet.charts_dirty);
        assert!(!sheet.charts[0].ref_fixes.is_empty());
    }
    save(&path, &mut live);
    let back = xlsx::load(&path).unwrap();
    for (sheet, (reference, anchor)) in back.sheets.iter().zip(&expected) {
        let chart = &sheet.charts[0];
        assert_eq!(chart.series[0].val_ref.replace('\'', ""), reference.replace('\'', ""));
        assert_eq!(&chart.anchor, anchor);
    }
    assert!(live.sheets.iter().all(|s| !s.charts_dirty && s.charts[0].ref_fixes.is_empty()));
}

#[test]
fn receipt_matches_identity_after_rename_reorder_delete_and_edits() {
    let f = Fixture::new();
    let path = f.file("in-flight.xlsx");
    let mut live = Workbook::new_blank();
    live.sheets[0].set(0, 0, number(1.));
    live.sheets[0].set(1, 0, number(2.));
    live.sheets.push(Sheet::new("Removed"));
    let snapshot = live.clone();
    assert!(sheetcore::sheet_ops::rename_sheet(&mut live, 0, "Renamed"));
    assert!(sheetcore::sheet_ops::delete_sheet(&mut live, 1));
    assert!(sheetcore::sheet_ops::insert_sheet(&mut live, 0, Sheet::new("Sheet1")));
    live.sheets[1].set(0, 0, Cell::default());
    apply_structural_wb(&mut live, 1, &Structural::InsertRows { at: 1, n: 1 });
    let receipt = xlsx::save_atomic_with_receipt(&path, &snapshot).unwrap();
    receipt.apply_to(&mut live);
    live.path = Some(path.clone());
    assert!(live.sheets[0].source_part.is_none(), "new name reuse must not inherit a saved part");
    assert_eq!(live.sheets[1].source_part, sheetcore::patch::sheet_targets(&path).unwrap().get("Sheet1").cloned());
    assert!(live.dirty);
    assert!(live.sheets[1].cleared.contains(&sheetcore::model::CellRef::new(0, 0)));
    for _ in 0..2 {
        save(&path, &mut live);
        let back = xlsx::load(&path).unwrap();
        assert_eq!(back.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["Sheet1", "Renamed"]);
        assert_eq!(back.sheets[1].value(0, 0), Value::Empty);
        assert_eq!(back.sheets[1].value(1, 0), Value::Empty);
        assert_eq!(back.sheets[1].value(2, 0), Value::Number(2.));
        assert_eq!(back.sheets[0].value(0, 0), Value::Empty);
    }
}

fn pivot_source(path: &Path) -> String {
    let part = sheetcore::fixups::parts(path).into_iter().find(|p| p.contains("pivotCacheDefinition") && p.ends_with(".xml")).unwrap();
    xml(path, &part).split("<worksheetSource").nth(1).unwrap().split("/>").next().unwrap().to_string()
}
fn make_simple_pivot(wb: &Workbook, anchor: (u32, u32)) -> sheetcore::pivot_engine::PivotTableModel {
    let spec = sheetcore::pivot_multi::PivotSpec2 {
        source: (0, 0, 3, 1),
        rows: vec![sheetcore::pivot_multi::AxisField::plain(0)],
        cols: Vec::new(),
        values: vec![sheetcore::pivot_multi::ValueField {
            col: 1,
            agg: sheetcore::pivot::Agg::Sum,
            label: None,
            show_as: sheetcore::pivot_multi::ShowAs::Normal,
            base: None,
        }],
        filters: Vec::new(),
        layout: sheetcore::pivot_multi::PivotLayout::default(),
    };
    let mut model = sheetcore::pivot_engine::PivotTableModel::new(
        "PT1".into(),
        wb.sheets[0].name.clone(),
        Some(wb.sheets[0].identity),
        0,
        anchor,
        spec,
    );
    let computed = sheetcore::pivot_engine::compute_table(&wb.sheets[0], &model);
    model.rect = (anchor.0, anchor.1, anchor.0 + 4, anchor.1 + 1);
    model.last_meta = computed.meta;
    model
}
fn pivot_book(path: &Path) -> Workbook {
    let mut wb = Workbook::new_blank();
    for r in 0..4 { wb.sheets[0].set(r, 0, number(r as f64)); wb.sheets[0].set(r, 1, number(10.)); }
    save(path, &mut wb);
    let model = make_simple_pivot(&wb, (6, 0));
    sheetcore::pivot_xml::attach_model_wb(path, &wb, &model).unwrap();
    xlsx::load(path).unwrap()
}

#[test]
fn pivot_shifts_replay_from_imported_base_across_save_save_as_and_undo() {
    let f = Fixture::new();
    let path = f.file("pivot.xlsx");
    let mut wb = pivot_book(&path);
    let before = wb.clone();
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 1 });
    for _ in 0..3 {
        save(&path, &mut wb);
        assert!(pivot_source(&path).contains("ref=\"A2:B5\""));
    }
    assert!(sheetcore::sheet_ops::rename_sheet(&mut wb, 0, "Renamed"));
    let copy = f.file("pivot-copy.xlsx");
    save(&copy, &mut wb);
    assert!(pivot_source(&copy).contains("sheet=\"Renamed\""));
    assert!(pivot_source(&copy).contains("ref=\"A2:B5\""));
    // Undo uses the complete logical journal, even after an earlier save.
    wb.sheets[0] = before.sheets[0].clone();
    wb.pivot_shifts = before.pivot_shifts.clone();
    // A real undo restores the report together with its journal.
    wb.pivots = before.pivots.clone();
    save(&copy, &mut wb);
    assert!(pivot_source(&copy).contains("ref=\"A1:B4\""));
    assert!(pivot_source(&copy).contains("sheet=\"Sheet1\""));
    let mut reopened = xlsx::load(&copy).unwrap();
    apply_structural_wb(&mut reopened, 0, &Structural::DeleteRows { at: 1, n: 1 });
    for _ in 0..2 {
        save(&copy, &mut reopened);
        assert!(pivot_source(&copy).contains("ref=\"A1:B3\""));
    }
}

#[test]
fn newly_created_pivot_sources_do_not_drift_across_repeated_saves() {
    // This checks source-coordinate replay only. Registration of newly attached
    // pivots in an already-saved package has separate, pre-existing limitations.
    for save_empty_first in [false, true] {
        let f = Fixture::new();
        let path = f.file("new-pivot.xlsx");
        let mut wb = Workbook::new_blank();
        for r in 0..4 { wb.sheets[0].set(r, 0, number(r as f64)); wb.sheets[0].set(r, 1, number(10.)); }
        if save_empty_first { save(&path, &mut wb); wb = xlsx::load(&path).unwrap(); }
        let model = make_simple_pivot(&wb, (6, 0));
        wb.pivots.push(model);
        save(&path, &mut wb);
        assert!(pivot_source(&path).contains("ref=\"A1:B4\""));
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 1 });
        for _ in 0..3 {
            save(&path, &mut wb);
            assert!(pivot_source(&path).contains("ref=\"A2:B5\""));
        }
    }
}

#[test]
fn sheet_insertions_keep_print_scopes_and_workbook_extensions() {
    for index in 0..=2 {
        let f = Fixture::new();
        let path = f.file("print.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Second"));
        for (i, sheet) in wb.sheets.iter_mut().enumerate() {
            sheet.set(0, 0, number(i as f64));
            sheet.page.print_area = Some((i as u32 * 3, 0, i as u32 * 3 + 2, 2));
            sheet.page.title_rows = Some((0, i as u32));
            sheet.page_dirty = true;
        }
        save(&path, &mut wb);
        sheetcore::patch::rewrite_zip(&path, |name, bytes| {
            if name != "xl/workbook.xml" { return bytes; }
            String::from_utf8(bytes).unwrap().replace("</workbook>", "<extLst><ext uri=\"save-replay-marker\"><marker xmlns=\"urn:test\"/></ext></extLst></workbook>").into_bytes()
        }).unwrap();
        let mut wb = xlsx::load(&path).unwrap();
        assert!(sheetcore::sheet_ops::insert_sheet(&mut wb, index, Sheet::new("Inserted")));
        for _ in 0..2 {
            save(&path, &mut wb);
            let back = xlsx::load(&path).unwrap();
            assert!(xml(&path, "xl/workbook.xml").contains("save-replay-marker"));
            for sheet in &back.sheets {
                let expected = match sheet.name.as_str() { "Sheet1" => Some((0, 0, 2, 2)), "Second" => Some((3, 0, 5, 2)), _ => None };
                assert_eq!(sheet.page.print_area, expected, "scope for {}", sheet.name);
            }
        }
    }
}

#[test]
fn new_default_and_duplicated_sheets_have_distinct_identities() {
    let mut wb = Workbook::new_blank();
    let id = wb.sheets[0].identity;
    assert_eq!(wb.clone().sheets[0].identity, id, "snapshot retains identity");
    assert_ne!(Sheet::default().identity, Sheet::default().identity);
    let mut copy = wb.sheets[0].clone();
    copy.name = "Copy".into();
    copy.source_part = Some("xl/worksheets/sheet1.xml".into());
    assert!(sheetcore::sheet_ops::insert_sheet(&mut wb, 1, copy));
    assert_ne!(wb.sheets[1].identity, id);
    assert!(wb.sheets[1].source_part.is_none());
}

#[test]
fn large_multi_sheet_quote_prefix_and_shrink_save_is_fast() {
    let f = Fixture::new();
    let path = f.file("汇总附表_回归.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "货柜".into();
    let mut sh_vendor = Sheet::new("按供应商");
    let mut sh_cust = Sheet::new("客户清单");

    let mut st_quote_shrink = wb.styles.get(0).clone();
    st_quote_shrink.shrink_to_fit = true;
    let sid_qs = wb.styles.intern(st_quote_shrink);
    wb.styles.set_quote(sid_qs, true);

    for r in 0..3_500u32 {
        let sh = &mut wb.sheets[0];
        sh.set(
            r,
            1,
            Cell {
                value: Value::Text(format!("愉悦-YK{r:04}").into()),
                formula: None,
            },
        );
        sh.set(
            r,
            2,
            Cell {
                value: Value::Text(format!("28526{r:04}").into()),
                formula: None,
            },
        );
        sh.set_style(r, 2, sid_qs);
        sh.row_levels.insert(r, 1);
    }
    wb.sheets[0].layout_dirty = true;

    for r in 0..2_000u32 {
        sh_vendor.set(
            r,
            1,
            Cell {
                value: Value::Text(format!("供应商-{r}").into()),
                formula: None,
            },
        );
        sh_vendor.set(r, 3, number(r as f64 * 10.0));
        sh_cust.set(
            r,
            0,
            Cell {
                value: Value::Text(format!("客户-{r}").into()),
                formula: None,
            },
        );
    }
    wb.sheets.push(sh_vendor);
    wb.sheets.push(sh_cust);

    // 首次落盘建立基准包
    save(&path, &mut wb);

    // 重新加载后仅改冻结窗格/列宽（零单元格编辑直通路径）
    let mut wb = xlsx::load(&path).unwrap();
    wb.sheets[0].freeze = Some((11, 2));
    wb.sheets[0].freeze_dirty = true;
    let t_fast = std::time::Instant::now();
    save(&path, &mut wb);
    let fast_elapsed = t_fast.elapsed();
    assert!(
        fast_elapsed.as_millis() < 2_500,
        "零单元格改动的保存应走直通基准快路径，实际耗时 {fast_elapsed:?}"
    );

    // 重新加载后修改单张表单元格并保存（含未改大表跳过 + O(N) quotePrefix/shrinkToFit/outline）
    let mut wb = xlsx::load(&path).unwrap();
    wb.sheets[0].set(202, 2, Cell { value: Value::Text("999888777".into()), formula: None });
    wb.sheets[0].set_style(202, 2, sid_qs);
    wb.sheets[0].layout_dirty = true;
    let t_edit = std::time::Instant::now();
    save(&path, &mut wb);
    let edit_elapsed = t_edit.elapsed();
    assert!(
        edit_elapsed.as_secs_f64() < 8.0,
        "多表数千行带 quotePrefix/shrinkToFit/分级 的保存应在秒级完成（Debug 模式），实际耗时 {edit_elapsed:?}"
    );

    let reopened = xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheets[0].freeze, Some((11, 2)));
    assert_eq!(reopened.sheets[0].value(202, 2).display(), "999888777");
    assert_eq!(reopened.sheets[1].value(1999, 3), Value::Number(19990.0));
    let re_sid = reopened.sheets[0].style_of(100, 2);
    assert!(reopened.styles.quote_of(re_sid), "quotePrefix 必须完整保真");
    assert!(reopened.styles.get(re_sid).shrink_to_fit, "shrinkToFit 必须完整保真");
}

/// Host inserts a row above the pivot source and saves D0 -> D1.
fn host_shifts_pivot_source(path: &Path) -> (Workbook, Workbook, sheetcore::sync::OoxmlSaveRevision) {
    let mut host = pivot_book(path);
    let mut guest = xlsx::load(path).unwrap();
    let previous = host.package_digest_for_current_path().unwrap();
    for wb in [&mut host, &mut guest] {
        apply_structural_wb(wb, 0, &Structural::InsertRows { at: 0, n: 1 });
    }
    save(path, &mut host);
    assert!(pivot_source(path).contains("ref=\"A2:B5\""));
    let saved = host.package_digest_for_current_path().unwrap();
    (host, guest, sheetcore::sync::OoxmlSaveRevision { previous, saved })
}

#[test]
fn shared_guest_takeover_saves_keep_pivot_source_after_host_row_insert() {
    for full_rewrite in [false, true] {
        let f = Fixture::new();
        let path = f.file("takeover-pivot.xlsx");
        let (_, mut guest, revision) = host_shifts_pivot_source(&path);
        assert!(if full_rewrite {
            guest.rebase_shared_ooxml_disk_base(revision.saved, Some(revision.previous))
        } else {
            guest.accept_shared_ooxml_revision(revision)
        });
        for n in 0..3 {
            guest.sheets[0].set(20 + n, 5, number(1.));
            save(&path, &mut guest);
            assert!(pivot_source(&path).contains("ref=\"A2:B5\""), "full_rewrite={full_rewrite} save={n}");
        }
        apply_structural_wb(&mut guest, 0, &Structural::InsertRows { at: 0, n: 2 });
        save(&path, &mut guest);
        assert!(pivot_source(&path).contains("ref=\"A4:B7\""), "full_rewrite={full_rewrite}");
        assert_eq!(xlsx::load(&path).unwrap().pivots[0].spec.source, (3, 0, 6, 1));
    }
}

#[test]
fn shared_guest_opening_saved_copy_does_not_replay_host_pivot_shifts() {
    let f = Fixture::new();
    let path = f.file("late-pivot.xlsx");
    let (host, ..) = host_shifts_pivot_source(&path);
    // The guest opens the host's saved bytes, then the snapshot installs the room journal.
    let mut guest = xlsx::load(&path).unwrap();
    guest.pivot_shifts.clone_from(&host.pivot_shifts);
    for n in 0..2 {
        guest.sheets[0].set(20 + n, 5, number(1.));
        save(&path, &mut guest);
        assert!(pivot_source(&path).contains("ref=\"A2:B5\""), "save={n}");
    }
    apply_structural_wb(&mut guest, 0, &Structural::DeleteRows { at: 0, n: 1 });
    save(&path, &mut guest);
    assert!(pivot_source(&path).contains("ref=\"A1:B4\""));
}

#[test]
fn whole_column_pivot_source_follows_columns_and_keeps_its_spelling() {
    for (text, inserted_rows, inserted_col) in [
        ("A:B", "A:B", "B:C"),
        ("$A$1:$B$1048576", "$A$1:$B$1048576", "B1:C1048576"),
    ] {
        let f = Fixture::new();
        let path = f.file("whole-columns.xlsx");
        pivot_book(&path);
        sheetcore::patch::rewrite_zip(&path, |name, bytes| {
            if !name.contains("pivotCacheDefinition") || !name.ends_with(".xml") { return bytes; }
            String::from_utf8(bytes).unwrap().replace("ref=\"A1:B4\"", &format!("ref=\"{text}\"")).into_bytes()
        }).unwrap();
        for (op, want) in [
            (Structural::InsertRows { at: 0, n: 1 }, inserted_rows),
            (Structural::InsertCols { at: 0, n: 1 }, inserted_col),
        ] {
            let mut wb = xlsx::load(&path).unwrap();
            assert!(wb.pivots[0].options.source_whole_columns);
            apply_structural_wb(&mut wb, 0, &op);
            let out = f.file("whole-columns-out.xlsx");
            save(&out, &mut wb);
            let got = pivot_source(&out);
            assert!(got.contains(&format!("ref=\"{want}\"")), "{text}: {got}");
        }
    }
}
