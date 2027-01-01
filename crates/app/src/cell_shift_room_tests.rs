#![cfg(test)]
use super::{SheetApp, sort_apps, sort_apps_with_baseline, until};
use std::sync::mpsc;

fn late_join(
    env: &crate::test_env::TestEnv,
    guest: &SheetApp,
    baseline: impl FnOnce(&mut sheetcore::Workbook),
) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    app.wb.path = Some(env.path("late.xlsx"));
    baseline(&mut app.wb);
    let addr = &guest.net.as_ref().unwrap().addr;
    app.net = Some(crate::net::join(3, "Late".into(), "doc".into(), addr, "sort".into()).unwrap());
    app.doc.collab.peer = Some(sheetcore::sync::Peer::new(3));
    app.undo.set_site(3);
    app
}

#[test]
fn guest_inserted_borders_converge_through_undo_and_redo() {
    use sheetcore::{Value, structural::Structural, style::{Border, CellStyle}};
    let env = crate::test_env::TestEnv::new("room-inserted-border-history");
    let edge = Border { style: 3, color: [80, 60, 140] };
    let baseline = |wb: &mut sheetcore::Workbook| {
        let sid = wb.styles.intern(CellStyle { border: [edge; 4], ..Default::default() });
        for row in 0..2 {
            wb.sheet_mut(0).set_style(row, 1, sid);
        }
    };
    let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
    assert!(host.net.as_ref().unwrap().supports_inserted_borders());
    guest.structural(Structural::InsertRows { at: 1, n: 1 });
    for step in 0..3 {
        let inserted = step != 1;
        if step != 0 { assert!(guest.apply_undo(inserted), "{}", guest.status); }
        until(&mut host, &mut guest, |h, g| {
            [h, g].iter().all(|app| {
                app.wb.sheet(0).value(if inserted { 2 } else { 1 }, 0) == Value::Number(1.0)
                    && !app.net.as_ref().unwrap().pending_structure()
            })
        });
        for app in [&host, &guest] {
            let sh = app.wb.sheet(0);
            assert_eq!(app.wb.styles.get(sh.style_of(1, 1)).border, [edge; 4]);
            assert_eq!(app.wb.styles.get(sh.style_of(2, 1)).border,
                if inserted { [edge; 4] } else { [Border::default(); 4] });
        }
    }
    let mut late = late_join(&env, &guest, baseline);
    until(&mut host, &mut late, |_, app| {
        app.doc.collab.joined_doc && !app.doc.collab.in_snapshot
            && app.wb.sheet(0).value(2, 0) == Value::Number(1.0)
    });
    for row in 0..=2 {
        let sh = late.wb.sheet(0);
        assert_eq!(late.wb.styles.get(sh.style_of(row, 1)).border, [edge; 4]);
    }
}

#[test]
fn partial_cell_shift_room_new_join_sees_names_edited_after_room_creation() {
    let env = crate::test_env::TestEnv::new("shift-recent-names");
    let (mut host, guest) = sort_apps(&env);
    host.wb.names.push(("Amount".into(), None, "Sheet1!$B$4".into()));
    let mut late = late_join(&env, &guest, |_| {});
    until(&mut host, &mut late, |_, app| {
        app.doc.collab.joined_doc && !app.doc.collab.in_snapshot && app.wb.names.iter().any(|(name, _, formula)| {
            name == "Amount" && formula == "Sheet1!$B$4"
        })
    });
}

fn start_shift_paste(
    app: &mut SheetApp,
) -> mpsc::Sender<Result<sheetcore::clipboard_xmlss::SparseBlock, String>> {
    app.sel = (3, 0);
    app.sel_end = app.sel;
    app.begin_background_paste(false)
}

fn complete_shift_parser(
    sender: mpsc::Sender<Result<sheetcore::clipboard_xmlss::SparseBlock, String>>,
) {
    let xml = r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet><Table><Row><Cell><Data ss:Type="Number">42</Data></Cell></Row></Table></Worksheet></Workbook>"#;
    let block = sheetcore::clipboard_xmlss::parse_sparse_ext(xml, false).unwrap();
    sender.send(Ok(block)).unwrap();
}

fn finish_shift_paste(
    app: &mut SheetApp,
    sender: mpsc::Sender<Result<sheetcore::clipboard_xmlss::SparseBlock, String>>,
) {
    let history = app.undo.depth();
    complete_shift_parser(sender);
    app.poll_async_ui_jobs();
    assert!(app.status.contains("已取消后台粘贴"), "{}", app.status);
    assert_eq!(app.wb.sheet(0).value(3, 0), sheetcore::Value::Empty);
    assert_eq!(app.undo.depth(), history);
}

#[test]
fn partial_cell_shift_room_moves_note_and_invalidates_background_paste_on_both_peers() {
    use sheetcore::{CellRef, Value};
    let env = crate::test_env::TestEnv::new("cell-shift-room-note");
    for host_writes in [false, true] {
        let (mut host, mut guest) = sort_apps(&env);
        host.set_comment_cell(0, 1, 0, "keep note", Some("Owner"), false)
            .unwrap();
        let matches = |app: &SheetApp, shifted: bool| {
            let sh = app.wb.sheet(0);
            let (pos, empty) = if shifted { (2, 1) } else { (1, 2) };
            sh.notes.get(&CellRef::new(pos, 0)).is_some_and(|note| {
                note.text == "keep note" && note.author == "Owner" && (note.r, note.c) == (pos, 0)
            }) && !sh.notes.contains_key(&CellRef::new(empty, 0))
                && sh.value(pos, 0) == Value::Number(1.0)
                && sh.value(empty, 0) == Value::Empty
        };
        until(&mut host, &mut guest, |h, g| {
            matches(h, false) && matches(g, false)
        });
        let (history, observer_history) = if host_writes {
            (host.undo.depth(), guest.undo.depth())
        } else {
            (guest.undo.depth(), host.undo.depth())
        };
        for phase in 0..3 {
            let old_host = host.wb.sheet(0).coordinate_revision();
            let old_guest = guest.wb.sheet(0).coordinate_revision();
            let host_paste = start_shift_paste(&mut host);
            let guest_paste = start_shift_paste(&mut guest);
            let writer = if host_writes { &mut host } else { &mut guest };
            if phase == 0 {
                writer.sel = (1, 0);
                writer.sel_end = writer.sel;
                writer.shift_cells(true, false);
            } else {
                assert!(writer.apply_undo(phase == 2), "{}", writer.status);
            }
            let shifted = phase != 1;
            until(&mut host, &mut guest, |h, g| {
                matches(h, shifted)
                    && matches(g, shifted)
                    && h.wb.sheet(0).coordinate_revision() != old_host
                    && g.wb.sheet(0).coordinate_revision() != old_guest
            });
            let (writer, observer) = if host_writes {
                (&host, &guest)
            } else {
                (&guest, &host)
            };
            assert_eq!(observer.undo.depth(), observer_history);
            assert_eq!(
                writer.undo.depth(),
                if shifted {
                    (history.0 + 1, 0)
                } else {
                    (history.0, 1)
                }
            );
            finish_shift_paste(&mut host, host_paste);
            finish_shift_paste(&mut guest, guest_paste);
        }
    }
}

#[test]
fn partial_cell_shift_room_cancels_paste_when_commit_arrives_between_ui_polls() {
    use sheetcore::Value;
    use std::time::{Duration, Instant};
    let env = crate::test_env::TestEnv::new("cell-shift-queued-before-paste");
    let (mut host, mut guest) = sort_apps(&env);
    guest.poll_net();
    let original = guest.wb.sheet(0).coordinate_revision();
    let history = guest.undo.depth();
    let pending = start_shift_paste(&mut guest);
    let prior_watermark = host
        .net
        .as_ref()
        .unwrap()
        .current_watermark_cursor()
        .unwrap()
        .0;
    host.sel = (1, 0);
    host.sel_end = host.sel;
    host.shift_cells(true, false);
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.wb.sheet(0).value(2, 0) != Value::Number(1.0) {
        host.poll_net();
        assert!(Instant::now() < deadline, "{}", host.status);
        std::thread::yield_now();
    }
    // The reader receives the shift's watermark strictly after queueing its commit.
    // No guest UI event is consumed until the parser returns.
    let (seq, _) = host
        .net
        .as_ref()
        .unwrap()
        .current_watermark_cursor()
        .unwrap();
    assert!(seq > prior_watermark);
    let deadline = Instant::now() + Duration::from_secs(10);
    while guest.net.as_ref().unwrap().received_watermark_for_test() < seq {
        assert!(Instant::now() < deadline, "missing post-commit watermark");
        std::thread::yield_now();
    }
    assert_eq!(guest.wb.sheet(0).coordinate_revision(), original);
    assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Number(1.0));

    finish_shift_paste(&mut guest, pending);
    assert_ne!(guest.wb.sheet(0).coordinate_revision(), original);
    assert_eq!(guest.wb.sheet(0).value(2, 0), Value::Number(1.0));
    assert_eq!(guest.undo.depth(), history);
    assert_eq!(host.wb.sheet(0).value(3, 0), Value::Empty);
}

#[test]
fn partial_cell_shift_room_late_join_restores_sources_and_cells() {
    use sheetcore::{
        Value,
        external::{Kind, Source},
    };
    let env = crate::test_env::TestEnv::new("cell-shift-late-source");
    // The same workbook binds each participant to their own copy of the CSV.
    let sources = |path: &std::path::Path| {
        vec![
            Source {
                name: "move".into(),
                at: (1, 0),
                target_sheet: Some("Sheet1".into()),
                rows: 1,
                cols: 1,
                kind: Kind::Internal {
                    sheet: "Sheet1".into(),
                    rect: (0, 3, 0, 3),
                },
                csv_opts: None,
            },
            Source {
                name: "split".into(),
                at: (4, 0),
                target_sheet: Some("Sheet1".into()),
                rows: 1,
                cols: 2,
                kind: Kind::Csv {
                    path: path.with_extension("csv").to_string_lossy().into_owned(),
                    delim: ',',
                    header: true,
                },
                csv_opts: Some(sheetcore::external::CsvOpts {
                    text_cols: vec![1],
                    ..Default::default()
                }),
            },
        ]
    };
    let baseline = |wb: &mut sheetcore::Workbook| {
        wb.sources = sources(wb.path.as_deref().unwrap());
        let style = sheetcore::style::CellStyle {
            italic: true,
            ..Default::default()
        };
        let id = wb
            .styles
            .intern_with_ext(style, Default::default(), None, true);
        wb.sheet_mut(0).set_style(1, 0, id);
    };
    let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
    let matches = |app: &SheetApp, shifted: bool| {
        let mut expected = sources(app.wb.path.as_deref().unwrap());
        let (filled, empty) = if shifted {
            expected[0].at = (2, 0);
            expected[1].kind = Kind::Unbound(Box::new(expected[1].kind.clone()));
            (2, 1)
        } else {
            (1, 2)
        };
        let sh = app.wb.sheet(0);
        app.wb.sources == expected
            && sh.explicit_style_of(empty, 0).is_none()
            && sh
                .explicit_style_of(filled, 0)
                .is_some_and(|id| app.wb.styles.get(id).italic && app.wb.styles.quote_of(id))
            && sh.value(0, 0) == Value::Number(2.0)
            && sh.value(filled, 0) == Value::Number(1.0)
            && sh.value(empty, 0) == Value::Empty
            && sh.value(3, 0) == Value::Empty
    };
    host.sel = (1, 0);
    host.sel_end = host.sel;
    host.shift_cells(true, false);
    until(&mut host, &mut guest, |h, g| {
        matches(h, true) && matches(g, true)
    });

    let mut late = late_join(&env, &guest, baseline);
    until(&mut host, &mut late, |_, l| {
        l.doc.collab.joined_doc && matches(l, true)
    });
    assert!(
        !late.doc.collab.snapshot_is_delta,
        "exercise a full snapshot against the original file"
    );
    for redo in [false, true] {
        assert!(host.apply_undo(redo), "{}", host.status);
        until(&mut host, &mut guest, |h, g| {
            matches(h, redo) && matches(g, redo)
        });
        until(&mut host, &mut late, |h, l| {
            matches(h, redo) && matches(l, redo)
        });
    }
}

#[test]
fn partial_cell_shift_room_rejects_undo_after_a_reply_at_the_moved_thread() {
    use sheetcore::{CellRef, Value};
    let env = crate::test_env::TestEnv::new("cell-shift-thread-conflict");
    let (mut host, mut guest) = sort_apps(&env);
    host.set_comment_cell(0, 1, 0, "original", Some("root author"), true)
        .unwrap();
    let old = CellRef::new(1, 0);
    let dest = CellRef::new(2, 0);
    let original = host.wb.sheet(0).threads[&old].clone();
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).threads.get(&old) == Some(&original)
    });
    guest.sel = (1, 0);
    guest.sel_end = guest.sel;
    guest.shift_cells(true, false);
    let moved = |app: &SheetApp, replied: bool| {
        let sh = app.wb.sheet(0);
        sh.value(2, 0) == Value::Number(1.0)
            && sh.value(1, 0) == Value::Empty
            && !sh.threads.contains_key(&old)
            && !sh.notes.contains_key(&old)
            && sh.threads.get(&dest).is_some_and(|tc| {
                (tc.r, tc.c) == (2, 0)
                    && tc.entries.len() == if replied { 2 } else { 1 }
                    && tc.entries[0] == original.entries[0]
                    && (!replied
                        || tc.entries[1].author == "late author"
                            && tc.entries[1].text == "later reply")
                    && sh.notes.get(&dest) == Some(&tc.summary_note())
            })
    };
    until(&mut host, &mut guest, |h, g| {
        moved(h, false) && moved(g, false)
    });
    let history = guest.undo.depth();
    let revisions = [
        host.wb.sheet(0).coordinate_revision(),
        guest.wb.sheet(0).coordinate_revision(),
    ];
    host.reply_comment_cell(0, 2, 0, "later reply", Some("late author"))
        .unwrap();
    assert!(moved(&host, true) && moved(&guest, false));
    // Request undo before the guest polls the reply. Only the host can detect this conflict.
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        moved(h, true) && moved(g, true) && !g.net.as_ref().unwrap().pending_structure()
    });
    assert_eq!(guest.undo.depth(), history);
    guest.wb.sheet_mut(0).set(
        4,
        2,
        sheetcore::Cell {
            value: Value::Number(9.0),
            formula: None,
        },
    );
    guest.broadcast_cells(&[(0, 4, 2)]);
    until(&mut host, &mut guest, |h, _| {
        h.wb.sheet(0).value(4, 2) == Value::Number(9.0)
    });
    assert!(moved(&host, true) && moved(&guest, true));
    assert_eq!(
        [
            host.wb.sheet(0).coordinate_revision(),
            guest.wb.sheet(0).coordinate_revision()
        ],
        revisions
    );
    let mut late = late_join(&env, &guest, |_| {});
    until(&mut host, &mut late, |_, l| l.doc.collab.joined_doc && moved(l, true));
    assert!(!late.doc.collab.snapshot_is_delta);
}

#[test]
fn partial_cell_shift_room_history_after_leaving_preserves_peer_edits() {
    use sheetcore::{Cell, CellRef, Value};
    let env = crate::test_env::TestEnv::new("cell-shift-leave-history");
    for host_rewrote_cell in [false, true] {
        let (mut host, mut guest) = sort_apps(&env);
        host.set_comment_cell(0, 1, 0, "move with value", Some("Owner"), false)
            .unwrap();
        let matches = |app: &SheetApp, shifted: bool| {
            let (row, blank) = if shifted { (2, 1) } else { (1, 2) };
            let sheet = app.wb.sheet(0);
            sheet.value(row, 0) == Value::Number(1.0)
                && sheet.value(blank, 0) == Value::Empty
                && sheet.notes.get(&CellRef::new(row, 0)).is_some_and(|note| {
                    (note.r, note.c) == (row, 0) && note.text == "move with value"
                })
                && !sheet.notes.contains_key(&CellRef::new(blank, 0))
        };
        until(&mut host, &mut guest, |h, g| {
            matches(h, false) && matches(g, false)
        });
        guest.sel = (1, 0);
        guest.sel_end = guest.sel;
        guest.shift_cells(true, false);
        until(&mut host, &mut guest, |h, g| {
            matches(h, true) && matches(g, true)
        });
        if host_rewrote_cell {
            // A concurrent user made this value their own, even though the text still matches.
            host.wb.sheet_mut(0).set(
                2,
                0,
                Cell {
                    value: Value::Number(1.0),
                    formula: None,
                },
            );
            host.broadcast_cells(&[(0, 2, 0)]);
            until(&mut host, &mut guest, |_, g| {
                g.doc.collab.peer
                    .as_ref()
                    .unwrap()
                    .cells
                    .get(&(0, 2, 0))
                    .is_some_and(|op| op.site == 1)
            });
        }
        let expected_depth = guest.undo.depth();
        guest.leave_session_at(None);
        assert!(guest.net.is_none());
        let before = guest.wb.sheet(0).coordinate_revision();
        if host_rewrote_cell {
            assert!(
                !guest.apply_undo(false),
                "a same-value edit by the host must survive"
            );
            assert_eq!(guest.undo.depth(), expected_depth);
            assert_eq!(guest.wb.sheet(0).coordinate_revision(), before);
            assert!(matches(&guest, true));
        } else {
            assert!(guest.apply_undo(false), "{}", guest.status);
            assert!(matches(&guest, false));
            assert_eq!(guest.undo.depth(), (expected_depth.0 - 1, 1));
            let undone = guest.wb.sheet(0).coordinate_revision();
            assert_ne!(undone, before);
            assert!(guest.apply_undo(true), "{}", guest.status);
            assert!(matches(&guest, true));
            assert_eq!(guest.undo.depth(), expected_depth);
            assert_ne!(guest.wb.sheet(0).coordinate_revision(), undone);
        }
        host.poll_net();
        assert!(matches(&host, true));
    }
}

#[test]
fn partial_cell_shift_room_reconnect_cancels_all_stale_unacked_edits_and_replays_when_unshifted() {
    use sheetcore::{Cell, Value};
    use std::time::{Duration, Instant};
    let env = crate::test_env::TestEnv::new("cell-shift-paste-outbox");
    for host_shifted in [false, true] {
        let (mut host, mut guest) = sort_apps(&env);
        let number = |v| Cell {
            value: Value::Number(v),
            formula: None,
        };
        // Model the gap between local optimistic commit and transport acknowledgement.
        // Keep the real replica and workbook optimistic without delivering either write to the host.
        let start = guest.doc.collab.peer.as_ref().unwrap().clock;
        let paste_ts = guest
            .doc.collab.peer
            .as_mut()
            .unwrap()
            .local_set(0, 3, 0, &number(42.0))
            .ts;
        guest.wb.sheet_mut(0).set(3, 0, number(42.0));
        guest.track_deferred_paste(start, paste_ts);
        let ordinary_ts = guest
            .doc.collab.peer
            .as_mut()
            .unwrap()
            .local_set(0, 6, 1, &number(77.0))
            .ts;
        guest.wb.sheet_mut(0).set(6, 1, number(77.0));
        assert!(ordinary_ts > paste_ts && paste_ts > guest.net.as_ref().unwrap().acked_op_ts());
        if host_shifted {
            host.sel = (1, 0);
            host.sel_end = host.sel;
            host.shift_cells(true, false);
            let deadline = Instant::now() + Duration::from_secs(10);
            while host.wb.sheet(0).value(2, 0) != Value::Number(1.0) {
                host.poll_net();
                assert!(Instant::now() < deadline, "{}", host.status);
                std::thread::yield_now();
            }
            let seq = host
                .net
                .as_ref()
                .unwrap()
                .current_watermark_cursor()
                .unwrap()
                .0;
            while guest.net.as_ref().unwrap().received_watermark_for_test() < seq {
                assert!(
                    Instant::now() < deadline,
                    "missing shift watermark before disconnect"
                );
                std::thread::yield_now();
            }
            assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Number(1.0));
        }
        assert_eq!(host.wb.sheet(0).value(3, 0), Value::Empty);
        assert_eq!(host.wb.sheet(0).value(6, 1), Value::Empty);
        guest.net.as_ref().unwrap().disconnect_socket_for_test();
        if host_shifted {
            until(&mut host, &mut guest, |_, g| {
                g.doc.collab.joined_doc
                    && !g.doc.collab.in_snapshot
                    && !g.doc.collab.room_lost
                    && g.doc.collab.shift_intro.applied_seq > 0
                    && g.wb.sheet(0).value(3, 0) == Value::Empty
                    && g.wb.sheet(0).value(6, 1) == Value::Empty
                    && g.status.contains("已取消断线前未确认")
            });
            for _ in 0..15 {
                host.poll_net();
                guest.poll_net();
                std::thread::sleep(Duration::from_millis(10));
            }
        } else {
            // Neither cell was sent normally; arrival proves SnapshotDone ran the real outbox.
            until(&mut host, &mut guest, |h, g| {
                g.doc.collab.joined_doc
                    && !g.doc.collab.in_snapshot
                    && h.wb.sheet(0).value(6, 1) == Value::Number(77.0)
                    && h.wb.sheet(0).value(3, 0) == Value::Number(42.0)
            });
        }
        let expected_paste = if host_shifted {
            Value::Empty
        } else {
            Value::Number(42.0)
        };
        let expected_ordinary = if host_shifted {
            Value::Empty
        } else {
            Value::Number(77.0)
        };
        for app in [&host, &guest] {
            assert_eq!(
                app.wb.sheet(0).value(3, 0),
                expected_paste,
                "stale optimistic paste, shifted={host_shifted} host={}",
                app.net.as_ref().unwrap().hosting
            );
            assert_eq!(
                app.wb.sheet(0).value(6, 1),
                expected_ordinary,
                "stale ordinary edit must not replay across shift, shifted={host_shifted} host={}",
                app.net.as_ref().unwrap().hosting
            );
            assert_eq!(
                app.wb.sheet(0).value(if host_shifted { 2 } else { 1 }, 0),
                Value::Number(1.0)
            );
        }
        assert!(guest.doc.collab.rejoin_outbox.is_none());
    }
}

#[test]
fn partial_cell_shift_room_reconnect_cancels_ordinary_cell_style_merge_on_full_and_delta_snapshots()
{
    use sheetcore::{Cell, Value};
    use std::time::Duration;
    let env = crate::test_env::TestEnv::new("cell-shift-coord-epoch-reconnect");
    for force_full in [false, true] {
        let (mut host, mut guest) = sort_apps(&env);
        let red = [255, 0, 0];
        // Disconnect guest before host commits partial CellShift.
        if force_full {
            guest.net.as_ref().unwrap().request_snapshot_resync();
        } else {
            guest.net.as_ref().unwrap().disconnect_socket_for_test();
        }
        until(&mut host, &mut guest, |_, g| g.doc.collab.room_lost);

        // Make ordinary unacknowledged cell, style, and merge edits while offline.
        let offline_cell = Cell {
            value: Value::Number(77.0),
            formula: None,
        };
        let _ = guest
            .doc.collab.peer
            .as_mut()
            .unwrap()
            .local_set(0, 6, 1, &offline_cell);
        guest.wb.sheet_mut(0).set(6, 1, offline_cell);
        guest.sel = (6, 1);
        guest.sel_end = (6, 1);
        assert!(guest.apply_style_xy(move |st, _, _| st.fill = Some(red)));
        guest.sel = (7, 1);
        guest.sel_end = (7, 2);
        guest.toggle_merge(true);
        assert!(
            !guest.doc.collab.rejoin_style_outbox.is_empty() && !guest.doc.collab.rejoin_merge_outbox.is_empty(),
            "offline style & merge edits should queue into epoch-bound outboxes"
        );
        assert!(guest.wb.sheet(0).merges.contains(&(7, 1, 7, 2)));

        // Host commits partial CellShift while guest is disconnected.
        host.sel = (1, 0);
        host.sel_end = (1, 0);
        host.shift_cells(true, false);
        until(&mut host, &mut guest, |h, _| {
            h.wb.sheet(0).value(2, 0) == Value::Number(1.0) && h.doc.collab.shift_intro.applied_seq > 0
        });

        let mut saw_delta = false;
        until(&mut host, &mut guest, |_, g| {
            if g.doc.collab.snapshot_is_delta {
                saw_delta = true;
            }
            g.doc.collab.joined_doc
                && !g.doc.collab.in_snapshot
                && !g.doc.collab.room_lost
                && g.doc.collab.shift_intro.applied_seq > 0
                && g.wb.sheet(0).value(6, 1) == Value::Empty
                && g.status.contains("已取消断线前未确认")
        });
        for _ in 0..15 {
            host.poll_net();
            guest.poll_net();
            std::thread::sleep(Duration::from_millis(10));
        }

        if force_full {
            assert!(!saw_delta, "full-snapshot case should not use delta sync");
        } else {
            assert!(
                saw_delta,
                "delta-snapshot case should hit delta sync first then force full resync"
            );
            assert!(
                !guest.doc.collab.snapshot_is_delta,
                "forced full resync should complete on non-delta snapshot"
            );
        }
        assert!(guest.doc.collab.rejoin_outbox.is_none());
        assert!(guest.doc.collab.rejoin_style_outbox.is_empty());
        assert!(guest.doc.collab.rejoin_merge_outbox.is_empty());
        assert!(
            guest.status.contains("工作表坐标已改变") && guest.status.contains("已取消"),
            "unexpected status: {}",
            guest.status
        );
        for app in [&host, &guest] {
            let sh = app.wb.sheet(0);
            assert_eq!(sh.value(2, 0), Value::Number(1.0));
            assert_eq!(sh.value(1, 0), Value::Empty);
            assert_eq!(
                sh.value(6, 1),
                Value::Empty,
                "stale cell edit must not replay (force_full={force_full})"
            );
            let sid = sh.style_of(6, 1);
            assert_ne!(
                app.wb.styles.get(sid).fill,
                Some(red),
                "stale style edit must not replay (force_full={force_full})"
            );
            assert!(
                !sh.merges.contains(&(7, 1, 7, 2)),
                "stale merge edit must not replay (force_full={force_full})"
            );
        }
    }
}

#[test]
fn whole_row_structural_shifts_and_replays_offline_cell_style_merge_even_after_prior_cell_shift() {
    use sheetcore::{Cell, Value, structural::Structural};
    let env = crate::test_env::TestEnv::new("structural-only-after-prior-shift");
    for force_full in [false, true] {
        let (mut host, mut guest) = sort_apps(&env);
        let green = [0, 200, 0];

        // Commit an earlier CellShift FIRST so both peers are at shift_seq > 0 before disconnect.
        // This verifies Welcome captures shift_seq BEFORE resetting shift_intro.applied_seq = 0!
        host.sel = (1, 0);
        host.sel_end = (1, 0);
        host.shift_cells(true, false);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(2, 0) == Value::Number(1.0)
                && g.wb.sheet(0).value(2, 0) == Value::Number(1.0)
                && g.doc.collab.shift_intro.applied_seq > 0
        });
        let prior_shift_seq = guest.doc.collab.shift_intro.applied_seq;
        assert!(prior_shift_seq > 0);

        if force_full {
            guest.net.as_ref().unwrap().request_snapshot_resync();
        } else {
            guest.net.as_ref().unwrap().disconnect_socket_for_test();
        }
        until(&mut host, &mut guest, |_, g| g.doc.collab.room_lost);

        // Offline ordinary cell + style + merge edits made at shift_seq == prior_shift_seq.
        let offline_cell = Cell {
            value: Value::Number(55.0),
            formula: None,
        };
        let _ = guest
            .doc.collab.peer
            .as_mut()
            .unwrap()
            .local_set(0, 4, 1, &offline_cell);
        guest.wb.sheet_mut(0).set(4, 1, offline_cell);
        guest.sel = (4, 1);
        guest.sel_end = (4, 1);
        assert!(guest.apply_style_xy(move |st, _, _| st.fill = Some(green)));
        guest.sel = (6, 1);
        guest.sel_end = (6, 2);
        guest.toggle_merge(true);

        // Host commits ONLY whole-row Structural (InsertRows at=1, n=2) — NO new CellShift!
        let ins = Structural::InsertRows { at: 1, n: 2 };
        sheetcore::structural::apply_structural_wb(&mut host.wb, 0, &ins);
        host.shift_collab_coordinates(0, &ins);
        host.net.as_ref().unwrap().broadcast_structural(0, &ins).unwrap();

        // Guest reconnects -> offline edits shift by +2 rows and replay accurately!
        until(&mut host, &mut guest, |h, g| {
            g.doc.collab.joined_doc
                && !g.doc.collab.in_snapshot
                && !g.doc.collab.room_lost
                && h.wb.sheet(0).value(6, 1) == Value::Number(55.0)
                && h.wb.sheet(0).merges.contains(&(8, 1, 8, 2))
        });

        assert_eq!(guest.doc.collab.shift_intro.applied_seq, prior_shift_seq);
        assert_eq!(guest.net.as_ref().unwrap().coord_epoch().struct_rev, 1);
        assert_eq!(
            guest.net.as_ref().unwrap().coord_epoch().shift_seq,
            prior_shift_seq
        );
        for app in [&host, &guest] {
            let sh = app.wb.sheet(0);
            assert_eq!(sh.value(6, 1), Value::Number(55.0));
            assert_eq!(sh.value(4, 1), Value::Empty);
            let shifted_sid = sh.style_of(6, 1);
            assert_eq!(
                app.wb.styles.get(shifted_sid).fill,
                Some(green),
                "style edit should shift to (6,1) (force_full={force_full})"
            );
            let old_sid = sh.style_of(4, 1);
            assert_ne!(app.wb.styles.get(old_sid).fill, Some(green));
            assert!(sh.merges.contains(&(8, 1, 8, 2)));
            assert!(!sh.merges.contains(&(6, 1, 6, 2)));
        }
    }
}

#[test]
fn live_cell_shift_committed_updates_remote_cursors_and_clears_stale_edit_and_locks() {
    use sheetcore::Value;
    let env = crate::test_env::TestEnv::new("live-cell-shift-collab-housekeeping");
    let (mut host, mut guest) = sort_apps(&env);

    // 1. Live vertical INSERT at (1, 0): cells in col 0 at row >= 1 shift down by +1.
    guest.doc.collab.remote.insert(10, (0, "InBand".into(), 2, 2, 0, 3, 0));
    guest.doc.collab.remote.insert(11, (0, "OutBand".into(), 3, 2, 3, 2, 3));
    let now = guest.lock_now();
    guest.doc.collab.locks.request(0, 2, 0, 2, "G", now);
    guest.doc.collab.locks.request(0, 0, 5, 9, "Other", now);
    guest.doc.collab.my_lock = Some((0, 2, 0));
    guest.doc.collab.requested_lock = Some((0, 2, 0));
    guest.editor.edit_sheet = Some(0);
    guest.editor.edit_sel = Some((2, 0));
    guest.editing = Some(Default::default());
    guest.doc.collab.pending_edit = Some("draft".into());

    host.sel = (1, 0);
    host.sel_end = (1, 0);
    host.shift_cells(true, false);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(2, 0) == Value::Number(1.0)
            && g.wb.sheet(0).value(2, 0) == Value::Number(1.0)
            && g.doc.collab.shift_intro.applied_seq > 0
    });

    assert!(guest.editing.is_none(), "active edit in shifted band must cancel");
    assert!(guest.editor.edit_sel.is_none());
    assert!(guest.editor.edit_sheet.is_none());
    assert!(guest.doc.collab.pending_edit.is_none());
    assert!(guest.doc.collab.my_lock.is_none());
    assert!(guest.doc.collab.requested_lock.is_none());
    assert!(guest.doc.collab.locks.holder(0, 2, 0).is_none());
    assert!(
        guest.doc.collab.locks.holder(0, 0, 5).is_some(),
        "lock outside shifted band must remain"
    );
    let in_band = guest.doc.collab.remote.get(&10).expect("in-band cursor should shift");
    assert_eq!((in_band.0, in_band.3, in_band.4, in_band.5, in_band.6), (0, 3, 0, 4, 0));
    let out_band = guest.doc.collab.remote.get(&11).expect("out-of-band cursor should stay");
    assert_eq!((out_band.0, out_band.3, out_band.4, out_band.5, out_band.6), (0, 2, 3, 2, 3));

    // 2. Live vertical DELETE at (2, 0): cursor on deleted cell is dropped, while an active edit
    //    outside the shifted band stays intact.
    let seq_before = guest.doc.collab.shift_intro.applied_seq;
    guest.doc.collab.remote.insert(12, (0, "DeletedCell".into(), 4, 2, 0, 2, 0));
    guest.editor.edit_sheet = Some(0);
    guest.editor.edit_sel = Some((0, 5));
    guest.editing = Some(Default::default());
    host.sel = (2, 0);
    host.sel_end = (2, 0);
    host.shift_cells(false, false);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(2, 0) == Value::Empty
            && g.wb.sheet(0).value(2, 0) == Value::Empty
            && g.doc.collab.shift_intro.applied_seq > seq_before
    });

    assert!(
        !guest.doc.collab.remote.contains_key(&12),
        "remote cursor on deleted cell should be removed"
    );
    assert!(
        guest.editing.is_some() && guest.editor.edit_sel == Some((0, 5)),
        "active edit outside shifted band must stay intact"
    );
}

#[test]
fn cell_shift_preflight_rejects_conflicts_cleanly_in_solo_and_room_modes() {
    use sheetcore::{Cell, CellRef, Value, structural::CellShiftConflict};
    let env = crate::test_env::TestEnv::new("cell-shift-preflight-app");

    let make_solo = || {
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Number(10.0),
                formula: None,
            },
        );
        app.wb.dirty = false;
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        app
    };

    // Solo: PartialMerge
    {
        let mut app = make_solo();
        app.wb.sheet_mut(0).merge_range(1, 0, 1, 1);
        app.shift_cells(true, false);
        assert_eq!(app.status, CellShiftConflict::PartialMerge.message());
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(10.0));
        assert_eq!(app.wb.sheet(0).value(2, 0), Value::Empty);
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
    }

    // Solo: Table
    {
        let mut app = make_solo();
        app.wb.sheet_mut(0).tables.push(sheetcore::table::Table {
            name: "T1".into(),
            display: "T1".into(),
            range: (0, 0, 3, 2),
            ..Default::default()
        });
        app.shift_cells(true, false);
        assert_eq!(app.status, CellShiftConflict::Table.message());
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(10.0));
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
    }

    // Solo: AutoFilter
    {
        let mut app = make_solo();
        app.wb.sheet_mut(0).filter = Some(sheetcore::sort_filter::Filter::new(0, 0, 4, 2));
        app.shift_cells(true, false);
        assert_eq!(app.status, CellShiftConflict::AutoFilter.message());
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(10.0));
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
    }

    // Solo: ArrayOrSpill
    {
        let mut app = make_solo();
        app.wb
            .sheet_mut(0)
            .arrays
            .push((CellRef::new(2, 0), (2, 0, 3, 1)));
        app.shift_cells(true, false);
        assert_eq!(app.status, CellShiftConflict::ArrayOrSpill.message());
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(10.0));
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
    }

    // Solo: Pivot
    {
        let mut app = make_solo();
        let src_name = app.wb.sheets[0].name.clone();
        let src_id = Some(app.wb.sheets[0].identity);
        let mut model = sheetcore::pivot_engine::PivotTableModel::new(
            "P1".into(),
            src_name,
            src_id,
            0,
            (5, 0),
            sheetcore::pivot_multi::PivotSpec2 {
                source: (0, 0, 3, 1),
                rows: vec![sheetcore::pivot_multi::AxisField::plain(0)],
                cols: Vec::new(),
                values: vec![sheetcore::pivot_multi::ValueField {
                    col: 1,
                    agg: sheetcore::pivot::Agg::Sum,
                    label: None,
                    show_as: sheetcore::pivot_multi::ShowAs::Normal,
                    base: None,
                }],
                filters: Vec::new(),
                layout: sheetcore::pivot_multi::PivotLayout::default(),
            },
        );
        model.rect = (5, 0, 7, 1);
        app.wb.pivots.push(model);
        app.shift_cells(true, false);
        assert_eq!(app.status, CellShiftConflict::Pivot.message());
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(10.0));
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
    }

    // Room mode: local preflight (PartialMerge) AND host-authoritative preflight (Table on host)
    {
        let (mut host, mut guest) = sort_apps(&env);
        let host_history = host.undo.depth();
        let guest_history = guest.undo.depth();

        // Local guest preflight blocks PartialMerge without sending a room request.
        guest.wb.sheet_mut(0).merge_range(1, 0, 1, 1);
        guest.sel = (1, 0);
        guest.sel_end = (1, 0);
        guest.shift_cells(true, false);
        assert_eq!(guest.status, CellShiftConflict::PartialMerge.message());
        assert!(!guest.net.as_ref().unwrap().pending_structure());
        assert_eq!(guest.undo.depth(), guest_history);
        assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Number(1.0));
        assert_eq!(host.wb.sheet(0).value(1, 0), Value::Number(1.0));
        guest.wb.sheet_mut(0).unmerge_range(1, 0, 1, 1);

        // Host-authoritative preflight blocks when host has an overlapping Table.
        host.wb.sheet_mut(0).tables.push(sheetcore::table::Table {
            name: "HostTable".into(),
            display: "HostTable".into(),
            range: (0, 0, 3, 2),
            ..Default::default()
        });
        guest.sel = (1, 0);
        guest.sel_end = (1, 0);
        guest.shift_cells(true, false);
        assert!(guest.net.as_ref().unwrap().pending_structure());
        until(&mut host, &mut guest, |_, g| {
            !g.net.as_ref().unwrap().pending_structure()
        });
        assert_eq!(guest.status, CellShiftConflict::Table.message());
        assert_eq!(guest.undo.depth(), guest_history);
        assert_eq!(host.undo.depth(), host_history);
        assert_eq!(host.wb.sheet(0).value(1, 0), Value::Number(1.0));
        assert_eq!(host.wb.sheet(0).value(2, 0), Value::Empty);
        assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Number(1.0));
        assert_eq!(guest.wb.sheet(0).value(2, 0), Value::Empty);
    }
}

const OFFLINE_FILL: [u8; 3] = [240, 20, 20];

fn assert_offline_room_edits(guest: &SheetApp, room: &str) {
    let sh = guest.wb.sheet(0);
    assert_eq!(sh.value(5, 2), sheetcore::Value::Number(88.0));
    assert_eq!(guest.wb.styles.get(sh.style_of(5, 2)).fill, Some(OFFLINE_FILL));
    assert!(sh.merges.contains(&(8, 1, 8, 2)));
    let collab = &guest.doc.collab;
    let peer = collab.peer.as_ref().unwrap();
    let op = peer.cells.get(&(0, 5, 2)).unwrap();
    assert_eq!(op.site, peer.site);
    assert_eq!(op.value, sheetcore::sync::ValueWire::Number(88.0));
    let net = guest.net.as_ref().unwrap();
    assert_eq!(net.connected_room_id(), room);
    assert!(op.ts > net.acked_op_ts().max(1));
    assert!(collab.cancelled_offline_drafts.is_empty());
    assert!(collab.rejoin_style_outbox.iter().any(|e| {
        e.doc_uid == guest.doc_uid && e.coord.room_id == room && e.sheet == 0
            && e.items.iter().any(|(r, c, _, st)| (*r, *c) == (5, 2) && st.fill == Some(OFFLINE_FILL))
    }));
    assert!(collab.rejoin_merge_outbox.iter().any(|e| {
        e.doc_uid == guest.doc_uid && e.coord.room_id == room && e.sheet == 0
            && e.rect == (8, 1, 8, 2) && e.on
    }));
}

enum RoomChange {
    InPlace,
    NewTab,
}

fn check_room_change(env: &crate::test_env::TestEnv, mode: RoomChange) {
    use crate::cell_shift::CancelledDraftValue;
    use sheetcore::Value;

    let (mut host, _other_guest) = sort_apps(env);
    let (mut old_host, mut guest) = sort_apps(env);
    let old_room = guest.net.as_ref().unwrap().connected_room_id();
    let source = guest.doc_uid;
    assert!(!old_room.is_empty());

    // Stop the listener as well as the connection so automatic reconnect
    // cannot race the offline cell, style and merge edits.
    old_host.net.take().unwrap().shutdown();
    until(&mut old_host, &mut guest, |_, g| g.doc.collab.room_lost);
    guest.sel = (5, 2);
    guest.sel_end = guest.sel;
    guest.begin_edit(Some("88".into()));
    assert!(guest.commit_edit(None), "{}", guest.status);
    assert!(guest.apply_style_xy(|st, _, _| st.fill = Some(OFFLINE_FILL)));
    guest.sel = (8, 1);
    guest.sel_end = (8, 2);
    guest.toggle_merge(true);
    assert_offline_room_edits(&guest, &old_room);

    guest.doc.collab.room_password = "sort".into();
    guest.dialogs.collab_chart_app.join_addr =
        format!("127.0.0.1:{}", host.net.as_ref().unwrap().port);
    match mode {
        RoomChange::InPlace => guest.join_shared_in_place(),
        RoomChange::NewTab => guest.join_shared(),
    }
    until(&mut host, &mut guest, |_, g| {
        g.doc.collab.joined_doc && !g.doc.collab.in_snapshot && !g.doc.collab.room_lost
    });
    let room = guest.net.as_ref().unwrap().connected_room_id();
    assert!(!room.is_empty());
    assert_ne!(room, old_room);
    assert!(guest.doc.collab.rejoin_outbox.is_none());
    assert!(guest.doc.collab.rejoin_style_outbox.is_empty());
    assert!(guest.doc.collab.rejoin_merge_outbox.is_empty());

    let destination = guest.doc_uid;
    if matches!(mode, RoomChange::InPlace) {
        assert_eq!(guest.doc_uid, source);
        assert!(
            guest.status.contains("工作表坐标已改变") && guest.status.contains("已取消"),
            "expected cancellation status on room change, got: {}",
            guest.status
        );
        let drafts = &guest.doc.collab.cancelled_offline_drafts;
        assert_eq!(drafts.len(), 2, "{drafts:?}");
        assert!(drafts.iter().all(|d| d.room_id == old_room && d.reason == "协作会话已切换"));
        let c6 = drafts.iter().find(|d| (d.sheet, d.row, d.col) == (0, 5, 2)).unwrap();
        assert_eq!(c6.value, CancelledDraftValue::Value { raw: sheetcore::sync::ValueWire::Number(88.0), formula: None });
        assert!(c6.style_changed);
        assert!(drafts.iter().any(|d| {
            d.sheet == 0 && d.merge_rect == Some((8, 1, 8, 2)) && d.merge_on == Some(true)
        }));
    } else {
        assert_ne!(destination, source);
        assert!(guest.doc.collab.cancelled_offline_drafts.is_empty());
    }

    // Wait for a real edit sent after snapshot replay to reach the host.
    guest.sel = (0, 5);
    guest.sel_end = guest.sel;
    guest.begin_edit(Some("42".into()));
    assert!(guest.commit_edit(None), "{}", guest.status);
    until(&mut host, &mut guest, |h, _| h.wb.sheet(0).value(0, 5) == Value::Number(42.0));
    for app in [&host, &guest] {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(5, 2), Value::Empty);
        assert_ne!(app.wb.styles.get(sh.style_of(5, 2)).fill, Some(OFFLINE_FILL));
        assert!(!sh.merges.contains(&(8, 1, 8, 2)));
    }

    if matches!(mode, RoomChange::NewTab) {
        guest.switch_tab(guest.find_tab_by_uid(source).unwrap());
        assert_eq!(guest.doc_uid, source);
        assert_offline_room_edits(&guest, &old_room);
        assert_eq!(guest.wb.sheet(0).value(0, 5), Value::Empty);

        guest.switch_tab(guest.find_tab_by_uid(destination).unwrap());
        assert_eq!(guest.doc_uid, destination);
        assert_eq!(guest.wb.sheet(0).value(0, 5), Value::Number(42.0));
        assert!(!guest.wb.sheet(0).merges.contains(&(8, 1, 8, 2)));
        assert!(guest.doc.collab.cancelled_offline_drafts.is_empty());
    }
}

#[test]
fn room_change_in_place_archives_stale_cell_style_and_merge_edits() {
    let env = crate::test_env::TestEnv::new("room-change-in-place");
    check_room_change(&env, RoomChange::InPlace);
}

#[test]
fn room_change_in_new_tab_preserves_offline_cell_style_and_merge_edits() {
    let env = crate::test_env::TestEnv::new("room-change-new-tab");
    check_room_change(&env, RoomChange::NewTab);
}

#[test]
fn guest_authored_cell_shift_repeated_disconnect_without_offline_edits_creates_no_phantom_edits() {
    use sheetcore::{Value, structural::Structural};
    use std::time::Duration;
    let env = crate::test_env::TestEnv::new("guest-shift-repeated-disconnect");
    for host_does_shift in [true, false] {
        let (mut host, mut guest) = sort_apps(&env);
        assert_eq!(guest.net.as_ref().unwrap().acked_op_ts(), 0);

        // 1. Guest (site 2) authors a partial CellShift moving (1,0)=1.0 -> (2,0)=1.0.
        guest.sel = (1, 0);
        guest.sel_end = (1, 0);
        guest.shift_cells(true, false);
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(2, 0) == Value::Number(1.0)
                && g.wb.sheet(0).value(2, 0) == Value::Number(1.0)
                && g.doc.collab.shift_intro.applied_seq > 0
                && !g.net.as_ref().unwrap().pending_structure()
                && g.net.as_ref().unwrap().acked_op_ts() > 0
        });
        let shift1_seq = guest.doc.collab.shift_intro.applied_seq;
        let shift1_acked = guest.net.as_ref().unwrap().acked_op_ts();
        assert!(shift1_acked > 1, "host must ack guest-authored shift op timestamps");

        // 2. Disconnect #1 (full snapshot resync) with zero offline edits -> repopulates guest peer.cells
        //    with site=2 shift ops and wipes in-memory committed_shift_ts_ranges.
        guest.net.as_ref().unwrap().request_snapshot_resync();
        until(&mut host, &mut guest, |_, g| g.doc.collab.room_lost);
        until(&mut host, &mut guest, |_, g| {
            g.doc.collab.joined_doc && !g.doc.collab.in_snapshot && !g.doc.collab.room_lost && g.doc.collab.shift_intro.applied_seq == shift1_seq
        });
        assert!(
            guest.net.as_ref().unwrap().acked_op_ts() >= shift1_acked,
            "Welcome must carry host_acked_ts across reconnect"
        );
        assert!(guest.doc.collab.rejoin_outbox.is_none());

        // 3. Disconnect #2 with ZERO offline edits while host commits either another CellShift
        //    or a whole-row Structural.
        guest.net.as_ref().unwrap().disconnect_socket_for_test();
        until(&mut host, &mut guest, |_, g| g.doc.collab.room_lost);

        if host_does_shift {
            host.sel = (1, 0);
            host.sel_end = (1, 0);
            host.shift_cells(true, false);
            until(&mut host, &mut guest, |h, _| {
                h.wb.sheet(0).value(3, 0) == Value::Number(1.0)
                    && h.doc.collab.shift_intro.applied_seq > shift1_seq
            });
            until(&mut host, &mut guest, |_, g| {
                g.doc.collab.joined_doc
                    && !g.doc.collab.in_snapshot
                    && !g.doc.collab.room_lost
                    && g.doc.collab.shift_intro.applied_seq > shift1_seq
            });
            for _ in 0..15 {
                host.poll_net();
                guest.poll_net();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                guest.doc.collab.snapshot_is_delta,
                "zero offline edits must not trigger a spurious delta->full resync"
            );
            assert!(
                !guest.status.contains("已取消"),
                "must not show false cancellation banner: {}",
                guest.status
            );
            assert!(guest.doc.collab.rejoin_outbox.is_none());
            for app in [&host, &guest] {
                let sh = app.wb.sheet(0);
                assert_eq!(sh.value(0, 0), Value::Number(2.0));
                assert_eq!(sh.value(1, 0), Value::Empty);
                assert_eq!(sh.value(2, 0), Value::Empty);
                assert_eq!(sh.value(3, 0), Value::Number(1.0));
            }
        } else {
            let ins = Structural::InsertRows { at: 0, n: 2 };
            sheetcore::structural::apply_structural_wb(&mut host.wb, 0, &ins);
            host.shift_collab_coordinates(0, &ins);
            host.net.as_ref().unwrap().broadcast_structural(0, &ins).unwrap();
            until(&mut host, &mut guest, |_, g| {
                g.doc.collab.joined_doc
                    && !g.doc.collab.in_snapshot
                    && !g.doc.collab.room_lost
                    && g.net.as_ref().unwrap().structure_seen() == 1
            });
            for _ in 0..15 {
                host.poll_net();
                guest.poll_net();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                !guest.status.contains("补发"),
                "committed guest shift ops must not replay as phantom edits: {}",
                guest.status
            );
            assert!(guest.doc.collab.rejoin_outbox.is_none());
            for app in [&host, &guest] {
                let sh = app.wb.sheet(0);
                assert_eq!(sh.value(0, 0), Value::Empty);
                assert_eq!(sh.value(1, 0), Value::Empty);
                assert_eq!(sh.value(2, 0), Value::Number(2.0));
                assert_eq!(sh.value(3, 0), Value::Empty);
                assert_eq!(sh.value(4, 0), Value::Number(1.0));
            }
        }
    }
}

#[test]
fn phase3_tx_room_cell_shift_tx_patch_wire_compat_undo_redo_and_conflict_guard() {
    use sheetcore::{
        cell_shift_patch::CellShiftPatch,
        cells::Shift,
        structural::CellShift,
        tx::{TxIntent, TxPatch},
        Cell, CellRef, Value,
    };
    let env = crate::test_env::TestEnv::new("p3-tx-room-shift");
    let (mut host, mut guest) = sort_apps(&env);

    // Put a formula referencing the shifted cell and verify TxPatch JSON wire parity.
    host.wb.sheet_mut(0).set(
        0,
        2,
        Cell {
            value: Value::Empty,
            formula: Some("=A2*10".into()),
        },
    );
    host.recalc_and_broadcast(&[(0, 0, 2)]);
    host.set_comment_cell(0, 1, 0, "tx note", Some("Host"), false)
        .unwrap();
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(0, 2) == Value::Number(10.0)
            && g.wb.sheet(0).value(0, 2) == Value::Number(10.0)
            && g.wb.sheet(0).notes.contains_key(&CellRef::new(1, 0))
    });

    // Wire parity check: TxPatch::prepare serializes identically to CellShiftPatch.
    let op = CellShift::new((1, 0, 1, 0), Shift::Vertical, true);
    let tx_patch = TxPatch::prepare(&guest.wb, &TxIntent::from_cell_shift(0, &op))
        .expect("TxPatch::prepare must succeed");
    let tx_json = serde_json::to_string(&tx_patch).unwrap();
    let legacy_patch: CellShiftPatch =
        serde_json::from_str(&tx_json).expect("TxPatch wire JSON must deserialize as CellShiftPatch");
    assert_eq!(tx_patch.as_cell_shift(), Some(&legacy_patch));
    let roundtrip: TxPatch = serde_json::from_str(&tx_json).unwrap();
    assert_eq!(roundtrip, tx_patch);

    // Guest executes room CellShift (goes through WorkbookTx::preflight + TxPatch::prepare + apply_tx_effects).
    guest.caches.cf_stats_gen = 64;
    guest.caches.invalid_gen = 64;
    host.caches.cf_stats_gen = 64;
    host.caches.invalid_gen = 64;
    guest.sel = (1, 0);
    guest.sel_end = (1, 0);
    guest.shift_cells(true, false);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(2, 0) == Value::Number(1.0)
            && g.wb.sheet(0).value(2, 0) == Value::Number(1.0)
            && g.undo.depth() == (1, 0)
    });
    assert_eq!(guest.caches.cf_stats_gen, u64::MAX);
    assert_eq!(guest.caches.invalid_gen, u64::MAX);
    assert_eq!(host.caches.cf_stats_gen, u64::MAX);
    assert_eq!(host.caches.invalid_gen, u64::MAX);
    for peer in [&host, &guest] {
        let sh = peer.wb.sheet(0);
        assert_eq!(sh.value(1, 0), Value::Empty);
        assert_eq!(sh.value(2, 0), Value::Number(1.0));
        assert_eq!(sh.get(0, 2).unwrap().formula.as_deref(), Some("=A3*10"));
        assert_eq!(sh.value(0, 2), Value::Number(10.0));
        assert!(sh.notes.contains_key(&CellRef::new(2, 0)));
    }

    // Undo and Redo via unified Entry::Tx(TxDelta::RoomPatch).
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(1, 0) == Value::Number(1.0)
            && g.wb.sheet(0).value(1, 0) == Value::Number(1.0)
            && g.undo.depth() == (0, 1)
    });
    assert_eq!(
        host.wb.sheet(0).get(0, 2).unwrap().formula.as_deref(),
        Some("=A2*10")
    );
    assert!(host.wb.sheet(0).notes.contains_key(&CellRef::new(1, 0)));

    assert!(guest.apply_undo(true), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(2, 0) == Value::Number(1.0)
            && g.wb.sheet(0).value(2, 0) == Value::Number(1.0)
            && g.undo.depth() == (1, 0)
    });

    // Host modifies a shifted cell -> guest Undo must be blocked by conflict guard & preserve history.
    host.wb.sheet_mut(0).set(
        2,
        0,
        Cell {
            value: Value::Number(99.0),
            formula: None,
        },
    );
    host.recalc_and_broadcast(&[(0, 2, 0)]);
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).value(2, 0) == Value::Number(99.0)
    });
    assert!(!guest.apply_undo(false));
    assert_eq!(guest.undo.depth(), (1, 0), "conflicting undo must retain room shift history");
    assert_eq!(guest.wb.sheet(0).value(2, 0), Value::Number(99.0));
}

#[test]
fn phase5_tx_room_defined_names_add_edit_delete_undo_and_late_join() {
    use sheetcore::{tx::DefinedNameIntent, Cell, Value};
    let env = crate::test_env::TestEnv::new("p5-tx-room-names");
    let (mut host, mut guest) = sort_apps(&env);

    host.wb.sheet_mut(0).set(
        0,
        3,
        Cell {
            value: Value::Empty,
            formula: Some("=TaxRate*100".into()),
        },
    );
    host.recalc_and_broadcast(&[(0, 0, 3)]);
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0)
            .get(0, 3)
            .is_some_and(|c| c.formula.as_deref() == Some("=TaxRate*100"))
    });

    // 1) Guest adds DefinedName via RoomTx -> both converge & recalc formula to 20.
    assert!(
        guest
            .submit_defined_name_intent(
                DefinedNameIntent::Define {
                    name: "TaxRate".into(),
                    scope: None,
                    formula: "0.2".into(),
                },
                "定义名称 TaxRate",
                (0, 0, 0),
            )
            .unwrap()
    );
    until(&mut host, &mut guest, |h, g| {
        h.wb.names.iter().any(|(n, _, f)| n == "TaxRate" && f == "0.2")
            && g.wb.names.iter().any(|(n, _, f)| n == "TaxRate" && f == "0.2")
            && h.wb.sheet(0).value(0, 3) == Value::Number(20.0)
            && g.wb.sheet(0).value(0, 3) == Value::Number(20.0)
            && !g.net.as_ref().unwrap().pending_structure()
    });
    assert_eq!(guest.undo.depth(), (1, 0));

    // 2) Host updates DefinedName to 0.5 -> both converge & recalc to 50.
    let idx = host
        .wb
        .names
        .iter()
        .position(|(n, _, _)| n == "TaxRate")
        .unwrap();
    assert!(
        host.submit_defined_name_intent(
            DefinedNameIntent::Update {
                index: idx,
                name: "TaxRate".into(),
                scope: None,
                formula: "0.5".into(),
            },
            "编辑名称",
            (0, 0, 0),
        )
        .unwrap()
    );
    until(&mut host, &mut guest, |h, g| {
        h.wb.names.iter().any(|(n, _, f)| n == "TaxRate" && f == "0.5")
            && g.wb.names.iter().any(|(n, _, f)| n == "TaxRate" && f == "0.5")
            && h.wb.sheet(0).value(0, 3) == Value::Number(50.0)
            && g.wb.sheet(0).value(0, 3) == Value::Number(50.0)
            && !h.net.as_ref().unwrap().pending_structure()
    });

    // 3) Late joiner receives updated DefinedNames via CellShiftOverlay and evaluates formula to 50.
    let mut late = late_join(&env, &guest, |_| {});
    until(&mut host, &mut late, |_, l| {
        l.doc.collab.joined_doc
            && !l.doc.collab.in_snapshot
            && l.wb.names.iter().any(|(n, _, f)| n == "TaxRate" && f == "0.5")
            && l.wb.sheet(0).value(0, 3) == Value::Number(50.0)
    });

    // 4) Host Undo -> reverts to 0.2 (20.0) on all peers; Redo -> back to 0.5 (50.0).
    assert!(host.apply_undo(false), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(0, 3) == Value::Number(20.0)
            && g.wb.sheet(0).value(0, 3) == Value::Number(20.0)
    });
    until(&mut host, &mut late, |_, l| {
        l.wb.sheet(0).value(0, 3) == Value::Number(20.0)
    });

    assert!(host.apply_undo(true), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(0, 3) == Value::Number(50.0)
            && g.wb.sheet(0).value(0, 3) == Value::Number(50.0)
    });

    // 5) Guest deletes DefinedName -> converges across host and guest.
    let del_idx = guest
        .wb
        .names
        .iter()
        .position(|(n, _, _)| n == "TaxRate")
        .unwrap();
    assert!(
        guest
            .submit_defined_name_intent(
                DefinedNameIntent::Remove { index: del_idx },
                "删除名称",
                (0, 0, 0),
            )
            .unwrap()
    );
    until(&mut host, &mut guest, |h, g| {
        !h.wb.names.iter().any(|(n, _, _)| n == "TaxRate")
            && !g.wb.names.iter().any(|(n, _, _)| n == "TaxRate")
    });
}

#[test]
fn phase5_tx_room_axis_permute_converges_and_fences_locks_and_rejoin_outbox() {
    use sheetcore::{
        charts::{Chart, ChartKind, Series},
        sparkline::Sparkline,
        Cell, Value,
    };
    let env = crate::test_env::TestEnv::new("p5-tx-room-axis-permute");
    let baseline = |wb: &mut sheetcore::Workbook| {
        let sh = wb.sheet_mut(0);
        sh.charts.push(Chart {
            kind: ChartKind::Column,
            title: "MoveChart".into(),
            anchor: (0, 5, 8, 10),
            source_range: "Sheet1!$A$1:$A$2".into(),
            series: vec![Series {
                name: "S1".into(),
                val_ref: "Sheet1!$A$1:$A$2".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        sh.sparklines.push(Sparkline {
            r: 0,
            c: 3,
            rect: (0, 0, 0, 1),
            ..Default::default()
        });
    };
    let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
    // sort_apps_with_baseline seeds A1=2 (bold), A2=1; add A3=3 and B4='=A1*10+A2' (=21).
    host.wb.sheet_mut(0).set(2, 0, Cell { value: Value::Number(3.0), formula: None });
    host.wb.sheet_mut(0).set(
        3,
        1,
        Cell {
            value: Value::Empty,
            formula: Some("=A1*10+A2".into()),
        },
    );
    host.recalc_and_broadcast(&[(0, 2, 0), (0, 3, 1)]);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(3, 1) == Value::Number(21.0)
            && g.wb.sheet(0).value(2, 0) == Value::Number(3.0)
            && g.wb.sheet(0).value(3, 1) == Value::Number(21.0)
    });

    // 1) Host holds an active cell lock on row 0 -> guest AxisPermute across row 0 must be rejected!
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.editor.edit_sheet = Some(0);
    host.editor.edit_sel = Some((0, 0));
    host.doc.collab.pending_edit = Some("2".into());
    host.net.as_ref().unwrap().request_lock(0, 0, 0, "H");
    until(&mut host, &mut guest, |h, g| {
        h.doc.collab.my_lock == Some((0, 0, 0)) && g.doc.collab.locks.is_locked_by_other(0, 0, 0, 2)
    });
    assert!(!guest.move_axis_headers(true, 0, 1, 3));
    assert!(
        guest.status.contains("正在编辑"),
        "expected lock conflict rejection, got: {}",
        guest.status
    );
    host.editing = None;
    host.doc.collab.pending_edit = None;
    host.editor.edit_sel = None;
    host.editor.edit_sheet = None;
    host.doc.collab.my_lock = None;
    host.doc.collab.locks.release(0, 0, 0, 1);
    host.net.as_ref().unwrap().release_lock(0, 0, 0);
    until(&mut host, &mut guest, |h, g| {
        !h.doc.collab.locks.is_locked_by_other(0, 0, 0, 2) && !g.doc.collab.locks.is_locked_by_other(0, 0, 0, 2)
    });

    // Place a remote cursor on row 0 from host so we verify cursor permutation too.
    host.net.as_ref().unwrap().broadcast_cursor(sheetcore::sync::Cursor {
        site: 1,
        name: "H".into(),
        color: 1,
        sheet: 0,
        row: 0,
        col: 0,
        end_row: Some(0),
        end_col: Some(0),
    });
    until(&mut host, &mut guest, |_, g| {
        g.doc.collab.remote.get(&1).is_some_and(|c| c.3 == 0 && c.4 == 0)
    });

    // 2) Guest executes move_axis_headers (move row 0 before drop=3 -> ends up at row 2!).
    let host_epoch_before = host.wb.coord_epoch();
    let guest_epoch_before = guest.wb.coord_epoch();
    assert!(guest.move_axis_headers(true, 0, 1, 3), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(2, 0) == Value::Number(2.0)
            && g.wb.sheet(0).value(2, 0) == Value::Number(2.0)
            && !g.net.as_ref().unwrap().pending_structure()
    });
    assert!(host.wb.coord_epoch() > host_epoch_before);
    assert!(guest.wb.coord_epoch() > guest_epoch_before);
    assert!(guest.doc.collab.shift_intro.applied_seq > 0);
    assert!(host.doc.collab.shift_intro.applied_seq > 0);
    // Remote cursor on row 0 moved to row 2 on guest.
    assert_eq!(guest.doc.collab.remote.get(&1).map(|c| (c.3, c.4)), Some((2, 0)));

    for peer in [&host, &guest] {
        let sh = peer.wb.sheet(0);
        assert_eq!(sh.value(0, 0), Value::Number(1.0));
        assert_eq!(sh.value(1, 0), Value::Number(3.0));
        assert_eq!(sh.value(2, 0), Value::Number(2.0));
        // Bold style followed row 0 -> row 2.
        assert!(peer.wb.styles.get(sh.style_of(2, 0)).bold);
        assert!(!peer.wb.styles.get(sh.style_of(0, 0)).bold);
        // Formula =A1*10+A2 rewrote to =A3*10+A1 -> 2*10+1 = 21!
        assert_eq!(sh.get(3, 1).unwrap().formula.as_deref(), Some("=A3*10+A1"));
        assert_eq!(sh.value(3, 1), Value::Number(21.0));
        // Sparkline anchor & rect moved from row 0 to row 2.
        assert_eq!(sh.sparklines.len(), 1);
        assert_eq!((sh.sparklines[0].r, sh.sparklines[0].c), (2, 3));
        assert_eq!(sh.sparklines[0].rect, (2, 0, 2, 1));
    }

    // 3) Stale rejoin outbox captured at old shift_seq (0) is fenced & discarded cleanly.
    let stale_coord = crate::cell_shift::OutboxCoord {
        room_id: guest.net.as_ref().unwrap().connected_room_id(),
        epoch: crate::net::CoordEpoch {
            struct_rev: 0,
            shift_seq: 0,
        },
    };
    guest.doc.collab.rejoin_outbox = Some((
        guest.doc_uid,
        vec![sheetcore::sync::Op {
            site: 2,
            sheet: 0,
            row: 0,
            col: 0,
            ts: 9999,
            value: sheetcore::sync::ValueWire::Number(777.0),
            formula: None,
        }],
    ));
    guest.doc.collab.rejoin_outbox_meta = Some(crate::cell_shift::RejoinOutboxMeta {
        doc_uid: guest.doc_uid,
        coord: stale_coord,
    });
    assert_eq!(guest.discard_stale_rejoin_outboxes(), 1);
    assert!(guest.doc.collab.rejoin_outbox.is_none());

    // 4) Late joiner receives full authoritative post-permute state.
    let mut late = late_join(&env, &guest, baseline);
    until(&mut host, &mut late, |_, l| {
        l.doc.collab.joined_doc
            && !l.doc.collab.in_snapshot
            && l.wb.sheet(0).value(2, 0) == Value::Number(2.0)
            && l.wb.sheet(0).value(3, 1) == Value::Number(21.0)
            && l.wb.sheet(0).sparklines.first().is_some_and(|sp| sp.r == 2)
    });

    // 5) Guest Undo -> reverts row 2 back to row 0 across host and guest; Redo -> back to row 2.
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(0, 0) == Value::Number(2.0)
            && g.wb.sheet(0).value(0, 0) == Value::Number(2.0)
            && h.wb.sheet(0).sparklines.first().is_some_and(|sp| sp.r == 0)
            && g.wb.sheet(0).sparklines.first().is_some_and(|sp| sp.r == 0)
    });
    assert!(guest.apply_undo(true), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).value(2, 0) == Value::Number(2.0)
            && g.wb.sheet(0).value(2, 0) == Value::Number(2.0)
            && h.wb.sheet(0).sparklines.first().is_some_and(|sp| sp.r == 2)
            && g.wb.sheet(0).sparklines.first().is_some_and(|sp| sp.r == 2)
    });
}

#[test]
fn phase5_tx_room_cell_shift_updates_chart_and_sparkline_and_rejects_straddling_sparkline() {
    use sheetcore::{
        charts::{Chart, ChartKind, Series},
        sparkline::Sparkline,
        Cell, Value,
    };
    let env = crate::test_env::TestEnv::new("p5-tx-room-shift-chart-spark");
    let baseline = |wb: &mut sheetcore::Workbook| {
        let sh = wb.sheet_mut(0);
        // Chart referencing column A rows 2..4 (0-based 1..=3)
        sh.charts.push(Chart {
            kind: ChartKind::Line,
            title: "Trend".into(),
            anchor: (0, 4, 8, 10),
            source_range: "Sheet1!$A$2:$A$4".into(),
            series: vec![Series {
                name: "Values".into(),
                val_ref: "Sheet1!$A$2:$A$4".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        // Wholly-in-band vertical sparkline in column A (anchor at A6, data A2:A4)
        sh.sparklines.push(Sparkline {
            r: 5,
            c: 0,
            rect: (1, 0, 3, 0),
            ..Default::default()
        });
    };
    let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
    host.wb.sheet_mut(0).set(2, 0, Cell { value: Value::Number(30.0), formula: None });
    host.wb.sheet_mut(0).set(3, 0, Cell { value: Value::Number(40.0), formula: None });
    host.recalc_and_broadcast(&[(0, 2, 0), (0, 3, 0)]);
    until(&mut host, &mut guest, |_, g| {
        g.wb.sheet(0).value(2, 0) == Value::Number(30.0)
            && g.wb.sheet(0).value(3, 0) == Value::Number(40.0)
    });

    // 1) Guest inserts a cell at A2 (shift down in column A): Chart val_ref -> $A$3:$A$5, Sparkline -> anchor (6,0), rect (2,0,4,0).
    guest.sel = (1, 0);
    guest.sel_end = (1, 0);
    guest.shift_cells(true, false);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).charts[0].series[0].val_ref == "Sheet1!$A$3:$A$5"
            && g.wb.sheet(0).charts[0].series[0].val_ref == "Sheet1!$A$3:$A$5"
            && h.wb.sheet(0).sparklines[0].r == 6
            && g.wb.sheet(0).sparklines[0].r == 6
            && h.wb.sheet(0).sparklines[0].rect == (2, 0, 4, 0)
            && g.wb.sheet(0).sparklines[0].rect == (2, 0, 4, 0)
            && !g.net.as_ref().unwrap().pending_structure()
    });

    // Late joiner sees updated chart ref and shifted sparkline via CellShiftOverlay.
    let mut late = late_join(&env, &guest, baseline);
    until(&mut host, &mut late, |_, l| {
        l.doc.collab.joined_doc
            && !l.doc.collab.in_snapshot
            && l.wb.sheet(0).charts[0].series[0].val_ref == "Sheet1!$A$3:$A$5"
            && l.wb.sheet(0).sparklines[0].r == 6
            && l.wb.sheet(0).sparklines[0].rect == (2, 0, 4, 0)
    });

    // 2) Undo & Redo restore chart series ref and sparkline identically across host & guest.
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).charts[0].series[0].val_ref == "Sheet1!$A$2:$A$4"
            && g.wb.sheet(0).charts[0].series[0].val_ref == "Sheet1!$A$2:$A$4"
            && h.wb.sheet(0).sparklines[0].r == 5
            && g.wb.sheet(0).sparklines[0].r == 5
            && h.wb.sheet(0).sparklines[0].rect == (1, 0, 3, 0)
            && g.wb.sheet(0).sparklines[0].rect == (1, 0, 3, 0)
    });
    assert!(guest.apply_undo(true), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).charts[0].series[0].val_ref == "Sheet1!$A$3:$A$5"
            && g.wb.sheet(0).charts[0].series[0].val_ref == "Sheet1!$A$3:$A$5"
            && h.wb.sheet(0).sparklines[0].r == 6
            && g.wb.sheet(0).sparklines[0].r == 6
    });

    // 3) Band-straddling horizontal sparkline (A10:C10) with vertical shift in column A only -> rejected cleanly!
    host.wb.sheet_mut(0).sparklines.push(Sparkline {
        r: 9,
        c: 4,
        rect: (9, 0, 9, 2),
        ..Default::default()
    });
    let epoch_before = host.wb.coord_epoch();
    host.sel = (8, 0);
    host.sel_end = (8, 0);
    host.shift_cells(true, false);
    assert!(
        host.status.contains("迷你图"),
        "straddling sparkline must reject with Chinese status: {}",
        host.status
    );
    assert_eq!(host.wb.coord_epoch(), epoch_before);
}

#[test]
fn phase5_tx_room_tx_reconnect_receipt_clears_pending_structure() {
    use sheetcore::sync::CellShiftPhase;
    use sheetcore::tx::{DefinedNameIntent, DefinedNamesPatch, RoomTxPatch};
    use std::sync::Arc;

    let env = crate::test_env::TestEnv::new("phase5-room-tx-receipt");
    let (mut host, mut guest) = sort_apps(&env);

    // Commit a guest-authored DefinedNames RoomTx with a known transaction id so host's
    // journal records it as guest's latest receipt.
    let intent = DefinedNameIntent::Define {
        name: "ReceiptRate".into(),
        scope: None,
        formula: "0.25".into(),
    };
    let patch = Arc::new(RoomTxPatch::DefinedNames(
        DefinedNamesPatch::prepare(&guest.wb, &intent).expect("prepare DefinedNamesPatch"),
    ));
    let tx_id = 0x5152_5354u64;
    guest
        .net
        .as_ref()
        .unwrap()
        .request_room_tx(tx_id, CellShiftPhase::Forward, patch.clone())
        .expect("send RoomTxRequest");
    until(&mut host, &mut guest, |h, g| {
        h.wb.names.iter().any(|(n, _, _)| n == "ReceiptRate")
            && g.wb.names.iter().any(|(n, _, _)| n == "ReceiptRate")
            && !g.net.as_ref().unwrap().pending_structure()
    });

    // Simulate guest having missed the live RoomTxCommitted before reconnecting:
    // clear undo history, re-arm room_tx_pending + pending_structure for tx_id, and
    // trigger a real snapshot resync so host delivers Msg::RoomTxReceipt.
    guest.undo.clear();
    guest
        .net
        .as_ref()
        .unwrap()
        .arm_room_tx_pending_for_test(tx_id, CellShiftPhase::Forward, patch);
    assert!(guest.net.as_ref().unwrap().pending_structure());
    guest.net.as_ref().unwrap().request_snapshot_resync();
    until(&mut host, &mut guest, |_, g| g.doc.collab.room_lost);
    until(&mut host, &mut guest, |_, g| {
        g.doc.collab.joined_doc
            && !g.doc.collab.in_snapshot
            && !g.doc.collab.room_lost
            && g.undo.depth() == (1, 0)
            && !g.net.as_ref().unwrap().pending_structure()
    });

    // Subsequent RoomTx from guest must NOT be stuck behind pending_structure.
    assert!(
        guest
            .submit_defined_name_intent(
                DefinedNameIntent::Define {
                    name: "AfterReceipt".into(),
                    scope: None,
                    formula: "0.5".into(),
                },
                "定义名称 AfterReceipt",
                (0, 0, 0),
            )
            .unwrap()
    );
    until(&mut host, &mut guest, |h, g| {
        h.wb.names.iter().any(|(n, _, _)| n == "AfterReceipt")
            && g.wb.names.iter().any(|(n, _, _)| n == "AfterReceipt")
            && !g.net.as_ref().unwrap().pending_structure()
    });
}

fn seed_phase6_a1_rich_metadata_baseline(wb: &mut sheetcore::Workbook) {
    use sheetcore::{
        charts::{Chart, ChartKind, Series},
        pivot::Agg,
        pivot_engine::PivotTableModel,
        pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField},
        protection::ProtectedRange,
        scenarios::Scenario,
        sort_filter::Filter,
        sparkline::Sparkline,
        table::Table,
    };
    let sh = wb.sheet_mut(0);
    // Keep A1=2, A2=1 seeded by `sort_apps_with_baseline`; attach rich metadata matching A1:B2.
    sh.tables.push(Table {
        name: "Table1".into(),
        display: "Table1".into(),
        range: (0, 0, 1, 1),
        columns: vec!["Item".into(), "Val".into()],
        column_ids: vec![1, 2],
        header_row: true,
        totals_row: false,
        ..Default::default()
    });
    sh.rows.set(0, 60.0);
    sh.cols.set(0, 140.0);
    sh.hidden_rows_user.insert(1);
    sh.hidden_cols.insert(1);
    sh.freeze = Some((1, 1));
    sh.filter = Some(Filter::new(0, 0, 1, 1));
    sh.protected_ranges
        .push(ProtectedRange::new("EditA1B2", vec![(0, 0, 1, 1)], ""));
    let mut sc = Scenario::new("BaseCase");
    sc.cells = vec![((0, 0), "2".into()), ((1, 1), "42".into())];
    sh.scenarios.push(sc);
    sh.charts.push(Chart {
        kind: ChartKind::Column,
        title: "A1Chart".into(),
        anchor: (0, 5, 8, 10),
        source_range: "Sheet1!$A$1:$B$2".into(),
        series: vec![Series {
            name: "Val".into(),
            val_ref: "Sheet1!$B$1:$B$2".into(),
            ..Default::default()
        }],
        ..Default::default()
    });
    sh.sparklines.push(Sparkline {
        r: 0,
        c: 4,
        rect: (0, 1, 1, 1),
        ..Default::default()
    });
    let src_name = wb.sheets[0].name.clone();
    let src_id = Some(wb.sheets[0].identity);
    let mut model = PivotTableModel::new(
        "PivotA1".into(),
        src_name,
        src_id,
        0,
        (6, 0),
        PivotSpec2 {
            source: (0, 0, 1, 1),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        },
    );
    model.rect = (6, 0, 8, 1);
    wb.pivots.push(model);
}

fn seed_phase6_a1_live_cells(host: &mut SheetApp, guest: &mut SheetApp) {
    use sheetcore::{Cell, Value};
    host.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Number(100.0), formula: None });
    host.wb.sheet_mut(0).set(1, 1, Cell { value: Value::Number(42.0), formula: None });
    host.wb.sheet_mut(0).set(2, 0, Cell { value: Value::Number(3.0), formula: None });
    host.wb.sheet_mut(0).set(2, 1, Cell { value: Value::Number(10.0), formula: None });
    host.wb.sheet_mut(0).set(3, 0, Cell { value: Value::Number(4.0), formula: None });
    host.wb.sheet_mut(0).set(3, 1, Cell { value: Value::Number(20.0), formula: None });
    host.wb.sheet_mut(0).set(4, 0, Cell { value: Value::Empty, formula: Some("=B2+B3".into()) });
    host.recalc_and_broadcast(&[
        (0, 0, 1),
        (0, 1, 1),
        (0, 2, 0),
        (0, 2, 1),
        (0, 3, 0),
        (0, 3, 1),
        (0, 4, 0),
    ]);
    until(host, guest, |h, g| {
        h.wb.sheet(0).value(4, 0) == Value::Number(52.0)
            && g.wb.sheet(0).value(4, 0) == Value::Number(52.0)
            && g.wb.sheet(0).value(3, 1) == Value::Number(20.0)
    });
}

fn assert_phase6_a1_metadata_matches_host(host: &SheetApp, peer: &SheetApp, label: &str) {
    let h = host.wb.sheet(0);
    let p = peer.wb.sheet(0);
    assert_eq!(p.tables, h.tables, "{label}: tables mismatch");
    for r in 0..8u32 {
        assert!(
            (p.rows.size(r) - h.rows.size(r)).abs() < 1e-4,
            "{label}: row {r} height mismatch (peer={}, host={})",
            p.rows.size(r),
            h.rows.size(r)
        );
    }
    for c in 0..8u32 {
        assert!(
            (p.cols.size(c) - h.cols.size(c)).abs() < 1e-4,
            "{label}: col {c} width mismatch (peer={}, host={})",
            p.cols.size(c),
            h.cols.size(c)
        );
    }
    assert_eq!(p.hidden_rows, h.hidden_rows, "{label}: hidden_rows mismatch");
    assert_eq!(
        p.hidden_rows_user, h.hidden_rows_user,
        "{label}: hidden_rows_user mismatch"
    );
    assert_eq!(p.hidden_cols, h.hidden_cols, "{label}: hidden_cols mismatch");
    assert_eq!(p.freeze, h.freeze, "{label}: freeze mismatch");
    assert_eq!(p.filter, h.filter, "{label}: filter mismatch");
    assert_eq!(
        p.protected_ranges, h.protected_ranges,
        "{label}: protected_ranges mismatch"
    );
    assert_eq!(p.scenarios, h.scenarios, "{label}: scenarios mismatch");
    assert_eq!(p.charts.len(), h.charts.len(), "{label}: charts len mismatch");
    for (pc, hc) in p.charts.iter().zip(h.charts.iter()) {
        assert_eq!(pc.anchor, hc.anchor, "{label}: chart anchor mismatch");
        assert_eq!(pc.source_range, hc.source_range, "{label}: chart source_range mismatch");
        assert_eq!(pc.series.len(), hc.series.len(), "{label}: chart series len mismatch");
        for (ps, hs) in pc.series.iter().zip(hc.series.iter()) {
            assert_eq!(ps.val_ref, hs.val_ref, "{label}: chart series val_ref mismatch");
        }
    }
    assert_eq!(p.sparklines, h.sparklines, "{label}: sparklines mismatch");
    assert_eq!(
        peer.wb.pivots.len(),
        host.wb.pivots.len(),
        "{label}: pivots len mismatch"
    );
    for (pp, hp) in peer.wb.pivots.iter().zip(host.wb.pivots.iter()) {
        assert_eq!(pp.target_sheet, hp.target_sheet, "{label}: pivot sheet mismatch");
        assert_eq!(pp.spec.source, hp.spec.source, "{label}: pivot source mismatch");
        assert_eq!(pp.rect, hp.rect, "{label}: pivot output mismatch");
        assert_eq!(pp.name, hp.name, "{label}: pivot name mismatch");
    }
    // Verify live layout cache on peer reflects updated heights/widths & hidden axes.
    let (p_cols, p_rows) = peer.view_axes();
    let (h_cols, h_rows) = host.view_axes();
    for r in 0..8u32 {
        assert!(
            (p_rows.size(r) - h_rows.size(r)).abs() < 1e-4,
            "{label}: view_axes row {r} mismatch"
        );
    }
    for c in 0..8u32 {
        assert!(
            (p_cols.size(c) - h_cols.size(c)).abs() < 1e-4,
            "{label}: view_axes col {c} mismatch"
        );
    }
    for r in 0..6u32 {
        for c in 0..6u32 {
            assert_eq!(
                p.value(r, c),
                h.value(r, c),
                "{label}: cell ({r},{c}) value mismatch"
            );
            assert_eq!(
                p.formula_of(r, c),
                h.formula_of(r, c),
                "{label}: cell ({r},{c}) formula mismatch"
            );
        }
    }
}

#[test]
fn phase6_a1_axis_permute_late_join_restores_all_metadata_row_and_col_moves() {
    let env = crate::test_env::TestEnv::new("p6-a1-late-join-meta");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, seed_phase6_a1_rich_metadata_baseline);
    seed_phase6_a1_live_cells(&mut host, &mut guest);

    // 1) Row move: move rows 0..=1 before drop=4 -> Table1 A1:B2 moves to A3:B4, row 0 height 60 -> row 2.
    assert!(guest.move_axis_headers(true, 0, 2, 4), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).tables.first().is_some_and(|t| t.range == (2, 0, 3, 1))
            && g.wb.sheet(0).tables.first().is_some_and(|t| t.range == (2, 0, 3, 1))
            && !g.net.as_ref().unwrap().pending_structure()
    });
    assert!((host.wb.sheet(0).rows.size(2) - 60.0).abs() < 1e-4);
    assert!(host.wb.sheet(0).hidden_rows_user.contains(&3));
    assert!(!host.wb.sheet(0).hidden_rows_user.contains(&1));
    assert_phase6_a1_metadata_matches_host(&host, &guest, "online-after-row-move");

    // Third client joins from unsaved original disk baseline (host has NOT saved).
    let mut late_row = late_join(&env, &guest, seed_phase6_a1_rich_metadata_baseline);
    // Prime late_row's view_axes cache before snapshot completes to verify cache invalidation.
    let _ = late_row.view_axes();
    until(&mut host, &mut late_row, |_, l| {
        l.doc.collab.joined_doc && !l.doc.collab.in_snapshot && l.doc.collab.shift_intro.applied_seq > 0
    });
    assert!(!late_row.doc.collab.snapshot_is_delta);
    assert_eq!(late_row.wb.sheet(0).tables[0].range, (2, 0, 3, 1));
    assert!((late_row.wb.sheet(0).rows.size(2) - 60.0).abs() < 1e-4);
    assert_phase6_a1_metadata_matches_host(&host, &late_row, "late-join-after-row-move");

    // 2) Column move: move cols 0..=1 before drop=4 -> Table1 A3:B4 moves to C3:D4, col 0 width 140 -> col 2.
    let prev_seq = host.doc.collab.shift_intro.applied_seq;
    assert!(guest.move_axis_headers(false, 0, 2, 4), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.doc.collab.shift_intro.applied_seq > prev_seq
            && g.doc.collab.shift_intro.applied_seq > prev_seq
            && h.wb.sheet(0).tables[0].range == (2, 2, 3, 3)
            && g.wb.sheet(0).tables[0].range == (2, 2, 3, 3)
            && !g.net.as_ref().unwrap().pending_structure()
    });
    assert!((host.wb.sheet(0).cols.size(2) - 140.0).abs() < 1e-4);
    assert!(host.wb.sheet(0).hidden_cols.contains(&3));
    assert!(!host.wb.sheet(0).hidden_cols.contains(&1));
    assert_phase6_a1_metadata_matches_host(&host, &guest, "online-after-col-move");

    // Another late joiner from unsaved disk baseline sees BOTH row + col moves across all metadata.
    let mut late_col = {
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.wb.path = Some(env.path("late_col.xlsx"));
        seed_phase6_a1_rich_metadata_baseline(&mut app.wb);
        let addr = &guest.net.as_ref().unwrap().addr;
        app.net = Some(crate::net::join(4, "LateCol".into(), "doc".into(), addr, "sort".into()).unwrap());
        app.doc.collab.peer = Some(sheetcore::sync::Peer::new(4));
        app.undo.set_site(4);
        app
    };
    let _ = late_col.view_axes();
    until(&mut host, &mut late_col, |_, l| {
        l.doc.collab.joined_doc && !l.doc.collab.in_snapshot && l.doc.collab.shift_intro.applied_seq > prev_seq
    });
    assert_eq!(late_col.wb.sheet(0).tables[0].range, (2, 2, 3, 3));
    assert!((late_col.wb.sheet(0).rows.size(2) - 60.0).abs() < 1e-4);
    assert!((late_col.wb.sheet(0).cols.size(2) - 140.0).abs() < 1e-4);
    assert_phase6_a1_metadata_matches_host(&host, &late_col, "late-join-after-row-and-col-move");
}

#[test]
fn phase6_a1_axis_permute_reconnect_full_and_delta_converges_all_metadata() {
    use sheetcore::{Cell, Value};
    let env = crate::test_env::TestEnv::new("p6-a1-reconnect-meta");

    // 1) Disconnected guest missing AxisPermute reconnecting via explicit full resync AND
    //    via socket drop (delta-attempt handshake that safely upgrades to authoritative snapshot + overlay).
    for force_full in [true, false] {
        let (mut host, mut guest) =
            sort_apps_with_baseline(&env, seed_phase6_a1_rich_metadata_baseline);
        seed_phase6_a1_live_cells(&mut host, &mut guest);
        // Prime guest layout cache & transient pivot popup to verify SnapshotDone invalidates both.
        let _ = guest.view_axes();
        guest.pivot_ui.options_pivot_id = Some(99);

        if force_full {
            guest.net.as_ref().unwrap().request_snapshot_resync();
        } else {
            guest.net.as_ref().unwrap().disconnect_socket_for_test();
        }
        until(&mut host, &mut guest, |_, g| g.doc.collab.room_lost);

        // Host commits AxisPermute (rows 0..=1 -> rows 2..=3) while guest is offline.
        assert!(host.move_axis_headers(true, 0, 2, 4), "{}", host.status);
        until(&mut host, &mut guest, |h, _| {
            h.wb.sheet(0).tables[0].range == (2, 0, 3, 1)
                && !h.net.as_ref().unwrap().pending_structure()
        });
        let permute_seq = host.doc.collab.shift_intro.applied_seq;
        assert!(permute_seq > 0);

        until(&mut host, &mut guest, |_, g| {
            g.doc.collab.joined_doc
                && !g.doc.collab.in_snapshot
                && !g.doc.collab.room_lost
                && g.doc.collab.shift_intro.applied_seq >= permute_seq
        });
        assert!(
            guest.pivot_ui.options_pivot_id.is_none(),
            "SnapshotDone overlay must clear transient pivot popup (force_full={force_full})"
        );
        assert_eq!(guest.wb.sheet(0).tables[0].range, (2, 0, 3, 1));
        assert!((guest.wb.sheet(0).rows.size(2) - 60.0).abs() < 1e-4);
        assert_phase6_a1_metadata_matches_host(
            &host,
            &guest,
            if force_full {
                "missed-permute-full-resync"
            } else {
                "missed-permute-socket-drop-reconnect"
            },
        );
    }

    // 2) True delta snapshot reconnect (`snapshot_is_delta == true`) AFTER AxisPermute:
    //    host edits a cell and changes row height & Table1 while guest is briefly disconnected;
    //    guest resumes via delta snapshot + TxOverlay and converges cleanly.
    let (mut host, mut guest) =
        sort_apps_with_baseline(&env, seed_phase6_a1_rich_metadata_baseline);
    seed_phase6_a1_live_cells(&mut host, &mut guest);
    assert!(host.move_axis_headers(true, 0, 2, 4), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).tables[0].range == (2, 0, 3, 1)
            && g.wb.sheet(0).tables[0].range == (2, 0, 3, 1)
            && g.doc.collab.shift_intro.applied_seq == h.doc.collab.shift_intro.applied_seq
            && g.doc.collab.shift_intro.applied_seq > 0
    });
    // Prime guest's cached view_axes at height 60.0.
    assert!((guest.view_axes().1.size(2) - 60.0).abs() < 1e-4);

    guest.net.as_ref().unwrap().disconnect_socket_for_test();
    until(&mut host, &mut guest, |_, g| g.doc.collab.room_lost);

    // Host mutates a cell + row 2 height to 85.0 + freeze pane while guest is disconnected.
    host.wb.sheet_mut(0).set(
        5,
        0,
        Cell {
            value: Value::Number(555.0),
            formula: None,
        },
    );
    host.wb.sheet_mut(0).rows.set(2, 85.0);
    host.wb.sheet_mut(0).freeze = Some((2, 1));
    host.broadcast_cells(&[(0, 5, 0)]);

    until(&mut host, &mut guest, |_, g| {
        g.doc.collab.joined_doc
            && !g.doc.collab.in_snapshot
            && !g.doc.collab.room_lost
            && g.wb.sheet(0).value(5, 0) == Value::Number(555.0)
    });
    assert!(
        guest.doc.collab.snapshot_is_delta,
        "post-permute brief disconnect must exercise true delta snapshot path"
    );
    assert!((guest.wb.sheet(0).rows.size(2) - 85.0).abs() < 1e-4);
    assert!((guest.view_axes().1.size(2) - 85.0).abs() < 1e-4);
    assert_eq!(guest.wb.sheet(0).freeze, Some((2, 1)));
    assert_phase6_a1_metadata_matches_host(&host, &guest, "post-permute-true-delta-reconnect");
}

#[test]
fn phase6_a3_whole_axis_insert_rejects_tail_overflow_solo_and_room() {
    use sheetcore::{
        cf::{CfBlock, CfKind, CfOp, CfRule, Dxf},
        structural::{CellShiftConflict, Structural},
        table::Table,
        Cell, Value,
    };
    let env = crate::test_env::TestEnv::new("p6-a3-axis-overflow");

    // --- Part 1: Solo UI structural insert overflow + valid table/full-axis CF ---
    {
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.wb.sheets.push(sheetcore::model::Sheet::new("Sheet2"));
        app.wb.sheet_mut(0).set(
            1_048_575,
            0,
            Cell {
                value: Value::Number(7.0),
                formula: None,
            },
        );
        app.wb.sheet_mut(1).set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=Sheet1!A1048576".into()),
            },
        );
        // Full-axis CF rule (0..=1_048_575) must NOT falsely trigger overflow once tail cell is cleared.
        app.wb.sheet_mut(0).cf.dxfs.push(Dxf::default());
        app.wb.sheet_mut(0).cf.blocks.push(CfBlock {
            ranges: vec![(0, 2, 1_048_575, 2)],
            rules: vec![CfRule {
                kind: CfKind::CellIs {
                    op: CfOp::Greater,
                    a: "0".into(),
                    b: String::new(),
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        app.wb.sheet_mut(0).tables.push(Table {
            name: "Table1".into(),
            display: "Table1".into(),
            range: (0, 0, 1, 1),
            columns: vec!["K".into(), "V".into()],
            column_ids: vec![1, 2],
            ..Default::default()
        });
        sheetcore::formula::recalc_all(&mut app.wb);
        assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(7.0));
        app.wb.dirty = false;

        // 1a) Tail row A1048576 occupied -> InsertRows rejects cleanly and mutates nothing.
        let epoch0 = app.wb.coord_epoch();
        app.sheet_idx = 0;
        app.structural(Structural::InsertRows { at: 0, n: 1 });
        assert_eq!(app.status, CellShiftConflict::Overflow.message());
        assert_eq!(app.wb.coord_epoch(), epoch0);
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
        assert_eq!(app.wb.sheet(0).value(1_048_575, 0), Value::Number(7.0));
        assert_eq!(
            app.wb.sheet(1).formula_of(0, 0),
            Some("=Sheet1!A1048576")
        );
        assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(7.0));
        assert_eq!(app.wb.sheet(0).tables[0].range, (0, 0, 1, 1));

        // 1b) Tail col XFD1 occupied -> InsertCols rejects cleanly and mutates nothing.
        app.wb.sheet_mut(0).set(
            0,
            16_383,
            Cell {
                value: Value::Number(9.0),
                formula: None,
            },
        );
        app.wb.dirty = false;
        app.structural(Structural::InsertCols { at: 0, n: 1 });
        assert_eq!(app.status, CellShiftConflict::Overflow.message());
        assert_eq!(app.wb.coord_epoch(), epoch0);
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
        assert_eq!(app.wb.sheet(0).value(0, 16_383), Value::Number(9.0));

        // 1c) Once A1048576 & XFD1 are cleared, whole-row InsertRows STILL succeeds with
        //     full-axis CF rule (0..=1_048_575) and moves Table1 cleanly to A2:B3!
        app.wb.sheet_mut(0).remove(1_048_575, 0);
        app.wb.sheet_mut(0).remove(0, 16_383);
        app.structural(Structural::InsertRows { at: 0, n: 1 });
        assert!(app.wb.coord_epoch() > epoch0);
        assert_eq!(app.undo.depth(), (1, 0));
        assert_eq!(app.wb.sheet(0).tables[0].range, (1, 0, 2, 1));
        assert_eq!(app.wb.sheet(0).cf.blocks[0].ranges, vec![(0, 2, 1_048_575, 2)]);
    }

    // --- Part 2: Room mode (host preflight + guest local preflight + host authoritative CheckStructural) ---
    {
        let baseline = |wb: &mut sheetcore::Workbook| {
            wb.sheets.push(sheetcore::model::Sheet::new("Sheet2"));
            wb.sheet_mut(0).cf.dxfs.push(Dxf::default());
            wb.sheet_mut(0).cf.blocks.push(CfBlock {
                ranges: vec![(0, 2, 1_048_575, 2)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "0".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            });
            wb.sheet_mut(0).tables.push(Table {
                name: "Table1".into(),
                display: "Table1".into(),
                range: (0, 0, 1, 1),
                columns: vec!["K".into(), "V".into()],
                column_ids: vec![1, 2],
                ..Default::default()
            });
        };
        let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);

        // Place A1048576 ONLY on host (simulating stale guest view) + cross-sheet ref on host.
        host.wb.sheet_mut(0).set(
            1_048_575,
            0,
            Cell {
                value: Value::Number(7.0),
                formula: None,
            },
        );
        host.wb.sheet_mut(1).set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=Sheet1!A1048576".into()),
            },
        );
        sheetcore::formula::recalc_all(&mut host.wb);

        let host_epoch = host.wb.coord_epoch();
        let guest_epoch = guest.wb.coord_epoch();
        let host_undo = host.undo.depth();
        let guest_undo = guest.undo.depth();

        // 2a) Host local structural rejects BEFORE broadcasting.
        host.sheet_idx = 0;
        host.structural(Structural::InsertRows { at: 0, n: 1 });
        assert_eq!(host.status, CellShiftConflict::Overflow.message());
        assert_eq!(host.wb.coord_epoch(), host_epoch);
        assert_eq!(host.undo.depth(), host_undo);
        assert_eq!(host.net.as_ref().unwrap().structure_seen(), 0);

        // 2b) Stale guest sends InsertRows request -> Room Host rejects via CheckStructural + StructuralRejected!
        guest.sheet_idx = 0;
        guest.structural(Structural::InsertRows { at: 0, n: 1 });
        assert!(guest.net.as_ref().unwrap().pending_structure());
        until(&mut host, &mut guest, |_, g| {
            !g.net.as_ref().unwrap().pending_structure()
        });
        assert_eq!(guest.status, CellShiftConflict::Overflow.message());
        assert_eq!(host.wb.coord_epoch(), host_epoch);
        assert_eq!(guest.wb.coord_epoch(), guest_epoch);
        assert_eq!(host.undo.depth(), host_undo);
        assert_eq!(guest.undo.depth(), guest_undo);
        assert_eq!(host.net.as_ref().unwrap().structure_seen(), 0);
        assert_eq!(guest.net.as_ref().unwrap().structure_seen(), 0);
        assert_eq!(host.wb.sheet(0).value(1_048_575, 0), Value::Number(7.0));
        assert_eq!(
            host.wb.sheet(1).formula_of(0, 0),
            Some("=Sheet1!A1048576")
        );

        // 2c) Same authoritative host rejection for XFD1 on InsertCols.
        host.wb.sheet_mut(0).remove(1_048_575, 0);
        host.wb.sheet_mut(0).set(
            0,
            16_383,
            Cell {
                value: Value::Number(9.0),
                formula: None,
            },
        );
        guest.structural(Structural::InsertCols { at: 0, n: 1 });
        assert!(guest.net.as_ref().unwrap().pending_structure());
        until(&mut host, &mut guest, |_, g| {
            !g.net.as_ref().unwrap().pending_structure()
        });
        assert_eq!(guest.status, CellShiftConflict::Overflow.message());
        assert_eq!(host.wb.coord_epoch(), host_epoch);
        assert_eq!(guest.wb.coord_epoch(), guest_epoch);
        assert_eq!(host.wb.sheet(0).value(0, 16_383), Value::Number(9.0));

        // 2d) Once XFD1 is cleared, guest whole-row InsertRows succeeds across host & guest,
        //     moving Table1 to A2:B3 even with full-axis CF rule present!
        host.wb.sheet_mut(0).remove(0, 16_383);
        guest.structural(Structural::InsertRows { at: 0, n: 1 });
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).tables[0].range == (1, 0, 2, 1)
                && g.wb.sheet(0).tables[0].range == (1, 0, 2, 1)
                && !g.net.as_ref().unwrap().pending_structure()
        });
        assert_eq!(host.wb.sheet(0).value(1, 0), Value::Number(2.0));
        assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Number(2.0));
    }
}

#[test]
fn phase6_p2a_cancelled_offline_edits_preserved_in_local_conflict_draft() {
    use sheetcore::{Cell, Value};
    use std::time::Duration;

    let env = crate::test_env::TestEnv::new("p6-p2a-conflict-draft");
    let (mut host, mut guest) = sort_apps(&env);
    let room_id = guest.net.as_ref().unwrap().connected_room_id();
    let red = [235, 30, 30];

    guest.net.as_ref().unwrap().disconnect_socket_for_test();
    until(&mut host, &mut guest, |_, g| g.doc.collab.room_lost);

    // Make offline unacknowledged edits: numeric cell + formula cell + style + merge.
    let val_cell = Cell {
        value: Value::Number(77.0),
        formula: None,
    };
    let formula_cell = Cell {
        value: Value::Number(4.0),
        formula: Some("=A1*2".into()),
    };
    let _ = guest.doc.collab.peer.as_mut().unwrap().local_set(0, 6, 1, &val_cell);
    guest.wb.sheet_mut(0).set(6, 1, val_cell);
    let _ = guest.doc.collab.peer.as_mut().unwrap().local_set(0, 6, 2, &formula_cell);
    guest.wb.sheet_mut(0).set(6, 2, formula_cell);
    guest.sel = (6, 1);
    guest.sel_end = (6, 1);
    assert!(guest.apply_style_xy(move |st, _, _| st.fill = Some(red)));
    guest.sel = (7, 1);
    guest.sel_end = (7, 2);
    guest.toggle_merge(true);

    // Host commits partial CellShift advancing coordinate epoch while guest is offline.
    host.sel = (1, 0);
    host.sel_end = (1, 0);
    host.shift_cells(true, false);
    until(&mut host, &mut guest, |h, _| {
        h.wb.sheet(0).value(2, 0) == Value::Number(1.0) && h.doc.collab.shift_intro.applied_seq > 0
    });

    until(&mut host, &mut guest, |_, g| {
        g.doc.collab.joined_doc
            && !g.doc.collab.in_snapshot
            && !g.doc.collab.room_lost
            && g.doc.collab.shift_intro.applied_seq > 0
            && g.status.contains("已取消断线前未确认")
    });
    for _ in 0..10 {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(Duration::from_millis(10));
    }

    // 1) Offline edits were NOT replayed to old coordinates on host or guest.
    for app in [&host, &guest] {
        let sh = app.wb.sheet(0);
        assert_eq!(sh.value(6, 1), Value::Empty);
        assert_eq!(sh.value(6, 2), Value::Empty);
        assert_eq!(sh.formula_of(6, 2), None);
        assert_ne!(app.wb.styles.get(sh.style_of(6, 1)).fill, Some(red));
        assert!(!sh.merges.contains(&(7, 1, 7, 2)));
    }
    assert!(
        guest.status.contains("工作表坐标已改变")
            && guest.status.contains("已取消")
            && guest.status.contains("本地冲突草稿"),
        "unexpected status: {}",
        guest.status
    );

    // 2) Cancelled offline edits are preserved & deduplicated in `cancelled_offline_drafts`.
    assert_eq!(guest.doc.collab.cancelled_offline_drafts.len(), 3);
    assert_eq!(guest.doc.collab.cancelled_offline_drafts_dropped, 0);
    let b7 = guest
        .doc.collab.cancelled_offline_drafts
        .iter()
        .find(|d| (d.sheet, d.row, d.col, d.merge_rect) == (0, 6, 1, None))
        .expect("missing B7 value+style draft");
    assert_eq!(b7.room_id, room_id);
    assert_eq!(b7.sheet_name, "Sheet1");
    assert_eq!(
        b7.value,
        crate::cell_shift::CancelledDraftValue::Value {
            raw: sheetcore::sync::ValueWire::Number(77.0),
            formula: None,
        }
    );
    assert!(b7.style_changed);

    let c7 = guest
        .doc.collab.cancelled_offline_drafts
        .iter()
        .find(|d| (d.sheet, d.row, d.col, d.merge_rect) == (0, 6, 2, None))
        .expect("missing C7 formula draft");
    assert_eq!(c7.sheet_name, "Sheet1");
    assert_eq!(
        c7.value,
        crate::cell_shift::CancelledDraftValue::Value {
            raw: sheetcore::sync::ValueWire::Number(4.0),
            formula: Some("=A1*2".into()),
        }
    );
    assert!(!c7.style_changed);

    let m = guest
        .doc.collab.cancelled_offline_drafts
        .iter()
        .find(|d| d.merge_rect == Some((7, 1, 7, 2)))
        .expect("missing B8:C8 merge draft");
    assert_eq!((m.sheet, m.row, m.col), (0, 7, 1));
    assert_eq!(m.value, crate::cell_shift::CancelledDraftValue::Unchanged);
    assert_eq!(m.merge_on, Some(true));

    // 3) TSV export & clipboard copy work cleanly.
    let tsv = guest.export_cancelled_offline_drafts_tsv();
    let lines: Vec<&str> = tsv.lines().collect();
    assert_eq!(lines.len(), 4, "header + 3 drafts: {tsv}");
    assert!(lines[0].contains("工作表\t单元格\t原值\t公式"));
    assert!(tsv.contains("Sheet1\tB7\t77\t\t是\t\t工作表坐标已改变"), "{tsv}");
    assert!(tsv.contains("Sheet1\tC7\t4\t=A1*2\t否\t\t工作表坐标已改变"), "{tsv}");
    assert!(tsv.contains("B8:C8"), "{tsv}");

    crate::clipboard::clear_test_clipboard();
    assert!(guest.copy_cancelled_offline_drafts_to_clipboard());
    assert_eq!(crate::clipboard::read_system_clip().text, tsv);

    // 4) A newly opened document has no conflicts belonging to the guest.
    let parked_uid = guest.doc_uid;
    let parked_tab = guest.workspace.active_tab;
    let parked_depth = guest.undo.depth();
    let sh = guest.wb.sheet(0);
    let parked_cells = (
        sh.value(6, 1), sh.value(6, 2), sh.formula_of(6, 2).map(str::to_owned), sh.merges.clone(),
    );
    guest.open_in_new_tab(std::path::PathBuf::new());
    assert!(guest.doc.collab.cancelled_offline_drafts.is_empty());
    assert_eq!(guest.doc.collab.cancelled_offline_drafts_dropped, 0);
    assert!(guest.export_cancelled_offline_drafts_tsv().is_empty());

    // 5) Returning to the disconnected guest's document must restore the exact export.
    assert_ne!(guest.doc_uid, parked_uid);
    assert!(guest.doc.collab.cancelled_offline_draft_index.is_empty());
    guest.switch_tab(parked_tab);
    assert_eq!(guest.doc_uid, parked_uid);
    assert_eq!(guest.doc.collab.cancelled_offline_drafts.len(), 3);
    assert_eq!(guest.doc.collab.cancelled_offline_draft_index.len(), 3);
    assert_eq!(guest.doc.collab.cancelled_offline_drafts_dropped, 0);
    assert_eq!(guest.export_cancelled_offline_drafts_tsv(), tsv);
    assert_eq!(guest.wb.sheet(0).value(6, 1), parked_cells.0);
    assert_eq!(guest.wb.sheet(0).value(6, 2), parked_cells.1);
    assert_eq!(guest.wb.sheet(0).formula_of(6, 2), parked_cells.2.as_deref());
    assert_eq!(guest.wb.sheet(0).merges, parked_cells.3);
    assert_eq!(guest.undo.depth(), parked_depth);
    crate::clipboard::set_test_clipboard("");
    assert!(guest.copy_cancelled_offline_drafts_to_clipboard());
    assert_eq!(crate::clipboard::read_system_clip().text, tsv);
    crate::clipboard::clear_test_clipboard();
}

fn tick_ui_frame(app: &mut SheetApp) {
    app.poll_net();
    app.poll_open();
    app.poll_reorder();
    app.sync_history();
    app.sync_coord_epoch_side_effects();
}

fn until_ui_frame(
    h: &mut SheetApp,
    g: &mut SheetApp,
    mut done: impl FnMut(&SheetApp, &SheetApp) -> bool,
) {
    let start = std::time::Instant::now();
    while !done(h, g) {
        tick_ui_frame(h);
        tick_ui_frame(g);
        assert!(start.elapsed().as_secs() < 10, "H={} G={}", h.status, g.status);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

fn seed_phase7_r1_baseline(wb: &mut sheetcore::Workbook) {
    use sheetcore::{model::CellRef, table::Table, Cell, Value};
    let sh = wb.sheet_mut(0);
    sh.set(
        0,
        0,
        Cell {
            value: Value::Text("Header".into()),
            formula: None,
        },
    );
    sh.set(
        0,
        1,
        Cell {
            value: Value::Text("Amount".into()),
            formula: None,
        },
    );
    sh.set(
        1,
        0,
        Cell {
            value: Value::Text("Item1".into()),
            formula: None,
        },
    );
    sh.set(
        1,
        1,
        Cell {
            value: Value::Number(100.0),
            formula: None,
        },
    );
    sh.set(
        0,
        3,
        Cell {
            value: Value::Text("Header".into()),
            formula: Some("A1:B2".into()),
        },
    );
    sh.set(
        0,
        4,
        Cell {
            value: Value::Text("Amount".into()),
            formula: None,
        },
    );
    sh.set(
        1,
        3,
        Cell {
            value: Value::Text("Item1".into()),
            formula: None,
        },
    );
    sh.set(
        1,
        4,
        Cell {
            value: Value::Number(100.0),
            formula: None,
        },
    );
    sh.arrays.push((CellRef { row: 0, col: 3 }, (0, 3, 1, 4)));
    sh.spilled.insert(CellRef { row: 0, col: 4 });
    sh.spilled.insert(CellRef { row: 1, col: 3 });
    sh.spilled.insert(CellRef { row: 1, col: 4 });
    sh.spill_shapes.insert(CellRef { row: 0, col: 3 }, (2, 2));
    sh.rows.set(0, 60.0);
    sh.tables.push(Table {
        name: "Table1".into(),
        display: "Table1".into(),
        range: (0, 0, 1, 1),
        header_row: true,
        totals_row: false,
        style_name: "TableStyleMedium2".into(),
        columns: vec!["Header".into(), "Amount".into()],
        column_ids: vec![1, 2],
        ..Default::default()
    });
}

fn spawn_silent_listener() -> (u16, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            std::thread::sleep(std::time::Duration::from_millis(400));
            drop(stream);
        }
    });
    (port, handle)
}

fn ops_from_workbook(wb: &sheetcore::Workbook, site: u32) -> Vec<sheetcore::sync::Op> {
    let mut ops = Vec::new();
    let mut ts = 1u64;
    for (si, sh) in wb.sheets.iter().enumerate() {
        for (k, cell) in sh.iter_views() {
            let val = cell.value();
            ops.push(sheetcore::sync::Op {
                site,
                sheet: si,
                row: k.row,
                col: k.col,
                ts,
                value: val.as_ref().into(),
                formula: cell.formula().map(std::sync::Arc::from),
            });
            ts += 1;
        }
    }
    ops
}

fn array_rect_at(sh: &sheetcore::Sheet, row: u32, col: u32) -> Option<(u32, u32, u32, u32)> {
    sh.arrays
        .iter()
        .find(|(k, _)| k.row == row && k.col == col)
        .map(|(_, rect)| *rect)
}

#[test]
fn phase7_r1_same_batch_full_snapshot_with_structural_history_and_v1_overlay_no_double_shift() {
    use sheetcore::{
        cell_shift_patch::CellShiftOverlay,
        layout::DEFAULT_ROW_H,
        structural::Structural,
        sync::Peer,
        Value,
    };
    use std::sync::Arc;

    let env = crate::test_env::TestEnv::new("p7-r1-same-batch");

    // --- Part 1: Deterministic single-batch event drain + real UI frame sequence ---
    let mut host_wb = sheetcore::Workbook::new_blank();
    seed_phase7_r1_baseline(&mut host_wb);
    let op = Structural::InsertRows { at: 0, n: 1 };
    sheetcore::structural::apply_structural_wb(&mut host_wb, 0, &op);
    sheetcore::formula::recalc_all(&mut host_wb);
    assert_eq!(host_wb.sheet(0).tables[0].range, (1, 0, 2, 1));
    assert!((host_wb.sheet(0).rows.size(1) - 60.0).abs() < 1e-4);
    assert_eq!(array_rect_at(host_wb.sheet(0), 1, 3), Some((1, 3, 2, 4)));

    let v1_overlay = Arc::new(CellShiftOverlay::capture(&host_wb));
    assert!(v1_overlay.is_full_state());
    assert_eq!(
        v1_overlay.format_version(),
        sheetcore::cell_shift_patch::CURRENT_OVERLAY_FORMAT_VERSION
    );

    let (port, _srv) = spawn_silent_listener();
    let mut guest = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    guest.wb.path = Some(env.path("r1_same_batch_guest.xlsx"));
    seed_phase7_r1_baseline(&mut guest.wb);
    guest.net = Some(
        crate::net::join(
            2,
            "Guest".into(),
            "doc".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .unwrap(),
    );
    guest.doc.collab.peer = Some(Peer::new(2));
    guest.undo.set_site(2);

    // Enqueue Welcome + StructuralHistory + Ops + v1 TxOverlay + SnapshotDone in ONE poll_net batch.
    {
        let net = guest.net.as_ref().unwrap();
        net.inject_event_for_test(crate::net::NetEvent::Welcome {
            room_id: net.connected_room_id(),
            peers: vec![(1, "Host".into(), 1)],
            delta_sync: false,
            clock: 10,
        });
        net.inject_event_for_test(crate::net::NetEvent::StructuralHistory(vec![(0, op.clone())]));
        net.inject_event_for_test(crate::net::NetEvent::Ops(ops_from_workbook(&host_wb, 1)));
        net.inject_event_for_test(crate::net::NetEvent::CellShiftOverlay {
            overlay: v1_overlay.clone(),
            seq: 0,
        });
        net.inject_event_for_test(crate::net::NetEvent::SnapshotDone);
    }

    // Run the EXACT real UI frame order: poll_net -> poll_open -> poll_reorder -> sync_history.
    tick_ui_frame(&mut guest);
    assert!(guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot);
    assert_eq!(guest.wb.sheet(0).tables[0].range, (1, 0, 2, 1), "Table1 must stay at A2:B3, not double-shift to A3:B4");
    assert!((guest.wb.sheet(0).rows.size(1) - 60.0).abs() < 1e-4, "row 1 height must stay 60");
    assert!((guest.wb.sheet(0).rows.size(0) - DEFAULT_ROW_H).abs() < 1e-4);
    assert!((guest.wb.sheet(0).rows.size(2) - DEFAULT_ROW_H).abs() < 1e-4, "row 2 height must NOT receive double-shifted 60");
    assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Text("Header".into()));
    assert_eq!(guest.wb.sheet(0).value(2, 1), Value::Number(100.0));
    assert_eq!(array_rect_at(guest.wb.sheet(0), 1, 3), Some((1, 3, 2, 4)));
    assert!(guest.wb.sheet(0).spilled.contains(&sheetcore::model::CellRef { row: 2, col: 4 }));
    assert_eq!(guest.doc.collab.history_planted, guest.doc.collab.struct_history.len());
    assert_eq!(guest.doc.collab.history_last_epoch, guest.workspace.wb_epoch);

    // Additional UI frames must remain completely idempotent.
    for _ in 0..3 {
        tick_ui_frame(&mut guest);
    }
    assert_eq!(guest.wb.sheet(0).tables[0].range, (1, 0, 2, 1));
    assert!((guest.wb.sheet(0).rows.size(1) - 60.0).abs() < 1e-4);

    // --- Part 2: Real TCP host + unsaved InsertRows + late join under real UI frame ticks ---
    let (mut host, guest_seed) = sort_apps_with_baseline(&env, seed_phase7_r1_baseline);
    host.structural(Structural::InsertRows { at: 0, n: 1 });
    let wait_commit = std::time::Instant::now();
    while host.net.as_ref().unwrap().pending_structure()
        || host.wb.sheet(0).tables[0].range != (1, 0, 2, 1)
    {
        tick_ui_frame(&mut host);
        assert!(wait_commit.elapsed().as_secs() < 5, "host InsertRows commit timed out");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(host.wb.sheet(0).tables[0].range, (1, 0, 2, 1));
    assert!((host.wb.sheet(0).rows.size(1) - 60.0).abs() < 1e-4);

    let mut late = late_join(&env, &guest_seed, seed_phase7_r1_baseline);
    // Let host serve CaptureCellShiftOverlay and enqueue all intro frames before late's UI frame.
    let wait_start = std::time::Instant::now();
    while !late.net.as_ref().unwrap().is_live() {
        host.poll_net();
        assert!(wait_start.elapsed().as_secs() < 5);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    for _ in 0..15 {
        host.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    until_ui_frame(&mut host, &mut late, |_, l| l.doc.collab.joined_doc && !l.doc.collab.in_snapshot);
    for _ in 0..3 {
        tick_ui_frame(&mut late);
    }
    assert!(!late.doc.collab.snapshot_is_delta);
    assert_eq!(late.wb.sheet(0).tables[0].range, (1, 0, 2, 1));
    assert!((late.wb.sheet(0).rows.size(1) - 60.0).abs() < 1e-4);
    assert!((late.wb.sheet(0).rows.size(2) - DEFAULT_ROW_H).abs() < 1e-4);
    assert_eq!(late.wb.sheet(0).arrays, host.wb.sheet(0).arrays);
    assert_eq!(late.wb.sheet(0).spilled, host.wb.sheet(0).spilled);
    assert_eq!(late.wb.sheet(0).value(2, 1), Value::Number(100.0));
}

#[test]
fn phase7_r1_cross_frame_structural_history_and_legacy_v0_overlay_ordering() {
    use sheetcore::{
        cell_shift_patch::CellShiftOverlay,
        layout::DEFAULT_ROW_H,
        structural::Structural,
        sync::Peer,
        Value,
    };
    use std::sync::Arc;

    let env = crate::test_env::TestEnv::new("p7-r1-cross-frame");
    let mut host_wb = sheetcore::Workbook::new_blank();
    seed_phase7_r1_baseline(&mut host_wb);
    let op = Structural::InsertRows { at: 0, n: 1 };
    sheetcore::structural::apply_structural_wb(&mut host_wb, 0, &op);
    sheetcore::formula::recalc_all(&mut host_wb);

    let v1_overlay = Arc::new(CellShiftOverlay::capture(&host_wb));
    let legacy_v0_overlay: Arc<CellShiftOverlay> = {
        let mut val = serde_json::to_value(&*v1_overlay).unwrap();
        let obj = val.as_object_mut().unwrap();
        obj.remove("format_version");
        if let Some(sheets) = obj.get_mut("sheets").and_then(|s| s.as_array_mut()) {
            for sh in sheets {
                if let Some(so) = sh.as_object_mut() {
                    so.remove("tables");
                    so.remove("layout");
                    so.remove("arrays");
                    so.remove("spilled");
                    so.remove("spill_shapes");
                    so.remove("filter");
                }
            }
        }
        let ov: CellShiftOverlay = serde_json::from_value(val).unwrap();
        assert_eq!(ov.format_version(), 0);
        assert!(!ov.is_full_state());
        assert!(ov.wire_valid());
        Arc::new(ov)
    };

    // Test all three snapshot modes across frames:
    // 1) v1 full overlay, 2) legacy v0 partial overlay, 3) no overlay at all.
    let modes: [(&str, Option<Arc<CellShiftOverlay>>); 3] = [
        ("v1-full", Some(v1_overlay.clone())),
        ("legacy-v0", Some(legacy_v0_overlay)),
        ("no-overlay", None),
    ];

    // First joins of a saved clean file buffer the complete introduction.
    // Reconnecting to the same room enters the snapshot immediately. Both
    // guests have the saved file that provides the legacy layout baseline.
    for (label, maybe_ov, first_join) in modes.into_iter().flat_map(|(name, overlay)| {
        [(name, overlay.clone(), true), (name, overlay, false)]
    }) {
        let (port, _srv) = spawn_silent_listener();
        let mut guest = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        guest.wb.path = Some(env.path(&format!("r1_cross_{label}_{first_join}.xlsx")));
        seed_phase7_r1_baseline(&mut guest.wb);
        guest.net = Some(
            crate::net::join(
                2,
                "Guest".into(),
                "doc".into(),
                &format!("127.0.0.1:{port}"),
                "pw".into(),
            )
            .unwrap(),
        );
        guest.doc.collab.peer = Some(Peer::new(2));
        guest.undo.set_site(2);

        // Simulate the transport binding the connection before Welcome.
        let room = "phase7-snapshot";
        *guest.net.as_ref().unwrap().save_receipt_room().lock().unwrap() = room.into();
        if !first_join {
            guest.doc.collab.shift_intro.room_id = room.into();
        }

        // Frame 1: Welcome + StructuralHistory arrive BEFORE SnapshotDone.
        {
            let net = guest.net.as_ref().unwrap();
            net.inject_event_for_test(crate::net::NetEvent::Welcome {
                room_id: net.connected_room_id(),
                peers: vec![(1, "Host".into(), 1)],
                delta_sync: false,
                clock: 10,
            });
            net.inject_event_for_test(crate::net::NetEvent::StructuralHistory(vec![(
                0,
                op.clone(),
            )]));
        }
        tick_ui_frame(&mut guest);
        if first_join {
            let intro = &guest.net.as_ref().unwrap().takeover.intro;
            assert!(matches!(intro.as_slice(), [
                crate::net::NetEvent::Welcome { .. },
                crate::net::NetEvent::StructuralHistory(_),
            ]), "{label}: first file join buffers both events");
            assert!(!guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot,
                "{label}: a partial snapshot cannot replace the open file");
        } else {
            assert!(guest.doc.collab.in_snapshot, "{label}: still in snapshot on frame 1");
        }
        assert_eq!(
            guest.wb.sheet(0).tables[0].range,
            (0, 0, 1, 1),
            "{label}: sync_history must be guarded while in_snapshot"
        );
        assert!(
            (guest.wb.sheet(0).rows.size(0) - 60.0).abs() < 1e-4,
            "{label}: row height must not shift prematurely in frame 1"
        );
        assert_eq!(guest.doc.collab.history_planted, 0, "{label}: history must stay unplanted until SnapshotDone");

        // Frame 2: Ops + optional overlay + SnapshotDone arrive.
        {
            let net = guest.net.as_ref().unwrap();
            net.inject_event_for_test(crate::net::NetEvent::Ops(ops_from_workbook(&host_wb, 1)));
            if let Some(ov) = maybe_ov {
                net.inject_event_for_test(crate::net::NetEvent::CellShiftOverlay {
                    overlay: ov,
                    seq: 0,
                });
            }
            net.inject_event_for_test(crate::net::NetEvent::SnapshotDone);
        }
        tick_ui_frame(&mut guest);
        assert!(guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot, "{label}: snapshot settled");
        assert!(guest.net.as_ref().unwrap().takeover.intro.is_empty());
        assert!(!guest.wb.sheet(0).tables.is_empty(), "{label}: file table retained, first_join={first_join}");
        assert_eq!(
            guest.wb.sheet(0).tables[0].range,
            (1, 0, 2, 1),
            "{label}: Table1 must shift exactly once to A2:B3"
        );
        assert!(
            (guest.wb.sheet(0).rows.size(1) - 60.0).abs() < 1e-4,
            "{label}: row 1 height must be 60"
        );
        assert!(
            (guest.wb.sheet(0).rows.size(2) - DEFAULT_ROW_H).abs() < 1e-4,
            "{label}: row 2 must NOT double-shift"
        );
        assert_eq!(
            guest.wb.sheet(0).value(2, 1),
            Value::Number(100.0),
            "{label}: authoritative snapshot cells must be intact"
        );
        assert_eq!(
            array_rect_at(guest.wb.sheet(0), 1, 3),
            Some((1, 3, 2, 4)),
            "{label}: array range must shift exactly once"
        );
        assert_eq!(guest.doc.collab.history_planted, guest.doc.collab.struct_history.len());

        // Frame 3: subsequent UI ticks must never shift again.
        for _ in 0..3 {
            tick_ui_frame(&mut guest);
        }
        assert_eq!(guest.wb.sheet(0).tables[0].range, (1, 0, 2, 1), "{label}: idempotent frame 3");
        assert!((guest.wb.sheet(0).rows.size(1) - 60.0).abs() < 1e-4, "{label}: idempotent row height");
    }
}

#[test]
fn biff8_legacy_overlay_replays_each_structural_row_op_once() {
    use sheetcore::{cell_shift_patch::CellShiftOverlay, model::BiffRowOp, structural::Structural};
    use crate::net::NetEvent;

    let env = crate::test_env::TestEnv::new("biff8-legacy-row-history");
    let history = vec![
        (0, Structural::InsertRows { at: 10, n: 2 }),
        (0, Structural::DeleteRows { at: 11, n: 1 }),
    ];
    let expected = [
        BiffRowOp::InsertRows { sheet_idx: 0, at: 10, count: 2 },
        BiffRowOp::DeleteRows { sheet_idx: 0, at: 11, count: 1 },
    ];
    for mode in ["partial", "full", "none", "current"] {
        let path = env.path(&format!("legacy-{mode}.xls"));
        // Use the same preserved-container fixture as the shared-drive failover tests.
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        std::fs::copy(fixture, &path).unwrap();
        let mut host = sheetcore::xlsx::load(&path).unwrap();
        let source = host.biff8_source.expect("fixture must bind the original BIFF8 container");
        let len = host.sheet(0).len();
        let originals = [9, 10, 11].map(|r| host.sheet(0).value(r, 0));
        assert_ne!(originals[1], sheetcore::Value::Empty);
        let check_rows = |book: &sheetcore::Workbook| {
            let sh = book.sheet(0);
            assert_eq!(sh.len(), len, "{mode}");
            assert_eq!(sh.value(9, 0), originals[0], "{mode}");
            assert_eq!(sh.value(10, 0), sheetcore::Value::Empty, "{mode}");
            assert_eq!(sh.value(11, 0), originals[1], "{mode}");
            assert_eq!(sh.value(12, 0), originals[2], "{mode}");
            assert_eq!(sh.get(43, 7).unwrap().formula.as_deref(), Some("=SUM(H5:H43)"), "{mode}");
        };
        for (si, op) in &history {
            sheetcore::structural::apply_structural_wb(&mut host, *si, op);
        }
        check_rows(&host);
        let mut json = serde_json::to_value(CellShiftOverlay::capture(&host)).unwrap();
        let obj = json.as_object_mut().unwrap();
        if mode != "current" {
            obj.remove("biff8_source");
            obj.remove("biff8_row_ops");
        }
        if mode == "partial" {
            obj.remove("format_version");
            obj.remove("pivot_shifts");
        }
        let ov: CellShiftOverlay = serde_json::from_value(json).unwrap();
        assert!(ov.wire_valid());
        let (port, _srv) = spawn_silent_listener();
        let mut guest = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        guest.wb = sheetcore::xlsx::load(&path).unwrap();
        guest.wb.path = Some(path.clone());
        guest.net = Some(crate::net::join(
            2, "Guest".into(), "doc".into(), &format!("127.0.0.1:{port}"), "pw".into(),
        ).unwrap());
        guest.doc.collab.peer = Some(sheetcore::sync::Peer::new(2));
        guest.undo.set_site(2);
        let net = guest.net.as_ref().unwrap();
        net.inject_event_for_test(NetEvent::Welcome {
            room_id: net.connected_room_id(),
            peers: vec![(1, "Host".into(), 1)], delta_sync: false, clock: 10,
        });
        net.inject_event_for_test(NetEvent::StructuralHistory(history.clone()));
        net.inject_event_for_test(NetEvent::Ops(ops_from_workbook(&host, 1)));
        // The host streams cell styles in new coordinates even without a structural overlay.
        let mut items = Vec::new();
        for (si, sh) in host.sheets.iter().enumerate() {
            for (pos, &id) in sh.styles.iter() {
                items.push((si, pos.row, pos.col, host.styles.get(id).clone()));
            }
        }
        net.inject_event_for_test(NetEvent::Styles { site: 0, items, snapshot: true });
        if mode != "none" {
            net.inject_event_for_test(NetEvent::CellShiftOverlay {
                overlay: std::sync::Arc::new(ov), seq: 0,
            });
        }
        net.inject_event_for_test(NetEvent::SnapshotDone);
        tick_ui_frame(&mut guest);
        tick_ui_frame(&mut guest);
        assert!(guest.doc.collab.joined_doc, "{mode}");
        assert_eq!(guest.wb.biff8_row_ops, expected, "{mode}");
        assert_eq!(guest.wb.pivot_shifts, host.pivot_shifts, "{mode}");
        assert_eq!(guest.wb.biff8_source, Some(source), "{mode}");
        assert_eq!(guest.wb.names, host.names, "{mode}");
        check_rows(&guest.wb);
        let total_style = |book: &sheetcore::Workbook| {
            book.styles.get(book.sheet(0).style_of(43, 4)).clone()
        };
        assert_eq!(total_style(&guest.wb), total_style(&host), "{mode}");
        let receipt = sheetcore::xlsx::save_atomic_with_receipt(&path, &guest.wb)
            .unwrap_or_else(|e| panic!("{mode}: {e:?}"));
        assert_eq!(receipt.biff8_committed_row_ops(), expected.as_slice(), "{mode}");
        let reopened = sheetcore::xlsx::load(&path).unwrap();
        assert_ne!(receipt.biff8_source(), Some(source), "{mode}");
        assert_eq!(reopened.biff8_source, receipt.biff8_source(), "{mode}");
        assert!(reopened.biff8_source.is_some(), "{mode}");
        check_rows(&reopened);
        assert_eq!(total_style(&reopened), total_style(&host), "{mode}");
    }
}

#[test]
fn phase7_r1_full_rejoin_after_structural_and_axis_permute_plus_live_structural_op() {
    use sheetcore::structural::Structural;
    let env = crate::test_env::TestEnv::new("p7-r1-rejoin-live");
    let (mut host, mut guest) =
        sort_apps_with_baseline(&env, seed_phase6_a1_rich_metadata_baseline);
    seed_phase6_a1_live_cells(&mut host, &mut guest);

    // 1) Live InsertRows while both peers are online.
    host.structural(Structural::InsertRows { at: 0, n: 1 });
    until_ui_frame(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).tables[0].range == (1, 0, 2, 1)
            && g.wb.sheet(0).tables[0].range == (1, 0, 2, 1)
    });
    assert_phase6_a1_metadata_matches_host(&host, &guest, "after-first-live-insert");

    // 2) Force full rejoin while host performs another InsertRows + an AxisPermute.
    guest.net.as_ref().unwrap().request_snapshot_resync();
    until_ui_frame(&mut host, &mut guest, |_, g| g.doc.collab.room_lost);

    host.structural(Structural::InsertRows { at: 0, n: 1 });
    until_ui_frame(&mut host, &mut guest, |h, _| {
        h.wb.sheet(0).tables[0].range == (2, 0, 3, 1)
            && !h.net.as_ref().unwrap().pending_structure()
    });
    assert_eq!(host.wb.sheet(0).tables[0].range, (2, 0, 3, 1));
    assert!((host.wb.sheet(0).rows.size(2) - 60.0).abs() < 1e-4);

    assert!(host.move_axis_headers(true, 2, 2, 6), "{}", host.status);
    until_ui_frame(&mut host, &mut guest, |h, _| {
        h.wb.sheet(0).tables[0].range == (4, 0, 5, 1)
            && !h.net.as_ref().unwrap().pending_structure()
    });
    let permute_seq = host.doc.collab.shift_intro.applied_seq;
    assert!(permute_seq > 0);
    assert!((host.wb.sheet(0).rows.size(4) - 60.0).abs() < 1e-4);

    // Wait for guest's full rejoin to settle under real UI frame order.
    until_ui_frame(&mut host, &mut guest, |_, g| {
        g.doc.collab.joined_doc
            && !g.doc.collab.in_snapshot
            && !g.doc.collab.room_lost
            && g.doc.collab.shift_intro.applied_seq >= permute_seq
    });
    for _ in 0..4 {
        tick_ui_frame(&mut guest);
    }
    assert!(!guest.doc.collab.snapshot_is_delta);
    assert_eq!(guest.wb.sheet(0).tables[0].range, (4, 0, 5, 1));
    assert!((guest.wb.sheet(0).rows.size(4) - 60.0).abs() < 1e-4);
    assert_eq!(guest.doc.collab.history_planted, guest.doc.collab.struct_history.len());
    assert_phase6_a1_metadata_matches_host(&host, &guest, "after-full-rejoin-structural-and-permute");

    // 3) Live Structural op AFTER SnapshotDone must shift ONCE and advance applied_seq.
    let seq_before = guest.doc.collab.shift_intro.applied_seq;
    host.structural(Structural::InsertRows { at: 0, n: 1 });
    until_ui_frame(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).tables[0].range == (5, 0, 6, 1)
            && g.wb.sheet(0).tables[0].range == (5, 0, 6, 1)
    });
    for _ in 0..4 {
        tick_ui_frame(&mut guest);
    }
    assert_eq!(guest.wb.sheet(0).tables[0].range, (5, 0, 6, 1));
    assert!((guest.wb.sheet(0).rows.size(5) - 60.0).abs() < 1e-4);
    assert!(guest.doc.collab.shift_intro.applied_seq > seq_before);
    assert_eq!(guest.doc.collab.history_planted, guest.doc.collab.struct_history.len());
    assert_phase6_a1_metadata_matches_host(&host, &guest, "after-post-rejoin-live-insert");
}

#[test]
fn conflict_draft_709_preserves_one_cent_and_exact_typed_multiline_input() {
    use crate::cell_shift::{CancelledDraftValue, DraftArchiveOutcome};
    use crate::net::CoordEpoch;
    use sheetcore::sync::{Op, ValueWire};

    let _env = crate::test_env::TestEnv::new("conflict-709-exact-input");
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    let ep = CoordEpoch {
        struct_rev: 4,
        shift_seq: 3,
    };
    let writes = [
        (ValueWire::Number(12345678912345.67), None),
        (ValueWire::Number(12345678912345.68), None),
        (ValueWire::Number(1000000000000000.0), None),
        (ValueWire::Number(1000000000000001.0), None),
        (ValueWire::Text("00001234567890123456789".into()), None),
        (ValueWire::Text("一\t\"二\"\r\n三\n四\0五".into()), None),
        (ValueWire::Number(4.0), Some("=1+\n3")),
        (ValueWire::Bool(false), None),
        (ValueWire::Error("#VALUE!".into()), None),
        (ValueWire::Empty, None),
        (ValueWire::Empty, Some("=C2")),
        (ValueWire::Text("[清空]".into()), None),
        (ValueWire::Text("\"开头\"".into()), Some("=\"开头\"")),
    ];
    for (row, (raw, formula)) in writes.iter().enumerate() {
        let op = Op {
            site: 2,
            sheet: 0,
            row: row as u32,
            col: 0,
            ts: 10,
            value: raw.clone(),
            formula: formula.map(Into::into),
        };
        assert_eq!(
            app.archive_cancelled_offline_op("r".into(), ep, &op, "冲突".into()),
            DraftArchiveOutcome::Stored
        );
    }
    let tsv = app.export_cancelled_offline_drafts_tsv();
    assert!(!tsv.contains('\0'));
    let parsed = sheetcore::csv::parse_strict(&tsv, '\t').unwrap();
    assert_eq!(parsed[0].len(), 10);
    let rows = &parsed[1..];
    assert_eq!(rows.len(), writes.len());
    assert_eq!(rows[0][4], "12345678912345.67");
    assert_eq!(rows[1][4], "12345678912345.68");
    assert_eq!(rows[2][4], "1000000000000000");
    assert_eq!(rows[3][4], "1000000000000001");
    let imported = SheetApp::parse_clip_text(&tsv, app.wb.date_system).into_source_text();
    assert_eq!(imported.len(), rows.len() + 1);
    for (i, (row, (raw, formula))) in rows.iter().zip(writes).enumerate() {
        assert_eq!(imported[i + 1].len(), 10);
        assert_eq!(
            imported[i + 1][9].0.value,
            sheetcore::Value::text(row[9].as_str())
        );
        assert_eq!(row.len(), 10);
        let payload: CancelledDraftValue = serde_json::from_str(&row[9]).unwrap();
        let expected = if matches!(raw, ValueWire::Empty) && formula.is_none() {
            CancelledDraftValue::Cleared
        } else {
            CancelledDraftValue::Value {
                raw,
                formula: formula.map(String::from),
            }
        };
        assert_eq!(payload, expected);
    }
    assert!(app.copy_cancelled_offline_drafts_to_clipboard());
    assert_eq!(crate::clipboard::read_system_clip().text, tsv);
    crate::clipboard::clear_test_clipboard();
}

#[test]
fn phase7_r4_conflict_drafts_clear_style_cross_epoch_and_10001_truncation() {
    use crate::cell_shift::{
        CancelledDraftValue, CancelledOfflineDraft, DraftArchiveOutcome,
        MAX_CANCELLED_OFFLINE_DRAFTS,
    };
    use crate::net::CoordEpoch;
    use sheetcore::{sync::Op, Value};

    let _env = crate::test_env::TestEnv::new("p7-r4-conflict-drafts");
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    let ep1 = CoordEpoch {
        struct_rev: 0,
        shift_seq: 1,
    };
    let ep2 = CoordEpoch {
        struct_rev: 1,
        shift_seq: 1,
    };
    let ep3 = CoordEpoch {
        struct_rev: 1,
        shift_seq: 2,
    };

    // 1) Explicit clear overwrites prior drafted value at the same (room, coord_epoch, sheet, row, col).
    let op_write = Op {
        site: 2,
        sheet: 0,
        row: 0,
        col: 0,
        ts: 10,
        value: (&Value::Text("old edit".into())).into(),
        formula: None,
    };
    assert_eq!(
        app.archive_cancelled_offline_op("room-1".into(), ep1, &op_write, "工作表坐标已改变".into()),
        DraftArchiveOutcome::Stored
    );
    let op_clear = Op {
        site: 2,
        sheet: 0,
        row: 0,
        col: 0,
        ts: 11,
        value: (&Value::Empty).into(),
        formula: None,
    };
    assert_eq!(
        app.archive_cancelled_offline_op("room-1".into(), ep1, &op_clear, "工作表坐标已改变".into()),
        DraftArchiveOutcome::Updated
    );
    assert_eq!(app.doc.collab.cancelled_offline_drafts.len(), 1);
    assert_eq!(
        app.doc.collab.cancelled_offline_drafts[0].value,
        CancelledDraftValue::Cleared
    );

    // 2) Style-only (`Unchanged`) preserves prior `Cleared` and prior `Value`.
    assert_eq!(
        app.push_cancelled_offline_draft(CancelledOfflineDraft {
            room_id: "room-1".into(),
            coord_epoch: ep1,
            sheet: 0,
            sheet_name: "Sheet1".into(),
            row: 0,
            col: 0,
            value: CancelledDraftValue::Unchanged,
            style_changed: true,
            merge_rect: None,
            merge_on: None,
            reason: "工作表坐标已改变".into(),
        }),
        DraftArchiveOutcome::Updated
    );
    assert_eq!(
        app.doc.collab.cancelled_offline_drafts[0].value,
        CancelledDraftValue::Cleared
    );
    assert!(app.doc.collab.cancelled_offline_drafts[0].style_changed);

    assert_eq!(
        app.push_cancelled_offline_draft(CancelledOfflineDraft {
            room_id: "room-1".into(),
            coord_epoch: ep1,
            sheet: 0,
            sheet_name: "Sheet1".into(),
            row: 1,
            col: 0,
            value: CancelledDraftValue::Value {
                raw: sheetcore::sync::ValueWire::Number(42.0),
                formula: Some("=21*2".into()),
            },
            style_changed: false,
            merge_rect: None,
            merge_on: None,
            reason: "工作表坐标已改变".into(),
        }),
        DraftArchiveOutcome::Stored
    );
    assert_eq!(
        app.push_cancelled_offline_draft(CancelledOfflineDraft {
            room_id: "room-1".into(),
            coord_epoch: ep1,
            sheet: 0,
            sheet_name: "Sheet1".into(),
            row: 1,
            col: 0,
            value: CancelledDraftValue::Unchanged,
            style_changed: true,
            merge_rect: Some((1, 0, 1, 1)),
            merge_on: Some(true),
            reason: "工作表坐标已改变".into(),
        }),
        DraftArchiveOutcome::Updated
    );
    assert_eq!(
        app.doc.collab.cancelled_offline_drafts[1].value,
        CancelledDraftValue::Value {
            raw: sheetcore::sync::ValueWire::Number(42.0),
            formula: Some("=21*2".into()),
        }
    );
    assert!(app.doc.collab.cancelled_offline_drafts[1].style_changed);
    assert_eq!(
        app.doc.collab.cancelled_offline_drafts[1].merge_rect,
        Some((1, 0, 1, 1))
    );

    // Pure style-only draft displays as `[仅样式/合并]`.
    assert_eq!(
        app.push_cancelled_offline_draft(CancelledOfflineDraft {
            room_id: "room-1".into(),
            coord_epoch: ep1,
            sheet: 0,
            sheet_name: "Sheet1".into(),
            row: 2,
            col: 0,
            value: CancelledDraftValue::Unchanged,
            style_changed: true,
            merge_rect: None,
            merge_on: None,
            reason: "工作表坐标已改变".into(),
        }),
        DraftArchiveOutcome::Stored
    );

    // 3) Cross-epoch separation at the same coordinate A1 (`(0, 0)`).
    assert_eq!(
        app.push_cancelled_offline_draft(CancelledOfflineDraft {
            room_id: "room-1".into(),
            coord_epoch: ep2,
            sheet: 0,
            sheet_name: "Sheet1".into(),
            row: 0,
            col: 0,
            value: CancelledDraftValue::Value {
                raw: sheetcore::sync::ValueWire::Text("epoch2-edit".into()),
                formula: None,
            },
            style_changed: false,
            merge_rect: None,
            merge_on: None,
            reason: "工作表坐标已改变".into(),
        }),
        DraftArchiveOutcome::Stored
    );
    assert_eq!(
        app.push_cancelled_offline_draft(CancelledOfflineDraft {
            room_id: "room-1".into(),
            coord_epoch: ep3,
            sheet: 0,
            sheet_name: "Sheet1".into(),
            row: 0,
            col: 0,
            value: CancelledDraftValue::Cleared,
            style_changed: false,
            merge_rect: None,
            merge_on: None,
            reason: "工作表坐标已改变".into(),
        }),
        DraftArchiveOutcome::Stored
    );
    assert_eq!(app.doc.collab.cancelled_offline_drafts.len(), 5);
    assert_eq!(app.doc.collab.cancelled_offline_drafts_dropped, 0);

    let tsv = app.export_cancelled_offline_drafts_tsv();
    assert!(tsv.contains("坐标纪元"), "TSV header must include coord_epoch column: {tsv}");
    assert!(tsv.contains("s0/m1\tSheet1\tA1\t[清空]\t\t是"), "{tsv}");
    assert!(tsv.contains("s0/m1\tSheet1\tA2\t42\t=21*2\t是\t合并 A2:B2"), "{tsv}");
    assert!(tsv.contains("s0/m1\tSheet1\tA3\t[仅样式/合并]\t\t是"), "{tsv}");
    assert!(tsv.contains("s1/m1\tSheet1\tA1\tepoch2-edit"), "{tsv}");
    assert!(tsv.contains("s1/m2\tSheet1\tA1\t[清空]"), "{tsv}");
    assert!(!tsv.contains("old edit"), "overwritten value must not remain after explicit clear");

    // 4) 10,001 distinct drafts: 10,000 retained + 1 dropped/truncated surfaced in UI & TSV.
    app.clear_cancelled_offline_drafts();
    assert!(app.doc.collab.cancelled_offline_drafts.is_empty());
    assert_eq!(app.doc.collab.cancelled_offline_drafts_dropped, 0);

    for i in 0..(MAX_CANCELLED_OFFLINE_DRAFTS + 1) {
        let outcome = app.push_cancelled_offline_draft(CancelledOfflineDraft {
            room_id: "room-cap".into(),
            coord_epoch: ep1,
            sheet: 0,
            sheet_name: "Sheet1".into(),
            row: (i / 100) as u32,
            col: (i % 100) as u32,
            value: CancelledDraftValue::Value {
                raw: sheetcore::sync::ValueWire::Text(format!("v{i}").into()),
                formula: None,
            },
            style_changed: false,
            merge_rect: None,
            merge_on: None,
            reason: "工作表坐标已改变".into(),
        });
        if i < MAX_CANCELLED_OFFLINE_DRAFTS {
            assert_eq!(outcome, DraftArchiveOutcome::Stored);
        } else {
            assert_eq!(outcome, DraftArchiveOutcome::Truncated);
        }
    }
    assert_eq!(app.doc.collab.cancelled_offline_drafts.len(), MAX_CANCELLED_OFFLINE_DRAFTS);
    assert_eq!(app.doc.collab.cancelled_offline_drafts_dropped, 1);

    // Updating an already-retained coordinate while at capacity succeeds without incrementing dropped.
    assert_eq!(
        app.push_cancelled_offline_draft(CancelledOfflineDraft {
            room_id: "room-cap".into(),
            coord_epoch: ep1,
            sheet: 0,
            sheet_name: "Sheet1".into(),
            row: 0,
            col: 0,
            value: CancelledDraftValue::Cleared,
            style_changed: false,
            merge_rect: None,
            merge_on: None,
            reason: "工作表坐标已改变".into(),
        }),
        DraftArchiveOutcome::Updated
    );
    assert_eq!(app.doc.collab.cancelled_offline_drafts.len(), MAX_CANCELLED_OFFLINE_DRAFTS);
    assert_eq!(app.doc.collab.cancelled_offline_drafts_dropped, 1);
    assert_eq!(
        app.doc.collab.cancelled_offline_drafts[0].value,
        CancelledDraftValue::Cleared
    );

    let btn_label = app.conflict_drafts_button_label();
    assert!(
        btn_label.contains("10000") && btn_label.contains("已丢弃1"),
        "unexpected button label: {btn_label}"
    );
    let status_msg = app.format_cancelled_edits_status(MAX_CANCELLED_OFFLINE_DRAFTS + 1);
    assert!(
        status_msg.contains("保留 10000") && status_msg.contains("已丢弃 1"),
        "unexpected status message: {status_msg}"
    );
    let truncated_tsv = app.export_cancelled_offline_drafts_tsv();
    assert!(
        truncated_tsv.contains("已保留 10000") && truncated_tsv.contains("已丢弃 1"),
        "TSV must surface truncation summary"
    );

    crate::clipboard::clear_test_clipboard();
    assert!(app.copy_cancelled_offline_drafts_to_clipboard());
    assert!(
        app.status.contains("10000") && app.status.contains("1") && app.status.contains("丢弃"),
        "clipboard status must surface dropped count: {}",
        app.status
    );

    app.clear_cancelled_offline_drafts();
    assert!(app.doc.collab.cancelled_offline_drafts.is_empty());
    assert_eq!(app.doc.collab.cancelled_offline_drafts_dropped, 0);
}

#[test]
fn phase7_f2_new_guest_against_legacy_host_gates_axis_permute_and_handles_v0_snapshot() {
    use serde_json::json;
    use sheetcore::{
        cell_shift_patch::CellShiftOverlay,
        layout::DEFAULT_ROW_H,
        structural::Structural,
        sync::{Msg, Peer},
        Value,
    };
    use std::io::{BufRead, BufReader, Write};

    let env = crate::test_env::TestEnv::new("p7-f2-legacy-host");
    let mut host_wb = sheetcore::Workbook::new_blank();
    seed_phase7_r1_baseline(&mut host_wb);
    let op = Structural::InsertRows { at: 0, n: 1 };
    sheetcore::structural::apply_structural_wb(&mut host_wb, 0, &op);
    sheetcore::formula::recalc_all(&mut host_wb);

    // Add a legacy-covered metadata change (a note at A2) to prove the v0 overlay is actually applied.
    host_wb.sheet_mut(0).notes.insert(
        sheetcore::model::CellRef { row: 1, col: 0 },
        sheetcore::notes::Note {
            r: 1,
            c: 0,
            text: "legacy-v0-note".into(),
            author: "LegacyHost".into(),
        },
    );

    // Strip format_version + v1-only metadata to simulate a 1c84f4f host payload.
    let v0_bytes = {
        let mut val = serde_json::to_value(CellShiftOverlay::capture(&host_wb)).unwrap();
        let obj = val.as_object_mut().unwrap();
        obj.remove("format_version");
        if let Some(sheets) = obj.get_mut("sheets").and_then(|s| s.as_array_mut()) {
            for sh in sheets {
                if let Some(so) = sh.as_object_mut() {
                    so.remove("tables");
                    so.remove("layout");
                    so.remove("arrays");
                    so.remove("spilled");
                    so.remove("spill_shapes");
                    so.remove("filter");
                }
            }
        }
        serde_json::to_vec(&val).unwrap()
    };
    let snap_ops = ops_from_workbook(&host_wb, 1);

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let salt = [7u8; 16];
        let room_salt = [9u8; 16];
        let room_key = sheetcore::wire::RoomKey::derive("pw", &room_salt);
        let nonce = 4242u64;
        let challenge = Msg::ChallengeSalt {
            nonce,
            salt: sheetcore::wire::b64_encode(&salt),
            room_salt: sheetcore::wire::b64_encode(&room_salt),
            protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            min_protocol_gen: 1,
            room_tag: String::new(),
        };
        let mut line = serde_json::to_string(&challenge).unwrap();
        line.push('\n');
        stream.write_all(line.as_bytes()).unwrap();
        stream.flush().unwrap();

        let mut sess = sheetcore::wire::Session::host_side(&room_key, &salt);
        let mut hello_line = String::new();
        reader.read_line(&mut hello_line).unwrap();
        let hello_plain = sess.open(hello_line.trim()).expect("open Hello");
        let hello_val: serde_json::Value = serde_json::from_str(&hello_plain).unwrap();
        assert_eq!(hello_val["t"], "Hello");
        assert_eq!(hello_val["full_tx_overlay"], json!(true));

        // Legacy 1c84f4f Welcome: room_tx=true, cell_shifts=true, NO full_tx_overlay field.
        let mut send_json = |v: serde_json::Value| {
            let mut f = sess.seal(&v.to_string());
            f.push('\n');
            stream.write_all(f.as_bytes()).unwrap();
            stream.flush().unwrap();
        };
        send_json(json!({
            "t": "Welcome",
            "protocol_gen": sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            "min_protocol_gen": 1,
            "reorder_tx": true,
            "site": 2,
            "doc": "doc",
            "peers": [[1, "LegacyHost", 1]],
            "delta_sync": false,
            "clock": 10,
            "batch_ops": true,
            "cell_shifts_v2": true,
            "room_tx": true,
            "sort_permutation": true,
            "structural_ack": true,
            "thread_changes": true,
            "palette_styles": true,
            "room_id": "legacy-room",
            "watermark": 1,
            "structure_revision": 1,
            "binary_v3": false,
            "compact_v3": false,
            "acked_op_ts": 0
        }));
        send_json(serde_json::to_value(Msg::StructuralLog { items: vec![(0, op)] }).unwrap());
        send_json(
            serde_json::to_value(Msg::SnapshotChunk {
                ops: snap_ops,
                last: false,
            })
            .unwrap(),
        );
        send_json(
            serde_json::to_value(Msg::CellShiftOverlayPart {
                seq: 0,
                index: 0,
                last: true,
                data: hex::encode(&v0_bytes),
                raw_data: Vec::new(),
            })
            .unwrap(),
        );
        send_json(serde_json::to_value(Msg::Snapshot { ops: Vec::new() }).unwrap());
        // Keep the connection open until guest shuts down so guest stays live for the AxisPermute gate check.
        let mut eof = String::new();
        let _ = reader.read_line(&mut eof);
    });

    let mut guest = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    guest.wb.path = Some(env.path("f2_new_guest.xlsx"));
    seed_phase7_r1_baseline(&mut guest.wb);
    guest.net = Some(
        crate::net::join(
            2,
            "NewGuest".into(),
            "doc".into(),
            &format!("127.0.0.1:{port}"),
            "pw".into(),
        )
        .unwrap(),
    );
    guest.doc.collab.peer = Some(Peer::new(2));
    guest.undo.set_site(2);

    let start = std::time::Instant::now();
    while !(guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot) {
        tick_ui_frame(&mut guest);
        assert!(start.elapsed().as_secs() < 5, "status={}", guest.status);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    for _ in 0..3 {
        tick_ui_frame(&mut guest);
    }

    // 1) Legacy v0 snapshot + StructuralLog settled cleanly ONCE (no double shift),
    //    and legacy-covered metadata (note from v0 overlay) was applied.
    assert!(guest.net.as_ref().unwrap().supports_room_tx());
    assert!(!guest.net.as_ref().unwrap().supports_full_tx_overlay());
    assert_eq!(guest.wb.sheet(0).tables[0].range, (1, 0, 2, 1));
    assert!((guest.wb.sheet(0).rows.size(1) - 60.0).abs() < 1e-4);
    assert!((guest.wb.sheet(0).rows.size(2) - DEFAULT_ROW_H).abs() < 1e-4);
    assert_eq!(guest.wb.sheet(0).value(2, 1), Value::Number(100.0));
    assert_eq!(
        guest
            .wb
            .sheet(0)
            .notes
            .get(&sheetcore::model::CellRef { row: 1, col: 0 })
            .map(|n| n.text.as_str()),
        Some("legacy-v0-note"),
        "legacy v0 overlay metadata must actually be installed"
    );

    // 2) Local AxisPermute initiation against the legacy host must be blocked with upgrade notice.
    let moved = guest.move_axis_headers(true, 1, 2, 5);
    assert!(!moved, "AxisPermute must be gated against legacy full_tx_overlay=false host");
    assert!(
        guest.status.contains("升级") && guest.status.contains("完整元数据快照"),
        "unexpected gate status: {}",
        guest.status
    );
    assert!(
        !guest.net.as_ref().unwrap().pending_structure(),
        "blocked AxisPermute must not enter pending_structure"
    );
    assert_eq!(guest.wb.sheet(0).tables[0].range, (1, 0, 2, 1));

    guest.net.take().unwrap().shutdown();
    let _ = server.join();
}

#[test]
fn phase7_r3_app_ai_rich_only_cell_batch_remote_edit_leave_session_undo_skips_cleanly() {
    use sheetcore::{richtext::RichRun, Cell, Value};

    let env = crate::test_env::TestEnv::new("p7-r3-ai-rich-only-leave");
    let ctx = eframe::egui::Context::default();

    let make_runs = || {
        let mut bold = RichRun::plain("total");
        bold.bold = true;
        vec![RichRun::plain("Revenue "), bold]
    };

    // Test all 4 peer replacement types from peer-review R3: text, number, formula, blank.
    let replacements: [(&str, Cell); 4] = [
        (
            "text",
            Cell {
                value: Value::Text("Peer replacement".into()),
                formula: None,
            },
        ),
        (
            "number",
            Cell {
                value: Value::Number(123.0),
                formula: None,
            },
        ),
        (
            "formula",
            Cell {
                value: Value::Number(4.0),
                formula: Some("2+2".into()),
            },
        ),
        (
            "blank",
            Cell {
                value: Value::Empty,
                formula: None,
            },
        ),
    ];

    for (label, peer_cell) in replacements {
        let (mut host, mut guest) = sort_apps(&env);
        let a1_runs = make_runs();
        let initial = Cell {
            value: Value::Text("Revenue total".into()),
            formula: None,
        };
        for app in [&mut host, &mut guest] {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, initial.clone());
            sh.rich.insert((0, 0), a1_runs.clone());
            if let Some(peer) = app.doc.collab.peer.as_mut() {
                peer.seed_cell(0, 0, 0, &initial);
            }
        }
        guest.ai.bound_doc_uid = Some(guest.doc_uid);
        guest.ai.messages.push(crate::ai_agent::AiMessage {
            role: crate::ai_agent::AiRole::Assistant,
            content: String::new(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });

        // 1) AI set_cells duplicate-coordinate write strips RichRuns with zero net input/style diff.
        let tc = crate::ai_agent::ToolCallSpec {
            name: "set_cells".into(),
            arguments: serde_json::json!({
                "edits": [
                    {"cell": "A1", "value": 99},
                    {"cell": "A1", "value": "Revenue total"}
                ]
            }),
        };
        let _ = guest.execute_ai_tool(&tc, &ctx);
        assert_eq!(
            guest.wb.sheet(0).value(0, 0),
            Value::Text("Revenue total".into()),
            "{label}: duplicate AI write returns plain text"
        );
        assert!(
            !guest.wb.sheet(0).rich.contains_key(&(0, 0)),
            "{label}: intermediate numeric write strips RichRuns"
        );
        assert_eq!(guest.undo.depth().0, 1, "{label}: rich-only CellBatch recorded");

        // Let host observe guest's AI write so host's LWW clock advances past guest's op.
        let guest_ts = guest.doc.collab.peer.as_ref().unwrap().clock;
        until(&mut host, &mut guest, |h, _| {
            h.doc.collab.peer.as_ref().unwrap().clock >= guest_ts
        });

        // 2) Remote peer (host) edits A1 to `peer_cell` and broadcasts it to guest.
        host.wb.sheet_mut(0).set(0, 0, peer_cell.clone());
        host.wb.sheet_mut(0).rich.remove(&(0, 0));
        host.broadcast_cells(&[(0, 0, 0)]);
        until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0)
                .get(0, 0)
                .map_or_else(|| peer_cell.is_blank(), |cur| cur.same_input(&peer_cell))
        });
        assert!(!guest.wb.sheet(0).rich.contains_key(&(0, 0)));
        assert_eq!(guest.undo.depth().0, 1, "{label}: remote edit does not enter local undo stack");

        // 3) Local user executes "断开协作" (`leave_session`) — removes net/locks, keeps local CellBatch.
        guest.leave_session();
        assert!(guest.net.is_none());
        assert_eq!(guest.undo.depth().0, 1);

        // 4) Local user executes `apply_undo(false)` -> must skip cleanly without attaching stale RichRuns!
        let _ = guest.apply_undo(false);
        assert!(
            guest
                .wb
                .sheet(0)
                .get(0, 0)
                .map_or_else(|| peer_cell.is_blank(), |cur| cur.same_input(&peer_cell)),
            "{label}: peer cell input must remain intact"
        );
        assert!(
            !guest.wb.sheet(0).rich.contains_key(&(0, 0)),
            "{label}: stale RichRuns must NOT be attached onto peer's replacement cell"
        );
    }

    // 5) Unconflicted rich-only AI CellBatch after leave_session still roundtrips Undo/Redo cleanly.
    let (_host, mut guest) = sort_apps(&env);
    let a1_runs = make_runs();
    let initial = Cell {
        value: Value::Text("Revenue total".into()),
        formula: None,
    };
    guest.wb.sheet_mut(0).set(0, 0, initial.clone());
    guest.wb.sheet_mut(0).rich.insert((0, 0), a1_runs.clone());
    guest.ai.bound_doc_uid = Some(guest.doc_uid);
    guest.ai.messages.push(crate::ai_agent::AiMessage {
        role: crate::ai_agent::AiRole::Assistant,
        content: String::new(),
        reasoning: String::new(),
        reasoning_open: false,
        tool_logs: Vec::new(),
        timeline: Vec::new(),
        error: None,
        undo_ids: Vec::new(),
        exported_files: Vec::new(),
    });
    let tc = crate::ai_agent::ToolCallSpec {
        name: "set_cells".into(),
        arguments: serde_json::json!({
            "edits": [
                {"cell": "A1", "value": 99},
                {"cell": "A1", "value": "Revenue total"}
            ]
        }),
    };
    let _ = guest.execute_ai_tool(&tc, &ctx);
    assert!(!guest.wb.sheet(0).rich.contains_key(&(0, 0)));
    guest.leave_session();
    assert!(guest.apply_undo(false), "{}", guest.status);
    assert_eq!(guest.wb.sheet(0).rich.get(&(0, 0)), Some(&a1_runs));
    assert!(guest.apply_undo(true), "{}", guest.status);
    assert!(!guest.wb.sheet(0).rich.contains_key(&(0, 0)));
}

#[test]
fn phase7_r1_aborted_snapshot_denied_or_disconnected_clears_struct_history() {
    use sheetcore::{
        cell_shift_patch::CellShiftOverlay,
        structural::Structural,
        sync::Peer,
    };
    use std::sync::Arc;

    let env = crate::test_env::TestEnv::new("p7-r1-aborted-snapshot");
    let op = Structural::InsertRows { at: 0, n: 1 };

    for abort_kind in ["denied", "disconnected"] {
        let (port, _srv) = spawn_silent_listener();
        let mut guest = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        guest.wb.path = Some(env.path(&format!("r1_abort_{abort_kind}.xlsx")));
        seed_phase7_r1_baseline(&mut guest.wb);
        let dummy_overlay = Arc::new(CellShiftOverlay::capture(&guest.wb));
        guest.net = Some(
            crate::net::join(
                2,
                "Guest".into(),
                "doc".into(),
                &format!("127.0.0.1:{port}"),
                "pw".into(),
            )
            .unwrap(),
        );
        guest.doc.collab.peer = Some(Peer::new(2));
        guest.undo.set_site(2);

        // Enqueue Welcome -> StructuralHistory -> CellShiftOverlay -> abort (Denied or Disconnected)
        // WITHOUT SnapshotDone, then run real UI frame order.
        {
            let net = guest.net.as_ref().unwrap();
            net.inject_event_for_test(crate::net::NetEvent::Welcome {
                room_id: net.connected_room_id(),
                peers: vec![(1, "Host".into(), 1)],
                delta_sync: false,
                clock: 5,
            });
            net.inject_event_for_test(crate::net::NetEvent::StructuralHistory(vec![(
                0,
                op.clone(),
            )]));
            net.inject_event_for_test(crate::net::NetEvent::CellShiftOverlay {
                overlay: dummy_overlay,
                seq: 1,
            });
            if abort_kind == "denied" {
                net.inject_event_for_test(crate::net::NetEvent::Denied("宿主拒绝连接".into()));
            } else {
                net.inject_event_for_test(crate::net::NetEvent::Disconnected("连接中断".into()));
            }
        }

        tick_ui_frame(&mut guest);
        assert!(!guest.doc.collab.in_snapshot, "{abort_kind}: in_snapshot must clear");
        assert!(!guest.doc.collab.joined_doc, "{abort_kind}: joined_doc must stay false");
        assert!(
            guest.doc.collab.struct_history.is_empty(),
            "{abort_kind}: aborted snapshot must clear struct_history"
        );
        assert_eq!(guest.doc.collab.history_planted, 0);
        assert!(guest.doc.collab.shift_intro.overlay.is_none());
        assert_eq!(guest.doc.collab.shift_intro.baseline_struct_rev, 0);
        assert_eq!(
            guest.wb.sheet(0).tables[0].range,
            (0, 0, 1, 1),
            "{abort_kind}: aborted room StructuralHistory must NOT shift local Table1"
        );
        assert!(
            (guest.wb.sheet(0).rows.size(0) - 60.0).abs() < 1e-4,
            "{abort_kind}: aborted room StructuralHistory must NOT shift local row height"
        );

        // Additional UI frames must also leave local metadata untouched.
        for _ in 0..3 {
            tick_ui_frame(&mut guest);
        }
        assert_eq!(guest.wb.sheet(0).tables[0].range, (0, 0, 1, 1));
        assert!((guest.wb.sheet(0).rows.size(0) - 60.0).abs() < 1e-4);
    }
}







#[test]
fn conditional_paste_room_copies_cuts_undo_redo_and_late_join() {
    use sheetcore::{
        Value,
        cf::{CfBlock, CfKind, CfRule, Dxf},
    };
    let env = crate::test_env::TestEnv::new("cf-paste-room-atomic");
    let baseline = |wb: &mut sheetcore::Workbook| {
        wb.sheets.push(sheetcore::Sheet::new("目标"));
        let sh = wb.sheet_mut(0);
        sh.cf.dxfs.push(Dxf {
            bold: true,
            ..Default::default()
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 0, 0)],
            rules: vec![CfRule {
                kind: CfKind::Expr {
                    formula: "A1>0".into(),
                    dxf: 0,
                },
                priority: 1,
                stop: false,
            }],
            pivot: false,
        });
    };
    let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
    let original = host.wb.sheet(0).cf.clone();
    let initial = guest.undo.depth();
    for cut in [false, true] {
        guest.switch_sheet_view(0);
        guest.sel = (0, 0);
        guest.sel_end = guest.sel;
        guest.clip_copy(cut, &eframe::egui::Context::default());
        let text = guest.clipboard.clip_stamp.clone();
        guest.switch_sheet_view(1);
        guest.sel = (2, 2);
        guest.sel_end = guest.sel;
        guest.clip_paste(false, text);
        assert_eq!(
            guest.wb.sheet(1).value(2, 2),
            Value::Empty,
            "{}",
            guest.status
        );
        let pasted =
            |app: &SheetApp| {
                let dst = app.wb.sheet(1);
                dst.value(2, 2) == Value::Number(2.) && dst.cf.blocks.iter().any(|b| {
                    b.ranges == [(2, 2, 2, 2)]
                        && matches!(&b.rules[0].kind,CfKind::Expr{formula,..} if formula=="C3>0")
                }) && app.wb.sheet(0).cf.blocks.is_empty() == cut
            };
        until(&mut host, &mut guest, |h, g| pasted(h) && pasted(g));
        assert_eq!(guest.undo.depth().0, initial.0 + 1);
        if cut {
            let mut late = late_join(&env, &guest, baseline);
            until(&mut host, &mut late, |_, l| l.doc.collab.joined_doc && pasted(l));
        }
        assert!(guest.apply_undo(false), "{}", guest.status);
        until(&mut host, &mut guest, |h, g| {
            [h, g].iter().all(|v| {
                v.wb.sheet(0).cf == original
                    && v.wb.sheet(1).cf.blocks.is_empty()
                    && v.wb.sheet(1).value(2, 2) == Value::Empty
            })
        });
        if cut {
            assert!(guest.apply_undo(true), "{}", guest.status);
            until(&mut host, &mut guest, |h, g| pasted(h) && pasted(g));
        }
    }
}

#[test]
fn conditional_paste_room_retains_offline_request_across_reconnect() {
    use sheetcore::{
        Value,
        cf::{CfBlock, CfKind, CfRule, Dxf},
    };
    let env = crate::test_env::TestEnv::new("cf-paste-offline");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        let cf = &mut wb.sheet_mut(0).cf;
        cf.dxfs.push(Dxf {
            bold: true,
            ..Default::default()
        });
        cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 0, 0)],
            rules: vec![CfRule {
                kind: CfKind::Expr {
                    formula: "A1>0".into(),
                    dxf: 0,
                },
                priority: 1,
                stop: false,
            }],
            pivot: false,
        });
    });
    guest.net.as_ref().unwrap().disconnect_socket_for_test();
    guest.doc.collab.room_lost = true;
    guest.sel = (0, 0);
    guest.sel_end = guest.sel;
    guest.clip_copy(false, &eframe::egui::Context::default());
    let text = guest.clipboard.clip_stamp.clone();
    guest.sel = (3, 2);
    guest.sel_end = guest.sel;
    guest.clip_paste(false, text);
    assert!(
        !guest.doc.collab.shift_intro.conditional_queue.is_empty(),
        "{}",
        guest.status
    );
    assert_eq!(guest.wb.sheet(0).value(3, 2), Value::Empty);
    guest.clear_internal_clip();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        host.poll_net();
        guest.poll_net();
        if [&host, &guest].into_iter().all(|a| {
            a.wb.sheet(0).value(3, 2) == Value::Number(2.) && a.wb.sheet(0).cf.blocks.len() == 2
        }) && guest.doc.collab.shift_intro.conditional_queue.is_empty()
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "host={} guest={} queue={:?} net={:?} joined={} snap={} lost={} pending={} host/guest cells={:?}/{:?}",
            host.status,
            guest.status,
            guest
                .doc.collab.shift_intro
                .conditional_queue
                .front()
                .map(|q| q.test_state()),
            guest.current_outbox_coord(),
            guest.doc.collab.joined_doc,
            guest.doc.collab.in_snapshot,
            guest.doc.collab.room_lost,
            guest.net.as_ref().is_some_and(|n| n.pending_structure()),
            host.wb.sheet(0).value(3, 2),
            guest.wb.sheet(0).value(3, 2)
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    guest.net.as_ref().unwrap().disconnect_socket_for_test();
    guest.doc.collab.room_lost=true;
    assert!(guest.apply_undo(false),"{}",guest.status);
    assert_eq!(guest.wb.sheet(0).value(3,2),Value::Number(2.));
    until(&mut host,&mut guest,|h,g|g.doc.collab.shift_intro.conditional_queue.is_empty() && [h,g].into_iter().all(|v|v.wb.sheet(0).value(3,2)==Value::Empty && v.wb.sheet(0).cf.blocks.len()==1));

}

#[test]
fn conditional_paste_room_host_enforces_rich_format_permission_on_unlocked_cell() {
    use sheetcore::{
        Cell, Value, cell_shift_patch::ConditionalPastePatch, protection::SheetProtection,
        richtext::RichRun, style::CellStyle, sync::CellShiftPhase, tx::RoomTxPatch,
    };
    let env = crate::test_env::TestEnv::new("cf-paste-room-protected-rich");
    let baseline = |wb: &mut sheetcore::Workbook| {
        let unlocked = wb.styles.intern(CellStyle {
            locked: false,
            ..Default::default()
        });
        let sh = wb.sheet_mut(0);
        sh.set(
            0,
            1,
            Cell {
                value: Value::Text("ab".into()),
                formula: None,
            },
        );
        sh.set_style(0, 1, unlocked);
        sh.protection = Some(SheetProtection::default());
    };
    let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
    let before = host.wb.clone();
    let mut after = before.clone();
    let mut a = RichRun::plain("a");
    a.bold = true;
    after
        .sheet_mut(0)
        .rich
        .insert((0, 1), vec![a, RichRun::plain("b")]);
    let patch = std::sync::Arc::new(RoomTxPatch::ConditionalPaste(
        ConditionalPastePatch::between(&before, &after, 0, false, true).unwrap(),
    ));
    guest
        .net
        .as_ref()
        .unwrap()
        .request_room_tx(234, CellShiftPhase::Forward, patch)
        .unwrap();
    until(&mut host, &mut guest, |_, g| g.status.contains("受保护"));
    assert!(host.wb.sheet(0).rich.is_empty());
    assert!(guest.wb.sheet(0).rich.is_empty());
}

#[test]
fn room_table_filters_growth_hides_new_nonmatch_and_replays_visibility_on_both_peers() {
    use sheetcore::{Cell, Value, sort_filter::Filter, table::Table};
    let env = crate::test_env::TestEnv::new("room-filtered-growth");
    for single in [true, false] {
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            let sh = wb.sheet_mut(0);
            let text = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
            let mut left = Filter::new(3, 0, 4, 1);
            left.allows.insert(0, ["keep".into()].into_iter().collect());
            sh.set(3, 0, text("Kind"));
            sh.set(3, 1, text("Region"));
            sh.set(4, 0, text("keep"));
            sh.tables.push(Table {
                name: "Orders".into(),
                display: "Orders".into(),
                range: left.range,
                columns: vec!["Kind".into(), "Region".into()],
                column_ids: vec![1, 2],
                ..Default::default()
            });
            if single {
                // A lone imported ListObject can use the legacy worksheet slot.
                // Its first non-matching row must be hidden even with an empty old mask.
                sh.filter = Some(left);
            } else {
                sh.tables[0].filter = Some(Box::new(left));
                let mut other = Filter::new(3, 3, 6, 3);
                other.allows.insert(3, ["yes".into()].into_iter().collect());
                sh.set(3, 3, text("Active"));
                sh.set(4, 3, text("yes"));
                sh.set(5, 3, text("yes"));
                sh.set(6, 3, text("no"));
                sh.tables.push(Table {
                    name: "Accounts".into(),
                    display: "Accounts".into(),
                    range: other.range,
                    columns: vec!["Active".into()],
                    column_ids: vec![1],
                    filter: Some(Box::new(other)),
                    ..Default::default()
                });
                sh.hidden_rows.insert(6);
            }
            sh.hidden_rows_user.insert(8);
        });
        let check = |app: &SheetApp, grown: bool| {
            let sh = app.wb.sheet(0);
            let left = sh.filter_for_range((3, 0, if grown { 5 } else { 4 }, 1)).unwrap();
            assert!(left.allows[&0].contains("keep"));
            assert!(!sh.hidden_rows.contains(&4));
            assert_eq!(sh.hidden_rows.contains(&5), grown, "single={single}, grown={grown}");
            assert_eq!(sh.hidden_rows.contains(&6), !single);
            assert!(sh.hidden_rows_user.contains(&8));
            if !single {
                assert!(sh.filter_for_range((3, 3, 6, 3)).unwrap().allows[&3].contains("yes"));
            }
        };
        check(&host, false);
        check(&guest, false);
        guest.sel = (5, 0);
        guest.sel_end = guest.sel;
        guest.begin_edit(Some("drop".into()));
        assert!(guest.commit_edit(None), "{}", guest.status);
        for (step, grown) in [true, false, true].into_iter().enumerate() {
            if step > 0 {
                assert!(guest.apply_undo(grown), "{}", guest.status);
            }
            until(&mut host, &mut guest, |h, g| {
                [h, g].iter().all(|app| {
                    let sh = app.wb.sheet(0);
                    sh.tables[0].range.2 == if grown { 5 } else { 4 }
                        && sh.value(5, 0) == if grown { Value::Text("drop".into()) } else { Value::Empty }
                })
            });
            check(&host, grown);
            check(&guest, grown);
        }
    }
}

#[test]
fn room_table_growth_and_cell_images_converge_on_live_peers_undo_and_late_join() {
    use sheetcore::{Cell, Value, cell_images::CellImage, table::Table};
    let env = crate::test_env::TestEnv::new("room-table-cell-image");
    let baseline = |wb: &mut sheetcore::Workbook| {
        let sh = wb.sheet_mut(0);
        let mut t = Table::default();
        t.name = "Amounts".into();
        t.display = t.name.clone();
        t.header_row = true;
        t.range = (3, 0, 4, 1);
        t.columns = vec!["Qty".into(), "Total".into()];
        t.column_ids = vec![3,1];
        t.calculated_columns.insert("Total".into(), "A5*2".into());
        sh.tables.push(t);
        sh.set(
            3,
            0,
            Cell {
                formula: None,
                value: Value::Text("Qty".into()),
            },
        );
        sh.set(
            3,
            1,
            Cell {
                formula: None,
                value: Value::Text("Total".into()),
            },
        );
    };
    let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
    guest.sel = (5, 0);
    guest.sel_end = guest.sel;
    guest.begin_edit(Some("11".into()));
    assert!(guest.commit_edit(None), "{}", guest.status);
    let grown = |app: &SheetApp| {
        app.wb.sheet(0).tables[0].range.2 == 5 && app.wb.sheet(0).value(5, 1) == Value::Number(22.0)
    };
    until(&mut host, &mut guest, |h, g| grown(h) && grown(g));
    assert!(
        guest.host_receipt_covers_workbook(),
        "host acknowledged the table and its formulas"
    );
    guest.wb.sheet_mut(0).tables[0]
        .style_name
        .push_str("local change");
    assert!(
        !guest.host_receipt_covers_workbook(),
        "a local table edit is outside the receipt"
    );
    guest.wb.sheet_mut(0).tables[0].style_name = host.wb.sheet(0).tables[0].style_name.clone();
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        [h, g].iter().all(|a| {
            a.wb.sheet(0).tables[0].range.2 == 4 && a.wb.sheet(0).value(5, 1) == Value::Empty
        })
    });
    assert!(guest.apply_undo(true), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| grown(h) && grown(g));

    guest.sel = (3, 2);
    guest.sel_end = guest.sel;
    guest.begin_edit(Some("Margin".into()));
    assert!(guest.commit_edit(None), "{}", guest.status);
    until(&mut host, &mut guest, |h,g| [h,g].iter().all(|a| a.wb.sheet(0).tables[0].column_ids == [3,1,2]));
    let asset = {
        let mut data = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(3, 2, image::Rgba([88, 26, 203, 255]))
            .write_to(&mut data, image::ImageFormat::Png)
            .unwrap();
        CellImage {
            data: std::sync::Arc::new(data.into_inner()),
            width: 3,
            height: 2,
            ext: "png".into(),
            alt: "商品".into(),
        }
    };
    guest.sel = (8, 1);
    guest.sel_end = guest.sel;
    guest.insert_cell_image(asset.clone()).unwrap();
    let has_image = |app: &SheetApp| {
        app.wb
            .sheet(0)
            .formula_of(8, 1)
            .is_some_and(|f| f.contains("DISPIMG"))
            && app.wb.cell_images.values().any(|a| a == &asset)
    };
    until(&mut host, &mut guest, |h, g| has_image(h) && has_image(g));
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        [h, g]
            .iter()
            .all(|a| a.wb.sheet(0).formula_of(8, 1).is_none())
    });
    assert!(guest.apply_undo(true), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| has_image(h) && has_image(g));
    let mut late = late_join(&env, &guest, |_| {});
    until(&mut host, &mut late, |_, l| {
        l.doc.collab.joined_doc && grown(l) && has_image(l)
    });
    let saved = env.path("guest-copy.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &late.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&saved).unwrap();
    assert_eq!(reopened.sheet(0).tables[0].range, (3, 0, 5, 2));
    assert_eq!(reopened.sheet(0).tables[0].column_ids, [3,1,2]);
    assert_eq!(reopened.cell_images.values().next(), Some(&asset));
}


#[test]
fn room_image_catalog_converges_when_selector_changes_after_late_join() {
    use sheetcore::{Value, cell_images::CellImage};
    let env = crate::test_env::TestEnv::new("room-image-catalog-selector");
    let baseline = |wb: &mut sheetcore::Workbook| {
        for (id, color) in [("ID_first", 40), ("ID_second", 80)] {
            let mut data = std::io::Cursor::new(Vec::new());
            image::RgbaImage::from_pixel(2, 2, image::Rgba([color, 0, 0, 255]))
                .write_to(&mut data, image::ImageFormat::Png)
                .unwrap();
            wb.cell_images.insert(
                id.into(),
                CellImage {
                    data: std::sync::Arc::new(data.into_inner()),
                    width: 2,
                    height: 2,
                    ext: "png".into(),
                    alt: id.into(),
                },
            );
            wb.cell_image_catalog.insert(id.into());
        }
    };
    let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
    let formula = "=DISPIMG(IF(D7,B7,C7),1)";
    for (col, input) in [(1, "ID_first"), (2, "ID_second"), (3, "1"), (4, formula)] {
        host.sel = (6, col);
        host.sel_end = host.sel;
        host.begin_edit(Some(input.into()));
        assert!(host.commit_edit(None), "{}", host.status);
    }
    let selected = |app: &SheetApp, id: &str| {
        let sh = app.wb.sheet(0);
        sh.formula_of(6, 4).is_some_and(|f| {
            sheetcore::cell_images::resolve(&app.wb, 0, 6, 4, f).is_some_and(|s| {
                s.source == id
                    && app
                        .wb
                        .cell_images
                        .get(&s.source)
                        .is_some_and(|a| a.alt == id)
            })
        })
    };
    until(&mut host, &mut guest, |h, g| {
        selected(h, "ID_first") && selected(g, "ID_first")
    });
    let mut late = late_join(&env, &guest, |_| {});
    // A visible image does not prove that the rest of the catalog has
    // arrived. Both must converge before the selector changes on the guest.
    until(&mut host, &mut late, |_, l| {
        l.doc.collab.joined_doc
            && !l.doc.collab.in_snapshot
            && selected(l, "ID_first")
            && l.wb.cell_image_catalog.contains("ID_second")
    });
    assert!(late.wb.cell_image_catalog.contains("ID_second"));
    guest.sel = (6, 3);
    guest.sel_end = guest.sel;
    guest.begin_edit(Some("0".into()));
    assert!(guest.commit_edit(None), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        selected(h, "ID_second") && selected(g, "ID_second")
    });
    until(&mut host, &mut late, |_, l| selected(l, "ID_second"));
    assert_eq!(late.wb.sheet(0).value(6, 3), Value::Number(0.0));
}


#[test]
fn room_image_redo_after_local_undo_sends_only_on_explicit_redo() {
    use sheetcore::{cell_images::CellImage, sync::{Cursor, Peer}};
    let env = crate::test_env::TestEnv::new("image-redo-after-room-creation");
    let mut host = SheetApp::new_with_context(&eframe::egui::Context::default(),None);
    let mut guest = SheetApp::new_with_context(&eframe::egui::Context::default(),None);
    host.wb.path=Some(env.path("host.xlsx"));
    guest.wb.path=Some(env.path("guest.xlsx"));
    let mut data=std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(2,2,image::Rgba([63,20,100,255])).write_to(&mut data,image::ImageFormat::Png).unwrap();
    host.insert_cell_image(CellImage{data: std::sync::Arc::new(data.into_inner()),width:2,height:2,ext:"png".into(),alt:"前期".into()}).unwrap();
    assert!(host.apply_undo(false));
    assert!(host.wb.cell_images.is_empty());
    let (net,port)=crate::net::host_for_test(1,"Host","doc","sort");
    let mut peer=Peer::new(1);
    peer.seed_workbook(&host.wb);
    net.seed_snapshot(&peer,&host.wb,Cursor {site:1,name:"Host".into(),color:1,sheet:0,row:0,col:0,end_row:None,end_col:None});
    host.net=Some(net); host.doc.collab.peer=Some(peer); host.undo.begin_host_history(1);
    guest.net=Some(crate::net::join(2,"Guest".into(),"doc".into(),&format!("127.0.0.1:{port}"),"sort".into()).unwrap());
    guest.doc.collab.peer=Some(Peer::new(2)); guest.undo.set_site(2);
    until(&mut host,&mut guest,|_,g|g.doc.collab.joined_doc && !g.doc.collab.in_snapshot);
    assert!(guest.wb.cell_images.is_empty());
    assert!(host.apply_undo(true),"{}",host.status);
    until(&mut host,&mut guest,|h,g| h.wb.cell_image_catalog.len()==1 && g.wb.cell_image_catalog==h.wb.cell_image_catalog);
    assert!(host.apply_undo(false),"{}",host.status);
    until(&mut host,&mut guest,|h,g|h.wb.cell_images.is_empty() && g.wb.cell_images.is_empty());
    assert!(host.apply_undo(true),"{}",host.status);
    until(&mut host,&mut guest,|h,g|h.wb.cell_image_catalog.len()==1 && h.wb.cell_images==g.wb.cell_images);
}

#[test]
fn room_data_validation_set_copy_paste_whole_column_fill_move_and_undo_converge() {
    use crate::fill_seq::FillMode;
    use sheetcore::dv::{self, DataValidation, DvKind};
    let env = crate::test_env::TestEnv::new("room-dv-sync");
    let ctx = eframe::egui::Context::default();
    let (mut host, mut guest) = sort_apps(&env);
    let rule = DataValidation {
        ranges: vec![(11, 14, 11, 14)],
        kind: DvKind::List,
        f1: r#""普通常规,普通常规1""#.into(),
        ..Default::default()
    };

    // 1) Host sets DV on O12 -> converges on both Host and Guest.
    host.sel = (11, 14);
    host.sel_end = (11, 14);
    assert!(host.replace_validation_rule((11, 14, 11, 14), Some(rule.clone())), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        dv::find(&h.wb.sheet(0).dv, 11, 14).is_some_and(|d| d.same_rule(&rule))
            && h.wb.sheet(0).dv == g.wb.sheet(0).dv
    });

    // 2) Host copies O12 and pastes to O13:O15 -> converges on Guest.
    host.clip_copy(false, &ctx);
    host.sel = (12, 14);
    host.sel_end = (14, 14);
    host.clip_paste(false, host.clipboard.clip_stamp.clone());
    until(&mut host, &mut guest, |h, g| {
        (12..=14).all(|r| dv::find(&h.wb.sheet(0).dv, r, 14).is_some_and(|d| d.same_rule(&rule)))
            && h.wb.sheet(0).dv == g.wb.sheet(0).dv
    });

    // 3) Guest copies O15 and fills down via drag fill handle to O17 -> converges on Host, plus Undo/Redo.
    guest.sel = (14, 14);
    guest.sel_end = (14, 14);
    guest.smart_fill_to_mode(16, true, FillMode::CopyCells, false);
    until(&mut host, &mut guest, |h, g| {
        (15..=16).all(|r| dv::find(&h.wb.sheet(0).dv, r, 14).is_some_and(|d| d.same_rule(&rule)))
            && h.wb.sheet(0).dv == g.wb.sheet(0).dv
    });
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        dv::find(&h.wb.sheet(0).dv, 16, 14).is_none() && h.wb.sheet(0).dv == g.wb.sheet(0).dv
    });
    assert!(guest.apply_undo(true), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        dv::find(&h.wb.sheet(0).dv, 16, 14).is_some_and(|d| d.same_rule(&rule))
            && h.wb.sheet(0).dv == g.wb.sheet(0).dv
    });

    // 4) Host pastes blank O12 dropdown to O18:O1048576 (Ctrl+Shift+Down > 500k rows) in a collab room!
    host.sel = (11, 14);
    host.sel_end = (11, 14);
    host.clip_copy(false, &ctx);
    host.sel = (17, 14);
    host.sel_end = (1_048_575, 14);
    host.clip_paste(false, host.clipboard.clip_stamp.clone());
    until(&mut host, &mut guest, |h, g| {
        dv::find(&h.wb.sheet(0).dv, 1_048_575, 14).is_some_and(|d| d.same_rule(&rule))
            && h.wb.sheet(0).dv == g.wb.sheet(0).dv
    });

    // 5) Host drag-moves O12 to P12 -> converges on Guest and Late joiner.
    host.sel = (11, 14);
    host.sel_end = (11, 14);
    assert!(host.move_selection_with_history(0, 1, true), "{}", host.status);
    until(&mut host, &mut guest, |h, g| {
        dv::find(&h.wb.sheet(0).dv, 11, 14).is_none()
            && dv::find(&h.wb.sheet(0).dv, 11, 15).is_some_and(|d| d.same_rule(&rule))
            && h.wb.sheet(0).dv == g.wb.sheet(0).dv
    });
    let mut late = late_join(&env, &guest, |_| {});
    until(&mut host, &mut late, |h, l| {
        l.doc.collab.joined_doc && !l.doc.collab.in_snapshot && l.wb.sheet(0).dv == h.wb.sheet(0).dv
    });
}

#[test]
fn room_data_validation_edits_keep_host_receipt_covered_and_delegated_save_clears_dirty() {
    use sheetcore::dv::{self, DataValidation, DvKind};
    use std::time::{Duration, Instant};

    let env = crate::test_env::TestEnv::new("room-dv-delegated-save");
    let (mut host, mut guest) = sort_apps(&env);
    let guest_path = guest.wb.path.clone().expect("guest path");
    guest.doc.collab.shared_client_source = Some((guest.doc_uid, guest_path));

    let rule = DataValidation {
        ranges: vec![(11, 14, 11, 14)],
        kind: DvKind::List,
        f1: r#""普通常规,普通常规1""#.into(),
        ..Default::default()
    };

    // 1) Host sets DV on O12 -> Guest receives synced DV and host receipt still covers workbook.
    host.sel = (11, 14);
    host.sel_end = (11, 14);
    assert!(
        host.replace_validation_rule((11, 14, 11, 14), Some(rule.clone())),
        "{}",
        host.status
    );
    until(&mut host, &mut guest, |h, g| {
        dv::find(&h.wb.sheet(0).dv, 11, 14).is_some_and(|d| d.same_rule(&rule))
            && h.wb.sheet(0).dv == g.wb.sheet(0).dv
    });
    assert!(guest.wb.sheet(0).dv_dirty);
    assert!(
        guest.host_receipt_covers_workbook(),
        "synced DV edit from host must stay covered by host receipt"
    );

    // 2) Guest Ctrl+Drag copies O12 to O13 -> converges on Host, still covered.
    guest.sel = (11, 14);
    guest.sel_end = (11, 14);
    guest.copy_selection_by(1, 0);
    until(&mut host, &mut guest, |h, g| {
        dv::find(&h.wb.sheet(0).dv, 12, 14).is_some_and(|d| d.same_rule(&rule))
            && h.wb.sheet(0).dv == g.wb.sheet(0).dv
    });
    assert!(guest.host_receipt_covers_workbook());

    // 3) Guest Clear All on O13 removes DV -> converges on Host, still covered.
    guest.sel = (12, 14);
    guest.sel_end = (12, 14);
    guest.clear_all();
    until(&mut host, &mut guest, |h, g| {
        dv::find(&h.wb.sheet(0).dv, 12, 14).is_none()
            && dv::find(&h.wb.sheet(0).dv, 11, 14).is_some_and(|d| d.same_rule(&rule))
            && h.wb.sheet(0).dv == g.wb.sheet(0).dv
    });
    assert!(guest.host_receipt_covers_workbook());

    // 4) Unsynced local DV mutation must NOT be covered by host receipt.
    guest.wb.sheet_mut(0).dv[0].prompt_msg.push_str("local");
    assert!(
        !guest.host_receipt_covers_workbook(),
        "unsynced local DV mutation must invalidate host receipt coverage"
    );
    guest.wb.sheet_mut(0).dv = host.wb.sheet(0).dv.clone();
    assert!(guest.host_receipt_covers_workbook());

    // 5) Delegated save from Guest asks Host to save and clears Guest dirty + dv_dirty on receipt.
    assert!(guest.wb.dirty);
    guest.save(false);
    assert!(
        guest.doc.collab.delegated_save_pending.is_some(),
        "delegated save should be pending, status={}",
        guest.status
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while host.wb.dirty
        || guest.wb.dirty
        || guest.wb.sheet(0).dv_dirty
        || guest.doc.collab.delegated_save_pending.is_some()
    {
        host.poll_net();
        host.poll_save();
        guest.poll_net();
        assert!(
            Instant::now() < deadline,
            "delegated save did not complete: host_dirty={} guest_dirty={} dv_dirty={} pending={} status={}",
            host.wb.dirty,
            guest.wb.dirty,
            guest.wb.sheet(0).dv_dirty,
            guest.doc.collab.delegated_save_pending.is_some(),
            guest.status
        );
        std::thread::yield_now();
    }
    assert_eq!(guest.status, "原文件已同步保存");
    let saved = sheetcore::xlsx::load(host.wb.path.as_deref().unwrap()).unwrap();
    assert_eq!(saved.sheet(0).dv, host.wb.sheet(0).dv);

    // 6) Late joiner adopting overlay with DV also records synced_validations.
    let mut late = late_join(&env, &guest, |_| {});
    until(&mut host, &mut late, |h, l| {
        l.doc.collab.joined_doc && !l.doc.collab.in_snapshot && l.wb.sheet(0).dv == h.wb.sheet(0).dv
    });
    assert!(late.validations_synced(late.wb.sheet(0)));
    host.sel = (5, 0);
    host.sel_end = host.sel;
    host.begin_edit(Some("99".into()));
    assert!(host.commit_edit(None), "{}", host.status);
    until(&mut host, &mut late, |_, l| {
        l.wb.sheet(0).value(5, 0) == sheetcore::Value::Number(99.0)
    });
    assert!(late.wb.dirty);
    assert!(
        late.host_receipt_covers_workbook(),
        "late joiner with overlay-applied DV must remain covered by host receipt after shared edits"
    );
}

#[test]
fn room_clear_all_whole_column_with_col_style_and_dv_converges_and_undoes() {
    use sheetcore::{
        Cell, Value,
        dv::{self, DataValidation, DvKind},
    };
    let env = crate::test_env::TestEnv::new("room-clear-all-col-style-dv");
    let baseline = |wb: &mut sheetcore::Workbook| {
        let _bold = wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        let col_sid = wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some([255, 242, 204]),
            ..Default::default()
        });
        let sh = wb.sheet_mut(0);
        sh.col_styles.insert(14, col_sid);
        sh.set(
            4,
            14,
            Cell {
                value: Value::Text("待清除".into()),
                formula: None,
            },
        );
    };
    let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
    assert!(!guest.wb.sheet(0).col_styles_dirty);
    let rule = DataValidation {
        ranges: vec![(0, 14, sheetcore::sync::MAX_ROWS - 1, 14)],
        kind: DvKind::List,
        f1: r#""普通常规,普通常规1""#.into(),
        ..Default::default()
    };
    assert!(
        host.replace_validation_rule((0, 14, sheetcore::sync::MAX_ROWS - 1, 14), Some(rule.clone())),
        "{}",
        host.status
    );
    until(&mut host, &mut guest, |h, g| {
        dv::find(&h.wb.sheet(0).dv, 4, 14).is_some_and(|d| d.same_rule(&rule))
            && h.wb.sheet(0).dv == g.wb.sheet(0).dv
    });

    // Guest clears whole column O:O which has both col_styles and DV -> must not abort ConditionalPastePatch!
    guest.sel = (0, 14);
    guest.sel_end = (sheetcore::sync::MAX_ROWS - 1, 14);
    guest.clear_all();
    until(&mut host, &mut guest, |h, g| {
        dv::find(&h.wb.sheet(0).dv, 4, 14).is_none()
            && dv::find(&h.wb.sheet(0).dv, sheetcore::sync::MAX_ROWS - 1, 14).is_none()
            && h.wb.sheet(0).value(4, 14) == Value::Empty
            && h.wb.sheet(0).style_of(4, 14) == 0
            && h.wb.sheet(0).dv == g.wb.sheet(0).dv
            && g.wb.sheet(0).value(4, 14) == Value::Empty
            && g.wb.sheet(0).style_of(4, 14) == 0
    });
    assert!(guest.host_receipt_covers_workbook());

    // Undo / Redo on Guest converge on both peers.
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        dv::find(&h.wb.sheet(0).dv, 4, 14).is_some_and(|d| d.same_rule(&rule))
            && h.wb.sheet(0).value(4, 14) == Value::Text("待清除".into())
            && h.wb.sheet(0).dv == g.wb.sheet(0).dv
            && g.wb.sheet(0).value(4, 14) == Value::Text("待清除".into())
    });
    assert!(guest.apply_undo(true), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        dv::find(&h.wb.sheet(0).dv, 4, 14).is_none()
            && h.wb.sheet(0).value(4, 14) == Value::Empty
            && h.wb.sheet(0).dv == g.wb.sheet(0).dv
    });
}

#[test]
fn m3c_protocol_rejection_preserves_unsaved_edits_outbox_failover_autoupdate_and_file_compat() {
    use sheetcore::{
        Cell, Value,
        sync::{
            Op, PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_MIN_SUPPORTED, ProtocolNegotiation, ValueWire,
        },
    };
    use std::time::Duration;

    let env = crate::test_env::TestEnv::new("m3c-safe-degrade-and-failover");
    let shared_path = env.path("shared-budget.xlsx");

    // 1. Seed a real Gen 3 host & guest room with saved baseline file.
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("初始科目".into()),
                formula: None,
            },
        );
        wb.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Number(1000.0),
                formula: None,
            },
        );
    });
    sheetcore::xlsx::save_atomic(&shared_path, &host.wb).unwrap();
    guest.wb.path = Some(shared_path.clone());
    guest.doc.collab.auto_share = true;

    // 2. Adjacent generation (N <-> N-1) ProtocolUpgradeNotice shows non-blocking Info notice
    //    with CheckUpdate action without breaking live collaboration.
    {
        let net = guest.net.as_ref().unwrap();
        let neg = ProtocolNegotiation::UpgradeRecommended {
            local_gen: PROTOCOL_GEN_CURRENT,
            peer_gen: PROTOCOL_GEN_MIN_SUPPORTED,
            min_required: PROTOCOL_GEN_MIN_SUPPORTED,
        };
        net.inject_event_for_test(crate::net::NetEvent::ProtocolUpgradeNotice {
            negotiation: neg,
            message: neg
                .upgrade_notice(sheetcore::sync::ProtocolRole::Guest, None)
                .unwrap(),
        });
    }
    tick_ui_frame(&mut guest);
    assert!(guest.net.is_some(), "N <-> N-1 upgrade notice must keep live session active");
    let info_notice = guest
        .doc
        .load
        .notice
        .as_ref()
        .expect("ProtocolUpgradeNotice must show NoticeBanner");
    assert_eq!(info_notice.level, crate::NoticeLevel::Info);
    assert_eq!(info_notice.tag, Some("collab_protocol_upgrade"));
    assert!(
        info_notice
            .actions
            .iter()
            .any(|(_, a)| matches!(a, crate::NoticeAction::CheckUpdate)),
        "upgrade notice must expose NoticeAction::CheckUpdate"
    );

    // 3. Reconnect / Rejoin rejection safe-degrade:
    //    Guest holds unsaved local edit + offline rejoin_outbox + a stale remote peer lock on B2.
    guest.wb.sheet_mut(0).set(
        2,
        0,
        Cell {
            value: Value::Text("本地未保存凭证".into()),
            formula: None,
        },
    );
    guest.wb.dirty = true;
    let offline_op = Op {
        sheet: 0,
        row: 2,
        col: 1,
        value: ValueWire::Number(888.5),
        formula: None,
        ts: 999,
        site: guest.net.as_ref().unwrap().site,
    };
    guest.doc.collab.rejoin_outbox = Some((guest.doc_uid, vec![offline_op.clone()]));
    let _ = guest
        .doc
        .collab
        .locks
        .request(0, 1, 1, 99, "其他同事", 10);
    guest.doc.collab.room_lost = true;

    {
        let net = guest.net.as_ref().unwrap();
        let reason = ProtocolNegotiation::RejectedTooOld {
            local_gen: PROTOCOL_GEN_CURRENT,
            peer_gen: PROTOCOL_GEN_CURRENT + 2,
            min_required: PROTOCOL_GEN_CURRENT + 1,
        }
        .denial_message(sheetcore::sync::ProtocolRole::Guest)
        .unwrap();
        net.inject_event_for_test(crate::net::NetEvent::Denied(reason));
    }
    tick_ui_frame(&mut guest);

    // Must cleanly detach into standalone editing with ZERO data loss and clear upgrade guidance.
    assert!(guest.net.is_none(), "protocol rejection must close incompatible net handle");
    assert!(!guest.doc.collab.room_lost, "stale room_lost flag must clear");
    assert!(!guest.doc.collab.auto_share, "auto_share must pause to avoid 3s reject loop");
    assert!(
        guest.doc.collab.locks.is_empty(),
        "stale remote locks must clear so standalone editing is completely unblocked"
    );
    assert_eq!(
        guest.wb.sheet(0).value(2, 0),
        Value::Text("本地未保存凭证".into()),
        "local unsaved workbook edits MUST be preserved on protocol rejection"
    );
    assert!(guest.wb.dirty, "dirty flag must remain true for unsaved local edits");
    assert_eq!(
        guest
            .doc
            .collab
            .rejoin_outbox
            .as_ref()
            .map(|(_, ops)| ops.len()),
        Some(1),
        "offline rejoin_outbox MUST NOT be discarded on protocol rejection"
    );
    let warn_notice = guest
        .doc
        .load
        .notice
        .as_ref()
        .expect("protocol rejection must display upgrade guidance banner");
    assert_eq!(warn_notice.level, crate::NoticeLevel::Warn);
    assert_eq!(warn_notice.tag, Some("collab_protocol_upgrade"));
    assert!(warn_notice.detail.contains("升级客户端") && warn_notice.detail.contains("保留"));
    assert!(
        warn_notice
            .actions
            .iter()
            .any(|(_, a)| matches!(a, crate::NoticeAction::CheckUpdate)),
        "rejection banner must expose CheckUpdate so intranet auto-update stays unblocked"
    );
    assert!(
        guest
            .dialogs
            .collab_chart_app
            .members_join_error
            .as_deref()
            .is_some_and(sheetcore::sync::is_protocol_upgrade_message)
    );

    // Standalone local editing works immediately — including on the cell previously locked by remote peer!
    guest.sel = (1, 1);
    guest.sel_end = (1, 1);
    guest.begin_edit(Some("单机继续编辑".into()));
    assert!(guest.commit_edit(None), "standalone commit_edit should succeed after rejection");
    assert_eq!(
        guest.wb.sheet(0).value(1, 1),
        Value::Text("单机继续编辑".into()),
        "standalone local edit on previously remote-locked cell must succeed"
    );
    // Auto-update channel remains unblocked after protocol rejection (NoticeAction::CheckUpdate -> check_update opens dialog).
    guest.app.update_ui.installed_ready_version = Some("9.99".into());
    guest.check_update();
    assert!(
        guest.app.update_ui.dialog_open,
        "auto-update channel must remain available after protocol rejection"
    );

    // 4. Host Failover / Election Takeover path:
    //    4a) Disconnected guest seeing an incompatible failover `.lock` card refuses cleanly
    //        at discovery before connecting and keeps local edits + outbox intact.
    let mut failover_guest = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    failover_guest.wb = guest.wb.clone();
    failover_guest.wb.path = Some(shared_path.clone());
    failover_guest.wb.dirty = true;
    failover_guest.doc.collab.room_lost = true;
    failover_guest.doc.collab.auto_share = true;
    failover_guest.doc.collab.rejoin_outbox = Some((failover_guest.doc_uid, vec![offline_op]));
    // Simulate still having a disconnected guest Net handle (room_lost failover scenario).
    let (dummy_host, dummy_port) = crate::net::host_for_test(11, "OldHost", "doc", "pw");
    failover_guest.net = Some(
        crate::net::join(
            12,
            "FailoverGuest".into(),
            "doc".into(),
            &format!("127.0.0.1:{dummy_port}"),
            "pw".into(),
        )
        .unwrap(),
    );
    let incompatible_lock = crate::session_lock::LockInfo {
        legacy_path: false,
        file: "shared-budget.xlsx".into(),
        host: "127.0.0.1:19999".into(),
        hosts: vec!["127.0.0.1:19999".into()],
        user: "OldFailoverHost".into(),
        machine: "PC-OLD".into(),
        pid: 4242,
        beat: crate::session_lock::now_secs(),
        session: "sess-old-gen1".into(),
        started_ms: 1000,
        secret: "sec".into(),
        peer_count: Some(2),
        protocol_gen: Some(1),
        min_protocol_gen: Some(1),
    };
    failover_guest.join_lock(&incompatible_lock);
    assert!(
        failover_guest.net.is_none(),
        "failover join_lock to Gen 1 host must refuse before connecting"
    );
    assert!(!failover_guest.doc.collab.auto_share);
    assert_eq!(
        failover_guest.wb.sheet(0).value(2, 0),
        Value::Text("本地未保存凭证".into()),
        "failover protocol rejection must preserve local edits"
    );
    assert!(
        failover_guest
            .doc
            .collab
            .rejoin_outbox
            .as_ref()
            .is_some_and(|(_, ops)| ops.len() == 1),
        "failover protocol rejection must preserve offline outbox"
    );
    assert!(
        failover_guest
            .doc
            .load
            .notice
            .as_ref()
            .is_some_and(|n| n.detail.contains("升级宿主"))
    );
    dummy_host.shutdown();

    //    4b) Promoted Gen 3 host publishes proto_gen=3 / min_proto_gen=2 in `.lock` and refuses Gen 1 peers.
    let promo_path = env.path("failover-promoted.xlsx");
    sheetcore::xlsx::save_atomic(&promo_path, &guest.wb).unwrap();
    let mut promoter = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    promoter.wb = guest.wb.clone();
    promoter.wb.path = Some(promo_path.clone());
    promoter.doc.collab.room_password = "promo-pw".into();
    promoter.dialogs.collab_chart_app.join_addr = "127.0.0.1:1".into();
    promoter.promote_to_host();
    let promoted_net = promoter
        .net
        .as_ref()
        .expect("promote_to_host must start Gen 3 host");
    assert!(promoted_net.hosting);
    let promo_lock = crate::session_lock::read(&promo_path)
        .expect("promoted host must publish .lock card");
    assert_eq!(promo_lock.protocol_gen, Some(PROTOCOL_GEN_CURRENT));
    assert_eq!(promo_lock.min_protocol_gen, Some(PROTOCOL_GEN_MIN_SUPPORTED));
    // Verify promoted host refuses a Gen 1 peer over real TCP.
    {
        use std::io::{BufRead, BufReader, Write};
        let stream = std::net::TcpStream::connect(("127.0.0.1", promoted_net.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut w = stream.try_clone().unwrap();
        let mut r = BufReader::new(stream);
        let mut ch_line = String::new();
        r.read_line(&mut ch_line).unwrap();
        let sheetcore::sync::Msg::ChallengeSalt {
            nonce,
            salt,
            room_salt,
            protocol_gen,
            min_protocol_gen,
            ..
        } = serde_json::from_str(ch_line.trim()).unwrap()
        else {
            panic!("promoted host must send ChallengeSalt");
        };
        assert_eq!(protocol_gen, PROTOCOL_GEN_CURRENT);
        assert_eq!(min_protocol_gen, PROTOCOL_GEN_MIN_SUPPORTED);
        let rk = sheetcore::wire::RoomKey::derive(
            "promo-pw",
            &sheetcore::wire::b64_decode(&room_salt).unwrap(),
        );
        let mut sess = sheetcore::wire::Session::client_side(
            &rk,
            &sheetcore::wire::b64_decode(&salt).unwrap(),
        );
        let gen1_hello = serde_json::json!({
            "t": "Hello", "site": 55, "name": "OldClient", "doc": promoter.wb.title(),
            "proof": rk.proof(nonce), "auth": "old-55",
            "protocol_gen": 1, "min_protocol_gen": 1, "reorder_tx": false
        });
        let mut sealed = sess.seal(&gen1_hello.to_string());
        sealed.push('\n');
        w.write_all(sealed.as_bytes()).unwrap();
        w.flush().unwrap();
        let mut resp_line = String::new();
        r.read_line(&mut resp_line).unwrap();
        let plain = sess.open(resp_line.trim()).unwrap();
        let resp: sheetcore::sync::Msg = serde_json::from_str(&plain).unwrap();
        assert!(
            matches!(resp, sheetcore::sync::Msg::Denied { ref reason } if reason.contains("升级客户端")),
            "promoted host must reject Gen 1 peer, got {resp:?}"
        );
    }
    promoter.leave_session();

    // 5. Persistent user file formats (XLSX + BIFF8 XLS + AutoRecover snapshot) remain 100% compatible.
    let xlsx_out = env.path("standalone-after-reject.xlsx");
    sheetcore::xlsx::save_atomic(&xlsx_out, &guest.wb).unwrap();
    let reloaded_xlsx = sheetcore::xlsx::load(&xlsx_out).unwrap();
    assert_eq!(
        reloaded_xlsx.sheet(0).value(2, 0),
        Value::Text("本地未保存凭证".into())
    );
    assert_eq!(
        reloaded_xlsx.sheet(0).value(1, 1),
        Value::Text("单机继续编辑".into())
    );

    let xls_out = env.path("standalone-after-reject.xls");
    sheetcore::xlsx::save_atomic(&xls_out, &guest.wb).unwrap();
    let reloaded_xls = sheetcore::xlsx::load(&xls_out).unwrap();
    assert_eq!(
        reloaded_xls.sheet(0).value(2, 0),
        Value::Text("本地未保存凭证".into())
    );
    assert_eq!(
        reloaded_xls.sheet(0).value(1, 1),
        Value::Text("单机继续编辑".into())
    );

    let rec_entry = crate::recovery::RecoveryEntry {
        token: crate::recovery::make_token(std::process::id(), guest.doc_uid),
        title: guest.wb.title(),
        original_path: Some(shared_path.display().to_string()),
        saved_unix_secs: crate::session_lock::now_secs(),
        pid: std::process::id(),
        doc_uid: guest.doc_uid,
        backup_draft_id: None,
        ext: "xlsx".into(),
    };
    crate::recovery::write_recovery_snapshot(&rec_entry, &guest.wb).unwrap();
    let reloaded_rec = sheetcore::xlsx::load(&rec_entry.snapshot_path()).unwrap();
    assert_eq!(
        reloaded_rec.sheet(0).value(2, 0),
        Value::Text("本地未保存凭证".into())
    );
    assert_eq!(
        reloaded_rec.sheet(0).value(1, 1),
        Value::Text("单机继续编辑".into())
    );

    host.leave_session();
}

#[cfg(test)]
fn poll_peers_until(
    peers: &mut [&mut SheetApp],
    timeout_ms: u64,
    what: &str,
    mut cond: impl FnMut(&[&mut SheetApp]) -> bool,
) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    loop {
        for p in peers.iter_mut() {
            p.poll_net();
            p.poll_save();
        }
        if cond(peers) {
            return;
        }
        if std::time::Instant::now() >= deadline {
            let states: Vec<String> = peers
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let names: Vec<String> = p
                        .wb
                        .sheets
                        .iter()
                        .map(|s| format!("{}({})", s.name, if s.is_hidden() { "H" } else { "V" }))
                        .collect();
                    format!(
                        "peer[{i}]: idx={} sheets={names:?} status={:?} lost={} joined={} snap={}",
                        p.sheet_idx,
                        p.status,
                        p.doc.collab.room_lost,
                        p.doc.collab.joined_doc,
                        p.doc.collab.in_snapshot
                    )
                })
                .collect();
            panic!("timed out waiting for {what}: {}", states.join(" | "));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(test)]
fn join_extra_peer(
    env: &crate::test_env::TestEnv,
    addr: &str,
    site: u32,
    name: &str,
    baseline: Option<&sheetcore::Workbook>,
    shared_path: Option<&std::path::Path>,
) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    if let Some(wb) = baseline {
        app.wb = wb.clone();
    }
    if let Some(path) = shared_path {
        app.wb.path = Some(path.to_path_buf());
        app.doc.collab.shared_client_source = Some((app.doc_uid, path.to_path_buf()));
    } else if baseline.is_some() {
        app.wb.path = Some(env.path(&format!("peer-{site}.xlsx")));
    } else {
        app.wb.path = None;
    }
    app.net = Some(crate::net::join(site, name.into(), "doc".into(), addr, "sort".into()).unwrap());
    app.doc.collab.peer = Some(sheetcore::sync::Peer::new(site));
    app.undo.set_site(site);
    app
}

#[cfg(test)]
fn sheet_summary(app: &SheetApp) -> Vec<(String, bool)> {
    app.wb
        .sheets
        .iter()
        .map(|s| (s.name.clone(), s.is_hidden()))
        .collect()
}

#[test]
fn collab_sheet_tab_full_permissions_all_ops_converge_across_five_roles_and_delegated_save() {
    use sheetcore::{Cell, Sheet, Value};

    let env = crate::test_env::TestEnv::new("collab-sheet-tab-full-perms");
    let shared_path = env.path("shared-multi-sheet.xlsx");

    let seed_book = |wb: &mut sheetcore::Workbook| {
        wb.sheets[0].name = "Alpha".into();
        wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Number(10.0),
                formula: None,
            },
        );
        let mut beta = Sheet::new("Beta");
        beta.set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=Alpha!B1*2".into()),
            },
        );
        wb.sheets.push(beta);
        let mut gamma = Sheet::new("Gamma");
        gamma.set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=SUM(Alpha:Gamma!B1)".into()),
            },
        );
        wb.sheets.push(gamma);
        sheetcore::formula::recalc_all(wb);
    };

    let (mut host, mut guest1) = sort_apps_with_baseline(&env, seed_book);
    sheetcore::xlsx::save_atomic(&shared_path, &host.wb).unwrap();
    host.wb.path = Some(shared_path.clone());
    host.wb.dirty = false;
    let baseline_copy = sheetcore::xlsx::load(&shared_path).unwrap();
    guest1.wb.path = Some(shared_path.clone());
    guest1.doc.collab.shared_client_source = Some((guest1.doc_uid, shared_path.clone()));
    guest1.wb.dirty = false;
    guest1.doc.collab.shared_cell_generation = Some((guest1.doc_uid, guest1.doc_gen));

    let addr = guest1.net.as_ref().unwrap().addr.clone();
    let mut guest2 = join_extra_peer(
        &env,
        &addr,
        3,
        "Guest2",
        Some(&baseline_copy),
        Some(&shared_path),
    );
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        8000,
        "guest2 joins room",
        |p| p[2].doc.collab.joined_doc && !p[2].doc.collab.in_snapshot,
    );

    // 1. Both Host and Guest have equal full sheet-tab UI permissions, and all 6 menu items
    //    must be explicitly present and enabled!
    assert_eq!(host.sheet_structure_unavailable_reason(), None);
    assert_eq!(guest1.sheet_structure_unavailable_reason(), None);
    let guest_tab_menu = guest1.tab_ctx_menu_rows(0);
    let guest_sheet_ops: Vec<_> = guest_tab_menu
        .iter()
        .filter(|r| {
            matches!(
                r.act,
                Some(
                    crate::ctx_menu_ops::CtxAct::InsertSheet
                        | crate::ctx_menu_ops::CtxAct::RenameSheet
                        | crate::ctx_menu_ops::CtxAct::DeleteSheet
                        | crate::ctx_menu_ops::CtxAct::CopySheet
                        | crate::ctx_menu_ops::CtxAct::MoveSheet
                        | crate::ctx_menu_ops::CtxAct::HideSheet
                )
            )
        })
        .collect();
    assert_eq!(
        guest_sheet_ops.len(),
        6,
        "guest sheet-tab context menu must contain all 6 expected actions, got {}",
        guest_sheet_ops.len()
    );
    assert!(
        guest_sheet_ops
            .iter()
            .any(|r| matches!(r.act, Some(crate::ctx_menu_ops::CtxAct::InsertSheet)) && r.enabled),
        "InsertSheet must be present and enabled on guest"
    );
    assert!(
        guest_sheet_ops
            .iter()
            .any(|r| matches!(r.act, Some(crate::ctx_menu_ops::CtxAct::RenameSheet)) && r.enabled),
        "RenameSheet must be present and enabled on guest"
    );
    assert!(
        guest_sheet_ops
            .iter()
            .any(|r| matches!(r.act, Some(crate::ctx_menu_ops::CtxAct::DeleteSheet)) && r.enabled),
        "DeleteSheet must be present and enabled on guest"
    );
    assert!(
        guest_sheet_ops
            .iter()
            .any(|r| matches!(r.act, Some(crate::ctx_menu_ops::CtxAct::CopySheet)) && r.enabled),
        "CopySheet must be present and enabled on guest"
    );
    assert!(
        guest_sheet_ops
            .iter()
            .any(|r| matches!(r.act, Some(crate::ctx_menu_ops::CtxAct::MoveSheet)) && r.enabled),
        "MoveSheet must be present and enabled on guest"
    );
    assert!(
        guest_sheet_ops
            .iter()
            .any(|r| matches!(r.act, Some(crate::ctx_menu_ops::CtxAct::HideSheet)) && r.enabled),
        "HideSheet must be present and enabled on guest"
    );

    // 2. Guest1 adds a sheet
    guest1.add_sheet();
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        8000,
        "guest add_sheet converges",
        |p| {
            p.iter().all(|a| {
                sheet_summary(a)
                    == vec![
                        ("Alpha".into(), false),
                        ("Beta".into(), false),
                        ("Gamma".into(), false),
                        ("Sheet4".into(), false),
                    ]
            })
        },
    );
    assert_eq!(guest1.sheet_idx, 3, "initiator should focus newly added sheet");

    // 3. Guest1 renames Alpha -> Sales 2026 (cross-sheet formula rewrite + recalc!)
    assert!(guest1.set_sheet_name(0, "Sales 2026"));
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        8000,
        "guest rename converges with formula rewrite",
        |p| {
            p.iter().all(|a| {
                a.wb.sheets[0].name == "Sales 2026"
                    && a.wb.sheets[1]
                        .get(0, 0)
                        .and_then(|c| c.formula.as_deref().map(str::to_string))
                        .as_deref()
                        == Some("='Sales 2026'!B1*2")
                    && a.wb.sheets[1].value(0, 0) == Value::Number(20.0)
            })
        },
    );

    // 4. Guest1 moves Gamma (idx 2) before Beta (target 1)
    assert!(guest1.move_sheet_to(2, 1));
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        8000,
        "guest move_sheet_to converges",
        |p| {
            p.iter().all(|a| {
                sheet_summary(a)
                    == vec![
                        ("Sales 2026".into(), false),
                        ("Gamma".into(), false),
                        ("Beta".into(), false),
                        ("Sheet4".into(), false),
                    ]
            })
        },
    );

    // 5. Guest1 duplicates Sales 2026 (idx 0 -> idx 1) preserving cell value
    guest1.duplicate_sheet(0);
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        8000,
        "guest duplicate_sheet converges",
        |p| {
            p.iter().all(|a| {
                a.wb.sheets.len() == 5
                    && a.wb.sheets[1].name == "Sales 2026 (2)"
                    && a.wb.sheets[1].value(0, 1) == Value::Number(10.0)
            })
        },
    );

    // 6. Guest1 hides Sheet4 (idx 4) then unhides it
    guest1.switch_sheet_view(4);
    guest1.hide_current_sheet();
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        8000,
        "guest hide_current_sheet converges",
        |p| p.iter().all(|a| a.wb.sheets[4].is_hidden()),
    );
    assert!(guest1.unhide_sheet(4));
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        8000,
        "guest unhide_sheet converges",
        |p| p.iter().all(|a| !a.wb.sheets[4].is_hidden()),
    );

    // 7. Guest1 deletes the duplicate sheet (idx 1)
    guest1.delete_sheet_immediate(1);
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        8000,
        "guest delete_sheet converges",
        |p| {
            p.iter().all(|a| {
                sheet_summary(a)
                    == vec![
                        ("Sales 2026".into(), false),
                        ("Gamma".into(), false),
                        ("Beta".into(), false),
                        ("Sheet4".into(), false),
                    ]
            })
        },
    );

    // 8. Reconnected peer: disconnect guest2, host adds & hides a sheet, guest2 reconnects and converges
    guest2.net.as_ref().unwrap().disconnect_socket_for_test();
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        6000,
        "guest2 enters room_lost",
        |p| p[2].doc.collab.room_lost,
    );
    host.add_sheet();
    poll_peers_until(
        &mut [&mut host, &mut guest1],
        8000,
        "host add_sheet converges to guest1",
        |p| p.iter().all(|a| a.wb.sheets.len() == 5),
    );
    assert!(host.set_sheet_name(4, "HostAdded"));
    poll_peers_until(
        &mut [&mut host, &mut guest1],
        8000,
        "host rename converges to guest1",
        |p| p.iter().all(|a| a.wb.sheets[4].name == "HostAdded"),
    );
    guest1.switch_sheet_view(3);
    guest1.hide_current_sheet();
    poll_peers_until(
        &mut [&mut host, &mut guest1],
        8000,
        "guest1 hide Sheet4 while guest2 offline",
        |p| p.iter().all(|a| a.wb.sheets[3].is_hidden()),
    );
    // Reconnect guest2 and wait for convergence
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        10000,
        "reconnected guest2 converges to full sheet topology and visibility",
        |p| {
            !p[2].doc.collab.room_lost
                && p[2].doc.collab.joined_doc
                && !p[2].doc.collab.in_snapshot
                && sheet_summary(p[2]) == sheet_summary(p[0])
                && p[2].wb.sheets[2].value(0, 0) == Value::Number(20.0)
        },
    );

    // 9. Late joiners (both genuinely pathless blank-invite takeover and shared-file baseline)
    //    converge identically!
    let mut late_blank = join_extra_peer(&env, &addr, 4, "LateBlank", None, None);
    assert!(
        late_blank.wb.path.is_none(),
        "LateBlank must stay pathless (path == None) before join to exercise blank takeover"
    );
    let mut late_shared = join_extra_peer(
        &env,
        &addr,
        5,
        "LateShared",
        Some(&baseline_copy),
        Some(&shared_path),
    );
    poll_peers_until(
        &mut [
            &mut host,
            &mut guest1,
            &mut guest2,
            &mut late_blank,
            &mut late_shared,
        ],
        10000,
        "both late joiners converge identically",
        |p| {
            let expected = sheet_summary(p[0]);
            p[3].doc.collab.joined_doc
                && !p[3].doc.collab.in_snapshot
                && p[4].doc.collab.joined_doc
                && !p[4].doc.collab.in_snapshot
                && sheet_summary(p[3]) == expected
                && sheet_summary(p[4]) == expected
                && p[3].wb.sheets[1].value(0, 0) == Value::Number(10.0)
                && p[4].wb.sheets[1].value(0, 0) == Value::Number(10.0)
                && p[3].wb.sheets[2].value(0, 0) == Value::Number(20.0)
                && p[4].wb.sheets[2].value(0, 0) == Value::Number(20.0)
        },
    );
    assert!(
        late_blank.wb.path.is_none(),
        "LateBlank must remain pathless after blank takeover"
    );
    let expected_gamma_3d = host.wb.sheets[1].formula_of(0, 0).map(str::to_owned);
    assert!(
        expected_gamma_3d
            .as_deref()
            .is_some_and(|f| f == "=SUM('Sales 2026:Gamma'!B1)"),
        "expected rewritten 3D formula on Gamma!A1, got {expected_gamma_3d:?}"
    );
    for (label, peer) in [
        ("host", &host),
        ("guest1", &guest1),
        ("guest2", &guest2),
        ("late_blank", &late_blank),
        ("late_shared", &late_shared),
    ] {
        assert_eq!(
            peer.wb.sheets[1].formula_of(0, 0),
            expected_gamma_3d.as_deref(),
            "{label}: Gamma 3D formula mismatch"
        );
        assert_eq!(
            peer.wb.sheets[1].value(0, 0),
            Value::Number(10.0),
            "{label}: Gamma 3D value mismatch"
        );
        assert_eq!(
            peer.wb.sheets[2].formula_of(0, 0),
            Some("='Sales 2026'!B1*2"),
            "{label}: Beta cross-sheet formula mismatch"
        );
        assert_eq!(
            peer.wb.sheets[2].value(0, 0),
            Value::Number(20.0),
            "{label}: Beta cross-sheet value mismatch"
        );
    }

    // 10. Real delegated save initiated from guest1 -> wait for host save + guest1 receipt ->
    //     reopen the saved disk workbook and assert sheet order, hidden states, and 3D formulas!
    assert!(
        guest1.wb.dirty,
        "guest1 must be dirty before delegated save"
    );
    assert!(
        guest1.host_receipt_covers_workbook(),
        "guest1 delegated save coverage must stay true after collaborative sheet-tab mutations"
    );
    guest1.save(false);
    assert!(
        guest1.doc.collab.delegated_save_pending.is_some(),
        "guest1.save(false) must initiate a real delegated save request, status={}",
        guest1.status
    );
    poll_peers_until(
        &mut [
            &mut host,
            &mut guest1,
            &mut guest2,
            &mut late_blank,
            &mut late_shared,
        ],
        10000,
        "guest1 delegated save completes on host and returns receipt to requester",
        |p| {
            !p[0].wb.dirty
                && p[0].tasks.saving.is_none()
                && !p[1].wb.dirty
                && p[1].doc.collab.delegated_save_pending.is_none()
        },
    );
    assert_eq!(guest1.status, "原文件已同步保存");

    let mut reopened = sheetcore::xlsx::load(&shared_path).unwrap();
    sheetcore::formula::recalc_all(&mut reopened);
    let reopened_summary: Vec<(String, bool)> = reopened
        .sheets
        .iter()
        .map(|s| (s.name.clone(), s.is_hidden()))
        .collect();
    assert_eq!(reopened_summary, sheet_summary(&host));
    assert_eq!(
        reopened.sheets[1].formula_of(0, 0),
        expected_gamma_3d.as_deref(),
        "reopened file must preserve rewritten 3D SUM formula on Gamma"
    );
    assert_eq!(reopened.sheets[1].value(0, 0), Value::Number(10.0));
    assert_eq!(
        reopened.sheets[2].formula_of(0, 0),
        Some("='Sales 2026'!B1*2")
    );
    assert_eq!(reopened.sheets[2].value(0, 0), Value::Number(20.0));

    late_shared.leave_session();
    late_blank.leave_session();
    guest2.leave_session();
    guest1.leave_session();
    host.leave_session();
}

#[test]
fn collab_sheet_tab_delete_lock_conflict_lock_structure_and_last_visible_are_atomic_noops() {
    use sheetcore::{Cell, Sheet, Value};

    let env = crate::test_env::TestEnv::new("collab-sheet-tab-guards");
    let (mut host, mut guest1) = sort_apps_with_baseline(&env, |wb| {
        wb.sheets[0].name = "Alpha".into();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(5.0),
                formula: None,
            },
        );
        wb.sheets.push(Sheet::new("Beta"));
    });
    let addr = guest1.net.as_ref().unwrap().addr.clone();
    let mut guest2 = join_extra_peer(&env, &addr, 3, "Guest2", Some(&host.wb), None);
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        8000,
        "guest2 joins",
        |p| p[2].doc.collab.joined_doc && !p[2].doc.collab.in_snapshot,
    );

    // 1. Guest2 holds an active edit lease on Beta!A1
    guest2.switch_sheet_view(1);
    guest2.sel = (0, 0);
    guest2.sel_end = (0, 0);
    guest2.begin_edit(Some("editing-beta".into()));
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        6000,
        "guest2 acquires lease on Beta!A1",
        |p| p[2].doc.collab.my_lock == Some((1, 0, 0)),
    );

    // Guest1 tries to delete Beta -> must be rejected cleanly with zero mutation!
    let host_gen_before = host.doc_gen;
    guest1.delete_sheet_immediate(1);
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        6000,
        "guest1 delete rejected due to Beta edit lease",
        |p| p[1].status.contains("正在编辑") && !p[1].net.as_ref().unwrap().pending_structure(),
    );
    assert_eq!(host.wb.sheets.len(), 2);
    assert_eq!(guest1.wb.sheets.len(), 2);
    assert_eq!(guest2.wb.sheets.len(), 2);
    assert_eq!(host.doc_gen, host_gen_before);
    assert!(guest2.editing.is_some());

    // Guest2 commits edit -> releases lease -> now Guest1 can delete Beta!
    assert!(guest2.commit_edit(None));
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        6000,
        "guest2 releases Beta lease",
        |p| {
            p[2].doc.collab.my_lock.is_none()
                && p[0].doc.collab.locks.is_empty()
                && p[1].doc.collab.locks.is_empty()
        },
    );
    guest1.delete_sheet_immediate(1);
    poll_peers_until(
        &mut [&mut host, &mut guest1, &mut guest2],
        8000,
        "guest1 deletes Beta after lease release",
        |p| p.iter().all(|a| a.wb.sheets.len() == 1 && a.wb.sheets[0].name == "Alpha"),
    );

    // 2. Last remaining sheet cannot be deleted or hidden
    guest1.delete_sheet_immediate(0);
    assert_eq!(guest1.wb.sheets.len(), 1);
    guest1.hide_current_sheet();
    assert!(!guest1.wb.sheets[0].is_hidden());

    // 3. Workbook lock_structure blocks all sheet-tab operations cleanly
    let prot = Some(sheetcore::protection::WorkbookProtection {
        lock_structure: true,
        ..Default::default()
    });
    host.wb.protection = prot.clone();
    guest1.wb.protection = prot;
    assert!(guest1.sheet_structure_unavailable_reason().is_some());
    guest1.add_sheet();
    assert!(!guest1.set_sheet_name(0, "Blocked"));
    assert_eq!(guest1.wb.sheets.len(), 1);
    assert_eq!(guest1.wb.sheets[0].name, "Alpha");

    guest2.leave_session();
    guest1.leave_session();
    host.leave_session();
}

#[test]
fn collab_sheet_tab_undo_redo_and_modified_insert_cas_refusal() {
    use sheetcore::{Cell, Value};

    let env = crate::test_env::TestEnv::new("collab-sheet-tab-undo-cas");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheets[0].name = "Alpha".into();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(12.0),
                formula: None,
            },
        );
    });

    // 1. Add -> Undo -> Redo
    guest.add_sheet();
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest adds Sheet2",
        |p| p.iter().all(|a| a.wb.sheets.len() == 2 && a.wb.sheets[1].name == "Sheet2"),
    );
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest undoes add_sheet",
        |p| p.iter().all(|a| a.wb.sheets.len() == 1),
    );
    assert!(guest.apply_undo(true), "{}", guest.status);
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest redoes add_sheet",
        |p| p.iter().all(|a| a.wb.sheets.len() == 2 && a.wb.sheets[1].name == "Sheet2"),
    );

    // 2. Rename -> Undo -> Redo
    assert!(guest.set_sheet_name(1, "Budget"));
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest renames Sheet2 -> Budget",
        |p| p.iter().all(|a| a.wb.sheets[1].name == "Budget"),
    );
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest undoes rename",
        |p| p.iter().all(|a| a.wb.sheets[1].name == "Sheet2"),
    );
    assert!(guest.apply_undo(true), "{}", guest.status);
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest redoes rename",
        |p| p.iter().all(|a| a.wb.sheets[1].name == "Budget"),
    );

    // 3. Move -> Undo -> Redo
    assert!(guest.move_sheet_to(1, 0));
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest moves Budget to index 0",
        |p| p.iter().all(|a| a.wb.sheets[0].name == "Budget"),
    );
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest undoes move",
        |p| p.iter().all(|a| a.wb.sheets[0].name == "Alpha" && a.wb.sheets[1].name == "Budget"),
    );

    // 4. Hide -> Undo -> Redo
    guest.switch_sheet_view(1);
    guest.hide_current_sheet();
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest hides Budget",
        |p| p.iter().all(|a| a.wb.sheets[1].is_hidden()),
    );
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest undoes hide",
        |p| p.iter().all(|a| !a.wb.sheets[1].is_hidden()),
    );

    // 5. Modified-insert CAS refusal: Guest adds Sheet3, Host writes 777 into Sheet3!A1,
    //    then Guest tries to undo add_sheet -> CAS must refuse and keep Host's 777 intact!
    guest.add_sheet();
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest adds Sheet3",
        |p| p.iter().all(|a| a.wb.sheets.len() == 3 && a.wb.sheets[2].name == "Sheet3"),
    );
    host.switch_sheet_view(2);
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.begin_edit(Some("777".into()));
    assert!(host.commit_edit(None));
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "host writes 777 into Sheet3!A1",
        |p| p.iter().all(|a| a.wb.sheets[2].value(0, 0) == Value::Number(777.0)),
    );
    assert!(
        !guest.apply_undo(false),
        "undoing add_sheet after peer edited the new sheet must be refused by CAS"
    );
    assert_eq!(host.wb.sheets.len(), 3);
    assert_eq!(guest.wb.sheets.len(), 3);
    assert_eq!(host.wb.sheets[2].value(0, 0), Value::Number(777.0));
    assert_eq!(guest.wb.sheets[2].value(0, 0), Value::Number(777.0));

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_insert_sheet_after_middle_tab_preserves_peer_views_undo_cas_and_roundtrip() {
    use sheetcore::{Cell, Sheet, Value};

    let env = crate::test_env::TestEnv::new("collab-insert-sheet-after");
    let ctx = eframe::egui::Context::default();
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheets[0].name = "Alpha".into();
        wb.sheets[0].set(0, 1, Cell { value: Value::Number(10.0), formula: None });
        let mut beta = Sheet::new("Beta");
        beta.set(0, 1, Cell { value: Value::Number(20.0), formula: None });
        wb.sheets.push(beta);
        let mut gamma = Sheet::new("Gamma");
        gamma.set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=SUM(Alpha:Gamma!B1)".into()),
            },
        );
        wb.sheets.push(gamma);
        sheetcore::formula::recalc_all(wb);
    });

    let names = |a: &SheetApp| -> Vec<String> {
        a.wb.sheets.iter().map(|s| s.name.clone()).collect()
    };

    // Host stays on Gamma (idx 2, cell (4, 1)); Guest is on Beta (idx 1) and right-clicks Alpha (idx 0) -> 插入…
    host.switch_sheet_view(2);
    host.sel = (4, 1);
    host.sel_end = (4, 1);
    let host_gamma_id = host.wb.sheets[2].identity;

    guest.switch_sheet_view(1);
    guest.ctx_menu_run(crate::ctx_menu_ops::CtxAct::InsertSheet, 0, &ctx);

    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest middle insert_sheet_after converges to host",
        |p| {
            p.iter()
                .all(|a| names(a) == vec!["Alpha", "Sheet4", "Beta", "Gamma"])
        },
    );
    assert_eq!(guest.sheet_idx, 1, "initiator must focus newly inserted Sheet4 at index 1");
    assert_eq!(host.sheet_idx, 3, "remote host must stay on Gamma shifted to index 3");
    assert_eq!(host.wb.sheets[host.sheet_idx].identity, host_gamma_id);
    assert_eq!(host.sel, (4, 1), "remote host selection must remain intact");
    assert_eq!(host.wb.sheets[3].value(0, 0), Value::Number(30.0));
    assert_eq!(guest.wb.sheets[3].value(0, 0), Value::Number(30.0));

    // Guest Undo removes Sheet4 at index 1 and shifts Host's active Gamma back to index 2.
    assert!(guest.apply_undo(false), "{}", guest.status);
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest undo of middle insert converges",
        |p| p.iter().all(|a| names(a) == vec!["Alpha", "Beta", "Gamma"]),
    );
    assert_eq!(host.sheet_idx, 2);
    assert_eq!(host.wb.sheets[host.sheet_idx].identity, host_gamma_id);

    // Guest Redo re-inserts Sheet4 at index 1 across both peers.
    assert!(guest.apply_undo(true), "{}", guest.status);
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "guest redo of middle insert converges",
        |p| {
            p.iter()
                .all(|a| names(a) == vec!["Alpha", "Sheet4", "Beta", "Gamma"])
        },
    );

    // Host writes 555 into Sheet4!B1 -> Guest undo must be refused by CAS, keeping Host's edit!
    host.switch_sheet_view(1);
    host.sel = (0, 1);
    host.sel_end = (0, 1);
    host.begin_edit(Some("555".into()));
    assert!(host.commit_edit(None));
    poll_peers_until(
        &mut [&mut host, &mut guest],
        8000,
        "host edit on inserted Sheet4 converges",
        |p| p.iter().all(|a| a.wb.sheets[1].value(0, 1) == Value::Number(555.0)),
    );
    assert!(
        !guest.apply_undo(false),
        "undoing middle insert after peer edited Sheet4 must be refused by CAS"
    );
    assert_eq!(names(&host), vec!["Alpha", "Sheet4", "Beta", "Gamma"]);
    assert_eq!(names(&guest), vec!["Alpha", "Sheet4", "Beta", "Gamma"]);
    assert_eq!(host.wb.sheets[1].value(0, 1), Value::Number(555.0));
    assert_eq!(guest.wb.sheets[1].value(0, 1), Value::Number(555.0));
    assert_eq!(host.wb.sheets[3].value(0, 0), Value::Number(585.0));

    // XLSX save & reopen roundtrip preserves topology and 3D formula result.
    let saved = env.path("collab-insert-sheet-after.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &host.wb).unwrap();
    let mut reopened = sheetcore::xlsx::load(&saved).unwrap();
    sheetcore::formula::recalc_all(&mut reopened);
    let reopened_names: Vec<String> = reopened.sheets.iter().map(|s| s.name.clone()).collect();
    assert_eq!(reopened_names, vec!["Alpha", "Sheet4", "Beta", "Gamma"]);
    assert_eq!(reopened.sheets[3].value(0, 0), Value::Number(585.0));

    guest.leave_session();
    host.leave_session();
}

#[test]
fn collab_sheet_tab_gen4_gen3_interop_gates_legacy_peers_and_guides_upgrade() {
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};

    let env = crate::test_env::TestEnv::new("collab-sheet-tab-gen4-gen3");
    let (mut host, mut guest4) = sort_apps_with_baseline(&env, |wb| {
        wb.sheets[0].name = "Alpha".into();
    });
    let port = host.net.as_ref().unwrap().port;

    let handshake_with_gen = move |site: u32, proto_gen: u16, table_filter_sync: bool| {
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut w = stream.try_clone().unwrap();
        let mut r = BufReader::new(stream.try_clone().unwrap());
        let mut ch_line = String::new();
        r.read_line(&mut ch_line).unwrap();
        let ch: serde_json::Value = serde_json::from_str(ch_line.trim()).unwrap();
        let salt = sheetcore::wire::b64_decode(ch["salt"].as_str().unwrap()).unwrap();
        let room_salt = sheetcore::wire::b64_decode(ch["room_salt"].as_str().unwrap()).unwrap();
        let rk = sheetcore::wire::RoomKey::derive("sort", &room_salt);
        let mut sess = sheetcore::wire::Session::client_side(&rk, &salt);
        let hello = json!({
            "t": "Hello", "site": site, "name": format!("Gen{proto_gen}Peer{site}"), "doc": "doc",
            "proof": rk.proof(ch["nonce"].as_u64().unwrap()), "auth": format!("g{proto_gen}-{site}"),
            "protocol_gen": proto_gen,
            "min_protocol_gen": proto_gen - 1,
            "base_hash": "", "reorder_tx": true, "cell_shifts_v2": true, "room_tx": true,
            "full_tx_overlay": true, "conditional_paste": true, "table_image_sync": true,
            "overlay_unicode_labels": true, "pivot_sync": true, "validation_sync": true,
            "table_filter_sync": table_filter_sync, "sort_permutation": true, "palette_styles": true,
            "binary_v3": false, "compact_v3": false
        });
        let mut sealed = sess.seal(&hello.to_string());
        sealed.push('\n');
        w.write_all(sealed.as_bytes()).unwrap();
        w.flush().unwrap();
        let mut resp_line = String::new();
        r.read_line(&mut resp_line).unwrap();
        let resp: serde_json::Value =
            serde_json::from_str(&sess.open(resp_line.trim()).unwrap()).unwrap();
        (stream, sess, resp)
    };

    let spawn_handshake = |site: u32, proto_gen: u16, table_filter_sync: bool| {
        std::thread::spawn(move || handshake_with_gen(site, proto_gen, table_filter_sync))
    };
    let wait_handshake = |host: &mut SheetApp,
                          guest4: &mut SheetApp,
                          jh: std::thread::JoinHandle<(
        std::net::TcpStream,
        sheetcore::wire::Session,
        serde_json::Value,
    )>| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
        while !jh.is_finished() {
            host.poll_net();
            guest4.poll_net();
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for peer handshake"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        jh.join().unwrap()
    };

    // 1. Retired Gen 6 peer is denied immediately at handshake.
    let retired_gen = sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED.saturating_sub(1);
    let jh_retired = spawn_handshake(30, retired_gen, true);
    let (_, _, retired_denial) = wait_handshake(&mut host, &mut guest4, jh_retired);
    assert_eq!(
        retired_denial["t"], "Denied",
        "Gen {retired_gen} peer below min supported window must be denied: {retired_denial}"
    );
    assert!(
        retired_denial["reason"]
            .as_str()
            .unwrap_or("")
            .contains("升级"),
        "expected upgrade guidance for Gen {retired_gen} peer: {retired_denial}"
    );

    // 2. A Gen 7 peer without table_filter_sync keeps SheetTab and CanvasObjects available.
    let jh = spawn_handshake(
        3,
        sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
        false,
    );
    let (limited_stream, _limited_sess, welcome) = wait_handshake(&mut host, &mut guest4, jh);
    assert_eq!(welcome["t"], "Welcome", "limited Gen 7 peer should be admitted: {welcome}");
    poll_peers_until(
        &mut [&mut host, &mut guest4],
        6000,
        "host sees limited Gen 7 peer join and disables sheet-filter sync while keeping sheet-tab and canvas-object tx",
        |p| {
            p[0].net.as_ref().unwrap().supports_sheet_tab_tx()
                && p[0].net.as_ref().unwrap().supports_canvas_object_tx()
                && !p[0].net.as_ref().unwrap().supports_sheet_filter_sync()
        },
    );

    // SheetTab tx still commits while the limited Gen 7 peer is online.
    host.add_sheet();
    poll_peers_until(
        &mut [&mut host, &mut guest4],
        8000,
        "SheetTab add_sheet commits with limited Gen 7 peer online",
        |p| p.iter().all(|a| a.wb.sheets.len() == 2),
    );

    // A guest requesting a SheetFilter while limited Gen 7 peer is online is corrected back by host.
    host.switch_sheet_view(0);
    guest4.switch_sheet_view(0);
    for (r, txt) in [(0, "Cat"), (1, "A"), (2, "B")] {
        let cell = sheetcore::Cell {
            value: sheetcore::Value::Text(txt.into()),
            formula: None,
        };
        host.wb.sheet_mut(0).set(r, 0, cell.clone());
        guest4.wb.sheet_mut(0).set(r, 0, cell);
    }
    guest4.sel = (0, 0);
    guest4.sel_end = (0, 0);
    guest4.start_filter();
    poll_peers_until(
        &mut [&mut host, &mut guest4],
        6000,
        "guest sheet-filter rejected with correction while limited Gen 7 peer is online",
        |p| p[1].wb.sheet(0).filter.is_none() && p[1].status.contains("已恢复主持人"),
    );
    assert!(host.wb.sheet(0).filter.is_none());

    // 3. limited Gen 7 peer leaves -> SheetFilter sync becomes enabled -> host enables AutoFilter cleanly.
    drop(limited_stream);
    poll_peers_until(
        &mut [&mut host, &mut guest4],
        6000,
        "host re-enables sheet-filter sync after limited Gen 7 peer leaves",
        |p| p[0].net.as_ref().unwrap().supports_sheet_filter_sync(),
    );
    host.sel = (0, 0);
    host.sel_end = (0, 0);
    host.start_filter();
    poll_peers_until(
        &mut [&mut host, &mut guest4],
        8000,
        "host sheet-filter commits after limited Gen 7 peer leaves",
        |p| p.iter().all(|a| a.wb.sheet(0).filter.is_some()),
    );

    // 4. A limited Gen 7 peer attempting to rejoin AFTER SheetFilter sync committed is denied with upgrade message.
    let jh2 = spawn_handshake(
        4,
        sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
        false,
    );
    let (_, _, refusal) = wait_handshake(&mut host, &mut guest4, jh2);
    assert_eq!(refusal["t"], "Denied", "expected Denied, got {refusal}");
    let reason = refusal["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("工作表筛选同步") && reason.contains("升级客户端"),
        "unexpected limited Gen 7 rejoin denial reason: {reason}"
    );

    guest4.leave_session();
    host.leave_session();
}

#[test]
fn edge_pinned_rules_pivot_and_uniform_tail_styles_insert_cleanly_offline_and_in_room() {
    use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Dxf};
    use sheetcore::dv::{DataValidation, DvKind};
    use sheetcore::pivot::Agg;
    use sheetcore::pivot_engine::PivotTableModel;
    use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
    use sheetcore::sort_filter::Filter;
    use sheetcore::structural::Structural;
    use sheetcore::style::CellStyle;
    use sheetcore::sync::{MAX_COLS, MAX_ROWS};
    use sheetcore::{Cell, Value};

    let last_r = MAX_ROWS - 1;
    let last_c = MAX_COLS - 1;
    let env = crate::test_env::TestEnv::new("edge-pinned-insert-offline-and-room");

    // 1. Offline: Ctrl+A bold (`col_styles` 0..=16383) + edge-pinned CF/DV + full-width AutoFilter
    //    + whole-col Pivot source (`A:H`) must allow InsertRows & InsertCols + Undo/Redo cleanly!
    {
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.wb.sheets.push(sheetcore::model::Sheet::new("PivotSheet"));
        let sid0 = app.wb.sheet(0).identity;
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Key".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Val".into()), formula: None });
            sh.set(19, 0, Cell { value: Value::Text("Row20".into()), formula: None });
            sh.set(19, 1, Cell { value: Value::Number(100.0), formula: None });
            sh.cf.dxfs.push(Dxf::default());
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(19, 0, last_r, 0)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "0".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            });
            sh.dv.push(DataValidation {
                ranges: vec![(10, 5, last_r, 5)],
                kind: DvKind::Any,
                ..Default::default()
            });
            sh.filter = Some(Filter {
                range: (9, 0, 40, last_c),
                allows: Default::default(),
                criteria: Default::default(),
                date_groups: Default::default(),
                color_filters: Default::default(),
                multi_color_filters: Default::default(),
                top_filters: Default::default(),
                dynamic_filters: Default::default(),
            });
            sh.hidden_rows_user.insert_range(500, last_r);
        }
        let spec = PivotSpec2 {
            source: (0, 0, last_r, 7),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        };
        app.wb.pivots.push(PivotTableModel::new(
            "PT1".into(),
            app.wb.sheet(0).name.clone(),
            Some(sid0),
            1,
            (0, 0),
            spec,
        ));

        // Ctrl+A -> Bold creates col_styles span 0..=16383.
        app.sheet_idx = 0;
        app.sel = (0, 0);
        app.sel_end = (last_r, last_c);
        app.apply_style(|s| s.bold = true);
        assert_eq!(app.wb.sheet(0).col_styles.max_index(), Some(last_c));

        // InsertRows at row 20 (at = 19) must succeed (no Overflow!).
        app.status.clear();
        app.structural(Structural::InsertRows { at: 19, n: 1 });
        assert_eq!(app.wb.sheet(0).value(20, 0), Value::Text("Row20".into()));
        assert_eq!(app.wb.sheet(0).cf.blocks[0].ranges, vec![(20, 0, last_r, 0)]);
        assert_eq!(app.wb.pivots[0].spec.source, (0, 0, last_r, 7));
        assert_eq!(app.wb.sheet(0).hidden_rows_user.intervals(), &[(501, last_r)]);

        // InsertCols at col C (at = 2) must succeed despite Ctrl+A col_styles 0..=16383 & full-width AutoFilter!
        app.status.clear();
        app.structural(Structural::InsertCols { at: 2, n: 1 });
        assert_eq!(app.wb.sheet(0).col_styles.max_index(), Some(last_c));
        assert_eq!(app.wb.sheet(0).filter.as_ref().unwrap().range, (9, 0, 41, last_c));
        assert_eq!(app.wb.pivots[0].spec.source, (0, 0, last_r, 8));

        // Undo both structural edits -> restores exact original CF & Pivot source & AutoFilter.
        assert!(app.apply_undo(false));
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).value(19, 0), Value::Text("Row20".into()));
        assert_eq!(app.wb.sheet(0).cf.blocks[0].ranges, vec![(19, 0, last_r, 0)]);
        assert_eq!(app.wb.pivots[0].spec.source, (0, 0, last_r, 7));
        assert_eq!(app.wb.sheet(0).hidden_rows_user.intervals(), &[(500, last_r)]);
    }

    // 2. Collab room (Host + Guest): guest InsertRows & InsertCols + Undo converge cleanly!
    {
        let baseline = |wb: &mut sheetcore::Workbook| {
            wb.sheets.push(sheetcore::model::Sheet::new("PivotSheet"));
            let sid0 = wb.sheet(0).identity;
            let bold_sid = wb.styles.intern(CellStyle { bold: true, ..Default::default() });
            {
                let sh = wb.sheet_mut(0);
                sh.set(19, 0, Cell { value: Value::Text("Row20".into()), formula: None });
                sh.set(19, 1, Cell { value: Value::Number(42.0), formula: None });
                sh.cf.dxfs.push(Dxf::default());
                sh.cf.blocks.push(CfBlock {
                    ranges: vec![(19, 0, last_r, 0)],
                    rules: vec![CfRule {
                        kind: CfKind::CellIs {
                            op: CfOp::Greater,
                            a: "0".into(),
                            b: String::new(),
                            dxf: 0,
                        },
                        stop: false,
                        priority: 1,
                    }],
                    pivot: false,
                });
                sh.col_styles.set_range(16, last_c, bold_sid);
                sh.hidden_rows_user.insert_range(500, last_r);
            }
            let spec = PivotSpec2 {
                source: (0, 0, last_r, 7),
                rows: vec![AxisField::plain(0)],
                cols: Vec::new(),
                values: vec![ValueField {
                    col: 1,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                filters: Vec::new(),
                layout: PivotLayout::default(),
            };
            wb.pivots.push(PivotTableModel::new(
                "PT1".into(),
                wb.sheet(0).name.clone(),
                Some(sid0),
                1,
                (0, 0),
                spec,
            ));
        };
        let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);

        guest.sheet_idx = 0;
        guest.structural(Structural::InsertRows { at: 19, n: 1 });
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(20, 0) == Value::Text("Row20".into())
                && g.wb.sheet(0).value(20, 0) == Value::Text("Row20".into())
                && !g.net.as_ref().unwrap().pending_structure()
        });
        assert_eq!(host.wb.sheet(0).cf.blocks[0].ranges, vec![(20, 0, last_r, 0)]);
        assert_eq!(guest.wb.sheet(0).cf.blocks[0].ranges, vec![(20, 0, last_r, 0)]);
        assert_eq!(host.wb.pivots[0].spec.source, (0, 0, last_r, 7));
        assert_eq!(guest.wb.pivots[0].spec.source, (0, 0, last_r, 7));

        guest.structural(Structural::InsertCols { at: 2, n: 1 });
        until(&mut host, &mut guest, |h, g| {
            h.wb.pivots[0].spec.source == (0, 0, last_r, 8)
                && g.wb.pivots[0].spec.source == (0, 0, last_r, 8)
                && !g.net.as_ref().unwrap().pending_structure()
        });
        assert_eq!(host.wb.sheet(0).col_styles.max_index(), Some(last_c));
        assert_eq!(guest.wb.sheet(0).col_styles.max_index(), Some(last_c));

        // Guest Undo InsertCols & Undo InsertRows restore exact pre-insert state on both peers.
        assert!(guest.apply_undo(false));
        until(&mut host, &mut guest, |h, g| {
            h.wb.pivots[0].spec.source == (0, 0, last_r, 7)
                && g.wb.pivots[0].spec.source == (0, 0, last_r, 7)
        });
        assert!(guest.apply_undo(false));
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(19, 0) == Value::Text("Row20".into())
                && g.wb.sheet(0).value(19, 0) == Value::Text("Row20".into())
        });
        assert_eq!(host.wb.sheet(0).cf.blocks[0].ranges, vec![(19, 0, last_r, 0)]);
        assert_eq!(guest.wb.sheet(0).cf.blocks[0].ranges, vec![(19, 0, last_r, 0)]);

        guest.leave_session();
        host.leave_session();
    }
}

#[test]
fn in_cell_rich_edit_collab_tcp_sync_preserves_multi_font_runs() {
    use crate::ribbon::ui::CompactRibbonHost;
    use sheetcore::richtext::{resolved_run, runs_text};
    use sheetcore::style::CellStyle;

    let env = crate::test_env::TestEnv::new("in-cell-rich-collab-sync");
    let baseline = |wb: &mut sheetcore::Workbook| {
        wb.sheet_mut(0).set(
            1,
            1,
            sheetcore::Cell {
                value: sheetcore::Value::Text("单价：100元".into()),
                formula: None,
            },
        );
    };
    let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
    let ctx = eframe::egui::Context::default();

    // Guest enters inline edit on B2 (1, 1) and applies two distinct font/size/color/style runs via Ribbon.
    guest.sel = (1, 1);
    guest.sel_end = (1, 1);
    guest.begin_edit(None);
    until(&mut host, &mut guest, |_, g| g.editing.is_some());

    guest.editing.as_mut().unwrap().text_selection = Some((0, 3)); // "单价："
    guest.compact_set_font("黑体".into());
    guest.compact_set_font_size(18.0);
    guest.ribbon_action("Bold", &ctx);
    guest.apply_font_color([220, 38, 38]);

    guest.editing.as_mut().unwrap().text_selection = Some((3, 7)); // "100元"
    guest.compact_set_font("宋体".into());
    guest.compact_set_font_size(9.0);
    guest.ribbon_action("Italic", &ctx);
    guest.apply_font_color([0, 102, 204]);

    assert!(guest.commit_edit(None), "guest rich edit commit failed: {}", guest.status);

    let has_expected_rich = |app: &SheetApp| -> bool {
        let sh = app.wb.sheet(0);
        let st = app.wb.styles.get(sh.style_of(1, 1));
        if st.bold || st.italic || !st.font.is_empty() || (st.size - CellStyle::default_dark().size).abs() > 0.01 {
            return false;
        }
        let Some(runs) = sh.rich.get(&(1, 1)) else {
            return false;
        };
        if runs.len() != 2 || runs_text(runs) != "单价：100元" {
            return false;
        }
        let r0 = resolved_run(&runs[0], st);
        let r1 = resolved_run(&runs[1], st);
        r0.text == "单价："
            && r0.bold
            && !r0.italic
            && r0.font.as_deref() == Some("黑体")
            && r0.size == Some(18.0)
            && r0.color == Some([220, 38, 38])
            && r1.text == "100元"
            && !r1.bold
            && r1.italic
            && r1.font.as_deref() == Some("宋体")
            && r1.size == Some(9.0)
            && r1.color == Some([0, 102, 204])
    };

    until(&mut host, &mut guest, |h, g| {
        has_expected_rich(h) && has_expected_rich(g)
    });

    // Undo on guest reverts both peers back to plain text without rich runs.
    assert!(guest.apply_undo(false), "guest undo failed: {}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        h.wb.sheet(0).rich.get(&(1, 1)).is_none()
            && g.wb.sheet(0).rich.get(&(1, 1)).is_none()
            && h.wb.sheet(0).value(1, 1) == sheetcore::Value::Text("单价：100元".into())
            && g.wb.sheet(0).value(1, 1) == sheetcore::Value::Text("单价：100元".into())
    });

    // Redo on guest restores both runs identically across both peers.
    assert!(guest.apply_undo(true), "guest redo failed: {}", guest.status);
    until(&mut host, &mut guest, |h, g| {
        has_expected_rich(h) && has_expected_rich(g)
    });

    guest.leave_session();
    host.leave_session();
}

#[test]
fn validation_choice_rechecks_a_shift_already_accepted_before_the_lease() {
    use sheetcore::{
        Value, dv::{DataValidation, DvKind, DvOp, DvStyle}, structural::Structural,
    };

    fn wait_for(h: &mut SheetApp, g: &mut SheetApp, done: impl Fn(&SheetApp, &SheetApp) -> bool) {
        let start = std::time::Instant::now();
        while !done(h, g) {
            h.poll_net();
            g.poll_net();
            h.drain_collab_outbox_frame();
            g.drain_collab_outbox_frame();
            assert!(start.elapsed().as_secs() < 10, "H={} G={}", h.status, g.status);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    let env = crate::test_env::TestEnv::new("dv-warning-shift-order");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    env.sc("SC_AUTO_SHARE", "0");
    for case in ["lease-before-shift", "lease-before-row", "shift-before-lease"] {
        let (mut h, mut g) = sort_apps_with_baseline(&env, |wb| {
            wb.sheet_mut(0).dv.push(DataValidation {
                ranges: vec![(0, 0, 0, 0)], kind: DvKind::Whole, op: DvOp::Between,
                f1: "1".into(), f2: "10".into(), error_style: DvStyle::Warning,
                show_error: true, ..Default::default()
            });
        });
        let shift = |a: &mut SheetApp| {
            a.sel = (0, 0);
            a.sel_end = a.sel;
            if case == "lease-before-row" {
                a.structural(Structural::DeleteRows { at: 0, n: 1 });
            } else {
                a.ribbon_action("DeleteCellsUp", &eframe::egui::Context::default());
            }
        };
        let read = |a: &SheetApp| [0, 1].map(|r| a.wb.sheet(0).value(r, 0));
        let before = [Value::Number(2.), Value::Number(1.)];
        let moved = [Value::Number(1.), Value::Empty];
        assert_eq!(read(&h), before);
        assert_eq!(read(&g), before);
        let earlier = case == "shift-before-lease";
        if earlier {
            // The guest's UI must not consume the move until its validation is pending.
            shift(&mut h);
            let start = std::time::Instant::now();
            while read(&h) != moved {
                h.poll_net();
                h.drain_collab_outbox_frame();
                assert!(start.elapsed().as_secs() < 10, "{}", h.status);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            assert_eq!(h.undo.depth(), (1, 0));
            assert_eq!(read(&g), before);
        }
        g.sel = (0, 0);
        g.sel_end = g.sel;
        g.begin_edit(Some("88".into()));
        assert!(!g.commit_edit(None));
        assert_eq!(g.editor.dv_alert.as_ref().unwrap().buf, "88", "{case}");
        assert_eq!(g.undo.depth(), (0, 0));
        if earlier {
            wait_for(&mut h, &mut g, |host, guest| {
                read(host) == moved && read(guest) == moved
                    && !host.net.as_ref().unwrap().pending_structure()
                    && !guest.net.as_ref().unwrap().pending_structure()
            });
            if g.editor.dv_alert.is_some() {
                g.resolve_dv_alert(crate::DvAlertChoice::Primary);
            }
            assert_eq!(read(&g), moved, "{}", g.status);
            assert_eq!(g.undo.depth(), (0, 0));
            assert!(g.doc.collab.outbox.is_empty());
            // The stale text must remain recoverable, without one-shot consent on the new A1.
            assert!(!g.editor.dv_force_once);
            assert!(
                g.editing.as_ref().is_some_and(|e| e.buf == "88")
                    || g.editor.dv_alert.as_ref().is_some_and(|a| a.buf == "88"),
                "stale input lost: {}", g.status
            );
            if g.editor.dv_alert.is_some() {
                g.resolve_dv_alert(crate::DvAlertChoice::Cancel);
            }
            if g.editing.is_some() {
                g.cancel_edit();
            }
            // A later guest write is an ordering witness. Avoid a negative assertion
            // that could pass just because no frame delivered a delayed write yet.
            g.sel = (4, 4);
            g.sel_end = g.sel;
            g.begin_edit(Some("501".into()));
            assert!(g.commit_edit(None), "{}", g.status);
            wait_for(&mut h, &mut g, |host, guest| {
                [host, guest].iter().all(|a| a.wb.sheet(0).value(4, 4) == Value::Number(501.))
            });
            assert_eq!(read(&h), moved);
            assert_eq!(read(&g), moved);
            assert_eq!(g.undo.depth(), (1, 0));
        } else {
            wait_for(&mut h, &mut g, |host, _| {
                host.net.as_ref().unwrap().host_lock_conflict_cells(0, &[(0, 0)])
                    .is_some_and(|entry| entry.0 == 2)
            });
            shift(&mut h);
            assert_eq!(h.undo.depth(), (0, 0), "{case} {}", h.status);
            assert_eq!(read(&h), before);
            assert_eq!(read(&g), before);
            assert_eq!(g.editor.dv_alert.as_ref().unwrap().buf, "88");
            g.resolve_dv_alert(crate::DvAlertChoice::Primary);
            wait_for(&mut h, &mut g, |host, guest| {
                [host, guest].iter().all(|a| read(a) == [Value::Number(88.), Value::Number(1.)])
            });
            assert_eq!(h.undo.depth(), (0, 0));
            assert_eq!(g.undo.depth(), (1, 0));
        }
        g.leave_session();
        h.leave_session();
    }
}

#[test]
fn parked_conflicts_keep_multiline_body_dropped_count_and_dedup_index() {
    use crate::cell_shift::{CancelledDraftValue, CancelledOfflineDraft, DraftArchiveOutcome};
    use crate::net::CoordEpoch;
    let env = crate::test_env::TestEnv::new("input-park-drafts");
    env.sc("SC_AUTO_SHARE", "0");
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.doc.collab.auto_share = false;
    app.app.autosave = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;
    app.app.prefs.local_history = false;
    let uid = app.doc_uid;
    let draft = |display: &str| CancelledOfflineDraft {
        room_id: "demo".into(), coord_epoch: CoordEpoch { struct_rev: 1, shift_seq: 2 },
        sheet: 0, sheet_name: "Sheet1".into(), row: 8, col: 1,
        value: CancelledDraftValue::Value { raw: sheetcore::sync::ValueWire::Text(display.into()), formula: None },
        style_changed: false, merge_rect: None, merge_on: None, reason: "工作表坐标已改变".into(),
    };
    let text = "一\n二\t三";
    assert_eq!(app.push_cancelled_offline_draft(draft(text)), DraftArchiveOutcome::Stored);
    // The existing 10,001-item test covers the cap. Seed only its residual counter here.
    app.doc.collab.cancelled_offline_drafts_dropped = 2;
    let export = app.export_cancelled_offline_drafts_tsv();
    assert!(export.contains("Sheet1\tB9\t一 二 三\t"));
    app.open_in_new_tab(std::path::PathBuf::new());
    assert_ne!(app.doc_uid, uid);
    assert!(app.export_cancelled_offline_drafts_tsv().is_empty());
    assert_eq!(app.push_cancelled_offline_draft(draft("乙")), DraftArchiveOutcome::Stored);
    app.switch_tab(0);
    assert_eq!(app.doc_uid, uid);
    assert_eq!(app.doc.collab.cancelled_offline_drafts_dropped, 2);
    assert_eq!(app.doc.collab.cancelled_offline_drafts[0].value, draft(text).value);
    assert_eq!(app.export_cancelled_offline_drafts_tsv(), export);
    assert_eq!(app.push_cancelled_offline_draft(draft("甲")), DraftArchiveOutcome::Updated);
    assert_eq!(app.doc.collab.cancelled_offline_drafts.len(), 1);
    assert!(app.export_cancelled_offline_drafts_tsv().contains("Sheet1\tB9\t甲\t"));
    app.switch_tab(1);
    assert_eq!(app.doc.collab.cancelled_offline_drafts_dropped, 0);
    assert_eq!(app.doc.collab.cancelled_offline_drafts[0].value, draft("乙").value);
    assert_eq!(app.wb.sheet(0).value(8, 1), sheetcore::Value::Empty);
}

#[test]
fn reconnect_709_keeps_offline_amounts_exact_in_the_actual_guest_clipboard() {
    use crate::test_env::FixtureSheets as _;
    use sheetcore::{Cell, Value};
    let env = crate::test_env::TestEnv::new("draft-709-rejoin");
    let (mut host, mut guest) = sort_apps(&env);
    let inputs = [
        Value::Number(12345678912345.67),
        Value::Number(12345678912345.68),
        Value::Number(1_000_000_000_000_000.0),
        Value::Number(1_000_000_000_000_001.0),
        Value::text("0000321\t中文\n下一行"),
    ];
    guest.net.as_ref().unwrap().disconnect_socket_for_test();
    until(&mut host, &mut guest, |_, g| g.doc.collab.room_lost);
    for (i, v) in inputs.iter().cloned().enumerate() {
        let cell = Cell {
            value: v,
            formula: None,
        };
        let r = 20 + i as u32;
        let _ = guest
            .doc
            .collab
            .peer
            .as_mut()
            .unwrap()
            .local_set(0, r, 4, &cell);
        guest.wb.fixture_sheet_mut(0).set(r, 4, cell);
    }
    host.sel = (1, 0);
    host.sel_end = host.sel;
    host.shift_cells(true, false);
    until(&mut host, &mut guest, |h, g| {
        h.doc.collab.shift_intro.applied_seq > 0
            && g.doc.collab.joined_doc
            && !g.doc.collab.in_snapshot
            && !g.doc.collab.room_lost
            && g.doc.collab.shift_intro.applied_seq > 0
            && g.doc.collab.cancelled_offline_drafts.len() >= 5
    });
    assert_eq!(guest.doc.collab.cancelled_offline_drafts.len(), 5);
    assert!(guest.copy_cancelled_offline_drafts_to_clipboard());
    let tsv = crate::clipboard::read_system_clip().text;
    let rows = SheetApp::parse_clip_text(&tsv, guest.wb.date_system).into_source_text();
    assert_eq!(rows.len(), 6);
    for (i, v) in inputs.iter().enumerate() {
        let r = 20 + i as u32;
        let at = format!("E{}", r + 1);
        for app in [&host, &guest] {
            assert!(app.wb.sheet(0).value(r, 4).is_empty());
        }
        let row = rows[1..]
            .iter()
            .find(|row| row[3].0.value == Value::text(at.as_str()))
            .unwrap();
        assert_eq!(row.len(), 10);
        if let Value::Number(n) = v {
            assert_eq!(row[4].0.value, Value::text(n.to_string()));
        }
        let Value::Text(text) = &row[9].0.value else {
            panic!("missing typed draft")
        };
        let obj: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(obj["edit"], "Value");
        let raw: sheetcore::sync::ValueWire = serde_json::from_value(obj["raw"].clone()).unwrap();
        assert_eq!(Value::from(&raw), *v);
    }
    crate::clipboard::clear_test_clipboard();
}
