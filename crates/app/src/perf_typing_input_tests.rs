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
fn typed_space_number_shows_badge_and_one_click_repairs_selection() {
    use sheetcore::errors::IssueKind;
    let _env = crate::test_env::TestEnv::new("typed-space-number-badge");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    for _ in 0..3 {
        run_app_frame(&mut app, &ctx, vec![]);
    }
    run_app_frame(&mut app, &ctx, vec![key_event(Key::Space, true), egui::Event::Text(" ".into())]);
    for (key, digit) in [(Key::Num1, "1"), (Key::Num2, "2"), (Key::Num3, "3")] {
        run_app_frame(&mut app, &ctx, vec![key_event(key, true), egui::Event::Text(digit.into())]);
    }
    run_app_frame(&mut app, &ctx, vec![key_event(Key::Enter, true)]);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text(" 123"));
    run_app_frame(&mut app, &ctx, vec![key_event(Key::ArrowUp, true)]);
    assert_eq!(app.sel, (0, 0));
    assert_eq!(app.issue_at_cell(0, 0), Some(IssueKind::SurroundingWhitespace));
    let output = run_app_frame(&mut app, &ctx, vec![]);
    assert!(app.caches.error_marks.contains(&(0, 0)));

    fn locate(output: &egui::FullOutput, label: &str) -> egui::Pos2 {
        fn center(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(t) if t.galley.text() == label =>
                    Some(t.pos + t.galley.size() * 0.5),
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|s| center(s, label)),
                _ => None,
            }
        }
        output.shapes.iter().find_map(|s| center(&s.shape, label))
            .unwrap_or_else(|| panic!("missing visible action {label}"))
    }
    let click = |app: &mut SheetApp, pos| {
        run_app_frame(app, &ctx, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            run_app_frame(app, &ctx, vec![egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
            }]);
        }
        run_app_frame(app, &ctx, vec![]);
        run_app_frame(app, &ctx, vec![])
    };

    let menu = click(&mut app, locate(&output, "!"));
    assert!(app.chrome.error_badge_open);
    let action = crate::i18n::pick("清除前后空字符串", "Trim Whitespace");
    click(&mut app, locate(&menu, action));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("123"));
    assert_eq!(app.issue_at_cell(0, 0), Some(IssueKind::NumberAsText));
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text(" 123"));
    assert_eq!(app.issue_at_cell(0, 0), Some(IssueKind::SurroundingWhitespace));
}

#[test]
fn error_badge_trim_is_enabled_and_works_for_rich_biff_and_formula_referenced_cells() {
    use sheetcore::errors::IssueKind;
    use sheetcore::richtext::RichRun;
    let _env = crate::test_env::TestEnv::new("badge-trim-rich-and-formulas");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    // Seed multiple cells with leading/trailing spaces:
    // - A1 (active cell): rich-text runs + referenced by formulas B1, B2, B3
    // - A2: single-run uniform rich text matching common Excel/WPS <r><rPr> exports
    // - A3: plain text with leading/trailing spaces
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::text("  华东  "), formula: None });
        sh.rich.insert(
            (0, 0),
            vec![
                RichRun::plain("  "),
                RichRun { bold: true, ..RichRun::plain("华") },
                RichRun { color: Some([180, 30, 30]), ..RichRun::plain("东  ") },
            ],
        );
        sh.set(1, 0, Cell { value: Value::text(" 00123 "), formula: None });
        sh.rich.insert(
            (1, 0),
            vec![RichRun { font: Some("宋体".into()), size: Some(11.0), ..RichRun::plain(" 00123 ") }],
        );
        sh.set(2, 0, Cell { value: Value::text("  华南  "), formula: None });
        sh.set(0, 1, Cell { value: Value::Empty, formula: Some("=LEN(A1)".into()) });
        sh.set(1, 1, Cell { value: Value::Empty, formula: Some("=IF(A1=\"华东\",\"MATCH\",\"NO\")".into()) });
        sh.set(2, 1, Cell { value: Value::Empty, formula: Some("=SUMIF(A1:A3,\"华东\",C1:C3)".into()) });
        sh.set(0, 2, Cell { value: Value::Number(100.0), formula: None });
        sh.set(2, 2, Cell { value: Value::Number(50.0), formula: None });
    }
    app.recalc_all_and_deps_adaptive();
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(6.0));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::text("NO"));
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::Number(0.0));

    // Select A1:A3 so A1 (rich-text + formula-referenced) is the active cell.
    app.sel = (0, 0);
    app.sel_end = (2, 0);
    assert_eq!(app.issue_at_cell(0, 0), Some(IssueKind::SurroundingWhitespace));
    let mut output = run_app_frame(&mut app, &ctx, vec![]);
    for _ in 0..50 {
        if app.caches.error_marks.contains(&(0, 0)) {
            output = run_app_frame(&mut app, &ctx, vec![]);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        output = run_app_frame(&mut app, &ctx, vec![]);
    }
    assert!(app.caches.error_marks.contains(&(0, 0)));

    fn locate(output: &egui::FullOutput, label: &str) -> egui::Pos2 {
        fn center(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(t) if t.galley.text() == label =>
                    Some(t.pos + t.galley.size() * 0.5),
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|s| center(s, label)),
                _ => None,
            }
        }
        output.shapes.iter().find_map(|s| center(&s.shape, label))
            .unwrap_or_else(|| panic!("missing visible action {label}"))
    }
    let click = |app: &mut SheetApp, pos| {
        run_app_frame(app, &ctx, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            run_app_frame(app, &ctx, vec![egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
            }]);
        }
        run_app_frame(app, &ctx, vec![]);
        run_app_frame(app, &ctx, vec![])
    };

    let menu = click(&mut app, locate(&output, "!"));
    assert!(app.chrome.error_badge_open);
    let action = crate::i18n::pick("清除前后空字符串", "Trim Whitespace");
    // Clicking the action must actually execute (not be grayed out / disabled).
    click(&mut app, locate(&menu, action));
    assert!(!app.chrome.error_badge_open);
    let sh = app.wb.sheet(0);
    assert_eq!(sh.value(0, 0), Value::text("华东"));
    assert_eq!(sh.rich[&(0, 0)].len(), 2);
    assert!(sh.rich[&(0, 0)][0].bold && sh.rich[&(0, 0)][0].text == "华");
    assert_eq!(sh.rich[&(0, 0)][1].color, Some([180, 30, 30]));
    assert_eq!(sh.rich[&(0, 0)][1].text, "东");
    assert_eq!(sh.value(1, 0), Value::text("00123"));
    assert_eq!(sh.value(2, 0), Value::text("华南"));
    assert_eq!(sh.value(0, 1), Value::Number(2.0));
    assert_eq!(sh.value(1, 1), Value::text("MATCH"));
    assert_eq!(sh.value(2, 1), Value::Number(100.0));
    assert_eq!(app.issue_at_cell(0, 0), None);
    assert_eq!(app.issue_at_cell(1, 0), Some(IssueKind::NumberAsText));
    assert_eq!(app.issue_at_cell(2, 0), None);

    // Undo restores all trimmed cells, rich runs, and dependent formula results.
    assert!(app.apply_undo(false));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("  华东  "));
    assert_eq!(app.wb.sheet(0).rich[&(0, 0)].len(), 3);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(6.0));
    assert_eq!(app.wb.sheet(0).value(1, 1), Value::text("NO"));
    assert_eq!(app.wb.sheet(0).value(2, 1), Value::Number(0.0));

    // Also verify a real .xls BIFF8 source-character cell (`has_source_character_data == true`)
    // is enabled and trimmable through the exact same `!` error badge popup.
    let xls_path = _env.path("biff-source-space.xls");
    let mut biff_seed = sheetcore::Workbook::new_blank();
    biff_seed.sheets[0].set(0, 0, Cell { value: Value::text("  日本  "), formula: None });
    biff_seed.sheets[0].rich.insert(
        (0, 0),
        vec![
            RichRun::plain("  日"),
            RichRun { underline: true, font: Some("Arial".into()), ..RichRun::plain("本  ") },
        ],
    );
    sheetcore::xls_write::write(&xls_path, &biff_seed).unwrap();
    let mut raw_xls = std::fs::read(&xls_path).unwrap();
    let needles: &[(&[u8], u8)] = &[
        (b"\x05\x00Arial", 21),
        (b"\x05\x01A\0r\0i\0a\0l\0", 26),
    ];
    let mut patched = false;
    for &(needle, rec_len) in needles {
        for at in 18..raw_xls.len().saturating_sub(needle.len()) {
            if &raw_xls[at..at + needle.len()] == needle
                && raw_xls[at - 18..at - 14] == [0x31, 0x00, rec_len, 0x00]
                && raw_xls[at - 4] == 1
            {
                raw_xls[at - 4] = 2; // ulsDouble (unmodeled BIFF8 font attribute)
                patched = true;
            }
        }
    }
    assert!(patched, "expected underlined Arial FONT record in generated .xls");
    std::fs::write(&xls_path, raw_xls).unwrap();
    let biff_wb = sheetcore::xlsx::load(&xls_path).unwrap();
    assert!(biff_wb.sheet(0).has_source_character_data(0, 0));

    app.wb = biff_wb;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.chrome.error_badge_open = false;
    app.caches.diagnostics.reset_marks();
    assert_eq!(app.issue_at_cell(0, 0), Some(IssueKind::SurroundingWhitespace));
    let mut biff_out = run_app_frame(&mut app, &ctx, vec![]);
    for _ in 0..50 {
        if app.caches.error_marks.contains(&(0, 0)) {
            biff_out = run_app_frame(&mut app, &ctx, vec![]);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        biff_out = run_app_frame(&mut app, &ctx, vec![]);
    }
    assert!(app.caches.error_marks.contains(&(0, 0)));
    let biff_menu = click(&mut app, locate(&biff_out, "!"));
    assert!(app.chrome.error_badge_open);
    click(&mut app, locate(&biff_menu, action));
    assert!(!app.chrome.error_badge_open);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("日本"));
    assert!(app.wb.sheet(0).has_source_character_data(0, 0));
    let saved_xls = _env.path("biff-source-trimmed.xls");
    sheetcore::xlsx::save_atomic(&saved_xls, &app.wb).unwrap();
    let reopened = sheetcore::xlsx::load(&saved_xls).unwrap();
    assert_eq!(reopened.sheet(0).value(0, 0), Value::text("日本"));
    assert!(reopened.sheet(0).has_source_character_data(0, 0));
}

#[test]
fn grid_formula_bar_and_ctrl_enter_preserve_authored_edge_spaces() {
    let _env = crate::test_env::TestEnv::new("edge-spaces-edit-commit");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    for _ in 0..3 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }
    let _ = run_app_frame(&mut app, &ctx, vec![
        key_event(Key::Space, true), egui::Event::Text(" ".into()),
    ]);
    let _ = run_app_frame(&mut app, &ctx, vec![key_event(Key::Enter, true)]);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text(" ".into()));
    app.do_undo(false);
    assert!(app.wb.sheet(0).value(0, 0).is_empty());
    app.do_undo(true);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text(" ".into()));

    app.sel = (1, 0);
    app.sel_end = app.sel;
    app.begin_edit_at(Some(" =SUM(1".into()), EditSpot::FormulaBar);
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text(" =SUM(1".into()));
    assert!(app.wb.sheet(0).formula_of(1, 0).is_none());

    app.sel = (1, 1);
    app.sel_end = (2, 1);
    app.begin_edit(Some(" 42 ".into()));
    assert!(app.commit_edit_fill_selection());
    for row in 1..=2 {
        assert_eq!(app.wb.sheet(0).value(row, 1), Value::Text(" 42 ".into()));
    }
    app.sel = (3, 1);
    app.sel_end = app.sel;
    app.begin_edit(Some("=SUM(1".into()));
    assert!(app.commit_edit(None));
    assert_eq!(app.wb.sheet(0).formula_of(3, 1), Some("=SUM(1)"));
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
    let out_ctrl_f = ctx.run(raw_ctrl_f.take(), |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
    assert!(app.find.open, "Ctrl+F 必须打开查找对话框");
    assert!(
        ui_kit::any_overlay_or_side_panel_open(&ctx),
        "Ctrl+F 打开查找对话框后必须通过 CenterChromeKey 在同帧二次 pass 立刻挂载浮窗"
    );
    // egui::Area marks brand-new windows as an invisible sizing_pass on their first pass and
    // schedules a 0ms repaint for the fade-in paint frame; verify that frame paints "查找、替换和定位".
    assert_eq!(
        out_ctrl_f.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        std::time::Duration::ZERO
    );
    let out_ctrl_f_paint = run_app_frame(&mut app, &ctx, vec![]);
    assert!(
        has_rendered_text(&out_ctrl_f_paint, "查找、替换和定位"),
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
    let _ = ctx.run(raw_ctrl_1, |ctx| eframe::App::update(&mut *app, ctx, &mut frame));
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

fn run_app_frame_with_mods(
    app: &mut SheetApp,
    ctx: &egui::Context,
    events: Vec<egui::Event>,
    modifiers: egui::Modifiers,
) -> egui::FullOutput {
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1440.0, 900.0))),
        events,
        modifiers,
        ..Default::default()
    };
    let mut frame = eframe::Frame::_new_kittest();
    ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame))
}

fn key_event_mod(key: Key, pressed: bool, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: Some(key),
        pressed,
        repeat: false,
        modifiers,
    }
}

// Preserve both the modifiers attached to each event and the independent
// end-of-frame snapshot. Send the same events through the desktop update loop.
mod ordered_input {
    use super::{key_event_mod, run_app_frame_with_mods};
    use crate::{EditSpot, SheetApp, audit_history_tests::{num, open}, test_env::TestEnv};
    use eframe::egui::{self, Event, Key, Modifiers, PointerButton, Pos2};
    use sheetcore::{Cell, Value, Workbook, xlsx};
    use std::{path::PathBuf, time::{Duration, Instant}};

    fn ctrl() -> Modifiers {
        Modifiers::CTRL | Modifiers::COMMAND
    }

    fn press(key: Key, modifiers: Modifiers) -> Vec<Event> {
        vec![key_event_mod(key, true, modifiers), key_event_mod(key, false, modifiers)]
    }

    fn typed(key: Key, text: &str) -> Vec<Event> {
        let mut events = press(key, Modifiers::NONE);
        events.insert(1, Event::Text(text.into()));
        events
    }

    fn pointer(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton { pos, pressed, button: PointerButton::Primary, modifiers: Modifiers::NONE }
    }

    fn formula(text: &str) -> Cell {
        Cell { value: Value::Empty, formula: Some(text.into()) }
    }

    struct Session {
        app: Box<SheetApp>,
        ctx: egui::Context,
        path: PathBuf,
    }

    impl Session {
        fn new(env: &TestEnv, name: &str, setup: impl FnOnce(&mut Workbook)) -> Self {
            let path = env.path(name).with_extension("xlsx");
            let mut book = Workbook::new_blank();
            setup(&mut book);
            xlsx::save_atomic(&path, &book).unwrap();
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            ctx.enable_accesskit();
            let mut app = open(&path, "测试人");
            assert!(app.net.is_none());
            app.workspace.has_open_workbook = true;
            app.workspace.show_start = false;
            app.app.autosave = false;
            app.app.prefs.autorecover = false;
            app.app.prefs.backup_enabled = false;
            app.app.prefs.name_onboarded = true;
            app.app.prefs.user_name = "测试人".into();
            app.doc.collab.auto_share = false;
            let mut ui = Self { app, ctx, path };
            for _ in 0..4 {
                ui.send(vec![]);
            }
            ui
        }

        fn frame(&mut self, events: Vec<Event>, end: Modifiers) {
            let _ = run_app_frame_with_mods(&mut self.app, &self.ctx, events, end);
        }

        fn send(&mut self, events: Vec<Event>) {
            self.frame(events, Modifiers::NONE);
        }

        fn chord(&mut self, key: Key) {
            self.frame(press(key, ctrl()), ctrl());
        }

        fn draft(&self) -> Option<(EditSpot, &str)> {
            self.app.editing.as_ref().map(|e| (e.spot, e.buf.as_str()))
        }

        fn cell(&self, row: u32, col: u32) -> Pos2 {
            let hit = self.app.interaction.last_grid_hit.as_ref().expect("visible sheet");
            let s = self.app.wb.sheet(0);
            hit.rect.min + hit.header + egui::vec2(s.cols.pos(col) + 12.0, s.rows.pos(row) + 9.0)
        }

        fn click(&mut self, pos: Pos2) {
            self.send(vec![Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                self.send(vec![Event::PointerMoved(pos), pointer(pos, pressed)]);
            }
        }

        fn click_bar(&mut self) {
            let output = run_app_frame_with_mods(&mut self.app, &self.ctx, vec![], Modifiers::NONE);
            let tree = output.platform_output.accesskit_update.unwrap();
            let bounds = tree.nodes.iter().find(|(_, n)| n.label() == Some("编辑栏"))
                .and_then(|(_, n)| n.bounds()).expect("formula bar");
            self.click(egui::pos2(
                ((bounds.x0 + bounds.x1) / 2.0) as f32,
                ((bounds.y0 + bounds.y1) / 2.0) as f32,
            ));
        }

        fn edit_b2(&mut self, spot: EditSpot, select_range: bool) {
            self.click(self.cell(1, 1));
            if select_range {
                for _ in 0..2 {
                    self.frame(press(Key::ArrowDown, Modifiers::SHIFT), Modifiers::SHIFT);
                }
                self.send(vec![]);
                assert_eq!((self.app.sel, self.app.sel_end), ((1, 1), (3, 1)));
            }
            if spot == EditSpot::FormulaBar {
                self.click_bar();
                self.chord(Key::A);
            }
            self.send(typed(Key::Num2, "2"));
            assert_eq!(self.draft(), Some((spot, "2")));
        }

        // Never retry Ctrl+S here. A second save would mask a lost shortcut.
        fn reopen_after_save(&mut self) -> Workbook {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                self.send(vec![]);
                if !self.app.has_pending_save() && !self.app.tasks.save_after_recalc
                    && !self.app.tasks.recalc_pending() && self.app.doc.calc.bg_recalc_rx.is_none()
                {
                    break;
                }
                assert!(Instant::now() < deadline, "save timeout: {}", self.app.status);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(self.app.editing.is_none() && !self.app.wb.dirty, "{}", self.app.status);
            assert_eq!(self.app.wb.path.as_deref(), Some(self.path.as_path()));
            xlsx::load(&self.path).unwrap()
        }

        fn save_and_reopen(&mut self) -> Workbook {
            self.chord(Key::S);
            self.reopen_after_save()
        }
    }

    fn amounts(book: &mut Workbook) {
        for (row, col, value) in [(1, 0, 983.0), (1, 1, 610.0), (1, 2, 752.0), (2, 1, 311.0), (3, 1, 488.0)] {
            book.sheet_mut(0).set(row, col, num(value));
        }
    }

    fn b2_to_b4(book: &Workbook) -> [Value; 3] {
        [1, 2, 3].map(|r| book.sheet(0).value(r, 1))
    }

    #[test]
    fn enter_uses_its_own_ctrl_before_save_or_release() {
        let env = TestEnv::new("enter-modifiers");
        env.sc("SC_AUTO_SHARE", "0");
        for spot in [EditSpot::FormulaBar, EditSpot::Grid] {
            for (fill, same_frame_save) in [(false, true), (true, false), (false, false)] {
                let name = format!("{spot:?}-{fill}-{same_frame_save}");
                let mut ui = Session::new(&env, &name, amounts);
                ui.edit_b2(spot, true);
                ui.send(typed(Key::Num4, "4"));
                let mut events = press(Key::Enter, if fill { ctrl() } else { Modifiers::NONE });
                if same_frame_save {
                    events.extend(press(Key::S, ctrl()));
                }
                ui.frame(events, if fill { Modifiers::NONE } else { ctrl() });
                ui.send(vec![]);
                let disk = if same_frame_save { ui.reopen_after_save() } else { ui.save_and_reopen() };
                let expected = if fill { [24.0; 3] } else { [24.0, 311.0, 488.0] };
                assert_eq!(b2_to_b4(&disk), expected.map(Value::Number), "{name}");
                assert_eq!(ui.app.undo.depth(), (1, 0));
                ui.chord(Key::Z);
                assert_eq!(b2_to_b4(&ui.app.wb), [610.0, 311.0, 488.0].map(Value::Number));
            }
        }
    }

    #[test]
    fn letter_y_and_repeat_delete_use_trigger_modifiers() {
        let env = TestEnv::new("y-repeat-delete");
        env.sc("SC_AUTO_SHARE", "0");
        for (command, end_ctrl) in [(false, false), (false, true), (true, true), (true, false)] {
            let name = format!("repeat-{command}-{end_ctrl}");
            let mut ui = Session::new(&env, &name, |book| {
                for r in 0..6 {
                    book.sheet_mut(0).set(r, 2, num(100.0 * f64::from(r + 1)));
                }
            });
            ui.click(ui.cell(1, 0));
            ui.app.ribbon_action("DeleteRow", &ui.ctx);
            ui.click(ui.cell(2, 0));
            assert_eq!(ui.app.sel, (2, 0));
            assert_eq!(ui.app.wb.sheet(0).value(2, 2), Value::Number(400.0));
            assert_eq!(ui.app.undo.depth(), (1, 0));
            let events = if command { press(Key::Y, ctrl()) } else { typed(Key::Y, "y") };
            ui.frame(events, if end_ctrl { ctrl() } else { Modifiers::NONE });
            ui.send(vec![]);
            assert_eq!(ui.draft(), (!command).then_some((EditSpot::Grid, "y")), "{name}");
            assert_eq!(ui.app.undo.depth(), (if command { 2 } else { 1 }, 0));
            let disk = ui.save_and_reopen();
            assert_eq!(disk.sheet(0).value(2, 2), Value::Number(if command { 500.0 } else { 400.0 }), "{name}");
            assert_eq!(disk.sheet(0).value(2, 0), if command { Value::Empty } else { Value::text("y") });
            assert_eq!(ui.app.undo.depth(), (2, 0));
        }
    }

    #[test]
    fn delete_and_fill_never_borrow_a_later_ctrl_press() {
        let env = TestEnv::new("delete-fill-trigger");
        env.sc("SC_AUTO_SHARE", "0");
        for key in [Key::Minus, Key::D, Key::R] {
            for shortcut in [false, true] {
                let name = format!("{key:?}-{shortcut}");
                let mut ui = Session::new(&env, &name, amounts);
                ui.click(ui.cell(1, 1));
                let (target, saved) = match key {
                    Key::Minus => {
                        assert!(ui.app.select_axis_header(1, false, false, false));
                        ((1, 1), 311.0)
                    }
                    Key::D => {
                        ui.frame(press(Key::ArrowDown, Modifiers::SHIFT), Modifiers::SHIFT);
                        ((2, 1), 610.0)
                    }
                    _ => {
                        ui.frame(press(Key::ArrowRight, Modifiers::SHIFT), Modifiers::SHIFT);
                        ((1, 2), 610.0)
                    }
                };
                ui.send(vec![]);
                let text = match key { Key::Minus => "-", Key::R => "r", _ => "d" };
                let events = if shortcut { press(key, ctrl()) } else { typed(key, text) };
                ui.frame(events, if shortcut { Modifiers::NONE } else { ctrl() });
                ui.send(vec![]);
                assert_eq!(ui.draft(), (!shortcut).then_some((EditSpot::Grid, text)), "{name}");
                assert_eq!(ui.app.undo.depth(), (usize::from(shortcut), 0), "{name}");
                if !shortcut {
                    ui.send(press(Key::Escape, Modifiers::NONE));
                }
                let disk = ui.save_and_reopen();
                if shortcut {
                    assert_eq!(disk.sheet(0).value(target.0, target.1), Value::Number(saved), "{name}");
                } else {
                    assert_eq!(b2_to_b4(&disk), [610.0, 311.0, 488.0].map(Value::Number), "{name}");
                    assert_eq!(disk.sheet(0).value(1, 2), Value::Number(752.0), "{name}");
                }
            }
        }
    }

    #[test]
    fn keytip_repeat_stops_at_release_and_a_new_press_starts_typing() {
        let env = TestEnv::new("keytip-repeat");
        env.sc("SC_AUTO_SHARE", "0");
        let mut ui = Session::new(&env, "held", with_total);
        ui.frame(vec![], Modifiers::ALT);
        let mut events = typed(Key::H, "h");
        events.extend([key_event_mod(Key::B, true, Modifiers::NONE), Event::Text("b".into())]);
        ui.send(events);
        assert!(!ui.app.chrome.keytips);
        assert_eq!(ui.draft(), None);
        let mut repeated = key_event_mod(Key::B, true, Modifiers::NONE);
        if let Event::Key { repeat, .. } = &mut repeated {
            *repeat = true;
        }
        ui.send(vec![repeated.clone(), Event::Text("b".into())]);
        assert_eq!(ui.draft(), None);
        assert_eq!(ui.app.undo.depth(), (1, 0));
        let mut events = vec![repeated, Event::Text("b".into()), key_event_mod(Key::B, false, Modifiers::NONE)];
        events.extend(typed(Key::B, "b"));
        ui.send(events);
        assert_eq!(ui.draft(), Some((EditSpot::Grid, "b")));
        ui.send(press(Key::Escape, Modifiers::NONE));
        let disk = ui.save_and_reopen();
        assert_eq!(disk.sheet(0).value(0, 0), Value::Number(55.0));
        assert_eq!(ui.app.undo.depth(), (1, 0));
    }

    #[test]
    fn cancelled_candidate_never_replaces_the_original_value() {
        use egui::ImeEvent;
        let env = TestEnv::new("ordered-cancelled-candidate");
        env.sc("SC_AUTO_SHARE", "0");
        for mode in ["backspace", "escape", "disabled", "commit-after-escape"] {
            let mut ui = Session::new(&env, &format!("cancel-{mode}"), with_total);
            ui.send(vec![Event::Ime(ImeEvent::Enabled), Event::Ime(ImeEvent::Preedit("shui".into()))]);
            assert!(ui.app.editing.as_ref().unwrap().ime_composing);
            let mut input = Vec::new();
            match mode {
                "backspace" => {
                    input.extend(press(Key::Backspace, Modifiers::NONE));
                    input.push(Event::Ime(ImeEvent::Preedit("shu".into())));
                }
                "disabled" => input.push(Event::Ime(ImeEvent::Disabled)),
                _ => {
                    input.push(Event::Ime(ImeEvent::Preedit(String::new())));
                    input.extend(press(Key::Escape, Modifiers::NONE));
                }
            }
            ui.send(input);
            if mode == "commit-after-escape" {
                ui.send(vec![Event::Ime(ImeEvent::Commit("税".into()))]);
                ui.send(vec![]);
                assert_eq!(ui.draft(), Some((EditSpot::Grid, "税")));
            }
            ui.click(ui.cell(2, 2));
            assert_eq!(ui.app.sel, (2, 2), "{mode}");
            assert_eq!(ui.draft(), None, "{mode}");
            let real_edit = mode == "commit-after-escape";
            assert_eq!(ui.app.undo.depth(), (usize::from(real_edit), 0), "{mode}");
            let disk = ui.save_and_reopen();
            assert_eq!(disk.sheet(0).value(0, 0),
                if real_edit { Value::text("税") } else { Value::Number(55.0) }, "{mode}");
            assert_eq!(disk.sheet(0).value(2, 2), Value::Empty);
        }
    }

    #[test]
    fn grid_click_cancels_only_an_uncommitted_idle_candidate() {
        use egui::ImeEvent;
        let env = TestEnv::new("ordered-candidate");
        env.sc("SC_AUTO_SHARE", "0");
        for mode in ["idle", "prefix", "committed"] {
            let mut ui = Session::new(&env, &format!("candidate-{mode}"), with_total);
            if mode == "prefix" {
                ui.send(vec![Event::Text("12".into())]);
                ui.send(vec![]);
            }
            ui.send(vec![Event::Ime(ImeEvent::Enabled), Event::Ime(ImeEvent::Preedit("shui".into()))]);
            assert!(ui.app.editing.as_ref().unwrap().ime_composing);
            if mode == "committed" {
                ui.send(vec![Event::Ime(ImeEvent::Commit("税".into()))]);
                ui.send(vec![Event::Ime(ImeEvent::Enabled), Event::Ime(ImeEvent::Preedit("jin".into()))]);
            }
            ui.click(ui.cell(2, 2));
            if mode == "idle" {
                assert_eq!(ui.draft(), None);
                assert_eq!(ui.app.sel, (2, 2));
            } else {
                assert_eq!(ui.app.sel, (0, 0));
                let expected = if mode == "prefix" { "12shui" } else { "税jin" };
                assert_eq!(ui.draft(), Some((EditSpot::Grid, expected)));
                ui.send(vec![Event::Ime(ImeEvent::Commit("金".into()))]);
                assert_eq!(ui.draft(), Some((EditSpot::Grid, if mode == "prefix" { "12金" } else { "税金" })));
                ui.send(press(Key::Escape, Modifiers::NONE));
            }
            assert_eq!(ui.app.undo.depth(), (0, 0));
            assert_eq!(ui.app.wb.sheet(0).value(0, 0), Value::Number(55.0));
            assert_eq!(ui.app.wb.sheet(0).value(2, 2), Value::Empty);
        }
    }

    #[test]
    fn validation_and_ime_keep_last_input_on_its_original_cell() {
        use egui::ImeEvent;
        use sheetcore::dv::{DataValidation, DvKind, DvOp, DvStyle};
        let env = TestEnv::new("ordered-commit");
        env.sc("SC_AUTO_SHARE", "0");
        for (ime, click) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut ui = Session::new(&env, &format!("tail-{ime}-{click}"), |book| {
                with_total(book);
                if !ime {
                    book.sheet_mut(0).dv.push(DataValidation {
                        kind: DvKind::Whole, op: DvOp::Between, f1: "1".into(), f2: "99".into(),
                        show_error: true, error_style: DvStyle::Stop,
                        ranges: vec![(0, 0, 0, 0)], ..Default::default()
                    });
                }
            });
            ui.send(vec![Event::Text("12".into())]);
            ui.send(vec![]);
            let mut events = if ime {
                ui.send(vec![Event::Ime(ImeEvent::Enabled), Event::Ime(ImeEvent::Preedit("ren".into()))]);
                assert_eq!(ui.draft(), Some((EditSpot::Grid, "12ren")));
                vec![Event::Ime(ImeEvent::Commit("人".into()))]
            } else {
                typed(Key::Num3, "3")
            };
            let pos = ui.cell(2, 2);
            events.extend(if click {
                vec![Event::PointerMoved(pos), pointer(pos, true)]
            } else {
                press(Key::ArrowRight, Modifiers::NONE)
            });
            ui.send(events);
            assert_eq!(ui.app.sel, (0, 0));
            let expected = if ime { "12人" } else { "123" };
            assert_eq!(ui.draft(), Some((EditSpot::Grid, expected)), "ime={ime} click={click}");
            assert_eq!(ui.app.undo.depth(), (0, 0));
            if click {
                ui.send(vec![pointer(pos, false)]);
            }
            ui.send(vec![]);
            if !ime {
                assert_eq!(ui.app.sel, (0, 0));
                assert!(ui.app.editing.as_ref().unwrap().dv_error.is_some());
                assert_eq!(ui.app.wb.sheet(0).value(0, 0), Value::Number(55.0));
                ui.send(press(Key::Escape, Modifiers::NONE));
            }
            let disk = ui.save_and_reopen();
            assert_eq!(disk.sheet(0).value(0, 0), if ime { Value::text("12人") } else { Value::Number(55.0) });
            assert_eq!(disk.sheet(0).value(2, 2), Value::Empty);
            assert_eq!(disk.sheet(0).dv.len(), usize::from(!ime));
            assert_eq!(ui.app.undo.depth(), (usize::from(ime), 0));
            if ime {
                ui.chord(Key::Z);
                assert_eq!(ui.app.wb.sheet(0).value(0, 0), Value::Number(55.0));
            }
        }
    }

    // winit emits Preedit("", None) before the result on Windows. egui-winit
    // turns that into Disabled and sends a second Disabled after Commit.
    #[test]
    fn windows_commit_order_keeps_the_composed_text_and_the_next_real_enter() {
        use egui::ImeEvent::{Commit, Disabled, Enabled, Preedit};
        let env = TestEnv::new("ordered-windows-ime");
        env.sc("SC_AUTO_SHARE", "0");
        let result = |s: &str| vec![Event::Ime(Disabled), Event::Ime(Commit(s.into())), Event::Ime(Disabled)];
        for spot in [EditSpot::Grid, EditSpot::FormulaBar] {
            for mode in ["enter", "save", "another", "cancel", "cancel-save", "busy"] {
                let mut ui = Session::new(&env, &format!("windows-ime-{spot:?}-{mode}"), amounts);
                ui.edit_b2(spot, false);
                ui.send(typed(Key::Num1, "1"));
                ui.send(vec![Event::Ime(Enabled), Event::Ime(Preedit("ren".into()))]);
                assert_eq!(ui.draft(), Some((spot, "21ren")));
                if mode == "busy" {
                    ui.chord(Key::S);
                    ui.send(vec![]);
                    assert_eq!(ui.draft(), Some((spot, "21ren")));
                    assert!(ui.app.editing.as_ref().unwrap().ime_composing);
                    assert_eq!(ui.app.undo.depth(), (0, 0));
                    assert!(!ui.app.has_pending_save());
                    assert_eq!(xlsx::load(&ui.path).unwrap().sheet(0).value(1, 1), Value::Number(610.0));
                }
                let mut input = result("人");
                let expected = if mode.starts_with("cancel") {
                    input = vec![Event::Ime(Disabled)];
                    "21"
                } else if mode == "another" {
                    input.extend([Event::Ime(Enabled), Event::Ime(Preedit("min".into()))]);
                    ui.send(input);
                    assert_eq!(ui.draft(), Some((spot, "21人min")));
                    input = result("民");
                    "21人民"
                } else {
                    "21人"
                };
                let disk = if mode.ends_with("save") {
                    input.extend(press(Key::S, ctrl()));
                    ui.frame(input, ctrl());
                    ui.reopen_after_save()
                } else {
                    input.extend(press(Key::Enter, Modifiers::NONE));
                    ui.send(input);
                    assert_eq!(ui.draft(), Some((spot, expected)), "{mode} {spot:?}");
                    assert_eq!(ui.app.sel, (1, 1));
                    let mut next = vec![Event::Ime(Disabled)];
                    next.extend(press(Key::Enter, Modifiers::NONE));
                    ui.send(next);
                    ui.send(vec![]);
                    assert_eq!(ui.app.sel, (2, 1), "{mode} {spot:?}");
                    ui.save_and_reopen()
                };
                let value = if mode.starts_with("cancel") { Value::Number(21.0) } else { Value::text(expected) };
                assert_eq!(disk.sheet(0).value(1, 1), value, "{mode} {spot:?}");
                assert_eq!(disk.sheet(0).value(2, 1), Value::Number(311.0));
                assert_eq!(ui.app.undo.depth(), (1, 0));
            }
        }
    }

    #[test]
    fn focus_change_never_saves_marked_text_or_loses_an_actual_ime_result() {
        use egui::ImeEvent::{Commit, Disabled, Enabled, Preedit};
        let env = TestEnv::new("ordered-focus-ime");
        env.sc("SC_AUTO_SHARE", "0");
        for spot in [EditSpot::Grid, EditSpot::FormulaBar] {
            for mode in ["blur", "blur-disable", "disable-blur", "commit-blur", "blur-commit", "later"] {
                let mut ui = Session::new(&env, &format!("focus-{spot:?}-{mode}"), amounts);
                ui.edit_b2(spot, false);
                ui.send(typed(Key::Num1, "1"));
                ui.send(vec![Event::Ime(Enabled), Event::Ime(Preedit("ren".into()))]);
                assert_eq!(ui.draft(), Some((spot, "21ren")));
                let mut events = Vec::new();
                let result = || [Event::Ime(Disabled), Event::Ime(Commit("人".into())), Event::Ime(Disabled)];
                if mode == "disable-blur" {
                    events.push(Event::Ime(Disabled));
                } else if mode == "commit-blur" {
                    events.extend(result());
                }
                events.push(Event::WindowFocused(false));
                if mode == "blur-disable" {
                    events.push(Event::Ime(Disabled));
                } else if mode == "blur-commit" {
                    events.extend(result());
                }
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(1440.0, 900.0))),
                    events, focused: false, ..Default::default()
                };
                let mut frame = eframe::Frame::_new_kittest();
                let _ = ui.ctx.run(raw, |ctx| eframe::App::update(&mut *ui.app, ctx, &mut frame));
                ui.send(vec![Event::WindowFocused(true)]);
                if mode == "later" {
                    ui.send(result().into());
                }
                assert_eq!(ui.app.undo.depth(), (0, 0));
                assert_eq!(ui.app.sel, (1, 1));
                let disk = ui.save_and_reopen();
                let value = if mode.contains("commit") || mode == "later" {
                    Value::text("21人")
                } else {
                    Value::Number(21.0)
                };
                assert_eq!(disk.sheet(0).value(1, 1), value, "{spot:?} {mode}");
                assert_eq!(disk.sheet(0).value(2, 1), Value::Number(311.0));
                assert_eq!(ui.app.undo.depth(), (1, 0));
            }
        }
    }

    #[test]
    fn corrections_and_composition_finish_before_enter_or_save() {
        let env = TestEnv::new("ordered-correction");
        env.sc("SC_AUTO_SHARE", "0");
        for spot in [EditSpot::Grid, EditSpot::FormulaBar] {
            for mode in ["erase", "replace", "commit", "late-disabled"] {
                let mut ui = Session::new(&env, &format!("correction-{spot:?}-{mode}"), amounts);
                ui.edit_b2(spot, false);
                ui.send(typed(Key::Num1, "1"));
                ui.send(vec![]);
                assert_eq!(ui.draft(), Some((spot, "21")));
                let (mut events, value) = match mode {
                    "commit" => {
                        ui.send(vec![
                            Event::Ime(egui::ImeEvent::Enabled),
                            Event::Ime(egui::ImeEvent::Preedit("ren".into())),
                        ]);
                        assert_eq!(ui.draft(), Some((spot, "21ren")));
                        (vec![Event::Ime(egui::ImeEvent::Commit("人".into()))], Value::text("21人"))
                    }
                    "replace" => (press(Key::A, ctrl()), Value::Number(4.0)),
                    "erase" => (press(Key::Backspace, Modifiers::NONE), Value::Number(24.0)),
                    _ => (vec![Event::Ime(egui::ImeEvent::Disabled)], Value::Number(214.0)),
                };
                let disk = if mode == "commit" {
                    events.extend(press(Key::S, ctrl()));
                    ui.frame(events, ctrl());
                    ui.reopen_after_save()
                } else {
                    events.extend(typed(Key::Num4, "4"));
                    let key = if spot == EditSpot::Grid && mode == "late-disabled" {
                        Key::ArrowRight
                    } else {
                        Key::Enter
                    };
                    events.extend(press(key, Modifiers::NONE));
                    ui.send(events);
                    ui.send(vec![]);
                    assert_eq!(ui.draft(), None, "{spot:?} {mode}");
                    ui.save_and_reopen()
                };
                assert_eq!(disk.sheet(0).value(1, 1), value, "{spot:?} {mode}");
                assert_eq!(disk.sheet(0).value(2, 1), Value::Number(311.0));
                assert_eq!(ui.app.undo.depth(), (1, 0));
            }
        }
    }

    #[test]
    fn correction_before_pointer_press_stays_with_the_original_editor() {
        let env = TestEnv::new("ordered-click-correction");
        env.sc("SC_AUTO_SHARE", "0");
        for spot in [EditSpot::Grid, EditSpot::FormulaBar] {
            for replace in [true, false] {
                let mut ui = Session::new(&env, &format!("fix-{spot:?}-{replace}"), amounts);
                ui.edit_b2(spot, false);
                ui.send(typed(Key::Num1, "1"));
                ui.send(vec![]);
                assert_eq!(ui.draft(), Some((spot, "21")));
                let mut events = if replace {
                    press(Key::A, ctrl())
                } else {
                    press(Key::Backspace, Modifiers::NONE)
                };
                events.extend(typed(Key::Num4, "4"));
                let pos = ui.cell(2, 2);
                events.extend([Event::PointerMoved(pos), pointer(pos, true)]);
                ui.send(events);
                ui.send(vec![pointer(pos, false)]);
                ui.send(vec![]);
                let disk = ui.save_and_reopen();
                let expected = Value::Number(if replace { 4.0 } else { 24.0 });
                assert_eq!(disk.sheet(0).value(1, 1), expected, "{spot:?} {replace}");
                assert_eq!(disk.sheet(0).value(2, 1), Value::Number(311.0));
                assert_eq!(disk.sheet(0).value(2, 2), Value::Empty);
                assert_eq!(ui.app.undo.depth(), (1, 0));
            }
        }
    }

    #[test]
    fn formula_pick_consumes_the_next_enter_before_new_cell_text() {
        let env = TestEnv::new("reference-click-enter");
        env.sc("SC_AUTO_SHARE", "0");
        let mut ui = Session::new(&env, "pick", |book| {
            amounts(book);
            book.sheet_mut(0).set(23, 0, num(11.0));
        });
        ui.click(ui.cell(1, 1));
        ui.send(vec![Event::Text("=".into())]);
        ui.send(vec![]);
        let mut events = press(Key::ArrowLeft, Modifiers::NONE);
        events.extend(press(Key::Enter, Modifiers::NONE));
        events.extend(typed(Key::Num4, "4"));
        events.extend(press(Key::S, ctrl()));
        ui.frame(events, ctrl());
        let mut disk = ui.reopen_after_save();
        sheetcore::formula::recalc_all_force(&mut disk);
        assert_eq!(b2_to_b4(&disk), [983.0, 4.0, 488.0].map(Value::Number));
        assert_eq!(disk.sheet(0).get(1, 1).unwrap().formula.as_deref(), Some("=A2"));
        assert_eq!(ui.app.undo.depth(), (2, 0));
    }

    #[test]
    fn consecutive_cells_keep_corrections_and_subsequent_enter_before_save() {
        let env = TestEnv::new("consecutive-cells");
        env.sc("SC_AUTO_SHARE", "0");
        for spot in [EditSpot::Grid, EditSpot::FormulaBar] {
            for second_enter in [false, true] {
                let mut ui = Session::new(&env, &format!("next-{spot:?}-{second_enter}"), amounts);
                ui.edit_b2(spot, false);
                ui.send(typed(Key::Num4, "4"));
                ui.send(vec![]);
                let mut events = press(Key::Enter, Modifiers::NONE);
                events.extend(typed(Key::Num7, "7"));
                events.extend(press(if second_enter { Key::Enter } else { Key::Backspace }, Modifiers::NONE));
                events.extend(typed(Key::Num4, "4"));
                events.extend(press(Key::S, ctrl()));
                ui.frame(events, ctrl());
                let disk = ui.reopen_after_save();
                let expected = if second_enter { [24.0, 7.0, 4.0] } else { [24.0, 4.0, 488.0] };
                assert_eq!(b2_to_b4(&disk), expected.map(Value::Number), "{spot:?} {second_enter}");
                assert_eq!(ui.app.undo.depth(), (2 + usize::from(second_enter), 0));
            }
        }
    }

    #[test]
    fn caret_moves_before_a_click_or_save_and_inactive_last_batch_is_not_truncated() {
        let env = TestEnv::new("ordered-caret");
        env.sc("SC_AUTO_SHARE", "0");
        for name in ["home", "left", "inactive"] {
            let mut ui = Session::new(&env, name, |book| {
                amounts(book);
                book.sheet_mut(0).set(1, 1, num(21.0));
            });
            ui.click(ui.cell(1, 1));
            let (mut disk, expected) = match name {
                "left" => {
                    ui.send(press(Key::F2, Modifiers::NONE));
                    ui.send(vec![]);
                    let mut events = press(Key::ArrowLeft, Modifiers::NONE);
                    events.extend(typed(Key::Num4, "4"));
                    events.extend(press(Key::S, ctrl()));
                    ui.frame(events, ctrl());
                    (ui.reopen_after_save(), 241.0)
                }
                "home" => {
                    ui.send(vec![Event::Text("21".into())]);
                    ui.send(vec![]);
                    let mut events = press(Key::Home, Modifiers::NONE);
                    events.extend(typed(Key::Num4, "4"));
                    let pos = ui.cell(2, 2);
                    events.extend([Event::PointerMoved(pos), pointer(pos, true)]);
                    ui.send(events);
                    ui.send(vec![pointer(pos, false)]);
                    (ui.save_and_reopen(), 421.0)
                }
                _ => {
                    ui.send(vec![Event::Text("12".into())]);
                    ui.send(vec![]);
                    let mut events = typed(Key::Num3, "3");
                    events.extend(press(Key::ArrowRight, Modifiers::NONE));
                    let raw = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(1440.0, 900.0))),
                        events, focused: false, ..Default::default()
                    };
                    let mut frame = eframe::Frame::_new_kittest();
                    let _ = ui.ctx.run(raw, |ctx| eframe::App::update(&mut *ui.app, ctx, &mut frame));
                    (ui.save_and_reopen(), 123.0)
                }
            };
            sheetcore::formula::recalc_all_force(&mut disk);
            assert_eq!(b2_to_b4(&disk), [expected, 311.0, 488.0].map(Value::Number), "{name}");
            assert_eq!(ui.app.undo.depth(), (1, 0));
        }
    }

    #[test]
    fn save_after_next_input_in_the_same_frame_includes_both_edits() {
        let env = TestEnv::new("ordered-next-save");
        env.sc("SC_AUTO_SHARE", "0");
        for spot in [EditSpot::Grid, EditSpot::FormulaBar] {
            let mut ui = Session::new(&env, &format!("next-save-{spot:?}"), amounts);
            ui.edit_b2(spot, false);
            let mut events = typed(Key::Num4, "4");
            events.extend(press(Key::Enter, Modifiers::NONE));
            events.extend(typed(Key::Num7, "7"));
            events.extend(press(Key::S, ctrl()));
            ui.frame(events, ctrl());
            let disk = ui.reopen_after_save();
            assert_eq!(b2_to_b4(&disk), [24.0, 7.0, 488.0].map(Value::Number), "{spot:?}");
            assert_eq!(ui.app.undo.depth(), (2, 0));
            ui.chord(Key::Z);
            assert_eq!(b2_to_b4(&ui.app.wb), [24.0, 311.0, 488.0].map(Value::Number));
            ui.chord(Key::Z);
            assert_eq!(b2_to_b4(&ui.app.wb), [610.0, 311.0, 488.0].map(Value::Number));
        }
    }

    fn with_total(book: &mut Workbook) {
        book.sheet_mut(0).set(0, 0, num(55.0));
        book.sheet_mut(0).set(0, 1, formula("=SUM(A1)*10"));
    }

    #[test]
    fn last_digit_precedes_arrow_or_grid_click() {
        let env = TestEnv::new("last-grid-digit");
        env.sc("SC_AUTO_SHARE", "0");
        for click in [false, true] {
            for together in [false, true] {
                let name = format!("last-{click}-{together}");
                let mut ui = Session::new(&env, &name, with_total);
                ui.send(typed(Key::Num1, "1"));
                ui.send(typed(Key::Num2, "2"));
                assert_eq!(ui.draft(), Some((EditSpot::Grid, "12")));
                let pos = ui.cell(2, 2);
                let mut events = typed(Key::Num3, "3");
                if !together {
                    ui.send(std::mem::take(&mut events));
                }
                if click {
                    events.extend([Event::PointerMoved(pos), pointer(pos, true)]);
                    ui.send(events);
                    ui.send(vec![pointer(pos, false)]);
                } else {
                    events.extend(press(Key::ArrowRight, Modifiers::NONE));
                    ui.send(events);
                }
                ui.send(vec![]);
                assert_eq!(ui.app.sel, if click { (2, 2) } else { (0, 1) });
                assert_eq!(ui.draft(), None);
                assert_eq!(ui.app.undo.depth(), (1, 0));
                let mut disk = ui.save_and_reopen();
                assert_eq!(disk.sheet(0).value(0, 0), Value::Number(123.0), "{name}");
                sheetcore::formula::recalc_all_force(&mut disk);
                assert_eq!(disk.sheet(0).value(0, 1), Value::Number(1230.0));
                ui.chord(Key::Z);
                assert_eq!(ui.app.wb.sheet(0).value(0, 0), Value::Number(55.0));
            }
        }
    }

    #[test]
    fn cell_reference_beats_stale_formula_completion() {
        let env = TestEnv::new("formula-helper-tail");
        env.sc("SC_AUTO_SHARE", "0");
        for spot in [EditSpot::Grid, EditSpot::FormulaBar] {
            for (key, together) in [(Key::Enter, false), (Key::Enter, true), (Key::Tab, true)] {
                let name = format!("ref-{spot:?}-{key:?}-{together}");
                let mut ui = Session::new(&env, &name, |book| {
                    book.sheet_mut(0).set(0, 0, num(825.0));
                    book.sheet_mut(0).set(8, 5, formula("=F8*2"));
                });
                ui.click(ui.cell(7, 5));
                if spot == EditSpot::FormulaBar {
                    ui.click_bar();
                }
                ui.send(vec![Event::Text("=".into())]);
                ui.send(vec![]);
                ui.send(typed(Key::A, "a"));
                ui.send(vec![]);
                assert_eq!(ui.draft(), Some((spot, "=a")));
                let mut events = typed(Key::Num1, "1");
                if !together {
                    ui.send(std::mem::take(&mut events));
                }
                events.extend(press(key, Modifiers::NONE));
                ui.send(events);
                ui.send(vec![]);
                assert_eq!(ui.draft(), None, "{name}");
                let mut disk = ui.save_and_reopen();
                assert_eq!(ui.app.undo.depth(), (1, 0));
                assert!(disk.sheet(0).formula_of(7, 5).is_some_and(|f| f.eq_ignore_ascii_case("=A1")));
                sheetcore::formula::recalc_all_force(&mut disk);
                assert_eq!(disk.sheet(0).value(7, 5), Value::Number(825.0), "{name}");
                assert_eq!(disk.sheet(0).value(8, 5), Value::Number(1650.0));
            }
        }
    }

    #[test]
    fn ribbon_keytips_consume_their_own_letters() {
        let env = TestEnv::new("keytips-hb");
        env.sc("SC_AUTO_SHARE", "0");
        for (together, text, gap) in [
            (false, false, true), (false, true, true), (true, true, true),
            (false, true, false), (true, true, false),
        ] {
            let name = format!("tips-{together}-{text}-{gap}");
            let mut ui = Session::new(&env, &name, with_total);
            ui.frame(vec![], Modifiers::ALT);
            if gap {
                ui.send(vec![]);
                assert!(ui.app.chrome.keytips);
            }
            let letter = |key, s| if text { typed(key, s) } else { press(key, Modifiers::NONE) };
            let mut events = letter(Key::H, "h");
            if !gap {
                events.insert(0, Event::Ime(egui::ImeEvent::Disabled));
            }
            if !together {
                ui.send(std::mem::take(&mut events));
                assert_eq!(ui.draft(), None);
            }
            events.extend(letter(Key::B, "b"));
            ui.send(events);
            ui.send(vec![]);
            assert_eq!(ui.draft(), None, "{name}");
            assert!(!ui.app.chrome.keytips);
            let mut disk = ui.save_and_reopen();
            let bottom = sheetcore::style::BorderSide::Bottom.idx();
            assert_ne!(disk.styles.get(disk.sheet(0).style_of(0, 0)).border[bottom].style, 0);
            assert_eq!(ui.app.undo.depth(), (1, 0));
            sheetcore::formula::recalc_all_force(&mut disk);
            assert_eq!(disk.sheet(0).value(0, 0), Value::Number(55.0));
            assert_eq!(disk.sheet(0).value(0, 1), Value::Number(550.0));
            ui.send(typed(Key::H, "h"));
            assert_eq!(ui.draft(), Some((EditSpot::Grid, "h")));
            ui.send(press(Key::Escape, Modifiers::NONE));
        }
    }

    #[test]
    fn bar_text_before_navigation_or_escape_is_not_replayed() {
        let env = TestEnv::new("bar-no-replay");
        env.sc("SC_AUTO_SHARE", "0");
        for (key, modifiers, target) in [
            (Key::Enter, Modifiers::NONE, (2, 1)),
            (Key::Tab, Modifiers::NONE, (1, 2)),
            (Key::Tab, Modifiers::SHIFT, (1, 0)),
            (Key::Escape, Modifiers::NONE, (1, 1)),
        ] {
            let name = format!("tail-{key:?}-{}", modifiers.shift);
            let mut ui = Session::new(&env, &name, amounts);
            ui.edit_b2(EditSpot::FormulaBar, false);
            let mut events = typed(Key::Num4, "4");
            events.extend(press(key, modifiers));
            ui.frame(events, modifiers);
            ui.send(vec![]);
            assert_eq!(ui.app.sel, target, "{name}");
            assert_eq!(ui.draft(), None, "{name}");
            let disk = ui.save_and_reopen();
            let canceled = key == Key::Escape;
            assert_eq!(ui.app.undo.depth(), (usize::from(!canceled), 0));
            assert_eq!(disk.sheet(0).value(1, 1), Value::Number(if canceled { 610.0 } else { 24.0 }));
            for (row, col, value) in [(1, 0, 983.0), (1, 2, 752.0), (2, 1, 311.0)] {
                assert_eq!(disk.sheet(0).value(row, col), Value::Number(value), "{name}");
            }
        }
    }

    #[test]
    fn bar_keeps_real_next_cell_input_after_enter() {
        let env = TestEnv::new("bar-next-cell");
        env.sc("SC_AUTO_SHARE", "0");
        for (spot, together, digit) in [
            (EditSpot::FormulaBar, false, 7), (EditSpot::FormulaBar, true, 7),
            (EditSpot::FormulaBar, true, 4), (EditSpot::Grid, true, 4),
        ] {
            let mut ui = Session::new(&env, &format!("next-{spot:?}-{together}-{digit}"), amounts);
            ui.edit_b2(spot, false);
            let mut events = typed(Key::Num4, "4");
            events.extend(press(Key::Enter, Modifiers::NONE));
            if !together {
                ui.send(std::mem::take(&mut events));
            }
            let (key, text) = if digit == 7 { (Key::Num7, "7") } else { (Key::Num4, "4") };
            events.extend(typed(key, text));
            ui.send(events);
            ui.send(vec![]);
            assert_eq!(ui.app.sel, (2, 1));
            assert_eq!(ui.draft(), Some((EditSpot::Grid, text)), "{spot:?}");
            assert_eq!(ui.app.undo.depth(), (1, 0));
            let disk = ui.save_and_reopen();
            assert_eq!(b2_to_b4(&disk), [24.0, f64::from(digit), 488.0].map(Value::Number));
            assert_eq!(ui.app.undo.depth(), (2, 0));
            ui.chord(Key::Z);
            assert_eq!(b2_to_b4(&ui.app.wb), [24.0, 311.0, 488.0].map(Value::Number));
        }
    }
}

fn shape_contains_text(shape: &egui::Shape, needle: &str) -> bool {
    match shape {
        egui::Shape::Text(t) => t.galley.text().contains(needle),
        egui::Shape::Vec(vs) => vs.iter().any(|s| shape_contains_text(s, needle)),
        _ => false,
    }
}

fn has_rendered_substr(out: &egui::FullOutput, needle: &str) -> bool {
    out.shapes
        .iter()
        .any(|s| shape_contains_text(&s.shape, needle))
}

fn count_filled_rects_with_colors(
    out: &egui::FullOutput,
    colors: &[egui::Color32],
) -> usize {
    fn walk(sh: &egui::Shape, colors: &[egui::Color32]) -> usize {
        match sh {
            egui::Shape::Rect(r) if colors.contains(&r.fill) => 1,
            egui::Shape::Vec(vs) => vs.iter().map(|s| walk(s, colors)).sum(),
            _ => 0,
        }
    }
    out.shapes.iter().map(|cs| walk(&cs.shape, colors)).sum()
}

fn find_galley_top_y(out: &egui::FullOutput, needle: &str) -> Option<f32> {
    fn walk(sh: &egui::Shape, needle: &str) -> Option<f32> {
        match sh {
            egui::Shape::Text(t) if t.galley.text().contains(needle) => Some(t.pos.y),
            egui::Shape::Vec(vs) => vs.iter().find_map(|s| walk(s, needle)),
            _ => None,
        }
    }
    out.shapes.iter().find_map(|cs| walk(&cs.shape, needle))
}

#[test]
fn perf_typing_comment_editor_and_sidebar_reply_drain_events_and_preserve_shortcuts() {
    use sheetcore::model::CellRef;
    use sheetcore::notes::Note;

    let _env = crate::test_env::TestEnv::new("perf-typing-comment-drain");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.prefs.name_onboarded = true;
    app.wb.dirty = true;
    {
        let sh = app.wb.sheet_mut(0);
        sh.notes.insert(
            CellRef::new(0, 0),
            Note {
                r: 0,
                c: 0,
                text: "首行批注\n第二行".into(),
                author: "审阅甲".into(),
            },
        );
        sh.notes.insert(
            CellRef::new(0, 1),
            Note {
                r: 0,
                c: 1,
                text: "B1第二条批注".into(),
                author: "审阅乙".into(),
            },
        );
    }

    for _ in 0..3 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }

    // 1) 打开 A1 批注弹窗并稳定焦点到正文多行框
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.open_note_editor(Some(&ctx));
    let te_id = crate::note_editor_dialog::note_editor_text_id(0, 0, 0);
    for _ in 0..3 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }
    assert!(
        ctx.memory(|m| m.has_focus(te_id)),
        "打开批注编辑器后正文多行框必须稳定持焦"
    );

    // 2) ASCII 键入 + KeyUp：不得触发 0ms 级联重绘风暴，阅读辅助条同帧刷新计数，且未变更帧命中记忆化 layouter 与布局缓存
    let out_a = run_app_frame(
        &mut app,
        &ctx,
        vec![key_event(Key::A, true), egui::Event::Text("a".into())],
    );
    assert!(
        app.dialogs
            .note
            .note_edit
            .as_ref()
            .is_some_and(|(_, _, t)| t.ends_with('a')),
        "批注正文应即时追加字符 a"
    );
    assert!(
        has_rendered_substr(&out_a, "共 2 行 · 9 字"),
        "批注阅读辅助条必须在键入当帧同步刷新为最新字数（9 字），不得滞后 1 帧"
    );
    assert!(app.app.last_typing_input.is_some());
    assert!(
        !out_a.viewport_output[&egui::ViewportId::ROOT]
            .repaint_delay
            .is_zero(),
        "批注正文 ASCII KeyDown 不得触发 0ms 级联重绘风暴; delay={:?}",
        out_a.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    );

    let layout_builds_after_a = app.dialogs.note.note_editor_ui.layout_cache_builds;
    let galley_hits_before_up = app.dialogs.note.note_editor_ui.galley_cache_hits;
    let out_a_up = run_app_frame(&mut app, &ctx, vec![key_event(Key::A, false)]);
    assert!(
        !out_a_up.viewport_output[&egui::ViewportId::ROOT]
            .repaint_delay
            .is_zero(),
        "批注正文 KeyUp 松键帧不得触发 0ms 级联重绘风暴; delay={:?}",
        out_a_up.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    );
    assert!(
        app.dialogs.note.note_editor_ui.galley_cache_hits > galley_hits_before_up,
        "文本未变帧应命中批注正文记忆化 layouter 缓存"
    );
    assert_eq!(
        app.dialogs.note.note_editor_ui.layout_cache_builds, layout_builds_after_a,
        "正文键入后已在当帧刷新布局缓存，KeyUp 未变帧必须直接命中缓存"
    );

    // 2b) FontAtlas 重建（set_fonts 变更字体定义）必须立即失效 CachedNoteGalley，杜绝过期图集 UV / 缺字豆腐块
    let galley_hits_before_fonts = app.dialogs.note.note_editor_ui.galley_cache_hits;
    let mut definitions = ctx.fonts(|fonts| fonts.lock().fonts.definitions().clone());
    let prop_family = definitions.families[&egui::FontFamily::Proportional].clone();
    definitions.families.insert(
        egui::FontFamily::Name("note-galley-atlas-bump".into()),
        prop_family,
    );
    ctx.set_fonts(definitions);
    let _ = run_app_frame(&mut app, &ctx, vec![]);
    assert_eq!(
        app.dialogs.note.note_editor_ui.galley_cache_hits, galley_hits_before_fonts,
        "ctx.set_fonts 重建字体图集后 CachedNoteGalley 必须失效重建，不得命中过期缓存"
    );
    let hits_after_rebuild = app.dialogs.note.note_editor_ui.galley_cache_hits;
    let _ = run_app_frame(&mut app, &ctx, vec![]);
    assert!(
        app.dialogs.note.note_editor_ui.galley_cache_hits > hits_after_rebuild,
        "字体图集重建后的下一帧应恢复命中新图集的 CachedNoteGalley"
    );

    // 3) 中文 IME Preedit + Commit + Disabled + KeyUp：均不得触发 0ms 级联重绘风暴
    let out_preedit = run_app_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Preedit("zh".into())),
        ],
    );
    assert!(
        !out_preedit.viewport_output[&egui::ViewportId::ROOT]
            .repaint_delay
            .is_zero(),
        "批注正文中文 IME Preedit 帧不得触发 0ms 级联重绘风暴; delay={:?}",
        out_preedit.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    );

    let out_commit = run_app_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::Ime(egui::ImeEvent::Preedit(String::new())),
            egui::Event::Ime(egui::ImeEvent::Commit("中".into())),
            egui::Event::Ime(egui::ImeEvent::Disabled),
            key_event(Key::Space, false),
        ],
    );
    assert!(
        app.dialogs
            .note
            .note_edit
            .as_ref()
            .is_some_and(|(_, _, t)| t.ends_with("a中")),
        "批注正文中文 IME 上屏必须干净落字为 a中"
    );
    assert!(
        has_rendered_substr(&out_commit, "共 2 行 · 10 字"),
        "中文 IME 上屏同帧阅读辅助条必须立即刷新为 10 字，不得滞留旧计数"
    );
    assert!(
        !out_commit.viewport_output[&egui::ViewportId::ROOT]
            .repaint_delay
            .is_zero(),
        "批注正文中文 IME Commit+KeyUp 不得触发 0ms 级联重绘风暴; delay={:?}",
        out_commit.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    );

    // 4) 批注编辑期间后台外部链接轮询必须暂停，不得在打字时触发后台探测/wb.clone
    app.wb.links.push(sheetcore::xlinks::ExternalBook {
        index: 1,
        target: "Z:\\nonexistent_dir\\ext.xlsx".into(),
        ..Default::default()
    });
    app.app.xlink_last_check = None;
    app.poll_auto_xlinks(&ctx);
    assert!(
        app.app.xlink_bg_rx.is_none(),
        "批注编辑期间 poll_auto_xlinks 必须暂停后台探测"
    );
    app.wb.links.clear();

    // 5) 对话框快捷键与 Tab 焦点遍历必须完整保留
    let out_tab = run_app_frame(&mut app, &ctx, vec![key_event(Key::Tab, true)]);
    assert_eq!(
        out_tab.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        std::time::Duration::ZERO,
        "批注弹窗内按 Tab 必须保留事件以驱动焦点遍历重绘"
    );
    ctx.memory_mut(|m| m.request_focus(te_id));
    for _ in 0..2 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }

    let ctrl = egui::Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let len_before_stamp = app.dialogs.note.note_edit.as_ref().unwrap().2.len();
    let _ = run_app_frame_with_mods(
        &mut app,
        &ctx,
        vec![key_event_mod(Key::Semicolon, true, ctrl)],
        ctrl,
    );
    assert!(
        app.dialogs.note.note_edit.as_ref().unwrap().2.len() > len_before_stamp,
        "Ctrl+; 必须继续支持在批注内插入时间戳"
    );

    let _ = run_app_frame_with_mods(&mut app, &ctx, vec![key_event_mod(Key::F, true, ctrl)], ctrl);
    assert!(
        app.dialogs.note.note_editor_ui.find_open,
        "Ctrl+F 必须继续支持打开批注内查找条"
    );
    // 在查找输入框内经 IME 上屏（同帧含 KeyUp）必须触发重绘刷新 1/1 徽章，且按 Enter 不被事件清理吞掉
    for _ in 0..3 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }
    let out_find_ime = run_app_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::Ime(egui::ImeEvent::Preedit(String::new())),
            egui::Event::Ime(egui::ImeEvent::Commit("a中".into())),
            egui::Event::Ime(egui::ImeEvent::Disabled),
            key_event(Key::Space, false),
        ],
    );
    assert_eq!(
        out_find_ime.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        std::time::Duration::ZERO,
        "查找框 IME 上屏变更关键词后必须调度下一帧刷新匹配计数与按钮可用态"
    );
    let out_find_badge = run_app_frame(&mut app, &ctx, vec![]);
    assert!(
        has_rendered_substr(&out_find_badge, "1/1"),
        "查找框刷新后应立即展示 1/1 匹配徽章"
    );
    let out_find_enter = run_app_frame(&mut app, &ctx, vec![key_event(Key::Enter, true)]);
    assert_eq!(
        out_find_enter.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        std::time::Duration::ZERO,
        "单行查找框按 Enter 必须保留动作重绘，不得被帧尾事件清理吞掉"
    );

    let _ = run_app_frame(&mut app, &ctx, vec![key_event(Key::Escape, true)]);
    assert!(
        !app.dialogs.note.note_editor_ui.find_open && app.dialogs.note.note_edit.is_some(),
        "Esc 必须先关闭查找条且保留批注窗口"
    );

    let alt = egui::Modifiers {
        alt: true,
        ..Default::default()
    };
    let _ = run_app_frame_with_mods(
        &mut app,
        &ctx,
        vec![key_event_mod(Key::ArrowDown, true, alt)],
        alt,
    );
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(r, c, _)| (*r, *c)),
        Some((0, 1)),
        "Alt+↓ 必须保存 A1 并步进到 B1 批注"
    );
    // 单行批注 B1 按 Enter 换出第 2 行时 show_meta_bar 翻转，必须补发重绘立即显出阅读辅助条
    for _ in 0..3 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }
    let out_b1_enter = run_app_frame(&mut app, &ctx, vec![key_event(Key::Enter, true)]);
    assert_eq!(
        out_b1_enter.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        std::time::Duration::ZERO,
        "单行批注按 Enter 触发 show_meta_bar 翻转时必须补发重绘"
    );
    let out_b1_meta = run_app_frame(&mut app, &ctx, vec![]);
    assert!(
        has_rendered_substr(&out_b1_meta, "共 2 行"),
        "补发重绘帧后单行变多行的批注必须立即展示阅读辅助条"
    );
    let _ = run_app_frame_with_mods(
        &mut app,
        &ctx,
        vec![key_event_mod(Key::ArrowUp, true, alt)],
        alt,
    );
    assert_eq!(
        app.dialogs.note.note_edit.as_ref().map(|(r, c, _)| (*r, *c)),
        Some((0, 0)),
        "Alt+↑ 必须步回 A1 批注"
    );
    let _ = run_app_frame(&mut app, &ctx, vec![]);
    let _ = run_app_frame_with_mods(
        &mut app,
        &ctx,
        vec![key_event_mod(Key::Enter, true, ctrl)],
        ctrl,
    );
    assert!(
        app.dialogs.note.note_edit.is_none(),
        "Ctrl+Enter 必须保存并关闭批注编辑器"
    );
    assert!(
        app.wb
            .sheet(0)
            .notes
            .get(&CellRef::new(0, 0))
            .is_some_and(|n| n.text.contains("a中")),
        "提交后的 A1 批注应保留键入的 ASCII 与中文 IME 内容"
    );

    // 6) 批注侧边栏行内回复框打字（ASCII + KeyUp + 中文 IME）也必须清空已消费事件并保留 Tab
    app.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::Comments);
    app.begin_panel_reply(0, 0, 0);
    let reply_id = egui::Id::new(("comments_panel_reply_draft", app.doc_uid, app.wb.sheet(0).identity, 0u32, 0u32));
    // 等待侧边栏 140ms 滑入展开动画完成，再测量稳态打字帧的 repaint_delay
    for _ in 0..12 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }
    ctx.memory_mut(|m| m.request_focus(reply_id));
    for _ in 0..3 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }
    assert!(
        ctx.memory(|m| m.has_focus(reply_id)),
        "批注侧边栏行内回复框必须稳定持焦"
    );

    let out_rx = run_app_frame(
        &mut app,
        &ctx,
        vec![key_event(Key::X, true), egui::Event::Text("x".into())],
    );
    assert_eq!(app.doc.comments.reply_draft, "x");
    assert!(
        !out_rx.viewport_output[&egui::ViewportId::ROOT]
            .repaint_delay
            .is_zero(),
        "批注侧边栏回复框 ASCII 键入不得触发 0ms 级联重绘风暴; delay={:?}",
        out_rx.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    );

    let out_rx_up = run_app_frame(&mut app, &ctx, vec![key_event(Key::X, false)]);
    assert!(
        !out_rx_up.viewport_output[&egui::ViewportId::ROOT]
            .repaint_delay
            .is_zero(),
        "批注侧边栏回复框 KeyUp 不得触发 0ms 级联重绘风暴"
    );

    let out_r_ime = run_app_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Preedit("hao".into())),
        ],
    );
    assert!(
        !out_r_ime.viewport_output[&egui::ViewportId::ROOT]
            .repaint_delay
            .is_zero(),
        "批注侧边栏回复框 IME Preedit 不得触发 0ms 级联重绘风暴"
    );
    let out_r_commit = run_app_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::Ime(egui::ImeEvent::Preedit(String::new())),
            egui::Event::Ime(egui::ImeEvent::Commit("好".into())),
            egui::Event::Ime(egui::ImeEvent::Disabled),
            key_event(Key::Space, false),
        ],
    );
    assert_eq!(app.doc.comments.reply_draft, "x好");
    assert!(
        !out_r_commit.viewport_output[&egui::ViewportId::ROOT]
            .repaint_delay
            .is_zero(),
        "批注侧边栏回复框 IME Commit 不得触发 0ms 级联重绘风暴"
    );

    let out_r_tab = run_app_frame(&mut app, &ctx, vec![key_event(Key::Tab, true)]);
    assert_eq!(
        out_r_tab.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        std::time::Duration::ZERO,
        "批注侧边栏回复框按 Tab 必须保留事件触发焦点遍历重绘"
    );
}

#[test]
fn perf_typing_note_editor_find_empty_query_noop_and_culled_highlights_with_jump() {
    use sheetcore::model::CellRef;
    use sheetcore::notes::{Note, ThreadEntry, ThreadedComment};

    let _env = crate::test_env::TestEnv::new("perf-typing-note-find-cull");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.prefs.name_onboarded = true;

    let long_body = (0..120)
        .map(|i| format!("第{i:03}行核对记录 MATCH_TOKEN 凭证明细"))
        .collect::<Vec<_>>()
        .join("\n");
    let entries: Vec<ThreadEntry> = (0..30)
        .map(|i| ThreadEntry {
            id: format!("entry-{i:02}"),
            author: format!("用户{i:02}"),
            timestamp: "2026-12-11T10:00:00Z".into(),
            text: if i == 0 {
                long_body.clone()
            } else {
                format!("THREAD_ENTRY_{i:02} 复核意见内容")
            },
        })
        .collect();
    {
        let sh = app.wb.sheet_mut(0);
        sh.notes.insert(
            CellRef::new(0, 0),
            Note {
                r: 0,
                c: 0,
                text: long_body,
                author: "审阅人".into(),
            },
        );
        sh.threads.insert(
            CellRef::new(0, 0),
            ThreadedComment {
                r: 0,
                c: 0,
                resolved: false,
                entries,
            },
        );
    }

    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.open_note_editor(Some(&ctx));
    app.dialogs.note.note_editor_ui.find_open = true;
    app.dialogs.note.note_editor_ui.find_query.clear();
    for _ in 0..3 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }

    // 1) find_open 且关键词为空时连续键入不得触发任何查找缓存构建或全文拷贝
    for ch in ["a", "b", "c"] {
        let _ = run_app_frame(&mut app, &ctx, vec![egui::Event::Text(ch.into())]);
    }
    assert_eq!(
        app.dialogs.note.note_editor_ui.find_cache_builds, 0,
        "find_open 但关键词为空时打字必须短路，零缓存重建/文本复制"
    );

    // 2) 非空关键词：120 处匹配只绘制可见视口内的高亮矩形，且线程历史区亦虚拟化裁剪屏外条目
    app.dialogs.note.note_editor_ui.find_query = "MATCH_TOKEN".into();
    let _ = run_app_frame(&mut app, &ctx, vec![]);
    let out_top = run_app_frame(&mut app, &ctx, vec![]);
    assert_eq!(app.dialogs.note.note_editor_ui.find_cache_builds, 1);
    let highlight_colors = [
        egui::Color32::from_rgba_unmultiplied(245, 158, 11, 138),
        egui::Color32::from_rgba_unmultiplied(250, 204, 21, 82),
    ];
    let top_hi_count = count_filled_rects_with_colors(&out_top, &highlight_colors);
    assert!(
        top_hi_count > 0 && top_hi_count < 40,
        "120 处匹配应按 clip_rect 裁剪仅绘制可视区域内高亮，实际绘制={top_hi_count}"
    );
    assert!(
        has_rendered_substr(&out_top, "MATCH_TOKEN"),
        "线程历史首条与正文应可见"
    );
    assert!(
        !has_rendered_substr(&out_top, "THREAD_ENTRY_28"),
        "线程历史列表应虚拟化裁剪屏外条目，不得渲染全部 30 条"
    );
    let bot_galley_y =
        find_galley_top_y(&out_top, "第000行核对记录").expect("末尾打字后应渲染批注正文 galley");

    // 3) 跳转到首处匹配项（第 1 处）应滚回顶部，再跳到第 116 处应滚回底部，双向高亮均裁剪至视口内
    app.dialogs.note.note_editor_ui.find_idx = 0;
    app.dialogs.note.note_editor_ui.scroll_cmd = Some(crate::comments_panel::NoteScrollCmd::Match(0));
    let _ = run_app_frame(&mut app, &ctx, vec![]);
    let out_first = run_app_frame(&mut app, &ctx, vec![]);
    let first_galley_y =
        find_galley_top_y(&out_first, "第000行核对记录").expect("跳至首处匹配后应渲染批注正文 galley");
    assert!(
        first_galley_y > bot_galley_y + 500.0,
        "跳转到首处匹配必须真实向上滚动编辑区: bot_y={bot_galley_y}, first_y={first_galley_y}"
    );
    let first_hi_count = count_filled_rects_with_colors(&out_first, &highlight_colors);
    assert!(
        first_hi_count > 0 && first_hi_count < 40,
        "跳回顶部后应仅绘制可视区内的裁剪高亮，实际绘制={first_hi_count}"
    );

    app.dialogs.note.note_editor_ui.find_idx = 115;
    app.dialogs.note.note_editor_ui.scroll_cmd = Some(crate::comments_panel::NoteScrollCmd::Match(115));
    let _ = run_app_frame(&mut app, &ctx, vec![]);
    let out_jump = run_app_frame(&mut app, &ctx, vec![]);
    let jump_galley_y =
        find_galley_top_y(&out_jump, "第000行核对记录").expect("跳转后应渲染批注正文 galley");
    assert!(
        jump_galley_y + 500.0 < first_galley_y,
        "跳转到第 116 处匹配必须真实向下滚动编辑区: first_y={first_galley_y}, jump_y={jump_galley_y}"
    );
    let jump_hi_count = count_filled_rects_with_colors(&out_jump, &highlight_colors);
    assert!(
        jump_hi_count > 0 && jump_hi_count < 40,
        "跳转后仍应仅绘制可视区内的裁剪高亮，实际绘制={jump_hi_count}"
    );
}

#[test]
fn perf_typing_comments_sidebar_virtualizes_viewport_and_preserves_expand_search() {
    use sheetcore::model::CellRef;
    use sheetcore::notes::Note;

    let _env = crate::test_env::TestEnv::new("perf-typing-sidebar-virt");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.prefs.name_onboarded = true;
    app.sel = (0, 5);
    app.sel_end = (0, 5);

    {
        let sh = app.wb.sheet_mut(0);
        for i in 0..45u32 {
            let body = if i == 0 {
                (0..10)
                    .map(|l| {
                        if l == 9 {
                            "第10行 LONG_EXPAND_MARKER_0".to_string()
                        } else {
                            format!("CARD_ITEM_00 第{}行说明文字", l + 1)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                format!("CARD_ITEM_{i:02} 财务核对批注内容")
            };
            sh.notes.insert(
                CellRef::new(i, 0),
                Note {
                    r: i,
                    c: 0,
                    text: body,
                    author: format!("审阅员{}", i % 3),
                },
            );
        }
    }

    app.open_non_ai_sidebar(crate::app_state::RightSidebarSlot::Comments);
    let _ = run_app_frame(&mut app, &ctx, vec![]);
    let _ = run_app_frame(&mut app, &ctx, vec![]);
    let out = run_app_frame(&mut app, &ctx, vec![]);

    let rendered_cards = (0..45u32)
        .filter(|i| has_rendered_substr(&out, &format!("CARD_ITEM_{i:02}")))
        .count();
    assert!(
        rendered_cards >= 3 && rendered_cards <= 16,
        "45 条批注在侧边栏必须按视口虚拟化，仅渲染可视卡片，实际渲染={rendered_cards}"
    );
    assert!(
        has_rendered_substr(&out, "CARD_ITEM_00"),
        "顶部首条卡片必须可见"
    );
    assert!(
        !has_rendered_substr(&out, "CARD_ITEM_44"),
        "尾部屏外卡片不得在首屏渲染"
    );
    assert!(
        !has_rendered_substr(&out, "LONG_EXPAND_MARKER_0"),
        "超长批注默认应处于折叠态，不渲染第 10 行内容"
    );

    // 展开首条长批注后必须显示完整末尾行，收起后重新隐藏
    app.comments_panel.expanded_cards.insert((0, 0, 0));
    let _ = run_app_frame(&mut app, &ctx, vec![]);
    let out_exp = run_app_frame(&mut app, &ctx, vec![]);
    assert!(
        has_rendered_substr(&out_exp, "LONG_EXPAND_MARKER_0"),
        "展开长批注卡片后应渲染完整末尾行"
    );

    app.comments_panel.expanded_cards.remove(&(0, 0, 0));
    let _ = run_app_frame(&mut app, &ctx, vec![]);
    let out_col = run_app_frame(&mut app, &ctx, vec![]);
    assert!(
        !has_rendered_substr(&out_col, "LONG_EXPAND_MARKER_0"),
        "收起长批注卡片后应重新隐藏末尾行"
    );

    // 通过真实搜索框 IME 上屏（同帧含 KeyUp）过滤第 45 条，必须调度重绘且不滞留旧列表
    for _ in 0..12 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }
    let search_id = egui::Id::new("comments_panel_search_query");
    ctx.memory_mut(|m| m.request_focus(search_id));
    for _ in 0..3 {
        let _ = run_app_frame(&mut app, &ctx, vec![]);
    }
    let out_search_ime = run_app_frame(
        &mut app,
        &ctx,
        vec![
            egui::Event::Ime(egui::ImeEvent::Preedit(String::new())),
            egui::Event::Ime(egui::ImeEvent::Commit("CARD_ITEM_44".into())),
            egui::Event::Ime(egui::ImeEvent::Disabled),
            key_event(Key::Space, false),
        ],
    );
    assert_eq!(app.comments_panel.query, "CARD_ITEM_44");
    assert_eq!(
        out_search_ime.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        std::time::Duration::ZERO,
        "侧边栏搜索框 IME 上屏变更后必须调度下一帧刷新筛选卡片列表与清空按钮"
    );
    let out_search = run_app_frame(&mut app, &ctx, vec![]);
    assert!(
        has_rendered_substr(&out_search, "CARD_ITEM_44"),
        "搜索关键词后应立即渲染匹配的第 45 条卡片"
    );
    assert!(
        !has_rendered_substr(&out_search, "CARD_ITEM_00"),
        "不匹配搜索词的卡片应被过滤隐藏"
    );
}

#[test]
fn perf_typing_ai_sidebar_open_grid_click_and_typing_avoids_vsync_storm_and_rechecks() {
    let _env = crate::test_env::TestEnv::new("perf-ai-sidebar-grid-click-typing");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.prefs.name_onboarded = true;
    app.wb.dirty = true;
    {
        let sh = app.wb.sheet_mut(0);
        for r in 0..120u32 {
            sh.set(r, 0, Cell { value: Value::Text(format!("科目-{r:03}").into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number((r + 1) as f64 * 10.0), formula: None });
        }
    }

    // Open AI sidebar and populate rich markdown + a prior AI undoable edit + later non-overlapping manual edit.
    app.toggle_ai_from_ui(&ctx);
    assert!(app.ai.open);
    app.ai.bound_doc_uid = Some(app.doc_uid);
    app.ai.draft = "请帮我核对当前选区公式".into();

    let cp_ai = app.undo.checkpoint();
    let txn_ai = app.txn_begin(&[(0, 10), (1, 10)]);
    app.wb.sheet_mut(0).set(0, 10, Cell { value: Value::Number(100.0), formula: None });
    app.wb.sheet_mut(0).set(1, 10, Cell { value: Value::Number(200.0), formula: None });
    app.txn_end("AI write", txn_ai);
    let ai_undo_ids = app.undo.ids_since(cp_ai);

    let txn_man = app.txn_begin(&[(0, 11)]);
    app.wb.sheet_mut(0).set(0, 11, Cell { value: Value::Number(99.0), formula: None });
    app.txn_end("Manual non-overlap", txn_man);

    app.ai.messages.push(crate::ai_agent::AiMessage {
        role: crate::ai_agent::AiRole::User,
        content: "请核对 Q1 科目汇总表".into(),
        reasoning: String::new(),
        reasoning_open: false,
        tool_logs: Vec::new(),
        timeline: Vec::new(),
        error: None,
        undo_ids: Vec::new(),
        exported_files: Vec::new(),
    });
    app.ai.messages.push(crate::ai_agent::AiMessage {
        role: crate::ai_agent::AiRole::Assistant,
        content: "\
## 核对结果

- 合计 `=SUM(B1:B120)` 已更新为 **¥72,600**

```excel
=SUM(B1:B120)
```

| 项目 | 金额 | 状态 |
| :--- | ---: | :---: |
| 主营收入 | 72600 | 正常 |
"
        .into(),
        reasoning: "检查数据并写入公式。".into(),
        reasoning_open: false,
        tool_logs: vec!["读取工作簿概览".into(), "批量写入 2 格".into()],
        timeline: Vec::new(),
        error: None,
        undo_ids: ai_undo_ids,
        exported_files: Vec::new(),
    });

    let mut t_sim = 1.0_f64;
    let mut step = |app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
        t_sim += 0.02;
        let raw = egui::RawInput {
            time: Some(t_sim),
            predicted_dt: 0.02,
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1440.0, 900.0))),
            events,
            ..Default::default()
        };
        let mut frame = eframe::Frame::_new_kittest();
        ctx.run(raw, |ctx| eframe::App::update(app, ctx, &mut frame))
    };

    // Warm up entrance animation, click once in grid to release composer focus, and let focus ring settle.
    for _ in 0..16 {
        let _ = step(&mut app, vec![]);
    }
    let pane = app.interaction.last_pane;
    let init_pos = egui::pos2(pane.x + 110.0, pane.y + 60.0);
    let _ = step(
        &mut app,
        vec![
            egui::Event::PointerMoved(init_pos),
            egui::Event::PointerButton {
                pos: init_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    let _ = step(
        &mut app,
        vec![egui::Event::PointerButton {
            pos: init_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    for _ in 0..12 {
        let _ = step(&mut app, vec![]);
    }
    assert!(
        has_rendered_substr(&step(&mut app, vec![]), "撤销本轮表格编辑"),
        "non-overlapping AI turn must initially expose one-click undo button"
    );

    // 1) Repeated cell clicks on grid while AI sidebar is open:
    //    0 `can_group_undo` re-evaluations, 0 markdown galley rebuilds, 0 off-panel markdown TextRun nodes.
    let count_md_text_runs = |out: &egui::FullOutput| -> (usize, usize) {
        let mut total = 0usize;
        let mut md_hits = 0usize;
        if let Some(u) = out.platform_output.accesskit_update.as_ref() {
            for (_, n) in &u.nodes {
                if n.role() == egui::accesskit::Role::TextRun {
                    total += 1;
                    if let Some(val) = n.value()
                        && (val.contains("核对结果")
                            || val.contains("主营收入")
                            || val.contains("=SUM(B1:B120)"))
                    {
                        md_hits += 1;
                    }
                }
            }
        }
        (total, md_hits)
    };
    app.ai.undo_check_evals = 0;
    crate::ai_agent::reset_md_perf_counters();
    let mut prev_sel = app.sel;
    let mut grid_total_text_runs = 0usize;
    for i in 0..4usize {
        let pos = egui::pos2(
            pane.x + 90.0 + (i as f32) * 85.0,
            pane.y + 52.0 + ((i + 1) as f32) * 26.0,
        );
        let out_down = step(
            &mut app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_ne!(app.sel, prev_sel, "grid click #{i} must update active cell");
        prev_sel = app.sel;
        let expected_chip = format!("Sheet1!{}", cell_name(app.sel.0, app.sel.1));
        assert!(
            has_rendered_substr(&out_down, &expected_chip),
            "AI selection chip must sync same-frame to {expected_chip}"
        );
        let (total_runs, md_runs) = count_md_text_runs(&out_down);
        grid_total_text_runs = total_runs;
        assert_eq!(
            md_runs, 0,
            "grid clicks with pointer outside AI chat must not emit off-panel markdown TextRun nodes"
        );
        let _ = step(
            &mut app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
    }
    assert_eq!(
        app.ai.undo_check_evals, 0,
        "clicking cells must hit UndoStack done_revision cache with 0 can_group_undo re-evaluations"
    );
    assert_eq!(
        crate::ai_agent::read_md_perf_counters(),
        crate::ai_agent::MarkdownTestPerfCounters::default(),
        "clicking cells must not re-parse markdown or rebuild LayoutJobs"
    );
    assert_eq!(
        crate::ai_agent::read_md_galley_builds(),
        0,
        "clicking cells must reuse cached markdown galleys with 0 rebuilds"
    );

    // 2) Hovering back over AI chat stream re-enables selectable text (AccessKit TextRun emitted for markdown).
    let ai_rect = app.ai.ai_panel_rect.expect("ai_panel_rect populated");
    let chat_hover_pos = egui::pos2(ai_rect.center().x, ai_rect.top() + 140.0);
    let out_hover_chat = step(&mut app, vec![egui::Event::PointerMoved(chat_hover_pos)]);
    let (hovered_total_runs, hovered_md_runs) = count_md_text_runs(&out_hover_chat);
    assert!(
        hovered_md_runs >= 3 && hovered_total_runs > grid_total_text_runs,
        "hovering AI chat stream must restore selectable markdown labels and TextRun nodes (md={hovered_md_runs}, total={hovered_total_runs} vs grid={grid_total_text_runs})"
    );

    // Move pointer back onto grid and settle hover animations before keyboard timing check.
    let _ = step(&mut app, vec![egui::Event::PointerMoved(init_pos)]);
    for _ in 0..10 {
        let _ = step(&mut app, vec![]);
    }

    // 3) Arrow navigation across differing cell-ref widths (`AA100` -> `AA101`), typing, KeyUp,
    //    and Enter commit while AI sidebar is open must NOT trigger any 0ms VSync repaint cascades.
    app.sel = (99, 26); // AA100
    app.sel_end = (99, 26);
    for _ in 0..4 {
        let _ = step(&mut app, vec![]);
    }
    for (label, evs) in [
        ("ArrowDown press", vec![key_event(Key::ArrowDown, true)]),
        ("ArrowDown release", vec![key_event(Key::ArrowDown, false)]),
        ("type a", vec![key_event(Key::A, true), egui::Event::Text("a".into())]),
        ("release a", vec![key_event(Key::A, false)]),
        ("type b", vec![key_event(Key::B, true), egui::Event::Text("b".into())]),
        ("release b", vec![key_event(Key::B, false)]),
        ("Enter press", vec![key_event(Key::Enter, true)]),
        ("Enter release", vec![key_event(Key::Enter, false)]),
    ] {
        let out = step(&mut app, evs);
        assert!(
            !out.viewport_output[&egui::ViewportId::ROOT].repaint_delay.is_zero(),
            "AI sidebar open must not trigger 0ms VSync cascade on {label}"
        );
    }
    assert_eq!(app.wb.sheet(0).value(100, 26).display(), "ab");
    assert_eq!(app.sel, (101, 26));

    // Chinese IME composition + commit on the next cell works cleanly while AI sidebar is open.
    let _ = step(
        &mut app,
        vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Preedit("sh".into())),
        ],
    );
    let _ = step(
        &mut app,
        vec![
            egui::Event::Ime(egui::ImeEvent::Preedit(String::new())),
            egui::Event::Ime(egui::ImeEvent::Commit("税".into())),
            egui::Event::Ime(egui::ImeEvent::Disabled),
        ],
    );
    let out_ime_enter = step(&mut app, vec![key_event(Key::Enter, true)]);
    assert!(
        !out_ime_enter.viewport_output[&egui::ViewportId::ROOT]
            .repaint_delay
            .is_zero(),
        "IME Enter commit with AI sidebar open must not trigger 0ms VSync cascade"
    );
    assert_eq!(app.wb.sheet(0).value(101, 26).display(), "税");
    assert_eq!(app.sel, (102, 26));

    // 4) Focusing AI composer still preserves Tab focus handling and keeps grid shortcuts isolated.
    let ai_te_id = egui::Id::new("wps_ai_draft_input");
    ctx.memory_mut(|m| m.request_focus(ai_te_id));
    let _ = step(&mut app, vec![]);
    assert!(ctx.memory(|m| m.has_focus(ai_te_id)));
    let _ = step(&mut app, vec![egui::Event::Text("!".into())]);
    assert!(
        app.ai.draft.ends_with('!'),
        "typing while AI composer is focused must append to AI draft, not edit spreadsheet cell"
    );
    assert!(app.editing.is_none());
    let _ = step(&mut app, vec![key_event(Key::Tab, true)]);
    assert!(
        !ctx.memory(|m| m.has_focus(ai_te_id)),
        "Tab inside AI composer must not be drained before egui focus traversal"
    );

    // 5) Overlapping manual edit bumps UndoStack done_revision -> re-evaluates exactly once and flips undo eligibility.
    app.ai.undo_check_evals = 0;
    let txn_conflict = app.txn_begin(&[(0, 10)]);
    app.wb.sheet_mut(0).set(0, 10, Cell { value: Value::Number(777.0), formula: None });
    app.txn_end("Manual conflict", txn_conflict);
    let out_conflict = step(&mut app, vec![]);
    assert_eq!(
        app.ai.undo_check_evals, 1,
        "overlapping edit must invalidate undo_check_cache and re-evaluate exactly once"
    );
    assert!(
        !has_rendered_substr(&out_conflict, "撤销本轮表格编辑"),
        "conflicting manual edit on (0, 10) must revoke one-click undo eligibility"
    );
    let _ = step(&mut app, vec![]);
    assert_eq!(
        app.ai.undo_check_evals, 1,
        "subsequent steady frame must hit updated undo_check_cache with 0 extra evaluations"
    );

    // 6) M9 lifecycle: closing AI sidebar clears all transient render/check caches.
    app.toggle_ai_from_ui(&ctx);
    assert!(!app.ai.open);
    assert_eq!(
        app.ai.render_cache_counts(),
        (0, 0, 0, 0, 0, false),
        "closing AI sidebar must release card_heights, markdown_cache, undo/tool/user/draft caches"
    );
}
