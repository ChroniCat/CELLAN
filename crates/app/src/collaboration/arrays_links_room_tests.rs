//! Gen 13 room edits over real connections: compound pastes that replace array formulas,
//! broken links that change names and rules, and rules of protected sheets that follow a cut.
use super::peer_equality_b3_tests::{connect_room, handshake_peer, join_late_current, poll_until};
use crate::SheetApp;
use crate::data_reorder::{sort_apps_with_baseline, until};
use crate::test_env::TestEnv;
use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
use sheetcore::dv::{DataValidation, DvKind};
use sheetcore::model::{Cell, CellRef, Sheet, Value, Workbook};
use sheetcore::protection::SheetProtection;
use sheetcore::sync::{PROTOCOL_GEN_PASTE_ARRAYS_LINKS, negotiate_with_current};
use sheetcore::tx::{PasteCellWrite, PasteRichWrite, SheetPasteIntent};

const WAIT: u64 = 8_000;
const OLDER: u16 = PROTOCOL_GEN_PASTE_ARRAYS_LINKS - 1;

fn number(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}

fn formula(text: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(text.into()) }
}

fn rule(text: &str) -> CfRule {
    CfRule {
        priority: 1,
        stop: false,
        kind: CfKind::Expr { formula: text.into(), dxf: 0 },
    }
}

/// `{=G1:G3*2}` in E1:E3.
fn with_array(wb: &mut Workbook) {
    let sh = wb.sheet_mut(0);
    for r in 0..3 {
        sh.set(r, 6, number(f64::from(r + 1)));
    }
    sh.set(0, 4, formula("=G1:G3*2"));
    sh.arrays.push((CellRef::new(0, 4), (0, 4, 2, 4)));
    sheetcore::formula::recalc_all_force(wb);
}

fn paste_over_array(app: &mut SheetApp, rich: PasteRichWrite) -> bool {
    let mut paste = SheetPasteIntent::new(0);
    for r in 0..3 {
        paste.writes.push(PasteCellWrite {
            row: r,
            col: 4,
            cell: Some(number(f64::from(r + 10))),
            dynamic: None,
            style: None,
            rich: rich.clone(),
        });
    }
    paste.col_widths.push((4, 130.0));
    let req = crate::tx_exec::AccessRequirements::for_sheet(0)
        .with_content_rect((0, 4, 2, 4))
        .with_format_cols();
    app.execute_sheet_paste_edit(paste, &req, "粘贴", (0, 0, 4)).is_ok()
}

fn column_e(app: &SheetApp) -> Vec<Value> {
    (0..3).map(|r| app.wb.sheet(0).value(r, 4)).collect()
}

fn numbers(values: [f64; 3]) -> Vec<Value> {
    values.into_iter().map(Value::Number).collect()
}

fn settled(app: &SheetApp) -> bool {
    !app.net.as_ref().unwrap().pending_structure()
}

#[test]
fn v217_room_compound_paste_replaces_an_array_and_undo_restores_it() {
    let env = TestEnv::new("v217-room-paste-array");
    for guest_edits in [true, false] {
        let (mut host, mut guest) = sort_apps_with_baseline(&env, with_array);
        let array = host.wb.sheet(0).arrays.clone();
        assert_eq!(column_e(&host), numbers([2.0, 4.0, 6.0]));
        let author = if guest_edits { &mut guest } else { &mut host };
        assert!(paste_over_array(author, PasteRichWrite::Clear), "{}", author.status);
        for undo in [None, Some(false), Some(true)] {
            if let Some(redo) = undo {
                let author = if guest_edits { &mut guest } else { &mut host };
                assert!(author.apply_undo(redo), "{}", author.status);
            }
            let restored = undo == Some(false);
            let expected = numbers(if restored { [2.0, 4.0, 6.0] } else { [10.0, 11.0, 12.0] });
            until(&mut host, &mut guest, |h, g| {
                [h, g].iter().all(|a| {
                    column_e(a) == expected
                        && a.wb.sheet(0).arrays.is_empty() != restored
                        && settled(a)
                })
            });
            if restored {
                for app in [&host, &guest] {
                    assert_eq!(app.wb.sheet(0).arrays, array);
                    assert_eq!(app.wb.sheet(0).formula_of(0, 4), Some("=G1:G3*2"));
                }
            }
        }
        assert!(guest.host_receipt_covers_workbook());
    }
}

#[test]
fn v217_room_values_over_an_array_with_rich_text_clear_both() {
    use sheetcore::tx::{CellBatchIntent, CellWrite};
    let env = TestEnv::new("v217-room-values-array-rich");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        with_array(wb);
        let mut run = sheetcore::richtext::RichRun::plain("note");
        run.bold = true;
        let text = Cell { value: Value::Text("note".into()), formula: None };
        wb.sheet_mut(0).set(0, 5, text);
        wb.sheet_mut(0).rich.insert((0, 5), vec![run]);
    });
    let mut writes: Vec<_> =
        (0..3).map(|r| CellWrite::cell(r, 4, number(f64::from(r + 10)))).collect();
    writes.push(CellWrite::cell(0, 5, number(1.0)));
    let outcome =
        guest.execute_cell_batch_values_edit(CellBatchIntent::new(0, writes), "粘贴数值", (0, 0, 4));
    assert!(matches!(outcome, Ok(crate::tx_exec::ValuesBatchOutcome::QueuedInRoom)), "{}", guest.status);
    for undone in [false, true] {
        if undone {
            assert!(guest.apply_undo(false), "{}", guest.status);
        }
        let expected = numbers(if undone { [2.0, 4.0, 6.0] } else { [10.0, 11.0, 12.0] });
        until(&mut host, &mut guest, |h, g| {
            [h, g].iter().all(|a| {
                let sh = a.wb.sheet(0);
                column_e(a) == expected
                    && sh.arrays.is_empty() != undone
                    && sh.rich.contains_key(&(0, 5)) == undone
                    && settled(a)
            })
        });
    }
}

#[test]
fn v217_room_paste_over_part_of_an_array_or_locked_cells_is_refused_whole() {
    let env = TestEnv::new("v217-room-paste-array-refused");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        with_array(wb);
        let unlocked = wb.styles.intern(sheetcore::style::CellStyle {
            locked: false,
            ..Default::default()
        });
        wb.sheet_mut(0).set_style(0, 4, unlocked);
    });

    // The host's own copy of the sheet is protected, with only the first cell unlocked.
    let mut protection = SheetProtection::new_with_password("pw");
    protection.perms.format_columns = true;
    protection.perms.format_cells = true;
    host.wb.sheet_mut(0).protection = Some(protection);

    let before = guest.wb.clone();
    let mut after = before.clone();
    let sh = after.sheet_mut(0);
    sh.arrays.clear();
    sh.set(0, 4, number(1.0));
    let patch = sheetcore::cell_shift_patch::ConditionalPastePatch::between(
        &before, &after, 0, false, false,
    )
    .unwrap();
    assert!(patch.needs_arrays_links_gen13());
    let refused = host.validate_room_tx_request(
        guest.net.as_ref().unwrap().site,
        sheetcore::sync::CellShiftPhase::Forward,
        std::sync::Arc::new(sheetcore::tx::RoomTxPatch::ConditionalPaste(patch)),
    );
    let reason = refused.unwrap_err();
    assert!(reason.contains("受保护"), "{reason}");
    host.wb.sheet_mut(0).protection = None;

    // Covering only some of the array stays refused, as in a workbook that is not shared.
    let mut paste = SheetPasteIntent::new(0);
    paste.writes.push(PasteCellWrite {
        row: 0,
        col: 4,
        cell: Some(number(1.0)),
        dynamic: None,
        style: None,
        rich: PasteRichWrite::Clear,
    });
    paste.col_widths.push((4, 130.0));
    let req = crate::tx_exec::AccessRequirements::for_sheet(0)
        .with_content_rect((0, 4, 0, 4))
        .with_format_cols();
    assert!(guest.execute_sheet_paste_edit(paste, &req, "粘贴", (0, 0, 4)).is_err());
    for _ in 0..20 {
        host.poll_net();
        guest.poll_net();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    for app in [&host, &guest] {
        assert_eq!(column_e(app), numbers([2.0, 4.0, 6.0]));
        assert_eq!(app.wb.sheet(0).arrays.len(), 1);
    }
    assert_eq!(guest.undo.depth(), (0, 0));
}

fn linked_book(path: &std::path::Path) -> Workbook {
    let mut wb = Workbook::new_blank();
    for (i, (target, value)) in [("A.xlsx", 100.0), ("B.xlsx", 200.0)].into_iter().enumerate() {
        let mut link = sheetcore::xlinks::ExternalBook {
            index: i + 1,
            target: target.into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        };
        link.cache.insert((0, 0, 0), Value::Number(value));
        wb.links.push(link);
    }
    wb.names = vec![
        ("RateA".into(), None, "=[1]Sheet1!$A$1".into()),
        ("RateB".into(), None, "=[2]Sheet1!$A$1".into()),
    ];
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, formula("=[1]Sheet1!A1"));
    sh.set(0, 1, formula("=[2]Sheet1!A1"));
    sh.set(0, 2, formula("=RateB*2"));
    sh.cf.dxfs.push(Dxf { fill: Some([255, 220, 180]), ..Default::default() });
    sh.cf.blocks.push(CfBlock {
        ranges: vec![(0, 0, 0, 1)],
        rules: vec![rule("=A1>[2]Sheet1!$A$1")],
        pivot: false,
    });
    sh.dv.push(DataValidation {
        ranges: vec![(3, 0, 3, 0)],
        kind: DvKind::Custom,
        f1: "=A4>[2]Sheet1!$A$1".into(),
        ..Default::default()
    });
    sheetcore::formula::recalc_all_force(&mut wb);
    sheetcore::xlsx::save(path, &wb).expect("save seed");
    sheetcore::xlsx::load(path).expect("reload seed")
}

/// Everything in which a link number can appear.
fn link_texts(wb: &Workbook) -> String {
    let sh = wb.sheet(0);
    format!(
        "{:?} {:?} {:?} {:?} {:?}",
        wb.links.iter().map(|l| (l.index, l.target.as_str())).collect::<Vec<_>>(),
        wb.names,
        (0..3).map(|c| (sh.formula_of(0, c), sh.value(0, c))).collect::<Vec<_>>(),
        sh.cf.blocks.iter().map(|b| (&b.ranges, &b.rules)).collect::<Vec<_>>(),
        sh.dv.iter().map(|d| (&d.ranges, &d.f1)).collect::<Vec<_>>(),
    )
}

#[test]
fn v217_room_break_link_syncs_names_rules_undo_and_late_joiners() {
    let env = TestEnv::new("v217-room-break-link");
    let path = env.path("links.xlsx");
    let seed = linked_book(&path);
    let before = link_texts(&seed);
    let mut broken = seed.clone();
    sheetcore::xlinks::break_link(&mut broken, 0);
    sheetcore::formula::recalc_all_force(&mut broken);
    let after = link_texts(&broken);
    assert!(before.contains("[2]Sheet1"), "{before}");
    assert!(after.contains("[1]Sheet1") && !after.contains("[2]Sheet1"), "{after}");

    let (mut host, mut guest, port) = connect_room(seed, "links.xlsx", Some(path.clone()));
    assert_eq!(link_texts(&guest.wb), before);
    assert!(guest.execute_break_link_tx(0).is_some(), "{}", guest.status);
    assert_eq!(link_texts(&guest.wb), before, "nothing changes before the host confirms");
    for (step, expected) in [(None, &after), (Some(false), &before), (Some(true), &after)] {
        if let Some(redo) = step {
            assert!(guest.apply_undo(redo), "{}", guest.status);
        }
        poll_until(&mut [&mut host, &mut guest], WAIT, "break reaches both members", |p| {
            p.iter().all(|a| link_texts(&a.wb) == *expected && settled(a))
        });
        assert!(host.wb.links_removed == (step != Some(false)));
        assert!(guest.host_receipt_covers_workbook());
    }

    // Whoever joins later, and whoever opens the saved file, sees the same workbook.
    let late = join_late_current(port, "links.xlsx", 9, "Late", &mut host);
    assert_eq!(late.wb.names, broken.names);
    assert_eq!(late.wb.links.len(), 1);
    let saved = env.path("saved.xlsx");
    sheetcore::xlsx::save(&saved, &guest.wb).expect("save");
    let mut reopened = sheetcore::xlsx::load(&saved).expect("reopen");
    sheetcore::formula::recalc_all_force(&mut reopened);
    assert_eq!(reopened.names, broken.names);
    assert_eq!(reopened.links.len(), 1);
    assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(100.0));
    assert_eq!(reopened.sheet(0).value(0, 2), Value::Number(400.0));
}

#[test]
fn v217_older_members_keep_arrays_and_links_out_of_one_paste() {
    let env = TestEnv::new("v217-room-older-member");
    let path = env.path("links.xlsx");
    let mut seed = linked_book(&path);
    with_array(&mut seed);
    let (mut host, mut guest, port) = connect_room(seed, "links.xlsx", Some(path));
    let joining = std::thread::spawn(move || handshake_peer(port, "links.xlsx", 7, OLDER, true));
    poll_until(&mut [&mut host, &mut guest], WAIT, "older member handshake", |_| {
        joining.is_finished()
    });
    let (_, _, denied) = joining.join().unwrap();
    assert_eq!(denied["t"], "Denied", "{denied}");
    assert!(denied["reason"].as_str().unwrap().contains("升级"));
    let joining = std::thread::spawn(move || handshake_peer(port,"links.xlsx",8,sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,true));
    poll_until(&mut [&mut host, &mut guest],WAIT,"minimum supported member",|_| joining.is_finished());
    let (_stream,_session,reply) = joining.join().unwrap();
    assert_eq!(reply["t"], "Welcome", "{reply}");
    assert!(host.net.as_ref().unwrap().supports_paste_arrays_links());
    // Separate the now-retired Gen12 roster fixture from real admission above.
    host.net
        .as_ref()
        .unwrap()
        .simulate_retired_reader_for_test(8, sheetcore::sync::PROTOCOL_GEN_PASTE_ARRAYS_LINKS - 1);
    assert!(!host.net.as_ref().unwrap().supports_paste_arrays_links());

    let before = link_texts(&host.wb);
    assert!(host.execute_break_link_tx(0).is_none());
    assert_eq!(host.status, net_message());
    assert!(!paste_over_array(&mut host, PasteRichWrite::Clear));
    assert_eq!(link_texts(&host.wb), before);
    assert_eq!(host.wb.sheet(0).arrays.len(), 1);
    assert_eq!(host.undo.depth(), (0, 0));

    // An older host is refused before anything is sent.
    guest.net.as_ref().unwrap().set_protocol_negotiation_for_test(Some(negotiate_with_current(
        OLDER,
        OLDER - 1,
    )));
    assert!(guest.execute_break_link_tx(0).is_none());
    assert_eq!(guest.status, net_message());
    assert_eq!(guest.undo.depth(), (0, 0));
}

fn net_message() -> &'static str {
    crate::net::PASTE_ARRAYS_LINKS_NEEDS_UPGRADE
}

#[test]
fn v217_room_cut_updates_rules_and_columns_of_a_protected_sheet() {
    let env = TestEnv::new("v217-room-cut-protected");
    let ctx = eframe::egui::Context::default();
    let texts = |app: &SheetApp| {
        let sh = app.wb.sheet(1);
        (
            sh.cf.blocks[0].rules[0].kind.clone(),
            sh.dv[0].f1.clone(),
            sh.tables[0].calculated_columns.get("Sum").cloned(),
        )
    };
    let expected = |cell: &str| {
        (
            CfKind::Expr { formula: format!("=Sheet1!{cell}>0"), dxf: 0 },
            format!("=Sheet1!{cell}>0"),
            Some(format!("Sheet1!{cell}*2")),
        )
    };
    let baseline = |wb: &mut Workbook| {
        let mut sheet = Sheet::new("Locked");
        sheet.cf.dxfs.push(Dxf { fill: Some([255, 220, 180]), ..Default::default() });
        sheet.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 0, 0)],
            rules: vec![rule("=Sheet1!$A$1>0")],
            pivot: false,
        });
        sheet.dv.push(DataValidation {
            ranges: vec![(1, 0, 1, 0)],
            kind: DvKind::Custom,
            f1: "=Sheet1!$A$1>0".into(),
            ..Default::default()
        });
        sheet.tables.push(sheetcore::table::Table {
            name: "T1".into(),
            display: "T1".into(),
            range: (5, 0, 7, 0),
            columns: vec!["Sum".into()],
            column_ids: vec![1],
            header_row: true,
            calculated_columns: [("Sum".to_string(), "Sheet1!$A$1*2".to_string())].into(),
            ..Default::default()
        });
        sheet.protection = Some(SheetProtection::new_with_password("pw"));
        wb.sheets.push(sheet);
    };
    let cut = |app: &mut SheetApp, drag: bool| {
        crate::clear_test_clipboard();
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        if drag {
            crate::fill_ops::move_selection_by(app, 0, 5);
        } else {
            app.clip_copy(true, &ctx);
            app.sel = (0, 5);
            app.sel_end = (0, 5);
            app.clip_paste(false, None);
        }
    };

    for drag in [false, true] {
        // On its own, a workbook behaves the same way.
        let mut alone = SheetApp::new_with_context(&ctx, None);
        alone.wb.sheet_mut(0).set(0, 0, number(2.0));
        baseline(&mut alone.wb);
        cut(&mut alone, drag);
        assert_eq!(texts(&alone), expected("$F$1"), "drag={drag} {}", alone.status);
        assert!(alone.apply_undo(false), "{}", alone.status);
        assert_eq!(texts(&alone), expected("$A$1"), "drag={drag}");
        assert!(alone.apply_undo(true), "{}", alone.status);
        assert_eq!(texts(&alone), expected("$F$1"), "drag={drag}");

        let (mut host, mut guest) = sort_apps_with_baseline(&env, baseline);
        cut(&mut guest, drag);
        for (step, cell) in [(None, "$F$1"), (Some(false), "$A$1"), (Some(true), "$F$1")] {
            if let Some(redo) = step {
                assert!(guest.apply_undo(redo), "{}", guest.status);
            }
            until(&mut host, &mut guest, |h, g| {
                [h, g].iter().all(|a| texts(a) == expected(cell) && settled(a))
            });
        }
        assert_eq!(host.wb.sheet(0).value(0, 5), Value::Number(2.0));
    }
}

fn opened(path: &std::path::Path, name: &str) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.wb = sheetcore::xlsx::load(path).unwrap();
    app.app.my_name = name.into();
    app
}

/// Shares `host`'s workbook the way the user does, and lets a guest join.
fn share(host: &mut SheetApp, path: &std::path::Path) -> Box<SheetApp> {
    host.start_host();
    let info = crate::session_lock::read(path).expect("host lock card");
    let mut guest = opened(path, "Guest");
    guest.join_lock(&info);
    poll_until(&mut [host, &mut guest], WAIT, "guest joins", |p| {
        p[1].doc.collab.joined_doc && !p[1].doc.collab.in_snapshot
    });
    guest
}

#[test]
fn v217_links_broken_before_sharing_can_be_undone_in_the_room() {
    let env = TestEnv::new("v217-share-after-break");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    // (names and rules use the links, the last break is undone before sharing)
    for (case, (rules, undone)) in [(true, false), (true, true), (false, false)].iter().enumerate() {
        let path = env.path(&format!("share-{case}.xlsx"));
        let mut seed = linked_book(&path);
        if !rules {
            seed.names.clear();
            seed.sheet_mut(0).cf.blocks.clear();
            seed.sheet_mut(0).dv.clear();
            seed.sheet_mut(0).set(0, 2, formula("=B1*2"));
            sheetcore::formula::recalc_all_force(&mut seed);
            sheetcore::xlsx::save(&path, &seed).unwrap();
        }
        let mut host = opened(&path, "Host");
        let mut states = vec![link_texts(&host.wb)];
        for _ in 0..2 {
            assert!(host.execute_break_link_tx(0).is_some(), "{}", host.status);
            states.push(link_texts(&host.wb));
        }
        assert!(host.wb.links.is_empty());
        let mut at = 2;
        if *undone {
            assert!(host.apply_undo(false), "{}", host.status);
            at = 1;
        }
        assert_eq!(link_texts(&host.wb), states[at]);

        let mut guest = share(&mut host, &path);
        assert_eq!(link_texts(&guest.wb), states[at], "case {case}");
        let steps: &[bool] =
            if *undone { &[true, false, false, true] } else { &[false, false, true, true] };
        for &redo in steps {
            assert!(host.apply_undo(redo), "case {case} redo={redo}: {}", host.status);
            at = if redo { at + 1 } else { at - 1 };
            poll_until(&mut [&mut host, &mut guest], WAIT, "links follow the history", |p| {
                p.iter().all(|a| link_texts(&a.wb) == states[at] && settled(a))
            });
        }
        guest.leave_session();
        host.leave_session();
    }
}

#[test]
fn v217_links_broken_before_sharing_keep_room_limits() {
    let env = TestEnv::new("v217-share-after-break-limits");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("limits.xlsx");
    linked_book(&path);

    // A peer's later edit of a changed cell keeps the step, but it no longer applies.
    let mut host = opened(&path, "Host");
    assert!(host.execute_break_link_tx(0).is_some());
    let broken = link_texts(&host.wb);
    let mut guest = share(&mut host, &path);
    use sheetcore::tx::{CellBatchIntent, CellWrite};
    let edit = CellBatchIntent::new(0, vec![CellWrite::cell(0, 0, number(7.0))]);
    assert!(guest.execute_cell_batch_edit(edit, "输入", (0, 0, 0)).is_ok());
    poll_until(&mut [&mut host, &mut guest], WAIT, "peer edit arrives", |p| {
        p[0].wb.sheet(0).value(0, 0) == Value::Number(7.0)
    });
    assert!(!host.apply_undo(false));
    assert_eq!(host.wb.names[0].1, None);
    assert_eq!(host.wb.links.len(), 1, "nothing is restored halfway");
    assert_eq!(host.undo.depth(), (1, 0));
    guest.leave_session();
    host.leave_session();

    // Steps under another edit are dropped like every other local step.
    linked_book(&path);
    let mut host = opened(&path, "Host");
    assert!(host.execute_break_link_tx(0).is_some());
    let edit = CellBatchIntent::new(0, vec![CellWrite::cell(9, 9, number(1.0))]);
    assert!(host.execute_cell_batch_edit(edit, "输入", (0, 9, 9)).is_ok());
    host.start_host();
    assert_eq!(host.undo.depth(), (0, 0));
    assert_eq!(link_texts(&host.wb), broken);
    host.leave_session();
}

#[cfg(test)]
#[path = "m4x_11_atomic.rs"]
mod m4x_11;
