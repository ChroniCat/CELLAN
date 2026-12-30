//! 文本框（drawing 里的 `<xdr:sp>` 且 `cNvSpPr txBox="1"`）。
//!
//! Excel 把文本框存成 drawing 部件里的一个锚点 + 形状：
//! `twoCellAnchor(from/to 各 4 个数) → xdr:sp → spPr(填充/边框) + txBody(文字/字号)`。
//! 这里按 `twoCellAnchor` 原样保存（EMU 偏移），渲染时再用列宽行高换算成像素，
//! 因此「保存 → Excel 打开 → 再改」不会因为我们只记整格而漂移。

use crate::package_rels as rels;
use crate::layout::Axis;
use std::path::Path;

/// 1 像素 = 9525 EMU（96 DPI）
pub const EMU_PER_PX: f64 = 9525.0;

pub fn px_to_emu(v: f32) -> i64 {
    (v as f64 * EMU_PER_PX).round() as i64
}
pub fn emu_to_px(v: i64) -> f32 {
    (v as f64 / EMU_PER_PX) as f32
}

/// 千分之一磅（`sz="1800"` = 18 磅）
pub fn pt_to_sz(pt: f32) -> i64 {
    (pt * 100.0).round() as i64
}
pub fn sz_to_pt(sz: i64) -> f32 {
    sz as f32 / 100.0
}

/// 形状库分类（对标 WPS 插入 → 形状 7 大分类）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShapeCategory {
    Lines,
    Rectangles,
    Basic,
    BlockArrows,
    Flowchart,
    StarsAndBanners,
    Callouts,
}

impl ShapeCategory {
    pub const ALL: [ShapeCategory; 7] = [
        ShapeCategory::Lines,
        ShapeCategory::Rectangles,
        ShapeCategory::Basic,
        ShapeCategory::BlockArrows,
        ShapeCategory::Flowchart,
        ShapeCategory::StarsAndBanners,
        ShapeCategory::Callouts,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Lines => "线条",
            Self::Rectangles => "矩形",
            Self::Basic => "基本形状",
            Self::BlockArrows => "箭头总汇",
            Self::Flowchart => "流程图",
            Self::StarsAndBanners => "星与旗帜",
            Self::Callouts => "标注",
        }
    }

    pub fn label_en(self) -> &'static str {
        match self {
            Self::Lines => "Lines",
            Self::Rectangles => "Rectangles",
            Self::Basic => "Basic Shapes",
            Self::BlockArrows => "Block Arrows",
            Self::Flowchart => "Flowchart",
            Self::StarsAndBanners => "Stars & Banners",
            Self::Callouts => "Callouts",
        }
    }
}

/// 轮廓虚线线型（对应 OOXML `<a:prstDash val="..."/>`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash, serde::Serialize, serde::Deserialize)]
pub enum ShapeLineDash {
    #[default]
    Solid,
    Dash,
    Dot,
    DashDot,
    LongDash,
}

impl ShapeLineDash {
    pub const ALL: [ShapeLineDash; 5] = [
        Self::Solid,
        Self::Dash,
        Self::Dot,
        Self::DashDot,
        Self::LongDash,
    ];

    pub fn ooxml_val(self) -> &'static str {
        match self {
            Self::Solid => "solid",
            Self::Dash => "dash",
            Self::Dot => "sysDot",
            Self::DashDot => "dashDot",
            Self::LongDash => "lgDash",
        }
    }

    pub fn from_ooxml(val: &str) -> Self {
        match val.trim() {
            "dash" | "sysDash" => Self::Dash,
            "dot" | "sysDot" => Self::Dot,
            "dashDot" | "sysDashDot" | "sysDashDotDot" | "lgDashDot" | "lgDashDotDot" => {
                Self::DashDot
            }
            "lgDash" => Self::LongDash,
            _ => Self::Solid,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Solid => "实线",
            Self::Dash => "短虚线",
            Self::Dot => "点线",
            Self::DashDot => "点划线",
            Self::LongDash => "长虚线",
        }
    }

    pub fn label_en(self) -> &'static str {
        match self {
            Self::Solid => "Solid",
            Self::Dash => "Dash",
            Self::Dot => "Dot",
            Self::DashDot => "Dash Dot",
            Self::LongDash => "Long Dash",
        }
    }
}

/// 线条端点箭头样式（对应 OOXML `<a:headEnd>` / `<a:tailEnd>`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash, serde::Serialize, serde::Deserialize)]
pub enum ShapeArrowEnd {
    #[default]
    None,
    Triangle,
    Stealth,
    Open,
    Oval,
    Diamond,
}

impl ShapeArrowEnd {
    pub const ALL: [ShapeArrowEnd; 6] = [
        Self::None,
        Self::Triangle,
        Self::Stealth,
        Self::Open,
        Self::Oval,
        Self::Diamond,
    ];

    pub fn ooxml_type(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Triangle => "triangle",
            Self::Stealth => "stealth",
            Self::Open => "arrow",
            Self::Oval => "oval",
            Self::Diamond => "diamond",
        }
    }

    pub fn from_ooxml(val: &str) -> Self {
        match val.trim() {
            "triangle" => Self::Triangle,
            "stealth" => Self::Stealth,
            "arrow" => Self::Open,
            "oval" => Self::Oval,
            "diamond" => Self::Diamond,
            _ => Self::None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "无箭头",
            Self::Triangle => "三角箭头",
            Self::Stealth => "燕尾箭头",
            Self::Open => "开放箭头",
            Self::Oval => "圆点端点",
            Self::Diamond => "菱形端点",
        }
    }

    pub fn label_en(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Triangle => "Triangle",
            Self::Stealth => "Stealth",
            Self::Open => "Open Arrow",
            Self::Oval => "Oval",
            Self::Diamond => "Diamond",
        }
    }
}

/// 向量形状类别（对应 OOXML `<a:prstGeom prst="..."/>`，完整覆盖 WPS 7 大类 52 种形状）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash, serde::Serialize, serde::Deserialize)]
pub enum ShapeKind {
    // 线条 (6)
    Line,
    ArrowLine,
    DoubleArrowLine,
    ElbowConnector,
    ElbowArrowConnector,
    CurvedConnector,
    // 矩形 (6)
    #[default]
    TextBox,
    Rect,
    RoundedRect,
    SnipSingleCornerRect,
    SnipSameSideRect,
    RoundSingleCornerRect,
    // 基本形状 (16)
    Ellipse,
    Triangle,
    RightTriangle,
    Parallelogram,
    Trapezoid,
    Diamond,
    Pentagon,
    Hexagon,
    Octagon,
    Plus,
    Donut,
    Heart,
    LightningBolt,
    Cloud,
    LeftBrace,
    RightBrace,
    // 箭头总汇 (9)
    RightArrow,
    LeftArrow,
    UpArrow,
    DownArrow,
    LeftRightArrow,
    UpDownArrow,
    QuadArrow,
    Chevron,
    PentagonArrow,
    // 流程图 (6)
    FlowProcess,
    FlowDecision,
    FlowData,
    FlowTerminator,
    FlowDocument,
    FlowDatabase,
    // 星与旗帜 (5)
    Star4,
    Star5,
    Star6,
    Star8,
    RibbonBanner,
    // 标注 (4)
    Callout,
    RectCallout,
    OvalCallout,
    CloudCallout,
}

impl ShapeKind {
    pub const ALL: [ShapeKind; 52] = [
        // 线条
        Self::Line,
        Self::ArrowLine,
        Self::DoubleArrowLine,
        Self::ElbowConnector,
        Self::ElbowArrowConnector,
        Self::CurvedConnector,
        // 矩形
        Self::TextBox,
        Self::Rect,
        Self::RoundedRect,
        Self::SnipSingleCornerRect,
        Self::SnipSameSideRect,
        Self::RoundSingleCornerRect,
        // 基本形状
        Self::Ellipse,
        Self::Triangle,
        Self::RightTriangle,
        Self::Parallelogram,
        Self::Trapezoid,
        Self::Diamond,
        Self::Pentagon,
        Self::Hexagon,
        Self::Octagon,
        Self::Plus,
        Self::Donut,
        Self::Heart,
        Self::LightningBolt,
        Self::Cloud,
        Self::LeftBrace,
        Self::RightBrace,
        // 箭头总汇
        Self::RightArrow,
        Self::LeftArrow,
        Self::UpArrow,
        Self::DownArrow,
        Self::LeftRightArrow,
        Self::UpDownArrow,
        Self::QuadArrow,
        Self::Chevron,
        Self::PentagonArrow,
        // 流程图
        Self::FlowProcess,
        Self::FlowDecision,
        Self::FlowData,
        Self::FlowTerminator,
        Self::FlowDocument,
        Self::FlowDatabase,
        // 星与旗帜
        Self::Star4,
        Self::Star5,
        Self::Star6,
        Self::Star8,
        Self::RibbonBanner,
        // 标注
        Self::Callout,
        Self::RectCallout,
        Self::OvalCallout,
        Self::CloudCallout,
    ];

    pub const DEFAULT_RECENT: [ShapeKind; 12] = [
        Self::TextBox,
        Self::Line,
        Self::ArrowLine,
        Self::Rect,
        Self::RoundedRect,
        Self::Ellipse,
        Self::Triangle,
        Self::Diamond,
        Self::RightArrow,
        Self::Star5,
        Self::Callout,
        Self::ElbowArrowConnector,
    ];

    pub const LINES: [ShapeKind; 6] = [
        Self::Line,
        Self::ArrowLine,
        Self::DoubleArrowLine,
        Self::ElbowConnector,
        Self::ElbowArrowConnector,
        Self::CurvedConnector,
    ];

    pub const RECTANGLES: [ShapeKind; 6] = [
        Self::TextBox,
        Self::Rect,
        Self::RoundedRect,
        Self::SnipSingleCornerRect,
        Self::SnipSameSideRect,
        Self::RoundSingleCornerRect,
    ];

    pub const BASIC: [ShapeKind; 16] = [
        Self::Ellipse,
        Self::Triangle,
        Self::RightTriangle,
        Self::Parallelogram,
        Self::Trapezoid,
        Self::Diamond,
        Self::Pentagon,
        Self::Hexagon,
        Self::Octagon,
        Self::Plus,
        Self::Donut,
        Self::Heart,
        Self::LightningBolt,
        Self::Cloud,
        Self::LeftBrace,
        Self::RightBrace,
    ];

    pub const BLOCK_ARROWS: [ShapeKind; 9] = [
        Self::RightArrow,
        Self::LeftArrow,
        Self::UpArrow,
        Self::DownArrow,
        Self::LeftRightArrow,
        Self::UpDownArrow,
        Self::QuadArrow,
        Self::Chevron,
        Self::PentagonArrow,
    ];

    pub const FLOWCHART: [ShapeKind; 6] = [
        Self::FlowProcess,
        Self::FlowDecision,
        Self::FlowData,
        Self::FlowTerminator,
        Self::FlowDocument,
        Self::FlowDatabase,
    ];

    pub const STARS_AND_BANNERS: [ShapeKind; 5] = [
        Self::Star4,
        Self::Star5,
        Self::Star6,
        Self::Star8,
        Self::RibbonBanner,
    ];

    pub const CALLOUTS: [ShapeKind; 4] = [
        Self::Callout,
        Self::RectCallout,
        Self::OvalCallout,
        Self::CloudCallout,
    ];

    pub fn by_category(cat: ShapeCategory) -> &'static [ShapeKind] {
        match cat {
            ShapeCategory::Lines => &Self::LINES,
            ShapeCategory::Rectangles => &Self::RECTANGLES,
            ShapeCategory::Basic => &Self::BASIC,
            ShapeCategory::BlockArrows => &Self::BLOCK_ARROWS,
            ShapeCategory::Flowchart => &Self::FLOWCHART,
            ShapeCategory::StarsAndBanners => &Self::STARS_AND_BANNERS,
            ShapeCategory::Callouts => &Self::CALLOUTS,
        }
    }

    pub fn category(self) -> ShapeCategory {
        match self {
            Self::Line
            | Self::ArrowLine
            | Self::DoubleArrowLine
            | Self::ElbowConnector
            | Self::ElbowArrowConnector
            | Self::CurvedConnector => ShapeCategory::Lines,
            Self::TextBox
            | Self::Rect
            | Self::RoundedRect
            | Self::SnipSingleCornerRect
            | Self::SnipSameSideRect
            | Self::RoundSingleCornerRect => ShapeCategory::Rectangles,
            Self::Ellipse
            | Self::Triangle
            | Self::RightTriangle
            | Self::Parallelogram
            | Self::Trapezoid
            | Self::Diamond
            | Self::Pentagon
            | Self::Hexagon
            | Self::Octagon
            | Self::Plus
            | Self::Donut
            | Self::Heart
            | Self::LightningBolt
            | Self::Cloud
            | Self::LeftBrace
            | Self::RightBrace => ShapeCategory::Basic,
            Self::RightArrow
            | Self::LeftArrow
            | Self::UpArrow
            | Self::DownArrow
            | Self::LeftRightArrow
            | Self::UpDownArrow
            | Self::QuadArrow
            | Self::Chevron
            | Self::PentagonArrow => ShapeCategory::BlockArrows,
            Self::FlowProcess
            | Self::FlowDecision
            | Self::FlowData
            | Self::FlowTerminator
            | Self::FlowDocument
            | Self::FlowDatabase => ShapeCategory::Flowchart,
            Self::Star4 | Self::Star5 | Self::Star6 | Self::Star8 | Self::RibbonBanner => {
                ShapeCategory::StarsAndBanners
            }
            Self::Callout | Self::RectCallout | Self::OvalCallout | Self::CloudCallout => {
                ShapeCategory::Callouts
            }
        }
    }

    /// 是否为线条/连接符类型（使用起止双端点手柄、不强制最小填充盒宽高、默认无填充）。
    pub const fn is_line_like(self) -> bool {
        matches!(
            self,
            Self::Line
                | Self::ArrowLine
                | Self::DoubleArrowLine
                | Self::ElbowConnector
                | Self::ElbowArrowConnector
                | Self::CurvedConnector
        )
    }

    /// 是否为开放轮廓形状（仅描边无封闭填充，例如线条与大括号）。
    pub const fn is_open_stroke(self) -> bool {
        self.is_line_like() || matches!(self, Self::LeftBrace | Self::RightBrace)
    }

    /// 查询该形状类型的单一真源能力矩阵（与几何渲染、交互手柄及 OOXML 序列化严格一致）。
    pub const fn capabilities(self) -> ShapeCapabilities {
        const fn closed_plain() -> ShapeCapabilities {
            ShapeCapabilities {
                supports_fill: true,
                supports_no_outline: true,
                supports_text: true,
                supports_arrows: false,
                supports_rotation: true,
                uses_line_endpoints: false,
                supports_adj1: false,
                supports_adj2: false,
                adj_handle_count: 0,
                adj1_range: None,
                adj2_range: None,
            }
        }
        const fn closed_adj1(range: (f32, f32)) -> ShapeCapabilities {
            ShapeCapabilities {
                supports_fill: true,
                supports_no_outline: true,
                supports_text: true,
                supports_arrows: false,
                supports_rotation: true,
                uses_line_endpoints: false,
                supports_adj1: true,
                supports_adj2: false,
                adj_handle_count: 1,
                adj1_range: Some(range),
                adj2_range: None,
            }
        }
        const fn closed_adj2(
            r1: (f32, f32),
            r2: (f32, f32),
            handle_count: u8,
        ) -> ShapeCapabilities {
            ShapeCapabilities {
                supports_fill: true,
                supports_no_outline: true,
                supports_text: true,
                supports_arrows: false,
                supports_rotation: true,
                uses_line_endpoints: false,
                supports_adj1: true,
                supports_adj2: true,
                adj_handle_count: handle_count,
                adj1_range: Some(r1),
                adj2_range: Some(r2),
            }
        }

        match self {
            // 1. 直线类（开放描边、双端点手柄、支持端点箭头、不支持填充/正文/旋转/黄点）
            Self::Line | Self::ArrowLine | Self::DoubleArrowLine => ShapeCapabilities {
                supports_fill: false,
                supports_no_outline: false,
                supports_text: false,
                supports_arrows: true,
                supports_rotation: false,
                uses_line_endpoints: true,
                supports_adj1: false,
                supports_adj2: false,
                adj_handle_count: 0,
                adj1_range: None,
                adj2_range: None,
            },
            // 2. 可调折线/曲线连接符（开放描边、双端点手柄、支持端点箭头与单黄点 adj1）
            Self::ElbowConnector | Self::ElbowArrowConnector | Self::CurvedConnector => {
                ShapeCapabilities {
                    supports_fill: false,
                    supports_no_outline: false,
                    supports_text: false,
                    supports_arrows: true,
                    supports_rotation: false,
                    uses_line_endpoints: true,
                    supports_adj1: true,
                    supports_adj2: false,
                    adj_handle_count: 1,
                    adj1_range: Some((0.05, 0.95)),
                    adj2_range: None,
                }
            }
            // 3. 开放轮廓基本形状（大括号：无填充、不可去轮廓、支持正文与旋转、无端点箭头与黄点）
            Self::LeftBrace | Self::RightBrace => ShapeCapabilities {
                supports_fill: false,
                supports_no_outline: false,
                supports_text: true,
                supports_arrows: false,
                supports_rotation: true,
                uses_line_endpoints: false,
                supports_adj1: false,
                supports_adj2: false,
                adj_handle_count: 0,
                adj1_range: None,
                adj2_range: None,
            },
            // 4. 闭合无黄点变形形状
            Self::TextBox
            | Self::Rect
            | Self::Ellipse
            | Self::RightTriangle
            | Self::Diamond
            | Self::Pentagon
            | Self::Heart
            | Self::LightningBolt
            | Self::Cloud
            | Self::QuadArrow
            | Self::FlowProcess
            | Self::FlowDecision
            | Self::FlowData
            | Self::FlowTerminator
            | Self::FlowDocument
            | Self::FlowDatabase
            | Self::RibbonBanner => closed_plain(),
            // 5. 闭合单黄点变形形状（adj1）
            Self::RoundedRect
            | Self::RoundSingleCornerRect
            | Self::SnipSingleCornerRect
            | Self::SnipSameSideRect => closed_adj1((0.0, 0.5)),
            Self::Triangle => closed_adj1((0.0, 1.0)),
            Self::Parallelogram => closed_adj1((0.0, 0.48)),
            Self::Trapezoid | Self::Hexagon | Self::Octagon => closed_adj1((0.05, 0.45)),
            Self::Plus => closed_adj1((0.10, 0.85)),
            Self::Donut => closed_adj1((0.08, 0.46)),
            Self::Star4 | Self::Star5 | Self::Star6 | Self::Star8 => closed_adj1((0.12, 0.85)),
            Self::Chevron | Self::PentagonArrow => closed_adj1((0.06, 0.60)),
            // 6. 闭合双独立黄点块状箭头（adj1 杆厚 + adj2 箭头长）
            Self::RightArrow | Self::LeftArrow | Self::UpArrow | Self::DownArrow => {
                closed_adj2((0.15, 0.92), (0.10, 0.88), 2)
            }
            Self::LeftRightArrow | Self::UpDownArrow => closed_adj2((0.15, 0.92), (0.10, 0.48), 2),
            // 7. 闭合双轴尖端标注（单个黄点同时拖控 adj1 / adj2）
            Self::Callout | Self::RectCallout | Self::OvalCallout | Self::CloudCallout => {
                closed_adj2((-2.5, 2.5), (-2.5, 2.5), 1)
            }
        }
    }

    /// 默认端点箭头 `(head_arrow, tail_arrow)`。
    pub fn default_arrows(self) -> (ShapeArrowEnd, ShapeArrowEnd) {
        match self {
            Self::ArrowLine | Self::ElbowArrowConnector => {
                (ShapeArrowEnd::None, ShapeArrowEnd::Triangle)
            }
            Self::DoubleArrowLine => (ShapeArrowEnd::Triangle, ShapeArrowEnd::Triangle),
            _ => (ShapeArrowEnd::None, ShapeArrowEnd::None),
        }
    }

    /// 单击画布插入时的舒适默认尺寸 `(width_px, height_px)`。
    pub fn default_size_px(self) -> (f32, f32) {
        match self {
            Self::TextBox => (180.0, 64.0),
            Self::Line | Self::ArrowLine | Self::DoubleArrowLine => (160.0, 0.0),
            Self::ElbowConnector | Self::ElbowArrowConnector | Self::CurvedConnector => {
                (160.0, 64.0)
            }
            Self::LeftBrace | Self::RightBrace => (32.0, 110.0),
            Self::Ellipse
            | Self::Triangle
            | Self::RightTriangle
            | Self::Diamond
            | Self::Pentagon
            | Self::Hexagon
            | Self::Octagon
            | Self::Plus
            | Self::Donut
            | Self::Heart
            | Self::LightningBolt
            | Self::QuadArrow
            | Self::Star4
            | Self::Star5
            | Self::Star6
            | Self::Star8
            | Self::FlowDecision => (108.0, 108.0),
            Self::UpArrow | Self::DownArrow | Self::UpDownArrow => (68.0, 128.0),
            Self::FlowDatabase => (108.0, 92.0),
            Self::Callout | Self::RectCallout | Self::OvalCallout | Self::CloudCallout => {
                (168.0, 88.0)
            }
            _ => (160.0, 72.0),
        }
    }

    /// 默认形状变形控制参数 `(adj1, adj2)`（归一化比例）。
    pub fn default_adjs(self) -> (Option<f32>, Option<f32>) {
        match self {
            Self::RoundedRect | Self::RoundSingleCornerRect => (Some(0.18), None),
            Self::SnipSingleCornerRect | Self::SnipSameSideRect => (Some(0.20), None),
            Self::Triangle => (Some(0.50), None),
            Self::Parallelogram => (Some(0.22), None),
            Self::Trapezoid => (Some(0.20), None),
            Self::Hexagon => (Some(0.22), None),
            Self::Octagon => (Some(0.29), None),
            Self::Plus => (Some(0.32), None),
            Self::Donut => (Some(0.28), None),
            Self::RightArrow
            | Self::LeftArrow
            | Self::UpArrow
            | Self::DownArrow
            | Self::LeftRightArrow
            | Self::UpDownArrow => (Some(0.50), Some(0.36)),
            Self::Chevron | Self::PentagonArrow => (Some(0.25), None),
            Self::Star4 => (Some(0.34), None),
            Self::Star5 => (Some(0.382), None),
            Self::Star6 => (Some(0.52), None),
            Self::Star8 => (Some(0.58), None),
            Self::ElbowConnector | Self::ElbowArrowConnector | Self::CurvedConnector => {
                (Some(0.50), None)
            }
            Self::Callout | Self::RectCallout | Self::OvalCallout | Self::CloudCallout => {
                (Some(-0.34), Some(0.76))
            }
            _ => (None, None),
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            Self::Line => "Line",
            Self::ArrowLine => "ArrowLine",
            Self::DoubleArrowLine => "DoubleArrowLine",
            Self::ElbowConnector => "ElbowConnector",
            Self::ElbowArrowConnector => "ElbowArrowConnector",
            Self::CurvedConnector => "CurvedConnector",
            Self::TextBox => "TextBox",
            Self::Rect => "Rect",
            Self::RoundedRect => "RoundedRect",
            Self::SnipSingleCornerRect => "SnipSingleCornerRect",
            Self::SnipSameSideRect => "SnipSameSideRect",
            Self::RoundSingleCornerRect => "RoundSingleCornerRect",
            Self::Ellipse => "Ellipse",
            Self::Triangle => "Triangle",
            Self::RightTriangle => "RightTriangle",
            Self::Parallelogram => "Parallelogram",
            Self::Trapezoid => "Trapezoid",
            Self::Diamond => "Diamond",
            Self::Pentagon => "Pentagon",
            Self::Hexagon => "Hexagon",
            Self::Octagon => "Octagon",
            Self::Plus => "Plus",
            Self::Donut => "Donut",
            Self::Heart => "Heart",
            Self::LightningBolt => "LightningBolt",
            Self::Cloud => "Cloud",
            Self::LeftBrace => "LeftBrace",
            Self::RightBrace => "RightBrace",
            Self::RightArrow => "RightArrow",
            Self::LeftArrow => "LeftArrow",
            Self::UpArrow => "UpArrow",
            Self::DownArrow => "DownArrow",
            Self::LeftRightArrow => "LeftRightArrow",
            Self::UpDownArrow => "UpDownArrow",
            Self::QuadArrow => "QuadArrow",
            Self::Chevron => "Chevron",
            Self::PentagonArrow => "PentagonArrow",
            Self::FlowProcess => "FlowProcess",
            Self::FlowDecision => "FlowDecision",
            Self::FlowData => "FlowData",
            Self::FlowTerminator => "FlowTerminator",
            Self::FlowDocument => "FlowDocument",
            Self::FlowDatabase => "FlowDatabase",
            Self::Star4 => "Star4",
            Self::Star5 => "Star5",
            Self::Star6 => "Star6",
            Self::Star8 => "Star8",
            Self::RibbonBanner => "RibbonBanner",
            Self::Callout => "Callout",
            Self::RectCallout => "RectCallout",
            Self::OvalCallout => "OvalCallout",
            Self::CloudCallout => "CloudCallout",
        }
    }

    pub fn from_tag(tag: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|k| k.tag() == tag.trim())
    }

    pub fn prst_geom(self) -> &'static str {
        match self {
            Self::Line | Self::ArrowLine | Self::DoubleArrowLine => "line",
            Self::ElbowConnector | Self::ElbowArrowConnector => "bentConnector3",
            Self::CurvedConnector => "curvedConnector3",
            Self::TextBox | Self::Rect => "rect",
            Self::RoundedRect => "roundRect",
            Self::SnipSingleCornerRect => "snip1Rect",
            Self::SnipSameSideRect => "snip2SameRect",
            Self::RoundSingleCornerRect => "round1Rect",
            Self::Ellipse => "ellipse",
            Self::Triangle => "triangle",
            Self::RightTriangle => "rtTriangle",
            Self::Parallelogram => "parallelogram",
            Self::Trapezoid => "trapezoid",
            Self::Diamond => "diamond",
            Self::Pentagon => "pentagon",
            Self::Hexagon => "hexagon",
            Self::Octagon => "octagon",
            Self::Plus => "plus",
            Self::Donut => "donut",
            Self::Heart => "heart",
            Self::LightningBolt => "lightningBolt",
            Self::Cloud => "cloud",
            Self::LeftBrace => "leftBrace",
            Self::RightBrace => "rightBrace",
            Self::RightArrow => "rightArrow",
            Self::LeftArrow => "leftArrow",
            Self::UpArrow => "upArrow",
            Self::DownArrow => "downArrow",
            Self::LeftRightArrow => "leftRightArrow",
            Self::UpDownArrow => "upDownArrow",
            Self::QuadArrow => "quadArrow",
            Self::Chevron => "chevron",
            Self::PentagonArrow => "homePlate",
            Self::FlowProcess => "flowChartProcess",
            Self::FlowDecision => "flowChartDecision",
            Self::FlowData => "flowChartInputOutput",
            Self::FlowTerminator => "flowChartTerminator",
            Self::FlowDocument => "flowChartDocument",
            Self::FlowDatabase => "flowChartMagneticDisk",
            Self::Star4 => "star4",
            Self::Star5 => "star5",
            Self::Star6 => "star6",
            Self::Star8 => "star8",
            Self::RibbonBanner => "ribbon2",
            Self::Callout => "wedgeRoundRectCallout",
            Self::RectCallout => "wedgeRectCallout",
            Self::OvalCallout => "wedgeEllipseCallout",
            Self::CloudCallout => "cloudCallout",
        }
    }

    pub fn from_prst(prst: &str, is_tx_box: bool) -> Self {
        Self::from_prst_with_arrows(prst, is_tx_box, ShapeArrowEnd::None, ShapeArrowEnd::None)
    }

    pub fn from_prst_with_arrows(
        prst: &str,
        is_tx_box: bool,
        head_arrow: ShapeArrowEnd,
        tail_arrow: ShapeArrowEnd,
    ) -> Self {
        match prst.trim() {
            "line" | "straightConnector1" => match (head_arrow, tail_arrow) {
                (ShapeArrowEnd::None, ShapeArrowEnd::None) => Self::Line,
                (ShapeArrowEnd::None, _) => Self::ArrowLine,
                (_, ShapeArrowEnd::None) => Self::ArrowLine,
                _ => Self::DoubleArrowLine,
            },
            "bentConnector2" | "bentConnector3" | "bentConnector4" | "bentConnector5" => {
                if head_arrow != ShapeArrowEnd::None || tail_arrow != ShapeArrowEnd::None {
                    Self::ElbowArrowConnector
                } else {
                    Self::ElbowConnector
                }
            }
            "curvedConnector2" | "curvedConnector3" | "curvedConnector4" | "curvedConnector5" => {
                Self::CurvedConnector
            }
            "roundRect" | "round2SameRect" | "round2DiagRect" => Self::RoundedRect,
            "snip1Rect" => Self::SnipSingleCornerRect,
            "snip2SameRect" | "snip2DiagRect" | "snipRoundRect" => Self::SnipSameSideRect,
            "round1Rect" => Self::RoundSingleCornerRect,
            "ellipse" => Self::Ellipse,
            "triangle" => Self::Triangle,
            "rtTriangle" => Self::RightTriangle,
            "parallelogram" => Self::Parallelogram,
            "trapezoid" => Self::Trapezoid,
            "diamond" => Self::Diamond,
            "pentagon" => Self::Pentagon,
            "hexagon" => Self::Hexagon,
            "octagon" => Self::Octagon,
            "plus" | "mathPlus" => Self::Plus,
            "donut" => Self::Donut,
            "heart" => Self::Heart,
            "lightningBolt" => Self::LightningBolt,
            "cloud" => Self::Cloud,
            "leftBrace" | "leftBracket" => Self::LeftBrace,
            "rightBrace" | "rightBracket" => Self::RightBrace,
            "rightArrow" => Self::RightArrow,
            "leftArrow" => Self::LeftArrow,
            "upArrow" => Self::UpArrow,
            "downArrow" => Self::DownArrow,
            "leftRightArrow" => Self::LeftRightArrow,
            "upDownArrow" => Self::UpDownArrow,
            "quadArrow" => Self::QuadArrow,
            "chevron" => Self::Chevron,
            "homePlate" => Self::PentagonArrow,
            "flowChartProcess" => Self::FlowProcess,
            "flowChartDecision" => Self::FlowDecision,
            "flowChartInputOutput" => Self::FlowData,
            "flowChartTerminator" => Self::FlowTerminator,
            "flowChartDocument" => Self::FlowDocument,
            "flowChartMagneticDisk" | "can" => Self::FlowDatabase,
            "star4" => Self::Star4,
            "star5" => Self::Star5,
            "star6" => Self::Star6,
            "star8" | "star10" | "star12" | "star16" | "star24" | "star32" => Self::Star8,
            "ribbon" | "ribbon2" | "ellipseRibbon" | "ellipseRibbon2" => Self::RibbonBanner,
            "wedgeRoundRectCallout" => Self::Callout,
            "wedgeRectCallout" | "callout1" | "callout2" | "callout3" => Self::RectCallout,
            "wedgeEllipseCallout" => Self::OvalCallout,
            "cloudCallout" => Self::CloudCallout,
            _ if is_tx_box => Self::TextBox,
            _ => Self::Rect,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Line => "直线",
            Self::ArrowLine => "箭头直线",
            Self::DoubleArrowLine => "双箭头直线",
            Self::ElbowConnector => "肘形连接符",
            Self::ElbowArrowConnector => "肘形箭头连接符",
            Self::CurvedConnector => "曲线连接符",
            Self::TextBox => "文本框",
            Self::Rect => "矩形",
            Self::RoundedRect => "圆角矩形",
            Self::SnipSingleCornerRect => "剪去单角的矩形",
            Self::SnipSameSideRect => "剪去同侧角的矩形",
            Self::RoundSingleCornerRect => "单圆角矩形",
            Self::Ellipse => "椭圆",
            Self::Triangle => "等腰三角形",
            Self::RightTriangle => "直角三角形",
            Self::Parallelogram => "平行四边形",
            Self::Trapezoid => "梯形",
            Self::Diamond => "菱形",
            Self::Pentagon => "正五边形",
            Self::Hexagon => "六边形",
            Self::Octagon => "八边形",
            Self::Plus => "十字形",
            Self::Donut => "同心圆",
            Self::Heart => "心形",
            Self::LightningBolt => "闪电形",
            Self::Cloud => "云形",
            Self::LeftBrace => "左大括号",
            Self::RightBrace => "右大括号",
            Self::RightArrow => "右箭头",
            Self::LeftArrow => "左箭头",
            Self::UpArrow => "上箭头",
            Self::DownArrow => "下箭头",
            Self::LeftRightArrow => "左右箭头",
            Self::UpDownArrow => "上下箭头",
            Self::QuadArrow => "十字箭头",
            Self::Chevron => "燕尾形箭头",
            Self::PentagonArrow => "五边形箭头",
            Self::FlowProcess => "流程图：过程",
            Self::FlowDecision => "流程图：判断",
            Self::FlowData => "流程图：数据",
            Self::FlowTerminator => "流程图：终止",
            Self::FlowDocument => "流程图：文档",
            Self::FlowDatabase => "流程图：数据库",
            Self::Star4 => "四角星",
            Self::Star5 => "五角星",
            Self::Star6 => "六角星",
            Self::Star8 => "八角星",
            Self::RibbonBanner => "丝带横幅",
            Self::Callout => "圆角矩形标注",
            Self::RectCallout => "矩形标注",
            Self::OvalCallout => "椭圆形标注",
            Self::CloudCallout => "云形标注",
        }
    }

    pub fn label_en(self) -> &'static str {
        match self {
            Self::Line => "Line",
            Self::ArrowLine => "Line Arrow",
            Self::DoubleArrowLine => "Double Arrow Line",
            Self::ElbowConnector => "Elbow Connector",
            Self::ElbowArrowConnector => "Elbow Arrow Connector",
            Self::CurvedConnector => "Curved Connector",
            Self::TextBox => "Text Box",
            Self::Rect => "Rectangle",
            Self::RoundedRect => "Rounded Rectangle",
            Self::SnipSingleCornerRect => "Snip Single Corner Rect",
            Self::SnipSameSideRect => "Snip Same Side Corner Rect",
            Self::RoundSingleCornerRect => "Round Single Corner Rect",
            Self::Ellipse => "Oval",
            Self::Triangle => "Isosceles Triangle",
            Self::RightTriangle => "Right Triangle",
            Self::Parallelogram => "Parallelogram",
            Self::Trapezoid => "Trapezoid",
            Self::Diamond => "Diamond",
            Self::Pentagon => "Regular Pentagon",
            Self::Hexagon => "Hexagon",
            Self::Octagon => "Octagon",
            Self::Plus => "Cross",
            Self::Donut => "Donut",
            Self::Heart => "Heart",
            Self::LightningBolt => "Lightning Bolt",
            Self::Cloud => "Cloud",
            Self::LeftBrace => "Left Brace",
            Self::RightBrace => "Right Brace",
            Self::RightArrow => "Right Arrow",
            Self::LeftArrow => "Left Arrow",
            Self::UpArrow => "Up Arrow",
            Self::DownArrow => "Down Arrow",
            Self::LeftRightArrow => "Left-Right Arrow",
            Self::UpDownArrow => "Up-Down Arrow",
            Self::QuadArrow => "Quad Arrow",
            Self::Chevron => "Chevron",
            Self::PentagonArrow => "Pentagon Arrow",
            Self::FlowProcess => "Flowchart: Process",
            Self::FlowDecision => "Flowchart: Decision",
            Self::FlowData => "Flowchart: Data",
            Self::FlowTerminator => "Flowchart: Terminator",
            Self::FlowDocument => "Flowchart: Document",
            Self::FlowDatabase => "Flowchart: Database",
            Self::Star4 => "4-Point Star",
            Self::Star5 => "5-Point Star",
            Self::Star6 => "6-Point Star",
            Self::Star8 => "8-Point Star",
            Self::RibbonBanner => "Ribbon Banner",
            Self::Callout => "Rounded Rect Callout",
            Self::RectCallout => "Rectangular Callout",
            Self::OvalCallout => "Oval Callout",
            Self::CloudCallout => "Cloud Callout",
        }
    }
}

/// 某类矢量形状当前真实支持并会产生可见渲染/交互变化的属性能力矩阵（单一真源，防止 UI 出现无效果的“假按钮”）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapeCapabilities {
    /// 是否闭合可填充（支持填充色与填充不透明度；线条与大括号为开放轮廓，不支持填充）。
    pub supports_fill: bool,
    /// 是否允许“无轮廓”（开放轮廓无填充，去除轮廓后对象会不可见，不允许置空轮廓）。
    pub supports_no_outline: bool,
    /// 是否支持形状内文本内容、双击原地编辑与文本样式选项（线条/连接符不支持正文）。
    pub supports_text: bool,
    /// 是否支持起止端点箭头样式（`head_arrow` / `tail_arrow`，仅线条/连接符支持）。
    pub supports_arrows: bool,
    /// 是否支持包围盒旋转角度（`rot_deg` / 顶部旋转手柄 / 90° 旋转按钮；线条类通过双端点调节方向）。
    pub supports_rotation: bool,
    /// 画布交互是否采用起止双端点手柄而非 8 向缩放框（允许零宽/零高纯水平或垂直线）。
    pub uses_line_endpoints: bool,
    /// 是否支持黄色菱形调节点 1（`adj1` / OOXML `adj` 或 `adj1`）。
    pub supports_adj1: bool,
    /// 是否支持黄色菱形调节点 2（`adj2` / OOXML `adj2`）。
    pub supports_adj2: bool,
    /// 画布上显示的黄色菱形手柄数量（`0` / `1` / `2`；标注类单个手柄同时拖控 `adj1` 与 `adj2`）。
    pub adj_handle_count: u8,
    /// `adj1` 合法调节范围 `(min, max)`；不支持时为 `None`。
    pub adj1_range: Option<(f32, f32)>,
    /// `adj2` 合法调节范围 `(min, max)`；不支持时为 `None`。
    pub adj2_range: Option<(f32, f32)>,
}

/// 导入时模型无法完整表达的预设形状参数。只保留预设名及规范化的 gd 名称和公式，
/// 不携带源文档的前缀、扩展节点或其它形状属性。
#[derive(Debug, PartialEq)]
pub struct ImportedShapeGuides {
    kind: ShapeKind,
    adj1: Option<f32>,
    adj2: Option<f32>,
    preset: String,
    av_lst: String,
}

impl ImportedShapeGuides {
    pub(crate) fn kind(&self) -> ShapeKind {
        self.kind
    }

    pub(crate) fn adj1(&self) -> Option<f32> {
        self.adj1
    }

    pub(crate) fn adj2(&self) -> Option<f32> {
        self.adj2
    }

    pub(crate) fn preset(&self) -> &str {
        &self.preset
    }

    pub(crate) fn av_lst(&self) -> &str {
        &self.av_lst
    }

    pub(crate) fn is_valid_wire(preset: &str, av_lst: &str) -> bool {
        if preset.is_empty()
            || preset.len() > 128
            || !preset
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            || av_lst.len() > 16_384
        {
            return false;
        }
        if av_lst == "<a:avLst/>" {
            return true;
        }
        let Some(inner) = av_lst
            .strip_prefix("<a:avLst>")
            .and_then(|s| s.strip_suffix("</a:avLst>"))
        else {
            return false;
        };
        let (_, _, norm) = parse_av_lst(inner);
        norm == av_lst
    }

    pub(crate) fn from_wire(
        kind: ShapeKind,
        adj1: Option<f32>,
        adj2: Option<f32>,
        preset: String,
        av_lst: String,
    ) -> Option<Self> {
        if !Self::is_valid_wire(&preset, &av_lst) {
            return None;
        }
        Some(Self {
            kind,
            adj1,
            adj2,
            preset,
            av_lst,
        })
    }
}

/// Allocate the next stable OOXML `cNvPr/@id` for a newly created shape/textbox
/// on a sheet (`max(id) + 1`, with minimum `2`).
pub fn next_stable_textbox_id(tbs: &[TextBox]) -> u32 {
    tbs.iter()
        .map(|t| t.id)
        .max()
        .unwrap_or(1)
        .saturating_add(1)
        .max(2)
}

#[inline]
fn f32_eq(a: f32, b: f32) -> bool {
    a == b || (a.is_nan() && b.is_nan())
}

#[inline]
fn opt_f32_eq(a: Option<f32>, b: Option<f32>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => f32_eq(x, y),
        (None, None) => true,
        _ => false,
    }
}

#[derive(Clone, Debug)]
pub struct TextBox {
    /// cNvPr 的 id（写回时保持稳定，Excel 用它做对象标识）
    pub id: u32,
    /// 显示名（`文本框 1`）
    pub name: String,
    /// 形状类型（默认 `ShapeKind::TextBox`；完整支持 WPS 52 种矢量形状）
    pub kind: ShapeKind,
    /// 左上锚点：(列, 列内偏移 EMU, 行, 行内偏移 EMU)
    pub from: (u32, i64, u32, i64),
    /// 右下锚点（同上）
    pub to: (u32, i64, u32, i64),
    /// 行列增删时随格缩放、只移动还是固定（OOXML `editAs`）。新建的形状写作“只移动”。
    pub edit_as: AnchorEditAs,
    pub text: String,
    /// 字号（磅）
    pub size: f32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub color: [u8; 3],
    /// 填充色；None = 无填充（透明）
    pub fill: Option<[u8; 3]>,
    /// 填充不透明度（0..=255，默认 255 完全不透明）
    pub fill_alpha: u8,
    /// 边框色；None = 无边框
    pub line: Option<[u8; 3]>,
    /// 边框粗细（磅，默认 1.0 pt）
    pub line_width_pt: f32,
    /// 边框虚线线型
    pub line_dash: ShapeLineDash,
    /// 始端箭头样式（线条/连接符有效）
    pub head_arrow: ShapeArrowEnd,
    /// 末端箭头样式（线条/连接符有效）
    pub tail_arrow: ShapeArrowEnd,
    /// 旋转角度（度，`0.0..360.0`，顺时针）
    pub rot_deg: f32,
    /// 水平翻转（OOXML `xfrm/@flipH`）
    pub flip_h: bool,
    /// 垂直翻转（OOXML `xfrm/@flipV`）
    pub flip_v: bool,
    /// 黄色变形控制点参数 1（归一化比例，如圆角半径、箭头杆厚、标注尖端 X）
    pub adj1: Option<f32>,
    /// 黄色变形控制点参数 2（如箭头头长、标注尖端 Y）
    pub adj2: Option<f32>,
    /// 随形状克隆、撤销和新建 drawing 一起保留。重写时须先核对类型和变形参数。
    pub imported_guides: Option<std::sync::Arc<ImportedShapeGuides>>,
    /// 0 左 / 1 中 / 2 右
    pub align: u8,
    /// 垂直对齐：0 顶 / 1 居中 / 2 底
    pub v_align: u8,
    /// 自动换行（bodyPr wrap="square"）
    pub wrap: bool,
    /// 外阴影效果
    pub shadow: bool,
    /// 锁定纵横比（尺寸面板与拖拽缩放辅助）
    pub lock_aspect: bool,
    /// 形状公式链接引用（OOXML `<xdr:sp textlink="Sheet1!$A$1">`），空串表示无链接。
    pub textlink: String,
    /// 形状绑定宏名（OOXML `<xdr:sp macro="...">`），空串表示无绑定宏。
    pub macro_name: String,
}

impl PartialEq for TextBox {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            id,
            name,
            kind,
            from,
            to,
            edit_as,
            text,
            size,
            bold,
            italic,
            underline,
            color,
            fill,
            fill_alpha,
            line,
            line_width_pt,
            line_dash,
            head_arrow,
            tail_arrow,
            rot_deg,
            flip_h,
            flip_v,
            adj1,
            adj2,
            imported_guides,
            align,
            v_align,
            wrap,
            shadow,
            lock_aspect,
            textlink,
            macro_name,
        } = self;
        *id == other.id
            && *name == other.name
            && *kind == other.kind
            && *from == other.from
            && *to == other.to
            && *edit_as == other.edit_as
            && *text == other.text
            && f32_eq(*size, other.size)
            && *bold == other.bold
            && *italic == other.italic
            && *underline == other.underline
            && *color == other.color
            && *fill == other.fill
            && *fill_alpha == other.fill_alpha
            && *line == other.line
            && f32_eq(*line_width_pt, other.line_width_pt)
            && *line_dash == other.line_dash
            && *head_arrow == other.head_arrow
            && *tail_arrow == other.tail_arrow
            && f32_eq(*rot_deg, other.rot_deg)
            && *flip_h == other.flip_h
            && *flip_v == other.flip_v
            && opt_f32_eq(*adj1, other.adj1)
            && opt_f32_eq(*adj2, other.adj2)
            && *imported_guides == other.imported_guides
            && *align == other.align
            && *v_align == other.v_align
            && *wrap == other.wrap
            && *shadow == other.shadow
            && *lock_aspect == other.lock_aspect
            && *textlink == other.textlink
            && *macro_name == other.macro_name
    }
}

impl Default for TextBox {
    fn default() -> Self {
        Self {
            id: 2,
            name: "文本框 1".into(),
            kind: ShapeKind::TextBox,
            from: (0, 0, 0, 0),
            to: (2, 0, 2, 0),
            edit_as: AnchorEditAs::OneCell,
            text: String::new(),
            size: 11.0,
            bold: false,
            italic: false,
            underline: false,
            color: [0, 0, 0],
            fill: None,
            fill_alpha: 255,
            line: Some([0x7F, 0x7F, 0x7F]),
            line_width_pt: 1.0,
            line_dash: ShapeLineDash::Solid,
            head_arrow: ShapeArrowEnd::None,
            tail_arrow: ShapeArrowEnd::None,
            rot_deg: 0.0,
            flip_h: false,
            flip_v: false,
            adj1: None,
            adj2: None,
            imported_guides: None,
            align: 0,
            v_align: 0,
            wrap: true,
            shadow: false,
            lock_aspect: false,
            textlink: String::new(),
            macro_name: String::new(),
        }
    }
}

/// Rows and columns a drawing covers, as `(r1, c1, r2, c2)`. The far edges are half-open: a
/// drawing that ends exactly on a border does not cover the cell behind it.
pub fn covered_cells(from: (u32, i64, u32, i64), to: (u32, i64, u32, i64)) -> (u32, u32, u32, u32) {
    let axis = |a: (u32, i64), b: (u32, i64)| {
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        (lo.0, if hi.1 == 0 && hi.0 > lo.0 { hi.0 - 1 } else { hi.0 })
    };
    let (c1, c2) = axis((from.0, from.1), (to.0, to.1));
    let (r1, r2) = axis((from.2, from.3), (to.2, to.3));
    (r1, c1, r2, c2)
}

impl TextBox {
    /// Cells under this shape, see [`covered_cells`].
    pub fn covered_cells(&self) -> (u32, u32, u32, u32) {
        covered_cells(self.from, self.to)
    }

    /// 屏幕像素矩形 (x, y, w, h)；线条类允许退化到水平/垂直零宽或零高
    pub fn rect_px(&self, cols: &Axis, rows: &Axis) -> (f32, f32, f32, f32) {
        let x1 = cols.pos(self.from.0) + emu_to_px(self.from.1);
        let y1 = rows.pos(self.from.2) + emu_to_px(self.from.3);
        let x2 = cols.pos(self.to.0) + emu_to_px(self.to.1);
        let y2 = rows.pos(self.to.2) + emu_to_px(self.to.3);
        if self.kind.is_line_like() {
            (x1.min(x2), y1.min(y2), (x2 - x1).abs(), (y2 - y1).abs())
        } else {
            (x1, y1, (x2 - x1).max(8.0), (y2 - y1).max(8.0))
        }
    }

    /// 用像素矩形反推锚点（拖拽/缩放后调用）。非线条形状夹紧至最小 16×12，线条允许水平/垂直精准贴齐。
    pub fn set_rect_px(&mut self, cols: &Axis, rows: &Axis, x: f32, y: f32, w: f32, h: f32) {
        let (x, y) = (x.max(0.0), y.max(0.0));
        let (w, h) = if self.kind.is_line_like() {
            (w.max(0.0), h.max(0.0))
        } else {
            (w.max(16.0), h.max(12.0))
        };
        self.from = anchor_of(cols, rows, x, y);
        self.to = anchor_of(cols, rows, x + w, y + h);
        // 自相交的锚点在 Excel 里会显示错位，夹一下
        if self.to.0 < self.from.0 || (self.to.0 == self.from.0 && self.to.1 < self.from.1) {
            self.to.0 = self.from.0;
            self.to.1 = self.from.1;
        }
        if self.to.2 < self.from.2 || (self.to.2 == self.from.2 && self.to.3 < self.from.3) {
            self.to.2 = self.from.2;
            self.to.3 = self.from.3;
        }
    }

    /// 返回当前形状的单一真源能力矩阵（委托至 `self.kind.capabilities()`）。
    pub const fn capabilities(&self) -> ShapeCapabilities {
        self.kind.capabilities()
    }

    /// 当前形状的生效变形参数 1（优先取显式值，否则回退形状默认值）。
    pub fn eff_adj1(&self) -> Option<f32> {
        self.adj1.or_else(|| self.kind.default_adjs().0)
    }

    /// 当前形状的生效变形参数 2。
    pub fn eff_adj2(&self) -> Option<f32> {
        self.adj2.or_else(|| self.kind.default_adjs().1)
    }

    /// 按回调改写形状的公式链接引用（`textlink`），有变化时返回 `true`。
    pub fn rewrite_textlink(&mut self, mut f: impl FnMut(&str) -> String) -> bool {
        if self.textlink.is_empty() {
            return false;
        }
        let next = f(&self.textlink);
        if next != self.textlink {
            self.textlink = next;
            true
        } else {
            false
        }
    }

    /// 形状此刻应显示的文字：链接到本工作簿单元格时取该格的当前显示值，与 Excel 相同；
    /// 没有链接，或链接指向外部工作簿、已删除的单元格时，用随形状保存的文字。
    pub fn shown_text<'a>(
        &'a self,
        wb: &crate::model::Workbook,
        sheet_idx: usize,
    ) -> std::borrow::Cow<'a, str> {
        match linked_cell(wb, sheet_idx, &self.textlink) {
            Some((si, r, c)) => wb.display_cell(si, r, c).into(),
            None => self.text.as_str().into(),
        }
    }
}

/// 形状链接（`Sheet1!$A$1`、`='表 1'!B2`、`$A$1` 或指向单元格的名称）所指的单元格。
fn linked_cell(wb: &crate::model::Workbook, sheet_idx: usize, link: &str) -> Option<(usize, u32, u32)> {
    let link = link.trim().trim_start_matches('=');
    if link.is_empty() || link.contains(['[', ']']) {
        return None;
    }
    let sheet_named = |name: &str| {
        let name = name.to_lowercase();
        wb.sheets.iter().position(|sh| sh.name.to_lowercase() == name)
    };
    let direct = |link: &str, scope: usize| {
        let (sheet, (r, c, last_r, last_c)) = crate::sparkline::parse_ref(link.trim().trim_start_matches('='))?;
        let si = match sheet {
            Some(name) => sheet_named(&name)?,
            None => scope,
        };
        (r == last_r && c == last_c).then_some((si, r, c))
    };
    direct(link, sheet_idx).or_else(|| {
        let (scope, name) = if let Some((sheet, name)) = link.rsplit_once('!') {
            let sheet = sheet.trim();
            let sheet = sheet.strip_prefix("'").and_then(|s| s.strip_suffix("'")).unwrap_or(sheet);
            (sheet_named(&sheet.replace("''", "'"))?, name)
        } else {
            (sheet_idx, link)
        };
        let name = name.to_lowercase();
        let of = |scope| {
            wb.names.iter().find(|(n, local, _)| *local == scope && n.to_lowercase() == name)
        };
        direct(&of(Some(scope)).or_else(|| of(None))?.2, scope)
    })
}

/// OOXML `twoCellAnchor/@editAs` 行为（行/列增删时对象的跟随模式）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize)]
pub enum AnchorEditAs {
    #[default]
    TwoCell,
    OneCell,
    Absolute,
}

/// 非独立文本框的外来绘图锚点（`grpSp`、`cxnSp`、非图表 `graphicFrame`（如 SmartArt）、
/// `mc:AlternateContent`、`oneCellAnchor` `<sp>` 等）。
/// 仅记录绝对锚点坐标，行/列结构操作时更新坐标，保存时按索引原地回填 `<from>`/`<to>`，
/// 100% 保留内部原始 OOXML 且多次保存/撤销幂等不漂移。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignAnchor {
    pub edit_as: AnchorEditAs,
    pub is_one_cell: bool,
    pub from: (u32, i64, u32, i64),
    pub to: Option<(u32, i64, u32, i64)>,
}

/// 连接线（`cxnSp`）与组合子形状（`grpSp`）的只读渲染投影，供画布展示，不参与选中/编辑写回。
#[derive(Clone, Debug, PartialEq)]
pub struct DisplayShape {
    pub name: String,
    pub kind: ShapeKind,
    pub edit_as: AnchorEditAs,
    pub from: (u32, i64, u32, i64),
    pub to: (u32, i64, u32, i64),
    /// 组合子形状在组合锚点框内的归一化子矩形 `[fx0, fy0, fx1, fy1]`（`0.0..=1.0`）；独立连接线为 `None`。
    pub sub_rect: Option<[f32; 4]>,
    pub is_connector: bool,
    pub flip_h: bool,
    pub flip_v: bool,
    pub head_arrow: bool,
    pub tail_arrow: bool,
    pub text: String,
    pub size: f32,
    pub bold: bool,
    pub italic: bool,
    pub color: [u8; 3],
    pub fill: Option<[u8; 3]>,
    pub line: Option<[u8; 3]>,
    pub line_width_px: f32,
    pub align: u8,
}

impl DisplayShape {
    /// 屏幕像素矩形 `(x, y, w, h)`（连接线不做最小 8px 夹紧以保持水平/垂直直线准确）。
    pub fn rect_px(&self, cols: &Axis, rows: &Axis) -> (f32, f32, f32, f32) {
        let x1 = cols.pos(self.from.0) + emu_to_px(self.from.1);
        let y1 = rows.pos(self.from.2) + emu_to_px(self.from.3);
        let x2 = cols.pos(self.to.0) + emu_to_px(self.to.1);
        let y2 = rows.pos(self.to.2) + emu_to_px(self.to.3);
        let (gx, gy) = (x1.min(x2), y1.min(y2));
        let (gw, gh) = ((x2 - x1).abs(), (y2 - y1).abs());
        if let Some([fx0, fy0, fx1, fy1]) = self.sub_rect {
            let sx = gx + gw * fx0;
            let sy = gy + gh * fy0;
            let sw = (gw * (fx1 - fx0)).abs();
            let sh = (gh * (fy1 - fy0)).abs();
            if self.is_connector {
                (sx, sy, sw, sh)
            } else {
                (sx, sy, sw.max(4.0), sh.max(4.0))
            }
        } else if self.is_connector {
            (gx, gy, gw, gh)
        } else {
            (gx, gy, gw.max(8.0), gh.max(8.0))
        }
    }
}

/// 单次读取绘图部件得到的全部视图：可编辑文本框 + 只读显示形状 + 外来锚点坐标。
#[derive(Clone, Debug, Default)]
pub(crate) struct LoadedDrawing {
    pub textboxes: Vec<TextBox>,
    pub display_shapes: Vec<DisplayShape>,
    pub foreign_anchors: Vec<ForeignAnchor>,
}

/// 像素点 → (列, 列内 EMU, 行, 行内 EMU)
fn anchor_of(cols: &Axis, rows: &Axis, x: f32, y: f32) -> (u32, i64, u32, i64) {
    let c = cols.index_at(x);
    let r = rows.index_at(y);
    let co = (x - cols.pos(c)).max(0.0);
    let ro = (y - rows.pos(r)).max(0.0);
    (c, px_to_emu(co), r, px_to_emu(ro))
}

// ---------------------------------------------------------------- 读

pub(crate) fn attr(tag: &str, key: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let kbytes = key.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = tag[from..].find(key) {
        let i = from + rel;
        let prev_ok = i > 0 && bytes[i - 1].is_ascii_whitespace();
        let mut p = i + kbytes.len();
        if prev_ok {
            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
            if p < bytes.len() && bytes[p] == b'=' {
                p += 1;
                while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                    p += 1;
                }
                if let Some(&quote) = bytes.get(p).filter(|&&b| b == b'"' || b == b'\'') {
                    let val_start = p + 1;
                    if let Some(end_rel) = tag[val_start..].find(quote as char) {
                        return Some(crate::model::xml_unescape(
                            &tag[val_start..val_start + end_rel],
                        ));
                    }
                }
            }
        }
        from = i + kbytes.len();
    }
    None
}

type AnchorPoint = (u32, i64, u32, i64);

/// 读写必须认领相同的直接形状。未能准确读取坐标或不支持的形状一直保留在原文。
fn visit_textboxes(
    xml: &str,
    mut visit: impl FnMut(std::ops::Range<usize>, (AnchorPoint, AnchorPoint)),
) {
    crate::pic::visit_drawing_objects(xml, false, "sp", |range, points| {
        let chunk = &xml[range.clone()];
        if !(chunk.starts_with("<xdr:twoCellAnchor") || chunk.starts_with("<twoCellAnchor"))
            || !(has_tag(chunk, "xdr:sp") || has_tag(chunk, "sp"))
            || is_non_textbox_container(chunk)
        {
            return;
        }
        let convert = |((row, col), (x, y))| (col, x, row, y);
        let pair = match points {
            Some([Some(from), Some(to)]) => Some((convert(from), convert(to))),
            Some(_) => None,
            None => anchor_points(chunk),
        };
        if let Some(pair) = pair {
            visit(range, pair);
        }
    });
}

/// 从 drawing XML 里挑出文本框（`<xdr:sp>`，排除图片与图表），使用默认 Office 主题色板。
pub fn parse_drawing(xml: &str) -> Vec<TextBox> {
    parse_drawing_with_theme(xml, &crate::style_theme::DEFAULT_THEME_PALETTE)
}

fn parse_textbox_anchor(
    chunk: &str,
    palette: &[[u8; 3]],
    (f, t): (AnchorPoint, AnchorPoint),
) -> TextBox {
    let cnv_pr = find_tag(chunk, "xdr:cNvPr").or_else(|| find_tag(chunk, "cNvPr"));
    let sp_tag = find_tag(chunk, "xdr:sp").or_else(|| find_tag(chunk, "sp"));
    let mut tb = TextBox {
        id: cnv_pr
            .as_deref()
            .and_then(|t| attr(t, "id"))
            .and_then(|v| v.parse().ok())
            .unwrap_or(2),
        name: cnv_pr
            .as_deref()
            .and_then(|t| attr(t, "name"))
            .unwrap_or_else(|| "文本框".into()),
        from: f,
        to: t,
        edit_as: parse_edit_as_from_open(chunk),
        textlink: sp_tag
            .as_deref()
            .and_then(|t| attr(t, "textlink"))
            .unwrap_or_default(),
        macro_name: sp_tag
            .as_deref()
            .and_then(|t| attr(t, "macro"))
            .unwrap_or_default(),
        ..Default::default()
    };
    // 文字：拼接所有 a:t（段落之间换行）
    tb.text = extract_paragraphs_text(chunk);
    tb.lock_aspect = find_tag(chunk, "a:spLocks")
        .or_else(|| find_tag(chunk, "spLocks"))
        .and_then(|tag| attr(&tag, "noChangeAspect"))
        .is_some_and(|v| matches!(v.as_str(), "1" | "true"));
    // 字号/粗斜体/下划线：取第一个 run 的属性（回退 endParaRPr / defRPr）
    if let Some(rpr) = find_tag(chunk, "a:rPr")
        .or_else(|| find_tag(chunk, "a:endParaRPr"))
        .or_else(|| find_tag(chunk, "a:defRPr"))
    {
        if let Some(sz) = attr(&rpr, "sz").and_then(|v| v.parse::<i64>().ok()) {
            tb.size = sz_to_pt(sz);
        }
        tb.bold = matches!(attr(&rpr, "b").as_deref(), Some("1") | Some("true"));
        tb.italic = matches!(attr(&rpr, "i").as_deref(), Some("1") | Some("true"));
        tb.underline = attr(&rpr, "u")
            .is_some_and(|u| !u.is_empty() && !u.eq_ignore_ascii_case("none"));
    }
    let sp_pr_block = find_block(chunk, "xdr:spPr").or_else(|| find_block(chunk, "spPr"));
    // 旋转与翻转：<a:xfrm rot="..." flipH="1" flipV="1">
    if let Some(xfrm) = sp_pr_block
        .as_deref()
        .and_then(|sp| find_tag(sp, "a:xfrm").or_else(|| find_tag(sp, "xfrm")))
    {
        if let Some(rot) = attr(&xfrm, "rot").and_then(|v| v.trim().parse::<f64>().ok()) {
            tb.rot_deg = ((rot / 60000.0).rem_euclid(360.0)) as f32;
        }
        tb.flip_h = matches!(attr(&xfrm, "flipH").as_deref(), Some("1") | Some("true"));
        tb.flip_v = matches!(attr(&xfrm, "flipV").as_deref(), Some("1") | Some("true"));
    }
    // 线宽 / 虚线 / 始末端箭头
    if let Some(ln_tag) = sp_pr_block
        .as_deref()
        .and_then(|sp| find_tag(sp, "a:ln").or_else(|| find_tag(sp, "ln")))
    {
        if let Some(w) = attr(&ln_tag, "w").and_then(|v| v.trim().parse::<f64>().ok()) {
            tb.line_width_pt = ((w / 12700.0) as f32).clamp(0.25, 24.0);
        }
    }
    if let Some(ln_block) = sp_pr_block
        .as_deref()
        .and_then(|sp| find_block(sp, "a:ln").or_else(|| find_block(sp, "ln")))
    {
        if let Some(dash) = find_tag(&ln_block, "a:prstDash")
            .or_else(|| find_tag(&ln_block, "prstDash"))
            .and_then(|t| attr(&t, "val"))
        {
            tb.line_dash = ShapeLineDash::from_ooxml(&dash);
        }
        if let Some(he) = find_tag(&ln_block, "a:headEnd")
            .or_else(|| find_tag(&ln_block, "headEnd"))
            .and_then(|t| attr(&t, "type"))
        {
            tb.head_arrow = ShapeArrowEnd::from_ooxml(&he);
        }
        if let Some(te) = find_tag(&ln_block, "a:tailEnd")
            .or_else(|| find_tag(&ln_block, "tailEnd"))
            .and_then(|t| attr(&t, "type"))
        {
            tb.tail_arrow = ShapeArrowEnd::from_ooxml(&te);
        }
    }
    // 阴影：<a:outerShdw>
    if let Some(ref sp) = sp_pr_block {
        tb.shadow = has_tag(sp, "a:outerShdw") || has_tag(sp, "outerShdw");
    }
    // 形状预设几何：prstGeom + avLst + cNvSpPr txBox
    let is_tx = find_tag(chunk, "xdr:cNvSpPr")
        .or_else(|| find_tag(chunk, "cNvSpPr"))
        .and_then(|t| attr(&t, "txBox"))
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if let Some((pg, geom)) = sp_pr_block.as_deref().and_then(|sp| drawing_child(sp, "prstGeom"))
        && let Some(prst) = drawing_attr(&pg, "prst")
    {
        tb.kind = ShapeKind::from_prst_with_arrows(&prst, is_tx, tb.head_arrow, tb.tail_arrow);
        let (raw_a1, a2, av_lst) = drawing_child(geom, "avLst")
            .map(|(_, av)| parse_av_lst(av))
            .unwrap_or_default();
        // ECMA-376 星形 `adj` 定义为内半径相对包围盒边长（直径=2R）的比例，内部几何使用内半径/外半径（= 2 * adj）。
        let a1 = if is_star_kind(tb.kind) {
            // ECMA 的上限是 50000；更大的值来自旧版 CELLAN，当时直接写内外半径比。
            raw_a1.map(|v| if v > 0.5 { v } else { v * 2.0 })
        } else {
            raw_a1
        };
        tb.adj1 = a1;
        tb.adj2 = a2;
        // 多个外部预设可能共用一种本地几何（如 star12 与 star8）。
        // 即便没有调整参数，重写阴影等样式时也须保住原预设名。
        if prst != tb.kind.prst_geom()
            || (!av_lst.is_empty() && av_lst != av_lst_xml(tb.kind, a1, a2))
        {
            tb.imported_guides = Some(std::sync::Arc::new(ImportedShapeGuides {
                kind: tb.kind,
                adj1: a1,
                adj2: a2,
                preset: prst,
                av_lst: if av_lst.is_empty() { "<a:avLst/>".into() } else { av_lst },
            }));
        }
    } else if !is_tx {
        tb.kind = ShapeKind::Rect;
    }
    // 填充 / 边框 / 文本颜色：spPr + <xdr:style> 主题色回退 + 填充不透明度
    let (fill, line, text_color) = resolve_shape_colors(chunk, palette);
    tb.fill = fill;
    tb.line = line;
    if let Some(c) = text_color {
        tb.color = c;
    }
    if tb.fill.is_some()
        && let Some(ref sp) = sp_pr_block
    {
        let fill_part = strip_block(&strip_block(sp, "a:ln"), "ln");
        if let Some(sf) =
            find_block(&fill_part, "a:solidFill").or_else(|| find_block(&fill_part, "solidFill"))
            && let Some(alpha_tag) =
                find_tag(&sf, "a:alpha").or_else(|| find_tag(&sf, "alpha"))
            && let Some(val) = attr(&alpha_tag, "val").and_then(|v| v.trim().parse::<f64>().ok())
        {
            let a = ((val / 100_000.0).clamp(0.0, 1.0) * 255.0).round() as u8;
            if a > 0 {
                tb.fill_alpha = a;
            }
        }
    }
    // 对齐：pPr algn
    if let Some(ppr) = find_tag(chunk, "a:pPr") {
        tb.align = match attr(&ppr, "algn").as_deref() {
            Some("ctr") => 1,
            Some("r") => 2,
            _ => 0,
        };
    }
    // 自动换行与垂直对齐
    if let Some(bp) = find_tag(chunk, "a:bodyPr") {
        tb.wrap = attr(&bp, "wrap").as_deref() != Some("none");
        tb.v_align = match attr(&bp, "anchor").as_deref() {
            Some("ctr") => 1,
            Some("b") => 2,
            _ => 0,
        };
    }
    tb
}

/// 从 drawing XML 里挑出独立可编辑形状（`<xdr:sp>`），结合工作簿主题调色板解析 `schemeClr` 与 `<xdr:style>`。
/// 顶层 `<mc:AlternateContent>...</mc:AlternateContent>`（如 ChartEx/切片器回退块）作为整体跳过。
pub fn parse_drawing_with_theme(xml: &str, palette: &[[u8; 3]]) -> Vec<TextBox> {
    let mut out = Vec::new();
    visit_textboxes(xml, |range, points| {
        out.push(parse_textbox_anchor(&xml[range], palette, points));
    });
    out
}

fn is_tag_boundary(ch: Option<char>) -> bool {
    matches!(ch, Some(' ') | Some('>') | Some('/') | Some('\t') | Some('\n') | Some('\r'))
}

fn find_tag_pos(xml: &str, tag: &str) -> Option<usize> {
    let pat = format!("<{tag}");
    let mut from = 0usize;
    while let Some(rel) = xml[from..].find(&pat) {
        let idx = from + rel;
        let after = xml[idx + pat.len()..].chars().next();
        if is_tag_boundary(after) {
            return Some(idx);
        }
        from = idx + pat.len();
    }
    None
}

fn has_tag(xml: &str, tag: &str) -> bool {
    find_tag_pos(xml, tag).is_some()
}

fn is_non_textbox_container(block: &str) -> bool {
    has_tag(block, "xdr:pic")
        || has_tag(block, "pic")
        || has_tag(block, "xdr:graphicFrame")
        || has_tag(block, "graphicFrame")
        || has_tag(block, "xdr:grpSp")
        || has_tag(block, "grpSp")
        || has_tag(block, "xdr:cxnSp")
        || has_tag(block, "cxnSp")
        || has_tag(block, "mc:AlternateContent")
        || has_tag(block, "AlternateContent")
}

fn is_chart_anchor(block: &str) -> bool {
    (has_tag(block, "xdr:graphicFrame") || has_tag(block, "graphicFrame"))
        && (has_tag(block, "c:chart")
            || has_tag(block, "chart")
            || block.contains(":chart "))
}

fn is_slicer_or_timeline_anchor(block: &str) -> bool {
    has_tag(block, "sle:slicer")
        || has_tag(block, "slicer")
        || has_tag(block, "sle:timeslicer")
        || has_tag(block, "timeslicer")
        || block.contains(":slicer ")
        || block.contains(":slicer/")
        || block.contains(":timeslicer ")
        || block.contains(":timeslicer/")
        || block.contains("drawing/2010/slicer")
        || block.contains("drawing/2012/timeslicer")
}

/// 判断锚点块是否属于由 `ForeignAnchor` 统一维护坐标的外来绘图对象
/// （组合形状（含内嵌图片）、连接线、SmartArt 等非图表/非切片器 graphicFrame、AlternateContent、单格锚点形状）。
pub(crate) fn is_foreign_shiftable_anchor(block: &str) -> bool {
    let is_two = block.starts_with("<xdr:twoCellAnchor") || block.starts_with("<twoCellAnchor");
    let is_one = block.starts_with("<xdr:oneCellAnchor") || block.starts_with("<oneCellAnchor");
    if !is_two && !is_one {
        return false;
    }
    if is_chart_anchor(block) || is_slicer_or_timeline_anchor(block) {
        return false;
    }
    // 组合形状与对象层 AlternateContent 必须先于图片分支判定，防止含 `<xdr:pic>` 的组合被误判为独立图片。
    if has_tag(block, "xdr:grpSp")
        || has_tag(block, "grpSp")
        || has_tag(block, "xdr:cxnSp")
        || has_tag(block, "cxnSp")
        || has_tag(block, "xdr:graphicFrame")
        || has_tag(block, "graphicFrame")
    {
        return true;
    }
    if crate::pic::is_standalone_pic_anchor(block) {
        // “链接到文件”的图片没有嵌入内容，不进图片列表，只能在这里随行列移动。
        return block.contains(":link=\"") && !block.contains("embed=\"");
    }
    has_tag(block, "mc:AlternateContent")
        || has_tag(block, "AlternateContent")
        || (is_one && (has_tag(block, "xdr:sp") || has_tag(block, "sp")))
}

fn parse_edit_as_from_open(block: &str) -> AnchorEditAs {
    let head = block.find('>').map(|e| &block[..=e]).unwrap_or(block);
    match attr(head, "editAs").as_deref() {
        Some("oneCell") => AnchorEditAs::OneCell,
        Some("absolute") => AnchorEditAs::Absolute,
        _ => AnchorEditAs::TwoCell,
    }
}

/// `editAs` to write when a two-cell anchor is rebuilt from `block`.
pub(crate) fn edit_as_of(block: &str) -> &'static str {
    edit_as_attr(parse_edit_as_from_open(block))
}

fn edit_as_attr(mode: AnchorEditAs) -> &'static str {
    match mode {
        AnchorEditAs::TwoCell => "twoCell",
        AnchorEditAs::OneCell => "oneCell",
        AnchorEditAs::Absolute => "absolute",
    }
}

fn parse_foreign_anchor(block: &str) -> Option<ForeignAnchor> {
    if !is_foreign_shiftable_anchor(block) {
        return None;
    }
    let from = point_after(block, "from")?;
    let is_one_cell =
        block.starts_with("<xdr:oneCellAnchor") || block.starts_with("<oneCellAnchor");
    let to = if is_one_cell {
        None
    } else {
        point_after(block, "to")
    };
    let edit_as = if is_one_cell {
        AnchorEditAs::OneCell
    } else {
        parse_edit_as_from_open(block)
    };
    Some(ForeignAnchor {
        edit_as,
        is_one_cell,
        from,
        to,
    })
}

/// 从 drawing XML 中提取所有外来绘图对象的锚点（按文档顺序）。
pub fn parse_foreign_anchors(xml: &str) -> Vec<ForeignAnchor> {
    let mut out = Vec::new();
    visit_anchor_ranges(xml, |range| {
        if let Some(anchor) = parse_foreign_anchor(&xml[range]) {
            out.push(anchor);
        }
    });
    out
}

/// 按绝对坐标原地更新外来绘图对象的 `<from>` / `<to>`，其余 XML 逐字节保留。
pub fn patch_foreign_anchors(xml: &str, anchors: &[ForeignAnchor]) -> String {
    if anchors.is_empty() {
        return xml.to_string();
    }
    let mut out = String::with_capacity(xml.len() + 64);
    let mut offset = 0usize;
    let mut idx = 0usize;
    visit_anchor_ranges(xml, |range| {
        out.push_str(&xml[offset..range.start]);
        offset = range.end;
        let block = &xml[range];
        if is_foreign_shiftable_anchor(block) && point_after(block, "from").is_some() {
            if let Some(fa) = anchors.get(idx) {
                let mut work = block.to_string();
                if point_after(&work, "from") != Some(fa.from)
                    && let Some(patched) = replace_anchor_point(&work, "from", fa.from)
                {
                    work = patched;
                }
                if !fa.is_one_cell
                    && let Some(to) = fa.to
                    && point_after(&work, "to") != Some(to)
                    && let Some(patched) = replace_anchor_point(&work, "to", to)
                {
                    work = patched;
                }
                out.push_str(&work);
            } else {
                out.push_str(block);
            }
            idx += 1;
        } else {
            out.push_str(block);
        }
    });
    out.push_str(&xml[offset..]);
    out
}

fn extract_paragraphs_text(chunk: &str) -> String {
    use quick_xml::events::Event;
    let body = find_block(chunk, "xdr:txBody")
        .or_else(|| find_block(chunk, "txBody"))
        .unwrap_or_else(|| chunk.to_string());
    let mut reader = quick_xml::Reader::from_str(&body);
    reader.config_mut().trim_text(false);
    let mut lines: Vec<String> = Vec::new();
    let mut in_p = false;
    let mut in_t = false;
    let mut cur = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "p" => {
                    in_p = true;
                    cur.clear();
                }
                "t" if in_p => {
                    in_t = true;
                }
                "br" if in_p => {
                    cur.push('\n');
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                "p" => {
                    lines.push(String::new());
                }
                "br" if in_p => {
                    cur.push('\n');
                }
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "p" if in_p => {
                    lines.push(std::mem::take(&mut cur));
                    in_p = false;
                    in_t = false;
                }
                "t" => {
                    in_t = false;
                }
                _ => {}
            },
            Ok(Event::Text(e)) if in_p && in_t => {
                if let Ok(decoded) = quick_xml::escape::unescape(e.as_ref()) {
                    cur.push_str(&decoded);
                } else {
                    cur.push_str(&crate::model::xml_unescape(e.as_ref()));
                }
            }
            // quick-xml reports `&amp;` and friends as events of their own.
            Ok(Event::GeneralRef(e)) if in_p && in_t => {
                cur.push_str(&crate::model::resolve_entity(e.as_ref()));
            }
            Ok(Event::CData(e)) if in_p && in_t => {
                cur.push_str(e.as_ref());
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    if in_p {
        lines.push(cur);
    }
    lines.join("\n")
}

pub(crate) fn find_tag<'a>(xml: &'a str, tag: &str) -> Option<String> {
    let i = find_tag_pos(xml, tag)?;
    let gt = xml[i..].find('>').map(|e| i + e)?;
    Some(xml[i..=gt].to_string())
}

/// 找 `<tag>…</tag>` 的内容（不含外层标签）；自闭合返回空串。
fn find_block(xml: &str, tag: &str) -> Option<String> {
    let i = find_tag_pos(xml, tag)?;
    let gt = xml[i..].find('>').map(|e| i + e)?;
    if xml[i..=gt].ends_with("/>") {
        return Some(String::new());
    }
    let close = format!("</{tag}>");
    let rest = &xml[gt + 1..];
    let j = rest.find(&close)?;
    Some(rest[..j].to_string())
}

fn hex6_rgb(hex: &str) -> Option<[u8; 3]> {
    let hex = hex.trim().strip_prefix('#').unwrap_or(hex.trim());
    let hex = if hex.len() == 8 { &hex[2..] } else { hex };
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

fn scheme_color_slot(name: &str) -> Option<usize> {
    Some(match name.trim() {
        "dk1" | "tx1" => 0,
        "lt1" | "bg1" => 1,
        "dk2" | "tx2" => 2,
        "lt2" | "bg2" => 3,
        "accent1" | "phClr" => 4,
        "accent2" => 5,
        "accent3" => 6,
        "accent4" => 7,
        "accent5" => 8,
        "accent6" => 9,
        "hlink" => 10,
        "folHlink" => 11,
        _ => return None,
    })
}

fn preset_color_rgb(name: &str) -> Option<[u8; 3]> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "black" => [0x00, 0x00, 0x00],
        "white" => [0xFF, 0xFF, 0xFF],
        "red" => [0xFF, 0x00, 0x00],
        "green" => [0x00, 0x80, 0x00],
        "lime" => [0x00, 0xFF, 0x00],
        "blue" => [0x00, 0x00, 0xFF],
        "yellow" => [0xFF, 0xFF, 0x00],
        "cyan" | "aqua" => [0x00, 0xFF, 0xFF],
        "magenta" | "fuchsia" => [0xFF, 0x00, 0xFF],
        "gray" | "grey" => [0x80, 0x80, 0x80],
        "dkgray" | "darkgray" | "darkgrey" => [0xA9, 0xA9, 0xA9],
        "ltgray" | "lightgray" | "lightgrey" => [0xD3, 0xD3, 0xD3],
        "silver" => [0xC0, 0xC0, 0xC0],
        "maroon" => [0x80, 0x00, 0x00],
        "olive" => [0x80, 0x80, 0x00],
        "purple" => [0x80, 0x00, 0x80],
        "teal" => [0x00, 0x80, 0x80],
        "navy" => [0x00, 0x00, 0x80],
        "orange" => [0xFF, 0xA5, 0x00],
        "gold" => [0xFF, 0xD7, 0x00],
        "brown" => [0xA5, 0x2A, 0x2A],
        "pink" => [0xFF, 0xC0, 0xCB],
        "violet" => [0xEE, 0x82, 0xEE],
        "indigo" => [0x4B, 0x00, 0x82],
        "coral" => [0xFF, 0x7F, 0x50],
        "crimson" => [0xDC, 0x14, 0x3C],
        "salmon" => [0xFA, 0x80, 0x72],
        "tomato" => [0xFF, 0x63, 0x47],
        "turquoise" => [0x40, 0xE0, 0xD0],
        "skyblue" => [0x87, 0xCE, 0xEB],
        "steelblue" => [0x46, 0x82, 0xB4],
        "slategray" | "slategrey" => [0x70, 0x80, 0x90],
        "dkblue" | "darkblue" => [0x00, 0x00, 0x8B],
        "ltblue" | "lightblue" => [0xAD, 0xD8, 0xE6],
        "dkgreen" | "darkgreen" => [0x00, 0x64, 0x00],
        "ltgreen" | "lightgreen" => [0x90, 0xEE, 0x90],
        "dkred" | "darkred" => [0x8B, 0x00, 0x00],
        "medblue" | "mediumblue" => [0x00, 0x00, 0xCD],
        "khaki" => [0xF0, 0xE6, 0x8C],
        "lavender" => [0xE6, 0xE6, 0xFA],
        "ivory" => [0xFF, 0xFF, 0xF0],
        "wheat" => [0xF5, 0xDE, 0xB3],
        "tan" => [0xD2, 0xB4, 0x8C],
        "plum" => [0xDD, 0xA0, 0xDD],
        "sienna" => [0xA0, 0x52, 0x2D],
        _ => return None,
    })
}

fn rgb_to_hsl(rgb: [u8; 3]) -> (f64, f64, f64) {
    let r = rgb[0] as f64 / 255.0;
    let g = rgb[1] as f64 / 255.0;
    let b = rgb[2] as f64 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) * 0.5;
    if (max - min).abs() < 1e-12 {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let h = if (max - r).abs() < 1e-12 {
        ((g - b) / d + if g < b { 6.0 } else { 0.0 }) / 6.0
    } else if (max - g).abs() < 1e-12 {
        ((b - r) / d + 2.0) / 6.0
    } else {
        ((r - g) / d + 4.0) / 6.0
    };
    (h, s, l)
}

fn hsl_to_rgb(h: f64, s: f64, l: f64) -> [u8; 3] {
    if s <= 0.0 {
        let v = (l.clamp(0.0, 1.0) * 255.0).round() as u8;
        return [v, v, v];
    }
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let f = |mut t: f64| -> f64 {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        }
    };
    [
        (f(h + 1.0 / 3.0).clamp(0.0, 1.0) * 255.0).round() as u8,
        (f(h).clamp(0.0, 1.0) * 255.0).round() as u8,
        (f(h - 1.0 / 3.0).clamp(0.0, 1.0) * 255.0).round() as u8,
    ]
}

fn apply_color_transforms(mut rgb: [u8; 3], inner: &str) -> Option<[u8; 3]> {
    let mut hsl: Option<(f64, f64, f64)> = None;
    let mut pos = 0usize;
    while let Some(rel) = inner[pos..].find('<') {
        let i = pos + rel;
        let Some(gt) = inner[i..].find('>').map(|e| i + e) else {
            break;
        };
        let tag = &inner[i..=gt];
        pos = gt + 1;
        if tag.starts_with("</") || tag.starts_with("<!") || tag.starts_with("<?") {
            continue;
        }
        let name = tag[1..]
            .split(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
            .next()
            .unwrap_or("");
        let local = name.rsplit_once(':').map(|(_, l)| l).unwrap_or(name);
        let Some(val) = attr(tag, "val").and_then(|v| v.trim().parse::<f64>().ok()) else {
            continue;
        };
        let f = val / 100_000.0;
        match local {
            "alpha" => {
                if val <= 0.0 {
                    return None;
                }
            }
            "shade" => {
                if let Some((h, s, l)) = hsl.take() {
                    rgb = hsl_to_rgb(h, s, l);
                }
                let f = f.clamp(0.0, 1.0);
                rgb = [
                    (rgb[0] as f64 * f).round().clamp(0.0, 255.0) as u8,
                    (rgb[1] as f64 * f).round().clamp(0.0, 255.0) as u8,
                    (rgb[2] as f64 * f).round().clamp(0.0, 255.0) as u8,
                ];
            }
            "tint" => {
                if let Some((h, s, l)) = hsl.take() {
                    rgb = hsl_to_rgb(h, s, l);
                }
                let f = f.clamp(0.0, 1.0);
                rgb = [
                    (rgb[0] as f64 * f + 255.0 * (1.0 - f)).round().clamp(0.0, 255.0) as u8,
                    (rgb[1] as f64 * f + 255.0 * (1.0 - f)).round().clamp(0.0, 255.0) as u8,
                    (rgb[2] as f64 * f + 255.0 * (1.0 - f)).round().clamp(0.0, 255.0) as u8,
                ];
            }
            "lumMod" => {
                let (h, s, l) = hsl.unwrap_or_else(|| rgb_to_hsl(rgb));
                hsl = Some((h, s, (l * f).clamp(0.0, 1.0)));
            }
            "lumOff" => {
                let (h, s, l) = hsl.unwrap_or_else(|| rgb_to_hsl(rgb));
                hsl = Some((h, s, (l + f).clamp(0.0, 1.0)));
            }
            "satMod" => {
                let (h, s, l) = hsl.unwrap_or_else(|| rgb_to_hsl(rgb));
                hsl = Some((h, (s * f).clamp(0.0, 1.0), l));
            }
            "satOff" => {
                let (h, s, l) = hsl.unwrap_or_else(|| rgb_to_hsl(rgb));
                hsl = Some((h, (s + f).clamp(0.0, 1.0), l));
            }
            _ => {}
        }
    }
    if let Some((h, s, l)) = hsl {
        rgb = hsl_to_rgb(h, s, l);
    }
    Some(rgb)
}

/// 解析 DrawingML 颜色元素（`srgbClr`、`schemeClr`、`sysClr`、`prstClr` 及其 `shade`/`tint`/`lumMod`/`lumOff` 修饰）。
pub(crate) fn resolve_drawing_color(xml: &str, palette: &[[u8; 3]]) -> Option<[u8; 3]> {
    const TAGS: [&str; 8] = [
        "a:srgbClr", "srgbClr", "a:schemeClr", "schemeClr",
        "a:sysClr", "sysClr", "a:prstClr", "prstClr",
    ];
    let mut best: Option<(usize, &str)> = None;
    for tag in TAGS {
        if let Some(pos) = find_tag_pos(xml, tag) {
            if best.is_none_or(|(b, _)| pos < b) {
                best = Some((pos, tag));
            }
        }
    }
    let (start, tag) = best?;
    let gt = xml[start..].find('>').map(|e| start + e)?;
    let open = &xml[start..=gt];
    let inner = if open.ends_with("/>") {
        ""
    } else {
        let close = format!("</{tag}>");
        let rest = &xml[gt + 1..];
        rest.find(&close).map(|e| &rest[..e]).unwrap_or("")
    };
    let local = tag.rsplit_once(':').map(|(_, l)| l).unwrap_or(tag);
    let base = match local {
        "srgbClr" => attr(open, "val").and_then(|v| hex6_rgb(&v))?,
        "schemeClr" => {
            let slot = attr(open, "val").and_then(|v| scheme_color_slot(&v))?;
            palette
                .get(slot)
                .copied()
                .or_else(|| crate::style_theme::DEFAULT_THEME_PALETTE.get(slot).copied())?
        }
        "sysClr" => attr(open, "lastClr")
            .and_then(|v| hex6_rgb(&v))
            .or_else(|| match attr(open, "val").as_deref() {
                Some("window") | Some("menu") | Some("highlightText") | Some("background") => {
                    Some([0xFF, 0xFF, 0xFF])
                }
                Some("windowText") | Some("menuText") | Some("btnText") | Some("captionText") => {
                    Some([0x00, 0x00, 0x00])
                }
                Some("btnFace") => Some([0xF0, 0xF0, 0xF0]),
                Some("grayText") => Some([0x80, 0x80, 0x80]),
                _ => None,
            })?,
        "prstClr" => attr(open, "val").and_then(|v| preset_color_rgb(&v))?,
        _ => return None,
    };
    if inner.is_empty() {
        Some(base)
    } else {
        apply_color_transforms(base, inner)
    }
}

fn style_ref_color(style_xml: &str, local_ref: &str, palette: &[[u8; 3]]) -> Option<[u8; 3]> {
    let prefixed = format!("a:{local_ref}");
    let open = find_tag(style_xml, &prefixed).or_else(|| find_tag(style_xml, local_ref))?;
    if attr(&open, "idx").as_deref() == Some("0") {
        return None;
    }
    let body = find_block(style_xml, &prefixed).or_else(|| find_block(style_xml, local_ref))?;
    resolve_drawing_color(&body, palette)
}

fn resolve_fill_in(xml: &str, palette: &[[u8; 3]]) -> Option<Option<[u8; 3]>> {
    if has_tag(xml, "a:noFill") || has_tag(xml, "noFill") {
        return Some(None);
    }
    if let Some(sf) = find_block(xml, "a:solidFill").or_else(|| find_block(xml, "solidFill")) {
        return Some(resolve_drawing_color(&sf, palette));
    }
    if let Some(gf) = find_block(xml, "a:gradFill").or_else(|| find_block(xml, "gradFill")) {
        return Some(resolve_drawing_color(&gf, palette));
    }
    if let Some(pf) = find_block(xml, "a:pattFill").or_else(|| find_block(xml, "pattFill")) {
        let fg = find_block(&pf, "a:fgClr").or_else(|| find_block(&pf, "fgClr"));
        return Some(fg.and_then(|f| resolve_drawing_color(&f, palette)));
    }
    None
}

/// 综合 `spPr` 与 `<xdr:style>` 解析形状的 `(fill, line, text_color)`。
fn resolve_shape_colors(
    chunk: &str,
    palette: &[[u8; 3]],
) -> (Option<[u8; 3]>, Option<[u8; 3]>, Option<[u8; 3]>) {
    let sp_pr = find_block(chunk, "xdr:spPr").or_else(|| find_block(chunk, "spPr"));
    let style = find_block(chunk, "xdr:style").or_else(|| find_block(chunk, "style"));

    let fill = if let Some(ref sp) = sp_pr {
        let fill_part = strip_block(&strip_block(sp, "a:ln"), "ln");
        match resolve_fill_in(&fill_part, palette) {
            Some(explicit) => explicit,
            None => style
                .as_deref()
                .and_then(|st| style_ref_color(st, "fillRef", palette)),
        }
    } else {
        style
            .as_deref()
            .and_then(|st| style_ref_color(st, "fillRef", palette))
    };

    let line = if let Some(ref sp) = sp_pr {
        let ln = find_block(sp, "a:ln").or_else(|| find_block(sp, "ln"));
        match ln.as_deref().and_then(|l| resolve_fill_in(l, palette)) {
            Some(explicit) => explicit,
            None => style
                .as_deref()
                .and_then(|st| style_ref_color(st, "lnRef", palette)),
        }
    } else {
        style
            .as_deref()
            .and_then(|st| style_ref_color(st, "lnRef", palette))
    };

    let text_color = find_block(chunk, "a:rPr")
        .and_then(|rpr| resolve_fill_in(&rpr, palette).flatten())
        .or_else(|| {
            find_block(chunk, "a:endParaRPr")
                .or_else(|| find_block(chunk, "a:defRPr"))
                .and_then(|rpr| resolve_fill_in(&rpr, palette).flatten())
        })
        .or_else(|| {
            style
                .as_deref()
                .and_then(|st| find_block(st, "a:fontRef").or_else(|| find_block(st, "fontRef")))
                .and_then(|fr| resolve_drawing_color(&fr, palette))
        });

    (fill, line, text_color)
}

/// 去掉 `<tag>…</tag>` 整段（严格按标签名边界匹配，避免 `<a:ln` 误伤 `<a:lnRef`）。
fn strip_block(xml: &str, tag: &str) -> String {
    let close = format!("</{tag}>");
    let mut x = xml.to_string();
    while let Some(i) = find_tag_pos(&x, tag) {
        let Some(gt) = x[i..].find('>').map(|e| i + e) else {
            break;
        };
        if x[i..=gt].ends_with("/>") {
            x.replace_range(i..=gt, "");
            continue;
        }
        let Some(j) = x[gt..].find(&close).map(|e| gt + e + close.len()) else {
            break;
        };
        x.replace_range(i..j, "");
    }
    x
}

/// 解析连接线（`cxnSp`）与组合形状（`grpSp`，含嵌套组合）用于只读渲染。
pub fn parse_display_shapes_with_theme(xml: &str, palette: &[[u8; 3]]) -> Vec<DisplayShape> {
    if !xml.contains("cxnSp") && !xml.contains("grpSp") {
        return Vec::new();
    }
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for child in doc.root_element().children().filter(|n| n.is_element()) {
        if child.tag_name().name() == "AlternateContent" {
            if let Some(branch) = child
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "Choice")
                .or_else(|| {
                    child
                        .children()
                        .find(|n| n.is_element() && n.tag_name().name() == "Fallback")
                })
            {
                for inner in branch.children().filter(|n| n.is_element()) {
                    collect_anchor_display_shapes(xml, inner, palette, &mut out);
                }
            }
        } else {
            collect_anchor_display_shapes(xml, child, palette, &mut out);
        }
    }
    out
}

fn node_anchor_point(anchor: roxmltree::Node<'_, '_>, name: &str) -> Option<(u32, i64, u32, i64)> {
    let pt = anchor
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == name)?;
    let num = |k: &str| -> Option<i64> {
        pt.children()
            .find(|n| n.is_element() && n.tag_name().name() == k)
            .and_then(|n| n.text())
            .and_then(|t| t.trim().parse::<i64>().ok())
    };
    Some((
        u32::try_from(num("col")?).ok()?,
        num("colOff").unwrap_or(0),
        u32::try_from(num("row")?).ok()?,
        num("rowOff").unwrap_or(0),
    ))
}

fn collect_anchor_display_shapes(
    xml: &str,
    anchor: roxmltree::Node<'_, '_>,
    palette: &[[u8; 3]],
    out: &mut Vec<DisplayShape>,
) {
    if anchor.tag_name().name() != "twoCellAnchor" {
        return;
    }
    let Some(from) = node_anchor_point(anchor, "from") else {
        return;
    };
    let Some(to) = node_anchor_point(anchor, "to") else {
        return;
    };
    let edit_as = match anchor.attribute("editAs") {
        Some("oneCell") => AnchorEditAs::OneCell,
        Some("absolute") => AnchorEditAs::Absolute,
        _ => AnchorEditAs::TwoCell,
    };
    for child in anchor.children().filter(|n| n.is_element()) {
        match child.tag_name().name() {
            "cxnSp" => {
                if let Some(ds) = parse_cxn_sp_node(xml, child, from, to, edit_as, None, palette) {
                    out.push(ds);
                }
            }
            "grpSp" => {
                collect_grp_sp_node(xml, child, from, to, edit_as, [0.0, 0.0, 1.0, 1.0], palette, 0, out);
            }
            _ => {}
        }
    }
}

fn xfrm_box(pr_node: roxmltree::Node<'_, '_>, child_space: bool) -> Option<(f64, f64, f64, f64, bool, bool)> {
    let xfrm = pr_node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "xfrm")?;
    let flip_h = matches!(xfrm.attribute("flipH"), Some("1") | Some("true"));
    let flip_v = matches!(xfrm.attribute("flipV"), Some("1") | Some("true"));
    let (off_name, ext_name) = if child_space {
        ("chOff", "chExt")
    } else {
        ("off", "ext")
    };
    let off = xfrm
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == off_name)?;
    let ext = xfrm
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == ext_name)?;
    let x = off.attribute("x")?.trim().parse::<f64>().ok()?;
    let y = off.attribute("y")?.trim().parse::<f64>().ok()?;
    let cx = ext.attribute("cx")?.trim().parse::<f64>().ok()?;
    let cy = ext.attribute("cy")?.trim().parse::<f64>().ok()?;
    Some((x, y, cx, cy, flip_h, flip_v))
}

fn map_sub_rect(parent: [f32; 4], ch: (f64, f64, f64, f64), item: (f64, f64, f64, f64)) -> [f32; 4] {
    let [px0, py0, px1, py1] = parent;
    let pw = px1 - px0;
    let ph = py1 - py0;
    let (ch_x, ch_y, ch_cx, ch_cy) = ch;
    let (x, y, cx, cy) = item;
    let fx0 = px0 + pw * ((x - ch_x) / ch_cx) as f32;
    let fy0 = py0 + ph * ((y - ch_y) / ch_cy) as f32;
    let fx1 = px0 + pw * ((x + cx - ch_x) / ch_cx) as f32;
    let fy1 = py0 + ph * ((y + cy - ch_y) / ch_cy) as f32;
    [fx0, fy0, fx1, fy1]
}

/// 组合图形展开的最大嵌套层数；更深的内容不展示（原始部件仍原样保留），防止畸形文件爆栈。
const MAX_GROUP_DEPTH: usize = 64;

#[allow(clippy::too_many_arguments)]
fn collect_grp_sp_node(
    xml: &str,
    grp: roxmltree::Node<'_, '_>,
    from: (u32, i64, u32, i64),
    to: (u32, i64, u32, i64),
    edit_as: AnchorEditAs,
    parent_rect: [f32; 4],
    palette: &[[u8; 3]],
    depth: usize,
    out: &mut Vec<DisplayShape>,
) {
    if depth >= MAX_GROUP_DEPTH {
        return;
    }
    let Some(grp_pr) = grp
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "grpSpPr")
    else {
        return;
    };
    let Some((ch_x, ch_y, ch_cx, ch_cy, group_h, group_v)) = xfrm_box(grp_pr, true) else {
        return;
    };
    if ch_cx <= 0.0 || ch_cy <= 0.0 {
        return;
    }
    let mut parent_rect = parent_rect;
    if group_h {
        parent_rect.swap(0, 2);
    }
    if group_v {
        parent_rect.swap(1, 3);
    }
    let mirror_h = parent_rect[0] > parent_rect[2];
    let mirror_v = parent_rect[1] > parent_rect[3];
    let ch = (ch_x, ch_y, ch_cx, ch_cy);
    let child_rect = |bounds| {
        let [x, y, u, v] = map_sub_rect(parent_rect, ch, bounds);
        [x.min(u), y.min(v), x.max(u), y.max(v)]
    };
    for child in grp.children().filter(|n| n.is_element()) {
        match child.tag_name().name() {
            "sp" => {
                let Some(sp_pr) = child
                    .children()
                    .find(|n| n.is_element() && n.tag_name().name() == "spPr")
                else {
                    continue;
                };
                let Some((x, y, cx, cy, flip_h, flip_v)) = xfrm_box(sp_pr, false) else {
                    continue;
                };
                let sub = child_rect((x, y, cx, cy));
                let flip_h = flip_h ^ mirror_h;
                let flip_v = flip_v ^ mirror_v;
                let slice = &xml[child.range()];
                let name = child
                    .descendants()
                    .find(|n| n.is_element() && n.tag_name().name() == "cNvPr")
                    .and_then(|n| n.attribute("name"))
                    .unwrap_or("形状")
                    .to_string();
                let is_tx = child
                    .descendants()
                    .find(|n| n.is_element() && n.tag_name().name() == "cNvSpPr")
                    .and_then(|n| n.attribute("txBox"))
                    .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
                let kind = find_tag(slice, "a:prstGeom")
                    .and_then(|pg| attr(&pg, "prst"))
                    .map(|prst| ShapeKind::from_prst(&prst, is_tx))
                    .unwrap_or(if is_tx { ShapeKind::TextBox } else { ShapeKind::Rect });
                let (fill, line, text_color) = resolve_shape_colors(slice, palette);
                let line_width_px = find_tag(slice, "a:ln")
                    .and_then(|ln| attr(&ln, "w"))
                    .and_then(|w| w.trim().parse::<f64>().ok())
                    .map(|w| (w / EMU_PER_PX) as f32)
                    .unwrap_or(1.25)
                    .clamp(1.0, 6.0);
                let text = extract_paragraphs_text(slice);
                let mut size = 11.0_f32;
                let mut bold = false;
                let mut italic = false;
                if let Some(rpr) = find_tag(slice, "a:rPr")
                    .or_else(|| find_tag(slice, "a:endParaRPr"))
                    .or_else(|| find_tag(slice, "a:defRPr"))
                {
                    if let Some(sz) = attr(&rpr, "sz").and_then(|v| v.parse::<i64>().ok()) {
                        size = sz_to_pt(sz);
                    }
                    bold = matches!(attr(&rpr, "b").as_deref(), Some("1") | Some("true"));
                    italic = matches!(attr(&rpr, "i").as_deref(), Some("1") | Some("true"));
                }
                let align = find_tag(slice, "a:pPr")
                    .and_then(|ppr| attr(&ppr, "algn"))
                    .map(|a| match a.as_str() {
                        "ctr" => 1,
                        "r" => 2,
                        _ => 0,
                    })
                    .unwrap_or(0);
                out.push(DisplayShape {
                    name,
                    kind,
                    edit_as,
                    from,
                    to,
                    sub_rect: Some(sub),
                    is_connector: false,
                    flip_h,
                    flip_v,
                    head_arrow: false,
                    tail_arrow: false,
                    text,
                    size,
                    bold,
                    italic,
                    color: text_color.unwrap_or([0, 0, 0]),
                    fill,
                    line,
                    line_width_px,
                    align,
                });
            }
            "cxnSp" => {
                let Some(sp_pr) = child
                    .children()
                    .find(|n| n.is_element() && n.tag_name().name() == "spPr")
                else {
                    continue;
                };
                let Some((x, y, cx, cy, _, _)) = xfrm_box(sp_pr, false) else {
                    continue;
                };
                let sub = child_rect((x, y, cx, cy));
                if let Some(mut ds) = parse_cxn_sp_node(xml, child, from, to, edit_as, Some(sub), palette) {
                    ds.flip_h ^= mirror_h;
                    ds.flip_v ^= mirror_v;
                    out.push(ds);
                }
            }
            "grpSp" => {
                let Some(nested_pr) = child
                    .children()
                    .find(|n| n.is_element() && n.tag_name().name() == "grpSpPr")
                else {
                    continue;
                };
                let Some((x, y, cx, cy, _, _)) = xfrm_box(nested_pr, false) else {
                    continue;
                };
                let nested_rect = map_sub_rect(parent_rect, ch, (x, y, cx, cy));
                collect_grp_sp_node(xml, child, from, to, edit_as, nested_rect, palette, depth + 1, out);
            }
            _ => {}
        }
    }
}

fn parse_cxn_sp_node(
    xml: &str,
    node: roxmltree::Node<'_, '_>,
    from: (u32, i64, u32, i64),
    to: (u32, i64, u32, i64),
    edit_as: AnchorEditAs,
    sub_rect: Option<[f32; 4]>,
    palette: &[[u8; 3]],
) -> Option<DisplayShape> {
    let slice = &xml[node.range()];
    let name = node
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "cNvPr")
        .and_then(|n| n.attribute("name"))
        .unwrap_or("连接线")
        .to_string();
    let (flip_h, flip_v) = node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "spPr")
        .and_then(|pr| pr.children().find(|n| n.is_element() && n.tag_name().name() == "xfrm"))
        .map(|xfrm| {
            (
                matches!(xfrm.attribute("flipH"), Some("1") | Some("true")),
                matches!(xfrm.attribute("flipV"), Some("1") | Some("true")),
            )
        })
        .unwrap_or((false, false));
    let (_, line, _) = resolve_shape_colors(slice, palette);
    let ln_tag = find_tag(slice, "a:ln");
    let line_width_px = ln_tag
        .as_deref()
        .and_then(|t| attr(t, "w"))
        .and_then(|w| w.trim().parse::<f64>().ok())
        .map(|w| (w / EMU_PER_PX) as f32)
        .unwrap_or(1.5)
        .clamp(1.0, 6.0);
    let ln_block = find_block(slice, "a:ln").unwrap_or_default();
    let head_arrow = find_tag(&ln_block, "a:headEnd")
        .and_then(|t| attr(&t, "type"))
        .is_some_and(|t| !t.eq_ignore_ascii_case("none"));
    let tail_arrow = find_tag(&ln_block, "a:tailEnd")
        .and_then(|t| attr(&t, "type"))
        .is_some_and(|t| !t.eq_ignore_ascii_case("none"));
    Some(DisplayShape {
        name,
        kind: ShapeKind::Line,
        edit_as,
        from,
        to,
        sub_rect,
        is_connector: true,
        flip_h,
        flip_v,
        head_arrow,
        tail_arrow,
        text: String::new(),
        size: 11.0,
        bold: false,
        italic: false,
        color: [0, 0, 0],
        fill: None,
        line,
        line_width_px,
        align: 0,
    })
}

/// 只匹配直接子元素，避免拾取文字变形或扩展节点中同名的 avLst。
fn drawing_child<'a>(
    xml: &'a str,
    local: &str,
) -> Option<(quick_xml::events::BytesStart<'a>, &'a str)> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    loop {
        match reader.read_event().ok()? {
            Event::Start(tag) => {
                let span = reader.read_to_end(tag.name()).ok()?;
                if tag.local_name().as_ref() == local {
                    return Some((tag, &xml[span.start as usize..span.end as usize]));
                }
            }
            Event::Empty(tag) if tag.local_name().as_ref() == local => return Some((tag, "")),
            Event::Eof => return None,
            _ => {}
        }
    }
}

fn drawing_attr(tag: &quick_xml::events::BytesStart<'_>, key: &str) -> Option<String> {
    let attr = tag.try_get_attribute(key).ok()??;
    Some(attr.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok()?.into_owned())
}

fn parse_av_lst(av_xml: &str) -> (Option<f32>, Option<f32>, String) {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(av_xml);
    let mut a1: Option<f32> = None;
    let mut a2: Option<f32> = None;
    let mut guides = String::new();
    while let Ok(event) = reader.read_event() {
        let tag = match event {
            Event::Start(tag) => {
                if reader.read_to_end(tag.name()).is_err() {
                    break;
                }
                tag
            }
            Event::Empty(tag) => tag,
            Event::Eof => break,
            _ => continue,
        };
        if tag.local_name().as_ref() != "gd" {
            continue;
        }
        let (Some(name), Some(fmla)) = (drawing_attr(&tag, "name"), drawing_attr(&tag, "fmla")) else {
            continue;
        };
        // 所有合法公式按原顺序保存，只有已知的数字常量参与本地手柄编辑。
        guides.push_str(&format!(r#"<a:gd name="{}" fmla="{}"/>"#, crate::xml_text::attr(&name), crate::xml_text::attr(&fmla)));
        let val = fmla
            .trim()
            .strip_prefix("val")
            .and_then(|s| s.trim().parse::<f64>().ok())
            .map(|v| (v / 100_000.0) as f32);
        let Some(v) = val else {
            continue;
        };
        match name.as_str() {
            "adj" | "adj1" => a1 = Some(v),
            "adj2" => a2 = Some(v),
            _ => {}
        }
    }
    if !guides.is_empty() {
        guides = format!("<a:avLst>{guides}</a:avLst>");
    }
    (a1, a2, guides)
}

// ---------------------------------------------------------------- 写

fn adj_units(value: f32) -> i64 {
    (value as f64 * 100_000.0).round() as i64
}

impl TextBox {
    fn original_guides(&self) -> Option<&ImportedShapeGuides> {
        self.imported_guides.as_deref().filter(|src| {
            src.kind == self.kind
                && src.adj1.map(adj_units) == self.adj1.map(adj_units)
                && src.adj2.map(adj_units) == self.adj2.map(adj_units)
        })
    }

    fn same_preset_geometry(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.adj1.map(adj_units) == other.adj1.map(adj_units)
            && self.adj2.map(adj_units) == other.adj2.map(adj_units)
            && self.original_guides() == other.original_guides()
    }
}

#[inline]
fn is_star_kind(kind: ShapeKind) -> bool {
    matches!(
        kind,
        ShapeKind::Star4 | ShapeKind::Star5 | ShapeKind::Star6 | ShapeKind::Star8
    )
}

/// ECMA-376 `presetShapeDefinitions.xml` 要求的 `adj1` 控制点名称。
#[inline]
pub(crate) fn ooxml_adj1_name(kind: ShapeKind) -> &'static str {
    if kind.capabilities().supports_adj2
        || matches!(
            kind,
            ShapeKind::ElbowConnector
                | ShapeKind::ElbowArrowConnector
                | ShapeKind::CurvedConnector
                | ShapeKind::SnipSameSideRect
        )
    {
        "adj1"
    } else {
        "adj"
    }
}

fn av_lst_xml(kind: ShapeKind, adj1: Option<f32>, adj2: Option<f32>) -> String {
    let caps = kind.capabilities();
    if !caps.supports_adj1 || kind == ShapeKind::FlowData {
        return "<a:avLst/>".to_string();
    }
    let two_adj = caps.supports_adj2;
    let mut inner = String::new();
    if let Some(v1) = adj1 {
        let name = ooxml_adj1_name(kind);
        let ooxml_v1 = if is_star_kind(kind) { v1 * 0.5 } else { v1 };
        let val = adj_units(ooxml_v1);
        inner.push_str(&format!("<a:gd name=\"{name}\" fmla=\"val {val}\"/>"));
    }
    if two_adj
        && let Some(v2) = adj2
    {
        let val = adj_units(v2);
        inner.push_str(&format!("<a:gd name=\"adj2\" fmla=\"val {val}\"/>"));
    }
    if inner.is_empty() {
        "<a:avLst/>".to_string()
    } else {
        format!("<a:avLst>{inner}</a:avLst>")
    }
}

fn line_xml_for(tb: &TextBox) -> String {
    match tb.line {
        Some(l) => {
            let w_emu = (tb.line_width_pt.clamp(0.25, 24.0) as f64 * 12700.0).round() as i64;
            let mut body = format!(
                "<a:solidFill><a:srgbClr val=\"{:02X}{:02X}{:02X}\"/></a:solidFill>",
                l[0], l[1], l[2]
            );
            if tb.line_dash != ShapeLineDash::Solid {
                body.push_str(&format!(
                    "<a:prstDash val=\"{}\"/>",
                    tb.line_dash.ooxml_val()
                ));
            }
            if tb.head_arrow != ShapeArrowEnd::None {
                body.push_str(&format!(
                    "<a:headEnd type=\"{}\" w=\"med\" len=\"med\"/>",
                    tb.head_arrow.ooxml_type()
                ));
            }
            if tb.tail_arrow != ShapeArrowEnd::None {
                body.push_str(&format!(
                    "<a:tailEnd type=\"{}\" w=\"med\" len=\"med\"/>",
                    tb.tail_arrow.ooxml_type()
                ));
            }
            format!("<a:ln w=\"{w_emu}\">{body}</a:ln>")
        }
        None => "<a:ln><a:noFill/></a:ln>".to_string(),
    }
}

fn fill_xml_for(tb: &TextBox) -> String {
    match tb.fill {
        Some(f) => {
            if tb.fill_alpha < 255 {
                let alpha = ((tb.fill_alpha as f64 / 255.0) * 100_000.0).round() as i64;
                format!(
                    "<a:solidFill><a:srgbClr val=\"{:02X}{:02X}{:02X}\"><a:alpha val=\"{alpha}\"/></a:srgbClr></a:solidFill>",
                    f[0], f[1], f[2]
                )
            } else {
                format!(
                    "<a:solidFill><a:srgbClr val=\"{:02X}{:02X}{:02X}\"/></a:solidFill>",
                    f[0], f[1], f[2]
                )
            }
        }
        None => "<a:noFill/>".to_string(),
    }
}

/// 一个文本框/矢量形状 → `<xdr:twoCellAnchor>` 片段
pub fn anchor_xml(tb: &TextBox) -> String {
    anchor_xml_with_id_in_scope(tb, tb.id, "")
}

fn anchor_xml_in_scope(tb: &TextBox, local_ns: &str) -> String {
    anchor_xml_with_id_in_scope(tb, tb.id, local_ns)
}

fn anchor_xml_with_id_in_scope(tb: &TextBox, id: u32, local_ns: &str) -> String {
    let algn = match tb.align {
        1 => "ctr",
        2 => "r",
        _ => "l",
    };
    let v_anchor = match tb.v_align {
        1 => "ctr",
        2 => "b",
        _ => "t",
    };
    let color = format!(
        "{:02X}{:02X}{:02X}",
        tb.color[0], tb.color[1], tb.color[2]
    );
    let mut sp_pr = if let Some(src) = tb.original_guides() {
        format!(r#"<a:prstGeom prst="{}">{}</a:prstGeom>"#, crate::xml_text::attr(&src.preset), src.av_lst)
    } else {
        let prst = tb.kind.prst_geom();
        let av_lst = av_lst_xml(tb.kind, tb.adj1, tb.adj2);
        format!(r#"<a:prstGeom prst="{prst}">{av_lst}</a:prstGeom>"#)
    };
    let tx_attr = if tb.kind == ShapeKind::TextBox {
        " txBox=\"1\""
    } else {
        ""
    };
    sp_pr.push_str(&fill_xml_for(tb));
    sp_pr.push_str(&line_xml_for(tb));
    if tb.shadow {
        sp_pr.push_str(
            "<a:effectLst><a:outerShdw blurRad=\"50800\" dist=\"38100\" dir=\"2700000\" algn=\"tl\" rotWithShape=\"0\"><a:srgbClr val=\"000000\"><a:alpha val=\"35000\"/></a:srgbClr></a:outerShdw></a:effectLst>",
        );
    }
    let mut xfrm_attrs = String::new();
    let rot_norm = tb.rot_deg.rem_euclid(360.0);
    if rot_norm > 0.005 && (360.0 - rot_norm) > 0.005 {
        let rot_60k = (rot_norm as f64 * 60000.0).round() as i64;
        xfrm_attrs.push_str(&format!(" rot=\"{rot_60k}\""));
    }
    if tb.flip_h {
        xfrm_attrs.push_str(" flipH=\"1\"");
    }
    if tb.flip_v {
        xfrm_attrs.push_str(" flipV=\"1\"");
    }
    // 多段文字 → 多个 <a:p>；空文本也要留一个空段落，否则 Excel 认为形状没有正文
    let paras: Vec<&str> = if tb.text.is_empty() {
        vec![""]
    } else {
        tb.text.split('\n').collect()
    };
    let mut body = String::new();
    for p in paras {
        body.push_str(&format!("<a:p><a:pPr algn=\"{algn}\"/>"));
        if !p.is_empty() {
            body.push_str(&format!(
                "<a:r><a:rPr lang=\"zh-CN\" sz=\"{}\"{}{}{}>\
                 <a:solidFill><a:srgbClr val=\"{color}\"/></a:solidFill>\
                 <a:latin typeface=\"等线\"/></a:rPr><a:t>{}</a:t></a:r>",
                pt_to_sz(tb.size),
                if tb.bold { " b=\"1\"" } else { "" },
                if tb.italic { " i=\"1\"" } else { "" },
                if tb.underline { " u=\"sng\"" } else { "" },
                crate::xml_text::text(p)
            ));
        }
        if p.is_empty() {
            body.push_str(&end_paragraph_style(&default_rpr_xml(tb)));
        }
        body.push_str("</a:p>");
    }
    let locks = if tb.lock_aspect {
        r#"><a:spLocks noChangeAspect="1"/></xdr:cNvSpPr>"#
    } else {
        "/>"
    };
    format!(
        "<xdr:twoCellAnchor editAs=\"{}\"{local_ns}>\
<xdr:from><xdr:col>{}</xdr:col><xdr:colOff>{}</xdr:colOff><xdr:row>{}</xdr:row><xdr:rowOff>{}</xdr:rowOff></xdr:from>\
<xdr:to><xdr:col>{}</xdr:col><xdr:colOff>{}</xdr:colOff><xdr:row>{}</xdr:row><xdr:rowOff>{}</xdr:rowOff></xdr:to>\
<xdr:sp macro=\"{}\" textlink=\"{}\">\
<xdr:nvSpPr><xdr:cNvPr id=\"{}\" name=\"{}\"/><xdr:cNvSpPr{tx_attr}{locks}</xdr:nvSpPr>\
<xdr:spPr><a:xfrm{xfrm_attrs}><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/></a:xfrm>{sp_pr}</xdr:spPr>\
<xdr:txBody><a:bodyPr wrap=\"{}\" rtlCol=\"0\" anchor=\"{v_anchor}\"/><a:lstStyle/>{body}</xdr:txBody>\
</xdr:sp><xdr:clientData/></xdr:twoCellAnchor>",
        edit_as_attr(tb.edit_as),
        tb.from.0,
        tb.from.1,
        tb.from.2,
        tb.from.3,
        tb.to.0,
        tb.to.1,
        tb.to.2,
        tb.to.3,
        crate::xml_text::attr(&tb.macro_name),
        crate::xml_text::attr(&tb.textlink),
        id,
        crate::xml_text::attr(&tb.name),
        if tb.wrap { "square" } else { "none" }
    )
}

const NS: &str = "xmlns:xdr=\"http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing\" \
xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"";

fn alloc_unique_cnvpr_id(
    occupied: &mut std::collections::HashSet<u32>,
    max_id: &mut u32,
) -> u32 {
    let mut candidate = (*max_id).saturating_add(1).max(2);
    while occupied.contains(&candidate) {
        // A kept object may already hold the largest id.
        candidate = candidate.checked_add(1).unwrap_or(2);
    }
    occupied.insert(candidate);
    *max_id = (*max_id).max(candidate);
    candidate
}

fn collect_cnvpr_ids_into(
    xml: &str,
    occupied: &mut std::collections::HashSet<u32>,
    max_id: &mut u32,
) {
    let mut rest = xml;
    while let Some(i) = rest.find("cNvPr") {
        let seg = &rest[i..];
        let Some(gt) = seg.find('>') else { break };
        let tag = &seg[..=gt];
        if let Some(id) = attr(tag, "id").and_then(|v| v.trim().parse::<u32>().ok()) {
            occupied.insert(id);
            *max_id = (*max_id).max(id);
        }
        rest = &seg[gt + 1..];
    }
}

pub(crate) fn patch_cnvpr_attr(block: &str, key: &str, value: &str) -> String {
    if let Some(i) = find_tag_pos(block, "xdr:cNvPr").or_else(|| find_tag_pos(block, "cNvPr"))
        && let Some(gt) = block[i..].find('>').map(|e| i + e)
    {
        let tag = set_attr(&block[i..=gt], key, value);
        return format!("{}{}{}", &block[..i], tag, &block[gt + 1..]);
    }
    block.to_string()
}

fn patch_sp_attr(block: &str, key: &str, value: &str) -> String {
    if let Some(i) = find_tag_pos(block, "xdr:sp").or_else(|| find_tag_pos(block, "sp"))
        && let Some(gt) = block[i..].find('>').map(|e| i + e)
    {
        let tag = set_attr(&block[i..=gt], key, value);
        return format!("{}{}{}", &block[..i], tag, &block[gt + 1..]);
    }
    block.to_string()
}

/// 新建一个只放文本框的 drawing 部件
pub fn new_drawing_xml(list: &[TextBox]) -> String {
    let mut body = String::new();
    let mut occupied = std::collections::HashSet::new();
    let mut max_id = 1u32;
    for tb in list {
        let id = if tb.id == 0 || occupied.contains(&tb.id) {
            alloc_unique_cnvpr_id(&mut occupied, &mut max_id)
        } else {
            occupied.insert(tb.id);
            max_id = max_id.max(tb.id);
            tb.id
        };
        body.push_str(&anchor_xml_with_id_in_scope(tb, id, ""));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<xdr:wsDr {NS}>{body}</xdr:wsDr>"
    )
}

/// 把 drawing XML 里属于我们的形状锚点换成模型里的这一批。
///
/// 只动「纯 `<xdr:sp>` 锚点」：图片（`<xdr:pic`）、图表（`<xdr:graphicFrame`）、
/// 组合（`<xdr:grpSp`）、连接线（`<xdr:cxnSp`）整块原样保留 —— 以前只排除
/// pic/graphicFrame，组合会被拆成普通文本框。
///
/// 名字能对上的形状，如果文本和锚点几何都没变，也整块保留：我们的 `anchor_xml`
/// 写不出 Excel 的 spPr 细节（off/ext、style、effectLst），无改动的形状不该被重写。
pub fn rewrite_drawing(xml: &str, list: &[TextBox]) -> String {
    rewrite_drawing_with_theme(xml, list, &crate::style_theme::DEFAULT_THEME_PALETTE)
}

pub fn rewrite_drawing_with_theme(xml: &str, list: &[TextBox], palette: &[[u8; 3]]) -> String {
    // 外部 drawing 可能使用其他前缀，或只在被替换的锚点内声明 a。
    // 只给新生成的锚点补命名空间，原块与根节点保持不变。
    let root = find_tag(xml, "xdr:wsDr").or_else(|| find_tag(xml, "wsDr"));
    let local_ns = if root.is_some_and(|tag| tag.contains("xmlns:a=") && tag.contains("xmlns:xdr=")) {
        String::new()
    } else {
        format!(" {NS}")
    };

    // 不把兼容分支里的同名形状当作第二、第三个可编辑对象。
    let mut occupied_ids = std::collections::HashSet::<u32>::new();
    let mut max_id = 1u32;
    let mut ranges = Vec::new();
    let mut last = 0;
    visit_textboxes(xml, |range, _| {
        collect_cnvpr_ids_into(&xml[last..range.start], &mut occupied_ids, &mut max_id);
        last = range.end;
        ranges.push(range);
    });
    collect_cnvpr_ids_into(&xml[last..], &mut occupied_ids, &mut max_id);
    let mut fragments = Vec::with_capacity(ranges.len());
    let mut used = vec![false; list.len()];
    for range in &ranges {
        let block = &xml[range.clone()];
        let block_id = anchor_cnvpr_id(block);
        let name = anchor_name(block);
        // 先按 (id, name) 精确配对，再按 name，且始终受 `!used[k]` 保护防止重名复制。
        // 只有 id 相同不算同一形状：删除后新建的形状会复用 id，内容也相同才是改名。
        let matched = list
            .iter()
            .enumerate()
            .position(|(k, tb)| {
                !used[k]
                    && block_id.is_some_and(|id| tb.id == id)
                    && name.as_deref() == Some(tb.name.as_str())
            })
            .or_else(|| {
                name.as_deref().and_then(|n| {
                    list.iter()
                        .enumerate()
                        .position(|(k, tb)| !used[k] && tb.name == n)
                })
            })
            .or_else(|| {
                let id = block_id?;
                let old = parse_drawing_with_theme(block, palette).into_iter().next()?;
                list.iter().enumerate().position(|(k, tb)| {
                    !used[k]
                        && tb.id == id
                        && tb.kind == old.kind
                        && (tb.from, tb.to) == (old.from, old.to)
                        && tb.text == old.text
                })
            });
        if let Some(k) = matched {
            used[k] = true;
            let mut emitted = if block_matches_with_theme(block, &list[k], palette) {
                block.to_string()
            } else if let Some(edited) = edit_block_with_theme(block, &list[k], palette) {
                // 原地改文字/字号/锚点，保住 Excel 的 spPr、prstGeom、style、scene3d/sp3d
                edited
            } else {
                anchor_xml_in_scope(&list[k], &local_ns)
            };
            let cur_id = anchor_cnvpr_id(&emitted).unwrap_or(0);
            if cur_id == 0 || occupied_ids.contains(&cur_id) {
                let fresh = alloc_unique_cnvpr_id(&mut occupied_ids, &mut max_id);
                emitted = patch_cnvpr_attr(&emitted, "id", &fresh.to_string());
            } else {
                occupied_ids.insert(cur_id);
                max_id = max_id.max(cur_id);
            }
            fragments.push((k, (range.start, emitted)));
        }
    }
    fragments.sort_unstable_by_key(|(k, _)| *k);
    let mut out = crate::xml_scope::drawing_slots(
        xml,
        &ranges,
        fragments.into_iter().map(|(_, slot)| slot).collect(),
    );
    let mut add = String::new();
    for (k, tb) in list.iter().enumerate() {
        if !used[k] {
            let id = if tb.id == 0 || occupied_ids.contains(&tb.id) {
                alloc_unique_cnvpr_id(&mut occupied_ids, &mut max_id)
            } else {
                occupied_ids.insert(tb.id);
                max_id = max_id.max(tb.id);
                tb.id
            };
            add.push_str(&anchor_xml_with_id_in_scope(tb, id, &local_ns));
        }
    }
    if !add.is_empty() {
        out = append_anchors_to_wsdr(out, &add);
    }
    out
}

fn append_anchors_to_wsdr(mut xml: String, anchors: &str) -> String {
    if anchors.is_empty() {
        return xml;
    }
    if let Ok(doc) = roxmltree::Document::parse(&xml) {
        let root = doc.root_element();
        if root.tag_name().name() == "wsDr" {
            let range = root.range();
            let raw = &xml[range.clone()];
            if raw.ends_with("/>") {
                let qname = raw
                    .strip_prefix('<')
                    .and_then(|s| {
                        s.split(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                            .next()
                    })
                    .unwrap_or("wsDr");
                let cut = range.end - 2;
                let mut out =
                    String::with_capacity(xml.len() + anchors.len() + qname.len() + 4);
                out.push_str(&xml[..cut]);
                out.push('>');
                out.push_str(anchors);
                out.push_str("</");
                out.push_str(qname);
                out.push('>');
                out.push_str(&xml[range.end..]);
                return out;
            }
            if let Some(close_rel) = raw.rfind("</") {
                xml.insert_str(range.start + close_rel, anchors);
                return xml;
            }
        }
    }
    if let Some(i) = xml.rfind("</xdr:wsDr>") {
        xml.insert_str(i, anchors);
    } else if let Some(i) = xml.rfind("</wsDr>") {
        xml.insert_str(i, anchors);
    }
    xml
}

/// 用同一个游标读取完整锚点，跳过注释与嵌套内容，写回保留原 XML 字节。
fn visit_anchor_ranges(xml: &str, mut visit: impl FnMut(std::ops::Range<usize>)) {
    use quick_xml::events::Event;
    let raw = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    let base = xml.len() - raw.len();
    let mut reader = quick_xml::Reader::from_str(raw);
    loop {
        let start = reader.buffer_position() as usize;
        let Ok(event) = reader.read_event() else { break };
        let tag = match event {
            Event::Start(tag) => tag,
            Event::Eof => break,
            _ => continue,
        };
        let name = tag.name();
        let local = name.as_ref().strip_prefix("xdr:").unwrap_or(name.as_ref());
        if !matches!(local, "twoCellAnchor" | "oneCellAnchor" | "absoluteAnchor") {
            continue;
        }
        if reader.read_to_end(name).is_err() {
            break;
        }
        visit(base + start..base + reader.buffer_position() as usize);
    }
    #[cfg(test)]
    crate::capacity::expansion_cost::add("drawing.scan_bytes", reader.buffer_position() as usize);
}

/// 替换锚点中的 `<xdr:from>...</xdr:from>` 或 `<xdr:to>...</xdr:to>` 坐标，保留前缀与其它元素。
pub(crate) fn replace_anchor_point(block: &str, which: &str, pt: (u32, i64, u32, i64)) -> Option<String> {
    for prefix in ["xdr:", ""] {
        let open = format!("<{prefix}{which}>");
        let close = format!("</{prefix}{which}>");
        if let Some(i) = block.find(&open) {
            let rest = &block[i..];
            let end_rel = rest.find(&close)?;
            let end = i + end_rel + close.len();
            let rep = format!(
                "<{prefix}{which}><{prefix}col>{}</{prefix}col><{prefix}colOff>{}</{prefix}colOff><{prefix}row>{}</{prefix}row><{prefix}rowOff>{}</{prefix}rowOff></{prefix}{which}>",
                pt.0, pt.1, pt.2, pt.3
            );
            let mut out = String::with_capacity(block.len() + rep.len());
            out.push_str(&block[..i]);
            out.push_str(&rep);
            out.push_str(&block[end..]);
            return Some(out);
        }
    }
    None
}

/// 命中形状的「原地改」：同步锚点位置、文字、rPr（字号/粗体/斜体/颜色）、对齐与换行；
/// 若填充或边框样式相对原块发生变化且无法原地修补，则返回 None 退回整块重写以防修改静默丢失。
fn edit_block_with_theme(block: &str, tb: &TextBox, palette: &[[u8; 3]]) -> Option<String> {
    let orig = parse_drawing_with_theme(block, palette).into_iter().next();
    let mut work = block.to_string();
    if anchor_points(&work).is_none_or(|(f, t)| f != tb.from || t != tb.to) {
        work = replace_anchor_point(&work, "from", tb.from)?;
        work = replace_anchor_point(&work, "to", tb.to)?;
    }
    if let Some(ref parsed) = orig {
        if !parsed.same_preset_geometry(tb)
            || (parsed.rot_deg.rem_euclid(360.0) - tb.rot_deg.rem_euclid(360.0)).abs() >= 0.05
            || parsed.flip_h != tb.flip_h
            || parsed.flip_v != tb.flip_v
            || parsed.shadow != tb.shadow
            || parsed.v_align != tb.v_align
            || parsed.underline != tb.underline
            || parsed.edit_as != tb.edit_as
        {
            // 几何类别、旋转/翻转、变形参数、阴影或文本垂直对齐/下划线变动时整块重写，确保全部属性无损写回
            return None;
        }
        if parsed.lock_aspect != tb.lock_aspect {
            work = patch_aspect_lock(&work, tb.lock_aspect)?;
        }
        if parsed.name != tb.name {
            work = patch_cnvpr_attr(&work, "name", &crate::xml_text::attr(&tb.name));
        }
        if parsed.textlink != tb.textlink {
            work = patch_sp_attr(&work, "textlink", &crate::xml_text::attr(&tb.textlink));
        }
        if parsed.macro_name != tb.macro_name {
            work = patch_sp_attr(&work, "macro", &crate::xml_text::attr(&tb.macro_name));
        }
        let fill_changed = parsed.fill != tb.fill || parsed.fill_alpha != tb.fill_alpha;
        let line_changed = parsed.line != tb.line
            || (parsed.line_width_pt - tb.line_width_pt).abs() >= 0.02
            || parsed.line_dash != tb.line_dash
            || parsed.head_arrow != tb.head_arrow
            || parsed.tail_arrow != tb.tail_arrow;
        if fill_changed || line_changed {
            work = patch_sp_pr_style(&work, tb, fill_changed, line_changed)?;
        }
        if parsed.align != tb.align {
            work = patch_ppr_align(&work, tb.align);
        }
        if parsed.wrap != tb.wrap {
            work = patch_body_wrap(&work, tb.wrap);
        }
    }
    let text_changed = orig.as_ref().is_none_or(|parsed| parsed.text != tb.text);
    let color_changed = orig.as_ref().is_none_or(|parsed| parsed.color != tb.color);
    let run_style_changed = orig.as_ref().is_none_or(|parsed| {
        (parsed.size - tb.size).abs() >= 0.01
            || parsed.bold != tb.bold
            || parsed.italic != tb.italic
            || color_changed
    });
    // 仅位移或修改容器样式而文字与 run 样式未变时，直接返回修补后的原块：
    // 避免空文本形状（`<a:p/>`）因缺少 `</a:p>` 被退回整块重写并丢失 `<xdr:style>` / `<a:scene3d>` / `<a:sp3d>`。
    if !text_changed && !run_style_changed {
        return Some(work);
    }
    // 仅支持标准 `a:` 前缀的 txBody 原地修补；自定义前缀（如 `d:`）安全退回整块重写以防未绑定前缀。
    let uses_a = work.contains("<a:") || !work.contains("xmlns:d=");
    if !uses_a {
        return None;
    }
    if !text_changed {
        if ["a:r", "a:fld", "a:rPr"].iter().any(|tag| has_tag(&work, tag)) {
            work = tune_runs_with_color(&work, tb, color_changed);
        }
        return Some(map_shape_paragraphs(&work, |inner| {
            if has_tag(inner, "a:r") || has_tag(inner, "a:fld") {
                return inner.to_owned();
            }
            let style = end_paragraph_style(&extract_rpr_template(inner, tb, color_changed));
            if let Some(at) = find_tag_pos(inner, "a:endParaRPr")
                && let Some(gt) = inner[at..].find('>').map(|n| at + n + 1)
            {
                let end = if inner[at..gt].ends_with("/>") {
                    gt
                } else if let Some(last) = inner[gt..].find("</a:endParaRPr>") {
                    gt + last + "</a:endParaRPr>".len()
                } else {
                    return inner.to_owned();
                };
                return format!("{}{}{}", &inner[..at], style, &inner[end..]);
            }
            format!("{inner}{style}")
        }));
    }
    // 文字发生变化（含多行 `\n` / 空行 / 原空形状插入文字 / 清空文字）：
    // 在 `<xdr:txBody>` 内重建 `<a:p>` 段落列表，保留 `spPr` / `style` / `bodyPr` / `lstStyle` / `textlink` / `macro`。
    rebuild_tx_body_paragraphs(&work, tb, color_changed)
}

fn default_rpr_xml(tb: &TextBox) -> String {
    let color = format!(
        "{:02X}{:02X}{:02X}",
        tb.color[0], tb.color[1], tb.color[2]
    );
    format!(
        "<a:rPr lang=\"zh-CN\" sz=\"{}\"{}{}{}>\
         <a:solidFill><a:srgbClr val=\"{color}\"/></a:solidFill>\
         <a:latin typeface=\"等线\"/></a:rPr>",
        pt_to_sz(tb.size),
        if tb.bold { " b=\"1\"" } else { "" },
        if tb.italic { " i=\"1\"" } else { "" },
        if tb.underline { " u=\"sng\"" } else { "" },
    )
}

fn find_first_tag_pos_any(xml: &str, tags: &[&str]) -> Option<usize> {
    tags.iter().filter_map(|t| find_tag_pos(xml, t)).min()
}

fn strip_fill_blocks(inner: &str) -> String {
    let mut cleaned = strip_block(inner, "a:solidFill");
    cleaned = strip_block(&cleaned, "solidFill");
    cleaned = strip_block(&cleaned, "a:noFill");
    cleaned = strip_block(&cleaned, "noFill");
    cleaned = strip_block(&cleaned, "a:gradFill");
    cleaned = strip_block(&cleaned, "gradFill");
    cleaned = strip_block(&cleaned, "a:blipFill");
    cleaned = strip_block(&cleaned, "blipFill");
    cleaned = strip_block(&cleaned, "a:pattFill");
    cleaned = strip_block(&cleaned, "pattFill");
    cleaned = strip_block(&cleaned, "a:grpFill");
    cleaned = strip_block(&cleaned, "grpFill");
    cleaned
}

fn rpr_insert_fill_pos(inner: &str) -> usize {
    // ECMA-376 CT_TextCharacterProperties: ln -> EG_FillProperties -> effectLst/effectDag/highlight/uLn.../latin/ea/cs/...
    if let Some(i) = find_tag_pos(inner, "a:ln").or_else(|| find_tag_pos(inner, "ln"))
        && let Some(gt) = inner[i..].find('>').map(|e| i + e)
    {
        if inner[i..=gt].ends_with("/>") {
            return gt + 1;
        }
        if let Some(end) = inner[gt + 1..]
            .find("</a:ln>")
            .map(|e| gt + 1 + e + "</a:ln>".len())
            .or_else(|| {
                inner[gt + 1..]
                    .find("</ln>")
                    .map(|e| gt + 1 + e + "</ln>".len())
            })
        {
            return end;
        }
    }
    0
}

fn patch_rpr_element(open_tag: &str, inner: Option<&str>, tb: &TextBox, update_color: bool) -> String {
    let mut tag = open_tag.to_string();
    let self_closing = tag.ends_with("/>");
    if tb.size > 0.0 {
        tag = set_attr(&tag, "sz", &format!("{}", pt_to_sz(tb.size)));
    }
    tag = set_attr(&tag, "b", if tb.bold { "1" } else { "0" });
    tag = set_attr(&tag, "i", if tb.italic { "1" } else { "0" });
    if tb.underline {
        tag = set_attr(&tag, "u", "sng");
    }
    let fill_xml = format!(
        "<a:solidFill><a:srgbClr val=\"{:02X}{:02X}{:02X}\"/></a:solidFill>",
        tb.color[0], tb.color[1], tb.color[2]
    );
    if self_closing {
        if update_color {
            let open = &tag[..tag.len() - 2];
            return format!("{open}>{fill_xml}</a:rPr>");
        }
        return tag;
    }
    let body = inner.unwrap_or("");
    let new_body = if update_color {
        let mut cleaned = strip_fill_blocks(body);
        let at = rpr_insert_fill_pos(&cleaned);
        cleaned.insert_str(at, &fill_xml);
        cleaned
    } else {
        body.to_string()
    };
    format!("{tag}{new_body}</a:rPr>")
}

fn extract_rpr_template(block: &str, tb: &TextBox, update_color: bool) -> String {
    let extract = |tag_name: &str, close_name: &str| -> Option<(String, Option<String>)> {
        let i = find_tag_pos(block, tag_name)?;
        let gt = block[i..].find('>').map(|e| i + e)?;
        let open = block[i..=gt].replacen(tag_name, "a:rPr", 1);
        if block[i..=gt].ends_with("/>") {
            return Some((open, None));
        }
        let close = block[gt + 1..].find(close_name).map(|e| gt + 1 + e)?;
        Some((open, Some(block[gt + 1..close].to_string())))
    };
    if let Some((open, inner)) = extract("a:rPr", "</a:rPr>")
        .or_else(|| extract("a:endParaRPr", "</a:endParaRPr>"))
        .or_else(|| extract("a:defRPr", "</a:defRPr>"))
    {
        let has_fill = inner.as_deref().is_some_and(|s| {
            has_tag(s, "a:solidFill")
                || has_tag(s, "solidFill")
                || has_tag(s, "a:gradFill")
                || has_tag(s, "a:pattFill")
        });
        patch_rpr_element(&open, inner.as_deref(), tb, update_color || !has_fill)
    } else {
        default_rpr_xml(tb)
    }
}

fn rebuild_tx_body_paragraphs(block: &str, tb: &TextBox, color_changed: bool) -> Option<String> {
    let (open_pat, close_pat) = if find_tag_pos(block, "xdr:txBody").is_some() {
        ("xdr:txBody", "</xdr:txBody>")
    } else if find_tag_pos(block, "txBody").is_some() {
        ("txBody", "</txBody>")
    } else {
        return None;
    };
    let s = find_tag_pos(block, open_pat)?;
    let gt = s + block[s..].find('>')?;
    if block[s..=gt].ends_with("/>") {
        return None;
    }
    let e = gt + 1 + block[gt + 1..].find(close_pat)?;
    let inner = &block[gt + 1..e];
    let first_p = find_tag_pos(inner, "a:p")
        .or_else(|| find_tag_pos(inner, "p"))
        .unwrap_or(inner.len());
    let header = &inner[..first_p];
    let algn = match tb.align {
        1 => "ctr",
        2 => "r",
        _ => "l",
    };
    // Bullets and spacing are children of the first paragraph's properties: keep them all.
    let ppr_xml = find_tag_pos(inner, "a:pPr")
        .and_then(|at| {
            let open_end = at + inner[at..].find('>')? + 1;
            let open = set_attr(&inner[at..open_end], "algn", algn);
            if open.ends_with("/>") {
                return Some(open);
            }
            let close = "</a:pPr>";
            let end = open_end + inner[open_end..].find(close)? + close.len();
            Some(open + &inner[open_end..end])
        })
        .unwrap_or_else(|| format!("<a:pPr algn=\"{algn}\"/>"));
    let rpr_xml = extract_rpr_template(inner, tb, color_changed);
    let paras: Vec<&str> = if tb.text.is_empty() {
        vec![""]
    } else {
        tb.text.split('\n').collect()
    };
    let mut rebuilt = String::with_capacity(tb.text.len() + paras.len() * (rpr_xml.len() + 48));
    for line in paras {
        rebuilt.push_str("<a:p>");
        rebuilt.push_str(&ppr_xml);
        if !line.is_empty() {
            rebuilt.push_str("<a:r>");
            rebuilt.push_str(&rpr_xml);
            rebuilt.push_str("<a:t>");
            rebuilt.push_str(&crate::xml_text::text(line));
            rebuilt.push_str("</a:t></a:r>");
        }
        if line.is_empty() {
            rebuilt.push_str(&end_paragraph_style(&rpr_xml));
        }
        rebuilt.push_str("</a:p>");
    }
    let mut out = String::with_capacity(block.len() + rebuilt.len());
    out.push_str(&block[..gt + 1]);
    out.push_str(header);
    out.push_str(&rebuilt);
    out.push_str(&block[e..]);
    Some(out)
}

fn patch_sp_pr_style(
    block: &str,
    tb: &TextBox,
    fill_changed: bool,
    line_changed: bool,
) -> Option<String> {
    let (open_pat, close_pat) = if block.contains("<xdr:spPr") {
        ("<xdr:spPr", "</xdr:spPr>")
    } else if block.contains("<spPr") {
        ("<spPr", "</spPr>")
    } else {
        return None;
    };
    let s = block.find(open_pat)?;
    let gt = s + block[s..].find('>')?;
    if block[s..=gt].ends_with("/>") {
        return None;
    }
    let e = gt + block[gt..].find(close_pat)?;
    let inner = &block[gt + 1..e];
    // 只替换真正改过的部分：仅改边框时保留图片、渐变等原填充，仅改填充时保留原边框细节。
    let old_line = ["a:ln", "ln"].into_iter().find_map(|tag| tag_block(inner, tag));
    let mut cleaned = match old_line {
        Some(line) => inner.replacen(line, "", 1),
        None => inner.to_string(),
    };
    let fill_xml = if fill_changed {
        cleaned = strip_fill_blocks(&cleaned);
        fill_xml_for(tb)
    } else {
        String::new()
    };
    let line_xml = if line_changed {
        line_xml_for(tb)
    } else {
        old_line.unwrap_or_default().to_string()
    };
    // OOXML CT_ShapeProperties 顺序：xfrm → prstGeom/custGeom → fill → ln → effectLst/effectDag → scene3d → sp3d → extLst
    let insert_at = find_first_tag_pos_any(
        &cleaned,
        &[
            "a:effectLst",
            "effectLst",
            "a:effectDag",
            "effectDag",
            "a:scene3d",
            "scene3d",
            "a:sp3d",
            "sp3d",
            "a:extLst",
            "extLst",
        ],
    )
    .unwrap_or(cleaned.len());
    cleaned.insert_str(insert_at, &format!("{fill_xml}{line_xml}"));
    let mut out = String::with_capacity(block.len() + 64);
    out.push_str(&block[..gt + 1]);
    out.push_str(&cleaned);
    out.push_str(&block[e..]);
    Some(out)
}

/// The whole first `<tag …>…</tag>` (or `<tag …/>`) as it stands in `xml`.
fn tag_block<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let start = find_tag_pos(xml, tag)?;
    let open_end = start + xml[start..].find('>')? + 1;
    if xml[start..open_end].ends_with("/>") {
        return Some(&xml[start..open_end]);
    }
    let close = format!("</{tag}>");
    let end = open_end + xml[open_end..].find(&close)? + close.len();
    Some(&xml[start..end])
}

fn patch_aspect_lock(xml: &str, locked: bool) -> Option<String> {
    let mut out = xml.to_owned();
    if let Some(i) = find_first_tag_pos_any(xml, &["a:spLocks", "spLocks"]) {
        let end = i + xml[i..].find('>')? + 1;
        let tag = set_attr(
            &xml[i..end],
            "noChangeAspect",
            if locked { "1" } else { "0" },
        );
        out.replace_range(i..end, &tag);
    } else if locked {
        let name = if has_tag(xml, "xdr:cNvSpPr") {
            "xdr:cNvSpPr"
        } else {
            "cNvSpPr"
        };
        let i = find_tag_pos(xml, name)?;
        let end = i + xml[i..].find('>')? + 1;
        let mark = r#"<a:spLocks xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" noChangeAspect="1"/>"#;
        if xml[i..end].ends_with("/>") {
            out.replace_range(end - 2..end, &format!(">{mark}</{name}>"));
        } else {
            out.insert_str(end, mark);
        }
    }
    Some(out)
}

fn end_paragraph_style(style: &str) -> String {
    style
        .replacen("<a:rPr", "<a:endParaRPr", 1)
        .replace("</a:rPr>", "</a:endParaRPr>")
}

fn map_shape_paragraphs(xml: &str, mut update: impl FnMut(&str) -> String) -> String {
    let mut out = String::with_capacity(xml.len() + 64);
    let mut rest = xml;
    while let Some(i) = find_tag_pos(rest, "a:p") {
        let Some(gt) = rest[i..].find('>').map(|v| i + v + 1) else {
            break;
        };
        if rest[i..gt].ends_with("/>") {
            out.push_str(&rest[..gt - 2]);
            out.push('>');
            out.push_str(&update(""));
            out.push_str("</a:p>");
            rest = &rest[gt..];
        } else {
            let Some(end) = rest[gt..].find("</a:p>").map(|v| gt + v) else {
                break;
            };
            out.push_str(&rest[..gt]);
            out.push_str(&update(&rest[gt..end]));
            rest = &rest[end..];
        }
    }
    out.push_str(rest);
    out
}

fn patch_ppr_align(xml: &str, align: u8) -> String {
    let algn = match align {
        1 => "ctr",
        2 => "r",
        _ => "l",
    };
    map_shape_paragraphs(xml, |inner| {
        if let Some(i) = find_tag_pos(inner, "a:pPr")
            && let Some(end) = inner[i..].find('>').map(|gt| i + gt + 1)
        {
            let tag = set_attr(&inner[i..end], "algn", algn);
            format!("{}{}{}", &inner[..i], tag, &inner[end..])
        } else {
            format!(r#"<a:pPr algn="{algn}"/>{inner}"#)
        }
    })
}

fn patch_body_wrap(xml: &str, wrap: bool) -> String {
    let val = if wrap { "square" } else { "none" };
    if let Some(i) = xml.find("<a:bodyPr") {
        let seg = &xml[i..];
        if let Some(gt) = seg.find('>') {
            let tag = set_attr(&seg[..=gt], "wrap", val);
            return format!("{}{}{}", &xml[..i], tag, &seg[gt + 1..]);
        }
    }
    xml.to_string()
}

/// 把所有 `<a:r>` 里的 `<a:rPr>`（含自闭合与缺省 `<a:rPr>`、`schemeClr` 颜色）对齐模型。
fn tune_runs_with_color(xml: &str, tb: &TextBox, update_color: bool) -> String {
    // 第一步：为缺少 `<a:rPr>` 的 `<a:r>` 补上标准 `<a:rPr>`。
    let mut with_rpr = String::with_capacity(xml.len() + 64);
    let mut scan = xml;
    // 链接单元格的文字在 `<a:fld>` 里，与 `<a:r>` 同样处理。
    while let Some(i) = find_first_tag_pos_any(scan, &["a:r", "a:fld"]) {
        let close = if find_tag_pos(&scan[i..], "a:r") == Some(0) { "</a:r>" } else { "</a:fld>" };
        with_rpr.push_str(&scan[..i]);
        let seg = &scan[i..];
        let Some(gt) = seg.find('>') else {
            with_rpr.push_str(seg);
            scan = "";
            break;
        };
        with_rpr.push_str(&seg[..=gt]);
        scan = &seg[gt + 1..];
        if !seg[..=gt].ends_with("/>")
            && let Some(r_end) = scan.find(close)
            && !has_tag(&scan[..r_end], "a:rPr")
        {
            with_rpr.push_str(&default_rpr_xml(tb));
        }
    }
    with_rpr.push_str(scan);

    // 第二步：更新全部 `<a:rPr>`（支持自闭合展开与 `schemeClr` 替换为 `srgbClr`）。
    let mut out = String::with_capacity(with_rpr.len() + 64);
    let mut rest = with_rpr.as_str();
    while let Some(i) = find_tag_pos(rest, "a:rPr") {
        out.push_str(&rest[..i]);
        let seg = &rest[i..];
        let Some(gt) = seg.find('>') else {
            out.push_str(seg);
            return out;
        };
        let open_tag = &seg[..=gt];
        rest = &seg[gt + 1..];
        if open_tag.ends_with("/>") {
            out.push_str(&patch_rpr_element(open_tag, None, tb, update_color));
        } else if let Some(rel) = rest.find("</a:rPr>") {
            let inner = &rest[..rel];
            out.push_str(&patch_rpr_element(open_tag, Some(inner), tb, update_color));
            rest = &rest[rel + "</a:rPr>".len()..];
        } else {
            out.push_str(open_tag);
        }
    }
    out.push_str(rest);
    out
}

fn set_attr(tag: &str, name: &str, value: &str) -> String {
    let bytes = tag.as_bytes();
    let kbytes = name.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = tag[from..].find(name) {
        let i = from + rel;
        let prev_ok = i > 0 && bytes[i - 1].is_ascii_whitespace();
        let mut p = i + kbytes.len();
        if prev_ok {
            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
            if p < bytes.len() && bytes[p] == b'=' {
                p += 1;
                while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                    p += 1;
                }
                if let Some(&quote) = bytes.get(p).filter(|&&b| b == b'"' || b == b'\'') {
                    let val_start = p + 1;
                    if let Some(q) = tag[val_start..].find(quote as char) {
                        let mut t = tag.to_string();
                        if quote == b'\'' && value.contains('\'') {
                            let escaped = value.replace('\'', "&apos;");
                            t.replace_range(val_start..val_start + q, &escaped);
                        } else {
                            t.replace_range(val_start..val_start + q, value);
                        }
                        return t;
                    }
                }
            }
        }
        from = i + kbytes.len();
    }
    let self_closing = tag.ends_with("/>");
    let insert_at = if self_closing { tag.len() - 2 } else { tag.len() - 1 };
    let mut t = tag.to_string();
    t.insert_str(insert_at, &format!(" {name}=\"{value}\""));
    t
}

fn anchor_cnvpr_id(block: &str) -> Option<u32> {
    let tag = find_tag(block, "xdr:cNvPr").or_else(|| find_tag(block, "cNvPr"))?;
    attr(&tag, "id")?.trim().parse().ok()
}

fn anchor_name(block: &str) -> Option<String> {
    let tag = find_tag(block, "xdr:cNvPr").or_else(|| find_tag(block, "cNvPr"))?;
    attr(&tag, "name")
}

/// 文本、锚点几何与全部已建模样式都没变 → 保留原块（避免丢 Excel 细节）
fn block_matches_with_theme(block: &str, tb: &TextBox, palette: &[[u8; 3]]) -> bool {
    let Some(parsed) = parse_drawing_with_theme(block, palette).into_iter().next() else {
        return false;
    };
    parsed.from == tb.from
        && parsed.to == tb.to
        && parsed.edit_as == tb.edit_as
        && parsed.lock_aspect == tb.lock_aspect
        && parsed.name == tb.name
        && parsed.text == tb.text
        && parsed.textlink == tb.textlink
        && parsed.macro_name == tb.macro_name
        && parsed.same_preset_geometry(tb)
        && parsed.fill == tb.fill
        && parsed.fill_alpha == tb.fill_alpha
        && parsed.line == tb.line
        && (parsed.line_width_pt - tb.line_width_pt).abs() < 0.02
        && parsed.line_dash == tb.line_dash
        && parsed.head_arrow == tb.head_arrow
        && parsed.tail_arrow == tb.tail_arrow
        && (parsed.rot_deg.rem_euclid(360.0) - tb.rot_deg.rem_euclid(360.0)).abs() < 0.05
        && parsed.flip_h == tb.flip_h
        && parsed.flip_v == tb.flip_v
        && (parsed.size - tb.size).abs() < 0.01
        && parsed.bold == tb.bold
        && parsed.italic == tb.italic
        && parsed.underline == tb.underline
        && parsed.color == tb.color
        && parsed.align == tb.align
        && parsed.v_align == tb.v_align
        && parsed.wrap == tb.wrap
        && parsed.shadow == tb.shadow
}

/// 取 <xdr:from> / <xdr:to> 里的四个整数（col, colOff, row, rowOff）
pub(crate) fn anchor_points(block: &str) -> Option<((u32, i64, u32, i64), (u32, i64, u32, i64))> {
    let from = point_after(block, "from")?;
    let to = point_after(block, "to")?;
    Some((from, to))
}

fn point_after(block: &str, tag: &str) -> Option<(u32, i64, u32, i64)> {
    let mut reader = quick_xml::Reader::from_str(block);
    let mut marker = false;
    let mut in_anchor = false;
    let mut coords: [Option<i64>; 4] = [None; 4];
    loop {
        use quick_xml::events::Event;
        match reader.read_event().ok()? {
            Event::Start(e) if !in_anchor => {
                in_anchor = true;
                if e.local_name().as_ref() == tag {
                    marker = true;
                }
            }
            Event::Start(e) if !marker => {
                if e.local_name().as_ref() == tag {
                    marker = true;
                } else {
                    reader.read_to_end(e.name()).ok()?;
                }
            }
            Event::Start(e) => {
                if let Some(i) = ["col", "colOff", "row", "rowOff"].iter()
                    .position(|s| e.local_name().as_ref() == *s)
                {
                    let text = crate::xml_scope::simple_text(|| reader.read_event()).ok()?;
                    coords[i] = text.trim().parse().ok();
                } else {
                    reader.read_to_end(e.name()).ok()?;
                }
            }
            Event::End(_) if marker => break,
            Event::End(_) | Event::Eof => return None,
            _ => {}
        }
    }
    let [col, x, row, y] = coords;
    Some((u32::try_from(col?).ok()?, x.unwrap_or(0), u32::try_from(row?).ok()?, y.unwrap_or(0)))
}

// ---------------------------------------------------------------- 存

pub(crate) fn rels_part(sheet_part: &str) -> String {
    rels::part_for(sheet_part)
}

pub(crate) fn has_part(path: &Path, name: &str) -> bool {
    crate::patch::stage_has_part(path, name)
}

/// Each save pass allocates drawing part numbers from one sequence for all its sheets.
pub(crate) fn next_drawing_no(path: &Path) -> anyhow::Result<u32> {
    let max = crate::patch::stage_entries_checked(path)?
        .iter()
        .filter_map(|name| {
            name.strip_prefix("xl/drawings/drawing")?
                .strip_suffix(".xml")?
                .parse::<u32>()
                .ok()
        })
        .max()
        .unwrap_or(0);
    max.checked_add(1).ok_or_else(|| anyhow::anyhow!("绘图编号已用尽"))
}


/// 找到（没有就建）工作表对应的 drawing 部件；返回部件名与是否需要补关系
pub(crate) fn ensure_drawing(
    path: &Path,
    sheet_part: &str,
    xml: &str,
    next: &mut u32,
) -> anyhow::Result<(String, String, Option<String>)> {
    // 已有 <drawing r:id> → 从 rels 拿 Target
    let slot = drawing_slot(xml)?;
    anyhow::ensure!(!slot.strict, "暂不支持改写 Strict 工作表中的绘图部件");
    if let Some(rid) = slot.rid {
        let part = drawing_target(path,sheet_part,&rid,false)?;
        anyhow::ensure!(has_part(path,&part), "缺少工作表引用的绘图部件 {part}");
        let rels = rels_part(&part);
        return Ok((part, rels, None));
    }
    let no = *next;
    *next = no.checked_add(1).ok_or_else(|| anyhow::anyhow!("绘图编号已用尽"))?;
    let part = format!("xl/drawings/drawing{no}.xml");
    let rels_p = rels_part(&part);
    let taken = rels::list(&rels::read(path, &rels_part(sheet_part))?.unwrap_or_default());
    let rid = (no..).map(|i| format!("rIdDrawTb{i}")).find(|id| !taken.iter().any(|rel| rel.id == *id))
        .ok_or_else(|| anyhow::anyhow!("工作表的关系标识不足"))?;
    Ok((part, rels_p, Some(rid)))
}


fn read_theme_palette(path: &Path) -> Vec<[u8; 3]> {
    let read_entry = |name: &str| -> Option<String> {
        let bytes = crate::patch::stage_read_part(path, name)?;
        String::from_utf8(bytes).ok()
    };
    let theme_xml = read_entry("xl/theme/theme1.xml").or_else(|| {
        let alt = crate::patch::stage_entries(path)
            .into_iter()
            .find(|n| n.starts_with("xl/theme/") && n.ends_with(".xml"))?;
        read_entry(&alt)
    });
    if let Some(xml) = theme_xml {
        let p = crate::style_theme::parse_palette(&xml);
        if !p.is_empty() {
            return p;
        }
    }
    crate::style_theme::DEFAULT_THEME_PALETTE.to_vec()
}

pub(crate) fn has_linked_text(sheet: &crate::model::Sheet) -> bool {
    sheet.textboxes.iter().any(|shape| !shape.textlink.is_empty())
}

/// Some readers use the last text stored in the drawing even after a full calculation.
/// Compare with the outgoing XML, not the live shape: after save and undo, that shape
/// can already have the old text while the last saved package still has the newer one.
fn refresh_linked_text(
    drawing: &str,
    wb: &crate::model::Workbook,
    sheet_idx: usize,
    palette: &[[u8; 3]],
) -> Option<String> {
    let mut out = String::new();
    let mut last = 0;
    visit_textboxes(drawing, |range, points| {
        let block = &drawing[range.clone()];
        if !block.contains("textlink") {
            return;
        }
        let mut tb = parse_textbox_anchor(block, palette, points);
        let Some((si, r, c)) = linked_cell(wb, sheet_idx, &tb.textlink) else { return };
        let text = wb.display_cell(si, r, c);
        if text == tb.text {
            return;
        }
        // Keep the existing run, font, fields, anchor and extension XML byte-for-byte
        // when only the text of a single run changes.
        let replace_run = || {
            let body = find_block(block, "xdr:txBody").or_else(|| find_block(block, "txBody"))?;
            if text.contains('\n') || tb.text.contains('\n') || body.is_empty() {
                return None;
            }
            let token = find_tag_pos(&body, "a:t")?;
            let start = token + body[token..].find('>')? + 1;
            if body[token..start].ends_with("/>") {
                return None;
            }
            let end = start + body[start..].find("</a:t>")?;
            if find_tag_pos(&body[end..], "a:t").is_some() || body[start..end].contains('<') {
                return None;
            }
            let offset = block.find(&body)?;
            let (start, end) = (offset + start, offset + end);
            let mut result = block.to_owned();
            result.replace_range(start..end, &crate::xml_text::text(&text));
            Some(result)
        };
        let changed = replace_run().or_else(|| {
            // Only rebuild supported DrawingML paragraphs, never an unrecognised shape.
            if !has_tag(block, "a:p") {
                return None;
            }
            tb.text = text;
            rebuild_tx_body_paragraphs(block, &tb, false)
        });
        if let Some(changed) = changed {
            out.push_str(&drawing[last..range.start]);
            out.push_str(&changed);
            last = range.end;
        }
    });
    if last == 0 {
        return None;
    }
    out.push_str(&drawing[last..]);
    Some(out)
}

/// 保存收尾：写回文本框和外来绘图锚点，并同步可解析的本地单元格链接。
pub fn apply(path: &Path, wb: &crate::model::Workbook) -> anyhow::Result<()> {
    if !wb
        .sheets
        .iter()
        .any(|s| s.textboxes_dirty || s.foreign_anchors_dirty || has_linked_text(s))
    {
        return Ok(());
    }
    let palette = read_theme_palette(path);
    let targets = crate::patch::sheet_targets(path)?;
    let mut additions: Vec<(String, Vec<u8>)> = Vec::new();
    // 需要回填的已有部件
    let mut patch_rels: Vec<(String, String)> = Vec::new();
    let mut patch_sheet: Vec<(String, String)> = Vec::new();
    let mut ct_parts: Vec<String> = Vec::new();
    let mut next = next_drawing_no(path)?;
    for (si, sheet) in wb.sheets.iter().enumerate() {
        let linked = has_linked_text(sheet);
        if !sheet.textboxes_dirty && !sheet.foreign_anchors_dirty && !linked {
            continue;
        }
        let Some(sheet_part) = targets.get(&sheet.name) else {
            continue;
        };
        let sheet_bytes = crate::patch::stage_read_part(path,sheet_part).ok_or_else(|| anyhow::anyhow!("缺少工作表 {sheet_part}"))?;
        let sheet_xml = crate::xlsx::patch_xml_text(&sheet_bytes,sheet_part)?;
        if !sheet.textboxes_dirty {
            let slot = drawing_slot(&sheet_xml)?;
            if slot.strict {
                continue;
            }
            let Some(rid) = slot.rid else {
                continue;
            };
            let draw_part = drawing_target(path, sheet_part, &rid, false)?;
            let Some(bytes) = crate::patch::stage_read_part(path, &draw_part) else {
                continue;
            };
            let orig = crate::xlsx::patch_xml_text(&bytes, &draw_part)?;
            let shifted = sheet.foreign_anchors_dirty.then(|| patch_foreign_anchors(&orig, &sheet.foreign_anchors));
            let body = shifted.as_deref().unwrap_or(&orig);
            let refreshed = linked.then(|| refresh_linked_text(body, wb, si, &palette)).flatten();
            if let Some(updated) = refreshed.or(shifted).filter(|s| s != orig.as_ref()) {
                patch_sheet_drawing(&mut patch_sheet, &draw_part, updated);
            }
            continue;
        }
        let (draw_part, draw_rels, rid) = ensure_drawing(path, sheet_part, &sheet_xml, &mut next)?;
        // drawing 本体
        let body = if rid.is_none() {
            let bytes = crate::patch::stage_read_part(path, &draw_part)
                .ok_or_else(|| anyhow::anyhow!("无法读取原有绘图 {draw_part}"))?;
            let existing = crate::xlsx::patch_xml_text(&bytes, &draw_part)?;
            let shifted = if sheet.foreign_anchors_dirty {
                patch_foreign_anchors(&existing, &sheet.foreign_anchors)
            } else {
                existing.into_owned()
            };
            rewrite_drawing_with_theme(&shifted, &sheet.textboxes, &palette)
        } else {
            new_drawing_xml(&sheet.textboxes)
        };
        let body = if linked { refresh_linked_text(&body, wb, si, &palette).unwrap_or(body) } else { body };
        if has_part(path, &draw_part) {
            patch_sheet_drawing(&mut patch_sheet, &draw_part, body);
        } else {
            additions.push((draw_part.clone(), body.into_bytes()));
            // 新 drawing 部件的关系表（空表也得有，Excel 才不会报缺部件）
            additions.push((
                draw_rels.clone(),
                rels::document(&[]).into_bytes(),
            ));
        }
        ct_parts.push(draw_part.clone());
        // 工作表关系 + <drawing r:id>
        if let Some(rid) = rid {
            let rels_name = rels_part(sheet_part);
            let target = crate::fixups::relative_to(&rels_name, &draw_part);
            let rels_xml = add_drawing_relationship(
                &rels::read(path, &rels_name)?.unwrap_or_else(|| rels::document(&[])), &rid, &target)?;
            if has_part(path, &rels_name) {
                patch_rels.push((rels_name, rels_xml));
            } else {
                additions.push((rels_name, rels_xml.into_bytes()));
            }
            patch_sheet.push((sheet_part.clone(), insert_drawing_tag(&sheet_xml, &rid)?));
        }
    }
    if additions.is_empty() && patch_rels.is_empty() && patch_sheet.is_empty() {
        return Ok(());
    }
    let targets: Vec<_> = patch_rels.iter().chain(&patch_sheet).map(|(name, _)| name.as_str())
        .chain(std::iter::once("[Content_Types].xml")).collect();
    crate::chart_write::rewrite_with_additions_pub(path, additions, &targets, |part, buf| {
        for (name, body) in &patch_rels {
            if part == name {
                return body.clone().into_bytes();
            }
        }
        for (name, body) in &patch_sheet {
            if part == name {
                return body.clone().into_bytes();
            }
        }
        if part == "[Content_Types].xml" {
            if let Ok(xml) = String::from_utf8(buf.clone()) {
                let mut x = xml;
                for d in &ct_parts {
                    let name = d.rsplit_once('/').map(|(_, b)| b).unwrap_or(d);
                    if !x.contains(&format!("PartName=\"/{d}\"")) && !x.contains(name) {
                        x = x.replace(
                            "</Types>",
                            &format!(
                                "<Override PartName=\"/{d}\" ContentType=\"application/vnd.openxmlformats-officedocument.drawing+xml\"/></Types>"
                            ),
                        );
                    }
                }
                return x.into_bytes();
            }
        }
        buf
    })?;
    Ok(())
}

/// 已有 drawing 部件的改写记到 patch_sheet 队列（同一个部件只写一次）
pub(crate) fn patch_sheet_drawing(queue: &mut Vec<(String, String)>, part: &str, body: String) {
    if let Some(e) = queue.iter_mut().find(|(n, _)| n == part) {
        e.1 = body;
    } else {
        queue.push((part.to_string(), body));
    }
}

pub(crate) fn add_drawing_relationship(xml: &str, rid: &str, target: &str) -> anyhow::Result<String> {
    rels::append(xml, &[rels::Rel::office(rid, "drawing", target)])
}


/// 在 worksheet 里插入 `<drawing r:id>`（schema 顺序：legacyDrawing/tableParts/extLst 之前）
struct DrawingSlot {
    position: usize,
    prefix: String,
    strict: bool,
    rid: Option<String>,
}

fn drawing_slot(xml: &str) -> anyhow::Result<DrawingSlot> {
    use anyhow::{ensure, Context};
    use quick_xml::{NsReader, events::Event, name::ResolveResult};
    let mut reader = NsReader::from_str(xml);
    let mut root = None;
    let mut insert = None;
    let mut rid = None;
    loop {
        let start = reader.buffer_position() as usize;
        let (ns,event) = reader.read_resolved_event()?;
        let ns = match ns {
            ResolveResult::Bound(n) => n.0,
            ResolveResult::Unbound => "",
            _ => anyhow::bail!("工作表使用未声明的命名空间"),
        };
        match event {
            Event::Start(tag) if root.is_none() => {
                ensure!(tag.local_name().as_ref() == "worksheet", "缺少 worksheet 根元素");
                let prefix = tag.name().as_ref().strip_suffix("worksheet").unwrap().to_owned();
                root = Some((ns.to_owned(),prefix));
            }
            e @ (Event::Start(_) | Event::Empty(_)) if root.is_some() => {
                let closed = matches!(e,Event::Empty(_));
                let (Event::Start(tag) | Event::Empty(tag)) = e else { unreachable!() };
                if ns == root.as_ref().unwrap().0 {
                    match tag.local_name().as_ref() {
                        "drawing" => {
                            ensure!(rid.is_none(), "工作表有重复的 drawing");
                            let expected = if ns == "http://purl.oclc.org/ooxml/spreadsheetml/main" {
                                "http://purl.oclc.org/ooxml/officeDocument/relationships"
                            } else { "http://schemas.openxmlformats.org/officeDocument/2006/relationships" };
                            let attr = tag.attributes().filter_map(Result::ok)
                                .find(|a| {
                                    let (ns,local) = reader.resolver().resolve_attribute(a.key);
                                    local.as_ref() == "id" && matches!(ns, ResolveResult::Bound(n) if n.0 == expected)
                                })
                                .context("绘图缺少关系标识")?;
                            rid = Some(attr.value.into_owned());
                        }
                        "legacyDrawing" | "legacyDrawingHF" | "drawingHF" | "picture" |
                        "oleObjects" | "controls" | "webPublishItems" | "tableParts" | "extLst" => {
                            insert.get_or_insert(start);
                        }
                        _ => {}
                    }
                }
                if !closed { reader.read_to_end(tag.name())?; }
            }
            Event::End(_) if root.is_some() => {
                let (uri,prefix) = root.unwrap();
                return Ok(DrawingSlot { position:insert.unwrap_or(start), prefix, rid,
                    strict:uri == "http://purl.oclc.org/ooxml/spreadsheetml/main" });
            }
            Event::Eof => anyhow::bail!("工作表 drawing 所属的 XML 不完整"),
            _ => {}
        }
    }
}

pub(crate) fn insert_drawing_tag(xml: &str, rid: &str) -> anyhow::Result<String> {
    let DrawingSlot {position, prefix, strict, rid: existing} = drawing_slot(xml)?;
    if let Some(existing) = existing {
        anyhow::ensure!(existing == rid, "工作表已有不同的绘图关系 {existing}");
        return Ok(xml.to_owned());
    }
    anyhow::ensure!(!strict, "暂不支持向 Strict 工作表挂接 Transitional 绘图部件");
    Ok(format!("{}<{prefix}drawing xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" r:id=\"{rid}\"/>{}", &xml[..position], &xml[position..]))
}

// ---------------------------------------------------------------- 载入

/// 读出某张表的文本框
pub fn load(path: &Path, sheet_part: &str) -> Vec<TextBox> {
    let Some(bytes) = crate::fixups::read_part_file(path,sheet_part) else { return Vec::new() };
    let Ok(xml) = crate::xlsx::patch_xml_text(&bytes,sheet_part) else { return Vec::new() };
    load_from_sheet(path, sheet_part, &xml)
}

fn drawing_target_from_rels_xml(
    rels_part: &str,
    xml: &str,
    rid: &str,
    strict: bool,
) -> anyhow::Result<String> {
    let doc = roxmltree::Document::parse(xml)?;
    let kind = if strict {
        "http://purl.oclc.org/ooxml/officeDocument/relationships/drawing"
    } else {
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing"
    };
    let rel = doc
        .root_element()
        .children()
        .find(|n| {
            n.tag_name().name() == "Relationship"
                && n.attribute("Type") == Some(kind)
                && n.attribute("Id") == Some(rid)
                && n.attribute("TargetMode") != Some("External")
        })
        .ok_or_else(|| anyhow::anyhow!("找不到工作表的内部绘图关系 {rid}"))?;
    let target = rel
        .attribute("Target")
        .ok_or_else(|| anyhow::anyhow!("缺少绘图关系目标"))?;
    Ok(crate::fixups::resolve_target(rels_part, target))
}

fn drawing_target(path: &Path, sheet_part: &str, rid: &str, strict: bool) -> anyhow::Result<String> {
    let part = rels_part(sheet_part);
    let bytes = crate::patch::stage_read_part(path, &part)
        .ok_or_else(|| anyhow::anyhow!("缺少工作表关系清单 {part}"))?;
    let xml = crate::xlsx::patch_xml_text(&bytes, &part)?;
    drawing_target_from_rels_xml(&part, &xml, rid, strict)
}

fn drawing_target_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    sheet_part: &str,
    rid: &str,
    strict: bool,
) -> anyhow::Result<String> {
    let part = rels_part(sheet_part);
    if zip.index_for_name(&part).is_none() {
        anyhow::bail!("缺少工作表关系清单 {part}");
    }
    let xml = crate::xlsx::read_zip_text(zip, &part)?;
    drawing_target_from_rels_xml(&part, &xml, rid, strict)
}

fn parse_loaded_drawing_with_theme(draw: &str, palette: &[[u8; 3]]) -> LoadedDrawing {
    let textboxes = parse_drawing_with_theme(draw, palette);
    let foreign_anchors = parse_foreign_anchors(draw);
    let display_shapes = parse_display_shapes_with_theme(draw, palette);
    LoadedDrawing {
        textboxes,
        display_shapes,
        foreign_anchors,
    }
}

pub(crate) fn load_from_sheet(path: &Path, sheet_part: &str, xml: &str) -> Vec<TextBox> {
    load_from_sheet_with_theme(path, sheet_part, xml, &crate::style_theme::DEFAULT_THEME_PALETTE)
        .textboxes
}

pub(crate) fn load_from_sheet_with_theme(
    path: &Path,
    sheet_part: &str,
    xml: &str,
    palette: &[[u8; 3]],
) -> LoadedDrawing {
    if !xml.contains("drawing") {
        return LoadedDrawing::default();
    }
    let Ok(DrawingSlot { rid: Some(rid), strict, .. }) = drawing_slot(xml) else {
        return LoadedDrawing::default();
    };
    let Ok(part) = drawing_target(path, sheet_part, &rid, strict) else {
        return LoadedDrawing::default();
    };
    let Some(bytes) = crate::fixups::read_part_file(path, &part) else {
        return LoadedDrawing::default();
    };
    let Ok(draw) = crate::xlsx::patch_xml_text(&bytes, &part) else {
        return LoadedDrawing::default();
    };
    parse_loaded_drawing_with_theme(&draw, palette)
}

pub(crate) fn load_from_sheet_with_theme_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    drawing_cache: Option<&crate::xlsx::DrawingXmlCache>,
    sheet_part: &str,
    xml: &str,
    palette: &[[u8; 3]],
) -> LoadedDrawing {
    if !xml.contains("drawing") {
        return LoadedDrawing::default();
    }
    let Ok(DrawingSlot { rid: Some(rid), strict, .. }) = drawing_slot(xml) else {
        return LoadedDrawing::default();
    };
    let Ok(part) = drawing_target_from_zip(zip, sheet_part, &rid, strict) else {
        return LoadedDrawing::default();
    };
    let draw: std::sync::Arc<str> = match drawing_cache {
        Some(cache) => {
            let Some(xml) = cache.get_or_read(zip, &part) else {
                return LoadedDrawing::default();
            };
            xml
        }
        None => {
            let Ok(xml) = crate::xlsx::read_zip_text(zip, &part) else {
                return LoadedDrawing::default();
            };
            xml.into()
        }
    };
    parse_loaded_drawing_with_theme(&draw, palette)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHEET: &str = "<worksheet><sheetData/><drawing r:id=\"rId1\"/></worksheet>";

    /// `depth` 层组合图形，每层各带一个矩形。
    fn nested_groups(depth: usize) -> String {
        let xfrm = r#"<a:xfrm><a:off x="0" y="0"/><a:ext cx="100" cy="100"/><a:chOff x="0" y="0"/><a:chExt cx="100" cy="100"/></a:xfrm>"#;
        let open = format!(
            r#"<xdr:grpSp><xdr:grpSpPr>{xfrm}</xdr:grpSpPr><xdr:sp><xdr:nvSpPr><xdr:cNvPr id="2" name="s"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="50" cy="50"/></a:xfrm><a:prstGeom prst="rect"/></xdr:spPr></xdr:sp>"#
        );
        format!(
            r#"<xdr:wsDr {NS}><xdr:twoCellAnchor><xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>5</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>5</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>{}{}<xdr:clientData/></xdr:twoCellAnchor></xdr:wsDr>"#,
            open.repeat(depth),
            "</xdr:grpSp>".repeat(depth)
        )
    }

    #[test]
    fn deeply_nested_groups_stop_at_limit_without_stack_overflow() {
        std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                assert_eq!(parse_display_shapes_with_theme(&nested_groups(3), &[]).len(), 3);
                assert_eq!(
                    parse_display_shapes_with_theme(&nested_groups(20_000), &[]).len(),
                    MAX_GROUP_DEPTH
                );
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn rewrite_keeps_pictures() {
        let xml = format!(
            "<?xml version=\"1.0\"?><xdr:wsDr {NS}>\
<xdr:twoCellAnchor><xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>\
<xdr:to><xdr:col>2</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>2</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>\
<xdr:sp><xdr:nvSpPr><xdr:cNvPr id=\"2\" name=\"文本框 1\"/><xdr:cNvSpPr txBox=\"1\"/></xdr:nvSpPr>\
<xdr:spPr/><xdr:txBody><a:p><a:r><a:t>旧文字</a:t></a:r></a:p></xdr:txBody></xdr:sp></xdr:twoCellAnchor>\
<xdr:oneCellAnchor><xdr:from><xdr:col>3</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>3</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>\
<xdr:ext cx=\"100\" cy=\"100\"/><xdr:pic><xdr:blipFill><a:blip r:embed=\"rId9\"/></xdr:blipFill></xdr:pic></xdr:oneCellAnchor>\
</xdr:wsDr>"
        );
        let tb = TextBox {
            text: "新文字".into(),
            ..Default::default()
        };
        let out = rewrite_drawing(&xml, std::slice::from_ref(&tb));
        assert!(out.contains("新文字"), "新文字要写进去");
        assert!(!out.contains("旧文字"), "旧形状要被替换掉");
        assert!(out.contains("r:embed=\"rId9\""), "图片锚点必须保留");
        assert_eq!(out.matches("<xdr:pic>").count(), 1);
    }

    #[test]
    fn parse_roundtrip() {
        let tb = TextBox {
            id: 7,
            name: "文本框 2".into(),
            kind: ShapeKind::TextBox,
            from: (1, 5000, 2, 6000),
            to: (4, 10000, 8, 12000),
            text: "第一行\n第二行".into(),
            size: 14.0,
            bold: true,
            italic: false,
            color: [0xFF, 0, 0],
            fill: Some([0xFF, 0xFF, 0]),
            line: None,
            align: 1,
            wrap: true,
            ..Default::default()
        };
        let xml = new_drawing_xml(std::slice::from_ref(&tb));
        let back = parse_drawing(&xml);
        assert_eq!(back.len(), 1);
        let b = &back[0];
        assert_eq!(b.from, tb.from);
        assert_eq!(b.to, tb.to);
        assert_eq!(b.text, tb.text);
        assert!((b.size - 14.0).abs() < 0.01);
        assert!(b.bold);
        assert_eq!(b.color, [0xFF, 0, 0]);
        assert_eq!(b.fill, Some([0xFF, 0xFF, 0]));
        assert_eq!(b.line, None, "无边框要能读回");
        assert_eq!(b.align, 1);
    }

    #[test]
    fn imported_shape_guides_survive_xlsx_rewrites_and_fresh_export() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("external-guides.xlsx");
        let mut wb = crate::Workbook::new_blank();
        wb.sheets[0].textboxes.push(TextBox {
            name: "外部十字箭头".into(),
            kind: ShapeKind::QuadArrow,
            ..Default::default()
        });
        wb.sheets[0].textboxes_dirty = true;
        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let part = crate::fixups::parts(&path)
            .into_iter()
            .find(|name| name.starts_with("xl/drawings/drawing") && name.ends_with(".xml"))
            .unwrap();
        let drawing = |p: &Path| {
            String::from_utf8(crate::fixups::read_part_file(p, &part).unwrap()).unwrap()
        };
        // 模拟外部软件写入的三项变形参数，最后一项是本地手柄无法编辑的公式。
        let external = drawing(&path).replace(
            r#"<a:prstGeom prst="quadArrow"><a:avLst/></a:prstGeom>"#,
            r#"<d:prstGeom xmlns:d="http://schemas.openxmlformats.org/drawingml/2006/main" prst="quadArrow">
                <d:avLst><d:gd name="adj1" fmla="val 13579"/>
                <d:gd name="adj2" fmla="val 22000"/>
                <d:gd name="adj3" fmla="*/ adj1 2 3"/></d:avLst></d:prstGeom>"#,
        );
        assert!(external.contains("adj3"));
        crate::fixups::write_parts(&path, &[(part.clone(), external.into_bytes())]).unwrap();
        let verify = |p: &Path| {
            let xml = drawing(p);
            roxmltree::Document::parse(&xml).unwrap();
            assert!(xml.contains(concat!(
                r#"<a:avLst><a:gd name="adj1" fmla="val 13579"/>"#,
                r#"<a:gd name="adj2" fmla="val 22000"/>"#,
                r#"<a:gd name="adj3" fmla="*/ adj1 2 3"/></a:avLst>"#,
            )), "{xml}");
            let back = crate::xlsx::load(p).unwrap();
            let shape = &back.sheets[0].textboxes[0];
            assert_eq!(shape.kind, ShapeKind::QuadArrow);
            assert_eq!((shape.adj1, shape.adj2), (Some(0.13579), Some(0.22)));
            assert!(shape.shadow && shape.flip_h);
            assert_eq!(shape.rot_deg, 90.0);
        };
        let mut loaded = crate::xlsx::load(&path).unwrap();
        let shape = &mut loaded.sheets[0].textboxes[0];
        assert_eq!(shape.kind, ShapeKind::QuadArrow);
        assert!(!shape.capabilities().supports_adj1);
        assert_eq!((shape.adj1, shape.adj2), (Some(0.13579), Some(0.22)));
        shape.shadow = true;
        shape.flip_h = true;
        shape.rot_deg = 90.0;
        loaded.sheets[0].textboxes_dirty = true;
        crate::xlsx::save_atomic(&path, &loaded).unwrap();
        verify(&path);

        // 新工作簿无原始 drawing 可供回补，仍应从形状本身恢复所有参数。
        let fresh_path = dir.path().join("fresh-guides.xlsx");
        let mut fresh = crate::Workbook::new_blank();
        fresh.sheets[0].textboxes = loaded.sheets[0].textboxes.clone();
        fresh.sheets[0].textboxes_dirty = true;
        crate::xlsx::save_atomic(&fresh_path, &fresh).unwrap();
        verify(&fresh_path);
    }

    #[test]
    fn shape_geometry_edits_replace_imported_guides_without_reviving_stale_values() {
        // 原始回归场景：大括号没有 CELLAN 手柄，外部工作簿却提供两个几何参数。
        let brace = TextBox { kind: ShapeKind::LeftBrace, ..Default::default() };
        let brace_guides = concat!(
            r#"<a:avLst><a:gd name="adj1" fmla="val 12500"/>"#,
            r#"<a:gd name="adj2" fmla="val 35000"/></a:avLst>"#,
        );
        let original = new_drawing_xml(&[brace]).replace("<a:avLst/>", brace_guides);
        let mut imported_brace = parse_drawing(&original).remove(0);
        assert_eq!(imported_brace.kind, ShapeKind::LeftBrace);
        assert_eq!((imported_brace.adj1, imported_brace.adj2), (Some(0.125), Some(0.35)));
        imported_brace.shadow = true;
        let shadowed = rewrite_drawing(&original, &[imported_brace]);
        assert!(shadowed.contains(brace_guides));
        let back = parse_drawing(&shadowed).remove(0);
        assert!(back.shadow);
        assert_eq!(back.kind, ShapeKind::LeftBrace);
        assert_eq!((back.adj1, back.adj2), (Some(0.125), Some(0.35)));

        let star = TextBox { kind: ShapeKind::Star8, ..Default::default() };
        let star_xml = new_drawing_xml(&[star]).replace("prst=\"star8\"", "prst=\"star12\"");
        for external in [
            star_xml.clone(),
            star_xml.replace("<a:avLst/>", ""),
            star_xml.replace("xmlns:a=", "xmlns:d=").replace("a:", "d:"),
        ] {
            let mut imported_star = parse_drawing(&external).remove(0);
            assert_eq!(imported_star.kind, ShapeKind::Star8);
            assert_eq!(rewrite_drawing(&external, &[imported_star.clone()]), external);
            imported_star.flip_v = true;
            let flipped = rewrite_drawing(&external, &[imported_star.clone()]);
            roxmltree::Document::parse(&flipped).unwrap();
            assert!(flipped.contains(r#"<a:prstGeom prst="star12"><a:avLst/></a:prstGeom>"#));
            assert!(parse_drawing(&flipped)[0].flip_v);
            assert!(new_drawing_xml(&[imported_star]).contains(r#"prst="star12""#));
        }
        let default_box = parse_drawing(&new_drawing_xml(&[TextBox::default()])).remove(0);
        assert_eq!(default_box.kind, ShapeKind::TextBox);
        assert!(default_box.imported_guides.is_none());

        let shape = TextBox { kind: ShapeKind::RoundedRect, ..Default::default() };
        let guides = concat!(
            r#"<a:avLst><a:gd name="adj1" fmla="val 25000"/>"#,
            r#"<a:gd name="adj3" fmla="*/ adj1 2 3"/></a:avLst>"#,
        );
        let xml = new_drawing_xml(&[shape]).replace("<a:avLst/>", guides);
        let mut imported = parse_drawing(&xml).remove(0);
        assert_eq!(imported.adj1, Some(0.25));
        assert_eq!(rewrite_drawing(&xml, &[imported.clone()]), xml);
        imported.shadow = true;
        assert!(rewrite_drawing(&xml, &[imported.clone()]).contains(guides));
        // 变更仅一个 OOXML 计量单位，不能被旧的浮点宽容比较吞掉。
        imported.shadow = false;
        imported.adj1 = Some(0.25001);
        let adjusted = rewrite_drawing(&xml, &[imported.clone()]);
        assert!(adjusted.contains(r#"<a:gd name="adj" fmla="val 25001"/>"#));
        assert!(!adjusted.contains("adj3"));
        assert_eq!(parse_drawing(&adjusted)[0].adj1, Some(0.25001));

        imported.adj1 = Some(0.25);
        imported.kind = ShapeKind::Diamond;
        let changed_kind = rewrite_drawing(&xml, &[imported]);
        assert!(changed_kind.contains(r#"<a:prstGeom prst="diamond"><a:avLst/></a:prstGeom>"#));
        assert_eq!(parse_drawing(&changed_kind)[0].adj1, None);
        let new_shape = TextBox {
            kind: ShapeKind::LeftBrace,
            adj1: Some(0.25),
            ..Default::default()
        };
        assert!(new_drawing_xml(&[new_shape]).contains("<a:avLst/>"));
    }

    #[test]
    fn wps_all_52_shapes_and_rich_properties_roundtrip_ooxml() {
        for (idx, &kind) in ShapeKind::ALL.iter().enumerate() {
            let (head_arrow, tail_arrow) = kind.default_arrows();
            let (adj1, adj2) = kind.default_adjs();
            let tb = TextBox {
                edit_as: Default::default(),
                id: (idx + 10) as u32,
                name: format!("{} {}", kind.label(), idx + 1),
                kind,
                from: (1, 9525, 2, 19050),
                to: (4, 28575, 6, 38100),
                text: format!("形状{idx}"),
                size: 13.0,
                bold: idx % 2 == 0,
                italic: idx % 3 == 0,
                underline: idx % 4 == 0,
                color: [0x1A, 0x2B, 0x3C],
                fill: if kind.is_open_stroke() {
                    None
                } else {
                    Some([0x44, 0x72, 0xC4])
                },
                fill_alpha: if kind.is_open_stroke() { 255 } else { 204 },
                line: Some([0x2F, 0x55, 0x97]),
                line_width_pt: 2.25,
                line_dash: ShapeLineDash::ALL[idx % ShapeLineDash::ALL.len()],
                head_arrow,
                tail_arrow,
                rot_deg: ((idx * 15) % 360) as f32,
                flip_h: idx % 2 == 1,
                flip_v: idx % 3 == 1,
                adj1,
                adj2,
                imported_guides: None,
                align: (idx % 3) as u8,
                v_align: ((idx + 1) % 3) as u8,
                wrap: true,
                shadow: idx % 2 == 0,
                lock_aspect: false,
                textlink: String::new(),
                macro_name: String::new(),
            };
            let xml = new_drawing_xml(std::slice::from_ref(&tb));
            let back = parse_drawing(&xml);
            assert_eq!(back.len(), 1, "kind={kind:?}");
            let b = &back[0];
            assert_eq!(b.kind, tb.kind, "roundtrip kind mismatch for {kind:?}");
            assert_eq!(b.from, tb.from);
            assert_eq!(b.to, tb.to);
            assert_eq!(b.text, tb.text);
            assert_eq!(b.underline, tb.underline);
            assert_eq!(b.fill, tb.fill);
            assert!((b.fill_alpha as i16 - tb.fill_alpha as i16).abs() <= 1);
            assert_eq!(b.line, tb.line);
            assert!((b.line_width_pt - tb.line_width_pt).abs() < 0.05);
            assert_eq!(b.line_dash, tb.line_dash);
            assert_eq!(b.head_arrow, tb.head_arrow);
            assert_eq!(b.tail_arrow, tb.tail_arrow);
            assert!(
                (b.rot_deg.rem_euclid(360.0) - tb.rot_deg.rem_euclid(360.0)).abs() < 0.1,
                "rot mismatch for {kind:?}: {} vs {}",
                b.rot_deg,
                tb.rot_deg
            );
            assert_eq!(b.flip_h, tb.flip_h);
            assert_eq!(b.flip_v, tb.flip_v);
            assert_eq!(b.v_align, tb.v_align);
            assert_eq!(b.shadow, tb.shadow);
            if let (Some(a), Some(ba)) = (tb.adj1, b.adj1) {
                assert!((a - ba).abs() < 0.001, "adj1 mismatch for {kind:?}");
            }
            if let (Some(a), Some(ba)) = (tb.adj2, b.adj2) {
                assert!((a - ba).abs() < 0.001, "adj2 mismatch for {kind:?}");
            }
            assert!(
                block_matches_with_theme(&xml, &tb, &crate::style_theme::DEFAULT_THEME_PALETTE),
                "roundtripped block must match itself for {kind:?}"
            );
        }
    }

    #[test]
    fn attaching_a_drawing_requires_a_complete_sheet_and_the_expected_relationship() {
        assert!(insert_drawing_tag("<worksheet><sheetData>", "rId1").is_err());
        let xml = r#"<worksheet xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheetData/><drawing r:id="rId2"/></worksheet>"#;
        assert!(insert_drawing_tag(xml,"rId1").is_err());
        assert_eq!(insert_drawing_tag(xml,"rId2").unwrap(),xml);
    }

    #[test]
    fn append_to_self_closing_prefixed_drawing_relationships_preserves_the_namespace() {
        let xml = r#"<p:Relationships xmlns:p="http://schemas.openxmlformats.org/package/2006/relationships"/>"#;
        let output = add_drawing_relationship(xml,"rId1","../drawings/drawing1.xml").unwrap();
        let doc = roxmltree::Document::parse(&output).unwrap();
        let child = doc.root_element().first_element_child().unwrap();
        assert_eq!(child.tag_name().namespace(),doc.root_element().tag_name().namespace());
        assert_eq!(child.attribute("Target"),Some("../drawings/drawing1.xml"));
        assert!(add_drawing_relationship(&output,"rId1","other.xml").is_err());
    }

    #[test]
    fn prefixed_worksheet_and_relationship_preserve_the_textbox_through_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefix.xlsx");
        let mut wb = crate::Workbook::new_blank();
        wb.sheets[0].textboxes.push(TextBox { text:"before".into(),..Default::default() });
        wb.sheets[0].textboxes_dirty = true;
        crate::xlsx::save_atomic(&path,&wb).unwrap();
        let name = "xl/worksheets/sheet1.xml";
        let bytes = crate::fixups::read_part_file(&path,name).unwrap();
        let xml = String::from_utf8(bytes).unwrap()
            .replace("<worksheet ",r#"<s:worksheet xmlns:s="http://schemas.openxmlformats.org/spreadsheetml/2006/main" "#)
            .replace("</worksheet>","</s:worksheet>").replace("<drawing ","<s:drawing ")
            .replace("xmlns:r=","xmlns:rel=").replace("r:id=","rel:id=");
        assert!(xml.contains("<s:drawing ") && xml.contains("rel:id="));
        crate::fixups::write_parts(&path,&[(name.into(),xml.into_bytes())]).unwrap();
        let mut loaded = crate::xlsx::load(&path).unwrap();
        assert_eq!(loaded.sheets[0].textboxes[0].text,"before");
        loaded.sheets[0].textboxes[0].text = "after".into();
        loaded.sheets[0].textboxes_dirty = true;
        crate::xlsx::save_atomic(&path,&loaded).unwrap();
        let back = crate::xlsx::load(&path).unwrap();
        assert_eq!(back.sheets[0].textboxes.len(),1);
        assert_eq!(back.sheets[0].textboxes[0].text,"after");
    }

    #[test]
    fn strict_sheet_requires_the_strict_relationship_namespace() {
        let xml = r#"<s:worksheet xmlns:s="http://purl.oclc.org/ooxml/spreadsheetml/main" xmlns:k="http://purl.oclc.org/ooxml/officeDocument/relationships"><s:sheetData/><s:drawing k:id="a"/></s:worksheet>"#;
        assert_eq!(drawing_slot(xml).unwrap().rid.as_deref(),Some("a"));
        assert!(drawing_slot(&xml.replace("http://purl.oclc.org/ooxml/officeDocument/relationships",
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships")).is_err());
        assert!(insert_drawing_tag(&xml.replace(r#"<s:drawing k:id="a"/>"#,""),"a").is_err());
    }

    #[test]
    fn insert_drawing_respects_schema_order() {
        let xml = "<worksheet><sheetData/><tableParts count=\"0\"/><extLst></extLst></worksheet>";
        let out = insert_drawing_tag(xml, "rId5").unwrap();
        let d = out.find("<drawing").unwrap();
        assert!(d < out.find("<tableParts").unwrap(), "drawing 要在 tableParts 前");
        assert!(d < out.find("<extLst").unwrap());
        // 已经有时不重复插
        let again = insert_drawing_tag(&out, "rId5").unwrap();
        assert_eq!(again.matches("<drawing ").count(), 1);
        let _ = SHEET;
    }

    #[test]
    fn rect_px_roundtrip() {
        let mut cols = Axis::new(72.0);
        let mut rows = Axis::new(19.0);
        cols.set(2, 120.0);
        rows.set(3, 40.0);
        let mut tb = TextBox::default();
        tb.set_rect_px(&cols, &rows, 200.0, 60.0, 180.0, 90.0);
        let (x, y, w, h) = tb.rect_px(&cols, &rows);
        assert!((x - 200.0).abs() < 1.5, "x={x}");
        assert!((y - 60.0).abs() < 1.5, "y={y}");
        assert!((w - 180.0).abs() < 2.0, "w={w}");
        assert!((h - 90.0).abs() < 2.0, "h={h}");
    }

    #[test]
    fn shape_capabilities_cover_all_52_shapes_and_match_geometry_and_ooxml() {
        use std::collections::HashSet;

        assert_eq!(ShapeKind::ALL.len(), 52);
        let unique: HashSet<ShapeKind> = ShapeKind::ALL.iter().copied().collect();
        assert_eq!(unique.len(), 52, "ShapeKind::ALL must contain 52 distinct variants");

        let mut fill_count = 0usize;
        let mut arrow_count = 0usize;
        let mut text_count = 0usize;
        let mut rot_count = 0usize;
        let mut adj1_count = 0usize;
        let mut adj2_count = 0usize;
        let mut handles_0 = 0usize;
        let mut handles_1 = 0usize;
        let mut handles_2 = 0usize;

        for &kind in &ShapeKind::ALL {
            let caps = kind.capabilities();
            let tb = TextBox {
                kind,
                ..Default::default()
            };
            assert_eq!(tb.capabilities(), caps, "TextBox::capabilities mismatch for {kind:?}");

            // 1) 与开放轮廓 / 线条定义严格一致
            assert_eq!(
                caps.supports_fill,
                !kind.is_open_stroke(),
                "supports_fill mismatch for {kind:?}"
            );
            assert_eq!(
                caps.supports_no_outline,
                !kind.is_open_stroke(),
                "supports_no_outline mismatch for {kind:?}"
            );
            assert_eq!(
                caps.supports_arrows,
                kind.is_line_like(),
                "supports_arrows mismatch for {kind:?}"
            );
            assert_eq!(
                caps.uses_line_endpoints,
                kind.is_line_like(),
                "uses_line_endpoints mismatch for {kind:?}"
            );
            assert_eq!(
                caps.supports_text,
                !kind.is_line_like(),
                "supports_text mismatch for {kind:?}"
            );
            assert_eq!(
                caps.supports_rotation,
                !kind.is_line_like(),
                "supports_rotation mismatch for {kind:?}"
            );
            if kind.default_arrows() != (ShapeArrowEnd::None, ShapeArrowEnd::None) {
                assert!(
                    caps.supports_arrows,
                    "shape with default arrows must declare supports_arrows: {kind:?}"
                );
            }

            // 2) 与 default_adjs / 合法取值区间 / 黄点手柄数量严格一致
            let (def1, def2) = kind.default_adjs();
            assert_eq!(caps.supports_adj1, def1.is_some(), "supports_adj1 mismatch for {kind:?}");
            assert_eq!(caps.supports_adj2, def2.is_some(), "supports_adj2 mismatch for {kind:?}");
            if caps.supports_adj2 {
                assert!(caps.supports_adj1, "supports_adj2 implies supports_adj1 for {kind:?}");
            }
            assert_eq!(caps.adj1_range.is_some(), caps.supports_adj1, "adj1_range mismatch for {kind:?}");
            assert_eq!(caps.adj2_range.is_some(), caps.supports_adj2, "adj2_range mismatch for {kind:?}");
            if let (Some(d1), Some((lo, hi))) = (def1, caps.adj1_range) {
                assert!(lo < hi, "adj1_range invalid for {kind:?}: ({lo}, {hi})");
                assert!(
                    (lo..=hi).contains(&d1),
                    "default adj1={d1} out of adj1_range=({lo}, {hi}) for {kind:?}"
                );
            }
            if let (Some(d2), Some((lo, hi))) = (def2, caps.adj2_range) {
                assert!(lo < hi, "adj2_range invalid for {kind:?}: ({lo}, {hi})");
                assert!(
                    (lo..=hi).contains(&d2),
                    "default adj2={d2} out of adj2_range=({lo}, {hi}) for {kind:?}"
                );
            }
            let expected_handles = if !caps.supports_adj1 {
                0
            } else if caps.supports_adj2 && kind.category() != ShapeCategory::Callouts {
                2
            } else {
                1
            };
            assert_eq!(
                caps.adj_handle_count, expected_handles,
                "adj_handle_count mismatch for {kind:?}"
            );

            // 3) 与 OOXML `<a:avLst>` 序列化与回读严格一致
            if !caps.supports_adj1 {
                assert_eq!(
                    av_lst_xml(kind, Some(0.25), Some(0.35)),
                    "<a:avLst/>",
                    "non-adjustable shape {kind:?} must not emit spurious avLst guides"
                );
            } else if !caps.supports_adj2 {
                let xml = av_lst_xml(kind, def1, Some(0.99));
                let expected_name = format!("name=\"{}\"", ooxml_adj1_name(kind));
                assert!(
                    xml.contains(&expected_name),
                    "1-adj shape {kind:?} must emit {expected_name}: {xml}"
                );
                assert!(!xml.contains("name=\"adj2\""), "1-adj shape {kind:?} must not emit adj2: {xml}");
                let (p1, p2, _) = parse_av_lst(&find_block(&xml, "a:avLst").unwrap());
                let decoded_p1 = if is_star_kind(kind) { p1.unwrap() * 2.0 } else { p1.unwrap() };
                assert!((decoded_p1 - def1.unwrap()).abs() < 0.001, "adj1 parse mismatch for {kind:?}");
                assert!(p2.is_none(), "1-adj shape {kind:?} parsed unexpected adj2");
            } else {
                let xml = av_lst_xml(kind, def1, def2);
                assert!(xml.contains("name=\"adj1\""), "2-adj shape {kind:?} must emit adj1: {xml}");
                assert!(xml.contains("name=\"adj2\""), "2-adj shape {kind:?} must emit adj2: {xml}");
                let (p1, p2, _) = parse_av_lst(&find_block(&xml, "a:avLst").unwrap());
                assert!((p1.unwrap() - def1.unwrap()).abs() < 0.001, "adj1 parse mismatch for {kind:?}");
                assert!((p2.unwrap() - def2.unwrap()).abs() < 0.001, "adj2 parse mismatch for {kind:?}");
            }

            // 4) 能力区间边界值的 OOXML 完整往返（确保区间端点可无损序列化与反序列化）
            if let Some((lo1, hi1)) = caps.adj1_range {
                for &edge1 in &[lo1, hi1] {
                    let edge2 = caps.adj2_range.map(|(lo2, _)| lo2);
                    let mut sample = TextBox {
                        kind,
                        adj1: Some(edge1),
                        adj2: edge2,
                        ..Default::default()
                    };
                    let (ha, ta) = kind.default_arrows();
                    sample.head_arrow = ha;
                    sample.tail_arrow = ta;
                    let xml = new_drawing_xml(std::slice::from_ref(&sample));
                    let back = parse_drawing(&xml);
                    assert_eq!(back.len(), 1);
                    assert_eq!(back[0].kind, kind);
                    assert!(
                        (back[0].adj1.unwrap() - edge1).abs() < 0.001,
                        "boundary adj1={edge1} roundtrip mismatch for {kind:?}: {:?}",
                        back[0].adj1
                    );
                    if let Some(e2) = edge2 {
                        assert!(
                            (back[0].adj2.unwrap() - e2).abs() < 0.001,
                            "boundary adj2={e2} roundtrip mismatch for {kind:?}: {:?}",
                            back[0].adj2
                        );
                    }
                }
            }

            if caps.supports_fill { fill_count += 1; }
            if caps.supports_arrows { arrow_count += 1; }
            if caps.supports_text { text_count += 1; }
            if caps.supports_rotation { rot_count += 1; }
            if caps.supports_adj1 { adj1_count += 1; }
            if caps.supports_adj2 { adj2_count += 1; }
            match caps.adj_handle_count {
                0 => handles_0 += 1,
                1 => handles_1 += 1,
                2 => handles_2 += 1,
                other => panic!("unexpected adj_handle_count={other} for {kind:?}"),
            }
        }

        // 5) 52 种形状分类统计精确锁定
        assert_eq!(fill_count, 44, "expected 44 fillable closed shapes (52 - 6 lines - 2 braces)");
        assert_eq!(arrow_count, 6, "expected 6 arrow-capable line/connector shapes");
        assert_eq!(text_count, 46, "expected 46 text-capable shapes (52 - 6 lines)");
        assert_eq!(rot_count, 46, "expected 46 rotation-capable shapes (52 - 6 lines)");
        assert_eq!(adj1_count, 30, "expected 30 shapes with adj1 (flowChartInputOutput has no OOXML adj)");
        assert_eq!(adj2_count, 10, "expected 10 shapes with adj2 (6 block arrows + 4 callouts)");
        assert_eq!((handles_0, handles_1, handles_2), (22, 24, 6));
    }

    #[test]
    fn h3_textbox_esc_strips_xml_illegal_control_chars() {
        let tb = TextBox {
            name: "框\x00\x0B\x0C\u{FFFE}1".into(),
            text: "第一行\x0B\x0C\x1F\u{FFFF}内容".into(),
            from: (0, 0, 0, 0),
            to: (2, 0, 2, 0),
            ..Default::default()
        };
        let xml = new_drawing_xml(&[tb]);
        roxmltree::Document::parse(&xml).expect("textbox drawing XML must be valid XML 1.0");
        assert!(!xml.contains('\x00') && !xml.contains('\x0B') && !xml.contains('\x0C'));
        assert!(!xml.contains('\u{FFFE}') && !xml.contains('\u{FFFF}'));
        let parsed = parse_drawing(&xml);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "框1");
        assert_eq!(parsed[0].text, "第一行内容");
    }

    #[test]
    fn m5_rewrite_drawing_handles_custom_prefix_and_self_closing_wsdr() {
        let tb = TextBox {
            name: "新文本框".into(),
            text: "新增内容".into(),
            from: (1, 0, 1, 0),
            to: (3, 0, 4, 0),
            ..Default::default()
        };
        // 1) Custom namespace prefix `<d:wsDr>` with existing `<d:twoCellAnchor>` (id="2")
        let prefixed = concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
            r#"<d:wsDr xmlns:d="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" "#,
            r#"xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" "#,
            r#"xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
            r#"<d:twoCellAnchor><d:graphicFrame><d:nvGraphicFramePr><d:cNvPr id="2" name="Chart 1"/></d:nvGraphicFramePr></d:graphicFrame><d:clientData/></d:twoCellAnchor>"#,
            r#"</d:wsDr>"#
        );
        let merged = rewrite_drawing(prefixed, std::slice::from_ref(&tb));
        let doc = roxmltree::Document::parse(&merged).expect("custom-prefixed wsDr must parse");
        assert_eq!(doc.root_element().tag_name().name(), "wsDr");
        assert!(merged.contains(r#"name="Chart 1""#), "existing chart lost: {merged}");
        let parsed = parse_drawing(&merged);
        assert_eq!(parsed.len(), 1, "new textbox dropped: {merged}");
        assert_eq!(parsed[0].text, "新增内容");
        assert_ne!(parsed[0].id, 2, "new textbox id must not collide with preserved <d:cNvPr id=2>");

        // 2) Self-closing `<xdr:wsDr .../>` and `<d:wsDr .../>`
        for self_closing in [
            r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"/>"#,
            r#"<d:wsDr xmlns:d="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"/>"#,
        ] {
            let expanded = rewrite_drawing(self_closing, std::slice::from_ref(&tb));
            roxmltree::Document::parse(&expanded).expect("expanded self-closing wsDr must parse");
            let parsed = parse_drawing(&expanded);
            assert_eq!(parsed.len(), 1, "textbox missing after expanding {self_closing}: {expanded}");
            assert_eq!(parsed[0].text, "新增内容");
        }
    }
}

#[cfg(test)]
mod m5p2c_q;

#[cfg(test)]
mod m5p2d_shape;
