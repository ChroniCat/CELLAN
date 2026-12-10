#![cfg(test)]

use super::tests::{call, pending_app};
use super::*;
use crate::test_env::TestEnv;
use sheetcore::xlsx;
use std::time::{Duration, Instant};

const WRITE: &str = "for i in range(batch_start,batch_end):\n    wb_set_cell(i+1,1,i+1)";

fn begin(app: &mut SheetApp, ctx: &egui::Context, code: &str, mode: &str) {
    app.finish_ai_round(String::new(),None,Ok(vec![call("job","run_python",
        json!({"summary":"连续写入","code":code,"repeat":{"mode":mode,"total":5,"batch_size":2,"unit":"rows"}}))]),ctx);
    super::tests::finish_calculations(app, ctx);
    assert!(
        app.ai.confirmation_label.is_some(),
        "{:?}",
        app.ai.messages.last()
    );
}
fn poll_until(app: &mut SheetApp, ctx: &egui::Context, until: impl Fn(&SheetApp) -> bool) {
    let end = Instant::now() + Duration::from_secs(15);
    while !until(app) {
        assert!(
            Instant::now() < end,
            "{} {:?}",
            app.ai.status_hint,
            app.ai.messages.last()
        );
        app.poll_ai(ctx);
        std::thread::sleep(Duration::from_millis(2));
    }
}
fn boundary(app: &mut SheetApp, ctx: &egui::Context) {
    app.ai_schedule_action(schedule::Action::Pause, ctx);
    poll_until(app, ctx, |a| {
        a.ai.active_round
            .as_ref()
            .is_some_and(|t| t.pause_state() == Some((true, false)))
    });
}
fn drain(app: &mut SheetApp, ctx: &egui::Context) {
    poll_until(app, ctx, |a| !a.ai.busy || a.ai.rx.is_some());
    if let Some(c) = app.ai.cancel.take() {
        c.cancel();
    }
    app.ai.rx = None;
}
fn saved_app(ctx: &egui::Context, path: &std::path::Path) -> SheetApp {
    let mut app = pending_app(ctx);
    app.wb = xlsx::load(path).unwrap();
    app.ai.active_round.as_mut().unwrap().view = app.ai_view_now();
    app.refresh_ai_baseline();
    app
}

#[test]
fn schedule_once_pins_target_pauses_uses_one_reply_and_undo() {
    let _env = TestEnv::new("plan-confirm");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    assert!(sheetcore::sheet_ops::insert_sheet(
        &mut app.wb,
        1,
        sheetcore::model::Sheet::new("Other")
    ));
    app.refresh_ai_baseline();
    begin(&mut app, &ctx, WRITE, "workbook");
    app.set_ai_execution_mode_with_persist(AiExecutionMode::Turbo, false, &ctx);
    assert!(app.ai.confirmation_label.is_some());
    assert!(app.switch_sheet_view(1));
    app.answer_ai_confirmation(true, &ctx);
    boundary(&mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(2.));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Empty);
    assert_eq!(app.ai.round, 1);
    assert_eq!(app.ai.schedule_board.progress.as_ref().unwrap().done, 2);
    let _ = ctx.run(Default::default(), |ctx| app.draw_ai_panel(ctx));
    app.ai_schedule_action(schedule::Action::Continue, &ctx);
    drain(&mut app, &ctx);
    let turn = app.ai.active_round.as_ref().unwrap();
    let replies: Vec<_> = turn
        .messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["tool_call_id"], "job");
    let r: JsonValue = serde_json::from_str(replies[0]["content"].as_str().unwrap()).unwrap();
    assert_eq!(r["schedule"]["completed"], 5, "{r}");
    assert_eq!(r["schedule"]["batches"], 3);
    assert_eq!(app.ai.round, 2);
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::Number(5.));
    assert_eq!(app.wb.sheet(1).value(0, 0), Value::Empty);
    assert_eq!(app.ai.messages[0].undo_ids.len(), 3);
    app.stop_ai_generation();
    app.undo_last_ai_change();
    for row in 0..5 {
        assert_eq!(app.wb.sheet(0).value(row, 0), Value::Empty);
    }
}

#[test]
fn schedule_recalculates_before_the_next_slice_reads_formulas() {
    let _env = TestEnv::new("plan-calc");
    let ctx = egui::Context::default();
    let mut app = pending_app(&ctx);
    let code = r#"if batch_start == 0:
    wb_set_cell(1, 1, 21)
    wb_set_cell(1, 2, None, formula="=A1*2")
else:
    v = wb_read_range("B1:B1")["values"][0][0]
    assert v == 42, str(v)
    for i in range(batch_start, batch_end):
        wb_set_cell(i + 1, 3, v)"#;
    begin(&mut app, &ctx, code, "workbook");
    app.answer_ai_confirmation(true, &ctx);
    drain(&mut app, &ctx);
    let progress = app.ai.schedule_board.progress.as_ref().unwrap();
    assert_eq!(progress.done, 5, "{:?}", progress.failures);
    assert_eq!(app.wb.sheet(0).value(4, 2), Value::Number(42.));
}

#[test]
fn schedule_rejects_mixed_calls_mutation_during_approval_and_cancel() {
    let _env = TestEnv::new("plan-reject");
    let ctx = egui::Context::default();
    for approved in [false, true] {
        let mut app = pending_app(&ctx);
        begin(&mut app, &ctx, WRITE, "workbook");
        if approved {
            app.doc_gen += 1;
        }
        app.answer_ai_confirmation(approved, &ctx);
        assert!(!app.ai.busy);
        assert!(!app.undo.can_undo());
    }
    let mut app = pending_app(&ctx);
    app.finish_ai_round(
        String::new(),
        None,
        Ok(vec![
            call("x", "run_python", json!({"code":"wb_set_cell(1,1,99)"})),
            call(
                "job",
                "run_python",
                json!({"code":WRITE,"repeat":{"total":2,"batch_size":1}}),
            ),
        ]),
        &ctx,
    );
    assert!(app.ai.confirmation_label.is_none());
    assert!(!app.undo.can_undo());
    app.stop_ai_generation();
    let mut app = pending_app(&ctx);
    begin(&mut app, &ctx, WRITE, "workbook");
    app.answer_ai_confirmation(true, &ctx);
    boundary(&mut app, &ctx);
    app.stop_ai_generation();
    for _ in 0..5 {
        app.poll_ai(&ctx);
    }
    assert_eq!(app.undo.depth(), (1, 0));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Empty);
}

#[test]
fn schedule_does_not_continue_after_error_or_changed_attachment() {
    let env = TestEnv::new("plan-error");
    let ctx = egui::Context::default();
    let dir = env.path("source");
    std::fs::create_dir(&dir).unwrap();
    let mut app = pending_app(&ctx);
    app.ai.add_sandbox_mount(app.doc_uid, dir.clone());
    begin(&mut app, &ctx, WRITE, "workbook");
    app.answer_ai_confirmation(true, &ctx);
    boundary(&mut app, &ctx);
    std::fs::write(dir.join("new.txt"), "new").unwrap();
    app.ai_schedule_action(schedule::Action::Continue, &ctx);
    drain(&mut app, &ctx);
    assert!(
        app.ai.messages[0]
            .error
            .as_ref()
            .unwrap()
            .contains("输入文件")
    );
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Empty);
    let mut app = pending_app(&ctx);
    begin(
        &mut app,
        &ctx,
        &format!("{WRITE}\nif batch_start == 2:\n    1/0"),
        "workbook",
    );
    app.answer_ai_confirmation(true, &ctx);
    drain(&mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Empty);
    assert_eq!(app.undo.depth(), (1, 0));
    let p = app.ai.schedule_board.progress.as_ref().unwrap();
    assert_eq!((p.done, p.failures.len()), (2, 1));
    app.stop_ai_generation();
}

#[test]
fn schedule_export_resume_checks_outputs_and_never_resends_history() {
    let env = TestEnv::new("plan-export");
    let ctx = egui::Context::default();
    let source = env.path("book.xlsx");
    let out = env.path("output");
    std::fs::create_dir(&out).unwrap();
    xlsx::save_atomic(&source, &sheetcore::Workbook::new_blank()).unwrap();
    let mut app = saved_app(&ctx, &source);
    app.ai.sandbox_output_dir = Some(out.clone());
    begin(
        &mut app,
        &ctx,
        "for i in range(batch_start,batch_end):\n    export_new_xlsx(str(i)+'.xlsx', {'Data':[[i]]})",
        "export",
    );
    app.answer_ai_confirmation(true, &ctx);
    boundary(&mut app, &ctx);
    drop(app);
    let old = std::fs::read(out.join("0.xlsx")).unwrap();
    for changed in [true, false] {
        let mut app = saved_app(&ctx, &source);
        app.ai.busy = false;
        app.ai.active_round = None;
        app.ai.sandbox_output_dir = Some(out.clone());
        if changed {
            std::fs::write(out.join("0.xlsx"), "changed").unwrap();
        } else {
            std::fs::write(out.join("0.xlsx"), &old).unwrap();
        }
        app.ai_schedule_action(schedule::Action::Recover, &ctx);
        super::tests::finish_calculations(&mut app, &ctx);
        assert!(
            app.ai.confirmation_label.is_some(),
            "{}",
            app.ai.schedule_board.notice
        );
        app.answer_ai_confirmation(true, &ctx);
        drain(&mut app, &ctx);
        assert!(!app.ai.busy);
        assert_eq!(app.ai.round, 1);
        assert_eq!(
            std::fs::read_dir(&out).unwrap().count(),
            if changed { 2 } else { 5 }
        );
        if changed {
            assert!(
                app.ai
                    .messages
                    .last()
                    .unwrap()
                    .error
                    .as_ref()
                    .unwrap()
                    .contains("导出文件")
            );
        } else {
            assert_eq!(std::fs::read(out.join("0.xlsx")).unwrap(), old);
            assert!(
                checkpoint::load::<schedule::Journal>(&source)
                    .unwrap()
                    .is_none()
            );
        }
    }
}

#[test]
fn schedule_unsaved_prefix_is_rebuilt_only_after_local_reconfirmation() {
    let env = TestEnv::new("plan-reopen");
    let ctx = egui::Context::default();
    let source = env.path("book.xlsx");
    xlsx::save_atomic(&source, &sheetcore::Workbook::new_blank()).unwrap();
    let mut app = saved_app(&ctx, &source);
    begin(&mut app, &ctx, WRITE, "workbook");
    app.answer_ai_confirmation(true, &ctx);
    boundary(&mut app, &ctx);
    drop(app);
    let mut app = saved_app(&ctx, &source);
    app.ai.busy = false;
    app.ai.active_round = None;
    app.ai_schedule_action(schedule::Action::Recover, &ctx);
    super::tests::finish_calculations(&mut app, &ctx);
    assert!(
        app.ai
            .confirmation_label
            .as_ref()
            .unwrap()
            .contains("从第 1 项恢复")
    );
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    app.answer_ai_confirmation(true, &ctx);
    drain(&mut app, &ctx);
    assert!(!app.ai.busy);
    assert_eq!(app.ai.round, 1);
    for row in 0..5 {
        assert_eq!(
            app.wb.sheet(0).value(row, 0),
            Value::Number((row + 1) as f64)
        );
    }
}

#[test]
fn schedule_saved_prefix_survives_continue_and_a_second_interruption() {
    let env = TestEnv::new("plan-save-prefix");
    let ctx = egui::Context::default();
    let source = env.path("book.xlsx");
    xlsx::save_atomic(&source, &sheetcore::Workbook::new_blank()).unwrap();
    let mut app = saved_app(&ctx, &source);
    begin(&mut app, &ctx, WRITE, "workbook");
    app.answer_ai_confirmation(true, &ctx);
    boundary(&mut app, &ctx);
    let generation = app.doc_gen;
    app.tasks.start_save_checked(
        &mut app.wb,
        source.clone(),
        None,
        Some(generation),
        None,
        |_| None,
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        assert!(Instant::now() < deadline);
        if let Some(result) = app.tasks.poll_save(&mut app.wb) {
            let (_, applied) = result.unwrap();
            if applied {
                app.doc_gen = app.doc_gen.wrapping_add(1);
            }
            break;
        }
        app.poll_ai(&ctx);
        std::thread::sleep(Duration::from_millis(2));
    }
    app.poll_ai(&ctx);
    poll_until(&mut app, &ctx, |a| !a.ai.schedule_board.saving());
    assert!(
        app.ai
            .schedule_board
            .resume
            .as_ref()
            .unwrap()
            .resume_note()
            .contains("从第 3 项恢复")
    );
    app.ai_schedule_action(schedule::Action::Continue, &ctx);
    boundary(&mut app, &ctx);
    assert_eq!(app.wb.sheet(0).value(3, 0), Value::Number(4.));
    drop(app);
    let mut app = saved_app(&ctx, &source);
    app.ai.busy = false;
    app.ai.active_round = None;
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Empty);
    app.ai_schedule_action(schedule::Action::Recover, &ctx);
    super::tests::finish_calculations(&mut app, &ctx);
    assert!(
        app.ai
            .confirmation_label
            .as_ref()
            .unwrap()
            .contains("从第 3 项恢复")
    );
    app.answer_ai_confirmation(true, &ctx);
    drain(&mut app, &ctx);
    assert_eq!(app.undo.depth(), (2, 0));
    for row in 0..5 {
        assert_eq!(
            app.wb.sheet(0).value(row, 0),
            Value::Number((row + 1) as f64)
        );
    }
    assert!(
        checkpoint::load::<schedule::Journal>(&source)
            .unwrap()
            .is_some()
    );
}
#[test]
fn schedule_recovery_rejects_changed_sources_and_stays_offline() {
    let env = TestEnv::new("plan-local");
    let ctx = egui::Context::default();
    let source = env.path("book.xlsx");
    let attachment = env.path("input.txt");
    std::fs::write(&attachment, "one").unwrap();
    xlsx::save_atomic(&source, &sheetcore::Workbook::new_blank()).unwrap();
    let mut app = saved_app(&ctx, &source);
    app.ai.add_sandbox_mount(app.doc_uid, attachment.clone());
    begin(&mut app, &ctx, WRITE, "workbook");
    app.answer_ai_confirmation(true, &ctx);
    boundary(&mut app, &ctx);
    drop(app);
    std::fs::write(&attachment, "two").unwrap();
    for incomplete in [true, false] {
        let mut app = saved_app(&ctx, &source);
        app.ai.busy = false;
        app.ai.active_round = None;
        app.wb.load_incomplete = incomplete;
        app.ai.add_sandbox_mount(app.doc_uid, attachment.clone());
        app.ai_schedule_action(schedule::Action::Recover, &ctx);
        super::tests::finish_calculations(&mut app, &ctx);
        if !incomplete {
            app.answer_ai_confirmation(true, &ctx);
        }
        drain(&mut app, &ctx);
        assert!(app.ai.messages.last().unwrap().error.is_some());
        assert!(!app.ai.busy);
        assert_eq!(app.ai.round, 1);
        assert!(!app.undo.can_undo());
    }
}
#[test]
fn schedule_partial_file_mismatch_never_recommends_whole_batch_replay() {
    let env = TestEnv::new("plan-partial");
    let ctx = egui::Context::default();
    let dir = env.path("input");
    std::fs::create_dir_all(&dir).unwrap();
    let mut app = pending_app(&ctx);
    app.ai.add_sandbox_mount(app.doc_uid, dir);
    begin(
        &mut app,
        &ctx,
        &format!("{WRITE}\nverify_files(['/input/missing.jpg'])"),
        "workbook",
    );
    app.answer_ai_confirmation(true, &ctx);
    drain(&mut app, &ctx);
    assert_eq!(app.undo.depth(), (1, 0));
    let t = app.ai.active_round.as_ref().unwrap();
    let r: JsonValue =
        serde_json::from_str(t.messages.last().unwrap()["content"].as_str().unwrap()).unwrap();
    assert_eq!(r["recovery"]["replay_entire_batch"], false);
    assert_eq!(r["session_reset"], true);
    app.finish_ai_round("完成".into(), None, Ok(vec![]), &ctx);
    assert!(app.ai.messages[0].content.contains("连续计划中断"));
}
