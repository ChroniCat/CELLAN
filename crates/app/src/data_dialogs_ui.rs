//! 数据工具与条件格式规则管理弹窗（条件格式管理器 / 排序提醒 / 多级排序与分列）。
//!
//! 本模块采用纯 `Ctx -> Vec<Action>` 动作返回模式，生产代码严禁出现应用外壳类型，
//! 不直接写回工作簿或撤销栈，所有规则/排序/分列执行均由宿主按返回动作派发。

use std::collections::{BTreeMap, BTreeSet};

use eframe::egui::{self, Align2, Color32, FontId, Rect, Sense, Stroke, Vec2};
use sheetcore::model::{Workbook, cell_name, col_label};

use crate::{DataDlg, SortWarnAction, SortWarnDlg, icons, parse_a1_ref, parse_col_modes, theme, ui_kit};

// ============================================================================
// 1. Conditional Formatting Manager Dialog
// ============================================================================

/// 工作表摘要信息（用于规则管理器顶部的「显示规则范围」跨表切换）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CfManagerSheetSummary {
    pub(crate) index: usize,
    pub(crate) name: String,
    pub(crate) rule_count: usize,
    pub(crate) hidden: bool,
}

/// 条件格式规则管理器的最小只读视图与开关。
pub(crate) struct CfManagerCtx<'a> {
    pub(crate) open: &'a mut bool,
    pub(crate) sheet_id: u64,
    pub(crate) sheet_idx: usize,
    pub(crate) sheet_name: &'a str,
    pub(crate) sheets: &'a [CfManagerSheetSummary],
    pub(crate) sel_rects: &'a [(u32, u32, u32, u32)],
    pub(crate) blocks: &'a [sheetcore::cf::CfBlock],
    pub(crate) dxfs: &'a [sheetcore::cf::Dxf],
    pub(crate) unknown_ext: bool,
    pub(crate) dxf_unsupported: bool,
}

/// 单条规则的应用区域修改意图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CfRangeEdit {
    pub(crate) block_idx: usize,
    pub(crate) rule_idx: usize,
    pub(crate) sqref: String,
}

/// 条件格式规则管理器向宿主返回的动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CfManagerAction {
    SwitchSheet(usize),
    NewRule,
    ClearSelection,
    ClearAll,
    EditRule { block_idx: usize, rule_idx: usize },
    DuplicateRule { block_idx: usize, rule_idx: usize },
    ToggleStop { block_idx: usize, rule_idx: usize, stop: bool },
    ApplyRanges(Vec<CfRangeEdit>),
    DeleteRule { block_idx: usize, rule_idx: usize },
    ReorderRule { from: (usize, usize), target: (usize, usize) },
    GotoRanges(Vec<(u32, u32, u32, u32)>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CfMgrScope {
    CurrentSheet,
    CurrentSelection,
}

#[derive(Clone, Debug)]
struct CfMgrUiState {
    scope: CfMgrScope,
    search: String,
    selected: Option<(usize, usize)>,
    /// Keyed by `(block_idx, rule_idx)` -> `(baseline_sqref, draft_sqref)`
    range_drafts: BTreeMap<(usize, usize), (String, String)>,
}

impl Default for CfMgrUiState {
    fn default() -> Self {
        Self {
            scope: CfMgrScope::CurrentSheet,
            search: String::new(),
            selected: None,
            range_drafts: BTreeMap::new(),
        }
    }
}

fn cf_mgr_ui_state_id(sheet_id: u64) -> egui::Id {
    egui::Id::new(("cf_mgr_ui_state", sheet_id))
}

/// 在宿主执行调序、复制、删除或应用区域后，将管理器选中行同步到新位置。
pub(crate) fn set_cf_manager_selected(
    ctx: &egui::Context,
    sheet_id: u64,
    selected: Option<(usize, usize)>,
) {
    let id = cf_mgr_ui_state_id(sheet_id);
    ctx.data_mut(|d| {
        let st = d.get_temp_mut_or_default::<CfMgrUiState>(id);
        st.selected = selected;
        st.range_drafts.clear();
    });
}

/// 格式化条件格式规则块的应用区域文本（如 `"A1:B10 D1:D5"`）。
pub(crate) fn format_cf_block_ranges(ranges: &[(u32, u32, u32, u32)]) -> String {
    ranges
        .iter()
        .map(|(r1, c1, r2, c2)| format!("{}{}:{}{}", col_label(*c1), r1 + 1, col_label(*c2), r2 + 1))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 两个闭区间矩形是否相交。
pub(crate) fn cf_rects_intersect(
    a: (u32, u32, u32, u32),
    b: (u32, u32, u32, u32),
) -> bool {
    let (ar1, ac1, ar2, ac2) = (a.0.min(a.2), a.1.min(a.3), a.0.max(a.2), a.1.max(a.3));
    let (br1, bc1, br2, bc2) = (b.0.min(b.2), b.1.min(b.3), b.0.max(b.2), b.1.max(b.3));
    ar1 <= br2 && ar2 >= br1 && ac1 <= bc2 && ac2 >= bc1
}

/// 判断规则块是否与当前选区集合（含多选区）有任意交集。
pub(crate) fn cf_block_intersects_selection(
    blk: &sheetcore::cf::CfBlock,
    sel_rects: &[(u32, u32, u32, u32)],
) -> bool {
    blk.ranges
        .iter()
        .any(|&r| sel_rects.iter().any(|&s| cf_rects_intersect(r, s)))
}

/// 按核心求值优先级 `(rule.priority, block_idx, rule_idx)` 返回全表规则顺序。
pub(crate) fn cf_sorted_rule_entries(blocks: &[sheetcore::cf::CfBlock]) -> Vec<(usize, usize)> {
    let mut entries: Vec<(u32, usize, usize)> = Vec::new();
    for (bi, blk) in blocks.iter().enumerate() {
        for (ri, rule) in blk.rules.iter().enumerate() {
            entries.push((rule.priority, bi, ri));
        }
    }
    entries.sort_unstable_by_key(|&(p, bi, ri)| (p, bi, ri));
    entries.into_iter().map(|(_, bi, ri)| (bi, ri)).collect()
}

fn normalize_cf_order_tracking(
    cf: &mut sheetcore::cf::CfSheet,
    ordered: &[(usize, usize)],
    mut tracked: Option<(usize, usize)>,
) -> Option<(usize, usize)> {
    for (idx, &(bi, ri)) in ordered.iter().enumerate() {
        if let Some(rule) = cf.blocks.get_mut(bi).and_then(|b| b.rules.get_mut(ri)) {
            rule.priority = (idx + 1) as u32;
        }
    }
    // 1. 每个块内部按 priority 升序对齐
    for (bi, blk) in cf.blocks.iter_mut().enumerate() {
        let mut indexed: Vec<(usize, sheetcore::cf::CfRule)> =
            blk.rules.drain(..).enumerate().collect();
        indexed.sort_by_key(|(old_ri, r)| (r.priority, *old_ri));
        if let Some((tbi, tri)) = tracked
            && tbi == bi
            && let Some(new_ri) = indexed.iter().position(|(old_ri, _)| *old_ri == tri)
        {
            tracked = Some((bi, new_ri));
        }
        blk.rules = indexed.into_iter().map(|(_, r)| r).collect();
    }
    // 2. 清理空块并按块内最高优先级（最小 priority）稳定重排块顺序
    let mut indexed_blocks: Vec<(usize, sheetcore::cf::CfBlock)> = cf
        .blocks
        .drain(..)
        .enumerate()
        .filter(|(_, b)| !b.rules.is_empty())
        .collect();
    indexed_blocks.sort_by_key(|(old_bi, b)| {
        let min_p = b.rules.iter().map(|r| r.priority).min().unwrap_or(u32::MAX);
        (min_p, *old_bi)
    });
    if let Some((tbi, tri)) = tracked {
        tracked = indexed_blocks
            .iter()
            .position(|(old_bi, _)| *old_bi == tbi)
            .map(|new_bi| (new_bi, tri));
    }
    cf.blocks = indexed_blocks.into_iter().map(|(_, b)| b).collect();
    tracked
}

/// 将规则 `from` 调整到 `target` 所在全局优先级位置（支持同块内与跨块精确调序）。
/// 返回移动后规则的新 `(block_idx, rule_idx)`。
pub(crate) fn reorder_cf_rule_in_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    from: (usize, usize),
    target: (usize, usize),
) -> Option<(usize, usize)> {
    if from == target {
        return None;
    }
    let mut ordered = cf_sorted_rule_entries(&cf.blocks);
    let pos_from = ordered.iter().position(|&x| x == from)?;
    let pos_target = ordered.iter().position(|&x| x == target)?;
    let moved = ordered.remove(pos_from);
    ordered.insert(pos_target, moved);
    normalize_cf_order_tracking(cf, &ordered, Some(moved))
}

/// 复制一条条件格式规则，并紧随原规则之后排布优先级。
/// 返回新规则的 `(block_idx, rule_idx)`。
pub(crate) fn duplicate_cf_rule_in_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    bi: usize,
    ri: usize,
) -> Option<(usize, usize)> {
    let blk = cf.blocks.get(bi)?;
    let rule = blk.rules.get(ri)?.clone();
    let ranges = blk.ranges.clone();
    let pivot = blk.pivot;
    let mut ordered = cf_sorted_rule_entries(&cf.blocks);
    let pos = ordered.iter().position(|&x| x == (bi, ri))?;
    let new_bi = cf.blocks.len();
    cf.blocks.push(sheetcore::cf::CfBlock {
        ranges,
        rules: vec![rule],
        pivot,
    });
    ordered.insert(pos + 1, (new_bi, 0));
    normalize_cf_order_tracking(cf, &ordered, Some((new_bi, 0)))
}

/// 删除指定规则并保留其余规则的相对优先级顺序。
/// 返回 `Some(next_selected)` 表示已删除，`None` 表示索引无效。
pub(crate) fn delete_cf_rule_in_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    bi: usize,
    ri: usize,
) -> Option<Option<(usize, usize)>> {
    if cf.blocks.get(bi).and_then(|b| b.rules.get(ri)).is_none() {
        return None;
    }
    let mut ordered = cf_sorted_rule_entries(&cf.blocks);
    let pos = ordered.iter().position(|&x| x == (bi, ri))?;
    ordered.remove(pos);
    let next_hint = ordered
        .get(pos)
        .or_else(|| pos.checked_sub(1).and_then(|p| ordered.get(p)))
        .copied();
    // 删除目标规则，并修正同块内后续规则下标
    cf.blocks[bi].rules.remove(ri);
    for entry in &mut ordered {
        if entry.0 == bi && entry.1 > ri {
            entry.1 -= 1;
        }
    }
    let adjusted_hint = next_hint.map(|(hbi, hri)| {
        if hbi == bi && hri > ri {
            (hbi, hri - 1)
        } else {
            (hbi, hri)
        }
    });
    let next_sel = normalize_cf_order_tracking(cf, &ordered, adjusted_hint);
    Some(next_sel)
}

/// 批量修改规则应用区域：若目标规则与其它规则共享一个 `CfBlock`，自动拆分为独立块，避免误改同块其它规则区域。
/// 返回 `(changed, primary_new_pos)`。
pub(crate) fn apply_cf_rule_ranges_in_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    edits: &[(usize, usize, Vec<(u32, u32, u32, u32)>)],
) -> (bool, Option<(usize, usize)>) {
    let mut sorted_edits: Vec<(usize, usize, Vec<(u32, u32, u32, u32)>, bool)> = edits
        .iter()
        .enumerate()
        .map(|(idx, (bi, ri, ranges))| (*bi, *ri, ranges.clone(), idx == 0))
        .collect();
    // 降序处理，保证同块拆分 remove(ri) 与末尾 push 新块时不破坏尚未处理项的 (bi, ri)
    sorted_edits.sort_by(|a, b| (b.0, b.1).cmp(&(a.0, a.1)));
    let mut changed = false;
    let mut tracked: Option<(usize, usize)> = None;
    for (bi, ri, parsed, is_primary) in sorted_edits {
        if parsed.is_empty() {
            continue;
        }
        let Some(blk) = cf.blocks.get(bi) else {
            continue;
        };
        if ri >= blk.rules.len() {
            continue;
        }
        if blk.ranges == parsed {
            if is_primary {
                tracked = Some((bi, ri));
            }
            continue;
        }
        changed = true;
        if blk.rules.len() == 1 {
            cf.blocks[bi].ranges = parsed;
            if is_primary {
                tracked = Some((bi, 0));
            }
        } else {
            let pivot = cf.blocks[bi].pivot;
            let rule = cf.blocks[bi].rules.remove(ri);
            let new_bi = cf.blocks.len();
            cf.blocks.push(sheetcore::cf::CfBlock {
                ranges: parsed,
                rules: vec![rule],
                pivot,
            });
            if is_primary {
                tracked = Some((new_bi, 0));
            }
        }
    }
    if !changed {
        return (false, tracked);
    }
    let ordered = cf_sorted_rule_entries(&cf.blocks);
    let next_pos = normalize_cf_order_tracking(cf, &ordered, tracked);
    (true, next_pos)
}

fn describe_cfvo_short(v: &sheetcore::cf::Cfvo) -> String {
    let tr = crate::i18n::pick;
    let en = crate::i18n::is_en();
    match v.kind {
        sheetcore::cf::CfvoKind::Min => tr("最小", "Min").into(),
        sheetcore::cf::CfvoKind::Max => tr("最大", "Max").into(),
        sheetcore::cf::CfvoKind::Num => format!("{}", v.val),
        sheetcore::cf::CfvoKind::Percent => format!("{}%", v.val),
        sheetcore::cf::CfvoKind::Percentile => {
            if en {
                format!("P{}", v.val)
            } else {
                format!("{}%分位", v.val)
            }
        }
        sheetcore::cf::CfvoKind::Formula => {
            if v.formula.is_empty() {
                tr("公式", "Formula").into()
            } else {
                v.formula.clone()
            }
        }
    }
}

pub(crate) fn describe_cf_kind(kind: &sheetcore::cf::CfKind) -> String {
    use sheetcore::cf::{CfKind, CfOp, TextOp, TimePeriod};
    if !crate::i18n::is_en() {
        return match kind {
            CfKind::IconSet { set, reverse, show_value, .. } => {
                let mut s = format!("图标集：{}", crate::wps_menus::cf_icon_set_label(set));
                if *reverse {
                    s.push_str("（反转）");
                }
                if !*show_value {
                    s.push_str("（仅图标）");
                }
                s
            }
            _ => kind.describe(),
        };
    }
    match kind {
        CfKind::CellIs { op, a, b, .. } => match op {
            CfOp::Less => format!("Cell Value < {a}"),
            CfOp::LessEq => format!("Cell Value <= {a}"),
            CfOp::Equal => format!("Cell Value = {a}"),
            CfOp::NotEqual => format!("Cell Value != {a}"),
            CfOp::GreaterEq => format!("Cell Value >= {a}"),
            CfOp::Greater => format!("Cell Value > {a}"),
            CfOp::Between => format!("Between {a} and {b}"),
            CfOp::NotBetween => format!("Not Between {a} and {b}"),
        },
        CfKind::Text { contains, .. } => format!("Text Contains \"{contains}\""),
        CfKind::TextMatch { op, text, .. } => match op {
            TextOp::Contains => format!("Text Contains \"{text}\""),
            TextOp::NotContains => format!("Text Does Not Contain \"{text}\""),
            TextOp::BeginsWith => format!("Begins With \"{text}\""),
            TextOp::EndsWith => format!("Ends With \"{text}\""),
        },
        CfKind::TimePeriod { period, .. } => {
            let lbl = match period {
                TimePeriod::Today => "Today",
                TimePeriod::Yesterday => "Yesterday",
                TimePeriod::Tomorrow => "Tomorrow",
                TimePeriod::Last7Days => "In the Last 7 Days",
                TimePeriod::ThisWeek => "This Week",
                TimePeriod::LastWeek => "Last Week",
                TimePeriod::NextWeek => "Next Week",
                TimePeriod::ThisMonth => "This Month",
                TimePeriod::LastMonth => "Last Month",
                TimePeriod::NextMonth => "Next Month",
            };
            format!("Date Occurring: {lbl}")
        }
        CfKind::Blanks { blank, .. } => if *blank { "Blanks" } else { "No Blanks" }.into(),
        CfKind::Errors { error, .. } => if *error { "Errors" } else { "No Errors" }.into(),
        CfKind::Dup { unique, .. } => {
            if *unique { "Unique Values" } else { "Duplicate Values" }.into()
        }
        CfKind::Top { top, n, percent, .. } => {
            let dir = if *top { "Top" } else { "Bottom" };
            if *percent {
                format!("{dir} {n}%")
            } else {
                format!("{dir} {n}")
            }
        }
        CfKind::Avg { above, .. } => {
            if *above { "Above Average" } else { "Below Average" }.into()
        }
        CfKind::Expr { formula, .. } => format!("Formula: {formula}"),
        CfKind::Scale { points } => format!("{}-Color Scale", points.len()),
        CfKind::Bar { show_value, .. } => {
            if *show_value { "Data Bar" } else { "Data Bar (Bar Only)" }.into()
        }
        CfKind::IconSet { set, reverse, show_value, .. } => {
            let mut s = format!("Icon Set: {}", crate::wps_menus::cf_icon_set_label(set));
            if *reverse {
                s.push_str(" (Reversed)");
            }
            if !*show_value {
                s.push_str(" (Icon Only)");
            }
            s
        }
    }
}

fn cf_rule_subtitle(
    kind: &sheetcore::cf::CfKind,
    dxf: Option<&sheetcore::cf::Dxf>,
    pivot: bool,
) -> Option<String> {
    let tr = crate::i18n::pick;
    let mut parts: Vec<String> = Vec::new();
    if pivot {
        parts.push(tr("透视表规则", "PivotTable").into());
    }
    match kind {
        sheetcore::cf::CfKind::Scale { points } if points.len() >= 2 => {
            let stops: Vec<String> = points.iter().map(|(v, _)| describe_cfvo_short(v)).collect();
            parts.push(stops.join(" → "));
        }
        sheetcore::cf::CfKind::Bar { min, max, show_value, .. } => {
            parts.push(format!(
                "{} – {}",
                describe_cfvo_short(min),
                describe_cfvo_short(max)
            ));
            if !*show_value {
                parts.push(tr("隐藏数值", "Bar only").into());
            }
        }
        sheetcore::cf::CfKind::IconSet { thresholds, .. } if thresholds.len() > 1 => {
            let th: Vec<String> = thresholds
                .iter()
                .skip(1)
                .map(|v| format!(">={}", describe_cfvo_short(v)))
                .collect();
            parts.push(th.join(" / "));
        }
        _ => {
            if let Some(d) = dxf {
                if let Some(nf) = &d.num_fmt
                    && !nf.trim().is_empty()
                {
                    parts.push(format!("{}: {nf}", tr("格式", "Fmt")));
                }
                if let Some(f) = &d.font
                    && !f.trim().is_empty()
                {
                    parts.push(f.clone());
                }
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

fn fmt_rgb_hex(rgb: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}

/// 生成条件格式「格式」预览块的悬浮说明文本。
pub(crate) fn cf_format_tooltip(
    kind: &sheetcore::cf::CfKind,
    dxfs: &[sheetcore::cf::Dxf],
) -> String {
    let tr = crate::i18n::pick;
    match kind {
        sheetcore::cf::CfKind::Scale { points } => {
            let mut lines = vec![format!(
                "{}（{}）",
                tr("色阶", "Color Scale"),
                points.len()
            )];
            for (v, rgb) in points {
                lines.push(format!("• {} → {}", describe_cfvo_short(v), fmt_rgb_hex(*rgb)));
            }
            lines.join("\n")
        }
        sheetcore::cf::CfKind::Bar { color, neg_color, min, max, show_value } => {
            let mut lines = vec![format!(
                "{}: {}",
                tr("正值填充", "Positive fill"),
                fmt_rgb_hex(*color)
            )];
            if let Some(neg) = neg_color {
                lines.push(format!(
                    "{}: {}",
                    tr("负值填充", "Negative fill"),
                    fmt_rgb_hex(*neg)
                ));
            }
            lines.push(format!(
                "{}: {} – {}",
                tr("范围", "Range"),
                describe_cfvo_short(min),
                describe_cfvo_short(max)
            ));
            if !*show_value {
                lines.push(tr("仅显示数据条（隐藏单元格数值）", "Show Bar Only").into());
            }
            lines.join("\n")
        }
        sheetcore::cf::CfKind::IconSet { set, reverse, thresholds, show_value } => {
            let mut lines = vec![crate::wps_menus::cf_icon_set_label(set).to_string()];
            if thresholds.len() > 1 {
                let th: Vec<String> = thresholds
                    .iter()
                    .skip(1)
                    .map(|v| format!(">={}", describe_cfvo_short(v)))
                    .collect();
                lines.push(format!("{}: {}", tr("阈值", "Thresholds"), th.join(", ")));
            }
            if *reverse {
                lines.push(tr("反转图标次序", "Reversed icon order").into());
            }
            if !*show_value {
                lines.push(tr("仅显示图标", "Show Icon Only").into());
            }
            lines.join("\n")
        }
        _ => {
            let Some(d) = kind.dxf_id().and_then(|id| dxfs.get(id)) else {
                return tr("未设置格式", "No Format Set").into();
            };
            let mut lines = Vec::new();
            if let Some(f) = d.fill {
                lines.push(format!("{}: {}", tr("填充色", "Fill"), fmt_rgb_hex(f)));
            }
            if let Some(c) = d.color {
                lines.push(format!("{}: {}", tr("字体色", "Font color"), fmt_rgb_hex(c)));
            }
            let mut styles = Vec::new();
            if d.bold {
                styles.push(tr("加粗", "Bold"));
            }
            if d.italic {
                styles.push(tr("斜体", "Italic"));
            }
            if !styles.is_empty() {
                lines.push(format!("{}: {}", tr("字形", "Style"), styles.join(" / ")));
            }
            if let Some(font) = &d.font {
                lines.push(format!("{}: {font}", tr("字体", "Font")));
            }
            if let Some(border) = &d.border {
                let names = [
                    tr("左", "L"),
                    tr("右", "R"),
                    tr("上", "T"),
                    tr("下", "B"),
                ];
                let sides: Vec<&str> = border
                    .sides
                    .iter()
                    .enumerate()
                    .filter_map(|(i, s)| s.as_ref().map(|_| names[i]))
                    .collect();
                if !sides.is_empty() {
                    lines.push(format!("{}: {}", tr("边框", "Border"), sides.join("/")));
                }
            }
            if let Some(nf) = &d.num_fmt {
                lines.push(format!("{}: {nf}", tr("数字格式", "Number format")));
            }
            if lines.is_empty() {
                tr("未设置格式", "No Format Set").into()
            } else {
                lines.join("\n")
            }
        }
    }
}

/// 在指定矩形内绘制单条条件格式规则的实时「格式预览」色块（DXF / 色阶 / 数据条 / 图标集）。
pub(crate) fn draw_cf_format_preview(
    ui: &egui::Ui,
    rect: Rect,
    kind: &sheetcore::cf::CfKind,
    dxfs: &[sheetcore::cf::Dxf],
    pal: theme::ThemePalette,
) {
    let painter = ui.painter();
    match kind {
        sheetcore::cf::CfKind::Scale { points } => {
            painter.rect_filled(rect, 3.0, pal.grid_bg);
            let inner = rect.shrink(1.0);
            if points.len() >= 2 && inner.width() > 2.0 && inner.height() > 2.0 {
                let mut mesh = egui::epaint::Mesh::default();
                let n = points.len();
                for (i, (_, rgb)) in points.iter().enumerate() {
                    let t = i as f32 / (n - 1) as f32;
                    let x = inner.left() + inner.width() * t;
                    let col = Color32::from_rgb(rgb[0], rgb[1], rgb[2]);
                    mesh.colored_vertex(egui::pos2(x, inner.top()), col);
                    mesh.colored_vertex(egui::pos2(x, inner.bottom()), col);
                }
                for i in 0..(n - 1) as u32 {
                    let b = i * 2;
                    mesh.add_triangle(b, b + 1, b + 2);
                    mesh.add_triangle(b + 1, b + 3, b + 2);
                }
                painter.add(egui::Shape::mesh(mesh));
            } else if let Some((_, rgb)) = points.first() {
                painter.rect_filled(inner, 2.0, Color32::from_rgb(rgb[0], rgb[1], rgb[2]));
            }
            painter.rect_stroke(
                rect,
                3.0,
                Stroke::new(1.0_f32, pal.card_border),
                egui::StrokeKind::Inside,
            );
        }
        sheetcore::cf::CfKind::Bar { color, neg_color, .. } => {
            painter.rect(
                rect,
                3.0,
                pal.grid_bg,
                Stroke::new(1.0_f32, pal.card_border),
                egui::StrokeKind::Inside,
            );
            let inner = rect.shrink2(Vec2::new(3.0, 3.0));
            if inner.width() > 6.0 && inner.height() > 4.0 {
                let pos_col = Color32::from_rgb(color[0], color[1], color[2]);
                if let Some(neg) = neg_color {
                    let neg_col = Color32::from_rgb(neg[0], neg[1], neg[2]);
                    let axis_x = inner.left() + inner.width() * 0.34;
                    let neg_rect = Rect::from_min_max(
                        egui::pos2(inner.left() + inner.width() * 0.08, inner.top()),
                        egui::pos2(axis_x, inner.bottom()),
                    );
                    let pos_rect = Rect::from_min_max(
                        egui::pos2(axis_x, inner.top()),
                        egui::pos2(axis_x + inner.width() * 0.58, inner.bottom()),
                    );
                    painter.rect_filled(neg_rect, 1.5, neg_col);
                    painter.rect_filled(pos_rect, 1.5, pos_col);
                    painter.line_segment(
                        [egui::pos2(axis_x, inner.top() - 1.0), egui::pos2(axis_x, inner.bottom() + 1.0)],
                        Stroke::new(1.0_f32, pal.text_weak),
                    );
                } else {
                    let pos_rect = Rect::from_min_max(
                        inner.min,
                        egui::pos2(inner.left() + inner.width() * 0.72, inner.bottom()),
                    );
                    painter.rect_filled(pos_rect, 1.5, pos_col);
                }
            }
        }
        sheetcore::cf::CfKind::IconSet { set, reverse, .. } => {
            painter.rect(
                rect,
                3.0,
                pal.surface_subtle(),
                Stroke::new(1.0_f32, pal.card_border),
                egui::StrokeKind::Inside,
            );
            let (style, levels) = sheetcore::cf::IconMark::from_set(set)
                .unwrap_or((sheetcore::cf::IconStyle::TrafficLights, 3));
            let count = usize::from(levels.clamp(2, 5));
            let inner = rect.shrink2(Vec2::new(2.0, 1.0));
            let slot_w = (inner.width() / count as f32).min(20.0);
            let total_w = slot_w * count as f32;
            let start_x = inner.center().x - total_w * 0.5;
            for i in 0..count {
                let idx = if *reverse {
                    (count - 1 - i) as u8
                } else {
                    i as u8
                };
                let slot = Rect::from_min_size(
                    egui::pos2(start_x + i as f32 * slot_w, inner.top()),
                    Vec2::new(slot_w, inner.height()),
                );
                let mark = sheetcore::cf::IconMark {
                    rule: (0, 0),
                    style,
                    levels,
                    idx,
                    show_value: true,
                };
                icons::draw_icon(painter, slot, &mark);
            }
        }
        _ => {
            let dxf = kind.dxf_id().and_then(|id| dxfs.get(id));
            let has_any = dxf.is_some_and(|d| {
                d.fill.is_some()
                    || d.color.is_some()
                    || d.bold
                    || d.italic
                    || d.font.is_some()
                    || d.num_fmt.is_some()
                    || d.border.is_some()
            });
            if !has_any {
                painter.rect(
                    rect,
                    3.0,
                    pal.surface_subtle(),
                    Stroke::new(1.0_f32, pal.card_border),
                    egui::StrokeKind::Inside,
                );
                painter.text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    crate::i18n::pick("无格式", "No Format"),
                    FontId::proportional(10.0),
                    pal.text_weak,
                );
                return;
            }
            let d = dxf.unwrap();
            let bg = d
                .fill
                .map_or(pal.grid_bg, |c| Color32::from_rgb(c[0], c[1], c[2]));
            let mut fg = d.color.map_or_else(
                || {
                    if d.fill.is_some() {
                        let dark_ink = Color32::from_rgb(31, 35, 41);
                        if theme::contrast_ratio(dark_ink, bg) >= 4.0 {
                            dark_ink
                        } else {
                            Color32::WHITE
                        }
                    } else {
                        pal.text
                    }
                },
                |c| Color32::from_rgb(c[0], c[1], c[2]),
            );
            if d.fill.is_none()
                && pal.theme.is_dark()
                && theme::contrast_ratio(fg, bg) < 3.5
            {
                fg = ui_kit::lerp_color(fg, Color32::WHITE, 0.55);
            }
            painter.rect(
                rect,
                3.0,
                bg,
                Stroke::new(1.0_f32, pal.card_border),
                egui::StrokeKind::Inside,
            );
            if let Some(border) = &d.border {
                let inset = rect.shrink(1.0);
                let side_w = |st: &str| match st {
                    "thick" => 2.5_f32,
                    "medium" | "mediumDashed" => 1.8_f32,
                    _ => 1.2_f32,
                };
                if let Some((st, col)) = &border.sides[0] {
                    painter.line_segment(
                        [inset.left_top(), inset.left_bottom()],
                        Stroke::new(side_w(st), Color32::from_rgb(col[0], col[1], col[2])),
                    );
                }
                if let Some((st, col)) = &border.sides[1] {
                    painter.line_segment(
                        [inset.right_top(), inset.right_bottom()],
                        Stroke::new(side_w(st), Color32::from_rgb(col[0], col[1], col[2])),
                    );
                }
                if let Some((st, col)) = &border.sides[2] {
                    painter.line_segment(
                        [inset.left_top(), inset.right_top()],
                        Stroke::new(side_w(st), Color32::from_rgb(col[0], col[1], col[2])),
                    );
                }
                if let Some((st, col)) = &border.sides[3] {
                    painter.line_segment(
                        [inset.left_bottom(), inset.right_bottom()],
                        Stroke::new(side_w(st), Color32::from_rgb(col[0], col[1], col[2])),
                    );
                }
            }
            let font = if d.bold {
                ui_kit::ui_bold_in(ui.ctx(), ui_kit::T_SMALL)
            } else if d.italic {
                ui_kit::ui_italic_in(ui.ctx(), ui_kit::T_SMALL)
                    .unwrap_or_else(|| FontId::proportional(ui_kit::T_SMALL))
            } else {
                FontId::proportional(ui_kit::T_SMALL)
            };
            let sample = if rect.width() >= 76.0 { "AaBbCc" } else { "AaBb" };
            painter.text(rect.center(), Align2::CENTER_CENTER, sample, font, fg);
        }
    }
}

/// 渲染条件格式规则管理器窗口并返回待派发动作。
pub(crate) fn show_cf_manager(
    ctx: &egui::Context,
    state: &mut CfManagerCtx<'_>,
) -> Vec<CfManagerAction> {
    let mut actions = Vec::new();
    if !*state.open {
        return actions;
    }
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let pal = theme::palette();

    let ui_state_id = cf_mgr_ui_state_id(state.sheet_id);
    let mut ui_st: CfMgrUiState = ctx.data_mut(|d| {
        d.get_temp_mut_or_default::<CfMgrUiState>(ui_state_id).clone()
    });

    // 全表按真实求值优先级排序后的全部规则
    let all_ordered = cf_sorted_rule_entries(state.blocks);
    let total_rules = all_ordered.len();
    let sel_hit_count = all_ordered
        .iter()
        .filter(|&&(bi, _)| cf_block_intersects_selection(&state.blocks[bi], state.sel_rects))
        .count();

    // 清理过期的范围草稿（底层规则被移动、编辑或删除后自动回归实时范围）
    ui_st.range_drafts.retain(|&(bi, ri), (base, _)| {
        state
            .blocks
            .get(bi)
            .is_some_and(|b| ri < b.rules.len() && format_cf_block_ranges(&b.ranges) == *base)
    });

    // 结合范围筛选与关键词搜索得到当前可见规则列表
    let needle = ui_st.search.trim().to_ascii_lowercase();
    let visible_rules: Vec<(usize, usize)> = all_ordered
        .iter()
        .copied()
        .filter(|&(bi, ri)| {
            let blk = &state.blocks[bi];
            if ui_st.scope == CfMgrScope::CurrentSelection
                && !cf_block_intersects_selection(blk, state.sel_rects)
            {
                return false;
            }
            if needle.is_empty() {
                return true;
            }
            let rule = &blk.rules[ri];
            let desc = describe_cf_kind(&rule.kind).to_ascii_lowercase();
            let sq = format_cf_block_ranges(&blk.ranges).to_ascii_lowercase();
            let sub = cf_rule_subtitle(
                &rule.kind,
                rule.kind.dxf_id().and_then(|id| state.dxfs.get(id)),
                blk.pivot,
            )
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
            desc.contains(&needle) || sq.contains(&needle) || sub.contains(&needle)
        })
        .collect();

    // 选中行始终保持有效：若空或已不在当前可见列表，默认选中首条可见规则
    if !ui_st
        .selected
        .is_some_and(|sel| visible_rules.contains(&sel))
    {
        ui_st.selected = visible_rules.first().copied();
    }

    let sel_vis_pos = ui_st
        .selected
        .and_then(|sel| visible_rules.iter().position(|&x| x == sel));
    let can_move_up = sel_vis_pos.is_some_and(|p| p > 0);
    let can_move_down = sel_vis_pos.is_some_and(|p| p + 1 < visible_rules.len());

    // 键盘快捷键（无输入框聚焦且无弹窗打开时生效）
    let mut open = true;
    let mut switch_sheet: Option<usize> = None;
    let mut del: Option<(usize, usize)> = None;
    let mut dup: Option<(usize, usize)> = None;
    let mut edit_req: Option<(usize, usize)> = None;
    let mut toggle_stop: Option<(usize, usize, bool)> = None;
    let mut immediate_range_apply: Option<CfRangeEdit> = None;
    let mut batch_apply_all = false;
    let mut revert_drafts = false;
    let mut reorder_req: Option<((usize, usize), (usize, usize))> = None;
    let mut goto_ranges: Option<Vec<(u32, u32, u32, u32)>> = None;
    let mut want_new = false;
    let mut want_clear_sel = false;
    let mut want_clear_all = false;

    let any_popup_open = ctx.memory(|m| m.any_popup_open());
    let any_text_focused = ctx.wants_keyboard_input();
    if !any_popup_open && !any_text_focused {
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            open = false;
        } else if let Some(pos) = sel_vis_pos {
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowUp))
                && can_move_up
            {
                reorder_req = Some((visible_rules[pos], visible_rules[pos - 1]));
            } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowDown))
                && can_move_down
            {
                reorder_req = Some((visible_rules[pos], visible_rules[pos + 1]));
            } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp))
                && pos > 0
            {
                ui_st.selected = Some(visible_rules[pos - 1]);
            } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown))
                && pos + 1 < visible_rules.len()
            {
                ui_st.selected = Some(visible_rules[pos + 1]);
            } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Delete)) {
                del = Some(visible_rules[pos]);
            }
        }
    }

    let sel_sqref_text = format_cf_block_ranges(state.sel_rects);
    let win_w = if en { 820.0_f32 } else { 760.0_f32 };

    ui_kit::window(
        ctx,
        tr("条件格式规则管理器", "Conditional Formatting Rules Manager"),
        win_w,
    )
    .open(&mut open)
    .default_width(win_w)
    .min_width(480.0)
    .resizable(true)
    .show(ctx, |ui| {
        let avail_w = ui.available_width();
        let compact = avail_w < 560.0;
        ui.spacing_mut().item_spacing.y = if compact { 5.0 } else { 7.0 };

        // ---- 1. 顶部范围选择与搜索过滤条 ----
        let draw_scope_picker = |ui: &mut egui::Ui,
                                 ui_st: &mut CfMgrUiState,
                                 switch_sheet: &mut Option<usize>| {
            ui.label(
                egui::RichText::new(tr("显示规则范围:", "Show rules for:"))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
            );
            let scope_label = match ui_st.scope {
                CfMgrScope::CurrentSheet => {
                    if en {
                        format!("This Worksheet: {} ({total_rules})", state.sheet_name)
                    } else {
                        format!("当前工作表：{}（{total_rules}）", state.sheet_name)
                    }
                }
                CfMgrScope::CurrentSelection => {
                    if en {
                        format!("Current Selection ({sel_hit_count})")
                    } else {
                        format!("当前选定区域（{sel_hit_count}）")
                    }
                }
            };
            let scope_w = if compact {
                (avail_w - 110.0).clamp(150.0, 220.0)
            } else if en {
                250.0
            } else {
                230.0
            };
            let scope_row_w = (scope_w - 12.0).max(160.0);
            let _ = ui_kit::combo_box_custom(
                ui,
                ("cf_mgr_scope", state.sheet_id),
                &scope_label,
                scope_w,
                |ui, close| {
                    let ws_lbl = if en {
                        format!("This Worksheet: {} ({total_rules})", state.sheet_name)
                    } else {
                        format!("当前工作表：{}（{total_rules}）", state.sheet_name)
                    };
                    if ui_kit::combo_option_row(
                        ui,
                        &ws_lbl,
                        ui_st.scope == CfMgrScope::CurrentSheet,
                        scope_row_w,
                    )
                    .clicked()
                    {
                        ui_st.scope = CfMgrScope::CurrentSheet;
                        *close = true;
                    }
                    let sel_lbl = if en {
                        format!("Current Selection ({sel_hit_count})")
                    } else {
                        format!("当前选定区域（{sel_hit_count}）")
                    };
                    if ui_kit::combo_option_row(
                        ui,
                        &sel_lbl,
                        ui_st.scope == CfMgrScope::CurrentSelection,
                        scope_row_w,
                    )
                    .clicked()
                    {
                        ui_st.scope = CfMgrScope::CurrentSelection;
                        *close = true;
                    }
                    let other_sheets: Vec<&CfManagerSheetSummary> = state
                        .sheets
                        .iter()
                        .filter(|s| !s.hidden && s.index != state.sheet_idx)
                        .collect();
                    if !other_sheets.is_empty() {
                        ui.separator();
                        for sh in other_sheets {
                            let lbl = if en {
                                format!("Sheet: {} ({})", sh.name, sh.rule_count)
                            } else {
                                format!("工作表：{}（{}）", sh.name, sh.rule_count)
                            };
                            if ui_kit::combo_option_row(ui, &lbl, false, scope_row_w).clicked() {
                                *switch_sheet = Some(sh.index);
                                *close = true;
                            }
                        }
                    }
                },
            );
            scope_w
        };
        if compact {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let _ = draw_scope_picker(ui, &mut ui_st, &mut switch_sheet);
            });
        } else {
            ui.allocate_ui_with_layout(
                Vec2::new(avail_w, 28.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let scope_w = draw_scope_picker(ui, &mut ui_st, &mut switch_sheet);
                    if total_rules > 0 {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if !ui_st.search.is_empty()
                                && ui_kit::close_icon_button(ui, tr("清除筛选", "Clear filter"))
                                    .clicked()
                            {
                                ui_st.search.clear();
                            }
                            let search_w = (avail_w - scope_w - 160.0).clamp(130.0, 210.0);
                            let search_id = egui::Id::new(("cf_mgr_search", state.sheet_id));
                            let _ = ui_kit::singleline_edit_with_id(
                                ui,
                                search_id,
                                &mut ui_st.search,
                                |te| {
                                    te.desired_width(search_w).hint_text(tr(
                                        "搜索规则、公式或区域…",
                                        "Filter rules, formula, range…",
                                    ))
                                },
                            );
                        });
                    }
                },
            );
        }

        // ---- 2. 统一命令工具栏 ----
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            if ui_kit::compact_primary_button(ui, tr("新建规则", "New Rule")).clicked() {
                want_new = true;
            }
            let has_sel = ui_st.selected.is_some();
            ui.add_enabled_ui(has_sel, |ui| {
                if ui_kit::compact_button(ui, tr("编辑", "Edit Rule")).clicked() {
                    edit_req = ui_st.selected;
                }
                if ui_kit::compact_button(ui, tr("复制", "Duplicate")).clicked() {
                    dup = ui_st.selected;
                }
                if ui_kit::compact_danger_button(ui, tr("删除", "Delete")).clicked() {
                    del = ui_st.selected;
                }
            });

            // 视觉分隔线
            let (sep_r, _) = ui.allocate_exact_size(Vec2::new(6.0, 18.0), Sense::hover());
            ui.painter().line_segment(
                [
                    egui::pos2(sep_r.center().x, sep_r.top() + 2.0),
                    egui::pos2(sep_r.center().x, sep_r.bottom() - 2.0),
                ],
                Stroke::new(1.0_f32, pal.card_border),
            );

            ui.add_enabled_ui(can_move_up, |ui| {
                if ui_kit::compact_button(ui, tr("上移", "Move Up"))
                    .on_hover_text(tr("提高规则优先级 (Alt+↑)", "Move rule up (Alt+Up)"))
                    .clicked()
                    && let Some(pos) = sel_vis_pos
                {
                    reorder_req = Some((visible_rules[pos], visible_rules[pos - 1]));
                }
            });
            ui.add_enabled_ui(can_move_down, |ui| {
                if ui_kit::compact_button(ui, tr("下移", "Move Down"))
                    .on_hover_text(tr("降低规则优先级 (Alt+↓)", "Move rule down (Alt+Down)"))
                    .clicked()
                    && let Some(pos) = sel_vis_pos
                {
                    reorder_req = Some((visible_rules[pos], visible_rules[pos + 1]));
                }
            });
            let sel_has_ranges = ui_st
                .selected
                .and_then(|(bi, _)| state.blocks.get(bi))
                .is_some_and(|b| !b.ranges.is_empty());
            ui.add_enabled_ui(sel_has_ranges, |ui| {
                if ui_kit::compact_button(ui, tr("定位", "Go To"))
                    .on_hover_text(tr("在工作表中选中该规则的应用区域", "Select the rule's target range on the sheet"))
                    .clicked()
                    && let Some((bi, _)) = ui_st.selected
                    && let Some(blk) = state.blocks.get(bi)
                {
                    goto_ranges = Some(blk.ranges.clone());
                }
            });

            ui.add_enabled_ui(total_rules > 0, |ui| {
                let clr_w = if en { 86.0_f32 } else { 76.0_f32 };
                let clr_row_w = if en { 196.0_f32 } else { 154.0_f32 };
                let _ = ui_kit::combo_box_custom(
                    ui,
                    ("cf_mgr_clear_menu", state.sheet_id),
                    tr("清除", "Clear"),
                    clr_w,
                    |ui, close| {
                        if ui_kit::combo_option_row(
                            ui,
                            tr("清除所选单元格的规则", "Clear Rules from Selection"),
                            false,
                            clr_row_w,
                        )
                        .clicked()
                        {
                            want_clear_sel = true;
                            *close = true;
                        }
                        if ui_kit::combo_option_row(
                            ui,
                            tr("清除整个工作表的规则", "Clear Rules from Sheet"),
                            false,
                            clr_row_w,
                        )
                        .clicked()
                        {
                            want_clear_all = true;
                            *close = true;
                        }
                    },
                );
            });
        });

        // ---- 3. 兼容性提示横幅（仅在存在未建模扩展/边框时显示） ----
        let mut banner_h = 0.0_f32;
        if state.dxf_unsupported {
            banner_h += 48.0;
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Warn,
                tr(
                    "差异格式含未建模的边框方向（对角/内部/起止边）",
                    "Differential formatting contains unmodeled border sides",
                ),
                tr(
                    "保存可能会丢掉这些特殊边框，请谨慎编辑。",
                    "Saving may drop diagonal/inside/start-end borders.",
                ),
            );
        }
        if state.unknown_ext {
            banner_h += 48.0;
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Warn,
                tr(
                    "此表含高级扩展条件格式",
                    "This sheet contains advanced conditional formatting extensions",
                ),
                tr(
                    "保存时可能无法完整保留扩展规则，请谨慎编辑。",
                    "Extended rules may not be fully preserved on save. Edit with caution.",
                ),
            );
        }

        // ---- 4. 主规则列表（表格视图 / 紧凑双行视图） ----
        if total_rules == 0 {
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(tr(
                        "当前工作表暂无条件格式规则。",
                        "No conditional formatting rules on this worksheet yet.",
                    ))
                    .font(ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY))
                    .color(pal.text),
                );
                ui.add_space(3.0);
                ui.label(
                    egui::RichText::new(tr(
                        "点击左上角「新建规则」创建高亮、数据条、色阶、图标集或自定义公式规则。",
                        "Click New Rule above to add highlight, data bar, color scale, icon set, or formula rules.",
                    ))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
                );
                ui.add_space(6.0);
            });
        } else if visible_rules.is_empty() {
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add_space(4.0);
                if !ui_st.search.trim().is_empty() {
                    ui.label(
                        egui::RichText::new(if en {
                            format!("No rules match \"{}\".", ui_st.search.trim())
                        } else {
                            format!("没有匹配「{}」的条件格式规则。", ui_st.search.trim())
                        })
                        .color(pal.text_weak),
                    );
                    ui.add_space(4.0);
                    if ui_kit::compact_button(ui, tr("清除筛选条件", "Clear Filter")).clicked() {
                        ui_st.search.clear();
                    }
                } else {
                    ui.label(
                        egui::RichText::new(if en {
                            format!(
                                "No conditional formatting rules intersect the current selection ({sel_sqref_text}). This worksheet has {total_rules} rule(s)."
                            )
                        } else {
                            format!(
                                "当前选定区域（{sel_sqref_text}）没有命中的条件格式规则。当前工作表共有 {total_rules} 条规则。"
                            )
                        })
                        .color(pal.text_weak),
                    );
                    ui.add_space(4.0);
                    if ui_kit::compact_button(
                        ui,
                        tr("查看当前工作表全部规则", "Show All Rules on This Worksheet"),
                    )
                    .clicked()
                    {
                        ui_st.scope = CfMgrScope::CurrentSheet;
                    }
                }
                ui.add_space(4.0);
            });
        } else {
            let screen_h = ui.ctx().screen_rect().height();
            let overhead = if compact { 228.0 } else { 220.0 } + banner_h;
            let scroll_max_h = (screen_h - overhead).clamp(96.0, 400.0);

            ui_kit::dialog_list_frame(pal)
                .inner_margin(egui::Margin::same(0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let table_w = ui.available_width();
                    let col_gap = 8.0_f32;
                    let row_pad_x = 8.0_f32;
                    let inner_w = (table_w - row_pad_x * 2.0 - 12.0).max(200.0);
                    let col_prio_w = 34.0_f32;
                    let col_fmt_w = 96.0_f32;
                    let col_range_w = (inner_w * 0.25).clamp(146.0, 206.0);
                    let col_stop_w = if en { 76.0_f32 } else { 62.0_f32 };
                    let col_rule_w = (inner_w
                        - col_prio_w
                        - col_fmt_w
                        - col_range_w
                        - col_stop_w
                        - col_gap * 4.0)
                        .max(150.0);

                    // 桌面模式固定表头行
                    if !compact {
                        let (hdr_rect, _) =
                            ui.allocate_exact_size(Vec2::new(table_w, 26.0), Sense::hover());
                        ui.painter().rect_filled(
                            hdr_rect,
                            egui::CornerRadius { nw: 5, ne: 5, sw: 0, se: 0 },
                            pal.surface_subtle(),
                        );
                        ui.painter().line_segment(
                            [hdr_rect.left_bottom(), hdr_rect.right_bottom()],
                            Stroke::new(1.0_f32, pal.card_border),
                        );
                        let hdr_font = ui_kit::medium_in(ui.ctx(), ui_kit::T_SMALL);
                        let mut x = hdr_rect.left() + row_pad_x;
                        let cy = hdr_rect.center().y;
                        ui.painter().text(
                            egui::pos2(x + col_prio_w * 0.5, cy),
                            Align2::CENTER_CENTER,
                            "#",
                            hdr_font.clone(),
                            pal.text_weak,
                        );
                        x += col_prio_w + col_gap;
                        ui.painter().text(
                            egui::pos2(x, cy),
                            Align2::LEFT_CENTER,
                            tr("规则（按应用顺序）", "Rule (applied in order shown)"),
                            hdr_font.clone(),
                            pal.text_weak,
                        );
                        x += col_rule_w + col_gap;
                        ui.painter().text(
                            egui::pos2(x + col_fmt_w * 0.5, cy),
                            Align2::CENTER_CENTER,
                            tr("格式", "Format"),
                            hdr_font.clone(),
                            pal.text_weak,
                        );
                        x += col_fmt_w + col_gap;
                        ui.painter().text(
                            egui::pos2(x, cy),
                            Align2::LEFT_CENTER,
                            tr("应用于", "Applies to"),
                            hdr_font.clone(),
                            pal.text_weak,
                        );
                        x += col_range_w + col_gap;
                        ui.painter().text(
                            egui::pos2(x + col_stop_w * 0.5, cy),
                            Align2::CENTER_CENTER,
                            tr("命中即停", "Stop If True"),
                            hdr_font,
                            pal.text_weak,
                        );
                    }

                    let base_widgets = ui.visuals().widgets.clone();
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("cf_mgr_scroll")
                        .max_height(scroll_max_h)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.visuals_mut().widgets = base_widgets;
                            ui.spacing_mut().item_spacing.y = 0.0;

                            for (vis_idx, &(bi, ri)) in visible_rules.iter().enumerate() {
                                let blk = &state.blocks[bi];
                                let rule = &blk.rules[ri];
                                let selected = ui_st.selected == Some((bi, ri));
                                let hits_sel =
                                    cf_block_intersects_selection(blk, state.sel_rects);
                                let base_sqref = format_cf_block_ranges(&blk.ranges);
                                let mut edit_sqref = ui_st
                                    .range_drafts
                                    .get(&(bi, ri))
                                    .map(|(_, d)| d.clone())
                                    .unwrap_or_else(|| base_sqref.clone());
                                let is_modified = edit_sqref.trim() != base_sqref;
                                let is_valid = !sheetcore::cf::parse_sqref(&edit_sqref).is_empty();
                                let supports_stop = rule.kind.dxf_id().is_some();
                                let dxf = rule.kind.dxf_id().and_then(|id| state.dxfs.get(id));
                                let desc = describe_cf_kind(&rule.kind);
                                let subtitle = cf_rule_subtitle(&rule.kind, dxf, blk.pivot);
                                let fmt_tip = cf_format_tooltip(&rule.kind, state.dxfs);
                                let global_rank = all_ordered
                                    .iter()
                                    .position(|&x| x == (bi, ri))
                                    .map_or(vis_idx + 1, |p| p + 1);

                                if vis_idx > 0 {
                                    let r = ui.available_rect_before_wrap();
                                    ui.painter().line_segment(
                                        [
                                            egui::pos2(r.left() + 6.0, r.top()),
                                            egui::pos2(r.right() - 6.0, r.top()),
                                        ],
                                        Stroke::new(1.0_f32, pal.card_border.gamma_multiply(0.55)),
                                    );
                                }

                                let bg_shape = ui.painter().add(egui::Shape::Noop);
                                let row_resp = egui::Frame::NONE
                                    .inner_margin(egui::Margin::symmetric(
                                        row_pad_x as i8,
                                        if compact { 5 } else { 6 },
                                    ))
                                    .show(ui, |ui| {
                                        ui.set_width(
                                            (ui.available_width() - 2.0).max(160.0),
                                        );
                                        if compact {
                                            ui.spacing_mut().item_spacing.y = 4.0;
                                            let row_w = ui.available_width();
                                            let fmt_w = 72.0_f32;
                                            let prio_w = 24.0_f32;
                                            let text_w =
                                                (row_w - fmt_w - prio_w - 16.0).max(100.0);
                                            let top_resp = ui.horizontal_top(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                // 优先级编号
                                                let (pr, presp) = ui.allocate_exact_size(
                                                    Vec2::new(prio_w, 20.0),
                                                    Sense::click(),
                                                );
                                                ui.painter().text(
                                                    pr.center(),
                                                    Align2::CENTER_CENTER,
                                                    format!("{global_rank}"),
                                                    ui_kit::medium_in(ui.ctx(), ui_kit::T_SMALL),
                                                    if selected {
                                                        pal.brand_ink()
                                                    } else {
                                                        pal.text_weak
                                                    },
                                                );
                                                // 规则描述（完整换行，绝不截断公式）
                                                let txt_resp = ui
                                                    .allocate_ui_with_layout(
                                                        Vec2::new(text_w, 0.0),
                                                        egui::Layout::top_down(egui::Align::LEFT),
                                                        |ui| {
                                                            ui.set_max_width(text_w);
                                                            let lbl = ui.add(
                                                                egui::Label::new(
                                                                    egui::RichText::new(&desc)
                                                                        .size(ui_kit::T_BODY)
                                                                        .color(pal.text),
                                                                )
                                                                .wrap()
                                                                .sense(Sense::click()),
                                                            );
                                                            if let Some(sub) = &subtitle {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        egui::RichText::new(sub)
                                                                            .size(10.0)
                                                                            .color(pal.text_weak),
                                                                    )
                                                                    .wrap(),
                                                                );
                                                            }
                                                            lbl
                                                        },
                                                    )
                                                    .inner;
                                                // 格式预览块
                                                let (frect, fresp) = ui.allocate_exact_size(
                                                    Vec2::new(fmt_w, 20.0),
                                                    Sense::click(),
                                                );
                                                draw_cf_format_preview(
                                                    ui,
                                                    frect,
                                                    &rule.kind,
                                                    state.dxfs,
                                                    pal,
                                                );
                                                let fresp = fresp.on_hover_text(&fmt_tip);
                                                presp.union(txt_resp).union(fresp)
                                            });
                                            if top_resp.inner.double_clicked() {
                                                ui_st.selected = Some((bi, ri));
                                                edit_req = Some((bi, ri));
                                            } else if top_resp.inner.clicked() {
                                                ui_st.selected = Some((bi, ri));
                                            }

                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                let lbl = ui.label(
                                                    egui::RichText::new(tr("应用于", "Applies to"))
                                                        .size(ui_kit::T_SMALL)
                                                        .color(pal.text_weak),
                                                );
                                                let edit_id = egui::Id::new((
                                                    "cf_mgr_sqref",
                                                    state.sheet_id,
                                                    bi,
                                                    ri,
                                                ));
                                                let te_resp = ui_kit::singleline_edit_with_id(
                                                    ui,
                                                    edit_id,
                                                    &mut edit_sqref,
                                                    |te| te.desired_width(136.0),
                                                )
                                                .labelled_by(lbl.id);
                                                if te_resp.gained_focus() || te_resp.clicked() {
                                                    ui_st.selected = Some((bi, ri));
                                                }
                                                if te_resp.changed() {
                                                    if edit_sqref.trim() == base_sqref {
                                                        ui_st.range_drafts.remove(&(bi, ri));
                                                    } else {
                                                        ui_st.range_drafts.insert(
                                                            (bi, ri),
                                                            (base_sqref.clone(), edit_sqref.clone()),
                                                        );
                                                    }
                                                }
                                                if te_resp.has_focus()
                                                    && ui.input_mut(|i| {
                                                        i.consume_key(
                                                            egui::Modifiers::NONE,
                                                            egui::Key::Escape,
                                                        )
                                                    })
                                                {
                                                    ui_st.range_drafts.remove(&(bi, ri));
                                                    te_resp.surrender_focus();
                                                } else if is_modified
                                                    && is_valid
                                                    && ui_kit::text_edit_enter_submitted(ui, &te_resp)
                                                {
                                                    immediate_range_apply = Some(CfRangeEdit {
                                                        block_idx: bi,
                                                        rule_idx: ri,
                                                        sqref: edit_sqref.clone(),
                                                    });
                                                }
                                                if !is_valid {
                                                    ui.painter().rect_stroke(
                                                        te_resp.rect,
                                                        4.0,
                                                        Stroke::new(1.2_f32, pal.err_fg),
                                                        egui::StrokeKind::Inside,
                                                    );
                                                }
                                                if supports_stop {
                                                    let mut stop_v = rule.stop;
                                                    let cb = ui.checkbox(
                                                        &mut stop_v,
                                                        tr("命中即停", "Stop If True"),
                                                    );
                                                    if cb.changed() {
                                                        ui_st.selected = Some((bi, ri));
                                                        toggle_stop = Some((bi, ri, stop_v));
                                                    }
                                                }
                                            });
                                        } else {
                                            // 桌面 5 列对齐表行
                                            ui.horizontal_top(|ui| {
                                                ui.spacing_mut().item_spacing.x = col_gap;

                                                // 列 1：优先级编号 + 当前选区命中圆点
                                                let (pr, presp) = ui.allocate_exact_size(
                                                    Vec2::new(col_prio_w, 24.0),
                                                    Sense::click(),
                                                );
                                                if hits_sel {
                                                    ui.painter().circle_filled(
                                                        egui::pos2(pr.left() + 5.0, pr.center().y),
                                                        3.0,
                                                        pal.accent,
                                                    );
                                                }
                                                ui.painter().text(
                                                    egui::pos2(
                                                        pr.center().x + if hits_sel { 3.0 } else { 0.0 },
                                                        pr.center().y,
                                                    ),
                                                    Align2::CENTER_CENTER,
                                                    format!("{global_rank}"),
                                                    ui_kit::medium_in(ui.ctx(), ui_kit::T_SMALL),
                                                    if selected {
                                                        pal.brand_ink()
                                                    } else {
                                                        pal.text_weak
                                                    },
                                                );
                                                let presp = if hits_sel {
                                                    presp.on_hover_text(tr(
                                                        "此规则与当前选区相交",
                                                        "Applies to current selection",
                                                    ))
                                                } else {
                                                    presp
                                                };

                                                // 列 2：规则说明 + 副标题（完整换行，不截断）
                                                let txt_resp = ui
                                                    .allocate_ui_with_layout(
                                                        Vec2::new(col_rule_w, 0.0),
                                                        egui::Layout::top_down(egui::Align::LEFT),
                                                        |ui| {
                                                            ui.set_min_width(col_rule_w);
                                                            ui.set_max_width(col_rule_w);
                                                            ui.spacing_mut().item_spacing.y = 2.0;
                                                            let lbl = ui.add(
                                                                egui::Label::new(
                                                                    egui::RichText::new(&desc)
                                                                        .size(ui_kit::T_BODY)
                                                                        .color(pal.text),
                                                                )
                                                                .wrap()
                                                                .sense(Sense::click()),
                                                            );
                                                            if let Some(sub) = &subtitle {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        egui::RichText::new(sub)
                                                                            .size(10.0)
                                                                            .color(pal.text_weak),
                                                                    )
                                                                    .wrap(),
                                                                );
                                                            }
                                                            lbl
                                                        },
                                                    )
                                                    .inner;

                                                // 列 3：实时格式预览色块
                                                let (frect, fresp) = ui.allocate_exact_size(
                                                    Vec2::new(col_fmt_w, 24.0),
                                                    Sense::click(),
                                                );
                                                draw_cf_format_preview(
                                                    ui,
                                                    frect,
                                                    &rule.kind,
                                                    state.dxfs,
                                                    pal,
                                                );
                                                let fresp = fresp.on_hover_text(&fmt_tip);

                                                let click_band = presp.union(txt_resp).union(fresp);
                                                if click_band.hovered() {
                                                    ui.ctx().set_cursor_icon(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                }
                                                if click_band.double_clicked() {
                                                    ui_st.selected = Some((bi, ri));
                                                    edit_req = Some((bi, ri));
                                                } else if click_band.clicked() {
                                                    ui_st.selected = Some((bi, ri));
                                                }

                                                // 列 4：应用于区域输入框（回车即应用，支持一键填入当前选区）
                                                ui.allocate_ui_with_layout(
                                                    Vec2::new(col_range_w, 24.0),
                                                    egui::Layout::left_to_right(egui::Align::Center),
                                                    |ui| {
                                                        ui.spacing_mut().item_spacing.x = 4.0;
                                                        let show_sel_btn =
                                                            selected && !sel_sqref_text.is_empty();
                                                        let btn_reserve = if show_sel_btn {
                                                            if en { 44.0 } else { 42.0 }
                                                        } else {
                                                            0.0
                                                        };
                                                        let input_w = (col_range_w - btn_reserve)
                                                            .max(96.0);
                                                        let edit_id = egui::Id::new((
                                                            "cf_mgr_sqref",
                                                            state.sheet_id,
                                                            bi,
                                                            ri,
                                                        ));
                                                        let te_resp =
                                                            ui_kit::singleline_edit_with_id(
                                                                ui,
                                                                edit_id,
                                                                &mut edit_sqref,
                                                                |te| te.desired_width(input_w),
                                                            );
                                                        if te_resp.gained_focus()
                                                            || te_resp.clicked()
                                                        {
                                                            ui_st.selected = Some((bi, ri));
                                                        }
                                                        if te_resp.changed() {
                                                            if edit_sqref.trim() == base_sqref {
                                                                ui_st.range_drafts.remove(&(bi, ri));
                                                            } else {
                                                                ui_st.range_drafts.insert(
                                                                    (bi, ri),
                                                                    (
                                                                        base_sqref.clone(),
                                                                        edit_sqref.clone(),
                                                                    ),
                                                                );
                                                            }
                                                        }
                                                        if te_resp.has_focus()
                                                            && ui.input_mut(|i| {
                                                                i.consume_key(
                                                                    egui::Modifiers::NONE,
                                                                    egui::Key::Escape,
                                                                )
                                                            })
                                                        {
                                                            ui_st.range_drafts.remove(&(bi, ri));
                                                            te_resp.surrender_focus();
                                                        } else if is_modified
                                                            && is_valid
                                                            && ui_kit::text_edit_enter_submitted(
                                                                ui, &te_resp,
                                                            )
                                                        {
                                                            immediate_range_apply =
                                                                Some(CfRangeEdit {
                                                                    block_idx: bi,
                                                                    rule_idx: ri,
                                                                    sqref: edit_sqref.clone(),
                                                                });
                                                        }
                                                        if !is_valid {
                                                            ui.painter().rect_stroke(
                                                                te_resp.rect,
                                                                4.0,
                                                                Stroke::new(1.2_f32, pal.err_fg),
                                                                egui::StrokeKind::Inside,
                                                            );
                                                            let _ = te_resp.on_hover_text(tr(
                                                                "区域无效，请使用 A1:B10 或空格分隔多区域",
                                                                "Invalid range. Use A1:B10 or space-separated ranges.",
                                                            ));
                                                        } else if is_modified {
                                                            ui.painter().rect_stroke(
                                                                te_resp.rect,
                                                                4.0,
                                                                Stroke::new(1.2_f32, pal.accent),
                                                                egui::StrokeKind::Inside,
                                                            );
                                                            let _ = te_resp.on_hover_text(tr(
                                                                "按 Enter 应用修改，或按 Esc 还原",
                                                                "Press Enter to apply, or Esc to revert.",
                                                            ));
                                                        }
                                                        if show_sel_btn
                                                            && ui_kit::compact_button(
                                                                ui,
                                                                tr("选区", "Sel"),
                                                            )
                                                            .on_hover_text(if en {
                                                                format!(
                                                                    "Use current selection ({sel_sqref_text})"
                                                                )
                                                            } else {
                                                                format!(
                                                                    "填入当前选区（{sel_sqref_text}）"
                                                                )
                                                            })
                                                            .clicked()
                                                        {
                                                            if sel_sqref_text == base_sqref {
                                                                ui_st.range_drafts.remove(&(bi, ri));
                                                            } else {
                                                                ui_st.range_drafts.insert(
                                                                    (bi, ri),
                                                                    (
                                                                        base_sqref.clone(),
                                                                        sel_sqref_text.clone(),
                                                                    ),
                                                                );
                                                            }
                                                        }
                                                    },
                                                );

                                                // 列 5：命中即停（仅对支持短路的差异格式规则开放，视觉规则显示禁用横杠避免假开关）
                                                ui.allocate_ui_with_layout(
                                                    Vec2::new(col_stop_w, 24.0),
                                                    egui::Layout::centered_and_justified(
                                                        egui::Direction::LeftToRight,
                                                    ),
                                                    |ui| {
                                                        if supports_stop {
                                                            let mut stop_v = rule.stop;
                                                            let cb = ui
                                                                .checkbox(&mut stop_v, "")
                                                                .on_hover_text(tr(
                                                                    "如果此规则为真，则停止求值后续更低优先级规则",
                                                                    "Stop evaluating lower-priority rules if this rule matches",
                                                                ));
                                                            if cb.changed() {
                                                                ui_st.selected = Some((bi, ri));
                                                                toggle_stop =
                                                                    Some((bi, ri, stop_v));
                                                            }
                                                        } else {
                                                            let (nr, nresp) =
                                                                ui.allocate_exact_size(
                                                                    Vec2::new(20.0, 20.0),
                                                                    Sense::hover(),
                                                                );
                                                            ui.painter().text(
                                                                nr.center(),
                                                                Align2::CENTER_CENTER,
                                                                "—",
                                                                FontId::proportional(ui_kit::T_SMALL),
                                                                pal.text_muted,
                                                            );
                                                            let _ = nresp.on_hover_text(tr(
                                                                "色阶、数据条与图标集不参与「命中即停」短路",
                                                                "Color Scales, Data Bars, and Icon Sets do not support Stop If True",
                                                            ));
                                                        }
                                                    },
                                                );
                                            });
                                        }
                                    });

                                // 绘制整行 Fluent 选中/悬浮背景
                                let row_rect = row_resp.response.rect;
                                let hovered = row_resp.response.hovered();
                                if selected {
                                    let is_hc =
                                        pal.theme == crate::theme::AppTheme::HighContrast;
                                    let border = if is_hc {
                                        pal.accent
                                    } else {
                                        pal.accent_border()
                                    };
                                    let bar = Rect::from_min_max(
                                        egui::pos2(row_rect.left() + 2.0, row_rect.top() + 4.0),
                                        egui::pos2(row_rect.left() + 5.0, row_rect.bottom() - 4.0),
                                    );
                                    ui.painter().set(
                                        bg_shape,
                                        egui::Shape::Vec(vec![
                                            egui::Shape::rect_filled(
                                                row_rect.shrink(1.0),
                                                4.0,
                                                pal.accent_tint,
                                            ),
                                            egui::Shape::rect_stroke(
                                                row_rect.shrink(1.0),
                                                4.0,
                                                Stroke::new(1.0_f32, border),
                                                egui::StrokeKind::Inside,
                                            ),
                                            egui::Shape::rect_filled(bar, 1.5, pal.accent),
                                        ]),
                                    );
                                } else if hovered {
                                    ui.painter().set(
                                        bg_shape,
                                        egui::Shape::rect_filled(
                                            row_rect.shrink(1.0),
                                            4.0,
                                            pal.hover_on_page,
                                        ),
                                    );
                                } else if vis_idx % 2 == 1 {
                                    ui.painter().set(
                                        bg_shape,
                                        egui::Shape::rect_filled(
                                            row_rect,
                                            0.0,
                                            pal.surface_subtle().gamma_multiply(0.55),
                                        ),
                                    );
                                }
                            }
                        });
                });
        }

        // ---- 5. 底部汇总栏与批量应用/关闭按钮 ----
        let pending_count = ui_st.range_drafts.len();
        let invalid_draft_count = ui_st
            .range_drafts
            .values()
            .filter(|(_, draft)| sheetcore::cf::parse_sqref(draft).is_empty())
            .count();

        ui_kit::footer_split(
            ui,
            |ui| {
                if invalid_draft_count > 0 {
                    ui.label(
                        egui::RichText::new(if en {
                            format!("{invalid_draft_count} range edit(s) invalid — use A1:B10 format")
                        } else {
                            format!("有 {invalid_draft_count} 处应用区域无效，请使用 A1:B10 格式")
                        })
                        .size(ui_kit::T_SMALL)
                        .color(pal.err_fg),
                    );
                } else if pending_count > 0 {
                    ui.label(
                        egui::RichText::new(if en {
                            format!("{pending_count} pending range edit(s)")
                        } else {
                            format!("有 {pending_count} 处区域待应用")
                        })
                        .size(ui_kit::T_SMALL)
                        .color(pal.brand_ink()),
                    );
                } else if total_rules > 0 {
                    let summary = if compact {
                        if en {
                            format!("{total_rules} rule(s)")
                        } else {
                            format!("共 {total_rules} 条规则")
                        }
                    } else if en {
                        format!(
                            "{total_rules} rule(s) · {sel_hit_count} in selection · Double-click to edit"
                        )
                    } else {
                        format!(
                            "共 {total_rules} 条规则 · 选区命中 {sel_hit_count} 条 · 双击规则可编辑"
                        )
                    };
                    ui.label(
                        egui::RichText::new(summary)
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                }
            },
            |ui| {
                // right_to_left: 最右是「关闭」，其左是「应用」与「还原」
                if ui_kit::secondary_button(ui, tr("关闭", "Close")).clicked() {
                    open = false;
                }
                if pending_count > 0 {
                    ui.add_enabled_ui(invalid_draft_count == 0, |ui| {
                        if ui_kit::primary_button(ui, tr("应用", "Apply")).clicked() {
                            batch_apply_all = true;
                        }
                    });
                    if ui_kit::secondary_button(ui, tr("还原", "Revert")).clicked() {
                        revert_drafts = true;
                    }
                }
            },
        );
    });

    if revert_drafts {
        ui_st.range_drafts.clear();
    }
    if let Some(edit) = immediate_range_apply {
        ui_st.range_drafts.remove(&(edit.block_idx, edit.rule_idx));
        actions.push(CfManagerAction::ApplyRanges(vec![edit]));
    } else if batch_apply_all {
        let mut edits = Vec::new();
        for (&(bi, ri), (_, draft)) in &ui_st.range_drafts {
            if !sheetcore::cf::parse_sqref(draft).is_empty() {
                edits.push(CfRangeEdit {
                    block_idx: bi,
                    rule_idx: ri,
                    sqref: draft.clone(),
                });
            }
        }
        ui_st.range_drafts.clear();
        if !edits.is_empty() {
            actions.push(CfManagerAction::ApplyRanges(edits));
        }
    }

    if let Some(idx) = switch_sheet {
        actions.push(CfManagerAction::SwitchSheet(idx));
    }
    if want_new {
        actions.push(CfManagerAction::NewRule);
    }
    if want_clear_sel {
        actions.push(CfManagerAction::ClearSelection);
    }
    if want_clear_all {
        actions.push(CfManagerAction::ClearAll);
    }
    if let Some((block_idx, rule_idx)) = edit_req {
        actions.push(CfManagerAction::EditRule { block_idx, rule_idx });
    }
    if let Some((block_idx, rule_idx)) = dup {
        actions.push(CfManagerAction::DuplicateRule { block_idx, rule_idx });
    }
    if let Some((block_idx, rule_idx, stop)) = toggle_stop {
        actions.push(CfManagerAction::ToggleStop {
            block_idx,
            rule_idx,
            stop,
        });
    }
    if let Some((block_idx, rule_idx)) = del {
        actions.push(CfManagerAction::DeleteRule { block_idx, rule_idx });
    }
    if let Some((from, target)) = reorder_req {
        actions.push(CfManagerAction::ReorderRule { from, target });
    }
    if let Some(ranges) = goto_ranges {
        actions.push(CfManagerAction::GotoRanges(ranges));
    }

    if open {
        ctx.data_mut(|d| d.insert_temp(ui_state_id, ui_st));
    } else {
        ctx.data_mut(|d| d.remove::<CfMgrUiState>(ui_state_id));
    }
    *state.open = open;
    actions
}

// ============================================================================
// 2. Sort Expand-Warning Dialog
// ============================================================================

/// 排序提醒弹窗的动作结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SortWarnDialogAction {
    KeepOpen,
    Close,
    Apply,
}

/// 渲染「排序提醒」弹窗（扩展选定区域 vs 仅排序当前选区）。
pub(crate) fn show_sort_warn_dialog(
    ctx: &egui::Context,
    dlg: &mut SortWarnDlg,
) -> SortWarnDialogAction {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut run = false;
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        open = false;
    }
    let (er1, ec1, er2, ec2) = dlg.expanded_rect;
    let (cr1, cc1, cr2, cc2) = dlg.current_rect;
    let expand_range = format!("{}:{}", cell_name(er1, ec1), cell_name(er2, ec2));
    let cur_range = format!("{}:{}", cell_name(cr1, cc1), cell_name(cr2, cc2));
    let primary_lbl = if matches!(dlg.action, SortWarnAction::Multi { .. }) {
        tr("确定", "OK")
    } else {
        tr("排序", "Sort")
    };
    let win_w = if en { 476.0_f32 } else { 440.0_f32 };
    let pal = theme::palette();
    ui_kit::window(ctx, tr("排序提醒", "Sort Warning"), win_w)
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Info,
                tr("发现相邻数据列", "Adjacent data detected"),
                tr(
                    "在所选区域周围发现相邻数据。由于未选定这些数据，它们不会随当前选区一起重排。您希望如何操作？",
                    "Data next to your selection was found. Since you have not selected this data, it will not be sorted. What do you want to do?",
                ),
            );
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.radio_value(
                    &mut dlg.expand,
                    true,
                    if en {
                        format!("Expand the selection ({expand_range}, recommended)")
                    } else {
                        format!("扩展选定区域（{expand_range}，推荐：整行联动）")
                    },
                );
                ui.radio_value(
                    &mut dlg.expand,
                    false,
                    if en {
                        format!("Continue with the current selection ({cur_range} only)")
                    } else {
                        format!("以当前选定区域排序（仅 {cur_range}）")
                    },
                );
            });
            let (ok, cancel) = ui_kit::footer_ok_cancel(ui, primary_lbl, true, tr("取消", "Cancel"));
            if ok {
                run = true;
            }
            if cancel {
                open = false;
            }
        });
    if run {
        SortWarnDialogAction::Apply
    } else if open {
        SortWarnDialogAction::KeepOpen
    } else {
        SortWarnDialogAction::Close
    }
}

// ============================================================================
// 3. Multi-Level Sort & Text-to-Columns Dialog
// ============================================================================

/// 多级排序 / 分列弹窗的窄渲染上下文。
pub(crate) struct DataDialogCtx<'a> {
    pub(crate) dlg: &'a mut DataDlg,
    pub(crate) wb: &'a Workbook,
    pub(crate) sheet_idx: usize,
    pub(crate) sel: (u32, u32),
    pub(crate) sel_rect: (u32, u32, u32, u32),
}

/// 多级排序 / 分列弹窗返回的动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DataDialogAction {
    KeepOpen,
    Close,
    RunSort,
    RunSplit,
}

fn parse_cell_addr(s: &str) -> Option<(u32, u32)> {
    parse_a1_ref(s.trim().trim_start_matches('$').replace('$', "").as_str())
}

fn parse_col_modes_preview(s: &str) -> Option<Vec<sheetcore::data_tools::ColMode>> {
    if let Some(modes) = parse_col_modes(s) {
        return Some(modes);
    }
    use sheetcore::data_tools::ColMode;
    let mut out = Vec::new();
    for part in s.split([',', '，']).map(|x| x.trim()).filter(|x| !x.is_empty()) {
        out.push(match part.to_ascii_lowercase().as_str() {
            "general" | "常规" | "常规格式" => ColMode::General,
            "text" | "文本" => ColMode::Text,
            "date" | "日期" => ColMode::Date,
            "skip" | "跳过" | "不导入" => ColMode::Skip,
            _ => return None,
        });
    }
    if out.is_empty() { None } else { Some(out) }
}

/// 格式化排序列标题文本（若勾选包含标题且首行非空，则附加合并格归属标题）。
pub(crate) fn sort_column_label(
    wb: &Workbook,
    sheet_idx: usize,
    header_label_row: Option<u32>,
    col_idx: u32,
) -> String {
    let en = crate::i18n::is_en();
    if let Some(hr) = header_label_row {
        let sh = wb.sheet(sheet_idx);
        let (sr, sc) = sh
            .merges
            .iter()
            .find(|&&(mr1, mc1, mr2, mc2)| {
                hr >= mr1 && hr <= mr2 && col_idx >= mc1 && col_idx <= mc2
            })
            .map(|&(mr1, mc1, _, _)| (mr1, mc1))
            .unwrap_or((hr, col_idx));
        let name = wb.display_cell(sheet_idx, sr, sc);
        let name = name.trim();
        if name.is_empty() {
            if en {
                format!("Column {}", col_label(col_idx))
            } else {
                format!("{} 列", col_label(col_idx))
            }
        } else if en {
            format!("Column {} ({})", col_label(col_idx), name)
        } else {
            format!("{} 列（{}）", col_label(col_idx), name)
        }
    } else if en {
        format!("Column {}", col_label(col_idx))
    } else {
        format!("{} 列", col_label(col_idx))
    }
}

/// 渲染「多级排序」/「分列」弹窗并返回待派发动作。
pub(crate) fn show_data_dialog(
    ctx: &egui::Context,
    state: &mut DataDialogCtx<'_>,
) -> DataDialogAction {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut run = false;
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        open = false;
    }
    let title = if state.dlg.tab == 0 {
        tr("多级排序", "Custom Sort")
    } else {
        tr("分列", "Text to Columns")
    };
    let header_label_row = if state.dlg.tab == 0 && state.dlg.header {
        let sh = state.wb.sheet(state.sheet_idx);
        let rect = sheetcore::data_tools::record_move_bounds(sh, state.sel_rect)
            .unwrap_or(state.sel_rect);
        let skip = sheetcore::sort_filter::sort_header_rows(sh, rect);
        Some(rect.0.saturating_add(skip.saturating_sub(1)))
    } else {
        None
    };

    let win_w = if en { 504.0_f32 } else { 456.0_f32 };
    let pal = theme::palette();
    ui_kit::window(ctx, title, win_w)
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            let dlg = &mut *state.dlg;
            if dlg.tab == 0 {
                ui_kit::dialog_card_frame(pal)
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.checkbox(&mut dlg.header, tr("数据包含标题", "My data has headers"));
                        ui.checkbox(
                            &mut dlg.sort_by_row,
                            tr(
                                "按行排序（以光标所在行为关键字，重排各列）",
                                "Sort left to right (use the active row as the sort key)",
                            ),
                        );
                    });
                ui.label(
                    egui::RichText::new(tr(
                        "排序优先级（从上到下）：",
                        "Sort priority from top to bottom (use arrows to reorder):",
                    ))
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
                );
                let mut up: Option<usize> = None;
                let mut down: Option<usize> = None;
                let ord_w = if en { 104.0_f32 } else { 76.0_f32 };
                ui_kit::dialog_list_frame(pal)
                    .inner_margin(egui::Margin::same(6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui_kit::style_list_scrollbar(ui);
                        egui::ScrollArea::vertical()
                            .id_salt("sort_keys_scroll")
                            .max_height(210.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 4.0;
                                for i in 0..dlg.keys.len() {
                                    let (c, asc, on) = &mut dlg.keys[i];
                                    let cid = *c;
                                    let mut is_on = *on;
                                    let mut is_asc = *asc;
                                    let col_text = sort_column_label(
                                        state.wb,
                                        state.sheet_idx,
                                        header_label_row,
                                        cid,
                                    );
                                    ui.horizontal(|ui| {
                                        ui.checkbox(&mut is_on, col_text);
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.add_enabled_ui(
                                                    is_on && i + 1 < dlg.keys.len(),
                                                    |ui| {
                                                        if ui_kit::compact_button(ui, "↓").clicked() {
                                                            down = Some(i);
                                                        }
                                                    },
                                                );
                                                ui.add_enabled_ui(is_on && i > 0, |ui| {
                                                    if ui_kit::compact_button(ui, "↑").clicked() {
                                                        up = Some(i);
                                                    }
                                                });
                                                ui_kit::combo_box(
                                                    ui,
                                                    ("ord", cid),
                                                    &mut is_asc,
                                                    &[
                                                        (true, tr("升序", "Ascending")),
                                                        (false, tr("降序", "Descending")),
                                                    ],
                                                    ord_w,
                                                );
                                            },
                                        );
                                    });
                                    dlg.keys[i] = (cid, is_asc, is_on);
                                }
                            });
                    });
                if let Some(i) = up {
                    dlg.keys.swap(i, i - 1);
                }
                if let Some(i) = down {
                    dlg.keys.swap(i, i + 1);
                }
                ui_kit::dialog_card_frame(pal)
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(tr("排序依据", "Sort On"))
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                            );
                            let sort_mode_label = match dlg.sort_mode {
                                1 => tr("中文拼音", "Chinese Pinyin"),
                                2 => tr("自定义序列", "Custom List"),
                                3 => tr("中文笔画", "Chinese Stroke"),
                                4 => tr("按填充色", "Cell Color"),
                                5 => tr("按字体色", "Font Color"),
                                6 => tr("按单元格图标", "Cell Icon"),
                                _ => tr("字典序", "Values (A-Z)"),
                            };
                            let mode_w = if en { 142.0_f32 } else { 116.0_f32 };
                            let mode_row_w = if en { 130.0_f32 } else { 104.0_f32 };
                            let _ = ui_kit::combo_box_custom(ui, "sortmode", sort_mode_label, mode_w, |ui, close| {
                                for (val, lbl, tip) in [
                                    (0u8, tr("字典序", "Values (A-Z)"), None),
                                    (1, tr("中文拼音", "Chinese Pinyin"), None),
                                    (2, tr("自定义序列", "Custom List"), None),
                                    (
                                        3,
                                        tr("中文笔画", "Chinese Stroke"),
                                        Some(tr(
                                            "按汉字笔画数顺序排列；未收录字符自动按拼音排序",
                                            "Sort by Chinese character stroke count; unlisted characters fall back to Pinyin.",
                                        )),
                                    ),
                                    (4, tr("按填充色", "Cell Color"), None),
                                    (5, tr("按字体色", "Font Color"), None),
                                    (6, tr("按单元格图标", "Cell Icon"), None),
                                ] {
                                    let mut row = ui_kit::combo_option_row(ui, lbl, dlg.sort_mode == val, mode_row_w);
                                    if let Some(t) = tip {
                                        row = row.on_hover_text(t);
                                    }
                                    if row.clicked() {
                                        dlg.sort_mode = val;
                                        *close = true;
                                    }
                                }
                            });
                            ui.add_space(6.0);
                            ui.checkbox(&mut dlg.case_sensitive, tr("区分大小写", "Case sensitive"));
                        });
                        if dlg.sort_mode == 2 {
                            ui.horizontal(|ui| {
                                ui.label(tr("序列", "Order"));
                                let r = ui_kit::singleline_edit(ui, &mut dlg.custom, |te| {
                                    te.desired_width(220.0)
                                        .hint_text(tr("高,中,低", "High,Medium,Low"))
                                });
                                ui_kit::autofocus(ui, &r);
                            });
                            ui.label(
                                egui::RichText::new(tr(
                                    "按自定义序列顺序排列，其余项排在末尾",
                                    "Items in the list sort in the entered order; other values follow after.",
                                ))
                                .size(ui_kit::T_SMALL)
                                .color(pal.text_weak),
                            );
                        } else if dlg.sort_mode == 6 {
                            let rect = state.sel_rect;
                            let mut choices = BTreeSet::new();
                            let cf = &state.wb.sheet(state.sheet_idx).cf;
                            for block in &cf.blocks {
                                if !block.ranges.iter().any(|&(r1, c1, r2, c2)| {
                                    r1 <= rect.2 && r2 >= rect.0 && c1 <= rect.3 && c2 >= rect.1
                                }) {
                                    continue;
                                }
                                for rule in &block.rules {
                                    if let sheetcore::cf::CfKind::IconSet { set, .. } = &rule.kind
                                        && let Some((_, levels)) = sheetcore::cf::IconMark::from_set(set)
                                    {
                                        choices.extend((0..levels).map(|i| (set.clone(), i)));
                                    }
                                }
                            }
                            if choices.is_empty() {
                                ui.label(
                                    egui::RichText::new(tr(
                                        "选区没有条件格式图标",
                                        "No conditional formatting icons in the selection.",
                                    ))
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                                );
                            } else {
                                if dlg.sort_icon.as_ref().is_none_or(|v| !choices.contains(v)) {
                                    dlg.sort_icon = choices.first().cloned();
                                }
                                ui.horizontal_wrapped(|ui| {
                                    for (set, level) in choices {
                                        let (style, levels) =
                                            sheetcore::cf::IconMark::from_set(&set).unwrap();
                                        let mark = sheetcore::cf::IconMark {
                                            style,
                                            levels,
                                            idx: level,
                                            show_value: true,
                                            rule: (0, 0),
                                        };
                                        let active = dlg.sort_icon.as_ref() == Some(&(set.clone(), level));
                                        let tip = if en {
                                            format!(
                                                "{} · Level {}",
                                                crate::wps_menus::cf_icon_set_label(&set),
                                                level + 1
                                            )
                                        } else {
                                            format!(
                                                "{} · 第 {} 档",
                                                crate::wps_menus::cf_icon_set_label(&set),
                                                level + 1
                                            )
                                        };
                                        let button = ui_kit::icon_option(ui, [27., 25.], active, &tip);
                                        icons::draw_icon(ui.painter(), button.rect, &mark);
                                        if button.clicked() {
                                            dlg.sort_icon = Some((set, level));
                                        }
                                    }
                                });
                            }
                        } else if matches!(dlg.sort_mode, 4 | 5) {
                            let primary_col = dlg
                                .keys
                                .iter()
                                .find(|(_, _, on)| *on)
                                .map(|(c, _, _)| *c)
                                .unwrap_or(state.sel.1);
                            let (r1, _, r2, _) = state.sel_rect;
                            let mut meta = sheetcore::sort_filter::collect_column_dates_and_colors(
                                state.wb.sheet(state.sheet_idx),
                                &state.wb.styles,
                                state.wb.date_system,
                                (r1, primary_col, r2.min(r1 + 5_000), primary_col),
                                primary_col,
                            );
                            let cf = &state.wb.sheet(state.sheet_idx).cf;
                            for dxf in &cf.dxfs {
                                if let Some(fill) = dxf.fill && !meta.fill_colors.contains(&Some(fill)) {
                                    meta.fill_colors.push(Some(fill));
                                }
                                if let Some(color) = dxf.color && !meta.font_colors.contains(&color) {
                                    meta.font_colors.push(color);
                                }
                            }
                            ui.horizontal_wrapped(|ui| {
                                ui.label(if dlg.sort_mode == 4 {
                                    tr("排序填充色", "Sort Fill Color")
                                } else {
                                    tr("排序字体色", "Sort Font Color")
                                });
                                let mut custom = dlg.sort_color_rgb.unwrap_or([255; 3]);
                                if ui_kit::color_swatch_picker(
                                    ui,
                                    ("sort_color_picker", dlg.sort_mode),
                                    &mut custom,
                                    tr("指定颜色", "Pick color"),
                                ) {
                                    dlg.sort_color_rgb = Some(custom);
                                }
                                if dlg.sort_mode == 4 {
                                    for &fill in &meta.fill_colors {
                                        let active = dlg.sort_color_rgb == fill;
                                        let (sw, resp) = ui.allocate_exact_size(
                                            egui::vec2(20.0, 18.0),
                                            egui::Sense::click(),
                                        );
                                        let bg = fill
                                            .map(|[r, g, b]| Color32::from_rgb(r, g, b))
                                            .unwrap_or(pal.card_bg);
                                        ui.painter().rect_filled(sw, 2.0, bg);
                                        ui.painter().rect_stroke(
                                            sw,
                                            2.0,
                                            Stroke::new(
                                                if active { 2.0_f32 } else { 1.0_f32 },
                                                if active { pal.accent } else { pal.card_border },
                                            ),
                                            egui::StrokeKind::Inside,
                                        );
                                        if resp.clicked() {
                                            dlg.sort_color_rgb = fill;
                                        }
                                    }
                                } else {
                                    for &fc in &meta.font_colors {
                                        let active = dlg.sort_color_rgb == Some(fc);
                                        let (sw, resp) = ui.allocate_exact_size(
                                            egui::vec2(20.0, 18.0),
                                            egui::Sense::click(),
                                        );
                                        let fg = Color32::from_rgb(fc[0], fc[1], fc[2]);
                                        // 根据字体色亮度自动选择对比衬底，防止白字在浅底或黑字在深底隐身
                                        let swatch_bg = if crate::theme::relative_luminance(fg) > 0.42 {
                                            Color32::from_rgb(24, 28, 36)
                                        } else {
                                            Color32::WHITE
                                        };
                                        ui.painter().rect_filled(sw, 2.0, swatch_bg);
                                        ui.painter().text(
                                            sw.center(),
                                            Align2::CENTER_CENTER,
                                            "A",
                                            FontId::proportional(11.0),
                                            fg,
                                        );
                                        ui.painter().rect_stroke(
                                            sw,
                                            2.0,
                                            Stroke::new(
                                                if active { 2.0_f32 } else { 1.0_f32 },
                                                if active { pal.accent } else { pal.card_border },
                                            ),
                                            egui::StrokeKind::Inside,
                                        );
                                        if resp.clicked() {
                                            dlg.sort_color_rgb = Some(fc);
                                        }
                                    }
                                }
                            });
                        }
                    });
            } else {
                if let Some(fixed) = ui_kit::dialog_segmented_pills(
                    ui,
                    Some(dlg.split_fixed),
                    &[
                        (false, tr("按分隔符", "Delimited")),
                        (true, tr("按固定宽度", "Fixed width")),
                    ],
                ) {
                    dlg.split_fixed = fixed;
                }
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    if dlg.split_fixed {
                        ui.horizontal(|ui| {
                            ui.label(tr("每列字符数", "Column widths"));
                            let r = ui_kit::singleline_edit(ui, &mut dlg.widths, |te| {
                                te.desired_width(160.0).hint_text("10,20,15")
                            });
                            ui_kit::autofocus(ui, &r);
                        });
                        ui.label(
                            egui::RichText::new(tr(
                                "从左起按指定字符宽度拆分，剩余内容保留在最后一列",
                                "Split from the left by character counts; remaining text stays in the last column.",
                            ))
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                        );
                    } else {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(tr("主分隔符", "Delimiter"));
                            let r = ui_kit::singleline_edit(ui, &mut dlg.delim, |te| {
                                te.desired_width(48.0)
                            });
                            ui_kit::autofocus(ui, &r);
                            ui.label(tr("附加分隔符", "Extra delimiters"));
                            let _ = ui_kit::singleline_edit(ui, &mut dlg.extra_delims, |te| {
                                te.desired_width(if en { 104.0_f32 } else { 90.0_f32 })
                                    .hint_text(tr("如 ;|空格", "e.g. ;| or space"))
                            });
                        });
                        ui.horizontal_wrapped(|ui| {
                            for (lbl, ch) in [
                                (tr("制表符", "Tab"), '\t'),
                                (tr("分号", "Semicolon"), ';'),
                                (tr("逗号", "Comma"), ','),
                                (tr("空格", "Space"), ' '),
                            ] {
                                let mut on =
                                    dlg.delim.contains(ch) || dlg.extra_delims.contains(ch);
                                if ui.checkbox(&mut on, lbl).changed() {
                                    if on {
                                        if !dlg.delim.contains(ch) && !dlg.extra_delims.contains(ch) {
                                            if dlg.delim.is_empty() {
                                                dlg.delim.push(ch);
                                            } else {
                                                dlg.extra_delims.push(ch);
                                            }
                                        }
                                    } else {
                                        dlg.delim.retain(|c| c != ch);
                                        dlg.extra_delims.retain(|c| c != ch);
                                        if dlg.delim.is_empty() {
                                            if let Some(first) = dlg.extra_delims.chars().next() {
                                                dlg.delim.push(first);
                                                dlg.extra_delims.remove(0);
                                            }
                                        }
                                    }
                                }
                            }
                        });
                        ui.checkbox(
                            &mut dlg.quote,
                            tr(
                                "忽略引号内的分隔符（\"\" 表示转义引号）",
                                "Ignore delimiters inside quotes (\"\" escapes a quote)",
                            ),
                        );
                        ui.checkbox(
                            &mut dlg.merge_consecutive,
                            tr(
                                "连续分隔符视为单个处理",
                                "Treat consecutive delimiters as one",
                            ),
                        );
                    }
                });
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui.horizontal_wrapped(|ui| {
                        ui.label(tr("目标区域", "Destination"));
                        let _ = ui_kit::singleline_edit(ui, &mut dlg.destination, |te| {
                            te.desired_width(if en { 104.0_f32 } else { 90.0_f32 })
                                .hint_text(tr("留空=原位", "Blank = in place"))
                        });
                        ui.label(tr("列格式", "Column formats"));
                        let _ = ui_kit::singleline_edit(ui, &mut dlg.col_modes, |te| {
                            te.desired_width(if en { 154.0_f32 } else { 140.0_f32 })
                                .hint_text(tr("常规,文本,日期,跳过", "General,Text,Date,Skip"))
                        });
                    });
                    ui.label(
                        egui::RichText::new(tr(
                            "按列依次指定格式：常规 / 文本 / 日期 / 跳过（跳过列不导入）",
                            "Left-to-right formats: General / Text / Date / Skip (Skip omits the column).",
                        ))
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                    ui.checkbox(
                        &mut dlg.detect_types,
                        tr(
                            "识别数字/日期（前导零保留为文本）",
                            "Detect numbers & dates (preserve leading zeros as text)",
                        ),
                    );
                });
                let (r1, c1, _, _) = state.sel_rect;
                let sample = state.wb.display_cell(state.sheet_idx, r1, c1);
                let has_delim = !dlg.delim.is_empty() || !dlg.extra_delims.is_empty();
                if !dlg.split_fixed && !has_delim {
                    ui_kit::state_banner(
                        ui,
                        ui_kit::StateKind::Warn,
                        tr("请至少勾选或输入一个分隔符。", "Select or enter at least one delimiter."),
                        "",
                    );
                } else if !sample.is_empty() {
                    let fixed = if dlg.split_fixed {
                        sheetcore::data_tools::parse_fixed_widths(&dlg.widths)
                    } else {
                        None
                    };
                    let opts = sheetcore::data_tools::SplitOpts {
                        delim: dlg.delim.chars().next().unwrap_or(','),
                        extra_delims: dlg.extra_delims.chars().collect(),
                        destination: parse_cell_addr(dlg.destination.trim()),
                        merge_consecutive: dlg.merge_consecutive && fixed.is_none(),
                        quote: dlg.quote && fixed.is_none(),
                        detect_types: dlg.detect_types,
                        date_system: state.wb.date_system,
                        fixed_widths: fixed,
                        col_modes: parse_col_modes_preview(&dlg.col_modes),
                    };
                    let fields = sheetcore::data_tools::split_fields(&sample, &opts);
                    egui::Frame::NONE
                        .fill(pal.page_bg)
                        .stroke(Stroke::new(1.0_f32, pal.card_border))
                        .corner_radius(5.0)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(if en {
                                        format!("Preview: {} → {}", sample, fields.join(" | "))
                                    } else {
                                        format!("分列预览：{} → {}", sample, fields.join(" | "))
                                    })
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                                )
                                .wrap(),
                            );
                        });
                }
            }
            let can_run = dlg.tab == 0
                || dlg.split_fixed
                || !dlg.delim.is_empty()
                || !dlg.extra_delims.is_empty();
            let ok_lbl = if dlg.tab == 0 {
                tr("执行", "OK")
            } else {
                tr("执行", "Finish")
            };
            let (ok, cancel) = ui_kit::footer_ok_cancel(ui, ok_lbl, can_run, tr("取消", "Cancel"));
            if ok {
                run = true;
            }
            if cancel {
                open = false;
            }
        });

    if run {
        if state.dlg.tab == 0 {
            DataDialogAction::RunSort
        } else {
            DataDialogAction::RunSplit
        }
    } else if open {
        DataDialogAction::KeepOpen
    } else {
        DataDialogAction::Close
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::{Cell, Value};

    #[test]
    fn format_cf_ranges_and_sort_column_labels_respect_merges() {
        assert_eq!(format_cf_block_ranges(&[(0, 0, 9, 1), (2, 3, 4, 3)]), "A1:B10 D3:D5");

        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("销售额".into()),
                formula: None,
            },
        );
        wb.sheet_mut(0).merges.push((0, 0, 0, 1));
        assert_eq!(sort_column_label(&wb, 0, Some(0), 0), "A 列（销售额）");
        assert_eq!(sort_column_label(&wb, 0, Some(0), 1), "B 列（销售额）");
        assert_eq!(sort_column_label(&wb, 0, Some(0), 2), "C 列");
        assert_eq!(sort_column_label(&wb, 0, None, 0), "A 列");
    }

    #[test]
    fn sort_warn_and_data_dialog_handle_escape_and_render_cleanly() {
        let ctx = egui::Context::default();
        let mut warn = SortWarnDlg {
            owner: (1, 1),
            current_rect: (0, 0, 4, 0),
            expanded_rect: (0, 0, 4, 2),
            expand: true,
            action: SortWarnAction::Quick { col: 0, asc: true },
        };
        let esc_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1024.0, 768.0),
            )),
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let mut out = SortWarnDialogAction::KeepOpen;
        let _ = ctx.run(esc_input.clone(), |ctx| {
            out = show_sort_warn_dialog(ctx, &mut warn);
        });
        assert_eq!(out, SortWarnDialogAction::Close);

        let wb = Workbook::new_blank();
        let mut dlg = DataDlg {
            tab: 1,
            keys: vec![(0, true, true)],
            header: true,
            case_sensitive: false,
            sort_mode: 0,
            custom: String::new(),
            sort_by_row: false,
            sort_color_rgb: None,
            sort_icon: None,
            delim: ",".into(),
            extra_delims: String::new(),
            quote: true,
            merge_consecutive: false,
            detect_types: true,
            split_fixed: false,
            widths: String::new(),
            destination: String::new(),
            col_modes: String::new(),
        };
        let mut data_out = DataDialogAction::KeepOpen;
        let _ = ctx.run(esc_input, |ctx| {
            data_out = show_data_dialog(
                ctx,
                &mut DataDialogCtx {
                    dlg: &mut dlg,
                    wb: &wb,
                    sheet_idx: 0,
                    sel: (0, 0),
                    sel_rect: (0, 0, 3, 1),
                },
            );
        });
        assert_eq!(data_out, DataDialogAction::Close);
    }

    #[test]
    fn cf_manager_pure_ops_reorder_duplicate_delete_and_split_multi_rule_blocks() {
        use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, CfSheet, Cfvo, Dxf};

        let mut cf = CfSheet {
            dxfs: vec![
                Dxf {
                    fill: Some([255, 199, 206]),
                    color: Some([156, 0, 6]),
                    bold: true,
                    ..Default::default()
                },
                Dxf {
                    fill: Some([198, 239, 206]),
                    color: Some([0, 97, 0]),
                    ..Default::default()
                },
            ],
            blocks: vec![
                // 共享块的 2 条规则与块 1 的优先级交错：p=1 与 p=3
                CfBlock {
                    ranges: vec![(0, 0, 9, 0)],
                    rules: vec![
                        CfRule {
                            kind: CfKind::CellIs {
                                op: CfOp::Greater,
                                a: "100".into(),
                                b: String::new(),
                                dxf: 0,
                            },
                            stop: true,
                            priority: 1,
                        },
                        CfRule {
                            kind: CfKind::CellIs {
                                op: CfOp::Less,
                                a: "0".into(),
                                b: String::new(),
                                dxf: 1,
                            },
                            stop: false,
                            priority: 3,
                        },
                    ],
                    pivot: false,
                },
                CfBlock {
                    ranges: vec![(0, 0, 9, 2), (0, 4, 4, 4)],
                    rules: vec![CfRule {
                        kind: CfKind::bar_default([99, 142, 198], Cfvo::min(), Cfvo::max()),
                        stop: false,
                        priority: 2,
                    }],
                    pivot: false,
                },
            ],
            unknown_ext: false,
            dxf_unsupported: false,
        };

        // 1. 排序必须严格按 (priority, bi, ri) 匹配核心求值顺序
        assert_eq!(cf_sorted_rule_entries(&cf.blocks), vec![(0, 0), (1, 0), (0, 1)]);
        assert!(cf_block_intersects_selection(&cf.blocks[1], &[(2, 4, 3, 4)]));
        assert!(!cf_block_intersects_selection(&cf.blocks[0], &[(2, 4, 3, 4)]));

        // 2. 跨块调序：将 (0,1) [p=3] 移到 (1,0) [p=2] 之前
        let moved = reorder_cf_rule_in_sheet(&mut cf, (0, 1), (1, 0));
        assert_eq!(moved, Some((0, 1)));
        assert_eq!(cf.blocks[0].rules.len(), 2, "同块双规则应保留共享块结构");
        assert_eq!(cf.blocks[0].rules[0].priority, 1);
        assert_eq!(cf.blocks[0].rules[1].priority, 2);
        assert_eq!(cf.blocks[1].rules[0].priority, 3);

        // 3. 同块内调序：将 (0,1) [< 0] 移到 (0,0) [> 100] 之前
        let moved_intra = reorder_cf_rule_in_sheet(&mut cf, (0, 1), (0, 0));
        assert_eq!(moved_intra, Some((0, 0)));
        assert!(matches!(
            cf.blocks[0].rules[0].kind,
            CfKind::CellIs { op: CfOp::Less, .. }
        ));
        assert!(matches!(
            cf.blocks[0].rules[1].kind,
            CfKind::CellIs { op: CfOp::Greater, .. }
        ));

        // 4. 复制规则：新规则紧随源规则之后且继承全部属性
        let dup_pos = duplicate_cf_rule_in_sheet(&mut cf, 0, 0).expect("duplicate should succeed");
        let all_after_dup = cf_sorted_rule_entries(&cf.blocks);
        assert_eq!(all_after_dup.len(), 4);
        assert_eq!(all_after_dup[1], dup_pos);
        assert_eq!(
            cf.blocks[dup_pos.0].rules[dup_pos.1].kind,
            cf.blocks[0].rules[0].kind
        );

        // 5. 多规则共享块中修改单条规则区域：无变化返回 false，有效修改仅拆分目标规则不污染同块另一条
        let (noop, _) = apply_cf_rule_ranges_in_sheet(&mut cf, &[(0, 0, vec![(0, 0, 9, 0)])]);
        assert!(!noop);
        let (changed, split_pos) =
            apply_cf_rule_ranges_in_sheet(&mut cf, &[(0, 0, vec![(0, 1, 4, 1)])]);
        assert!(changed);
        let (sbi, sri) = split_pos.expect("split rule position");
        assert_eq!(cf.blocks[sbi].ranges, vec![(0, 1, 4, 1)]);
        // 原本同块中的 `Greater 100` 仍保持在原区域 A1:A10
        let gt_block = cf
            .blocks
            .iter()
            .find(|b| {
                b.rules
                    .iter()
                    .any(|r| matches!(r.kind, CfKind::CellIs { op: CfOp::Greater, .. }))
            })
            .expect("sibling Greater rule should remain");
        assert_eq!(gt_block.ranges, vec![(0, 0, 9, 0)]);

        // 6. 删除规则保留剩余相对顺序并自动清理空块
        let before_count = cf_sorted_rule_entries(&cf.blocks).len();
        let next_sel = delete_cf_rule_in_sheet(&mut cf, sbi, sri).expect("delete succeeds");
        assert!(next_sel.is_some());
        assert_eq!(cf_sorted_rule_entries(&cf.blocks).len(), before_count - 1);
        assert!(cf.blocks.iter().all(|b| !b.rules.is_empty()));
    }
}
