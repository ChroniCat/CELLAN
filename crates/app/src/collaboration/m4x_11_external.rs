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
        let formula = "=GETPIVOTDATA(\"Sales\",$B$5)";
        raw.sheet_mut(0).set(1, 11, cell_formula(formula));
        sheetcore::formula::recalc_all_force(&mut raw);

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
        let actor: &mut SheetApp = if mode == "host-delete" {
            &mut h
        } else {
            &mut g
        };
        actor.sel = (6, 2);
        actor.sel_end = actor.sel;
        actor.external_pivot_command("PivotDelete");
        poll_until(&mut [&mut h, &mut g], 8000, "external pivot removed", |a| {
            a.iter().all(|p| p.wb.external_pivots.is_empty())
        });
        for peer in [&mut h, &mut g] {
            assert!(peer.external_pivot_at((6, 2)).is_none());
            sheetcore::formula::recalc_all_force(&mut peer.wb);
            assert!(
                matches!(peer.wb.sheet(0).value(1, 11), sheetcore::Value::Error(_)),
                "{:?}",
                peer.wb.sheet(0).value(1, 11)
            );
        }
        g.leave_session();
        h.leave_session();
    }
}
