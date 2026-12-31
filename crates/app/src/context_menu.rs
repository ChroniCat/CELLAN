//! Worksheet context menus for cells, headers, and sheet tabs.

use super::{
    ctx_menu_height, ctx_row_focusable, next_ctx_row, paint_fitted_label, theme, ui_icons, ui_kit,
    CtxAct, CtxKind, CtxRow, SheetApp, CTX_ROW_H, CTX_STRIP_H, CTX_W,
};
use crate::ctx_menu_ops::{CTX_STAT_STRIP_H, CtxInlineCount, HeadStatStrip};
use eframe::egui::{self, Align2, Color32, FontId, Key, Pos2, Rect, Sense, Stroke, Vec2};

const SPLIT_ARROW_W: f32 = 26.0;
const SPLIT_GAP: f32 = 4.0;
const SUBMENU_GRACE_SECS: f64 = 0.15;
const SUBMENU_GRACE_MAX_SECS: f64 = 0.45;
const COUNT_BOX_W: f32 = 46.0;
const COUNT_BOX_H: f32 = 20.0;
const MAX_INSERT_ROWS: u32 = 1_048_576;
const MAX_INSERT_COLS: u32 = 16_384;

#[derive(Clone, Debug, Default)]
struct InsertCountBuf {
    opened: u64,
    rows_text: String,
    rows_below_text: String,
    cols_text: String,
    cols_right_text: String,
    rows_edited: bool,
    rows_below_edited: bool,
    cols_edited: bool,
    cols_right_edited: bool,
    select_all_for: Option<egui::Id>,
}

impl InsertCountBuf {
    fn new(opened: u64, default_rows: u32, default_cols: u32) -> Self {
        let rows_s = default_rows.max(1).to_string();
        let cols_s = default_cols.max(1).to_string();
        Self {
            opened,
            rows_text: rows_s.clone(),
            rows_below_text: rows_s,
            cols_text: cols_s.clone(),
            cols_right_text: cols_s,
            rows_edited: false,
            rows_below_edited: false,
            cols_edited: false,
            cols_right_edited: false,
            select_all_for: None,
        }
    }

    fn text(&self, kind: CtxInlineCount) -> &str {
        match kind {
            CtxInlineCount::Rows => &self.rows_text,
            CtxInlineCount::RowsBelow => &self.rows_below_text,
            CtxInlineCount::Cols => &self.cols_text,
            CtxInlineCount::ColsRight => &self.cols_right_text,
        }
    }

    fn text_mut(&mut self, kind: CtxInlineCount) -> &mut String {
        match kind {
            CtxInlineCount::Rows => &mut self.rows_text,
            CtxInlineCount::RowsBelow => &mut self.rows_below_text,
            CtxInlineCount::Cols => &mut self.cols_text,
            CtxInlineCount::ColsRight => &mut self.cols_right_text,
        }
    }

    fn is_edited(&self, kind: CtxInlineCount) -> bool {
        match kind {
            CtxInlineCount::Rows => self.rows_edited,
            CtxInlineCount::RowsBelow => self.rows_below_edited,
            CtxInlineCount::Cols => self.cols_edited,
            CtxInlineCount::ColsRight => self.cols_right_edited,
        }
    }

    fn mark_edited(&mut self, kind: CtxInlineCount) {
        match kind {
            CtxInlineCount::Rows => self.rows_edited = true,
            CtxInlineCount::RowsBelow => self.rows_below_edited = true,
            CtxInlineCount::Cols => self.cols_edited = true,
            CtxInlineCount::ColsRight => self.cols_right_edited = true,
        }
    }

    fn max_for(kind: CtxInlineCount) -> u32 {
        match kind {
            CtxInlineCount::Rows | CtxInlineCount::RowsBelow => MAX_INSERT_ROWS,
            CtxInlineCount::Cols | CtxInlineCount::ColsRight => MAX_INSERT_COLS,
        }
    }

    fn parsed(&self, kind: CtxInlineCount) -> Option<u32> {
        parse_insert_count(self.text(kind), Self::max_for(kind))
    }

    fn step(&mut self, kind: CtxInlineCount, delta: i32) {
        let max_val = Self::max_for(kind);
        let cur = self.parsed(kind).unwrap_or(1) as i64;
        let next = (cur + delta as i64).clamp(1, max_val as i64) as u32;
        *self.text_mut(kind) = next.to_string();
        self.mark_edited(kind);
    }
}

fn count_input_id(menu_id: egui::Id, kind: CtxInlineCount) -> egui::Id {
    match kind {
        CtxInlineCount::Rows => menu_id.with("insert_rows_count"),
        CtxInlineCount::RowsBelow => menu_id.with("insert_rows_below_count"),
        CtxInlineCount::Cols => menu_id.with("insert_cols_count"),
        CtxInlineCount::ColsRight => menu_id.with("insert_cols_right_count"),
    }
}

fn sanitize_count_input(text: &mut String, kind: CtxInlineCount) {
    text.retain(|ch| !ch.is_control());
    let max_chars = match kind {
        CtxInlineCount::Rows | CtxInlineCount::RowsBelow => 12,
        CtxInlineCount::Cols | CtxInlineCount::ColsRight => 10,
    };
    if text.chars().count() > max_chars {
        let cut = text
            .char_indices()
            .nth(max_chars)
            .map_or(text.len(), |(i, _)| i);
        text.truncate(cut);
    }
}

fn parse_insert_count(text: &str, max_val: u32) -> Option<u32> {
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u32>().ok().filter(|&v| v >= 1 && v <= max_val)
}

fn invalid_count_hint(kind: CtxInlineCount) -> String {
    let max_val = InsertCountBuf::max_for(kind);
    if crate::i18n::is_en() {
        format!("Enter an integer between 1 and {max_val}")
    } else {
        format!("请输入 1–{max_val} 之间的整数")
    }
}

fn select_all_text_edit(ctx: &egui::Context, input_id: egui::Id, char_len: usize) {
    let mut st = egui::TextEdit::load_state(ctx, input_id).unwrap_or_default();
    st.cursor.set_char_range(Some(egui::text::CCursorRange::two(
        egui::text::CCursor::new(0),
        egui::text::CCursor::new(char_len),
    )));
    st.store(ctx, input_id);
}

fn resolve_insert_action(act: CtxAct, buf: &InsertCountBuf) -> Result<CtxAct, CtxInlineCount> {
    match act {
        CtxAct::InsertRows if buf.is_edited(CtxInlineCount::Rows) => buf
            .parsed(CtxInlineCount::Rows)
            .map(CtxAct::InsertRowsCount)
            .ok_or(CtxInlineCount::Rows),
        CtxAct::InsertRowsBelow if buf.is_edited(CtxInlineCount::RowsBelow) => buf
            .parsed(CtxInlineCount::RowsBelow)
            .map(CtxAct::InsertRowsBelowCount)
            .ok_or(CtxInlineCount::RowsBelow),
        CtxAct::InsertCols if buf.is_edited(CtxInlineCount::Cols) => buf
            .parsed(CtxInlineCount::Cols)
            .map(CtxAct::InsertColsCount)
            .ok_or(CtxInlineCount::Cols),
        CtxAct::InsertColsRight if buf.is_edited(CtxInlineCount::ColsRight) => buf
            .parsed(CtxInlineCount::ColsRight)
            .map(CtxAct::InsertColsRightCount)
            .ok_or(CtxInlineCount::ColsRight),
        other => Ok(other),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RowPart {
    Full,
    SplitMain,
    SplitArrow,
}

#[derive(Clone, Copy, Debug)]
struct SubmenuGrace {
    opened: u64,
    row: usize,
    part: RowPart,
    started: f64,
    last_move: f64,
}

fn moving_toward_submenu(delta: Vec2, pos: Option<Pos2>, sub_rect: Option<Rect>) -> bool {
    let (Some(pos), Some(sub)) = (pos, sub_rect) else {
        return false;
    };
    if delta.x.abs() < 0.25 {
        return false;
    }
    if sub.left() >= pos.x {
        delta.x > 0.0
    } else if sub.right() <= pos.x {
        delta.x < 0.0
    } else {
        false
    }
}

#[derive(Default)]
struct MenuResponse {
    rows: Vec<Rect>,
    pointed: Option<(usize, RowPart)>,
    clicked: Option<(usize, RowPart)>,
    paste: Option<CtxAct>,
    stat_copy: Option<CtxAct>,
    submitted_count: Option<CtxInlineCount>,
}

fn split_zones(r: Rect) -> (Rect, Rect, f32, Rect, Rect) {
    let bg = r.shrink2(Vec2::new(4.0, 1.0));
    let arrow_bg = Rect::from_min_max(Pos2::new(bg.right() - SPLIT_ARROW_W, bg.top()), bg.max);
    let divider_x = arrow_bg.left() - SPLIT_GAP * 0.5;
    let main_bg = Rect::from_min_max(bg.min, Pos2::new(arrow_bg.left() - SPLIT_GAP, bg.bottom()));
    let main_hit = Rect::from_min_max(r.min, Pos2::new(divider_x, r.bottom()));
    let arrow_hit = Rect::from_min_max(Pos2::new(divider_x, r.top()), r.max);
    (main_bg, arrow_bg, divider_x, main_hit, arrow_hit)
}

fn bounded_panel(anchor: Pos2, size: Vec2, bounds: Rect) -> Rect {
    let size = size.min(bounds.size());
    Rect::from_min_size(anchor.clamp(bounds.min, bounds.max - size), size)
}

fn child_width(rows: &[CtxRow]) -> f32 {
    if rows.iter().any(|row| {
        matches!(
            row.act,
            Some(CtxAct::HeadStatFormula(_, _) | CtxAct::HeadCopyStat { .. })
        )
    }) {
        264.0
    } else if rows.iter().any(|row| row.inline_count.is_some()) {
        232.0
    } else if rows.iter().any(|row| !row.shortcut.is_empty()) {
        220.0
    } else if rows.iter().any(|row| row.icon.is_some()) {
        208.0
    } else {
        184.0
    }
}

fn first_focusable(rows: &[CtxRow]) -> usize {
    next_ctx_row(rows, rows.len().saturating_sub(1), 1).unwrap_or(0)
}

fn opens_left(parent: Rect, bounds: Rect, width: f32) -> bool {
    let right = bounds.right() - parent.right();
    right < width && parent.left() - bounds.left() > right
}

fn paste_strip(ui: &mut egui::Ui, rect: Rect, enabled: bool) -> Option<CtxAct> {
    use ui_icons::Icon;
    let pal = theme::palette();
    let tools = [
        (CtxAct::Paste, Icon::Paste, crate::i18n::pick("全部粘贴", "Paste")),
        (
            CtxAct::PasteValues,
            Icon::PasteValues123,
            crate::i18n::pick("仅粘贴数值 (123)", "Paste Values (123)"),
        ),
        (
            CtxAct::PasteValuesVisible,
            Icon::PasteValuesVisible,
            crate::i18n::pick("粘贴值到可见单元格", "Paste Values to Visible Cells"),
        ),
        (CtxAct::PasteFormulas, Icon::Fx, crate::i18n::pick("仅粘贴公式", "Formulas Only")),
        (
            CtxAct::PasteTranspose,
            Icon::Transpose,
            crate::i18n::pick("转置粘贴 (行列互换)", "Transpose"),
        ),
        (CtxAct::PasteFormats, Icon::Brush, crate::i18n::pick("仅粘贴格式", "Formatting Only")),
        (CtxAct::PasteAsPicture, Icon::PastePic, crate::i18n::pick("粘贴为图片", "Paste as Picture")),
    ];
    let header_color = if enabled {
        pal.text_weak
    } else {
        pal.text_muted
    };
    ui.painter().text(
        Pos2::new(rect.left() + 10.0, rect.top() + 9.0),
        Align2::LEFT_CENTER,
        crate::i18n::pick("粘贴选项", "Paste Options"),
        FontId::proportional(11.0),
        header_color,
    );
    let strip = Rect::from_min_max(
        Pos2::new(rect.left() + 6.0, rect.top() + 18.0),
        Pos2::new(rect.right() - 6.0, rect.bottom() - 2.0),
    );
    ui.painter().rect_filled(strip, 4.0, pal.header_bg);
    let slot = strip.width() / tools.len() as f32;
    for (idx, (action, icon, label)) in tools.into_iter().enumerate() {
        let hit = Rect::from_min_size(
            strip.min + Vec2::new(idx as f32 * slot, 0.0),
            Vec2::new(slot, strip.height()),
        );
        let resp = ui.interact(
            hit,
            ui.id().with(("paste", idx)),
            if enabled {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("paste_hov"), enabled && resp.hovered());
        let pbg = if enabled && resp.is_pointer_button_down_on() {
            pal.pressed
        } else {
            ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hov_t)
        };
        if pbg != Color32::TRANSPARENT {
            ui.painter().rect_filled(hit.shrink(1.0), 3.0, pbg);
        }
        let glyph = Rect::from_center_size(hit.center(), Vec2::splat(16.0));
        if enabled {
            ui_icons::draw_excel(ui.painter(), glyph, icon, pal.text, true);
        } else {
            ui_icons::draw_mono(ui.painter(), glyph, icon, pal.text_muted);
        }
        ui_kit::a11y_name(&resp, label, enabled, None);
        ui_kit::focus_ring(ui, &resp, hit.shrink(1.0), 3.0);
        if resp.on_hover_text(label).clicked() && enabled {
            return Some(action);
        }
    }
    None
}

fn head_stat_strip_ui(ui: &mut egui::Ui, rect: Rect, strip: &HeadStatStrip) -> Option<CtxAct> {
    let pal = theme::palette();
    let header_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 6.0, rect.top() + 1.0),
        Pos2::new(rect.right() - 6.0, rect.top() + 17.0),
    );
    let hdr_resp = ui.interact(header_rect, ui.id().with("head_stat_hdr"), Sense::click());
    if hdr_resp.hovered() {
        ui.painter().rect_filled(header_rect, 3.0, pal.hover);
    }
    let hdr_label_rect = Rect::from_min_max(
        Pos2::new(header_rect.left() + 4.0, header_rect.top()),
        Pos2::new(header_rect.right() - 4.0, header_rect.bottom()),
    );
    paint_fitted_label(
        ui.painter(),
        hdr_label_rect,
        &strip.header_text,
        FontId::proportional(11.0),
        if hdr_resp.hovered() { pal.text } else { pal.text_weak },
    );
    let hdr_tip = crate::i18n::pick(
        "单击复制已选数量",
        "Click to copy selected count",
    );
    ui_kit::a11y_name(&hdr_resp, &strip.header_text, true, None);
    if hdr_resp.on_hover_text(hdr_tip).clicked() {
        return Some(CtxAct::HeadCopyStat {
            is_col: strip.is_col,
            bit: 0,
        });
    }

    let box_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 6.0, rect.top() + 19.0),
        Pos2::new(rect.right() - 6.0, rect.bottom() - 2.0),
    );
    ui.painter().rect_filled(box_rect, 4.0, pal.header_bg);

    if strip.calculating {
        ui.painter().text(
            box_rect.center(),
            Align2::CENTER_CENTER,
            crate::i18n::pick("正在统计选中区域…", "Calculating selection stats…"),
            FontId::proportional(11.0),
            pal.text_weak,
        );
        return None;
    }
    if strip.chips.is_empty() {
        ui.painter().text(
            box_rect.center(),
            Align2::CENTER_CENTER,
            crate::i18n::pick("所选区域暂无数据", "No data in selection"),
            FontId::proportional(11.0),
            pal.text_muted,
        );
        return None;
    }

    let slot_w = box_rect.width() / strip.chips.len() as f32;
    for (idx, (lbl, display, raw, act)) in strip.chips.iter().enumerate() {
        let chip = Rect::from_min_size(
            box_rect.min + Vec2::new(idx as f32 * slot_w, 0.0),
            Vec2::new(slot_w, box_rect.height()),
        );
        let resp = ui.interact(chip, ui.id().with(("head_stat_chip", idx)), Sense::click());
        let hov_t = ui_kit::anim_hover(ui.ctx(), resp.id.with("chip_hov"), resp.hovered());
        let bg = if resp.is_pointer_button_down_on() {
            pal.pressed
        } else {
            ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hov_t)
        };
        if bg != Color32::TRANSPARENT {
            ui.painter().rect_filled(chip.shrink(1.0), 3.0, bg);
        }
        let short_lbl = match lbl.as_str() {
            "平均值" => "均值",
            "Average" => "Avg",
            other => other,
        };
        let text = format!("{short_lbl}:{display}");
        paint_fitted_label(
            ui.painter(),
            chip.shrink2(Vec2::new(4.0, 0.0)),
            &text,
            FontId::proportional(11.0),
            if resp.hovered() { pal.accent } else { pal.text },
        );
        let tip = if crate::i18n::is_en() {
            format!("{lbl}: {display}\nClick to copy {raw}")
        } else {
            format!("{lbl}：{display}\n单击复制原值 {raw}")
        };
        ui_kit::a11y_name(&resp, &format!("{lbl}: {display}"), true, None);
        ui_kit::focus_ring(ui, &resp, chip.shrink(1.0), 3.0);
        if resp.on_hover_text(tip).clicked() {
            return Some(*act);
        }
    }
    None
}

struct MenuPanel<'a> {
    id: egui::Id,
    menu_id: egui::Id,
    rect: Rect,
    opened: u64,
    rows: &'a [CtxRow],
    selected: Option<usize>,
    open_child: Option<usize>,
    reveal: bool,
    child: bool,
    tab_color: Option<[u8; 3]>,
    count_buf: &'a mut InsertCountBuf,
}

impl MenuPanel<'_> {
    fn show(mut self, ctx: &egui::Context) -> MenuResponse {
        let mut result = MenuResponse::default();
        let enter = ui_kit::anim_enter(ctx, self.id.with(self.opened));
        let draw_pos = self.rect.min + Vec2::new(0.0, (1.0 - enter) * 3.0);
        egui::Area::new(self.id)
            .order(egui::Order::Foreground)
            .movable(false)
            .constrain(false)
            .fixed_pos(draw_pos)
            .default_size(self.rect.size())
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(self.rect.size(), Sense::hover());
                let frame = ui_kit::popup_frame(ui.style()).inner_margin(0);
                ui.painter()
                    .add(frame.paint(rect.shrink(frame.stroke.width)));
                let inner = rect.shrink2(Vec2::new(1.0, 4.0));
                let mut body = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(inner)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                );
                body.spacing_mut().item_spacing.y = 0.0;
                let mut scroll = egui::ScrollArea::vertical()
                    .max_height(inner.height())
                    .min_scrolled_height(0.0)
                    .auto_shrink([false, true]);
                let session_id = self.id.with("scroll_session");
                let fresh = ctx.data_mut(|data| {
                    let fresh = data.get_temp::<u64>(session_id) != Some(self.opened);
                    if fresh {
                        data.insert_temp(session_id, self.opened);
                    }
                    fresh
                });
                if fresh {
                    scroll = scroll.vertical_scroll_offset(0.0);
                }
                scroll.show(&mut body, |ui| self.paint_rows(ui, &mut result));
            });
        result
    }
    fn paint_rows(&mut self, ui: &mut egui::Ui, result: &mut MenuResponse) {
        let pal = theme::palette();
        let pointer_moved = ui.input(|i| i.pointer.delta() != Vec2::ZERO);
        let any_icon_or_color = self
            .rows
            .iter()
            .any(|row| row.icon.is_some() || matches!(row.act, Some(CtxAct::TabColor(_))));
        let inset = if self.child && !any_icon_or_color {
            12.0
        } else {
            36.0
        };
        let ppp = ui.ctx().pixels_per_point();
        let screen_bounds = ui.ctx().screen_rect().shrink(4.0);
        for (idx, row) in self.rows.iter().enumerate() {
            let height = if row.is_sep() {
                8.0
            } else if row.strip {
                CTX_STRIP_H
            } else if row.stat_strip.is_some() {
                CTX_STAT_STRIP_H
            } else {
                CTX_ROW_H
            };
            let (id, r) = ui.allocate_space(Vec2::new(ui.available_width(), height));
            result.rows.push(r);
            if self.reveal && self.selected == Some(idx) {
                ui.scroll_to_rect_animation(r, None, egui::style::ScrollAnimation::none());
            }
            if row.is_sep() {
                let c = r.center().y;
                ui.painter().line_segment(
                    [
                        egui::pos2(r.left() + 10.0, c),
                        egui::pos2(r.right() - 10.0, c),
                    ],
                    Stroke::new(1.0 / ppp, pal.card_border),
                );
                continue;
            }
            if row.strip {
                result.paste = paste_strip(ui, r, row.enabled);
                continue;
            }
            if let Some(stat_strip) = row.stat_strip.as_ref() {
                if let Some(act) = head_stat_strip_ui(ui, r, stat_strip) {
                    result.stat_copy = Some(act);
                }
                continue;
            }
            let fg = if row.enabled {
                pal.text
            } else {
                pal.text_muted
            };
            let secondary = if row.enabled {
                pal.text_weak
            } else {
                pal.text_muted
            };
            let glyph =
                Rect::from_center_size(r.left_center() + Vec2::new(20.0, 0.0), Vec2::splat(16.0));
            let sense = if row.enabled {
                Sense::click()
            } else {
                Sense::hover()
            };

            if row.is_split() {
                let (main_bg, arrow_bg, divider_x, main_hit, arrow_hit) = split_zones(r);
                let main_resp = ui.interact(main_hit, id.with("split_main"), sense);
                let arrow_resp = ui.interact(arrow_hit, id.with("split_arrow"), sense);
                if pointer_moved {
                    if arrow_resp.hovered() {
                        result.pointed = Some((idx, RowPart::SplitArrow));
                    } else if main_resp.hovered() {
                        result.pointed = Some((idx, RowPart::SplitMain));
                    }
                }
                if row.enabled {
                    if arrow_resp.clicked() {
                        result.clicked = Some((idx, RowPart::SplitArrow));
                    } else if main_resp.clicked() {
                        result.clicked = Some((idx, RowPart::SplitMain));
                    }
                }
                let arrow_open = self.open_child == Some(idx);
                let arrow_on = row.enabled && (arrow_resp.hovered() || arrow_open);
                let main_on = row.enabled
                    && (main_resp.hovered()
                        || (self.selected == Some(idx) && !arrow_open && !arrow_resp.hovered()));
                let row_active = main_on || arrow_on;
                let main_hov = ui_kit::anim_hover(ui.ctx(), id.with("split_main_hov"), main_on);
                let main_fill = if row.enabled && main_resp.is_pointer_button_down_on() {
                    pal.pressed
                } else {
                    ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, main_hov)
                };
                if main_fill != Color32::TRANSPARENT {
                    ui.painter().rect_filled(main_bg, 4.0, main_fill);
                }
                let arrow_hov = ui_kit::anim_hover(ui.ctx(), id.with("split_arrow_hov"), arrow_on);
                let arrow_idle = if row.enabled {
                    ui_kit::lerp_color(Color32::TRANSPARENT, pal.header_bg, 0.6)
                } else {
                    Color32::TRANSPARENT
                };
                let arrow_fill = if row.enabled && arrow_resp.is_pointer_button_down_on() {
                    pal.pressed
                } else {
                    ui_kit::lerp_color(arrow_idle, pal.hover, arrow_hov)
                };
                let arrow_stroke = if arrow_open {
                    Stroke::new(1.0_f32, pal.accent)
                } else if arrow_on || main_on {
                    Stroke::new(1.0_f32, pal.card_border)
                } else {
                    Stroke::NONE
                };
                if arrow_fill != Color32::TRANSPARENT || arrow_stroke != Stroke::NONE {
                    ui.painter().rect(
                        arrow_bg,
                        4.0,
                        arrow_fill,
                        arrow_stroke,
                        egui::StrokeKind::Inside,
                    );
                }
                let div_color = if !row.enabled {
                    pal.card_border
                } else if row_active {
                    pal.text_weak
                } else {
                    ui_kit::lerp_color(pal.card_border, pal.text_weak, 0.55)
                };
                ui.painter().line_segment(
                    [
                        Pos2::new(divider_x, r.center().y - 8.5),
                        Pos2::new(divider_x, r.center().y + 8.5),
                    ],
                    Stroke::new(1.0_f32, div_color),
                );
                if let Some(icon) = row.icon {
                    if row.enabled {
                        ui_icons::draw_excel(ui.painter(), glyph, icon, fg, true);
                    } else {
                        ui_icons::draw_mono(ui.painter(), glyph, icon, fg);
                    }
                }
                let mut label = Rect::from_min_max(
                    Pos2::new(r.left() + inset, r.top()),
                    Pos2::new(main_bg.right() - 10.0, r.bottom()),
                );
                if row.checked {
                    let c = Pos2::new(main_bg.right() - 11.0, r.center().y);
                    ui_kit::paint_check(ui.painter(), c, 10.0, pal.accent);
                    label.max.x -= 15.0;
                }
                if !row.shortcut.is_empty() {
                    let hint = ui.painter().text(
                        label.right_center(),
                        Align2::RIGHT_CENTER,
                        row.shortcut,
                        FontId::proportional(11.0),
                        secondary,
                    );
                    label.max.x = hint.left() - 8.0;
                }
                paint_fitted_label(
                    ui.painter(),
                    label,
                    row.label.as_ref(),
                    FontId::proportional(12.0),
                    fg,
                );
                let caret_col = if arrow_open {
                    pal.accent
                } else if arrow_on {
                    fg
                } else {
                    secondary
                };
                let c = arrow_bg.center();
                if opens_left(self.rect, screen_bounds, child_width(&row.children)) {
                    ui_kit::caret_left(ui, c, caret_col);
                } else {
                    ui_kit::caret_right(ui, c, caret_col);
                }
                if ui_kit::is_accesskit_active(ui.ctx()) {
                    let _ = ui.ctx().accesskit_node_builder(main_resp.id, |node| {
                        node.set_role(egui::accesskit::Role::MenuItem);
                        node.set_label(row.label.as_ref());
                        if !row.shortcut.is_empty() {
                            node.set_keyboard_shortcut(row.shortcut);
                        }
                        if !row.enabled {
                            node.set_disabled();
                        }
                    });
                    let _ = ui.ctx().accesskit_node_builder(arrow_resp.id, |node| {
                        node.set_role(egui::accesskit::Role::MenuItem);
                        let opt_lbl = if crate::i18n::is_en() {
                            format!("{} options", row.label)
                        } else {
                            format!("{} 选项", row.label)
                        };
                        node.set_label(opt_lbl);
                        node.set_has_popup(egui::accesskit::HasPopup::Menu);
                        if !row.enabled {
                            node.set_disabled();
                        }
                    });
                }
                continue;
            }

            if let Some(count_kind) = row.inline_count {
                let unit = match count_kind {
                    CtxInlineCount::Rows | CtxInlineCount::RowsBelow => {
                        crate::i18n::pick("行", "rows")
                    }
                    CtxInlineCount::Cols | CtxInlineCount::ColsRight => {
                        crate::i18n::pick("列", "cols")
                    }
                };
                let unit_font = FontId::proportional(11.0);
                let unit_galley = ui
                    .painter()
                    .layout_no_wrap(unit.to_string(), unit_font, secondary);
                let unit_w = unit_galley.size().x;
                let unit_right = r.right() - 10.0;
                let unit_left = unit_right - unit_w;
                let box_right = unit_left - 5.0;
                let box_left = (box_right - COUNT_BOX_W).max(r.left() + inset + 32.0);
                let box_w = (box_right - box_left).max(32.0);
                let box_rect = Rect::from_center_size(
                    Pos2::new(box_left + box_w * 0.5, r.center().y),
                    Vec2::new(box_w, COUNT_BOX_H),
                );
                let main_hit = Rect::from_min_max(
                    r.min,
                    Pos2::new((box_rect.left() - 3.0).max(r.left() + 1.0), r.bottom()),
                );
                let unit_hit = Rect::from_min_max(
                    Pos2::new((box_rect.right() + 2.0).min(r.right() - 1.0), r.top()),
                    r.max,
                );
                let main_resp = ui.interact(main_hit, id.with("count_main"), sense);
                let unit_resp = ui.interact(unit_hit, id.with("count_unit"), sense);
                let input_id = count_input_id(self.menu_id, count_kind);
                let input_focused = ui.ctx().memory(|m| m.has_focus(input_id));
                let box_hovered = ui.rect_contains_pointer(box_rect);
                if pointer_moved && (main_resp.hovered() || unit_resp.hovered() || box_hovered) {
                    result.pointed = Some((idx, RowPart::Full));
                }
                if row.enabled && (main_resp.clicked() || unit_resp.clicked()) {
                    result.clicked = Some((idx, RowPart::Full));
                }
                let selected = self.selected == Some(idx)
                    || input_focused
                    || (row.enabled
                        && (main_resp.hovered() || unit_resp.hovered() || box_hovered)
                        && pointer_moved);
                let row_hov = ui_kit::anim_hover(ui.ctx(), id.with("ctx_sel"), selected);
                let row_bg = if row.enabled
                    && (main_resp.is_pointer_button_down_on()
                        || unit_resp.is_pointer_button_down_on())
                {
                    pal.pressed
                } else {
                    ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, row_hov)
                };
                if row_bg != Color32::TRANSPARENT {
                    ui.painter()
                        .rect_filled(r.shrink2(Vec2::new(4.0, 1.0)), 4.0, row_bg);
                }
                if let Some(icon) = row.icon {
                    if row.enabled {
                        ui_icons::draw_excel(ui.painter(), glyph, icon, fg, true);
                    } else {
                        ui_icons::draw_mono(ui.painter(), glyph, icon, fg);
                    }
                }
                let label = Rect::from_min_max(
                    Pos2::new(r.left() + inset, r.top()),
                    Pos2::new((box_rect.left() - 8.0).max(r.left() + inset + 12.0), r.bottom()),
                );
                paint_fitted_label(
                    ui.painter(),
                    label,
                    row.label.as_ref(),
                    FontId::proportional(12.0),
                    fg,
                );
                let unit_pos = Align2::RIGHT_CENTER
                    .anchor_size(Pos2::new(unit_right, r.center().y), unit_galley.size())
                    .min;
                ui.painter().galley(unit_pos, unit_galley, secondary);

                let count_valid = self.count_buf.parsed(count_kind).is_some();
                let box_fill = if row.enabled {
                    pal.dialog_bg
                } else {
                    pal.surface_subtle()
                };
                let box_stroke = if row.enabled && !count_valid {
                    Stroke::new(1.5_f32, pal.err_fg)
                } else if input_focused {
                    Stroke::new(1.5_f32, pal.accent)
                } else if row.enabled && box_hovered {
                    Stroke::new(1.0_f32, pal.text_weak)
                } else {
                    Stroke::new(1.0_f32, pal.card_border)
                };
                ui.painter().rect(
                    box_rect,
                    4.0,
                    box_fill,
                    box_stroke,
                    egui::StrokeKind::Inside,
                );

                if row.enabled {
                    let edit_rect = box_rect.shrink2(Vec2::new(4.0, 1.0));
                    let mut child_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(edit_rect)
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    child_ui.spacing_mut().interact_size = Vec2::ZERO;
                    let text = self.count_buf.text_mut(count_kind);
                    let te = ui_kit::singleline_edit_with_id(&mut child_ui, input_id, text, |edit| {
                        edit.frame(false)
                        .margin(egui::Margin::ZERO)
                        .horizontal_align(egui::Align::Center)
                        .vertical_align(egui::Align::Center)
                        .font(FontId::proportional(12.0))
                        .hint_text("1")
                        .desired_width(edit_rect.width())
                    });
                    sanitize_count_input(text, count_kind);
                    let len = text.chars().count();
                    if te.changed() {
                        self.count_buf.mark_edited(count_kind);
                    }
                    if te.gained_focus() {
                        select_all_text_edit(ui.ctx(), input_id, len);
                        self.count_buf.select_all_for = Some(input_id);
                    } else if self.count_buf.select_all_for == Some(input_id) {
                        if te.changed() {
                            self.count_buf.select_all_for = None;
                        } else if ui.input(|i| i.pointer.primary_released()) {
                            select_all_text_edit(ui.ctx(), input_id, len);
                            self.count_buf.select_all_for = None;
                        }
                    }
                    if ui_kit::text_edit_enter_submitted(ui, &te) {
                        result.submitted_count = Some(count_kind);
                    }
                    let te = if !count_valid {
                        te.on_hover_text(invalid_count_hint(count_kind))
                    } else {
                        te
                    };
                    let count_a11y = match count_kind {
                        CtxInlineCount::Rows => crate::i18n::pick("在上方插入行数", "Rows to insert above"),
                        CtxInlineCount::RowsBelow => crate::i18n::pick("在下方插入行数", "Rows to insert below"),
                        CtxInlineCount::Cols => crate::i18n::pick("在左侧插入列数", "Columns to insert left"),
                        CtxInlineCount::ColsRight => crate::i18n::pick("在右侧插入列数", "Columns to insert right"),
                    };
                    let _ = te.ctx.accesskit_node_builder(te.id, |node| node.set_label(count_a11y));
                } else {
                    ui.painter().text(
                        box_rect.center(),
                        Align2::CENTER_CENTER,
                        self.count_buf.text(count_kind),
                        FontId::proportional(12.0),
                        pal.text_muted,
                    );
                }

                if ui_kit::is_accesskit_active(ui.ctx()) {
                    let _ = ui.ctx().accesskit_node_builder(main_resp.id, |node| {
                        node.set_role(egui::accesskit::Role::MenuItem);
                        node.set_label(row.label.as_ref());
                        if !row.enabled {
                            node.set_disabled();
                        }
                    });
                }
                continue;
            }

            let resp = ui.interact(r, id, sense);
            if resp.hovered() && pointer_moved {
                result.pointed = Some((idx, RowPart::Full));
            }
            if row.enabled && resp.clicked() {
                result.clicked = Some((idx, RowPart::Full));
            }
            let selected =
                self.selected == Some(idx) || (row.enabled && resp.hovered() && pointer_moved);
            let row_hov = ui_kit::anim_hover(ui.ctx(), id.with("ctx_sel"), selected);
            let row_bg = if row.enabled && resp.is_pointer_button_down_on() {
                pal.pressed
            } else {
                ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, row_hov)
            };
            if row_bg != Color32::TRANSPARENT {
                ui.painter()
                    .rect_filled(r.shrink2(Vec2::new(4.0, 1.0)), 4.0, row_bg);
            }
            if let Some(icon) = row.icon {
                if row.enabled {
                    ui_icons::draw_excel(ui.painter(), glyph, icon, fg, true);
                } else {
                    ui_icons::draw_mono(ui.painter(), glyph, icon, fg);
                }
            }
            let color_item = matches!(row.act, Some(CtxAct::TabColor(_)));
            let checked = row.checked
                || matches!(row.act, Some(CtxAct::TabColor(color)) if self.tab_color == color);
            if color_item {
                let swatch = glyph.shrink(1.0);
                let fill = row
                    .swatch
                    .map_or(pal.dialog_bg, |[r, g, b]| Color32::from_rgb(r, g, b));
                ui.painter().rect(
                    swatch,
                    2.0,
                    fill,
                    Stroke::new(1.0_f32, pal.text_muted),
                    egui::StrokeKind::Inside,
                );
                if row.swatch.is_none() {
                    let mark = swatch.shrink(2.0);
                    ui.painter().line_segment(
                        [mark.left_bottom(), mark.right_top()],
                        Stroke::new(1.3_f32, pal.text_weak),
                    );
                }
            }
            let mut label = r.shrink2(Vec2::new(12.0, 0.0));
            label.min.x = r.left() + inset;
            if !row.children.is_empty() {
                let c = r.right_center() - Vec2::new(16.0, 0.0);
                if opens_left(self.rect, screen_bounds, child_width(&row.children)) {
                    ui_kit::caret_left(ui, c, secondary);
                } else {
                    ui_kit::caret_right(ui, c, secondary);
                }
                label.max.x -= 16.0;
            } else if checked {
                let c = r.right_center() - Vec2::new(15.0, 0.0);
                ui_kit::paint_check(ui.painter(), c, 10.0, pal.accent);
                label.max.x -= 15.0;
            }
            if !row.shortcut.is_empty() {
                let hint = ui.painter().text(
                    label.right_center(),
                    Align2::RIGHT_CENTER,
                    row.shortcut,
                    FontId::proportional(11.0),
                    secondary,
                );
                label.max.x = hint.left() - 8.0;
            }
            paint_fitted_label(
                ui.painter(),
                label,
                row.label.as_ref(),
                FontId::proportional(12.0),
                fg,
            );
            if ui_kit::is_accesskit_active(ui.ctx()) {
                let _ = ui.ctx().accesskit_node_builder(resp.id, |node| {
                    node.set_role(egui::accesskit::Role::MenuItem);
                    node.set_label(row.label.as_ref());
                    if !row.shortcut.is_empty() {
                        node.set_keyboard_shortcut(row.shortcut);
                    }
                    if !row.enabled {
                        node.set_disabled();
                    }
                    if !row.children.is_empty() {
                        node.set_has_popup(egui::accesskit::HasPopup::Menu);
                    }
                    if color_item || row.checked {
                        node.set_selected(checked);
                    }
                });
            }
        }
    }
}

pub(crate) struct GridMenuTarget {
    opened: u64,
    target: crate::sheet_edit_target::SheetEditTarget,
    selection: crate::clipboard::PasteSelectionStamp,
}

impl SheetApp {
    pub(super) fn open_grid_context_menu(&mut self, menu: crate::CtxMenuState) {
        let binding = GridMenuTarget {
            opened: menu.frame,
            target: crate::sheet_edit_target::SheetEditTarget::current(self, self.sel),
            selection: self.paste_selection_stamp(),
        };
        self.interaction.grid_menu_target = Some(binding);
        self.interaction.ctx_menu = Some(menu);
    }

    pub(super) fn ctx_menu_window(&mut self, ctx: &egui::Context) {
        self.interaction.ctx_rects.clear();
        let id = egui::Id::new("worksheet_context_menu");
        let dismiss_pass_id = id.with("dismiss_pass");
        let session_id = id.with("menu_opened");
        let engaged_id = id.with("engaged");
        let grace_id = id.with("sub_grace");
        let last_sub_id = id.with("last_sub_rect");
        let count_buf_id = id.with("insert_count_buf");
        let row_input_id = count_input_id(id, CtxInlineCount::Rows);
        let row_below_input_id = count_input_id(id, CtxInlineCount::RowsBelow);
        let col_input_id = count_input_id(id, CtxInlineCount::Cols);
        let col_right_input_id = count_input_id(id, CtxInlineCount::ColsRight);
        let all_count_ids = [
            (CtxInlineCount::Rows, row_input_id),
            (CtxInlineCount::RowsBelow, row_below_input_id),
            (CtxInlineCount::Cols, col_input_id),
            (CtxInlineCount::ColsRight, col_right_input_id),
        ];
        let rows_cache_id = egui::Id::new("ctx_menu_rows_session_cache");
        let clear_temp = |ctx: &egui::Context| {
            ui_kit::clear_popup_dismiss_pass(ctx, dismiss_pass_id);
            ctx.data_mut(|d| {
                d.remove_temp::<u64>(session_id);
                d.remove_temp::<(u64, bool)>(engaged_id);
                d.insert_temp::<Option<SubmenuGrace>>(grace_id, None);
                d.insert_temp::<Option<(u64, usize, Rect)>>(last_sub_id, None);
                d.remove_temp::<InsertCountBuf>(count_buf_id);
                d.remove_temp::<CtxMenuRowsCache>(rows_cache_id);
            });
            for (_, input_id) in all_count_ids {
                if ctx.memory(|m| m.has_focus(input_id)) {
                    ctx.memory_mut(|m| m.surrender_focus(input_id));
                }
            }
        };
        let Some(menu) = self.interaction.ctx_menu.as_ref() else {
            self.interaction.grid_menu_target = None;
            clear_temp(ctx);
            return;
        };
        let (kind, idx, opened, anchor) = (menu.kind, menu.idx, menu.frame, menu.pos);
        if kind != CtxKind::Tab
            && let Some(binding) = self.interaction.grid_menu_target.as_ref()
            && binding.opened == opened
            && (!binding.target.is_current(self) || binding.selection != self.paste_selection_stamp())
        {
            self.interaction.ctx_menu = None;
            clear_temp(ctx);
            return;
        }
        let (mut key, mut child, mut sub_key) = (menu.key, menu.sub, menu.sub_key);
        let sel_rects = self.sel_rects();
        let row_ivs = crate::ctx_menu_ops::selected_axis_intervals(&sel_rects, false);
        let col_ivs = crate::ctx_menu_ops::selected_axis_intervals(&sel_rects, true);
        let default_rows = if row_ivs.len() > 1 {
            1
        } else {
            let (r1, _, r2, _) = self.sel_rect();
            let span = r2 - r1 + 1;
            if span >= MAX_INSERT_ROWS { 1 } else { span.max(1) }
        };
        let default_cols = if col_ivs.len() > 1 {
            1
        } else {
            let (_, c1, _, c2) = self.sel_rect();
            let span = c2 - c1 + 1;
            if span >= MAX_INSERT_COLS { 1 } else { span.max(1) }
        };
        let prev_opened = ctx.data(|d| d.get_temp::<u64>(session_id));
        if prev_opened != Some(opened) {
            ui_kit::clear_popup_dismiss_pass(ctx, dismiss_pass_id);
            ctx.data_mut(|d| {
                d.insert_temp(session_id, opened);
                d.remove_temp::<(u64, bool)>(engaged_id);
                d.insert_temp::<Option<SubmenuGrace>>(grace_id, None);
                d.insert_temp::<Option<(u64, usize, Rect)>>(last_sub_id, None);
                d.insert_temp(
                    count_buf_id,
                    InsertCountBuf::new(opened, default_rows, default_cols),
                );
                d.remove_temp::<CtxMenuRowsCache>(rows_cache_id);
            });
            for (_, input_id) in all_count_ids {
                if ctx.memory(|m| m.has_focus(input_id)) {
                    ctx.memory_mut(|m| m.surrender_focus(input_id));
                }
            }
        }
        let mut count_buf = ctx
            .data(|d| d.get_temp::<InsertCountBuf>(count_buf_id))
            .filter(|b| b.opened == opened)
            .unwrap_or_else(|| InsertCountBuf::new(opened, default_rows, default_cols));
        if matches!(kind, CtxKind::Rows | CtxKind::Cols) {
            self.ensure_head_stats_cached(ctx);
        }
        // 按打开会话与文档/选区/统计/筛选/透视版本号缓存已构建的右键菜单条目，
        // 菜单打开期间鼠标悬停或输入插入行数时每帧 O(1) 命中，彻底避免重复扫描全表筛选/超链接/DV/透视源列。
        let rows_key = self.ctx_menu_rows_cache_key(opened, kind, idx);
        let rows: std::sync::Arc<Vec<CtxRow>> = if let Some(hit) = ctx.data(|d| {
            d.get_temp::<CtxMenuRowsCache>(rows_cache_id)
                .filter(|c| c.key == rows_key)
                .map(|c| c.rows)
        }) {
            hit
        } else {
            let built = std::sync::Arc::new(match kind {
                CtxKind::Cell => self.cell_ctx_menu_rows(),
                CtxKind::Rows => self.head_ctx_menu_rows_at(false, idx as u32),
                CtxKind::Cols => self.head_ctx_menu_rows_at(true, idx as u32),
                CtxKind::Tab => self.tab_ctx_menu_rows(idx),
            });
            ctx.data_mut(|d| {
                d.insert_temp(
                    rows_cache_id,
                    CtxMenuRowsCache {
                        key: rows_key,
                        rows: built.clone(),
                    },
                );
            });
            built
        };
        child = child.filter(|&i| {
            rows.get(i)
                .is_some_and(|row| row.enabled && !row.children.is_empty())
        });
        if !ctx_row_focusable(&rows, key) {
            key = next_ctx_row(&rows, rows.len().saturating_sub(1), 1).unwrap_or(0);
        }
        let bounds = ctx.screen_rect().shrink(4.0);
        let parent = bounded_panel(anchor, Vec2::new(CTX_W, ctx_menu_height(&rows)), bounds);
        let child_opens_left = |row_idx: usize| -> bool {
            rows.get(row_idx)
                .is_some_and(|r| !r.children.is_empty() && opens_left(parent, bounds, child_width(&r.children)))
        };
        let focused_count = all_count_ids
            .into_iter()
            .find(|(_, input_id)| ctx.memory(|m| m.has_focus(*input_id)));
        let child_menu = all_count_ids
            .into_iter()
            .any(|(_, input_id)| ui_kit::text_edit_context_menu_open(ctx, input_id));
        let composing = focused_count.is_some_and(|(_, id)| ui_kit::text_edit_ime_busy(ctx, id))
            || ui_kit::ime_event_in_frame(ctx);
        let pressed = if child_menu || composing {
            None
        } else if let Some((ckind, input_id)) = focused_count {
            let k = ctx.input_mut(|i| {
                [Key::Escape, Key::ArrowUp, Key::ArrowDown]
                    .into_iter()
                    .find(|k| i.consume_key(egui::Modifiers::NONE, *k))
            });
            match k {
                Some(Key::Escape) => {
                    self.interaction.ctx_menu = None;
                    clear_temp(ctx);
                    ctx.request_repaint();
                    return;
                }
                Some(Key::ArrowUp) => {
                    count_buf.step(ckind, 1);
                    let len = count_buf.text(ckind).chars().count();
                    select_all_text_edit(ctx, input_id, len);
                    count_buf.select_all_for = None;
                }
                Some(Key::ArrowDown) => {
                    count_buf.step(ckind, -1);
                    let len = count_buf.text(ckind).chars().count();
                    select_all_text_edit(ctx, input_id, len);
                    count_buf.select_all_for = None;
                }
                _ => {}
            }
            None
        } else {
            ctx.input_mut(|i| {
                [
                    Key::Escape,
                    Key::ArrowLeft,
                    Key::ArrowRight,
                    Key::ArrowUp,
                    Key::ArrowDown,
                    Key::Home,
                    Key::End,
                    Key::Enter,
                ]
                .into_iter()
                .find(|k| i.consume_key(egui::Modifiers::NONE, *k))
            })
        };
        let mut action = None;
        let reveal_child = pressed.is_some();
        let reveal_parent = child.is_none() && pressed.is_some();
        match pressed {
            Some(Key::Escape) if child.is_none() => {
                self.interaction.ctx_menu = None;
                clear_temp(ctx);
                ctx.request_repaint();
                return;
            }
            Some(Key::Escape) => child = None,
            Some(Key::ArrowLeft) => {
                if let Some(i) = child {
                    if !child_opens_left(i) {
                        child = None;
                    }
                } else if let Some(row) = rows.get(key).filter(|r| r.enabled && !r.children.is_empty())
                    && child_opens_left(key)
                {
                    child = Some(key);
                    sub_key = first_focusable(&row.children);
                }
            }
            Some(Key::ArrowRight) => {
                if let Some(i) = child {
                    if child_opens_left(i) {
                        child = None;
                    }
                } else if let Some(row) = rows.get(key).filter(|r| r.enabled && !r.children.is_empty()) {
                    child = Some(key);
                    sub_key = first_focusable(&row.children);
                }
            }
            Some(k @ (Key::ArrowUp | Key::ArrowDown | Key::Home | Key::End)) => {
                let (items, selected) = if let Some(i) = child {
                    (&rows[i].children[..], &mut sub_key)
                } else {
                    (&rows[..], &mut key)
                };
                let (from, dir) = match k {
                    Key::Home => (items.len().saturating_sub(1), 1),
                    Key::End => (0, -1),
                    Key::ArrowUp => (*selected, -1),
                    _ => (*selected, 1),
                };
                if let Some(next) = next_ctx_row(items, from, dir) {
                    *selected = next;
                }
            }
            Some(Key::Enter) => {
                if let Some(i) = child {
                    action = rows[i]
                        .children
                        .get(sub_key)
                        .filter(|r| r.enabled)
                        .and_then(|r| r.act);
                } else if let Some(row) = rows.get(key).filter(|r| r.enabled) {
                    if row.act.is_some() {
                        action = row.act;
                    } else if !row.children.is_empty() {
                        child = Some(key);
                        sub_key = first_focusable(&row.children);
                    }
                }
            }
            _ => {}
        }
        let was_engaged = ctx
            .data(|d| d.get_temp::<(u64, bool)>(engaged_id))
            .is_some_and(|(f, e)| f == opened && e);
        let mut engaged = was_engaged;
        if pressed.is_some() || child.is_some() {
            engaged = true;
        }
        let tab_color = if kind == CtxKind::Tab {
            self.wb.sheets.get(idx).and_then(|s| s.tab_color)
        } else {
            None
        };
        let root = MenuPanel {
            id,
            menu_id: id,
            rect: parent,
            opened,
            rows: &rows,
            selected: if engaged || child.is_some() {
                Some(child.unwrap_or(key))
            } else {
                None
            },
            open_child: child,
            reveal: reveal_parent,
            child: false,
            tab_color,
            count_buf: &mut count_buf,
        }
        .show(ctx);
        self.interaction.ctx_rects.push(parent);
        let editing_count_now = focused_count.is_some()
            || all_count_ids
                .into_iter()
                .any(|(_, input_id)| ctx.memory(|m| m.has_focus(input_id)));

        let (now, pointer_pos, pointer_delta) =
            ctx.input(|i| (i.time, i.pointer.hover_pos(), i.pointer.delta()));
        let last_sub_rect = ctx
            .data(|d| d.get_temp::<Option<(u64, usize, Rect)>>(last_sub_id).flatten())
            .filter(|(f, si, _)| *f == opened && Some(*si) == child)
            .map(|(_, _, r)| r);
        let mut grace = ctx
            .data(|d| d.get_temp::<Option<SubmenuGrace>>(grace_id).flatten())
            .filter(|g| g.opened == opened);

        let apply_parent_hover = |i: usize,
                                  part: RowPart,
                                  key: &mut usize,
                                  child: &mut Option<usize>,
                                  sub_key: &mut usize| {
            *key = i;
            match part {
                RowPart::SplitMain => {
                    let keep_left_child = *child == Some(i)
                        && opens_left(parent, bounds, child_width(&rows[i].children));
                    if !keep_left_child {
                        *child = None;
                    }
                }
                RowPart::SplitArrow | RowPart::Full => {
                    let next = (rows[i].enabled && !rows[i].children.is_empty()).then_some(i);
                    if next != *child {
                        *child = next;
                        *sub_key = next.map_or(0, |n| first_focusable(&rows[n].children));
                    }
                }
            }
        };

        if pressed.is_some() {
            grace = None;
        }
        if let Some((i, part)) = root.clicked {
            engaged = true;
            grace = None;
            key = i;
            match part {
                RowPart::SplitMain => {
                    child = None;
                    action = rows[i].act;
                }
                RowPart::SplitArrow => {
                    let next = (rows[i].enabled && !rows[i].children.is_empty()).then_some(i);
                    if next != child {
                        child = next;
                        sub_key = next.map_or(0, |n| first_focusable(&rows[n].children));
                    }
                }
                RowPart::Full => {
                    let next = (rows[i].enabled && !rows[i].children.is_empty()).then_some(i);
                    if next != child {
                        child = next;
                        sub_key = next.map_or(0, |n| first_focusable(&rows[n].children));
                    }
                    action = rows[i].act;
                }
            }
        } else if let Some((i, part)) = root
            .pointed
            .filter(|_| pressed.is_none() && !(editing_count_now && child.is_some()))
        {
            engaged = true;
            let next_child = match part {
                RowPart::SplitMain => {
                    if child == Some(i) && opens_left(parent, bounds, child_width(&rows[i].children)) {
                        child
                    } else {
                        None
                    }
                }
                RowPart::SplitArrow | RowPart::Full => {
                    (rows[i].enabled && !rows[i].children.is_empty()).then_some(i)
                }
            };
            if child.is_some() && next_child != child && now > 0.0 {
                let toward = moving_toward_submenu(pointer_delta, pointer_pos, last_sub_rect);
                let mut g = grace.unwrap_or(SubmenuGrace {
                    opened,
                    row: i,
                    part,
                    started: now,
                    last_move: now,
                });
                g.row = i;
                g.part = part;
                if toward {
                    g.last_move = now;
                }
                if now - g.last_move >= SUBMENU_GRACE_SECS || now - g.started >= SUBMENU_GRACE_MAX_SECS {
                    apply_parent_hover(g.row, g.part, &mut key, &mut child, &mut sub_key);
                    grace = None;
                } else {
                    grace = Some(g);
                    ctx.request_repaint_after(std::time::Duration::from_millis(25));
                }
            } else {
                grace = None;
                apply_parent_hover(i, part, &mut key, &mut child, &mut sub_key);
            }
        } else if let Some(g) = grace.filter(|_| pressed.is_none() && child.is_some()) {
            let in_sub = last_sub_rect.is_some_and(|r| pointer_pos.is_some_and(|p| r.contains(p)));
            if in_sub {
                grace = None;
            } else if pointer_pos.is_some_and(|p| parent.contains(p)) {
                if now - g.last_move >= SUBMENU_GRACE_SECS || now - g.started >= SUBMENU_GRACE_MAX_SECS {
                    apply_parent_hover(g.row, g.part, &mut key, &mut child, &mut sub_key);
                    grace = None;
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_millis(25));
                }
            } else {
                grace = None;
            }
        }
        if root.paste.is_some() {
            action = root.paste;
        }
        if root.stat_copy.is_some() {
            action = root.stat_copy;
        }
        let mut submitted_count = root.submitted_count;
        let mut rendered_sub: Option<(usize, Rect)> = None;
        if let Some(i) = child {
            let row_rect = root.rows[i];
            if row_rect.intersects(parent.shrink2(Vec2::new(0.0, 4.0))) {
                let kids = &rows[i].children;
                if !ctx_row_focusable(kids, sub_key) {
                    sub_key = first_focusable(kids);
                }
                let width = child_width(kids);
                let x = if opens_left(parent, bounds, width) {
                    parent.left() - width
                } else {
                    parent.right()
                };
                let panel = bounded_panel(
                    egui::pos2(x, row_rect.top() - 4.0),
                    Vec2::new(width, ctx_menu_height(kids)),
                    bounds,
                );
                let result = MenuPanel {
                    id: id.with(("children", i)),
                    menu_id: id,
                    rect: panel,
                    opened,
                    rows: kids,
                    selected: Some(sub_key),
                    open_child: None,
                    reveal: reveal_child,
                    child: true,
                    tab_color,
                    count_buf: &mut count_buf,
                }
                .show(ctx);
                self.interaction.ctx_rects.push(panel);
                rendered_sub = Some((i, panel));
                if pointer_pos.is_some_and(|p| panel.contains(p))
                    || result.pointed.is_some()
                    || result.clicked.is_some()
                {
                    grace = None;
                }
                if let Some((k, _)) = result.pointed.filter(|_| pressed.is_none()) {
                    sub_key = k;
                }
                if let Some((k, _)) = result.clicked {
                    action = kids[k].act;
                }
                if result.submitted_count.is_some() {
                    submitted_count = result.submitted_count;
                }
            } else if !reveal_parent {
                child = None;
                grace = None;
            }
        }
        if let Some(ckind) = submitted_count {
            ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Enter));
            if count_buf.parsed(ckind).is_some() {
                action = Some(match ckind {
                    CtxInlineCount::Rows => CtxAct::InsertRows,
                    CtxInlineCount::RowsBelow => CtxAct::InsertRowsBelow,
                    CtxInlineCount::Cols => CtxAct::InsertCols,
                    CtxInlineCount::ColsRight => CtxAct::InsertColsRight,
                });
            } else {
                self.status = invalid_count_hint(ckind);
                action = None;
            }
        }
        if let Some(a) = action {
            match resolve_insert_action(a, &count_buf) {
                Ok(resolved) => action = Some(resolved),
                Err(ckind) => {
                    self.status = invalid_count_hint(ckind);
                    action = None;
                }
            }
        }
        if kind == CtxKind::Cell {
            self.draw_mini_toolbar(ctx, parent);
        }
        ctx.data_mut(|d| {
            d.insert_temp(engaged_id, (opened, engaged));
            d.insert_temp::<Option<SubmenuGrace>>(grace_id, grace);
            d.insert_temp::<Option<(u64, usize, Rect)>>(
                last_sub_id,
                rendered_sub.map(|(si, r)| (opened, si, r)),
            );
            d.insert_temp(count_buf_id, count_buf);
        });
        let outside_click = ctx.cumulative_pass_nr() != opened
            && ctx.input(|i| {
                i.pointer.any_click()
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|p| !self.interaction.ctx_rects.iter().any(|r| r.contains(p)))
            });
        let dismiss_outside = !child_menu && pressed != Some(Key::Escape)
            && (ui_kit::should_dismiss_popup(ctx, dismiss_pass_id, &self.interaction.ctx_rects)
                || outside_click);
        if let Some(a) = action {
            self.interaction.ctx_menu = None;
            clear_temp(ctx);
            self.ctx_menu_run(a, idx, ctx);
            ctx.request_repaint();
        } else if dismiss_outside {
            self.interaction.ctx_menu = None;
            clear_temp(ctx);
            ctx.request_repaint();
        } else if let Some(menu) = &mut self.interaction.ctx_menu {
            if (menu.key, menu.sub, menu.sub_key) != (key, child, sub_key) || engaged != was_engaged {
                (menu.key, menu.sub, menu.sub_key) = (key, child, sub_key);
                ctx.request_repaint();
            }
        }
    }
}

#[derive(Clone, Default)]
struct CtxMenuRowsCache {
    key: u64,
    rows: std::sync::Arc<Vec<CtxRow>>,
}

impl SheetApp {
    /// 生成右键菜单行列表缓存键：覆盖打开会话号、菜单类型/目标、文档/工作表版本、选区、
    /// 统计就绪态、筛选/透视/审核/剪贴板与语言状态；菜单打开期间纯悬停或输入行数时键恒定不变。
    pub(crate) fn ctx_menu_rows_cache_key(&self, opened: u64, kind: CtxKind, idx: usize) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        opened.hash(&mut h);
        let kind_tag: u8 = match kind {
            CtxKind::Cell => 0,
            CtxKind::Rows => 1,
            CtxKind::Cols => 2,
            CtxKind::Tab => 3,
        };
        kind_tag.hash(&mut h);
        idx.hash(&mut h);
        self.doc_uid.hash(&mut h);
        self.workspace.wb_epoch.hash(&mut h);
        self.doc_gen.hash(&mut h);
        self.sheet_idx.hash(&mut h);
        self.wb.sheets.len().hash(&mut h);
        let sh = self.wb.sheet(self.sheet_idx);
        sh.identity.hash(&mut h);
        sh.cell_revision().hash(&mut h);
        sh.hidden_rows.revision().hash(&mut h);
        sh.hidden_rows_user.revision().hash(&mut h);
        sh.hidden_cols.revision().hash(&mut h);
        sh.filter.is_some().hash(&mut h);
        sh.filter_dirty.hash(&mut h);
        sh.tables.len().hash(&mut h);
        sh.dv.len().hash(&mut h);
        sh.hyperlinks.len().hash(&mut h);
        sh.pictures.len().hash(&mut h);
        sh.textboxes.len().hash(&mut h);
        self.wb.cell_images.len().hash(&mut h);
        self.doc.view.show_formulas.hash(&mut h);
        sh.freeze.hash(&mut h);
        self.sel.hash(&mut h);
        self.sel_end.hash(&mut h);
        self.doc.view.extra_sel_rev.hash(&mut h);
        self.doc.view.extra_sel.len().hash(&mut h);
        self.wb.pivots.len().hash(&mut h);
        self.is_external_pivot_sidebar_open().hash(&mut h);
        self.doc.audit.audit_state.tracking_active(&self.wb).hash(&mut h);
        self.clipboard.clip.is_some().hash(&mut h);
        self.clipboard.clip_pic.is_some().hash(&mut h);
        self.tasks.open_rx.is_some().hash(&mut h);
        self.doc.collab.room_lost.hash(&mut h);
        self.is_edit_blocked().hash(&mut h);
        self.net.as_ref().map(|n| (n.site, n.supports_sheet_tab_tx())).hash(&mut h);
        // 行/列右键菜单汇总项会随后台统计完成刷新，将 stat_cache/stats_job 状态纳入缓存键
        if matches!(kind, CtxKind::Rows | CtxKind::Cols) {
            self.caches.stats_job.is_some().hash(&mut h);
            if let Some((_, acc, _)) = self.caches.stat_cache.as_ref() {
                (acc.count, acc.nums, acc.sum.to_bits(), acc.skipped_manual).hash(&mut h);
            }
            self.app.prefs.stat_num_sep.hash(&mut h);
        }
        crate::i18n::is_en().hash(&mut h);
        h.finish()
    }
}

#[cfg(test)]
mod ctx_menu_cache_tests {
    use super::*;

    #[test]
    fn ctx_menu_rows_cache_key_stable_while_hovering_and_invalidates_on_mutations() {
        let _env = crate::test_env::TestEnv::new("ctx-menu-rows-cache-key");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        let k1 = app.ctx_menu_rows_cache_key(10, CtxKind::Cell, 0);
        let k2 = app.ctx_menu_rows_cache_key(10, CtxKind::Cell, 0);
        assert_eq!(k1, k2, "unchanged session/state must produce identical cache key");
        assert_ne!(k1, app.ctx_menu_rows_cache_key(11, CtxKind::Cell, 0), "new open session must invalidate");
        app.sel = (3, 2);
        let k_sel = app.ctx_menu_rows_cache_key(10, CtxKind::Cell, 0);
        assert_ne!(k1, k_sel, "selection change must invalidate");
        app.doc_gen = app.doc_gen.wrapping_add(1);
        assert_ne!(k_sel, app.ctx_menu_rows_cache_key(10, CtxKind::Cell, 0), "doc_gen bump must invalidate");

        // 验证 selection_has_dv / selection_has_hyperlink / has_in_place_advanced_filter_cached 缓存命中与失效
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        assert!(!app.selection_has_dv());
        app.wb.sheet_mut(0).dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(0, 0, 2, 2)],
            kind: sheetcore::dv::DvKind::List,
            f1: "\"A,B\"".into(),
            ..Default::default()
        });
        assert!(app.selection_has_dv(), "adding DV must invalidate extra_selection_preds");
        app.sel = (5, 5);
        app.sel_end = (5, 5);
        assert!(!app.selection_has_dv(), "moving selection out of DV must invalidate");
    }
}

#[cfg(test)]
mod m5p3a_tests {
    use super::*;
    use crate::ctx_menu_ops::{CtxMenuState, ctx_row_top};
    use sheetcore::{Cell, Value};

    fn run_menu(app: &mut SheetApp, ctx: &egui::Context, events: Vec<egui::Event>) {
        let modifiers = events
            .iter()
            .find_map(|e| match e {
                egui::Event::Key { modifiers, .. } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or_default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 880.0))),
            events,
            modifiers,
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| app.ctx_menu_window(ctx));
    }

    fn click_menu(app: &mut SheetApp, ctx: &egui::Context, pos: Pos2) {
        for pressed in [true, false] {
            run_menu(
                app,
                ctx,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
    }

    fn key_press(key: Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn m5p3a_1195_inline_insert_count_rejects_decimal_zero_alpha_and_empty() {
        let _env = crate::test_env::TestEnv::new("m5p3a-1195-inline-insert-count");
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);

        enum InputCase {
            Text(&'static str),
            ClearEmpty,
        }

        // Row header context menu: valid int ("3") inserts 3 rows; "0", "1.5", "abc", and empty
        // must be rejected without silently inserting 15 rows or defaulting to 1 row.
        let row_cases = [
            ("valid_3", InputCase::Text("3"), Some(15u32)),
            ("zero", InputCase::Text("0"), None),
            ("decimal_1_5", InputCase::Text("1.5"), None),
            ("alpha_abc", InputCase::Text("abc"), None),
            ("empty", InputCase::ClearEmpty, None),
        ];
        for (name, input, expected_footer_row) in row_cases {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.workspace.has_open_workbook = true;
            app.doc.collab.auto_share = false;
            app.app.autosave = false;
            app.app.prefs.backup_enabled = false;
            app.wb.sheet_mut(0).set(
                12,
                0,
                Cell {
                    value: Value::Text("footer".into()),
                    formula: None,
                },
            );
            app.sel = (1, 0);
            app.sel_end = (2, 16_383);
            app.interaction.ctx_menu = Some(CtxMenuState {
                pos: egui::pos2(80.0, 115.0),
                frame: ctx.cumulative_pass_nr(),
                sub: None,
                kind: CtxKind::Rows,
                idx: 1,
                key: 0,
                sub_key: 0,
            });
            for _ in 0..4 {
                run_menu(&mut app, &ctx, vec![]);
            }
            let m = app.interaction.ctx_rects[0];
            let rows = app.head_ctx_menu_rows(false);
            let row_idx = rows
                .iter()
                .position(|r| r.act == Some(CtxAct::InsertRows))
                .expect("InsertRows row in row header context menu");
            let y = ctx_row_top(&rows, row_idx, m.top() + 4.0) + CTX_ROW_H * 0.5;
            click_menu(&mut app, &ctx, egui::pos2(m.right() - 50.0, y));

            let input_id = count_input_id(
                egui::Id::new("worksheet_context_menu"),
                CtxInlineCount::Rows,
            );
            assert!(
                ctx.memory(|mem| mem.has_focus(input_id)),
                "case {name}: inline row-count box must gain focus on click"
            );

            match input {
                InputCase::Text(s) => {
                    run_menu(&mut app, &ctx, vec![egui::Event::Text(s.into())]);
                }
                InputCase::ClearEmpty => {
                    run_menu(&mut app, &ctx, vec![key_press(Key::Backspace)]);
                }
            }
            run_menu(&mut app, &ctx, vec![key_press(Key::Enter)]);
            run_menu(&mut app, &ctx, vec![]);

            let footer_row = (0..50u32).find(|&r| app.wb.display_cell(0, r, 0) == "footer");
            if let Some(target_row) = expected_footer_row {
                assert_eq!(
                    footer_row,
                    Some(target_row),
                    "case {name}: expected footer shifted to row {target_row}"
                );
                assert_eq!(app.undo.depth(), (1, 0), "case {name}: valid insert records 1 undo");
                assert!(
                    app.interaction.ctx_menu.is_none(),
                    "case {name}: valid commit must close context menu"
                );
            } else {
                assert_eq!(
                    footer_row,
                    Some(12),
                    "case {name}: invalid input must NOT insert rows (footer moved to {footer_row:?})"
                );
                assert_eq!(
                    app.undo.depth(),
                    (0, 0),
                    "case {name}: invalid input must NOT push undo history"
                );
                assert!(
                    app.interaction.ctx_menu.is_some(),
                    "case {name}: invalid input must keep menu open for correction"
                );
            }
        }

        // Column header context menu: verify valid "3" inserts 3 columns and "1.5" is rejected.
        for (name, text, expected_col) in [("col_valid_3", "3", Some(15u32)), ("col_decimal_1_5", "1.5", None)] {
            let ctx = egui::Context::default();
            crate::install_fonts(&ctx);
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.workspace.show_start = false;
            app.workspace.has_open_workbook = true;
            app.doc.collab.auto_share = false;
            app.app.autosave = false;
            app.app.prefs.backup_enabled = false;
            app.wb.sheet_mut(0).set(
                0,
                12,
                Cell {
                    value: Value::Text("sentinel".into()),
                    formula: None,
                },
            );
            app.sel = (0, 1);
            app.sel_end = (1_048_575, 2);
            app.interaction.ctx_menu = Some(CtxMenuState {
                pos: egui::pos2(80.0, 115.0),
                frame: ctx.cumulative_pass_nr(),
                sub: None,
                kind: CtxKind::Cols,
                idx: 1,
                key: 0,
                sub_key: 0,
            });
            for _ in 0..4 {
                run_menu(&mut app, &ctx, vec![]);
            }
            let m = app.interaction.ctx_rects[0];
            let rows = app.head_ctx_menu_rows(true);
            let row_idx = rows
                .iter()
                .position(|r| r.act == Some(CtxAct::InsertCols))
                .expect("InsertCols row in column header context menu");
            let y = ctx_row_top(&rows, row_idx, m.top() + 4.0) + CTX_ROW_H * 0.5;
            click_menu(&mut app, &ctx, egui::pos2(m.right() - 50.0, y));

            let input_id = count_input_id(
                egui::Id::new("worksheet_context_menu"),
                CtxInlineCount::Cols,
            );
            assert!(
                ctx.memory(|mem| mem.has_focus(input_id)),
                "case {name}: inline col-count box must gain focus on click"
            );
            run_menu(&mut app, &ctx, vec![egui::Event::Text(text.into())]);
            run_menu(&mut app, &ctx, vec![key_press(Key::Enter)]);
            run_menu(&mut app, &ctx, vec![]);

            let sentinel_col = (0..50u32).find(|&c| app.wb.display_cell(0, 0, c) == "sentinel");
            if let Some(target_col) = expected_col {
                assert_eq!(sentinel_col, Some(target_col), "case {name}");
                assert_eq!(app.undo.depth(), (1, 0), "case {name}");
                assert!(app.interaction.ctx_menu.is_none(), "case {name}");
            } else {
                assert_eq!(
                    sentinel_col,
                    Some(12),
                    "case {name}: invalid decimal must NOT insert columns (sentinel moved to {sentinel_col:?})"
                );
                assert_eq!(app.undo.depth(), (0, 0), "case {name}");
                assert!(app.interaction.ctx_menu.is_some(), "case {name}");
            }
        }
    }
}
