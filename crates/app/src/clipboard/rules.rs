//! Range rules travel with the internal clipboard in compact clipboard coordinates.
mod validation;
pub(crate) use validation::CopiedValidations;
use crate::SheetApp;
use sheetcore::{
    Sheet,
    cf::{CfBlock, CfSheet, Dxf},
};

type Rect = (u32, u32, u32, u32);

#[derive(Clone, Default, PartialEq)]
pub(crate) struct CopiedRules {
    blocks: Vec<((u32, u32), CfBlock)>,
    dxfs: Vec<Dxf>,
}

fn compact(first: u32, last: u32, limit: (u32, u32), items: Option<&[u32]>) -> Option<(u32, u32)> {
    if let Some(items) = items {
        let start = items.partition_point(|v| *v < first);
        let end = items.partition_point(|v| *v <= last);
        return (start < end).then(|| (start as u32, end as u32 - 1));
    }
    let lo = first.max(limit.0);
    let hi = last.min(limit.1);
    (lo <= hi).then(|| (lo - limit.0, hi - limit.0))
}

fn repeated(first: u32, last: u32, tile: u32, size: u32) -> Vec<(u32, u32)> {
    if first == 0 && last + 1 == tile {
        return vec![(0, size - 1)];
    }
    (0..size)
        .step_by(tile as usize)
        .take_while(|base| base + first < size)
        .map(|base| (base + first, (base + last).min(size - 1)))
        .collect()
}

/// Find contiguous physical runs without walking every row of a full-column clipboard.
fn physical_runs(first: u32, last: u32, at: &impl Fn(u32) -> u32) -> Vec<(u32, u32)> {
    let start = at(first);
    let end = at(last);
    if end - start == last - first {
        return vec![(start, end)];
    }
    let mut runs = Vec::new();
    let mut lo = first;
    while lo <= last {
        let start = at(lo);
        let mut hi = last;
        let mut end = lo;
        while end < hi {
            let mid = end + (hi - end).div_ceil(2);
            if at(mid) - start == mid - lo {
                end = mid;
            } else {
                hi = mid - 1;
            }
        }
        runs.push((start, at(end)));
        lo = end + 1;
    }
    runs
}

fn mapped_ranges(
    source: &[Rect],
    col: u32,
    tile: (u32, u32),
    size: (u32, u32),
    at: &impl Fn(u32) -> u32,
    transpose: bool,
    mask: Option<&[Rect]>,
) -> Vec<Rect> {
    let mut ranges = Vec::new();
    for &(mut a, mut b, mut c, mut d) in source {
        if transpose {
            std::mem::swap(&mut a, &mut b);
            std::mem::swap(&mut c, &mut d);
        }
        let columns = repeated(b, d, tile.1, size.1);
        for (top, bottom) in repeated(a, c, tile.0, size.0) {
            for (r1, r2) in physical_runs(top, bottom, at) {
                for &(left, right) in &columns {
                    let rect = (r1, col + left, r2, col + right);
                    if let Some(mask) = mask {
                        let lo = mask.partition_point(|p| p.2 < r1);
                        let hi = mask.partition_point(|p| p.0 <= r2);
                        for &(mr, mc, ms, md) in &mask[lo..hi] {
                            let part = (r1.max(mr), rect.1.max(mc), r2.min(ms), rect.3.min(md));
                            if part.0 <= part.2 && part.1 <= part.3 {
                                ranges.push(part);
                            }
                        }
                    } else {
                        ranges.push(rect);
                    }
                }
            }
        }
    }
    ranges.sort_unstable();
    ranges.dedup();
    ranges
}

fn target_ranges(col: u32, size: (u32, u32), at: &impl Fn(u32) -> u32) -> Vec<Rect> {
    physical_runs(0, size.0 - 1, at)
        .into_iter()
        .map(|(a, b)| (a, col, b, col + size.1 - 1))
        .collect()
}

fn touches_cuts((r, c, s, d): Rect, cuts: &[Rect]) -> bool {
    let lo = cuts.partition_point(|p| p.2 < r);
    let hi = cuts.partition_point(|p| p.0 <= s);
    cuts[lo..hi].iter().any(|p| p.1 <= d && c <= p.3)
}

impl CopiedRules {
    pub(super) fn capture(
        sh: &Sheet,
        rect: Rect,
        rows: Option<&[u32]>,
        cols: Option<&[u32]>,
    ) -> Self {
        let mut out = Self::default();
        for block in &sh.cf.blocks {
            let Some(&(ar, ac, _, _)) = block.ranges.first() else {
                continue;
            };
            let ranges: Vec<_> = block
                .ranges
                .iter()
                .filter_map(|&(a, b, c, d)| {
                    let (r1, r2) = compact(a, c, (rect.0, rect.2), rows)?;
                    let (c1, c2) = compact(b, d, (rect.1, rect.3), cols)?;
                    Some((r1, c1, r2, c2))
                })
                .collect();
            if !ranges.is_empty() && !block.rules.is_empty() {
                out.blocks.push((
                    (ar, ac),
                    CfBlock {
                        ranges,
                        rules: block.rules.clone(),
                    },
                ));
            }
        }
        let mut remap = vec![usize::MAX; sh.cf.dxfs.len()];
        for (_, block) in &mut out.blocks {
            for rule in &mut block.rules {
                if let Some(id) = rule.kind.dxf_id()
                    && id < remap.len()
                {
                    if remap[id] == usize::MAX {
                        remap[id] = out.dxfs.len();
                        out.dxfs.push(sh.cf.dxfs[id].clone());
                    }
                    rule.kind.remap_dxf(&remap);
                }
            }
        }
        out
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Only gate a room operation when the cells actually being written carry
    /// a copied rule or intersect one that would be removed at the destination.
    pub(crate) fn touches(
        &self,
        dest: &CfSheet,
        col: u32,
        tile: (u32, u32),
        size: (u32, u32),
        at: impl Fn(u32) -> u32,
        transpose: bool,
        mask: Option<&[Rect]>,
    ) -> bool {
        if !self.is_empty()
            && (mask.is_none()
                || self.blocks.iter().any(|(_, b)| {
                    !mapped_ranges(&b.ranges, col, tile, size, &at, transpose, mask).is_empty()
                }))
        {
            return true;
        }
        if dest.blocks.is_empty() {
            return false;
        }
        let runs;
        let cuts = match mask {
            Some(mask) => mask,
            None => {
                runs = target_ranges(col, size, &at);
                &runs
            }
        };
        dest.blocks
            .iter()
            .flat_map(|b| &b.ranges)
            .any(|&rect| touches_cuts(rect, cuts))
    }

    pub(crate) fn touches_row_intervals(
        &self,
        dest: &CfSheet,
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
        if dest.blocks.is_empty() {
            return false;
        }
        let cuts: Vec<Rect> = intervals
            .iter()
            .map(|&(r1, r2)| (r1, col, r2, col + dst_w - 1))
            .collect();
        dest.blocks
            .iter()
            .flat_map(|b| &b.ranges)
            .any(|&rect| touches_cuts(rect, &cuts))
    }

    /// A rule with disjoint copied ranges remains one rule, including its statistics.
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
        let mut incoming = Vec::new();
        for ((ar, ac), block) in &self.blocks {
            let ranges = mapped_ranges(&block.ranges, col, tile, size, &at, transpose, mask);
            if let Some(&(r, c, _, _)) = ranges.first() {
                let mut rules = block.rules.clone();
                SheetApp::translate_cf_rules(
                    &mut rules,
                    i64::from(r) - i64::from(*ar),
                    i64::from(c) - i64::from(*ac),
                    &sh.name,
                );
                incoming.push(CfBlock { ranges, rules });
            }
        }
        let cleared = if let Some(mask) = mask {
            mask.to_vec()
        } else {
            target_ranges(col, size, &at)
        };
        remove_rules(sh, &cleared);
        self.install_blocks(sh, incoming);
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
        let mut incoming = Vec::new();
        for ((ar, ac), block) in &self.blocks {
            let mut ranges = Vec::new();
            for &(_, b, _, d) in &block.ranges {
                let columns = repeated(b, d, tile_w, dst_w);
                for &(r1, r2) in intervals {
                    for &(left, right) in &columns {
                        ranges.push((r1, col + left, r2, col + right));
                    }
                }
            }
            ranges.sort_unstable();
            ranges.dedup();
            if let Some(&(r, c, _, _)) = ranges.first() {
                let mut rules = block.rules.clone();
                SheetApp::translate_cf_rules(
                    &mut rules,
                    i64::from(r) - i64::from(*ar),
                    i64::from(c) - i64::from(*ac),
                    &sh.name,
                );
                incoming.push(CfBlock { ranges, rules });
            }
        }
        let cleared: Vec<Rect> = intervals
            .iter()
            .map(|&(r1, r2)| (r1, col, r2, col + dst_w - 1))
            .collect();
        remove_rules(sh, &cleared);
        self.install_blocks(sh, incoming);
    }

    fn install_blocks(&self, sh: &mut Sheet, mut incoming: Vec<CfBlock>) {
        let dxf_map: Vec<_> = self
            .dxfs
            .iter()
            .map(|d| {
                if let Some(i) = sh.cf.dxfs.iter().position(|v| v == d) {
                    return i;
                }
                sh.cf.dxfs.push(d.clone());
                sh.cf.dxfs.len() - 1
            })
            .collect();
        let max_priority = sh
            .cf
            .blocks
            .iter()
            .flat_map(|b| &b.rules)
            .map(|r| r.priority)
            .max()
            .unwrap_or(0);
        let mut ordered: Vec<_> = incoming
            .iter()
            .enumerate()
            .flat_map(|(bi, b)| {
                b.rules.iter().enumerate().map(move |(ri, r)| {
                    (
                        if r.priority == 0 {
                            u32::MAX
                        } else {
                            r.priority
                        },
                        bi,
                        ri,
                    )
                })
            })
            .collect();
        ordered.sort_unstable();
        for (idx, (_, bi, ri)) in ordered.into_iter().enumerate() {
            let rule = &mut incoming[bi].rules[ri];
            rule.kind.remap_dxf(&dxf_map);
            rule.priority = max_priority.saturating_add(idx as u32 + 1);
        }
        sh.cf.blocks.extend(incoming);
        sh.cf_dirty = true;
        sh.bump_display_style_revision();
    }
}

/// The paste mask consists of ordered, non-overlapping row bands. Each band can
/// contain several disjoint column intervals when Paste Special skips blanks.
/// Subtract the bands in one pass so an alternating filter scales with row runs.
fn remaining_ranges(ranges: &[Rect], cuts: &[Rect]) -> Vec<Rect> {
    let mut out = Vec::new();
    for &(top, left, bottom, right) in ranges {
        let first = cuts.partition_point(|cut| cut.2 < top);
        let last = cuts.partition_point(|cut| cut.0 <= bottom);
        let mut row = top;
        for band in cuts[first..last].chunk_by(|a, b| a.0 == b.0 && a.2 == b.2) {
            let y1 = band[0].0.max(top);
            let y2 = band[0].2.min(bottom);
            let start = band.partition_point(|cut| cut.3 < left);
            let end = band.partition_point(|cut| cut.1 <= right);
            if start == end {
                continue;
            }
            if row < y1 {
                out.push((row, left, y1 - 1, right));
            }
            let mut x = left;
            for &(_, a, _, b) in &band[start..end] {
                if x < a {
                    out.push((y1, x, y2, a - 1));
                }
                x = b + 1;
            }
            if x <= right {
                out.push((y1, x, y2, right));
            }
            row = y2 + 1;
        }
        if row <= bottom {
            out.push((row, left, bottom, right));
        }
    }
    out
}

fn remove_rules(sh: &mut Sheet, cuts: &[Rect]) {
    for block in &mut sh.cf.blocks {
        let Some(&(ar, ac, _, _)) = block.ranges.first() else {
            continue;
        };
        block.ranges = remaining_ranges(&block.ranges, cuts);
        if let Some(&(r, c, _, _)) = block.ranges.first() {
            SheetApp::translate_cf_rules(
                &mut block.rules,
                i64::from(r) - i64::from(ar),
                i64::from(c) - i64::from(ac),
                &sh.name,
            );
        }
    }
    sh.cf.blocks.retain(|b| !b.ranges.is_empty());
}

#[derive(Clone)]
pub(crate) struct LastPasteRules {
    pub source: CopiedRules,
    pub original: std::sync::Arc<CfSheet>,
    pub expected: std::sync::Arc<CfSheet>,
    pub tile: (u32, u32),
}

impl SheetApp {
    pub(crate) fn last_paste_rules(
        &self,
        internal: bool,
        tile: (u32, u32),
    ) -> Option<LastPasteRules> {
        if !internal
            || (self.clipboard.clip_cf.is_empty() && self.wb.sheet(self.sheet_idx).cf.blocks.is_empty())
        {
            return None;
        }
        let original = std::sync::Arc::new(self.wb.sheet(self.sheet_idx).cf.clone());
        Some(LastPasteRules {
            source: self.clipboard.clip_cf.clone(),
            original: original.clone(),
            expected: original,
            tile,
        })
    }
    pub(crate) fn can_paste_rules(&mut self, carry: bool) -> bool {
        if !carry {
            return true;
        }
        if (self.net.is_some() || self.doc.collab.room_lost)
            && self.net.as_ref().is_none_or(|n| !n.supports_conditional_paste())
        {
            self.status = "此协作房间尚未协商条件格式粘贴，请升级后重试或仅粘贴值".into();
            return false;
        }
        !self.prot_denied(sheetcore::protection::ProtOp::FormatCells, "粘贴条件格式")
    }

    pub(super) fn can_cut_rules(&mut self, source: Option<usize>) -> bool {
        if !self.clipboard.clip_cf.is_empty()
            && source.is_some_and(|si| {
                self.wb
                    .sheet(si)
                    .protection
                    .as_ref()
                    .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::FormatCells))
            })
        {
            self.status = "剪切来源工作表受保护，不能移除条件格式".into();
            return false;
        }
        true
    }

    pub(super) fn paste_rules_with_history(
        &mut self,
        col: u32,
        tile: (u32, u32),
        size: (u32, u32),
        at: impl Fn(u32) -> u32,
        history: &mut sheetcore::undo::MoveReferences,
    ) {
        let si = self.sheet_idx;
        let before = self.wb.sheet(si).cf.clone();
        let cut = self.cut_rules();
        self.clipboard.clip_cf
            .paste(self.wb.sheet_mut(si), col, tile, size, at, false, None);
        if let Some((source, old)) = cut
            && source != si
        {
            history.record_pasted_cf(self.wb.sheet(source), old);
        }
        history.record_pasted_cf(self.wb.sheet(si), before);
    }

    pub(super) fn cut_rules(&mut self) -> Option<(usize, CfSheet)> {
        let clip = self.clipboard.clip.as_ref()?;
        if !clip.cut || self.clipboard.clip_cf.is_empty() {
            return None;
        }
        let (r, c, r2, c2) = clip.rect;
        let n = clip
            .source_rows
            .as_ref()
            .map_or(r2 - r + 1, |rows| rows.len() as u32);
        let cuts: Vec<_> = physical_runs(0, n - 1, &|i| clip.source_row(i as usize))
            .into_iter()
            .map(|(a, b)| (a, c, b, c2))
            .collect();
        let sh = self.wb.sheet_mut(clip.sheet);
        let old = sh.cf.clone();
        remove_rules(sh, &cuts);
        sh.cf_dirty = true;
        sh.bump_display_style_revision();
        Some((clip.sheet, old))
    }
}
