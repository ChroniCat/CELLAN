//! 单元格文字布局。网格绘制、冻结窗格和自动列宽使用同一套字体和水平边距。
use super::*;

/// 网格绘制和自动列宽共用同一套字体选择规则。
/// 财务等宽数字只用于默认字体的数值、货币、百分比和纯数字日期时间，保留公式原文和自定义字体。
#[inline]
pub(crate) fn cell_display_font(
    ctx: &egui::Context,
    font_name: &str,
    size: f32,
    bold: bool,
    tabular_nums: bool,
    showing_formula: bool,
    txt: &str,
) -> FontId {
    let (mut family, size, _) = if bold {
        bold_font(font_name, size)
    } else {
        (cell_family(font_name), size, false)
    };
    if tabular_nums
        && !showing_formula
        && font_name.trim().is_empty()
        && system_fonts::is_tabular_numeric_display(txt)
    {
        family = system_fonts::tabular_family_in(ctx, bold, family);
    }
    FontId::new(size, family)
}

/// 单元格内的固定留白按屏幕逻辑像素计算，不随工作表缩放。
#[derive(Clone, Copy)]
pub(crate) struct CellTextInsets {
    pub(super) icon_shift: f32,
    pub(super) right_pad: f32,
    pub(super) indent_px: f32,
}

impl CellTextInsets {
    const PAD: f32 = 6.0;

    pub(crate) fn filter_extra(has_filter: bool) -> f32 {
        if has_filter { 14.0 } else { 0.0 }
    }

    pub(crate) fn new(st: &sheetcore::style::CellStyle, has_filter: bool, has_icon: bool) -> Self {
        Self::new_scaled(st, has_filter, has_icon, 1.0)
    }

    pub(crate) fn new_scaled(
        st: &sheetcore::style::CellStyle,
        has_filter: bool,
        has_icon: bool,
        zoom_scale: f32,
    ) -> Self {
        let font_sz = if st.size > 0.0 { st.size } else { 11.0 };
        Self {
            icon_shift: if has_icon { 18.0 } else { 0.0 },
            right_pad: Self::PAD + Self::filter_extra(has_filter),
            indent_px: st.indent as f32 * font_sz * (4.0 / 3.0) * 2.0 * zoom_scale.max(0.1),
        }
    }

    pub(super) fn left(self) -> f32 {
        Self::PAD + self.icon_shift
    }

    /// 右对齐文字/数值的有效右缘（扣除右侧留白、筛选按钮与缩进）。
    pub(super) fn right_edge(self, width: f32) -> f32 {
        width - self.right_pad - self.indent_px
    }

    /// 自动列宽给左右两端都留出空间，会计格式和多行文本也需要两侧边距。
    pub(crate) fn horizontal(self) -> f32 {
        self.left() + self.indent_px + self.right_pad
    }

    /// 手动压窄时，普通数值可占用左侧空白，直至放不下才显示井号。
    pub(super) fn numeric_available(self, width: f32) -> f32 {
        (self.right_edge(width) - self.icon_shift).max(0.0)
    }
}
