#![cfg(test)]
use super::*;
#[test]
fn conditional_paste_uses_requesting_site_for_links_and_merges() {
    use sheetcore::{
        Cell, Value,
        cell_shift_patch::ConditionalPastePatch,
        protection::{ProtectedRange, SheetProtection},
    };
    let env = crate::test_env::TestEnv::new("m4x-conditional-range");
    let pr = ProtectedRange::new("entry", vec![(4, 0, 5, 2)], "sample");
    let (mut h, mut g) = sort_apps_with_baseline(&env, |w| {
        let mut p = SheetProtection::default();
        p.sheet = true;
        p.perms.format_cells = true;
        p.perms.insert_links = true;
        w.sheet_mut(0).protection = Some(p);
        w.sheet_mut(0).protected_ranges.push(pr.clone());
    });
    assert!(
        g.request_protected_range_unlock(0, "entry", "sample")
            .is_ok()
    );
    until(&mut h, &mut g, |a, b| {
        !a.doc.collab.peer_range_grants.is_empty() && !b.doc.analysis.range_grants.is_empty()
    });
    for kind in ["merge", "hyperlink", "value", "overflow"] {
        let mut draft = g.wb.clone();
        let sh = draft.sheet_mut(0);
        sh.set(
            4,
            0,
            Cell {
                value: Value::text("entry"),
                formula: None,
            },
        );
        match kind {
            "overflow" => sh.merges.push((4, 0, 4, 3)),
            "merge" => sh.merges.push((4, 0, 4, 1)),
            "hyperlink" => {
                sh.hyperlinks.insert(
                    (4, 0),
                    sheetcore::hyperlinks::Hyperlink {
                        location: "#Sheet1!A1".into(),
                        ..Default::default()
                    },
                );
            }
            _ => {}
        }
        let cp = ConditionalPastePatch::between(&g.wb, &draft, 0, false, false).unwrap();
        let msg = sheetcore::tx::RoomTxPatch::ConditionalPaste(cp);

        let phase = sheetcore::sync::CellShiftPhase::Forward;
        for peer in [&h, &g] {
            let check = peer.check_room_tx(2, phase, &msg);
            assert_eq!(check.is_ok(), kind != "overflow", "{kind} {check:?}");
        }
        assert!(h.check_room_tx(1, phase, &msg).is_err());
    }
}

#[test]
fn shift_undo_checks_grant_on_moved_reference_for_actor_only() {
    use sheetcore::{
        Value,
        protection::{ProtectedRange, SheetProtection},
    };
    let env = crate::test_env::TestEnv::new("m4x-shift-undo");
    for both in [false, true] {
        let pr = ProtectedRange::new("entry", vec![(0, 3, 0, 3)], "sample");
        let (mut h, mut g) = sort_apps_with_baseline(&env, |w| {
            let mut p = SheetProtection::default();
            p.sheet = true;
            p.perms.insert_rows = true;
            p.perms.delete_rows = true;
            let id = w.styles.intern(sheetcore::style::CellStyle {
                locked: false,
                ..Default::default()
            });
            w.sheet_mut(0).col_styles.insert(0, id);
            for r in 1..5 {
                w.sheet_mut(0).set_style(r, 0, id);
            }
            w.sheet_mut(0).set(
                0,
                3,
                sheetcore::Cell {
                    value: Value::Number(1.),
                    formula: Some("=A2".into()),
                },
            );
            w.sheet_mut(0).protection = Some(p);
            w.sheet_mut(0).protected_ranges.push(pr.clone());
        });

        if both {
            h.request_protected_range_unlock(0, "entry", "sample")
                .unwrap();
        }
        g.request_protected_range_unlock(0, "entry", "sample")
            .unwrap();
        until(&mut h, &mut g, |a, b| {
            !a.doc.collab.peer_range_grants.is_empty() && !b.doc.analysis.range_grants.is_empty()
        });
        g.sel = (1, 0);
        g.sel_end = g.sel;
        g.shift_cells(true, false);
        until(&mut h, &mut g, |a, b| {
            [a, b].iter().all(|peer| {
                peer.wb.sheet(0).formula_of(0, 3) == Some("=A3")
                    && !peer.net.as_ref().unwrap().pending_structure()
            })
        });
        g.apply_undo(false);
        until(&mut h, &mut g, |a, b| {
            [a, b].iter().all(|peer| {
                peer.wb.sheet(0).formula_of(0, 3) == Some("=A2")
                    && peer.wb.sheet(0).value(1, 0) == Value::Number(1.)
            })
        });
    }
}

#[test]
fn rich_trim_waits_for_receipt_and_whole_column_clear_preserves_defaults() {
    use sheetcore::{
        Cell, Value,
        dv::{DataValidation, DvKind},
        richtext::RichRun,
        style::CellStyle,
        sync::MAX_ROWS,
    };
    let env = crate::test_env::TestEnv::new("m4x-trim-clear");
    let (mut h, mut g) = sort_apps_with_baseline(&env, |w| {
        let sid = w.styles.intern(CellStyle {
            fill: Some([100, 149, 237]),
            ..Default::default()
        });
        let s = w.sheet_mut(0);
        s.set(
            4,
            14,
            Cell {
                value: Value::text("Q"),
                formula: None,
            },
        );
        s.col_styles.insert(14, sid);
        s.set(
            4,
            11,
            Cell {
                value: Value::text(" Alex "),
                formula: None,
            },
        );
        s.rich.insert(
            (4, 11),
            vec![
                RichRun::plain(" "),
                RichRun {
                    bold: true,
                    ..RichRun::plain("Alex")
                },
                RichRun::plain(" "),
            ],
        );
    });

    let depth = g.undo.depth();
    g.sel = (4, 11);
    g.sel_end = g.sel;
    g.trim_selected_cells();
    assert!(g.status.contains("等待主持人"), "{}", g.status);
    assert_eq!(g.undo.depth(), depth);
    assert_eq!(g.wb.sheet(0).value(4, 11), Value::text(" Alex "));
    until(&mut h, &mut g, |a, b| {
        [a, b]
            .iter()
            .all(|peer| peer.wb.sheet(0).value(4, 11) == Value::text("Alex"))
    });
    assert!(g.undo.depth().0 > depth.0);
    assert!(g.status.contains("已去除 1 个单元格的首尾空格"), "{}", g.status);
    let rule = DataValidation {
        ranges: vec![(0, 14, MAX_ROWS - 1, 14)],
        kind: DvKind::List,
        f1: r#""Q,Z""#.into(),
        ..Default::default()
    };

    h.replace_validation_rule((0, 14, MAX_ROWS - 1, 14), Some(rule));
    until(&mut h, &mut g, |a, b| {
        [a, b].iter().all(|peer| !peer.wb.sheet(0).dv.is_empty())
    });
    let depth = g.undo.depth();
    g.sel = (0, 14);
    g.sel_end = (MAX_ROWS - 1, 14);
    g.net.as_ref().unwrap().set_style_wire_for_test(1);
    g.clear_all();
    assert!(g.status.contains("默认格式"), "{}", g.status);
    assert_eq!(g.undo.depth(), depth);
    assert!(g.doc.collab.shift_intro.conditional_queue.is_empty());
    for peer in [&h, &g] {
        let sh = peer.wb.sheet(0);
        assert_eq!(sh.value(4, 14), Value::text("Q"));
        assert_ne!(sh.style_of(MAX_ROWS - 1, 14), 0);
        assert!(!sh.dv.is_empty());
    }
    let covered_before_clear = g.host_receipt_covers_workbook();
    let before_clear = g.wb.clone();
    g.net.as_ref().unwrap().set_style_wire_for_test(sheetcore::sync::STYLE_WIRE_VERSION);
    g.clear_all();
    assert_eq!(g.undo.depth(), depth);
    assert_eq!(g.wb.sheet(0).value(4, 14), Value::text("Q"));
    assert!(!g.doc.collab.shift_intro.conditional_queue.is_empty(), "{}", g.status);
    let cleared = |peer: &crate::SheetApp| {
        let sh = peer.wb.sheet(0);
        sh.value(4, 14) == Value::Empty
            && sh.style_of(4, 14) == 0
            && !sh.col_styles.contains_key(&14)
            && sh.style_of(MAX_ROWS - 1, 14) == 0
            && sh.dv.is_empty()
    };
    until(&mut h, &mut g, |a, b| cleared(a) && cleared(b));
    assert_eq!(g.host_receipt_covers_workbook(), covered_before_clear);
    let port = h.net.as_ref().unwrap().addr.rsplit(':').next().unwrap();
    let addr = format!("127.0.0.1:{port}");
    let v1 = |site| crate::net::join_style_v1_for_test(
        site, format!("v1-{site}"), "doc".into(), &addr, "sort".into(),
    ).unwrap();
    // Site 2 needs the original requester's v2 receipt before it can reconnect.
    let downgrade = v1(2);
    let started = std::time::Instant::now();
    loop {
        h.poll_net();
        g.poll_net();
        if let Ok(crate::net::NetEvent::Denied(reason)) =
            downgrade.events.recv_timeout(std::time::Duration::from_millis(20))
        {
            assert!(reason.contains("行列默认格式的回执"), "{reason}");
            break;
        }
        assert!(started.elapsed().as_secs() < 10, "old site did not receive a refusal");
    }
    drop(downgrade);
    // A different site needs only the ordinary v1 defaults, cells and metadata.
    // Join from an out-of-date workbook to check removal as well as restoration.
    let check_late = |host: &mut SheetApp, guest: &mut SheetApp, site, seed, check: fn(&SheetApp) -> bool| {
        let mut late = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        late.wb = seed;
        late.wb.path = Some(env.path(&format!("late-{site}.xlsx")));
        late.net = Some(v1(site));
        late.doc.collab.peer = Some(sheetcore::sync::Peer::new(site));
        late.undo.set_site(site);
        until(host, &mut late, |_, l| l.doc.collab.joined_doc && !l.doc.collab.in_snapshot);
        assert!(check(&late), "v1 site {site}: {}", late.status);
        assert!(!late.net.as_ref().unwrap().supports_conditional_axis_styles());
        assert!(!host.net.as_ref().unwrap().supports_conditional_axis_styles());
        drop(late);
        until(host, guest, |a, _| a.net.as_ref().unwrap().supports_conditional_axis_styles());
    };
    check_late(&mut h, &mut g, 3, before_clear, cleared);
    let after_clear = g.wb.clone();
    assert!(g.apply_undo(false), "{}", g.status);
    let restored = |peer: &SheetApp| {
        let sh = peer.wb.sheet(0);
        sh.value(4, 14) == Value::text("Q")
            && sh.col_styles.contains_key(&14)
            && peer.wb.styles.get(sh.style_of(MAX_ROWS - 1, 14)).fill == Some([100, 149, 237])
            && !sh.dv.is_empty()
    };
    until(&mut h, &mut g, |a, b| restored(a) && restored(b));
    assert_eq!(g.host_receipt_covers_workbook(), covered_before_clear);
    check_late(&mut h, &mut g, 4, after_clear, restored);
    assert!(g.apply_undo(true), "{}", g.status);
    until(&mut h, &mut g, |a, b| cleared(a) && cleared(b));
    assert_eq!(g.host_receipt_covers_workbook(), covered_before_clear);
    g.sel = (120, 14);
    g.sel_end = g.sel;
    g.begin_edit(Some("after".into()));
    assert!(g.commit_edit(None));
    until(&mut h, &mut g, |a, b| {
        [a, b].iter().all(|peer| {
            let sh = peer.wb.sheet(0);
            sh.value(120, 14) == Value::text("after") && sh.style_of(120, 14) == 0
        })
    });
}

#[test]
fn pending_multi_step_undo_counts_only_consumed_history() {
    use sheetcore::{Value, structural::Structural};
    let env = crate::test_env::TestEnv::new("m4x-menu");
    let (mut h, mut g) = sort_apps(&env);
    g.structural(Structural::InsertRows { at: 1, n: 1 });
    until(&mut h, &mut g, |a, b| {
        [a, b].iter().all(|app| {
            app.wb.sheet(0).value(2, 0) == Value::Number(1.)
                && !app.net.as_ref().unwrap().pending_structure()
        })
    });
    g.sel = (5, 5);
    g.sel_end = g.sel;
    crate::clear_test_clipboard();
    g.clip_paste(false, Some("89".into()));
    until(&mut h, &mut g, |a, b| {
        [a, b]
            .iter()
            .all(|app| app.wb.sheet(0).value(5, 5) == Value::Number(89.))
    });

    let before = g.undo.depth().0;
    let done = g.apply_undo_steps(false, 2);
    assert_eq!(done, before - g.undo.depth().0);
    assert!(done < 2 && g.status.contains("等待主持人"), "{}", g.status);
    until(&mut h, &mut g, |a, b| {
        [a, b]
            .iter()
            .all(|peer| peer.wb.sheet(0).value(5, 5) == Value::Empty)
    });
    assert!(g.undo.depth().0 < before);
}

#[test]
fn directory_replace_rejects_unrepresentable_freeze_and_advanced_visibility() {
    use sheetcore::tx::{SheetTabIntent, TxIntent};
    let env = crate::test_env::TestEnv::new("m4x-replace");
    for freeze in [false, true] {
        let (_h, mut g) = sort_apps_with_baseline(&env, |wb| {
            let sh = wb.sheet_mut(0);
            if freeze {
                sh.freeze = Some((2, 1));
            } else {
                sh.in_place_advanced_filter = true;
                sh.hidden_rows.insert(1);
            }
        });
        let before = g.undo.depth();
        let replacement = sheetcore::Sheet::new(&g.wb.sheet(0).name);
        let result = g.execute_local_tx(
            TxIntent::from_sheet_tab(SheetTabIntent::Replace {
                index: 0,
                sheet: Box::new(replacement),
            }),
            Some("更新工作表目录".into()),
            (1, 0, 0),
        );
        assert!(result.is_err());
        assert_eq!(g.undo.depth(), before);
        assert!(g.doc.collab.shift_intro.conditional_queue.is_empty());
        assert_eq!(g.wb.sheet(0).freeze.is_some(), freeze);
        assert_eq!(g.wb.sheet(0).in_place_advanced_filter, !freeze);
    }
}

#[test]
fn disconnected_axis_edits_leave_history_and_layout_untouched() {
    let env = crate::test_env::TestEnv::new("m4x-axis");
    let (_h, mut g) = sort_apps(&env);
    g.doc.collab.room_lost = true;
    let depth = g.undo.depth();
    let rows = g.wb.sheet(0).rows.size(10);
    let cols = g.wb.sheet(0).cols.size(10);
    g.apply_col_widths_undoable(vec![(10, 202.)], "列宽".into());
    g.apply_row_heights_undoable(vec![(10, 61.)], "行高".into());
    assert_eq!(g.undo.depth(), depth);
    assert_eq!(g.wb.sheet(0).rows.size(10), rows);
    assert_eq!(g.wb.sheet(0).cols.size(10), cols);
}

#[test]
fn comment_popup_and_batches_keep_the_original_when_transport_is_closed() {
    use crate::note_editor_dialog::{
        NoteDialogAction, NoteDialogTarget, apply_note_dialog_actions,
    };
    use sheetcore::{CellRef, notes::Note};
    let env = crate::test_env::TestEnv::new("m4x-popup");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let ctx = eframe::egui::Context::default();

    for mode in ["batch", "delete", "popup", "p_delete", "p_save", "special"] {
        let mut a = SheetApp::new_with_context(&ctx, None);
        let key = CellRef::new(0, 0);
        let sh = a.wb.sheet_mut(0);
        sh.notes.insert(
            key,
            Note {
                r: 0,
                c: 0,
                text: "old".into(),
                author: "A".into(),
            },
        );
        sh.threads_dirty = false;
        sh.notes_dirty = false;
        a.wb.dirty = false;
        let n = crate::net::host(1, "A".into(), "audit".into(), 0, "t".into()).unwrap();
        n.shutdown();
        a.net = Some(n);
        let target = NoteDialogTarget {
            sheet_idx: 0,
            row: 0,
            col: 0,
        };
        match mode {
            "batch" => {
                a.batch_set_comments_resolved(&[(0, 0, 0)], true);
            }
            "delete" => {
                a.batch_delete_comments(&[(0, 0, 0)], "删除批注");
            }
            "p_delete" => {
                apply_note_dialog_actions(&mut *a, None, target, vec![NoteDialogAction::DeleteNote])
            }
            "popup" | "p_save" => apply_note_dialog_actions(
                &mut *a,
                None,
                target,
                vec![NoteDialogAction::CommitNote {
                    text: if mode == "popup" {
                        String::new()
                    } else {
                        "new".into()
                    },
                    apply: true,
                    step_dir: None,
                }],
            ),
            "special" => {
                a.sel = (0, 0);
                a.sel_end = a.sel;
                a.clip_copy(false, &ctx);
                a.sel = (0, 1);
                a.sel_end = a.sel;
                a.dialogs.cell_sheet.ps_kind = 8;
                a.paste_special_apply_text(&ctx, a.clipboard.clip_stamp.clone());
            }
            _ => (),
        }

        let s = a.wb.sheet(0);
        assert_eq!(s.notes.len(), 1, "{mode}");
        assert_eq!(s.notes[&key].text, "old", "{mode}");
        assert!(s.threads.is_empty());
        assert_eq!(a.undo.depth(), (0, 0), "{mode}");
        assert!(!s.notes_dirty && !s.threads_dirty && !a.wb.dirty, "{mode}");
        if mode == "p_save" || mode == "popup" {
            assert_eq!(
                a.dialogs.note.note_edit.as_ref().unwrap().2,
                if mode == "popup" { "" } else { "new" }
            );
        }
    }
}

#[test]
fn popup_and_batch_obey_utf8_limits_without_dropping_drafts() {
    use crate::note_editor_dialog::{
        NoteDialogAction, NoteDialogTarget, apply_note_dialog_actions,
    };
    let env = crate::test_env::TestEnv::new("m4x-note-limits");
    let (mut h, mut g) = sort_apps(&env);
    let k = sheetcore::CellRef::new(2, 3);
    let target = NoteDialogTarget {
        sheet_idx: 0,
        row: 2,
        col: 3,
    };
    let text = "文".repeat(21000);
    apply_note_dialog_actions(
        &mut *h,
        None,
        target,
        vec![NoteDialogAction::CommitNote {
            text: text.clone(),
            apply: true,
            step_dir: None,
        }],
    );
    until(&mut h, &mut g, |a, b| {
        [a, b]
            .iter()
            .all(|p| p.wb.sheet(0).notes.get(&k).is_some_and(|n| n.text == text))
    });
    let depth = h.undo.depth();
    let long = "字".repeat(22000);
    apply_note_dialog_actions(
        &mut *h,
        None,
        target,
        vec![NoteDialogAction::CommitNote {
            text: long.clone(),
            apply: true,
            step_dir: None,
        }],
    );
    assert_eq!(h.undo.depth(), depth);
    assert_eq!(h.dialogs.note.note_edit.as_ref().unwrap().2, long);
    assert_eq!(h.wb.sheet(0).notes[&k].text, text);
    let mut local = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    local.wb.sheet_mut(0).notes.insert(
        k,
        sheetcore::notes::Note {
            r: 2,
            c: 3,
            text: long,
            author: "A".into(),
        },
    );
    assert_eq!(local.batch_set_comments_resolved(&[(0, 2, 3)], true), 0);
    assert!(local.wb.sheet(0).threads.is_empty());
    assert_eq!(local.undo.depth(), (0, 0));
}
