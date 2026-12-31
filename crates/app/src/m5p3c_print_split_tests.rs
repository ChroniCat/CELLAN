#![cfg(test)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Pos2, RawInput, Rect, Vec2};
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::sparkline::{EmptyAs, SparkKind, Sparkline};

use crate::i18n::{self, AppLang};
use crate::small_dialogs::review_security::{open_proof, proof_apply_fix, proof_window};
use crate::spark_view::{build_series, build_shapes_from_series};
use crate::test_env::TestEnv;
use crate::{SheetApp, theme};

struct LangGuard(AppLang);

impl LangGuard {
    fn set(lang: AppLang) -> Self {
        let prev = i18n::current_lang();
        i18n::set_current_lang(lang);
        Self(prev)
    }
}

impl Drop for LangGuard {
    fn drop(&mut self) {
        i18n::set_current_lang(self.0);
    }
}

fn new_test_app(ctx: &egui::Context) -> Box<SheetApp> {
    let desired_lang = i18n::current_lang();
    let mut app = SheetApp::new_with_context(ctx, None);
    app.app.prefs.lang = desired_lang as u8;
    i18n::set_current_lang(desired_lang);
    app.workspace.detached_canvas = false;
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;
    app.doc.collab.auto_share = false;
    app
}

fn text_cell(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn num_cell(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn put_row(sh: &mut sheetcore::Sheet, row: u32, cells: &[&str]) {
    for (col, val) in cells.iter().enumerate() {
        if val.is_empty() {
            continue;
        }
        let cell = if let Ok(n) = val.parse::<f64>() {
            num_cell(n)
        } else {
            text_cell(val)
        };
        sh.set(row, col as u32, cell);
    }
}

fn run_ui_frame(
    ctx: &egui::Context,
    size: Vec2,
    time: &mut f64,
    events: Vec<egui::Event>,
    mut draw: impl FnMut(&egui::Context),
) -> egui::FullOutput {
    *time += 0.03_f64;
    ctx.run(
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            time: Some(*time),
            events,
            ..Default::default()
        },
        |c| draw(c),
    )
}

fn collect_texts(out: &egui::FullOutput) -> Vec<String> {
    fn walk(shape: &egui::Shape, acc: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(t) => acc.push(t.galley.text().to_string()),
            egui::Shape::Vec(v) => {
                for s in v {
                    walk(s, acc);
                }
            }
            _ => {}
        }
    }
    let mut acc = Vec::new();
    for cs in &out.shapes {
        walk(&cs.shape, &mut acc);
    }
    acc
}

fn find_exact_text_center(out: &egui::FullOutput, exact: &str) -> Option<Pos2> {
    fn walk(shape: &egui::Shape, exact: &str) -> Option<Pos2> {
        match shape {
            egui::Shape::Text(t) if t.galley.text() == exact => {
                Some(t.pos + t.galley.size() * 0.5_f32)
            }
            egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, exact)),
            _ => None,
        }
    }
    out.shapes.iter().find_map(|cs| walk(&cs.shape, exact))
}

fn click_pos(
    ctx: &egui::Context,
    size: Vec2,
    time: &mut f64,
    pos: Pos2,
    mut draw: impl FnMut(&egui::Context),
) -> egui::FullOutput {
    let _ = run_ui_frame(ctx, size, time, vec![egui::Event::PointerMoved(pos)], &mut draw);
    for pressed in [true, false] {
        let _ = run_ui_frame(
            ctx,
            size,
            time,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            &mut draw,
        );
    }
    let _ = run_ui_frame(ctx, size, time, vec![], &mut draw);
    run_ui_frame(ctx, size, time, vec![], &mut draw)
}

fn settle_split_preview(
    ctx: &egui::Context,
    app: &mut SheetApp,
    size: Vec2,
    time: &mut f64,
    expected_substr: &str,
) -> egui::FullOutput {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last = run_ui_frame(ctx, size, time, vec![], |c| app.show_wps_data_tools(c));
    while Instant::now() < deadline {
        last = run_ui_frame(ctx, size, time, vec![], |c| app.show_wps_data_tools(c));
        let texts = collect_texts(&last);
        if texts.iter().any(|t| t.contains(expected_substr)) {
            // Paint one extra settled frame so layout and text are stable.
            return run_ui_frame(ctx, size, time, vec![], |c| app.show_wps_data_tools(c));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    last
}

fn accesskit_button_disabled(out: &egui::FullOutput, label: &str) -> Option<bool> {
    let tree = out.platform_output.accesskit_update.as_ref()?;
    tree.nodes.iter().find_map(|(_, n)| {
        (n.role() == egui::accesskit::Role::Button && n.label() == Some(label))
            .then(|| n.is_disabled())
    })
}

#[test]
fn m5p3c_1300_split_dialog_clarifies_multi_column_skip_blank_only_omits_all_blank() {
    let _env = TestEnv::new("m5p3c_1300_split_blank_ui");
    let size = Vec2::new(1440.0_f32, 1200.0_f32);

    for (lang, add_col_lbl, own_group_lbl, leave_out_lbl, expected_group) in [
        (
            AppLang::ZhCn,
            "+ 再加一列",
            "单独成一组",
            "不输出",
            "研发-空白",
        ),
        (
            AppLang::EnUs,
            "+ Add Column",
            "Own Group",
            "Leave Out",
            "研发-空白",
        ),
    ] {
        let _lang = LangGuard::set(lang);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = new_test_app(&ctx);
        let sh = app.wb.sheet_mut(0);
        put_row(sh, 0, &["部门", "岗位", "金额"]);
        put_row(sh, 1, &["市场", "销售", "10"]);
        put_row(sh, 2, &["研发", "", "20"]);
        put_row(sh, 3, &["", "", "30"]);
        put_row(sh, 4, &["", "开发", "40"]);

        app.open_data_tool("SplitTable");
        let mut t = 0.0_f64;
        // 2+ passes so the Split window lays out and paints.
        let out0 = settle_split_preview(&ctx, &mut app, size, &mut t, "市场");

        // Add second grouping column.
        let add_pos = find_exact_text_center(&out0, add_col_lbl)
            .unwrap_or_else(|| panic!("missing button {add_col_lbl:?} in {:?}", collect_texts(&out0)));
        let out1 = click_pos(&ctx, size, &mut t, add_pos, |c| app.show_wps_data_tools(c));

        // Open blanks combo box and select Skip ("不输出" / "Leave Out").
        let combo_pos = find_exact_text_center(&out1, own_group_lbl)
            .unwrap_or_else(|| panic!("missing blanks combo {own_group_lbl:?}"));
        let out2 = click_pos(&ctx, size, &mut t, combo_pos, |c| app.show_wps_data_tools(c));
        let skip_pos = find_exact_text_center(&out2, leave_out_lbl)
            .unwrap_or_else(|| panic!("missing option {leave_out_lbl:?} in {:?}", collect_texts(&out2)));
        let _ = click_pos(&ctx, size, &mut t, skip_pos, |c| app.show_wps_data_tools(c));

        let settled = settle_split_preview(&ctx, &mut app, size, &mut t, expected_group);
        let texts = collect_texts(&settled);
        let joined = texts.join("\n");
        let lower = joined.to_lowercase();

        assert!(
            joined.contains("研发-空白") && joined.contains("空白-开发"),
            "preview must retain partially blank composite groups for {lang:?}: {texts:?}"
        );
        if lang == AppLang::ZhCn {
            assert!(
                (joined.contains("所有分组列") || joined.contains("全部分组列"))
                    && joined.contains("空白"),
                "ZH multi-column Skip UI must clarify that only rows with all grouping columns blank are omitted, got:\n{joined}"
            );
        } else {
            assert!(
                lower.contains("all grouping columns") && lower.contains("blank"),
                "EN multi-column Skip UI must clarify that only rows with all grouping columns blank are omitted, got:\n{joined}"
            );
        }
    }
}

#[test]
fn m5p3c_1301_split_dialog_clarifies_visible_fill_down_and_merged_anchor_rules() {
    let _env = TestEnv::new("m5p3c_1301_split_fill_hidden_ui");
    let size = Vec2::new(1440.0_f32, 1200.0_f32);

    for (lang, visible_lbl, own_group_lbl, fill_down_lbl) in [
        (
            AppLang::ZhCn,
            "只拆分可见行",
            "单独成一组",
            "沿用上一行的值",
        ),
        (
            AppLang::EnUs,
            "Visible rows only",
            "Own Group",
            "Use Value Above",
        ),
    ] {
        let _lang = LangGuard::set(lang);
        for merged in [false, true] {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let mut app = new_test_app(&ctx);
            let sh = app.wb.sheet_mut(0);
            put_row(sh, 0, &["部门", "金额"]);
            put_row(sh, 1, &["市场", "10"]);
            put_row(sh, 2, &["研发", "20"]);
            put_row(sh, 3, &["", "30"]);
            if merged {
                sh.merge_range(2, 0, 3, 0);
            }
            sh.hidden_rows.insert(2);

            app.open_data_tool("SplitTable");
            let mut t = 0.0_f64;
            let out0 = settle_split_preview(&ctx, &mut app, size, &mut t, "市场");

            // Toggle "Visible rows only".
            let vis_pos = find_exact_text_center(&out0, visible_lbl)
                .unwrap_or_else(|| panic!("missing checkbox {visible_lbl:?}"));
            let out1 = click_pos(&ctx, size, &mut t, vis_pos, |c| app.show_wps_data_tools(c));

            // Select "Use Value Above" ("沿用上一行的值").
            let combo_pos = find_exact_text_center(&out1, own_group_lbl)
                .unwrap_or_else(|| panic!("missing blanks combo {own_group_lbl:?}"));
            let out2 = click_pos(&ctx, size, &mut t, combo_pos, |c| app.show_wps_data_tools(c));
            let fill_pos = find_exact_text_center(&out2, fill_down_lbl)
                .unwrap_or_else(|| panic!("missing option {fill_down_lbl:?}"));
            let _ = click_pos(&ctx, size, &mut t, fill_pos, |c| app.show_wps_data_tools(c));

            let expected_preview = match (lang, merged) {
                (AppLang::ZhCn, false) => "市场（2 行）",
                (AppLang::ZhCn, true) => "研发（1 行）",
                (AppLang::EnUs, false) => "市场 (2 rows)",
                (AppLang::EnUs, true) => "研发 (1 rows)",
                _ => unreachable!(),
            };
            let settled = settle_split_preview(&ctx, &mut app, size, &mut t, expected_preview);
            let texts = collect_texts(&settled);
            let joined = texts.join("\n");
            let lower = joined.to_lowercase();

            assert!(
                joined.contains(expected_preview),
                "preview mismatch for lang={lang:?} merged={merged}: expected {expected_preview:?}, got:\n{joined}"
            );
            if !merged {
                assert!(
                    !joined.contains("研发（") && !joined.contains("研发 ("),
                    "unmerged hidden row should not emit 研发 group: {texts:?}"
                );
            }
            if lang == AppLang::ZhCn {
                assert!(
                    joined.contains("上一可见") && joined.contains("合并") && joined.contains("锚点"),
                    "ZH visible+FillDown UI must clarify previous visible row vs merged anchor, got:\n{joined}"
                );
            } else {
                assert!(
                    lower.contains("previous visible")
                        && lower.contains("merged")
                        && lower.contains("anchor"),
                    "EN visible+FillDown UI must clarify previous visible row vs merged anchor, got:\n{joined}"
                );
            }
        }
    }
}

#[test]
fn m5p3c_1463_print_studio_no_scaling_resets_prior_custom_scale_to_100() {
    let _env = TestEnv::new("m5p3c_1463_no_scaling");
    let _lang = LangGuard::set(AppLang::ZhCn);
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let size = Vec2::new(1800.0_f32, 2200.0_f32);

    let click_studio_row = |app: &mut SheetApp, time: &mut f64, label: &str| {
        app.print_studio.watermark_open = true;
        for _ in 0..3 {
            let _ = run_ui_frame(&ctx, size, time, vec![], |c| app.draw_print_studio(c));
        }
        let mut target: Option<Pos2> = None;
        for _ in 0..8 {
            let out = run_ui_frame(&ctx, size, time, vec![], |c| app.draw_print_studio(c));
            let pos = find_exact_text_center(&out, label)
                .unwrap_or_else(|| panic!("missing Print Studio label {label:?}"));
            if let Some((re, cl)) = app.print_studio.last_wm_size_slider_rect {
                if cl.shrink(4.0_f32).contains(pos) {
                    target = Some(pos);
                    break;
                }
                let hover = Pos2::new(re.center().x, cl.center().y);
                let delta_y = (cl.center().y - pos.y).clamp(-280.0_f32, 280.0_f32);
                let _ = run_ui_frame(
                    &ctx,
                    size,
                    time,
                    vec![
                        egui::Event::PointerMoved(hover),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: Vec2::new(0.0_f32, delta_y),
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    |c| app.draw_print_studio(c),
                );
                for _ in 0..4 {
                    let _ = run_ui_frame(&ctx, size, time, vec![], |c| app.draw_print_studio(c));
                }
            } else {
                target = Some(pos);
                break;
            }
        }
        let pos = target.unwrap_or_else(|| panic!("could not scroll {label:?} into view"));
        let _ = click_pos(&ctx, size, time, pos, |c| app.draw_print_studio(c));
    };

    // 1. Preset 50% scale -> click Fit 1x1 -> click No Scaling -> must reset scale to 100% (1.0).
    let mut app = new_test_app(&ctx);
    app.print_studio.printers_requested = true;
    app.dialogs.page_setup.print_preview = true;
    app.wb.sheet_mut(0).set(0, 0, num_cell(100.0_f64));
    app.wb.sheet_mut(0).page.fit_to_page = false;
    app.wb.sheet_mut(0).page.scale = 50;

    let initial_layout = sheetcore::print::paginate(
        app.wb.sheet(0),
        &sheetcore::print::effective_page_setup(&app.wb, 0),
    );
    assert!((initial_layout.scale - 0.5_f32).abs() < 1e-4_f32);

    let mut t = 0.0_f64;
    click_studio_row(&mut app, &mut t, "调整为一页 (1×1)");
    assert!(app.wb.sheet(0).page.fit_to_page);
    assert_eq!(
        (app.wb.sheet(0).page.fit_width, app.wb.sheet(0).page.fit_height),
        (1, 1)
    );

    click_studio_row(&mut app, &mut t, "无缩放（按实际比例）");
    assert!(!app.wb.sheet(0).page.fit_to_page);
    assert_eq!(
        app.wb.sheet(0).page.scale,
        100,
        "clicking No Scaling must reset prior 50% scale back to 100%"
    );
    let final_layout = sheetcore::print::paginate(
        app.wb.sheet(0),
        &sheetcore::print::effective_page_setup(&app.wb, 0),
    );
    assert!(
        (final_layout.scale - 1.0_f32).abs() < 1e-4_f32,
        "effective preview/print layout scale must be 1.0 after No Scaling, got {}",
        final_layout.scale
    );

    // 2. Directly clicking No Scaling while already in manual 50% mode also resets scale to 100%.
    app.wb.sheet_mut(0).page.fit_to_page = false;
    app.wb.sheet_mut(0).page.scale = 50;
    click_studio_row(&mut app, &mut t, "无缩放（按实际比例）");
    assert!(!app.wb.sheet(0).page.fit_to_page);
    assert_eq!(app.wb.sheet(0).page.scale, 100);
}

#[test]
fn m5p3c_1502_winloss_sparkline_grid_and_print_axis_parity() {
    let _env = TestEnv::new("m5p3c_1502_spark_parity");
    let pal = theme::palette_for(theme::AppTheme::Light);
    let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0_f32, 24.0_f32));
    let expected_grid_mid = rect.shrink2(Vec2::new(2.0_f32, 2.0_f32)).center().y;

    for (vals, axis) in [
        ([1.0_f64, 2.0_f64, 3.0_f64, 4.0_f64], true),
        ([1.0_f64, 1.0_f64, 1.0_f64, -100.0_f64], true),
        ([1.0_f64, 1.0_f64, 1.0_f64, -100.0_f64], false),
    ] {
        let sp = Sparkline {
            r: 0,
            c: 4,
            rect: (0, 0, 0, 3),
            kind: SparkKind::WinLoss,
            negative: true,
            axis,
            ..Default::default()
        };

        // Grid rendering via spark_view.
        let raw: Arc<[Option<f64>]> = Arc::from(vals.map(Some));
        let series = build_series(raw, EmptyAs::Gap);
        let grid_shapes = build_shapes_from_series(rect, 1.0_f32, &sp, &series, pal);
        let grid_lines: Vec<f32> = grid_shapes
            .iter()
            .filter_map(|s| match s {
                egui::Shape::LineSegment { points, .. } => Some(points[0].y),
                _ => None,
            })
            .collect();

        // Print rendering via sheetcore::print::page_ops.
        let mut wb = Workbook::new_blank();
        for (c, v) in vals.into_iter().enumerate() {
            wb.sheet_mut(0).set(0, c as u32, num_cell(v));
        }
        wb.sheet_mut(0).sparklines.push(sp);
        wb.sheet_mut(0).page.gridlines = false;
        wb.sheet_mut(0).page.print_area = Some((0, 4, 0, 4));
        let layout = sheetcore::print::paginate(
            wb.sheet(0),
            &sheetcore::print::effective_page_setup(&wb, 0),
        );
        let print_out = sheetcore::print::page_ops(&wb, 0, &layout, 0);

        assert_eq!(
            grid_lines.len(),
            usize::from(axis),
            "grid WinLoss axis count mismatch for vals={vals:?} axis={axis}"
        );
        assert_eq!(
            print_out.lines.len(),
            grid_lines.len(),
            "print WinLoss axis count must match grid for vals={vals:?} axis={axis}: print={:?}",
            print_out.lines
        );
        if axis {
            assert!(
                (grid_lines[0] - expected_grid_mid).abs() <= 1.0_f32,
                "grid WinLoss axis y={} expected near midpoint={expected_grid_mid}",
                grid_lines[0]
            );
            let print_mid = print_out.rects[0].1;
            assert!(
                (print_out.lines[0].1 - print_mid).abs() < 1e-3_f32,
                "print WinLoss axis y={} must match midpoint={print_mid} (grid parity)",
                print_out.lines[0].1
            );
        }
    }
}

#[test]
fn m5p3c_1653_proof_dialog_disables_auto_fix_for_advisory_mixed_punct_and_fixes_identical() {
    let _env = TestEnv::new("m5p3c_1653_proof_dialog");
    let size = Vec2::new(1440.0_f32, 900.0_f32);

    // 1. Advisory-only mixed punctuation cells ("可以吗？！", "标点，。"):
    //    both ZH and EN dialogs must label them advisory-only and disable Fix All.
    for (lang, fix_all_lbl, fix_one_lbl) in [
        (AppLang::ZhCn, "修正全部", "修正此单元格"),
        (AppLang::EnUs, "Fix All", "Fix Active Cell"),
    ] {
        let _lang = LangGuard::set(lang);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        crate::install_fonts(&ctx);
        let mut app = new_test_app(&ctx);
        app.wb.sheet_mut(0).set(0, 0, text_cell("可以吗？！"));
        app.wb.sheet_mut(0).set(1, 0, text_cell("标点，。"));
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.dialogs.review.proof_only_sel = false;

        open_proof(&mut *app);
        assert_eq!(app.dialogs.review.proof_list.len(), 2);

        let mut t = 0.0_f64;
        // Run 2+ passes so the egui::Window lays out and paints.
        let _ = run_ui_frame(&ctx, size, &mut t, vec![], |c| proof_window(&mut *app, c));
        let out = run_ui_frame(&ctx, size, &mut t, vec![], |c| proof_window(&mut *app, c));

        let joined = collect_texts(&out).join("\n");
        let lower = joined.to_lowercase();
        if lang == AppLang::ZhCn {
            assert!(
                joined.contains("仅提示"),
                "ZH proof dialog must mark mixed punctuation as advisory-only: {joined}"
            );
        } else {
            assert!(
                lower.contains("advisory"),
                "EN proof dialog must mark mixed punctuation as advisory-only: {joined}"
            );
        }
        assert_eq!(
            accesskit_button_disabled(&out, fix_all_lbl),
            Some(true),
            "{fix_all_lbl:?} must be disabled when only advisory mixed punctuation is listed"
        );
        assert_eq!(
            accesskit_button_disabled(&out, fix_one_lbl),
            Some(true),
            "{fix_one_lbl:?} must be disabled on an advisory-only active cell"
        );

        app.wb.dirty = false;
        proof_apply_fix(&mut *app, false);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("可以吗？！".into()));
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("标点，。".into()));
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
    }

    // 2. Mixed sheet with all 4 inputs: Fix All fixes ONLY "两句。。" -> "两句。" (1 undo step),
    //    ignores "想想……", leaves "可以吗？！" & "标点，。" intact, and then disables Fix All.
    let _lang = LangGuard::set(AppLang::ZhCn);
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    crate::install_fonts(&ctx);
    let mut app = new_test_app(&ctx);
    app.wb.sheet_mut(0).set(0, 0, text_cell("可以吗？！"));
    app.wb.sheet_mut(0).set(1, 0, text_cell("标点，。"));
    app.wb.sheet_mut(0).set(2, 0, text_cell("两句。。"));
    app.wb.sheet_mut(0).set(3, 0, text_cell("想想……"));
    app.sel = (2, 0);
    app.sel_end = (2, 0);
    app.dialogs.review.proof_only_sel = false;

    open_proof(&mut *app);
    assert_eq!(app.dialogs.review.proof_list.len(), 3);

    let mut t = 0.0_f64;
    let _ = run_ui_frame(&ctx, size, &mut t, vec![], |c| proof_window(&mut *app, c));
    let out_before = run_ui_frame(&ctx, size, &mut t, vec![], |c| proof_window(&mut *app, c));
    assert_eq!(
        accesskit_button_disabled(&out_before, "修正全部"),
        Some(false),
        "Fix All must be enabled when at least one auto-fixable issue exists"
    );

    proof_apply_fix(&mut *app, false);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("可以吗？！".into()));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("标点，。".into()));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("两句。".into()));
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Text("想想……".into()));
    assert_eq!(app.undo.depth(), (1, 0));
    assert_eq!(app.dialogs.review.proof_list.len(), 2);

    let _ = run_ui_frame(&ctx, size, &mut t, vec![], |c| proof_window(&mut *app, c));
    let out_after = run_ui_frame(&ctx, size, &mut t, vec![], |c| proof_window(&mut *app, c));
    assert_eq!(
        accesskit_button_disabled(&out_after, "修正全部"),
        Some(true),
        "Fix All must become disabled once only advisory mixed punctuation remains"
    );
}
