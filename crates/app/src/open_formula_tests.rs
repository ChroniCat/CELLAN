//! Open on-disk OOXML through the same worker and egui update loop used by the desktop app.

pub(crate) mod recalc_receipts;

use super::*;
use crate::test_env::TestEnv;
use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

const COMPLETED: &str = r#"<calcPr calcId="191029"/>"#;
const FORCE_FULL: &str = r#"<calcPr calcId="191029" fullCalcOnLoad="1"/>"#;
const MANUAL: &str = r#"<calcPr calcMode="manual" calcId="191029" fullCalcOnLoad="1"/>"#;
const TIMES_TWO: &str = "<f>A1*2</f>";
const LEGACY_TEXT: &str = "legacy cache";
const RECALCULATED_TEXT: &str = "new";

fn write_fixture(
    path: &Path,
    calc_pr: &str,
    formula: &str,
    b_cache: Option<i32>,
    c_cache: i32,
    rows: u32,
) {
    // Preserve a real Excel package's content types, part relationships and styles.
    std::fs::write(
        path,
        include_bytes!("../../core/tests/fixtures/release-192/uncalculated.xlsx"),
    )
    .unwrap();
    let workbook =
        String::from_utf8(sheetcore::xlsx::read_part(path, "xl/workbook.xml").unwrap()).unwrap();
    let original_calc_pr = r#"<calcPr calcId="124519" fullCalcOnLoad="1"/>"#;
    assert!(workbook.contains(original_calc_pr));
    let workbook = workbook.replace(original_calc_pr, calc_pr);
    let cached_value = b_cache.map(|n| format!("<v>{n}</v>")).unwrap_or_default();
    // Excel 2021 lacks TEXTBEFORE, so IFERROR legitimately caches the fallback.
    // On recalculation CELLAN returns the prefix, independent of the Windows currency settings.
    let mut sheet = format!(
        r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
          <dimension ref="A1:D{rows}"/>
          <sheetData>
            <row r="1">
              <c r="A1"><v>20123</v></c>
              <c r="B1">{formula}{cached_value}</c>
              <c r="C1"><f>B1+1</f><v>{c_cache}</v></c>
              <c r="D1" t="str"><f>IFERROR(_xlfn.TEXTBEFORE("new result"," "),"{LEGACY_TEXT}")</f><v>{LEGACY_TEXT}</v></c>
            </row>"#
    );
    for row in 2..=rows {
        write!(
            sheet,
            r#"<row r="{row}"><c r="A{row}"><f>3+8</f><v>-10</v></c></row>"#
        )
        .unwrap();
    }
    sheet.push_str("</sheetData></worksheet>");
    for (part, xml) in [
        ("xl/workbook.xml", workbook),
        ("xl/worksheets/sheet1.xml", sheet),
    ] {
        sheetcore::patch::append_entry(path, part, xml.as_bytes()).unwrap();
    }
}

fn start_open(path: &Path) -> (Box<SheetApp>, egui::Context) {
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.open_any(path.to_owned());
    (app, ctx)
}

fn frame(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) -> Vec<String> {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1440.0, 900.0),
        )),
        events,
        ..Default::default()
    };
    let mut native_frame = eframe::Frame::_new_kittest();
    let out = ctx.run(input, |ctx| {
        eframe::App::update(app, ctx, &mut native_frame)
    });
    fn collect(shape: &egui::Shape, texts: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, texts)),
            _ => {}
        }
    }
    let mut texts = Vec::new();
    for clipped in &out.shapes {
        collect(&clipped.shape, &mut texts);
    }
    texts
}

fn settle(app: &mut SheetApp, ctx: &egui::Context, path: &Path) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let texts = frame(app, ctx, vec![]);
        if app.wb.path.as_deref() == Some(path)
            && app.tasks.open_rx.is_none()
            && !app.tasks.busy
            && app.doc.calc.bg_recalc_rx.is_none()
            && (app.doc.calc.manual_calc || !app.tasks.recalc_pending())
        {
            return texts;
        }
        assert!(
            Instant::now() < deadline,
            "工作簿未完成打开或重算：{}",
            app.status
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

// Hold the second message so the first display can be inspected even on a fast machine.
fn hold_calculation_result(
    app: &mut SheetApp,
) -> (
    std::sync::mpsc::Receiver<OpenMsg>,
    std::sync::mpsc::Sender<OpenMsg>,
) {
    let worker = app.tasks.open_rx.take().unwrap();
    let (deliver, inbox) = std::sync::mpsc::channel();
    app.tasks.open_rx = Some(inbox);
    let loaded = worker.recv_timeout(Duration::from_secs(120)).unwrap();
    assert!(matches!(loaded, OpenMsg::Loaded(..)));
    deliver.send(loaded).unwrap();
    (worker, deliver)
}

fn deliver_calculation(
    worker: std::sync::mpsc::Receiver<OpenMsg>,
    deliver: std::sync::mpsc::Sender<OpenMsg>,
) {
    let result = worker.recv_timeout(Duration::from_secs(120)).unwrap();
    assert!(matches!(result, OpenMsg::Recalced(..)));
    deliver.send(result).unwrap();
}

fn check_row(app: &SheetApp, b: &str, c: &str, witness: &str) {
    assert_eq!(app.wb.display_cell(0, 0, 1), b, "B1");
    assert_eq!(app.wb.display_cell(0, 0, 2), c, "C1");
    assert_eq!(app.wb.display_cell(0, 0, 3), witness, "D1");
}

#[test]
fn completed_xlsx_reuses_cached_results() {
    let env = TestEnv::new("open-formula-reuse");
    let path = env.path("complete.xlsx");
    write_fixture(&path, COMPLETED, TIMES_TWO, Some(40_246), 40_247, 1);
    let (mut app, ctx) = start_open(&path);
    let texts = settle(&mut app, &ctx, &path);
    check_row(&app, "40246", "40247", LEGACY_TEXT);
    assert!(texts.iter().any(|s| s == LEGACY_TEXT));
    assert!(!app.wb.dirty);
}

#[cfg(test)]
fn add_offline_rate(path: &Path) {
    // Add Excel's saved copy of Rates!A1 to the external SUPBOOK. CELLAN's fresh
    // writer emits the reference and cached formula result, but no XCT/CRN.
    let mut stream = sheetcore::cfb::read_workbook_stream_file(path).unwrap();
    let mut cache = vec![0x59, 0, 4, 0, 1, 0, 0, 0, 0x5a, 0, 13, 0, 0, 0, 0, 0, 1];
    cache.extend_from_slice(&42.0f64.to_le_bytes());
    let mut offset = 0;
    loop {
        let tag = u16::from_le_bytes(stream[offset..offset + 2].try_into().unwrap());
        let len = usize::from(u16::from_le_bytes(stream[offset + 2..offset + 4].try_into().unwrap()));
        let body = offset + 4;
        offset = body + len;
        if tag == 0x0085 { // The worksheet moves when its globals grow.
            let start = u32::from_le_bytes(stream[body..body + 4].try_into().unwrap());
            stream[body..body + 4].copy_from_slice(&(start + cache.len() as u32).to_le_bytes());
        }
        if tag == 0x01ae && len > 4 {
            stream.splice(offset..offset, cache);
            break;
        }
        assert_ne!(tag, 0x000a, "missing external SUPBOOK");
    }
    sheetcore::ole_write::write(path, &stream).unwrap();
}

#[test]
fn preserved_biff_reference_opens_offline_with_its_saved_result() {
    let env = TestEnv::new("open-xls-offline-reference");
    let path = env.path("linked.xls");
    let mut book = Workbook::new_blank();
    book.path = Some(path.clone());
    book.links.push(sheetcore::xlinks::ExternalBook {
        index: 1,
        target: "rates.xls".into(),
        sheets: vec!["Rates".into()],
        ..Default::default()
    });
    for (col, formula, saved) in [(0, "='[rates.xls]Rates'!$A$1", 42.0), (1, "=A1+1", 43.0)] {
        book.sheets[0].set(0, col, Cell {
            formula: Some(formula.into()),
            value: Value::Number(saved),
        });
    }
    book.sheets[0].set(0, 2, Cell { value: Value::Number(12.25), formula: None });
    book.sheets[0].set(0, 3, Cell {
        formula: Some("=B1+C1".into()),
        value: Value::Number(55.25),
    });
    book.mark_recalc_synced();
    sheetcore::xls_write::write(&path, &book).unwrap();
    let no_inputs = env.path("no-offline-inputs.xls");
    std::fs::copy(&path, &no_inputs).unwrap();
    let (mut retained, _) = sheetcore::xlsx::load_diag(&no_inputs).unwrap();
    retained.sheets[0].set(0, 2, Cell { value: Value::Number(14.25), formula: None });
    sheetcore::xlsx::save_atomic(&no_inputs, &retained).unwrap();
    {
        let (mut app, ctx) = start_open(&no_inputs);
        settle(&mut app, &ctx, &no_inputs);
        assert!(!app.doc.load.show_load_diag && app.wb.calc_pending);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(42.0));
        assert_eq!(app.wb.sheets[0].value(0, 3), Value::Number(55.25));
        assert!(app.status.contains("尚未重算"), "{}", app.status);
    }
    add_offline_rate(&path);
    let original = std::fs::read(&path).unwrap();
    let (mut app, ctx) = start_open(&path);
    settle(&mut app, &ctx, &path);
    assert!(app.wb.load_incomplete && !app.doc.load.show_load_diag);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(42.0));
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(43.0));
    assert_eq!(std::fs::read(&path).unwrap(), original);
    drop(app);

    // An in-place value edit invalidates the file's calculation ID. The next open
    // must recalculate the local total using the offline source value.
    let (mut retained, _) = sheetcore::xlsx::load_diag(&path).unwrap();
    retained.sheets[0].set(0, 2, Cell { value: Value::Number(14.25), formula: None });
    sheetcore::xlsx::save_atomic(&path, &retained).unwrap();
    let (mut app, ctx) = start_open(&path);
    settle(&mut app, &ctx, &path);
    assert!(!app.doc.load.show_load_diag);
    assert_eq!(app.wb.links.len(), 1);
    assert_eq!(app.wb.links[0].cache.get(&(0, 0, 0)), Some(&Value::Number(42.0)));
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(42.0));
    assert_eq!(app.wb.sheets[0].value(0, 3), Value::Number(57.25));
    // Subsequent full recalculation must reuse cached external values rather than turning into #REF!.
    sheetcore::formula::recalc_all(&mut app.wb);
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(42.0));
    assert_eq!(app.wb.sheets[0].value(0, 3), Value::Number(57.25));
}

#[test]
fn preserved_biff_reference_rechecks_local_formulas_after_in_place_edit() {
    let env = TestEnv::new("open-xls-recheck-reference");
    let path = env.path("add-in.xls");
    let mut book = Workbook::new_blank();
    book.sheets[0].set(0, 0, Cell { value: Value::Number(12.25), formula: None });
    book.sheets[0].set(0, 1, Cell {
        formula: Some("=IFERROR(A1*2,0)".into()),
        value: Value::Number(24.5),
    });
    book.mark_recalc_synced();
    sheetcore::xls_write::write(&path, &book).unwrap();
    let (mut retained, diag) = sheetcore::xlsx::load_diag(&path).unwrap();
    assert!(sheetcore::xlsx::is_preserved_biff_reference_warning(&retained, &diag));
    retained.sheets[0].set(0, 0, Cell { value: Value::Number(14.25), formula: None });
    sheetcore::xlsx::save_atomic(&path, &retained).unwrap();
    let (mut app, ctx) = start_open(&path);
    settle(&mut app, &ctx, &path);
    assert!(!app.doc.load.show_load_diag);
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(28.5));
}

#[test]
fn unchanged_local_link_keeps_independent_cache_after_refresh() {
    let env = TestEnv::new("open-formula-unchanged-link");
    let mut source = Workbook::new_blank();
    source.sheets[0].name = "Source".into();
    source.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(20_123.0),
            formula: None,
        },
    );
    sheetcore::xlsx::save(&env.path("inputs.xlsx"), &source).unwrap();

    let path = env.path("linked.xlsx");
    write_fixture(
        &path,
        COMPLETED,
        "<f>[1]Source!A1*2</f>",
        Some(40_246),
        40_247,
        1,
    );
    let mut link = sheetcore::xlinks::ExternalBook {
        index: 1,
        target: "inputs.xlsx".into(),
        sheets: vec!["Source".into()],
        ..Default::default()
    };
    link.cache.insert((0, 0, 0), Value::Number(20_123.0));
    // A successful unchanged refresh also compacts unused external source values.
    link.cache.insert((0, 1, 0), Value::Number(999.0));
    sheetcore::xlinks::ensure_parts(&path, &[link]).unwrap();
    assert_eq!(sheetcore::xlinks::read(&path)[0].cache.len(), 2);

    let (mut app, ctx) = start_open(&path);
    settle(&mut app, &ctx, &path);
    let link = &app.wb.links[0];
    assert_eq!(
        link.cache.len(),
        1,
        "后台应已读取本地来源并回写核对后的链接缓存"
    );
    assert_eq!(link.cache.get(&(0, 0, 0)), Some(&Value::Number(20_123.0)));
    check_row(&app, "40246", "40247", LEGACY_TEXT);
    assert!(!app.wb.dirty);
}

#[test]
fn open_password_set_before_parking_survives_arrival_of_recalculated_xlsx() {
    let env = TestEnv::new("open-formula-parked-password");
    let path = env.path("private.xlsx");
    write_fixture(&path, FORCE_FULL, TIMES_TWO, Some(-901), -902, 1);
    let (mut app, _) = start_open(&path);

    let (worker, deliver) = hold_calculation_result(&mut app);
    app.poll_open();
    check_row(&app, "-901", "-902", LEGACY_TEXT);
    app.set_workbook_open_password("for-owner-tab".into());
    app.open_in_new_tab(PathBuf::new());

    deliver_calculation(worker, deliver);
    app.poll_open();
    assert!(app.wb.encryption.is_none() && !app.wb.dirty);
    let TabSlot::Parked(owner) = &app.workspace.tabs[0] else {
        panic!("打开的文档应在后台标签页")
    };
    assert!(owner.core.tasks.open_rx.is_none(), "结果应在切回标签前就完成");
    app.switch_tab(0);
    assert_eq!(app.wb.path.as_ref(), Some(&path));
    assert!(
        app.wb
            .encryption
            .as_ref()
            .is_some_and(|e| e.password == "for-owner-tab")
    );
    assert!(app.wb.dirty, "设置密码后仍须保存");
    check_row(&app, "40246", "40247", RECALCULATED_TEXT);
}

#[test]
fn xlsx_calculate_cell_updates_just_the_dirty_formula_and_its_downstream() {
    let env = TestEnv::new("open-formula-incremental");
    let path = env.path("changed-input.xlsx");
    write_fixture(
        &path,
        COMPLETED,
        r#"<f ca="1">A1*2</f>"#,
        Some(-901),
        -902,
        1,
    );
    let (mut app, ctx) = start_open(&path);
    let texts = settle(&mut app, &ctx, &path);
    check_row(&app, "40246", "40247", LEGACY_TEXT);
    assert!(texts.iter().any(|s| s == "40247"));
}

#[test]
fn yesterday_today_cache_and_its_downstream_refresh_on_open() {
    use sheetcore::formula::functions::EvalCtx;

    let env = TestEnv::new("open-formula-today");
    let path = env.path("yesterday.xlsx");
    let today = || {
        EvalCtx::for_workbook(sheetcore::DateSystem::D1900)
            .now_serial()
            .floor() as i32
    };
    let before_open = today();
    write_fixture(
        &path,
        COMPLETED,
        "<f>TODAY()</f>",
        Some(before_open - 1),
        before_open,
        1,
    );
    let (mut app, ctx) = start_open(&path);
    let texts = settle(&mut app, &ctx, &path);
    let Value::Number(result) = app.wb.sheet(0).value(0, 1) else {
        panic!("B1 应为当天日期序列号")
    };
    // The window can cross local midnight while the asynchronous worker runs.
    assert!(result == before_open as f64 || result == today() as f64);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(result + 1.0));
    assert_eq!(app.wb.display_cell(0, 0, 3), LEGACY_TEXT);
    assert!(texts.iter().any(|s| s == &app.wb.display_cell(0, 0, 2)));
}

#[test]
fn missing_cache_force_full_and_unknown_provenance_refresh_all_xlsx_formulas() {
    let env = TestEnv::new("open-formula-full");
    for (case, calc_pr, cache) in [
        ("missing", COMPLETED, None),
        ("forced", FORCE_FULL, Some(-901)),
        ("unknown", "", Some(-901)),
    ] {
        let path = env.path(&format!("{case}.xlsx"));
        write_fixture(&path, calc_pr, TIMES_TWO, cache, -902, 1);
        let (mut app, ctx) = start_open(&path);
        settle(&mut app, &ctx, &path);
        check_row(&app, "40246", "40247", RECALCULATED_TEXT);
    }
}

#[test]
fn manual_xlsx_retains_cached_values_until_keyboard_f9() {
    let env = TestEnv::new("open-formula-manual");
    let path = env.path("manual.xlsx");
    write_fixture(&path, MANUAL, TIMES_TWO, Some(-901), -902, 1);
    let (mut app, ctx) = start_open(&path);
    let texts = settle(&mut app, &ctx, &path);
    assert!(app.doc.calc.manual_calc && app.wb.calc_manual);
    check_row(&app, "-901", "-902", LEGACY_TEXT);
    assert!(texts.iter().any(|s| s == "-902"));
    frame(
        &mut app,
        &ctx,
        vec![egui::Event::Key {
            key: egui::Key::F9,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    let texts = settle(&mut app, &ctx, &path);
    check_row(&app, "40246", "40247", RECALCULATED_TEXT);
    assert!(texts.iter().any(|s| s == "40247"));
    assert!(app.doc.calc.manual_calc && app.wb.calc_manual);
}

#[test]
fn large_xlsx_shows_updating_then_correct_grid_values_without_keyboard_input() {
    let env = TestEnv::new("open-formula-large");
    let path = env.path("30002-formulas.xlsx");
    // The old >30,000-formula fast path accepted these stale, nonempty caches.
    // No threshold overrides, calculation flags, or keyboard events.
    write_fixture(&path, "", TIMES_TWO, Some(-901), -902, 30_000);
    let (mut app, ctx) = start_open(&path);
    let (worker, deliver) = hold_calculation_result(&mut app);
    let first = frame(&mut app, &ctx, vec![]);
    assert!(first.iter().any(|s| s == "-902"));
    assert!(first.iter().any(|s| s.contains("正在更新公式")));
    deliver_calculation(worker, deliver);
    let texts = settle(&mut app, &ctx, &path);
    assert_eq!(sheetcore::xlsx::workbook_formula_count(&app.wb), 30_002);
    check_row(&app, "40246", "40247", RECALCULATED_TEXT);
    assert_eq!(app.wb.display_cell(0, 29_999, 0), "11");
    assert!(
        texts.iter().any(|s| s == "40247"),
        "屏幕应无需输入就显示新的下游值"
    );
    assert!(!texts.iter().any(|s| s.contains("正在更新公式")));
}

#[test]
fn biff8_compat_xls_with_sibling_external_link_opens_offline_and_saves_in_place() {
    let env = TestEnv::new("open-biff8-sibling-xlink-inplace-save");
    let main_path = env.path("货柜跟踪表.xls");
    let sibling_path = env.path("汇总附表.xls");

    // Sibling workbook in the same directory has fewer sheets and different values
    // (mirroring real `货柜跟踪表.xls` + `汇总附表.xls`).
    let mut sibling = Workbook::new_blank();
    sibling.sheets[0].name = "Keep".into();
    sibling.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Number(999.0),
            formula: None,
        },
    );
    sibling.mark_recalc_synced();
    sheetcore::xls_write::write(&sibling_path, &sibling).unwrap();

    // Main BIFF8 `.xls` has tab_color + Data Validation (so `biff8_source` is bound while
    // `is_preserved_biff_reference_warning` is false) plus an external link to `汇总附表.xls`
    // with 2 cached sheets and CRN cached values.
    let mut book = Workbook::new_blank();
    book.sheets[0].tab_color = Some([0x1F, 0x7A, 0xE0]);
    book.path = Some(main_path.clone());
    book.links.push(sheetcore::xlinks::ExternalBook {
        index: 1,
        target: "汇总附表.xls".into(),
        sheets: vec!["Keep".into(), "Supplier".into()],
        ..Default::default()
    });
    book.sheets[0].dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(0, 0, 5, 0)],
        kind: sheetcore::dv::DvKind::Whole,
        op: sheetcore::dv::DvOp::Between,
        f1: "1".into(),
        f2: "1000".into(),
        ..Default::default()
    });
    book.sheets[0].set(
        0,
        0,
        Cell {
            formula: Some("='[汇总附表.xls]Keep'!$A$1".into()),
            value: Value::Number(42.0),
        },
    );
    book.sheets[0].set(
        0,
        1,
        Cell {
            formula: Some("='[汇总附表.xls]Supplier'!$A$1".into()),
            value: Value::Number(100.0),
        },
    );
    book.sheets[0].set(
        0,
        2,
        Cell {
            formula: None,
            value: Value::Number(10.0),
        },
    );
    book.sheets[0].set(
        0,
        3,
        Cell {
            formula: Some("=A1+B1+C1".into()),
            value: Value::Number(152.0),
        },
    );
    book.mark_recalc_synced();
    sheetcore::xls_write::write(&main_path, &book).unwrap();

    // Splice XCT/CRN caches for both sheets (Keep!A1 = 42.0, Supplier!A1 = 100.0).
    let mut stream = sheetcore::cfb::read_workbook_stream_file(&main_path).unwrap();
    let mut cache = Vec::new();
    // Sheet 0 ("Keep"): XCT(ccrn=1, itab=0) + CRN(colLast=0, colFirst=0, rw=0, SerNum 42.0)
    cache.extend_from_slice(&[0x59, 0, 4, 0, 1, 0, 0, 0, 0x5a, 0, 13, 0, 0, 0, 0, 0, 1]);
    cache.extend_from_slice(&42.0f64.to_le_bytes());
    // Sheet 1 ("Supplier"): XCT(ccrn=1, itab=1) + CRN(colLast=0, colFirst=0, rw=0, SerNum 100.0)
    cache.extend_from_slice(&[0x59, 0, 4, 0, 1, 0, 1, 0, 0x5a, 0, 13, 0, 0, 0, 0, 0, 1]);
    cache.extend_from_slice(&100.0f64.to_le_bytes());
    let mut offset = 0usize;
    while offset + 4 <= stream.len() {
        let tag = u16::from_le_bytes(stream[offset..offset + 2].try_into().unwrap());
        let len = usize::from(u16::from_le_bytes(stream[offset + 2..offset + 4].try_into().unwrap()));
        let body = offset + 4;
        offset = body + len;
        if tag == 0x0085 {
            let start = u32::from_le_bytes(stream[body..body + 4].try_into().unwrap());
            stream[body..body + 4].copy_from_slice(&(start + cache.len() as u32).to_le_bytes());
        }
        if tag == 0x01ae && len > 4 {
            stream.splice(offset..offset, cache.iter().copied());
            break;
        }
        assert_ne!(tag, 0x000a, "missing external SUPBOOK");
    }
    sheetcore::ole_write::write(&main_path, &stream).unwrap();
    // Attach an allowlisted sibling stream so `load_diag` binds `biff8_source` with
    // `is_preserved_biff_reference_warning == false` (matching real Office/WPS `.xls`).
    {
        use std::io::Write as _;
        let mut cf = cfb::open_rw(&main_path).unwrap();
        cf.create_stream("/\u{5}SummaryInformation")
            .unwrap()
            .write_all(&[0u8; 64])
            .unwrap();
        cf.flush().unwrap();
    }

    // Open through the real desktop app worker + frame loop.
    let (mut app, ctx) = start_open(&main_path);
    settle(&mut app, &ctx, &main_path);

    let diag = app.doc.load.load_diag.as_ref().expect("load_diag present");
    assert!(app.wb.biff8_source.is_some(), "must bind biff8_source");
    assert!(
        !sheetcore::xlsx::is_preserved_biff_reference_warning(&app.wb, diag),
        "DV workbook must exercise the non-preserved-reference BIFF8 path"
    );
    assert_eq!(app.wb.links.len(), 1);
    assert_eq!(
        app.wb.links[0].sheets,
        vec!["Keep".to_string(), "Supplier".to_string()],
        "open worker must NOT overwrite BIFF8 external link sheet list from sibling file"
    );
    assert!(!app.wb.links[0].refreshed, "BIFF8 external link must stay offline/unrefreshed");
    assert_eq!(app.wb.links[0].cache.get(&(0, 0, 0)), Some(&Value::Number(42.0)));
    assert_eq!(app.wb.links[0].cache.get(&(1, 0, 0)), Some(&Value::Number(100.0)));
    assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(42.0));
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(100.0));
    assert_eq!(app.wb.sheets[0].value(0, 3), Value::Number(152.0));
    assert!(
        app.doc.load.notice.as_ref().is_none_or(|n| n.tag != Some("xlink_trust")),
        "offline BIFF8 workbook must not show untrusted external-link banner"
    );

    // Trigger background auto-xlink polling across multiple frames: must remain offline & 0 watches.
    app.app.xlink_last_check = None;
    for _ in 0..5 {
        let _ = frame(&mut app, &ctx, vec![]);
    }
    assert!(
        app.app.xlink_bg_rx.is_none(),
        "poll_auto_xlinks must not spawn a background watcher for retained BIFF8 .xls"
    );
    assert!(!app.wb.links[0].refreshed);
    assert_eq!(app.wb.links[0].sheets.len(), 2);

    // Edit constant C1 -> 25.0 and save in place: must succeed cleanly without link-drift rejection!
    app.wb.sheets[0].set(
        0,
        2,
        Cell {
            formula: None,
            value: Value::Number(25.0),
        },
    );
    sheetcore::formula::recalc_all(&mut app.wb);
    assert_eq!(app.wb.sheets[0].value(0, 3), Value::Number(167.0));
    let receipt = sheetcore::xlsx::save_atomic_with_receipt(&main_path, &app.wb)
        .expect("in-place save of retained BIFF8 .xls with sibling external link must succeed");
    receipt.adopt_document(&mut app.wb, &main_path, true);

    let (reopened, _) = sheetcore::xlsx::load_diag(&main_path).unwrap();
    assert_eq!(reopened.sheets[0].value(0, 2), Value::Number(25.0));
    assert_eq!(reopened.links.len(), 1);
    assert_eq!(reopened.links[0].sheets, vec!["Keep".to_string(), "Supplier".to_string()]);
    assert_eq!(reopened.links[0].cache.get(&(0, 0, 0)), Some(&Value::Number(42.0)));
    assert_eq!(reopened.links[0].cache.get(&(1, 0, 0)), Some(&Value::Number(100.0)));
}

#[test]
fn h12_untrusted_unc_and_missing_local_xlinks_preserve_cached_values_on_open() {
    let env = TestEnv::new("open-formula-h12-xlinks");

    // 1. Untrusted UNC external link with empty <sheetDataSet/> must preserve cached <v>42</v>.
    {
        let path = env.path("unc_cached.xlsx");
        write_fixture(
            &path,
            COMPLETED,
            "<f>[1]Sheet1!A1</f>",
            Some(42),
            43,
            1,
        );
        let unc_link = sheetcore::xlinks::ExternalBook {
            index: 1,
            target: r"\\untrusted-host\finance\secret.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        };
        sheetcore::xlinks::ensure_parts(&path, &[unc_link]).unwrap();

        let (mut app, ctx) = start_open(&path);
        settle(&mut app, &ctx, &path);
        assert_eq!(
            app.wb.sheets[0].value(0, 1),
            Value::Number(42.0),
            "untrusted UNC link must preserve Excel cached value instead of clobbering to #REF!"
        );
        assert_eq!(app.wb.sheets[0].value(0, 2), Value::Number(43.0));
        assert_eq!(app.wb.display_cell(0, 0, 3), LEGACY_TEXT);
        assert!(!app.wb.dirty);
    }

    // 2. Missing local external link with empty <sheetDataSet/> must preserve cached <v>42</v>.
    {
        let path = env.path("missing_local_cached.xlsx");
        write_fixture(
            &path,
            COMPLETED,
            "<f>[1]Sheet1!A1</f>",
            Some(42),
            43,
            1,
        );
        let missing_link = sheetcore::xlinks::ExternalBook {
            index: 1,
            target: "does_not_exist_here.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        };
        sheetcore::xlinks::ensure_parts(&path, &[missing_link]).unwrap();

        let (mut app, ctx) = start_open(&path);
        settle(&mut app, &ctx, &path);
        assert_eq!(
            app.wb.sheets[0].value(0, 1),
            Value::Number(42.0),
            "missing local link must preserve Excel cached value instead of clobbering to #REF!"
        );
        assert_eq!(app.wb.sheets[0].value(0, 2), Value::Number(43.0));
        assert!(!app.wb.dirty);
    }

    // 3. Mixed: local link [1] changed (10 -> 25) while untrusted UNC link [2] has empty cache
    // and cached formula value 42. Only formulas referencing [1] should recalculate; [2] keeps 42!
    {
        let mut src = Workbook::new_blank();
        src.sheets[0].name = "Src".into();
        src.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(25.0),
                formula: None,
            },
        );
        sheetcore::xlsx::save(&env.path("changed_local.xlsx"), &src).unwrap();

        let path = env.path("mixed_changed_and_unc.xlsx");
        write_fixture(
            &path,
            COMPLETED,
            "<f>[1]Src!A1</f>",
            Some(10),
            11,
            1,
        );
        let sheet_xml = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
          <dimension ref="A1:D1"/>
          <sheetData>
            <row r="1">
              <c r="A1"><f>[1]Src!A1</f><v>10</v></c>
              <c r="B1"><f>A1+1</f><v>11</v></c>
              <c r="C1"><f>[2]Sheet1!A1</f><v>42</v></c>
              <c r="D1"><f>C1+1</f><v>43</v></c>
            </row>
          </sheetData></worksheet>"#;
        sheetcore::patch::append_entry(&path, "xl/worksheets/sheet1.xml", sheet_xml.as_bytes())
            .unwrap();

        let mut local_link = sheetcore::xlinks::ExternalBook {
            index: 1,
            target: "changed_local.xlsx".into(),
            sheets: vec!["Src".into()],
            ..Default::default()
        };
        local_link.cache.insert((0, 0, 0), Value::Number(10.0));
        let unc_link = sheetcore::xlinks::ExternalBook {
            index: 2,
            target: r"\\untrusted-host\share\offline.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        };
        sheetcore::xlinks::ensure_parts(&path, &[local_link, unc_link]).unwrap();

        let (mut app, ctx) = start_open(&path);
        settle(&mut app, &ctx, &path);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(25.0), "changed local [1] must refresh");
        assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(26.0), "downstream of [1] must refresh");
        assert_eq!(
            app.wb.sheets[0].value(0, 2),
            Value::Number(42.0),
            "untrusted UNC [2] must NOT be clobbered to #REF! when [1] refreshes"
        );
        assert_eq!(app.wb.sheets[0].value(0, 3), Value::Number(43.0), "downstream of [2] stays 43");
    }
}

#[test]
fn h14_signed_workbook_skips_auto_open_and_idle_xlinks_and_pivot_refresh() {
    let env = TestEnv::new("h14-signed-auto-refresh");

    // 1. External link sibling file whose live value differs from signed workbook's cache.
    let src_path = env.path("source_live.xlsx");
    let mut src_wb = Workbook::new_blank();
    src_wb.sheets[0].name = "Src".into();
    src_wb.sheets[0].set(0, 0, Cell { value: Value::Number(999.0), formula: None });
    sheetcore::xlsx::save(&src_path, &src_wb).unwrap();

    let signed_path = env.path("signed_with_links.xlsx");
    write_fixture(&signed_path, COMPLETED, "<f>[1]Src!A1</f>", Some(42), 43, 1);
    let mut local_link = sheetcore::xlinks::ExternalBook {
        index: 1,
        target: "source_live.xlsx".into(),
        sheets: vec!["Src".into()],
        ..Default::default()
    };
    local_link.cache.insert((0, 0, 0), Value::Number(42.0));
    sheetcore::xlinks::ensure_parts(&signed_path, &[local_link]).unwrap();
    sheetcore::patch::append_entry(&signed_path, "_xmlsignatures/origin.sigs", b"").unwrap();

    let (mut app, ctx) = start_open(&signed_path);
    settle(&mut app, &ctx, &signed_path);

    assert!(app.wb.document_signature_source.is_some());
    assert!(!app.wb.dirty, "opening signed workbook must not dirty it");
    assert!(
        !app.wb.links[0].refreshed,
        "signed workbook must NOT auto-refresh external links on open"
    );
    assert_eq!(
        app.wb.links[0].cache.get(&(0, 0, 0)),
        Some(&Value::Number(42.0)),
        "signed workbook must preserve cached external link value on open"
    );
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(42.0));
    assert_eq!(app.wb.sheets[0].value(0, 2), Value::Number(43.0));

    // Idle frames with `poll_auto_xlinks` must never start a background watcher or dirty the file.
    app.app.xlink_last_check = None;
    for _ in 0..5 {
        let _ = frame(&mut app, &ctx, vec![]);
    }
    assert!(
        app.app.xlink_bg_rx.is_none(),
        "poll_auto_xlinks must NOT spawn persistent watcher on signed workbook"
    );
    assert!(!app.wb.dirty);
    assert_eq!(app.wb.sheets[0].value(0, 1), Value::Number(42.0));

    // 2. Signed workbook with `refresh_on_load` and `auto_refresh` PivotTable must NOT mutate on tick or open.
    let mut p_app = SheetApp::new_with_context(&ctx, None);
    p_app.wb.sheets[0].set(0, 0, Cell { value: Value::Text("Cat".into()), formula: None });
    p_app.wb.sheets[0].set(0, 1, Cell { value: Value::Text("Val".into()), formula: None });
    p_app.wb.sheets[0].set(1, 0, Cell { value: Value::Text("A".into()), formula: None });
    p_app.wb.sheets[0].set(1, 1, Cell { value: Value::Number(500.0), formula: None });
    p_app.wb.sheets.push(sheetcore::model::Sheet::new("Pivot"));
    p_app.wb.sheets[1].set(0, 0, Cell { value: Value::Text("STALE-PIVOT".into()), formula: None });
    let mut model = sheetcore::pivot_engine::PivotTableModel::new(
        "SignedPivot".into(),
        p_app.wb.sheet(0).name.clone(),
        Some(p_app.wb.sheet(0).identity),
        1,
        (0, 0),
        sheetcore::pivot_multi::PivotSpec2 {
            source: (0, 0, 1, 1),
            rows: vec![sheetcore::pivot_multi::AxisField::plain(0)],
            cols: vec![],
            filters: vec![],
            values: vec![sheetcore::pivot_multi::ValueField {
                col: 1,
                agg: sheetcore::pivot::Agg::Sum,
                label: None,
                show_as: sheetcore::pivot_multi::ShowAs::Normal,
                base: None,
            }],
            layout: Default::default(),
        },
    );
    model.id = 7;
    model.options.refresh_on_load = true;
    model.options.auto_refresh = true;
    model.last_source_rev = 0; // force mismatch with sheet revision
    p_app.wb.pivots.push(model);

    // First verify open_any path on a disk-signed workbook containing `refresh_on_load` pivot.
    let signed_pivot_path = env.path("signed_with_pivot.xlsx");
    sheetcore::xlsx::save(&signed_pivot_path, &p_app.wb).unwrap();
    sheetcore::patch::append_entry(&signed_pivot_path, "_xmlsignatures/origin.sigs", b"").unwrap();
    let (mut open_p_app, open_p_ctx) = start_open(&signed_pivot_path);
    settle(&mut open_p_app, &open_p_ctx, &signed_pivot_path);
    assert!(open_p_app.wb.document_signature_source.is_some());
    assert!(
        open_p_app.tasks.refresh_pivots_on_open.is_empty(),
        "opening signed workbook must NOT queue refresh_on_load pivots"
    );
    assert!(!open_p_app.wb.dirty, "opening signed workbook with refresh_on_load pivot must stay clean");
    assert_eq!(
        open_p_app.wb.sheets[1].value(0, 0),
        Value::Text("STALE-PIVOT".into()),
        "signed workbook pivot table must NOT be recomputed on open"
    );

    // Also verify `tick_pivot_auto_refresh` skips both `refresh_pivots_on_open` and `auto_refresh`.
    p_app.wb.document_signature_source = Some([0xAB; 32]);
    p_app.wb.dirty = false;
    p_app.tasks.refresh_pivots_on_open = vec![7];

    p_app.tick_pivot_auto_refresh();
    assert!(p_app.tasks.refresh_pivots_on_open.is_empty());
    assert!(!p_app.wb.dirty, "signed workbook must stay clean after tick_pivot_auto_refresh");
    assert_eq!(
        p_app.wb.sheets[1].value(0, 0),
        Value::Text("STALE-PIVOT".into()),
        "signed workbook pivot table must NOT be silently recomputed on open/idle"
    );
}

#[test]
fn completed_xlsx_refreshes_shadowed_name_and_downstream_without_forcing_ordinary_names() {
    let env = TestEnv::new("open-formula-name-scope");
    env.sc("SC_AUTO_SHARE", "0");
    for (case, shadowed, manual) in [
        ("ordinary", false, false),
        ("manual-shadow", true, true),
        ("auto-shadow", true, false),
    ] {
        let path = env.path(&format!("{case}.xlsx"));
        // No fullCalcOnLoad, forceFullCalc, missing cache or calculate-always cell.
        // The package used by write_fixture has one sheet and no definedNames.
        let calc_pr = if manual {
            r#"<calcPr calcMode="manual" calcId="191029"/>"#
        } else {
            COMPLETED
        };
        let rate = if shadowed {
            // A producer evaluating the global definition with the calling sheet's
            // local Rate would have produced 99 * 2, just like the ordinary control.
            r#"<definedName name="Rate">10</definedName><definedName name="Rate" localSheetId="0">99</definedName>"#
        } else {
            // A producer without TEXTBEFORE legitimately cached 99 via IFERROR.
            // This ordinary nested name must retain its cache until an explicit F9.
            r#"<definedName name="Rate">IFERROR(LEN(_xlfn.TEXTBEFORE("0123456789 x"," ")),99)</definedName>"#
        };
        let definitions_and_calc = format!(
            r#"<definedNames>{rate}<definedName name="GlobalDoubleRate">Rate*2</definedName></definedNames>{calc_pr}"#
        );
        write_fixture(
            &path,
            &definitions_and_calc,
            "<f>GlobalDoubleRate</f>",
            Some(198),
            199,
            1,
        );
        // Verify the raw import independently of the app worker, before any F9.
        {
            let (raw, diag) = sheetcore::xlsx::load_diag(&path).unwrap();
            assert_eq!(raw.calc_manual, manual, "{case}");
            assert!(!raw.calc_pending && !raw.load_incomplete, "{case}");
            assert!(crate::open_formulas::diag_allows_cached_open(&diag), "{case}");
            assert!(diag.open_formula_cache.declared_current, "{case}");
            assert!(diag.open_formula_cache.dirty_formulas.is_empty(), "{case}");
            assert_eq!(raw.sheet(0).value(0, 1), Value::Number(198.0), "{case}");
            assert_eq!(raw.sheet(0).value(0, 2), Value::Number(199.0), "{case}");
        }

        let (mut app, ctx) = start_open(&path);
        let texts = settle(&mut app, &ctx, &path);
        assert_eq!(app.doc.calc.manual_calc, manual, "{case}");
        assert_eq!(app.wb.calc_manual, manual, "{case}");
        let (b, c) = if shadowed && !manual {
            ("20", "21")
        } else {
            ("198", "199")
        };
        // D1 witnesses accidental full recalculation, including on the shadowed path.
        check_row(&app, b, c, LEGACY_TEXT);
        assert!(texts.iter().any(|s| s == c), "{case}");

        frame(
            &mut app,
            &ctx,
            vec![egui::Event::Key {
                key: egui::Key::F9,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let texts = settle(&mut app, &ctx, &path);
        check_row(&app, "20", "21", RECALCULATED_TEXT);
        assert!(texts.iter().any(|s| s == "21"), "{case}");
        assert_eq!(app.doc.calc.manual_calc, manual, "{case}");
        assert_eq!(app.wb.calc_manual, manual, "{case}");
    }
}
