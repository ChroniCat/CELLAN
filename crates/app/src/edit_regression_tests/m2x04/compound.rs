#![cfg(test)] // TEST-ONLY, loaded by its existing test parent.
use super::*;
use crate::test_env::FixtureSheets as _;
use sheetcore::{CellRef, notes::Note};

fn noted(ctx: &egui::Context) -> Box<SheetApp> {
    let mut a = fresh(ctx);
    a.wb.sheets.push(sheetcore::Sheet::new("Other"));
    for (i, t) in ["old", "second"].into_iter().enumerate() {
        let sh = a.wb.fixture_sheet_mut(i);
        sh.notes.insert(
            CellRef::new(0, 0),
            Note {
                r: 0,
                c: 0,
                text: t.into(),
                author: "A".into(),
            },
        );
        sh.notes_dirty = true;
    }
    a
}

#[test] // #564
fn multi_sheet_note_actions_preflight_every_tab_and_undo_once() {
    let env = TestEnv::new("m2x04-note-tabs");
    env.sc("SC_AUTO_SHARE", "0");
    let key = CellRef::new(0, 0);
    for remove in [false, true] {
        for restricted in [false, true] {
            let mut a = noted(&egui::Context::default());
            if restricted {
                a.wb.fixture_sheet_mut(1).protection = Some(Default::default());
            }
            let before = state(&a);
            let targets = [(0, 0, 0), (1, 0, 0)];
            let n = if remove {
                a.batch_delete_comments(&targets, "Delete")
            } else {
                a.batch_set_comments_resolved(&targets, true)
            };
            let prior = |w: &Workbook| {
                for (i, t) in ["old", "second"].into_iter().enumerate() {
                    let sh = w.sheet(i);
                    assert_eq!(sh.notes[&key].text, t);
                    assert!(sh.threads.get(&key).is_none());
                }
            };
            if restricted {
                assert_eq!(n, 0);
                assert_eq!(state(&a), before);
                prior(&a.wb);
            } else {
                assert_eq!(n, 2);
                let applied = |w: &Workbook| {
                    for i in 0..2 {
                        let sh = w.sheet(i);
                        if remove {
                            assert!(!sh.notes.contains_key(&key));
                            assert!(!sh.threads.contains_key(&key));
                        } else {
                            assert!(sh.threads[&key].resolved);
                        }
                    }
                };
                applied(&a.wb);
                applied(&reopened(&env, &format!("note-tabs-{remove}.xlsx"), &a));
                assert_eq!(a.undo.depth(), (1, 0));
                assert!(a.apply_undo(false));
                prior(&a.wb);
                assert!(a.apply_undo(true));
                applied(&a.wb);
            }
        }
    }
}

#[test] // #496. Existing negative acknowledgement fixture restricted to local loopback.
fn failed_note_ack_keeps_the_exact_two_prior_part_flags() {
    let env = TestEnv::new("m2x04-note-ack");
    let _language = env.chinese_controls();
    env.sc("SC_AUTO_SHARE", "0");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let k = CellRef::new(0, 0);
    for (notes, threads) in [(false, false), (true, false), (false, true), (true, true)] {
        for mode in ["set", "reply", "resolve", "replace", "wildcard", "sticky"] {
            let mut a = noted(&egui::Context::default());
            a.wb = reopened(&env, &format!("initial-{notes}-{threads}-{mode}.xlsx"), &a);
            let sh = a.wb.fixture_sheet_mut(0);
            sh.notes_dirty = notes;
            sh.threads_dirty = threads;
            let local = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let net = crate::net::host_on(local, 1, "A".into(), "synthetic".into(), String::new())
                .unwrap();
            net.shutdown();
            a.net = Some(net);
            let stamp = (a.wb.dirty, a.undo.depth(), a.doc_gen);
            let display = a.wb.sheet(0).display_style_revision();
            let failed = match mode {
                "sticky" => {
                    use crate::note_editor_dialog::{NoteDialogAction, NoteDialogTarget, apply_note_dialog_actions};
                    apply_note_dialog_actions(&mut *a, None, NoteDialogTarget { sheet_idx: 0, row: 0, col: 0 },
                        vec![NoteDialogAction::SendReply { text: "old".into(), reply_text: "new".into() }]);
                    a.status.contains("未能同步")
                }
                "wildcard" => a.replace_comment_text_at_opts(
                    0, 0, 0, "o??", "new",
                    &sheetcore::search::SearchOpts { use_wildcards: true, ..Default::default() },
                ).is_err(),
                "set" => a.set_comment_cell(0, 0, 0, "new", None, false).is_err(),
                "reply" => a.reply_comment_cell(0, 0, 0, "new", None).is_err(),
                "resolve" => a.set_comment_resolved(0, 0, 0, true).is_err(),
                _ => a
                    .replace_comment_text_at(0, 0, 0, "old", "new", false, false)
                    .is_err(),
            };
            assert!(failed, "{mode} {}", a.status);
            assert!(
                a.status.contains("未能同步"),
                "wrong refusal: {mode} {}",
                a.status
            );
            let sh = a.wb.sheet(0);
            assert_eq!(
                (sh.notes_dirty, sh.threads_dirty),
                (notes, threads),
                "{mode}"
            );
            assert_eq!((a.wb.dirty, a.undo.depth(), a.doc_gen), stamp);
            assert_eq!(sh.display_style_revision(), display, "{mode}");
            assert_eq!(sh.notes[&k].text, "old");
            assert!(!sh.threads.contains_key(&k));
            a.net = None;
            let disk = reopened(&env, &format!("after-{notes}-{threads}-{mode}.xlsx"), &a);
            assert_eq!(disk.sheet(0).notes[&k].text, "old");
            assert!(!disk.sheet(0).threads.contains_key(&k));
        }
    }
}

#[test] // #1010
fn clear_cf_and_dv_is_one_step_even_when_only_one_kind_exists() {
    use sheetcore::{
        cf::*,
        dv::{DataValidation, DvKind},
    };
    let env = TestEnv::new("m2x04-clear-rules");
    env.sc("SC_AUTO_SHARE", "0");
    for (cf, dv, locked) in [
        (true, true, false),
        (true, false, false),
        (false, true, false),
        (false, false, false),
        (true, true, true),
    ] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        let rect = (1, 1, 1, 1);
        let sh = a.wb.fixture_sheet_mut(0);
        if cf {
            sh.cf.dxfs.push(Dxf {
                bold: true,
                ..Default::default()
            });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![rect],
                rules: vec![CfRule {
                    priority: 1,
                    stop: false,
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "10".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                }],
                pivot: false,
            });
        }
        if dv {
            sh.dv.push(DataValidation {
                ranges: vec![rect],
                kind: DvKind::List,
                f1: "\"A,B\"".into(),
                ..Default::default()
            });
        }
        if locked {
            sh.protection = Some(Default::default());
        }
        select(&mut a, rect);
        let count = |a: &SheetApp| {
            (
                !a.wb.sheet(0).cf.blocks.is_empty(),
                !a.wb.sheet(0).dv.is_empty(),
            )
        };
        let before = state(&a);
        a.ribbon_action("ClearCfAndDv", &ctx);
        if !locked && (cf || dv) {
            assert_eq!(count(&a), (false, false));
            assert_eq!(a.undo.depth(), (1, 0));
            assert!(a.apply_undo(false));
        } else {
            assert_eq!(state(&a), before);
        }
        assert_eq!(count(&a), (cf, dv));
    }
}

fn press(
    a: &mut SheetApp,
    ctx: &egui::Context,
    dialog: fn(&mut SheetApp, &egui::Context),
    s: &str,
) {
    fn locate(shapes: &[egui::Shape], text: &str) -> Option<egui::Pos2> {
        shapes.iter().find_map(|v| match v {
            egui::Shape::Text(t) if t.galley.text() == text => {
                Some(t.galley.rect.translate(t.pos.to_vec2()).center())
            }
            egui::Shape::Vec(v) => locate(v, text),
            _ => None,
        })
    }
    let mut time = ctx.input(|i| i.time);
    let mut run = |events| {
        time += 0.04;
        ctx.run(
            egui::RawInput {
                time: Some(time),
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1340., 1150.),
                )),
                ..Default::default()
            },
            |ctx| {
                crate::ui_kit::reset_dialog_blocking(ctx);
                dialog(a, ctx);
            },
        )
    };
    for _ in 0..5 {
        let _ = run(vec![]);
    }
    let out = run(vec![]);
    let pos = out
        .shapes
        .iter()
        .find_map(|v| locate(std::slice::from_ref(&v.shape), s))
        .unwrap();
    let _ = run(vec![egui::Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        let _ = run(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
    }
}

#[test] // #1061. Synthetic names and empty optional fields only.
fn sheet_and_workbook_settings_commit_together_only_for_a_valid_range_title() {
    let env = TestEnv::new("m2x04-range-title");
    env.sc("SC_AUTO_SHARE", "0");
    let _language = env.chinese_controls();
    for n in [255, 256] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        select(&mut a, (0, 0, 0, 0));
        a.ribbon_action("ProtectSheet", &ctx);
        let d = a.dialogs.security.protect_dlg.as_mut().unwrap();
        d.lock_wb_structure = true;
        d.ranges.push(sheetcore::protection::ProtectedRange::new(
            "r".repeat(n),
            vec![(0, 0, 0, 0)],
            "",
        ));
        let before = state(&a);
        let flags = |w: &Workbook| {
            (
                w.protection.as_ref().is_some_and(|p| p.lock_structure),
                w.sheet(0).protection.is_some(),
                w.sheet(0).protected_ranges.len(),
            )
        };
        assert_eq!(flags(&a.wb), (false, false, 0));
        press(&mut a, &ctx, SheetApp::protect_dialog, "确定");
        if n == 256 {
            assert_eq!(state(&a), before);
            assert_eq!(flags(&a.wb), (false, false, 0));
            assert!(
                a.dialogs
                    .security
                    .protect_dlg
                    .as_ref()
                    .is_some_and(|d| !d.err.is_empty())
            );
            press(&mut a, &ctx, SheetApp::protect_dialog, "取消");
            assert!(a.dialogs.security.protect_dlg.is_none());
            assert_eq!(flags(&reopened(&env, "cancel.xlsx", &a)), (false, false, 0));
        } else {
            assert!(a.dialogs.security.protect_dlg.is_none());
            assert_eq!(flags(&a.wb), (true, true, 1));
            // Workbook/worksheet settings explicitly do not create undo entries.
            assert_eq!(a.undo.depth(), before.0);
            assert!(a.wb.dirty && a.doc_gen > before.1);
            let saved = reopened(&env, "accepted.xlsx", &a);
            assert_eq!(flags(&saved), (true, true, 1));
        }
    }
}

#[test] // #1074
fn unchanged_width_or_height_keeps_history_clean_but_manualizing_auto_height_does_not() {
    let env = TestEnv::new("m2x04-size");
    env.sc("SC_AUTO_SHARE", "0");
    let _language = env.chinese_controls();
    for (col, auto) in [(true, false), (false, false), (false, true)] {
        let ctx = egui::Context::default();
        let mut a = fresh(&ctx);
        if auto {
            a.wb.fixture_sheet_mut(0).rows.set(0, 30.);
            a.wb.fixture_sheet_mut(0).auto_row_heights.insert(0);
        }
        select(&mut a, (0, 0, 0, 0));
        let before = state(&a);
        let layout = a.wb.sheet(0).layout_dirty;
        a.ribbon_action(if col { "ColumnWidth" } else { "RowHeight" }, &ctx);
        let value = a.dialogs.cell_sheet.size_dlg.unwrap().1;
        assert_eq!(
            value,
            if col {
                72.
            } else if auto {
                30.
            } else {
                18.
            }
        );
        press(&mut a, &ctx, SheetApp::size_dialog, "确定");
        assert!(a.dialogs.cell_sheet.size_dlg.is_none());
        if auto {
            assert!(!a.wb.sheet(0).auto_row_heights.contains(&0));
            assert_eq!(a.undo.depth(), (1, 0));
            assert!(a.apply_undo(false));
            assert!(a.wb.sheet(0).auto_row_heights.contains(&0));
        } else {
            assert_eq!(state(&a), before);
            assert_eq!(a.wb.sheet(0).layout_dirty, layout);
        }
    }
}
