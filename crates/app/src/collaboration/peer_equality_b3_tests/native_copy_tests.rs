//! Same retained workbook, host and guest exercise ordinary clipboard or drag.
//! Delegated saves use the host path. Cross-package checks use isolated copies.
use super::{CellRef, SheetApp, SheetProtection, Value, connect_native_room};
use crate::{
    data_reorder::vm05::{self, Seed},
    test_env::TestEnv,
};
use sheetcore::{style::CellStyle, xlsx};
use std::time::{Duration, Instant};

const OLD: [u32; 4] = [1, 2, 3, 0];

#[cfg(test)]
fn submit(actor: &mut SheetApp, row: u32, width: u32, drag: bool) {
    actor.sel = (0, 0);
    actor.sel_end = (0, width - 1);
    if drag {
        actor.copy_selection_by(i64::from(row), 0);
    } else {
        let ctx = eframe::egui::Context::default();
        actor.clip_copy(false, &ctx);
        assert_eq!(
            actor.clipboard.clip.as_ref().unwrap().deferred.is_some(),
            width > 1024
        );
        let stamp = actor.clipboard.clip_stamp.clone();
        actor.sel = (row, 0);
        actor.sel_end = actor.sel;
        actor.clip_paste(false, stamp);
    }
}

#[cfg(test)]
fn observed(w: &sheetcore::Workbook) -> [u32; 4] {
    [0, 1, 2, 3].map(|r| {
        w.sheet(0)
            .rich_vm
            .get(&CellRef::new(r, 0))
            .copied()
            .unwrap_or(0)
    })
}

#[cfg(test)]
fn duplicate(guest: bool, row: u32, width: u32, drag: bool) {
    let env = TestEnv::new("vm05-copy-room");
    env.sc("SC_AUTO_SHARE", "0");
    crate::clear_test_clipboard();
    let path = env.path("Copy.xlsx");
    let book = vm05::source(&path, Seed::Rows);
    let original = std::fs::read(&path).unwrap();
    let (mut h, mut g, _) = connect_native_room(book, "Copy.xlsx", Some(path.clone()));
    for a in [&mut *h, &mut *g] {
        a.app.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        assert_eq!(observed(&a.wb), OLD);
        assert!(a.wb.try_package_digest_for_current_path().is_some());
    }
    let actor = if guest { &mut *g } else { &mut *h };
    let (depth, _) = actor.undo.depth();
    submit(actor, row, width, drag);
    let mut new = OLD;
    new[row as usize] = 1;
    for (step, expected) in [new, OLD, new].into_iter().enumerate() {
        if step > 0 {
            let actor = if guest { &mut *g } else { &mut *h };
            actor.do_undo(step == 2);
        }
        let before = Instant::now();
        loop {
            for a in [&mut *h, &mut *g] {
                a.drain_collab_outbox_frame();
                a.poll_net();
                a.sync_history();
            }
            let complete = |a: &SheetApp| {
                observed(&a.wb) == expected
                    && a.doc.collab.outbox.is_empty()
                    && !a.doc.collab.in_snapshot
                    && a.net.as_ref().is_some_and(|n| !n.pending_structure())
            };
            if complete(&h) && complete(&g) {
                break;
            }
            assert!(
                before.elapsed() < Duration::from_secs(9),
                "copy guest={guest} drag={drag} row={row} width={width} step={step} expected {expected:?}, got {:?} {:?} {} / {}",
                observed(&h.wb),
                observed(&g.wb),
                h.status,
                g.status
            );
            std::thread::sleep(Duration::from_millis(8));
        }
        let actor = if guest { &*g } else { &*h };
        assert_eq!(
            actor.undo.depth(),
            (depth + usize::from(step != 1), usize::from(step == 1))
        );
        let amount = if step != 1 && width > 1 {
            Value::Number(20.)
        } else if row == 1 {
            Value::Number(10.)
        } else {
            Value::Empty
        };
        for (label, a) in [("host", &*h), ("guest", &*g)] {
            assert_eq!(a.wb.sheet(0).value(row, 1), amount);
            assert_eq!(a.wb.sheet(0).value(0, 1), Value::Number(20.));
            let out = env.path(&format!("{label}-{step}.xlsx"));
            xlsx::save(&out, &a.wb).unwrap();
            let reopened = xlsx::load(&out).unwrap();
            assert_eq!(observed(&reopened), expected);
            assert_eq!(
                reopened.sheet(0).rich_vm.len(),
                expected.into_iter().filter(|&id| id != 0).count()
            );
            assert_eq!(reopened.sheet(0).value(row, 1), amount);
            env.retain_xlsx(
                &format!("vm-copy-{guest}-{row}-{width}-{drag}-{label}-{step}"),
                &out,
            );
            for (r, id) in expected.into_iter().enumerate().filter(|p| p.1 != 0) {
                assert_eq!(
                    vm05::rgb(&out, &reopened, 0, r as u32, 0),
                    vm05::rgb_for(id as usize - 1)
                );
            }
        }
    }
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn full_column_copy_keeps_native_pictures_and_restores_equal_placeholders() {
    let env = TestEnv::new("vm05-columns-copy");
    env.sc("SC_AUTO_SHARE", "0");
    for existing in [false, true] {
        let path = env.path(&format!("columns-{existing}.xlsx"));
        let (ctx, mut a) = vm05::app(&path, Seed::Rows);
        if existing {
            a.sel = (1, 0);
            a.sel_end = (1, 1);
            a.clip_copy(false, &ctx);
            a.sel = (0, 3);
            a.sel_end = a.sel;
            let stamp = a.clipboard.clip_stamp.clone();
            a.clip_paste(false, stamp);
            assert_eq!(a.wb.sheet(0).rich_vm.get(&CellRef::new(0, 3)), Some(&2));
        }
        let depth = a.undo.depth().0;
        a.sel = (0, 0);
        a.sel_end = (sheetcore::sync::MAX_ROWS - 1, 1);
        a.clip_copy(false, &ctx);
        assert!(a.clipboard.clip.as_ref().unwrap().deferred.is_some());
        a.sel = (0, 3);
        a.sel_end = a.sel;
        let stamp = a.clipboard.clip_stamp.clone();
        a.clip_paste(false, stamp);
        assert_eq!(a.undo.depth(), (depth + 1, 0), "{}", a.status);
        for step in 0..3 {
            if step != 0 {
                assert!(a.apply_undo(step == 2), "step={step}: {}", a.status);
            }
            let pasted = step != 1;
            let out = env.path(&format!("columns-{existing}-{step}.xlsx"));
            xlsx::save_atomic(&out, &a.wb).unwrap();
            let disk = xlsx::load(&out).unwrap();
            let sh = disk.sheet(0);
            for (row, amount) in [20., 10., 30.].into_iter().enumerate() {
                let r = row as u32;
                assert_eq!(vm05::rgb(&out, &disk, 0, r, 0), vm05::rgb_for(row));
                assert_eq!(sh.value(r, 1), Value::Number(amount));
                if pasted || (existing && row == 0) {
                    let index = if pasted { row } else { 1 };
                    assert_eq!(vm05::rgb(&out, &disk, 0, r, 3), vm05::rgb_for(index));
                    assert_eq!(
                        sh.value(r, 4),
                        Value::Number(if pasted { amount } else { 10. })
                    );
                } else {
                    assert!(!sh.rich_vm.contains_key(&CellRef::new(r, 3)));
                    assert!(sh.value(r, 3).is_empty() && sh.value(r, 4).is_empty());
                }
            }
        }
    }
}

#[test]
fn clipboard_round_trip_handles_an_equal_error_and_deferred_new_binding() {
    duplicate(false, 1, 1, false); // Different native image, same cell error and style.
    duplicate(true, 3, 1025, false); // Missing binding, compact clipboard path.
}

#[test]
fn ctrl_drag_adopts_the_existing_source_slot_and_can_replay_after_live_ack() {
    duplicate(true, 1, 1, true);
    duplicate(false, 3, 2, true);
}

#[test]
fn locked_object_preflight_does_not_lose_existing_bindings_or_their_amounts() {
    use crate::test_env::FixtureSheets as _;
    let env = TestEnv::new("vm05-copy-rights");
    env.sc("SC_AUTO_SHARE", "0");
    for (drag, n) in [(true, 2), (false, 2), (false, 1025)] {
        let path = env.path(&format!("protected-{drag}-{n}.xlsx"));
        let (_ctx, mut a) = vm05::app(&path, Seed::Rows);
        let unlocked = a.wb.styles.intern(CellStyle {
            locked: false,
            ..Default::default()
        });
        for col in 0..n {
            a.wb.fixture_sheet_mut(0).set_col_style(col, unlocked);
        }
        let mut prot = SheetProtection::default();
        prot.perms.format_cells = true;
        prot.perms.edit_objects = false;
        a.wb.fixture_sheet_mut(0).protection = Some(prot);
        let start = (a.undo.depth(), a.wb.dirty);
        submit(&mut a, 1, n, drag);
        assert_eq!(observed(&a.wb), OLD, "{}", a.status);
        assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(10.));
        assert_eq!((a.undo.depth(), a.wb.dirty), start);
        a.wb.fixture_sheet_mut(0)
            .protection
            .as_mut()
            .unwrap()
            .perms
            .edit_objects = true;
        submit(&mut a, 1, n, drag);
        assert_eq!(observed(&a.wb), [1, 1, 3, 0], "{}", a.status);
        assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(20.));
        assert_eq!(a.undo.depth().0, start.0.0 + 1);
    }
}

#[cfg(test)]
fn same_origin_pair(env: &TestEnv) -> (std::path::PathBuf, Box<SheetApp>, Box<SheetApp>) {
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    env.sc("SC_AUTO_SHARE", "0");
    crate::clear_test_clipboard();
    let path = env.path("shared-native.xlsx");
    let mut h = super::make_app(vm05::source(&path, Seed::Rows), "ImageHost");
    let mut g = super::make_app(xlsx::load(&path).unwrap(), "ImageGuest");
    // Match ordinary open after the base digest has become available.
    for a in [&mut *h, &mut *g] {
        a.app.autosave = false;
        a.app.prefs.autosave = false;
        a.app.prefs.autorecover = false;
        a.app.prefs.backup_enabled = false;
        a.doc.collab.auto_share = false;
        assert_eq!(a.wb.path.as_deref(), Some(path.as_path()));
        a.wb.shared_disk_digest_for_current_path()
            .expect("retained base");
    }
    h.start_host();
    let lock = crate::session_lock::read(&path).expect("native workbook lock card");
    g.join_lock(&lock);
    super::poll_until(
        &mut [&mut h, &mut g],
        12_000,
        "same-file guest joins",
        |p| p[1].net.is_none() || p[1].is_delegated_collab_client() && !p[1].doc.collab.in_snapshot,
    );
    assert!(g.is_delegated_collab_client(), "{}", g.status);
    assert_eq!(
        g.wb.shared_disk_digest_for_current_path(),
        h.wb.shared_disk_digest_for_current_path()
    );
    for a in [&*h, &*g] {
        assert_eq!(observed(&a.wb), OLD);
        assert!(a.net.as_ref().unwrap().supports_native_shift());
        assert!(
            !a.wb.dirty && a.host_receipt_covers_workbook(),
            "{}",
            a.status
        );
    }
    (path, h, g)
}

#[cfg(test)]
fn assert_native_disk(path: &std::path::Path, ids: [u32; 4], b1: f64) -> [u8; 32] {
    let disk = xlsx::load(path).unwrap();
    assert_eq!(observed(&disk), ids);
    assert_eq!(
        disk.sheet(0).rich_vm.len(),
        ids.iter().filter(|&&id| id != 0).count()
    );
    for (r, id) in ids.into_iter().enumerate() {
        if id != 0 {
            assert_eq!(
                vm05::rgb(path, &disk, 0, r as u32, 0),
                vm05::rgb_for(id as usize - 1)
            );
        } else {
            assert_eq!(disk.sheet(0).value(r as u32, 0), Value::Empty);
        }
    }
    for (r, v) in [b1, 10., 30.].into_iter().enumerate() {
        assert_eq!(disk.sheet(0).value(r as u32, 1), Value::Number(v));
    }
    assert_eq!(disk.sheet(0).value(3, 1), Value::Empty);
    disk.shared_disk_digest_for_current_path().unwrap()
}

#[cfg(test)]
fn save_shared_native(
    h: &mut SheetApp,
    g: &mut SheetApp,
    path: &std::path::Path,
    delegated: bool,
    ids: [u32; 4],
    b1: f64,
) -> [u8; 32] {
    let old = g.wb.shared_disk_digest_for_current_path().unwrap();
    assert!(
        h.wb.dirty && g.wb.dirty,
        "host={} guest={} / {} / {}",
        h.wb.dirty,
        g.wb.dirty,
        h.status,
        g.status
    );
    assert!(g.is_delegated_collab_client());
    assert!(
        g.host_receipt_covers_workbook(),
        "uncovered edit at generation {}, {:?}",
        g.doc_gen,
        g.doc.collab.shared_cell_generation
    );
    if delegated {
        g.save(false);
        assert!(
            g.doc.collab.delegated_save_pending.is_some(),
            "{}",
            g.status
        );
        assert!(g.tasks.saving.is_none());
    } else {
        h.save(false);
    }
    super::poll_until(
        &mut [&mut *h, &mut *g],
        15_000,
        "host save and acknowledged guest revision",
        |p| {
            p[1].doc.collab.delegated_save_pending.is_none()
                && p.iter().all(|a| {
                    !a.wb.dirty
                        && a.tasks.saving.is_none()
                        && a.wb
                            .try_package_digest_for_current_path()
                            .is_some_and(|d| d != old)
                })
        },
    );
    let saved = assert_native_disk(path, ids, b1);
    assert_ne!(saved, old);
    for a in [&*h, &*g] {
        assert_eq!(a.wb.shared_disk_digest_for_current_path(), Some(saved));
        assert_eq!(observed(&a.wb), ids);
        assert!(a.host_receipt_covers_workbook());
    }
    saved
}

#[cfg(test)]
fn native_host_changes_amount(
    h: &mut SheetApp,
    g: &mut SheetApp,
    path: &std::path::Path,
) -> [u8; 32] {
    h.sel = (0, 1);
    h.sel_end = h.sel;
    h.begin_edit(Some("57".into()));
    assert!(h.commit_edit(None), "{}", h.status);
    let _ = h.drain_collab_outbox_all();
    super::poll_until(
        &mut [&mut *h, &mut *g],
        10_000,
        "host amount reaches guest",
        |p| {
            p.iter().all(|a| {
                a.wb.sheet(0).value(0, 1) == Value::Number(57.) && a.doc.collab.outbox.is_empty()
            })
        },
    );
    save_shared_native(h, g, path, false, OLD, 57.)
}

#[cfg(test)]
fn wait_native_ids(h: &mut SheetApp, g: &mut SheetApp, ids: [u32; 4]) {
    super::poll_until(
        &mut [&mut *h, &mut *g],
        10_000,
        "complete native transaction on both peers",
        |p| {
            p.iter().all(|a| {
                observed(&a.wb) == ids
                    && !a.doc.collab.in_snapshot
                    && a.doc.collab.outbox.is_empty()
                    && a.net.as_ref().is_some_and(|n| !n.pending_structure())
            })
        },
    );
    h.sync_history();
    g.sync_history();
    for a in [&*h, &*g] {
        assert_eq!(a.wb.sheet(0).value(3, 1), Value::Empty);
        for (r, id) in ids.into_iter().enumerate() {
            let expected = if id == 0 {
                Value::Empty
            } else {
                Value::Error(sheetcore::formula::ErrKind::Value)
            };
            assert_eq!(a.wb.sheet(0).value(r as u32, 0), expected);
        }
    }
}

#[test]
fn fresh_native_clipboard_copy_accepts_the_acknowledged_same_file_revision() {
    let env = TestEnv::new("vm05-host-save-copy");
    let (path, mut h, mut g) = same_origin_pair(&env);
    let saved = native_host_changes_amount(&mut h, &mut g, &path);
    let depth = g.undo.depth().0;
    // Fresh A1 -> A4, copied only AFTER adopting the host receipt.
    submit(&mut g, 3, 1, false);
    wait_native_ids(&mut h, &mut g, [1, 2, 3, 1]);
    assert_eq!(g.undo.depth(), (depth + 1, 0));
    assert_eq!(assert_native_disk(&path, OLD, 57.), saved);
    let out = env.path("guest-copied.xlsx");
    xlsx::save(&out, &g.wb).unwrap();
    assert_native_disk(&out, [1, 2, 3, 1], 57.);
    g.leave_session();
    h.leave_session();
}

#[test]
fn native_guest_reconnects_on_the_same_handle_after_a_real_host_save() {
    let env = TestEnv::new("vm05-host-save-reconnect");
    let (path, mut h, mut g) = same_origin_pair(&env);
    let saved = native_host_changes_amount(&mut h, &mut g, &path);
    let room = g.doc.collab.shift_intro.room_id.clone();
    assert!(!room.is_empty());
    let uid = g.doc_uid;
    let handle = g.net.as_ref().unwrap().handle_id();
    // A test-only socket close requests an actual transport reconnect, not a synthetic event.
    g.net.as_ref().unwrap().disconnect_socket_for_test();
    super::poll_until(
        &mut [&mut h, &mut g],
        10_000,
        "guest observes interruption",
        |p| p[1].doc.collab.room_lost || p[1].net.is_none(),
    );
    assert!(g.doc.collab.room_lost && g.net.is_some(), "{}", g.status);
    super::poll_until(
        &mut [&mut h, &mut g],
        15_000,
        "native guest rejoins or is denied",
        |p| p[1].net.is_none() || p[1].is_delegated_collab_client() && !p[1].doc.collab.in_snapshot,
    );
    assert!(g.is_delegated_collab_client(), "{}", g.status);
    assert_eq!(g.net.as_ref().unwrap().handle_id(), handle);
    assert_eq!(g.doc.collab.shift_intro.room_id, room);
    assert_eq!(g.doc_uid, uid);
    assert!(!g.doc.collab.snapshot_is_delta);
    assert!(g.doc.collab.rejoin_outbox.is_none() && g.doc.collab.outbox.is_empty());
    assert_eq!(g.wb.shared_disk_digest_for_current_path(), Some(saved));
    assert_eq!(g.wb.sheet(0).value(0, 1), Value::Number(57.));
    assert_eq!(observed(&g.wb), OLD);
    assert_eq!(assert_native_disk(&path, OLD, 57.), saved);
    assert!(g.host_receipt_covers_workbook());
    let out = env.path("guest-reconnected.xlsx");
    xlsx::save(&out, &g.wb).unwrap();
    assert_native_disk(&out, OLD, 57.);
    g.leave_session();
    h.leave_session();
}

#[cfg(test)]
fn guest_native_commit_then_delegate(shift: bool) {
    let env = TestEnv::new("vm05-guest-delegate");
    let (path, mut h, mut g) = same_origin_pair(&env);
    let depth = g.undo.depth().0;
    let ids = if shift {
        crate::cell_shift_band_tests::select(&mut g, (0, 0, 0, 0));
        g.shift_cells(true, false);
        [0, 1, 2, 3]
    } else {
        submit(&mut g, 3, 1, false);
        [1, 2, 3, 1]
    };
    for step in 0..3 {
        if step != 0 {
            g.do_undo(step == 2);
        }
        wait_native_ids(&mut h, &mut g, if step == 1 { OLD } else { ids });
        assert_eq!(
            g.undo.depth(),
            (depth + usize::from(step != 1), usize::from(step == 1))
        );
        assert!(
            g.host_receipt_covers_workbook(),
            "step {step}, generation {}, coverage {:?}",
            g.doc_gen,
            g.doc.collab.shared_cell_generation
        );
    }
    save_shared_native(&mut h, &mut g, &path, true, ids, 20.);
    g.leave_session();
    h.leave_session();
}

#[test]
fn guest_native_shift_undo_redo_are_covered_by_delegated_save() {
    guest_native_commit_then_delegate(true);
}

#[test]
fn guest_native_image_only_paste_undo_redo_are_covered_by_delegated_save() {
    guest_native_commit_then_delegate(false);
}

#[test]
fn remote_native_changes_never_certify_unshared_guest_input() {
    use sheetcore::tx::{CellBatchIntent, CellWrite};
    let env = TestEnv::new("vm05-local-only");
    let (path, mut h, mut g) = same_origin_pair(&env);
    let base = assert_native_disk(&path, OLD, 20.);
    // Model an unconfirmed local-only transaction, like the M10 save-coverage control.
    g.execute_cell_batch_tx(
        CellBatchIntent::new(0, vec![CellWrite::cell(12, 3, super::cell_num(555.))]),
        None,
        (0, 12, 3),
    )
    .unwrap();
    assert!(g.wb.dirty && !g.host_receipt_covers_workbook());
    submit(&mut h, 3, 1, false);
    wait_native_ids(&mut h, &mut g, [1, 2, 3, 1]);
    assert!(!g.host_receipt_covers_workbook());
    crate::cell_shift_band_tests::select(&mut h, (0, 0, 0, 0));
    h.shift_cells(true, false);
    wait_native_ids(&mut h, &mut g, [0, 1, 2, 3]);
    for a in [&*h, &*g] {
        assert_eq!(a.wb.sheet(0).rich_vm.get(&CellRef::new(4, 0)), Some(&1));
    }
    assert!(!g.host_receipt_covers_workbook());
    assert_eq!(h.wb.sheet(0).value(12, 3), Value::Empty);
    assert_eq!(g.wb.sheet(0).value(12, 3), Value::Number(555.));
    g.save(false);
    assert!(g.status.contains("另存为"), "{}", g.status);
    assert!(
        g.wb.dirty && g.tasks.saving.is_none() && g.doc.collab.delegated_save_pending.is_none()
    );
    assert_eq!(assert_native_disk(&path, OLD, 20.), base);
    g.leave_session();
    h.leave_session();
}

#[test]
fn native_clipboard_from_before_a_host_save_expires_even_when_the_template_is_retained() {
    let env = TestEnv::new("vm05-clip-before-save");
    let (path, mut h, mut g) = same_origin_pair(&env);
    g.sel = (0, 0);
    g.sel_end = g.sel;
    g.clip_copy(false, &eframe::egui::Context::default());
    let stamp = g.clipboard.clip_stamp.clone();
    let saved = native_host_changes_amount(&mut h, &mut g, &path);
    assert!(g.clipboard.clip.is_some());
    let before = (g.undo.depth(), g.doc_gen, g.wb.dirty);
    g.sel = (3, 0);
    g.sel_end = g.sel;
    g.clip_paste(false, stamp);
    assert!(g.status.contains("重新复制"), "{}", g.status);
    assert_eq!((g.undo.depth(), g.doc_gen, g.wb.dirty), before);
    for app in [&*h, &*g] {
        assert_eq!(observed(&app.wb), OLD);
        assert!(app.doc.collab.outbox.is_empty());
        assert!(!app.net.as_ref().unwrap().pending_structure());
    }
    assert_eq!(assert_native_disk(&path, OLD, 57.), saved);
    g.leave_session();
    h.leave_session();
}

#[test]
fn native_multi_copy_tracks_both_equal_error_and_empty_destinations() {
    use crate::test_env::FixtureSheets as _;
    let env = TestEnv::new("vm05-multi-copy");
    env.sc("SC_AUTO_SHARE", "0");
    for protected in [false, true] {
        crate::clear_test_clipboard();
        let path = env.path(&format!("multi-source-{protected}.xlsx"));
        let (ctx, mut a) = vm05::app(&path, Seed::Rows);
        if protected {
            let unlocked = a.wb.styles.intern(CellStyle {
                locked: false,
                ..Default::default()
            });
            a.wb.fixture_sheet_mut(0).set_col_style(0, unlocked);
            let mut prot = SheetProtection::default();
            prot.perms.format_cells = true;
            prot.perms.edit_objects = false;
            a.wb.fixture_sheet_mut(0).protection = Some(prot);
        }
        let paste = |a: &mut SheetApp| {
            a.doc.view.extra_sel.clear();
            a.doc.view.bump_extra_sel_rev();
            a.interaction.nav_rect = None;
            a.sel = (0, 0);
            a.sel_end = a.sel;
            a.clip_copy(false, &ctx);
            let stamp = a.clipboard.clip_stamp.clone();
            a.sel = (1, 0);
            a.sel_end = a.sel;
            a.doc.view.extra_sel = vec![(3, 0, 3, 0)];
            a.doc.view.bump_extra_sel_rev();
            a.clip_paste(false, stamp);
        };
        let before = (a.doc_gen, a.undo.depth(), a.wb.dirty);
        assert_eq!(observed(&a.wb), OLD);
        if protected {
            paste(&mut a);
            assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), before, "{}", a.status);
            assert_eq!(observed(&a.wb), OLD);
            assert_eq!(a.wb.sheet(0).value(3, 0), Value::Empty);
            a.wb.fixture_sheet_mut(0).protection.as_mut().unwrap().perms.edit_objects = true;
        }
        paste(&mut a);
        for (step, expected) in [[1, 1, 3, 1], OLD, [1, 1, 3, 1]].into_iter().enumerate() {
            if step != 0 {
                a.do_undo(step == 2);
            }
            assert_eq!(observed(&a.wb), expected, "{protected}/{step}: {}", a.status);
            assert_eq!(a.undo.depth().0, before.1.0 + usize::from(step != 1));
            assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(10.));
            let out = env.path(&format!("multi-disk-{protected}-{step}.xlsx"));
            xlsx::save(&out, &a.wb).unwrap();
            let disk = xlsx::load(&out).unwrap();
            assert_eq!(observed(&disk), expected);
            for (r, id) in expected.into_iter().enumerate() {
                if id != 0 {
                    assert_eq!(vm05::rgb(&out, &disk, 0, r as u32, 0), vm05::rgb_for(id as usize - 1));
                }
            }
        }
    }
}

#[cfg(test)]
fn paste_special_native(
    app: &mut SheetApp,
    ctx: &eframe::egui::Context,
    start: (u32, u32),
    end: (u32, u32),
    skip: bool,
    transpose: bool,
    op: u8,
) {
    let stamp = app.clipboard.clip_stamp.clone();
    app.sel = start;
    app.sel_end = end;
    app.dialogs.cell_sheet.ps_kind = 0;
    app.dialogs.cell_sheet.ps_transpose = transpose;
    app.dialogs.cell_sheet.ps_skip_blanks = skip;
    app.dialogs.cell_sheet.ps_op = op;
    app.paste_special_apply_text(ctx, stamp);
}

#[test]
fn special_native_498_skip_blanks_preserves_the_holes_and_one_history_entry() {
    let env = TestEnv::new("vm05-special-skip");
    env.sc("SC_AUTO_SHARE", "0");
    // Equal placeholder, empty destination, deferred source and an isolated
    // image-only change with a blank over a populated destination.
    for (case, (r, h, w, to)) in [(0, 1, 2, 1), (0, 1, 1201, 3), (2, 2, 1, 0)].into_iter().enumerate() {
        let path = env.path(&format!("source-{case}.xlsx"));
        let (ctx, mut a) = vm05::app(&path, Seed::Rows);
        a.sel = (r, 0);
        a.sel_end = (r + h - 1, w - 1);
        a.clip_copy(false, &ctx);
        assert_eq!(a.clipboard.clip.as_ref().unwrap().deferred.is_some(), w > 1024);
        let n = a.undo.depth().0;
        paste_special_native(&mut a, &ctx, (to, 0), (to, 0), true, false, 0);
        if case == 2 {
            assert_eq!(observed(&a.wb), [3, 2, 3, 0], "{}", a.status);
            let before = (a.doc_gen, a.undo.depth(), a.wb.dirty);
            paste_special_native(&mut a, &ctx, (to, 0), (to, 0), true, false, 0);
            assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), before, "repeat");
        }
        for step in 0..3 {
            if step != 0 {
                a.do_undo(step == 2);
            }
            let mut expected = OLD;
            let mut amounts = [Value::Number(20.), Value::Number(10.), Value::Number(30.), Value::Empty];
            if step != 1 {
                expected[to as usize] = OLD[r as usize];
                if w > 1 {
                    amounts[to as usize] = Value::Number(20.);
                }
            }
            assert_eq!(observed(&a.wb), expected, "{case}/{step}: {}", a.status);
            assert_eq!(a.undo.depth(), (n + usize::from(step != 1), usize::from(step == 1)));
            let out = env.path(&format!("special-{case}-{step}.xlsx"));
            xlsx::save(&out, &a.wb).unwrap();
            let disk = xlsx::load(&out).unwrap();
            assert_eq!(observed(&disk), expected);
            for (i, id) in expected.into_iter().enumerate() {
                let row = i as u32;
                for book in [&a.wb, &disk] {
                    assert_eq!(book.sheet(0).value(row, 1), amounts[i]);
                    if id == 0 {
                        assert_eq!(book.sheet(0).value(row, 0), Value::Empty);
                    }
                }
                if id != 0 {
                    assert_eq!(vm05::rgb(&out, &disk, 0, row, 0), vm05::rgb_for(id as usize - 1));
                }
            }
        }
    }
}

#[test]
fn special_native_498_transpose_repeats_the_original_picture_axis() {
    let env = TestEnv::new("vm05-special-transpose");
    env.sc("SC_AUTO_SHARE", "0");
    for skip in [false, true] {
        let path = env.path(&format!("transpose-{skip}.xlsx"));
        let (ctx, mut a) = vm05::app(&path, Seed::Rows);
        a.sel_end = (2, 1);
        a.clip_copy(false, &ctx);
        let n = a.undo.depth().0;
        // A1:B3 -> D4:I5, two horizontal copies of the transposed tile.
        paste_special_native(&mut a, &ctx, (3, 3), (4, 8), skip, true, 0);
        for step in 0..3 {
            if step != 0 {
                a.do_undo(step == 2);
            }
            assert_eq!(a.undo.depth().0, n + usize::from(step != 1), "{}", a.status);
            let out = env.path(&format!("transpose-{skip}-{step}.xlsx"));
            xlsx::save(&out, &a.wb).unwrap();
            let disk = xlsx::load(&out).unwrap();
            for book in [&a.wb, &disk] {
                assert_eq!(observed(book), OLD);
                let sh = book.sheet(0);
                assert_eq!(sh.rich_vm.len(), if step == 1 { 3 } else { 9 });
                for col in 3..9 {
                    let i = (col % 3) as usize;
                    if step == 1 {
                        assert_eq!(sh.value(3, col), Value::Empty);
                        assert_eq!(sh.value(4, col), Value::Empty);
                    } else {
                        assert_eq!(sh.rich_vm.get(&CellRef::new(3, col)), Some(&(i as u32 + 1)));
                        assert_eq!(sh.value(4, col), Value::Number([20., 10., 30.][i]));
                    }
                }
            }
            if step != 1 {
                for col in 3..9 {
                    assert_eq!(vm05::rgb(&out, &disk, 0, 3, col), vm05::rgb_for((col % 3) as usize));
                }
            }
        }
    }
}

#[test]
fn special_native_498_denied_or_unsupported_never_applies_the_amount_alone() {
    use crate::test_env::FixtureSheets as _;
    let env = TestEnv::new("vm05-special-deny");
    env.sc("SC_AUTO_SHARE", "0");
    for (case, (cut, op, protected)) in [(true, 0, false), (false, 1, false), (false, 0, true)]
        .into_iter().enumerate()
    {
        let path = env.path(&format!("protected-{case}.xlsx"));
        let (ctx, mut a) = vm05::app(&path, Seed::Rows);
        if protected {
            let unlocked = a.wb.styles.intern(CellStyle { locked: false, ..Default::default() });
            for col in 0..2 {
                a.wb.fixture_sheet_mut(0).set_col_style(col, unlocked);
            }
            let mut p = SheetProtection::default();
            p.perms.format_cells = true;
            p.perms.edit_objects = false;
            a.wb.fixture_sheet_mut(0).protection = Some(p);
        }
        a.sel_end = (0, 1);
        a.clip_copy(cut, &ctx);
        assert_eq!(a.clipboard.clip.as_ref().unwrap().cut, cut);
        let before = (a.doc_gen, a.undo.depth(), a.wb.dirty);
        paste_special_native(&mut a, &ctx, (1, 0), (1, 0), true, false, op);
        assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), before, "{case}: {}", a.status);
        assert_eq!(observed(&a.wb), OLD);
        assert_eq!(a.wb.sheet(0).value(0, 1), Value::Number(20.));
        assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(10.));
        assert!(a.doc.collab.outbox.is_empty());
        if protected {
            a.wb.fixture_sheet_mut(0).protection.as_mut().unwrap().perms.edit_objects = true;
            paste_special_native(&mut a, &ctx, (1, 0), (1, 0), true, false, 0);
            assert_eq!(observed(&a.wb), [1, 1, 3, 0], "{}", a.status);
            assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(20.));
            assert_eq!(a.undo.depth().0, before.1.0 + 1);
        } else {
            assert!(a.status.contains("图片") || a.status.contains("pictures"), "{}", a.status);
            assert_eq!(a.clipboard.clip.as_ref().unwrap().cut, cut);
        }
    }
}

#[test]
fn special_native_498_room_stale_copy_rejects_whole_edit_then_fresh_holes_delegate() {
    let env = TestEnv::new("vm05-special-room");
    let (path, mut h, mut g) = same_origin_pair(&env);
    let ctx = eframe::egui::Context::default();
    g.sel = (0, 0);
    g.sel_end = (0, 1);
    g.clip_copy(false, &ctx);
    let saved = native_host_changes_amount(&mut h, &mut g, &path);
    let before = (g.doc_gen, g.undo.depth(), g.wb.dirty);
    paste_special_native(&mut g, &ctx, (1, 0), (1, 0), true, false, 0);
    assert!(g.status.contains("重新复制"), "{}", g.status);
    assert_eq!((g.doc_gen, g.undo.depth(), g.wb.dirty), before);
    for a in [&*h, &*g] {
        assert_eq!(observed(&a.wb), OLD);
        assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(10.));
        assert!(a.doc.collab.outbox.is_empty());
        assert!(!a.net.as_ref().unwrap().pending_structure());
    }
    assert_eq!(assert_native_disk(&path, OLD, 57.), saved);
    g.sel = (2, 0);
    g.sel_end = (3, 0);
    g.clip_copy(false, &ctx);
    paste_special_native(&mut g, &ctx, (0, 0), (0, 0), true, false, 0);
    let ids = [3, 2, 3, 0];
    for step in 0..3 {
        if step != 0 {
            g.do_undo(step == 2);
        }
        wait_native_ids(&mut h, &mut g, if step == 1 { OLD } else { ids });
        assert_eq!(g.undo.depth().0, before.1.0 + usize::from(step != 1));
        assert!(g.host_receipt_covers_workbook(), "{step}: {}", g.status);
    }
    save_shared_native(&mut h, &mut g, &path, true, ids, 57.);
    g.leave_session();
    h.leave_session();
}

#[test]
fn special_native_498_multi_rejects_mixed_arithmetic_and_keeps_numeric_add() {
    let env = TestEnv::new("vm05-areas-op");
    env.sc("SC_AUTO_SHARE", "0");
    // Same two target rows. B1 alone can be added to both. If A1 is also
    // selected, the picture and amount must share the same rejection.
    for with_picture in [false, true] {
        let path = env.path(&format!("add-{with_picture}.xlsx"));
        let (ctx, mut a) = vm05::app(&path, Seed::Rows);
        let col = u32::from(!with_picture);
        a.sel = (0, col);
        a.sel_end = (0, 1);
        a.clip_copy(false, &ctx);
        a.doc.view.extra_sel = vec![(3, col, 3, 1)];
        a.doc.view.bump_extra_sel_rev();
        let before = (a.doc_gen, a.undo.depth(), a.wb.dirty);
        let check = |a: &SheetApp, added: bool| {
            let sh = a.wb.sheet(0);
            assert_eq!(observed(&a.wb), OLD);
            assert_eq!(sh.rich_vm.len(), 3);
            assert_eq!(sh.value(0, 1), Value::Number(20.));
            assert_eq!(sh.value(2, 1), Value::Number(30.));
            assert_eq!(sh.value(3, 0), Value::Empty);
            assert_eq!(sh.value(1, 1), Value::Number(if added { 30. } else { 10. }), "{}", a.status);
            assert_eq!(sh.value(3, 1), if added { Value::Number(20.) } else { Value::Empty });
            assert!(a.doc.collab.outbox.is_empty());
        };
        paste_special_native(&mut a, &ctx, (1, col), (1, 1), true, false, 1);
        check(&a, !with_picture);
        if with_picture {
            assert_eq!((a.doc_gen, a.undo.depth(), a.wb.dirty), before);
            assert!(a.status.contains("图片") || a.status.contains("pictures"), "{}", a.status);
        } else {
            assert_eq!(a.undo.depth(), (before.1.0 + 1, 0));
            a.do_undo(false);
            check(&a, false);
            a.do_undo(true);
            check(&a, true);
        }
    }
}

#[test]
fn special_native_498_multi_skip_keeps_prior_picture_and_amount_in_holes() {
    let env = TestEnv::new("vm05-areas-skip");
    env.sc("SC_AUTO_SHARE", "0");
    let (ctx, mut a) = vm05::app(&env.path("skip.xlsx"), Seed::Rows);
    // A3:B4 contains one picture, one amount and a blank row. A2:B2
    // must survive the skip even though A1 and D5 both get A3's slot.
    a.sel = (2, 0);
    a.sel_end = (3, 1);
    a.clip_copy(false, &ctx);
    a.doc.view.extra_sel = vec![(4, 3, 5, 4)];
    a.doc.view.bump_extra_sel_rev();
    let n = a.undo.depth().0;
    paste_special_native(&mut a, &ctx, (0, 0), (1, 1), true, false, 0);
    for step in 0..3 {
        if step != 0 {
            a.do_undo(step == 2);
        }
        let pasted = step != 1;
        assert_eq!(a.undo.depth(), (n + usize::from(pasted), usize::from(!pasted)), "{}", a.status);
        let path = env.path(&format!("holes-{step}.xlsx"));
        xlsx::save(&path, &a.wb).unwrap();
        let disk = xlsx::load(&path).unwrap();
        for book in [&a.wb, &disk] {
            let sh = book.sheet(0);
            assert_eq!(observed(book), if pasted { [3, 2, 3, 0] } else { OLD });
            assert_eq!(sh.rich_vm.len(), if pasted { 4 } else { 3 });
            assert_eq!(sh.rich_vm.get(&CellRef::new(4, 3)).copied(), pasted.then_some(3));
            assert_eq!(sh.value(0, 1), Value::Number(if pasted { 30. } else { 20. }));
            assert_eq!(sh.value(1, 1), Value::Number(10.));
            assert_eq!(sh.value(2, 1), Value::Number(30.));
            assert_eq!(sh.value(4, 4), if pasted { Value::Number(30.) } else { Value::Empty });
            if !pasted {
                assert_eq!(sh.value(4, 3), Value::Empty);
            }
        }
        assert_eq!(vm05::rgb(&path, &disk, 0, 1, 0), vm05::rgb_for(1));
        if pasted {
            for pos in [(0, 0), (4, 3)] {
                assert_eq!(vm05::rgb(&path, &disk, 0, pos.0, pos.1), vm05::rgb_for(2));
            }
        }
    }
}

#[test]
fn special_native_498_multi_transpose_maps_slots_and_blank_mask_before_history() {
    use crate::test_env::FixtureSheets as _;
    let env = TestEnv::new("vm05-areas-transpose");
    env.sc("SC_AUTO_SHARE", "0");
    for skip in [false, true] {
        let path = env.path(&format!("source-{skip}.xlsx"));
        let (ctx, mut a) = vm05::app(&path, Seed::Rows);
        // Transpose A2:B4 to two 2x3 blocks. The two source images move
        // horizontally in each block. F5 sits under the transposed blank row.
        a.wb.fixture_sheet_mut(0).set(
            4, 5, sheetcore::Cell { value: Value::Number(88.), formula: None },
        );
        a.sel = (1, 0);
        a.sel_end = (3, 1);
        a.clip_copy(false, &ctx);
        a.doc.view.extra_sel = vec![(0, 7, 1, 9)];
        a.doc.view.bump_extra_sel_rev();
        let n = a.undo.depth().0;
        paste_special_native(&mut a, &ctx, (4, 3), (5, 5), skip, true, 0);
        for step in 0..3 {
            if step != 0 {
                a.do_undo(step == 2);
            }
            let pasted = step != 1;
            assert_eq!(a.undo.depth(), (n + usize::from(pasted), usize::from(!pasted)), "{}", a.status);
            let out = env.path(&format!("transpose-{skip}-{step}.xlsx"));
            xlsx::save(&out, &a.wb).unwrap();
            let disk = xlsx::load(&out).unwrap();
            for book in [&a.wb, &disk] {
                let sh = book.sheet(0);
                assert_eq!(observed(book), OLD);
                assert_eq!(sh.rich_vm.len(), if pasted { 7 } else { 3 });
                assert_eq!(sh.value(4, 5), if skip || !pasted { Value::Number(88.) } else { Value::Empty });
                for (r, c) in [(4, 3), (0, 7)] {
                    for (j, amount) in [(0, 10.), (1, 30.)] {
                        let id = sh.rich_vm.get(&CellRef::new(r, c + j)).copied();
                        assert_eq!(id, pasted.then_some(2 + j));
                        assert_eq!(sh.value(r + 1, c + j), if pasted { Value::Number(amount) } else { Value::Empty });
                        if !pasted {
                            assert_eq!(sh.value(r, c + j), Value::Empty);
                        }
                    }
                    assert_eq!(sh.value(r + 1, c + 2), Value::Empty);
                }
            }
            if pasted {
                for (r, c) in [(4, 3), (0, 7)] {
                    for j in 0..2 {
                        assert_eq!(vm05::rgb(&out, &disk, 0, r, c + j), vm05::rgb_for(1 + j as usize));
                    }
                }
            }
        }
    }
}
