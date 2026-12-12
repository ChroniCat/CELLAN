//! UI-29.1 设计 token：间距、圆角、描边、字号、图标光学尺寸。
//!
//! 为什么单独成文件：此前这些数字散落在 `ui_kit.rs` / `ribbon/ui.rs` / `main.rs`
//! 的各处字面量里，改一处间距要全局搜，也没法在评审里说「这套 UI 用的是 4 的倍数栅格」。
//! 这里的值全部是 **逻辑点**（egui point），DPI 缩放由 `pixels_per_point` 统一乘，
//! 所以 100%/150%/200% 下物理尺寸必须严格按倍率走 —— 有测试守着这一点。

/// 间距：4 的倍数栅格，2 是半分（图标与文字之间这类必须更紧的地方）
pub mod space {
    /// 半分：图标和标签之间、分隔线两侧
    pub const HAIR: f32 = 2.0;
    /// 1×：控件内部 padding
    pub const XS: f32 = 4.0;
    /// 1.5×：图标与文字、分组内相邻控件
    pub const M: f32 = 6.0;
    /// 2×：控件之间、行与行之间
    pub const L: f32 = 8.0;
    /// 3×：分组之间、对话框内容边距
    pub const XL: f32 = 12.0;
    /// 4×：对话框分节
    pub const XXL: f32 = 16.0;
    /// 6×：窗口级留白
    pub const XXXL: f32 = 24.0;
    /// 分组名与命令区之间（Excel 实测 7pt：6 + 1 条基线间隙）
    pub const GROUP_LABEL_GAP: f32 = 7.0;
    /// 分组左内边距（Excel 实测 6pt）
    pub const GROUP_PAD_X: f32 = 6.0;
    /// 分组顶部内边距（Excel 实测 4pt）
    pub const GROUP_PAD_TOP: f32 = 4.0;
}

/// 圆角：Office 的控件基本是 2（小控件）/3（输入框）/4（对话框），悬浮卡片 8
pub mod radius {
    pub const SM: f32 = 2.0;
    pub const MD: f32 = 3.0;
    pub const LG: f32 = 4.0;
    #[allow(dead_code)]
    pub const PILL: f32 = 6.0;
    #[allow(dead_code)]
    pub const CARD: f32 = 8.0;
}

/// 描边：1px 常规线；1.5px 焦点圈（在 100% 下能看见又不糊）
pub mod stroke {
    pub const HAIR: f32 = 1.0;
    pub const FOCUS: f32 = 1.5;
}

/// 字号（逻辑点）：全整数阶梯（11 次要 / 12 正文 / 13 强调 / 14 分区标题 / 16 子标题 / 20 主标题）
pub mod text {
    pub const SMALL: f32 = 11.0;
    pub const BODY: f32 = 12.0;
    pub const TITLE: f32 = 13.0;
    #[allow(dead_code)]
    pub const H2: f32 = 14.0;
    #[allow(dead_code)]
    pub const H1: f32 = 16.0;
    #[allow(dead_code)]
    pub const DISPLAY: f32 = 20.0;
}

/// 控件尺寸（逻辑点）：按钮/工作表标签这类固定盒子
pub mod size {
    /// 对话框主/次按钮的最小宽度（Excel 是 75×24）
    pub const BTN_MIN_W: f32 = 75.0;
    /// 标准按钮高度
    pub const BTN_H: f32 = 24.0;
    /// 状态栏高度（Excel 365 实测 22）
    pub const STATUS_H: f32 = 22.0;
    /// 工作表标签高度（Excel 365 实测 32）
    pub const SHEET_TAB_H: f32 = 32.0;
    /// 工作表标签左右留白（字宽 + 26）
    pub const SHEET_TAB_PAD: f32 = 26.0;
}

/// Shared window geometry. Compact toolbar buttons retain size::BTN_H.
pub mod dialog {
    pub const INSET: i8 = 20;
    pub const TITLE_H: f32 = 44.0;
    pub const FIELD_H: f32 = 26.0;
    pub const ACTION_MIN: [f32; 2] = [84.0, 32.0];
    pub const ACTION_PADDING: [f32; 2] = [14.0, 6.0];
}

/// 图标光学尺寸：16/20/24/32 四档，UI-29.2 逐个尺寸验证清晰度
pub mod icon {
    /// 分组对话框启动器那种斜箭头
    pub const XS: f32 = 12.0;
    pub const S: f32 = 16.0;
    pub const M: f32 = 20.0;
    pub const L: f32 = 24.0;
    pub const XL: f32 = 32.0;
}

/// 语义表面层级圆角与精简功能区高度（构建于 `radius` / `size` 之上，统一全仓控件、胶囊、卡片、弹窗与提示气泡）。
pub mod surface {
    use super::radius;

    pub const CONTROL_R: u8 = radius::LG as u8;
    pub const PILL_R: u8 = radius::PILL as u8;
    pub const CARD_R: u8 = radius::CARD as u8;
    pub const DIALOG_R: u8 = radius::CARD as u8;
    pub const TOAST_R: u8 = 16;
    /// 单行精简功能区目标高度（逻辑点）
    pub const COMPACT_RIBBON_H: f32 = 38.0;
}

/// 弥散阴影光学层级 `(blur, y_offset)`，由 `ui_kit` 结合主题调色板统一生成（高对比自动关闭）。
pub mod elevation {
    pub const CARD: (u8, i8) = (10, 2);
    pub const TOAST: (u8, i8) = (16, 5);
    pub const POPUP: (u8, i8) = (18, 6);
    pub const DIALOG: (u8, i8) = (22, 7);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// token 是契约：改了值必须同步 `ui29-tokens.md` 和测量基线
    #[test]
    fn tokens_are_stable() {
        assert_eq!(space::HAIR, 2.0);
        assert_eq!(space::XS, 4.0);
        assert_eq!(space::M, 6.0);
        assert_eq!(space::L, 8.0);
        assert_eq!(space::XL, 12.0);
        assert_eq!(space::XXL, 16.0);
        assert_eq!(space::XXXL, 24.0);
        // 间距必须是 2 的整数倍（栅格自证）
        for v in [
            space::HAIR,
            space::XS,
            space::M,
            space::L,
            space::XL,
            space::XXL,
            space::XXXL,
        ] {
            assert_eq!((v / 2.0).fract(), 0.0, "间距 {v} 不在 2pt 栅格上");
        }
        assert_eq!(radius::SM, 2.0);
        assert_eq!(radius::MD, 3.0);
        assert_eq!(radius::LG, 4.0);
        assert_eq!(radius::PILL, 6.0);
        assert_eq!(radius::CARD, 8.0);
        assert_eq!(stroke::HAIR, 1.0);
        assert_eq!(stroke::FOCUS, 1.5);
        assert_eq!(text::SMALL, 11.0);
        assert_eq!(text::BODY, 12.0);
        assert_eq!(text::TITLE, 13.0);
        assert_eq!(text::H2, 14.0);
        assert_eq!(text::H1, 16.0);
        assert_eq!(text::DISPLAY, 20.0);
        assert_eq!(size::BTN_MIN_W, 75.0);
        assert_eq!(size::BTN_H, 24.0);
        assert_eq!(size::SHEET_TAB_H, 32.0);
        assert_eq!(size::SHEET_TAB_PAD, 26.0);
        assert_eq!(icon::XS, 12.0);
        assert_eq!(icon::S, 16.0);
        assert_eq!(icon::M, 20.0);
        assert_eq!(icon::L, 24.0);
        assert_eq!(icon::XL, 32.0);
    }

    #[test]
    fn surface_and_elevation_tokens_are_consistent() {
        assert_eq!(surface::CONTROL_R as f32, radius::LG);
        assert_eq!(surface::PILL_R as f32, radius::PILL);
        assert_eq!(surface::CARD_R as f32, radius::CARD);
        assert_eq!(surface::DIALOG_R as f32, radius::CARD);
        assert_eq!(surface::COMPACT_RIBBON_H, 38.0);
        for (blur, y_off) in [
            elevation::CARD,
            elevation::TOAST,
            elevation::POPUP,
            elevation::DIALOG,
        ] {
            assert!(blur > 0 && y_off > 0);
        }
        assert!(elevation::CARD.0 < elevation::POPUP.0);
        assert!(elevation::POPUP.0 <= elevation::DIALOG.0);
    }
}
