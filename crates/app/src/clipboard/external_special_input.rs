#![cfg(test)]

use crate::office_clipboard::{OfficeBlock, OfficeCell, RichClipboard};
use crate::test_env::{FixtureSheets as _, TestEnv};
use crate::wps_menus::PasteMode;
use sheetcore::{Cell, Value, Workbook};

const FIRST: &str = "=[src.xlsx]Data!A1";
const PAIR: &str = "=[src.xlsx]Data!A1\t=[src.xlsx]Data!A2";

#[derive(Clone, Copy, Debug)]
enum Entry {
    Wps(PasteMode),
    Special(u8, bool),
    Reapply(u8),
    OfficeWps,
    OfficeSpecial,
    OfficeDirect,
}
use Entry::{OfficeDirect, OfficeSpecial, OfficeWps, Reapply, Special, Wps};

fn office_block(text: &str) -> OfficeBlock {
    OfficeBlock {
        rows: vec![
            text.split('\t')
                .map(|formula| OfficeCell {
                    // A dense block already holds A1 references. Its stale result must
                    // not pass the assertion that a refresh read the actual source.
                    text: "42".into(),
                    kind: 0,
                    colspan: 1,
                    rowspan: 1,
                    formula: Some(formula.into()),
                    ..Default::default()
                })
                .collect(),
        ],
    }
}

impl Entry {
    fn expected(self, row: u32) -> String {
        let sheet = match self {
            OfficeDirect | OfficeSpecial | OfficeWps => "'[1]Data'",
            _ => "[1]Data",
        };
        format!("{sheet}!A{row}")
    }

    fn paste(self, app: &mut crate::SheetApp, text: &str) {
        match self {
            OfficeWps => app.apply_wps_paste_variant_rich(
                PasteMode::Formulas,
                None,
                Some(RichClipboard::Block(office_block(text))),
            ),
            OfficeSpecial => {
                app.dialogs.cell_sheet.ps_kind = 2;
                app.paste_special_apply_rich(
                    &eframe::egui::Context::default(),
                    None,
                    Some(RichClipboard::Block(office_block(text))),
                );
            }
            OfficeDirect => assert!(app.paste_office_block(&office_block(text))),
            Wps(mode) => app.apply_wps_paste_variant_rich(mode, Some(text.into()), None),
            Reapply(mode) => {
                app.apply_wps_paste_variant_rich(PasteMode::Values, Some(text.into()), None);
                assert!(app.wb.links.is_empty());
                assert!(app.wb.sheet(0).formula_of(0, 0).is_none());
                assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text(FIRST.into()));
                assert_eq!(app.editor.last_paste.as_ref().unwrap().mode, 1);
                app.reapply_last_paste(mode);
            }
            Special(kind, transpose) => {
                app.dialogs.cell_sheet.ps_kind = kind;
                app.dialogs.cell_sheet.ps_transpose = transpose;
                app.paste_special_apply_rich(
                    &eframe::egui::Context::default(),
                    Some(text.into()),
                    None,
                );
            }
        }
    }
}

fn write_source(env: &TestEnv) {
    let mut src = Workbook::new_blank();
    src.sheets[0].name = "Data".into();
    for (r, n) in [555., 777.].into_iter().enumerate() {
        src.sheets[0].set(
            r as u32,
            0,
            Cell {
                value: Value::Number(n),
                formula: None,
            },
        );
    }
    sheetcore::xlsx::save_atomic(&env.path("src.xlsx"), &src).unwrap();
}

fn check_links(entry: Entry, scattered: bool) {
    let env = TestEnv::new("external-special");
    env.sc("SC_AUTO_SHARE", "0");
    write_source(&env);
    let transpose = matches!(entry, Special(_, true) | Reapply(4));
    let pair = transpose || scattered || matches!(entry, Reapply(_));
    let (dr, dc) = match (pair, transpose) {
        (false, _) => (0, 0),
        (true, true) => (1, 0),
        (true, false) => (0, 1),
    };
    let mut app = crate::document_tests::app();
    let dst = env.path("saved.xlsx");
    app.wb.path = Some(dst.clone());
    app.sel = (0, 0);
    app.sel_end = if matches!(entry, Reapply(_)) {
        (0, 1)
    } else {
        (dr, dc)
    };
    let mut cells = vec![(0, 0, 1, 555.)];
    if pair {
        cells.push((dr, dc, 2, 777.));
    }
    if scattered {
        app.doc.view.extra_sel = vec![(4, 3, 4 + dr, 3 + dc)];
        app.doc.view.bump_extra_sel_rev();
        cells.extend([(4, 3, 1, 555.), (4 + dr, 3 + dc, 2, 777.)]);
    }
    entry.paste(&mut app, if pair { PAIR } else { FIRST });
    let check = |wb: &Workbook| {
        assert_eq!(wb.links.len(), 1, "{entry:?}, scattered={scattered}");
        assert!(wb.links[0].target.ends_with("src.xlsx"));
        for &(r, c, source_row, _) in &cells {
            assert_eq!(
                wb.sheet(0)
                    .formula_of(r, c)
                    .unwrap()
                    .trim_start_matches('='),
                entry.expected(source_row),
                "{entry:?} at ({r}, {c})"
            );
        }
        assert_eq!(wb.sheet(0).value(2, 2), Value::Empty);
        if transpose {
            assert_eq!(wb.sheet(0).value(0, 1), Value::Empty);
        }
    };
    check(&app.wb);
    sheetcore::xlsx::save_atomic(&dst, &app.wb).unwrap();
    let mut reopened = sheetcore::xlsx::load(&dst).unwrap();
    check(&reopened);
    sheetcore::xlinks::refresh(&mut reopened);
    sheetcore::formula::recalc_all_force(&mut reopened);
    for &(r, c, _, value) in &cells {
        assert_eq!(reopened.sheet(0).value(r, c), Value::Number(value));
    }
    assert!(app.apply_undo(false));
    for &(r, c, _, _) in &cells {
        assert!(app.wb.sheet(0).formula_of(r, c).is_none());
    }
    if matches!(entry, Reapply(_)) {
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text(FIRST.into()));
        assert_eq!(
            app.wb.sheet(0).value(0, 1),
            Value::Text("=[src.xlsx]Data!A2".into())
        );
    }
    assert!(app.apply_undo(true));
    check(&app.wb);
}

#[test]
fn wps_formulas_registers_and_refreshes_the_book() {
    check_links(Wps(PasteMode::Formulas), false);
}

#[test]
fn special_all_registers_and_refreshes_the_book() {
    check_links(Special(0, false), false);
}

#[test]
fn special_formulas_registers_and_refreshes_the_book() {
    check_links(Special(2, false), false);
}

#[test]
fn transposed_all_and_formulas_keep_source_addresses() {
    for kind in [0, 2] {
        check_links(Special(kind, true), false);
    }
}

#[test]
fn wps_scattered_formulas_share_one_book() {
    for mode in [PasteMode::Formulas, PasteMode::FormulasNumFmt] {
        check_links(Wps(mode), true);
    }
}

#[test]
fn special_scattered_formulas_share_one_book_with_or_without_transpose() {
    for kind in [0, 2] {
        for transpose in [false, true] {
            check_links(Special(kind, transpose), true);
        }
    }
}

#[test]
fn values_only_never_resolve_external_formula_text() {
    let env = TestEnv::new("external-special-literal");
    write_source(&env);
    for entry in [Wps(PasteMode::Values), Special(1, false), Special(1, true)] {
        let mut app = crate::document_tests::app();
        app.wb.path = Some(env.path("literal.xlsx"));
        entry.paste(&mut app, FIRST);
        assert!(app.wb.links.is_empty());
        assert!(app.wb.sheet(0).formula_of(0, 0).is_none());
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text(FIRST.into()));
    }
}

#[test]
fn rejected_pastes_leave_no_link_or_history() {
    let env = TestEnv::new("external-special-denied");
    write_source(&env);
    for entry in [
        Wps(PasteMode::Formulas),
        Special(0, false),
        Special(2, true),
    ] {
        for scattered in [false, true] {
            let mut app = crate::document_tests::app();
            app.wb.path = Some(env.path("denied.xlsx"));
            app.wb.fixture_sheet_mut(0).protection = Some(Default::default());
            if scattered {
                app.doc.view.extra_sel = vec![(4, 3, 4, 3)];
                app.doc.view.bump_extra_sel_rev();
            }
            let before = (app.undo.depth(), app.wb.dirty, app.wb.styles.len());
            entry.paste(&mut app, FIRST);
            assert_eq!(
                (app.undo.depth(), app.wb.dirty, app.wb.styles.len()),
                before
            );
            assert!(app.wb.links.is_empty(), "{entry:?}, scattered={scattered}");
            for (r, c) in [(0, 0), (4, 3)] {
                assert!(app.wb.sheet(0).formula_of(r, c).is_none());
                assert_eq!(app.wb.sheet(0).value(r, c), Value::Empty);
            }
        }
    }
}

#[test]
fn wps_without_borders_also_registers_formulas() {
    for scattered in [false, true] {
        check_links(Wps(PasteMode::NoBorders), scattered);
    }
}

#[test]
fn changing_values_to_formulas_registers_only_when_reapplied() {
    check_links(Reapply(2), false);
}

#[test]
fn changing_values_to_transpose_registers_the_new_destinations() {
    check_links(Reapply(4), false);
}

#[test]
fn shared_wps_and_special_pastes_publish_book_and_formula_together() {
    check_shared(&[
        Wps(PasteMode::Formulas),
        Special(0, false),
        Special(2, true),
    ]);
}

#[test]
fn dense_office_wps_and_special_preserve_a1_and_refresh_stale_values() {
    for entry in [OfficeWps, OfficeSpecial] {
        check_links(entry, false);
    }
}

#[test]
fn shared_dense_office_block_publishes_the_a1_book_and_formula_together() {
    check_shared(&[OfficeDirect]);
}

fn check_shared(entries: &[Entry]) {
    use crate::document_tests::{
        review_183_poll_until, sharing_fixes_tests::connect_shared_drive_delegated_pair,
    };
    let env = TestEnv::new("external-special-shared");
    write_source(&env);
    for (i, &entry) in entries.iter().enumerate() {
        let (path, mut host, mut guest) = connect_shared_drive_delegated_pair(
            &env,
            &format!("shared-{i}.xlsx"),
            Workbook::new_blank(),
        );
        entry.paste(&mut guest, PAIR);
        guest.drain_collab_outbox_all();
        let (r, c) = if matches!(entry, Special(_, true)) {
            (1, 0)
        } else {
            (0, 1)
        };
        let expected = [(0, 0, entry.expected(1)), (r, c, entry.expected(2))];
        let linked = |wb: &Workbook| {
            wb.links.len() == 1
                && wb.links[0].target.ends_with("src.xlsx")
                && expected.iter().all(|&(r, c, ref f)| {
                    wb.sheet(0)
                        .formula_of(r, c)
                        .is_some_and(|v| v.trim_start_matches('=') == f.as_str())
                })
        };
        review_183_poll_until(
            &mut [&mut host, &mut guest],
            8000,
            &format!("{entry:?} with links"),
            |p| p.iter().all(|app| linked(&app.wb)),
        );
        host.save(false);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while host.tasks.saving.is_some() || host.wb.dirty || guest.wb.dirty {
            host.poll_net();
            host.poll_save();
            guest.poll_net();
            guest.poll_save();
            assert!(
                std::time::Instant::now() < deadline,
                "{entry:?}: {} / {}",
                host.status,
                guest.status
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut reopened = sheetcore::xlsx::load(&path).unwrap();
        assert!(linked(&reopened), "{entry:?}");
        sheetcore::xlinks::refresh(&mut reopened);
        sheetcore::formula::recalc_all_force(&mut reopened);
        assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(555.));
        assert_eq!(reopened.sheet(0).value(r, c), Value::Number(777.));
        guest.leave_session();
        host.leave_session();
    }
}

#[test]
fn text_targets_and_quoted_fields_do_not_leave_unused_books() {
    let env = TestEnv::new("external-special-text-target");
    write_source(&env);
    for entry in [
        Wps(PasteMode::Formulas),
        Special(0, false),
        Special(2, true),
    ] {
        let mut app = crate::document_tests::app();
        app.wb.path = Some(env.path("text-target.xlsx"));
        let id = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "@".into(),
            ..Default::default()
        });
        let (r, c) = if matches!(entry, Special(_, true)) {
            (1, 0)
        } else {
            (0, 1)
        };
        app.wb.sheets[0].set_style(r, c, id);
        entry.paste(&mut app, &format!("\"=[quoted.xlsx]Data!A1\"\t{FIRST}"));
        assert!(app.wb.links.is_empty(), "{entry:?}");
        for (r, c, literal) in [(0, 0, "=[quoted.xlsx]Data!A1"), (r, c, FIRST)] {
            assert!(app.wb.sheet(0).formula_of(r, c).is_none());
            assert_eq!(app.wb.sheet(0).value(r, c), Value::Text(literal.into()));
        }
    }
}
