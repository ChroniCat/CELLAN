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
