#![cfg(test)]

use super::*;
use crate::document_tests::sharing_fixes_tests::connect_shared_drive_delegated_pair;

#[test]
fn m4_705_cancelled_offline_edits_do_not_hold_room_saves_open() {
    for seed in [554, 732] {
        run_seed(seed, true, seed % 3 != 0).unwrap_or_else(|e| panic!("{seed}: {e}"));
    }
}

#[test]
fn m4_556_wildcard_and_literal_note_replacements_save_to_the_shared_file() {
    let env = crate::test_env::TestEnv::new("note-save");
    let key = sheetcore::CellRef::new(0, 0);
    for wild in [true, false] {
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).notes.insert(
            key,
            sheetcore::notes::Note {
                r: 0,
                c: 0,
                text: "old".into(),
                author: "A".into(),
            },
        );
        wb.sheet_mut(0).notes_dirty = true;
        let (path, mut host, mut guest) =
            connect_shared_drive_delegated_pair(&env, &format!("notes-{wild}.xlsx"), wb);
        guest.sel = (0, 0);
        guest.sel_end = guest.sel;
        guest.find.in_comments = true;
        guest.find.find = if wild { "ol?" } else { "old" }.into();
        guest.find.replace = "new".into();
        guest.find.use_wildcards = wild;
        guest.replace_current();
        guest.drain_collab_outbox_all();
        review_183_poll_until(&mut [&mut host, &mut guest], 8000, "note", |p| {
            p.iter().all(|a| a.wb.sheet(0).notes[&key].text == "new")
        });
        assert!(guest.host_receipt_covers_workbook());
        guest.save(false);
        assert!(
            guest.doc.collab.delegated_save_pending.is_some(),
            "{}",
            guest.status
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while guest.doc.collab.delegated_save_pending.is_some() {
            host.poll_net();
            host.poll_save();
            guest.poll_net();
            guest.poll_save();
            assert!(Instant::now() < deadline, "{}", guest.status);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!guest.wb.dirty);
        assert_eq!(
            sheetcore::xlsx::load(&path).unwrap().sheet(0).notes[&key].text,
            "new"
        );
        guest.leave_session();
        host.leave_session();
    }
}

#[test]
fn m4_721_live_batches_cannot_acknowledge_an_unapplied_print_area() {
    let env = crate::test_env::TestEnv::new("queued-area");
    let ctx = egui::Context::default();
    for (queued, n, request) in [
        (128, 2, false),
        (127, 2, false),
        (128, 1, false),
        (128, 2, true),
        (256, 2, true),
    ] {
        let (path, mut h, mut g) = connect_shared_drive_delegated_pair(
            &env,
            &format!("area-{queued}-{n}-{request}.xlsx"),
            book(10.),
        );
        h.app.autosave = false;
        g.app.autosave = false;
        let site = g.net.as_ref().unwrap().site;
        for row in 0..queued {
            h.net
                .as_ref()
                .unwrap()
                .inject_event_for_test(crate::net::NetEvent::LockRelease {
                    site,
                    sheet: 0,
                    row,
                    col: 6,
                });
        }
        g.sel = (0, 0);
        g.sel_end = (3, 0);
        g.ribbon_action("PrintAreaSet", &ctx);
        g.drain_collab_outbox_all();
        assert!(g.wb.dirty && g.wb.sheet(0).page.print_area.is_some());
        if request {
            g.save(false);
        }
        h.sel = (10, 1);
        h.sel_end = h.sel;
        h.paste_values_visible_ext(Some(if n == 1 { "41" } else { "41\n42" }.into()), None);
        h.drain_collab_outbox_all();
        h.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while h.tasks.saving.is_some() {
            h.poll_save();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let first = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(first.sheet(0).value(10, 1), Value::Number(41.));
        assert!(first.sheet(0).page.print_area.is_none());
        // Consume a single UI frame on the host. Do not allow a second disk write
        // to mask a false receipt for the first one.
        h.poll_net_frame(&ctx);
        let mut saw_batch = false;
        let mut quiet = 0;
        while quiet < 15 {
            g.poll_net_frame(&ctx);
            g.poll_save();
            saw_batch |= g.wb.sheet(0).value(10, 1) == Value::Number(41.);
            if saw_batch {
                quiet += 1;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            g.wb.dirty,
            "queued={queued} n={n} request={request} {}",
            g.status
        );
        if request {
            assert!(g.doc.collab.delegated_save_pending.is_some());
        }
        review_183_poll_until(&mut [&mut h, &mut g], 8000, "print area", |p| {
            p[0].wb.sheet(0).page.print_area.is_some()
        });
        if !request {
            h.save(false);
        }
        while g.wb.dirty || g.doc.collab.delegated_save_pending.is_some() {
            h.poll_net();
            h.poll_save();
            g.poll_net();
            g.poll_save();
            assert!(Instant::now() < deadline, "{} / {}", h.status, g.status);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            sheetcore::xlsx::load(&path)
                .unwrap()
                .sheet(0)
                .page
                .print_area,
            g.wb.sheet(0).page.print_area
        );
        g.leave_session();
        h.leave_session();
    }
}

fn concurrent_edits(kinds: &[&str]) {
    let env = crate::test_env::TestEnv::new("room-order");
    for kind in kinds.iter().copied() {
        for first_guest in [false, true] {
            let mut wb = book(10.);
            wb.sheet_mut(0).set(
                6,
                3,
                Cell {
                    value: Value::Number(0.25),
                    formula: None,
                },
            );
            let (path, mut h, mut a) = connect_shared_drive_delegated_pair(
                &env,
                &format!("{kind}-{first_guest}.xlsx"),
                wb,
            );
            let mut b = open_and_join(&path, &mut h, "last");
            for p in [&mut h, &mut a, &mut b] {
                p.app.autosave = false;
            }
            let write = |p: &mut SheetApp, first: bool| {
                if matches!(kind, "merge" | "separate") {
                    let c = if first {
                        0
                    } else if kind == "merge" {
                        1
                    } else {
                        4
                    };
                    p.sel = (6, c);
                    p.sel_end = (6, c + 1);
                    p.toggle_merge(true);
                } else {
                    (p.sel, p.sel_end) = match kind {
                        "row" => ((6, 0), (6, sheetcore::sync::MAX_COLS - 1)),
                        "col" => ((0, 3), (sheetcore::sync::MAX_ROWS - 1, 3)),
                        _ => ((6, 3), (6, 3)),
                    };
                    p.apply_style_xy(move |st, _, _| {
                        st.bold = first;
                        st.italic = !first;
                        st.format = if first { "0.00%" } else { "0.00" }.into();
                    });
                }
                p.drain_collab_outbox_all();
            };
            let applied = |wb: &Workbook, first: bool| {
                let s = wb.sheet(0);
                match kind {
                    "merge" | "separate" if first => s.merges.contains(&(6, 0, 6, 1)),
                    "merge" => s.merges.as_slice() == [(6, 1, 6, 2)],
                    "separate" => {
                        s.merges.contains(&(6, 0, 6, 1)) && s.merges.contains(&(6, 4, 6, 5))
                    }
                    _ => {
                        let st = wb.styles.get(s.style_of(6, 3));
                        st.bold == first
                            && st.italic != first
                            && st.format == if first { "0.00%" } else { "0.00" }
                            && s.value(6, 3) == Value::Number(0.25)
                    }
                }
            };
            write(if first_guest { &mut a } else { &mut h }, true);
            // Establish room order without letting B consume A's edit.
            review_183_poll_until(&mut [&mut h, &mut a], 8000, "first", |p| {
                p.iter().all(|x| applied(&x.wb, true))
            });
            write(&mut b, false);
            review_183_poll_until(&mut [&mut h, &mut a, &mut b], 8000, "second", |p| {
                p[..2].iter().all(|x| applied(&x.wb, false))
            });
            h.save(false);
            let deadline = Instant::now() + Duration::from_secs(10);
            while h.wb.dirty || a.wb.dirty || b.wb.dirty || h.tasks.saving.is_some() {
                for p in [&mut h, &mut a, &mut b] {
                    p.poll_net();
                    p.poll_save();
                }
                assert!(
                    Instant::now() < deadline,
                    "{kind} {} / {} / {}",
                    h.status,
                    a.status,
                    b.status
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut late = open_and_join(&path, &mut h, "late");
            assert!(applied(&sheetcore::xlsx::load(&path).unwrap(), false));
            for peer in [&h, &a, &b, &late] {
                assert!(
                    applied(&peer.wb, false),
                    "{kind} first_guest={first_guest} {}",
                    peer.app.my_name
                );
            }
            for p in [&mut late, &mut b, &mut a, &mut h] {
                p.leave_session();
            }
        }
    }
}

#[test]
fn m4_725_overlapping_and_disjoint_merges_follow_room_order() {
    concurrent_edits(&["merge", "separate"]);
}

#[test]
fn m4_733_row_column_and_cell_formats_follow_room_order() {
    concurrent_edits(&["row", "col", "cell"]);
}

#[test]
fn m4_705_ordinary_save_timeout_preserves_unsaved_input() {
    let env = crate::test_env::TestEnv::new("ordinary-save-timeout");
    let (path, mut host, mut guest) =
        connect_shared_drive_delegated_pair(&env, "timeout.xlsx", book(10.));
    edit(&mut guest, 0, 0, "777");
    guest.save(false);
    assert!(guest.doc.collab.delegated_save_pending.is_some());
    guest.doc.collab.delegated_save_pending =
        Some((guest.doc_uid, Instant::now() - Duration::from_secs(9)));
    guest.poll_save();
    assert!(guest.doc.collab.delegated_save_pending.is_none());
    assert!(guest.wb.dirty);
    assert_eq!(guest.wb.sheet(0).value(0, 0), Value::Number(777.));
    assert_ne!(
        sheetcore::xlsx::load(&path).unwrap().sheet(0).value(0, 0),
        Value::Number(777.)
    );
    guest.leave_session();
    host.leave_session();
}
