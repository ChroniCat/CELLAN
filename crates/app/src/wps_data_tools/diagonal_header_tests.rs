//! 「斜线表头向导」无头交互、单/双斜线布局、合并单元格、清除与 OOXML 往返回归测试。

use super::diagonal_header::{DiagonalHeaderEvent, DiagonalHeaderPanel, done_message};
use super::split::SplitView;
use crate::test_env::TestEnv;
use crate::theme;
use eframe::egui::{self, Pos2, Rect, Vec2};
use sheetcore::diagonal_header::{
    self, DIAG_HEADER_SHAPE_PREFIX, DiagonalKind, DiagonalLineWeight, MIN_DOUBLE_HEIGHT_PX,
    MIN_DOUBLE_WIDTH_PX, MIN_SINGLE_HEIGHT_PX, MIN_SINGLE_WIDTH_PX,
};
use sheetcore::model::{Value, Workbook};
use sheetcore::textbox::{ShapeKind, TextBox};

fn collect_text_shapes(shape: &egui::Shape, out: &mut Vec<(String, Rect)>) {
    match shape {
        egui::Shape::Text(t) => {
            let text = t.galley.text().to_owned();
            let rect = Rect::from_min_size(t.pos, t.galley.size());
            out.push((text, rect));
        }
        egui::Shape::Vec(children) => {
            for child in children {
                collect_text_shapes(child, out);
            }
        }
        _ => {}
    }
}

fn render_panel(
    ctx: &egui::Context,
    panel: &mut DiagonalHeaderPanel,
    wb: &Workbook,
    sheet_idx: usize,
    size: Vec2,
    events: Vec<egui::Event>,
) -> (DiagonalHeaderEvent, Vec<(String, Rect)>) {
    let view = SplitView {
        book: wb,
        recalc: false,
        room: false,
    };
    let mut ev = DiagonalHeaderEvent::None;
    let out = ctx.run(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            events,
            ..Default::default()
        },
        |ctx| {
            ev = panel.show(ctx, &view, sheet_idx);
        },
    );
    let mut labels = Vec::new();
    for cs in &out.shapes {
        collect_text_shapes(&cs.shape, &mut labels);
    }
    (ev, labels)
}

fn settle_panel(
    ctx: &egui::Context,
    panel: &mut DiagonalHeaderPanel,
    wb: &Workbook,
    sheet_idx: usize,
    size: Vec2,
) -> (DiagonalHeaderEvent, Vec<(String, Rect)>) {
    let _ = render_panel(ctx, panel, wb, sheet_idx, size, Vec::new());
    let _ = render_panel(ctx, panel, wb, sheet_idx, size, Vec::new());
    render_panel(ctx, panel, wb, sheet_idx, size, Vec::new())
}

fn click_label(
    ctx: &egui::Context,
    panel: &mut DiagonalHeaderPanel,
    wb: &Workbook,
    sheet_idx: usize,
    size: Vec2,
    target: &str,
) -> DiagonalHeaderEvent {
    let (_, labels) = settle_panel(ctx, panel, wb, sheet_idx, size);
    let (_, rect) = labels
        .into_iter()
        .find(|(t, _)| t == target)
        .unwrap_or_else(|| panic!("label `{target}` not found in DiagonalHeaderPanel"));
    let pos = rect.center();
    let press = vec![
        egui::Event::PointerMoved(pos),
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
    ];
    let _ = render_panel(ctx, panel, wb, sheet_idx, size, press);
    let release = vec![
        egui::Event::PointerMoved(pos),
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ];
    let (ev, _) = render_panel(ctx, panel, wb, sheet_idx, size, release);
    ev
}

#[test]
fn diagonal_header_panel_live_preview_apply_clear_and_compact_viewports() {
    let _env = TestEnv::new("diagonal-header-ui-panel");
    let prev_theme = theme::current_theme();
    let mut wb = Workbook::new_blank();

    for th in [theme::AppTheme::Light, theme::AppTheme::Dark] {
        theme::set_current_theme(th);
        for size in [Vec2::new(1092.0, 614.0), Vec2::new(853.0, 480.0)] {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            theme::apply_app_theme(&ctx, th);
            let view = SplitView {
                book: &wb,
                recalc: false,
                room: false,
            };
            let mut panel = DiagonalHeaderPanel::new(&view, 0, (0, 0));
            panel.spec.top_right = "月份".into();
            panel.spec.bottom_left = "部门".into();
            let (ev, labels) = settle_panel(&ctx, &mut panel, &wb, 0, size);
            assert_eq!(ev, DiagonalHeaderEvent::None);
            assert!(
                labels.iter().any(|(t, r)| t == "应用" && r.max.y <= size.y),
                "Apply button must stay inside viewport {size:?}: {labels:?}"
            );
            assert!(
                labels.iter().any(|(t, r)| t == "取消" && r.max.y <= size.y),
                "Cancel button must stay inside viewport {size:?}: {labels:?}"
            );
            assert!(
                labels.iter().any(|(t, _)| t == "月份"),
                "Live preview should display top-right title: {labels:?}"
            );
        }
    }
    theme::set_current_theme(prev_theme);

    // Click Apply in Single mode -> emits Commit plan, apply to workbook, then reopen and Clear.
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let size = Vec2::new(1092.0, 614.0);
    let view = SplitView {
        book: &wb,
        recalc: false,
        room: false,
    };
    let mut panel = DiagonalHeaderPanel::new(&view, 0, (0, 0));
    panel.spec.top_right = "季度".into();
    panel.spec.bottom_left = "项目".into();
    panel.spec.line_weight = DiagonalLineWeight::Medium;
    let ev = click_label(&ctx, &mut panel, &wb, 0, size, "应用");
    let DiagonalHeaderEvent::Commit(plan) = ev else {
        panic!("expected Commit event, got {ev:?}");
    };
    assert!(!plan.is_clear);
    assert!(done_message(&plan).contains("A1"));
    diagonal_header::apply_plan_to_workbook(&mut wb, 0, &plan).unwrap();

    // Reopen wizard on A1: pre-populates existing diagonal header and exposes Clear button.
    let view2 = SplitView {
        book: &wb,
        recalc: false,
        room: false,
    };
    let mut panel2 = DiagonalHeaderPanel::new(&view2, 0, (0, 0));
    assert!(panel2.has_existing);
    assert_eq!(panel2.spec().kind, DiagonalKind::Single);
    assert_eq!(panel2.spec().top_right, "季度");
    assert_eq!(panel2.spec().bottom_left, "项目");
    assert_eq!(panel2.spec().line_weight, DiagonalLineWeight::Medium);

    let clear_ev = click_label(&ctx, &mut panel2, &wb, 0, size, "清除斜线表头");
    let DiagonalHeaderEvent::Clear(clear_plan) = clear_ev else {
        panic!("expected Clear event, got {clear_ev:?}");
    };
    assert!(clear_plan.is_clear);
    diagonal_header::apply_plan_to_workbook(&mut wb, 0, &clear_plan).unwrap();
    assert!(wb.styles.get(wb.sheet(0).style_of(0, 0)).diagonal.is_none());
    assert_eq!(wb.sheet(0).value(0, 0), Value::Empty);
}

#[test]
fn diagonal_header_single_double_merged_xlsx_and_print_roundtrip() {
    let env = TestEnv::new("diagonal-header-roundtrip-print");
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).merges.merge_range(0, 2, 1, 3); // C1:D2 merged header cell
    wb.sheet_mut(0).merges_dirty = true;
    wb.sheet_mut(0).textboxes.push(TextBox {
        id: 11,
        name: "无关注释".into(),
        kind: ShapeKind::Rect,
        from: (2, 0, 0, 0),
        to: (3, 0, 1, 0),
        text: "keep".into(),
        ..Default::default()
    });

    // 1. Single slash on A1
    let view1 = SplitView {
        book: &wb,
        recalc: false,
        room: false,
    };
    let mut p1 = DiagonalHeaderPanel::new(&view1, 0, (0, 0));
    p1.spec.kind = DiagonalKind::Single;
    p1.spec.top_right = "月份".into();
    p1.spec.bottom_left = "费用".into();
    p1.spec.auto_resize = true;
    let plan1 = p1.build_apply_plan(&view1, 0).unwrap();
    diagonal_header::apply_plan_to_workbook(&mut wb, 0, &plan1).unwrap();
    assert!(wb.sheet(0).cols.size(0) >= MIN_SINGLE_WIDTH_PX);
    assert!(wb.sheet(0).rows.size(0) >= MIN_SINGLE_HEIGHT_PX);

    // 2. Double slash on merged C1:D2 (opened from covered cell D2)
    let view2 = SplitView {
        book: &wb,
        recalc: false,
        room: false,
    };
    let mut p2 = DiagonalHeaderPanel::new(&view2, 0, (1, 3));
    p2.spec.kind = DiagonalKind::Double;
    p2.spec.top_right = "地区".into();
    p2.spec.middle = "指标".into();
    p2.spec.bottom_left = "部门".into();
    p2.spec.line_color = [37, 99, 235];
    p2.spec.line_weight = DiagonalLineWeight::Medium;
    let plan2 = p2.build_apply_plan(&view2, 0).unwrap();
    assert_eq!(plan2.rect, (0, 2, 1, 3));
    assert_eq!(plan2.anchor, (0, 2));
    diagonal_header::apply_plan_to_workbook(&mut wb, 0, &plan2).unwrap();

    let (mw, mh) = diagonal_header::rect_size_px(wb.sheet(0), (0, 2, 1, 3));
    assert!(mw >= MIN_DOUBLE_WIDTH_PX - 0.5, "merged width={mw}");
    assert!(mh >= MIN_DOUBLE_HEIGHT_PX - 0.5, "merged height={mh}");
    assert_eq!(
        wb.sheet(0)
            .textboxes
            .iter()
            .filter(|tb| tb.name.starts_with(DIAG_HEADER_SHAPE_PREFIX))
            .count(),
        2
    );
    assert!(
        wb.sheet(0).textboxes.iter().any(|tb| tb.name == "无关注释"),
        "unrelated user shape must remain untouched"
    );

    // 3. Print layout renders cleanly with both native diagonal border and double-slash lines.
    let setup = wb.sheet(0).page.clone();
    let layout = sheetcore::print::paginate(wb.sheet(0), &setup);
    assert!(!layout.pages.is_empty());
    let ops = sheetcore::print::page_ops_with(&wb, 0, &layout, 0, None);
    assert!(!ops.lines.is_empty(), "print output should contain diagonal lines");
    assert!(!ops.texts.is_empty(), "print output should contain header text");

    // 4. Save to .xlsx and reopen -> both headers survive identically.
    let path = env.path("diagonal_headers.xlsx");
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let loaded = sheetcore::xlsx::load(&path).unwrap();

    let d1 = diagonal_header::detect_existing_diagonal_header(
        loaded.sheet(0),
        &loaded.styles,
        loaded.date_system,
        0,
        0,
    )
    .expect("single diagonal persists");
    assert_eq!(d1.kind, DiagonalKind::Single);
    assert_eq!(d1.top_right, "月份");
    assert_eq!(d1.bottom_left, "费用");

    let d2 = diagonal_header::detect_existing_diagonal_header(
        loaded.sheet(0),
        &loaded.styles,
        loaded.date_system,
        1,
        3,
    )
    .expect("double diagonal on merge persists");
    assert_eq!(d2.kind, DiagonalKind::Double);
    assert_eq!(d2.top_right, "地区");
    assert_eq!(d2.middle, "指标");
    assert_eq!(d2.bottom_left, "部门");
    assert_eq!(d2.line_color, [37, 99, 235]);
    assert_eq!(d2.line_weight, DiagonalLineWeight::Medium);
}

#[test]
fn diagonal_line_and_clear_preserve_literals_formula_and_whitespace_through_history() {
    use crate::test_env::FixtureSheets as _;
    let env = TestEnv::new("m2-diagonal-format-only");
    env.sc("SC_AUTO_SHARE", "0");
    let _lang = env.chinese_controls();
    let ctx = egui::Context::default();
    let mut a = crate::SheetApp::new_with_context(&ctx, None);
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.doc.collab.auto_share = false;
    a.app.autosave = false;
    let sh = a.wb.fixture_sheet_mut(0);
    sh.set(
        0,
        0,
        sheetcore::Cell {
            value: Value::Number(123.456789),
            formula: None,
        },
    );
    sh.set(
        1,
        0,
        sheetcore::Cell {
            value: Value::Empty,
            formula: Some("=A1*2".into()),
        },
    );
    sh.set(
        2,
        0,
        sheetcore::Cell {
            value: Value::text("  "),
            formula: None,
        },
    );
    sh.set(
        3,
        0,
        sheetcore::Cell {
            value: Value::text("plain"),
            formula: None,
        },
    );
    sheetcore::formula::recalc_all_force(&mut a.wb);
    let check = |w: &Workbook| {
        let sh = w.sheet(0);
        assert_eq!(sh.value(0, 0), Value::Number(123.456789));
        assert_eq!(sh.formula_of(1, 0), Some("=A1*2"));
        assert_eq!(sh.value(1, 0), Value::Number(246.913578));
        assert_eq!(sh.value(2, 0), Value::text("  "));
        assert_eq!(sh.value(3, 0), Value::text("plain"));
        assert!(sh.input_state(4, 0).is_empty());
    };
    for r in 0..5 {
        a.sel = (r, 0);
        a.sel_end = a.sel;
        let depth = a.undo.depth().0;
        for stage in 0..3 {
            a.ribbon_action("DiagonalHeader", &ctx);
            let mut dlg = a.dialogs.data.wps_data_dialog.take().unwrap();
            let panel = dlg.diagonal.as_mut().unwrap();
            panel.spec.line_color = if stage == 0 {
                [20, 50, 80]
            } else {
                [180, 0, 0]
            };
            let clear = stage == 2;
            if stage == 1 {
                assert!(panel.has_existing);
            }
            a.commit_diagonal_panel(panel, clear).unwrap();
            check(&a.wb);
            assert_eq!(a.undo.depth().0, depth + stage + 1);
            let style = a.wb.sheet(0).style_of(r, 0);
            assert_eq!(a.wb.styles.get(style).diagonal.is_some(), !clear);
            assert!(a.apply_undo(false), "{}", a.status);
            check(&a.wb);
            assert!(a.apply_undo(true), "{}", a.status);
            check(&a.wb);
        }
    }
    let p = env.path("lines.xlsx");
    sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
    env.retain_xlsx("lines421", &p);
    let mut copy = sheetcore::xlsx::load(&p).unwrap();
    sheetcore::formula::recalc_all_force(&mut copy);
    check(&copy);
    a.sel = (1, 0);
    a.sel_end = a.sel;
    let view = SplitView {
        book: &a.wb,
        recalc: false,
        room: false,
    };
    let mut panel = DiagonalHeaderPanel::new(&view, 0, (1, 0));
    panel.spec.top_right = "季度".into();
    panel.spec.bottom_left = "项目".into();
    let (_, labels) = settle_panel(&ctx, &mut panel, &a.wb, 0, Vec2::new(1024., 768.));
    assert!(labels.iter().any(|(t, _)| t == "应用并替换原内容"));
    a.commit_diagonal_panel(&panel, false).unwrap();
    assert!(a.wb.sheet(0).formula_of(1, 0).is_none());
    assert!(a.apply_undo(false), "{}", a.status);
    check(&a.wb);
}
