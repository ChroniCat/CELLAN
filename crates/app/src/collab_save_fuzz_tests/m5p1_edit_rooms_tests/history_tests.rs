use super::*;
use sheetcore::structural::Structural;

type FilterView = (Value, Vec<u32>, Vec<u32>, (u32, u32, u32, u32), bool);

fn filter_view(wb: &Workbook) -> FilterView {
    let mut wb = wb.clone();
    sheetcore::formula::recalc_all_force(&mut wb);
    let sheet = wb.sheet(0);
    let filter = sheet.filter.as_ref().unwrap();
    (
        sheet.value(0, 8),
        sheet.hidden_rows.iter().copied().collect(),
        sheet.hidden_rows_user.iter().copied().collect(),
        filter.range,
        filter.has_any_active(),
    )
}

#[test]
fn m5p1_369_the_room_shows_the_rows_of_a_filter_column_dragged_out() {
    let env = environment("m5p1-369");
    let mut wb = Workbook::new_blank();
    let sheet = wb.sheet_mut(0);
    for (c, name) in ["金额", "核对", "备注"].into_iter().enumerate() {
        sheet.set(0, c as u32, text(name));
    }
    for (i, (amount, flag)) in [(100.0, "Y"), (200.0, "N"), (400.0, "Y"), (800.0, "N")].into_iter().enumerate() {
        sheet.set(i as u32 + 1, 0, number(amount));
        sheet.set(i as u32 + 1, 1, text(flag));
    }
    sheet.set(6, 0, number(1600.0));
    sheet.hidden_rows_user.insert(6);
    sheet.set(0, 8, formula("=SUBTOTAL(9,A2:A5)"));
    let mut filter = sheetcore::sort_filter::Filter::new(0, 0, 4, 2);
    filter.allows.insert(1, std::iter::once("Y".to_owned()).collect());
    sheet.filter = Some(filter);
    wb.sheet_mut(0).hidden_rows = wb.filtered_rows_for_sheet(0);
    sheetcore::formula::recalc_all_force(&mut wb);

    let shut: FilterView = (Value::Number(500.0), vec![2, 4], vec![6], (0, 0, 4, 2), true);
    let open: FilterView = (Value::Number(1500.0), vec![], vec![6], (0, 0, 4, 1), false);
    for actor in [0, 1] {
        let path = env.path(&format!("filter-{actor}.xlsx"));
        let mut apps = room(&path, &wb, &["甲"]);
        let check = |apps: &[Box<SheetApp>], expected: &FilterView, step: &str| {
            for a in apps {
                assert_eq!(&filter_view(&a.wb), expected, "操作人 {actor} {step}：{}", a.app.my_name);
            }
        };
        check(&apps, &shut, "开始");
        assert!(apps[actor].move_axis_headers(false, 1, 1, 5), "{}", apps[actor].status);
        settle(&mut apps, "移出筛选列");
        check(&apps, &open, "移出筛选列");
        apps[actor].apply_undo(false);
        settle(&mut apps, "撤销");
        check(&apps, &shut, "撤销");
        apps[actor].apply_undo(true);
        settle(&mut apps, "重做");
        assert_one_result(&path, &mut apps, "重做后保存");
        check(&apps, &open, "重做后保存");
        assert_eq!(filter_view(&reopened(&path)), open);
        close(apps);
    }
}

/// T covers A1:B5. B2 is a formula, the rest of B are numbers.
fn table_book(calculated: bool) -> Workbook {
    let mut wb = Workbook::new_blank();
    let sheet = wb.sheet_mut(0);
    for (r, (dept, amount)) in
        [("Dept", 0.0), ("North", 20.0), ("North", 15.0), ("South", 75.0), ("West", 80.0)].into_iter().enumerate()
    {
        sheet.set(r as u32, 0, text(dept));
        sheet.set(r as u32, 1, if r == 0 { text("Amt") } else { number(amount) });
    }
    sheet.set(1, 1, formula("=LEN(A2)+1"));
    sheet.tables.push(sheetcore::table::Table {
        name: "T".into(),
        display: "T".into(),
        range: (0, 0, 4, 1),
        columns: vec!["Dept".into(), "Amt".into()],
        column_ids: vec![1, 2],
        header_row: true,
        calculated_columns: if calculated {
            [("Amt".to_string(), "LEN([@Dept])+1".to_string())].into()
        } else {
            Default::default()
        },
        ..Default::default()
    });
    sheetcore::formula::recalc_all_force(&mut wb);
    wb
}

fn range(app: &SheetApp) -> (u32, u32, u32, u32) {
    app.wb.sheet(0).tables[0].range
}

#[test]
fn m5p1_661_a_row_insert_whose_template_changed_is_never_redone_with_two_formulas() {
    let env = environment("m5p1-661");
    for actor in [0, 1] {
        let path = env.path(&format!("insert-{actor}.xlsx"));
        let mut apps = room(&path, &table_book(false), &["甲"]);
        let other = 1 - actor;
        apps[actor].structural(Structural::InsertRows { at: 2, n: 1 });
        settle(&mut apps, "插行");
        let inserted = describe(&apps[0].wb);
        assert_eq!(apps[0].wb.sheet(0).formula_of(2, 1), Some("=LEN(A3)+1"));
        apps[actor].apply_undo(false);
        settle(&mut apps, "撤销");
        edit(&mut apps[other], 1, 1, "=LEN(A2)+2");
        settle(&mut apps, "对方改模板公式");
        let changed = describe(&apps[0].wb);

        apps[actor].apply_undo(true);
        let status = apps[actor].status.clone();
        settle(&mut apps, "重做");
        assert_one_result(&path, &mut apps, "模板变动后重做");
        assert_eq!(describe(&apps[0].wb), changed, "拒绝后保留当前状态");
        assert_eq!(apps[actor].undo.depth().1, 1, "重做步骤保留");
        assert!(status.contains("公式") && status.contains("重做"), "{status}");

        // Once the template is back, the kept step runs and can be undone again.
        edit(&mut apps[other], 1, 1, "=LEN(A2)+1");
        settle(&mut apps, "恢复模板公式");
        apps[actor].apply_undo(true);
        settle(&mut apps, "恢复后重做");
        assert_eq!(range(&apps[0]), (0, 0, 5, 1), "{}", apps[actor].status);
        assert_one_result(&path, &mut apps, "恢复后重做");
        assert_eq!(describe(&apps[0].wb), inserted);
        apps[actor].apply_undo(false);
        settle(&mut apps, "再次撤销");
        assert_eq!(range(&apps[0]), (0, 0, 4, 1));
        assert_one_result(&path, &mut apps, "再次撤销");
        close(apps);
    }
}

#[test]
fn m5p1_661_a_declared_column_formula_still_redoes_after_a_cell_changed() {
    let env = environment("m5p1-661-declared");
    let path = env.path("declared.xlsx");
    let mut apps = room(&path, &table_book(true), &["甲"]);
    apps[0].structural(Structural::InsertRows { at: 2, n: 1 });
    settle(&mut apps, "插行");
    apps[0].apply_undo(false);
    settle(&mut apps, "撤销");
    edit(&mut apps[1], 1, 1, "=LEN(A2)+2");
    settle(&mut apps, "改一格");
    apps[0].apply_undo(true);
    settle(&mut apps, "重做");
    let sheet = apps[1].wb.sheet(0);
    assert_eq!((sheet.tables[0].range, sheet.value(2, 1)), ((0, 0, 5, 1), Value::Number(1.0)));
    assert_eq!(sheet.formula_of(1, 1), Some("=LEN(A2)+2"));
    assert_one_result(&path, &mut apps, "计算列重做");
    apps[0].apply_undo(false);
    settle(&mut apps, "再次撤销");
    assert_eq!(range(&apps[1]), (0, 0, 4, 1));
    assert_one_result(&path, &mut apps, "计算列再次撤销");
    close(apps);
}

/// What one paste of a picture column leaves behind.
#[derive(Debug, PartialEq, Clone)]
struct Pasted {
    pictures: usize,
    formula: Option<String>,
    image_data: Option<std::sync::Arc<Vec<u8>>>,
    last: Value,
    validation: Vec<Vec<(u32, u32, u32, u32)>>,
    rules: Vec<Vec<(u32, u32, u32, u32)>>,
    notes: Vec<(u32, u32, String)>,
}

fn pasted(wb: &Workbook, last: u32) -> Pasted {
    let sheet = wb.sheet(0);
    let formula = sheet.formula_of(0, 0).map(|f| f.replace("_xlfn.DISPIMG(", "=DISPIMG("));
    let image_data = formula.as_ref().map(|_| {
        let ids = sheetcore::cell_images::formula_image_ids(wb);
        assert_eq!(ids.len(), 1);
        wb.cell_images.get(ids.iter().next().unwrap()).expect("引用的图片还在").data.clone()
    });
    Pasted {
        pictures: usize::from(formula.is_some()) * wb.cell_images.len(),
        formula,
        image_data,
        last: sheet.value(last, 0),
        validation: sheet.dv.iter().map(|v| v.ranges.clone()).collect(),
        rules: sheet.cf.blocks.iter().map(|b| b.ranges.clone()).collect(),
        notes: sheet.notes.iter().map(|(k, n)| (k.row, k.col, n.text.to_string())).collect(),
    }
}

/// Copies `rows` rows of a column with a picture in A1, a validation and a rule on A2 and a note on
/// A3 into a new workbook, then undoes the paste before the workbook is shared.
fn undone_picture_paste(rows: u32, filled: u32) -> (Box<SheetApp>, Pasted) {
    use sheetcore::cf::{CfBlock, CfKind, CfRule};
    use sheetcore::dv::{DataValidation, DvKind};
    let ctx = eframe::egui::Context::default();
    crate::clear_test_clipboard();
    let mut host = app();
    host.workspace.show_start = false;
    host.workspace.has_open_workbook = true;
    host.app.my_name = "H".into();
    manual_saves(&mut host);
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(2, 2, image::Rgba([63, 20, 100, 255]))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    host.insert_cell_image(sheetcore::cell_images::CellImage {
        data: std::sync::Arc::new(png.into_inner()),
        width: 2,
        height: 2,
        ext: "png".into(),
        alt: "前期".into(),
    })
    .unwrap();
    let sheet = host.wb.sheet_mut(0);
    for r in 1..filled {
        sheet.set(r, 0, number(f64::from(r % 10 + 1)));
    }
    sheet.dv.push(DataValidation {
        ranges: vec![(1, 0, 1, 0)],
        kind: DvKind::Whole,
        f1: "1".into(),
        f2: "10".into(),
        ..Default::default()
    });
    let at = CellRef { row: 2, col: 0 };
    sheet.notes.insert(at, sheetcore::notes::Note { r: 2, c: 0, text: "已核对".into(), author: "A".into() });
    sheet.notes_dirty = true;
    sheet.cf.dxfs.push(Default::default());
    sheet.cf.blocks.push(CfBlock {
        ranges: vec![(1, 0, 1, 0)],
        rules: vec![CfRule { priority: 1, stop: false, kind: CfKind::Expr { formula: "=A2>0".into(), dxf: 0 } }],
        pivot: false,
    });
    host.sel = (0, 0);
    host.sel_end = (rows - 1, 0);
    host.clip_copy(false, &ctx);
    let stamp = host.clipboard.clip_stamp.clone();
    host.new_document();
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.clip_paste(false, stamp);
    let full = pasted(&host.wb, filled - 1);
    assert_eq!(
        (full.pictures, full.validation.len(), full.rules.len(), full.notes.len()),
        (1, 1, 1, 1),
        "{rows}/{filled} 单机粘贴：{}",
        host.status
    );
    assert!(host.apply_undo(false), "{}", host.status);
    (host, full)
}

fn apply_picture_history(apps: &mut [Box<SheetApp>], redo: bool, what: &str) {
    assert!(apps.iter().all(|a| a.wb.sheet(0).formula_of(0, 0).is_some() != redo));
    assert!(apps[0].apply_undo(redo), "{what}：{}", apps[0].status);
    // A dense paste can still be on the wire after the sender's outbox drains.
    // Wait for A1 to change at every site. A paste need not change the coordinate epoch.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        pump(apps);
        if apps.iter().all(|a| a.wb.sheet(0).formula_of(0, 0).is_some() == redo) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{what} 重做={redo}，等待图片操作到达各端：{:?}",
            apps.iter().map(|a| (a.wb.sheet(0).formula_of(0, 0), &a.status)).collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(4));
    }
    settle(apps, what);
}

fn redo_in_a_new_room(env: &TestEnv, rows: u32, filled: u32) {
    let what = format!("{rows} 行，填 {filled} 行");
    let (mut host, full) = undone_picture_paste(rows, filled);
    let last = filled - 1;
    let path = env.path(&format!("picture-{rows}-{filled}.xlsx"));
    sheetcore::xlsx::save_atomic(&path, &host.wb).unwrap();
    host.wb.path = Some(path.clone());
    host.wb.dirty = false;
    host.start_host_auto(&path);
    let mut apps = vec![host];
    add_member(&path, &mut apps, "甲");
    let blank = pasted(&apps[0].wb, last);
    assert_eq!((blank.pictures, &blank.last), (0, &Value::Empty));

    for round in ["重做", "再次重做"] {
        apply_picture_history(&mut apps, true, &what);
        for a in &apps {
            assert_eq!(pasted(&a.wb, last), full, "{what} {round}：{} {}", a.app.my_name, apps[0].status);
        }
        assert_one_result(&path, &mut apps, &what);
        assert_eq!(pasted(&reopened(&path), last), full, "{what} {round}：重开的文件");
        assert_eq!(pasted(&apps.last().unwrap().wb, last), full, "{what} {round}：后加入者");
        apply_picture_history(&mut apps, false, &what);
        for a in &apps {
            assert_eq!(pasted(&a.wb, last), blank, "{what} 撤销：{} {}", a.app.my_name, apps[0].status);
        }
    }
    close(apps);
}

#[test]
fn m5p1_360_redoing_a_picture_paste_in_a_room_restores_all_of_it() {
    let env = environment("m5p1-360");
    for (rows, filled) in [(30_000, 3), (3, 3)] {
        redo_in_a_new_room(&env, rows, filled);
    }
}

#[test]
fn m5p1_360_both_storage_sizes_of_a_picture_paste_redo_alike() {
    let env = environment("m5p1-360-size");
    for rows in [16_385, 16_384] {
        redo_in_a_new_room(&env, rows, rows);
    }
}
