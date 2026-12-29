//! Source-to-destination geometry shared by ordinary and sparse cuts.
use super::Clip;
use sheetcore::{CellRef, Workbook};

pub(crate) struct CutRange {
    sheet: usize,
    source_name: String,
    destination_name: String,
    rect: (u32, u32, u32, u32),
    dest: (u32, u32),
    rows: Option<Vec<u32>>,
    dest_rows: Option<Vec<u32>>,
    pivot_report: bool,
}

/// A cut moves existing declarations. An aligned internal copy can create
/// a new declaration only after an independent destination overwrite check.
pub(super) struct ArrayPaste {
    pub(super) edits: Vec<sheetcore::undo::ArrayEdit>,
    pub(super) moved: Option<(sheetcore::Sheet, sheetcore::transfer::Rect, (u32, u32))>,
}

impl ArrayPaste {
    pub(super) fn plan(
        wb: &Workbook,
        dst: usize,
        movement: Option<&CutRange>,
        policy: &sheetcore::transfer::CellTransferPolicy,
        spills: &sheetcore::transfer::PasteSpills,
        shared: bool,
        keys: &[(u32, u32)],
        ranges: &[sheetcore::transfer::Rect],
    ) -> Result<Self, &'static str> {
        use sheetcore::transfer::{RegionCoverage, region_coverage};
        use sheetcore::undo::ArrayEdit;
        if let Some(mv) = movement {
            let source = wb.sheet(mv.sheet);
            let (r, c, r2, c2) = mv.rect;
            let touches_array = source.arrays.iter().any(|&(_, (t, l, b, y))| {
                t <= r2 && l <= c2 && b >= r && y >= c
                    && mv.rows.as_ref().is_none_or(|rows| {
                        rows.get(rows.partition_point(|&row| row < t)).is_some_and(|&row| row <= b)
                    })
            });
            if touches_array {
                let (dr, dc) = mv.dest;
                let contiguous = |rows: &Option<Vec<u32>>, start: u32| {
                    rows.as_ref().is_none_or(|rows| rows.len() as u32 == r2 - r + 1
                        && rows.iter().copied().eq(start..=start + (r2 - r)))
                };
                let target = (dr, dc, dr + (r2 - r), dc + (c2 - c));
                if !contiguous(&mv.rows, r) || !contiguous(&mv.dest_rows, dr)
                    || region_coverage(&[target], keys, ranges) != [RegionCoverage::Full]
                {
                    return Err("不能将数组公式剪切到不连续的区域");
                }
                if !policy.carries_dynamic_declaration() {
                    // Cut and paste values consumes the source array. The
                    // destination receives independent literals, including tails.
                    let removed = ArrayEdit::plan_overwrite(mv.sheet, source, &[], &[mv.rect])?;
                    let edits = if mv.sheet == dst {
                        ArrayEdit::plan_overwrite(dst, source, &[], &[mv.rect, target])?
                            .into_iter().collect()
                    } else {
                        removed.into_iter()
                            .chain(ArrayEdit::plan_overwrite(dst, wb.sheet(dst), keys, ranges)?)
                            .collect()
                    };
                    return Ok(Self { edits, moved: None });
                }
                let edits = ArrayEdit::plan_between_sheets(
                    mv.sheet, source, mv.rect, dst, wb.sheet(dst), target,
                )?;
                return Ok(Self { edits, moved: Some((source.clone(), mv.rect, mv.dest)) });
            }
        }
        let mut edit = ArrayEdit::plan_overwrite(dst, wb.sheet(dst), keys, ranges)?;
        if movement.is_none() {
            spills.add_copied_arrays(dst, wb.sheet(dst), &mut edit, shared)?;
        }
        Ok(Self {
            edits: edit.into_iter().collect(),
            moved: None,
        })
    }

    pub(super) fn changed(&self) -> bool {
        !self.edits.is_empty()
    }
}

impl CutRange {
    pub(crate) fn drag(wb: &Workbook, sheet: usize, rect: (u32,u32,u32,u32), dest: (u32,u32)) -> Self {
        Self::between(wb, sheet, rect, &wb.sheet(sheet).name, dest)
    }

    fn between(wb: &Workbook, sheet: usize, rect: (u32,u32,u32,u32), destination: &str, dest: (u32,u32)) -> Self {
        Self { sheet, source_name: wb.sheet(sheet).name.clone(), destination_name: destination.to_owned(), rect, dest,
            rows: None, dest_rows: None, pivot_report: false }
    }

    pub(crate) fn pivot_report(wb: &Workbook, sheet: usize, rect: (u32,u32,u32,u32), destination: &str, dest: (u32,u32)) -> Self {
        Self { pivot_report: true, ..Self::between(wb, sheet, rect, destination, dest) }
    }

    pub(super) fn new(
        clip: &Clip,
        wb: &Workbook,
        si: usize,
        dest: (u32, u32),
        dest_rows: Option<Vec<u32>>,
    ) -> Self {
        Self {
            sheet: clip.sheet,
            source_name: wb.sheet(clip.sheet).name.clone(),
            destination_name: wb.sheet(si).name.clone(),
            rect: clip.rect,
            dest,
            dest_rows,
            rows: clip.source_rows.clone(),
            pivot_report: false,
        }
    }

    fn rewrite(&self, f: &str, own: &str, formula_moves: bool, qualify: bool) -> String {
        let dr = i64::from(self.dest.0) - i64::from(self.rect.0);
        let dc = i64::from(self.dest.1) - i64::from(self.rect.1);
        if self.pivot_report {
            return sheetcore::refs::relocate_pivot_report(
                f, own, &self.source_name, self.rect, &self.destination_name, dr, dc,
                formula_moves, qualify,
            );
        }
        sheetcore::refs::relocate_mapped_rows(
            f,
            own,
            &self.source_name,
            self.rect,
            &self.destination_name,
            dr,
            dc,
            self.rows.as_deref(),
            self.dest_rows.as_deref(),
            formula_moves,
            qualify,
        )
    }

    pub(crate) fn moved_formula(&self, f: &str) -> String {
        self.rewrite(f, &self.source_name, true, false)
    }

    pub(crate) fn to_external_ref_change(&self) -> sheetcore::xlinks::ExternalRefChange {
        let dr = i64::from(self.dest.0) - i64::from(self.rect.0);
        let dc = i64::from(self.dest.1) - i64::from(self.rect.1);
        sheetcore::xlinks::ExternalRefChange::MoveRange {
            src_sheet: self.source_name.clone(),
            src_rect: self.rect,
            dst_sheet: self.destination_name.clone(),
            dr,
            dc,
            rows: self.rows.clone(),
            dest_rows: self.dest_rows.clone(),
        }
    }

    pub(crate) fn external_formulas(
        &self,
        wb: &Workbook,
        dest_sheet: usize,
        end: (u32, u32),
    ) -> Vec<(usize, u32, u32, String)> {
        let mut out = Vec::new();
        for (si, sh) in wb.sheets.iter().enumerate() {
            for (CellRef { row, col }, view) in sh.formula_cells() {
                let Some(fref) = view.formula_ref() else { continue };
                if si == self.sheet
                    && (self.rect.0..=self.rect.2).contains(&row)
                    && (self.rect.1..=self.rect.3).contains(&col)
                    && self
                        .rows
                        .as_ref()
                        .is_none_or(|v| v.binary_search(&row).is_ok())
                {
                    continue;
                }
                if si == dest_sheet
                    && (self.dest.0..=end.0).contains(&row)
                    && (self.dest.1..=end.1).contains(&col)
                    && self
                        .dest_rows
                        .as_ref()
                        .is_none_or(|rows| rows.binary_search(&row).is_ok())
                {
                    continue;
                }
                let f = fref.as_cow();
                let new = self.rewrite(f.as_ref(), &sh.name, false, false);
                if new != f.as_ref() {
                    out.push((si, row, col, new));
                }
            }
        }
        out
    }

    /// Plan both sides before clearing any source cells, including intersecting cuts.
    pub(crate) fn rich_changes_for_policy(
        &self,
        wb: &Workbook,
        dst: usize,
        policy: &sheetcore::transfer::CellTransferPolicy,
    ) -> Vec<sheetcore::tx::CellRichDelta> {
        let values_only = policy.strips_rich_text();
        self.rich_changes(wb, dst, values_only)
    }

    /// Plan both sides before clearing any source cells, including intersecting cuts.
    pub(crate) fn rich_changes(&self, wb: &Workbook, dst: usize, values_only: bool) -> Vec<sheetcore::tx::CellRichDelta> {
        use std::collections::BTreeMap;
        let (r1,c1,r2,c2)=self.rect;
        let (dr,dc)=self.dest;
        let height=self.rows.as_ref().map_or(r2-r1+1,|rows| rows.len() as u32);
        let mut edits=BTreeMap::new();
        let mut incoming=Vec::new();
        for (&(r,c),runs) in &wb.sheet(self.sheet).rich {
            if !(r1..=r2).contains(&r) || !(c1..=c2).contains(&c) { continue; }
            let index=if let Some(rows)=&self.rows {
                let Ok(i)=rows.binary_search(&r) else {continue}; i as u32
            } else {r-r1};
            edits.insert((self.sheet,r,c),None);
            if !values_only {
                let physical=self.dest_rows.as_ref().map_or(dr+index,|rows| rows[index as usize]);
                incoming.push(((dst,physical,dc+c-c1),Some(runs.clone())));
            }
        }
        for &(r,c) in wb.sheet(dst).rich.keys() {
            if (dc..=dc+c2-c1).contains(&c) && self.dest_rows.as_ref()
                .map_or((dr..dr+height).contains(&r),|rows|rows.binary_search(&r).is_ok()) {
                edits.insert((dst,r,c),None);
            }
        }
        edits.extend(incoming);
        edits.into_iter().map(|((sheet,row,col),after_runs)| {
            let sh=wb.sheet(sheet);
            sheetcore::tx::CellRichDelta {
                sheet,row,col,
                before_cell:sh.get(row,col).map(|c|c.into_owned()).unwrap_or_default(),
                after_cell:Default::default(),before_runs:sh.rich.get(&(row,col)).cloned(),after_runs,
            }
        }).collect()
    }

    pub(super) fn link_changes_for_policy(
        &self,
        wb: &Workbook,
        dst: usize,
        policy: &sheetcore::transfer::CellTransferPolicy,
    ) -> Vec<sheetcore::hyperlinks::LinkChange> {
        let values_only = policy.mode_for(sheetcore::transfer::CellAttribute::Hyperlink)
            != sheetcore::transfer::AttributeTransferMode::Move;
        sheetcore::hyperlinks::cut_links(
            wb,
            self.sheet,
            self.rect,
            dst,
            self.dest,
            self.rows.as_deref(),
            self.dest_rows.as_deref(),
            values_only,
        )
    }

    /// `follow_protected`: see [`crate::SheetApp::follows_moves_on_protected_sheets`].
    pub(crate) fn workbook_references(
        &self,
        wb: &Workbook,
        follow_protected: bool,
    ) -> sheetcore::undo::MoveReferences {
        let split_rows = sheetcore::undo::has_row_gaps(self.rows.as_deref())
            || sheetcore::undo::has_row_gaps(self.dest_rows.as_deref());
        let mut refs = sheetcore::undo::MoveReferences::plan(wb, split_rows, follow_protected, |f, own| {
            self.rewrite(f, own, false, true)
        });
        if !self.pivot_report
            && let Some(destination) = wb.sheets.iter().find(|sh| sh.name == self.destination_name)
        {
            let (r1, c1, r2, c2) = self.rect;
            let (dr, dc) = self.dest;
            let height = self.rows.as_ref().map_or(r2 - r1 + 1, |rows| rows.len() as u32);
            refs.plan_cut_pictures(
                wb.sheet(self.sheet),
                destination,
                |r, c| {
                    if !(r1..=r2).contains(&r) || !(c1..=c2).contains(&c) {
                        return None;
                    }
                    let index = match &self.rows {
                        Some(rows) => rows.binary_search(&r).ok()? as u32,
                        None => r - r1,
                    };
                    let row = match &self.dest_rows {
                        Some(rows) => *rows.get(index as usize)?,
                        None => dr + index,
                    };
                    Some((row, dc + c - c1))
                },
                |r, c| {
                    (dc..=dc + c2 - c1).contains(&c)
                        && self.dest_rows.as_ref().map_or((dr..dr + height).contains(&r), |rows| {
                            rows.binary_search(&r).is_ok()
                        })
                },
            );
        }
        refs
    }
}
