use super::*;
use sheetcore::model::CellRef;

// The ordinary formula comes from LinkSheet. CSV supplies a literal at C2.
#[cfg(test)]
fn registered_formula_and_csv(env: &TestEnv) -> (egui::Context, Box<SheetApp>, Box<SheetApp>) {
    use crate::document_tests::sharing_fixes_tests::connect_shared_drive_delegated_pair;
    let (ctx, mut seed) = pair(env);
    seed.wb.fixture_sheet_mut(1).set(0, 0, number(7.));
    add_link(&mut seed, &ctx, (0, 2), "Report!A1");
    let file = env.path("value.csv");
    std::fs::write(&file, "8").unwrap();
    seed.sel = (1, 2);
    seed.sel_end = seed.sel;
    seed.import_csv_choice(&file, ',', false, None, '"', &[]);
    seed.finish_csv_probe();
    assert_eq!(seed.wb.sources.len(), 2, "{}", seed.status);
    assert_eq!(seed.wb.sheet(0).formula_of(0, 2), Some("=Report!A1"));
    assert_eq!(seed.wb.sheet(0).value(1, 2), Value::Number(8.));
    // The registered outputs have since been replaced by a fixed two-cell array.
    let s = seed.wb.fixture_sheet_mut(0);
    s.set(1, 2, Cell::default());
    s.set(0, 3, number(11.));
    s.set(1, 3, number(12.));
    s.set(
        0,
        2,
        Cell {
            formula: Some("=$D$1:$D$2*2".into()),
            value: Value::Empty,
        },
    );
    s.arrays.push((CellRef::new(0, 2), (0, 2, 1, 2)));
    recalc_all_force(&mut seed.wb);
    let (_, mut h, mut g) =
        connect_shared_drive_delegated_pair(env, "mixed-cse.xlsx", seed.wb.clone());
    drop(seed);
    for a in [&mut *h, &mut *g] {
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        assert_eq!(a.sheet_idx, 0);
        assert_eq!(a.wb.sheet(0).name, "Data");
        assert_eq!(a.wb.sheet(1).name, "Report");
        assert_eq!(a.wb.sources.len(), 2);
        for (r, internal) in [(0, true), (1, false)] {
            assert!(a.wb.sources.iter().any(|src| {
                src.at == (r, 2) && (src.rows, src.cols) == (1, 1)
                    && if internal {
                        matches!(&src.kind, Kind::Internal { sheet, rect } if sheet == "Report" && *rect == (0, 0, 0, 0))
                    } else {
                        matches!(&src.kind, Kind::Csv { .. })
                    }
            }));
        }
        // Opening may leave valid OOXML array caches unclassified until F9.
        recalc_all_force(&mut a.wb);
        assert!(
            matches_dual_cse(&a.wb, true),
            "baseline: {:?}",
            inspect_dual_cse(&a.wb)
        );
    }
    (ctx, h, g)
}

#[cfg(test)]
fn inspect_dual_cse(w: &Workbook) -> (usize, Option<&str>, Value, Option<&str>, Value, bool) {
    let s = w.sheet(0);
    (
        s.arrays.len(),
        s.formula_of(0, 2),
        s.value(0, 2),
        s.formula_of(1, 2),
        s.value(1, 2),
        s.input_state(1, 2).is_spill_tail(),
    )
}

#[cfg(test)]
fn matches_dual_cse(w: &Workbook, original: bool) -> bool {
    let s = w.sheet(0);
    let (count, f1, v1, f2, v2, tail) = inspect_dual_cse(w);
    f2.is_none()
        && if original {
            count == 1
                && s.arrays == [(CellRef::new(0, 2), (0, 2, 1, 2))]
                && f1 == Some("=$D$1:$D$2*2")
                && (v1, v2) == (Value::Number(22.), Value::Number(24.))
                && tail
                && s.authored_input(1, 2).is_none()
        } else {
            count == 0
                && f1 == Some("=Report!A1")
                && (v1, v2) == (Value::Number(7.), Value::Number(8.))
                && !tail
                && s.authored_input(1, 2)
                    .is_some_and(|cell| cell.value == Value::Number(8.) && cell.formula.is_none())
        }
}

#[test]
fn fixed_array_dual_refresh_preserves_formula_and_literal_across_room_history() {
    let env = TestEnv::new("m2-dual-array-room");
    let (ctx, mut h, mut g) = registered_formula_and_csv(&env);
    let depth = h.undo.depth().0;
    let old_bindings = h.wb.sources.clone();
    h.ribbon_action("RefreshImport", &ctx);
    assert!(h.app.csv_job.is_some(), "{}", h.status);
    h.finish_csv_probe();
    for round in 0..3 {
        let original = round == 1;
        if round > 0 {
            assert!(h.apply_undo(round == 2), "round {round} {}", h.status);
        }
        let start = std::time::Instant::now();
        loop {
            for a in [&mut *h, &mut *g] {
                a.drain_collab_outbox_frame();
                a.poll_net();
                a.sync_history();
            }
            assert!(h.net.is_some() && g.net.is_some());
            if h.doc.collab.outbox.is_empty()
                && g.doc.collab.outbox.is_empty()
                && matches_dual_cse(&h.wb, original)
                && matches_dual_cse(&g.wb, original)
            {
                break;
            }
            assert!(
                start.elapsed().as_secs() < 9,
                "round {round} H={:?} {} G={:?} {}",
                inspect_dual_cse(&h.wb),
                h.status,
                inspect_dual_cse(&g.wb),
                g.status
            );
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        assert_eq!(
            h.undo.depth(),
            if original { (depth, 1) } else { (depth + 1, 0) }
        );
        assert_eq!(h.wb.sources, old_bindings);
        for a in [&h, &g] {
            let mut forced = a.wb.clone();
            recalc_all_force(&mut forced);
            assert!(
                matches_dual_cse(&forced, original),
                "round {round} after recalc: {:?}",
                inspect_dual_cse(&forced)
            );
        }
    }
    // Preserve the two live observations above. This is a separate core save on a fresh path.
    let mut disk = reopen(&env, "mixed-after-redo.xlsx", &h.wb);
    recalc_all_force(&mut disk);
    assert!(
        matches_dual_cse(&disk, false),
        "{:?}",
        inspect_dual_cse(&disk)
    );
    g.leave_session();
    h.leave_session();
}

#[test]
fn fixed_array_dual_refresh_rejects_disconnected_undo_before_popping_history() {
    let env = TestEnv::new("m2-dual-array-disconnected");
    let _lang = env.chinese_controls();
    let (ctx, mut h, mut g) = registered_formula_and_csv(&env);
    let depth = g.undo.depth().0;
    g.ribbon_action("RefreshImport", &ctx);
    assert!(g.app.csv_job.is_some(), "{}", g.status);
    g.finish_csv_probe();
    // Wait for local acceptance and outgoing drain. Require the same inputs at both ends.
    let start = std::time::Instant::now();
    loop {
        for a in [&mut *h, &mut *g] {
            a.drain_collab_outbox_frame();
            a.poll_net();
            a.sync_history();
        }
        if g.doc.collab.outbox.is_empty()
            && g.undo.depth() == (depth + 1, 0)
            && matches_dual_cse(&g.wb, false)
            && matches_dual_cse(&h.wb, false)
        {
            break;
        }
        assert!(
            start.elapsed().as_secs() < 9,
            "H={:?} {} G={:?} {}",
            inspect_dual_cse(&h.wb),
            h.status,
            inspect_dual_cse(&g.wb),
            g.status
        );
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
    // The disconnect is a controlled fixture state, not a network timing assertion.
    g.net.as_ref().unwrap().disconnect_socket_for_test();
    g.doc.collab.room_lost = true;
    assert!(g.doc.collab.outbox.is_empty());
    let before = (g.doc_gen, g.wb.dirty, g.undo.depth(), g.undo.top_undo_id());
    let version = g.wb.sheet(0).cell_version().clone();
    let bindings = g.wb.sources.clone();
    assert!(!g.apply_undo(false), "{}", g.status);
    assert_eq!(
        (g.doc_gen, g.wb.dirty, g.undo.depth(), g.undo.top_undo_id()),
        before
    );
    assert_eq!(g.wb.sheet(0).cell_version(), &version);
    assert!(matches_dual_cse(&g.wb, false));
    assert_eq!(g.wb.sources, bindings);
    assert!(g.doc.collab.outbox.is_empty());
    assert!(
        g.status.contains("中断") || g.status.contains("断开") || g.status.contains("重连"),
        "{}",
        g.status
    );
    g.leave_session();
    h.leave_session();
}

#[test]
fn array_coverage_unions_only_successful_sources_and_counts_existing_tail_retirement() {
    let env = fixture("m2-refresh-array-coverage");
    let _lang = env.chinese_controls();
    for case in ["two", "blank", "retire", "repeat", "broken"] {
        let (ctx, mut a) = pair(&env);
        let files = [env.path("left.csv"), env.path("right.csv")];
        let sources = if case == "retire" { 1usize } else { 2 };
        for (i, path) in files.iter().enumerate().take(sources) {
            let cell = (0, if case == "repeat" { 0 } else { i as u32 });
            std::fs::write(path, if case == "retire" { "1,2" } else { "1" }).unwrap();
            a.sel = cell;
            a.sel_end = cell;
            a.import_csv_choice(path, ',', false, None, '"', &[]);
            a.finish_csv_probe();
            assert_eq!(a.wb.sources.len(), i + 1, "{}", a.status);
            assert_eq!(a.wb.sources[i].at, cell);
            assert_eq!(
                (a.wb.sources[i].rows, a.wb.sources[i].cols),
                if case == "retire" { (1, 2) } else { (1, 1) }
            );
        }
        // 既有来源之上建立一个不可拆分的传统数组。这里直接布置模型，刷新用应用入口。
        let s = a.wb.fixture_sheet_mut(0);
        s.set(0, 1, Cell::default());
        s.set(0, 3, number(11.));
        s.set(0, 4, number(12.));
        s.set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=$D$1:$E$1*2".into()),
            },
        );
        s.arrays.push((CellRef::new(0, 0), (0, 0, 0, 1)));
        recalc_all_force(&mut a.wb);
        let check_before = |w: &Workbook| {
            let s = w.sheet(0);
            assert_eq!(s.arrays, [(CellRef::new(0, 0), (0, 0, 0, 1))]);
            assert_eq!(s.formula_of(0, 0), Some("=$D$1:$E$1*2"));
            assert_eq!(
                (s.value(0, 0), s.value(0, 1)),
                (Value::Number(22.), Value::Number(24.))
            );
        };
        check_before(&a.wb);
        let bindings = a.wb.sources.clone();
        let mark = (a.wb.dirty, a.doc_gen, a.undo.depth(), a.undo.top_undo_id());
        let version = a.wb.sheet(0).cell_version().clone();
        std::fs::write(&files[0], "3").unwrap();
        let second = match case {
            "broken" => "\"unclosed",
            "blank" => "\"\"",
            _ => "4",
        };
        if sources == 2 {
            std::fs::write(&files[1], second).unwrap();
        }
        a.ribbon_action("RefreshImport", &ctx);
        assert!(a.app.csv_job.is_some());
        a.finish_csv_probe();
        if matches!(case, "broken" | "repeat") {
            // 来源失败不能替第一份 A1 补齐 B1；两个成功来源都到 A1 同样不算完整。
            assert!(a.status.contains("数组"), "{case}: {}", a.status);
            assert_eq!(
                (a.wb.dirty, a.doc_gen, a.undo.depth(), a.undo.top_undo_id()),
                mark
            );
            assert_eq!(a.wb.sheet(0).cell_version(), &version);
            assert_eq!(a.wb.sources, bindings);
            check_before(&a.wb);
            continue;
        }
        let check_after = |w: &Workbook| {
            let s = w.sheet(0);
            assert!(s.arrays.is_empty());
            assert!(s.formula_of(0, 0).is_none());
            assert_eq!(s.value(0, 0), Value::Number(3.));
            assert_eq!(
                s.value(0, 1),
                if case == "two" {
                    Value::Number(4.)
                } else {
                    Value::Empty
                }
            );
            assert_eq!(w.sources.len(), sources);
            assert!(w.sources.iter().all(|src| (src.rows, src.cols) == (1, 1)));
        };
        assert_eq!(a.undo.depth(), (mark.2.0 + 1, 0), "{case}: {}", a.status);
        recalc_all_force(&mut a.wb);
        check_after(&a.wb);
        a.do_undo(false);
        recalc_all_force(&mut a.wb);
        check_before(&a.wb);
        assert_eq!(a.wb.sources, bindings);
        a.do_undo(true);
        recalc_all_force(&mut a.wb);
        check_after(&a.wb);
        check_after(&reopen(&env, &format!("union-{case}.xlsx"), &a.wb));
    }
}
