//! Internal whole-column paste. Coordinates remain relative to the full sheet,
//! including empty source rows below its used range.
use super::SheetApp;
use sheetcore::sync::{MAX_COLS as COLS, MAX_ROWS as ROWS};
use sheetcore::{
    Sheet, Workbook,
    style::StyleTable,
    transfer::CellTransferPlan,
    undo::CellDelta,
};
use std::collections::HashSet;

fn intersects_array_or_merge(sheet: &Sheet, first: u32, last: u32) -> bool {
    sheet
        .merges
        .iter()
        .any(|&(_, c, _, d)| c <= last && first <= d)
        || intersects_array(sheet, first, last)
}

fn intersects_contained_merge(sheet: &Sheet, first: u32, last: u32) -> bool {
    sheet
        .merges
        .iter()
        .any(|&(_, c, _, d)| c >= first && d <= last)
}

pub(super) fn intersects_array(sheet: &Sheet, first: u32, last: u32) -> bool {
    sheet
        .arrays
        .iter()
        .any(|(_, (_, c, _, d))| *c <= last && first <= *d)
        || sheet
            .spilled
            .iter()
            .any(|k| (first..=last).contains(&k.col))
        || sheet.spill_shapes.iter().any(|(k, (_, width))| {
            k.col <= last && first <= k.col.saturating_add(width.saturating_sub(1))
        })
}

/// Count locked cells in an arbitrary rectangle `rect = (r1, c1, r2, c2)` in O(explicit styles)
/// rather than O(R * C). Explicit cell styles override row styles, which override column styles,
/// which fall back to style 0.
#[cfg(test)]
pub(crate) fn locked_count_in_rect(
    wb: &Workbook,
    sheet: &Sheet,
    rect: (u32, u32, u32, u32),
) -> u64 {
    locked_count_with_ranges(wb, sheet, rect, |pr| !pr.has_password())
}

/// Count only locked cells outside the union of edit ranges authorized for this caller.
#[cfg(test)]
pub(super) fn locked_count_with_ranges(
    wb: &Workbook,
    sheet: &Sheet,
    rect: (u32, u32, u32, u32),
    allowed: impl Fn(&sheetcore::protection::ProtectedRange) -> bool,
) -> u64 {
    if sheet.protected_ranges.is_empty() {
        return style_locked_count(wb, sheet, rect);
    }
    let mut remainder = vec![(rect.0.min(rect.2), rect.1.min(rect.3), rect.0.max(rect.2), rect.1.max(rect.3))];
    for pr in sheet.protected_ranges.iter().filter(|p|allowed(p)) {
        for &cut in &pr.sqref {
            remainder = sheetcore::cf::subtract_rect(&remainder, cut);
            if remainder.is_empty() { return 0; }
        }
    }
    remainder.into_iter().map(|rect|style_locked_count(wb,sheet,rect)).sum()
}

/// Batch fast early-exit check across multiple selection rects: precomputes allowed edit ranges
/// and `row_styles` once across the selection bounding box instead of per rectangle.
pub(super) fn rects_have_any_locked_with_ranges(
    wb: &Workbook,
    sheet: &Sheet,
    rects: &[(u32, u32, u32, u32)],
    allowed: impl Fn(&sheetcore::protection::ProtectedRange) -> bool,
) -> bool {
    if rects.is_empty() {
        return false;
    }
    if rects.len() == 1 {
        return rect_has_any_locked_with_ranges(wb, sheet, rects[0], allowed);
    }
    let is_locked = |id: u16| wb.styles.get(id).locked;
    let mut min_r = u32::MAX;
    let mut min_c = u32::MAX;
    let mut max_r = 0u32;
    let mut max_c = 0u32;
    let mut has_large = false;
    for &(a, b, c, d) in rects {
        let r1 = a.min(c).min(ROWS - 1);
        let c1 = b.min(d).min(COLS - 1);
        let r2 = a.max(c).min(ROWS - 1);
        let c2 = b.max(d).min(COLS - 1);
        min_r = min_r.min(r1);
        min_c = min_c.min(c1);
        max_r = max_r.max(r2);
        max_c = max_c.max(c2);
        if u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1) > 256 {
            has_large = true;
        }
    }
    let allowed_cuts: Vec<(u32, u32, u32, u32)> = if sheet.protected_ranges.is_empty() {
        Vec::new()
    } else {
        sheet
            .protected_ranges
            .iter()
            .filter(|pr| allowed(pr))
            .flat_map(|pr| pr.sqref.iter().copied())
            .filter(|&(a, b, c, d)| a <= max_r && c >= min_r && b <= max_c && d >= min_c)
            .collect()
    };
    let all_sorted_rows: Vec<(u32, bool)> = if has_large && !sheet.row_styles.is_empty() {
        let mut rows: Vec<(u32, bool)> = sheet
            .row_styles
            .iter()
            .filter(|&(&r, _)| r >= min_r && r <= max_r)
            .map(|(&r, &id)| (r, is_locked(id)))
            .collect();
        rows.sort_unstable_by_key(|&(r, _)| r);
        rows
    } else {
        Vec::new()
    };
    let default_locked = is_locked(0);
    let cell_in_cuts = |r: u32, c: u32| -> bool {
        allowed_cuts
            .iter()
            .any(|&(a, b, cc, d)| r >= a && r <= cc && c >= b && c <= d)
    };
    for &(a, b, c, d) in rects {
        let r1 = a.min(c).min(ROWS - 1);
        let c1 = b.min(d).min(COLS - 1);
        let r2 = a.max(c).min(ROWS - 1);
        let c2 = b.max(d).min(COLS - 1);
        let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
        if area <= 256 {
            let check_cuts = !allowed_cuts.is_empty()
                && allowed_cuts
                    .iter()
                    .any(|&(ca, cb, cc, cd)| ca <= r2 && cc >= r1 && cb <= c2 && cd >= c1);
            for r in r1..=r2 {
                for col in c1..=c2 {
                    if (!check_cuts || !cell_in_cuts(r, col)) && is_locked(sheet.style_of(r, col)) {
                        return true;
                    }
                }
            }
            continue;
        }
        let sub_rects: Vec<(u32, u32, u32, u32)> = if allowed_cuts.is_empty() {
            vec![(r1, c1, r2, c2)]
        } else {
            let mut rem = vec![(r1, c1, r2, c2)];
            for &cut in &allowed_cuts {
                if cut.0 <= r2 && cut.2 >= r1 && cut.1 <= c2 && cut.3 >= c1 {
                    rem = sheetcore::cf::subtract_rect(&rem, cut);
                    if rem.is_empty() {
                        break;
                    }
                }
            }
            rem
        };
        for sr in sub_rects {
            if style_has_any_locked_with_rows(wb, sheet, sr, &all_sorted_rows, default_locked) {
                return true;
            }
        }
    }
    false
}

/// Fast early-exit check: returns true if ANY cell in `rect` outside authorized edit ranges is locked.
pub(crate) fn rect_has_any_locked_with_ranges(
    wb: &Workbook,
    sheet: &Sheet,
    rect: (u32, u32, u32, u32),
    allowed: impl Fn(&sheetcore::protection::ProtectedRange) -> bool,
) -> bool {
    if sheet.protected_ranges.is_empty() {
        return style_has_any_locked(wb, sheet, rect);
    }
    let mut remainder = vec![(
        rect.0.min(rect.2),
        rect.1.min(rect.3),
        rect.0.max(rect.2),
        rect.1.max(rect.3),
    )];
    for pr in sheet.protected_ranges.iter().filter(|p| allowed(p)) {
        for &cut in &pr.sqref {
            remainder = sheetcore::cf::subtract_rect(&remainder, cut);
            if remainder.is_empty() {
                return false;
            }
        }
    }
    remainder
        .into_iter()
        .any(|r| style_has_any_locked(wb, sheet, r))
}

/// Fast early-exit check: returns true if ANY cell in `rect` is unlocked (either by style or by an
/// authorized edit range).
pub(crate) fn rect_has_any_unlocked_with_ranges(
    wb: &Workbook,
    sheet: &Sheet,
    rect: (u32, u32, u32, u32),
    allowed: impl Fn(&sheetcore::protection::ProtectedRange) -> bool,
) -> bool {
    let norm = (
        rect.0.min(rect.2).min(ROWS - 1),
        rect.1.min(rect.3).min(COLS - 1),
        rect.0.max(rect.2).min(ROWS - 1),
        rect.1.max(rect.3).min(COLS - 1),
    );
    if sheet.protected_ranges.is_empty() {
        return style_has_any_unlocked(wb, sheet, norm);
    }
    let full_area = u64::from(norm.2 - norm.0 + 1) * u64::from(norm.3 - norm.1 + 1);
    let mut remainder = vec![norm];
    for pr in sheet.protected_ranges.iter().filter(|p| allowed(p)) {
        for &cut in &pr.sqref {
            remainder = sheetcore::cf::subtract_rect(&remainder, cut);
            if remainder.is_empty() {
                return true;
            }
        }
    }
    let rem_area: u64 = remainder
        .iter()
        .map(|&(a, b, c, d)| u64::from(c - a + 1) * u64::from(d - b + 1))
        .sum();
    if rem_area < full_area {
        return true;
    }
    remainder
        .into_iter()
        .any(|r| style_has_any_unlocked(wb, sheet, r))
}

fn baseline_locked_and_rows(
    wb: &Workbook,
    sheet: &Sheet,
    r1: u32,
    c1: u32,
    r2: u32,
    c2: u32,
) -> (i64, Vec<(u32, bool)>) {
    let total_rows = u64::from(r2 - r1 + 1);
    let total_cols = u64::from(c2 - c1 + 1);
    let is_locked = |id: u16| wb.styles.get(id).locked;
    let mut row_styled = 0i64;
    let mut row_locked = 0i64;
    let mut sorted_rows = Vec::new();
    if !sheet.row_styles.is_empty() {
        for (&r, &id) in &sheet.row_styles {
            if r >= r1 && r <= r2 {
                let locked = is_locked(id);
                row_styled += 1;
                if locked {
                    row_locked += 1;
                }
                sorted_rows.push((r, locked));
            }
        }
        sorted_rows.sort_unstable_by_key(|&(r, _)| r);
    }
    let unhandled_rows = total_rows as i64 - row_styled;
    let mut col_styled = 0i64;
    let mut col_locked = 0i64;
    for (&c, &id) in &sheet.col_styles {
        if c >= c1 && c <= c2 {
            col_styled += 1;
            if is_locked(id) {
                col_locked += 1;
            }
        }
    }
    let unhandled_cols = total_cols as i64 - col_styled;
    let effective_locked_cols = col_locked + if is_locked(0) { unhandled_cols } else { 0 };
    let baseline = row_locked * (total_cols as i64) + unhandled_rows * effective_locked_cols;
    (baseline, sorted_rows)
}

#[inline]
fn run_base_locked(
    sorted_rows: &[(u32, bool)],
    run_r1: u32,
    run_r2: u32,
    col_locked: bool,
) -> i64 {
    let len = i64::from(run_r2 - run_r1 + 1);
    if sorted_rows.is_empty() {
        return if col_locked { len } else { 0 };
    }
    let lo = sorted_rows.partition_point(|&(r, _)| r < run_r1);
    let hi = sorted_rows.partition_point(|&(r, _)| r <= run_r2);
    let hits = (hi - lo) as i64;
    let row_locked = sorted_rows[lo..hi].iter().filter(|&&(_, l)| l).count() as i64;
    row_locked + if col_locked { len - hits } else { 0 }
}

#[cfg(test)]
fn style_locked_count(wb: &Workbook, sheet: &Sheet, rect: (u32, u32, u32, u32)) -> u64 {
    let (r1, c1) = (rect.0.min(rect.2).min(ROWS - 1), rect.1.min(rect.3).min(COLS - 1));
    let (r2, c2) = (rect.0.max(rect.2).min(ROWS - 1), rect.1.max(rect.3).min(COLS - 1));
    let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
    let is_locked = |id: u16| wb.styles.get(id).locked;
    if area <= 256 {
        let mut count = 0u64;
        for r in r1..=r2 {
            for c in c1..=c2 {
                if is_locked(sheet.style_of(r, c)) {
                    count += 1;
                }
            }
        }
        return count;
    }
    let (mut locked, sorted_rows) = baseline_locked_and_rows(wb, sheet, r1, c1, r2, c2);
    let default_locked = is_locked(0);
    sheet.styles.visit_rect_style_runs((r1, c1, r2, c2), |col, run_r1, run_r2, explicit| {
        let len = i64::from(run_r2 - run_r1 + 1);
        let exp_locked = is_locked(explicit);
        let col_locked = sheet
            .col_styles
            .get(&col)
            .map_or(default_locked, |&id| is_locked(id));
        let base_locked = run_base_locked(&sorted_rows, run_r1, run_r2, col_locked);
        let exp_count = if exp_locked { len } else { 0 };
        locked += exp_count - base_locked;
        std::ops::ControlFlow::Continue(())
    });
    locked.max(0) as u64
}

fn style_has_any_locked_with_rows(
    wb: &Workbook,
    sheet: &Sheet,
    rect: (u32, u32, u32, u32),
    all_sorted_rows: &[(u32, bool)],
    default_locked: bool,
) -> bool {
    let (r1, c1) = (rect.0.min(rect.2).min(ROWS - 1), rect.1.min(rect.3).min(COLS - 1));
    let (r2, c2) = (rect.0.max(rect.2).min(ROWS - 1), rect.1.max(rect.3).min(COLS - 1));
    let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
    let is_locked = |id: u16| wb.styles.get(id).locked;
    if area <= 256 {
        for r in r1..=r2 {
            for c in c1..=c2 {
                if is_locked(sheet.style_of(r, c)) {
                    return true;
                }
            }
        }
        return false;
    }
    if is_locked(sheet.style_of(r1, c1)) || is_locked(sheet.style_of(r2, c2)) {
        return true;
    }
    let lo = all_sorted_rows.partition_point(|&(r, _)| r < r1);
    let hi = all_sorted_rows.partition_point(|&(r, _)| r <= r2);
    let sorted_rows = &all_sorted_rows[lo..hi];
    let total_rows = u64::from(r2 - r1 + 1) as i64;
    let total_cols = u64::from(c2 - c1 + 1) as i64;
    let row_styled = sorted_rows.len() as i64;
    let row_locked = sorted_rows.iter().filter(|&&(_, l)| l).count() as i64;
    let unhandled_rows = total_rows - row_styled;
    let mut col_styled = 0i64;
    let mut col_locked = 0i64;
    for (&c, &id) in &sheet.col_styles {
        if c >= c1 && c <= c2 {
            col_styled += 1;
            if is_locked(id) {
                col_locked += 1;
            }
        }
    }
    let unhandled_cols = total_cols - col_styled;
    let effective_locked_cols = col_locked + if default_locked { unhandled_cols } else { 0 };
    let mut remaining_locked = row_locked * total_cols + unhandled_rows * effective_locked_cols;
    if remaining_locked > sheet.styles.len() as i64 {
        return true;
    }
    let mut found_locked = false;
    sheet.styles.visit_rect_style_runs((r1, c1, r2, c2), |col, run_r1, run_r2, explicit| {
        if is_locked(explicit) {
            found_locked = true;
            return std::ops::ControlFlow::Break(());
        }
        let col_locked = sheet
            .col_styles
            .get(&col)
            .map_or(default_locked, |&id| is_locked(id));
        remaining_locked -= run_base_locked(sorted_rows, run_r1, run_r2, col_locked);
        std::ops::ControlFlow::Continue(())
    });
    found_locked || remaining_locked > 0
}

fn style_has_any_locked(wb: &Workbook, sheet: &Sheet, rect: (u32, u32, u32, u32)) -> bool {
    let (r1, c1) = (rect.0.min(rect.2).min(ROWS - 1), rect.1.min(rect.3).min(COLS - 1));
    let (r2, c2) = (rect.0.max(rect.2).min(ROWS - 1), rect.1.max(rect.3).min(COLS - 1));
    let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
    let is_locked = |id: u16| wb.styles.get(id).locked;
    if area <= 256 {
        for r in r1..=r2 {
            for c in c1..=c2 {
                if is_locked(sheet.style_of(r, c)) {
                    return true;
                }
            }
        }
        return false;
    }
    // O(1) probes: on protected sheets with whole-column/large selections, top-left or
    // bottom-right is almost always locked and exits in nanoseconds.
    if is_locked(sheet.style_of(r1, c1)) || is_locked(sheet.style_of(r2, c2)) {
        return true;
    }
    let (mut remaining_locked, sorted_rows) = baseline_locked_and_rows(wb, sheet, r1, c1, r2, c2);
    if remaining_locked > sheet.styles.len() as i64 {
        return true;
    }
    let default_locked = is_locked(0);
    let mut found_locked = false;
    sheet.styles.visit_rect_style_runs((r1, c1, r2, c2), |col, run_r1, run_r2, explicit| {
        if is_locked(explicit) {
            found_locked = true;
            return std::ops::ControlFlow::Break(());
        }
        let col_locked = sheet
            .col_styles
            .get(&col)
            .map_or(default_locked, |&id| is_locked(id));
        remaining_locked -= run_base_locked(&sorted_rows, run_r1, run_r2, col_locked);
        std::ops::ControlFlow::Continue(())
    });
    found_locked || remaining_locked > 0
}

fn style_has_any_unlocked(wb: &Workbook, sheet: &Sheet, rect: (u32, u32, u32, u32)) -> bool {
    let (r1, c1) = (rect.0.min(rect.2).min(ROWS - 1), rect.1.min(rect.3).min(COLS - 1));
    let (r2, c2) = (rect.0.max(rect.2).min(ROWS - 1), rect.1.max(rect.3).min(COLS - 1));
    let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
    let is_locked = |id: u16| wb.styles.get(id).locked;
    if area <= 256 {
        for r in r1..=r2 {
            for c in c1..=c2 {
                if !is_locked(sheet.style_of(r, c)) {
                    return true;
                }
            }
        }
        return false;
    }
    if !is_locked(sheet.style_of(r1, c1)) || !is_locked(sheet.style_of(r2, c2)) {
        return true;
    }
    let (baseline_locked, sorted_rows) = baseline_locked_and_rows(wb, sheet, r1, c1, r2, c2);
    let mut remaining_unlocked = area as i64 - baseline_locked;
    if remaining_unlocked > sheet.styles.len() as i64 {
        return true;
    }
    let default_locked = is_locked(0);
    let mut found_unlocked = false;
    sheet.styles.visit_rect_style_runs((r1, c1, r2, c2), |col, run_r1, run_r2, explicit| {
        if !is_locked(explicit) {
            found_unlocked = true;
            return std::ops::ControlFlow::Break(());
        }
        let len = i64::from(run_r2 - run_r1 + 1);
        let col_locked = sheet
            .col_styles
            .get(&col)
            .map_or(default_locked, |&id| is_locked(id));
        let base_locked = run_base_locked(&sorted_rows, run_r1, run_r2, col_locked);
        remaining_unlocked -= len - base_locked;
        std::ops::ControlFlow::Continue(())
    });
    found_unlocked || remaining_unlocked > 0
}

/// Sparse rectangle check: returns true if ANY cell in `rect` is locked on a protected sheet.
pub(crate) fn rect_has_any_locked(
    wb: &Workbook,
    sheet: &Sheet,
    rect: (u32, u32, u32, u32),
) -> bool {
    if sheet.protection.is_none() {
        return false;
    }
    rect_has_any_locked_with_ranges(wb, sheet, rect, |pr| !pr.has_password())
}

/// Sparse rectangle check: returns true if EVERY cell in `rect` is locked on a protected sheet.
#[allow(dead_code)]
pub(crate) fn rect_all_locked(
    wb: &Workbook,
    sheet: &Sheet,
    rect: (u32, u32, u32, u32),
) -> bool {
    if sheet.protection.is_none() {
        return false;
    }
    !rect_has_any_unlocked_with_ranges(wb, sheet, rect, |pr| !pr.has_password())
}

fn matching_style(from: &StyleTable, to: &StyleTable, id: u16) -> bool {
    usize::from(id) < from.len()
        && usize::from(id) < to.len()
        && from.get(id) == to.get(id)
        && from.theme_of(id) == to.theme_of(id)
        && from.pattern_of(id) == to.pattern_of(id)
        && from.diag_of(id) == to.diag_of(id)
        && from.quote_of(id) == to.quote_of(id)
}

/// CellDelta stores effective formats. If a write or its undo would turn an
/// inherited format into an explicit one, decline the operation before mutation.
fn check_style_change(
    source: &Sheet,
    target: &Sheet,
    row: u32,
    sc: u32,
    dc: u32,
    before: u16,
    after: u16,
) -> bool {
    let inherited = target
        .row_styles
        .get(&row)
        .or_else(|| target.col_styles.get(&dc))
        .copied();
    let representable = |id| (id != 0 || inherited.is_some()).then_some(id);
    let before_explicit = target.explicit_style_of(row, dc);
    let after_explicit = match source.explicit_style_of(row, sc) {
        Some(id) => Some(id),
        None if inherited.unwrap_or(0) == after => None,
        None => representable(after),
    };
    if before == after {
        return before_explicit == after_explicit;
    }
    representable(before) == before_explicit && representable(after) == after_explicit
}

fn append_explicit_rows(sheet: &Sheet, first: u32, last: u32, rows: &mut [Vec<u32>]) {
    for key in sheet.styles.keys() {
        if key.row < ROWS && (first..=last).contains(&key.col) {
            rows[(key.col - first) as usize].push(key.row);
        }
    }
}

#[cfg(test)]
fn plan(
    wb: &Workbook,
    index: usize,
    copied: &Workbook,
    first: u32,
    last: u32,
    dest: u32,
    values_only: bool,
) -> Result<Vec<CellDelta>, &'static str> {
    let Some(transfer_plan) =
        CellTransferPlan::for_whole_columns(values_only, None, index, first, last, dest)
    else {
        return Err("整列粘贴须从首行开始，且目标列不能超出工作表边界");
    };
    plan_with_transfer(wb, index, copied, &transfer_plan)
}

fn plan_with_transfer(
    wb: &Workbook,
    index: usize,
    copied: &Workbook,
    transfer_plan: &CellTransferPlan,
) -> Result<Vec<CellDelta>, &'static str> {
    let policy = transfer_plan.policy;
    let source = copied.sheet(0);
    let target = wb.sheet(index);
    let first = transfer_plan.src_cols.at(0);
    let width = transfer_plan.dest_width();
    let last = first + width - 1;
    let dest = transfer_plan.dst_col;
    let dest_last = dest + width - 1;
    if intersects_array_or_merge(target, dest, dest_last)
        || (policy.writes_merges()
            && (intersects_array(source, first, last)
                || intersects_contained_merge(source, first, last)))
    {
        return Err("整列区域含合并单元格或数组公式，请改选具体范围");
    }
    if !source.hidden_rows.is_empty() || !target.hidden_rows.is_empty() {
        return Err("整列区域含筛选隐藏行，请改选具体范围粘贴可见行");
    }
    let mut style_rows = vec![Vec::new(); width as usize];
    let mut row_defaults = Vec::new();
    let mut checked_styles = HashSet::new();
    if policy.writes_styles() {
        for offset in 0..width {
            let default = source
                .col_styles
                .get(&(first + offset))
                .copied()
                .unwrap_or(0);
            if source.col_styles.get(&(first + offset)) != target.col_styles.get(&(dest + offset))
                || (checked_styles.insert(default)
                    && !matching_style(&copied.styles, &wb.styles, default))
            {
                return Err(
                    "源列和目标列的整列默认格式不同，整列粘贴无法保留撤销，请改选具体范围或仅粘贴值",
                );
            }
        }
        append_explicit_rows(source, first, last, &mut style_rows);
        append_explicit_rows(target, dest, dest_last, &mut style_rows);
        for &r in source.row_styles.keys().chain(target.row_styles.keys()) {
            if r < ROWS {
                let from = source.row_styles.get(&r);
                if let Some(&id) = from {
                    if checked_styles.insert(id) && !matching_style(&copied.styles, &wb.styles, id)
                    {
                        return Err("源与目标工作簿的行样式不同，请仅粘贴值或改选具体范围");
                    }
                }
                if from != target.row_styles.get(&r) {
                    row_defaults.push(r);
                }
            }
        }
        row_defaults.sort_unstable();
        row_defaults.dedup();
    }
    let mut deltas = Vec::new();
    let col_shift = i64::from(dest) - i64::from(first);
    for (i, mut rows) in style_rows.into_iter().enumerate() {
        let sc = first + i as u32;
        let dc = dest + i as u32;
        rows.extend(
            source
                .iter_rect((0, sc, ROWS - 1, sc))
                .map(|(key, _)| key.row),
        );
        rows.extend(
            target
                .iter_rect((0, dc, ROWS - 1, dc))
                .map(|(key, _)| key.row),
        );
        rows.extend_from_slice(&row_defaults);
        rows.sort_unstable();
        rows.dedup();
        for row in rows {
            let before = target.get(row, dc);
            let new_cell = source.get(row, sc);
            let before_style = target.style_of(row, dc);
            let after_style = if policy.writes_styles() {
                source.style_of(row, sc)
            } else {
                before_style
            };
            if policy.writes_styles() {
                if checked_styles.insert(after_style)
                    && !matching_style(&copied.styles, &wb.styles, after_style)
                {
                    return Err("源与目标工作簿的样式表不同，请仅粘贴值或改选具体范围");
                }
                if !check_style_change(source, target, row, sc, dc, before_style, after_style) {
                    return Err("整列粘贴会改变继承格式且无法完整撤销，请仅粘贴值或改选具体范围");
                }
            }
            let src_cell = new_cell.map(|c| c.into_owned()).unwrap_or_default();
            let after = policy
                .transform_cell(&src_cell, |f| {
                    if col_shift != 0 {
                        sheetcore::refs::translate(f, 0, col_shift, &target.name)
                    } else {
                        f.to_string()
                    }
                })
                .unwrap_or_default();
            let before = before.map(|c| c.into_owned()).unwrap_or_default();
            let before_dynamic = target.is_declared_dynamic_formula(row,dc);
            let after_dynamic =
                policy.carries_dynamic_declaration() && source.is_declared_dynamic_formula(row, sc);
            let after_runs = if policy.strips_rich_text() { None } else { source.rich.get(&(row, sc)) };
            if before == after && before.same_input(&after)
                && before_style == after_style && before_dynamic == after_dynamic
                && target.rich.get(&(row, dc)) == after_runs
            {
                continue;
            }
            if deltas.len() >= sheetcore::undo::MAX_DENSE_RECT_KEYS {
                return Err("整列粘贴实际变更超过 50 万格，请分批粘贴");
            }
            deltas.push(CellDelta {
                dynamic: (before_dynamic || after_dynamic).then_some((before_dynamic,after_dynamic)),
                sheet: index,
                row,
                col: dc,
                before,
                after,
                before_style,
                after_style,
            });
        }
    }
    Ok(deltas)
}

impl SheetApp {
    pub(super) fn paste_full_columns(
        &mut self,
        copied: &Workbook,
        first: u32,
        last: u32,
        values_only: bool,
    ) {
        let (r, dest) = self.sel;
        if r != 0 || first > last || last >= COLS || dest >= COLS || last - first >= COLS - dest {
            self.status = "整列粘贴须从首行开始，且目标列不能超出工作表边界".into();
            return;
        }
        let si = self.sheet_idx;
        if !self.wb.sheet(si).hidden_rows.is_empty() {
            self.status = crate::i18n::pick(
                "目标工作表存在筛选隐藏行，不支持整列粘贴，请取消筛选或复制具体数据区域",
                "Cannot paste whole columns onto a sheet with filter-hidden rows; clear the filter or copy a bounded range",
            )
            .into();
            return;
        }
        let Some(transfer_plan) =
            CellTransferPlan::for_whole_columns(values_only, None, si, first, last, dest)
        else {
            self.status = "整列粘贴须从首行开始，且目标列不能超出工作表边界".into();
            return;
        };
        let policy = transfer_plan.policy;
        let dest_last = dest + (last - first);
        let rect = (0, dest, ROWS - 1, dest_last);
        let content_req = crate::tx_exec::AccessRequirements::for_sheet(si).with_content_rect(rect);
        if self.preflight_access(&content_req, "整列粘贴").is_err() {
            return;
        }
        let carry_cf = policy.writes_conditional_format()
            && self
                .clipboard
                .clip_cf
                .touches_plan(&self.wb.sheet(si).cf, &transfer_plan);
        let carry_dv = policy.writes_data_validation()
            && self.clipboard.clip_metadata_captured
            && self
                .clipboard
                .clip_dv
                .touches_plan(self.wb.sheet(si), &transfer_plan);
        if !self.can_paste_validations(carry_dv) { return; }
        if !self.can_paste_rules(carry_cf) { return; }
        let changes = match plan_with_transfer(&self.wb, si, copied, &transfer_plan) {
            Ok(changes) => changes,
            Err(message) => {
                self.status = message.into();
                return;
            }
        };
        if !self.paste_formats_allowed(si, |sheet, _| {
            changes.iter().any(|d| {
                let runs = if policy.strips_rich_text() { None } else {
                    copied.sheet(0).rich.get(&(d.row, first + (d.col - dest)))
                };
                d.before_style != d.after_style || sheet.rich.get(&(d.row, d.col)) != runs
            })
        }) {
            return;
        }
        self.editor.last_paste = None;
        let count = changes.len();
        if count > 0 || carry_cf || carry_dv {
            let carries_runs = changes.iter().any(|d| {
                self.wb.sheet(si).rich.contains_key(&(d.row, d.col))
                    || (!policy.strips_rich_text()
                        && copied.sheet(0).rich.contains_key(&(d.row, first + (d.col - dest))))
            });
            let room_original = self.room_paste_original(carry_cf || carry_dv || carries_runs);
            let before = (carry_cf || carry_dv).then(|| self.wb.sheet(si).clone());
            let before_runs = crate::clipboard::PasteRunHistory::capture(&self.wb,changes.iter());
            let mut value_keys = Vec::new();
            let sheet = self.wb.sheet_mut(si);
            for delta in &changes {
                if delta.before != delta.after || !delta.before.same_input(&delta.after)
                    || delta.dynamic.is_some_and(|(b,a)| b != a)
                {
                    sheet.set(delta.row, delta.col, delta.after.clone());
                    if let Some((_,declared)) = delta.dynamic {
                        sheet.set_dynamic_formula_declaration(delta.row,delta.col,declared);
                    }
                    value_keys.push((si, delta.row, delta.col));
                }
                if delta.before_style != delta.after_style {
                    sheet.set_style(delta.row, delta.col, delta.after_style);
                }
            }
            if carries_runs {
                transfer_plan.apply_copied_runs(&mut self.wb, &self.clipboard.clip_runs);
            }
            if carry_cf {
                self.clipboard
                    .clip_cf
                    .paste_plan(self.wb.sheet_mut(si), &transfer_plan);
            }
            if carry_dv {
                self.clipboard
                    .clip_dv
                    .paste_plan(self.wb.sheet_mut(si), &transfer_plan);
            }
            if let Some(original) = room_original {
                self.submit_room_paste(original, false, false);
                return;
            }
            if let Some(before) = before {
                let recalc = if value_keys.is_empty() {
                    sheetcore::tx::RecalcScope::None
                } else {
                    sheetcore::tx::RecalcScope::Cells(value_keys)
                };
                self.commit_cow_batch_tx("整列粘贴", si, &before, (si, r, dest), recalc, true);
                self.broadcast_sheet_deltas(si, &changes);
            } else {
                self.fast_recalc_cells(&value_keys);
                self.broadcast_sheet_deltas(si, &changes);
                before_runs.record(self, "整列粘贴", changes);
            }
        }
        self.status = format!("已粘贴 {} 整列，更新 {count} 个单元格", last - first + 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{net, test_env::TestEnv};
    use eframe::egui;
    use sheetcore::{
        Cell, Value,
        sync::{Peer, ValueWire},
    };

    fn num(n: f64) -> Cell {
        Cell {
            value: Value::Number(n),
            formula: None,
        }
    }

    fn connect(app: &mut SheetApp) -> net::Net {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let host = net::host_on(
            listener,
            88,
            "host".into(),
            "test".into(),
            "test-only".into(),
        )
        .unwrap();
        let remote = net::join(
            89,
            "peer".into(),
            "test".into(),
            &addr.to_string(),
            "test-only".into(),
        )
        .unwrap();
        wait_event(&remote, |e| matches!(e, net::NetEvent::SnapshotDone));
        app.net = Some(host);
        app.doc.collab.peer = Some(Peer::new(88));
        app.undo.set_site(88);
        remote
    }

    fn wait_event(remote: &net::Net, matches: impl Fn(&net::NetEvent) -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let event = remote
                .events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("missing collaboration message");
            if matches(&event) {
                return;
            }
        }
    }

    fn wait_style(remote: &net::Net, sheet: usize, row: u32, col: u32, bold: bool) {
        wait_event(remote, |event| {
            matches!(event, net::NetEvent::Styles { items, .. }
            if items.iter().any(|(s, r, c, style)| (*s, *r, *c, style.bold) == (sheet, row, col, bold)))
        });
    }

    #[test]
    fn m41_whole_column_rich_only_change_has_history() {
        use sheetcore::richtext::RichRun;
        let _env = TestEnv::new("m41-column-runs");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let runs = vec![RichRun::plain("a"), RichRun { bold: true, ..RichRun::plain("b") }];
        for col in [1, 2] {
            app.wb.sheets[0].set(100, col, Cell { value: Value::text("ab"), formula: None });
        }
        app.wb.sheets[0].rich.insert((100, 1), runs.clone());
        app.sel = (0, 1);
        app.sel_end = (ROWS - 1, 1);
        app.clip_copy(false, &ctx);
        app.sel = (0, 2);
        app.sel_end = app.sel;
        app.clip_paste(false, None);
        assert_eq!(app.wb.sheets[0].rich.get(&(100, 2)), Some(&runs), "{}", app.status);
        assert!(app.apply_undo(false), "{}", app.status);
        assert!(!app.wb.sheets[0].rich.contains_key(&(100, 2)));
        assert!(app.apply_undo(true), "{}", app.status);
        assert_eq!(app.wb.sheets[0].rich.get(&(100, 2)), Some(&runs));
    }

    #[test]
    fn full_columns_keep_snapshot_clear_tail_and_restore_remote_undo() {
        let _env = TestEnv::new("whole-columns");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mut bold = app.wb.styles.get(0).clone();
        bold.bold = true;
        let id = app.wb.styles.intern(bold);
        app.wb.sheets.push(Sheet::new("Dest"));
        app.wb.sheets[0].set(0, 0, num(7.0));
        app.wb.sheets[0].set(
            1,
            1,
            Cell {
                value: Value::Number(7.0),
                formula: Some("=A1".into()),
            },
        );
        app.wb.sheets[0].set_style(900_000, 2, id);
        app.wb.sheets[1].set(ROWS - 1, 4, num(49.0));
        app.wb.sheets[1].set_style(ROWS - 1, 4, id);
        app.wb.sheets[1].set(ROWS - 1, 6, num(99.0));
        app.sel = (0, 0);
        app.sel_end = (ROWS - 1, 2);
        app.clip_copy(false, &ctx);
        assert!(
            app.clipboard.clip.as_ref().is_some_and(|c| c.deferred.is_some()),
            "{}",
            app.status
        );
        app.wb.sheets[0].set(0, 0, num(8.0));
        app.sheet_idx = 1;
        app.sel = (0, 3);
        app.sel_end = app.sel;
        let remote = connect(&mut app);
        app.clip_paste(false, None);
        let dest = &app.wb.sheets[1];
        assert_eq!(dest.value(0, 3), Value::Number(7.0), "{}", app.status);
        assert_eq!(dest.get(1, 4).unwrap().formula.as_deref(), Some("=D1"));
        assert_eq!(dest.explicit_style_of(900_000, 5), Some(id));
        assert!(dest.get(ROWS - 1, 4).is_none());
        assert!(dest.explicit_style_of(ROWS - 1, 4).is_none());
        assert_eq!(dest.value(ROWS - 1, 6), Value::Number(99.0));
        let remote_tail = |app: &SheetApp| {
            app.doc.collab.peer.as_ref().unwrap().cells[&(1, ROWS - 1, 4)]
                .value
                .clone()
        };
        assert_eq!(remote_tail(&app), ValueWire::Empty);
        wait_style(&remote, 1, 900_000, 5, true);
        app.do_undo(false);
        assert_eq!(app.wb.sheets[1].value(ROWS - 1, 4), Value::Number(49.0));
        assert_eq!(remote_tail(&app), ValueWire::Number(49.0));
        assert_eq!(app.wb.sheets[1].explicit_style_of(ROWS - 1, 4), Some(id));
        assert!(app.wb.sheets[1].explicit_style_of(900_000, 5).is_none());
        wait_style(&remote, 1, 900_000, 5, false);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(8.0));
        app.do_undo(true);
        assert_eq!(remote_tail(&app), ValueWire::Empty);
        wait_style(&remote, 1, 900_000, 5, true);
    }

    #[test]
    fn full_columns_preflight_includes_empty_tail_and_rejects_partial_writes() {
        let _env = TestEnv::new("whole-column-guards");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(0, 0, num(4.0));
        let source = app.wb.clone();
        app.sel = (0, 4);
        app.doc.collab.locks
            .request(0, ROWS - 1, 6, 42, "peer", app.lock_now());
        app.paste_full_columns(&source, 0, 2, false);
        assert!(app.status.contains("peer"));
        assert!(app.wb.sheets[0].get(0, 4).is_none());
        app.doc.collab.locks.release(0, ROWS - 1, 6, 42);
        app.wb.sheets[0].protection = Some(Default::default());
        app.paste_full_columns(&source, 0, 2, false);
        assert!(app.status.contains("受保护"));
        app.wb.sheets[0].protection = None;
        app.wb.sheets[0].merges.push((ROWS - 2, 6, ROWS - 1, 7));
        app.paste_full_columns(&source, 0, 2, true);
        assert!(app.status.contains("合并"));
        assert!(app.wb.sheets[0].get(0, 4).is_none());
        app.wb.sheets[0].merges.clear();
        app.sel = (0, COLS - 2);
        app.paste_full_columns(&source, 0, 2, false);
        assert!(app.status.contains("边界"));
        assert!(app.undo.undo_label().is_none());
        app.sel = (0, 1);
        app.sel_end = (ROWS - 1, 3);
        app.wb.sheets[0]
            .arrays
            .push((sheetcore::CellRef::new(0, 0), (0, 0, 4, 1)));
        app.clip_copy(false, &ctx);
        assert!(app.status.contains("数组公式"));
        assert!(app.clipboard.clip.is_none());
    }

    #[test]
    fn full_columns_plan_row_defaults_and_different_column_defaults() {
        let _env = TestEnv::new("whole-column-inherited");
        let mut wb = Workbook::new_blank();
        let mut colored = wb.styles.get(0).clone();
        colored.fill = Some([3, 4, 5]);
        let id = wb.styles.intern(colored);
        wb.sheets.push(Sheet::new("Dest"));
        wb.sheets[0].set_row_style(ROWS - 1, id);
        wb.sheets[0].set(0, 0, num(6.0));
        let changes = plan(&wb, 1, &wb, 0, 2, 3, false).unwrap();
        assert_eq!(
            changes
                .iter()
                .filter(|d| d.row == ROWS - 1 && d.after_style == id)
                .count(),
            3
        );
        wb.sheets[1].set_col_style(5, id);
        assert!(plan(&wb, 1, &wb, 0, 2, 3, false).is_err());
        let values = plan(&wb, 1, &wb, 0, 2, 3, true).unwrap();
        assert_eq!(values.len(), 1);
        assert_eq!(values[0].after, num(6.0));
        wb.sheets[1].col_styles.clear();
        wb.sheets[0].set_style(ROWS - 1, 0, 0);
        assert!(plan(&wb, 1, &wb, 0, 2, 3, false).is_err());
    }

    #[test]
    fn full_columns_check_blank_inherited_styles_across_books_and_preserve_value_only_undo() {
        let _env = TestEnv::new("whole-columns-cross-book");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let mut copied = Workbook::new_blank();
        let mut blue = copied.styles.get(0).clone();
        blue.fill = Some([0, 0, 200]);
        let mut red = app.wb.styles.get(0).clone();
        red.fill = Some([200, 0, 0]);
        let blue = copied.styles.intern(blue);
        let red = app.wb.styles.intern(red);
        assert_eq!(blue, red);
        copied.sheets[0].set_row_style(ROWS - 1, blue);
        app.wb.sheets[0].set_row_style(ROWS - 1, red);
        copied.sheets[0].set(0, 0, num(7.0));
        app.sel = (0, 3);
        app.paste_full_columns(&copied, 0, 2, false);
        assert!(app.status.contains("行样式"));
        assert!(app.wb.sheets[0].get(0, 3).is_none());
        copied.sheets[0].set_col_style(0, blue);
        app.wb.sheets[0].set_col_style(3, red);
        app.paste_full_columns(&copied, 0, 2, false);
        assert!(app.status.contains("整列默认格式"));
        app.paste_full_columns(&copied, 0, 2, true);
        for state in [Some(7.0), None, Some(7.0)] {
            let sh = &app.wb.sheets[0];
            assert_eq!(sh.get(0, 3).map(|c| c.into_owned()), state.map(num));
            assert_eq!(sh.style_of(0, 3), red);
            assert_eq!(sh.explicit_style_of(0, 3), None);
            app.do_undo(state.is_none());
        }
    }

    #[test]
    fn sorting_and_dedup_send_format_only_cells_and_empty_tails_to_a_peer() {
        let env = TestEnv::new("reorder-remote");
        let (mut host,mut guest) = crate::data_reorder::sort_apps_with_baseline(&env, |wb| {
            for (r, n) in [2.0, 1.0, 1.0].into_iter().enumerate() {
                wb.sheets[0].set(r as u32, 0, num(n));
                wb.sheets[0].set(r as u32, 1, num(10.0));
            }
            let mut bold = wb.styles.get(0).clone();
            bold.bold = true;
            let id = wb.styles.intern(bold);
            wb.sheets[0].set_style(0, 1, id);
        });
        let rect = (0,0,2,1);
        guest.sort_region(rect,0,true);
        crate::data_reorder::until(&mut host,&mut guest,|h,g| [h,g].iter().all(|a| a.wb.styles.get(a.wb.sheet(0).style_of(2,1)).bold));
        guest.do_undo(false);
        crate::data_reorder::until(&mut host,&mut guest,|h,g| [h,g].iter().all(|a| a.wb.styles.get(a.wb.sheet(0).style_of(0,1)).bold));
        guest.apply_dedup(rect,false,&[0]);
        crate::data_reorder::until(&mut host,&mut guest,|h,g| [h,g].iter().all(|a| a.wb.sheet(0).value(2,1) == Value::Empty));
        guest.do_undo(false);
        crate::data_reorder::until(&mut host,&mut guest,|h,g| [h,g].iter().all(|a| a.wb.sheet(0).value(2,1) == Value::Number(10.0)));
    }

    #[test]
    fn rect_lock_queries_match_brute_force_across_styles_uniform_pages_and_ranges() {
        let mut wb = Workbook::new_blank();
        let mut unlocked_st = wb.styles.get(0).clone();
        unlocked_st.locked = false;
        let unlocked = wb.styles.intern(unlocked_st);
        let mut locked_st = wb.styles.get(0).clone();
        locked_st.bold = true;
        locked_st.locked = true;
        let locked = wb.styles.intern(locked_st);

        {
            let sh = wb.sheet_mut(0);
            // Column 1 defaults to unlocked; column 2 defaults to locked; row 5 and row 300 override.
            sh.set_col_style(1, unlocked);
            sh.set_col_style(2, locked);
            sh.set_row_style(5, unlocked);
            sh.set_row_style(300, locked);
            // Create Uniform pages (0..=511 in col 0 unlocked, 256..=511 in col 1 locked) + sparse overrides.
            sh.styles.insert_rect(0, 0, 511, 0, unlocked);
            sh.styles.insert_rect(256, 1, 511, 1, locked);
            sh.set_style(10, 0, locked);
            sh.set_style(300, 1, unlocked);
            sh.set_style(600, 3, unlocked);
            sh.set_style(15, 2, unlocked);
            // Authorized passwordless range covering part of col 2.
            sh.protected_ranges
                .push(sheetcore::protection::ProtectedRange::new(
                    "editable",
                    vec![(0, 2, 100, 2)],
                    "",
                ));
        }
        let sh = wb.sheet(0);

        let allowed = |pr: &sheetcore::protection::ProtectedRange| !pr.has_password();
        let brute_locked = |rect: (u32, u32, u32, u32)| -> u64 {
            let (r1, c1, r2, c2) = (
                rect.0.min(rect.2),
                rect.1.min(rect.3),
                rect.0.max(rect.2),
                rect.1.max(rect.3),
            );
            let mut n = 0u64;
            for r in r1..=r2 {
                for c in c1..=c2 {
                    let in_allowed = sh.protected_ranges.iter().filter(|p| allowed(p)).any(|pr| {
                        pr.sqref
                            .iter()
                            .any(|&(a, b, d, e)| r >= a && r <= d && c >= b && c <= e)
                    });
                    if !in_allowed && wb.styles.get(sh.style_of(r, c)).locked {
                        n += 1;
                    }
                }
            }
            n
        };

        let rects = [
            (0, 0, 15, 3),
            (0, 0, 511, 0),
            (11, 0, 511, 0),
            (0, 1, 255, 1),
            (0, 1, 511, 1),
            (256, 1, 511, 1),
            (0, 2, 100, 2),
            (0, 2, 650, 2),
            (0, 0, 650, 4),
            (512, 0, 1024, 3),
        ];
        for rect in rects {
            let area = u64::from(rect.2 - rect.0 + 1) * u64::from(rect.3 - rect.1 + 1);
            let expected = brute_locked(rect);
            assert_eq!(locked_count_with_ranges(&wb, sh, rect, allowed), expected, "count {rect:?}");
            assert_eq!(
                rect_has_any_locked_with_ranges(&wb, sh, rect, allowed),
                expected > 0,
                "any_locked {rect:?}"
            );
            assert_eq!(
                rect_has_any_unlocked_with_ranges(&wb, sh, rect, allowed),
                expected < area,
                "any_unlocked {rect:?}"
            );
        }
        // Whole-column selection on 1,048,576 rows must stay consistent and fast.
        assert!(rect_has_any_locked_with_ranges(&wb, sh, (0, 0, ROWS - 1, 0), allowed));
        assert!(rect_has_any_unlocked_with_ranges(&wb, sh, (0, 0, ROWS - 1, 0), allowed));
        // Row 5 has an unlocked row style, so col 4 contains an unlocked cell at (5, 4),
        // whereas rows 6..ROWS in col 4 are completely locked.
        assert!(rect_has_any_unlocked_with_ranges(&wb, sh, (0, 4, ROWS - 1, 4), |_| false));
        assert!(!rect_has_any_unlocked_with_ranges(&wb, sh, (6, 4, ROWS - 1, 4), |_| false));
        assert!(rect_has_any_locked_with_ranges(&wb, sh, (0, 4, ROWS - 1, 4), |_| false));
    }

    #[test]
    fn sort_large_cow_paste_and_undo_keep_incremental_recalc_scope() {
        let _env = TestEnv::new("recalc-scope-incremental");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.app.autosave = false;

        let rows = 3_000u32;
        {
            let sh = app.wb.sheet_mut(0);
            for r in 0..rows {
                let v = ((rows - r) * 3) as f64;
                sh.set(r, 0, num(v));
                sh.set(
                    r,
                    1,
                    sheetcore::Cell {
                        value: Value::Empty,
                        formula: Some(format!("=A{}*2", r + 1).into()),
                    },
                );
                sh.set(
                    r,
                    2,
                    sheetcore::Cell {
                        value: Value::Empty,
                        formula: Some(format!("=B{}+1", r + 1).into()),
                    },
                );
            }
            sh.set(
                0,
                5,
                sheetcore::Cell {
                    value: Value::Empty,
                    formula: Some(format!("=SUM(C1:C{rows})").into()),
                },
            );
        }
        sheetcore::formula::recalc_all(&mut app.wb);
        app.doc.calc.deps = std::sync::Arc::new(sheetcore::formula::deps::Deps::build(&app.wb));
        app.doc.calc.deps_built = true;
        app.tasks.needs_full = false;
        app.tasks.dirty_recalc_seeds.clear();

        let assert_formulas_match_full = |wb: &Workbook, label: &str| {
            let mut full = wb.clone();
            sheetcore::formula::recalc_all_force(&mut full);
            assert_eq!(wb.sheet(0).value(0, 5), full.sheet(0).value(0, 5), "{label} F1");
            for r in 0..25u32 {
                assert_eq!(wb.sheet(0).value(r, 1), full.sheet(0).value(r, 1), "{label} B{}", r + 1);
                assert_eq!(wb.sheet(0).value(r, 2), full.sheet(0).value(r, 2), "{label} C{}", r + 1);
            }
        };

        // 1. Sort 10 rows of column A -> must stay incremental and immediately accurate.
        app.sel = (10, 0);
        app.sel_end = (19, 0);
        app.sort_region_data_only((10, 0, 19, 0), 0, true);
        while app.tasks.reorder.is_some() {
            app.poll_reorder();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(app.doc.calc.deps_built, "sort must preserve deps_built");
        assert!(!app.tasks.needs_full, "sort must not force full recalc");
        assert!(!app.tasks.recalc_pending(), "small sort must complete without pending bg recalc");
        assert_formulas_match_full(&app.wb, "after sort");

        // 2. Paste 20,000 cells (> COW_BATCH_THRESHOLD) into an unreferenced region (K1:T2000).
        let mut tsv = String::with_capacity(200_000);
        for r in 0..2_000u32 {
            for c in 0..10u32 {
                if c > 0 {
                    tsv.push('\t');
                }
                tsv.push_str(&(r * 10 + c).to_string());
            }
            tsv.push('\n');
        }
        app.sel = (0, 10);
        app.sel_end = (0, 10);
        app.clip_paste(false, Some(tsv));
        assert!(app.doc.calc.deps_built, "20k CoW paste must preserve deps_built");
        assert!(!app.tasks.needs_full, "20k CoW paste must not force full recalc");
        assert!(!app.tasks.recalc_pending(), "unreferenced 20k paste must need zero bg recalc");
        assert_eq!(app.wb.sheet(0).value(1999, 19), Value::Number(19_999.0));

        // 3. Undo that 20,000-cell CoW paste -> must also stay incremental with zero bg recalc.
        app.do_undo(false);
        assert!(app.doc.calc.deps_built, "undo of 20k CoW paste must preserve deps_built");
        assert!(!app.tasks.needs_full, "undo of 20k CoW paste must not force full recalc");
        assert!(!app.tasks.recalc_pending(), "undo of unreferenced 20k paste must need zero bg recalc");
        assert_eq!(app.wb.sheet(0).value(1999, 19), Value::Empty);

        // 4. Redo that 20,000-cell CoW paste -> stays incremental with zero bg recalc.
        app.do_undo(true);
        assert!(app.doc.calc.deps_built, "redo of 20k CoW paste must preserve deps_built");
        assert!(!app.tasks.needs_full, "redo of 20k CoW paste must not force full recalc");
        assert!(!app.tasks.recalc_pending(), "redo of unreferenced 20k paste must need zero bg recalc");
        assert_eq!(app.wb.sheet(0).value(1999, 19), Value::Number(19_999.0));

        // 5. Paste 20,000 cells into referenced column A (A1:A20000) -> incremental (no needs_full)
        //    and values match full recalc once settled.
        let mut col_a_tsv = String::with_capacity(140_000);
        for r in 0..20_000u32 {
            col_a_tsv.push_str(&(r + 5).to_string());
            col_a_tsv.push('\n');
        }
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.clip_paste(false, Some(col_a_tsv));
        assert!(app.doc.calc.deps_built, "referenced 20k paste must preserve deps_built");
        assert!(!app.tasks.needs_full, "referenced 20k paste must not force full recalc");
        // Settle any incremental background dirty recalc if closure exceeded 8 ms budget.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.tasks.recalc_pending() && std::time::Instant::now() < deadline {
            app.tasks.last_edit = Some(std::time::Instant::now() - std::time::Duration::from_secs(1));
            crate::recalc_sched::start_silent_recalc(&mut *app, &ctx);
            app.poll_silent_recalc();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(!app.tasks.recalc_pending());
        assert_formulas_match_full(&app.wb, "after referenced 20k paste");
    }

    #[test]
    fn merged_full_columns_room_rejects_axis_changes_and_replays_sparse_styles() {
        use crate::data_reorder::{sort_apps_with_baseline, until};
        let env = TestEnv::new("merged-column-room-styles");
        let ctx = egui::Context::default();
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            let mut percent = wb.styles.get(0).clone();
            percent.format = "0%".into();
            percent.locked = false;
            let id = wb.styles.intern(percent);
            let sh = wb.sheet_mut(0);
            for col in [7, 9, 10] {
                sh.set_col_style(col, id);
            }
            for col in [1, 9] {
                sh.merge_range(1, col, 2, col);
                sh.set(4, col, num(0.25));
            }
            sh.set_style(5, 9, 0);
            sh.merge_range(1, 10, 2, 10);
            sh.set(4, 6, num(42.));
            sh.set(4, 7, num(0.99));
            sh.set_style(6, 7, 0);
            sh.merge_range(9, 7, 10, 7);
        });
        let paste = |app: &mut SheetApp, src: u32, dst: u32, width: u32| {
            crate::clear_test_clipboard();
            app.sel = (0, src);
            app.sel_end = (ROWS - 1, src + width - 1);
            app.clip_copy(false, &ctx);
            app.sel = (0, dst);
            app.sel_end = (ROWS - 1, dst + width - 1);
            app.clip_paste(false, None);
        };
        let state = |app: &SheetApp, pasted: bool| {
            let sh = app.wb.sheet(0);
            sh.value(4, 6) == Value::Number(42.)
                && sh.value(4, 7) == Value::Number(if pasted { 0.25 } else { 0.99 })
                && sh.merge_at(1, 7) == pasted.then_some((1, 7, 2, 7))
                && sh.merge_at(9, 7) == (!pasted).then_some((9, 7, 10, 7))
                && sh.explicit_style_of(5, 7) == pasted.then_some(0)
                && sh.explicit_style_of(6, 7) == (!pasted).then_some(0)
                && sh.explicit_style_of(4, 7).is_none()
                && sh.explicit_style_of(ROWS - 1, 7).is_none()
                && app.wb.styles.get(sh.style_of(ROWS - 1, 7)).format == "0%"
                && app.wb.styles.get(sh.style_of(4, 7)).format == "0%"
                && sh.styles.len() < 20
        };
        let stamp = |a: &SheetApp| {
            let sh = a.wb.sheet(0);
            (a.undo.depth(), a.wb.dirty, sh.cell_revision(), sh.display_style_revision(),
             sh.merges_revision(), a.doc.collab.peer.as_ref().unwrap().clock,
             a.doc.collab.shift_intro.conditional_queue.len())
        };
        let initial_undo = guest.undo.depth().0;
        let original = stamp(&guest);
        for (dst, width) in [(7, 1), (6, 2)] {
            // B -> H would display 0.25 as 25%. In B:C -> G:H the only
            // mismatched source column is completely empty C.
            paste(&mut guest, 1, dst, width);
            assert!(guest.status.contains("整列默认格式") && guest.status.contains("仅粘贴数值"),
                "{}", guest.status);
            assert_eq!(stamp(&guest), original);
            assert!(state(&host, false) && state(&guest, false));
        }

        // J and K have identical merges and unlocked column defaults. J6's
        // explicit clear alone requires permission to change formatting.
        guest.wb.sheet_mut(0).protection = Some(Default::default());
        paste(&mut guest, 9, 10, 1);
        assert!(guest.status.contains("受保护"), "{}", guest.status);
        assert_eq!(stamp(&guest), original);
        assert_eq!(guest.wb.sheet(0).value(4, 10), Value::Empty);
        assert_eq!(guest.wb.sheet(0).explicit_style_of(5, 10), None);
        guest.wb.sheet_mut(0).protection = None;

        // J and H have the same inherited percent format. The blank explicit
        // clears at J6 and H7 must move in the same transaction as the merges.
        paste(&mut guest, 9, 7, 1);
        assert!(state(&guest, false), "{}", guest.status);
        until(&mut host, &mut guest, |h, g| state(h, true) && state(g, true));
        assert_eq!(guest.undo.depth().0, initial_undo + 1);
        assert_eq!(guest.wb.display_cell(0, 4, 7), host.wb.display_cell(0, 4, 9));
        assert!(guest.apply_undo(false), "{}", guest.status);
        until(&mut host, &mut guest, |h, g| state(h, false) && state(g, false));
        let undone = stamp(&guest);
        paste(&mut guest, 1, 7, 1);
        assert_eq!(stamp(&guest), undone, "拒绝不能丢失重做或发起协作请求");
        assert!(guest.apply_undo(true), "{}", guest.status);
        until(&mut host, &mut guest, |h, g| state(h, true) && state(g, true));
        let redone = stamp(&guest);
        paste(&mut guest, 9, 7, 1);
        assert_eq!(stamp(&guest), redone, "重复粘贴相同数据不应创建历史或发送事务");

        // Two unformatted columns still transfer their values and merges.
        paste(&mut host, 1, 5, 1);
        until(&mut host, &mut guest, |h, g| [h, g].iter().all(|app| {
            let sh = app.wb.sheet(0);
            sh.value(4, 5) == Value::Number(0.25)
                && sh.merge_at(1, 5) == Some((1, 5, 2, 5))
                && sh.explicit_style_of(4, 5).is_none()
        }));
    }

    #[test]
    fn merged_full_columns_keep_inherited_and_cleared_formats_through_undo_and_reopen() {
        let env = TestEnv::new("merged-column-sparse-formats");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mut st = app.wb.styles.get(0).clone();
        st.fill = Some([42, 105, 204]);
        let blue = app.wb.styles.intern(st);
        let sh = &mut app.wb.sheets[0];
        sh.set_col_style(0, blue);
        sh.set_col_style(7, blue);
        sh.set(1, 0, num(123.0));
        sh.merge_range(1, 0, 2, 0);
        sh.set(4, 0, num(5.0));
        sh.set(5, 0, num(6.0));
        sh.set_style(5, 0, 0);
        sh.set_style(6, 0, 0);
        sh.set_style(7, 7, 0);
        sh.set_style(7, 9, blue);
        let check = |sh: &Sheet, c| {
            assert_eq!(sh.merge_at(1, c), Some((1, c, 2, c)));
            assert_eq!(sh.value(4, c), Value::Number(5.0));
            for row in [4, 7, ROWS - 1] {
                assert_eq!(sh.style_of(row, c), blue);
                assert_eq!(sh.explicit_style_of(row, c), None);
            }
            for row in [5, 6] {
                assert_eq!(sh.style_of(row, c), 0);
                assert_eq!(sh.explicit_style_of(row, c), Some(0));
            }
            assert!(sh.styles.len() < 20, "整列不应物化为逐格格式");
        };
        app.sel = (0, 0);
        app.sel_end = (ROWS - 1, 0);
        app.clip_copy(false, &ctx);
        for c in [7, 9] {
            app.sel = (0, c);
            app.sel_end = (ROWS - 1, c);
            app.clip_paste(false, None);
            check(&app.wb.sheets[0], c);
            app.do_undo(false);
            let sh = &app.wb.sheets[0];
            assert!(sh.merge_at(1, c).is_none());
            assert_eq!(sh.value(4, c), Value::Empty);
            assert_eq!(sh.style_of(4, c), if c == 7 { blue } else { 0 });
            assert_eq!(sh.explicit_style_of(7, c), Some(if c == 7 { 0 } else { blue }));
            app.do_undo(true);
            check(&app.wb.sheets[0], c);
        }
        let path = env.path("merged-columns.xlsx");
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&path).unwrap();
        let sh = &reopened.sheets[0];
        for c in [0, 7, 9] {
            assert_eq!(sh.merge_at(1, c), Some((1, c, 2, c)));
            assert_eq!(sh.value(5, c), Value::Number(6.0));
            for row in [4, 7, ROWS - 1] {
                assert_eq!(reopened.styles.get(sh.style_of(row, c)).fill, Some([42, 105, 204]));
            }
            for row in [5, 6] {
                assert_eq!(reopened.styles.get(sh.style_of(row, c)).fill, None);
            }
        }
        assert!(sh.styles.len() < 32);
    }

    #[test]
    fn merged_full_columns_reconcile_row_defaults_and_check_explicit_clear_permission() {
        let _env = TestEnv::new("merged-column-row-formats");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mut st = app.wb.styles.get(0).clone();
        st.fill = Some([42, 105, 204]);
        st.locked = false;
        let blue = app.wb.styles.intern(st.clone());
        st.fill = Some([204, 105, 42]);
        let red = app.wb.styles.intern(st);
        let sh = &mut app.wb.sheets[0];
        sh.set_col_style(0, blue);
        sh.set_col_style(7, blue);
        sh.set(1, 0, num(123.0));
        sh.merge_range(1, 0, 2, 0);
        sh.set_style(5, 0, 0);
        sh.set(4, 7, num(99.0));
        app.sel = (0, 0);
        app.sel_end = (ROWS - 1, 0);
        app.clip_copy(false, &ctx);
        // H is unlocked and has the same column default. Only A6's explicit
        // clear requires FormatCells, so denial must leave content and merges intact.
        app.wb.sheets[0].protection = Some(Default::default());
        app.sel = (0, 7);
        app.sel_end = (ROWS - 1, 7);
        app.clip_paste(false, None);
        assert!(app.status.contains("受保护"), "{}", app.status);
        assert!(app.undo.undo_label().is_none());
        assert_eq!(app.wb.sheets[0].value(4, 7), Value::Number(99.0));
        assert_eq!(app.wb.sheets[0].style_of(5, 7), blue);
        assert!(app.wb.sheets[0].merge_at(1, 7).is_none());

        app.wb.sheets[0].protection = None;
        app.wb.sheets[0].set_row_style(8, red);
        app.wb.sheets.push(Sheet::new("Target"));
        app.wb.sheets[1].set_row_style(ROWS - 1, red);
        app.wb.sheets[1].set_col_style(8, blue);
        app.sel = (0, 0);
        app.sel_end = (ROWS - 1, 1);
        app.clip_copy(false, &ctx);
        app.switch_sheet_view(1);
        app.sel = (0, 7);
        app.sel_end = (ROWS - 1, 8);
        app.clip_paste(false, None);
        let sh = &app.wb.sheets[1];
        assert_eq!(sh.merge_at(1, 7), Some((1, 7, 2, 7)), "{}", app.status);
        assert_eq!(sh.style_of(8, 7), red);
        assert_eq!(sh.style_of(8, 8), red);
        assert_eq!(sh.style_of(8, 9), 0);
        assert_eq!(sh.style_of(7, 8), 0);
        assert_eq!(sh.style_of(ROWS - 1, 7), blue);
        assert_eq!(sh.style_of(ROWS - 1, 8), 0);
        assert_eq!(sh.style_of(ROWS - 1, 9), red);
        assert!(sh.styles.len() < 20);
    }

    #[test]
    fn merged_full_columns_whole_sheet_keeps_sparse_axes_and_cross_book_patterns() {
        let _env = TestEnv::new("merged-column-whole-sheet");
        let mut source = Workbook::new_blank();
        let mut dest = Workbook::new_blank();
        let pattern = sheetcore::style_ext::FillPattern {
            kind: "lightGrid".into(),
            fg_theme: Some((4, 0.25)),
            bg_indexed: Some(13),
            ..Default::default()
        };
        let src_id = source.styles.intern_with_ext(
            Default::default(), Default::default(), Some(pattern.clone()), true,
        );
        let mut old = dest.styles.get(0).clone();
        old.bold = true;
        let old_id = dest.styles.intern(old);
        source.sheets[0].set_row_style(ROWS - 1, src_id);
        source.sheets[0].set_col_style(COLS - 1, src_id);
        source.sheets[0].set_style(ROWS - 1, COLS - 1, 0);
        dest.sheets[0].set_row_style(1, old_id);
        dest.sheets[0].set_col_style(1, old_id);
        dest.copy_full_column_styles_from(0, 0, &source.sheets[0], &source.styles, 0, COLS - 1);
        let sh = &dest.sheets[0];
        assert_eq!(sh.style_of(1, 1), 0);
        let mapped = sh.style_of(ROWS - 1, 0);
        assert_eq!(mapped, sh.style_of(0, COLS - 1));
        assert_ne!(mapped, old_id);
        assert_eq!(dest.styles.pattern_of(mapped), Some(&pattern));
        assert!(dest.styles.quote_of(mapped));
        assert_eq!(sh.explicit_style_of(ROWS - 1, COLS - 1), Some(0));
        assert_eq!(sh.styles.len(), 1);
    }

    #[test]
    fn full_columns_copy_and_paste_succeed_with_straddling_and_contained_merges() {
        let _env = TestEnv::new("whole-column-merges");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let fill_sid = {
            let mut st = app.wb.styles.get(0).clone();
            st.fill = Some([220, 235, 250]);
            app.wb.styles.intern(st)
        };
        {
            let sh = &mut app.wb.sheets[0];
            // A1:F1 横向跨列合并（跨越 A:A）
            sh.set(0, 0, sheetcore::Cell { value: Value::Text("报表标题".into()), formula: None });
            sh.set_style(0, 0, fill_sid);
            sh.merge_range(0, 0, 0, 5);
            // A2:A4 纵向列内合并（完全包含于 A:A）
            sh.set(1, 0, sheetcore::Cell { value: Value::Text("分类甲".into()), formula: None });
            sh.merge_range(1, 0, 3, 0);
            sh.set(4, 0, num(12.0));
            sh.set(
                5,
                0,
                sheetcore::Cell {
                    value: Value::Empty,
                    formula: Some("=A5*3".into()),
                },
            );
            // 另一块不相关的跨列合并
            sh.merge_range(9, 2, 9, 4);
        }
        sheetcore::formula::recalc_all(&mut app.wb);

        // 1) 选中整列 A 并复制：含跨列合并 A1:F1 与列内合并 A2:A4 时必须成功（对齐 WPS）
        app.sel = (0, 0);
        app.sel_end = (ROWS - 1, 0);
        app.clip_copy(false, &ctx);
        let clip = app
            .clipboard
            .clip
            .as_ref()
            .expect("含合并单元格的整列复制必须成功");
        assert_eq!(clip.merges, vec![(1, 0, 3, 0)], "仅保留列内完整合并 A2:A4，不携带跨列合并 A1:F1");
        let xml = clip
            .deferred
            .as_ref()
            .and_then(|r| r.xmlss())
            .expect("含跨列合并的整列复制应能生成 XMLSS 供外部表格粘贴");
        assert!(xml.contains("报表标题"));
        assert!(xml.contains("分类甲"));
        assert!(xml.contains(r#"ss:MergeDown="2""#));
        assert!(!xml.contains(r#"ss:MergeAcross="5""#));

        // 2) 整列粘贴到 H 列：H1 保留文本与格式且不合并，H2:H4 保留列内合并，公式平移生效，撤销/重做完整
        app.sel = (0, 7);
        app.sel_end = (ROWS - 1, 7);
        app.clip_paste(false, None);
        assert_eq!(app.wb.sheets[0].value(0, 7), Value::Text("报表标题".into()));
        assert_eq!(app.wb.sheets[0].style_of(0, 7), fill_sid);
        assert!(app.wb.sheets[0].merge_at(0, 7).is_none(), "跨列合并 A1:F1 不应在 H 列生成错误合并");
        assert_eq!(app.wb.sheets[0].value(1, 7), Value::Text("分类甲".into()));
        assert_eq!(app.wb.sheets[0].merge_at(1, 7), Some((1, 7, 3, 7)), "列内合并 A2:A4 应完整粘贴到 H2:H4");
        assert_eq!(app.wb.sheets[0].value(4, 7), Value::Number(12.0));
        assert_eq!(app.wb.sheets[0].value(5, 7), Value::Number(36.0));
        assert_eq!(app.wb.sheets[0].merge_at(0, 0), Some((0, 0, 0, 5)), "源合并 A1:F1 不受影响");

        app.do_undo(false);
        assert_eq!(app.wb.sheets[0].value(0, 7), Value::Empty);
        assert!(app.wb.sheets[0].merge_at(1, 7).is_none());
        app.do_undo(true);
        assert_eq!(app.wb.sheets[0].value(0, 7), Value::Text("报表标题".into()));
        assert_eq!(app.wb.sheets[0].merge_at(1, 7), Some((1, 7, 3, 7)));

        // 3) 仅粘贴数值到 J 列：同样成功且不带入公式与合并
        app.sel = (0, 9);
        app.sel_end = (ROWS - 1, 9);
        app.clip_paste(true, None);
        assert_eq!(app.wb.sheets[0].value(0, 9), Value::Text("报表标题".into()));
        assert_eq!(app.wb.sheets[0].value(5, 9), Value::Number(36.0));
        assert!(app.wb.sheets[0].get(5, 9).is_none_or(|c| c.formula.is_none()));
        assert!(app.wb.sheets[0].merge_at(1, 9).is_none());

        // 4) 目标列含部分/跨列合并 K1:M1 时粘贴到 L 列仍须拒绝并保持目标无损
        app.wb.sheets[0].merge_range(0, 10, 0, 12);
        app.sel = (0, 11);
        app.sel_end = (ROWS - 1, 11);
        app.clip_paste(false, None);
        assert!(app.status.contains("合并"), "目标含跨列部分合并应拒绝粘贴：{}", app.status);
        assert_eq!(app.wb.sheets[0].value(0, 11), Value::Empty);

        // 5) 目标列含完全包含于该列的合并 N5:N7 时允许覆盖粘贴并可撤销恢复
        app.wb.sheets[0].merge_range(4, 13, 6, 13);
        app.sel = (0, 13);
        app.sel_end = (ROWS - 1, 13);
        app.clip_paste(false, None);
        assert_eq!(app.wb.sheets[0].merge_at(1, 13), Some((1, 13, 3, 13)));
        assert!(app.wb.sheets[0].merge_at(4, 13).is_none());
        app.do_undo(false);
        assert_eq!(app.wb.sheets[0].merge_at(4, 13), Some((4, 13, 6, 13)));

        // 6) 仅含跨列合并（无列内合并）的整列复制与粘贴：直接走增量整列粘贴通道且可撤销
        app.wb.sheets[0].unmerge_range(1, 0, 3, 0);
        app.sel = (0, 0);
        app.sel_end = (ROWS - 1, 0);
        app.clip_copy(false, &ctx);
        assert!(app.clipboard.clip.as_ref().is_some_and(|c| c.merges.is_empty()));
        app.sel = (0, 14);
        app.sel_end = (ROWS - 1, 14);
        app.clip_paste(false, None);
        assert_eq!(app.wb.sheets[0].value(0, 14), Value::Text("报表标题".into()));
        assert_eq!(app.wb.sheets[0].value(5, 14), Value::Number(36.0));
        app.do_undo(false);
        assert_eq!(app.wb.sheets[0].value(0, 14), Value::Empty);
    }

    #[test]
    fn paste_full_columns_rejects_filtered_destination_without_overwriting_hidden_rows() {
        let _env = TestEnv::new("paste-full-cols-filtered-dest");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        crate::clear_test_clipboard();
        app.wb.sheets.push(sheetcore::Sheet::new("Dest"));
        {
            let src = app.wb.sheet_mut(0);
            src.set(0, 0, num(10.0));
            src.set(1, 0, num(20.0));
            src.set(2, 0, num(30.0));
        }
        {
            let dst = app.wb.sheet_mut(1);
            dst.set(0, 0, num(100.0));
            dst.set(1, 0, num(999.0)); // filter-hidden row
            dst.set(2, 0, num(300.0));
            dst.hidden_rows.insert(1);
        }

        // Copy full unfiltered column A on sheet 0.
        app.switch_sheet_view(0);
        app.sel = (0, 0);
        app.sel_end = (ROWS - 1, 0);
        app.clip_copy(false, &ctx);
        let stamp = app.clipboard.clip_stamp.clone();

        // Attempt whole-column paste (all, values-only, and direct `paste_full_columns`) onto filtered sheet 1.
        app.switch_sheet_view(1);
        app.sel = (0, 0);
        app.sel_end = (ROWS - 1, 0);
        app.wb.dirty = false;
        let gen0 = app.doc_gen;
        let undo0 = app.undo.depth();

        app.clip_paste(false, stamp.clone());
        assert!(app.status.contains("筛选") || app.status.contains("filter"), "{}", app.status);
        assert_eq!(app.wb.sheet(1).value(0, 0), Value::Number(100.0));
        assert_eq!(app.wb.sheet(1).value(1, 0), Value::Number(999.0), "hidden row MUST stay untouched");
        assert_eq!(app.wb.sheet(1).value(2, 0), Value::Number(300.0));
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, gen0);
        assert_eq!(app.undo.depth(), undo0);

        app.clip_paste(true, stamp.clone());
        assert!(app.status.contains("筛选") || app.status.contains("filter"), "{}", app.status);
        assert_eq!(app.wb.sheet(1).value(1, 0), Value::Number(999.0));
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, gen0);
        assert_eq!(app.undo.depth(), undo0);

        // Direct `paste_full_columns` guard must also reject without mutation.
        let src_book = app.wb.clone();
        app.paste_full_columns(&src_book, 0, 0, true);
        assert!(app.status.contains("筛选") || app.status.contains("filter"), "{}", app.status);
        assert_eq!(app.wb.sheet(1).value(1, 0), Value::Number(999.0));
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, gen0);
        assert_eq!(app.undo.depth(), undo0);

        // Paste Special (Formats) on whole column onto filtered dest also rejected cleanly.
        app.dialogs.cell_sheet.ps_kind = 3;
        app.paste_special_apply_text(&ctx, stamp);
        assert!(app.status.contains("筛选") || app.status.contains("filter"), "{}", app.status);
        assert_eq!(app.wb.sheet(1).value(1, 0), Value::Number(999.0));
        assert!(!app.wb.dirty);
        assert_eq!(app.undo.depth(), undo0);
    }
}
