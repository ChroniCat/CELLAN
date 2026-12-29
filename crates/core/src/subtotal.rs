//! 分类汇总：按某一列把**相邻的相同值**归成一组，每组下面插一行小计，末尾加总计。
//!
//! 和 Excel 一致的口径：
//! - 只对相邻同值分组（Excel 也要求先按该列排序，界面上会提示）
//! - 小计用 `SUBTOTAL(9/1/2/4/5, 区域)`，不是 SUM —— 这样以后再嵌套分类汇总
//!   或手动筛选时，小计不会把自己算进去
//! - 明细行打上分级显示级别 1，小计行是级别 2 的父级位置（汇总行在下方）
//! - 插入行复用 `Sheet::insert_rows`，所以条件格式/数据验证/批注会跟着一起移动

use crate::model::{Cell, Sheet, Value, Workbook};
#[cfg(test)]
use crate::structural::Structural;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum SubFn {
    #[default]
    Sum,
    Average,
    Count,
    Max,
    Min,
}

impl SubFn {
    /// SUBTOTAL 的函数号
    pub fn code(self) -> u8 {
        match self {
            SubFn::Average => 1,
            SubFn::Count => 2,
            SubFn::Max => 4,
            SubFn::Min => 5,
            SubFn::Sum => 9,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            SubFn::Sum => "求和",
            SubFn::Average => "平均值",
            SubFn::Count => "计数",
            SubFn::Max => "最大值",
            SubFn::Min => "最小值",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubtotalReport {
    /// 插了几组
    pub groups: usize,
    /// 插了几行（含总计行）
    pub rows: usize,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SubtotalPlan {
    pub report: SubtotalReport,
    pub delete_intervals: Vec<(u32, u32)>,
    pub insert_positions: Vec<u32>,
    pub written_coords: Vec<(u32, u32)>,
}

/// `region` 含表头行；`key_col` 分组列；`value_cols` 要汇总的列。
/// 返回插入的组数与行数。
///
/// Find group ends in original coordinates and move details and references together.
pub fn subtotal(
    sheet: &mut Sheet,
    region: (u32, u32, u32, u32),
    key_col: u32,
    value_cols: &[u32],
    f: SubFn,
) -> SubtotalReport {
    let mut book = Workbook::new_blank();
    std::mem::swap(sheet, &mut book.sheets[0]);
    let report = subtotal_workbook(&mut book, 0, region, key_col, value_cols, f);
    std::mem::swap(sheet, &mut book.sheets[0]);
    report
}

/// Insert summary rows and update all workbook references to the moved details.
pub fn subtotal_workbook(
    wb: &mut Workbook,
    sheet_idx: usize,
    region: (u32, u32, u32, u32),
    key_col: u32,
    value_cols: &[u32],
    f: SubFn,
) -> SubtotalReport {
    try_subtotal_workbook(wb, sheet_idx, region, key_col, value_cols, f).unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubtotalOpts {
    /// 替换当前分类汇总（删掉已有 SUBTOTAL 汇总行后再重算）
    pub replace_existing: bool,
    /// 每组数据分页（在每条小计行后插入手动水平分页符）
    pub page_break_between_groups: bool,
    /// 汇总结果显示在数据下方（默认 true）
    pub summary_below: bool,
}

impl Default for SubtotalOpts {
    fn default() -> Self {
        Self {
            replace_existing: true,
            page_break_between_groups: false,
            summary_below: true,
        }
    }
}

/// Removal deletes whole rows. A helper formula in a detail row, even a
/// real SUBTOTAL, does not establish ownership. Require the summary label
/// and the top-level, same-column subtotal shape emitted by this command.
fn is_subtotal_formula(f: &str, col: u32) -> bool {
    use crate::formula::Node;
    let text = f.trim().trim_start_matches('=').trim_start();
    if !text.get(..8).is_some_and(|s| s.eq_ignore_ascii_case("SUBTOTAL")) {
        return false;
    }
    let Ok(Node::Func(name, args)) = crate::formula::parse(text) else { return false };
    let [Node::Number(_), Node::Range(a, b)] = args.as_slice() else { return false };
    name.eq_ignore_ascii_case("SUBTOTAL") && [a, b].iter().all(|r| {
        r.col == i64::from(col) && r.sheet.is_none() && r.book.is_none()
    })
}

fn is_summary_row(sheet: &Sheet, row: u32, c1: u32, c2: u32) -> bool {
    let mut label = false;
    for (cell, view) in sheet.iter_rect_views((row, c1, row, c2)) {
        if let Some(f) = view.formula() {
            if !is_subtotal_formula(f.as_ref(), cell.col) {
                return false;
            }
            continue;
        }
        match view.value().as_ref() {
            Value::Text(s) if !label && (s.ends_with(" 汇总") || s.as_ref() == "总计"
                || s.ends_with(" Total") || s.eq_ignore_ascii_case("Grand Total")) => label = true,
            Value::Empty => {}
            _ => return false,
        }
    }
    label
}

pub(crate) fn find_subtotal_summary_rows(sheet: &Sheet, r1: u32, r2: u32, c1: u32, c2: u32) -> Vec<u32> {
    let mut rows = Vec::new();
    let p1 = r1 / crate::store::PAGE_ROWS;
    let p2 = r2 / crate::store::PAGE_ROWS;
    for (pi, page) in sheet.cells().iter_pages_in(p1, p2) {
        if !page.may_have_formula {
            continue;
        }
        let base = pi * crate::store::PAGE_ROWS;
        let lo = r1.saturating_sub(base);
        let hi = (r2 - base).min(crate::store::PAGE_ROWS - 1);
        for (_, slab) in page.cols.iter_entries_in(c1, c2) {
            let crate::store::ColSlab::Mixed(cs) = slab.as_ref() else {
                continue;
            };
            if cs.formula_mask == [0; 4] {
                continue;
            }
            for w in (lo / 64) as usize..=(hi / 64) as usize {
                let mut bits = cs.formula_mask[w];
                if w == (lo / 64) as usize {
                    bits &= !0u64 << (lo % 64);
                }
                if w == (hi / 64) as usize && (hi % 64) < 63 {
                    bits &= (1u64 << ((hi % 64) + 1)) - 1;
                }
                while bits != 0 {
                    let tz = bits.trailing_zeros();
                    bits &= bits - 1;
                    let ro = (w as u32) * 64 + tz;
                    if let Some(f) = slab.formula_of(ro)
                        && f.trim_start_matches(['=', ' ']).get(..8).is_some_and(|n| n.eq_ignore_ascii_case("SUBTOTAL"))
                    {
                        rows.push(base + ro);
                    }
                }
            }
        }
    }
    rows.sort_unstable();
    rows.dedup();
    rows.retain(|&r| is_summary_row(sheet, r, c1, c2));
    rows
}

pub fn try_subtotal_workbook(
    wb: &mut Workbook, sheet_idx: usize, region: (u32, u32, u32, u32),
    key_col: u32, value_cols: &[u32], f: SubFn,
) -> Result<SubtotalReport, &'static str> {
    try_subtotal_workbook_opts(wb, sheet_idx, region, key_col, value_cols, f, SubtotalOpts {
        replace_existing: false,
        page_break_between_groups: false,
        summary_below: true,
    })
}

pub fn try_subtotal_workbook_opts(
    wb: &mut Workbook,
    sheet_idx: usize,
    region: (u32, u32, u32, u32),
    key_col: u32,
    value_cols: &[u32],
    f: SubFn,
    opts: SubtotalOpts,
) -> Result<SubtotalReport, &'static str> {
    try_subtotal_workbook_opts_plan(wb, sheet_idx, region, key_col, value_cols, f, opts)
        .map(|plan| plan.report)
}

/// 活动筛选或筛选隐藏行与分类汇总区域冲突时的拒绝提示（与 Excel 一致）。
pub const FILTER_CONFLICT: &str = "分类汇总区域包含活动筛选或筛选隐藏行，请先取消筛选后再执行";
/// 分类汇总插入位置与全表数据透视表冲突时的拒绝提示。
pub(crate) const PIVOT_CONFLICT: &str = "不能在数据透视表区域内插入分类汇总行";
/// 分类汇总插入位置与全表数组公式冲突时的拒绝提示。
pub(crate) const ARRAY_CONFLICT: &str = "不能在数组公式区域内插入分类汇总行";
const LAST_ROW: u32 = 1_048_575;
const OVERFLOW: &str = "分类汇总会将数据或格式移出工作表的最后一行";

/// 校验升序（可重复）的分类汇总插行位置不会切开整张工作表上任意数据透视表
/// （`wb.pivots` 含页字段筛选按钮、`wb.external_pivots`）或 CSE 数组公式区域（`sh.arrays`），
/// 口径与 `row_col_clean::plan_insert_rows` 完全对齐。
pub(crate) fn validate_subtotal_insert_positions(
    wb: &Workbook,
    sheet_idx: usize,
    insert_positions: &[u32],
) -> Result<(), &'static str> {
    if insert_positions.is_empty() {
        return Ok(());
    }
    let Some(sheet) = wb.sheets.get(sheet_idx) else {
        return Ok(());
    };
    let positions: std::borrow::Cow<'_, [u32]> =
        if insert_positions.windows(2).all(|w| w[0] <= w[1]) {
            std::borrow::Cow::Borrowed(insert_positions)
        } else {
            let mut sorted = insert_positions.to_vec();
            sorted.sort_unstable();
            std::borrow::Cow::Owned(sorted)
        };

    // 校验 1：绝不切开整张表上任意数据透视表（含页字段筛选按钮所在行）。
    for p in wb.pivots.iter().filter(|p| p.target_sheet == sheet_idx) {
        let mut pr1 = p.rect.0.min(p.rect.2).min(p.anchor.0);
        let mut pr2 = p.rect.0.max(p.rect.2).max(p.anchor.0);
        for b in &p.last_meta.filter_buttons {
            pr1 = pr1.min(b.row);
            pr2 = pr2.max(b.row);
        }
        let idx = positions.partition_point(|&pos| pos <= pr1);
        if positions.get(idx).is_some_and(|&pos| pos <= pr2) {
            return Err(PIVOT_CONFLICT);
        }
    }
    for p in wb
        .external_pivots
        .iter()
        .filter(|p| p.sheet_id == sheet.identity)
    {
        let (pr1, pr2) = (p.rect.0.min(p.rect.2), p.rect.0.max(p.rect.2));
        let idx = positions.partition_point(|&pos| pos <= pr1);
        if positions.get(idx).is_some_and(|&pos| pos <= pr2) {
            return Err(PIVOT_CONFLICT);
        }
    }

    // 校验 2：绝不切开整张表上任意 CSE 数组公式区域。
    for &(_, (ar1, _, ar2, _)) in &sheet.arrays {
        let (r1, r2) = (ar1.min(ar2), ar1.max(ar2));
        if r1 < r2 {
            let idx = positions.partition_point(|&pos| pos <= r1);
            if positions.get(idx).is_some_and(|&pos| pos <= r2) {
                return Err(ARRAY_CONFLICT);
            }
        }
    }
    Ok(())
}

#[inline]
fn cell_is_locked_on_sheet(wb: &Workbook, sh: &Sheet, r: u32, c: u32) -> bool {
    if !wb.styles.get(sh.style_of(r, c)).locked {
        return false;
    }
    !sh.protected_ranges
        .iter()
        .any(|pr| !pr.has_password() && pr.contains(r, c))
}

/// 在受保护工作表上删除整行区间 `intervals` 时，检查被删除的整行（覆盖全列 `0..MAX_COLS`，
/// 不限于分类汇总 `region`）是否存在任意锁定单元格。
pub(crate) fn row_intervals_have_any_locked_cell(
    wb: &Workbook,
    sh: &Sheet,
    intervals: &[(u32, u32)],
) -> bool {
    if sh.protection.as_ref().is_none_or(|p| !p.sheet) || intervals.is_empty() {
        return false;
    }
    let last_col = crate::sync::MAX_COLS - 1;
    let default_locked = wb.styles.get(0).locked;
    for &(lo, hi) in intervals {
        let lo = lo.min(hi);
        let hi = hi.max(lo);
        for r in lo..=hi {
            // 若存在无密码的 ProtectedRange 覆盖整行，则整行均已开放编辑。
            let row_fully_open = sh.protected_ranges.iter().any(|pr| {
                !pr.has_password()
                    && pr
                        .sqref
                        .iter()
                        .any(|&(a, b, d, e)| a <= r && d >= r && b == 0 && e >= last_col)
            });
            if row_fully_open {
                continue;
            }
            if let Some(&rsid) = sh.row_styles.get(&r) {
                if !wb.styles.get(rsid).locked {
                    // 行默认未锁定：仅显式单元格样式可覆盖为锁定（style_of 中 row_styles 优先于 col_styles）。
                    if sh.styles.iter_rect((r, 0, r, last_col)).any(|(k, sid)| {
                        wb.styles.get(sid).locked && cell_is_locked_on_sheet(wb, sh, k.row, k.col)
                    }) {
                        return true;
                    }
                    continue;
                }
            } else if !default_locked {
                // 工作表默认样式 0 未锁定：检查显式单元格样式和锁定列样式。
                if sh.styles.iter_rect((r, 0, r, last_col)).any(|(k, sid)| {
                    wb.styles.get(sid).locked && cell_is_locked_on_sheet(wb, sh, k.row, k.col)
                }) {
                    return true;
                }
                if sh.col_styles.iter().any(|(&col, &csid)| {
                    wb.styles.get(csid).locked && cell_is_locked_on_sheet(wb, sh, r, col)
                }) {
                    return true;
                }
                continue;
            }
            // 默认行样式处于锁定态：先 O(1) 探查首尾列，再扫描确认整行是否全部被逐格/区间解锁。
            if cell_is_locked_on_sheet(wb, sh, r, 0) || cell_is_locked_on_sheet(wb, sh, r, last_col)
            {
                return true;
            }
            for c in 1..last_col {
                if cell_is_locked_on_sheet(wb, sh, r, c) {
                    return true;
                }
            }
        }
    }
    false
}

fn compute_subtotal_groups_and_insertions(
    sheet: &Sheet,
    r1: u32,
    c1: u32,
    r2: u32,
    c2: u32,
    key_col: u32,
    replace_existing: bool,
) -> Result<(Vec<(u32, u32)>, Vec<u32>, bool), &'static str> {
    let has_existing_levels = !replace_existing
        && !sheet.row_levels.is_empty()
        && sheet.row_levels.keys().any(|&r| r > r1 && r <= r2);

    // 扫描分组（原始坐标）；嵌套模式下跳过已有 SUBTOTAL 汇总行
    let mut groups: Vec<(u32, u32)> = Vec::new();
    let existing_subtotals: std::collections::HashSet<u32> = if has_existing_levels {
        find_subtotal_summary_rows(sheet, r1 + 1, r2, c1, c2)
            .into_iter()
            .collect()
    } else {
        std::collections::HashSet::new()
    };
    let mut cur_start: Option<u32> = None;
    let mut cur_val = String::new();
    let mut last_detail = r1;
    for r in (r1 + 1)..=r2 {
        if has_existing_levels && existing_subtotals.contains(&r) {
            if let Some(st) = cur_start.take() {
                groups.push((st, last_detail));
            }
            continue;
        }
        let val_ref = sheet.value_ref(r, key_col);
        val_ref.with_display_str(|v| match cur_start {
            None => {
                cur_start = Some(r);
                cur_val.clear();
                cur_val.push_str(v);
                last_detail = r;
            }
            Some(st) => {
                if v != cur_val.as_str() {
                    groups.push((st, last_detail));
                    cur_start = Some(r);
                    cur_val.clear();
                    cur_val.push_str(v);
                }
                last_detail = r;
            }
        });
    }
    if let Some(st) = cur_start {
        groups.push((st, last_detail));
    }
    if groups.is_empty() {
        return Ok((groups, Vec::new(), has_existing_levels));
    }
    let mut insertions: Vec<u32> = groups.iter().map(|&(_, end)| end + 1).collect();
    if !has_existing_levels {
        insertions.push(r2 + 1);
    }
    let Some(total_at) = r2.checked_add(insertions.len() as u32) else {
        return Err(OVERFLOW);
    };
    if total_at > LAST_ROW {
        return Err(OVERFLOW);
    }
    Ok((groups, insertions, has_existing_levels))
}

/// 在不修改 `wb` 的前提下，预演计算分类汇总 `Apply` 的插行位置并校验全表透视表/CSE 数组与越界冲突。
pub(crate) fn preflight_subtotal_apply_insertions(
    wb: &Workbook,
    sheet_idx: usize,
    region: (u32, u32, u32, u32),
    key_col: u32,
    opts: SubtotalOpts,
) -> Result<(), &'static str> {
    let Some(sh) = wb.sheets.get(sheet_idx) else {
        return Ok(());
    };
    let (r1, c1, mut r2, c2) = region;
    if r2 <= r1 || key_col < c1 || key_col > c2 {
        return Ok(());
    }
    if r2 > LAST_ROW || (!opts.replace_existing && r2 >= LAST_ROW) {
        return Err(OVERFLOW);
    }
    let old_rows = if opts.replace_existing {
        find_subtotal_summary_rows(sh, r1 + 1, r2, c1, c2)
    } else {
        Vec::new()
    };
    let mut staged_opt: Option<Workbook> = None;
    if !old_rows.is_empty() {
        let mut intervals: Vec<(u32, u32)> = Vec::with_capacity(old_rows.len());
        for &rr in &old_rows {
            if let Some(last) = intervals.last_mut()
                && rr == last.1 + 1
            {
                last.1 = rr;
            } else {
                intervals.push((rr, rr));
            }
        }
        let mut staged = wb.clone();
        crate::structural::delete_row_intervals_wb(&mut staged, sheet_idx, &intervals);
        r2 = r2.saturating_sub(old_rows.len() as u32);
        if r2 <= r1 {
            return Ok(());
        }
        staged_opt = Some(staged);
    }
    let check_wb = staged_opt.as_ref().unwrap_or(wb);
    let (groups, insertions, _) = compute_subtotal_groups_and_insertions(
        &check_wb.sheets[sheet_idx],
        r1,
        c1,
        r2,
        c2,
        key_col,
        opts.replace_existing,
    )?;
    if groups.is_empty() {
        return Ok(());
    }
    validate_subtotal_insert_positions(check_wb, sheet_idx, &insertions)?;
    if crate::transform::CoordTransform::from_multi_insert(
        sheet_idx,
        crate::refs::Axis::Row,
        insertions,
    )
    .preflight(check_wb)
    .is_err()
    {
        return Err(OVERFLOW);
    }
    Ok(())
}

/// 判断分类汇总目标区域是否与工作表活动筛选条件或筛选/分级隐藏行相交。
pub fn region_intersects_active_filter(sh: &Sheet, region: (u32, u32, u32, u32)) -> bool {
    let (r1, c1, r2, c2) = region;
    if sh.hidden_rows.intersects_range(r1, r2) {
        return true;
    }
    if let Some(f) = &sh.filter
        && f.has_any_active()
    {
        let (fr1, fc1, fr2, fc2) = f.range;
        if fr1 <= r2 && r1 <= fr2 && fc1 <= c2 && c1 <= fc2 {
            return true;
        }
    }
    false
}

pub(crate) fn try_subtotal_workbook_opts_plan(
    wb: &mut Workbook,
    sheet_idx: usize,
    region: (u32, u32, u32, u32),
    key_col: u32,
    value_cols: &[u32],
    f: SubFn,
    opts: SubtotalOpts,
) -> Result<SubtotalPlan, &'static str> {
    if sheet_idx >= wb.sheets.len() {
        return Ok(SubtotalPlan::default());
    }
    let (r1, c1, mut r2, c2) = region;
    if r2 <= r1 || key_col < c1 || key_col > c2 {
        return Ok(SubtotalPlan::default());
    }
    if region_intersects_active_filter(&wb.sheets[sheet_idx], region) {
        return Err(FILTER_CONFLICT);
    }
    if r2 > LAST_ROW || (!opts.replace_existing && r2 >= LAST_ROW) {
        return Err(OVERFLOW);
    }

    // 在 CoW 副本上暂存整套操作（移除旧汇总行 -> 重新分组 -> MultiInsert 越界预检 -> 写入公式），
    // 任一路径返回 Err 时 `wb` 保持 100% 未修改。
    let mut staged = wb.clone();
    let mut delete_intervals: Vec<(u32, u32)> = Vec::new();

    // 替换当前分类汇总：先用单次批量删行移除区域内已有的 SUBTOTAL 汇总行并重置行分级
    if opts.replace_existing {
        let old_rows = find_subtotal_summary_rows(&staged.sheets[sheet_idx], r1 + 1, r2, c1, c2);
        if !old_rows.is_empty() {
            let mut intervals: Vec<(u32, u32)> = Vec::with_capacity(old_rows.len());
            for &rr in &old_rows {
                if let Some(last) = intervals.last_mut()
                    && rr == last.1 + 1
                {
                    last.1 = rr;
                } else {
                    intervals.push((rr, rr));
                }
            }
            let removed_count = old_rows.len() as u32;
            crate::structural::delete_row_intervals_wb(&mut staged, sheet_idx, &intervals);
            delete_intervals = intervals;
            r2 = r2.saturating_sub(removed_count);
            if let Some(sh) = staged.sheets.get_mut(sheet_idx)
                && !sh.row_levels.is_empty()
            {
                sh.row_levels.retain(|&r, _| r <= r1 || r > r2);
            }
            if r2 <= r1 {
                return Ok(SubtotalPlan::default());
            }
        }
    }

    let (groups, insertions, has_existing_levels) = compute_subtotal_groups_and_insertions(
        &staged.sheets[sheet_idx],
        r1,
        c1,
        r2,
        c2,
        key_col,
        opts.replace_existing,
    )?;
    if groups.is_empty() {
        return Ok(SubtotalPlan::default());
    }
    let n = groups.len();
    let total_at = r2 + insertions.len() as u32;
    validate_subtotal_insert_positions(&staged, sheet_idx, &insertions)?;
    if crate::transform::CoordTransform::from_multi_insert(
        sheet_idx,
        crate::refs::Axis::Row,
        insertions.clone(),
    )
    .preflight(&staged)
    .is_err()
    {
        return Err(OVERFLOW);
    }
    crate::structural::insert_subtotal_rows(&mut staged, sheet_idx, &insertions);
    let sheet = &mut staged.sheets[sheet_idx];
    let mut added_breaks: Vec<u32> = Vec::new();
    let mut written_coords: Vec<(u32, u32)> = Vec::new();
    for (i, (gs, ge)) in groups.iter().enumerate() {
        let shift = i as u32;
        let fgs = gs + shift;
        let fge = ge + shift;
        let sub_row = fge + 1;
        // Group membership uses the original keys. Format only the caption at
        // the first detail row's post-insert coordinate, with its inherited XF.
        let name = crate::style::format_cell_display(
            sheet,
            &staged.styles,
            staged.date_system,
            fgs,
            key_col,
        );
        // 写入分组列 `key_col`，绝不覆写无关首列 `c1`！
        sheet.set(
            sub_row,
            key_col,
            Cell {
                value: Value::Text(format!("{name} 汇总").into()),
                formula: None,
            },
        );
        written_coords.push((sub_row, key_col));
        for c in value_cols.iter().copied() {
            if c < c1 || c > c2 {
                continue;
            }
            let range = format!(
                "{}{}:{}{}",
                crate::model::col_label(c),
                fgs + 1,
                crate::model::col_label(c),
                fge + 1
            );
            let formula = format!("=SUBTOTAL({},{range})", f.code());
            let val = match f {
                SubFn::Count => Value::Number((fge - fgs + 1) as f64),
                _ => Value::Empty,
            };
            sheet.set(
                sub_row,
                c,
                Cell {
                    value: val,
                    formula: Some(formula.into()),
                },
            );
            written_coords.push((sub_row, c));
        }
        // 明细分级：嵌套汇总时保留原有层级并递增 1（上限 7），避免抹掉外层分组
        for r in fgs..=fge {
            let cur_lv = sheet.row_levels.get(&r).copied().unwrap_or(0);
            let next_lv = if has_existing_levels { (cur_lv + 1).min(7) } else { 1 };
            sheet.row_levels.insert(r, next_lv);
        }
        if has_existing_levels {
            let cur_lv = sheet.row_levels.get(&sub_row).copied().unwrap_or(0);
            sheet.row_levels.insert(sub_row, cur_lv.max(1));
        }
        if opts.page_break_between_groups && i + 1 < n {
            added_breaks.push(sub_row + 1);
        }
    }
    if !added_breaks.is_empty() {
        sheet.page.row_breaks.extend(added_breaks);
        sheet.page.row_breaks.sort_unstable();
        sheet.page.row_breaks.dedup();
        sheet.page_dirty = true;
    }
    // 非嵌套时添加总计行
    if !has_existing_levels {
        sheet.set(
            total_at,
            key_col,
            Cell {
                value: Value::Text("总计".into()),
                formula: None,
            },
        );
        written_coords.push((total_at, key_col));
        for c in value_cols.iter().copied() {
            if c < c1 || c > c2 {
                continue;
            }
            let col = crate::model::col_label(c);
            let formula = format!("=SUBTOTAL({},{col}{}:{col}{total_at})", f.code(), r1 + 2);
            sheet.set(
                total_at,
                c,
                Cell {
                    value: Value::Empty,
                    formula: Some(formula.into()),
                },
            );
            written_coords.push((total_at, c));
        }
    }
    sheet.edited = true;
    sheet.layout_dirty = true;
    written_coords.sort_unstable();
    written_coords.dedup();
    *wb = staged;
    let rows = insertions.len();
    Ok(SubtotalPlan {
        report: SubtotalReport { groups: n, rows },
        delete_intervals,
        insert_positions: insertions,
        written_coords,
    })
}

/// Remove all existing `SUBTOTAL(...)` summary rows in `region` (rows `r1 + 1..=r2`, cols `c1..=c2`),
/// clear region outline `row_levels` and group page breaks directly following removed summary rows,
/// and update all workbook references atomically.
pub fn try_remove_subtotal_workbook(
    wb: &mut Workbook,
    sheet_idx: usize,
    region: (u32, u32, u32, u32),
) -> Result<usize, &'static str> {
    try_remove_subtotal_workbook_plan(wb, sheet_idx, region).map(|(removed, _)| removed)
}

pub(crate) fn try_remove_subtotal_workbook_plan(
    wb: &mut Workbook,
    sheet_idx: usize,
    region: (u32, u32, u32, u32),
) -> Result<(usize, Vec<(u32, u32)>), &'static str> {
    if sheet_idx >= wb.sheets.len() {
        return Ok((0, Vec::new()));
    }
    let (r1, c1, r2, c2) = region;
    if r2 <= r1 || r2 >= crate::sync::MAX_ROWS || c2 >= crate::sync::MAX_COLS {
        return Ok((0, Vec::new()));
    }
    let mut staged = wb.clone();
    let old_rows = find_subtotal_summary_rows(&staged.sheets[sheet_idx], r1 + 1, r2, c1, c2);
    let has_levels = staged.sheets[sheet_idx]
        .row_levels
        .keys()
        .any(|&r| r > r1 && r <= r2);
    if old_rows.is_empty() && !has_levels {
        return Ok((0, Vec::new()));
    }
    let mut intervals: Vec<(u32, u32)> = Vec::with_capacity(old_rows.len());
    for &rr in &old_rows {
        if let Some(last) = intervals.last_mut()
            && rr == last.1 + 1
        {
            last.1 = rr;
        } else {
            intervals.push((rr, rr));
        }
    }
    if !old_rows.is_empty() {
        if let Some(sh) = staged.sheets.get_mut(sheet_idx)
            && !sh.page.row_breaks.is_empty()
        {
            let prev_len = sh.page.row_breaks.len();
            sh.page.row_breaks.retain(|&b| {
                !(b > 0 && old_rows.binary_search(&(b - 1)).is_ok())
            });
            if sh.page.row_breaks.len() != prev_len {
                sh.page_dirty = true;
            }
        }
        crate::structural::delete_row_intervals_wb(&mut staged, sheet_idx, &intervals);
    }
    let r2_after = r2.saturating_sub(old_rows.len() as u32);
    if let Some(sh) = staged.sheets.get_mut(sheet_idx) {
        if !sh.row_levels.is_empty() {
            let prev_len = sh.row_levels.len();
            sh.row_levels.retain(|&r, _| r <= r1 || r > r2_after);
            if sh.row_levels.len() != prev_len {
                sh.layout_dirty = true;
            }
        }
        sh.edited = true;
        sh.layout_dirty = true;
    }
    staged.dirty = true;
    *wb = staged;
    Ok((old_rows.len(), intervals))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sheet_with(rows: &[(&str, f64)]) -> Sheet {
        let mut sh = Sheet::new("S");
        sh.set(0, 0, Cell { value: Value::Text("部门".into()), formula: None });
        sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
        for (i, (k, v)) in rows.iter().enumerate() {
            let r = i as u32 + 1;
            sh.set(r, 0, Cell { value: Value::Text((*k).into()), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(*v), formula: None });
        }
        sh
    }

    #[test]
    fn workbook_subtotals_keep_report_references_through_undo_and_redo() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0] = sheet_with(&[("甲", 100.0), ("乙", 200.0)]);
        wb.sheets.push(Sheet::new("Report"));
        wb.sheets[1].set(0, 0, Cell { value: Value::Number(200.0), formula: Some("=S!B3".into()) });
        wb.names.push(("SecondAmount".into(), None, "S!$B$3".into()));
        let before = crate::undo::snapshot_structure(&wb, 0, &Structural::InsertRows { at: 2, n: 1 });
        let report = subtotal_workbook(&mut wb, 0, (0, 0, 2, 1), 0, &[1], SubFn::Sum);
        assert_eq!(report.rows, 3);
        let after = before.capture_after(&wb);
        let mut undo = crate::undo::UndoStack::default();
        undo.push_structure("分类汇总", before, after, (0, 0, 0));
        for (step, row) in [4, 3, 4].into_iter().enumerate() {
            match step {
                1 => { undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap(); }
                2 => { undo.redo_workbook(&mut wb, |_, _, _, _| true).unwrap(); }
                _ => {}
            }
            crate::formula::recalc_all(&mut wb);
            assert_eq!(wb.sheets[1].get(0, 0).unwrap().formula.as_deref(), Some(format!("=S!B{row}").as_str()));
            assert_eq!(wb.sheets[1].value(0, 0), Value::Number(200.0));
            assert_eq!(wb.names[0].2, format!("S!$B${row}"));
            assert_eq!(wb.sheets[0].row_levels.contains_key(&1), step != 1);
        }
    }

    #[test]
    fn groups_and_inserts_summary_rows() {
        let mut sh = sheet_with(&[("甲", 10.0), ("甲", 5.0), ("乙", 7.0)]);
        let rep = subtotal(&mut sh, (0, 0, 3, 1), 0, &[1], SubFn::Sum);
        assert_eq!(rep.groups, 2, "两组");
        assert_eq!(rep.rows, 3, "两条小计 + 总计");
        // 行布局：表头 / 甲 / 甲 / 甲 汇总 / 乙 / 乙 汇总 / 总计
        assert_eq!(sh.value(3, 0).display(), "甲 汇总");
        assert_eq!(sh.value(5, 0).display(), "乙 汇总");
        assert_eq!(sh.value(6, 0).display(), "总计");
        let f = sh.get(3, 1).and_then(|c| c.formula.clone()).unwrap_or_default();
        assert_eq!(&*f, "=SUBTOTAL(9,B2:B3)");
        let f2 = sh.get(5, 1).and_then(|c| c.formula.clone()).unwrap_or_default();
        assert_eq!(&*f2, "=SUBTOTAL(9,B5:B5)", "乙的明细被推到第 5 行");
        // 总计引用连续区域；求值器跳过其中的小计。
        let ft = sh.get(6, 1).and_then(|c| c.formula.clone()).unwrap_or_default();
        assert_eq!(&*ft, "=SUBTOTAL(9,B2:B6)");
        // 明细行变成 1 级
        assert_eq!(sh.row_levels.get(&1), Some(&1));
    }

    #[test]
    fn thousands_of_groups_use_one_grand_total_range() {
        let mut wb = Workbook::new_blank();
        for row in 1..=30_000 {
            let s = &mut wb.sheets[0];
            s.set(row, 0, Cell { value: Value::Number(((row - 1) / 10) as f64), formula: None });
            s.set(row, 1, Cell { value: Value::Number(1.0), formula: None });
            s.set_style_loaded(row, 1, 1);
        }
        let started = std::time::Instant::now();
        let report = try_subtotal_workbook(&mut wb, 0, (0, 0, 30_000, 1), 0, &[1], SubFn::Sum).unwrap();
        eprintln!("30k details / 3k groups insertion: {:?}", started.elapsed());
        assert_eq!((report.groups, report.rows), (3000, 3001));
        assert_eq!(wb.sheets[0].get(33_001, 1).unwrap().formula.as_deref(), Some("=SUBTOTAL(9,B2:B33001)"));
        crate::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheets[0].value(33_001, 1), Value::Number(30_000.0));
    }

    #[test]
    fn grand_total_respects_filtered_rows_and_nested_subtotal_calls() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0] = sheet_with(&[("A", 4.0), ("B", 9.0), ("B", 3.0)]);
        let sheet = &mut wb.sheets[0];
        sheet.dv.push(crate::dv::DataValidation { ranges: vec![(0, 1, 1_048_575, 1)], ..Default::default() });
        sheet.set(3, 1, Cell { value: Value::Empty, formula: Some("=1+SUBTOTAL(9,B2:B2)".into()) });
        try_subtotal_workbook(&mut wb, 0, (0, 0, 3, 1), 0, &[1], SubFn::Sum).unwrap();
        // Filter out the moved B/9 row (originally row 2, now row 3) AFTER applying subtotals;
        // the grand total SUBTOTAL(9, ...) must exclude both the filtered row and nested SUBTOTAL().
        wb.sheets[0].hidden_rows.insert(3);
        crate::formula::recalc_all(&mut wb);
        assert!(wb.sheets[0].hidden_rows.contains(&3));
        assert_eq!(wb.sheets[0].dv[0].ranges, [(0, 1, 1_048_575, 1)]);
        assert_eq!(wb.sheets[0].value(6, 1), Value::Number(4.0));
    }

    #[test]
    fn table_calculated_column_formulas_match_ordered_insertions() {
        let mut batch = Workbook::new_blank();
        let sh = &mut batch.sheets[0];
        sh.tables.push(crate::table::Table { range: (0, 0, 5, 2), header_row: true, ..Default::default() });
        for row in 1..=5 {
            sh.set(row, 2, Cell {
                value: Value::Empty,
                formula: Some(format!("=SUM(B{}:B{})+$B$6", row + 1, row + 3).into()),
            });
            sh.set_style_loaded(row, 2, 4);
        }
        let mut serial = batch.clone();
        let positions = [2, 4, 6, 6];
        for at in [6, 4, 2, 9] {
            crate::structural::apply_structural_wb(&mut serial, 0, &Structural::InsertRows { at, n: 1 });
        }
        crate::structural::insert_subtotal_rows(&mut batch, 0, &positions);
        assert_eq!(batch.sheets[0].tables, serial.sheets[0].tables);
        for r in 0..12 {
            assert_eq!(batch.sheets[0].get(r, 2), serial.sheets[0].get(r, 2), "row {r}");
            assert_eq!(batch.sheets[0].style_of(r, 2), serial.sheets[0].style_of(r, 2));
        }
    }

    #[test]
    fn subtotal_inserts_keep_cross_sheet_ranges_and_biff8_journal_in_sync() {
        let mut wb = Workbook::new_blank();
        wb.biff8_source = Some([1; 32]);
        wb.sheets[0].name = "Data".into();
        wb.sheets.push(Sheet::new("Totals"));
        for (col, expr) in ["=ROWS(Data!A2:A65536)", "=SUM(Data!B2:B10)"].iter().enumerate() {
            wb.sheets[1].set(0, col as u32, Cell {
                formula: Some((*expr).into()), value: Value::Empty,
            });
        }
        let mut serial = wb.clone();
        for at in [6, 6, 4, 2] {
            crate::structural::apply_structural_wb(&mut serial, 0, &Structural::InsertRows { at, n: 1 });
        }
        crate::structural::insert_subtotal_rows(&mut wb, 0, &[2, 4, 6, 6]);
        assert_eq!(wb.biff8_row_ops, serial.biff8_row_ops);
        assert_eq!(wb.pivot_shifts, serial.pivot_shifts);
        for (col, expected) in ["=ROWS(Data!A2:A65536)", "=SUM(Data!B2:B14)"].iter().enumerate() {
            let cell = wb.sheets[1].get(0, col as u32).unwrap();
            assert_eq!(cell.formula.as_deref(), Some(*expected));
            assert_eq!(Some(cell), serial.sheets[1].get(0, col as u32));
        }
    }

    #[test]
    fn rejects_subtotals_that_would_displace_formatting_off_the_sheet() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0] = sheet_with(&[("A", 1.0), ("B", 2.0)]);
        wb.sheets[0].rows.set(1_048_574, 40.0);
        let version = wb.sheets[0].cell_revision();
        assert!(try_subtotal_workbook(&mut wb, 0, (0, 0, 2, 1), 0, &[1], SubFn::Sum).is_err());
        assert_eq!(wb.sheets[0].cell_revision(), version);
        wb.sheets[0].rows.clear_custom();
        wb.sheets[0].set_style_loaded(1_048_574, 3, 2);
        assert!(try_subtotal_workbook(&mut wb, 0, (0, 0, 2, 1), 0, &[1], SubFn::Sum).is_err());
        assert!(wb.pivot_shifts.is_empty());
    }

    #[test]
    fn average_and_count_codes() {
        assert_eq!(SubFn::Average.code(), 1);
        assert_eq!(SubFn::Count.code(), 2);
        assert_eq!(SubFn::Sum.code(), 9);
        let mut sh = sheet_with(&[("甲", 10.0), ("甲", 20.0)]);
        subtotal(&mut sh, (0, 0, 2, 1), 0, &[1], SubFn::Average);
        let f = sh.get(3, 1).and_then(|c| c.formula.clone()).unwrap_or_default();
        assert!(f.starts_with("=SUBTOTAL(1,"), "{f}");
    }

    #[test]
    fn unsorted_groups_are_split_like_excel() {
        let mut sh = sheet_with(&[("甲", 1.0), ("乙", 2.0), ("甲", 3.0)]);
        let rep = subtotal(&mut sh, (0, 0, 3, 1), 0, &[1], SubFn::Sum);
        assert_eq!(rep.groups, 3, "不相邻的同值算不同组（和 Excel 一致）");
    }

    #[test]
    fn empty_or_bad_region_does_nothing() {
        let mut sh = sheet_with(&[("甲", 1.0)]);
        let rep = subtotal(&mut sh, (0, 0, 0, 1), 0, &[1], SubFn::Sum);
        assert_eq!(rep.groups, 0, "只有表头不分组");
        let rep2 = subtotal(&mut sh, (0, 0, 1, 1), 9, &[1], SubFn::Sum);
        assert_eq!(rep2.groups, 0, "key_col 不在区域内要拒绝");
    }

    #[test]
    fn replace_subtotals_overflow_must_leave_workbook_unchanged() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "S".into();
        for (row, label) in [(0, "类型"), (1, "甲"), (2, "乙"), (3, "甲 汇总"), (4, "总计")] {
            wb.sheets[0].set(row, 0, Cell { value: Value::Text(label.into()), formula: None });
        }
        wb.sheets[0].set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
        for (row, value) in [(1, 10.0), (2, 20.0)] {
            wb.sheets[0].set(row, 1, Cell { value: Value::Number(value), formula: None });
        }
        for (row, formula) in [(3, "=SUBTOTAL(9,B2:B3)"), (4, "=SUBTOTAL(9,B2:B4)")] {
            wb.sheets[0].set(row, 1, Cell { value: Value::Empty, formula: Some(formula.into()) });
        }
        wb.sheets[0].row_levels.insert(1, 1);
        wb.sheets[0].row_levels.insert(2, 1);
        wb.sheets[0].rows.set(3, 36.0);
        let last = crate::sync::MAX_ROWS - 1;
        wb.sheets[0].set(last, 0, Cell { value: Value::Number(7.0), formula: None });
        let mut watcher = Sheet::new("Watcher");
        watcher.set(0, 0, Cell { value: Value::Empty, formula: Some("=S!A1048576".into()) });
        wb.sheets.push(watcher);
        wb.dirty = false;
        let epoch_before = wb.coord_epoch();
        let rev_before = wb.sheets[0].cell_revision();

        let result = try_subtotal_workbook_opts(
            &mut wb,
            0,
            (0, 0, 4, 1),
            0,
            &[1],
            SubFn::Sum,
            SubtotalOpts {
                replace_existing: true,
                page_break_between_groups: false,
                summary_below: true,
            },
        );
        assert!(result.is_err(), "Tail overflow must reject the replacement");
        assert_eq!(wb.coord_epoch(), epoch_before, "A rejected replacement must not delete old summary rows");
        assert_eq!(wb.sheets[0].cell_revision(), rev_before);
        assert_eq!(wb.sheets[0].formula_of(3, 1), Some("=SUBTOTAL(9,B2:B3)"));
        assert_eq!(wb.sheets[0].formula_of(4, 1), Some("=SUBTOTAL(9,B2:B4)"));
        assert_eq!(wb.sheets[0].value(last, 0), Value::Number(7.0));
        assert_eq!(wb.sheets[0].row_levels.get(&1), Some(&1));
        assert_eq!(wb.sheets[0].row_levels.get(&2), Some(&1));
        assert!((wb.sheets[0].rows.size(3) - 36.0).abs() < 1e-3);
        assert_eq!(wb.sheets[1].formula_of(0, 0), Some("=S!A1048576"));
        assert!(!wb.dirty);
    }

    #[test]
    fn replace_existing_false_overflow_leaves_workbook_unchanged() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0] = sheet_with(&[("甲", 10.0), ("乙", 20.0)]);
        wb.sheets[0].rows.set(1, 44.0);
        let last = crate::sync::MAX_ROWS - 1;
        wb.sheets[0].set(last, 0, Cell { value: Value::Number(9.0), formula: None });
        let mut watcher = Sheet::new("Watcher");
        watcher.set(0, 0, Cell { value: Value::Empty, formula: Some("=S!A1048576".into()) });
        wb.sheets.push(watcher);
        wb.dirty = false;
        let epoch_before = wb.coord_epoch();
        let rev_before = wb.sheets[0].cell_revision();

        let result = try_subtotal_workbook_opts(
            &mut wb,
            0,
            (0, 0, 2, 1),
            0,
            &[1],
            SubFn::Sum,
            SubtotalOpts {
                replace_existing: false,
                page_break_between_groups: true,
                summary_below: true,
            },
        );
        assert!(result.is_err());
        assert_eq!(wb.coord_epoch(), epoch_before);
        assert_eq!(wb.sheets[0].cell_revision(), rev_before);
        assert_eq!(wb.sheets[0].value(1, 1), Value::Number(10.0));
        assert_eq!(wb.sheets[0].value(2, 1), Value::Number(20.0));
        assert!(wb.sheets[0].get(3, 0).is_none());
        assert_eq!(wb.sheets[0].value(last, 0), Value::Number(9.0));
        assert!((wb.sheets[0].rows.size(1) - 44.0).abs() < 1e-3);
        assert!(wb.sheets[0].page.row_breaks.is_empty());
        assert!(wb.sheets[0].row_levels.is_empty());
        assert_eq!(wb.sheets[1].formula_of(0, 0), Some("=S!A1048576"));
        assert!(!wb.dirty);
    }

    #[test]
    fn replace_existing_true_succeeds_and_roundtrips_undo_redo() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "S".into();
        for (row, label) in [(0, "类型"), (1, "甲"), (2, "乙"), (3, "甲 汇总"), (4, "总计")] {
            wb.sheets[0].set(row, 0, Cell { value: Value::Text(label.into()), formula: None });
        }
        wb.sheets[0].set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
        wb.sheets[0].set(1, 1, Cell { value: Value::Number(10.0), formula: None });
        wb.sheets[0].set(2, 1, Cell { value: Value::Number(20.0), formula: None });
        wb.sheets[0].set(3, 1, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(9,B2:B3)".into()) });
        wb.sheets[0].set(4, 1, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(9,B2:B4)".into()) });
        wb.sheets[0].set(10, 0, Cell { value: Value::Number(77.0), formula: None });
        let mut watcher = Sheet::new("Watcher");
        watcher.set(0, 0, Cell { value: Value::Empty, formula: Some("=S!A11".into()) });
        wb.sheets.push(watcher);
        crate::formula::recalc_all(&mut wb);

        let before = crate::undo::snapshot_structure(&wb, 0, &Structural::InsertRows { at: 1, n: 1 });
        let report = try_subtotal_workbook_opts(
            &mut wb,
            0,
            (0, 0, 4, 1),
            0,
            &[1],
            SubFn::Sum,
            SubtotalOpts {
                replace_existing: true,
                page_break_between_groups: false,
                summary_below: true,
            },
        )
        .expect("replacement with room below should succeed");
        assert_eq!((report.groups, report.rows), (2, 3));
        let after = before.capture_after(&wb);
        let mut undo = crate::undo::UndoStack::default();
        undo.push_structure("分类汇总", before, after, (0, 0, 0));

        // After replace: row 0 header, row 1 甲(10), row 2 甲 汇总, row 3 乙(20), row 4 乙 汇总, row 5 总计.
        // Net +1 row shifted row 10 -> row 11 (A12).
        crate::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheets[0].value(2, 0).display(), "甲 汇总");
        assert_eq!(wb.sheets[0].formula_of(2, 1), Some("=SUBTOTAL(9,B2:B2)"));
        assert_eq!(wb.sheets[0].value(2, 1), Value::Number(10.0));
        assert_eq!(wb.sheets[0].value(4, 0).display(), "乙 汇总");
        assert_eq!(wb.sheets[0].formula_of(4, 1), Some("=SUBTOTAL(9,B4:B4)"));
        assert_eq!(wb.sheets[0].value(4, 1), Value::Number(20.0));
        assert_eq!(wb.sheets[0].value(5, 0).display(), "总计");
        assert_eq!(wb.sheets[0].formula_of(5, 1), Some("=SUBTOTAL(9,B2:B5)"));
        assert_eq!(wb.sheets[0].value(5, 1), Value::Number(30.0));
        assert_eq!(wb.sheets[0].value(11, 0), Value::Number(77.0));
        assert_eq!(wb.sheets[1].formula_of(0, 0), Some("=S!A12"));
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(77.0));

        // Undo restores original 2-summary-row layout and Watcher ref `=S!A11`.
        undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        crate::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheets[0].formula_of(3, 1), Some("=SUBTOTAL(9,B2:B3)"));
        assert_eq!(wb.sheets[0].formula_of(4, 1), Some("=SUBTOTAL(9,B2:B4)"));
        assert_eq!(wb.sheets[0].value(10, 0), Value::Number(77.0));
        assert_eq!(wb.sheets[1].formula_of(0, 0), Some("=S!A11"));
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(77.0));

        // Redo re-applies the replaced 2-group layout and `=S!A12`.
        undo.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
        crate::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheets[0].formula_of(2, 1), Some("=SUBTOTAL(9,B2:B2)"));
        assert_eq!(wb.sheets[0].formula_of(4, 1), Some("=SUBTOTAL(9,B4:B4)"));
        assert_eq!(wb.sheets[0].formula_of(5, 1), Some("=SUBTOTAL(9,B2:B5)"));
        assert_eq!(wb.sheets[0].value(5, 1), Value::Number(30.0));
        assert_eq!(wb.sheets[0].value(11, 0), Value::Number(77.0));
        assert_eq!(wb.sheets[1].formula_of(0, 0), Some("=S!A12"));
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(77.0));
    }

    #[test]
    fn replace_existing_true_only_subtotal_rows_leaves_workbook_unchanged() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "S".into();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("类型".into()), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::Text("甲 汇总".into()), formula: None });
        wb.sheets[0].set(1, 1, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(9,B2:B2)".into()) });
        wb.sheets[0].set(2, 0, Cell { value: Value::Text("总计".into()), formula: None });
        wb.sheets[0].set(2, 1, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(9,B2:B3)".into()) });
        wb.sheets[0].set(5, 0, Cell { value: Value::Number(77.0), formula: None });
        wb.sheets[0].rows.set(1, 42.0);
        let mut watcher = Sheet::new("Watcher");
        watcher.set(0, 0, Cell { value: Value::Empty, formula: Some("=S!A6".into()) });
        wb.sheets.push(watcher);
        wb.dirty = false;
        let epoch_before = wb.coord_epoch();
        let rev_before = wb.sheets[0].cell_revision();

        let rep = try_subtotal_workbook_opts(
            &mut wb,
            0,
            (0, 0, 2, 1),
            0,
            &[1],
            SubFn::Sum,
            SubtotalOpts {
                replace_existing: true,
                page_break_between_groups: false,
                summary_below: true,
            },
        )
        .expect("no-detail region returns empty SubtotalReport");
        assert_eq!((rep.groups, rep.rows), (0, 0));
        assert_eq!(wb.coord_epoch(), epoch_before);
        assert_eq!(wb.sheets[0].cell_revision(), rev_before);
        assert!(!wb.dirty);
        assert_eq!(wb.sheets[0].formula_of(1, 1), Some("=SUBTOTAL(9,B2:B2)"));
        assert_eq!(wb.sheets[0].formula_of(2, 1), Some("=SUBTOTAL(9,B2:B3)"));
        assert_eq!(wb.sheets[0].value(5, 0), Value::Number(77.0));
        assert!((wb.sheets[0].rows.size(1) - 42.0).abs() < 1e-3);
        assert_eq!(wb.sheets[1].formula_of(0, 0), Some("=S!A6"));
    }

    #[test]
    fn subtotal_rejects_active_autofilter_and_hidden_rows_without_mutating() {
        use crate::room_tx::{SubtotalIntent, SubtotalPatch};
        use crate::sort_filter::Filter;
        use crate::tx::{TxError, TxIntent, WorkbookTx};

        // 1) Active AutoFilter intersecting target range -> rejected cleanly across all paths.
        let mut wb = Workbook::new_blank();
        wb.sheets[0] = sheet_with(&[("A", 10.0), ("A", 20.0), ("B", 30.0)]);
        let mut f = Filter::new(0, 0, 3, 1);
        f.allows.insert(0, ["A".to_string()].into_iter().collect());
        wb.sheets[0].filter = Some(f);
        let snap = wb.sheets[0].clone();

        let err = try_subtotal_workbook(&mut wb, 0, (0, 0, 3, 1), 0, &[1], SubFn::Sum).unwrap_err();
        assert_eq!(err, FILTER_CONFLICT);
        assert_eq!(wb.sheets[0].value(2, 1), snap.value(2, 1));
        assert_eq!(wb.sheets[0].row_levels, snap.row_levels);

        let intent = SubtotalIntent::Apply {
            sheet: 0,
            region: (0, 0, 3, 1),
            key_col: 0,
            value_cols: vec![1],
            func: SubFn::Sum,
            opts: SubtotalOpts::default(),
        };
        assert_eq!(SubtotalPatch::prepare(&wb, &intent).unwrap_err(), FILTER_CONFLICT);
        assert_eq!(
            WorkbookTx::execute_with_label(&mut wb, TxIntent::from_subtotal(intent.clone()), None, (0, 0, 0))
                .unwrap_err(),
            TxError::WriteBlocked
        );

        // 2) In-place `hidden_rows` (Advanced Filter / outline) without `Filter` struct -> rejected cleanly!
        wb.sheets[0].filter = None;
        wb.sheets[0].hidden_rows.insert(2);
        let err2 = try_subtotal_workbook(&mut wb, 0, (0, 0, 3, 1), 0, &[1], SubFn::Sum).unwrap_err();
        assert_eq!(err2, FILTER_CONFLICT);
        assert_eq!(SubtotalPatch::prepare(&wb, &intent).unwrap_err(), FILTER_CONFLICT);
        assert_eq!(wb.sheets[0].value(2, 1), Value::Number(20.0));

        // 3) Hidden rows OUTSIDE target range (e.g. row 10) + inactive AutoFilter arrows -> ALLOWED!
        wb.sheets[0].hidden_rows.clear();
        wb.sheets[0].hidden_rows.insert(10);
        wb.sheets[0].filter = Some(Filter::new(0, 0, 3, 1)); // arrows only, !has_any_active()
        let rep = try_subtotal_workbook(&mut wb, 0, (0, 0, 3, 1), 0, &[1], SubFn::Sum)
            .expect("inactive filter and non-overlapping hidden_rows must allow subtotal");
        assert_eq!(rep.groups, 2);
        assert_eq!(rep.rows, 3);
    }

    #[test]
    fn subtotal_rejects_sheet_wide_pivot_and_cse_array_splits_outside_region() {
        use crate::model::CellRef;
        use crate::pivot_parse::external::ExternalPivot;
        use crate::room_tx::SubtotalIntent;
        use crate::tx::{TxError, TxIntent, WorkbookTx};

        // Region is A1:B4 (rows 0..=3, cols 0..=1); groups are A(rows 1..=2) and B(row 3),
        // so subtotal inserts at rows 3 and 4.
        let mut wb = Workbook::new_blank();
        wb.sheets[0] = sheet_with(&[("甲", 10.0), ("甲", 20.0), ("乙", 30.0)]);
        let sid = wb.sheets[0].identity;

        // 1) External pivot in cols F:G spanning rows 2..=5 (outside region A:B, but split by insert at row 3!)
        wb.external_pivots.push(ExternalPivot::stub_for_test(
            sid,
            "SidePivot".into(),
            "xl/pivotTables/pivotTable1.xml".into(),
            (2, 5, 5, 6),
        ));
        let intent = SubtotalIntent::Apply {
            sheet: 0,
            region: (0, 0, 3, 1),
            key_col: 0,
            value_cols: vec![1],
            func: SubFn::Sum,
            opts: SubtotalOpts::default(),
        };
        assert_eq!(
            try_subtotal_workbook(&mut wb, 0, (0, 0, 3, 1), 0, &[1], SubFn::Sum).unwrap_err(),
            PIVOT_CONFLICT
        );
        assert_eq!(
            WorkbookTx::preflight(&wb, &TxIntent::from_subtotal(intent.clone())),
            Err(TxError::Conflict(crate::structural::CellShiftConflict::Pivot))
        );
        wb.external_pivots.clear();

        // 2) CSE array in col H spanning rows 2..=4 (outside region A:B, split by insert at row 3!)
        wb.sheets[0]
            .arrays
            .push((CellRef::new(2, 7), (2, 7, 4, 7)));
        assert_eq!(
            try_subtotal_workbook(&mut wb, 0, (0, 0, 3, 1), 0, &[1], SubFn::Sum).unwrap_err(),
            ARRAY_CONFLICT
        );
        assert_eq!(
            WorkbookTx::preflight(&wb, &TxIntent::from_subtotal(intent.clone())),
            Err(TxError::Conflict(crate::structural::CellShiftConflict::ArrayOrSpill))
        );
        // CSE array strictly below all insertions (rows 5..=6) is shifted cleanly and allowed.
        wb.sheets[0].arrays.clear();
        wb.sheets[0]
            .arrays
            .push((CellRef::new(5, 7), (5, 7, 6, 7)));
        assert!(WorkbookTx::preflight(&wb, &TxIntent::from_subtotal(intent)).is_ok());
    }

    #[test]
    fn subtotal_delete_rows_checks_whole_row_locks_and_outside_pivots_arrays() {
        use crate::model::CellRef;
        use crate::protection::{ProtectedRange, SheetProtection};
        use crate::room_tx::SubtotalIntent;
        use crate::tx::{TxError, TxIntent, WorkbookTx};

        // Build a sheet that already has a subtotal summary row at row 3 (rows 0..=4).
        let mut wb = Workbook::new_blank();
        wb.sheets[0] = sheet_with(&[("甲", 10.0), ("甲", 20.0), ("乙", 30.0)]);
        let rep = try_subtotal_workbook(&mut wb, 0, (0, 0, 3, 1), 0, &[1], SubFn::Sum).unwrap();
        assert_eq!(rep.rows, 3); // summary rows at rows 3, 5, 6

        // 1) Offline preflight must run validate_delete_row_intervals_on_workbook when deleting old summary rows:
        //    a CSE array spanning rows 2..=4 in col H would be partially sliced when row 3 is deleted!
        wb.sheets[0]
            .arrays
            .push((CellRef::new(2, 7), (2, 7, 4, 7)));
        let remove = SubtotalIntent::Remove {
            sheet: 0,
            region: (0, 0, 6, 1),
        };
        assert_eq!(
            WorkbookTx::preflight(&wb, &TxIntent::from_subtotal(remove.clone())),
            Err(TxError::Conflict(crate::structural::CellShiftConflict::ArrayOrSpill))
        );
        let replace = SubtotalIntent::Apply {
            sheet: 0,
            region: (0, 0, 6, 1),
            key_col: 0,
            value_cols: vec![1],
            func: SubFn::Sum,
            opts: SubtotalOpts {
                replace_existing: true,
                ..SubtotalOpts::default()
            },
        };
        assert_eq!(
            WorkbookTx::preflight(&wb, &TxIntent::from_subtotal(replace.clone())),
            Err(TxError::Conflict(crate::structural::CellShiftConflict::ArrayOrSpill))
        );
        wb.sheets[0].arrays.clear();

        // 2) Protected sheet with InsertRows + DeleteRows enabled, and ProtectedRange unlocking ONLY A1:B7:
        //    deleting whole rows 3, 5, 6 must STILL be rejected because columns C:XFD on those rows are locked!
        let mut prot = SheetProtection::default();
        prot.sheet = true;
        prot.perms.insert_rows = true;
        prot.perms.delete_rows = true;
        wb.sheets[0].protection = Some(prot);
        wb.sheets[0]
            .protected_ranges
            .push(ProtectedRange::new("RegionOnly", vec![(0, 0, 6, 1)], ""));
        assert_eq!(
            WorkbookTx::preflight(&wb, &TxIntent::from_subtotal(remove.clone())),
            Err(TxError::WriteBlocked)
        );
        assert_eq!(
            WorkbookTx::preflight(&wb, &TxIntent::from_subtotal(replace.clone())),
            Err(TxError::WriteBlocked)
        );

        // Unlocking the entire deleted rows (0..=6, 0..=MAX_COLS-1) via ProtectedRange allows removal/replace.
        wb.sheets[0].protected_ranges.push(ProtectedRange::new(
            "WholeRows",
            vec![(3, 0, 6, crate::sync::MAX_COLS - 1)],
            "",
        ));
        assert!(WorkbookTx::preflight(&wb, &TxIntent::from_subtotal(remove)).is_ok());
        assert!(WorkbookTx::preflight(&wb, &TxIntent::from_subtotal(replace)).is_ok());
    }

    #[test]
    fn subtotal_caption_uses_grid_text_locally_and_in_peer_replay() {
        use crate::{
            Cell, Value, Workbook,
            formula::recalc_all_force,
            model::DateSystem,
            room_tx::{SubtotalIntent, SubtotalPatch},
            style::CellStyle,
            tx::{TxIntent, WorkbookTx},
            undo::UndoStack,
            xlsx,
        };
        for (ds, raw, fmt, shown) in [
            (DateSystem::D1900, 45292., "yyyy-mm-dd", "2024-01-01"),
            (DateSystem::D1904, 43830., "yyyy-mm-dd", "2024-01-01"),
            (DateSystem::D1900, 0.58, "0%", "58%"),
            (DateSystem::D1900, 7., "00000", "00007"),
            (DateSystem::D1900, 7., "General", "7"),
        ] {
            let mut w = Workbook::new_blank();
            w.date_system = ds;
            let sid = w.styles.intern(CellStyle {
                format: fmt.into(),
                ..Default::default()
            });
            let s = w.sheet_mut(0);
            let cell = |value| Cell {
                value,
                formula: None,
            };
            s.set(0, 0, cell(Value::text("Group")));
            s.set(0, 1, cell(Value::text("Amount")));
            for r in 1..=2 {
                s.set(r, 0, cell(Value::Number(raw)));
                s.set_style(r, 0, sid);
                s.set(r, 1, cell(Value::Number(7. * f64::from(r))));
            }
            assert_eq!(w.display_cell(0, 1, 0), shown);
            let intent = SubtotalIntent::Apply {
                sheet: 0,
                region: (0, 0, 2, 1),
                key_col: 0,
                value_cols: vec![1],
                func: SubFn::Sum,
                opts: Default::default(),
            };
            let mut peer = w.clone();
            let patch = SubtotalPatch::prepare(&w, &intent).unwrap();
            assert!(patch.apply(&mut peer, true));
            let mut undo = UndoStack::new();
            undo.push_tx(
                WorkbookTx::execute(&mut w, TxIntent::from_subtotal(intent), (0, 0, 0)).unwrap(),
            );
            let check = |b: &Workbook| {
                assert_eq!(b.display_cell(0, 1, 0), shown);
                assert_eq!(b.sheet(0).value(3, 0), Value::text(format!("{shown} 汇总")));
                assert_eq!(b.sheet(0).value(3, 1), Value::Number(21.));
            };
            let dir = tempfile::tempdir().unwrap();
            for (i, b) in [&mut w, &mut peer].into_iter().enumerate() {
                recalc_all_force(b);
                check(b);
                let path = dir.path().join(format!("{i}.xlsx"));
                xlsx::save_atomic(&path, b).unwrap();
                check(&xlsx::load(&path).unwrap());
            }
            undo.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
            assert!(patch.apply(&mut peer, false));
            for b in [&w, &peer] {
                assert_eq!(b.sheet(0).value(3, 0), Value::Empty);
                assert_eq!(b.sheet(0).value(1, 0), Value::Number(raw));
                assert_eq!(b.display_cell(0, 1, 0), shown);
            }
        }
    }
}
