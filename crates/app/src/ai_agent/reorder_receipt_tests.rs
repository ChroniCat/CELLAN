//! Exercise the UI scheduler and the AI pump independently. A later edit must
//! never become evidence that the AI operation succeeded.
use super::tests::number;
use super::*;
use crate::test_env::TestEnv;
use std::time::{Duration, Instant};

type Reply = mpsc::Receiver<Result<PatchCommitReceipt, String>>;

#[cfg(test)]
mod fixtures {
    use super::*;

    pub(super) fn attach(app: &mut SheetApp) {
        app.ai.bound_doc_uid = Some(app.doc_uid);
        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant,
            content: String::new(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });
    }

    pub(super) fn local(ctx: &egui::Context) -> SheetApp {
        let mut app = SheetApp::new_with_context(ctx, None);
        app.wb.sheet_mut(0).set(0, 0, number(2.));
        app.wb.sheet_mut(0).set(1, 0, number(1.));
        attach(&mut app);
        app
    }

    pub(super) fn data(action: DataOpKind, range: &str) -> PatchOp {
        PatchOp::DataOperation {
            action,
            sheet: None,
            range: range.into(),
            key_column: None,
        }
    }

    pub(super) fn sort() -> PatchOp {
        data(DataOpKind::SortAsc, "A1:A20001")
    }

    pub(super) fn submit(
        app: &mut SheetApp,
        ctx: &egui::Context,
        ops: Vec<PatchOp>,
    ) -> (CancelToken, Reply) {
        let mut patch = WorkbookPatch::new("数据操作测试", ops);
        patch.expected_revision = Some(WorkbookRevision::from_triple(app.ai_calc_revision()));
        let cancel = CancelToken::new();
        let (tx, rx) = mpsc::sync_channel(1);
        app.handle_host_commit_patch(patch, cancel.clone(), tx, ctx);
        (cancel, rx)
    }

    pub(super) fn manual_edit(app: &mut SheetApp) -> u64 {
        app.sel = (0, 3);
        app.sel_end = app.sel;
        app.begin_edit(Some("77".into()));
        assert!(app.commit_edit(None));
        app.undo
            .next_undo_id()
            .expect("manual edit must have history")
    }

    pub(super) fn poll_document_only(app: &mut SheetApp) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while app.tasks.reorder.is_some() {
            app.poll_reorder();
            assert!(Instant::now() < deadline, "{}", app.status);
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

use fixtures::*;

#[test]
fn stale_or_revoked_reorder_never_claims_or_reverts_manual_edits() {
    let _env = TestEnv::new("ai-reorder-revocation");
    let ctx = egui::Context::default();
    for mode in ["edit", "structure", "cancel", "reset"] {
        let mut app = local(&ctx);
        app.wb.sheets.push(sheetcore::Sheet::new("Other"));
        let (cancel, rx) = submit(&mut app, &ctx, vec![sort()]);
        assert!(app.tasks.reorder.is_some());
        let manual = manual_edit(&mut app);
        match mode {
            "structure" => {
                use sheetcore::structural::{Structural, apply_structural_wb};
                apply_structural_wb(&mut app.wb, 1, &Structural::InsertRows { at: 0, n: 1 });
            }
            "cancel" => cancel.cancel(),
            "reset" => app.ai.runtime_pending_host_ops.clear(),
            _ => {}
        }
        app.advance_pending_host_ops(&ctx);
        poll_document_only(&mut app);
        if mode == "reset" {
            assert!(matches!(
                rx.try_recv(),
                Err(mpsc::TryRecvError::Disconnected)
            ));
        } else {
            assert!(rx.try_recv().unwrap().is_err(), "{mode}");
        }
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(2.));
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(77.));
        assert_eq!(app.undo.next_undo_id(), Some(manual));
        assert_eq!(app.undo.depth(), (1, 0));
        assert!(app.ai.messages.last().unwrap().undo_ids.is_empty());
    }

    // Cancellation and a missing waiting slot must work without any version drift.
    for reset in [false, true] {
        let mut app = local(&ctx);
        let (cancel, _rx) = submit(&mut app, &ctx, vec![sort()]);
        assert!(app.tasks.reorder.is_some());
        if reset {
            app.ai.runtime_pending_host_ops.clear();
        } else {
            cancel.cancel();
        }
        poll_document_only(&mut app);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(2.));
        assert_eq!(app.undo.depth(), (0, 0));
    }
}

#[test]
fn scheduler_settles_exact_reorder_before_later_manual_edits() {
    let _env = TestEnv::new("ai-reorder-scheduler");
    let ctx = egui::Context::default();
    for already_sorted in [false, true] {
        let mut app = local(&ctx);
        if already_sorted {
            app.wb.sheet_mut(0).set(0, 0, number(0.));
        }
        let (_, rx) = submit(&mut app, &ctx, vec![sort()]);
        assert!(app.tasks.reorder.is_some());
        poll_document_only(&mut app);
        let revision = WorkbookRevision::from_triple(app.ai_calc_revision());
        let expected = app.undo.next_undo_id().into_iter().collect::<Vec<_>>();
        assert_eq!(expected.len(), usize::from(!already_sorted));
        assert_eq!(app.ai.messages.last().unwrap().undo_ids, expected);
        let manual = manual_edit(&mut app);
        app.advance_pending_host_ops(&ctx);
        let receipt = rx.try_recv().unwrap().unwrap();
        assert_eq!(receipt.mutated_workbook, !already_sorted);
        assert_eq!(receipt.revision_after, revision);
        assert_eq!(receipt.undo_ids, expected);
        assert!(!receipt.undo_ids.contains(&manual));
        assert_eq!(app.undo.next_undo_id(), Some(manual));
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(77.));
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Empty);
        if !already_sorted {
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.));
            assert!(app.apply_undo(false));
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(2.));
        }
    }
}

#[test]
fn async_reorder_refuses_partial_compounds_and_does_not_attach_to_manual_job() {
    let _env = TestEnv::new("ai-reorder-compound");
    let ctx = egui::Context::default();
    let mut app = local(&ctx);
    for action in [
        DataOpKind::SortAsc,
        DataOpKind::SortDesc,
        DataOpKind::Deduplicate,
    ] {
        let (_, rx) = submit(
            &mut app,
            &ctx,
            vec![
                data(DataOpKind::ClearContents, "A1"),
                data(action, "A1:A20001"),
            ],
        );
        assert!(rx.try_recv().unwrap().unwrap_err().contains("单独提交"));
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(2.));
        assert!(app.tasks.reorder.is_none());
        assert_eq!(app.undo.depth(), (0, 0));
    }
    // A sheet switch is view-only. It can precede a deferred sort without
    // a partial workbook write or a second undo entry.
    let mut switched = local(&ctx);
    let mut second = sheetcore::Sheet::new("Other");
    second.set(0, 0, number(9.));
    second.set(1, 0, number(3.));
    switched.wb.sheets.push(second);
    let (_, rx) = submit(
        &mut switched,
        &ctx,
        vec![
            PatchOp::ManageSheet {
                action: SheetOpKind::Switch,
                name: "Other".into(),
                new_name: None,
            },
            sort(),
        ],
    );
    assert!(switched.tasks.reorder.is_some());
    poll_document_only(&mut switched);
    let receipt = rx.try_recv().unwrap().unwrap();
    assert_eq!(receipt.undo_ids.len(), 1);
    assert_eq!(receipt.active_sheet, "Other");
    assert_eq!(switched.wb.sheet(1).value(0, 0), Value::Number(3.));
    assert_eq!(switched.wb.sheet(0).value(0, 0), Value::Number(2.));

    app.sort_region((0, 0, 20_000, 0), 0, true);
    assert!(app.tasks.reorder.is_some());
    let (cancel, rx) = submit(&mut app, &ctx, vec![sort()]);
    assert!(rx.try_recv().unwrap().unwrap_err().contains("上一项"));
    cancel.cancel();
    poll_document_only(&mut app);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.));
    assert_eq!(app.undo.depth(), (1, 0));
    assert!(app.ai.messages.last().unwrap().undo_ids.is_empty());
}

#[test]
fn formula_and_style_preparation_preserve_intervening_edits() {
    let _env = TestEnv::new("ai-prep-stale-manual");
    let ctx = egui::Context::default();
    for op in [
        PatchOp::FillFormulaRange {
            sheet: None,
            range: "B1:B2500".into(),
            top_left_formula: "=A1*2".into(),
            format: None,
        },
        PatchOp::StyleRange {
            sheet: None,
            range: "B1:B2500".into(),
            style: StylePatch {
                bold: Some(true),
                ..Default::default()
            },
        },
    ] {
        let mut app = local(&ctx);
        let (_, rx) = submit(&mut app, &ctx, vec![op]);
        assert!(matches!(
            app.ai.runtime_pending_host_ops.as_slice(),
            [PendingHostOp::FillFormulaPrep { .. } | PendingHostOp::StyleRangePrep { .. }]
        ));
        let manual = manual_edit(&mut app);
        app.advance_pending_host_ops(&ctx);
        assert!(rx.try_recv().unwrap().is_err());
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(77.));
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        assert_eq!(app.wb.sheet(0).style_of(0, 1), 0);
        assert_eq!(app.undo.next_undo_id(), Some(manual));
        assert_eq!(app.undo.depth(), (1, 0));
        assert!(app.ai.messages.last().unwrap().undo_ids.is_empty());
    }
}

#[test]
fn room_reorder_waits_for_its_exact_forward_transaction() {
    let env = TestEnv::new("ai-reorder-room-receipt");
    let ctx = egui::Context::default();
    for asynchronous in [false, true] {
        let (mut host, mut guest) = crate::data_reorder::sort_apps_with_baseline(&env, |_| {});
        attach(&mut guest);
        let op = if asynchronous {
            sort()
        } else {
            data(DataOpKind::SortAsc, "A1:A2")
        };
        let (cancel, rx) = submit(&mut guest, &ctx, vec![op]);
        assert_eq!(guest.tasks.reorder.is_some(), asynchronous);
        poll_document_only(&mut guest);
        let submitted = rx.try_recv().unwrap().unwrap();
        assert!(!submitted.mutated_workbook);
        assert!(submitted.undo_ids.is_empty());
        let CollabDeliveryStatus::PendingRoomEcho { room_tx_id, kind } = submitted.collab else {
            panic!("reorder must wait for the host")
        };
        assert_eq!(kind, PendingRoomTxKind::Reorder);
        let (tx, rx) = mpsc::sync_channel(1);
        guest.handle_host_await_room_receipt(room_tx_id, kind, cancel, tx, &ctx);
        guest.advance_pending_host_ops(&ctx);
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        crate::data_reorder::until(&mut host, &mut guest, |_, g| {
            g.undo.room_tx_undo_id(room_tx_id).is_some()
        });
        guest.advance_pending_host_ops(&ctx);
        let confirmed = rx.try_recv().unwrap().unwrap();
        assert_eq!(
            confirmed.collab,
            CollabDeliveryStatus::ConfirmedByHost { room_tx_id }
        );
        assert_eq!(
            confirmed.undo_ids,
            vec![guest.undo.room_tx_undo_id(room_tx_id).unwrap()]
        );
        assert_eq!(
            guest.ai.messages.last().unwrap().undo_ids,
            confirmed.undo_ids
        );
        assert_eq!(host.wb.sheet(0).value(0, 0), Value::Number(1.));
        assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(1.));
    }
}
