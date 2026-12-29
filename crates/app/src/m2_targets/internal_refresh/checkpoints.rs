//! 复用 LinkSheet → 源表结构命令 → RefreshImport。合并与数组由测试夹具建立或模拟晚到。
use super::*;
use crate::audit_history_tests as client;
use sheetcore::model::CellRef;

const GROW: (u32, u32) = (6, 3); // D7
const EXIT: (u32, u32) = (4, 5); // F5
const CORNER: (u32, u32) = (6, 5); // F7
const REDO: (u32, u32) = (9, 9); // J10

#[cfg(test)]
fn mixed(env: &TestEnv) -> (egui::Context, Box<SheetApp>) {
    let (ctx, mut a) = pair(env);
    for r in 0..2 {
        for c in 0..3 {
            a.wb.fixture_sheet_mut(1)
                .set(r, c, number(f64::from(11 + 10 * r + c)));
        }
    }
    a.wb.fixture_sheet_mut(0).set(8, 6, number(777.));
    add_link(&mut a, &ctx, (4, 3), "Report!A1:C2");
    shift(&mut a, false, true, 1);
    shift(&mut a, true, false, 2);
    assert_eq!(a.wb.sources.len(), 1);
    let src = &a.wb.sources[0];
    assert_eq!((src.at, src.rows, src.cols), ((4, 3), 2, 3));
    assert_eq!(
        src.kind,
        Kind::Internal {
            sheet: "Report".into(),
            rect: (0, 0, 2, 1)
        }
    );
    let s = a.wb.sheet(0);
    assert_eq!(s.formula_of(5, 3), Some("=Report!A3"));
    assert_eq!(s.formula_of(4, 5), Some("=Report!#REF!"));
    assert_eq!(s.value(6, 3), Value::Empty);
    (ctx, a)
}

#[cfg(test)]
fn before_with_redo(a: &mut SheetApp) {
    client::type_in(a, REDO.0, REDO.1, "314");
    assert_eq!(a.wb.sheet(0).value(REDO.0, REDO.1), Value::Number(314.));
    a.do_undo(false);
    assert_eq!(a.sheet_idx, 0);
    assert_eq!(a.undo.depth().1, 1);
    assert_eq!(a.wb.sheet(0).value(REDO.0, REDO.1), Value::Empty);
}

#[cfg(test)]
fn rejected(a: &mut SheetApp, phase: &str) {
    let before = a.wb.clone();
    let mark = (
        a.doc_gen,
        a.undo.depth(),
        a.undo.top_undo_id(),
        a.undo.done_revision(),
    );
    assert_eq!(mark.1.1, 1);
    assert!(a.app.csv_job.is_some(), "{phase} {}", a.status);
    a.finish_csv_probe();
    assert!(a.app.csv_job.is_none());
    assert!(
        !a.status.contains("自检超时") && !a.status.contains("线程已退出"),
        "{}",
        a.status
    );
    assert_eq!(
        (
            a.doc_gen,
            a.undo.depth(),
            a.undo.top_undo_id(),
            a.undo.done_revision()
        ),
        mark,
        "{phase} {}",
        a.status
    );
    assert_eq!(a.wb.dirty, before.dirty);
    assert_eq!(a.wb.sources, before.sources);
    assert_eq!(a.wb.styles.len(), before.styles.len());
    for si in 0..2 {
        let s = a.wb.sheet(si);
        let original = before.sheet(si);
        assert!(s.matches_reorder_source(original), "{phase} sheet {si}");
        assert_eq!(s.formula_revision(), original.formula_revision());
        assert_eq!(s.coordinate_revision(), original.coordinate_revision());
        for r in 0..10 {
            for c in 0..14 {
                assert_eq!(
                    s.get(r, c),
                    original.get(r, c),
                    "{phase} sheet {si} ({r},{c})"
                );
            }
        }
    }
}

#[cfg(test)]
fn redo_control(a: &mut SheetApp) {
    let top = a.undo.depth().0;
    a.do_undo(true);
    assert_eq!(a.undo.depth(), (top + 1, 0));
    assert_eq!(a.wb.sheet(0).value(REDO.0, REDO.1), Value::Number(314.));
    assert_eq!(a.wb.sheet(0).value(8, 6), Value::Number(777.));
}

#[test]
fn entered_or_exiting_input_cannot_consume_redo_or_commit_an_earlier_strip() {
    let env = fixture("m2-refresh-history");
    let _lang = env.chinese_controls();
    for (r, c) in [GROW, (6, 4), EXIT, (5, 5)] {
        for text in ["999", "=900+99", "=\"\""] {
            let (ctx, mut a) = mixed(&env);
            client::type_in(&mut a, r, c, text);
            before_with_redo(&mut a);
            let s = a.wb.sheet(0);
            if text.starts_with('=') {
                assert_eq!(s.formula_of(r, c), Some(text));
            } else {
                assert_eq!(s.value(r, c), Value::Number(999.));
            }
            a.ribbon_action("RefreshImport", &ctx);
            rejected(&mut a, text);
            let cell = sheetcore::cell_name(r, c);
            assert!(
                a.status.contains(cell.as_str()),
                "{text} {cell} {}",
                a.status
            );
            redo_control(&mut a);
        }
    }
}

#[cfg(test)]
fn add_obstacle(a: &mut SheetApp, (r, c): (u32, u32), kind: &str) {
    match kind {
        "merge" => {
            let s = a.wb.fixture_sheet_mut(0);
            // D7、F5、F7 向外延伸，邻格不在本次输出。保留锚点内容，纯合并变化不改 cell_version。
            let rect = if (r, c) == GROW {
                (r, c, r + 1, c)
            } else {
                (r, c, r, c + 1)
            };
            let cells = s.cell_version().clone();
            s.merges.push(rect);
            s.merges_dirty = true;
            assert_eq!(&cells, s.cell_version());
            assert_eq!(s.merges.at(r, c), Some(rect));
        }
        "array" => {
            // C7:D7 的 D7 首次尚无结果缓存。退出位 F5 则是 F4:F5 的尾格。
            // F7:G7 为无关对照。数组声明与普通单元格缓存分开断言。
            let (ar, ac, br, bc, formula) = match (r, c) {
                GROW => (6, 2, 6, 3, "=$M$1:$N$1*2"),
                EXIT => (3, 5, 4, 5, "=$M$1:$M$2*2"),
                CORNER => (6, 5, 6, 6, "=$M$1:$N$1*2"),
                _ => unreachable!(),
            };
            let s = a.wb.fixture_sheet_mut(0);
            s.set(0, 12, number(11.));
            s.set(1, 12, number(12.));
            s.set(0, 13, number(12.));
            if (r, c) == EXIT {
                s.set(r, c, Cell::default());
            }
            s.set(
                ar,
                ac,
                Cell {
                    value: Value::Number(22.),
                    formula: Some(formula.into()),
                },
            );
            s.arrays.push((CellRef::new(ar, ac), (ar, ac, br, bc)));
            assert!(s.authored_input(br, bc).is_none());
            let mut control = a.wb.clone();
            recalc_all_force(&mut control);
            assert_eq!(control.sheet(0).value(br, bc), Value::Number(24.));
        }
        "lease" => {
            let now = a.lock_now();
            a.doc.collab.locks.request(0, r, c, 91, "Member", now);
            assert_eq!(a.lock_holder_on(0, r, c).as_deref(), Some("Member"));
        }
        _ => unreachable!(),
    }
}

#[test]
fn merged_array_or_leased_strips_reject_before_commit_and_outside_corner_stays_independent() {
    let env = fixture("m2-refresh-obstacles");
    let _lang = env.chinese_controls();
    for kind in ["merge", "array", "lease"] {
        for late in [false, true] {
            for point in [GROW, EXIT, CORNER] {
                let (ctx, mut a) = mixed(&env);
                before_with_redo(&mut a);
                if !late {
                    add_obstacle(&mut a, point, kind);
                }
                a.ribbon_action("RefreshImport", &ctx);
                assert!(a.app.csv_job.is_some());
                if late {
                    add_obstacle(&mut a, point, kind);
                }
                if point != CORNER {
                    rejected(&mut a, kind);
                    if kind == "lease" {
                        assert!(a.status.contains("Member"), "{}", a.status);
                        a.doc.collab.locks.release(0, point.0, point.1, 91);
                    } else if late {
                        assert!(a.status.contains("已改变"), "{}", a.status);
                    } else if kind == "merge" {
                        assert!(
                            a.status.contains("合并") || a.status.contains("冲突"),
                            "{}",
                            a.status
                        );
                    } else {
                        assert!(
                            a.status.contains("数组") || a.status.contains("冲突"),
                            "{}",
                            a.status
                        );
                    }
                    redo_control(&mut a);
                } else {
                    let before = a.wb.clone();
                    let depth = a.undo.depth().0;
                    a.finish_csv_probe();
                    assert_eq!(
                        a.undo.depth(),
                        (depth + 1, 0),
                        "{kind} late={late} {}",
                        a.status
                    );
                    assert_eq!((a.wb.sources[0].rows, a.wb.sources[0].cols), (3, 2));
                    assert_eq!(a.wb.sheet(0).formula_of(6, 3), Some("=Report!A3"));
                    assert_eq!(a.wb.sheet(0).formula_of(4, 5), None);
                    assert_eq!(a.wb.sheet(0).value(5, 5), Value::Empty);
                    for undo in [false, true] {
                        if undo {
                            a.do_undo(false);
                            assert_eq!(a.undo.depth(), (depth, 1));
                            assert_eq!(a.wb.sources, before.sources);
                            assert_eq!(a.wb.sheet(0).formula_of(4, 5), Some("=Report!#REF!"));
                        }
                        assert_eq!(a.wb.sheet(0).arrays, before.sheet(0).arrays);
                        assert_eq!(a.wb.sheet(0).merges, before.sheet(0).merges);
                        assert_eq!(a.wb.sheet(0).value(8, 6), Value::Number(777.));
                        if kind == "array" {
                            let mut w = a.wb.clone();
                            recalc_all_force(&mut w);
                            assert_eq!(w.sheet(0).value(6, 6), Value::Number(24.));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn save_to_the_opened_path_retains_999_and_retires_only_proven_link_formulas() {
    let env = fixture("m2-refresh-save");
    let _lang = env.chinese_controls();
    let ctx = egui::Context::default();
    for (grow, replaced) in [(true, false), (false, false), (false, true)] {
        let path = env.path(&format!("source-{grow}-{replaced}.xlsx"));
        let (_, mut seed) = pair(&env);
        for (i, n) in [11., 22., 33.].into_iter().enumerate() {
            seed.wb.fixture_sheet_mut(1).set(i as u32, 0, number(n));
        }
        seed.wb.fixture_sheet_mut(0).set(3, 0, number(999.));
        seed.wb.fixture_sheet_mut(0).set(4, 0, number(777.));
        xlsx::save_atomic(&path, &seed.wb).unwrap();
        drop(seed);
        let mut a = client::open(&path, "04-check");
        assert_eq!(a.wb.path.as_deref(), Some(path.as_path()));
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        assert!(a.net.is_none());
        link(&mut a, &ctx, "Report!A1:A3");
        client::save(&mut a);
        assert!(!a.wb.dirty, "{}", a.status);
        let first = std::fs::read(&path).unwrap();
        binding(&xlsx::load(&path).unwrap(), false, 3, 3);
        shift(&mut a, false, grow, 1);
        if replaced {
            client::type_in(&mut a, 2, 0, "555");
        }
        let before = line(&a.wb, false);
        let mark = (a.doc_gen, a.undo.depth(), a.undo.top_undo_id());
        a.ribbon_action("RefreshImport", &ctx);
        a.finish_csv_probe();
        if grow || replaced {
            assert!(
                a.status.contains(if grow { "A4" } else { "A3" }),
                "{}",
                a.status
            );
            assert_eq!((a.doc_gen, a.undo.depth(), a.undo.top_undo_id()), mark);
            assert_eq!(line(&a.wb, false), before);
        } else {
            assert_eq!(a.undo.depth(), (mark.1.0 + 1, 0));
            expect_line(&a.wb, false, &[11., 33.]);
        }
        assert_eq!(std::fs::read(&path).unwrap(), first);
        assert!(a.wb.dirty); // 即使刷新拒绝，源表结构编辑仍待保存。
        client::save(&mut a);
        assert!(!a.wb.dirty, "{}", a.status);
        assert_ne!(std::fs::read(&path).unwrap(), first);
        let current = line(&a.wb, false);
        drop(a);
        let b = client::open(&path, "04-reopen");
        assert_eq!(b.wb.path.as_deref(), Some(path.as_path()));
        binding(
            &b.wb,
            false,
            if grow || replaced { 3 } else { 2 },
            if grow { 4 } else { 2 },
        );
        let after = line(&b.wb, false);
        assert_eq!(after, current);
        assert_eq!(after[3], (Value::Number(999.), None));
        assert_eq!(after[4], (Value::Number(777.), None));
        if replaced {
            assert_eq!(after[2], (Value::Number(555.), None));
        }
        if !grow && !replaced {
            expect_line(&b.wb, false, &[11., 33.]);
        }
    }
}
