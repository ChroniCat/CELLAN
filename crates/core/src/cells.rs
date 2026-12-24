//! 插入/删除单元格（下方右移 / 右侧右移 / 上移 / 左移）。
//!
//! 只在当前已用区域里挪格子：值、样式、批注、富文本、超链接一起走，
//! 合并区域整块在受影响列/行内时跟着挪。工作簿级操作使用
//! `structural::CellShift` 同步更新各工作表的公式引用和外部来源。

use crate::model::{CellRef, Sheet};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shift {
    /// 插入时向下、删除时向上
    Vertical,
    /// 插入时向右、删除时向左
    Horizontal,
}

fn used(sheet: &Sheet) -> Option<(u32, u32)> {
    let mut max_r: Option<u32> = None;
    let mut max_c: Option<u32> = None;
    let mut bump = |r: u32, c: u32| {
        max_r = Some(max_r.map_or(r, |m| m.max(r)));
        max_c = Some(max_c.map_or(c, |m| m.max(c)));
    };
    if let Some((_, _, r2, c2)) = sheet.used_bounds() {
        bump(r2, c2);
    }
    if let Some((r2, c2)) = sheet.styles.max_coords() {
        bump(r2, c2);
    }
    for k in sheet.notes.keys().chain(sheet.threads.keys()) {
        bump(k.row, k.col);
    }
    for &(r, c) in sheet.rich.keys() {
        bump(r, c);
    }
    for (&(r, c), link) in sheet.hyperlinks.iter() {
        bump(r.saturating_add(link.span.0), c.saturating_add(link.span.1));
    }
    for &(r, c) in sheet.ignored_errors.iter() {
        bump(r, c);
    }
    for sp in &sheet.sparklines {
        bump(sp.r, sp.c);
    }
    if let (Some(mr), Some(mc)) = (sheet.max_merge_row(), sheet.max_merge_col()) {
        bump(mr, mc);
    }
    max_r.zip(max_c)
}

fn shift_ray_metadata(
    sheet: &mut Sheet,
    ray: (u32, u32, u32, u32),
    map_coord: impl Fn(u32, u32) -> Option<(u32, u32)>,
) {
    let (r1, c1, r2, c2) = ray;
    if !sheet.declared_dynamic_formulas.is_empty() {
        sheet.declared_dynamic_formulas = sheet.declared_dynamic_formulas.iter().filter_map(|k| {
            if (r1..=r2).contains(&k.row) && (c1..=c2).contains(&k.col) {
                map_coord(k.row, k.col).map(|(r, c)| CellRef::new(r, c))
            } else { Some(*k) }
        }).collect();
    }
    if r1 > r2 || c1 > c2 {
        return;
    }

    if !sheet.notes.is_empty() {
        let keys: Vec<CellRef> = sheet
            .notes
            .keys()
            .filter(|k| k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2)
            .copied()
            .collect();
        if !keys.is_empty() {
            sheet.notes_dirty = true;
            let mut moved = Vec::with_capacity(keys.len());
            for k in keys {
                if let Some(mut note) = sheet.notes.remove(&k)
                    && let Some((nr, nc)) = map_coord(k.row, k.col)
                {
                    note.r = nr;
                    note.c = nc;
                    moved.push((CellRef::new(nr, nc), note));
                }
            }
            for (nk, note) in moved {
                sheet.notes.insert(nk, note);
            }
        }
    }

    if !sheet.threads.is_empty() {
        let keys: Vec<_> = sheet.threads.keys()
            .filter(|k| (r1..=r2).contains(&k.row) && (c1..=c2).contains(&k.col))
            .copied().collect();
        if !keys.is_empty() {
            sheet.threads_dirty = true;
            let mut moved = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(mut thread) = sheet.threads.remove(&key)
                    && let Some((r, c)) = map_coord(key.row, key.col)
                {
                    thread.r = r;
                    thread.c = c;
                    moved.push((CellRef::new(r, c), thread));
                }
            }
            sheet.threads.extend(moved);
        }
    }

    if !sheet.rich.is_empty() {
        let keys: Vec<(u32, u32)> = sheet
            .rich
            .keys()
            .filter(|&&(r, c)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
            .copied()
            .collect();
        if !keys.is_empty() {
            sheet.rich_dirty = true;
            let mut moved = Vec::with_capacity(keys.len());
            for pos in keys {
                if let Some(runs) = sheet.rich.remove(&pos)
                    && let Some(dest) = map_coord(pos.0, pos.1)
                {
                    moved.push((dest, runs));
                }
            }
            for (dest, runs) in moved {
                sheet.rich.insert(dest, runs);
            }
        }
    }

    if !sheet.hyperlinks.is_empty() {
        let keys: Vec<(u32, u32)> = sheet
            .hyperlinks
            .keys()
            .filter(|&&(r, c)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
            .copied()
            .collect();
        if !keys.is_empty() {
            sheet.hyperlinks_dirty = true;
            let mut moved = Vec::with_capacity(keys.len());
            for pos in keys {
                if let Some(link) = sheet.hyperlinks.remove(&pos)
                    && let Some(dest) = map_coord(pos.0, pos.1)
                {
                    moved.push((dest, link));
                }
            }
            for (dest, link) in moved {
                sheet.hyperlinks.insert(dest, link);
            }
        }
    }

    if !sheet.ignored_errors.is_empty() {
        let keys: Vec<(u32, u32)> = sheet
            .ignored_errors
            .iter()
            .filter(|&&(r, c)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
            .copied()
            .collect();
        if !keys.is_empty() {
            sheet.ignored_errors_dirty = true;
            let mut moved = Vec::with_capacity(keys.len());
            for pos in keys {
                if sheet.ignored_errors.remove_if_present(&pos)
                    && let Some(dest) = map_coord(pos.0, pos.1)
                {
                    moved.push(dest);
                }
            }
            for dest in moved {
                sheet.ignored_errors.insert(dest);
            }
        }
    }

    if !sheet.sparklines.is_empty() {
        let mut changed = false;
        let old = std::mem::take(&mut sheet.sparklines);
        let mut next = Vec::with_capacity(old.len());
        for mut sp in old {
            if sp.r >= r1 && sp.r <= r2 && sp.c >= c1 && sp.c <= c2 {
                if let Some((nr, nc)) = map_coord(sp.r, sp.c) {
                    if (nr, nc) != (sp.r, sp.c) {
                        sp.r = nr;
                        sp.c = nc;
                        changed = true;
                    }
                    next.push(sp);
                } else {
                    changed = true;
                }
            } else {
                next.push(sp);
            }
        }
        sheet.sparklines = next;
        sheet.sparklines_dirty |= changed;
    }
}

fn shift_sparse_ray(
    sheet: &mut Sheet,
    ray: (u32, u32, u32, u32),
    map_coord: impl Fn(u32, u32) -> Option<(u32, u32)>,
) {
    let (r1, c1, r2, c2) = ray;
    if r1 > r2 || c1 > c2 {
        return;
    }
    let cells: Vec<(CellRef, crate::model::Cell)> = sheet
        .iter_rect_views(ray)
        .map(|(k, c)| (k, c.to_cell()))
        .collect();
    // Ordinary cell writes invalidate rich text. Keep runs with their old
    // coordinates until the metadata pass remaps them along with the cells.
    let rich = std::mem::take(&mut sheet.rich);
    let declarations = std::mem::take(&mut sheet.declared_dynamic_formulas);
    for (k, _) in &cells {
        sheet.remove(k.row, k.col);
    }
    for (k, cell) in cells {
        if let Some((nr, nc)) = map_coord(k.row, k.col) {
            sheet.set(nr, nc, cell);
        }
    }

    sheet.rich = rich;
    sheet.declared_dynamic_formulas = declarations;
    let styles: Vec<(CellRef, u16)> = sheet.styles.iter_rect(ray).collect();
    if !styles.is_empty() {
        for &(k, _) in &styles {
            if sheet.styles.remove(&k).is_some() {
                sheet.style_edits.insert(k);
            }
        }
        sheet.styles_dirty = true;
        for (k, st) in styles {
            if let Some((nr, nc)) = map_coord(k.row, k.col) {
                sheet.set_style(nr, nc, st);
            }
        }
    }

    shift_ray_metadata(sheet, ray, map_coord);
}

/// 在 rect 覆盖的列/行里插入 n 格
pub fn insert(sheet: &mut Sheet, rect: (u32, u32, u32, u32), shift: Shift, n: u32) {
    try_insert(sheet, rect, shift, n);
}

fn in_grid(rect: (u32, u32, u32, u32), shift: Shift, n: u32) -> bool {
    let (r1, c1, r2, c2) = rect;
    r1 <= r2 && c1 <= c2 && r2 < crate::sync::MAX_ROWS && c2 < crate::sync::MAX_COLS
        && n > 0 && n <= match shift {
            Shift::Vertical => crate::sync::MAX_ROWS - r1,
            Shift::Horizontal => crate::sync::MAX_COLS - c1,
        }
}

/// Only cells in the last n rows/columns of the selected band can leave the grid.
pub(crate) fn insert_would_overflow(sheet: &Sheet, rect: (u32, u32, u32, u32), shift: Shift, n: u32) -> bool {
    if !in_grid(rect, shift, n) { return true; }
    let (r1, c1, r2, c2) = rect;
    let tail = match shift {
        Shift::Vertical => ((crate::sync::MAX_ROWS - n).max(r1), c1, crate::sync::MAX_ROWS - 1, c2),
        Shift::Horizontal => (r1, (crate::sync::MAX_COLS - n).max(c1), r2, crate::sync::MAX_COLS - 1),
    };
    let inside = |r, c| (tail.0..=tail.2).contains(&r) && (tail.1..=tail.3).contains(&c);
    let mut style_overflow = false;
    sheet.styles.visit_rect_style_runs(tail, |col, run_r1, run_r2, sid| {
        let check_row_vs_source_col = |dst_r1: u32, dst_r2: u32, src_r1: u32, src_col: u32| -> bool {
            let mut off = 0u32;
            let total = dst_r2 - dst_r1 + 1;
            while off < total {
                let sr = src_r1 + off;
                let dr = dst_r1 + off;
                let sp = sr / crate::store::PAGE_ROWS;
                let s_off = sr % crate::store::PAGE_ROWS;
                let chunk = (crate::store::PAGE_ROWS - s_off).min(total - off);
                match sheet.styles.page_col(sp, src_col).map(|s| s.as_ref()) {
                    Some(crate::store::StyleColumn::Uniform(psid)) => {
                        if *psid != sid {
                            return true;
                        }
                    }
                    None => {
                        if !sheet.is_axis_default_uniform(dr, dr + chunk - 1, col, sid) {
                            return true;
                        }
                    }
                    Some(sparse) => {
                        for i in 0..chunk {
                            let after_sid = sparse.get(s_off + i).copied().unwrap_or_else(|| {
                                sheet
                                    .row_styles
                                    .get(&(dr + i))
                                    .or_else(|| sheet.col_styles.get(&col))
                                    .copied()
                                    .unwrap_or(0)
                            });
                            if after_sid != sid {
                                return true;
                            }
                        }
                    }
                }
                off += chunk;
            }
            false
        };
        let overflowed = match shift {
            Shift::Horizontal => match col.checked_sub(n).filter(|&pc| pc >= c1) {
                Some(pc) => check_row_vs_source_col(run_r1, run_r2, run_r1, pc),
                None => !sheet.is_axis_default_uniform(run_r1, run_r2, col, sid),
            },
            Shift::Vertical => {
                let shift_start = r1.saturating_add(n);
                let mut hit = false;
                if run_r1 < shift_start {
                    let b_hi = run_r2.min(shift_start - 1);
                    hit |= !sheet.is_axis_default_uniform(run_r1, b_hi, col, sid);
                }
                if !hit && run_r2 >= shift_start {
                    let s_lo = run_r1.max(shift_start);
                    hit |= check_row_vs_source_col(s_lo, run_r2, s_lo - n, col);
                }
                hit
            }
        };
        if overflowed {
            style_overflow = true;
            std::ops::ControlFlow::Break(())
        } else {
            std::ops::ControlFlow::Continue(())
        }
    });
    sheet.iter_rect_views(tail).next().is_some()
        || style_overflow
        || sheet.notes.keys().chain(sheet.threads.keys()).any(|k| inside(k.row, k.col))
        || sheet.rich.keys().any(|&(r, c)| inside(r, c))
        || sheet.ignored_errors.iter().any(|&(r, c)| inside(r, c))
        || sheet.sparklines.iter().any(|sp| inside(sp.r, sp.c))
        || sheet.hyperlinks.iter().any(|(&(r, c), link)| {
            let er = r.saturating_add(link.span.0);
            let ec = c.saturating_add(link.span.1);
            match shift {
                Shift::Vertical => r >= r1 && c1 <= c && ec <= c2 && er >= tail.0,
                Shift::Horizontal => c >= c1 && r1 <= r && er <= r2 && ec >= tail.1,
            }
        })
        || sheet.merges.iter().any(|&(mr1, mc1, mr2, mc2)| match shift {
            Shift::Vertical => mr1 >= r1 && c1 <= mc1 && mc2 <= c2 && mr2 >= tail.0,
            Shift::Horizontal => mc1 >= c1 && r1 <= mr1 && mr2 <= r2 && mc2 >= tail.1,
        })
}

fn push_unique_rect(out: &mut Vec<(u32, u32, u32, u32)>, rect: (u32, u32, u32, u32)) {
    if !out.contains(&rect) {
        out.push(rect);
    }
}

fn map_band_span(lo: u32, hi: u32, at: u32, n: u32, delete: bool, limit: u32) -> Option<(u32, u32)> {
    if !delete {
        let a = if lo >= at {
            lo.checked_add(n).filter(|&v| v <= limit)?
        } else {
            lo
        };
        let b = if hi >= at {
            hi.saturating_add(n).min(limit)
        } else {
            hi
        };
        return (a <= b).then_some((a, b));
    }
    let del_end = at.saturating_add(n);
    let a = if lo < at {
        lo
    } else if lo < del_end {
        at
    } else {
        lo - n
    };
    let b = if hi < at {
        hi
    } else if hi < del_end {
        at.checked_sub(1)?
    } else {
        hi - n
    };
    (a <= b).then_some((a, b))
}

pub(crate) fn shift_band_rule_ranges(
    ranges: &mut Vec<(u32, u32, u32, u32)>,
    rect: (u32, u32, u32, u32),
    shift: Shift,
    n: u32,
    delete: bool,
) -> bool {
    let (sr1, sc1, sr2, sc2) = rect;
    let mut out = Vec::with_capacity(ranges.len());
    let mut changed = false;
    for &(raw_r1, raw_c1, raw_r2, raw_c2) in ranges.iter() {
        let (r1, c1, r2, c2) = (
            raw_r1.min(raw_r2),
            raw_c1.min(raw_c2),
            raw_r1.max(raw_r2),
            raw_c1.max(raw_c2),
        );
        match shift {
            Shift::Vertical => {
                let limit = crate::sync::MAX_ROWS - 1;
                if c2 < sc1 || c1 > sc2 || (r1 == 0 && r2 == limit) {
                    push_unique_rect(&mut out, (r1, c1, r2, c2));
                    continue;
                }
                let mapped = map_band_span(r1, r2, sr1, n, delete, limit);
                if mapped == Some((r1, r2)) {
                    push_unique_rect(&mut out, (r1, c1, r2, c2));
                    continue;
                }
                changed = true;
                if c1 < sc1 {
                    push_unique_rect(&mut out, (r1, c1, r2, sc1 - 1));
                }
                if let Some((nr1, nr2)) = mapped {
                    push_unique_rect(&mut out, (nr1, c1.max(sc1), nr2, c2.min(sc2)));
                }
                if c2 > sc2 {
                    push_unique_rect(&mut out, (r1, sc2 + 1, r2, c2));
                }
            }
            Shift::Horizontal => {
                let limit = crate::sync::MAX_COLS - 1;
                if r2 < sr1 || r1 > sr2 || (c1 == 0 && c2 == limit) {
                    push_unique_rect(&mut out, (r1, c1, r2, c2));
                    continue;
                }
                let mapped = map_band_span(c1, c2, sc1, n, delete, limit);
                if mapped == Some((c1, c2)) {
                    push_unique_rect(&mut out, (r1, c1, r2, c2));
                    continue;
                }
                changed = true;
                if r1 < sr1 {
                    push_unique_rect(&mut out, (r1, c1, sr1 - 1, c2));
                }
                if let Some((nc1, nc2)) = mapped {
                    push_unique_rect(&mut out, (r1.max(sr1), nc1, r2.min(sr2), nc2));
                }
                if r2 > sr2 {
                    push_unique_rect(&mut out, (sr2 + 1, c1, r2, c2));
                }
            }
        }
    }
    if changed || out != *ranges {
        *ranges = out;
        true
    } else {
        false
    }
}

fn inv_band_shift_cell(
    rect: (u32, u32, u32, u32),
    shift: Shift,
    n: u32,
    delete: bool,
    row: u32,
    col: u32,
) -> Option<(u32, u32)> {
    let (sr1, sc1, sr2, sc2) = rect;
    match shift {
        Shift::Vertical => {
            if col < sc1 || col > sc2 {
                return Some((row, col));
            }
            let nr = if delete {
                if row < sr1 {
                    row
                } else {
                    row.checked_add(n).filter(|&v| v < crate::sync::MAX_ROWS)?
                }
            } else if row < sr1 {
                row
            } else if row < sr1.saturating_add(n) {
                return None;
            } else {
                row - n
            };
            Some((nr, col))
        }
        Shift::Horizontal => {
            if row < sr1 || row > sr2 {
                return Some((row, col));
            }
            let nc = if delete {
                if col < sc1 {
                    col
                } else {
                    col.checked_add(n).filter(|&v| v < crate::sync::MAX_COLS)?
                }
            } else if col < sc1 {
                col
            } else if col < sc1.saturating_add(n) {
                return None;
            } else {
                col - n
            };
            Some((row, nc))
        }
    }
}

fn shift_band_cf_dv(
    sheet: &mut Sheet,
    rect: (u32, u32, u32, u32),
    shift: Shift,
    n: u32,
    delete: bool,
    rebase_pre: bool,
) -> bool {
    let own_name = sheet.name.clone();
    let mut any_changed = false;
    if !sheet.cf.blocks.is_empty() {
        let mut cf_changed = false;
        for block in &mut sheet.cf.blocks {
            let old_anchor = crate::transform::ranges_anchor(&block.ranges);
            cf_changed |= shift_band_rule_ranges(&mut block.ranges, rect, shift, n, delete);
            if rebase_pre
                && let (Some((or, oc)), Some((nr, nc))) =
                    (old_anchor, crate::transform::ranges_anchor(&block.ranges))
                && let Some((pr, pc)) = inv_band_shift_cell(rect, shift, n, delete, nr, nc)
            {
                let (dr, dc) = (i64::from(pr) - i64::from(or), i64::from(pc) - i64::from(oc));
                cf_changed |= crate::transform::translate_cf_block_rules(block, dr, dc, &own_name);
            }
        }
        let before = sheet.cf.blocks.len();
        sheet.cf.blocks.retain(|b| !b.ranges.is_empty());
        cf_changed |= sheet.cf.blocks.len() != before;
        sheet.cf_dirty |= cf_changed;
        any_changed |= cf_changed;
    }
    if !sheet.dv.is_empty() {
        let mut dv_changed = false;
        for rule in &mut sheet.dv {
            let old_anchor = crate::transform::ranges_anchor(&rule.ranges);
            dv_changed |= shift_band_rule_ranges(&mut rule.ranges, rect, shift, n, delete);
            if rebase_pre
                && let (Some((or, oc)), Some((nr, nc))) =
                    (old_anchor, crate::transform::ranges_anchor(&rule.ranges))
                && let Some((pr, pc)) = inv_band_shift_cell(rect, shift, n, delete, nr, nc)
            {
                let (dr, dc) = (i64::from(pr) - i64::from(or), i64::from(pc) - i64::from(oc));
                dv_changed |= crate::transform::translate_dv_formulas(rule, dr, dc, &own_name);
            }
        }
        let before = sheet.dv.len();
        sheet.dv.retain(|r| !r.ranges.is_empty());
        dv_changed |= sheet.dv.len() != before;
        sheet.dv_dirty |= dv_changed;
        any_changed |= dv_changed;
    }
    any_changed
}

fn shift_band_map_rule_ranges(
    ranges: &mut Vec<(u32, u32, u32, u32)>,
    map: &crate::band_delete::BandMap,
) -> bool {
    let (bc1, bc2) = map.cols();
    let limit = crate::sync::MAX_ROWS - 1;
    let mut out = Vec::with_capacity(ranges.len());
    let mut changed = false;
    for &(raw_r1, raw_c1, raw_r2, raw_c2) in ranges.iter() {
        let (r1, c1, r2, c2) = (
            raw_r1.min(raw_r2),
            raw_c1.min(raw_c2),
            raw_r1.max(raw_r2),
            raw_c1.max(raw_c2),
        );
        if c2 < bc1 || c1 > bc2 || (r1 == 0 && r2 == limit) {
            push_unique_rect(&mut out, (r1, c1, r2, c2));
            continue;
        }
        let mapped = if map.is_restore() {
            map.map_row(r1)
                .map(|a| (a, map.map_row(r2).unwrap_or(limit)))
        } else {
            map.map_rows(r1, r2)
        };
        if mapped == Some((r1, r2)) {
            push_unique_rect(&mut out, (r1, c1, r2, c2));
            continue;
        }
        changed = true;
        if c1 < bc1 {
            push_unique_rect(&mut out, (r1, c1, r2, bc1 - 1));
        }
        if let Some((nr1, nr2)) = mapped {
            push_unique_rect(&mut out, (nr1, c1.max(bc1), nr2, c2.min(bc2)));
        }
        if c2 > bc2 {
            push_unique_rect(&mut out, (r1, bc2 + 1, r2, c2));
        }
    }
    if changed || out != *ranges {
        *ranges = out;
        true
    } else {
        false
    }
}

fn shift_band_map_cf_dv(sheet: &mut Sheet, map: &crate::band_delete::BandMap) -> bool {
    let own_name = sheet.name.clone();
    let mut any_changed = false;
    if !sheet.cf.blocks.is_empty() {
        let mut cf_changed = false;
        for block in &mut sheet.cf.blocks {
            let old_anchor = crate::transform::ranges_anchor(&block.ranges);
            cf_changed |= shift_band_map_rule_ranges(&mut block.ranges, map);
            if let (Some((or, oc)), Some((nr, nc))) =
                (old_anchor, crate::transform::ranges_anchor(&block.ranges))
                && let Some((pr, pc)) = map.inv_coord(nr, nc)
            {
                let (dr, dc) = (i64::from(pr) - i64::from(or), i64::from(pc) - i64::from(oc));
                cf_changed |= crate::transform::translate_cf_block_rules(block, dr, dc, &own_name);
            }
        }
        let before = sheet.cf.blocks.len();
        sheet.cf.blocks.retain(|b| !b.ranges.is_empty());
        cf_changed |= sheet.cf.blocks.len() != before;
        sheet.cf_dirty |= cf_changed;
        any_changed |= cf_changed;
    }
    if !sheet.dv.is_empty() {
        let mut dv_changed = false;
        for rule in &mut sheet.dv {
            let old_anchor = crate::transform::ranges_anchor(&rule.ranges);
            dv_changed |= shift_band_map_rule_ranges(&mut rule.ranges, map);
            if let (Some((or, oc)), Some((nr, nc))) =
                (old_anchor, crate::transform::ranges_anchor(&rule.ranges))
                && let Some((pr, pc)) = map.inv_coord(nr, nc)
            {
                let (dr, dc) = (i64::from(pr) - i64::from(or), i64::from(pc) - i64::from(oc));
                dv_changed |= crate::transform::translate_dv_formulas(rule, dr, dc, &own_name);
            }
        }
        let before = sheet.dv.len();
        sheet.dv.retain(|r| !r.ranges.is_empty());
        dv_changed |= sheet.dv.len() != before;
        sheet.dv_dirty |= dv_changed;
        any_changed |= dv_changed;
    }
    any_changed
}

pub(crate) fn try_insert(sheet: &mut Sheet, rect: (u32, u32, u32, u32), shift: Shift, n: u32) -> bool {
    try_insert_with_rebase(sheet, rect, shift, n, false)
}

pub(crate) fn try_insert_with_rebase(
    sheet: &mut Sheet,
    rect: (u32, u32, u32, u32),
    shift: Shift,
    n: u32,
    rebase_pre: bool,
) -> bool {
    if insert_would_overflow(sheet, rect, shift, n) { return false; }
    let (r1, c1, r2, c2) = rect;
    let mut edited = false;
    if let Some((used_r2, used_c2)) = used(sheet) {
        match shift {
            Shift::Vertical => {
                if c1 <= used_c2 {
                    let c2_eff = c2.min(used_c2);
                    if used_r2 >= r1 {
                        sheet.shift_col_band_rows(c1, c2_eff, r1, n, false);
                        shift_ray_metadata(sheet, (r1, c1, used_r2, c2_eff), |r, c| {
                            r.checked_add(n)
                                .filter(|&nr| nr < crate::sync::MAX_ROWS)
                                .map(|nr| (nr, c))
                        });
                    }
                    let mut merges_changed = false;
                    for m in sheet.merges.iter_mut() {
                        if m.0 >= r1 && m.1 >= c1 && m.3 <= c2 {
                            m.0 += n;
                            m.2 += n;
                            merges_changed = true;
                        }
                    }
                    if merges_changed {
                        sheet.merges_dirty = true;
                    }
                    edited = true;
                }
            }
            Shift::Horizontal => {
                if r1 <= used_r2 {
                    let r2_eff = r2.min(used_r2);
                    if used_c2 >= c1 {
                        shift_sparse_ray(sheet, (r1, c1, r2_eff, used_c2), |r, c| {
                            c.checked_add(n)
                                .filter(|&nc| nc < crate::sync::MAX_COLS)
                                .map(|nc| (r, nc))
                        });
                    }
                    let mut merges_changed = false;
                    for m in sheet.merges.iter_mut() {
                        if m.0 >= r1 && m.2 <= r2 && m.1 >= c1 {
                            m.1 += n;
                            m.3 += n;
                            merges_changed = true;
                        }
                    }
                    if merges_changed {
                        sheet.merges_dirty = true;
                    }
                    edited = true;
                }
            }
        }
    }
    edited |= shift_band_cf_dv(sheet, rect, shift, n, false, rebase_pre);
    if edited {
        sheet.edited = true;
    }
    true
}

/// 按 `map` 一次搬动列带内的全部行，被删的行随之消失。
pub(crate) fn move_band_rows(sheet: &mut Sheet, map: &crate::band_delete::BandMap) {
    let (c1, c2) = map.cols();
    let top = map.min_row();
    let mut edited = false;
    if let Some((used_r2, used_c2)) = used(sheet)
        && c1 <= used_c2
        && top <= used_r2
    {
        let c2_eff = c2.min(used_c2);
        sheet.remap_col_band_rows(c1, c2_eff, top, |r| map.map_row(r));
        shift_ray_metadata(sheet, (top, c1, used_r2, c2_eff), |r, c| map.map_coord(r, c));
        let before_len = sheet.merges.len();
        let mut merges_changed = false;
        sheet.merges.retain_mut(|m| {
            let Some(next) = map.map_merge(*m) else {
                return false;
            };
            merges_changed |= next != *m;
            *m = next;
            true
        });
        sheet.merges_dirty |= merges_changed || sheet.merges.len() != before_len;
        edited = true;
    }
    edited |= shift_band_map_cf_dv(sheet, map);
    if edited {
        sheet.edited = true;
    }
}

/// 删除 rect 里的 n 格：Vertical=下方上移，Horizontal=右侧左移
pub fn delete(sheet: &mut Sheet, rect: (u32, u32, u32, u32), shift: Shift, n: u32) {
    delete_with_rebase(sheet, rect, shift, n, false);
}

pub(crate) fn delete_with_rebase(
    sheet: &mut Sheet,
    rect: (u32, u32, u32, u32),
    shift: Shift,
    n: u32,
    rebase_pre: bool,
) {
    if !in_grid(rect, shift, n) {
        return;
    }
    let (r1, c1, r2, c2) = rect;
    let mut edited = false;
    if let Some((used_r2, used_c2)) = used(sheet) {
        match shift {
            Shift::Vertical => {
                if c1 <= used_c2 && r1 <= used_r2 {
                    let c2_eff = c2.min(used_c2);
                    sheet.shift_col_band_rows(c1, c2_eff, r1, n, true);
                    shift_ray_metadata(sheet, (r1, c1, used_r2, c2_eff), |r, c| {
                        (r >= r1 + n).then(|| (r - n, c))
                    });
                    let before_len = sheet.merges.len();
                    let mut merges_changed = false;
                    sheet.merges.retain_mut(|m| {
                        if m.1 >= c1 && m.3 <= c2 {
                            if m.0 >= r1 && m.2 < r1 + n {
                                return false;
                            }
                            if m.0 >= r1 + n {
                                m.0 -= n;
                                m.2 -= n;
                                merges_changed = true;
                            }
                        }
                        true
                    });
                    if merges_changed || sheet.merges.len() != before_len {
                        sheet.merges_dirty = true;
                    }
                    edited = true;
                }
            }
            Shift::Horizontal => {
                if r1 <= used_r2 && c1 <= used_c2 {
                    let r2_eff = r2.min(used_r2);
                    shift_sparse_ray(sheet, (r1, c1, r2_eff, used_c2), |r, c| {
                        (c >= c1 + n).then(|| (r, c - n))
                    });
                    let before_len = sheet.merges.len();
                    let mut merges_changed = false;
                    sheet.merges.retain_mut(|m| {
                        if m.0 >= r1 && m.2 <= r2 {
                            if m.1 >= c1 && m.3 < c1 + n {
                                return false;
                            }
                            if m.1 >= c1 + n {
                                m.1 -= n;
                                m.3 -= n;
                                merges_changed = true;
                            }
                        }
                        true
                    });
                    if merges_changed || sheet.merges.len() != before_len {
                        sheet.merges_dirty = true;
                    }
                    edited = true;
                }
            }
        }
    }
    edited |= shift_band_cf_dv(sheet, rect, shift, n, true, rebase_pre);
    if edited {
        sheet.edited = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, Value};

    #[test]
    fn insert_down_moves_values_and_styles() {
        let mut sh = Sheet::new("t");
        for r in 0..3u32 {
            sh.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        }
        sh.set_style(2, 0, 7);
        insert(&mut sh, (1, 0, 1, 0), Shift::Vertical, 1);
        assert_eq!(sh.value(0, 0), Value::Number(0.0));
        assert_eq!(sh.value(1, 0), Value::Empty, "插入空白带");
        assert_eq!(sh.value(2, 0), Value::Number(1.0));
        assert_eq!(sh.value(3, 0), Value::Number(2.0));
        assert_eq!(sh.style_of(3, 0), 7, "样式跟着走");
    }

    #[test]
    fn delete_up_pulls_cells() {
        let mut sh = Sheet::new("t");
        for r in 0..3u32 {
            sh.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        }
        delete(&mut sh, (0, 0, 0, 0), Shift::Vertical, 1);
        assert_eq!(sh.value(0, 0), Value::Number(1.0));
        assert_eq!(sh.value(1, 0), Value::Number(2.0));
        assert_eq!(sh.value(2, 0), Value::Empty);
    }

    #[test]
    fn insert_right_shifts_row() {
        let mut sh = Sheet::new("t");
        for c in 0..3u32 {
            sh.set(0, c, Cell { value: Value::Number(c as f64), formula: None });
        }
        insert(&mut sh, (0, 1, 0, 1), Shift::Horizontal, 1);
        assert_eq!(sh.value(0, 1), Value::Empty);
        assert_eq!(sh.value(0, 2), Value::Number(1.0));
        assert_eq!(sh.value(0, 3), Value::Number(2.0));
    }

    #[test]
    fn insert_and_delete_preserve_notes_on_empty_cells_and_sync_coords() {
        let mut sh = Sheet::new("t");
        sh.notes.insert(
            CellRef::new(1, 0),
            crate::notes::Note {
                r: 1,
                c: 0,
                text: "空单元格批注".into(),
                author: "测试员".into(),
            },
        );
        sh.notes_dirty = false;

        insert(&mut sh, (1, 0, 1, 0), Shift::Vertical, 2);
        assert!(!sh.notes.contains_key(&CellRef::new(1, 0)));
        let moved = sh.notes.get(&CellRef::new(3, 0)).expect("空单元格上的批注必须随插入下移");
        assert_eq!((moved.r, moved.c), (3, 0), "Note 内部坐标必须同步更新");
        assert!(sh.notes_dirty);

        sh.notes_dirty = false;
        delete(&mut sh, (1, 0, 1, 0), Shift::Vertical, 2);
        let back = sh.notes.get(&CellRef::new(1, 0)).expect("删除空白带后批注应上移归位");
        assert_eq!((back.r, back.c), (1, 0));
        assert!(!sh.notes.contains_key(&CellRef::new(3, 0)));
        assert!(sh.notes_dirty);

        // 直接删除含批注的空格（下方为空格时）：旧批注必须清除干净，不得残留
        sh.notes_dirty = false;
        delete(&mut sh, (1, 0, 1, 0), Shift::Vertical, 1);
        assert!(sh.notes.is_empty(), "删除含批注单元格后批注不得残留");
        assert!(sh.notes_dirty);
    }

    #[test]
    fn cell_shift_rejects_grid_overflow_only_in_the_moving_band() {
        use crate::structural::CellShift;
        for direction in [Shift::Vertical, Shift::Horizontal] {
            let mut wb = crate::Workbook::new_blank();
            let (rect, last, near, adjacent, merge) = match direction {
                Shift::Vertical => {
                    let end = crate::sync::MAX_ROWS - 1;
                    ((1, 1, 2, 1), (end, 1), (end - 2, 1), (end, 2), (end - 2, 1, end - 1, 1))
                }
                Shift::Horizontal => {
                    let end = crate::sync::MAX_COLS - 1;
                    ((1, 1, 1, 2), (1, end), (1, end - 2), (2, end), (1, end - 2, 1, end - 1))
                }
            };
            let op = CellShift::new(rect, direction, true);
            let marker = Cell { value: Value::Number(7.0), formula: None };
            wb.sheet_mut(0).set(adjacent.0, adjacent.1, marker.clone());
            wb.sheet_mut(0).set(near.0, near.1, marker.clone());
            assert!(!op.would_overflow(wb.sheet(0)));
            wb.sheet_mut(0).merges.push(merge);
            assert!(op.would_overflow(wb.sheet(0)));
            wb.sheet_mut(0).merges.clear();
            wb.sheet_mut(0).set_style(last.0, last.1, 7);
            let revision = wb.sheet(0).coordinate_revision();
            assert!(!op.apply(&mut wb, 0));
            assert_eq!(wb.sheet(0).coordinate_revision(), revision);
            assert_eq!(wb.sheet(0).value(near.0, near.1), marker.value);
            wb.sheet_mut(0).set_style(last.0, last.1, 0);
            assert!(op.apply(&mut wb, 0));
            assert_eq!(wb.sheet(0).value(last.0, last.1), marker.value);
            assert_eq!(wb.sheet(0).value(adjacent.0, adjacent.1), marker.value);
            assert!(op.would_overflow(wb.sheet(0)));
            assert!(!op.apply(&mut wb, 0));
        }
    }

    #[test]
    fn cell_shift_uses_the_selection_size_for_data_and_foreign_references() {
        use crate::structural::CellShift;
        let mut wb = crate::Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets.push(Sheet::new("Summary"));
        wb.sheet_mut(0).set(3, 3, Cell { value: Value::Number(5.), formula: None });
        wb.sheet_mut(1).set(0, 0, Cell {
            value: Value::Empty, formula: Some("Data!D4+Data!A1".into()),
        });
        for (direction, dest, formula) in [
            (Shift::Vertical, (5, 3), "Data!D6+Data!A1"),
            (Shift::Horizontal, (3, 6), "Data!G4+Data!A1"),
        ] {
            let rect = (2, 1, 3, 3);
            assert!(CellShift::new(rect, direction, true).apply(&mut wb, 0));
            assert_eq!(wb.sheet(0).value(dest.0, dest.1), Value::Number(5.));
            assert_eq!(wb.sheet(1).formula_of(0, 0), Some(formula));
            assert!(CellShift::new(rect, direction, false).apply(&mut wb, 0));
            assert_eq!(wb.sheet(0).value(3, 3), Value::Number(5.));
            assert_eq!(wb.sheet(1).formula_of(0, 0), Some("Data!D4+Data!A1"));
        }
    }

    #[test]
    fn cell_shift_moves_and_deletes_thread_only_cells_with_their_coordinates() {
        use crate::notes::{ThreadEntry, ThreadedComment};
        use crate::structural::CellShift;
        for direction in [Shift::Vertical, Shift::Horizontal] {
            let mut wb = crate::Workbook::new_blank();
            let start = CellRef::new(4, 4);
            let original = ThreadedComment {
                r: start.row, c: start.col, resolved: true,
                entries: vec![ThreadEntry {
                    id: "thread-id".into(), author: "A".into(), timestamp: "2026-11-27".into(), text: "reply".into(),
                }],
            };
            wb.sheet_mut(0).threads.insert(start, original.clone());
            let rect = (1, 1, 4, 4);
            assert!(CellShift::new(rect, direction, true).apply(&mut wb, 0));
            let dest = match direction { Shift::Vertical => CellRef::new(8, 4), Shift::Horizontal => CellRef::new(4, 8) };
            let thread = &wb.sheet(0).threads[&dest];
            assert_eq!((thread.r, thread.c), (dest.row, dest.col));
            assert_eq!(thread.entries, original.entries);
            assert!(thread.resolved && wb.sheet(0).threads_dirty);
            assert!(!wb.sheet(0).threads.contains_key(&start));
            wb.sheet_mut(0).threads_dirty = false;
            assert!(CellShift::new(rect, direction, false).apply(&mut wb, 0));
            assert_eq!(wb.sheet(0).threads[&start], original);
            assert!(wb.sheet(0).threads_dirty);
            wb.sheet_mut(0).threads_dirty = false;
            assert!(CellShift::new(rect, direction, false).apply(&mut wb, 0));
            assert!(wb.sheet(0).threads.is_empty() && wb.sheet(0).threads_dirty);
        }
    }
}
