//! Paste content and format permissions are independent. Only a protected
//! destination without FormatCells needs an extra pass over the planned styles.

use super::LastPasteState;
use sheetcore::style::StyleTable;
use sheetcore::transfer::{AttributeTransferMode as Mode, CellTransferPlan, MappedRows};
use sheetcore::{Cell, Sheet};

pub(crate) fn projected_style(styles: &mut StyleTable, mode: Mode, old: u16, source: u16) -> u16 {
    match mode {
        Mode::CopyNumberFormatOnly => {
            let mut style = styles.get(old).clone();
            style.format = styles.get(source).format.clone();
            styles.intern_derived(old, style)
        }
        Mode::CopyWithoutBorders => {
            let mut style = styles.get(source).clone();
            style.clear_borders();
            styles.intern_derived(source, style)
        }
        Mode::Preserve => old,
        _ => source,
    }
}

pub(super) fn matrix_changes(
    sheet: &Sheet,
    styles: &StyleTable,
    matrix: &[Vec<(Cell, u16)>],
    rows: &MappedRows,
    left: u32,
    mode: Mode,
    skip_blanks: bool,
) -> bool {
    let mut preview = styles.clone();
    matrix.iter().enumerate().any(|(i, row)| {
        let r = rows.at(i as u32);
        row.iter().enumerate().any(|(j, (cell, sid))| {
            if skip_blanks && cell.is_blank() {
                return false;
            }
            let old = sheet.style_of(r, left + j as u32);
            let new = projected_style(&mut preview, mode, old, *sid);
            !preview.same_except_protection(old, new)
        })
    })
}

pub(super) fn option_changes(
    sheet: &Sheet,
    styles: &StyleTable,
    lp: &LastPasteState,
    rows: &MappedRows,
    size: (u32, u32),
    mode: u8,
) -> bool {
    let mut preview = styles.clone();
    let mut original: std::collections::HashMap<_, _> = lp
        .before
        .iter()
        .map(|&(r, c, _, sid)| ((r, c), sid))
        .collect();
    let style = match mode {
        // 纯文本没有来源格式；识别出的数字格式和手动输入一样，只需要内容权限。
        _ if lp.text.plain && mode != 3 => Mode::Preserve,
        1 | 2 | 9 => Mode::Preserve,
        5 => Mode::CopyNumberFormatOnly,
        7 => Mode::CopyWithoutBorders,
        _ => Mode::Copy,
    };
    for i in 0..size.0 {
        for j in 0..size.1 {
            let (r, c) = (rows.at(i), lp.rect.1 + j);
            let current = sheet.style_of(r, c);
            let old = original.remove(&(r, c)).unwrap_or(current);
            let (y, x) = if mode == 4 { (j, i) } else { (i, j) };
            let sid = lp
                .cells
                .get(y as usize)
                .and_then(|row| row.get(x as usize))
                .map_or(0, |cell| cell.1);
            let new = projected_style(&mut preview, style, old, sid);
            if !preview.same_except_protection(current, new) {
                return true;
            }
        }
    }
    original
        .into_iter()
        .any(|((r, c), sid)| !styles.same_except_protection(sheet.style_of(r, c), sid))
}

/// One representative id per style for comparing formats on a protected sheet, whose cells
/// keep their own locked and hidden flags whatever is pasted.
pub(super) fn ids_ignoring_protection(styles: &StyleTable) -> Vec<u16> {
    let mut table = styles.clone();
    (0..styles.len() as u16)
        .map(|id| {
            let mut style = styles.get(id).clone();
            if style.locked && !style.hidden {
                return id;
            }
            (style.locked, style.hidden) = (true, false);
            table.intern_with_quote(style, styles.quote_of(id))
        })
        .collect()
}

/// Count differences against an incoming row/column style grid before
/// applying individual source overrides. None means that clearing the cell
/// exposes the destination's inherited style. Keep work proportional to the
/// number of columns, styled rows and explicit cells, even on a full sheet.
pub(super) fn inherited_changes(
    dest: &Sheet,
    plan: &CellTransferPlan,
    columns: &[Option<u16>],
    rows: &std::collections::HashMap<u32, u16>,
    canon: impl Fn(u16) -> u16,
) -> u64 {
    use std::collections::HashMap;
    let width = u64::from(plan.dest_width());
    let left = plan.dst_col;
    let mut incoming = HashMap::<u16, u64>::new();
    let mut existing = HashMap::<u16, u64>::new();
    let mut copied = 0u64;
    let mut ordinary_changes = 0u64;
    for (j, &sid) in columns.iter().enumerate() {
        let old = dest
            .col_styles
            .get(&(left + j as u32))
            .copied()
            .map_or_else(|| canon(0), &canon);
        *existing.entry(old).or_default() += 1;
        if let Some(sid) = sid {
            *incoming.entry(sid).or_default() += 1;
            copied += 1;
            ordinary_changes += u64::from(sid != old);
        }
    }
    let mut remaining = u64::from(plan.dest_height());
    let mut count = 0u64;
    for (&r, &old) in &dest.row_styles {
        if !plan.dst_rows.contains(r) {
            continue;
        }
        let old = canon(old);
        remaining -= 1;
        count += match rows.get(&r) {
            Some(&sid) => {
                if old == sid {
                    0
                } else {
                    width
                }
            }
            None => copied - incoming.get(&old).copied().unwrap_or(0),
        };
    }
    for (&r, &sid) in rows {
        if !dest.row_styles.contains_key(&r) {
            remaining -= 1;
            count += width - existing.get(&sid).copied().unwrap_or(0);
        }
    }
    count += remaining * ordinary_changes;
    for (k, old) in dest.styles.iter_rect(plan.dest_bounding_rect().unwrap()) {
        if !plan.dst_rows.contains(k.row) {
            continue;
        }
        let inherited = dest
            .row_styles
            .get(&k.row)
            .or_else(|| dest.col_styles.get(&k.col))
            .copied()
            .map_or_else(|| canon(0), &canon);
        let sid = rows
            .get(&k.row)
            .copied()
            .or(columns[(k.col - left) as usize])
            .unwrap_or(inherited);
        count -= u64::from(sid != inherited);
        count += u64::from(sid != canon(old));
    }
    count
}

/// A conditional paste can replay explicit overrides and merges together, but
/// not an independent AxisStyleOp. Compare the defaults the writer would install
/// in the destination style table, including on completely blank columns.
pub(super) fn room_column_defaults_match(
    dest: &Sheet,
    styles: &StyleTable,
    source: &sheetcore::Workbook,
    plan: &CellTransferPlan,
) -> bool {
    let src = source.sheet(0);
    let mut preview = styles.clone();
    let mut mapped = std::collections::HashMap::new();
    let mut map = |id: u16| {
        *mapped.entry(id).or_insert_with(|| preview.import_sparse_style(&source.styles, id))
    };
    for j in 0..plan.dest_width() {
        let id = src.col_styles.get(&plan.src_cols.at(j)).copied().unwrap_or(0);
        if map(id) != dest.col_styles.get(&(plan.dst_col + j)).copied().unwrap_or(0) {
            return false;
        }
    }
    // Only a whole-sheet paste replaces row defaults. For narrower ranges
    // copy_full_column_styles_from materializes differing row intersections.
    plan.dest_width() != sheetcore::sync::MAX_COLS
        || (src.row_styles.len() == dest.row_styles.len()
            && src.row_styles.spans().iter().all(|s| {
                let mapped = map(s.style_id);
                let mut ok = true;
                dest.row_styles.visit_range_segments(s.start, s.end, |_, _, dst| {
                    if dst != Some(mapped) {
                        ok = false;
                    }
                });
                ok
            }))
}

pub(super) fn deferred_styles_change(
    dest: &Sheet,
    styles: &StyleTable,
    source: &sheetcore::Workbook,
    rect: (u32, u32, u32, u32),
    plan: &CellTransferPlan,
    clear_to_default: bool,
) -> bool {
    let src = source.sheet(0);
    let full_column_styles = clear_to_default && plan.replaces_full_column_styles();
    let mut preview = styles.clone();
    let mut mapped = std::collections::HashMap::new();
    let mut map = |id| {
        *mapped.entry(id).or_insert_with(|| {
            if full_column_styles {
                preview.import_sparse_style(&source.styles, id)
            } else {
                preview.intern_with_quote(source.styles.get(id).clone(), source.styles.quote_of(id))
            }
        })
    };
    let columns: Vec<_> = (rect.1..=rect.3)
        .map(|c| {
            src.col_styles
                .get(&c)
                .copied()
                .filter(|&id| id != 0)
                .map(&mut map)
                .or(clear_to_default.then_some(0))
        })
        .collect();
    let rows: std::collections::HashMap<_, _> = src
        .row_styles
        .iter()
        .filter_map(|(&sr, &sid)| {
            let i = plan.src_rows.index_of(sr)?;
            (sid != 0).then(|| (plan.dst_rows.at(i), map(sid)))
        })
        .collect();
    for (_, sid) in src.styles.iter_rect(rect) {
        if sid != 0 {
            map(sid);
        }
    }
    let canon_ids = ids_ignoring_protection(&preview);
    let canon = |id: u16| canon_ids.get(id as usize).copied().unwrap_or(id);
    let map = |id: u16| canon(mapped[&id]);
    let columns: Vec<_> = columns.into_iter().map(|sid| sid.map(canon)).collect();
    let rows: std::collections::HashMap<_, _> =
        rows.into_iter().map(|(r, sid)| (r, canon(sid))).collect();
    let mut count = inherited_changes(dest, plan, &columns, &rows, canon);
    for (k, sid) in src.styles.iter_rect(rect) {
        // Only the partial-range streaming writer skips explicit zero overrides.
        if clear_to_default && !full_column_styles && sid == 0 {
            continue;
        }
        let Some(i) = plan.src_rows.index_of(k.row) else {
            continue;
        };
        let j = k.col - rect.1;
        let (r, c) = (plan.dst_rows.at(i), plan.dst_col + j);
        let old = canon(dest.style_of(r, c));
        let inherited = dest
            .row_styles
            .get(&r)
            .or_else(|| dest.col_styles.get(&c))
            .copied()
            .map_or_else(|| canon(0), canon);
        let after = if sid != 0 {
            map(sid)
        } else if full_column_styles {
            canon(0)
        } else {
            inherited
        };
        if old != after {
            return true;
        }
        let base = rows
            .get(&r)
            .copied()
            .or(columns[j as usize])
            .unwrap_or(inherited);
        count -= u64::from(base != old);
    }
    count != 0
}
