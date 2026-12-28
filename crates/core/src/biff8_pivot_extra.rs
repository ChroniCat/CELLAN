//! BIFF8 lacks an exact native calculation for some report layouts. Keep
//! their rendered cells and a checked editable model in the same CFB file.
//! Never turn an arbitrary SX writer error into a successful save.
use crate::model::Workbook;
use crate::pivot::GroupBy;
use crate::pivot_engine::{self, PivotTableModel};
use crate::pivot_multi::ShowAs;
use crate::pivot_sync::PortablePivotModel;
use anyhow::{Context, Result, ensure};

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
        let width = p
            .spec
            .values
            .len()
            .saturating_add(p.options.calc_fields.len())
            .max(1);
        ensure!(width <= 256, "透视表值字段过多");
        if p.spec.cols.is_empty() {
            return Ok(());
        }
        pivot_engine::count_source_members(
            src,
            &wb.styles,
            start + 1..=end,
            p.spec.cols.iter().map(|f| (f.col, &f.group)),
            |columns| {
                ensure!(
                    columns <= 256 && columns * width * (end - start) as usize <= limit,
                    "透视表列项目过多"
                );
                Ok(())
            },
        )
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
        let mut m = p.to_model_without_meta(wb);
        ensure!(needs_grid(&m), "普通透视表缺少原生记录");
        let grid = pivot_engine::compute_table_with_styles(src, &wb.styles, &m);
        grid.check_capacity()?;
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
        p.adopt_meta(&mut m, wb, grid.meta);
        Ok(m)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Cell, Sheet, Value};
    use std::collections::HashSet;
    use crate::pivot::Agg;
    use crate::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ValueField};

    fn set(sheet: &mut Sheet, row: u32, col: u32, value: Value) {
        sheet.set(
            row,
            col,
            Cell {
                value,
                formula: None,
            },
        );
    }

    /// Every kind of member, including values which look alike but are distinct.
    fn source() -> Workbook {
        let mut wb = Workbook::new_blank();
        let mut day = wb.styles.get(0).clone();
        day.format = "yyyy-mm-dd".into();
        let day = wb.styles.intern(day);
        let values = [
            Value::Number(45_000.0),
            Value::Number(45_000.5),
            Value::Number(0.0),
            Value::Number(-0.0),
            Value::Number(-3.0),
            Value::Number(1.0),
            Value::text("1"),
            Value::text("TRUE"),
            Value::text("true"),
            Value::Bool(true),
            Value::Bool(false),
            Value::Error(crate::formula::ErrKind::Div0),
            Value::text("#DIV/0!"),
            Value::text("2023-03-15"),
            Value::text("(空白)"),
            Value::Empty,
        ];
        let sheet = &mut wb.sheets[0];
        sheet.name = "Source".into();
        for col in 0..3 {
            set(sheet, 0, col, Value::text(format!("F{col}")));
        }
        for row in 1..=96u32 {
            for col in 0..2 {
                let value = values[((row * (col * 5 + 1) + row / 16) % 16) as usize].clone();
                if !matches!(value, Value::Empty) {
                    set(sheet, row, col, value);
                }
                if (row / 16 + col) % 2 == 0 {
                    sheet.set_style(row, col, day);
                }
            }
            set(sheet, row, 2, Value::Number(f64::from(row)));
        }
        wb
    }

    fn model(wb: &mut Workbook, group: GroupBy) -> PivotTableModel {
        wb.sheets.push(Sheet::new("Report"));
        let spec = PivotSpec2 {
            source: (0, 0, 96, 2),
            rows: vec![AxisField::plain(0)],
            cols: vec![AxisField { col: 1, group }],
            filters: vec![],
            values: vec![ValueField {
                col: 2,
                agg: Agg::Median,
                label: Some("Middle".into()),
                show_as: ShowAs::Normal,
                base: None,
            }],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new(
            "Report".into(),
            "Source".into(),
            Some(wb.sheets[0].identity),
            1,
            (1, 1),
            spec,
        );
        model.ensure_ext_synced();
        let computed =
            pivot_engine::compute_table_with_styles(&wb.sheets[0], &wb.styles, &model);
        model.rect = pivot_engine::write_table_styled(
            &mut wb.sheets[1],
            &mut wb.styles,
            model.anchor,
            &computed,
            &model,
        );
        model.last_meta = computed.meta;
        model
    }

    #[test]
    fn member_numbering_matches_the_typed_keys() {
        let wb = source();
        let (sheet, styles) = (&wb.sheets[0], &wb.styles);
        let manual = GroupBy::Manual(std::sync::Arc::new(
            [("TRUE".to_owned(), "Yes".to_owned())].into(),
        ));
        let groups = [
            GroupBy::None,
            GroupBy::Year,
            GroupBy::Quarter,
            GroupBy::Bucket(10.0),
            manual,
        ];
        for a in &groups {
            let mut members = pivot_engine::SourceMembers::new(sheet, styles, 0, a);
            let mut keys = Vec::new();
            for row in 1..=96 {
                let key = pivot_engine::source_member_key(sheet, styles, row, 0, a);
                let expected = keys.iter().position(|k| *k == key).unwrap_or_else(|| {
                    keys.push(key);
                    keys.len() - 1
                });
                assert_eq!(members.id(row) as usize, expected, "{a:?} row {row}");
            }
            for b in &groups {
                let mut expected = HashSet::new();
                let mut counts = Vec::new();
                for row in 1..=96 {
                    if expected.insert([(0, a), (1, b)].map(|(col, g)| {
                        pivot_engine::source_member_key(sheet, styles, row, col, g)
                    })) {
                        counts.push(expected.len());
                    }
                }
                let mut seen = Vec::new();
                pivot_engine::count_source_members(
                    sheet,
                    styles,
                    1..=96,
                    [(0, a), (1, b)].into_iter(),
                    |n| {
                        seen.push(n);
                        Ok::<_, ()>(())
                    },
                )
                .unwrap();
                assert_eq!(seen, counts, "{a:?} x {b:?}");
            }
        }
    }

    #[test]
    fn verification_returns_the_same_model_as_rehydration() {
        for group in [GroupBy::None, GroupBy::Bucket(10.0)] {
            let mut wb = source();
            let model = model(&mut wb, group);
            let portable = PortablePivotModel::from_model(&model, &wb);
            let checked = verified(&portable, &wb).unwrap();
            assert_eq!(
                format!("{checked:?}"),
                format!("{:?}", portable.to_model(&wb))
            );
            // Any other value inside the footprint still refuses the report.
            let (row, col) = (model.rect.2, model.rect.3);
            set(&mut wb.sheets[1], row, col, Value::Number(-1.0));
            assert!(verified(&portable, &wb).is_err());
        }
    }

    #[test]
    fn column_member_limit_is_still_enforced() {
        let mut wb = source();
        let portable = {
            let model = model(&mut wb, GroupBy::None);
            PortablePivotModel::from_model(&model, &wb)
        };
        assert!(check_work(&portable, &wb, 2_000_000).is_ok());
        assert!(check_work(&portable, &wb, 96 * 3).is_err());
        let mut wide = portable.clone();
        wide.spec.source.2 = 400;
        for row in 1..=400 {
            set(&mut wb.sheets[0], row, 1, Value::Number(f64::from(row)));
        }
        assert!(check_work(&wide, &wb, 2_000_000).is_err());
    }
}
