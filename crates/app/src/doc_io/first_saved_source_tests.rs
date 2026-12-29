//! App::update + actions, no desktop events. Tests use only TestEnv and SC_SAVE_AS.

use crate::{
    HEAD_H, HEAD_W, SheetApp, doc_session::TabSlot,
    open_formula_tests::recalc_receipts::{assert_cache, deliver, offline_open, wait_step, wait_without_delivering},
    test_env::TestEnv,
};
use eframe::egui::{self, Event, Key, Modifiers, Pos2};
use sheetcore::{Value, Workbook, xlinks, xlsx};
use std::{fs, path::Path, time::Instant};

fn frame(a: &mut SheetApp, c: &egui::Context, events: Vec<Event>) {
    let modifiers = events.iter().find_map(|e| match e {
        Event::Key { pressed: true, modifiers, .. } => Some(*modifiers),
        _ => None,
    }).unwrap_or_default();
    let input = egui::RawInput {
        events, modifiers,
        screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(2340.,1020.))),
        ..Default::default()
    };
    let mut native = eframe::Frame::_new_kittest();
    let _ = c.run(input, |ctx| eframe::App::update(a, ctx, &mut native));
    assert!(a.net.is_none());
}

fn settle(a: &mut SheetApp, c: &egui::Context) {
    let start = Instant::now();
    let mut idle = 0;
    while idle < 4 {
        frame(a, c, vec![]);
        if !a.tasks.busy && !a.has_pending_save() && a.tasks.open_rx.is_none()
            && a.tasks.open_aux_rx.is_none() && a.doc.calc.bg_recalc_rx.is_none()
            && !a.tasks.recalc_pending() {
            idle += 1;
        } else {
            idle = 0;
        }
        wait_step(start);
    }
}

fn press(a: &mut SheetApp, c: &egui::Context, key: Key) {
    let ctrl = matches!(key, Key::S | Key::W | Key::N);
    for pressed in [true, false] {
        frame(a, c, vec![Event::Key {
            key, physical_key: Some(key), pressed, repeat: false,
            modifiers: Modifiers { ctrl, command: ctrl, ..Default::default() },
        }]);
    }
}

fn click(a: &mut SheetApp, c: &egui::Context, pos: Pos2) {
    for pressed in [true, false] {
        frame(a, c, vec![Event::PointerMoved(pos), Event::PointerButton {
            pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE,
        }]);
    }
}

fn cell(a: &mut SheetApp, c: &egui::Context, at: u32) {
    let (x, y) = a.view_axes();
    let p = a.interaction.last_pane + egui::vec2(
        HEAD_W + x.pos(at) + 0.5*x.size(at), HEAD_H + y.pos(at) + 0.5*y.size(at),
    );
    click(a, c, p);
}

fn tab(a: &mut SheetApp, c: &egui::Context, uid: u64) {
    frame(a, c, vec![]);
    let r = c.read_response(egui::Id::new(("wps_doctab", uid))).unwrap().rect;
    click(a, c, egui::pos2(r.left() + 24., r.center().y));
    settle(a, c);
    assert_eq!(a.doc_uid, uid);
}

fn amount(a: &mut SheetApp, c: &egui::Context, value: u32) {
    cell(a, c, 0);
    assert_eq!(a.sel, (0, 0));
    frame(a, c, vec![Event::Text(value.to_string())]);
    press(a, c, Key::Enter);
    settle(a, c);
    assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(value as f64));
}

fn bound(w: &Workbook, source: &Path) -> bool {
    let [link] = w.links.as_slice() else { return false; };
    xlinks::resolve_link_path(w, link).and_then(|p| p.canonicalize().ok())
        == Some(source.canonicalize().unwrap())
}

fn verify(w: &Workbook, source: &Path) {
    assert_eq!(w.links.len(), 1);
    assert_eq!(w.sheet(0).value(1, 1), Value::Number(42.));
    assert_eq!(w.links[0].cache.get(&(0,0,0)), Some(&Value::Number(42.)));
    assert!(w.sheet(0).formula_of(1,1).is_some());
    assert!(bound(w, source), "after save: {}", w.links[0].target);
}

#[derive(Debug, Copy, Clone, PartialEq)]
enum Order { Direct, ReturnFirst, Presaved, ParkedReceipt }
fn run(order: Order) {
    let env = TestEnv::new("m3-first-save-source");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("Summary.xlsx");
    let src = env.path("Ledger.xlsx");
    env.sc("SC_SAVE_AS", src.to_str().unwrap());
    xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
    let (mut a, c) = offline_open(&path);
    let report = a.doc_uid;
    press(&mut a, &c, Key::N);
    settle(&mut a, &c);
    assert!(a.wb.path.is_none());
    let source = a.doc_uid;
    amount(&mut a, &c, 42);
    tab(&mut a, &c, report);
    cell(&mut a, &c, 1);
    assert_eq!(a.sel, (1,1));
    frame(&mut a, &c, vec![Event::Text("=".into())]);
    settle(&mut a, &c);
    tab(&mut a, &c, source);
    assert!(a.editing.is_some());
    cell(&mut a, &c, 0);
    press(&mut a, &c, Key::Enter);
    settle(&mut a, &c);
    assert_eq!(a.doc_uid, report);
    assert_eq!(a.wb.sheet(0).value(1,1), Value::Number(42.));
    let key = (report, a.wb.links[0].index);
    assert_eq!(a.app.xlink_tab_uids.get(&key), Some(&source));
    if order == Order::Presaved {
        press(&mut a, &c, Key::S);
        settle(&mut a, &c);
        assert_cache(&path, &[("B2",42.)]);
    }
    tab(&mut a, &c, source);
    // Only this test holds back an actual worker completion, so the parked branch is deterministic.
    if order == Order::ParkedReceipt {
        crate::doc_io::save::resume_deferred_media_save(
            &mut *a, true, Some(xlsx::SaveTarget::new_file(&src).unwrap()),
        );
        let receipt = wait_without_delivering(&mut a.tasks.saving.as_mut().unwrap().rx);
        a.switch_tab(0);
        assert_eq!(a.doc_uid, report);
        deliver(receipt);
        let start = Instant::now();
        while matches!(&a.workspace.tabs[1], TabSlot::Parked(b) if b.core.tasks.saving.is_some()) {
            frame(&mut a, &c, vec![]);
            wait_step(start);
        }
    } else {
        press(&mut a, &c, Key::S);
        settle(&mut a, &c);
        assert_eq!(a.wb.path.as_deref(), Some(src.as_path()));
        assert!(!a.wb.dirty);
        if order == Order::ReturnFirst {
            tab(&mut a, &c, report);
            tab(&mut a, &c, source);
        }
    }
    let receipt_bound = if a.doc_uid == report {
        bound(&a.wb, &src)
    } else {
        let TabSlot::Parked(doc) = &a.workspace.tabs[0] else { panic!() };
        bound(&doc.core.wb, &src)
    };
    let original = fs::read(&src).unwrap();
    assert_cache(&src, &[("A1",42.)]);
    if order == Order::ParkedReceipt {
        a.request_close_tab(1);
    } else {
        press(&mut a, &c, Key::W);
    }
    settle(&mut a, &c);
    assert_eq!((a.workspace.tabs.len(), a.doc_uid), (1,report));
    press(&mut a, &c, Key::N);
    settle(&mut a, &c);
    let other = a.doc_uid;
    assert_ne!(source, other);
    assert!(a.wb.path.is_none());
    amount(&mut a, &c, 777);
    tab(&mut a, &c, report);
    let captured = a.wb.clone();
    let current = a.app.xlink_tab_uids.get(&key).copied();
    press(&mut a, &c, Key::S);
    settle(&mut a, &c);
    assert!(!a.wb.dirty, "{}", a.status);
    let raw = xlsx::load(&path).unwrap();
    drop(a);
    let (new_app, _) = offline_open(&path);
    eprintln!("{order:?} on receipt {receipt_bound} live {:?} raw {:?} reopened {:?}",
        captured.sheet(0).value(1,1), raw.sheet(0).value(1,1), new_app.wb.sheet(0).value(1,1));
    assert_eq!(fs::read(&src).unwrap(), original);
    assert_cache(&path, &[("B2",42.)]);
    for w in [&captured, &raw, &new_app.wb] { verify(w, &src); }
    assert_ne!(current, Some(other));
    assert!(receipt_bound, "dependent must know the source before the latter closes");
}

#[test]
fn closing_before_return_does_not_rebind_the_source_to_another_unsaved_tab() {
    run(Order::Direct);
}

#[test]
fn returning_before_close_keeps_the_original_ledger() {
    run(Order::ReturnFirst);
}

#[test]
fn previously_saved_report_gets_the_newly_bound_path() {
    run(Order::Presaved);
}

#[test]
fn parked_source_receipt_reaches_its_active_dependent() {
    run(Order::ParkedReceipt);
}
