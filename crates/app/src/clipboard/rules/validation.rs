use super::{
    Rect, compact, mapped_ranges, physical_runs, remaining_ranges, repeated, target_ranges,
    touches_cuts,
};
use sheetcore::{
    Sheet,
    dv::{DataValidation, DvKind},
    transfer::{AttributeTransferMode, CellAttribute, CellTransferPlan, compact_row_bands},
};
use std::borrow::Cow;

#[derive(Clone, Default, PartialEq)]
pub(crate) struct CopiedValidations(Vec<CopiedValidation>);

#[derive(Clone, PartialEq)]
struct CopiedValidation {
    rule: DataValidation,
    // Each DV rectangle has its own formula origin, even when several share a rule.
    ranges: Vec<((u32, u32), Rect)>,
}

impl CopiedValidations {
    pub(in crate::clipboard) fn bound(&self, owner: Option<&mut crate::clipboard::cross_book::CrossBookPasteSession>) -> Cow<'_,Self> {
        let Some(owner) = owner else { return Cow::Borrowed(self); };
        let mut out = self.clone();
        for item in &mut out.0 {
            let rule = &mut item.rule;
            for f in [&mut rule.f1,&mut rule.f2] {
                if f.contains('!') && !literal_list(rule.kind,f) {
                    *f = owner.rewrite_deferred_qualifiers(f);
                }
            }
        }
        Cow::Owned(out)
    }

    pub(crate) fn capture(
        sh: &Sheet,
        rect: Rect,
        rows: Option<&[u32]>,
        cols: Option<&[u32]>,
    ) -> Self {
        let mut captured = Vec::new();
        for rule in &sh.dv {
            let ranges: Vec<_> = rule
                .ranges
                .iter()
                .filter_map(|&(a, b, c, d)| {
                    let (r, s) = compact(a, c, (rect.0, rect.2), rows)?;
                    let (x, y) = compact(b, d, (rect.1, rect.3), cols)?;
                    Some(((a, b), (r, x, s, y)))
                })
                .collect();
            if !ranges.is_empty() {
                let mut rule = rule.clone();
                rule.ranges = Vec::new();
                captured.push(CopiedValidation { rule, ranges });
            }
        }
        Self(captured)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn rotate_rows(&self, tile_h: u32, offset: u32) -> Self {
        let offset = if tile_h <= 1 { 0 } else { offset % tile_h };
        if offset == 0 || self.0.is_empty() {
            return self.clone();
        }
        let out = self
            .0
            .iter()
            .map(|entry| {
                let mut ranges = Vec::with_capacity(entry.ranges.len());
                for &(origin, (a, b, c, d)) in &entry.ranges {
                    for (na, nc) in rotate_interval(a, c, tile_h, offset) {
                        ranges.push((origin, (na, b, nc, d)));
                    }
                }
                CopiedValidation {
                    rule: entry.rule.clone(),
                    ranges,
                }
            })
            .collect();
        Self(out)
    }

    pub(crate) fn rotate_cols(&self, tile_w: u32, offset: u32) -> Self {
        let offset = if tile_w <= 1 { 0 } else { offset % tile_w };
        if offset == 0 || self.0.is_empty() {
            return self.clone();
        }
        let out = self
            .0
            .iter()
            .map(|entry| {
                let mut ranges = Vec::with_capacity(entry.ranges.len());
                for &(origin, (a, b, c, d)) in &entry.ranges {
                    for (nb, nd) in rotate_interval(b, d, tile_w, offset) {
                        ranges.push((origin, (a, nb, c, nd)));
                    }
                }
                CopiedValidation {
                    rule: entry.rule.clone(),
                    ranges,
                }
            })
            .collect();
        Self(out)
    }

    pub(crate) fn touches_row_intervals(
        &self,
        dest: &Sheet,
        col: u32,
        dst_w: u32,
        intervals: &[(u32, u32)],
    ) -> bool {
        if intervals.is_empty() || dst_w == 0 {
            return false;
        }
        if !self.is_empty() {
            return true;
        }
        if dest.dv.is_empty() {
            return false;
        }
        let cuts: Vec<Rect> = intervals
            .iter()
            .map(|&(r1, r2)| (r1, col, r2, col + dst_w - 1))
            .collect();
        dest.dv
            .iter()
            .flat_map(|rule| &rule.ranges)
            .any(|&r| touches_cuts(r, &cuts))
    }

    pub(crate) fn paste_row_intervals(
        &self,
        sh: &mut Sheet,
        col: u32,
        tile_w: u32,
        dst_w: u32,
        intervals: &[(u32, u32)],
    ) {
        if intervals.is_empty() || tile_w == 0 || dst_w == 0 {
            return;
        }
        let cuts: Vec<Rect> = intervals
            .iter()
            .map(|&(r1, r2)| (r1, col, r2, col + dst_w - 1))
            .collect();
        remove_validations(sh, &cuts);
        for entry in &self.0 {
            let mut incoming = Vec::new();
            for &(origin, (_, b, _, d)) in &entry.ranges {
                let columns = repeated(b, d, tile_w, dst_w);
                for &(r1, r2) in intervals {
                    for &(left, right) in &columns {
                        let part = (r1, col + left, r2, col + right);
                        let bounds = bounds_at(&entry.rule, origin, (part.0, part.1), &sh.name, None);
                        push_rule(&mut incoming, &entry.rule, part, bounds);
                    }
                }
            }
            sh.dv_dirty |= !incoming.is_empty();
            append_coalesced(&mut sh.dv, incoming, &sh.name);
        }
    }

    pub(crate) fn touches_horizontal_intervals(
        sh: &Sheet,
        src_col: u32,
        dst_c1: u32,
        dst_c2: u32,
        intervals: &[(u32, u32)],
    ) -> bool {
        if intervals.is_empty() || dst_c1 > dst_c2 || sh.dv.is_empty() {
            return false;
        }
        let src_cuts: Vec<Rect> = intervals
            .iter()
            .map(|&(r1, r2)| (r1, src_col, r2, src_col))
            .collect();
        let dst_cuts: Vec<Rect> = intervals
            .iter()
            .map(|&(r1, r2)| (r1, dst_c1, r2, dst_c2))
            .collect();
        sh.dv
            .iter()
            .flat_map(|rule| &rule.ranges)
            .any(|&r| touches_cuts(r, &src_cuts) || touches_cuts(r, &dst_cuts))
    }

    pub(crate) fn fill_horizontal_intervals(
        sh: &mut Sheet,
        src_col: u32,
        dst_c1: u32,
        dst_c2: u32,
        intervals: &[(u32, u32)],
    ) {
        if intervals.is_empty() || dst_c1 > dst_c2 {
            return;
        }
        let dst_w = dst_c2 - dst_c1 + 1;
        let captured: Vec<_> = intervals
            .iter()
            .map(|&(r1, r2)| (r1, r2, Self::capture(sh, (r1, src_col, r2, src_col), None, None)))
            .collect();
        for (r1, r2, dv) in captured {
            let h = r2 - r1 + 1;
            dv.paste(sh, dst_c1, (h, 1), (h, dst_w), |i| r1 + i, false, None);
        }
    }

    pub(crate) fn touches(
        &self,
        dest: &Sheet,
        col: u32,
        tile: (u32, u32),
        size: (u32, u32),
        at: impl Fn(u32) -> u32,
        transpose: bool,
        mask: Option<&[Rect]>,
    ) -> bool {
        if !self.is_empty()
            && (mask.is_none()
                || self.0.iter().any(|entry| {
                    entry.ranges.iter().any(|(_, rect)| {
                        !mapped_ranges(
                            std::slice::from_ref(rect),
                            col,
                            tile,
                            size,
                            &at,
                            transpose,
                            mask,
                        )
                        .is_empty()
                    })
                }))
        {
            return true;
        }
        if dest.dv.is_empty() {
            return false;
        }
        let cuts = mask.map_or_else(|| Cow::Owned(target_ranges(col, size, &at)), Cow::Borrowed);
        dest.dv
            .iter()
            .flat_map(|rule| &rule.ranges)
            .any(|&r| touches_cuts(r, &cuts))
    }

    pub(crate) fn touches_plan(&self, dest: &Sheet, plan: &CellTransferPlan) -> bool {
        if !plan.policy.writes_data_validation()
            || plan.dest_height() == 0
            || plan.dest_width() == 0
        {
            return false;
        }
        if !self.is_empty()
            && (plan.write_mask.is_none()
                || self.0.iter().any(|entry| {
                    entry
                        .ranges
                        .iter()
                        .any(|(_, rect)| !plan.map_source_rects(std::slice::from_ref(rect)).is_empty())
                }))
        {
            return true;
        }
        if dest.dv.is_empty() || plan.policy.fills_missing_dv_only() {
            return false;
        }
        let cuts = plan.target_rects();
        dest.dv
            .iter()
            .flat_map(|rule| &rule.ranges)
            .any(|&r| touches_cuts(r, &cuts))
    }

    pub(crate) fn paste_plan(&self, sh: &mut Sheet, plan: &CellTransferPlan) {
        let mode = plan.policy.mode_for(CellAttribute::DataValidation);
        if !mode.writes_destination() || plan.dest_height() == 0 || plan.dest_width() == 0 {
            return;
        }
        let fallback_mask = (mode == AttributeTransferMode::FillMissingOnly
            && plan.write_mask.is_none())
        .then(|| sheetcore::transfer::fill_missing_dv_mask(sh, &plan.target_rects()));
        let compacted_mask = plan
            .write_mask
            .as_deref()
            .or(fallback_mask.as_deref())
            .map(compact_row_bands);
        let mask_ref = compacted_mask.as_deref();
        if let Some([]) = mask_ref {
            return;
        }
        let cuts = match mask_ref {
            Some(mask) => Cow::Borrowed(mask),
            None => Cow::Owned(plan.target_rects()),
        };
        if mode == AttributeTransferMode::Clear {
            remove_validations(sh, &cuts);
            return;
        }
        remove_validations(sh, &cuts);
        for entry in &self.0 {
            let mut incoming = Vec::new();
            for &(origin, rect) in &entry.ranges {
                let dest = sheetcore::transfer::mapped_ranges_with_rows(
                    &[rect],
                    plan.dst_col,
                    (plan.tile_height, plan.tile_width),
                    (plan.dest_height(), plan.dest_width()),
                    &plan.dst_rows,
                    plan.transpose,
                    mask_ref,
                );
                for part in dest {
                    let bounds = bounds_at(&entry.rule, origin, (part.0, part.1), &sh.name, None);
                    push_rule(&mut incoming, &entry.rule, part, bounds);
                }
            }
            sh.dv_dirty |= !incoming.is_empty();
            append_coalesced(&mut sh.dv, incoming, &sh.name);
        }
    }

    pub(crate) fn touches_multi(
        &self,
        dest: &[DataValidation],
        target: &sheetcore::transfer::MultiPasteTarget,
        tile: (u32, u32),
        transpose: bool,
        mask: Option<&[Rect]>,
    ) -> bool {
        if !self.is_empty()
            && (mask.is_none()
                || self.0.iter().any(|entry| {
                    entry.ranges.iter().any(|(_, rect)| {
                        !target
                            .map_source_rects(std::slice::from_ref(rect), tile, transpose, mask)
                            .is_empty()
                    })
                }))
        {
            return true;
        }
        if dest.is_empty() {
            return false;
        }
        let cuts = match mask {
            Some(m) => Cow::Borrowed(m),
            None => Cow::Owned(target.disjoint_physical_rects()),
        };
        dest.iter()
            .flat_map(|rule| &rule.ranges)
            .any(|&r| touches_cuts(r, &cuts))
    }

    pub(crate) fn build_pasted_multi(
        &self,
        dest: &[DataValidation],
        sheet_name: &str,
        target: &sheetcore::transfer::MultiPasteTarget,
        tile: (u32, u32),
        transpose: bool,
        mask: Option<&[Rect]>,
    ) -> Vec<DataValidation> {
        let compacted_mask = mask.map(compact_row_bands);
        let mask_ref = compacted_mask.as_deref();
        if let Some([]) = mask_ref {
            return dest.to_vec();
        }
        let cuts = match mask_ref {
            Some(m) => Cow::Borrowed(m),
            None => Cow::Owned(target.disjoint_physical_rects()),
        };
        let mut out = Vec::with_capacity(dest.len());
        for rule in dest {
            if !rule.ranges.iter().any(|&r| touches_cuts(r, &cuts)) {
                out.push(rule.clone());
                continue;
            }
            let mut pieces = Vec::new();
            for &rect in &rule.ranges {
                for part in remaining_ranges(&[rect], &cuts) {
                    let bounds = bounds_at(rule, (rect.0, rect.1), (part.0, part.1), sheet_name, None);
                    push_rule(&mut pieces, rule, part, bounds);
                }
            }
            out.extend(pieces);
        }
        for entry in &self.0 {
            let mut incoming = Vec::new();
            for &(origin, rect) in &entry.ranges {
                let mapped = target.map_source_rects(&[rect], tile, transpose, mask_ref);
                for part in mapped {
                    let bounds = bounds_at(&entry.rule, origin, (part.0, part.1), sheet_name, None);
                    push_rule(&mut incoming, &entry.rule, part, bounds);
                }
            }
            append_coalesced(&mut out, incoming, sheet_name);
        }
        out
    }

    pub(crate) fn paste_cut_plan(
        &self,
        sh: &mut Sheet,
        plan: &CellTransferPlan,
        rewrite: impl Fn(&str) -> String,
    ) {
        if !plan.policy.writes_data_validation()
            || plan.dest_height() == 0
            || plan.dest_width() == 0
        {
            return;
        }
        self.paste_cut(
            sh,
            plan.dst_col,
            (plan.dest_height(), plan.dest_width()),
            |i| plan.dest_row_at(i),
            |i| plan.src_rows.at(i),
            |j| plan.src_cols.at(j),
            rewrite,
        );
    }

    pub(crate) fn paste(
        &self,
        sh: &mut Sheet,
        col: u32,
        tile: (u32, u32),
        size: (u32, u32),
        at: impl Fn(u32) -> u32,
        transpose: bool,
        mask: Option<&[Rect]>,
    ) {
        // Skip-blanks masks arrive as one band per row. Keep an ordinary solid
        // paste (including its relative formulas) as a rectangle for Excel.
        let mask = mask.map(compact_row_bands);
        let mask = mask.as_deref();
        let cuts = mask.map_or_else(|| Cow::Owned(target_ranges(col, size, &at)), Cow::Borrowed);
        remove_validations(sh, &cuts);
        for entry in &self.0 {
            let mut incoming = Vec::new();
            for &(origin, rect) in &entry.ranges {
                let dest = mapped_ranges(&[rect], col, tile, size, &at, transpose, mask);
                for part in dest {
                    let bounds = bounds_at(&entry.rule, origin, (part.0, part.1), &sh.name, None);
                    push_rule(&mut incoming, &entry.rule, part, bounds);
                }
            }
            sh.dv_dirty |= !incoming.is_empty();
            append_coalesced(&mut sh.dv, incoming, &sh.name);
        }
    }

    pub(crate) fn paste_cut(
        &self,
        sh: &mut Sheet,
        col: u32,
        size: (u32, u32),
        at: impl Fn(u32) -> u32,
        source_row: impl Fn(u32) -> u32,
        source_col: impl Fn(u32) -> u32,
        rewrite: impl Fn(&str) -> String,
    ) {
        remove_validations(sh, &target_ranges(col, size, &at));
        for entry in &self.0 {
            let mut incoming = Vec::new();
            let template = &entry.rule;
            let fixed = [&template.f1, &template.f2]
                .into_iter()
                .all(|f| translated(f, template.kind, 1, 1, &sh.name) == f.as_str());
            for &(origin, rect) in &entry.ranges {
                if fixed {
                    let bounds = bounds_at(template, origin, origin, &sh.name, Some(&rewrite));
                    for part in mapped_ranges(&[rect], col, size, size, &at, false, None) {
                        push_rule(&mut incoming, template, part, bounds.clone());
                    }
                } else {
                    let (a, b, c, d) = rect;
                    let mut areas = Vec::<FormulaArea>::new();
                    let mut columns = std::collections::HashMap::<(u32, u32), usize>::new();
                    let mut row = Vec::<FormulaArea>::new();
                    for i in a..=c {
                        let r = at(i);
                        for j in b..=d {
                            let cell = (source_row(i), source_col(j));
                            let bounds =
                                bounds_at(template, origin, cell, &sh.name, Some(&rewrite));
                            let part = FormulaArea {
                                rect: (r, col + j, r, col + j),
                                bounds,
                            };
                            if let Some(left) = row.last_mut()
                                && left.continues(&part, template.kind, &sh.name)
                            {
                                left.rect.3 = part.rect.3;
                            } else {
                                row.push(part);
                            }
                        }
                        for run in row.drain(..) {
                            let span = (run.rect.1, run.rect.3);
                            if let Some(above) = columns.get(&span).map(|&idx| &mut areas[idx])
                                && above.rect.2 + 1 == r
                                && above.continues(&run, template.kind, &sh.name)
                            {
                                above.rect.2 = r;
                            } else {
                                columns.insert(span, areas.len());
                                areas.push(run);
                            }
                        }
                    }
                    for area in areas {
                        push_rule(&mut incoming, template, area.rect, area.bounds);
                    }
                }
            }
            sh.dv_dirty |= !incoming.is_empty();
            append_coalesced(&mut sh.dv, incoming, &sh.name);
        }
    }

    /// Use the same formula-origin translation as paste when preparing
    /// an ordered list of validations without touching the live sheet.
    pub(crate) fn outside_selection(sh: &Sheet, cuts: &[Rect]) -> Vec<DataValidation> {
        let mut rules = sh.dv.clone();
        subtract_validations(&mut rules, &sh.name, cuts);
        rules
    }

    pub(crate) fn remove_from_source(
        sh: &mut Sheet,
        rect: Rect,
        rows: Option<&[u32]>,
        cols: Option<&[u32]>,
    ) {
        let runs = |first, last, items: Option<&[u32]>| match items {
            Some([]) => Vec::new(),
            Some(items) => physical_runs(0, items.len() as u32 - 1, &|i| items[i as usize]),
            None => vec![(first, last)],
        };
        let columns = runs(rect.1, rect.3, cols);
        let mut cuts = Vec::new();
        for (r, s) in runs(rect.0, rect.2, rows) {
            cuts.extend(columns.iter().map(|&(a, b)| (r, a, s, b)));
        }
        remove_validations(sh, &cuts);
    }
}

fn rotate_interval(lo: u32, hi: u32, tile: u32, offset: u32) -> Vec<(u32, u32)> {
    if offset == 0 || tile <= 1 || (lo == 0 && hi + 1 == tile) {
        return vec![(lo, hi)];
    }
    let mut out = Vec::with_capacity(2);
    if hi >= offset {
        out.push((lo.max(offset) - offset, hi - offset));
    }
    if lo < offset {
        out.push((lo + tile - offset, hi.min(offset - 1) + tile - offset));
    }
    out
}

fn literal_list(kind: DvKind, formula: &str) -> bool {
    kind == DvKind::List && sheetcore::dv::inline_list_literal(formula).is_some()
}

/// Coalesce translated cut formulas only when the earlier rectangle reproduces
/// both bounds at the next cell. A reference may leave the cut halfway down a
/// source rule (e.g. C3:C4 using =C4), and then must keep its original target.
struct FormulaArea {
    rect: Rect,
    bounds: (String, String),
}

impl FormulaArea {
    fn continues(&self, next: &Self, kind: DvKind, sheet: &str) -> bool {
        let dr = i64::from(next.rect.0) - i64::from(self.rect.0);
        let dc = i64::from(next.rect.1) - i64::from(self.rect.1);
        translated(&self.bounds.0, kind, dr, dc, sheet) == next.bounds.0
            && translated(&self.bounds.1, kind, dr, dc, sheet) == next.bounds.1
    }
}

fn remove_validations(sh: &mut Sheet, cuts: &[Rect]) {
    sh.dv_dirty |= subtract_validations(&mut sh.dv, &sh.name, cuts);
}

fn subtract_validations(rules: &mut Vec<DataValidation>, sheet: &str, cuts: &[Rect]) -> bool {
    if cuts.is_empty() || rules.is_empty() {
        return false;
    }
    let mut changed = false;
    let mut retained = Vec::with_capacity(rules.len());
    for mut rule in std::mem::take(rules) {
        if !rule.ranges.iter().any(|&r| touches_cuts(r, cuts)) {
            retained.push(rule);
            continue;
        }
        let mut pieces = Vec::new();
        for rect in std::mem::take(&mut rule.ranges) {
            for part in remaining_ranges(&[rect], cuts) {
                let bounds = bounds_at(&rule, (rect.0, rect.1), (part.0, part.1), sheet, None);
                push_rule(&mut pieces, &rule, part, bounds);
            }
        }
        changed = true;
        retained.extend(pieces);
    }
    *rules = retained;
    changed
}

fn translated<'a>(f: &'a str, kind: DvKind, dr: i64, dc: i64, sheet: &str) -> Cow<'a, str> {
    if f.is_empty() || (dr == 0 && dc == 0) || literal_list(kind, f) {
        Cow::Borrowed(f)
    } else {
        Cow::Owned(sheetcore::refs::translate(f, dr, dc, sheet))
    }
}

fn bounds_at(
    rule: &DataValidation,
    (r, c): (u32, u32),
    cell: (u32, u32),
    sheet: &str,
    moved: Option<&dyn Fn(&str) -> String>,
) -> (String, String) {
    let dr = i64::from(cell.0) - i64::from(r);
    let dc = i64::from(cell.1) - i64::from(c);
    let shift = |f: &str| {
        let value = translated(f, rule.kind, dr, dc, sheet);
        if let Some(rewrite) = moved
            && !f.is_empty()
            && !literal_list(rule.kind, f)
        {
            rewrite(&value)
        } else {
            value.into_owned()
        }
    };
    (shift(&rule.f1), shift(&rule.f2))
}

const MAX_COALESCED_RANGES: usize = 432;

fn is_fixed_rule(rule: &DataValidation, sheet: &str) -> bool {
    [&rule.f1, &rule.f2]
        .into_iter()
        .all(|f| translated(f, rule.kind, 1, 1, sheet) == f.as_str())
}

fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.0 <= b.2 && a.2 >= b.0 && a.1 <= b.3 && a.3 >= b.1
}

fn rule_overlaps_any(rule: &DataValidation, rects: &[Rect]) -> bool {
    rule.ranges
        .iter()
        .any(|&a| rects.iter().any(|&b| rects_overlap(a, b)))
}

fn push_merged_rect(ranges: &mut Vec<Rect>, mut rect: Rect) {
    loop {
        let mut merged = false;
        for i in 0..ranges.len() {
            let r = ranges[i];
            if r.0 <= rect.0 && r.2 >= rect.2 && r.1 <= rect.1 && r.3 >= rect.3 {
                return;
            }
            if rect.0 <= r.0 && rect.2 >= r.2 && rect.1 <= r.1 && rect.3 >= r.3 {
                ranges.remove(i);
                merged = true;
                break;
            }
            if r.1 == rect.1
                && r.3 == rect.3
                && (r.2.saturating_add(1) == rect.0 || rect.2.saturating_add(1) == r.0)
            {
                rect = (r.0.min(rect.0), r.1, r.2.max(rect.2), r.3);
                ranges.remove(i);
                merged = true;
                break;
            }
            if r.0 == rect.0
                && r.2 == rect.2
                && (r.3.saturating_add(1) == rect.1 || rect.3.saturating_add(1) == r.1)
            {
                rect = (r.0, r.1.min(rect.1), r.2, r.3.max(rect.3));
                ranges.remove(i);
                merged = true;
                break;
            }
        }
        if !merged {
            break;
        }
    }
    ranges.push(rect);
}

/// Coalesce newly pasted fixed-formula rules into an existing matching rule in
/// `dv` while respecting BIFF8's 432-range cap and preserving first-match
/// precedence whenever overlapping rules exist.
fn append_coalesced(dv: &mut Vec<DataValidation>, incoming: Vec<DataValidation>, sheet: &str) {
    for mut rule in incoming {
        if rule.ranges.is_empty() {
            continue;
        }
        if !is_fixed_rule(&rule, sheet) {
            dv.push(rule);
            continue;
        }
        let mut target_idx = None;
        for idx in (0..dv.len()).rev() {
            if dv[idx].same_rule(&rule) && dv[idx].ranges.len() < MAX_COALESCED_RANGES {
                target_idx = Some(idx);
                break;
            }
            if rule_overlaps_any(&dv[idx], &rule.ranges) {
                break;
            }
        }
        if let Some(idx) = target_idx {
            let mut overflow = Vec::new();
            for rect in rule.ranges {
                let existing = &mut dv[idx].ranges;
                push_merged_rect(existing, rect);
                if existing.len() > MAX_COALESCED_RANGES {
                    if let Some(popped) = existing.pop() {
                        overflow.push(popped);
                    }
                }
            }
            if !overflow.is_empty() {
                rule.ranges = overflow;
                dv.push(rule);
            }
        } else {
            dv.push(rule);
        }
    }
}

/// Keep the order of imported overlapping rules (the first match wins).
fn push_rule(
    out: &mut Vec<DataValidation>,
    template: &DataValidation,
    rect: Rect,
    (f1, f2): (String, String),
) {
    if let Some(last) = out.last_mut()
        && last.f1 == f1
        && last.f2 == f2
    {
        last.ranges.push(rect);
    } else {
        out.push(DataValidation {
            ranges: vec![rect],
            f1,
            f2,
            ..template.clone()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disjoint_validation_areas_keep_their_own_formula_origins_after_transpose() {
        let _env = crate::test_env::TestEnv::new("paste-transposed-validation-origins");
        let mut src = Sheet::new("Source");
        src.dv.push(DataValidation {
            // C3 and C6 each see the same formula. Copy the visible cells C4 and C6.
            ranges: vec![(2, 2, 3, 2), (5, 2, 5, 2)],
            f1: "=$J3".into(),
            f2: "C$1".into(),
            kind: DvKind::Whole,
            ..Default::default()
        });
        let clip = CopiedValidations::capture(&src, (3, 2, 5, 2), Some(&[3, 5]), None);
        let mut dest = Sheet::new("Destination");
        dest.dv.push(DataValidation {
            ranges: vec![(0, 0, 4, 4)],
            f1: "=$K1".into(),
            f2: "A$9".into(),
            kind: DvKind::Whole,
            ..Default::default()
        });
        // Tile the transposed clipboard over B4:E4 and B6:E6, skipping C4.
        let mask = [(3, 1, 3, 1), (3, 3, 3, 4), (5, 1, 5, 4)];
        clip.paste(
            &mut dest,
            1,
            (1, 2),
            (2, 4),
            |i| 3 + i * 2,
            true,
            Some(&mask),
        );
        let formulas = |r, c| {
            let rule = sheetcore::dv::find(&dest.dv, r, c).unwrap();
            let (a, b) = sheetcore::dv::range_anchor(rule, r, c);
            let evaluate = |f: &str| {
                sheetcore::refs::translate(f, i64::from(r - a), i64::from(c - b), &dest.name)
            };
            (evaluate(&rule.f1), evaluate(&rule.f2))
        };
        assert_eq!(formulas(3, 1), ("=$J4".into(), "B$1".into()));
        assert_eq!(formulas(3, 2), ("=$K4".into(), "C$9".into())); // skipped
        assert_eq!(formulas(3, 4), ("=$J1".into(), "E$1".into())); // second source area
        assert_eq!(formulas(4, 3), ("=$K5".into(), "D$9".into())); // hidden row, truncated old area
        assert_eq!(formulas(5, 2), ("=$J3".into(), "C$1".into()));
        assert_eq!(formulas(5, 3), ("=$J6".into(), "D$1".into()));
    }

    #[test]
    fn skip_blanks_keeps_contiguous_validation_formulas_in_one_range() {
        let _env = crate::test_env::TestEnv::new("paste-skip-blanks-validation-range");
        let mut sh = Sheet::new("Data");
        sh.dv.push(DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            f1: "=A1>0".into(),
            kind: DvKind::Custom,
            ..Default::default()
        });
        let clip = CopiedValidations::capture(&sh, (0, 0, 0, 0), None, None);
        let mask: Vec<_> = (1..=100).map(|r| (r, 1, r, 2)).collect();
        clip.paste(&mut sh, 1, (1, 1), (100, 2), |i| i + 1, false, Some(&mask));
        let rule = sheetcore::dv::find(&sh.dv, 100, 2).unwrap();
        assert_eq!(rule.ranges, [(1, 1, 100, 2)]);
        assert_eq!(rule.f1, "=B2>0");
    }

    #[test]
    fn cut_validation_keeps_references_outside_the_moved_range_and_follows_those_inside() {
        let _env = crate::test_env::TestEnv::new("cut-validation-reference-boundary");
        let mut sh = Sheet::new("Data");
        let source = (2, 2, 3, 2); // C3:C4
        sh.dv.push(DataValidation {
            ranges: vec![source],
            kind: DvKind::Whole,
            f1: "=C4".into(),
            f2: "=$A3".into(),
            ..Default::default()
        });
        let clip = CopiedValidations::capture(&sh, source, None, None);
        clip.paste_cut(
            &mut sh,
            4,
            (2, 1),
            |i| i + 5,
            |i| i + 2,
            |i| i + 2,
            |f| {
                sheetcore::refs::relocate_mapped_rows(
                    f, "Data", "Data", source, "Data", 3, 2, None, None, true, false,
                )
            },
        );
        let e6 = sheetcore::dv::find(&sh.dv, 5, 4).unwrap();
        let e7 = sheetcore::dv::find(&sh.dv, 6, 4).unwrap();
        assert_eq!((&*e6.f1, &*e6.f2), ("=E7", "=$A3"));
        assert_eq!((&*e7.f1, &*e7.f2), ("=C5", "=$A4"));
    }
}
