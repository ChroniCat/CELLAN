use super::*;
use eframe::egui;
use sheetcore::{Cell, Value, protection::SheetProtection};

#[test]
fn filter_preview_is_read_only_and_apply_preserves_other_columns_and_selection() {
    let _env = crate::test_env::TestEnv::new("ai_filter_columns");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let name = app.wb.sheet(0).name.clone();
    let args = |col, value| json!({"sheet":name,"range":"B2:D8","operation":"values","column":col,"values":[value]});
    app.sel = (10, 6);
    app.sel_end = app.sel;
    let first = Plan::build(&app, "set_filter", &args("C", "甲")).unwrap();
    let (_, preview) = first.preview(&app);
    assert_eq!(preview.rects, vec![(1, 1, 7, 3)]);
    assert!(preview.cells[0].3.contains("甲"));
    assert!(app.wb.sheet(0).filter.is_none());
    first.apply(&mut app).unwrap();
    let second = Plan::build(&app, "set_filter", &args("D", "乙")).unwrap();
    second.apply(&mut app).unwrap();
    let filter = app.wb.sheet(0).filter.as_ref().unwrap();
    assert!(filter.allows[&2].contains("甲") && filter.allows[&3].contains("乙"));
    assert_eq!(app.sel, (10, 6));
    app.do_undo(false);
    let filter = app.wb.sheet(0).filter.as_ref().unwrap();
    assert!(filter.allows.contains_key(&2) && !filter.allows.contains_key(&3));
    assert!(Plan::build(&app, "set_filter", &args("A", "越界")).is_err());
}

#[test]
fn bounded_rules_validate_before_writing_and_support_undo() {
    let _env = crate::test_env::TestEnv::new("ai_rules_undo");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let name = app.wb.sheet(0).name.clone();
    let args = |items| json!({"sheet":name,"range":"C2:D4","kind":"list","items":items});
    assert!(Plan::build(&app, "set_validation", &args(vec!["中".repeat(256)])).is_err());
    assert!(Plan::build(&app, "set_validation", &args(vec!["a,b".into()])).is_err());
    let plan = Plan::build(&app, "set_validation", &args(vec!["A".into(), "B".into()])).unwrap();
    plan.apply(&mut app).unwrap();
    assert_eq!(app.wb.sheet(0).dv[0].ranges, vec![(1, 2, 3, 3)]);
    assert_eq!(app.wb.sheet(0).dv[0].f1, "\"A,B\"");
    app.do_undo(false);
    assert!(app.wb.sheet(0).dv.is_empty());
    let cf =
        |color| json!({"sheet":name,"range":"C2:D4","operation":"data_bar","high_color":color});
    assert!(Plan::build(&app, "set_conditional_format", &cf("#xyz123")).is_err());
    Plan::build(&app, "set_conditional_format", &cf("#00FF77"))
        .unwrap()
        .apply(&mut app)
        .unwrap();
    assert_eq!(app.wb.sheet(0).cf.blocks[0].ranges, vec![(1, 2, 3, 3)]);
    app.do_undo(false);
    assert!(app.wb.sheet(0).cf.blocks.is_empty());
    app.wb.sheet_mut(0).protection = Some(SheetProtection {
        sheet: true,
        ..Default::default()
    });
    assert!(Plan::build(&app, "set_validation", &args(vec!["X".into()])).is_err());
}

#[test]
fn structural_preview_and_undo_preserve_cell_contents() {
    let _env = crate::test_env::TestEnv::new("ai_structural_undo");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let name = app.wb.sheet(0).name.clone();
    app.wb.sheet_mut(0).set(
        1,
        4,
        Cell {
            value: Value::Text("保留".into()),
            formula: None,
        },
    );
    let args = json!({"sheet":name,"range":"B2:B3","operation":"insert_rows"});
    let plan = Plan::build(&app, "edit_structure", &args).unwrap();
    assert_eq!(plan.preview(&app).1.rects[0], (1, 0, 2, 16383));
    assert_eq!(plan.apply(&mut app).unwrap()["changed"], true);
    assert_eq!(app.wb.sheet(0).value(3, 4), Value::Text("保留".into()));
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).value(1, 4), Value::Text("保留".into()));
}

#[test]
fn tx_perm_m5_workbook_commands_use_host_authoritative_locks_and_lease_ttl() {
    use crate::data_reorder::{sort_apps_with_baseline, until};

    let env = crate::test_env::TestEnv::new("tx_perm_m5_host_locks_ttl");
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("分类".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("东".into()), formula: None });
        sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
        sh.set(2, 0, Cell { value: Value::Text("西".into()), formula: None });
        sh.set(2, 1, Cell { value: Value::Number(20.0), formula: None });
    });

    // 1) Guest acquires an authoritative cell edit lock on B2 (1, 1).
    let guest_site = guest.net.as_ref().unwrap().site;
    guest.doc.collab.pending_edit = Some(String::new());
    guest.net.as_ref().unwrap().request_lock(0, 1, 1, "Guest");
    until(&mut host, &mut guest, |h, g| {
        g.doc.collab.my_lock == Some((0, 1, 1))
            && h.net
                .as_ref()
                .and_then(|n| n.host_lock_conflict_rect(0, (0, 0, 2, 1)))
                .is_some_and(|(site, ..)| site == guest_site)
    });

    // Clear host's local lease cache to prove Plan::build consults host_locks directly!
    host.doc.collab.locks = Default::default();

    let filter_args = json!({
        "sheet": "Sheet1",
        "range": "A1:B3",
        "operation": "values",
        "column": "A",
        "values": ["东"]
    });
    let err_filter = Plan::build(&host, "set_filter", &filter_args)
        .err()
        .expect("set_filter must respect host authoritative locks");
    assert!(
        err_filter.contains("正在编辑"),
        "unexpected filter lock error: {err_filter}"
    );

    let chart_args = json!({
        "sheet": "Sheet1",
        "range": "A1:B3",
        "operation": "create",
        "kind": "column",
        "title": "销售"
    });
    let err_chart = Plan::build(&host, "manage_chart", &chart_args)
        .err()
        .expect("manage_chart must respect host authoritative locks");
    assert!(
        err_chart.contains("正在编辑"),
        "unexpected chart lock error: {err_chart}"
    );

    // Release guest lock -> commands succeed again.
    guest.net.as_ref().unwrap().release_lock(0, 1, 1);
    until(&mut host, &mut guest, |h, _| {
        h.net
            .as_ref()
            .and_then(|n| n.host_lock_conflict_rect(0, (0, 0, 2, 1)))
            .is_none()
    });
    assert!(Plan::build(&host, "set_filter", &filter_args).is_ok());
    assert!(Plan::build(&host, "manage_chart", &chart_args).is_ok());

    // 2) Expired local lease in doc.collab.locks must be ignored based on lease TTL!
    let mut offline = SheetApp::new_with_context(&egui::Context::default(), None);
    {
        let sh = offline.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("分类".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("东".into()), formula: None });
        sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
    }
    // Advance lock_origin back beyond DEFAULT_LEASE_TTL_MS so timestamp 0 is expired.
    offline.app.t0 = std::time::Instant::now()
        - std::time::Duration::from_millis(sheetcore::sync::DEFAULT_LEASE_TTL_MS + 5_000);
    offline.doc.collab.locks.request(0, 1, 1, 99, "StalePeer", 0);
    assert!(
        Plan::build(&offline, "set_filter", &filter_args).is_ok(),
        "expired lease must not block set_filter"
    );
    assert!(
        Plan::build(&offline, "manage_chart", &chart_args).is_ok(),
        "expired lease must not block manage_chart"
    );
    // Fresh active lease at lock_now() from a distinct site MUST block both.
    let now = offline.lock_now();
    offline.doc.collab.locks.request(0, 1, 1, 100, "ActivePeer", now);
    assert!(
        Plan::build(&offline, "set_filter", &filter_args)
            .err()
            .is_some_and(|e| e.contains("ActivePeer")),
        "active lease must block set_filter"
    );
    assert!(
        Plan::build(&offline, "manage_chart", &chart_args)
            .err()
            .is_some_and(|e| e.contains("ActivePeer")),
        "active lease must block manage_chart"
    );
}

#[test]
fn tx_perm_h6_cf_and_dv_clear_noop_vs_room_lost_rejection() {
    let _env = crate::test_env::TestEnv::new("tx_perm_h6_noop_vs_reject");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);

    // 1) Clearing CF or DV on an empty sheet offline is a harmless no-op (`ok: true, changed: false`).
    let (_, cf_noop) = app.ai_workbook_command(
        "set_conditional_format",
        &json!({"sheet": "Sheet1", "range": "A1:B3", "operation": "clear"}),
    );
    assert_eq!(cf_noop["ok"], true, "empty CF clear must be a no-op: {cf_noop}");
    assert_eq!(cf_noop["changed"], false, "{cf_noop}");

    let (_, dv_noop) = app.ai_workbook_command(
        "set_validation",
        &json!({"sheet": "Sheet1", "range": "A1:B3", "kind": "clear"}),
    );
    assert_eq!(dv_noop["ok"], true, "empty DV clear must be a no-op: {dv_noop}");
    assert_eq!(dv_noop["changed"], false, "{dv_noop}");

    // 2) With `room_lost = true`, add/clear CF and add/clear DV MUST return `ok: false` (never silent no-op).
    app.doc.collab.room_lost = true;
    for (name, args) in [
        ("set_conditional_format", json!({"sheet": "Sheet1", "range": "A1:B3", "operation": "data_bar"})),
        ("set_conditional_format", json!({"sheet": "Sheet1", "range": "A1:B3", "operation": "clear"})),
        ("set_validation", json!({"sheet": "Sheet1", "range": "A1:B3", "kind": "list", "items": ["A", "B"]})),
        ("set_validation", json!({"sheet": "Sheet1", "range": "A1:B3", "kind": "clear"})),
    ] {
        let (_, res) = app.ai_workbook_command(name, &args);
        assert_eq!(
            res["ok"], false,
            "{name} with room_lost=true must fail loudly instead of silent ok: {res}"
        );
    }
}
