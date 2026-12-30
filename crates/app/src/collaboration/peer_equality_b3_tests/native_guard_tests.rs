use super::{
    Cell, CellRef, Value, Workbook, begin_native_room, cell_num, handshake_peer, poll_until,
};
use crate::{
    data_reorder::vm05::{self, Seed},
    test_env::TestEnv,
};
use sheetcore::{cell_shift_patch::CellShiftOverlay, fixups, xlsx};
use std::path::Path;

#[cfg(test)]
fn assert_different_images(from: &Path, to: &Path) {
    std::fs::copy(from, to).unwrap();
    let replacement = xlsx::read_part(to, "xl/media/image3.png").unwrap();
    fixups::write_parts(to, &[("xl/media/image1.png".into(), replacement)]).unwrap();
    let w = xlsx::load(to).unwrap();
    assert_eq!(w.sheet(0).value(0, 1), Value::Number(20.));
    assert_eq!(w.sheet(0).rich_vm.get(&CellRef::new(0, 0)), Some(&1));
    assert_eq!(vm05::rgb(to, &w, 0, 0, 0), vm05::rgb_for(2));
}

#[test]
fn full_overlay_disambiguates_removed_native_map_missing_field_and_wrong_package() {
    use crate::test_env::FixtureSheets as _;
    let env = TestEnv::new("vm05-authority");
    let path = env.path("host.xlsx");
    let w = vm05::source(&path, Seed::Rows);
    let sibling = env.path("sibling.xlsx");
    assert_different_images(&path, &sibling);
    let other = xlsx::load(&sibling).unwrap();
    let local = xlsx::load(&path).unwrap();
    assert_ne!(
        local.shared_disk_digest_for_current_path().unwrap(),
        other.shared_disk_digest_for_current_path().unwrap()
    );
    let o = CellShiftOverlay::capture(&w);
    assert!(o.has_native_state() && o.wire_valid());
    assert!(o.allows_native_intro(&local, Some(&w.sheets)));
    assert!(!o.allows_native_intro(&local, None));
    assert!(!o.allows_native_intro(&other, Some(&w.sheets)));
    assert!(!o.allows_native_intro(&Workbook::new_blank(), Some(&w.sheets)));
    // The old format is readable. Absence is never an instruction to detach.
    let mut encoded = serde_json::to_value(&o).unwrap();
    let sheet = encoded
        .get_mut("sheets")
        .unwrap()
        .get_mut(0)
        .unwrap()
        .as_object_mut()
        .unwrap();
    assert!(sheet.remove("native_vm").is_some());
    let legacy: CellShiftOverlay = serde_json::from_value(encoded).unwrap();
    assert!(legacy.wire_valid());
    assert!(!legacy.allows_native_intro(&local, Some(&w.sheets)));
    let mut changed = w.clone();
    for row in 0..3 {
        changed
            .fixture_sheet_mut(0)
            .set(row, 0, cell_num(70. + row as f64));
    }
    assert!(changed.sheet(0).rich_vm.is_empty());
    assert!(!o.allows_native_intro(&local, Some(&changed.sheets)));
    let cleared = CellShiftOverlay::capture(&changed);
    assert!(cleared.has_native_state() && cleared.wire_valid());
    assert!(cleared.allows_native_intro(&local, Some(&changed.sheets)));
    assert!(!cleared.allows_native_intro(&other, Some(&changed.sheets)));
    let mut applied = changed.clone();
    assert!(cleared.apply_to(&mut applied));
    assert!(applied.sheet(0).rich_vm.is_empty());
    for row in 0..3 {
        assert_eq!(
            applied.sheet(0).value(row, 0),
            Value::Number(70. + row as f64)
        );
    }
}

#[test]
fn native_successor_denial_stashes_only_unsent_normal_cell_in_original_room() {
    use crate::net::NetEvent;
    use crate::test_env::FixtureSheets as _;
    use sheetcore::sync::{Op, ValueWire};

    let env = TestEnv::new("vm05-legacy-successor");
    env.sc("SC_AUTO_SHARE", "0");
    let file = env.path("shared.xlsx");
    let seed = vm05::source(&file, Seed::Rows);
    let mut encoded = serde_json::to_value(CellShiftOverlay::capture(&seed)).unwrap();
    let sheets = encoded["sheets"].as_array_mut().unwrap();
    for sh in sheets {
        assert!(sh.as_object_mut().unwrap().remove("native_vm").is_some());
    }
    let legacy: CellShiftOverlay = serde_json::from_value(encoded).unwrap();
    assert!(legacy.wire_valid() && !legacy.has_native_state());
    let (mut host, mut guest, _) =
        super::connect_native_room(seed, "Grid.xlsx", Some(file.clone()));
    let uid = guest.doc_uid;
    let room = guest.doc.collab.shift_intro.room_id.clone();
    assert!(!room.is_empty() && guest.is_shared_client_source());
    let n = guest.net.as_ref().unwrap();
    let start = n.acked_op_ts().max(guest.doc.collab.peer.as_ref().unwrap().clock) + 100;
    // Real current-generation join above. Model exactly two pending sort rows, an
    // ordinary outside cell and the delivery of a legacy successor's introduction.
    for (i, (row, num)) in [(0, 10.), (1, 20.), (4, 77.)].into_iter().enumerate() {
        let peer = guest.doc.collab.peer.as_mut().unwrap();
        assert!(peer.apply(Op {
            site: peer.site, sheet: 0, row, col: 1, ts: start + i as u64,
            value: ValueWire::Number(num), formula: None,
        }));
        guest.wb.fixture_sheet_mut(0).set(row, 1, cell_num(num));
    }
    guest.wb.dirty = true;
    guest.net.as_mut().unwrap().resume_sort_clocks(vec![(start, start + 2)]);
    let post = |g: &mut crate::SheetApp, e| {
        g.net.as_ref().unwrap().inject_event_for_test(e);
        g.poll_net();
    };
    post(&mut guest, NetEvent::Disconnected("断开".into()));
    post(&mut guest, NetEvent::Connected);
    assert!(!guest.doc.collab.room_lost && !guest.doc.collab.joined_doc);
    let old = sheetcore::sync::negotiate_protocol(14, 13, 13, 13);
    guest.net.as_ref().unwrap().set_protocol_negotiation_for_test(Some(old));
    post(&mut guest, NetEvent::Welcome {
        room_id: format!("{room}-successor"), peers: vec![], delta_sync: false, clock: 8,
    });
    post(&mut guest, NetEvent::ProtocolUpgradeNotice {
        negotiation: old, message: "第 13 代".into(),
    });
    post(&mut guest, NetEvent::CellShiftOverlay { seq: 0, overlay: std::sync::Arc::new(legacy) });
    post(&mut guest, NetEvent::SnapshotDone);
    assert!(guest.net.is_none() && guest.wb.dirty);
    assert!(guest.status.contains(crate::net::UNCONFIRMED_NATIVE_SOURCE), "{}", guest.status);
    assert_eq!(vm05::rgb(&file, &guest.wb, 0, 0, 0), vm05::rgb_for(0));
    assert_eq!(guest.wb.sheet(0).value(4, 1), Value::Number(77.));
    let (owner, ops) = guest.doc.collab.rejoin_outbox.as_ref().expect("retain the ordinary cell");
    assert_eq!(*owner, uid);
    assert_eq!(ops.len(), 1);
    assert_eq!((ops[0].row, ops[0].col, ops[0].ts), (4, 1, start + 2));
    assert!(matches!(&ops[0].value, ValueWire::Number(v) if *v == 77.));
    assert_eq!(guest.doc.collab.rejoin_outbox_meta.as_ref().unwrap().coord.room_id, room);
    guest.leave_session();
    host.leave_session();
}

#[test]
fn full_join_with_different_picture_bytes_keeps_the_guest_original_and_history() {
    let env = TestEnv::new("vm05-before-welcome");
    env.sc("SC_AUTO_SHARE", "0");
    let path = env.path("host.xlsx");
    let seed = vm05::source(&path, Seed::Rows);
    let other = env.path("guest.xlsx");
    assert_different_images(&path, &other);
    let a = std::fs::read(&path).unwrap();
    let b = std::fs::read(&other).unwrap();
    let (mut host, mut guest, _) = begin_native_room(seed, "Grid.xlsx", Some(other.clone()));
    guest.doc.collab.auto_share = true;
    let before = (guest.undo.depth(), guest.wb.dirty, guest.doc_uid);
    let identity = guest.wb.sheet(0).identity;
    assert_eq!(vm05::rgb(&other, &guest.wb, 0, 0, 0), vm05::rgb_for(2));
    poll_until(
        &mut [&mut host, &mut guest],
        8000,
        "generation or source denied without clearing cells",
        |p| p[1].net.is_none() || p[1].doc.collab.joined_doc,
    );
    assert!(
        guest.net.is_none() && !guest.doc.collab.joined_doc && !guest.doc.collab.in_snapshot,
        "{}",
        guest.status
    );
    assert!(
        guest.status.contains(crate::net::UNCONFIRMED_NATIVE_SOURCE),
        "{}",
        guest.status
    );
    assert!(
        guest.doc.collab.auto_share,
        "a package mismatch must not turn off auto-share"
    );
    assert!(
        !guest.status.contains("协作协议版本不兼容"),
        "{}",
        guest.status
    );
    assert_ne!(
        guest.doc.load.notice.as_ref().and_then(|notice| notice.tag),
        Some("collab_protocol_upgrade")
    );
    assert_eq!((guest.undo.depth(), guest.wb.dirty, guest.doc_uid), before);
    assert_eq!(guest.wb.sheet(0).identity, identity);
    assert_eq!(guest.wb.sheet(0).rich_vm.len(), 3);
    assert_eq!(vm05::rgb(&other, &guest.wb, 0, 0, 0), vm05::rgb_for(2));
    assert_eq!(vm05::rgb(&path, &host.wb, 0, 0, 0), vm05::rgb_for(0));
    assert_eq!(std::fs::read(&path).unwrap(), a);
    assert_eq!(std::fs::read(&other).unwrap(), b);
}

#[test]
fn limited_room_refuses_manual_or_declared_shift_before_history_then_allows_plain_band() {
    use crate::test_env::FixtureSheets as _;
    let env = TestEnv::new("vm05-g13-room");
    env.sc("SC_AUTO_SHARE", "0");
    for manual in [false, true] {
        let mut seed = Workbook::new_blank();
        seed.fixture_sheet_mut(0).set(0, 0, cell_num(7.));
        seed.fixture_sheet_mut(0).set(0, 2, cell_num(42.));
        seed.fixture_sheet_mut(0).set(
            0,
            3,
            Cell {
                formula: Some(if manual { "=A1*2" } else { "=A1:A1*2" }.into()),
                value: Value::Number(if manual { 156. } else { 14. }),
            },
        );
        if !manual {
            seed.fixture_sheet_mut(0)
                .set_dynamic_formula_declaration(0, 3, true);
        }
        seed.calc_manual = manual;
        let (mut h, mut g, port) = super::connect_native_room(seed, "Limited.xlsx", None);
        for a in [&mut *h, &mut *g] {
            a.doc.calc.manual_calc = manual;
        }
        let old = std::thread::spawn(move || handshake_peer(port, "Limited.xlsx", 7, 14, true));
        poll_until(&mut [&mut h, &mut g], 8000, "register the third member", |_| {
            old.is_finished()
        });
        let (_reader, _session, reply) = old.join().unwrap();
        assert_eq!(reply["t"], "Welcome", "{reply}");
        // Such a member is refused at the door now. The later refusal must hold on its own.
        let room = h.net.as_ref().unwrap();
        room.simulate_retired_reader_for_test(7, sheetcore::sync::PROTOCOL_GEN_NATIVE_SHIFT - 1);
        assert!(!room.supports_native_shift());
        assert!(h.net.as_ref().unwrap().supports_paste_arrays_links());
        // The previous writer did not know about these fields, so its
        // request itself cannot tell a mixed-generation host to refuse.
        let legacy = legacy_request(&h.wb);
        let err = h
            .validate_room_shift_request(7, sheetcore::sync::CellShiftPhase::Forward, legacy)
            .unwrap_err();
        assert_eq!(err, crate::net::NATIVE_SHIFT_NEEDS_UPGRADE);
        let before = (h.undo.depth(), h.wb.dirty, h.doc_gen);
        crate::cell_shift_band_tests::select(&mut h, (0, 0, 0, 0));
        h.shift_cells(true, false);
        assert!(h.status.contains("升级"), "{}", h.status);
        assert_eq!((h.undo.depth(), h.wb.dirty, h.doc_gen), before);
        for a in [&*h, &*g] {
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(7.));
            assert_eq!(a.wb.sheet(0).value(1, 0), Value::Empty);
            assert_eq!(a.wb.sheet(0).is_declared_dynamic_formula(0, 3), !manual);
            assert!(!a.net.as_ref().unwrap().pending_structure());
        }
        // D1 references A1, not C1. Moving C alone needs no new wire fields.
        crate::cell_shift_band_tests::select(&mut h, (0, 2, 0, 2));
        h.shift_cells(true, false);
        poll_until(
            &mut [&mut h, &mut g],
            8000,
            "old compatible operation",
            |p| {
                p.iter().all(|a| {
                    a.wb.sheet(0).value(1, 2) == Value::Number(42.)
                        && !a.net.as_ref().unwrap().pending_structure()
                })
            },
        );
    }
}

#[test]
fn a_snapshot_rebase_does_not_certify_the_retained_images_even_after_another_save() {
    use crate::test_env::FixtureSheets as _;
    let env = TestEnv::new("vm05-rebase");
    let local_path = env.path("local.xlsx");
    let mut local = vm05::source(&local_path, Seed::Rows);
    let local_bytes = std::fs::read(&local_path).unwrap();
    let sibling = env.path("remote.xlsx");
    assert_different_images(&local_path, &sibling);
    let mut host = xlsx::load(&sibling).unwrap();
    let first = host.shared_disk_digest_for_current_path().unwrap();
    assert!(local.rebase_shared_ooxml_disk_base(first, None));
    assert!(!CellShiftOverlay::capture(&host).allows_native_intro(&local, Some(&host.sheets)));
    host.fixture_sheet_mut(0).set(0, 1, cell_num(85.));
    xlsx::save_atomic(&sibling, &host).unwrap();
    let updated = xlsx::load(&sibling).unwrap();
    let saved = updated.shared_disk_digest_for_current_path().unwrap();
    assert_ne!(saved, first);
    assert!(
        local.accept_shared_ooxml_revision(sheetcore::sync::OoxmlSaveRevision {
            previous: first,
            saved,
        })
    );
    assert!(
        !CellShiftOverlay::capture(&updated).allows_native_intro(&local, Some(&updated.sheets))
    );
    assert_eq!(vm05::rgb(&local_path, &local, 0, 0, 0), vm05::rgb_for(0));
    assert_eq!(vm05::rgb(&sibling, &updated, 0, 0, 0), vm05::rgb_for(2));
    assert_eq!(std::fs::read(&local_path).unwrap(), local_bytes);
}

#[cfg(test)]
fn legacy_request(wb: &Workbook) -> std::sync::Arc<sheetcore::cell_shift_patch::CellShiftPatch> {
    use crate::test_env::FixtureSheets as _;
    use sheetcore::{cell_shift_patch::CellShiftPatch, cells::Shift, structural::CellShift};
    let mut old = wb.clone();
    old.calc_manual = false;
    old.fixture_sheet_mut(0)
        .set_dynamic_formula_declaration(0, 3, false);
    let op = CellShift::new((0, 0, 0, 0), Shift::Vertical, true);
    let patch = CellShiftPatch::prepare(&old, 0, op).unwrap();
    let bytes = serde_json::to_vec(&patch).unwrap();
    let parsed: CellShiftPatch = serde_json::from_slice(&bytes).unwrap();
    assert!(parsed.wire_valid() && !parsed.needs_native_shift());
    std::sync::Arc::new(parsed)
}

#[test]
fn legacy_host_replay_cannot_silently_discard_manual_results_or_stationary_declarations() {
    use crate::test_env::FixtureSheets as _;
    use sheetcore::sync::CellShiftPhase;
    let env = TestEnv::new("vm05-g13-replay");
    env.sc("SC_AUTO_SHARE", "0");
    for (manual, declared) in [(false, false), (false, true), (true, false)] {
        let mut w = Workbook::new_blank();
        w.calc_manual = manual;
        w.fixture_sheet_mut(0).set(0, 0, cell_num(7.));
        w.fixture_sheet_mut(0).set(
            0,
            3,
            Cell {
                formula: Some(if declared { "=A1:A1*2" } else { "=A1*2" }.into()),
                value: Value::Number(if manual { 83. } else { 14. }),
            },
        );
        w.fixture_sheet_mut(0)
            .set_dynamic_formula_declaration(0, 3, declared);
        let path = env.path(&format!("replay-{manual}-{declared}.xlsx"));
        xlsx::save_atomic(&path, &w).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let (mut h, mut g, _) = super::connect_native_room(
            xlsx::load(&path).unwrap(),
            "Replay.xlsx",
            Some(path.clone()),
        );
        g.doc.calc.manual_calc = manual;
        assert_eq!(g.wb.calc_manual, manual);
        assert_eq!(g.wb.sheet(0).is_declared_dynamic_formula(0, 3), declared);
        let old = legacy_request(&g.wb);
        if manual || declared {
            // The rejected commit must also preserve a pending image that
            // belongs to an unrelated cell, with no floating image fallback.
            g.wb.fixture_sheet_mut(0).set(
                8,
                5,
                Cell {
                    value: Value::Empty,
                    formula: Some(r#"=DISPIMG("ID_REPLAY_WAITING",1)"#.into()),
                },
            );
            g.doc.collab.media.reset_from_manifest(
                42,
                true,
                Vec::new(),
                vec![crate::collab_media::PendingCellImageMeta {
                    id: "ID_REPLAY_WAITING".into(),
                    ext: "png".into(),
                    alt: "remote".into(),
                    width: 16,
                    height: 16,
                    sha256: [0x5A; 32],
                    byte_len: 128,
                    needs_fetch: true,
                }],
                false,
            );
            assert!(g.doc.collab.media.has_unhydrated_remote_dispimg(&g.wb));
        }
        // Inject a previous-generation *commit* at the replay boundary.
        // Initial sync and the shared file came through the regular room.
        g.net
            .as_ref()
            .unwrap()
            .set_protocol_negotiation_for_test(Some(sheetcore::sync::negotiate_protocol(14, 13, 13, 12)));
        let before = (
            g.undo.depth(),
            g.doc_gen,
            g.wb.dirty,
            g.wb.sheet(0).value(0, 3),
        );
        let ok = g.commit_room_cell_shift(1, 910, CellShiftPhase::Forward, old, 125);
        if manual || declared {
            assert!(!ok && g.net.is_none(), "{}", g.status);
            assert!(g.status.contains("升级"), "{}", g.status);
            assert_eq!(
                before,
                (
                    g.undo.depth(),
                    g.doc_gen,
                    g.wb.dirty,
                    g.wb.sheet(0).value(0, 3)
                )
            );
            assert_eq!(g.wb.sheet(0).value(0, 0), Value::Number(7.));
            assert_eq!(g.wb.sheet(0).value(1, 0), Value::Empty);
            assert_eq!(g.wb.sheet(0).is_declared_dynamic_formula(0, 3), declared);
            assert!(g.wb.sheet(0).formula_of(0, 3).unwrap().contains("A1"));
            assert!(g.doc.collab.delegated_save_pending.is_none());
            assert!(!g.doc.collab.media.has_pending());
            assert!(g.doc.collab.media.has_unhydrated_remote_dispimg(&g.wb));
            // A guest's Ctrl+S is refused at the shared source first. A rescue
            // copy also has to fail the independent missing-picture check.
            g.save(false);
            assert!(
                g.tasks.saving.is_none() && g.status.contains("重新连接协作主持人"),
                "{}",
                g.status
            );
            assert!(crate::doc_io::save::media_known_missing(
                &g.wb,
                &mut g.tasks,
                &g.doc.collab.media
            ));
        } else {
            assert!(ok && g.net.is_some(), "{}", g.status);
            assert_eq!(g.wb.sheet(0).value(1, 0), Value::Number(7.));
            assert!(g.wb.sheet(0).formula_of(0, 3).unwrap().contains("A2"));
            g.leave_session();
        }
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        h.leave_session();
    }
}
