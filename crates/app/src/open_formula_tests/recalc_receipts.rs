//! Deliver real worker results in a controlled order. Inspect raw caches before reopening.
use crate::test_env::FixtureSheets as _;
use super::{COMPLETED, FORCE_FULL, MANUAL, TIMES_TWO, frame, settle, start_open, write_fixture};
use crate::test_env::TestEnv;
use eframe::egui::{self, Event, Key, Modifiers};
use sheetcore::{Cell, Value, Workbook, formula, xlinks, xlsx};
use std::{
    path::Path,
    sync::mpsc::{self, Receiver, Sender},
    time::{Duration, Instant},
};

pub(crate) fn wait_step(start: Instant) {
    assert!(
        start.elapsed() < Duration::from_secs(30),
        "waiting for the application's receipt"
    );
    std::thread::sleep(Duration::from_millis(3));
}

// Replace the mailbox before receiving the real completion; do not unset the task's
// pending flag, manufacture a result, hold a worker or install process-global hooks.
pub(crate) fn wait_without_delivering<T>(slot: &mut Receiver<T>) -> (Sender<T>, T) {
    let (tx, empty) = mpsc::channel();
    let real = std::mem::replace(slot, empty);
    let receipt = real
        .recv_timeout(Duration::from_secs(30))
        .expect("worker receipt");
    (tx, receipt)
}

pub(crate) fn deliver<T>((tx, receipt): (Sender<T>, T)) {
    assert!(
        tx.send(receipt).is_ok(),
        "owner dropped the controlled receiver"
    );
}

// Check the actual first-sheet cache, independent of recalculation on open.
// The test files contain only ordinary numeric values at the requested positions.
pub(crate) fn assert_cache(path: &Path, expected: &[(&str, f64)]) {
    use quick_xml::{Reader, events::Event as Xml};
    let xml =
        String::from_utf8(xlsx::read_part(path, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
    let mut reader = Reader::from_str(&xml);
    let mut target = None;
    let mut hits = vec![0; expected.len()];
    loop {
        match reader.read_event().unwrap() {
            Xml::Start(e) if e.local_name().as_ref() == "c" => {
                let address = e.try_get_attribute("r").unwrap().unwrap();
                target = expected
                    .iter()
                    .position(|(id, _)| *id == address.value.as_ref());
            }
            Xml::Start(e) if e.local_name().as_ref() == "v" => {
                if let Some(i) = target {
                    let value = reader.read_text(e.name()).unwrap();
                    let n = value.parse::<f64>().unwrap_or_else(|_| {
                        panic!("non-numeric XLSX cache for {}: {value:?}", expected[i].0)
                    });
                    assert_eq!(n, expected[i].1, "raw XLSX cache for {}", expected[i].0);
                    hits[i] += 1;
                }
            }
            Xml::End(e) if e.local_name().as_ref() == "c" => target = None,
            Xml::Eof => break,
            _ => {}
        }
    }
    for (i, count) in hits.into_iter().enumerate() {
        assert_eq!(
            count, 1,
            "missing or duplicate cached value for {}",
            expected[i].0
        );
    }
}

#[cfg(test)]
pub(crate) fn edit(app: &mut crate::SheetApp, sheet: usize, row: u32, col: u32, text: &str) {
    app.sheet_idx = sheet;
    app.sel = (row, col);
    app.sel_end = app.sel;
    app.begin_edit(Some(text.into()));
    assert!(app.editing.is_some());
    assert!(app.commit_edit(None), "{}", app.status);
    assert!(app.editing.is_none(), "{}", app.status);
}

#[cfg(test)]
fn disable_automatic_writes(app: &mut crate::SheetApp) {
    app.app.autosave = false;
    app.app.prefs.backup_enabled = false;
    app.doc.collab.auto_share = false;
}

#[cfg(test)]
pub(crate) fn finish_calculation(app: &mut crate::SheetApp, ctx: &egui::Context) {
    let start = Instant::now();
    loop {
        app.poll_silent_recalc();
        app.start_silent_recalc(ctx);
        if !app.tasks.recalc_pending()
            && app.doc.calc.bg_recalc_rx.is_none()
            && app.doc.calc.bg_deps_rx.is_none()
            && !app.doc.calc.deps_pending
        {
            // Completion flags are audited separately under #132.
            eprintln!(
                "idle: pending_flag={} full_on_load={}",
                app.wb.calc_pending,
                app.wb.needs_full_calc_on_load()
            );
            return;
        }
        wait_step(start);
    }
}

#[cfg(test)]
pub(crate) fn offline_open(path: &Path) -> (Box<crate::SheetApp>, egui::Context) {
    let (mut app, ctx) = start_open(path);
    disable_automatic_writes(&mut app);
    settle(&mut app, &ctx, path);
    assert!(app.net.is_none() && !app.workspace.show_start);
    (app, ctx)
}

fn number(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

fn computed(f: &str, cache: f64) -> Cell {
    Cell {
        value: Value::Number(cache),
        formula: Some(f.into()),
    }
}

fn key(key: Key, pressed: bool) -> Event {
    let modifiers = if key == Key::S {
        Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        }
    } else {
        Modifiers::NONE
    };
    Event::Key {
        key,
        physical_key: Some(key),
        pressed,
        repeat: false,
        modifiers,
    }
}

#[cfg(test)]
pub(crate) fn finish_save(app: &mut crate::SheetApp, ctx: &egui::Context, path: &Path) {
    let start = Instant::now();
    while app.has_pending_save() {
        frame(app, ctx, vec![]);
        wait_step(start);
    }
    assert_eq!(app.wb.path.as_deref(), Some(path), "{}", app.status);
    assert!(!app.wb.dirty, "{}", app.status);
}

#[test]
fn silent_recalc_and_paste_keep_the_entire_concurrent_input_set() {
    let env = TestEnv::new("m2-silent-paste");
    env.sc("SC_AUTO_SHARE", "0");
    let mut seed = Workbook::new_blank();
    let s = seed.fixture_sheet_mut(0);
    s.set(0, 0, number(7.));
    s.set(0, 3, computed("=A1*2", 14.));
    s.set(0, 4, computed("=D1+1", 15.));
    for r in 0..1501 {
        s.set(r, 6, computed("=$F$1+1", 1.));
    }
    formula::recalc_all_force(&mut seed);

    for n in [64usize, 65, 256, 2_000, 2_001] {
        for order in ["before", "after", "none"] {
            let path = env.path(&format!("paste-{n}-{order}.xlsx"));
            xlsx::save_atomic(&path, &seed).unwrap();
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let mut app = crate::SheetApp::new_with_context(&ctx, None);
            disable_automatic_writes(&mut app);
            app.workspace.has_open_workbook = true;
            app.workspace.show_start = false;
            app.wb = xlsx::load(&path).unwrap();
            app.doc.calc.deps = formula::deps::Deps::build_after_recalc(&app.wb).into();
            app.doc.calc.deps_built = true;
            assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(14.));

            edit(&mut app, 0, 0, 5, "1");
            let start = Instant::now();
            while app.doc.calc.bg_recalc_rx.is_none() {
                app.start_silent_recalc(&ctx);
                assert!(
                    app.tasks.recalc_pending(),
                    "fixture did not request a worker"
                );
                wait_step(start);
            }
            // Deliberately do not poll until both commits finish.
            if order == "before" {
                edit(&mut app, 0, 2, 7, "5");
            }
            app.sel = (0, 0);
            app.sel_end = app.sel;
            app.clip_paste(false, Some("23\n".repeat(n)));
            assert_eq!(app.wb.sheet(0).value(n as u32 - 1, 0), Value::Number(23.));
            if order == "after" {
                edit(&mut app, 0, 2, 7, "5");
            }
            let expected_h3 = if order == "none" {
                Value::Empty
            } else {
                Value::Number(5.)
            };
            let check = |w: &Workbook| {
                let s = w.sheet(0);
                assert_eq!(s.value(0, 0), Value::Number(23.), "{order}/{n}: A1");
                assert_eq!(s.value(0, 3), Value::Number(46.), "{order}/{n}: D1");
                assert_eq!(s.value(0, 4), Value::Number(47.), "{order}/{n}: E1");
                assert_eq!(s.value(2, 7), expected_h3, "{order}/{n}: H3");
                assert_eq!(s.formula_of(0, 3), Some("=A1*2"));
                assert_eq!(s.formula_of(0, 4), Some("=D1+1"));
            };
            // Automatic mode may delay, but it must not publish an unmarked stale answer.
            if !app.tasks.recalc_pending()
                && !app.wb.calc_pending
                && app.doc.calc.bg_recalc_rx.is_none()
            {
                check(&app.wb);
            }
            finish_calculation(&mut app, &ctx);
            check(&app.wb);
            assert_eq!(app.wb.sheet(0).value(1500, 6), Value::Number(2.));
            app.save(false);
            assert!(app.has_pending_save(), "{}", app.status);
            finish_save(&mut app, &ctx, &path);
            if n == 65 && order != "none" {
                env.retain_xlsx(&format!("121-{order}"), &path);
            }
            assert_cache(
                &path,
                &[("A1", 23.), ("D1", 46.), ("E1", 47.), ("G1501", 2.)],
            );
            let mut cached = xlsx::load(&path).unwrap();
            check(&cached);
            formula::recalc_all_force(&mut cached);
            check(&cached);
            drop(app);
            if n == 65 && order == "before" {
                let (reopened, _) = offline_open(&path);
                check(&reopened.wb);
            }
        }
    }
}

#[test]
fn comparison_waits_for_requested_calculation_but_respects_manual_cache() {
    use crate::small_dialogs::workspace_info::{poll_compare_load, start_compare_load};
    let env = TestEnv::new("m2-compare-readiness");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = crate::SheetApp::new_with_context(&ctx, None);
    disable_automatic_writes(&mut app);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let app = &mut *app;
    let left = (app.doc_uid, app.doc_gen, app.undo.depth(), app.wb.dirty);
    for (label, calc, b, c, want_b, want_c, sentinel) in [
        ("manual", MANUAL, 1, 2, 1., 2., super::LEGACY_TEXT),
        ("complete", COMPLETED, 10, 11, 10., 11., super::LEGACY_TEXT),
        (
            "pending",
            FORCE_FULL,
            1,
            2,
            10.,
            11.,
            super::RECALCULATED_TEXT,
        ),
        (
            "missing",
            COMPLETED,
            0,
            2,
            10.,
            11.,
            super::RECALCULATED_TEXT,
        ),
        ("flagged", COMPLETED, 1, 2, 10., 11., super::LEGACY_TEXT),
    ] {
        let path = env.path(&format!("cmp-{label}.xlsx"));
        let missing = label == "missing";
        let fx = if label == "flagged" {
            r#"<f ca="1">A1*2</f>"#
        } else {
            TIMES_TWO
        };
        write_fixture(&path, calc, fx, (!missing).then_some(b), c, 1);
        let part = "xl/worksheets/sheet1.xml";
        let xml = String::from_utf8(xlsx::read_part(&path, part).unwrap()).unwrap();
        assert_eq!(xml.matches("<v>20123</v>").count(), 1);
        let xml = xml.replace("<v>20123</v>", "<v>5</v>");
        sheetcore::patch::append_entry(&path, part, xml.as_bytes()).unwrap();
        let source = std::fs::read(&path).unwrap();
        if !missing && label != "flagged" {
            env.retain_xlsx(&format!("1013-{label}"), &path);
        }
        let raw = xlsx::load(&path).unwrap();
        assert_eq!(raw.calc_manual, label == "manual");
        if label == "flagged" {
            let (_, diag) = xlsx::load_diag(&path).unwrap();
            assert!(diag.open_formula_cache.dirty_formulas.contains(&(0, 0, 1)));
        }
        assert_eq!(raw.calc_pending, label == "pending" || missing);
        if !missing {
            assert_eq!(raw.sheet(0).value(0, 1), Value::Number(f64::from(b)));
        }
        let previous = app
            .doc
            .compare
            .compare
            .as_ref()
            .and_then(|(w, _, _)| w.path.clone());
        let ask = app.dialogs.security.file_passwords.asker(
            app.doc_uid,
            crate::file_password::Reader::Compare,
            None,
        );
        start_compare_load(
            &mut app.doc.compare,
            &mut app.status,
            path.clone(),
            ask,
            None,
        );
        let start = Instant::now();
        while app.doc.compare.loading.is_some() {
            assert_eq!(
                app.doc
                    .compare
                    .compare
                    .as_ref()
                    .and_then(|(w, _, _)| w.path.clone()),
                previous
            );
            poll_compare_load(&mut app.doc.compare, &mut app.caches, &mut app.status);
            wait_step(start);
        }
        assert!(
            app.status.contains("只读") || app.status.contains("read-only"),
            "{}",
            app.status
        );
        for _ in 0..2 {
            let texts = frame(app, &ctx, vec![]);
            let (right, si, _) = app
                .doc
                .compare
                .compare
                .as_ref()
                .expect("comparison not published");
            assert_eq!(right.path.as_deref(), Some(path.as_path()));
            assert_eq!(*si, 0);
            assert_eq!(right.calc_manual, label == "manual");
            assert!(!right.calc_pending);
            assert_eq!(right.sheet(*si).value(0, 1), Value::Number(want_b));
            assert_eq!(right.sheet(*si).value(0, 2), Value::Number(want_c));
            assert_eq!(right.display_cell(*si, 0, 3), sentinel);
            assert!(
                texts.iter().any(|s| s == sentinel),
                "{label}: right-side witness missing"
            );
        }
        assert_eq!(
            std::fs::read(&path).unwrap(),
            source,
            "comparison must not edit the file"
        );
        assert_eq!(
            (app.doc_uid, app.doc_gen, app.undo.depth(), app.wb.dirty),
            left
        );
    }

    // An offline source is a legitimate view-only input, but a cached result
    // cannot stand in for a missing operand in the automatic comparison.
    let previous = app.doc.compare.compare.as_ref().unwrap().0.path.clone();
    let path = env.path("missing-input.xls");
    let mut external = Workbook::new_blank();
    external.path = Some(path.clone());
    external.links.push(xlinks::ExternalBook {
        index: 1,
        target: "rates.xls".into(),
        sheets: vec!["Rates".into()],
        ..Default::default()
    });
    external.sheets[0].set(0, 0, computed("='[rates.xls]Rates'!$A$1", 42.));
    external.sheets[0].set(0, 1, computed("=A1+1", 43.));
    external.sheets[0].set(0, 2, Cell { value: Value::Number(12.25), formula: None });
    external.sheets[0].set(0, 3, computed("=B1+C1", 55.25));
    external.mark_recalc_synced();
    sheetcore::xls_write::write(&path, &external).unwrap();
    let (book, diag) = xlsx::load_diag(&path).unwrap();
    assert!(xlsx::is_preserved_biff_reference_warning(&book, &diag));
    assert!(diag.open_formula_cache.uses_biff_external_operand);
    assert!(diag.open_formula_cache.offline_biff_inputs.is_empty());
    let source = std::fs::read(&path).unwrap();
    let ask = app.dialogs.security.file_passwords.asker(
        app.doc_uid,
        crate::file_password::Reader::Compare,
        None,
    );
    start_compare_load(
        &mut app.doc.compare,
        &mut app.status,
        path.clone(),
        ask,
        None,
    );
    let start = Instant::now();
    while app.doc.compare.loading.is_some() {
        poll_compare_load(&mut app.doc.compare, &mut app.caches, &mut app.status);
        wait_step(start);
    }
    assert!(app.status.contains("缺少公式输入"), "{}", app.status);
    assert_eq!(app.doc.compare.compare.as_ref().unwrap().0.path, previous);
    assert_eq!(std::fs::read(&path).unwrap(), source);
    assert_eq!(
        (app.doc_uid, app.doc_gen, app.undo.depth(), app.wb.dirty),
        left
    );

    // The same preserved-reference warning allows a comparison if the source
    // supplied its own offline rate. Change a local input to invalidate calcId.
    let path = env.path("with-input.xls");
    sheetcore::xls_write::write(&path, &external).unwrap();
    super::add_offline_rate(&path);
    let (mut retained, _) = xlsx::load_diag(&path).unwrap();
    retained.sheets[0].set(0, 2, Cell { value: Value::Number(14.25), formula: None });
    xlsx::save_atomic(&path, &retained).unwrap();
    let (book, diag) = xlsx::load_diag(&path).unwrap();
    assert!(xlsx::is_preserved_biff_reference_warning(&book, &diag));
    assert!(!diag.open_formula_cache.offline_biff_inputs.is_empty());
    assert_eq!(book.sheet(0).value(0, 3), Value::Number(55.25));
    let source = std::fs::read(&path).unwrap();
    let ask = app.dialogs.security.file_passwords.asker(
        app.doc_uid, crate::file_password::Reader::Compare, None,
    );
    start_compare_load(&mut app.doc.compare, &mut app.status, path.clone(), ask, None);
    let start = Instant::now();
    while app.doc.compare.loading.is_some() {
        poll_compare_load(&mut app.doc.compare, &mut app.caches, &mut app.status);
        wait_step(start);
    }
    let right = &app.doc.compare.compare.as_ref().unwrap().0;
    assert_eq!(right.path.as_ref(), Some(&path), "{}", app.status);
    assert!(!right.calc_pending);
    assert_eq!(right.sheet(0).value(0, 0), Value::Number(42.));
    assert_eq!(right.sheet(0).value(0, 3), Value::Number(57.25));
    assert_eq!(std::fs::read(&path).unwrap(), source);
    assert_eq!(
        (app.doc_uid, app.doc_gen, app.undo.depth(), app.wb.dirty),
        left
    );
}

const LINK: &str = "=[1]Sheet1!A1";

#[cfg(test)]
fn prices(a: &Path, b: &Path) {
    for (dir, amount) in [(a, 418.), (b, 926.)] {
        std::fs::create_dir_all(dir).unwrap();
        let mut wb = Workbook::new_blank();
        wb.fixture_sheet_mut(0).name = "Sheet1".into();
        wb.fixture_sheet_mut(0).set(0, 0, number(amount));
        xlsx::save_atomic(&dir.join("prices.xlsx"), &wb).unwrap();
    }
    let mut invoice = Workbook::new_blank();
    let mut link = xlinks::ExternalBook {
        index: 1,
        target: "prices.xlsx".into(),
        sheets: vec!["Sheet1".into()],
        ..Default::default()
    };
    xlinks::sync_link_from_workbook(&mut link, &xlsx::load(&a.join("prices.xlsx")).unwrap());
    invoice.links.push(link);
    invoice.fixture_sheet_mut(0).set(0, 0, computed(LINK, 418.));
    invoice.mark_recalc_synced();
    xlsx::save_atomic(&a.join("invoice.xlsx"), &invoice).unwrap();
}

fn assert_source(wb: &Workbook, original: &Path, phase: &str, check_unforced_cache: bool) {
    assert_eq!(wb.links.len(), 1);
    let link = &wb.links[0];
    let actual = xlinks::resolve_link_path(wb, link).expect("link lost");
    assert_eq!(
        actual.canonicalize().unwrap(),
        original.canonicalize().unwrap(),
        "{phase}"
    );
    let cached = formula::eval_formula(wb, 0, LINK);
    eprintln!(
        "{phase}: target={} A1={:?} link={cached:?}",
        link.target,
        wb.sheet(0).value(0, 0),
    );
    if check_unforced_cache {
        assert_eq!(
            wb.sheet(0).value(0, 0),
            Value::Number(418.),
            "{phase} cached formula"
        );
        assert!(
            matches!(cached, formula::FValue::Number(x) if x == 418.),
            "{phase} link cache"
        );
    }
    // Never correct the live caches as part of this assertion.
    let mut explicitly_refreshed = wb.clone();
    assert_eq!(xlinks::refresh(&mut explicitly_refreshed).ok, 1);
    assert!(
        matches!(
            formula::eval_formula(&explicitly_refreshed, 0, LINK),
            formula::FValue::Number(x) if x == 418.
        ),
        "{phase} explicit refresh"
    );
}

fn assert_saved_source(path: &Path, original: &Path, relative: &str, phase: &str, caches: bool) {
    let xml = String::from_utf8(
        xlsx::read_part(path, "xl/externalLinks/_rels/externalLink1.xml.rels").unwrap(),
    )
    .unwrap();
    assert!(
        xml.contains(&format!(r#"Target="{relative}""#)),
        "{phase}: {xml}"
    );
    if caches {
        assert_cache(path, &[("A1", 418.)]);
    }
    let saved = xlsx::load(path).unwrap();
    assert_source(&saved, original, phase, caches);
}

// Actual egui input and command dispatch, isolated from receipt polling.
// The ordinary full App::update loop consumes all delivered receipts below.
#[cfg(test)]
fn dispatch(app: &mut crate::SheetApp, ctx: &egui::Context, k: Key) {
    let mut taken = false;
    let input = egui::RawInput {
        events: vec![key(k, true), key(k, false)],
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1440., 900.),
        )),
        ..Default::default()
    };
    let _ = ctx.run(input, |ctx| {
        if !taken {
            if k == Key::F9 {
                app.handle_keys(ctx);
            } else {
                assert!(app.handle_command_keys(ctx));
            }
            taken = true;
        }
    });
    assert!(taken);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Order {
    F9First,
    SaveFirst,
    Together,
    NoF9,
    F9AfterSave,
}

#[cfg(test)]
fn save_interleave(order: Order, same_dir: bool, joint_184: bool) {
    let env = TestEnv::new("m2-save-as-origin");
    env.sc("SC_AUTO_SHARE", "0");
    let (a, b) = (env.path("A"), env.path("B"));
    prices(&a, &b);
    let original = a.join("prices.xlsx");
    let source = a.join("invoice.xlsx");
    let target = if same_dir {
        a.join("copy.xlsx")
    } else {
        b.join("copy.xlsx")
    };
    let relative = if same_dir {
        "prices.xlsx"
    } else {
        "../A/prices.xlsx"
    };
    let (mut app, ctx) = offline_open(&source);
    assert_source(&app.wb, &original, "before F12", true);
    assert!(!app.wb.dirty);
    env.sc("SC_SAVE_AS", target.to_str().unwrap());

    dispatch(&mut app, &ctx, Key::F12);
    let mut save = Some(wait_without_delivering(
        &mut app.tasks.saving.as_mut().expect("F12 did not start").rx,
    ));
    assert_eq!(app.wb.path.as_deref(), Some(source.as_path()));
    let first = xlsx::load(&target).unwrap();
    let capture_key = if joint_184 {
        None
    } else {
        match (order, same_dir) {
            (Order::SaveFirst, false) => Some("late"),
            (Order::SaveFirst, true) => Some("same"),
            (Order::NoF9, false) => Some("none"),
            _ => None,
        }
    };
    if let Some(key) = capture_key {
        env.retain_xlsx(&format!("1627-{key}-first"), &target);
    }
    assert_eq!(first.sheet(0).value(2, 0), Value::Empty);
    assert_saved_source(&target, &original, relative, "first disk", true);
    drop(first);

    let start_f9 = |a: &mut crate::SheetApp| {
        dispatch(a, &ctx, Key::F9);
        assert!(a.tasks.busy && a.tasks.recalc_cancel.is_some());
        let msg = wait_without_delivering(a.tasks.open_rx.as_mut().unwrap());
        assert!(matches!(&msg.1, crate::OpenMsg::RecalcedWb(..)));
        msg
    };
    let before = app.doc.calc.recalc_epoch_bumps;
    let mut f9 = match order {
        Order::NoF9 | Order::F9AfterSave => None,
        _ => Some(start_f9(&mut app)),
    };
    if order == Order::F9First {
        deliver(f9.take().unwrap());
        frame(&mut app, &ctx, vec![]);
        assert!(!app.tasks.busy && app.tasks.saving.is_some());
        assert_eq!(app.wb.path.as_deref(), Some(source.as_path()));
    }
    if order == Order::Together {
        deliver(f9.take().unwrap());
    }
    deliver(save.take().unwrap());
    frame(&mut app, &ctx, vec![]);
    assert!(app.tasks.saving.is_none(), "{:?} {}", order, app.status);
    assert_eq!(app.wb.path.as_deref(), Some(target.as_path()));
    assert_eq!(app.tasks.busy, order == Order::SaveFirst, "{order:?}");
    assert_source(&app.wb, &original, "save receipt", joint_184 || same_dir);

    if order == Order::F9AfterSave {
        f9 = Some(start_f9(&mut app));
    }
    if let Some(msg) = f9 {
        deliver(msg);
        frame(&mut app, &ctx, vec![]);
    }
    settle(&mut app, &ctx, &target);
    assert!(!app.wb.dirty);
    if order != Order::NoF9 {
        assert_ne!(
            app.doc.calc.recalc_epoch_bumps, before,
            "F9 was silently dropped"
        );
    }
    // #1627 tests persisted targets. A correct target with a wrong *automatic*
    // cache is a separate regression (#184); see the optional joint case.
    let check_cache = same_dir || joint_184;
    let in_memory = app.wb.clone();
    app.sel = (2, 0);
    app.sel_end = app.sel;
    frame(&mut app, &ctx, vec![Event::Text("7".into())]);
    frame(&mut app, &ctx, vec![key(Key::Enter, true)]);
    frame(&mut app, &ctx, vec![key(Key::Enter, false)]);
    assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(7.));
    assert!(app.wb.dirty);
    frame(&mut app, &ctx, vec![key(Key::S, true)]);
    frame(&mut app, &ctx, vec![key(Key::S, false)]);
    finish_save(&mut app, &ctx, &target);
    if let Some(key) = capture_key {
        env.retain_xlsx(&format!("1627-{key}-second"), &target);
    }
    assert_cache(&target, &[("A3", 7.)]);
    let second = xlsx::load(&target).unwrap();
    assert_eq!(second.sheet(0).value(2, 0), Value::Number(7.));
    drop(app);
    let (reopened, _) = offline_open(&target);
    // Complete both physical saves and open before the first late-receipt assertion.
    assert_saved_source(&target, &original, relative, "second disk", check_cache);
    assert_source(&in_memory, &original, "after both receipts", check_cache);
    assert_source(&reopened.wb, &original, "app reopen", check_cache);
    assert_eq!(reopened.wb.sheet(0).value(2, 0), Value::Number(7.));
    assert_eq!(
        xlsx::load(&source).unwrap().sheet(0).value(2, 0),
        Value::Empty
    );
}

#[test]
fn f9_delivered_after_save_as_cannot_undo_the_new_relative_link() {
    save_interleave(Order::SaveFirst, false, false);
}

#[test]
fn f9_save_as_order_and_directory_controls_retain_the_original_source() {
    for order in [
        Order::NoF9,
        Order::F9First,
        Order::Together,
        Order::F9AfterSave,
    ] {
        save_interleave(order, false, false);
    }
    save_interleave(Order::SaveFirst, true, false);
}

// 仅针对保留 BIFF8 包、不能无损重写相对来源的方案。

#[test]
fn saved_link_and_automatic_caches_keep_the_same_source_in_every_receipt_order() {
    for order in [Order::NoF9, Order::SaveFirst, Order::F9First, Order::Together, Order::F9AfterSave] {
        // Existing third switch also verifies unforced caches, without generating another test pack.
        save_interleave(order, false, true);
    }
    save_interleave(Order::SaveFirst, true, true);
}

#[test]
fn opening_an_invoice_never_substitutes_an_unrelated_source_with_the_same_name() {
    use std::fs;
    let env = TestEnv::new("m3-link-preserve-source");
    env.sc("SC_AUTO_SHARE", "0");
    for (slot, nested) in [("peer", false), ("child", true)] {
        let root = env.path(slot);
        let a = root.join("A");
        let b = root.join("B");
        let other = if nested { b.join("imports") } else { b.clone() };
        prices(&a,&other);
        let original = a.join("prices.xlsx");
        let decoy = other.join("prices.xlsx");
        let source = a.join("invoice.xlsx");
        let dest = b.join("copy.xlsx");
        let source_before = fs::read(&source).unwrap();
        let a_before = fs::read(&original).unwrap();
        let other_before = fs::read(&decoy).unwrap();
        let book = xlsx::load(&source).unwrap();
        xlsx::save_atomic(&dest,&book).unwrap();
        assert_saved_source(&dest,&original,"../A/prices.xlsx","raw copy",true);

        // Two independent reads. The core exercise cannot change what the UI will read.
        let mut private = xlsx::load(&dest).unwrap();
        let (report, changed, skipped) = xlinks::refresh_auto_safe(&mut private);
        let (mut app,ctx) = offline_open(&dest);
        let opened = app.wb.clone();
        app.sel = (2,0);
        app.sel_end = app.sel;
        frame(&mut app,&ctx,vec![Event::Text("7".into())]);
        frame(&mut app,&ctx,vec![key(Key::Enter,true),key(Key::Enter,false)]);
        assert_eq!(app.wb.sheet(0).value(2,0), Value::Number(7.));
        frame(&mut app,&ctx,vec![key(Key::S,true),key(Key::S,false)]);
        finish_save(&mut app,&ctx,&dest);
        drop(app);
        let (again,_) = offline_open(&dest);

        eprintln!("{slot} auto ok={} changed={} skipped={} initial={:?}, reopen={:?}",
            report.ok,changed.len(),skipped,opened.sheet(0).value(0,0),again.wb.sheet(0).value(0,0));
        assert_eq!((report.ok,changed.len(),skipped),(0,0,1),"{slot}");
        assert_eq!(private.links[0].cache.get(&(0,0,0)),Some(&Value::Number(418.)));
        assert_source(&opened,&original,"fresh client",true);
        assert_saved_source(&dest,&original,"../A/prices.xlsx","after edit",true);
        assert_cache(&dest,&[("A1",418.),("A3",7.)]);
        assert_source(&again.wb,&original,"reopened after Ctrl+S",true);
        assert_eq!(again.wb.sheet(0).value(2,0), Value::Number(7.));
        assert_eq!(fs::read(&source).unwrap(),source_before);
        assert_eq!(fs::read(&original).unwrap(),a_before);
        assert_eq!(fs::read(&decoy).unwrap(),other_before);
    }
}

#[test]
fn exact_relative_subdirectory_auto_refresh_updates_only_the_named_workbook() {
    let env = TestEnv::new("m3-link-exact-source");
    env.sc("SC_AUTO_SHARE","0");
    let base=env.path("copies");
    let orig=base.join("incoming");
    prices(&orig,&base);
    let invoice=base.join("report.xlsx");
    let own=orig.join("prices.xlsx");
    let source=orig.join("invoice.xlsx");
    xlsx::save_atomic(&invoice,&xlsx::load(&source).unwrap()).unwrap();
    use crate::test_env::FixtureSheets;
    let mut next=Workbook::new_blank();
    next.fixture_sheet_mut(0).name="Sheet1".into();
    next.fixture_sheet_mut(0).set(0,0,number(731.));
    xlsx::save_atomic(&own,&next).unwrap();
    let mut package=xlsx::load(&invoice).unwrap();
    assert_eq!(package.links[0].target,"incoming/prices.xlsx");
    assert_eq!(package.sheet(0).value(0,0),Value::Number(418.));
    let (report,changed,skipped)=xlinks::refresh_auto_safe(&mut package);
    assert_eq!((report.ok,changed.len(),skipped),(1,1,0));
    assert_eq!(package.links[0].cache.get(&(0,0,0)),Some(&Value::Number(731.)));
    let (app,_ctx)=offline_open(&invoice);
    assert_eq!(app.wb.sheet(0).value(0,0),Value::Number(731.));
    assert_eq!(app.wb.links[0].cache.get(&(0,0,0)),Some(&Value::Number(731.)));
    assert_cache(&invoice,&[("A1",418.)]); // opening has not saved the changed amount
}
