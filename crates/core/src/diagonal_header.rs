//! 斜线表头核心模型、布局规划与 OOXML 原生序列化辅助（单斜线原生边框 / 双斜线矢量锚定线）。
//!
//! - **单斜线（两项：右上标题 + 左下标题）**：使用原生 OOXML 单元格下对角线边框
//!   （`CellStyle::diagonal = Some(DiagBorder { down: true, .. })`）配合自动换行与宽度自适应缩进文本，
//!   在 CELLAN 网格、打印预览、PDF、PNG 以及 Excel / WPS 中均 100% 原生显示。
//! - **双斜线（三项：右上标题 + 中间标题 + 左下标题）**：在目标单元格（或合并单元格矩形）内部
//!   严格锚定两条 `ShapeKind::Line` 矢量线（左上 `(0, 0)` 分别至右边中点 `(1.0, 0.52)` 与底边中点
//!   `(0.52, 1.0)`），以 `CELLAN_DiagHeader_` 前缀标记以便重复编辑或清除时精准替换而不影响用户其它图形。

use crate::layout::Axis;
use crate::model::{Cell, DateSystem, Sheet, Value, Workbook};
use crate::style::{CellStyle, StyleTable};
use crate::style_ext::DiagBorder;
use crate::textbox::{
    ShapeArrowEnd, ShapeKind, ShapeLineDash, TextBox, next_stable_textbox_id, px_to_emu,
};

/// 双斜线表头矢量线的专用名称前缀，用于安全识别、更新与清除，避免误伤用户自绘图形。
pub const DIAG_HEADER_SHAPE_PREFIX: &str = "CELLAN_DiagHeader_";

/// 单斜线表头开启自动调整尺寸时的建议最小宽高（96 DPI 逻辑像素）。
pub const MIN_SINGLE_WIDTH_PX: f32 = 112.0;
pub const MIN_SINGLE_HEIGHT_PX: f32 = 44.0;

/// 双斜线表头开启自动调整尺寸时的建议最小宽高（96 DPI 逻辑像素）。
pub const MIN_DOUBLE_WIDTH_PX: f32 = 148.0;
pub const MIN_DOUBLE_HEIGHT_PX: f32 = 64.0;

/// 双斜线两条斜线的归一化终点比例（右边缘 52% 高度、底边缘 52% 宽度）。
pub const DOUBLE_RIGHT_EDGE_Y_FRAC: f32 = 0.52;
pub const DOUBLE_BOTTOM_EDGE_X_FRAC: f32 = 0.52;

/// 自动调整列宽的合理上限（像素），避免超长标题把首列撑得过宽。
const MAX_AUTO_WIDTH_PX: f32 = 280.0;
/// 标题单个字段的最大字符数保护上限。
pub const MAX_TITLE_CHARS: usize = 64;

/// 斜线表头类型。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DiagonalKind {
    /// 单斜线（2 项：右上标题 + 左下标题）
    #[default]
    Single,
    /// 双斜线（3 项：右上标题 + 中间标题 + 左下标题）
    Double,
}

/// 斜线表头线条粗细。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DiagonalLineWeight {
    /// 细实线（OOXML `thin` / 0.75 pt）
    #[default]
    Thin,
    /// 中等实线（OOXML `medium` / 1.5 pt）
    Medium,
}

impl DiagonalLineWeight {
    pub fn ooxml_border_style(self) -> &'static str {
        match self {
            Self::Thin => "thin",
            Self::Medium => "medium",
        }
    }

    pub fn from_ooxml_border_style(style: &str) -> Self {
        match style.trim() {
            "medium" | "thick" | "mediumDashed" | "mediumDashDot" | "mediumDashDotDot" => {
                Self::Medium
            }
            _ => Self::Thin,
        }
    }

    pub fn line_width_pt(self) -> f32 {
        match self {
            Self::Thin => 0.85,
            Self::Medium => 1.5,
        }
    }

    pub fn from_line_width_pt(pt: f32) -> Self {
        if pt >= 1.25 {
            Self::Medium
        } else {
            Self::Thin
        }
    }

    pub fn preview_stroke_px(self) -> f32 {
        match self {
            Self::Thin => 1.0,
            Self::Medium => 1.8,
        }
    }
}

/// 用户在斜线表头向导中配置的参数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagonalHeaderSpec {
    pub kind: DiagonalKind,
    /// 右上角标题（单斜线/双斜线共用）
    pub top_right: String,
    /// 中间对角区域标题（仅双斜线模式使用）
    pub middle: String,
    /// 左下角标题（单斜线/双斜线共用）
    pub bottom_left: String,
    /// 斜线 RGB 颜色（默认黑色 `[0, 0, 0]`，在深色主题画布下由渲染器自动适配可读色）
    pub line_color: [u8; 3],
    pub line_weight: DiagonalLineWeight,
    /// 目标单元格过窄或过矮时自动扩充到舒适可读尺寸
    pub auto_resize: bool,
}

impl Default for DiagonalHeaderSpec {
    fn default() -> Self {
        Self {
            kind: DiagonalKind::Single,
            top_right: String::new(),
            middle: String::new(),
            bottom_left: String::new(),
            line_color: [0, 0, 0],
            line_weight: DiagonalLineWeight::Thin,
            auto_resize: true,
        }
    }
}

impl DiagonalHeaderSpec {
    pub fn min_size_px(&self) -> (f32, f32) {
        match self.kind {
            DiagonalKind::Single => (MIN_SINGLE_WIDTH_PX, MIN_SINGLE_HEIGHT_PX),
            DiagonalKind::Double => (MIN_DOUBLE_WIDTH_PX, MIN_DOUBLE_HEIGHT_PX),
        }
    }
}

/// 已规划好的斜线表头原子写入方案，供宿主一次事务提交（1 步撤销/重做、受保护与协作校验）。
#[derive(Clone, Debug, PartialEq)]
pub struct DiagonalHeaderPlan {
    /// 目标单元格或合并区域 `(r1, c1, r2, c2)`（0 基闭区间）。
    pub rect: (u32, u32, u32, u32),
    /// 左上角锚点格 `(r1, c1)`。
    pub anchor: (u32, u32),
    /// `true` 表示清除已有斜线表头；`false` 表示设置/更新斜线表头。
    pub is_clear: bool,
    /// 写入到锚点格 `(r1, c1)` 的新纯文本（`None` 表示保留原单元格内容不动）。
    pub cell_text: Option<String>,
    /// 应用于锚点格 `(r1, c1)` 的新样式（含斜线边框、换行与左对齐设置）。
    pub anchor_style: CellStyle,
    /// 需要自动扩充列宽时的 `(列下标, 新列宽像素)`。
    pub col_width: Option<(u32, f32)>,
    /// 需要自动扩充行高时的 `(行下标, 新行高像素)`。
    pub row_height: Option<(u32, f32)>,
    /// 更新后的完整 `sheet.textboxes` 列表（若本操作不增删矢量线则为 `None`）。
    pub next_textboxes: Option<Vec<TextBox>>,
    /// 应用后的目标格（或合并区）有效宽高（像素），供 UI 预览与排版一致显示。
    pub effective_size_px: (f32, f32),
}

/// 解析目标格所属的完整矩形（普通格返回 `(r, c, r, c)`，合并格返回合并区间 `(r1, c1, r2, c2)`）。
pub fn resolve_target_rect(sheet: &Sheet, row: u32, col: u32) -> (u32, u32, u32, u32) {
    sheet.merge_at(row, col).unwrap_or((row, col, row, col))
}

fn axis_span_px(axis: &Axis, hidden: &impl Fn(u32) -> bool, lo: u32, hi: u32) -> f32 {
    let mut sum = 0.0_f32;
    for idx in lo..=hi {
        if !hidden(idx) {
            sum += axis.size(idx).max(0.0);
        }
    }
    sum
}

/// 计算目标矩形 `(r1, c1, r2, c2)` 当前的可见像素宽高 `(width_px, height_px)`。
pub fn rect_size_px(sheet: &Sheet, rect: (u32, u32, u32, u32)) -> (f32, f32) {
    let (r1, c1, r2, c2) = rect;
    let w = axis_span_px(&sheet.cols, &|c| sheet.hidden_cols.contains(&c), c1, c2);
    let h = axis_span_px(
        &sheet.rows,
        &|r| sheet.hidden_rows.contains(&r) || sheet.hidden_rows_user.contains(&r),
        r1,
        r2,
    );
    (w.max(1.0), h.max(1.0))
}

pub fn title_fits(raw: &str) -> bool {
    cleaned_title(raw).trim().chars().take(MAX_TITLE_CHARS + 1).count() <= MAX_TITLE_CHARS
}

fn cleaned_title(raw: &str) -> String {
    raw.chars()
        .filter(|&c| !c.is_control())
        .collect::<String>()
}

fn sanitize_title(raw: &str) -> String {
    cleaned_title(raw).trim().chars().take(MAX_TITLE_CHARS).collect()
}

/// 估算一段标题文本在指定像素字号下的显示宽度（中英文混合准确估算）。
pub fn estimate_text_width_px(text: &str, font_px: f32) -> f32 {
    let fs = font_px.max(8.0);
    let mut total = 0.0_f32;
    for ch in text.chars() {
        total += if ch == ' ' {
            fs * 0.28
        } else if ch.is_ascii() {
            fs * 0.56
        } else {
            fs * 1.0
        };
    }
    total
}

fn font_px_for_style(style: &CellStyle) -> f32 {
    let pt = if style.size > 0.0 && style.size.is_finite() {
        style.size
    } else {
        11.0
    };
    (pt * (4.0 / 3.0)).clamp(9.0, 48.0)
}

/// 根据目标单元格宽高与字号生成精准缩进的 2 行（单斜线）或 3 行（双斜线）文本。
pub fn format_diagonal_text(
    spec: &DiagonalHeaderSpec,
    cell_w_px: f32,
    cell_h_px: f32,
    font_size_pt: f32,
) -> String {
    let tr = sanitize_title(&spec.top_right);
    let mid = sanitize_title(&spec.middle);
    let bl = sanitize_title(&spec.bottom_left);

    let fs_px = (if font_size_pt > 0.0 && font_size_pt.is_finite() {
        font_size_pt
    } else {
        11.0
    } * (4.0 / 3.0))
        .clamp(9.0, 48.0);
    let space_w = (fs_px * 0.28).max(2.5);
    let inner_w = (cell_w_px - 10.0).max(24.0);

    let pad_to_right = |text: &str, target_right_frac: f32| -> String {
        if text.is_empty() {
            return String::new();
        }
        let tw = estimate_text_width_px(text, fs_px);
        let max_pad_px = (inner_w * target_right_frac - tw).max(0.0);
        let spaces = (max_pad_px / space_w).floor().clamp(0.0, 60.0) as usize;
        format!("{}{text}", " ".repeat(spaces))
    };

    match spec.kind {
        DiagonalKind::Single => {
            if tr.is_empty() && bl.is_empty() {
                return String::new();
            }
            let line1 = pad_to_right(&tr, 0.95);
            let line2 = bl;
            // 单元格足够高时中间补一空行，把右上与左下文字推离中线，视觉更疏朗。
            let line_h = fs_px * 1.32;
            if cell_h_px >= line_h * 3.45 && !line1.is_empty() && !line2.is_empty() {
                format!("{line1}\n\n{line2}")
            } else {
                format!("{line1}\n{line2}")
            }
        }
        DiagonalKind::Double => {
            if tr.is_empty() && mid.is_empty() && bl.is_empty() {
                return String::new();
            }
            let line1 = pad_to_right(&tr, 0.96);
            let line2 = if mid.is_empty() {
                String::new()
            } else {
                // 中间标题向右偏置至两条斜线之间的扇区（中心大约在 64% 宽度处）。
                let tw = estimate_text_width_px(&mid, fs_px);
                let max_safe = (inner_w * 0.94 - tw).max(0.0);
                let desired = (inner_w * 0.64 - tw * 0.5).clamp(0.0, max_safe);
                let spaces = (desired / space_w).floor().clamp(0.0, 60.0) as usize;
                format!("{}{mid}", " ".repeat(spaces))
            };
            let line3 = bl;
            format!("{line1}\n{line2}\n{line3}")
        }
    }
}

/// 判断一个 `TextBox` 是否属于目标单元格矩形 `(r1, c1, r2, c2)` 的斜线表头矢量线。
pub fn is_diag_header_shape_for_rect(tb: &TextBox, rect: (u32, u32, u32, u32)) -> bool {
    if !tb.name.starts_with(DIAG_HEADER_SHAPE_PREFIX) || tb.kind != ShapeKind::Line {
        return false;
    }
    let (r1, c1, r2, c2) = rect;
    let from_in = tb.from.2 >= r1 && tb.from.2 <= r2 && tb.from.0 >= c1 && tb.from.0 <= c2;
    let to_in = tb.to.2 >= r1
        && tb.to.2 <= r2.saturating_add(1)
        && tb.to.0 >= c1
        && tb.to.0 <= c2.saturating_add(1);
    from_in && to_in
}

/// 检测目标格（或其合并区域）是否已有斜线表头；若有则返回可直接回填向导的 [`DiagonalHeaderSpec`]。
pub fn detect_existing_diagonal_header(
    sheet: &Sheet,
    styles: &StyleTable,
    date_system: DateSystem,
    row: u32,
    col: u32,
) -> Option<DiagonalHeaderSpec> {
    let rect = resolve_target_rect(sheet, row, col);
    let (r1, c1, _, _) = rect;
    let style = styles.get(sheet.style_of(r1, c1));
    let raw_text = crate::style::format_cell_display(sheet, styles, date_system, r1, c1);
    let lines: Vec<String> = raw_text
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(|s| s.trim().to_string())
        .collect();

    let owned_lines: Vec<&TextBox> = sheet
        .textboxes
        .iter()
        .filter(|tb| is_diag_header_shape_for_rect(tb, rect))
        .collect();

    if !owned_lines.is_empty() {
        let first = owned_lines[0];
        let (top_right, middle, bottom_left) = match lines.len() {
            0 => (String::new(), String::new(), String::new()),
            1 => (lines[0].clone(), String::new(), String::new()),
            2 => (lines[0].clone(), String::new(), lines[1].clone()),
            _ => (
                lines[0].clone(),
                lines[1].clone(),
                lines.last().cloned().unwrap_or_default(),
            ),
        };
        return Some(DiagonalHeaderSpec {
            kind: DiagonalKind::Double,
            top_right,
            middle,
            bottom_left,
            line_color: first.line.unwrap_or([0, 0, 0]),
            line_weight: DiagonalLineWeight::from_line_width_pt(first.line_width_pt),
            auto_resize: true,
        });
    }

    if let Some(diag) = style.diagonal.as_ref().filter(|d| d.down || d.up) {
        let top_right = lines.first().cloned().unwrap_or_default();
        let bottom_left = if lines.len() >= 2 {
            lines.last().cloned().unwrap_or_default()
        } else {
            String::new()
        };
        return Some(DiagonalHeaderSpec {
            kind: DiagonalKind::Single,
            top_right,
            middle: String::new(),
            bottom_left,
            line_color: diag.color,
            line_weight: DiagonalLineWeight::from_ooxml_border_style(&diag.style),
            auto_resize: true,
        });
    }

    None
}

/// 将矩形 `(r1, c1, r2, c2)` 内部的归一化坐标 `(fx, fy)` 精确映射到 `(col, col_off_emu, row, row_off_emu)`，
/// 严格落在 `r1..=r2` 与 `c1..=c2` 内部（永不越界到 `c2 + 1` 或 `r2 + 1` 导致分页多出空页）。
fn anchor_point_inside_rect(
    sheet: &Sheet,
    rect: (u32, u32, u32, u32),
    col_width_override: Option<(u32, f32)>,
    row_height_override: Option<(u32, f32)>,
    fx: f32,
    fy: f32,
) -> (u32, i64, u32, i64) {
    let (r1, c1, r2, c2) = rect;
    let fx = fx.clamp(0.0, 1.0);
    let fy = fy.clamp(0.0, 1.0);

    let col_w = |c: u32| -> f32 {
        if sheet.hidden_cols.contains(&c) {
            return 0.0;
        }
        match col_width_override {
            Some((oc, w)) if oc == c => w.max(0.0),
            _ => sheet.cols.size(c).max(0.0),
        }
    };
    let row_h = |r: u32| -> f32 {
        if sheet.hidden_rows.contains(&r) || sheet.hidden_rows_user.contains(&r) {
            return 0.0;
        }
        match row_height_override {
            Some((or, h)) if or == r => h.max(0.0),
            _ => sheet.rows.size(r).max(0.0),
        }
    };

    let total_w: f32 = (c1..=c2).map(col_w).sum::<f32>().max(1.0);
    let total_h: f32 = (r1..=r2).map(row_h).sum::<f32>().max(1.0);

    let mut rem_x = fx * total_w;
    let mut target_c = c2;
    let mut target_cx = col_w(c2);
    for c in c1..=c2 {
        let w = col_w(c);
        if c == c2 || (w > 0.0 && rem_x <= w) {
            target_c = c;
            target_cx = rem_x.clamp(0.0, w);
            break;
        }
        rem_x -= w;
    }

    let mut rem_y = fy * total_h;
    let mut target_r = r2;
    let mut target_ry = row_h(r2);
    for r in r1..=r2 {
        let h = row_h(r);
        if r == r2 || (h > 0.0 && rem_y <= h) {
            target_r = r;
            target_ry = rem_y.clamp(0.0, h);
            break;
        }
        rem_y -= h;
    }

    (target_c, px_to_emu(target_cx), target_r, px_to_emu(target_ry))
}

fn build_double_slash_lines(
    sheet: &Sheet,
    rect: (u32, u32, u32, u32),
    spec: &DiagonalHeaderSpec,
    col_width_override: Option<(u32, f32)>,
    row_height_override: Option<(u32, f32)>,
    kept_shapes: &[TextBox],
) -> [TextBox; 2] {
    let (r1, c1, _, _) = rect;
    let mut next_id = next_stable_textbox_id(kept_shapes);
    let from = anchor_point_inside_rect(
        sheet,
        rect,
        col_width_override,
        row_height_override,
        0.0,
        0.0,
    );
    let to_right = anchor_point_inside_rect(
        sheet,
        rect,
        col_width_override,
        row_height_override,
        1.0,
        DOUBLE_RIGHT_EDGE_Y_FRAC,
    );
    let to_bottom = anchor_point_inside_rect(
        sheet,
        rect,
        col_width_override,
        row_height_override,
        DOUBLE_BOTTOM_EDGE_X_FRAC,
        1.0,
    );

    let make_line = |id: u32, suffix: u8, to: (u32, i64, u32, i64)| TextBox {
        id,
        name: format!("{DIAG_HEADER_SHAPE_PREFIX}R{r1}C{c1}_{suffix}"),
        kind: ShapeKind::Line,
        from,
        to,
        text: String::new(),
        size: 11.0,
        bold: false,
        italic: false,
        underline: false,
        color: spec.line_color,
        fill: None,
        fill_alpha: 255,
        line: Some(spec.line_color),
        line_width_pt: spec.line_weight.line_width_pt(),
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
        ..Default::default()
    };

    let id1 = next_id;
    next_id = next_id.saturating_add(1).max(2);
    let id2 = next_id;
    [make_line(id1, 1, to_right), make_line(id2, 2, to_bottom)]
}

/// 根据当前工作表、目标格坐标与用户配置生成完整的 [`DiagonalHeaderPlan`]。
pub fn plan_diagonal_header(
    sheet: &Sheet,
    styles: &StyleTable,
    row: u32,
    col: u32,
    spec: &DiagonalHeaderSpec,
) -> DiagonalHeaderPlan {
    let rect = resolve_target_rect(sheet, row, col);
    let (r1, c1, r2, c2) = rect;
    let base_style = styles.get(sheet.style_of(r1, c1)).clone();
    let fs_px = font_px_for_style(&base_style);

    let (cur_w, cur_h) = rect_size_px(sheet, rect);
    let (min_w_base, min_h_base) = spec.min_size_px();
    let tr = sanitize_title(&spec.top_right);
    let mid = sanitize_title(&spec.middle);
    let bl = sanitize_title(&spec.bottom_left);

    // 若标题略长且开启了自动调整尺寸，按文本宽度温柔扩充目标最小宽度（封顶 MAX_AUTO_WIDTH_PX）。
    let est_needed_w = match spec.kind {
        DiagonalKind::Single => {
            let w1 = estimate_text_width_px(&tr, fs_px);
            let w2 = estimate_text_width_px(&bl, fs_px);
            (w1 + w2 + 24.0).clamp(min_w_base, MAX_AUTO_WIDTH_PX)
        }
        DiagonalKind::Double => {
            let w1 = estimate_text_width_px(&tr, fs_px);
            let w2 = estimate_text_width_px(&mid, fs_px);
            let w3 = estimate_text_width_px(&bl, fs_px);
            (w1.max(w2) + w3 + 38.0).clamp(min_w_base, MAX_AUTO_WIDTH_PX)
        }
    };
    let target_w = if spec.auto_resize {
        cur_w.max(est_needed_w)
    } else {
        cur_w
    };
    let target_h = if spec.auto_resize {
        cur_h.max(min_h_base)
    } else {
        cur_h
    };

    let col_width = if spec.auto_resize && target_w > cur_w + 0.5 && !sheet.hidden_cols.contains(&c2)
    {
        let last_w = sheet.cols.size(c2).max(0.0);
        Some((c2, (last_w + (target_w - cur_w)).round()))
    } else {
        None
    };
    let row_height = if spec.auto_resize
        && target_h > cur_h + 0.5
        && !sheet.hidden_rows.contains(&r2)
        && !sheet.hidden_rows_user.contains(&r2)
    {
        let last_h = sheet.rows.size(r2).max(0.0);
        Some((r2, (last_h + (target_h - cur_h)).round()))
    } else {
        None
    };

    let eff_w = if let Some((_, nw)) = col_width {
        cur_w - sheet.cols.size(c2).max(0.0) + nw
    } else {
        cur_w
    };
    let eff_h = if let Some((_, nh)) = row_height {
        cur_h - sheet.rows.size(r2).max(0.0) + nh
    } else {
        cur_h
    };

    let mut anchor_style = base_style;
    anchor_style.wrap = true;
    anchor_style.halign = 1; // 左对齐，配合精准空格缩进
    anchor_style.valign = 2; // 垂直居中，兼容 Excel / WPS / CELLAN
    anchor_style.diagonal = match spec.kind {
        DiagonalKind::Single => Some(DiagBorder {
            style: spec.line_weight.ooxml_border_style().to_string(),
            color: spec.line_color,
            color_theme: None,
            up: false,
            down: true,
        }),
        DiagonalKind::Double => None,
    };

    let formatted = format_diagonal_text(spec, eff_w, eff_h, anchor_style.size);

    let mut kept_shapes: Vec<TextBox> = sheet
        .textboxes
        .iter()
        .filter(|tb| !is_diag_header_shape_for_rect(tb, rect))
        .cloned()
        .collect();
    let removed_any = kept_shapes.len() != sheet.textboxes.len();

    let next_textboxes = match spec.kind {
        DiagonalKind::Single => removed_any.then_some(kept_shapes),
        DiagonalKind::Double => {
            let lines = build_double_slash_lines(
                sheet,
                rect,
                spec,
                col_width,
                row_height,
                &kept_shapes,
            );
            kept_shapes.extend(lines);
            Some(kept_shapes)
        }
    };

    DiagonalHeaderPlan {
        rect,
        anchor: (r1, c1),
        is_clear: false,
        cell_text: Some(formatted),
        anchor_style,
        col_width,
        row_height,
        next_textboxes,
        effective_size_px: (eff_w, eff_h),
    }
}

/// 规划清除目标格（或合并区域）上的斜线表头：移除斜线边框、清除对应 `CELLAN_DiagHeader_` 矢量线，
/// 并清理纯文本表头内容（绝不误伤公式格或无关用户图形）。无斜线表头时返回 `None`。
pub fn plan_clear_diagonal_header(
    sheet: &Sheet,
    styles: &StyleTable,
    row: u32,
    col: u32,
) -> Option<DiagonalHeaderPlan> {
    let rect = resolve_target_rect(sheet, row, col);
    let (r1, c1, _, _) = rect;
    let mut anchor_style = styles.get(sheet.style_of(r1, c1)).clone();
    let had_diag = anchor_style.diagonal.is_some();

    let kept_shapes: Vec<TextBox> = sheet
        .textboxes
        .iter()
        .filter(|tb| !is_diag_header_shape_for_rect(tb, rect))
        .cloned()
        .collect();
    let removed_shapes = kept_shapes.len() != sheet.textboxes.len();

    if !had_diag && !removed_shapes {
        return None;
    }

    anchor_style.diagonal = None;
    let clear_text = sheet
        .authored_input(r1, c1)
        .is_some_and(|c| c.formula.is_none() && matches!(c.value, Value::Text(_)));

    Some(DiagonalHeaderPlan {
        rect,
        anchor: (r1, c1),
        is_clear: true,
        cell_text: clear_text.then(String::new),
        anchor_style,
        col_width: None,
        row_height: None,
        next_textboxes: removed_shapes.then_some(kept_shapes),
        effective_size_px: rect_size_px(sheet, rect),
    })
}

/// 直接在 `Workbook` 上应用 [`DiagonalHeaderPlan`]（供核心测试与无 UI 批处理使用；
/// 桌面端应通过统一事务入口提交以纳入撤销栈与协作同步）。
pub fn apply_plan_to_workbook(
    wb: &mut Workbook,
    sheet_idx: usize,
    plan: &DiagonalHeaderPlan,
) -> anyhow::Result<()> {
    anyhow::ensure!(sheet_idx < wb.sheets.len(), "目标工作表不存在");
    let (r, c) = plan.anchor;
    let base_sid = wb.sheet(sheet_idx).style_of(r, c);
    let new_sid = wb.styles.intern_derived(base_sid, plan.anchor_style.clone());
    let sh = wb.sheet_mut(sheet_idx);
    if let Some(text) = &plan.cell_text {
        let cell = if text.is_empty() {
            Cell::default()
        } else {
            Cell {
                value: Value::text(text.as_str()),
                formula: None,
            }
        };
        sh.set(r, c, cell);
        if sh.rich.remove(&(r, c)).is_some() {
            sh.rich_dirty = true;
        }
    }
    sh.set_style(r, c, new_sid);
    if let Some((col_idx, w)) = plan.col_width {
        sh.cols.set(col_idx, w);
        sh.layout_dirty = true;
    }
    if let Some((row_idx, h)) = plan.row_height {
        sh.rows.set(row_idx, h);
        sh.auto_row_heights.remove(&row_idx);
        sh.layout_dirty = true;
    }
    if let Some(tbs) = &plan.next_textboxes {
        sh.textboxes = tbs.clone();
        sh.textboxes_dirty = true;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_slash_plan_sets_native_diagonal_border_and_resizes() {
        let mut wb = Workbook::new_blank();
        let spec = DiagonalHeaderSpec {
            kind: DiagonalKind::Single,
            top_right: "月份".into(),
            middle: String::new(),
            bottom_left: "项目".into(),
            line_color: [37, 99, 235],
            line_weight: DiagonalLineWeight::Medium,
            auto_resize: true,
        };
        let plan = plan_diagonal_header(wb.sheet(0), &wb.styles, 0, 0, &spec);
        assert!(!plan.is_clear);
        assert_eq!(plan.rect, (0, 0, 0, 0));
        assert!(plan.next_textboxes.is_none());
        let diag = plan.anchor_style.diagonal.as_ref().expect("single slash diag");
        assert!(diag.down && !diag.up);
        assert_eq!(diag.style, "medium");
        assert_eq!(diag.color, [37, 99, 235]);
        assert!(plan.anchor_style.wrap);
        assert_eq!(plan.anchor_style.halign, 1);
        assert!(plan.col_width.is_some_and(|(c, w)| c == 0 && w >= MIN_SINGLE_WIDTH_PX));
        assert!(plan.row_height.is_some_and(|(r, h)| r == 0 && h >= MIN_SINGLE_HEIGHT_PX));
        let txt = plan.cell_text.as_deref().unwrap();
        assert!(txt.contains("月份") && txt.contains("项目") && txt.contains('\n'));
        assert!(txt.starts_with(' '), "top-right title should be right-padded: {txt:?}");

        apply_plan_to_workbook(&mut wb, 0, &plan).unwrap();
        let detected =
            detect_existing_diagonal_header(wb.sheet(0), &wb.styles, wb.date_system, 0, 0)
                .expect("should detect existing single diagonal header");
        assert_eq!(detected.kind, DiagonalKind::Single);
        assert_eq!(detected.top_right, "月份");
        assert_eq!(detected.bottom_left, "项目");
        assert_eq!(detected.line_color, [37, 99, 235]);
        assert_eq!(detected.line_weight, DiagonalLineWeight::Medium);
    }

    #[test]
    fn double_slash_on_merged_cell_anchors_inside_merge_and_preserves_other_shapes() {
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).merges.merge_range(0, 0, 1, 1); // A1:B2
        wb.sheet_mut(0).merges_dirty = true;
        let user_shape = TextBox {
            id: 7,
            name: "用户注释框".into(),
            kind: ShapeKind::Rect,
            from: (0, 0, 0, 0),
            to: (1, 0, 1, 0),
            text: "保留我".into(),
            ..Default::default()
        };
        wb.sheet_mut(0).textboxes.push(user_shape.clone());

        let spec = DiagonalHeaderSpec {
            kind: DiagonalKind::Double,
            top_right: "季度".into(),
            middle: "指标".into(),
            bottom_left: "部门".into(),
            line_color: [15, 23, 42],
            line_weight: DiagonalLineWeight::Thin,
            auto_resize: true,
        };
        // Passing a covered cell (1, 1) must resolve to the merged rect (0, 0, 1, 1).
        let plan = plan_diagonal_header(wb.sheet(0), &wb.styles, 1, 1, &spec);
        assert_eq!(plan.rect, (0, 0, 1, 1));
        assert_eq!(plan.anchor, (0, 0));
        assert!(plan.anchor_style.diagonal.is_none());
        let tbs = plan.next_textboxes.as_ref().expect("double slash lines");
        assert_eq!(tbs.len(), 3, "user shape + 2 diagonal lines");
        assert_eq!(tbs[0].name, "用户注释框");
        for line in &tbs[1..] {
            assert!(line.name.starts_with(DIAG_HEADER_SHAPE_PREFIX));
            assert_eq!(line.kind, ShapeKind::Line);
            assert_eq!(line.from, (0, 0, 0, 0));
            assert!(line.to.0 <= 1 && line.to.2 <= 1, "strictly inside merge rect: {:?}", line.to);
            assert!(line.fill.is_none());
            assert_eq!(line.line, Some([15, 23, 42]));
        }

        apply_plan_to_workbook(&mut wb, 0, &plan).unwrap();

        // Re-applying double slash replaces existing 2 lines instead of duplicating to 4.
        let spec2 = DiagonalHeaderSpec {
            top_right: "年份".into(),
            ..spec.clone()
        };
        let plan2 = plan_diagonal_header(wb.sheet(0), &wb.styles, 0, 0, &spec2);
        apply_plan_to_workbook(&mut wb, 0, &plan2).unwrap();
        assert_eq!(wb.sheet(0).textboxes.len(), 3);
        let detected =
            detect_existing_diagonal_header(wb.sheet(0), &wb.styles, wb.date_system, 1, 1)
                .expect("should detect double slash");
        assert_eq!(detected.kind, DiagonalKind::Double);
        assert_eq!(detected.top_right, "年份");
        assert_eq!(detected.middle, "指标");
        assert_eq!(detected.bottom_left, "部门");

        // Switching Double -> Single removes the 2 slash lines and preserves the user shape.
        let single_spec = DiagonalHeaderSpec {
            kind: DiagonalKind::Single,
            top_right: "年份".into(),
            middle: String::new(),
            bottom_left: "部门".into(),
            ..spec2
        };
        let plan3 = plan_diagonal_header(wb.sheet(0), &wb.styles, 0, 0, &single_spec);
        apply_plan_to_workbook(&mut wb, 0, &plan3).unwrap();
        assert_eq!(wb.sheet(0).textboxes.len(), 1);
        assert_eq!(wb.sheet(0).textboxes[0].name, "用户注释框");
        assert!(wb.styles.get(wb.sheet(0).style_of(0, 0)).diagonal.is_some());

        // Clear removes diagonal border and leaves user shape intact.
        let clear = plan_clear_diagonal_header(wb.sheet(0), &wb.styles, 0, 0)
            .expect("clear plan");
        apply_plan_to_workbook(&mut wb, 0, &clear).unwrap();
        assert!(wb.styles.get(wb.sheet(0).style_of(0, 0)).diagonal.is_none());
        assert_eq!(wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(wb.sheet(0).textboxes.len(), 1);
        assert!(plan_clear_diagonal_header(wb.sheet(0), &wb.styles, 0, 0).is_none());
    }

    #[test]
    fn single_and_double_diagonal_headers_round_trip_through_xlsx() {
        let dir = std::env::temp_dir().join(format!(
            "cellan-diag-rt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("diag.xlsx");

        let mut wb = Workbook::new_blank();
        let p1 = plan_diagonal_header(
            wb.sheet(0),
            &wb.styles,
            0,
            0,
            &DiagonalHeaderSpec {
                kind: DiagonalKind::Single,
                top_right: "地区".into(),
                middle: String::new(),
                bottom_left: "科目".into(),
                line_color: [0, 0, 0],
                line_weight: DiagonalLineWeight::Thin,
                auto_resize: true,
            },
        );
        apply_plan_to_workbook(&mut wb, 0, &p1).unwrap();

        let p2 = plan_diagonal_header(
            wb.sheet(0),
            &wb.styles,
            0,
            2,
            &DiagonalHeaderSpec {
                kind: DiagonalKind::Double,
                top_right: "时间".into(),
                middle: "类型".into(),
                bottom_left: "费用".into(),
                line_color: [37, 99, 235],
                line_weight: DiagonalLineWeight::Medium,
                auto_resize: true,
            },
        );
        apply_plan_to_workbook(&mut wb, 0, &p2).unwrap();

        crate::xlsx::save_atomic(&path, &wb).unwrap();
        let loaded = crate::xlsx::load(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let d1 = detect_existing_diagonal_header(loaded.sheet(0), &loaded.styles, loaded.date_system, 0, 0)
            .expect("single diagonal round-trip");
        assert_eq!(d1.kind, DiagonalKind::Single);
        assert_eq!(d1.top_right, "地区");
        assert_eq!(d1.bottom_left, "科目");

        let d2 = detect_existing_diagonal_header(loaded.sheet(0), &loaded.styles, loaded.date_system, 0, 2)
            .expect("double diagonal round-trip");
        assert_eq!(d2.kind, DiagonalKind::Double);
        assert_eq!(d2.top_right, "时间");
        assert_eq!(d2.middle, "类型");
        assert_eq!(d2.bottom_left, "费用");
        assert_eq!(d2.line_color, [37, 99, 235]);
    }
}
