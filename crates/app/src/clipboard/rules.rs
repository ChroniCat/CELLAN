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

/// The clipboard's own rules, set aside by [`SheetApp::bind_clip_rules`].
#[derive(Default)]
pub(super) struct CopiedAs {
    cf: Option<CopiedRules>,
    dv: Option<super::CopiedValidations>,
}

impl CopiedRules {
    pub(super) fn bound(&self, owner: Option<&mut super::cross_book::CrossBookPasteSession>) -> std::borrow::Cow<'_,Self> {
        let Some(owner) = owner else { return std::borrow::Cow::Borrowed(self); };
        let mut out = self.clone();
        for (_,block) in &mut out.blocks {
            for rule in &mut block.rules {
                rule.kind.rewrite_formulas(|f| owner.rewrite_deferred_qualifiers(f));
            }
        }
        std::borrow::Cow::Owned(out)
    }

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

    /// Relocate cut/drag-moved CF rules using cut-reference semantics (`rewrite`)
    /// rather than copy-translation, mirroring [`CopiedValidations::paste_cut_plan`].
    pub(crate) fn paste_cut_plan(
        &self,
        cf: &mut CfSheet,
        sheet_name: &str,
        plan: &CellTransferPlan,
        rewrite: impl Fn(&str) -> String,
    ) -> bool {
        if !plan.policy.writes_conditional_format()
            || plan.dest_height() == 0
            || plan.dest_width() == 0
        {
            return false;
        }
        let cleared = plan.target_rects();
        let mut changed = remove_rules_from_cf(cf, sheet_name, &cleared);

        let mut incoming = Vec::new();
        for ((ar, ac), block) in &self.blocks {
            let mapped = plan.map_source_rects(&block.ranges);
            if mapped.is_empty() {
                continue;
            }
            let mut probe = block.rules.clone();
            crate::cell_edit_ops::translate_cf_rules(&mut probe, 1, 1, sheet_name);
            if probe == block.rules {
                let mut rules = block.rules.clone();
                for rule in &mut rules {
                    rule.kind.rewrite_formulas(&rewrite);
                }
                incoming.push(CfBlock {
                    ranges: mapped,
                    rules,
                    pivot: false,
                });
                continue;
            }
            let mut stat_rules = Vec::new();
            let mut cell_rules = Vec::new();
            for rule in &block.rules {
                if is_statistical_cf_kind(&rule.kind) {
                    stat_rules.push(rule.clone());
                } else {
                    cell_rules.push(rule.clone());
                }
            }
            if !stat_rules.is_empty() {
                if let Some(&(a, b, _, _)) = block.ranges.first() {
                    let src_r = plan.src_rows.at(a);
                    let src_c = plan.src_cols.at(b);
                    crate::cell_edit_ops::translate_cf_rules(
                        &mut stat_rules,
                        i64::from(src_r) - i64::from(*ar),
                        i64::from(src_c) - i64::from(*ac),
                        sheet_name,
                    );
                }
                for rule in &mut stat_rules {
                    rule.kind.rewrite_formulas(&rewrite);
                }
                incoming.push(CfBlock {
                    ranges: mapped,
                    rules: stat_rules,
                    pivot: false,
                });
            }
            if !cell_rules.is_empty() {
                for &(a, b, c, d) in &block.ranges {
                    let mut areas = Vec::<CfFormulaArea>::new();
                    let mut columns = std::collections::HashMap::<(u32, u32), usize>::new();
                    let mut row_runs = Vec::<CfFormulaArea>::new();
                    for i in a..=c {
                        let r = plan.dest_row_at(i);
                        for j in b..=d {
                            let src_r = plan.src_rows.at(i);
                            let src_c = plan.src_cols.at(j);
                            let mut rules = cell_rules.clone();
                            crate::cell_edit_ops::translate_cf_rules(
                                &mut rules,
                                i64::from(src_r) - i64::from(*ar),
                                i64::from(src_c) - i64::from(*ac),
                                sheet_name,
                            );
                            for rule in &mut rules {
                                rule.kind.rewrite_formulas(&rewrite);
                            }
                            let part = CfFormulaArea {
                                rect: (r, plan.dst_col + j, r, plan.dst_col + j),
                                rules,
                            };
                            if let Some(left) = row_runs.last_mut()
                                && left.continues(&part, sheet_name)
                            {
                                left.rect.3 = part.rect.3;
                            } else {
                                row_runs.push(part);
                            }
                        }
                        for run in row_runs.drain(..) {
                            let span = (run.rect.1, run.rect.3);
                            if let Some(above) = columns.get(&span).map(|&idx| &mut areas[idx])
                                && above.rect.2 + 1 == r
                                && above.continues(&run, sheet_name)
                            {
                                above.rect.2 = r;
                            } else {
                                columns.insert(span, areas.len());
                                areas.push(run);
                            }
                        }
                    }
                    for area in areas {
                        incoming.push(CfBlock {
                            ranges: vec![area.rect],
                            rules: area.rules,
                            pivot: false,
                        });
                    }
                }
            }
        }
        if !incoming.is_empty() {
            self.install_blocks_into_cf(cf, incoming);
            changed = true;
        }
        changed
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

    pub(crate) fn remove_from_cf(
        cf: &mut CfSheet,
        sheet_name: &str,
        rect: Rect,
        rows: Option<&[u32]>,
        cols: Option<&[u32]>,
    ) -> bool {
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
        if cuts.is_empty() || cf.blocks.is_empty() {
            return false;
        }
        remove_rules_from_cf(cf, sheet_name, &cuts)
    }

    fn install_blocks_into_cf(&self, cf: &mut CfSheet, mut incoming: Vec<CfBlock>) {
        let dxf_map: Vec<_> = self
            .dxfs
            .iter()
            .map(|d| {
                if let Some(i) = cf.dxfs.iter().position(|v| v == d) {
                    return i;
                }
                cf.dxfs.push(d.clone());
                cf.dxfs.len() - 1
            })
            .collect();
        let max_priority = cf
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
        cf.blocks.extend(incoming);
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

fn is_statistical_cf_kind(kind: &sheetcore::cf::CfKind) -> bool {
    matches!(
        kind,
        sheetcore::cf::CfKind::Dup { .. }
            | sheetcore::cf::CfKind::Top { .. }
            | sheetcore::cf::CfKind::Avg { .. }
            | sheetcore::cf::CfKind::Scale { .. }
            | sheetcore::cf::CfKind::Bar { .. }
            | sheetcore::cf::CfKind::IconSet { .. }
    )
}

struct CfFormulaArea {
    rect: Rect,
    rules: Vec<sheetcore::cf::CfRule>,
}

impl CfFormulaArea {
    fn continues(&self, next: &Self, sheet: &str) -> bool {
        let dr = i64::from(next.rect.0) - i64::from(self.rect.0);
        let dc = i64::from(next.rect.1) - i64::from(self.rect.1);
        let mut shifted = self.rules.clone();
        crate::cell_edit_ops::translate_cf_rules(&mut shifted, dr, dc, sheet);
        shifted == next.rules
    }
}

fn remove_rules_from_cf(cf: &mut CfSheet, sheet_name: &str, cuts: &[Rect]) -> bool {
    let mut changed = false;
    for block in &mut cf.blocks {
        let Some(&(ar, ac, _, _)) = block.ranges.first() else {
            continue;
        };
        let next = remaining_ranges(&block.ranges, cuts);
        if next != block.ranges {
            changed = true;
            block.ranges = next;
            if let Some(&(r, c, _, _)) = block.ranges.first() {
                crate::cell_edit_ops::translate_cf_rules(
                    &mut block.rules,
                    i64::from(r) - i64::from(ar),
                    i64::from(c) - i64::from(ac),
                    sheet_name,
                );
            }
        }
    }
    cf.blocks.retain(|b| !b.ranges.is_empty());
    changed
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
    /// Rule and calculated column texts follow moved cells on protected sheets as well. Before
    /// protocol generation 13 a room's host refused the whole cut for it, so such a room keeps
    /// the old behavior.
    pub(crate) fn follows_moves_on_protected_sheets(&self) -> bool {
        self.net.as_ref().map_or(!self.doc.collab.room_lost, |net| {
            net.host_accepts_moved_rule_texts()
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

    /// Rules copied from another workbook name its sheets through links of this one while they
    /// are pasted. Hand the result to `restore_clip_rules`: the next paste may go elsewhere.
    pub(super) fn bind_clip_rules(
        &mut self,
        cf: bool,
        dv: bool,
        owner: Option<&mut super::cross_book::CrossBookPasteSession>,
    ) -> CopiedAs {
        let Some(owner) = owner else { return CopiedAs::default() };
        let clip = &mut self.clipboard;
        CopiedAs {
            cf: cf.then(|| {
                let bound = clip.clip_cf.bound(Some(&mut *owner)).into_owned();
                std::mem::replace(&mut clip.clip_cf, bound)
            }),
            dv: dv.then(|| {
                let bound = clip.clip_dv.bound(Some(&mut *owner)).into_owned();
                std::mem::replace(&mut clip.clip_dv, bound)
            }),
        }
    }

    pub(super) fn restore_clip_rules(&mut self, copied: CopiedAs) {
        if let Some(cf) = copied.cf {
            self.clipboard.clip_cf = cf;
        }
        if let Some(dv) = copied.dv {
            self.clipboard.clip_dv = dv;
        }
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
        if let Some(clip) = self.clipboard.clip.as_ref().filter(|c| c.cut).cloned() {
            let dest_h = plan.dest_height();
            let dest_r = if dest_h > 0 { plan.dest_row_at(0) } else { 0 };
            let dest_rows = if dest_h > 0 && (0..dest_h).any(|i| plan.dest_row_at(i) != dest_r + i)
            {
                Some((0..dest_h).map(|i| plan.dest_row_at(i)).collect())
            } else {
                None
            };
            let movement =
                super::cut::CutRange::new(&clip, &self.wb, si, (dest_r, plan.dst_col), dest_rows);
            let ext_move = movement.to_external_ref_change();
            let cleared = plan.target_rects();
            // Match `MoveReferences::plan`.
            let follow_protected = self.follows_moves_on_protected_sheets();
            let follows = |wb: &sheetcore::Workbook, sheet: usize| {
                follow_protected || wb.sheet(sheet).protection.as_ref().is_none_or(|p| !p.sheet)
            };
            let dst_id = self.wb.sheet(si).identity;
            let dst_name = self.wb.sheet(si).name.clone();
            if clip.sheet == si {
                let mut next_cf = history
                    .original_cf(dst_id)
                    .cloned()
                    .unwrap_or_else(|| self.wb.sheet(si).cf.clone());
                if !self.clipboard.clip_cf.is_empty() {
                    CopiedRules::remove_from_cf(
                        &mut next_cf,
                        &dst_name,
                        clip.rect,
                        clip.source_rows.as_deref(),
                        clip.source_cols.as_deref(),
                    );
                }
                if !cleared.is_empty() && !next_cf.blocks.is_empty() {
                    remove_rules_from_cf(&mut next_cf, &dst_name, &cleared);
                }
                if follows(&self.wb, si) {
                    sheetcore::undo::MoveReferences::rewrite_cf_sheet(
                        &mut next_cf,
                        &dst_name,
                        &ext_move,
                    );
                }
                self.clipboard.clip_cf.paste_cut_plan(
                    &mut next_cf,
                    &dst_name,
                    plan,
                    |f| movement.moved_formula(f),
                );
                if next_cf != self.wb.sheet(si).cf {
                    self.wb.apply_move_cf_update(si, next_cf);
                }
                history.record_pasted_cf(self.wb.sheet(si), before);
                return;
            }
            if !self.clipboard.clip_cf.is_empty() {
                let src_id = self.wb.sheet(clip.sheet).identity;
                let src_name = self.wb.sheet(clip.sheet).name.clone();
                let old_src = history
                    .original_cf(src_id)
                    .cloned()
                    .unwrap_or_else(|| self.wb.sheet(clip.sheet).cf.clone());
                let mut next_src = old_src.clone();
                CopiedRules::remove_from_cf(
                    &mut next_src,
                    &src_name,
                    clip.rect,
                    clip.source_rows.as_deref(),
                    clip.source_cols.as_deref(),
                );
                if follows(&self.wb, clip.sheet) {
                    sheetcore::undo::MoveReferences::rewrite_cf_sheet(
                        &mut next_src,
                        &src_name,
                        &ext_move,
                    );
                }
                if next_src != self.wb.sheet(clip.sheet).cf {
                    self.wb.apply_move_cf_update(clip.sheet, next_src);
                }
                history.record_pasted_cf(self.wb.sheet(clip.sheet), old_src);
            }
            let mut next_dst = if let Some(orig_dst) = history.original_cf(dst_id) {
                let mut c = orig_dst.clone();
                if !cleared.is_empty() && !c.blocks.is_empty() {
                    remove_rules_from_cf(&mut c, &dst_name, &cleared);
                }
                sheetcore::undo::MoveReferences::rewrite_cf_sheet(&mut c, &dst_name, &ext_move);
                c
            } else {
                self.wb.sheet(si).cf.clone()
            };
            self.clipboard.clip_cf.paste_cut_plan(
                &mut next_dst,
                &dst_name,
                plan,
                |f| movement.moved_formula(f),
            );
            if next_dst != self.wb.sheet(si).cf {
                self.wb.apply_move_cf_update(si, next_dst);
            }
            history.record_pasted_cf(self.wb.sheet(si), before);
            return;
        }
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

#[cfg(test)]
mod ocr_m4_tests {
    use crate::SheetApp;
    use crate::test_env::TestEnv;
    use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
    use sheetcore::dv::{DataValidation, DvKind};
    use sheetcore::model::{Cell, Sheet, Value};
    use sheetcore::table::Table;

    fn make_m4_app(name: &str) -> (TestEnv, eframe::egui::Context, Box<SheetApp>) {
        let env = TestEnv::new(name);
        let ctx = eframe::egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            for r in 0..3u32 {
                sh.set(r, 0, Cell { value: Value::Number((r + 1) as f64 * 10.0), formula: None });
                sh.set(r, 1, Cell { value: Value::Number(15.0), formula: None });
            }
            sh.cf.dxfs.push(Dxf {
                fill: Some([255, 220, 180]),
                ..Default::default()
            });
            // Moved CF block on A1:A3: `=A1>B1` (A1 inside cut, B1 outside cut) + `=SUM($A$1:$A$3)>15`.
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 2, 0)],
                rules: vec![
                    CfRule {
                        priority: 1,
                        stop: false,
                        kind: CfKind::Expr { formula: "=A1>B1".into(), dxf: 0 },
                    },
                    CfRule {
                        priority: 2,
                        stop: false,
                        kind: CfKind::Expr { formula: "=SUM($A$1:$A$3)>15".into(), dxf: 0 },
                    },
                ],
                pivot: false,
            });
            // External CF on F1:F3 referencing the cut block.
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 5, 2, 5)],
                rules: vec![CfRule {
                    priority: 3,
                    stop: false,
                    kind: CfKind::Expr { formula: "=SUM($A$1:$A$3)>10".into(), dxf: 0 },
                }],
                pivot: false,
            });
            // External DV on G1:G3 referencing the cut block.
            sh.dv.push(DataValidation {
                ranges: vec![(0, 6, 2, 6)],
                kind: DvKind::Custom,
                f1: "=SUM($A$1:$A$3)>0".into(),
                ..Default::default()
            });
        }
        let mut s2 = Sheet::new("Sheet2");
        s2.cf.dxfs.push(Dxf { fill: Some([200, 240, 200]), ..Default::default() });
        s2.cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 0, 0)],
            rules: vec![CfRule {
                priority: 1,
                stop: false,
                kind: CfKind::Expr { formula: "=Sheet1!$A$1>0".into(), dxf: 0 },
            }],
            pivot: false,
        });
        s2.dv.push(DataValidation {
            ranges: vec![(0, 1, 0, 1)],
            kind: DvKind::Custom,
            f1: "=Sheet1!$A$1>0".into(),
            ..Default::default()
        });
        let mut calc = std::collections::BTreeMap::new();
        calc.insert("Sum".into(), "SUM(Sheet1!$A$1:$A$3)".into());
        s2.tables.push(Table {
            name: "T2".into(),
            display: "T2".into(),
            range: (3, 0, 5, 0),
            columns: vec!["Sum".into()],
            column_ids: vec![1],
            header_row: true,
            calculated_columns: calc,
            ..Default::default()
        });
        app.wb.sheets.push(s2);
        (env, ctx, app)
    }

    fn assert_moved_state(app: &SheetApp) {
        let sh0 = app.wb.sheet(0);
        let moved_blk = sh0
            .cf
            .blocks
            .iter()
            .find(|b| b.ranges.contains(&(4, 3, 6, 3)))
            .expect("moved CF block must land at D5:D7");
        assert_eq!(
            moved_blk.rules[0].kind,
            CfKind::Expr { formula: "=D5>B1".into(), dxf: 0 },
            "cut/drag CF must relocate A1->D5 while keeping outside ref B1 unchanged (not E5!)"
        );
        assert_eq!(
            moved_blk.rules[1].kind,
            CfKind::Expr { formula: "=SUM($D$5:$D$7)>15".into(), dxf: 0 },
            "cut/drag CF must relocate absolute ref inside moved block"
        );
        let ext_blk = sh0
            .cf
            .blocks
            .iter()
            .find(|b| b.ranges == vec![(0, 5, 2, 5)])
            .expect("external CF block on F1:F3 must remain");
        assert_eq!(
            ext_blk.rules[0].kind,
            CfKind::Expr { formula: "=SUM(Sheet1!$D$5:$D$7)>10".into(), dxf: 0 }
        );
        assert_eq!(sh0.dv[0].f1, "=SUM(Sheet1!$D$5:$D$7)>0");
        assert!(sheetcore::formula::parse("SUM(Sheet1!$D$5:$D$7)>10").is_ok());

        let sh1 = app.wb.sheet(1);
        assert_eq!(
            sh1.cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=Sheet1!$D$5>0".into(), dxf: 0 }
        );
        assert_eq!(sh1.dv[0].f1, "=Sheet1!$D$5>0");
        assert_eq!(sh1.tables[0].calculated_columns["Sum"], "SUM(Sheet1!$D$5:$D$7)");
        assert!(sheetcore::formula::parse(&sh1.tables[0].calculated_columns["Sum"]).is_ok());
    }

    fn assert_original_state(app: &SheetApp) {
        let sh0 = app.wb.sheet(0);
        assert_eq!(sh0.cf.blocks[0].ranges, vec![(0, 0, 2, 0)]);
        assert_eq!(
            sh0.cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=A1>B1".into(), dxf: 0 }
        );
        assert_eq!(
            sh0.cf.blocks[1].rules[0].kind,
            CfKind::Expr { formula: "=SUM($A$1:$A$3)>10".into(), dxf: 0 }
        );
        assert_eq!(sh0.dv[0].f1, "=SUM($A$1:$A$3)>0");
        let sh1 = app.wb.sheet(1);
        assert_eq!(
            sh1.cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=Sheet1!$A$1>0".into(), dxf: 0 }
        );
        assert_eq!(sh1.dv[0].f1, "=Sheet1!$A$1>0");
        assert_eq!(sh1.tables[0].calculated_columns["Sum"], "SUM(Sheet1!$A$1:$A$3)");
    }

    #[test]
    fn ocr_m4_cut_paste_and_drag_move_relocate_cf_formulas_and_update_external_refs() {
        let (_env, ctx, mut app) = make_m4_app("ocr-m4-cut-drag-cf");

        // 1. Cut + Paste A1:A3 -> D5:D7
        app.sel = (0, 0);
        app.sel_end = (2, 0);
        app.clip_copy(true, &ctx);
        app.sel = (4, 3);
        app.sel_end = (4, 3);
        app.clip_paste(false, None);
        assert_moved_state(&app);
        assert!(app.apply_undo(false), "undo cut/paste: {}", app.status);
        assert_original_state(&app);
        assert!(app.apply_undo(true), "redo cut/paste: {}", app.status);
        assert_moved_state(&app);
        assert!(app.apply_undo(false), "undo back to baseline: {}", app.status);
        assert_original_state(&app);

        // 2. Drag-move A1:A3 -> D5:D7
        app.sel = (0, 0);
        app.sel_end = (2, 0);
        crate::fill_ops::move_selection_by(&mut *app, 4, 3);
        assert_moved_state(&app);
        assert!(app.apply_undo(false), "undo drag-move: {}", app.status);
        assert_original_state(&app);
    }

    #[test]
    fn ocr_m4_partial_cut_of_cf_block_rebases_surviving_tail_without_double_rewrite() {
        let _env = TestEnv::new("ocr-m4-partial-cut-cf");
        let ctx = eframe::egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            for r in 0..5u32 {
                sh.set(r, 0, Cell { value: Value::Number((r + 1) as f64), formula: None });
            }
            sh.cf.dxfs.push(Dxf { fill: Some([255, 220, 180]), ..Default::default() });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 4, 0)],
                rules: vec![CfRule {
                    priority: 1,
                    stop: false,
                    kind: CfKind::Expr { formula: "=A1>$A$1".into(), dxf: 0 },
                }],
                pivot: false,
            });
        }

        // Cut only A1:A2 -> D1:D2; surviving A3:A5 must become `=A3>$D$1` (NOT `=D3>$D$1`),
        // and moved D1:D2 must become `=D1>$D$1`.
        app.sel = (0, 0);
        app.sel_end = (1, 0);
        app.clip_copy(true, &ctx);
        app.sel = (0, 3);
        app.sel_end = (0, 3);
        app.clip_paste(false, None);

        let sh = app.wb.sheet(0);
        let tail = sh
            .cf
            .blocks
            .iter()
            .find(|b| b.ranges == vec![(2, 0, 4, 0)])
            .expect("surviving A3:A5 tail must remain");
        assert_eq!(
            tail.rules[0].kind,
            CfKind::Expr { formula: "=A3>Sheet1!$D$1".into(), dxf: 0 }
        );
        assert!(sheetcore::formula::parse("A3>Sheet1!$D$1").is_ok());
        let moved = sh
            .cf
            .blocks
            .iter()
            .find(|b| b.ranges == vec![(0, 3, 1, 3)])
            .expect("moved D1:D2 block must exist");
        assert_eq!(
            moved.rules[0].kind,
            CfKind::Expr { formula: "=D1>$D$1".into(), dxf: 0 }
        );
        assert!(app.apply_undo(false), "undo partial cut: {}", app.status);
        assert_eq!(app.wb.sheet(0).cf.blocks.len(), 1);
        assert_eq!(app.wb.sheet(0).cf.blocks[0].ranges, vec![(0, 0, 4, 0)]);
        assert_eq!(
            app.wb.sheet(0).cf.blocks[0].rules[0].kind,
            CfKind::Expr { formula: "=A1>$A$1".into(), dxf: 0 }
        );
    }

    #[test]
    fn v216_cutting_one_cell_keeps_relative_rules_of_the_other_rows() {
        let _env = TestEnv::new("v216-cut-one-cell-relative-rules");
        let ctx = eframe::egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            for r in 0..5u32 {
                sh.set(r, 0, Cell { value: Value::Number(20.0), formula: None });
            }
            sh.cf.dxfs.push(Dxf { fill: Some([255, 220, 180]), ..Default::default() });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, 1, 4, 1)],
                rules: vec![CfRule {
                    priority: 1,
                    stop: false,
                    kind: CfKind::Expr { formula: "=A1>10".into(), dxf: 0 },
                }],
                pivot: false,
            });
            sh.dv.push(DataValidation {
                ranges: vec![(0, 1, 4, 1)],
                kind: DvKind::Custom,
                f1: "=A1>0".into(),
                ..Default::default()
            });
        }
        let texts = |app: &SheetApp| {
            let sh = app.wb.sheet(0);
            (sh.cf.blocks[0].rules[0].kind.clone(), sh.dv[0].f1.clone())
        };
        let expr = |f: &str| CfKind::Expr { formula: f.into(), dxf: 0 };
        let before = (expr("=A1>10"), "=A1>0".to_string());
        for (last, drag, expected) in [
            (0, false, before.clone()),
            (0, true, before.clone()),
            (4, false, (expr("=Sheet1!F1>10"), "=Sheet1!F1>0".to_string())),
        ] {
            app.sel = (0, 0);
            app.sel_end = (last, 0);
            if drag {
                crate::fill_ops::move_selection_by(&mut *app, 0, 5);
            } else {
                app.clip_copy(true, &ctx);
                app.sel = (0, 5);
                app.sel_end = (0, 5);
                app.clip_paste(false, None);
            }
            assert_eq!(app.wb.sheet(0).value(0, 5), Value::Number(20.0), "{}", app.status);
            assert_eq!(texts(&app), expected, "rows 1..={}", last + 1);
            assert!(app.apply_undo(false), "{}", app.status);
            assert_eq!(texts(&app), before);
        }
    }

    #[test]
    fn v216_room_cut_leaves_rules_of_a_protected_sheet_and_still_commits() {
        use crate::data_reorder::{sort_apps_with_baseline, until};
        let env = TestEnv::new("v216-room-cut-protected-rules");
        let ctx = eframe::egui::Context::default();
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            let mut sheet = Sheet::new("Locked");
            sheet.cf.dxfs.push(Dxf { fill: Some([255, 220, 180]), ..Default::default() });
            sheet.cf.blocks.push(CfBlock {
                ranges: vec![(0, 0, 0, 0)],
                rules: vec![CfRule {
                    priority: 1,
                    stop: false,
                    kind: CfKind::Expr { formula: "=Sheet1!$A$1>0".into(), dxf: 0 },
                }],
                pivot: false,
            });
            sheet.protection = Some(sheetcore::protection::SheetProtection::new_with_password("pw"));
            wb.sheets.push(sheet);
        });
        // A host older than protocol generation 13 would refuse the whole cut for the rule.
        let older = sheetcore::sync::PROTOCOL_GEN_PASTE_ARRAYS_LINKS - 1;
        guest.net.as_ref().unwrap().set_protocol_negotiation_for_test(Some(
            sheetcore::sync::negotiate_with_current(older, older - 1),
        ));
        crate::clear_test_clipboard();
        guest.sel = (0, 0);
        guest.sel_end = (0, 0);
        guest.clip_copy(true, &ctx);
        guest.sel = (0, 5);
        guest.sel_end = (0, 5);
        guest.clip_paste(false, None);
        until(&mut host, &mut guest, |h, g| {
            [h, g].iter().all(|a| a.wb.sheet(0).value(0, 5) == Value::Number(2.0))
        });
        for app in [&host, &guest] {
            assert_eq!(
                app.wb.sheet(1).cf.blocks[0].rules[0].kind,
                CfKind::Expr { formula: "=Sheet1!$A$1>0".into(), dxf: 0 }
            );
        }
    }
}
