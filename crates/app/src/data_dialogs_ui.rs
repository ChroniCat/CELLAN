//! 数据工具与条件格式规则管理弹窗（条件格式管理器 / 排序提醒 / 多级排序与分列）。
//!
//! 本模块采用纯 `Ctx -> Vec<Action>` 动作返回模式，生产代码严禁出现应用外壳类型，
//! 不直接写回工作簿或撤销栈，所有规则/排序/分列执行均由宿主按返回动作派发。

use std::collections::{BTreeMap, BTreeSet};

use eframe::egui::{self, Align2, Color32, FontId, Rect, Sense, Stroke, Vec2};
use sheetcore::model::{Workbook, cell_name, col_label};

use crate::ui_kit::PickField;
use crate::{DataDlg, SortWarnAction, SortWarnDlg, icons, theme, ui_kit};

// ============================================================================
// 1. Conditional Formatting Manager Dialog
// ============================================================================

/// 工作表摘要信息（用于规则管理器顶部的「显示规则范围」跨表切换）。
/// 条件格式规则管理器的最小只读视图与开关。
pub(crate) struct CfManagerCtx<'a> {
    /// 新建/编辑规则框正开着：它按规则位置记录目标，管理器此时须锁住。
    pub(crate) rule_dlg_open: bool,
    pub(crate) open: &'a mut bool,
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) doc_gen: u64,
    pub(crate) sheet_id: u64,
    pub(crate) sheet_idx: usize,
    pub(crate) sheet_name: &'a str,
    pub(crate) all_sheets: &'a [sheetcore::Sheet],
    pub(crate) sel_rects: &'a [(u32, u32, u32, u32)],
    pub(crate) blocks: &'a [sheetcore::cf::CfBlock],
    pub(crate) dxfs: &'a [sheetcore::cf::Dxf],
    pub(crate) unknown_ext: bool,
    pub(crate) dxf_unsupported: bool,
}

/// 单条（或并集分组）规则的应用区域修改意图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CfRangeEdit {
    pub(crate) members: Vec<(usize, usize)>,
    pub(crate) sqref: String,
}

/// 条件格式规则管理器向宿主返回的动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CfManagerAction {
    SwitchSheet(usize),
    NewRule,
    ClearSelection,
    ClearAll,
    EditRule { members: Vec<(usize, usize)> },
    DuplicateRule { members: Vec<(usize, usize)> },
    ToggleStop { members: Vec<(usize, usize)>, stop: bool },
    ApplyRanges(Vec<CfRangeEdit>),
    DeleteRule { members: Vec<(usize, usize)> },
    ReorderRule {
        from: Vec<(usize, usize)>,
        target: Vec<(usize, usize)>,
        move_up: bool,
    },
    GotoRanges(Vec<(u32, u32, u32, u32)>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CfMgrScope {
    CurrentSheet,
    CurrentSelection,
}

/// Positions alone identify neither a rule nor all the pieces of a union.
/// Capture only the members actually being edited, including their resolved
/// differential styles. An unrelated workbook edit can then leave a draft live.
#[derive(Clone, Debug)]
pub(crate) struct CfDraftSource {
    document: u64,
    sheet: u64,
    members: Vec<CfDraftMember>,
}

#[derive(Clone, Debug)]
struct CfDraftMember {
    position: (usize, usize),
    ranges: Vec<(u32, u32, u32, u32)>,
    pivot: bool,
    rule: sheetcore::cf::CfRule,
    style: Option<sheetcore::cf::Dxf>,
}

impl CfDraftSource {
    pub(crate) fn capture(
        document: u64, sheet: u64,
        blocks: &[sheetcore::cf::CfBlock], dxfs: &[sheetcore::cf::Dxf],
        positions: &[(usize, usize)],
    ) -> Self {
        let members = positions.iter().filter_map(|&(bi, ri)| {
            let block = blocks.get(bi)?;
            let rule = block.rules.get(ri)?;
            Some(CfDraftMember {
                position: (bi, ri),
                ranges: block.ranges.clone(),
                pivot: block.pivot,
                rule: rule.clone(),
                style: rule.kind.dxf_id().and_then(|id| dxfs.get(id)).cloned(),
            })
        }).collect();
        Self { document, sheet, members }
    }

    pub(crate) fn matches(
        &self, document: u64, sheet: u64,
        blocks: &[sheetcore::cf::CfBlock], dxfs: &[sheetcore::cf::Dxf],
        positions: &[(usize, usize)],
    ) -> bool {
        self.document == document && self.sheet == sheet
            && !positions.is_empty() && positions.len() == self.members.len()
            && self.members.iter().zip(positions).all(|(old, &(bi, ri))| {
                old.position == (bi, ri) && blocks.get(bi).is_some_and(|b| {
                    b.ranges == old.ranges && b.pivot == old.pivot
                        && b.rules.get(ri) == Some(&old.rule)
                        && old.rule.kind.dxf_id().and_then(|id| dxfs.get(id)) == old.style.as_ref()
                })
            })
    }
}

#[derive(Clone, Debug)]
struct CfMgrUiState {
    scope: CfMgrScope,
    search: String,
    selected: Option<(usize, usize)>,
    /// The host can move the selection between frames. Reveal its filtered row once.
    reveal_pending: bool,
    checked: Option<(u64, u64, u64)>,
    /// Keyed by group `primary = (block_idx, rule_idx)` -> `(original members, draft_sqref)`
    range_drafts: BTreeMap<(usize, usize), (std::sync::Arc<CfDraftSource>, String)>,
    /// Active inline range editor for a multi-range union chip strip (keyed by group `primary`)
    editing_range_for: Option<(usize, usize)>,
    /// One-shot focus request applied on the exact frame the inline range editor mounts
    focus_range_edit: Option<(usize, usize)>,
}

impl Default for CfMgrUiState {
    fn default() -> Self {
        Self {
            scope: CfMgrScope::CurrentSheet,
            search: String::new(),
            selected: None,
            reveal_pending: false,
            range_drafts: BTreeMap::new(),
            checked: None,
            editing_range_for: None,
            focus_range_edit: None,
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
        st.reveal_pending = selected.is_some();
        st.range_drafts.clear();
        st.editing_range_for = None;
        st.focus_range_edit = None;
    });
}

/// Only discard the drafts accepted by the current command. The remaining
/// members are revalidated against the next model revision before use.
pub(crate) fn cf_ranges_applied(
    ctx: &egui::Context, sheet: u64, selected: Option<(usize, usize)>, edits: &[CfRangeEdit],
) {
    ctx.data_mut(|d| {
        let st = d.get_temp_mut_or_default::<CfMgrUiState>(cf_mgr_ui_state_id(sheet));
        st.selected = selected;
        st.reveal_pending = selected.is_some();
        for primary in edits.iter().filter_map(|e| e.members.first()) {
            st.range_drafts.remove(primary);
        }
    });
}

/// 格式化条件格式规则块的 OOXML 规范应用区域文本（如 `"A1:B10 D1:D5"`）。
pub(crate) fn format_cf_block_ranges(ranges: &[(u32, u32, u32, u32)]) -> String {
    ranges
        .iter()
        .map(|(r1, c1, r2, c2)| format!("{}{}:{}{}", col_label(*c1), r1 + 1, col_label(*c2), r2 + 1))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 规范化单个矩形并格式化为人类友好标签（单格 `A5`、整列 `A:A`、整行 `2:5`、常规 `A1:A7`）。
pub(crate) fn format_single_cf_range(rect: (u32, u32, u32, u32)) -> String {
    const MAX_ROW: u32 = 1_048_575;
    const MAX_COL: u32 = 16_383;
    let (r1, c1, r2, c2) = (
        rect.0.min(rect.2),
        rect.1.min(rect.3),
        rect.0.max(rect.2),
        rect.1.max(rect.3),
    );
    if r1 == 0 && r2 >= MAX_ROW && !(c1 == 0 && c2 >= MAX_COL) {
        format!("{}:{}", col_label(c1), col_label(c2))
    } else if c1 == 0 && c2 >= MAX_COL && !(r1 == 0 && r2 >= MAX_ROW) {
        format!("{}:{}", r1 + 1, r2 + 1)
    } else if r1 == r2 && c1 == c2 {
        format!("{}{}", col_label(c1), r1 + 1)
    } else {
        format!("{}{}:{}{}", col_label(c1), r1 + 1, col_label(c2), r2 + 1)
    }
}

/// 合并相邻/重叠的同宽纵带与同高横带，按阅读顺序 `(r1, c1, r2, c2)` 排序去重。
/// 使用 O(R log R) 扫描线归并（纵向 → 横向 → 包含去重）替代 O(R³) 固定点嵌套循环。
pub(crate) fn coalesce_cf_ranges(ranges: &[(u32, u32, u32, u32)]) -> Vec<(u32, u32, u32, u32)> {
    let mut out: Vec<(u32, u32, u32, u32)> = ranges
        .iter()
        .map(|&(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
        .collect();
    out.sort_unstable();
    out.dedup();
    if out.len() <= 1 {
        return out;
    }
    let mut scratch: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(out.len());
    let mut active: Vec<(u32, u32, u32, u32)> = Vec::new();
    // Every pass that changes something leaves fewer rectangles, so this ends.
    loop {
        let mut changed = false;

        // 1. 纵向扫描线：同列跨度 (c1, c2) 按 r1 排序后线性合并相邻/重叠纵带
        out.sort_unstable_by_key(|&(r1, c1, r2, c2)| (c1, c2, r1, r2));
        scratch.clear();
        for rect in out.iter().copied() {
            if let Some(last) = scratch.last_mut()
                && last.1 == rect.1
                && last.3 == rect.3
                && rect.0 <= last.2.saturating_add(1)
            {
                if rect.2 > last.2 {
                    last.2 = rect.2;
                }
                changed = true;
            } else {
                scratch.push(rect);
            }
        }
        std::mem::swap(&mut out, &mut scratch);

        // 2. 横向扫描线：同行跨度 (r1, r2) 按 c1 排序后线性合并相邻/重叠横带
        out.sort_unstable_by_key(|&(r1, c1, r2, c2)| (r1, r2, c1, c2));
        scratch.clear();
        for rect in out.iter().copied() {
            if let Some(last) = scratch.last_mut()
                && last.0 == rect.0
                && last.2 == rect.2
                && rect.1 <= last.3.saturating_add(1)
            {
                if rect.3 > last.3 {
                    last.3 = rect.3;
                }
                changed = true;
            } else {
                scratch.push(rect);
            }
        }
        std::mem::swap(&mut out, &mut scratch);

        // 3. 包含去重扫描线：按 (r1 asc, c1 asc, r2 desc, c2 desc) 排序，任何外包矩形必排在被包矩形之前
        out.sort_unstable_by_key(|&(r1, c1, r2, c2)| {
            (r1, c1, std::cmp::Reverse(r2), std::cmp::Reverse(c2))
        });
        scratch.clear();
        active.clear();
        for rect in out.iter().copied() {
            active.retain(|a| a.2 >= rect.0);
            let contained = active.iter().any(|a| {
                a.0 <= rect.0 && a.1 <= rect.1 && a.2 >= rect.2 && a.3 >= rect.3
            });
            if contained {
                changed = true;
            } else {
                scratch.push(rect);
                active.push(rect);
            }
        }
        std::mem::swap(&mut out, &mut scratch);

        if !changed || out.len() <= 1 {
            break;
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// 格式化条件格式并集区域文本（如 `"A1:A7 ∪ A13:A20"`；单区域直接返回 `"A1:A20"`）。
pub(crate) fn format_cf_union_ranges(ranges: &[(u32, u32, u32, u32)]) -> String {
    let coalesced = coalesce_cf_ranges(ranges);
    coalesced
        .iter()
        .map(|&r| format_single_cf_range(r))
        .collect::<Vec<_>>()
        .join(" ∪ ")
}

/// 解析用户输入的条件格式区域表达式：兼容 `∪`、`,`、`、`、`;`、`+` 与空格分隔，严格拒绝含非法片段的输入。
pub(crate) fn parse_cf_sqref_input(s: &str) -> Vec<(u32, u32, u32, u32)> {
    let normalized: String = s
        .chars()
        .map(|ch| match ch {
            '∪' | ',' | '，' | ';' | '；' | '+' | '、' => ' ',
            other => other,
        })
        .collect();
    let mut out = Vec::new();
    let mut saw_any = false;
    for tok in normalized.split_whitespace() {
        saw_any = true;
        let parsed = sheetcore::cf::parse_sqref(tok);
        if parsed.len() != 1 {
            return Vec::new();
        }
        out.extend(parsed);
    }
    if !saw_any {
        return Vec::new();
    }
    out
}

/// 统计并集矩形集合的去重总单元格数（扫描线区间并集，不逐格展开）。
fn cf_range_cell_count(ranges: &[(u32, u32, u32, u32)]) -> u64 {
    if ranges.is_empty() {
        return 0;
    }
    if ranges.len() == 1 {
        let (r1, c1, r2, c2) = ranges[0];
        let rows = u64::from(r1.max(r2) - r1.min(r2)) + 1;
        let cols = u64::from(c1.max(c2) - c1.min(c2)) + 1;
        return rows.saturating_mul(cols);
    }
    let mut rects: Vec<(u64, u64, u64, u64)> = Vec::with_capacity(ranges.len());
    let mut ys: Vec<u64> = Vec::with_capacity(ranges.len() * 2);
    for &(r1, c1, r2, c2) in ranges {
        let (y0, y1) = (u64::from(r1.min(r2)), u64::from(r1.max(r2)) + 1);
        let (x0, x1) = (u64::from(c1.min(c2)), u64::from(c1.max(c2)) + 1);
        rects.push((y0, x0, y1, x1));
        ys.push(y0);
        ys.push(y1);
    }
    ys.sort_unstable();
    ys.dedup();
    let mut xs: Vec<(u64, u64)> = Vec::with_capacity(rects.len());
    let mut total = 0u64;
    for band in ys.windows(2) {
        let (by0, by1) = (band[0], band[1]);
        if by1 <= by0 {
            continue;
        }
        xs.clear();
        for &(y0, x0, y1, x1) in &rects {
            if y0 <= by0 && y1 >= by1 {
                xs.push((x0, x1));
            }
        }
        if xs.is_empty() {
            continue;
        }
        xs.sort_unstable();
        let mut covered_x = 0u64;
        let (mut cur_s, mut cur_e) = xs[0];
        for &(s, e) in &xs[1..] {
            if s <= cur_e {
                cur_e = cur_e.max(e);
            } else {
                covered_x = covered_x.saturating_add(cur_e - cur_s);
                cur_s = s;
                cur_e = e;
            }
        }
        covered_x = covered_x.saturating_add(cur_e - cur_s);
        total = total.saturating_add((by1 - by0).saturating_mul(covered_x));
    }
    total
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

/// 判断两组矩形列表之间是否存在任意交集。
fn cf_range_lists_intersect(
    a: &[(u32, u32, u32, u32)],
    b: &[(u32, u32, u32, u32)],
) -> bool {
    a.iter().any(|&ra| b.iter().any(|&rb| cf_rects_intersect(ra, rb)))
}

/// 判断规则块是否与当前选区集合（含多选区）有任意交集。
pub(crate) fn cf_block_intersects_selection(
    blk: &sheetcore::cf::CfBlock,
    sel_rects: &[(u32, u32, u32, u32)],
) -> bool {
    cf_range_lists_intersect(&blk.ranges, sel_rects)
}

/// 将单条规则中的相对公式从 `old_anchor` 平移至 `new_anchor`（用于展示、编辑与并集归并）。
pub(crate) fn cf_rule_for_anchor(
    rule: &sheetcore::cf::CfRule,
    old_anchor: (u32, u32),
    new_anchor: (u32, u32),
    sheet_name: &str,
) -> sheetcore::cf::CfRule {
    let mut out = rule.clone();
    let dr = i64::from(new_anchor.0) - i64::from(old_anchor.0);
    let dc = i64::from(new_anchor.1) - i64::from(old_anchor.1);
    if dr != 0 || dc != 0 {
        crate::cell_edit_ops::translate_cf_rules(
            std::slice::from_mut(&mut out),
            dr,
            dc,
            sheet_name,
        );
    }
    out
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

/// 条件格式管理器中的「并集规则分组」：
/// 将因中间插入/粘贴等操作被拆分为上下（或左右）多个同义分离块的规则合并展示为同一并集项，
/// 同时严格保证每个单元格的求值语义与优先级顺序不发生任何改变。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CfRuleGroup {
    /// 代表项（组内最高优先级的 `(block_idx, rule_idx)`）。
    pub(crate) primary: (usize, usize),
    /// 组成该并集的全部底层 `(block_idx, rule_idx)`（首项必为 `primary`）。
    pub(crate) members: Vec<(usize, usize)>,
    /// 归并相邻片段并按阅读顺序排序后的全部并集区域。
    pub(crate) ranges: Vec<(u32, u32, u32, u32)>,
    /// 该并集由多于 1 个底层独立规则块联合而成。
    pub(crate) merged_blocks: bool,
}

fn cf_kind_uses_block_stats(kind: &sheetcore::cf::CfKind) -> bool {
    matches!(
        kind,
        sheetcore::cf::CfKind::Dup { .. }
            | sheetcore::cf::CfKind::Top { .. }
            | sheetcore::cf::CfKind::Avg { .. }
            | sheetcore::cf::CfKind::Scale { .. }
            | sheetcore::cf::CfKind::Bar { .. }
            | sheetcore::cf::CfKind::IconSet { .. }
    )
}

fn cf_norm_formula_str(s: &str) -> String {
    let t = s.trim();
    t.strip_prefix('=').unwrap_or(t).trim().to_string()
}

fn cf_same_relative_formula(
    f1: &str,
    f2: &str,
    dr: i64,
    dc: i64,
    sheet_name: &str,
) -> bool {
    let n1 = cf_norm_formula_str(f1);
    let n2 = cf_norm_formula_str(f2);
    if n1.is_empty() && n2.is_empty() {
        return true;
    }
    if dr == 0 && dc == 0 {
        return n1 == n2;
    }
    let fwd = cf_norm_formula_str(&sheetcore::refs::translate(&n1, dr, dc, sheet_name));
    if fwd != n2 {
        return false;
    }
    let rev = cf_norm_formula_str(&sheetcore::refs::translate(&n2, -dr, -dc, sheet_name));
    rev == n1
}

fn cf_same_cfvo(
    v1: &sheetcore::cf::Cfvo,
    v2: &sheetcore::cf::Cfvo,
    dr: i64,
    dc: i64,
    sheet_name: &str,
) -> bool {
    if v1.kind != v2.kind || v1.exclusive != v2.exclusive {
        return false;
    }
    match v1.kind {
        sheetcore::cf::CfvoKind::Min | sheetcore::cf::CfvoKind::Max => true,
        sheetcore::cf::CfvoKind::Formula => {
            cf_same_relative_formula(&v1.formula, &v2.formula, dr, dc, sheet_name)
        }
        sheetcore::cf::CfvoKind::Num
        | sheetcore::cf::CfvoKind::Percent
        | sheetcore::cf::CfvoKind::Percentile => (v1.val - v2.val).abs() <= 1e-9,
    }
}

fn cf_rules_equivalent_for_union(
    blocks: &[sheetcore::cf::CfBlock],
    dxfs: &[sheetcore::cf::Dxf],
    sheet_name: &str,
    e1: (usize, usize),
    e2: (usize, usize),
) -> bool {
    if e1.0 == e2.0 {
        return false;
    }
    let (Some(b1), Some(b2)) = (blocks.get(e1.0), blocks.get(e2.0)) else {
        return false;
    };
    let (Some(r1), Some(r2)) = (b1.rules.get(e1.1), b2.rules.get(e2.1)) else {
        return false;
    };
    if b1.pivot != b2.pivot || r1.stop != r2.stop {
        return false;
    }
    let (Some(&(ar1, ac1, _, _)), Some(&(ar2, ac2, _, _))) =
        (b1.ranges.first(), b2.ranges.first())
    else {
        return false;
    };
    match (r1.kind.dxf_id(), r2.kind.dxf_id()) {
        (Some(id1), Some(id2)) => {
            if id1 != id2 && dxfs.get(id1) != dxfs.get(id2) {
                return false;
            }
        }
        (None, None) => {}
        _ => return false,
    }
    let dr = i64::from(ar2) - i64::from(ar1);
    let dc = i64::from(ac2) - i64::from(ac1);
    use sheetcore::cf::{CfKind, CfOp};
    match (&r1.kind, &r2.kind) {
        (
            CfKind::CellIs { op: op1, a: a1, b: b1, .. },
            CfKind::CellIs { op: op2, a: a2, b: b2, .. },
        ) => {
            op1 == op2
                && cf_same_relative_formula(a1, a2, dr, dc, sheet_name)
                && (!matches!(op1, CfOp::Between | CfOp::NotBetween)
                    || cf_same_relative_formula(b1, b2, dr, dc, sheet_name))
        }
        (CfKind::Text { contains: c1, .. }, CfKind::Text { contains: c2, .. }) => c1 == c2,
        (
            CfKind::TextMatch { op: op1, text: t1, .. },
            CfKind::TextMatch { op: op2, text: t2, .. },
        ) => op1 == op2 && t1 == t2,
        (CfKind::TimePeriod { period: p1, .. }, CfKind::TimePeriod { period: p2, .. }) => {
            p1 == p2
        }
        (CfKind::Blanks { blank: b1, .. }, CfKind::Blanks { blank: b2, .. }) => b1 == b2,
        (CfKind::Errors { error: er1, .. }, CfKind::Errors { error: er2, .. }) => er1 == er2,
        (CfKind::Expr { formula: f1, .. }, CfKind::Expr { formula: f2, .. }) => {
            cf_same_relative_formula(f1, f2, dr, dc, sheet_name)
        }
        (CfKind::Dup { unique: u1, .. }, CfKind::Dup { unique: u2, .. }) => u1 == u2,
        (
            CfKind::Top { top: t1, n: n1, percent: p1, .. },
            CfKind::Top { top: t2, n: n2, percent: p2, .. },
        ) => t1 == t2 && n1 == n2 && p1 == p2,
        (
            CfKind::Avg {
                above: a1,
                equal: eq1,
                std_dev: sd1,
                ..
            },
            CfKind::Avg {
                above: a2,
                equal: eq2,
                std_dev: sd2,
                ..
            },
        ) => (a1, eq1, sd1) == (a2, eq2, sd2),
        (CfKind::Scale { points: p1 }, CfKind::Scale { points: p2 }) => {
            p1.len() == p2.len()
                && p1.iter().zip(p2.iter()).all(|((v1, c1), (v2, c2))| {
                    c1 == c2 && cf_same_cfvo(v1, v2, dr, dc, sheet_name)
                })
        }
        (
            CfKind::Bar {
                color: c1,
                neg_color: nc1,
                min: min1,
                max: max1,
                show_value: sv1,
            },
            CfKind::Bar {
                color: c2,
                neg_color: nc2,
                min: min2,
                max: max2,
                show_value: sv2,
            },
        ) => {
            c1 == c2
                && nc1 == nc2
                && sv1 == sv2
                && cf_same_cfvo(min1, min2, dr, dc, sheet_name)
                && cf_same_cfvo(max1, max2, dr, dc, sheet_name)
        }
        (
            CfKind::IconSet {
                set: s1,
                reverse: rev1,
                thresholds: th1,
                show_value: sv1,
            },
            CfKind::IconSet {
                set: s2,
                reverse: rev2,
                thresholds: th2,
                show_value: sv2,
            },
        ) => {
            s1 == s2
                && rev1 == rev2
                && sv1 == sv2
                && th1.len() == th2.len()
                && th1
                    .iter()
                    .zip(th2.iter())
                    .all(|(v1, v2)| cf_same_cfvo(v1, v2, dr, dc, sheet_name))
        }
        _ => false,
    }
}

fn cf_ranges_bounds(ranges: &[(u32, u32, u32, u32)]) -> Option<(u32, u32, u32, u32)> {
    let mut r1 = u32::MAX;
    let mut c1 = u32::MAX;
    let mut r2 = 0u32;
    let mut c2 = 0u32;
    if ranges.is_empty() {
        return None;
    }
    for &(a, b, c, d) in ranges {
        r1 = r1.min(a.min(c));
        c1 = c1.min(b.min(d));
        r2 = r2.max(a.max(c));
        c2 = c2.max(b.max(d));
    }
    Some((r1, c1, r2, c2))
}

/// 统计类规则（色阶/数据条/图标集/重复值/前N/平均值）仅在明确呈现「同列/同行被中间插入块打断或紧邻」时
/// 才联合为同一并集分组，避免把两列独立的数据条（如 B2:B20 与 D2:D20）误合并。
#[cfg(test)]
fn cf_stats_split_bridged(
    blocks: &[sheetcore::cf::CfBlock],
    group_members: &[(usize, usize)],
    group_ranges: &[(u32, u32, u32, u32)],
    cand_bi: usize,
    cand_ranges: &[(u32, u32, u32, u32)],
) -> bool {
    let (Some((ar1, ac1, ar2, ac2)), Some((br1, bc1, br2, bc2))) =
        (cf_ranges_bounds(group_ranges), cf_ranges_bounds(cand_ranges))
    else {
        return false;
    };
    let is_other_block = |bi: usize| {
        bi != cand_bi && !group_members.iter().any(|&(mbi, _)| mbi == bi)
    };
    // 1. 同列跨度：紧邻或中间存在其它条件格式块穿插
    if ac1 == bc1 && ac2 == bc2 {
        if ar2.saturating_add(1) == br1 || br2.saturating_add(1) == ar1 {
            return true;
        }
        let (gap_top, gap_bot) = if ar2 < br1 {
            (ar2 + 1, br1 - 1)
        } else if br2 < ar1 {
            (br2 + 1, ar1 - 1)
        } else {
            // 候选区落在组边界内部（例如原有块为 A1:A7 ∪ A13:A20，候选为 A8:A12）
            return true;
        };
        if gap_top <= gap_bot {
            let gap = (gap_top, ac1, gap_bot, ac2);
            if blocks
                .iter()
                .enumerate()
                .any(|(bi, b)| is_other_block(bi) && cf_range_lists_intersect(&b.ranges, &[gap]))
            {
                return true;
            }
        }
    }
    // 2. 同行跨度：紧邻或中间存在其它条件格式块穿插
    if ar1 == br1 && ar2 == br2 {
        if ac2.saturating_add(1) == bc1 || bc2.saturating_add(1) == ac1 {
            return true;
        }
        let (gap_left, gap_right) = if ac2 < bc1 {
            (ac2 + 1, bc1 - 1)
        } else if bc2 < ac1 {
            (bc2 + 1, ac1 - 1)
        } else {
            return true;
        };
        if gap_left <= gap_right {
            let gap = (ar1, gap_left, ar2, gap_right);
            if blocks
                .iter()
                .enumerate()
                .any(|(bi, b)| is_other_block(bi) && cf_range_lists_intersect(&b.ranges, &[gap]))
            {
                return true;
            }
        }
    }
    false
}

#[inline]
fn cf_rect_intersects(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

#[inline]
fn cf_norm_rect(r: (u32, u32, u32, u32)) -> (u32, u32, u32, u32) {
    (r.0.min(r.2), r.1.min(r.3), r.0.max(r.2), r.1.max(r.3))
}

#[inline]
fn cf_merge_bounds(
    a: Option<(u32, u32, u32, u32)>,
    b: Option<(u32, u32, u32, u32)>,
) -> Option<(u32, u32, u32, u32)> {
    match (a, b) {
        (Some(x), Some(y)) => Some((x.0.min(y.0), x.1.min(y.1), x.2.max(y.2), x.3.max(y.3))),
        (x, None) => x,
        (None, y) => y,
    }
}

/// 64 行分带空间索引：加速条件格式并集分组中的「最大相交组号」与「统计块桥接检测」，
/// 将 O(N³·R²) 降至 O(N log N) 均摊复杂度。
#[derive(Default)]
struct CfRowBandIndex {
    bands: std::collections::HashMap<u32, Vec<((u32, u32, u32, u32), usize)>>,
    tall: Vec<((u32, u32, u32, u32), usize)>,
}

impl CfRowBandIndex {
    const BAND_SHIFT: u32 = 6; // 64 行/带
    const MAX_SPAN_BANDS: u32 = 16;

    fn insert(&mut self, rect: (u32, u32, u32, u32), id: usize) {
        let nr = cf_norm_rect(rect);
        let b1 = nr.0 >> Self::BAND_SHIFT;
        let b2 = nr.2 >> Self::BAND_SHIFT;
        if b2.saturating_sub(b1) > Self::MAX_SPAN_BANDS {
            self.tall.push((nr, id));
        } else {
            for b in b1..=b2 {
                self.bands.entry(b).or_default().push((nr, id));
            }
        }
    }

    fn insert_ranges(&mut self, ranges: &[(u32, u32, u32, u32)], id: usize) {
        for &r in ranges {
            self.insert(r, id);
        }
    }

    /// 返回所有与 `ranges` 中任意矩形相交的条目里的最大 `id`。
    fn max_intersecting_id(&self, ranges: &[(u32, u32, u32, u32)]) -> Option<usize> {
        let mut best: Option<usize> = None;
        for &raw in ranges {
            let q = cf_norm_rect(raw);
            for &(rect, id) in &self.tall {
                if best.is_some_and(|b| id <= b) {
                    continue;
                }
                if cf_rect_intersects(rect, q) {
                    best = Some(id);
                }
            }
            let b1 = q.0 >> Self::BAND_SHIFT;
            let b2 = q.2 >> Self::BAND_SHIFT;
            if b2.saturating_sub(b1) > 64 {
                for (&band_idx, entries) in &self.bands {
                    if band_idx < b1 || band_idx > b2 {
                        continue;
                    }
                    for &(rect, id) in entries {
                        if best.is_some_and(|b| id <= b) {
                            continue;
                        }
                        if cf_rect_intersects(rect, q) {
                            best = Some(id);
                        }
                    }
                }
            } else {
                for b in b1..=b2 {
                    if let Some(entries) = self.bands.get(&b) {
                        for &(rect, id) in entries {
                            if best.is_some_and(|b| id <= b) {
                                continue;
                            }
                            if cf_rect_intersects(rect, q) {
                                best = Some(id);
                            }
                        }
                    }
                }
            }
        }
        best
    }

    /// 检查是否存在满足 `pred(id)` 且与 `gap` 相交的条目。
    fn any_intersecting(&self, gap: (u32, u32, u32, u32), mut pred: impl FnMut(usize) -> bool) -> bool {
        let q = cf_norm_rect(gap);
        for &(rect, id) in &self.tall {
            if cf_rect_intersects(rect, q) && pred(id) {
                return true;
            }
        }
        let b1 = q.0 >> Self::BAND_SHIFT;
        let b2 = q.2 >> Self::BAND_SHIFT;
        if b2.saturating_sub(b1) > 64 {
            for (&band_idx, entries) in &self.bands {
                if band_idx < b1 || band_idx > b2 {
                    continue;
                }
                for &(rect, id) in entries {
                    if cf_rect_intersects(rect, q) && pred(id) {
                        return true;
                    }
                }
            }
        } else {
            for b in b1..=b2 {
                if let Some(entries) = self.bands.get(&b) {
                    for &(rect, id) in entries {
                        if cf_rect_intersects(rect, q) && pred(id) {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
}

/// 统计类规则桥接判定（使用预构建的 `CfRowBandIndex` 替代逐次线性扫描全表块）。
fn cf_stats_split_bridged_indexed(
    block_index: &CfRowBandIndex,
    group_members: &[(usize, usize)],
    group_bounds: Option<(u32, u32, u32, u32)>,
    cand_bi: usize,
    cand_bounds: Option<(u32, u32, u32, u32)>,
) -> bool {
    let (Some((ar1, ac1, ar2, ac2)), Some((br1, bc1, br2, bc2))) = (group_bounds, cand_bounds)
    else {
        return false;
    };
    let is_other_block = |bi: usize| {
        bi != cand_bi && !group_members.iter().any(|&(mbi, _)| mbi == bi)
    };
    if ac1 == bc1 && ac2 == bc2 {
        if ar2.saturating_add(1) == br1 || br2.saturating_add(1) == ar1 {
            return true;
        }
        let (gap_top, gap_bot) = if ar2 < br1 {
            (ar2 + 1, br1 - 1)
        } else if br2 < ar1 {
            (br2 + 1, ar1 - 1)
        } else {
            return true;
        };
        if gap_top <= gap_bot
            && block_index.any_intersecting((gap_top, ac1, gap_bot, ac2), is_other_block)
        {
            return true;
        }
    }
    if ar1 == br1 && ar2 == br2 {
        if ac2.saturating_add(1) == bc1 || bc2.saturating_add(1) == ac1 {
            return true;
        }
        let (gap_left, gap_right) = if ac2 < bc1 {
            (ac2 + 1, bc1 - 1)
        } else if bc2 < ac1 {
            (bc2 + 1, ac1 - 1)
        } else {
            return true;
        };
        if gap_left <= gap_right
            && block_index.any_intersecting((ar1, gap_left, ar2, gap_right), is_other_block)
        {
            return true;
        }
    }
    false
}

/// 为相对公式生成锚点平移不变的保守骨架哈希：屏蔽 A1 单元格引用令牌，保留运算符/函数名/常量/引号字符串，
/// 保证任何 `cf_same_relative_formula` 为真的公式对必落入同一哈希桶。
fn hash_formula_skeleton<H: std::hash::Hasher>(s: &str, h: &mut H) {
    use std::hash::Hash;
    let t = s.trim();
    let t = t.strip_prefix('=').unwrap_or(t).trim();
    let bytes = t.as_bytes();
    let mut i = 0usize;
    let mut in_str = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            b.hash(h);
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    bytes[i + 1].hash(h);
                    i += 2;
                    continue;
                }
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            b.hash(h);
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let prev_ident = i > 0
            && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_' || bytes[i - 1] == b'.');
        if !prev_ident && (b == b'$' || b.is_ascii_alphabetic() || b.is_ascii_digit()) {
            // 1. 尝试匹配标准 A1 单元格引用 `$?[A-Za-z]{1,3}$?[0-9]{1,7}`
            if b == b'$' || b.is_ascii_alphabetic() {
                let mut j = i;
                let col_abs = j < bytes.len() && bytes[j] == b'$';
                if col_abs {
                    j += 1;
                }
                let letters_start = j;
                while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                    j += 1;
                }
                let letters_len = j - letters_start;
                if (1..=3).contains(&letters_len) {
                    let row_abs = j < bytes.len() && bytes[j] == b'$';
                    if row_abs {
                        j += 1;
                    }
                    let digits_start = j;
                    while j < bytes.len() && bytes[j].is_ascii_digit() {
                        j += 1;
                    }
                    let digits_len = j - digits_start;
                    let next_ok = j == bytes.len()
                        || !(bytes[j].is_ascii_alphanumeric()
                            || bytes[j] == b'_'
                            || bytes[j] == b'('
                            || bytes[j] == b'!');
                    if (1..=7).contains(&digits_len) && next_ok {
                        // 单元格引用：绝对部分保留原文，相对部分归一为哨兵标记
                        0xFFu8.hash(h);
                        col_abs.hash(h);
                        if col_abs {
                            for &ch in &bytes[letters_start..letters_start + letters_len] {
                                ch.to_ascii_uppercase().hash(h);
                            }
                        }
                        row_abs.hash(h);
                        if row_abs {
                            bytes[digits_start..digits_start + digits_len].hash(h);
                        }
                        i = j;
                        continue;
                    }
                    // 2. 尝试匹配整列引用 `$?[A-Za-z]{1,3}:$?[A-Za-z]{1,3}`（如 `A:A`, `$A:B`）
                    if !row_abs && digits_len == 0 && j < bytes.len() && bytes[j] == b':' {
                        let mut k = j + 1;
                        let col2_abs = k < bytes.len() && bytes[k] == b'$';
                        if col2_abs {
                            k += 1;
                        }
                        let l2_start = k;
                        while k < bytes.len() && bytes[k].is_ascii_alphabetic() {
                            k += 1;
                        }
                        let l2_len = k - l2_start;
                        let end_ok = k == bytes.len()
                            || !(bytes[k].is_ascii_alphanumeric()
                                || bytes[k] == b'_'
                                || bytes[k] == b'('
                                || bytes[k] == b'!'
                                || bytes[k] == b'$');
                        if (1..=3).contains(&l2_len) && end_ok {
                            0xFEu8.hash(h);
                            col_abs.hash(h);
                            if col_abs {
                                for &ch in &bytes[letters_start..letters_start + letters_len] {
                                    ch.to_ascii_uppercase().hash(h);
                                }
                            }
                            col2_abs.hash(h);
                            if col2_abs {
                                for &ch in &bytes[l2_start..l2_start + l2_len] {
                                    ch.to_ascii_uppercase().hash(h);
                                }
                            }
                            i = k;
                            continue;
                        }
                    }
                }
            }
            // 3. 尝试匹配整行引用 `$?[0-9]{1,7}:$?[0-9]{1,7}`（如 `1:1`, `$1:2`）
            if b == b'$' || b.is_ascii_digit() {
                let mut j = i;
                let r1_abs = j < bytes.len() && bytes[j] == b'$';
                if r1_abs {
                    j += 1;
                }
                let d1_start = j;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let d1_len = j - d1_start;
                if (1..=7).contains(&d1_len) && j < bytes.len() && bytes[j] == b':' {
                    let mut k = j + 1;
                    let r2_abs = k < bytes.len() && bytes[k] == b'$';
                    if r2_abs {
                        k += 1;
                    }
                    let d2_start = k;
                    while k < bytes.len() && bytes[k].is_ascii_digit() {
                        k += 1;
                    }
                    let d2_len = k - d2_start;
                    let end_ok = k == bytes.len()
                        || !(bytes[k].is_ascii_alphanumeric()
                            || bytes[k] == b'_'
                            || bytes[k] == b'.'
                            || bytes[k] == b'$');
                    if (1..=7).contains(&d2_len) && end_ok {
                        0xFDu8.hash(h);
                        r1_abs.hash(h);
                        if r1_abs {
                            bytes[d1_start..d1_start + d1_len].hash(h);
                        }
                        r2_abs.hash(h);
                        if r2_abs {
                            bytes[d2_start..d2_start + d2_len].hash(h);
                        }
                        i = k;
                        continue;
                    }
                }
            }
        }
        b.to_ascii_uppercase().hash(h);
        i += 1;
    }
}

fn hash_dxf_canonical<H: std::hash::Hasher>(dxf: Option<&sheetcore::cf::Dxf>, h: &mut H) {
    use std::hash::Hash;
    match dxf {
        None => 0u8.hash(h),
        Some(d) => {
            1u8.hash(h);
            d.fill.hash(h);
            d.color.hash(h);
            d.bold.hash(h);
            d.italic.hash(h);
            d.num_fmt.hash(h);
        }
    }
}

fn hash_cfvo_sig<H: std::hash::Hasher>(v: &sheetcore::cf::Cfvo, h: &mut H) {
    use std::hash::Hash;
    std::mem::discriminant(&v.kind).hash(h);
    v.exclusive.hash(h);
    if v.kind == sheetcore::cf::CfvoKind::Formula {
        hash_formula_skeleton(&v.formula, h);
    }
}

/// 规则并集分组的规范签名哈希：语义等价的规则必落入同一桶，避免 O(N²) 全量比对。
fn cf_rule_union_sig(
    blk: &sheetcore::cf::CfBlock,
    rule: &sheetcore::cf::CfRule,
    dxfs: &[sheetcore::cf::Dxf],
) -> u64 {
    use sheetcore::cf::{CfKind, CfOp};
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    blk.pivot.hash(&mut h);
    rule.stop.hash(&mut h);
    hash_dxf_canonical(rule.kind.dxf_id().and_then(|id| dxfs.get(id)), &mut h);
    std::mem::discriminant(&rule.kind).hash(&mut h);
    match &rule.kind {
        CfKind::CellIs { op, a, b, .. } => {
            (*op as u8).hash(&mut h);
            hash_formula_skeleton(a, &mut h);
            if matches!(op, CfOp::Between | CfOp::NotBetween) {
                hash_formula_skeleton(b, &mut h);
            }
        }
        CfKind::Text { contains, .. } => contains.hash(&mut h),
        CfKind::TextMatch { op, text, .. } => {
            (*op as u8).hash(&mut h);
            text.hash(&mut h);
        }
        CfKind::TimePeriod { period, .. } => (*period as u8).hash(&mut h),
        CfKind::Blanks { blank, .. } => blank.hash(&mut h),
        CfKind::Errors { error, .. } => error.hash(&mut h),
        CfKind::Expr { formula, .. } => hash_formula_skeleton(formula, &mut h),
        CfKind::Dup { unique, .. } => unique.hash(&mut h),
        CfKind::Top {
            top, n, percent, ..
        } => (top, n, percent).hash(&mut h),
        CfKind::Avg {
            above,
            equal,
            std_dev,
            ..
        } => (above, equal, std_dev).hash(&mut h),
        CfKind::Scale { points } => {
            points.len().hash(&mut h);
            for (v, c) in points {
                c.hash(&mut h);
                hash_cfvo_sig(v, &mut h);
            }
        }
        CfKind::Bar { color, neg_color, min, max, show_value } => {
            (color, neg_color, show_value).hash(&mut h);
            hash_cfvo_sig(min, &mut h);
            hash_cfvo_sig(max, &mut h);
        }
        CfKind::IconSet { set, reverse, thresholds, show_value } => {
            (set, reverse, show_value, thresholds.len()).hash(&mut h);
            for v in thresholds {
                hash_cfvo_sig(v, &mut h);
            }
        }
    }
    h.finish()
}

/// 将全表规则按真实求值优先级分组：将互不相交、语义等价（含相对公式锚点等价）且与中间规则无交集冲突的
/// 分裂规则联合为同一 `CfRuleGroup`，保证每个单元格上的最终求值优先级完全不变。
pub(crate) fn cf_united_rule_groups(
    blocks: &[sheetcore::cf::CfBlock],
    dxfs: &[sheetcore::cf::Dxf],
    sheet_name: &str,
) -> Vec<CfRuleGroup> {
    let ordered = cf_sorted_rule_entries(blocks);
    let mut groups: Vec<CfRuleGroup> = Vec::with_capacity(ordered.len());
    let mut group_bounds: Vec<Option<(u32, u32, u32, u32)>> = Vec::with_capacity(ordered.len());
    let mut sig_buckets: std::collections::HashMap<u64, Vec<usize>> =
        std::collections::HashMap::with_capacity(ordered.len().min(256));
    let mut group_spatial = CfRowBandIndex::default();
    let mut block_spatial: Option<CfRowBandIndex> = None;

    for entry @ (bi, ri) in ordered {
        let Some(blk) = blocks.get(bi) else {
            continue;
        };
        let Some(rule) = blk.rules.get(ri) else {
            continue;
        };
        let sig = cf_rule_union_sig(blk, rule, dxfs);
        let uses_stats = cf_kind_uses_block_stats(&rule.kind);
        let blk_bounds = cf_ranges_bounds(&blk.ranges);
        let mut target_group: Option<usize> = None;

        if let Some(candidates) = sig_buckets.get(&sig) {
            // 定理：设 blocker = max { k : groups[k].ranges 与 blk.ranges 相交 }；
            // 则 g_idx > blocker 当且仅当 g_idx 自身不与 blk.ranges 相交且其后所有组均不与 blk.ranges 相交！
            let blocker = group_spatial.max_intersecting_id(&blk.ranges);
            let start_pos = match blocker {
                Some(b) => candidates.partition_point(|&g_idx| g_idx <= b),
                None => 0,
            };
            for &g_idx in &candidates[start_pos..] {
                if !cf_rules_equivalent_for_union(
                    blocks,
                    dxfs,
                    sheet_name,
                    groups[g_idx].primary,
                    entry,
                ) {
                    continue;
                }
                if uses_stats {
                    let idx = block_spatial.get_or_insert_with(|| {
                        let mut bi_map = CfRowBandIndex::default();
                        for (b_i, b) in blocks.iter().enumerate() {
                            bi_map.insert_ranges(&b.ranges, b_i);
                        }
                        bi_map
                    });
                    if !cf_stats_split_bridged_indexed(
                        idx,
                        &groups[g_idx].members,
                        group_bounds[g_idx],
                        bi,
                        blk_bounds,
                    ) {
                        continue;
                    }
                }
                target_group = Some(g_idx);
                break;
            }
        }

        if let Some(g_idx) = target_group {
            groups[g_idx].members.push(entry);
            groups[g_idx].ranges.extend_from_slice(&blk.ranges);
            groups[g_idx].merged_blocks = true;
            group_bounds[g_idx] = cf_merge_bounds(group_bounds[g_idx], blk_bounds);
            group_spatial.insert_ranges(&blk.ranges, g_idx);
        } else {
            let new_idx = groups.len();
            groups.push(CfRuleGroup {
                primary: entry,
                members: vec![entry],
                ranges: blk.ranges.clone(),
                merged_blocks: false,
            });
            group_bounds.push(blk_bounds);
            group_spatial.insert_ranges(&blk.ranges, new_idx);
            sig_buckets.entry(sig).or_default().push(new_idx);
        }
    }
    for g in &mut groups {
        g.ranges = coalesce_cf_ranges(&g.ranges);
    }
    groups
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

/// 将规则分组 `from` 整体移动到相邻分组 `target` 之前（`move_up == true`）或之后（`move_up == false`）。
/// 返回移动后组内主代表项的新 `(block_idx, rule_idx)`。
pub(crate) fn reorder_cf_rule_group_in_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    from: &[(usize, usize)],
    target: &[(usize, usize)],
    move_up: bool,
) -> Option<(usize, usize)> {
    if from.is_empty() || target.is_empty() {
        return None;
    }
    let from_set: BTreeSet<(usize, usize)> = from.iter().copied().collect();
    let target_set: BTreeSet<(usize, usize)> = target.iter().copied().collect();
    if from_set.iter().any(|x| target_set.contains(x)) {
        return None;
    }
    let ordered = cf_sorted_rule_entries(&cf.blocks);
    let moved_items: Vec<(usize, usize)> = ordered
        .iter()
        .copied()
        .filter(|x| from_set.contains(x))
        .collect();
    if moved_items.is_empty() {
        return None;
    }
    let mut remaining: Vec<(usize, usize)> = ordered
        .into_iter()
        .filter(|x| !from_set.contains(x))
        .collect();
    // The manager lists each group at its first member. Later fragments may
    // follow unrelated, overlapping rules which this move must not cross.
    let first = remaining.iter().position(|x| target_set.contains(x))?;
    let insert_at = if move_up {
        first
    } else {
        first + remaining[first..].iter().take_while(|x| target_set.contains(x)).count()
    };
    let tracked = moved_items[0];
    remaining.splice(insert_at..insert_at, moved_items);
    normalize_cf_order_tracking(cf, &remaining, Some(tracked))
}

/// 将单条规则 `from` 调整到 `target` 所在全局优先级位置（支持同块内与跨块精确调序）。
/// 返回移动后规则的新 `(block_idx, rule_idx)`。
pub(crate) fn reorder_cf_rule_in_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    from: (usize, usize),
    target: (usize, usize),
) -> Option<(usize, usize)> {
    if from == target {
        return None;
    }
    let ordered = cf_sorted_rule_entries(&cf.blocks);
    let pos_from = ordered.iter().position(|&x| x == from)?;
    let pos_target = ordered.iter().position(|&x| x == target)?;
    reorder_cf_rule_group_in_sheet(cf, &[from], &[target], pos_from > pos_target)
}

/// 复制整组规则（并集自动归并为单个多区域块），并紧随原主规则之后排布优先级。
pub(crate) fn duplicate_cf_rule_group_in_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    members: &[(usize, usize)],
    sheet_name: &str,
) -> Option<(usize, usize)> {
    let &(pbi, pri) = members.first()?;
    let primary_blk = cf.blocks.get(pbi)?;
    let primary_rule = primary_blk.rules.get(pri)?;
    let primary_anchor = primary_blk
        .ranges
        .first()
        .map(|&(r1, c1, _, _)| (r1, c1))
        .unwrap_or((0, 0));
    let mut union_ranges = Vec::new();
    for &(bi, ri) in members {
        if let Some(blk) = cf.blocks.get(bi)
            && ri < blk.rules.len()
        {
            union_ranges.extend_from_slice(&blk.ranges);
        }
    }
    let ranges = coalesce_cf_ranges(&union_ranges);
    if ranges.is_empty() {
        return None;
    }
    let new_anchor = (ranges[0].0, ranges[0].1);
    let rule = cf_rule_for_anchor(primary_rule, primary_anchor, new_anchor, sheet_name);
    let pivot = primary_blk.pivot;
    let mut ordered = cf_sorted_rule_entries(&cf.blocks);
    let member_set: BTreeSet<(usize, usize)> = members.iter().copied().collect();
    let insert_pos = ordered.iter().rposition(|x| member_set.contains(x))? + 1;
    let new_bi = cf.blocks.len();
    cf.blocks.push(sheetcore::cf::CfBlock {
        ranges,
        rules: vec![rule],
        pivot,
    });
    ordered.insert(insert_pos, (new_bi, 0));
    normalize_cf_order_tracking(cf, &ordered, Some((new_bi, 0)))
}

/// 复制单条条件格式规则，并紧随原规则之后排布优先级。
pub(crate) fn duplicate_cf_rule_in_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    bi: usize,
    ri: usize,
) -> Option<(usize, usize)> {
    duplicate_cf_rule_group_in_sheet(cf, &[(bi, ri)], "")
}

/// 切换整组规则的「命中即停」标志。
pub(crate) fn toggle_cf_rule_group_stop_in_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    members: &[(usize, usize)],
    stop: bool,
) -> bool {
    let mut changed = false;
    for &(bi, ri) in members {
        if let Some(rule) = cf.blocks.get_mut(bi).and_then(|b| b.rules.get_mut(ri))
            && rule.kind.dxf_id().is_some()
            && rule.stop != stop
        {
            rule.stop = stop;
            changed = true;
        }
    }
    changed
}

/// 删除整组条件格式规则并保留其余规则的相对优先级顺序。
/// 返回 `Some(next_selected)` 表示已删除，`None` 表示无有效目标。
pub(crate) fn delete_cf_rule_group_in_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    members: &[(usize, usize)],
) -> Option<Option<(usize, usize)>> {
    let valid: BTreeSet<(usize, usize)> = members
        .iter()
        .copied()
        .filter(|&(bi, ri)| cf.blocks.get(bi).and_then(|b| b.rules.get(ri)).is_some())
        .collect();
    if valid.is_empty() {
        return None;
    }
    let ordered = cf_sorted_rule_entries(&cf.blocks);
    let first_removed_pos = ordered.iter().position(|x| valid.contains(x))?;
    let mut remaining: Vec<(usize, usize)> = ordered
        .into_iter()
        .filter(|x| !valid.contains(x))
        .collect();
    let next_hint = remaining
        .get(first_removed_pos)
        .or_else(|| first_removed_pos.checked_sub(1).and_then(|p| remaining.get(p)))
        .copied();

    // 按降序 (bi, ri) 逐条删除并同步修正同块内后续下标
    let mut desc: Vec<(usize, usize)> = valid.into_iter().collect();
    desc.sort_unstable_by(|a, b| b.cmp(a));
    let mut adjusted_hint = next_hint;
    for (bi, ri) in desc {
        cf.blocks[bi].rules.remove(ri);
        for entry in &mut remaining {
            if entry.0 == bi && entry.1 > ri {
                entry.1 -= 1;
            }
        }
        if let Some((hbi, hri)) = adjusted_hint
            && hbi == bi
            && hri > ri
        {
            adjusted_hint = Some((hbi, hri - 1));
        }
    }
    let next_sel = normalize_cf_order_tracking(cf, &remaining, adjusted_hint);
    Some(next_sel)
}

/// 删除单条规则并保留其余规则的相对优先级顺序。
pub(crate) fn delete_cf_rule_in_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    bi: usize,
    ri: usize,
) -> Option<Option<(usize, usize)>> {
    delete_cf_rule_group_in_sheet(cf, &[(bi, ri)])
}

/// 批量修改规则（或并集分组）的应用区域：
/// - 若目标规则与其它规则共享一个 `CfBlock`，自动拆分为独立块，避免误改同块其它规则区域；
/// - 若目标为多块并集分组，将各分片归并为单个干净的多区域 `CfBlock` 并保持相对公式锚点准确。
/// 返回 `(changed, primary_new_pos)`。
pub(crate) fn apply_cf_rule_group_ranges_in_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    edits: &[(Vec<(usize, usize)>, Vec<(u32, u32, u32, u32)>)],
    sheet_name: &str,
) -> (bool, Option<(usize, usize)>) {
    // 1. 给每条原始规则赋予稳定 uid，避免批量删除/拆块时下标串位
    let mut uid_map: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    let mut next_uid = 0usize;
    for (bi, blk) in cf.blocks.iter().enumerate() {
        for ri in 0..blk.rules.len() {
            uid_map.insert((bi, ri), next_uid);
            next_uid += 1;
        }
    }
    let old_ordered_uids: Vec<usize> = cf_sorted_rule_entries(&cf.blocks)
        .into_iter()
        .filter_map(|pos| uid_map.get(&pos).copied())
        .collect();

    // 2. 解析各条编辑意图（含多块并集归一化锚点与被吸收分片）
    struct PreparedEdit {
        primary_uid: usize,
        absorbed_uids: Vec<usize>,
        new_ranges: Vec<(u32, u32, u32, u32)>,
        normalized_rule: sheetcore::cf::CfRule,
        pivot: bool,
        is_primary_sel: bool,
    }
    let mut prepared: Vec<PreparedEdit> = Vec::new();
    let mut claimed_uids: BTreeSet<usize> = BTreeSet::new();
    let mut primary_tracked_uid: Option<usize> = None;

    for (idx, (members, raw_parsed)) in edits.iter().enumerate() {
        let parsed = coalesce_cf_ranges(raw_parsed);
        if parsed.is_empty() || members.is_empty() {
            continue;
        }
        let valid_members: Vec<(usize, usize)> = members
            .iter()
            .copied()
            .filter(|pos| uid_map.contains_key(pos))
            .collect();
        let Some(&primary_pos @ (pbi, pri)) = valid_members.first() else {
            continue;
        };
        let puid = uid_map[&primary_pos];
        if claimed_uids.contains(&puid) {
            continue;
        }
        let mut cur_union = Vec::new();
        for &(bi, _) in &valid_members {
            cur_union.extend_from_slice(&cf.blocks[bi].ranges);
        }
        let cur_coalesced = coalesce_cf_ranges(&cur_union);
        let cur_anchor = cur_coalesced
            .first()
            .map(|&(r1, c1, _, _)| (r1, c1))
            .unwrap_or((0, 0));
        let p_anchor = cf.blocks[pbi]
            .ranges
            .first()
            .map(|&(r1, c1, _, _)| (r1, c1))
            .unwrap_or((0, 0));

        // 仅当区域确实变化、或需要把多块碎片归并为单块时才写入
        let unchanged = valid_members.len() == 1 && cf.blocks[pbi].ranges == parsed;
        if unchanged {
            if idx == 0 {
                primary_tracked_uid = Some(puid);
            }
            continue;
        }
        let normalized_rule = cf_rule_for_anchor(
            &cf.blocks[pbi].rules[pri],
            p_anchor,
            cur_anchor,
            sheet_name,
        );
        let mut absorbed_uids = Vec::new();
        claimed_uids.insert(puid);
        for &pos in valid_members.iter().skip(1) {
            let uid = uid_map[&pos];
            if claimed_uids.insert(uid) {
                absorbed_uids.push(uid);
            }
        }
        if idx == 0 {
            primary_tracked_uid = Some(puid);
        }
        prepared.push(PreparedEdit {
            primary_uid: puid,
            absorbed_uids,
            new_ranges: parsed,
            normalized_rule,
            pivot: cf.blocks[pbi].pivot,
            is_primary_sel: idx == 0,
        });
    }

    if prepared.is_empty() {
        let pos = primary_tracked_uid.and_then(|want| {
            uid_map
                .iter()
                .find_map(|(&pos, &uid)| (uid == want).then_some(pos))
        });
        return (false, pos);
    }

    let mut absorbed_set: BTreeSet<usize> = BTreeSet::new();
    let mut primary_edit_by_uid: BTreeMap<usize, usize> = BTreeMap::new();
    for (ei, pe) in prepared.iter().enumerate() {
        primary_edit_by_uid.insert(pe.primary_uid, ei);
        for &au in &pe.absorbed_uids {
            absorbed_set.insert(au);
        }
        if pe.is_primary_sel {
            primary_tracked_uid = Some(pe.primary_uid);
        }
    }

    // 3. 重建 blocks，为每个规则保留 uid 映射，随后按原优先级顺序重新编号
    let mut new_blocks: Vec<sheetcore::cf::CfBlock> = Vec::with_capacity(cf.blocks.len() + prepared.len());
    let mut new_pos_by_uid: BTreeMap<usize, (usize, usize)> = BTreeMap::new();

    for (bi, blk) in cf.blocks.iter().enumerate() {
        let mut kept_rules: Vec<(usize, sheetcore::cf::CfRule)> = Vec::new();
        let mut edited_in_blk: Vec<usize> = Vec::new();
        for (ri, rule) in blk.rules.iter().enumerate() {
            let uid = uid_map[&(bi, ri)];
            if absorbed_set.contains(&uid) {
                continue;
            }
            if let Some(&ei) = primary_edit_by_uid.get(&uid) {
                edited_in_blk.push(ei);
            } else {
                kept_rules.push((uid, rule.clone()));
            }
        }
        if !kept_rules.is_empty() {
            let new_bi = new_blocks.len();
            let mut rules = Vec::with_capacity(kept_rules.len());
            for (new_ri, (uid, rule)) in kept_rules.into_iter().enumerate() {
                new_pos_by_uid.insert(uid, (new_bi, new_ri));
                rules.push(rule);
            }
            new_blocks.push(sheetcore::cf::CfBlock {
                ranges: blk.ranges.clone(),
                rules,
                pivot: blk.pivot,
            });
        }
        for ei in edited_in_blk {
            let pe = &prepared[ei];
            let new_bi = new_blocks.len();
            new_pos_by_uid.insert(pe.primary_uid, (new_bi, 0));
            new_blocks.push(sheetcore::cf::CfBlock {
                ranges: pe.new_ranges.clone(),
                rules: vec![pe.normalized_rule.clone()],
                pivot: pe.pivot,
            });
        }
    }

    cf.blocks = new_blocks;
    let surviving_order: Vec<(usize, usize)> = old_ordered_uids
        .into_iter()
        .filter_map(|uid| new_pos_by_uid.get(&uid).copied())
        .collect();
    let tracked = primary_tracked_uid.and_then(|uid| new_pos_by_uid.get(&uid).copied());
    let next_pos = normalize_cf_order_tracking(cf, &surviving_order, tracked);
    (true, next_pos)
}

/// 更新整组规则的内容（`kind` / `stop`）与应用区域：
/// - 共享多规则块时若区域变更自动拆分，不误改同块其它规则；
/// - 多块并集分组自动归并为单个干净的多区域 `CfBlock`，保持其余规则的相对优先级不变。
/// 返回更新后规则的新 `(block_idx, rule_idx)`。
pub(crate) fn update_cf_rule_group_in_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    members: &[(usize, usize)],
    new_ranges: Vec<(u32, u32, u32, u32)>,
    new_kind: sheetcore::cf::CfKind,
    new_stop: bool,
) -> Option<(usize, usize)> {
    let parsed = coalesce_cf_ranges(&new_ranges);
    if parsed.is_empty() || members.is_empty() {
        return None;
    }
    let &(pbi, pri) = members.first()?;
    if cf.blocks.get(pbi).and_then(|b| b.rules.get(pri)).is_none() {
        return None;
    }
    // Equal-looking duplicate rules can have different counting domains.
    // Preserve them when confirming or restyling the existing grouped scope.
    if matches!(new_kind, sheetcore::cf::CfKind::Dup { .. })
        && members.iter().all(|&(bi, ri)| cf.blocks.get(bi).and_then(|b| b.rules.get(ri))
            .is_some_and(|r| matches!(r.kind, sheetcore::cf::CfKind::Dup { .. })))
    {
        let ranges = members.iter().flat_map(|&(bi, _)| cf.blocks[bi].ranges.iter().copied())
            .collect::<Vec<_>>();
        if coalesce_cf_ranges(&ranges) == parsed {
            for &(bi, ri) in members {
                let rule = &mut cf.blocks[bi].rules[ri];
                rule.kind = new_kind.clone();
                rule.stop = new_stop;
            }
            return Some((pbi, pri));
        }
    }
    // 常见单块快捷路径
    if members.len() == 1 {
        let blk_len = cf.blocks[pbi].rules.len();
        let range_changed = cf.blocks[pbi].ranges != parsed;
        if blk_len > 1 && range_changed {
            let pivot = cf.blocks[pbi].pivot;
            let mut rule = cf.blocks[pbi].rules.remove(pri);
            rule.kind = new_kind;
            rule.stop = new_stop;
            let new_bi = cf.blocks.len();
            cf.blocks.push(sheetcore::cf::CfBlock {
                ranges: parsed,
                rules: vec![rule],
                pivot,
            });
            let ordered = cf_sorted_rule_entries(&cf.blocks);
            return normalize_cf_order_tracking(cf, &ordered, Some((new_bi, 0)));
        }
        let blk = &mut cf.blocks[pbi];
        blk.ranges = parsed;
        let rule = &mut blk.rules[pri];
        rule.kind = new_kind;
        rule.stop = new_stop;
        return Some((pbi, pri));
    }

    // 多块并集归并路径：先按稳定 uid 记录顺序，再将主项替换为归并后的单块并移除其余碎片
    let mut uid_map: BTreeMap<(usize, usize), usize> = BTreeMap::new();
    let mut next_uid = 0usize;
    for (bi, blk) in cf.blocks.iter().enumerate() {
        for ri in 0..blk.rules.len() {
            uid_map.insert((bi, ri), next_uid);
            next_uid += 1;
        }
    }
    let old_ordered_uids: Vec<usize> = cf_sorted_rule_entries(&cf.blocks)
        .into_iter()
        .filter_map(|pos| uid_map.get(&pos).copied())
        .collect();
    let puid = uid_map[&(pbi, pri)];
    let absorbed_uids: BTreeSet<usize> = members
        .iter()
        .skip(1)
        .filter_map(|pos| uid_map.get(pos).copied())
        .filter(|&uid| uid != puid)
        .collect();
    let primary_priority = cf.blocks[pbi].rules[pri].priority;
    let primary_pivot = cf.blocks[pbi].pivot;
    let updated_rule = sheetcore::cf::CfRule {
        kind: new_kind,
        stop: new_stop,
        priority: primary_priority,
    };

    let mut new_blocks: Vec<sheetcore::cf::CfBlock> = Vec::with_capacity(cf.blocks.len() + 1);
    let mut new_pos_by_uid: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    for (bi, blk) in cf.blocks.iter().enumerate() {
        let mut kept_rules: Vec<(usize, sheetcore::cf::CfRule)> = Vec::new();
        let mut saw_primary = false;
        for (ri, rule) in blk.rules.iter().enumerate() {
            let uid = uid_map[&(bi, ri)];
            if absorbed_uids.contains(&uid) {
                continue;
            }
            if uid == puid {
                saw_primary = true;
            } else {
                kept_rules.push((uid, rule.clone()));
            }
        }
        if !kept_rules.is_empty() {
            let new_bi = new_blocks.len();
            let mut rules = Vec::with_capacity(kept_rules.len());
            for (new_ri, (uid, rule)) in kept_rules.into_iter().enumerate() {
                new_pos_by_uid.insert(uid, (new_bi, new_ri));
                rules.push(rule);
            }
            new_blocks.push(sheetcore::cf::CfBlock {
                ranges: blk.ranges.clone(),
                rules,
                pivot: blk.pivot,
            });
        }
        if saw_primary {
            let new_bi = new_blocks.len();
            new_pos_by_uid.insert(puid, (new_bi, 0));
            new_blocks.push(sheetcore::cf::CfBlock {
                ranges: parsed.clone(),
                rules: vec![updated_rule.clone()],
                pivot: primary_pivot,
            });
        }
    }

    cf.blocks = new_blocks;
    let surviving_order: Vec<(usize, usize)> = old_ordered_uids
        .into_iter()
        .filter_map(|uid| new_pos_by_uid.get(&uid).copied())
        .collect();
    let tracked = new_pos_by_uid.get(&puid).copied();
    normalize_cf_order_tracking(cf, &surviving_order, tracked)
}

/// 批量修改单条规则应用区域：若目标规则与其它规则共享一个 `CfBlock`，自动拆分为独立块。
/// 返回 `(changed, primary_new_pos)`。
pub(crate) fn apply_cf_rule_ranges_in_sheet(
    cf: &mut sheetcore::cf::CfSheet,
    edits: &[(usize, usize, Vec<(u32, u32, u32, u32)>)],
) -> (bool, Option<(usize, usize)>) {
    let group_edits: Vec<(Vec<(usize, usize)>, Vec<(u32, u32, u32, u32)>)> = edits
        .iter()
        .map(|(bi, ri, ranges)| (vec![(*bi, *ri)], ranges.clone()))
        .collect();
    apply_cf_rule_group_ranges_in_sheet(cf, &group_edits, "")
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
        CfKind::Avg {
            above,
            equal,
            std_dev,
            ..
        } => {
            let dir = if *above { "Above" } else { "Below" };
            let eq = if *equal { " or Equal to" } else { "" };
            if *std_dev == 0 {
                format!("{dir}{eq} Average")
            } else {
                format!("{dir}{eq} Average by {std_dev} Std. Dev.")
            }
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

/// 在「应用于」列绘制数学并集风格的紧凑胶囊条（例如 `[A1:A7] ∪ [A13:A20]`，超出宽度时以 `+N` 收敛）。
/// 惰性执行 `Galley` 排版并在超出可用宽度后立即短路，悬浮时再构造完整提示文本。
#[allow(clippy::too_many_arguments)]
fn draw_cf_union_ranges_strip(
    ui: &mut egui::Ui,
    width: f32,
    range_labels: &[String],
    full_union: &str,
    range_count: usize,
    range_cells: u64,
    selected: bool,
    merged_blocks: bool,
    member_count: usize,
    pal: theme::ThemePalette,
) -> egui::Response {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width.max(72.0), 24.0), Sense::click());
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let bg = if hovered {
        pal.hover_on_page
    } else if selected {
        pal.grid_bg
    } else {
        pal.surface_subtle()
    };
    let border_col = if hovered || selected {
        pal.accent.gamma_multiply(0.6)
    } else {
        pal.card_border
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        4.0,
        bg,
        Stroke::new(1.0_f32, border_col),
        egui::StrokeKind::Inside,
    );

    let inner = rect.shrink2(Vec2::new(4.0, 2.0));
    let clip_painter = painter.with_clip_rect(inner);
    let chip_font = FontId::proportional(11.0);
    let op_font = ui_kit::ui_bold_in(ui.ctx(), 12.0);
    let chip_h = 17.0_f32;
    let chip_pad_x = 4.0_f32;
    let op_pad = 3.0_f32;
    let cy = inner.center().y;

    let op_galley = ui.fonts(|f| f.layout_no_wrap("∪".into(), op_font.clone(), pal.brand_ink()));
    let op_w = op_galley.size().x + op_pad * 2.0;

    // 按需逐个排版胶囊并在累计宽度超出可视区时立即短路，避免 100+ 分裂区域全部做 Galley 排版
    let n = range_labels.len();
    let mut fit_chips: Vec<(std::sync::Arc<egui::Galley>, f32)> = Vec::new();
    let mut first_chip_fallback: Option<std::sync::Arc<egui::Galley>> = None;
    let mut used_w = 0.0_f32;
    for (i, lbl) in range_labels.iter().enumerate() {
        let sep = if i > 0 { op_w } else { 0.0 };
        let g = ui.fonts(|f| f.layout_no_wrap(lbl.clone(), chip_font.clone(), pal.text));
        let chip_w = g.size().x + chip_pad_x * 2.0;
        let rem_after = n - (i + 1);
        let overflow_reserve = if rem_after > 0 {
            let ov_text = format!("+{rem_after}");
            let ov_g = ui.fonts(|f| f.layout_no_wrap(ov_text, chip_font.clone(), pal.brand_ink()));
            op_w + ov_g.size().x + chip_pad_x * 2.0
        } else {
            0.0
        };
        if used_w + sep + chip_w + overflow_reserve <= inner.width() {
            used_w += sep + chip_w;
            fit_chips.push((g, chip_w));
        } else {
            if i == 0 {
                first_chip_fallback = Some(g);
            }
            break;
        }
    }
    let fit_count = fit_chips.len();

    let paint_chip = |p: &egui::Painter,
                      x: f32,
                      w: f32,
                      galley: std::sync::Arc<egui::Galley>,
                      fill: Color32,
                      stroke: Color32| {
        let cr = Rect::from_min_size(egui::pos2(x, cy - chip_h * 0.5), Vec2::new(w, chip_h));
        p.rect(
            cr,
            3.0,
            fill,
            Stroke::new(1.0_f32, stroke),
            egui::StrokeKind::Inside,
        );
        let text_pos = egui::pos2(
            cr.left() + chip_pad_x,
            cy - galley.size().y * 0.5,
        );
        p.galley(text_pos, galley, pal.text);
    };

    let mut x = inner.left();
    let chip_fill = pal.grid_bg;
    let chip_stroke = pal.card_border.gamma_multiply(0.85);
    let ov_fill = pal.accent.gamma_multiply(0.14);
    let ov_stroke = pal.accent.gamma_multiply(0.45);

    if fit_count == 0
        && let Some(first_g) = first_chip_fallback
    {
        // 极端窄宽兜底：展示首段截断胶囊 + ∪ + `+N`
        let rem = n - 1;
        let ov_galley = if rem > 0 {
            Some(ui.fonts(|f| {
                f.layout_no_wrap(format!("+{rem}"), chip_font.clone(), pal.brand_ink())
            }))
        } else {
            None
        };
        let ov_total = ov_galley
            .as_ref()
            .map_or(0.0, |g| op_w + g.size().x + chip_pad_x * 2.0);
        let first_w = (inner.width() - ov_total).max(28.0);
        let cr = Rect::from_min_size(egui::pos2(x, cy - chip_h * 0.5), Vec2::new(first_w, chip_h));
        clip_painter.rect(
            cr,
            3.0,
            chip_fill,
            Stroke::new(1.0_f32, chip_stroke),
            egui::StrokeKind::Inside,
        );
        let chip_clip = clip_painter.with_clip_rect(cr.shrink2(Vec2::new(2.0, 0.0)));
        chip_clip.galley(
            egui::pos2(cr.left() + chip_pad_x, cy - first_g.size().y * 0.5),
            first_g,
            pal.text,
        );
        x += first_w;
        if let Some(ov_g) = ov_galley {
            clip_painter.galley(
                egui::pos2(x + op_pad, cy - op_galley.size().y * 0.5),
                op_galley.clone(),
                pal.brand_ink(),
            );
            x += op_w;
            let ov_w = ov_g.size().x + chip_pad_x * 2.0;
            paint_chip(&clip_painter, x, ov_w, ov_g, ov_fill, ov_stroke);
        }
    } else {
        for (i, (chip_g, chip_w)) in fit_chips.into_iter().enumerate() {
            if i > 0 {
                clip_painter.galley(
                    egui::pos2(x + op_pad, cy - op_galley.size().y * 0.5),
                    op_galley.clone(),
                    pal.brand_ink(),
                );
                x += op_w;
            }
            paint_chip(&clip_painter, x, chip_w, chip_g, chip_fill, chip_stroke);
            x += chip_w;
        }
        let rem = n - fit_count;
        if rem > 0 {
            clip_painter.galley(
                egui::pos2(x + op_pad, cy - op_galley.size().y * 0.5),
                op_galley.clone(),
                pal.brand_ink(),
            );
            x += op_w;
            let ov_g = ui.fonts(|f| {
                f.layout_no_wrap(format!("+{rem}"), chip_font.clone(), pal.brand_ink())
            });
            let ov_w = ov_g.size().x + chip_pad_x * 2.0;
            paint_chip(&clip_painter, x, ov_w, ov_g, ov_fill, ov_stroke);
        }
    }

    let aria_label = full_union.to_owned();
    resp.widget_info(move || {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, aria_label.clone())
    });

    if hovered {
        let mut tip_lines = vec![if en {
            format!("Union range ({range_count} areas, {range_cells} cells): {full_union}")
        } else {
            format!("并集区域（{range_count} 段，共 {range_cells} 格）：{full_union}")
        }];
        if merged_blocks && member_count > 1 {
            tip_lines.push(if en {
                format!("Grouped {member_count} split fragments of the same rule into one union")
            } else {
                format!("已自动将拆分的 {member_count} 段相同规则以并集形式合并显示")
            });
        }
        tip_lines.push(
            tr(
                "点击编辑并集区域，或点「定位」在工作表中同时选中全部区域",
                "Click to edit ranges, or click Go To to select all union areas",
            )
            .into(),
        );
        resp.on_hover_text(tip_lines.join("\n"))
    } else {
        resp
    }
}

#[derive(Clone)]
struct CfMgrPreparedRow {
    rule: sheetcore::cf::CfRule,
    base_sqref: String,
    range_labels: Vec<String>,
    range_cells: u64,
    desc: String,
    subtitle: Option<String>,
    fmt_tip: String,
    supports_stop: bool,
    search_haystack: String,
}

#[derive(Clone)]
struct CfMgrPreparedSheet {
    key: (u64, u64, u64, u64, bool, usize, usize),
    groups: Vec<CfRuleGroup>,
    rows: Vec<CfMgrPreparedRow>,
}

#[derive(Clone, Default)]
struct CfMgrSheetCountsCache {
    doc_key: (u64, u64, u64),
    counts: std::collections::HashMap<u64, usize>,
}

#[derive(Clone, Default)]
struct CfMgrRowHeightsCache {
    key: (u64, u64, u64, u64, bool, u32, usize),
    heights: Vec<f32>,
}

fn build_cf_mgr_prepared_sheet(
    key: (u64, u64, u64, u64, bool, usize, usize),
    blocks: &[sheetcore::cf::CfBlock],
    dxfs: &[sheetcore::cf::Dxf],
    sheet_name: &str,
) -> CfMgrPreparedSheet {
    let groups = cf_united_rule_groups(blocks, dxfs, sheet_name);
    let mut rows = Vec::with_capacity(groups.len());
    for g in &groups {
        let (bi, ri) = g.primary;
        let blk = &blocks[bi];
        let p_anchor = blk
            .ranges
            .first()
            .map(|&(r1, c1, _, _)| (r1, c1))
            .unwrap_or((0, 0));
        let g_anchor = g
            .ranges
            .first()
            .map(|&(r1, c1, _, _)| (r1, c1))
            .unwrap_or(p_anchor);
        let rule = cf_rule_for_anchor(&blk.rules[ri], p_anchor, g_anchor, sheet_name);
        let range_labels: Vec<String> = g.ranges.iter().map(|&r| format_single_cf_range(r)).collect();
        let base_sqref = range_labels.join(" ∪ ");
        let sq_space = range_labels.join(" ");
        let range_cells = cf_range_cell_count(&g.ranges);
        let supports_stop = rule.kind.dxf_id().is_some();
        let dxf = rule.kind.dxf_id().and_then(|id| dxfs.get(id));
        let desc = describe_cf_kind(&rule.kind);
        let subtitle = cf_rule_subtitle(&rule.kind, dxf, blk.pivot);
        let fmt_tip = cf_format_tooltip(&rule.kind, dxfs);
        let mut search_haystack = String::with_capacity(
            desc.len() + base_sqref.len() + sq_space.len() + subtitle.as_ref().map_or(0, String::len) + 4,
        );
        search_haystack.push_str(&desc.to_ascii_lowercase());
        search_haystack.push('\n');
        search_haystack.push_str(&base_sqref.to_ascii_lowercase());
        search_haystack.push('\n');
        search_haystack.push_str(&sq_space.to_ascii_lowercase());
        if let Some(sub) = &subtitle {
            search_haystack.push('\n');
            search_haystack.push_str(&sub.to_ascii_lowercase());
        }
        rows.push(CfMgrPreparedRow {
            rule,
            base_sqref,
            range_labels,
            range_cells,
            desc,
            subtitle,
            fmt_tip,
            supports_stop,
            search_haystack,
        });
    }
    CfMgrPreparedSheet { key, groups, rows }
}

const CF_MGR_WINDOW: &str = "cf_rules_manager";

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

    // 按 (doc_uid, wb_epoch, doc_gen, sheet_id, lang, blocks_len, dxfs_len) 缓存并集分组与展示文本，
    // 悬停/滚屏/切换选中行时零重复分组、零重复公式平移与区域格式化。
    let prep_cache_id = egui::Id::new("cf_mgr_prepared_sheet_cache");
    let prep_key = (
        state.doc_uid,
        state.wb_epoch,
        state.doc_gen,
        state.sheet_id,
        en,
        state.blocks.len(),
        state.dxfs.len(),
    );
    let prepared: std::sync::Arc<CfMgrPreparedSheet> = if let Some(hit) = ctx.data(|d| {
        d.get_temp::<std::sync::Arc<CfMgrPreparedSheet>>(prep_cache_id)
            .filter(|c| c.key == prep_key)
    }) {
        hit
    } else {
        let built = std::sync::Arc::new(build_cf_mgr_prepared_sheet(
            prep_key,
            state.blocks,
            state.dxfs,
            state.sheet_name,
        ));
        ctx.data_mut(|d| d.insert_temp(prep_cache_id, built.clone()));
        built
    };
    let all_groups = &prepared.groups;
    let prep_rows = &prepared.rows;
    let total_rules = all_groups.len();
    let sel_hit_flags: Vec<bool> = all_groups
        .iter()
        .map(|g| cf_range_lists_intersect(&g.ranges, state.sel_rects))
        .collect();
    let sel_hit_count = sel_hit_flags.iter().filter(|&&h| h).count();

    let current = (state.doc_uid, state.wb_epoch, state.doc_gen);
    if ui_st.checked != Some(current) {
        if !ui_st.range_drafts.is_empty() {
            let mut old = std::mem::take(&mut ui_st.range_drafts);
            for g in all_groups {
                if let Some((source, draft)) = old.remove(&g.primary)
                    && source.matches(
                        state.doc_uid, state.sheet_id, state.blocks, state.dxfs, &g.members,
                    )
                {
                    ui_st.range_drafts.insert(g.primary, (source, draft));
                }
            }
        }
        ui_st.checked = Some(current);
    }
    let capture = |g: &CfRuleGroup| std::sync::Arc::new(CfDraftSource::capture(
        state.doc_uid, state.sheet_id, state.blocks, state.dxfs, &g.members,
    ));
    if let Some(editing) = ui_st.editing_range_for
        && !all_groups.iter().any(|g| g.primary == editing)
    {
        ui_st.editing_range_for = None;
    }

    // 结合范围筛选与关键词搜索得到当前可见并集分组列表（直接查预构建的 lowercase search_haystack）
    let needle = ui_st.search.trim().to_ascii_lowercase();
    let visible_groups: Vec<usize> = all_groups
        .iter()
        .enumerate()
        .filter(|&(gi, _)| {
            if ui_st.scope == CfMgrScope::CurrentSelection && !sel_hit_flags[gi] {
                return false;
            }
            needle.is_empty() || prep_rows[gi].search_haystack.contains(&needle)
        })
        .map(|(gi, _)| gi)
        .collect();

    let previous_selection = ui_st.selected;
    // 选中行始终保持有效：若空或已不在当前可见列表，默认选中首条可见规则；
    // 若指向组内任意成员则规范化到该组的 primary。
    if let Some(sel) = ui_st.selected {
        if let Some(&gi) = visible_groups
            .iter()
            .find(|&&gi| all_groups[gi].members.contains(&sel))
        {
            ui_st.selected = Some(all_groups[gi].primary);
        } else {
            ui_st.selected = visible_groups.first().map(|&gi| all_groups[gi].primary);
        }
    } else {
        ui_st.selected = visible_groups.first().map(|&gi| all_groups[gi].primary);
    }

    let sel_vis_pos = ui_st.selected.and_then(|sel| {
        visible_groups
            .iter()
            .position(|&gi| all_groups[gi].primary == sel)
    });
    // Host commands and filters may both move the selected rule. Keep manual
    // scrolling independent once the requested row has actually been drawn.
    let mut reveal_rule =
        sel_vis_pos.filter(|_| ui_st.reveal_pending || previous_selection != ui_st.selected);
    let sel_group = sel_vis_pos.map(|p| &all_groups[visible_groups[p]]);
    let can_move_up = sel_vis_pos.is_some_and(|p| p > 0);
    let can_move_down = sel_vis_pos.is_some_and(|p| p + 1 < visible_groups.len());

    // 键盘快捷键（无输入框聚焦且无弹窗打开时生效）
    let mut open = true;
    let mut switch_sheet: Option<usize> = None;
    let mut del: Option<Vec<(usize, usize)>> = None;
    let mut dup: Option<Vec<(usize, usize)>> = None;
    let mut edit_req: Option<Vec<(usize, usize)>> = None;
    let mut toggle_stop: Option<(Vec<(usize, usize)>, bool)> = None;
    let mut immediate_range_apply: Option<(CfRangeEdit, (usize, usize))> = None;
    let mut batch_apply_all = false;
    let mut revert_drafts = false;
    let mut reorder_req: Option<(Vec<(usize, usize)>, Vec<(usize, usize)>, bool)> = None;
    let mut goto_ranges: Option<Vec<(u32, u32, u32, u32)>> = None;
    let mut want_new = false;
    let mut want_clear_sel = false;
    let mut want_clear_all = false;

    // 管理器不锁表格：用户点回表格后，Delete / 方向键 / Esc 归表格，不得再改到规则。
    let owns_keys = !state.rule_dlg_open && ui_kit::companion_active(ctx, CF_MGR_WINDOW);
    let any_popup_open = ctx.memory(|m| m.any_popup_open());
    let any_text_focused = ctx.wants_keyboard_input();
    if owns_keys && !any_popup_open && !any_text_focused {
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            if let Some(editing) = ui_st.editing_range_for.take() {
                ui_st.range_drafts.remove(&editing);
                ui_st.focus_range_edit = None;
            } else {
                open = false;
            }
        } else if let Some(pos) = sel_vis_pos {
            let cur_g = &all_groups[visible_groups[pos]];
            if ctx.input_mut(|i| i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowUp))
                && can_move_up
            {
                let prev_g = &all_groups[visible_groups[pos - 1]];
                reorder_req = Some((cur_g.members.clone(), prev_g.members.clone(), true));
            } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowDown))
                && can_move_down
            {
                let next_g = &all_groups[visible_groups[pos + 1]];
                reorder_req = Some((cur_g.members.clone(), next_g.members.clone(), false));
            } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp))
                && pos > 0
            {
                ui_st.selected = Some(all_groups[visible_groups[pos - 1]].primary);
                reveal_rule = Some(pos - 1);
            } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown))
                && pos + 1 < visible_groups.len()
            {
                ui_st.selected = Some(all_groups[visible_groups[pos + 1]].primary);
                reveal_rule = Some(pos + 1);
            } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Delete)) {
                del = Some(cur_g.members.clone());
            }
        }
    }

    let sel_sqref_text = format_cf_union_ranges(state.sel_rects);
    let win_w = if en { 720.0_f32 } else { 660.0_f32 };

    let mut window = ui_kit::window(
        ctx,
        tr("条件格式规则管理器", "Conditional Formatting Rules Manager"),
        win_w,
    )
    .id_salt(CF_MGR_WINDOW)
    .open(&mut open)
    .default_width(win_w)
    .min_width(480.0)
    .resizable(true);
    // 规则编辑框按规则位置记录目标，打开期间管理器必须锁住，防止删改规则后写错对象。
    if !state.rule_dlg_open {
        window = window.beside_grid();
    }
    window.show(ctx, |ui| {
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
                    let other_sheets: Vec<(usize, &sheetcore::Sheet)> = state
                        .all_sheets
                        .iter()
                        .enumerate()
                        .filter(|&(idx, s)| !s.hidden && idx != state.sheet_idx)
                        .collect();
                    if !other_sheets.is_empty() {
                        ui.separator();
                        let counts_id = egui::Id::new("cf_mgr_sheet_counts_cache");
                        let doc_key = (state.doc_uid, state.wb_epoch, state.doc_gen);
                        let mut counts_cache: CfMgrSheetCountsCache = ui
                            .ctx()
                            .data_mut(|d| {
                                d.get_temp::<CfMgrSheetCountsCache>(counts_id)
                                    .filter(|c| c.doc_key == doc_key)
                                    .unwrap_or(CfMgrSheetCountsCache {
                                        doc_key,
                                        counts: std::collections::HashMap::new(),
                                    })
                            });
                        for (idx, sh) in other_sheets {
                            let rule_count = *counts_cache.counts.entry(sh.identity).or_insert_with(|| {
                                if sh.cf.blocks.is_empty() {
                                    0
                                } else {
                                    cf_united_rule_groups(&sh.cf.blocks, &sh.cf.dxfs, &sh.name).len()
                                }
                            });
                            let lbl = if en {
                                format!("Sheet: {} ({})", sh.name, rule_count)
                            } else {
                                format!("工作表：{}（{}）", sh.name, rule_count)
                            };
                            if ui_kit::combo_option_row(ui, &lbl, false, scope_row_w).clicked() {
                                *switch_sheet = Some(idx);
                                *close = true;
                            }
                        }
                        ui.ctx().data_mut(|d| d.insert_temp(counts_id, counts_cache));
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
            let has_sel = sel_group.is_some();
            ui.add_enabled_ui(has_sel, |ui| {
                if ui_kit::compact_button(ui, tr("编辑", "Edit Rule")).clicked()
                    && let Some(g) = sel_group
                {
                    edit_req = Some(g.members.clone());
                }
                if ui_kit::compact_button(ui, tr("复制", "Duplicate")).clicked()
                    && let Some(g) = sel_group
                {
                    dup = Some(g.members.clone());
                }
                if ui_kit::compact_danger_button(ui, tr("删除", "Delete")).clicked()
                    && let Some(g) = sel_group
                {
                    del = Some(g.members.clone());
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
                    let cur_g = &all_groups[visible_groups[pos]];
                    let prev_g = &all_groups[visible_groups[pos - 1]];
                    reorder_req = Some((cur_g.members.clone(), prev_g.members.clone(), true));
                }
            });
            ui.add_enabled_ui(can_move_down, |ui| {
                if ui_kit::compact_button(ui, tr("下移", "Move Down"))
                    .on_hover_text(tr("降低规则优先级 (Alt+↓)", "Move rule down (Alt+Down)"))
                    .clicked()
                    && let Some(pos) = sel_vis_pos
                {
                    let cur_g = &all_groups[visible_groups[pos]];
                    let next_g = &all_groups[visible_groups[pos + 1]];
                    reorder_req = Some((cur_g.members.clone(), next_g.members.clone(), false));
                }
            });
            let sel_has_ranges = sel_group.is_some_and(|g| !g.ranges.is_empty());
            ui.add_enabled_ui(sel_has_ranges, |ui| {
                if ui_kit::compact_button(ui, tr("定位", "Go To"))
                    .on_hover_text(tr("在工作表中选中该规则的应用区域（含全部并集片段）", "Select all target ranges of this rule on the sheet"))
                    .clicked()
                    && let Some(g) = sel_group
                {
                    goto_ranges = Some(g.ranges.clone());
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
                if ui_kit::state_view_with_action(
                    ui,
                    ui_kit::StateKind::Empty,
                    crate::ui_icons::Icon::Cf,
                    tr("当前工作表暂无条件格式规则", "No Conditional Formatting Rules"),
                    tr(
                        "创建高亮、数据条、色阶、图标集或自定义公式规则，自动标记关键数据。",
                        "Add highlight, data bar, color scale, icon set, or formula rules to highlight key data.",
                    ),
                    Some(tr("+ 新建规则", "+ New Rule")),
                ) {
                    want_new = true;
                }
            });
        } else if visible_groups.is_empty() {
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                if !ui_st.search.trim().is_empty() {
                    let detail = if en {
                        format!("No rules match \"{}\".", ui_st.search.trim())
                    } else {
                        format!("没有匹配「{}」的条件格式规则。", ui_st.search.trim())
                    };
                    if ui_kit::state_view_with_action(
                        ui,
                        ui_kit::StateKind::Empty,
                        crate::ui_icons::Icon::Find,
                        tr("未找到匹配的规则", "No Matching Rules"),
                        &detail,
                        Some(tr("清除筛选条件", "Clear Filter")),
                    ) {
                        ui_st.search.clear();
                    }
                } else {
                    let detail = if en {
                        format!(
                            "No rules intersect the current selection ({sel_sqref_text}). This worksheet has {total_rules} rule(s)."
                        )
                    } else {
                        format!(
                            "当前选定区域（{sel_sqref_text}）没有命中的规则，当前工作表共有 {total_rules} 条规则。"
                        )
                    };
                    if ui_kit::state_view_with_action(
                        ui,
                        ui_kit::StateKind::Empty,
                        crate::ui_icons::Icon::Cf,
                        tr("当前选区无条件格式规则", "No Rules in Current Selection"),
                        &detail,
                        Some(tr("查看当前工作表全部规则", "Show All Rules on This Worksheet")),
                    ) {
                        ui_st.scope = CfMgrScope::CurrentSheet;
                    }
                }
            });
        } else {
            let screen_h = ui.ctx().screen_rect().height();
            let overhead = if compact { 256.0 } else { 260.0 } + banner_h;
            let scroll_max_h = (screen_h - overhead).clamp(96.0, 360.0);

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
                    let col_range_w = (inner_w * 0.27).clamp(164.0, 224.0);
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
                    let default_row_h = if compact { 66.0_f32 } else { 42.0_f32 };
                    let heights_id = egui::Id::new(("cf_mgr_row_heights", state.sheet_id));
                    let heights_key = (
                        state.doc_uid,
                        state.wb_epoch,
                        state.doc_gen,
                        state.sheet_id,
                        compact,
                        (table_w.round() as u32),
                        visible_groups.len(),
                    );
                    let mut heights_cache = ui.ctx().data(|d| {
                        d.get_temp::<CfMgrRowHeightsCache>(heights_id)
                            .filter(|c| c.key == heights_key && c.heights.len() == visible_groups.len())
                            .unwrap_or_else(|| CfMgrRowHeightsCache {
                                key: heights_key,
                                heights: vec![default_row_h; visible_groups.len()],
                            })
                    });
                    let mut prefix_y = Vec::with_capacity(visible_groups.len() + 1);
                    prefix_y.push(0.0_f32);
                    for &h in &heights_cache.heights {
                        prefix_y.push(prefix_y.last().copied().unwrap_or(0.0) + h);
                    }
                    let total_list_h = prefix_y.last().copied().unwrap_or(0.0);

                    let mut area = egui::ScrollArea::vertical()
                        .id_salt("cf_mgr_scroll")
                        .min_scrolled_height(0.0)
                        .max_height(scroll_max_h)
                        .auto_shrink([false, true]);
                    if let Some(i) = reveal_rule.filter(|&i| i + 1 < prefix_y.len()) {
                        let id = ui.make_persistent_id(egui::Id::new("cf_mgr_scroll"));
                        let y = egui::scroll_area::State::load(ui.ctx(), id).unwrap_or_default().offset.y;
                        let height = ui.available_height().min(scroll_max_h).max(default_row_h);
                        let next = y.min(prefix_y[i]).max(prefix_y[i + 1] - height).max(0.0);
                        area = area.vertical_scroll_offset(next);
                        ui_st.reveal_pending = false;
                    }
                    area.show_viewport(ui, |ui, viewport| {
                            ui.visuals_mut().widgets = base_widgets;
                            ui.spacing_mut().item_spacing.y = 0.0;
                            ui.set_min_width(table_w);

                            let overscan = default_row_h * 2.0;
                            let vis_min = (viewport.min.y - overscan).max(0.0);
                            let vis_max = viewport.max.y + overscan;
                            let first_vis = prefix_y
                                .partition_point(|&y| y < vis_min)
                                .saturating_sub(1)
                                .min(visible_groups.len());
                            let last_vis = prefix_y
                                .partition_point(|&y| y <= vis_max)
                                .min(visible_groups.len());
                            let top_skip = prefix_y.get(first_vis).copied().unwrap_or(0.0);
                            let bottom_skip = (total_list_h
                                - prefix_y.get(last_vis).copied().unwrap_or(total_list_h))
                            .max(0.0);
                            if top_skip > 0.0 {
                                ui.add_space(top_skip);
                            }

                            for vis_idx in first_vis..last_vis {
                                let gi = visible_groups[vis_idx];
                                let group = &all_groups[gi];
                                let prep_row = &prep_rows[gi];
                                let (bi, ri) = group.primary;
                                let rule = &prep_row.rule;
                                let selected = ui_st.selected == Some(group.primary);
                                let hits_sel = sel_hit_flags[gi];
                                let base_sqref = &prep_row.base_sqref;
                                let mut edit_sqref = ui_st
                                    .range_drafts
                                    .get(&group.primary)
                                    .map(|(_, d)| d.clone())
                                    .unwrap_or_else(|| base_sqref.clone());
                                let is_modified = edit_sqref.trim() != base_sqref.as_str();
                                let is_valid = if is_modified {
                                    !parse_cf_sqref_input(&edit_sqref).is_empty()
                                } else {
                                    !group.ranges.is_empty()
                                };
                                let is_union_multi = group.ranges.len() > 1;
                                let edit_id = egui::Id::new((
                                    "cf_mgr_sqref",
                                    state.sheet_id,
                                    bi,
                                    ri,
                                ));
                                let show_union_chips = is_union_multi
                                    && !is_modified
                                    && ui_st.editing_range_for != Some(group.primary)
                                    && !ui.ctx().memory(|m| m.has_focus(edit_id));
                                let supports_stop = prep_row.supports_stop;
                                let desc = prep_row.desc.as_str();
                                let subtitle = &prep_row.subtitle;
                                let fmt_tip = prep_row.fmt_tip.as_str();
                                let global_rank = gi + 1;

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
                                                                    egui::RichText::new(desc)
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
                                                                            .size(ui_kit::T_SMALL)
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
                                                let fresp = fresp.on_hover_text(fmt_tip);
                                                presp.union(txt_resp).union(fresp)
                                            });
                                            if top_resp.inner.double_clicked() {
                                                ui_st.selected = Some(group.primary);
                                                edit_req = Some(group.members.clone());
                                            } else if top_resp.inner.clicked() {
                                                ui_st.selected = Some(group.primary);
                                            }

                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                let lbl = ui.label(
                                                    egui::RichText::new(tr("应用于", "Applies to"))
                                                        .size(ui_kit::T_SMALL)
                                                        .color(pal.text_weak),
                                                );
                                                if show_union_chips {
                                                    let strip_resp = draw_cf_union_ranges_strip(
                                                        ui,
                                                        156.0,
                                                        &prep_row.range_labels,
                                                        &prep_row.base_sqref,
                                                        group.ranges.len(),
                                                        prep_row.range_cells,
                                                        selected,
                                                        group.merged_blocks,
                                                        group.members.len(),
                                                        pal,
                                                    );
                                                    if strip_resp.clicked() {
                                                        ui_st.selected = Some(group.primary);
                                                        ui_st.editing_range_for =
                                                            Some(group.primary);
                                                        ui_st.focus_range_edit =
                                                            Some(group.primary);
                                                    }
                                                } else {
                                                    let esc_before = ui.input(|i| {
                                                        i.key_pressed(egui::Key::Escape)
                                                    });
                                                    let te_resp = ui_kit::singleline_edit_with_id(
                                                        ui,
                                                        edit_id,
                                                        &mut edit_sqref,
                                                        |te| te.desired_width(156.0),
                                                    )
                                                    .labelled_by(lbl.id);
                                                    if ui_st.focus_range_edit
                                                        == Some(group.primary)
                                                    {
                                                        te_resp.request_focus();
                                                        ui_st.focus_range_edit = None;
                                                    }
                                                    if te_resp.gained_focus() || te_resp.clicked() {
                                                        ui_st.selected = Some(group.primary);
                                                    }
                                                    if te_resp.changed() {
                                                        if edit_sqref.trim() == base_sqref {
                                                            ui_st.range_drafts.remove(&group.primary);
                                                        } else {
                                                            ui_st.range_drafts.insert(
                                                                group.primary,
                                                                (
                                                                    capture(group),
                                                                    edit_sqref.clone(),
                                                                ),
                                                            );
                                                        }
                                                    }
                                                    if esc_before
                                                        && (te_resp.has_focus()
                                                            || te_resp.lost_focus())
                                                    {
                                                        ui_st.range_drafts.remove(&group.primary);
                                                        ui_st.editing_range_for = None;
                                                        te_resp.surrender_focus();
                                                    } else if is_modified
                                                        && is_valid
                                                        && ui_kit::text_edit_enter_submitted(
                                                            ui, &te_resp,
                                                        )
                                                    {
                                                        ui_st.editing_range_for = None;
                                                        immediate_range_apply = Some((
                                                            CfRangeEdit {
                                                                members: group.members.clone(),
                                                                sqref: edit_sqref.clone(),
                                                            },
                                                            group.primary,
                                                        ));
                                                    } else if te_resp.lost_focus() && !is_modified {
                                                        if ui_st.editing_range_for
                                                            == Some(group.primary)
                                                        {
                                                            ui_st.editing_range_for = None;
                                                        }
                                                    }
                                                    if !is_valid {
                                                        ui.painter().rect_stroke(
                                                            te_resp.rect,
                                                            4.0,
                                                            Stroke::new(1.2_f32, pal.err_fg),
                                                            egui::StrokeKind::Inside,
                                                        );
                                                    }
                                                }
                                                if supports_stop {
                                                    let mut stop_v = rule.stop;
                                                    let cb = ui.checkbox(
                                                        &mut stop_v,
                                                        tr("命中即停", "Stop If True"),
                                                    );
                                                    if cb.changed() {
                                                        ui_st.selected = Some(group.primary);
                                                        toggle_stop =
                                                            Some((group.members.clone(), stop_v));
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
                                                                    egui::RichText::new(desc)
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
                                                                            .size(ui_kit::T_SMALL)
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
                                                let fresp = fresp.on_hover_text(fmt_tip);

                                                let click_band = presp.union(txt_resp).union(fresp);
                                                if click_band.hovered() {
                                                    ui.ctx().set_cursor_icon(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                }
                                                if click_band.double_clicked() {
                                                    ui_st.selected = Some(group.primary);
                                                    edit_req = Some(group.members.clone());
                                                } else if click_band.clicked() {
                                                    ui_st.selected = Some(group.primary);
                                                }

                                                // 列 4：应用于区域（多区域以数学并集胶囊展示，点击进入就地编辑；回车应用，支持 ∪/逗号/空格）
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
                                                        if show_union_chips {
                                                            let strip_resp =
                                                                draw_cf_union_ranges_strip(
                                                                    ui,
                                                                    input_w,
                                                                    &prep_row.range_labels,
                                                                    &prep_row.base_sqref,
                                                                    group.ranges.len(),
                                                                    prep_row.range_cells,
                                                                    selected,
                                                                    group.merged_blocks,
                                                                    group.members.len(),
                                                                    pal,
                                                                );
                                                            if strip_resp.clicked() {
                                                                ui_st.selected =
                                                                    Some(group.primary);
                                                                ui_st.editing_range_for =
                                                                    Some(group.primary);
                                                                ui_st.focus_range_edit =
                                                                    Some(group.primary);
                                                            }
                                                        } else {
                                                            let esc_before = ui.input(|i| {
                                                                i.key_pressed(egui::Key::Escape)
                                                            });
                                                            let te_resp =
                                                                ui_kit::singleline_edit_with_id(
                                                                    ui,
                                                                    edit_id,
                                                                    &mut edit_sqref,
                                                                    |te| te.desired_width(input_w),
                                                                );
                                                            if ui_st.focus_range_edit
                                                                == Some(group.primary)
                                                            {
                                                                te_resp.request_focus();
                                                                ui_st.focus_range_edit = None;
                                                            }
                                                            if te_resp.gained_focus()
                                                                || te_resp.clicked()
                                                            {
                                                                ui_st.selected =
                                                                    Some(group.primary);
                                                            }
                                                            if te_resp.changed() {
                                                                if edit_sqref.trim() == base_sqref {
                                                                    ui_st
                                                                        .range_drafts
                                                                        .remove(&group.primary);
                                                                } else {
                                                                    ui_st.range_drafts.insert(
                                                                        group.primary,
                                                                        (
                                                                            capture(group),
                                                                            edit_sqref.clone(),
                                                                        ),
                                                                    );
                                                                }
                                                            }
                                                            if esc_before
                                                                && (te_resp.has_focus()
                                                                    || te_resp.lost_focus())
                                                            {
                                                                ui_st
                                                                    .range_drafts
                                                                    .remove(&group.primary);
                                                                ui_st.editing_range_for = None;
                                                                te_resp.surrender_focus();
                                                            } else if is_modified
                                                                && is_valid
                                                                && ui_kit::text_edit_enter_submitted(
                                                                    ui, &te_resp,
                                                                )
                                                            {
                                                                ui_st.editing_range_for = None;
                                                                immediate_range_apply = Some((
                                                                    CfRangeEdit {
                                                                        members: group
                                                                            .members
                                                                            .clone(),
                                                                        sqref: edit_sqref.clone(),
                                                                    },
                                                                    group.primary,
                                                                ));
                                                            } else if te_resp.lost_focus()
                                                                && !is_modified
                                                                && ui_st.editing_range_for
                                                                    == Some(group.primary)
                                                            {
                                                                ui_st.editing_range_for = None;
                                                            }
                                                            if !is_valid {
                                                                ui.painter().rect_stroke(
                                                                    te_resp.rect,
                                                                    4.0,
                                                                    Stroke::new(
                                                                        1.2_f32,
                                                                        pal.err_fg,
                                                                    ),
                                                                    egui::StrokeKind::Inside,
                                                                );
                                                                let _ = te_resp.on_hover_text(tr(
                                                                    "区域无效，请使用 A1:B10 或 ∪/逗号/空格分隔多区域",
                                                                    "Invalid range. Use A1:B10 or separate union ranges with ∪, comma, or space.",
                                                                ));
                                                            } else if is_modified {
                                                                ui.painter().rect_stroke(
                                                                    te_resp.rect,
                                                                    4.0,
                                                                    Stroke::new(
                                                                        1.2_f32,
                                                                        pal.accent,
                                                                    ),
                                                                    egui::StrokeKind::Inside,
                                                                );
                                                                let _ = te_resp.on_hover_text(tr(
                                                                    "按 Enter 应用修改，或按 Esc 还原",
                                                                    "Press Enter to apply, or Esc to revert.",
                                                                ));
                                                            }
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
                                                            if sel_sqref_text == *base_sqref {
                                                                ui_st
                                                                    .range_drafts
                                                                    .remove(&group.primary);
                                                                ui_st.editing_range_for = None;
                                                            } else {
                                                                ui_st.range_drafts.insert(
                                                                    group.primary,
                                                                    (
                                                                        capture(group),
                                                                        sel_sqref_text.clone(),
                                                                    ),
                                                                );
                                                                ui_st.editing_range_for =
                                                                    Some(group.primary);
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
                                                                ui_st.selected =
                                                                    Some(group.primary);
                                                                toggle_stop = Some((
                                                                    group.members.clone(),
                                                                    stop_v,
                                                                ));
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
                                if let Some(slot_h) = heights_cache.heights.get_mut(vis_idx) {
                                    let measured_h = row_rect.height().max(24.0);
                                    if (*slot_h - measured_h).abs() > 0.5 {
                                        *slot_h = measured_h;
                                    }
                                }
                            }
                            if bottom_skip > 0.0 {
                                ui.add_space(bottom_skip);
                            }
                        });
                    ui.ctx().data_mut(|d| d.insert_temp(heights_id, heights_cache));
                });
        }

        // ---- 5. 底部汇总栏与批量应用/关闭按钮 ----
        let pending_count = ui_st.range_drafts.len();
        let invalid_draft_count = ui_st
            .range_drafts
            .values()
            .filter(|(_, draft)| parse_cf_sqref_input(draft).is_empty())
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
        ui_st.editing_range_for = None;
    }
    if let Some((edit, _)) = immediate_range_apply {
        actions.push(CfManagerAction::ApplyRanges(vec![edit]));
    } else if batch_apply_all {
        let mut edits = Vec::new();
        for (&primary, (_, draft)) in &ui_st.range_drafts {
            if !parse_cf_sqref_input(draft).is_empty()
                && let Some(g) = all_groups.iter().find(|g| g.primary == primary)
            {
                edits.push(CfRangeEdit {
                    members: g.members.clone(),
                    sqref: draft.clone(),
                });
            }
        }
        ui_st.editing_range_for = None;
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
    if let Some(members) = edit_req {
        actions.push(CfManagerAction::EditRule { members });
    }
    if let Some(members) = dup {
        actions.push(CfManagerAction::DuplicateRule { members });
    }
    if let Some((members, stop)) = toggle_stop {
        actions.push(CfManagerAction::ToggleStop { members, stop });
    }
    if let Some(members) = del {
        actions.push(CfManagerAction::DeleteRule { members });
    }
    if let Some((from, target, move_up)) = reorder_req {
        actions.push(CfManagerAction::ReorderRule {
            from,
            target,
            move_up,
        });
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
    pub(crate) split_warning: Option<&'a crate::SplitOverwrite>,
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

/// Initial "My data has headers" state for the sort direction. The user may still change it.
pub(crate) fn default_sort_header(
    sheet: &sheetcore::Sheet,
    selection: (u32, u32, u32, u32),
    by_row: bool,
) -> bool {
    let rect = sheetcore::data_tools::record_move_bounds(sheet, selection).unwrap_or(selection);
    let (r1, c1, r2, c2) = rect;
    if by_row {
        return sheetcore::sort_filter::has_header_col(sheet, r1, c1, r2, c2);
    }
    let in_table = sheet.tables.iter().any(|t| {
        t.header_row && t.range.0 == r1 && t.range.1 <= c1 && t.range.3 >= c2
    });
    in_table || sheetcore::sort_filter::sort_header_rows(sheet, rect) > 0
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

    let win_w = if state.dlg.tab == 0 {
        if en { 504.0 } else { 456.0 }
    } else if en {
        632.0
    } else {
        560.0
    };
    let pal = theme::palette();
    ui_kit::window(ctx, title, win_w)
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .show(ctx, |ui| {
            let dlg = &mut *state.dlg;
            ui.spacing_mut().item_spacing.y = if dlg.tab == 0 { 8.0 } else { 6.0 };
            let mut can_run = true;
            if dlg.tab == 0 {
                ui_kit::dialog_card_frame(pal)
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.checkbox(&mut dlg.header, tr("数据包含标题", "My data has headers"));
                        let direction = ui.checkbox(
                            &mut dlg.sort_by_row,
                            tr(
                                "按行排序（以光标所在行为关键字，重排各列）",
                                "Sort left to right (use the active row as the sort key)",
                            ),
                        );
                        if direction.changed() {
                            // The header is a column when sorting left to right.
                            let sh = state.wb.sheet(state.sheet_idx);
                            dlg.header = default_sort_header(sh, state.sel_rect, dlg.sort_by_row);
                        }
                    });
                if dlg.sort_by_row {
                    ui.horizontal(|ui| {
                        let row = state.sel.0 + 1;
                        ui.label(if en { format!("Row {row}") } else { format!("第 {row} 行") });
                        if let Some((_, asc, _)) = dlg.keys.iter_mut().find(|(_, _, on)| *on) {
                            ui_kit::combo_box(
                                ui,
                                "row_sort_order",
                                asc,
                                &[(true, tr("升序", "Ascending")), (false, tr("降序", "Descending"))],
                                if en { 104.0 } else { 76.0 },
                            );
                        } else {
                            ui.label(tr("请取消按行排序并选择关键字","Switch back and choose a key"));
                        }
                    });
                } else {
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
                            let mut meta = sheetcore::sort_filter::collect_column_dates_and_colors_in_workbook(
                                state.wb,
                                state.sheet_idx,
                                (r1, primary_col, r2.min(r1 + 5_000), primary_col),
                                primary_col,
                            );
                            if r2 > r1.saturating_add(5_000) {
                                let cf = &state.wb.sheet(state.sheet_idx).cf;
                                for block in &cf.blocks {
                                    let hits_col = block.ranges.iter().any(|&(br1, bc1, br2, bc2)| {
                                        bc1 <= primary_col && primary_col <= bc2 && br1 <= r2 && br2 >= r1
                                    });
                                    if !hits_col {
                                        continue;
                                    }
                                    for rule in &block.rules {
                                        if let Some(dxf) = rule.kind.dxf_id().and_then(|id| cf.dxfs.get(id)) {
                                            if let Some(fill) = dxf.fill && !meta.fill_colors.contains(&Some(fill)) {
                                                meta.fill_colors.push(Some(fill));
                                            }
                                            if let Some(color) = dxf.color && !meta.font_colors.contains(&color) {
                                                meta.font_colors.push(color);
                                            }
                                        }
                                    }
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
                        let _ = ui_kit::pick_input(
                            ui, &mut dlg.destination, if en { 160.0 } else { 142.0 },
                            tr("留空=原位", "Blank = in place"),
                            PickField::SplitDestination,
                        );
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
                let options = crate::split_dialog_options(dlg, state.wb.date_system);
                if let Err(message) = &options {
                    can_run = false;
                    ui_kit::state_banner(ui, ui_kit::StateKind::Warn, message, "");
                } else if let Ok(opts) = options && !sample.is_empty() {
                    let source = state.wb.sheet(state.sheet_idx);
                    let fields = source.get_view(r1, c1).and_then(|cell| {
                        sheetcore::data_tools::split_source_fields(
                            cell.value().as_ref(), cell.has_formula(),
                            opts.destination.is_none_or(|p| p == (r1, c1)), &opts,
                        )
                    }).unwrap_or_default();
                    let output = fields.iter().enumerate().filter_map(|(i, value)| {
                        let mode = opts.col_modes.as_ref().and_then(|m| m.get(i));
                        (mode != Some(&sheetcore::data_tools::ColMode::Skip)).then_some(value.as_str())
                    }).collect::<Vec<_>>();
                    let preview = if output.is_empty() {
                        tr("保留原内容", "Keep original input").to_owned()
                    } else {
                        output.join(" | ")
                    };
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
                                        format!("Preview: {} → {}", sample, preview)
                                    } else {
                                        format!("分列预览：{} → {}", sample, preview)
                                    })
                                    .size(ui_kit::T_SMALL)
                                    .color(pal.text_weak),
                                )
                                .wrap(),
                            );
                        });
                }
            }
            let warning = state.split_warning.filter(|request| &request.options == dlg);
            let ok_lbl = if let Some(request) = warning {
                let (r1, c1, r2, c2) = request.destination;
                let range = format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2));
                let detail = if en {
                    format!("{} nonempty cell(s) in {range} will be replaced.", request.count)
                } else {
                    format!("将覆盖 {range} 中的 {} 个非空单元格。", request.count)
                };
                ui_kit::state_banner(
                    ui,
                    ui_kit::StateKind::Warn,
                    tr("目标区域已有数据", "The destination contains data"),
                    &detail,
                );
                tr("确认覆盖", "Overwrite")
            } else if dlg.tab == 0 {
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

    if run && open {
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
    fn sort_header_default_follows_the_sort_direction() {
        let mut sh = sheetcore::Sheet::new("S");
        let text = |s: &str| sheetcore::Cell { value: sheetcore::Value::Text(s.into()), formula: None };
        let num = |n: f64| sheetcore::Cell { value: sheetcore::Value::Number(n), formula: None };
        // A label column and no header row: only the left-to-right sort has a header.
        for (r, label) in [(0, "一月"), (1, "二月")] {
            sh.set(r, 0, text(label));
            sh.set(r, 1, num(30.0 + f64::from(r)));
            sh.set(r, 2, num(10.0 + f64::from(r)));
        }
        let rect = (0, 0, 1, 2);
        assert!(super::default_sort_header(&sh, rect, true));
        assert!(!super::default_sort_header(&sh, rect, false));
        // A header row and no label column: the other way round.
        let mut sh = sheetcore::Sheet::new("S");
        for c in 0..3u32 {
            sh.set(0, c, text("列"));
            sh.set(1, c, num(f64::from(c)));
            sh.set(2, c, num(f64::from(c)));
        }
        let rect = (0, 0, 2, 2);
        assert!(!super::default_sort_header(&sh, rect, true));
        assert!(super::default_sort_header(&sh, rect, false));
    }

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
                    split_warning: None,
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

    #[test]
    fn cf_manager_union_grouping_split_middle_relative_formulas_priority_guards_and_ops() {
        use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, CfSheet, Cfvo, Dxf};

        // 1. 解析与格式化并集表达式
        assert_eq!(
            parse_cf_sqref_input("A1:A7 ∪ A13:A20"),
            vec![(0, 0, 6, 0), (12, 0, 19, 0)]
        );
        assert_eq!(
            parse_cf_sqref_input("$A$1:$A$7, $A$13:$A$20; C5"),
            vec![(0, 0, 6, 0), (12, 0, 19, 0), (4, 2, 4, 2)]
        );
        assert!(parse_cf_sqref_input("A1:A7 ∪ not_a_range").is_empty());
        assert!(parse_cf_sqref_input("  ∪  ").is_empty());
        assert_eq!(
            format_cf_union_ranges(&[(12, 0, 19, 0), (0, 0, 6, 0)]),
            "A1:A7 ∪ A13:A20"
        );
        assert_eq!(
            format_cf_union_ranges(&[(0, 0, 6, 0), (7, 0, 11, 0), (12, 0, 19, 0)]),
            "A1:A20"
        );
        assert_eq!(format_cf_union_ranges(&[(4, 0, 4, 0)]), "A5");
        assert_eq!(format_cf_union_ranges(&[(0, 2, 1_048_575, 2)]), "C:C");

        let green = Dxf {
            fill: Some([198, 239, 206]),
            color: Some([0, 97, 0]),
            bold: true,
            ..Default::default()
        };
        let red = Dxf {
            fill: Some([255, 199, 206]),
            color: Some([156, 0, 6]),
            ..Default::default()
        };

        // 2. 典型「中间插入拆成三份」场景：上 A1:A7 (=A1>100)，中 A8:A12 (<0)，下 A13:A20 (=A13>100，且使用不同 dxf 下标但同内容)
        let mut cf = CfSheet {
            dxfs: vec![green.clone(), red.clone(), green.clone()],
            blocks: vec![
                CfBlock {
                    ranges: vec![(0, 0, 6, 0)],
                    rules: vec![CfRule {
                        kind: CfKind::Expr {
                            formula: "=A1>100".into(),
                            dxf: 0,
                        },
                        stop: false,
                        priority: 1,
                    }],
                    pivot: false,
                },
                CfBlock {
                    ranges: vec![(7, 0, 11, 0)],
                    rules: vec![CfRule {
                        kind: CfKind::CellIs {
                            op: CfOp::Less,
                            a: "0".into(),
                            b: String::new(),
                            dxf: 1,
                        },
                        stop: false,
                        priority: 2,
                    }],
                    pivot: false,
                },
                CfBlock {
                    ranges: vec![(12, 0, 19, 0)],
                    rules: vec![CfRule {
                        kind: CfKind::Expr {
                            formula: "=A13>100".into(),
                            dxf: 2,
                        },
                        stop: false,
                        priority: 3,
                    }],
                    pivot: false,
                },
            ],
            unknown_ext: false,
            dxf_unsupported: false,
        };

        let groups = cf_united_rule_groups(&cf.blocks, &cf.dxfs, "Sheet1");
        assert_eq!(groups.len(), 2, "上下同源规则应合并显示为 2 块而非 3 块");
        assert_eq!(groups[0].primary, (0, 0));
        assert_eq!(groups[0].members, vec![(0, 0), (2, 0)]);
        assert!(groups[0].merged_blocks);
        assert_eq!(groups[0].ranges, vec![(0, 0, 6, 0), (12, 0, 19, 0)]);
        assert_eq!(format_cf_union_ranges(&groups[0].ranges), "A1:A7 ∪ A13:A20");
        assert_eq!(groups[1].members, vec![(1, 0)]);
        assert_eq!(format_cf_union_ranges(&groups[1].ranges), "A8:A12");

        // 3. 优先级反向（下段优先于上段）时仍合并，且锚点规范化将公式归一至首区域 A1
        let mut inverted = cf.clone();
        inverted.blocks[0].rules[0].priority = 3;
        inverted.blocks[2].rules[0].priority = 1;
        let inv_groups = cf_united_rule_groups(&inverted.blocks, &inverted.dxfs, "Sheet1");
        assert_eq!(inv_groups.len(), 2);
        assert_eq!(inv_groups[0].primary, (2, 0));
        assert_eq!(inv_groups[0].ranges, vec![(0, 0, 6, 0), (12, 0, 19, 0)]);
        let normalized = cf_rule_for_anchor(
            &inverted.blocks[2].rules[0],
            (12, 0),
            (0, 0),
            "Sheet1",
        );
        assert!(matches!(
            normalized.kind,
            CfKind::Expr { ref formula, .. } if formula == "=A1>100"
        ));

        // 4. 负向安全守卫：
        // (a) 相对公式未平移（语义不同）不得合并
        let mut unshifted = cf.clone();
        unshifted.blocks[2].rules[0].kind = CfKind::Expr {
            formula: "=A1>100".into(),
            dxf: 2,
        };
        assert_eq!(
            cf_united_rule_groups(&unshifted.blocks, &unshifted.dxfs, "Sheet1").len(),
            3,
            "不同相对偏移的公式规则不得误合并"
        );

        // (b) 中间穿插规则覆盖 A1:A20（与下段 A13:A20 相交），提升会改变优先级顺序，必须拒绝合并
        let mut conflict = cf.clone();
        conflict.blocks[1].ranges = vec![(0, 0, 19, 0)];
        assert_eq!(
            cf_united_rule_groups(&conflict.blocks, &conflict.dxfs, "Sheet1").len(),
            3,
            "存在与下段相交的中间高优先级规则时不得破坏优先级语义"
        );

        // (c) 统计类规则：两列独立数据条 B2:B20 与 D2:D20 不得合并；同列被中间块打断的 A1:A7 + A8:A12 + A13:A20 合并
        let indep_bars = CfSheet {
            dxfs: vec![],
            blocks: vec![
                CfBlock {
                    ranges: vec![(1, 1, 19, 1)],
                    rules: vec![CfRule {
                        kind: CfKind::bar_default([99, 142, 198], Cfvo::min(), Cfvo::max()),
                        stop: false,
                        priority: 1,
                    }],
                    pivot: false,
                },
                CfBlock {
                    ranges: vec![(1, 3, 19, 3)],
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
        assert_eq!(
            cf_united_rule_groups(&indep_bars.blocks, &indep_bars.dxfs, "Sheet1").len(),
            2,
            "不同列的独立数据条必须保持各自统计范围，不得误合并"
        );
        let split_bars = CfSheet {
            dxfs: vec![red.clone()],
            blocks: vec![
                CfBlock {
                    ranges: vec![(0, 0, 6, 0)],
                    rules: vec![CfRule {
                        kind: CfKind::bar_default([99, 142, 198], Cfvo::min(), Cfvo::max()),
                        stop: false,
                        priority: 1,
                    }],
                    pivot: false,
                },
                CfBlock {
                    ranges: vec![(7, 0, 11, 0)],
                    rules: vec![CfRule {
                        kind: CfKind::CellIs {
                            op: CfOp::Less,
                            a: "0".into(),
                            b: String::new(),
                            dxf: 0,
                        },
                        stop: false,
                        priority: 2,
                    }],
                    pivot: false,
                },
                CfBlock {
                    ranges: vec![(12, 0, 19, 0)],
                    rules: vec![CfRule {
                        kind: CfKind::bar_default([99, 142, 198], Cfvo::min(), Cfvo::max()),
                        stop: false,
                        priority: 3,
                    }],
                    pivot: false,
                },
            ],
            unknown_ext: false,
            dxf_unsupported: false,
        };
        let split_bar_groups =
            cf_united_rule_groups(&split_bars.blocks, &split_bars.dxfs, "Sheet1");
        assert_eq!(split_bar_groups.len(), 2);
        assert_eq!(
            format_cf_union_ranges(&split_bar_groups[0].ranges),
            "A1:A7 ∪ A13:A20"
        );

        // 5. 分组级操作：命中即停同步、整组上下移、复制不吞并、范围归并、编辑归并、整组删除
        assert!(toggle_cf_rule_group_stop_in_sheet(&mut cf, &[(0, 0), (2, 0)], true));
        assert!(cf.blocks[0].rules[0].stop && cf.blocks[2].rules[0].stop);

        let moved = reorder_cf_rule_group_in_sheet(&mut cf, &[(0, 0), (2, 0)], &[(1, 0)], false)
            .expect("move union group down");
        let after_down = cf_united_rule_groups(&cf.blocks, &cf.dxfs, "Sheet1");
        assert_eq!(after_down.len(), 2);
        assert_eq!(format_cf_union_ranges(&after_down[0].ranges), "A8:A12");
        assert_eq!(
            format_cf_union_ranges(&after_down[1].ranges),
            "A1:A7 ∪ A13:A20"
        );
        assert_eq!(after_down[1].primary, moved);

        let dup_pos = duplicate_cf_rule_group_in_sheet(&mut cf, &after_down[1].members, "Sheet1")
            .expect("duplicate union group");
        assert_eq!(cf.blocks[dup_pos.0].ranges, vec![(0, 0, 6, 0), (12, 0, 19, 0)]);
        assert_eq!(
            cf_united_rule_groups(&cf.blocks, &cf.dxfs, "Sheet1").len(),
            3,
            "复制产生的同区域副本与原组重叠，必须保持独立可见行"
        );
        let _ = delete_cf_rule_group_in_sheet(&mut cf, &[dup_pos]);

        let g_before_range = cf_united_rule_groups(&cf.blocks, &cf.dxfs, "Sheet1");
        let (changed, pos) = apply_cf_rule_group_ranges_in_sheet(
            &mut cf,
            &[(
                g_before_range[1].members.clone(),
                vec![(0, 0, 6, 0), (12, 0, 24, 0)],
            )],
            "Sheet1",
        );
        assert!(changed);
        assert_eq!(cf.blocks.len(), 2, "修改并集区域应将原两块碎片归并为单一多区域块");
        let pos = pos.expect("updated pos");
        assert_eq!(cf.blocks[pos.0].ranges, vec![(0, 0, 6, 0), (12, 0, 24, 0)]);

        // 验证 delete_cf_rule_group_in_sheet 一次性删除整组多块碎片
        let mut del_cf = inverted;
        let del_groups = cf_united_rule_groups(&del_cf.blocks, &del_cf.dxfs, "Sheet1");
        let next_sel = delete_cf_rule_group_in_sheet(&mut del_cf, &del_groups[0].members)
            .expect("delete union group");
        assert_eq!(del_cf.blocks.len(), 1);
        assert_eq!(format_cf_union_ranges(&del_cf.blocks[0].ranges), "A8:A12");
        assert_eq!(next_sel, Some((0, 0)));
    }

    #[test]
    fn coalesce_cf_ranges_matches_reference_fixed_point_and_scales_past_256() {
        // 参考旧固定点实现验证等价性
        fn reference_coalesce(ranges: &[(u32, u32, u32, u32)]) -> Vec<(u32, u32, u32, u32)> {
            let mut out: Vec<(u32, u32, u32, u32)> = ranges
                .iter()
                .map(|&(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
                .collect();
            out.sort_unstable();
            out.dedup();
            loop {
                let mut merged = false;
                'outer: for i in 0..out.len() {
                    for j in (i + 1)..out.len() {
                        let (a, b) = (out[i], out[j]);
                        if a.0 <= b.0 && a.1 <= b.1 && a.2 >= b.2 && a.3 >= b.3 {
                            out.remove(j);
                            merged = true;
                            break 'outer;
                        }
                        if b.0 <= a.0 && b.1 <= a.1 && b.2 >= a.2 && b.3 >= a.3 {
                            out[i] = b;
                            out.remove(j);
                            merged = true;
                            break 'outer;
                        }
                        if a.1 == b.1 && a.3 == b.3 && a.0 <= b.2.saturating_add(1) && b.0 <= a.2.saturating_add(1) {
                            out[i] = (a.0.min(b.0), a.1, a.2.max(b.2), a.3);
                            out.remove(j);
                            merged = true;
                            break 'outer;
                        }
                        if a.0 == b.0 && a.2 == b.2 && a.1 <= b.3.saturating_add(1) && b.1 <= a.3.saturating_add(1) {
                            out[i] = (a.0, a.1.min(b.1), a.2, a.3.max(b.3));
                            out.remove(j);
                            merged = true;
                            break 'outer;
                        }
                    }
                }
                if !merged {
                    break;
                }
            }
            out.sort_unstable();
            out.dedup();
            out
        }

        fn cell_set(ranges: &[(u32, u32, u32, u32)]) -> std::collections::BTreeSet<(u32, u32)> {
            let mut s = std::collections::BTreeSet::new();
            for &(r1, c1, r2, c2) in ranges {
                for r in r1.min(r2)..=r1.max(r2) {
                    for c in c1.min(c2)..=c1.max(c2) {
                        s.insert((r, c));
                    }
                }
            }
            s
        }
        fn is_coalesced_fixed_point(out: &[(u32, u32, u32, u32)]) -> bool {
            for i in 0..out.len() {
                for j in (i + 1)..out.len() {
                    let (a, b) = (out[i], out[j]);
                    if (a.0 <= b.0 && a.1 <= b.1 && a.2 >= b.2 && a.3 >= b.3)
                        || (b.0 <= a.0 && b.1 <= a.1 && b.2 >= a.2 && b.3 >= a.3)
                        || (a.1 == b.1 && a.3 == b.3 && a.0 <= b.2.saturating_add(1) && b.0 <= a.2.saturating_add(1))
                        || (a.0 == b.0 && a.2 == b.2 && a.1 <= b.3.saturating_add(1) && b.1 <= a.3.saturating_add(1))
                    {
                        return false;
                    }
                }
            }
            true
        }

        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 32) as u32
        };
        for _ in 0..60 {
            let n = (next() % 40) as usize;
            let mut input = Vec::with_capacity(n);
            for _ in 0..n {
                let r1 = next() % 12;
                let c1 = next() % 6;
                let r2 = r1 + (next() % 4);
                let c2 = c1 + (next() % 3);
                input.push((r1, c1, r2, c2));
            }
            let got = coalesce_cf_ranges(&input);
            let ref_out = reference_coalesce(&input);
            assert_eq!(cell_set(&got), cell_set(&ref_out), "coalesced cell union must be identical");
            assert!(is_coalesced_fixed_point(&got), "sweep-line output must be a full fixed point");
            assert_eq!(coalesce_cf_ranges(&got), got, "coalesce_cf_ranges must be idempotent");
        }

        // >256 个相邻单行切片应仍能被扫描线归并为单一区间，而非在 >256 放弃合并
        let big: Vec<(u32, u32, u32, u32)> = (0..1_000u32).map(|r| (r, 0, r, 2)).collect();
        assert_eq!(coalesce_cf_ranges(&big), vec![(0, 0, 999, 2)]);
    }

    #[test]
    fn cf_united_rule_groups_matches_reference_on_split_and_interleaved_blocks() {
        use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Dxf};
        fn reference_groups(
            blocks: &[CfBlock],
            dxfs: &[Dxf],
            sheet_name: &str,
        ) -> Vec<CfRuleGroup> {
            let ordered = cf_sorted_rule_entries(blocks);
            let mut groups: Vec<CfRuleGroup> = Vec::new();
            for entry @ (bi, ri) in ordered {
                let blk = &blocks[bi];
                let rule = &blk.rules[ri];
                let uses_stats = cf_kind_uses_block_stats(&rule.kind);
                let mut target_group = None;
                for g_idx in 0..groups.len() {
                    if !cf_rules_equivalent_for_union(blocks, dxfs, sheet_name, groups[g_idx].primary, entry) {
                        continue;
                    }
                    if cf_range_lists_intersect(&groups[g_idx].ranges, &blk.ranges) {
                        continue;
                    }
                    if groups[(g_idx + 1)..]
                        .iter()
                        .any(|later| cf_range_lists_intersect(&later.ranges, &blk.ranges))
                    {
                        continue;
                    }
                    if uses_stats
                        && !cf_stats_split_bridged(blocks, &groups[g_idx].members, &groups[g_idx].ranges, bi, &blk.ranges)
                    {
                        continue;
                    }
                    target_group = Some(g_idx);
                    break;
                }
                if let Some(g_idx) = target_group {
                    groups[g_idx].members.push(entry);
                    groups[g_idx].ranges.extend_from_slice(&blk.ranges);
                    groups[g_idx].merged_blocks = true;
                } else {
                    groups.push(CfRuleGroup {
                        primary: entry,
                        members: vec![entry],
                        ranges: blk.ranges.clone(),
                        merged_blocks: false,
                    });
                }
            }
            for g in &mut groups {
                g.ranges = coalesce_cf_ranges(&g.ranges);
            }
            groups
        }

        let dxfs = vec![
            Dxf { fill: Some([255, 220, 220]), ..Default::default() },
            Dxf { fill: Some([220, 255, 220]), ..Default::default() },
        ];
        let mut blocks = Vec::new();
        for i in 0..120u32 {
            let r = i * 3;
            blocks.push(CfBlock {
                ranges: vec![(r, 0, r + 1, 0)],
                rules: vec![CfRule {
                    priority: i * 2 + 1,
                    stop: false,
                    kind: CfKind::Expr {
                        formula: format!("=A{}>10", r + 1),
                        dxf: 0,
                    },
                }],
                pivot: false,
            });
            blocks.push(CfBlock {
                ranges: vec![(r + 2, 0, r + 2, 0)],
                rules: vec![CfRule {
                    priority: i * 2 + 2,
                    stop: true,
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "50".into(),
                        b: String::new(),
                        dxf: 1,
                    },
                }],
                pivot: false,
            });
        }
        // 加入一个与上方某段重叠的高优先级阻挡块，校验优先级可交换定理完全一致
        blocks.push(CfBlock {
            ranges: vec![(60, 0, 65, 0)],
            rules: vec![CfRule {
                priority: 50,
                stop: true,
                kind: CfKind::Blanks { blank: true, dxf: 1 },
            }],
            pivot: false,
        });
        let got = cf_united_rule_groups(&blocks, &dxfs, "Sheet1");
        let expected = reference_groups(&blocks, &dxfs, "Sheet1");
        assert_eq!(got, expected);

        // 整列相对引用（A:A -> C:C, $A:B -> $A:D）与整行相对引用（1:1 -> 5:5, $1:2 -> $1:6）分裂规则必须与参考实现完全一致地合并
        let whole_axis_blocks = vec![
            CfBlock {
                ranges: vec![(0, 0, 2, 0)],
                rules: vec![CfRule { priority: 1, stop: false, kind: CfKind::Expr { formula: "=SUM(A:A)>0".into(), dxf: 0 } }],
                pivot: false,
            },
            CfBlock {
                ranges: vec![(0, 2, 2, 2)],
                rules: vec![CfRule { priority: 2, stop: false, kind: CfKind::Expr { formula: "=SUM(C:C)>0".into(), dxf: 0 } }],
                pivot: false,
            },
            CfBlock {
                ranges: vec![(4, 1, 5, 1)],
                rules: vec![CfRule { priority: 3, stop: false, kind: CfKind::Expr { formula: "=SUM($A:B)>0".into(), dxf: 0 } }],
                pivot: false,
            },
            CfBlock {
                ranges: vec![(4, 3, 5, 3)],
                rules: vec![CfRule { priority: 4, stop: false, kind: CfKind::Expr { formula: "=SUM($A:D)>0".into(), dxf: 0 } }],
                pivot: false,
            },
            CfBlock {
                ranges: vec![(0, 5, 0, 6)],
                rules: vec![CfRule { priority: 5, stop: false, kind: CfKind::Expr { formula: "=SUM(1:1)>0".into(), dxf: 1 } }],
                pivot: false,
            },
            CfBlock {
                ranges: vec![(4, 5, 4, 6)],
                rules: vec![CfRule { priority: 6, stop: false, kind: CfKind::Expr { formula: "=SUM(5:5)>0".into(), dxf: 1 } }],
                pivot: false,
            },
            CfBlock {
                ranges: vec![(1, 8, 1, 9)],
                rules: vec![CfRule { priority: 7, stop: false, kind: CfKind::Expr { formula: "=SUM($1:2)>0".into(), dxf: 1 } }],
                pivot: false,
            },
            CfBlock {
                ranges: vec![(5, 8, 5, 9)],
                rules: vec![CfRule { priority: 8, stop: false, kind: CfKind::Expr { formula: "=SUM($1:6)>0".into(), dxf: 1 } }],
                pivot: false,
            },
        ];
        let got_axis = cf_united_rule_groups(&whole_axis_blocks, &dxfs, "Sheet1");
        let exp_axis = reference_groups(&whole_axis_blocks, &dxfs, "Sheet1");
        assert_eq!(got_axis, exp_axis);
        assert_eq!(got_axis.len(), 4, "4 pairs of relative whole-col/whole-row rules must unite into 4 groups");
    }
}

#[cfg(test)]
fn exercise_cf_inline_ranges(restore: bool) {
    use crate::SheetApp;
    use egui::{Event as E, Modifiers as M, accesskit::Role};
    use sheetcore::cf::{self, CfBlock, CfKind, CfRule, CfStats, Dxf};
    let env = crate::test_env::TestEnv::new("ocr-cfreal08");
    let block = |c: u32, dxf: usize, priority: u32| CfBlock {
        ranges: vec![(0, c, 0, c)],
        rules: vec![CfRule {
            kind: CfKind::Blanks { blank: false, dxf },
            stop: true,
            priority,
        }],
        pivot: false,
    };
    let read = |w: &Workbook| {
        let sh = w.sheet(0);
        let cf = &sh.cf;
        let g = cf_united_rule_groups(&cf.blocks, &cf.dxfs, &sh.name);
        let order = g
            .iter()
            .map(|g| {
                let (i, j) = g.primary;
                let rule = &cf.blocks[i].rules[j];
                format!(
                    "{}:{:?}",
                    format_cf_union_ranges(&g.ranges),
                    rule.kind.dxf_id()
                )
            })
            .collect::<Vec<_>>();
        let color = cf::overlay_at(cf, &CfStats::default(), sh, 0, 0, |_, _, _| false).fill;
        (order, color)
    };
    for case in if restore {
        ["undo_same_area", "undo_other_area"]
    } else {
        ["draft_enter", "draft_apply"]
    } {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        let sh = a.wb.sheet_mut(0);
        let sid = sh.identity;
        for c in 0..4 {
            sh.set(
                0,
                c,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(9.),
                    formula: None,
                },
            );
        }
        let cf = &mut sh.cf;
        cf.dxfs = [[255, 0, 0], [0, 0, 255], [0, 255, 0]]
            .map(|fill| Dxf {
                fill: Some(fill),
                ..Default::default()
            })
            .to_vec();
        cf.blocks = match case {
            "undo_same_area" => vec![block(0, 0, 1), block(0, 2, 2)],
            "undo_other_area" => vec![block(0, 0, 1), block(1, 2, 2)],
            _ => vec![block(0, 0, 1), block(1, 1, 2)],
        };
        a.dialogs.cell_sheet.cf_mgr = true;
        set_cf_manager_selected(&ctx, sid, Some((0, 0)));
        let frame = std::cell::RefCell::new(eframe::Frame::_new_kittest());
        let render = |a: &mut SheetApp, events: Vec<E>| {
            let modifiers = events
                .iter()
                .find_map(|e| {
                    if let E::Key { modifiers, .. } = e {
                        Some(*modifiers)
                    } else {
                        None
                    }
                })
                .unwrap_or_default();
            ctx.run(
                egui::RawInput {
                    events,
                    modifiers,
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1440., 900.),
                    )),
                    ..Default::default()
                },
                |ctx| eframe::App::update(a, ctx, &mut *frame.borrow_mut()),
            )
        };
        let id = cf_mgr_ui_state_id(sid);
        let st = || ctx.data(|d| d.get_temp::<CfMgrUiState>(id).unwrap_or_default());
        let key = |key, modifiers| E::Key {
            key,
            pressed: true,
            physical_key: None,
            repeat: false,
            modifiers,
        };
        let field = |bi: usize| egui::Id::new(("cf_mgr_sqref", sid, bi, 0usize));
        let click = |a: &mut SheetApp, label: &str| {
            let out = render(a, vec![]);
            let btn = out
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find(|(_, n)| {
                    n.role() == Role::Button
                        && n.label() == Some(label)
                        && n.bounds().is_some_and(|b| b.x0 > 600. && b.y0 > 120.)
                });
            let b = btn
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("missing button {label}"));
            let pos = egui::pos2(((b.x0 + b.x1) / 2.) as f32, ((b.y0 + b.y1) / 2.) as f32);
            let _ = render(a, vec![E::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = render(
                    a,
                    vec![
                        E::PointerMoved(pos),
                        E::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: M::NONE,
                        },
                    ],
                );
            }
        };
        for _ in 0..10 {
            let _ = render(&mut a, vec![]);
        }

        if restore {
            click(&mut a, crate::i18n::pick("删除", "Delete"));
            for _ in 0..5 {
                let _ = render(&mut a, vec![]);
            }
            assert_eq!(a.undo.depth(), (1, 0));
            assert_eq!(read(&a.wb).0.len(), 1);
        }
        let edit = |a: &mut SheetApp, i: usize, v: &str, submit: bool| {
            ctx.memory_mut(|m| m.request_focus(field(i)));
            let _ = render(a, vec![]);
            let mut ev = vec![key(egui::Key::A, M::COMMAND), E::Text(v.into())];
            if submit {
                ev.push(key(egui::Key::Enter, M::NONE));
            }
            let _ = render(a, ev);
            let _ = render(a, vec![]);
        };

        edit(&mut a, 0, "C3", false);
        assert!(st().range_drafts.values().any(|(_, text)| text == "C3"));
        if restore {
            let pos = egui::pos2(260., 520.);
            let _ = render(&mut a, vec![E::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = render(
                    &mut a,
                    vec![
                        E::PointerMoved(pos),
                        E::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: M::NONE,
                        },
                    ],
                );
            }
            let _ = render(&mut a, vec![]);
            let ctrl = M {
                ctrl: true,
                command: true,
                ..Default::default()
            };
            let _ = render(&mut a, vec![key(egui::Key::Z, ctrl)]);
            for _ in 0..4 {
                let _ = render(&mut a, vec![]);
            }

            assert!(a.dialogs.cell_sheet.cf_mgr);
            assert_eq!(a.undo.depth(), (0, 1));
            assert_eq!(read(&a.wb).0.len(), 2);
            // 草稿失效允许清除。保留时必须跟原来的绿色规则一起移动。
            if !st().range_drafts.is_empty() {
                click(&mut a, crate::i18n::pick("应用", "Apply"));
            }
        } else {
            edit(&mut a, 1, "D4", false);
            assert_eq!(st().range_drafts.len(), 2);
            if case == "draft_enter" {
                let _ = render(&mut a, vec![key(egui::Key::Enter, M::NONE)]);
                for _ in 0..4 {
                    let _ = render(&mut a, vec![]);
                }
                assert_eq!(read(&a.wb).0, ["A1:Some(0)", "D4:Some(1)"]);
                assert_eq!(st().range_drafts.len(), 1);
                assert!(st().range_drafts.values().any(|(_, text)| text == "C3"));
            }
            click(&mut a, crate::i18n::pick("应用", "Apply"));
        }
        for _ in 0..3 {
            let _ = render(&mut a, vec![]);
        }
        let p = env.path(&format!("{case}.xlsx"));
        sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
        let disk = sheetcore::xlsx::load(&p).unwrap();
        for w in [&a.wb, &disk] {
            let (order, fill) = read(w);
            if restore {
                let green = if case == "undo_same_area" {
                    "A1:Some(2)"
                } else {
                    "B1:Some(2)"
                };
                assert_eq!(order.len(), 2);
                assert_eq!(order[0], "A1:Some(0)");
                assert_eq!(fill, Some([255, 0, 0]));
                assert!(order[1] == green || order[1] == "C3:Some(2)");
            } else {
                assert_eq!(order, ["C3:Some(0)", "D4:Some(1)"]);
            }
        }
        if !restore {
            assert!(st().range_drafts.is_empty());
            assert_eq!(a.undo.depth().0, if case == "draft_enter" { 2 } else { 1 });
            a.do_undo(false);
            if case == "draft_enter" {
                assert_eq!(read(&a.wb).0, ["A1:Some(0)", "D4:Some(1)"]);
            } else {
                assert_eq!(read(&a.wb).0, ["A1:Some(0)", "B1:Some(1)"]);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn manager_undo_never_hands_an_inline_range_to_the_restored_rule() {
    exercise_cf_inline_ranges(true);
}

#[cfg(test)]
#[test]
fn manager_enter_keeps_the_other_draft_for_the_next_apply() {
    println!(
        "DialogsState {} B, CF rule draft (only while open) {} B",
        std::mem::size_of::<crate::app_state::DialogsState>(),
        std::mem::size_of::<crate::wps_menus::CfRuleDlgState>(),
    );
    exercise_cf_inline_ranges(false);
}

#[cfg(test)]
mod m3x_e_coalesce {
    use super::*;

    #[test]
    fn m3x1165_rule_range_union_reaches_the_same_result_without_a_second_click() {
        let _env = crate::test_env::TestEnv::new("m3x1165");
        for last in [16u32, 17, 20] {
            let mut parts = vec![(0, 0, 0, 0)];
            for i in 1..=last {
                parts.extend([(i, 0, i, i - 1), (0, i, i, i)]);
            }
            let merged = coalesce_cf_ranges(&parts);
            assert_eq!(merged, vec![(0, 0, last, last)]);
            assert_eq!(coalesce_cf_ranges(&merged), merged);
        }
        for n in [511u32, 512] {
            let mut parts = (0..n).map(|i| (0, i * 2, 10 + i, i * 2)).collect::<Vec<_>>();
            parts.push((0, 1100, 20, 1104));
            parts.push((1, 1101, 3, 1103));
            let merged = coalesce_cf_ranges(&parts);
            assert!(!merged.contains(&(1, 1101, 3, 1103)));
            assert!(merged.contains(&(0, 1100, 20, 1104)));
            assert_eq!(merged.len(), n as usize + 1);
        }
    }
}

#[cfg(test)]
mod m5p2a_l;

#[cfg(test)]
mod m5p2c_n1166;

#[cfg(test)]
mod m5p2c_n1166_move;

#[cfg(test)]
mod m5p3a_tests {
    use super::*;
    use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Dxf};

    fn collect_shape_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::Shape::Vec(v) => {
                    for s in v {
                        walk(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for cs in shapes {
            walk(&cs.shape, &mut out);
        }
        out
    }

    #[test]
    fn m5p3a_1162_cf_range_union_cell_count_deduplicates_overlaps() {
        let _env = crate::test_env::TestEnv::new("m5p3a-1162-cf-union-count");
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);

        // Partial overlap A1:B2 ∪ B2:C3 shares B2: 4 + 4 - 1 = 7 cells (not 8).
        assert_eq!(cf_range_cell_count(&[(0, 0, 1, 1), (1, 1, 2, 2)]), 7);
        // Reversed corner coordinates still deduplicate overlap.
        assert_eq!(cf_range_cell_count(&[(1, 1, 0, 0), (2, 2, 1, 1)]), 7);
        // Same-column-span overlap A1:B2 ∪ A2:B3 = A1:B3 -> 6 cells.
        assert_eq!(cf_range_cell_count(&[(0, 0, 1, 1), (1, 0, 2, 1)]), 6);
        // Contained A1:B2 ∪ B2:B2 -> 4 cells.
        assert_eq!(cf_range_cell_count(&[(0, 0, 1, 1), (1, 1, 1, 1)]), 4);
        // Disjoint A1:B2 ∪ C3:D4 -> 8 cells.
        assert_eq!(cf_range_cell_count(&[(0, 0, 1, 1), (2, 2, 3, 3)]), 8);
        // Three-way overlap A1:C3 ∪ B2:D4 ∪ A2:D3 covers 16 - 2 = 14 cells.
        assert_eq!(
            cf_range_cell_count(&[(0, 0, 2, 2), (1, 1, 3, 3), (1, 0, 2, 3)]),
            14
        );
        // Whole column A ∪ whole row 1 shares A1 without per-cell expansion.
        assert_eq!(
            cf_range_cell_count(&[(0, 0, 1_048_575, 0), (0, 0, 0, 16_383)]),
            1_048_576 + 16_384 - 1
        );

        let dxfs = vec![Dxf {
            fill: Some([255, 199, 206]),
            ..Default::default()
        }];
        let make_block = |ranges: Vec<(u32, u32, u32, u32)>| {
            vec![CfBlock {
                ranges,
                rules: vec![CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "0".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                    stop: false,
                    priority: 1,
                }],
                pivot: false,
            }]
        };

        for (ranges, expected_sqref, expected_cells) in [
            (vec![(0, 0, 1, 1), (1, 1, 2, 2)], "A1:B2 ∪ B2:C3", 7u64),
            (vec![(0, 0, 1, 1), (1, 0, 2, 1)], "A1:B3", 6u64),
            (vec![(0, 0, 1, 1), (1, 1, 1, 1)], "A1:B2", 4u64),
            (vec![(0, 0, 1, 1), (2, 2, 3, 3)], "A1:B2 ∪ C3:D4", 8u64),
        ] {
            let blocks = make_block(ranges);
            let prep = build_cf_mgr_prepared_sheet(
                (1, 1, 1, 1, false, blocks.len(), dxfs.len()),
                &blocks,
                &dxfs,
                "Sheet1",
            );
            assert_eq!(prep.rows.len(), 1);
            assert_eq!(prep.rows[0].base_sqref, expected_sqref);
            assert_eq!(
                prep.rows[0].range_cells, expected_cells,
                "prepared row cell count mismatch for {expected_sqref}"
            );
        }

        // Verify the rendered hover tooltip for A1:B2 ∪ B2:C3 reports 7 cells, not 8.
        let blocks = make_block(vec![(0, 0, 1, 1), (1, 1, 2, 2)]);
        let prep = build_cf_mgr_prepared_sheet((1, 1, 1, 1, false, 1, 1), &blocks, &dxfs, "Sheet1");
        let row = &prep.rows[0];
        let grp = &prep.groups[0];

        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 400.0));
        let pal = theme::palette();
        let mut t = 0.0_f64;
        let mut draw_strip = |events: Vec<egui::Event>, dt: f64| {
            t += dt;
            let mut rect = Rect::NOTHING;
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(t),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let resp = draw_cf_union_ranges_strip(
                            ui,
                            220.0,
                            &row.range_labels,
                            &row.base_sqref,
                            grp.ranges.len(),
                            row.range_cells,
                            false,
                            grp.merged_blocks,
                            grp.members.len(),
                            pal,
                        );
                        rect = resp.rect;
                    });
                },
            );
            (out, rect)
        };
        let (_, strip_rect) = draw_strip(vec![], 0.0);
        let c = strip_rect.center();
        for dx in [6.0_f32, 3.0, 0.0] {
            let _ = draw_strip(vec![egui::Event::PointerMoved(egui::pos2(c.x - dx, c.y))], 0.02);
        }
        let _ = draw_strip(vec![], 0.25);
        let _ = draw_strip(vec![], 0.25);
        let (out, _) = draw_strip(vec![], 0.25);
        let tip_texts = collect_shape_texts(&out.shapes);
        let joined = tip_texts.join("\n");
        assert!(
            joined.contains("2 段，共 7 格"),
            "CF range tooltip must report deduplicated 7 cells, got:\n{joined}"
        );
        assert!(
            !joined.contains("共 8 格"),
            "CF range tooltip must not double-count B2 as 8 cells, got:\n{joined}"
        );
    }
}
