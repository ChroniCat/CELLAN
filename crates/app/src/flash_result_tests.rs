//! Headless pointer tests for the actual Ctrl+E result menu and progress popup.
use crate::{
    SheetApp, flash_fill::Job, i18n::pick, sheet_edit_target::SheetEditTarget, test_env::TestEnv,
};
use eframe::egui::{
    self, Context, Event, Modifiers, PointerButton, Pos2, RawInput, Rect, accesskit::Role,
};
use sheetcore::{Cell, Value};

fn fixture(ctx: &Context, source: &[&str], example: &str) -> Box<SheetApp> {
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
fn m6_flash_undo_then_fresh_shortcut_fills_every_matching_row() {
    let _env = TestEnv::new("flash-undo-then-shortcut");
    for (source, expected) in [
        (
            ["张三-研发", "李四（财务）", "王五-采购", "周六（人事）"],
            ["研发", "财务", "采购", "人事"],
        ),
        (
            [
                "姓名：张三，部门：研发",
                "姓名:李四,部门:财务",
                "部门：采购，姓名：王五",
                "赵六｜部门=人事",
            ],
            ["研发", "财务", "采购", "人事"],
        ),
        (
            [
                "本次采购由经办人：张三，提交申请。",
                "办公用品由经办人：李四，提交申请。",
                "经办人：王五，已完成付款。",
                "项目验收完成，经办人：欧阳明月。",
            ],
            ["张三", "李四", "王五", "欧阳明月"],
        ),
        (
            [
                "张三今天报销差旅费",
                "王五申请采购办公用品",
                "上午由李四出面签约",
                "这张订单转交给陈六处理",
            ],
            ["张三", "王五", "李四", "陈六"],
        ),
    ] {
        let ctx = Context::default();
        let mut app = fixture(&ctx, &source, expected[0]);
        app.wb.sheet_mut(0).set(1, 1, text(expected[1]));
        let depth = app.undo.depth().0;
        // Re-infer from the same two examples each time. Redo alone wouldn't exercise
        // stale completion markers or pattern selection after Undo.
        for round in 0..20 {
            app.sel = (2, 1);
            app.sel_end = app.sel;
            app.flash_fill_from_shortcut();
            assert_eq!(app.undo.depth(), (depth + 1, 0), "{}", app.status);
            for (row, value) in expected.iter().enumerate() {
                assert_eq!(
                    app.wb.sheet(0).value(row as u32, 1),
                    Value::text(*value),
                    "round {round}, source {}, {}",
                    source[row],
                    app.status
                );
            }
            assert!(app.apply_undo(false));
            let sh = app.wb.sheet(0);
            for row in 0..4 {
                assert_eq!(sh.value(row, 0), Value::text(source[row as usize]));
                if row < 2 {
                    assert_eq!(sh.value(row, 1), Value::text(expected[row as usize]));
                } else {
                    assert!(sh.input_state(row, 1).is_empty());
                }
            }
        }
    }
}

#[test]
fn m6_flash_completed_auto_repeats_without_job_and_relearns_after_edit() {
    use crate::flash_fill::{ASYNC_ROWS, Request};
    use std::time::{Duration, Instant};
    let _env = TestEnv::new("flash-repeat-dense");
    let ctx = Context::default();
    let mut app = fixture(&ctx, &["张三-研发", "李四-华东-销售"], "研发");
    for r in 2..=ASYNC_ROWS {
        app.wb.sheet_mut(0).set(r, 0, text("王五-华北-财务"));
    }
    let finish = |app: &mut SheetApp| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while app.editor.flash_job.is_some() || app.editor.flash_pending.is_some() {
            assert!(Instant::now() < deadline, "{}", app.status);
            let _ = frame(app, &ctx, vec![]);
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    app.flash_fill_from_shortcut();
    assert!(app.editor.flash_job.is_some());
    finish(&mut app);
    assert_eq!(
        app.wb.sheet(0).value(ASYNC_ROWS, 1),
        Value::text("财务"),
        "{}",
        app.status
    );
    let original = (app.doc_gen, app.undo.top_undo_id());
    let req = Request::selected(&[(1, 1, 1, 1)], app.sel, ASYNC_ROWS).unwrap();
    let complete = |app: &SheetApp| {
        app.editor
            .last_flash_fill
            .as_ref()
            .unwrap()
            .completed_auto(&app.flash_stamp(), &req)
    };
    assert!(complete(&app));
    app.flash_fill_from_shortcut();
    assert!(app.editor.flash_job.is_none() && app.editor.flash_pending.is_none());
    assert_eq!((app.doc_gen, app.undo.top_undo_id()), original);
    app.sel = (2, 1);
    app.sel_end = app.sel;
    assert!(!complete(&app), "移动光标后不能复用原选区");
    app.sel = (1, 1);
    app.sel_end = app.sel;
    app.app.prefs.flash_fill_source_totals = true;
    assert!(!complete(&app), "汇总选项变化后需重算");
    app.app.prefs.flash_fill_source_totals = false;
    app.begin_edit(Some("华东-销售".into()));
    assert!(app.commit_edit(None));
    let edited = app.undo.top_undo_id();
    assert!(!complete(&app));
    app.flash_fill_from_shortcut();
    assert!(app.editor.flash_job.is_some());
    finish(&mut app);
    assert_eq!(
        app.wb.sheet(0).value(ASYNC_ROWS, 1),
        Value::text("华北-财务"),
        "{}",
        app.status
    );
    assert!(app.apply_undo(false));
    assert_eq!(app.undo.top_undo_id(), edited);
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::text("华东-销售"));
    assert_eq!(app.wb.sheet(0).value(ASYNC_ROWS, 1), Value::text("财务"));
}

#[test]
fn m6_flash_repeat_skips_unchanged_results_but_rechecks_styles_and_ownership() {
    use crate::flash_fill::Request;
    let _env = TestEnv::new("flash-repeat-ownership");
    let ctx = Context::default();
    let mut app = fixture(
        &ctx,
        &[
            "张三-研发",
            "李四-华东-销售",
            "王五-华北-财务",
            "陈六-华中-人事",
            "赵七-西部-采购",
        ],
        "研发",
    );
    app.flash_fill_from_shortcut();
    let session = app.editor.last_flash_fill.as_ref().expect("首次填充");
    let single = Request::selected(&[(1, 1, 1, 1)], (1, 1), 4).unwrap();
    let sh = app.wb.sheet(0);
    let version = sh.cell_version().clone();
    assert!(
        session
            .retry(sh, &single, None, |_, _| panic!("重复按键无需逐格检查"))
            .is_none()
    );
    let alternative = session.retry(sh, &single, Some(0), |_, _| true).unwrap();
    assert_eq!(alternative.overwrite.as_ref().unwrap().len(), 4);
    assert!(std::sync::Arc::ptr_eq(
        alternative.allowed.as_ref().unwrap(),
        alternative.overwrite.as_ref().unwrap(),
    ));
    let mut style = app.wb.styles.get(0).clone();
    style.format = "@".into();
    let id = app.wb.styles.intern(style);
    app.wb.sheet_mut(0).set_style(2, 1, id);
    let sh = app.wb.sheet(0);
    assert_eq!(sh.cell_version(), &version);
    let inspected = std::cell::Cell::new(false);
    assert!(
        session
            .retry(sh, &single, None, |_, _| {
                inspected.set(true);
                true
            })
            .is_none()
    );
    assert!(inspected.get(), "样式变化时不能只依赖单元格内容版本");
    app.wb.sheet_mut(0).hidden_rows_user.insert(3);
    let alternative = session
        .retry(app.wb.sheet(0), &single, Some(0), |r, _| r != 4)
        .unwrap();
    assert_eq!(
        alternative.overwrite.as_deref().unwrap(),
        &std::collections::HashSet::from([1])
    );

    // A hidden manual correction survives a successful retry of a different
    // row. Revealing it must make it evidence again, without another edit.
    let mut app = fixture(
        &ctx,
        &[
            "张三-研发",
            "李四-华东-销售",
            "无分隔符",
            "待提供",
            "王五-华北-财务",
        ],
        "研发",
    );
    app.flash_fill_from_shortcut();
    let sh = app.wb.sheet_mut(0);
    sh.set(1, 1, text("华东-销售"));
    sh.hidden_rows_user.insert(1);
    sh.set(2, 0, text("赵六-华中-人事"));
    let retry = app
        .editor
        .last_flash_fill
        .as_ref()
        .unwrap()
        .unmatched_request(app.wb.sheet(0), |_, _| true)
        .unwrap();
    assert_eq!(retry.examples.as_deref(), Some([0].as_slice()));
    app.start_flash_fill(retry, None, false).unwrap();
    assert_eq!(
        app.wb.sheet(0).value(2, 1),
        Value::text("人事"),
        "{}",
        app.status
    );
    let version = app.wb.sheet(0).cell_version().clone();
    app.wb.sheet_mut(0).hidden_rows_user.remove(&1);
    assert_eq!(app.wb.sheet(0).cell_version(), &version);
    let retry = app
        .editor
        .last_flash_fill
        .as_ref()
        .unwrap()
        .unmatched_request(app.wb.sheet(0), |_, _| true)
        .unwrap();
    assert_eq!(retry.examples.as_deref(), Some([0, 1].as_slice()));
    assert!(retry.expected_rule.is_none());
    assert_eq!(
        retry.allowed.as_deref().unwrap(),
        &std::collections::HashSet::from([3])
    );
    assert!(retry.overwrite.as_deref().unwrap().is_empty());
}

#[test]
fn m6_flash_small_retry_bounds_results_unmatched_and_history() {
    use crate::flash_fill::Request;
    use std::collections::HashSet;
    let _env = TestEnv::new("flash-small-retry");
    let ctx = Context::default();
    let mut app = fixture(
        &ctx,
        &[
            "张三-研发",
            "无分隔符",
            "李四-华东-销售",
            "王五-华北-财务",
            "未提供",
            "赵六-华中-人事",
            "未填写",
        ],
        "研发",
    );
    app.flash_fill_from_shortcut();
    let original = app.undo.top_undo_id();
    let session = app.editor.last_flash_fill.as_ref().expect("首次填充");
    assert_eq!(session.unmatched, [1, 4, 6]);
    app.wb.sheet_mut(0).set(1, 1, text("选区外"));
    app.wb.sheet_mut(0).set(2, 1, text("华东-销售"));
    app.sel = (2, 1);
    app.sel_end = (5, 1);
    let selected = Request::selected(&[(2, 1, 5, 1)], app.sel, 6).unwrap();
    let retry = session
        .retry(app.wb.sheet(0), &selected, None, |r, _| {
            assert!((2..=5).contains(&r), "不能触碰选区外的历史结果：{r}");
            true
        })
        .unwrap();
    assert_eq!(retry.examples.as_deref(), Some([0, 2].as_slice()));
    assert_eq!(retry.overwrite.as_deref().unwrap(), &HashSet::from([3, 5]));
    assert_eq!(retry.allowed.as_deref().unwrap(), &HashSet::from([3, 4, 5]));
    app.flash_fill_from_shortcut();
    assert_eq!(
        app.wb.sheet(0).value(3, 1),
        Value::text("华北-财务"),
        "{}",
        app.status
    );
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::text("华中-人事"));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::text("选区外"));
    assert!(app.wb.sheet(0).input_state(4, 1).is_empty());
    assert!(app.wb.sheet(0).input_state(6, 1).is_empty());
    assert!(app.apply_undo(false));
    assert_eq!(app.undo.top_undo_id(), original);
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::text("华东-销售"));
    assert_eq!(app.wb.sheet(0).value(3, 1), Value::text("财务"));
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::text("人事"));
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

    // Undo must invalidate the completed-range shortcut even for asynchronous jobs.
    app.sel = (1, 1);
    app.sel_end = app.sel;
    app.flash_fill_from_shortcut();
    assert!(app.editor.flash_job.is_some(), "{}", app.status);
    let retry = Instant::now();
    while app.editor.flash_job.is_some() || app.editor.flash_pending.is_some() {
        assert!(retry.elapsed() < Duration::from_secs(15), "{}", app.status);
        let _ = frame(&mut app, &ctx, vec![]);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(app.undo.depth(), (initial.0 + 1, 0), "{}", app.status);
    for row in 1..=last {
        assert_eq!(
            app.wb.sheet(0).value(row, 1),
            Value::Number((row + 1) as f64)
        );
    }
}

#[test]
fn retry_selects_only_flash_results_still_owned_by_the_session() {
    let _env = TestEnv::new("ocr-fg04-retry");
    for how in ["formula", "clear", "normal"] {
        let ctx = Context::default();
        let mut app = fixture(
            &ctx,
            &["13812345678", "13900001111", "123", "13623456789", "456"],
            "138****5678",
        );
        app.flash_fill_from_shortcut();
        let menu = pick("智能填充 ▾", "Flash Fill ▾");
        if how != "normal" {
            app.sel = (1, 1);
            app.sel_end = app.sel;
            app.begin_edit(Some(
                match how {
                    "formula" => "=100+23",
                    "literal" => "manual",
                    _ => "",
                }
                .into(),
            ));
            let ok = app.commit_edit(None);
            assert!(ok);
        }
        app.sel = (2, 0);
        app.sel_end = app.sel;
        app.begin_edit(Some("'15112223333".into()));
        assert!(app.commit_edit(None));
        app.sel = (2, 1);
        app.sel_end = app.sel;
        assert!(app.editor.last_flash_fill.is_some());
        click(&mut app, &ctx, menu);
        click(
            &mut app,
            &ctx,
            pick("仅重试未匹配行", "Retry unmatched only"),
        );
        assert_eq!(
            app.wb.sheet(0).value(2, 1),
            Value::Text("151****3333".into())
        );
        assert!(app.editor.flash_pending.is_none());
        if how == "formula" {
            assert_eq!(app.wb.sheet(0).formula_of(1, 1), Some("=100+23"));
        }
        if how == "clear" {
            assert!(app.wb.sheet(0).input_state(1, 1).is_empty());
        }
        click(&mut app, &ctx, menu);
        click(
            &mut app,
            &ctx,
            pick("选择本次填充结果", "Select filled cells"),
        );
        let rects = app.sel_rects();
        let selected = |row, col| {
            rects
                .iter()
                .any(|&(r0, c0, r1, c1)| r0 <= row && row <= r1 && c0 <= col && col <= c1)
        };
        assert_eq!(selected(1, 1), how == "normal", "{how} {rects:?}");
        assert!(selected(2, 1) && selected(3, 1));
        assert!(!selected(2, 0) && !selected(4, 1));
    }
}

// These fixtures call the Ctrl+E handler and Ctrl+Enter commit path without a physical keyboard.
#[test]
fn m204_flash_validates_final_list_formula_in_both_directions() {
    use sheetcore::dv::{DataValidation, DvKind, DvStyle};
    let env = TestEnv::new("m204-flash-source");
    env.sc("SC_AUTO_SHARE", "0");
    for (list, expr, allow) in [
        ("=$C$1:$C$1", "=B2+30", false),
        ("=$C$1:$C$1", "=B2+10", true),
        ("=$B$4:$B$4", "=B2+30", true),
        ("=$B$2:$B$2", "=B2+30", false),
    ] {
        let ctx = Context::default();
        let mut a = fixture(&ctx, &["5元", "20元", "30元", "30元"], "5");
        let s = crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0);
        s.set(
            0,
            1,
            Cell {
                value: Value::Number(5.),
                formula: None,
            },
        );
        s.set(
            0,
            2,
            Cell {
                value: Value::Empty,
                formula: Some(expr.into()),
            },
        );
        s.dv = vec![DataValidation {
            kind: DvKind::List,
            ranges: vec![(2, 1, 2, 1)],
            f1: list.into(),
            error_style: DvStyle::Stop,
            show_error: true,
            ..Default::default()
        }];
        a.recalc_all_and_deps_adaptive();
        let old = if expr.ends_with("30") { 30. } else { 10. };
        assert_eq!(a.wb.sheet(0).value(0, 2), Value::Number(old));
        let initial = (a.undo.depth(), a.doc_gen, a.wb.dirty);
        a.flash_fill_from_shortcut();
        assert!(a.editor.flash_pending.is_none(), "{}", a.status);
        let values = |sh: &sheetcore::Sheet| [1, 2, 3].map(|r| sh.value(r, 1));
        let key = match (list, expr) {
            ("=$C$1:$C$1", "=B2+30") => 0,
            ("=$C$1:$C$1", _) => 1,
            ("=$B$4:$B$4", _) => 2,
            _ => 3,
        };
        crate::edit_regression_tests::m204_probe_file(&env, &a.wb, &format!("flash-{key}"));
        if allow {
            assert_eq!(
                values(a.wb.sheet(0)),
                [20., 30., 30.].map(Value::Number),
                "{}",
                a.status
            );
            assert_eq!(a.wb.sheet(0).value(0, 2), Value::Number(old + 20.));
            assert_eq!(a.undo.depth(), (1, 0));
            a.do_undo(false);
        } else {
            assert_eq!(
                (a.undo.depth(), a.doc_gen, a.wb.dirty),
                initial,
                "{list} {expr}"
            );
        }
        assert_eq!(
            values(a.wb.sheet(0)),
            [Value::Empty, Value::Empty, Value::Empty]
        );
        assert_eq!(a.wb.sheet(0).value(0, 2), Value::Number(old));
    }
}

#[test]
fn m204_percent_list_uses_the_proposed_format_without_leaking_rejected_styles() {
    use sheetcore::{
        dv::{DataValidation, DvKind, DvStyle},
        style::CellStyle,
    };
    let env = TestEnv::new("m204-percent");
    env.sc("SC_AUTO_SHARE", "0");
    for flash in [false, true] {
        for preset in [false, true] {
            for valid in [true, false] {
                let ctx = Context::default();
                let raw = if valid { "13%" } else { "14%" };
                let label = format!("税率{raw}");
                let mut a = fixture(&ctx, &["税率12%", &label, "税率15%"], "12%");
                let sid = a.wb.styles.intern(CellStyle {
                    format: "0%".into(),
                    ..Default::default()
                });
                let s = crate::test_env::FixtureSheets::fixture_sheet_mut(&mut a.wb, 0);
                s.set(
                    0,
                    1,
                    Cell {
                        value: Value::Number(0.12),
                        formula: None,
                    },
                );
                s.set_style(0, 1, sid);
                if preset {
                    s.set_style(1, 1, sid);
                    s.set_style(2, 1, sid);
                }
                s.dv = vec![DataValidation {
                    kind: DvKind::List,
                    ranges: vec![(1, 1, 2, 1)],
                    f1: "\"13%,15%\"".into(),
                    error_style: DvStyle::Stop,
                    show_error: true,
                    ..Default::default()
                }];
                let before = (a.doc_gen, a.undo.depth(), a.wb.dirty, a.wb.styles.len());
                if flash {
                    a.flash_fill_from_shortcut();
                } else {
                    a.sel_end = (2, 1);
                    a.begin_edit(Some(raw.into()));
                    assert_eq!(a.commit_edit_fill_selection(), valid, "{}", a.status);
                }
                if valid {
                    assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
                    assert_eq!(a.wb.display_cell(0, 1, 1), "13%");
                    assert_eq!(
                        a.wb.display_cell(0, 2, 1),
                        if flash { "15%" } else { "13%" }
                    );
                    assert!(
                        matches!(a.wb.sheet(0).value(1, 1), Value::Number(n) if (n-0.13).abs()<1e-10)
                    );
                    a.do_undo(false);
                } else {
                    assert_eq!(
                        (a.doc_gen, a.undo.depth(), a.wb.dirty, a.wb.styles.len()),
                        before
                    );
                }
                for r in [1, 2] {
                    assert_eq!(a.wb.sheet(0).value(r, 1), Value::Empty);
                    assert_eq!(a.wb.sheet(0).style_of(r, 1), if preset { sid } else { 0 });
                }
            }
        }
    }
}

#[cfg(test)]
mod m5p2a_r;
