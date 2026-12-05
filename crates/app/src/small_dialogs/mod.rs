//! M2-4a：从 `main.rs` 拆离的中小交互弹窗与工具栏子菜单集合（严格零 `SheetApp` 耦合）。
//!
//! 按职责拆分为四个高内聚子模块：
//! - [`workspace_info`]：撤销/重做历史弹窗、账户与显示名、关于、帮助、工作簿并排比较视图；
//! - `review_security`：简繁转换与预览、拼写/排版校对、错误检查与浮标、保护、无障碍、修订面板；
//! - `what_if_formula`：单变量求解、方案管理器、模拟运算表、名称管理器、监视窗口、追踪弹窗、链接与宏弹窗；
//! - `cell_sheet`：数据验证、条件格式管理、工具栏 CF/DV 菜单、批注/超链接/富文本/符号/行列尺寸/视图/工作表移动与重命名等弹窗。

use crate::{theme, ui_kit};
use eframe::egui;

pub(crate) mod cell_sheet;
pub(crate) mod review_security;
pub(crate) mod what_if_formula;
pub(crate) mod workspace_info;

/// 对话框里定宽的一列（时间/用户/位置这类需要对齐）。
pub(crate) fn dlg_col(ui: &mut egui::Ui, w: f32, add: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(
        egui::Vec2::new(w, 20.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_width(w);
            ui.set_max_width(w);
            add(ui);
        },
    );
}

pub(crate) fn dv_text(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str) {
    ui_kit::field(ui, label, |ui| {
        let edit = ui_kit::text_input(ui, value, hint);
        let _ = ui.ctx().accesskit_node_builder(edit.id, |node| node.set_label(label));
    });
}

pub(crate) fn dv_choice<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut T,
    choices: &[T],
    name: fn(&T) -> &'static str,
) {
    ui_kit::field(ui, label, |ui| {
        let w = ui.available_width();
        let resp = ui_kit::combo_box_custom(ui, label, name(value), w, |ui, close| {
            for choice in choices {
                if ui_kit::combo_option_row(ui, name(choice), *value == *choice, 100.0).clicked() {
                    *value = *choice;
                    *close = true;
                }
            }
        });
        let _ = ui.ctx().accesskit_node_builder(resp.id, |node| {
            node.set_label(label);
            node.set_value(name(value));
        });
    });
}

/// 对话框的小节标题（Medium 字重强调）。
pub(crate) fn dlg_section(ui: &mut egui::Ui, text: &str) {
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(text)
            .font(ui_kit::medium_in(ui.ctx(), 12.0))
            .color(theme::palette().text),
    );
    ui.add_space(2.0);
}

/// 对话框里的字段名：自适应宽度且保底 80px，避免「水平对齐（混合）」等长标签被截断。
pub(crate) fn dlg_cell_label(ui: &mut egui::Ui, text: &str) {
    let text_w = ui
        .painter()
        .layout_no_wrap(
            text.to_owned(),
            egui::FontId::proportional(11.0),
            theme::palette().text_weak,
        )
        .size()
        .x
        .ceil();
    let w = (text_w + 4.0).max(80.0);
    ui.allocate_ui_with_layout(
        egui::Vec2::new(w, 22.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.label(
                egui::RichText::new(text)
                    .size(11.0)
                    .color(theme::palette().text_weak),
            );
        },
    );
}

/// 路径或显示名过长时中间省略，避免卡片文字溢出。
pub(crate) fn elide_middle(s: &str, max_chars: usize) -> String {
    let n = s.chars().count();
    if n <= max_chars {
        return s.to_string();
    }
    let head: String = s.chars().take(max_chars / 2).collect();
    let tail: String = s.chars().skip(n - max_chars / 2).collect();
    format!("{head}…{tail}")
}
