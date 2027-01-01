//! Random edits, saves and changes of host in a shared room. Every member has to end up with the
//! same workbook as the file.
use super::*;
use sheetcore::model::Cell;
use sheetcore::{Value, Workbook};
use std::time::{Duration, Instant};
use crate::document_tests::{app, book, review_183_poll_until};
use sheetcore::structural::Structural;
use std::fmt::Write as _;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 11) % n
    }
}

fn describe(wb: &Workbook) -> Vec<String> {
    let mut out = Vec::new();
    for sh in &wb.sheets {
        let n = &sh.name;
        out.push(format!("{n}: sheet hidden={} tab={:?} freeze={:?}", sh.is_hidden(), sh.tab_color, sh.freeze));
        let mut cells: Vec<String> = sh
            .iter()
            .filter(|(_, c)| c.formula.is_some() || c.value != Value::Empty)
            .map(|(at, c)| format!("{n}: cell {at:?} f={:?} v={:?}", c.formula, c.value))
            .collect();
        cells.sort();
        out.extend(cells);
        for r in 0..40 {
            for c in 0..12 {
                let st = wb.styles.get(sh.style_of(r, c));
                if st.bold || st.fill.is_some() {
                    out.push(format!("{n}: style {r},{c} b={} f={:?}", st.bold, st.fill));
                }
            }
        }
        let mut m: Vec<_> = sh.merges.iter().map(|m| format!("{m:?}")).collect();
        m.sort();
        out.push(format!("{n}: merges {m:?}"));
        let mut notes: Vec<_> = sh.notes.iter().map(|(k, v)| format!("{k:?}={}", v.text)).collect();
        notes.sort();
        out.push(format!("{n}: notes {notes:?}"));
        let mut line = String::new();
        for c in 0..12 {
            let _ = write!(line, "{} ", sh.cols.size(c).round());
        }
        out.push(format!("{n}: cols {line}"));
        out.push(format!("{n}: pictures {:?}", sh.pictures.iter().map(|p| (p.rect, p.name.clone())).collect::<Vec<_>>()));
        out.push(format!("{n}: charts {:?}", sh.charts.iter().map(|c| c.title.clone()).collect::<Vec<_>>()));
        out.push(format!("{n}: tables {:?}", sh.tables.iter().map(|t| (t.name.clone(), t.range)).collect::<Vec<_>>()));
        out.push(format!("{n}: filter {:?}", sh.filter.as_ref().map(|f| f.range)));
    }
    out
}

fn diff(a: &[String], b: &[String]) -> String {
    let only = |x: &[String], y: &[String]| x.iter().filter(|l| !y.contains(l)).take(6).cloned().collect::<Vec<_>>();
    format!("only-left={:#?} only-right={:#?}", only(a, b), only(b, a))
}

fn pump(apps: &mut [Box<SheetApp>]) {
    for p in apps.iter_mut() {
        p.poll_net();
        p.drain_collab_outbox_frame();
        p.sync_history();
        p.poll_save();
        p.tick_autosave(None);
    }
}

fn edit(app: &mut SheetApp, r: u32, c: u32, text: &str) {
    app.sel = (r, c);
    app.sel_end = (r, c);
    app.begin_edit(Some(text.into()));
    if !app.commit_edit(None) {
        app.cancel_edit();
    }
}

fn random_op(app: &mut SheetApp, rng: &mut Rng, pic: &std::path::Path, no: usize) -> String {
    let sheets = app.wb.sheets.len();
    if app.sheet_idx >= sheets { app.sheet_idx = 0; }
    if rng.below(5) == 0 {
        let to = rng.below(sheets as u64) as usize;
        if !app.wb.sheet(to).is_hidden() { app.activate_sheet_tab(to); }
    }
    let (r, c) = (rng.below(20) as u32, rng.below(8) as u32);
    let s = app.sheet_idx;
    let what = match rng.below(24) {
        0..=6 => { edit(app, r, c, &format!("{}", rng.below(1000))); format!("num {r},{c}") }
        7..=8 => { edit(app, r, c, &format!("t{no}")); format!("text {r},{c}") }
        9 => { edit(app, r, c, &format!("=A{}+1", 21 + rng.below(4))); format!("formula {r},{c}") }
        10 => { app.structural(Structural::InsertRows { at: r, n: 1 + rng.below(2) as u32 }); format!("insrow {r}") }
        11 => { app.structural(Structural::DeleteRows { at: r, n: 1 }); format!("delrow {r}") }
        12 => { app.structural(Structural::InsertCols { at: c, n: 1 }); format!("inscol {c}") }
        13 => { app.structural(Structural::DeleteCols { at: c, n: 1 }); format!("delcol {c}") }
        14 => { app.sel = (r, c); app.sel_end = (r + 1, c + 1); app.apply_style_xy(|st, _, _| st.bold = true); format!("bold {r},{c}") }
        15 => { app.sel = (r, c); app.sel_end = (r, c + 1); app.toggle_merge(true); format!("merge {r},{c}") }
        16 => { if sheets < 5 { app.add_sheet(); } "addsheet".into() }
        17 => { let ok = app.set_sheet_name(s, &format!("页{no}")); format!("rename {s} {ok}") }
        18 => { if sheets > 2 { app.delete_sheet(s); if app.dialogs.collab_chart_app.delete_sheet_confirm.is_some() { app.confirm_delete_sheet(); } } format!("delsheet {s} of {sheets}") }
        19 => { if sheets > 1 { app.move_sheet(s, if s == 0 { 1 } else { -1 }); } format!("movesheet {s}") }
        20 => { app.sel = (r, c); app.sel_end = (r, c); app.insert_picture_file(pic); format!("pic {r},{c}") }
        21 => { if sheets < 5 { app.duplicate_sheet(s); } format!("dupsheet {s}") }
        22 => { app.sel = (r, c); app.sel_end = (r + 2, c); app.clear_values(); format!("clear {r},{c}") }
        _ => { app.do_undo(rng.below(3) == 0); "undo".into() }
    };
    format!("s{s} {what} [{}]", app.status)
}

fn open_and_join(path: &std::path::Path, host: &mut Box<SheetApp>, name: &str) -> Box<SheetApp> {
    let (Some(addr), secret) = host.active_share_addr_and_secret() else { panic!("host listens") };
    let mut g = app();
    g.workspace.show_start = false;
    g.workspace.has_open_workbook = true;
    g.app.my_name = name.into();
    g.wb = sheetcore::xlsx::load(path).unwrap();
    g.doc.collab.shared_client_source = Some((g.doc_uid, path.to_path_buf()));
    g.dialogs.collab_chart_app.join_addr = addr;
    g.doc.collab.room_password = secret;
    g.join_shared();
    review_183_poll_until(&mut [host, &mut g], 10000, "join", |p| p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot);
    g
}

fn peer_is_connected(a: &SheetApp) -> bool {
    a.net
        .as_ref()
        .is_some_and(|n| n.hosting || (a.doc.collab.joined_doc && !a.doc.collab.room_lost))
}

fn peer_has_conflict_drafts(a: &SheetApp) -> bool {
    !a.doc.collab.cancelled_offline_drafts.is_empty()
        || a.doc.collab.cancelled_offline_drafts_dropped > 0
}

fn peer_is_quiet(a: &SheetApp) -> bool {
    a.doc.collab.outbox.is_empty()
        && a.tasks.saving.is_none()
        && !a.doc.collab.in_snapshot
        && !a.net.as_ref().is_some_and(|n| n.pending_structure())
}

fn peer_is_save_clean(a: &SheetApp) -> bool {
    !a.wb.dirty
        && a.doc.collab.delegated_save_pending.is_none()
        && a.host_receipt_covers_workbook()
}

fn peer_diag(idx: usize, a: &SheetApp) -> String {
    let role = match a.net.as_ref() {
        Some(n) if n.hosting => "host",
        Some(_) => "guest",
        None => "detached",
    };
    format!(
        "app{idx}({role}, connected={}, room_lost={}, joined={}, conflict_drafts={}, dirty={}, pending={}, covers={}, out={}, saving={}, snap={}, struct_pend={}, st={}, clock={:?}, asked={:?}, net={:?})",
        peer_is_connected(a),
        a.doc.collab.room_lost,
        a.doc.collab.joined_doc,
        peer_has_conflict_drafts(a),
        a.wb.dirty,
        a.doc.collab.delegated_save_pending.is_some(),
        a.host_receipt_covers_workbook(),
        a.doc.collab.outbox.pending_ops(),
        a.tasks.saving.is_some(),
        a.doc.collab.in_snapshot,
        a.net.as_ref().is_some_and(|n| n.pending_structure()),
        a.status,
        a.doc.collab.peer.as_ref().map(|p| p.clock),
        a.doc.collab.delegated_save_covers,
        a.net.as_ref().map(|n| (n.needed_save_watermark(), n.current_watermark_cursor())),
    )
}

fn settle_room(apps: &mut [Box<SheetApp>], need_clean: bool, timeout_secs: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut calm = 0;
    loop {
        pump(apps);
        let quiet = apps.iter().all(|a| {
            peer_is_connected(a)
                && peer_is_quiet(a)
                && (!need_clean || peer_is_save_clean(a))
        });
        calm = if quiet { calm + 1 } else { 0 };
        if calm > 25 {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(6));
    }
}

/// Separate disconnected / conflict-draft states from online pending saves and fail loudly
/// whenever any connected peer stays dirty, uncovered, or unsettled.
fn verify_connected_peers_clean(apps: &[Box<SheetApp>]) -> Result<(), String> {
    let disconnected: Vec<String> = apps
        .iter()
        .enumerate()
        .filter(|(_, a)| !peer_is_connected(a))
        .map(|(i, a)| peer_diag(i, a))
        .collect();
    if !disconnected.is_empty() {
        return Err(format!("disconnected peer(s): {disconnected:#?}"));
    }
    if !peer_is_quiet(&apps[0]) || !peer_is_save_clean(&apps[0]) {
        let all: Vec<_> = apps.iter().enumerate().map(|(i, a)| peer_diag(i, a)).collect();
        return Err(format!("host stays unsaved: {all:#?}"));
    }
    let conflict_dirty: Vec<String> = apps
        .iter()
        .enumerate()
        .filter(|(_, a)| peer_has_conflict_drafts(a) && (!peer_is_quiet(a) || !peer_is_save_clean(a)))
        .map(|(i, a)| peer_diag(i, a))
        .collect();
    let online_unclean: Vec<String> = apps
        .iter()
        .enumerate()
        .filter(|(_, a)| !peer_has_conflict_drafts(a) && (!peer_is_quiet(a) || !peer_is_save_clean(a)))
        .map(|(i, a)| peer_diag(i, a))
        .collect();
    if !conflict_dirty.is_empty() || !online_unclean.is_empty() {
        return Err(format!(
            "connected peer save/convergence failed (conflict_draft_peers={conflict_dirty:#?}, online_pending_peers={online_unclean:#?})"
        ));
    }
    Ok(())
}

fn wait_views_converged(apps: &mut [Box<SheetApp>], timeout_secs: u64) -> Result<Vec<String>, String> {
    let same = |apps: &[Box<SheetApp>]| {
        let first = describe(&apps[0].wb);
        apps[1..].iter().all(|a| describe(&a.wb) == first)
    };
    let wait = Instant::now() + Duration::from_secs(timeout_secs);
    while !same(apps) && Instant::now() < wait {
        for _ in 0..20 {
            pump(apps);
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let views: Vec<_> = apps.iter().map(|a| describe(&a.wb)).collect();
    for g in 1..apps.len() {
        if views[g] != views[0] {
            return Err(format!("host and app{g} differ {}", diff(&views[0], &views[g])));
        }
    }
    Ok(views.into_iter().next().unwrap())
}

fn run_seed(seed: u64, autosave: bool, handover: bool) -> Result<(), String> {
    let env = crate::test_env::TestEnv::new(&format!("collab-save-fuzz-{seed}"));
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let pic = env.path("p.png");
    image::RgbImage::from_pixel(12, 8, image::Rgb([200, 30, 30])).save(&pic).unwrap();
    let path = env.path("fuzz.xlsx");
    let mut wb = book(10.0);
    for r in 0..12 {
        wb.sheets[0].set(r, 1, Cell { value: Value::Number(f64::from(r)), formula: None });
    }
    wb.sheets.push(sheetcore::model::Sheet::new("Sheet2"));
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let mut host = app();
    host.workspace.show_start = false;
    host.workspace.has_open_workbook = true;
    host.app.my_name = "H".into();
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.start_host_auto(&path);
    let g1 = open_and_join(&path, &mut host, "G1");
    let g2 = open_and_join(&path, &mut host, "G2");
    let mut apps = vec![host, g1, g2];
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut log: Vec<String> = Vec::new();
    for round in 0..6 {
        assert!(apps[0].net.as_ref().unwrap().set_room_autosave(autosave));
        let autosave_only_round = autosave && round % 2 == 1;
        let dispatches_before = crate::document_tasks::save_dispatches_for_test();
        for i in 0..(3 + rng.below(6)) {
            let who = rng.below(3) as usize;
            let done = random_op(&mut apps[who], &mut rng, &pic, round * 100 + i as usize);
            log.push(format!("r{round} app{who}: {done}"));
            if rng.below(6) == 0 {
                let who = rng.below(3) as usize;
                if !autosave_only_round {
                    apps[who].save(false);
                    log.push(format!("r{round} app{who} SAVE [{}]", apps[who].status));
                }
            }
            for _ in 0..rng.below(8) {
                pump(&mut apps);
                std::thread::sleep(Duration::from_millis(rng.below(6)));
            }
        }
        let fail = |what: String, log: &[String]| Err(format!("round {round}: {what}\n{}", log.iter().rev().take(60).rev().cloned().collect::<Vec<_>>().join("\n")));
        if !settle_room(&mut apps, false, 8) {
            let st: Vec<_> = apps.iter().enumerate().map(|(i, a)| peer_diag(i, a)).collect();
            return fail(format!("never settles {st:#?}"), &log);
        }
        if let Err(msg) = wait_views_converged(&mut apps, 5) {
            return fail(msg, &log);
        }
        let who = rng.below(3) as usize;
        let who = if apps[who].wb.dirty { who } else { 0 };
        let drafts: Vec<_> = apps.iter().map(|a| a.export_cancelled_offline_drafts_tsv()).collect();
        if autosave_only_round {
            if crate::document_tasks::save_dispatches_for_test() == dispatches_before && !apps[0].wb.dirty {
                edit(&mut apps[1], 25, 9, &format!("auto_{seed}_{round}"));
                log.push(format!("r{round} app1 AUTOSAVE_SEED_EDIT [{}]", apps[1].status));
            }
            log.push(format!("r{round} AUTOSAVE_ONLY wait"));
        } else {
            apps[who].save(false);
            log.push(format!("r{round} app{who} FINAL SAVE [{}]", apps[who].status));
        }
        if !settle_room(&mut apps, true, 15) {
            let reason = match verify_connected_peers_clean(&apps) {
                Err(detail) => detail,
                Ok(()) => {
                    let st: Vec<_> = apps.iter().enumerate().map(|(i, a)| peer_diag(i, a)).collect();
                    format!("save settle timed out without steady quiet window: {st:#?}")
                }
            };
            return fail(reason, &log);
        }
        if let Err(detail) = verify_connected_peers_clean(&apps) {
            return fail(detail, &log);
        }
        if autosave_only_round && crate::document_tasks::save_dispatches_for_test() <= dispatches_before {
            return fail("autosave-only round did not dispatch any silent autosave".into(), &log);
        }
        for (app, before) in apps.iter().zip(drafts) {
            if !app.doc.collab.cancelled_offline_drafts.is_empty() || !before.is_empty() {
                assert_eq!(app.export_cancelled_offline_drafts_tsv(), before, "local drafts changed on save");
            }
        }
        let host_now = match wait_views_converged(&mut apps, 5) {
            Ok(v) => v,
            Err(msg) => return fail(format!("post-save divergence: {msg}"), &log),
        };
        let mut disk = match sheetcore::xlsx::load(&path) { Ok(w) => w, Err(e) => return fail(format!("file cannot be read: {e:#}"), &log) };
        let disk_pre_recalc = describe(&disk);
        if disk_pre_recalc != host_now {
            return fail(format!("file (pre-recalc) differs from host {}", diff(&host_now, &disk_pre_recalc)), &log);
        }
        sheetcore::formula::recalc_all(&mut disk);
        let disk_post_recalc = describe(&disk);
        if disk_post_recalc != host_now {
            return fail(format!("file (post-recalc) differs from host {}", diff(&host_now, &disk_post_recalc)), &log);
        }
        if handover && rng.below(2) == 0 {
            let mut old = apps.remove(0);
            old.leave_session();
            let deadline = Instant::now() + Duration::from_secs(8);
            while !apps[0].doc.collab.room_lost {
                for a in apps.iter_mut() { a.poll_net(); }
                if Instant::now() > deadline { return fail("guest never sees host leave".into(), &log); }
                std::thread::sleep(Duration::from_millis(5));
            }
            apps[0].promote_to_host();
            if !apps[0].net.as_ref().is_some_and(|n| n.hosting) { return fail(format!("no promotion {}", apps[0].status), &log); }
            while apps.len() > 1 {
                apps.pop().unwrap().leave_session();
            }
            log.push(format!("r{round} HANDOVER [{}]", apps[0].status));
            // The new host edits before anyone else is back.
            for i in 0..rng.below(3) {
                let done = random_op(&mut apps[0], &mut rng, &pic, round * 100 + 50 + i as usize);
                log.push(format!("r{round} newhost: {done}"));
            }
            let mut h = apps.remove(0);
            let a = open_and_join(&path, &mut h, "A");
            let b = open_and_join(&path, &mut h, "B");
            apps = vec![h, a, b];
            assert!(apps[0].net.as_ref().unwrap().set_room_autosave(autosave));
            if !settle_room(&mut apps, false, 8) {
                let st: Vec<_> = apps.iter().enumerate().map(|(i, a)| peer_diag(i, a)).collect();
                return fail(format!("post-handover room never settles {st:#?}"), &log);
            }
            if let Err(msg) = wait_views_converged(&mut apps, 5) {
                return fail(format!("post-handover divergence: {msg}"), &log);
            }
        }
    }
    for a in apps.iter_mut().rev() { a.leave_session(); }
    Ok(())
}

/// Set `FUZZ_FROM` and `FUZZ_N` to try other seeds. These two once lost a member's right to save
/// after a reconnect, and left a merge of the host out of a member's copy; seed `202` adds a
/// default even (autosave-ON + handover-ON) run.
#[test]
fn random_edits_saves_and_handovers_keep_every_copy_and_the_file_equal() {
    let get = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
    let seeds: Vec<u64> = match get("FUZZ_FROM") {
        Some(from) => (from..from + get("FUZZ_N").unwrap_or(1)).collect(),
        None => vec![101, 517, 202],
    };
    for seed in seeds {
        if let Err(e) = run_seed(seed, seed % 2 == 0, seed % 3 != 0) {
            panic!("seed {seed}: {e}");
        }
    }
}

#[test]
fn m5p3d2_714_silent_autosave_only_control_convergence_and_handover() {
    let env = crate::test_env::TestEnv::new("m5p3d2-714-silent-autosave-control");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("autosave_only.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    wb.sheets[0].set(0, 1, Cell { value: Value::Number(20.0), formula: None });
    wb.sheets[0].set(0, 2, Cell { value: Value::Number(30.0), formula: Some("=A1+B1".into()) });
    wb.sheets.push(sheetcore::model::Sheet::new("Sheet2"));
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

    let mut host = app();
    host.workspace.show_start = false;
    host.workspace.has_open_workbook = true;
    host.app.my_name = "H".into();
    host.wb = sheetcore::xlsx::load(&path).unwrap();
    host.start_host_auto(&path);
    let g1 = open_and_join(&path, &mut host, "G1");
    let g2 = open_and_join(&path, &mut host, "G2");
    let mut apps = vec![host, g1, g2];

    // 1. Autosave-OFF control: edits sync across all connected peers, stay dirty, and do NOT write disk.
    assert!(apps[0].net.as_ref().unwrap().set_room_autosave(false));
    let dispatches_off = crate::document_tasks::save_dispatches_for_test();
    edit(&mut apps[1], 0, 0, "40");
    edit(&mut apps[2], 1, 0, "guest2_val");
    assert!(settle_room(&mut apps, false, 8), "autosave-OFF edits must settle");
    wait_views_converged(&mut apps, 5).expect("all peers must converge on edits");

    let control_until = Instant::now() + Duration::from_millis(650);
    while Instant::now() < control_until {
        pump(&mut apps);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        crate::document_tasks::save_dispatches_for_test(),
        dispatches_off,
        "autosave-OFF control must not dispatch any silent save"
    );
    assert!(
        apps.iter().all(|a| a.wb.dirty),
        "all connected peers must remain dirty while autosave is OFF"
    );
    assert!(
        verify_connected_peers_clean(&apps).is_err(),
        "dirty connected peers must fail explicit save-clean verification loudly"
    );
    let disk_off = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(disk_off.sheet(0).value(0, 0), Value::Number(10.0));
    assert_eq!(disk_off.sheet(0).value(0, 2), Value::Number(30.0));
    assert_eq!(disk_off.sheet(0).value(1, 0), Value::Empty);

    // 2. Autosave-ON without ANY manual save(): silent autosave dispatches, lands receipt,
    //    clears dirty on ALL connected peers, and matches disk BOTH pre- and post-recalc.
    let dispatches_on = crate::document_tasks::save_dispatches_for_test();
    assert!(apps[0].net.as_ref().unwrap().set_room_autosave(true));
    assert!(
        settle_room(&mut apps, true, 12),
        "silent autosave must dispatch and clear dirty across all connected peers: {:#?}",
        apps.iter().enumerate().map(|(i, a)| peer_diag(i, a)).collect::<Vec<_>>()
    );
    verify_connected_peers_clean(&apps).expect("all connected peers must be clean after silent autosave");
    assert!(
        crate::document_tasks::save_dispatches_for_test() > dispatches_on,
        "silent autosave must actually dispatch without manual save()"
    );
    let host_view = wait_views_converged(&mut apps, 5).expect("peers must match host after autosave");
    assert_eq!(apps[0].wb.sheet(0).value(0, 2), Value::Number(60.0));
    let mut disk_on = sheetcore::xlsx::load(&path).unwrap();
    let disk_pre = describe(&disk_on);
    assert_eq!(
        disk_pre,
        host_view,
        "disk (pre-recalc) must match host after silent autosave: {}",
        diff(&host_view, &disk_pre)
    );
    sheetcore::formula::recalc_all(&mut disk_on);
    let disk_post = describe(&disk_on);
    assert_eq!(
        disk_post,
        host_view,
        "disk (post-recalc) must match host after silent autosave: {}",
        diff(&host_view, &disk_post)
    );

    // 3. Surviving-peer promotion + post-promotion edits + silent autosave without manual save().
    let mut old_host = apps.remove(0);
    old_host.leave_session();
    let lost_deadline = Instant::now() + Duration::from_secs(8);
    while !apps.iter().all(|a| a.doc.collab.room_lost) {
        for a in &mut apps {
            a.poll_net();
        }
        assert!(
            Instant::now() < lost_deadline,
            "surviving guests must observe host departure"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !peer_is_connected(&apps[0]),
        "disconnected surviving guest must be classified separately from online connected peers"
    );
    assert!(
        verify_connected_peers_clean(&apps).is_err(),
        "disconnected peer must fail online convergence check separately"
    );

    apps[0].promote_to_host();
    assert!(
        apps[0].net.as_ref().is_some_and(|n| n.hosting),
        "surviving peer G1 must promote to host: {}",
        apps[0].status
    );
    while apps.len() > 1 {
        apps.pop().unwrap().leave_session();
    }
    assert_eq!(apps[0].net.as_ref().unwrap().room_autosave(), Some(true));

    let dispatches_promo = crate::document_tasks::save_dispatches_for_test();
    edit(&mut apps[0], 0, 1, "125");
    edit(&mut apps[0], 2, 0, "post_promo_host");

    let mut promoted = apps.remove(0);
    let mut rejoined = open_and_join(&path, &mut promoted, "R1");
    rejoined.app.autosave = true;
    apps = vec![promoted, rejoined];

    edit(&mut apps[1], 2, 1, "post_promo_guest");
    assert!(
        settle_room(&mut apps, true, 12),
        "post-promotion silent autosave must clear dirty on promoted host and joined peer: {:#?}",
        apps.iter().enumerate().map(|(i, a)| peer_diag(i, a)).collect::<Vec<_>>()
    );
    verify_connected_peers_clean(&apps).expect("promoted room must settle cleanly");
    assert!(
        crate::document_tasks::save_dispatches_for_test() > dispatches_promo,
        "promoted host must dispatch silent autosave for post-promotion edits"
    );
    let promo_view = wait_views_converged(&mut apps, 5).expect("promoted host and guest must match");
    assert_eq!(apps[0].wb.sheet(0).value(0, 2), Value::Number(165.0));
    let mut disk_promo = sheetcore::xlsx::load(&path).unwrap();
    let disk_promo_pre = describe(&disk_promo);
    assert_eq!(
        disk_promo_pre,
        promo_view,
        "post-promotion disk (pre-recalc) must match host: {}",
        diff(&promo_view, &disk_promo_pre)
    );
    sheetcore::formula::recalc_all(&mut disk_promo);
    let disk_promo_post = describe(&disk_promo);
    assert_eq!(
        disk_promo_post,
        promo_view,
        "post-promotion disk (post-recalc) must match host: {}",
        diff(&promo_view, &disk_promo_post)
    );

    for a in apps.iter_mut().rev() {
        a.leave_session();
    }
}

#[path = "room_order_tests.rs"]
mod room_order_tests;
#[cfg(test)]
mod m5p1_edit_rooms_tests;
