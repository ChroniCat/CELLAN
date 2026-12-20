//! Range rules travel with the internal clipboard in compact clipboard coordinates.
mod validation;
pub(crate) use validation::CopiedValidations;
use crate::SheetApp;
use sheetcore::{
    Sheet,
    cf::{CfBlock, CfSheet, Dxf},
    transfer::{
        CellTransferPlan, Rect, compact_axis_range as compact, mapped_ranges_with as mapped_ranges,
        physical_runs_with as physical_runs, remaining_ranges, repeated_intervals as repeated,
        target_ranges_with as target_ranges, touches_cuts,
    },
};

#[derive(Clone, Default, PartialEq)]
pub(crate) struct CopiedRules {
    blocks: Vec<((u32, u32), CfBlock)>,
    dxfs: Vec<Dxf>,
}

impl CopiedRules {
    pub(crate) fn capture(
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
                        pivot: false,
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
                crate::cell_edit_ops::translate_cf_rules(
                    &mut rules,
                    i64::from(r) - i64::from(*ar),
                    i64::from(c) - i64::from(*ac),
                    &sh.name,
                );
                incoming.push(CfBlock { ranges, rules, pivot: false });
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

    pub(crate) fn touches_plan(&self, dest: &CfSheet, plan: &CellTransferPlan) -> bool {
        if !plan.policy.writes_conditional_format()
            || plan.dest_height() == 0
            || plan.dest_width() == 0
        {
            return false;
        }
        if !self.is_empty()
            && (plan.write_mask.is_none()
                || self
                    .blocks
                    .iter()
                    .any(|(_, b)| !plan.map_source_rects(&b.ranges).is_empty()))
        {
            return true;
        }
        if dest.blocks.is_empty() {
            return false;
        }
        let cuts = plan.target_rects();
        dest.blocks
            .iter()
            .flat_map(|b| &b.ranges)
            .any(|&rect| touches_cuts(rect, &cuts))
    }

    pub(crate) fn paste_plan(&self, sh: &mut Sheet, plan: &CellTransferPlan) {
        if !plan.policy.writes_conditional_format()
            || plan.dest_height() == 0
            || plan.dest_width() == 0
        {
            return;
        }
        let mut incoming = Vec::new();
        for ((ar, ac), block) in &self.blocks {
            let ranges = plan.map_source_rects(&block.ranges);
            if let Some(&(r, c, _, _)) = ranges.first() {
                let mut rules = block.rules.clone();
                crate::cell_edit_ops::translate_cf_rules(
                    &mut rules,
                    i64::from(r) - i64::from(*ar),
                    i64::from(c) - i64::from(*ac),
                    &sh.name,
                );
                incoming.push(CfBlock { ranges, rules, pivot: false });
            }
        }
        let cleared = plan.target_rects();
        remove_rules(sh, &cleared);
        self.install_blocks(sh, incoming);
    }

    pub(crate) fn touches_multi(
        &self,
        dest: &CfSheet,
        target: &sheetcore::transfer::MultiPasteTarget,
        tile: (u32, u32),
        transpose: bool,
        mask: Option<&[Rect]>,
    ) -> bool {
        if !self.is_empty()
            && (mask.is_none()
                || self.blocks.iter().any(|(_, b)| {
                    !target
                        .map_source_rects(&b.ranges, tile, transpose, mask)
                        .is_empty()
                }))
        {
            return true;
        }
        if dest.blocks.is_empty() {
            return false;
        }
        let cuts = match mask {
            Some(m) => std::borrow::Cow::Borrowed(m),
            None => std::borrow::Cow::Owned(target.disjoint_physical_rects()),
        };
        dest.blocks
            .iter()
            .flat_map(|b| &b.ranges)
            .any(|&rect| touches_cuts(rect, &cuts))
    }

    pub(crate) fn build_pasted_multi(
        &self,
        dest: &CfSheet,
        sheet_name: &str,
        target: &sheetcore::transfer::MultiPasteTarget,
        tile: (u32, u32),
        transpose: bool,
        mask: Option<&[Rect]>,
    ) -> CfSheet {
        let mut out = dest.clone();
        let cuts = match mask {
            Some(m) => m.to_vec(),
            None => target.disjoint_physical_rects(),
        };
        for block in &mut out.blocks {
            let Some(&(ar, ac, _, _)) = block.ranges.first() else {
                continue;
            };
            block.ranges = remaining_ranges(&block.ranges, &cuts);
            if let Some(&(r, c, _, _)) = block.ranges.first() {
                crate::cell_edit_ops::translate_cf_rules(
                    &mut block.rules,
                    i64::from(r) - i64::from(ar),
                    i64::from(c) - i64::from(ac),
                    sheet_name,
                );
            }
        }
        out.blocks.retain(|b| !b.ranges.is_empty());

        let mut incoming = Vec::new();
        for ((ar, ac), block) in &self.blocks {
            let ranges = target.map_source_rects(&block.ranges, tile, transpose, mask);
            if let Some(&(r, c, _, _)) = ranges.first() {
                let mut rules = block.rules.clone();
                crate::cell_edit_ops::translate_cf_rules(
                    &mut rules,
                    i64::from(r) - i64::from(*ar),
                    i64::from(c) - i64::from(*ac),
                    sheet_name,
                );
                incoming.push(CfBlock {
                    ranges,
                    rules,
                    pivot: false,
                });
            }
        }
        if !incoming.is_empty() {
            let dxf_map: Vec<_> = self
                .dxfs
                .iter()
                .map(|d| {
                    if let Some(i) = out.dxfs.iter().position(|v| v == d) {
                        return i;
                    }
                    out.dxfs.push(d.clone());
                    out.dxfs.len() - 1
                })
                .collect();
            let max_priority = out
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
                            if r.priority == 0 { u32::MAX } else { r.priority },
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
            out.blocks.extend(incoming);
        }
        out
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
        if cuts.is_empty() || sh.cf.blocks.is_empty() {
            return;
        }
        remove_rules(sh, &cuts);
        sh.cf_dirty = true;
        sh.bump_display_style_revision();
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

fn remove_rules(sh: &mut Sheet, cuts: &[Rect]) {
    for block in &mut sh.cf.blocks {
        let Some(&(ar, ac, _, _)) = block.ranges.first() else {
            continue;
        };
        block.ranges = remaining_ranges(&block.ranges, cuts);
        if let Some(&(r, c, _, _)) = block.ranges.first() {
            crate::cell_edit_ops::translate_cf_rules(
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
            self.status = "此协作会话尚未协商条件格式粘贴，请升级后重试或仅粘贴值".into();
            return false;
        }
        let req = crate::tx_exec::AccessRequirements::for_sheet(self.sheet_idx).with_format_cells();
        self.preflight_access(&req, "粘贴条件格式").is_ok()
    }

    pub(super) fn can_cut_rules(&mut self, source: Option<usize>) -> bool {
        if !self.clipboard.clip_cf.is_empty()
            && let Some(si) = source
        {
            let req = crate::tx_exec::AccessRequirements::for_sheet(self.sheet_idx)
                .with_source_clear(si, Vec::new(), Vec::new(), true);
            if self.preflight_access(&req, "移除剪切来源条件格式").is_err() {
                return false;
            }
        }
        true
    }

    pub(super) fn paste_rules_with_plan(
        &mut self,
        plan: &CellTransferPlan,
        history: &mut sheetcore::undo::MoveReferences,
    ) {
        if !plan.policy.writes_conditional_format() {
            return;
        }
        let si = self.sheet_idx;
        let before = self.wb.sheet(si).cf.clone();
        let cut = self.cut_rules();
        self.clipboard.clip_cf.paste_plan(self.wb.sheet_mut(si), plan);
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
        let sh = self.wb.sheet_mut(clip.sheet);
        let old = sh.cf.clone();
        CopiedRules::remove_from_source(
            sh,
            clip.rect,
            clip.source_rows.as_deref(),
            clip.source_cols.as_deref(),
        );
        Some((clip.sheet, old))
    }
}
