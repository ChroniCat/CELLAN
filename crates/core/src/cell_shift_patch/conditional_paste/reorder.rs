//! Sorting and duplicate removal depend on kept rows and blanks as well as changed cells.
use super::*;
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct ReorderGuard {
    pub rect: Rect,
    pub dedup: bool,
    before: [u8; 32],
    after: [u8; 32],
    formula_values: [u8; 32],
}

fn formula_values(sheet: &Sheet, rect: Rect) -> [u8; 32] {
    let mut hash = Sha256::new();
    let mut bytes = Vec::new();
    for (p, v) in sheet
        .iter_rect_views(rect)
        .filter(|(_, v)| v.formula().is_some())
    {
        bytes.clear();
        serde_json::to_writer(
            &mut bytes,
            &((p.row, p.col), ValueWire::from(v.value().as_ref())),
        )
        .expect("serializable formula result");
        hash.update(&bytes);
    }
    hash.finalize().into()
}

fn baseline(wb: &Workbook, si: usize, rect: Rect) -> ([u8; 32], bool) {
    let sheet = wb.sheet(si);
    let (r1, c1, r2, c2) = rect;
    let inside = |p: &CellRef| (r1..=r2).contains(&p.row) && (c1..=c2).contains(&p.col);
    let mut points: BTreeSet<_> = sheet.iter_rect_views(rect).map(|(p, _)| p).collect();
    points.extend(sheet.styles.iter_rect(rect).map(|(p, _)| p));
    points.extend(
        sheet
            .notes
            .keys()
            .chain(sheet.threads.keys())
            .copied()
            .filter(inside),
    );
    points.extend(
        sheet
            .rich
            .keys()
            .map(|&(r, c)| CellRef::new(r, c))
            .filter(inside),
    );
    for (&(r, c), link) in sheet.hyperlinks.iter() {
        if r <= r2
            && c <= c2
            && r.saturating_add(link.span.0) >= r1
            && c.saturating_add(link.span.1) >= c1
        {
            points.insert(CellRef::new(r, c));
        }
    }
    let mut inputs = Sha256::new();
    let mut bytes = Vec::new();
    // Style indices are local to each participant. Hash the resolved axis styles
    // which determine moved cells' appearance, including a previously blank cell.
    for (tag, styles, first, last) in [
        (0u8, &sheet.row_styles, r1, r2),
        (1, &sheet.col_styles, c1, c2),
    ] {
        let mut indices: Vec<_> = styles
            .iter()
            .filter(|(index, _)| (first..=last).contains(index))
            .collect();
        indices.sort_unstable_by_key(|(index, _)| **index);
        for (&index, &id) in indices {
            bytes.clear();
            serde_json::to_writer(
                &mut bytes,
                &(tag, index, wb.styles.get(id), StyleExtras::read(wb, id)),
            )
            .expect("serializable axis style");
            inputs.update(&bytes);
        }
    }
    let mut declared = false;
    for p in points {
        let pos = (p.row, p.col);
        let input = ShiftValue::read(sheet, p.row, p.col);
        bytes.clear();
        serde_json::to_writer(
            &mut bytes,
            &(
                pos,
                input,
                style_parts(wb, si, p.row, p.col),
                sheet.notes.get(&p),
                sheet.threads.get(&p),
                sheet.rich.get(&pos),
                sheet.hyperlinks.get(&pos),
            ),
        )
        .expect("serializable cell inputs");
        inputs.update(&bytes);
        // Keep ordinary Gen 6 digests stable. A declaration on a retained
        // row is also part of the sort's input, even if that row never moves.
        if sheet.is_declared_dynamic_formula(p.row, p.col) {
            declared = true;
            inputs.update(b"dynamic");
        }
    }
    (inputs.finalize().into(), declared)
}

impl ReorderGuard {
    pub(super) fn matches(&self, wb: &Workbook, si: usize, forward: bool) -> bool {
        baseline(wb, si, self.rect).0 == if forward { self.before } else { self.after }
    }
}

impl ConditionalPastePatch {
    pub fn between_reorder(
        before: &Workbook,
        after: &Workbook,
        si: usize,
        rect: Rect,
        dedup: bool,
    ) -> Option<Self> {
        let mut patch = Self::between(before, after, si, false, false)?;
        patch.carry_manual_formula_values(before, after);
        let (prior, old_declared) = baseline(before, si, rect);
        let (next, new_declared) = baseline(after, si, rect);
        if old_declared || new_declared {
            patch.declarations.get_or_insert_with(Vec::new);
        }
        patch.reorder = Some(ReorderGuard {
            rect,
            dedup,
            before: prior,
            after: next,
            formula_values: formula_values(before.sheet(si), rect),
        });
        patch.wire_valid().then_some(patch)
    }

    pub fn reorder_is_sort(&self) -> bool {
        self.reorder.as_ref().is_some_and(|g| !g.dedup)
    }

    pub fn reorder_rect(&self) -> Option<Rect> {
        self.reorder.as_ref().map(|g| g.rect)
    }

    pub fn reorder_formula_values_match(&self, wb: &Workbook) -> bool {
        self.reorder
            .as_ref()
            .is_none_or(|g| formula_values(wb.sheet(self.destination), g.rect) == g.formula_values)
    }
}
