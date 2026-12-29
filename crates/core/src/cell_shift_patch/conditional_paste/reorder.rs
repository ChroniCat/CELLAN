//! Sorting and duplicate removal depend on kept rows and blanks as well as changed cells.
use super::*;
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct ReorderGuard {
    pub rect: Rect,
    pub dedup: bool,
    /// Columns move, so hidden rows keep their records.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    horizontal: bool,
    before: [u8; 32],
    after: [u8; 32],
    formula_values: [u8; 32],
    // Older hosts ignore this field and confirm the original formula digest.
    // Their replies omit the field, so use it only for first-time validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sort_basis: Option<SortBasis>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum SortBasis {
    Values,
    Format { horizontal: bool, keys: Vec<u32> },
}

impl ReorderGuard {
    pub(super) fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match &self.sort_basis {
                Some(SortBasis::Format { keys, .. }) => keys.capacity() * std::mem::size_of::<u32>(),
                _ => 0,
            }
    }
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

fn intersection(a: Rect, b: Rect) -> Option<Rect> {
    let r = (a.0.max(b.0), a.1.max(b.1), a.2.min(b.2), a.3.min(b.3));
    (r.0 <= r.2 && r.1 <= r.3).then_some(r)
}

fn has_sort_rules(sheet: &Sheet, rect: Rect) -> bool {
    sheet.cf.blocks.iter()
        .any(|b| b.ranges.iter().any(|&r| intersection(r, rect).is_some()))
}

// Forward validation only. Undo and redo replay the confirmed permutation, even
// if an external threshold has since changed. A rule on an unrelated field
// in the same record must not block sorting on a manually colored key.
fn formatted_sort_digest(
    wb: &Workbook, si: usize, rect: Rect, values: [u8; 32], horizontal: bool, keys: &[u32],
) -> Option<[u8; 32]> {
    let sheet = wb.sheets.get(si)?;
    if keys.is_empty() || keys.len() > 64 || !keys.windows(2).all(|w| w[0] < w[1]) {
        return None;
    }
    let (r1, c1, r2, c2) = rect;
    let axis = if horizontal { r1..=r2 } else { c1..=c2 };
    if !keys.iter().all(|k| axis.contains(k)) { return None; }
    let key_span = |k| if horizontal { (k, c1, k, c2) } else { (r1, k, r2, k) };
    let mut hash = Sha256::new().chain_update(b"sort-by-format").chain_update(values);
    hash.update(serde_json::to_vec(&(horizontal, keys)).ok()?);
    hash.update([u8::from(wb.date_system.is_1904()), u8::from(wb.precision_as_displayed)]);
    let mut inputs = BTreeSet::new();
    let mut matched = false;
    for block in &sheet.cf.blocks {
        let mut spans = block.ranges.iter().flat_map(|&r|
            keys.iter().filter_map(move |&k| intersection(r, key_span(k)))).peekable();
        if spans.peek().is_none() { continue; }
        matched = true;
        hash.update(serde_json::to_vec(block).ok()?);
        for rule in &block.rules {
            if let Some(id) = rule.kind.dxf_id() {
                hash.update(serde_json::to_vec(&sheet.cf.dxfs.get(id)).ok()?);
            }
            if matches!(rule.kind, crate::cf::CfKind::TimePeriod { .. }) {
                hash.update(crate::cf::today_excel_serial().to_le_bytes());
            }
        }
        if !block.visit_sort_inputs(wb, si, spans, |index, range, direct| {
            inputs.insert((index, range, direct));
            inputs.len() <= MAX_ENTRIES
        }) {
            return None;
        }
    }
    if !matched { return Some(values); }
    let mut bytes = Vec::new();
    let mut remaining = MAX_ENTRIES;
    for (index, range, direct) in inputs {
        let source = wb.sheets.get(index)?;
        hash.update(serde_json::to_vec(&(index, &source.name, range, direct)).ok()?);
        for (p, v) in source.iter_rect_views(range) {
            remaining = remaining.checked_sub(1)?;
            // Direct reads can evaluate transitive dependencies. Statistical
            // rules use stored values, whose caches are checked here as well.
            if direct && v.has_formula() { return None; }
            bytes.clear();
            serde_json::to_writer(&mut bytes, &(
                p.row, p.col, v.formula(), ValueWire::from(v.value().as_ref()),
                source.is_declared_dynamic_formula(p.row, p.col),
            )).ok()?;
            hash.update(&bytes);
        }
    }
    Some(hash.finalize().into())
}

/// Bytes collected before they are hashed. The digest covers the concatenation, so
/// this only saves calls.
const HASH_CHUNK: usize = 64 << 10;

/// Above this many cells the states before and after are read side by side.
const PARALLEL_CELLS: u64 = 20_000;

#[cfg(test)]
thread_local! {
    static STYLES_WRITTEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BASELINES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Full scans of a sorted range made on this thread.
#[cfg(test)]
pub(super) fn baselines_taken() -> usize {
    BASELINES.with(std::cell::Cell::get)
}

fn put_json(out: &mut Vec<u8>, value: &impl Serialize) {
    serde_json::to_writer(out, value).expect("serializable cell inputs");
}

/// Digest of everything a sort or duplicate removal depends on. Peers of every
/// supported version compare it, so its input bytes must never change.
fn baseline(wb: &Workbook, si: usize, rect: Rect) -> ([u8; 32], bool) {
    #[cfg(test)]
    BASELINES.with(|n| n.set(n.get() + 1));
    let sheet = wb.sheet(si);
    let (r1, c1, r2, c2) = rect;
    let inside = |p: &CellRef| (r1..=r2).contains(&p.row) && (c1..=c2).contains(&p.col);
    let mut points: Vec<_> = sheet.iter_rect_views(rect).map(|(p, _)| p).collect();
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
            points.push(CellRef::new(r, c));
        }
    }
    points.sort_unstable();
    points.dedup();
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
    // Serializing a resolved style costs far more than the cell it belongs to, and
    // a table uses a handful of them. Each one is written once and then copied.
    let mut style_json: Vec<Option<Box<[u8]>>> = vec![None; wb.styles.len()];
    bytes.clear();
    for p in points {
        let pos = (p.row, p.col);
        // The members of one record, exactly as a serialized tuple of them.
        bytes.push(b'[');
        put_json(&mut bytes, &pos);
        bytes.push(b',');
        put_json(&mut bytes, &ShiftValue::read(sheet, p.row, p.col));
        bytes.push(b',');
        match sheet.explicit_style_of(p.row, p.col) {
            None => bytes.extend_from_slice(b"[null,null]"),
            Some(id) => {
                let write = || {
                    #[cfg(test)]
                    STYLES_WRITTEN.with(|n| n.set(n.get() + 1));
                    let mut json = Vec::new();
                    put_json(&mut json, &style_parts(wb, si, p.row, p.col));
                    json.into_boxed_slice()
                };
                match style_json.get_mut(id as usize) {
                    Some(slot) => bytes.extend_from_slice(slot.get_or_insert_with(write)),
                    None => bytes.extend_from_slice(&write()),
                }
            }
        }
        bytes.push(b',');
        put_json(&mut bytes, &sheet.notes.get(&p));
        bytes.push(b',');
        put_json(&mut bytes, &sheet.threads.get(&p));
        bytes.push(b',');
        put_json(&mut bytes, &sheet.rich.get(&pos));
        bytes.push(b',');
        put_json(&mut bytes, &sheet.hyperlinks.get(&pos));
        bytes.push(b']');
        // Keep ordinary Gen 6 digests stable. A declaration on a retained
        // row is also part of the sort's input, even if that row never moves.
        if sheet.is_declared_dynamic_formula(p.row, p.col) {
            declared = true;
            bytes.extend_from_slice(b"dynamic");
        }
        if bytes.len() >= HASH_CHUNK {
            inputs.update(&bytes);
            bytes.clear();
        }
    }
    inputs.update(&bytes);
    // Include in-range manually hidden rows only when present so ordinary Gen 6
    // digests remain unchanged when no manual hidden rows intersect `rect`.
    if sheet.hidden_rows_user.intersects_range(r1, r2) {
        inputs.update(b"hidden_rows_user");
        for &(lo, hi) in sheet.hidden_rows_user.intervals() {
            if hi < r1 {
                continue;
            }
            if lo > r2 {
                break;
            }
            inputs.update(lo.max(r1).to_le_bytes());
            inputs.update(hi.min(r2).to_le_bytes());
        }
    }
    (inputs.finalize().into(), declared)
}

fn diff_hidden_rows_user_in_range(
    before: &crate::layout::HiddenIndices,
    after: &crate::layout::HiddenIndices,
    r1: u32,
    r2: u32,
) -> Vec<(u32, bool, bool)> {
    if before == after {
        return Vec::new();
    }
    let collect = |set: &crate::layout::HiddenIndices| -> Vec<u32> {
        let mut rows = Vec::new();
        for &(lo, hi) in set.intervals() {
            if hi < r1 {
                continue;
            }
            if lo > r2 {
                break;
            }
            rows.extend(lo.max(r1)..=hi.min(r2));
        }
        rows
    };
    let a = collect(before);
    let b = collect(after);
    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() || j < b.len() {
        match (a.get(i), b.get(j)) {
            (Some(&x), Some(&y)) if x == y => {
                i += 1;
                j += 1;
            }
            (Some(&x), Some(&y)) if x < y => {
                out.push((x, true, false));
                i += 1;
            }
            (Some(&x), None) => {
                out.push((x, true, false));
                i += 1;
            }
            (_, Some(&y)) => {
                out.push((y, false, true));
                j += 1;
            }
            (None, None) => break,
        }
    }
    out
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
        // Leave all released baseline bytes unchanged. The native row identities are
        // checked separately, including a row read by the sort but not rewritten.
        let page = patch.sheets.iter_mut().find(|s| s.sheet == si)?;
        page.vm = native::between(before.sheet(si), after.sheet(si), Some(rect))?;
        let hidden_diff = diff_hidden_rows_user_in_range(
            &before.sheet(si).hidden_rows_user,
            &after.sheet(si).hidden_rows_user,
            rect.0,
            rect.2,
        );
        if hidden_diff.len() > MAX_ENTRIES {
            return None;
        }
        if !hidden_diff.is_empty()
            && let Some(ps) = patch.sheets.iter_mut().find(|s| s.sheet == si)
        {
            ps.hidden_rows_user = hidden_diff;
        }
        let area = u64::from(rect.2 - rect.0 + 1) * u64::from(rect.3 - rect.1 + 1);
        let ((prior, old_declared), (next, new_declared)) = if area > PARALLEL_CELLS {
            std::thread::scope(|scope| {
                let next = scope.spawn(|| baseline(after, si, rect));
                let prior = baseline(before, si, rect);
                (prior, next.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            })
        } else {
            (baseline(before, si, rect), baseline(after, si, rect))
        };
        if old_declared || new_declared {
            patch.declarations.get_or_insert_with(Vec::new);
        }
        patch.reorder = Some(ReorderGuard {
            rect,
            dedup,
            horizontal: false,
            before: prior,
            after: next,
            formula_values: formula_values(before.sheet(si), rect),
            sort_basis: (!dedup).then_some(SortBasis::Values),
        });
        patch.wire_valid().then_some(patch)
    }

    /// Whether a patch built from `base` is also exactly what `live` would give, so
    /// that edits elsewhere in the workbook do not require reading the range again.
    /// Compares shared storage and answers `false` whenever it cannot tell.
    pub fn reorder_unaffected_by(&self, base: &Workbook, live: &Workbook) -> bool {
        let Some(g) = &self.reorder else { return false };
        // A sort by colour also reads rules and cells outside its own range.
        if !matches!(g.sort_basis, None | Some(SortBasis::Values)) {
            return false;
        }
        let ([only], Some(old), Some(now)) = (
            self.sheets.as_slice(), base.sheets.get(self.destination), live.sheets.get(self.destination),
        ) else {
            return false;
        };
        let inside = |r: u32, c: u32| (g.rect.0..=g.rect.2).contains(&r) && (g.rect.1..=g.rect.3).contains(&c);
        only.sheet == self.destination
            && only.table_edit.is_none()
            && only.rules.is_none()
            && only.validations.is_none()
            && only.merges.is_none()
            && only.arrays.is_none()
            && only.widths.is_empty()
            && only.row_heights.is_empty()
            && self.images.is_empty()
            && self.references.is_empty()
            && self.move_range.is_none()
            && self.broken_link.is_none()
            && self.cells.iter().all(|c| c.sheet == self.destination && inside(c.row, c.col))
            && only.notes.iter().all(|p| inside(p.row, p.col))
            && only.threads.iter().all(|p| inside(p.row, p.col))
            && only.rich.iter().all(|p| inside(p.row, p.col))
            && only.vm.iter().all(|p| inside(p.row, p.col))
            && only.hyperlinks.iter().all(|p| inside(p.row, p.col))
            && base.precision_as_displayed == live.precision_as_displayed
            && base.calc_manual == live.calc_manual
            && old.identity == now.identity
            && old.name == now.name
            && base.styles.is_unchanged_in(&live.styles)
            && now.same_sort_region(old, g.rect)
    }

    /// Bind an unsubmitted sort to the source formatting, without adding writes
    /// or locks on the cells the conditional rules only read.
    pub fn guard_sort_formatting(&mut self, wb: &Workbook, horizontal: bool, mut keys: Vec<u32>) -> bool {
        let Some(g) = self.reorder.as_mut().filter(|g| !g.dedup) else { return false };
        keys.sort_unstable();
        keys.dedup();
        let Some(digest) = formatted_sort_digest(wb, self.destination, g.rect, g.formula_values, horizontal, &keys)
        else { return false };
        g.sort_basis = Some(SortBasis::Format { horizontal, keys });
        g.formula_values = digest;
        true
    }

    pub fn mark_horizontal_reorder(&mut self) {
        if let Some(g) = &mut self.reorder {
            g.horizontal = true;
        }
    }

    /// True for a sort which moves whole records between rows.
    pub fn reorder_moves_rows(&self) -> bool {
        self.reorder.as_ref().is_some_and(|g| !g.dedup && !g.horizontal)
    }

    pub fn reorder_is_sort(&self) -> bool {
        self.reorder.as_ref().is_some_and(|g| !g.dedup)
    }

    pub fn reorder_rect(&self) -> Option<Rect> {
        self.reorder.as_ref().map(|g| g.rect)
    }

    pub fn reorder_formula_values_match(&self, wb: &Workbook) -> bool {
        let Some(g) = &self.reorder else { return true };
        let Some(sheet) = wb.sheets.get(self.destination) else { return false };
        let formulas = formula_values(sheet, g.rect);
        match &g.sort_basis {
            Some(SortBasis::Format { horizontal, keys }) => !g.dedup &&
                formatted_sort_digest(wb, self.destination, g.rect, formulas, *horizontal, keys) == Some(g.formula_values),
            Some(SortBasis::Values) => !g.dedup && formulas == g.formula_values,
            // With overlapping rules a legacy request is ambiguous.
            None => (g.dedup || !has_sort_rules(sheet, g.rect)) && formulas == g.formula_values,
        }
    }
}

#[test]
fn room_sort_format_digest_tracks_rule_removal_icon_inputs_and_legacy_requests() {
    use crate::cf::{CfBlock, CfKind, CfRule, Cfvo, CfvoKind, Dxf};
    let mut wb = Workbook::new_blank();
    let number = |v| Cell { value: crate::Value::Number(v), formula: None };
    wb.sheets.push(Sheet::new("Limit"));
    wb.sheet_mut(1).set(0, 0, number(8.));
    let rect = (0, 0, 1, 0);
    let sh = wb.sheet_mut(0);
    sh.set(0, 0, number(2.));
    sh.set(1, 0, number(9.));
    sh.set(0, 5, Cell { value: crate::Value::Number(3.), formula: Some("=100".into()) });
    sh.cf.dxfs.push(Dxf { fill: Some([240, 0, 0]), ..Default::default() });
    sh.cf.blocks.push(CfBlock {
        ranges: vec![rect, (0, 5, 0, 5)],
        rules: vec![
            CfRule { priority: 1, stop: false, kind: CfKind::Expr {
                formula: "A1>8".into(), dxf: 0,
            }},
            CfRule { priority: 2, stop: false, kind: CfKind::IconSet {
                set: "3Arrows".into(), reverse: false, show_value: true,
                thresholds: vec![
                    Cfvo::min(), Cfvo::new(CfvoKind::Percent, 40.),
                    Cfvo { exclusive: false, kind: CfvoKind::Formula, formula: "Limit!$A$1".into(), val: 0. },
                ],
            }},
        ],
        pivot: false,
    });
    let mut sorted = wb.clone();
    sorted.sheet_mut(0).set(0, 0, number(9.));
    sorted.sheet_mut(0).set(1, 0, number(2.));
    let plain = ConditionalPastePatch::between_reorder(&wb, &sorted, 0, rect, false).unwrap();
    let mut guarded = plain.clone();
    assert!(guarded.guard_sort_formatting(&wb, false, vec![0]));
    let wire = serde_json::to_vec(&guarded).unwrap();
    let guarded: ConditionalPastePatch = serde_json::from_slice(&wire).unwrap();
    assert!(guarded.reorder_formula_values_match(&wb));
    assert!(guarded.cells.iter().all(|c| c.sheet == 0 && c.col == 0));
    // Mixed-generation peers compare the same JSON for previously representable rules.
    assert_eq!(
        serde_json::to_string(&Cfvo::new(CfvoKind::Percent, 40.)).unwrap(),
        r#"{"kind":"Percent","val":40.0,"formula":""}"#
    );
    let prior = r#"{"Avg":{"above":true,"dxf":0}}"#;
    let decoded: CfKind = serde_json::from_str(prior).unwrap();
    assert_eq!(serde_json::to_string(&decoded).unwrap(), prior);
    let mut changed = wb.clone();
    let CfKind::IconSet { thresholds, .. } =
        &mut changed.sheet_mut(0).cf.blocks[0].rules[1].kind
    else { panic!("expected icon set") };
    thresholds[1].exclusive = true;
    assert!(!guarded.reorder_formula_values_match(&changed));
    let formulas = formula_values(wb.sheet(0), rect);
    assert_eq!(plain.reorder.as_ref().unwrap().formula_values, formulas);
    assert_ne!(guarded.reorder.as_ref().unwrap().formula_values, formulas);
    // An older host accepts the value sort and drops the marker from its
    // canonical response. Its receipt must remain replayable in both directions.
    let mut receipt = serde_json::to_value(&plain).unwrap();
    assert!(receipt["reorder"].as_object_mut().unwrap().remove("sort_basis").is_some());
    let legacy: ConditionalPastePatch = serde_json::from_value(receipt).unwrap();
    assert_ne!(guarded.reorder, legacy.reorder);
    assert!(!legacy.reorder_formula_values_match(&wb));
    let mut replica = sorted.clone();
    assert!(legacy.apply(&mut replica, false));
    assert!(legacy.apply(&mut replica, true));
    let mut changed = wb.clone();
    changed.sheet_mut(1).set(0, 1, number(11.));
    assert!(guarded.reorder_formula_values_match(&changed));
    changed.sheet_mut(1).set(0, 0, number(10.));
    assert!(!guarded.reorder_formula_values_match(&changed));
    assert!(plain.reorder_formula_values_match(&changed));
    sorted.sheet_mut(1).set(0, 0, number(10.));
    assert!(guarded.apply(&mut sorted, false));
    assert_eq!(sorted.sheet(1).value(0, 0), crate::Value::Number(10.));
    let mut changed = wb.clone();
    changed.sheet_mut(0).set_formula_cache(0, 5, crate::Value::Number(100.));
    assert!(!guarded.reorder_formula_values_match(&changed));
    let mut changed = wb.clone();
    changed.sheet_mut(0).cf.dxfs[0].fill = Some([0, 0, 230]);
    assert!(!guarded.reorder_formula_values_match(&changed));
    changed.sheet_mut(0).cf.blocks.clear();
    assert!(!guarded.reorder_formula_values_match(&changed));
    changed.sheet_mut(0).cf_dirty = true;
    assert!(plain.reorder_formula_values_match(&changed));
    changed.sheet_mut(0).cf.blocks.push(CfBlock {
        ranges: vec![(0, 25, 1, 25)],
        rules: wb.sheet(0).cf.blocks[0].rules.clone(),
        pivot: false,
    });
    assert!(legacy.reorder_formula_values_match(&changed));
    assert!(plain.reorder_formula_values_match(&changed));
    assert!(!guarded.reorder_formula_values_match(&changed));
    wb.sheet_mut(0).cf.blocks[0].rules[0].kind = CfKind::Expr {
        formula: "INDIRECT(\"Limit!A1\")>8".into(), dxf: 0,
    };
    assert!(!plain.clone().guard_sort_formatting(&wb, false, vec![0]));
    let mut wide = ConditionalPastePatch::between_reorder(&wb, &replica, 0, (0, 0, 1, 1), false).unwrap();
    assert!(!wide.guard_sort_formatting(&wb, false, vec![2]));
    assert!(wide.guard_sort_formatting(&wb, false, vec![1]));
    assert!(wide.reorder_formula_values_match(&wb));
    wb.sheet_mut(0).cf.blocks[0].ranges.push((0, 1, 1, 1));
    assert!(!wide.reorder_formula_values_match(&wb));
}

#[test]
fn h11_reorder_patch_tracks_hidden_rows_user_roundtrip_and_cas() {
    let mut before = Workbook::new_blank();
    {
        let sh = before.sheet_mut(0);
        sh.set(0, 0, Cell { value: crate::Value::Text("A".into()), formula: None });
        sh.set(1, 0, Cell { value: crate::Value::Text("A".into()), formula: None });
        sh.set(2, 0, Cell { value: crate::Value::Text("B".into()), formula: None });
        sh.hidden_rows_user.insert(1);
        sh.hidden_rows_user.insert(2);
    }
    let mut after = before.clone();
    {
        let sh = after.sheet_mut(0);
        sh.set(1, 0, Cell { value: crate::Value::Text("B".into()), formula: None });
        sh.set(2, 0, Cell::default());
        sh.hidden_rows_user.remove(&2);
        // Row 1 now holds surviving "B" (hidden); row 2 cleared & unhidden.
    }
    let rect = (0, 0, 2, 0);
    let patch = ConditionalPastePatch::between_reorder(&before, &after, 0, rect, true)
        .expect("dedup reorder patch");
    assert!(!patch.is_empty());
    assert_eq!(patch.sheets[0].hidden_rows_user, vec![(2, true, false)]);

    // Wire serde roundtrip preserves `hidden_rows_user` and replays Forward / Undo / Redo.
    let wire = serde_json::to_vec(&patch).unwrap();
    let decoded: ConditionalPastePatch = serde_json::from_slice(&wire).unwrap();
    let mut replica = before.clone();
    assert!(decoded.apply(&mut replica, true));
    assert!(replica.sheet(0).hidden_rows_user.contains(&1));
    assert!(!replica.sheet(0).hidden_rows_user.contains(&2));
    assert!(decoded.apply(&mut replica, false));
    assert!(replica.sheet(0).hidden_rows_user.contains(&1));
    assert!(replica.sheet(0).hidden_rows_user.contains(&2));
    assert!(decoded.apply(&mut replica, true));
    assert!(!replica.sheet(0).hidden_rows_user.contains(&2));

    // Concurrent peer toggling a manual hidden row in `rect` fails CAS.
    let mut stale = before.clone();
    stale.sheet_mut(0).hidden_rows_user.remove(&1);
    assert!(!decoded.matches(&stale, true));

    // Hidden-rows-user-only reorder is NOT treated as empty.
    let mut hidden_only_after = before.clone();
    hidden_only_after.sheet_mut(0).hidden_rows_user.remove(&2);
    let hidden_only = ConditionalPastePatch::between_reorder(&before, &hidden_only_after, 0, rect, true)
        .expect("hidden-only reorder patch");
    assert!(!hidden_only.is_empty());
    assert_eq!(hidden_only.sheets[0].hidden_rows_user, vec![(2, true, false)]);
}

#[cfg(test)]
/// The digest as every released version computes it. Never change this copy.
fn baseline_as_first_released(wb: &Workbook, si: usize, rect: Rect) -> ([u8; 32], bool) {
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
    // Include in-range manually hidden rows only when present so ordinary Gen 6
    // digests remain unchanged when no manual hidden rows intersect `rect`.
    if sheet.hidden_rows_user.intersects_range(r1, r2) {
        inputs.update(b"hidden_rows_user");
        for &(lo, hi) in sheet.hidden_rows_user.intervals() {
            if hi < r1 {
                continue;
            }
            if lo > r2 {
                break;
            }
            inputs.update(lo.max(r1).to_le_bytes());
            inputs.update(hi.min(r2).to_le_bytes());
        }
    }
    (inputs.finalize().into(), declared)
}

#[cfg(test)]
fn digest_book(seed: u64) -> Workbook {
    use crate::style::CellStyle;
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut roll = move |n: u32| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 33) as u32 % n
    };
    let mut wb = Workbook::new_blank();
    let ids: Vec<u16> = [
        CellStyle::default(),
        CellStyle { bold: true, font: "宋体\"\\".into(), ..Default::default() },
        CellStyle { fill: Some([1, 2, 3]), locked: false, format: "0.0%".into(), ..Default::default() },
    ].into_iter().map(|s| wb.styles.intern(s)).collect();
    let themed = wb.styles.intern_with_ext(
        CellStyle { italic: true, ..Default::default() },
        crate::style_theme::XfTheme {
            font: Some(crate::style_theme::ThemeRef { idx: 4, tint: -0.25 }), fill: None,
        },
        Some(crate::style_ext::FillPattern { kind: "darkGrid".into(), ..Default::default() }),
        true,
    );
    let sh = wb.sheet_mut(0);
    for r in 0..40 {
        for c in 0..6 {
            let value = match roll(9) {
                0 => crate::Value::Number(f64::from(roll(1000)) / 7.0),
                1 => crate::Value::Number(-0.0),
                2 => crate::Value::Number(1e300),
                3 => crate::Value::Text(format!("第{r}行 \"q\"\n\\{}", roll(5)).into()),
                4 => crate::Value::Bool(roll(2) == 0),
                5 => crate::Value::Error(crate::formula::ErrKind::Na),
                6 => crate::Value::Text(crate::model::CellText::from_utf16(vec![0xD800, 65])),
                _ => continue,
            };
            let formula = (roll(6) == 0).then(|| format!("=A{}+{}", r + 1, roll(9)).into());
            sh.set(r, c, Cell { value, formula });
        }
    }
    for _ in 0..50 {
        let id = if roll(5) == 0 { themed } else { ids[roll(3) as usize] };
        sh.styles.insert(CellRef::new(roll(44), roll(7)), id);
    }
    for _ in 0..3 {
        sh.row_styles.insert(roll(40), ids[roll(3) as usize]);
        sh.col_styles.insert(roll(6), ids[roll(3) as usize]);
        sh.hidden_rows_user.insert(roll(40));
        let (r, c) = (roll(44), roll(7));
        sh.notes.insert(CellRef::new(r, c), Note { r, c, text: "批注\n\"".into(), author: "甲".into() });
        let (r, c) = (roll(44), roll(7));
        sh.threads.insert(CellRef::new(r, c), ThreadedComment {
            r, c, resolved: true, entries: vec![crate::notes::ThreadEntry {
                id: "{1}".into(), author: "乙".into(), timestamp: "2026-01-01".into(), text: "t\t\"".into(),
            }],
        });
        sh.rich.insert((roll(44), roll(7)), vec![RichRun { size: Some(10.5), ..RichRun::plain("a\"b") }]);
        sh.hyperlinks.insert((roll(44), roll(7)), Hyperlink {
            target: "https://example.com/?a=\"b\"".into(), span: (roll(3), roll(3)), ..Default::default()
        });
        sh.set_dynamic_formula_declaration(roll(40), roll(6), true);
    }
    wb
}

#[test]
fn perf_stalls_reorder_digest_stays_byte_identical() {
    for seed in 1..200 {
        let wb = digest_book(seed);
        for rect in [(0, 0, 39, 5), (3, 1, 20, 4), (0, 0, 60, 9), (10, 2, 10, 2)] {
            assert_eq!(
                baseline(&wb, 0, rect),
                baseline_as_first_released(&wb, 0, rect),
                "seed {seed}, {rect:?}",
            );
        }
    }
}

#[test]
fn perf_stalls_reorder_digest_writes_each_style_once() {
    let mut wb = Workbook::new_blank();
    let bold = wb.styles.intern(CellStyle { bold: true, ..Default::default() });
    let red = wb.styles.intern(CellStyle { color: [200, 0, 0], ..Default::default() });
    let sh = wb.sheet_mut(0);
    for r in 0..2_000 {
        sh.set(r, 0, Cell { value: crate::Value::Number(f64::from(r)), formula: None });
        sh.set_style(r, 0, if r % 2 == 0 { bold } else { red });
    }
    STYLES_WRITTEN.with(|n| n.set(0));
    let digest = baseline(&wb, 0, (0, 0, 1_999, 0));
    assert_eq!(STYLES_WRITTEN.with(std::cell::Cell::get), 2);
    assert_eq!(digest, baseline_as_first_released(&wb, 0, (0, 0, 1_999, 0)));
}

#[test]
fn perf_stalls_large_reorder_reads_both_states_side_by_side_with_the_same_result() {
    let mut wb = Workbook::new_blank();
    let rows = PARALLEL_CELLS as u32 + 10;
    for r in 0..rows {
        wb.sheet_mut(0).set(r, 0, Cell { value: crate::Value::Number(f64::from(r)), formula: None });
    }
    let mut after = wb.clone();
    after.sheet_mut(0).set(0, 0, Cell { value: crate::Value::Number(1.), formula: None });
    after.sheet_mut(0).set(1, 0, Cell { value: crate::Value::Number(0.), formula: None });
    let rect = (0, 0, rows - 1, 0);
    let patch = ConditionalPastePatch::between_reorder(&wb, &after, 0, rect, false).unwrap();
    let guard = patch.reorder.as_ref().unwrap();
    assert_eq!(guard.before, baseline_as_first_released(&wb, 0, rect).0);
    assert_eq!(guard.after, baseline_as_first_released(&after, 0, rect).0);
    assert!(patch.matches(&wb, true) && patch.matches(&after, false));
}

#[test]
fn perf_stalls_reorder_patch_survives_only_edits_it_does_not_depend_on() {
    let number = |v| Cell { value: crate::Value::Number(v), formula: None };
    let mut base = Workbook::new_blank();
    base.sheets.push(Sheet::new("Other"));
    let bold = base.styles.intern(CellStyle { bold: true, ..Default::default() });
    for r in 0..4 {
        base.sheet_mut(0).set(r, 0, number(f64::from(9 - r)));
        base.sheet_mut(0).set(r, 1, Cell { value: crate::Value::Number(1.), formula: Some("=E1".into()) });
    }
    base.sheet_mut(0).set_style(0, 0, bold);
    let mut after = base.clone();
    after.sheet_mut(0).set(0, 0, number(6.));
    after.sheet_mut(0).set(3, 0, number(9.));
    let rect = (0, 0, 3, 1);
    let patch = ConditionalPastePatch::between_reorder(&base, &after, 0, rect, false).unwrap();
    assert!(patch.reorder_unaffected_by(&base, &base.clone()));
    let with = |edit: &dyn Fn(&mut Workbook)| {
        let mut live = base.clone();
        edit(&mut live);
        let kept = patch.reorder_unaffected_by(&base, &live);
        // Never keep a patch the full comparison would refuse.
        assert!(!kept || (patch.matches(&live, true) && patch.reorder_formula_values_match(&live)));
        kept
    };
    assert!(with(&|w| w.sheet_mut(0).set(9, 9, number(5.))));
    assert!(with(&|w| w.sheet_mut(1).set(0, 0, number(5.))));
    assert!(with(&|w| { w.styles.intern(CellStyle { italic: true, ..Default::default() }); }));
    assert!(!with(&|w| w.sheet_mut(0).set(2, 0, number(5.))));
    assert!(!with(&|w| w.sheet_mut(0).set_formula_cache(2, 1, crate::Value::Number(5.))));
    assert!(!with(&|w| w.sheet_mut(0).set_style(2, 0, bold)));
    assert!(!with(&|w| { w.sheet_mut(0).hidden_rows_user.insert(2); }));
    assert!(!with(&|w| w.sheet_mut(0).name = "Renamed".into()));
    assert!(!with(&|w| { w.sheet_mut(0).rich.insert((1, 0), vec![]); }));
}
