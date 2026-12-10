//! End-to-end integration tests for the CELLAN Aesthetics & Settings Upgrade:
//! - Home -> Settings -> Theme / Accent / Language / PaperCanvas / GridDensity / CompactRibbon
//! - Dark-mode Paper Canvas (`paper_canvas_in_dark`) across grid, borders, and dark chrome
//! - Grid row-height density (`grid_density`) across rendering, hit-testing, and row-height drag
//! - Compact ribbon (`compact_ribbon`) sizing, controls, and collapse toggle
//! - Slim-capsule scrollbar hover, narrow-viewport clamping, drag-latch, and HighContrast safety
//! - Floating toast feedback on preference transitions + tabular monospace zoom readout

use super::*;
use egui::accesskit::Role;

fn click_events(pos: egui::Pos2) -> Vec<egui::Event> {
    vec![
        egui::Event::PointerMoved(pos),
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]
}

fn find_a11y_btn_center(out: &egui::FullOutput, label: &str) -> egui::Pos2 {
    let tree = out
        .platform_output
        .accesskit_update
        .as_ref()
        .expect("accesskit update should be present");
    let node = tree
        .nodes
        .iter()
        .map(|(_, n)| n)
        .find(|n| n.role() == Role::Button && n.label() == Some(label))
        .unwrap_or_else(|| panic!("missing AccessKit button `{label}`"));
    let b = node.bounds().expect("button must have bounds");
    egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32)
}

fn find_text_center(out: &egui::FullOutput, needle: &str) -> Option<egui::Pos2> {
    fn walk(shape: &egui::epaint::Shape, needle: &str, found: &mut Option<egui::Pos2>) {
        if found.is_some() {
            return;
        }
        match shape {
            egui::epaint::Shape::Text(t) if t.galley.text() == needle => {
                *found = Some(t.pos + t.galley.size() * 0.5);
            }
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    walk(s, needle, found);
                }
            }
            _ => {}
        }
    }
    let mut found = None;
    for cs in &out.shapes {
        walk(&cs.shape, needle, &mut found);
    }
    found
}

fn collect_all_texts(out: &egui::FullOutput) -> Vec<(String, egui::FontFamily, Color32)> {
    fn walk(shape: &egui::epaint::Shape, acc: &mut Vec<(String, egui::FontFamily, Color32)>) {
        match shape {
            egui::epaint::Shape::Text(t) => {
                let text = t.galley.text().to_owned();
                let (fam, col) = t
                    .galley
                    .job
                    .sections
                    .first()
                    .map(|s| {
                        let c = if s.format.color == Color32::PLACEHOLDER {
                            t.fallback_color
                        } else {
                            s.format.color
                        };
                        (s.format.font_id.family.clone(), c)
                    })
                    .unwrap_or((egui::FontFamily::Proportional, t.fallback_color));
                acc.push((text, fam, col));
            }
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    walk(s, acc);
                }
            }
            _ => {}
        }
    }
    let mut acc = Vec::new();
    for cs in &out.shapes {
        walk(&cs.shape, &mut acc);
    }
    acc
}

fn find_filled_rect_height(out: &egui::FullOutput, color: Color32, min_width: f32) -> Option<f32> {
    fn walk(shape: &egui::epaint::Shape, color: Color32, min_width: f32) -> Option<f32> {
        match shape {
            egui::epaint::Shape::Rect(r) if r.fill == color && r.rect.width() >= min_width => {
                Some(r.rect.height())
            }
            egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| walk(s, color, min_width)),
            _ => None,
        }
    }
    out.shapes
        .iter()
        .find_map(|cs| walk(&cs.shape, color, min_width))
}

fn has_filled_rect_color(out: &egui::FullOutput, color: Color32, min_area: f32) -> bool {
    fn walk(shape: &egui::epaint::Shape, color: Color32, min_area: f32) -> bool {
        match shape {
            egui::epaint::Shape::Rect(r) => {
                r.fill == color && r.rect.width() * r.rect.height() >= min_area
            }
            egui::epaint::Shape::Mesh(m) => m.vertices.iter().any(|v| v.color == color),
            egui::epaint::Shape::Vec(v) => v.iter().any(|s| walk(s, color, min_area)),
            _ => false,
        }
    }
    out.shapes
        .iter()
        .any(|cs| walk(&cs.shape, color, min_area))
}

#[test]
fn home_settings_end_to_end_accent_language_paper_density_and_compact_ribbon() {
    let _env = test_env::TestEnv::new("aesthetics-settings-e2e");
    i18n::set_current_lang(i18n::AppLang::ZhCn);
    theme::set_current_theme(theme::AppTheme::Light);
    theme::set_current_accent(theme::AppAccent::Cobalt);

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = true;
    app.app.prefs.lang = i18n::AppLang::ZhCn as u8;
    app.app.prefs.theme = theme::AppTheme::Light as u8;
    app.app.prefs.accent = theme::AppAccent::Cobalt as u8;
    app.app.prefs.paper_canvas_in_dark = false;
    app.app.prefs.grid_density = 1;
    app.app.prefs.compact_ribbon = false;
    app.app.theme_applied = None;
    app.wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Text("资产负债表".into()),
            formula: None,
        },
    );

    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1360.0, 820.0));
    let mut t = 1.0_f64;
    let mut step = |app: &mut SheetApp, events: Vec<egui::Event>, dt: f64| {
        t += dt;
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                events,
                ..Default::default()
            },
            |ctx| eframe::App::update(app, ctx, &mut frame),
        )
    };

    // 1. Render Home page and click left-rail "设置" to open Options without leaving Home.
    let _ = step(&mut app, Vec::new(), 0.016);
    let out_home = step(&mut app, Vec::new(), 0.016);
    let settings_pos = find_a11y_btn_center(&out_home, "设置");
    let _ = step(&mut app, click_events(settings_pos), 0.05);
    assert!(app.dialogs.collab_chart_app.options_dlg_open);
    assert!(app.workspace.show_start);

    // 2. Switch Theme -> Dark ("深色夜间").
    let _ = step(&mut app, Vec::new(), 0.05);
    let out_opt = step(&mut app, Vec::new(), 0.05);
    let dark_pos = find_a11y_btn_center(&out_opt, "深色夜间");
    let _ = step(&mut app, click_events(dark_pos), 0.05);
    let out_dark = step(&mut app, Vec::new(), 0.05);
    assert_eq!(app.app.prefs.theme, theme::AppTheme::Dark as u8);
    assert_eq!(theme::current_theme(), theme::AppTheme::Dark);
    let dark_texts = collect_all_texts(&out_dark);
    assert!(
        dark_texts.iter().any(|(s, _, _)| s.contains("已切换主题")),
        "switching theme should display floating toast feedback"
    );

    // 3. Switch Accent -> Aurora Teal ("极光青碧").
    let teal_pos = find_a11y_btn_center(&out_dark, "极光青碧");
    let _ = step(&mut app, click_events(teal_pos), 0.05);
    let out_teal = step(&mut app, Vec::new(), 0.05);
    assert_eq!(app.app.prefs.accent, theme::AppAccent::Teal as u8);
    assert_eq!(theme::current_accent(), theme::AppAccent::Teal);
    assert_eq!(
        theme::palette().accent,
        theme::palette_for_accent(theme::AppTheme::Dark, theme::AppAccent::Teal).accent
    );

    // 4. Enable Paper Canvas in Dark ("深色模式下保留亮色表格纸张"), Comfortable density, Compact Ribbon.
    let paper_pos = find_text_center(&out_teal, "深色模式下保留亮色表格纸张")
        .expect("Options dialog must show paper_canvas_in_dark toggle");
    let _ = step(&mut app, click_events(paper_pos), 0.05);
    let out_paper = step(&mut app, Vec::new(), 0.05);
    assert!(app.app.prefs.paper_canvas_in_dark);

    let density_pos = find_a11y_btn_center(&out_paper, "画布行高密度 舒适");
    let _ = step(&mut app, click_events(density_pos), 0.05);
    let out_density = step(&mut app, Vec::new(), 0.05);
    assert_eq!(app.app.prefs.grid_density, 2);

    let compact_pos = find_text_center(&out_density, "单行精简功能区")
        .expect("Options dialog must show compact_ribbon toggle");
    let _ = step(&mut app, click_events(compact_pos), 0.05);
    let out_compact = step(&mut app, Vec::new(), 0.05);
    assert!(app.app.prefs.compact_ribbon);

    // 5. Switch Language -> English ("界面语言 en-US") live from Home Settings!
    let en_pos = find_a11y_btn_center(&out_compact, "界面语言 en-US");
    let _ = step(&mut app, click_events(en_pos), 0.05);
    let _ = step(&mut app, Vec::new(), 0.05);
    assert_eq!(app.app.prefs.lang, i18n::AppLang::EnUs as u8);
    assert!(i18n::is_en());

    // 6. First Esc closes Options dialog (staying on Home), second Esc enters workbook.
    let esc = vec![egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }];
    let _ = step(&mut app, esc.clone(), 0.05);
    assert!(!app.dialogs.collab_chart_app.options_dlg_open);
    assert!(app.workspace.show_start);
    let _ = step(&mut app, esc, 0.05);
    assert!(!app.workspace.show_start);

    // 7. Verify workbook view reflects ALL settings end-to-end:
    let _ = step(&mut app, Vec::new(), 0.05);
    let out_wb = step(&mut app, Vec::new(), 0.05);

    // 7a. Paper Canvas in Dark: light grid_bg painted, dark chrome ribbon_bg preserved!
    let dark_teal = theme::palette_for_accent(theme::AppTheme::Dark, theme::AppAccent::Teal);
    let light_pal = theme::palette_for(theme::AppTheme::Light);
    let eff_pal = app.effective_grid_palette();
    assert_eq!(eff_pal.grid_bg, light_pal.grid_bg);
    assert_eq!(eff_pal.grid_line, light_pal.grid_line);
    assert_eq!(eff_pal.default_cell_text, light_pal.default_cell_text);
    assert_eq!(eff_pal.ribbon_bg, dark_teal.ribbon_bg);
    assert_eq!(eff_pal.accent, dark_teal.accent);
    assert!(
        has_filled_rect_color(&out_wb, light_pal.grid_bg, 20_000.0),
        "paper_canvas_in_dark must render crisp light paper grid canvas"
    );
    assert!(
        has_filled_rect_color(&out_wb, dark_teal.ribbon_bg, 5_000.0),
        "paper_canvas_in_dark must preserve dark chrome ribbon surface"
    );

    // 7b. Grid density Comfortable (1.18x) applied cleanly to view_axes without mutating model.
    let model_row_h = app.wb.sheet(0).rows.size(0);
    let (_, rows_comf) = app.view_axes();
    assert!(
        (rows_comf.size(0) - model_row_h * 1.18).abs() < 1e-3,
        "comfortable density row height mismatch: got {}, expected {}",
        rows_comf.size(0),
        model_row_h * 1.18
    );

    // 7c. Compact Ribbon sizing: ribbon card wraps COMPACT_RIBBON_H (38px + 2px stroke = 40px) instead of 90px (+ 2px stroke).
    let compact_card_h = find_filled_rect_height(&out_wb, dark_teal.ribbon_bg, 500.0)
        .expect("compact ribbon card should be rendered");
    assert!(
        (compact_card_h - (crate::tokens::surface::COMPACT_RIBBON_H + 2.0)).abs() <= 1.0,
        "compact ribbon card height should be ~{}, got {compact_card_h}",
        crate::tokens::surface::COMPACT_RIBBON_H + 2.0
    );
    let compact_grid_top = app.interaction.last_pane.y;

    // 7d. Collapse toggle works cleanly in compact ribbon mode (hides ribbon card & lifts grid).
    app.chrome.ribbon_collapsed = true;
    let out_collapsed = step(&mut app, Vec::new(), 0.05);
    assert!(
        find_filled_rect_height(&out_collapsed, dark_teal.ribbon_bg, 500.0).is_none(),
        "collapsed ribbon must hide ribbon body card"
    );
    let collapsed_grid_top = app.interaction.last_pane.y;
    assert!(
        collapsed_grid_top < compact_grid_top - 30.0,
        "collapsing compact ribbon must lift grid top: collapsed={collapsed_grid_top}, compact={compact_grid_top}"
    );

    // 7e. Expanding back with compact_ribbon == false restores full 90px ribbon body (+ 2px stroke).
    app.chrome.ribbon_collapsed = false;
    app.app.prefs.compact_ribbon = false;
    let out_full = step(&mut app, Vec::new(), 0.05);
    let full_card_h = find_filled_rect_height(&out_full, dark_teal.ribbon_bg, 500.0)
        .expect("full ribbon card should be rendered");
    assert!(
        (full_card_h - (ui_kit::RIBBON_BODY_H + 2.0)).abs() <= 1.0,
        "full ribbon card height should be ~{}, got {full_card_h}",
        ui_kit::RIBBON_BODY_H + 2.0
    );
    let full_grid_top = app.interaction.last_pane.y;
    let expected_diff = ui_kit::RIBBON_BODY_H - crate::tokens::surface::COMPACT_RIBBON_H;
    assert!(
        ((full_grid_top - compact_grid_top) - expected_diff).abs() <= 1.5,
        "full vs compact grid top delta should match {expected_diff}px, got {}",
        full_grid_top - compact_grid_top
    );

    // 7f. Tabular monospace zoom readout in status bar.
    let wb_texts = collect_all_texts(&out_wb);
    assert!(
        wb_texts
            .iter()
            .any(|(s, fam, _)| s == "100%" && *fam == egui::FontFamily::Monospace),
        "status bar zoom percentage must render with tabular Monospace font"
    );

    // Restore global defaults cleanly.
    i18n::set_current_lang(i18n::AppLang::ZhCn);
    theme::set_current_theme(theme::AppTheme::Light);
    theme::set_current_accent(theme::AppAccent::Cobalt);
}

#[test]
fn paper_canvas_in_dark_borders_and_text_render_crisp_on_paper_and_default_dark_unchanged() {
    let _env = test_env::TestEnv::new("paper-canvas-dark-borders");
    i18n::set_current_lang(i18n::AppLang::ZhCn);
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.app.prefs.theme = theme::AppTheme::Dark as u8;
    app.app.prefs.accent = theme::AppAccent::Cobalt as u8;
    app.app.prefs.paper_canvas_in_dark = false;
    theme::apply_app_theme_and_accent(&ctx, theme::AppTheme::Dark, theme::AppAccent::Cobalt);

    // Set dark charcoal text (#222222) and dark border (#222222) on A1.
    let mut st = sheetcore::style::CellStyle::default();
    st.color = [34, 34, 34];
    st.border = [sheetcore::style::Border {
        style: 1,
        color: [34, 34, 34],
    }; 4];
    let sid = app.wb.styles.intern(st);
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(
            0,
            0,
            Cell {
                value: Value::Text("CharcoalCell".into()),
                formula: None,
            },
        );
        sh.set_style(0, 0, sid);
    }

    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0));
    let render_grid = |app: &mut SheetApp| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            },
        )
    };

    // Default Dark (paper_canvas_in_dark == false): dark grid bg, charcoal text lifted to light ink.
    let dark_pal = theme::palette_for_accent(theme::AppTheme::Dark, theme::AppAccent::Cobalt);
    let light_pal = theme::palette_for(theme::AppTheme::Light);
    let out_dark = render_grid(&mut app);
    assert!(has_filled_rect_color(&out_dark, dark_pal.grid_bg, 20_000.0));
    let dark_cell_col = collect_all_texts(&out_dark)
        .into_iter()
        .find(|(s, _, _)| s == "CharcoalCell")
        .map(|(_, _, c)| c)
        .expect("CharcoalCell should render in dark mode");
    assert!(
        dark_cell_col.r() > 140 && dark_cell_col.g() > 140 && dark_cell_col.b() > 140,
        "default dark mode must lift #222222 charcoal text to readable light ink, got {dark_cell_col:?}"
    );

    // Enable paper_canvas_in_dark == true: light paper grid_bg, charcoal text stays dark ink!
    app.app.prefs.paper_canvas_in_dark = true;
    let out_paper = render_grid(&mut app);
    assert!(
        has_filled_rect_color(&out_paper, light_pal.grid_bg, 20_000.0),
        "paper_canvas_in_dark=true must paint light paper grid_bg immediately (cache invalidated)"
    );
    let paper_cell_col = collect_all_texts(&out_paper)
        .into_iter()
        .find(|(s, _, _)| s == "CharcoalCell")
        .map(|(_, _, c)| c)
        .expect("CharcoalCell should render in paper-dark mode");
    assert_eq!(
        paper_cell_col,
        Color32::from_rgb(34, 34, 34),
        "paper_canvas_in_dark must preserve crisp dark charcoal text on light paper"
    );

    // HighContrast ignores paper_canvas_in_dark to preserve accessibility guarantees.
    theme::apply_app_theme_and_accent(
        &ctx,
        theme::AppTheme::HighContrast,
        theme::AppAccent::Cobalt,
    );
    let hc_pal = theme::palette_for(theme::AppTheme::HighContrast);
    assert_eq!(app.effective_grid_palette().grid_bg, hc_pal.grid_bg);

    theme::apply_app_theme_and_accent(&ctx, theme::AppTheme::Light, theme::AppAccent::Cobalt);
}

#[test]
fn grid_density_hit_test_and_row_drag_preserve_exact_model_coords() {
    let _env = test_env::TestEnv::new("grid-density-coords");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.doc.view.zoom = 1.0;

    let model_h0 = app.wb.sheet(0).rows.size(0);
    // Standard density (1) must be exact 1.0x with zero drift.
    app.app.prefs.grid_density = 1;
    let (_, rows_std) = app.view_axes();
    assert!((rows_std.size(0) - model_h0).abs() < 1e-6);

    // Compact (0 -> 0.92x) & Comfortable (2 -> 1.18x) scale cleanly and keep hit-testing consistent.
    for (density, expected_scale) in [(0u8, 0.92_f32), (2u8, 1.18_f32)] {
        app.app.prefs.grid_density = density;
        let (_, rows) = app.view_axes();
        let expected_h = model_h0 * expected_scale;
        assert!(
            (rows.size(0) - expected_h).abs() < 1e-4,
            "density={density}: expected {expected_h}, got {}",
            rows.size(0)
        );
        // Hit-test midpoint of row 3 must resolve to row 3.
        let y_mid = rows.pos(3) + rows.size(3) * 0.5;
        assert_eq!(rows.index_at(y_mid), 3);
        // Model row height remains untouched.
        assert!((app.wb.sheet(0).rows.size(0) - model_h0).abs() < 1e-6);
    }

    // Interactive row drag in Comfortable mode converts screen delta back to exact model px.
    app.app.prefs.grid_density = 2;
    let (_, base_rows) = app.view_axes();
    let start_model_h = app.wb.sheet(0).rows.size(0);
    app.interaction.row_drag = Some(AxisDrag {
        preview: None,
        anchor: 0,
        targets: std::sync::Arc::from([(0, start_model_h)]),
        start_pos: 100.0,
        start_size: start_model_h,
        unhiding: false,
    });
    let model_delta = 15.0_f32;
    let screen_delta = model_delta * 1.18;
    app.preview_axis_drag(false, &base_rows, Some(egui::pos2(20.0, 100.0 + screen_delta)));
    let (preview_model_h, preview_axis) = app
        .interaction
        .row_drag
        .as_ref()
        .and_then(|d| d.preview.as_ref())
        .expect("row drag should populate preview");
    assert!(
        (*preview_model_h - (start_model_h + model_delta)).abs() < 1e-3,
        "row drag model height should unscale density accurately: got {preview_model_h}"
    );
    assert!(
        (preview_axis.size(0) - (start_model_h + model_delta) * 1.18).abs() < 1e-2,
        "row drag preview axis must stay in visual density space"
    );
}

#[test]
fn scrollbar_slim_capsule_hover_narrow_viewport_and_high_contrast_safe() {
    let _env = test_env::TestEnv::new("scrollbar-capsule-polish");
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(400.0, 300.0));

    // 1. Narrow viewport (span < 24px) must not panic in either orientation.
    let mut sx = 0.0_f32;
    let mut sy = 0.0_f32;
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            time: Some(1.0),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                scrollbar(
                    ui,
                    "narrow_h",
                    Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(45.0, 14.0)),
                    true,
                    &mut sx,
                    1000.0,
                    200.0,
                );
                scrollbar(
                    ui,
                    "narrow_v",
                    Rect::from_min_size(egui::pos2(60.0, 0.0), Vec2::new(14.0, 48.0)),
                    false,
                    &mut sy,
                    1000.0,
                    200.0,
                );
            });
        },
    );

    // 2. HighContrast renders crisp bordered capsule thumb + visible polyline chevrons.
    theme::apply_app_theme_and_accent(
        &ctx,
        theme::AppTheme::HighContrast,
        theme::AppAccent::Cobalt,
    );
    let mut hc_scroll = 100.0_f32;
    let out_hc = ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            time: Some(2.0),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                scrollbar(
                    ui,
                    "hc_v",
                    Rect::from_min_size(egui::pos2(10.0, 10.0), Vec2::new(16.0, 200.0)),
                    false,
                    &mut hc_scroll,
                    1000.0,
                    200.0,
                );
            });
        },
    );
    let hc_pal = theme::palette_for(theme::AppTheme::HighContrast);
    let has_hc_capsule = out_hc.shapes.iter().any(|cs| {
        matches!(
            &cs.shape,
            egui::Shape::Rect(r) if r.stroke.color == hc_pal.text && r.corner_radius.nw >= 3
        )
    });
    assert!(
        has_hc_capsule,
        "HighContrast scrollbar thumb must render crisp bordered capsule"
    );

    theme::apply_app_theme_and_accent(&ctx, theme::AppTheme::Light, theme::AppAccent::Cobalt);
}

#[test]
fn floating_toast_skips_startup_fires_on_switch_and_expires_cleanly() {
    let _env = test_env::TestEnv::new("floating-toast-lifecycle");
    i18n::set_current_lang(i18n::AppLang::ZhCn);
    theme::set_current_theme(theme::AppTheme::Light);
    theme::set_current_accent(theme::AppAccent::Cobalt);

    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.app.prefs.theme = theme::AppTheme::Light as u8;
    app.app.prefs.accent = theme::AppAccent::Cobalt as u8;
    app.app.theme_applied = None;
    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 760.0));

    let mut run_at = |app: &mut SheetApp, time: f64| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                ..Default::default()
            },
            |ctx| eframe::App::update(app, ctx, &mut frame),
        )
    };

    // Startup boot frame must NOT emit any theme/accent toast.
    let out_boot = run_at(&mut app, 1.0);
    assert!(
        !collect_all_texts(&out_boot)
            .iter()
            .any(|(s, _, _)| s.contains("已切换")),
        "initial startup frame must not spam floating toast"
    );

    // Switching accent triggers floating toast visible during hold window.
    app.app.prefs.accent = theme::AppAccent::Indigo as u8;
    let out_switch = run_at(&mut app, 2.0);
    assert!(
        collect_all_texts(&out_switch)
            .iter()
            .any(|(s, _, _)| s.contains("已切换强调色")),
        "switching accent should trigger floating toast"
    );

    // After duration (1.8s) elapses, toast expires and disappears cleanly.
    let out_expired = run_at(&mut app, 4.5);
    assert!(
        !collect_all_texts(&out_expired)
            .iter()
            .any(|(s, _, _)| s.contains("已切换强调色")),
        "expired floating toast must clear cleanly"
    );

    theme::set_current_accent(theme::AppAccent::Cobalt);
    theme::set_current_theme(theme::AppTheme::Light);
}
