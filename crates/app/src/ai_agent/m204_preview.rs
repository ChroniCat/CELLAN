#![cfg(test)] // TEST-ONLY, loaded by its existing test parent.
use crate::test_env::FixtureSheets as _;
// Child of ai_agent::turn, next to its tests module. No model or service.
// RuntimeToolHarness posts ordinary workbook commands to the UI host and waits for its response.
use super::*;
use crate::test_env::TestEnv;

fn fixture(ctx: &egui::Context, mode: AiExecutionMode) -> Box<SheetApp> {
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.app.autosave = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.backup_enabled = false;
    a.doc.collab.auto_share = false;
    a.ai.cfg.execution_mode = mode;
    a
}

fn run(
    a: &mut SheetApp,
    ctx: &egui::Context,
    tool: &str,
    args: JsonValue,
    allow: bool,
) -> (bool, Vec<PatchPreview>) {
    let h = tests::RuntimeToolHarness::attach(a, ctx);
    let mut inflight = h.spawn_tool(a, "m204", tool, args);
    let mut previews = Vec::new();
    let start = std::time::Instant::now();
    loop {
        if let Some(reply) = inflight.pump_once(a, ctx) {
            return (reply.ok, previews);
        }
        if let Some(request) = &a.ai.pending_approval {
            previews.push(
                request
                    .preview
                    .clone()
                    .expect("approval must carry actual workbook diff"),
            );
            let reply = if allow {
                ApprovalDecision::Approve
            } else {
                ApprovalDecision::Deny {
                    reason: "cancel in regression".into(),
                }
            };
            inflight.resolve_approval(a, reply);
        }
        assert!(start.elapsed().as_secs() < 20, "stalled {tool}");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

// #867. The order moved to A2 before the second operation was evaluated.
#[test]
fn preview_uses_the_order_that_moved_to_a2_before_set_cells() {
    let env = TestEnv::new("m204-preview");
    env.sc("SC_AUTO_SHARE", "0");
    for approve in [false, true] {
        let ctx = egui::Context::default();
        let mut a = fixture(&ctx, AiExecutionMode::Confirm);
        a.wb.fixture_sheet_mut(0)
            .set(0, 0, sheetcore::wps_data::text_cell("Order-105"));
        let before = (a.doc_gen, a.wb.dirty, a.undo.depth());
        let (ok, previews) = run(
            &mut a,
            &ctx,
            "apply_workbook_patch",
            json!({"ops":[
                {"op":"edit_structure","range":"A1","operation":"insert_rows"},
                {"op":"set_cells","edits":[{"cell":"A2","value":55}]}
            ]}),
            approve,
        );
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].overwritten_non_blank_cells, 1);
        let diffs = &previews[0].sheet_previews;
        assert!(
            diffs.iter().flat_map(|p| &p.cells).any(|c| {
                c.row == 1 && c.col == 0 && c.before.contains("Order-105") && c.after.contains("55")
            }),
            "{diffs:?}"
        );
        assert_eq!(ok, approve);
        if approve {
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Empty);
            assert_eq!(a.wb.sheet(0).value(1, 0), Value::Number(55.));
            let p = env.path("ordered.xlsx");
            sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
            env.retain_xlsx(
                &format!("04-{}", p.file_stem().unwrap().to_str().unwrap()),
                &p,
            );
            let w = sheetcore::xlsx::load(&p).unwrap();
            assert_eq!(w.sheet(0).value(1, 0), Value::Number(55.));
        } else {
            assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), before);
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::text("Order-105"));
            assert_eq!(a.wb.sheet(0).value(1, 0), Value::Empty);
        }
    }
}

// #876. A literal text label must not be parsed as an annotation generated for style changes.
#[test]
fn clearing_a_label_requires_confirmation_while_formatting_keeps_the_text() {
    let env = TestEnv::new("m204-label");
    env.sc("SC_AUTO_SHARE", "0");
    for label in [" [待核销]销售款", "[待核销]销售款", " 待核销销售款"] {
        for style in [false, true] {
            let ctx = egui::Context::default();
            let mut a = fixture(&ctx, AiExecutionMode::Auto);
            a.wb.fixture_sheet_mut(0)
                .set(0, 0, sheetcore::wps_data::text_cell(label));
            let before = (a.doc_gen, a.wb.dirty, a.undo.depth());
            let edit = if style {
                json!({"cell":"A1","style":{"bold":true}})
            } else {
                json!({"cell":"A1","value":null})
            };
            let (ok, prompts) = run(&mut a, &ctx, "set_cells", json!({"edits":[edit]}), false);
            assert_eq!(ok, style, "{label}");
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::text(label));
            assert_eq!(a.wb.styles.get(a.wb.sheet(0).style_of(0, 0)).bold, style);
            let i = if label.starts_with(" [") {
                0
            } else if label.starts_with('[') {
                1
            } else {
                2
            };
            crate::edit_regression_tests::m204_probe_file(
                &env,
                &a.wb,
                &format!("label-{i}-{style}"),
            );
            if style {
                assert!(prompts.is_empty());
                assert_eq!(a.undo.depth(), (1, 0));
            } else {
                assert_eq!(prompts.len(), 1);
                assert_eq!(prompts[0].overwritten_non_blank_cells, 1);
                assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), before);
            }
        }
    }
}

// #956. Count the removed followers. An explicit single-cell clear uses a different rule.
#[test]
fn merge_same_counts_all_followers_before_the_fifty_overwrite_threshold() {
    let env = TestEnv::new("m204-followers");
    env.sc("SC_AUTO_SHARE", "0");
    for n in [50u32, 51] {
        for manual in [false, true] {
            let ctx = egui::Context::default();
            let mut a = fixture(
                &ctx,
                if manual {
                    AiExecutionMode::Confirm
                } else {
                    AiExecutionMode::Auto
                },
            );
            for row in 0..n {
                a.wb.fixture_sheet_mut(0).set(row, 0, tests::number(42.));
            }
            let before = (a.doc_gen, a.wb.dirty, a.undo.depth());
            let (ok, prompts) = run(
                &mut a,
                &ctx,
                "data_operation",
                json!({"op":"merge_same","range":format!("A1:A{n}")}),
                false,
            );
            let asks = manual || n == 51;
            assert_eq!(ok, !asks, "n={n} manual={manual}");
            crate::edit_regression_tests::m204_probe_file(
                &env,
                &a.wb,
                &format!("combine-{n}-{manual}"),
            );
            if asks {
                assert_eq!(prompts.len(), 1);
                assert_eq!(prompts[0].overwritten_non_blank_cells, n as usize - 1);
                assert_eq!((a.doc_gen, a.wb.dirty, a.undo.depth()), before);
            } else {
                assert!(prompts.is_empty());
                assert_eq!(a.wb.sheet(0).merges.len(), 1);
                assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(42.));
                assert!((1..n).all(|r| a.wb.sheet(0).value(r, 0) == Value::Empty));
                assert_eq!(a.undo.depth(), (1, 0));
                a.do_undo(false);
            }
            assert!(a.wb.sheet(0).merges.is_empty());
            assert!((0..n).all(|r| a.wb.sheet(0).value(r, 0) == Value::Number(42.)));
        }
    }
}

fn amount(x: f64) -> sheetcore::Cell {
    sheetcore::Cell {
        value: Value::Number(x),
        formula: None,
    }
}

fn local_rpc(a: &mut SheetApp) -> UiThreadWorkbookHostPort {
    let (tx, rx) = mpsc::channel();
    a.ai.runtime_rpc_rx = Some(rx);
    UiThreadWorkbookHostPort::new(
        tx,
        Arc::clone(&a.ai.runtime_wake_ctx),
        Arc::clone(&a.ai.runtime_stopping),
        Arc::clone(&a.ai.runtime_bootstrap_snapshot),
    )
}

fn drive_local<R: Send + 'static>(
    a: &mut SheetApp,
    ctx: &egui::Context,
    work: impl FnOnce(UiThreadWorkbookHostPort) -> R + Send + 'static,
) -> R {
    let host = local_rpc(a);
    let worker = std::thread::spawn(move || work(host));
    let t = std::time::Instant::now();
    while !worker.is_finished() {
        a.drain_ai_host_rpc(ctx);
        assert!(t.elapsed().as_secs() < 20, "stalled synthetic RPC");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    worker.join().unwrap()
}

#[test] // #943
fn failed_switch_cannot_redirect_an_implicit_write_to_the_previous_sheet() {
    use crate::ai_runtime::{
        orchestrator::ApprovalPrompter,
        protocol::{ApprovalId, ApprovalPolicy, ApprovalRequest},
        traits::{ToolExecutionContext, ToolInvocation},
    };
    struct Prompt;
    impl ApprovalPrompter for Prompt {
        fn request_approval(&self, _: ApprovalRequest) -> Result<ApprovalDecision, String> {
            Ok(ApprovalDecision::Deny {
                reason: "no consent in this test".into(),
            })
        }
        fn next_approval_id(&self) -> ApprovalId {
            1
        }
    }
    let env = TestEnv::new("m2x04-target");
    env.sc("SC_AUTO_SHARE", "0");
    for mode in ["missing", "explicit", "exists"] {
        let ctx = egui::Context::default();
        let mut a = fixture(&ctx, AiExecutionMode::Auto);
        a.wb.fixture_sheet_mut(0).set(2, 1, amount(8.));
        sheetcore::sheet_ops::insert_sheet(&mut a.wb, 1, sheetcore::Sheet::new("Other"));
        let harness = tests::RuntimeToolHarness::attach(&mut a, &ctx);
        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));
        let orch = Arc::new(ToolOrchestrator::new());
        a.ai.runtime_orchestrator = Some(Arc::clone(&orch));
        let mut args = json!({"edits":[{"cell":"B3","value":42}]});
        if mode == "explicit" {
            args["sheet"] = json!("Other");
        }
        let calls = [
            ToolInvocation {
                turn_id: 1,
                call_id: "switch".into(),
                name: "manage_sheet".into(),
                arguments: json!({"op":"switch","name":if mode=="exists" {"Other"} else {"Missing"}}),
            },
            ToolInvocation {
                turn_id: 1,
                call_id: "set".into(),
                name: "set_cells".into(),
                arguments: args,
            },
        ];
        let cancel = harness.cancel.clone();
        let result = drive_local(&mut a, &ctx, move |host| {
            let ec = ToolExecutionContext {
                host: &host,
                code_backend: None,
                mounts: &[],
                output_dir: None,
                approval_policy: ApprovalPolicy::OnRequest,
                confirm_blank_writes: false,
                cancel: &cancel,
                progress_sink: None,
            };
            orch.execute_batch(&calls, &router, &ec, &Prompt, true)
        });
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].result.ok, mode == "exists");
        assert_eq!(result[1].result.ok, mode != "missing", "{mode}");
        assert_eq!(a.wb.sheet(0).value(2, 1), Value::Number(8.));
        crate::edit_regression_tests::m204_probe_file(&env, &a.wb, &format!("switchtarget-{mode}"));
        if mode == "missing" {
            assert!(result[1].result.undo_ids.is_empty());
            assert_eq!(a.undo.depth(), (0, 0));
        } else {
            assert_eq!(a.wb.sheet(1).value(2, 1), Value::Number(42.));
            assert!(a.apply_undo(false));
        }
        assert_eq!(a.wb.sheet(1).value(2, 1), Value::Empty);
    }
}

#[test] // #862
fn rolling_back_a_failed_ai_patch_keeps_the_users_redo_branch_and_active_tab() {
    let env = TestEnv::new("m2x04-ai-redo");
    env.sc("SC_AUTO_SHARE", "0");
    for fail in [false, true] {
        let ctx = egui::Context::default();
        let mut a = fixture(&ctx, AiExecutionMode::Turbo);
        a.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        a.sel = (0, 2);
        a.sel_end = a.sel;
        a.begin_edit(Some("123".into()));
        assert!(a.commit_edit(None));
        assert!(a.apply_undo(false));
        assert!(a.undo.can_redo());
        let before = (a.undo.depth(), a.undo.top_redo_id(), a.sheet_idx, a.sel);
        if fail {
            let h = tests::RuntimeToolHarness::attach(&mut a, &ctx);
            let r = h.run_tool(
                &mut a,
                &ctx,
                "fail",
                "apply_workbook_patch",
                json!({"ops":[
                    {"op":"manage_sheet","action":"switch","name":"Sheet2"},
                    {"op":"set_cells","edits":[{"cell":"A1","value":55}]},
                    {"op":"manage_sheet","action":"rename","name":"NoSuchSheet","new_name":"X"}
                ]}),
            );
            assert!(!r.ok);
        }
        assert_eq!(
            (a.undo.depth(), a.undo.top_redo_id(), a.sheet_idx, a.sel),
            before
        );
        assert_eq!(a.wb.sheet(1).value(0, 0), Value::Empty);
        assert_eq!(a.wb.sheet(0).value(0, 2), Value::Empty);
        assert!(a.apply_undo(true));
        assert_eq!(a.wb.sheet(0).value(0, 2), Value::Number(123.));
    }
}

#[test] // #923
fn validation_approval_exposes_each_changed_setting_even_when_list_text_matches() {
    let env = TestEnv::new("m2x04-ai-dv");
    env.sc("SC_AUTO_SHARE", "0");
    let _language = env.chinese_controls();
    let flags = |a: &SheetApp| {
        let d = &a.wb.sheet(0).dv[0];
        (d.multi_select, d.allow_blank)
    };
    for (multi, blank, omit) in [
        (false, false, false),
        (true, true, false),
        (false, true, false),
        (false, true, true),
    ] {
        let ctx = egui::Context::default();
        let mut a = fixture(&ctx, AiExecutionMode::Turbo);
        let h = tests::RuntimeToolHarness::attach(&mut a, &ctx);
        let base = json!({"range":"A1:A2","kind":"list","items":["A","B"]});
        let mut setup = base.clone();
        setup["multi_select"] = json!(true);
        setup["allow_blank"] = json!(false);
        assert!(
            h.run_tool(&mut a, &ctx, "setup", "set_validation", setup)
                .ok
        );
        drop(h);
        assert_eq!(flags(&a), (true, false));
        a.ai.cfg.execution_mode = AiExecutionMode::Confirm;
        let mut next = base;
        if !omit {
            next["multi_select"] = json!(multi);
            next["allow_blank"] = json!(blank);
        }
        let (ok, p) = run(&mut a, &ctx, "set_validation", next, true);
        assert!(ok);
        assert_eq!(p.len(), 1);
        let d = p[0]
            .sheet_previews
            .iter()
            .flat_map(|s| &s.cells)
            .find(|c| c.row == 0 && c.col == 0)
            .unwrap();
        assert!(d.before.contains("A,B") && d.after.contains("A,B"));
        // Pin to the chosen UI strings when applied. Assert both sides, not just a generic "changed".
        for (label, old, new) in [("多选", true, multi), ("允许空白", false, blank)] {
            if old == new {
                continue;
            }
            for (part, on) in [(&d.before, old), (&d.after, new)] {
                let part = part.split_once(label).unwrap_or_else(|| panic!("{part}")).1;
                let next = part.trim_start_matches(&[' ', ':', '：', '='][..]);
                assert!(
                    if on {
                        next.starts_with('是') || next.starts_with('开')
                    } else {
                        next.starts_with('否') || next.starts_with('关')
                    },
                    "{part}"
                );
            }
        }
        assert_eq!(flags(&a), (multi, blank));
        assert!(a.apply_undo(false));
        assert_eq!(flags(&a), (true, false));
    }
}

#[test] // #966
fn write_receipts_match_net_mutation_and_history_for_repeated_coordinates() {
    let env = TestEnv::new("m2x04-ai-count");
    env.sc("SC_AUTO_SHARE", "0");
    // Distinguish text with a leading zero and a quoted style from a number.
    {
        use sheetcore::{
            style::CellStyle,
            style_theme::{ThemeRef, XfTheme},
        };
        let ctx = egui::Context::default();
        let mut a = fixture(&ctx, AiExecutionMode::Turbo);
        let sid = a.wb.styles.intern_with_ext(
            CellStyle {
                color: [79, 129, 189],
                ..Default::default()
            },
            XfTheme {
                font: Some(ThemeRef { idx: 4, tint: 0. }),
                fill: None,
            },
            None,
            true,
        );
        a.wb.fixture_sheet_mut(0)
            .set(0, 0, sheetcore::wps_data::text_cell("007"));
        a.wb.fixture_sheet_mut(0).set_style(0, 0, sid);
        let file = env.path("original.xlsx");
        sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
        a.wb = sheetcore::xlsx::load(&file).unwrap();
        let h = tests::RuntimeToolHarness::attach(&mut a, &ctx);
        let before = (
            a.undo.depth(),
            a.doc_gen,
            a.wb.dirty,
            a.wb.sheet(0).style_of(0, 0),
        );
        let r = h.run_tool(
            &mut a,
            &ctx,
            "same",
            "set_cells",
            json!({"edits":[{"cell":"A1","value":"007"}]}),
        );
        assert!(r.ok && r.undo_ids.is_empty(), "{}", r.output);
        assert_eq!(r.output["mutated_workbook"], false);
        assert_eq!(
            (
                a.undo.depth(),
                a.doc_gen,
                a.wb.dirty,
                a.wb.sheet(0).style_of(0, 0)
            ),
            before
        );
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::text("007"));
        assert!(a.wb.styles.quote_of(a.wb.sheet(0).style_of(0, 0)));
    }
    for values in [json!([3, 4, 5]), json!([7]), json!([3, 7])] {
        let ctx = egui::Context::default();
        let mut a = fixture(&ctx, AiExecutionMode::Turbo);
        a.wb.fixture_sheet_mut(0).set(0, 0, amount(7.));
        let edits: Vec<_> = values
            .as_array()
            .unwrap()
            .iter()
            .map(|v| json!({"cell":"A1","value":v}))
            .collect();
        let final_change = values[edits.len() - 1] == 5;
        let h = tests::RuntimeToolHarness::attach(&mut a, &ctx);
        let before = (a.undo.depth(), a.doc_gen, a.wb.dirty);
        let (tool, args) = if edits.len() == 1 {
            ("set_cells", json!({"edits":edits}))
        } else {
            (
                "apply_workbook_patch",
                json!({"ops":[{"op":"set_cells","edits":edits}]}),
            )
        };
        let r = h.run_tool(&mut a, &ctx, "count", tool, args);
        assert!(r.ok, "{}", r.output);
        assert_eq!(r.output["mutated_workbook"], json!(final_change));
        assert_eq!(
            r.output["stats"]["cells_written"],
            json!(usize::from(final_change))
        );
        assert_eq!(r.output["written"], json!(usize::from(final_change)));
        if final_change {
            assert_eq!(r.output["requested"], json!(3), "{}", r.output);
            assert_eq!(r.output["unique_cells"], json!(1), "{}", r.output);
        }
        if final_change {
            assert_eq!(r.undo_ids.len(), 1);
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(5.));
            assert!(a.apply_undo(false));
        } else {
            assert!(r.undo_ids.is_empty());
            assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), before);
        }
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(7.));
    }
}

fn two_batches(case: &'static str, ctx: &egui::Context) -> (Box<SheetApp>, CodeExecOutcome) {
    let mut a = fixture(ctx, AiExecutionMode::Turbo);
    a.wb.fixture_sheet_mut(0).name = "Left".into();
    a.wb.sheets.push(sheetcore::Sheet::new("Right"));
    for sh in &mut a.wb.sheets {
        for (r, c, v) in [(0, 0, "订单号"), (0, 1, "金额"), (1, 0, "R-01")] {
            sh.set(r, c, sheetcore::wps_data::text_cell(v));
        }
        sh.set(1, 1, amount(10.));
    }
    let _h = tests::RuntimeToolHarness::attach(&mut a, ctx);
    let out = drive_local(&mut a, ctx, move |host| {
        crate::ai_runtime::sandbox_backend::m2x04_two_slices(&host, case)
    })
    .unwrap();
    (a, out)
}

#[test] // #907
fn second_slice_cancellation_cannot_deny_the_first_commit() {
    let env = TestEnv::new("m2x04-ai-cancel");
    env.sc("SC_AUTO_SHARE", "0");
    for case in ["early", "cancel"] {
        let ctx = egui::Context::default();
        let (mut a, out) = two_batches(case, &ctx);
        let report = out.slice_report.as_ref().unwrap();
        let partial = case == "cancel";
        assert!(!out.ok);
        assert_eq!(report["completed"], json!(usize::from(partial)));
        assert_eq!(report["check_partial_effects"], json!(partial));
        assert_eq!(
            report["committed_undo_ids"].as_array().unwrap().len(),
            usize::from(partial)
        );
        assert_eq!(a.wb.sheet(1).value(1, 1), Value::Number(10.));
        crate::edit_regression_tests::m204_probe_file(&env, &a.wb, &format!("cancel-{case}"));
        if partial {
            assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(80.));
            let hint = out.steering_hint.as_deref().unwrap();
            assert!(
                !hint.contains("未被修改") && !hint.contains("未修改") && hint.contains('1'),
                "{hint}"
            );
            assert!(a.apply_undo(false));
        } else {
            assert_eq!(a.undo.depth(), (0, 0));
        }
        assert_eq!(a.wb.sheet(0).value(1, 1), Value::Number(10.));
    }
}

#[test] // #908
fn reconciliation_receipts_invalidate_on_a_later_batch_and_recover_only_after_reanalysis() {
    let env = TestEnv::new("m2x04-ai-stale");
    env.sc("SC_AUTO_SHARE", "0");
    for case in ["normal", "within", "later", "repeat"] {
        let ctx = egui::Context::default();
        let (a, out) = two_batches(case, &ctx);
        assert!(out.ok);
        let report = out.slice_report.unwrap();
        assert_eq!(report["completed"], 2);
        let changed = case != "normal";
        let stale = matches!(case, "within" | "later");
        assert_eq!(
            a.wb.sheet(0).value(1, 1),
            Value::Number(if changed { 80. } else { 10. })
        );
        assert_eq!(a.wb.sheet(1).value(1, 1), Value::Number(10.));
        crate::edit_regression_tests::m204_probe_file(&env, &a.wb, &format!("settle-{case}"));
        let meta = out.extra_metadata;
        for name in ["business_check", "ledger_check"] {
            assert_eq!(
                meta[name]["stale"],
                json!(stale),
                "{case} {name}: {}",
                meta[name]
            );
        }
        if !stale {
            assert_eq!(meta["ledger_check"]["matched"], json!(!changed));
            assert_eq!(
                meta["ledger_check"]["balances"][0][1],
                if changed { 7000 } else { 0 }
            );
        }
    }
}

// #862 synchronous only, local TestEnv. Successful edits must retire the branch.
#[test]
fn synchronous_compound_failure_keeps_two_future_entries_in_order_but_success_retires_them() {
    let env = TestEnv::new("m2x04-ai-future");
    env.sc("SC_AUTO_SHARE", "0");
    let _language = env.chinese_controls();
    for fail in [false, true] {
        let ctx = egui::Context::default();
        let mut a = fixture(&ctx, AiExecutionMode::Turbo);
        a.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        let mut ids = vec![];
        for (c, amount) in [(2, 123), (3, 456)] {
            a.sel = (0, c);
            a.sel_end = a.sel;
            a.begin_edit(Some(amount.to_string()));
            assert!(a.commit_edit(None));
            ids.push(a.undo.top_undo_id().unwrap());
        }
        assert_ne!(ids[0], ids[1]);
        for expected in ids.iter().rev() {
            assert!(a.apply_undo(false));
            assert_eq!(a.undo.top_redo_id(), Some(*expected));
        }
        let mut steps = vec![
            json!({"op":"manage_sheet","action":"switch","name":"Sheet2"}),
            json!({"op":"set_cells","edits":[{"cell":"A1","value":55}]}),
        ];
        if fail {
            steps.push(json!({"op":"manage_sheet","action":"rename","name":"NotInBook","new_name":"Renamed"}));
        }
        let h = tests::RuntimeToolHarness::attach(&mut a, &ctx);
        let result = h.run_tool(
            &mut a,
            &ctx,
            "future",
            "apply_workbook_patch",
            json!({"ops":steps}),
        );
        assert_eq!(result.ok, !fail, "{}", result.output);
        if fail {
            assert!(
                result.output.to_string().contains("已自动回滚"),
                "{}",
                result.output
            );
            assert_eq!(a.wb.sheet(1).value(0, 0), Value::Empty);
            for (i, n) in [123., 456.].into_iter().enumerate() {
                assert_eq!(a.undo.top_redo_id(), Some(ids[i]));
                assert!(a.apply_undo(true));
                assert_eq!(a.wb.sheet(0).value(0, 2 + i as u32), Value::Number(n));
                assert_eq!(a.wb.sheet(1).value(0, 0), Value::Empty);
            }
        } else {
            assert_eq!(a.wb.sheet(1).value(0, 0), Value::Number(55.));
            assert_eq!(a.wb.sheet(0).value(0, 2), Value::Empty);
            assert_eq!(a.wb.sheet(0).value(0, 3), Value::Empty);
        }
        assert!(!a.undo.can_redo());
    }
}
