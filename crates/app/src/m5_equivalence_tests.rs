//! M5.5 跨入口语义等价矩阵、算法阈值 `T-1 / T / T+1` 边界等价矩阵，
//! 以及产品级 `trim_selected_cells` 端到端架构闭环验收测试。
//!
//! 全部用例均通过 [`TestEnv`] 隔离 `LOCALAPPDATA` / `TEMP`，严禁污染宿主机环境；
//! 全部阈值边界测试直接引用生产源码导出的命名常量，严禁硬编码魔数。

use std::time::{Duration, Instant};

use eframe::egui;
use serde_json::json;
use sheetcore::protection::SheetProtection;
use sheetcore::richtext::RichRun;
use sheetcore::style::CellStyle;
use sheetcore::sync::STYLE_PALETTE_CHUNK_ITEMS;
use sheetcore::tx::{CellBatchIntent, CellWrite};
use sheetcore::undo::COW_BATCH_THRESHOLD;
use sheetcore::{Cell, InputOrigin, Value, Workbook};

use super::SheetApp;
use crate::ai_agent::ToolCallSpec;
use crate::ai_sandbox::{HostRequest, HostResponse, SandboxHost, host_ops::WorkbookBridge};
use crate::collab_outbox::COLLAB_OUTBOX_FRAME_BUDGET;
use crate::data_reorder::until;
use crate::find_navigation::ASYNC_REPLACE_THRESHOLD;
use crate::recalc_sched::SYNC_RECALC_CELL_THRESHOLD;
use crate::test_env::TestEnv;

/// 构造干净的双端真实 TCP 协作对 `(host, guest)`，完整同步 `init_wb` 构造的初始态 `S0`
/// （含 `authored_input` 种子、公式、动态数组、样式与富文本），不混入 `sort_apps_with_baseline`
/// 的固定 `(0,0)=2.0` 夹具。
fn collab_pair_with_wb(
    env: &TestEnv,
    init_wb: impl FnOnce(&mut Workbook),
) -> (Box<SheetApp>, Box<SheetApp>) {
    use sheetcore::sync::{Cursor, Peer};

    let ctx = egui::Context::default();
    let mut host = SheetApp::new_with_context(&ctx, None);
    let mut guest = SheetApp::new_with_context(&ctx, None);
    host.wb.path = Some(env.path("host.xlsx"));
    guest.wb.path = Some(env.path("guest.xlsx"));

    init_wb(&mut host.wb);
    let (net, port) = crate::net::host_for_test(1, "H", "doc", "m55");
    let mut peer = Peer::new(1);
    for (si, sh) in host.wb.sheets.iter().enumerate() {
        for (pos, _) in sh.iter() {
            if let Some(cell) = sh.authored_input(pos.row, pos.col) {
                peer.seed_cell(si, pos.row, pos.col, cell.as_ref());
            }
        }
    }
    net.seed_snapshot(
        &peer,
        &host.wb,
        Cursor {
            site: 1,
            name: "H".into(),
            color: 1,
            sheet: 0,
            row: 0,
            col: 0,
            end_row: None,
            end_col: None,
        },
    );
    host.doc.collab.peer = Some(peer);
    host.net = Some(net);
    host.undo.set_site(1);

    guest.net = Some(
        crate::net::join(
            2,
            "G".into(),
            "doc".into(),
            &format!("127.0.0.1:{port}"),
            "m55".into(),
        )
        .unwrap(),
    );
    guest.doc.collab.peer = Some(Peer::new(2));
    guest.undo.set_site(2);
    until(&mut host, &mut guest, |_, g| {
        g.doc.collab.joined_doc && !g.doc.collab.in_snapshot
    });
    sheetcore::formula::recalc_all(&mut guest.wb);
    (host, guest)
}

fn text(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

fn formula(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

fn wait_find_scan(app: &mut SheetApp) {
    let start = Instant::now();
    while app.find_jobs.find_scan.is_some() {
        app.poll_find_scan();
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "async find/replace scan timed out: {}",
            app.status
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn m5_audit_prepared_edits_reject_coordinate_drift_and_missing_history() {
    use sheetcore::tx::TxError;
    let _env = TestEnv::new("m5-guard-coordinates");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.wb.sheets[0].set(0, 0, text("old"));
    let batch = CellBatchIntent::new(0, vec![CellWrite::cell(0, 0, text("new"))]);
    let pending = app.prepare_cell_batch_tx(batch, "编辑", None).unwrap();
    let guard = app.capture_replacement_guard(Some(0));
    let mut staged = sheetcore::Sheet::default();
    staged.set(0, 0, text("unchecked"));
    let no_history = app.prepare_replacement_tx(
        &guard, false, std::sync::Arc::new(app.wb.clone()),
        [(0, (staged, vec![(0, 0)]))].into(), None, Vec::new(), 1, false, None, "ok".into(),
    ).unwrap();
    assert_eq!(app.commit_prepared_replacement_tx(no_history), Err(TxError::WriteBlocked));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("old".into()));
    assert_eq!(app.undo.depth(), (0, 0));
    app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("old".into()));
    let depth = app.undo.depth();
    assert!(app.commit_sandbox_cell_batch(pending, "编辑").is_err());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(app.undo.depth(), depth);
}

#[test]
fn m5_audit_generic_cell_batch_cannot_skip_permissions() {
    let _env = TestEnv::new("m5-audit-generic");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.wb.sheets[0].protection = Some(SheetProtection { sheet: true, ..Default::default() });
    app.wb.dirty = false;
    let batch = CellBatchIntent::new(0, vec![CellWrite::cell(0, 0, num(42.))]);
    let result = app.execute_local_tx(sheetcore::tx::TxIntent::CellBatch(batch), None, (0, 0, 0));
    assert!(matches!(result, Err(sheetcore::tx::TxError::WriteBlocked)));
    assert!(!crate::frame_pipeline::FramePipelineHost::commit_probe_cell(&mut *app, 0, 0, num(42.)));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(app.undo.depth(), (0, 0));
    assert!(!app.wb.dirty);
}

#[test]
fn m5_audit_replace_numeric_equivalent_is_a_strict_noop() {
    let _env = TestEnv::new("m5-audit-replace-noop");
    for count in [1, ASYNC_REPLACE_THRESHOLD] {
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        for r in 0..count as u32 {
            app.wb.sheets[0].set(r, 0, num(1.));
        }
        app.wb.dirty = false;
        let gen_before = app.doc_gen;
        app.find.find = "1".into();
        app.find.replace = "1.0".into();
        app.replace_all();
        wait_find_scan(&mut app);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.));
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, gen_before);
    }
}

#[test]
fn m5_audit_replace_preserves_dynamic_anchor_history_across_thresholds() {
    let _env = TestEnv::new("m5-replace-declarations");
    let ctx = egui::Context::default();
    for count in [1, ASYNC_REPLACE_THRESHOLD, COW_BATCH_THRESHOLD + 1] {
        let mut app = SheetApp::new_with_context(&ctx, None);
        let sh = &mut app.wb.sheets[0];
        sh.set_with_dynamic_declaration(0, 0, formula("=SEQUENCE(3)"), true);
        for r in 1..count as u32 {
            sh.set(r, 1, formula("=3"));
        }
        sheetcore::formula::recalc_all_force(&mut app.wb);
        app.wb.calc_manual = true;
        app.doc.calc.manual_calc = true;
        app.find.in_formula = true;
        app.find.find = "3".into();
        app.find.replace = "4".into();
        app.replace_all();
        wait_find_scan(&mut app);
        let sh = app.wb.sheet(0);
        assert_eq!(sh.formula_of(0, 0), Some("=SEQUENCE(4)"), "{}", app.status);
        assert!(!sh.is_declared_dynamic_formula(0, 0), "stale declaration, {count}");
        assert_eq!(sh.value(2, 0), Value::Empty, "stale tail, {count}");
        assert!(app.apply_undo(false), "{}", app.status);
        assert!(app.wb.sheet(0).is_declared_dynamic_formula(0, 0), "undo {count}");
        assert_eq!(app.wb.sheet(0).formula_of(0, 0), Some("=SEQUENCE(3)"));
        assert!(app.apply_undo(true), "{}", app.status);
        assert!(!app.wb.sheet(0).is_declared_dynamic_formula(0, 0), "redo {count}");
    }
}

#[test]
fn m5_audit_partial_array_rejected_across_point_rect_and_source_clear() {
    use crate::tx_exec::AccessRequirements;
    let _env = TestEnv::new("m5-audit-array");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let sh = &mut app.wb.sheets[0];
    sh.set(0, 0, formula("=ROW(A1:A2)"));
    sh.set(1, 0, text("  tail  "));
    sh.arrays.push((sheetcore::model::CellRef::new(0, 0), (0, 0, 1, 0)));
    sh.set(1, 1, text("  ordinary  "));
    app.sel = (1, 0);
    app.sel_end = (1, 1);
    app.wb.dirty = false;
    let gen_before = app.doc_gen;
    app.trim_selected_cells();
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Text("  ordinary  ".into()));
    assert_eq!(app.undo.depth(), (0, 0));
    assert!(!app.wb.dirty);
    assert_eq!(app.doc_gen, gen_before);
    let mut req = AccessRequirements::for_sheet(0);
    req.source_clear_cells = vec![(0, 0), (0, 0)];
    assert!(app.preflight_access(&req, "剪切").is_err());
    req.source_clear_rects.push((1, 0, 1, 0));
    assert!(app.preflight_access(&req, "剪切").is_ok());
    let mut req = AccessRequirements::for_sheet(0).with_content_rect((1, 0, 1, 0));
    assert!(app.preflight_access(&req, "粘贴").is_err());
    req.content_cells.push((0, 0));
    assert!(app.preflight_access(&req, "粘贴").is_ok());
    let styles = AccessRequirements::for_sheet(0).with_format_rect((1, 0, 1, 0));
    assert!(app.preflight_access(&styles, "格式").is_ok());
}

#[test]
fn m5_audit_access_checks_expired_leases_and_out_of_range_points() {
    use crate::tx_exec::AccessRequirements;
    let _env = TestEnv::new("m5-audit-access");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.doc.collab.locks = sheetcore::sync::LockTable::new(0);
    app.doc.collab.locks.request(0, 1, 1, 42, "已过期", 0);
    let rect = AccessRequirements::for_sheet(0).with_content_rect((0, 0, 2, 2));
    assert!(app.preflight_access(&rect, "粘贴").is_ok());
    let mut req = AccessRequirements::for_sheet(0);
    req.content_cells.push((1, 1));
    assert!(app.preflight_access(&req, "替换").is_ok());
    req.format_cell_coords.push((0, sheetcore::sync::MAX_COLS));
    assert_eq!(app.preflight_access(&req, "格式"), Err(sheetcore::tx::TxError::InvalidCellCoord));
}

fn drain_outbox_and_sync(
    host: &mut SheetApp,
    guest: &mut SheetApp,
    mut done: impl FnMut(&SheetApp, &SheetApp) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if !host.doc.collab.outbox.is_empty() {
            let _ = host.drain_collab_outbox_frame();
        }
        if !guest.doc.collab.outbox.is_empty() {
            let _ = guest.drain_collab_outbox_frame();
        }
        host.poll_net();
        guest.poll_net();
        if host.doc.collab.outbox.is_empty()
            && guest.doc.collab.outbox.is_empty()
            && done(host, guest)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "TCP outbox convergence timed out (host_outbox={}, guest_outbox={}, host_status={}, guest_status={})",
            host.doc.collab.outbox.pending_ops(),
            guest.doc.collab.outbox.pending_ops(),
            host.status,
            guest.status,
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn sync_outbox_quiet(host: &mut SheetApp, guest: &mut SheetApp) {
    for _ in 0..8 {
        if !host.doc.collab.outbox.is_empty() {
            let _ = host.drain_collab_outbox_frame();
        }
        if !guest.doc.collab.outbox.is_empty() {
            let _ = guest.drain_collab_outbox_frame();
        }
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[derive(Clone, Debug, PartialEq)]
struct CellEquivPoint {
    row: u32,
    col: u32,
    origin: InputOrigin,
    declared_dynamic: bool,
    authored: Option<Cell>,
    evaluated: Value,
    effective_style: CellStyle,
    explicit_style: Option<CellStyle>,
    rich: Option<Vec<RichRun>>,
}

fn normalize_style_for_xlsx(mut st: CellStyle) -> CellStyle {
    if st.font.is_empty() {
        st.font = "Calibri".into();
    }
    st
}

fn capture_equiv_grid(wb: &Workbook, sheet: usize, rows: u32, cols: u32) -> Vec<CellEquivPoint> {
    let sh = wb.sheet(sheet);
    let mut out = Vec::with_capacity((rows * cols) as usize);
    for r in 0..rows {
        for c in 0..cols {
            let st = sh.input_state(r, c);
            let eff_sid = sh.style_of(r, c);
            let exp_sid = sh.explicit_style_of(r, c);
            out.push(CellEquivPoint {
                row: r,
                col: c,
                origin: st.origin,
                declared_dynamic: st.declared_dynamic,
                authored: st.input.map(|cell| cell.into_owned()),
                evaluated: sh.value(r, c),
                effective_style: normalize_style_for_xlsx(wb.styles.get(eff_sid).clone()),
                explicit_style: exp_sid.map(|sid| normalize_style_for_xlsx(wb.styles.get(sid).clone())),
                rich: sh.rich.get(&(r, c)).cloned(),
            });
        }
    }
    out
}

fn finish_silent_recalc(app: &mut SheetApp, ctx: &egui::Context) {
    let start = Instant::now();
    while !app.doc.calc.deps_built || app.doc.calc.bg_recalc_rx.is_some() || app.tasks.needs_full {
        app.start_silent_recalc(ctx);
        app.poll_silent_recalc();
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "background silent recalc timed out"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn assert_equiv_grids(
    context: &str,
    actual: &[CellEquivPoint],
    expected: &[CellEquivPoint],
    compare_rich: bool,
    in_memory_strict: bool,
) {
    assert_eq!(actual.len(), expected.len(), "{context}: grid size mismatch");
    for (a, e) in actual.iter().zip(expected.iter()) {
        assert_eq!(
            (a.row, a.col, a.origin),
            (e.row, e.col, e.origin),
            "{context}: input_state origin mismatch at ({},{})",
            a.row,
            a.col
        );
        if in_memory_strict {
            assert_eq!(
                a.declared_dynamic, e.declared_dynamic,
                "{context}: declared_dynamic mismatch at ({},{})",
                a.row, a.col
            );
        }
        assert_eq!(
            a.authored, e.authored,
            "{context}: authored_input mismatch at ({},{})",
            a.row, a.col
        );
        assert_eq!(
            a.evaluated, e.evaluated,
            "{context}: evaluated value mismatch at ({},{})",
            a.row, a.col
        );
        assert_eq!(
            a.effective_style, e.effective_style,
            "{context}: effective style_of mismatch at ({},{})",
            a.row, a.col
        );
        if in_memory_strict {
            assert_eq!(
                a.explicit_style, e.explicit_style,
                "{context}: explicit_style_of mismatch at ({},{})",
                a.row, a.col
            );
        }
        if compare_rich {
            assert_eq!(
                a.rich, e.rich,
                "{context}: rich runs mismatch at ({},{})",
                a.row, a.col
            );
        }
    }
}

/// 构造跨入口等价矩阵共享的标准初始态 `S0`：
/// - `A1` `(0, 0)`：待等价改写目标单元格，带前后空格文本 `"  TARGET_VAL  "`、显式解锁样式与富文本 runs；
/// - `A2` `(1, 0)`：纯值对照文本 `"TARGET_VAL"`（解锁），用于粘贴/填充源；
/// - `B1` `(0, 1)`：依赖公式 `=A1&"-OK"`（验证改写后即时重算）；
/// - `C1:C3` `(0..=2, 2)`：动态数组锚点 `=SEQUENCE(3)` 及两个派生溢出尾格（`InputOrigin::SpillTail`）；
/// - `D1` `(0, 3)`：仅继承列样式（无显式格样式，验证 `style_of` vs `explicit_style_of`）；
/// - `E1` `(0, 4)`：锁定单元格 `"  LOCKED_CELL  "`（用于受保护表拒写测试）。
fn populate_canonical_s0(wb: &mut Workbook) {
    let mut unlocked = wb.styles.get(0).clone();
    unlocked.locked = false;
    let unlocked_sid = wb.styles.intern(unlocked.clone());

    let mut tinted_unlocked = unlocked;
    tinted_unlocked.fill = Some([235, 245, 255]);
    let tinted_unlocked_sid = wb.styles.intern(tinted_unlocked);

    let mut col_style = wb.styles.get(0).clone();
    col_style.italic = true;
    col_style.locked = false;
    let col_sid = wb.styles.intern(col_style);

    let sh = &mut wb.sheets[0];
    sh.set_col_style(3, col_sid);
    sh.set(0, 0, text("  TARGET_VAL  "));
    sh.set_style(0, 0, tinted_unlocked_sid);
    sh.rich.insert(
        (0, 0),
        vec![
            RichRun::plain("  TARGET_"),
            RichRun {
                bold: true,
                ..RichRun::plain("VAL  ")
            },
        ],
    );
    sh.set(1, 0, text("TARGET_VAL"));
    sh.set_style(1, 0, unlocked_sid);
    sh.set(0, 1, formula("=A1&\"-OK\""));
    sh.set(0, 2, formula("=SEQUENCE(3)"));
    sh.set(0, 3, num(99.0));
    sh.set(0, 4, text("  LOCKED_CELL  "));
    sheetcore::formula::recalc_all(wb);
}

// ============================================================================
// 1. 产品级 `trim_selected_cells` 端到端终验收
// ============================================================================

#[test]
fn m55_trim_selected_cells_ribbon_e2e_multi_sel_protection_locks_undo_xlsx_and_tcp_outbox() {
    let env = TestEnv::new("m55-trim-selected-e2e");
    let ctx = egui::Context::default();

    // 0. 验证 customUI.xml 真实包含 `TrimSpaces` 菜单项且可无错解析
    let ribbon_xml = include_str!("../assets/ribbon/customUI.xml");
    assert!(
        ribbon_xml.contains("id=\"TrimSpaces\"") && ribbon_xml.contains("onAction=\"TrimSpaces\""),
        "customUI.xml 必须注册 TrimSpaces 按钮与 onAction"
    );

    let (mut host, mut guest) = collab_pair_with_wb(&env, |wb| {
        let mut unlocked = wb.styles.get(0).clone();
        unlocked.locked = false;
        let unlocked_sid = wb.styles.intern(unlocked);

        let sh = &mut wb.sheets[0];
        // 主选区 A1:C4
        sh.set(0, 0, text("  Alpha  "));
        sh.set_style(0, 0, unlocked_sid);
        sh.rich.insert(
            (0, 0),
            vec![
                RichRun::plain("  "),
                RichRun {
                    bold: true,
                    ..RichRun::plain("Alpha  ")
                },
            ],
        );
        sh.set(1, 0, text("\tBeta\n"));
        sh.set_style(1, 0, unlocked_sid);
        sh.set(2, 0, text("Clean"));
        sh.set_style(2, 0, unlocked_sid);
        sh.set(3, 0, text("   "));
        sh.set_style(3, 0, unlocked_sid);
        // 数字与公式不可被误伤
        sh.set(0, 1, num(42.5));
        sh.set(1, 1, formula("=LEN(A1)"));
        // 动态数组（锚点+派生尾格显示带空格文本，绝对不可被误写为字面量）
        sh.set(0, 2, formula("=IF(SEQUENCE(3)>0,\"  spill  \",\"\")"));
        // 多选区目标 E1 (0, 4) 与锁定格 F1 (0, 5)
        sh.set(0, 4, text("  MultiSel  "));
        sh.set_style(0, 4, unlocked_sid);
        sh.set(0, 5, text("  Locked  ")); // 默认 locked = true
        sheetcore::formula::recalc_all(wb);
    });
    host.workspace.has_open_workbook = true;

    // 核对初始动态数组溢出尾格语义
    assert_eq!(host.wb.sheet(0).input_state(1, 2).origin, InputOrigin::SpillTail);
    assert_eq!(host.wb.sheet(0).value(1, 2), Value::Text("  spill  ".into()));
    assert_eq!(host.wb.sheet(0).value(1, 1), Value::Number(9.0));

    // 1. 受保护表含锁定格：整批原子拒绝，零残留（主表、撤销栈、dirty、doc_gen、Outbox、Guest 全不变）
    host.wb.sheets[0].protection = Some(SheetProtection {
        sheet: true,
        ..Default::default()
    });
    host.wb.dirty = false;
    let undo_before = host.undo.depth();
    let gen_before = host.doc_gen;
    host.sel = (0, 0);
    host.sel_end = (0, 5);
    host.doc.view.extra_sel.clear();
    host.trim_selected_cells();
    assert!(
        host.status.contains("受保护"),
        "受保护表拒写应给出明确中文状态提示，实际: {}",
        host.status
    );
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::Text("  Alpha  ".into()));
    assert_eq!(host.wb.sheet(0).value(0, 5), Value::Text("  Locked  ".into()));
    assert!(host.wb.sheet(0).rich.contains_key(&(0, 0)));
    assert_eq!(host.undo.depth(), undo_before);
    assert!(!host.wb.dirty);
    assert_eq!(host.doc_gen, gen_before);
    assert!(host.doc.collab.outbox.is_empty());
    sync_outbox_quiet(&mut host, &mut guest);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Text("  Alpha  ".into()));

    // 解除保护进入协作锁冲突测试
    host.wb.sheets[0].protection = None;

    // 2. 协作锁冲突：Guest 持有 B1/A2 锁，整批原子拒绝零残留
    guest.net.as_ref().unwrap().request_lock(0, 1, 0, "Guest");
    until(&mut host, &mut guest, |h, _| {
        h.lock_holder_on(0, 1, 0).is_some()
            || h.net
                .as_ref()
                .and_then(|n| n.host_lock_conflict_cells(0, &[(1, 0)]))
                .is_some()
    });
    host.wb.dirty = false;
    let undo_before_lock = host.undo.depth();
    let gen_before_lock = host.doc_gen;
    host.sel = (0, 0);
    host.sel_end = (1, 0);
    host.trim_selected_cells();
    assert!(
        host.status.contains("正在编辑"),
        "协作锁冲突应提示持锁人，实际: {}",
        host.status
    );
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::Text("  Alpha  ".into()));
    assert_eq!(host.wb.sheet(0).value(1, 0), Value::Text("\tBeta\n".into()));
    assert_eq!(host.undo.depth(), undo_before_lock);
    assert!(!host.wb.dirty);
    assert_eq!(host.doc_gen, gen_before_lock);
    assert!(host.doc.collab.outbox.is_empty());
    guest.net.as_ref().unwrap().release_lock(0, 1, 0);
    until(&mut host, &mut guest, |h, _| {
        h.lock_holder_on(0, 1, 0).is_none()
            && h.net
                .as_ref()
                .and_then(|n| n.host_lock_conflict_cells(0, &[(1, 0)]))
                .is_none()
    });

    // 3. 构造 CollabOutbox 积压分片（> COLLAB_OUTBOX_FRAME_BUDGET）后立刻通过真实 Ribbon 入口
    //    `ribbon_action("TrimSpaces", &ctx)` 执行多选区去空格，验证 FIFO 定序 + 无误伤 + 双端收敛！
    let backlog_rows = (COLLAB_OUTBOX_FRAME_BUDGET + 64) as u32;
    for r in 0..backlog_rows {
        host.wb.sheets[0].set(r, 8, text("BEFORE_BACKLOG"));
        guest.wb.sheets[0].set(r, 8, text("BEFORE_BACKLOG"));
    }
    host.find.find = "BEFORE_BACKLOG".into();
    host.find.replace = "AFTER_BACKLOG".into();
    host.replace_all();
    wait_find_scan(&mut host);
    assert_eq!(
        host.doc.collab.outbox.pending_ops(),
        64,
        "前置替换应留下 64 条待排空尾片在 CollabOutbox 中"
    );
    let backlog_seq = host.doc.collab.outbox.chunks().front().unwrap().commit_seq();

    // 记录 S0（仅检查业务测试区 A1:F4）
    let s0_host = capture_equiv_grid(&host.wb, 0, 4, 6);

    // 设置主选区 A1:C4 + 多选区 E1:E1，经由真实功能区动作 `"TrimSpaces"` 触发！
    host.sel = (0, 0);
    host.sel_end = (3, 2);
    host.doc.view.extra_sel = vec![(0, 4, 0, 4)];
    let depth_before_trim = host.undo.depth();
    host.ribbon_action("TrimSpaces", &ctx);

    // 主持人在工作线程完成核对之前，同样只能报告待确认。旧输入与历史保持不变。
    assert!(host.status.contains("等待主持人"), "{}", host.status);
    assert!(!host.status.contains("已去除"), "{}", host.status);
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::Text("  Alpha  ".into()));
    assert_eq!(host.undo.depth(), depth_before_trim);
    assert!(
        host.doc.collab.outbox.is_empty(),
        "富文本房间事务提交前必须先排空积压 outbox 保持定序"
    );

    // 排空并通过真实 TCP 同步至 Guest，核对双端收敛
    drain_outbox_and_sync(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(0, 0) == Value::Text("Alpha".into())
            && g.wb.sheet(0).value(backlog_rows - 1, 8) == Value::Text("AFTER_BACKLOG".into())
            && g.wb.sheet(0).value(0, 4) == Value::Text("MultiSel".into())
            && g.wb.sheet(0).value(0, 0) == Value::Text("Alpha".into())
    });
    // 状态提示与精确改写格数（A1, A2, A4, E1 共 4 格；A3 Clean、B1 数字、B2 公式、C1:C3 动态数组均未动）
    // 含富文本格 A1 时经由房间事务同步，先自动排空前置 64 条 CollabOutbox 积压分片保证 FIFO 顺序，再提交富文本去空格事务
    assert!(
        host.status.contains("已去除 4 个单元格的首尾空格"),
        "意外状态提示: {}",
        host.status
    );
    assert_eq!(host.wb.sheet(0).value(0, 0), Value::Text("Alpha".into()));
    assert_eq!(host.wb.sheet(0).value(1, 0), Value::Text("Beta".into()));
    assert_eq!(host.wb.sheet(0).value(2, 0), Value::Text("Clean".into()));
    assert_eq!(host.wb.sheet(0).value(3, 0), Value::Empty);
    assert_eq!(host.wb.sheet(0).value(0, 4), Value::Text("MultiSel".into()));
    assert_eq!(host.wb.sheet(0).value(0, 5), Value::Text("  Locked  ".into()));
    assert_eq!(host.wb.sheet(0).value(0, 1), Value::Number(42.5));
    // 因前置积压表 > SYNC_RECALC_CELL_THRESHOLD (2,000)，泵完后台静默重算后 =LEN(A1) 应精确收敛至 5.0
    finish_silent_recalc(&mut host, &ctx);
    assert_eq!(host.wb.sheet(0).value(1, 1), Value::Number(5.0)); // =LEN(A1) 自动重算
    assert_eq!(host.wb.sheet(0).input_state(0, 2).origin, InputOrigin::Formula);
    assert_eq!(host.wb.sheet(0).input_state(1, 2).origin, InputOrigin::SpillTail);
    assert_eq!(host.wb.sheet(0).input_state(2, 2).origin, InputOrigin::SpillTail);
    assert_eq!(host.wb.sheet(0).value(1, 2), Value::Text("  spill  ".into()));
    let expected_a1_rich = vec![RichRun {
        bold: true,
        ..RichRun::plain("Alpha")
    }];
    assert_eq!(
        host.wb.sheet(0).rich.get(&(0, 0)),
        Some(&expected_a1_rich),
        "A1 去首尾空格后应保留字符级加粗富文本格式"
    );
    finish_silent_recalc(&mut guest, &ctx);
    assert_eq!(guest.wb.sheet(0).value(1, 1), Value::Number(5.0));
    let s1_host = capture_equiv_grid(&host.wb, 0, 4, 6);
    let s1_guest = capture_equiv_grid(&guest.wb, 0, 4, 6);
    assert_equiv_grids("trim S1 host vs guest", &s1_guest, &s1_host, true, true);

    // 4. 二次调用：严格 no-op（不入栈、不标脏、不升 doc_gen、不发包）
    host.wb.dirty = false;
    let undo_after_trim = host.undo.depth();
    let gen_after_trim = host.doc_gen;
    host.trim_selected_cells();
    assert!(
        host.status.contains("没有需要去除首尾空格"),
        "无变更状态提示异常: {}",
        host.status
    );
    assert_eq!(host.undo.depth(), undo_after_trim);
    assert!(!host.wb.dirty);
    assert_eq!(host.doc_gen, gen_after_trim);
    assert!(host.doc.collab.outbox.is_empty());

    // 5. Undo (S2 ≡ S0) -> Redo (S3 ≡ S1) + TCP 收敛 + XLSX 保存重开往返
    assert!(host.apply_undo(false), "undo trim failed: {}", host.status);
    drain_outbox_and_sync(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(0, 0) == Value::Text("  Alpha  ".into())
            && h.wb.sheet(0).value(0, 4) == Value::Text("  MultiSel  ".into())
            && g.wb.sheet(0).value(0, 0) == Value::Text("  Alpha  ".into())
            && g.wb.sheet(0).value(0, 4) == Value::Text("  MultiSel  ".into())
    });
    finish_silent_recalc(&mut host, &ctx);
    let s2_host = capture_equiv_grid(&host.wb, 0, 4, 6);
    assert_equiv_grids("trim S2 vs S0 (with rich)", &s2_host, &s0_host, true, true);
    finish_silent_recalc(&mut guest, &ctx);
    assert_eq!(guest.wb.sheet(0).value(1, 1), Value::Number(9.0));
    let s2_guest = capture_equiv_grid(&guest.wb, 0, 4, 6);
    assert_equiv_grids("trim S2 host vs guest", &s2_guest, &s2_host, true, true);

    assert!(host.apply_undo(true), "redo trim failed: {}", host.status);
    drain_outbox_and_sync(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(0, 0) == Value::Text("Alpha".into())
            && h.wb.sheet(0).value(0, 4) == Value::Text("MultiSel".into())
            && g.wb.sheet(0).value(0, 0) == Value::Text("Alpha".into())
            && g.wb.sheet(0).value(0, 4) == Value::Text("MultiSel".into())
    });
    finish_silent_recalc(&mut host, &ctx);
    let s3_host = capture_equiv_grid(&host.wb, 0, 4, 6);
    assert_equiv_grids("trim S3 vs S1", &s3_host, &s1_host, true, true);
    finish_silent_recalc(&mut guest, &ctx);

    // XLSX 保存重开往返验证（全部文件放在隔离 TestEnv 内）
    let xlsx_path = env.root().join("m55-trim-roundtrip.xlsx");
    sheetcore::xlsx::save(&xlsx_path, &host.wb).expect("save xlsx after trim");
    let mut reopened = sheetcore::xlsx::load(&xlsx_path).expect("reopen xlsx after trim");
    sheetcore::formula::recalc_all(&mut reopened);
    let s3_reopened = capture_equiv_grid(&reopened, 0, 4, 6);
    assert_equiv_grids("trim S3 vs XLSX reopened", &s3_reopened, &s3_host, true, false);

    // 6. 纯文本去空格场景下验证 CollabOutbox FIFO 定序（commit_seq 严格排在积压分片之后）
    host.wb.sheets[0].set(1, 4, text("  PlainBacklog  "));
    guest.wb.sheets[0].set(1, 4, text("  PlainBacklog  "));
    host.find.find = "AFTER_BACKLOG".into();
    host.find.replace = "FINAL_BACKLOG".into();
    host.replace_all();
    wait_find_scan(&mut host);
    assert_eq!(host.doc.collab.outbox.pending_ops(), 64);
    let plain_backlog_seq = host.doc.collab.outbox.chunks().front().unwrap().commit_seq();
    assert!(plain_backlog_seq > backlog_seq);
    host.sel = (1, 4);
    host.sel_end = (1, 4);
    host.doc.view.extra_sel.clear();
    host.ribbon_action("TrimSpaces", &ctx);
    assert_eq!(host.doc.collab.outbox.pending_ops(), 64 + 1);
    let plain_trim_seq = host.doc.collab.outbox.chunks().back().unwrap().commit_seq();
    assert!(plain_trim_seq > plain_backlog_seq, "纯文本 trim 必须按提交序排在积压分片之后");
    drain_outbox_and_sync(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).value(backlog_rows - 1, 8) == Value::Text("FINAL_BACKLOG".into())
            && g.wb.sheet(0).value(1, 4) == Value::Text("PlainBacklog".into())
    });
}

// ============================================================================
// 2. 跨入口语义等价矩阵（五大入口 + trim_selected_cells）
// ============================================================================

#[derive(Clone, Copy, Debug)]
enum EquivEntry {
    ManualEdit,
    PasteValues,
    PasteSpecialValues,
    FillUp,
    AiAgentSetCells,
    AiSandboxWbSetCells,
    FindReplaceSingle,
    FindReplaceAll,
    TrimSelectedCells,
}

impl EquivEntry {
    fn name(self) -> &'static str {
        match self {
            Self::ManualEdit => "manual_cell_edit",
            Self::PasteValues => "clipboard_paste_values",
            Self::PasteSpecialValues => "clipboard_paste_special_values",
            Self::FillUp => "fill_up_values",
            Self::AiAgentSetCells => "ai_agent_set_cells",
            Self::AiSandboxWbSetCells => "ai_sandbox_wb_set_cells",
            Self::FindReplaceSingle => "find_replace_single",
            Self::FindReplaceAll => "find_replace_all",
            Self::TrimSelectedCells => "trim_selected_cells",
        }
    }
}

#[test]
fn m55_cross_entry_semantic_equivalence_s0_s1_s2_s3_xlsx_and_tcp() {
    let env = TestEnv::new("m55-cross-entry-equiv");
    let ctx = egui::Context::default();

    let entries = [
        EquivEntry::ManualEdit,
        EquivEntry::PasteValues,
        EquivEntry::PasteSpecialValues,
        EquivEntry::FillUp,
        EquivEntry::AiAgentSetCells,
        EquivEntry::AiSandboxWbSetCells,
        EquivEntry::FindReplaceSingle,
        EquivEntry::FindReplaceAll,
        EquivEntry::TrimSelectedCells,
    ];

    let mut reference_s0: Option<Vec<CellEquivPoint>> = None;
    let mut reference_s1: Option<Vec<CellEquivPoint>> = None;

    for entry in entries {
        crate::clear_test_clipboard();
        let (mut host, mut guest) = collab_pair_with_wb(&env, |wb| {
            populate_canonical_s0(wb);
            // 统一让 A2 (1, 0) 具有与 A1 相同的解锁底色，使 FillUp 复制值且保持样式完全等价
            let a1_sid = wb.sheet(0).style_of(0, 0);
            wb.sheets[0].set_style(1, 0, a1_sid);
        });

        let s0 = capture_equiv_grid(&host.wb, 0, 3, 5);
        if let Some(ref_s0) = &reference_s0 {
            assert_equiv_grids(&format!("{} S0 baseline", entry.name()), &s0, ref_s0, true, true);
        } else {
            reference_s0 = Some(s0.clone());
        }

        // 执行等价编辑：将 A1 从 `"  TARGET_VAL  "` 改为 `"TARGET_VAL"`（保留 A1 样式，清除陈旧富文本 runs）
        match entry {
            EquivEntry::ManualEdit => {
                host.sel = (0, 0);
                host.sel_end = (0, 0);
                host.begin_edit(Some("TARGET_VAL".into()));
                host.commit_edit(None);
            }
            EquivEntry::PasteValues => {
                host.sel = (1, 0);
                host.sel_end = (1, 0);
                host.clip_copy(false, &ctx);
                host.sel = (0, 0);
                host.sel_end = (0, 0);
                host.clip_paste(true, host.clipboard.clip_stamp.clone());
            }
            EquivEntry::PasteSpecialValues => {
                host.sel = (1, 0);
                host.sel_end = (1, 0);
                host.clip_copy(false, &ctx);
                host.sel = (0, 0);
                host.sel_end = (0, 0);
                host.dialogs.cell_sheet.ps_kind = 1; // 仅数值
                host.dialogs.cell_sheet.ps_transpose = false;
                host.dialogs.cell_sheet.ps_op = 0;
                host.paste_special_apply(&ctx);
            }
            EquivEntry::FillUp => {
                // 使用 `fill_ops::fill_to_checked` 从 A2 (1,0) 向上填充到 A1 (0,0)
                host.sel = (1, 0);
                host.sel_end = (1, 0);
                assert!(
                    host.fill_to_checked(0, true),
                    "fill_to_checked failed: {}",
                    host.status
                );
            }
            EquivEntry::AiAgentSetCells => {
                let tc = ToolCallSpec {
                    name: "set_cells".into(),
                    arguments: json!({
                        "sheet": host.wb.sheet(0).name,
                        "edits": [{"cell": "A1", "value": "TARGET_VAL"}]
                    }),
                };
                host.apply_ai_write_tool_for_test(&tc, false)
                    .expect("ai_agent set_cells must succeed");
            }
            EquivEntry::AiSandboxWbSetCells => {
                let mut bridge = WorkbookBridge::from_app(&host, &[], None).unwrap();
                let resp = bridge.handle_call(HostRequest {
                    name: "wb_set_cells".into(),
                    args: vec![json!([{"cell": "A1", "value": "TARGET_VAL"}])],
                    kwargs: Default::default(),
                });
                assert!(matches!(resp, HostResponse::Ok { .. }));
                bridge
                    .into_patch()
                    .commit_to_app(&mut host)
                    .expect("ai_sandbox commit must succeed");
            }
            EquivEntry::FindReplaceSingle => {
                host.sel = (0, 0);
                host.sel_end = (0, 0);
                host.find.find = "  TARGET_VAL  ".into();
                host.find.replace = "TARGET_VAL".into();
                host.find.whole_cell = true;
                host.replace_current();
            }
            EquivEntry::FindReplaceAll => {
                host.sel = (0, 0);
                host.sel_end = (0, 0);
                host.find.find = "  TARGET_VAL  ".into();
                host.find.replace = "TARGET_VAL".into();
                host.find.whole_cell = true;
                host.replace_all();
                wait_find_scan(&mut host);
            }
            EquivEntry::TrimSelectedCells => {
                host.sel = (0, 0);
                host.sel_end = (0, 0);
                host.doc.view.extra_sel.clear();
                host.trim_selected_cells();
            }
        }

        // 排空发件箱并泵动网络（兼顾直接提交与富文本房间事务 `RoomTx` 确认），核验双端 S1 收敛
        drain_outbox_and_sync(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(0, 0) == Value::Text("TARGET_VAL".into())
                && h.wb.sheet(0).value(0, 1) == Value::Text("TARGET_VAL-OK".into())
                && g.wb.sheet(0).value(0, 0) == Value::Text("TARGET_VAL".into())
                && g.wb.sheet(0).value(0, 1) == Value::Text("TARGET_VAL-OK".into())
        });

        // S1 核验：Host 与参考基准完全等价（TrimSelectedCells 额外保留裁剪后的字符级富文本 runs）
        let s1 = capture_equiv_grid(&host.wb, 0, 3, 5);
        assert_eq!(s1[0].evaluated, Value::Text("TARGET_VAL".into()), "{}", entry.name());
        assert_eq!(s1[0].origin, InputOrigin::Literal, "{}", entry.name());
        let preserves_trimmed_rich = matches!(entry, EquivEntry::TrimSelectedCells);
        if preserves_trimmed_rich {
            assert_eq!(
                s1[0].rich,
                Some(vec![
                    RichRun::plain("TARGET_"),
                    RichRun {
                        bold: true,
                        ..RichRun::plain("VAL")
                    },
                ]),
                "{}: trimmed rich runs must be preserved",
                entry.name()
            );
        } else {
            assert!(s1[0].rich.is_none(), "{}: stale rich runs must be stripped", entry.name());
        }
        assert_eq!(
            host.wb.sheet(0).value(0, 1),
            Value::Text("TARGET_VAL-OK".into()),
            "{}: dependent formula must recalculate",
            entry.name()
        );
        if let Some(ref_s1) = &reference_s1 {
            assert_equiv_grids(
                &format!("{} S1 vs ref", entry.name()),
                &s1,
                ref_s1,
                !preserves_trimmed_rich,
                true,
            );
        } else {
            reference_s1 = Some(s1.clone());
        }

        // TCP Guest 收敛核验（S1）
        let s1_guest = capture_equiv_grid(&guest.wb, 0, 3, 5);
        assert_equiv_grids(
            &format!("{} S1 guest vs host", entry.name()),
            &s1_guest,
            &s1,
            preserves_trimmed_rich,
            true,
        );

        // XLSX 保存重开往返核验（S1）
        let xlsx = env.root().join(format!("m55-equiv-{}.xlsx", entry.name()));
        sheetcore::xlsx::save(&xlsx, &host.wb).expect("save S1 xlsx");
        let mut reloaded = sheetcore::xlsx::load(&xlsx).expect("reload S1 xlsx");
        sheetcore::formula::recalc_all(&mut reloaded);
        let s1_xlsx = capture_equiv_grid(&reloaded, 0, 3, 5);
        assert_equiv_grids(&format!("{} S1 xlsx vs host", entry.name()), &s1_xlsx, &s1, true, false);

        // S2 核验：Undo 后严格回退到 S0（含富文本 runs 恢复与双端收敛；兼容房间事务 Undo 异步确认）
        assert!(host.apply_undo(false), "{} undo failed: {}", entry.name(), host.status);
        drain_outbox_and_sync(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(0, 0) == Value::Text("  TARGET_VAL  ".into())
                && h.wb.sheet(0).value(0, 1) == Value::Text("  TARGET_VAL  -OK".into())
                && g.wb.sheet(0).value(0, 0) == Value::Text("  TARGET_VAL  ".into())
                && g.wb.sheet(0).value(0, 1) == Value::Text("  TARGET_VAL  -OK".into())
        });
        let s2 = capture_equiv_grid(&host.wb, 0, 3, 5);
        assert_equiv_grids(&format!("{} S2 vs S0", entry.name()), &s2, &s0, true, true);
        let s2_guest = capture_equiv_grid(&guest.wb, 0, 3, 5);
        assert_equiv_grids(&format!("{} S2 guest vs host", entry.name()), &s2_guest, &s2, false, true);

        // S3 核验：Redo 后严格恢复到 S1（含双端收敛）
        assert!(host.apply_undo(true), "{} redo failed: {}", entry.name(), host.status);
        drain_outbox_and_sync(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(0, 0) == Value::Text("TARGET_VAL".into())
                && h.wb.sheet(0).value(0, 1) == Value::Text("TARGET_VAL-OK".into())
                && g.wb.sheet(0).value(0, 0) == Value::Text("TARGET_VAL".into())
                && g.wb.sheet(0).value(0, 1) == Value::Text("TARGET_VAL-OK".into())
        });
        let s3 = capture_equiv_grid(&host.wb, 0, 3, 5);
        assert_equiv_grids(&format!("{} S3 vs S1", entry.name()), &s3, &s1, true, true);
        let s3_guest = capture_equiv_grid(&guest.wb, 0, 3, 5);
        assert_equiv_grids(&format!("{} S3 guest vs host", entry.name()), &s3_guest, &s3, false, true);
    }

    // 补充：五大内容写入入口对动态数组溢出尾格 C2 `(1, 2)` 覆写字面量 `"BLOCK"` 的跨入口严格等价
    // （`InputOrigin::SpillTail` -> `InputOrigin::Literal`，锚点变 `#SPILL!`，Undo 恢复溢出归属，Redo 恢复阻塞，TCP 收敛）
    let spill_entries = [
        EquivEntry::ManualEdit,
        EquivEntry::PasteValues,
        EquivEntry::FillUp,
        EquivEntry::AiAgentSetCells,
        EquivEntry::AiSandboxWbSetCells,
    ];
    let mut spill_ref_s1: Option<Vec<CellEquivPoint>> = None;
    for entry in spill_entries {
        crate::clear_test_clipboard();
        let (mut host, mut guest) = collab_pair_with_wb(&env, |wb| {
            wb.sheets[0].set(0, 2, formula("=SEQUENCE(3)"));
            wb.sheets[0].set(2, 3, text("BLOCK"));
            sheetcore::formula::recalc_all(wb);
        });
        let s0 = capture_equiv_grid(&host.wb, 0, 3, 4);
        assert_eq!(host.wb.sheet(0).input_state(1, 2).origin, InputOrigin::SpillTail);

        match entry {
            EquivEntry::ManualEdit => {
                host.sel = (1, 2);
                host.sel_end = (1, 2);
                host.begin_edit(Some("BLOCK".into()));
                host.commit_edit(None);
            }
            EquivEntry::PasteValues => {
                host.sel = (2, 3);
                host.sel_end = (2, 3);
                host.clip_copy(false, &ctx);
                host.sel = (1, 2);
                host.sel_end = (1, 2);
                host.clip_paste(true, host.clipboard.clip_stamp.clone());
            }
            EquivEntry::FillUp => {
                // 使用水平填充从 D2 -> C2（先准备 D2 = "BLOCK" 再向左 fill_to_checked）
                host.wb.sheets[0].set(1, 3, text("BLOCK"));
                guest.wb.sheets[0].set(1, 3, text("BLOCK"));
                host.sel = (1, 3);
                host.sel_end = (1, 3);
                assert!(host.fill_to_checked(2, false));
                // 还原辅助格 D2 以对齐网格快照（仅比对列 0..3）
            }
            EquivEntry::AiAgentSetCells => {
                let tc = ToolCallSpec {
                    name: "set_cells".into(),
                    arguments: json!({
                        "sheet": host.wb.sheet(0).name,
                        "edits": [{"cell": "C2", "value": "BLOCK"}]
                    }),
                };
                host.apply_ai_write_tool_for_test(&tc, false).unwrap();
            }
            EquivEntry::AiSandboxWbSetCells => {
                let mut bridge = WorkbookBridge::from_app(&host, &[], None).unwrap();
                let resp = bridge.handle_call(HostRequest {
                    name: "wb_set_cells".into(),
                    args: vec![json!([{"cell": "C2", "value": "BLOCK"}])],
                    kwargs: Default::default(),
                });
                assert!(matches!(resp, HostResponse::Ok { .. }));
                bridge.into_patch().commit_to_app(&mut host).unwrap();
            }
            _ => unreachable!(),
        }

        let s1 = capture_equiv_grid(&host.wb, 0, 3, 3);
        assert_eq!(host.wb.sheet(0).input_state(1, 2).origin, InputOrigin::Literal);
        assert!(matches!(host.wb.sheet(0).value(0, 2), Value::Error(_)));
        if let Some(ref_s1) = &spill_ref_s1 {
            assert_equiv_grids(&format!("spill {} S1 vs ref", entry.name()), &s1, ref_s1, true, true);
        } else {
            spill_ref_s1 = Some(s1.clone());
        }

        drain_outbox_and_sync(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).input_state(1, 2).origin == InputOrigin::Literal
                && g.wb.sheet(0).value(1, 2) == Value::Text("BLOCK".into())
        });
        assert!(host.apply_undo(false), "spill {} undo failed", entry.name());
        assert_eq!(host.wb.sheet(0).input_state(1, 2).origin, InputOrigin::SpillTail);
        assert_eq!(host.wb.sheet(0).value(1, 2), Value::Number(2.0));
        assert_equiv_grids(
            &format!("spill {} S2 vs S0", entry.name()),
            &capture_equiv_grid(&host.wb, 0, 3, 3),
            &s0.iter().filter(|p| p.col < 3).cloned().collect::<Vec<_>>(),
            true,
            true,
        );
        assert!(host.apply_undo(true), "spill {} redo failed", entry.name());
        assert_equiv_grids(
            &format!("spill {} S3 vs S1", entry.name()),
            &capture_equiv_grid(&host.wb, 0, 3, 3),
            &s1,
            true,
            true,
        );
    }
}

#[test]
fn m55_cross_entry_rejection_atomicity_protection_format_and_collab_lock() {
    let env = TestEnv::new("m55-cross-entry-reject-atomicity");
    let ctx = egui::Context::default();

    // ------------------------------------------------------------------------
    // (A) 受保护表内容拒写（目标区域含锁定格）：六大入口全部原子零残留
    // ------------------------------------------------------------------------
    let content_reject_entries = [
        EquivEntry::ManualEdit,
        EquivEntry::PasteValues,
        EquivEntry::FillUp,
        EquivEntry::AiAgentSetCells,
        EquivEntry::AiSandboxWbSetCells,
        EquivEntry::FindReplaceAll,
        EquivEntry::TrimSelectedCells,
    ];
    for entry in content_reject_entries {
        crate::clear_test_clipboard();
        let (mut host, mut guest) = collab_pair_with_wb(&env, populate_canonical_s0);
        // 启用工作表保护：A1 解锁，E1 (0, 4) 锁定
        host.wb.sheets[0].protection = Some(SheetProtection {
            sheet: true,
            ..Default::default()
        });
        host.wb.dirty = false;
        let s0_host = capture_equiv_grid(&host.wb, 0, 3, 5);
        let s0_guest = capture_equiv_grid(&guest.wb, 0, 3, 5);
        let undo_before = host.undo.depth();
        let gen_before = host.doc_gen;

        match entry {
            EquivEntry::ManualEdit => {
                host.sel = (0, 4);
                host.sel_end = (0, 4);
                host.begin_edit(Some("BROKEN".into()));
                host.commit_edit(None);
            }
            EquivEntry::PasteValues => {
                host.sel = (1, 0);
                host.sel_end = (1, 0);
                host.clip_copy(false, &ctx);
                host.sel = (0, 0);
                host.sel_end = (0, 4); // 同时跨过解锁 A1 与锁定 E1
                host.clip_paste(true, host.clipboard.clip_stamp.clone());
            }
            EquivEntry::FillUp => {
                // A1 解锁、E1 锁定，向右填充 A1 -> E1 整批命中锁定 E1
                host.sel = (0, 0);
                host.sel_end = (0, 0);
                assert!(!host.fill_to_checked(4, false));
            }
            EquivEntry::AiAgentSetCells => {
                let tc = ToolCallSpec {
                    name: "set_cells".into(),
                    arguments: json!({
                        "sheet": host.wb.sheet(0).name,
                        "edits": [
                            {"cell": "A1", "value": "SHOULD_NOT_WRITE"},
                            {"cell": "E1", "value": "LOCKED_WRITE"}
                        ]
                    }),
                };
                assert!(host.apply_ai_write_tool_for_test(&tc, false).is_err());
            }
            EquivEntry::AiSandboxWbSetCells => {
                let mut bridge = WorkbookBridge::from_app(&host, &[], None).unwrap();
                let resp = bridge.handle_call(HostRequest {
                    name: "wb_set_cells".into(),
                    args: vec![json!([
                        {"cell": "A1", "value": "SHOULD_NOT_WRITE"},
                        {"cell": "E1", "value": "LOCKED_WRITE"}
                    ])],
                    kwargs: Default::default(),
                });
                assert!(matches!(resp, HostResponse::Ok { .. }));
                assert!(bridge.into_patch().commit_to_app(&mut host).is_err());
            }
            EquivEntry::FindReplaceAll => {
                host.find.find = "LOCKED_CELL".into();
                host.find.replace = "BROKEN".into();
                host.replace_all();
                wait_find_scan(&mut host);
            }
            EquivEntry::TrimSelectedCells => {
                host.sel = (0, 0);
                host.sel_end = (0, 4); // 同时覆盖解锁 A1 与锁定 E1
                host.trim_selected_cells();
            }
            _ => unreachable!(),
        }

        sync_outbox_quiet(&mut host, &mut guest);
        assert_equiv_grids(
            &format!("content reject {} host zero residue", entry.name()),
            &capture_equiv_grid(&host.wb, 0, 3, 5),
            &s0_host,
            true,
            true,
        );
        assert_equiv_grids(
            &format!("content reject {} guest zero residue", entry.name()),
            &capture_equiv_grid(&guest.wb, 0, 3, 5),
            &s0_guest,
            false,
            true,
        );
        assert_eq!(host.undo.depth(), undo_before, "{}: undo must stay untouched", entry.name());
        assert!(!host.wb.dirty, "{}: dirty must stay false", entry.name());
        assert_eq!(host.doc_gen, gen_before, "{}: doc_gen must stay untouched", entry.name());
        assert!(host.doc.collab.outbox.is_empty(), "{}: outbox must stay empty", entry.name());
    }

    // ------------------------------------------------------------------------
    // (B) 受保护表格式拒写（解锁格 + format_cells=false）：各改格式入口原子零残留
    // ------------------------------------------------------------------------
    let format_reject_entries = [
        EquivEntry::PasteValues,         // 带不同样式的普通粘贴
        EquivEntry::FillUp,              // 带不同样式的填充
        EquivEntry::AiAgentSetCells,     // bold: true
        EquivEntry::AiSandboxWbSetCells, // bold: true
        EquivEntry::FindReplaceSingle,   // 带 replace_style 的单格替换
    ];
    for entry in format_reject_entries {
        crate::clear_test_clipboard();
        // A2 在建房快照同步前即统一 intern 为加粗解锁，确保 Host 与 Guest 的样式表及初始有效样式完全一致；
        // A1 为非加粗底色解锁；开启保护且 format_cells=false
        let (mut host, mut guest) = collab_pair_with_wb(&env, |wb| {
            populate_canonical_s0(wb);
            let mut bold_unlocked = wb.styles.get(wb.sheet(0).style_of(1, 0)).clone();
            bold_unlocked.bold = true;
            let bold_unlocked_sid = wb.styles.intern(bold_unlocked);
            wb.sheets[0].set_style(1, 0, bold_unlocked_sid);
            wb.sheets[0].protection = Some(SheetProtection {
                sheet: true,
                ..Default::default()
            });
        });
        let bold_unlocked_sid = host.wb.sheet(0).style_of(1, 0);
        let guest_a2_sid = guest.wb.sheet(0).style_of(1, 0);
        let host_a2_st = host.wb.styles.get(bold_unlocked_sid).clone();
        let guest_a2_st = guest.wb.styles.get(guest_a2_sid).clone();
        assert!(
            !host_a2_st.locked && host_a2_st.bold,
            "{}: host A2 must start unlocked & bold before editing: {:?}",
            entry.name(),
            host_a2_st
        );
        assert!(
            !guest_a2_st.locked && guest_a2_st.bold,
            "{}: guest A2 must start unlocked & bold before editing (no missing-style fallback): {:?}",
            entry.name(),
            guest_a2_st
        );
        assert_eq!(
            host_a2_st,
            guest_a2_st,
            "{}: host & guest must share identical effective A2 style before editing",
            entry.name()
        );
        let host_a1_st = host.wb.styles.get(host.wb.sheet(0).style_of(0, 0)).clone();
        let guest_a1_st = guest.wb.styles.get(guest.wb.sheet(0).style_of(0, 0)).clone();
        assert!(
            !host_a1_st.locked && !host_a1_st.bold,
            "{}: host A1 must start unlocked & non-bold before editing",
            entry.name()
        );
        assert_eq!(
            host_a1_st,
            guest_a1_st,
            "{}: host & guest must share identical effective A1 style before editing",
            entry.name()
        );
        host.wb.dirty = false;
        let s0_host = capture_equiv_grid(&host.wb, 0, 3, 5);
        let s0_guest = capture_equiv_grid(&guest.wb, 0, 3, 5);
        let undo_before = host.undo.depth();
        let gen_before = host.doc_gen;

        match entry {
            EquivEntry::PasteValues => {
                host.sel = (1, 0);
                host.sel_end = (1, 0);
                host.clip_copy(false, &ctx);
                host.sel = (0, 0);
                host.sel_end = (0, 0);
                // 普通粘贴（带样式）到解锁 A1，因 format_cells=false 整批拒写
                host.clip_paste(false, host.clipboard.clip_stamp.clone());
            }
            EquivEntry::FillUp => {
                host.sel = (1, 0);
                host.sel_end = (1, 0);
                assert!(!host.fill_to_checked(0, true));
            }
            EquivEntry::AiAgentSetCells => {
                let tc = ToolCallSpec {
                    name: "set_cells".into(),
                    arguments: json!({
                        "sheet": host.wb.sheet(0).name,
                        "edits": [{"cell": "A1", "value": "TARGET_VAL", "bold": true}]
                    }),
                };
                assert!(host.apply_ai_write_tool_for_test(&tc, false).is_err());
            }
            EquivEntry::AiSandboxWbSetCells => {
                let mut bridge = WorkbookBridge::from_app(&host, &[], None).unwrap();
                let resp = bridge.handle_call(HostRequest {
                    name: "wb_set_cells".into(),
                    args: vec![json!([{"cell": "A1", "value": "TARGET_VAL", "bold": true}])],
                    kwargs: Default::default(),
                });
                assert!(matches!(resp, HostResponse::Ok { .. }));
                assert!(bridge.into_patch().commit_to_app(&mut host).is_err());
            }
            EquivEntry::FindReplaceSingle => {
                assert!(
                    host.execute_single_replace_tx(
                        0,
                        0,
                        0,
                        text("TARGET_VAL"),
                        Some(bold_unlocked_sid),
                    )
                    .is_err()
                );
            }
            _ => unreachable!(),
        }

        sync_outbox_quiet(&mut host, &mut guest);
        assert_equiv_grids(
            &format!("format reject {} host zero residue", entry.name()),
            &capture_equiv_grid(&host.wb, 0, 3, 5),
            &s0_host,
            true,
            true,
        );
        assert_equiv_grids(
            &format!("format reject {} guest zero residue", entry.name()),
            &capture_equiv_grid(&guest.wb, 0, 3, 5),
            &s0_guest,
            false,
            true,
        );
        assert_eq!(host.undo.depth(), undo_before, "{}: undo must stay untouched", entry.name());
        assert!(!host.wb.dirty, "{}: dirty must stay false", entry.name());
        assert_eq!(host.doc_gen, gen_before, "{}: doc_gen must stay untouched", entry.name());
        assert!(host.doc.collab.outbox.is_empty(), "{}: outbox must stay empty", entry.name());
    }

    // ------------------------------------------------------------------------
    // (C) 协作锁冲突拒写：六大入口全部原子零残留
    // ------------------------------------------------------------------------
    for entry in content_reject_entries {
        crate::clear_test_clipboard();
        let (mut host, mut guest) = collab_pair_with_wb(&env, populate_canonical_s0);
        guest.net.as_ref().unwrap().request_lock(0, 0, 0, "Guest");
        until(&mut host, &mut guest, |h, _| {
            h.lock_holder_on(0, 0, 0).is_some()
                || h.net
                    .as_ref()
                    .and_then(|n| n.host_lock_conflict_cells(0, &[(0, 0)]))
                    .is_some()
        });
        host.wb.dirty = false;
        let s0_host = capture_equiv_grid(&host.wb, 0, 3, 5);
        let s0_guest = capture_equiv_grid(&guest.wb, 0, 3, 5);
        let undo_before = host.undo.depth();
        let gen_before = host.doc_gen;

        match entry {
            EquivEntry::ManualEdit => {
                host.sel = (0, 0);
                host.sel_end = (0, 0);
                host.begin_edit(Some("LOCK_CONFLICT".into()));
                host.commit_edit(None);
            }
            EquivEntry::PasteValues => {
                host.sel = (1, 0);
                host.sel_end = (1, 0);
                host.clip_copy(false, &ctx);
                host.sel = (0, 0);
                host.sel_end = (0, 0);
                host.clip_paste(true, host.clipboard.clip_stamp.clone());
            }
            EquivEntry::FillUp => {
                host.sel = (1, 0);
                host.sel_end = (1, 0);
                assert!(!host.fill_to_checked(0, true));
            }
            EquivEntry::AiAgentSetCells => {
                let tc = ToolCallSpec {
                    name: "set_cells".into(),
                    arguments: json!({
                        "sheet": host.wb.sheet(0).name,
                        "edits": [
                            {"cell": "A2", "value": "SHOULD_NOT_WRITE"},
                            {"cell": "A1", "value": "LOCK_CONFLICT"}
                        ]
                    }),
                };
                assert!(host.apply_ai_write_tool_for_test(&tc, false).is_err());
            }
            EquivEntry::AiSandboxWbSetCells => {
                let mut bridge = WorkbookBridge::from_app(&host, &[], None).unwrap();
                let resp = bridge.handle_call(HostRequest {
                    name: "wb_set_cells".into(),
                    args: vec![json!([
                        {"cell": "A2", "value": "SHOULD_NOT_WRITE"},
                        {"cell": "A1", "value": "LOCK_CONFLICT"}
                    ])],
                    kwargs: Default::default(),
                });
                assert!(matches!(resp, HostResponse::Ok { .. }));
                assert!(bridge.into_patch().commit_to_app(&mut host).is_err());
            }
            EquivEntry::FindReplaceAll => {
                host.find.find = "TARGET_VAL".into();
                host.find.replace = "LOCK_CONFLICT".into();
                host.replace_all();
                wait_find_scan(&mut host);
            }
            EquivEntry::TrimSelectedCells => {
                host.sel = (0, 0);
                host.sel_end = (0, 4);
                host.trim_selected_cells();
            }
            _ => unreachable!(),
        }

        sync_outbox_quiet(&mut host, &mut guest);
        assert_equiv_grids(
            &format!("collab lock {} host zero residue", entry.name()),
            &capture_equiv_grid(&host.wb, 0, 3, 5),
            &s0_host,
            true,
            true,
        );
        assert_equiv_grids(
            &format!("collab lock {} guest zero residue", entry.name()),
            &capture_equiv_grid(&guest.wb, 0, 3, 5),
            &s0_guest,
            false,
            true,
        );
        assert_eq!(host.undo.depth(), undo_before, "{}: undo must stay untouched", entry.name());
        assert!(!host.wb.dirty, "{}: dirty must stay false", entry.name());
        assert_eq!(host.doc_gen, gen_before, "{}: doc_gen must stay untouched", entry.name());
        assert!(host.doc.collab.outbox.is_empty(), "{}: outbox must stay empty", entry.name());
    }
}

// ============================================================================
// 3. 算法阈值 `T-1 / T / T+1` 边界等价矩阵（直接引用生产常量）
// ============================================================================

#[test]
fn m55_threshold_async_replace_t_minus_1_t_t_plus_1() {
    let env = TestEnv::new("m55-thresh-async-replace");

    for count in [
        ASYNC_REPLACE_THRESHOLD - 1,
        ASYNC_REPLACE_THRESHOLD,
        ASYNC_REPLACE_THRESHOLD + 1,
    ] {
        let rich_runs = vec![
            RichRun::plain("OLD_"),
            RichRun {
                bold: true,
                ..RichRun::plain("TAG")
            },
        ];
        let (mut host, mut guest) = collab_pair_with_wb(&env, |wb| {
            let sh = &mut wb.sheets[0];
            for r in 0..count as u32 {
                sh.set(r, 0, text("OLD_TAG"));
            }
            sh.rich.insert((0, 0), rich_runs.clone());
        });
        host.wb.sheets[0].rich_dirty = false;
        let rev_before = host.wb.sheet(0).display_style_revision();

        host.find.find = "OLD_TAG".into();
        host.find.replace = "NEW_TAG".into();
        host.replace_all();

        // 验证精确切换点：< ASYNC_REPLACE_THRESHOLD 同步完成，>= ASYNC_REPLACE_THRESHOLD 走异步后台扫描
        if count < ASYNC_REPLACE_THRESHOLD {
            assert!(
                host.find_jobs.find_scan.is_none(),
                "T-1 ({count}) 必须走同步替换路径"
            );
        } else {
            assert!(
                host.find_jobs.find_scan.is_some(),
                "T/T+1 ({count}) 必须走异步替换路径"
            );
            wait_find_scan(&mut host);
        }

        // S1：本端值、input_state 与富文本剥离/脏标记/显示修订号在 T-1/T/T+1 三点严格等价
        assert!(
            host.wb.sheet(0).rich.get(&(0, 0)).is_none(),
            "count={count}: stale rich runs at A1 must be removed"
        );
        assert!(
            host.wb.sheet(0).rich_dirty,
            "count={count}: removing rich runs must set rich_dirty=true for XLSX delta save parity"
        );
        assert!(
            host.wb.sheet(0).display_style_revision() > rev_before,
            "count={count}: removing rich runs must bump display_style_revision"
        );
        for r in [0u32, (count / 2) as u32, (count - 1) as u32] {
            let st = host.wb.sheet(0).input_state(r, 0);
            assert_eq!(st.origin, InputOrigin::Literal, "count={count} row={r}");
            assert_eq!(
                st.input.as_deref(),
                Some(&text("NEW_TAG")),
                "count={count} row={r}"
            );
        }
        assert_eq!(host.wb.sheet(0).len(), count);

        // TCP Guest 收敛
        drain_outbox_and_sync(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value((count - 1) as u32, 0) == Value::Text("NEW_TAG".into())
                && g.wb.sheet(0).value(0, 0) == Value::Text("NEW_TAG".into())
        });
        for r in 0..count as u32 {
            assert_eq!(
                guest.wb.sheet(0).value(r, 0),
                Value::Text("NEW_TAG".into()),
                "count={count} guest row {r}"
            );
        }

        // Undo -> S2 ≡ S0（含富文本 runs 完整恢复）
        assert!(host.apply_undo(false), "count={count} undo failed: {}", host.status);
        assert_eq!(
            host.wb.sheet(0).rich.get(&(0, 0)),
            Some(&rich_runs),
            "count={count}: undo must restore rich runs at A1"
        );
        for r in 0..count as u32 {
            assert_eq!(
                host.wb.sheet(0).value(r, 0),
                Value::Text("OLD_TAG".into()),
                "count={count} S2 row {r}"
            );
        }
        drain_outbox_and_sync(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value((count - 1) as u32, 0) == Value::Text("OLD_TAG".into())
                && g.wb.sheet(0).value(0, 0) == Value::Text("OLD_TAG".into())
        });

        // Redo -> S3 ≡ S1（含富文本 runs 再次剥离）
        assert!(host.apply_undo(true), "count={count} redo failed: {}", host.status);
        assert!(
            host.wb.sheet(0).rich.get(&(0, 0)).is_none(),
            "count={count}: redo must strip rich runs at A1 again"
        );
        for r in 0..count as u32 {
            assert_eq!(
                host.wb.sheet(0).value(r, 0),
                Value::Text("NEW_TAG".into()),
                "count={count} S3 row {r}"
            );
        }
        drain_outbox_and_sync(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value((count - 1) as u32, 0) == Value::Text("NEW_TAG".into())
        });
    }
}

#[test]
fn m55_threshold_collab_outbox_frame_budget_t_minus_1_t_t_plus_1() {
    let env = TestEnv::new("m55-thresh-outbox-budget");

    for count in [
        COLLAB_OUTBOX_FRAME_BUDGET - 1,
        COLLAB_OUTBOX_FRAME_BUDGET,
        COLLAB_OUTBOX_FRAME_BUDGET + 1,
    ] {
        let (mut host, mut guest) = collab_pair_with_wb(&env, |_| {});
        let writes: Vec<CellWrite> = (0..count as u32)
            .map(|r| CellWrite::cell(r, 2, text("BATCH_V1")))
            .collect();
        host.doc.collab.outbox.clear_dispatched_log();
        host.execute_cell_batch_edit(
            CellBatchIntent::new(0, writes),
            "大批量提交",
            (0, 0, 2),
        )
        .expect("batch edit must succeed");

        if count <= COLLAB_OUTBOX_FRAME_BUDGET {
            assert!(
                host.doc.collab.outbox.is_empty(),
                "count={count} <= budget 应在首帧完全排空"
            );
        } else {
            assert_eq!(
                host.doc.collab.outbox.pending_ops(),
                1,
                "T+1 ({count}) 首帧后应精确残留 1 条尾操作"
            );
            // 在第 2 帧排空前，对最后一行 `(count-1, 2)` 立即通过手工编辑覆盖为 `"50%"`
            // （同时产生自动百分比格式 `style_update` + 单元格值更新），
            // 验证单元格与样式均严格排队在 T+1 残余尾片之后，绝不越队直发或被前序尾片倒挂覆写！
            let tail_row = (count - 1) as u32;
            host.sel = (tail_row, 2);
            host.sel_end = (tail_row, 2);
            host.begin_edit(Some("50%".into()));
            host.commit_edit(None);
            assert_eq!(
                host.doc.collab.outbox.pending_ops(),
                3,
                "带自动样式的 commit_edit 必须把样式分片与单元格操作双双排在 T+1 残余尾片之后（1 + 1 style + 1 cell = 3）"
            );
            // 排空 Frame 2 前泵动网络：Guest 不得越队提前收到 `"0%"` 样式
            for _ in 0..5 {
                host.poll_net();
                guest.poll_net();
                std::thread::sleep(Duration::from_millis(2));
            }
            let guest_sid_before_drain = guest.wb.sheet(0).style_of(tail_row, 2);
            assert!(
                !guest.wb.styles.get(guest_sid_before_drain).format.contains('%'),
                "CollabOutbox 仍有待排空分片时，commit_edit 样式严禁越队直发到 Guest"
            );
        }

        let expected_tail = if count > COLLAB_OUTBOX_FRAME_BUDGET {
            Value::Number(0.5)
        } else {
            Value::Text("BATCH_V1".into())
        };
        drain_outbox_and_sync(&mut host, &mut guest, |_, g| {
            let tail_ok = g.wb.sheet(0).value((count - 1) as u32, 2) == expected_tail;
            let style_ok = count <= COLLAB_OUTBOX_FRAME_BUDGET
                || g.wb
                    .styles
                    .get(g.wb.sheet(0).style_of((count - 1) as u32, 2))
                    .format
                    .contains('%');
            tail_ok
                && style_ok
                && g.wb.sheet(0).value(0, 2) == Value::Text("BATCH_V1".into())
        });

        // 核验全部发往传输层的单元格操作满足严格单调递减/递增：commit_seq 非降且 Lamport ts 严格递增
        let log = host.doc.collab.outbox.dispatched_cell_log();
        let expected_log_len = if count > COLLAB_OUTBOX_FRAME_BUDGET {
            count + 1
        } else {
            count
        };
        assert_eq!(log.len(), expected_log_len, "count={count} dispatched log len");
        assert!(
            log.windows(2).all(|w| w[0].0 <= w[1].0 && w[0].4 < w[1].4),
            "count={count}: 必须严格满足 提交序(commit_seq) ≡ CRDT 序(ts) ≡ 发送序"
        );
        assert_eq!(guest.wb.sheet(0).value((count - 1) as u32, 2), expected_tail);
        assert_eq!(guest.wb.sheet(0).value(0, 2), Value::Text("BATCH_V1".into()));
        assert_eq!(
            guest.wb.sheet(0).value((count / 2) as u32, 2),
            Value::Text("BATCH_V1".into())
        );
    }
}

#[test]
fn m55_threshold_cow_batch_history_t_minus_1_t_t_plus_1() {
    let env = TestEnv::new("m55-thresh-cow-batch");
    let ctx = egui::Context::default();

    // Part A：大范围粘贴跨越 COW_BATCH_THRESHOLD (16,384) —— T-1 / T / T+1 在 S1、S2(含溢出尾格恢复)、S3 与 XLSX 往返严格等价
    for count in [
        COW_BATCH_THRESHOLD - 1,
        COW_BATCH_THRESHOLD,
        COW_BATCH_THRESHOLD + 1,
    ] {
        crate::clear_test_clipboard();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mut tail_style = app.wb.styles.get(0).clone();
        tail_style.fill = Some([250, 240, 200]);
        let tail_sid = app.wb.styles.intern(tail_style);

        {
            let sh = &mut app.wb.sheets[0];
            sh.set(0, 0, text("PASTE_SRC"));
            // 在目标区域内放置动态数组锚点与带显式样式的派生溢出尾格
            sh.set(0, 2, formula("=SEQUENCE(3)"));
            sh.set_style(1, 2, tail_sid);
            sh.set(5, 2, text("ORIG_CELL"));
        }
        sheetcore::formula::recalc_all(&mut app.wb);
        assert_eq!(app.wb.sheet(0).input_state(1, 2).origin, InputOrigin::SpillTail);
        let s0_head = capture_equiv_grid(&app.wb, 0, 8, 3);

        // 复制 A1 并平铺粘贴到 C1:C{count}（其中 count = T-1 / T / T+1，跨越 COW_BATCH_THRESHOLD）
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.clip_copy(false, &ctx);
        app.sel = (0, 2);
        app.sel_end = ((count - 1) as u32, 2);
        app.clip_paste(true, app.clipboard.clip_stamp.clone());

        // S1：全部 count 行均为 PASTE_SRC
        for r in [0u32, 1, 2, 5, (count - 1) as u32] {
            assert_eq!(
                app.wb.sheet(0).value(r, 2),
                Value::Text("PASTE_SRC".into()),
                "paste count={count} row={r}"
            );
            assert_eq!(app.wb.sheet(0).input_state(r, 2).origin, InputOrigin::Literal);
        }
        let s1_head = capture_equiv_grid(&app.wb, 0, 8, 3);

        // Undo -> S2 ≡ S0（动态数组锚点、溢出尾格归属与尾格显式样式均完整恢复）
        assert!(app.apply_undo(false), "paste count={count} undo failed: {}", app.status);
        let s2_head = capture_equiv_grid(&app.wb, 0, 8, 3);
        assert_equiv_grids(&format!("cow paste count={count} S2 vs S0"), &s2_head, &s0_head, true, true);
        assert_eq!(app.wb.sheet(0).value((count - 1) as u32, 2), Value::Empty);

        // Redo -> S3 ≡ S1 + XLSX 往返
        assert!(app.apply_undo(true), "paste count={count} redo failed: {}", app.status);
        let s3_head = capture_equiv_grid(&app.wb, 0, 8, 3);
        assert_equiv_grids(&format!("cow paste count={count} S3 vs S1"), &s3_head, &s1_head, true, true);
        assert_eq!(
            app.wb.sheet(0).value((count - 1) as u32, 2),
            Value::Text("PASTE_SRC".into())
        );
        let xlsx = env.root().join(format!("m55-cow-paste-{count}.xlsx"));
        sheetcore::xlsx::save(&xlsx, &app.wb).expect("save cow paste xlsx");
        let mut reopened = sheetcore::xlsx::load(&xlsx).expect("reopen cow paste xlsx");
        sheetcore::formula::recalc_all(&mut reopened);
        assert_eq!(
            reopened.sheet(0).value((count - 1) as u32, 2),
            Value::Text("PASTE_SRC".into()),
            "cow paste count={count} xlsx last row"
        );
        assert_eq!(reopened.sheet(0).input_state(1, 2).origin, InputOrigin::Literal);
    }

    // Part B：异步替换跨越 COW_BATCH_THRESHOLD (16,384) + 并发同值常量覆写溢出尾格保留等价性
    for count in [
        COW_BATCH_THRESHOLD - 1,
        COW_BATCH_THRESHOLD,
        COW_BATCH_THRESHOLD + 1,
    ] {
        let mut app = SheetApp::new_with_context(&ctx, None);
        let two = num(2.0);
        {
            let sh = &mut app.wb.sheets[0];
            // A1 放动态数组 =SEQUENCE(3)（A2 为派生尾格值 2）
            sh.set(0, 0, formula("=SEQUENCE(3)"));
            for r in 0..count as u32 {
                sh.set(r, 1, two.clone());
            }
        }
        sheetcore::formula::recalc_all_force(&mut app.wb);
        assert_eq!(app.wb.sheet(0).input_state(1, 0).origin, InputOrigin::SpillTail);
        app.find.find = "2".into();
        app.find.replace = "77".into();
        app.replace_all();
        // 等待后台扫描线程启动后，在提交前并发写入与尾格同值的字面量 `2` 到 A2 (1, 0)
        let deadline = Instant::now() + Duration::from_secs(15);
        while app.find_jobs.find_scan.as_ref().is_some_and(|s| !s.is_worker_started()) {
            app.poll_find_scan();
            std::thread::yield_now();
            assert!(Instant::now() < deadline);
        }
        app.wb.sheets[0].set(1, 0, two.clone());
        wait_find_scan(&mut app);

        assert_eq!(
            app.wb.sheet(0).input_state(1, 0).origin,
            InputOrigin::Literal,
            "replace count={count}: concurrent same-value literal at A2 must survive commit"
        );
        assert_eq!(app.wb.sheet(0).authored_input(1, 0).as_deref(), Some(&two));
        assert_eq!(
            app.wb.sheet(0).value((count - 1) as u32, 1),
            Value::Number(77.0),
            "replace count={count} last row"
        );

        // Undo -> S2：其余 B1:B{count} 全部恢复为 2，并发同值常量 A2 (1, 0) 绝不被误撤回！
        assert!(app.apply_undo(false), "replace count={count} undo failed");
        assert_eq!(
            app.wb.sheet(0).input_state(1, 0).origin,
            InputOrigin::Literal,
            "replace count={count}: concurrent same-value literal at A2 must survive undo"
        );
        assert_eq!(app.wb.sheet(0).authored_input(1, 0).as_deref(), Some(&two));
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(2.0));
        assert_eq!(app.wb.sheet(0).value((count - 1) as u32, 1), Value::Number(2.0));

        // Redo -> S3：B 列恢复为 77，并发同值常量 A2 仍保留！
        assert!(app.apply_undo(true), "replace count={count} redo failed");
        assert_eq!(app.wb.sheet(0).input_state(1, 0).origin, InputOrigin::Literal);
        assert_eq!(app.wb.sheet(0).authored_input(1, 0).as_deref(), Some(&two));
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(77.0));
        assert_eq!(app.wb.sheet(0).value((count - 1) as u32, 1), Value::Number(77.0));
    }
}

#[test]
fn m55_threshold_sync_async_recalc_and_style_chunk_t_minus_1_t_t_plus_1() {
    let env = TestEnv::new("m55-thresh-recalc-style");
    let ctx = egui::Context::default();

    // ------------------------------------------------------------------------
    // Part A：同步/后台静默重算切换阈值 SYNC_RECALC_CELL_THRESHOLD (2,000)
    // ------------------------------------------------------------------------
    for total_cells in [
        SYNC_RECALC_CELL_THRESHOLD - 1,
        SYNC_RECALC_CELL_THRESHOLD,
        SYNC_RECALC_CELL_THRESHOLD + 1,
    ] {
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = &mut app.wb.sheets[0];
            // A1:A10 放 1..=10；B1 放 =SUM(A1:A10) (=55)；C1 放 =SEQUENCE(3)（共 3 格含溢出）
            for r in 0..10u32 {
                sh.set(r, 0, num((r + 1) as f64));
            }
            sh.set(0, 1, formula("=SUM(A1:A10)"));
            sh.set(0, 2, formula("=SEQUENCE(3)"));
            // 其余在 D 列填充常量使 sh.len() 精确等于 total_cells（注意 SEQUENCE 初始未求值前占 1 格）
            let cur_len = sh.len();
            let filler = total_cells.saturating_sub(cur_len);
            for r in 0..filler as u32 {
                sh.set(r, 3, num(1.0));
            }
            assert_eq!(sh.len(), total_cells, "fixture cell count must hit exact boundary");
        }

        app.recalc_all_and_deps_adaptive();
        if total_cells <= SYNC_RECALC_CELL_THRESHOLD {
            assert!(
                app.doc.calc.deps_built && app.doc.calc.bg_recalc_rx.is_none(),
                "total_cells={total_cells} <= threshold 应同步完成重算"
            );
        } else {
            assert!(
                !app.doc.calc.deps_built || app.doc.calc.bg_recalc_rx.is_some() || app.tasks.needs_full,
                "total_cells={total_cells} > threshold 应切入后台静默重算路径"
            );
            let start = Instant::now();
            while !app.doc.calc.deps_built || app.doc.calc.bg_recalc_rx.is_some() || app.tasks.needs_full {
                app.start_silent_recalc(&ctx);
                app.poll_silent_recalc();
                assert!(
                    start.elapsed() < Duration::from_secs(15),
                    "background silent recalc timed out at T+1"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
        }

        // 三点最终求值结果、动态数组归属与 XLSX 往返严格等价
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(55.0));
        assert_eq!(app.wb.sheet(0).input_state(1, 2).origin, InputOrigin::SpillTail);
        assert_eq!(app.wb.sheet(0).value(1, 2), Value::Number(2.0));
        assert_eq!(app.wb.sheet(0).value(2, 2), Value::Number(3.0));

        // 再通过统一事务改写 A1=100 -> SUM 变为 154，验证 Undo/Redo 与 XLSX 保存重开
        app.execute_cell_batch_edit(
            CellBatchIntent::new(0, vec![CellWrite::cell(0, 0, num(100.0))]),
            "边界重算编辑",
            (0, 0, 0),
        )
        .unwrap();
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(154.0));
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(55.0));
        assert!(app.apply_undo(true));
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(154.0));

        let xlsx = env.root().join(format!("m55-recalc-{total_cells}.xlsx"));
        sheetcore::xlsx::save(&xlsx, &app.wb).expect("save recalc boundary xlsx");
        let mut reopened = sheetcore::xlsx::load(&xlsx).expect("load recalc boundary xlsx");
        sheetcore::formula::recalc_all(&mut reopened);
        assert_eq!(reopened.sheet(0).value(0, 1), Value::Number(154.0));
        assert_eq!(reopened.sheet(0).input_state(1, 2).origin, InputOrigin::SpillTail);
        assert_eq!(reopened.sheet(0).value(2, 2), Value::Number(3.0));
    }

    // ------------------------------------------------------------------------
    // Part B：样式调色板分块阈值 STYLE_PALETTE_CHUNK_ITEMS (4,096) 双端收敛等价
    // ------------------------------------------------------------------------
    for count in [
        STYLE_PALETTE_CHUNK_ITEMS - 1,
        STYLE_PALETTE_CHUNK_ITEMS,
        STYLE_PALETTE_CHUNK_ITEMS + 1,
    ] {
        let (mut host, mut guest) = collab_pair_with_wb(&env, |_| {});
        let mut accent = host.wb.styles.get(0).clone();
        accent.bold = true;
        accent.fill = Some([220, 240, 220]);
        let accent_sid = host.wb.styles.intern(accent.clone());

        let writes: Vec<CellWrite> = (0..count as u32)
            .map(|r| CellWrite::style(r, 1, accent_sid))
            .collect();
        host.execute_cell_batch_edit(
            CellBatchIntent::new(0, writes),
            "批量样式分块",
            (0, 0, 1),
        )
        .expect("style chunk batch must succeed");

        drain_outbox_and_sync(&mut host, &mut guest, |_, g| {
            let last_sid = g.wb.sheet(0).style_of((count - 1) as u32, 1);
            let first_sid = g.wb.sheet(0).style_of(0, 1);
            g.wb.styles.get(last_sid) == &accent && g.wb.styles.get(first_sid) == &accent
        });
        for r in [0u32, (count / 2) as u32, (count - 1) as u32] {
            let gsid = guest.wb.sheet(0).style_of(r, 1);
            assert_eq!(guest.wb.styles.get(gsid), &accent, "style chunk count={count} row={r}");
            assert!(
                guest.wb.sheet(0).explicit_style_of(r, 1).is_some(),
                "style chunk count={count} row={r} explicit style"
            );
        }

        // Undo -> S2 ≡ S0 且双端收敛
        assert!(host.apply_undo(false), "style chunk count={count} undo failed");
        drain_outbox_and_sync(&mut host, &mut guest, |_, g| {
            let last_sid = g.wb.sheet(0).style_of((count - 1) as u32, 1);
            !g.wb.styles.get(last_sid).bold && !g.wb.styles.get(g.wb.sheet(0).style_of(0, 1)).bold
        });
        // Redo -> S3 ≡ S1 且双端收敛
        assert!(host.apply_undo(true), "style chunk count={count} redo failed");
        drain_outbox_and_sync(&mut host, &mut guest, |_, g| {
            let last_sid = g.wb.sheet(0).style_of((count - 1) as u32, 1);
            g.wb.styles.get(last_sid) == &accent
        });
    }
}
