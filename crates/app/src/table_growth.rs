use crate::SheetApp;
use sheetcore::{Cell, Sheet, Value, table::Table};

struct TableDvGrowth {
    row: u32,
    col: u32,
    width: u32,
    copied: crate::clipboard::CopiedValidations,
    before_dv: Vec<sheetcore::dv::DataValidation>,
}

pub(super) struct TableGrowth {
    index: usize,
    before: Table,
    after: Table,
    filter: bool,
    header_fill: Option<(u32, u32, String)>,
    fills: Vec<(u32, u32, String, Option<u16>)>,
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
        let Some((index, table)) = Self::adjacent_table(sheet, row, col) else {
            return Self::calculated_column(sheet, row, col, entered);
        };
        let mut after = table.clone();
        let (r1, c1, r2, c2) = table.range;
        let mut fills = Vec::new();
        let mut header_fill = None;
        let mut dv = None;
        if row == r2 + 1 {
            after.range.2 = row;
            for (i, name) in table.columns.iter().enumerate() {
                let dest = c1 + i as u32;
                if dest == col || dest > c2 || sheet.get(row, dest).is_some_and(|v| !v.is_blank()) {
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
                let template_style = sheet
                    .explicit_style_of(r2, dest)
                    .filter(|_| sheet.explicit_style_of(row, dest).is_none());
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
            if extend_dv && r2 > r1 && sheet.protection.is_none() {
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
        if (first..=end).any(|r| r != row && sheet.get(r, col).is_some_and(|cell| !cell.is_blank()))
        {
            return None;
        }
        let name = table.columns.get((col - c1) as usize)?;
        let translated = |dest: u32| {
            sheetcore::refs::rewrite(
                formula,
                &sheetcore::refs::Shift {
                    own_sheet: sheet.name.clone(),
                    target_sheet: sheet.name.clone(),
                    translate: Some((i64::from(dest) - i64::from(row), 0)),
                    ..Default::default()
                },
            )
        };
        let mut after = table.clone();
        after.calculated_columns.insert(
            name.clone(),
            translated(first).trim_start_matches('=').to_owned(),
        );
        let fills = (first..=end)
            .filter(|&r| r != row)
            .map(|r| (r, col, translated(r), None))
            .collect::<Vec<_>>();
        if fills.is_empty() && &after == table {
            return None;
        }
        Some(Self {
            index,
            before: table.clone(),
            after,
            filter: false,
            header_fill: None,
            fills,
            dv: None,
        })
    }

    pub fn additional_cells(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.fills
            .iter()
            .map(|(r, c, _, _)| (*r, *c))
            .chain(self.header_fill.iter().map(|(r, c, _)| (*r, *c)))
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
        if let Some(dv) = &self.dv
            && sh.protection.is_none()
        {
            // Automatic growth only supplies missing rules. An ordinary paste would
            // erase independently validated cells across the entire new row.
            let right = dv.col + dv.width - 1;
            let mut covered: Vec<_> = sh.dv.iter().flat_map(|rule| &rule.ranges)
                .filter(|&&(r1, c1, r2, c2)| {
                    r1 <= dv.row && dv.row <= r2 && c1 <= right && c2 >= dv.col
                })
                .map(|&(_, c1, _, c2)| (c1, c2.min(right)))
                .collect();
            covered.sort_unstable();
            let mut mask = Vec::new();
            let mut left = dv.col;
            for (start, end) in covered {
                if left < start {
                    mask.push((dv.row, left, dv.row, start - 1));
                }
                left = left.max(end + 1);
            }
            if left <= right {
                mask.push((dv.row, left, dv.row, right));
            }
            dv.copied.paste(
                sh,
                dv.col,
                (1, dv.width),
                (1, dv.width),
                |_| dv.row,
                false,
                Some(&mask),
            );
        }
    }
}

impl SheetApp {
    pub(super) fn record_table_edit(
        &mut self,
        label: &str,
        deltas: Vec<sheetcore::undo::CellDelta>,
        rich: Vec<sheetcore::tx::CellRichDelta>,
        before: Table,
        after: Table,
        filter: bool,
    ) {
        self.record_table_edit_with_dv(label, deltas, rich, before, after, filter, None);
    }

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
        refs.record_table(self.wb.sheet(si).identity, before, after, filter);
        if let Some(old_dv) = before_dv {
            refs.record_pasted_dv(self.wb.sheet(si), old_dv);
            self.caches.invalid_gen = u64::MAX;
            self.editor.last_fill = None;
        }
        refs.install_cut_rich(&mut self.wb, rich);
        self.record_revision(label, &deltas);
        self.undo.push_with_move_references(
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
        );
        self.wb.dirty = true;
        self.doc_gen = self.doc_gen.wrapping_add(1);
    }

    pub(super) fn record_table_growth(
        &mut self,
        growth: TableGrowth,
        deltas: Vec<sheetcore::undo::CellDelta>,
        rich: Vec<sheetcore::tx::CellRichDelta>,
    ) {
        if growth.before.range != growth.after.range && (growth.filter || growth.after.filter.is_some()) {
            self.recalc_filter_hidden();
        }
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
