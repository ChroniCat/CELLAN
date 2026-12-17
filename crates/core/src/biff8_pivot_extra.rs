//! BIFF8 lacks an exact native calculation for some report layouts. Keep
//! their rendered cells and a checked editable model in the same CFB file.
//! Never turn an arbitrary SX writer error into a successful save.
use crate::model::Workbook;
use crate::pivot::GroupBy;
use crate::pivot_engine::{self, PivotTableModel};
use crate::pivot_multi::ShowAs;
use crate::pivot_sync::PortablePivotModel;
use anyhow::{Context, Result, ensure};
use std::collections::HashSet;

pub(crate) fn needs_grid(m: &PivotTableModel) -> bool {
    let o = &m.options;
    if !o.calc_items.is_empty()
        || m.source_name.is_some()
        || o.calc_fields
            .iter()
            .any(|(_, s)| s.to_ascii_uppercase().contains("IFERROR("))
        || m.spec.values.iter().any(|v| {
            !v.agg.is_native()
                || matches!(
                    v.show_as,
                    ShowAs::PercentOfParentRow
                        | ShowAs::PercentOfParentCol
                        | ShowAs::PercentOfParent
                        | ShowAs::PercentRunningTotal
                        | ShowAs::RankDesc
                        | ShowAs::RankAsc
                )
        })
        || o.slicer_filters.iter().any(|(c, items)| {
            !items.is_empty()
                && !m.spec.filters.iter().any(|f| f.col == *c)
                && !m
                    .spec
                    .rows
                    .iter()
                    .chain(&m.spec.cols)
                    .any(|f| f.col == *c && matches!(f.group, GroupBy::None))
        })
    {
        return true;
    }
    for (axis, ext, collapsed) in [
        (&m.spec.rows, &o.row_ext, &o.collapsed_rows),
        (&m.spec.cols, &o.col_ext, &o.collapsed_cols),
    ] {
        for (j, field) in axis.iter().enumerate() {
            let e = ext.get(j);
            match field.group {
                GroupBy::None
                | GroupBy::Year
                | GroupBy::MonthOfYear
                | GroupBy::QuarterOfYear
                | GroupBy::Bucket(_)
                | GroupBy::BoundedBucket { .. } => (),
                GroupBy::Quarter | GroupBy::Month
                    if axis[..j]
                        .iter()
                        .any(|p| p.col == field.col && p.group == GroupBy::Year)
                        && e.is_none_or(|x| {
                            x.hidden_items.is_empty() && x.item_captions.is_empty()
                        }) =>
                {
                    ()
                }
                _ => return true,
            }
            if let Some(e) = e {
                let condition =
                    e.label_filter.is_some() || e.value_filter.is_some() || e.date_filter.is_some();
                if (o.subtotal_hidden_items && e.is_filtered())
                    || (condition
                        && (!matches!(field.group, GroupBy::None)
                            || collapsed.iter().any(|p| p.len() <= j)
                            || ext.iter().take(j).any(|p| !p.collapsed_items.is_empty())))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// The application uses the same classification as the writer, including
/// after Save As. Counts only the views which Excel sees as ordinary cells.
pub fn biff8_grid_report_count(wb: &Workbook) -> usize {
    wb.pivots.iter().filter(|p| needs_grid(p)).count()
}

type Rect = (u32, u32, u32, u32);

pub(crate) fn intersects(a: Rect, b: Rect) -> bool {
    a.0 <= b.2 && a.2 >= b.0 && a.1 <= b.3 && a.3 >= b.1
}

/// Do not allocate a dense cross product based solely on catalog dimensions.
/// Count actual column keys before rehydrating interactive report metadata.
pub(crate) fn check_work(p: &PortablePivotModel, wb: &Workbook, limit: usize) -> Result<()> {
    let src = wb
        .sheets
        .iter()
        .find(|s| s.name == p.source_sheet)
        .context("透视表源工作表不存在")?;
    let (start, _, end, _) = p.spec.source;
    crate::formula::with_date_system(wb.date_system, || {
        let mut columns = HashSet::new();
        let width = p
            .spec
            .values
            .len()
            .saturating_add(p.options.calc_fields.len())
            .max(1);
        ensure!(width <= 256, "透视表值字段过多");
        if !p.spec.cols.is_empty() {
            for row in start + 1..=end {
                columns.insert(
                    p.spec
                        .cols
                        .iter()
                        .map(|f| {
                            pivot_engine::source_member_key(src, &wb.styles, row, f.col, &f.group)
                        })
                        .collect::<Vec<_>>(),
                );
                ensure!(
                    columns.len() <= 256 && columns.len() * width * (end - start) as usize <= limit,
                    "透视表列项目过多"
                );
            }
        }
        Ok(())
    })
}

/// A model without an SXVIEW must prove its entire footprint by regenerating
/// the grid. Otherwise a tampered extension could claim unrelated cells on
/// the next refresh. Apply the same check before saving and after opening.
pub(crate) fn verified(p: &PortablePivotModel, wb: &Workbook) -> Result<PivotTableModel> {
    let src = wb
        .sheets
        .iter()
        .find(|s| s.name == p.source_sheet)
        .context("透视表源工作表不存在")?;
    let dst = wb
        .sheets
        .get(p.target_sheet)
        .context("透视表工作表不存在")?;
    ensure!(
        src.identity != dst.identity || !intersects(p.rect, p.spec.source),
        "透视表与源数据重叠"
    );
    let (first, left, last, right) = p.rect;
    ensure!(
        (last - first + 1) * (right - left + 1) <= 2_000_000,
        "透视表输出超出可核验范围"
    );
    crate::formula::with_date_system(wb.date_system, || {
        check_work(p, wb, 2_000_000)?;
        let m = p.to_model(wb);
        ensure!(needs_grid(&m), "普通透视表缺少原生记录");
        let grid = pivot_engine::compute_table_with_styles(src, &wb.styles, &m);
        ensure!(
            grid.meta.rect == p.rect && grid.meta.label_merges == p.label_merges,
            "透视表范围已改变，请刷新透视表再保存"
        );
        let mut expected = crate::model::Sheet::new("Report");
        pivot_engine::write_table_styled(
            &mut expected,
            &mut crate::style::StyleTable::new(),
            p.anchor,
            &grid,
            &m,
        );
        for row in first..=last {
            for col in left..=right {
                ensure!(
                    dst.get(row, col).is_none_or(|c| c.formula.is_none())
                        && dst.value_ref(row, col) == expected.value_ref(row, col),
                    "透视表结果与源数据不一致，请刷新后再保存"
                );
            }
        }
        Ok(m)
    })
}
