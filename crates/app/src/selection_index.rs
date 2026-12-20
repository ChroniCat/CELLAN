//! Cached spatial index and merged-interval summary for multi-area selections (`sel` + `extra_sel`).
//!
//! Eliminates per-frame `O(K)` overlay scans, `2 * O(K log K)` header interval rebuilds,
//! per-frame `sel_rects()` heap clones, and `O(N * K)` predicate scans when Go To Special /
//! Go To Visible produces thousands of disjoint rectangles.

use std::hash::{Hash, Hasher};

pub(crate) type CellRect = (u32, u32, u32, u32);

/// Rectangles taller than this row span are bucketed separately so a single whole-column
/// selection (`0..=1_048_575`) cannot inflate `prefix_max_r2` for thousands of 1-row islands.
const TALL_ROW_SPAN: u32 = 64;

#[inline]
pub(crate) fn normalize_rect(r: CellRect) -> CellRect {
    (r.0.min(r.2), r.1.min(r.3), r.0.max(r.2), r.1.max(r.3))
}

#[inline]
fn rects_overlap(a: CellRect, b: CellRect) -> bool {
    a.0 <= b.2 && a.2 >= b.0 && a.1 <= b.3 && a.3 >= b.1
}

/// Fast O(1) cache key for `SelectionIndex`.
///
/// Combines explicit `extra_sel_rev` with pointer, length, and sampled elements (exact hash
/// when `extra_sel.len() <= 16`) so even direct test assignments to `doc.view.extra_sel`
/// without bumping `extra_sel_rev` cannot serve stale data.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SelectionIndexKey {
    pub(crate) sheet_id: u64,
    pub(crate) merges_rev: u64,
    pub(crate) primary: CellRect,
    pub(crate) extra_sel_rev: u64,
    pub(crate) extra_len: usize,
    pub(crate) extra_ptr: usize,
    pub(crate) extra_sample_hash: u64,
}

impl SelectionIndexKey {
    #[inline]
    pub(crate) fn compute(
        sheet_id: u64,
        merges_rev: u64,
        primary: CellRect,
        extra_sel_rev: u64,
        extra_sel: &[CellRect],
    ) -> Self {
        let primary = normalize_rect(primary);
        let extra_len = extra_sel.len();
        let extra_ptr = if extra_len == 0 {
            0
        } else {
            extra_sel.as_ptr() as usize
        };
        let extra_sample_hash = if extra_len == 0 {
            0
        } else {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            extra_len.hash(&mut h);
            if extra_len <= 16 {
                for &r in extra_sel {
                    r.hash(&mut h);
                }
            } else {
                extra_sel[0].hash(&mut h);
                extra_sel[extra_len / 4].hash(&mut h);
                extra_sel[extra_len / 2].hash(&mut h);
                extra_sel[(extra_len * 3) / 4].hash(&mut h);
                extra_sel[extra_len - 1].hash(&mut h);
            }
            h.finish()
        };
        Self {
            sheet_id,
            merges_rev,
            primary,
            extra_sel_rev,
            extra_len,
            extra_ptr,
            extra_sample_hash,
        }
    }
}

/// Two-tier row-sorted interval index (`short` <= 64 rows, `tall` > 64 rows).
#[derive(Clone, Debug, Default)]
struct RectBandIndex {
    short: Vec<CellRect>,
    short_prefix_max_r2: Vec<u32>,
    tall: Vec<CellRect>,
    tall_prefix_max_r2: Vec<u32>,
    bbox: Option<CellRect>,
}

impl RectBandIndex {
    fn from_normalized(rects: &[CellRect]) -> Self {
        if rects.is_empty() {
            return Self::default();
        }
        let mut short = Vec::new();
        let mut tall = Vec::new();
        let mut min_r = u32::MAX;
        let mut min_c = u32::MAX;
        let mut max_r = 0u32;
        let mut max_c = 0u32;
        for &r in rects {
            min_r = min_r.min(r.0);
            min_c = min_c.min(r.1);
            max_r = max_r.max(r.2);
            max_c = max_c.max(r.3);
            if r.2.saturating_sub(r.0) > TALL_ROW_SPAN {
                tall.push(r);
            } else {
                short.push(r);
            }
        }
        short.sort_unstable();
        tall.sort_unstable();
        let short_prefix_max_r2 = build_prefix_max_r2(&short);
        let tall_prefix_max_r2 = build_prefix_max_r2(&tall);
        Self {
            short,
            short_prefix_max_r2,
            tall,
            tall_prefix_max_r2,
            bbox: Some((min_r, min_c, max_r, max_c)),
        }
    }

    #[inline]
    fn slice_in_row_band<'a>(
        rects: &'a [CellRect],
        prefix_max: &[u32],
        r_lo: u32,
        r_hi: u32,
    ) -> &'a [CellRect] {
        if rects.is_empty() || r_lo > r_hi {
            return &[];
        }
        let start = prefix_max.partition_point(|&mb| mb < r_lo);
        if start >= rects.len() {
            return &[];
        }
        let end = rects.partition_point(|r| r.0 <= r_hi);
        if start < end {
            &rects[start..end]
        } else {
            &[]
        }
    }

    #[inline]
    fn visit_row_band(&self, r_lo: u32, r_hi: u32, mut f: impl FnMut(CellRect)) {
        let Some(b) = self.bbox else {
            return;
        };
        if r_hi < b.0 || r_lo > b.2 || r_lo > r_hi {
            return;
        }
        for &r in Self::slice_in_row_band(&self.tall, &self.tall_prefix_max_r2, r_lo, r_hi) {
            if r.2 >= r_lo && r.0 <= r_hi {
                f(r);
            }
        }
        for &r in Self::slice_in_row_band(&self.short, &self.short_prefix_max_r2, r_lo, r_hi) {
            if r.2 >= r_lo && r.0 <= r_hi {
                f(r);
            }
        }
    }

    #[inline]
    fn overlaps_rect(&self, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
        let Some(b) = self.bbox else {
            return false;
        };
        let (r1, r2) = (r1.min(r2), r1.max(r2));
        let (c1, c2) = (c1.min(c2), c1.max(c2));
        if r2 < b.0 || r1 > b.2 || c2 < b.1 || c1 > b.3 {
            return false;
        }
        for &r in Self::slice_in_row_band(&self.tall, &self.tall_prefix_max_r2, r1, r2) {
            if r.2 >= r1 && r.0 <= r2 && r.3 >= c1 && r.1 <= c2 {
                return true;
            }
        }
        for &r in Self::slice_in_row_band(&self.short, &self.short_prefix_max_r2, r1, r2) {
            if r.2 >= r1 && r.0 <= r2 && r.3 >= c1 && r.1 <= c2 {
                return true;
            }
        }
        false
    }
}

fn build_prefix_max_r2(sorted: &[CellRect]) -> Vec<u32> {
    let mut out = Vec::with_capacity(sorted.len());
    let mut cur = 0u32;
    for &r in sorted {
        cur = cur.max(r.2);
        out.push(cur);
    }
    out
}

/// Merge a list of inclusive `[lo, hi]` intervals into sorted, non-adjacent closed intervals.
pub(crate) fn merge_intervals(mut raw: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    if raw.len() <= 1 {
        return raw;
    }
    raw.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(raw.len().min(256));
    for (a, b) in raw {
        if let Some(last) = out.last_mut() {
            if a <= last.1.saturating_add(1) {
                last.1 = last.1.max(b);
                continue;
            }
        }
        out.push((a, b));
    }
    out
}

#[inline]
pub(crate) fn interval_contains(ivs: &[(u32, u32)], x: u32) -> bool {
    let idx = ivs.partition_point(|&(a, _)| a <= x);
    idx > 0 && x <= ivs[idx - 1].1
}

#[inline]
pub(crate) fn interval_overlaps(ivs: &[(u32, u32)], lo: u32, hi: u32) -> bool {
    let idx = ivs.partition_point(|&(_, b)| b < lo);
    idx < ivs.len() && ivs[idx].0 <= hi
}

/// Verify in `O(K log K)` (and `O(K)` when already sorted / vertically separated) whether
/// every pair of rectangles in `sorted_rects` (sorted by `(r1, c1, r2, c2)`) is pairwise disjoint.
///
/// Conservative cap on pathological >128-way concurrent vertical overlap returns `false` so
/// worst-case runtime is strictly bounded.
pub(crate) fn sorted_rects_are_pairwise_disjoint(sorted_rects: &[CellRect]) -> bool {
    if sorted_rects.len() <= 1 {
        return true;
    }
    let mut active: Vec<CellRect> = Vec::new();
    let mut max_active_r2 = 0u32;
    for &cur in sorted_rects {
        if active.is_empty() {
            active.push(cur);
            max_active_r2 = cur.2;
            continue;
        }
        if cur.0 > max_active_r2 {
            // Completely below every previous rectangle — O(1) reset.
            active.clear();
            active.push(cur);
            max_active_r2 = cur.2;
            continue;
        }
        active.retain(|r| r.2 >= cur.0);
        if active.len() > 128 {
            return false;
        }
        for &prev in &active {
            if rects_overlap(prev, cur) {
                return false;
            }
        }
        active.push(cur);
        max_active_r2 = max_active_r2.max(cur.2);
    }
    true
}

/// Standalone `O(K log K)` pairwise-disjoint check for arbitrary unsorted rect slices.
pub(crate) fn rects_are_pairwise_disjoint(rects: &[CellRect]) -> bool {
    if rects.len() <= 1 {
        return true;
    }
    // Fast O(K) check if already sorted and vertically non-overlapping (e.g. Go To Blanks output).
    let mut strictly_vertical_sorted = true;
    let mut prev_r2 = 0u32;
    for (i, &raw) in rects.iter().enumerate() {
        let r = normalize_rect(raw);
        if i > 0 && r.0 <= prev_r2 {
            strictly_vertical_sorted = false;
            break;
        }
        prev_r2 = r.2;
    }
    if strictly_vertical_sorted {
        return true;
    }
    let mut sorted: Vec<CellRect> = rects.iter().copied().map(normalize_rect).collect();
    sorted.sort_unstable();
    sorted_rects_are_pairwise_disjoint(&sorted)
}

/// Cached read-only spatial index for the active sheet's selection (`sel`/`sel_end` + `extra_sel`).
#[derive(Clone, Debug)]
pub(crate) struct SelectionIndex {
    key: SelectionIndexKey,
    primary_expanded: CellRect,
    extra_expanded: RectBandIndex,
    all_raw: RectBandIndex,
    all_sorted_raw: Vec<CellRect>,
    extra_row_intervals: Vec<(u32, u32)>,
    extra_col_intervals: Vec<(u32, u32)>,
    extra_spotlight_row_intervals: Option<Vec<(u32, u32)>>,
    extra_spotlight_col_intervals: Option<Vec<(u32, u32)>>,
    extra_whole_col_intervals: Vec<(u32, u32)>,
    total_area: u64,
    known_disjoint: bool,
    fingerprint: u64,
}

impl SelectionIndex {
    pub(crate) fn build(
        key: SelectionIndexKey,
        extra_sel: &[CellRect],
        has_merges: bool,
        expand_single: impl Fn(u32, u32) -> Option<CellRect>,
        expand_closure: impl Fn(CellRect) -> CellRect,
    ) -> Self {
        let primary = key.primary;
        let primary_expanded = if has_merges && primary.0 == primary.2 && primary.1 == primary.3 {
            expand_single(primary.0, primary.1).unwrap_or(primary)
        } else {
            primary
        };

        let area_of = |r: CellRect| -> u64 {
            (u64::from(r.2.saturating_sub(r.0)) + 1) * (u64::from(r.3.saturating_sub(r.1)) + 1)
        };

        if extra_sel.is_empty() {
            let total_area = area_of(primary_expanded);
            let mut h = std::collections::hash_map::DefaultHasher::new();
            key.sheet_id.hash(&mut h);
            primary_expanded.hash(&mut h);
            let fingerprint = h.finish();
            let all_sorted_raw = vec![primary_expanded];
            let all_raw = RectBandIndex::from_normalized(&all_sorted_raw);
            return Self {
                key,
                primary_expanded,
                extra_expanded: RectBandIndex::default(),
                all_raw,
                all_sorted_raw,
                extra_row_intervals: Vec::new(),
                extra_col_intervals: Vec::new(),
                extra_spotlight_row_intervals: None,
                extra_spotlight_col_intervals: None,
                extra_whole_col_intervals: Vec::new(),
                total_area,
                known_disjoint: true,
                fingerprint,
            };
        }

        let mut all_sorted_raw: Vec<CellRect> = Vec::with_capacity(extra_sel.len() + 1);
        let mut extra_exp_vec: Vec<CellRect> = Vec::with_capacity(extra_sel.len());
        let mut total_area = area_of(primary_expanded);

        let mut uniform_col: Option<(u32, u32)> = None;
        let mut cols_uniform = true;

        for &raw in extra_sel {
            let norm = normalize_rect(raw);
            total_area = total_area.saturating_add(area_of(norm));
            all_sorted_raw.push(norm);
            let exp = if has_merges {
                if norm.0 == norm.2 && norm.1 == norm.3 {
                    // Single cell: merges are pairwise disjoint, so expanding the containing merge
                    // is already its exact merge closure without running the multi-cell closure loop.
                    expand_single(norm.0, norm.1).unwrap_or(norm)
                } else {
                    expand_closure(norm)
                }
            } else {
                norm
            };
            match uniform_col {
                None => uniform_col = Some((exp.1, exp.3)),
                Some(prev) if prev != (exp.1, exp.3) => cols_uniform = false,
                _ => {}
            }
            extra_exp_vec.push(exp);
        }
        all_sorted_raw.push(primary_expanded);
        all_sorted_raw.sort_unstable();

        let known_disjoint = sorted_rects_are_pairwise_disjoint(&all_sorted_raw);
        let all_raw = RectBandIndex::from_normalized(&all_sorted_raw);
        let extra_expanded = RectBandIndex::from_normalized(&extra_exp_vec);

        let extra_row_intervals = {
            let raw_rows: Vec<(u32, u32)> = extra_exp_vec.iter().map(|r| (r.0, r.2)).collect();
            // Already nearly sorted; `merge_intervals` uses Rust's adaptive driftsort.
            if raw_rows.len() > 1 {
                merge_intervals(raw_rows)
            } else {
                raw_rows
            }
        };
        let extra_col_intervals = if cols_uniform {
            uniform_col.map(|iv| vec![iv]).unwrap_or_default()
        } else {
            let raw_cols: Vec<(u32, u32)> = extra_exp_vec.iter().map(|r| (r.1, r.3)).collect();
            merge_intervals(raw_cols)
        };

        let is_whole_col = |r: CellRect| r.0 == 0 && r.2 >= sheetcore::sync::MAX_ROWS - 1;
        let is_whole_row = |r: CellRect| r.1 == 0 && r.3 >= sheetcore::sync::MAX_COLS - 1;
        let has_whole_col = extra_exp_vec.iter().copied().any(is_whole_col);
        let has_whole_row = extra_exp_vec.iter().copied().any(is_whole_row);
        let extra_spotlight_row_intervals = if has_whole_col {
            let raw: Vec<(u32, u32)> = extra_exp_vec
                .iter()
                .copied()
                .filter(|&r| !is_whole_col(r))
                .map(|r| (r.0, r.2))
                .collect();
            Some(merge_intervals(raw))
        } else {
            None
        };
        let extra_spotlight_col_intervals = if has_whole_row {
            let raw: Vec<(u32, u32)> = extra_exp_vec
                .iter()
                .copied()
                .filter(|&r| !is_whole_row(r))
                .map(|r| (r.1, r.3))
                .collect();
            Some(merge_intervals(raw))
        } else {
            None
        };
        let extra_whole_col_intervals = if has_whole_col {
            let raw: Vec<(u32, u32)> = extra_exp_vec
                .iter()
                .copied()
                .filter(|&r| is_whole_col(r) && !is_whole_row(r))
                .map(|r| (r.1, r.3))
                .collect();
            merge_intervals(raw)
        } else {
            Vec::new()
        };

        let mut h = std::collections::hash_map::DefaultHasher::new();
        key.sheet_id.hash(&mut h);
        primary_expanded.hash(&mut h);
        all_sorted_raw.len().hash(&mut h);
        for &r in &all_sorted_raw {
            r.hash(&mut h);
        }
        let fingerprint = h.finish();

        Self {
            key,
            primary_expanded,
            extra_expanded,
            all_raw,
            all_sorted_raw,
            extra_row_intervals,
            extra_col_intervals,
            extra_spotlight_row_intervals,
            extra_spotlight_col_intervals,
            extra_whole_col_intervals,
            total_area,
            known_disjoint,
            fingerprint,
        }
    }

    #[inline]
    pub(crate) fn key(&self) -> SelectionIndexKey {
        self.key
    }

    #[inline]
    pub(crate) fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    #[inline]
    pub(crate) fn rect_count(&self) -> usize {
        self.all_sorted_raw.len()
    }

    #[inline]
    pub(crate) fn total_area(&self) -> u64 {
        self.total_area
    }

    #[inline]
    pub(crate) fn known_disjoint(&self) -> bool {
        self.known_disjoint
    }

    #[inline]
    pub(crate) fn extra_row_intervals(&self) -> &[(u32, u32)] {
        &self.extra_row_intervals
    }

    #[inline]
    pub(crate) fn extra_col_intervals(&self) -> &[(u32, u32)] {
        &self.extra_col_intervals
    }

    #[inline]
    pub(crate) fn spotlight_extra_row_intervals(&self) -> &[(u32, u32)] {
        self.extra_spotlight_row_intervals
            .as_deref()
            .unwrap_or(&self.extra_row_intervals)
    }

    #[inline]
    pub(crate) fn spotlight_extra_col_intervals(&self) -> &[(u32, u32)] {
        self.extra_spotlight_col_intervals
            .as_deref()
            .unwrap_or(&self.extra_col_intervals)
    }

    #[inline]
    pub(crate) fn extra_whole_col_intervals(&self) -> &[(u32, u32)] {
        &self.extra_whole_col_intervals
    }

    #[inline]
    pub(crate) fn all_sorted_raw(&self) -> &[CellRect] {
        &self.all_sorted_raw
    }

    /// O(1) bbox reject + O(log K) overlap test against raw `primary + extra_sel`.
    #[inline]
    pub(crate) fn overlaps_rect(&self, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
        self.all_raw.overlaps_rect(r1, c1, r2, c2)
    }

    /// O(1) bbox reject + O(log K) point containment test against raw `primary + extra_sel`.
    #[inline]
    pub(crate) fn contains_cell(&self, r: u32, c: u32) -> bool {
        self.all_raw.overlaps_rect(r, c, r, c)
    }

    /// O(log K) point containment test against merge-expanded `primary + extra_sel`
    /// (matches `expanded_sel_rects().any(...)` for right-click selection preservation).
    #[inline]
    pub(crate) fn expanded_contains_cell(&self, r: u32, c: u32) -> bool {
        let p = self.primary_expanded;
        if r >= p.0 && r <= p.2 && c >= p.1 && c <= p.3 {
            return true;
        }
        self.extra_expanded.overlaps_rect(r, c, r, c)
    }

    /// Visit merge-expanded `extra_sel` rects intersecting up to two row bands (e.g. frozen band
    /// + scrolled body band, or split top + split bottom), guaranteeing each intersecting rect
    /// is visited at most once.
    pub(crate) fn visit_extra_in_row_bands(
        &self,
        band_a: Option<(u32, u32)>,
        band_b: Option<(u32, u32)>,
        mut f: impl FnMut(CellRect),
    ) {
        match (band_a, band_b) {
            (None, None) => {}
            (Some((lo, hi)), None) | (None, Some((lo, hi))) => {
                self.extra_expanded.visit_row_band(lo, hi, f);
            }
            (Some((a0, a1)), Some((b0, b1))) => {
                if a0 <= b1 && b0 <= a1 {
                    self.extra_expanded
                        .visit_row_band(a0.min(b0), a1.max(b1), f);
                } else {
                    self.extra_expanded.visit_row_band(a0, a1, &mut f);
                    self.extra_expanded.visit_row_band(b0, b1, |rect| {
                        // Skip any tall rect already emitted during `band_a`.
                        if !(rect.0 <= a1 && rect.2 >= a0) {
                            f(rect);
                        }
                    });
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EditBlockedCacheKey {
    pub(crate) sel_key: SelectionIndexKey,
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) doc_gen: u64,
    pub(crate) style_rev: u64,
    pub(crate) styles_len: usize,
    pub(crate) row_styles_len: usize,
    pub(crate) col_styles_len: usize,
    pub(crate) prot_ranges_len: usize,
    pub(crate) prot_ranges_ptr: usize,
    pub(crate) range_grants_len: usize,
    pub(crate) range_grants_ptr: usize,
    pub(crate) has_net: bool,
    pub(crate) room_lost: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CommentSelCacheKey {
    pub(crate) sel_key: SelectionIndexKey,
    pub(crate) doc_gen: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) style_rev: u64,
    pub(crate) notes_len: usize,
    pub(crate) threads_len: usize,
    pub(crate) notes_dirty: bool,
    pub(crate) threads_dirty: bool,
}

#[derive(Default)]
pub(crate) struct SelectionPredicatesCache {
    pub(crate) edit_blocked: Option<(EditBlockedCacheKey, bool)>,
    pub(crate) has_merge: Option<(SelectionIndexKey, bool)>,
    pub(crate) has_comment: Option<(CommentSelCacheKey, bool)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DvIndexCacheKey {
    pub(crate) sheet_id: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) doc_gen: u64,
    pub(crate) dv_len: usize,
    pub(crate) dv_ptr: usize,
    pub(crate) first_ranges_len: usize,
    pub(crate) last_ranges_len: usize,
}

impl DvIndexCacheKey {
    #[inline]
    pub(crate) fn compute(
        sheet_id: u64,
        wb_epoch: u64,
        doc_gen: u64,
        dv: &[sheetcore::dv::DataValidation],
    ) -> Self {
        let dv_len = dv.len();
        Self {
            sheet_id,
            wb_epoch,
            doc_gen,
            dv_len,
            dv_ptr: if dv_len == 0 { 0 } else { dv.as_ptr() as usize },
            first_ranges_len: dv.first().map_or(0, |d| d.ranges.len()),
            last_ranges_len: dv.last().map_or(0, |d| d.ranges.len()),
        }
    }
}

pub(crate) struct DvIndexCache {
    pub(crate) key: DvIndexCacheKey,
    pub(crate) index: sheetcore::dv::DvIndex,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_index_culls_5869_alternating_rects_and_handles_tall_plus_short() {
        let mut extra: Vec<CellRect> = (1..5869u32).map(|i| (i * 2, 2, i * 2, 2)).collect();
        // Also mix in a whole-column tall selection on column 5
        extra.push((0, 5, 1_048_575, 5));
        let key = SelectionIndexKey::compute(1, 0, (0, 2, 0, 2), 1, &extra);
        let idx = SelectionIndex::build(key, &extra, false, |_, _| None, |r| r);
        assert!(idx.known_disjoint());
        assert_eq!(idx.rect_count(), 5870);
        assert_eq!(idx.extra_col_intervals(), &[(2, 2), (5, 5)]);
        assert_eq!(idx.extra_row_intervals(), &[(0, 1_048_575)]);
        assert_eq!(idx.extra_whole_col_intervals(), &[(5, 5)]);
        assert_eq!(
            idx.spotlight_extra_row_intervals().first().copied(),
            Some((2, 2))
        );
        assert!(
            idx.spotlight_extra_row_intervals().len() == 5868,
            "whole-col selection must not flood spotlight_extra_row_intervals"
        );
        assert_eq!(idx.spotlight_extra_col_intervals(), &[(2, 2), (5, 5)]);

        // Viewport rows 5000..=5040 + frozen row 0..=0
        let mut visited = Vec::new();
        idx.visit_extra_in_row_bands(Some((0, 0)), Some((5000, 5040)), |r| visited.push(r));
        // Should contain the tall col-5 rect ONCE + rows 5000,5002,...,5040 (21 rects)
        assert_eq!(visited.len(), 22);
        assert_eq!(
            visited.iter().filter(|&&r| r == (0, 5, 1_048_575, 5)).count(),
            1,
            "tall rect spanning frozen+body must not be visited twice"
        );
        assert!(idx.overlaps_rect(5000, 2, 5000, 2));
        assert!(!idx.overlaps_rect(5001, 2, 5001, 2));
        assert!(idx.overlaps_rect(5001, 5, 5001, 5));
        assert!(!idx.overlaps_rect(5000, 3, 5040, 4));
    }

    #[test]
    fn selection_index_detects_overlapping_and_duplicate_rects() {
        let extra = vec![(0, 0, 5, 0), (5, 0, 10, 0)];
        let key = SelectionIndexKey::compute(1, 0, (20, 0, 20, 0), 1, &extra);
        let idx = SelectionIndex::build(key, &extra, false, |_, _| None, |r| r);
        assert!(!idx.known_disjoint());
        assert!(!rects_are_pairwise_disjoint(&extra));

        let disjoint = vec![(0, 0, 4, 0), (5, 0, 10, 0), (0, 2, 10, 2)];
        assert!(rects_are_pairwise_disjoint(&disjoint));
    }
}
