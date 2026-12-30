//! 「行列与空值处理」核心规划引擎：
//! 1. 批量填充空单元格（向下 / 向上 / 向右 / 向左 / 固定值，可选同步来源数字格式）；
//! 2. 高级批量插行（按固定间隔插空行 / 按列值变化分组插行）；
//! 3. 按条件批量删行（整行为空 / 指定列为空 / 文本匹配 / 数值为 0 / 含错误值 / 筛选隐藏行，支持反向删除）。
//!
//! 所有规划函数均为纯只读扫描且支持随时取消；真正的写入、撤销与协作同步由调用方经统一事务入口提交。

use crate::model::{Cell, CellRef, DateSystem, Sheet, Value, Workbook, cell_name, col_label};
use crate::protection::ProtOp;
use crate::refs::Axis;
use crate::room_tx::{MAX_DELETE_ROW_INTERVALS, validate_delete_row_intervals_on_workbook};
use crate::sheet_split::{SplitColumn, SplitLayout, columns, detect_layout};
use crate::structural::RowDeleteMap;
use crate::style::{StyleTable, format_cell_display, format_value_in, is_general_format_code};
use crate::sync::{MAX_COLS, MAX_ROWS};
use crate::tx::{TxIntent, WorkbookTx};
use anyhow::{Result, bail, ensure};
use std::collections::HashSet;

/// 预览示例条数上限。
pub const SAMPLES: usize = 6;
/// 预览单条文本截断字符数。
const SAMPLE_CHARS: usize = 100;
/// 后台取消轮询步长。
const CANCEL_EVERY: usize = 4096;
/// 单元格最大 UTF-16 码元长度。
const MAX_UTF16: usize = 32_767;
/// 单次批量填充空单元格写入上限。
pub const MAX_FILL_WRITES: usize = 2_000_000;
/// 单次批量插行总行数上限（与 `structural_ops::insert_axis_multi` 保持一致）。
pub const MAX_INSERT_ROWS: usize = 50_000;
/// 单次批量删行不连续区间数上限。
pub const MAX_DELETE_INTERVALS: usize = MAX_DELETE_ROW_INTERVALS;

// ============================================================================
// 共享范围识别（供「批量插行」与「按条件删行」复用）
// ============================================================================

/// 批量插行 / 删行的解析后作用范围（0 基，闭区间）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowScope {
    pub row_range: (u32, u32),
    pub col_range: (u32, u32),
    /// 识别到的表头行（位于 `row_range` 内且严格早于末行时有效）。
    pub header_row: Option<u32>,
    /// `true` 表示来自用户显式多行选区；`false` 表示自动识别当前数据表。
    pub from_selection: bool,
    /// 选区包含整列或超大尾部时，已自动裁剪到工作表已用数据区。
    pub clamped: bool,
}

/// 根据活动单元格与当前选区计算「批量插行 / 按条件删行」的作用范围。
///
/// - 若用户仅选中单格或单行，自动识别当前数据表（`detect_layout` / `used_bounds`）；
/// - 若用户选中多行，则使用选区覆盖的行跨度；包含整列时自动裁剪至已用数据区；
/// - 表头仅在识别结果落入当前作用范围且不晚于倒数第二行时标记为有效，防止跳过纯数据选区的首行；
/// - 默认不将末尾筛选隐藏行强行纳入范围，仅在「按筛选隐藏行删除」时通过
///   [`resolve_row_scope_ex`] 扩展至末尾隐藏行。
pub fn resolve_row_scope(
    sheet: &Sheet,
    active: (u32, u32),
    rects: &[(u32, u32, u32, u32)],
) -> Option<RowScope> {
    resolve_row_scope_ex(sheet, active, rects, false)
}

/// 同 [`resolve_row_scope`]；当 `include_trailing_hidden` 为 `true`（仅用于
/// [`DeleteCondition::HiddenByFilter`]）时，将作用行尾扩展至末尾筛选隐藏行。
pub fn resolve_row_scope_ex(
    sheet: &Sheet,
    active: (u32, u32),
    rects: &[(u32, u32, u32, u32)],
    include_trailing_hidden: bool,
) -> Option<RowScope> {
    let layout = detect_layout(sheet, active);
    let used = effective_used_bounds_ex(sheet, include_trailing_hidden);
    let mut sel_bounds: Option<(u32, u32, u32, u32)> = None;
    for &(r1, c1, r2, c2) in rects {
        let (nr1, nr2) = (r1.min(r2), r1.max(r2));
        let (nc1, nc2) = (c1.min(c2), c1.max(c2));
        if nr2 >= MAX_ROWS || nc2 >= MAX_COLS {
            continue;
        }
        sel_bounds = Some(match sel_bounds {
            Some((a, b, c, d)) => (a.min(nr1), b.min(nc1), c.max(nr2), d.max(nc2)),
            None => (nr1, nc1, nr2, nc2),
        });
    }

    if let Some((sr1, sc1, sr2, sc2)) = sel_bounds
        && sr2 > sr1
    {
        let mut r1 = sr1;
        let mut r2 = sr2;
        let mut c1 = sc1;
        let mut c2 = sc2;
        let mut clamped = false;

        if r2 == MAX_ROWS - 1 {
            let (ur1, _, ur2, _) = used?;
            if r1 == 0 {
                r1 = ur1;
            }
            r2 = ur2;
            clamped = true;
            if r1 > r2 {
                return None;
            }
        }
        if c2 == MAX_COLS - 1 {
            if let Some((_, uc1, _, uc2)) = used {
                if c1 == 0 {
                    c1 = uc1;
                }
                c2 = uc2.max(c1);
            } else {
                c2 = c1;
            }
            clamped = true;
        } else if let Some((_, uc1, _, uc2)) = used {
            // 仅选单列多行（如 A1:A50）做删行或按列分组插行时，保留工作表数据列宽度用于列下拉和空行判断
            let _ = (uc1, uc2);
        }
        let header_row = layout
            .and_then(|l| l.header)
            .filter(|&h| h >= r1 && h < r2);
        return Some(RowScope {
            row_range: (r1, r2),
            col_range: (c1, c2),
            header_row,
            from_selection: true,
            clamped,
        });
    }

    if let Some(l) = layout {
        let mut r2 = l.rows.1;
        if include_trailing_hidden
            && let Some(&(_, last_hidden)) = sheet.hidden_rows.intervals().last()
        {
            r2 = r2.max(last_hidden);
        }
        return Some(RowScope {
            row_range: (l.rows.0, r2),
            col_range: l.cols,
            header_row: l.header.filter(|&h| h >= l.rows.0 && h < r2),
            from_selection: false,
            clamped: false,
        });
    }

    let (ur1, uc1, ur2, uc2) = used?;
    Some(RowScope {
        row_range: (ur1, ur2),
        col_range: (uc1, uc2),
        header_row: None,
        from_selection: false,
        clamped: false,
    })
}

/// 列出供列选择下拉框使用的列元数据（复用 `sheet_split::columns` 识别多级表头）。
pub fn scope_columns(
    sheet: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    scope: &RowScope,
    skip_header: bool,
) -> Vec<SplitColumn> {
    let used_cols = effective_used_bounds(sheet)
        .map(|(_, c1, _, c2)| (c1.min(scope.col_range.0), c2.max(scope.col_range.1)))
        .unwrap_or(scope.col_range);
    let layout = SplitLayout {
        header: if skip_header { scope.header_row } else { None },
        cols: used_cols,
        rows: scope.row_range,
    };
    let mut cols = columns(sheet, styles, sys, &layout);
    if cols.is_empty() {
        for col in scope.col_range.0..=scope.col_range.1.min(scope.col_range.0.saturating_add(64)) {
            cols.push(SplitColumn {
                col,
                title: String::new(),
                date: false,
            });
        }
    }
    cols
}

fn effective_used_bounds(sheet: &Sheet) -> Option<(u32, u32, u32, u32)> {
    effective_used_bounds_ex(sheet, false)
}

fn effective_used_bounds_ex(
    sheet: &Sheet,
    include_trailing_hidden: bool,
) -> Option<(u32, u32, u32, u32)> {
    let mut bounds = sheet.used_bounds();
    if let (Some(mr), Some(mc)) = (sheet.merges.max_row(), sheet.merges.max_col()) {
        bounds = Some(match bounds {
            Some((r1, c1, r2, c2)) => (r1, c1, r2.max(mr), c2.max(mc)),
            None => (0, 0, mr, mc),
        });
    }
    if include_trailing_hidden
        && let Some(&(_, last_hidden)) = sheet.hidden_rows.intervals().last()
        && let Some((r1, c1, r2, c2)) = bounds
    {
        bounds = Some((r1, c1, r2.max(last_hidden), c2));
    }
    bounds
}

#[inline]
fn row_is_hidden(sheet: &Sheet, r: u32) -> bool {
    sheet.hidden_rows.contains(&r) || sheet.hidden_rows_user.contains(&r)
}

/// 当工作表启用自动筛选，或存在筛选隐藏、手动隐藏、分组折叠的行时，默认仅处理可见行。
#[inline]
pub fn default_visible_only(sheet: &Sheet) -> bool {
    sheet.filter.is_some()
        || !sheet.hidden_rows.is_empty()
        || !sheet.hidden_rows_user.is_empty()
}

fn short_text(s: &str) -> String {
    let mut out: String = s.chars().take(SAMPLE_CHARS).collect();
    if s.chars().count() > SAMPLE_CHARS {
        out.push('…');
    }
    out
}

fn check_cancelled(scanned: &mut usize, cancelled: &dyn Fn() -> bool) -> Result<()> {
    *scanned += 1;
    if (*scanned).is_multiple_of(CANCEL_EVERY) {
        ensure!(!cancelled(), "已取消");
    }
    Ok(())
}

// ============================================================================
// Mode 1: 批量填充空单元格（FillBlanks）
// ============================================================================

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FillStrategy {
    /// 向下填充上方最近非空值
    #[default]
    Down,
    /// 向上填充下方最近非空值
    Up,
    /// 向右填充左侧最近非空值
    Right,
    /// 向左填充右侧最近非空值
    Left,
    /// 填充固定值
    Fixed,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FillRequest {
    pub strategy: FillStrategy,
    pub fixed_value: String,
    /// 仅 `Fixed` 有效：勾选时始终按文本写入（保留前导零等），否则有限纯数字解析为数值。
    pub fixed_as_text: bool,
    /// 仅方向填充有效：同步来源单元格的数字格式，保留目标单元格原有字体/边框/底色。
    pub copy_number_format: bool,
}

impl Default for FillRequest {
    fn default() -> Self {
        Self {
            strategy: FillStrategy::Down,
            fixed_value: String::new(),
            fixed_as_text: false,
            copy_number_format: true,
        }
    }
}

impl FillRequest {
    /// 参数尚未填写完整（仅 `Fixed` 且输入为空时）。
    pub fn is_blank(&self) -> bool {
        self.strategy == FillStrategy::Fixed && self.fixed_value.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct FillWrite {
    pub row: u32,
    pub col: u32,
    pub value: Value,
    /// `(目标原样式, 来源样式)`：仅当开启「同步来源单元格数字格式」且格式不同时有值。
    pub style_pair: Option<(u16, u16)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FillSample {
    pub row: u32,
    pub col: u32,
    pub display: String,
}

#[derive(Clone, Debug, Default)]
pub struct FillPlan {
    pub writes: Vec<FillWrite>,
    pub samples: Vec<FillSample>,
    /// 规划时的样式表快照，供提交时合并数字格式。
    pub styles: StyleTable,
    /// 选区包含整列/整行或超大区域，已自动裁剪到已用数据区域。
    pub clamped: bool,
    /// 跳过：自动筛选隐藏行中的空单元格。
    pub skipped_hidden: usize,
    /// 跳过：工作表保护下处于锁定状态的空单元格。
    pub skipped_locked: usize,
    /// 跳过：合并单元格内部从属格（绝不写入）。
    pub skipped_merge_interior: usize,
    /// 跳过：方向填充时，在选区内沿来源方向找不到非空邻居的空单元格。
    pub skipped_no_source: usize,
    /// 是否包含任何需要同步数字格式的写入。
    pub has_style_writes: bool,
}

impl FillPlan {
    /// 转为仅内容的统一写入列表（当 `has_style_writes == false` 时可直接走 `CellBatchIntent`）。
    pub fn cell_writes(&self) -> Vec<crate::tx::CellWrite> {
        self.writes
            .iter()
            .map(|w| {
                crate::tx::CellWrite::cell(
                    w.row,
                    w.col,
                    Cell {
                        value: w.value.clone(),
                        formula: None,
                    },
                )
            })
            .collect()
    }
}

/// 合并外观（取自 `base`）与数字格式（取自 `source[from]`），供提交阶段延迟写入样式表。
pub fn merge_number_format(
    styles: &mut StyleTable,
    base: u16,
    source: &StyleTable,
    from: u16,
) -> Result<u16> {
    crate::lookup_fill::merged_style(styles, base, source, from)
}

fn number_format_differs(styles: &StyleTable, dst_sid: u16, src_sid: u16) -> bool {
    if dst_sid == src_sid {
        return false;
    }
    let dst_fmt = styles.get(dst_sid).format.as_str();
    let src_fmt = styles.get(src_sid).format.as_str();
    if dst_fmt == src_fmt {
        return false;
    }
    !(is_general_format_code(dst_fmt) && is_general_format_code(src_fmt))
}

fn parse_fixed_value(text: &str, as_text: bool) -> Result<Value> {
    ensure!(
        text.len() <= MAX_UTF16 || text.encode_utf16().count() <= MAX_UTF16,
        "固定值超过 {MAX_UTF16} 个字符，单元格放不下"
    );
    if as_text {
        return Ok(Value::text(text));
    }
    let trimmed = text.trim();
    if !trimmed.is_empty()
        && let Ok(n) = trimmed.parse::<f64>()
        && n.is_finite()
    {
        return Ok(Value::Number(n));
    }
    Ok(Value::text(text))
}

fn is_blank_authored(sheet: &Sheet, r: u32, c: u32) -> bool {
    if sheet.spilled.contains(&CellRef::new(r, c)) {
        return false;
    }
    match sheet.authored_input(r, c) {
        None => true,
        Some(cell) => cell.formula.is_none() && matches!(cell.value, Value::Empty),
    }
}

fn source_value_at(sheet: &Sheet, r: u32, c: u32) -> Option<(Value, u16)> {
    let (ar, ac) = sheet.merges.at(r, c).map_or((r, c), |m| (m.0, m.1));
    let v = sheet.value_ref(ar, ac);
    match v.as_ref() {
        Value::Empty => None,
        Value::Text(s) if s.is_empty() => None,
        other => Some((other.clone(), sheet.style_of(ar, ac))),
    }
}

fn is_definitely_locked(sheet: &Sheet, styles: &StyleTable, r: u32, c: u32) -> bool {
    if !sheet.protection.as_ref().is_some_and(|p| p.sheet) {
        return false;
    }
    if !styles.get(sheet.style_of(r, c)).locked {
        return false;
    }
    // 落在「允许用户编辑区域」内的格子交由提交阶段结合口令授权统一复核。
    let in_editable_range = sheet.protected_ranges.iter().any(|pr| {
        pr.sqref
            .iter()
            .any(|&(r1, c1, r2, c2)| r >= r1.min(r2) && r <= r1.max(r2) && c >= c1.min(c2) && c <= c1.max(c2))
    });
    !in_editable_range
}

fn clamp_fill_rect(
    sheet: &Sheet,
    used: Option<(u32, u32, u32, u32)>,
    raw: (u32, u32, u32, u32),
) -> Result<Option<((u32, u32, u32, u32), bool)>> {
    let mut r1 = raw.0.min(raw.2);
    let mut r2 = raw.0.max(raw.2);
    let mut c1 = raw.1.min(raw.3);
    let mut c2 = raw.1.max(raw.3);
    ensure!(r2 < MAX_ROWS && c2 < MAX_COLS, "选区超出工作表范围");

    let whole_col = crate::transfer::covers_all_rows(r1, r2);
    let whole_row = crate::transfer::covers_all_columns(c1, c2);
    let area = (u64::from(r2 - r1) + 1).saturating_mul(u64::from(c2 - c1) + 1);
    let huge_area = area > MAX_FILL_WRITES as u64;

    if whole_col || whole_row || huge_area {
        let Some((ur1, uc1, ur2, uc2)) = used else {
            return Ok(None);
        };
        if whole_col || huge_area {
            if whole_col {
                r1 = ur1;
                r2 = ur2;
            } else {
                r2 = r2.min(ur2);
            }
        }
        if whole_row || huge_area {
            if whole_row {
                c1 = uc1;
                c2 = uc2;
            } else {
                c2 = c2.min(uc2);
            }
        }
        if r1 > r2 || c1 > c2 {
            return Ok(None);
        }
        let clamped_area = (u64::from(r2 - r1) + 1).saturating_mul(u64::from(c2 - c1) + 1);
        ensure!(
            clamped_area <= MAX_FILL_WRITES as u64 * 4,
            "选区过大，请缩小选区后分批填充"
        );
        return Ok(Some(((r1, c1, r2, c2), true)));
    }
    let _ = sheet;
    Ok(Some(((r1, c1, r2, c2), false)))
}

/// 规划「批量填充空单元格」：仅向真正的空白格写入，绝不覆盖已有值、公式、合并从属格或溢出格。
pub fn plan_fill_blanks(
    sheet: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    rects: &[(u32, u32, u32, u32)],
    req: &FillRequest,
    cancelled: &dyn Fn() -> bool,
) -> Result<FillPlan> {
    let mut plan = FillPlan::default();
    if rects.is_empty() || req.is_blank() {
        return Ok(plan);
    }
    let fixed_val = if req.strategy == FillStrategy::Fixed {
        Some(parse_fixed_value(&req.fixed_value, req.fixed_as_text)?)
    } else {
        None
    };

    let used = effective_used_bounds(sheet);
    let multi = rects.len() > 1;
    let mut seen: HashSet<(u32, u32)> = HashSet::new();
    let mut no_source_cells: HashSet<(u32, u32)> = HashSet::new();
    let mut filled_map: std::collections::HashMap<(u32, u32), (Value, u16)> =
        std::collections::HashMap::new();
    let mut scanned = 0usize;

    let mut visit_cell = |r: u32,
                          c: u32,
                          last: &mut Option<(Value, u16)>,
                          plan: &mut FillPlan,
                          scanned: &mut usize|
     -> Result<()> {
        check_cancelled(scanned, cancelled)?;

        // 1. 筛选隐藏行：不写入，也不把被筛掉的行作为传播来源。
        if sheet.hidden_rows.contains(&r) {
            if sheet.merges.at(r, c).is_none_or(|m| (m.0, m.1) == (r, c))
                && is_blank_authored(sheet, r, c)
                && (!multi || seen.insert((r, c)))
            {
                plan.skipped_hidden += 1;
            }
            return Ok(());
        }

        // 2. 合并单元格从属格：绝不写入，但沿用其合并锚点值作为传播来源（锚点所在行未被隐藏时）。
        if let Some((mr1, mc1, _, _)) = sheet.merges.at(r, c)
            && (r, c) != (mr1, mc1)
        {
            if !sheet.hidden_rows.contains(&mr1)
                && let Some(src) = source_value_at(sheet, mr1, mc1)
            {
                *last = Some(src);
            }
            if !multi || seen.insert((r, c)) {
                plan.skipped_merge_interior += 1;
            }
            return Ok(());
        }

        // 3. 已有内容、公式或动态数组溢出格：绝不覆盖，但可作为方向填充的来源值。
        if !is_blank_authored(sheet, r, c) {
            if let Some(src) = source_value_at(sheet, r, c) {
                *last = Some(src);
            }
            return Ok(());
        }

        // 4. 多选区重叠去重：仅对已确定写入或明确锁定/隐藏跳过的格永久去重；
        //    前一个矩形中因缺少来源而未填充的空格不放入 `seen`，允许后续覆盖它的矩形补填。
        if multi && seen.contains(&(r, c)) {
            if let Some(prev) = filled_map.get(&(r, c)) {
                *last = Some(prev.clone());
            }
            return Ok(());
        }

        // 5. 工作表保护下的锁定格跳过并计数。
        if is_definitely_locked(sheet, styles, r, c) {
            if multi {
                seen.insert((r, c));
            }
            plan.skipped_locked += 1;
            return Ok(());
        }

        // 6. 计算目标值与可选数字格式。
        let (value, src_sid) = match req.strategy {
            FillStrategy::Fixed => (fixed_val.clone().unwrap(), None),
            FillStrategy::Down | FillStrategy::Up | FillStrategy::Right | FillStrategy::Left => {
                let Some((v, sid)) = last.as_ref() else {
                    if multi {
                        no_source_cells.insert((r, c));
                    } else {
                        plan.skipped_no_source += 1;
                    }
                    return Ok(());
                };
                (v.clone(), Some(*sid))
            }
        };

        ensure!(
            plan.writes.len() < MAX_FILL_WRITES,
            "待填充的空单元格超过上限（最多 {MAX_FILL_WRITES} 格），请缩小选区"
        );

        let style_pair = if req.copy_number_format
            && let Some(src) = src_sid
        {
            let dst = sheet.style_of(r, c);
            number_format_differs(styles, dst, src).then_some((dst, src))
        } else {
            None
        };
        if style_pair.is_some() {
            plan.has_style_writes = true;
        }
        if multi {
            seen.insert((r, c));
            no_source_cells.remove(&(r, c));
            let eff_sid = style_pair.map_or_else(|| sheet.style_of(r, c), |(_, s)| s);
            filled_map.insert((r, c), (value.clone(), eff_sid));
        }
        plan.writes.push(FillWrite {
            row: r,
            col: c,
            value,
            style_pair,
        });
        Ok(())
    };

    for &raw in rects {
        let Some(((r1, c1, r2, c2), clamped)) = clamp_fill_rect(sheet, used, raw)? else {
            continue;
        };
        plan.clamped |= clamped;
        match req.strategy {
            FillStrategy::Down => {
                for c in c1..=c2 {
                    let mut last = None;
                    for r in r1..=r2 {
                        visit_cell(r, c, &mut last, &mut plan, &mut scanned)?;
                    }
                }
            }
            FillStrategy::Up => {
                for c in c1..=c2 {
                    let mut last = None;
                    for r in (r1..=r2).rev() {
                        visit_cell(r, c, &mut last, &mut plan, &mut scanned)?;
                    }
                }
            }
            FillStrategy::Right => {
                for r in r1..=r2 {
                    let mut last = None;
                    for c in c1..=c2 {
                        visit_cell(r, c, &mut last, &mut plan, &mut scanned)?;
                    }
                }
            }
            FillStrategy::Left => {
                for r in r1..=r2 {
                    let mut last = None;
                    for c in (c1..=c2).rev() {
                        visit_cell(r, c, &mut last, &mut plan, &mut scanned)?;
                    }
                }
            }
            FillStrategy::Fixed => {
                let mut last = None;
                for r in r1..=r2 {
                    for c in c1..=c2 {
                        visit_cell(r, c, &mut last, &mut plan, &mut scanned)?;
                    }
                }
            }
        }
    }

    if multi {
        plan.skipped_no_source = no_source_cells.len();
    }
    // 统一按行列升序排列，便于页局部性写入和清晰预览。
    plan.writes.sort_unstable_by_key(|w| (w.row, w.col));
    for w in plan.writes.iter().take(SAMPLES) {
        let fmt_sid = w
            .style_pair
            .map_or_else(|| sheet.style_of(w.row, w.col), |(_, src)| src);
        let fmt = styles.get(fmt_sid).format.as_str();
        let display = short_text(&format_value_in(sys, &w.value, fmt));
        plan.samples.push(FillSample {
            row: w.row,
            col: w.col,
            display,
        });
    }
    if plan.has_style_writes {
        plan.styles = styles.clone();
    }
    Ok(plan)
}

// ============================================================================
// Mode 2: 高级批量插行（InsertRows）
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InsertKind {
    /// 每隔 `every` 行数据插入 `count` 个空行（`every` ∈ 1..=100，`count` ∈ 1..=20）。
    EveryNRows { every: u32, count: u32 },
    /// 指定列相邻数据行的值发生变化时，在两组之间插入 `count` 个空行（`count` ∈ 1..=10）。
    OnKeyChange { col: u32, count: u32 },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InsertRequest {
    pub row_range: (u32, u32),
    pub col_range: (u32, u32),
    pub header_row: Option<u32>,
    pub skip_header: bool,
    pub kind: InsertKind,
    /// 仅统计并在可见行之间插行（跳过筛选隐藏与手动隐藏行；存在自动筛选或筛选隐藏行时默认开启）。
    pub visible_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InsertSample {
    /// 在该 0 基行号之后插入（即插入到 `after_row + 1` 之前）。
    pub after_row: u32,
    pub count: u32,
    /// 可选变化详情（如 `"研发部 → 市场部"`）。
    pub detail: String,
}

#[derive(Clone, Debug, Default)]
pub struct InsertPlan {
    /// 传给 `TxIntent::from_multi_insert_with_inserted_borders` 的升序插入位置（插前 0 基行号，可重复表示多行）。
    pub positions: Vec<u32>,
    /// 插入点个数。
    pub spot_count: usize,
    /// 总插入行数（等于 `positions.len()`）。
    pub total_rows: usize,
    /// 跳过：筛选隐藏或手动隐藏的行数。
    pub skipped_hidden: usize,
    pub samples: Vec<InsertSample>,
}

impl InsertPlan {
    /// 若所有插入行都集中在同一位置，返回 `(at, count)`。
    pub fn single_spot(&self) -> Option<(u32, u32)> {
        if self.spot_count == 1 && !self.positions.is_empty() {
            Some((self.positions[0], self.positions.len() as u32))
        } else {
            None
        }
    }
}

/// 标记 `[r1..=r2]` 范围内哪些行含有效数据（稀疏扫描 + 合并区域展开，避免 O(rows × cols)）。
fn mark_occupied_rows(sheet: &Sheet, r1: u32, r2: u32, col_hi: u32) -> Vec<bool> {
    let span = (r2 - r1 + 1) as usize;
    let mut occupied = vec![false; span];
    // 删除整行同样会删除选择列之外的批注。仅含回复或摘要的行也要保留。
    for pos in sheet.notes.keys().chain(sheet.threads.keys()) {
        if (r1..=r2).contains(&pos.row) {
            occupied[(pos.row - r1) as usize] = true;
        }
    }
    for (pos, view) in sheet.iter_rect_views((r1, 0, r2, col_hi)) {
        let non_blank = view.has_formula()
            || match view.as_str() {
                Some(s) => !s.trim().is_empty(),
                None => !view.value_is_empty(),
            };
        if non_blank {
            occupied[(pos.row - r1) as usize] = true;
        }
    }
    for (mr1, mc1, mr2, _) in sheet.merges.overlapping_rect(r1, 0, r2, col_hi) {
        let anchor_non_blank = sheet.get_view(mr1, mc1).is_some_and(|v| {
            v.has_formula()
                || match v.as_str() {
                    Some(s) => !s.trim().is_empty(),
                    None => !v.value_is_empty(),
                }
        });
        if anchor_non_blank {
            let lo = mr1.max(r1);
            let hi = mr2.min(r2);
            for r in lo..=hi {
                occupied[(r - r1) as usize] = true;
            }
        }
    }
    occupied
}

/// 规划「高级批量插行」并执行边界、合并、透视表、数组公式及 `WorkbookTx::preflight` 完整校验。
pub fn plan_insert_rows(
    wb: &Workbook,
    sheet_idx: usize,
    req: &InsertRequest,
    cancelled: &dyn Fn() -> bool,
) -> Result<InsertPlan> {
    let sheet = wb
        .sheets
        .get(sheet_idx)
        .ok_or_else(|| anyhow::anyhow!("目标工作表不存在"))?;
    ensure!(
        req.row_range.0 <= req.row_range.1 && req.row_range.1 < MAX_ROWS,
        "作用行范围超出工作表边界"
    );
    if sheet
        .protection
        .as_ref()
        .is_some_and(|p| p.sheet && !p.can(ProtOp::InsertRows))
    {
        bail!("工作表已受保护，不允许插入行");
    }

    let data_start = if req.skip_header
        && let Some(hdr) = req.header_row
        && hdr >= req.row_range.0
    {
        hdr.saturating_add(1)
    } else {
        req.row_range.0
    };
    let data_end = req.row_range.1;
    if data_start >= data_end {
        return Ok(InsertPlan::default());
    }

    let mut spots: Vec<(u32, u32, String)> = Vec::new();
    let mut skipped_hidden = 0usize;
    let mut scanned = 0usize;

    match req.kind {
        InsertKind::EveryNRows { every, count } => {
            ensure!((1..=100).contains(&every), "间隔行数须在 1 到 100 之间");
            ensure!((1..=20).contains(&count), "每次插入行数须在 1 到 20 之间");
            if req.visible_only {
                let mut seen_visible = 0u32;
                for r in data_start..=data_end {
                    check_cancelled(&mut scanned, cancelled)?;
                    if row_is_hidden(sheet, r) {
                        skipped_hidden += 1;
                        continue;
                    }
                    if seen_visible == every {
                        spots.push((r, count, String::new()));
                        let total_so_far = spots.len().saturating_mul(count as usize);
                        ensure!(
                            total_so_far <= MAX_INSERT_ROWS,
                            "单次批量插入行数超过上限（最多 {MAX_INSERT_ROWS} 行），请增大间隔或缩小范围"
                        );
                        seen_visible = 1;
                    } else {
                        seen_visible += 1;
                    }
                }
            } else {
                let mut r = data_start.saturating_add(every);
                while r <= data_end {
                    check_cancelled(&mut scanned, cancelled)?;
                    spots.push((r, count, String::new()));
                    let total_so_far = spots.len().saturating_mul(count as usize);
                    ensure!(
                        total_so_far <= MAX_INSERT_ROWS,
                        "单次批量插入行数超过上限（最多 {MAX_INSERT_ROWS} 行），请增大间隔或缩小范围"
                    );
                    r = match r.checked_add(every) {
                        Some(next) => next,
                        None => break,
                    };
                }
            }
        }
        InsertKind::OnKeyChange { col, count } => {
            ensure!(col < MAX_COLS, "所选关键列超出工作表范围");
            ensure!((1..=10).contains(&count), "每组之间插入行数须在 1 到 10 之间");
            let col_hi = sheet
                .used_bounds()
                .map_or(req.col_range.1.max(col), |b| b.3.max(req.col_range.1).max(col));
            let occupied = mark_occupied_rows(sheet, data_start, data_end, col_hi);
            let mut prev_key: Option<String> = None;
            for r in data_start..=data_end {
                check_cancelled(&mut scanned, cancelled)?;
                if req.visible_only && row_is_hidden(sheet, r) {
                    skipped_hidden += 1;
                    continue;
                }
                if !occupied[(r - data_start) as usize] {
                    // 已有空白分隔行，不重复再插空行。
                    prev_key = None;
                    continue;
                }
                let (ar, ac) = sheet.merges.at(r, col).map_or((r, col), |m| (m.0, m.1));
                let cur = format_cell_display(sheet, &wb.styles, wb.date_system, ar, ac)
                    .trim()
                    .to_owned();
                if let Some(prev) = &prev_key
                    && *prev != cur
                {
                    let show = |s: &str| {
                        if s.is_empty() {
                            "（空）".to_owned()
                        } else {
                            short_text(s)
                        }
                    };
                    let detail = format!("{} → {}", show(prev), show(&cur));
                    spots.push((r, count, detail));
                    let total_so_far = spots.len().saturating_mul(count as usize);
                    ensure!(
                        total_so_far <= MAX_INSERT_ROWS,
                        "单次批量插入行数超过上限（最多 {MAX_INSERT_ROWS} 行），请缩小范围或换一列"
                    );
                }
                prev_key = Some(cur);
            }
        }
    }

    if spots.is_empty() {
        return Ok(InsertPlan {
            skipped_hidden,
            ..InsertPlan::default()
        });
    }

    // 校验 1：绝不切开纵向合并单元格。
    let spot_rows: Vec<u32> = spots.iter().map(|&(r, _, _)| r).collect();
    for &(mr1, mc1, mr2, mc2) in sheet.merges.iter() {
        let (r1, r2) = (mr1.min(mr2), mr1.max(mr2));
        if r1 < r2 {
            let idx = spot_rows.partition_point(|&pos| pos <= r1);
            if let Some(&pos) = spot_rows.get(idx)
                && pos <= r2
            {
                bail!(
                    "无法在第 {} 行后插行：会切开合并单元格 {}:{}",
                    pos,
                    cell_name(r1, mc1.min(mc2)),
                    cell_name(r2, mc1.max(mc2)),
                );
            }
        }
    }

    // 校验 2：绝不切开数据透视表报表区（含页字段筛选按钮所在行）。
    for p in wb.pivots.iter().filter(|p| p.target_sheet == sheet_idx) {
        let mut pr1 = p.rect.0.min(p.rect.2).min(p.anchor.0);
        let mut pr2 = p.rect.0.max(p.rect.2).max(p.anchor.0);
        for b in &p.last_meta.filter_buttons {
            pr1 = pr1.min(b.row);
            pr2 = pr2.max(b.row);
        }
        let idx = spot_rows.partition_point(|&pos| pos <= pr1);
        if let Some(&pos) = spot_rows.get(idx)
            && pos <= pr2
        {
            bail!("无法在第 {} 行后插行：插入位置会切开数据透视表区域", pos);
        }
    }
    for p in wb
        .external_pivots
        .iter()
        .filter(|p| p.sheet_id == sheet.identity)
    {
        let (pr1, pr2) = (p.rect.0.min(p.rect.2), p.rect.0.max(p.rect.2));
        let idx = spot_rows.partition_point(|&pos| pos <= pr1);
        if let Some(&pos) = spot_rows.get(idx)
            && pos <= pr2
        {
            bail!("无法在第 {} 行后插行：插入位置会切开数据透视表区域", pos);
        }
    }

    // 校验 3：绝不切开 CSE 数组公式区域。
    for &(_, (ar1, _, ar2, _)) in &sheet.arrays {
        let (r1, r2) = (ar1.min(ar2), ar1.max(ar2));
        if r1 < r2 {
            let idx = spot_rows.partition_point(|&pos| pos <= r1);
            if let Some(&pos) = spot_rows.get(idx)
                && pos <= r2
            {
                bail!("无法在第 {} 行后插行：插入位置会切开数组公式区域", pos);
            }
        }
    }

    // 校验 4：构造最终排序位置并经由统一 `WorkbookTx::preflight` 核验所有 16 类坐标参与者与末行越界。
    let mut positions = Vec::with_capacity(spots.iter().map(|s| s.1 as usize).sum());
    for &(before_row, count, _) in &spots {
        positions.extend(std::iter::repeat_n(before_row, count as usize));
    }
    ensure!(
        positions.len() <= MAX_INSERT_ROWS,
        "单次批量插入行数超过上限（最多 {MAX_INSERT_ROWS} 行）"
    );
    let intent = TxIntent::from_multi_insert_with_inserted_borders(
        sheet_idx,
        Axis::Row,
        positions.clone(),
    );
    if let Err(err) = WorkbookTx::preflight(wb, &intent) {
        bail!("{}", err.message());
    }

    let samples = spots
        .iter()
        .take(SAMPLES)
        .map(|(before_row, count, detail)| InsertSample {
            after_row: before_row.saturating_sub(1),
            count: *count,
            detail: detail.clone(),
        })
        .collect();

    Ok(InsertPlan {
        total_rows: positions.len(),
        spot_count: spots.len(),
        positions,
        skipped_hidden,
        samples,
    })
}

// ============================================================================
// Mode 3: 按条件批量删行（DeleteRows）
// ============================================================================

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TextMatchKind {
    #[default]
    Contains,
    Equals,
    StartsWith,
    EndsWith,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DeleteCondition {
    /// 整行为空
    AllBlank,
    /// 指定列为空
    ColBlank { col: u32 },
    /// 指定列等于 / 包含 / 开头为 / 结尾为指定文本
    ColTextMatch {
        col: u32,
        kind: TextMatchKind,
        needle: String,
        case_sensitive: bool,
    },
    /// 指定列数值为 0
    ColZero { col: u32 },
    /// 指定列含错误值（#N/A、#DIV/0!、#VALUE! 等）
    ColError { col: u32 },
    /// 当前自动筛选隐藏的行
    HiddenByFilter,
}

impl DeleteCondition {
    /// 文本匹配条件尚未输入匹配内容。
    pub fn is_blank(&self) -> bool {
        matches!(self, Self::ColTextMatch { needle, .. } if needle.is_empty())
    }

    pub fn column(&self) -> Option<u32> {
        match *self {
            Self::ColBlank { col }
            | Self::ColTextMatch { col, .. }
            | Self::ColZero { col }
            | Self::ColError { col } => Some(col),
            Self::AllBlank | Self::HiddenByFilter => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DeleteRequest {
    pub row_range: (u32, u32),
    pub col_range: (u32, u32),
    pub header_row: Option<u32>,
    pub skip_header: bool,
    pub condition: DeleteCondition,
    /// 反向删除：保留符合条件的行，删除作用范围内的其余行。
    pub invert: bool,
    /// 仅作用于可见行（对非 `HiddenByFilter` 条件跳过筛选隐藏与手动隐藏行；
    /// 避免在自动筛选下误删或反向删除时销毁隐藏数据）。
    pub visible_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteSample {
    pub row: u32,
    pub summary: String,
}

#[derive(Clone, Debug, Default)]
pub struct DeletePlan {
    /// 严格递增、互不重叠、已合并相邻区间的闭区间行号列表。
    pub intervals: Vec<(u32, u32)>,
    pub matched_rows: usize,
    /// 跳过：因开启「仅处理可见行」而未参与判断与删除的隐藏行数。
    pub skipped_hidden: usize,
    pub samples: Vec<DeleteSample>,
    /// 涉及纵向合并单元格被部分切到的数量（整行删除后会自动收缩）。
    pub partial_merges: usize,
    /// 报表区被整块删除的透视表数量。
    pub removed_pivots: usize,
}

fn format_row_summary(
    sheet: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    row: u32,
    col_range: (u32, u32),
    focus_col: Option<u32>,
) -> String {
    let mut parts = Vec::new();
    let mut picked_cols = Vec::new();
    if let Some(fc) = focus_col {
        let (ar, ac) = sheet.merges.at(row, fc).map_or((row, fc), |m| (m.0, m.1));
        let txt = format_cell_display(sheet, styles, sys, ar, ac);
        let txt = txt.trim();
        let shown = if txt.is_empty() {
            "（空）".to_owned()
        } else {
            short_text(txt)
        };
        parts.push(format!("{}: {}", col_label(fc), shown));
        picked_cols.push(fc);
    }
    let (c1, c2) = sheet
        .used_bounds()
        .map(|(_, uc1, _, uc2)| (uc1.min(col_range.0), uc2.max(col_range.1)))
        .unwrap_or(col_range);
    let c2 = c2.min(c1.saturating_add(32));
    for c in c1..=c2 {
        if picked_cols.contains(&c) {
            continue;
        }
        let (ar, ac) = sheet.merges.at(row, c).map_or((row, c), |m| (m.0, m.1));
        let txt = format_cell_display(sheet, styles, sys, ar, ac);
        let txt = txt.trim();
        if !txt.is_empty() {
            parts.push(format!("{}: {}", col_label(c), short_text(txt)));
            picked_cols.push(c);
            if parts.len() >= 3 {
                break;
            }
        }
    }
    if parts.is_empty() {
        "（空行）".to_owned()
    } else {
        short_text(&parts.join("  |  "))
    }
}

/// 规划「按条件批量删行」，生成合并后的递增闭区间并校验保护、透视表与数组公式安全性。
pub fn plan_delete_rows(
    wb: &Workbook,
    sheet_idx: usize,
    req: &DeleteRequest,
    cancelled: &dyn Fn() -> bool,
) -> Result<DeletePlan> {
    plan_delete_rows_in_intervals(wb, sheet_idx, req, None, cancelled)
}

/// Intersect an explicit multi-area selection with the inferred row scope.
/// A present empty set never falls back to the whole current data range.
pub fn plan_delete_rows_in_intervals(
    wb: &Workbook,
    sheet_idx: usize,
    req: &DeleteRequest,
    intervals: Option<&[(u32, u32)]>,
    cancelled: &dyn Fn() -> bool,
) -> Result<DeletePlan> {
    if let Some(runs) = intervals {
        ensure!(
            runs.iter().all(|&(a, b)| a <= b && b < MAX_ROWS)
                && runs.windows(2).all(|p| p[0].1 < p[1].0),
            "待删除行区间无效或相交"
        );
        if runs.is_empty() {
            return Ok(DeletePlan::default());
        }
    }
    let sheet = wb
        .sheets
        .get(sheet_idx)
        .ok_or_else(|| anyhow::anyhow!("目标工作表不存在"))?;
    ensure!(
        req.row_range.0 <= req.row_range.1 && req.row_range.1 < MAX_ROWS,
        "作用行范围超出工作表边界"
    );
    if req.condition.is_blank() {
        return Ok(DeletePlan::default());
    }
    if sheet
        .protection
        .as_ref()
        .is_some_and(|p| p.sheet && !p.can(ProtOp::DeleteRows))
    {
        bail!("工作表已受保护，不允许删除行");
    }

    let scan_start = if req.skip_header
        && let Some(hdr) = req.header_row
        && hdr >= req.row_range.0
    {
        hdr.saturating_add(1)
    } else {
        req.row_range.0
    };
    let scan_end = req.row_range.1;
    if scan_start > scan_end {
        return Ok(DeletePlan::default());
    }

    // 整行为空条件：先做一次稀疏扫描得到非空行掩码（覆盖全表已用列，防止误删选区外仍有数据的行）。
    let occupied = if matches!(req.condition, DeleteCondition::AllBlank) {
        let col_hi = sheet
            .used_bounds()
            .map_or(req.col_range.1, |b| b.3.max(req.col_range.1));
        Some(mark_occupied_rows(sheet, scan_start, scan_end, col_hi))
    } else {
        None
    };

    let lowered_needle = match &req.condition {
        DeleteCondition::ColTextMatch {
            needle,
            case_sensitive: false,
            ..
        } => Some(needle.to_lowercase()),
        _ => None,
    };

    let skip_hidden =
        req.visible_only && !matches!(req.condition, DeleteCondition::HiddenByFilter);
    let mut plan = DeletePlan::default();
    let mut scanned = 0usize;

    let fallback = [(scan_start, scan_end)];
    let rows = intervals
        .unwrap_or(&fallback)
        .iter()
        .flat_map(|&(lo, hi)| lo.max(scan_start)..=hi.min(scan_end));
    for r in rows {
        check_cancelled(&mut scanned, cancelled)?;
        if skip_hidden && row_is_hidden(sheet, r) {
            plan.skipped_hidden += 1;
            continue;
        }
        let raw_match = match &req.condition {
            DeleteCondition::AllBlank => !occupied.as_ref().unwrap()[(r - scan_start) as usize],
            DeleteCondition::ColBlank { col } => {
                let (ar, ac) = sheet.merges.at(r, *col).map_or((r, *col), |m| (m.0, m.1));
                match sheet.get_view(ar, ac) {
                    None => true,
                    Some(v) => {
                        !v.has_formula()
                            && match v.as_str() {
                                Some(s) => s.trim().is_empty(),
                                None => v.value_is_empty(),
                            }
                    }
                }
            }
            DeleteCondition::ColTextMatch {
                col,
                kind,
                needle,
                case_sensitive,
            } => {
                let (ar, ac) = sheet.merges.at(r, *col).map_or((r, *col), |m| (m.0, m.1));
                let display = format_cell_display(sheet, &wb.styles, wb.date_system, ar, ac);
                let (hay, pat): (std::borrow::Cow<'_, str>, &str) = if *case_sensitive {
                    (std::borrow::Cow::Borrowed(display.as_str()), needle.as_str())
                } else {
                    (
                        std::borrow::Cow::Owned(display.to_lowercase()),
                        lowered_needle.as_deref().unwrap_or(""),
                    )
                };
                match kind {
                    TextMatchKind::Contains => hay.contains(pat),
                    TextMatchKind::Equals => hay == pat,
                    TextMatchKind::StartsWith => hay.starts_with(pat),
                    TextMatchKind::EndsWith => hay.ends_with(pat),
                }
            }
            DeleteCondition::ColZero { col } => {
                let (ar, ac) = sheet.merges.at(r, *col).map_or((r, *col), |m| (m.0, m.1));
                matches!(sheet.value_ref(ar, ac).as_ref(), Value::Number(n) if *n == 0.0)
            }
            DeleteCondition::ColError { col } => {
                let (ar, ac) = sheet.merges.at(r, *col).map_or((r, *col), |m| (m.0, m.1));
                matches!(sheet.value_ref(ar, ac).as_ref(), Value::Error(_))
            }
            DeleteCondition::HiddenByFilter => sheet.hidden_rows.contains(&r),
        };

        let should_delete = if req.invert { !raw_match } else { raw_match };
        if !should_delete {
            continue;
        }

        plan.matched_rows += 1;
        if plan.samples.len() < SAMPLES {
            let summary = if matches!(req.condition, DeleteCondition::AllBlank) && !req.invert {
                "（空行）".to_owned()
            } else {
                format_row_summary(
                    sheet,
                    &wb.styles,
                    wb.date_system,
                    r,
                    req.col_range,
                    req.condition.column(),
                )
            };
            plan.samples.push(DeleteSample { row: r, summary });
        }

        if let Some(last) = plan.intervals.last_mut()
            && r == last.1.saturating_add(1)
        {
            last.1 = r;
        } else {
            ensure!(
                plan.intervals.len() < MAX_DELETE_INTERVALS,
                "待删除的不连续行区间超过上限（最多 {MAX_DELETE_INTERVALS} 段），请缩小范围"
            );
            plan.intervals.push((r, r));
        }
    }

    if plan.intervals.is_empty() {
        return Ok(plan);
    }

    ensure!(
        (plan.matched_rows as u64) < u64::from(MAX_ROWS),
        "不能删除整张工作表的全部行"
    );

    if let Err(msg) = validate_delete_row_intervals_on_workbook(wb, sheet_idx, &plan.intervals) {
        bail!("{msg}");
    }

    if let Some(del) = RowDeleteMap::from_intervals(&plan.intervals) {
        plan.partial_merges = sheet
            .merges
            .iter()
            .filter(|&&(r1, _, r2, _)| {
                let (lo, hi) = (r1.min(r2), r1.max(r2));
                lo < hi && del.partially_slices_span(lo, hi)
            })
            .count();
        plan.removed_pivots = wb
            .pivots
            .iter()
            .filter(|p| {
                let (lo, hi) = (p.rect.0.min(p.rect.2), p.rect.0.max(p.rect.2));
                p.target_sheet == sheet_idx && del.map_range(lo, hi).is_none()
            })
            .count();
    }

    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formula::ErrKind;
    use crate::model::{Cell, Workbook};
    use crate::protection::{ProtPerms, SheetProtection};
    use crate::style::CellStyle;

    fn text(s: &str) -> Cell {
        Cell {
            value: Value::text(s),
            formula: None,
        }
    }

    fn num(n: f64) -> Cell {
        Cell {
            value: Value::Number(n),
            formula: None,
        }
    }

    fn formula(f: &str, cached: Value) -> Cell {
        Cell {
            value: cached,
            formula: Some(f.into()),
        }
    }

    fn apply_fill_to_sheet(wb: &mut Workbook, sheet: usize, plan: &FillPlan) {
        for w in &plan.writes {
            wb.sheets[sheet].set(
                w.row,
                w.col,
                Cell {
                    value: w.value.clone(),
                    formula: None,
                },
            );
            if let Some((dst, src)) = w.style_pair {
                let sid = merge_number_format(&mut wb.styles, dst, &plan.styles, src).unwrap();
                wb.sheets[sheet].set_style(w.row, w.col, sid);
            }
        }
    }

    #[test]
    fn fill_blanks_all_five_strategies_and_fixed_number_vs_text() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        // Down: A1="研发", A2=blank, A3=blank, A4="市场", A5=blank
        sh.set(0, 0, text("研发"));
        sh.set(3, 0, text("市场"));
        let req = FillRequest {
            strategy: FillStrategy::Down,
            ..Default::default()
        };
        let p = plan_fill_blanks(&wb.sheets[0], &wb.styles, wb.date_system, &[(0, 0, 4, 0)], &req, &|| false).unwrap();
        let pairs: Vec<_> = p.writes.iter().map(|w| (w.row, w.value.clone())).collect();
        assert_eq!(
            pairs,
            vec![
                (1, Value::text("研发")),
                (2, Value::text("研发")),
                (4, Value::text("市场")),
            ]
        );
        assert_eq!(p.samples.len(), 3);
        assert_eq!(p.samples[0].display, "研发");

        // Up: B1=blank, B2="华东", B3=blank, B4="华南"
        wb.sheets[0].set(1, 1, text("华东"));
        wb.sheets[0].set(3, 1, text("华南"));
        let req_up = FillRequest {
            strategy: FillStrategy::Up,
            ..Default::default()
        };
        let p = plan_fill_blanks(&wb.sheets[0], &wb.styles, wb.date_system, &[(0, 1, 3, 1)], &req_up, &|| false).unwrap();
        let pairs: Vec<_> = p.writes.iter().map(|w| (w.row, w.value.clone())).collect();
        assert_eq!(pairs, vec![(0, Value::text("华东")), (2, Value::text("华南"))]);

        // Right & Left on row 0 cols 3..=6: D1=10, E1=blank, F1=20, G1=blank
        wb.sheets[0].set(0, 3, num(10.0));
        wb.sheets[0].set(0, 5, num(20.0));
        let req_right = FillRequest {
            strategy: FillStrategy::Right,
            ..Default::default()
        };
        let p = plan_fill_blanks(&wb.sheets[0], &wb.styles, wb.date_system, &[(0, 3, 0, 6)], &req_right, &|| false).unwrap();
        assert_eq!(
            p.writes.iter().map(|w| (w.col, w.value.clone())).collect::<Vec<_>>(),
            vec![(4, Value::Number(10.0)), (6, Value::Number(20.0))]
        );

        let req_left = FillRequest {
            strategy: FillStrategy::Left,
            ..Default::default()
        };
        let p = plan_fill_blanks(&wb.sheets[0], &wb.styles, wb.date_system, &[(0, 3, 0, 6)], &req_left, &|| false).unwrap();
        assert_eq!(
            p.writes.iter().map(|w| (w.col, w.value.clone())).collect::<Vec<_>>(),
            vec![(4, Value::Number(20.0))]
        );
        assert_eq!(p.skipped_no_source, 1, "G1 右侧无非空值，保持空白");

        // Fixed: parses finite number by default, keeps text when fixed_as_text=true
        let req_num = FillRequest {
            strategy: FillStrategy::Fixed,
            fixed_value: "0".into(),
            fixed_as_text: false,
            copy_number_format: false,
        };
        let p = plan_fill_blanks(&wb.sheets[0], &wb.styles, wb.date_system, &[(0, 3, 0, 6)], &req_num, &|| false).unwrap();
        assert_eq!(
            p.writes.iter().map(|w| (w.col, w.value.clone())).collect::<Vec<_>>(),
            vec![(4, Value::Number(0.0)), (6, Value::Number(0.0))]
        );

        let req_txt = FillRequest {
            strategy: FillStrategy::Fixed,
            fixed_value: "001".into(),
            fixed_as_text: true,
            copy_number_format: false,
        };
        let p = plan_fill_blanks(&wb.sheets[0], &wb.styles, wb.date_system, &[(0, 3, 0, 6)], &req_txt, &|| false).unwrap();
        assert_eq!(
            p.writes.iter().map(|w| (w.col, w.value.clone())).collect::<Vec<_>>(),
            vec![(4, Value::text("001")), (6, Value::text("001"))]
        );
    }

    #[test]
    fn fill_blanks_clamps_whole_column_skips_hidden_merges_spills_formulas_and_copies_date_format() {
        let mut wb = Workbook::new_blank();
        let date_sid = wb.styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let unlocked_sid = wb.styles.intern(CellStyle {
            locked: false,
            ..Default::default()
        });
        {
            let sh = &mut wb.sheets[0];
            // A1:A2 merged with anchor A1 = date 45000 (2023-03-15)
            sh.set(0, 0, num(45000.0));
            sh.set_style(0, 0, date_sid);
            sh.merges.push((0, 0, 1, 0));
            // A3 blank (visible, unlocked)
            sh.set_style(2, 0, unlocked_sid);
            // A4 hidden blank
            sh.hidden_rows.insert(3);
            sh.set_style(3, 0, unlocked_sid);
            // A5 formula returning empty — must NEVER be overwritten!
            sh.set(4, 0, formula("=\"\"", Value::text("")));
            // A6 dynamic array spill anchor + A7 spill tail — must NEVER be overwritten!
            sh.set(5, 0, formula("=SEQUENCE(2)", Value::Empty));
            // A8 blank below spill tail (should inherit 2 from A7!)
            sh.set_style(7, 0, unlocked_sid);
            // Put anchor marker in row 8 so used_bounds covers up to row 8
            sh.set(8, 1, text("end"));
            sh.set_style(8, 0, unlocked_sid);
        }
        crate::formula::recalc_all_force(&mut wb);
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(6, 0)));

        // Whole-column selection A:A + overlapping rect must clamp cleanly to used_bounds (row 0..=8)
        let req = FillRequest {
            strategy: FillStrategy::Down,
            copy_number_format: true,
            ..Default::default()
        };
        let p = plan_fill_blanks(
            &wb.sheets[0],
            &wb.styles,
            wb.date_system,
            &[(0, 0, MAX_ROWS - 1, 0), (0, 0, 5, 0)],
            &req,
            &|| false,
        )
        .unwrap();
        assert!(p.clamped, "整列选区必须裁剪至已用区域");
        assert_eq!(p.skipped_hidden, 1, "隐藏行 A4 跳过");
        assert_eq!(p.skipped_merge_interior, 1, "合并从属格 A2 跳过");
        assert_eq!(
            p.writes.iter().map(|w| (w.row, w.value.clone())).collect::<Vec<_>>(),
            vec![
                (2, Value::Number(45000.0)),
                (7, Value::Number(2.0)),
                (8, Value::Number(2.0)),
            ]
        );
        assert!(p.has_style_writes);
        assert_eq!(p.samples[0].display, "2023-03-15", "日期预览按来源数字格式展示");

        apply_fill_to_sheet(&mut wb, 0, &p);
        assert_eq!(
            format_cell_display(&wb.sheets[0], &wb.styles, wb.date_system, 2, 0),
            "2023-03-15"
        );
        assert!(wb.sheets[0].formula_of(4, 0).is_some(), "公式未被覆盖");
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(6, 0)), "溢出格未被覆盖");

        // Protected sheet skips locked blanks and counts skipped_locked
        wb.sheets[0].protection = Some(SheetProtection {
            algorithm: String::new(),
            hash: String::new(),
            salt: String::new(),
            spin: 0,
            legacy: None,
            sheet: true,
            objects: false,
            scenarios: false,
            perms: ProtPerms::select_only(),
        });
        wb.sheets[0].set(0, 2, text("K"));
        wb.sheets[0].set_style(1, 2, unlocked_sid);
        // C3 remains default locked=true
        let p2 = plan_fill_blanks(&wb.sheets[0], &wb.styles, wb.date_system, &[(0, 2, 2, 2)], &req, &|| false).unwrap();
        assert_eq!(p2.writes.len(), 1);
        assert_eq!(p2.writes[0].row, 1);
        assert_eq!(p2.skipped_locked, 1);
    }

    #[test]
    fn insert_rows_every_n_and_on_key_change_and_rejects_merge_split_and_overflow() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        let rows = [
            ("部门", "金额"),
            ("研发部", "10"),
            ("研发部 ", "20"),
            ("市场部", "30"),
            ("市场部", "40"),
            ("财务部", "50"),
        ];
        for (r, (d, a)) in rows.into_iter().enumerate() {
            sh.set(r as u32, 0, text(d));
            if r == 0 {
                sh.set(r as u32, 1, text(a));
            } else {
                sh.set(r as u32, 1, num(a.parse().unwrap()));
            }
        }

        // EveryNRows: skip header (row 0), data rows 1..=5, every 2 rows insert 2 blank rows
        let req_n = InsertRequest {
            row_range: (0, 5),
            col_range: (0, 1),
            header_row: Some(0),
            skip_header: true,
            kind: InsertKind::EveryNRows { every: 2, count: 2 },
            visible_only: false,
        };
        let p = plan_insert_rows(&wb, 0, &req_n, &|| false).unwrap();
        assert_eq!(p.spot_count, 2);
        assert_eq!(p.total_rows, 4);
        assert_eq!(p.positions, vec![3, 3, 5, 5]);
        assert_eq!(p.samples[0].after_row, 2);

        // OnKeyChange: col 0, ignores trailing space ("研发部" == "研发部 ")
        let req_key = InsertRequest {
            row_range: (0, 5),
            col_range: (0, 1),
            header_row: Some(0),
            skip_header: true,
            kind: InsertKind::OnKeyChange { col: 0, count: 1 },
            visible_only: false,
        };
        let p = plan_insert_rows(&wb, 0, &req_key, &|| false).unwrap();
        assert_eq!(p.spot_count, 2);
        assert_eq!(p.positions, vec![3, 5]);
        assert_eq!(p.samples[0].detail, "研发部 → 市场部");
        assert_eq!(p.samples[1].detail, "市场部 → 财务部");

        // Vertical merge spanning rows 2..=3 must be rejected cleanly
        wb.sheets[0].merges.push((2, 1, 3, 1));
        let err = plan_insert_rows(&wb, 0, &req_key, &|| false).unwrap_err().to_string();
        assert!(err.contains("合并单元格"), "{err}");
        wb.sheets[0].merges.clear();

        // Overflow near MAX_ROWS must be rejected cleanly
        wb.sheets[0].set(MAX_ROWS - 1, 0, text("bottom"));
        let err = plan_insert_rows(&wb, 0, &req_key, &|| false).unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn delete_rows_all_six_conditions_invert_and_interval_merging() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, text("名称"));
        sh.set(0, 1, text("金额"));
        // row 1: normal ("甲", 100)
        sh.set(1, 0, text("甲-正式"));
        sh.set(1, 1, num(100.0));
        // row 2: completely blank
        // row 3: completely blank (adjacent to row 2 -> merges into (2, 3))
        // row 4: col 0 blank, col 1 = 0
        sh.set(4, 1, num(0.0));
        // row 5: text match + error in col 1
        sh.set(5, 0, text("作废-乙"));
        sh.set(5, 1, Cell { value: Value::Error(ErrKind::Div0), formula: Some("=1/0".into()) });
        // row 6: hidden by filter, text "作废-丙"
        sh.set(6, 0, text("作废-丙"));
        sh.set(6, 1, num(0.0));
        sh.hidden_rows.insert(6);

        let run = |cond: DeleteCondition, invert: bool| {
            let req = DeleteRequest {
                row_range: (0, 6),
                col_range: (0, 1),
                header_row: Some(0),
                skip_header: true,
                condition: cond,
                invert,
                visible_only: false,
            };
            plan_delete_rows(&wb, 0, &req, &|| false).unwrap()
        };

        // 1. AllBlank -> rows 2, 3 merged into (2, 3)
        let p = run(DeleteCondition::AllBlank, false);
        assert_eq!(p.intervals, vec![(2, 3)]);
        assert_eq!(p.matched_rows, 2);

        // 2. ColBlank col 0 -> rows 2, 3, 4 merged into (2, 4)
        let p = run(DeleteCondition::ColBlank { col: 0 }, false);
        assert_eq!(p.intervals, vec![(2, 4)]);

        // 3. ColTextMatch StartsWith "作废" -> rows 5, 6 merged into (5, 6)
        let p = run(
            DeleteCondition::ColTextMatch {
                col: 0,
                kind: TextMatchKind::StartsWith,
                needle: "作废".into(),
                case_sensitive: false,
            },
            false,
        );
        assert_eq!(p.intervals, vec![(5, 6)]);

        // 4. ColZero col 1 -> rows 4, 6 -> two intervals [(4,4), (6,6)]
        let p = run(DeleteCondition::ColZero { col: 1 }, false);
        assert_eq!(p.intervals, vec![(4, 4), (6, 6)]);

        // 5. ColError col 1 -> row 5
        let p = run(DeleteCondition::ColError { col: 1 }, false);
        assert_eq!(p.intervals, vec![(5, 5)]);

        // 6. HiddenByFilter -> row 6
        let p = run(DeleteCondition::HiddenByFilter, false);
        assert_eq!(p.intervals, vec![(6, 6)]);

        // 7. Invert on ColZero: keeps header (row 0) and zero rows (4, 6), deletes 1, 2, 3, 5
        let p = run(DeleteCondition::ColZero { col: 1 }, true);
        assert_eq!(p.intervals, vec![(1, 3), (5, 5)]);
        assert_eq!(p.matched_rows, 4);
    }

    #[test]
    fn delete_rows_text_match_modes_dates_merges_protection_and_cancellation() {
        let mut wb = Workbook::new_blank();
        wb.date_system = DateSystem::D1904;
        let date_sid = wb.styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, text("编码"));
            sh.set(0, 1, text("日期"));
            sh.set(1, 0, text("Abc-01"));
            sh.set(1, 1, num(0.0)); // 1904-01-01
            sh.set_style(1, 1, date_sid);
            sh.set(2, 0, text("abc-02"));
            sh.set(2, 1, num(366.0)); // 1905-01-01
            sh.set_style(2, 1, date_sid);
            // Row 3 is covered by vertical merge A3:A4 with anchor A3="Keep" -> neither row 3 nor row 4 is AllBlank
            sh.set(3, 0, text("Keep"));
            sh.merges.push((3, 0, 4, 0));
            // Row 5 has formula returning "" -> NOT AllBlank
            sh.set(5, 0, formula("=\"\"", Value::text("")));
            // Row 6 is truly blank
            sh.set(7, 0, text("END"));
        }

        let run = |wb: &Workbook, cond: DeleteCondition| {
            let req = DeleteRequest {
                row_range: (0, 7),
                col_range: (0, 1),
                header_row: Some(0),
                skip_header: true,
                condition: cond,
                invert: false,
                visible_only: false,
            };
            plan_delete_rows(wb, 0, &req, &|| false)
        };

        // Case-insensitive Equals / Contains / EndsWith
        let p = run(
            &wb,
            DeleteCondition::ColTextMatch {
                col: 0,
                kind: TextMatchKind::Equals,
                needle: "abc-01".into(),
                case_sensitive: false,
            },
        )
        .unwrap();
        assert_eq!(p.intervals, vec![(1, 1)]);
        let p = run(
            &wb,
            DeleteCondition::ColTextMatch {
                col: 0,
                kind: TextMatchKind::Equals,
                needle: "abc-01".into(),
                case_sensitive: true,
            },
        )
        .unwrap();
        assert!(p.intervals.is_empty());
        let p = run(
            &wb,
            DeleteCondition::ColTextMatch {
                col: 0,
                kind: TextMatchKind::EndsWith,
                needle: "-02".into(),
                case_sensitive: true,
            },
        )
        .unwrap();
        assert_eq!(p.intervals, vec![(2, 2)]);

        // Date display matching respects 1904 date system
        let p = run(
            &wb,
            DeleteCondition::ColTextMatch {
                col: 1,
                kind: TextMatchKind::Contains,
                needle: "1904-01-01".into(),
                case_sensitive: false,
            },
        )
        .unwrap();
        assert_eq!(p.intervals, vec![(1, 1)]);

        // AllBlank skips merge interior row 4 and formula row 5, matches only row 6
        let p = run(&wb, DeleteCondition::AllBlank).unwrap();
        assert_eq!(p.intervals, vec![(6, 6)]);

        // Partial CSE array slice must be rejected
        wb.sheets[0]
            .arrays
            .push((CellRef::new(1, 0), (1, 0, 2, 0)));
        let err = run(
            &wb,
            DeleteCondition::ColTextMatch {
                col: 0,
                kind: TextMatchKind::EndsWith,
                needle: "-02".into(),
                case_sensitive: true,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("数组公式"), "{err}");
        wb.sheets[0].arrays.clear();

        // Sheet protection without DeleteRows must be rejected
        wb.sheets[0].protection = Some(SheetProtection {
            algorithm: String::new(),
            hash: String::new(),
            salt: String::new(),
            spin: 0,
            legacy: None,
            sheet: true,
            objects: false,
            scenarios: false,
            perms: ProtPerms::select_only(),
        });
        assert!(run(&wb, DeleteCondition::AllBlank).unwrap_err().to_string().contains("受保护"));
        wb.sheets[0].protection = None;

        // Cancellation stops large scan cleanly
        let large_req = FillRequest {
            strategy: FillStrategy::Fixed,
            fixed_value: "0".into(),
            fixed_as_text: false,
            copy_number_format: false,
        };
        let err = plan_fill_blanks(
            &wb.sheets[0],
            &wb.styles,
            wb.date_system,
            &[(0, 0, CANCEL_EVERY as u32 + 10, 0)],
            &large_req,
            &|| true,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("已取消"), "{err}");
    }

    #[test]
    fn fill_blanks_overlapping_multi_rects_propagate_without_duplicates() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, text("总部"));
        let req = FillRequest {
            strategy: FillStrategy::Down,
            ..Default::default()
        };
        let p = plan_fill_blanks(
            &wb.sheets[0],
            &wb.styles,
            wb.date_system,
            &[(0, 0, 2, 0), (1, 0, 4, 0)],
            &req,
            &|| false,
        )
        .unwrap();
        assert_eq!(
            p.writes.iter().map(|w| (w.row, w.value.clone())).collect::<Vec<_>>(),
            vec![
                (1, Value::text("总部")),
                (2, Value::text("总部")),
                (3, Value::text("总部")),
                (4, Value::text("总部")),
            ]
        );
    }

    #[test]
    fn m15_fill_blanks_overlapping_multi_rects_do_not_blacklist_no_source_cells() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, text("研发部"));
        let req = FillRequest {
            strategy: FillStrategy::Down,
            ..Default::default()
        };
        // First rect A3:A4 has no source above it; second rect A1:A5 has A1="研发部".
        let p = plan_fill_blanks(
            &wb.sheets[0],
            &wb.styles,
            wb.date_system,
            &[(2, 0, 3, 0), (0, 0, 4, 0)],
            &req,
            &|| false,
        )
        .unwrap();
        assert_eq!(
            p.writes.iter().map(|w| (w.row, w.value.clone())).collect::<Vec<_>>(),
            vec![
                (1, Value::text("研发部")),
                (2, Value::text("研发部")),
                (3, Value::text("研发部")),
                (4, Value::text("研发部")),
            ]
        );
        assert_eq!(p.skipped_no_source, 0);

        // If BOTH rects lack a source, A3:A4 are deduplicated in skipped_no_source.
        let p2 = plan_fill_blanks(
            &wb.sheets[0],
            &wb.styles,
            wb.date_system,
            &[(2, 0, 3, 0), (2, 0, 4, 0)],
            &req,
            &|| false,
        )
        .unwrap();
        assert!(p2.writes.is_empty());
        assert_eq!(p2.skipped_no_source, 3);
    }

    #[test]
    fn h10_visible_only_skips_hidden_rows_in_delete_invert_insert_and_scope() {
        let mut manual = Sheet::new("手动隐藏");
        assert!(!default_visible_only(&manual));
        manual.hidden_rows_user.insert(3);
        assert!(default_visible_only(&manual), "手动隐藏或折叠的行默认也不能被删");

        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, text("部门"));
            sh.set(0, 1, text("金额"));
            sh.set(1, 0, text("研发"));
            sh.set(1, 1, num(100.0));
            sh.set(2, 0, text("研发"));
            sh.set(2, 1, num(0.0));
            sh.set(3, 0, text("市场")); // filter hidden
            sh.set(3, 1, num(0.0));
            sh.set(4, 0, text("财务")); // user hidden
            sh.set(4, 1, num(500.0));
            sh.set(5, 0, text("研发"));
            sh.set(5, 1, num(200.0));
            sh.hidden_rows.insert(3);
            sh.hidden_rows.insert(10); // trailing hidden row beyond data
            sh.hidden_rows_user.insert(4);
        }

        // 1) resolve_row_scope only extends to trailing last_hidden when include_trailing_hidden=true.
        let scope_normal = resolve_row_scope(&wb.sheets[0], (1, 0), &[(1, 0, 1, 0)]).unwrap();
        assert_eq!(scope_normal.row_range, (0, 5));
        let scope_filter =
            resolve_row_scope_ex(&wb.sheets[0], (1, 0), &[(1, 0, 1, 0)], true).unwrap();
        assert_eq!(scope_filter.row_range, (0, 10));
        assert!(default_visible_only(&wb.sheets[0]));

        // 2) DeleteRows visible_only=true + invert=true preserves BOTH filter-hidden and user-hidden rows!
        let del_req = DeleteRequest {
            row_range: (0, 5),
            col_range: (0, 1),
            header_row: Some(0),
            skip_header: true,
            condition: DeleteCondition::ColZero { col: 1 },
            invert: true,
            visible_only: true,
        };
        let dp = plan_delete_rows(&wb, 0, &del_req, &|| false).unwrap();
        assert_eq!(dp.intervals, vec![(1, 1), (5, 5)]);
        assert_eq!(dp.skipped_hidden, 2);

        // 3) HiddenByFilter still targets filter-hidden rows even if visible_only=true.
        let hid_req = DeleteRequest {
            row_range: (0, 10),
            col_range: (0, 1),
            header_row: Some(0),
            skip_header: true,
            condition: DeleteCondition::HiddenByFilter,
            invert: false,
            visible_only: true,
        };
        let hp = plan_delete_rows(&wb, 0, &hid_req, &|| false).unwrap();
        assert_eq!(hp.intervals, vec![(3, 3), (10, 10)]);

        // 4) InsertRows visible_only=true counts only visible rows [1, 2, 5] and never inserts inside hidden block!
        let ins_every = InsertRequest {
            row_range: (0, 5),
            col_range: (0, 1),
            header_row: Some(0),
            skip_header: true,
            kind: InsertKind::EveryNRows { every: 2, count: 1 },
            visible_only: true,
        };
        let ip = plan_insert_rows(&wb, 0, &ins_every, &|| false).unwrap();
        assert_eq!(ip.positions, vec![5]);
        assert_eq!(ip.skipped_hidden, 2);

        // OnKeyChange with visible_only=true: visible rows 1, 2, 5 are all "研发" -> NO split despite hidden "市场"/"财务"!
        let ins_key = InsertRequest {
            row_range: (0, 5),
            col_range: (0, 1),
            header_row: Some(0),
            skip_header: true,
            kind: InsertKind::OnKeyChange { col: 0, count: 1 },
            visible_only: true,
        };
        let ik = plan_insert_rows(&wb, 0, &ins_key, &|| false).unwrap();
        assert!(ik.positions.is_empty());
        assert_eq!(ik.skipped_hidden, 2);
    }
}

#[cfg(test)]
mod m5p2d_edits_407;
