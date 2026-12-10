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
    click_when_ready(app, ctx, label, || {});
}

fn click_when_ready(app: &mut SheetApp, ctx: &Context, label: &str, before_press: impl FnOnce()) {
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
        .find(|n| matches!(n.role(), Role::Button | Role::RadioButton) && n.label() == Some(label))
        .unwrap_or_else(|| {
            panic!(
                "未找到「{label}」，可用按钮 {:?}，状态 {}",
                tree.nodes
                    .iter()
                    .filter(|(_, n)| matches!(n.role(), Role::Button | Role::RadioButton))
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
    before_press();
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
    for finish_on_press in [false, true] {
        let ctx = Context::default();
        let mut app = fixture(&ctx, &["张三-研发", "李四-销售"], "研发");
        let before = (
            app.doc_gen,
            app.undo.top_undo_id(),
            app.wb.sheet(0).cell_version().clone(),
        );
        // Keep the receiving channel open without racing a worker or a wall-clock delay.
        let (job, sender) =
            Job::pending_for_test(SheetEditTarget::current(&app, app.sel), app.flash_stamp());
        app.editor.flash_job = Some(job);
        let req = crate::flash_fill::Request::selected(&[(0, 1, 1, 1)], app.sel, 1).unwrap();
        let plan = req.plan(&app.wb, 0, None).unwrap();
        // The worker completes on the exact frame when Cancel is pressed.
        click_when_ready(&mut app, &ctx, "取消", || {
            if finish_on_press {
                assert!(sender.send((req, Ok(vec![plan]))).is_ok());
            }
        });
        assert!(app.editor.flash_pending.is_none());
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
}

fn num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}
fn text(t: &str) -> Cell {
    Cell {
        value: Value::text(t),
        formula: None,
    }
}

#[test]
fn m6_flash_ambiguous_amounts_preview_choice_cancel_and_stale() {
    let _env = TestEnv::new("flash-choose-amount");
    for action in ["cancel", "accept", "stale", "lock"] {
        let ctx = Context::default();
        let mut app = fixture(
            &ctx,
            &[
                "应收100元 已付100元",
                "应收250元 已付80元",
                "应收60元 已付30元",
            ],
            "100",
        );
        app.wb.sheet_mut(0).set(0, 1, num(100.));
        let initial = app.undo.depth();
        app.flash_fill_from_shortcut();
        assert_eq!(app.undo.depth(), initial, "{}", app.status);
        let p = app
            .editor
            .flash_pending
            .as_ref()
            .expect("两种金额不能自动写入");
        let plan = &p.plans[0];
        let idx = plan
            .previews
            .iter()
            .position(|samples| samples.iter().any(|s| s.ends_with("80")))
            .unwrap();
        let label = plan.candidates[idx].clone();
        assert!(app.wb.sheet(0).input_state(1, 1).is_empty());
        match action {
            "stale" => {
                app.wb.sheet_mut(0).set(1, 0, text("金额已变化"));
                let _ = frame(&mut app, &ctx, vec![]);
                assert!(app.status.contains("取消"));
            }
            "cancel" => click(&mut app, &ctx, pick("取消", "Cancel")),
            _ => {
                click(&mut app, &ctx, &label);
                assert!(app.wb.sheet(0).input_state(1, 1).is_empty());
                if action == "lock" {
                    let now = app.lock_now();
                    app.doc.collab.locks.request(0, 2, 1, 93, "协作者", now);
                }
                click(
                    &mut app,
                    &ctx,
                    pick("按所选规律填充", "Use selected pattern"),
                );
            }
        }
        assert!(app.editor.flash_pending.is_none(), "{}", app.status);
        if action == "accept" {
            assert_eq!(
                app.wb.sheet(0).value(1, 1),
                Value::Number(80.),
                "{}",
                app.status
            );
            assert_eq!(app.wb.sheet(0).value(2, 1), Value::Number(30.));
            assert!(app.apply_undo(false));
        } else {
            assert_eq!(app.undo.depth(), initial);
        }
        assert!(app.wb.sheet(0).input_state(1, 1).is_empty());
        assert!(app.wb.sheet(0).input_state(2, 1).is_empty());
    }
}

#[test]
fn m6_flash_validation_batch_accept_inspect_cancel_and_stop() {
    use sheetcore::dv::{DataValidation, DvKind, DvStyle};
    let _env = TestEnv::new("flash-dv-notices");
    for action in ["accept", "cancel", "inspect", "stop", "change", "lock"] {
        let ctx = Context::default();
        let mut app = fixture(&ctx, &["5元", "20元", "30元"], "5");
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 1, num(5.));
        for (r, style) in [
            (1, DvStyle::Information),
            (
                2,
                if action == "stop" {
                    DvStyle::Stop
                } else {
                    DvStyle::Warning
                },
            ),
        ] {
            sh.dv.push(DataValidation {
                ranges: vec![(r, 1, r, 1)],
                kind: DvKind::Whole,
                f1: "1".into(),
                f2: "10".into(),
                error_style: style,
                ..Default::default()
            });
        }
        let initial = app.undo.depth();
        app.flash_fill_from_shortcut();
        assert_eq!(app.undo.depth(), initial, "{}", app.status);
        if action == "stop" {
            assert!(app.status.contains("B3"), "{}", app.status);
            assert!(app.editor.flash_pending.is_none());
            continue;
        }
        assert!(
            app.editor.flash_pending.as_ref().is_some_and(|p| p.ask()),
            "{}",
            app.status
        );
        match action {
            "change" => {
                app.wb.sheet_mut(0).dv[1].error_style = DvStyle::Stop;
                let _ = frame(&mut app, &ctx, vec![]);
                assert!(app.status.contains("取消"));
            }
            "cancel" => click(&mut app, &ctx, pick("取消", "Cancel")),
            "inspect" => {
                click(
                    &mut app,
                    &ctx,
                    pick("查看问题单元格", "Select flagged cells"),
                );
                assert_eq!((app.sel, app.sel_end), ((1, 1), (2, 1)));
            }
            _ => {
                if action == "lock" {
                    let now = app.lock_now();
                    app.doc.collab.locks.request(0, 2, 1, 93, "协作者", now);
                }
                click(&mut app, &ctx, pick("继续填充", "Continue"));
            }
        }
        assert!(app.editor.flash_pending.is_none(), "{}", app.status);
        if action == "accept" {
            assert_eq!(
                app.wb.sheet(0).value(1, 1),
                Value::Number(20.),
                "{}",
                app.status
            );
            assert_eq!(app.wb.sheet(0).value(2, 1), Value::Number(30.));
            assert!(app.apply_undo(false));
        } else {
            assert_eq!(app.undo.depth(), initial);
        }
        assert!(app.wb.sheet(0).input_state(1, 1).is_empty());
        assert!(app.wb.sheet(0).input_state(2, 1).is_empty());
    }
}

#[test]
fn m6_flash_navigate_select_and_retry_only_unmatched() {
    let _env = TestEnv::new("flash-retry-missed");
    let ctx = Context::default();
    let mut app = fixture(
        &ctx,
        &["13812345678", "13900001111", "123", "13623456789", "456"],
        "138****5678",
    );
    app.flash_fill_from_shortcut();
    let original = app.undo.top_undo_id();
    let menu = pick("智能填充 ▾", "Flash Fill ▾");
    for (label, pos) in [
        (pick("定位未匹配单元格", "Go to unmatched cell"), (2, 1)),
        (pick("下一处", "Next"), (4, 1)),
        (pick("上一处", "Previous"), (2, 1)),
        (pick("选择本次填充结果", "Select filled cells"), (1, 1)),
        (pick("选择全部未匹配单元格", "Select all unmatched"), (2, 1)),
    ] {
        click(&mut app, &ctx, menu);
        click(&mut app, &ctx, label);
        assert_eq!(app.sel, pos, "{label} {}", app.status);
        assert_eq!(app.undo.top_undo_id(), original);
    }
    assert_eq!(app.doc.view.extra_sel, vec![(4, 1, 4, 1)]);
    let sh = app.wb.sheet_mut(0);
    sh.set(1, 0, text("18812340000"));
    sh.set(2, 0, text("15112223333"));
    sh.set(4, 0, text("15345556666"));
    click(&mut app, &ctx, menu);
    click(
        &mut app,
        &ctx,
        pick("仅重试未匹配行", "Retry unmatched only"),
    );
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::text("139****1111"));
    assert_eq!(
        app.wb.sheet(0).value(2, 1),
        Value::text("151****3333"),
        "{}",
        app.status
    );
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::text("153****6666"));
    assert!(app.apply_undo(false));
    assert_eq!(app.undo.top_undo_id(), original);
    assert!(app.wb.sheet(0).input_state(2, 1).is_empty());
    assert!(app.wb.sheet(0).input_state(4, 1).is_empty());
}

#[test]
fn m6_flash_split_choice_keeps_siblings_and_selected_sources() {
    let _env = TestEnv::new("flash-split-choose");
    let ctx = Context::default();
    let mut app = fixture(
        &ctx,
        &["张三-研发", "李四-华东-销售", "王五-华北-财务"],
        "张三",
    );
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 2, text("研发"));
    for (r, v) in ["张三-研发", "钱六-法务", "赵七-人事"].iter().enumerate() {
        sh.set(r as u32, 3, text(v));
    }
    // A4 is intentionally empty. A sparse source must not be mistaken for
    // another destination, and D must not become the source of C.
    sh.set(4, 0, text("韩梅-西北-采购"));
    app.sel = (0, 0);
    app.sel_end = (4, 2);
    app.flash_fill_from_shortcut();
    assert_eq!(
        app.wb.sheet(0).value(1, 2),
        Value::text("销售"),
        "{}",
        app.status
    );
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::text("李四"));
    let title = pick("智能填充 ▾", "Flash Fill ▾");
    click(&mut app, &ctx, title);
    click(&mut app, &ctx, "「-」之后");
    assert_eq!(
        app.wb.sheet(0).value(1, 2),
        Value::text("华东-销售"),
        "{}",
        app.status
    );
    let session = app.editor.last_flash_fill.as_ref().unwrap();
    assert_eq!(session.columns().count(), 2);
    assert_eq!(session.coordinates(true).len(), 6);
    assert_eq!(app.wb.sheet(0).value(4, 2), Value::text("西北-采购"));
    assert!(app.wb.sheet(0).input_state(3, 2).is_empty());
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(1, 2), Value::text("销售"));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::text("李四"));
}

#[test]
fn m6_flash_cancel_after_validation_before_commit() {
    let _env = TestEnv::new("flash-before-commit");
    let ctx = Context::default();
    let mut app = fixture(&ctx, &["张三-研发", "李四-销售"], "研发");
    let before = app.undo.top_undo_id();
    let req = crate::flash_fill::Request::selected(&[(0, 1, 1, 1)], app.sel, 1).unwrap();
    let plan = req.plan(&app.wb, 0, None).unwrap();
    let pending = crate::flash_fill::Pending::new(
        SheetEditTarget::current(&app, app.sel),
        app.flash_stamp(),
        req,
        vec![plan],
        vec![],
    );
    app.validate_and_apply_flash(pending, None, true).unwrap();
    click(&mut app, &ctx, pick("取消", "Cancel"));
    assert!(app.editor.flash_pending.is_none());
    assert!(app.status.contains("已取消"), "{}", app.status);
    assert_eq!(before, app.undo.top_undo_id());
    assert!(app.wb.sheet(0).input_state(1, 1).is_empty());
}

#[test]
fn m6_flash_dense_auto_fill_finishes_without_fixed_wait() {
    use std::time::{Duration, Instant};
    let _env = TestEnv::new("flash-dense-frames");
    let ctx = Context::default();
    let mut app = fixture(&ctx, &["1元"], "1");
    let last = crate::flash_fill::ASYNC_ROWS;
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 1, num(1.));
    for r in 1..=last {
        sh.set(r, 0, text(&format!("{}元", r + 1)));
    }
    let initial = app.undo.depth();
    let start = Instant::now();
    app.flash_fill_from_shortcut();
    assert!(app.editor.flash_job.is_some());
    while app.editor.flash_job.is_some() {
        assert!(start.elapsed() < Duration::from_secs(15), "{}", app.status);
        let _ = frame(&mut app, &ctx, vec![]);
        std::thread::sleep(Duration::from_millis(1));
    }
    let ready = start.elapsed();
    // Drive the actual deferred validation / submit flow with no wall-clock delay.
    for _ in 0..4 {
        if app.editor.flash_pending.is_none() {
            break;
        }
        let _ = frame(&mut app, &ctx, vec![]);
    }
    assert!(app.editor.flash_pending.is_none(), "{}", app.status);
    eprintln!(
        "Ctrl+E {last} writes, plan {ready:?}, through commit {:?}",
        start.elapsed()
    );
    assert_eq!(app.undo.depth(), (initial.0 + 1, 0), "{}", app.status);
    assert_eq!(
        app.wb.sheet(0).value(last, 1),
        Value::Number((last + 1) as f64)
    );
    assert_eq!(
        app.editor
            .last_flash_fill
            .as_ref()
            .unwrap()
            .coordinates(true)
            .len(),
        last as usize
    );
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(0).input_state(last, 1).is_empty());
}
