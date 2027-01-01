//! Plan large sorts and duplicate removal on a read-only snapshot. Recheck the
//! document and the full selection's permissions before applying one undoable edit.

#[cfg(test)]
mod integrity_tests;
#[cfg(test)]
mod picture_tests;
#[cfg(test)]
pub(crate) use picture_tests::vm05;

use super::SheetApp;
use sheetcore::{Sheet, data_tools, sort_filter};
use std::sync::mpsc::{self, Receiver, TryRecvError};

#[cfg(test)]
fn sort_apps(env: &crate::test_env::TestEnv) -> (Box<SheetApp>, Box<SheetApp>) {
    sort_apps_with_baseline(env, |_| {})
}

#[cfg(test)]
pub(crate) fn sort_apps_with_baseline(
    env: &crate::test_env::TestEnv,
    baseline: impl Fn(&mut sheetcore::Workbook),
) -> (Box<SheetApp>, Box<SheetApp>) {
    use sheetcore::{Cell,Value};
    use sheetcore::sync::{Peer,Cursor};
    let mut host = SheetApp::new_with_context(&eframe::egui::Context::default(),None);
    let mut guest = SheetApp::new_with_context(&eframe::egui::Context::default(),None);
    host.wb.path = Some(env.path("host.xlsx"));
    guest.wb.path = Some(env.path("guest.xlsx"));
    let number = |n| Cell { value: Value::Number(n), formula: None };
    let (net, port) = crate::net::host_for_test(1,"H","doc","sort");
    let mut peer = Peer::new(1);
    for (r,n) in [(0,2.),(1,1.)] {
        host.wb.sheet_mut(0).set(r,0,number(n));
        peer.seed_cell(0,r,0,&number(n));
    }
    let mut fmt = sheetcore::style::CellStyle::default();
    fmt.bold = true;
    let bold = host.wb.styles.intern(fmt);
    host.wb.sheet_mut(0).set_style(0,0,bold);
    baseline(&mut host.wb);
    baseline(&mut guest.wb);
    net.seed_snapshot(&peer,&host.wb,Cursor { site:1, name:"H".into(), color:1, sheet:0, row:0, col:0, end_row: None, end_col: None });
    host.doc.collab.peer = Some(peer);
    host.net = Some(net);
    host.undo.set_site(1);
    guest.net = Some(crate::net::join(2,"G".into(),"doc".into(),&format!("127.0.0.1:{port}"),"sort".into()).unwrap());
    guest.doc.collab.peer = Some(Peer::new(2));
    guest.undo.set_site(2);
    until(&mut host,&mut guest,|_,g| g.doc.collab.joined_doc && !g.doc.collab.in_snapshot && g.wb.sheet(0).value(0,0)==Value::Number(2.));
    (host,guest)
}

#[cfg(test)]
#[track_caller]
pub(crate) fn until(h: &mut SheetApp,g: &mut SheetApp,mut done: impl FnMut(&SheetApp,&SheetApp)-> bool) {
    let start=std::time::Instant::now();
    while !done(h,g) {
        h.poll_net(); g.poll_net();
        assert!(start.elapsed().as_secs()<10, "H={} G={}",h.status,g.status);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

#[test]
fn room_overlay_and_delta_reconnect_preserve_explicit_general_when_axis_style_changes() {
    use crate::test_env::FixtureSheets as _;
    use sheetcore::{Cell, Value, Workbook, cell_shift_patch::CellShiftOverlay};
    let env = crate::test_env::TestEnv::new("axis-general-overlay");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let setup = |w: &mut Workbook, row: bool| {
        let mut st = w.styles.get(0).clone();
        st.format = "0%".into();
        let pct = w.styles.intern(st);
        let sh = w.fixture_sheet_mut(0);
        if row {
            sh.set_row_style(0, pct);
        } else {
            sh.set_col_style(0, pct);
        }
        sh.set_style(0, 0, 0);
    };
    let verify = |w: &Workbook, row: bool| {
        let s = w.sheet(0);
        let (r, c) = if row { (0, 1) } else { (1, 0) };
        assert_eq!(w.styles.get(s.style_of(r, c)).format, "0%");
        let explicit = s.explicit_style_of(0, 0).expect("A1 overrides the default");
        assert!(
            w.styles.get(explicit).format.is_empty()
                || sheetcore::style::is_general_format_code(&w.styles.get(explicit).format)
        );
        assert_eq!(s.value(0, 0), Value::Number(2.));
        assert_eq!(w.display_cell(0, 0, 0), "2");
    };
    for row in [false, true] {
        let mut old = Workbook::new_blank();
        old.fixture_sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(2.),
                formula: None,
            },
        );
        let mut new = old.clone();
        setup(&mut new, row);
        let ov = CellShiftOverlay::capture_for_media_channel(&new);
        for adopt in [true, false] {
            let mut copy = old.clone();
            if adopt {
                ov.apply_to_adopting_sheets(&mut copy);
            } else {
                ov.apply_to(&mut copy);
            }
            verify(&copy, row);
            let mut inherit = new.clone();
            assert_eq!(
                inherit
                    .fixture_sheet_mut(0)
                    .clear_explicit_styles_in_rect(0, 0, 0, 0),
                1
            );
            let back = CellShiftOverlay::capture_for_media_channel(&inherit);
            back.apply_to(&mut copy);
            assert_eq!(copy.sheet(0).explicit_style_of(0, 0), None);
            assert_eq!(copy.display_cell(0, 0, 0), "200%");
            ov.apply_to(&mut copy);
            verify(&copy, row);
        }
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |w| {
            if w.sheet(0).value(0, 0) == Value::Number(2.) {
                setup(w, row);
            }
        });
        verify(&host.wb, row);
        verify(&guest.wb, row);
        host.poll_net();
        guest.poll_net();
        drop((host, guest));
        let (mut h, mut g) =
            sort_apps_with_baseline(&env, |w| w.fixture_sheet_mut(0).set_style(0, 0, 0));
        assert_eq!(g.wb.sheet(0).explicit_style_of(0, 0), None);
        g.net.as_ref().unwrap().disconnect_socket_for_test();
        until(&mut h, &mut g, |_, g| g.doc.collab.room_lost);
        setup(&mut h.wb, row);
        h.sel = (1, 0);
        h.sel_end = h.sel;
        h.begin_edit(Some(if row { "3" } else { "300%" }.into()));
        assert!(h.commit_edit(None), "{}", h.status);
        assert_eq!(h.wb.sheet(0).value(1, 0), Value::Number(3.), "{}", h.status);
        until(&mut h, &mut g, |_, g| {
            g.doc.collab.joined_doc
                && !g.doc.collab.room_lost
                && !g.doc.collab.in_snapshot
                && g.wb.sheet(0).value(1, 0) == Value::Number(3.)
        });
        assert!(g.doc.collab.snapshot_is_delta);
        verify(&h.wb, row);
        verify(&g.wb, row);
        for (host, book) in [(true, &h.wb), (false, &g.wb)] {
            let key = format!("axis450-{row}-{host}");
            let p = env.path(&format!("{key}.xlsx"));
            sheetcore::xlsx::save_atomic(&p, book).unwrap();
            env.retain_xlsx(&key, &p);
            let reopened = sheetcore::xlsx::load(&p).unwrap();
            verify(&reopened, row);
            assert_eq!(reopened.sheet(0).value(1, 0), Value::Number(3.));
        }
    }
}

#[test]
fn plain_room_cut_rejects_new_destination_lease_without_saving_partial_move() {
    use sheetcore::{Cell, Value};
    let env = crate::test_env::TestEnv::new("plain-cut-destination-lease");
    for (height, destination) in [(1, Value::Empty), (1, Value::Number(1.)), (4097, Value::Number(1.))] {
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |book| {
            book.sheet_mut(0).set(1, 1, Cell { value: destination.clone(), formula: None });
        });
        assert_eq!(guest.wb.sheet(0).value(1, 1), destination);
        crate::clear_test_clipboard();
        guest.sel = (1, 0);
        guest.sel_end = (height, 0);
        guest.clip_copy(true, &eframe::egui::Context::default());
        let history = guest.undo.depth();
        let clipboard = guest.clipboard.clip_stamp.clone();
        // The host presses F2 on B2 just before the guest pastes. The guest
        // hasn't yet processed the lease notification during this UI frame.
        host.sel = (1, 1);
        host.sel_end = host.sel;
        host.begin_edit(None);
        host.poll_net();
        assert_eq!(host.doc.collab.my_lock, Some((0, 1, 1)));
        assert!(guest.doc.collab.locks.is_empty());
        guest.sel = (1, 1);
        guest.sel_end = guest.sel;
        guest.clip_paste(false, clipboard);
        assert!(guest.net.as_ref().unwrap().pending_structure());
        assert_eq!(guest.wb.sheet(0).value(1, 0), Value::Number(1.));
        until(&mut host, &mut guest, |_, g| !g.net.as_ref().unwrap().pending_structure());
        assert!(guest.status.contains("其他成员编辑"), "{}", guest.status);
        for app in [&host, &guest] {
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(1.));
            assert_eq!(app.wb.sheet(0).value(1, 1), destination);
        }
        assert_eq!(guest.undo.depth(), history);
        assert!(guest.clipboard.clip.as_ref().is_some_and(|clip| clip.cut));
        let path = env.path("saved.xlsx");
        sheetcore::xlsx::save_atomic(&path, &host.wb).unwrap();
        let saved = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(saved.sheet(0).value(1, 0), Value::Number(1.));
        assert_eq!(saved.sheet(0).value(1, 1), destination);
    }
}

#[test]
fn plain_room_cut_commits_then_undo_and_redo_restore_both_cells() {
    use sheetcore::Value;
    let env = crate::test_env::TestEnv::new("plain-cut-history");
    let (mut host, mut guest) = sort_apps(&env);
    crate::clear_test_clipboard();
    guest.sel = (1, 0);
    guest.sel_end = guest.sel;
    guest.clip_copy(true, &eframe::egui::Context::default());
    let clipboard = guest.clipboard.clip_stamp.clone();
    guest.sel = (1, 1);
    guest.sel_end = guest.sel;
    guest.clip_paste(false, clipboard);
    let matches = |app: &SheetApp, moved| {
        let sh = app.wb.sheet(0);
        let (source, dest) = if moved {
            (Value::Empty, Value::Number(1.))
        } else {
            (Value::Number(1.), Value::Empty)
        };
        sh.value(1, 0) == source && sh.value(1, 1) == dest
    };
    until(&mut host, &mut guest, |h, g| matches(h, true) && matches(g, true));
    assert!(guest.clipboard.clip.is_none());
    assert_eq!(guest.undo.depth().0, 1);
    guest.do_undo(false);
    until(&mut host, &mut guest, |h, g| matches(h, false) && matches(g, false));
    guest.do_undo(true);
    until(&mut host, &mut guest, |h, g| matches(h, true) && matches(g, true));
}

#[test]
fn filtered_cut_syncs_visible_targets_formulas_and_split_merges_with_undo() {
    use sheetcore::{Cell, Value};
    let env = crate::test_env::TestEnv::new("peer-filtered-cut");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        let sh = wb.sheet_mut(0);
        sh.hidden_rows.insert(4);
        sh.set(
            4,
            3,
            Cell {
                value: Value::Number(900.),
                formula: None,
            },
        );
        sh.set(
            4,
            5,
            Cell {
                value: Value::Number(1.),
                formula: Some("=A2".into()),
            },
        );
        sh.merges.push((0, 1, 1, 2));
    });
    crate::clear_test_clipboard();
    guest.sel = (0, 0);
    guest.sel_end = (1, 2);
    guest.clip_copy(true, &eframe::egui::Context::default());
    let stamp = guest.clipboard.clip_stamp.clone();
    guest.sel = (3, 3);
    guest.sel_end = guest.sel;
    guest.clip_paste(false, stamp);
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|a| {
            let sh = a.wb.sheet(0);
            sh.value(3, 3) == Value::Number(2.)
                && sh.value(5, 3) == Value::Number(1.)
                && sh.formula_of(4, 5) == Some("=D6")
                && sh.merges.contains(&(5, 4, 5, 5))
        })
    });
    guest.do_undo(false);
    until(&mut host, &mut guest, |h, g| {
        [h, g].into_iter().all(|a| {
            let sh = a.wb.sheet(0);
            sh.value(0, 0) == Value::Number(2.)
                && sh.value(4, 3) == Value::Number(900.)
                && sh.formula_of(4, 5) == Some("=A2")
                && sh.merges == vec![(0, 1, 1, 2)]
        })
    });
}

#[test]
fn filtered_cut_names_and_charts_converge_on_host_guest_late_join_and_undo() {
    use sheetcore::{
        Cell, Value,
        charts::{Chart, Series},
    };
    let env = crate::test_env::TestEnv::new("filtered-cut-refs-room");
    let baseline = |wb: &mut sheetcore::Workbook| {
        wb.sheets.push(Sheet::new("Summary"));
        wb.names.push(("Amount".into(), None, "Sheet1!$A$2".into()));
        wb.names
            .push(("Band".into(), Some(1), "Sheet1!$A$1:$A$2".into()));
        let sh = wb.sheet_mut(1);
        sh.hidden_rows.insert(1);
        sh.set(
            1,
            2,
            Cell {
                value: Value::Number(900.),
                formula: None,
            },
        );
        sh.charts.push(Chart {
            source_range: "Sheet1!$A$1:$A$2".into(),
            series: vec![Series {
                val_ref: "Sheet1!$A$1:$A$2".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
    };
    let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
    crate::clear_test_clipboard();
    guest.sel = (0, 0);
    guest.sel_end = (1, 0);
    guest.clip_copy(true, &eframe::egui::Context::default());
    let stamp = guest.clipboard.clip_stamp.clone();
    guest.switch_sheet_view(1);
    guest.sel = (0, 2);
    guest.sel_end = guest.sel;
    guest.clip_paste(false, stamp);
    let moved = |app: &SheetApp| {
        let wb = &app.wb;
        let ch = &wb.sheet(1).charts[0];
        wb.sheet(0).value(0, 0) == Value::Empty
            && wb.sheet(1).value(2, 2) == Value::Number(1.)
            && wb
                .names
                .iter()
                .any(|(n, _, f)| n == "Amount" && f == "Summary!$C$3")
            && wb
                .names
                .iter()
                .any(|(n, _, f)| n == "Band" && f == "(Summary!$C$1:$C$1,Summary!$C$3:$C$3)")
            && ch.source_range == "(Summary!$C$1:$C$1,Summary!$C$3:$C$3)"
            && ch.series[0].val_ref == ch.source_range
    };
    until(&mut host, &mut guest, |h, g| moved(h) && moved(g));
    let mut late = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    baseline(&mut late.wb);
    late.wb.path = Some(env.path("late.xlsx"));
    let port = host.net.as_ref().unwrap().addr.rsplit(':').next().unwrap();
    late.net = Some(
        crate::net::join(
            3,
            "L".into(),
            "doc".into(),
            &format!("127.0.0.1:{port}"),
            "sort".into(),
        )
        .unwrap(),
    );
    late.doc.collab.peer = Some(sheetcore::sync::Peer::new(3));
    late.undo.set_site(3);
    until(&mut host, &mut late, |_, l| !l.doc.collab.in_snapshot && moved(l));
    for app in [&host, &guest, &late] {
        let mut chart = app.wb.sheet(1).charts[0].clone();
        sheetcore::charts::refresh_chart_from_sheets(
            &mut chart,
            &app.wb.sheets,
            1,
            None,
            app.wb.date_system,
        );
        assert_eq!(chart.series[0].vals, vec![2., 1.]);
        assert_eq!(app.wb.sheet(1).value(1, 2), Value::Number(900.));
    }
    guest.do_undo(false);
    let restored = |a: &SheetApp| {
        a.wb.sheet(0).value(0, 0) == Value::Number(2.)
            && a.wb
                .names
                .iter()
                .any(|(n, _, f)| n == "Amount" && f == "Sheet1!$A$2")
            && a.wb.sheet(1).charts[0].series[0].val_ref == "Sheet1!$A$1:$A$2"
    };
    until(&mut host, &mut guest, |h, g| restored(h) && restored(g));
    until(&mut host, &mut late, |_, l| restored(l));
    guest.do_undo(true);
    until(&mut host, &mut guest, |h, g| moved(h) && moved(g));
    until(&mut host, &mut late, |_, l| moved(l));
}

#[test]
fn rich_cut_room_uses_a_single_commit_and_undo_for_same_text_runs() {
    use sheetcore::{Cell,Value,richtext::RichRun};
    let env=crate::test_env::TestEnv::new("peer-rich-cut");
    let (mut host,mut guest)=sort_apps_with_baseline(&env,|wb|{
        let sh=wb.sheet_mut(0);
        for (col,bold) in [(3,true),(4,false)] {
            sh.set(0,col,Cell {value:Value::Text("A".into()),formula:None});
            sh.rich.insert((0,col),vec![RichRun {bold,italic:!bold,..RichRun::plain("A")}]);
        }
    });
    crate::clear_test_clipboard();
    guest.sel=(0,3);guest.sel_end=guest.sel;
    guest.clip_copy(true,&eframe::egui::Context::default());
    let stamp=guest.clipboard.clip_stamp.clone();
    guest.sel=(0,4);guest.sel_end=guest.sel;
    guest.clip_paste(false,stamp);
    until(&mut host,&mut guest,|h,g|[h,g].into_iter().all(|a|{
        let sh=a.wb.sheet(0);
        sh.value(0,3)==Value::Empty && sh.rich.get(&(0,3)).is_none()
            && sh.rich.get(&(0,4)).is_some_and(|rs|rs[0].bold)
    }));
    guest.do_undo(false);
    until(&mut host,&mut guest,|h,g|[h,g].into_iter().all(|a|{
        let sh=a.wb.sheet(0);
        sh.rich.get(&(0,3)).is_some_and(|rs|rs[0].bold) &&
        sh.rich.get(&(0,4)).is_some_and(|rs|rs[0].italic)
    }));
}

#[test]
fn merge_same_cells_replaces_peer_merges_and_undo_restores_them() {
    use sheetcore::{Cell, Value};
    let env = crate::test_env::TestEnv::new("merge-same-peers");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheet_mut(0).merges.push((0, 2, 0, 3));
        for row in 0..2 {
            wb.sheet_mut(0).set(row, 2, Cell { value: Value::Number(2.), formula: None });
        }
    });
    guest.sel = (0, 2);
    guest.sel_end = (1, 2);
    // D1 belongs to the old merge and is outside the selected column.
    host.sel = (0, 3);
    host.doc.collab.pending_edit = Some(String::new());
    host.net.as_ref().unwrap().request_lock(0, 0, 3, "H");
    until(&mut host, &mut guest, |h, g| {
        h.doc.collab.my_lock == Some((0, 0, 3)) && g.lock_holder_on(0, 0, 3).is_some()
    });
    let history = guest.undo.depth();
    guest.merge_same_cells();
    assert_eq!(guest.undo.depth(), history);
    assert!(guest.wb.sheet(0).merges.contains(&(0, 2, 0, 3)));
    assert_eq!(guest.wb.sheet(0).value(1, 2), Value::Number(2.));
    host.cancel_edit();
    until(&mut host, &mut guest, |_, g| g.doc.collab.locks.is_empty());
    guest.merge_same_cells();
    let matches = |app: &SheetApp, merged: bool| {
        let sh = app.wb.sheet(0);
        sh.merges.contains(&(0, 2, 1, 2)) == merged && sh.merges.contains(&(0, 2, 0, 3)) != merged
            && sh.value(1, 2) == if merged { Value::Empty } else { Value::Number(2.) }
    };
    until(&mut host, &mut guest, |h, g| matches(h, true) && matches(g, true));
    guest.do_undo(false);
    until(&mut host, &mut guest, |h, g| matches(h, false) && matches(g, false));
    guest.do_undo(true);
    until(&mut host, &mut guest, |h, g| matches(h, true) && matches(g, true));
}

#[test]
fn guest_structural_denial_keeps_coordinates_and_next_sort_converges() {
    use sheetcore::{Value, structural::Structural};
    let env = crate::test_env::TestEnv::new("ordered_structure_denial");
    let (mut host, mut guest) = sort_apps(&env);
    // The authoritative lease has not reached the guest's UI when it requests the insert.
    host.net.as_ref().unwrap().request_lock(0,1,0,"H");
    guest.structural(Structural::InsertRows { at:0,n:1 });
    assert!(guest.net.as_ref().unwrap().pending_structure());
    assert_eq!(guest.wb.sheet(0).value(0,0),Value::Number(2.));
    let start = std::time::Instant::now();
    while guest.net.as_ref().unwrap().pending_structure() {
        guest.poll_net();
        assert!(start.elapsed().as_secs() < 5);
        std::thread::yield_now();
    }
    assert_eq!(guest.undo.depth().0,0);
    assert_eq!(guest.net.as_ref().unwrap().structure_seen(),0);
    host.net.as_ref().unwrap().release_lock(0,1,0);
    until(&mut host,&mut guest,|_,g| g.doc.collab.locks.is_empty());
    guest.sort_region((0,0,1,0),0,true);
    until(&mut host,&mut guest,|h,g| h.wb.sheet(0).value(0,0)==Value::Number(1.)
        && g.net.as_ref().unwrap().pending_sort_ranges().is_empty());
    guest.structural(Structural::InsertRows { at:0,n:1 });
    until(&mut host,&mut guest,|h,g| h.wb.sheet(0).value(1,0)==Value::Number(1.)
        && g.wb.sheet(0).value(1,0)==Value::Number(1.));
    for app in [&host,&guest] {
        assert!(app.net.as_ref().unwrap().coord_epoch().shift_seq > 0);
        assert_eq!(app.wb.sheet(0).value(2,0),Value::Number(2.));
    }
    assert_eq!(guest.undo.depth().0,2);
}

#[test]
fn future_sort_epoch_repairs_the_guest_without_disconnecting() {
    use sheetcore::Value;
    let env = crate::test_env::TestEnv::new("future_sort_epoch");
    let (mut host,mut guest) = sort_apps(&env);
    guest.net.as_ref().unwrap().note_structure(1);
    guest.send_legacy_sort_for_test((0,0,1,0),0,true);
    until(&mut host,&mut guest,|_,g| g.net.as_ref().unwrap().structure_seen()==0
        && g.net.as_ref().unwrap().pending_sort_ranges().is_empty());
    assert_eq!(guest.wb.sheet(0).value(0,0),Value::Number(2.));
    assert_eq!(guest.undo.depth().0,0);
    assert!(!guest.doc.collab.room_lost);
    guest.send_legacy_sort_for_test((0,0,1,0),0,true);
    until(&mut host,&mut guest,|h,g| h.wb.sheet(0).value(0,0)==Value::Number(1.)
        && g.net.as_ref().unwrap().pending_sort_ranges().is_empty());
    assert_eq!(guest.wb.sheet(0).value(1,0),Value::Number(2.));
}

/// The host's window answers whether protection allows the sort, so it has to keep running until
/// the network thread reaches the paused reply.
#[cfg(test)]
fn poll_until_paused(host: &mut SheetApp, paused: &mpsc::Receiver<()>) {
    let start = std::time::Instant::now();
    while paused.recv_timeout(std::time::Duration::from_millis(2)).is_err() {
        host.poll_net();
        assert!(start.elapsed().as_secs() < 10, "H={}", host.status);
    }
}

#[test]
fn rejected_sort_crossing_a_structural_frame_repairs_moved_cells_and_history() {
    use sheetcore::Value;
    for locked in [true,false] {
        let env = crate::test_env::TestEnv::new(if locked {"sort_locked_shift"} else {"sort_fallback_shift"});
        let (mut host,mut guest) = sort_apps(&env);
        let (paused,wait) = mpsc::channel();
        let (release,resume) = mpsc::channel();
        *host.net.as_ref().unwrap().before_sort_reply.lock().unwrap() = Some(Box::new(move || {
            paused.send(()).unwrap(); resume.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        }));
        if locked {
            host.net.as_ref().unwrap().request_lock(0,0,0,"H");
        } else {
            // Force a full-data retry after the host verifies a different source.
            guest.wb.sheet_mut(0).set(0,0,sheetcore::Cell { value: Value::Number(8.),formula: None });
        }
        guest.send_legacy_sort_for_test((0,0,1,0),0,true);
        poll_until_paused(&mut host, &wait);
        let ins = sheetcore::structural::Structural::InsertRows { at: 0, n: 1 };
        sheetcore::structural::apply_structural_wb(&mut host.wb, 0, &ins);
        assert!(host.net.as_ref().unwrap().broadcast_structural(0, &ins).is_ok());
        assert_eq!(host.wb.sheet(0).value(1,0),Value::Number(2.));
        release.send(()).unwrap();
        until(&mut host,&mut guest,|_,g| g.wb.sheet(0).value(2,0)==Value::Number(1.)
            && g.undo.depth().0==0 && g.net.as_ref().unwrap().pending_sort_ranges().is_empty());
        for row in 0..3 {
            assert_eq!(guest.wb.sheet(0).value(row,0),host.wb.sheet(0).value(row,0));
            assert_eq!(guest.wb.styles.get(guest.wb.sheet(0).style_of(row,0)),
                       host.wb.styles.get(host.wb.sheet(0).style_of(row,0)));
        }
    }
}

#[test]
fn disconnected_sort_is_not_replayed_as_cells_but_a_later_ordinary_edit_is() {
    use sheetcore::{Cell,Value};
    let env = crate::test_env::TestEnv::new("sort_disconnect_repair");
    let (mut host,mut guest)=sort_apps(&env);
    let (paused,wait)=mpsc::channel();
    let (release,resume)=mpsc::channel();
    *host.net.as_ref().unwrap().before_sort_reply.lock().unwrap()=Some(Box::new(move || {
        paused.send(()).unwrap(); resume.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    }));
    host.net.as_ref().unwrap().request_lock(0,0,0,"H");
    guest.send_legacy_sort_for_test((0,0,1,0),0,true);
    poll_until_paused(&mut host, &wait);
    guest.net.as_ref().unwrap().disconnect_socket_for_test();
    guest.wb.sheet_mut(0).set(3,0,Cell {value:Value::Number(77.),formula:None});
    guest.broadcast_cells(&[(0,3,0)]);
    release.send(()).unwrap();
    until(&mut host,&mut guest,|h,g| g.undo.depth().0==0 && !g.doc.collab.in_snapshot
        && h.wb.sheet(0).value(3,0)==Value::Number(77.) && g.wb.sheet(0).value(1,0)==Value::Number(1.));
    for app in [&host,&guest] {
        assert_eq!(app.wb.sheet(0).value(0,0),Value::Number(2.));
        assert_eq!(app.wb.sheet(0).value(1,0),Value::Number(1.));
        assert_eq!(app.wb.sheet(0).value(3,0),Value::Number(77.));
    }
}

#[test]
fn sort_ready_and_optimistic_style_follow_host_order_on_the_writing_guest() {
    use sheetcore::Value;
    let env = crate::test_env::TestEnv::new("sort_optimistic_style");
    let (mut host,mut guest) = sort_apps(&env);
    host.send_legacy_sort_for_test((0,0,1,0),0,true);
    let guest_net = guest.net.as_ref().unwrap();
    // Capture the pre-sort model. The worker can finish, but the guest has not
    // yet applied its validated result when the user changes the target format.
    loop {
        let event=guest_net.events.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        if let crate::net::NetEvent::Sort(plan,reply) = event {
            let sh=guest.wb.sheet(0);
            let target=crate::net_sort::SortTarget::capture(guest.doc_uid,&guest.wb,0).unwrap();
            guest_net.check_sort(target,plan,sh.search_snapshot(),guest.wb.styles.clone(),reply);
            break;
        }
    }
    let mut italic=sheetcore::style::CellStyle::default_dark();
    italic.italic=true;
    let id=guest.wb.styles.intern(italic.clone());
    guest.wb.sheet_mut(0).set_style(1,0,id);
    guest.broadcast_cell_styles(&[(0,1,0)]);
    until(&mut host,&mut guest,|h,g| g.wb.sheet(0).value(1,0)==Value::Number(2.)
        && [&h,&g].iter().all(|app| app.wb.styles.get(app.wb.sheet(0).style_of(1,0))==&italic));
}

#[test]
fn issue_23_guest_partial_cell_insert_and_undo_sync_cross_sheet_formula() {
    use sheetcore::{Cell, Value};
    let env = crate::test_env::TestEnv::new("cell-shift-room");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheets.push(Sheet::new("Other"));
        assert!(wb.sources.is_empty());
    });
    host.wb.sheet_mut(1).set(0, 0, Cell {
        value: Value::Empty, formula: Some("=Sheet1!A2+40".into()),
    });
    host.recalc_and_broadcast(&[(1, 0, 0)]);
    let mut style = sheetcore::style::CellStyle::default();
    style.italic = true;
    let id = host.wb.styles.intern(style);
    host.wb.sheet_mut(0).set_style(3, 0, id); // A4 has only a format.
    host.broadcast_cell_styles(&[(0, 3, 0)]);
    let matches = |app: &SheetApp, shifted: bool| {
        let (occupied, empty, reference) = if shifted { (2, 1, "=Sheet1!A3+40") } else { (1, 2, "=Sheet1!A2+40") };
        let source = app.wb.sheet(0);
        let other = app.wb.sheet(1);
        source.value(0, 0) == Value::Number(2.0)
            && source.value(occupied, 0) == Value::Number(1.0)
            && source.value(empty, 0) == Value::Empty
            && app.wb.styles.get(source.style_of(3, 0)).italic != shifted
            && app.wb.styles.get(source.style_of(4, 0)).italic == shifted
            && other.get(0, 0).is_some_and(|cell| cell.formula.as_deref() == Some(reference))
            && other.value(0, 0) == Value::Number(41.0)
    };
    until(&mut host, &mut guest, |h, g| matches(h, false) && matches(g, false));
    let depth = guest.undo.depth();
    guest.sel = (1, 0);
    guest.sel_end = guest.sel;
    guest.shift_cells(true, false);
    until(&mut host, &mut guest, |h, g| matches(h, true) && matches(g, true));
    assert_eq!(guest.undo.depth(), (depth.0 + 1, 0));
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| matches(h, false) && matches(g, false));
    assert!(guest.apply_undo(true), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| matches(h, true) && matches(g, true));

    let number = |v| Cell { value: Value::Number(v), formula: None };
    host.wb.sheet_mut(0).set(2, 0, number(77.0));
    host.recalc_and_broadcast(&[(0, 2, 0)]);
    let conflict = |app: &SheetApp| {
        let other = app.wb.sheet(1);
        app.wb.sheet(0).value(1, 0) == Value::Empty
            && app.wb.sheet(0).value(2, 0) == Value::Number(77.0)
            && other.get(0, 0).unwrap().formula.as_deref() == Some("=Sheet1!A3+40")
            && other.value(0, 0) == Value::Number(117.0)
    };
    until(&mut host, &mut guest, |h, g| conflict(h) && conflict(g));
    let history = guest.undo.depth();
    let revision = guest.wb.sheet(0).coordinate_revision();
    assert!(!guest.apply_undo(false));
    assert!(guest.status.contains("已保留历史记录"), "{}", guest.status);
    assert_eq!(guest.undo.depth(), history);
    assert_eq!(guest.wb.sheet(0).coordinate_revision(), revision);
    // Once a later ordinary message arrives, any preceding partial undo would also be visible.
    guest.wb.sheet_mut(0).set(4, 2, number(9.0));
    guest.broadcast_cells(&[(0, 4, 2)]);
    until(&mut host, &mut guest, |h, _| h.wb.sheet(0).value(4, 2) == Value::Number(9.0));
    assert!(conflict(&host) && conflict(&guest));

    // Restore the expected value under the guest's site, then retry the original history entry.
    guest.wb.sheet_mut(0).set(2, 0, number(1.0));
    guest.recalc_and_broadcast(&[(0, 2, 0)]);
    until(&mut host, &mut guest, |h, g| matches(h, true) && matches(g, true));
    assert!(guest.apply_undo(false), "{}", guest.status);
    until(&mut host, &mut guest, |h, g| matches(h, false) && matches(g, false));
    assert_eq!(guest.undo.depth(), (depth.0, 1));
}

#[cfg(test)]
#[path = "cell_shift_room_tests.rs"]
mod cell_shift_room_tests;

#[test]
fn negotiated_sort_and_guarded_undo_converge_through_both_apps() {
    use sheetcore::{Cell,Value};
    let env = crate::test_env::TestEnv::new("sort_app_roundtrip");
    let (mut host,mut guest) = sort_apps(&env);
    let number = |n| Cell { value: Value::Number(n), formula: None };
    guest.send_legacy_sort_for_test((0,0,1,0),0,true);
    until(&mut host,&mut guest,|h,_| h.wb.sheet(0).value(1,0)==Value::Number(2.));
    assert!(host.wb.styles.get(host.wb.sheet(0).style_of(1,0)).bold);
    assert!(host.doc.audit.rev.iter().any(|e| e.remote && e.label=="远端排序"));
    assert!(guest.apply_undo(false));
    until(&mut host,&mut guest,|h,_| h.wb.sheet(0).value(1,0)==Value::Number(1.));
    assert!(guest.apply_undo(true));
    until(&mut host,&mut guest,|h,_| h.wb.sheet(0).value(1,0)==Value::Number(2.));
    host.wb.sheet_mut(0).set(0,0,number(99.));
    host.broadcast_cells(&[(0,0,0)]);
    until(&mut host,&mut guest,|_,g| g.wb.sheet(0).value(0,0)==Value::Number(99.));
    assert!(!guest.apply_undo(false), "a newer remote cell is skipped");
    until(&mut host,&mut guest,|h,_| h.wb.sheet(0).value(1,0)==Value::Number(1.));
    for app in [&host,&guest] { assert_eq!(app.wb.sheet(0).value(0,0),Value::Number(99.)); }
    // A different local cached result must not be permuted into the host's data.
    guest.wb.sheet_mut(0).set(1,0,number(777.));
    host.send_legacy_sort_for_test((0,0,1,0),0,true);
    until(&mut host,&mut guest,|_,g| g.wb.sheet(0).value(1,0)==Value::Number(99.));
    assert_eq!(guest.wb.sheet(0).value(0,0),Value::Number(1.));
    // The host grants a lease just after the guest's last event poll. Reject
    // the entire next sort; a newer optimistic edit at another cell must survive.
    host.editing = Some(super::EditState::new("1".into()));
    host.editor.edit_sheet = Some(0);
    host.editor.edit_sel = Some((0,0));
    host.net.as_ref().unwrap().request_lock(0,0,0,"H");
    let depth = guest.undo.depth().0;
    guest.send_legacy_sort_for_test((0,0,1,0),0,false);
    assert_eq!(guest.wb.sheet(0).value(0,0),Value::Number(99.));
    guest.wb.sheet_mut(0).set(1,0,number(55.));
    guest.broadcast_cells(&[(0,1,0)]);
    until(&mut host,&mut guest,|h,g| h.wb.sheet(0).value(1,0)==Value::Number(55.)
        && g.wb.sheet(0).value(0,0)==Value::Number(1.));
    assert_eq!(guest.wb.sheet(0).value(1,0),Value::Number(55.));
    assert_eq!(host.wb.sheet(0).value(0,0),Value::Number(1.));
    assert_eq!(guest.undo.depth().0,depth, "a rejected sort leaves no undo action");
}

#[test]
fn leaving_room_preserves_peer_value_when_undoing_and_redoing_my_edit() {
    use sheetcore::{Cell,Value};
    let env = crate::test_env::TestEnv::new("undo_after_leaving_room");
    let (mut host,mut guest) = sort_apps(&env);
    let number = |n| Cell { value: Value::Number(n), formula: None };
    let saved = sheetcore::undo::capture(guest.wb.sheet(0),0,&[(0,0),(1,0)]);
    guest.wb.sheet_mut(0).set(0,0,number(8.));
    guest.wb.sheet_mut(0).set(1,0,number(9.));
    guest.record_deltas("输入", sheetcore::undo::finish(saved,guest.wb.sheet(0)));
    guest.broadcast_cells(&[(0,0,0),(0,1,0)]);
    until(&mut host,&mut guest,|h,_| h.wb.sheet(0).value(1,0)==Value::Number(9.));
    host.wb.sheet_mut(0).set(0,0,number(2.)); // matches the old value of the guest's edit
    host.broadcast_cells(&[(0,0,0)]);
    until(&mut host,&mut guest,|_,g| g.wb.sheet(0).value(0,0)==Value::Number(2.));
    guest.leave_session_at(None);
    assert!(!guest.apply_undo(false));
    assert!(guest.status.contains("1 格"));
    assert_eq!(guest.wb.sheet(0).value(1,0),Value::Number(1.));
    assert!(guest.apply_undo(true));
    assert_eq!(guest.wb.sheet(0).value(1,0),Value::Number(9.));
    assert_eq!(guest.wb.sheet(0).value(0,0),Value::Number(2.));
}

#[test]
fn dense_multi_sort_uses_the_stable_multi_key_permutation_for_undo() {
    use sheetcore::{Cell,Value};
    let _env = crate::test_env::TestEnv::new("sort_compact_multi");
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(),None);
    let sh = app.wb.sheet_mut(0);
    for row in 0..1001 {
        for col in 0..101 {
            let n = match col { 0 => row % 2, 1 => row % 5, _ => row };
            sh.set(row,col,Cell { value: Value::Number(n as f64),formula: None });
        }
    }
    let rect = (0,0,1000,100);
    let keys = vec![data_tools::SortKey::text(0,true),data_tools::SortKey::text(1,false)];
    let data_tools::MultiSortPlan::Compact(compact) =
        data_tools::plan_large_sort_multi(sh,0,rect,&keys,false).unwrap() else { panic!("expected compact history"); };
    let (_,_,order) = compact.permutation();
    assert_eq!(&order[..3], &[4,14,24]);
    drop(compact);
    app.run_reorder(rect,Operation::Multi { keys,header:false,horizontal:false,styles:None,cf_book:None });
    let start = std::time::Instant::now();
    while app.tasks.reorder.is_some() {
        app.poll_reorder();
        assert!(start.elapsed().as_secs()<30);
        std::thread::yield_now();
    }
    assert_eq!(app.wb.sheet(0).value(0,2),Value::Number(4.));
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(0,2),Value::Number(0.));
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.sheet(0).value(1,2),Value::Number(14.));
}

#[test]
fn dense_numeric_sort_keeps_revision_count_and_replays_through_app() {
    let env = crate::test_env::TestEnv::new("dense_numeric_sort_history");
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    app.wb.path = Some(env.path("numbers.xlsx"));
    let sheet = &mut app.wb.sheets[0];
    for row in 0..1000 {
        for col in 0..101 {
            sheet.set(row, col, sheetcore::Cell {
                value: sheetcore::Value::Number((1000 - row + col) as f64), formula: None,
            });
        }
    }
    app.sort_region((0, 0, 999, 100), 0, true);
    // A concurrent same-sheet edit and a sheet-tab switch must survive the prepared swap.
    app.wb.sheet_mut(0).set(1001,0,sheetcore::Cell { value: sheetcore::Value::Number(81.), formula: None });
    app.wb.sheets.push(Sheet::new("Other"));
    assert!(app.switch_sheet_view(1));
    let start = std::time::Instant::now();
    while app.tasks.reorder.is_some() {
        app.poll_reorder();
        assert!(start.elapsed().as_secs() < 30);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(app.sheet_idx, 1);
    assert_eq!(app.wb.sheet(0).value(1001,0),sheetcore::Value::Number(81.));
    assert_eq!(app.wb.sheet(1).value(0,0),sheetcore::Value::Empty);
    let log = app.doc.audit.rev.last().unwrap();
    assert_eq!(log.cells.len(), sheetcore::revision::MAX_CELLS);
    assert!(log.note.contains("101000"));
    assert_eq!(app.wb.sheets[0].value(0, 0), sheetcore::Value::Number(1.0));
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheets[0].value(0, 0), sheetcore::Value::Number(1000.0));
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.sheets[0].value(0, 0), sheetcore::Value::Number(1.0));
    // A later writer restored the original value; redo must still exclude this cell.
    app.wb.sheet_mut(0).set(0,0,sheetcore::Cell { value: sheetcore::Value::Number(1000.), formula: None });
    assert!(!app.apply_undo(false));
    assert!(app.status.contains("1 格"));
    assert!(app.apply_undo(true));
    assert_eq!(app.wb.sheet(0).value(0,0),sheetcore::Value::Number(1000.));
}

#[test]
fn pending_sort_does_not_cross_room_boundaries() {
    let _env = crate::test_env::TestEnv::new("sort_room_change");
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    let number = |n| sheetcore::Cell { value: sheetcore::Value::Number(n), formula: None };
    app.wb.sheets[0].set(0,0,number(2.));
    app.wb.sheets[0].set(1,0,number(1.));
    for joining in [true,false] {
        app.sort_region((0,0,20_000,5),0,true);
        assert!(app.tasks.reorder.is_some());
        if joining {
            app.net = Some(crate::net::host_for_test(91,"test","sort-room","test").0);
        } else {
            app.leave_session_at(None);
        }
        let start = std::time::Instant::now();
        while app.tasks.reorder.is_some() {
            app.poll_reorder();
            assert!(start.elapsed().as_secs() < 30);
            std::thread::yield_now();
        }
        assert_eq!(app.wb.sheets[0].get(0,0).as_deref(),Some(&number(2.)));
        assert_eq!(app.undo.depth(),(0,0));
    }
}

#[test]
fn phase5_bg_gate_data_reorder_rejects_coord_epoch_advance_and_keeps_ordinary_edit() {
    use sheetcore::structural::{Structural, apply_structural_wb};

    let _env = crate::test_env::TestEnv::new("phase5-bg-gate-reorder");
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    app.wb.sheets.push(Sheet::new("Other"));
    let number = |n| sheetcore::Cell { value: sheetcore::Value::Number(n), formula: None };
    app.wb.sheets[0].set(0, 0, number(2.0));
    app.wb.sheets[0].set(1, 0, number(1.0));

    // Start async reorder (> ASYNC_REORDER_CELLS), then advance wb.coord_epoch() on sheet 1.
    app.sort_region((0, 0, 20_005, 0), 0, true);
    assert!(app.tasks.reorder.is_some());
    let rev_before = app.wb.sheet(0).coordinate_revision();
    apply_structural_wb(&mut app.wb, 1, &Structural::InsertRows { at: 0, n: 1 });
    assert_eq!(app.wb.sheet(0).coordinate_revision(), rev_before);
    let start = std::time::Instant::now();
    while app.tasks.reorder.is_some() {
        app.poll_reorder();
        assert!(start.elapsed().as_secs() < 30);
        std::thread::yield_now();
    }
    assert_eq!(app.wb.sheets[0].value(0, 0), sheetcore::Value::Number(2.0));
    assert_eq!(app.undo.depth(), (0, 0));
    assert!(app.status.contains("已改变"), "{}", app.status);

    // Ordinary non-coordinate cell edit on sheet 1 must NOT block background reorder commit.
    app.sort_region((0, 0, 20_005, 0), 0, true);
    assert!(app.tasks.reorder.is_some());
    app.wb.sheets[1].set(2, 2, number(77.0));
    app.doc_gen += 1;
    let start = std::time::Instant::now();
    while app.tasks.reorder.is_some() {
        app.poll_reorder();
        assert!(start.elapsed().as_secs() < 30);
        std::thread::yield_now();
    }
    assert_eq!(app.wb.sheets[0].value(0, 0), sheetcore::Value::Number(1.0));
    assert_eq!(app.wb.sheets[0].value(1, 0), sheetcore::Value::Number(2.0));
    assert_eq!(app.undo.depth(), (1, 0));
}

/// These maps were committed together by the host. Local metadata added after
/// the transaction must still block a delegated save, even at the same generation.
#[derive(Clone, Debug, Default)]
pub(crate) struct SharedRecordMetadata {
    notes: Option<sheetcore::CellMetadata<sheetcore::CellRef, sheetcore::notes::Note>>,
    rich: Option<sheetcore::CellMetadata<(u32,u32), Vec<sheetcore::richtext::RichRun>>>,
    hyperlinks: Option<sheetcore::CellMetadata<(u32,u32), sheetcore::hyperlinks::Hyperlink>>,
}

impl SharedRecordMetadata {
    pub(crate) fn capture(sh: &Sheet) -> Self {
        Self {
            notes: Some(sh.notes.clone()),
            rich: Some(sh.rich.clone()),
            hyperlinks: Some(sh.hyperlinks.clone()),
        }
    }

    pub(crate) fn covers_notes(&self, sh: &Sheet) -> bool {
        !sh.notes_dirty || self.notes.as_ref().is_some_and(|n| *n == sh.notes)
    }

    pub(crate) fn covers_rich(&self, sh: &Sheet) -> bool {
        !sh.rich_dirty || self.rich.as_ref().is_some_and(|r| *r == sh.rich)
    }

    pub(crate) fn covers_hyperlinks(&self, sh: &Sheet) -> bool {
        !sh.hyperlinks_dirty || self.hyperlinks.as_ref().is_some_and(|h| *h == sh.hyperlinks)
    }

    pub(crate) fn sync_notes(&mut self, sh: &Sheet) {
        self.notes = Some(sh.notes.clone());
    }

    pub(crate) fn sync_rich(&mut self, sh: &Sheet) {
        self.rich = Some(sh.rich.clone());
    }

    pub(crate) fn sync_hyperlinks(&mut self, sh: &Sheet) {
        self.hyperlinks = Some(sh.hyperlinks.clone());
    }

    pub(crate) fn covers(&self, sh: &Sheet) -> bool {
        self.covers_notes(sh) && self.covers_rich(sh) && self.covers_hyperlinks(sh)
    }
}

type Rect = (u32, u32, u32, u32);

pub(super) enum Operation {
    Rows {
        col: u32,
        asc: bool,
        detect_header: bool,
    },
    Columns {
        row: u32,
        asc: bool,
    },
    Multi {
        keys: Vec<data_tools::SortKey>,
        header: bool,
        horizontal: bool,
        styles: Option<std::sync::Arc<sheetcore::style::StyleTable>>,
        cf_book: Option<std::sync::Arc<sheetcore::Workbook>>,
    },
    Dedup {
        cols: Vec<u32>,
        header: bool,
        total_data_rows: usize,
    },
}

impl Operation {
    fn label(&self) -> &'static str {
        match self {
            Self::Rows { .. } => "排序",
            Self::Columns { .. } => "按行排序",
            Self::Multi { .. } => "多级排序",
            Self::Dedup { .. } => "删除重复",
        }
    }

    fn declared_header(&self, sheet: &Sheet, rect: Rect) -> bool {
        matches!(self, Self::Rows { detect_header: true, .. })
            && sort_filter::has_declared_sort_header(sheet, rect)
    }

    fn uses_sort_formatting(&self) -> bool {
        matches!(self, Self::Multi { keys, .. } if keys.iter().any(Self::format_key))
    }

    fn format_key(key: &data_tools::SortKey) -> bool {
        matches!(key.mode, data_tools::SortMode::FillColor(_) | data_tools::SortMode::FontColor(_)
            | data_tools::SortMode::Icon { .. })
    }

    fn row_data_rect(&self, sheet: &Sheet, mut rect: Rect, declared_header: bool) -> Rect {
        if matches!(self, Self::Rows { detect_header: true, .. }) {
            // A declared header is a minimum. Merged groups may span several rows.
            let skip = sort_filter::sort_header_rows(sheet, rect).max(u32::from(declared_header));
            rect.0 = rect.0.saturating_add(skip);
        }
        rect
    }

    /// The cells this operation may move, without the header row or column kept in place.
    pub(super) fn moved_rect(&self, sheet: &Sheet, rect: Rect) -> Rect {
        let (r1, c1, r2, c2) = rect;
        match self {
            Self::Rows { .. } => self.row_data_rect(sheet, rect, self.declared_header(sheet, rect)),
            Self::Multi { header: true, horizontal: false, .. } => {
                let skip = sort_filter::sort_header_rows(sheet, rect).max(1);
                (r1.saturating_add(skip), c1, r2, c2)
            }
            Self::Multi { header: true, horizontal: true, .. } => (r1, c1.saturating_add(1), r2, c2),
            Self::Columns { .. } => {
                let header = sort_filter::has_header_col(sheet, r1, c1, r2, c2);
                (r1, c1 + u32::from(header), r2, c2)
            }
            _ => rect,
        }
    }

    #[cfg(test)]
    fn plan(
        &self,
        sheet: &Sheet,
        index: usize,
        rect: Rect,
    ) -> Result<data_tools::RowChanges, String> {
        self.plan_data(sheet, index, self.row_data_rect(sheet, rect, false), &Default::default())
    }

    /// Pictures are part of what makes two rows equal.
    fn compared_pictures(&self, book: &sheetcore::Workbook, index: usize, rect: Rect) -> data_tools::RowPictures {
        match self {
            Self::Dedup { cols, .. } => data_tools::RowPictures::read(book, index, rect, cols),
            _ => Default::default(),
        }
    }

    fn plan_data(
        &self,
        sheet: &Sheet,
        index: usize,
        rect: Rect,
        pictures: &data_tools::RowPictures,
    ) -> Result<data_tools::RowChanges, String> {
        let (r1, c1, r2, c2) = rect;
        match self {
            Self::Rows { col, asc, .. } => {
                sort_filter::plan_sort_axis(sheet, index, rect, *col, *asc, false)
            }
            Self::Columns { row, asc } => {
                sort_filter::validate_sort_region(sheet, rect)?;
                let header = sort_filter::has_header_col(sheet, r1, c1, r2, c2);
                sort_filter::plan_sort_axis(
                    sheet,
                    index,
                    (r1, c1 + u32::from(header), r2, c2),
                    *row,
                    *asc,
                    true,
                )
            }
            Self::Multi { keys, header, horizontal, styles, cf_book } => {
                // `plan_sort_multi_with_context` 会在跳过表头行后再校验数据区合并单元格，
                // 因此带合并分组表头的表格在勾选“数据包含标题”时可正常排序，数据区合并格仍会被拦截。
                data_tools::plan_sort_multi_with_context(
                    sheet,
                    styles.as_deref(),
                    cf_book.as_deref(),
                    index,
                    rect,
                    keys,
                    *header,
                    *horizontal,
                )
            }
            Self::Dedup { cols, header, .. } => {
                sort_filter::validate_sort_region(sheet, rect)?;
                Ok(data_tools::plan_remove_duplicates_with_pictures(
                    sheet, index, rect, cols, *header, pictures,
                ))
            }
        }
    }

    fn completed(&self, count: usize) -> String {
        match self {
            Self::Rows { col, asc, .. } => format!(
                "已按 {} 列{}排序",
                sheetcore::model::cell_name(0, *col),
                if *asc { "升序" } else { "降序" }
            ),
            Self::Columns { row, .. } => format!("已按第 {} 行排序（重排列）", row + 1),
            Self::Multi { keys, horizontal, .. } => {
                if *horizontal {
                    format!("已按 {} 个行键水平排序（{} 列移动）", keys.len(), count)
                } else {
                    format!("已按 {} 个键排序（{} 行移动）", keys.len(), count)
                }
            }
            Self::Dedup { .. } if count == 0 => "没有重复行".into(),
            Self::Dedup { total_data_rows, .. } => {
                let kept = total_data_rows.saturating_sub(count);
                format!("已删除了 {count} 行重复，保留了 {kept} 个唯一值")
            }
        }
    }
}

pub(crate) const ASYNC_REORDER_CELLS: u64 = 20_000;

/// The result of this operation only, independent of later UI status or edits.
pub(crate) enum ReorderResult {
    Applied,
    Unchanged,
    Queued(u64),
    Rejected,
}

#[cfg(test)]
std::thread_local! {
    static LAST_REORDER_RESULT: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
}

pub(crate) struct Pending {
    sheet: usize,
    target: super::sheet_edit_target::SheetEditTarget,
    gate: crate::bg_gate::CoordGate,
    rect: Rect,
    declared_header: bool,
    conditional_format_gen: Option<u64>,
    ai_ticket: Option<std::sync::Weak<()>>,
    operation: std::sync::Arc<Operation>,
    room_stamp: Option<RoomStamp>,
    rx: Receiver<Result<(Sheet, Sheet, PreparedChanges, Option<RoomDraft>), String>>,
}

/// Any edit to the workbook since a room request was prepared changes this.
type RoomStamp = (u64, u64, u64);

type RoomPatch = sheetcore::cell_shift_patch::ConditionalPastePatch;

/// The request a room needs, prepared with the plan because its digests read the
/// whole range before and after.
struct RoomDraft {
    base: sheetcore::Workbook,
    patch: Result<RoomPatch, &'static str>,
}

#[cfg(test)]
std::thread_local! {
    /// Room requests prepared on this thread. Large ones belong to the worker.
    static ROOM_PATCHES_PREPARED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn prepare_room_reorder(
    before: &sheetcore::Workbook, after: &sheetcore::Workbook, sheet: usize, rect: Rect, operation: &Operation,
) -> Result<RoomPatch, &'static str> {
    #[cfg(test)]
    ROOM_PATCHES_PREPARED.with(|n| n.set(n.get() + 1));
    let mut patch = RoomPatch::between_reorder(before, after, sheet, rect,
        matches!(operation, Operation::Dedup { .. })).ok_or("数据重排超出协作事务范围，未写入")?;
    if patch.is_empty() {
        return Ok(patch);
    }
    if matches!(operation, Operation::Columns { .. } | Operation::Multi { horizontal: true, .. }) {
        patch.mark_horizontal_reorder();
    }
    if let Operation::Multi { keys, horizontal, .. } = operation
        && operation.uses_sort_formatting()
        && !patch.guard_sort_formatting(before, *horizontal,
            keys.iter().filter(|k| Operation::format_key(k)).map(|k| k.col).collect())
    {
        return Err("无法核对本次排序依赖的条件格式，协作工作簿未修改");
    }
    Ok(patch)
}

impl Pending {
    /// Dropping the waiting operation (including chat reset) revokes its grant.
    pub(crate) fn bind_ai_reorder(&mut self) -> std::sync::Arc<()> {
        let ticket = std::sync::Arc::new(());
        self.ai_ticket = Some(std::sync::Arc::downgrade(&ticket));
        ticket
    }

    fn check_caller(&self, app: &SheetApp) -> Result<(), String> {
        if let Some(ticket) = &self.ai_ticket {
            let active = ticket.upgrade().ok_or_else(|| "数据操作已取消".to_owned())?;
            app.check_ai_reorder(&active)?;
        }
        Ok(())
    }

    fn color_sort_inputs_match(&self, live: &sheetcore::Workbook, generation: u64) -> bool {
        use sheetcore::cf::CfBlock;
        let Some(start) = self.conditional_format_gen else { return true };
        let Operation::Multi { keys, horizontal, styles, cf_book, .. } = self.operation.as_ref()
        else { return false };
        // same_sort_region checks style IDs. New styles appended elsewhere
        // cannot change the original IDs' fill or font colors.
        if let Some(old) = styles && !old.ptr_eq(&live.styles)
            && (old.len() > live.styles.len() || (0..old.len()).any(|i| {
                let (a, b) = (old.get(i as u16), live.styles.get(i as u16));
                a.fill != b.fill || a.color != b.color
            }))
        {
            return false;
        }
        let (top, left, bottom, right) = self.rect;
        let key_span = |(r1, c1, r2, c2): Rect, key: &data_tools::SortKey| {
            let (r1, c1, r2, c2) = (r1.max(top), c1.max(left), r2.min(bottom), c2.min(right));
            let k = key.col;
            if *horizontal {
                ((r1..=r2).contains(&k) && c1 <= c2).then_some((k, c1, k, c2))
            } else {
                ((c1..=c2).contains(&k) && r1 <= r2).then_some((r1, k, r2, k))
            }
        };
        let applies = |b: &&CfBlock| b.ranges.iter().any(|&r| keys.iter().any(|k| key_span(r, k).is_some()));
        let now = live.sheet(self.sheet);
        let mut current = now.cf.blocks.iter().filter(applies);
        let Some(before) = cf_book else { return current.next().is_none() };
        let old = before.sheet(self.sheet);
        if before.date_system != live.date_system || before.precision_as_displayed != live.precision_as_displayed
            || !before.sheets.iter().map(|s| (s.identity, &s.name))
                .eq(live.sheets.iter().map(|s| (s.identity, &s.name)))
        {
            return false;
        }
        // Recalculation may replace cached values without advancing doc_gen.
        let unchanged = start == generation && before.sheets.iter().zip(&live.sheets)
            .all(|(a, b)| a.cell_version() == b.cell_version());
        for block in old.cf.blocks.iter().filter(applies) {
            if current.next() != Some(block) {
                return false;
            }
            for rule in &block.rules {
                if rule.kind.dxf_id().is_some_and(|id| old.cf.dxfs.get(id) != now.cf.dxfs.get(id)) {
                    return false;
                }
            }
            if unchanged { continue; }
            let spans = block.ranges.iter().flat_map(|&r| keys.iter().filter_map(move |k| key_span(r, k)));
            if !block.visit_sort_inputs(before, self.sheet, spans, |i, rect, direct| {
                let (old, now) = (before.sheet(i), live.sheet(i));
                old.same_cells_in(now, &[rect], false) && old.same_cells_in(now, &[rect], true)
                    && (!direct || !old.has_formulas()
                        || (u64::from(rect.2 - rect.0 + 1) * u64::from(rect.3 - rect.1 + 1) <= ASYNC_REORDER_CELLS
                            && !old.iter_rect_views(rect).any(|(_, cell)| cell.has_formula())))
            }) {
                return false;
            }
        }
        current.next().is_none()
    }
}

enum PreparedChanges {
    Cells(data_tools::RowChanges),
    Room { count: usize, data_rect: Rect },
    CowSort {
        order_perm: Option<data_tools::LinePermutation>,
        moved_lines: usize,
        total: usize,
        sample: Vec<sheetcore::undo::CellDelta>,
        batch: Option<sheetcore::undo::PreparedCowBatch>,
    },
}

impl PreparedChanges {
    /// The range a room request is bound to, if the plan changes anything there.
    fn room_rect(&self, selected: Rect) -> Option<Rect> {
        match self {
            Self::Room { count: 0, .. } | Self::CowSort { .. } => None,
            Self::Room { data_rect, .. } => Some(*data_rect),
            Self::Cells(changes) => Some(changes.permutation.as_ref().map_or(selected, |(r, _, _)| *r)),
        }
    }
}

impl SheetApp {
    /// The undo guard checks the cell operation's site even for a format-only edit.
    /// Send every touched cell, including empty clears, and only the formats that changed.
    pub(super) fn broadcast_sheet_deltas(
        &mut self,
        sheet: usize,
        deltas: &[sheetcore::undo::CellDelta],
    ) {
        if self.net.is_none() && !self.doc.collab.room_lost {
            return;
        }
        for chunk in deltas.chunks(sheetcore::sync::LIVE_OP_BATCH) {
            let keys: Vec<_> = chunk.iter().map(|d| (sheet, d.row, d.col)).collect();
            self.broadcast_cells(&keys);
            let styles: Vec<_> = chunk
                .iter()
                .filter(|d| d.before_style != d.after_style)
                .map(|d| (d.row, d.col, self.wb.styles.get(d.after_style).clone()))
                .collect();
            self.queue_or_broadcast_style(sheet, styles);
        }
    }

    pub(super) fn confirm_own_styles<'a>(&mut self, items: impl Iterator<Item=(usize,u32,u32,&'a sheetcore::style::CellStyle)>) {
        let shared_cells_only = self.net.as_ref().is_some_and(|n| !n.hosting)
            && self.tasks.saving.is_none()
            && self.only_shared_cell_edits();
        let mut changed=false;
        for (index,row,col,style) in items {
            let Some(sheet) = self.wb.sheets.get_mut(index) else { continue };
            if self.wb.styles.get(sheet.style_of(row,col)) != style {
                let id = self.wb.styles.intern(style.clone());
                sheet.set_style(row,col,id);
                changed=true;
            }
        }
        if changed { self.doc_gen = self.doc_gen.wrapping_add(1); self.wb.dirty=true; }
        if changed && shared_cells_only {
            crate::collab_session::preserve_shared_cell_generation(
                self.doc_uid,
                self.doc_gen,
                &mut self.doc.collab,
            );
        }
    }

    pub(super) fn repair_rejected_sort(&mut self, sheet: usize, first_ts: u64, items: Vec<sheetcore::sync::SortRepair>) {
        let shared_cells_only = self.net.as_ref().is_some_and(|n| !n.hosting)
            && self.tasks.saving.is_none()
            && self.only_shared_cell_edits();
        self.undo.reject_sort(first_ts);
        let Some(peer) = &mut self.doc.collab.peer else { return };
        if self.wb.sheets.get(sheet).is_none() { return; }
        let mut touched = Vec::new();
        let mut styles_changed = false;
        for item in items {
            let key = (sheet,item.row,item.col);
            if peer.cells.get(&key).is_some_and(|op| op.site == peer.site && op.ts == item.rejected_ts) {
                peer.force_cell(sheet,item.row,item.col,item.cell);
                touched.push(key);
            }
            // Style changes travel independently of the cell LWW operation.
            if let Some((expected,previous)) = item.style {
                let current = self.wb.sheet(sheet).style_of(item.row,item.col);
                if self.wb.styles.get(current) == &expected {
                    let sid = previous.map_or(0,|s| self.wb.styles.intern(s));
                    self.wb.sheet_mut(sheet).set_style(item.row,item.col,sid);
                    styles_changed = true;
                }
            }
        }
        peer.apply_list_to_workbook(&mut self.wb,&touched);
        if !touched.is_empty() { self.fast_recalc_cells(&touched); }
        if !touched.is_empty() || styles_changed { self.doc_gen = self.doc_gen.wrapping_add(1); }
        if (!touched.is_empty() || styles_changed) && shared_cells_only {
            crate::collab_session::preserve_shared_cell_generation(
                self.doc_uid,
                self.doc_gen,
                &mut self.doc.collab,
            );
        }
        self.status = "排序区域有协作者正在编辑，本次排序已撤回".into();
    }

    pub(super) fn apply_remote_sort(&mut self, batch: &crate::net_sort::SortBatch) {
        let sheet = batch.plan.sheet;
        let site = batch.plan.site;
        let cells_only = self.tasks.saving.is_none()
            && self.only_shared_cell_edits()
            && self.net.as_ref().is_some_and(|n| !n.hosting);
        let Some(peer) = self.doc.collab.peer.as_mut() else { return };
        if sheet >= self.wb.sheets.len() { return; }
        let accepted_ops = peer.apply_shared_batch_accepted(&batch.ops);
        let applied_ops = accepted_ops.as_deref().unwrap_or(&batch.ops[..]);
        let (changes, sample, seeds) = self.wb.apply_remote_sort_batch(
            sheet,
            applied_ops,
            batch.styles.palette(),
            batch.styles.entries(),
            sheetcore::revision::MAX_CELLS,
            2_000,
        );
        if changes == 0 && batch.styles.is_empty() { return; }
        let name = self.wb.sheet(sheet).name.clone();
        let recalc = if changes > 2_000 {
            sheetcore::tx::RecalcScope::Full
        } else {
            sheetcore::tx::RecalcScope::Cells(seeds)
        };
        self.finish_post_mutation_effects(&recalc, false, false, false, None);
        if self.wb.refresh_sheet_filter_rows(sheet) {
            let vis_scope = self.visibility_scope_for_sheet(sheet);
            self.finish_post_mutation_effects(&vis_scope, false, true, false, None);
        }
        if cells_only { self.doc.collab.shared_cell_generation = Some((self.doc_uid,self.doc_gen)); }
        if self.wb.path.is_some() || self.net.is_some() {
            let mut entry = sheetcore::revision::Entry::new(&self.peer_display_name(site),site,"远端排序",&name);
            entry.remote = true;
            entry.cells = sample;
            entry.note = format!("变更 {changes} 格，格式 {} 格",batch.styles.len());
            self.add_revision(entry);
        }
    }

    pub(super) fn broadcast_line_permutation(
        &mut self, sheet: usize, (region, horizontal, order): data_tools::LinePermutation,
        cells: impl Iterator<Item=(u32,u32,bool)>,
    ) -> Option<u64> {
        let (Some(peer), Some(net)) = (self.doc.collab.peer.as_mut(), self.net.as_ref()) else { return None };
        let sh = self.wb.sheet(sheet);
        let reader = SortBroadcastReader::new(sh);
        let blank = sheetcore::Cell::default();
        let (hint_lo, _) = cells.size_hint();
        let mut ops = Vec::with_capacity(hint_lo);
        let mut styles = crate::net_sort::SortStyles::new();
        let mut sid_to_palette: Vec<u32> = vec![u32::MAX; self.wb.styles.len().max(1)];
        for (r,c,style) in cells {
            let cell = reader.authored_cell(r, c);
            ops.push(peer.local_set_shared(sheet, r, c, cell.as_deref().unwrap_or(&blank)));
            if style {
                let sid = reader.style_id(r, c);
                let sid_idx = sid as usize;
                if sid_idx >= sid_to_palette.len() {
                    sid_to_palette.resize(sid_idx + 1, u32::MAX);
                }
                let pidx = if sid_to_palette[sid_idx] != u32::MAX {
                    sid_to_palette[sid_idx]
                } else {
                    let idx = styles.intern_style(self.wb.styles.get(sid).clone());
                    sid_to_palette[sid_idx] = idx;
                    idx
                };
                styles.push_indexed(r, c, pidx);
            }
        }
        let Some(first) = ops.first() else { return None };
        let plan = sheetcore::sync::SortPermutation { structural_revision: net.structure_seen(), sheet, name: sh.name.clone(), region, horizontal,
            order, first_ts: first.ts, site: peer.site, digest: [0;32] };
        if plan.valid() {
            let first_ts = plan.first_ts;
            net.broadcast_sort(crate::net_sort::SortBatch::new(plan,ops,styles));
            Some(first_ts)
        } else {
            for chunk in ops.chunks(sheetcore::sync::LIVE_OP_BATCH) { net.broadcast_ops(chunk.iter().map(|o| (**o).clone()).collect()); }
            for chunk in styles.chunks(sheetcore::sync::STYLE_PALETTE_CHUNK_ITEMS) { net.broadcast_style(sheet,chunk.to_vec()); }
            None
        }
    }

    #[inline]
    fn rect_has_locked_cell(&self, sheet: usize, rect: Rect) -> bool {
        let sh = self.wb.sheet(sheet);
        sh.protection.as_ref().is_some_and(|p| p.sheet) && self.local_has_any_locked(sh, rect)
    }

    /// Host-side worksheet protection check for remote `SortPermutation` / `SortData`
    /// requests (`NetEvent::CheckSort`), enforcing `ProtOp::Sort` and locked-cell rules
    /// (respecting per-site `peer_range_grants`) identically to local reorder preflight.
    pub(crate) fn validate_remote_sort_request(
        &self,
        site: u32,
        sheet: usize,
        region: Rect,
    ) -> Result<(), String> {
        let Some(sh) = self.wb.sheets.get(sheet) else {
            return Err("排序目标工作表不存在".into());
        };
        let Some(prot) = sh.protection.as_ref().filter(|p| p.sheet) else {
            return Ok(());
        };
        if !prot.can(sheetcore::protection::ProtOp::Sort) {
            return Err("工作表已开启保护，禁止排序".into());
        }
        if region.0 <= region.2
            && region.1 <= region.3
            && crate::column_clip::rect_has_any_locked_with_ranges(
                &self.wb,
                sh,
                region,
                |pr| self.range_edit_allowed_for_site(site, sh.identity, pr),
            )
        {
            return Err("工作表已开启保护，排序区域包含锁定单元格".into());
        }
        Ok(())
    }

    fn dedup_protection_allows_changes(
        &mut self,
        sheet: usize,
        operation: &Operation,
        styles_changed: bool,
        hidden_rows_changed: bool,
    ) -> bool {
        if !matches!(operation, Operation::Dedup { .. }) {
            return true;
        }
        let Some(p) = self.wb.sheet(sheet).protection.as_ref() else {
            return true;
        };
        let label = operation.label();
        if styles_changed && !p.can(sheetcore::protection::ProtOp::FormatCells) {
            self.status = format!("工作表受保护：没有设置单元格格式的权限，不能{label}");
            return false;
        }
        if hidden_rows_changed && !p.can(sheetcore::protection::ProtOp::FormatRows) {
            self.status = format!("工作表受保护：不允许隐藏或取消隐藏行，不能{label}");
            return false;
        }
        true
    }

    pub(super) fn reorder_formula_results_pending(&self, sheet: usize, rect: Rect) -> bool {
        !self.wb.calc_manual
            && (self.tasks.recalc_pending() || self.doc.calc.bg_recalc_rx.is_some() || self.tasks.open_rx.is_some())
            && self.wb.sheet(sheet).iter_rect_views(rect).any(|(_, v)| v.formula().is_some())
    }

    fn preflight_reorder(&mut self, sheet: usize, rect: Rect, operation: &Operation) -> bool {
        if self.flush_before_ordered_change().is_err() {
            return false;
        }
        if !self.check_sort_outside_pivots(sheet, rect) {
            return false;
        }
        let (r1, c1, r2, c2) = rect;
        let label = operation.label();
        let op = matches!(
            operation,
            Operation::Rows { .. } | Operation::Columns { .. } | Operation::Multi { .. }
        )
        .then_some(sheetcore::protection::ProtOp::Sort);
        if !self.write_preflight_on_op(sheet, &[], label, op) {
            return false;
        }
        // The Sort permission alone does not open locked cells. Headers stay in place.
        let moved = operation.moved_rect(self.wb.sheet(sheet), rect);
        if let Some(p) = self
            .wb
            .sheet(sheet)
            .protection
            .as_ref()
            .filter(|p| p.sheet)
        {
            if moved.0 <= moved.2
                && moved.1 <= moved.3
                && self.rect_has_locked_cell(sheet, moved)
            {
                self.status = format!("工作表受保护：目标区域含锁定单元格，不能{label}");
                return false;
            }
            if op.is_none() && !p.can(sheetcore::protection::ProtOp::FormatRows)
                && self.wb.sheet(sheet).hidden_rows_user.intersects_range(r1, r2)
            {
                self.status = format!("工作表受保护：不允许隐藏或取消隐藏行，不能{label}");
                return false;
            }
        }
        let is_vertical_sort = matches!(
            operation,
            Operation::Rows { .. } | Operation::Multi { horizontal: false, .. }
        );
        if is_vertical_sort && self.wb.sheet(sheet).has_active_in_place_advanced_filter() {
            let sh = self.wb.sheet(sheet);
            let (data_r1, data_r2) = (moved.0, moved.2);
            if data_r1 <= data_r2 && sh.hidden_rows.intersects_range(data_r1, data_r2) {
                let msg = crate::i18n::pick(
                    "当前区域包含就地高级筛选隐藏行，请先清除高级筛选后再排序",
                    "Cannot sort rows overlapping an active in-place Advanced Filter; clear the filter first",
                );
                self.report_reorder_error(operation, msg.into());
                return false;
            }
        }
        let conflict = self
            .net
            .as_ref()
            .and_then(|n| n.host_lock_conflict_rect(sheet, rect))
            .map(|(_, name, r, c)| (name, r, c))
            .or_else(|| {
                let site = self.net.as_ref().map_or(0, |n| n.site);
                self.doc.collab.locks
                    .conflicts_rect(sheet, r1, c1, r2, c2, site, self.lock_now())
                    .map(|((r, c), h)| (h.name.clone(), r, c))
            });
        if let Some((name, r, c)) = conflict {
            self.status = format!(
                "{name} 正在编辑 {}，不能{label}",
                sheetcore::model::cell_name(r, c)
            );
            return false;
        }
        true
    }

    pub(super) fn run_reorder(&mut self, rect: Rect, operation: Operation) {
        if self.tasks.reorder.is_some() {
            self.status = "正在计算上一项数据操作，请稍候".into();
            return;
        }
        let mut operation = operation;
        if let Operation::Dedup {
            header,
            ref mut total_data_rows,
            ..
        } = operation
        {
            let sh = self.wb.sheet(self.sheet_idx);
            let data_r1 = if header && rect.2 > rect.0 {
                rect.0 + 1
            } else {
                rect.0
            };
            if sh.hidden_rows.intersects_range(data_r1, rect.2) {
                let vis: usize = sh
                    .hidden_rows
                    .complement_in(data_r1, rect.2)
                    .into_iter()
                    .map(|(lo, hi)| (hi - lo + 1) as usize)
                    .sum();
                *total_data_rows = vis;
            }
        }
        if !self.preflight_reorder(self.sheet_idx, rect, &operation) {
            return;
        }
        let shared = self.net.is_some() || self.doc.collab.room_lost;
        if shared && self.net.is_none() {
            self.status = "协作会话已关闭，请重新连接后再执行数据重排".into();
            return;
        }
        let sheet = self.wb.sheet(self.sheet_idx);
        if self.reorder_formula_results_pending(self.sheet_idx, rect) {
            self.status = "选区公式正在重算，请在计算完成后再执行数据重排".into();
            return;
        }
        let area = u64::from(rect.2 - rect.0 + 1) * u64::from(rect.3 - rect.1 + 1);
        if area <= ASYNC_REORDER_CELLS {
            let data_rect = operation.row_data_rect(sheet, rect, false);
            let pictures = operation.compared_pictures(&self.wb, self.sheet_idx, rect);
            let changes = operation.plan_data(sheet, self.sheet_idx, data_rect, &pictures);
            if shared {
                let changes = match changes {
                    Ok(changes) => changes,
                    Err(reason) => {
                        self.report_reorder_error(&operation, reason);
                        return;
                    }
                };
                if !self.dedup_protection_allows_changes(
                    self.sheet_idx,
                    &operation,
                    changes.deltas.iter().any(|d| d.before_style != d.after_style),
                    !changes.hidden_rows_user.is_empty(),
                ) {
                    return;
                }
                self.clear_notice_tag("reorder_err");
                let data_rect = changes.permutation.as_ref().map_or_else(
                    || operation.row_data_rect(self.wb.sheet(self.sheet_idx), rect, false),
                    |(r, _, _)| *r,
                );
                let mut draft = self.wb.clone();
                changes.apply(draft.sheet_mut(self.sheet_idx));
                let patch = prepare_room_reorder(&self.wb, &draft, self.sheet_idx, data_rect, &operation);
                self.submit_shared_reorder(&operation, patch, changes.count);
            } else {
                self.finish_reorder(&operation, changes, None, (self.sheet_idx,self.sel.0,self.sel.1));
            }
            return;
        }
        let declared_header = operation.declared_header(sheet, rect);
        // A first rule can appear mid-sort, and existing rules can read other sheets.
        let conditional_format_gen = operation.uses_sort_formatting().then_some(self.doc_gen);
        let snapshot = sheet.reorder_snapshot();
        let index = self.sheet_idx;
        let focus = (index, self.sel.0, self.sel.1);
        self.status = format!("正在计算{}…", operation.label());
        let (tx, rx) = mpsc::channel();
        let op = std::sync::Arc::new(operation);
        let worker_op = op.clone();
        let room_stamp = shared.then(|| self.room_reorder_stamp());
        let room_base = shared.then(|| self.wb.clone());
        let picture_book = (matches!(*op, Operation::Dedup { .. })
            && data_tools::RowPictures::possible(&self.wb, index))
        .then(|| self.wb.clone());
        crate::bg_gate::spawn_named("cellan-data-reorder", move || {
            let selected = rect;
            let result = (|| {
                let mut prepared = snapshot.clone();
                let rect = worker_op.row_data_rect(&snapshot, rect, declared_header);
                let pictures = picture_book
                    .map(|book| worker_op.compared_pictures(&book, index, rect))
                    .unwrap_or_default();
                let sort = match worker_op.as_ref() {
                    Operation::Rows { col, asc, .. } => {
                        data_tools::CompactSort::plan(&snapshot, index, rect, *col, *asc, false)?
                    }
                    Operation::Columns { row, asc } => {
                        sort_filter::validate_sort_region(&snapshot,rect)?;
                        let (r1,c1,r2,c2) = rect;
                        let header = sort_filter::has_header_col(&snapshot,r1,c1,r2,c2);
                        data_tools::CompactSort::plan(&snapshot,index,(r1,c1 + u32::from(header),r2,c2),*row,*asc,true)?
                    }
                    Operation::Multi { keys, header, horizontal, styles, cf_book } => {
                        // Image IDs and notes are owned by the reorder snapshot, not the CF input book.
                        match data_tools::plan_large_sort_multi_with_context(
                            &snapshot,
                            styles.as_deref(),
                            cf_book.as_deref(),
                            index,
                            rect,
                            keys,
                            *header,
                            *horizontal,
                        )? {
                            data_tools::MultiSortPlan::Compact(order) => Some(order),
                            data_tools::MultiSortPlan::Cells(changes) => {
                                changes.apply(&mut prepared);
                                return Ok((snapshot, prepared, PreparedChanges::Cells(changes)));
                            }
                        }
                    }
                    Operation::Dedup { cols, header, .. } => {
                        sort_filter::validate_sort_region(&snapshot, rect)?;
                        if shared {
                            let rep = data_tools::remove_duplicates_with_pictures(
                                &mut prepared,
                                index,
                                rect,
                                cols,
                                *header,
                                &pictures,
                                0,
                            );
                            return Ok((
                                snapshot,
                                prepared,
                                PreparedChanges::Room {
                                    count: rep.removed_rows,
                                    data_rect: rect,
                                },
                            ));
                        }
                        let rep = data_tools::remove_duplicates_with_pictures(
                            &mut prepared,
                            index,
                            rect,
                            cols,
                            *header,
                            &pictures,
                            sheetcore::revision::MAX_CELLS,
                        );
                        let batch = (rep.changed_cells > 0 || rep.notes_changed)
                            .then(|| {
                                sheetcore::undo::PreparedCowBatch::from_sheets(
                                    worker_op.label(),
                                    index,
                                    &snapshot,
                                    &prepared,
                                    focus,
                                    0,
                                )
                            })
                            .flatten();
                        return Ok((
                            snapshot,
                            prepared,
                            PreparedChanges::CowSort {
                                order_perm: None,
                                moved_lines: rep.removed_rows,
                                total: rep.changed_cells,
                                sample: rep.sample,
                                batch,
                            },
                        ));
                    }
                };
                if let Some(order) = sort {
                    if shared {
                        let data_rect = order.permutation().0;
                        order.apply_to_sheet_with_sample(&mut prepared, 0);
                        return Ok((snapshot, prepared, PreparedChanges::Room { count: order.moved_lines(), data_rect }));
                    }
                    let (total, sample) = order.apply_to_sheet_with_sample(
                        &mut prepared,
                        sheetcore::revision::MAX_CELLS,
                    );
                    let moved_lines = order.moved_lines();
                    let order_perm = order.permutation();
                    let notes_changed =
                        snapshot.notes != prepared.notes || snapshot.threads != prepared.threads || snapshot.hyperlinks != prepared.hyperlinks || snapshot.rich != prepared.rich;
                    let batch = (total > 0 || notes_changed).then(|| {
                        sheetcore::undo::PreparedCowBatch::from_sheets(
                            worker_op.label(),
                            index,
                            &snapshot,
                            &prepared,
                            focus,
                            0,
                        )
                    }).flatten();
                    drop(order);
                    return Ok((
                        snapshot,
                        prepared,
                        PreparedChanges::CowSort {
                            order_perm: Some(order_perm),
                            moved_lines,
                            total,
                            sample,
                            batch,
                        },
                    ));
                }
                let changes = worker_op.plan_data(&snapshot, index, rect, &pictures)?;
                changes.apply(&mut prepared);
                Ok((snapshot, prepared, PreparedChanges::Cells(changes)))
            })();
            let _ = tx.send(result.map(|(snapshot, prepared, changes)| {
                let room = room_base.zip(changes.room_rect(selected)).map(|(base, data_rect)| {
                    let mut draft = base.clone();
                    draft.take_reorder_changes(index, &mut prepared.clone());
                    let patch = prepare_room_reorder(&base, &draft, index, data_rect, &worker_op);
                    RoomDraft { base, patch }
                });
                (snapshot, prepared, changes, room)
            }));
        });
        let gate = crate::bg_gate::CoordGate::sheet(self.doc_uid, &self.wb, index)
            .unwrap_or_else(|| crate::bg_gate::CoordGate::workbook(self.doc_uid, &self.wb));
        self.tasks.reorder = Some(Pending {
            sheet: index,
            target: super::sheet_edit_target::SheetEditTarget::current(self,self.sel),
            gate,
            rect,
            declared_header,
            conditional_format_gen,
            ai_ticket: None,
            operation: op,
            room_stamp,
            rx,
        });
    }

    pub(super) fn poll_reorder(&mut self) {
        let Some(pending) = &self.tasks.reorder else {
            return;
        };
        let result = match pending.check_caller(self) {
            Err(reason) => Err(reason),
            Ok(()) => match pending.rx.try_recv() {
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err("数据操作未完成，请重试".to_owned()),
                Ok(result) => Ok(result),
            },
        };
        let pending = self.tasks.reorder.take().unwrap();
        let checkpoint = self.undo.checkpoint();
        let (source, mut prepared, changes, room) = match result {
            Err(reason) => {
                self.status = reason;
                return self.settle_reorder(&pending, ReorderResult::Rejected, None);
            }
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                self.report_reorder_error(&pending.operation, error);
                return self.settle_reorder(&pending, ReorderResult::Rejected, None);
            }
        };
        if pending.gate.matches_sheet(self.doc_uid, &self.wb) != Some(pending.sheet)
            || !pending.target.valid(self)
        {
            self.status = "目标表或协作状态已改变，请重新执行数据操作".into();
            crate::recalc_sched::dispose_large_value((source, prepared, changes, room));
            return self.settle_reorder(&pending, ReorderResult::Rejected, None);
        }
        let current = self.wb.sheet(pending.sheet);
        let whole_snapshot_matches = current.matches_reorder_source(&source)
            && current.dynamic_formula_declarations() == source.dynamic_formula_declarations();
        if !pending.color_sort_inputs_match(&self.wb, self.doc_gen)
            || pending.operation.declared_header(current, pending.rect) != pending.declared_header
            || (!whole_snapshot_matches && !current.same_sort_region(&source, pending.rect))
        {
            self.status = "排序区域已变更，请重新执行数据操作".into();
            crate::recalc_sched::dispose_large_value((source, prepared, changes, room));
            return self.settle_reorder(&pending, ReorderResult::Rejected, None);
        }
        let focus = (pending.sheet, pending.target.at.0, pending.target.at.1);
        let outcome = if self.preflight_reorder(pending.sheet, pending.rect, &pending.operation) {
            // Preflight may flush waiting changes. Recheck the approved revision.
            if let Err(reason) = pending.check_caller(self) {
                self.status = reason;
                return self.settle_reorder(&pending, ReorderResult::Rejected, None);
            }
            if !whole_snapshot_matches {
                self.wb.sheet(pending.sheet).rebase_reorder_changes(&source, &mut prepared, pending.rect);
            }
            match changes {
                PreparedChanges::Room { count, data_rect } => {
                    if count == 0 {
                        self.clear_notice_tag("reorder_err");
                        self.status = pending.operation.completed(0);
                        crate::recalc_sched::dispose_large_value((source, prepared));
                        return self.settle_reorder(&pending, ReorderResult::Unchanged, None);
                    }
                    if !self.dedup_protection_allows_changes(
                        pending.sheet,
                        &pending.operation,
                        source.styles != prepared.styles,
                        source.hidden_rows_user != prepared.hidden_rows_user,
                    ) {
                        crate::recalc_sched::dispose_large_value((source, prepared));
                        return self.settle_reorder(&pending, ReorderResult::Rejected, None);
                    }
                    let patch = self.adopt_room_reorder(&pending, room, prepared, data_rect);
                    crate::recalc_sched::dispose_large_value(source);
                    self.submit_shared_reorder(&pending.operation, patch, count)
                }
                PreparedChanges::Cells(changes) if self.net.is_some() || self.doc.collab.room_lost => {
                    if !self.dedup_protection_allows_changes(
                        pending.sheet,
                        &pending.operation,
                        changes.deltas.iter().any(|d| d.before_style != d.after_style),
                        !changes.hidden_rows_user.is_empty(),
                    ) {
                        crate::recalc_sched::dispose_large_value((source, prepared));
                        return self.settle_reorder(&pending, ReorderResult::Rejected, None);
                    }
                    let data_rect = changes.permutation.as_ref().map_or(pending.rect, |(r, _, _)| *r);
                    let patch = self.adopt_room_reorder(&pending, room, prepared, data_rect);
                    crate::recalc_sched::dispose_large_value(source);
                    self.submit_shared_reorder(&pending.operation, patch, changes.count)
                }
                PreparedChanges::Cells(changes) => {
                    let changed = !changes.deltas.is_empty()
                        || !changes.notes.is_empty()
                        || !changes.hidden_rows_user.is_empty();
                    self.finish_reorder(&pending.operation, Ok(changes), Some(&mut prepared), focus);
                    if !changed {
                        ReorderResult::Unchanged
                    } else if self.undo.ids_since(checkpoint).is_empty() {
                        // The transaction host refused the requested edit.
                        ReorderResult::Rejected
                    } else {
                        ReorderResult::Applied
                    }
                }
                PreparedChanges::CowSort {
                    order_perm,
                    moved_lines,
                    total,
                    sample,
                    batch,
                } => {
                    let operation = &pending.operation;
                    self.clear_notice_tag("reorder_err");
                    self.status = operation.completed(moved_lines);
                    if total == 0 && batch.is_none() {
                        if source.hidden_rows_user != prepared.hidden_rows_user {
                            let hidden_diff = diff_hidden_rows_user_in_range(
                                &source.hidden_rows_user,
                                &prepared.hidden_rows_user,
                                pending.rect.0,
                                pending.rect.2,
                            );
                            crate::recalc_sched::dispose_large_value((source, prepared));
                            if !hidden_diff.is_empty() {
                                self.commit_reorder_hidden_rows_only(
                                    pending.sheet,
                                    operation.label(),
                                    focus,
                                    hidden_diff,
                                );
                                let applied = !self.undo.ids_since(checkpoint).is_empty();
                                return self.settle_reorder(
                                    &pending,
                                    if applied {
                                        ReorderResult::Applied
                                    } else {
                                        ReorderResult::Rejected
                                    },
                                    applied.then_some(checkpoint),
                                );
                            }
                            return self.settle_reorder(&pending, ReorderResult::Unchanged, None);
                        }
                        crate::recalc_sched::dispose_large_value((source, prepared));
                        return self.settle_reorder(&pending, ReorderResult::Unchanged, None);
                    }
                    if !self.dedup_protection_allows_changes(
                        pending.sheet,
                        operation,
                        source.styles != prepared.styles,
                        source.hidden_rows_user != prepared.hidden_rows_user,
                    ) {
                        crate::recalc_sched::dispose_large_value((source, prepared));
                        return self.settle_reorder(&pending, ReorderResult::Rejected, None);
                    }
                    self.wb.take_reorder_changes(pending.sheet, &mut prepared);
                    let recalc = {
                        let after = self.wb.sheet(pending.sheet);
                        let safe = !self.wb.precision_as_displayed
                            && !after.has_pending_spill_invalidation()
                            && source.spilled == after.spilled
                            && source.spill_shapes == after.spill_shapes
                            && source.arrays == after.arrays
                            && source.dynamic_formula_declarations()
                                == after.dynamic_formula_declarations()
                            && source.tables == after.tables;
                        if safe
                            && let Some(ref b) = batch
                            && b.cell_change_count() <= crate::recalc_sched::INCREMENTAL_RECALC_MAX_KEYS
                        {
                            let keys = b.cell_change_keys();
                            if keys.is_empty() {
                                sheetcore::tx::RecalcScope::None
                            } else {
                                sheetcore::tx::RecalcScope::Cells(keys)
                            }
                        } else {
                            sheetcore::tx::RecalcScope::Full
                        }
                    };
                    self.finish_post_mutation_effects(
                        &recalc,
                        matches!(recalc, sheetcore::tx::RecalcScope::Full),
                        false,
                        false,
                        None,
                    );
                    self.recalc_filter_hidden_on(pending.sheet);
                    if let Some(batch) = batch {
                        self.undo.push_prepared_cow_batch(batch);
                        if let Some(order_perm) = order_perm {
                            self.undo.tag_sorted_cells(order_perm);
                        } else if matches!(operation.as_ref(), Operation::Dedup { .. }) {
                            self.undo.tag_recalc_filter_on_undo();
                        }
                    }
                    if total > 0 {
                        self.record_cow_batch_revision_and_audit(
                            operation.label(),
                            pending.sheet,
                            &source,
                            &sample,
                            total,
                        );
                    }
                    if source.hidden_rows_user != self.wb.sheet(pending.sheet).hidden_rows_user {
                        let hidden_diff = diff_hidden_rows_user_in_range(
                            &source.hidden_rows_user,
                            &self.wb.sheet(pending.sheet).hidden_rows_user,
                            pending.rect.0,
                            pending.rect.2,
                        );
                        if !hidden_diff.is_empty()
                            && let Some(entry_id) = self.undo.top_undo_id()
                        {
                            let sheet_id = self.wb.sheet(pending.sheet).identity;
                            let _ = self.undo.attach_hidden_rows_user(
                                entry_id,
                                pending.sheet,
                                sheet_id,
                                hidden_diff,
                            );
                        }
                    }
                    crate::recalc_sched::dispose_large_value((source, prepared));
                    ReorderResult::Applied
                }
            }
        } else {
            ReorderResult::Rejected
        };
        self.settle_reorder(&pending, outcome, Some(checkpoint));
    }

    // This scheduler runs outside the AI event pump. Settle on the same UI
    // stack as the operation, before a later edit can appear in its receipt.
    fn settle_reorder(&mut self, pending: &Pending, outcome: ReorderResult, checkpoint: Option<u64>) {
        #[cfg(test)]
        LAST_REORDER_RESULT.with(|slot| {
            slot.set(Some(match &outcome {
                ReorderResult::Applied => 1,
                ReorderResult::Unchanged => 2,
                ReorderResult::Queued(_) => 3,
                ReorderResult::Rejected => 4,
            }));
        });
        if let Some(ticket) = pending.ai_ticket.as_ref().and_then(|weak| weak.upgrade()) {
            let ids = match (&outcome, checkpoint) {
                (ReorderResult::Applied, Some(mark)) => self.undo.ids_since(mark),
                _ => Vec::new(),
            };
            self.complete_ai_reorder(&ticket, outcome, ids);
        }
    }

    fn report_reorder_error(&mut self, operation: &Operation, reason: String) {
        self.set_notice(crate::NoticeBanner {
            level: crate::NoticeLevel::Warn,
            title: format!("无法{}", operation.label()),
            detail: reason,
            actions: Vec::new(),
            tag: Some("reorder_err"),
            target_doc_uid: Some(self.doc_uid),
        });
    }

    /// Exercise the SortPermutation frames still accepted from older peers.
    #[cfg(test)]
    fn send_legacy_sort_for_test(&mut self, rect: Rect, col: u32, asc: bool) {
        let op = Operation::Rows { col, asc, detect_header: true };
        let changes = op.plan(self.wb.sheet(self.sheet_idx),self.sheet_idx,rect);
        self.finish_reorder(&op,changes,None,(self.sheet_idx,self.sel.0,self.sel.1));
    }

    fn room_reorder_stamp(&self) -> RoomStamp {
        (self.doc_uid, self.doc_gen, self.workbook_mutation_fingerprint())
    }

    /// Take the request the worker prepared if the workbook is still what it was
    /// prepared from, or if whatever changed since cannot matter to it. Otherwise
    /// prepare it again from the live workbook and the rebased result.
    fn adopt_room_reorder(
        &self, pending: &Pending, room: Option<RoomDraft>, mut prepared: Sheet, data_rect: Rect,
    ) -> Result<RoomPatch, &'static str> {
        if let Some(room) = room {
            let current = pending.room_stamp == Some(self.room_reorder_stamp())
                || room.patch.as_ref().is_ok_and(|p| p.reorder_unaffected_by(&room.base, &self.wb));
            crate::recalc_sched::dispose_large_value(room.base);
            if current {
                crate::recalc_sched::dispose_large_value(prepared);
                return room.patch;
            }
        }
        let mut draft = self.wb.clone();
        draft.take_reorder_changes(pending.sheet, &mut prepared);
        crate::recalc_sched::dispose_large_value(prepared);
        prepare_room_reorder(&self.wb, &draft, pending.sheet, data_rect, &pending.operation)
    }

    fn submit_shared_reorder(
        &mut self, operation: &Operation, patch: Result<RoomPatch, &'static str>, count: usize,
    ) -> ReorderResult {
        use sheetcore::{sync::CellShiftPhase, tx::RoomTxPatch};
        let patch = match patch {
            Ok(patch) => patch,
            Err(reason) => {
                self.status = reason.into();
                return ReorderResult::Rejected;
            }
        };
        if patch.is_empty() {
            self.status = operation.completed(count);
            return ReorderResult::Unchanged;
        }
        let Ok(id) = getrandom::u64() else { self.status = "无法创建协作事务，请重试".into(); return ReorderResult::Rejected; };
        let can_precache = self.net.is_some()
            && !operation.uses_sort_formatting()
            && self.wb.sheets.iter().all(|s| s.spilled.is_empty())
            && patch.image_assets().next().is_none();
        let host_submit_now = self
            .net
            .as_ref()
            .is_some_and(|n| n.hosting && n.is_live() && !self.doc.collab.room_lost)
            && self.doc.collab.shift_intro.conditional_queue.is_empty();
        let patch_arc = std::sync::Arc::new(RoomTxPatch::ConditionalPaste(patch));
        if can_precache {
            self.precache_fresh_reorder_paste(id, &patch_arc);
        }
        let queued = self.queue_room_paste(id, CellShiftPhase::Forward, patch_arc, None);
        if !(can_precache && queued && host_submit_now) {
            self.clear_host_validated_room_tx_cache();
        }
        if queued { ReorderResult::Queued(id) } else { ReorderResult::Rejected }
    }

    fn finish_reorder(
        &mut self,
        operation: &Operation,
        changes: Result<data_tools::RowChanges, String>,
        prepared: Option<&mut Sheet>,
        focus: (usize,u32,u32),
    ) {
        let mut changes = match changes {
            Err(error) => {
                self.report_reorder_error(operation, error);
                return;
            }
            Ok(changes) => changes,
        };
        self.clear_notice_tag("reorder_err");
        if !self.thread_change_allowed(!changes.notes.threads.is_empty()) { return; }
        if !self.dedup_protection_allows_changes(
            focus.0,
            operation,
            changes.deltas.iter().any(|d| d.before_style != d.after_style),
            !changes.hidden_rows_user.is_empty(),
        ) {
            return;
        }
        let message = operation.completed(changes.count);
        if !changes.deltas.is_empty() || !changes.notes.is_empty() {
            let was_shared_or_outbox = self.only_shared_or_pending_outbox_edits();
            let note_rec_before = self.capture_record_meta_coverage(&[focus.0]);
            let sheet = self.wb.sheet_mut(focus.0);
            if let Some(prepared) = prepared {
                sheet.take_reorder_changes(prepared);
            } else {
                changes.apply(sheet);
            }
            let mut recalc_keys = Vec::new();
            let mut force_full = false;
            for d in &changes.deltas {
                if d.dynamic.is_some_and(|(before, after)| before != after) {
                    force_full = true;
                    break;
                }
                if !d.before.same_input(&d.after) || d.before.value != d.after.value {
                    if self.wb.precision_as_displayed
                        || recalc_keys.len() >= crate::recalc_sched::INCREMENTAL_RECALC_MAX_KEYS
                    {
                        force_full = true;
                        break;
                    }
                    recalc_keys.push((d.sheet, d.row, d.col));
                }
            }
            let recalc = if force_full {
                sheetcore::tx::RecalcScope::Full
            } else if recalc_keys.is_empty() {
                sheetcore::tx::RecalcScope::None
            } else {
                recalc_keys.sort_unstable();
                recalc_keys.dedup();
                sheetcore::tx::RecalcScope::Cells(recalc_keys)
            };
            self.finish_post_mutation_effects(
                &recalc,
                matches!(recalc, sheetcore::tx::RecalcScope::Full),
                false,
                false,
                None,
            );
            self.recalc_filter_hidden_on(focus.0);
            let peer_clock_before = self.doc.collab.peer.as_ref().map_or(0, |p| p.clock);
            let ts = if self.net.is_some() && !changes.deltas.is_empty() && let Some(order) = changes.permutation.clone() {
                self.broadcast_line_permutation(focus.0, order,
                    changes.deltas.iter().map(|d| (d.row,d.col,d.before_style != d.after_style)))
            } else {
                if !changes.deltas.is_empty() {
                    self.broadcast_sheet_deltas(focus.0, &changes.deltas);
                }
                None
            };
            let note_edit = std::mem::take(&mut changes.notes);
            let had_notes = !note_edit.is_empty();
            let notes_sent = !had_notes
                || (self.net.is_some()
                    && note_edit
                        .to_meta_sync(true)
                        .iter()
                        .all(|(s, k)| k.valid(*s)));
            if !note_edit.is_empty() {
                self.broadcast_note_undo_edit(&note_edit);
            }
            if had_notes && notes_sent {
                self.mark_note_undo_edit_record_metadata_synced(&note_edit, &note_rec_before);
            }
            let had_deltas = !changes.deltas.is_empty();
            if had_deltas {
                self.record_deltas_at(operation.label(), changes.deltas, None, focus);
                if had_notes {
                    self.undo.attach_notes_to_last(note_edit);
                }
            } else if had_notes {
                self.undo.push_with_notes(
                    sheetcore::undo::Action {
                        label: operation.label().to_string(),
                        merges: None,
                        deltas: Vec::new(),
                        focus,
                        snap_before: None,
                        snap_after: None,
                        by_site: 0,
                        pictures: None,
                        shapes: None,
                        refresh_sizes: None,
                    },
                    Some(note_edit),
                );
            }
            if !changes.hidden_rows_user.is_empty() {
                if let Some(entry_id) = self.undo.top_undo_id() {
                    let sheet_id = self.wb.sheet(focus.0).identity;
                    let _ = self.undo.attach_hidden_rows_user(
                        entry_id,
                        focus.0,
                        sheet_id,
                        changes.hidden_rows_user.clone(),
                    );
                }
                if self.net.is_some() && !self.doc.collab.room_lost {
                    let items: Vec<(u32, bool)> = changes
                        .hidden_rows_user
                        .iter()
                        .map(|&(r, _, after)| (r, after))
                        .collect();
                    let _ = self.enqueue_collab_sheet_meta(
                        focus.0,
                        sheetcore::sync::SheetMetaKind::HiddenRows(items),
                    );
                }
            }
            if was_shared_or_outbox
                && notes_sent
                && (had_deltas || had_notes)
                && self.tasks.saving.is_none()
                && self.is_delegated_or_live_remote_guest()
            {
                let peer_clock_after = self.doc.collab.peer.as_ref().map_or(0, |p| p.clock);
                let sent_cell_ops = ts.is_none() && peer_clock_after > peer_clock_before;
                let _ = self.certify_delegated_edit(sent_cell_ops);
            }
            if let Some(order) = changes.permutation.take() {
                self.undo.tag_sorted_cells(order);
            } else if matches!(operation, Operation::Dedup { .. }) {
                self.undo.tag_recalc_filter_on_undo();
            }
            if let Some(ts) = ts { self.undo.track_sort(ts,None); }
            self.tasks.last_edit = Some(std::time::Instant::now());
        } else if !changes.hidden_rows_user.is_empty() {
            self.commit_reorder_hidden_rows_only(
                focus.0,
                operation.label(),
                focus,
                changes.hidden_rows_user,
            );
        }
        self.status = message;
    }

    fn commit_reorder_hidden_rows_only(
        &mut self,
        sheet: usize,
        label: &str,
        focus: (usize, u32, u32),
        diffs: Vec<(u32, bool, bool)>,
    ) {
        if diffs.is_empty() {
            return;
        }
        if let Some(p) = self.wb.sheet(sheet).protection.as_ref()
            && !p.can(sheetcore::protection::ProtOp::FormatRows)
        {
            self.status = "工作表受保护：不允许隐藏或取消隐藏行".into();
            return;
        }
        let mut candidate = self.wb.sheet(sheet).hidden_rows_user.clone();
        for &(r, _, after) in &diffs {
            if after {
                candidate.insert(r);
            } else {
                candidate.remove(&r);
            }
        }
        if candidate == self.wb.sheet(sheet).hidden_rows_user {
            return;
        }
        self.wb.apply_hidden_rows_user(sheet, candidate);
        let sync_items: Vec<(u32, bool)> = diffs.iter().map(|&(r, _, after)| (r, after)).collect();
        let recalc = self.visibility_scope_for_sheet(sheet);
        let _ = self.commit_meta_tx(
            label,
            focus,
            sheetcore::undo::MetaEdit {
                sheet,
                hidden_rows_user: diffs,
                ..Default::default()
            },
            recalc,
            true,
            vec![(sheet, sheetcore::sync::SheetMetaKind::HiddenRows(sync_items))],
        );
    }
}

fn diff_hidden_rows_user_in_range(
    before: &sheetcore::layout::HiddenIndices,
    after: &sheetcore::layout::HiddenIndices,
    r1: u32,
    r2: u32,
) -> Vec<(u32, bool, bool)> {
    if before == after {
        return Vec::new();
    }
    let collect = |set: &sheetcore::layout::HiddenIndices| -> Vec<u32> {
        let mut rows = Vec::new();
        for &(lo, hi) in set.intervals() {
            if hi < r1 {
                continue;
            }
            if lo > r2 {
                break;
            }
            rows.extend(lo.max(r1)..=hi.min(r2));
        }
        rows
    };
    let a = collect(before);
    let b = collect(after);
    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() || j < b.len() {
        match (a.get(i), b.get(j)) {
            (Some(&x), Some(&y)) if x == y => {
                i += 1;
                j += 1;
            }
            (Some(&x), Some(&y)) if x < y => {
                out.push((x, true, false));
                i += 1;
            }
            (Some(&x), None) => {
                out.push((x, true, false));
                i += 1;
            }
            (_, Some(&y)) => {
                out.push((y, false, true));
                j += 1;
            }
            (None, None) => break,
        }
    }
    out
}

/// Fast per-sheet reader hoisted outside the 1.2M-cell `broadcast_line_permutation` loop
/// so empty-spill / empty-axis-style sheets skip per-cell `HashSet` and `BTreeMap` probes
/// while preserving exact `authored_input` / `style_of` semantics.
struct SortBroadcastReader<'a> {
    sh: &'a Sheet,
    has_spilled: bool,
    has_axis_styles: bool,
}

impl<'a> SortBroadcastReader<'a> {
    #[inline]
    fn new(sh: &'a Sheet) -> Self {
        Self {
            sh,
            has_spilled: !sh.spilled.is_empty(),
            has_axis_styles: !sh.row_styles.is_empty() || !sh.col_styles.is_empty(),
        }
    }

    #[inline]
    fn authored_cell(&self, r: u32, c: u32) -> Option<std::borrow::Cow<'a, sheetcore::Cell>> {
        if self.has_spilled {
            self.sh.authored_input(r, c)
        } else {
            self.sh.get(r, c)
        }
    }

    #[inline]
    fn style_id(&self, r: u32, c: u32) -> u16 {
        if self.has_axis_styles {
            self.sh.style_of(r, c)
        } else {
            self.sh
                .styles
                .get(&sheetcore::CellRef::new(r, c))
                .copied()
                .unwrap_or(0)
        }
    }
}

#[cfg(test)]
#[path = "sort_link_tests.rs"]
mod sort_link_tests;

#[cfg(test)]
mod track_d_sort_tests {
    use super::{Operation, sort_apps_with_baseline, until};
    use sheetcore::style::CellStyle;
    use sheetcore::{Cell, Value};

    #[test]
    fn styled_sort_broadcast_and_remote_apply_preserves_cells_styles_and_guest_receipt() {
        let env = crate::test_env::TestEnv::new("track-d-styled-sort-batch");
        let s_bold = CellStyle {
            bold: true,
            ..Default::default()
        };
        let s_accent = CellStyle {
            fill: Some([0xE6, 0xF4, 0xEA]),
            format: "#,##0.0".into(),
            ..Default::default()
        };
        let s_warn = CellStyle {
            italic: true,
            color: [0xC0, 0x20, 0x20],
            ..Default::default()
        };

        let base_row = 2u32;
        let n_rows = 550u32;
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            let sid_bold = wb.styles.intern(s_bold.clone());
            let sid_accent = wb.styles.intern(s_accent.clone());
            let sid_warn = wb.styles.intern(s_warn.clone());
            let sids = [0u16, sid_bold, sid_accent, sid_warn];
            let sh = wb.sheet_mut(0);
            sh.set(base_row, 0, Cell { value: Value::Text("Key".into()), formula: None });
            sh.set(base_row, 1, Cell { value: Value::Text("Name".into()), formula: None });
            sh.set(base_row, 2, Cell { value: Value::Text("Formula".into()), formula: None });
            for i in 1..=n_rows {
                let r = base_row + i;
                let key_val = (n_rows + 1 - i) as f64;
                sh.set(r, 0, Cell { value: Value::Number(key_val), formula: None });
                sh.set(
                    r,
                    1,
                    Cell {
                        value: Value::Text(format!("item-{i}").into()),
                        formula: None,
                    },
                );
                sh.set(
                    r,
                    2,
                    Cell {
                        value: Value::Number(key_val * 2.0),
                        formula: Some(format!("=A{}*2", r + 1).into()),
                    },
                );
                let sid = sids[(i as usize) % sids.len()];
                if sid != 0 {
                    sh.set_style(r, 0, sid);
                    sh.set_style(r, 1, sid);
                }
            }
        });

        // Precondition: guest starts clean / receipt-covered before Host's remote styled sort.
        assert!(guest.only_shared_cell_edits());
        let guest_gen_before = guest.doc_gen;

        let rect = (base_row, 0, base_row + n_rows, 2);
        let op = Operation::Rows {
            col: 0,
            asc: true,
            detect_header: true,
        };
        let changes = op.plan(host.wb.sheet(0), 0, rect);
        host.finish_reorder(&op, changes, None, (0, 0, 0));

        // Drive live SortPermutation replication to Guest (uses SortStyles palette + batch apply_remote_sort).
        until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value(base_row + 1, 0) == Value::Number(1.0)
                && g.wb.sheet(0).value(base_row + n_rows, 0) == Value::Number(n_rows as f64)
        });

        assert!(guest.wb.dirty);
        assert!(guest.doc_gen > guest_gen_before);
        assert_eq!(
            guest.doc.collab.shared_cell_generation,
            Some((guest.doc_uid, guest.doc_gen)),
            "remote styled sort on a receipt-covered guest must preserve shared_cell_generation"
        );

        // Bit-for-bit cell, formula, and style parity across all 550 rows × 3 cols.
        let h_sh = host.wb.sheet(0);
        let g_sh = guest.wb.sheet(0);
        for r in base_row..=(base_row + n_rows) {
            for c in 0..=2u32 {
                assert_eq!(
                    g_sh.get(r, c).map(|v| v.into_owned()),
                    h_sh.get(r, c).map(|v| v.into_owned()),
                    "cell mismatch at ({r}, {c})"
                );
                assert_eq!(
                    guest.wb.styles.get(g_sh.style_of(r, c)),
                    host.wb.styles.get(h_sh.style_of(r, c)),
                    "style mismatch at ({r}, {c})"
                );
            }
        }
    }

    #[test]
    fn h11_dedup_undo_redo_recomputes_filter_hidden_rows() {
        let _env = crate::test_env::TestEnv::new("h11-dedup-undo-filter");
        let ctx = eframe::egui::Context::default();
        let mut app = super::SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Kind".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Amt".into()), formula: None });
            for (r, (k, a)) in [
                (1, ("keep", 1.0)),
                (2, ("drop", 10.0)),
                (3, ("keep", 1.0)),
                (4, ("keep", 2.0)),
            ] {
                sh.set(r, 0, Cell { value: Value::Text(k.into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Number(a), formula: None });
            }
            let mut f = sheetcore::sort_filter::Filter::new(0, 0, 4, 1);
            f.allows.insert(0, ["keep".to_string()].into_iter().collect());
            sh.filter = Some(f);
        }
        app.recalc_filter_hidden();
        assert_eq!(app.wb.sheet(0).hidden_rows.intervals(), &[(2, 2)]);

        // Dedup removes duplicate ("keep", 1.0) at row 3, shifting ("keep", 2.0) to row 3 and clearing row 4 -> hidden_rows becomes {2, 4}.
        app.run_reorder(
            (0, 0, 4, 1),
            Operation::Dedup {
                cols: vec![0, 1],
                header: true,
                total_data_rows: 4,
            },
        );
        assert_eq!(app.wb.sheet(0).hidden_rows.intervals(), &[(2, 2), (4, 4)]);

        // Undo must restore BOTH cells AND `hidden_rows = {2}` (unhiding row 4).
        assert!(app.apply_undo(false), "undo dedup: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(4, 0), Value::Text("keep".into()));
        assert_eq!(app.wb.sheet(0).hidden_rows.intervals(), &[(2, 2)]);

        // Redo must re-hide cleared row 4 (`hidden_rows = {2, 4}`).
        assert!(app.apply_undo(true), "redo dedup: {}", app.status);
        assert_eq!(app.wb.sheet(0).value(4, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).hidden_rows.intervals(), &[(2, 2), (4, 4)]);
    }

    #[test]
    fn protected_sort_moves_only_unlocked_or_granted_cells() {
        use sheetcore::data_tools::SortKey;
        use sheetcore::protection::{ProtectedRange, SheetProtection};
        let _env = crate::test_env::TestEnv::new("protected-sort-locked-cells");
        let mut app = super::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let unlocked = app.wb.styles.intern(CellStyle { locked: false, ..Default::default() });
        for (r, v) in [(1, 30.), (2, 10.), (3, 20.)] {
            app.wb.sheet_mut(0).set(r, 0, Cell { value: Value::Number(v), formula: None });
        }
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("Amount".into()), formula: None });
        let mut prot = SheetProtection::default();
        prot.perms.sort = true;
        app.wb.sheet_mut(0).protection = Some(prot);
        let multi = || Operation::Multi {
            keys: vec![SortKey::text(0, true)],
            header: true,
            horizontal: false,
            styles: None,
            cf_book: None,
        };
        let rows = || Operation::Rows { col: 0, asc: true, detect_header: true };
        for op in [multi(), rows()] {
            app.run_reorder((0, 0, 3, 0), op);
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(30.));
            assert!(app.status.contains("锁定"), "{}", app.status);
        }
        assert_eq!(app.undo.depth(), (0, 0));

        // A header that stays in place may remain locked.
        for r in 1..=3 {
            app.wb.sheet_mut(0).set_style(r, 0, unlocked);
        }
        app.run_reorder((0, 0, 3, 0), multi());
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(10.));
        assert!(app.apply_undo(false), "{}", app.status);

        // Unlocking a protected range by password opens the same cells.
        for r in 1..=3 {
            app.wb.sheet_mut(0).set_style(r, 0, 0);
        }
        app.wb.sheet_mut(0).protected_ranges.push(ProtectedRange::new("Data", vec![(1, 0, 3, 0)], "pw"));
        app.run_reorder((0, 0, 3, 0), rows());
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(30.));
        app.request_protected_range_unlock(0, "Data", "pw").expect("unlock range");
        app.run_reorder((0, 0, 3, 0), rows());
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(10.));
    }

    #[test]
    fn h12_sort_dedup_protection_op_range_grant_and_format_guards() {
        use sheetcore::data_tools::SortKey;
        use sheetcore::protection::{ProtPerms, ProtectedRange, SheetProtection};

        let _env = crate::test_env::TestEnv::new("h12-reorder-protection");
        let ctx = eframe::egui::Context::default();
        let mut app = super::SheetApp::new_with_context(&ctx, None);
        let unlocked = app.wb.styles.intern(CellStyle {
            locked: false,
            ..Default::default()
        });
        let unlocked_bold = app.wb.styles.intern(CellStyle {
            locked: false,
            bold: true,
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            // Horizontal sort range A1:C1 (unlocked)
            sh.set(0, 0, Cell { value: Value::Number(3.0), formula: None });
            sh.set(0, 1, Cell { value: Value::Number(1.0), formula: None });
            sh.set(0, 2, Cell { value: Value::Number(2.0), formula: None });
            for c in 0..=2u32 {
                sh.set_style(0, c, unlocked);
            }
            // Multi-sort range A3:A5 (unlocked)
            sh.set(2, 0, Cell { value: Value::Number(30.0), formula: None });
            sh.set(3, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(4, 0, Cell { value: Value::Number(20.0), formula: None });
            for r in 2..=4u32 {
                sh.set_style(r, 0, unlocked);
            }
            // Protect sheet with `sort = false`
            sh.protection = Some(SheetProtection {
                sheet: true,
                perms: ProtPerms {
                    sort: false,
                    ..Default::default()
                },
                ..Default::default()
            });
        }

        // 1. `Operation::Columns` and `Operation::Multi` MUST enforce `ProtOp::Sort` even on unlocked cells.
        app.run_reorder((0, 0, 0, 2), Operation::Columns { row: 0, asc: true });
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(3.0));
        app.run_reorder(
            (2, 0, 4, 0),
            Operation::Multi {
                keys: vec![SortKey::text(0, true)],
                header: false,
                horizontal: false,
                styles: None,
                cf_book: None,
            },
        );
        assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(30.0));

        // Enabling `sort = true` allows both `Columns` and `Multi`.
        app.wb.sheet_mut(0).protection.as_mut().unwrap().perms.sort = true;
        app.run_reorder((0, 0, 0, 2), Operation::Columns { row: 0, asc: true });
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0));
        app.run_reorder(
            (2, 0, 4, 0),
            Operation::Multi {
                keys: vec![SortKey::text(0, true)],
                header: false,
                horizontal: false,
                styles: None,
                cf_book: None,
            },
        );
        assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(10.0));

        // 2. Password-granted `ProtectedRange` permits Dedup on locked cells inside the granted range.
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 4, Cell { value: Value::Text("X".into()), formula: None });
            sh.set(1, 4, Cell { value: Value::Text("X".into()), formula: None });
            sh.set(2, 4, Cell { value: Value::Text("Y".into()), formula: None });
            // Default style 0 (locked = true), protected by password range E1:E3.
            sh.protected_ranges.push(ProtectedRange::new(
                "GrantE",
                vec![(0, 4, 2, 4)],
                "pw123",
            ));
            sh.protection = Some(SheetProtection {
                sheet: true,
                perms: ProtPerms {
                    format_cells: true,
                    format_rows: true,
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        // Before unlocking password range -> rejected.
        app.run_reorder(
            (0, 4, 2, 4),
            Operation::Dedup {
                cols: vec![4],
                header: false,
                total_data_rows: 3,
            },
        );
        assert_eq!(app.wb.sheet(0).value(2, 4), Value::Text("Y".into()));
        // After unlocking password range -> succeeds!
        app.request_protected_range_unlock(0, "GrantE", "pw123")
            .expect("unlock range");
        app.run_reorder(
            (0, 4, 2, 4),
            Operation::Dedup {
                cols: vec![4],
                header: false,
                total_data_rows: 3,
            },
        );
        assert_eq!(app.wb.sheet(0).value(1, 4), Value::Text("Y".into()));
        assert_eq!(app.wb.sheet(0).value(2, 4), Value::Empty);

        // 3. Dedup enforces `ProtOp::FormatCells` when styles change across unlocked rows,
        //    and `ProtOp::FormatRows` when `hidden_rows_user` intersects `rect`.
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 6, Cell { value: Value::Text("A".into()), formula: None });
            sh.set(1, 6, Cell { value: Value::Text("A".into()), formula: None });
            sh.set(2, 6, Cell { value: Value::Text("B".into()), formula: None });
            sh.set_style(0, 6, unlocked);
            sh.set_style(1, 6, unlocked);
            sh.set_style(2, 6, unlocked_bold);
            sh.protection = Some(SheetProtection {
                sheet: true,
                perms: ProtPerms {
                    format_cells: false,
                    format_rows: true,
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        app.run_reorder(
            (0, 6, 2, 6),
            Operation::Dedup {
                cols: vec![6],
                header: false,
                total_data_rows: 3,
            },
        );
        assert_eq!(
            app.wb.sheet(0).value(2, 6),
            Value::Text("B".into()),
            "Dedup changing cell styles must reject when FormatCells is denied"
        );

        // Now allow FormatCells, deny FormatRows, and manually hide row 1 inside G1:G3.
        {
            let sh = app.wb.sheet_mut(0);
            sh.protection.as_mut().unwrap().perms.format_cells = true;
            sh.protection.as_mut().unwrap().perms.format_rows = false;
            sh.hidden_rows_user.insert(1);
        }
        app.run_reorder(
            (0, 6, 2, 6),
            Operation::Dedup {
                cols: vec![6],
                header: false,
                total_data_rows: 3,
            },
        );
        assert_eq!(
            app.wb.sheet(0).value(2, 6),
            Value::Text("B".into()),
            "Dedup intersecting hidden_rows_user must reject when FormatRows is denied"
        );
    }

    #[test]
    fn m8_shared_sort_merged_header_and_remote_sort_recalcs_filter_hidden() {
        let env = crate::test_env::TestEnv::new("m8-shared-sort-merged-header-and-filter");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            let sh = wb.sheet_mut(0);
            // Table with 2-row merged group header (D1:E1 merged + D2:E2 leaf headers) and data rows D3:E5
            sh.set(0, 3, Cell { value: Value::Text("GroupHeader".into()), formula: None });
            sh.merges.push((0, 3, 0, 4));
            sh.set(1, 3, Cell { value: Value::Text("Key".into()), formula: None });
            sh.set(1, 4, Cell { value: Value::Text("Name".into()), formula: None });
            for (r, (k, v)) in [(2, (30.0, "c")), (3, (10.0, "a")), (4, (20.0, "b"))] {
                sh.set(r, 3, Cell { value: Value::Number(k), formula: None });
                sh.set(r, 4, Cell { value: Value::Text(v.into()), formula: None });
            }
            // Filtered table at G1:H4 (col 6 allows "keep") + SUBTOTAL in H6
            sh.set(0, 6, Cell { value: Value::Text("Tag".into()), formula: None });
            sh.set(0, 7, Cell { value: Value::Text("Val".into()), formula: None });
            for (r, (tag, v)) in [(1, ("keep", 10.0)), (2, ("drop", 20.0)), (3, ("keep", 30.0))] {
                sh.set(r, 6, Cell { value: Value::Text(tag.into()), formula: None });
                sh.set(r, 7, Cell { value: Value::Number(v), formula: None });
            }
            sh.set(5, 7, Cell { value: Value::Number(40.0), formula: Some("=SUBTOTAL(109,H2:H4)".into()) });
            let mut f = sheetcore::sort_filter::Filter::new(0, 6, 3, 7);
            f.allows.insert(6, ["keep".to_string()].into_iter().collect());
            sh.filter = Some(f);
            let hidden = wb.sheet(0).filtered_rows(&wb.styles, wb.date_system);
            wb.sheet_mut(0).hidden_rows = hidden;
        });

        // 1. Guest shared sort on merged-header table D1:E5 passes post-header-skip rect (2,3,4,4)
        //    so Host `validate_sort_region` accepts it cleanly without hitting merge (0,3,0,4).
        guest.run_reorder(
            (0, 3, 4, 4),
            Operation::Rows {
                col: 3,
                asc: true,
                detect_header: true,
            },
        );
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).value(2, 3) == Value::Number(10.0)
                && g.wb.sheet(0).value(2, 3) == Value::Number(10.0)
                && g.wb.sheet(0).value(4, 3) == Value::Number(30.0)
        });

        // 2. Host legacy sort (`apply_remote_sort` on Guest) on filtered G1:H4 recomputes Guest's `hidden_rows` & SUBTOTAL!
        //    Sorting col 6 ascending puts ("drop", 20) at row 1, ("keep", 10) at row 2, ("keep", 30) at row 3 -> hidden_rows moves {2} -> {1}.
        host.send_legacy_sort_for_test((0, 6, 3, 7), 6, true);
        until(&mut host, &mut guest, |_, g| {
            g.wb.sheet(0).value(1, 6) == Value::Text("drop".into())
                && g.wb.sheet(0).hidden_rows.intervals() == [(1, 1)]
                && g.wb.sheet(0).value(5, 7) == Value::Number(40.0)
        });
    }

    #[test]
    fn h8_sort_all_variants_require_sort_perm_and_unlocked_cells_and_reject_midflight_protection() {
        use super::SheetApp;
        use sheetcore::data_tools;
        use sheetcore::protection::{ProtectedRange, SheetProtection};
        use sheetcore::style::CellStyle;

        let _env = crate::test_env::TestEnv::new("h8-sort-dual-protection-and-midflight");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let unlocked = app.wb.styles.intern(CellStyle {
            locked: false,
            ..Default::default()
        });

        // 1) Operation::Rows, Operation::Multi (vertical + horizontal), and Operation::Columns
        //    must ALL require BOTH ProtOp::Sort AND zero locked cells in moved_rect.
        let seed_2x2 = |app: &mut SheetApp| {
            let sh = app.wb.sheet_mut(0);
            sh.protection = None;
            sh.protected_ranges.clear();
            sh.set(0, 0, Cell { value: Value::Number(30.0), formula: None });
            sh.set(0, 1, Cell { value: Value::Number(10.0), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(20.0), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(40.0), formula: None });
            sh.set_style_rect(0, 0, 1, 1, unlocked);
        };

        // 1a) Unlocked cells, Sort=false -> ALL 4 sort shapes reject.
        seed_2x2(&mut app);
        let mut no_sort = SheetProtection::default();
        no_sort.perms.sort = false;
        app.wb.sheet_mut(0).protection = Some(no_sort);

        app.run_reorder((0, 0, 1, 1), Operation::Rows { col: 0, asc: true, detect_header: false });
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(30.0), "Rows Sort=false");
        app.run_reorder((0, 0, 1, 1), Operation::Columns { row: 0, asc: true });
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(30.0), "Columns Sort=false");
        app.run_reorder(
            (0, 0, 1, 1),
            Operation::Multi {
                keys: vec![data_tools::SortKey::text(0, true)],
                header: false,
                horizontal: false,
                styles: None,
                cf_book: None,
            },
        );
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(30.0), "Multi vert Sort=false");
        app.run_reorder(
            (0, 0, 1, 1),
            Operation::Multi {
                keys: vec![data_tools::SortKey::text(0, true)],
                header: false,
                horizontal: true,
                styles: None,
                cf_book: None,
            },
        );
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(30.0), "Multi horiz Sort=false");

        // 1b) Sort=true, one locked cell (1, 1) inside region -> ALL 4 sort shapes reject!
        let mut allow_sort = SheetProtection::default();
        allow_sort.perms.sort = true;
        app.wb.sheet_mut(0).set_style(1, 1, 0); // locked!
        app.wb.sheet_mut(0).protection = Some(allow_sort.clone());

        app.run_reorder((0, 0, 1, 1), Operation::Rows { col: 0, asc: true, detect_header: false });
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(30.0), "Rows locked cell");
        app.run_reorder((0, 0, 1, 1), Operation::Columns { row: 0, asc: true });
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(30.0), "Columns locked cell");
        app.run_reorder(
            (0, 0, 1, 1),
            Operation::Multi {
                keys: vec![data_tools::SortKey::text(0, true)],
                header: false,
                horizontal: false,
                styles: None,
                cf_book: None,
            },
        );
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(30.0), "Multi vert locked cell");
        app.run_reorder(
            (0, 0, 1, 1),
            Operation::Multi {
                keys: vec![data_tools::SortKey::text(0, true)],
                header: false,
                horizontal: true,
                styles: None,
                cf_book: None,
            },
        );
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(30.0), "Multi horiz locked cell");

        // 1c) Sort=true + unlocked ProtectedRange covering row 1 (A2:B2, so even after Columns swaps
        //     col 0 and col 1 the moved locked cell remains inside the unlocked range) -> ALL SUCCEED!
        let pr = ProtectedRange::new("SortUnlocked", vec![(1, 0, 1, 1)], "pw");
        let sid = app.wb.sheet(0).identity;
        app.wb.sheet_mut(0).protected_ranges.push(pr.clone());
        app.doc.analysis.range_grants.push((app.doc_uid, sid, pr));

        app.run_reorder((0, 0, 1, 1), Operation::Columns { row: 0, asc: true });
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0), "Columns with PR grant");
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(30.0));

        app.run_reorder((0, 0, 1, 1), Operation::Rows { col: 1, asc: true, detect_header: false });
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(20.0), "Rows with PR grant");

        app.run_reorder(
            (0, 0, 1, 1),
            Operation::Multi {
                keys: vec![data_tools::SortKey::text(0, false)],
                header: false,
                horizontal: true,
                styles: None,
                cf_book: None,
            },
        );
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(40.0), "Multi horiz with PR grant");

        // 2) Async TOCTOU: start >20k-cell sort while Sort=true & unlocked, then revoke Sort=false
        //    before `poll_reorder` commits -> `poll_reorder` MUST reject cleanly with zero mutation!
        let mut app2 = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let u2 = app2.wb.styles.intern(CellStyle { locked: false, ..Default::default() });
        {
            let sh = app2.wb.sheet_mut(0);
            sh.set_col_style(0, u2);
            sh.set(0, 0, Cell { value: Value::Number(99.0), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(1.0), formula: None });
            sh.protection = Some(allow_sort);
        }
        app2.sort_region((0, 0, 20_005, 0), 0, true);
        assert!(app2.tasks.reorder.is_some(), "must take async reorder path");
        // Tighten protection mid-flight before the background worker finishes committing.
        app2.wb.sheet_mut(0).protection.as_mut().unwrap().perms.sort = false;
        let start = std::time::Instant::now();
        while app2.tasks.reorder.is_some() {
            app2.poll_reorder();
            assert!(start.elapsed().as_secs() < 30);
            std::thread::yield_now();
        }
        assert_eq!(
            app2.wb.sheet(0).value(0, 0),
            Value::Number(99.0),
            "mid-flight protection tightening must abort async reorder commit"
        );
        assert_eq!(app2.wb.sheet(0).value(1, 0), Value::Number(1.0));
        assert_eq!(app2.undo.depth(), (0, 0));
    }

    #[test]
    fn m16_validate_remote_sort_request_enforces_sort_perm_locked_cells_and_peer_grants() {
        use sheetcore::protection::{ProtectedRange, SheetProtection};
        let _env = crate::test_env::TestEnv::new("m16-validate-remote-sort");
        let mut host = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let unlocked = host
            .wb
            .styles
            .intern(CellStyle { locked: false, ..Default::default() });
        {
            let sh = host.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(20.0), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set_style(0, 0, unlocked);
            sh.set_style(1, 0, 0); // locked!
        }

        // Unprotected sheet -> allowed.
        assert!(host.validate_remote_sort_request(2, 0, (0, 0, 1, 0)).is_ok());

        // Missing sheet -> rejected.
        assert!(host.validate_remote_sort_request(2, 99, (0, 0, 1, 0)).is_err());

        // Protected sheet with Sort=false -> rejected even on unlocked cell.
        let mut no_sort = SheetProtection::default();
        no_sort.perms.sort = false;
        host.wb.sheet_mut(0).protection = Some(no_sort);
        assert!(host.validate_remote_sort_request(2, 0, (0, 0, 0, 0)).is_err());

        // Protected sheet with Sort=true -> unlocked sub-rect allowed, locked cell rejected.
        let mut allow_sort = SheetProtection::default();
        allow_sort.perms.sort = true;
        host.wb.sheet_mut(0).protection = Some(allow_sort);
        assert!(host.validate_remote_sort_request(2, 0, (0, 0, 0, 0)).is_ok());
        assert!(host.validate_remote_sort_request(2, 0, (0, 0, 1, 0)).is_err());

        // ProtectedRange unlocked only for site 2 -> site 2 allowed, site 3 still rejected.
        let pr = ProtectedRange::new("Guest2Sort", vec![(1, 0, 1, 0)], "pw");
        let sid = host.wb.sheet(0).identity;
        host.wb.sheet_mut(0).protected_ranges.push(pr.clone());
        host.doc.collab.peer_range_grants.insert((2, sid), vec![pr]);
        assert!(host.validate_remote_sort_request(2, 0, (0, 0, 1, 0)).is_ok());
        assert!(host.validate_remote_sort_request(3, 0, (0, 0, 1, 0)).is_err());
    }
}

#[cfg(test)]
#[test]
fn unchanged_or_empty_note_draft_cannot_replace_the_hosts_new_text() {
    use crate::note_editor_dialog::{
        NoteDialogAction, NoteDialogTarget, apply_note_dialog_actions,
    };
    let env = crate::test_env::TestEnv::new("note-pair");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = eframe::egui::Context::default();
    ctx.set_fonts(crate::font_defs());
    let k = sheetcore::CellRef::new(0, 0);
    let body = |a: &crate::SheetApp| a.wb.sheet(0).notes.get(&k).map(|n| n.text.clone());
    for (old, thread, remote, edit) in [
        (true, false, true, false),
        (true, true, true, false),
        (false, false, true, false),
        (true, false, true, true),
        (true, false, false, true),
    ] {
        let (mut h, mut g) = sort_apps_with_baseline(&env, |_| {});
        for a in [&mut h, &mut g] {
            a.workspace.show_start = false;
            a.workspace.has_open_workbook = true;
            a.sel = (0, 0);
            a.sel_end = a.sel;
        }
        let wait = |h: &mut crate::SheetApp, g: &mut crate::SheetApp, expected: &str| {
            let start = std::time::Instant::now();
            let mut matches = 0;
            while matches < 5 {
                h.drain_collab_outbox_frame();
                g.drain_collab_outbox_frame();
                h.poll_net();
                g.poll_net();
                if body(h).as_deref() == Some(expected) && body(g).as_deref() == Some(expected) {
                    matches += 1;
                } else {
                    matches = 0;
                }
                assert!(
                    start.elapsed() < std::time::Duration::from_secs(10),
                    "{} / {}",
                    h.status,
                    g.status
                );
                std::thread::sleep(std::time::Duration::from_millis(3));
            }
        };
        if old {
            assert!(
                g.set_comment_cell(0, 0, 0, "old", Some("Guest"), thread)
                    .unwrap()
            );
            wait(&mut h, &mut g, "old");
        }
        g.open_note_editor_at_direct(Some(&ctx), None);
        let draft = g.dialogs.note.note_edit.as_ref().unwrap().2.clone();
        assert_eq!(draft, if old { "old" } else { "" });
        if remote {
            assert!(
                h.set_comment_cell(0, 0, 0, "new", Some("Host"), thread)
                    .unwrap()
            );
            wait(&mut h, &mut g, "new");
        }
        let before = g.undo.depth();
        let text = if edit { "my edits".into() } else { draft };
        if let Some((_, _, buffer)) = &mut g.dialogs.note.note_edit {
            buffer.clone_from(&text);
            apply_note_dialog_actions(
                &mut *g,
                None,
                NoteDialogTarget {
                    sheet_idx: 0,
                    row: 0,
                    col: 0,
                },
                vec![NoteDialogAction::CommitNote {
                    text,
                    apply: true,
                    step_dir: None,
                }],
            );
        } else {
            assert!(remote && !edit);
        }
        let expected = if remote { "new" } else { "my edits" };
        wait(&mut h, &mut g, expected);
        if remote {
            assert_eq!(g.undo.depth(), before);
            if edit {
                assert!(
                    g.dialogs
                        .note
                        .note_edit
                        .as_ref()
                        .is_some_and(|(_, _, s)| s == "my edits")
                );
            }
        }
        let path = env.path(&format!("note-{old}-{thread}-{remote}-{edit}.xlsx"));
        sheetcore::xlsx::save(&path, &h.wb).unwrap();
        let disk = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(disk.sheet(0).notes.get(&k).unwrap().text, expected);
        g.leave_session();
        h.leave_session();
    }
}

#[cfg(test)]
#[path = "data_reorder/m4x_11.rs"]
mod m4x_11;
