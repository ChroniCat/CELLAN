//! 对话框里的多列列表：表头与各行共用同一组列宽，只在列表内部滚动。
use super::{T_SMALL, dialog_list_frame, medium_in, scroll_to_focused_control, style_list_scrollbar};
use eframe::egui::{self, Rect, Sense, Stroke, Vec2};

const HEADER_H: f32 = 26.0;
const COL_GAP: f32 = 12.0;
const SIDE_PAD: f32 = 8.0;
/// `dialog_list_frame` 的内边距加描边。
const FRAME_PAD: f32 = 5.0;

/// 列标题与宽度。`Fixed` 按点数，`Flex` 按权重分配剩余宽度。
#[derive(Clone, Copy)]
pub(crate) enum ListCol<'a> {
    Fixed(&'a str, f32),
    Flex(&'a str, f32),
}

impl ListCol<'_> {
    fn title(&self) -> &str {
        match self {
            Self::Fixed(title, _) | Self::Flex(title, _) => title,
        }
    }
}

/// 恰好放下 `rows` 行所需的列表高度，用于给窗口定初始高度。
pub(crate) fn list_table_height(rows: usize, row_h: f32) -> f32 {
    HEADER_H + FRAME_PAD * 2.0 + rows as f32 * row_h
}

/// 各列相对左边缘的起点与宽度。
fn column_spans(cols: &[ListCol<'_>], width: f32) -> Vec<(f32, f32)> {
    let gaps = COL_GAP * cols.len().saturating_sub(1) as f32;
    let (fixed, weight) = cols.iter().fold((0.0, 0.0), |(f, w), col| match col {
        ListCol::Fixed(_, v) => (f + v, w),
        ListCol::Flex(_, v) => (f, w + v),
    });
    let rest = (width - SIDE_PAD * 2.0 - gaps - fixed).max(0.0);
    let mut x = SIDE_PAD;
    cols.iter()
        .map(|col| {
            let w = match col {
                ListCol::Fixed(_, v) => *v,
                ListCol::Flex(_, v) => (rest * v / weight.max(f32::EPSILON)).max(40.0),
            };
            let span = (x, w);
            x += w + COL_GAP;
            span
        })
        .collect()
}

/// 固定高度的多列列表。`cell(ui, 行, 列)` 只绘制可见行；单元格靠左、垂直居中，超出列宽的内容会被裁掉，
/// 文字请用 `Label::truncate`，悬停时可看到全文。
pub(crate) fn list_table(
    ui: &mut egui::Ui,
    id: &str,
    cols: &[ListCol<'_>],
    rows: usize,
    row_h: f32,
    height: f32,
    mut cell: impl FnMut(&mut egui::Ui, usize, usize),
) {
    let pal = crate::theme::palette();
    let (outer, _) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
    ui.painter().add(dialog_list_frame(pal).paint(outer.shrink(FRAME_PAD)));
    let inner = outer.shrink(FRAME_PAD);
    let mut body = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(id)
            .max_rect(Rect::from_min_max(inner.min + Vec2::new(0.0, HEADER_H), inner.max)),
    );
    let base_widgets = body.visuals().widgets.clone();
    style_list_scrollbar(&mut body);
    // 始终留出滚动条的位置，行数增减时各列不会左右移动。
    let width = inner.width() - body.spacing().scroll.allocated_width();
    let spans = column_spans(cols, width);
    for (col, (x, w)) in cols.iter().zip(&spans) {
        let rect = Rect::from_min_size(inner.min + Vec2::new(*x, 0.0), Vec2::new(*w, HEADER_H));
        let mut head = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        head.add(
            egui::Label::new(
                egui::RichText::new(col.title())
                    .font(medium_in(ui.ctx(), T_SMALL))
                    .color(pal.text_weak),
            )
            .truncate(),
        );
    }
    ui.painter().hline(
        inner.x_range(),
        inner.top() + HEADER_H - 0.5,
        Stroke::new(1.0_f32, pal.card_border),
    );
    body.spacing_mut().item_spacing.y = 0.0;
    // 滚动区默认会多画出几点，这里收紧，半行内容不盖到表头和边框上。
    let rows_clip = body.max_rect().intersect(body.clip_rect());
    egui::ScrollArea::vertical()
        .id_salt("rows")
        .max_height(inner.height() - HEADER_H)
        .min_scrolled_height(0.0)
        .auto_shrink([false, false])
        .show_rows(&mut body, row_h, rows, |ui, range| {
            ui.visuals_mut().widgets = base_widgets;
            ui.set_clip_rect(ui.clip_rect().intersect(rows_clip));
            // 让控件编号只取决于行列，滚动时焦点和按下状态不会跳到别的行。
            ui.skip_ahead_auto_ids(range.start * cols.len().saturating_sub(1));
            for row in range {
                let top = ui.cursor().min;
                for (i, (x, w)) in spans.iter().enumerate() {
                    let rect = Rect::from_min_size(top + Vec2::new(*x, 0.0), Vec2::new(*w, row_h));
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(rect)
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    child.set_clip_rect(rect.expand2(Vec2::new(2.0, 0.0)).intersect(ui.clip_rect()));
                    child.spacing_mut().item_spacing.x = 6.0;
                    cell(&mut child, row, i);
                }
                if row + 1 < rows {
                    ui.painter().hline(
                        egui::Rangef::new(top.x + SIDE_PAD, top.x + width - SIDE_PAD),
                        top.y + row_h - 0.5,
                        Stroke::new(1.0_f32, pal.chrome_separator()),
                    );
                }
                ui.advance_cursor_after_rect(Rect::from_min_size(top, Vec2::new(width, row_h)));
            }
            scroll_to_focused_control(ui);
        });
}

/// 列表里跳转到单元格的链接。深色主题会统一文字颜色，这里写明链接色，避免看不出可以点。
pub(crate) fn list_link(ui: &mut egui::Ui, text: String) -> egui::Response {
    let color = ui.visuals().hyperlink_color;
    ui.link(egui::RichText::new(text).size(12.0).color(color))
}

/// 列表占满剩余高度，出现错误提示时让出空间。若保留一行列表后仍放不下表单，
/// 表单自己滚动，避免按钮出界。外层 `Dlg` 须设 `.scrollable(false)`，避免两条滚动条并排。
pub(crate) fn list_above(
    ui: &mut egui::Ui,
    id: &str,
    row_h: f32,
    list: impl FnOnce(&mut egui::Ui, f32),
    rest: impl FnOnce(&mut egui::Ui),
) {
    let key = egui::Id::new(("list_above_rest", id));
    let known = ui.data(|d| d.get_temp::<f32>(key));
    let minimum = list_table_height(1, row_h);
    let height = (ui.available_height() - known.unwrap_or(66.0)).floor();
    list(ui, height.max(minimum));
    // 只有确实放不下表单时才创建第二个滚动区，普通窗口保留原来的焦点和点击路径。
    let used = if height < minimum {
        super::scroll_dialog_body(ui, ui.available_height(), rest).y.ceil()
    } else {
        let list_bottom = ui.min_rect().bottom();
        rest(ui);
        (ui.min_rect().bottom() - list_bottom).max(0.0).ceil()
    };
    if known.is_none_or(|k| (k - used).abs() > 0.5) {
        ui.data_mut(|d| d.insert_temp(key, used));
        ui.ctx().request_discard("list_above_height");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_visible_row_can_scroll_to_the_last_action() {
        let _env = crate::test_env::TestEnv::new("dialog-list-one-row");
        let ctx = egui::Context::default();
        let mut pointer = egui::Pos2::ZERO;
        let mut visible = [false; 2];
        for frame in 0..20 {
            let mut input = egui::RawInput::default();
            if frame >= 2 {
                input.events.push(egui::Event::PointerMoved(pointer));
                input.events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point, delta: Vec2::new(0.0, -120.0),
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.set_height(120.0);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    list_above(ui, "short", 34.0, |ui, height| {
                        list_table(ui, "short_rows", &[ListCol::Flex("Action", 1.0)], 2, 34.0, height,
                            |ui, row, _| {
                                let button = super::super::compact_button(ui, "Edit");
                                if frame == 1 && row == 0 {
                                    pointer = button.rect.center();
                                }
                                if frame >= 1 && ui.clip_rect().contains_rect(button.rect) {
                                    visible[row] = true;
                                }
                            });
                    }, |ui| { ui.allocate_space(Vec2::new(100.0, 190.0)); });
                });
            });
        }
        assert_eq!(visible, [true, true]);
    }

    #[test]
    fn columns_fill_the_row_without_overlap() {
        let cols = [ListCol::Fixed("a", 60.0), ListCol::Flex("b", 2.0), ListCol::Flex("c", 1.0)];
        for width in [400.0, 560.0, 900.0] {
            let spans = column_spans(&cols, width);
            assert!(spans.windows(2).all(|w| w[0].0 + w[0].1 <= w[1].0));
            let end = spans.last().map(|(x, w)| x + w).unwrap();
            assert!((end - (width - SIDE_PAD)).abs() < 0.1, "{width}: {end}");
        }
    }
}
