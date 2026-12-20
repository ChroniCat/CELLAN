use super::*;
use sheetcore::sort_filter::Filter;

fn two_tables() -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.has_open_workbook = true;
    let sh = app.wb.sheet_mut(0);
    for (r, row) in [
        ["type", "amount", "area", "id"],
        ["yes", "3", "east", "a"],
        ["no", "2", "east", "b"],
        ["yes", "1", "west", "c"],
        ["yes", "4", "east", "d"],
    ]
    .into_iter()
    .enumerate()
    {
        for (c, text) in row.into_iter().enumerate() {
            sh.set(
                r as u32,
                c as u32,
                Cell {
                    value: Value::Text(text.into()),
                    formula: None,
                },
            );
        }
    }
    for col in [0, 2] {
        app.sel = (0, col);
        app.sel_end = (4, col + 1);
        app.make_table();
        app.sel = (1, col);
        app.sel_end = app.sel;
        app.filter_by_cell_value();
    }
    let sh = app.wb.sheet(0);
    assert_eq!(sh.filters().count(), 2);
    assert!(sh.hidden_rows.contains(&2) && sh.hidden_rows.contains(&3));
    app
}

#[test]
fn table_filter_selection_shortcuts_sort_and_undo_preserve_neighbors() {
    let _env = test_env::TestEnv::new("table-selection-shortcuts");
    let mut app = two_tables();
    let left = app.wb.sheet(0).filter_at(1, 0).unwrap().clone();
    app.wb.sheet_mut(0).hidden_rows_user.insert(2);
    app.start_filter();
    assert!(app.wb.sheet(0).filter_at(1, 2).is_none());
    assert!(!app.wb.sheet(0).hidden_rows.contains(&3));
    assert!(app.wb.sheet(0).hidden_rows.contains(&2));
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(0).hidden_rows.contains(&3));
    assert!(app.apply_undo(true));
    app.start_filter();
    assert!(!app.wb.sheet(0).filter_at(1, 2).unwrap().has_any_active());
    assert_eq!(app.wb.sheet(0).filter_at(1, 0), Some(&left));
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&2));
    app.sel = (1, 1);
    app.sel_end = app.sel;
    app.request_multi_sort();
    assert_eq!(app.sel_rect(), (0, 0, 4, 1));
    assert!(app.dialogs.data.data_dlg.take().unwrap().header);
    app.request_sort(1, false);
    let sh = app.wb.sheet(0);
    assert_eq!(sh.value(1, 1), Value::Text("4".into()), "{}", app.status);
    assert_eq!(sh.value(1, 3), Value::Text("a".into()));
    assert!(sh.hidden_rows.contains(&3));
    assert!(app.apply_undo(false));
    assert!(app.wb.sheet(0).hidden_rows.contains(&2));
    assert!(!app.wb.sheet(0).hidden_rows.contains(&3));
    assert!(app.apply_undo(true));
    assert!(app.wb.sheet(0).hidden_rows.contains(&3));
}

#[test]
fn table_filter_clipboard_uses_combined_visible_rows_and_keeps_hidden_cells() {
    let _env = test_env::TestEnv::new("table-clipboard-rows");
    let mut app = two_tables();
    clear_test_clipboard();
    let ctx = egui::Context::default();
    app.sel = (1, 1);
    app.sel_end = (4, 1);
    app.clip_copy(false, &ctx);
    let text = app.clipboard.clip_stamp.clone();
    assert_eq!(
        text.as_deref().unwrap().lines().collect::<Vec<_>>(),
        ["3", "4"]
    );
    app.sel = (1, 3);
    app.sel_end = (4, 3);
    app.clip_paste(false, text);
    let values = |app: &SheetApp| {
        (1..=4)
            .map(|r| app.wb.sheet(0).value(r, 3).display())
            .collect::<Vec<_>>()
    };
    assert_eq!(values(&app), ["3", "b", "c", "4"], "{}", app.status);
    assert!(app.apply_undo(false));
    assert_eq!(values(&app), ["a", "b", "c", "d"]);
    assert_eq!(app.wb.sheet(0).filters().count(), 2);
}

#[test]
fn table_filter_creation_replay_preserves_another_tables_live_criteria() {
    let _env = test_env::TestEnv::new("table-creation-replay");
    let mut app = two_tables();
    assert!(app.apply_undo(false)); // return the second table to unfiltered
    let sh = app.wb.sheet_mut(0);
    let mut newer = Filter::new(0, 0, 4, 1);
    newer
        .allows
        .insert(0, ["no".to_string()].into_iter().collect());
    assert!(sh.set_table_filter("Table1", newer.range, Some(newer.clone())));
    app.recalc_filter_hidden();
    for redo in [false, true] {
        assert!(app.apply_undo(redo), "{}", app.status);
        let sh = app.wb.sheet(0);
        assert_eq!(sh.tables.len(), 1 + usize::from(redo));
        assert_eq!(sh.filter_at(0, 0), Some(&newer));
        assert!(sh.hidden_rows.contains(&1) && !sh.hidden_rows.contains(&2));
    }
    app.sel = (0, 1);
    app.sel_end = (4, 2);
    app.make_table();
    assert_eq!(app.wb.sheet(0).tables.len(), 2);
    app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    app.sheet_idx = 1;
    app.wb.sheet_mut(1).set(
        4,
        2,
        Cell {
            value: Value::Number(1.0),
            formula: None,
        },
    );
    app.wb.sheet_mut(1).set(
        0,
        1,
        Cell {
            value: Value::Text("key".into()),
            formula: None,
        },
    );
    app.make_table();
    assert_eq!(app.wb.sheet(1).tables[0].name, "Table3");
}

#[test]
fn table_filter_disconnected_undo_and_cloned_closed_filter_are_preserved() {
    let _env = test_env::TestEnv::new("table-filter-disconnected");
    let mut app = two_tables();
    let saved = app.wb.sheet(0).tables.clone();
    app.doc.collab.room_lost = true;
    assert!(!app.apply_undo(false));
    assert!(!app.disable_filter());
    assert_eq!(app.wb.sheet(0).tables, saved);
    app.doc.collab.room_lost = false;
    assert!(app.disable_filter());
    let mut copy = app.wb.sheet(0).clone();
    copy.filter_dirty = false;
    let original = copy.name.clone();
    SheetApp::prepare_cloned_sheet_objects(&app.wb, &mut copy, &original);
    assert!(copy.filter_dirty);
    assert!(copy.filter_at(0, 2).is_none());
    assert!(copy.filter_at(0, 0).unwrap().has_any_active());
}

#[test]
fn ribbon_filter_main_button_on_selected_header_row_removes_only_the_target_filter() {
    let _env = test_env::TestEnv::new("ribbon-filter-header-row");
    let ctx = egui::Context::default();
    let mut app = two_tables();
    let action = app.chrome.ribbon.tabs.iter()
        .flat_map(|tab| &tab.groups)
        .flat_map(|group| &group.children)
        .find_map(|node| match node {
            ribbon::Node::Split { ctl, menu } if ctl.id == "SortFilter" => {
                assert_eq!(menu.ctl.id, "SortFilterMenu");
                Some(ctl.action().to_owned())
            }
            _ => None,
        }).expect("Home Sort & Filter must have a clickable primary action");
    assert_eq!(action, "Filter");
    let right = app.wb.sheet(0).filter_at(0, 2).unwrap().clone();
    app.sel = (0, 0);
    app.sel_end = (0, sheetcore::sync::MAX_COLS - 1);
    app.ribbon_action(&action, &ctx);
    assert_eq!(app.wb.sheet(0).filters().count(), 2, "ambiguous row must keep both filters");
    app.sel_end = app.sel;
    app.ribbon_action(&action, &ctx);
    assert!(app.wb.sheet(0).filter_at(0, 0).is_none());
    app.wb.sheet_mut(0).hidden_rows_user.insert(4);
    app.recalc_filter_hidden();
    assert!(app.wb.sheet(0).hidden_rows.contains(&3));
    app.sel_end = (0, sheetcore::sync::MAX_COLS - 1);
    assert!(app.ctl_state("DataFilter").checked);
    let mut protection = sheetcore::protection::SheetProtection::default();
    protection.perms.auto_filter = false;
    app.wb.sheet_mut(0).protection = Some(protection);
    app.ribbon_action(&action, &ctx);
    assert_eq!(app.wb.sheet(0).filter_at(0, 2), Some(&right));
    app.wb.sheet_mut(0).protection = None;
    app.ribbon_action(&action, &ctx);
    assert_eq!(app.wb.sheet(0).filters().count(), 0, "dropdown arrows must be removed");
    assert!(!app.wb.sheet(0).hidden_rows.contains(&3), "filter-hidden row becomes visible");
    assert!(app.wb.sheet(0).hidden_rows_user.contains(&4), "manually hidden row stays hidden");
    assert!(!app.ctl_state("SortFilter").checked);
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).filter_at(0, 2), Some(&right));
    assert!(app.apply_undo(true));
    assert!(app.wb.sheet(0).filter_at(0, 2).is_none());
}
