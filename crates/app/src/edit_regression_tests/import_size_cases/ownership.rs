use crate::test_env::FixtureSheets as _;
use super::*;

#[test]
fn manual_csv_replaces_only_the_old_spill_and_keeps_an_explicit_tail_edit() {
    let env = TestEnv::new("manual-csv-spill");
    env.sc("SC_AUTO_SHARE", "0");
    let src = env.path("new-source.csv");
    for (case, body, next, last) in [
        ("simple", "7", Value::Empty, Value::Empty),
        ("edited", "7", Value::Empty, Value::Number(444.)),
        ("new-input", "7\n12", Value::Number(12.), Value::Empty),
    ] {
        for quote in ['"', '＂'] {
            let mut a = local();
            a.wb.fixture_sheet_mut(0)
                .set_with_dynamic_declaration(0, 0, formula("=SEQUENCE(3)"), true);
            a.wb.fixture_sheet_mut(0).set(0, 2, number(40.));
            a.wb.fixture_sheet_mut(0).set(0, 3, formula("=SEQUENCE(2,1,80)"));
            sheetcore::formula::recalc_all_force(&mut a.wb);
            assert!(a.wb.sheet(0).input_state(1, 0).is_spill_tail());
            a.doc.calc.manual_calc = true;
            a.wb.calc_manual = true;
            if case == "edited" {
                a.wb.fixture_sheet_mut(0).set(2, 0, number(444.));
            }
            std::fs::write(&src, body).unwrap();
            import(&mut a, &src, (0, 0), quote);
            let verify = |w: &Workbook| {
                let s = w.sheet(0);
                assert_eq!(s.value(0, 0), Value::Number(7.));
                assert!(!s.is_declared_dynamic_formula(0, 0));
                assert!(!s.spill_shapes.contains_key(&sheetcore::CellRef::new(0, 0)));
                assert_eq!(s.value(1, 0), next, "{case}");
                assert_eq!(s.value(2, 0), last, "{case}");
                assert!(!(1..3).any(|r| s.input_state(r, 0).is_spill_tail()));
                assert_eq!(s.value(1, 3), Value::Number(81.));
                assert_eq!(s.value(0, 2), Value::Number(40.));
            };
            verify(&a.wb);
            let book = env.path(&format!("spill-{case}-{}.xlsx", quote as u32));
            let receipt = xlsx::save_atomic_with_receipt(&book, &a.wb).unwrap();
            receipt.adopt_document(&mut a.wb, &book, true);
            verify(&xlsx::load(&book).unwrap());
            a.do_undo_now(false);
            let s = a.wb.sheet(0);
            assert!(s.is_declared_dynamic_formula(0, 0));
            assert!(s.get(0, 0).unwrap().formula.is_some());
            if case != "edited" {
                assert_eq!(
                    s.spill_shapes.get(&sheetcore::CellRef::new(0, 0)),
                    Some(&(3, 1))
                );
                assert!(s.input_state(2, 0).is_spill_tail());
                assert_eq!(s.value(2, 0), Value::Number(3.));
                let mut w = a.wb.clone();
                sheetcore::formula::recalc_all_force(&mut w);
                assert!(w.sheet(0).input_state(2, 0).is_spill_tail());
                assert_eq!(w.sheet(0).value(2, 0), Value::Number(3.));
            } else {
                assert_eq!(s.value(2, 0), Value::Number(444.));
            }
            a.do_undo_now(true);
            verify(&a.wb);
            sheetcore::formula::recalc_all_force(&mut a.wb);
            verify(&a.wb);
        }
    }
}

#[test]
fn csv_honours_explicit_blanks_and_never_uses_the_ragged_bounding_box_as_array_coverage() {
    let env = TestEnv::new("csv-cse-coverage");
    env.sc("SC_AUTO_SHARE", "0");
    let source = env.path("new.csv");
    for (extra, quote) in [
        (0, '"'),
        (0, '＂'),
        (16_383, '"'),
        (16_384, '"'),
        (16_385, '"'),
        (16_385, '＂'),
    ] {
        for second in ["3", "3,", "3,4"] {
            let mut a = local();
            let s = a.wb.fixture_sheet_mut(0);
            s.set(1, 3, number(11.));
            s.set(1, 4, number(12.));
            s.set(1, 0, formula("=$D$2:$E$2*2"));
            s.arrays.push((sheetcore::CellRef::new(1, 0), (1, 0, 1, 1)));
            sheetcore::formula::recalc_all_force(&mut a.wb);
            let s = a.wb.sheet(0);
            assert_eq!(
                (s.value(1, 0), s.value(1, 1)),
                (Value::Number(22.), Value::Number(24.))
            );
            let arrays = s.arrays.clone();
            let before = (
                a.undo.depth(),
                a.wb.dirty,
                a.doc_gen,
                a.wb.sources.clone(),
                s.cell_version().clone(),
            );
            // Count real fields, including an explicit blank and excluding a
            // missing field. Two equal bounding boxes can have different owners.
            let append = if extra == 0 {
                0
            } else {
                extra - if second == "3" { 3 } else { 4 }
            };
            let mut content = format!("1,2\n{second}\n{}", "7,8\n".repeat(append / 2));
            if append % 2 != 0 {
                content.push_str("9\n");
            }
            std::fs::write(&source, content).unwrap();
            import(&mut a, &source, (0, 0), quote);
            let s = a.wb.sheet(0);
            if second == "3" {
                assert_eq!(
                    s.value(0, 0),
                    Value::Empty,
                    "partial array {extra} {}",
                    a.status
                );
                assert_eq!(s.value(1, 1), Value::Number(24.));
                assert_eq!(s.arrays, arrays);
                assert_eq!(
                    (
                        a.undo.depth(),
                        a.wb.dirty,
                        a.doc_gen,
                        a.wb.sources.clone(),
                        s.cell_version().clone()
                    ),
                    before
                );
                continue;
            }
            assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
            let current = |w: &Workbook| {
                let s = w.sheet(0);
                assert!(s.arrays.is_empty());
                assert_eq!(s.value(1, 0), Value::Number(3.));
                assert_eq!(
                    s.value(1, 1),
                    if second == "3," {
                        Value::Empty
                    } else {
                        Value::Number(4.)
                    }
                );
            };
            sheetcore::formula::recalc_all_force(&mut a.wb);
            current(&a.wb);
            a.do_undo_now(false);
            assert_eq!(a.wb.sheet(0).arrays, arrays);
            sheetcore::formula::recalc_all_force(&mut a.wb);
            assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(24.));
            a.do_undo_now(true);
            sheetcore::formula::recalc_all_force(&mut a.wb);
            current(&a.wb);
            let file = env.path(&format!("replaced-{extra}-{}.xlsx", second.len()));
            xlsx::save_atomic(&file, &a.wb).unwrap();
            current(&xlsx::load(&file).unwrap());
            if quote == '"' {
                env.retain_xlsx(&format!("314-replaced-{extra}-{}", second.len()), &file);
            }
        }
    }
}

#[test]
fn csv_history_restores_explicit_and_inherited_blank_template_styles() {
    let env = TestEnv::new("csv-template-styles");
    env.sc("SC_AUTO_SHARE", "0");
    let csv = env.path("new.csv");
    for n in [1_u32, 16_384, 16_385] {
        std::fs::write(&csv, "7\n".repeat(n as usize)).unwrap();
        for case in ["cell", "row", "col", "explicit-zero", "neighbor"] {
            let mut a = local();
            let id = a.wb.styles.intern(sheetcore::style::CellStyle {
                bold: true,
                locked: false,
                ..Default::default()
            });
            let s = a.wb.fixture_sheet_mut(0);
            let r = n - 1;
            match case {
                "row" => s.set_row_style(r, id),
                "col" => s.set_col_style(0, id),
                "explicit-zero" => {
                    s.set_col_style(0, id);
                    s.set_style(r, 0, 0);
                }
                "neighbor" => {
                    s.set_style(r, 0, id);
                    s.set(r, 1, number(5.));
                }
                _ => s.set_style(r, 0, id),
            }
            let snapshot = |w: &Workbook| {
                let s = w.sheet(0);
                let style = w.styles.get(s.style_of(r, 0));
                (
                    s.explicit_style_of(r, 0),
                    style.bold,
                    style.locked,
                    s.value(r, 1),
                )
            };
            let before = snapshot(&a.wb);
            assert_eq!(before.1, case != "explicit-zero");
            import(&mut a, &csv, (0, 0), '"');
            assert_eq!(a.wb.sheet(0).value(r, 0), Value::Number(7.));
            let after = snapshot(&a.wb);
            assert_eq!(a.undo.depth(), (1, 0), "{case} {n} {}", a.status);
            a.do_undo_now(false);
            assert_eq!(a.wb.sheet(0).value(r, 0), Value::Empty);
            assert_eq!(snapshot(&a.wb), before, "undo {case} {n}");
            a.do_undo_now(true);
            assert_eq!(a.wb.sheet(0).value(r, 0), Value::Number(7.));
            assert_eq!(snapshot(&a.wb), after, "redo {case} {n}");
            a.do_undo_now(false);
            assert_eq!(snapshot(&a.wb), before);
        }
    }
}

#[test]
fn csv_derived_formats_can_restore_axis_inheritance_after_saving() {
    let env = TestEnv::new("csv-style-owner");
    env.sc("SC_AUTO_SHARE", "0");
    let file = env.path("derived.csv");
    for size in [2_u32, 16_384, 16_385] {
        for quote in ['"', '＂'] {
            let mut a = local();
            let base = a.wb.styles.intern(sheetcore::style::CellStyle {
                bold: true,
                locked: false,
                ..Default::default()
            });
            a.wb.fixture_sheet_mut(0).set_col_style(0, base);
            std::fs::write(
                &file,
                format!("25%\n2025-03-14\n{}", "77\n".repeat((size - 2) as usize)),
            )
            .unwrap();
            let inspect = |w: &Workbook, applied: bool| {
                let s = w.sheet(0);
                for r in [0, 1] {
                    let st = w.styles.get(s.style_of(r, 0));
                    assert!(st.bold && !st.locked);
                    assert_eq!(s.explicit_style_of(r, 0).is_some(), applied, "{r} {size}");
                    if !applied {
                        assert_eq!(s.value(r, 0), Value::Empty);
                        assert_eq!(s.style_of(r, 0), s.style_of(size + 1, 0));
                    } else if r == 0 {
                        assert_eq!(s.value(r, 0), Value::Number(0.25));
                        assert!(st.format.contains('%'));
                    } else {
                        assert!(matches!(s.value(r, 0), Value::Number(n) if n==45730.));
                        assert!(st.format.to_ascii_lowercase().contains('y'));
                    }
                }
            };
            inspect(&a.wb, false);
            import(&mut a, &file, (0, 0), quote);
            assert_eq!(a.undo.depth(), (1, 0), "{size} {}", a.status);
            let dest = env.path(&format!("styled-{size}-{}.xlsx", quote as u32));
            for expected in [true, false, true, false] {
                inspect(&a.wb, expected);
                let receipt = xlsx::save_atomic_with_receipt(&dest, &a.wb).unwrap();
                receipt.adopt_document(&mut a.wb, &dest, true);
                inspect(&xlsx::load(&dest).unwrap(), expected);
                a.do_undo_now(!expected);
            }
            inspect(&a.wb, true);
        }
    }
}

#[test]
fn csv_rejects_an_array_edge_even_before_the_first_recalculation_after_open() {
    let env = TestEnv::new("csv-one-array-edge");
    env.sc("SC_AUTO_SHARE", "0");
    let blank = env.path("pair.xlsx");
    let src = env.path("single.csv");
    let mut seed = Workbook::new_blank();
    let s = seed.fixture_sheet_mut(0);
    s.set(0, 0, formula("={11,12}"));
    s.arrays.push((sheetcore::CellRef::new(0, 0), (0, 0, 0, 1)));
    sheetcore::formula::recalc_all_force(&mut seed);
    xlsx::save_atomic(&blank, &seed).unwrap();
    let expected = seed.sheet(0).arrays.clone();
    let check = |w: &Workbook| {
        let s = w.sheet(0);
        assert_eq!(
            (s.value(0, 0), s.value(0, 1)),
            (Value::Number(11.), Value::Number(12.))
        );
        assert_eq!(s.arrays, expected);
        assert!(s.get(0, 0).unwrap().formula.is_some());
        assert_eq!(s.value(1, 0), Value::Empty);
        assert_eq!(s.value(1, 1), Value::Empty);
    };
    check(&seed);
    for n in [1, 16_384, 16_385] {
        std::fs::write(&src, "75\n".repeat(n)).unwrap();
        for col in [0, 1] {
            let mut a = local();
            a.wb = xlsx::load(&blank).unwrap();
            check(&a.wb);
            let before = (
                a.undo.depth(),
                a.doc_gen,
                a.wb.dirty,
                a.wb.sources.clone(),
                a.wb.sheet(0).cell_version().clone(),
            );
            import(&mut a, &src, (0, col), '"');
            assert_eq!(
                (
                    a.undo.depth(),
                    a.doc_gen,
                    a.wb.dirty,
                    a.wb.sources.clone(),
                    a.wb.sheet(0).cell_version().clone()
                ),
                before,
                "column {col} n={n} {}",
                a.status,
            );
            check(&a.wb);
            if n > 1 {
                assert_eq!(a.wb.sheet(0).value(n as u32 - 1, col), Value::Empty);
            }
            let out = env.path(&format!("unchanged-{n}-{col}.xlsx"));
            xlsx::save_atomic(&out, &a.wb).unwrap();
            check(&xlsx::load(&out).unwrap());
            env.retain_xlsx(&format!("314-kept-{n}-{col}"), &out);
            sheetcore::formula::recalc_all_force(&mut a.wb);
            check(&a.wb);
        }
    }
}

#[test]
fn manual_csv_retires_a_spill_on_both_peers_without_fabricating_saved_tail_inputs() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use sheetcore::formula::recalc_all_force;
    let env = TestEnv::new("manual-csv-room");
    let path = env.path("room.csv");
    std::fs::write(&path, "31").unwrap();
    for quote in ['"', '＂'] {
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |w| {
            w.fixture_sheet_mut(0)
                .set_with_dynamic_declaration(0, 2, formula("=SEQUENCE(3)"), true);
            recalc_all_force(w);
        });
        for a in [&mut host, &mut guest] {
            a.doc.calc.manual_calc = true;
            a.wb.calc_manual = true;
            a.workspace.show_start = false;
            a.workspace.has_open_workbook = true;
            a.app.autosave = false;
            a.app.prefs.autorecover = false;
            recalc_all_force(&mut a.wb);
            assert_eq!(a.wb.sheet(0).value(2, 2), Value::Number(3.));
            assert!(a.wb.sheet(0).input_state(2, 2).is_spill_tail());
        }
        let before = host.undo.depth();
        import(&mut host, &path, (0, 2), quote);
        assert_eq!(host.undo.depth().0, before.0 + 1, "{}", host.status);
        for round in 0..3 {
            let replaced = round != 1;
            if round > 0 {
                assert!(host.apply_undo(replaced), "{}", host.status);
            }
            until(&mut host, &mut guest, |_, peer| {
                let sh = peer.wb.sheet(0);
                if replaced {
                    sh.value(0, 2) == Value::Number(31.)
                } else {
                    sh.get(0, 2)
                        .is_some_and(|v| v.formula.as_deref() == Some("=SEQUENCE(3)"))
                }
            });
            for (side, a) in [&host, &guest].into_iter().enumerate() {
                let check = |w: &Workbook| {
                    let s = w.sheet(0);
                    assert_eq!(s.value(0, 0), Value::Number(2.));
                    assert_eq!(
                        s.value(0, 2),
                        Value::Number(if replaced { 31. } else { 1. })
                    );
                    for r in 1..=2 {
                        assert_eq!(
                            s.value(r, 2),
                            if replaced {
                                Value::Empty
                            } else {
                                Value::Number(f64::from(r + 1))
                            },
                            "peer {side} round {round}"
                        );
                        assert_eq!(s.input_state(r, 2).is_spill_tail(), !replaced);
                        assert!(s.authored_input(r, 2).is_none());
                    }
                    if replaced {
                        assert!(!s.is_declared_dynamic_formula(0, 2));
                    }
                };
                if replaced {
                    check(&a.wb);
                }
                let mut w = a.wb.clone();
                if !replaced {
                    recalc_all_force(&mut w);
                }
                check(&w);
                let file = env.path(&format!("snap-{}-{side}-{round}.xlsx", quote as u32));
                xlsx::save_atomic(&file, &w).unwrap();
                check(&xlsx::load(&file).unwrap());
            }
        }
    }
}

#[test]
fn import_rechecks_changed_spill_dimensions_and_rebases_only_foreign_inputs() {
    let env = TestEnv::new("csv-late-owner");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("source.csv");
    std::fs::write(&path, "33").unwrap();
    for case in ["resize", "same-shape", "tail-edit", "unrelated"] {
        let mut a = local();
        let s = a.wb.fixture_sheet_mut(0);
        s.set(0, 1, number(2.));
        s.set(0, 2, number(1.));
        s.set_with_dynamic_declaration(0, 0, formula("=SEQUENCE(B1,1,C1)"), true);
        sheetcore::formula::recalc_all_force(&mut a.wb);
        assert_eq!(a.wb.sheet(0).value(1, 0), Value::Number(2.));
        let depth = a.undo.depth();
        a.sel = (0, 0);
        a.sel_end = a.sel;
        a.import_csv_choice(&path, ',', false, None, '"', &[]);
        assert!(a.app.csv_job.is_some());
        let s = a.wb.fixture_sheet_mut(0);
        match case {
            "resize" => s.set(0, 1, number(3.)),
            "same-shape" => s.set(0, 2, number(10.)),
            "tail-edit" => s.set(1, 0, number(444.)),
            _ => s.set_with_dynamic_declaration(0, 4, formula("=SEQUENCE(2,1,80)"), true),
        }
        if case != "tail-edit" {
            sheetcore::formula::recalc_all_force(&mut a.wb);
        }
        a.doc.calc.manual_calc = true;
        a.wb.calc_manual = true;
        a.finish_csv_probe();
        let s = a.wb.sheet(0);
        if case == "resize" {
            assert_eq!(a.undo.depth(), depth);
            assert!(a.wb.sources.is_empty());
            assert_eq!(s.value(2, 0), Value::Number(3.));
            assert!(s.input_state(2, 0).is_spill_tail());
            assert!(s.is_declared_dynamic_formula(0, 0));
            continue;
        }
        assert_eq!(a.undo.depth(), (depth.0 + 1, 0), "{case}: {}", a.status);
        assert_eq!(s.value(0, 0), Value::Number(33.));
        assert!(!s.is_declared_dynamic_formula(0, 0));
        assert!(!s.input_state(1, 0).is_spill_tail());
        assert_eq!(
            s.value(1, 0),
            if case == "tail-edit" {
                Value::Number(444.)
            } else {
                Value::Empty
            }
        );
        if case == "unrelated" {
            assert!(s.is_declared_dynamic_formula(0, 4));
            assert!(s.input_state(1, 4).is_spill_tail());
            assert_eq!(s.value(1, 4), Value::Number(81.));
        }
        if case == "same-shape" {
            assert_eq!(s.value(0, 2), Value::Number(10.));
        }
    }
}

#[test]
fn import_does_not_orphan_a_late_run_or_reject_it_in_a_ragged_hole() {
    use sheetcore::richtext::RichRun;
    let env = TestEnv::new("csv-late-rich");
    env.sc("SC_AUTO_SHARE", "0");
    let src = env.path("rich.csv");
    for extra in [0, 16_385] {
        std::fs::write(&src, format!("12,13\n14\n{}", "7\n".repeat(extra))).unwrap();
        for pos in [(0, 0), (1, 1)] {
            let mut a = local();
            a.wb.fixture_sheet_mut(0).set(pos.0, pos.1, text("旧值"));
            a.sel = (0, 0);
            a.sel_end = a.sel;
            let depth = a.undo.depth();
            a.import_csv_choice(&src, ',', false, None, '"', &[]);
            assert!(a.app.csv_job.is_some());
            let runs = vec![
                RichRun {
                    bold: true,
                    ..RichRun::plain("旧")
                },
                RichRun::plain("值"),
            ];
            let s = a.wb.fixture_sheet_mut(0);
            s.rich.insert(pos, runs.clone());
            s.rich_dirty = true;
            a.finish_csv_probe();
            let check = |w: &Workbook| {
                assert_eq!(w.sheet(0).value(pos.0, pos.1), Value::Text("旧值".into()));
                assert_eq!(w.sheet(0).rich.get(&pos), Some(&runs));
            };
            check(&a.wb);
            if pos == (0, 0) {
                assert_eq!(a.undo.depth(), depth);
                assert!(a.wb.sources.is_empty());
                assert_eq!(a.wb.sheet(0).value(1, 0), Value::Empty);
                continue;
            }
            assert_eq!(a.undo.depth().0, depth.0 + 1, "{}", a.status);
            assert_eq!(a.wb.sheet(0).value(1, 0), Value::Number(14.));
            let out = env.path(&format!("kept-{extra}.xlsx"));
            xlsx::save_atomic(&out, &a.wb).unwrap();
            check(&xlsx::load(&out).unwrap());
            a.do_undo_now(false);
            check(&a.wb);
            a.do_undo_now(true);
            check(&a.wb);
        }
    }
}

#[test]
fn fixed_csv_room_keeps_partial_import_and_undo_atomic_on_both_peers() {
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use sheetcore::{CellRef, formula::recalc_all_force};
    let env = TestEnv::new("csv-array-room");
    let src = env.path("source.csv");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |w| {
        let s = w.fixture_sheet_mut(0);
        s.set(0, 2, formula("=SEQUENCE(2)"));
        s.arrays.push((CellRef::new(0, 2), (0, 2, 1, 2)));
        recalc_all_force(w);
    });
    for a in [&mut host, &mut guest] {
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
    }
    let before = host.undo.depth();
    std::fs::write(&src, "7").unwrap();
    import(&mut host, &src, (0, 2), '"');
    assert_eq!(before, host.undo.depth());
    assert!(host.wb.sources.is_empty());
    let original = |a: &SheetApp| {
        a.wb.sheet(0).arrays == [(CellRef::new(0, 2), (0, 2, 1, 2))]
            && a.wb.sheet(0).formula_of(0, 2) == Some("=SEQUENCE(2)")
    };
    assert!(original(&host) && original(&guest));
    let replaced = |a: &SheetApp| {
        let s = a.wb.sheet(0);
        s.arrays.is_empty()
            && s.value(0, 2) == Value::Number(7.)
            && s.value(1, 2) == Value::Number(8.)
            && !s.input_state(1, 2).is_spill_tail()
    };
    std::fs::write(&src, "7\n8").unwrap();
    import(&mut host, &src, (0, 2), '"');
    assert_eq!(before.0 + 1, host.undo.depth().0, "{}", host.status);
    for round in 0..3 {
        if round > 0 {
            let history = host.undo.depth();
            host.doc.collab.room_lost = true;
            assert!(!host.apply_undo(round == 2));
            assert_eq!(host.undo.depth(), history);
            assert!(if round == 2 {
                original(&host)
            } else {
                replaced(&host)
            });
            host.doc.collab.room_lost = false;
            assert!(host.apply_undo(round == 2), "{}", host.status);
        }
        let inspect = |a: &SheetApp| {
            let s = a.wb.sheet(0);
            (
                s.arrays.to_vec(),
                s.get(0, 2).map(|cell| cell.into_owned()),
                s.value(1, 2),
                s.input_state(1, 2).is_spill_tail(),
            )
        };
        let matches = |a: &SheetApp| if round == 1 { original(a) } else { replaced(a) };
        assert!(matches(&host), "round {round} host {:?}", inspect(&host));
        let start = std::time::Instant::now();
        until(&mut host, &mut guest, |h, g| {
            assert!(
                start.elapsed().as_secs() < 9,
                "round {round} host {:?}, guest {:?}, H={} G={}",
                inspect(h),
                inspect(g),
                h.status,
                g.status,
            );
            matches(h) && matches(g)
        });
        for a in [&host, &guest] {
            let mut w = a.wb.clone();
            recalc_all_force(&mut w);
            assert_eq!(
                w.sheet(0).value(1, 2),
                Value::Number(if round == 1 { 2. } else { 8. })
            );
            assert_eq!(w.sheet(0).input_state(1, 2).is_spill_tail(), round == 1);
        }
    }
}
