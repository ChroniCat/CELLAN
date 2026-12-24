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

    // 7f. Tabular numeral zoom readout in status bar (`cell-tabular` when installed, Monospace fallback).
    let wb_texts = collect_all_texts(&out_wb);
    let tabular_fam = crate::system_fonts::tabular_family();
    assert!(
        wb_texts.iter().any(|(s, fam, _)| {
            s == "100%" && (*fam == tabular_fam || *fam == egui::FontFamily::Monospace)
        }),
        "status bar zoom percentage must render with tabular numeral font"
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

struct WinChromeTestGuard;

impl Drop for WinChromeTestGuard {
    fn drop(&mut self) {
        win_chrome::set_test_mica_active(None);
        win_chrome::set_test_viewport_transparent(None);
        win_chrome::set_test_mica_supported(None);
        theme::set_current_accent(theme::AppAccent::Cobalt);
        theme::set_current_theme(theme::AppTheme::Light);
        i18n::set_current_lang(i18n::AppLang::ZhCn);
    }
}

fn has_filled_rect_covering(out: &egui::FullOutput, color: Color32, pt: egui::Pos2) -> bool {
    fn point_in_tri(p: egui::Pos2, a: egui::Pos2, b: egui::Pos2, c: egui::Pos2) -> bool {
        let cross = |o: egui::Pos2, u: egui::Pos2, v: egui::Pos2| {
            (u.x - o.x) * (v.y - o.y) - (u.y - o.y) * (v.x - o.x)
        };
        let d1 = cross(p, a, b);
        let d2 = cross(p, b, c);
        let d3 = cross(p, c, a);
        let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
        let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
        !(has_neg && has_pos)
    }
    fn walk(shape: &egui::epaint::Shape, color: Color32, pt: egui::Pos2) -> bool {
        match shape {
            egui::epaint::Shape::Rect(r) => r.fill == color && r.rect.contains(pt),
            egui::epaint::Shape::Mesh(m) => m.indices.chunks_exact(3).any(|tri| {
                let (Some(v0), Some(v1), Some(v2)) = (
                    m.vertices.get(tri[0] as usize),
                    m.vertices.get(tri[1] as usize),
                    m.vertices.get(tri[2] as usize),
                ) else {
                    return false;
                };
                v0.color == color
                    && v1.color == color
                    && v2.color == color
                    && point_in_tri(pt, v0.pos, v1.pos, v2.pos)
            }),
            egui::epaint::Shape::Vec(v) => v.iter().any(|s| walk(s, color, pt)),
            _ => false,
        }
    }
    out.shapes.iter().any(|cs| walk(&cs.shape, color, pt))
}

fn key_press_event(key: egui::Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

#[test]
fn win11_mica_backdrop_capability_toggle_hc_fallback_and_opaque_grid() {
    let _env = test_env::TestEnv::new("wave2-mica-backdrop-e2e");
    let _guard = WinChromeTestGuard;

    // 1. Pure viewport transparency & backdrop preference decision gates.
    assert!(win_chrome::should_enable_transparent_viewport(true, false, true));
    assert!(!win_chrome::should_enable_transparent_viewport(false, false, true));
    assert!(!win_chrome::should_enable_transparent_viewport(true, true, true));
    assert!(!win_chrome::should_enable_transparent_viewport(true, false, false));
    win_chrome::set_test_mica_supported(Some(true));
    assert_eq!(
        win_chrome::preferred_backdrop(true, false),
        win_chrome::SystemBackdrop::MicaAlt
    );
    assert_eq!(
        win_chrome::preferred_backdrop(false, false),
        win_chrome::SystemBackdrop::None
    );
    assert_eq!(
        win_chrome::preferred_backdrop(true, true),
        win_chrome::SystemBackdrop::None
    );
    win_chrome::set_test_mica_supported(Some(false));
    assert_eq!(
        win_chrome::preferred_backdrop(true, false),
        win_chrome::SystemBackdrop::None
    );

    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    app.app.prefs.theme = theme::AppTheme::Light as u8;
    app.app.prefs.accent = theme::AppAccent::Cobalt as u8;
    app.app.prefs.mica_backdrop = true;
    app.app.theme_applied = None;
    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 760.0));
    let mut t = 1.0_f64;
    let mut step = |app: &mut SheetApp| {
        t += 0.05;
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                ..Default::default()
            },
            |ctx| eframe::App::update(app, ctx, &mut frame),
        )
    };

    // 2. Active Win11 Mica on transparent viewport:
    //    - clear_color() returns Rgba::TRANSPARENT
    //    - titlebar uses translucent Mica tint (alpha < 255)
    //    - main worksheet grid & Ribbon remain 100% opaque (alpha == 255) for crisp ClearType.
    win_chrome::set_test_mica_supported(Some(true));
    win_chrome::set_test_viewport_transparent(Some(true));
    win_chrome::set_test_mica_active(Some(true));
    let _ = step(&mut app);
    let out_mica = step(&mut app);
    let light_pal = theme::palette_for_accent(theme::AppTheme::Light, theme::AppAccent::Cobalt);
    assert_eq!(
        eframe::App::clear_color(&*app, &ctx.style().visuals),
        egui::Rgba::TRANSPARENT.to_array(),
        "clear_color must be transparent when Mica is active on a transparent viewport"
    );
    assert_eq!(
        wps_chrome::title_bar_mica_active_opt(&ctx),
        Some(true),
        "titlebar mica flag must be active"
    );
    let title_mica = light_pal.title_bg_mica(true);
    assert!(title_mica.a() < 255);
    assert!(
        has_filled_rect_color(&out_mica, title_mica, 1000.0),
        "titlebar must paint translucent Mica tint when active"
    );
    assert_eq!(light_pal.grid_bg.a(), 255);
    assert_eq!(light_pal.ribbon_bg.a(), 255);
    assert!(
        has_filled_rect_color(&out_mica, light_pal.grid_bg, 10_000.0),
        "main worksheet grid must stay 100% opaque under Mica"
    );
    assert!(
        has_filled_rect_color(&out_mica, light_pal.ribbon_bg, 5_000.0),
        "Ribbon surface must stay 100% opaque under Mica"
    );

    // 3. Home page left rail uses translucent Mica tint while Home main pane remains opaque.
    app.workspace.show_start = true;
    let out_home_mica = step(&mut app);
    let rail_mica = light_pal.rail_bg_mica(true);
    assert!(rail_mica.a() < 255);
    assert!(
        has_filled_rect_color(&out_home_mica, rail_mica, 5_000.0),
        "Home left rail must paint translucent Mica tint when active"
    );
    assert_eq!(light_pal.page_bg.a(), 255);
    assert!(
        has_filled_rect_color(&out_home_mica, light_pal.page_bg, 10_000.0),
        "Home main content area must remain 100% opaque"
    );

    // 4. Toggling prefs.mica_backdrop off falls back to opaque clear_color, titlebar & Home rail.
    app.app.prefs.mica_backdrop = false;
    win_chrome::set_test_mica_active(Some(false));
    let out_home_opaque = step(&mut app);
    assert_eq!(
        wps_chrome::title_bar_mica_active_opt(&ctx),
        Some(false),
        "disabling mica_backdrop must clear titlebar mica flag"
    );
    assert_eq!(
        eframe::App::clear_color(&*app, &ctx.style().visuals)[3],
        1.0,
        "clear_color must be fully opaque when mica_backdrop is disabled"
    );
    assert!(
        has_filled_rect_color(&out_home_opaque, light_pal.title_bg, 5_000.0),
        "Home left rail must fall back to opaque title_bg when Mica is disabled"
    );

    // 5. HighContrast always overrides Mica and forces opaque clear_color & chrome.
    app.app.prefs.mica_backdrop = true;
    app.app.prefs.theme = theme::AppTheme::HighContrast as u8;
    win_chrome::set_test_mica_active(Some(true));
    let _ = step(&mut app);
    assert_eq!(
        wps_chrome::title_bar_mica_active_opt(&ctx),
        Some(false),
        "HighContrast must force Mica inactive"
    );
    assert_eq!(
        eframe::App::clear_color(&*app, &ctx.style().visuals)[3],
        1.0,
        "HighContrast must force opaque clear_color"
    );

    // 6. Non-transparent swapchain (e.g. Win10 / RDP / headless fallback) forces opaque clear_color.
    app.app.prefs.theme = theme::AppTheme::Light as u8;
    win_chrome::set_test_viewport_transparent(Some(false));
    let _ = step(&mut app);
    assert_eq!(
        wps_chrome::title_bar_mica_active_opt(&ctx),
        Some(false),
        "non-transparent viewport must disable titlebar Mica tint"
    );
    assert_eq!(
        eframe::App::clear_color(&*app, &ctx.style().visuals)[3],
        1.0,
        "non-transparent viewport must return opaque clear_color"
    );
}

#[test]
fn financial_tabular_numerals_grid_rendering_exclusions_and_cache_invalidation() {
    let _env = test_env::TestEnv::new("wave2-tabular-numerals-grid-e2e");
    let _guard = WinChromeTestGuard;

    let ctx = egui::Context::default();
    install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.app.prefs.theme = theme::AppTheme::Light as u8;
    app.app.prefs.tabular_nums = true;
    app.app.theme_applied = None;

    let num_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        format: "#,##0.00".into(),
        ..Default::default()
    });
    let bold_cur_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        format: "¥#,##0.00".into(),
        ..Default::default()
    });
    let custom_font_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        font: "宋体".into(),
        format: "#,##0.00".into(),
        ..Default::default()
    });

    {
        let sh = app.wb.sheet_mut(0);
        sh.set(
            0,
            0,
            Cell {
                value: Value::Number(12345.67),
                formula: None,
            },
        );
        sh.set_style(0, 0, num_sid);

        sh.set(
            1,
            0,
            Cell {
                value: Value::Number(9876.50),
                formula: None,
            },
        );
        sh.set_style(1, 0, bold_cur_sid);

        sh.set(
            2,
            0,
            Cell {
                value: Value::Text("SKU-001 资产".into()),
                formula: None,
            },
        );

        sh.set(
            3,
            0,
            Cell {
                value: Value::Number(888.88),
                formula: None,
            },
        );
        sh.set_style(3, 0, custom_font_sid);
    }

    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 760.0));
    let mut t = 1.0_f64;
    let mut step = |app: &mut SheetApp| {
        t += 0.05;
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                ..Default::default()
            },
            |ctx| eframe::App::update(app, ctx, &mut frame),
        )
    };

    let _ = step(&mut app);
    let out_on = step(&mut app);
    let texts_on = collect_all_texts(&out_on);
    let find_fam = |texts: &[(String, egui::FontFamily, Color32)], needle: &str| {
        texts
            .iter()
            .find(|(s, _, _)| s == needle)
            .map(|(_, fam, _)| fam.clone())
            .unwrap_or_else(|| panic!("expected cell text `{needle}` in rendered shapes"))
    };

    let expected_tab = system_fonts::tabular_family();
    let expected_tab_bold = system_fonts::tabular_bold_family();
    assert_eq!(
        find_fam(&texts_on, "12,345.67"),
        expected_tab,
        "regular formatted financial number with default font must use cell-tabular"
    );
    assert_eq!(
        find_fam(&texts_on, "¥9,876.50"),
        expected_tab_bold,
        "bold formatted currency cell with default font must use cell-tabular-bold"
    );
    let text_fam = find_fam(&texts_on, "SKU-001 资产");
    assert!(
        text_fam != expected_tab && text_fam != expected_tab_bold,
        "non-numeric label must never use cell-tabular: got {text_fam:?}"
    );
    let custom_fam = find_fam(&texts_on, "888.88");
    assert!(
        custom_fam != expected_tab && custom_fam != expected_tab_bold,
        "cell with explicit custom font override must keep custom font, not cell-tabular: got {custom_fam:?}"
    );

    // Flip prefs.tabular_nums off WITHOUT touching doc_gen -> CellCacheEpoch must auto-invalidate.
    let gen_before = app.doc_gen;
    app.app.prefs.tabular_nums = false;
    let out_off = step(&mut app);
    assert_eq!(
        app.doc_gen, gen_before,
        "flipping tabular_nums must not mutate workbook doc_gen"
    );
    let texts_off = collect_all_texts(&out_off);
    let fam_off = find_fam(&texts_off, "12,345.67");
    let bold_fam_off = find_fam(&texts_off, "¥9,876.50");
    assert!(
        fam_off != expected_tab && fam_off != expected_tab_bold,
        "disabling tabular_nums must immediately invalidate cell cache and restore default font: got {fam_off:?}"
    );
    assert!(
        bold_fam_off != expected_tab && bold_fam_off != expected_tab_bold,
        "disabling tabular_nums must immediately invalidate bold cell cache: got {bold_fam_off:?}"
    );
}

#[test]
fn live_style_preview_grid_zero_mutation_hover_and_stale_restore() {
    let _env = test_env::TestEnv::new("wave2-live-style-preview-grid-e2e");
    let _guard = WinChromeTestGuard;

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.app.prefs.theme = theme::AppTheme::Light as u8;
    app.app.prefs.compact_ribbon = false;
    app.app.theme_applied = None;
    {
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("项目".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("营收".into()), formula: None });
        sh.set(1, 1, Cell { value: Value::Number(1200.0), formula: None });
        sh.set(2, 0, Cell { value: Value::Text("成本".into()), formula: None });
        sh.set(2, 1, Cell { value: Value::Number(800.0), formula: None });
    }
    app.sel = (0, 0);
    app.sel_end = (2, 1);
    app.wb.dirty = false;
    app.undo.clear();

    let orig_dirty = app.wb.dirty;
    let orig_gen = app.doc_gen;
    let orig_tables = app.wb.sheet(0).tables.len();

    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1440.0, 820.0));
    let mut t = 1.0_f64;
    let mut step = |app: &mut SheetApp, events: Vec<egui::Event>| {
        t += 0.05;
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

    // 1. Baseline frame: no preview fill over A2 ("营收").
    let _ = step(&mut app, Vec::new());
    let out_base = step(&mut app, Vec::new());
    let rev_pos = find_text_center(&out_base, "营收").expect("cell A2 text visible");
    let good_fill = Color32::from_rgb(198, 239, 206);
    let good_ink = Color32::from_rgb(0, 97, 0);
    assert!(
        !has_filled_rect_covering(&out_base, good_fill, rev_pos),
        "baseline cell must not have Good preview fill"
    );

    // 2. Open real Ribbon Cell Styles popup ("单元格样式") and hover "好" (StyleGood).
    let styles_btn = find_text_center(&out_base, "单元格样式")
        .expect("1440px Home ribbon must expose 单元格样式 dropdown");
    let _ = step(&mut app, click_events(styles_btn));
    let out_pop = step(&mut app, Vec::new());
    let good_item = find_text_center(&out_pop, "好")
        .expect("Cell Styles gallery popup must display 好 (StyleGood)");
    // First hover frame sets LiveStylePreview in Phase 3; next frame renders grid with live preview.
    let _ = step(&mut app, vec![egui::Event::PointerMoved(good_item)]);
    let out_hover = step(&mut app, vec![egui::Event::PointerMoved(good_item)]);
    assert!(
        wps_menus::active_live_style_preview(&ctx).is_some(),
        "hovering StyleGood in Ribbon popup must activate LiveStylePreview"
    );
    assert!(
        has_filled_rect_covering(&out_hover, good_fill, rev_pos),
        "grid cell in selection must paint live StyleGood fill on hover"
    );
    assert!(
        collect_all_texts(&out_hover)
            .iter()
            .any(|(s, _, col)| s == "营收" && *col == good_ink),
        "grid cell in selection must paint live StyleGood ink on hover"
    );
    // Strict zero-mutation invariant during hover preview.
    assert_eq!(app.wb.dirty, orig_dirty);
    assert_eq!(app.doc_gen, orig_gen);
    assert!(!app.undo.can_undo());
    assert_eq!(app.wb.sheet(0).style_of(0, 0), 0);
    assert_eq!(app.wb.sheet(0).style_of(1, 0), 0);

    // 3. Close popup via Escape and move pointer away -> stale expiration restores clean grid.
    let _ = step(&mut app, vec![key_press_event(egui::Key::Escape)]);
    let _ = step(&mut app, vec![egui::Event::PointerMoved(egui::pos2(10.0, 10.0))]);
    let out_restored = step(&mut app, vec![egui::Event::PointerMoved(egui::pos2(10.0, 10.0))]);
    assert!(
        wps_menus::active_live_style_preview(&ctx).is_none(),
        "closing popup and advancing stale passes must clear LiveStylePreview"
    );
    assert!(
        !has_filled_rect_covering(&out_restored, good_fill, rev_pos),
        "cell background must restore immediately after preview expires"
    );

    // 4. Table style live preview ("TableStyleMedium7") paints table header fill on B1 without creating a Table.
    //    (Use B1 "金额" rather than active cell A1 "项目", which is also mirrored in the formula bar.)
    let hdr_pos = find_text_center(&out_restored, "金额").expect("cell B1 header text visible");
    let (expected_hdr_rgb, _, _, _, _) =
        sheetcore::table::table_style_palette("TableStyleMedium7");
    let expected_hdr_col =
        Color32::from_rgb(expected_hdr_rgb[0], expected_hdr_rgb[1], expected_hdr_rgb[2]);
    wps_menus::set_live_style_preview(
        &ctx,
        wps_menus::LiveStylePreview {
            table_style_name: Some("TableStyleMedium7".to_owned()),
            pass: ctx.cumulative_pass_nr(),
            ..Default::default()
        },
    );
    let out_table_prev = step(&mut app, Vec::new());
    assert!(
        has_filled_rect_covering(&out_table_prev, expected_hdr_col, hdr_pos),
        "table style live preview must paint header fill over selection top row"
    );
    assert_eq!(app.wb.dirty, orig_dirty);
    assert_eq!(app.doc_gen, orig_gen);
    assert!(!app.undo.can_undo());
    assert_eq!(app.wb.sheet(0).tables.len(), orig_tables);

    // Advance stale passes -> table preview expires cleanly.
    let _ = step(&mut app, Vec::new());
    let out_table_done = step(&mut app, Vec::new());
    assert!(wps_menus::active_live_style_preview(&ctx).is_none());
    assert!(
        !has_filled_rect_covering(&out_table_done, expected_hdr_col, hdr_pos),
        "table style live preview must vanish cleanly after stale passes"
    );
}

#[test]
fn status_bar_quick_appearance_popover_live_switches_all_controls() {
    let _env = test_env::TestEnv::new("wave2-status-appearance-popover-e2e");
    let _guard = WinChromeTestGuard;
    win_chrome::set_test_mica_supported(Some(true));

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.app.prefs.theme = theme::AppTheme::Light as u8;
    app.app.prefs.accent = theme::AppAccent::Cobalt as u8;
    app.app.prefs.grid_density = 1;
    app.app.prefs.paper_canvas_in_dark = false;
    app.app.prefs.compact_ribbon = false;
    app.app.prefs.tabular_nums = true;
    app.app.prefs.mica_backdrop = true;
    app.app.theme_applied = None;

    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1360.0, 820.0));
    let mut t = 1.0_f64;
    let mut step = |app: &mut SheetApp, events: Vec<egui::Event>| {
        t += 0.05;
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

    // 1. Click status bar "切换主题" button to open floating Quick Appearance Popover.
    let _ = step(&mut app, Vec::new());
    let out_base = step(&mut app, Vec::new());
    assert!(!frame_pipeline::status_appearance_popover_open(&ctx));
    let trigger = find_a11y_btn_center(&out_base, "切换主题");
    let _ = step(&mut app, click_events(trigger));
    let out_pop = step(&mut app, Vec::new());
    assert!(
        frame_pipeline::status_appearance_popover_open(&ctx),
        "clicking status bar appearance trigger must open quick appearance popover"
    );

    // 2. Switch Theme -> Dark, Accent -> Indigo, Grid Density -> Comfortable (2).
    let dark_btn = find_a11y_btn_center(&out_pop, theme::AppTheme::Dark.label());
    let _ = step(&mut app, click_events(dark_btn));
    let out_pop = step(&mut app, Vec::new());
    assert_eq!(app.app.prefs.theme, theme::AppTheme::Dark as u8);
    assert_eq!(theme::current_theme(), theme::AppTheme::Dark);

    let indigo_btn = find_a11y_btn_center(&out_pop, theme::AppAccent::Indigo.label());
    let _ = step(&mut app, click_events(indigo_btn));
    let out_pop = step(&mut app, Vec::new());
    assert_eq!(app.app.prefs.accent, theme::AppAccent::Indigo as u8);
    assert_eq!(theme::current_accent(), theme::AppAccent::Indigo);

    let comf_btn = find_a11y_btn_center(&out_pop, "外观密度 舒适");
    let _ = step(&mut app, click_events(comf_btn));
    let out_pop = step(&mut app, Vec::new());
    assert_eq!(app.app.prefs.grid_density, 2);

    // 3. Toggle paper_canvas_in_dark, compact_ribbon, tabular_nums, and mica_backdrop live.
    let paper_pos = find_text_center(&out_pop, "深色模式下保留亮色表格纸张")
        .expect("paper canvas checkbox visible in popover");
    let _ = step(&mut app, click_events(paper_pos));
    let out_pop = step(&mut app, Vec::new());
    assert!(app.app.prefs.paper_canvas_in_dark);

    let compact_pos =
        find_text_center(&out_pop, "单行精简功能区").expect("compact ribbon checkbox visible");
    let _ = step(&mut app, click_events(compact_pos));
    let out_pop = step(&mut app, Vec::new());
    assert!(app.app.prefs.compact_ribbon);

    let tnum_pos =
        find_text_center(&out_pop, "等宽数字").expect("tabular numerals checkbox visible");
    let _ = step(&mut app, click_events(tnum_pos));
    let out_pop = step(&mut app, Vec::new());
    assert!(!app.app.prefs.tabular_nums);

    let mica_pos =
        find_text_center(&out_pop, "Win11 云母透明材质").expect("Mica toggle visible when supported");
    let _ = step(&mut app, click_events(mica_pos));
    let _ = step(&mut app, Vec::new());
    assert!(!app.app.prefs.mica_backdrop);

    // Verify all toggles persisted to disk immediately.
    let loaded = ui_prefs::UiPrefs::load();
    assert_eq!(loaded.theme, theme::AppTheme::Dark as u8);
    assert_eq!(loaded.accent, theme::AppAccent::Indigo as u8);
    assert_eq!(loaded.grid_density, 2);
    assert!(loaded.paper_canvas_in_dark);
    assert!(loaded.compact_ribbon);
    assert!(!loaded.tabular_nums);
    assert!(!loaded.mica_backdrop);

    // 4. When Win11 Mica is unsupported, the Mica checkbox is cleanly hidden.
    win_chrome::set_test_mica_supported(Some(false));
    let out_no_mica = step(&mut app, Vec::new());
    assert!(
        find_text_center(&out_no_mica, "Win11 云母透明材质").is_none(),
        "Mica checkbox must be hidden on non-Win11 / unsupported environments"
    );

    // 5. Pressing Escape dismisses the popover cleanly.
    let _ = step(&mut app, vec![key_press_event(egui::Key::Escape)]);
    assert!(
        !frame_pipeline::status_appearance_popover_open(&ctx),
        "Escape must dismiss quick appearance popover"
    );
}

#[test]
fn wave2_home_templates_compact_find_bar_and_resize_hud_integration() {
    let _env = test_env::TestEnv::new("wave2-home-find-hud-e2e");
    let _guard = WinChromeTestGuard;

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = true;
    app.app.prefs.theme = theme::AppTheme::Light as u8;
    app.app.theme_applied = None;

    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1360.0, 820.0));
    let mut t = 1.0_f64;
    let mut step = |app: &mut SheetApp, events: Vec<egui::Event>| {
        t += 0.05;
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

    // 1. Default Home stays minimal (no templates gallery cards cluttering default Home),
    //    clicking left-rail "模板库" opens full Templates gallery, and Escape returns cleanly to Home.
    let _ = step(&mut app, Vec::new());
    let out_home = step(&mut app, Vec::new());
    let home_texts = collect_all_texts(&out_home);
    assert!(
        home_texts.iter().any(|(s, _, _)| s == "最近打开"),
        "default Home must keep minimal recent files layout"
    );
    let first_tpl_name = templates::ALL[templates::FINANCIAL_SHOWCASE_INDICES[0]].display_name();
    assert!(
        !home_texts.iter().any(|(s, _, _)| s == first_tpl_name),
        "default Home view must not clutter screen with template gallery cards"
    );

    let tpl_nav = find_a11y_btn_center(&out_home, "模板库");
    let _ = step(&mut app, click_events(tpl_nav));
    let out_tpl = step(&mut app, Vec::new());
    let tpl_texts = collect_all_texts(&out_tpl);
    assert!(
        tpl_texts.iter().any(|(s, _, _)| s == first_tpl_name),
        "Templates gallery view must display template cards"
    );

    // Escape from Templates returns to Home without exiting start page.
    let _ = step(&mut app, vec![key_press_event(egui::Key::Escape)]);
    let out_back_home = step(&mut app, Vec::new());
    assert!(app.workspace.show_start, "Escape from Templates should return to Home first");
    assert!(
        collect_all_texts(&out_back_home)
            .iter()
            .any(|(s, _, _)| s == "最近打开"),
        "Escape from Templates must restore minimal Home layout"
    );

    // 2. Compact floating Find bar integrates cleanly in workbook view & respects viewport clamping.
    app.workspace.show_start = false;
    app.find.open = true;
    app.find.tab = 0;
    app.find.find = "合计".to_owned();
    find_replace::set_compact_find_bar(&ctx, true);
    let _ = step(&mut app, Vec::new());
    let out_compact = step(&mut app, Vec::new());
    assert!(find_replace::is_compact_find_bar(&ctx));
    let bar_rect = find_replace::compute_compact_find_bar_rect(screen);
    assert!(
        screen.contains_rect(bar_rect),
        "compact find bar rect must stay strictly within screen viewport"
    );
    let compact_texts = collect_all_texts(&out_compact);
    assert!(
        compact_texts.iter().any(|(s, _, _)| s.contains("0/0") || s.contains('/')),
        "compact find bar should render match counter pill"
    );
    app.find.open = false;

    // 3. Axis Resize HUD clamps cleanly near screen bottom-right corner and uses monospace digits.
    let hud_rect = grid::compute_resize_hud_rect(
        egui::pos2(screen.right() - 4.0, screen.bottom() - 4.0),
        Vec2::new(140.0, 22.0),
        screen,
    );
    assert!(
        screen.contains_rect(hud_rect),
        "resize HUD must flip inward and stay strictly inside viewport"
    );
    let job = grid::build_resize_hud_layout_job(
        "宽度: 12.50 (105 像素)",
        Color32::WHITE,
        Color32::LIGHT_GRAY,
    );
    let has_mono_digit = job
        .sections
        .iter()
        .any(|s| s.format.font_id.family == egui::FontFamily::Monospace);
    assert!(
        has_mono_digit,
        "resize HUD layout job must render numeric digits with monospace font to prevent jitter"
    );
}

#[test]
fn spotlight_multi_row_multi_sel_custom_color_and_popover_e2e() {
    let _env = test_env::TestEnv::new("spotlight-multi-row-color-e2e");
    let _guard = WinChromeTestGuard;

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.app.prefs.theme = theme::AppTheme::Light as u8;
    app.app.prefs.accent = theme::AppAccent::Cobalt as u8;
    app.app.prefs.spotlight = false;
    app.app.prefs.spotlight_mode = spotlight::SpotlightMode::Crosshair as u8;
    app.app.prefs.spotlight_color = None;
    app.app.prefs.spotlight_opacity = 0;
    app.app.prefs.save();
    app.app.theme_applied = None;
    // 选中两行 B4:B5（模拟用户截图中的多行选区）
    app.sel = (3, 1);
    app.sel_end = (4, 1);

    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1360.0, 820.0));
    let mut t = 1.0_f64;
    let mut step = |app: &mut SheetApp, events: Vec<egui::Event>| {
        t += 0.05;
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
    let right_click = |pos: egui::Pos2| {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    };
    let collect_filled_rects = |out: &egui::FullOutput, target: Color32| -> Vec<Rect> {
        fn walk(shape: &egui::epaint::Shape, target: Color32, acc: &mut Vec<Rect>) {
            match shape {
                egui::epaint::Shape::Rect(r) if r.fill == target => acc.push(r.rect),
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        walk(s, target, acc);
                    }
                }
                _ => {}
            }
        }
        let mut acc = Vec::new();
        for cs in &out.shapes {
            walk(&cs.shape, target, &mut acc);
        }
        acc
    };
    let assert_disjoint = |rects: &[Rect]| {
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                let a = rects[i];
                let b = rects[j];
                let overlaps = a.min.x < b.max.x - 0.5
                    && a.max.x > b.min.x + 0.5
                    && a.min.y < b.max.y - 0.5
                    && a.max.y > b.min.y + 0.5;
                assert!(
                    !overlaps,
                    "rendered spotlight rects must never overlap (double alpha): {a:?} vs {b:?}"
                );
            }
        }
    };

    let _ = step(&mut app, Vec::new());
    let out_base = step(&mut app, Vec::new());
    assert!(!spotlight::is_popover_open(&ctx));

    // 1. 点击状态栏聚光灯右侧箭头展开设置浮层
    let settings_btn = find_a11y_btn_center(&out_base, "聚光灯设置");
    let _ = step(&mut app, click_events(settings_btn));
    let out_pop = step(&mut app, Vec::new());
    assert!(
        spotlight::is_popover_open(&ctx),
        "clicking status bar spotlight chevron must open settings popover"
    );

    // 2. 选择预设色「护眼绿」(#22C55E)：自动开启聚光灯、立即落盘并在画布上以两行高度渲染
    let mint_btn = find_a11y_btn_center(&out_pop, "聚光灯颜色 护眼绿");
    let _ = step(&mut app, click_events(mint_btn));
    let out_mint = step(&mut app, Vec::new());
    assert!(app.app.prefs.spotlight);
    assert_eq!(app.app.prefs.spotlight_color, Some([0x22, 0xC5, 0x5E]));
    let loaded = ui_prefs::UiPrefs::load();
    assert!(loaded.spotlight);
    assert_eq!(loaded.spotlight_color, Some([0x22, 0xC5, 0x5E]));

    let mint_fill = Color32::from_rgb(0x22, 0xC5, 0x5E).gamma_multiply(0.13);
    let mint_rects = collect_filled_rects(&out_mint, mint_fill);
    assert_disjoint(&mint_rects);
    let wide_h: Vec<Rect> = mint_rects
        .iter()
        .copied()
        .filter(|r| r.width() > 300.0)
        .collect();
    assert!(
        !wide_h.is_empty(),
        "expected wide horizontal spotlight band in Mint Green"
    );
    let row_h = app.view_axes().1.size(3);
    assert!(
        wide_h.iter().all(|r| r.height() >= row_h * 1.85),
        "2-row selection B4:B5 must highlight BOTH rows (~{:.1}px), got {:?}",
        row_h * 2.0,
        wide_h
    );
    let tall_v: Vec<Rect> = mint_rects
        .iter()
        .copied()
        .filter(|r| r.height() > 100.0 && r.width() < 200.0)
        .collect();
    assert!(
        !tall_v.is_empty(),
        "crosshair mode must also draw vertical spotlight band on column B"
    );

    // 3. 切换「仅高亮行」与「仅高亮列」并校验画布几何即时响应
    let rows_only_btn = find_a11y_btn_center(&out_mint, "聚光灯方式 仅高亮行");
    let _ = step(&mut app, click_events(rows_only_btn));
    let out_rows = step(&mut app, Vec::new());
    assert_eq!(app.app.prefs.spotlight_mode, spotlight::SpotlightMode::Rows as u8);
    let rows_rects = collect_filled_rects(&out_rows, mint_fill);
    assert_disjoint(&rows_rects);
    assert!(rows_rects.iter().any(|r| r.width() > 300.0 && r.height() >= row_h * 1.85));
    assert!(
        !rows_rects.iter().any(|r| r.height() > 100.0 && r.width() < 200.0),
        "Rows-only mode must not paint vertical column spotlight bands"
    );

    let cols_only_btn = find_a11y_btn_center(&out_rows, "聚光灯方式 仅高亮列");
    let _ = step(&mut app, click_events(cols_only_btn));
    let out_cols = step(&mut app, Vec::new());
    assert_eq!(app.app.prefs.spotlight_mode, spotlight::SpotlightMode::Cols as u8);
    let cols_rects = collect_filled_rects(&out_cols, mint_fill);
    assert_disjoint(&cols_rects);
    assert!(cols_rects.iter().any(|r| r.height() > 100.0 && r.width() < 200.0));
    assert!(
        !cols_rects.iter().any(|r| r.width() > 300.0),
        "Cols-only mode must not paint horizontal row spotlight bands"
    );

    let cross_btn = find_a11y_btn_center(&out_cols, "聚光灯方式 行和列");
    let _ = step(&mut app, click_events(cross_btn));
    let out_cross = step(&mut app, Vec::new());
    assert_eq!(app.app.prefs.spotlight_mode, spotlight::SpotlightMode::Crosshair as u8);

    // 4. 展开「自由选色」内嵌 HSV/RGB/Hex 拾色器：点击展开区不得误关闭浮层，且自定义色即时生效
    let custom_btn = find_a11y_btn_center(&out_cross, "聚光灯自由选色");
    let _ = step(&mut app, click_events(custom_btn));
    let out_custom = step(&mut app, Vec::new());
    assert!(
        spotlight::is_popover_open(&ctx),
        "expanding inline custom color picker must keep spotlight popover open"
    );
    assert!(
        find_text_center(&out_custom, "收起自由选色").is_some(),
        "custom color picker section must expand inline"
    );
    // 切到自定义非预设色 + 30% 浓度，校验渲染颜色与「恢复自动」链接
    app.app.prefs.spotlight_color = Some([0xFF, 0x55, 0xAA]);
    app.app.prefs.spotlight_opacity = 30;
    app.app.prefs.save();
    let out_pink = step(&mut app, Vec::new());
    let pink_fill = Color32::from_rgb(0xFF, 0x55, 0xAA).gamma_multiply(0.30);
    let pink_rects = collect_filled_rects(&out_pink, pink_fill);
    assert_disjoint(&pink_rects);
    assert!(
        pink_rects.iter().any(|r| r.width() > 300.0 && r.height() >= row_h * 1.85),
        "custom RGB color + 30% opacity must render immediately across both selected rows"
    );
    let reset_auto = find_a11y_btn_center(&out_pink, "聚光灯浓度恢复自动");
    let _ = step(&mut app, click_events(reset_auto));
    let out_reset = step(&mut app, Vec::new());
    assert_eq!(app.app.prefs.spotlight_opacity, 0);
    assert_eq!(ui_prefs::UiPrefs::load().spotlight_opacity, 0);

    // 5. 多选区 (B4:B5 + D8:D9) 联动：两条独立横向多行光带同时可见且零重叠
    app.doc.view.extra_sel = vec![(7, 3, 8, 3)];
    app.doc.view.extra_sel_rev = app.doc.view.extra_sel_rev.wrapping_add(1);
    let out_multi = step(&mut app, Vec::new());
    let pink_auto_fill = Color32::from_rgb(0xFF, 0x55, 0xAA).gamma_multiply(0.13);
    let multi_rects = collect_filled_rects(&out_multi, pink_auto_fill);
    assert_disjoint(&multi_rects);
    let wide_multi: Vec<Rect> = multi_rects
        .iter()
        .copied()
        .filter(|r| r.width() > 300.0 && r.height() >= row_h * 1.85)
        .collect();
    assert!(
        wide_multi.len() >= 2,
        "multi-area selection B4:B5 + D8:D9 must render distinct 2-row horizontal spotlight bands, got {:?}",
        wide_multi
    );

    // 6. 点击「跟随主题色」重置自定义色，按 Esc 收起浮层
    let follow_btn = find_a11y_btn_center(&out_multi, "聚光灯颜色 跟随主题色");
    let _ = step(&mut app, click_events(follow_btn));
    let _ = step(&mut app, Vec::new());
    assert_eq!(app.app.prefs.spotlight_color, None);
    assert_eq!(ui_prefs::UiPrefs::load().spotlight_color, None);

    let _ = step(&mut app, vec![key_press_event(egui::Key::Escape)]);
    assert!(
        !spotlight::is_popover_open(&ctx),
        "Escape must dismiss spotlight settings popover"
    );

    // 7. 右键状态栏「聚光灯」主按钮同样可打开设置浮层，左键切换开关
    let out_closed = step(&mut app, Vec::new());
    let spot_main = find_a11y_btn_center(&out_closed, "聚光灯");
    let _ = step(&mut app, right_click(spot_main));
    let _ = step(&mut app, Vec::new());
    assert!(
        spotlight::is_popover_open(&ctx),
        "right-clicking status bar Spotlight button must open settings popover"
    );
    let _ = step(&mut app, vec![key_press_event(egui::Key::Escape)]);
    let _ = step(&mut app, click_events(spot_main));
    assert!(!app.app.prefs.spotlight, "left-clicking status bar Spotlight toggles it off");

    // 8. 视图功能区「聚光灯」分体按钮箭头同样打开设置浮层
    let view_tab_idx = app
        .chrome
        .ribbon
        .tabs
        .iter()
        .position(|tab| tab.id == "TabView")
        .expect("TabView must exist");
    app.chrome.ribbon_tab = view_tab_idx;
    let out_view = step(&mut app, Vec::new());
    let ribbon_arrow = find_a11y_btn_center(&out_view, "聚光灯 选项");
    let _ = step(&mut app, click_events(ribbon_arrow));
    let _ = step(&mut app, Vec::new());
    assert!(
        spotlight::is_popover_open(&ctx),
        "clicking View tab Spotlight split arrow must open spotlight settings popover"
    );
    let _ = step(&mut app, vec![key_press_event(egui::Key::Escape)]);
    assert!(!spotlight::is_popover_open(&ctx));
}

#[test]
fn status_bar_zoom_popover_presets_custom_input_fit_selection_and_guards_e2e() {
    let _env = test_env::TestEnv::new("status-bar-zoom-popover-e2e");
    let _guard = WinChromeTestGuard;
    i18n::set_current_lang(i18n::AppLang::ZhCn);

    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.has_open_workbook = true;
    app.workspace.show_start = false;
    app.app.prefs.theme = theme::AppTheme::Light as u8;
    app.app.theme_applied = None;
    app.wb.sheets.push(sheetcore::model::Sheet::new("Sheet2"));

    let mut frame = eframe::Frame::_new_kittest();
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1360.0, 820.0));
    let mut t = 1.0_f64;
    let mut step = |app: &mut SheetApp, events: Vec<egui::Event>| {
        t += 0.05;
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
    let right_click = |pos: egui::Pos2| {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    };

    // 1. Click status bar bottom-right zoom trigger ("缩放比例") -> opens popover & auto-focuses custom input.
    let _ = step(&mut app, Vec::new());
    let out_base = step(&mut app, Vec::new());
    assert!(!frame_pipeline::status_zoom_popover_open(&ctx));
    let tabular_fam = crate::system_fonts::tabular_family();
    assert!(
        collect_all_texts(&out_base).iter().any(|(s, fam, _)| {
            s == "100%" && (*fam == tabular_fam || *fam == egui::FontFamily::Monospace)
        }),
        "status bar zoom percentage must remain tabular numeral font"
    );
    let zoom_trigger = find_a11y_btn_center(&out_base, "缩放比例");
    let _ = step(&mut app, click_events(zoom_trigger));
    let out_pop = step(&mut app, Vec::new());
    assert!(
        frame_pipeline::status_zoom_popover_open(&ctx),
        "clicking bottom-right zoom percentage must open zoom picker popover"
    );
    assert!(app.chrome.dialog_modal, "open zoom popover must block grid keys");
    assert!(
        ctx.memory(|m| m.has_focus(frame_pipeline::zoom_popover_input_id())),
        "opening zoom popover while not editing a cell must auto-focus the custom zoom input"
    );

    // 2. Click preset "缩放 150%" -> applies 150%, closes popover, keeps selection intact.
    let preset_150 = find_a11y_btn_center(&out_pop, "缩放 150%");
    let _ = step(&mut app, click_events(preset_150));
    let out_after_150 = step(&mut app, Vec::new());
    assert!((app.doc.view.zoom - 1.5).abs() < 1e-4);
    assert_eq!(app.wb.sheet(0).zoom_scale, 150);
    assert!(!frame_pipeline::status_zoom_popover_open(&ctx));
    assert!(!ctx.memory(|m| m.has_focus(frame_pipeline::zoom_popover_input_id())));
    assert_eq!(app.sel, (0, 0));
    assert!(
        collect_all_texts(&out_after_150).iter().any(|(s, fam, _)| {
            s == "150%" && (*fam == tabular_fam || *fam == egui::FontFamily::Monospace)
        }),
        "status bar zoom readout must update to 150% in tabular numeral font"
    );

    // 3. Re-open popover -> immediately type "135" + Enter (select-all replaces "150", no Enter leak to grid).
    let zoom_trigger = find_a11y_btn_center(&out_after_150, "缩放比例");
    let _ = step(&mut app, click_events(zoom_trigger));
    let _ = step(&mut app, Vec::new());
    assert!(frame_pipeline::status_zoom_popover_open(&ctx));
    let _ = step(&mut app, vec![egui::Event::Text("135".into())]);
    let _ = step(&mut app, vec![key_press_event(egui::Key::Enter)]);
    let _ = step(&mut app, Vec::new());
    assert!(
        (app.doc.view.zoom - 1.35).abs() < 1e-4,
        "typing custom zoom 135 + Enter must apply 135%, got {}",
        app.doc.view.zoom
    );
    assert_eq!(app.wb.sheet(0).zoom_scale, 135);
    assert!(!frame_pipeline::status_zoom_popover_open(&ctx));
    assert_eq!(app.sel, (0, 0), "Enter committing custom zoom must not advance grid selection");

    // 4. Re-open popover -> full-width digits + percent suffix ("１７５％") + click Apply ("应用").
    let _ = step(&mut app, click_events(zoom_trigger));
    let _ = step(&mut app, Vec::new());
    let _ = step(&mut app, vec![egui::Event::Text("１７５％".into())]);
    let out_fw = step(&mut app, Vec::new());
    let apply_btn = find_text_center(&out_fw, "应用").expect("Apply button must be visible");
    let _ = step(&mut app, click_events(apply_btn));
    let _ = step(&mut app, Vec::new());
    assert!((app.doc.view.zoom - 1.75).abs() < 1e-4);
    assert_eq!(app.wb.sheet(0).zoom_scale, 175);
    assert!(!frame_pipeline::status_zoom_popover_open(&ctx));

    // 5. Validation errors: out-of-range ("500") and non-numeric ("abc") show error and reject Enter.
    let _ = step(&mut app, click_events(zoom_trigger));
    let _ = step(&mut app, Vec::new());
    let _ = step(&mut app, vec![egui::Event::Text("500".into())]);
    let out_oob = step(&mut app, vec![key_press_event(egui::Key::Enter)]);
    assert!(
        frame_pipeline::status_zoom_popover_open(&ctx),
        "out-of-range zoom 500 must not close popover on Enter"
    );
    assert!((app.doc.view.zoom - 1.75).abs() < 1e-4);
    assert!(
        find_text_center(&out_oob, "范围需在 10%–400% 之间").is_some(),
        "out-of-range hint must be displayed; texts={:?}",
        collect_all_texts(&out_oob)
            .into_iter()
            .map(|(s, _, _)| s)
            .collect::<Vec<_>>()
    );
    // Select all & replace with "abc"
    let _ = step(
        &mut app,
        vec![egui::Event::Key {
            key: egui::Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }],
    );
    let _ = step(&mut app, vec![egui::Event::Text("abc".into())]);
    let out_nan = step(&mut app, vec![key_press_event(egui::Key::Enter)]);
    assert!(frame_pipeline::status_zoom_popover_open(&ctx));
    assert!((app.doc.view.zoom - 1.75).abs() < 1e-4);
    assert!(
        find_text_center(&out_nan, "请输入 10–400 之间的数字").is_some(),
        "invalid number hint must be displayed"
    );

    // 6. IME composition guard: Preedit + Escape/Enter must not close or submit; Commit + Enter on same frame must not submit.
    let _ = step(
        &mut app,
        vec![egui::Event::Key {
            key: egui::Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }],
    );
    let _ = step(
        &mut app,
        vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Preedit("120".into())),
            key_press_event(egui::Key::Escape),
        ],
    );
    assert!(
        frame_pipeline::status_zoom_popover_open(&ctx),
        "Escape during IME preedit must not dismiss zoom popover"
    );
    let _ = step(
        &mut app,
        vec![
            egui::Event::Ime(egui::ImeEvent::Commit("120".into())),
            key_press_event(egui::Key::Enter),
        ],
    );
    assert!(
        frame_pipeline::status_zoom_popover_open(&ctx),
        "Enter in same frame as IME commit must not prematurely submit zoom popover"
    );
    assert!((app.doc.view.zoom - 1.75).abs() < 1e-4);
    let out_after_ime = step(&mut app, vec![key_press_event(egui::Key::Enter)]);
    let _ = step(&mut app, Vec::new());
    assert!(
        (app.doc.view.zoom - 1.2).abs() < 1e-4,
        "expected zoom 1.2 after post-IME Enter, got zoom={}, open={}, focused={}, texts={:?}",
        app.doc.view.zoom,
        frame_pipeline::status_zoom_popover_open(&ctx),
        ctx.memory(|m| m.has_focus(frame_pipeline::zoom_popover_input_id())),
        collect_all_texts(&out_after_ime)
            .into_iter()
            .map(|(s, _, _)| s)
            .collect::<Vec<_>>()
    );
    assert!(!frame_pipeline::status_zoom_popover_open(&ctx));

    // 7. Header "重置 100%" resets zoom to 100% and closes popover.
    let _ = step(&mut app, click_events(zoom_trigger));
    let out_reset_pop = step(&mut app, Vec::new());
    let reset_btn = find_a11y_btn_center(&out_reset_pop, "重置缩放为 100%");
    let _ = step(&mut app, click_events(reset_btn));
    let _ = step(&mut app, Vec::new());
    assert!((app.doc.view.zoom - 1.0).abs() < 1e-4);
    assert!(!frame_pipeline::status_zoom_popover_open(&ctx));

    // 8. "缩放到选定区域" fits A1:D4 and closes popover.
    app.sel = (0, 0);
    app.sel_end = (3, 3);
    let _ = step(&mut app, Vec::new());
    let _ = step(&mut app, click_events(zoom_trigger));
    let out_fit_pop = step(&mut app, Vec::new());
    let fit_btn = find_a11y_btn_center(&out_fit_pop, "缩放到选定区域");
    let _ = step(&mut app, click_events(fit_btn));
    let _ = step(&mut app, Vec::new());
    assert!(
        app.doc.view.zoom > 1.05 && app.doc.view.zoom <= 4.0,
        "Zoom to Selection for A1:D4 must zoom in beyond 100%, got {}",
        app.doc.view.zoom
    );
    assert!(!frame_pipeline::status_zoom_popover_open(&ctx));

    // 9. Right-click bottom-right zoom trigger resets zoom to 100% immediately without opening popover.
    let _ = step(&mut app, right_click(zoom_trigger));
    let _ = step(&mut app, Vec::new());
    assert!((app.doc.view.zoom - 1.0).abs() < 1e-4);
    assert!(!frame_pipeline::status_zoom_popover_open(&ctx));

    // 10. Mutual exclusion with status bar Theme popover & Escape dismissal.
    let out_bar = step(&mut app, Vec::new());
    let theme_trigger = find_a11y_btn_center(&out_bar, "切换主题");
    let _ = step(&mut app, click_events(zoom_trigger));
    let _ = step(&mut app, Vec::new());
    assert!(frame_pipeline::status_zoom_popover_open(&ctx));
    let _ = step(&mut app, click_events(theme_trigger));
    let _ = step(&mut app, Vec::new());
    assert!(!frame_pipeline::status_zoom_popover_open(&ctx));
    assert!(frame_pipeline::status_appearance_popover_open(&ctx));
    let _ = step(&mut app, click_events(zoom_trigger));
    let _ = step(&mut app, Vec::new());
    assert!(frame_pipeline::status_zoom_popover_open(&ctx));
    assert!(!frame_pipeline::status_appearance_popover_open(&ctx));
    let _ = step(&mut app, vec![key_press_event(egui::Key::Escape)]);
    let _ = step(&mut app, Vec::new());
    assert!(!frame_pipeline::status_zoom_popover_open(&ctx));

    // 11. Switching sheet auto-closes zoom popover without leaking Sheet1's draft to Sheet2.
    let _ = step(&mut app, click_events(zoom_trigger));
    let _ = step(&mut app, Vec::new());
    assert!(frame_pipeline::status_zoom_popover_open(&ctx));
    assert!(app.switch_sheet_view(1));
    let _ = step(&mut app, Vec::new());
    assert!(
        !frame_pipeline::status_zoom_popover_open(&ctx),
        "switching worksheet must auto-close stale zoom popover"
    );
    assert!((app.doc.view.zoom - 1.0).abs() < 1e-4);

    // 12. Ribbon ZoomDialog presets update draft and apply only on OK.
    app.dialogs.cell_sheet.zoom_dlg = Some(1.0);
    let _ = step(&mut app, Vec::new());
    let out_dlg = step(&mut app, Vec::new());
    let dlg_200 = find_a11y_btn_center(&out_dlg, "200%");
    let _ = step(&mut app, click_events(dlg_200));
    let out_dlg2 = step(&mut app, Vec::new());
    assert_eq!(
        app.dialogs.cell_sheet.zoom_dlg,
        Some(2.0),
        "clicking 200% preset in ZoomDialog must update draft to 2.0"
    );
    assert!((app.doc.view.zoom - 1.0).abs() < 1e-4, "selecting preset in modal ZoomDialog must stay draft until OK");
    let ok_btn = find_text_center(&out_dlg2, "确定").expect("OK button visible in ZoomDialog");
    let _ = step(&mut app, click_events(ok_btn));
    let _ = step(&mut app, Vec::new());
    assert!((app.doc.view.zoom - 2.0).abs() < 1e-4);
    assert_eq!(app.wb.sheet(1).zoom_scale, 200);
    assert!(app.dialogs.cell_sheet.zoom_dlg.is_none());

    // 13. XLSX save & reopen roundtrip preserves custom zoom set via popover.
    assert!(app.switch_sheet_view(0));
    app.set_zoom(1.35);
    let xlsx_path = _env.path("zoom-popover-roundtrip.xlsx");
    sheetcore::xlsx::save(&xlsx_path, &app.wb).expect("save xlsx");
    let reloaded = sheetcore::xlsx::load(&xlsx_path).expect("reload xlsx");
    assert_eq!(reloaded.sheet(0).zoom_scale, 135);
    assert_eq!(reloaded.sheet(1).zoom_scale, 200);
}

struct WindowFocusGuard;
impl Drop for WindowFocusGuard {
    fn drop(&mut self) {
        crate::win_chrome::set_test_window_focused(None);
    }
}

fn has_mesh_rect_color(out: &egui::FullOutput, target: Color32) -> bool {
    fn walk(shape: &egui::epaint::Shape, target: Color32) -> bool {
        match shape {
            egui::epaint::Shape::Mesh(m) => m.vertices.iter().any(|v| v.color == target),
            egui::epaint::Shape::Vec(v) => v.iter().any(|s| walk(s, target)),
            _ => false,
        }
    }
    out.shapes.iter().any(|cs| walk(&cs.shape, target))
}

fn has_line_segment_color(out: &egui::FullOutput, target: Color32) -> bool {
    fn walk(shape: &egui::epaint::Shape, target: Color32) -> bool {
        match shape {
            egui::epaint::Shape::LineSegment { stroke, .. } => stroke.color == target,
            egui::epaint::Shape::Path(p) => {
                p.stroke.color == egui::epaint::ColorMode::Solid(target)
            }
            egui::epaint::Shape::Vec(v) => v.iter().any(|s| walk(s, target)),
            _ => false,
        }
    }
    out.shapes.iter().any(|cs| walk(&cs.shape, target))
}

#[test]
fn ui_craft_headers_accent_edges_hover_select_all_and_resize_guide() {
    let _env = test_env::TestEnv::new("ui-craft-headers-resize");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    ui_kit::apply_theme(&ctx);
    theme::apply_app_theme_and_accent(&ctx, theme::AppTheme::Light, theme::AppAccent::Cobalt);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.sel = (1, 1);
    app.sel_end = (2, 2);

    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 760.0));
    let run = |app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                let preview = frame_pipeline::update_phase3_top_chrome_and_formula_bar(app, ctx);
                frame_pipeline::update_phase4_status_bar_and_sidebars(app, ctx);
                let _ = frame_pipeline::update_phase5_central_grid_and_chrome_sync(app, ctx, preview);
            },
        )
    };

    let pal = theme::palette();
    let out1 = run(&mut app, Vec::new());
    // Selected headers emit batched 2px accent indicator rectangles inside the header accent mesh.
    assert!(
        has_mesh_rect_color(&out1, pal.accent),
        "selected row/column headers must emit batched 2px accent indicator bars"
    );

    // Selected column B ("B") uses Medium weight family while unselected column D ("D") uses regular latin.
    let pane = app.interaction.last_pane;
    let header_band = Rect::from_min_size(pane, Vec2::new(1280.0, HEAD_H));
    let find_header_fam = |out: &egui::FullOutput, label: &str| -> Option<egui::FontFamily> {
        fn walk(
            shape: &egui::epaint::Shape,
            label: &str,
            band: Rect,
            found: &mut Option<egui::FontFamily>,
        ) {
            if found.is_some() {
                return;
            }
            match shape {
                egui::epaint::Shape::Text(t)
                    if t.galley.text() == label && band.contains(t.pos) =>
                {
                    *found = t
                        .galley
                        .job
                        .sections
                        .first()
                        .map(|s| s.format.font_id.family.clone());
                }
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        walk(s, label, band, found);
                    }
                }
                _ => {}
            }
        }
        let mut found = None;
        for cs in &out.shapes {
            walk(&cs.shape, label, header_band, &mut found);
        }
        found
    };
    assert_eq!(find_header_fam(&out1, "B"), Some(ui_kit::medium_in(&ctx, 12.0).family));
    assert_eq!(find_header_fam(&out1, "D"), Some(egui::FontFamily::Name("latin".into())));

    // Hovering an unselected column header highlights it with `hover_on_page`.
    let col_d_pos = egui::pos2(pane.x + HEAD_W + 72.0 * 3.5, pane.y + HEAD_H * 0.5);
    let out_hov = run(&mut app, vec![egui::Event::PointerMoved(col_d_pos)]);
    assert!(
        has_filled_rect_covering(&out_hov, pal.hover_on_page, col_d_pos),
        "hovering an unselected column header must paint hover_on_page highlight"
    );

    // Selecting the entire sheet highlights the top-left Select-All corner with `header_sel`.
    app.sel = (0, 0);
    app.sel_end = (1_048_575, 16_383);
    let corner_pt = egui::pos2(pane.x + HEAD_W * 0.5, pane.y + HEAD_H * 0.5);
    let out_all = run(&mut app, Vec::new());
    assert!(
        has_filled_rect_covering(&out_all, pal.header_sel, corner_pt),
        "Select-All state must highlight top-left corner with header_sel"
    );

    // Active column resize drag paints a dashed vertical accent guide line across the grid.
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    let col0_edge = pane.x + HEAD_W + 72.0;
    app.interaction.col_drag = Some(AxisDrag {
        anchor: 0,
        targets: std::sync::Arc::from([(0u32, 72.0f32)]),
        preview: None,
        start_pos: col0_edge,
        start_size: 72.0,
        unhiding: false,
    });
    let drag_pos = egui::pos2(col0_edge + 24.0, pane.y + HEAD_H * 0.5);
    let out_drag = run(
        &mut app,
        vec![
            egui::Event::PointerMoved(drag_pos),
            egui::Event::PointerButton {
                pos: drag_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    assert!(
        has_line_segment_color(&out_drag, pal.accent),
        "active column resize drag must paint a dashed accent guide line"
    );
    app.interaction.col_drag = None;
}

#[test]
fn ui_craft_inactive_window_titlebar_dimming_and_hc_exemption() {
    let _env = test_env::TestEnv::new("ui-craft-titlebar-focus");
    let _guard = WindowFocusGuard;
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    ui_kit::apply_theme(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;

    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 760.0));
    let draw_title = |app: &mut SheetApp| -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                app.draw_title_bar_with_mica(ctx, false);
            },
        )
    };

    // Light theme: focused titlebar paints active tab accent bar; unfocused dims it to card_border.
    theme::apply_app_theme_and_accent(&ctx, theme::AppTheme::Light, theme::AppAccent::Cobalt);
    let pal = theme::palette();
    crate::win_chrome::set_test_window_focused(Some(true));
    let out_focused = draw_title(&mut app);
    assert!(
        has_line_segment_color(&out_focused, pal.accent),
        "focused titlebar must paint active tab accent indicator"
    );

    crate::win_chrome::set_test_window_focused(Some(false));
    let out_unfocused = draw_title(&mut app);
    assert!(
        !has_line_segment_color(&out_unfocused, pal.accent),
        "unfocused titlebar must dim active tab accent indicator away from full accent"
    );
    assert!(
        has_line_segment_color(&out_unfocused, pal.card_border),
        "unfocused titlebar active tab bar must fall back to muted card_border"
    );

    // HighContrast must NEVER dim titlebar accent/text even when unfocused.
    theme::apply_app_theme_and_accent(&ctx, theme::AppTheme::HighContrast, theme::AppAccent::Cobalt);
    let hc_pal = theme::palette();
    crate::win_chrome::set_test_window_focused(Some(false));
    let out_hc = draw_title(&mut app);
    assert!(
        has_line_segment_color(&out_hc, hc_pal.accent),
        "HighContrast titlebar must keep full accent indicator even when unfocused"
    );

    theme::apply_app_theme_and_accent(&ctx, theme::AppTheme::Light, theme::AppAccent::Cobalt);
}

#[test]
fn ui_craft_dark_specular_ribbon_toggles_scroll_tooltips_and_status_tabular() {
    let _env = test_env::TestEnv::new("ui-craft-dark-toggles-tooltips");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    ui_kit::apply_theme(&ctx);

    // 1. Unified scrollbar & tooltip rhythm defaults.
    let style = ctx.style();
    assert_eq!(style.spacing.scroll.bar_width, 6.0);
    assert!(!style.spacing.scroll.floating);
    assert!(style.interaction.show_tooltips_only_when_still);
    assert!((style.interaction.tooltip_delay - 0.42).abs() < 1e-4);
    assert!((style.interaction.tooltip_grace_time - 0.25).abs() < 1e-4);

    // 2. Shortcut extraction splits real shortcuts cleanly and ignores normal parenthetical notes.
    assert_eq!(ui_kit::split_tip_shortcut("保存 (Ctrl+S)"), ("保存", Some("Ctrl+S"), None));
    assert_eq!(
        ui_kit::split_tip_shortcut("格式刷（Ctrl+Shift+C）\n复制选区格式"),
        ("格式刷", Some("Ctrl+Shift+C"), Some("复制选区格式"))
    );
    assert_eq!(ui_kit::split_tip_shortcut("货币 (人民币)"), ("货币 (人民币)", None, None));

    // 3. Dark top specular hairline emits ONLY in Dark theme (never Light / EyeCare / HighContrast).
    let rect = Rect::from_min_size(egui::pos2(20.0, 20.0), Vec2::new(240.0, 120.0));
    for theme in theme::AppTheme::ALL {
        theme::apply_app_theme_and_accent(&ctx, theme, theme::AppAccent::Cobalt);
        let pal = theme::palette();
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui_kit::paint_dark_top_specular(ui.painter(), rect, 8.0, pal, 1.0);
            });
        });
        let has_spec = has_line_segment_color(&out, Color32::from_white_alpha(20));
        assert_eq!(
            has_spec,
            theme == theme::AppTheme::Dark,
            "top specular hairline must appear exclusively in Dark theme (theme={theme:?})"
        );
    }

    // 4. Ribbon toggle button ON state paints accent_tint + accent_border instead of flat neutral pressed gray.
    theme::apply_app_theme_and_accent(&ctx, theme::AppTheme::Light, theme::AppAccent::Cobalt);
    let pal = theme::palette();
    let out_toggle = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let _ = ui_kit::text_toggle(ui, "B", true, "加粗 (Ctrl+B)", true, false, false);
        });
    });
    assert!(
        has_filled_rect_color(&out_toggle, pal.accent_tint, 100.0),
        "active ribbon toggle button must fill with accent_tint"
    );

    // 5. Status bar stats render numeric values with tabular numeral font while labels stay proportional.
    let mut app = SheetApp::new_with_context(&ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.wb.sheet_mut(0).set(
        0,
        0,
        sheetcore::model::Cell {
            value: sheetcore::model::Value::Number(125.0),
            formula: None,
        },
    );
    app.wb.sheet_mut(0).set(
        1,
        0,
        sheetcore::model::Cell {
            value: sheetcore::model::Value::Number(275.0),
            formula: None,
        },
    );
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 760.0));
    let out_stats = ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ctx| {
            frame_pipeline::update_phase4_status_bar_and_sidebars(&mut *app, ctx);
        },
    );
    let tabular_fam = crate::system_fonts::tabular_family();
    let stat_has_tabular = out_stats.shapes.iter().any(|cs| {
        fn has_tab(s: &egui::epaint::Shape, tab: &egui::FontFamily) -> bool {
            match s {
                egui::epaint::Shape::Text(t) => {
                    t.galley.text().contains("400")
                        && t.galley.job.sections.iter().any(|sec| {
                            sec.format.font_id.family == *tab
                                || sec.format.font_id.family == egui::FontFamily::Monospace
                        })
                }
                egui::epaint::Shape::Vec(v) => v.iter().any(|x| has_tab(x, tab)),
                _ => false,
            }
        }
        has_tab(&cs.shape, &tabular_fam)
    });
    assert!(
        stat_has_tabular,
        "status bar selection stats must render numeric values with tabular numeral font"
    );
}
