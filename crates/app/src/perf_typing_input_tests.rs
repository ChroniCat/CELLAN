use super::*;

fn run_app_frame(
    app: &mut SheetApp,
    ctx: &egui::Context,
    events: Vec<egui::Event>,
) -> egui::FullOutput {
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1440.0, 900.0))),
        events,
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame))
}

fn key_event(key: Key, pressed: bool) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

fn shape_has_text(shape: &egui::Shape, want: &str) -> bool {
    match shape {
        egui::Shape::Text(t) => t.galley.text() == want,
        egui::Shape::Vec(vs) => vs.iter().any(|s| shape_has_text(s, want)),
        _ => false,
    }
}

fn has_rendered_text(out: &egui::FullOutput, want: &str) -> bool {
    out.shapes.iter().any(|s| shape_has_text(&s.shape, want))
}

#[test]
fn perf_typing_no_redundant_vsync_repaints_on_keydown_keyup_and_zero_frame_commit() {
    let _env = crate::test_env::TestEnv::new("perf-typing-vsync-and-commit");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    // Warm up initial egui startup passes (`outstanding = 1` on pass 0)
    for _ in 0..3 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }

    // 1) Direct-type 'a' enters edit mode and updates Formula Bar on the same frame
    let out_a = run_app_frame(
        &mut app,
        &ctx,
        vec![key_event(Key::A, true), egui::Event::Text("a".into())],
    );
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("a"));
    assert!(app.app.last_typing_input.is_some());
    assert!(
        !out_a.viewport_output[&egui::ViewportId::ROOT].repaint_delay.is_zero(),
        "KeyDown 不得触发 0ms 级联重绘风暴"
    );

    // 2) Consecutive char 'b' in single pass with cached_galley + cached_fx_preview_galley persisted
    let out_b = run_app_frame(
        &mut app,
        &ctx,
        vec![key_event(Key::B, true), egui::Event::Text("b".into())],
    );
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("ab"));
    assert!(
        out_b.shapes.iter().filter(|s| matches!(&s.shape, egui::Shape::Text(t) if t.galley.text() == "ab")).count() >= 2,
        "格内编辑与顶部编辑栏预览应在同一帧同时显示最新文本 ab"
    );
    {
        let ed = app.editing.as_ref().unwrap();
        assert!(
            ed.cached_galley.borrow().is_some(),
            "EditState::cached_galley 必须跨帧持久化，而非写入局部 clone 后丢弃"
        );
        assert!(
            ed.cached_fx_preview_galley.borrow().is_some(),
            "EditState::cached_fx_preview_galley 必须跨帧持久化"
        );
    }
    assert!(
        !out_b.viewport_output[&egui::ViewportId::ROOT].repaint_delay.is_zero(),
        "连续键入不得触发 0ms 级联 VSync 重绘"
    );

    // 3) KeyUp must not trigger 0ms cascade repaint either
    let out_up = run_app_frame(&mut app, &ctx, vec![key_event(Key::B, false)]);
    assert!(
        !out_up.viewport_output[&egui::ViewportId::ROOT].repaint_delay.is_zero(),
        "KeyUp 松键帧不得触发 0ms 级联重绘风暴"
    );

    // 4) Enter commits and renders updated cell + moved selection + idle chrome on the VERY SAME frame
    let out_enter = run_app_frame(&mut app, &ctx, vec![key_event(Key::Enter, true)]);
    assert!(app.editing.is_none());
    assert_eq!(app.sel, (1, 0));
    assert_eq!(app.wb.sheet(0).value(0, 0).display(), "ab");
    assert!(
        has_rendered_text(&out_enter, "A2"),
        "回车提交同帧名称框必须立刻刷新为 A2，零 1 帧滞后"
    );
    assert!(
        has_rendered_text(&out_enter, "ab"),
        "回车提交同帧网格必须立刻渲染出提交值 ab"
    );

    // 5) Steady-state Enter commit (workbook already dirty, so window title stays unchanged):
    //    must also render updated cell + Name Box on the SAME frame AND avoid any 0ms VSync cascade!
    for _ in 0..2 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }
    let _ = run_app_frame(
        &mut app,
        &ctx,
        vec![key_event(Key::C, true), egui::Event::Text("c".into())],
    );
    let out_enter2 = run_app_frame(&mut app, &ctx, vec![key_event(Key::Enter, true)]);
    assert!(app.editing.is_none());
    assert_eq!(app.sel, (2, 0));
    assert_eq!(app.wb.sheet(0).value(1, 0).display(), "c");
    assert!(
        has_rendered_text(&out_enter2, "A3") && has_rendered_text(&out_enter2, "c"),
        "稳态回车提交同帧必须立刻刷新名称框 A3 与网格值 c"
    );
    assert!(
        out_enter2.viewport_output[&egui::ViewportId::ROOT].repaint_delay
            >= std::time::Duration::from_secs(1),
        "稳态回车提交完成同帧二次 pass 后不得触发 0ms 级联重绘风暴; delay={:?}",
        out_enter2.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    );
}

#[test]
fn perf_typing_formula_bar_enter_updates_name_box_same_frame_without_waiting_for_keyup() {
    let _env = crate::test_env::TestEnv::new("perf-typing-fx-commit");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    // Simulate steady-state editing (already dirty so OS title-bar ViewportCommand::Title doesn't fire)
    app.wb.dirty = true;
    for _ in 0..3 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }

    app.begin_edit_at(Some("hello".into()), EditSpot::FormulaBar);
    let _ = run_app_frame(&mut app, &ctx, vec![]);
    let out_commit = run_app_frame(&mut app, &ctx, vec![key_event(Key::Enter, true)]);
    assert!(app.editing.is_none());
    assert_eq!(app.sel, (1, 0));
    assert_eq!(app.wb.sheet(0).value(0, 0).display(), "hello");
    assert!(
        has_rendered_text(&out_commit, "A2"),
        "编辑栏按回车同帧必须更新名称框为 A2，绝不能卡到松键 KeyUp"
    );
    assert!(
        out_commit.viewport_output[&egui::ViewportId::ROOT].repaint_delay
            >= std::time::Duration::from_secs(1),
        "编辑栏稳态回车提交后不得触发 0ms 级联重绘风暴; delay={:?}",
        out_commit.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    );
}

#[test]
fn perf_typing_direct_chinese_ime_first_keystroke_preserves_preedit_selection() {
    let _env = crate::test_env::TestEnv::new("perf-typing-ime-first-key");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    for _ in 0..2 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }

    // Frame 1: Windows Chinese IME direct-type sends Enabled + Preedit("n") on idle cell
    let _ = run_app_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Preedit("n".into())),
        ],
    );
    assert_eq!(app.editing.as_ref().map(|e| e.buf.as_str()), Some("n"));
    assert!(app.editing.as_ref().is_some_and(|e| e.ime_composing));

    // Frame 2: next pinyin letter 'i' replaces "n" -> "ni" (must NOT become "nni")
    let _ = run_app_frame(
        &mut app,
        &ctx,
        vec![egui::Event::Ime(egui::ImeEvent::Preedit("ni".into()))],
    );
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.as_str()),
        Some("ni"),
        "直打中文拼音第二键必须替换首拼音，不能产生 nni 重复首字母"
    );

    // Frame 3: commit candidate "你" (winit sends Preedit("") + Commit("你") + Disabled)
    let _ = run_app_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::Ime(egui::ImeEvent::Preedit(String::new())),
            egui::Event::Ime(egui::ImeEvent::Commit("你".into())),
            egui::Event::Ime(egui::ImeEvent::Disabled),
        ],
    );
    assert_eq!(
        app.editing.as_ref().map(|e| e.buf.as_str()),
        Some("你"),
        "中文候选词上屏必须干净落字为 你，不能残留首字母 n你"
    );
    assert!(app.editing.as_ref().is_some_and(|e| !e.ime_composing));
}

#[test]
fn perf_typing_autocomplete_zero_alloc_early_exit_and_same_frame_ghost() {
    let _env = crate::test_env::TestEnv::new("perf-typing-autocomplete");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    // Unique Unicode + ASCII + mixed ASCII-prefix-on-CJK matches and ambiguous early-exit
    app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("财务报表".into()), formula: None });
    assert_eq!(
        app.autocomplete_column_match(1, 0, "财"),
        Some(("财务报表".into(), "务报表".into()))
    );
    app.wb.sheet_mut(0).set(2, 0, Cell { value: Value::Text("财务明细".into()), formula: None });
    assert_eq!(
        app.autocomplete_column_match(1, 0, "财"),
        None,
        "存在多个不同候选时应立刻中止并返回 None"
    );
    app.wb.sheet_mut(0).set(0, 1, Cell { value: Value::Text("2026年预算".into()), formula: None });
    assert_eq!(
        app.autocomplete_column_match(1, 1, "2026"),
        Some(("2026年预算".into(), "年预算".into())),
        "纯 ASCII 前缀必须正确匹配混合中文后缀的单元格文本"
    );
    app.wb.sheet_mut(0).set(0, 3, Cell { value: Value::Text("ORD-订单01".into()), formula: None });
    assert_eq!(
        app.autocomplete_column_match(1, 3, "ord-"),
        Some(("ORD-订单01".into(), "订单01".into())),
        "大小写不敏感 ASCII 前缀必须正确匹配混合中文后缀的单元格文本"
    );

    // Same-frame ghost suffix rendering in draw_cell_editor
    app.wb.sheet_mut(0).set(0, 2, Cell { value: Value::Text("AlphaBeta".into()), formula: None });
    app.sel = (1, 2);
    app.sel_end = (1, 2);
    for _ in 0..2 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }
    app.begin_edit(Some("a".into()));
    let _ = run_app_frame(&mut app, &ctx, vec![]);
    let out_l = run_app_frame(
        &mut app,
        &ctx,
        vec![key_event(Key::L, true), egui::Event::Text("l".into())],
    );
    assert_eq!(
        app.editing.as_ref().and_then(|e| e.autocomplete_suffix.as_deref()),
        Some("phaBeta")
    );
    assert!(
        has_rendered_text(&out_l, "phaBeta"),
        "记忆式键入虚显后缀必须在键入当帧立即绘出，零 1 帧滞后"
    );
}

#[test]
fn perf_typing_xlinks_in_memory_tab_match_and_paused_while_editing() {
    let _env = crate::test_env::TestEnv::new("perf-typing-xlinks");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.wb.path = Some(PathBuf::from("Z:\\nonexistent_dir\\summary.xlsx"));

    // Open a second tab with a non-existent virtual path to verify pure in-memory path matching
    app.open_in_new_tab(PathBuf::new());
    app.wb.path = Some(PathBuf::from("Z:\\nonexistent_dir\\sub\\source.xlsx"));
    app.switch_tab(0);

    let link = sheetcore::xlinks::ExternalBook {
        index: 1,
        target: "sub\\source.xlsx".into(),
        ..Default::default()
    };
    assert_eq!(
        app.find_open_tab_for_link(&link),
        Some(1),
        "find_open_tab_for_link 必须仅凭内存路径归一化匹配已打开标签页，无需磁盘 Path::exists"
    );

    // While editing, poll_auto_xlinks must pause and not spawn background watcher
    app.wb.links.push(link);
    app.app.xlink_last_check = None;
    app.begin_edit(Some("=1+1".into()));
    app.poll_auto_xlinks(&ctx);
    assert!(
        app.app.xlink_bg_rx.is_none(),
        "单元格编辑期间 poll_auto_xlinks 必须暂停后台探测"
    );
}

#[test]
fn perf_typing_dialog_shortcuts_sync_same_frame_and_preserve_dialog_tab_focus_repaint() {
    let _env = crate::test_env::TestEnv::new("perf-typing-dialog-gate");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    for _ in 0..3 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }

    // 1) Ctrl+F opens Find dialog and renders it on the VERY SAME frame via CenterChromeKey
    let ctrl_f = egui::Event::Key {
        key: Key::F,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND,
    };
    let mut raw_ctrl_f = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1440.0, 900.0))),
        modifiers: egui::Modifiers::COMMAND,
        events: vec![ctrl_f],
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    let out_ctrl_f = ctx.run(raw_ctrl_f.take(), |ctx| eframe::App::update(&mut app, ctx, &mut frame));
    assert!(app.find.open, "Ctrl+F 必须打开查找对话框");
    assert!(
        ui_kit::any_overlay_or_side_panel_open(&ctx),
        "Ctrl+F 打开查找对话框后必须通过 CenterChromeKey 在同帧二次 pass 立刻挂载浮窗"
    );
    // egui::Area marks brand-new windows as an invisible sizing_pass on their first pass and
    // schedules a 0ms repaint for the fade-in paint frame; verify that frame paints "查找与替换".
    assert_eq!(
        out_ctrl_f.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        std::time::Duration::ZERO
    );
    let out_ctrl_f_paint = run_app_frame(&mut app, &ctx, vec![]);
    assert!(
        has_rendered_text(&out_ctrl_f_paint, "查找与替换"),
        "查找与替换对话框在首帧 sizing_pass 之后必须立即绘制标题"
    );

    // 2) While a dialog is open, Key::Tab must NOT be drained so egui Memory::end_pass
    //    schedules Frame N+1 for Tab focus traversal inside dialogs/modals.
    let out_tab = run_app_frame(&mut app, &ctx, vec![key_event(Key::Tab, true)]);
    assert_eq!(
        out_tab.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        std::time::Duration::ZERO,
        "对话框打开期间不得清空 Key 事件，以免阻断 Tab 焦点遍历的下一帧重绘"
    );
    app.find.open = false;
    let _ = run_app_frame(&mut app, &ctx, vec![]);

    // 3) Ctrl+1 opens Format Cells modal on the VERY SAME frame
    let ctrl_1 = egui::Event::Key {
        key: Key::Num1,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND,
    };
    let raw_ctrl_1 = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1440.0, 900.0))),
        modifiers: egui::Modifiers::COMMAND,
        events: vec![ctrl_1],
        ..Default::default()
    };
    let _ = ctx.run(raw_ctrl_1, |ctx| eframe::App::update(&mut app, ctx, &mut frame));
    assert!(app.dialogs.format.fmt_dlg, "Ctrl+1 必须打开单元格格式对话框");
    assert!(
        ui_kit::is_dialog_blocking(&ctx),
        "Ctrl+1 打开格式对话框后必须同帧渲染并激活模态遮罩"
    );
    let out_modal_tab = run_app_frame(&mut app, &ctx, vec![key_event(Key::Tab, true)]);
    assert_eq!(
        out_modal_tab.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        std::time::Duration::ZERO,
        "模态对话框内按 Tab 必须保留事件触发焦点遍历重绘"
    );
}

#[test]
fn perf_typing_collab_dynamic_formula_commit_preserves_dependency_watches() {
    let _env = crate::test_env::TestEnv::new("perf-typing-collab-dynamic-watch");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    // Populate >1,200 cells so commit_edit exercises the budgeted interactive path (not small-sheet recalc_dirty)
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        sh.set(0, 1, Cell { value: Value::Number(42.0), formula: None });
        for r in 5..1_300u32 {
            sh.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        }
    }
    app.set_deps(sheetcore::formula::deps::Deps::build(&app.wb).into());
    app.doc.calc.deps_built = true;

    // Attach a local collab host so commit_edit takes the `pre_broadcast_eval` path
    let (net, _port) = crate::net::host_for_test(1, "Host", "doc", "pw");
    app.net = Some(net);
    app.doc.collab.peer = Some(Peer::new(1));

    // Commit a brand-new `=INDIRECT("B1")` in C1 and `=OFFSET(A1,0,1)` in D1
    app.sel = (0, 2);
    app.sel_end = (0, 2);
    app.begin_edit(Some("=INDIRECT(\"B1\")".into()));
    app.commit_edit(None);
    assert_eq!(app.wb.sheet(0).value(0, 2), Value::Number(42.0));

    app.sel = (0, 3);
    app.sel_end = (0, 3);
    app.begin_edit(Some("=OFFSET(A1,0,1)".into()));
    app.commit_edit(None);
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(42.0));

    assert!(
        !app.doc.calc.deps.requires_full_recalc(),
        "INDIRECT/OFFSET 应以动态监听纳入增量依赖图，而非退化为整簿全量重算"
    );

    // Now edit B1 -> 99; both C1 and D1 must automatically recalculate synchronously via preserved dynamic watches!
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.begin_edit(Some("99".into()));
    app.commit_edit(None);
    assert!(
        !app.tasks.recalc_pending(),
        "B1 变更应直接命中增量动态监听完成同步重算，不得退化到后台队列"
    );
    assert_eq!(
        app.wb.sheet(0).value(0, 2),
        Value::Number(99.0),
        "协作会话中提交新 INDIRECT 后其动态监听不得被二次 update_dependency 清除"
    );
    assert_eq!(
        app.wb.sheet(0).value(0, 3),
        Value::Number(99.0),
        "协作会话中提交新 OFFSET 后其动态监听不得被二次 update_dependency 清除"
    );
}
