//! Headless pointer tests for the actual Ctrl+E result menu and progress popup.
use crate::{
    SheetApp, flash_fill::Job, i18n::pick, sheet_edit_target::SheetEditTarget, test_env::TestEnv,
};
use eframe::egui::{
    self, Context, Event, Modifiers, PointerButton, Pos2, RawInput, Rect, accesskit::Role,
};
use sheetcore::{Cell, Value};

fn fixture(ctx: &Context, source: &[&str], example: &str) -> SheetApp {
    ctx.enable_accesskit();
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.app.prefs.name_onboarded = true;
    let text = |s: &str| Cell {
        value: Value::text(s),
        formula: None,
    };
    let sh = app.wb.sheet_mut(0);
    for (row, s) in source.iter().enumerate() {
        sh.set(row as u32, 0, text(s));
    }
    sh.set(0, 1, text(example));
    app.sel = (1, 1);
    app.sel_end = app.sel;
    app
}

fn frame(app: &mut SheetApp, ctx: &Context, events: Vec<Event>) -> egui::FullOutput {
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(760., 540.))),
        events,
        ..Default::default()
    };
    ctx.run(input, |ctx| {
        app.poll_flash_fill(ctx);
        app.draw_flash_result(ctx, egui::pos2(210., 120.));
    })
}

fn click(app: &mut SheetApp, ctx: &Context, label: &str) {
    // Allow the newly opened area to finish its sizing pass before hit testing.
    let _ = frame(app, ctx, vec![]);
    let output = frame(app, ctx, vec![]);
    let tree = output
        .platform_output
        .accesskit_update
        .expect("accessibility tree");
    let bounds = tree
        .nodes
        .iter()
        .map(|(_, n)| n)
        .find(|n| n.role() == Role::Button && n.label() == Some(label))
        .unwrap_or_else(|| {
            panic!(
                "未找到「{label}」，可用按钮 {:?}，状态 {}",
                tree.nodes
                    .iter()
                    .filter(|(_, n)| n.role() == Role::Button)
                    .filter_map(|(_, n)| n.label())
                    .collect::<Vec<_>>(),
                app.status
            )
        })
        .bounds()
        .unwrap();
    let pos = egui::pos2(
        ((bounds.x0 + bounds.x1) / 2.) as f32,
        ((bounds.y0 + bounds.y1) / 2.) as f32,
    );
    for pressed in [true, false] {
        let _ = frame(
            app,
            ctx,
            vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
    }
}

#[test]
fn m6_flash_badge_switch_pattern_and_undo() {
    let _env = TestEnv::new("flash-badge-switch");
    let ctx = Context::default();
    let mut app = fixture(
        &ctx,
        &["张三-研发", "李四-华东-销售", "王五-华北-财务"],
        "研发",
    );
    app.flash_fill_from_shortcut();
    assert_eq!(
        app.wb.sheet(0).value(1, 1),
        Value::text("销售"),
        "{}",
        app.status
    );
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::text("财务"));
    let first = app.undo.top_undo_id().expect("首轮填充应创建历史");
    let title = pick("智能填充 ▾", "Flash Fill ▾");
    click(&mut app, &ctx, title);
    click(&mut app, &ctx, "「-」之后");
    assert_eq!(
        app.wb.sheet(0).value(1, 1),
        Value::text("华东-销售"),
        "{}",
        app.status
    );
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::text("华北-财务"));
    assert_ne!(app.undo.top_undo_id(), Some(first));
    click(&mut app, &ctx, title);
    click(&mut app, &ctx, pick("撤销本次填充", "Undo Flash Fill"));
    assert!(app.editor.last_flash_fill.is_none());
    assert_eq!(app.undo.top_undo_id(), Some(first));
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::text("研发"));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::text("销售"));
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::text("财务"));
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::text("华北-财务"));
}

#[test]
fn m6_flash_badge_locate_unmatched_without_mutation() {
    let _env = TestEnv::new("flash-badge-locate");
    let ctx = Context::default();
    let mut app = fixture(
        &ctx,
        &["13812345678", "13900001111", "1234567", "12"],
        "138****5678",
    );
    app.flash_fill_from_shortcut();
    assert_eq!(
        app.wb.sheet(0).value(1, 1),
        Value::text("139****1111"),
        "{}",
        app.status
    );
    assert!(app.status.contains("2 格未匹配"), "{}", app.status);
    let before = (
        app.doc_gen,
        app.undo.top_undo_id(),
        app.wb.sheet(0).cell_version().clone(),
    );
    click(&mut app, &ctx, pick("智能填充 ▾", "Flash Fill ▾"));
    click(
        &mut app,
        &ctx,
        pick("定位未匹配单元格", "Go to unmatched cell"),
    );
    assert_eq!((app.sel, app.sel_end), ((2, 1), (2, 1)));
    assert!(app.wb.sheet(0).input_state(2, 1).is_empty());
    assert!(app.wb.sheet(0).input_state(3, 1).is_empty());
    assert_eq!(
        before,
        (
            app.doc_gen,
            app.undo.top_undo_id(),
            app.wb.sheet(0).cell_version().clone()
        )
    );
}

#[test]
fn m6_flash_badge_cancel_pending_job_without_mutation() {
    let _env = TestEnv::new("flash-badge-cancel");
    let ctx = Context::default();
    let mut app = fixture(&ctx, &["张三-研发", "李四-销售"], "研发");
    let before = (
        app.doc_gen,
        app.undo.top_undo_id(),
        app.wb.sheet(0).cell_version().clone(),
    );
    // Keep the receiving channel open without racing a worker or a wall-clock delay.
    let (job, _sender) =
        Job::pending_for_test(SheetEditTarget::current(&app, app.sel), app.flash_stamp());
    app.editor.flash_job = Some(job);
    click(&mut app, &ctx, "取消");
    assert!(app.editor.flash_job.is_none(), "{}", app.status);
    assert!(
        app.status.contains("已取消") && app.status.contains("未写入"),
        "{}",
        app.status
    );
    assert!(app.editor.last_flash_fill.is_none());
    assert!(app.wb.sheet(0).input_state(1, 1).is_empty());
    assert_eq!(
        before,
        (
            app.doc_gen,
            app.undo.top_undo_id(),
            app.wb.sheet(0).cell_version().clone()
        )
    );
}
