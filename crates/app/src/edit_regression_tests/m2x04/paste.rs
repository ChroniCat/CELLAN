#![cfg(test)] // TEST-ONLY, loaded by its existing test parent.
use super::*;
use crate::test_env::FixtureSheets as _;
use sheetcore::formula::recalc_all_force;

#[test] // #997
fn series_stop_count_is_measured_in_writable_rows() {
    let env = TestEnv::new("m2x04-series");
    env.sc("SC_AUTO_SHARE", "0");
    for end in [1, 4] {
        for hidden in [false, true] {
            let mut a = fresh(&egui::Context::default());
            let sh = a.wb.fixture_sheet_mut(0);
            sh.set(1, 0, number(1.));
            sh.set(5, 0, number(999.));
            if hidden {
                sh.set(2, 0, number(99.));
                sh.hidden_rows.insert(2);
            }
            select(&mut a, (1, 0, end, 0));
            a.open_fill_series_dlg();
            let mut cfg = a.dialogs.cell_sheet.fill_series_dlg.take().unwrap();
            cfg.stop = "3".into();
            a.apply_fill_series(&cfg);
            let series = |w: &Workbook| (1..=5).map(|r| w.sheet(0).value(r, 0)).collect::<Vec<_>>();
            let mut want = vec![Value::Number(1.), Value::Number(2.), Value::Number(3.)];
            if hidden {
                want.insert(1, Value::Number(99.));
            } else {
                want.push(Value::Empty);
            }
            want.push(Value::Number(999.));
            assert_eq!(series(&a.wb), want, "end={end} {}", a.status);
            assert_eq!(a.undo.depth(), (1, 0));
            assert!(a.apply_undo(false));
            assert_eq!(
                a.wb.sheet(0).value(2, 0),
                if hidden {
                    Value::Number(99.)
                } else {
                    Value::Empty
                }
            );
            assert_eq!(a.wb.sheet(0).value(4, 0), Value::Empty);
        }
    }
}

#[test] // #497
fn sparse_source_budget_counts_packed_columns_including_embedded_photos() {
    use sheetcore::cell_images::{CellImage, resolve};
    let env = TestEnv::new("m2x04-packed");
    env.sc("SC_AUTO_SHARE", "0");
    let rgb = [21, 39, 71, 255];
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(2, 2, image::Rgba(rgb))
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    for col in [7, MAX_COLS - 1] {
        for photo in [false, true] {
            for visible_only in [false, true] {
                let ctx = egui::Context::default();
                let mut a = fresh(&ctx);
                if photo {
                    a.wb.cell_images.insert(
                        "ID_V".into(),
                        CellImage {
                            data: std::sync::Arc::new(bytes.get_ref().clone()),
                            ext: "png".into(),
                            alt: "source".into(),
                            width: 2,
                            height: 2,
                        },
                    );
                    a.wb.cell_image_catalog.insert("ID_V".into());
                    a.wb.fixture_sheet_mut(0)
                        .set(0, 0, formula(r#"=DISPIMG("ID_V",1)"#));
                } else {
                    a.wb.fixture_sheet_mut(0).set(0, 0, text("A"));
                }
                for (r, num) in [(0, 25.), (39, 26.)] {
                    a.wb.fixture_sheet_mut(0).set(r, col, number(num));
                }
                a.wb.fixture_sheet_mut(0).set(0, 5, number(999.));
                select(&mut a, (0, 0, 39, 0));
                also(&mut a, (0, col, 39, col));
                a.clip_copy(false, &ctx);
                let targets = if visible_only { vec![12] } else { vec![3, 8] };
                let first = targets[0];
                select(&mut a, (0, first, 39, first + 1));
                if visible_only {
                    a.paste_values_visible(&ctx);
                } else {
                    also(&mut a, (0, 8, 39, 9));
                    a.clip_paste(false, None);
                }
                for c in &targets {
                    let c = *c;
                    assert_eq!(
                        a.wb.sheet(0).value(0, c + 1),
                        Value::Number(25.),
                        "{col}/{photo}/{visible_only} {}",
                        a.status
                    );
                    assert_eq!(a.wb.sheet(0).value(39, c + 1), Value::Number(26.));
                    if photo && !visible_only {
                        let f = a.wb.sheet(0).formula_of(0, c).unwrap();
                        let id = resolve(&a.wb, 0, 0, c, f).unwrap().source;
                        let img = image::load_from_memory(&a.wb.cell_images[&id].data)
                            .unwrap()
                            .to_rgba8();
                        assert_eq!(img.get_pixel(0, 0).0, rgb);
                    }
                }
                assert_eq!(a.wb.sheet(0).value(0, 5), Value::Number(999.));
                assert_eq!(a.undo.depth(), (1, 0));
                assert!(a.apply_undo(false));
                for c in targets {
                    assert_eq!(a.wb.sheet(0).value(0, c + 1), Value::Empty);
                }
                assert_eq!(a.wb.sheet(0).value(39, col), Value::Number(26.));
            }
        }
    }
}

#[test] // #987
fn paste_link_never_creates_a_summed_hidden_follower() {
    let env = TestEnv::new("m2x04-links");
    env.sc("SC_AUTO_SHARE", "0");
    for (merge, n) in [(false, 2), (true, 1), (true, 2)] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        let sh = a.wb.fixture_sheet_mut(0);
        sh.set(0, 0, number(100.));
        sh.set(0, 1, number(900.));
        sh.set(1, 5, formula("=SUM(D1:E1)"));
        if merge {
            sh.merge_range(0, 3, 0, 4);
        }
        recalc_all_force(&mut a.wb);
        select(&mut a, (0, 0, 0, n - 1));
        a.ribbon_action("Copy", &ctx);
        select(&mut a, (0, 3, 0, 3));
        let before = state(&a);
        let status = a.status.clone();
        a.ribbon_action("PasteLink", &ctx);
        let reject = merge && n == 2;
        if reject {
            assert_eq!(state(&a), before);
            assert!(!a.status.is_empty() && a.status != status);
        } else {
            assert_eq!(a.undo.depth(), (1, 0));
        }
        let check = |w: &mut Workbook| {
            recalc_all_force(w);
            let sh = w.sheet(0);
            assert_eq!(sh.merge_at(0, 4).is_some(), merge);
            assert_eq!(sh.formula_of(0, 3).is_some(), !reject);
            assert_eq!(sh.formula_of(0, 4).is_some(), !merge);
            assert_eq!(
                sh.value(1, 5),
                Value::Number(if reject {
                    0.
                } else if merge {
                    100.
                } else {
                    1000.
                })
            );
        };
        check(&mut a.wb);
        check(&mut reopened(&env, &format!("link-{merge}-{n}.xlsx"), &a));
        if !reject {
            assert!(a.apply_undo(false));
            for c in [3, 4] {
                assert!(a.wb.sheet(0).formula_of(0, c).is_none());
            }
        }
    }
}

#[test] // #598
fn merged_note_fan_in_preserves_the_original_on_first_undo() {
    use sheetcore::{CellRef, notes::Note};
    let env = TestEnv::new("m2x04-notes");
    env.sc("SC_AUTO_SHARE", "0");
    for merged in [false, true] {
        for prior in [false, true] {
            let ctx = egui::Context::default();
            let mut a = fresh(&ctx);
            let note = |r, c, t: &str| Note {
                r,
                c,
                text: t.into(),
                author: "demo".into(),
            };
            let s = a.wb.fixture_sheet_mut(0);
            for (c, t) in [(0, "A"), (1, "B")] {
                s.set(0, c, number(33. + f64::from(c)));
                s.notes.insert(CellRef::new(0, c), note(0, c, t));
            }
            if merged {
                s.merge_range(4, 0, 4, 1);
            }
            if prior {
                s.notes.insert(CellRef::new(4, 0), note(4, 0, "prior"));
            }
            select(&mut a, (0, 0, 0, 1));
            a.clip_copy(false, &ctx);
            let stamp = a.clipboard.clip_stamp.clone();
            select(&mut a, (4, 0, 4, 0));
            a.dialogs.cell_sheet.ps_kind = 8;
            let notes = |w: &Workbook| {
                [0, 1].map(|c| {
                    w.sheet(0)
                        .notes
                        .get(&CellRef::new(4, c))
                        .map(|n| n.text.clone())
                })
            };
            let before = notes(&a.wb);
            a.paste_special_apply_text(&ctx, stamp);
            let after = if merged {
                [Some("B".into()), None]
            } else {
                [Some("A".into()), Some("B".into())]
            };
            assert_eq!(notes(&a.wb), after, "{}", a.status);
            assert_eq!(
                notes(&reopened(&env, &format!("note-{merged}-{prior}.xlsx"), &a)),
                after
            );
            assert_eq!(a.undo.depth(), (1, 0));
            assert!(a.apply_undo(false));
            assert_eq!(notes(&a.wb), before);
            assert!(a.apply_undo(true));
            assert_eq!(notes(&a.wb), after);
        }
    }
}

#[test]
fn repeated_paste_comments_reads_the_copied_pair_after_overlap() {
    use sheetcore::{CellRef, notes::Note};
    let env = TestEnv::new("m2x04-notes-repeat");
    env.sc("SC_AUTO_SHARE", "0");
    for multi in [false, true] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        let sh = a.wb.fixture_sheet_mut(0);
        for (r, c, text) in [(0, 0, "A"), (0, 1, "B"), (4, 1, "prior"), (7, 1, "prior")] {
            sh.set(r, c, number(33. + f64::from(c)));
            sh.notes.insert(CellRef::new(r, c), Note {
                r, c, author: "demo".into(), text: text.into(),
            });
        }
        sh.notes_dirty = true;
        select(&mut a, (0, 0, 0, 1));
        a.clip_copy(false, &ctx);
        assert!(a.clipboard.clip_metadata_captured);
        let stamp = a.clipboard.clip_stamp.clone();
        let check = |w: &Workbook, r, first: Option<&str>, second: &str| {
            let sh = w.sheet(0);
            assert_eq!(sh.notes.get(&CellRef::new(r, 0)).map(|n| n.text.as_str()), first);
            assert_eq!(sh.notes.get(&CellRef::new(r, 1)).unwrap().text, second);
            assert_eq!(sh.value(r, 1), Value::Number(34.));
        };
        // B1 now carries A, but the clipboard must keep B at source offset 1.
        select(&mut a, (0, 1, 0, 2));
        a.dialogs.cell_sheet.ps_kind = 8;
        a.paste_special_apply_text(&ctx, stamp.clone());
        check(&a.wb, 0, Some("A"), "A");
        assert_eq!(a.wb.sheet(0).notes.get(&CellRef::new(0, 2)).unwrap().text, "B");
        assert!(a.clipboard.clip_metadata_captured);
        select(&mut a, (4, 0, 4, 1));
        if multi {
            also(&mut a, (7, 0, 7, 1));
        }
        a.dialogs.cell_sheet.ps_kind = 8;
        a.paste_special_apply_text(&ctx, stamp);
        check(&a.wb, 4, Some("A"), "B");
        check(&a.wb, 7, multi.then_some("A"), if multi { "B" } else { "prior" });
        assert_eq!(a.undo.depth(), (2, 0));
        assert!(a.apply_undo(false));
        check(&a.wb, 4, None, "prior");
        check(&a.wb, 7, None, "prior");
        check(&a.wb, 0, Some("A"), "A");
        assert!(a.apply_undo(false));
        check(&a.wb, 0, Some("A"), "B");
        assert!(!a.wb.sheet(0).notes.contains_key(&CellRef::new(0, 2)));
    }
}

#[test]
fn paste_comments_many_to_one_keeps_the_final_pair_even_if_the_summary_did_not_change() {
    use sheetcore::{
        CellRef,
        notes::{Note, ThreadEntry, ThreadedComment},
    };
    let env = TestEnv::new("m2x04-notes-pair");
    env.sc("SC_AUTO_SHARE", "0");
    for multi in [false, true] {
        // First, Final, Existing. 0 no comment, 1 traditional, 2 threaded.
        for (first, last, prior) in [(2, 1, 0), (1, 2, 1), (1, 1, 2), (1, 1, 1), (2, 0, 1)] {
            let ctx = egui::Context::default();
            let mut a = fresh(&ctx);
            let sh = a.wb.fixture_sheet_mut(0);
            let rows: &[u32] = if multi { &[4, 7] } else { &[4] };
            let seed = |sh: &mut sheetcore::model::Sheet, r: u32, c: u32, kind: u8, text: &str| {
                if kind == 0 {
                    return;
                }
                let pos = CellRef::new(r, c);
                let note = if kind == 1 {
                    Note {
                        r,
                        c,
                        text: text.into(),
                        author: "demo".into(),
                    }
                } else {
                    let thread = ThreadedComment {
                        r,
                        c,
                        resolved: false,
                        entries: vec![ThreadEntry {
                            id: format!("{{9CA93457-FCA7-4950-AF34-{r:06X}{c:06X}}}"),
                            author: "demo".into(),
                            timestamp: "2026-01-02T00:00:00Z".into(),
                            text: text.into(),
                        }],
                    };
                    let note = thread.summary_note();
                    sh.threads.insert(pos, thread);
                    sh.threads_dirty = true;
                    note
                };
                sh.notes.insert(pos, note);
                sh.notes_dirty = true;
            };
            sh.set(0, 0, number(33.));
            sh.set(0, 1, number(34.));
            seed(sh, 0, 0, first, "first");
            seed(sh, 0, 1, last, "winner");
            for &r in rows {
                sh.set(r, 0, number(77.));
                sh.merge_range(r, 0, r, 1);
                seed(sh, r, 0, prior, "winner");
            }
            select(&mut a, (0, 0, 0, 1));
            a.clip_copy(false, &ctx);
            let stamp = a.clipboard.clip_stamp.clone();
            select(&mut a, (4, 0, 4, 1));
            if multi {
                also(&mut a, (7, 0, 7, 1));
            }
            a.dialogs.cell_sheet.ps_kind = 8;
            let check = |w: &Workbook, kind: u8, text: &str| {
                let sh = w.sheet(0);
                for &r in rows {
                    let dest = CellRef::new(r, 0);
                    assert_eq!(sh.value(r, 0), Value::Number(77.));
                    let n = sh.notes.get(&dest);
                    assert_eq!(
                        n.map(|n| (n.r, n.c, n.text.as_str())),
                        (kind != 0).then_some((r, 0, text)),
                        "multi={multi} first={first} last={last} prior={prior} expected={kind}"
                    );
                    let t = sh.threads.get(&dest);
                    assert_eq!(
                        t.map(|t| (t.r, t.c, t.summary_text())),
                        (kind == 2).then(|| (r, 0, text.to_owned()))
                    );
                    assert!(!sh.notes.contains_key(&CellRef::new(r, 1)));
                    assert!(!sh.threads.contains_key(&CellRef::new(r, 1)));
                }
                assert_eq!(sh.value(0, 0), Value::Number(33.));
                assert_eq!(sh.value(0, 1), Value::Number(34.));
                assert_eq!(sh.threads.contains_key(&CellRef::new(0, 0)), first == 2);
                assert_eq!(sh.threads.contains_key(&CellRef::new(0, 1)), last == 2);
            };
            check(&a.wb, prior, "winner");
            let before = state(&a);
            a.paste_special_apply_text(&ctx, stamp);
            let (expected, text) = if last == 0 {
                (first, "first")
            } else {
                (last, "winner")
            };
            check(&a.wb, expected, text);
            if (first, last, prior) == (1, 1, 1) {
                assert_eq!(state(&a), before, "{}", a.status);
                continue;
            }
            assert_eq!(
                a.undo.depth(),
                (1, 0),
                "multi={multi} {first}/{last}/{prior} {}",
                a.status
            );
            assert!(a.apply_undo(false));
            check(&a.wb, prior, "winner");
            assert!(a.apply_undo(true));
            check(&a.wb, expected, text);
            // Test a fresh package after undo/redo. This assertion checks visible pairing.
            // Independent GUID allocation when cloning a discussion is outside #598.
            check(
                &reopened(
                    &env,
                    &format!("pair-{multi}-{first}-{last}-{prior}.xlsx"),
                    &a,
                ),
                expected,
                text,
            );
        }
    }
}

#[test]
fn paste_except_borders_keeps_the_final_merged_comment_pair_single() {
    check_merged_all_comments(false);
}

#[test]
fn paste_except_borders_keeps_the_final_merged_comment_pair_multi() {
    check_merged_all_comments(true);
}

fn check_merged_all_comments(multi: bool) {
    use sheetcore::{
        CellRef,
        notes::{Note, ThreadEntry, ThreadedComment},
    };
    let env = TestEnv::new("merged-598-all");
    env.sc("SC_AUTO_SHARE", "0");
    for case in ["legacy-last", "thread-last", "thread-only", "clear"] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        let sh = a.wb.fixture_sheet_mut(0);
        let rows: &[u32] = if multi { &[4, 7] } else { &[4] };
        let note = |r, c| Note { r, c, text: "winner".into(), author: "Ana".into() };
        // B1 carries no cell value, so pasting it into a covered cell is legal.
        sh.set(0, 0, number(33.));
        if case != "clear" {
            let col = u32::from(case == "thread-last");
            let thread = ThreadedComment {
                r: 0, c: col, resolved: false,
                entries: vec![ThreadEntry {
                    id: "{9CA93457-FCA7-4950-AF34-000000000019}".into(),
                    author: "Ana".into(), timestamp: "2026-01-02T00:00:00Z".into(),
                    text: "discussion".into(),
                }],
            };
            let key = CellRef::new(0, col);
            sh.notes.insert(key, thread.summary_note());
            sh.threads.insert(key, thread);
            sh.threads_dirty = true;
            if case != "thread-only" {
                sh.notes.insert(CellRef::new(0, 1 - col), note(0, 1 - col));
            }
        }
        for &r in rows {
            sh.set(r, 0, number(77.));
            sh.merge_range(r, 0, r, 1);
            sh.notes.insert(CellRef::new(r, 0), note(r, 0));
        }
        sh.notes_dirty = true;
        select(&mut a, (0, 0, 0, 1));
        a.clip_copy(false, &ctx);
        let stamp = a.clipboard.clip_stamp.clone();
        select(&mut a, (4, 0, 4, 1));
        if multi {
            also(&mut a, (7, 0, 7, 1));
        }
        a.dialogs.cell_sheet.ps_kind = 4;
        let check = |book: &Workbook, pasted: bool| {
            let sh = book.sheet(0);
            let discussion = pasted && matches!(case, "thread-last" | "thread-only");
            let summary = if pasted && case == "clear" {
                None
            } else if discussion {
                Some("discussion")
            } else {
                Some("winner")
            };
            for &r in rows {
                assert_eq!(sh.value(r, 0), Value::Number(if pasted { 33. } else { 77. }));
                assert_eq!(sh.merge_at(r, 1), Some((r, 0, r, 1)));
                let owner = CellRef::new(r, 0);
                assert_eq!(
                    sh.notes.get(&owner).map(|n| (n.r, n.c, n.text.as_str())),
                    summary.map(|s| (r, 0, s)),
                    "{case} multi={multi} pasted={pasted} row={r}",
                );
                assert_eq!(
                    sh.threads.get(&owner).map(|t| (t.r, t.c, t.summary_text())),
                    discussion.then(|| (r, 0, "discussion".to_owned())),
                    "{case} multi={multi} pasted={pasted} row={r}",
                );
                let covered = CellRef::new(r, 1);
                assert!(!sh.notes.contains_key(&covered) && !sh.threads.contains_key(&covered));
            }
        };
        check(&a.wb, false);
        a.paste_special_apply_text(&ctx, stamp);
        assert_eq!(a.undo.depth(), (1, 0), "{case} multi={multi} {}", a.status);
        check(&a.wb, true);
        assert!(a.apply_undo(false));
        check(&a.wb, false);
        assert!(a.apply_undo(true));
        check(&a.wb, true);
        check(&reopened(&env, &format!("merged-all-{case}-{multi}.xlsx"), &a), true);
    }
}
