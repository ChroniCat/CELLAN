#![cfg(test)]
use super::*;

#[test]
fn external_pivot_requires_matching_file_and_deletion_retires_getpivotdata_on_both_peers() {
    use sheetcore::{cell_shift_patch::CellShiftOverlay, xlsx};
    let env = crate::test_env::TestEnv::new("m4x-external-pivots");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for mode in ["guest-delete", "host-delete"] {
        let path = env.path(&format!("ep-{mode}.xlsx"));
        let title = path.file_name().unwrap().to_str().unwrap();
        let f = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/pivot-review/native-pivot-controls.xlsx");
        std::fs::copy(f, &path).unwrap();
        {
            sheetcore::patch::rewrite_zip_where(
                &path,
                |part| part == "xl/pivotCache/pivotCacheDefinition1.xml",
                |_, data| {
                    let xml = String::from_utf8(data).unwrap();
                    let s = xml.find("<cacheSource ").unwrap();
                    let e = xml.find("</cacheSource>").unwrap() + 14;
                    format!(
                        "{}<cacheSource type=\"external\" connectionId=\"96\"/>{}",
                        &xml[..s],
                        &xml[e..]
                    )
                    .into_bytes()
                },
            )
            .unwrap();
        }
        let mut raw = xlsx::load(&path).unwrap();
        if mode == "host-delete" {
            // On a separate real package, adopting a successful save must
            // invalidate both locally held and in-flight restoration attempts.
            use sheetcore::pivot_sync::PivotSyncPatch;
            let copy = env.path("ep-saved.xlsx");
            std::fs::copy(&path, &copy).unwrap();
            let mut saved = xlsx::load(&copy).unwrap();
            let part = saved.external_pivots[0].part.clone();
            let edit = PivotSyncPatch::external_delete_edit(&saved, 0, &part).unwrap();
            let delete = PivotSyncPatch::external_patch(&saved, &edit, false).unwrap();
            delete.apply_to_workbook(&mut saved).unwrap();
            let restore = PivotSyncPatch::external_patch(&saved, &edit, true).unwrap();
            xlsx::save_atomic_with_receipt(&copy, &saved).unwrap().apply_to(&mut saved);
            assert!(xlsx::load(&copy).unwrap().external_pivots.is_empty());
            assert!(saved.retired_external_pivots.is_empty());
            assert!(PivotSyncPatch::external_patch(&saved, &edit, true).is_err());
            assert!(restore.apply_to_workbook(&mut saved).is_err());
            assert!(saved.external_pivots.is_empty());
        }
        let merge = (4, 1, 4, 2);
        raw.sheet_mut(0).merge_ranges([merge]);
        let formula = "=GETPIVOTDATA(\"Sales\",$B$5)";
        raw.sheet_mut(0).set(1, 11, cell_formula(formula));
        sheetcore::formula::recalc_all_force(&mut raw);
        let expected = raw.sheet(0).value(1, 11);
        let part = raw.external_pivots[0].part.clone();
        let mut late = raw.clone();

        let overlay = CellShiftOverlay::capture(&raw);
        assert!(overlay.allows_external_pivot_intro(&raw));
        let mut blank = Workbook::new_blank();
        blank.sheet_mut(0).set(1, 1, cell_formula("=1+2"));
        assert!(!overlay.apply_to_adopting_sheets(&mut blank));
        assert_eq!(blank.sheet(0).formula_of(1, 1), Some("=1+2"));
        let mut stale = raw.clone();
        stale.external_pivots.clear();
        assert!(!CellShiftOverlay::capture(&stale).allows_external_pivot_intro(&raw));
        stale
            .pivots_removed_parts
            .push(raw.external_pivots[0].part.clone());
        assert!(CellShiftOverlay::capture(&stale).allows_external_pivot_intro(&raw));
        let mut mismatch = raw.clone();
        mismatch.path = None;
        assert!(!overlay.allows_external_pivot_intro(&mismatch));
        if mode == "guest-delete" {
            let (mut host, mut guest, _) = begin_room(raw.clone(), title, None, false);
            guest.wb.sheet_mut(0).set(1, 1, cell_formula("=1+2"));
            let depth = guest.undo.depth();
            poll_until(&mut [&mut host, &mut guest], 8000, "blank guest refused", |peers| {
                peers[1].net.is_none()
            });
            assert!(!guest.doc.collab.joined_doc);
            assert_eq!(guest.wb.sheet(0).formula_of(1, 1), Some("=1+2"));
            assert_eq!(guest.undo.depth(), depth);
            host.leave_session();
        }
        let (mut h, mut g, _) = begin_room(raw, title, Some(path.clone()), true);
        wait_for_room(&mut h, &mut g);
        assert!(g.external_pivot_at((6, 2)).is_some());
        let host_actor = mode == "host-delete";
        let (h_before, g_before) = (h.undo.depth(), g.undo.depth());
        assert!(g.wb.sheet(0).merges.iter().any(|r| *r == merge));
        let actor: &mut SheetApp = if mode == "host-delete" {
            &mut h
        } else {
            &mut g
        };
        actor.sel = (6, 2);
        actor.sel_end = actor.sel;
        actor.external_pivot_command("PivotDelete");
        if !host_actor {
            assert_eq!(actor.undo.depth(), g_before);
            assert!(actor.external_pivot_at((6, 2)).is_some(), "{}", actor.status);
        }
        poll_until(&mut [&mut h, &mut g], 8000, "external pivot removed", |a| {
            a.iter().all(|p| p.wb.external_pivots.is_empty())
        });
        for peer in [&mut h, &mut g] {
            assert!(peer.external_pivot_at((6, 2)).is_none());
            assert!(!peer.wb.sheet(0).merges.iter().any(|r| *r == merge));
            assert!(
                matches!(peer.wb.sheet(0).value(1, 11), sheetcore::Value::Error(_)),
                "{:?}",
                peer.wb.sheet(0).value(1, 11)
            );
        }
        assert_eq!(h.undo.depth().0, h_before.0 + usize::from(host_actor));
        assert_eq!(g.undo.depth().0, g_before.0 + usize::from(!host_actor));
        let deleted = CellShiftOverlay::capture(&h.wb);
        assert!(!deleted.allows_external_pivot_intro(&blank));
        assert!(deleted.allows_external_pivot_intro(&late));
        assert!(deleted.apply_to_adopting_sheets(&mut late));
        assert!(late.external_pivots.is_empty());
        let actor: &mut SheetApp = if host_actor { &mut h } else { &mut g };
        let step = actor.undo.top_undo_id().unwrap();
        assert!(actor.apply_undo_single(false), "{}", actor.status);
        if !host_actor {
            assert_eq!(actor.undo.top_undo_id(), Some(step));
            // Pause the validation reply before the network thread can commit.
            // Neither the timer nor Ctrl+S may strip the backing parts now.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
            let (site, patch, reply) = loop {
                let event = h.net.as_ref().unwrap().events.recv_timeout(
                    deadline.saturating_duration_since(std::time::Instant::now())
                ).expect("external report validation");
                if let crate::net::NetEvent::CheckPivotSync { site, patch, reply } = event {
                    break (site, patch, reply);
                }
                assert!(h.net.as_ref().unwrap().mark_event_applying(&event).is_none());
            };
            let accepted = h.validate_pivot_sync_request(site, patch).unwrap();
            assert!(h.net.as_ref().unwrap().has_pending_host_writes());
            assert!(h.net.as_ref().unwrap().set_room_autosave(true));
            h.tasks.last_edit = Some(std::time::Instant::now() - std::time::Duration::from_secs(60));
            h.tick_autosave(None);
            assert!(h.tasks.saving.is_none() && h.wb.dirty);
            h.save(false);
            assert!(h.tasks.saving.is_none() && h.tasks.manual_save_queued, "{}", h.status);
            reply.send(Ok(accepted)).unwrap();
        }
        poll_until(&mut [&mut h, &mut g], 8000, "external pivot restored", |a| {
            a.iter().all(|p| p.wb.external_pivots.len() == 1)
        });
        for peer in [&mut h, &mut g] {
            let restored = peer.external_pivot_at((6, 2)).unwrap();
            assert_eq!(restored.part, part);
            assert_eq!(restored.controls.len(), 2);
            assert!(peer.wb.sheet(0).merges.iter().any(|r| *r == merge));
            assert_eq!(peer.wb.sheet(0).value(8, 5), sheetcore::Value::Number(140.0));
            assert_eq!(peer.wb.sheet(0).value(1, 11), expected);
            assert!(!peer.wb.pivots_removed_parts.contains(&part));
        }
        let restored = CellShiftOverlay::capture(&h.wb);
        assert!(restored.allows_external_pivot_intro(&late));
        assert!(restored.apply_to_adopting_sheets(&mut late));
        assert_eq!(late.external_pivots[0].part, part);
        let actor: &mut SheetApp = if host_actor { &mut h } else { &mut g };
        assert_eq!(actor.undo.top_redo_id(), Some(step));
        assert!(actor.apply_undo_single(true), "{}", actor.status);
        poll_until(&mut [&mut h, &mut g], 8000, "external pivot deleted again", |a| {
            a.iter().all(|p| p.wb.external_pivots.is_empty())
        });
        let actor: &mut SheetApp = if host_actor { &mut h } else { &mut g };
        assert_eq!(actor.undo.top_undo_id(), Some(step));
        actor.wb.sheet_mut(0).set(6, 2, cell_formula("=21+21"));
        assert!(!actor.apply_undo_single(false));
        assert_eq!(actor.undo.top_undo_id(), Some(step));
        assert_eq!(actor.wb.sheet(0).formula_of(6, 2), Some("=21+21"));
        assert!(actor.wb.external_pivots.is_empty());
        g.leave_session();
        h.leave_session();
    }
}
