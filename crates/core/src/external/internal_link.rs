//! Internal links. Keep just the provenance needed to retire the previous output.
//! Insertions/deletions split a run of generated references into contiguous runs.
//! A deleted reference becomes #REF!, so check its spelling *before* the rewrite.
use super::{
    ImportFootprint, ImportWrite, Kind, MAX_SRC_COLS, MAX_SRC_ROWS, RowWidths, Sheet, Source,
};
use crate::{Workbook, model::cell_name, refs::Axis, transform::CoordTransform};
use std::sync::Arc;

type Rect = (u32, u32, u32, u32);

// (first output offset, first source index). None means the original index was deleted.
#[derive(Clone, Debug)]
struct AxisLinks(Vec<(u32, Option<u32>)>);

impl AxisLinks {
    fn index(&self, offset: u32) -> Option<u32> {
        let i = self.0.partition_point(|&(lo, _)| lo <= offset);
        let (lo, first) = self.0[i - 1];
        Some(first? + (offset - lo))
    }

    // Only ordinary whole-axis edits reach here. Split at the two discontinuities
    // rather than materializing an index for each row of a tall link.
    fn shifted(
        &self,
        tx: &CoordTransform,
        count: u32,
        at: u32,
        n: u32,
        mut before_loss: impl FnMut(u32, u32),
    ) -> Self {
        let mut mapped = Vec::new();
        for (i, &(lo, first)) in self.0.iter().enumerate() {
            let end = self.0.get(i + 1).map_or(count, |x| x.0);
            let mut start = lo;
            if let Some(first) = first {
                for cut in [at, at.saturating_add(n), u32::MAX] {
                    let stop = lo.saturating_add(cut.saturating_sub(first)).min(end);
                    if stop > start {
                        let index = tx.map_index(first + (start - lo));
                        if index.is_none() {
                            before_loss(start, stop - 1);
                        }
                        mapped.push((start, index));
                        start = stop;
                    }
                }
            } else {
                mapped.push((start, None));
            }
        }
        Self(mapped)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LinkProjection {
    source: Source,
    sheets: (u64, u64),
    rows: AxisLinks,
    cols: AxisLinks,
    // A different, user-entered reference can turn into exactly the same #REF!.
    // If that happened the broken references are no longer evidence of ownership.
    ambiguous: bool,
}

fn evidence<'a>(dst: &'a Sheet, src: &Sheet, link: &Source) -> Option<&'a LinkProjection> {
    dst.link_projections
        .as_ref()?
        .iter()
        .find(|p| p.sheets == (src.identity, dst.identity) && p.source == *link)
}

pub(super) fn quoted_sheet(name: &str) -> String {
    if crate::charts::needs_sheet_quotes(name) {
        format!("'{}'", name.replace('\'', "''"))
    } else {
        name.to_owned()
    }
}

impl LinkProjection {
    fn matches(&self, quoted: &str, dr: u32, dc: u32, formula: &str) -> bool {
        let Some(reference) = formula
            .strip_prefix('=')
            .and_then(|f| f.strip_prefix(quoted))
            .and_then(|f| f.strip_prefix('!'))
        else {
            return false;
        };
        match self.rows.index(dr).zip(self.cols.index(dc)) {
            Some((r, c)) => reference == cell_name(r, c),
            None => !self.ambiguous && reference == "#REF!",
        }
    }
}

/// Register the current binding only while the saved output dimensions differ
/// from the source. Never infer lost references from a workbook name or dimensions.
pub(crate) fn project_links_before_rewrite(wb: &mut Workbook, tx: &CoordTransform) {
    let si = tx.target_sheet();
    let src = &wb.sheets[si];
    let mut updates = Vec::new();
    for link in &wb.sources {
        let Kind::Internal { sheet, rect } = &link.kind else {
            continue;
        };
        if *sheet != src.name
            || link.rows == 0
            || link.cols == 0
            || rect.0 > rect.2
            || rect.1 > rect.3
            || rect.2 >= MAX_SRC_ROWS
            || rect.3 >= MAX_SRC_COLS
        {
            continue;
        }
        let Some(di) = wb.sheets.iter().position(|s| {
            link.target_sheet
                .as_ref()
                .is_some_and(|name| s.name.eq_ignore_ascii_case(name))
        }) else {
            continue;
        };
        let dst = &wb.sheets[di];
        let mut mapped = link.clone();
        super::remap_source_slice(
            std::slice::from_mut(&mut mapped),
            &src.name,
            wb.sheets.len() == 1,
            tx.axis(),
            tx.band(),
            |a, b| tx.map_range(a, b),
        );
        let entry = (|| {
            let CoordTransform::AxisShift {
                at, n, band: None, ..
            } = *tx
            else {
                return None;
            };
            let Kind::Internal { rect: next, .. } = &mapped.kind else {
                return None;
            };
            if size(*next) == (link.rows, link.cols) {
                return None;
            }
            let mut p = if size(*rect) == (link.rows, link.cols) {
                LinkProjection {
                    source: mapped.clone(),
                    sheets: (src.identity, dst.identity),
                    rows: AxisLinks(vec![(0, Some(rect.0))]),
                    cols: AxisLinks(vec![(0, Some(rect.1))]),
                    ambiguous: false,
                }
            } else {
                evidence(dst, src, link)?.clone()
            };
            let (r, c, bottom, right) = mapped.destination_rect();
            if bottom >= MAX_SRC_ROWS || right >= MAX_SRC_COLS {
                return None;
            }
            let rows = tx.axis() == Axis::Row;
            let mut ambiguous = p.ambiguous;
            let axis = if rows { &p.rows } else { &p.cols };
            let shifted = axis.shifted(
                tx,
                if rows { link.rows } else { link.cols },
                at,
                n,
                |a, b| {
                    let lost = if rows {
                        (r + a, c, r + b, right)
                    } else {
                        (r, c + a, bottom, c + b)
                    };
                    let quoted = quoted_sheet(sheet);
                    ambiguous |= dst.iter_rect(lost).any(|(k, cell)| {
                        cell.formula
                            .as_deref()
                            .is_some_and(|f| !p.matches(&quoted, k.row - r, k.col - c, f))
                    });
                },
            );
            if rows {
                p.rows = shifted;
            } else {
                p.cols = shifted;
            }
            p.ambiguous = ambiguous;
            p.source = mapped;
            Some(p)
        })();
        if entry.is_some() || dst.link_projections.is_some() {
            updates.push((di, &link.name, entry));
        }
    }
    for (di, name, entry) in updates {
        let slot = &mut wb.sheets[di].link_projections;
        let links = Arc::make_mut(slot.get_or_insert_with(Default::default));
        links.retain(|p| p.source.name != *name);
        if let Some(p) = entry {
            links.push(p);
        }
        if links.is_empty() {
            *slot = None;
        }
    }
}

fn size(rect: Rect) -> (u32, u32) {
    (rect.2 - rect.0 + 1, rect.3 - rect.1 + 1)
}

/// Validate against the *original* destination before the first write of this
/// source, even if a previous source already wrote to the staged sheet.
pub fn plan_internal_refresh(
    link: &Source,
    src: &Sheet,
    before: &Sheet,
    prior_outputs: impl Iterator<Item = Rect> + Clone,
    keep_going: impl Fn() -> bool,
) -> Result<ImportFootprint, String> {
    let Kind::Internal { sheet, rect } = &link.kind else {
        return Err("数据源不是表内取数".into());
    };
    let (r, c) = link.at;
    if sheet != &src.name
        || rect.0 > rect.2
        || rect.1 > rect.3
        || rect.2 >= MAX_SRC_ROWS
        || rect.3 >= MAX_SRC_COLS
        || r >= MAX_SRC_ROWS
        || c >= MAX_SRC_COLS
    {
        return Err("来源区域超出工作表边界".into());
    }
    let (rows, cols) = size(*rect);
    if rows.max(link.rows) > MAX_SRC_ROWS - r || cols.max(link.cols) > MAX_SRC_COLS - c {
        return Err("数据超出工作表边界".into());
    }
    let plan = ImportFootprint {
        at: link.at,
        old: (link.rows, link.cols),
        widths: RowWidths(vec![(rows, cols)]),
    };
    // On one sheet the result must stay clear of what it reads, or each refresh reads its own
    // earlier output.
    if src.name == before.name
        && let Some((_, hit)) = plan.writes().find(|&(_, (r1, c1, r2, c2))| {
            r1 <= rect.2 && c1 <= rect.3 && rect.0 <= r2 && rect.1 <= c2
        })
    {
        let area = |(r1, c1, r2, c2): Rect| {
            if (r1, c1) == (r2, c2) {
                cell_name(r1, c1)
            } else {
                format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2))
            }
        };
        return Err(format!(
            "取数结果会写到 {}，与读取区域 {} 重叠，原数据未改动。请把起始位置改到读取区域之外",
            area(hit),
            area(*rect)
        ));
    }
    // A new, explicitly placed link and the old/new intersection retain existing semantics.
    if link.rows == 0 || link.cols == 0 || (rows, cols) == plan.old {
        return Ok(plan);
    }
    let proof = evidence(before, src, link);
    let quoted = quoted_sheet(sheet);
    let check = |(r1, c1, r2, c2): Rect, clear: bool| -> Result<(), String> {
        let conflict = |r, c| {
            format!(
                "取数区域冲突：{}!{} 已有内容或无法确认旧输出，请先检查该单元格",
                before.name,
                cell_name(r, c)
            )
        };
        if !clear
            && let Some((a, b, _, _)) = prior_outputs
                .clone()
                .find(|&(a, b, d, e)| a <= r2 && b <= c2 && r1 <= d && c1 <= e)
        {
            return Err(conflict(a.max(r1), b.max(c1)));
        }
        if let Some(&(a, b, _, _)) = before
            .merges
            .iter()
            .chain(before.arrays.iter().map(|(_, q)| q))
            .find(|&&(a, b, d, e)| a <= r2 && b <= c2 && r1 <= d && c1 <= e)
        {
            return Err(conflict(a.max(r1), b.max(c1)));
        }
        // A blank-looking spill result or an in-cell image may have no scalar entry.
        if let Some(k) = before
            .spilled
            .iter()
            .chain(before.rich_vm.keys())
            .find(|k| (r1..=r2).contains(&k.row) && (c1..=c2).contains(&k.col))
        {
            return Err(conflict(k.row, k.col));
        }
        for (i, (k, cell)) in before.iter_rect((r1, c1, r2, c2)).enumerate() {
            if i % 1024 == 0 && !keep_going() {
                return Err("已取消".into());
            }
            if cell.is_blank() {
                continue;
            }
            if !(clear
                && !before.is_declared_dynamic_formula(k.row, k.col)
                && cell
                    .formula
                    .as_deref()
                    .zip(proof)
                    .is_some_and(|(f, p)| p.matches(&quoted, k.row - r, k.col - c, f)))
            {
                return Err(conflict(k.row, k.col));
            }
        }
        Ok(())
    };
    if rows > link.rows {
        check((r + link.rows, c, r + rows - 1, c + cols - 1), false)?;
    }
    if cols > link.cols {
        check(
            (r, c + link.cols, r + rows.min(link.rows) - 1, c + cols - 1),
            false,
        )?;
    }
    for (kind, rect) in plan.writes() {
        if kind == ImportWrite::Clear {
            check(rect, true)?;
        }
    }
    Ok(plan)
}
