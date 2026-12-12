use super::*;
use sheetcore::model::{Cell, Value};
use sheetcore::xlinks::{BookFilter, ExternalBook};

#[test]
fn open_link_repoint_same_named_workbooks_and_close_bound_source() {
    let env = crate::test_env::TestEnv::new("xlink-same-name");
    let mut app = crate::SheetApp::new_with_context(&egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    let first = env.path("a").join("data.xlsx");
    let second = env.path("b").join("data.xlsx");
    app.wb.path = Some(first.clone());
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(11.0), formula: None });
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(second.clone());
    app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(22.0), formula: None });
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(env.path("summary.xlsx"));
    let (target, abs) = xlink_file_targets(app.wb.path.as_deref(), &first).unwrap();
    app.wb.links.push(ExternalBook { index: 1, target, abs: Some(abs), ..Default::default() });
    let filters = [BookFilter { any_ref: true, fallback_all: true, ..Default::default() }];
    assert_eq!(sync_xlinks_from_open_tabs_inline_with_filters(&mut app, &filters).len(), 1);
    assert_eq!(app.wb.links[0].cache[&(0, 0, 0)], Value::Number(11.0));
    let (target, abs) = xlink_file_targets(app.wb.path.as_deref(), &second).unwrap();
    app.wb.links[0].target = target;
    app.wb.links[0].abs = Some(abs);
    assert_eq!(sync_xlinks_from_open_tabs_inline_with_filters(&mut app, &filters).len(), 1);
    assert_eq!(app.wb.links[0].cache[&(0, 0, 0)], Value::Number(22.0));
    assert!(sync_xlinks_from_open_tabs_inline_with_filters(&mut app, &filters).is_empty());
    let key = (app.doc_uid, 1);
    assert!(app.app.xlink_tab_gens.contains_key(&key));
    app.force_close_tab(1);
    assert!(!app.app.xlink_tab_gens.contains_key(&key));
    assert!(sync_xlinks_from_open_tabs_inline_with_filters(&mut app, &filters).is_empty());
    assert_eq!(app.wb.links[0].cache[&(0, 0, 0)], Value::Number(22.0));
}
