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
        let (prior, old_declared) = baseline(before, si, rect);
        let (next, new_declared) = baseline(after, si, rect);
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
                    Cfvo { kind: CfvoKind::Formula, formula: "Limit!$A$1".into(), val: 0. },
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
