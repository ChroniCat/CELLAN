//! Sparse and deferred range paste, including background XMLSS results.

use crate::{sheet_edit_target::SheetEditTarget, SheetApp};
use sheetcore::transfer::{
    CellTransferPlan, CellTransferPolicy, MappedRows, SourceAxis, TransferExecutionStrategy,
    TransferOpKind,
};
use sheetcore::{Cell, Value};
use std::sync::mpsc;

type ParsedPaste = Result<sheetcore::clipboard_xmlss::SparseBlock, String>;

pub(crate) struct BackgroundPaste {
    target: SheetEditTarget,
    gate: crate::bg_gate::CoordGate,
    values_only: bool,
    result: mpsc::Receiver<ParsedPaste>,
}

/// Maps compact clipboard rows to contiguous visible runs. Storage is proportional to
/// the number of hidden intervals, including for a mostly empty million-row clipboard.
#[derive(Clone)]
pub(crate) struct PasteRows {
    inner: MappedRows,
    pub(super) filtered: bool,
}

impl PasteRows {
    pub(crate) fn new(sh: &sheetcore::Sheet, start: u32, height: u32) -> Option<Self> {
        let inner = MappedRows::from_sheet_anchor(sh, start, height)?;
        let filtered = inner.is_filtered();
        Some(Self { inner, filtered })
    }

    pub(crate) fn from_mapped(inner: MappedRows) -> Self {
        let filtered = inner.is_filtered();
        Self { inner, filtered }
    }

    pub(crate) fn as_mapped(&self) -> &MappedRows {
        &self.inner
    }

    pub(crate) fn at(&self, offset: u32) -> u32 {
        self.inner.at(offset)
    }

    pub(crate) fn from_runs(intervals: &[(u32, u32)]) -> Self {
        let inner = MappedRows::from_intervals(intervals);
        let filtered = inner.is_filtered();
        Self { inner, filtered }
    }

    pub(crate) fn from_visible(rows: &[u32]) -> Self {
        let inner = MappedRows::from_explicit_rows(rows);
        Self { inner, filtered: true }
    }

    /// Physical portions of a rectangle that participate in the paste.
    pub(super) fn visible_bands(&self, top: u32, bottom: u32) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.inner.visible_bands(top, bottom)
    }

    pub(crate) fn keys(&self, left: u32, right: u32) -> Vec<(u32, u32)> {
        self.inner.keys(left, right)
    }

    pub(super) fn contains(&self, row: u32) -> bool {
        self.inner.contains(row)
    }

    pub(super) fn rects(&self, left: u32, right: u32) -> impl Iterator<Item = (u32, u32, u32, u32)> + '_ {
        self.inner.rects(left, right)
    }

    fn clear(&self, sh: &mut sheetcore::Sheet, left: u32, right: u32, policy: &CellTransferPolicy) {
        if policy.writes_cells() {
            for run in self.inner.runs() {
                sh.clear_cells_rect(run.phys_start, left, run.phys_end, right);
            }
        }
        if policy.writes_styles() {
            let runs = self.inner.intervals();
            sh.clear_styles_in_row_runs(left, right, &runs);
        }
    }

    pub(super) fn append_content_rects(
        &self,
        req: &mut crate::tx_exec::AccessRequirements,
        left: u32,
        right: u32,
    ) {
        req.content_rects.extend(self.rects(left, right));
    }
}

impl SheetApp {
    pub(crate) fn begin_background_paste(&mut self, values_only: bool) -> mpsc::Sender<ParsedPaste> {
        let (tx, result) = mpsc::channel();
        let gate = crate::bg_gate::CoordGate::sheet(self.doc_uid, &self.wb, self.sheet_idx)
            .unwrap_or_else(|| crate::bg_gate::CoordGate::workbook(self.doc_uid, &self.wb));
        self.clipboard.bg_paste = Some(BackgroundPaste {
            target: SheetEditTarget::current(self, self.sel),
            gate,
            values_only,
            result,
        });
        tx
    }

    pub(crate) fn poll_background_paste(&mut self) {
        let Some(paste) = &self.clipboard.bg_paste else { return };
        let result = match paste.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.clipboard.bg_paste = None;
                self.status = "后台粘贴任务已中断".into();
                return;
            }
        };
        // A room commit and a parser completion can arrive between two UI polls.
        // Consume queued coordinate changes before validating the saved anchor.
        let paste = self.clipboard.bg_paste.take().unwrap();
        if self.net.is_some() { self.poll_net(); }
        let valid = paste.gate.matches_sheet(self.doc_uid, &self.wb) == Some(self.sheet_idx)
            && self.sheet_idx == paste.target.sheet
            && paste.target.valid(self)
            && !self.doc.collab.in_snapshot
            && self.net.as_ref().is_none_or(|net| net.is_live())
            && !self.net.as_ref().is_some_and(crate::net::Net::pending_structure);
        let anchor = paste.target.at;
        let values_only = paste.values_only;
        if !valid {
            self.status = "目标工作表或行列结构已改变，已取消后台粘贴".into();
            return;
        }
        match result {
            Ok(sparse) => {
                let saved = self.sel;
                self.sel = anchor;
                let prior_clock = self.doc.collab.peer.as_ref().map(|p| p.clock);
                if !self.paste_sparse_xmlss_ext(&sparse, values_only) {
                    self.sel = saved;
                } else if let (Some(first), Some(peer)) = (prior_clock, self.doc.collab.peer.as_ref()) {
                    self.track_deferred_paste(first, peer.clock);
                }
            }
            Err(e) => self.status = format!("粘贴解析失败：{e}"),
        }
    }

    /// 内部延迟大选区（含超 50 万格稀疏区域与筛选可见行）稀疏粘贴路径：
    /// 零空格稠密物化、完整记录稀疏 `CellDelta` 并将 `self.last_paste` 置 `None`。
    pub(crate) fn paste_deferred_sparse(&mut self, values_only: bool) {
        if !self.refresh_cut_sheet() { return; }
        use std::collections::{BTreeMap, BTreeSet, HashMap};
        let (r, c) = self.sel;
        let si = self.sheet_idx;
        let (clip_sheet, clip_rect, clip_cut, clip_merges, clip_source_rows, clip_source_cols, range) = {
            let Some(clip) = self.clipboard.clip.as_ref() else { return };
            let Some(range) = clip.deferred.clone() else { return };
            (
                clip.sheet,
                clip.rect,
                clip.cut,
                clip.merges.clone(),
                clip.source_rows.clone(),
                clip.source_cols.clone(),
                range,
            )
        };
        let clip_filtered = clip_source_rows.is_some();
        if clip_cut && self.clipboard.clip.as_ref().is_none_or(|clip| !self.cut_source_matches(clip)) {
            self.status = "剪切源已更改，请重新剪切".into();
            return;
        }
        let (h, w) = range.dimensions();
        if h == 0 || w == 0 {
            return;
        }
        if r.saturating_add(h - 1) > 1_048_575 || c.saturating_add(w - 1) > 16_383 {
            self.status = "粘贴区域超出工作表行列边界".into();
            return;
        }
        let Some(dest_rows) = PasteRows::new(self.wb.sheet(si), r, h) else {
            self.status = "粘贴区域超出工作表行列边界".into();
            return;
        };
        let policy = CellTransferPolicy::for_op(TransferOpKind::for_paste(clip_cut, values_only, false));
        let plan = CellTransferPlan::new(
            policy,
            Some(clip_sheet),
            si,
            SourceAxis::from_bounds_and_explicit(clip_rect.0, clip_rect.2, clip_source_rows.as_deref()),
            SourceAxis::from_bounds_and_explicit(clip_rect.1, clip_rect.3, clip_source_cols.as_deref()),
            h,
            w,
            1,
            1,
            dest_rows.as_mapped().clone(),
            c,
            false,
            false,
            None,
        );
        let target_rect = (r, c, dest_rows.at(h - 1), c + w - 1);
        if self.rect_overlaps_any_pivot(si, target_rect) {
            self.status = "不能粘贴覆盖数据透视表区域".into();
            return;
        }
        let movement = self.clipboard.clip.as_ref().filter(|clip| clip.cut)
            .map(|clip| super::cut::CutRange::new(clip, &self.wb, si, (r,c),
                dest_rows.filtered.then(|| (0..h).map(|i|dest_rows.at(i)).collect())));
        if policy.writes_comments() && self.net.as_ref().is_some_and(|net| !net.supports_thread_changes()) {
            let carries_threads = self.clipboard.clip.as_ref().is_some_and(|clip| !self.resolve_clip_notes_for_paste(clip).1.is_empty());
            if !self.thread_change_allowed(carries_threads) || !dest_rows.rects(c, target_rect.3).all(|rect| self.thread_rects_allowed(si, &[rect]))
                || (clip_cut && !self.thread_rects_allowed(clip_sheet, &[clip_rect])) { return; }
        }
        let carry_cf = policy.writes_conditional_format()
            && self.clipboard.clip_cf.touches_plan(&self.wb.sheet(si).cf, &plan);
        let carry_dv = self.clipboard.clip_metadata_captured
            && policy.writes_data_validation()
            && self.clipboard.clip_dv.touches_plan(self.wb.sheet(si), &plan);
        if !self.can_move_validations(carry_dv, clip_cut.then_some(clip_sheet)) { return; }
        if carry_cf && !self.can_cut_rules(clip_cut.then_some(clip_sheet)) { return; }
        if !self.can_paste_rules(carry_cf) { return; }
        let in_room = self.net.is_some() || self.doc.collab.room_lost;
        let uncapped_cow = !in_room && !policy.clears_source();
        // A room can replay sparse overrides (including explicit style zero)
        // as one conditional paste. Enumerating each inherited cell instead
        // would hit the dense limit and lose the distinction between a blank
        // override and inheritance.
        let room_columns = in_room && !policy.clears_source() && plan.replaces_full_column_styles();
        let streaming_cow = room_columns || plan.select_strategy(
            in_room,
            sheetcore::undo::MAX_DENSE_RECT_KEYS,
            sheetcore::undo::COW_BATCH_THRESHOLD,
            true,
        ) == TransferExecutionStrategy::CowBatch;
        let target_format_needed = (!clip_cut && self.needs_copied_runs_permission(&plan))
            || (policy.writes_styles()
                && self.needs_format_cells_permission(si, |dest, styles| {
                    super::format_access::deferred_styles_change(
                        dest, styles, range.book(), clip_rect, &plan, streaming_cow,
                    )
                }));
        // Stream into a local CoW batch or a draft for the room transaction:
        // stream directly from `range.book().sheet(0)` without building a multi-million-entry
        // `BTreeSet` + intermediate `Vec` in `sparse_entries_with_limit(None)`.
        if streaming_cow {
            let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
            dest_rows.append_content_rects(&mut req, c, target_rect.3);
            if target_format_needed {
                req = req.with_format_cells();
            }
            if !self.preflight_paste_access(&req, "粘贴") {
                return;
            }
            let (sr1, sc1, sr2, sc2) = clip_rect;
            let dr = r as i64 - sr1 as i64;
            let dc = c as i64 - sc1 as i64;
            let pasted_merges: Vec<(u32, u32, u32, u32)> = if !policy.writes_merges() || clip_merges.is_empty() {
                Vec::new()
            } else {
                clip_merges
                    .iter()
                    .map(|&(a, b, c2, d)| {
                        (
                            (a as i64 + dr).max(0) as u32,
                            (b as i64 + dc).max(0) as u32,
                            (c2 as i64 + dr).max(0) as u32,
                            (d as i64 + dc).max(0) as u32,
                        )
                    })
                    .collect()
            };
            let merge_edit = if !policy.writes_merges() {
                None
            } else {
                let Some(edit) = self.paste_merge_edit(target_rect, &pasted_merges, None, Some(&dest_rows)) else {
                    return;
                };
                edit
            };
            if room_columns && !super::format_access::room_column_defaults_match(
                self.wb.sheet(si), &self.wb.styles, range.book(), &plan,
            ) {
                self.status = "源与目标的整列默认格式或整表行格式不同，协作中无法一并撤销，请改选具体范围或仅粘贴数值".into();
                return;
            }
            let room_original = self.room_paste_original(room_columns);
            let before_sheet = self.wb.sheet(si).clone();
            if let Some(edit) = &merge_edit {
                if edit.apply(&mut self.wb.sheets, true).is_none() {
                    self.status = "粘贴区域中的合并单元格相互冲突".into();
                    return;
                }
            }
            // Clear and write through the same streaming transaction. Full-column
            // replacements supply their own defaults and sparse overrides below.
            let full_column_styles = plan.replaces_full_column_styles();
            let target_sheet_name = self.wb.sheet(si).name.clone();
            let src_sh = range.book().sheet(0);
            let vis_map: Option<HashMap<u32, u32>> = range.visible_rows().map(|rows| {
                rows.iter()
                    .enumerate()
                    .map(|(idx, &row)| (row, idx as u32))
                    .collect()
            });
            let map_row = |src_r: u32| -> Option<u32> {
                if src_r < sr1 || src_r > sr2 {
                    return None;
                }
                match &vis_map {
                    Some(m) => m.get(&src_r).copied(),
                    None => Some(src_r - sr1),
                }
            };
            let mut fill_cache = sheetcore::refs::FillFormulas::default();
            let unfiltered_contiguous = !dest_rows.filtered && vis_map.is_none();
            let src_has_formulas = !policy.evaluates_formulas_to_values() && src_sh.has_formulas();
            {
                let dst_sh = self.wb.sheet_mut(si);
                if full_column_styles {
                    if policy.writes_cells() {
                        dst_sh.clear_cells_rect(r, c, target_rect.2, target_rect.3);
                    }
                } else {
                    dest_rows.clear(dst_sh, c, target_rect.3, &policy);
                }
                for (k, view) in src_sh.iter_rect_views(clip_rect) {
                    if view.is_blank() {
                        continue;
                    }
                    let rr = if unfiltered_contiguous {
                        r + (k.row - sr1)
                    } else {
                        let Some(rel_r) = map_row(k.row) else {
                            continue;
                        };
                        dest_rows.at(rel_r)
                    };
                    let cc = c + (k.col - sc1);
                    if policy.evaluates_formulas_to_values() {
                        let val = view.value().into_owned().without_character_formatting();
                        if !matches!(val, Value::Empty) {
                            dst_sh.set(rr, cc, Cell { value: val, formula: None });
                        }
                    } else if !src_has_formulas {
                        let cell = view.to_cell();
                        if !cell.is_blank() {
                            dst_sh.set(rr, cc, cell);
                        }
                    } else {
                        let mut cell = view.to_cell();
                        let row_shift = rr as i64 - k.row as i64;
                        let has_formula = if let Some(f) = cell.formula.as_deref() {
                            let nf: std::sync::Arc<str> = if !f.contains('!') {
                                fill_cache.translate(f, row_shift, dc).into()
                            } else {
                                sheetcore::refs::translate(f, row_shift, dc, &target_sheet_name).into()
                            };
                            cell.formula = Some(nf);
                            true
                        } else {
                            false
                        };
                        if !cell.is_blank() {
                            if has_formula {
                                let declared = policy.carries_dynamic_declaration()
                                    && src_sh.is_declared_dynamic_formula(k.row, k.col);
                                dst_sh.set_with_dynamic_declaration(rr, cc, cell, declared);
                            } else {
                                dst_sh.set(rr, cc, cell);
                            }
                        }
                    }
                }
            }
            if full_column_styles {
                self.wb.copy_full_column_styles_from(si, c, src_sh, &range.book().styles, sc1, sc2);
            } else if policy.writes_styles() {
                let src_styles = &range.book().styles;
                let mut style_map: Vec<u16> = vec![u16::MAX; src_styles.len()];
                let mut map_sid = |wb_styles: &mut sheetcore::style::StyleTable, src_sid: u16| -> u16 {
                    let idx = src_sid as usize;
                    if idx < style_map.len() {
                        let cached = style_map[idx];
                        if cached != u16::MAX {
                            return cached;
                        }
                        let mapped = wb_styles.intern_with_quote(
                            src_styles.get(src_sid).clone(),
                            src_styles.quote_of(src_sid),
                        );
                        style_map[idx] = mapped;
                        mapped
                    } else {
                        wb_styles.intern_with_quote(
                            src_styles.get(src_sid).clone(),
                            src_styles.quote_of(src_sid),
                        )
                    }
                };
                // Apply styles in precedence order: col_styles -> row_styles -> explicit cell styles.
                for src_c in sc1..=sc2 {
                    let csid = src_sh.col_styles.get(&src_c).copied().unwrap_or(0);
                    if csid == 0 {
                        continue;
                    }
                    let mapped = map_sid(&mut self.wb.styles, csid);
                    let cc = c + (src_c - sc1);
                    let dst_sh = self.wb.sheet_mut(si);
                    if mapped != 0 {
                        for run in dest_rows.as_mapped().runs() {
                            dst_sh.set_style_rect(run.phys_start, cc, run.phys_end, cc, mapped);
                        }
                    } else {
                        for rel_r in 0..h {
                            dst_sh.set_style(dest_rows.at(rel_r), cc, mapped);
                        }
                    }
                }
                for (&src_r, &rsid) in &src_sh.row_styles {
                    if rsid == 0 {
                        continue;
                    }
                    let Some(rel_r) = map_row(src_r) else {
                        continue;
                    };
                    let mapped = map_sid(&mut self.wb.styles, rsid);
                    let rr = dest_rows.at(rel_r);
                    let dst_sh = self.wb.sheet_mut(si);
                    if c == 0 && w == sheetcore::sync::MAX_COLS {
                        dst_sh.row_styles.insert(rr, mapped);
                    } else if mapped != 0 {
                        dst_sh.set_style_rect(rr, c, rr, c + w - 1, mapped);
                    } else {
                        for rel_c in 0..w {
                            dst_sh.set_style(rr, c + rel_c, mapped);
                        }
                    }
                }
                // Coalesce contiguous horizontal + vertical runs of identical explicit styles into
                // `set_style_rect` calls (collapses 200k per-cell style writes to ~10 rect writes).
                let mut active_rects: Vec<(u32, u32, u32, u32, u16)> = Vec::new();
                let mut cur_row: Option<u32> = None;
                let mut cur_row_runs: Vec<(u32, u32, u16)> = Vec::new();
                let flush_row_runs = |dst_sh: &mut sheetcore::Sheet,
                                      rr: u32,
                                      row_runs: &mut Vec<(u32, u32, u16)>,
                                      active: &mut Vec<(u32, u32, u32, u32, u16)>| {
                    let mut next_active: Vec<(u32, u32, u32, u32, u16)> =
                        Vec::with_capacity(active.len().max(row_runs.len()));
                    let mut matched = vec![false; row_runs.len()];
                    for &(r1, r2, c1, c2, sid) in active.iter() {
                        if r2.checked_add(1) == Some(rr)
                            && let Some(pos) = row_runs
                                .iter()
                                .enumerate()
                                .position(|(i, &(rc1, rc2, rsid))| {
                                    !matched[i] && rc1 == c1 && rc2 == c2 && rsid == sid
                                })
                        {
                            matched[pos] = true;
                            next_active.push((r1, rr, c1, c2, sid));
                        } else {
                            dst_sh.set_style_rect(r1, c1, r2, c2, sid);
                        }
                    }
                    for (i, &(c1, c2, sid)) in row_runs.iter().enumerate() {
                        if !matched[i] {
                            next_active.push((rr, rr, c1, c2, sid));
                        }
                    }
                    *active = next_active;
                    row_runs.clear();
                };
                for (k, csid) in src_sh.styles.iter_rect(clip_rect) {
                    if csid == 0 {
                        continue;
                    }
                    let rr = if unfiltered_contiguous {
                        r + (k.row - sr1)
                    } else {
                        let Some(rel_r) = map_row(k.row) else {
                            continue;
                        };
                        dest_rows.at(rel_r)
                    };
                    let cc = c + (k.col - sc1);
                    let mapped = map_sid(&mut self.wb.styles, csid);
                    if mapped == 0 {
                        self.wb.sheet_mut(si).set_style(rr, cc, 0);
                        continue;
                    }
                    if cur_row != Some(rr) {
                        if let Some(prev_r) = cur_row {
                            flush_row_runs(
                                self.wb.sheet_mut(si),
                                prev_r,
                                &mut cur_row_runs,
                                &mut active_rects,
                            );
                        }
                        cur_row = Some(rr);
                    }
                    if let Some(last) = cur_row_runs.last_mut()
                        && last.2 == mapped
                        && last.1.checked_add(1) == Some(cc)
                    {
                        last.1 = cc;
                    } else {
                        cur_row_runs.push((cc, cc, mapped));
                    }
                }
                {
                    let dst_sh = self.wb.sheet_mut(si);
                    if let Some(prev_r) = cur_row {
                        flush_row_runs(dst_sh, prev_r, &mut cur_row_runs, &mut active_rects);
                    }
                    for (r1, r2, c1, c2, sid) in active_rects {
                        dst_sh.set_style_rect(r1, c1, r2, c2, sid);
                    }
                }
            }
            if self.clipboard.clip_metadata_captured {
                plan.apply_copied_runs(&mut self.wb, &self.clipboard.clip_runs);
            }
            if policy.writes_comments() {
                let (notes, threads) = self.resolve_clip_notes_for_paste(self.clipboard.clip.as_ref().unwrap());
                self.apply_pasted_notes(
                    si,
                    (r, c),
                    Some(super::notes::NoteRows::Sparse(&dest_rows)),
                    h,
                    w,
                    h,
                    w,
                    &notes,
                    &threads,
                    None,
                );
            }
            if carry_cf {
                self.clipboard.clip_cf.paste_plan(self.wb.sheet_mut(si), &plan);
            }
            if carry_dv {
                self.clipboard.clip_dv.paste_plan(self.wb.sheet_mut(si), &plan);
            }
            if let Some(original) = room_original {
                self.submit_room_paste(original, false, false);
                return;
            }
            let label = if policy.evaluates_formulas_to_values() { "粘贴数值" } else { "粘贴" };
            self.commit_cow_batch_tx(
                label,
                si,
                &before_sheet,
                (si, r, c),
                sheetcore::tx::RecalcScope::Full,
                carry_cf || carry_dv || merge_edit.is_some(),
            );
            self.editor.last_paste = None;
            self.status = format!("已粘贴 {h} 行 × {w} 列");
            std::thread::spawn(move || drop(before_sheet));
            return;
        }
        let sparse_entries = match range.sparse_entries_with_limit(
            (!uncapped_cow).then_some(sheetcore::undo::MAX_DENSE_RECT_KEYS),
        ) {
            Ok(v) => v,
            Err(msg) => {
                self.status = msg.into();
                return;
            }
        };

        // Fast CoW batch path for non-collab deferred sparse pastes (no 500k cap, no 500k BTreeSet/CellDelta).
        if uncapped_cow
            && (sparse_entries.len() > sheetcore::undo::COW_BATCH_THRESHOLD
                || u64::from(h) * u64::from(w) > sheetcore::undo::COW_BATCH_THRESHOLD as u64)
        {
            let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
            dest_rows.append_content_rects(&mut req, c, target_rect.3);
            if target_format_needed {
                req = req.with_format_cells();
            }
            if !self.preflight_paste_access(&req, "粘贴") {
                return;
            }
            let (sr1, sc1, _, _) = clip_rect;
            let dr = r as i64 - sr1 as i64;
            let dc = c as i64 - sc1 as i64;
            let pasted_merges: Vec<(u32, u32, u32, u32)> = if !policy.writes_merges() || clip_merges.is_empty() {
                Vec::new()
            } else {
                clip_merges
                    .iter()
                    .map(|&(a, b, c2, d)| {
                        (
                            (a as i64 + dr).max(0) as u32,
                            (b as i64 + dc).max(0) as u32,
                            (c2 as i64 + dr).max(0) as u32,
                            (d as i64 + dc).max(0) as u32,
                        )
                    })
                    .collect()
            };
            let merge_edit = if !policy.writes_merges() {
                None
            } else {
                let Some(edit) = self.paste_merge_edit(target_rect, &pasted_merges, None, Some(&dest_rows)) else {
                    return;
                };
                edit
            };
            let before_sheet = self.wb.sheet(si).clone();
            if let Some(edit) = &merge_edit {
                if edit.apply(&mut self.wb.sheets, true).is_none() {
                    self.status = "粘贴区域中的合并单元格相互冲突".into();
                    return;
                }
            }
            dest_rows.clear(self.wb.sheet_mut(si), c, target_rect.3, &policy);
            let target_sheet_name = self.wb.sheet(si).name.clone();
            let mut style_map: HashMap<u16, u16> = HashMap::new();
            let mut fill_cache = sheetcore::refs::FillFormulas::default();
            for (rel_r, rel_c, src_r, cell_opt, src_sid) in sparse_entries {
                let rr = dest_rows.at(rel_r);
                let cc = c + rel_c;
                if let Some(mut cell) = cell_opt {
                    if !policy.evaluates_formulas_to_values() {
                        let row_shift = rr as i64 - src_r as i64;
                        if let Some(f) = cell.formula.as_deref() {
                            let nf: std::sync::Arc<str> = if !f.contains('!') {
                                fill_cache.translate(f, row_shift, dc).into()
                            } else {
                                sheetcore::refs::translate(f, row_shift, dc, &target_sheet_name).into()
                            };
                            cell.formula = Some(nf);
                        }
                    } else {
                        cell.value = cell.value.without_character_formatting();
                        cell.formula = None;
                    }
                    if !cell.is_blank() {
                        let declared = policy.carries_dynamic_declaration()
                            && range.book().sheet(0).is_declared_dynamic_formula(src_r, sc1 + rel_c);
                        self.wb.sheet_mut(si).set_with_dynamic_declaration(rr, cc, cell, declared);
                    }
                }
                if policy.writes_styles() && src_sid != 0 {
                    let mapped_sid = *style_map.entry(src_sid).or_insert_with(|| {
                        let src_styles = &range.book().styles;
                        self.wb
                            .styles
                            .intern_with_quote(src_styles.get(src_sid).clone(), src_styles.quote_of(src_sid))
                    });
                    self.wb.sheet_mut(si).set_style(rr, cc, mapped_sid);
                }
            }
            if self.clipboard.clip_metadata_captured {
                plan.apply_copied_runs(&mut self.wb, &self.clipboard.clip_runs);
            }
            if policy.writes_comments() {
                let (notes, threads) = self.resolve_clip_notes_for_paste(self.clipboard.clip.as_ref().unwrap());
                self.apply_pasted_notes(si, (r,c), Some(super::notes::NoteRows::Sparse(&dest_rows)),
                    h, w, h, w, &notes, &threads, None);
            }
            if carry_cf {
                self.clipboard.clip_cf.paste_plan(self.wb.sheet_mut(si), &plan);
            }
            if carry_dv {
                self.clipboard.clip_dv.paste_plan(self.wb.sheet_mut(si), &plan);
            }
            let label = if policy.evaluates_formulas_to_values() { "粘贴数值" } else { "粘贴" };
            self.commit_cow_batch_tx(
                label,
                si,
                &before_sheet,
                (si, r, c),
                sheetcore::tx::RecalcScope::Full,
                carry_cf || carry_dv || merge_edit.is_some(),
            );
            self.editor.last_paste = None;
            self.status = format!("已粘贴 {h} 行 × {w} 列");
            std::thread::spawn(move || drop(before_sheet));
            return;
        }
        let cut_keys = if clip_cut {
            match range.sparse_cut_source_keys() {
                Ok(keys) => Some((clip_sheet, keys)),
                Err(msg) => {
                    self.status = msg.into();
                    return;
                }
            }
        } else {
            None
        };

        let max_keys = sheetcore::undo::MAX_DENSE_RECT_KEYS;
        let mut target_coord_set: BTreeSet<(u32, u32)> = BTreeSet::new();
        for &(rel_r, rel_c, _, _, _) in &sparse_entries {
            target_coord_set.insert((dest_rows.at(rel_r), c + rel_c));
        }
        {
            let target_sh = self.wb.sheet(si);
            for (k, _) in target_sh.iter_rect(target_rect) {
                if !dest_rows.contains(k.row) { continue; }
                target_coord_set.insert((k.row, k.col));
                if target_coord_set.len() > max_keys {
                    self.status = "粘贴内容过大（单次实际变更最多支持 50 万个单元格）".into();
                    return;
                }
            }
            if policy.writes_styles() {
                for (k, _) in target_sh.styles.iter_rect(target_rect) {
                    if !dest_rows.contains(k.row) { continue; }
                    target_coord_set.insert((k.row, k.col));
                    if target_coord_set.len() > max_keys {
                        self.status = "粘贴内容过大（单次实际变更最多支持 50 万个单元格）".into();
                        return;
                    }
                }
            }
            for &k in &target_sh.spilled {
                if k.row >= target_rect.0
                    && k.row <= target_rect.2
                    && k.col >= target_rect.1
                    && k.col <= target_rect.3
                {
                    if !dest_rows.contains(k.row) { continue; }
                    target_coord_set.insert((k.row, k.col));
                }
            }
        }
        let target_keys: Vec<(u32, u32)> = target_coord_set.iter().copied().collect();
        let rewrites = movement.as_ref().map_or_else(Vec::new, |m|
            m.external_formulas(&self.wb, si, (target_rect.2,target_rect.3)));
        let mut move_refs = movement.as_ref().map_or_else(Default::default, |m| m.workbook_references(&self.wb));
        let cut_links = movement.as_ref().map_or_else(Vec::new, |m| m.link_changes_for_policy(&self.wb, si, &policy));
        let cut_rich = movement.as_ref().map_or_else(Vec::new, |m| m.rich_changes_for_policy(&self.wb, si, &policy));

        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
        req.content_cells = target_keys.clone();
        dest_rows.append_content_rects(&mut req, c, target_rect.3);
        let cut_rich_dst = cut_rich
            .iter()
            .any(|e| e.sheet == si && e.before_runs != e.after_runs);
        if target_format_needed
            || (cut_rich_dst && self.needs_format_cells_permission(si, |_, _| true))
        {
            req = req.with_format_cells();
        }
        if let Some((src_si, ref src_keys)) = cut_keys {
            let cut_rich_src = cut_rich
                .iter()
                .any(|e| e.sheet == src_si && e.before_runs != e.after_runs);
            let src_fmt_needed = self.needs_cut_source_formats_permission(src_si, src_keys, &plan)
                || (cut_rich_src && self.needs_format_cells_permission(src_si, |_, _| true));
            let src_rects = if !clip_filtered { vec![clip_rect] } else { Vec::new() };
            req = req.with_source_clear(src_si, src_keys.clone(), src_rects, src_fmt_needed);
        }
        let preflight_label = if cut_keys.is_some() { "剪切粘贴" } else { "粘贴" };
        if !self.preflight_paste_access(&req, preflight_label) {
            return;
        }
        let mut ref_keys: BTreeMap<usize, Vec<(u32, u32)>> = BTreeMap::new();
        for &(sheet, row, col, _) in &rewrites {
            ref_keys.entry(sheet).or_default().push((row, col));
        }
        for (&sheet, keys) in &ref_keys {
            let mut ref_req = crate::tx_exec::AccessRequirements::for_sheet(sheet);
            ref_req.content_cells = keys.clone();
            if self.preflight_access(&ref_req, "剪切").is_err() {
                return;
            }
        }

        let (sr1, sc1, _, _) = clip_rect;
        let dr = r as i64 - sr1 as i64;
        let dc = c as i64 - sc1 as i64;
        let pasted_merges: Vec<(u32, u32, u32, u32)> = if !policy.writes_merges() || clip_merges.is_empty() {
            Vec::new()
        } else {
            clip_merges
                .iter()
                .map(|&(a, b, c2, d)| {
                    (
                        (a as i64 + dr).max(0) as u32,
                        (b as i64 + dc).max(0) as u32,
                        (c2 as i64 + dr).max(0) as u32,
                        (d as i64 + dc).max(0) as u32,
                    )
                })
                .collect()
        };
        let merge_edit = if !policy.writes_merges() {
            None
        } else {
            let cut_meta = cut_keys
                .as_ref()
                .map(|_| (clip_sheet, clip_rect, clip_source_rows.as_deref()));
            let Some(edit) = self.paste_merge_edit(target_rect, &pasted_merges, cut_meta, Some(&dest_rows)) else {
                return;
            };
            edit
        };
        let copy_runs = !clip_cut && self.clipboard.clip_metadata_captured;
        let carries_runs = copy_runs && ((!policy.strips_rich_text() && !self.clipboard.clip_runs.is_empty())
            || target_keys.iter().any(|key| self.wb.sheet(si).rich.contains_key(key)));
        let room_original = self.room_paste_original(clip_cut || carry_cf || carry_dv || carries_runs);
        let merge_changes = if let Some(edit) = &merge_edit {
            let Some(changes) = edit.apply(&mut self.wb.sheets, true) else {
                self.status = "粘贴区域中的合并单元格相互冲突".into();
                return;
            };
            changes
        } else {
            Vec::new()
        };

        let mut transactions: BTreeMap<usize, Vec<(u32, u32)>> = BTreeMap::new();
        transactions.insert(si, target_keys);
        if let Some((src_si, ref src_keys)) = cut_keys {
            let entry = transactions.entry(src_si).or_default();
            entry.extend_from_slice(src_keys);
            entry.sort_unstable();
            entry.dedup();
        }
        for (sheet, keys) in ref_keys {
            transactions.entry(sheet).or_default().extend(keys);
        }
        let before: Vec<_> = transactions
            .iter()
            .map(|(&sheet, keys)| (sheet, sheetcore::undo::capture(self.wb.sheet(sheet), sheet, keys)))
            .collect();
        let mut before_runs = super::PasteRunHistory::capture(&self.wb, before.iter().flat_map(|(_, cells)| cells));

        if let Some((src_si, ref src_keys)) = cut_keys {
            for &(rr, cc) in src_keys {
                self.wb.sheet_mut(src_si).set(rr, cc, Cell::default());
                self.wb.sheet_mut(src_si).set_style(rr, cc, 0);
            }
        }
        // 先清空目标矩形中原本存在而本次可能被空单元格覆盖的稀疏旧值与显式样式
        for &(rr, cc) in &target_coord_set {
            self.wb.sheet_mut(si).set(rr, cc, Cell::default());
            if policy.writes_styles() {
                let inherited = self
                    .wb
                    .sheet(si)
                    .row_styles
                    .get(&rr)
                    .or_else(|| self.wb.sheet(si).col_styles.get(&cc))
                    .copied()
                    .unwrap_or(0);
                self.wb.sheet_mut(si).set_style(rr, cc, inherited);
            }
        }

        let target_sheet_name = self.wb.sheet(si).name.clone();
        let mut style_map: HashMap<u16, u16> = HashMap::new();
        for (rel_r, rel_c, src_r, cell_opt, src_sid) in sparse_entries {
            let rr = dest_rows.at(rel_r);
            let cc = c + rel_c;
            if let Some(mut cell) = cell_opt {
                if !policy.evaluates_formulas_to_values() {
                    let row_shift = rr as i64 - src_r as i64;
                    if let Some(f) = &cell.formula {
                        let nf = match &movement {
                            Some(m) => m.moved_formula(f),
                            None => sheetcore::refs::translate(f, row_shift, dc, &target_sheet_name),
                        };
                        cell.formula = Some(nf.into());
                    }
                } else {
                    cell.value = cell.value.without_character_formatting();
                    cell.formula = None;
                }
                if !cell.is_blank() {
                    let declared = policy.carries_dynamic_declaration()
                        && range.book().sheet(0).is_declared_dynamic_formula(src_r, clip_rect.1 + rel_c);
                    self.wb.sheet_mut(si).set_with_dynamic_declaration(rr, cc, cell, declared);
                }
            }
            if policy.writes_styles() && src_sid != 0 {
                let mapped_sid = *style_map.entry(src_sid).or_insert_with(|| {
                    let src_styles = &range.book().styles;
                    self.wb
                        .styles
                        .intern_with_quote(src_styles.get(src_sid).clone(), src_styles.quote_of(src_sid))
                });
                self.wb.sheet_mut(si).set_style(rr, cc, mapped_sid);
            }
        }

        for (sheet, row, col, formula) in rewrites {
            if let Some(mut cell) = self.wb.sheet(sheet).get(row,col).map(|v| v.into_owned()) {
                let declared = self.wb.sheet(sheet).is_declared_dynamic_formula(row,col);
                cell.formula = Some(formula.into());
                self.wb.sheet_mut(sheet).set_with_dynamic_declaration(row, col, cell, declared);
            }
        }
        let names_changed = move_refs.replay(&mut self.wb, true);
        if copy_runs {
            plan.apply_copied_runs(&mut self.wb, &self.clipboard.clip_runs);
        }
        before_runs.complete_deltas(&self.wb,before.iter().flat_map(|(_,cells)|cells));
        before_runs.attach(&mut self.wb,&mut move_refs,cut_rich);
        if carry_cf {
            self.paste_rules_with_plan(&plan, &mut move_refs);
        }
        if carry_dv {
            self.paste_validations_with_plan(&plan, movement.as_ref(), &mut move_refs);
        }
        let mut deferred_note_edit = if policy.writes_comments() {
            let (cn, ct, cut_rows) = if let Some(clip) = self.clipboard.clip.as_ref() {
                let (cn, ct) = self.resolve_clip_notes_for_paste(clip);
                (cn, ct, clip.source_rows.clone())
            } else {
                (Vec::new(), Vec::new(), None)
            };
            self.apply_pasted_notes(
                si,
                (r, c),
                Some(super::notes::NoteRows::Sparse(&dest_rows)),
                h,
                w,
                h,
                w,
                &cn,
                &ct,
                clip_cut.then_some((clip_sheet, clip_rect, cut_rows.as_deref())),
            )
        } else {
            sheetcore::undo::NoteUndoEdit::default()
        };
        sheetcore::undo::NoteUndoEdit::install_links(&mut self.wb, &cut_links);
        deferred_note_edit.links = cut_links;
        if let Some(original) = room_original {
            self.submit_room_paste_to_cells(original, clip_cut, false, None, target_coord_set);
            return;
        }
        let label = if cut_keys.is_some() {
            "剪切粘贴"
        } else if values_only {
            "粘贴数值"
        } else {
            "粘贴"
        };
        let mut deltas = Vec::new();
        let mut touched = Vec::new();
        for (sheet, captured) in before {
            let changes = sheetcore::undo::finish(captured, self.wb.sheet(sheet));
            if !changes.is_empty() {
                for d in &changes {
                    touched.push((d.sheet, d.row, d.col));
                }
                deltas.extend(changes);
            }
        }
        if self.net.is_some() || self.doc.collab.room_lost {
            let styles: Vec<_> = deltas
                .iter()
                .filter(|d| d.before_style != d.after_style)
                .map(|d| (d.sheet, d.row, d.col))
                .collect();
            self.broadcast_cell_styles(&styles);
            for (sheet, rect, on) in merge_changes {
                self.queue_or_broadcast_merge(sheet, rect, on);
            }
        }
        if !deferred_note_edit.is_empty() {
            self.broadcast_note_undo_edit(&deferred_note_edit);
        }
        let has_merge = merge_edit.is_some();
        let recalc = if names_changed {
            sheetcore::tx::RecalcScope::Full
        } else if !touched.is_empty() {
            sheetcore::tx::RecalcScope::Cells(touched.clone())
        } else {
            sheetcore::tx::RecalcScope::None
        };
        let committed = self.commit_move_references_tx(
            sheetcore::undo::Action {
                label: label.into(),
                deltas,
                focus: (si, r, c),
                merges: merge_edit,
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            (!deferred_note_edit.is_empty()).then_some(deferred_note_edit),
            move_refs,
            true,
            recalc,
            carry_cf || carry_dv || has_merge,
        );
        if cut_keys.is_some() {
            self.clear_internal_clip();
        }
        if committed.is_some() && !touched.is_empty() {
            self.broadcast_cells(&touched);
        }
        self.editor.last_paste = None;
        self.status = format!("已粘贴 {h} 行 × {w} 列");
    }

    /// 外部超 50 万格稀疏 XML Spreadsheet 与外部 Excel 整列（`ExpandedRowCount="1048576"`）富格式粘贴路径。
    #[cfg(test)]
    pub(crate) fn paste_sparse_xmlss(
        &mut self,
        block: &sheetcore::clipboard_xmlss::SparseBlock,
    ) -> bool {
        self.paste_sparse_xmlss_ext(block, false)
    }

    pub(crate) fn paste_sparse_xmlss_ext(
        &mut self,
        block: &sheetcore::clipboard_xmlss::SparseBlock,
        values_only: bool,
    ) -> bool {
        use sheetcore::clipboard_xmlss::Kind;
        use std::collections::{BTreeSet, HashMap};
        if block.rows == 0 || block.cols == 0 {
            return false;
        }
        let (r0, c0) = self.sel;
        if block.full_columns && r0 != 0 {
            self.status = "整列粘贴须从首行开始，且目标列不能超出工作表边界".into();
            return true;
        }
        if u64::from(r0) + u64::from(block.rows) > 1_048_576
            || u64::from(c0) + u64::from(block.cols) > 16_384
        {
            self.status = "粘贴区域超过工作表边界".into();
            return true;
        }
        let si = self.sheet_idx;
        let Some(dest_rows) = PasteRows::new(self.wb.sheet(si), r0, block.rows) else {
            self.status = "粘贴区域超过工作表边界".into();
            return true;
        };
        let policy = CellTransferPolicy::for_op(TransferOpKind::for_paste(false, values_only, false));
        let plan = CellTransferPlan::new(
            policy,
            None,
            si,
            SourceAxis::Contiguous { start: 0, len: block.rows },
            SourceAxis::Contiguous { start: 0, len: block.cols },
            block.rows,
            block.cols,
            1,
            1,
            dest_rows.as_mapped().clone(),
            c0,
            false,
            false,
            None,
        );
        let target_rect = (r0, c0, dest_rows.at(block.rows-1), c0 + block.cols - 1);
        if self.rect_overlaps_any_pivot(si, target_rect) {
            self.status = "不能粘贴覆盖数据透视表区域".into();
            return true;
        }
        let max_keys = sheetcore::undo::MAX_DENSE_RECT_KEYS;
        let in_room = self.net.is_some() || self.doc.collab.room_lost;
        let use_cow = !in_room
            && (block.cells.len() > sheetcore::undo::COW_BATCH_THRESHOLD
                || plan.select_strategy(
                    in_room,
                    max_keys,
                    sheetcore::undo::COW_BATCH_THRESHOLD,
                    true,
                ) == TransferExecutionStrategy::CowBatch);
        let label = if policy.evaluates_formulas_to_values() { "粘贴数值" } else { "从 Excel 粘贴" };

        let mut coord_set: BTreeSet<(u32, u32)> = BTreeSet::new();
        let sparse_keys: Vec<(u32, u32)> = if use_cow {
            Vec::new()
        } else {
            for sc in &block.cells {
                coord_set.insert((dest_rows.at(sc.row), c0 + sc.col));
            }
            {
                let target_sh = self.wb.sheet(si);
                for (k, _) in target_sh.iter_rect(target_rect) {
                    if !dest_rows.contains(k.row) { continue; }
                    coord_set.insert((k.row, k.col));
                    if coord_set.len() > max_keys {
                        self.status = "粘贴区域实际变更超过 50 万格，请分批粘贴".into();
                        return true;
                    }
                }
                if policy.writes_styles() {
                    for (k, _) in target_sh.styles.iter_rect(target_rect) {
                        if !dest_rows.contains(k.row) { continue; }
                        coord_set.insert((k.row, k.col));
                        if coord_set.len() > max_keys {
                            self.status = "粘贴区域实际变更超过 50 万格，请分批粘贴".into();
                            return true;
                        }
                    }
                }
                for &k in &target_sh.spilled {
                    if k.row >= target_rect.0
                        && k.row <= target_rect.2
                        && k.col >= target_rect.1
                        && k.col <= target_rect.3
                    {
                        if !dest_rows.contains(k.row) { continue; }
                        coord_set.insert((k.row, k.col));
                    }
                }
            }
            coord_set.iter().copied().collect()
        };

        let date_system = self.wb.date_system;
        let needs_fmt = policy.writes_styles()
            && self.needs_format_cells_permission(si, |sh, styles| {
                let mut preview = styles.clone();
                let columns = vec![use_cow.then_some(0); block.cols as usize];
                let cleared = super::format_access::inherited_changes(sh, &plan, &columns, &Default::default());
                let mut restored = std::collections::HashSet::new();
                let inherited = |r, c| {
                    if use_cow { 0 } else {
                        sh.row_styles.get(&r).or_else(|| sh.col_styles.get(&c)).copied().unwrap_or(0)
                    }
                };
                for sc in &block.cells {
                    let (r, c) = (dest_rows.at(sc.row), c0 + sc.col);
                    let style = block.styles.get(sc.style_idx as usize);
                    let mut base = inherited(r, c);
                    if sc.kind == Kind::DateTime && sc.r1c1_formula.is_none()
                        && style.is_none_or(|s| s.num_format.trim().is_empty())
                        && sheetcore::clipboard_xmlss::iso_to_serial(date_system, sc.text.trim()).is_some()
                    {
                        base = preview.intern(sheetcore::style::CellStyle {
                            format: "yyyy-mm-dd".into(),
                            ..Default::default()
                        });
                    }
                    if sc.style_idx != 0 && let Some(style) = style {
                        base = super::office::OfficeStyleKey::from_xmlss(base, style)
                            .resolve(&mut preview).unwrap_or(base);
                    }
                    if base != sh.style_of(r, c) {
                        return true;
                    }
                    if inherited(r, c) != base {
                        restored.insert((r, c));
                    }
                }
                cleared != restored.len() as u64
            });
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
        if !use_cow {
            req.content_cells = sparse_keys.clone();
        }
        dest_rows.append_content_rects(&mut req, c0, target_rect.3);
        // XMLSS clears the visible target before writing sparse source entries,
        // so even a blank in the source removes old per-character formatting.
        let change_runs = self.wb.sheet(si).rich.keys().any(|&(r, c)| {
            (c0..=target_rect.3).contains(&c) && dest_rows.contains(r)
        });
        if needs_fmt || change_runs {
            req = req.with_format_cells();
        }
        if !self.preflight_paste_access(&req, label) {
            return true;
        }

        let merge_edit = if !policy.writes_merges() {
            None
        } else {
            let mut incoming_merges = Vec::new();
            for sc in &block.cells {
                if sc.colspan > 1 || sc.rowspan > 1 {
                    let r = r0 + sc.row;
                    let c = c0 + sc.col;
                    incoming_merges.push((
                        r,
                        c,
                        r + sc.rowspan.max(1) - 1,
                        c + sc.colspan.max(1) - 1,
                    ));
                }
            }
            let Some(edit) = self.paste_merge_edit(target_rect, &incoming_merges, None, Some(&dest_rows)) else {
                return true;
            };
            edit
        };
        let room_original = self.room_paste_original(change_runs);
        let before_cow = use_cow.then(|| self.wb.sheet(si).clone());
        if let Some(edit) = &merge_edit {
            let Some(changes) = edit.apply(&mut self.wb.sheets, true) else {
                self.status = "粘贴区域中的合并单元格相互冲突".into();
                return true;
            };
            if room_original.is_none() && in_room {
                for (sheet, rect, on) in changes {
                    self.queue_or_broadcast_merge(sheet, rect, on);
                }
            }
        }

        let txn = if use_cow {
            Vec::new()
        } else {
            sheetcore::undo::capture(self.wb.sheet(si), si, &sparse_keys)
        };
        let before_runs = super::PasteRunHistory::capture(&self.wb,txn.iter());
        if use_cow {
            dest_rows.clear(self.wb.sheet_mut(si), c0, target_rect.3, &policy);
        } else {
            // 先稀疏清理目标矩形内原本存在的非空单元格（非仅数值粘贴时同步复位显式样式）
            for &(rr, cc) in &coord_set {
                self.wb.sheet_mut(si).set(rr, cc, Cell::default());
                if policy.writes_styles() {
                    let inherited = self
                        .wb
                        .sheet(si)
                        .row_styles
                        .get(&rr)
                        .or_else(|| self.wb.sheet(si).col_styles.get(&cc))
                        .copied()
                        .unwrap_or(0);
                    self.wb.sheet_mut(si).set_style(rr, cc, inherited);
                }
            }
        }

        let mut style_cache: HashMap<(u16, u32), Option<u16>> = HashMap::new();
        let parse_office_num = |s: &str| -> Result<f64, std::num::ParseFloatError> {
            if s.as_bytes().contains(&b',') {
                s.replace(',', "").parse::<f64>()
            } else {
                s.parse::<f64>()
            }
        };

        // Write in `(col, row)` column-major order so writes land in contiguous 256-row `ColSlab` pages.
        let mut order: Vec<usize> = (0..block.cells.len()).collect();
        order.sort_unstable_by_key(|&idx| {
            let sc = &block.cells[idx];
            (sc.col, sc.row)
        });

        for idx in order {
            let sc = &block.cells[idx];
            let r = dest_rows.at(sc.row);
            let c = c0 + sc.col;
            let formula = if policy.evaluates_formulas_to_values() {
                None
            } else {
                sc.r1c1_formula
                    .as_deref()
                    .map(|f| sheetcore::clipboard_xmlss::r1c1_to_a1(f, r, c))
            };
            let text = sc.text.trim();
            let value = if formula.is_some() {
                match sc.kind {
                    Kind::Number => parse_office_num(text)
                        .map(Value::Number)
                        .unwrap_or(Value::Empty),
                    Kind::Bool => Value::Bool(text == "1" || text.eq_ignore_ascii_case("true")),
                    Kind::Error => sheetcore::formula::ErrKind::from_text(text)
                        .map(Value::Error)
                        .unwrap_or_else(|| Value::Text(text.into())),
                    Kind::DateTime => sheetcore::clipboard_xmlss::iso_to_serial(self.wb.date_system, text)
                        .map(|(serial, _)| Value::Number(serial))
                        .unwrap_or_else(|| Value::Text(text.into())),
                    Kind::Text => {
                        if text.is_empty() {
                            Value::Empty
                        } else {
                            Value::Text(text.into())
                        }
                    }
                }
            } else if text.is_empty() {
                Value::Empty
            } else {
                match sc.kind {
                    Kind::Error => sheetcore::formula::ErrKind::from_text(text)
                        .map(Value::Error)
                        .unwrap_or_else(|| Value::Text(text.into())),
                    Kind::DateTime => {
                        match sheetcore::clipboard_xmlss::iso_to_serial(self.wb.date_system, text) {
                            Some((serial, _)) => {
                                if policy.writes_styles() {
                                    let cell_sty = block
                                        .styles
                                        .get(sc.style_idx as usize)
                                        .cloned()
                                        .unwrap_or_default();
                                    if cell_sty.num_format.trim().is_empty() {
                                        let sid = self.wb.styles.intern(sheetcore::style::CellStyle {
                                            format: "yyyy-mm-dd".into(),
                                            ..Default::default()
                                        });
                                        self.wb.sheet_mut(si).set_style(r, c, sid);
                                    }
                                }
                                Value::Number(serial)
                            }
                            None => Value::Text(text.into()),
                        }
                    }
                    Kind::Bool => Value::Bool(text == "1" || text.eq_ignore_ascii_case("true")),
                    Kind::Number => match parse_office_num(text) {
                        Ok(n) => Value::Number(n),
                        Err(_) => Value::Text(text.into()),
                    },
                    Kind::Text => Value::Text(text.into()),
                }
            };
            if !matches!(value, Value::Empty) || formula.is_some() {
                self.wb.sheet_mut(si).set(
                    r,
                    c,
                    Cell {
                        value,
                        formula: formula.map(|f| f.into()),
                    },
                );
            }

            if policy.writes_styles() && sc.style_idx != 0 {
                let base_id = self.wb.sheet(si).style_of(r, c);
                let resolved_id = *style_cache
                    .entry((base_id, sc.style_idx))
                    .or_insert_with(|| {
                        let cell = block.styles.get(sc.style_idx as usize)?;
                        super::office::OfficeStyleKey::from_xmlss(base_id, cell).resolve(&mut self.wb.styles)
                    });
                if let Some(id) = resolved_id {
                    self.wb.sheet_mut(si).set_style(r, c, id);
                }
            }
        }

        if let Some(original) = room_original {
            self.submit_room_paste(original, false, false);
            return true;
        }
        self.editor.last_paste = None;
        if let Some(before_sheet) = before_cow {
            self.commit_cow_batch_tx(
                label,
                si,
                &before_sheet,
                (si, r0, c0),
                sheetcore::tx::RecalcScope::Full,
                merge_edit.is_some(),
            );
            std::thread::spawn(move || drop(before_sheet));
        } else {
            let deltas = sheetcore::undo::finish(txn, self.wb.sheet(si));
            let touched: Vec<(usize, u32, u32)> = deltas
                .iter()
                .filter(|d| d.before != d.after)
                .map(|d| (d.sheet, d.row, d.col))
                .collect();
            if !touched.is_empty() {
                self.fast_recalc_cells(&touched);
            }
            if self.net.is_some() || self.doc.collab.room_lost {
                let style_keys: Vec<_> = deltas
                    .iter()
                    .filter(|d| d.before_style != d.after_style)
                    .map(|d| (d.sheet, d.row, d.col))
                    .collect();
                self.broadcast_cell_styles(&style_keys);
            }
            before_runs.record_with_merges(self, label, deltas, merge_edit);
            if !touched.is_empty() {
                self.broadcast_cells(&touched);
            }
        }
        self.sel_end = (target_rect.2, target_rect.3);
        self.status = if values_only {
            format!("已粘贴 Excel 数值 {} 行 × {} 列", block.rows, block.cols)
        } else {
            format!(
                "已粘贴 Excel 区域 {} 行 × {} 列（含格式与合并）",
                block.rows, block.cols
            )
        };
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    fn parsed_cell() -> ParsedPaste {
        let xml = r#"<Workbook xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet><Table><Row><Cell><Data ss:Type="Number">42</Data></Cell></Row></Table></Worksheet></Workbook>"#;
        Ok(sheetcore::clipboard_xmlss::parse_sparse_ext(xml, false).unwrap())
    }

    #[test]
    fn background_paste_cancels_when_another_sheet_takes_the_target_index() {
        let _env = TestEnv::new("bg-paste-deleted-sheet");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let mut replacement = sheetcore::Sheet::new("Keep");
        replacement.set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        app.wb.sheets.push(replacement);
        let tx = app.begin_background_paste(false);
        app.delete_sheet(0);
        assert_eq!(app.wb.sheet(0).name, "Keep");
        let history = app.undo.depth();

        tx.send(parsed_cell()).unwrap();
        app.poll_background_paste();
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(7.0));
        assert_eq!(app.undo.depth(), history);
        assert!(app.status.contains("已取消后台粘贴"));
    }

    #[test]
    fn background_paste_cancels_after_cells_in_its_column_shift() {
        let _env = TestEnv::new("bg-paste-shifted-cells");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.wb.sheet_mut(0).set(1, 0, Cell { value: Value::Number(7.0), formula: None });
        app.sel = (1, 0);
        let tx = app.begin_background_paste(false);
        app.sel = (0, 0);
        app.sel_end = app.sel;
        app.shift_cells(true, false);
        assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(7.0));
        let history = app.undo.depth();

        tx.send(parsed_cell()).unwrap();
        app.poll_background_paste();
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty);
        assert_eq!(app.undo.depth(), history);
        assert!(app.status.contains("已取消后台粘贴"));
    }

    #[test]
    fn background_paste_cancels_after_row_insertion_but_keeps_an_unchanged_anchor() {
        let _env = TestEnv::new("bg-paste-anchor");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.sel = (1, 0);
        let stale = app.begin_background_paste(false);
        app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
        let history = app.undo.depth();
        stale.send(parsed_cell()).unwrap();
        app.poll_background_paste();
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty);
        assert_eq!(app.undo.depth(), history);
        assert!(app.status.contains("已取消后台粘贴"));

        app.sel = (2, 0);
        let current = app.begin_background_paste(true);
        app.sel = (4, 0);
        current.send(parsed_cell()).unwrap();
        app.poll_background_paste();
        assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(42.0));
        assert_eq!(app.wb.sheet(0).value(4, 0), Value::Empty);
        assert_eq!(app.undo.depth().0, history.0 + 1);
    }

    #[test]
    fn phase5_bg_gate_background_paste_rejects_cross_sheet_coord_epoch_and_keeps_ordinary_edit() {
        use sheetcore::structural::{Structural, apply_structural_wb};

        let _env = TestEnv::new("phase5-bg-gate-paste");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        app.wb.sheets.push(sheetcore::Sheet::new("Other"));
        app.sel = (1, 0);

        // Ordinary non-coordinate cell edit on another sheet must NOT cancel background paste.
        let ok_tx = app.begin_background_paste(false);
        app.wb.sheet_mut(1).set(0, 0, Cell { value: Value::Number(9.0), formula: None });
        app.doc_gen += 1;
        let history = app.undo.depth();
        ok_tx.send(parsed_cell()).unwrap();
        app.poll_background_paste();
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(42.0));
        assert_eq!(app.undo.depth().0, history.0 + 1);

        // Structural edit on ANOTHER sheet advances wb.coord_epoch() while leaving sheet 0's
        // coordinate_revision() unchanged: CoordGate must still cancel the stale paste cleanly.
        app.sel = (3, 0);
        let stale_tx = app.begin_background_paste(false);
        let rev_before = app.wb.sheet(0).coordinate_revision();
        apply_structural_wb(&mut app.wb, 1, &Structural::InsertRows { at: 0, n: 1 });
        assert_eq!(app.wb.sheet(0).coordinate_revision(), rev_before);
        let history_before = app.undo.depth();
        stale_tx.send(parsed_cell()).unwrap();
        app.poll_background_paste();
        assert_eq!(app.wb.sheet(0).value(3, 0), Value::Empty);
        assert_eq!(app.undo.depth(), history_before);
        assert!(app.status.contains("已取消后台粘贴"), "{}", app.status);
    }
}
