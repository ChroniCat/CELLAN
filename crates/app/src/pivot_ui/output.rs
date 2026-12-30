use sheetcore::{
    pivot_engine::PivotTableModel,
    sync::{MAX_COLS, MAX_ROWS},
};

type Region = (u32, u32, u32, u32);

fn overlaps(a: Region, b: Region) -> bool {
    a.0 <= b.2 && b.0 <= a.2 && a.1 <= b.3 && b.1 <= a.3
}

fn contains(rect: Region, r: u32, c: u32) -> bool {
    (rect.0..=rect.2).contains(&r) && (rect.1..=rect.3).contains(&c)
}

pub(crate) fn validate_output(
    wb: &sheetcore::Workbook,
    si: usize,
    dest: Region,
    source: Option<Region>,
    current: Option<&PivotTableModel>,
) -> Result<(), String> {
    if dest.2 >= MAX_ROWS || dest.3 >= MAX_COLS {
        return Err("透视表结果将超出工作表边界".into());
    }
    let sh = wb.sheet(si);
    if source.is_some_and(|src| overlaps(src, dest)) {
        return Err("透视表输出覆盖了源数据".into());
    }
    let owned_merges: std::collections::HashSet<_> = current.into_iter()
        .flat_map(|p| p.last_meta.label_merge_ranges()).collect();
    if wb.pivots.iter().any(|p| {
        p.target_sheet == si && !current.is_some_and(|old| old.id == p.id) && overlaps(p.rect, dest)
    }) || wb
        .external_pivots
        .iter()
        .any(|p| p.sheet_id == sh.identity && overlaps(p.rect, dest))
        || sh.merges.iter().any(|&m| overlaps(m, dest) && !owned_merges.contains(&m))
        || sh.tables.iter().any(|t| overlaps(t.range, dest))
        || sh.arrays.iter().any(|(_, m)| overlaps(*m, dest))
        || sh.spill_shapes.iter().any(|(a, &(h, w))| {
            overlaps(
                (
                    a.row,
                    a.col,
                    a.row.saturating_add(h.saturating_sub(1)),
                    a.col.saturating_add(w.saturating_sub(1)),
                ),
                dest,
            )
        })
    {
        return Err("透视表输出与另一表格、合并区域或数组重叠".into());
    }

    let is_new = |r, c| contains(dest, r, c) && !current.is_some_and(|old| contains(old.rect, r, c));
    let occupied = sh
        .iter_rect_views(dest)
        .map(|(pos, _)| (pos.row, pos.col))
        .find(|&(r, c)| is_new(r, c))
        .or_else(|| {
            sh.notes
                .keys()
                .chain(sh.threads.keys())
                .map(|p| (p.row, p.col))
                .chain(sh.rich.keys().copied())
                .find(|&(r, c)| is_new(r, c))
        })
        .or_else(|| {
            if sh.hyperlinks.is_empty() {
                return None;
            }
            let added = current.map_or_else(|| vec![dest], |p| sheetcore::cf::subtract_rect(&[dest], p.rect));
            sh.hyperlinks
                .iter()
                .find(|&(&pos, link)| added.iter().any(|&r| overlaps(r, link.rect(pos))))
                .map(|(&pos, _)| pos)
        });
    if let Some((r, c)) = occupied {
        return Err(format!(
            "输出 {} 将覆盖 {} 的已有内容",
            crate::range_label((dest.0, dest.1), (dest.2, dest.3)),
            crate::cell_name(r, c)
        ));
    }
    Ok(())
}
