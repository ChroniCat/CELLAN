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
