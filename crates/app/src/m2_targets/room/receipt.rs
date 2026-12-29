//! 以现有同文件双端夹具开表，普通保存线程覆盖自己的合成原路径，登记主端和接收端版本。
use super::*;
use sheetcore::{dv::DvStyle, sort_filter::Filter};

#[cfg(test)]
fn visible_result(w: &Workbook, edited: bool, erased: bool) {
    grouped::check_amounts(w, if edited { 88. } else { 1. }, 1.);
    assert_eq!(w.sheet(1).dv.len(), 1);
    assert_eq!(w.sheet(1).dv[0].error_style, DvStyle::Stop);
    assert!(w.sheet(1).hidden_rows.contains(&1));
    assert!(!w.sheet(1).hidden_rows.contains(&2));
    borders(w, false, erased);
}

#[test]
fn grouped_filtered_entry_and_opposing_edge_converge_save_and_undo_in_order() {
    let env = TestEnv::new("m2-group-save-room");
    let (ctx, mut h, mut g) = connected(&env, |w| {
        seed_edges(w, false);
        for si in 0..2 {
            let s = w.fixture_sheet_mut(si);
            s.set(
                0,
                0,
                Cell {
                    value: Value::Text("Value".into()),
                    formula: None,
                },
            );
            s.set(1, 0, number(1.));
            s.set(2, 0, number(2.));
            s.set(
                1,
                1,
                Cell {
                    value: Value::Text("Hidden".into()),
                    formula: None,
                },
            );
            s.set(
                2,
                1,
                Cell {
                    value: Value::Text("Show".into()),
                    formula: None,
                },
            );
        }
        let s = w.fixture_sheet_mut(1);
        grouped::limit(s, DvStyle::Stop);
        let mut f = Filter::new(0, 0, 2, 1);
        f.allows
            .insert(1, std::iter::once("Show".to_owned()).collect());
        s.hidden_rows = f.hidden_rows(s).into();
        s.filter = Some(f);
        s.filter_dirty = true;
    });
    let path = env.path("pair.xlsx");
    assert_eq!(h.wb.path.as_deref(), Some(path.as_path()));
    let prior =
        h.wb.package_digest_for_current_path()
            .expect("original package receipt");
    assert_eq!(g.wb.package_digest_for_current_path(), Some(prior));
    visible_result(&h.wb, false, false);
    visible_result(&g.wb, false, false);
    select_all_sheets(&mut h, &ctx);
    h.sel = (1, 0);
    h.sel_end = h.sel;
    let depth = h.undo.depth().0;
    assert!(grouped::input(&mut h, "88"), "{}", h.status);
    settle(&mut h, &mut g, "A2 on primary only", |w| {
        w.sheet(0).value(1, 0) == Value::Number(88.)
    });
    for w in [&h.wb, &g.wb] {
        visible_result(w, true, false);
    }
    assert_eq!(h.undo.depth(), (depth + 1, 0));
    assert_eq!(h.interaction.selected_sheets.len(), 2);
    let hit = BorderHit {
        row: 0,
        col: 0,
        side: Some(1),
    };
    h.paint_border_drag(hit, hit, BorderBrush::Erase);
    settle(&mut h, &mut g, "other B1 left", |w| {
        line_style(w, 1, 1, 0) == 0 && (0..2).all(|si| line_style(w, si, 0, 1) == 0)
    });
    for w in [&h.wb, &g.wb] {
        visible_result(w, true, true);
    }
    assert_eq!(h.undo.depth(), (depth + 2, 0));
    assert!(h.wb.dirty);
    assert!(
        g.host_receipt_covers_workbook(),
        "the remote brush changed only cell styles"
    );
    let disk = save_and_check_receipt(&path, &mut h, &mut g, prior, true);
    visible_result(&disk, true, true);
    h.do_undo(false);
    settle(&mut h, &mut g, "undo shared edge", |w| {
        line_style(w, 1, 1, 0) == 2 && (0..2).all(|si| line_style(w, si, 0, 1) == 2)
    });
    for w in [&h.wb, &g.wb] {
        visible_result(w, true, false);
    }
    h.do_undo(false);
    settle(&mut h, &mut g, "undo A2", |w| {
        w.sheet(0).value(1, 0) == Value::Number(1.)
    });
    for w in [&h.wb, &g.wb] {
        visible_result(w, false, false);
    }
    assert_eq!(h.undo.depth(), (depth, 2));
    // 未再次保存，刚才落盘的值与边框仍在。
    visible_result(&xlsx::load(&path).unwrap(), true, true);
    g.leave_session();
    h.leave_session();
}

#[test]
fn grouped_guest_stale_secondary_never_changes_the_primary_after_host_rejection() {
    let env = TestEnv::new("m2-guest-stale");
    let (ctx, mut h, mut g) = connected(&env, |w| {
        for si in 0..2 {
            w.fixture_sheet_mut(si).set(1, 0, number(1.));
            w.fixture_sheet_mut(si).set(2, 0, number(2.));
        }
    });
    select_all_sheets(&mut g, &ctx);
    g.sel = (1, 0);
    g.sel_end = g.sel;
    let depth = g.undo.depth();
    assert!(grouped::input(&mut g, "4"), "{}", g.status);
    assert!(g.last_forward_paste_tx().is_some(), "{}", g.status);
    settle(&mut h, &mut g, "guest A2", |w| {
        (0..2).all(|si| w.sheet(si).value(1, 0) == Value::Number(4.))
    });
    grouped::check_amounts(&h.wb, 4., 4.);
    assert_eq!(g.undo.depth(), (depth.0 + 1, 0));
    g.do_undo(false);
    settle(&mut h, &mut g, "undo guest A2", |w| {
        (0..2).all(|si| w.sheet(si).value(1, 0) == Value::Number(1.))
    });
    grouped::check_amounts(&h.wb, 1., 1.);
    assert_eq!(g.undo.depth(), (depth.0, 1));
    assert!(h.switch_sheet_view(1));
    h.sel = (1, 0);
    h.sel_end = h.sel;
    if g.interaction.selected_sheets.len() != 2 {
        select_all_sheets(&mut g, &ctx);
    }
    g.sel = (1, 0);
    g.sel_end = g.sel;
    // Host edits just the secondary. Submit from the guest before its next UI poll.
    assert!(grouped::input(&mut h, "99"));
    h.drain_collab_outbox_frame();
    grouped::check_amounts(&g.wb, 1., 1.);
    let submitted = g.undo.depth().0;
    assert!(grouped::input(&mut g, "7"), "{}", g.status);
    assert!(g.last_forward_paste_tx().is_some());
    grouped::check_amounts(&g.wb, 1., 1.);
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        h.poll_net();
        g.poll_net();
        h.poll_queued_paste();
        g.poll_queued_paste();
        if g.doc
            .collab
            .shift_intro
            .conditional_queue
            .front()
            .is_some_and(|q| q.test_state().starts_with("Conflict("))
            && g.wb.sheet(1).value(1, 0) == Value::Number(99.)
        {
            break;
        }
        assert!(
            Instant::now() < until,
            "host={},guest={},queue={:?}",
            h.status,
            g.status,
            g.doc
                .collab
                .shift_intro
                .conditional_queue
                .front()
                .map(|q| q.test_state())
        );
        std::thread::sleep(Duration::from_millis(4));
    }
    assert_eq!(g.undo.depth().0, submitted);
    grouped::check_amounts(&h.wb, 1., 99.);
    grouped::check_amounts(&g.wb, 1., 99.);
    g.leave_session();
    h.leave_session();
}

#[cfg(test)]
fn save_and_check_receipt(
    path: &std::path::Path,
    h: &mut SheetApp,
    g: &mut SheetApp,
    prior: [u8; 32],
    covered: bool,
) -> Workbook {
    h.save(false);
    let until = Instant::now() + Duration::from_secs(15);
    let digest = loop {
        h.drain_collab_outbox_frame();
        h.poll_net();
        h.poll_save();
        g.poll_net();
        assert!(h.net.is_some() && g.net.is_some());
        if !h.has_pending_save()
            && !h.wb.dirty
            && let Some(now) = h.wb.package_digest_for_current_path()
            && now != prior
        {
            let acked = g.wb.package_digest_for_current_path() == Some(now);
            let pending = g
                .doc
                .collab
                .pending_ooxml
                .as_ref()
                .is_some_and(|(_, receipt)| receipt.previous == prior && receipt.saved == now);
            if acked || pending {
                assert_eq!(
                    acked, covered,
                    "only fully shared local state can accept this version"
                );
                assert_eq!(pending, !covered);
                break now;
            }
        }
        assert!(
            Instant::now() < until,
            "save receipt host={}, guest={}, covered={}, dirty={}, pending={}",
            h.status,
            g.status,
            g.host_receipt_covers_workbook(),
            g.wb.dirty,
            g.doc.collab.pending_ooxml.is_some()
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(g.wb.dirty, !covered);
    assert_eq!(
        g.wb.package_digest_for_current_path(),
        Some(if covered { digest } else { prior })
    );
    let disk = xlsx::load(path).expect("host wrote the original path");
    assert_eq!(disk.package_digest_for_current_path(), Some(digest));
    disk
}

#[test]
fn grouped_ordered_inputs_do_not_certify_unsent_cells_or_a_local_chart_on_another_sheet() {
    for mode in ["shared", "local", "chart"] {
        let env = TestEnv::new(&format!("m2-receipt-{mode}"));
        let (ctx, mut h, mut g) = connected(&env, |w| {
            for si in 0..2 {
                w.fixture_sheet_mut(si).set(1, 0, number(1.));
                w.fixture_sheet_mut(si).set(2, 0, number(2.));
            }
        });
        let path = env.path("pair.xlsx");
        let prior = g.wb.package_digest_for_current_path().unwrap();
        h.sel = (0, 2);
        h.sel_end = h.sel;
        assert!(grouped::input(&mut h, "7"));
        settle(&mut h, &mut g, "shared C1", |w| {
            w.sheet(0).value(0, 2) == Value::Number(7.)
        });
        assert!(
            g.wb.dirty && g.host_receipt_covers_workbook(),
            "{}",
            g.status
        );

        // Isolate two different reasons a guest must retain local changes.
        // The unsent cell advances the generation. The unshared chart keeps
        // that generation, so even a matching cell generation is insufficient.
        match mode {
            "local" => {
                g.wb.fixture_sheet_mut(1).set(7, 1, number(888.));
                g.doc_gen = g.doc_gen.wrapping_add(1);
            }
            "chart" => {
                let sh = g.wb.fixture_sheet_mut(1);
                let chart = sheetcore::chart_write::chart_from_selection(
                    sh,
                    &sh.name,
                    (1, 0, 2, 0),
                    "Local",
                    sheetcore::charts::ChartKind::Column,
                );
                sh.charts.push(chart);
                sh.charts_dirty = true;
                assert!(g.only_shared_cell_edits());
            }
            _ => {}
        }
        let covered = mode == "shared";
        assert_eq!(g.host_receipt_covers_workbook(), covered, "{mode} before");
        select_all_sheets(&mut h, &ctx);
        h.sel = (1, 0);
        h.sel_end = h.sel;
        assert!(grouped::input(&mut h, "4"), "{}", h.status);
        assert!(h.last_forward_paste_tx().is_some());
        settle(&mut h, &mut g, "grouped A2", |w| {
            (0..2).all(|si| w.sheet(si).value(1, 0) == Value::Number(4.))
        });
        assert_eq!(g.host_receipt_covers_workbook(), covered, "{mode} after");
        let disk = save_and_check_receipt(&path, &mut h, &mut g, prior, covered);
        for w in [&h.wb, &g.wb, &disk] {
            grouped::check_amounts(w, 4., 4.);
            assert_eq!(w.sheet(0).value(0, 2), Value::Number(7.));
        }
        assert!(disk.sheet(1).authored_input(7, 1).is_none());
        assert!(disk.sheet(1).charts.is_empty());
        if mode == "local" {
            assert_eq!(g.wb.sheet(1).value(7, 1), Value::Number(888.));
        }
        assert_eq!(g.wb.sheet(1).charts.len(), usize::from(mode == "chart"));
        g.leave_session();
        h.leave_session();
    }
}

#[test]
fn grouped_cell_receipt_scope_excludes_mixed_notes_and_validation() {
    let env = fixture("m2-note-coverage");
    let (_, a) = pair(&env);
    let mut after = a.wb.clone();
    after.fixture_sheet_mut(0).set(1, 0, number(4.));
    after.fixture_sheet_mut(1).set(1, 0, number(4.));
    let classify = |w: &Workbook| {
        let patch =
            sheetcore::cell_shift_patch::ConditionalPastePatch::between(&a.wb, w, 0, false, false)
                .unwrap();
        assert!(!patch.is_empty());
        assert_eq!(patch.cells.len(), 2);
        patch.is_plain_cell_edit()
    };
    assert!(classify(&after));
    let mut notes = after.clone();
    notes.fixture_sheet_mut(1).notes.insert(
        sheetcore::CellRef::new(1, 0),
        sheetcore::notes::Note {
            r: 1,
            c: 0,
            author: "Member".into(),
            text: "Note".into(),
        },
    );
    assert!(!classify(&notes));
    grouped::limit(after.fixture_sheet_mut(1), DvStyle::Stop);
    assert!(!classify(&after));
}
