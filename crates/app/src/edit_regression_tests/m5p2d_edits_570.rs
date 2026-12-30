#![cfg(test)]
use super::*;

#[test]
fn m5p2d_570_paste_special_comments_preserves_copy_snapshot_across_books() {
    let env = crate::test_env::TestEnv::new("paste-special-comment-snapshot");
    let ctx = egui::Context::default();
    for (cross, multiple, n) in [
        (false, false, 1),
        (false, true, 1025),
        (true, false, 1025),
        (true, true, 1),
    ] {
        let mut a = app();
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        let note = |r, c, t: &str| sheetcore::notes::Note {
            r,
            c,
            text: t.into(),
            author: "A".into(),
        };
        a.wb.sheet_mut(0).set(0, 0, number(1.));
        a.wb.sheet_mut(0)
            .notes
            .insert(sheetcore::CellRef::new(0, 0), note(0, 0, "src"));
        a.sel = (0, 0);
        a.sel_end = (n - 1, 0);
        a.clip_copy(false, &ctx);
        let stamp = a.clipboard.clip_stamp.clone();
        if cross {
            a.open_in_new_tab(std::path::PathBuf::new());
        }
        a.wb.sheet_mut(0)
            .notes
            .insert(sheetcore::CellRef::new(0, 0), note(0, 0, "other"));
        a.wb.sheet_mut(0)
            .notes
            .insert(sheetcore::CellRef::new(0, 2), note(0, 2, "prior"));
        a.sel = (0, 2);
        a.sel_end = a.sel;
        if multiple {
            a.sel_end = (n - 1, 2);
            a.doc.view.extra_sel = vec![(0, 4, n - 1, 4)];
            a.doc.view.bump_extra_sel_rev();
        }
        let depth = a.undo.depth().0;
        a.dialogs.cell_sheet.ps_kind = 8;
        if cross && n == 1 {
            a.paste_special_apply_text(&ctx, Some("different clipboard".into()));
            assert_eq!(a.undo.depth().0, depth);
            assert_eq!(
                a.wb.sheet(0).notes[&sheetcore::CellRef::new(0, 2)].text,
                "prior"
            );
        }
        a.paste_special_apply_text(&ctx, stamp);
        assert_eq!(
            a.undo.depth().0,
            depth + 1,
            "cross={cross}, multi={multiple}, n={n}, {}",
            a.status
        );
        let check = |wb: &Workbook| {
            for c in [2, 4] {
                if c == 4 && !multiple {
                    continue;
                }
                assert_eq!(
                    wb.sheet(0)
                        .notes
                        .get(&sheetcore::CellRef::new(0, c))
                        .unwrap()
                        .text,
                    "src"
                );
            }
        };
        check(&a.wb);
        let p = env.path(&format!("{cross}-{multiple}.xlsx"));
        sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
        check(&sheetcore::xlsx::load(&p).unwrap());
        a.do_undo(false);
        assert_eq!(
            a.wb.sheet(0)
                .notes
                .get(&sheetcore::CellRef::new(0, 2))
                .unwrap()
                .text,
            "prior"
        );
        a.do_undo(true);
        check(&a.wb);
    }
}
