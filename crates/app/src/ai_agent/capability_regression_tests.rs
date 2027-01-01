//! Regressions for the assistant's table, comment, rule and room commands. Each
//! request goes through the same preview and commit handlers as a real turn.
use super::*;
use crate::ai_runtime::patch::CollabDeliveryStatus;
use crate::ai_runtime::protocol::RiskLevel;
use crate::data_reorder::{sort_apps_with_baseline, until};
use sheetcore::model::CellRef;

#[cfg(test)]
mod fixtures {
    use super::*;

    pub(super) fn run(
        app: &mut SheetApp,
        ctx: &egui::Context,
        tool: &str,
        args: JsonValue,
    ) -> Result<(PatchPreview, PatchCommitReceipt), String> {
        preview_and_commit_tool_for_test(app, ctx, tool, args)
    }

    pub(super) fn patch(
        app: &mut SheetApp,
        ctx: &egui::Context,
        op: JsonValue,
    ) -> Result<(PatchPreview, PatchCommitReceipt), String> {
        run(app, ctx, "apply_workbook_patch", json!({"summary": "测试", "ops": [op]}))
    }

    pub(super) fn text(s: &str) -> Cell {
        Cell { value: Value::Text(s.into()), formula: None }
    }

    pub(super) fn seed(wb: &mut sheetcore::Workbook) {
        let sh = wb.sheet_mut(0);
        let rows = [("财务", 300.), ("研发", 100.), ("财务", 500.), ("研发", 200.)];
        sh.set(0, 0, text("部门"));
        sh.set(0, 1, text("金额"));
        for (r, (dept, amount)) in (1..).zip(rows) {
            sh.set(r, 0, text(dept));
            sh.set(r, 1, number(amount));
        }
    }

    pub(super) fn seeded(ctx: &egui::Context) -> Box<SheetApp> {
        let mut app = attach_direct_ai_app(ctx);
        seed(&mut app.wb);
        app
    }

    pub(super) fn with_table(ctx: &egui::Context) -> Box<SheetApp> {
        let mut app = seeded(ctx);
        patch(&mut app, ctx, json!({"op": "table", "range": "A1:B5", "action": "create"}))
            .expect("table");
        app
    }

    /// Departments and amounts of the rows a filter leaves on screen.
    pub(super) fn visible(app: &SheetApp) -> Vec<String> {
        let sh = app.wb.sheet(0);
        (1..5)
            .filter(|r| !sh.hidden_rows.contains(r))
            .map(|r| format!("{}{}", app.wb.display_cell(0, r, 0), app.wb.display_cell(0, r, 1)))
            .collect()
    }

    pub(super) fn column(wb: &sheetcore::Workbook, c: u32, rows: u32) -> Vec<String> {
        (0..rows).map(|r| wb.display_cell(0, r, c)).collect()
    }

    /// Commit from one room member, then pump both until the host has answered.
    pub(super) fn run_in_room(
        host: &mut SheetApp,
        guest: &mut SheetApp,
        ctx: &egui::Context,
        tool: &str,
        args: JsonValue,
    ) -> Result<PatchCommitReceipt, String> {
        let (_, receipt) = run(guest, ctx, tool, args)?;
        let CollabDeliveryStatus::PendingRoomEcho { room_tx_id, kind } = receipt.collab else {
            return Ok(receipt);
        };
        let (tx, rx) = mpsc::sync_channel(1);
        guest.handle_host_await_room_receipt(room_tx_id, kind, CancelToken::new(), tx, ctx);
        let start = Instant::now();
        loop {
            host.poll_net();
            guest.poll_net();
            guest.advance_pending_host_ops(ctx);
            if let Ok(answer) = rx.try_recv() {
                let answer = answer?;
                return match &answer.collab {
                    CollabDeliveryStatus::RejectedByRoom { reason } => Err(reason.clone()),
                    _ => Ok(answer),
                };
            }
            assert!(start.elapsed() < Duration::from_secs(10), "no receipt: {}", guest.status);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    pub(super) fn matches_condition(app: &SheetApp, r: u32, c: u32) -> bool {
        use sheetcore::formula::FValue;
        let sh = app.wb.sheet(0);
        let mut stats = sheetcore::cf::CfStats::default();
        sheetcore::cf::refresh_stats(sh, &mut stats);
        !sheetcore::cf::overlay_at_with_eval(&sh.cf, &stats, sh, r, c, |f: &str, _, _| {
            match sheetcore::formula::eval_formula(&app.wb, 0, f) {
                FValue::Number(n) => Some(Value::Number(n)),
                FValue::Text(t) => Some(Value::Text(t.to_string().into())),
                _ => None,
            }
        })
        .is_empty()
    }

    /// Preview only: what the confirmation card would say, or why the request is refused.
    pub(super) fn preview(app: &mut SheetApp, ctx: &egui::Context, tool: &str, args: JsonValue) -> Result<PatchPreview, String> {
        let patch = crate::ai_runtime::tools::parse_patch_for_test(tool, &args)?;
        let (tx, rx) = mpsc::sync_channel(1);
        app.handle_host_preview_patch(patch, CancelToken::new(), tx, ctx);
        until_answer(app, ctx, &rx)
    }

    fn until_answer<T>(app: &mut SheetApp, ctx: &egui::Context, rx: &mpsc::Receiver<Result<T, String>>) -> Result<T, String> {
        let start = Instant::now();
        loop {
            if let Ok(answer) = rx.try_recv() {
                return answer;
            }
            app.advance_pending_host_ops(ctx);
            assert!(start.elapsed() < Duration::from_secs(10), "no answer");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Department by amount, with a department filter and a rank on the amount.
    pub(super) fn with_pivot(ctx: &egui::Context) -> Box<SheetApp> {
        use sheetcore::pivot_engine::{TopNFilter, TopNKind};
        let mut app = seeded(ctx);
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 2, text("月份"));
        for r in 1..5 {
            sh.set(r, 2, text(if r % 2 == 0 { "二月" } else { "一月" }));
        }
        run(&mut app, ctx, "manage_pivot", json!({"range": "A1:C5", "operation": "create",
            "row_columns": [1], "values": [{"column": 2, "aggregation": "count"},
                {"column": 2, "aggregation": "sum", "label": "合计金额", "num_format": "0.00"}],
            "filter_columns": [{"column": 3, "keep": ["一月"]}], "new_sheet": true, "name": "汇总"}))
        .expect("pivot");
        let mut pivots = app.wb.pivots.to_vec();
        pivots[0].options.row_ext[0].top_n = Some(TopNFilter::items(TopNKind::Top, 1, 1));
        app.wb.pivots = pivots.into();
        app
    }

    pub(super) fn pivot_cell(app: &SheetApp) -> String {
        let (r, c, ..) = app.wb.pivots[0].rect;
        crate::cell_name(r, c)
    }

    pub(super) fn update_pivot(app: &mut SheetApp, ctx: &egui::Context, fields: JsonValue) -> Result<PatchPreview, String> {
        let model = &app.wb.pivots[0];
        let mut args = json!({"sheet": app.wb.sheet(model.target_sheet).name, "range": pivot_cell(app),
            "operation": "update"});
        args.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        run(app, ctx, "manage_pivot", args).map(|(preview, _)| preview)
    }
}

use fixtures::*;

#[test]
fn sorting_and_deduplicating_keep_the_filter_on_matching_rows() {
    let _env = TestEnv::new("ai-reorder-filter");
    let ctx = egui::Context::default();
    let filter = json!({"range": "A1:B5", "operation": "compare", "column": "A",
        "operator": "not_contains", "value": "研发"});
    for request in [
        json!({"op": "multi_sort", "range": "A1:B5", "has_header": true,
            "sort_keys": [{"col": "B", "asc": true}]}),
        json!({"op": "sort_asc", "range": "A1:B5", "key_column": "B"}),
    ] {
        let mut app = seeded(&ctx);
        run(&mut app, &ctx, "set_filter", filter.clone()).expect("filter");
        assert_eq!(visible(&app), ["财务300", "财务500"]);
        run(&mut app, &ctx, "data_operation", request.clone()).expect("sort");
        assert_eq!(visible(&app), ["财务300", "财务500"], "{request}");
        app.do_undo(false);
        assert_eq!(column(&app.wb, 1, 5), ["金额", "300", "100", "500", "200"]);
        assert_eq!(visible(&app), ["财务300", "财务500"]);
    }
    let mut app = seeded(&ctx);
    app.wb.sheet_mut(0).set(3, 1, number(300.));
    run(&mut app, &ctx, "set_filter", filter).expect("filter");
    run(&mut app, &ctx, "data_operation", json!({"op": "deduplicate", "range": "A1:B5",
        "has_header": true, "columns": ["A", "B"]}))
    .expect("deduplicate");
    assert!(visible(&app).iter().filter(|row| !row.is_empty()).all(|row| row.starts_with("财务")),
        "{:?}", visible(&app));
}

#[test]
fn sort_keys_honor_desc_and_refuse_unknown_or_contradictory_fields() {
    let _env = TestEnv::new("ai-sort-keys");
    let ctx = egui::Context::default();
    let sort = |app: &mut SheetApp, key: JsonValue| {
        run(app, &ctx, "data_operation", json!({"op": "multi_sort", "range": "A1:B5",
            "has_header": true, "sort_keys": [key]}))
    };
    let mut app = seeded(&ctx);
    sort(&mut app, json!({"col": "B", "desc": true})).expect("desc");
    assert_eq!(column(&app.wb, 1, 5), ["金额", "500", "300", "200", "100"]);
    for bad in [
        json!({"col": "B", "reverse": true}),
        json!({"col": "B", "asc": true, "desc": true}),
    ] {
        assert!(sort(&mut app, bad.clone()).is_err(), "{bad} was accepted");
    }
    assert_eq!(column(&app.wb, 1, 5), ["金额", "500", "300", "200", "100"]);
}

#[test]
fn room_sort_moves_whole_rows_around_a_teammates_edit() {
    let env = TestEnv::new("ai-room-sort");
    let ctx = egui::Context::default();
    let names = ["甲", "乙", "丙", "丁"];
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        let sh = wb.sheet_mut(0);
        for (r, (n, name)) in (0..).zip([2., 1., 4., 3.].into_iter().zip(names)) {
            sh.set(r, 0, number(n));
            sh.set(r, 1, text(name));
        }
    });
    attach_ai(&mut guest);
    let (_, submitted) = run(&mut guest, &ctx, "data_operation", json!({"op": "multi_sort",
        "range": "A1:B4", "has_header": false, "sort_keys": [{"col": "A", "asc": true}]}))
    .expect("sort");
    assert!(
        matches!(submitted.collab, CollabDeliveryStatus::PendingRoomEcho { .. }),
        "a room sort is one ordered transaction, got {:?}",
        submitted.collab
    );
    // Before the host sees the sort, a teammate edits a row it will move.
    host.sel = (3, 1);
    host.sel_end = host.sel;
    host.begin_edit(Some("丁改".into()));
    assert!(host.commit_edit(None));
    until(&mut host, &mut guest, |h, g| {
        let text = |a: &SheetApp| column(&a.wb, 1, 4);
        text(h) == text(g) && text(h).contains(&"丁改".to_owned())
    });
    for app in [&host, &guest] {
        let sh = app.wb.sheet(0);
        for r in 0..4 {
            let expected = match sh.value(r, 0) {
                Value::Number(2.) => "甲",
                Value::Number(1.) => "乙",
                Value::Number(4.) => "丙",
                Value::Number(3.) => "丁改",
                other => panic!("row {r}: {other:?}"),
            };
            assert_eq!(app.wb.display_cell(0, r, 1), expected, "row {r} lost its record");
        }
    }
}

#[test]
fn room_deduplicate_converges_as_one_transaction() {
    let env = TestEnv::new("ai-room-dedup");
    let ctx = egui::Context::default();
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        let sh = wb.sheet_mut(0);
        for (r, (n, name)) in (0..).zip([(2., "甲"), (1., "乙"), (2., "甲"), (1., "乙")]) {
            sh.set(r, 0, number(n));
            sh.set(r, 1, text(name));
        }
    });
    attach_ai(&mut guest);
    let receipt = run_in_room(&mut host, &mut guest, &ctx, "data_operation",
        json!({"op": "deduplicate", "range": "A1:B4", "has_header": false}))
    .expect("deduplicate");
    assert!(matches!(receipt.collab, CollabDeliveryStatus::ConfirmedByHost { .. }));
    until(&mut host, &mut guest, |h, g| column(&h.wb, 1, 4) == column(&g.wb, 1, 4));
    assert_eq!(column(&host.wb, 1, 4), ["甲", "乙", "", ""]);
}

#[test]
fn a_turn_continues_after_the_room_deletes_the_sheet_it_started_on() {
    let env = TestEnv::new("ai-room-delete-start");
    let ctx = egui::Context::default();
    let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
    attach_ai(&mut guest);
    run_in_room(&mut host, &mut guest, &ctx, "manage_sheet",
        json!({"action": "create", "name": "保留"}))
    .expect("create");
    until(&mut host, &mut guest, |h, g| h.wb.sheets.len() == 2 && g.wb.sheets.len() == 2);
    // A room keeps no undo step for a copy or a delete. Both still get their answer.
    let copied = run_in_room(&mut host, &mut guest, &ctx, "manage_sheet",
        json!({"action": "duplicate", "name": "保留", "new_name": "副本"}))
    .expect("duplicate");
    assert!(copied.undo_ids.is_empty() && copied.details["note"].is_string());
    run_in_room(&mut host, &mut guest, &ctx, "manage_sheet",
        json!({"action": "delete", "name": "副本"}))
    .expect("delete the copy");
    guest.load_sheet_view(0);
    guest.ai.runtime_turn_view = Some(guest.ai_view_now());
    let first = guest.wb.sheet(0).name.clone();
    run_in_room(&mut host, &mut guest, &ctx, "manage_sheet",
        json!({"action": "delete", "name": first}))
    .expect("delete");
    until(&mut host, &mut guest, |h, g| h.wb.sheets.len() == 1 && g.wb.sheets.len() == 1);
    run_in_room(&mut host, &mut guest, &ctx, "set_cells",
        json!({"edits": [{"cell": "A1", "value": 42}]}))
    .expect("the next step writes to the sheet now open");
    until(&mut host, &mut guest, |h, g| {
        [h, g].iter().all(|a| a.wb.sheet(0).value(0, 0) == Value::Number(42.))
    });
    assert_eq!(guest.wb.sheet(0).name, "保留");
}

#[test]
fn table_headers_change_only_through_rename_column() {
    let _env = TestEnv::new("ai-table-headers");
    let ctx = egui::Context::default();
    let mut app = with_table(&ctx);
    let before = app.wb.sheet(0).tables[0].columns.clone();
    for (tool, args) in [
        ("data_operation", json!({"op": "find_replace", "range": "A1:B5", "find": "金额", "replace": "合计"})),
        ("data_operation", json!({"op": "clear_all", "range": "B1:B3"})),
        ("set_cells", json!({"edits": [{"cell": "B1", "value": "合计"}]})),
        ("apply_workbook_patch", json!({"summary": "链接", "ops": [{"op": "hyperlinks", "ops": [
            {"action": "set", "cell": "B1", "target": "https://example.com", "text": "合计"}]}]})),
    ] {
        assert!(run(&mut app, &ctx, tool, args.clone()).is_err(), "{args} was accepted");
        assert_eq!(app.wb.display_cell(0, 0, 1), "金额", "{args}");
        assert_eq!(app.wb.sheet(0).tables[0].columns, before, "{args}");
    }
    // Body cells and the supported rename still work.
    run(&mut app, &ctx, "data_operation",
        json!({"op": "find_replace", "range": "A1:B5", "find": "研发", "replace": "技术"}))
    .expect("body replace");
    assert_eq!(app.wb.display_cell(0, 2, 0), "技术");
    patch(&mut app, &ctx, json!({"op": "table", "range": "A1:B5",
        "spec": {"op": "update", "rename_column": {"col": "金额", "new_name": "合计"}}}))
    .expect("rename column");
    assert_eq!(app.wb.display_cell(0, 0, 1), "合计");
}

#[test]
fn reply_numbers_in_one_request_all_refer_to_the_thread_as_read() {
    let _env = TestEnv::new("ai-reply-delete");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    run(&mut app, &ctx, "manage_comments", json!({"ops": [
        {"action": "set", "cell": "A2", "text": "root", "threaded": true},
        {"action": "reply", "cell": "A2", "text": "r1"},
        {"action": "reply", "cell": "A2", "text": "r2"},
        {"action": "reply", "cell": "A2", "text": "r3"}]}))
    .expect("thread");
    run(&mut app, &ctx, "manage_comments", json!({"ops": [
        {"action": "delete_reply", "cell": "A2", "reply_index": 1},
        {"action": "delete_reply", "cell": "A2", "reply_index": 2}]}))
    .expect("delete");
    let left: Vec<_> = app.wb.sheet(0).threads[&CellRef::new(1, 0)]
        .entries
        .iter()
        .map(|e| e.text.clone())
        .collect();
    assert_eq!(left, ["root", "r3"]);
}

#[test]
fn overwrites_the_request_does_not_name_are_counted_and_ask_first() {
    let _env = TestEnv::new("ai-hidden-overwrites");
    let ctx = egui::Context::default();
    let mut app = attach_direct_ai_app(&ctx);
    run(&mut app, &ctx, "set_cells", json!({"edits": [
        {"cell": "A1", "value": "省"}, {"cell": "B1", "value": "市"},
        {"cell": "A2", "value": "广东"}, {"cell": "B2", "value": "广州"},
        {"cell": "A3", "value": "江苏"}, {"cell": "B3", "value": "南京"},
        {"cell": "H1", "value": "重要"}, {"cell": "H2", "value": 123}]}))
    .expect("seed");
    let (cascade, _) = run(&mut app, &ctx, "set_validation", json!({
        "range": "A1:B3", "kind": "cascade", "target_ranges": ["E2:E10", "F2:F10"],
        "helper_mode": "existing_area", "helper_start": "H1", "allow_overwrite": true}))
    .expect("cascade");
    assert_eq!(cascade.overwritten_non_blank_cells, 2, "{}", cascade.summary);
    assert!(cascade.risk >= RiskLevel::BulkOrStructural);

    let mut app = seeded(&ctx);
    let (link, _) = patch(&mut app, &ctx, json!({"op": "hyperlinks", "ops": [
        {"action": "set", "cell": "B2", "target": "https://example.com", "text": "查看"}]}))
    .expect("link");
    assert_eq!(link.overwritten_non_blank_cells, 1);
    assert!(link.risk >= RiskLevel::BulkOrStructural);
    // A link alone keeps the number under it.
    let (link, _) = patch(&mut app, &ctx, json!({"op": "hyperlinks", "ops": [
        {"action": "set", "cell": "B3", "target": "https://example.com"}]}))
    .expect("bare link");
    assert_eq!(link.overwritten_non_blank_cells, 0);
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::Number(100.));

    let thread = |app: &mut SheetApp, author: &str| {
        let note = sheetcore::notes::Note { r: 3, c: 0, author: author.into(), text: "原话".into() };
        app.wb.sheet_mut(0).notes.insert(CellRef::new(3, 0), note);
    };
    thread(&mut app, "另一位同事");
    let (note, _) = run(&mut app, &ctx, "manage_comments", json!({"ops": [
        {"action": "set", "cell": "A4", "text": "改写"}]}))
    .expect("rewrite note");
    assert!(note.risk >= RiskLevel::BulkOrStructural, "{:?}", note.notes);
}

#[test]
fn contradictory_actions_are_refused_before_anything_changes() {
    let _env = TestEnv::new("ai-contradictory-actions");
    let ctx = egui::Context::default();
    let mut app = with_table(&ctx);
    let request = json!({"op": "table", "range": "A1:B5", "spec": {"op": "delete", "action": "update"}});
    let parsed = crate::ai_runtime::tools::parse_patch_for_test(
        "apply_workbook_patch",
        &json!({"summary": "测试", "ops": [request.clone()]}),
    );
    if let Ok(parsed) = parsed {
        assert!(parsed.max_risk_hint() >= RiskLevel::DestructiveOrExternal);
    }
    assert!(patch(&mut app, &ctx, request).is_err());
    assert_eq!(app.wb.sheet(0).tables.len(), 1);
}

#[test]
fn lifting_sheet_protection_asks_even_when_confirmations_are_skipped() {
    let _env = TestEnv::new("ai-unprotect-turbo");
    let ctx = egui::Context::default();
    for approve in [false, true] {
        let server = Llm::bind();
        let mut app = runtime_app(&ctx, &server.base_url);
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
        app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
        start(&server, &mut app, &ctx, "apply_workbook_patch", json!({"summary": "解除保护",
            "ops": [{"op": "sheet_protection", "spec": {"action": "unprotect"}}]}));
        run_to(&mut app, &ctx, |a| a.ai.pending_approval.is_some() || !a.ai.busy);
        let request = app.ai.pending_approval.as_ref().expect("unprotecting must ask");
        assert!(request.preview.as_ref().unwrap().lifts_sheet_protection);
        assert!(app.wb.sheet(0).protection.is_some());
        // Switching modes while it waits must not answer for the user.
        app.set_ai_execution_mode_with_persist(AiExecutionMode::Turbo, false, &ctx);
        assert!(app.ai.pending_approval.is_some());
        app.answer_ai_confirmation(approve, &ctx);
        done(&server, &mut app, &ctx);
        assert_eq!(app.wb.sheet(0).protection.is_none(), approve);
    }
    // Adding protection takes nothing away from the user.
    let mut app = seeded(&ctx);
    let (preview, _) = patch(&mut app, &ctx,
        json!({"op": "sheet_protection", "spec": {"action": "protect"}}))
    .expect("protect");
    assert!(!preview.lifts_sheet_protection);
}

#[test]
fn conditional_formats_match_plain_text_and_dates() {
    let _env = TestEnv::new("ai-cf-operands");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    run(&mut app, &ctx, "set_conditional_format", json!({"range": "A2:A5",
        "operation": "cell_is", "operator": "equal", "formula1": "财务", "fill_hex": "#FFCCCC"}))
    .expect("text rule");
    assert!(matches_condition(&app, 1, 0) && !matches_condition(&app, 2, 0));

    run(&mut app, &ctx, "set_cells", json!({"edits": [
        {"cell": "D2", "formula": "=DATE(2026,12,1)"}, {"cell": "D3", "formula": "=DATE(2027,2,1)"},
        {"cell": "F1", "value": 150}]}))
    .expect("dates");
    run(&mut app, &ctx, "set_conditional_format", json!({"range": "D2:D3",
        "operation": "cell_is", "operator": "greater_than", "formula1": "2026-12-31", "fill_hex": "#FFCCCC"}))
    .expect("date rule");
    assert!(!matches_condition(&app, 1, 3) && matches_condition(&app, 2, 3));

    run(&mut app, &ctx, "set_conditional_format", json!({"range": "B2:B5",
        "operation": "cell_is", "operator": "less_than", "formula1": "$F$1", "fill_hex": "#FFCCCC"}))
    .expect("reference rule");
    assert!(!matches_condition(&app, 1, 1) && matches_condition(&app, 2, 1));
}

#[test]
fn defined_names_must_refer_to_something_that_exists() {
    let _env = TestEnv::new("ai-defined-names");
    let ctx = egui::Context::default();
    let mut app = with_table(&ctx);
    let define = |app: &mut SheetApp, name: &str, formula: &str| {
        patch(app, &ctx, json!({"op": "defined_names",
            "ops": [{"action": "define", "name": name, "formula": formula}]}))
    };
    let sheet = app.wb.sheet(0).name.clone();
    for bad in [
        format!("={sheet}!A1:"),
        "=没有这张表!$A$1".to_owned(),
        "=NoSuchTable[金额]".to_owned(),
        "=NoSuchName+1".to_owned(),
    ] {
        assert!(define(&mut app, "TestNm", &bad).is_err(), "{bad} was accepted");
        assert!(app.wb.defined_names().iter().all(|d| d.0 != "TestNm"), "{bad} was stored");
    }
    for (name, good) in [
        ("Range_ok", format!("={sheet}!$B$2:$B$5")),
        ("Table_ok", "=Table1[金额]".to_owned()),
        ("Uses_name", "=SUM(Range_ok)*2".to_owned()),
        ("Lambda_ok", "=LAMBDA(x,x+1)".to_owned()),
        ("Constant_ok", "=0.13".to_owned()),
    ] {
        define(&mut app, name, &good).unwrap_or_else(|e| panic!("{good}: {e}"));
    }
}

#[test]
fn a_pivot_on_a_new_sheet_leaves_the_open_sheet_alone() {
    let _env = TestEnv::new("ai-pivot-view");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    app.add_sheet();
    app.add_sheet();
    let source = app.wb.sheet(0).name.clone();
    app.load_sheet_view(2);
    let open = app.wb.sheet(2).identity;
    run(&mut app, &ctx, "manage_pivot", json!({"sheet": source, "range": "A1:B5",
        "operation": "create", "row_columns": [1],
        "values": [{"col": 2, "agg": "sum", "name": "合计"}], "new_sheet": true}))
    .expect("pivot");
    let shown = app.wb.sheet(app.sheet_idx).identity;
    let pivot = app.wb.sheet(app.wb.pivots[0].target_sheet).identity;
    assert!(shown == open || shown == pivot, "view moved to an unrelated sheet");
}

#[test]
fn freezing_past_the_limit_is_refused() {
    let _env = TestEnv::new("ai-freeze-limit");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    for bad in ["A202", "AZ1"] {
        assert!(patch(&mut app, &ctx, json!({"op": "layout", "freeze": bad})).is_err(), "{bad}");
        assert!(app.wb.sheet(0).freeze.is_none());
    }
    patch(&mut app, &ctx, json!({"op": "layout", "freeze": "B2"})).expect("freeze");
    assert_eq!(app.wb.sheet(0).freeze, Some((1, 1)));
}

#[test]
fn clear_all_covers_validations_and_everything_past_the_used_cells() {
    let _env = TestEnv::new("ai-clear-all");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    run(&mut app, &ctx, "set_validation",
        json!({"range": "B2:C9", "kind": "whole", "operator": "greater_than", "formula1": "0"}))
    .expect("validation");
    let rules = app.wb.sheet(0).dv.clone();
    run(&mut app, &ctx, "data_operation", json!({"op": "clear_formats", "range": "B2:B9"}))
        .expect("clear formats");
    assert_eq!(app.wb.sheet(0).dv, rules, "clearing formats keeps validations");
    let (preview, _) =
        run(&mut app, &ctx, "data_operation", json!({"op": "clear_all", "range": "B2:B9"}))
            .expect("clear all");
    assert!(preview.notes.iter().any(|n| n.contains("数据验证")), "{:?}", preview.notes);
    let index = sheetcore::dv::DvIndex::new(&app.wb.sheet(0).dv);
    assert!(index.find(&app.wb.sheet(0).dv, 1, 1).is_none());
    assert!(index.find(&app.wb.sheet(0).dv, 1, 2).is_some(), "column C was not cleared");
    app.do_undo(false);
    assert_eq!(app.wb.sheet(0).dv, rules);

    // Past the last used cell, where only a note is left.
    let far = CellRef::new(299_999, 0);
    app.wb.sheet_mut(0).notes.insert(far, sheetcore::notes::Note {
        r: far.row, c: far.col, author: "我".into(), text: "远处".into() });
    run(&mut app, &ctx, "data_operation", json!({"op": "clear_all", "range": "A1:A300000"}))
        .expect("clear a long column");
    assert!(app.wb.sheet(0).notes.is_empty(), "the preview counted this note");
}

#[test]
fn row_heights_fit_the_column_widths_set_in_the_same_step() {
    let _env = TestEnv::new("ai-autofit-order");
    let ctx = egui::Context::default();
    let long = "这是一段需要自动换行的说明文字".repeat(6);
    let prepare = || {
        let mut app = attach_direct_ai_app(&ctx);
        run(&mut app, &ctx, "set_cells",
            json!({"edits": [{"cell": "A1", "value": long, "wrap": true}]}))
        .expect("text");
        app
    };
    let mut together = prepare();
    patch(&mut together, &ctx,
        json!({"op": "layout", "col_widths": [[0, 400.0]], "autofit_rows": [0]}))
    .expect("one step");
    let mut apart = prepare();
    let narrow = {
        patch(&mut apart, &ctx, json!({"op": "layout", "autofit_rows": [0]})).expect("narrow");
        apart.wb.sheet(0).rows.size(0)
    };
    patch(&mut apart, &ctx, json!({"op": "layout", "col_widths": [[0, 400.0]]})).expect("width");
    patch(&mut apart, &ctx, json!({"op": "layout", "autofit_rows": [0]})).expect("height");
    let wide = apart.wb.sheet(0).rows.size(0);
    assert!(wide < narrow, "the text must need fewer lines: {wide} vs {narrow}");
    assert_eq!(together.wb.sheet(0).rows.size(0), wide);
}

#[test]
fn a_print_scale_turns_off_fit_to_page() {
    let _env = TestEnv::new("ai-print-scale");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    let mut page = |setup: JsonValue| {
        patch(&mut app, &ctx, json!({"op": "layout", "page_setup": setup})).expect("page setup");
        let page = &app.wb.sheet(0).page;
        (page.fit_to_page, page.scale)
    };
    assert!(page(json!({"fit_width": 1})).0);
    assert_eq!(page(json!({"scale": 80})), (false, 80));
    assert_eq!(page(json!({"scale": 90, "fit_to_page": true})), (true, 90));
}

#[test]
fn a_shape_stays_put_when_its_own_anchor_is_written_back() {
    let _env = TestEnv::new("ai-shape-anchor");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    patch(&mut app, &ctx, json!({"op": "shape",
        "spec": {"op": "create", "kind": "rect", "anchor": "E2:G4"}}))
    .expect("shape");
    let read = |app: &mut SheetApp| {
        let found = run_host_read_for_test(app, &ctx, "inspect_sheet_objects",
            json!({"kinds": ["shapes"]}))
        .expect("read shapes");
        found["shapes"][0].clone()
    };
    let shape = read(&mut app);
    assert_eq!(shape["anchor"], "E2:G4", "{shape}");
    // Ends partway into a cell, as a dragged shape does.
    app.wb.sheet_mut(0).textboxes.as_mut_slice()[0].to = (6, 1234, 3, 5678);
    let placed = |app: &SheetApp| (app.wb.sheet(0).textboxes[0].from, app.wb.sheet(0).textboxes[0].to);
    let before = placed(&app);
    let shape = read(&mut app);
    patch(&mut app, &ctx, json!({"op": "shape", "spec": {"op": "update", "id": shape["id"],
        "anchor": shape["anchor"], "text": "新文字"}}))
    .expect("update text");
    assert_eq!(placed(&app), before);
    assert_eq!(app.wb.sheet(0).textboxes[0].text, "新文字");
    patch(&mut app, &ctx, json!({"op": "shape", "spec": {"op": "update", "id": shape["id"],
        "anchor": "C3:D6"}}))
    .expect("move");
    assert_ne!(placed(&app), before);
}

#[test]
fn a_style_read_from_one_cell_can_be_written_to_another() {
    let _env = TestEnv::new("ai-style-roundtrip");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    run(&mut app, &ctx, "style_range", json!({"range": "A2", "font_hex": "#1F4E78", "bold": true,
        "fill_hex": "#FFF2CC", "border_left": {"style": "double", "color_hex": "#FF0000"},
        "border_bottom": "thin"}))
    .expect("style");
    let read = run_host_read_for_test(&mut app, &ctx, "inspect_sheet",
        json!({"range": "A2:A2", "include_styles": true}))
    .expect("read");
    let style = read["cells"][0]["style"].clone();
    assert!(style["borders"].is_object(), "{read}");
    run(&mut app, &ctx, "set_cells", json!({"edits": [{"cell": "C2", "style": style}]}))
        .expect("write the style back");
    let sh = app.wb.sheet(0);
    assert_eq!(app.wb.styles.get(sh.style_of(1, 2)), app.wb.styles.get(sh.style_of(1, 0)));
}

#[test]
fn blank_style_fields_change_nothing_and_half_given_borders_are_refused() {
    let _env = TestEnv::new("ai-style-fields");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    let format = |app: &SheetApp| app.wb.styles.get(app.wb.sheet(0).style_of(1, 1)).format.clone();
    run(&mut app, &ctx, "style_range", json!({"range": "B2", "format": "0.00"})).expect("format");
    run(&mut app, &ctx, "style_range", json!({"range": "B2", "format": "", "bold": true}))
        .expect("blank format");
    assert_eq!(format(&app), "0.00");
    run(&mut app, &ctx, "style_range", json!({"range": "B2", "format": "General"})).expect("general");
    assert_eq!(format(&app), "");
    for bad in [
        json!({"range": "B2", "bold": false, "border_style": "thick"}),
        json!({"range": "B2", "borders": {"middle": "thin"}}),
    ] {
        assert!(run(&mut app, &ctx, "style_range", bad.clone()).is_err(), "{bad} was accepted");
    }
    assert!(app.wb.styles.get(app.wb.sheet(0).style_of(1, 1)).bold);
}

#[test]
fn a_validation_preview_says_when_bad_input_is_let_through() {
    let _env = TestEnv::new("ai-validation-preview");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    let mut after = |extra: JsonValue| {
        let mut args = json!({"range": "B2:B5", "kind": "whole", "operator": "greater_than", "formula1": "0"});
        args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let (preview, _) = run(&mut app, &ctx, "set_validation", args).expect("validation");
        format!("{} {:?}", preview.summary, preview.sheet_previews)
    };
    assert!(after(json!({"show_error": false})).contains("不拦截错误输入"));
    assert!(after(json!({"error_style": "warning"})).contains("仅提示"));
}

#[test]
fn a_new_chart_source_keeps_trendlines_and_series_colors() {
    let _env = TestEnv::new("ai-chart-source");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    run(&mut app, &ctx, "manage_chart", json!({"range": "A1:B4", "operation": "create",
        "kind": "line", "title": "金额"}))
    .expect("chart");
    let chart = &mut app.wb.sheet_mut(0).charts.as_mut_slice()[0];
    chart.series[0].color = Some([1, 2, 3]);
    chart.series[0].trendlines.push(sheetcore::charts::Trendline::default());
    let sheet = app.wb.sheet(0).name.clone();
    run(&mut app, &ctx, "manage_chart", json!({"range": "A1:B4", "operation": "update",
        "target": "金额", "source_range": format!("{sheet}!A1:B5")}))
    .expect("new source");
    let series = &app.wb.sheet(0).charts[0].series[0];
    assert_eq!(series.vals.len(), 4);
    assert_eq!(series.trendlines.len(), 1);
    assert_eq!(series.color, Some([1, 2, 3]));
}

#[test]
fn a_locked_workbook_refuses_tab_changes_before_asking() {
    let _env = TestEnv::new("ai-locked-tabs");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    app.add_sheet();
    app.wb.protection = Some(sheetcore::protection::WorkbookProtection {
        lock_structure: true,
        ..Default::default()
    });
    let name = app.wb.sheet(1).name.clone();
    for args in [
        json!({"action": "create", "name": "新表"}),
        json!({"action": "delete", "name": name}),
        json!({"action": "hide", "name": name}),
        json!({"action": "move", "name": name, "to_index": 0}),
        json!({"action": "rename", "name": name, "new_name": "改名"}),
    ] {
        let parsed = crate::ai_runtime::tools::parse_patch_for_test("manage_sheet", &args).unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        app.handle_host_preview_patch(parsed, CancelToken::new(), tx, &ctx);
        let refusal = rx.try_recv().unwrap().expect_err("preview must refuse");
        assert!(refusal.contains("受保护"), "{args}: {refusal}");
    }
    run(&mut app, &ctx, "manage_sheet", json!({"action": "switch", "name": name})).expect("switch");
}

#[test]
fn a_mixed_batch_registers_the_workbooks_its_formulas_use() {
    let env = TestEnv::new("ai-external-books");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    app.wb.path = Some(env.path("main.xlsx"));
    run(&mut app, &ctx, "set_cells", json!({"edits": [
        {"cell": "D1", "rich_runs": [{"text": "外部", "bold": true}, {"text": "合计"}]},
        {"cell": "D2", "formula": "='[预算.xlsx]Sheet1'!$A$1"}]}))
    .expect("mixed batch");
    assert_eq!(app.wb.links.len(), 1, "{:?}", app.wb.sheet(0).get(1, 3).map(|c| c.formula.clone()));
    assert!(app.wb.sheet(0).rich.contains_key(&(0, 3)));
}

#[test]
fn a_requested_table_name_is_not_dropped_silently() {
    let _env = TestEnv::new("ai-table-name");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    let (preview, _) = patch(&mut app, &ctx,
        json!({"op": "table", "range": "A1:B5", "action": "create", "table_name": "预算表"}))
    .expect("table");
    assert!(preview.summary.contains("未采用「预算表」"), "{}", preview.summary);
}

#[test]
fn arguments_beside_a_spec_count_and_must_not_contradict_it() {
    let _env = TestEnv::new("ai-spec-arguments");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    let conflict = json!({"op": "table", "range": "A1:B5", "spec": {"action": "create", "range": "A1:B3"}});
    assert!(patch(&mut app, &ctx, conflict).is_err());
    assert!(app.wb.sheet(0).tables.is_empty());
    patch(&mut app, &ctx, json!({"op": "table", "action": "create", "spec": {"range": "A1:B5"}}))
        .expect("the action may stand outside the spec");
    assert_eq!(app.wb.sheet(0).tables[0].range, (0, 0, 4, 1));
    // Without an action nothing may be guessed, least of all one that removes something.
    for op in [json!({"op": "manage_images", "spec": {"index": 0}}), json!({"op": "sheet_protection", "spec": {}})] {
        if op["op"] == "sheet_protection" {
            app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
        }
        let refusal = patch(&mut app, &ctx, op.clone()).expect_err("no action");
        assert!(refusal.contains("action"), "{op}: {refusal}");
    }
    assert!(app.wb.sheet(0).protection.is_some());
}

#[test]
fn unnamed_writes_stay_on_the_turns_sheet_while_the_user_looks_elsewhere() {
    let _env = TestEnv::new("ai-turn-sheet");
    let ctx = egui::Context::default();
    for step in [
        json!({"action": "move", "name": "三", "to_index": 0}),
        json!({"action": "hide", "name": "三"}),
        json!({"action": "delete", "name": "三"}),
    ] {
        let mut app = seeded(&ctx);
        app.add_sheet();
        app.add_sheet();
        for (si, name) in ["一", "二", "三"].into_iter().enumerate() {
            app.wb.sheet_mut(si).name = name.into();
        }
        app.load_sheet_view(0);
        app.ai.runtime_turn_view = Some(app.ai_view_now());
        app.load_sheet_view(1);
        run(&mut app, &ctx, "manage_sheet", step.clone()).expect("tab change");
        run(&mut app, &ctx, "set_cells", json!({"edits": [{"cell": "D9", "value": 7}]})).expect("write");
        let written: Vec<_> = app.wb.sheets.iter()
            .filter(|s| s.value(8, 3) == Value::Number(7.)).map(|s| s.name.clone()).collect();
        assert_eq!(written, ["一"], "{step}");
    }
    // The turn's own sheet is gone: the open one takes over.
    let mut app = seeded(&ctx);
    app.add_sheet();
    app.wb.sheet_mut(1).name = "二".into();
    app.load_sheet_view(0);
    app.ai.runtime_turn_view = Some(app.ai_view_now());
    let first = app.wb.sheet(0).name.clone();
    run(&mut app, &ctx, "manage_sheet", json!({"action": "hide", "name": first})).expect("hide");
    run(&mut app, &ctx, "set_cells", json!({"edits": [{"cell": "D9", "value": 7}]})).expect("write");
    assert_eq!(app.wb.sheet(1).value(8, 3), Value::Number(7.));
}

#[test]
fn a_table_preview_counts_headers_and_totals_it_replaces() {
    let _env = TestEnv::new("ai-table-effects");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    app.wb.sheet_mut(0).set(0, 1, text("部门"));
    let (create, _) = patch(&mut app, &ctx, json!({"op": "table", "range": "A1:B5", "action": "create"}))
        .expect("table");
    assert_eq!(create.overwritten_non_blank_cells, 1, "the repeated header is renamed");
    assert!(create.risk >= RiskLevel::BulkOrStructural);
    let name = app.wb.sheet(0).tables[0].name.clone();
    let totals = |on: bool| json!({"op": "table", "range": "J20:K21",
        "spec": {"action": "update", "table_name": name, "totals_row": on}});
    patch(&mut app, &ctx, totals(true)).expect("totals");
    let row = app.wb.sheet(0).tables[0].range.2;
    // The label and formulas the table wrote itself are no loss.
    let own = {
        let parsed = json!({"summary": "测试", "ops": [totals(false)]});
        preview(&mut app, &ctx, "apply_workbook_patch", parsed).expect("preview")
    };
    assert_eq!(own.overwritten_non_blank_cells, 0, "{:?}", own.sheet_previews);
    app.wb.sheet_mut(0).set(row, 1, text("手写备注"));
    let (off, _) = patch(&mut app, &ctx, totals(false)).expect("totals off");
    assert_eq!(off.overwritten_non_blank_cells, 1);
    assert_eq!(off.sheet_previews[0].rects[0].0, 0, "the card points at the table, not at the given range");
}

#[test]
fn joined_cells_say_what_becomes_text_and_refuse_to_lose_values() {
    let _env = TestEnv::new("ai-merge-contents");
    let ctx = egui::Context::default();
    let merge = json!({"op": "merge_contents", "range": "A2:B2", "separator": "-"});
    let mut app = seeded(&ctx);
    let (done, _) = run(&mut app, &ctx, "data_operation", merge.clone()).expect("merge");
    assert!(format!("{} {:?}", done.summary, done.sheet_previews).contains("转为固定文本"), "{done:?}");
    assert_eq!(app.wb.display_cell(0, 1, 0), "财务-300");
    // A value its format hides would vanish without a trace.
    let mut app = seeded(&ctx);
    run(&mut app, &ctx, "style_range", json!({"range": "B2", "format": ";;;"})).expect("format");
    assert!(run(&mut app, &ctx, "data_operation", merge.clone()).is_err());
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(300.));
    // Part of an array formula.
    let mut app = seeded(&ctx);
    app.wb.sheet_mut(0).arrays.push((CellRef::new(1, 1), (1, 1, 2, 1)));
    assert!(run(&mut app, &ctx, "data_operation", merge).is_err());
}

#[test]
fn splitting_and_filling_follow_the_ribbon_rules() {
    let _env = TestEnv::new("ai-split-fill");
    let ctx = egui::Context::default();
    let split = json!({"op": "text_to_columns", "range": "D1:D2", "delimiter": "-"});
    let parts = |app: &mut SheetApp| {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 3, text("甲-1"));
        sh.set(1, 3, text("乙-2"));
    };
    let mut app = attach_direct_ai_app(&ctx);
    parts(&mut app);
    app.wb.sheet_mut(0).set(0, 4, text("占用"));
    let (shown, _) = run(&mut app, &ctx, "data_operation", split.clone()).expect("split");
    assert!(shown.overwritten_non_blank_cells >= 1, "{shown:?}");
    let mut app = attach_direct_ai_app(&ctx);
    parts(&mut app);
    app.wb.sheet_mut(0).hidden_rows.insert(1);
    assert!(run(&mut app, &ctx, "data_operation", split).is_err(), "filtered rows were split");

    let mut app = attach_direct_ai_app(&ctx);
    run(&mut app, &ctx, "set_cells", json!({"edits": [{"cell": "A1", "value": 0.5, "format": "0.0%"},
        {"cell": "A3", "value": 2}]}))
    .expect("seed");
    run(&mut app, &ctx, "data_operation", json!({"op": "fill_blanks", "range": "A1:A3", "mode": "down"}))
        .expect("fill");
    assert_eq!(app.wb.display_cell(0, 1, 0), app.wb.display_cell(0, 0, 0), "the format comes along");
    let relative = json!({"op": "fill_blanks", "range": "A1:B3", "mode": "value", "value": "=C1*2"});
    assert!(run(&mut app, &ctx, "data_operation", relative).is_err());
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
}

#[test]
fn links_write_their_text_into_the_named_cell() {
    let _env = TestEnv::new("ai-link-text");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    let set = |cell: &str, extra: JsonValue| {
        let mut op = json!({"action": "set", "cell": cell, "target": "https://example.com/a"});
        op.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        json!({"op": "hyperlinks", "ops": [op]})
    };
    patch(&mut app, &ctx, set("D1", json!({}))).expect("link on an empty cell");
    assert_eq!(app.wb.display_cell(0, 0, 3), "https://example.com/a");
    patch(&mut app, &ctx, set("D2", json!({"text": "查看"}))).expect("link with text");
    assert_eq!(app.wb.display_cell(0, 1, 3), "查看");
}

#[test]
fn rules_refuse_formulas_and_format_keys_they_cannot_use() {
    let _env = TestEnv::new("ai-rule-inputs");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    for (tool, args) in [
        ("set_conditional_format", json!({"range": "B2:B5", "operation": "formula", "formula": "=没有的表!B2>1", "fill_hex": "#FFFF00"})),
        ("set_conditional_format", json!({"range": "B2:B5", "operation": "duplicate", "dxf": {"background": "#FFFF00"}})),
        ("set_validation", json!({"range": "B2:B5", "kind": "custom", "formula1": "=没有的表!B2>1"})),
        ("set_validation", json!({"range": "B2:B5", "kind": "list", "formula1": "=没有的表!A1:A3"})),
    ] {
        assert!(run(&mut app, &ctx, tool, args.clone()).is_err(), "{args} was accepted");
    }
    assert!(app.wb.sheet(0).cf.blocks.is_empty() && app.wb.sheet(0).dv.is_empty());
    for args in [
        json!({"range": "B2:B5", "kind": "whole", "operator": "between", "formula1": "1", "formula2": "10"}),
        json!({"range": "C2:C5", "kind": "date", "operator": "greater_than", "formula1": "2026-01-05"}),
        json!({"range": "D2:D5", "kind": "list", "items": ["甲", "乙"]}),
        json!({"range": "E2:E5", "kind": "list", "formula1": "=$A$2:$A$5"}),
    ] {
        run(&mut app, &ctx, "set_validation", args.clone()).unwrap_or_else(|e| panic!("{args}: {e}"));
    }
    run(&mut app, &ctx, "set_conditional_format", json!({"range": "B2:B5", "operation": "duplicate",
        "dxf": {"fill_hex": "#FFFF00", "num_fmt": "0.00", "bold": true}}))
    .expect("supported keys");
}

#[test]
fn a_linked_dropdown_preview_shows_where_it_goes_and_what_it_replaces() {
    let _env = TestEnv::new("ai-cascade-preview");
    let ctx = egui::Context::default();
    let mut app = attach_direct_ai_app(&ctx);
    for (r, (a, b)) in (0..).zip([("省", "市"), ("广东", "广州"), ("江苏", "南京")]) {
        app.wb.sheet_mut(0).set(r, 0, text(a));
        app.wb.sheet_mut(0).set(r, 1, text(b));
    }
    run(&mut app, &ctx, "set_validation", json!({"range": "E2:E10", "kind": "list", "items": ["旧"]}))
        .expect("existing rule");
    let shown = preview(&mut app, &ctx, "set_validation", json!({"range": "A1:B3", "kind": "cascade",
        "target_ranges": ["E2:E10", "F2:F10"]}))
    .expect("preview");
    let card = &shown.sheet_previews[0];
    assert!(card.rects.contains(&(1, 4, 9, 4)) && !card.rects.contains(&(0, 0, 2, 1)), "{card:?}");
    assert!(format!("{card:?}").contains("1 条验证"), "{card:?}");
}

#[test]
fn updating_pivot_fields_keeps_filters_and_formats_of_those_that_stay() {
    let _env = TestEnv::new("ai-pivot-update");
    let ctx = egui::Context::default();
    let mut app = with_pivot(&ctx);
    // The count goes away, so the amount moves from index 1 to 0 and the rank follows it.
    update_pivot(&mut app, &ctx, json!({"row_columns": [1], "values": [{"column": 2, "aggregation": "sum"}],
        "filter_columns": [3]}))
    .expect("update");
    let model = &app.wb.pivots[0];
    assert_eq!(model.options.row_ext[0].top_n.as_ref().map(|t| t.value_idx), Some(0));
    assert_eq!(model.spec.values[0].label.as_deref(), Some("合计金额"));
    assert_eq!(model.options.val_ext[0].num_format.as_deref(), Some("0.00"));
    assert_eq!(model.spec.filters[0].keep.len(), 1);
    // Moving the field to the columns keeps its rank too. Dropping the filter is announced.
    let shown = update_pivot(&mut app, &ctx, json!({"row_columns": [], "col_columns": [1], "filter_columns": []}))
        .expect("move");
    assert!(app.wb.pivots[0].options.col_ext[0].top_n.is_some());
    assert!(format!("{} {:?}", shown.summary, shown.sheet_previews).contains("移除筛选 「月份」"), "{shown:?}");
}

#[test]
fn pivot_members_are_named_as_the_report_lists_them() {
    let _env = TestEnv::new("ai-pivot-members");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    run(&mut app, &ctx, "set_cells", json!({"edits": [{"cell": "C1", "value": "日期"},
        {"cell": "C2", "value": 46027, "format": "yyyy-mm-dd"}, {"cell": "C3", "value": 46027, "format": "yyyy-mm-dd"},
        {"cell": "C4", "value": 46054, "format": "yyyy-mm-dd"}, {"cell": "C5", "value": 46054, "format": "yyyy-mm-dd"}]}))
    .expect("dates");
    let create = |keep: &str| json!({"range": "A1:C5", "operation": "create", "row_columns": [1],
        "values": [{"column": 2}], "filter_columns": [{"column": 3, "keep": [keep]}], "new_sheet": true});
    assert!(run(&mut app, &ctx, "manage_pivot", create("2030-01-01")).is_err(), "an empty report");
    run(&mut app, &ctx, "manage_pivot", create("2026-01-05")).expect("pivot");
    let sheet = app.wb.sheet(app.wb.pivots[0].target_sheet).name.clone();
    let listed = run_host_read_for_test(&mut app, &ctx, "inspect_sheet_objects",
        json!({"sheet": sheet, "kinds": ["pivots"]})).expect("list");
    assert!(listed.to_string().contains("\"selected\":[\"2026/1/5\"]"), "{listed}");
    let before = app.wb.pivots[0].spec.filters.clone();
    // What the list shows selects the same members again.
    update_pivot(&mut app, &ctx, json!({"filter_columns": [{"column": 3, "keep": ["2026/1/5"]}], "name": "一月"}))
        .expect("write back");
    assert!(app.wb.pivots[0].spec.filters == before);
    let total = app.wb.pivots[0].rect;
    assert_eq!(app.wb.display_cell(app.wb.pivots[0].target_sheet, total.2, total.3), "400");
}

#[test]
fn pivots_refuse_repeated_fields_and_missing_sort_values() {
    let _env = TestEnv::new("ai-pivot-fields");
    let ctx = egui::Context::default();
    let mut app = with_pivot(&ctx);
    let before = app.wb.pivots[0].spec.clone();
    for fields in [
        json!({"row_columns": [1, 1]}),
        json!({"col_columns": [1]}),
        json!({"row_columns": [1, 3]}),
        json!({"row_columns": [{"column": 1, "sort": "value_desc", "sort_value_index": 5}]}),
    ] {
        assert!(update_pivot(&mut app, &ctx, fields.clone()).is_err(), "{fields} was accepted");
    }
    assert!(app.wb.pivots[0].spec == before);
    let sheet = app.wb.sheet(app.wb.pivots[0].target_sheet).name.clone();
    let at = pivot_cell(&app);
    let refusal = run(&mut app, &ctx, "manage_pivot", json!({"sheet": sheet, "range": at,
        "operation": "add_slicer", "column": 1, "timeline": true}))
    .expect_err("departments are not dates");
    assert!(refusal.contains("日期"), "{refusal}");
}

#[test]
fn chart_updates_follow_the_panel_and_say_what_changes() {
    use sheetcore::charts::ChartKind;
    let _env = TestEnv::new("ai-chart-update");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    app.wb.sheet_mut(0).set(0, 2, text("占比"));
    for r in 1..5 {
        app.wb.sheet_mut(0).set(r, 2, number(0.1 * f64::from(r)));
    }
    run(&mut app, &ctx, "manage_chart", json!({"range": "A1:C5", "operation": "create", "kind": "column",
        "title": "图"}))
    .expect("chart");
    let update = |app: &mut SheetApp, fields: JsonValue| {
        let mut args = json!({"range": "A1:C5", "operation": "update", "target": "图"});
        args.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        run(app, &ctx, "manage_chart", args).map(|(p, _)| format!("{} {:?}", p.summary, p.sheet_previews))
    };
    for bad in [
        json!({"y_axis": {"log_base": 1.5}}),
        json!({"y_axis": {"log_base": 2000}}),
        json!({"trendline": {"kind": "moving_average", "period": 60}}),
        json!({"kind": "pie", "trendline": {"kind": "linear"}}),
        json!({"kind": "waterfall", "ref_lines": [{"value": 250}]}),
    ] {
        assert!(update(&mut app, bad.clone()).is_err(), "{bad} was accepted");
    }
    let shown = update(&mut app, json!({"y_axis": {"log_base": 10}, "trendline": {"kind": "linear"},
        "ref_lines": [{"value": 250, "label": "目标线", "color_hex": "#CC0000"}]}))
    .expect("axis");
    for part in ["纵轴", "趋势线", "参考线"] {
        assert!(shown.contains(part), "{part} missing in {shown}");
    }
    update(&mut app, json!({"kind": "combo"})).expect("combo");
    let chart = app.wb.sheet(0).charts[0].clone();
    assert!(chart.series.iter().any(|s| s.kind == Some(ChartKind::Line) && s.secondary), "one plain series type");
    update(&mut app, json!({"kind": "doughnut"})).expect("doughnut");
    let chart = &app.wb.sheet(0).charts[0];
    assert!(chart.analytics.show_center_kpi && chart.series.iter().all(|s| s.kind.is_none()));
    assert!(sheetcore::chart_engine::chart_has_visible_data_labels(chart));
}

#[test]
fn blank_text_fields_leave_every_style_setting_alone() {
    let _env = TestEnv::new("ai-style-blanks");
    let ctx = egui::Context::default();
    let mut app = seeded(&ctx);
    run(&mut app, &ctx, "style_range", json!({"range": "B2", "font": "黑体", "font_hex": "#123456",
        "halign": "center", "border_left": "thin"}))
    .expect("style");
    let style = |app: &SheetApp| app.wb.styles.get(app.wb.sheet(0).style_of(1, 1)).clone();
    let before = style(&app);
    run(&mut app, &ctx, "style_range", json!({"range": "B2", "bold": true, "font": "", "font_hex": "",
        "halign": "", "valign": "", "borders": "", "border_style": "", "border_left": "", "fill_pattern": "",
        "diagonal": ""}))
    .expect("blank fields");
    assert_eq!(style(&app), sheetcore::style::CellStyle { bold: true, ..before });
    run(&mut app, &ctx, "style_range", json!({"range": "B2", "font": "default", "font_hex": "auto"}))
        .expect("resets");
    assert!(style(&app).font.is_empty() && style(&app).color != [0x12, 0x34, 0x56], "{:?}", style(&app));
}

#[test]
fn object_lists_describe_pivot_filters_and_skip_slow_pictures() {
    let _env = TestEnv::new("ai-object-lists");
    let ctx = egui::Context::default();
    let mut app = with_pivot(&ctx);
    let source = app.wb.sheet(0).name.clone();
    let target = app.wb.sheet(app.wb.pivots[0].target_sheet).name.clone();
    let list = |app: &mut SheetApp, sheet: &str, kind: &str| {
        run_host_read_for_test(app, &ctx, "inspect_sheet_objects", json!({"sheet": sheet, "kinds": [kind]}))
            .expect("list")
    };
    let pivots = list(&mut app, &target, "pivots").to_string();
    for part in ["\"has_active_filter\":true", "\"selected\":[\"一月\"]", "\"rank\"", "\"value_index\":1"] {
        assert!(pivots.contains(part), "{part} missing in {pivots}");
    }
    run(&mut app, &ctx, "set_cells", json!({"sheet": source, "edits": [
        {"cell": "F1", "formula": "=IMAGE(\"https://example.com/\"&A1)"}]}))
    .expect("picture");
    let images = list(&mut app, &source, "images").to_string();
    assert!(images.contains("\"unresolved\":true"), "{images}");
    // With a range, the sheet's extent is not read, so a teammate's edit elsewhere cannot
    // invalidate what the answer was based on.
    for (args, whole) in [(json!({"sheet": source, "range": "A1:B2"}), false), (json!({"sheet": source}), true)] {
        let read = run_host_read_for_test(&mut app, &ctx, "inspect_sheet", args).expect("read");
        assert_eq!(!read["used_bounds"].is_null(), whole, "{read}");
    }
}

#[test]
fn a_sort_reads_the_header_like_the_sort_dialog() {
    let _env = TestEnv::new("ai-sort-header");
    let ctx = egui::Context::default();
    let mut app = attach_direct_ai_app(&ctx);
    // Text in every row: only the table says that the first one is a header.
    for (r, (a, b)) in (0..).zip([("丁", "x"), ("丙", "z"), ("乙", "y"), ("甲", "w")]) {
        app.wb.sheet_mut(0).set(r, 0, text(a));
        app.wb.sheet_mut(0).set(r, 1, text(b));
    }
    patch(&mut app, &ctx, json!({"op": "table", "range": "A1:B4", "action": "create"})).expect("table");
    run(&mut app, &ctx, "data_operation", json!({"op": "multi_sort", "range": "A1:B4",
        "sort_keys": [{"col": "B", "asc": true}]}))
    .expect("sort");
    assert_eq!(column(&app.wb, 1, 4), ["x", "w", "y", "z"]);
}

#[test]
fn a_waiting_room_edit_refuses_new_ones_before_asking() {
    let env = TestEnv::new("ai-room-waiting");
    let ctx = egui::Context::default();
    let (_host, mut guest) = sort_apps_with_baseline(&env, |wb| {
        wb.sheet_mut(0).set(0, 0, text("甲-1"));
        wb.sheet_mut(0).set(0, 1, text("乙"));
    });
    attach_ai(&mut guest);
    run(&mut guest, &ctx, "data_operation", json!({"op": "merge_cells", "range": "D1:E1"})).expect("first edit");
    assert!(!guest.doc.collab.shift_intro.conditional_queue.is_empty(), "nothing is waiting");
    for args in [
        json!({"op": "merge_contents", "range": "A1:B1"}),
        json!({"op": "text_to_columns", "range": "A1:A1", "delimiter": "-"}),
    ] {
        let refusal = preview(&mut guest, &ctx, "data_operation", args.clone()).expect_err("must wait");
        assert!(refusal.contains("确认"), "{args}: {refusal}");
    }
}
