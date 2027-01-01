use crate::SheetApp;
use sheetcore::{
    Cell, Sheet, Value,
    table::Table,
    transfer::{CellTransferPlan, CellTransferPolicy, TransferOpKind},
};

pub(crate) fn includes_header(sheet: &Sheet, (top,left,bottom,right): (u32,u32,u32,u32)) -> bool {
    sheet.tables.iter().any(|t| t.header_row
        && (top..=bottom).contains(&t.range.0)
        && t.range.1 <= right && left <= t.range.3)
}

/// The first table header whose text these writes would change. A header is also
/// the column name used by formulas and the saved file, so only a rename may change it.
pub(crate) fn changed_header<'a>(
    sheet: &Sheet,
    writes: impl IntoIterator<Item = (u32, u32, &'a sheetcore::Cell)>,
) -> Option<(u32, u32)> {
    if !sheet.tables.iter().any(|t| t.header_row) {
        return None;
    }
    writes.into_iter()
        .find(|&(r, c, cell)| {
            includes_header(sheet, (r, c, r, c))
                && sheet.authored_input(r, c).as_deref()
                    .map_or(!cell.is_blank(), |before| before != cell)
        })
        .map(|(r, c, _)| (r, c))
}

pub(crate) fn header_edit_notice() -> String {
    crate::i18n::pick(
        "选区包含表头，未更改内容。请直接编辑表头以同步更新列名和公式",
        "The selection includes a table header. Edit it directly to update the column name and formulas.",
    ).into()
}

struct TableDvGrowth {
    row: u32,
    col: u32,
    width: u32,
    copied: crate::clipboard::CopiedValidations,
    before_dv: Vec<sheetcore::dv::DataValidation>,
}

struct CalculatedColumnFill {
    col: u32,
    first: u32,
    end: u32,
    anchor_row: u32,
    formula: std::sync::Arc<str>,
    row_invariant: bool,
}

impl CalculatedColumnFill {
    #[inline]
    fn fill_count(&self) -> usize {
        if self.first > self.end {
            return 0;
        }
        let total = (self.end - self.first + 1) as usize;
        if (self.first..=self.end).contains(&self.anchor_row) {
            total - 1
        } else {
            total
        }
    }
}

pub(super) struct TableGrowth {
    index: usize,
    before: Table,
    after: Table,
    filter: bool,
    header_fill: Option<(u32, u32, String)>,
    fills: Vec<(u32, u32, String, Option<u16>)>,
    calc_col: Option<CalculatedColumnFill>,
    dv: Option<TableDvGrowth>,
}

impl TableGrowth {
    pub fn adjacent_table(sheet: &Sheet, row: u32, col: u32) -> Option<(usize, &Table)> {
        sheet.tables.iter().enumerate().find(|(_, t)| {
            let (r1, c1, r2, c2) = t.range;
            !t.totals_row
                && t.header_row
                && (row == r2 + 1 && (c1..=c2).contains(&col)
                    || col == c2 + 1 && (r1..=r2).contains(&row))
        })
    }

    #[allow(dead_code)]
    pub fn plan(sheet: &Sheet, row: u32, col: u32, entered: &Cell) -> Option<Self> {
        Self::plan_with_dv(sheet, row, col, entered, true)
    }

    pub fn plan_with_dv(
        sheet: &Sheet,
        row: u32,
        col: u32,
        entered: &Cell,
        extend_dv: bool,
    ) -> Option<Self> {
        Self::adjacent_growth(sheet, row, col, entered, extend_dv)
            .or_else(|| Self::calculated_column(sheet, row, col, entered))
    }

    pub(super) fn permitted(&self, wb: &sheetcore::Workbook, si: usize) -> bool {
        self.before.range == self.after.range
            || sheetcore::table_sync::permits_automatic_growth(
                wb,
                si,
                &self.before.name,
                self.after.range,
            )
    }

    pub fn plan_calculated_column(
        sheet: &Sheet,
        row: u32,
        col: u32,
        entered: &Cell,
    ) -> Option<Self> {
        Self::calculated_column(sheet, row, col, entered)
    }

    fn adjacent_growth(
        sheet: &Sheet,
        row: u32,
        col: u32,
        entered: &Cell,
        extend_dv: bool,
    ) -> Option<Self> {
        let (index, table) = Self::adjacent_table(sheet, row, col)?;
        let mut after = table.clone();
        let (r1, c1, r2, c2) = table.range;
        let mut fills = Vec::new();
        let mut header_fill = None;
        let mut dv = None;
        let policy = CellTransferPolicy::for_op(TransferOpKind::TableAutoExpand);
        if row == r2 + 1 {
            after.range.2 = row;
            for (i, name) in table.columns.iter().enumerate() {
                let dest = c1 + i as u32;
                if dest == col
                    || dest > c2
                    || (policy.fills_missing_formula_only()
                        && sheet.get(row, dest).is_some_and(|v| !v.is_blank()))
                {
                    continue;
                }
                let (src_row, formula) = if let Some(f) = table.calculated_columns.get(name) {
                    (r1 + 1, f.as_str())
                } else if r2 > r1
                    && let Some(f) = sheet.formula_of(r2, dest)
                {
                    (r2, f)
                } else {
                    continue;
                };
                let shift = |delta| sheetcore::refs::Shift {
                    translate: Some((delta, 0)),
                    own_sheet: sheet.name.clone(),
                    target_sheet: sheet.name.clone(),
                    ..Default::default()
                };
                let normalized = format!("={}", formula.trim_start_matches('='));
                after
                    .calculated_columns
                    .entry(name.clone())
                    .or_insert_with(|| {
                        sheetcore::refs::rewrite(
                            &normalized,
                            &shift(i64::from(r1 + 1) - i64::from(src_row)),
                        )
                        .trim_start_matches('=')
                        .to_string()
                    });
                let template_style = if policy.fills_missing_style_only() {
                    sheet
                        .explicit_style_of(r2, dest)
                        .filter(|_| sheet.explicit_style_of(row, dest).is_none())
                } else if policy.writes_styles() {
                    sheet.explicit_style_of(r2, dest)
                } else {
                    None
                };
                fills.push((
                    row,
                    dest,
                    sheetcore::refs::rewrite(
                        &normalized,
                        &shift(i64::from(row) - i64::from(src_row)),
                    ),
                    template_style,
                ));
            }
            if extend_dv
                && policy.writes_data_validation()
                && r2 > r1
                && sheet.protection.is_none()
            {
                let width = c2 - c1 + 1;
                let copied = crate::clipboard::CopiedValidations::capture(
                    sheet,
                    (r2, c1, r2, c2),
                    None,
                    None,
                );
                if !copied.is_empty() {
                    dv = Some(TableDvGrowth {
                        row,
                        col: c1,
                        width,
                        copied,
                        before_dv: sheet.dv.clone(),
                    });
                }
            }
        } else {
            after.range.3 = col;
            let mut number = after.columns.len() + 1;
            while after.columns.contains(&format!("列{number}")) {
                number += 1;
            }
            let existing = sheet.get(r1, col);
            let header = if row == r1 {
                Some(entered)
            } else {
                existing.as_deref()
            };
            let heading = match header {
                Some(cell) if !cell.is_blank() => {
                    let Value::Text(name) = &cell.value else {
                        return None;
                    };
                    if cell.formula.is_some()
                        || name.trim().is_empty()
                        || after.columns.iter().any(|c| c.eq_ignore_ascii_case(name))
                    {
                        return None;
                    }
                    name.to_string()
                }
                _ => {
                    let name = format!("列{number}");
                    header_fill = Some((r1, col, name.clone()));
                    name
                }
            };
            after.columns.push(heading);
            after.column_ids = after.stable_column_ids();
        }
        if sheet.tables.iter().enumerate().any(|(i, t)| {
            i != index && {
                let (a, b, c, d) = t.range;
                a <= after.range.2 && b <= after.range.3 && c >= r1 && d >= c1
            }
        }) {
            return None;
        }
        after.sync_filter_bounds();
        let filter = sheet
            .filter
            .as_ref()
            .is_some_and(|f| f.range == table.range);
        Some(Self {
            index,
            before: table.clone(),
            after,
            filter,
            header_fill,
            fills,
            calc_col: None,
            dv,
        })
    }

    fn calculated_column(sheet: &Sheet, row: u32, col: u32, entered: &Cell) -> Option<Self> {
        let formula = entered.formula.as_deref()?;
        let (index, table) = sheet.tables.iter().enumerate().find(|(_, t)| {
            let (r1, c1, r2, c2) = t.range;
            (r1 + u32::from(t.header_row)..=r2.saturating_sub(u32::from(t.totals_row)))
                .contains(&row)
                && (c1..=c2).contains(&col)
        })?;
        let (r1, c1, r2, _) = table.range;
        let first = r1 + u32::from(table.header_row);
        let end = r2.saturating_sub(u32::from(table.totals_row));
        // O(occupied slabs) emptiness check via `iter_rect_views` instead of N× `sheet.get`.
        if sheet
            .iter_rect_views((first, col, end, col))
            .any(|(k, v)| k.row != row && !v.is_blank())
        {
            return None;
        }
        let name = table.columns.get((col - c1) as usize)?;
        let probe_pos = sheetcore::refs::translate(formula, 1, 0, &sheet.name);
        let row_invariant = probe_pos == formula
            && (row == first || sheetcore::refs::translate(formula, -1, 0, &sheet.name) == formula);
        let first_formula = if row_invariant || first == row {
            formula.to_owned()
        } else {
            sheetcore::refs::translate(formula, i64::from(first) - i64::from(row), 0, &sheet.name)
        };
        let mut after = table.clone();
        after.calculated_columns.insert(
            name.clone(),
            first_formula.trim_start_matches('=').to_owned(),
        );
        let calc_col = CalculatedColumnFill {
            col,
            first,
            end,
            anchor_row: row,
            formula: formula.into(),
            row_invariant,
        };
        if calc_col.fill_count() == 0 && &after == table {
            return None;
        }
        Some(Self {
            index,
            before: table.clone(),
            after,
            filter: false,
            header_fill: None,
            fills: Vec::new(),
            calc_col: (calc_col.fill_count() > 0).then_some(calc_col),
            dv: None,
        })
    }

    pub fn is_calculated_column_only(&self) -> bool {
        self.before.range == self.after.range
            && self.header_fill.is_none()
            && self.fills.is_empty()
            && self.dv.is_none()
    }

    pub fn calc_col_rect(&self) -> Option<(u32, u32, u32, u32)> {
        let cc = self.calc_col.as_ref()?;
        Some((cc.first, cc.col, cc.end, cc.col))
    }

    pub fn calc_col_fill_count(&self) -> usize {
        self.calc_col
            .as_ref()
            .map_or(0, CalculatedColumnFill::fill_count)
    }

    pub fn large_calc_col_rect(&self) -> Option<(u32, u32, u32, u32)> {
        let cc = self.calc_col.as_ref()?;
        (cc.fill_count() > sheetcore::undo::COW_BATCH_THRESHOLD)
            .then_some((cc.first, cc.col, cc.end, cc.col))
    }

    pub fn additional_cells(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        let calc_iter = self.calc_col.iter().flat_map(|cc| {
            (cc.first..=cc.end)
                .filter(move |&r| r != cc.anchor_row)
                .map(move |r| (r, cc.col))
        });
        self.fills
            .iter()
            .map(|(r, c, _, _)| (*r, *c))
            .chain(self.header_fill.iter().map(|(r, c, _)| (*r, *c)))
            .chain(calc_iter)
    }
    pub fn apply(&self, sh: &mut Sheet) {
        if let Some((r, c, text)) = &self.header_fill {
            sh.set(
                *r,
                *c,
                Cell {
                    formula: None,
                    value: Value::Text(text.as_str().into()),
                },
            );
        }
        sh.tables[self.index].clone_from(&self.after);
        sh.tables_dirty = true;
        sh.filter_dirty |= self.after.filter != self.before.filter;
        if self.filter
            && let Some(f) = &mut sh.filter
        {
            f.range = self.after.range;
            sh.filter_dirty = true;
        }
        for (row, col, formula, style) in &self.fills {
            sh.set(
                *row,
                *col,
                Cell {
                    formula: Some(formula.clone().into()),
                    value: Value::Empty,
                },
            );
            if let Some(style) = style {
                sh.set_style(*row, *col, *style);
            }
        }
        if let Some(cc) = &self.calc_col {
            sh.fill_formula_column(
                cc.col,
                cc.first,
                cc.end,
                cc.anchor_row,
                cc.anchor_row,
                &cc.formula,
                cc.row_invariant,
            );
        }
        if let Some(dv) = &self.dv
            && sh.protection.is_none()
            && let Some(plan) = CellTransferPlan::for_table_auto_expand(
                sh,
                0,
                dv.row.saturating_sub(1),
                dv.row,
                dv.col,
                dv.col + dv.width - 1,
            )
        {
            // Automatic growth uses `TableAutoExpand` (`DataValidation => FillMissingOnly`)
            // so independently validated cells across the new row are never overwritten.
            dv.copied.paste_plan(sh, &plan);
        }
    }
}

impl SheetApp {
    fn record_table_edit_with_dv(
        &mut self,
        label: &str,
        deltas: Vec<sheetcore::undo::CellDelta>,
        rich: Vec<sheetcore::tx::CellRichDelta>,
        before: Table,
        after: Table,
        filter: bool,
        before_dv: Option<Vec<sheetcore::dv::DataValidation>>,
    ) {
        let si = self.sheet_idx;
        let mut refs = sheetcore::undo::MoveReferences::default();
        let mut scope = sheetcore::tx::RecalcScope::None;
        let mut deltas = deltas;
        if before.range != after.range
            && (filter || after.filter.is_some())
            && self.wb.prepare_table_filter_values(si, &mut deltas)
        {
            let sh = self.wb.sheet(si);
            let changed = if sh.has_active_in_place_advanced_filter() {
                // Keep the previous mask, including rows hidden by both filters.
                let prior = sh.hidden_rows.clone();
                let changed = self.wb.merge_table_filter_rows(si, &prior);
                refs.record_table_prior_visibility(Some(prior));
                changed
            } else {
                self.wb.refresh_sheet_filter_rows(si)
            };
            if changed {
                scope = self.visibility_scope_for_sheet(si);
            }
        }
        refs.record_table(self.wb.sheet(si).identity, before, after, filter);
        if let Some(old_dv) = before_dv {
            refs.record_pasted_dv(self.wb.sheet(si), old_dv);
            self.caches.invalid_gen = u64::MAX;
            self.editor.last_fill = None;
        }
        refs.install_cut_rich(&mut self.wb, rich);
        self.commit_move_references_tx(
            sheetcore::undo::Action {
                label: label.into(),
                deltas,
                focus: (si, self.sel.0, self.sel.1),
                merges: None,
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            None,
            refs,
            true,
            scope,
            false,
        );
    }

    pub(super) fn record_table_growth(
        &mut self,
        growth: TableGrowth,
        deltas: Vec<sheetcore::undo::CellDelta>,
        rich: Vec<sheetcore::tx::CellRichDelta>,
    ) {
        self.record_table_edit_with_dv(
            if growth.before.range == growth.after.range {
                "设置表格计算列"
            } else {
                "扩展表格"
            },
            deltas,
            rich,
            growth.before,
            growth.after,
            growth.filter,
            growth.dv.map(|dv| dv.before_dv),
        );
    }
}
