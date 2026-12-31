//! 「拆分工作表」从功能区按钮到结果落地的真实路径。

use super::*;
use crate::test_env::TestEnv;
use sheetcore::model::{Cell, Workbook};
use sheetcore::sheet_split::{BlankKeys, DatePart};

/// 打开弹窗、改选项、等预览，再执行并提交，与用户点击走同一条路。
pub(super) fn run_split(
    app: &mut SheetApp,
    ctx: &egui::Context,
    edit: impl FnOnce(&mut SplitPanel),
) -> Result<(), String> {
    let mut d = open_split(app, ctx);
    let panel = d.split.as_mut().unwrap();
    edit(panel);
    panel.settle(&app.split_view());
    app.start_split(panel)?;
    let output = panel.job.take().unwrap().wait()?;
    app.commit_split(d.document, output).map_err(|e| e.to_string())
}

/// 全部用默认设置拆到当前工作簿，供协作用例使用。
pub(crate) fn run_default_split(app: &mut SheetApp, ctx: &egui::Context) -> Result<(), String> {
    run_split(app, ctx, |_| {})
}

fn open_split(app: &mut SheetApp, ctx: &egui::Context) -> ToolsDialog {
    app.ribbon_action("SplitTable", ctx);
    let mut d = app.dialogs.data.wps_data_dialog.take().expect(&app.status);
    d.split.as_mut().unwrap().settle(&app.split_view());
    d
}

fn new_app(ctx: &egui::Context) -> Box<SheetApp> {
    SheetApp::new_with_context(ctx, None)
}

pub(super) fn fill(sh: &mut Sheet, top: u32, rows: &[&[&str]]) {
    for (r, row) in rows.iter().enumerate() {
        for (c, text) in row.iter().enumerate().filter(|(_, t)| !t.is_empty()) {
            let cell = match text.parse::<f64>() {
                Ok(n) => Cell { value: Value::Number(n), formula: None },
                Err(_) => wps_data::text_cell(*text),
            };
            sh.set(top + r as u32, c as u32, cell);
        }
    }
}

fn names(wb: &Workbook) -> Vec<&str> {
    wb.sheets.iter().map(|s| s.name.as_str()).collect()
}

pub(super) fn screen_texts(out: &egui::FullOutput) -> Vec<String> {
    fn walk(shape: &egui::epaint::Shape, acc: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(t) => acc.push(t.galley.text().to_owned()),
            egui::epaint::Shape::Vec(v) => v.iter().for_each(|s| walk(s, acc)),
            _ => {}
        }
    }
    let mut acc = Vec::new();
    out.shapes.iter().for_each(|s| walk(&s.shape, &mut acc));
    acc
}

/// 让弹窗定位、滚动区和字体测量稳定后读取实际控件的绘制边界。
pub(super) fn find_label_bounds(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Rect> {
    match shape {
        egui::epaint::Shape::Text(t) if t.galley.text() == label => {
            Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
        }
        egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find_label_bounds(s, label)),
        _ => None,
    }
}

pub(super) fn render_at(app: &mut SheetApp, ctx: &egui::Context, w: f32, h: f32) -> egui::FullOutput {
    let mut out = egui::FullOutput::default();
    for _ in 0..3 {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
            ..Default::default()
        };
        out = ctx.run(input, |ctx| app.show_wps_data_tools(ctx));
    }
    out
}

pub(super) fn frame(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1366.0, 768.0))),
        events,
        ..Default::default()
    };
    ctx.run(input, |ctx| app.show_wps_data_tools(ctx))
}

pub(super) fn draw(app: &mut SheetApp, ctx: &egui::Context) -> Vec<String> {
    let _ = frame(app, ctx, vec![]);
    let _ = frame(app, ctx, vec![]);
    screen_texts(&frame(app, ctx, vec![]))
}

/// 用真实指针事件点击屏幕上的文字。文字必须在窗口内，否则算按钮不可达。
pub(super) fn click(app: &mut SheetApp, ctx: &egui::Context, label: &str) {
    fn find(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                Some(t.pos + t.galley.size() * 0.5)
            }
            egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find(s, label)),
            _ => None,
        }
    }
    let _ = draw(app, ctx);
    let out = frame(app, ctx, vec![]);
    let (pos, clip) = out
        .shapes
        .iter()
        .find_map(|s| find(&s.shape, label).map(|p| (p, s.clip_rect)))
        .unwrap_or_else(|| panic!("找不到「{label}」：{:?}", screen_texts(&out)));
    assert!(clip.contains(pos) && pos.y < 768.0, "「{label}」被裁掉：{pos:?} {clip:?}");
    let press = |pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Default::default(),
    };
    let _ = frame(app, ctx, vec![egui::Event::PointerMoved(pos)]);
    let _ = frame(app, ctx, vec![press(true)]);
    let _ = frame(app, ctx, vec![press(false)]);
}

pub(super) fn frames_until(
    app: &mut SheetApp,
    ctx: &egui::Context,
    done: impl Fn(&SheetApp) -> bool,
) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !done(app) {
        assert!(std::time::Instant::now() < deadline, "等待超时：{}", app.status);
        let _ = frame(app, ctx, vec![]);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

fn panel(app: &SheetApp) -> &SplitPanel {
    app.dialogs.data.wps_data_dialog.as_ref().unwrap().split.as_ref().unwrap()
}

#[test]
fn split_clicks_run_in_the_background_and_land_without_leaving_the_dialog_blocked() {
    let env = TestEnv::new("split-real-clicks");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(
        &mut app.wb.sheets[0],
        2,
        &[&["部门", "金额"], &["市场", "25"], &["研发", "12"], &["市场", "8"]],
    );
    app.sel = (3, 0);
    app.sel_end = app.sel;
    app.ribbon_action("SplitTable", &ctx);
    frames_until(&mut app, &ctx, |a| panel(a).group_keys().len() == 2);

    // 先导出文件：弹窗留着并给出「打开文件夹」。
    app.dialogs.data.wps_data_dialog.as_mut().unwrap().split.as_mut().unwrap().folder =
        Some(env.root().to_owned());
    click(&mut app, &ctx, "每组一个文件");
    click(&mut app, &ctx, "导出 2 个文件");
    frames_until(&mut app, &ctx, |a| panel(a).stays_open());
    assert!(app.status.contains("已导出 2 个文件"), "{}", app.status);
    assert!(draw(&mut app, &ctx).iter().any(|t| t == "打开文件夹"));
    assert!(env.path("拆分结果").join("市场.xlsx").exists());
    assert_eq!(app.wb.sheets.len(), 1);

    // 再拆到本工作簿：完成后弹窗自动关闭。
    click(&mut app, &ctx, "本工作簿");
    click(&mut app, &ctx, "拆成 2 张表");
    frames_until(&mut app, &ctx, |a| a.dialogs.data.wps_data_dialog.is_none());
    assert_eq!(names(&app.wb)[1..], ["市场", "研发"]);
    assert_eq!(app.wb.sheets[1].value(2, 1), Value::Number(8.0));
}

#[test]
fn split_dialog_shows_the_real_headers_when_the_first_rows_are_blank() {
    let _env = TestEnv::new("split-header-row-three");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(
        &mut app.wb.sheets[0],
        2,
        &[&["编号", "部门", "金额"], &["1", "市场", "25"], &["2", "研发", "12"], &["3", "市场", "8"]],
    );
    app.sel = (4, 1);
    app.sel_end = app.sel;
    let d = open_split(&mut app, &ctx);
    let panel = d.split.as_ref().unwrap();
    assert_eq!(panel.column_titles(), ["A · 编号", "B · 部门", "C · 金额"]);
    assert_eq!(panel.keys[0].col, 1, "默认按活动单元格所在列拆分");
    assert_eq!(panel.group_keys(), ["市场", "研发"]);
    app.dialogs.data.wps_data_dialog = Some(d);
    let texts = draw(&mut app, &ctx);
    for expected in ["B · 部门", "编号、部门、金额", "市场（2 行）", "研发（1 行）", "拆成 2 张表"] {
        assert!(texts.iter().any(|t| t.contains(expected)), "缺少「{expected}」：{texts:?}");
    }

    // 手动改表头行立即生效，恢复自动识别也能还原。
    let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
    let panel = d.split.as_mut().unwrap();
    panel.header = Some(None);
    panel.settle(&app.split_view());
    assert_eq!(panel.column_titles(), ["A 列", "B 列", "C 列"]);
    assert_eq!(panel.group_keys(), ["部门", "市场", "研发"]);
    panel.header = None;
    panel.settle(&app.split_view());
    assert_eq!(panel.group_keys(), ["市场", "研发"]);
}

#[test]
fn split_dialog_offers_the_footer_and_every_part_gets_its_own_total() {
    let _env = TestEnv::new("split-footer");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(
        &mut app.wb.sheets[0],
        2,
        &[&["部门", "金额"], &["市场", "25"], &["研发", "12"], &["市场", "8"]],
    );
    let sh = &mut app.wb.sheets[0];
    sh.set(6, 0, wps_data::text_cell("合计"));
    sh.set(6, 1, Cell { value: Value::Number(45.0), formula: Some("=SUM(B4:B6)".into()) });
    sh.set(8, 0, wps_data::text_cell("制表人：小王"));
    app.sel = (3, 0);
    app.sel_end = app.sel;
    app.ribbon_action("SplitTable", &ctx);
    frames_until(&mut app, &ctx, |a| panel(a).group_keys().len() == 2);
    let texts = draw(&mut app, &ctx);
    assert!(texts.iter().any(|t| t == "每份带上表尾，合计按本组重算"), "{texts:?}");
    assert!(texts.iter().any(|t| t.contains("每份末尾带上表尾 2 行")), "{texts:?}");
    assert_eq!(panel(&app).group_keys(), ["市场", "研发"], "合计、落款不单独成组");

    click(&mut app, &ctx, "拆成 2 张表");
    frames_until(&mut app, &ctx, |a| a.dialogs.data.wps_data_dialog.is_none());
    assert_eq!(names(&app.wb)[1..], ["市场", "研发"]);
    let market = &app.wb.sheets[1];
    assert_eq!(market.value(3, 0).display(), "合计");
    assert_eq!(market.get(3, 1).unwrap().formula.as_deref(), Some("=SUM(B2:B3)"));
    assert_eq!(market.value(3, 1), Value::Number(33.0));
    assert_eq!(market.value(5, 0).display(), "制表人：小王");
    assert_eq!(app.wb.sheets[2].value(2, 1), Value::Number(12.0));
    assert_eq!(app.wb.sheets[0].value(6, 1), Value::Number(45.0), "源表合计不变");
}

#[test]
fn split_preview_keeps_unchecked_groups_and_only_outputs_the_checked_ones() {
    let _env = TestEnv::new("split-preview-selection");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(
        &mut app.wb.sheets[0],
        0,
        &[&["部门", "金额"], &["甲", "1"], &["乙", "2"], &["", "3"], &["丙", "4"], &["合计", "10"]],
    );
    app.wb.sheets[0].name = "台账".into();
    run_split(&mut app, &ctx, |p| {
        assert_eq!(p.group_keys(), ["甲", "乙", "空白", "丙"], "合计行默认不成组");
        p.selected.remove("丙");
        p.blanks = BlankKeys::FillDown;
        p.template = "{源表}-{组名}".into();
    })
    .unwrap();
    assert_eq!(names(&app.wb), ["台账", "台账-甲", "台账-乙"]);
    assert_eq!(app.wb.sheets[2].value(2, 1), Value::Number(3.0), "空白行沿用上一行归到乙");
    assert_eq!(app.sheet_idx, 1, "跳到第一张结果表");
    assert!(app.status.contains("2 张表") && app.status.contains("3 行"), "{}", app.status);

    let err = run_split(&mut app, &ctx, |p| {
        p.selected.clear();
    });
    assert!(err.unwrap_err().contains("勾选"));
}

#[test]
fn split_beyond_the_old_200k_cell_limit_is_one_undo_step_and_survives_reopen() {
    let env = TestEnv::new("split-over-200k");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    let sh = &mut app.wb.sheets[0];
    fill(sh, 0, &[&["部门", "a", "b", "c", "d", "e", "f", "g"]]);
    for r in 1..=30_000u32 {
        sh.set(r, 0, wps_data::text_cell(["华东", "华南", "华北"][(r % 3) as usize]));
        for c in 1..8 {
            sh.set(r, c, Cell { value: Value::Number(f64::from(r * c)), formula: None });
        }
    }
    let depth = app.undo.depth().0;
    run_split(&mut app, &ctx, |_| {}).unwrap();
    assert_eq!(names(&app.wb)[1..], ["华南", "华北", "华东"]);
    assert_eq!(app.undo.depth().0, depth + 1);
    assert!(app.wb.dirty);
    app.do_undo(false);
    assert_eq!(app.wb.sheets.len(), 1);
    app.do_undo(true);
    assert_eq!(app.wb.sheets.len(), 4);
    let path = env.path("拆分后.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    let back = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(names(&back), names(&app.wb));
    assert_eq!(back.sheets[1].value(10_000, 7), app.wb.sheets[1].value(10_000, 7));
    assert_eq!(back.sheets[1].used_bounds(), Some((0, 0, 10_000, 7)));
}

#[test]
fn split_files_use_fresh_results_and_never_replace_an_existing_folder() {
    let env = TestEnv::new("split-files");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(&mut app.wb.sheets[0], 0, &[&["日期", "数量", "金额"], &["", "3"], &["", "4"], &["", "5"]]);
    let date = app.wb.styles.intern(sheetcore::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    for (r, serial) in [(1, 46_000.0), (2, 46_040.0), (3, 46_041.0)] {
        app.wb.sheets[0].set(r, 0, Cell { value: Value::Number(serial), formula: None });
        app.wb.sheets[0].set_style(r, 0, date);
        app.wb.sheets[0].set(
            r,
            2,
            Cell { value: Value::Number(0.0), formula: Some(format!("B{}*10", r + 1).into()) },
        );
    }
    // 公式结果还是旧值，拆分前必须先算完。
    app.wb.calc_pending = true;
    std::fs::create_dir(env.path("拆分结果")).unwrap();
    std::fs::write(env.path("拆分结果").join("客户.txt"), "保留").unwrap();
    let (depth, dirty) = (app.undo.depth(), app.wb.dirty);
    run_split(&mut app, &ctx, |p| {
        assert_eq!(p.keys[0].part, DatePart::Month, "日期列默认按月");
        p.target = SplitTarget::Files;
        p.folder = Some(env.root().to_owned());
        p.template = "{序号} {组名}".into();
    })
    .unwrap();
    let out = env.path("拆分结果 (1)");
    let mut files: Vec<_> = std::fs::read_dir(&out)
        .unwrap()
        .map(|f| f.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    assert_eq!(files.len(), 2, "{files:?}");
    assert!(files[0].starts_with("01 ") && files[1].starts_with("02 "), "{files:?}");
    let last = sheetcore::xlsx::load(&out.join(&files[1])).unwrap();
    assert_eq!(last.sheets[0].value(2, 2), Value::Number(50.0));
    assert!(last.sheets[0].formula_of(2, 2).is_none());
    assert_eq!(std::fs::read_to_string(env.path("拆分结果").join("客户.txt")).unwrap(), "保留");
    // 导出不改当前工作簿。
    assert_eq!((app.wb.sheets.len(), app.undo.depth(), app.wb.dirty), (1, depth, dirty));
}

#[test]
fn split_to_a_new_workbook_opens_a_tab_and_leaves_the_source_alone() {
    let _env = TestEnv::new("split-new-workbook");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(&mut app.wb.sheets[0], 0, &[&["部门", "金额"], &["甲", "1"], &["乙", "2"]]);
    let (tabs, uid) = (app.workspace.tabs.len(), app.doc_uid);
    run_split(&mut app, &ctx, |p| p.target = SplitTarget::Workbook).unwrap();
    assert_eq!(app.workspace.tabs.len(), tabs + 1);
    assert_ne!(app.doc_uid, uid);
    assert_eq!(names(&app.wb), ["甲", "乙"]);
    assert!(app.wb.dirty && app.wb.path.is_none(), "新工作簿提醒保存");
}

#[test]
fn split_stops_on_close_and_rejects_results_for_another_document() {
    let _env = TestEnv::new("split-cancel");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(&mut app.wb.sheets[0], 0, &[&["部门", "金额"], &["甲", "1"], &["乙", "2"]]);
    let (depth, before) = (app.undo.depth(), names(&app.wb).len());

    // 弹窗关掉后，迟到的结果没有接收方。
    let mut d = open_split(&mut app, &ctx);
    app.start_split(d.split.as_mut().unwrap()).unwrap();
    drop(d);
    let _ = draw(&mut app, &ctx);
    assert_eq!((names(&app.wb).len(), app.undo.depth()), (before, depth));

    // 切到别的文档后，旧文档的结果不能写进来。
    let mut d = open_split(&mut app, &ctx);
    let panel = d.split.as_mut().unwrap();
    app.start_split(panel).unwrap();
    let output = panel.job.take().unwrap().wait().unwrap();
    assert!(app.commit_split(d.document + 1, output).is_err());
    assert_eq!((names(&app.wb).len(), app.undo.depth()), (before, depth));

    // 工作簿结构受保护时不启动，并说明原因。
    app.wb.protection =
        Some(sheetcore::protection::WorkbookProtection::new_with_password("s", true, false));
    let mut d = open_split(&mut app, &ctx);
    let panel = d.split.as_mut().unwrap();
    assert!(!app.start_split(panel).unwrap_err().is_empty());
    assert!(panel.job.is_none());
}

#[test]
fn split_dialog_scans_the_sheet_once_and_runs_one_preview_at_a_time() {
    let _env = TestEnv::new("split-idle-frames");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(&mut app.wb.sheets[0], 0, &[&["部门", "金额"]]);
    for r in 1..=50_000u32 {
        app.wb.sheets[0].set(r, 0, wps_data::text_cell(format!("组{}", r % 40)));
    }
    let mut d = open_split(&mut app, &ctx);
    let runs = d.split.as_ref().unwrap().work_counts();
    assert_eq!(runs, (1, 1));
    app.dialogs.data.wps_data_dialog = Some(d);
    for _ in 0..40 {
        let _ = draw(&mut app, &ctx);
    }
    d = app.dialogs.data.wps_data_dialog.take().unwrap();
    let panel = d.split.as_mut().unwrap();
    assert_eq!(panel.work_counts(), runs, "没有改动时不重复识别，也不重复统计");
    // 连续改选项时同一时刻只有一个统计线程，最后一次设置生效。
    panel.by_rows = true;
    for n in [1_000, 2_000, 5_000] {
        panel.part_rows = n;
        panel.refresh_preview(&app.split_view());
    }
    assert_eq!(panel.work_counts(), (1, 2));
    panel.settle(&app.split_view());
    assert_eq!(panel.group_keys().len(), 10);
}

#[test]
fn split_in_a_room_explains_the_limit_before_anything_is_sent() {
    let _env = TestEnv::new("split-room-limit");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(&mut app.wb.sheets[0], 0, &[&["编号", "金额"]]);
    for r in 1..=300u32 {
        app.wb.sheets[0].set(r, 0, wps_data::text_cell(format!("N{r}")));
    }
    let mut d = open_split(&mut app, &ctx);
    let panel = d.split.as_mut().unwrap();
    let room = SplitView { room: true, ..app.split_view() };
    let err = panel.start(&room).unwrap_err();
    assert!(err.contains("256") && err.contains("每组一个文件"), "{err}");
    panel.target = SplitTarget::Workbook;
    panel.start(&room).unwrap();
    assert!(panel.job.take().unwrap().wait().is_ok());
}

#[test]
fn split_panel_invalidates_source_and_plan_key_on_hidden_row_revisions() {
    let _env = TestEnv::new("split-hidden-rev-cache");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(
        &mut app.wb.sheets[0],
        0,
        &[
            &["部门", "金额"],
            &["甲", "10"],
            &["乙", "20"],
            &["丙", "30"],
        ],
    );
    let mut d = open_split(&mut app, &ctx);
    let panel = d.split.as_mut().unwrap();
    panel.visible_only = true;
    panel.refresh_source(&app.split_view());
    panel.settle(&app.split_view());
    let work_initial = panel.work_counts();
    assert_eq!(panel.group_keys().len(), 3);

    // 1. Filter-hiding row 2 ("乙") without changing cells MUST invalidate SplitPanel source & preview!
    let cell_rev_before = app.wb.sheet(0).cell_revision();
    app.wb.sheet_mut(0).hidden_rows.insert(2);
    assert_eq!(app.wb.sheet(0).cell_revision(), cell_rev_before);
    panel.refresh_source(&app.split_view());
    panel.refresh_preview(&app.split_view());
    panel.settle(&app.split_view());
    assert!(
        panel.work_counts().0 > work_initial.0 && panel.work_counts().1 > work_initial.1,
        "hidden_rows revision change must re-scan source and preview: before={work_initial:?}, after={:?}",
        panel.work_counts()
    );
    assert_eq!(panel.group_keys().len(), 2, "hidden row '乙' must be excluded when visible_only=true");

    // 2. Manual-hiding row 3 ("丙") via hidden_rows_user MUST also invalidate SplitPanel source & preview!
    let work_after_filter = panel.work_counts();
    app.wb.sheet_mut(0).hidden_rows_user.insert(3);
    panel.refresh_source(&app.split_view());
    panel.refresh_preview(&app.split_view());
    panel.settle(&app.split_view());
    assert!(
        panel.work_counts().0 > work_after_filter.0 && panel.work_counts().1 > work_after_filter.1,
        "hidden_rows_user revision change must re-scan source and preview"
    );
    assert_eq!(panel.group_keys().len(), 1, "manually hidden row '丙' must also be excluded");
}

#[test]
fn split_guest_host_password_requires_plaintext_confirm_and_propagates_to_new_workbook() {
    let env = TestEnv::new("split-m3-password-policy");
    let ctx = egui::Context::default();

    // 1. 协作受邀加密副本（host_has_open_password == true，无本地打开密码）
    let mut app = new_app(&ctx);
    fill(
        &mut app.wb.sheets[0],
        0,
        &[&["部门", "金额"], &["市场", "10"], &["研发", "20"]],
    );
    app.wb.host_has_open_password = true;

    // (a) 拆分为独立文件时，未显式确认明文导出风险前必须拦截
    let mut d = open_split(&mut app, &ctx);
    {
        let p = d.split.as_mut().unwrap();
        p.target = SplitTarget::Files;
        p.folder = Some(env.root().to_owned());
        p.settle(&app.split_view());
        let err = app.start_split(p).unwrap_err();
        assert!(
            err.contains("明文") || err.contains("新工作簿"),
            "未确认明文风险前不得直接明文导出：{err}"
        );
    }
    // 弹窗界面展示明确的明文导出警告
    app.dialogs.data.wps_data_dialog = Some(d);
    let texts = draw(&mut app, &ctx);
    assert!(
        texts.iter().any(|t| t.contains("明文")),
        "拆分为独立文件应显式提示明文导出风险：{texts:?}"
    );
    let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
    {
        let p = d.split.as_mut().unwrap();
        p.confirm_plaintext_export = true;
        app.start_split(p).unwrap();
        let output = p.job.take().unwrap().wait().unwrap();
        app.commit_split(d.document, output).unwrap();
    }

    // (b) 拆分到新工作簿时，新标签必须保留 host_has_open_password（确保保存触发 ask_guest_copy_password）
    run_split(&mut app, &ctx, |p| {
        p.target = SplitTarget::Workbook;
    })
    .unwrap();
    assert!(
        app.wb.host_has_open_password,
        "拆分到新工作簿必须传播 host_has_open_password"
    );

    // 2. 本地加密工作簿：拆分为独立文件自动保持加密，无需明文确认
    let mut enc_app = new_app(&ctx);
    fill(
        &mut enc_app.wb.sheets[0],
        0,
        &[&["部门", "金额"], &["华东", "30"], &["华南", "40"]],
    );
    enc_app.wb.encryption = Some(sheetcore::crypto::EncryptionSettings::new("split-enc"));
    let enc_dir = env.path("enc_out");
    std::fs::create_dir_all(&enc_dir).unwrap();
    run_split(&mut enc_app, &ctx, |p| {
        p.target = SplitTarget::Files;
        p.folder = Some(enc_dir.clone());
    })
    .unwrap();
    let exported = enc_dir.join("拆分结果").join("华东.xlsx");
    assert!(
        sheetcore::crypto::needs_password(&exported),
        "加密工作簿拆分出的独立文件必须保留打开密码加密"
    );
    assert!(sheetcore::xlsx::load_with_password(&exported, "split-enc").is_ok());
}

/// 只有图片、没有文字的行也是一条数据，预览就要数进去，拆出来的表里图片还在。
#[test]
fn split_preview_counts_photo_only_rows() {
    let _env = TestEnv::new("split-photo-only-row");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    fill(&mut app.wb.sheets[0], 0, &[&["部门", "照片", "备注"], &["甲", "", "x"], &[], &["乙", "", "y"]]);
    app.wb.cell_images.insert(
        "id1".into(),
        sheetcore::cell_images::CellImage {
            data: std::sync::Arc::new(vec![1]),
            ext: "png".into(),
            alt: String::new(),
            width: 1,
            height: 1,
        },
    );
    app.wb.sheets[0].set(
        2,
        1,
        Cell { value: Value::text(""), formula: Some("=IF(TRUE,DISPIMG(\"id1\",1),\"\")".into()) },
    );
    run_split(&mut app, &ctx, |p| {
        assert_eq!(p.group_keys(), ["甲", "空白", "乙"]);
    })
    .unwrap();
    assert_eq!(app.wb.sheets[2].formula_of(1, 1), Some("_xlfn.DISPIMG(\"id1\",1)"));
}

#[test]
fn only_the_chosen_split_group_can_require_snapshot_approval() {
    use crate::test_env::FixtureSheets;
    use sheetcore::table::Table;
    let env = TestEnv::new("m3-split-warning");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.doc.collab.auto_share = false;
    let sh = app.wb.fixture_sheet_mut(0);
    sh.name = "Source".into();
    fill(sh, 0, &[
        &["Dept", "Units", "Due", "", "Rate"],
        &["A", "10", "", "", "7"],
        &["B", "9", "", "", "22"],
    ]);
    sh.set(1, 2, Cell { value: Value::Number(70.), formula: Some("=B2*E2".into()) });
    sh.set(2, 2, Cell { value: Value::Number(18.), formula: Some("=B3*2".into()) });
    sh.tables.push(Table {
        name: "T_Detail".into(), display: "T_Detail".into(), range: (0, 0, 2, 2),
        header_row: true, columns: ["Dept", "Units", "Due"].map(str::to_owned).to_vec(),
        column_ids: vec![1, 2, 3], ..Default::default()
    });
    app.sel = (1, 0);
    app.sel_end = app.sel;
    let mut d = open_split(&mut app, &ctx);
    let p = d.split.as_mut().unwrap();
    p.keep_formulas = true;
    p.settle(&app.split_view());
    assert_eq!(p.selected.len(), 2);
    app.dialogs.data.wps_data_dialog = Some(d);
    let history = app.undo.depth();
    click(&mut app, &ctx, "拆成 2 张表");
    let notice = draw(&mut app, &ctx);
    for needle in ["Source!C2", "B2*E2", "E2", "按值继续", "返回设置"] {
        assert!(notice.iter().any(|s| s.contains(needle)), "{needle}: {notice:?}");
    }
    assert!(panel(&app).job.is_none());
    click(&mut app, &ctx, "返回设置");
    assert_eq!(app.undo.depth(), history);
    assert_eq!(app.wb.sheets.len(), 1);
    let mut d = app.dialogs.data.wps_data_dialog.take().unwrap();
    let p = d.split.as_mut().unwrap();
    p.selected.retain(|key| key == "B");
    assert_eq!(p.selected.len(), 1);
    app.dialogs.data.wps_data_dialog = Some(d);
    click(&mut app, &ctx, "拆成 1 张表");
    frames_until(&mut app, &ctx, |a| a.dialogs.data.wps_data_dialog.is_none());
    assert_eq!(app.undo.depth().0, history.0 + 1);
    assert_eq!(app.wb.sheet(1).value(1, 2), Value::Number(18.));
    assert!(app.wb.sheet(1).formula_of(1, 2).is_some());
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheets.len(), 1);
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(70.));
}
