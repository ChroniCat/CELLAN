//! M6.4 用户编辑行为契约。新增同类选区命令时，在 CASES 注册真实入口、一个会变化的
//! 输入、预期值和可选的目标数字格式，即可复用历史、拒写、文件和 TCP 验收。
//! 特有的跳过规则和参数边界单独列出，预期结果不调用生产实现计算。
use crate::SheetApp;
use crate::collab_outbox::COLLAB_OUTBOX_FRAME_BUDGET;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::recalc_sched::SYNC_RECALC_CELL_THRESHOLD;
use crate::selection_edit::SelectionEdit;
use crate::test_env::TestEnv;
use eframe::egui;
use sheetcore::model::CellRef;
use sheetcore::protection::SheetProtection;
use sheetcore::richtext::RichRun;
use sheetcore::sync::STYLE_PALETTE_CHUNK_ITEMS;
use sheetcore::undo::COW_BATCH_THRESHOLD;
use sheetcore::{Cell, InputOrigin, Value, Workbook};
use std::time::{Duration, Instant};

struct EditContract {
    name: &'static str,
    run: fn(&mut SheetApp) -> bool,
    before: fn() -> Value,
    after: fn() -> Value,
    format: Option<&'static str>,
}

const CASES: &[EditContract] = &[
    EditContract {
        name: "error-whitespace",
        run: SheetApp::trim_selected_error_whitespace,
        before: || Value::text("　华 东  "),
        after: || Value::text("华 东"),
        format: None,
    },
    EditContract {
        name: "upper",
        run: |app| app.apply_selection_edit(SelectionEdit::Uppercase),
        before: || Value::text("  aBc 账目  "),
        after: || Value::text("  ABC 账目  "),
        format: None,
    },
    EditContract {
        name: "lower",
        run: |app| app.apply_selection_edit(SelectionEdit::Lowercase),
        before: || Value::text("  aBc 账目  "),
        after: || Value::text("  abc 账目  "),
        format: None,
    },
    EditContract {
        name: "text-batch",
        run: crate::wps_data_tools::text_batch_tests::keep_chinese,
        before: || Value::text("  aBc 账目  "),
        after: || Value::text("账目"),
        format: None,
    },
    EditContract {
        name: "multiply",
        run: |app| app.apply_selection_edit(SelectionEdit::Multiply(2.0)),
        before: || Value::Number(-12.5),
        after: || Value::Number(-25.0),
        format: None,
    },
    EditContract {
        name: "divide",
        run: |app| app.apply_selection_edit(SelectionEdit::Divide(2.0)),
        before: || Value::Number(-12.5),
        after: || Value::Number(-6.25),
        format: None,
    },
    EditContract {
        name: "format",
        run: |app| {
            app.apply_selection_edit(SelectionEdit::NumberFormat {
                decimals: 2,
                thousands: true,
            })
        },
        before: || Value::Number(-1234.5678),
        after: || Value::Number(-1234.5678),
        format: Some("#,##0.00"),
    },
];

fn literal(value: Value) -> Cell {
    Cell {
        value,
        formula: None,
    }
}

fn formula(text: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(text.into()),
    }
}

fn app() -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.has_open_workbook = true;
    app
}

const TARGETS: [(u32, u32); 4] = [(1, 1), (2, 1), (3, 1), (1, 3)];
const GAP: (u32, u32) = (1, 2);

fn select(app: &mut SheetApp) {
    app.sel = (1, 1);
    app.sel_end = (2, 1);
    // B3 被两个区域覆盖，D2 是分离选区。C2 与目标同类型，不能被矩形包围盒误写。
    app.doc.view.extra_sel = vec![(2, 1, 3, 1), (1, 3, 1, 3)];
}

fn seed(case: &EditContract, wb: &mut Workbook) {
    let mut accent = wb.styles.get(0).clone();
    accent.bold = true;
    accent.italic = true;
    accent.locked = false;
    let sid = wb.styles.intern(accent);
    let sh = wb.sheet_mut(0);
    for (r, c) in TARGETS.into_iter().chain([GAP]) {
        sh.set(r, c, literal((case.before)()));
        sh.set_style(r, c, sid);
    }
}

fn fixture(case: &EditContract) -> Box<SheetApp> {
    let mut app = app();
    seed(case, &mut app.wb);
    select(&mut app);
    app.wb.dirty = false;
    app
}

fn check_grid(case: &EditContract, wb: &Workbook, edited: bool) {
    let sh = wb.sheet(0);
    for (r, c) in TARGETS.into_iter().chain([GAP]) {
        let changed = edited && (r, c) != GAP;
        let value = if changed {
            (case.after)()
        } else {
            (case.before)()
        };
        assert_eq!(
            sh.authored_input(r, c).as_deref(),
            Some(&literal(value)),
            "{} ({r},{c})",
            case.name
        );
        let style = wb.styles.get(sh.style_of(r, c));
        assert!(
            style.bold && style.italic && !style.locked,
            "{} ({r},{c}): {style:?}",
            case.name
        );
        let expected = if changed { case.format } else { None };
        if let Some(format) = expected {
            assert_eq!(style.format, format, "{} ({r},{c})", case.name);
        } else {
            assert!(
                style.format.is_empty() || style.format.eq_ignore_ascii_case("General"),
                "{} ({r},{c}): {style:?}",
                case.name
            );
        }
    }
}

// 包含运行时水位和撤销/重做栈顶，避免“命令返回失败，但切掉了重做分支”这样的假通过。
fn assert_unchanged(app: &mut SheetApp, run: impl FnOnce(&mut SheetApp) -> bool, accepted: bool) {
    let before = app.wb.clone();
    let history = (
        app.undo.depth(),
        app.undo.top_undo_id(),
        app.undo.top_redo_id(),
    );
    let generation = app.doc_gen;
    let delivery = |a: &SheetApp| {
        let collab = &a.doc.collab;
        (
            collab.peer.as_ref().map(|p| p.clock),
            collab.outbox.pending_ops(),
            collab.outbox.dispatched_cell_log().len(),
        )
    };
    let sent = delivery(app);
    assert_eq!(run(app), accepted, "{}", app.status);
    assert_eq!(
        history,
        (
            app.undo.depth(),
            app.undo.top_undo_id(),
            app.undo.top_redo_id()
        )
    );
    assert_eq!((app.doc_gen, app.wb.dirty), (generation, before.dirty));
    assert_eq!(delivery(app), sent);
    assert_eq!(
        app.wb.styles.len(),
        before.styles.len(),
        "拒写或无变化不应留下临时样式"
    );
    let (old, new) = (before.sheet(0), app.wb.sheet(0));
    assert_eq!(new.cell_revision(), old.cell_revision());
    assert_eq!(new.display_style_revision(), old.display_style_revision());
    assert_eq!(new.arrays, old.arrays);
    assert_eq!(new.rich, old.rich);
    for (pos, _) in old.iter() {
        let (r, c) = (pos.row, pos.col);
        assert_eq!(new.input_state(r, c), old.input_state(r, c));
        assert_eq!(new.value(r, c), old.value(r, c));
        assert_eq!(new.explicit_style_of(r, c), old.explicit_style_of(r, c));
    }
}

#[test]
fn whitespace_repair_preserves_ids_and_only_cleans_eligible_cells() {
    use crate::small_dialogs::review_security::ReviewSecurityHost;
    let env = TestEnv::new("whitespace-repair-selection");
    let mut app = app();
    let sh = app.wb.sheet_mut(0);
    for (row, text) in [" 00123", "　 ", " =1+1", "  ignored ", "  rich ", "  华东  ", "   "]
        .into_iter()
        .enumerate()
    {
        sh.set(row as u32, 0, literal(Value::text(text)));
    }
    sh.ignored_errors.insert((3, 0));
    sh.rich.insert((4, 0), vec![RichRun { bold: true, ..RichRun::plain("  rich ") }]);
    sh.rich.insert(
        (5, 0),
        vec![
            RichRun::plain("  "),
            RichRun { bold: true, ..RichRun::plain("华") },
            RichRun { color: Some([200, 20, 20]), ..RichRun::plain("东  ") },
        ],
    );
    sh.rich.insert((6, 0), vec![RichRun { italic: true, ..RichRun::plain("   ") }]);
    // Formula cells referencing trimmed rich/plain cells must recalculate cleanly.
    sh.set(4, 1, formula("=LEN(A5)"));
    sh.set(5, 1, formula("=IF(A6=\"华东\",\"OK\",\"NO\")"));
    app.recalc_all_and_deps_adaptive();
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::Number(7.0));
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::text("NO"));

    app.sel = (0, 0);
    app.sel_end = (6, 0);
    app.interaction.nav_rect = Some((0, 0, 6, 0));
    app.doc.view.extra_sel = vec![(1, 0, 6, 0)];
    app.focus_error_cell(0, 0);
    assert_eq!(app.sel_rects(), vec![(0, 0, 0, 0)]);
    assert!(app.trim_error_whitespace());
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("00123"));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::text("　 "));
    app.sel_end = (6, 0);
    assert!(app.trim_error_whitespace());
    let verify = |wb: &Workbook| {
        let sh = wb.sheet(0);
        assert_eq!(sh.value(0, 0), Value::text("00123"));
        assert!(sh.value(1, 0).is_empty());
        assert_eq!(sh.value(2, 0), Value::text("=1+1"));
        assert!(sh.formula_of(2, 0).is_none());
        assert_eq!(sh.value(3, 0), Value::text("  ignored "));
        assert_eq!(sh.value(4, 0), Value::text("rich"));
        assert_eq!(sh.rich[&(4, 0)].len(), 1);
        assert_eq!(sh.rich[&(4, 0)][0].text, "rich");
        assert!(sh.rich[&(4, 0)][0].bold);
        assert_eq!(sh.value(5, 0), Value::text("华东"));
        assert_eq!(sh.rich[&(5, 0)].len(), 2);
        assert_eq!(sh.rich[&(5, 0)][0].text, "华");
        assert!(sh.rich[&(5, 0)][0].bold);
        assert_eq!(sh.rich[&(5, 0)][1].text, "东");
        assert_eq!(sh.rich[&(5, 0)][1].color, Some([200, 20, 20]));
        assert!(sh.value(6, 0).is_empty());
        assert!(!sh.rich.contains_key(&(6, 0)));
        assert_eq!(sh.value(4, 1), Value::Number(4.0));
        assert_eq!(sh.value(5, 1), Value::text("OK"));
    };
    verify(&app.wb);
    let path = env.path("cleaned.xlsx");
    sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
    verify(&sheetcore::xlsx::load(&path).unwrap());
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::text("　 "));
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::text(" =1+1"));
    assert_eq!(app.wb.sheet(0).value(4, 0), Value::text("  rich "));
    assert_eq!(app.wb.sheet(0).rich[&(4, 0)][0].text, "  rich ");
    assert!(app.wb.sheet(0).rich[&(4, 0)][0].bold);
    assert_eq!(app.wb.sheet(0).value(5, 0), Value::text("  华东  "));
    assert_eq!(app.wb.sheet(0).rich[&(5, 0)].len(), 3);
    assert_eq!(app.wb.sheet(0).value(6, 0), Value::text("   "));
    assert!(app.wb.sheet(0).rich[&(6, 0)][0].italic);
    assert_eq!(app.wb.sheet(0).value(4, 1), Value::Number(7.0));
    assert_eq!(app.wb.sheet(0).value(5, 1), Value::text("NO"));
    assert!(app.apply_undo(true));
    verify(&app.wb);
}

#[test]
fn whitespace_repair_rich_text_and_biff_source_with_formulas_and_tcp_collab() {
    let env = TestEnv::new("whitespace-repair-rich-tcp");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, literal(Value::text("  华东  ")));
        sh.rich.insert(
            (0, 0),
            vec![
                RichRun::plain("  "),
                RichRun { bold: true, ..RichRun::plain("华") },
                RichRun { color: Some([20, 110, 220]), ..RichRun::plain("东  ") },
            ],
        );
        sh.set(1, 0, literal(Value::text(" 00123 ")));
        sh.set(2, 0, literal(Value::text("  忽略  ")));
        sh.ignored_errors.insert((2, 0));
        sh.set(0, 1, formula("=LEN(A1)"));
        sh.set(1, 1, formula("=IF(A1=\"华东\",100,0)"));
        sheetcore::formula::recalc_all(wb);
    });

    host.sel = (0, 0);
    host.sel_end = (2, 0);

    // 1) Guest cell lock rejects the rich+plain trim atomically with zero mutation.
    let locked = |h: &SheetApp| {
        h.lock_holder_on(0, 0, 0).is_some()
            || h.net
                .as_ref()
                .and_then(|n| n.host_lock_conflict_cells(0, &[(0, 0)]))
                .is_some()
    };
    guest.net.as_ref().unwrap().request_lock(0, 0, 0, "Guest");
    until(&mut host, &mut guest, |h, _| locked(h));
    assert_unchanged(&mut host, SheetApp::trim_selected_error_whitespace, false);
    guest.net.as_ref().unwrap().release_lock(0, 0, 0);
    until(&mut host, &mut guest, |h, _| !locked(h));

    // 2) Trim commits over RoomTxPatch::ConditionalPaste and converges on both peers.
    let is_trimmed = |wb: &Workbook| {
        let sh = wb.sheet(0);
        sh.value(0, 0) == Value::text("华东")
            && sh.rich.get(&(0, 0)).is_some_and(|r| {
                r.len() == 2
                    && r[0].text == "华"
                    && r[0].bold
                    && r[1].text == "东"
                    && r[1].color == Some([20, 110, 220])
            })
            && sh.value(1, 0) == Value::text("00123")
            && sh.value(2, 0) == Value::text("  忽略  ")
            && sh.value(0, 1) == Value::Number(2.0)
            && sh.value(1, 1) == Value::Number(100.0)
    };
    let is_original = |wb: &Workbook| {
        let sh = wb.sheet(0);
        sh.value(0, 0) == Value::text("  华东  ")
            && sh.rich.get(&(0, 0)).is_some_and(|r| r.len() == 3 && r[1].bold)
            && sh.value(1, 0) == Value::text(" 00123 ")
            && sh.value(2, 0) == Value::text("  忽略  ")
            && sh.value(0, 1) == Value::Number(6.0)
            && sh.value(1, 1) == Value::Number(0.0)
    };
    assert!(host.trim_selected_error_whitespace(), "{}", host.status);
    until(&mut host, &mut guest, |h, g| is_trimmed(&h.wb) && is_trimmed(&g.wb));

    // 3) Undo and Redo replay both text and rich runs identically on host and guest.
    assert!(host.apply_undo(false), "{}", host.status);
    until(&mut host, &mut guest, |h, g| is_original(&h.wb) && is_original(&g.wb));
    assert!(host.apply_undo(true), "{}", host.status);
    until(&mut host, &mut guest, |h, g| is_trimmed(&h.wb) && is_trimmed(&g.wb));
}

#[test]
fn m6_contract_overlap_history_and_noop_preserve_redo() {
    let _env = TestEnv::new("m6-contract-history");
    for case in CASES {
        let mut app = fixture(case);
        let generation = app.doc_gen;
        assert!((case.run)(&mut app), "{}: {}", case.name, app.status);
        check_grid(case, &app.wb, true);
        assert!(app.wb.dirty);
        assert_eq!(app.doc_gen, generation.wrapping_add(1));
        assert_eq!(app.undo.depth(), (1, 0));
        assert!(app.apply_undo(false), "{}", app.status);
        check_grid(case, &app.wb, false);
        assert_eq!(app.undo.depth(), (0, 1));
        app.sel = (6, 6);
        app.sel_end = app.sel;
        app.doc.view.extra_sel.clear();
        assert_unchanged(&mut app, case.run, true);
        assert!(app.apply_undo(true), "{}", app.status);
        check_grid(case, &app.wb, true);
        select(&mut app);
        // 数值操作的恒等元不改变原值，其余三类命令重复执行均幂等。
        match case.name {
            "multiply" => assert_unchanged(
                &mut app,
                |a| a.apply_selection_edit(SelectionEdit::Multiply(1.0)),
                true,
            ),
            "divide" => assert_unchanged(
                &mut app,
                |a| a.apply_selection_edit(SelectionEdit::Divide(1.0)),
                true,
            ),
            _ => assert_unchanged(&mut app, case.run, true),
        }
    }
}

#[test]
fn m6_contract_protection_distinguishes_contents_from_number_formats() {
    let _env = TestEnv::new("m6-contract-permission");
    for case in CASES {
        let mut app = fixture(case);
        let mut protection = SheetProtection::default();
        // 禁止格式时，全部目标都已解锁也不能更改格式。允许格式时，仍不可写锁定值。
        if case.format.is_none() {
            protection.perms.format_cells = true;
            app.wb.sheet_mut(0).set_style(1, 3, 0);
        }
        app.wb.sheet_mut(0).protection = Some(protection);
        assert_unchanged(&mut app, case.run, false);
        let sid = app.wb.sheet(0).style_of(1, 1);
        let sh = app.wb.sheet_mut(0);
        sh.protection.as_mut().unwrap().perms.format_cells = case.format.is_some();
        if let Some(format) = case.format {
            sh.set_style(1, 3, 0);
            assert!((case.run)(&mut app), "{}", app.status);
            let st = app.wb.styles.get(app.wb.sheet(0).style_of(1, 3));
            assert!(st.locked);
            assert_eq!(st.format, format);
            assert_eq!(app.wb.sheet(0).value(1, 3), (case.before)());
        } else {
            sh.set_style(1, 3, sid);
            assert!((case.run)(&mut app), "{}", app.status);
            check_grid(case, &app.wb, true);
        }
    }
}

#[test]
fn m6_contract_partial_array_and_pivot_content_guards_are_atomic() {
    use sheetcore::pivot_parse::external::ExternalPivot;
    let _env = TestEnv::new("m6-contract-regions");
    for case in CASES {
        for array in [false, true] {
            let mut app = fixture(case);
            // Only D2 intersects the restricted region. B2:B4 must never be half-applied.
            if array {
                let sh = app.wb.sheet_mut(0);
                sh.set(0, 3, formula("=ROW(A1:A2)"));
                sh.arrays.push((CellRef::new(0, 3), (0, 3, 1, 3)));
            } else {
                let id = app.wb.sheet(0).identity;
                app.wb.external_pivots.push(ExternalPivot::stub_for_test(
                    id,
                    "Sales".into(),
                    "xl/pivotTables/pivotTable1.xml".into(),
                    (1, 3, 2, 4),
                ));
            }
            if case.format.is_some() {
                assert!((case.run)(&mut app), "{}", app.status);
                check_grid(case, &app.wb, true);
            } else {
                assert_unchanged(&mut app, case.run, false);
                assert!(
                    app.status.contains(if array { "数组" } else { "透视" }),
                    "{}",
                    app.status
                );
            }
        }
    }
}

#[test]
fn m6_contract_roundtrip_xlsx_and_biff8() {
    let env = TestEnv::new("m6-contract-persistence");
    for case in CASES {
        let mut app = fixture(case);
        assert!((case.run)(&mut app), "{}", app.status);
        assert!(app.apply_undo(false));
        assert!(app.apply_undo(true));
        for extension in ["xlsx", "xls"] {
            let path = env.root().join(format!("{}.{extension}", case.name));
            sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
            let reopened = sheetcore::xlsx::load(&path).unwrap();
            check_grid(case, &reopened, true);
        }
    }
}

#[test]
fn m6_contract_skip_filtered_rows_but_include_manually_hidden_rows() {
    let _env = TestEnv::new("m6-contract-hidden");
    for case in CASES {
        let mut app = fixture(case);
        let sh = app.wb.sheet_mut(0);
        sh.hidden_rows.insert(2);
        sh.hidden_rows_user.insert(3);
        let original = sh.style_of(2, 1);
        assert!((case.run)(&mut app), "{}", app.status);
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(2, 1), (case.before)());
        assert_eq!(sh.style_of(2, 1), original);
        assert_eq!(sh.value(3, 1), (case.after)());
        if let Some(pattern) = case.format {
            assert_eq!(app.wb.styles.get(sh.style_of(3, 1)).format, pattern);
        }
        assert!(app.apply_undo(false));
        check_grid(case, &app.wb, false);
    }
}

#[test]
fn m6_contract_preserves_rich_text_formulas_spill_ownership_and_style_only_tails() {
    let env = TestEnv::new("m6-contract-origins");
    for case in CASES {
        let mut app = app();
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, literal((case.before)()));
        sh.set(0, 1, literal(Value::text("MiXeD")));
        sh.rich.insert(
            (0, 1),
            vec![RichRun {
                bold: true,
                ..RichRun::plain("MiXeD")
            }],
        );
        sh.set(0, 2, formula("=\"MiXeD\""));
        sh.set(0, 3, formula("=6*7"));
        sh.set(0, 4, formula("=SEQUENCE(3)"));
        sh.set(0, 5, formula("=IF(SEQUENCE(3)>0,\"MiXeD\",\"\")"));
        sh.set(0, 6, literal(Value::Bool(true)));
        app.recalc_all_and_deps_adaptive();
        assert_eq!(
            app.wb.sheet(0).input_state(2, 4).origin,
            InputOrigin::SpillTail
        );
        assert_eq!(
            app.wb.sheet(0).input_state(2, 5).origin,
            InputOrigin::SpillTail
        );
        let before = app.wb.clone();
        app.sel = (0, 0);
        app.sel_end = (2, 6);
        assert!((case.run)(&mut app), "{}", app.status);
        let check = |wb: &Workbook, edited: bool| {
            let sh = wb.sheet(0);
            let prev = before.sheet(0);
            assert_eq!(
                sh.value(0, 0),
                if edited {
                    (case.after)()
                } else {
                    (case.before)()
                }
            );
            assert_eq!(sh.rich, prev.rich);
            for r in 0..3 {
                for c in 0..=6 {
                    if (r, c) != (0, 0) {
                        assert_eq!(
                            sh.input_state(r, c),
                            prev.input_state(r, c),
                            "{} ({r},{c})",
                            case.name
                        );
                        assert_eq!(sh.value(r, c), prev.value(r, c));
                    }
                    let mut expected = before.styles.get(prev.style_of(r, c)).clone();
                    if edited
                        && matches!(prev.value(r, c), Value::Number(_))
                        && let Some(pattern) = case.format
                    {
                        expected.format = pattern.into();
                    }
                    assert_eq!(
                        wb.styles.get(sh.style_of(r, c)),
                        &expected,
                        "{} ({r},{c})",
                        case.name
                    );
                }
            }
        };
        check(&app.wb, true);
        assert!(app.apply_undo(false), "{}", app.status);
        check(&app.wb, false);
        assert!(app.apply_undo(true), "{}", app.status);
        check(&app.wb, true);
        if let Some(pattern) = case.format {
            // 动态数组是 XLSX 能力。保存、重开、强制重算后三个数值格仍属于同一公式。
            let file = env.path("formatted-spill.xlsx");
            sheetcore::xlsx::save_atomic(&file, &app.wb).unwrap();
            let mut wb = sheetcore::xlsx::load(&file).unwrap();
            sheetcore::formula::recalc_all_force(&mut wb);
            let sh = wb.sheet(0);
            for r in 0..3 {
                assert_eq!(
                    sh.input_state(r, 4).origin,
                    if r == 0 {
                        InputOrigin::Formula
                    } else {
                        InputOrigin::SpillTail
                    }
                );
                assert_eq!(sh.value(r, 4), Value::Number(f64::from(r + 1)));
                assert_eq!(wb.styles.get(sh.style_of(r, 4)).format, pattern);
            }
        }
    }
}

#[test]
fn m6_contract_invalid_parameters_and_late_overflow_leave_no_partial_commit() {
    let _env = TestEnv::new("m6-contract-parameters");
    let mut app = app();
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    let sh = app.wb.sheet_mut(0);
    sh.set(0, 0, literal(Value::Number(2.0)));
    sh.set(1, 0, literal(Value::Number(f64::MAX)));
    for edit in [
        SelectionEdit::Divide(0.0),
        SelectionEdit::Divide(-0.0),
        SelectionEdit::Multiply(f64::NAN),
        SelectionEdit::Divide(f64::INFINITY),
        SelectionEdit::Multiply(2.0),
        SelectionEdit::Divide(0.5),
        SelectionEdit::NumberFormat {
            decimals: 16,
            thousands: true,
        },
    ] {
        assert_unchanged(&mut app, |a| a.apply_selection_edit(edit), false);
    }
    for (decimals, pattern) in [(0, "0"), (15, "0.000000000000000")] {
        // Undo returns focus to the first edited cell. Re-select both for each case.
        app.sel = (0, 0);
        app.sel_end = (1, 0);
        assert!(app.apply_selection_edit(SelectionEdit::NumberFormat {
            decimals,
            thousands: false
        }));
        for r in 0..2 {
            assert_eq!(
                app.wb.styles.get(app.wb.sheet(0).style_of(r, 0)).format,
                pattern
            );
        }
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(f64::MAX));
        assert!(app.apply_undo(false));
    }
}

#[test]
fn m6_contract_case_expansion_respects_utf16_limit() {
    let _env = TestEnv::new("m6-contract-unicode");
    // 末尾的 ß 会变成 SS，每个 emoji 占两个 UTF-16 单元。
    for n in [32_766_usize, 32_767, 32_768] {
        let mut app = app();
        let raw = format!("{}{}ß", "😀".repeat((n - 2) / 2), "a".repeat(n % 2));
        app.wb.sheet_mut(0).set(0, 0, literal(Value::text("first")));
        app.wb
            .sheet_mut(0)
            .set(1, 0, literal(Value::text(raw.as_str())));
        app.sel = (0, 0);
        app.sel_end = (1, 0);
        if n > 32_767 {
            assert_unchanged(
                &mut app,
                |a| a.apply_selection_edit(SelectionEdit::Uppercase),
                false,
            );
        } else {
            assert!(app.apply_selection_edit(SelectionEdit::Uppercase));
            let result = app.wb.sheet(0).value(1, 0);
            let text = result.as_str().unwrap();
            assert!(text.ends_with("SS"));
            assert_eq!(text.encode_utf16().count(), n);
            assert!(app.apply_undo(false));
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::text(raw));
        }
    }
}

fn converged(case: &EditContract, wb: &Workbook, edited: bool) -> bool {
    let sh = wb.sheet(0);
    TARGETS.into_iter().all(|(r, c)| {
        let v = if edited {
            (case.after)()
        } else {
            (case.before)()
        };
        sh.value(r, c) == v
            && case
                .format
                .is_none_or(|fmt| (wb.styles.get(sh.style_of(r, c)).format == fmt) == edited)
    })
}

#[test]
fn m6_contract_real_tcp_lock_then_commit_undo_and_redo() {
    let env = TestEnv::new("m6-contract-tcp");
    for case in CASES {
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        // Keep the same starting styles locally on both sides. All later updates
        // and their inverses must cross the real room connection.
        for a in [&mut host, &mut guest] {
            seed(case, &mut a.wb);
            a.wb.dirty = false;
        }
        select(&mut host);
        let locked = |h: &SheetApp| {
            h.lock_holder_on(0, 1, 3).is_some()
                || h.net
                    .as_ref()
                    .unwrap()
                    .host_lock_conflict_cells(0, &[(1, 3)])
                    .is_some()
        };
        guest.net.as_ref().unwrap().request_lock(0, 1, 3, "Guest");
        until(&mut host, &mut guest, |h, _| locked(h));
        assert_unchanged(&mut host, case.run, false);
        guest.net.as_ref().unwrap().release_lock(0, 1, 3);
        until(&mut host, &mut guest, |h, _| !locked(h));
        check_grid(case, &guest.wb, false);
        host.doc.collab.outbox.clear_dispatched_log();
        let guest_history = guest.undo.depth();
        for (step, edited) in [true, false, true].into_iter().enumerate() {
            let ok = if step == 0 {
                (case.run)(&mut host)
            } else {
                host.apply_undo(edited)
            };
            assert!(ok, "{} step {step}: {}", case.name, host.status);
            check_grid(case, &host.wb, edited);
            assert_eq!(host.drain_collab_outbox_all().remaining_ops, 0);
            until(&mut host, &mut guest, |_, g| converged(case, &g.wb, edited));
            check_grid(case, &guest.wb, edited);
            assert_eq!(guest.undo.depth(), guest_history);
            if step == 0 {
                let cells = host.doc.collab.outbox.dispatched_cell_log();
                assert_eq!(
                    cells.len(),
                    if case.format.is_some() {
                        0
                    } else {
                        TARGETS.len()
                    }
                );
            }
        }
    }
}

fn boundaries(t: usize) -> [usize; 3] {
    [t - 1, t, t + 1]
}

#[test]
fn m6_contract_tcp_cell_budget_and_style_chunks_at_boundaries() {
    let env = TestEnv::new("m6-contract-fifo");
    for (limit, edit) in [
        (COLLAB_OUTBOX_FRAME_BUDGET, SelectionEdit::Multiply(2.0)),
        (
            STYLE_PALETTE_CHUNK_ITEMS,
            SelectionEdit::NumberFormat {
                decimals: 2,
                thousands: true,
            },
        ),
    ] {
        for count in boundaries(limit) {
            let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
            let last = count as u32 - 1;
            for a in [&mut host, &mut guest] {
                for r in 0..=last {
                    a.wb.sheet_mut(0)
                        .set(r, 2, literal(Value::Number(f64::from(r + 1))));
                }
            }
            host.sel = (0, 2);
            host.sel_end = (last, 2);
            assert!(
                host.apply_selection_edit(edit),
                "count={count}: {}",
                host.status
            );
            assert_eq!(
                host.doc.collab.outbox.pending_ops(),
                count.saturating_sub(COLLAB_OUTBOX_FRAME_BUDGET)
            );
            while !host.doc.collab.outbox.is_empty() {
                assert!(host.drain_collab_outbox_frame().dispatched_ops > 0);
            }
            let matches = |wb: &Workbook, r: u32| {
                let sh = wb.sheet(0);
                let n = f64::from(r + 1);
                if matches!(edit, SelectionEdit::NumberFormat { .. }) {
                    sh.value(r, 2) == Value::Number(n)
                        && wb.styles.get(sh.style_of(r, 2)).format == "#,##0.00"
                } else {
                    sh.value(r, 2) == Value::Number(n * 2.0)
                }
            };
            until(&mut host, &mut guest, |_, g| {
                matches(&g.wb, last) && matches(&g.wb, 0)
            });
            for r in 0..=last {
                assert!(matches(&guest.wb, r), "{edit:?} count={count}, row={r}");
            }
        }
    }
}

fn await_recalc(app: &mut SheetApp, ctx: &egui::Context) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !app.doc.calc.deps_built || app.doc.calc.bg_recalc_rx.is_some() || app.tasks.needs_full {
        app.start_silent_recalc(ctx);
        app.poll_silent_recalc();
        assert!(Instant::now() < deadline, "重算超时 {}", app.status);
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn m6_contract_dependent_formula_at_recalc_boundary() {
    let _env = TestEnv::new("m6-contract-recalc");
    let ctx = egui::Context::default();
    for count in boundaries(SYNC_RECALC_CELL_THRESHOLD) {
        let mut app = app();
        let sh = app.wb.sheet_mut(0);
        for r in 0..count as u32 - 1 {
            sh.set(r, 0, literal(Value::Number(3.0)));
        }
        sh.set(0, 1, formula("=A1*10"));
        assert_eq!(sh.len(), count);
        app.recalc_all_and_deps_adaptive();
        await_recalc(&mut app, &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(30.0));
        app.sel = (0, 0);
        app.sel_end = (0, 1);
        assert!(app.apply_selection_edit(SelectionEdit::Multiply(2.0)));
        for (step, expected) in [60., 30., 60.].into_iter().enumerate() {
            if step != 0 {
                assert!(app.apply_undo(step == 2));
            }
            await_recalc(&mut app, &ctx);
            let sh = app.wb.sheet(0);
            assert_eq!(sh.formula_of(0, 1), Some("=A1*10"));
            assert_eq!(
                sh.value(0, 1),
                Value::Number(expected),
                "count={count} step={step}"
            );
        }
    }
}

#[test]
fn m6_contract_large_history_at_batch_boundary() {
    let _env = TestEnv::new("m6-contract-large-history");
    for count in boundaries(COW_BATCH_THRESHOLD) {
        let mut app = app();
        let sh = app.wb.sheet_mut(0);
        for r in 0..count as u32 {
            sh.set(r, 0, literal(Value::text("MiXeD")));
        }
        app.sel = (0, 0);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 0);
        assert!(
            app.apply_selection_edit(SelectionEdit::Lowercase),
            "{}",
            app.status
        );
        app.drain_long_edit();
        assert_eq!(app.undo.depth(), (1, 0));
        for (step, expected) in ["mixed", "MiXeD", "mixed"].into_iter().enumerate() {
            if step != 0 {
                assert!(app.apply_undo(step == 2));
            }
            let sh = app.wb.sheet(0);
            assert_eq!(sh.len(), count, "整列选择不能创建空白输入");
            for r in 0..count as u32 {
                assert_eq!(
                    sh.value(r, 0),
                    Value::text(expected),
                    "count={count} step={step} row={r}"
                );
            }
        }
    }
}

fn format_inherited_selection() -> (Box<SheetApp>, u16, u16) {
    let mut app = app();
    let mut style = app.wb.styles.get(0).clone();
    style.bold = true;
    let bold = app.wb.styles.intern(style);
    let mut style = app.wb.styles.get(0).clone();
    style.italic = true;
    let italic = app.wb.styles.intern(style);
    let sh = app.wb.sheet_mut(0);
    sh.set_col_style(1, bold);
    sh.set_row_style(3, italic);
    for r in 0..5 {
        sh.set(r, 1, literal(Value::Number(42.125)));
    }
    sh.set_style(1, 1, bold); // Deliberately pin the same ID as B's default.
    sh.set_style(4, 1, 0); // Explicit General overrides B's default.
    app.sel = (0, 1);
    app.sel_end = (4, 1);
    assert!(app.apply_selection_edit(SelectionEdit::NumberFormat {
        decimals: 2,
        thousands: true
    }));
    (app, bold, italic)
}

#[test]
fn m6_contract_undo_restores_inherited_styles_and_preserves_equal_explicit_pins() {
    let _env = TestEnv::new("m6-style-inheritance");
    let (mut app, bold, italic) = format_inherited_selection();
    for round in 0..2 {
        if round != 0 {
            assert!(app.apply_undo(true), "{}", app.status);
        }
        let sh = app.wb.sheet(0);
        for r in 0..5 {
            assert_eq!(app.wb.styles.get(sh.style_of(r, 1)).format, "#,##0.00");
        }
        // Simulate the save boundary: history must journal a removal even if
        // it only restores a cell's missing override.
        let sh = app.wb.sheet_mut(0);
        sh.styles_dirty = false;
        sh.style_edits.clear();
        assert!(app.apply_undo(false), "{}", app.status);
        let sh = app.wb.sheet(0);
        assert!(sh.styles_dirty);
        for (r, expected) in [None, Some(bold), None, None, Some(0)]
            .into_iter()
            .enumerate()
        {
            assert_eq!(sh.explicit_style_of(r as u32, 1), expected, "row {r}");
            assert!(sh.style_edits.contains(&CellRef::new(r as u32, 1)));
            assert_eq!(sh.value(r as u32, 1), Value::Number(42.125));
        }
        assert_eq!(sh.style_of(3, 1), italic);
    }
    let sh = app.wb.sheet_mut(0);
    sh.set_col_style(1, italic);
    sh.set_row_style(3, bold);
    assert_eq!(sh.style_of(0, 1), italic);
    assert_eq!(sh.style_of(1, 1), bold);
    assert_eq!(sh.style_of(3, 1), bold);
    assert_eq!(sh.style_of(4, 1), 0);
}

#[test]
fn m6_contract_inherited_style_partial_conflicts_do_not_reenter_history() {
    let _env = TestEnv::new("m6-style-partial-conflict");
    let (mut app, bold, italic) = format_inherited_selection();
    // A conflicting B1 must be excluded from subsequent redo and undo.
    app.wb.sheet_mut(0).set_style(0, 1, italic);
    assert!(!app.apply_undo(false));
    let sh = app.wb.sheet(0);
    assert_eq!(sh.explicit_style_of(0, 1), Some(italic));
    assert_eq!(sh.explicit_style_of(2, 1), None);
    assert_eq!(sh.explicit_style_of(3, 1), None);
    assert_eq!(app.undo.depth(), (0, 1));
    // The intervening pin at B3 looks identical but is now an explicit style.
    app.wb.sheet_mut(0).set_style(2, 1, bold);
    assert!(!app.apply_undo(true));
    let sh = app.wb.sheet(0);
    assert_eq!(sh.explicit_style_of(0, 1), Some(italic));
    assert_eq!(sh.explicit_style_of(2, 1), Some(bold));
    assert_eq!(app.wb.styles.get(sh.style_of(3, 1)).format, "#,##0.00");
    assert!(app.apply_undo(false), "{}", app.status);
    assert!(app.apply_undo(true), "{}", app.status);
    assert!(app.apply_undo(false), "{}", app.status);
    let sh = app.wb.sheet(0);
    assert_eq!(sh.explicit_style_of(0, 1), Some(italic));
    assert_eq!(sh.explicit_style_of(1, 1), Some(bold));
    assert_eq!(sh.explicit_style_of(2, 1), Some(bold));
    assert_eq!(sh.explicit_style_of(3, 1), None);
    assert_eq!(sh.explicit_style_of(4, 1), Some(0));
}

// Flash Fill consumes neighboring examples and empty targets, unlike the
// in-place transforms above. Exercise its three public paths on the same grid.
const FLASH_CASES: &[(&str, fn(&mut SheetApp))] = &[
    ("shortcut", SheetApp::flash_fill_from_shortcut),
    ("ribbon", |a| {
        a.ribbon_action("FlashFill", &egui::Context::default())
    }),
    ("dialog", |a| {
        if let Err(e) = a.start_manual_flash_fill("A1:B5", "A", "B", "", true) {
            a.status = e;
        }
    }),
];

fn seed_flash(a: &mut SheetApp) {
    a.workspace.show_start = false;
    a.app.prefs.name_onboarded = true;
    let sh = a.wb.sheet_mut(0);
    for (row, src) in ["100元", "-12.50元", "9.8元", "1,234.56元", "合计"]
        .into_iter()
        .enumerate()
    {
        sh.set(row as u32, 0, literal(Value::text(src)));
    }
    sh.set(0, 1, literal(Value::Number(100.)));
    a.sel = (1, 1);
    a.sel_end = a.sel;
}

#[test]
fn m6_flash_fill_ribbon_shortcut_dialog_protection_history_and_roundtrip() {
    let env = TestEnv::new("flash-contract");
    for &(name, run) in FLASH_CASES {
        let mut a = app();
        seed_flash(&mut a);
        a.wb.sheet_mut(0).protection = Some(SheetProtection::default());
        assert_unchanged(
            &mut a,
            |a| {
                run(a);
                false
            },
            false,
        );
        a.wb.sheet_mut(0).protection = None;
        let depth = a.undo.depth();
        run(&mut a);
        assert_eq!(a.undo.depth(), (depth.0 + 1, 0), "{name}: {}", a.status);
        assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(-12.5));
        assert_eq!(a.wb.sheet(0).value(2, 1), Value::Number(9.8));
        assert_eq!(a.wb.sheet(0).value(3, 1), Value::Number(1234.56));
        assert!(a.wb.sheet(0).input_state(4, 1).is_empty());
        assert_unchanged(
            &mut a,
            |a| {
                run(a);
                true
            },
            true,
        );
        assert!(a.apply_undo(false));
        assert!(a.wb.sheet(0).input_state(1, 1).is_empty());
        assert!(a.apply_undo(true));
        for ext in ["xlsx", "xls"] {
            let path = env.path(&format!("flash-{name}.{ext}"));
            sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
            let reopened = sheetcore::xlsx::load(&path).unwrap();
            assert_eq!(reopened.sheet(0).value(1, 1), Value::Number(-12.5));
            assert_eq!(reopened.sheet(0).value(3, 1), Value::Number(1234.56));
        }
    }
}

#[test]
fn m6_flash_fill_source_totals_preference_and_target_formulas() {
    let _env = TestEnv::new("flash-source-totals");
    for &(name, run) in FLASH_CASES {
        for include in [false, true] {
            let mut a = app();
            seed_flash(&mut a);
            a.app.prefs.flash_fill_source_totals = include;
            let sh = a.wb.sheet_mut(0);
            for (r, n) in [12., 23., 35., 41., 50.].into_iter().enumerate() {
                sh.set(r as u32, 0, literal(Value::Number(n)));
            }
            sh.set(2, 0, Cell {
                value: Value::Number(35.),
                formula: Some("=ROUND(SUM(A1:A2),0)".into()),
            });
            sh.set(0, 1, literal(Value::Number(12.)));
            sh.set(3, 1, formula("=40+1"));
            let protected = sh.get(3, 1).unwrap().formula.clone();
            run(&mut a);
            let sh = a.wb.sheet(0);
            assert_eq!(sh.value(1, 1), Value::Number(23.), "{name}: {}", a.status);
            assert_eq!(sh.input_state(2, 1).is_empty(), !include, "{name}");
            if include {
                assert_eq!(sh.value(2, 1), Value::Number(35.));
            }
            assert_eq!(sh.get(3, 1).unwrap().formula, protected);
            assert_eq!(sh.value(4, 1), Value::Number(50.));
            assert!(a.apply_undo(false));
            for r in [1, 2, 4] {
                assert!(a.wb.sheet(0).input_state(r, 1).is_empty());
            }
            assert_eq!(a.wb.sheet(0).get(3, 1).unwrap().formula, protected);
        }
    }
}

#[test]
fn m6_flash_fill_tcp_lock_commit_undo_redo() {
    let env = TestEnv::new("flash-room");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    for a in [&mut host, &mut guest] {
        seed_flash(a);
    }
    let locked = |h: &SheetApp| {
        h.lock_holder_on(0, 3, 1).is_some()
            || h.net
                .as_ref()
                .unwrap()
                .host_lock_conflict_cells(0, &[(3, 1)])
                .is_some()
    };
    guest.net.as_ref().unwrap().request_lock(0, 3, 1, "Guest");
    until(&mut host, &mut guest, |h, _| locked(h));
    assert_unchanged(
        &mut host,
        |h| {
            h.flash_fill_from_shortcut();
            false
        },
        false,
    );
    guest.net.as_ref().unwrap().release_lock(0, 3, 1);
    until(&mut host, &mut guest, |h, _| !locked(h));
    let guest_depth = guest.undo.depth();
    for (i, edited) in [true, false, true].into_iter().enumerate() {
        if i == 0 {
            host.flash_fill_from_shortcut();
        } else {
            assert!(host.apply_undo(edited));
        }
        let expected = if edited {
            Value::Number(-12.5)
        } else {
            Value::Empty
        };
        assert_eq!(host.wb.sheet(0).value(1, 1), expected, "{}", host.status);
        assert_eq!(host.drain_collab_outbox_all().remaining_ops, 0);
        until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value(1, 1) == expected
                && g.wb.sheet(0).value(3, 1)
                    == if edited {
                        Value::Number(1234.56)
                    } else {
                        Value::Empty
                    }
        });
        assert_eq!(guest.undo.depth(), guest_depth);
    }
}

#[test]
fn m6_flash_fill_refinement_respects_bounds_formulas_and_disjoint_ranges() {
    let _env = TestEnv::new("flash-refine");
    let mut a = app();
    seed_flash(&mut a);
    a.sel = (1, 1);
    a.sel_end = a.sel;
    a.doc.view.extra_sel = vec![(3, 1, 3, 1), (1, 1, 1, 1)];
    a.flash_fill_from_shortcut();
    assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(-12.5), "{}", a.status);
    assert_eq!(a.wb.sheet(0).value(3, 1), Value::Number(1234.56));
    assert!(a.wb.sheet(0).input_state(2, 1).is_empty());
    assert!(a.apply_undo(false));
    a.doc.view.extra_sel = vec![(3, 3, 3, 3)];
    assert_unchanged(
        &mut a,
        |a| {
            a.flash_fill_from_shortcut();
            false
        },
        false,
    );
    assert!(a.status.contains("同一个目标列"));
    a.doc.view.extra_sel.clear();
    let sh = a.wb.sheet_mut(0);
    for (r, s) in [
        "张三-研发",
        "李四-华东-销售",
        "王五-华北-财务",
        "陈六-华中-人事",
        "宋七-华南-运营",
    ]
    .iter()
    .enumerate()
    {
        sh.set(r as u32, 0, literal(Value::text(*s)));
    }
    sh.set(0, 1, literal(Value::text("研发")));
    a.sel = (1, 1);
    a.sel_end = a.sel;
    a.flash_fill_from_shortcut();
    assert_eq!(a.wb.sheet(0).value(2, 1), Value::text("财务"), "{}", a.status);
    let sh = a.wb.sheet_mut(0);
    sh.set(1, 1, literal(Value::text("华东-销售")));
    sh.set(
        3,
        1,
        Cell {
            value: Value::text("人事"),
            formula: Some("=\"人事\"".into()),
        },
    );
    a.sel_end = (3, 1);
    a.flash_fill_from_shortcut();
    assert_eq!(
        a.wb.sheet(0).value(2, 1),
        Value::text("华北-财务"),
        "{}",
        a.status
    );
    assert!(a.wb.sheet(0).input_state(3, 1).is_formula());
    assert_eq!(a.wb.sheet(0).value(4, 1), Value::text("运营"));
    assert!(a.apply_undo(false));
    assert_eq!(a.wb.sheet(0).value(2, 1), Value::text("财务"));
}

#[test]
fn m6_flash_fill_format_denial_preserves_palette_and_formula() {
    let _env = TestEnv::new("flash-format");
    let mut a = app();
    let mut s = a.wb.styles.get(0).clone();
    s.locked = false;
    let unlocked = a.wb.styles.intern(s.clone());
    s.format = "0%".into();
    let percent = a.wb.styles.intern(s);
    let sh = a.wb.sheet_mut(0);
    sh.set(0, 0, literal(Value::text("税率10%")));
    sh.set(0, 1, literal(Value::Number(0.1)));
    sh.set_style(0, 1, percent);
    sh.set(1, 0, literal(Value::text("税率-12.5%")));
    sh.set_style(1, 1, unlocked);
    sh.set(2, 0, literal(Value::text("税率16%")));
    sh.set(2, 1, formula("=\"\""));
    sh.protection = Some(SheetProtection::default());
    a.sel = (1, 1);
    a.sel_end = a.sel;
    assert_unchanged(
        &mut a,
        |a| {
            a.flash_fill_from_shortcut();
            false
        },
        false,
    );
    a.wb.sheet_mut(0).protection.as_mut().unwrap().perms.format_cells = true;
    a.flash_fill_from_shortcut();
    let sh = a.wb.sheet(0);
    assert_eq!(sh.value(1, 1), Value::Number(-0.125), "{}", a.status);
    assert_eq!(a.wb.styles.get(sh.style_of(1, 1)).format, "0.0%");
    assert!(sh.input_state(2, 1).is_formula());
    assert!(a.apply_undo(false));
    assert_eq!(a.wb.sheet(0).style_of(1, 1), unlocked);
}

#[test]
fn m6_flash_fill_async_boundaries_cancel_and_recheck_before_commit() {
    let _env = TestEnv::new("flash-async");
    let ctx = egui::Context::default();
    for rows in boundaries(crate::flash_fill::ASYNC_ROWS as usize) {
        let mut a = app();
        seed_flash(&mut a);
        let last = rows as u32 - 1;
        a.wb.sheet_mut(0).set(last, 0, literal(Value::text("-1元")));
        a.sel = (0, 1);
        a.sel_end = (last, 1);
        a.flash_fill_from_shortcut();
        assert_eq!(
            a.editor.flash_job.is_some(),
            rows >= crate::flash_fill::ASYNC_ROWS as usize
        );
        if a.editor.flash_job.is_some() {
            assert!(a.wb.sheet(0).input_state(1, 1).is_empty());
            a.wb.sheet_mut(0).hidden_rows.insert(1);
            let _ = ctx.run(Default::default(), |ctx| a.poll_flash_fill(ctx));
            assert!(a.editor.flash_job.is_none());
            assert!(a.status.contains("取消"));
            assert!(a.wb.sheet(0).input_state(1, 1).is_empty());
            a.wb.sheet_mut(0).hidden_rows.remove(&1);
            a.flash_fill_from_shortcut();
            let deadline = Instant::now() + Duration::from_secs(12);
            while a.editor.flash_job.is_some() || a.editor.flash_pending.is_some() {
                assert!(Instant::now() < deadline, "{}", a.status);
                let _ = ctx.run(Default::default(), |ctx| a.poll_flash_fill(ctx));
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert_eq!(a.wb.sheet(0).value(last, 1), Value::Number(-1.), "{}", a.status);
        assert!(a.apply_undo(false));
        assert!(a.wb.sheet(0).input_state(last, 1).is_empty());
    }
}

#[test]
fn m6_flash_fill_noop_retry_keeps_original_undo_boundary() {
    let _env = TestEnv::new("flash-undo-owner");
    let mut a = app();
    seed_flash(&mut a);
    let sh = a.wb.sheet_mut(0);
    for (row, source) in ["甲-研发", "乙-华东-销售", "丙-财务", "无分隔符"]
        .into_iter()
        .enumerate()
    {
        sh.set(row as u32, 0, literal(Value::text(source)));
    }
    sh.set(0, 1, literal(Value::text("研发")));
    a.sel = (1, 1);
    a.sel_end = a.sel;
    a.flash_fill_from_shortcut();
    assert_eq!(a.wb.sheet(0).value(2, 1), Value::text("财务"), "{}", a.status);
    let batch = a.undo.top_undo_id();
    a.begin_edit(Some("华东-销售".into()));
    a.commit_edit(None);
    let edit = a.undo.top_undo_id();
    assert_ne!(batch, edit);
    a.flash_fill_from_shortcut();
    assert_eq!(a.undo.top_undo_id(), edit);
    let session = a.editor.last_flash_fill.as_ref().unwrap();
    assert_eq!(session.first_unmatched, Some(3), "{}", a.status);
    assert!(session.undo_id.is_none(), "菜单不能撤销用户补充的示例");
    assert!(a.apply_undo(false));
    assert_eq!(a.undo.top_undo_id(), batch);
    assert!(a.apply_undo(false));
    assert!(a.editor.last_flash_fill.is_none());
    let sh = a.wb.sheet_mut(0);
    sh.set(2, 1, literal(Value::text("财务")));
    sh.set(0, 1, literal(Value::text("甲")));
    a.flash_fill_from_shortcut();
    assert_eq!(a.wb.sheet(0).value(2, 1), Value::text("财务"));
}

#[test]
fn m6_flash_fill_validation_and_replacing_original_example_are_atomic() {
    let _env = TestEnv::new("flash-validation");
    let mut a = app();
    seed_flash(&mut a);
    a.wb.sheet_mut(0).dv.push(sheetcore::dv::DataValidation {
        ranges: vec![(3, 1, 3, 1)],
        kind: sheetcore::dv::DvKind::Whole,
        f1: "1".into(),
        f2: "10".into(),
        ..Default::default()
    });
    assert_unchanged(
        &mut a,
        |a| {
            a.flash_fill_from_shortcut();
            false
        },
        false,
    );
    assert!(a.status.contains("B4"), "{}", a.status);
    let sh = a.wb.sheet_mut(0);
    sh.dv.clear();
    for (row, source) in ["甲-研发", "乙-销售", "丙-财务", "丁-人事"]
        .into_iter()
        .enumerate()
    {
        sh.set(row as u32, 0, literal(Value::text(source)));
    }
    sh.set(0, 1, literal(Value::text("研发")));
    a.flash_fill_from_shortcut();
    assert_eq!(a.wb.sheet(0).value(2, 1), Value::text("财务"));
    a.wb.sheet_mut(0).set(0, 1, literal(Value::text("甲")));
    a.wb.sheet_mut(0).set(3, 1, Cell::default());
    a.flash_fill_from_shortcut();
    assert_eq!(a.wb.sheet(0).value(2, 1), Value::text("丙"), "{}", a.status);
    assert!(a.wb.sheet(0).input_state(3, 1).is_empty());
    assert!(a.apply_undo(false));
    assert!(a.editor.last_flash_fill.is_none());
}

fn seed_flash_split(a: &mut SheetApp) {
    a.workspace.show_start = false;
    a.app.prefs.name_onboarded = true;
    let sh = a.wb.sheet_mut(0);
    for (i, s) in [
        "张三-研发-13812345678",
        "李四-财务-13900001111",
        "王五-销售-13666660000",
        "赵六-采购-15811112222",
    ]
    .into_iter()
    .enumerate()
    {
        sh.set(i as u32, 0, literal(Value::text(s)));
    }
    for (c, t) in [(1, "张三"), (2, "研发"), (3, "13812345678")] {
        sh.set(0, c, literal(Value::text(t)));
    }
    a.sel = (0, 1);
    a.sel_end = (3, 3);
}

#[test]
fn m6_flash_multi_target_range_protection_history_and_roundtrip() {
    let env = TestEnv::new("flash-multi");
    for (i, (start, end)) in [
        ((0, 1), (3, 3)),
        ((0, 0), (3, 3)),
        ((1, 1), (3, 3)),
        ((1, 1), (1, 3)),
    ]
    .into_iter()
    .enumerate()
    {
        let mut a = app();
        seed_flash_split(&mut a);
        a.sel = start;
        a.sel_end = end;
        let sh = a.wb.sheet_mut(0);
        sh.hidden_rows_user.insert(2);
        sh.set(3, 2, formula(r#"="""#));
        let initial = a.undo.depth();
        a.ribbon_action("FlashFill", &egui::Context::default());
        assert_eq!(a.undo.depth(), (initial.0 + 1, 0), "{i}: {}", a.status);
        let sh = a.wb.sheet(0);
        for (c, want) in [(1, "李四"), (2, "财务"), (3, "13900001111")] {
            assert_eq!(
                sh.value(1, c),
                Value::text(want),
                "case {i} {}: {}",
                c,
                a.status
            );
            assert!(sh.input_state(2, c).is_empty());
        }
        if end.0 == 1 {
            assert!(sh.input_state(3, 1).is_empty());
            assert!(sh.input_state(3, 3).is_empty());
        } else {
            assert_eq!(sh.value(3, 1), Value::text("赵六"));
            assert_eq!(sh.value(3, 3), Value::text("15811112222"));
        }
        assert!(sh.input_state(3, 2).is_formula());
        assert_eq!(
            a.editor.last_flash_fill.as_ref().unwrap().columns().count(),
            3
        );
        assert!(a.apply_undo(false));
        assert!((1..=3).all(|c| a.wb.sheet(0).input_state(1, c).is_empty()));
        assert!(a.apply_undo(true));
        for ext in ["xls", "xlsx"] {
            let path = env.path(&format!("split{i}.{ext}"));
            sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
            let reopened = sheetcore::xlsx::load(&path).unwrap();
            assert_eq!(reopened.sheet(0).value(1, 2), Value::text("财务"));
            assert_eq!(reopened.sheet(0).value(1, 3), Value::text("13900001111"));
            assert!(reopened.sheet(0).input_state(3, 2).is_formula());
        }
    }
}

#[test]
fn m6_flash_multi_target_failure_is_atomic_and_tcp_replays_as_one() {
    let env = TestEnv::new("flash-split-room");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    for a in [&mut host, &mut guest] {
        seed_flash_split(a);
    }
    let conflict = |h: &SheetApp| {
        h.lock_holder_on(0, 3, 3).is_some()
            || h.net
                .as_ref()
                .unwrap()
                .host_lock_conflict_cells(0, &[(3, 3)])
                .is_some()
    };
    guest.net.as_ref().unwrap().request_lock(0, 3, 3, "Guest");
    until(&mut host, &mut guest, |h, _| conflict(h));
    assert_unchanged(
        &mut host,
        |a| {
            a.flash_fill_from_shortcut();
            false
        },
        false,
    );
    assert!(host.wb.sheet(0).input_state(1, 1).is_empty());
    guest.net.as_ref().unwrap().release_lock(0, 3, 3);
    until(&mut host, &mut guest, |h, _| !conflict(h));
    let before = host.undo.depth();
    let guest_before = guest.undo.depth();
    for (i, filled) in [true, false, true].into_iter().enumerate() {
        if i == 0 {
            host.flash_fill_from_shortcut();
            assert_eq!(host.undo.depth(), (before.0 + 1, 0), "{}", host.status);
        } else {
            assert!(host.apply_undo(filled));
        }
        assert_eq!(host.drain_collab_outbox_all().remaining_ops, 0);
        until(&mut host, &mut guest, |_, g| {
            [(1, 1, "李四"), (2, 2, "销售"), (3, 3, "15811112222")]
                .into_iter()
                .all(|(r, c, want)| {
                    g.wb.sheet(0).value(r, c)
                        == if filled {
                            Value::text(want)
                        } else {
                            Value::Empty
                        }
                })
        });
        assert_eq!(guest.undo.depth(), guest_before);
    }
}

#[test]
fn m6_tier1_wps_tools_ribbon_entry_protection_and_fill_blanks_contract() {
    let _env = TestEnv::new("m6-tier1-wps-tools-contract");
    let ctx = egui::Context::default();

    // 1. All 5 Tier 1 WPS actions open their real dialog from the Ribbon dispatch table.
    let mut a = app();
    a.wb.sheets[0].set(0, 0, literal(Value::text("部门")));
    a.wb.sheets[0].set(0, 1, literal(Value::text("1月")));
    a.wb.sheets[0].set(1, 0, literal(Value::text("市场")));
    a.wb.sheets[0].set(1, 1, literal(Value::Number(100.0)));
    for action in [
        "MergeTables",
        "ManageWorksheets",
        "Payslip",
        "RowColClean",
        "TableReshape",
    ] {
        a.dialogs.data.wps_data_dialog = None;
        a.ribbon_action(action, &ctx);
        assert!(
            a.dialogs.data.wps_data_dialog.is_some(),
            "Ribbon action `{action}` must open its Tier 1 WPS dialog"
        );
    }
    a.dialogs.data.wps_data_dialog = None;

    // 2. Fill-blanks (`RowColClean`) respects M6 no-op & sheet protection without touching history or redo stack.
    let mut b = app();
    b.wb.sheets[0].set(0, 0, literal(Value::text("华东")));
    b.wb.sheets[0].set(1, 0, literal(Value::text("华南")));
    b.sel = (0, 0);
    b.sel_end = (1, 0);
    b.wb.dirty = false;
    assert_unchanged(&mut b, crate::wps_data_tools::clean_tests::fill_down_blanks, true);

    b.wb.sheets[0].remove(1, 0);
    b.wb.sheets[0].protection = Some(SheetProtection::default());
    b.wb.dirty = false;
    assert_unchanged(&mut b, crate::wps_data_tools::clean_tests::fill_down_blanks, false);

    b.wb.sheets[0].protection = None;
    let before_depth = b.undo.depth();
    assert!(crate::wps_data_tools::clean_tests::fill_down_blanks(&mut b));
    assert_eq!(b.undo.depth(), (before_depth.0 + 1, 0));
    assert_eq!(b.wb.sheet(0).value(1, 0), Value::text("华东"));
    assert!(b.apply_undo(false));
    assert!(b.wb.sheet(0).input_state(1, 0).is_empty());
    assert!(b.apply_undo(true));
    assert_eq!(b.wb.sheet(0).value(1, 0), Value::text("华东"));

    // 3. Shared batch sheet-tab intents (`DuplicateMany`, `DeleteMany`, `Replace`) and
    //    multi-sheet `commit_batch_tab_colors` commit as 1 undo step and reject under structure protection.
    let mut c = app();
    c.wb.sheets[0].name = "一月".into();
    c.wb.sheets.push(sheetcore::Sheet::new("二月"));
    c.wb.protection = Some(sheetcore::protection::WorkbookProtection {
        lock_structure: true,
        ..Default::default()
    });
    assert!(c.commit_batch_tab_colors(&[(0, Some([68, 114, 196])), (1, Some([68, 114, 196]))], "标签颜色").is_err());
    assert_eq!(c.wb.sheets[0].tab_color, None);
    assert_eq!(c.wb.sheets[1].tab_color, None);
    c.wb.protection = None;

    let d0 = c.undo.depth().0;
    assert_eq!(
        c.commit_batch_tab_colors(&[(0, Some([68, 114, 196])), (1, Some([192, 0, 0]))], "标签颜色").unwrap(),
        2
    );
    assert_eq!(c.undo.depth().0, d0 + 1);
    assert_eq!(c.wb.sheets[0].tab_color, Some([68, 114, 196]));
    assert_eq!(c.wb.sheets[1].tab_color, Some([192, 0, 0]));
    assert!(c.apply_undo(false));
    assert_eq!(c.wb.sheets[0].tab_color, None);
    assert_eq!(c.wb.sheets[1].tab_color, None);
    assert!(c.apply_undo(true));
    assert_eq!(c.wb.sheets[0].tab_color, Some([68, 114, 196]));

    let d1 = c.undo.depth().0;
    c.execute_local_tx(
        sheetcore::tx::TxIntent::from_sheet_tab(sheetcore::tx::SheetTabIntent::DuplicateMany {
            items: vec![(0, "一月_副本".into()), (1, "二月_副本".into())],
        }),
        Some("批量复制".into()),
        (0, 0, 0),
    )
    .unwrap();
    assert_eq!(c.wb.sheets.len(), 4);
    assert_eq!(c.undo.depth().0, d1 + 1);
    assert!(c.apply_undo(false));
    assert_eq!(c.wb.sheets.len(), 2);
    assert!(c.apply_undo(true));
    assert_eq!(c.wb.sheets.len(), 4);

    let d2 = c.undo.depth().0;
    c.execute_local_tx(
        sheetcore::tx::TxIntent::from_sheet_tab(sheetcore::tx::SheetTabIntent::DeleteMany {
            indices: vec![2, 3],
        }),
        Some("批量删除".into()),
        (0, 0, 0),
    )
    .unwrap();
    assert_eq!(c.wb.sheets.len(), 2);
    assert_eq!(c.undo.depth().0, d2 + 1);
    assert!(c.apply_undo(false));
    assert_eq!(c.wb.sheets.len(), 4);
    assert!(c.apply_undo(true));
    assert_eq!(c.wb.sheets.len(), 2);

    let mut replacement = sheetcore::Sheet::new("二月");
    replacement.set(0, 0, literal(Value::text("新版目录")));
    let d3 = c.undo.depth().0;
    c.execute_local_tx(
        sheetcore::tx::TxIntent::from_sheet_tab(sheetcore::tx::SheetTabIntent::Replace {
            index: 1,
            sheet: Box::new(replacement),
        }),
        Some("更新工作表".into()),
        (0, 0, 0),
    )
    .unwrap();
    assert_eq!(c.undo.depth().0, d3 + 1);
    assert_eq!(c.wb.sheets[1].value(0, 0), Value::text("新版目录"));
    assert!(c.apply_undo(false));
    assert!(c.wb.sheets[1].input_state(0, 0).is_empty());
    assert!(c.apply_undo(true));
    assert_eq!(c.wb.sheets[1].value(0, 0), Value::text("新版目录"));

    // 4. `SheetTabIntent::Replace` guards: rejects replacing a sheet hosting a PivotTable
    //    and rejects replacing the sole visible sheet with a hidden sheet (zero side effects).
    let mut single_vis = app();
    let mut hidden_repl = sheetcore::Sheet::new("Sheet1");
    hidden_repl.set_visibility(sheetcore::model::SheetVisibility::Hidden);
    let err_vis = single_vis.execute_local_tx(
        sheetcore::tx::TxIntent::from_sheet_tab(sheetcore::tx::SheetTabIntent::Replace {
            index: 0,
            sheet: Box::new(hidden_repl),
        }),
        Some("替换隐藏表".into()),
        (0, 0, 0),
    );
    assert_eq!(err_vis.unwrap_err(), sheetcore::tx::TxError::CannotDeleteLastSheet);
    assert!(!single_vis.wb.sheets[0].is_hidden());

    let mut with_pivot = app();
    with_pivot.wb.sheets.push(sheetcore::Sheet::new("透视页"));
    let pv = sheetcore::pivot_engine::PivotTableModel::new(
        "Pivot1".into(),
        "Sheet1".into(),
        None,
        1,
        (0, 0),
        sheetcore::pivot_multi::PivotSpec2 {
            source: (0, 0, 1, 1),
            rows: Vec::new(),
            cols: Vec::new(),
            values: Vec::new(),
            filters: Vec::new(),
            layout: Default::default(),
        },
    );
    with_pivot.wb.pivots.push(pv);
    let err_pv = with_pivot.execute_local_tx(
        sheetcore::tx::TxIntent::from_sheet_tab(sheetcore::tx::SheetTabIntent::Replace {
            index: 1,
            sheet: Box::new(sheetcore::Sheet::new("透视页")),
        }),
        Some("替换透视表页".into()),
        (0, 0, 0),
    );
    assert_eq!(
        err_pv.unwrap_err(),
        sheetcore::tx::TxError::Conflict(sheetcore::structural::CellShiftConflict::Pivot)
    );
    assert_eq!(with_pivot.wb.sheets[1].name, "透视页");
}
