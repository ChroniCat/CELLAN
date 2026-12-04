//! Resolve worksheet and ListObject filters without copying or swapping their criteria.
use crate::{
    Sheet, layout::HiddenIndices, model::DateSystem, sort_filter::Filter, style::StyleTable,
};

type Rect = (u32, u32, u32, u32);

impl Sheet {
    pub fn filters(&self) -> impl Iterator<Item = &Filter> {
        let primary = self.filter.as_ref().map(|f| f.range);
        self.filter
            .iter()
            .chain(self.tables.iter().filter_map(move |t| {
                let filter = t.filter.as_deref()?;
                (Some(filter.range) != primary && t.filter_range() == Some(filter.range))
                    .then_some(filter)
            }))
    }

    pub fn filter_at(&self, row: u32, col: u32) -> Option<&Filter> {
        self.filters().find(|f| {
            let (top, left, bottom, right) = f.range;
            (top..=bottom).contains(&row) && (left..=right).contains(&col)
        })
    }

    pub fn filter_for_range(&self, range: Rect) -> Option<&Filter> {
        self.filters().find(|f| f.range == range)
    }

    pub fn filter_for_range_mut(&mut self, range: Rect) -> Option<&mut Filter> {
        if self.filter.as_ref().is_some_and(|f| f.range == range) {
            return self.filter.as_mut();
        }
        self.tables
            .iter_mut()
            .find(|t| t.filter_range() == Some(range))?
            .filter
            .as_deref_mut()
            .filter(|f| f.range == range)
    }

    /// Free the worksheet slot without disabling a table created by an older version.
    pub fn separate_table_filter(&mut self) {
        if let Some(f) = &self.filter
            && let Some(t) = self
                .tables
                .iter_mut()
                .find(|t| t.filter_range() == Some(f.range))
        {
            t.filter = self.filter.take().map(Box::new);
        }
    }

    /// Reject stale menu and collaboration actions after a rename, move or resize.
    pub fn set_table_filter(&mut self, name: &str, range: Rect, filter: Option<Filter>) -> bool {
        if filter.as_ref().is_some_and(|f| f.range != range) {
            return false;
        }
        let single = self.tables.len() == 1;
        let Some(table) = self
            .tables
            .iter_mut()
            .find(|t| t.name == name && t.filter_range() == Some(range))
        else {
            return false;
        };
        if self.filter.as_ref().is_some_and(|f| f.range == range)
            || (single && table.filter.is_none() && self.filter.is_none())
        {
            self.filter = filter;
            table.filter = None;
        } else {
            table.filter = filter.map(Box::new);
        }
        self.filter_dirty = true;
        true
    }

    /// Hidden rows are sheet-wide. Manual hiding remains in hidden_rows_user.
    pub fn filtered_rows(&self, styles: &StyleTable, sys: DateSystem) -> HiddenIndices {
        let mut active = self.filters().filter(|f| f.has_any_active());
        let Some(first) = active.next() else {
            return HiddenIndices::default();
        };
        let first = first.hidden_row_intervals_with_styles(self, styles, sys);
        let Some(second) = active.next() else {
            return first;
        };
        let mut intervals = first.intervals().to_vec();
        for f in std::iter::once(second).chain(active) {
            intervals.extend_from_slice(
                f.hidden_row_intervals_with_styles(self, styles, sys)
                    .intervals(),
            );
        }
        HiddenIndices::from_intervals(intervals)
    }
}

impl crate::table::Table {
    /// Column metadata is reordered before the table's new coordinates are installed.
    pub(crate) fn remap_filter_columns(&mut self, order: &[Option<usize>]) {
        if let Some(f) = self.filter.as_deref_mut() {
            let left = f.range.1;
            let mut positions = vec![None; self.columns.len()];
            for (dest, source) in order.iter().enumerate() {
                if let Some(&old) = source.as_ref()
                    && let Some(slot) = positions.get_mut(old)
                {
                    *slot = Some(left + dest as u32);
                }
            }
            f.remap_criteria(|col| {
                positions
                    .get(col.checked_sub(left)? as usize)
                    .copied()
                    .flatten()
            });
        }
    }

    pub fn sync_filter_bounds(&mut self) -> bool {
        let range = self.filter_range();
        let Some(f) = self.filter.as_deref_mut() else {
            return false;
        };
        let Some(range) = range else {
            self.filter = None;
            return true;
        };
        if f.range == range {
            return false;
        }
        if (f.range.1, f.range.3) != (range.1, range.3) {
            let old_left = f.range.1;
            f.remap_criteria(|c| {
                range
                    .1
                    .checked_add(c.checked_sub(old_left)?)
                    .filter(|&x| x <= range.3)
            });
        }
        f.range = range;
        true
    }
}

impl Filter {
    fn remap_criteria(&mut self, map: impl Fn(u32) -> Option<u32>) {
        macro_rules! remap {
            ($field:ident) => {
                if !self.$field.is_empty() {
                    self.$field = std::mem::take(&mut self.$field)
                        .into_iter()
                        .filter_map(|(c, v)| Some((map(c)?, v)))
                        .collect();
                }
            };
        }
        remap!(allows);
        remap!(criteria);
        remap!(date_groups);
        remap!(color_filters);
        remap!(multi_color_filters);
        remap!(top_filters);
        remap!(dynamic_filters);
    }
}

impl crate::Workbook {
    /// Refresh after moving cells and table columns, including dropping the last
    /// filtered column. A manual hide belongs to a separate set of rows.
    pub fn refresh_table_filter_rows(&mut self, sheet: usize) {
        let Some(sh) = self.sheets.get_mut(sheet) else {
            return;
        };
        if sh.tables.iter().any(|t| {
            t.filter.is_some()
                || sh
                    .filter
                    .as_ref()
                    .is_some_and(|f| t.filter_range() == Some(f.range))
        }) || (sh.tables_dirty && sh.filter_dirty && !sh.hidden_rows.is_empty())
        {
            let hidden = sh.filtered_rows(&self.styles, self.date_system);
            if sh.hidden_rows != hidden {
                sh.hidden_rows = hidden;
                sh.filter_dirty = true;
            }
        }
    }
}
