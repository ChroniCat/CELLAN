//! Default styles removed by a conditional clear. The inverse carries the actual
//! styles, not the source workbook's IDs. No per-cell expansion even on whole sheets.
use super::*;
use crate::{layout::AxisStyles, sync::AxisStyleSpanPatch};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct AxisClear(AxisStyleSpanPatch);

impl AxisClear {
    pub(super) fn between(wb: &Workbook, a: &Sheet, b: &Sheet) -> Option<Self> {
        let mut patch = AxisStyleSpanPatch::default();
        let mut palette = std::collections::HashMap::<u16, u16>::new();
        for (before, after, out) in [
            (&a.row_styles, &b.row_styles, &mut patch.rows),
            (&a.col_styles, &b.col_styles, &mut patch.cols),
        ] {
            if before == after { continue; }
            let mut retained = 0usize;
            for old in before.spans() {
                let mut push = |lo, hi| -> Option<()> {
                    if lo > hi { return Some(()); }
                    let id = old.style_id;
                    let ix = if let Some(&ix) = palette.get(&id) {
                        ix
                    } else {
                        // The existing axis span wire does not carry XF theme/pattern extras.
                        if StyleExtras::read(wb, id) != StyleExtras::default() { return None; }
                        let ix = u16::try_from(patch.palette.len()).ok()?;
                        patch.palette.push(wb.styles.get(id).clone());
                        palette.insert(id, ix);
                        ix
                    };
                    out.push((lo, hi, Some(ix)));
                    Some(())
                };
                let mut next = old.start;
                for keep in after.spans_in_range(old.start, old.end) {
                    if keep.style_id != old.style_id { return None; }
                    if next < keep.start { push(next, keep.start - 1)?; }
                    next = keep.end.checked_add(1)?;
                    retained += (keep.end - keep.start + 1) as usize;
                }
                push(next, old.end)?;
            }
            // A clear can only remove defaults. It cannot add or replace one.
            if retained != after.len() { return None; }
        }
        Some(Self(patch))
    }

    pub(super) fn valid(&self) -> bool {
        let p = &self.0;
        p.is_within_limits() && !p.is_empty()
            && p.palette.iter().all(valid_style)
            && [&p.rows, &p.cols].into_iter().all(|runs| {
                runs.len() <= MAX_ENTRIES && runs.iter().all(|r| r.2.is_some())
                    && runs.windows(2).all(|r| r[0].1 < r[1].0)
            })
    }

    pub(super) fn matches(&self, wb: &Workbook, sh: &Sheet, forward: bool) -> bool {
        let p = &self.0;
        let check = |axis: &AxisStyles, runs: &[(u32, u32, Option<u16>)]| {
            runs.iter().all(|&(lo, hi, ix)| {
                if !forward { return !axis.intersects_range(lo, hi); }
                // Compare semantic styles so each endpoint can use its own local palette.
                axis.count_in_range(lo, hi) == (hi - lo + 1) as usize
                    && axis.spans_in_range(lo, hi).all(|s| {
                        ix.and_then(|i| p.palette.get(i as usize)) == Some(wb.styles.get(s.style_id))
                            && StyleExtras::read(wb, s.style_id) == StyleExtras::default()
                    })
            })
        };
        sh.protection.is_none() && check(&sh.row_styles, &p.rows) && check(&sh.col_styles, &p.cols)
    }

    pub(super) fn apply(&self, wb: &mut Workbook, sheet: usize, forward: bool) {
        let ids: Vec<_> = self.0.palette.iter()
            .map(|style| if forward { 0 } else { wb.styles.intern(style.clone()) }).collect();
        let resolve = |&(lo, hi, ix): &(u32, u32, Option<u16>)| {
            (lo, hi, ix.map_or(0, |i| ids[i as usize]))
        };
        let sh = wb.sheet_mut(sheet);
        sh.set_row_styles_ranges(self.0.rows.iter().map(resolve));
        sh.set_col_styles_ranges(self.0.cols.iter().map(resolve));
    }

    pub(super) fn estimated_bytes(&self) -> usize {
        use std::mem::size_of;
        size_of::<Self>() + (self.0.rows.capacity() + self.0.cols.capacity()) * size_of::<(u32,u32,Option<u16>)>()
            + self.0.palette.capacity() * size_of::<CellStyle>()
            + self.0.palette.iter().map(crate::undo::estimate_cell_style_bytes).sum::<usize>()
    }
}

impl PasteSheet {
    pub fn clears_axis_styles(&self) -> bool { self.axis_clear.is_some() }

    pub fn axis_styles_before_clear(&self) -> Option<&AxisStyleSpanPatch> {
        self.axis_clear.as_ref().map(|a| &a.0)
    }

    pub(super) fn clears_axis_at(&self, r: u32, c: u32) -> bool {
        self.axis_clear.as_ref().is_some_and(|a| a.0.contains_row(r) || a.0.contains_col(c))
    }

    /// Host watermark for subsequent full and delta snapshots.
    pub fn axis_style_update(&self, forward: bool) -> Option<AxisStyleSpanPatch> {
        let old = &self.axis_clear.as_ref()?.0;
        if !forward { return Some(old.clone()); }
        let cleared = |&(lo, hi, _): &(u32, u32, Option<u16>)| (lo, hi, None);
        Some(AxisStyleSpanPatch {
            rows: old.rows.iter().map(cleared).collect(),
            cols: old.cols.iter().map(cleared).collect(),
            palette: Vec::new(),
        })
    }
}
