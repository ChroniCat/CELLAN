use crate::test_env::FixtureSheets as _;
use super::peer_equality_b3_tests::connect_room;
use crate::{
    SheetApp,
    open_formula_tests::recalc_receipts::{
        assert_cache, deliver, edit, wait_step, wait_without_delivering,
    },
    test_env::TestEnv,
};
use eframe::egui;
use sheetcore::{Cell, Sheet, Value, Workbook, formula, xlsx};
use std::time::Instant;

fn drive(app: &mut SheetApp, ctx: &egui::Context) {
    app.poll_silent_recalc();
    app.poll_net_frame(ctx);
    app.poll_save();
    app.poll_audit_async();
    app.start_silent_recalc(ctx);
}

fn idle(app: &SheetApp) -> bool {
    app.doc.calc.bg_recalc_rx.is_none()
        && !app.tasks.recalc_pending()
        && !app.doc.calc.deps_pending
        && app.doc.calc.bg_deps_rx.is_none()
}

// Wait for actual observations, never infer delivery from a fixed sleep.
fn until(
    host: &mut SheetApp,
    guest: &mut SheetApp,
    ctx: &egui::Context,
    condition: impl Fn(&SheetApp, &SheetApp) -> bool,
) {
    let start = Instant::now();
    loop {
        drive(host, ctx);
        drive(guest, ctx);
        if condition(host, guest) {
            break;
        }
        wait_step(start);
    }
    assert!(host.net.as_ref().is_some_and(|n| n.hosting && n.is_live()));
    assert!(
        guest
            .net
            .as_ref()
            .is_some_and(|n| !n.hosting && n.is_live())
    );
    assert!(
        guest.doc.collab.joined_doc && !guest.doc.collab.room_lost && !guest.doc.collab.in_snapshot
    );
}

fn seed() -> Workbook {
    let mut w = Workbook::new_blank();
    w.sheets.push(Sheet::new("Other"));
    let s = w.fixture_sheet_mut(0);
    s.set(
        0,
        6,
        Cell {
            value: Value::Number(5.),
            formula: None,
        },
    );
    for r in 0..1350 {
        let (value, formula) = if r <= 250 {
            (Value::Number(6.), Some("=G1+1".into()))
        } else {
            (Value::Number(f64::from(r)), None)
        };
        s.set(r, 7, Cell { value, formula });
    }
    s.set(
        0,
        9,
        Cell {
            value: Value::Number(9.),
            formula: Some("=SUM(A1:A2)+9".into()),
        },
    );
    w
}

fn has_sequence(w: &Workbook) -> bool {
    w.sheet(0)
        .formula_of(0, 0)
        .is_some_and(|f| f.contains("SEQUENCE(2)"))
}

fn values(w: &Workbook) -> [Value; 5] {
    let s = w.sheet(0);
    [
        s.value(0, 0),
        s.value(1, 0),
        s.value(0, 9),
        s.value(0, 6),
        s.value(250, 7),
    ]
}

fn during_save(second_si: Option<usize>, calculate_before_second_edit: bool) {
    let env = TestEnv::new("m2-shared-recalc-save");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("host.xlsx");
    xlsx::save_atomic(&path, &seed()).unwrap();
    let ctx = egui::Context::default();
    let (mut h, mut g, _) =
        connect_room(xlsx::load(&path).unwrap(), "host.xlsx", Some(path.clone()));
    for app in [&mut h, &mut g] {
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.app.prefs.backup_enabled = false;
        app.app.prefs.user_name = app.app.my_name.clone();
    }
    until(&mut h, &mut g, &ctx, |h, g| {
        idle(h) && idle(g) && !h.has_pending_save()
    });
    assert_eq!(h.wb.path.as_deref(), Some(path.as_path()));
    assert!(h.wb.sheet(0).len() > 1200);
    assert_eq!(h.wb.sheet(0).value(0, 9), Value::Number(9.));

    // The save command commits G1, capturing its unsettled dependents in the first file.
    // Keep only the completed receipt, never fake a peer, a revision or a dirty seed.
    h.sel = (0, 6);
    h.sel_end = h.sel;
    h.begin_edit(Some("70".into()));
    h.save(false);
    assert!(
        h.editing.is_none() && h.tasks.save_recalculating,
        "{}",
        h.status
    );
    let save = wait_without_delivering(&mut h.tasks.saving.as_mut().expect("first save").rx);
    assert!(save.1.is_ok() && !h.tasks.save_recalc_in_progress());
    assert_cache(&path, &[("G1", 70.), ("H251", 71.), ("J1", 9.)]);
    let first = xlsx::load(&path).unwrap();
    if second_si == Some(0) && !calculate_before_second_edit {
        env.retain_xlsx("1632-start", &path);
    }
    assert_eq!(first.sheet(0).value(0, 0), Value::Empty);
    assert_eq!(first.sheet(0).value(1, 0), Value::Empty);
    assert_eq!(first.sheet(0).value(0, 3), Value::Empty);
    assert_eq!(first.sheet(1).value(0, 3), Value::Empty);
    drop(first);

    edit(&mut h, 0, 0, 0, "=SEQUENCE(2)");
    assert!(has_sequence(&h.wb));
    let expected = [1., 2., 12., 70., 71.].map(Value::Number);
    if calculate_before_second_edit {
        // Slow edit control: finish the initial spill while the first save is still in flight.
        // Do not require the independent H251 value until the save receipt arrives.
        until(&mut h, &mut g, &ctx, |h, _| {
            idle(h) && values(&h.wb)[..3] == expected[..3]
        });
        assert!(h.tasks.saving.is_some());
    }
    if let Some(si) = second_si {
        edit(&mut h, si, 0, 3, "42");
    }
    assert!(h.tasks.saving.is_some() && h.wb.dirty);
    deliver(save);
    // Before scheduling more silent work, receive the original save in this branch.
    h.poll_save();
    assert!(h.tasks.saving.is_none() && h.wb.dirty, "{}", h.status);
    until(&mut h, &mut g, &ctx, |h, g| {
        idle(h)
            && idle(g)
            && has_sequence(&g.wb)
            && g.wb.sheet(0).value(0, 6) == Value::Number(70.)
            && second_si.is_none_or(|si| g.wb.sheet(si).value(0, 3) == Value::Number(42.))
    });
    let before_second_save = values(&h.wb);
    let guest_values = values(&g.wb);
    let still_pending = h.wb.calc_pending;
    let mut control = h.wb.clone();
    formula::recalc_all_force(&mut control);
    assert_eq!(values(&control), expected);
    h.save(false);
    assert!(h.has_pending_save(), "{}", h.status);
    until(&mut h, &mut g, &ctx, |h, g| {
        !h.has_pending_save() && idle(h) && idle(g)
    });
    assert!(!h.wb.dirty, "{}", h.status);
    let disk = xlsx::load(&path).unwrap();
    if second_si == Some(0) && !calculate_before_second_edit {
        env.retain_xlsx("1632-next", &path);
    }
    eprintln!(
        "second={second_si:?} calc_first={calculate_before_second_edit} host={before_second_save:?} guest={guest_values:?} file={:?}",
        values(&disk),
    );
    let copy = env.path("reopen-offline.xlsx");
    std::fs::copy(&path, &copy).unwrap();
    let mut fresh = SheetApp::new_with_context(&ctx, None);
    fresh.app.autosave = false;
    fresh.app.prefs.backup_enabled = false;
    fresh.doc.collab.auto_share = false;
    fresh.open_path_plain(copy.clone());
    let start = Instant::now();
    loop {
        fresh.poll_open();
        fresh.poll_silent_recalc();
        fresh.poll_audit_async();
        fresh.start_silent_recalc(&ctx);
        if fresh.tasks.open_rx.is_none() && fresh.tasks.open_aux_rx.is_none() && idle(&fresh) {
            break;
        }
        wait_step(start);
    }
    assert!(fresh.net.is_none());
    assert_eq!(fresh.wb.path.as_deref(), Some(copy.as_path()));
    assert_eq!(values(&fresh.wb), expected, "recalculated reopen only");
    // Correctness must already be visible, independently of any automatic repair on open.
    assert_cache(
        &path,
        &[
            ("A1", 1.),
            ("A2", 2.),
            ("J1", 12.),
            ("G1", 70.),
            ("H251", 71.),
        ],
    );
    assert_eq!(guest_values, expected);
    assert_eq!(
        before_second_save, expected,
        "stale host before second save"
    );
    eprintln!("completion flag before second save (#132): {still_pending}");
    for w in [&h.wb, &g.wb, &disk, &fresh.wb] {
        assert!(has_sequence(w));
        assert_eq!(values(w), expected);
        assert_eq!(w.sheet(0).formula_of(0, 9), Some("=SUM(A1:A2)+9"));
        for si in [0, 1] {
            let d1 = if Some(si) == second_si {
                Value::Number(42.)
            } else {
                Value::Empty
            };
            assert_eq!(w.sheet(si).value(0, 3), d1);
        }
    }
}

#[test]
fn host_keeps_uncomputed_spill_when_same_sheet_edit_follows_save() {
    during_save(Some(0), false);
}

#[test]
fn host_spill_during_save_has_order_single_and_other_sheet_controls() {
    during_save(None, false);
    during_save(Some(1), false);
    during_save(Some(0), true);
}
