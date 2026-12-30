//! 编辑审计的操作级回归：从真实编辑、保存、撤销入口驱动，核对落盘后的审计链。

use crate::{egui, SheetApp};
use sheetcore::audit::AuditCommit;
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::structural::Structural;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) fn wait(app: &mut SheetApp, what: &str, busy: impl Fn(&SheetApp) -> bool, poll: impl Fn(&mut SheetApp)) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while busy(app) {
        assert!(Instant::now() < deadline, "{what}超时：{}", app.status);
        poll(app);
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn open(path: &Path, who: &str) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.app.my_name = who.into();
    app.open_path(path.to_path_buf());
    wait(&mut app, "打开", |a| a.tasks.open_rx.is_some() || a.tasks.open_aux_rx.is_some(), |a| a.poll_open());
    app
}

pub(crate) fn save(app: &mut SheetApp) {
    app.save(false);
    wait(app, "保存", |a| a.has_pending_save(), |a| a.poll_save());
}

pub(crate) fn num(v: f64) -> Cell {
    Cell { value: Value::Number(v), formula: None }
}

/// 从真实输入入口写一格。
pub(crate) fn type_in(app: &mut SheetApp, r: u32, c: u32, text: &str) {
    app.sel = (r, c);
    app.sel_end = (r, c);
    app.begin_edit(Some(text.into()));
    assert!(app.commit_edit(None), "{}", app.status);
}

pub(crate) fn ledger(env: &crate::test_env::TestEnv, name: &str, rows: u32) -> std::path::PathBuf {
    let path = env.root().join(name);
    let mut wb = Workbook::new_blank();
    for r in 0..rows {
        wb.sheets[0].set(r, 0, num(f64::from(r + 1)));
    }
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    path
}

/// 打开并开启审计、落下创世提交。
pub(crate) fn audited(env: &crate::test_env::TestEnv, name: &str, rows: u32) -> Box<SheetApp> {
    let mut app = open(&ledger(env, name, rows), "张三");
    app.enable_audit_for_current_workbook();
    save(&mut app);
    app
}

#[test]
fn m309_live_revision_requires_matching_fifo_key_and_complete_provenance() {
    let env = crate::test_env::TestEnv::new("m309-revision-fifo");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = open(&ledger(&env, "fifo.xlsx", 4), "测试");
    a.app.autosave = false;
    type_in(&mut a, 0, 0, "7");
    type_in(&mut a, 1, 0, "7");
    let idx = a.doc.audit.rev.len().checked_sub(2).expect("two application edits");
    let stale = a.revision_row(idx, 0);
    let bound = stale.local_key.expect("complete session entry");
    assert_eq!(a.resolve_audit_jump(&stale).map(|(_, r, c)| (r, c)), Some((0, 0)));
    // Reproduce the precise FIFO shift, without writing 499 extra revisions.
    a.doc.audit.rev.remove(idx);
    let now = a.revision_row(idx, 0);
    assert_ne!(now.local_key, Some(bound));
    assert_eq!(a.resolve_audit_jump(&now).map(|(_, r, c)| (r, c)), Some((1, 0)));
    assert_eq!(a.resolve_audit_jump(&stale), None);
    let state = |a: &SheetApp| {
        (
            a.doc_gen,
            a.undo.ids_since(0),
            a.undo.depth(),
            a.wb.sheets[0].value(0, 0),
            a.wb.sheets[0].value(1, 0),
        )
    };
    let original = state(&a);
    crate::small_dialogs::review_security::revert_bound_revision(&mut *a, idx, Some(bound));
    assert_eq!(state(&a), original);
    let raw = serde_json::to_value(&a.doc.audit.rev[idx]).unwrap();
    assert!(raw.get("live").is_none());
    assert_eq!(raw["total"].as_u64(), Some(1));
    for legacy in [false, true] {
        let mut data = raw.clone();
        if legacy {
            data.as_object_mut().unwrap().remove("total");
        }
        a.doc.audit.rev[idx] = serde_json::from_value(data).unwrap();
        let reloaded = a.revision_row(idx, 0);
        assert!(reloaded.revert_rev_idx.is_none() && reloaded.jump.is_none());
        assert!(!reloaded.detail.is_empty());
        a.revert_revision(idx);
        assert_eq!(state(&a), original);
    }
}

#[test]
fn m309_mapping_hole_cannot_be_healed_by_a_later_known_axis() {
    let env = crate::test_env::TestEnv::new("m309-rev-hole");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = open(&ledger(&env, "gap.xlsx", 5), "测试");
    a.app.autosave = false;
    type_in(&mut a, 1, 0, "3");
    let idx = a.doc.audit.rev.len() - 1;
    let initial = a.revision_row(idx, 0);
    assert_eq!(initial.revert_rev_idx, Some(idx));
    // Intentionally omit the revision notification for exactly one earlier
    // operation. The next legitimate insert must not revive such a target.
    sheetcore::structural::apply_structural_wb(&mut a.wb, 0, &Structural::DeleteRows { at: 0, n: 1 });
    a.apply_local_structural(0, Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(a.wb.sheets[0].value(1, 0), Value::Number(3.));
    let before = (a.doc_gen, a.undo.depth(), a.wb.dirty);
    assert!(a.resolve_audit_jump(&initial).is_none());
    assert!(a.revision_row(idx, 0).revert_rev_idx.is_none());
    a.revert_revision(idx);
    assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), before);
    assert_eq!(a.wb.sheets[0].value(1, 0), Value::Number(3.));
}

#[test]
fn m309_consecutive_complete_live_events_survive_an_unrelated_revert() {
    let env = crate::test_env::TestEnv::new("m309-consecutive");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = open(&ledger(&env, "pair.xlsx", 3), "测试");
    a.app.autosave = false;
    type_in(&mut a, 0, 0, "7");
    type_in(&mut a, 1, 0, "8");
    let idx = a.doc.audit.rev.len() - 2;
    a.revert_revision(idx + 1);
    assert_eq!(a.wb.sheets[0].value(1, 0), Value::Number(2.));
    assert_eq!(a.wb.sheets[0].value(0, 0), Value::Number(7.));
    assert_eq!(a.revision_row(idx, 0).revert_rev_idx, Some(idx));
    a.revert_revision(idx);
    assert_eq!(a.wb.sheets[0].value(0, 0), Value::Number(1.));
    assert_eq!(a.wb.sheets[0].value(1, 0), Value::Number(2.));
}

pub(crate) fn head(app: &SheetApp) -> &AuditCommit {
    app.wb.audit.log.as_ref().unwrap().commits.last().unwrap()
}

#[test]
fn insert_row_records_only_the_insert_and_real_edits() {
    let env = crate::test_env::TestEnv::new("audit-align-insert");
    let mut app = audited(&env, "insert.xlsx", 300);
    app.apply_local_structural(0, Structural::InsertRows { at: 2, n: 1 });
    type_in(&mut app, 2, 0, "777");
    save(&mut app);
    let c = head(&app);
    assert_eq!(c.total_cell_changes, 1, "插行不得把下方数据记为修改：{:?}", c.cells);
    assert_eq!((c.cells[0].row, c.cells[0].col), (2, 0));
}

#[test]
fn undo_and_redo_of_a_saved_structural_edit_stay_aligned() {
    let env = crate::test_env::TestEnv::new("audit-align-undo");
    let mut app = audited(&env, "undo.xlsx", 200);
    app.apply_local_structural(0, Structural::InsertRows { at: 0, n: 2 });
    save(&mut app);
    assert_eq!(head(&app).total_cell_changes, 0);

    // 保存后撤销：表格整体上移，但没有任何数据被改过。
    assert!(app.apply_undo(false));
    save(&mut app);
    assert_eq!(head(&app).seq, 3);
    assert_eq!(head(&app).total_cell_changes, 0, "{:?}", head(&app).cells);
    assert!(head(&app).bulk_ops.iter().any(|b| b.summary.starts_with("删除 2 行（第 1 行起）")));

    // 再重做并保存；随后撤销、重做互相抵消，不留下任何记录。
    assert!(app.apply_undo(true));
    save(&mut app);
    assert_eq!(head(&app).total_cell_changes, 0);
    assert!(head(&app).bulk_ops.iter().any(|b| b.summary.starts_with("插入 2 行（第 1 行）")));
    assert!(app.apply_undo(false) && app.apply_undo(true));
    assert!(app.doc.audit.audit_state.pending_structural_ops.is_empty());
}

#[test]
fn undo_during_an_in_flight_save_keeps_the_next_diff_aligned() {
    let env = crate::test_env::TestEnv::new("audit-align-flight");
    let mut app = audited(&env, "flight.xlsx", 200);
    app.apply_local_structural(0, Structural::InsertRows { at: 0, n: 1 });
    app.save(false);
    assert!(app.has_pending_save());
    assert!(app.apply_undo(false), "{}", app.status);
    wait(&mut app, "保存", |a| a.has_pending_save(), |a| a.poll_save());
    assert_eq!(app.doc.audit.audit_state.pending_structural_ops.len(), 1, "飞行期间的撤销要补登反操作");
    save(&mut app);
    assert_eq!(head(&app).total_cell_changes, 0, "{:?}", head(&app).cells);

    // 未保存就撤销，保存后仍可重做。
    app.apply_local_structural(0, Structural::DeleteRows { at: 5, n: 1 });
    type_in(&mut app, 0, 3, "9");
    assert!(app.apply_undo(false) && app.apply_undo(false));
    type_in(&mut app, 0, 4, "8");
    save(&mut app);
    assert_eq!(head(&app).total_cell_changes, 1);
}

#[test]
fn deleting_several_row_bands_is_recorded_as_deletes() {
    let env = crate::test_env::TestEnv::new("audit-align-bands");
    let mut app = audited(&env, "bands.xlsx", 100);
    app.execute_delete_row_intervals(0, vec![(3, 4), (10, 10), (50, 52)], "删除多行".into()).unwrap();
    save(&mut app);
    let c = head(&app);
    assert_eq!(c.total_cell_changes, 0, "{:?}", c.cells);
    assert_eq!(c.bulk_ops.iter().filter(|b| b.kind == "结构变更").count(), 3);
    assert!(c.bulk_ops.iter().any(|b| b.summary.contains("删除内容共 6 格")), "{:?}", c.bulk_ops);
    // 撤销已保存的删行：只有被恢复的 6 格算变更，其余数据仅平移。
    assert!(app.apply_undo(false));
    save(&mut app);
    let restored: Vec<u32> = head(&app).cells.iter().map(|c| c.row).collect();
    assert_eq!(head(&app).total_cell_changes, 6, "{:?}", head(&app).cells);
    assert_eq!(restored, [3, 4, 10, 50, 51, 52]);
}

#[test]
fn pending_list_survives_the_500_entry_window() {
    let env = crate::test_env::TestEnv::new("audit-rev-window");
    let mut app = audited(&env, "window.xlsx", 1);
    for i in 0..500 {
        type_in(&mut app, i, 1, &format!("{i}"));
    }
    save(&mut app);
    let pending = |app: &SheetApp| app.build_unified_audit_rows().iter().filter(|r| r.pending).count();
    assert_eq!(pending(&app), 0);
    type_in(&mut app, 0, 2, "新改动");
    type_in(&mut app, 1, 2, "又一处");
    assert_eq!(app.doc.audit.rev.len(), 500);
    assert_eq!(pending(&app), 2, "超过 500 条后新编辑仍须可见、可撤回");

    // 保存飞行期间继续编辑并触发裁剪：游标按绝对序号推进。
    app.save(false);
    for i in 0..3 {
        type_in(&mut app, i, 3, "飞行中");
    }
    wait(&mut app, "保存", |a| a.has_pending_save(), |a| a.poll_save());
    assert_eq!(pending(&app), 3);
}

#[test]
fn local_history_without_an_audit_chain_is_not_called_pending() {
    let env = crate::test_env::TestEnv::new("audit-local-status");
    let path = ledger(&env, "plain.xlsx", 3);
    let mut app = open(&path, "张三");
    type_in(&mut app, 0, 0, "11");
    let badges = |app: &SheetApp| -> Vec<String> {
        app.build_unified_audit_rows().iter().filter_map(|r| r.badge_text.clone()).collect()
    };
    assert_eq!(badges(&app), ["待保存"]);
    save(&mut app);
    assert_eq!(badges(&app), ["本机记录"]);
    type_in(&mut app, 1, 0, "22");
    assert_eq!(badges(&app), ["待保存", "本机记录"]);
    save(&mut app);
    app.app.revision_writer.flush();
    drop(app);
    let app = open(&path, "张三");
    assert_eq!(badges(&app), ["本机记录", "本机记录"], "重开后的历史记录不得标为待保存");
}

#[test]
fn folded_details_are_archived_locally_and_stay_visible_after_reopen() {
    let env = crate::test_env::TestEnv::new("audit-local-archive");
    let mut app = audited(&env, "fold.xlsx", 1);
    {
        let mut log = (**app.wb.audit.log.as_ref().unwrap()).clone();
        log.max_detailed_commits = 4;
        app.wb.audit.log = Some(Arc::new(log));
    }
    for i in 0..10 {
        type_in(&mut app, 0, 0, &format!("{}", 100 + i));
        save(&mut app);
    }
    let log = app.wb.audit.log.clone().unwrap();
    assert!(log.rollups.len() >= 2);
    assert!(log.unarchived.is_empty(), "归档成功后不再滞留内存");
    let path = app.wb.path.clone().unwrap();
    drop(app);

    let mut app = open(&path, "张三");
    let ctx = egui::Context::default();
    let log = app.wb.audit.log.clone();
    let state = &mut app.doc.audit.audit_state.local_archives;
    let deadline = Instant::now() + Duration::from_secs(20);
    while state.version == 0 {
        assert!(Instant::now() < deadline, "载入本机归档超时");
        state.poll(log.as_ref(), &ctx);
        std::thread::sleep(Duration::from_millis(5));
    }
    let log = log.unwrap();
    assert_eq!(state.loaded.archives.len(), log.rollups.len());
    let rows = app.build_unified_audit_rows();
    assert_eq!(rows.iter().filter(|r| r.location == "Sheet1!A1").count(), 10, "折叠后的逐格明细仍须可查");
    assert!(rows.iter().any(|r| r.badge_text.as_deref() == Some("本机归档")));

    // 归档文件被改动后不得当作可信历史载入。
    let dir = std::fs::read_dir(crate::update::app_dir().join("audit-archive")).unwrap().next().unwrap().unwrap().path();
    for f in std::fs::read_dir(dir).unwrap() {
        let p = f.unwrap().path();
        let mut b = std::fs::read(&p).unwrap();
        let mid = b.len() / 2;
        b[mid] ^= 0xff;
        std::fs::write(p, b).unwrap();
    }
    assert!(crate::audit_store::load_archives(&log, true).archives.is_empty());
}

#[test]
fn jumping_from_an_old_record_follows_later_row_changes() {
    let env = crate::test_env::TestEnv::new("audit-jump-map");
    let mut app = audited(&env, "jump.xlsx", 20);
    type_in(&mut app, 9, 0, "500");
    save(&mut app);
    app.apply_local_structural(0, Structural::InsertRows { at: 0, n: 3 });
    save(&mut app);
    app.apply_local_structural(0, Structural::InsertRows { at: 1, n: 1 });
    let row = |app: &SheetApp| {
        app.build_unified_audit_rows().into_iter().find(|r| r.location == "Sheet1!A10").unwrap()
    };
    assert_eq!(app.resolve_audit_jump(&row(&app)), Some(("Sheet1".into(), 13, 0)));
    app.apply_local_structural(0, Structural::DeleteRows { at: 13, n: 1 });
    assert_eq!(app.resolve_audit_jump(&row(&app)), None, "数据已删除时不得跳到别的行");
}

/// 最新提交里的操作步骤：(动作, 说明)。
fn steps(app: &SheetApp) -> Vec<(String, String)> {
    head(app)
        .bulk_ops
        .iter()
        .filter(|b| sheetcore::audit_ops::is_step(&b.range_digest))
        .map(|b| (b.kind.clone(), b.summary.clone()))
        .collect()
}

#[test]
fn every_step_is_signed_with_its_own_time_range_and_values() {
    let env = crate::test_env::TestEnv::new("audit-steps");
    let mut app = audited(&env, "steps.xlsx", 5);
    let before_edit = sheetcore::revision::now_ms();
    type_in(&mut app, 0, 0, "250");
    type_in(&mut app, 0, 0, "300");
    app.sel = (0, 0);
    app.sel_end = (4, 0);
    app.clear_selection();
    app.apply_local_structural(0, Structural::InsertRows { at: 0, n: 1 });
    assert!(app.apply_undo(false));
    save(&mut app);
    let got = steps(&app);
    assert_eq!(got.len(), 5, "{got:?}");
    assert_eq!(got[0].1, "A1：1 → 250");
    assert_eq!(got[1].1, "A1：250 → 300", "同一格多次修改须逐步保留");
    assert_eq!(got[2].1, "A1:A5：共 5 格");
    assert_eq!(got[3].1, "插入 1 行（第 1 行）");
    assert!(got[4].0.starts_with("撤销"), "{got:?}");
    let metas: Vec<_> = head(&app)
        .bulk_ops
        .iter()
        .filter_map(|b| sheetcore::audit_ops::parse_step(&b.range_digest))
        .collect();
    assert!(metas[0].ts_ms >= before_edit && metas.is_sorted_by_key(|m| m.ts_ms));
    assert_eq!(metas[2].area, Some((0, 0, 4, 0)));
    assert!(app.doc.audit.audit_state.pending_steps.is_empty());
    let v = app.doc.audit.audit_state.verification.as_ref().unwrap();
    assert_eq!(v.severity, sheetcore::audit::AuditSeverity::Verified, "{:?}", v.issues);
}

#[test]
fn retyped_back_values_are_recorded_but_plain_undo_is_not_a_commit() {
    let env = crate::test_env::TestEnv::new("audit-steps-net-zero");
    let mut app = audited(&env, "zero.xlsx", 3);
    let seq = head(&app).seq;
    type_in(&mut app, 0, 0, "99");
    assert!(app.apply_undo(false));
    app.wb.dirty = true;
    save(&mut app);
    assert_eq!(head(&app).seq, seq, "改完即撤销不单独产生提交");
    assert_eq!(app.doc.audit.audit_state.pending_steps.len(), 2, "步骤留待下次一并签入");

    type_in(&mut app, 0, 0, "99");
    type_in(&mut app, 0, 0, "1");
    save(&mut app);
    assert_eq!(head(&app).seq, seq + 1);
    assert_eq!(head(&app).total_cell_changes, 0);
    assert_eq!(steps(&app).len(), 4, "改完又改回也要留下记录：{:?}", steps(&app));
}

#[test]
fn a_long_unsaved_session_stays_bounded_in_memory_and_in_the_file() {
    let env = crate::test_env::TestEnv::new("audit-steps-bound");
    let mut app = audited(&env, "bound.xlsx", 1);
    let step = |i: u32| sheetcore::audit_ops::OpStep {
        ts_ms: u64::from(i),
        author: Default::default(),
        sheet_name: "Sheet1".into(),
        action: if i % 2 == 0 { "编辑" } else { "清除" }.into(),
        area: Some((i, 0, i, 0)),
        cells: 1,
        detail: String::new(),
        structural_before: 0,
        merged: 1,
    };
    let id = app.wb.sheets[0].identity;
    for i in 0..10_000 {
        app.doc.audit.audit_state.push_step(None, id, step(i), false);
        assert!(app.doc.audit.audit_state.pending_steps.len() <= 4_096);
    }
    type_in(&mut app, 0, 0, "7");
    save(&mut app);
    let got = steps(&app);
    assert!(got.len() <= sheetcore::audit_ops::MAX_COMMIT_STEPS, "{}", got.len());
    assert!(got.iter().any(|(a, s)| a == "其余操作" && s.contains("未逐条列出")));
    assert_eq!(got.last().unwrap().1, "A1：1 → 7");
}

mod view {
    use super::*;
    use crate::audit_ui::UnifiedAuditRow;
    use crate::audit_view::{action_group, export_audit_csv, resolve_user_labels, AuditTimeRange};
    use sheetcore::audit::AuditAuthor;

    fn visible(app: &mut SheetApp) -> Vec<UnifiedAuditRow> {
        let (rows, _, idx) = app.refresh_unified_audit_panel_cache();
        idx.iter().map(|&i| rows[i].clone()).collect()
    }

    fn brief(rows: &[UnifiedAuditRow]) -> Vec<String> {
        rows.iter().map(|r| format!("{}|{}|{}", r.kind, r.location, r.detail)).collect()
    }

    #[test]
    fn operations_view_lists_one_row_per_step_and_expands_to_net_changes() {
        let env = crate::test_env::TestEnv::new("audit-view-ops");
        let mut app = audited(&env, "ops.xlsx", 6);
        type_in(&mut app, 1, 0, "20");
        app.sel = (3, 0);
        app.sel_end = (5, 0);
        app.clear_selection();
        let pending = visible(&mut app);
        assert_eq!(pending.len(), 2, "{:?}", brief(&pending));
        assert!(pending.iter().all(|r| r.pending && r.revert_rev_idx.is_some()), "未保存的步骤可撤回");
        app.apply_local_structural(0, Structural::DeleteRows { at: 0, n: 1 });
        save(&mut app);

        let rows = visible(&mut app);
        assert_eq!(rows.len(), 3, "{:?}", brief(&rows));
        assert!(rows.iter().all(|r| !r.pending));
        assert_eq!(rows[0].detail, "删除 1 行（第 1 行起）");
        assert_eq!((rows[1].location.as_str(), rows[1].detail.as_str()), ("Sheet1!A4:A6", "共 3 格"));
        assert_eq!((rows[2].location.as_str(), rows[2].detail.as_str()), ("Sheet1!A2", "2 → 20"));
        assert_eq!(app.resolve_audit_jump(&rows[2]), Some(("Sheet1".into(), 0, 0)), "跳到删行后的位置");

        let kids = app.audit_operation_children(rows[1].op.expect("多格操作可展开"));
        let got: Vec<_> = kids.iter().map(|k| (k.location.as_str(), k.detail.as_str())).collect();
        assert_eq!(got, [("Sheet1!A3", "4 → (空)"), ("Sheet1!A4", "5 → (空)"), ("Sheet1!A5", "6 → (空)")]);
        let kids = app.audit_operation_children(rows[0].op.unwrap());
        assert_eq!(kids[0].detail, "删除内容：A1=1");
        assert!(rows[2].op.is_none(), "单格操作本身已写明前后内容");

        // 逐格视图仍列净变更，不重复显示步骤。
        app.dialogs.review.rev_filter.net_detail = true;
        let net = visible(&mut app);
        assert_eq!(net.iter().filter(|r| r.change.is_some()).count(), 4);
        assert_eq!(net.len(), 5, "{:?}", brief(&net));
    }

    #[test]
    fn revert_never_points_at_another_record_after_old_ones_are_dropped() {
        let env = crate::test_env::TestEnv::new("audit-view-revert-drop");
        let mut app = audited(&env, "drop.xlsx", 2);
        for r in 0..505 {
            type_in(&mut app, r, 1, "7");
        }
        let rows = visible(&mut app);
        assert_eq!(rows.len(), 505, "每步只列一次");
        let mut revertible = 0;
        for row in &rows {
            let (_, r, c) = row.jump.clone().unwrap();
            if let Some(i) = row.revert_rev_idx {
                let ch = &app.doc.audit.rev[i].cells[0];
                assert_eq!((ch.r, ch.c), (r, c), "撤回须指向同一格");
                revertible += 1;
            } else {
                assert!(r < 5, "只有已丢弃的最早记录不能撤回");
            }
        }
        assert_eq!(revertible, 500);
    }

    #[test]
    fn records_from_older_versions_are_grouped_per_person_and_sheet() {
        let env = crate::test_env::TestEnv::new("audit-view-legacy");
        let mut app = audited(&env, "legacy.xlsx", 5);
        for r in 0..4 {
            type_in(&mut app, r, 0, "9");
        }
        app.doc.audit.audit_state.pending_steps.clear();
        save(&mut app);
        let rows = visible(&mut app);
        assert_eq!(rows.len(), 1, "{:?}", brief(&rows));
        assert_eq!((rows[0].location.as_str(), rows[0].detail.as_str()), ("Sheet1!A1:A4", "修改 4 格"));
        assert_eq!(app.audit_operation_children(rows[0].op.unwrap()).len(), 4);
    }

    #[test]
    fn time_sheet_and_action_filters_combine_and_reset_when_stale() {
        let env = crate::test_env::TestEnv::new("audit-view-filters");
        let mut app = audited(&env, "filters.xlsx", 5);
        type_in(&mut app, 0, 0, "20");
        type_in(&mut app, 1, 0, "30");
        app.sel = (2, 0);
        app.sel_end = (4, 0);
        app.clear_selection();
        assert!(app.apply_undo(false));
        app.doc.audit.audit_state.pending_steps[0].step.ts_ms -= 3 * 86_400_000;
        save(&mut app);
        let all = visible(&mut app);
        assert_eq!(all.len(), 4, "{:?}", brief(&all));
        app.dialogs.review.rev_filter.range = AuditTimeRange::Today;
        assert_eq!(visible(&mut app).len(), 3);
        app.dialogs.review.rev_filter.range = AuditTimeRange::Week;
        assert_eq!(visible(&mut app).len(), 4);
        app.dialogs.review.rev_filter.action = "撤销".into();
        assert_eq!(visible(&mut app).len(), 1);
        app.dialogs.review.rev_filter.sheet = "Sheet1".into();
        assert_eq!(visible(&mut app).len(), 1);
        app.dialogs.review.rev_filter.sheet = "不存在的表".into();
        assert_eq!(visible(&mut app).len(), 1, "失效的筛选值自动清除");
        assert!(app.dialogs.review.rev_filter.sheet.is_empty());
        assert_eq!(action_group("撤销清除内容"), "撤销");

        let now = 1_766_480_000_000;
        let midnight = AuditTimeRange::Today.since(now);
        assert!(midnight <= now && now - midnight < 86_400_000);
        assert!(sheetcore::audit::format_local_ms(midnight).ends_with("00:00:00"));
        assert_eq!(AuditTimeRange::Today.since(now + 1000), midnight, "同一天内缓存键不变");
    }

    #[test]
    fn users_are_told_apart_by_device_and_renames_are_joined() {
        let row = |name: &str, key: &str, machine: &str| UnifiedAuditRow {
            user_name: name.into(),
            author: (!key.is_empty()).then(|| AuditAuthor {
                display_name: name.into(),
                os_user: String::new(),
                machine: machine.into(),
                pubkey_hex: key.repeat(64),
            }),
            ..Default::default()
        };
        let mut rows = [
            row("张三", "aa", "财务-01"),
            row("张三", "bb", "仓库-02"),
            row("李四", "cc", "PC-3"),
            row("小李", "cc", "PC-3"),
            row("小李", "", ""),
            row("张三", "", ""),
            row("王五", "", ""),
        ];
        resolve_user_labels(&mut rows);
        let names: Vec<_> = rows.iter().map(|r| r.user_name.as_str()).collect();
        assert_eq!(
            names,
            ["张三 (财务-01)", "张三 (仓库-02)", "李四", "李四", "李四", "张三 (设备未知)", "王五"]
        );
        assert_eq!(rows[2].aka.as_deref(), Some("曾用名：小李"));
        let mut twins = [row("张三", "aa", "PC"), row("张三", "bb", "PC")];
        resolve_user_labels(&mut twins);
        assert_ne!(twins[0].user_name, twins[1].user_name, "设备名也相同时用指纹区分");
    }

    #[test]
    fn csv_has_separate_value_columns_and_no_live_formulas() {
        let row = UnifiedAuditRow {
            kind: "编辑".into(),
            sheet: "Sheet1".into(),
            location: "Sheet1!B2".into(),
            change: Some(("=1+1".into(), "-5".into())),
            detail: "=1+1 → -5".into(),
            badge_text: Some("已签名".into()),
            commit_seq: Some(3),
            user_name: "张三".into(),
            ..Default::default()
        };
        let csv = export_audit_csv(&[&row]);
        let mut lines = csv.trim_start_matches('\u{FEFF}').lines();
        assert_eq!(lines.next().unwrap(), "状态,版本,时间,用户,设备,动作,工作表,位置,原值,新值,说明");
        let line = lines.next().unwrap();
        assert!(line.starts_with("已签名,#3,") && line.ends_with("张三,,编辑,Sheet1,B2,'=1+1,-5,"), "{line}");
    }

    #[test]
    fn clicking_an_operation_unfolds_its_cells_in_the_panel() {
        let env = crate::test_env::TestEnv::new("audit-view-click");
        let mut app = audited(&env, "click.xlsx", 5);
        app.sel = (0, 0);
        app.sel_end = (2, 0);
        app.clear_selection();
        save(&mut app);
        let action = visible(&mut app)[0].action.clone();
        let ctx = egui::Context::default();
        let frame = |app: &mut SheetApp, events: Vec<egui::Event>| {
            let (mut jump, mut revert) = (None, None);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 800.0))),
                events,
                ..Default::default()
            };
            let out = ctx.run(input, |ctx| {
                egui::CentralPanel::default()
                    .show(ctx, |ui| app.draw_unified_audit_panel(ui, &mut jump, &mut revert));
            });
            let mut texts: Vec<(String, egui::Pos2)> = Vec::new();
            fn walk(s: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
                match s {
                    egui::Shape::Text(t) => out.push((t.galley.text().to_string(), t.pos + t.galley.size() / 2.0)),
                    egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                    _ => {}
                }
            }
            out.shapes.iter().for_each(|c| walk(&c.shape, &mut texts));
            texts
        };
        frame(&mut app, vec![]);
        let texts = frame(&mut app, vec![]);
        assert!(!texts.iter().any(|(t, _)| t == "Sheet1!A2"));
        let head: String = action.chars().take(4).collect();
        let at = texts.iter().rfind(|(t, _)| t.starts_with(&head)).expect("操作行").1;
        let press = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(&mut app, vec![egui::Event::PointerMoved(at)]);
        frame(&mut app, vec![press(true)]);
        frame(&mut app, vec![press(false)]);
        let texts = frame(&mut app, vec![]);
        for cell in ["Sheet1!A1", "Sheet1!A2", "Sheet1!A3"] {
            assert!(texts.iter().any(|(t, _)| t == cell), "展开后应列出 {cell}");
        }
        assert!(texts.iter().any(|(t, _)| t == "2 → (空)"));
    }
}

fn m06_wait_for_calc(a: &mut SheetApp) {
    let ctx = egui::Context::default();
    wait(
        a,
        "external or local calculation",
        |a| a.tasks.recalc_pending() || a.doc.calc.bg_recalc_rx.is_some(),
        |a| {
            a.poll_silent_recalc();
            a.start_silent_recalc(&ctx);
        },
    );
    assert!(!a.wb.calc_pending);
}
fn m06_force(a: &mut SheetApp) {
    a.recalc_all_async();
    wait(
        a,
        "F9",
        |a| a.tasks.busy || a.tasks.open_rx.is_some() || a.tasks.open_aux_rx.is_some(),
        |a| a.poll_open(),
    );
    m06_wait_for_calc(a);
}
fn m06_open(path: &Path) -> Box<SheetApp> {
    let mut a = open(path, "Synthetic");
    a.doc.collab.auto_share = false;
    a.app.autosave = false;
    a.app.prefs.backup_enabled = false;
    m06_wait_for_calc(&mut a);
    assert!(a.wb.path.is_some());
    a
}

#[test]
fn explicit_intersection_survives_zero_tie_and_the_ninth_filled_row() {
    let env = crate::test_env::TestEnv::new("at-author-intent");
    env.sc("SC_AUTO_SHARE", "0");
    for ext in ["xlsx", "xls"] {
        for n in [1u32, 8, 9] {
            let mut a = SheetApp::new_with_context(&egui::Context::default(), None);
            a.workspace.has_open_workbook = true;
            a.workspace.show_start = false;
            a.app.autosave = false;
            a.doc.collab.auto_share = false;
            for r in 0..=n {
                type_in(&mut a, r, 1, "1");
                type_in(&mut a, r, 2, if r == n && n > 1 { "6" } else { "0" });
            }
            type_in(&mut a, 0, 3, "=SUM(@B1:B2*@C1:C2)");
            type_in(&mut a, 0, 4, "=SUM(B1:B2*C1:C2)");
            if n > 1 {
                a.sel = (0, 3);
                a.sel_end = (n - 1, 4);
                a.fill_down();
            }
            m06_wait_for_calc(&mut a);
            let check = |w: &Workbook, all: f64| {
                for r in 0..n {
                    let s = w.sheet(0);
                    assert!(s.formula_of(r, 3).is_some() && s.formula_of(r, 4).is_some());
                    assert_eq!(s.value(r, 3), Value::Number(0.), "{ext} n={n} row={r}");
                    assert_eq!(
                        s.value(r, 4),
                        Value::Number(if r == n - 1 { all } else { 0. }),
                        "{ext} full range"
                    );
                }
            };
            let tie = if n == 1 { 0. } else { 6. };
            check(&a.wb, tie);
            if n == 1 {
                type_in(&mut a, 1, 2, "6");
                m06_force(&mut a);
                check(&a.wb, 6.);
                type_in(&mut a, 1, 2, "0");
                m06_wait_for_calc(&mut a);
                check(&a.wb, 0.);
            }
            let p = env.path(&format!("author-{n}.{ext}"));
            env.sc("SC_SAVE_AS", p.to_str().unwrap());
            a.save(true);
            wait(
                &mut a,
                "initial save",
                |a| a.has_pending_save(),
                |a| {
                    a.poll_silent_recalc();
                    a.poll_save();
                },
            );
            assert!(p.is_file() && !a.wb.dirty, "{}", a.status);
            drop(a);
            let disk = sheetcore::xlsx::load(&p).unwrap();
            check(&disk, tie);
            let mut b = m06_open(&p);
            check(&b.wb, tie);
            if n == 1 {
                type_in(&mut b, 1, 2, "6");
                m06_wait_for_calc(&mut b);
                check(&b.wb, 6.);
            }
            m06_force(&mut b);
            check(&b.wb, 6.);
        }
    }
}

#[test]
fn range_parameters_survive_background_open_point_edit_save_and_manual_recalc() {
    let env = crate::test_env::TestEnv::new("whole-argument-roles");
    env.sc("SC_AUTO_SHARE", "0");
    for (id, values, next, formulas, before, after) in [
        (
            "interest",
            ["0.1", "0.05", "0.2"],
            "0.2",
            [
                "=FVSCHEDULE(100,A1:A3)",
                "=100*(1+A1)*(1+A2)*(1+A3)",
                "=FVSCHEDULE(100,A1:A3)",
                "=FVSCHEDULE(100,A1:A3)",
                "=FVSCHEDULE(100,A1:A3)",
            ],
            [138.6; 5],
            [151.2; 5],
        ),
        (
            "coefficients",
            ["10", "25", "5"],
            "20",
            [
                "=SERIESSUM(1,0,1,A1:A3)",
                "=SUM(A1:A3)",
                "=SERIESSUM(1,0,1,A1:A3)",
                "=SERIESSUM(1,0,1,A1:A3)",
                "=SERIESSUM(1,0,1,A1:A3)",
            ],
            [40.; 5],
            [50.; 5],
        ),
        (
            "holiday",
            ["45293", "45294", "45295"],
            "45314",
            [
                "=NETWORKDAYS(45292,45296,A1:A3)",
                "=NETWORKDAYS.INTL(45292,45296,1,A1:A3)",
                "=WORKDAY(45292,2,A1:A3)",
                "=WORKDAY.INTL(45292,2,1,A1:A3)",
                "=NETWORKDAYS(45292,45296,A1:A3)",
            ],
            [2., 2., 45299., 45299., 2.],
            [3., 3., 45296., 45296., 3.],
        ),
        (
            "gcd",
            ["6", "8", "12"],
            "3",
            [
                "=GCD(A1:A3)",
                "=LCM(A1:A3)",
                "=GCD(A1,A2,A3)",
                "=LCM(A1,A2,A3)",
                "=GCD(A1:A3)",
            ],
            [2., 24., 2., 24., 2.],
            [1., 24., 1., 24., 1.],
        ),
    ] {
        let path = ledger(&env, &format!("{id}.xlsx"), 0);
        let check = |w: &Workbook, expected: [f64; 5]| {
            for (r, v) in expected.into_iter().enumerate() {
                let s = w.sheet(0);
                let f = s.formula_of(r as u32, 2).unwrap();
                assert!(!f.contains('@'), "{id} {f}");
                let Value::Number(x) = s.value(r as u32, 2) else {
                    panic!("{id} {f}");
                };
                assert!((x - v).abs() < 1e-8, "{id} {f} C{} = {x}, want {v}", r + 1);
            }
        };
        let mut a = m06_open(&path);
        for (r, n) in values.into_iter().enumerate() {
            type_in(&mut a, r as u32, 0, n);
        }
        for (r, f) in formulas.into_iter().enumerate() {
            type_in(&mut a, r as u32, 2, f);
        }
        m06_wait_for_calc(&mut a);
        check(&a.wb, before);
        save(&mut a);
        assert!(!a.wb.dirty);
        drop(a);
        let disk = sheetcore::xlsx::load(&path).unwrap();
        check(&disk, before);
        let mut b = m06_open(&path);
        check(&b.wb, before);
        let deps = sheetcore::formula::deps::Deps::build_after_recalc(&b.wb);
        let closure = deps.closure(&[(0, 0, 0)]);
        for r in 0..5 {
            assert!(closure.contains(&(0, r, 2)), "{id} row {r}");
        }
        type_in(&mut b, 0, 0, next);
        m06_wait_for_calc(&mut b);
        check(&b.wb, after);
        save(&mut b);
        assert!(!b.wb.dirty);
        drop(b);
        check(&sheetcore::xlsx::load(&path).unwrap(), after);
        let mut c = m06_open(&path);
        check(&c.wb, after);
        m06_force(&mut c);
        check(&c.wb, after);
    }
}

#[test]
fn offline_defined_external_reference_xlsx_control_works_without_source_file() {
    use sheetcore::{xlinks::ExternalBook, xlsx};
    let env = crate::test_env::TestEnv::new("offline-267-control");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("Totals.xlsx");
    let mut w = Workbook::new_blank();
    w.path = Some(path.clone());
    let mut b = ExternalBook {
        index: 1,
        target: "Prices.xlsx".into(),
        refreshed: true,
        sheets: vec!["Data".into()],
        ..Default::default()
    };
    b.defined_names
        .push(("TaxRate".into(), None, "Data!$A$1".into()));
    b.cache.insert((0, 0, 0), Value::Number(43.));
    w.links.push(b);
    for (r, expr) in [
        (0, "=[1]Data!A1"),
        (1, "=[1]!TaxRate"),
        (3, "=[1]!TaxRate*100"),
        (4, "=SUM([1]!TaxRate)"),
    ] {
        w.sheets[0].set(
            r,
            0,
            Cell {
                value: Value::Empty,
                formula: Some(expr.into()),
            },
        );
    }
    let check = |w: &Workbook| {
        assert_eq!(w.links.len(), 1);
        assert!(w.links[0].defined_names.iter().any(|x| x.0 == "TaxRate"));
        for r in [0, 1, 3, 4] {
            assert!(w.sheet(0).formula_of(r, 0).is_some());
            assert_eq!(
                w.sheet(0).value(r, 0),
                Value::Number(if r == 3 { 4300. } else { 43. })
            );
        }
    };
    sheetcore::formula::recalc_all_force(&mut w);
    check(&w);
    xlsx::save_atomic(&path, &w).unwrap();
    assert!(!env.path("Prices.xlsx").exists());
    check(&xlsx::load(&path).unwrap());
    let mut a = m06_open(&path);
    check(&a.wb);
    m06_force(&mut a);
    check(&a.wb);
}

/// Small BIFF8 records equivalent to an Excel 16 offline reference:
/// TaxRate points at Data!$A$1 in Prices.xls. No workbooks or COM required.
fn offline_prices_book(path: &Path) {
    fn rec(bytes: &mut Vec<u8>, id: u16, body: &[u8]) {
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.extend_from_slice(&(body.len() as u16).to_le_bytes());
        bytes.extend_from_slice(body);
    }
    let mut bytes = Vec::new();
    rec(
        &mut bytes,
        0x809,
        &[0, 6, 5, 0, 0xbb, 0xd, 0xcc, 7, 0x41, 0, 0, 0, 6, 0, 0, 0],
    );
    let tab = bytes.len() + 4;
    rec(&mut bytes, 0x85, b"\0\0\0\0\0\0\x06\0Report");
    rec(&mut bytes, 0x1ae, b"\x01\0\x01\x04");
    rec(&mut bytes, 0x1ae, b"\x01\0\x0a\0\0Prices.xls\x04\0\0Data");
    // Broken placeholder is a distinct name, not an alias for the good one.
    rec(
        &mut bytes,
        0x23,
        b"\0\0\0\0\0\0\x0a\0LocalPrice\x02\0\x1c\x17",
    );
    rec(
        &mut bytes,
        0x23,
        b"\0\0\0\0\0\0\x07\0TaxRate\x09\0\x3a\0\0\0\0\0\0\0\0",
    );
    rec(&mut bytes, 0x59, &[1, 0, 0, 0]);
    let mut cached = vec![0, 0, 0, 0, 1];
    cached.extend_from_slice(&43f64.to_le_bytes());
    rec(&mut bytes, 0x5a, &cached);
    rec(
        &mut bytes,
        0x17,
        &[
            3, 0, 0, 0, 0, 0, 0, 0, 1, 0, 254, 255, 254, 255, 1, 0, 0, 0, 0, 0,
        ],
    );
    rec(&mut bytes, 0x0a, &[]);
    let offset = bytes.len() as u32;
    bytes[tab..tab + 4].copy_from_slice(&offset.to_le_bytes());
    rec(
        &mut bytes,
        0x809,
        &[0, 6, 16, 0, 0xbb, 0xd, 0xcc, 7, 0x41, 0, 0, 0, 6, 0, 0, 0],
    );
    for (r, tokens) in [
        &[0x5a, 2, 0, 0, 0, 0, 192][..],
        &[0x59, 1, 0, 2, 0, 0, 0],
        &[0x59, 1, 0, 1, 0, 0, 0],
        &[0x59, 1, 0, 2, 0, 0, 0, 0x1e, 100, 0, 5],
        &[0x39, 1, 0, 2, 0, 0, 0, 0x19, 16, 0, 0],
    ]
    .into_iter()
    .enumerate()
    {
        let mut body = vec![r as u8, 0, 0, 0, 0, 0];
        body.extend_from_slice(
            &(if r == 3 {
                4300f64
            } else if r == 2 {
                42f64
            } else {
                43f64
            })
            .to_le_bytes(),
        );
        body.extend_from_slice(&[0, 0, 0, 0, 0, 0, tokens.len() as u8, 0]);
        body.extend_from_slice(tokens);
        rec(&mut bytes, 6, &body);
    }
    rec(&mut bytes, 0x0a, &[]);
    bytes.resize(4096, 0); // BIFF8 Workbook stream uses regular OLE sectors
    sheetcore::ole_write::write(path, &bytes).unwrap();
}

#[test]
fn offline_xls_resolves_external_name_by_supbook_and_cached_cell() {
    let env = crate::test_env::TestEnv::new("offline-267-native");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("Totals.xls");
    offline_prices_book(&path);
    let before = std::fs::read(&path).unwrap();
    assert!(!env.path("Prices.xls").exists());
    let check = |w: &Workbook| {
        assert_eq!(w.sheet(0).name, "Report");
        assert_eq!(w.links.len(), 1);
        assert_eq!(w.links[0].file_name(), "Prices.xls");
        assert_eq!(w.links[0].cache.get(&(0, 0, 0)), Some(&Value::Number(43.)));
        for r in [0, 1, 3, 4] {
            let f = w.sheet(0).formula_of(r, 0).unwrap();
            if r != 0 {
                assert!(f.contains("TaxRate"), "{f}");
            }
            assert_eq!(
                w.sheet(0).value(r, 0),
                Value::Number(if r == 3 { 4300. } else { 43. }),
                "{f}"
            );
        }
        // A3 的 LocalPrice 是常量旧反例，不能作为离线区域名成功的条件。
    };
    let mut read = sheetcore::xlsx::load(&path).unwrap();
    check(&read);
    let defs = read.links[0].defined_names.clone();
    sheetcore::formula::recalc_all_force(&mut read);
    check(&read);
    assert_eq!(defs, vec![("TaxRate".into(), None, "Data!$A$1".into())]);
    read.links[0].cache.insert((0, 0, 0), Value::Number(17.));
    sheetcore::formula::recalc_all_force(&mut read);
    for r in [0, 1, 3, 4] {
        assert_eq!(
            read.sheet(0).value(r, 0),
            Value::Number(if r == 3 { 1700. } else { 17. })
        );
    }
    let mut a = m06_open(&path);
    check(&a.wb);
    m06_force(&mut a);
    check(&a.wb);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

// #1065 and #1202. Use the ordinary pending operation and its own edit, not the latest structure entry.
#[test]
fn m309_revision_survives_renaming_without_touching_a_reused_sheet_name() {
    let env = crate::test_env::TestEnv::new("m309-rev-identity");
    env.sc("SC_AUTO_SHARE", "0");
    for (reuse, decoy, change_target) in
        [(false, 2., false), (true, 2., false), (true, 3., false), (true, 2., true)]
    {
        let file = env.path(&format!("renamed-{reuse}-{decoy}-{change_target}.xlsx"));
        let mut base = Workbook::new_blank();
        crate::test_env::FixtureSheets::fixture_sheet_mut(&mut base, 0).name = "Origin".into();
        base.sheets.push(sheetcore::Sheet::new("Other"));
        crate::test_env::FixtureSheets::fixture_sheet_mut(&mut base, 0).set(0, 0, num(1.));
        crate::test_env::FixtureSheets::fixture_sheet_mut(&mut base, 1).set(0, 0, num(decoy));
        sheetcore::xlsx::save_atomic(&file, &base).unwrap();
        let mut a = open(&file, "测试员");
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        let original_id = a.wb.sheet(0).identity;
        type_in(&mut a, 0, 0, "2");
        let idx = a.doc.audit.rev.len().checked_sub(1).unwrap();
        assert!(a.set_sheet_name(0, "Renamed"));
        if reuse {
            assert!(a.set_sheet_name(1, "Origin"));
        }
        assert_eq!(a.wb.sheet(0).identity, original_id);
        assert_ne!(a.wb.sheet(1).identity, original_id);
        if change_target {
            a.switch_sheet_view(0);
            type_in(&mut a, 0, 0, "77");
        }
        let shown = a.build_operation_rows().iter().any(|r| r.revert_rev_idx == Some(idx));
        let stamp = (a.doc_gen, a.undo.depth());
        a.revert_revision(idx);
        let check = |w: &Workbook| {
            assert_eq!(w.sheet(0).name, "Renamed");
            assert_eq!(w.sheet(1).name, if reuse { "Origin" } else { "Other" });
            assert_eq!(w.sheet(1).value(0, 0), Value::Number(decoy));
            assert_eq!(w.sheet(0).value(0, 0), Value::Number(if change_target { 77. } else { 1. }));
        };
        if change_target {
            assert_eq!((a.doc_gen, a.undo.depth()), stamp);
        } else {
            assert!(shown, "origin is still live in this workbook");
        }
        check(&a.wb);
        save(&mut a);
        assert!(!a.wb.dirty, "{}", a.status);
        check(&sheetcore::xlsx::load(&file).unwrap());
    }
}

#[test]
fn m309_pending_revision_and_jump_resolve_the_same_position_after_row_or_column_changes() {
    let env = crate::test_env::TestEnv::new("m309-rev-coordinate");
    env.sc("SC_AUTO_SHARE", "0");
    // Axis positions are zero-based. -1 = remove the first slot, +1 = insert before it.
    // 0 = delete the last slot. In the first two cases the old slot still has the same value.
    for vertical in [false, true] {
        for (delta, edit) in [(0, "3"), (-1, "3"), (1, "1"), (-1, "33")] {
            let path = env.path(&format!("location-{vertical}-{delta}-{edit}.xlsx"));
            let coord = |k: u32| if vertical { (k, 0) } else { (0, k) };
            let mut seed = Workbook::new_blank();
            for k in 0..4 {
                let (r, c) = coord(k);
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut seed, 0).set(
                    r,
                    c,
                    num((k + 1) as f64),
                );
            }
            sheetcore::xlsx::save_atomic(&path, &seed).unwrap();
            let mut a = open(&path, "测试员");
            a.app.autosave = false;
            a.doc.collab.auto_share = false;
            a.enable_audit_for_current_workbook();
            save(&mut a);
            let (r, c) = coord(1);
            type_in(&mut a, r, c, edit);
            let idx = a.doc.audit.rev.len().checked_sub(1).unwrap();
            let at = if delta == 0 { 3 } else { 0 };
            a.sel = coord(at);
            a.sel_end = a.sel;
            if vertical {
                a.apply_local_structural(
                    0,
                    if delta == 1 {
                        Structural::InsertRows { at, n: 1 }
                    } else {
                        Structural::DeleteRows { at, n: 1 }
                    },
                );
            } else {
                a.ribbon_action(
                    if delta == 1 { "InsertColumn" } else { "DeleteColumn" },
                    &egui::Context::default(),
                );
            }
            let current = coord((1 + delta) as u32);
            let expected_name = a.wb.sheet(0).name.clone();
            let read = |w: &Workbook, k| {
                let (r, c) = coord(k);
                w.display_cell(0, r, c).to_string()
            };
            assert_eq!(read(&a.wb, (1 + delta) as u32), edit);
            let rows = a.build_operation_rows();
            let row =
                rows.iter().find(|row| row.revert_rev_idx == Some(idx)).expect("missing pending revision");
            let jump = a.resolve_audit_jump(row);
            a.revert_revision(idx);
            let expected = match delta {
                -1 => ["2", "3", "4", "", ""],
                1 => ["", "1", "2", "3", "4"],
                _ => ["1", "2", "3", "", ""],
            };
            let check = |w: &Workbook| assert_eq!([0, 1, 2, 3, 4].map(|k| read(w, k)), expected);
            save(&mut a);
            assert!(!a.wb.dirty, "{}", a.status);
            check(&a.wb);
            check(&sheetcore::xlsx::load(&path).unwrap());
            assert_eq!(jump, Some((expected_name, current.0, current.1)));
        }
    }
}

#[test]
fn m309_saved_plain_revision_stays_live_and_reopened_record_is_historical() {
    let env = crate::test_env::TestEnv::new("m309-save-reopen-live");
    env.sc("SC_AUTO_SHARE", "0");
    let path = ledger(&env, "stays-live.xlsx", 3);
    let mut a = open(&path, "测试");
    a.app.autosave = false;
    type_in(&mut a, 0, 0, "7");
    let i = a.doc.audit.rev.len().checked_sub(1).unwrap();
    let key = a.doc.audit.rev[i].local_key(a.doc_uid).expect("live A1");
    save(&mut a);
    assert!(!a.wb.dirty, "{}", a.status);
    a.app.revision_writer.flush();
    assert!(a.wb.audit.log.is_none(), "this control requires plain local revisions");
    let row = a
        .build_operation_rows()
        .into_iter()
        .find(|row| row.local_key == Some(key))
        .expect("live saved row");
    assert!(!row.pending);
    assert_eq!(row.revert_rev_idx, Some(i));
    assert_eq!(a.resolve_audit_jump(&row).map(|(_, r, c)| (r, c)), Some((0, 0)));

    // Reopen the actual saved bytes and local log. Same content and name do
    // not establish that another open document is the original owner.
    {
        let mut other = open(&path, "测试");
        other.app.autosave = false;
        let j = other
            .doc
            .audit
            .rev
            .iter()
            .rposition(|e| !e.remote && e.cells.len() == 1 && e.cells[0].after.to_cell() == num(7.))
            .expect("archived A1=7");
        let archive = other.revision_row(j, other.doc.audit.rev.len());
        assert!(archive.local_key.is_none());
        assert!(archive.revert_rev_idx.is_none());
        assert_eq!(other.resolve_audit_jump(&archive).map(|(_, r, c)| (r, c)), Some((0, 0)));
        assert!(other.resolve_audit_jump(&row).is_none());
        let state = |a: &SheetApp| (a.doc_gen, a.undo.depth(), a.wb.dirty, a.wb.sheet(0).value(0, 0));
        let before = state(&other);
        other.revert_revision(j);
        assert_eq!(state(&other), before);
        assert_eq!(other.wb.sheet(0).value(0, 0), Value::Number(7.));
    }
    crate::small_dialogs::review_security::revert_bound_revision(&mut *a, i, Some(key));
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(1.), "{}", a.status);
    assert!(a.wb.dirty);
}

#[test]
fn m309_open_completion_prepending_old_rows_does_not_shift_the_pending_action() {
    let env = crate::test_env::TestEnv::new("m309-append-after-open");
    env.sc("SC_AUTO_SHARE", "0");
    let mut a = audited(&env, "prepend.xlsx", 3);
    a.app.autosave = false;
    type_in(&mut a, 0, 0, "7");
    let i = a.doc.audit.rev.len().checked_sub(1).unwrap();
    let key = a.doc.audit.rev[i].local_key(a.doc_uid).unwrap();
    let old_row = a.build_operation_rows().into_iter().find(|row| row.local_key == Some(key)).unwrap();
    // The auxiliary open worker prepends archived rows to local edits. Simulate
    // its completed splice without depending on callback scheduling.
    let history = serde_json::from_value(serde_json::to_value(&a.doc.audit.rev[i]).unwrap()).unwrap();
    a.doc.audit.rev.insert(0, history);
    assert!(a.resolve_audit_jump(&old_row).is_none());
    let rows: Vec<_> = a.build_operation_rows().into_iter().filter(|r| r.local_key == Some(key)).collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].revert_rev_idx, Some(i + 1));
    assert_eq!(a.resolve_audit_jump(&rows[0]).map(|(_, r, c)| (r, c)), Some((0, 0)));
    crate::small_dialogs::review_security::revert_bound_revision(&mut *a, i, Some(key));
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(7.));
    crate::small_dialogs::review_security::revert_bound_revision(&mut *a, i + 1, Some(key));
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(1.));
}

/// 保存线程停在算审计哈希之前，直到 `release` 发出信号；期间的改动都晚于快照。
fn save_held(a: &mut SheetApp) -> std::sync::mpsc::Sender<()> {
    use crate::document_tasks::{set_save_phase_hook, SavePhaseHookPoint};
    let (start, arrived) = std::sync::mpsc::channel();
    let (release, rx) = std::sync::mpsc::channel::<()>();
    let gate = std::sync::Mutex::new(rx);
    set_save_phase_hook(Some(Arc::new(move |point, _| {
        if point == SavePhaseHookPoint::BeforeAuditStateHash {
            let _ = start.send(());
            let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(60));
        }
    })));
    a.save(false);
    arrived.recv_timeout(Duration::from_secs(20)).expect("save reached the worker");
    set_save_phase_hook(None);
    release
}

/// 成员 2 的一格改动，按收到远端操作的真实登记入口写入。
fn guest_types(a: &mut SheetApp, sheet: usize, row: u32, val: f64) {
    let before = Some(num(match a.wb.sheets[sheet].value(row, 1) { Value::Number(n) => n, _ => 0. }));
    let op = sheetcore::sync::Op {
        sheet, row, col: 1, site: 2, ts: 10 + u64::from(row),
        value: sheetcore::sync::ValueWire::Number(val), formula: None,
    };
    a.wb.sheets[sheet].set(row, 1, num(val));
    a.record_remote_ops(&[op], vec![before]);
    a.wb.dirty = true;
    a.doc_gen = a.doc_gen.wrapping_add(1);
}

fn with_guest(env: &crate::test_env::TestEnv, name: &str) -> Box<SheetApp> {
    let mut a = audited(env, name, 3);
    a.app.autosave = false;
    a.doc.audit.audit_state.peer_identities.insert(2, sheetcore::audit::AuditAuthor {
        display_name: "Guest".into(), os_user: "Test".into(), machine: "Fixture".into(),
        pubkey_hex: "bb".repeat(64),
    });
    a
}

fn author_of(path: &Path, row: u32) -> (String, String) {
    let wb = sheetcore::xlsx::load(path).unwrap();
    let who = wb.audit.log.as_ref().unwrap().lookup_blame(&wb.sheets[0].name, row, 1)
        .map(|b| b.author.display_name.clone()).unwrap_or_default();
    (wb.display_cell(0, row, 1), who)
}

fn steps_per_commit(path: &Path) -> Vec<usize> {
    let wb = sheetcore::xlsx::load(path).unwrap();
    wb.audit.log.as_ref().unwrap().commits.iter()
        .map(|c| c.bulk_ops.iter().filter(|b| sheetcore::audit_ops::is_step(&b.range_digest)).count())
        .collect()
}

#[test]
fn m314x_guest_edit_during_a_style_save_keeps_its_own_author() {
    let env = crate::test_env::TestEnv::new("m314x-author");
    env.sc("SC_AUTO_SHARE", "0");
    let _hook = crate::document_tasks::lock_save_phase_hook_for_test();
    for (name, guest_first, wait_receipt) in
        [("style", false, false), ("after", false, true), ("two", true, false)]
    {
        let mut a = with_guest(&env, &format!("{name}.xlsx"));
        let path = a.wb.path.clone().unwrap();
        if guest_first {
            guest_types(&mut a, 0, 0, 40.);
        } else {
            a.sel = (0, 0);
            a.sel_end = (0, 0);
            a.apply_style(|s| s.format = "0.00%".into());
        }
        let release = save_held(&mut a);
        if wait_receipt {
            release.send(()).unwrap();
            wait(&mut a, "保存", |a| a.has_pending_save(), |a| a.poll_save());
        }
        guest_types(&mut a, 0, 2, 42.);
        let _ = release.send(());
        wait(&mut a, "保存", |a| a.has_pending_save(), |a| a.poll_save());
        assert!(a.wb.dirty, "{name}: the later edit still needs saving");
        save(&mut a);
        assert_eq!(author_of(&path, 2), ("42".into(), "Guest".into()), "{name}");
        if guest_first {
            assert_eq!(author_of(&path, 0), ("40".into(), "Guest".into()), "{name}");
        }
    }
}

#[test]
fn m314x_steps_after_the_snapshot_are_saved_by_the_next_save() {
    let env = crate::test_env::TestEnv::new("m314x-steps");
    env.sc("SC_AUTO_SHARE", "0");
    let _hook = crate::document_tasks::lock_save_phase_hook_for_test();
    // Same member typing twice within the merge window, once across the snapshot and once after it.
    let mut a = with_guest(&env, "merge.xlsx");
    let path = a.wb.path.clone().unwrap();
    let base = steps_per_commit(&path).len();
    guest_types(&mut a, 0, 0, 40.);
    let release = save_held(&mut a);
    guest_types(&mut a, 0, 2, 42.);
    guest_types(&mut a, 0, 3, 43.);
    release.send(()).unwrap();
    wait(&mut a, "保存", |a| a.has_pending_save(), |a| a.poll_save());
    save(&mut a);
    assert_eq!(steps_per_commit(&path)[base..], [1, 1]);
    assert_eq!(author_of(&path, 3), ("43".into(), "Guest".into()));

    // Undoing a step that is already inside the snapshot is a new step of its own.
    let mut a = with_guest(&env, "undo.xlsx");
    let path = a.wb.path.clone().unwrap();
    let base = steps_per_commit(&path).len();
    type_in(&mut a, 0, 0, "7");
    let release = save_held(&mut a);
    a.do_undo(false);
    release.send(()).unwrap();
    wait(&mut a, "保存", |a| a.has_pending_save(), |a| a.poll_save());
    assert!(a.wb.dirty, "{}", a.status);
    save(&mut a);
    assert_eq!(steps_per_commit(&path)[base..], [1, 1]);
}

#[test]
fn m314x_condensing_steps_keeps_the_save_boundary() {
    let env = crate::test_env::TestEnv::new("m314x-condense");
    env.sc("SC_AUTO_SHARE", "0");
    let mut wb = Workbook::new_blank();
    wb.sheets.push(sheetcore::model::Sheet::new("Two"));
    for (boundary, total) in [(1_000u32, 4_097u32), (2_047, 4_097), (2_048, 4_097), (2_047, 4_096), (3_000, 4_097)] {
        let mut st = crate::audit_ui::DocAuditState::default();
        for i in 1..=total {
            let step = sheetcore::audit_ops::OpStep {
                ts_ms: u64::from(i), author: Default::default(), sheet_name: format!("S{}", i % 2),
                action: "编辑".into(), area: Some((i, 0, i, 0)), cells: 1, detail: String::new(),
                structural_before: 0, merged: 1,
            };
            st.push_step(None, u64::from(i % 2), step, false);
            if i == boundary {
                st.steps_handed_out_seq.set(st.pending_steps.last().unwrap().seq);
            }
        }
        let handed = st.steps_handed_out_seq.get();
        let cells = |later: bool| -> u64 {
            st.pending_steps.iter().filter(|s| (s.seq > handed) == later).map(|s| s.step.cells).sum()
        };
        assert_eq!((cells(false), cells(true)), (u64::from(boundary), u64::from(total - boundary)), "{boundary}/{total}");
        assert!(st.pending_steps.is_sorted_by_key(|s| s.seq));
        assert!(st.pending_steps.len() <= 4_096);
    }
}

#[cfg(test)]
mod m3x_h_ledger {

    use super::*;

    #[test]
    fn m3x398_513_visible_deletion_bands_do_not_turn_moved_values_into_edits() {
        let env = crate::test_env::TestEnv::new("m3x398");
        env.sc("SC_AUTO_SHARE", "0");
        for n in [512u32, 513] {
            let mut a = audited(&env, &format!("bands-{n}.xlsx"), 1026);
            let before = head(&a).seq;
            let bands = (0..n).map(|i| (2 * i, 2 * i)).collect();
            a.execute_delete_row_intervals(0, bands, "删除可见行".into()).unwrap();
            save(&mut a);
            let disk = sheetcore::xlsx::load(a.wb.path.as_deref().unwrap()).unwrap();
            let entry = disk.audit.log.as_ref().unwrap().commits.last().unwrap();
            assert_eq!(entry.seq, head(&a).seq);
            assert_eq!(disk.sheet(0).value(1025 - n, 0), sheetcore::Value::Number(1026.));
            assert!(entry.seq > before);
            assert_eq!(a.wb.sheet(0).value(1025 - n, 0), sheetcore::Value::Number(1026.));
            assert_eq!(entry.total_cell_changes, 0, "{n} intervals");
            assert!(!entry.bulk_ops.is_empty(), "must retain a structural record");
            a.do_undo(false);
            assert_eq!(a.wb.sheet(0).value(1025, 0), sheetcore::Value::Number(1026.));
        }
    }
    #[test]
    fn m3x529_unchanged_format_never_relabels_a_prior_operation_after_saving() {
        let env = crate::test_env::TestEnv::new("m3x529");
        env.sc("SC_AUTO_SHARE", "0");
        for n in [1024u32, 1025, 16400] {
            let p = env.path(&format!("general-{n}.xlsx"));
            sheetcore::xlsx::save_atomic(&p, &sheetcore::Workbook::new_blank()).unwrap();
            let mut a = open(&p, "Editor");
            a.app.autosave = false;
            a.app.prefs.backup_enabled = false;
            a.doc.collab.auto_share = false;
            a.enable_audit_for_current_workbook();
            save(&mut a);
            type_in(&mut a, 0, 3, "5");
            a.audit_sync_undo_steps();
            let previous = a.undo.depth();
            a.sel = (0, 0);
            a.sel_end = (n - 1, 0);
            a.ribbon_action("NumberFormat:General", &egui::Context::default());
            a.audit_sync_undo_steps();
            assert_eq!(a.undo.depth(), previous);
            save(&mut a);
            let re = sheetcore::xlsx::load(&p).unwrap();
            let last = re.audit.log.as_ref().unwrap().commits.last().unwrap();
            assert_eq!(re.sheet(0).value(0, 3), sheetcore::Value::Number(5.));
            assert_eq!(last.total_cell_changes, 1);
            assert_eq!(last.bulk_ops.len(), 1, "n={n} {:?}", last.bulk_ops);
            let step =
                sheetcore::audit_ops::parse_step(&last.bulk_ops[0].range_digest).expect("previous D1 step");
            assert_eq!(step.area, Some((0, 3, 0, 3)));
            assert_eq!(step.cells, 1);
        }
    }

    #[test]
    fn m3x399_omitted_cells_do_not_inherit_the_first_detail_sheet() {
        let env = crate::test_env::TestEnv::new("m3x399");
        env.sc("SC_AUTO_SHARE", "0");
        let path = env.path("two-tables.xlsx");
        let mut base = Workbook::new_blank();
        base.sheets.push(sheetcore::Sheet::new("Ledger"));
        sheetcore::xlsx::save_atomic(&path, &base).unwrap();
        let mut app = open(&path, "Editor");
        app.app.autosave = false;
        app.app.prefs.backup_enabled = false;
        app.doc.collab.auto_share = false;
        app.enable_audit_for_current_workbook();
        save(&mut app);
        type_in(&mut app, 0, 0, "19");
        assert!(app.switch_sheet_view(1));
        for r in 0..150 {
            type_in(&mut app, r, 0, &(r + 1).to_string());
        }
        save(&mut app);
        let re = sheetcore::xlsx::load(&path).unwrap();
        let log = re.audit.log.as_ref().unwrap();
        let last = log.commits.last().unwrap();
        assert_eq!(last.total_cell_changes, 151);
        assert_eq!(last.cells.len(), 120);
        assert_eq!(last.cells.iter().filter(|c| log.sheet_of(c.sheet_idx) == "Ledger").count(), 119);
        let omitted = last
            .bulk_ops
            .iter()
            .filter(|op| op.kind == sheetcore::audit_ops::KIND_OVERFLOW)
            .collect::<Vec<_>>();
        assert_eq!(omitted.len(), 1);
        assert_eq!(log.sheet_of(omitted[0].sheet_idx), "Ledger");
        assert!(omitted[0].summary.contains("31"));
    }
}

#[cfg(test)]
mod m5p2d_sync;
