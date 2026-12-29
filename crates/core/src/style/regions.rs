//! Resolve effective styles over one or several ranges without materializing a grid.
//! Callers select editable ranges according to their existing operation policy.
use crate::sync::{MAX_COLS as COLS, MAX_ROWS as ROWS};
use crate::{Sheet, Workbook};

/// Batch fast early-exit check across multiple selection rects: precomputes allowed edit ranges
/// and `row_styles` once across the selection bounding box instead of per rectangle.
pub fn rects_have_any_locked_with_ranges(
    wb: &Workbook,
    sheet: &Sheet,
    rects: &[(u32, u32, u32, u32)],
    allowed: impl Fn(&crate::protection::ProtectedRange) -> bool,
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
                    rem = crate::cf::subtract_rect(&rem, cut);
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
pub fn rect_has_any_locked_with_ranges(
    wb: &Workbook,
    sheet: &Sheet,
    rect: (u32, u32, u32, u32),
    allowed: impl Fn(&crate::protection::ProtectedRange) -> bool,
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
            remainder = crate::cf::subtract_rect(&remainder, cut);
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
pub fn rect_has_any_unlocked_with_ranges(
    wb: &Workbook,
    sheet: &Sheet,
    rect: (u32, u32, u32, u32),
    allowed: impl Fn(&crate::protection::ProtectedRange) -> bool,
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
            remainder = crate::cf::subtract_rect(&remainder, cut);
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
fn run_base_locked(sorted_rows: &[(u32, bool)], run_r1: u32, run_r2: u32, col_locked: bool) -> i64 {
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

/// Count locked styles before subtracting editable ranges. Explicit styles take precedence.
pub fn style_locked_count(wb: &Workbook, sheet: &Sheet, rect: (u32, u32, u32, u32)) -> u64 {
    let (r1, c1) = (
        rect.0.min(rect.2).min(ROWS - 1),
        rect.1.min(rect.3).min(COLS - 1),
    );
    let (r2, c2) = (
        rect.0.max(rect.2).min(ROWS - 1),
        rect.1.max(rect.3).min(COLS - 1),
    );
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
    sheet
        .styles
        .visit_rect_style_runs((r1, c1, r2, c2), |col, run_r1, run_r2, explicit| {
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
    let (r1, c1) = (
        rect.0.min(rect.2).min(ROWS - 1),
        rect.1.min(rect.3).min(COLS - 1),
    );
    let (r2, c2) = (
        rect.0.max(rect.2).min(ROWS - 1),
        rect.1.max(rect.3).min(COLS - 1),
    );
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
    sheet
        .styles
        .visit_rect_style_runs((r1, c1, r2, c2), |col, run_r1, run_r2, explicit| {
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
    let (r1, c1) = (
        rect.0.min(rect.2).min(ROWS - 1),
        rect.1.min(rect.3).min(COLS - 1),
    );
    let (r2, c2) = (
        rect.0.max(rect.2).min(ROWS - 1),
        rect.1.max(rect.3).min(COLS - 1),
    );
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
    sheet
        .styles
        .visit_rect_style_runs((r1, c1, r2, c2), |col, run_r1, run_r2, explicit| {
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
    let (r1, c1) = (
        rect.0.min(rect.2).min(ROWS - 1),
        rect.1.min(rect.3).min(COLS - 1),
    );
    let (r2, c2) = (
        rect.0.max(rect.2).min(ROWS - 1),
        rect.1.max(rect.3).min(COLS - 1),
    );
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
    sheet
        .styles
        .visit_rect_style_runs((r1, c1, r2, c2), |col, run_r1, run_r2, explicit| {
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
