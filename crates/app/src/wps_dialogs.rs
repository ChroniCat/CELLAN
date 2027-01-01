//! WPS 风格增强弹窗与浮动交互件：
//! 1. 右键搭配的 246×60 Mini 格式工具栏（含字体/字号/颜色/对齐/合并/千分位/百分比）
//! 2. 填充后浮动「自动填充选项」与粘贴后浮动「粘贴选项」即时切换器
//! 3. WPS 升级版 660px `Ctrl+1` 设置单元格格式对话框（两栏数字格式、DBNum1/2/RMB 大写、跨列/分散对齐、缩小字体填充、线型边框预览）
//! 4. WPS 升级版 ~920×660 左右实时分栏 `Ctrl+P` 打印预览与设置面板

use eframe::egui::{self, Align2, Color32, FontId, Rect, Sense, Stroke, Vec2};

use crate::fill_seq::FillMode;
use crate::ui_icons::Icon;
use crate::{ui_kit, wps_chrome, SheetApp};

const MINI_SIZES: [f32; 15] = [8.0, 9.0, 10.0, 11.0, 12.0, 14.0, 16.0, 18.0, 20.0, 22.0, 24.0, 28.0, 36.0, 48.0, 72.0];

/// 混合选区首次点击统一勾选；没有交互时，保留活动格草稿和各单元格原值。
fn format_checkbox(ui: &mut egui::Ui, label: &str, value: &mut bool, mixed: bool, touched: &mut bool) {
    let indeterminate = mixed && !*touched;
    let mut displayed = *value && !indeterminate;
    if ui.add(egui::Checkbox::new(&mut displayed, label).indeterminate(indeterminate)).changed() {
        *value = displayed;
        *touched = true;
    }
}

fn format_page(ui: &mut egui::Ui, tab: u8, category: u8, contents: impl FnOnce(&mut egui::Ui)) {
    // 顶部页签和底部操作始终留在视口内。页脚含 10 + 12 点留白和 32 点按钮。
    let page_height = (ui.available_height() - ui.spacing().item_spacing.y - 54.0).clamp(64.0, 352.0);
    egui::ScrollArea::both()
        .id_salt(("format_page", tab, category))
        .max_height(page_height)
        .min_scrolled_height(0.0)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 窄窗口保留多栏控件的操作空间，允许在页内横向滚动。
            ui.set_min_width(600.0);
            contents(ui);
            ui_kit::scroll_to_focused_control(ui);
        });
}

/// 单元格格式对话框统一分组卡片容器（复用 `ui_kit::dialog_card_frame`）。
pub(crate) fn fmt_card_frame(pal: crate::theme::ThemePalette) -> egui::Frame {
    ui_kit::dialog_card_frame(pal)
}

/// 单元格格式对话框统一内嵌列表框容器（复用 `ui_kit::dialog_list_frame`）。
pub(crate) fn fmt_list_frame(pal: crate::theme::ThemePalette) -> egui::Frame {
    ui_kit::dialog_list_frame(pal)
}

/// 单元格格式对话框卡片小节标题（复用 `ui_kit::dialog_section_title`）。
pub(crate) fn fmt_section_title(ui: &mut egui::Ui, title: &str) {
    ui_kit::dialog_section_title(ui, title);
}

fn paint_fmt_row_bg(
    ui: &egui::Ui,
    rect: Rect,
    resp: &egui::Response,
    selected: bool,
    pal: crate::theme::ThemePalette,
) {
    ui_kit::paint_dialog_row_bg(ui, rect, resp, selected, pal);
}

/// 左侧分类/单列导航项（复用 `ui_kit::dialog_nav_row`）。
fn fmt_nav_row(ui: &mut egui::Ui, width: f32, height: f32, selected: bool, label: &str) -> egui::Response {
    ui_kit::dialog_nav_row(ui, width, height, selected, label)
}

/// 全宽双栏可选项行（复用 `ui_kit::dialog_option_row`）。
#[allow(clippy::too_many_arguments)]
fn fmt_option_row(
    ui: &mut egui::Ui,
    height: f32,
    selected: bool,
    primary: &str,
    primary_col: Color32,
    primary_font: FontId,
    secondary: Option<(&str, Color32, bool)>,
) -> egui::Response {
    ui_kit::dialog_option_row(ui, height, selected, primary, primary_col, primary_font, secondary)
}

/// Fluent 紧凑芯片/快捷胶囊按钮（复用 `ui_kit::dialog_chip`）。
fn fmt_chip(
    ui: &mut egui::Ui,
    active: bool,
    label: &str,
    mono: bool,
    height: f32,
    tip: &str,
) -> egui::Response {
    ui_kit::dialog_chip(ui, active, label, mono, height, tip)
}

/// 内联分段选择器（复用 `ui_kit::dialog_segmented_pills`）。
fn fmt_segmented_pills<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    current: Option<T>,
    items: &[(T, &str)],
) -> Option<T> {
    ui_kit::dialog_segmented_pills(ui, current, items)
}

/// 统一 Fluent 颜色下拉选择器（内嵌色块 + 矢量折线箭头 + 主题色板弹层，替代裸 `menu_button("... ▼")`）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn fmt_color_dropdown(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    width: f32,
    rgb: [u8; 3],
    mixed: bool,
    auto_label: &str,
    palette_reset_label: &str,
    recent: &[[u8; 3]],
) -> Option<[u8; 3]> {
    let pal = crate::theme::palette();
    let tr = crate::i18n::pick;
    let popup_id = ui.make_persistent_id(id_salt);
    let pass_id = popup_id.with("pass");
    let was_open = ui.memory(|m| m.is_popup_open(popup_id));
    let w = width.max(96.0).min(ui.available_width().max(96.0));
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 26.0), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("fmt_cdd_hov"), !was_open && resp.hovered());
    let bg = if was_open {
        pal.grid_bg
    } else {
        ui_kit::lerp_color(pal.card_bg, pal.hover, hov_t * 0.65)
    };
    let border = if was_open || resp.has_focus() {
        Stroke::new(crate::tokens::stroke::FOCUS, pal.accent)
    } else {
        Stroke::new(1.0_f32, ui_kit::lerp_color(pal.card_border, pal.text_muted, hov_t))
    };
    ui.painter().rect(rect, 4.0, bg, border, egui::StrokeKind::Inside);

    // 左侧 14×14 颜色色块（混合态画双色斜分示意；深色主题下自动色 [0,0,0] 用主题文本色示意并加清晰描边，避免黑底融化）
    let sw = Rect::from_min_size(egui::pos2(rect.left() + 7.0, rect.center().y - 7.0), Vec2::splat(14.0));
    if mixed {
        ui.painter().rect_filled(sw, 3.0, pal.page_bg);
        ui.painter().line_segment([sw.left_bottom(), sw.right_top()], Stroke::new(1.2_f32, pal.text_muted));
    } else if rgb == [0, 0, 0] && pal.theme.is_dark() {
        ui.painter().rect_filled(sw, 3.0, pal.card_bg);
        let inset = sw.shrink(2.5);
        ui.painter().rect_filled(inset, 2.0, pal.text);
    } else {
        let swatch_col = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
        ui.painter().rect_filled(sw, 3.0, swatch_col);
    }
    ui.painter().rect_stroke(sw, 3.0, Stroke::new(1.0_f32, pal.card_border), egui::StrokeKind::Inside);

    let label_text = if mixed {
        tr("混合", "Mixed").to_owned()
    } else if rgb == [0, 0, 0] {
        auto_label.to_owned()
    } else {
        format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
    };
    let text_left = sw.right() + 7.0;
    let text_w = (rect.right() - 22.0 - text_left).max(16.0);
    let mut job = egui::text::LayoutJob::simple_singleline(
        label_text.clone(),
        FontId::proportional(ui_kit::T_BODY),
        pal.text,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(text_w);
    let galley = ui.painter().layout_job(job);
    let tpos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(text_left, rect.center().y), galley.size())
        .min;
    ui.painter()
        .with_clip_rect(Rect::from_min_max(egui::pos2(text_left, rect.top()), egui::pos2(rect.right() - 20.0, rect.bottom())))
        .galley(tpos, galley, pal.text);

    let caret_c = egui::pos2(rect.right() - 10.0, rect.center().y);
    if was_open {
        ui_kit::caret_up(ui, caret_c, pal.accent);
    } else {
        ui_kit::caret(ui, caret_c, pal.text_weak);
    }
    ui_kit::focus_ring(ui, &resp, rect, 4.0);
    ui_kit::a11y_name(&resp, &label_text, ui.is_enabled(), Some(was_open));

    if resp.clicked() {
        ui.memory_mut(|m| m.toggle_popup(popup_id));
        if !was_open {
            ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
        }
    }

    let mut chosen = None;
    if ui.memory(|m| m.is_popup_open(popup_id)) {
        let screen = ui.ctx().screen_rect();
        let pop_w = 232.0_f32.min((screen.width() - 16.0).max(180.0));
        let est_h = ui
            .ctx()
            .data(|d| d.get_temp::<f32>(popup_id.with("h")))
            .unwrap_or(250.0)
            .min((screen.height() - 16.0).max(140.0));
        let below = (screen.bottom() - rect.bottom() - 8.0).max(0.0);
        let above = (rect.top() - screen.top() - 8.0).max(0.0);
        let pos_x = rect
            .left()
            .clamp(screen.left() + 4.0, (screen.right() - pop_w - 4.0).max(screen.left() + 4.0));
        let pos_y = if below < est_h && above > below {
            (rect.top() - est_h - 3.0).max(screen.top() + 4.0)
        } else {
            (rect.bottom() + 3.0).min((screen.bottom() - est_h - 4.0).max(screen.top() + 4.0))
        };
        let area = egui::Area::new(popup_id)
            .order(egui::Order::Tooltip)
            .fixed_pos(egui::pos2(pos_x, pos_y))
            .show(ui.ctx(), |ui| {
                ui_kit::popup_frame(ui.style())
                    .shadow(ui_kit::popup_shadow(pal))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        let mut automatic = false;
                        let mut picked = None;
                        wps_chrome::paint_wps_color_palette(
                            ui,
                            if mixed { None } else { Some(rgb) },
                            recent,
                            Some(palette_reset_label),
                            &mut automatic,
                            &mut picked,
                        );
                        if automatic {
                            chosen = Some([0, 0, 0]);
                        }
                        if let Some(c) = picked {
                            chosen = Some(c);
                        }
                    });
            });
        ui.ctx().data_mut(|d| d.insert_temp(popup_id.with("h"), area.response.rect.height()));
        if chosen.is_some() || ui_kit::should_dismiss_popup(ui.ctx(), pass_id, &[rect, area.response.rect]) {
            ui.memory_mut(|m| m.close_popup());
            ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
        }
    } else {
        ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
    }
    chosen
}

fn special_format_list(
    ui: &mut egui::Ui,
    width: f32,
    id: impl std::hash::Hash,
    rows: impl FnOnce(&mut egui::Ui),
) {
    let pal = crate::theme::palette();
    // ScrollArea 的滚动方向不决定控件排列方向。两栏各自从上到下排版。
    ui.vertical(|ui| {
        ui.set_width(width);
        fmt_list_frame(pal).show(ui, |ui| {
            ui_kit::style_list_scrollbar(ui);
            ui.spacing_mut().item_spacing.y = 1.0;
            egui::ScrollArea::vertical()
                .id_salt(id)
                .max_height(248.0)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    rows(ui);
                    ui_kit::scroll_to_focused_control(ui);
                });
        });
    });
}

#[cfg(test)]
mod checkbox_tests {
    use super::*;

    fn dialog_text(out: &egui::FullOutput, label: &str) -> Option<Rect> {
        out.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text() == label => {
                let rect = Rect::from_min_size(t.pos, t.galley.size());
                s.clip_rect.contains(rect.center()).then_some(rect)
            }
            _ => None,
        })
    }

    #[test]
    fn format_dialog_red_negative_labels_match_number_and_currency_previews() {
        let _env = crate::test_env::TestEnv::new("format-dialog-red-negative");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let value = sheetcore::Value::Number(-98.76);
        app.wb.sheet_mut(0).set(0, 0, sheetcore::Cell { value: value.clone(), formula: None });
        app.open_format_dialog();
        let fmt = &mut app.dialogs.format;
        fmt.fmt_num_dec = 2;
        fmt.fmt_num_sep = true;
        fmt.fmt_num_zero = 0;
        fmt.fmt_num_sym = sheetcore::currency::CURRENCY_CNY_IDX;
        fmt.fmt_num_cur_mode = sheetcore::currency::CurrencyDisplayMode::Symbol;
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let draw = |app: &mut SheetApp, events| {
            ctx.run(
                egui::RawInput { screen_rect: Some(screen), events, ..Default::default() },
                |ctx| app.draw_format_dialog_wps(ctx),
            )
        };
        let scroll = |app: &mut SheetApp, pos, dy| {
            let _ = draw(app, vec![egui::Event::PointerMoved(pos)]);
            let _ = draw(app, vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, dy),
                modifiers: egui::Modifiers::NONE,
            }]);
            // 等待滚轮惯性结束，用当前可见行的真实坐标点击。
            for _ in 0..24 { let _ = draw(app, vec![]); }
            draw(app, vec![])
        };
        let click = |app: &mut SheetApp, label: &str| {
            for _ in 0..3 { let _ = draw(app, vec![]); }
            let mut out = draw(app, vec![]);
            // 货币页还有币种、显示形式和常用币种列表，负数选项的末行可能在页内滚动区下方。
            if label.starts_with("红色，") && dialog_text(&out, label).is_none() {
                let pos = dialog_text(&out, "负数显示方式").expect("负数选项应可滚动到").center();
                out = scroll(app, pos, -360.0);
            }
            let pos = dialog_text(&out, label)
                .unwrap_or_else(|| panic!("分类 {} 找不到 {label}", app.dialogs.format.fmt_num_cat)).center();
            let _ = draw(app, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = draw(app, vec![egui::Event::PointerButton {
                    pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
                }]);
            }
            draw(app, vec![])
        };

        for (category, symbol) in [("数值", ""), ("货币", "¥")] {
            click(&mut app, category);
            for (label, sign) in [("红色，带负号", "-"), ("红色，无负号", "")] {
                let out = click(&mut app, label);
                let code = &app.dialogs.format.fmt_state.format;
                assert_eq!(code, &format!("{symbol}#,##0.00;[Red]{sign}{symbol}#,##0.00"));
                assert_eq!(sheetcore::style::format_color(&value, code), Some([255, 0, 0]));
                let note = dialog_text(&out, label).unwrap();
                let sample = format!("{sign}{symbol}1,234.10");
                let preview = format!("{sign}{symbol}98.76");
                let red = crate::theme::palette().err_fg;
                // 行内示例有同文案的常规黑色版本，需连同行高位置和实际着色一起核对。
                let has_red = |out: &egui::FullOutput, text: &str, row: Option<f32>| {
                    out.shapes.iter().any(|s| {
                        let egui::Shape::Text(t) = &s.shape else { return false; };
                        let center = t.pos + t.galley.size() * 0.5;
                        t.galley.text() == text && !t.galley.elided
                            && s.clip_rect.contains(center)
                            && row.is_none_or(|y| (center.y - y).abs() < 2.0)
                            && t.override_text_color.unwrap_or(t.galley.job.sections[0].format.color) == red
                    })
                };
                assert!(has_red(&out, &sample, Some(note.center().y)), "{category} {label} 选项应显示 {sample}");
                let out = if dialog_text(&out, &preview).is_none() {
                    scroll(&mut app, note.center(), 360.0)
                } else {
                    out
                };
                assert!(has_red(&out, &preview, None), "{category} {label} 预览应显示 {preview}");
            }
        }
        click(&mut app, "取消");
        assert!(!app.dialogs.format.fmt_dlg);
        assert_eq!(app.wb.sheet(0).style_of(0, 0), 0);
        assert_eq!(app.wb.sheet(0).value(0, 0), value);
        assert!(!app.undo.can_undo());
    }

    #[test]
    fn format_dialog_bounds_keep_six_tabs_and_special_lists_usable() {
        let _env = crate::test_env::TestEnv::new("format-dialog-bounds");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        app.open_format_dialog();
        let area = egui::Id::new(("dlgwin", "设置单元格格式")).with("area");
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(2560.0, 1440.0));
        let draw = |app: &mut SheetApp, events| {
            ctx.run(egui::RawInput { screen_rect: Some(screen), events, ..Default::default() },
                |ctx| app.draw_format_dialog_wps(ctx))
        };
        let settle = |app: &mut SheetApp| {
            for _ in 0..4 { let _ = draw(app, vec![]); }
            draw(app, vec![])
        };
        let click = |app: &mut SheetApp, label: &str| {
            let pos = dialog_text(&settle(app), label).unwrap_or_else(|| panic!("不可见 {label}")).center();
            let _ = draw(app, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = draw(app, vec![egui::Event::PointerButton {
                    pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
                }]);
            }
        };
        let check = |app: &mut SheetApp, label: &str| {
            let out = settle(app);
            let rect = ctx.memory(|m| m.area_rect(area)).unwrap();
            assert!(rect.width() <= 663.0 && rect.height() <= 590.0, "{label}: {rect:?}");
            assert!(screen.contains_rect(rect), "{label}: {rect:?}");
            for text in ["确定", "取消"] {
                let button = dialog_text(&out, text).unwrap_or_else(|| panic!("{label} 缺少 {text}"));
                assert!(rect.contains_rect(button), "{label}: {text} {button:?}");
            }
            out
        };
        for (tab, label) in ["数字", "对齐", "字体", "边框", "填充 / 图案", "保护", "数字"].into_iter().enumerate() {
            click(&mut app, label);
            assert_eq!(usize::from(app.dialogs.format.fmt_tab), tab % 6);
            let out = check(&mut app, label);
            if tab == 1 { assert!(dialog_text(&out, "对齐预览").is_some()); }
            if tab == 4 { assert!(dialog_text(&out, "填充示例").is_some()); }
        }
        for category in 0..=11 {
            app.dialogs.format.fmt_num_cat = category;
            check(&mut app, &format!("category {category}"));
        }
        click(&mut app, "特殊");
        for (gi, group) in sheetcore::number_format_catalog::SPECIAL_GROUPS.iter().enumerate() {
            click(&mut app, group.zh_label);
            assert_eq!(app.dialogs.format.fmt_num_special_group, gi);
            let out = check(&mut app, group.zh_label);
            assert!(dialog_text(&out, group.options[0].zh_label).is_some(), "{}", group.zh_label);
        }
        click(&mut app, "单位：万元");
        let out = check(&mut app, "单位：万元");
        let rect = |label| dialog_text(&out, label).unwrap_or_else(|| panic!("不可见 {label}"));
        assert!(rect("邮政编码").bottom() < rect("中文小写数字").top());
        assert!(rect("万").bottom() < rect("百万").top());
        click(&mut app, "百万元");
        assert_eq!(app.dialogs.format.fmt_state.format, "0.00,,\"百万元\"");
        let _ = draw(&mut app, vec![egui::Event::PointerMoved(rect("百万").center()), egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0.0, -480.0), modifiers: egui::Modifiers::NONE,
        }]);
        let last = sheetcore::number_format_catalog::SPECIAL_GROUPS[
            sheetcore::number_format_catalog::SPECIAL_UNIT_GROUP_IDX
        ].options.last().unwrap();
        click(&mut app, last.zh_label);
        assert_eq!(app.dialogs.format.fmt_state.format, last.code);
        click(&mut app, "取消");
        assert!(!app.dialogs.format.fmt_dlg);
    }

    #[test]
    fn format_dialog_footer_stays_visible_on_short_and_scaled_screens() {
        let _env = crate::test_env::TestEnv::new("format-dialog-compact");
        for (width, height, scale) in [(1280.0, 720.0, 1.25), (760.0, 420.0, 1.5), (560.0, 480.0, 1.0)] {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            ctx.set_pixels_per_point(scale);
            let mut app = SheetApp::new_with_context(&ctx, None);
            crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
            app.open_format_dialog_on_cat(10);
            let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, height));
            let area = egui::Id::new(("dlgwin", "设置单元格格式")).with("area");
            for tab in [0, 1, 4, 2, 3, 5, 0] {
                app.dialogs.format.fmt_tab = tab;
                for frame in 0..6 {
                    let out = ctx.run(egui::RawInput { screen_rect: Some(screen), ..Default::default() },
                        |ctx| app.draw_format_dialog_wps(ctx));
                    if frame < 5 { continue; }
                    let rect = ctx.memory(|m| m.area_rect(area)).unwrap();
                    assert!(screen.expand(1.0).contains_rect(rect), "tab={tab}, {screen:?} {rect:?}");
                    for label in ["确定", "取消"] {
                        assert!(dialog_text(&out, label).is_some(), "{label} tab={tab}, {screen:?} {rect:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn format_dialog_ctrl_selection_mixed_wrap_first_click_and_undo() {
        let _env = crate::test_env::TestEnv::new("format-ctrl-selection-wrap");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        let mut style = app.wb.styles.get(0).clone();
        style.wrap = true;
        style.bold = true;
        style.format = "0.00%".into();
        let wrapped = app.wb.styles.intern(style);
        app.wb.sheet_mut(0).set_style(0, 2, wrapped);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let ctrl = egui::Modifiers { ctrl: true, command: true, ..Default::default() };
        let click = |pos, modifiers| {
            let button = |pressed| egui::Event::PointerButton {
                pos, button: egui::PointerButton::Primary, pressed, modifiers,
            };
            vec![egui::Event::PointerMoved(pos), button(true), button(false)]
        };
        let frame = |events, modifiers| egui::RawInput {
            screen_rect: Some(screen), events, modifiers, ..Default::default()
        };
        let cols = &app.wb.sheet(0).cols;
        let c1 = egui::pos2(crate::HEAD_W + cols.pos(2) + cols.size(2) * 0.5, crate::HEAD_H + 9.0);
        for input in [frame(vec![], egui::Modifiers::NONE), frame(click(c1, ctrl), ctrl)] {
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                    app.draw_grid_pane(ui, ctx, false);
                });
            });
        }
        assert_eq!(app.sel, (0, 2));
        assert_eq!(app.doc.view.extra_sel, vec![(0, 0, 0, 0)]);
        let _ = ctx.run(frame(vec![egui::Event::Key {
            key: egui::Key::Num1, physical_key: None, pressed: true, repeat: false, modifiers: ctrl,
        }], ctrl), |ctx| app.handle_keys(ctx));
        assert!(app.dialogs.format.fmt_dlg);
        let mixed = &app.dialogs.format.fmt_mixed;
        assert!(mixed.wrap && mixed.bold && mixed.format);
        assert!(app.dialogs.format.fmt_state.wrap, "活动格 C1 已启用自动换行");

        let draw = |app: &mut SheetApp, events| {
            ctx.run(frame(events, egui::Modifiers::NONE), |ctx| app.draw_format_dialog_wps(ctx))
        };
        for label in ["对齐", "自动换行"] {
            let _ = draw(&mut app, vec![]);
            let out = draw(&mut app, vec![]);
            let pos = out.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == label => Some(t.pos + t.galley.size() * 0.5),
                _ => None,
            }).unwrap_or_else(|| panic!("格式对话框应显示 {label}"));
            let _ = draw(&mut app, vec![egui::Event::PointerMoved(pos)]);
            let _ = draw(&mut app, click(pos, egui::Modifiers::NONE));
        }
        assert!(app.dialogs.format.fmt_touched.wrap && app.dialogs.format.fmt_state.wrap);
        // 键盘确认与鼠标点击页脚按钮分别覆盖。
        let _ = draw(&mut app, vec![egui::Event::Key {
            key: egui::Key::Enter, physical_key: None, pressed: true, repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert!(!app.dialogs.format.fmt_dlg);
        let a1 = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0));
        assert!(a1.wrap && !a1.bold, "混合复选框首次点击应统一勾选，且保留各格其他样式");
        assert_eq!(app.wb.sheet(0).style_of(0, 1), 0);
        assert_eq!(app.wb.sheet(0).style_of(0, 2), wrapped);
        assert_eq!(app.undo.depth(), (1, 0));
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).style_of(0, 0), 0);
        assert_eq!(app.wb.sheet(0).style_of(0, 2), wrapped);
        assert!(app.apply_undo(true));
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).wrap);
    }

    #[test]
    fn mixed_checkbox_preserves_the_draft_until_the_first_click_selects_all() {
        for original in [false, true] {
            let ctx = egui::Context::default();
            let mut value = original;
            let mut touched = false;
            for frame in 0..3 {
                let mut input = egui::RawInput::default();
                if frame == 2 {
                    input.events.push(egui::Event::Key { key: egui::Key::Space, physical_key: None,
                        pressed: true, repeat: false, modifiers: egui::Modifiers::NONE });
                }
                let _ = ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let id = ui.next_auto_id();
                        format_checkbox(ui, "锁定", &mut value, true, &mut touched);
                        if frame == 0 { ui.memory_mut(|m| m.request_focus(id)); }
                    });
                });
                assert_eq!(touched, frame == 2);
                assert_eq!(value, original || frame == 2);
            }
        }
    }

    #[test]
    fn format_dialog_ui_polish_consistent_height_themes_and_no_duplicate_copy() {
        let _env = crate::test_env::TestEnv::new("format-dialog-ui-polish");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.open_format_dialog();
        let area = egui::Id::new(("dlgwin", "设置单元格格式")).with("area");
        let screen = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let settle = |app: &mut SheetApp| {
            let mut out = egui::FullOutput::default();
            for _ in 0..5 {
                out = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ctx| app.draw_format_dialog_wps(ctx),
                );
            }
            out
        };

        // 1. 全量数字格式分类（含全部特殊分组）不再渲染底部说明框或宣传文案。
        let contains_text = |out: &egui::FullOutput, needle: &str| -> bool {
            out.shapes.iter().any(|s| match &s.shape {
                egui::Shape::Text(t) => t.galley.text().contains(needle),
                _ => false,
            })
        };
        for cat in 0..=11u8 {
            app.dialogs.format.fmt_tab = 0;
            app.dialogs.format.fmt_num_cat = cat;
            let groups = if cat == 10 {
                sheetcore::number_format_catalog::SPECIAL_GROUPS.len()
            } else {
                1
            };
            for gi in 0..groups {
                app.dialogs.format.fmt_num_special_group = gi;
                let out = settle(&mut app);
                for forbidden in ["只缩放显示单位", "完全兼容", "160+"] {
                    assert!(
                        !contains_text(&out, forbidden),
                        "分类 {cat} (group={gi}) 不应渲染底部说明框或宣传文案: {forbidden}"
                    );
                }
            }
        }

        // 2. 6 个页签在常规桌面视口下保持一致的稳定窗口高度（无上下跳动）。
        let mut heights = Vec::new();
        for tab in 0..=5u8 {
            app.dialogs.format.fmt_tab = tab;
            let out = settle(&mut app);
            let rect = ctx.memory(|m| m.area_rect(area)).unwrap();
            assert!(
                rect.width() <= 663.0 && rect.height() <= 560.0,
                "tab={tab}: {rect:?}"
            );
            for label in ["确定", "取消"] {
                assert!(dialog_text(&out, label).is_some(), "tab={tab} 缺少 {label}");
            }
            heights.push(rect.height());
        }
        let min_h = heights.iter().copied().fold(f32::INFINITY, f32::min);
        let max_h = heights.iter().copied().fold(0.0_f32, f32::max);
        assert!(
            (max_h - min_h) <= 2.0,
            "各页签高度应保持一致无跳动: {heights:?}"
        );

        // 3. 全部 4 套具体主题（浅色/护眼/深色/高对比）均可无异常渲染全部 6 个页签。
        for theme in crate::theme::AppTheme::ALL {
            crate::theme::apply_app_theme(&ctx, theme);
            for tab in 0..=5u8 {
                app.dialogs.format.fmt_tab = tab;
                let out = settle(&mut app);
                for label in ["确定", "取消"] {
                    assert!(
                        dialog_text(&out, label).is_some(),
                        "{theme:?} tab={tab} 缺少 {label}"
                    );
                }
            }
        }
        crate::theme::apply_app_theme(&ctx, crate::theme::AppTheme::Light);
    }

    #[test]
    fn mini_toolbar_inline_color_palette_emits_live_preview_and_uses_popup_shadow() {
        let _env = crate::test_env::TestEnv::new("mini-toolbar-live-preview");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        let orig_dirty = app.wb.dirty;
        let orig_gen = app.doc_gen;
        let orig_style = app.current_style();
        assert!(!app.undo.can_undo());

        // Verify popup_shadow respects HighContrast invariance while diffusing in normal themes
        let hc_pal = crate::theme::palette_for(crate::theme::AppTheme::HighContrast);
        assert_eq!(ui_kit::popup_shadow(hc_pal), egui::epaint::Shadow::NONE);
        let light_pal = crate::theme::palette_for(crate::theme::AppTheme::Light);
        assert!(ui_kit::popup_shadow(light_pal).blur > 0);

        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let menu_rect = Rect::from_min_size(egui::pos2(300.0, 260.0), Vec2::new(200.0, 260.0));
        app.interaction.ctx_menu = Some(crate::CtxMenuState {
            kind: crate::CtxKind::Cell,
            pos: menu_rect.min,
            idx: 0,
            frame: 1,
            key: 0,
            sub: None,
            sub_key: 0,
        });

        let mut t = 0.0_f64;
        let mut run_mini = |app: &mut SheetApp, events: Vec<egui::Event>| {
            t += 0.25;
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(t),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    app.interaction.ctx_rects.clear();
                    app.interaction.ctx_rects.push(menu_rect);
                    app.draw_mini_toolbar(ctx, menu_rect);
                },
            )
        };

        // Open inline fill palette directly via mini toolbar temp mode (same state toggled by arrow click)
        let font_pop_id = egui::Id::new("wps_mini_font_pop");
        ctx.data_mut(|d| d.insert_temp(font_pop_id, (Some(1u64), 3u8)));
        let _ = run_mini(&mut app, vec![]);
        let out = run_mini(&mut app, vec![]);
        assert!(
            app.interaction.ctx_rects.len() >= 3,
            "inline mini-toolbar color palette must register its rect into ctx_rects"
        );

        let green_col = Color32::from_rgb(0, 176, 80);
        fn find_swatch(shape: &egui::Shape, target: Color32) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Rect(r) if r.fill == target && r.rect.width() <= 20.0 && r.rect.height() <= 20.0 => {
                    Some(r.rect.center())
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| find_swatch(s, target)),
                _ => None,
            }
        }
        let green_center = out
            .shapes
            .iter()
            .find_map(|s| find_swatch(&s.shape, green_col))
            .expect("inline mini-toolbar palette must paint green swatch");

        // Hover green swatch -> sets LiveStylePreview.fill without mutating workbook
        let _ = run_mini(&mut app, vec![egui::Event::PointerMoved(green_center)]);
        let prev = crate::wps_menus::active_live_style_preview(&ctx)
            .expect("hovering mini-toolbar fill palette must emit LiveStylePreview");
        assert_eq!(prev.fill, Some([0, 176, 80]));
        assert!(!prev.clear_fill);

        // Move pointer off palette -> expires cleanly once stale by >1 pass
        let _ = run_mini(&mut app, vec![egui::Event::PointerMoved(egui::pos2(1100.0, 700.0))]);
        let _ = run_mini(&mut app, vec![egui::Event::PointerMoved(egui::pos2(1100.0, 700.0))]);
        assert!(
            crate::wps_menus::active_live_style_preview(&ctx).is_none(),
            "unhovering mini-toolbar palette must expire preview"
        );

        // Zero mutation invariant
        assert_eq!(app.wb.dirty, orig_dirty);
        assert_eq!(app.doc_gen, orig_gen);
        assert_eq!(app.current_style(), orig_style);
        assert!(!app.undo.can_undo());
    }
}

#[allow(clippy::too_many_arguments)]
fn category_code_sample(
    cat: u8,
    dec: u8,
    sep: bool,
    neg: u8,
    zero_mode: u8,
    pct_style: u8,
    sci_eng: bool,
    special_group: usize,
    sym: usize,
    cur_mode: sheetcore::currency::CurrencyDisplayMode,
    cur_fmt: &str,
) -> String {
    use sheetcore::number_format_catalog as catlog;
    match cat {
        0 => String::new(),
        1 => catlog::build_number_format(dec, sep, neg, zero_mode),
        2 => sheetcore::currency::build_currency_format(sym, cur_mode, dec, neg),
        3 => sheetcore::currency::build_accounting_format(sym, cur_mode, dec),
        4 => {
            if catlog::DATE_PRESETS.iter().any(|p| p.code == cur_fmt) {
                cur_fmt.to_string()
            } else {
                "yyyy-mm-dd".to_string()
            }
        }
        5 => {
            if catlog::TIME_PRESETS.iter().any(|p| p.code == cur_fmt) {
                cur_fmt.to_string()
            } else {
                "hh:mm:ss".to_string()
            }
        }
        6 => catlog::build_percent_format(dec, sep, pct_style),
        7 => {
            if catlog::FRACTION_PRESETS.iter().any(|p| p.code == cur_fmt) {
                cur_fmt.to_string()
            } else {
                "# ?/?".to_string()
            }
        }
        8 => catlog::build_scientific_format(dec, sci_eng),
        9 => "@".to_string(),
        10 => {
            if catlog::match_special_format(cur_fmt).is_some() {
                cur_fmt.to_string()
            } else {
                let grp = catlog::SPECIAL_GROUPS
                    .get(special_group)
                    .unwrap_or(&catlog::SPECIAL_GROUPS[catlog::SPECIAL_UNIT_GROUP_IDX]);
                grp.options
                    .get(grp.default_sub)
                    .or_else(|| grp.options.first())
                    .map_or("[DBNum2][$¥-804]#,##0.00", |o| o.code)
                    .to_string()
            }
        }
        _ => cur_fmt.to_string(),
    }
}

/// 将数字格式代码解析出的 `[Red]` / `[Color10]` 等 RGB 颜色映射为浅/深色主题下皆清晰可读的预览色。
fn resolve_preview_color(rgb: Option<[u8; 3]>, pal: crate::theme::ThemePalette) -> Color32 {
    let Some([r, g, b]) = rgb else {
        return pal.text;
    };
    if r >= 200 && g <= 40 && b <= 40 {
        return pal.err_fg;
    }
    if g >= 100 && r <= 40 && b <= 40 {
        return if pal.theme.is_dark() {
            Color32::from_rgb(82, 212, 126)
        } else {
            Color32::from_rgb(16, 137, 62)
        };
    }
    if r == 0 && g == 0 && b == 0 && pal.theme.is_dark() {
        return pal.text;
    }
    Color32::from_rgb(r, g, b)
}

/// 在给定矩形内绘制背景色与非纯色图案填充（复用于「填充/图案」页签的 17 项图案缩略格及底部大预览）。
fn paint_pattern_preview(
    painter: &egui::Painter,
    rect: Rect,
    bg: Option<[u8; 3]>,
    pattern_style: u8,
    pattern_color: [u8; 3],
    pal: crate::theme::ThemePalette,
) {
    let base = bg.map_or(if pal.theme.is_dark() { Color32::from_rgb(245, 247, 250) } else { Color32::WHITE }, |c| {
        Color32::from_rgb(c[0], c[1], c[2])
    });
    painter.rect_filled(rect, 2.0, base);
    if pattern_style != 0 {
        let fp = sheetcore::style_ext::SimpleFillPattern {
            kind: pattern_style,
            fg: pattern_color,
        }
        .to_fill_pattern(bg);
        let mut mesh = egui::Mesh::default();
        SheetApp::append_pattern_to_mesh(&mut mesh, rect, &fp, rect);
        if !mesh.is_empty() {
            painter.with_clip_rect(rect).add(egui::Shape::mesh(mesh));
        }
    }
}

/// WPS / Excel 风格交互式半圆方向时钟盘（支持鼠标点击/拖动调节 -90°..=+90° 及 15° 刻度吸附）。
fn draw_orientation_dial(
    ui: &mut egui::Ui,
    rotation: &mut i16,
    vertical_text: &mut bool,
    rotation_mixed: bool,
    touched_rot: &mut bool,
    touched_vert: &mut bool,
) {
    let pal = crate::theme::palette();
    let tr = crate::i18n::pick;
    let dial_size = Vec2::new(124.0, 96.0);
    let (rect, resp) = ui.allocate_exact_size(dial_size, Sense::click_and_drag());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let painter = ui.painter();
    painter.rect(
        rect,
        6.0,
        pal.card_bg,
        Stroke::new(1.0_f32, pal.card_border),
        egui::StrokeKind::Inside,
    );

    let center = egui::pos2(rect.left() + 26.0, rect.center().y);
    let radius = 39.0f32;

    // 拖动或点击更新角度（以 center 为原点，向右为 0°，向上为 +90°，向下为 -90°）
    if (resp.clicked() || resp.dragged())
        && let Some(pos) = resp.interact_pointer_pos()
    {
        let dx = (pos.x - center.x).max(0.001);
        let dy = center.y - pos.y; // 向上为正
        let mut deg = dy.atan2(dx).to_degrees().round() as i16;
        deg = deg.clamp(-90, 90);
        // 靠近 15° 刻度（±3° 内）自动轻微吸附，拖动体验与 Excel/WPS 一致
        let nearest15 = ((deg as f32 / 15.0).round() as i16 * 15).clamp(-90, 90);
        if (deg - nearest15).abs() <= 3 {
            deg = nearest15;
        }
        *rotation = deg;
        *vertical_text = false;
        *touched_rot = true;
        *touched_vert = true;
    }

    // 半圆背景弧与 15° 刻度点（-90°..=+90°，共 13 个刻度）
    for step in -6..=6 {
        let deg = step * 15;
        let rad = (deg as f32).to_radians();
        let pt = egui::pos2(center.x + radius * rad.cos(), center.y - radius * rad.sin());
        let is_major = deg % 45 == 0;
        let is_sel = !*vertical_text && !rotation_mixed && *rotation == deg as i16;
        if is_sel {
            painter.circle_filled(pt, 4.0, pal.accent);
        } else if is_major {
            painter.rect_filled(Rect::from_center_size(pt, Vec2::splat(4.5)), 1.0, pal.text_weak);
        } else {
            painter.circle_filled(pt, 1.8, pal.card_border);
        }
    }

    // 基准竖线（+90° 到 -90°）与水平基线
    painter.line_segment(
        [
            egui::pos2(center.x, center.y - radius),
            egui::pos2(center.x, center.y + radius),
        ],
        Stroke::new(1.0_f32, pal.card_border),
    );

    // 当前角度指针与旋转示例文本
    if !*vertical_text && !rotation_mixed {
        let deg = (*rotation).clamp(-90, 90);
        let rad = (deg as f32).to_radians();
        let tip = egui::pos2(
            center.x + (radius - 2.0) * rad.cos(),
            center.y - (radius - 2.0) * rad.sin(),
        );
        painter.line_segment([center, tip], Stroke::new(1.8_f32, pal.accent));
        painter.circle_filled(tip, 3.8, pal.accent);
        painter.circle_filled(center, 2.5, pal.accent);

        let sample_galley = painter.layout_no_wrap(
            tr("文本", "Text").to_owned(),
            FontId::proportional(11.0),
            pal.text,
        );
        let angle = -rad;
        let (sa, ca) = angle.sin_cos();
        let dist = 12.0f32;
        let hy = sample_galley.size().y * 0.5;
        let px = center.x + dist * ca + hy * sa;
        let py = center.y + dist * sa - hy * ca;
        painter.add(egui::Shape::Text(
            egui::epaint::TextShape::new(egui::pos2(px, py), sample_galley, pal.text)
                .with_angle(angle),
        ));
    } else {
        painter.circle_filled(center, 2.5, pal.text_muted);
    }

    let _ = resp.on_hover_text(tr(
        "点击或拖动半圆刻度盘设置文字旋转角度（-90° 至 90°）",
        "Click or drag the dial to set text rotation (-90° to 90°)",
    ));
}

fn fmt_checked_pill(ui: &mut egui::Ui, checked: bool, label: &str, tip: &str) -> egui::Response {
    let pal = crate::theme::palette();
    let enabled = ui.is_enabled();
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::proportional(ui_kit::T_BODY),
        if checked { pal.accent } else { pal.text },
    );
    let check_w = if checked { 16.0 } else { 0.0 };
    let w = (galley.size().x + check_w + 18.0).max(76.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 26.0), if enabled { Sense::click() } else { Sense::hover() });
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let bg = if !enabled {
        pal.surface_subtle()
    } else if checked {
        pal.accent_tint
    } else if resp.hovered() {
        pal.hover
    } else {
        pal.card_bg
    };
    let border = if !enabled {
        pal.card_border
    } else if checked || resp.has_focus() {
        pal.accent
    } else if resp.hovered() {
        pal.text_muted
    } else {
        pal.card_border
    };
    ui.painter().rect(rect, 5.0, bg, Stroke::new(1.0_f32, border), egui::StrokeKind::Inside);
    let ink = if !enabled {
        ui_kit::disabled_color(pal)
    } else if checked {
        pal.accent
    } else {
        pal.text
    };
    let mut tx = rect.left() + 9.0;
    if checked {
        ui_kit::paint_check(ui.painter(), egui::pos2(tx + 5.0, rect.center().y), 10.0, ink);
        tx += 16.0;
    }
    ui.painter().text(
        egui::pos2(tx, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(ui_kit::T_BODY),
        ink,
    );
    resp.on_hover_text(tip)
}

/// 可搜索的全球币种下拉选择器（`Ctrl+1` 设置单元格格式与透视表数值格式共用）。
///
/// 顶部固定「无」与常用金融/外贸币种，下方完整列出 ISO 4217 全球现行币种（160+ 种），
/// 支持按符号、三字码、中文名、地区与英文名实时过滤。
pub(crate) fn draw_currency_picker(
    ui: &mut egui::Ui,
    id_salt: &str,
    sym_idx: &mut usize,
    mode: sheetcore::currency::CurrencyDisplayMode,
    search: &mut String,
    width: f32,
) -> bool {
    let pal = crate::theme::palette();
    let cur_spec = sheetcore::currency::get(*sym_idx);
    let popup_id = ui.make_persistent_id(id_salt);
    let pass_id = popup_id.with("pass");
    let was_open = ui.memory(|m| m.is_popup_open(popup_id));

    let (btn_rect, btn_resp) = ui.allocate_exact_size(Vec2::new(width, 26.0), Sense::click());
    if btn_resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let bg = if was_open {
        pal.grid_bg
    } else if btn_resp.hovered() {
        pal.hover
    } else {
        pal.card_bg
    };
    let border = if was_open || btn_resp.has_focus() { pal.accent } else { pal.card_border };
    ui.painter().rect(
        btn_rect,
        4.0,
        bg,
        Stroke::new(if was_open || btn_resp.has_focus() { 1.5 } else { 1.0_f32 }, border),
        egui::StrokeKind::Inside,
    );
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let label_text = if en {
        if cur_spec.is_none() {
            "None".to_string()
        } else {
            match mode {
                sheetcore::currency::CurrencyDisplayMode::Symbol => {
                    format!("{}  {} ({})", cur_spec.symbol, cur_spec.en_name, cur_spec.code)
                }
                sheetcore::currency::CurrencyDisplayMode::IsoCode => {
                    format!("{}  {}", cur_spec.code, cur_spec.en_name)
                }
            }
        }
    } else {
        cur_spec.short_label(mode)
    };
    ui.painter()
        .with_clip_rect(Rect::from_min_max(
            egui::pos2(btn_rect.left() + 8.0, btn_rect.top()),
            egui::pos2(btn_rect.right() - 20.0, btn_rect.bottom()),
        ))
        .text(
            egui::pos2(btn_rect.left() + 8.0, btn_rect.center().y),
            Align2::LEFT_CENTER,
            &label_text,
            FontId::proportional(ui_kit::T_BODY),
            pal.text,
        );
    if was_open {
        ui_kit::caret_up(ui, egui::pos2(btn_rect.right() - 10.0, btn_rect.center().y), pal.accent);
    } else {
        ui_kit::caret(ui, egui::pos2(btn_rect.right() - 10.0, btn_rect.center().y), pal.text_weak);
    }

    let mut just_opened = false;
    if btn_resp.clicked() {
        ui.memory_mut(|m| m.toggle_popup(popup_id));
        if !was_open {
            just_opened = true;
            ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
        }
    }

    let mut changed = false;
    if ui.memory(|m| m.is_popup_open(popup_id)) {
        let screen = ui.ctx().screen_rect();
        let pop_w = width.max(316.0).min((screen.width() - 16.0).max(200.0));
        let below_space = (screen.bottom() - btn_rect.bottom() - 8.0).max(0.0);
        let above_space = (btn_rect.top() - screen.top() - 8.0).max(0.0);
        let max_scroll_h = (below_space.max(above_space) - 92.0).clamp(112.0, 248.0);
        let flip_up = below_space < 220.0 && above_space > below_space;
        let last_h = ui
            .ctx()
            .data(|d| d.get_temp::<f32>(popup_id.with("h")))
            .unwrap_or(max_scroll_h + 88.0)
            .min((screen.height() - 16.0).max(160.0));
        let pos_x = btn_rect
            .left()
            .clamp(screen.left() + 4.0, (screen.right() - pop_w - 4.0).max(screen.left() + 4.0));
        let pos_y = if flip_up {
            (btn_rect.top() - last_h - 3.0).max(screen.top() + 4.0)
        } else {
            (btn_rect.bottom() + 3.0).min((screen.bottom() - last_h - 4.0).max(screen.top() + 4.0))
        };

        let (sel_bg, sel_fg) = ui_kit::active_dialog_tab_colors(pal);
        let area = egui::Area::new(popup_id)
            .order(egui::Order::Tooltip)
            .fixed_pos(egui::pos2(pos_x, pos_y))
            .show(ui.ctx(), |ui| {
                ui_kit::popup_frame(ui.style())
                    .shadow(ui_kit::popup_shadow(pal))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        let inner_w = (pop_w - 16.0).max(180.0);
                        ui.set_width(inner_w);
                        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);

                        ui.horizontal(|ui| {
                            let clear_w = if search.is_empty() { 0.0 } else { 24.0 };
                            let search_resp = ui_kit::singleline_input(
                                ui,
                                search,
                                (inner_w - clear_w - 4.0).max(140.0),
                                tr(
                                    "搜索：符号 / ISO代码 / 中文 / 英文（如 港币、HKD、£）",
                                    "Search symbol, ISO code, or name (e.g. USD, EUR, £)",
                                ),
                            );
                            if just_opened {
                                search_resp.request_focus();
                            }
                            if !search.is_empty()
                                && ui_kit::close_icon_button(ui, tr("清空搜索", "Clear search"))
                                    .clicked()
                            {
                                search.clear();
                                search_resp.request_focus();
                            }
                        });

                        let hits = sheetcore::currency::search_indices(search);
                        if !search.trim().is_empty() {
                            let sub_hint = if en {
                                format!("{} match(es)", hits.len())
                            } else {
                                format!("匹配 {} 项", hits.len())
                            };
                            ui.label(egui::RichText::new(sub_hint).size(ui_kit::T_SMALL).color(pal.text_weak));
                            ui.separator();
                        }

                        let row_w = (inner_w - 10.0).max(160.0);
                        let mut draw_row = |ui: &mut egui::Ui, idx: usize| -> bool {
                            let spec = &sheetcore::currency::CURRENCIES[idx];
                            let selected = *sym_idx == idx;
                            let (r, resp) = ui.allocate_exact_size(Vec2::new(row_w, 24.0), Sense::click());
                            if resp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            let fill = if selected {
                                sel_bg
                            } else if resp.hovered() {
                                pal.hover
                            } else {
                                Color32::TRANSPARENT
                            };
                            if fill != Color32::TRANSPARENT {
                                ui.painter().rect_filled(r, 4.0, fill);
                            }
                            let ink = if selected { sel_fg } else { pal.text };
                            let weak_ink = if selected { sel_fg } else { pal.text_weak };
                            if spec.is_none() {
                                ui.painter().text(
                                    egui::pos2(r.left() + 8.0, r.center().y),
                                    Align2::LEFT_CENTER,
                                    tr("无（不显示货币符号）", "None (no currency symbol)"),
                                    FontId::proportional(ui_kit::T_BODY),
                                    ink,
                                );
                            } else {
                                let badge = match mode {
                                    sheetcore::currency::CurrencyDisplayMode::Symbol => spec.symbol,
                                    sheetcore::currency::CurrencyDisplayMode::IsoCode => spec.code,
                                };
                                ui.painter()
                                    .with_clip_rect(Rect::from_min_max(
                                        egui::pos2(r.left() + 6.0, r.top()),
                                        egui::pos2(r.left() + 56.0, r.bottom()),
                                    ))
                                    .text(
                                        egui::pos2(r.left() + 8.0, r.center().y),
                                        Align2::LEFT_CENTER,
                                        badge,
                                        FontId::monospace(12.0),
                                        ink,
                                    );
                                let main_lbl = if en {
                                    spec.en_name.to_string()
                                } else {
                                    format!("{} ({})", spec.zh_name, spec.code)
                                };
                                let right_col_w = if en { 48.0 } else { 88.0 };
                                ui.painter()
                                    .with_clip_rect(Rect::from_min_max(
                                        egui::pos2(r.left() + 58.0, r.top()),
                                        egui::pos2(r.right() - right_col_w, r.bottom()),
                                    ))
                                    .text(
                                        egui::pos2(r.left() + 58.0, r.center().y),
                                        Align2::LEFT_CENTER,
                                        &main_lbl,
                                        FontId::proportional(ui_kit::T_BODY),
                                        ink,
                                    );
                                ui.painter()
                                    .with_clip_rect(Rect::from_min_max(
                                        egui::pos2(r.right() - right_col_w + 2.0, r.top()),
                                        egui::pos2(r.right() - 6.0, r.bottom()),
                                    ))
                                    .text(
                                        egui::pos2(r.right() - 6.0, r.center().y),
                                        Align2::RIGHT_CENTER,
                                        if en { spec.code } else { spec.region_zh },
                                        FontId::proportional(ui_kit::T_SMALL),
                                        weak_ink,
                                    );
                            }
                            if resp.clicked() {
                                *sym_idx = idx;
                                return true;
                            }
                            false
                        };

                        ui_kit::style_list_scrollbar(ui);
                        egui::ScrollArea::vertical()
                            .id_salt((id_salt, "scroll"))
                            .max_height(max_scroll_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                if search.trim().is_empty() {
                                    if draw_row(ui, sheetcore::currency::CURRENCY_NONE_IDX) {
                                        changed = true;
                                    }
                                    ui.add_space(2.0);
                                    ui.label(
                                        egui::RichText::new(tr("常用币种", "Common Currencies"))
                                            .size(ui_kit::T_SMALL)
                                            .strong()
                                            .color(pal.text_weak),
                                    );
                                    for (idx, spec) in sheetcore::currency::CURRENCIES.iter().enumerate().skip(1) {
                                        if spec.common && draw_row(ui, idx) {
                                            changed = true;
                                        }
                                    }
                                    ui.add_space(4.0);
                                    ui.separator();
                                    ui.label(
                                        egui::RichText::new(tr(
                                            "全部全球币种 (ISO 4217)",
                                            "All World Currencies (ISO 4217)",
                                        ))
                                        .size(ui_kit::T_SMALL)
                                        .strong()
                                        .color(pal.text_weak),
                                    );
                                    for (idx, spec) in sheetcore::currency::CURRENCIES.iter().enumerate().skip(1) {
                                        if !spec.common && draw_row(ui, idx) {
                                            changed = true;
                                        }
                                    }
                                } else if hits.is_empty() {
                                    ui.add_space(12.0);
                                    ui.label(
                                        egui::RichText::new(tr(
                                            "未找到匹配币种，可切换到「自定义」输入任意格式代码",
                                            "No matching currency found. Switch to Custom to enter any format code.",
                                        ))
                                        .size(ui_kit::T_BODY)
                                        .color(pal.text_weak),
                                    );
                                } else {
                                    for idx in hits {
                                        if draw_row(ui, idx) {
                                            changed = true;
                                        }
                                    }
                                }
                            });
                    });
            });
        ui.ctx().data_mut(|d| d.insert_temp(popup_id.with("h"), area.response.rect.height()));
        if changed || ui_kit::should_dismiss_popup(ui.ctx(), pass_id, &[btn_rect, area.response.rect]) {
            ui.memory_mut(|m| m.close_popup());
            ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
        }
    } else {
        ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
    }
    changed
}

impl SheetApp {
    /// WPS 268×64 浮动 Mini 格式工具栏（搭配单元格右键菜单同屏出现）
    pub(crate) fn draw_mini_toolbar(&mut self, ctx: &egui::Context, menu_rect: Rect) {
        let screen = ctx.screen_rect();
        let w = 268.0f32;
        let h = 64.0f32;
        let size = Vec2::new(w, h);
        let bounds = screen.shrink(6.0);
        if bounds.width() < w || bounds.height() < h {
            return;
        }
        let x = menu_rect.left().clamp(bounds.left(), bounds.right() - w);
        let y = menu_rect.top().clamp(bounds.top(), bounds.bottom() - h);
        let right = menu_rect.right() + 8.0;
        let left = menu_rect.left() - w - 8.0;
        let positions = [
            egui::pos2(x, menu_rect.top() - h - 8.0),
            egui::pos2(x, menu_rect.bottom() + 8.0),
            egui::pos2(right, y),
            egui::pos2(left, y),
            egui::pos2(right, bounds.bottom() - h),
            egui::pos2(left, bounds.bottom() - h),
        ];
        let Some(mini_rect) = positions.into_iter().map(|p| Rect::from_min_size(p, size)).find(|r| {
            bounds.contains_rect(*r) && !r.intersects(menu_rect)
                && !self.interaction.ctx_rects.iter().any(|visible| r.intersects(*visible))
        }) else {
            return;
        };
        self.interaction.ctx_rects.push(mini_rect);

        let cur = self.current_style();
        let session = self.interaction.ctx_menu.as_ref().map(|m| m.frame);
        let font_pop_id = egui::Id::new("wps_mini_font_pop");
        let size_pop_id = font_pop_id.with("choices");
        let mut pop_mode = ctx.data_mut(|d| d.get_temp::<(Option<u64>, u8)>(font_pop_id))
            .filter(|(opened, _)| *opened == session).map_or(0, |(_, mode)| mode);

        let mut act: Option<String> = None;
        let mut set_font: Option<String> = None;
        let mut set_size: Option<f32> = None;
        let mut apply_fill_direct = false;
        let mut apply_font_direct = false;
        let mut picked_fill: Option<Option<[u8; 3]>> = None;
        let mut picked_font: Option<[u8; 3]> = None;
        let prev_pop_mode = pop_mode;

        let tr = crate::i18n::pick;
        let pal = crate::theme::palette();
        let paint_mini_sep = |ui: &mut egui::Ui| {
            let (sr, _) = ui.allocate_exact_size(Vec2::new(5.0, 18.0), Sense::hover());
            let x = sr.center().x;
            ui.painter().vline(
                x,
                (sr.top() + 2.0)..=(sr.bottom() - 2.0),
                Stroke::new(1.0_f32, pal.chrome_separator()),
            );
        };
        let mini_id = egui::Id::new("wps_mini_toolbar");
        let mini_enter = ui_kit::anim_enter(ctx, mini_id.with(session));
        egui::Area::new(mini_id)
            .order(egui::Order::Foreground)
            .fixed_pos(mini_rect.min + Vec2::new(0.0, (1.0 - mini_enter) * 3.0))
            .show(ctx, |ui| {
                ui_kit::popup_frame(ui.style())
                    .shadow(ui_kit::popup_shadow(pal))
                    .inner_margin(egui::Margin::symmetric(7, 5))
                    .show(ui, |ui| {
                        ui.set_min_size(Vec2::new(w - 14.0, h - 10.0));
                        ui.spacing_mut().item_spacing = Vec2::new(2.0, 4.0);

                        // Row 1: 字体(74) + 字号(40) + A+(22) + A-(22) | B(22) + I(22) + U(22)
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 2.0;
                            let flabel = if cur.font.is_empty() {
                                tr("思源黑体", "Source Han")
                            } else {
                                cur.font.as_str()
                            };
                            let (fr, fresp) = ui.allocate_exact_size(Vec2::new(74.0, 22.0), Sense::click());
                            if fresp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            let f_hov = ui_kit::anim_hover(ui.ctx(), fresp.id.with("hov"), fresp.hovered() || pop_mode == 1);
                            let f_border = if pop_mode == 1 || fresp.has_focus() {
                                pal.accent
                            } else {
                                ui_kit::lerp_color(pal.card_border, pal.text_muted, f_hov)
                            };
                            ui.painter().rect(
                                fr,
                                4.0,
                                ui_kit::lerp_color(pal.grid_bg, pal.hover, f_hov),
                                Stroke::new(1.0_f32, f_border),
                                egui::StrokeKind::Inside,
                            );
                            let font_label = Rect::from_min_max(
                                fr.left_top() + egui::vec2(5.0, 0.0),
                                fr.right_bottom() - egui::vec2(15.0, 0.0),
                            );
                            ui.painter_at(font_label).text(
                                egui::pos2(fr.left() + 5.0, fr.center().y),
                                Align2::LEFT_CENTER,
                                flabel,
                                FontId::proportional(11.0),
                                pal.text,
                            );
                            if pop_mode == 1 {
                                ui_kit::caret_up(ui, egui::pos2(fr.right() - 7.0, fr.center().y), pal.accent);
                            } else {
                                ui_kit::caret(ui, egui::pos2(fr.right() - 7.0, fr.center().y), pal.text_muted);
                            }
                            ui_kit::focus_ring(ui, &fresp, fr, 4.0);
                            ui_kit::a11y_name(&fresp, tr("字体", "Font"), true, Some(pop_mode == 1));
                            if fresp.on_hover_text(tr("字体", "Font")).clicked() {
                                pop_mode = if pop_mode == 1 { 0 } else { 1 };
                            }

                            let (sr, sresp) = ui.allocate_exact_size(Vec2::new(40.0, 22.0), Sense::click());
                            if sresp.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            let s_hov = ui_kit::anim_hover(ui.ctx(), sresp.id.with("hov"), sresp.hovered() || pop_mode == 2);
                            let s_border = if pop_mode == 2 || sresp.has_focus() {
                                pal.accent
                            } else {
                                ui_kit::lerp_color(pal.card_border, pal.text_muted, s_hov)
                            };
                            ui.painter().rect(
                                sr,
                                4.0,
                                ui_kit::lerp_color(pal.grid_bg, pal.hover, s_hov),
                                Stroke::new(1.0_f32, s_border),
                                egui::StrokeKind::Inside,
                            );
                            ui.painter().text(
                                egui::pos2(sr.left() + 5.0, sr.center().y),
                                Align2::LEFT_CENTER,
                                format!("{}", cur.size as i32),
                                FontId::proportional(11.0),
                                pal.text,
                            );
                            if pop_mode == 2 {
                                ui_kit::caret_up(ui, egui::pos2(sr.right() - 6.0, sr.center().y), pal.accent);
                            } else {
                                ui_kit::caret(ui, egui::pos2(sr.right() - 6.0, sr.center().y), pal.text_muted);
                            }
                            ui_kit::focus_ring(ui, &sresp, sr, 4.0);
                            ui_kit::a11y_name(&sresp, tr("字号", "Font Size"), true, Some(pop_mode == 2));
                            if sresp.on_hover_text(tr("字号", "Font Size")).clicked() {
                                pop_mode = if pop_mode == 2 { 0 } else { 2 };
                            }

                            if ui_kit::small_icon_action(
                                ui,
                                Icon::FontGrow,
                                tr("增大字号", "Increase Font Size"),
                                None,
                            )
                            .clicked()
                            {
                                act = Some("GrowFont".into());
                            }
                            if ui_kit::small_icon_action(
                                ui,
                                Icon::FontShrink,
                                tr("减小字号", "Decrease Font Size"),
                                None,
                            )
                            .clicked()
                            {
                                act = Some("ShrinkFont".into());
                            }
                            paint_mini_sep(ui);
                            if ui_kit::text_toggle_named(
                                ui,
                                "B",
                                cur.bold,
                                tr("加粗", "Bold"),
                                true,
                                false,
                                false,
                            )
                            .clicked()
                            {
                                act = Some("Bold".into());
                            }
                            if ui_kit::text_toggle_named(
                                ui,
                                "I",
                                cur.italic,
                                tr("倾斜", "Italic"),
                                false,
                                true,
                                false,
                            )
                            .clicked()
                            {
                                act = Some("Italic".into());
                            }
                            if ui_kit::text_toggle_named(
                                ui,
                                "U",
                                cur.underline,
                                tr("下划线", "Underline"),
                                false,
                                false,
                                true,
                            )
                            .clicked()
                            {
                                act = Some("Underline".into());
                            }
                        });

                        // Row 2: Fill split + FontColor split | Border | Align L/C/R | Merge + % + ,
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 1.5;
                            // Fill color split
                            let fill_c = Color32::from_rgb(self.clipboard.last_fill_color[0], self.clipboard.last_fill_color[1], self.clipboard.last_fill_color[2]);
                            let fc_r = ui_kit::color_button_named(
                                ui,
                                Icon::Fill,
                                fill_c,
                                tr("填充颜色", "Fill Color"),
                            );
                            if fc_r.clicked() {
                                apply_fill_direct = true;
                            }
                            let fa_r = ui_kit::arrow_glyph_button(
                                ui,
                                Vec2::new(11.0, 22.0),
                                if pop_mode == 3 { pal.accent } else { pal.text_weak },
                            );
                            if pop_mode == 3 {
                                ui.painter().rect_stroke(
                                    fa_r.rect,
                                    3.0,
                                    Stroke::new(1.0_f32, pal.accent),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            ui_kit::a11y_name(&fa_r, tr("选择填充颜色", "Choose Fill Color"), true, Some(pop_mode == 3));
                            if fa_r.on_hover_text(tr("选择填充颜色", "Choose Fill Color")).clicked() {
                                pop_mode = if pop_mode == 3 { 0 } else { 3 };
                                self.chrome.color_popup = None;
                            }

                            // Font color split
                            let font_c = Color32::from_rgb(self.clipboard.last_font_color[0], self.clipboard.last_font_color[1], self.clipboard.last_font_color[2]);
                            let fcr = ui_kit::color_button_named(
                                ui,
                                Icon::FontColor,
                                font_c,
                                tr("字体颜色", "Font Color"),
                            );
                            if fcr.clicked() {
                                apply_font_direct = true;
                            }
                            let far = ui_kit::arrow_glyph_button(
                                ui,
                                Vec2::new(11.0, 22.0),
                                if pop_mode == 4 { pal.accent } else { pal.text_weak },
                            );
                            if pop_mode == 4 {
                                ui.painter().rect_stroke(
                                    far.rect,
                                    3.0,
                                    Stroke::new(1.0_f32, pal.accent),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            ui_kit::a11y_name(&far, tr("选择字体颜色", "Choose Font Color"), true, Some(pop_mode == 4));
                            if far.on_hover_text(tr("选择字体颜色", "Choose Font Color")).clicked() {
                                pop_mode = if pop_mode == 4 { 0 } else { 4 };
                                self.chrome.color_popup = None;
                            }

                            paint_mini_sep(ui);
                            if ui_kit::small_icon_action(
                                ui,
                                Icon::Border,
                                tr("应用边框", "Borders"),
                                None,
                            )
                            .clicked()
                            {
                                act = Some("BordersDefault".into());
                            }
                            paint_mini_sep(ui);
                            if ui_kit::small_icon_action(
                                ui,
                                Icon::AlignL,
                                tr("左对齐", "Align Left"),
                                Some(cur.halign == 1),
                            )
                            .clicked()
                            {
                                act = Some("AlignLeft".into());
                            }
                            if ui_kit::small_icon_action(
                                ui,
                                Icon::AlignC,
                                tr("居中", "Center"),
                                Some(cur.halign == 2),
                            )
                            .clicked()
                            {
                                act = Some("AlignCenter".into());
                            }
                            if ui_kit::small_icon_action(
                                ui,
                                Icon::AlignR,
                                tr("右对齐", "Align Right"),
                                Some(cur.halign == 3),
                            )
                            .clicked()
                            {
                                act = Some("AlignRight".into());
                            }
                            paint_mini_sep(ui);
                            let merge_checked = self.ctl_state("MergeCenter").checked;
                            if ui_kit::small_icon_action(
                                ui,
                                Icon::Merge,
                                tr("合并居中", "Merge & Center"),
                                Some(merge_checked),
                            )
                            .clicked()
                            {
                                act = Some("MergeCenter".into());
                            }
                            if ui_kit::small_icon_action(
                                ui,
                                Icon::Percent,
                                tr("百分比", "Percent Style"),
                                Some(cur.format.contains('%')),
                            )
                            .clicked()
                            {
                                act = Some("PercentStyle".into());
                            }
                            if ui_kit::small_icon_action(
                                ui,
                                Icon::Comma,
                                tr("千分位", "Comma Style"),
                                Some(cur.format.contains("#,##0")),
                            )
                            .clicked()
                            {
                                act = Some("CommaStyle".into());
                            }
                        });
                    });
            });

        // 内联字体 / 字号 / 调色盘浮层（同屏保护：框体注册进 self.ctx_rects，防止点选被当成外部关闭）
        if pop_mode == 1 || pop_mode == 2 {
            let pop_w = if pop_mode == 1 { 132.0 } else { 68.0 };
            let pop_pos = egui::pos2(
                if pop_mode == 1 { mini_rect.left() + 6.0 } else { mini_rect.left() + 82.0 },
                (mini_rect.top() + 30.0).min((screen.bottom() - 200.0).max(screen.top() + 4.0)),
            );
            let pop_enter = ui_kit::anim_enter(ctx, size_pop_id.with(pop_mode));
            let pr = egui::Area::new(size_pop_id)
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(pop_pos.x, pop_pos.y + (1.0 - pop_enter) * 3.0))
                .show(ctx, |ui| {
                    ui_kit::popup_frame(ui.style())
                        .shadow(ui_kit::popup_shadow(pal))
                        .inner_margin(egui::Margin::same(4))
                        .show(ui, |ui| {
                            ui.set_width(pop_w);
                            ui.scope(|ui| {
                                let base_widgets = ui.visuals().widgets.clone();
                                ui_kit::style_list_scrollbar(ui);
                                egui::ScrollArea::vertical()
                                    .id_salt("wps_mini_toolbar_choices_scroll")
                                    .max_height(180.0)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        ui.visuals_mut().widgets = base_widgets;
                                        if pop_mode == 1 {
                                            for name in sheetcore::style::FONT_CHOICES {
                                                let lbl = if name.is_empty() {
                                                    tr("默认（思源黑体）", "Default (Source Han)")
                                                } else {
                                                    *name
                                                };
                                                if ui_kit::popup_item(ui, lbl, true, pop_w - 8.0).clicked() {
                                                    set_font = Some((*name).to_string());
                                                    pop_mode = 0;
                                                }
                                            }
                                        } else {
                                            for sz in MINI_SIZES {
                                                let lbl = format!("{}", sz as i32);
                                                if ui_kit::popup_item(ui, &lbl, true, pop_w - 8.0).clicked() {
                                                    set_size = Some(sz);
                                                    pop_mode = 0;
                                                }
                                            }
                                        }
                                    });
                            });
                        });
                });
            self.interaction.ctx_rects.push(pr.response.rect);
        } else if pop_mode == 3 || pop_mode == 4 {
            let for_font = pop_mode == 4;
            let pop_w = 228.0_f32;
            let est_h = 264.0_f32;
            let anchor_x = if for_font { mini_rect.left() + 42.0 } else { mini_rect.left() + 6.0 };
            let below_y = mini_rect.bottom() + 4.0;
            let pop_x = anchor_x.clamp(screen.left() + 6.0, (screen.right() - pop_w - 6.0).max(screen.left() + 6.0));
            let pop_y = if below_y + est_h <= screen.bottom() - 6.0 {
                below_y
            } else {
                (mini_rect.top() - est_h - 4.0).max(screen.top() + 6.0)
            };
            let cur_rgb = if for_font { Some(cur.color) } else { cur.fill };
            let recent = self.clipboard.recent_colors.clone();
            let mut clear_clicked = false;
            let mut picked_rgb: Option<[u8; 3]> = None;
            let mut hovered_color: Option<wps_chrome::ColorPaletteHover> = None;
            let pop_enter = ui_kit::anim_enter(ctx, size_pop_id.with(pop_mode));
            let pr = egui::Area::new(size_pop_id)
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(pop_x, pop_y + (1.0 - pop_enter) * 3.0))
                .show(ctx, |ui| {
                    ui_kit::popup_frame(ui.style())
                        .shadow(ui_kit::popup_shadow(pal))
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            ui.set_width(pop_w - 20.0);
                            let mut on_hover = |ev: wps_chrome::ColorPaletteHover| {
                                hovered_color = Some(ev);
                            };
                            wps_chrome::paint_wps_color_palette_with_hover(
                                ui,
                                cur_rgb,
                                &recent,
                                Some(if for_font {
                                    tr("自动颜色", "Automatic")
                                } else {
                                    tr("无填充颜色", "No Fill")
                                }),
                                &mut clear_clicked,
                                &mut picked_rgb,
                                Some(&mut on_hover),
                            );
                        });
                });
            self.interaction.ctx_rects.push(pr.response.rect);
            if clear_clicked {
                crate::wps_menus::clear_live_style_preview(ctx);
                if for_font {
                    picked_font = Some([0, 0, 0]);
                } else {
                    picked_fill = Some(None);
                }
                pop_mode = 0;
            } else if let Some(rgb) = picked_rgb {
                crate::wps_menus::clear_live_style_preview(ctx);
                if for_font {
                    picked_font = Some(rgb);
                } else {
                    picked_fill = Some(Some(rgb));
                }
                pop_mode = 0;
            } else {
                wps_chrome::sync_color_palette_live_preview(ctx, for_font, hovered_color);
            }
        } else if matches!(prev_pop_mode, 3 | 4) {
            crate::wps_menus::clear_live_style_preview(ctx);
        }

        ctx.data_mut(|d| d.insert_temp(font_pop_id, (session, pop_mode)));

        if let Some(a) = act {
            self.ribbon_action(&a, ctx);
        }
        if let Some(f) = set_font {
            let gen_before = self.doc_gen;
            let repeat_font = f.clone();
            self.apply_style(move |s| s.font = f.clone());
            if self.doc_gen != gen_before {
                self.set_repeat_action(crate::RepeatAction::FontName(repeat_font));
            }
        }
        if let Some(sz) = set_size {
            let gen_before = self.doc_gen;
            self.apply_style(move |s| s.size = sz);
            if self.doc_gen != gen_before {
                self.set_repeat_action(crate::RepeatAction::FontSize(sz));
            }
        }
        if apply_fill_direct {
            self.apply_fill_color(Some(self.clipboard.last_fill_color));
        }
        if apply_font_direct {
            self.apply_font_color(self.clipboard.last_font_color);
        }
        if let Some(fill_opt) = picked_fill {
            self.apply_fill_color(fill_opt);
        }
        if let Some(font_rgb) = picked_font {
            self.apply_font_color(font_rgb);
        }
    }

    /// 浮动「自动填充选项」切换器
    pub(crate) fn draw_fill_options_badge(&mut self, ctx: &egui::Context, anchor: egui::Pos2) {
        if self.editor.last_fill.as_ref().is_some_and(|last| {
            last.sheet_idx == self.sheet_idx && last.stamp != self.drag_flash_stamp()
        }) {
            self.editor.last_fill = None;
            return;
        }
        let Some((cur_mode, is_open, can_flash)) = self
            .editor.last_fill
            .as_ref()
            .filter(|lf| lf.sheet_idx == self.sheet_idx)
            .map(|lf| (lf.mode, lf.popup_open, lf.flash_guard.is_some()))
        else {
            return;
        };
        let screen = ctx.screen_rect();
        let btn_pos = egui::pos2(
            (anchor.x + 4.0).clamp(screen.left() + 6.0, (screen.right() - 82.0).max(6.0)),
            (anchor.y + 4.0).clamp(screen.top() + 40.0, (screen.bottom() - 62.0).max(40.0)),
        );
        let mut toggle_pop = false;
        let mut pick_mode: Option<FillMode> = None;
        let mut dismiss = false;
        let pal = crate::theme::palette();

        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let badge_w = if en { 84.0 } else { 72.0 };
        let badge_area = egui::Area::new(egui::Id::new("wps_fill_badge"))
            .order(egui::Order::Foreground)
            .fixed_pos(btn_pos)
            .show(ctx, |ui| {
                let (r, resp) = ui.allocate_exact_size(Vec2::new(badge_w, 22.0), Sense::click());
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let hov = ui_kit::anim_hover(ui.ctx(), resp.id.with("fill_badge_hov"), resp.hovered() || is_open);
                ui.painter().rect(
                    r,
                    5.0,
                    ui_kit::lerp_color(pal.page_bg, pal.card_bg, hov),
                    Stroke::new(1.0_f32, if is_open { pal.accent } else { ui_kit::lerp_color(pal.card_border, pal.text_muted, hov) }),
                    egui::StrokeKind::Inside,
                );
                ui.painter().text(
                    egui::pos2(r.left() + 8.0, r.center().y),
                    Align2::LEFT_CENTER,
                    tr("填充选项", "Auto Fill"),
                    FontId::proportional(11.0),
                    pal.text,
                );
                if is_open {
                    ui_kit::caret_up(ui, egui::pos2(r.right() - 9.0, r.center().y), pal.accent);
                } else {
                    ui_kit::caret(ui, egui::pos2(r.right() - 9.0, r.center().y), pal.text_weak);
                }
                if resp
                    .on_hover_text(tr(
                        "切换填充方式",
                        "Auto Fill Options",
                    ))
                    .clicked()
                {
                    toggle_pop = true;
                }
            });
        let badge_rect = badge_area.response.rect;
        let fpop_id = egui::Id::new("wps_fill_badge_pop");
        let pass_id = fpop_id.with("pass");

        if is_open {
            let pop_w = if en { 188.0f32 } else { 166.0f32 };
            let est_h = ctx
                .data(|d| d.get_temp::<f32>(fpop_id.with("h")))
                .unwrap_or(292.0)
                .max(if can_flash { 316.0 } else { 280.0 });
            let below_space = (screen.bottom() - (btn_pos.y + 24.0) - 6.0).max(0.0);
            let above_space = (btn_pos.y - screen.top() - 6.0).max(0.0);
            let flip_up = below_space < est_h && above_space > below_space;
            let pop_x = btn_pos.x.clamp(screen.left() + 6.0, (screen.right() - pop_w - 6.0).max(screen.left() + 6.0));
            let pop_y = if flip_up {
                (btn_pos.y - est_h - 4.0).max(screen.top() + 6.0)
            } else {
                (btn_pos.y + 24.0).min((screen.bottom() - est_h - 6.0).max(screen.top() + 6.0))
            };
            let fpop_enter = ui_kit::anim_enter(ctx, fpop_id);
            let pop_area = egui::Area::new(fpop_id)
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(pop_x, pop_y + (1.0 - fpop_enter) * 3.0))
                .show(ctx, |ui| {
                    ui_kit::popup_frame(ui.style())
                        .inner_margin(egui::Margin::same(6))
                        .show(ui, |ui| {
                            let inner_w = pop_w - 12.0;
                            ui.set_width(inner_w);
                            ui.spacing_mut().item_spacing.y = 2.0;
                            for (zh, en_lbl, mode) in [
                                ("自动填充（默认）", "Auto Fill (Default)", FillMode::Smart),
                                ("智能填充 (Ctrl+E)", "Flash Fill (Ctrl+E)", FillMode::FlashFill),
                                ("复制单元格", "Copy Cells", FillMode::CopyCells),
                                ("填充序列", "Fill Series", FillMode::FillSeries),
                                ("仅填充格式", "Fill Formatting Only", FillMode::FormatsOnly),
                                ("不带格式填充", "Fill Without Formatting", FillMode::ValuesOnly),
                                ("按工作日填充", "Fill Weekdays", FillMode::Weekdays),
                                ("按月填充", "Fill Months", FillMode::Months),
                                ("按年填充", "Fill Years", FillMode::Years),
                                ("线性趋势", "Linear Trend", FillMode::LinearTrend),
                                ("增长趋势", "Growth Trend", FillMode::GrowthTrend),
                            ] {
                                if mode == FillMode::FlashFill && !can_flash {
                                    continue;
                                }
                                if ui_kit::combo_option_row(ui, tr(zh, en_lbl), cur_mode == mode, inner_w - 2.0).clicked() {
                                    pick_mode = Some(mode);
                                }
                            }
                        });
                });
            ctx.data_mut(|d| d.insert_temp(fpop_id.with("h"), pop_area.response.rect.height().max(280.0)));
            if ui_kit::should_dismiss_popup(ctx, pass_id, &[badge_rect, pop_area.response.rect]) {
                dismiss = true;
            }
        } else {
            ui_kit::clear_popup_dismiss_pass(ctx, pass_id);
        }

        if let Some(m) = pick_mode {
            self.reapply_last_fill(m);
            ui_kit::clear_popup_dismiss_pass(ctx, pass_id);
        } else if toggle_pop {
            if let Some(lf) = self.editor.last_fill.as_mut() {
                lf.popup_open = !lf.popup_open;
            }
            ui_kit::clear_popup_dismiss_pass(ctx, pass_id);
        } else if dismiss {
            if let Some(lf) = self.editor.last_fill.as_mut() {
                lf.popup_open = false;
            }
            ui_kit::clear_popup_dismiss_pass(ctx, pass_id);
        }
    }

    /// 浮动「粘贴选项」即时切换器
    pub(crate) fn draw_paste_options_badge(
        &mut self,
        ctx: &egui::Context,
        anchor: egui::Pos2,
        bounds: Rect,
    ) -> [Option<Rect>; 2] {
        let sh = self.wb.sheet(self.sheet_idx);
        let Some((cur_mode, is_open, has_dv)) = self
            .editor.last_paste
            .as_ref()
            .filter(|lp| lp.is_current(self))
            .map(|lp| (lp.mode, lp.popup_open, lp.can_paste_validation_only(sh)))
        else {
            self.dismiss_last_paste();
            return [None, None];
        };
        let screen = ctx.screen_rect();
        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let badge_w = if en { 96.0 } else { 72.0 };
        let badge_h = 22.0;
        let min_x = bounds.left() + 4.0;
        let max_x = (bounds.right() - badge_w - 4.0).max(min_x);
        let min_y = bounds.top() + 4.0;
        let max_y = (bounds.bottom() - badge_h - 4.0).max(min_y);
        let btn_pos = egui::pos2(
            (anchor.x + 4.0).clamp(min_x, max_x),
            (anchor.y + 4.0).clamp(min_y, max_y),
        );
        let mut toggle_pop = false;
        let mut pick_mode: Option<u8> = None;
        let mut dismiss = false;
        let pal = crate::theme::palette();

        let badge_area = egui::Area::new(egui::Id::new("wps_paste_badge"))
            .order(egui::Order::Foreground)
            .fixed_pos(btn_pos)
            .show(ctx, |ui| {
                let (r, resp) = ui.allocate_exact_size(Vec2::new(badge_w, badge_h), Sense::click());
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let hov = ui_kit::anim_hover(ui.ctx(), resp.id.with("paste_badge_hov"), resp.hovered() || is_open);
                ui.painter().rect(
                    r,
                    5.0,
                    ui_kit::lerp_color(pal.page_bg, pal.card_bg, hov),
                    Stroke::new(1.0_f32, if is_open { pal.accent } else { ui_kit::lerp_color(pal.card_border, pal.text_muted, hov) }),
                    egui::StrokeKind::Inside,
                );
                ui.painter().text(
                    egui::pos2(r.left() + 8.0, r.center().y),
                    Align2::LEFT_CENTER,
                    tr("粘贴选项", "Paste Options"),
                    FontId::proportional(11.0),
                    pal.text,
                );
                if is_open {
                    ui_kit::caret_up(ui, egui::pos2(r.right() - 9.0, r.center().y), pal.accent);
                } else {
                    ui_kit::caret(ui, egui::pos2(r.right() - 9.0, r.center().y), pal.text_weak);
                }
                if resp
                    .on_hover_text(tr(
                        "切换粘贴方式（保留格式 / 值 / 数字格式 / 公式 / 格式 / 无边框 / 转置 / 仅数据验证）",
                        "Switch Paste Options (Keep Source / Values / Formulas / Formatting / Transpose)",
                    ))
                    .clicked()
                {
                    toggle_pop = true;
                }
            });
        let badge_rect = badge_area.response.rect;
        let mut pop_rect = None;
        let ppop_id = egui::Id::new("wps_paste_badge_pop");
        let pass_id = ppop_id.with("pass");

        if is_open {
            let pop_w = if en { 206.0f32 } else { 172.0f32 };
            let est_h = ctx
                .data(|d| d.get_temp::<f32>(ppop_id.with("h")))
                .unwrap_or(280.0)
                .max(240.0);
            let below_space = (screen.bottom() - (btn_pos.y + 24.0) - 6.0).max(0.0);
            let above_space = (btn_pos.y - screen.top() - 6.0).max(0.0);
            let flip_up = below_space < est_h && above_space > below_space;
            let pop_x = btn_pos.x.clamp(screen.left() + 6.0, (screen.right() - pop_w - 6.0).max(screen.left() + 6.0));
            let pop_y = if flip_up {
                (btn_pos.y - est_h - 4.0).max(screen.top() + 6.0)
            } else {
                (btn_pos.y + 24.0).min((screen.bottom() - est_h - 6.0).max(screen.top() + 6.0))
            };
            let ppop_enter = ui_kit::anim_enter(ctx, ppop_id);
            let pop_area = egui::Area::new(ppop_id)
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(pop_x, pop_y + (1.0 - ppop_enter) * 3.0))
                .show(ctx, |ui| {
                    ui_kit::popup_frame(ui.style())
                        .inner_margin(egui::Margin::same(6))
                        .show(ui, |ui| {
                            let inner_w = pop_w - 12.0;
                            ui.set_width(inner_w);
                            ui.spacing_mut().item_spacing.y = 2.0;
                            let mut items: Vec<(&str, u8)> = vec![
                                (tr("保留源格式", "Keep Source Formatting"), 0u8),
                                (tr("仅粘贴数值 (123)", "Values Only (123)"), 1),
                                (tr("值和数字格式", "Values & Number Formatting"), 5),
                                (tr("值和源格式", "Values & Source Formatting"), 6),
                                (tr("仅粘贴公式 (fx)", "Formulas Only (fx)"), 2),
                                (tr("仅粘贴格式", "Formatting Only"), 3),
                                (tr("无边框粘贴", "No Borders"), 7),
                                (tr("转置 (行列互换)", "Transpose"), 4),
                            ];
                            if cur_mode == 8 {
                                items.push((tr("保留源列宽", "Keep Source Column Widths"), 8));
                            }
                            if has_dv {
                                items.push((tr("仅数据验证", "Validation Only"), 9));
                            }
                            for (lbl, mode) in items {
                                if ui_kit::combo_option_row(ui, lbl, cur_mode == mode, inner_w - 2.0).clicked() {
                                    pick_mode = Some(mode);
                                }
                            }
                        });
                });
            pop_rect = Some(pop_area.response.rect);
            ctx.data_mut(|d| d.insert_temp(ppop_id.with("h"), pop_area.response.rect.height().max(240.0)));
            if ui_kit::should_dismiss_popup(ctx, pass_id, &[badge_rect, pop_area.response.rect]) {
                dismiss = true;
            }
        } else {
            ui_kit::clear_popup_dismiss_pass(ctx, pass_id);
        }

        if let Some(m) = pick_mode {
            self.reapply_last_paste(m);
            ui_kit::clear_popup_dismiss_pass(ctx, pass_id);
            ctx.request_repaint();
        } else if toggle_pop {
            if let Some(lp) = self.editor.last_paste.as_mut() {
                lp.popup_open = !lp.popup_open;
            }
            ui_kit::clear_popup_dismiss_pass(ctx, pass_id);
            ctx.request_repaint();
        } else if dismiss {
            if let Some(lp) = self.editor.last_paste.as_mut() {
                lp.popup_open = false;
            }
            ui_kit::clear_popup_dismiss_pass(ctx, pass_id);
            ctx.request_repaint();
        }
        [Some(badge_rect), pop_rect]
    }

    /// 对标并超越 WPS 的 660px「设置单元格格式」(`Ctrl+1`)
    pub(crate) fn draw_format_dialog_wps(&mut self, ctx: &egui::Context) {
        if !self.dialogs.format.fmt_dlg {
            return;
        }
        let mut open = self.dialogs.format.fmt_dlg;
        let mut apply = false;
        let mut cancel = false;
        let pal = crate::theme::palette();
        let mixed = self.dialogs.format.fmt_mixed.clone();
        let orig = &self.dialogs.format.fmt_orig;
        let state = &self.dialogs.format.fmt_state;
        let touched = &self.dialogs.format.fmt_touched;
        let font_mixed = mixed.font && !touched.font && state.font == orig.font;
        let size_mixed = mixed.size && !touched.size && (state.size - orig.size).abs() <= f32::EPSILON;
        let color_mixed = mixed.color && !touched.color && state.color == orig.color;
        let fill_mixed = mixed.fill && !touched.fill && state.fill == orig.fill;
        let pat_style_mixed = mixed.pattern_style
            && !touched.pattern_style
            && state.pattern_style == orig.pattern_style;
        let pat_color_mixed = mixed.pattern_color
            && !touched.pattern_color
            && state.pattern_color == orig.pattern_color;
        let halign_mixed = mixed.halign && !touched.halign && state.halign == orig.halign;
        let valign_mixed = mixed.valign && !touched.valign && state.valign == orig.valign;
        let wrap_mixed = mixed.wrap && !touched.wrap && state.wrap == orig.wrap;
        let shrink_mixed = mixed.shrink_to_fit && !touched.shrink_to_fit && state.shrink_to_fit == orig.shrink_to_fit;
        let format_mixed = mixed.format && !touched.format && state.format == orig.format;
        let locked_mixed = mixed.locked && !touched.locked && state.locked == orig.locked;
        let hidden_mixed = mixed.hidden && !touched.hidden && state.hidden == orig.hidden;
        let vert_align_mixed = mixed.vert_align
            && !touched.vert_align
            && state.vert_align == orig.vert_align;

        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let date_sys = self.wb.date_system;
        // 仅数字页签的日期/时间/分数/特殊子分类需要数值预览，跳过常态每帧单元格值克隆。
        let active_val = if self.dialogs.format.fmt_tab == 0
            && matches!(self.dialogs.format.fmt_num_cat, 4 | 5 | 7 | 10)
        {
            self.wb
                .sheet(self.sheet_idx)
                .get_view(self.sel.0, self.sel.1)
                .and_then(|cv| match cv.value().as_ref() {
                    sheetcore::model::Value::Number(n) => Some(sheetcore::model::Value::Number(*n)),
                    _ => None,
                })
                .unwrap_or(sheetcore::model::Value::Empty)
        } else {
            sheetcore::model::Value::Empty
        };
        let sheet_protected = self.wb.sheet(self.sheet_idx).protection.as_ref().is_some_and(|p| p.sheet);
        let rich_edit_mode = self.dialogs.format.rich_edit_mode;
        if rich_edit_mode {
            self.dialogs.format.fmt_tab = 2;
        }
        let win_title = if rich_edit_mode {
            tr("设置单元格格式（所选文字字体）", "Format Cells (Selected Text Font)")
        } else {
            tr("设置单元格格式", "Format Cells")
        };

        ui_kit::window(ctx, win_title, 660.0)
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, -12.0])
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 8.0);
                if rich_edit_mode {
                    let mut font_only_tab = 0u8;
                    ui_kit::dialog_tabs(ui, &mut font_only_tab, &[tr("字体", "Font")]);
                } else {
                    let fmt_tabs = [
                        tr("数字", "Number"),
                        tr("对齐", "Alignment"),
                        tr("字体", "Font"),
                        tr("边框", "Border"),
                        tr("填充 / 图案", "Fill / Pattern"),
                        tr("保护", "Protection"),
                    ];
                    ui_kit::dialog_tabs(ui, &mut self.dialogs.format.fmt_tab, &fmt_tabs);
                }

                let tab = self.dialogs.format.fmt_tab;
                let category = if tab == 0 { self.dialogs.format.fmt_num_cat } else { 0 };
                format_page(ui, tab, category, |ui| {
                    match self.dialogs.format.fmt_tab {
                    0 => {
                        // WPS / Fluent 增强版两栏数字格式页
                        use sheetcore::number_format_catalog as catlog;
                        ui.horizontal_top(|ui| {
                            // 左栏：12 个分类导航列表
                            let left_bottom = ui
                                .vertical(|ui| {
                                    ui.set_width(130.0);
                                    ui.label(
                                        egui::RichText::new(tr("分类", "Category"))
                                            .font(ui_kit::medium_in(ui.ctx(), ui_kit::T_SMALL))
                                            .color(pal.text_weak),
                                    );
                                    ui.add_space(3.0);
                                    fmt_list_frame(pal).show(ui, |ui| {
                                        ui.set_width(122.0);
                                        ui.spacing_mut().item_spacing.y = 1.5;
                                        let cats = [
                                            tr("常规", "General"),
                                            tr("数值", "Number"),
                                            tr("货币", "Currency"),
                                            tr("会计专用", "Accounting"),
                                            tr("日期", "Date"),
                                            tr("时间", "Time"),
                                            tr("百分比", "Percentage"),
                                            tr("分数", "Fraction"),
                                            tr("科学记数", "Scientific"),
                                            tr("文本", "Text"),
                                            tr("特殊", "Special"),
                                            tr("自定义", "Custom"),
                                        ];
                                        for (idx, name) in cats.iter().enumerate() {
                                            let sel = !format_mixed && self.dialogs.format.fmt_num_cat == idx as u8;
                                            if fmt_nav_row(ui, 122.0, 24.0, sel, name).clicked() {
                                                self.dialogs.format.fmt_num_cat = idx as u8;
                                                let next_fmt = category_code_sample(
                                                    self.dialogs.format.fmt_num_cat,
                                                    self.dialogs.format.fmt_num_dec,
                                                    self.dialogs.format.fmt_num_sep,
                                                    self.dialogs.format.fmt_num_neg,
                                                    self.dialogs.format.fmt_num_zero,
                                                    self.dialogs.format.fmt_num_pct_style,
                                                    self.dialogs.format.fmt_num_sci_eng,
                                                    self.dialogs.format.fmt_num_special_group,
                                                    self.dialogs.format.fmt_num_sym,
                                                    self.dialogs.format.fmt_num_cur_mode,
                                                    &self.dialogs.format.fmt_state.format,
                                                );
                                                self.dialogs.format.fmt_state.format = next_fmt;
                                                self.dialogs.format.fmt_touched.format = true;
                                            }
                                        }
                                    });
                                })
                                .response
                                .rect
                                .bottom();

                            // 右栏：实时着色示例卡片 + 动态参数选项
                            ui.vertical(|ui| {
                                ui.set_width(ui.available_width());
                                ui.spacing_mut().item_spacing.y = 6.0;
                                let (preview_txt, preview_rgb, used_fallback) = if format_mixed {
                                    (
                                        tr("（选区包含混合数字格式）", "(Selection contains mixed number formats)").to_string(),
                                        None,
                                        false,
                                    )
                                } else {
                                    crate::cell_edit_ops::format_dialog_sample_with_color(
                                        &self.wb,
                                        self.sheet_idx,
                                        self.sel,
                                        self.dialogs.format.fmt_num_cat,
                                        self.dialogs.format.fmt_num_special_group,
                                        &self.dialogs.format.fmt_state.format,
                                    )
                                };
                                let preview_ink = resolve_preview_color(preview_rgb, pal);
                                let mut jump_custom = false;
                                fmt_card_frame(pal)
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(tr("示例", "Sample"))
                                                    .font(ui_kit::medium_in(ui.ctx(), ui_kit::T_SMALL))
                                                    .color(pal.text_weak),
                                            );
                                            if used_fallback {
                                                ui.label(
                                                    egui::RichText::new(tr("（模拟值）", "(Preview value)"))
                                                        .size(ui_kit::T_SMALL)
                                                        .color(pal.text_muted),
                                                );
                                            }
                                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                                if self.dialogs.format.fmt_num_cat != 11
                                                    && ui_kit::dialog_chip_chevron(
                                                        ui,
                                                        false,
                                                        tr("自定义微调", "Edit Code"),
                                                        22.0,
                                                        tr(
                                                            "跳转到「自定义」编辑格式代码",
                                                            "Jump to Custom with this format code",
                                                        ),
                                                    )
                                                    .clicked()
                                                {
                                                    jump_custom = true;
                                                }
                                                let code_badge = if self.dialogs.format.fmt_state.format.is_empty() {
                                                    "General"
                                                } else {
                                                    self.dialogs.format.fmt_state.format.as_str()
                                                };
                                                // 格式代码只读展示：去掉按钮壳，用「格式代码」标签 + 等宽小字避免误判为按钮
                                                ui.allocate_ui_with_layout(
                                                    Vec2::new(190.0, 22.0),
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        ui.spacing_mut().item_spacing.x = 4.0;
                                                        ui.add(
                                                            egui::Label::new(
                                                                egui::RichText::new(code_badge)
                                                                    .monospace()
                                                                    .size(ui_kit::T_SMALL)
                                                                    .color(pal.text_weak),
                                                            )
                                                            .truncate(),
                                                        )
                                                        .on_hover_text(code_badge);
                                                        ui.label(
                                                            egui::RichText::new(tr("格式代码", "Code"))
                                                                .size(ui_kit::T_SMALL)
                                                                .color(pal.text_muted),
                                                        );
                                                    },
                                                );
                                            });
                                        });
                                        ui.add_space(4.0);
                                        egui::Frame::NONE
                                            .fill(pal.card_bg)
                                            .stroke(Stroke::new(1.0_f32, pal.card_border))
                                            .corner_radius(4.0)
                                            .inner_margin(egui::Margin::symmetric(10, 6))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                let disp = if preview_txt.is_empty() { " " } else { preview_txt.as_str() };
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(disp)
                                                            .size(15.0)
                                                            .color(preview_ink),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_text(&preview_txt);
                                            });
                                    });
                                if jump_custom {
                                    self.dialogs.format.fmt_num_cat = 11;
                                }

                                let mut regen = false;
                                match self.dialogs.format.fmt_num_cat {
                                    0 | 9 => {
                                        let is_text = self.dialogs.format.fmt_num_cat == 9;
                                        let target_inner_h = (left_bottom - ui.cursor().top() - 20.0).max(120.0);
                                        let info_resp = fmt_card_frame(pal)
                                            .inner_margin(egui::Margin { left: 16, right: 12, top: 10, bottom: 10 })
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.set_min_height(target_inner_h);
                                                fmt_section_title(ui, tr("格式说明", "Format Details"));
                                                ui.add_space(4.0);
                                                let lead = if is_text {
                                                    tr(
                                                        "将数字与长编码作为纯文本存储和显示。",
                                                        "Stores and displays numbers and long codes as plain text.",
                                                    )
                                                } else {
                                                    tr(
                                                        "不包含特定数字格式，按输入内容自动显示。",
                                                        "Displays values as entered without a specific number format.",
                                                    )
                                                };
                                                ui.label(
                                                    egui::RichText::new(lead)
                                                        .size(ui_kit::T_BODY)
                                                        .color(pal.text),
                                                );
                                                ui.add_space(6.0);
                                                let tips = if is_text {
                                                    [
                                                        tr(
                                                            "• 完整保留前导零（如工号 00128、科目代码 0102）。",
                                                            "• Preserves leading zeros (e.g., employee IDs 00128, account codes 0102).",
                                                        ),
                                                        tr(
                                                            "• 完整保留超 15 位长数字精度（如银行卡号、身份证号、税号与单据号）。",
                                                            "• Preserves full precision beyond 15 digits (bank accounts, IDs, invoice numbers).",
                                                        ),
                                                    ]
                                                } else {
                                                    [
                                                        tr(
                                                            "• 数值与日期默认靠右对齐，纯文本默认靠左对齐。",
                                                            "• Numbers and dates align right by default; text aligns left.",
                                                        ),
                                                        tr(
                                                            "• 超过 11 位有效数字或列宽不足时，自动四舍五入或改用科学记数显示。",
                                                            "• Rounds or switches to scientific notation when exceeding 11 significant digits or column width.",
                                                        ),
                                                    ]
                                                };
                                                for tip in tips {
                                                    ui.label(
                                                        egui::RichText::new(tip)
                                                            .size(ui_kit::T_SMALL)
                                                            .color(pal.text_weak),
                                                    );
                                                }
                                            })
                                            .response;
                                        let card_r = info_resp.rect;
                                        let stripe = Rect::from_min_max(
                                            egui::pos2(card_r.left() + 4.0, card_r.top() + 9.0),
                                            egui::pos2(card_r.left() + 7.0, card_r.bottom() - 9.0),
                                        );
                                        ui.painter().rect_filled(stripe, 1.5, pal.accent);
                                    }
                                    1 | 2 | 3 | 6 | 8 => {
                                        fmt_card_frame(pal)
                                            .inner_margin(egui::Margin::symmetric(12, 8))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.spacing_mut().item_spacing.y = 6.0;
                                                ui.horizontal_wrapped(|ui| {
                                                    crate::dlg_cell_label(ui, tr("小数位数", "Decimal places"));
                                                    let mut dec = self.dialogs.format.fmt_num_dec as f64;
                                                    if ui_kit::spin(ui, &mut dec, 0.0, 15.0, 1.0, 62.0) {
                                                        self.dialogs.format.fmt_num_dec = dec as u8;
                                                        regen = true;
                                                    }
                                                    if (self.dialogs.format.fmt_num_cat == 1
                                                        || self.dialogs.format.fmt_num_cat == 6)
                                                        && ui
                                                            .checkbox(
                                                                &mut self.dialogs.format.fmt_num_sep,
                                                                tr("使用千分位分隔符 (,)", "Use 1000 Separator (,)"),
                                                            )
                                                            .changed()
                                                    {
                                                        regen = true;
                                                    }
                                                    if self.dialogs.format.fmt_num_cat == 2 || self.dialogs.format.fmt_num_cat == 3 {
                                                        let spec = sheetcore::currency::get(self.dialogs.format.fmt_num_sym);
                                                        if !spec.is_none() && spec.default_decimals != self.dialogs.format.fmt_num_dec {
                                                            let btn_txt = if en {
                                                                format!("Standard ({})", spec.default_decimals)
                                                            } else {
                                                                format!("设为标准 {} 位", spec.default_decimals)
                                                            };
                                                            let tip_txt = if en {
                                                                format!(
                                                                    "ISO 4217 standard for {} ({}) is {} decimal(s)",
                                                                    spec.en_name, spec.code, spec.default_decimals
                                                                )
                                                            } else {
                                                                format!(
                                                                    "{} ({}) 的 ISO 4217 标准小数位为 {} 位",
                                                                    spec.zh_name, spec.code, spec.default_decimals
                                                                )
                                                            };
                                                            if fmt_chip(ui, false, &btn_txt, false, 23.0, &tip_txt).clicked() {
                                                                self.dialogs.format.fmt_num_dec = spec.default_decimals;
                                                                regen = true;
                                                            }
                                                        }
                                                    }
                                                });
                                                if self.dialogs.format.fmt_num_cat == 1 {
                                                    ui.horizontal(|ui| {
                                                        crate::dlg_cell_label(ui, tr("零值显示", "Zero display"));
                                                        if let Some(zm) = fmt_segmented_pills(
                                                            ui,
                                                            Some(self.dialogs.format.fmt_num_zero),
                                                            &[
                                                                (0u8, tr("默认 (0)", "Default (0)")),
                                                                (1, tr("横线 (-)", "Dash (-)")),
                                                                (2, tr("隐藏零值", "Hide Zero")),
                                                            ],
                                                        ) {
                                                            self.dialogs.format.fmt_num_zero = zm;
                                                            regen = true;
                                                        }
                                                    });
                                                }
                                                if self.dialogs.format.fmt_num_cat == 8 {
                                                    ui.horizontal(|ui| {
                                                        crate::dlg_cell_label(ui, tr("表示方式", "Notation"));
                                                        if let Some(eng) = fmt_segmented_pills(
                                                            ui,
                                                            Some(self.dialogs.format.fmt_num_sci_eng),
                                                            &[
                                                                (false, tr("标准科学记数 (1.23E+05)", "Scientific (1.23E+05)")),
                                                                (true, tr("工程计数法 (123.46E+03)", "Engineering (123.46E+03)")),
                                                            ],
                                                        ) {
                                                            self.dialogs.format.fmt_num_sci_eng = eng;
                                                            regen = true;
                                                        }
                                                    });
                                                }
                                                if self.dialogs.format.fmt_num_cat == 2 || self.dialogs.format.fmt_num_cat == 3 {
                                                    ui.horizontal(|ui| {
                                                        crate::dlg_cell_label(ui, tr("货币符号", "Symbol"));
                                                        let picker_w = (ui.available_width() - 2.0).clamp(200.0, 360.0);
                                                        if draw_currency_picker(
                                                            ui,
                                                            "fmt_dlg_currency_picker",
                                                            &mut self.dialogs.format.fmt_num_sym,
                                                            self.dialogs.format.fmt_num_cur_mode,
                                                            &mut self.dialogs.format.fmt_num_sym_search,
                                                            picker_w,
                                                        ) {
                                                            regen = true;
                                                        }
                                                    });
                                                    let spec = sheetcore::currency::get(self.dialogs.format.fmt_num_sym);
                                                    if !spec.is_none() {
                                                        ui.horizontal(|ui| {
                                                            crate::dlg_cell_label(ui, tr("显示形式", "Display"));
                                                            let sym_lbl = if en {
                                                                format!("Symbol ({})", spec.symbol)
                                                            } else {
                                                                format!("符号 ({})", spec.symbol)
                                                            };
                                                            let iso_lbl = if en {
                                                                format!("ISO Code ({})", spec.code)
                                                            } else {
                                                                format!("ISO 代码 ({})", spec.code)
                                                            };
                                                            if let Some(mode) = fmt_segmented_pills(
                                                                ui,
                                                                Some(self.dialogs.format.fmt_num_cur_mode),
                                                                &[
                                                                    (sheetcore::currency::CurrencyDisplayMode::Symbol, sym_lbl.as_str()),
                                                                    (sheetcore::currency::CurrencyDisplayMode::IsoCode, iso_lbl.as_str()),
                                                                ],
                                                            ) {
                                                                self.dialogs.format.fmt_num_cur_mode = mode;
                                                                regen = true;
                                                            }
                                                        });
                                                    }
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                                        ui.label(
                                                            egui::RichText::new(tr("常用：", "Quick:"))
                                                                .size(ui_kit::T_SMALL)
                                                                .color(pal.text_weak),
                                                        );
                                                        for &(code, zh_chip, en_chip) in &[
                                                            ("CNY", "¥ 人民币", "¥ CNY"),
                                                            ("USD", "$ 美元", "$ USD"),
                                                            ("EUR", "€ 欧元", "€ EUR"),
                                                            ("GBP", "£ 英镑", "£ GBP"),
                                                            ("HKD", "HK$ 港币", "HK$ HKD"),
                                                            ("JPY", "¥ 日元", "¥ JPY"),
                                                            ("TWD", "NT$ 台币", "NT$ TWD"),
                                                            ("KRW", "₩ 韩元", "₩ KRW"),
                                                            ("SGD", "S$ 新元", "S$ SGD"),
                                                            ("CHF", "CHF", "CHF"),
                                                        ] {
                                                            if let Some(cidx) = sheetcore::currency::find_by_code(code) {
                                                                let active = self.dialogs.format.fmt_num_sym == cidx;
                                                                if fmt_chip(ui, active, tr(zh_chip, en_chip), false, 22.0, "").clicked() {
                                                                    self.dialogs.format.fmt_num_sym = cidx;
                                                                    regen = true;
                                                                }
                                                            }
                                                        }
                                                    });
                                                }
                                            });
                                        if self.dialogs.format.fmt_num_cat == 6 {
                                            fmt_section_title(ui, tr("符号与涨跌样式", "Sign & Color Style"));
                                            let pos_v = sheetcore::model::Value::Number(0.1234);
                                            let neg_v = sheetcore::model::Value::Number(-0.1234);
                                            fmt_list_frame(pal).show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.spacing_mut().item_spacing.y = 1.5;
                                                for (st_id, zh, en_l) in [
                                                    (0u8, "常规百分比", "Standard"),
                                                    (1, "显式正负号 (+ / -)", "Explicit Sign (+/-)"),
                                                    (2, "红涨绿跌（A 股习惯）", "Red+ / Green-"),
                                                    (3, "绿涨红跌（国际习惯）", "Green+ / Red-"),
                                                ] {
                                                    let c = catlog::build_percent_format(
                                                        self.dialogs.format.fmt_num_dec,
                                                        self.dialogs.format.fmt_num_sep,
                                                        st_id,
                                                    );
                                                    let p_txt = sheetcore::style::format_value(&pos_v, &c);
                                                    let n_txt = sheetcore::style::format_value(&neg_v, &c);
                                                    let p_col = if st_id >= 2 {
                                                        resolve_preview_color(sheetcore::style::format_color(&pos_v, &c), pal)
                                                    } else {
                                                        pal.text_weak
                                                    };
                                                    let n_col = if st_id >= 2 {
                                                        resolve_preview_color(sheetcore::style::format_color(&neg_v, &c), pal)
                                                    } else {
                                                        pal.text_weak
                                                    };
                                                    let selected = self.dialogs.format.fmt_num_pct_style == st_id;
                                                    let pfont = if selected {
                                                        ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY)
                                                    } else {
                                                        FontId::proportional(ui_kit::T_BODY)
                                                    };
                                                    let pcol_ink = if selected && !pal.theme.is_dark() { pal.accent_hover } else { pal.text };
                                                    let preview_segs = [
                                                        (p_txt.as_str(), p_col),
                                                        (" / ", pal.text_weak),
                                                        (n_txt.as_str(), n_col),
                                                    ];
                                                    if ui_kit::dialog_option_row_segments(
                                                        ui,
                                                        24.0,
                                                        selected,
                                                        tr(zh, en_l),
                                                        pcol_ink,
                                                        pfont,
                                                        &preview_segs,
                                                        false,
                                                    )
                                                    .clicked()
                                                    {
                                                        self.dialogs.format.fmt_num_pct_style = st_id;
                                                        regen = true;
                                                    }
                                                }
                                            });
                                        }
                                        if self.dialogs.format.fmt_num_cat == 1 || self.dialogs.format.fmt_num_cat == 2 {
                                            fmt_section_title(ui, tr("负数显示方式", "Negative Numbers"));
                                            let sample_v = sheetcore::model::Value::Number(-1234.1);
                                            fmt_list_frame(pal).show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.spacing_mut().item_spacing.y = 1.5;
                                                // 与数值、货币格式构造器共用同一个选项编号。
                                                for (idx, note) in [
                                                    (0, tr("常规负号", "Minus sign")),
                                                    (1, tr("红色，带负号", "Red with minus")),
                                                    (2, tr("财务括号", "Parentheses")),
                                                    (3, tr("红色括号", "Red parentheses")),
                                                    (4, tr("红色，无负号", "Red without minus")),
                                                ] {
                                                    let sample_code = category_code_sample(
                                                        self.dialogs.format.fmt_num_cat,
                                                        self.dialogs.format.fmt_num_dec,
                                                        self.dialogs.format.fmt_num_sep,
                                                        idx,
                                                        self.dialogs.format.fmt_num_zero,
                                                        self.dialogs.format.fmt_num_pct_style,
                                                        self.dialogs.format.fmt_num_sci_eng,
                                                        self.dialogs.format.fmt_num_special_group,
                                                        self.dialogs.format.fmt_num_sym,
                                                        self.dialogs.format.fmt_num_cur_mode,
                                                        &self.dialogs.format.fmt_state.format,
                                                    );
                                                    let sample_txt = sheetcore::style::format_value(&sample_v, &sample_code);
                                                    let is_red = matches!(idx, 1 | 3 | 4);
                                                    let selected = self.dialogs.format.fmt_num_neg == idx;
                                                    let ink = if is_red {
                                                        pal.err_fg
                                                    } else if selected && !pal.theme.is_dark() {
                                                        pal.accent_hover
                                                    } else {
                                                        pal.text
                                                    };
                                                    let font = if selected {
                                                        ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY)
                                                    } else {
                                                        FontId::proportional(ui_kit::T_BODY)
                                                    };
                                                    if fmt_option_row(
                                                        ui,
                                                        21.0,
                                                        selected,
                                                        &sample_txt,
                                                        ink,
                                                        font,
                                                        Some((note, pal.text_weak, false)),
                                                    )
                                                    .clicked()
                                                    {
                                                        self.dialogs.format.fmt_num_neg = idx;
                                                        regen = true;
                                                    }
                                                }
                                            });
                                        }
                                    }
                                    4 => {
                                        let sample_date = if matches!(active_val, sheetcore::model::Value::Number(n) if n > 0.0) {
                                            active_val.clone()
                                        } else {
                                            sheetcore::model::Value::Number(46095.56313657407) // 2026-03-14 13:30:55
                                        };
                                        if let Some(g) = fmt_segmented_pills(
                                            ui,
                                            Some(self.dialogs.format.fmt_num_date_group),
                                            &[
                                                (0u8, tr("全部", "All")),
                                                (1, tr("中文常用", "Chinese / ISO")),
                                                (2, tr("国际格式", "International")),
                                                (3, tr("日期时间", "Date & Time")),
                                            ],
                                        ) {
                                            self.dialogs.format.fmt_num_date_group = g;
                                        }
                                        fmt_list_frame(pal).show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui_kit::style_list_scrollbar(ui);
                                            egui::ScrollArea::vertical()
                                                .id_salt("fmt_date_presets_scroll")
                                                .max_height(210.0)
                                                .auto_shrink([false, false])
                                                .show(ui, |ui| {
                                                    ui.spacing_mut().item_spacing.y = 1.5;
                                                    for preset in catlog::DATE_PRESETS {
                                                        if self.dialogs.format.fmt_num_date_group != 0
                                                            && preset.group != self.dialogs.format.fmt_num_date_group
                                                        {
                                                            continue;
                                                        }
                                                        let rendered = sheetcore::style::format_value_in(
                                                            date_sys,
                                                            &sample_date,
                                                            preset.code,
                                                        );
                                                        let selected = self.dialogs.format.fmt_state.format == preset.code;
                                                        let font = if selected {
                                                            ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY)
                                                        } else {
                                                            FontId::proportional(ui_kit::T_BODY)
                                                        };
                                                        let ink = if selected && !pal.theme.is_dark() { pal.accent_hover } else { pal.text };
                                                        if fmt_option_row(
                                                            ui,
                                                            23.0,
                                                            selected,
                                                            &rendered,
                                                            ink,
                                                            font,
                                                            Some((tr(preset.zh_note, preset.en_note), pal.text_weak, false)),
                                                        )
                                                        .clicked()
                                                        {
                                                            self.dialogs.format.fmt_state.format = preset.code.to_string();
                                                            self.dialogs.format.fmt_touched.format = true;
                                                        }
                                                    }
                                                });
                                        });
                                    }
                                    5 => {
                                        let sample_time = if matches!(active_val, sheetcore::model::Value::Number(n) if n >= 0.0) {
                                            active_val.clone()
                                        } else {
                                            sheetcore::model::Value::Number(1.563136574074074) // 37:30:55 / 13:30:55
                                        };
                                        fmt_list_frame(pal).show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui_kit::style_list_scrollbar(ui);
                                            egui::ScrollArea::vertical()
                                                .id_salt("fmt_time_presets_scroll")
                                                .max_height(238.0)
                                                .auto_shrink([false, false])
                                                .show(ui, |ui| {
                                                    ui.spacing_mut().item_spacing.y = 1.5;
                                                    for preset in catlog::TIME_PRESETS {
                                                        let rendered = sheetcore::style::format_value_in(
                                                            date_sys,
                                                            &sample_time,
                                                            preset.code,
                                                        );
                                                        let selected = self.dialogs.format.fmt_state.format == preset.code;
                                                        let font = if selected {
                                                            ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY)
                                                        } else {
                                                            FontId::proportional(ui_kit::T_BODY)
                                                        };
                                                        let ink = if selected && !pal.theme.is_dark() { pal.accent_hover } else { pal.text };
                                                        if fmt_option_row(
                                                            ui,
                                                            23.0,
                                                            selected,
                                                            &rendered,
                                                            ink,
                                                            font,
                                                            Some((tr(preset.zh_note, preset.en_note), pal.text_weak, false)),
                                                        )
                                                        .clicked()
                                                        {
                                                            self.dialogs.format.fmt_state.format = preset.code.to_string();
                                                            self.dialogs.format.fmt_touched.format = true;
                                                        }
                                                    }
                                                });
                                        });
                                    }
                                    7 => {
                                        let sample_frac = if matches!(active_val, sheetcore::model::Value::Number(_)) {
                                            active_val.clone()
                                        } else {
                                            sheetcore::model::Value::Number(0.3125)
                                        };
                                        fmt_list_frame(pal).show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui_kit::style_list_scrollbar(ui);
                                            egui::ScrollArea::vertical()
                                                .id_salt("fmt_fraction_presets_scroll")
                                                .max_height(238.0)
                                                .auto_shrink([false, false])
                                                .show(ui, |ui| {
                                                    ui.spacing_mut().item_spacing.y = 1.5;
                                                    for preset in catlog::FRACTION_PRESETS {
                                                        let selected = self.dialogs.format.fmt_state.format == preset.code;
                                                        let rendered = sheetcore::style::format_value_in(
                                                            date_sys,
                                                            &sample_frac,
                                                            preset.code,
                                                        );
                                                        let font = if selected {
                                                            ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY)
                                                        } else {
                                                            FontId::proportional(ui_kit::T_BODY)
                                                        };
                                                        let ink = if selected && !pal.theme.is_dark() { pal.accent_hover } else { pal.text };
                                                        if fmt_option_row(
                                                            ui,
                                                            23.0,
                                                            selected,
                                                            tr(preset.zh_label, preset.en_label),
                                                            ink,
                                                            font,
                                                            Some((&rendered, pal.text_weak, true)),
                                                        )
                                                        .clicked()
                                                        {
                                                            self.dialogs.format.fmt_state.format = preset.code.to_string();
                                                            self.dialogs.format.fmt_touched.format = true;
                                                        }
                                                    }
                                                });
                                        });
                                    }
                                    10 => {
                                        // 对标 WPS 并增强的双栏「特殊」面板（左：类型(T)，右：子选项与实时预览）
                                        fmt_section_title(ui, tr("类型(T)：", "Type:"));
                                        let mut cur_grp_idx = self
                                            .dialogs
                                            .format
                                            .fmt_num_special_group
                                            .min(catlog::SPECIAL_GROUPS.len().saturating_sub(1));
                                        let total_w = ui.available_width();
                                        let left_w = if en { 166.0 } else { 138.0 };
                                        let right_w = total_w - left_w - ui.spacing().item_spacing.x;
                                        ui.horizontal_top(|ui| {
                                            special_format_list(ui, left_w, "fmt_special_groups_scroll", |ui| {
                                                let row_w = ui.available_width();
                                                for (gi, grp) in catlog::SPECIAL_GROUPS.iter().enumerate() {
                                                    let selected = cur_grp_idx == gi;
                                                    if fmt_nav_row(ui, row_w, 21.0, selected, tr(grp.zh_label, grp.en_label)).clicked() {
                                                        cur_grp_idx = gi;
                                                        self.dialogs.format.fmt_num_special_group = gi;
                                                        let def_opt = grp
                                                            .options
                                                            .get(grp.default_sub)
                                                            .or_else(|| grp.options.first());
                                                        if let Some(opt) = def_opt {
                                                            self.dialogs.format.fmt_state.format = opt.code.to_string();
                                                            self.dialogs.format.fmt_touched.format = true;
                                                        }
                                                    }
                                                }
                                            });

                                            // 右子栏：当前类型的细分选项（如 单位：万/百万/千万/亿/万元/百万元/千万元/亿元/千/千元/自适应）
                                            let grp = &catlog::SPECIAL_GROUPS[cur_grp_idx];
                                            let sample_v = if matches!(active_val, sheetcore::model::Value::Number(_)) {
                                                active_val.clone()
                                            } else {
                                                match cur_grp_idx {
                                                    0 => sheetcore::model::Value::Number(100080.0),
                                                    5 => sheetcore::model::Value::Number(123_456_789.0),
                                                    7 => sheetcore::model::Value::Number(138_0013_8000.0),
                                                    _ => sheetcore::model::Value::Number(12345.67),
                                                }
                                            };
                                            special_format_list(ui, right_w, ("fmt_special_opts_scroll", cur_grp_idx), |ui| {
                                                for opt in grp.options {
                                                    let selected = self.dialogs.format.fmt_state.format == opt.code;
                                                    let prev = sheetcore::style::format_value_in(
                                                        date_sys,
                                                        &sample_v,
                                                        opt.code,
                                                    );
                                                    let pcol = resolve_preview_color(
                                                        sheetcore::style::format_color(&sample_v, opt.code),
                                                        pal,
                                                    );
                                                    let font = if selected {
                                                        ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY)
                                                    } else {
                                                        FontId::proportional(ui_kit::T_BODY)
                                                    };
                                                    let primary_col = if selected && !pal.theme.is_dark() { pal.accent_hover } else { pal.text };
                                                    let sec_col = if selected { pal.accent } else { pcol };
                                                    if fmt_option_row(
                                                        ui,
                                                        21.0,
                                                        selected,
                                                        tr(opt.zh_label, opt.en_label),
                                                        primary_col,
                                                        font,
                                                        Some((&prev, sec_col, false)),
                                                    )
                                                    .clicked()
                                                    {
                                                        self.dialogs.format.fmt_state.format = opt.code.to_string();
                                                        self.dialogs.format.fmt_touched.format = true;
                                                    }
                                                }
                                            });
                                        });
                                    }
                                    _ => {
                                        // 自定义：输入框 + 4 段实时预览 + 快捷语法令牌 + 可搜索模板库
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(tr("类型(T)：", "Type:"))
                                                    .font(ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY))
                                                    .color(pal.text_weak),
                                            );
                                            let mut custom = self.dialogs.format.fmt_state.format.clone();
                                            let avail_w = ui.available_width();
                                            let custom_resp = ui_kit::singleline_edit(ui, &mut custom, |te| {
                                                te.desired_width(avail_w)
                                                    .font(egui::TextStyle::Monospace)
                                                    .hint_text(tr(
                                                        "例如 #,##0.00;[Red]-#,##0.00;\"-\"",
                                                        "e.g. #,##0.00;[Red]-#,##0.00;\"-\"",
                                                    ))
                                            });
                                            if custom_resp.changed() {
                                                self.dialogs.format.fmt_state.format = custom;
                                                self.dialogs.format.fmt_touched.format = true;
                                            }
                                        });
                                        // 四段实时拆解预览（正数 / 负数 / 零值 / 文本）
                                        let cur_code = self.dialogs.format.fmt_state.format.as_str();
                                        egui::Frame::NONE
                                            .fill(pal.surface_subtle())
                                            .stroke(Stroke::new(1.0_f32, pal.card_border))
                                            .corner_radius(5.0)
                                            .inner_margin(egui::Margin::symmetric(8, 4))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 2.0);
                                                    for (tag, val) in [
                                                        (tr("正:", "+:"), sheetcore::model::Value::Number(1234.56)),
                                                        (tr("负:", "-:"), sheetcore::model::Value::Number(-1234.56)),
                                                        (tr("零:", "0:"), sheetcore::model::Value::Number(0.0)),
                                                        (tr("文:", "T:"), sheetcore::model::Value::Text("文本".into())),
                                                    ] {
                                                        let s = sheetcore::style::format_value_in(date_sys, &val, cur_code);
                                                        let c = resolve_preview_color(sheetcore::style::format_color(&val, cur_code), pal);
                                                        ui.horizontal(|ui| {
                                                            ui.spacing_mut().item_spacing.x = 2.0;
                                                            ui.label(egui::RichText::new(tag).size(11.0).color(pal.text_muted));
                                                            ui.label(
                                                                egui::RichText::new(if s.is_empty() { "∅" } else { s.as_str() })
                                                                    .size(11.0)
                                                                    .color(c),
                                                            );
                                                        });
                                                    }
                                                });
                                            });
                                        // 快捷语法令牌一键追加
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = Vec2::new(3.0, 3.0);
                                            ui.label(
                                                egui::RichText::new(tr("令牌：", "Tokens:"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            for &(tok, zh_tip, en_tip) in catlog::CUSTOM_TOKENS {
                                                if fmt_chip(ui, false, tok, true, 21.0, tr(zh_tip, en_tip)).clicked() {
                                                    self.dialogs.format.fmt_state.format.push_str(tok);
                                                    self.dialogs.format.fmt_touched.format = true;
                                                }
                                            }
                                        });
                                        // 模板搜索与列表
                                        ui.horizontal(|ui| {
                                            let clear_w = if self.dialogs.format.fmt_num_custom_search.is_empty() {
                                                0.0
                                            } else {
                                                28.0
                                            };
                                            let _sr = ui_kit::singleline_input(
                                                ui,
                                                &mut self.dialogs.format.fmt_num_custom_search,
                                                (ui.available_width() - clear_w).max(100.0),
                                                tr(
                                                    "筛选内置模板（如 万元、红、日期、0.00、%）",
                                                    "Filter built-in templates (e.g. Red, 0.00, %)",
                                                ),
                                            );
                                            if !self.dialogs.format.fmt_num_custom_search.is_empty()
                                                && ui_kit::close_icon_button(ui, tr("清空筛选", "Clear filter")).clicked()
                                            {
                                                self.dialogs.format.fmt_num_custom_search.clear();
                                            }
                                        });
                                        let q = self.dialogs.format.fmt_num_custom_search.trim().to_lowercase();
                                        fmt_list_frame(pal).show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui_kit::style_list_scrollbar(ui);
                                            egui::ScrollArea::vertical()
                                                .id_salt("fmt_custom_templates_scroll")
                                                .max_height(140.0)
                                                .auto_shrink([false, false])
                                                .show(ui, |ui| {
                                                    ui.spacing_mut().item_spacing.y = 1.5;
                                                    for tpl in catlog::CUSTOM_TEMPLATES {
                                                        if !q.is_empty()
                                                            && !tpl.code.to_lowercase().contains(&q)
                                                            && !tpl.zh_label.to_lowercase().contains(&q)
                                                            && !tpl.en_label.to_lowercase().contains(&q)
                                                        {
                                                            continue;
                                                        }
                                                        let code_val = if tpl.code == "G/通用格式" { "" } else { tpl.code };
                                                        let selected = self.dialogs.format.fmt_state.format == code_val;
                                                        let ink = if selected && !pal.theme.is_dark() { pal.accent_hover } else { pal.text };
                                                        if fmt_option_row(
                                                            ui,
                                                            22.0,
                                                            selected,
                                                            tpl.code,
                                                            ink,
                                                            FontId::monospace(12.0),
                                                            Some((tr(tpl.zh_label, tpl.en_label), pal.text_weak, false)),
                                                        )
                                                        .clicked()
                                                        {
                                                            self.dialogs.format.fmt_state.format = code_val.to_string();
                                                            self.dialogs.format.fmt_touched.format = true;
                                                        }
                                                    }
                                                });
                                        });
                                    }
                                }
                                if regen {
                                    self.dialogs.format.fmt_state.format = category_code_sample(
                                        self.dialogs.format.fmt_num_cat,
                                        self.dialogs.format.fmt_num_dec,
                                        self.dialogs.format.fmt_num_sep,
                                        self.dialogs.format.fmt_num_neg,
                                        self.dialogs.format.fmt_num_zero,
                                        self.dialogs.format.fmt_num_pct_style,
                                        self.dialogs.format.fmt_num_sci_eng,
                                        self.dialogs.format.fmt_num_special_group,
                                        self.dialogs.format.fmt_num_sym,
                                        self.dialogs.format.fmt_num_cur_mode,
                                        &self.dialogs.format.fmt_state.format,
                                    );
                                    self.dialogs.format.fmt_touched.format = true;
                                }
                            });
                        });
                    }
                    1 => {
                        // 对齐页签：左卡片对齐/缩进/文本控制/合并，右卡片方向时钟盘，底卡片实时预览
                        ui.horizontal_top(|ui| {
                            ui.vertical(|ui| {
                                ui.set_width(382.0);
                                fmt_card_frame(pal)
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.set_min_height(206.0);
                                        fmt_section_title(ui, tr("文本对齐方式", "Text Alignment"));
                                        ui.add_space(2.0);
                                        egui::Grid::new("wps_fmt_align").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                                            crate::dlg_cell_label(
                                                ui,
                                                if halign_mixed {
                                                    tr("水平对齐（混合）", "Horizontal (Mixed)")
                                                } else {
                                                    tr("水平对齐", "Horizontal")
                                                },
                                            );
                                            ui.vertical(|ui| {
                                                ui.spacing_mut().item_spacing.y = 4.0;
                                                for row in [
                                                    &[("常规", "General", 0u8), ("靠左", "Left", 1), ("居中", "Center", 2), ("靠右", "Right", 3)][..],
                                                    &[("跨列居中", "Center Across", 4u8), ("分散对齐", "Distributed", 5)][..],
                                                ] {
                                                    ui.horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 4.0;
                                                        for &(zh, en_lbl, v) in row {
                                                            let active = !halign_mixed && self.dialogs.format.fmt_state.halign == v;
                                                            if fmt_chip(ui, active, tr(zh, en_lbl), false, 22.0, "").clicked() {
                                                                self.dialogs.format.fmt_state.halign = v;
                                                                self.dialogs.format.fmt_touched.halign = true;
                                                            }
                                                        }
                                                    });
                                                }
                                            });
                                            ui.end_row();

                                        crate::dlg_cell_label(
                                            ui,
                                            if valign_mixed {
                                                tr("垂直对齐（混合）", "Vertical (Mixed)")
                                            } else {
                                                tr("垂直对齐", "Vertical")
                                            },
                                        );
                                        if let Some(v) = fmt_segmented_pills(
                                            ui,
                                            (!valign_mixed).then_some(self.dialogs.format.fmt_state.valign),
                                            &[
                                                (0u8, tr("常规", "General")),
                                                (1, tr("顶端", "Top")),
                                                (2, tr("居中", "Center")),
                                                (3, tr("底端", "Bottom")),
                                            ],
                                        ) {
                                            self.dialogs.format.fmt_state.valign = v;
                                            self.dialogs.format.fmt_touched.valign = true;
                                        }
                                        ui.end_row();

                                        crate::dlg_cell_label(ui, tr("缩进", "Indent"));
                                        ui.horizontal(|ui| {
                                            let mut ind = self.dialogs.format.fmt_state.indent as f64;
                                            if ui_kit::spin(ui, &mut ind, 0.0, 15.0, 1.0, 62.0) {
                                                self.dialogs.format.fmt_state.indent = ind as u8;
                                                self.dialogs.format.fmt_touched.indent = true;
                                            }
                                            ui.label(
                                                egui::RichText::new(tr("级（0–15）", "level(s) (0–15)"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                        });
                                        ui.end_row();

                                        crate::dlg_cell_label(ui, tr("文本控制", "Text Control"));
                                        ui.horizontal_wrapped(|ui| {
                                            let prev_wrap = self.dialogs.format.fmt_state.wrap;
                                            let prev_wrap_touched = self.dialogs.format.fmt_touched.wrap;
                                            format_checkbox(ui, tr("自动换行", "Wrap text"), &mut self.dialogs.format.fmt_state.wrap, wrap_mixed, &mut self.dialogs.format.fmt_touched.wrap);
                                            if self.dialogs.format.fmt_state.wrap
                                                && (!prev_wrap
                                                    || (self.dialogs.format.fmt_touched.wrap && !prev_wrap_touched))
                                                && (self.dialogs.format.fmt_state.shrink_to_fit || shrink_mixed)
                                            {
                                                self.dialogs.format.fmt_state.shrink_to_fit = false;
                                                self.dialogs.format.fmt_touched.shrink_to_fit = true;
                                            }
                                            let wrap_active = self.dialogs.format.fmt_state.wrap
                                                && (!wrap_mixed || self.dialogs.format.fmt_touched.wrap);
                                            let prev_shrink = self.dialogs.format.fmt_state.shrink_to_fit;
                                            let prev_shrink_touched = self.dialogs.format.fmt_touched.shrink_to_fit;
                                            ui.add_enabled_ui(!wrap_active, |ui| {
                                                format_checkbox(ui, tr("缩小字体填充", "Shrink to fit"), &mut self.dialogs.format.fmt_state.shrink_to_fit, shrink_mixed, &mut self.dialogs.format.fmt_touched.shrink_to_fit);
                                            });
                                            if self.dialogs.format.fmt_state.shrink_to_fit
                                                && (!prev_shrink
                                                    || (self.dialogs.format.fmt_touched.shrink_to_fit && !prev_shrink_touched))
                                                && (self.dialogs.format.fmt_state.wrap || wrap_mixed)
                                            {
                                                self.dialogs.format.fmt_state.wrap = false;
                                                self.dialogs.format.fmt_touched.wrap = true;
                                            }
                                        });
                                        ui.end_row();

                                        crate::dlg_cell_label(ui, tr("合并单元格", "Merge Cells"));
                                        ui.horizontal_wrapped(|ui| {
                                            let merge_on = self.dialogs.format.fmt_merge_pending == Some(true);
                                            let unmerge_on = self.dialogs.format.fmt_merge_pending == Some(false);
                                            let can_merge = self.can_merge_selection() || unmerge_on;
                                            let can_unmerge = self.selection_has_merge() || merge_on;
                                            ui.add_enabled_ui(can_merge, |ui| {
                                                if fmt_checked_pill(
                                                    ui,
                                                    merge_on,
                                                    if merge_on {
                                                        tr("将合并单元格", "Will Merge Cells")
                                                    } else {
                                                        tr("合并单元格", "Merge Cells")
                                                    },
                                                    tr("确定后合并所选区域", "Merge selected cells on OK"),
                                                )
                                                .clicked()
                                                {
                                                    self.dialogs.format.fmt_merge_pending = Some(true);
                                                }
                                            });
                                            ui.add_enabled_ui(can_unmerge, |ui| {
                                                if fmt_checked_pill(
                                                    ui,
                                                    unmerge_on,
                                                    if unmerge_on {
                                                        tr("将取消合并", "Will Unmerge")
                                                    } else {
                                                        tr("取消合并", "Unmerge")
                                                    },
                                                    tr("确定后取消合并单元格", "Unmerge selected cells on OK"),
                                                )
                                                .clicked()
                                                {
                                                    self.dialogs.format.fmt_merge_pending = Some(false);
                                                }
                                            });
                                        });
                                        ui.end_row();
                                    });
                                });
                            });

                            // 右卡片：方向（竖排切换 + 半圆角度时钟盘 + 自由度数 + 快捷角度）
                            ui.vertical(|ui| {
                                ui.set_width(ui.available_width());
                                fmt_card_frame(pal)
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.set_min_height(216.0);
                                        let rotation_mixed = mixed.rotation && !self.dialogs.format.fmt_touched.rotation;
                                        fmt_section_title(
                                            ui,
                                            if rotation_mixed {
                                                tr("方向（混合）", "Orientation (Mixed)")
                                            } else {
                                                tr("方向", "Orientation")
                                            },
                                        );
                                        ui.add_space(2.0);
                                        ui.horizontal_top(|ui| {
                                            let vert_on = self.dialogs.format.fmt_state.vertical_text
                                                && !(mixed.vertical_text && !self.dialogs.format.fmt_touched.vertical_text);
                                            let (vrect, vresp) = ui.allocate_exact_size(Vec2::new(34.0, 96.0), Sense::click());
                                            if vresp.hovered() {
                                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                            }
                                            ui.painter().rect(
                                                vrect,
                                                6.0,
                                                if vert_on { pal.accent_tint } else if vresp.hovered() { pal.hover } else { pal.card_bg },
                                                Stroke::new(if vert_on { 1.5 } else { 1.0_f32 }, if vert_on { pal.accent } else { pal.card_border }),
                                                egui::StrokeKind::Inside,
                                            );
                                            let v_ink = if vert_on && !pal.theme.is_dark() { pal.accent } else { pal.text };
                                            for (i, ch) in ["文", "本", "竖", "排"].iter().enumerate() {
                                                let y = vrect.top() + 15.0 + i as f32 * 21.5;
                                                ui.painter().text(
                                                    egui::pos2(vrect.center().x, y),
                                                    Align2::CENTER_CENTER,
                                                    *ch,
                                                    FontId::proportional(12.0),
                                                    v_ink,
                                                );
                                            }
                                            if vresp
                                                .on_hover_text(tr("竖排文字（字符正立纵向排列）", "Vertical stacked text"))
                                                .clicked()
                                            {
                                                self.dialogs.format.fmt_state.vertical_text = !vert_on;
                                                self.dialogs.format.fmt_touched.vertical_text = true;
                                                if self.dialogs.format.fmt_state.vertical_text {
                                                    self.dialogs.format.fmt_state.rotation = 0;
                                                    self.dialogs.format.fmt_touched.rotation = true;
                                                }
                                            }

                                            draw_orientation_dial(
                                                ui,
                                                &mut self.dialogs.format.fmt_state.rotation,
                                                &mut self.dialogs.format.fmt_state.vertical_text,
                                                rotation_mixed,
                                                &mut self.dialogs.format.fmt_touched.rotation,
                                                &mut self.dialogs.format.fmt_touched.vertical_text,
                                            );
                                        });
                                        ui.add_space(4.0);
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(tr("角度：", "Degrees:"))
                                                    .size(ui_kit::T_SMALL)
                                                    .color(pal.text_weak),
                                            );
                                            let mut deg = self.dialogs.format.fmt_state.rotation as f64;
                                            if ui_kit::spin(ui, &mut deg, -90.0, 90.0, 1.0, 64.0) {
                                                self.dialogs.format.fmt_state.rotation = (deg.round() as i16).clamp(-90, 90);
                                                self.dialogs.format.fmt_touched.rotation = true;
                                                self.dialogs.format.fmt_state.vertical_text = false;
                                                self.dialogs.format.fmt_touched.vertical_text = true;
                                            }
                                            ui.label(egui::RichText::new("°").color(pal.text_weak));
                                        });
                                        ui.add_space(2.0);
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = Vec2::new(3.0, 3.0);
                                            for angle in [0i16, 45, -45, 90, -90] {
                                                let sel = !rotation_mixed
                                                    && !self.dialogs.format.fmt_state.vertical_text
                                                    && self.dialogs.format.fmt_state.rotation == angle;
                                                let lbl = format!("{angle}°");
                                                if fmt_chip(ui, sel, &lbl, false, 21.0, "").clicked() {
                                                    self.dialogs.format.fmt_state.rotation = angle;
                                                    self.dialogs.format.fmt_touched.rotation = true;
                                                    self.dialogs.format.fmt_state.vertical_text = false;
                                                    self.dialogs.format.fmt_touched.vertical_text = true;
                                                }
                                            }
                                        });
                                    });
                            });
                        });

                        // 底部对齐效果实时预览卡片
                        let st = &self.dialogs.format.fmt_state;
                        fmt_card_frame(pal)
                            .inner_margin(egui::Margin::symmetric(12, 7))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    fmt_section_title(ui, tr("对齐预览", "Alignment Preview"));
                                    let summary = if st.vertical_text {
                                        tr("竖排文字", "Vertical text").to_string()
                                    } else if st.rotation != 0 {
                                        format!("{}°", st.rotation)
                                    } else {
                                        tr("横排 0°", "Horizontal 0°").to_string()
                                    };
                                    ui.label(egui::RichText::new(format!("· {summary}")).size(ui_kit::T_SMALL).color(pal.text_muted));
                                });
                                ui.add_space(2.0);
                                let (prect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 44.0), Sense::hover());
                                ui.painter().rect(
                                    prect,
                                    4.0,
                                    pal.grid_bg,
                                    Stroke::new(1.0_f32, pal.card_border),
                                    egui::StrokeKind::Inside,
                                );
                                // 模拟相邻单元格参考虚线
                                let guide_stroke = Stroke::new(1.0_f32, pal.grid_line);
                                ui.painter().line_segment(
                                    [egui::pos2(prect.left() + 1.0, prect.center().y), egui::pos2(prect.left() + 8.0, prect.center().y)],
                                    guide_stroke,
                                );
                                ui.painter().line_segment(
                                    [egui::pos2(prect.right() - 8.0, prect.center().y), egui::pos2(prect.right() - 1.0, prect.center().y)],
                                    guide_stroke,
                                );
                                let clipped = ui.painter().with_clip_rect(prect.shrink(3.0));
                                let sample = tr("单元格对齐示例 123.45", "Cell Alignment Sample 123.45");
                                if st.vertical_text {
                                    let chs = ["对", "齐", "示", "例"];
                                    for (i, ch) in chs.iter().enumerate() {
                                        clipped.text(
                                            egui::pos2(prect.center().x, prect.top() + 9.0 + i as f32 * 10.0),
                                            Align2::CENTER_CENTER,
                                            *ch,
                                            FontId::proportional(10.0),
                                            pal.default_cell_text,
                                        );
                                    }
                                } else if st.rotation != 0 {
                                    let g = clipped.layout_no_wrap(tr("倾斜文本", "Rotated").to_owned(), FontId::proportional(12.0), pal.default_cell_text);
                                    let rad = -(st.rotation as f32).to_radians();
                                    let (sa, ca) = rad.sin_cos();
                                    let hx = g.size().x * 0.5;
                                    let hy = g.size().y * 0.5;
                                    let ctr = prect.center();
                                    clipped.add(egui::Shape::Text(
                                        egui::epaint::TextShape::new(
                                            egui::pos2(ctr.x - (hx * ca - hy * sa), ctr.y - (hx * sa + hy * ca)),
                                            g,
                                            pal.default_cell_text,
                                        )
                                        .with_angle(rad),
                                    ));
                                } else {
                                    let indent_px = (st.indent as f32 * 10.0).min(prect.width() * 0.4);
                                    let (ax, px) = match st.halign {
                                        2 | 4 | 5 => (egui::Align::Center, prect.center().x),
                                        3 => (egui::Align::RIGHT, prect.right() - 10.0),
                                        _ => (egui::Align::LEFT, prect.left() + 10.0 + indent_px),
                                    };
                                    let (ay, py) = match st.valign {
                                        1 => (egui::Align::TOP, prect.top() + 7.0),
                                        2 => (egui::Align::Center, prect.center().y),
                                        _ => (egui::Align::BOTTOM, prect.bottom() - 7.0),
                                    };
                                    clipped.text(
                                        egui::pos2(px, py),
                                        Align2([ax, ay]),
                                        sample,
                                        FontId::proportional(12.0),
                                        pal.default_cell_text,
                                    );
                                }
                            });
                    }
                    2 => {
                        // 字体页签：顶部三栏像素对齐（字体 / 字形 / 字号）+ 修饰与颜色卡片 + 实时预览卡片
                        let style_mixed = (mixed.bold && !self.dialogs.format.fmt_touched.bold)
                            || (mixed.italic && !self.dialogs.format.fmt_touched.italic);
                        ui.horizontal_top(|ui| {
                            // 栏 1：字体（带即时搜索）
                            ui.vertical(|ui| {
                                ui.set_width(242.0);
                                ui.spacing_mut().item_spacing.y = 4.0;
                                fmt_section_title(
                                    ui,
                                    if font_mixed {
                                        tr("字体（混合）", "Font (Mixed)")
                                    } else {
                                        tr("字体", "Font")
                                    },
                                );
                                let _fsr = ui_kit::singleline_input(
                                    ui,
                                    &mut self.dialogs.format.fmt_font_search,
                                    242.0,
                                    tr("搜索字体（如 微软雅黑 / Arial / 楷体）", "Search font..."),
                                );
                                let fq = self.dialogs.format.fmt_font_search.trim().to_lowercase();
                                fmt_list_frame(pal).show(ui, |ui| {
                                    ui.set_width(234.0);
                                    ui_kit::style_list_scrollbar(ui);
                                    egui::ScrollArea::vertical()
                                        .id_salt("fmt_font_list_scroll")
                                        .max_height(92.0)
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            ui.spacing_mut().item_spacing.y = 1.5;
                                            let row_w = ui.available_width();
                                            for name in sheetcore::style::FONT_CHOICES {
                                                let label = if name.is_empty() {
                                                    tr("默认（思源黑体）", "Default (Source Han)")
                                                } else {
                                                    *name
                                                };
                                                if !fq.is_empty() && !label.to_lowercase().contains(&fq) {
                                                    continue;
                                                }
                                                let selected = !font_mixed && self.dialogs.format.fmt_state.font == *name;
                                                if fmt_nav_row(ui, row_w, 22.0, selected, label).clicked() {
                                                    self.dialogs.format.fmt_state.font = name.to_string();
                                                    self.dialogs.format.fmt_touched.font = true;
                                                }
                                            }
                                        });
                                });
                            });

                            // 栏 2：字形（顶部齐平状态框 + 4 档字形列表）
                            ui.vertical(|ui| {
                                ui.set_width(148.0);
                                ui.spacing_mut().item_spacing.y = 4.0;
                                fmt_section_title(
                                    ui,
                                    if style_mixed {
                                        tr("字形（混合）", "Font Style (Mixed)")
                                    } else {
                                        tr("字形", "Font Style")
                                    },
                                );
                                let cur_style_lbl = if style_mixed {
                                    tr("混合", "Mixed")
                                } else {
                                    match (self.dialogs.format.fmt_state.bold, self.dialogs.format.fmt_state.italic) {
                                        (false, false) => tr("常规", "Regular"),
                                        (false, true) => tr("倾斜", "Italic"),
                                        (true, false) => tr("加粗", "Bold"),
                                        (true, true) => tr("加粗 倾斜", "Bold Italic"),
                                    }
                                };
                                let (box_r, _) = ui.allocate_exact_size(Vec2::new(148.0, 26.0), Sense::hover());
                                ui.painter().rect(
                                    box_r,
                                    4.0,
                                    pal.card_bg,
                                    Stroke::new(1.0_f32, pal.card_border),
                                    egui::StrokeKind::Inside,
                                );
                                ui.painter().text(
                                    egui::pos2(box_r.left() + 9.0, box_r.center().y),
                                    Align2::LEFT_CENTER,
                                    cur_style_lbl,
                                    FontId::proportional(ui_kit::T_BODY),
                                    if style_mixed { pal.text_weak } else { pal.text },
                                );
                                fmt_list_frame(pal).show(ui, |ui| {
                                    ui.set_width(140.0);
                                    ui.set_min_height(92.0);
                                    ui.spacing_mut().item_spacing.y = 1.5;
                                    for (zh, en_l, b, it) in [
                                        ("常规", "Regular", false, false),
                                        ("倾斜", "Italic", false, true),
                                        ("加粗", "Bold", true, false),
                                        ("加粗 倾斜", "Bold Italic", true, true),
                                    ] {
                                        let selected = !style_mixed
                                            && self.dialogs.format.fmt_state.bold == b
                                            && self.dialogs.format.fmt_state.italic == it;
                                        let label = tr(zh, en_l);
                                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(140.0, 21.5), Sense::click());
                                        if resp.hovered() {
                                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                        }
                                        paint_fmt_row_bg(ui, rect, &resp, selected, pal);
                                        let ink = if selected && !pal.theme.is_dark() { pal.accent_hover } else { pal.text };
                                        let mut job = egui::text::LayoutJob::default();
                                        let font_id = if b {
                                            ui_kit::ui_bold_in(ui.ctx(), ui_kit::T_BODY)
                                        } else {
                                            FontId::proportional(ui_kit::T_BODY)
                                        };
                                        job.append(
                                            label,
                                            0.0,
                                            egui::TextFormat {
                                                font_id,
                                                color: ink,
                                                italics: it,
                                                ..Default::default()
                                            },
                                        );
                                        let galley = ui.painter().layout_job(job);
                                        let tpos = Align2::LEFT_CENTER
                                            .anchor_size(egui::pos2(rect.left() + 11.0, rect.center().y), galley.size())
                                            .min;
                                        ui.painter().galley(tpos, galley, ink);
                                        ui_kit::focus_ring(ui, &resp, rect, 5.0);
                                        ui_kit::a11y_name(&resp, label, ui.is_enabled(), Some(selected));
                                        if resp.clicked() {
                                            self.dialogs.format.fmt_state.bold = b;
                                            self.dialogs.format.fmt_state.italic = it;
                                            self.dialogs.format.fmt_touched.bold = true;
                                            self.dialogs.format.fmt_touched.italic = true;
                                        }
                                    }
                                });
                            });

                            // 栏 3：字号（齐平数字微调框 + 滚动列表）
                            ui.vertical(|ui| {
                                let col_w = ui.available_width();
                                ui.set_width(col_w);
                                ui.spacing_mut().item_spacing.y = 4.0;
                                fmt_section_title(
                                    ui,
                                    if size_mixed {
                                        tr("字号（混合）", "Size (Mixed)")
                                    } else {
                                        tr("字号", "Size")
                                    },
                                );
                                let mut szv = self.dialogs.format.fmt_state.size as f64;
                                if ui_kit::spin(ui, &mut szv, 6.0, 72.0, 1.0, col_w) {
                                    self.dialogs.format.fmt_state.size = szv as f32;
                                    self.dialogs.format.fmt_touched.size = true;
                                }
                                fmt_list_frame(pal).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui_kit::style_list_scrollbar(ui);
                                    egui::ScrollArea::vertical()
                                        .id_salt("fmt_font_size_scroll")
                                        .max_height(92.0)
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            ui.spacing_mut().item_spacing.y = 1.5;
                                            let row_w = ui.available_width();
                                            for sz in [8.0f32, 9.0, 10.0, 11.0, 12.0, 14.0, 16.0, 18.0, 20.0, 22.0, 24.0, 26.0, 28.0, 36.0, 48.0, 72.0] {
                                                let selected = !size_mixed && (self.dialogs.format.fmt_state.size - sz).abs() < 0.05;
                                                let lbl = format!("{}", sz as i32);
                                                if fmt_nav_row(ui, row_w, 21.0, selected, &lbl).clicked() {
                                                    self.dialogs.format.fmt_state.size = sz;
                                                    self.dialogs.format.fmt_touched.size = true;
                                                }
                                            }
                                        });
                                });
                            });
                        });

                        // 中部卡片：下划线 + 文字颜色 + 特殊效果
                        fmt_card_frame(pal)
                            .inner_margin(egui::Margin::symmetric(12, 7))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                egui::Grid::new("wps_fmt_font_extra").num_columns(2).spacing([8.0, 5.0]).show(ui, |ui| {
                                    crate::dlg_cell_label(ui, tr("下划线", "Underline"));
                                    let underline_mixed = (mixed.underline && !self.dialogs.format.fmt_touched.underline)
                                        || (mixed.double_underline && !self.dialogs.format.fmt_touched.double_underline)
                                        || (mixed.accounting_underline && !self.dialogs.format.fmt_touched.accounting_underline);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                        for (zh, en_lbl, single, double, accounting) in [
                                            ("无", "None", false, false, false),
                                            ("单下划线", "Single", true, false, false),
                                            ("双下划线", "Double", true, true, false),
                                            ("会计单下划线", "Single Accounting", true, false, true),
                                            ("会计双下划线", "Double Accounting", true, true, true),
                                        ] {
                                            if rich_edit_mode && (double || accounting) {
                                                continue;
                                            }
                                            let selected = !underline_mixed
                                                && self.dialogs.format.fmt_state.double_underline == double
                                                && self.dialogs.format.fmt_state.underline == single
                                                && self.dialogs.format.fmt_state.accounting_underline == accounting;
                                            if fmt_chip(ui, selected, tr(zh, en_lbl), false, 22.0, "").clicked() {
                                                self.dialogs.format.fmt_state.underline = single;
                                                self.dialogs.format.fmt_state.double_underline = double;
                                                self.dialogs.format.fmt_state.accounting_underline = accounting;
                                                self.dialogs.format.fmt_touched.accounting_underline = true;
                                                self.dialogs.format.fmt_touched.underline = true;
                                                self.dialogs.format.fmt_touched.double_underline = true;
                                            }
                                        }
                                    });
                                    ui.end_row();

                                    crate::dlg_cell_label(
                                        ui,
                                        if color_mixed {
                                            tr("文字颜色（混合）", "Color (Mixed)")
                                        } else {
                                            tr("文字颜色", "Font Color")
                                        },
                                    );
                                    ui.horizontal(|ui| {
                                        let rgb = self.dialogs.format.fmt_state.color;
                                        let recent = self.clipboard.recent_colors.clone();
                                        if let Some(c) = fmt_color_dropdown(
                                            ui,
                                            "fmt_font_color_dd",
                                            148.0,
                                            rgb,
                                            color_mixed,
                                            tr("自动（黑色）", "Automatic"),
                                            tr("自动（黑色）", "Automatic (Black)"),
                                            &recent,
                                        ) {
                                            self.dialogs.format.fmt_state.color = c;
                                            self.dialogs.format.fmt_touched.color = true;
                                        }
                                        if ui_kit::color_swatch_picker(
                                            ui,
                                            "fmt_font_custom_color",
                                            &mut self.dialogs.format.fmt_state.color,
                                            tr("自定义字体颜色", "Custom Font Color"),
                                        ) {
                                            self.dialogs.format.fmt_touched.color = true;
                                        }
                                        ui.add_space(2.0);
                                        for (zh, en_lbl, sw) in [
                                            ("黑色", "Black", [0, 0, 0]),
                                            ("深灰", "Dark Gray", [89, 89, 89]),
                                            ("红色", "Red", [192, 0, 0]),
                                            ("橙色", "Orange", [216, 59, 1]),
                                            ("绿色", "Green", [16, 124, 65]),
                                            ("蓝色", "Blue", [68, 114, 196]),
                                        ] {
                                            let label = tr(zh, en_lbl);
                                            let (r, resp) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::click());
                                            if resp.hovered() {
                                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                            }
                                            let selected = !color_mixed && self.dialogs.format.fmt_state.color == sw;
                                            let border = if selected || resp.has_focus() { pal.accent }
                                                else if resp.hovered() { pal.text_weak } else { pal.card_border };
                                            ui.painter().rect_stroke(r, 4.0, Stroke::new(if selected { 2.0 } else { 1.0_f32 }, border), egui::StrokeKind::Inside);
                                            ui.painter().rect_filled(r.shrink(3.0), 2.0, Color32::from_rgb(sw[0], sw[1], sw[2]));
                                            ui_kit::a11y_name(&resp, label, ui.is_enabled(), Some(selected));
                                            if resp.on_hover_text(label).clicked() {
                                                self.dialogs.format.fmt_state.color = sw;
                                                self.dialogs.format.fmt_touched.color = true;
                                            }
                                        }
                                    });
                                    ui.end_row();

                                    crate::dlg_cell_label(ui, tr("特殊效果", "Effects"));
                                    ui.horizontal_wrapped(|ui| {
                                        format_checkbox(
                                            ui,
                                            tr("删除线", "Strikethrough"),
                                            &mut self.dialogs.format.fmt_state.strikethrough,
                                            mixed.strikethrough,
                                            &mut self.dialogs.format.fmt_touched.strikethrough,
                                        );
                                        let mut is_sup = !vert_align_mixed && self.dialogs.format.fmt_state.vert_align == 1;
                                        if ui
                                            .add(
                                                egui::Checkbox::new(&mut is_sup, tr("上标 (X²)", "Superscript (X²)"))
                                                    .indeterminate(vert_align_mixed),
                                            )
                                            .changed()
                                        {
                                            self.dialogs.format.fmt_state.vert_align = if is_sup { 1 } else { 0 };
                                            self.dialogs.format.fmt_touched.vert_align = true;
                                        }
                                        let mut is_sub = !vert_align_mixed && self.dialogs.format.fmt_state.vert_align == 2;
                                        if ui
                                            .add(
                                                egui::Checkbox::new(&mut is_sub, tr("下标 (H₂O)", "Subscript (H₂O)"))
                                                    .indeterminate(vert_align_mixed),
                                            )
                                            .changed()
                                        {
                                            self.dialogs.format.fmt_state.vert_align = if is_sub { 2 } else { 0 };
                                            self.dialogs.format.fmt_touched.vert_align = true;
                                        }
                                    });
                                    ui.end_row();
                                });
                            });

                        // 底部实时字体预览卡片
                        let st = &self.dialogs.format.fmt_state;
                        let preview_bg = st
                            .fill
                            .filter(|_| !fill_mixed)
                            .map_or(pal.card_bg, |c| Color32::from_rgb(c[0], c[1], c[2]));
                        let sample_fg = if color_mixed {
                            pal.text
                        } else if st.color == [0, 0, 0] && st.fill.is_none() && pal.theme.is_dark() {
                            pal.text
                        } else {
                            Color32::from_rgb(st.color[0], st.color[1], st.color[2])
                        };
                        let base_sz = st.size.clamp(11.0, 22.0);
                        let eff_sz = if !vert_align_mixed && st.vert_align != 0 {
                            (base_sz * 0.72).max(9.0)
                        } else {
                            base_sz
                        };
                        let font_name_disp = if font_mixed {
                            tr("混合字体", "Mixed Fonts")
                        } else if st.font.is_empty() {
                            tr("默认字体", "Default Font")
                        } else {
                            st.font.as_str()
                        };
                        let size_disp = if size_mixed {
                            tr("混合字号", "Mixed Sizes").to_string()
                        } else {
                            format!("{} pt", st.size as i32)
                        };
                        let va_tag = if vert_align_mixed {
                            ""
                        } else if st.vert_align == 1 {
                            tr(" · 上标", " · Superscript")
                        } else if st.vert_align == 2 {
                            tr(" · 下标", " · Subscript")
                        } else {
                            ""
                        };
                        fmt_card_frame(pal)
                            .inner_margin(egui::Margin::symmetric(12, 7))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    fmt_section_title(ui, tr("预览", "Preview"));
                                    ui.label(egui::RichText::new(format!("· {font_name_disp} · {size_disp}{va_tag}")).size(ui_kit::T_SMALL).color(pal.text_weak));
                                });
                                ui.add_space(2.0);
                                let (pbox, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 34.0), Sense::hover());
                                ui.painter().rect(
                                    pbox,
                                    4.0,
                                    preview_bg,
                                    Stroke::new(1.0_f32, pal.card_border),
                                    egui::StrokeKind::Inside,
                                );
                                let mut job = egui::text::LayoutJob::default();
                                let preview_family = crate::resolved_family(&st.font, st.bold);
                                let fmt = egui::TextFormat {
                                    font_id: FontId::new(eff_sz, preview_family),
                                    color: sample_fg,
                                    italics: st.italic,
                                    underline: if st.underline {
                                        Stroke::new(1.0_f32, sample_fg)
                                    } else {
                                        Stroke::NONE
                                    },
                                    strikethrough: if st.strikethrough {
                                        Stroke::new(1.0_f32, sample_fg)
                                    } else {
                                        Stroke::NONE
                                    },
                                    valign: if vert_align_mixed {
                                        egui::Align::Center
                                    } else if st.vert_align == 1 {
                                        egui::Align::TOP
                                    } else if st.vert_align == 2 {
                                        egui::Align::BOTTOM
                                    } else {
                                        egui::Align::Center
                                    },
                                    ..Default::default()
                                };
                                job.append(tr("AaBbCc 1234 中文示例", "AaBbCcYyZz 1234.56"), 0.0, fmt);
                                let galley = ui.painter().layout_job(job);
                                let gx = pbox.left() + 10.0;
                                let gy = if !vert_align_mixed && st.vert_align == 1 {
                                    pbox.top() + 4.0
                                } else if !vert_align_mixed && st.vert_align == 2 {
                                    pbox.bottom() - galley.size().y - 4.0
                                } else {
                                    pbox.center().y - galley.size().y * 0.5
                                };
                                ui.painter().with_clip_rect(pbox.shrink(2.0)).galley(egui::pos2(gx, gy), galley.clone(), sample_fg);
                                if st.underline && st.double_underline {
                                    let uy = gy + galley.size().y + 1.0;
                                    let x1 = if st.accounting_underline { pbox.right() - 10.0 } else { gx + galley.size().x };
                                    ui.painter().line_segment(
                                        [egui::pos2(gx, uy), egui::pos2(x1, uy)],
                                        Stroke::new(1.0_f32, sample_fg),
                                    );
                                }
                            });
                    }
                    3 => self.format_borders_tab(ui),
                    4 => {
                        // 填充 / 图案页签：双卡片并排（左背景色板 + 自定义色，右 18 种图案 + 图案色 + 填充示例）
                        let recent = self.clipboard.recent_colors.clone();
                        let mut hovered_fill_preview: Option<Option<[u8; 3]>> = None;
                        let mut hovered_pattern_preview: Option<u8> = None;
                        ui.horizontal_top(|ui| {
                            ui.vertical(|ui| {
                                ui.set_width(286.0);
                                fmt_card_frame(pal)
                                    .inner_margin(egui::Margin::symmetric(12, 9))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.set_min_height(308.0);
                                        fmt_section_title(
                                        ui,
                                        if fill_mixed {
                                            tr("背景色（混合）", "Background Color (Mixed)")
                                        } else {
                                            tr("背景色", "Background Color")
                                        },
                                    );
                                    ui.add_space(4.0);
                                    let reset_resp = wps_chrome::palette_reset(
                                        ui,
                                        tr("无背景色", "No Color"),
                                        !fill_mixed && self.dialogs.format.fmt_state.fill.is_none(),
                                    );
                                    if reset_resp.hovered() {
                                        hovered_fill_preview = Some(None);
                                    }
                                    let mut clear = reset_resp.clicked();
                                    ui.add_space(4.0);
                                    let mut picked = None;
                                    let selected = if fill_mixed { None } else { self.dialogs.format.fmt_state.fill };
                                    let mut on_hover = |ev: wps_chrome::ColorPaletteHover| {
                                        hovered_fill_preview = Some(match ev {
                                            wps_chrome::ColorPaletteHover::Reset => None,
                                            wps_chrome::ColorPaletteHover::Color(rgb) => Some(rgb),
                                        });
                                    };
                                    wps_chrome::paint_wps_color_palette_with_hover(
                                        ui,
                                        selected,
                                        &recent,
                                        None,
                                        &mut clear,
                                        &mut picked,
                                        Some(&mut on_hover),
                                    );
                                    if clear {
                                        self.dialogs.format.fmt_state.fill = None;
                                        self.dialogs.format.fmt_touched.fill = true;
                                    }
                                    if let Some(rgb) = picked {
                                        self.dialogs.format.fmt_state.fill = Some(rgb);
                                        self.dialogs.format.fmt_touched.fill = true;
                                    }
                                    ui.add_space(6.0);
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(tr("自定义背景色：", "Custom color:"))
                                                .size(ui_kit::T_SMALL)
                                                .color(pal.text_weak),
                                        );
                                        let mut col = self.dialogs.format.fmt_state.fill.unwrap_or([255, 255, 255]);
                                        if ui_kit::color_swatch_picker(
                                            ui,
                                            "fmt_fill_custom_color",
                                            &mut col,
                                            tr("自定义背景色", "Custom Fill Color"),
                                        ) {
                                            self.dialogs.format.fmt_state.fill = Some(col);
                                            self.dialogs.format.fmt_touched.fill = true;
                                        }
                                        let hex_badge = if fill_mixed {
                                            tr("混合", "Mixed").to_owned()
                                        } else if let Some(c) = self.dialogs.format.fmt_state.fill {
                                            format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
                                        } else {
                                            tr("未填充", "None").to_owned()
                                        };
                                        ui.label(
                                            egui::RichText::new(hex_badge)
                                                .monospace()
                                                .size(11.0)
                                                .color(pal.text_muted),
                                        );
                                    });
                                });
                            });

                            ui.vertical(|ui| {
                                ui.set_width(ui.available_width());
                                fmt_card_frame(pal)
                                    .inner_margin(egui::Margin::symmetric(12, 9))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.set_min_height(308.0);
                                        fmt_section_title(
                                        ui,
                                        if pat_style_mixed {
                                            tr("图案样式（混合）", "Pattern Style (Mixed)")
                                        } else {
                                            tr("图案样式", "Pattern Style")
                                        },
                                    );
                                    ui.add_space(4.0);
                                    let cur_pat_color = self.dialogs.format.fmt_state.pattern_color;
                                    egui::Grid::new("wps_fmt_pattern_grid")
                                        .spacing([4.0, 4.0])
                                        .show(ui, |ui| {
                                            for idx in 0..=17u8 {
                                                let selected = !pat_style_mixed
                                                    && self.dialogs.format.fmt_state.pattern_style == idx;
                                                let (tile_rect, resp) =
                                                    ui.allocate_exact_size(Vec2::new(42.0, 24.0), Sense::click());
                                                if resp.hovered() {
                                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                                    hovered_pattern_preview = Some(idx);
                                                }
                                                let tip = if idx == 0 {
                                                    tr("无图案", "No Pattern")
                                                } else {
                                                    let entry = sheetcore::style_ext::PATTERN_STYLES[(idx - 1) as usize];
                                                    tr(entry.1, entry.2)
                                                };
                                                let inner = tile_rect.shrink(2.0);
                                                if idx == 0 {
                                                    ui.painter().rect_filled(inner, 2.5, pal.card_bg);
                                                    ui.painter().text(
                                                        inner.center(),
                                                        Align2::CENTER_CENTER,
                                                        tr("无", "None"),
                                                        FontId::proportional(11.0),
                                                        pal.text_weak,
                                                    );
                                                } else {
                                                    paint_pattern_preview(
                                                        ui.painter(),
                                                        inner,
                                                        None,
                                                        idx,
                                                        cur_pat_color,
                                                        pal,
                                                    );
                                                }
                                                let stroke = if selected {
                                                    Stroke::new(2.0_f32, pal.accent)
                                                } else if resp.hovered() {
                                                    Stroke::new(1.2_f32, pal.text_weak)
                                                } else {
                                                    Stroke::new(1.0_f32, pal.card_border)
                                                };
                                                ui.painter().rect_stroke(tile_rect, 4.0, stroke, egui::StrokeKind::Inside);
                                                ui_kit::a11y_name(&resp, tip, ui.is_enabled(), Some(selected));
                                                if resp.on_hover_text(tip).clicked() {
                                                    self.dialogs.format.fmt_state.pattern_style = idx;
                                                    self.dialogs.format.fmt_touched.pattern_style = true;
                                                }
                                                if (idx + 1) % 6 == 0 {
                                                    ui.end_row();
                                                }
                                            }
                                        });

                                    ui.add_space(8.0);
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(if pat_color_mixed {
                                                tr("图案颜色（混合）：", "Pattern Color (Mixed):")
                                            } else {
                                                tr("图案颜色：", "Pattern Color:")
                                            })
                                            .size(ui_kit::T_SMALL)
                                            .color(pal.text_weak),
                                        );
                                        let pcol = self.dialogs.format.fmt_state.pattern_color;
                                        if let Some(c) = fmt_color_dropdown(
                                            ui,
                                            "fmt_pat_color_dd",
                                            136.0,
                                            pcol,
                                            pat_color_mixed,
                                            tr("自动（黑色）", "Automatic"),
                                            tr("自动（黑色）", "Automatic (Black)"),
                                            &recent,
                                        ) {
                                            self.dialogs.format.fmt_state.pattern_color = c;
                                            self.dialogs.format.fmt_touched.pattern_color = true;
                                        }
                                        if ui_kit::color_swatch_picker(
                                            ui,
                                            "fmt_pattern_custom_color",
                                            &mut self.dialogs.format.fmt_state.pattern_color,
                                            tr("自定义图案颜色", "Custom Pattern Color"),
                                        ) {
                                            self.dialogs.format.fmt_touched.pattern_color = true;
                                        }
                                    });

                                    ui.add_space(10.0);
                                    fmt_section_title(ui, tr("填充示例", "Sample"));
                                    ui.add_space(4.0);
                                    let (sample_rect, _) =
                                        ui.allocate_exact_size(Vec2::new(ui.available_width(), 64.0), Sense::hover());
                                    let sample_fill = hovered_fill_preview.unwrap_or_else(|| {
                                        if fill_mixed { None } else { self.dialogs.format.fmt_state.fill }
                                    });
                                    let sample_pat = hovered_pattern_preview.unwrap_or_else(|| {
                                        if pat_style_mixed { 0 } else { self.dialogs.format.fmt_state.pattern_style }
                                    });
                                    paint_pattern_preview(
                                        ui.painter(),
                                        sample_rect.shrink(1.0),
                                        sample_fill,
                                        sample_pat,
                                        self.dialogs.format.fmt_state.pattern_color,
                                        pal,
                                    );
                                    ui.painter().rect_stroke(
                                        sample_rect,
                                        5.0,
                                        Stroke::new(1.0_f32, pal.card_border),
                                        egui::StrokeKind::Inside,
                                    );
                                });
                            });
                        });
                    }
                    _ => {
                        // 保护页签：双卡片结构（单元格属性选项卡片 + 工作表保护状态与指引卡片）
                        fmt_card_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            fmt_section_title(ui, tr("工作表保护选项", "Sheet Protection"));
                            ui.add_space(6.0);
                            ui.add_enabled_ui(!sheet_protected, |ui| {
                                format_checkbox(
                                    ui,
                                    tr("锁定", "Locked"),
                                    &mut self.dialogs.format.fmt_state.locked,
                                    locked_mixed,
                                    &mut self.dialogs.format.fmt_touched.locked,
                                );
                                ui.horizontal(|ui| {
                                    ui.add_space(22.0);
                                    ui.label(
                                        egui::RichText::new(tr(
                                            "工作表启用保护后，禁止修改该区域单元格的内容、公式与格式。",
                                            "Prevents editing cell contents, formulas, and formatting once sheet protection is enabled.",
                                        ))
                                        .size(ui_kit::T_SMALL)
                                        .color(pal.text_weak),
                                    );
                                });
                                ui.add_space(6.0);
                                format_checkbox(
                                    ui,
                                    tr("隐藏公式", "Hidden"),
                                    &mut self.dialogs.format.fmt_state.hidden,
                                    hidden_mixed,
                                    &mut self.dialogs.format.fmt_touched.hidden,
                                );
                                ui.horizontal(|ui| {
                                    ui.add_space(22.0);
                                    ui.label(
                                        egui::RichText::new(tr(
                                            "工作表启用保护后，编辑栏隐藏公式表达式，仅在网格内显示计算结果。",
                                            "Hides formulas in the formula bar once protected while still displaying calculated values.",
                                        ))
                                        .size(ui_kit::T_SMALL)
                                        .color(pal.text_weak),
                                    );
                                });
                            });
                            if sheet_protected {
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new(tr(
                                        "当前工作表已启用保护，需先撤销工作表保护后才可修改「锁定」或「隐藏公式」。",
                                        "Sheet protection is active. Unprotect the sheet before changing Locked or Hidden.",
                                    ))
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                                );
                            }
                        });

                        ui.add_space(8.0);
                        fmt_card_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                fmt_section_title(ui, tr("当前工作表状态", "Worksheet Status"));
                                ui.add_space(6.0);
                                let (badge_bg, badge_border, badge_fg, status_text) = if sheet_protected {
                                    (
                                        pal.accent_tint,
                                        pal.accent_border(),
                                        if pal.theme.is_dark() { pal.text } else { pal.accent },
                                        tr("已保护 · 以上设置已生效", "Protected · Settings Active"),
                                    )
                                } else {
                                    (
                                        pal.info_bg,
                                        pal.info_border(),
                                        pal.info_fg,
                                        tr("未保护 · 需启用保护后生效", "Unprotected · Enable Sheet Protection"),
                                    )
                                };
                                egui::Frame::NONE
                                    .fill(badge_bg)
                                    .stroke(Stroke::new(1.0_f32, badge_border))
                                    .corner_radius(10.0)
                                    .inner_margin(egui::Margin::symmetric(8, 3))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0;
                                            let (lrect, _) = ui.allocate_exact_size(Vec2::splat(13.0), Sense::hover());
                                            ui_kit::draw_padlock(ui.painter(), lrect, badge_fg);
                                            ui.label(
                                                egui::RichText::new(status_text)
                                                    .font(ui_kit::medium_in(ui.ctx(), ui_kit::T_SMALL))
                                                    .color(badge_fg),
                                            );
                                        });
                                    });
                            });
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(tr(
                                    "单元格默认处于锁定状态。如需开放部分区域供编辑，请先取消该区域的「锁定」，再通过「审阅 → 保护工作表」启用保护。",
                                    "Cells are locked by default. To keep specific ranges editable, clear Locked on those ranges first, then enable Review → Protect Sheet.",
                                ))
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                            );
                        });
                    }
                    }
                });

                let (ok, canc) = ui_kit::footer_ok_cancel(
                    ui,
                    tr("确定", "OK"),
                    true,
                    tr("取消", "Cancel"),
                );
                apply = ok;
                cancel = canc;
            });

        if apply {
            if rich_edit_mode {
                self.apply_inline_format_font_dialog();
            } else {
                self.apply_format_dialog();
            }
        } else if cancel || !open {
            self.cancel_format_dialog();
            if rich_edit_mode {
                self.restore_editor_focus_after_popup();
            }
        }
    }

    /// 一体化打印与出版工作室 (`Ctrl+P`)：委托至 `print_studio::draw_print_studio`
    pub(crate) fn draw_print_preview_wps(&mut self, ctx: &egui::Context) {
        self.draw_print_studio(ctx);
    }
}

#[cfg(test)]
mod m5p3a_tests {
    use super::*;

    fn find_row_y(out: &egui::FullOutput, label: &str) -> Option<f32> {
        out.shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text() == label => {
                let rect = Rect::from_min_size(t.pos, t.galley.size());
                s.clip_rect.contains(rect.center()).then_some(rect.center().y)
            }
            _ => None,
        })
    }

    /// Resolve the actual painted color of a substring on a specific option row,
    /// supporting both multi-section `LayoutJob` and separate `Shape::Text` pieces.
    fn painted_color_on_row(out: &egui::FullOutput, row_y: f32, needle: &str) -> Option<Color32> {
        fn scan(shape: &egui::Shape, clip: Rect, row_y: f32, needle: &str) -> Option<Color32> {
            match shape {
                egui::Shape::Text(t) => {
                    let rect = Rect::from_min_size(t.pos, t.galley.size());
                    if !clip.contains(rect.center()) || (rect.center().y - row_y).abs() > 4.0 {
                        return None;
                    }
                    for sec in &t.galley.job.sections {
                        let seg = &t.galley.job.text[sec.byte_range.clone()];
                        if seg.contains(needle) {
                            let col = if let Some(ov) = t.override_text_color {
                                ov
                            } else if sec.format.color != Color32::PLACEHOLDER {
                                sec.format.color
                            } else {
                                t.fallback_color
                            };
                            return Some(col);
                        }
                    }
                    None
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| scan(s, clip, row_y, needle)),
                _ => None,
            }
        }
        out.shapes
            .iter()
            .find_map(|cs| scan(&cs.shape, cs.clip_rect, row_y, needle))
    }

    #[test]
    fn m5p3a_990_percent_presets_render_independent_positive_and_negative_colors() {
        let _env = crate::test_env::TestEnv::new("m5p3a-990-percent-preview");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);

        let mut app = SheetApp::new_with_context(&ctx, None);
        app.open_format_dialog();
        app.dialogs.format.fmt_num_cat = 6; // Percentage
        app.dialogs.format.fmt_num_dec = 2;
        app.dialogs.format.fmt_num_sep = false;

        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1280.0, 800.0));
        for _ in 0..3 {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| app.draw_format_dialog_wps(ctx),
            );
        }
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| app.draw_format_dialog_wps(ctx),
        );

        let pal = crate::theme::palette();
        let pos_v = sheetcore::model::Value::Number(0.1234);
        let neg_v = sheetcore::model::Value::Number(-0.1234);

        // Preset 2: Red+ / Green-
        let code2 = sheetcore::number_format_catalog::build_percent_format(2, false, 2);
        let exp_pos2 = resolve_preview_color(sheetcore::style::format_color(&pos_v, &code2), pal);
        let exp_neg2 = resolve_preview_color(sheetcore::style::format_color(&neg_v, &code2), pal);
        assert_ne!(exp_pos2, exp_neg2, "Red+/Green- must have distinct positive and negative colors");

        let y2 = find_row_y(&out, "红涨绿跌（A 股习惯）").expect("preset 2 row visible");
        let got_pos2 = painted_color_on_row(&out, y2, "+12.34%");
        let got_neg2 = painted_color_on_row(&out, y2, "-12.34%");
        assert_eq!(got_pos2, Some(exp_pos2), "preset 2 positive preview color");
        assert_eq!(
            got_neg2,
            Some(exp_neg2),
            "preset 2 negative preview (-12.34%) must use green, not positive red"
        );

        // Preset 3: Green+ / Red-
        let code3 = sheetcore::number_format_catalog::build_percent_format(2, false, 3);
        let exp_pos3 = resolve_preview_color(sheetcore::style::format_color(&pos_v, &code3), pal);
        let exp_neg3 = resolve_preview_color(sheetcore::style::format_color(&neg_v, &code3), pal);
        assert_ne!(exp_pos3, exp_neg3, "Green+/Red- must have distinct positive and negative colors");

        let y3 = find_row_y(&out, "绿涨红跌（国际习惯）").expect("preset 3 row visible");
        let got_pos3 = painted_color_on_row(&out, y3, "+12.34%");
        let got_neg3 = painted_color_on_row(&out, y3, "-12.34%");
        assert_eq!(got_pos3, Some(exp_pos3), "preset 3 positive preview color");
        assert_eq!(
            got_neg3,
            Some(exp_neg3),
            "preset 3 negative preview (-12.34%) must use red, not positive green"
        );

        // Controls: presets 0 and 1 remain neutral text_weak.
        let y0 = find_row_y(&out, "常规百分比").expect("preset 0 row visible");
        assert_eq!(painted_color_on_row(&out, y0, "12.34%"), Some(pal.text_weak));
        assert_eq!(painted_color_on_row(&out, y0, "-12.34%"), Some(pal.text_weak));

        let y1 = find_row_y(&out, "显式正负号 (+ / -)").expect("preset 1 row visible");
        assert_eq!(painted_color_on_row(&out, y1, "+12.34%"), Some(pal.text_weak));
        assert_eq!(painted_color_on_row(&out, y1, "-12.34%"), Some(pal.text_weak));
    }
}
