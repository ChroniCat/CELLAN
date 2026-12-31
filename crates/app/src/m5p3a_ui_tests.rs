#![cfg(test)]

use super::*;
use crate::test_env::TestEnv;
use sheetcore::{Cell, Value};

fn ready_app(ctx: &egui::Context) -> Box<SheetApp> {
    crate::clear_test_clipboard();
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.app.prefs.autorecover = false;
    app.app.prefs.backup_enabled = false;
    app.doc.collab.auto_share = false;
    app
}

fn collect_all_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
    fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
            egui::Shape::Vec(v) => {
                for s in v {
                    walk(s, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for cs in shapes {
        walk(&cs.shape, &mut out);
    }
    out
}

fn find_text_rect(shapes: &[egui::epaint::ClippedShape], exact: &str) -> Option<egui::Rect> {
    fn walk(shape: &egui::Shape, exact: &str) -> Option<egui::Rect> {
        match shape {
            egui::Shape::Text(t) if t.galley.text() == exact => {
                Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
            }
            egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, exact)),
            _ => None,
        }
    }
    shapes.iter().find_map(|cs| walk(&cs.shape, exact))
}

/// Parse the first `<td>` from exported clipboard HTML with `quick_xml`, asserting well-formed
/// attributes and decoding the CSS string value of `mso-number-format:...`.
fn extract_td_mso_number_format(html: &str, expected_x_num: Option<&str>) -> String {
    use quick_xml::{Reader, events::Event as Xml};

    let mut reader = Reader::from_str(html);
    let mut style_attr: Option<String> = None;
    let mut x_num_attr: Option<String> = None;
    loop {
        match reader
            .read_event()
            .unwrap_or_else(|e| panic!("clipboard HTML failed XML/tag parsing: {e}; html={html}"))
        {
            Xml::Start(e) if e.local_name().as_ref() == "td" => {
                for attr_res in e.attributes() {
                    let attr = attr_res.unwrap_or_else(|err| {
                        panic!("broken <td> attribute in clipboard HTML: {err}; html={html}")
                    });
                    let key = attr.key.as_ref();
                    let val = quick_xml::escape::unescape(attr.value.as_ref())
                        .unwrap_or_else(|err| {
                            panic!("invalid HTML entity in attribute {key}: {err}; html={html}")
                        })
                        .into_owned();
                    if key == "style" {
                        style_attr = Some(val);
                    } else if key == "x:num" {
                        x_num_attr = Some(val);
                    }
                }
                break;
            }
            Xml::Eof => panic!("no <td> found in clipboard HTML: {html}"),
            _ => {}
        }
    }
    if let Some(exp_num) = expected_x_num {
        assert_eq!(
            x_num_attr.as_deref(),
            Some(exp_num),
            "x:num attribute must remain intact after style attribute; html={html}"
        );
    }
    let style = style_attr.unwrap_or_else(|| panic!("missing style attribute in <td>: {html}"));
    let marker = "mso-number-format:";
    let pos = style
        .find(marker)
        .unwrap_or_else(|| panic!("missing mso-number-format in style={style:?}"));
    let rest = style[pos + marker.len()..].trim_start();
    let mut chars = rest.chars().peekable();
    let quote = chars
        .next()
        .filter(|&c| c == '\'' || c == '"')
        .unwrap_or_else(|| panic!("mso-number-format must open with CSS quote in style={style:?}"));
    let mut decoded = String::new();
    let mut closed = false;
    while let Some(ch) = chars.next() {
        if ch == quote {
            closed = true;
            break;
        }
        if ch == '\\' {
            let mut hex = String::new();
            while hex.len() < 6 && chars.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
                hex.push(chars.next().unwrap());
            }
            if !hex.is_empty() {
                if chars.peek().is_some_and(|c| matches!(c, ' ' | '\t' | '\n' | '\r')) {
                    chars.next();
                }
                let cp = u32::from_str_radix(&hex, 16)
                    .unwrap_or_else(|e| panic!("bad CSS hex escape \\{hex}: {e}"));
                let c = char::from_u32(cp)
                    .unwrap_or_else(|| panic!("invalid unicode scalar in CSS escape \\{hex}"));
                decoded.push(c);
            } else if let Some(escaped) = chars.next() {
                decoded.push(escaped);
            } else {
                panic!("dangling backslash in CSS string: style={style:?}");
            }
        } else {
            decoded.push(ch);
        }
    }
    assert!(
        closed,
        "unterminated CSS string for mso-number-format in style={style:?}"
    );
    decoded
}

#[test]
fn m5p3a_1069_rich_text_dialog_inherits_implicit_workbook_default_font() {
    let env = TestEnv::new("m5p3a-1069-rich-implicit");
    crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);

    let path = env.path("implicit_simsun18.xlsx");
    sheetcore::xlsx::save_atomic(&path, &sheetcore::Workbook::new_blank()).unwrap();
    let styles = r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><fonts count="1"><font><sz val="18"/><name val="宋体"/></font></fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border/></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs><cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0" applyFont="1"/></cellXfs></styleSheet>"#;
    let sheet = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>隐式</t></is></c><c r="B1" s="0" t="inlineStr"><is><t>显式</t></is></c></row></sheetData></worksheet>"#;
    sheetcore::fixups::write_parts(
        &path,
        &[
            ("xl/styles.xml".into(), styles.as_bytes().to_vec()),
            ("xl/worksheets/sheet1.xml".into(), sheet.as_bytes().to_vec()),
        ],
    )
    .unwrap();

    let mut app = ready_app(&ctx);
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(app.wb.sheet(0).style_of(0, 0), 0);
    assert_eq!(app.wb.styles.for_display(0).font, "宋体");
    assert!((app.wb.styles.for_display(0).size - 18.0).abs() < 0.01);

    // Control: B1 has explicit s="0" and already resolves to SimSun 18pt.
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.ribbon_action("RichText", &ctx);
    {
        let dlg = app
            .dialogs
            .cell_sheet
            .rich_dlg
            .as_ref()
            .expect("RichDlg opened for explicit B1");
        assert_eq!(dlg.font, "宋体");
        assert!((dlg.size - 18.0).abs() < 0.01);
        assert_eq!(dlg.runs[0].font.as_deref(), Some("宋体"));
        assert_eq!(dlg.runs[0].size, Some(18.0));
    }
    app.dialogs.cell_sheet.rich_dlg = None;

    // Target: A1 omits `s` (style_of == 0), so grid displays SimSun 18pt via for_display(0).
    // Opening Rich Text dialog must initialize to SimSun 18pt rather than empty font / 11pt.
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.ribbon_action("RichText", &ctx);
    {
        let dlg = app
            .dialogs
            .cell_sheet
            .rich_dlg
            .as_ref()
            .expect("RichDlg opened for implicit A1");
        assert_eq!(
            dlg.font, "宋体",
            "implicit default-style cell A1 must open RichDlg with workbook default font 宋体"
        );
        assert!(
            (dlg.size - 18.0).abs() < 0.01,
            "implicit default-style cell A1 must open RichDlg with 18pt, got {}",
            dlg.size
        );
        assert_eq!(dlg.runs[0].font.as_deref(), Some("宋体"));
        assert_eq!(dlg.runs[0].size, Some(18.0));
    }

    // Also render rich_dialog and click "恢复默认" (Reset) to verify small_dialogs/cell_sheet.rs
    // resolves cell_st via for_display() rather than styles.get(0).
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0));
    for _ in 0..2 {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| app.rich_dialog(ctx),
        );
    }
    let out = ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ctx| app.rich_dialog(ctx),
    );
    let reset_pos = find_text_rect(&out.shapes, "恢复默认")
        .expect("Reset button in Rich Text dialog")
        .center();
    for pressed in [true, false] {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(reset_pos),
                    egui::Event::PointerButton {
                        pos: reset_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| app.rich_dialog(ctx),
        );
    }
    let dlg = app
        .dialogs
        .cell_sheet
        .rich_dlg
        .as_ref()
        .expect("RichDlg remains open after Reset");
    let resolved = sheetcore::richtext::resolved_run(&dlg.runs[0], app.wb.styles.for_display(0));
    assert_eq!(
        resolved.font.as_deref(),
        Some("宋体"),
        "Reset in RichDlg must keep implicit workbook default font 宋体"
    );
    assert_eq!(
        resolved.size,
        Some(18.0),
        "Reset in RichDlg must keep implicit workbook default size 18pt"
    );
}

#[test]
fn m5p3a_572_clipboard_html_escapes_quoted_backslash_and_apostrophe_formats() {
    let _env = TestEnv::new("m5p3a-572-clip-html");
    let ctx = egui::Context::default();

    let cases = [
        r#"0.0"元""#,
        r#"0.0\ 元"#,
        r#"0.0"'""#,
        r#"0.0"&'\元""#,
    ];
    for fmt in cases {
        let mut app = ready_app(&ctx);
        let sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: fmt.into(),
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(
                0,
                0,
                Cell {
                    value: Value::Number(20.0),
                    formula: None,
                },
            );
            sh.set_style(0, 0, sid);
        }
        let html = app.selection_html(0, (0, 0, 0, 0));
        let extracted = extract_td_mso_number_format(&html, Some("20"));
        assert_eq!(
            extracted, fmt,
            "selection_html must roundtrip mso-number-format cleanly for {fmt:?}; html={html}"
        );
    }

    // Also verify DelayedClipboardRange::html() path (used on large copies >= 1025 rows).
    let mut app = ready_app(&ctx);
    let fmt = r#"0.0"元""#;
    let sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        format: fmt.into(),
        ..Default::default()
    });
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(
            0,
            0,
            Cell {
                value: Value::Number(20.0),
                formula: None,
            },
        );
        sh.set_style(0, 0, sid);
        sh.set(
            1024,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: None,
            },
        );
    }
    app.sel = (0, 0);
    app.sel_end = (1024, 0);
    app.clip_copy(false, &ctx);
    let delayed = app
        .clipboard
        .clip
        .as_ref()
        .and_then(|c| c.deferred.as_ref())
        .expect("large copy uses DelayedClipboardRange");
    let delayed_html = delayed.html();
    assert_eq!(
        extract_td_mso_number_format(&delayed_html, Some("20")),
        fmt,
        "DelayedClipboardRange::html() must preserve quoted format cleanly"
    );
}

#[test]
fn m5p3a_619_tsv_paste_handles_standalone_cr_lf_crlf_quoted_cr_and_trailing_blank() {
    let _env = TestEnv::new("m5p3a-619-tsv-cr");
    let sys = sheetcore::model::DateSystem::default();

    // Standalone \r, \n, and \r\n must all split into 2 rows ("abc", "def").
    for (label, raw) in [
        ("cr", "abc\rdef"),
        ("lf", "abc\ndef"),
        ("crlf", "abc\r\ndef"),
    ] {
        let rows = SheetApp::parse_clip_text(raw, sys).rows;
        assert_eq!(rows.len(), 2, "{label}: expected 2 rows, got {rows:?}");
        assert_eq!(rows[0][0].0.value, Value::Text("abc".into()), "{label} row 0");
        assert_eq!(rows[1][0].0.value, Value::Text("def".into()), "{label} row 1");
    }

    // Quoted \r inside a field must stay inside that cell while unquoted \r starts a new row.
    let quoted_rows = SheetApp::parse_clip_text("\"a\rb\"\t1\rc\t2", sys).rows;
    assert_eq!(quoted_rows.len(), 2);
    assert_eq!(quoted_rows[0][0].0.value, Value::Text("a\rb".into()));
    assert_eq!(quoted_rows[0][1].0.value, Value::Number(1.0));
    assert_eq!(quoted_rows[1][0].0.value, Value::Text("c".into()));
    assert_eq!(quoted_rows[1][1].0.value, Value::Number(2.0));

    // Single trailing terminator vs trailing empty line matches LF/CRLF semantics.
    for (label, single, doubled) in [
        ("cr", "abc\r", "abc\r\r"),
        ("lf", "abc\n", "abc\n\n"),
        ("crlf", "abc\r\n", "abc\r\n\r\n"),
    ] {
        let r1 = SheetApp::parse_clip_text(single, sys).rows;
        assert_eq!(r1.len(), 1, "{label} single terminator");
        assert_eq!(r1[0][0].0.value, Value::Text("abc".into()));

        let r2 = SheetApp::parse_clip_text(doubled, sys).rows;
        assert_eq!(r2.len(), 2, "{label} trailing empty line");
        assert_eq!(r2[0][0].0.value, Value::Text("abc".into()));
        assert_eq!(r2[1][0].0.value, Value::Empty);
    }

    // End-to-end clip_paste on standalone \r writes A1="abc", A2="def".
    let ctx = egui::Context::default();
    let mut app = ready_app(&ctx);
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.clip_paste(false, Some("abc\rdef".into()));
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("abc".into()));
    assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("def".into()));
}

#[test]
fn m5p3a_1159_clean_copy_labels_match_xlsm_for_macro_workbook() {
    let _env = TestEnv::new("m5p3a-1159-clean-copy-ext");
    crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 860.0));

    for has_vba in [false, true] {
        let expected_ext = if has_vba { ".xlsm" } else { ".xlsx" };
        let wrong_ext = if has_vba { ".xlsx" } else { ".xlsm" };

        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = ready_app(&ctx);
        app.wb.has_vba = has_vba;
        app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(42.0),
                formula: None,
            },
        );
        let kp = sheetcore::audit::generate_keypair().unwrap();
        let author = crate::audit_store::current_author("测试员", &kp);
        let log =
            sheetcore::audit::AuditLog::enable(&app.wb, author, &kp, 1_700_000_000_000).unwrap();
        app.wb.audit.log = Some(std::sync::Arc::new(log));
        app.doc.audit.audit_state.verification = sheetcore::audit::verify_workbook_audit(&app.wb);

        // 1. Backstage -> Export page button label (two frames so new Area paints after sizing)
        app.app.backstage = true;
        app.app.backstage_page = 4;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| app.backstage_ui(ctx),
        );
        let out_bs = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| app.backstage_ui(ctx),
        );
        let bs_texts = collect_all_texts(&out_bs.shapes);
        let bs_btn = bs_texts
            .iter()
            .find(|t| t.contains("导出对外副本"))
            .unwrap_or_else(|| panic!("has_vba={has_vba}: missing backstage Export clean-copy button: {bs_texts:?}"));
        assert!(
            bs_btn.contains(expected_ext) && !bs_btn.contains(wrong_ext),
            "has_vba={has_vba}: backstage export button must advertise {expected_ext}, got {bs_btn:?}"
        );
        app.app.backstage = false;

        // 2. Backstage Info -> Audit section button label
        let out_info = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut close = false;
                    app.draw_backstage_audit_section(ui, &mut close);
                });
            },
        );
        let info_texts = collect_all_texts(&out_info.shapes);
        let info_btn = info_texts
            .iter()
            .find(|t| t.contains("导出对外副本"))
            .unwrap_or_else(|| panic!("has_vba={has_vba}: missing backstage audit clean-copy button: {info_texts:?}"));
        assert!(
            info_btn.contains(expected_ext) && !info_btn.contains(wrong_ext),
            "has_vba={has_vba}: backstage audit button must advertise {expected_ext}, got {info_btn:?}"
        );

        // 3. Unified Audit Panel clean-copy button hover tooltip
        let mut t = 0.0_f64;
        let mut run_panel = |app: &mut SheetApp, events: Vec<egui::Event>, dt: f64| {
            t += dt;
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(t),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let mut jump = None;
                        let mut revert = None;
                        app.draw_unified_audit_panel(ui, &mut jump, &mut revert);
                    });
                },
            )
        };
        let out_panel0 = run_panel(&mut app, vec![], 0.0);
        let btn_pos = find_text_rect(&out_panel0.shapes, "导出干净副本…")
            .unwrap_or_else(|| {
                let all = collect_all_texts(&out_panel0.shapes);
                panic!("has_vba={has_vba}: missing audit panel clean-copy button: {all:?}")
            })
            .center();
        for dx in [6.0_f32, 3.0, 0.0] {
            let _ = run_panel(
                &mut app,
                vec![egui::Event::PointerMoved(egui::pos2(btn_pos.x - dx, btn_pos.y))],
                0.02,
            );
        }
        let _ = run_panel(&mut app, vec![], 0.25);
        let _ = run_panel(&mut app, vec![], 0.25);
        let out_hover = run_panel(&mut app, vec![], 0.25);
        let tip_texts = collect_all_texts(&out_hover.shapes);
        let tip = tip_texts
            .iter()
            .find(|t| t.contains("不含审计记录"))
            .unwrap_or_else(|| {
                panic!("has_vba={has_vba}: missing audit panel clean-copy tooltip: {tip_texts:?}")
            });
        assert!(
            tip.contains(expected_ext) && !tip.contains(wrong_ext),
            "has_vba={has_vba}: audit panel clean-copy tooltip must advertise {expected_ext}, got {tip:?}"
        );
    }
}

#[test]
fn m5p3a_1212_top_filter_dialog_clamps_percent_and_roundtrips_xlsx_xls() {
    use sheetcore::sort_filter::{Filter, TopFilter};

    let env = TestEnv::new("m5p3a-1212-top-filter");
    crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));

    let click_at = |app: &mut SheetApp, ctx: &egui::Context, t: &mut f64, pos: egui::Pos2| {
        for pressed in [true, false] {
            *t += 0.05;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(*t),
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ctx| app.filter_dialog(ctx),
            );
        }
    };

    // Part 1: Committing 100%, 101% (must clamp to 100%), and 500 items + XLSX/XLS roundtrip.
    for (tag, is_pct, input_count, expected_count) in [
        ("pct100", true, 100u32, 100u32),
        ("pct101", true, 101u32, 100u32),
        ("items500", false, 500u32, 500u32),
    ] {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        crate::install_fonts(&ctx);
        let mut app = ready_app(&ctx);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("收入".into()), formula: None });
            for i in 1..=5u32 {
                sh.set(i, 0, Cell { value: Value::Number(f64::from(i)), formula: None });
            }
            sh.filter = Some(Filter::new(0, 0, 5, 0));
        }
        let mut p = crate::FilterPopup::open_for_range(
            app.wb.sheet(0),
            &app.wb.styles,
            app.wb.date_system,
            app.doc_gen,
            (0, 0, 5, 0),
            0,
            egui::pos2(24.0, 24.0),
            None,
        )
        .unwrap();
        p.focus_search = false;
        p.top_dlg = Some((true, is_pct, input_count));
        app.dialogs.data.filter_popup = Some(p);

        let mut t = 1.0;
        for _ in 0..5 {
            t += 0.05;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(t),
                    ..Default::default()
                },
                |ctx| app.filter_dialog(ctx),
            );
        }
        t += 0.05;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                ..Default::default()
            },
            |ctx| app.filter_dialog(ctx),
        );
        let ok_pos = out
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .find_map(|(_, n)| {
                (n.label() == Some("确定"))
                    .then(|| n.bounds())
                    .flatten()
                    .filter(|b| b.x0 > 300.0)
                    .map(|b| egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32))
            })
            .unwrap_or_else(|| panic!("{tag}: Top-N OK button not found"));
        click_at(&mut app, &ctx, &mut t, ok_pos);

        let expected = TopFilter {
            top: true,
            percent: is_pct,
            count: expected_count,
        };
        assert_eq!(
            app.wb.sheet(0).filter.as_ref().unwrap().top_filters.get(&0),
            Some(&expected),
            "{tag}: live committed TopFilter mismatch"
        );
        for ext in ["xlsx", "xls"] {
            let dest = env.path(&format!("{tag}.{ext}"));
            sheetcore::xlsx::save_atomic(&dest, &app.wb).unwrap();
            let reloaded = sheetcore::xlsx::load(&dest).unwrap();
            assert_eq!(
                reloaded
                    .sheet(0)
                    .filter
                    .as_ref()
                    .and_then(|f| f.top_filters.get(&0)),
                Some(&expected),
                "{tag}: {ext} roundtrip TopFilter mismatch"
            );
        }
    }

    // Part 2: Switching unit combo from Items (250) to Percent inside open dialog clamps to 100.
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = ready_app(&ctx);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("收入".into()), formula: None });
        for i in 1..=5u32 {
            sh.set(i, 0, Cell { value: Value::Number(f64::from(i)), formula: None });
        }
        sh.filter = Some(Filter::new(0, 0, 5, 0));
    }
    let mut p = crate::FilterPopup::open_for_range(
        app.wb.sheet(0),
        &app.wb.styles,
        app.wb.date_system,
        app.doc_gen,
        (0, 0, 5, 0),
        0,
        egui::pos2(24.0, 24.0),
        None,
    )
    .unwrap();
    p.focus_search = false;
    p.top_dlg = Some((true, false, 250));
    app.dialogs.data.filter_popup = Some(p);

    let mut t = 1.0;
    for _ in 0..4 {
        t += 0.05;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                ..Default::default()
            },
            |ctx| app.filter_dialog(ctx),
        );
    }
    t += 0.05;
    let out = ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            time: Some(t),
            ..Default::default()
        },
        |ctx| app.filter_dialog(ctx),
    );
    let unit_pos = out
        .shapes
        .iter()
        .find_map(|cs| {
            let rect = find_text_rect(std::slice::from_ref(cs), "项")?;
            (rect.left() > 300.0).then_some(rect.center())
        })
        .expect("Top-N unit combo '项' must be visible");
    click_at(&mut app, &ctx, &mut t, unit_pos);
    t += 0.05;
    let out_popup = ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            time: Some(t),
            ..Default::default()
        },
        |ctx| app.filter_dialog(ctx),
    );
    let pct_pos = find_text_rect(&out_popup.shapes, "百分比")
        .expect("Top-N unit combo option '百分比' must be visible")
        .center();
    click_at(&mut app, &ctx, &mut t, pct_pos);
    t += 0.05;
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            time: Some(t),
            ..Default::default()
        },
        |ctx| app.filter_dialog(ctx),
    );
    assert_eq!(
        app.dialogs.data.filter_popup.as_ref().and_then(|p| p.top_dlg),
        Some((true, true, 100)),
        "switching Top-N unit from 250 Items to Percent must clamp count to 100 immediately"
    );
}
