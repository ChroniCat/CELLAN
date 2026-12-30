//! Ordinary paste, including source selection, merged cells and TSV input.

use super::{LastPasteState, current_os_clipboard_seq, read_system_clip};
use crate::{SheetApp, office_clipboard};
use sheetcore::Cell;
use sheetcore::transfer::{
    CellTransferPlan, CellTransferPolicy, MappedRows, MultiPasteOutcome, MultiPasteTarget,
    RowFilterMode, SourceAxis, TilingOutcome, TransferExecutionStrategy, TransferOpKind,
    VisiblePasteOutcome, VisiblePasteTarget, resolve_multi_selection_paste, resolve_tiling,
    resolve_visible_paste_target,
};

/// Matches `sheetcore::cell_shift_patch::MAX_ENTRIES`.
pub(super) const MAX_ROOM_PASTE_ENTRIES: usize = 200_000;
pub(super) const BG_XMLSS_PARSE_THRESHOLD_BYTES: usize = 1_000_000;
pub(super) const BG_HTML_PARSE_THRESHOLD_BYTES: usize = 256 * 1024;
pub(super) const BG_TSV_PARSE_THRESHOLD_BYTES: usize = 512 * 1024;
pub(super) const MAX_TSV_INPUT_BYTES: usize = 64 * 1024 * 1024;
pub(super) const MAX_TSV_PARSE_CELLS: usize = 2_000_000;

pub(super) fn format_tsv_size_limit_msg(actual_bytes: usize, limit_bytes: usize) -> String {
    format!(
        "剪贴板纯文本数据过大（{:.1} MB，上限 {} MB），已中止粘贴；请分批复制",
        actual_bytes as f64 / (1024.0 * 1024.0),
        limit_bytes / (1024 * 1024)
    )
}

fn row_in_intervals(r: u32, intervals: &[(u32, u32)]) -> bool {
    let i = intervals.partition_point(|&(a, _)| a <= r);
    i > 0 && r <= intervals[i - 1].1
}

/// Count each address once, even if it has a value, a note and an explicit style.
/// A room needs individual addresses but a blank area can be nearly a full sheet.
fn room_clear_addresses(
    sh: &sheetcore::Sheet,
    intervals: &[(u32, u32)],
    (first, last): (u32, u32),
    source_styles: Option<&[(Cell, u16)]>,
    mut keys: std::collections::HashSet<(u32, u32)>,
) -> Option<Vec<(u32, u32)>> {
    use std::ops::ControlFlow;
    if keys.len() > MAX_ROOM_PASTE_ENTRIES {
        return None;
    }
    let mut add = |key| {
        keys.insert(key);
        (keys.len() <= MAX_ROOM_PASTE_ENTRIES).then_some(())
    };
    for &(r1, r2) in intervals {
        for (key, _) in sh.iter_rect((r1, first, r2, last)) {
            add((key.row, key.col))?;
        }
        let Some(styles) = source_styles else { continue };
        let width = styles.len();
        if width == 0 {
            return None;
        }
        let source = |col: u32| styles[(col - first) as usize % width].1;
        let mut exceeded = false;
        sh.styles.visit_rect_style_runs((r1, first, r2, last), |col, lo, hi, id| {
            if id != source(col) {
                for row in lo..=hi {
                    if add((row, col)).is_none() {
                        exceeded = true;
                        return ControlFlow::Break(());
                    }
                }
            }
            ControlFlow::Continue(())
        });
        if exceeded {
            return None;
        }
        for span in sh.row_styles.spans_in_range(r1, r2) {
            for col in first..=last {
                if span.style_id != source(col) {
                    for row in span.start.max(r1)..=span.end.min(r2) {
                        if sh.explicit_style_of(row, col).is_none() {
                            add((row, col))?;
                        }
                    }
                }
            }
        }
    }
    for &(row, col) in sh.rich.keys() {
        if (first..=last).contains(&col) && row_in_intervals(row, intervals) {
            add((row, col))?;
        }
    }
    let mut keys: Vec<_> = keys.into_iter().collect();
    keys.sort_unstable();
    Some(keys)
}

#[cfg(test)]
mod room_clear_tests {
    use super::*;

    #[test]
    fn comment_value_and_style_count_once_at_the_room_limit() {
        use crate::test_env::FixtureSheets as _;
        let mut wb = sheetcore::Workbook::new_blank();
        let sh = wb.fixture_sheet_mut(0);
        let limit = MAX_ROOM_PASTE_ENTRIES as u32;
        sh.set(
            0,
            0,
            Cell {
                value: sheetcore::Value::Number(10.),
                formula: None,
            },
        );
        let source = [(Cell::default(), 1)];
        let visible = [(0, 500_000)];
        let keys = || (0..limit).map(|r| (r, 0)).collect();
        sh.set_style(0, 0, 2);
        let result = room_clear_addresses(sh, &visible, (0, 0), Some(&source), keys()).unwrap();
        assert!(result.into_iter().eq((0..limit).map(|r| (r, 0))));
        sh.set_style(limit, 0, 2);
        assert!(room_clear_addresses(sh, &visible, (0, 0), Some(&source), keys()).is_none());
        assert_eq!(
            room_clear_addresses(sh, &visible, (0, 0), None, keys())
                .unwrap()
                .len(),
            MAX_ROOM_PASTE_ENTRIES
        );
    }
}

fn apply_col_style_intervals(
    sh: &mut sheetcore::Sheet,
    styles: &mut sheetcore::style::StyleTable,
    cc: u32,
    vis_intervals: &[(u32, u32)],
    src_st: u16,
    prot_cache: &mut std::collections::HashMap<(bool, bool, u16), u16>,
) {
    if sh.protection.as_ref().is_some_and(|p| p.sheet) {
        for &(vr1, vr2) in vis_intervals {
            sh.remap_style_rect(vr1, cc, vr2, cc, |old_id| {
                styles.protected_format_id(old_id, src_st, prot_cache)
            });
        }
        return;
    }
    let col_style = sh.col_styles.get(&cc).copied().unwrap_or(0);
    if src_st != col_style {
        for &(vr1, vr2) in vis_intervals {
            sh.set_style_rect(vr1, cc, vr2, cc, src_st);
        }
        return;
    }
    // `src_st == col_style`: only explicit styles != src_st and row_styles != src_st need updating.
    // Use slab-level `visit_rect_style_runs` so 1M Uniform explicit styles are fixed in O(pages).
    let mut fix_runs: Vec<(u32, u32)> = Vec::new();
    for &(vr1, vr2) in vis_intervals {
        sh.styles
            .visit_rect_style_runs((vr1, cc, vr2, cc), |_col, r_lo, r_hi, st| {
                if st != src_st {
                    if let Some(last) = fix_runs.last_mut()
                        && last.1.checked_add(1) == Some(r_lo)
                    {
                        last.1 = r_hi;
                    } else {
                        fix_runs.push((r_lo, r_hi));
                    }
                }
                std::ops::ControlFlow::Continue(())
            });
    }
    if !sh.row_styles.is_empty() {
        for &(vr1, vr2) in vis_intervals {
            for span in sh.row_styles.spans_in_range(vr1, vr2) {
                if span.style_id != src_st {
                    let lo = span.start.max(vr1);
                    let hi = span.end.min(vr2);
                    if lo <= hi {
                        fix_runs.push((lo, hi));
                    }
                }
            }
        }
    }
    if fix_runs.is_empty() {
        return;
    }
    fix_runs.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(fix_runs.len());
    for (lo, hi) in fix_runs {
        if let Some(last) = merged.last_mut()
            && lo <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(hi);
        } else {
            merged.push((lo, hi));
        }
    }
    if src_st == 0 {
        sh.clear_styles_in_row_runs(cc, cc, &merged);
    } else {
        for (lo, hi) in merged {
            sh.set_style_rect(lo, cc, hi, cc, src_st);
        }
    }
}

impl SheetApp {
    /// Record the write area before clipped notes, dependencies or a cut's
    /// source keys are added to the permissions and history checks.
    pub(super) fn paste_array_edit(
        &mut self, sheet: usize, keys: &[(u32, u32)], rects: &[sheetcore::transfer::Rect],
    ) -> Result<Option<sheetcore::undo::ArrayEdit>, ()> {
        sheetcore::undo::ArrayEdit::plan_overwrite(sheet, self.wb.sheet(sheet), keys, rects)
            .map_err(|message| self.status = message.into())
    }

    /// Restore character runs before native image bindings. Writing a cell
    /// invalidates its old binding even when both images have the same id.
    pub(super) fn install_copied_character_data(
        &mut self,
        plan: &CellTransferPlan,
        copy_runs: bool,
        native: &sheetcore::transfer::NativePlacement,
    ) {
        self.wb
            .apply_copy_bindings(plan, copy_runs.then_some(&self.clipboard.clip_runs), native);
    }

    pub(super) fn install_overwrite_arrays(
        &mut self,
        si: usize,
        edit: Option<&sheetcore::undo::ArrayEdit>,
        spills: &sheetcore::transfer::PasteSpills,
    ) {
        if let Some(edit) = edit {
            self.wb.apply_array_edits(std::slice::from_ref(edit));
        }
        self.wb.apply_copied_results(si, spills);
    }

    pub(super) fn install_paste_arrays(
        &mut self, si: usize, plan: super::cut::ArrayPaste,
        spills: &sheetcore::transfer::PasteSpills, refs: &mut sheetcore::undo::MoveReferences,
    ) {
        self.wb.apply_array_edits(&plan.edits);
        if let Some((source, rect, dest)) = plan.moved {
            self.wb.apply_array_move(si, &source, rect, dest);
        }
        self.wb.apply_copied_results(si, spills);
        refs.record_arrays(plan.edits);
    }

    fn can_paste_validations_impl(&mut self, carry: bool, paste_hint: bool) -> bool {
        if !carry {
            return true;
        }
        if (self.net.is_some() || self.doc.collab.room_lost)
            && self.net.as_ref().is_none_or(|n| !n.supports_validation_sync())
        {
            self.status = "此协作会话尚未协商数据验证同步，请升级后重试或仅粘贴值".into();
            return false;
        }
        if self.wb.sheet(self.sheet_idx).protection.as_ref().is_some_and(|p| p.sheet) {
            self.status = if paste_hint {
                "工作表受保护，无法更改数据验证（可改用「仅粘贴值」Ctrl+Shift+V）"
            } else {
                "工作表受保护，无法更改数据验证"
            }
            .into();
            return false;
        }
        true
    }

    pub(crate) fn can_paste_validations(&mut self, carry: bool) -> bool {
        self.can_paste_validations_impl(carry, false)
    }

    pub(crate) fn can_paste_validations_for_paste(&mut self, carry: bool) -> bool {
        self.can_paste_validations_impl(carry, true)
    }

    pub(super) fn can_move_validations(&mut self, carry: bool, cut_source: Option<usize>) -> bool {
        if carry && !self.clipboard.clip_dv.is_empty() && cut_source.is_some_and(|source| {
            self.wb.sheet(source).protection.as_ref().is_some_and(|p| p.sheet)
        }) {
            self.status = "剪切来源工作表受保护，无法移除数据验证".into();
            return false;
        }
        self.can_paste_validations_for_paste(carry)
    }

    pub(super) fn paste_validations_with_plan(
        &mut self,
        plan: &CellTransferPlan,
        movement: Option<&super::cut::CutRange>,
        history: &mut sheetcore::undo::MoveReferences,
    ) {
        if !plan.policy.writes_data_validation() {
            return;
        }
        let si = self.sheet_idx;
        let before = self.wb.sheet(si).dv.clone();
        if let Some((clip, movement)) = self.clipboard.clip.as_ref().zip(movement) {
            let ext_move = movement.to_external_ref_change();
            let source = self.wb.sheet_mut(clip.sheet);
            let old = (clip.sheet != si).then(|| {
                history
                    .original_dv(source.identity)
                    .map_or_else(|| source.dv.clone(), |dv| dv.to_vec())
            });
            history.restore_original_dv(source);
            super::CopiedValidations::remove_from_source(
                source, clip.rect, clip.source_rows.as_deref(), clip.source_cols.as_deref(),
            );
            sheetcore::undo::MoveReferences::rewrite_sheet_dv(source, &ext_move);
            if let Some(old) = old {
                history.record_pasted_dv(source, old);
            }
            self.clipboard.clip_dv.paste_cut_plan(
                self.wb.sheet_mut(si),
                plan,
                |f| movement.moved_formula(f),
            );
        } else {
            self.clipboard.clip_dv.paste_plan(self.wb.sheet_mut(si), plan);
        }
        history.record_pasted_dv(self.wb.sheet(si), before);
    }

    /// values_only=true 时只贴值（不贴公式和格式）
    /// 系统剪贴板文本 → 粘贴矩阵。与普通粘贴共用同一个解析器，保留中间空行。
    pub(crate) fn parse_clip_text(text: &str, sys: sheetcore::model::DateSystem) -> super::text::ClipTable {
        Self::parse_tsv(text, sys, None).unwrap_or_default()
    }

    /// 当前表受保护且不许改格式时，粘贴文字也不能改格式。
    pub(crate) fn lock_clip_text_formats(&self, text: &mut super::text::ClipText) {
        text.formats_locked = self.needs_format_cells_permission(self.sheet_idx, |_, _| true);
    }

    pub(crate) fn clip_paste(&mut self, values_only: bool, text: Option<String>) {
        if !self.finish_edit_for_selection_command()
            || (values_only && !self.clipboard_values_ready())
        {
            return;
        }
        let (ready_tsv, landed) =
            super::BackgroundPaste::take_ready_tsv(&mut self.clipboard.bg_paste).unzip();
        let landed = landed.flatten();
        let date_system = self.wb.date_system;
        let owns_range = ready_tsv.is_none() && self.deferred_clip_current() == Some(true);
        if ready_tsv.is_none()
            && let Some((range, sc1, sc2, clip_has_merges)) = self
                .clipboard
                .clip
                .as_ref()
                .filter(|clip| {
                    owns_range
                        && clip.source_rows.is_none()
                        && office_clipboard::delayed::is_full_columns(clip.rect)
                })
                .and_then(|clip| {
                    clip.deferred
                        .clone()
                        .map(|r| (r, clip.rect.1, clip.rect.3, !clip.merges.is_empty()))
                })
        {
            if !self.doc.view.extra_sel.is_empty() {
                self.status = crate::i18n::pick(
                    "整列不支持粘贴到多个不连续区域，请先选中具体数据区域后再复制",
                    "Whole columns cannot be pasted into multiple non-contiguous selections",
                )
                .into();
                return;
            }
            if !self.wb.sheet(self.sheet_idx).hidden_rows.is_empty() {
                self.status = crate::i18n::pick(
                    "目标工作表存在筛选隐藏行，不支持整列粘贴，请取消筛选或复制具体数据区域",
                    "Cannot paste whole columns onto a sheet with filter-hidden rows; clear the filter or copy a bounded range",
                )
                .into();
                return;
            }
            let (r, dest) = self.sel;
            let cols_fit = r == 0
                && sc1 <= sc2
                && sc2 < sheetcore::sync::MAX_COLS
                && dest < sheetcore::sync::MAX_COLS
                && sc2 - sc1 < sheetcore::sync::MAX_COLS - dest;
            if !values_only && cols_fit {
                let dest_last = dest + (sc2 - sc1);
                let target = self.wb.sheet(self.sheet_idx);
                let target_has_merges = target
                    .merges
                    .iter()
                    .any(|&(_, mc1, _, mc2)| mc1 <= dest_last && dest <= mc2);
                let target_has_arrays =
                    crate::column_clip::intersects_array(target, dest, dest_last);
                let in_room = self.net.is_some() || self.doc.collab.room_lost;
                let col_defaults_differ = !values_only && !in_room && {
                    let src_col_styles = range.col_styles();
                    let style_diff = |s_id: u16, t_id: u16| {
                        s_id != t_id
                            || range.book().styles.get(s_id) != self.wb.styles.get(t_id)
                            || range.book().styles.quote_of(s_id) != self.wb.styles.quote_of(t_id)
                            || range.book().styles.theme_of(s_id) != self.wb.styles.theme_of(t_id)
                            || range.book().styles.pattern_of(s_id) != self.wb.styles.pattern_of(t_id)
                    };
                    src_col_styles.iter().any(|&(rel_c, s_id)| {
                        let t_id = target
                            .col_styles
                            .get(&(dest + rel_c))
                            .copied()
                            .unwrap_or(0);
                        style_diff(s_id, t_id)
                    }) || target.col_styles.iter().any(|(&tc, &t_id)| {
                        tc >= dest
                            && tc <= dest_last
                            && t_id != 0
                            && {
                                let s_id = range
                                    .book()
                                    .sheet(0)
                                    .col_styles
                                    .get(&(sc1 + (tc - dest)))
                                    .copied()
                                    .unwrap_or(0);
                                style_diff(s_id, t_id)
                            }
                    })
                };
                let touches_comments = !self.clipboard.clip_notes.is_empty()
                    || !self.clipboard.clip_threads.is_empty()
                    || super::notes::comment_targets(target, None, dest, dest_last).next().is_some();
                let touches_native = self.clipboard.clip_outline.native.is_some()
                    || target.rich_vm.keys().any(|k| (dest..=dest_last).contains(&k.col));
                if (clip_has_merges
                    || touches_comments
                    || touches_native
                    || target_has_merges
                    || col_defaults_differ
                    || self.is_cross_doc_clip())
                    && !target_has_arrays
                {
                    if self.edit_blocked() {
                        return;
                    }
                    self.paste_deferred_sparse(values_only);
                    return;
                }
            }
            self.paste_full_columns(range.book(), sc1, sc2, values_only);
            return;
        }
        if self.edit_blocked() {
            return;
        }
        if ready_tsv.is_none()
            && self.paste_waits_for_clipboard(|| super::foreign::PasteCommand::Paste {
                values_only,
                text: text.clone(),
            })
        {
            return;
        }
        let (text, use_internal) = if ready_tsv.is_some() {
            (None, false)
        } else {
            let deferred_current = self.deferred_clip_current();
            let seq_now = current_os_clipboard_seq();
            let seq_changed = deferred_current != Some(true)
                && self.clipboard_seq_changed_now(seq_now);
            let cross_doc_eager = self.eager_paste_needs_external_data();
            let seq_unchanged = !cross_doc_eager
                && self.clipboard.clip.is_some()
                && self.clipboard.clip_stamp.is_some()
                && self.clipboard.clip_seq.is_some_and(|saved| seq_now == Some(saved));
            // Fast path for external rich clipboard (Excel/WPS XMLSS or HTML): when clipboard sequence
            // changed since our copy (or no internal clip / deferred owner lost / cross-tab eager clip),
            // read rich Office table BEFORE decoding megabytes of unused CF_UNICODETEXT TSV!
            // When `deferred_current == Some(true)`, CELLAN is the authoritative OS clipboard owner
            // even if delayed `WM_RENDERFORMAT` incremented `GetClipboardSequenceNumber()`.
            let definitely_external = if deferred_current == Some(true) {
                false
            } else {
                seq_changed
                    || cross_doc_eager
                    || self
                        .clipboard
                        .clip
                        .as_ref()
                        .is_none_or(|c| c.deferred.is_some() && deferred_current == Some(false))
            };
            if definitely_external
                && (!values_only || office_clipboard::has_xml_spreadsheet())
                && text.is_none()
                && std::env::var_os("SC_CLIP_LOG").is_none()
                && office_clipboard::has_rich_table_format()
                && self.try_paste_external_rich(values_only, None, true)
            {
                return;
            }
            // 所有入口共用同一份“最新系统剪贴板”：Ribbon/右键没传文本时主动读（若 Win32 序列号未变则直接走内部块，免锁免拷贝）。
            let mut matched_internal_utf16 = false;
            let text = if let Some(t) = text.filter(|t| !t.is_empty()) {
                Some(t)
            } else if owns_range || seq_unchanged {
                None
            } else {
                match office_clipboard::read_raw_unicode_text_checked(MAX_TSV_INPUT_BYTES) {
                    Some(office_clipboard::RawTextRead::TooLarge {
                        actual_bytes,
                        limit_bytes,
                    }) => {
                        let allow_bg = std::env::var_os("SC_CLIP_LOG").is_none();
                        if (!values_only || office_clipboard::has_xml_spreadsheet())
                            && office_clipboard::has_rich_table_format()
                            && self.try_paste_external_rich(values_only, None, allow_bg)
                        {
                            return;
                        }
                        self.status = format_tsv_size_limit_msg(actual_bytes, limit_bytes);
                        return;
                    }
                    Some(office_clipboard::RawTextRead::Utf16(words)) => {
                        let approx_bytes = words.len().saturating_mul(2);
                        if approx_bytes > BG_TSV_PARSE_THRESHOLD_BYTES {
                            if self.internal_clip_matches_utf16(&words) {
                                matched_internal_utf16 = true;
                                None
                            } else {
                                let allow_bg = std::env::var_os("SC_CLIP_LOG").is_none();
                                if (!values_only || office_clipboard::has_xml_spreadsheet())
                                    && office_clipboard::has_rich_table_format()
                                    && self.try_paste_external_rich(values_only, None, allow_bg)
                                {
                                    return;
                                }
                                let mb = approx_bytes as f64 / (1024.0 * 1024.0);
                                let tx = self.begin_background_paste_payload(values_only, None);
                                self.status = format!("正在后台解析剪贴板文本（{mb:.1} MB）…");
                                crate::bg_gate::spawn_named("cellan-clipboard-paste", move || {
                                    let decoded = String::from_utf16_lossy(&words);
                                    let res = Self::parse_tsv_checked(
                                        &decoded,
                                        date_system,
                                        MAX_TSV_INPUT_BYTES,
                                        MAX_TSV_PARSE_CELLS,
                                    )
                                    .map(super::sparse::BackgroundPastePayload::Tsv);
                                    let _ = tx.send(res);
                                });
                                return;
                            }
                        } else {
                            let decoded = String::from_utf16_lossy(&words);
                            (!decoded.is_empty()).then_some(decoded)
                        }
                    }
                    None => {
                        let sys = read_system_clip();
                        (!sys.text.is_empty()).then_some(sys.text)
                    }
                }
            };
            // 三个入口（Ribbon/右键/Ctrl+V）共用这一份判断：系统剪贴板比内部 clip 新时，
            // 富格式走 Office XMLSS/HTML，纯文本才退回 TSV。
            let use_internal =
                matched_internal_utf16 || self.paste_matrix_for(text.as_deref(), false).is_some();
            if !use_internal && (!values_only || office_clipboard::has_xml_spreadsheet()) {
                let allow_bg = std::env::var_os("SC_CLIP_LOG").is_none();
                if self.try_paste_external_rich(values_only, text.clone(), allow_bg) {
                    return;
                }
            }
            (text, use_internal)
        };
        let values_only = values_only || (use_internal && self.clipboard.clip_outline.values_only);
        if use_internal && !values_only && let Some(reason) = self.computed_image_conflict() {
            self.status = reason.into();
            return;
        }
        let (r, c) = self.sel;
        let si = self.sheet_idx;
        if use_internal {
            if !self.refresh_cut_sheet() { return; }
            if !self.doc.view.extra_sel.is_empty() {
                self.clip_paste_internal_multi(values_only);
                return;
            }
            let cross_doc = self.is_cross_doc_clip();
            let (sr1, sc1, sr2, sc2) = self.sel_rect();
            let sel_area = u64::from(sr2 - sr1 + 1).saturating_mul(u64::from(sc2 - sc1 + 1));
            let use_sparse_internal = self.clipboard.clip.as_ref().is_some_and(|clip| {
                clip.source_cols.is_none()
                    && clip.deferred.as_ref().is_some_and(|range| {
                        let (h, w) = range.dimensions();
                        let wants_dense_tiling = !clip.cells.is_empty()
                            && self.sel != self.sel_end
                            && sel_area <= sheetcore::undo::MAX_DENSE_RECT_KEYS as u64;
                        (cross_doc && !wants_dense_tiling) || u64::from(h) * u64::from(w) > 4_096
                    })
            });
            if use_sparse_internal {
                self.paste_deferred_sparse(values_only);
                return;
            }
        }
        let mut tsv_paste = false;
        let mut clip_text = super::text::ClipText::default();
        let mut rows: Vec<Vec<(sheetcore::model::Cell, u16)>> = Vec::new();
        let mut pasted_merges: Vec<(u32, u32, u32, u32)> = Vec::new();
        let mut pasted_clip_notes: Vec<(u32, u32, sheetcore::notes::Note)> = Vec::new();
        let mut pasted_clip_threads: Vec<(u32, u32, sheetcore::notes::ThreadedComment)> = Vec::new();
        let mut cut_src: Option<(usize, Vec<(u32, u32)>)> = None;
        let mut cut_note_src: Option<(usize, (u32, u32, u32, u32), Option<Vec<u32>>)> = None;
        let mut cut_move = None;
        let mut src_sheet_opt: Option<usize> = None;
        let mut src_rows_axis: Option<SourceAxis> = None;
        let mut src_cols_axis: Option<SourceAxis> = None;
        let mut internal_src_coords: Option<(Vec<u32>, Vec<u32>)> = None;
        let cross_doc_deferred = (use_internal && self.is_cross_doc_clip())
            .then(|| self.clipboard.clip.as_ref().and_then(|c| c.deferred.clone()))
            .flatten();

        // Borrow the previous block only when it will actually be pasted. External plain
        // text must not copy or reformat the last internal selection.
        if let Some(table) = ready_tsv {
            (rows, clip_text) = (table.rows, table.text);
            tsv_paste = true;
        } else if let Some(clip) = self.clipboard.clip.as_ref().filter(|_| use_internal) {
            if clip.cut && !self.cut_source_matches(clip) {
                self.status = "剪切源已更改，请重新剪切".into();
                return;
            }
            let init_policy =
                CellTransferPolicy::for_op(TransferOpKind::for_paste(clip.cut, values_only, false));
            src_sheet_opt = (!self.clipboard.clip_outline.values_only).then_some(clip.sheet);
            src_rows_axis = Some(SourceAxis::from_bounds_and_explicit(
                clip.rect.0,
                clip.rect.2,
                clip.source_rows.as_deref(),
            ));
            src_cols_axis = Some(SourceAxis::from_bounds_and_explicit(
                clip.rect.1,
                clip.rect.3,
                clip.source_cols.as_deref(),
            ));
            if init_policy.writes_comments() {
                let (cn, ct) = self.resolve_clip_notes_for_paste(clip);
                pasted_clip_notes = cn;
                pasted_clip_threads = ct;
            }
            let (sr1, sc1, _sr2, sc2) = clip.rect;
            let dr = r as i64 - sr1 as i64;
            let dc = c as i64 - sc1 as i64;
            if clip.cut {
                let height = clip.cells().len() as u32;
                let Some(mapped) = super::PasteRows::new(self.wb.sheet(si), r, height) else {
                    self.status = "剪切目标超出工作表行列边界".into();
                    return;
                };
                let physical = mapped.filtered.then(|| (0..height).map(|i| mapped.at(i)).collect());
                cut_move = Some(super::cut::CutRange::new(clip, &self.wb, si, (r,c), physical));
            }
            rows.reserve(clip.cells().len());
            if !clip.cut {
                let clip_w = clip.cells().iter().map(Vec::len).max().unwrap_or(0);
                internal_src_coords = Some((
                    (0..clip.cells().len()).map(|i| clip.source_row(i)).collect(),
                    (0..clip_w).map(|j| clip.source_col(j)).collect(),
                ));
            }
            for row in clip.cells().iter() {
                let mut out = Vec::with_capacity(row.len());
                for (cell, st) in row.iter() {
                    let cell = init_policy
                        .transform_cell(cell, |f| {
                            if let Some(movement) = &cut_move {
                                movement.moved_formula(f)
                            } else {
                                // Defer non-cut internal formula translation until after
                                // `resolve_tiling` determines each cell's final `(r, c)` so we
                                // never double-translate intermediate offsets into `#REF!` (H-24).
                                f.to_string()
                            }
                        })
                        .unwrap_or_else(|| cell.clone());
                    out.push((cell, if init_policy.writes_styles() { *st } else { 0 }));
                }
                rows.push(out);
            }
            if !clip.merges.is_empty() {
                pasted_merges = clip
                    .merges
                    .iter()
                    .map(|(a, b, c2, d)| {
                        (
                            (*a as i64 + dr).max(0) as u32,
                            (*b as i64 + dc).max(0) as u32,
                            (*c2 as i64 + dr).max(0) as u32,
                            (*d as i64 + dc).max(0) as u32,
                        )
                    })
                    .collect();
            }
            if clip.cut {
                let keys = (0..clip.cells().len()).flat_map(|index| {
                    let rr = clip.source_row(index);
                    (sc1..=sc2).map(move |cc| (rr, cc))
                }).collect();
                cut_src = Some((clip.sheet, keys));
                cut_note_src = Some((clip.sheet, clip.rect, clip.source_rows.clone()));
            }
        } else if let Some(t) = text {
            if t.len() > MAX_TSV_INPUT_BYTES {
                self.status = format_tsv_size_limit_msg(t.len(), MAX_TSV_INPUT_BYTES);
                return;
            }
            if t.len() > BG_TSV_PARSE_THRESHOLD_BYTES {
                let mb = t.len() as f64 / (1024.0 * 1024.0);
                let tx = self.begin_background_paste_payload(values_only, None);
                self.status = format!("正在后台解析剪贴板文本（{mb:.1} MB）…");
                crate::bg_gate::spawn_named("cellan-clipboard-paste", move || {
                    let res = Self::parse_tsv_checked(&t, date_system, MAX_TSV_INPUT_BYTES, MAX_TSV_PARSE_CELLS)
                        .map(super::sparse::BackgroundPastePayload::Tsv);
                    let _ = tx.send(res);
                });
                return;
            }
            match Self::parse_tsv_checked(&t, date_system, MAX_TSV_INPUT_BYTES, MAX_TSV_PARSE_CELLS) {
                Ok(table) => (rows, clip_text) = (table.rows, table.text),
                Err(msg) => {
                    self.status = msg;
                    return;
                }
            }
            tsv_paste = true;
        } else {
            self.status = if office_clipboard::has_xml_spreadsheet() {
                "无法导入剪贴板中的表格范围，请在源程序中选中具体数据区域后再复制"
            } else {
                "剪贴板是空的"
            }.into();
            return;
        }
        if rows.is_empty() {
            return;
        }
        self.lock_clip_text_formats(&mut clip_text);
        if values_only {
            // TSV has no cached value for a workbook reference. Keep the
            // original field as text without establishing a data source.
            for &(i, j) in &clip_text.external_candidates {
                if let Some((cell, _)) = rows.get_mut(i as usize).and_then(|row| row.get_mut(j as usize))
                    && cell.formula.as_deref().is_some_and(sheetcore::xlinks::is_external_formula)
                {
                    cell.formula = None;
                }
            }
        }
        if !self.doc.view.extra_sel.is_empty() {
            self.clip_paste_tsv_multi(&rows, &clip_text, values_only);
            return;
        }

        let clip_base_h = rows.len() as u32;
        let clip_base_w = rows.iter().map(|row| row.len()).max().unwrap_or(0) as u32;
        let policy = CellTransferPolicy::for_op(TransferOpKind::for_paste(
            cut_src.is_some(),
            values_only,
            tsv_paste,
        ));
        let src_rows_axis = src_rows_axis.unwrap_or(SourceAxis::Contiguous {
            start: r,
            len: clip_base_h,
        });
        let src_cols_axis = src_cols_axis.unwrap_or(SourceAxis::Contiguous {
            start: c,
            len: clip_base_w,
        });
        let sel_rect = self.sel_rect();
        let (sel_r1, sel_c1, sel_r2, sel_c2) = sel_rect;
        let sel_area = u64::from(sel_r2 - sel_r1 + 1).saturating_mul(u64::from(sel_c2 - sel_c1 + 1));
        let tiling = resolve_tiling(
            self.wb.sheet(si),
            clip_base_h,
            clip_base_w,
            sel_rect,
            (r, c),
            !tsv_paste && cut_src.is_none(),
            sheetcore::undo::MAX_DENSE_RECT_KEYS,
        );

        // 整列/超大选区（>50 万格）的平铺粘贴：1 行源块走稀疏/区间快路径（如复制单格数据验证后选中 O:O
        // 或 Ctrl+Shift+Down）；多行源块明确报错，绝不静默退化成 1×1 或 base_h×base_w。
        if let TilingOutcome::OversizedTiled {
            dst_rows: vis_mapped,
            dst_col: sel_c1,
            dst_width: sel_w,
            repeat_rows,
            repeat_cols,
        } = tiling
        {
            if clip_base_h > 1 {
                self.status = "粘贴内容过大（单次最多支持 50 万个单元格）".into();
                return;
            }
            if (policy.writes_merges() && !pasted_merges.is_empty())
                || (policy.writes_comments()
                    && (!pasted_clip_notes.is_empty() || !pasted_clip_threads.is_empty()))
            {
                self.status = "粘贴内容过大（单次最多支持 50 万个单元格）".into();
                return;
            }
            let total_vis_rows = u64::from(vis_mapped.len());
            let vis_intervals = vis_mapped.intervals();
            let oversized_plan = CellTransferPlan::new(
                policy,
                src_sheet_opt,
                si,
                src_rows_axis,
                src_cols_axis,
                clip_base_h,
                clip_base_w,
                repeat_rows,
                repeat_cols,
                vis_mapped,
                sel_c1,
                false,
                false,
                None,
            );
            let target_rect = (sel_r1, sel_c1, sel_r2, sel_c2);
            if self.rect_overlaps_any_pivot(si, target_rect) {
                self.status = "不能粘贴覆盖数据透视表区域".into();
                return;
            }
            let all_blank = rows[0].iter().all(|(cell, _)| cell.is_blank());
            let all_styles_match_col = !policy.writes_styles()
                || (0..sel_w).all(|j| {
                    let cc = sel_c1 + j;
                    let src_st = rows[0]
                        .get((j % clip_base_w) as usize)
                        .map_or(0, |&(_, st)| st);
                    let col_style = self.wb.sheet(si).col_styles.get(&cc).copied().unwrap_or(0);
                    src_st == col_style
                });
            let in_room = self.net.is_some() || self.doc.collab.room_lost;
            if in_room && !(all_blank && all_styles_match_col) {
                self.status = "粘贴内容过大（单次最多支持 20 万个单元格）".into();
                return;
            }
            if !in_room && !all_blank && total_vis_rows * u64::from(sel_w) > 2_000_000 {
                self.status = "粘贴内容过大，请缩小粘贴区域或分批粘贴".into();
                return;
            }
            let merge_edit = if !policy.writes_merges() {
                if !self.wb.sheet(si).merges.is_empty() {
                    let cuts: Vec<(u32, u32, u32, u32)> = vis_intervals
                        .iter()
                        .map(|&(a, b)| (a, sel_c1, b, sel_c2))
                        .collect();
                    let sh = self.wb.sheet(si);
                    if let Err(msg) = super::validate_intact_destination_merges(
                        sh,
                        &cuts,
                        policy.writes_cells(),
                        || {
                            // A single copied cell is cleared from the covered cells below.
                            if all_blank || (clip_base_h, clip_base_w) == (1, 1) {
                                return false;
                            }
                            let overlaps = sh.merges.overlapping_rect(sel_r1, sel_c1, sel_r2, sel_c2);
                            for (mr1, mc1, mr2, mc2) in overlaps {
                                if !sheetcore::transfer::touches_cuts((mr1, mc1, mr2, mc2), &cuts) {
                                    continue;
                                }
                                for cc in mc1..=mc2 {
                                    let src_j = ((cc - sel_c1) % clip_base_w) as usize;
                                    let non_blank = rows[0]
                                        .get(src_j)
                                        .is_some_and(|(cell, _)| !cell.is_blank());
                                    if non_blank && (cc != mc1 || mr2 > mr1) {
                                        return true;
                                    }
                                }
                            }
                            false
                        },
                    ) {
                        self.status = msg.into();
                        return;
                    }
                }
                None
            } else {
                let mapped_rows = (vis_intervals.len() != 1 || vis_intervals[0] != (sel_r1, sel_r2))
                    .then(|| super::PasteRows::from_mapped(oversized_plan.dst_rows.clone()));
                let Some(edit) = self.paste_merge_edit(target_rect, &[], None, mapped_rows.as_ref()) else {
                    return;
                };
                edit
            };
            let native = match self.native_bindings_for_paste(&oversized_plan, use_internal) {
                Ok(p) => p,
                Err(message) => {
                    self.status = message.into();
                    return;
                }
            };
            let carry_dv = use_internal
                && self.clipboard.clip_metadata_captured
                && policy.writes_data_validation()
                && self
                    .clipboard
                    .clip_dv
                    .touches_plan(self.wb.sheet(si), &oversized_plan);
            let carry_cf = use_internal
                && policy.writes_conditional_format()
                && self
                    .clipboard
                    .clip_cf
                    .touches_plan(&self.wb.sheet(si).cf, &oversized_plan);
            if cross_doc_deferred.is_some() && ((carry_cf && !self.clipboard.clip_cf.is_empty())
                || (carry_dv && !self.clipboard.clip_dv.is_empty())) {
                self.status = "跨工作簿规则粘贴范围过大，请缩小范围后重试".into();
                return;
            }
            if !self.can_paste_validations_for_paste(carry_dv) || !self.can_paste_rules(carry_cf) {
                return;
            }
            let needs_fmt = (use_internal && self.needs_copied_runs_permission(&oversized_plan))
                || (policy.writes_styles()
                    && self.needs_format_cells_permission(si, |sh, styles| {
                        let canon = super::format_access::ids_ignoring_protection(styles);
                        let canon = |id: u16| canon.get(id as usize).copied().unwrap_or(id);
                        let columns: Vec<_> = (0..sel_w)
                            .map(|j| {
                                let sid =
                                    rows[0].get((j % clip_base_w) as usize).map_or(0, |cell| cell.1);
                                Some(canon(sid))
                            })
                            .collect();
                        super::format_access::inherited_changes(
                            sh,
                            &oversized_plan,
                            &columns,
                            &Default::default(),
                            canon,
                        ) != 0
                    }));
            // Large fills already reject any copied comments above. An empty
            // source must still clear existing comments in the written rows.
            let write_target_styles = self.write_paste_styles(si, &policy);
            let mut room_notes = std::collections::HashSet::new();
            let mut clear_comments = false;
            let mut clear_threads = false;
            if policy.writes_comments() {
                for (key, thread) in super::notes::comment_targets(
                    self.wb.sheet(si),
                    Some(&oversized_plan.dst_rows),
                    sel_c1,
                    sel_c2,
                ) {
                    clear_comments = true;
                    clear_threads |= thread;
                    if in_room {
                        room_notes.insert((key.row, key.col));
                        if room_notes.len() > MAX_ROOM_PASTE_ENTRIES {
                            self.status = "粘贴内容过大（单次最多支持 20 万个单元格）".into();
                            return;
                        }
                    } else {
                        break;
                    }
                }
            }
            if clear_threads && !self.thread_change_allowed(true) {
                return;
            }
            let sparse_keys = if in_room {
                let styles = write_target_styles.then_some(rows[0].as_slice());
                let Some(keys) = room_clear_addresses(
                    self.wb.sheet(si),
                    &vis_intervals,
                    (sel_c1, sel_c2),
                    styles,
                    room_notes,
                ) else {
                    self.status = "粘贴内容过大（单次最多支持 20 万个单元格）".into();
                    return;
                };
                keys
            } else {
                Vec::new()
            };
            let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
            req.content_cells = sparse_keys.clone();
            if clear_comments {
                req = req.with_edit_objects();
            }
            if !in_room {
                if vis_intervals.len() == 1
                    || (vis_intervals.len() > 256 && self.wb.sheet(si).arrays.is_empty())
                {
                    req = req.with_content_rect(target_rect);
                } else {
                    for &(vr1, vr2) in &vis_intervals {
                        req = req.with_content_rect((vr1, sel_c1, vr2, sel_c2));
                    }
                }
            }
            if needs_fmt {
                req = req.with_format_cells();
            }
            if native.assigns_picture() { req = req.with_edit_objects(); }
            if !self.preflight_paste_access(&req, "粘贴") {
                return;
            }
            let array_edit = if self.wb.sheet(si).arrays.is_empty() {
                None
            } else {
                let written: Vec<_> = vis_intervals.iter().map(|&(a, b)| (a, sel_c1, b, sel_c2)).collect();
                let Ok(edit) = self.paste_array_edit(si, &[], &written) else { return };
                edit
            };
            let room_original = self.room_paste_original(
                native.changed() || carry_cf || carry_dv || merge_edit.is_some() || !sparse_keys.is_empty() || array_edit.is_some(),
            );
            let before_sheet = (!in_room).then(|| self.wb.sheet(si).clone());
            if let Some(edit) = &merge_edit {
                if edit.apply(&mut self.wb.sheets, true).is_none() {
                    if let Some(original) = room_original {
                        self.wb = original;
                    }
                    self.status = "粘贴区域中的合并单元格相互冲突".into();
                    return;
                }
            }
            let declarations =
                super::PasteDeclarations::new(self, use_internal, (1, clip_base_w));
            let target_sheet_name = self.wb.sheet(si).name.clone();
            let orig_row: Option<(u32, Vec<(u32, Cell, u16)>)> = (!all_blank)
                .then(|| {
                    self.clipboard.clip.as_ref().and_then(|clip| {
                        let row0 = clip.cells().first()?;
                        let sr = clip.source_row(0);
                        let cells: Vec<(u32, Cell, u16)> = row0
                            .iter()
                            .enumerate()
                            .map(|(j, (cell, st))| (clip.source_col(j), cell.clone(), *st))
                            .collect();
                        Some((sr, cells))
                    })
                })
                .flatten();
            let mut has_formula = false;
            let mut touched_cells: Vec<(usize, u32, u32)> = Vec::new();
            let mut prot_cache: std::collections::HashMap<(bool, bool, u16), u16> =
                std::collections::HashMap::new();
            let dst_protected = self
                .wb
                .sheet(si)
                .protection
                .as_ref()
                .is_some_and(|p| p.sheet);
            let full_cols = vis_intervals.len() == 1
                && sheetcore::transfer::covers_all_rows(vis_intervals[0].0, vis_intervals[0].1);
            let full_rows = sheetcore::transfer::covers_all_columns(sel_c1, sel_c2);
            let mut protected_axis_done = false;
            if all_blank && !in_room && write_target_styles && dst_protected {
                let full_sheet = full_cols && full_rows;
                let first_st = rows[0].first().map_or(0, |&(_, st)| st);
                let all_same_st = rows[0].iter().all(|&(_, st)| st == first_st);
                if (full_sheet && all_same_st) || full_cols || (full_rows && !full_cols && all_same_st) {
                    if full_sheet && all_same_st {
                        self.wb.apply_style_id_full_sheet_preserving_protection(
                            si,
                            first_st,
                            &mut prot_cache,
                        );
                    } else if full_cols {
                        self.wb.apply_style_id_full_cols_preserving_protection(
                            si,
                            sel_c1,
                            sel_c2,
                            |cc| {
                                rows[0]
                                    .get(((cc - sel_c1) % clip_base_w) as usize)
                                    .map_or(0, |&(_, st)| st)
                            },
                            &mut prot_cache,
                        );
                    } else {
                        for &(vr1, vr2) in &vis_intervals {
                            self.wb.apply_style_id_full_rows_preserving_protection(
                                si,
                                vr1,
                                vr2,
                                first_st,
                                &mut prot_cache,
                            );
                        }
                    }
                    protected_axis_done = true;
                }
            }
            let mut styles =
                std::mem::replace(&mut self.wb.styles, sheetcore::style::StyleTable::new());
            {
                let sh = self.wb.sheet_mut(si);
                if all_blank {
                    if in_room {
                        let mut rich_removed = false;
                        for &(rr, cc) in &sparse_keys {
                            if !sh.rich.is_empty() && sh.rich.contains_key(&(rr, cc)) {
                                rich_removed = true;
                            }
                            sh.remove_rect(rr, cc, rr, cc);
                            touched_cells.push((si, rr, cc));
                        }
                        if rich_removed {
                            sh.bump_display_style_revision();
                        }
                        if write_target_styles {
                            for j in 0..sel_w {
                                let cc = sel_c1 + j;
                                let src_st = rows[0]
                                    .get((j % clip_base_w) as usize)
                                    .map_or(0, |&(_, st)| st);
                                apply_col_style_intervals(
                                    sh,
                                    &mut styles,
                                    cc,
                                    &vis_intervals,
                                    src_st,
                                    &mut prot_cache,
                                );
                            }
                        }
                    } else {
                        // Offline blank oversized paste: O(occupied pages) cell removal +
                        // axis-compressed style updates (no 67M style_edits / sparse_keys OOM).
                        let rich_before = sh.rich.len();
                        for &(vr1, vr2) in &vis_intervals {
                            sh.remove_rect(vr1, sel_c1, vr2, sel_c2);
                        }
                        if sh.rich.len() != rich_before {
                            sh.bump_display_style_revision();
                        }
                        if write_target_styles && !protected_axis_done {
                            let max_r = sheetcore::sync::MAX_ROWS - 1;
                            let max_c = sheetcore::sync::MAX_COLS - 1;
                            let full_sheet = full_cols && full_rows;
                            let first_st = rows[0].first().map_or(0, |&(_, st)| st);
                            let all_same_st = rows[0].iter().all(|&(_, st)| st == first_st);
                            if !dst_protected && full_sheet {
                                if !sh.row_styles.is_empty() {
                                    sh.row_styles.clear();
                                    sh.row_styles_dirty = true;
                                }
                                sh.clear_explicit_styles_in_rect(0, 0, max_r, max_c);
                                if all_same_st {
                                    sh.set_col_style_range(0, max_c, first_st);
                                } else {
                                    sh.set_col_styles_batch(
                                        (0..=max_c).map(|cc| {
                                            (
                                                cc,
                                                rows[0]
                                                    .get((cc % clip_base_w) as usize)
                                                    .map_or(0, |&(_, st)| st),
                                            )
                                        }),
                                        (max_c + 1) as usize,
                                    );
                                }
                            } else if !dst_protected && full_cols && !full_rows {
                                sh.clear_explicit_styles_in_rect(0, sel_c1, max_r, sel_c2);
                                if all_same_st {
                                    sh.set_col_style_range(sel_c1, sel_c2, first_st);
                                } else {
                                    sh.set_col_styles_batch(
                                        (0..sel_w).map(|j| {
                                            (
                                                sel_c1 + j,
                                                rows[0]
                                                    .get((j % clip_base_w) as usize)
                                                    .map_or(0, |&(_, st)| st),
                                            )
                                        }),
                                        sel_w as usize,
                                    );
                                }
                                if !sh.row_styles.is_empty() {
                                    let row_spans: Vec<sheetcore::StyleSpan> =
                                        sh.row_styles.spans().to_vec();
                                    for sp in row_spans {
                                        if all_same_st {
                                            if sp.style_id != first_st {
                                                sh.set_style_rect(
                                                    sp.start, sel_c1, sp.end, sel_c2, first_st,
                                                );
                                            }
                                        } else {
                                            for j in 0..sel_w {
                                                let cc = sel_c1 + j;
                                                let src_st = rows[0]
                                                    .get((j % clip_base_w) as usize)
                                                    .map_or(0, |&(_, st)| st);
                                                if sp.style_id != src_st {
                                                    sh.set_style_rect(
                                                        sp.start, cc, sp.end, cc, src_st,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                            } else if !dst_protected && full_rows && !full_cols && all_same_st {
                                if first_st == 0 {
                                    sh.clear_full_width_row_styles(&vis_intervals);
                                } else {
                                    for &(vr1, vr2) in &vis_intervals {
                                        sh.clear_explicit_styles_in_rect(vr1, 0, vr2, max_c);
                                        sh.set_row_style_range(vr1, vr2, first_st);
                                    }
                                }
                            } else {
                                for j in 0..sel_w {
                                    let cc = sel_c1 + j;
                                    let src_st = rows[0]
                                        .get((j % clip_base_w) as usize)
                                        .map_or(0, |&(_, st)| st);
                                    apply_col_style_intervals(
                                        sh,
                                        &mut styles,
                                        cc,
                                        &vis_intervals,
                                        src_st,
                                        &mut prot_cache,
                                    );
                                }
                            }
                        }
                    }
                } else {
                    if !sh.rich.is_empty() {
                        let stale_rich: Vec<(u32, u32)> = sh
                            .rich
                            .keys()
                            .copied()
                            .filter(|&(rr, cc)| {
                                (sel_c1..=sel_c2).contains(&cc)
                                    && row_in_intervals(rr, &vis_intervals)
                            })
                            .collect();
                        if !stale_rich.is_empty() {
                            for key in stale_rich {
                                sh.rich.remove(&key);
                            }
                            sh.rich_dirty = true;
                            sh.bump_display_style_revision();
                        }
                    }
                    let mut fill_cache = sheetcore::refs::FillFormulas::default();
                    for j in 0..sel_w {
                        let cc = sel_c1 + j;
                        let src_j = (j % clip_base_w) as usize;
                        let (src_r, src_c, mut src_cell, raw_st) =
                            if let Some((sr, ref orig_cells)) = orig_row {
                                orig_cells
                                    .get(src_j)
                                    .cloned()
                                    .map(|(sc, cell, st)| (sr, sc, cell, st))
                                    .unwrap_or_else(|| (sr, c + src_j as u32, Cell::default(), 0))
                            } else {
                                let (cell, st) = rows[0]
                                    .get(src_j)
                                    .cloned()
                                    .unwrap_or_else(|| (Cell::default(), 0));
                                (r, c + src_j as u32, cell, st)
                            };
                        let src_st = if write_target_styles { raw_st } else { 0 };
                        if policy.evaluates_formulas_to_values() {
                            src_cell.value = src_cell.value.without_character_formatting();
                            src_cell.formula = None;
                        }
                        let shift_c = i64::from(cc) - i64::from(src_c);
                        has_formula |= !policy.evaluates_formulas_to_values() && src_cell.formula.is_some();
                        let declared =
                            policy.carries_dynamic_declaration() && declarations.at(0, j as usize);
                        for &(vr1, vr2) in &vis_intervals {
                            if src_cell.is_blank() {
                                let to_rm: Vec<(u32, u32)> = sh
                                    .iter_rect((vr1, cc, vr2, cc))
                                    .map(|(k, _)| (k.row, k.col))
                                    .collect();
                                for (rr, cc) in to_rm {
                                    sh.remove_rect(rr, cc, rr, cc);
                                }
                            } else if policy.evaluates_formulas_to_values() || src_cell.formula.is_none() {
                                for rr in vr1..=vr2 {
                                    sh.set_with_dynamic_declaration(
                                        rr,
                                        cc,
                                        src_cell.clone(),
                                        declared,
                                    );
                                }
                            } else if let Some(ref f) = src_cell.formula {
                                let has_sheet_ref = f.contains('!');
                                for rr in vr1..=vr2 {
                                    let shift_r = i64::from(rr) - i64::from(src_r);
                                    let nf: std::sync::Arc<str> = if !has_sheet_ref {
                                        fill_cache.translate(f, shift_r, shift_c).into()
                                    } else {
                                        sheetcore::refs::translate(
                                            f,
                                            shift_r,
                                            shift_c,
                                            &target_sheet_name,
                                        )
                                        .into()
                                    };
                                    sh.set_with_dynamic_declaration(
                                        rr,
                                        cc,
                                        Cell {
                                            value: src_cell.value.clone(),
                                            formula: Some(nf),
                                        },
                                        declared,
                                    );
                                }
                            }
                        }
                        if write_target_styles {
                            apply_col_style_intervals(
                                sh,
                                &mut styles,
                                cc,
                                &vis_intervals,
                                src_st,
                                &mut prot_cache,
                            );
                        }
                    }
                }
                if (clip_base_h, clip_base_w) == (1, 1)
                    && policy.writes_cells()
                    && !policy.writes_merges()
                {
                    for (mr1, mc1, mr2, mc2) in
                        sh.merges.overlapping_rect(sel_r1, sel_c1, sel_r2, sel_c2)
                    {
                        for &(vr1, vr2) in &vis_intervals {
                            let (top, bottom) = (mr1.max(vr1), mr2.min(vr2));
                            let (left, right) = (mc1.max(sel_c1), mc2.min(sel_c2));
                            if top > bottom {
                                continue;
                            }
                            if top == mr1 && left == mc1 {
                                if left < right {
                                    sh.clear_cells_rect(top, left + 1, top, right);
                                }
                                if top < bottom {
                                    sh.clear_cells_rect(top + 1, left, bottom, right);
                                }
                            } else {
                                sh.clear_cells_rect(top, left, bottom, right);
                            }
                        }
                    }
                }
                if carry_cf {
                    self.clipboard.clip_cf.paste_plan(sh, &oversized_plan);
                }
                if carry_dv {
                    self.clipboard.clip_dv.paste_plan(sh, &oversized_plan);
                }
            }
            self.wb.styles = styles;
            self.install_copied_character_data(
                &oversized_plan,
                use_internal && self.clipboard.clip_metadata_captured,
                &native,
            );
            if clear_comments {
                let visible = super::PasteRows::from_mapped(oversized_plan.dst_rows.clone());
                let height = total_vis_rows as u32;
                self.apply_pasted_notes(
                    si,
                    (sel_r1, sel_c1),
                    Some(super::notes::NoteRows::Sparse(&visible)),
                    height,
                    sel_w,
                    height,
                    sel_w,
                    &[],
                    &[],
                    None,
                );
            }
            if let Some(edit) = &array_edit {
                self.wb.apply_array_edits(std::slice::from_ref(edit));
            }
            if let Some(original) = room_original {
                self.submit_room_paste(original, false, false);
                return;
            }
            let label = if policy.evaluates_formulas_to_values() { "粘贴数值" } else { "粘贴" };
            if let Some(before) = before_sheet {
                let recalc = if array_edit.is_some() || has_formula || !self.doc.calc.deps.is_empty() {
                    sheetcore::tx::RecalcScope::Full
                } else {
                    sheetcore::tx::RecalcScope::None
                };
                self.commit_cow_batch_tx(
                    label,
                    si,
                    &before,
                    (si, sel_r1, sel_c1),
                    recalc,
                    array_edit.is_some(),
                );
                let inv = crate::grid_render_cache::RenderCacheInvalidation::for_paste(
                    carry_cf,
                    carry_dv,
                    merge_edit.is_some(),
                );
                if !inv.is_empty() {
                    self.invalidate_render_caches_with(inv);
                }
                crate::recalc_sched::dispose_large_value(before);
            } else if !touched_cells.is_empty() {
                self.recalc_and_broadcast(&touched_cells);
            }
            self.editor.last_paste = None;
            self.status = format!("已粘贴 {total_vis_rows} 行 × {sel_w} 列");
            return;
        }

        // 选区平铺粘贴与筛选可见行映射（复用 sheetcore::transfer::resolve_tiling）
        let (r, c, final_mapped_rows, dst_rows) = match tiling {
            TilingOutcome::NoVisibleCells => {
                // A single anchor can advance to the next visible row.
                // A bounded, explicitly selected empty destination cannot.
                if sel_area > 1 || clip_base_h == 0 || clip_base_w == 0 {
                    self.status = "所选区域内没有可粘贴的可见单元格".into();
                    return;
                }
                if c.saturating_add(clip_base_w.saturating_sub(1)) > 16_383 {
                    self.status = "粘贴区域超出工作表行列边界".into();
                    return;
                }
                let Some(mapped) = MappedRows::from_sheet_anchor(self.wb.sheet(si), r, clip_base_h) else {
                    self.status = "粘贴区域超出工作表行列边界".into();
                    return;
                };
                let dense = mapped
                    .is_filtered()
                    .then(|| mapped.to_dense_rows(sheetcore::undo::MAX_DENSE_RECT_KEYS))
                    .flatten();
                (r, c, mapped, dense)
            }
            TilingOutcome::OutOfBounds => {
                self.status = "粘贴区域超出工作表行列边界".into();
                return;
            }
            TilingOutcome::OversizedTiled { .. } => unreachable!("handled above"),
            TilingOutcome::Tiled {
                dst_rows: vis_mapped,
                dst_col: sel_c1,
                dst_width: sel_w,
                repeat_rows: tile_r,
                repeat_cols: tile_c,
            } => {
                let eff_h = vis_mapped.len();
                let vis_sel_rows = vis_mapped
                    .is_filtered()
                    .then(|| vis_mapped.to_dense_rows(sheetcore::undo::MAX_DENSE_RECT_KEYS))
                    .flatten();
                let anchor_dc = sel_c1 as i64 - c as i64;
                let base_rows = std::mem::take(&mut rows);
                rows.reserve(eff_h as usize);
                for _tr in 0..tile_r {
                    for base_row in &base_rows {
                        let mut out_row = Vec::with_capacity(sel_w as usize);
                        for _tc in 0..tile_c {
                            for col_idx in 0..(clip_base_w as usize) {
                                let (cell, st) = base_row
                                    .get(col_idx)
                                    .cloned()
                                    .unwrap_or_else(|| (sheetcore::model::Cell::default(), 0));
                                out_row.push((cell, st));
                            }
                        }
                        rows.push(out_row);
                    }
                }
                if !pasted_merges.is_empty() {
                    let base_merges = std::mem::take(&mut pasted_merges);
                    let first = vis_mapped.first_row().unwrap_or(sel_r1);
                    for tr in 0..tile_r {
                        for tc in 0..tile_c {
                            let dr_m = i64::from(first) - i64::from(r) + i64::from(tr * clip_base_h);
                            let dc_m = anchor_dc + i64::from(tc * clip_base_w);
                            for &(a, b, c2, d) in &base_merges {
                                pasted_merges.push((
                                    (a as i64 + dr_m).max(0) as u32,
                                    (b as i64 + dc_m).max(0) as u32,
                                    (c2 as i64 + dr_m).max(0) as u32,
                                    (d as i64 + dc_m).max(0) as u32,
                                ));
                            }
                        }
                    }
                }
                let start_r = vis_mapped.first_row().unwrap_or(sel_r1);
                (start_r, sel_c1, vis_mapped, vis_sel_rows)
            }
            TilingOutcome::ExactSelection {
                dst_rows: vis_mapped,
                dst_col: sel_c1,
            } => {
                let extra_dc = sel_c1 as i64 - c as i64;
                // Dense offsets are an optional optimization. A large exact
                // selection can be filtered and still have no dense offsets.
                let start_r = vis_mapped.first_row().unwrap_or(sel_r1);
                let extra_dr = i64::from(start_r) - i64::from(r);
                for (top, left, bottom, right) in &mut pasted_merges {
                    *top = (i64::from(*top) + extra_dr).max(0) as u32;
                    *bottom = (i64::from(*bottom) + extra_dr).max(0) as u32;
                    *left = (i64::from(*left) + extra_dc).max(0) as u32;
                    *right = (i64::from(*right) + extra_dc).max(0) as u32;
                }
                let dense = vis_mapped
                    .is_filtered()
                    .then(|| vis_mapped.to_dense_rows(sheetcore::undo::MAX_DENSE_RECT_KEYS))
                    .flatten();
                (start_r, sel_c1, vis_mapped, dense)
            }
            TilingOutcome::AnchorOnly {
                dst_rows: mapped,
                dst_col,
            } => {
                let dense = mapped
                    .is_filtered()
                    .then(|| mapped.to_dense_rows(sheetcore::undo::MAX_DENSE_RECT_KEYS))
                    .flatten();
                (r, dst_col, mapped, dense)
            }
        };

        // Single-pass formula translation for non-cut internal copies using each cell's final
        // physical `(final_r, final_c)` and original `(source_row, source_col)` (H-24).
        let before_links = self.wb.capture_external_links();
        let was_shared_links = self.only_shared_cell_edits();
        let mut cross_book = (policy.writes_cells()
            && !policy.evaluates_formulas_to_values()
            && cut_src.is_none())
            .then(|| {
                cross_doc_deferred
                    .as_ref()
                    .and_then(|range| self.cross_book_session_for_deferred(range))
            })
            .flatten();
        if let Some((ref src_rows, ref src_cols)) = internal_src_coords
            && policy.translates_formulas_relatively()
            && !src_rows.is_empty()
            && !src_cols.is_empty()
        {
            let target_sheet_name = self.wb.sheet(si).name.clone();
            let mut fill_cache = sheetcore::refs::FillFormulas::default();
            for (i, row) in rows.iter_mut().enumerate() {
                let final_r = final_mapped_rows.at(i as u32);
                let src_r = src_rows[i % src_rows.len()];
                let dr = i64::from(final_r) - i64::from(src_r);
                for (j, (cell, _)) in row.iter_mut().enumerate() {
                    if let Some(f) = cell.formula.as_deref() {
                        let src_c = src_cols[j % src_cols.len()];
                        let final_c = c + j as u32;
                        let dc = i64::from(final_c) - i64::from(src_c);
                        let nf = if let Some(cb) = cross_book.as_mut() {
                            cb.translate_and_rewrite(f, dr, dc, &target_sheet_name, &mut fill_cache)
                        } else {
                            sheetcore::refs::translate(f, dr, dc, &target_sheet_name)
                        };
                        cell.formula = Some(nf.into());
                    }
                }
            }
        }
        if policy.writes_styles()
            && let Some(range) = cross_doc_deferred.as_ref()
        {
            Self::remap_deferred_matrix_styles(&mut self.wb.styles, &mut rows, range);
        }

        let scalar = (clip_base_h, clip_base_w) == (1, 1);
        if scalar && policy.writes_cells() && !policy.writes_merges() {
            super::blank_merge_slaves(
                self.wb.sheet(si),
                &mut rows,
                |i| final_mapped_rows.at(i as u32),
                c,
            );
        }

        // One transaction covers both sides of a cut, including overlapping cells.
        let h = rows.len() as u32;
        let w = rows.iter().map(|r| r.len()).max().unwrap_or(0) as u32;
        let area = (h as u64) * (w as u64);
        let in_room = self.net.is_some() || self.doc.collab.room_lost;
        if (in_room || cut_src.is_some()) && area > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
            self.status = "粘贴内容过大（单次最多支持 50 万个单元格）".into();
            return;
        }
        if h > 0 && w > 0 && (r.saturating_add(h - 1) > 1_048_575 || c.saturating_add(w - 1) > 16_383) {
            self.status = "粘贴区域超出工作表行列边界".into();
            return;
        }
        let target_last_row = final_mapped_rows.last_row().unwrap_or(r);
        if h != final_mapped_rows.len() || w == 0 {
            self.status = crate::i18n::pick("粘贴范围无效", "The paste range is invalid.").into();
            return;
        }
        if self.rect_overlaps_any_pivot(si, (r, c, target_last_row, c + w - 1))
            && final_mapped_rows
                .rects(c, c + w - 1)
                .any(|part| self.rect_overlaps_any_pivot(si, part))
        {
            self.status = "不能粘贴覆盖数据透视表区域".into();
            return;
        }
        // Plain text formulas have no source workbook. Resolve their book names
        // only at the destination, where @ cells are known to remain literal.
        let mut links_changed_during_write = false;
        if tsv_paste && !values_only {
            for &(i, j) in &clip_text.external_candidates {
                let Some((cell, _)) = rows.get_mut(i as usize).and_then(|row| row.get_mut(j as usize)) else {
                    continue;
                };
                // A worker may have prepared a numbered formula before another
                // link was registered. Rebind from the original TSV field.
                let (Some(previous), sheetcore::Value::Text(raw)) = (cell.formula.as_deref(), &cell.value) else {
                    continue;
                };
                let sid = self.wb.sheet(si).style_of(final_mapped_rows.at(i), c + j);
                let resolved = if self.wb.styles.get(sid).format.trim() == "@" {
                    raw.to_string()
                } else {
                    let session = cross_book.get_or_insert_with(|| self.cross_book_session_for_xmlss());
                    session.normalize_input_formula(raw)
                };
                if previous != resolved {
                    cell.formula = Some(resolved.into());
                    links_changed_during_write = true;
                }
            }
        }
        let plan = CellTransferPlan::new(
            policy,
            src_sheet_opt,
            si,
            src_rows_axis,
            src_cols_axis,
            clip_base_h,
            clip_base_w,
            (h / clip_base_h.max(1)).max(1),
            (w / clip_base_w.max(1)).max(1),
            final_mapped_rows,
            c,
            false,
            false,
            None,
        );
        let Some(spills) = self.projected_clip_spills(use_internal, &plan) else { return };
        let carry_cf = use_internal
            && policy.writes_conditional_format()
            && self.clipboard.clip_cf.touches_plan(&self.wb.sheet(si).cf, &plan);
        let tile = (clip_base_h, clip_base_w);
        let carry_dv = use_internal
            && self.clipboard.clip_metadata_captured
            && policy.writes_data_validation()
            && self.clipboard.clip_dv.touches_plan(self.wb.sheet(si), &plan);
        let native = match self.native_bindings_for_paste(&plan, use_internal) {
            Ok(p) => p,
            Err(message) => {
                self.status = message.into();
                return;
            }
        };
        if !self.can_move_validations(carry_dv, cut_src.as_ref().map(|src| src.0)) { return; }
        let mut declarations = super::PasteDeclarations::new(self, use_internal, tile);
        if carry_cf && !self.can_cut_rules(cut_src.as_ref().map(|src| src.0)) { return; }
        if !self.can_paste_rules(carry_cf) { return; }
        let write_target_styles = self.write_paste_styles(si, &policy);
        let target_format_needed = (use_internal
            && cut_src.is_none()
            && self.needs_copied_runs_permission(&plan))
            || (policy.style.writes_destination()
                && self.needs_format_cells_permission(si, |sheet, styles| {
                    super::format_access::matrix_changes(
                        sheet,
                        styles,
                        &rows,
                        &plan.dst_rows,
                        c,
                        policy.style,
                        false,
                    )
                }));
        // Fast CoW batch path for large non-collab pastes (no 500k cap, no dense `Vec<CellDelta>`).
        if dst_rows.is_none()
            && h > 0
            && w > 0
            && plan.select_strategy(
                in_room,
                sheetcore::undo::MAX_DENSE_RECT_KEYS,
                sheetcore::undo::COW_BATCH_THRESHOLD,
                false,
            ) == TransferExecutionStrategy::CowBatch
        {
            let target_rect = (r, c, target_last_row, c + w - 1);
            let mapped = plan
                .dst_rows
                .is_filtered()
                .then(|| super::PasteRows::from_mapped(plan.dst_rows.clone()));
            let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
            for rect in plan.dst_rows.rects(c, c + w - 1) {
                req = req.with_content_rect(rect);
            }
            if target_format_needed {
                req = req.with_format_cells();
            }
            // PasteAll can clear existing notes even when the copied range has none.
            // Use physical rows, including the sparse mapped case without dense offsets.
            let touches_comments = policy.writes_comments()
                && (!pasted_clip_notes.is_empty()
                    || !pasted_clip_threads.is_empty()
                    || super::notes::comment_targets(
                        self.wb.sheet(si),
                        Some(&plan.dst_rows),
                        c,
                        c + w - 1,
                    )
                    .next()
                    .is_some());
            if native.assigns_picture() || touches_comments {
                req = req.with_edit_objects();
            }
            if !self.preflight_paste_access(&req, "粘贴") {
                return;
            }
            let merge_edit = if !policy.writes_merges() {
                if !self.wb.sheet(si).merges.is_empty() {
                    let sh = self.wb.sheet(si);
                    let cuts: Vec<_> = plan.dst_rows.rects(c, c + w - 1).collect();
                    if let Err(msg) = super::validate_intact_destination_merges(
                        sh,
                        &cuts,
                        policy.writes_cells(),
                        || {
                            for (i, row) in rows.iter().enumerate() {
                                let rr = plan.dst_rows.at(i as u32);
                                for (j, (cell, _)) in row.iter().enumerate() {
                                    if cell.is_blank() {
                                        continue;
                                    }
                                    let cc = c + j as u32;
                                    if let Some((mr1, mc1, _, _)) = sh.merge_at(rr, cc)
                                        && (rr, cc) != (mr1, mc1)
                                    {
                                        return true;
                                    }
                                }
                            }
                            false
                        },
                    ) {
                        self.status = msg.into();
                        return;
                    }
                }
                None
            } else {
                let Some(edit) =
                    self.paste_merge_edit(target_rect, &pasted_merges, None, mapped.as_ref())
                else {
                    return;
                };
                edit
            };
            let mut array_edit = if self.wb.sheet(si).arrays.is_empty() {
                None
            } else {
                let mut spans: Vec<sheetcore::transfer::Rect> = Vec::new();
                for (offset, row) in rows.iter().enumerate() {
                    if row.is_empty() { continue; }
                    let y = plan.dst_rows.at(offset as u32);
                    let end = c + row.len() as u32 - 1;
                    if let Some(last) = spans.last_mut() && last.2 + 1 == y && last.3 == end {
                        last.2 = y;
                    } else {
                        spans.push((y, c, y, end));
                    }
                }
                let Ok(edit) = self.paste_array_edit(si, &[], &spans) else { return };
                edit
            };
            if let Err(msg) = spills.add_copied_arrays(si, self.wb.sheet(si), &mut array_edit, in_room) { self.status = msg.into(); return; }
            let before_sheet = self.wb.sheet(si).clone();
            if let Some(edit) = &merge_edit {
                if edit.apply(&mut self.wb.sheets, true).is_none() {
                    self.status = "粘贴区域中的合并单元格相互冲突".into();
                    return;
                }
            }
            let label = if policy.evaluates_formulas_to_values() { "粘贴数值" } else { "粘贴" };
            let target = sheetcore::matrix_write::MatrixTarget {
                sheet: si,
                at: (r, c),
                writes_styles: write_target_styles,
                settles: tsv_paste,
            };
            if tsv_paste
                && landed.is_none()
                && merge_edit.is_none()
                && super::landing::is_large(area)
            {
                let table = super::text::ClipTable { rows, text: clip_text };
                let mapping = plan.dst_rows.is_filtered().then_some(plan.dst_rows);
                self.write_text_in_background(table, target, mapping, values_only);
                return;
            }
            let mut styles =
                std::mem::replace(&mut self.wb.styles, sheetcore::style::StyleTable::new());
            let changes;
            {
                let sh = self.wb.sheet_mut(si);
                let mapping = mapped.as_ref().map(super::PasteRows::as_mapped);
                match landed {
                    Some(mut landed)
                        if !links_changed_during_write
                            && landed.fits(sh, &styles, &target, mapping, clip_text.formats_locked) =>
                    {
                        changes = landed.cells.install(sh, &mut styles);
                        crate::recalc_sched::dispose_large_value(landed);
                    }
                    stale => {
                        if let Some(stale) = stale {
                            crate::recalc_sched::dispose_large_value(stale);
                        }
                        changes = sheetcore::matrix_write::write_matrix_mapped(
                            sh,
                            &mut styles,
                            &target,
                            mapping,
                            &rows,
                            |at, cell, base, styles| clip_text.land(at, cell, base, styles),
                            |i, j| policy.carries_dynamic_declaration() && declarations.at(i, j),
                        );
                    }
                }
            }
            self.wb.styles = styles;
            self.install_overwrite_arrays(si, array_edit.as_ref(), &spills);
            crate::recalc_sched::dispose_large_value(rows);
            self.install_copied_character_data(&plan, use_internal && self.clipboard.clip_metadata_captured, &native);
            if policy.writes_comments() {
                let _ = self.apply_pasted_notes(
                    si,
                    (r, c),
                    mapped.as_ref().map(super::notes::NoteRows::Sparse),
                    h,
                    w,
                    clip_base_h,
                    clip_base_w,
                    &pasted_clip_notes,
                    &pasted_clip_threads,
                    None,
                );
            }
            let copied = self.bind_clip_rules(carry_cf, carry_dv, cross_book.as_mut());
            if carry_cf {
                self.clipboard.clip_cf.paste_plan(self.wb.sheet_mut(si), &plan);
            }
            if carry_dv {
                self.clipboard.clip_dv.paste_plan(self.wb.sheet_mut(si), &plan);
            }
            self.restore_clip_rules(copied);
            let img_stage = cross_book
                .as_ref()
                .and_then(|cb| self.stage_cross_book_cell_images(cb));
            if let Some(cb) = cross_book {
                self.commit_cross_book_links(cb, before_links, was_shared_links);
            }
            let committed = self.commit_cow_batch_tx(
                label,
                si,
                &before_sheet,
                (si, r, c),
                sheetcore::tx::RecalcScope::Full,
                array_edit.is_some(),
            );
            if committed.is_some() || !changes.sample.is_empty() {
                self.record_cow_batch_revision_and_audit(
                    label,
                    si,
                    &before_sheet,
                    &changes.sample,
                    changes.count,
                );
            }
            if let Some(stage) = img_stage {
                if let Some(entry_id) = committed {
                    self.finalize_staged_cell_images(entry_id, stage);
                } else {
                    self.rollback_staged_cell_images(stage);
                }
            }
            if committed.is_some() && h > 0 && w > 0 {
                self.sync_rect_for_wrap(target_rect, committed);
            }
            let inv = crate::grid_render_cache::RenderCacheInvalidation::for_paste(
                carry_cf,
                carry_dv,
                merge_edit.is_some(),
            );
            if !inv.is_empty() {
                self.invalidate_render_caches_with(inv);
            }
            self.editor.last_paste = None;
            self.status = format!("已粘贴 {h} 行 × {w} 列");
            crate::recalc_sched::dispose_large_value(before_sheet);
            return;
        }
        if plan.dst_rows.is_filtered() && dst_rows.is_none() {
            // A dense-only consumer must never reinterpret an omitted map as contiguous.
            self.status = "粘贴内容过大（单次最多支持 50 万个单元格）".into();
            return;
        }
        let mut last_rules = self.last_paste_rules(use_internal && cut_src.is_none(),(clip_base_h,clip_base_w));
        let mut last_dv = self.last_paste_validations(use_internal && cut_src.is_none(), tile);
        let mut touched = Vec::with_capacity(rows.iter().map(Vec::len).sum());
        for (i, row) in rows.iter().enumerate() {
            let rr = dst_rows.as_ref().map_or(r + i as u32, |v| v[i]);
            touched.extend((0..row.len()).map(|j| (si, rr, c + j as u32)));
        }
        let written = if !self.wb.sheet(si).arrays.is_empty() || cut_move.is_some() {
            touched.iter().map(|&(_, rr, cc)| (rr, cc)).collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let array_plan = match super::cut::ArrayPaste::plan(
            &self.wb, si, cut_move.as_ref(), &policy, &spills, in_room, &written, &[],
        ) {
            Ok(plan) => plan,
            Err(reason) => {
                self.status = reason.into();
                return;
            }
        };
        let arrays_changed = array_plan.changed();
        if let Some((source, keys)) = &cut_src {
            touched.extend(keys.iter().map(|&(rr, cc)| (*source, rr, cc)));
            touched.sort_unstable();
            touched.dedup();
        }
        let cut_rewrites = cut_move.as_ref().map_or_else(Vec::new, |movement| {
            movement.external_formulas(&self.wb, si, (target_last_row, c + w - 1))
        });
        let mut move_refs = cut_move.as_ref().map_or_else(Default::default, |m| {
            m.workbook_references(&self.wb, self.follows_moves_on_protected_sheets())
        });

        if !cut_rewrites.is_empty() {
            touched.extend(cut_rewrites.iter().map(|&(s, rr, cc, _)| (s, rr, cc)));
            touched.sort_unstable();
            touched.dedup();
        }
        // 目标区或剪切源里任何一格被别人锁着 → 整批都不写
        let target_keys: Vec<(u32, u32)> = touched
            .iter()
            .filter(|(sheet, _, _)| *sheet == si)
            .map(|(_, rr, cc)| (*rr, *cc))
            .collect();
        let mut redirected_note_anchors = Vec::new();
        let mut redirected_hits_thread = false;
        if policy.writes_comments()
            && (!pasted_clip_notes.is_empty() || !pasted_clip_threads.is_empty())
        {
            match self.plan_pasted_note_anchors(
                si,
                (r, c),
                dst_rows.as_deref().map(super::notes::NoteRows::Explicit),
                h,
                w,
                clip_base_h,
                clip_base_w,
                &pasted_clip_notes,
                &pasted_clip_threads,
                policy.writes_merges(),
            ) {
                Ok((anchors, hits_thread)) => {
                    redirected_note_anchors = anchors;
                    redirected_hits_thread = hits_thread;
                }
                Err(()) => {
                    self.status = "目标合并单元格的首行位于筛选隐藏行中，不能粘贴批注".into();
                    return;
                }
            }
        }
        if policy.writes_comments() && self.net.as_ref().is_some_and(|net| !net.supports_thread_changes()) {
            let target_rows = dst_rows.as_deref();
            let contains = |sheet: usize, rect: (u32, u32, u32, u32), rows: Option<&[u32]>| {
                self.wb.sheet(sheet).threads.keys().any(|k|
                    (rect.0..=rect.2).contains(&k.row) && (rect.1..=rect.3).contains(&k.col)
                        && rows.is_none_or(|rows| rows.binary_search(&k.row).is_ok()))
            };
            let affects_threads = redirected_hits_thread
                || !pasted_clip_threads.is_empty()
                || contains(si, (r, c, target_last_row, c.saturating_add(w.saturating_sub(1))), target_rows)
                || cut_note_src.as_ref().is_some_and(|(sheet, rect, rows)| contains(*sheet, *rect, rows.as_deref()));
            if !self.thread_change_allowed(affects_threads) { return; }
        }
        let cut_links = cut_move.as_ref().map_or_else(Vec::new, |m| m.link_changes_for_policy(&self.wb, si, &policy));
        let cut_rich = cut_move.as_ref().map_or_else(Vec::new, |m| m.rich_changes_for_policy(&self.wb, si, &policy));
        let dst_touches_comments = policy.writes_comments() && {
            let target_rows = dst_rows.as_deref();
            let dst_rect = (r, c, target_last_row, c.saturating_add(w.saturating_sub(1)));
            let dst_sh = self.wb.sheet(si);
            let in_dst = |k: &sheetcore::model::CellRef| {
                (dst_rect.0..=dst_rect.2).contains(&k.row)
                    && (dst_rect.1..=dst_rect.3).contains(&k.col)
                    && target_rows.is_none_or(|rows| rows.binary_search(&k.row).is_ok())
            };
            !pasted_clip_notes.is_empty()
                || !pasted_clip_threads.is_empty()
                || !redirected_note_anchors.is_empty()
                || dst_sh.notes.keys().any(in_dst)
                || dst_sh.threads.keys().any(in_dst)
        };
        let cut_src_comment_sheet = policy
            .writes_comments()
            .then(|| {
                cut_note_src.as_ref().and_then(|(src_si, rect, rows)| {
                    let src_sh = self.wb.sheet(*src_si);
                    let in_src = |k: &sheetcore::model::CellRef| {
                        (rect.0..=rect.2).contains(&k.row)
                            && (rect.1..=rect.3).contains(&k.col)
                            && rows
                                .as_deref()
                                .is_none_or(|rs| rs.binary_search(&k.row).is_ok())
                    };
                    (src_sh.notes.keys().any(in_src) || src_sh.threads.keys().any(in_src))
                        .then_some(*src_si)
                })
            })
            .flatten();
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
        req.content_cells = target_keys.clone();
        if !redirected_note_anchors.is_empty() {
            req.content_cells.extend(redirected_note_anchors);
            req.content_cells.sort_unstable();
            req.content_cells.dedup();
        }
        if dst_touches_comments || cut_src_comment_sheet == Some(si) {
            req = req.with_edit_objects();
        }
        let cut_rich_dst = cut_rich
            .iter()
            .any(|e| e.sheet == si && e.before_runs != e.after_runs);
        if target_format_needed
            || (cut_rich_dst && self.needs_format_cells_permission(si, |_, _| true))
        {
            req = req.with_format_cells();
        }
        if let Some((source, keys)) = &cut_src {
            let cut_rich_src = cut_rich
                .iter()
                .any(|e| e.sheet == *source && e.before_runs != e.after_runs);
            let src_fmt_needed = self.needs_cut_source_formats_permission(*source, keys, &plan)
                || (cut_rich_src && self.needs_format_cells_permission(*source, |_, _| true));
            req = req.with_source_clear(*source, keys.clone(), Vec::new(), src_fmt_needed);
        }
        if native.assigns_picture() { req = req.with_edit_objects(); }
        let preflight_label = if cut_src.is_some() { "剪切粘贴" } else { "粘贴" };
        if !self.preflight_paste_access(&req, preflight_label) {
            return;
        }
        if let Some(src_si) = cut_src_comment_sheet
            && src_si != si
            && !self.write_preflight_on_op(
                src_si,
                &[],
                preflight_label,
                Some(sheetcore::protection::ProtOp::EditObjects),
            )
        {
            return;
        }
        let mut ref_keys: std::collections::BTreeMap<usize, Vec<(u32, u32)>> =
            std::collections::BTreeMap::new();
        for &(sheet, rr, cc, _) in &cut_rewrites {
            if sheet != si {
                ref_keys.entry(sheet).or_default().push((rr, cc));
            }
        }
        for (sheet, keys) in ref_keys {
            let mut ref_req = crate::tx_exec::AccessRequirements::for_sheet(sheet);
            ref_req.content_cells = keys;
            if self.preflight_access(&ref_req, "剪切").is_err() {
                return;
            }
        }
        let mut transactions = std::collections::BTreeMap::new();
        for &(sheet, rr, cc) in &touched {
            transactions.entry(sheet).or_insert_with(Vec::new).push((rr, cc));
        }
        let merge_edit = if !policy.writes_merges() {
            if !self.wb.sheet(si).merges.is_empty() {
                let cuts = plan.target_rects();
                let sh = self.wb.sheet(si);
                if let Err(msg) = super::validate_intact_destination_merges(
                    sh,
                    &cuts,
                    policy.writes_cells(),
                    || {
                        for (i, row) in rows.iter().enumerate() {
                            let rr = dst_rows.as_ref().map_or(r + i as u32, |v| v[i]);
                            for (j, (cell, _)) in row.iter().enumerate() {
                                if cell.is_blank() {
                                    continue;
                                }
                                let cc = c + j as u32;
                                if let Some((mr1, mc1, _, _)) = sh.merge_at(rr, cc)
                                    && (rr, cc) != (mr1, mc1)
                                {
                                    return true;
                                }
                            }
                        }
                        false
                    },
                ) {
                    self.status = msg.into();
                    return;
                }
            }
            None
        } else {
            let source = cut_note_src
                .as_ref()
                .map(|(sheet, rect, rows)| (*sheet, *rect, rows.as_deref()));
            let mapped = dst_rows.as_deref().map(super::PasteRows::from_visible);
            let Some(edit) = self.paste_merge_edit((r, c, target_last_row, c + w - 1), &pasted_merges, source, mapped.as_ref()) else {
                return;
            };
            edit
        };
        let copy_runs = use_internal && cut_src.is_none() && self.clipboard.clip_metadata_captured;
        let carries_runs = copy_runs && ((!policy.strips_rich_text() && !self.clipboard.clip_runs.is_empty())
            || target_keys.iter().any(|key| self.wb.sheet(si).rich.contains_key(key)));
        let carries_cell_images = cross_book
            .as_ref()
            .is_some_and(|cb| cb.has_staged_cell_images());
        let room_original = self.room_paste_original(
            native.changed() || cut_src.is_some() || carry_cf || carry_dv || carries_runs || carries_cell_images || arrays_changed
                || cross_book.as_ref().is_some_and(|cb| cb.has_staged_links()),
        );
        let merge_changes = if let Some(edit) = &merge_edit {
            let Some(changes) = edit.apply(&mut self.wb.sheets, true) else {
                self.status = "粘贴区域中的合并单元格相互冲突".into();
                return;
            };
            changes
        } else { Vec::new() };
        let before: Vec<_> = transactions.into_iter().map(|(sheet, keys)| {
            (sheet, sheetcore::undo::capture(self.wb.sheet(sheet), sheet, &keys))
        }).collect();
        let cache_results = !in_room && self.wb.calc_manual
            && (cut_move.is_some() || !spills.is_empty() || arrays_changed);
        let results_before =
            cache_results.then(|| sheetcore::undo::PasteResults::capture(&self.wb, &before));
        if cut_src.is_none()
            && merge_edit.is_none()
            && use_internal
            && let Some(source) = &self.clipboard.clip_outline.spills
            && let Some(incoming) = source.aligned_for_paste_option(&plan)
            && !incoming.is_empty()
        {
            let original = results_before
                .clone()
                .unwrap_or_else(|| sheetcore::undo::PasteResults::capture(&self.wb, &before));
            declarations.option_spills = Some(std::sync::Arc::new(super::PasteOptionSpills {
                incoming,
                original,
            }));
        }
        if write_target_styles || cut_src.is_some() {
            move_refs.capture_inherited_styles(&self.wb, &before);
        }
        let mut before_runs = super::PasteRunHistory::capture(&self.wb, before.iter().flat_map(|(_, cells)| cells));
        let before_declarations = self.wb.sheet(si).dynamic_formula_declarations().clone();
        let paste_before = if cut_src.is_some() {
            Vec::new()
        } else {
            before.iter().flat_map(|(_, captured)| captured.iter()).map(|d| {
                (d.row, d.col, (!d.before.is_blank()).then(|| d.before.clone()), d.before_style)
            }).collect()
        };
        // Clear before writing: the clipboard already holds a source snapshot.
        let mut prot_cache: std::collections::HashMap<(bool, bool, u16), u16> =
            std::collections::HashMap::new();
        if let Some((source, keys)) = &cut_src {
            let src_protected = self
                .wb
                .sheet(*source)
                .protection
                .as_ref()
                .is_some_and(|p| p.sheet);
            for &(rr, cc) in keys {
                // The copied matrix is immutable. Let the landing write replace
                // an overlapping source once, without pinning a temporary XF 0.
                if *source == si && policy.writes_styles()
                    && let Some(i) = plan.dst_rows.logical_of(rr)
                    && cc.checked_sub(c).is_some_and(|j| {
                        rows.get(i as usize).is_some_and(|row| (j as usize) < row.len())
                    })
                {
                    continue;
                }
                if src_protected {
                    self.wb
                        .clear_cell_preserving_protection(*source, rr, cc, &mut prot_cache);
                    continue;
                }
                self.wb.sheet_mut(*source).set(rr, cc, Cell::default());
                self.wb.sheet_mut(*source).set_style(rr, cc, 0);
            }
        }
        let dst_protected = self
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet);
        for (i, row) in rows.iter().enumerate() {
            let rr = dst_rows.as_ref().map_or(r + i as u32, |v| v[i]);
            for (j, (cell, st)) in row.iter().enumerate() {
                let cc = c + j as u32;
                let eff_st = if write_target_styles && dst_protected {
                    let old_sid = self.wb.sheet(si).style_of(rr, cc);
                    self.wb.protected_format_id(old_sid, *st, &mut prot_cache)
                } else {
                    *st
                };
                let mut landed;
                let (cell, text_style) = if tsv_paste {
                    landed = cell.clone();
                    let base = self.wb.sheet(si).style_of(rr, cc);
                    let style = clip_text.land((i, j), &mut landed, base, &mut self.wb.styles);
                    (&landed, style)
                } else {
                    (cell, None)
                };
                let st = &text_style.unwrap_or(eff_st);
                self.wb.sheet_mut(si).set_with_dynamic_declaration(
                    rr,
                    cc,
                    cell.clone(),
                    policy.carries_dynamic_declaration() && declarations.at(i, j),
                );
                if write_target_styles || text_style.is_some() {
                    self.wb.apply_paste_style(si, rr, cc, *st, &move_refs);
                }
            }
        }
        self.wb.apply_move_formula_rewrites(&cut_rewrites);
        let names_changed = move_refs.replay(&mut self.wb, true);
        self.install_copied_character_data(&plan, copy_runs, &native);
        before_runs.complete_deltas(&self.wb,before.iter().flat_map(|(_,cells)|cells));
        before_runs.attach(&mut self.wb,&mut move_refs,cut_rich);
        let copied = self.bind_clip_rules(carry_cf, carry_dv, cross_book.as_mut());
        if carry_cf {
            self.paste_rules_with_plan(&plan, &mut move_refs);
        }
        if carry_dv {
            self.paste_validations_with_plan(&plan, cut_move.as_ref(), &mut move_refs);
            if let Some(dv) = &mut last_dv {
                dv.record_applied(self.wb.sheet(si));
            }
        }
        self.restore_clip_rules(copied);
        let mut paste_note_edit = if policy.writes_comments() {
            self.apply_pasted_notes(
                si,
                (r, c),
                dst_rows.as_deref().map(super::notes::NoteRows::Explicit),
                h,
                w,
                clip_base_h,
                clip_base_w,
                &pasted_clip_notes,
                &pasted_clip_threads,
                cut_note_src
                    .as_ref()
                    .map(|(src_si, rect, rows)| (*src_si, *rect, rows.as_deref())),
            )
        } else {
            sheetcore::undo::NoteUndoEdit::default()
        };
        if cut_move.is_none() {
            paste_note_edit.vm.extend(before_runs.finish_native(&self.wb));
            paste_note_edit.vm.extend(native.new_bindings());
        }
        let badge = if !(use_internal && (self.clipboard.clip_outline.values_only || self.clipboard.clip_outline.inputs_only))
            && cut_src.is_none() && merge_edit.is_none() && h > 0 && w > 0
        {
            if carry_cf && let Some(rules) = &mut last_rules {
                rules.expected = std::sync::Arc::new(self.wb.sheet(si).cf.clone());
            }
            if values_only && clip_text.has_book_candidates() {
                // The first write kept the TSV field literal. Keep the source
                // formula in the badge so a later option can resolve it.
                for &(i, j) in &clip_text.external_candidates {
                    if let Some((cell, _)) = rows.get_mut(i as usize).and_then(|row| row.get_mut(j as usize))
                        && let sheetcore::Value::Text(raw) = &cell.value
                        && sheetcore::xlinks::is_external_formula(raw)
                    {
                        cell.formula = Some(std::sync::Arc::clone(raw));
                    }
                }
            }
            if values_only && use_internal && let Some(clip) = &self.clipboard.clip {
                // Retain the source styles and formulas for later paste-option switches.
                for (i,row) in rows.iter_mut().enumerate() {
                    let source_i = i % clip_base_h as usize;
                    let rr = dst_rows.as_ref().map_or(r+i as u32,|v|v[i]);
                    for (j,(cell,sid)) in row.iter_mut().enumerate() {
                        let source_j = j % clip_base_w as usize;
                        if let Some((src,style)) = clip.cells()[source_i].get(source_j) {
                            *sid = *style;
                            cell.value = src.value.clone();
                            cell.formula = src.formula.as_ref().map(|f| sheetcore::refs::translate(f,
                                i64::from(rr)-i64::from(clip.source_row(source_i)),
                                i64::from(c+j as u32)-i64::from(clip.source_col(source_j)), &self.wb.sheet(si).name).into());
                        }
                    }
                }
            }
            let original_rows = dst_rows.as_deref().map(super::PasteRows::from_visible)
                .unwrap_or_else(|| super::PasteRows::from_runs(&[(r, target_last_row)]));
            Some(LastPasteState {
                before_runs, declarations,
                before_declarations,
                original_rows,
                cf: last_rules,
                dv: last_dv,
                target: crate::sheet_edit_target::SheetEditTarget::current(self, (r,c)),
                generation: self.doc_gen,
                selection: self.paste_selection_stamp(),
                rect: (dst_rows.as_ref().map_or(r, |v| v[0]), c, target_last_row, c + w - 1),
                cells: rows,
                text: clip_text,
                mode: if values_only { 1 } else { 0 },
                before: paste_before,
                popup_open: false,
            })
        } else { None };
        sheetcore::undo::NoteUndoEdit::install_links(&mut self.wb, &cut_links);
        paste_note_edit.links = cut_links;
        self.install_paste_arrays(si, array_plan, &spills, &mut move_refs);
        if let Some(original) = room_original {
            if let Some(cb) = cross_book.as_ref() {
                let _ = self.stage_cross_book_cell_images(cb);
            }
            self.doc.collab.shift_intro.pending_room_move_range = cut_move.as_ref().and_then(|movement| {
                sheetcore::cell_shift_patch::PortableMoveRange::from_external_ref_change(
                    movement.to_external_ref_change(),
                )
            });
            self.submit_room_paste_with_sources(original, cut_src.is_some(), badge, target_keys, cross_book);
            self.doc.collab.shift_intro.pending_room_move_range = None;
            return;
        }
        let label = if cut_src.is_some() { "剪切粘贴" } else if values_only { "粘贴数值" } else { "粘贴" };
        let mut deltas = Vec::new();
        let result_pair = results_before.map(|old| (old, sheetcore::undo::PasteResults::capture(&self.wb, &before)));
        for (sheet, captured) in before {
            let changes = sheetcore::undo::finish(captured, self.wb.sheet(sheet));
            if !changes.is_empty() {
                deltas.extend(changes);
            }
        }
        if (!deltas.is_empty() || arrays_changed) && let Some((old, new)) = result_pair {
            move_refs.record_paste_results(old, new);
        }
        let img_stage = (!deltas.is_empty())
            .then(|| {
                cross_book
                    .as_ref()
                    .and_then(|cb| self.stage_cross_book_cell_images(cb))
            })
            .flatten();
        if (!deltas.is_empty() || carry_cf || carry_dv) && let Some(cb) = cross_book {
            self.commit_cross_book_links(cb, before_links, was_shared_links);
        }
        let paste_delegated_eligible = self.tasks.saving.is_none()
            && self.room_gets_edit(!paste_note_edit.is_empty())
            && self.only_shared_or_pending_outbox_edits()
            && !carry_cf
            && !carry_dv
            && !names_changed
            && move_refs.is_empty()
            && paste_note_edit
                .rich
                .iter()
                .all(|(_, _, _, after)| after.is_none());
        let paste_note_for_cov = (paste_delegated_eligible && !paste_note_edit.is_empty())
            .then(|| paste_note_edit.clone());
        let paste_rec_cov_before = if let Some(ref ne) = paste_note_for_cov {
            let mut sheets = vec![si];
            sheets.extend(ne.notes.iter().map(|(s, ..)| *s));
            sheets.extend(ne.threads.iter().map(|(s, ..)| *s));
            sheets.extend(ne.links.iter().map(|(s, ..)| *s));
            sheets.extend(ne.rich.iter().map(|(s, ..)| *s));
            self.capture_record_meta_coverage(&sheets)
        } else {
            Vec::new()
        };
        if self.net.is_some() || self.doc.collab.room_lost {
            let styles: Vec<_> = deltas.iter().filter(|d| d.before_style != d.after_style)
                .map(|d| (d.sheet, d.row, d.col)).collect();
            self.broadcast_cell_styles(&styles);
            for (sheet, rect, on) in merge_changes { self.queue_or_broadcast_merge(sheet, rect, on); }
        }
        if !paste_note_edit.is_empty() {
            self.broadcast_note_undo_edit(&paste_note_edit);
        }
        let has_merge = merge_edit.is_some();
        let recalc = if names_changed || arrays_changed {
            sheetcore::tx::RecalcScope::Full
        } else if !touched.is_empty() {
            sheetcore::tx::RecalcScope::Cells(touched.clone())
        } else {
            sheetcore::tx::RecalcScope::None
        };
        let committed = self.commit_move_references_tx(
            sheetcore::undo::Action {
                label: label.into(), deltas, focus: (si, r, c),
                merges: merge_edit,
                snap_before: None, snap_after: None, by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            (!paste_note_edit.is_empty()).then_some(paste_note_edit),
            move_refs,
            true,
            recalc,
            native.changed(),
        );
        if let Some(stage) = img_stage {
            if let Some(entry_id) = committed {
                self.finalize_staged_cell_images(entry_id, stage);
            } else {
                self.rollback_staged_cell_images(stage);
            }
        }
        if let Some(entry_id) = committed {
            let mut inv = crate::grid_render_cache::RenderCacheInvalidation::for_paste(
                carry_cf,
                carry_dv,
                has_merge,
            );
            if names_changed {
                inv |= crate::grid_render_cache::RenderCacheInvalidation::CF
                    | crate::grid_render_cache::RenderCacheInvalidation::SHEET_LRU;
            }
            if !inv.is_empty() {
                self.invalidate_render_caches_with(inv);
            }
            if let Some(movement) = &cut_move {
                self.propagate_external_ref_changes(
                    &[movement.to_external_ref_change()],
                    Some(entry_id),
                );
            }
        }
        if cut_src.is_some() {
            self.clear_internal_clip();
        }
        if committed.is_some() && !touched.is_empty() {
            self.broadcast_cells(&touched);
        }
        if committed.is_some() && paste_delegated_eligible {
            if let Some(ref ne) = paste_note_for_cov {
                self.mark_note_undo_edit_record_metadata_synced(ne, &paste_rec_cov_before);
            }
            let _ = self.certify_delegated_edit(!touched.is_empty());
        }
        if committed.is_some() && h > 0 && w > 0 {
            let c2 = c.saturating_add(w.saturating_sub(1) as u32);
            if let Some(ref vis_rows) = dst_rows {
                if (vis_rows.len() as u64).saturating_mul(u64::from(w)) <= 65_536 {
                    let mut cells = Vec::with_capacity(vis_rows.len() * (w as usize));
                    for &rr in vis_rows {
                        for cc in c..=c2 {
                            cells.push((rr, cc));
                        }
                    }
                    let _ = self.sync_edited_cells_for_wrap(&cells, None, committed);
                }
            } else {
                let r2 = target_last_row;
                self.sync_rect_for_wrap((r, c, r2, c2), committed);
            }
        }
        self.install_last_paste(badge);
        self.status = format!("已粘贴 {h} 行 × {w} 列");
    }

    fn handle_external_html_bytes(
        &mut self,
        raw: Vec<u8>,
        fallback_text: Option<String>,
        allow_bg: bool,
        direct_copy: Option<super::foreign::Stamp>,
    ) -> bool {
        let date_system = self.wb.date_system;
        let nul_len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        let frag = office_clipboard::extract_html_fragment_bytes(&raw[..nul_len]);
        if frag.len() > office_clipboard::MAX_HTML_INPUT_BYTES {
            self.report_html_clipboard_limit(office_clipboard::HtmlLimitKind::InputBytes {
                actual: frag.len(),
                limit: office_clipboard::MAX_HTML_INPUT_BYTES,
            });
            return true;
        }
        if allow_bg && frag.len() > BG_HTML_PARSE_THRESHOLD_BYTES {
            let mb = frag.len() as f64 / (1024.0 * 1024.0);
            let tx = self.begin_background_paste_payload(false, None);
            // Copy the fallback from the same acquisition, not a later OS
            // clipboard after parsing the HTML. Direct reads without a worker
            // must still match the generation that supplied the HTML.
            let fallback_raw = if fallback_text.as_ref().is_some_and(|s| !s.is_empty()) {
                None
            } else if super::foreign::running() {
                super::foreign::take_html_fallback()
            } else {
                None
            };
            self.status = format!("正在后台解析剪贴板 HTML 数据（{mb:.1} MB）…");
            crate::bg_gate::spawn_named("cellan-clipboard-paste", move || {
                let res = match office_clipboard::parse_raw_html_checked(&raw) {
                    Some(Ok(block)) => Ok(super::sparse::BackgroundPastePayload::Html(block)),
                    Some(Err(limit)) => {
                        Ok(super::sparse::BackgroundPastePayload::HtmlTruncated(limit))
                    }
                    None => {
                        if let Some(t) = fallback_text.filter(|s| !s.is_empty()) {
                            Self::parse_tsv_checked(&t, date_system, MAX_TSV_INPUT_BYTES, MAX_TSV_PARSE_CELLS)
                                .map(super::sparse::BackgroundPastePayload::Tsv)
                        } else {
                            match fallback_raw.or_else(|| direct_copy.and_then(|s| s.read_text_if_current())) {
                                Some(office_clipboard::RawTextRead::TooLarge { actual_bytes, limit_bytes }) => {
                                    Err(format_tsv_size_limit_msg(actual_bytes, limit_bytes))
                                }
                                Some(office_clipboard::RawTextRead::Utf16(words)) if !words.is_empty() => {
                                    Self::parse_tsv_checked(
                                        &String::from_utf16_lossy(&words),
                                        date_system,
                                        MAX_TSV_INPUT_BYTES,
                                        MAX_TSV_PARSE_CELLS,
                                    ).map(super::sparse::BackgroundPastePayload::Tsv)
                                }
                                _ => Err("剪贴板中没有可粘贴的表格数据".to_string()),
                            }
                        }
                    }
                };
                let _ = tx.send(res);
            });
            return true;
        }
        match office_clipboard::parse_raw_html_checked(&raw) {
            Some(Ok(block)) => {
                if std::env::var("SC_CLIP_LOG").is_ok() {
                    eprintln!(
                        "[clip] text={:?} block={:?}",
                        fallback_text,
                        Self::office_block_tsv(&block)
                    );
                }
                self.paste_office_block(&block)
            }
            Some(Err(limit)) => {
                self.report_html_clipboard_limit(limit);
                true
            }
            None => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn paste_external_html_bytes(&mut self, raw: Vec<u8>) -> bool {
        if !self.finish_edit_for_selection_command() {
            return true;
        }
        if self.edit_blocked() {
            return false;
        }
        self.handle_external_html_bytes(raw, None, true, None)
    }

    fn try_paste_external_rich(
        &mut self,
        values_only: bool,
        fallback_text: Option<String>,
        allow_bg: bool,
    ) -> bool {
        if !super::foreign::readable() {
            return false;
        }
        let mut skip_html = false;
        if office_clipboard::has_xml_spreadsheet() {
            if let Some(raw) = office_clipboard::read_raw_xmlss() {
                let target_date_system = self.wb.date_system;
                if allow_bg && raw.len() > BG_XMLSS_PARSE_THRESHOLD_BYTES {
                    let mb = raw.len() as f64 / (1024.0 * 1024.0);
                    let tx = self.begin_background_paste_payload(values_only, None);
                    self.status = format!("正在后台解析剪贴板数据（{mb:.1} MB）…");
                    crate::bg_gate::spawn_named("cellan-clipboard-paste", move || {
                        let res = match office_clipboard::parse_raw_xmlss_checked(&raw, values_only) {
                            office_clipboard::XmlssRawParse::Sparse(mut sparse) => {
                                super::office::rebase_sparse_block_dates(
                                    &mut sparse,
                                    target_date_system,
                                );
                                Ok(super::sparse::BackgroundPastePayload::Xmlss(sparse))
                            }
                            office_clipboard::XmlssRawParse::Block(block) if !values_only => {
                                Ok(super::sparse::BackgroundPastePayload::Html(block))
                            }
                            _ => Err("无法解析剪贴板中的表格数据".to_string()),
                        };
                        let _ = tx.send(res);
                    });
                    return true;
                }
                match office_clipboard::parse_raw_xmlss_checked(&raw, values_only) {
                    office_clipboard::XmlssRawParse::Sparse(mut sparse) => {
                        super::office::rebase_sparse_block_dates(&mut sparse, target_date_system);
                        if self.paste_sparse_xmlss_ext(&sparse, values_only) {
                            return true;
                        }
                    }
                    office_clipboard::XmlssRawParse::Block(block) if !values_only => {
                        if self.paste_office_block(&block) {
                            return true;
                        }
                    }
                    office_clipboard::XmlssRawParse::ExplicitEmptyTable => {
                        skip_html = true;
                    }
                    _ => {}
                }
            }
        }
        if !values_only && !skip_html && office_clipboard::has_html_format() {
            let direct_copy = (!super::foreign::running()).then(super::foreign::Stamp::now);
            match office_clipboard::read_raw_html_checked() {
                Some(office_clipboard::RawHtmlRead::TooLarge(limit)) => {
                    self.report_html_clipboard_limit(limit);
                    return true;
                }
                Some(office_clipboard::RawHtmlRead::Bytes(raw)) => {
                    if self.handle_external_html_bytes(raw, fallback_text, allow_bg, direct_copy) {
                        return true;
                    }
                }
                None => {}
            }
        }
        false
    }

    /// 粘贴值到可见单元格：剥离公式与字符级富文本，严格跳过所有筛选隐藏行、手动隐藏行与隐藏列，
    /// 保留目标单元格样式与元数据，并统一经 `execute_cell_batch_values_edit` 提交。
    pub(crate) fn paste_values_visible(&mut self, _ctx: &eframe::egui::Context) {
        if !self.finish_edit_for_selection_command()
            || !self.clipboard_values_ready()
        {
            return;
        }
        if self.paste_waits_for_clipboard(|| super::foreign::PasteCommand::ValuesVisible) {
            return;
        }
        let ext_text = self.system_paste_text();
        self.paste_values_visible_impl(ext_text, None, true);
    }

    #[cfg(test)]
    pub(crate) fn paste_values_visible_ext(
        &mut self,
        ext_text: Option<String>,
        ext_rich: Option<office_clipboard::RichClipboard>,
    ) {
        self.paste_values_visible_impl(ext_text, ext_rich, false);
    }

    fn paste_values_visible_impl(
        &mut self,
        ext_text: Option<String>,
        ext_rich: Option<office_clipboard::RichClipboard>,
        allow_os_rich: bool,
    ) {
        if !self.finish_edit_for_selection_command()
            || !self.clipboard_values_ready()
        {
            return;
        }
        // Check document-wide gates early without rejecting locked hidden rows inside the
        // selection bounding box; visible target cell locks are verified atomically by
        // `execute_cell_batch_values_edit` -> `preflight_access`.
        if self.waiting_for_shared_snapshot() {
            return;
        }
        if self.net.as_ref().is_some_and(|n| n.sheet_position_pending(self.sheet_idx)) {
            self.status = "正在等待宿主确认插删操作".into();
            return;
        }
        if self.doc.calc.deps_pending {
            self.status = "大型工作簿正在后台构建依赖图，请稍候再编辑".into();
            return;
        }
        let in_room = self.net.is_some() || self.doc.collab.room_lost;
        let max_cells = if in_room {
            MAX_ROOM_PASTE_ENTRIES
        } else {
            sheetcore::undo::MAX_DENSE_RECT_KEYS
        };
        let oversized_msg = if in_room {
            "粘贴内容过大（单次最多支持 20 万个单元格）"
        } else {
            "粘贴内容过大（单次最多支持 50 万个单元格）"
        };

        let deferred_current = self.deferred_clip_current();
        let os_seq_changed = allow_os_rich
            && deferred_current != Some(true)
            && self.clipboard_seq_changed_now(current_os_clipboard_seq());
        let use_internal = ext_rich.is_none()
            && !os_seq_changed
            && self.paste_matrix_for(ext_text.as_deref(), true).is_some();
        if use_internal && !self.refresh_cut_sheet() {
            return;
        }
        let mut clip_text = super::text::ClipText::default();
        let values: Vec<Vec<sheetcore::Value>> = if use_internal {
            let Some(clip) = self.clipboard.clip.as_ref() else {
                self.status = "剪贴板是空的".into();
                return;
            };
            if office_clipboard::delayed::is_full_columns(clip.rect) {
                self.status = "整列源区域超出可见单元格粘贴上限，请先选中具体数据区域后再复制".into();
                return;
            }
            {
                let (h, w) = clip.matrix_dimensions();
                if h == 0 || w == 0 {
                    self.status = "剪贴板是空的".into();
                    return;
                }
                if u64::from(h).saturating_mul(u64::from(w)) > max_cells as u64 {
                    self.status = oversized_msg.into();
                    return;
                }
            }
            clip.cells()
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|(cell, _)| cell.value.without_character_formatting())
                        .collect()
                })
                .collect()
        } else if let Some(rich) = ext_rich.or_else(|| {
            (allow_os_rich && super::foreign::readable() && office_clipboard::has_rich_table_format())
                .then(|| office_clipboard::read_rich_table_ext(true))
                .flatten()
        }) {
            if let office_clipboard::RichClipboard::Sparse(ref sparse) = rich
                && u64::from(sparse.rows).saturating_mul(u64::from(sparse.cols)) > max_cells as u64
            {
                self.status = oversized_msg.into();
                return;
            }
            let mut tmp_styles = self.wb.styles.clone();
            let Some(table) = self.materialize_rich_clipboard_matrix(rich, &mut tmp_styles) else {
                return;
            };
            clip_text = table.text;
            table.rows.into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|(cell, _)| cell.value.without_character_formatting())
                        .collect()
                })
                .collect()
        } else if let Some(t) = ext_text.filter(|s| !s.is_empty()) {
            let table = Self::parse_clip_text(&t, self.wb.date_system);
            clip_text = table.text;
            table.rows
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|(cell, _)| cell.value.without_character_formatting())
                        .collect()
                })
                .collect()
        } else {
            self.status = "剪贴板是空的".into();
            return;
        };

        let base_h = values.len() as u32;
        let base_w = values.iter().map(Vec::len).max().unwrap_or(0) as u32;
        if base_h == 0 || base_w == 0 {
            self.status = "剪贴板是空的".into();
            return;
        }
        if u64::from(base_h).saturating_mul(u64::from(base_w)) > max_cells as u64 {
            self.status = oversized_msg.into();
            return;
        }

        let si = self.sheet_idx;
        let sel_rects = self.sel_rects();
        let target = match resolve_visible_paste_target(
            self.wb.sheet(si),
            base_h,
            base_w,
            &sel_rects,
            max_cells,
        ) {
            VisiblePasteOutcome::Target(t) => t,
            VisiblePasteOutcome::NoVisibleCells => {
                self.status = "所选区域内没有可粘贴的可见单元格".into();
                return;
            }
            VisiblePasteOutcome::OutOfBounds => {
                self.status = "粘贴区域超出工作表行列边界".into();
                return;
            }
            VisiblePasteOutcome::Oversized { .. } => {
                self.status = oversized_msg.into();
                return;
            }
            VisiblePasteOutcome::IncompatibleMultiSelection => {
                self.status = "多重选区与剪贴板尺寸不匹配，无法粘贴值到可见单元格".into();
                return;
            }
        };

        let target_phys_rects = target.physical_rects();
        let scalar = (base_h, base_w) == (1, 1);
        if target_phys_rects
            .iter()
            .any(|&rect| self.rect_overlaps_any_pivot(si, rect))
        {
            self.status = "不能粘贴覆盖数据透视表区域".into();
            return;
        }
        if !self.wb.sheet(si).merges.is_empty() {
            let sh = self.wb.sheet(si);
            if let Err(msg) = super::validate_intact_destination_merges(
                sh,
                &target_phys_rects,
                true,
                || !scalar && match &target {
                    VisiblePasteTarget::Grid { rows, cols, .. } => {
                        for r_run in rows.runs() {
                            for rr in r_run.phys_start..=r_run.phys_end {
                                let li = r_run.logical_start + (rr - r_run.phys_start);
                                let src_row = &values[(li % base_h) as usize];
                                for c_run in cols.runs() {
                                    for cc in c_run.phys_start..=c_run.phys_end {
                                        let lj = c_run.logical_start + (cc - c_run.phys_start);
                                        let non_blank = src_row
                                            .get((lj % base_w) as usize)
                                            .is_some_and(|v| !v.is_empty());
                                        if non_blank
                                            && let Some((mr1, mc1, _, _)) = sh.merge_at(rr, cc)
                                            && (rr, cc) != (mr1, mc1)
                                        {
                                            return true;
                                        }
                                    }
                                }
                            }
                        }
                        false
                    }
                    VisiblePasteTarget::ScatteredScalar { rects, .. } => {
                        let non_blank = values[0].first().is_some_and(|v| !v.is_empty());
                        if !non_blank {
                            return false;
                        }
                        rects.iter().any(|&(r1, c1, r2, c2)| {
                            for rr in r1..=r2 {
                                for cc in c1..=c2 {
                                    if let Some((mr1, mc1, _, _)) = sh.merge_at(rr, cc)
                                        && (rr, cc) != (mr1, mc1)
                                    {
                                        return true;
                                    }
                                }
                            }
                            false
                        })
                    }
                },
            ) {
                self.status = msg.into();
                return;
            }
        }

        let Some((first_pos, last_pos)) = target.bounds() else {
            self.status = "所选区域内没有可粘贴的可见单元格".into();
            return;
        };

        self.lock_clip_text_formats(&mut clip_text);
        let mut landing = Vec::with_capacity(target.cell_count() as usize);
        match &target {
            VisiblePasteTarget::Grid { rows, cols, .. } => {
                for r_run in rows.runs() {
                    for rr in r_run.phys_start..=r_run.phys_end {
                        let li = r_run.logical_start + (rr - r_run.phys_start);
                        let src_row = &values[(li % base_h) as usize];
                        for c_run in cols.runs() {
                            for cc in c_run.phys_start..=c_run.phys_end {
                                let lj = c_run.logical_start + (cc - c_run.phys_start);
                                let slave =
                                    scalar && super::is_merge_slave(self.wb.sheet(si), rr, cc);
                                let val = src_row
                                    .get((lj % base_w) as usize)
                                    .filter(|_| !slave)
                                    .cloned()
                                    .unwrap_or(sheetcore::Value::Empty);
                                landing.push((rr, cc, (li as usize, lj as usize), val));
                            }
                        }
                    }
                }
            }
            VisiblePasteTarget::ScatteredScalar { rects, .. } => {
                let val = values[0]
                    .first()
                    .cloned()
                    .unwrap_or(sheetcore::Value::Empty);
                let mut coords = Vec::with_capacity(target.cell_count() as usize);
                for &(r1, c1, r2, c2) in rects {
                    for rr in r1..=r2 {
                        for cc in c1..=c2 {
                            coords.push((rr, cc));
                        }
                    }
                }
                coords.sort_unstable();
                coords.dedup();
                for (rr, cc) in coords {
                    let slave = super::is_merge_slave(self.wb.sheet(si), rr, cc);
                    let val = if slave { sheetcore::Value::Empty } else { val.clone() };
                    landing.push((rr, cc, (0, 0), val));
                }
            }
        }
        let writes = landing
            .into_iter()
            .map(|(rr, cc, source, value)| {
                let mut cell = Cell { value, formula: None };
                let base = self.wb.sheet(si).style_of(rr, cc);
                match clip_text.land(source, &mut cell, base, &mut self.wb.styles) {
                    Some(style) => sheetcore::tx::CellWrite::cell_and_style(rr, cc, cell, style),
                    None => sheetcore::tx::CellWrite::cell(rr, cc, cell),
                }
            })
            .collect();

        let en = crate::i18n::is_en();
        let label = crate::i18n::pick("粘贴值到可见单元格", "Paste Values to Visible Cells");
        let intent = sheetcore::tx::CellBatchIntent::new(si, writes);
        match self.execute_cell_batch_values_edit(intent, label, (si, first_pos.0, first_pos.1)) {
            Ok(
                crate::tx_exec::ValuesBatchOutcome::Committed(_)
                | crate::tx_exec::ValuesBatchOutcome::QueuedInRoom,
            ) => {
                self.editor.last_paste = None;
                if self.doc.view.extra_sel.is_empty() {
                    self.sel = first_pos;
                    self.sel_end = last_pos;
                }
                self.status = match &target {
                    VisiblePasteTarget::Grid { rows, cols, .. } => {
                        if en {
                            format!(
                                "Pasted values to visible cells ({} rows × {} cols)",
                                rows.len(),
                                cols.len()
                            )
                        } else {
                            format!("已粘贴值到可见单元格（{} 行 × {} 列）", rows.len(), cols.len())
                        }
                    }
                    VisiblePasteTarget::ScatteredScalar { cell_count, .. } => {
                        if en {
                            format!("Pasted values to {cell_count} visible cells")
                        } else {
                            format!("已粘贴值到 {cell_count} 个可见单元格")
                        }
                    }
                };
            }
            Ok(crate::tx_exec::ValuesBatchOutcome::NoOp) => {
                self.editor.last_paste = None;
                self.status = crate::i18n::pick("可见单元格内容无变化", "Visible cells unchanged").into();
            }
            Err(sheetcore::tx::TxError::WriteBlocked | sheetcore::tx::TxError::CollabRejected) => {}
            Err(err) => {
                self.status = err.message().into();
            }
        }
    }

    pub(super) fn compact_clip_merges(clip: &super::Clip) -> Vec<(u32, u32, u32, u32)> {
        if clip.merges.is_empty() {
            return Vec::new();
        }
        let (sr1, sc1, _, _) = clip.rect;
        // `copy.rs` (`compact_selection_merges` & `filtered_merges`) ALREADY stores `clip.merges`
        // in compacted dense coordinates offset by `clip.rect` origin `(sr1, sc1)`.
        // Do NOT re-compact through `source_rows`/`source_cols` a second time.
        let mut out = Vec::with_capacity(clip.merges.len());
        for &(a, b, c, d) in &clip.merges {
            if let (Some(ra), Some(cb), Some(rc), Some(cd)) = (
                a.checked_sub(sr1),
                b.checked_sub(sc1),
                c.checked_sub(sr1),
                d.checked_sub(sc1),
            ) && ra <= rc
                && cb <= cd
                && (ra < rc || cb < cd)
            {
                out.push((ra, cb, rc, cd));
            }
        }
        out
    }

    /// 可在源矩阵物化前按实际可见目标检查工作量。校验成功的几何直接交给同一次提交。
    pub(crate) fn multi_paste_target(
        &self,
        si: usize,
        base_h: u32,
        base_w: u32,
    ) -> Result<MultiPasteTarget, &'static str> {
        if base_h == 0 || base_w == 0 {
            return Err("剪贴板是空的");
        }
        let in_room = self.net.is_some() || self.doc.collab.room_lost;
        let max_cells = if in_room { MAX_ROOM_PASTE_ENTRIES } else { sheetcore::undo::MAX_DENSE_RECT_KEYS };
        let target = match resolve_multi_selection_paste(
            self.wb.sheet(si),
            base_h,
            base_w,
            &self.sel_rects(),
            RowFilterMode::FilterHiddenOnly,
            max_cells,
        ) {
            MultiPasteOutcome::Target(t) => t,
            MultiPasteOutcome::NoVisibleCells => return Err("所选区域内没有可粘贴的可见单元格"),
            MultiPasteOutcome::OutOfBounds => return Err("粘贴区域超出工作表行列边界"),
            MultiPasteOutcome::Oversized { .. } => return Err(if in_room {
                "粘贴内容过大（单次最多支持 20 万个单元格）"
            } else {
                "粘贴内容过大（单次最多支持 50 万个单元格）"
            }),
            MultiPasteOutcome::IncompatibleMultiSelection => return Err(crate::i18n::pick(
                "多重选区与剪贴板尺寸不匹配，无法粘贴",
                "Multi-selection dimensions do not match clipboard size",
            )),
        };
        if target.physical_rects().into_iter().any(|rect| self.rect_overlaps_any_pivot(si, rect)) {
            return Err("不能粘贴覆盖数据透视表区域");
        }
        Ok(target)
    }

    /// Unified multi-selection paste executor (`extra_sel` non-empty) shared by ordinary
    /// paste, Paste Special, WPS paste variants, external Office HTML/XMLSS, and TSV.
    pub(crate) fn paste_multi_selection_exec(
        &mut self,
        source: super::multi_paste::MultiPasteSource<'_>,
        cross_book: Option<super::cross_book::CrossBookPasteSession>,
        label: &str,
        status_prefix_zh: &str,
        status_prefix_en: &str,
    ) -> bool {
        let base_h = source.matrix.len() as u32;
        let base_w = source.matrix.iter().map(Vec::len).max().unwrap_or(0) as u32;
        let target = match self.multi_paste_target(source.sheet, base_h, base_w) {
            Ok(target) => target,
            Err(message) => {
                self.status = message.into();
                return false;
            }
        };
        self.paste_multi_selection_to(target, source, cross_book, label, status_prefix_zh, status_prefix_en)
    }

    pub(crate) fn paste_multi_selection_to(
        &mut self,
        target: MultiPasteTarget,
        source: super::multi_paste::MultiPasteSource<'_>,
        mut cross_book: Option<super::cross_book::CrossBookPasteSession>,
        label: &str,
        status_prefix_zh: &str,
        status_prefix_en: &str,
    ) -> bool {
        let si = source.sheet;
        let in_room = self.net.is_some() || self.doc.collab.room_lost;
        let mut built = match super::multi_paste::build_multi_paste(
            &self.wb,
            &source,
            &target,
            cross_book.as_mut(),
        ) {
            Ok(built) => built,
            Err(err) => {
                self.status = err.message().into();
                return false;
            }
        };
        // Internal matrix producers supply a declaration map even when it
        // is empty. External text/HTML/XMLSS never borrow the last internal clip.
        if self.clipboard.clip_metadata_captured && source.dynamic_anchors.is_some()
            && let Err(msg) = built.bind_internal_owners(
                &self.wb,
                &source,
                &target,
                &self.clipboard.clip_outline,
                self.doc_uid,
                in_room,
            )
        {
            self.status = msg.into();
            return false;
        }
        if !self.can_paste_rules(built.carry_cf)
            || !self.can_paste_validations_for_paste(
                built.carry_dv || source.policy.op == TransferOpKind::PasteValidation,
            )
        {
            return false;
        }
        if source.policy.op == TransferOpKind::PasteValidation && !built.carry_dv {
            self.editor.last_paste = None;
            self.status = "所选来源和目标均不包含数据验证".into();
            return false;
        }
        if built.affects_threads && !self.thread_change_allowed(true) {
            return false;
        }
        for &(start_col, col_width) in &built.touched_col_runs {
            if !self.preflight_paste_widths(start_col, col_width) {
                return false;
            }
        }
        let first_pos = target.bounds().map_or(self.sel, |(first, _)| first);
        let edited_cells: Vec<(u32, u32)> = if built.intent.writes.len() <= 65_536 {
            built.intent.writes.iter().map(|w| (w.row, w.col)).collect()
        } else {
            Vec::new()
        };
        let edited_cols: Vec<u32> = built.intent.col_widths.iter().map(|&(c, _)| c).collect();
        let has_staged_images = cross_book
            .as_ref()
            .is_some_and(|cb| cb.has_staged_cell_images());
        let img_stage = (!in_room && has_staged_images)
            .then(|| {
                cross_book
                    .as_ref()
                    .and_then(|cb| self.stage_cross_book_cell_images(cb))
            })
            .flatten();
        let sources = cross_book.filter(|cb| cb.has_staged_links() || (in_room && has_staged_images));
        match self.execute_sheet_paste_with_sources(
            built.intent, &built.req, label, (si, first_pos.0, first_pos.1), sources
        ) {
            Ok(crate::tx_exec::ValuesBatchOutcome::Committed(outcome)) => {
                if let Some(stage) = img_stage {
                    self.finalize_staged_cell_images(outcome.entry_id, stage);
                }
                if outcome.entry_id > 0 {
                    if !edited_cols.is_empty() {
                        let _ = self.sync_wrap_rows_for_cols(&edited_cols, None, Some(outcome.entry_id));
                    }
                    if !edited_cells.is_empty() {
                        let _ = self.sync_edited_cells_for_wrap(&edited_cells, None, Some(outcome.entry_id));
                    }
                }
                self.editor.last_paste = None;
                let en = crate::i18n::is_en();
                self.status = match &target {
                    MultiPasteTarget::Grid { rows, cols, .. } => {
                        if en {
                            format!("{status_prefix_en} ({} rows × {} cols)", rows.len(), cols.len())
                        } else {
                            format!("{status_prefix_zh} {} 行 × {} 列", rows.len(), cols.len())
                        }
                    }
                    MultiPasteTarget::ScatteredScalar { cell_count, .. }
                    | MultiPasteTarget::Blocks { cell_count, .. } => {
                        let n = if source.skip_blanks {
                            built.written_cells as u64
                        } else {
                            *cell_count
                        };
                        if en {
                            format!("{status_prefix_en} ({n} cells)")
                        } else {
                            format!("{status_prefix_zh} {n} 个单元格")
                        }
                    }
                };
                true
            }
            Ok(crate::tx_exec::ValuesBatchOutcome::QueuedInRoom) => {
                if let Some(stage) = img_stage {
                    self.rollback_staged_cell_images(stage);
                }
                self.editor.last_paste = None;
                true
            }
            Ok(crate::tx_exec::ValuesBatchOutcome::NoOp) => {
                if let Some(stage) = img_stage {
                    self.rollback_staged_cell_images(stage);
                }
                self.editor.last_paste = None;
                self.status = crate::i18n::pick("所选单元格内容无变化", "Selected cells unchanged").into();
                true
            }
            Err(sheetcore::tx::TxError::WriteBlocked | sheetcore::tx::TxError::CollabRejected) => {
                if let Some(stage) = img_stage {
                    self.rollback_staged_cell_images(stage);
                }
                false
            }
            Err(err) => {
                if let Some(stage) = img_stage {
                    self.rollback_staged_cell_images(stage);
                }
                self.status = err.message().into();
                false
            }
        }
    }

    /// Paste Column Widths (`ps_kind == 5`) onto a multi-selection (`extra_sel` non-empty).
    pub(crate) fn paste_multi_selection_col_widths(&mut self, widths: &[f32]) -> bool {
        if widths.is_empty() {
            self.status = "剪贴板是空的".into();
            return false;
        }
        let in_room = self.net.is_some() || self.doc.collab.room_lost;
        let max_cells = if in_room {
            MAX_ROOM_PASTE_ENTRIES
        } else {
            sheetcore::undo::MAX_DENSE_RECT_KEYS
        };
        let si = self.sheet_idx;
        // Column widths depend only on selected column spans, independent of row height or row visibility.
        // Normalize all rects to row 0 with `RowFilterMode::None` so hidden `r1` or staggered-row
        // selections (e.g. C2 + D5) match purely on columns.
        let col_rects: Vec<(u32, u32, u32, u32)> = self
            .sel_rects()
            .into_iter()
            .map(|(_, c1, _, c2)| (0, c1.min(c2), 0, c1.max(c2)))
            .collect();
        let target = match resolve_multi_selection_paste(
            self.wb.sheet(si),
            1,
            widths.len() as u32,
            &col_rects,
            RowFilterMode::None,
            max_cells,
        ) {
            MultiPasteOutcome::Target(t) => t,
            MultiPasteOutcome::NoVisibleCells => {
                self.status = "所选区域内没有可粘贴的可见单元格".into();
                return false;
            }
            MultiPasteOutcome::OutOfBounds => {
                self.status = "选择性粘贴超出工作表行列边界".into();
                return false;
            }
            MultiPasteOutcome::Oversized { .. } => {
                self.status = "选择性粘贴范围过大".into();
                return false;
            }
            MultiPasteOutcome::IncompatibleMultiSelection => {
                self.status = crate::i18n::pick(
                    "多重选区与剪贴板列数不匹配，无法粘贴列宽",
                    "Multi-selection column count does not match clipboard widths",
                )
                .into();
                return false;
            }
        };
        let (intent, req, touched_col_runs, col_count) =
            super::multi_paste::build_multi_col_widths_paste(&self.wb, si, &target, widths);
        for &(start_col, col_width) in &touched_col_runs {
            if !self.preflight_paste_widths(start_col, col_width) {
                return false;
            }
        }
        let edited_cols: Vec<u32> = intent.col_widths.iter().map(|&(c, _)| c).collect();
        let focus_pos = self.sel;
        match self.execute_sheet_paste_edit(intent, &req, "粘贴列宽", (si, focus_pos.0, focus_pos.1)) {
            Ok(crate::tx_exec::ValuesBatchOutcome::Committed(outcome)) => {
                if outcome.entry_id > 0 && !edited_cols.is_empty() {
                    let _ = self.sync_wrap_rows_for_cols(&edited_cols, None, Some(outcome.entry_id));
                }
                self.editor.last_paste = None;
                self.status = format!("已粘贴 {col_count} 列宽");
                true
            }
            Ok(crate::tx_exec::ValuesBatchOutcome::QueuedInRoom) => {
                self.editor.last_paste = None;
                true
            }
            Ok(crate::tx_exec::ValuesBatchOutcome::NoOp) => {
                self.editor.last_paste = None;
                self.status = format!("已粘贴 {col_count} 列宽");
                true
            }
            Err(sheetcore::tx::TxError::WriteBlocked | sheetcore::tx::TxError::CollabRejected) => false,
            Err(err) => {
                self.status = err.message().into();
                false
            }
        }
    }

    fn clip_paste_internal_multi(&mut self, values_only: bool) {
        let Some(clip) = self.clipboard.clip.clone() else {
            self.status = "剪贴板是空的".into();
            return;
        };
        if clip.cut {
            self.status = crate::i18n::pick(
                "剪切内容不支持粘贴到多个不连续区域",
                "Cut cells cannot be pasted into multiple non-contiguous selections",
            )
            .into();
            return;
        }
        if office_clipboard::delayed::is_full_columns(clip.rect) {
            self.status = crate::i18n::pick(
                "整列不支持粘贴到多个不连续区域，请先选中具体数据区域后再复制",
                "Whole columns cannot be pasted into multiple non-contiguous selections",
            )
            .into();
            return;
        }
        let in_room = self.net.is_some() || self.doc.collab.room_lost;
        let max_cells = if in_room {
            MAX_ROOM_PASTE_ENTRIES
        } else {
            sheetcore::undo::MAX_DENSE_RECT_KEYS
        };
        {
            let (h, w) = clip.matrix_dimensions();
            if h == 0 || w == 0 {
                self.status = "剪贴板是空的".into();
                return;
            }
            if u64::from(h).saturating_mul(u64::from(w)) > max_cells as u64 {
                self.status = if in_room {
                    "粘贴内容过大（单次最多支持 20 万个单元格）"
                } else {
                    "粘贴内容过大（单次最多支持 50 万个单元格）"
                }
                .into();
                return;
            }
        }
        let mut matrix = clip.cells().to_vec();
        let base_h = matrix.len() as u32;
        let base_w = matrix.iter().map(Vec::len).max().unwrap_or(0) as u32;
        if base_h == 0 || base_w == 0 {
            self.status = "剪贴板是空的".into();
            return;
        }
        let mut coords: Vec<Vec<(u32, u32)>> = Vec::with_capacity(matrix.len());
        for (i, row) in matrix.iter().enumerate() {
            coords.push(
                (0..row.len())
                    .map(|j| (clip.source_row(i), clip.source_col(j)))
                    .collect(),
            );
        }
        let cross_doc = self.is_cross_doc_clip();
        let staged_styles = if cross_doc
            && let Some(range) = clip.deferred.as_ref()
        {
            let mut styles = self.wb.styles.clone();
            Self::remap_deferred_matrix_styles(&mut styles, &mut matrix, range);
            Some(styles)
        } else {
            None
        };
        let policy = CellTransferPolicy::for_op(TransferOpKind::for_paste(false, values_only, false));
        let compact_merges = Self::compact_clip_merges(&clip);
        let (clip_notes, clip_threads) = if policy.writes_comments() {
            self.resolve_clip_notes_for_paste(&clip)
        } else {
            (Vec::new(), Vec::new())
        };
        let cross_book = (!values_only)
            .then(|| {
                clip.deferred
                    .as_ref()
                    .and_then(|r| self.cross_book_session_for_deferred(r))
            })
            .flatten();
        let clip_dynamic = self.clipboard.clip_dynamic.clone();
        let clip_runs = self
            .clipboard
            .clip_metadata_captured
            .then(|| self.clipboard.clip_runs.clone());
        let clip_cf = self
            .clipboard
            .clip_metadata_captured
            .then(|| self.clipboard.clip_cf.clone());
        let clip_dv = self
            .clipboard
            .clip_metadata_captured
            .then(|| self.clipboard.clip_dv.clone());
        let wb_styles_snap = staged_styles.is_none().then(|| self.wb.styles.clone());
        let source_styles = staged_styles
            .as_ref()
            .unwrap_or_else(|| wb_styles_snap.as_ref().unwrap());
        let source = super::multi_paste::MultiPasteSource {
            sheet: self.sheet_idx,
            policy,
            matrix: &matrix,
            text: None,
            pre_transpose_tile: (base_h, base_w),
            source_styles,
            styles_already_in_wb: staged_styles.is_none(),
            coords: Some(&coords),
            xmlss_formulas: false,
            ps_op: 0,
            transpose: false,
            skip_blanks: false,
            handle_merges: true,
            compact_merges: &compact_merges,
            clear_added_merge_interiors: false,
            dynamic_anchors: Some(&clip_dynamic),
            copied_runs: clip_runs.as_ref(),
            clip_cf: clip_cf.as_ref(),
            clip_dv: clip_dv.as_ref(),
            clip_notes: &clip_notes,
            clip_threads: &clip_threads,
            comments_only_notes: None,
            comments_only_threads: None,
            src_col_widths: &[],
        };
        let (label, zh, en) = if values_only {
            ("粘贴数值", "已粘贴数值到", "Pasted values")
        } else {
            ("粘贴", "已粘贴到", "Pasted")
        };
        self.paste_multi_selection_exec(source, cross_book, label, zh, en);
    }

    fn clip_paste_tsv_multi(
        &mut self,
        rows: &[Vec<(Cell, u16)>],
        text: &super::text::ClipText,
        values_only: bool,
    ) {
        let base_h = rows.len() as u32;
        let base_w = rows.iter().map(Vec::len).max().unwrap_or(0) as u32;
        let policy = CellTransferPolicy::for_op(TransferOpKind::for_paste(false, values_only, true));
        let styles = self.wb.styles.clone();
        let source = super::multi_paste::MultiPasteSource {
            sheet: self.sheet_idx,
            policy,
            matrix: rows,
            text: Some(text),
            pre_transpose_tile: (base_h, base_w),
            source_styles: &styles,
            styles_already_in_wb: true,
            coords: None,
            xmlss_formulas: false,
            ps_op: 0,
            transpose: false,
            skip_blanks: false,
            handle_merges: false,
            compact_merges: &[],
            clear_added_merge_interiors: false,
            dynamic_anchors: None,
            copied_runs: None,
            clip_cf: None,
            clip_dv: None,
            clip_notes: &[],
            clip_threads: &[],
            comments_only_notes: None,
            comments_only_threads: None,
            src_col_widths: &[],
        };
        let sources = (!values_only && !text.external_candidates.is_empty())
            .then(|| self.cross_book_session_for_xmlss());
        self.paste_multi_selection_exec(source, sources, "粘贴", "已粘贴到", "Pasted");
    }

    pub(super) fn paste_merge_edit(
        &mut self,
        target: (u32, u32, u32, u32),
        incoming: &[(u32, u32, u32, u32)],
        cut: Option<(usize, (u32, u32, u32, u32), Option<&[u32]>)>,
        rows: Option<&super::PasteRows>,
    ) -> Option<Option<sheetcore::undo::MergeEdit>> {
        let mut mapped = Vec::new();
        for &(top, left, bottom, right) in incoming {
            if let Some(rows) = rows {
                let first = rows.at(top - target.0);
                let last = rows.at(bottom - target.0);
                mapped.extend(rows.visible_bands(first, last)
                    .filter(|&(a, b)| a < b || left < right)
                    .map(|(a, b)| (a, left, b, right)));
            } else {
                mapped.push((top, left, bottom, right));
            }
        }
        let source_rows = cut.and_then(|(_, _, src_rows)| src_rows).map(super::PasteRows::from_visible);
        let mut affected = vec![self.sheet_idx];
        if let Some((src_sheet, _, _)) = cut.filter(|(s, _, _)| *s != self.sheet_idx) {
            affected.push(src_sheet);
        }
        let mut edits = Vec::new();
        let mut format_sheets = Vec::new();
        for sheet in affected {
            let mut removed = Vec::new();
            let mut added = if sheet == self.sheet_idx { mapped.clone() } else { Vec::new() };
            for &rect @ (top,left,bottom,right) in &self.wb.sheet(sheet).merges {
                let mut covered = Vec::new();
                let source = cut.filter(|(s, _, _)| *s == sheet).map(|(_, r, _)| (r, source_rows.as_ref()));
                let dest = (sheet == self.sheet_idx).then_some((target, rows));
                for ((r1,c1,r2,c2), mask) in source.into_iter().chain(dest) {
                    if top > r2 || bottom < r1 || left > c2 || right < c1 { continue; }
                    let first = top.max(r1);
                    let last = bottom.min(r2);
                    let bands = match mask {
                        Some(rows) => rows.visible_bands(first, last).collect::<Vec<_>>(),
                        None => vec![(first, last)],
                    };
                    if bands.is_empty() { continue; }
                    if top < r1 || bottom > r2 || left < c1 || right > c2 {
                        // An overlapping destination can touch only part of a merge already
                        // removed by this same cut. Its covered rows no longer obstruct the paste.
                        if bands.iter().all(|&(a,b)| covered.iter().any(|&(x,y)| x<=a && b<=y)) {
                            continue;
                        }
                        self.status = "所选区域包含部分合并单元格，请选择完整区域".into();
                        return None;
                    }
                    covered.extend(bands);
                }
                if covered.is_empty() { continue; }
                removed.push(rect);
                // A merge must be rectangular. Preserve untouched (hidden) bands as separate
                // rectangles and drop singleton fragments, which are ordinary cells.
                covered.sort_unstable();
                let mut next = top;
                for (first,last) in covered {
                    if next < first && (first - next > 1 || left != right) {
                        added.push((next,left,first-1,right));
                    }
                    next = next.max(last+1);
                }
                if next <= bottom && (next < bottom || left != right) {
                    added.push((next,left,bottom,right));
                }
            }
            if let Some(edit) = sheetcore::undo::MergeEdit::between(sheet, &removed, &added) {
                format_sheets.push(sheet);
                edits.push(edit);
            }
        }
        // Merge changes are formatting even when every cell has the same XF.
        // Check both sides of a cut through unified AccessRequirements before either sheet is mutated.
        for sheet in format_sheets {
            let req = crate::tx_exec::AccessRequirements::for_sheet(sheet).with_format_cells();
            if self.preflight_access(&req, "更改合并单元格").is_err() {
                return None;
            }
        }
        Some(sheetcore::undo::MergeEdit::join(edits))
    }


    pub(super) fn parse_tsv_checked(
        text: &str,
        date_system: sheetcore::model::DateSystem,
        max_bytes: usize,
        max_cells: usize,
    ) -> Result<super::text::ClipTable, String> {
        Self::parse_tsv(text, date_system, Some((max_bytes, max_cells)))
    }

    pub(super) fn parse_tsv(
        text: &str,
        date_system: sheetcore::model::DateSystem,
        limits: Option<(usize, usize)>,
    ) -> Result<super::text::ClipTable, String> {
        if let Some((max_bytes, _)) = limits
            && text.len() > max_bytes
        {
            return Err(format_tsv_size_limit_msg(text.len(), max_bytes));
        }
        let mut clip_text = super::text::ClipText::plain();
        let mut cell_of = |at: (usize, usize), field: &str, quoted: bool| {
            let formula = !quoted && field.starts_with('=');
            if formula && field.contains('[') && field.contains('!') {
                clip_text.external_candidates.push((at.0 as u32, at.1 as u32));
            }
            let value = if quoted || formula {
                sheetcore::model::Value::Text(field.into())
            } else {
                clip_text.read(at.0 as u32, at.1 as u32, field, date_system)
            };
            let formula = formula.then(|| field.into());
            (sheetcore::model::Cell { value, formula }, 0u16)
        };

        let max_cells = limits.map(|(_, c)| c);
        let bytes = text.as_bytes();
        let est_rows = (bytes.iter().filter(|&&b| b == b'\n').count() + 1).min(1_048_576);
        let first_line_end = bytes.iter().position(|&b| b == b'\n').unwrap_or(bytes.len());
        let mut est_cols = (bytes[..first_line_end]
            .iter()
            .filter(|&&b| b == b'\t')
            .count()
            + 1)
        .min(16_384);
        let mut rows = Vec::with_capacity(est_rows.min(65_536));
        let mut row: Vec<(sheetcore::model::Cell, u16)> = Vec::with_capacity(est_cols);
        let mut field = String::new();
        let mut using_buf = false;
        let mut field_start = 0usize;
        let mut quoted = false;
        let mut in_quotes = false;
        let mut total_cells = 0usize;
        let mut i = 0usize;
        macro_rules! push_cell {
            ($slice:expr, $quoted:expr) => {{
                total_cells += 1;
                if let Some(cap) = max_cells {
                    if total_cells > cap {
                        return Err(format!(
                            "剪贴板文本单元格数量超过上限（最多 {cap} 格），已中止粘贴；请分批复制"
                        ));
                    }
                    if row.len() >= 16_384 {
                        return Err("剪贴板文本超出工作表列上限，已中止粘贴".to_string());
                    }
                }
                row.push(cell_of((rows.len(), row.len()), $slice, $quoted));
            }};
        }
        macro_rules! push_row {
            () => {{
                if max_cells.is_some() && rows.len() >= 1_048_576 {
                    return Err("剪贴板文本超出工作表行上限，已中止粘贴".to_string());
                }
                est_cols = est_cols.max(row.len());
                rows.push(std::mem::replace(&mut row, Vec::with_capacity(est_cols)));
            }};
        }
        while i < bytes.len() {
            let b = bytes[i];
            if in_quotes {
                if b == b'"' {
                    if bytes.get(i + 1) == Some(&b'"') {
                        field.push('"');
                        i += 2;
                        continue;
                    }
                    in_quotes = false;
                    i += 1;
                    continue;
                }
                let start = i;
                while i < bytes.len() && bytes[i] != b'"' {
                    i += 1;
                }
                field.push_str(&text[start..i]);
                continue;
            }
            match b {
                b'"' => {
                    if !using_buf {
                        field.clear();
                        field.push_str(&text[field_start..i]);
                        using_buf = true;
                    }
                    in_quotes = true;
                    quoted = true;
                    i += 1;
                }
                b'\r' => {
                    if bytes.get(i + 1) == Some(&b'\n') {
                        let slice = if using_buf {
                            field.as_str()
                        } else {
                            &text[field_start..i]
                        };
                        push_cell!(slice, quoted);
                        if using_buf {
                            field.clear();
                            using_buf = false;
                        }
                        quoted = false;
                        push_row!();
                        i += 2;
                        field_start = i;
                    } else {
                        if !using_buf {
                            field.clear();
                            field.push_str(&text[field_start..i]);
                            using_buf = true;
                        }
                        i += 1;
                    }
                }
                b'\t' => {
                    let slice = if using_buf {
                        field.as_str()
                    } else {
                        &text[field_start..i]
                    };
                    push_cell!(slice, quoted);
                    if using_buf {
                        field.clear();
                        using_buf = false;
                    }
                    quoted = false;
                    i += 1;
                    field_start = i;
                }
                b'\n' => {
                    let slice = if using_buf {
                        field.as_str()
                    } else {
                        &text[field_start..i]
                    };
                    push_cell!(slice, quoted);
                    if using_buf {
                        field.clear();
                        using_buf = false;
                    }
                    quoted = false;
                    push_row!();
                    i += 1;
                    field_start = i;
                }
                _ => {
                    if using_buf {
                        let start = i;
                        while i < bytes.len()
                            && !matches!(bytes[i], b'"' | b'\r' | b'\t' | b'\n')
                        {
                            i += 1;
                        }
                        field.push_str(&text[start..i]);
                    } else {
                        i += 1;
                    }
                }
            }
        }
        let tail = if using_buf {
            field.as_str()
        } else {
            &text[field_start..bytes.len()]
        };
        if !tail.is_empty() || quoted || !row.is_empty() {
            push_cell!(tail, quoted);
            if max_cells.is_some() && rows.len() >= 1_048_576 {
                return Err("剪贴板文本超出工作表行上限，已中止粘贴".to_string());
            }
            rows.push(row);
        }
        let text = clip_text.finish(&rows);
        Ok(super::text::ClipTable { rows, text })
    }

    /// 判断当前内部剪贴板是否包含可直接「插入已复制/已剪切的行或列」的整行/整列快照。
    pub(crate) fn head_clip_insert_kind(
        &self,
        is_col: bool,
    ) -> Option<crate::ctx_menu_ops::HeadClipInsertKind> {
        use crate::ctx_menu_ops::HeadClipInsertKind;
        use sheetcore::sync::{MAX_COLS, MAX_ROWS};
        let clip = self.clipboard.clip.as_ref()?;
        if self.is_cross_doc_clip() {
            return None;
        }
        if let Some(current) = self.deferred_clip_current() {
            if !current {
                return None;
            }
        } else if self.clipboard_seq_changed_now(current_os_clipboard_seq()) {
            return None;
        }
        let (sr1, sc1, sr2, sc2) = clip.rect;
        let full_sheet = sr1 == 0 && sr2 >= MAX_ROWS - 1 && sc1 == 0 && sc2 >= MAX_COLS - 1;
        if full_sheet {
            return None;
        }
        if is_col {
            if sr1 == 0 && sr2 >= MAX_ROWS - 1 {
                let n = clip
                    .source_cols
                    .as_ref()
                    .map_or(sc2.saturating_sub(sc1).saturating_add(1), |v| v.len() as u32);
                if n > 0 {
                    return Some(if clip.cut {
                        HeadClipInsertKind::CutCols(n)
                    } else {
                        HeadClipInsertKind::CopiedCols(n)
                    });
                }
            }
        } else if sc1 == 0 && sc2 >= MAX_COLS - 1 {
            let n = clip
                .source_rows
                .as_ref()
                .map_or(sr2.saturating_sub(sr1).saturating_add(1), |v| v.len() as u32);
            if n > 0 {
                return Some(if clip.cut {
                    HeadClipInsertKind::CutRows(n)
                } else {
                    HeadClipInsertKind::CopiedRows(n)
                });
            }
        }
        None
    }

    /// 行号 / 列标右键「插入已复制/已剪切的行（或列）」：
    /// - 同表整行/整列剪切：复用 `move_axis_headers`（离线与协作均走原子 `AxisPermute`，单步撤销）；
    /// - 复制整行/整列或跨表剪切：离线通过 `commit_structure_tx` 原子完成「插入新行/列 + 粘贴 + 同步行高/列宽」，单步 `Ctrl+Z` 撤销。
    pub(crate) fn insert_copied_axis(&mut self, is_col: bool) {
        use sheetcore::protection::ProtOp;
        use sheetcore::structural::Structural;
        use sheetcore::sync::{MAX_COLS, MAX_ROWS};

        let Some(kind) = self.head_clip_insert_kind(is_col) else {
            self.status = if is_col {
                "剪贴板中没有可插入的整列内容".into()
            } else {
                "剪贴板中没有可插入的整行内容".into()
            };
            return;
        };
        if self.edit_blocked() {
            return;
        }
        if self.doc.calc.deps_pending {
            self.status = "大型工作簿正在后台构建依赖图，请稍候再操作".into();
            return;
        }
        if !self.finish_edit_for_selection_command() {
            return;
        }

        // Committing the editor may have changed the very cells the move
        // would clear. Resolve the source by identity before comparing it.
        if !self.refresh_cut_sheet() {
            return;
        }
        let si = self.sheet_idx;
        let intervals = crate::ctx_menu_ops::selected_axis_intervals(&self.sel_rects(), is_col);
        let target = intervals.first().map_or(
            if is_col { self.sel.1 } else { self.sel.0 },
            |&(lo, _)| lo,
        );
        let (clip_rect, clip_cut, src_sheet_opt, has_sparse_axis, count) = {
            let Some(clip) = self.clipboard.clip.as_ref() else {
                return;
            };
            if clip.cut && !self.cut_source_matches(clip) {
                self.status = "剪切源内容已变化，请重新剪切后再插入".into();
                return;
            }
            let n = match kind {
                crate::ctx_menu_ops::HeadClipInsertKind::CopiedRows(n)
                | crate::ctx_menu_ops::HeadClipInsertKind::CutRows(n)
                | crate::ctx_menu_ops::HeadClipInsertKind::CopiedCols(n)
                | crate::ctx_menu_ops::HeadClipInsertKind::CutCols(n) => n,
            };
            (
                clip.rect,
                clip.cut,
                if self.clipboard.clip_outline.values_only {
                    None
                } else {
                    clip.live_sheet_index(&self.wb)
                },
                clip.source_rows.is_some() || clip.source_cols.is_some(),
                n,
            )
        };

        // 1) 同表连续整行/整列剪切：直接走原子轴移动（离线/协作一致，单步撤销）
        if clip_cut && src_sheet_opt == Some(si) {
            if has_sparse_axis {
                // A contiguous permutation would move hidden records too.
                // An insert alone would duplicate the visible records.
                self.status = "无法在同一张表中插入不连续的剪切行或列，请先取消筛选或取消隐藏".into();
                return;
            }
            let (src_lo, src_hi) = if is_col {
                (clip_rect.1, clip_rect.3)
            } else {
                (clip_rect.0, clip_rect.2)
            };
            let n = src_hi - src_lo + 1;
            let (ins_perm, del_perm, what) = if is_col {
                (ProtOp::InsertColumns, ProtOp::DeleteColumns, "插入已剪切的列")
            } else {
                (ProtOp::InsertRows, ProtOp::DeleteRows, "插入已剪切的行")
            };
            if self.prot_denied(ins_perm, what) || self.prot_denied(del_perm, what) {
                return;
            }
            if target >= src_lo && target <= src_hi.saturating_add(1) {
                self.status = if is_col {
                    "剪切的列已在当前位置".into()
                } else {
                    "剪切的行已在当前位置".into()
                };
                return;
            }
            let moved = crate::structural_ops::move_axis_headers(self, !is_col, src_lo, n, target);
            if moved {
                self.clipboard.clip = None;
                self.clipboard.eager_cut_source = None;
                self.clipboard.clip_outline = Default::default();
                let final_lo = if target > src_lo {
                    target.saturating_sub(n)
                } else {
                    target
                };
                let final_hi = final_lo.saturating_add(n.saturating_sub(1));
                if is_col {
                    self.sel = (0, final_lo);
                    self.sel_end = (MAX_ROWS - 1, final_hi);
                } else {
                    self.sel = (final_lo, 0);
                    self.sel_end = (final_hi, MAX_COLS - 1);
                }
                self.doc.view.extra_sel.clear();
            }
            return;
        }

        // 2) 复制整行/整列（或跨表/筛选剪切）：先校验权限与协作限制
        let (ins_perm, what) = if is_col {
            (ProtOp::InsertColumns, "插入已复制的列")
        } else {
            (ProtOp::InsertRows, "插入已复制的行")
        };
        if self.prot_denied(ins_perm, what) {
            return;
        }
        if self
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet)
        {
            self.status = "工作表受保护，无法在插入的行列中写入内容".into();
            return;
        }
        if self.net.is_some() || self.doc.collab.room_lost {
            self.status =
                "当前协作会话不能原子提交插入已复制的行列，请先插入空行/空列后再粘贴".into();
            return;
        }
        let op = if is_col {
            Structural::InsertCols {
                at: target,
                n: count,
            }
        } else {
            Structural::InsertRows {
                at: target,
                n: count,
            }
        };
        if self.structural_partially_slices_pivot(si, &op) {
            self.status = "不能更改数据透视表的该部分（请整体移动或删除透视表）".into();
            return;
        }
        let target_sheet_name = self.wb.sheet(si).name.clone();
        let (cells, inputs, source_styles, style_runs, merges, axis_sizes, axis_styles, clear_source) = {
            let Some(clip) = self.clipboard.clip.as_ref() else {
                return;
            };
            let src_indices: Vec<u32> = if is_col {
                clip.source_cols
                    .clone()
                    .unwrap_or_else(|| (clip_rect.1..=clip_rect.3).collect())
            } else {
                clip.source_rows
                    .clone()
                    .unwrap_or_else(|| (clip_rect.0..=clip_rect.2).collect())
            };
            let src_indices: Vec<u32> = src_indices.into_iter().take(count as usize).collect();
            let idx_map: std::collections::HashMap<u32, u32> = src_indices
                .iter()
                .enumerate()
                .map(|(off, &src)| (src, target + off as u32))
                .collect();

            let outline = &self.clipboard.clip_outline;
            let axis = outline
                .axis
                .as_deref()
                .filter(|_| self.clipboard.clip_metadata_captured);
            if axis.is_some_and(|a| !a.can_insert(clip_cut)) {
                self.status = "数组结果不完整，请重新计算并选择完整数组后再试".into();
                return;
            }
            let inputs = if axis.is_some() {
                let Some(inputs) = sheetcore::transfer::AxisInputs::project(
                    outline.spills.as_deref(),
                    &self.clipboard.clip_dynamic,
                    src_sheet_opt,
                    si,
                    clip_cut,
                    clip_rect,
                    clip.source_rows.as_deref(),
                    clip.source_cols.as_deref(),
                    is_col,
                    target,
                ) else {
                    self.status = "无法完整插入数组，请改选连续的整行或整列".into();
                    return;
                };
                inputs
            } else {
                Default::default()
            };
            let source_styles = axis.map_or_else(
                || clip.deferred.as_ref().map_or(&self.wb.styles, |r| &r.book().styles),
                |a| &a.styles,
            ).clone();
            let mut out_cells: Vec<sheetcore::tx::StyledCellWrite> = Vec::new();
            let mut out_style_runs: Vec<(u32, u32, u32, u32, u16)> =
                Vec::new();
            let mut out_merges: Vec<(u32, u32, u32, u32)> = Vec::new();
            let mut out_sizes: Vec<(u32, f32)> = Vec::new();
            let mut out_axis_styles: Vec<(u32, u16)> = Vec::new();

            if let Some(range) = clip.deferred.as_ref() {
                let src_book = range.book();
                let src_sh = src_book.sheet(0);
                // The compact multi-area clipboard can have a smaller rect
                // than the last physical source row. Read using source bounds.
                let mut bounds = clip_rect;
                if let Some(&last) = src_indices.last() {
                    if is_col {
                        bounds.3 = last;
                    } else {
                        bounds.2 = last;
                    }
                }
                // 1) 行高/列宽与整行/整列默认样式
                for &src in &src_indices {
                    let dst = idx_map[&src];
                    if is_col {
                        let w = src_sh.cols.size(src);
                        if w > 0.0 && (w - src_sh.cols.default_size()).abs() > 0.01 {
                            out_sizes.push((dst, w));
                        }
                        if let Some(&sid) = src_sh.col_styles.get(&src)
                            && sid != 0
                        {
                            out_axis_styles.push((dst, sid));
                        }
                    } else {
                        let h = src_sh.rows.size(src);
                        if h > 0.0 && (h - src_sh.rows.default_size()).abs() > 0.01 {
                            out_sizes.push((dst, h));
                        }
                        if let Some(&sid) = src_sh.row_styles.get(&src)
                            && sid != 0
                        {
                            out_axis_styles.push((dst, sid));
                        }
                    }
                }
                // 2) 稀疏单元格与单元格级样式
                let mut cell_map: std::collections::BTreeMap<(u32, u32), sheetcore::tx::StyledCellWrite> =
                    std::collections::BTreeMap::new();
                if let Some((ur1, uc1, ur2, uc2)) = src_sh.used_bounds() {
                    let r_lo = ur1.max(clip_rect.0);
                    let r_hi = ur2.min(bounds.2);
                    let c_lo = uc1.max(clip_rect.1);
                    let c_hi = uc2.min(bounds.3);
                    if r_lo <= r_hi && c_lo <= c_hi {
                        for (cr, view) in src_sh.iter_rect_views((r_lo, c_lo, r_hi, c_hi)) {
                            let (dst_r, dst_c) = if is_col {
                                let Some(&dc) = idx_map.get(&cr.col) else { continue };
                                (cr.row, dc)
                            } else {
                                let Some(&dr) = idx_map.get(&cr.row) else { continue };
                                (dr, cr.col)
                            };
                            let mut cell = view.to_cell();
                            if cell.formula.is_some()
                                && (src_book.is_formula_hidden(0, cr.row, cr.col)
                                    || axis.is_some_and(|a| a.value_only(cr.row, cr.col)))
                            {
                                cell.formula = None;
                            }
                            if !clip_cut
                                && let Some(ref f) = cell.formula
                            {
                                let dr = i64::from(dst_r) - i64::from(cr.row);
                                let dc = i64::from(dst_c) - i64::from(cr.col);
                                if dr != 0 || dc != 0 {
                                    cell.formula = Some(
                                        sheetcore::refs::translate(f, dr, dc, &target_sheet_name)
                                            .into(),
                                    );
                                }
                            }
                            // Explicit styles are already copied in the run pass below.
                            // Don't materialize inherited defaults on every value.
                            if src_sh.explicit_style_of(cr.row, cr.col).is_none() {
                                let sid = src_sh.style_of(cr.row, cr.col);
                                let inherited = if is_col {
                                    self.wb
                                        .sheet(si)
                                        .row_styles
                                        .get(&dst_r)
                                        .or_else(|| src_sh.col_styles.get(&cr.col))
                                } else {
                                    src_sh
                                        .row_styles
                                        .get(&cr.row)
                                        .or_else(|| self.wb.sheet(si).col_styles.get(&dst_c))
                                };
                                if sid != 0 && Some(&sid) != inherited {
                                    out_style_runs.push((dst_r, dst_c, dst_r, dst_c, sid));
                                }
                            }
                            cell_map.insert(
                                (dst_r, dst_c),
                                sheetcore::tx::StyledCellWrite {
                                    row: dst_r,
                                    col: dst_c,
                                    cell: Some(cell),
                                    style: None,
                                },
                            );
                        }
                    }
                }
                // Carry explicit/uniform styles as slab-level runs (`visit_rect_style_runs`)
                // instead of decompressing millions of uniform styled cells into `cell_map`.
                let mut raw_runs: Vec<(u32, u32, u32, u16)> = Vec::new(); // (dst_col, r1, r2, sid)
                src_sh.styles.visit_rect_style_runs(bounds, |src_c, r_lo, r_hi, sid| {
                    if is_col {
                        let Some(&dc) = idx_map.get(&src_c) else {
                            return std::ops::ControlFlow::Continue(());
                        };
                        raw_runs.push((dc, r_lo, r_hi, sid));
                    } else {
                        let first = src_indices.partition_point(|&r| r < r_lo);
                        let end = src_indices.partition_point(|&r| r <= r_hi);
                        if first < end {
                            raw_runs.push((src_c, target + first as u32, target + (end-1) as u32, sid));
                        }
                    }
                    std::ops::ControlFlow::Continue(())
                });
                if !raw_runs.is_empty() {
                    raw_runs.sort_unstable_by_key(|&(col, r1, r2, sid)| (col, sid, r1, r2));
                    let mut coalesced: Vec<(u32, u32, u32, u16)> = Vec::with_capacity(raw_runs.len().min(4096));
                    for (col, r1, r2, sid) in raw_runs {
                        if let Some(last) = coalesced.last_mut()
                            && last.0 == col
                            && last.3 == sid
                            && r1 <= last.2.saturating_add(1)
                        {
                            last.2 = last.2.max(r2);
                        } else {
                            coalesced.push((col, r1, r2, sid));
                        }
                    }
                    for (col, r1, r2, sid) in coalesced {
                        out_style_runs.push((r1, col, r2, col, sid));
                    }
                }
                out_cells.extend(cell_map.into_values());
                // 3) 完整落在所选行/列内的合并单元格
                for &(a, b, c, d) in &src_sh.merges {
                    if is_col {
                        if let (Some(&nb), Some(&nd)) = (idx_map.get(&b), idx_map.get(&d))
                            && nb <= nd
                            && (nd - nb) == (d - b)
                        {
                            out_merges.push((a, nb, c, nd));
                        }
                    } else if let (Some(&na), Some(&nc)) = (idx_map.get(&a), idx_map.get(&c))
                        && na <= nc
                        && (nc - na) == (c - a)
                    {
                        out_merges.push((na, b, nc, d));
                    }
                }
            } else {
                // 常规小剪贴板回退（例如筛选后可见行 <= 1024 格）
                if let Some(src_sh) = src_sheet_opt.and_then(|idx| self.wb.sheets.get(idx)) {
                    for &src in &src_indices {
                        let dst = idx_map[&src];
                        if is_col {
                            let w = src_sh.cols.size(src);
                            if w > 0.0 && (w - src_sh.cols.default_size()).abs() > 0.01 {
                                out_sizes.push((dst, w));
                            }
                            if let Some(&sid) = axis.map_or(&src_sh.col_styles, |a| &a.cols).get(&src)
                                && sid != 0
                            {
                                out_axis_styles.push((dst, sid));
                            }
                        } else {
                            let h = src_sh.rows.size(src);
                            if h > 0.0 && (h - src_sh.rows.default_size()).abs() > 0.01 {
                                out_sizes.push((dst, h));
                            }
                            if let Some(&sid) = axis.map_or(&src_sh.row_styles, |a| &a.rows).get(&src)
                                && sid != 0
                            {
                                out_axis_styles.push((dst, sid));
                            }
                        }
                    }
                }
                for (r_off, row_vec) in clip.cells.iter().enumerate() {
                    let src_r = clip
                        .source_rows
                        .as_ref()
                        .and_then(|v| v.get(r_off).copied())
                        .unwrap_or(clip_rect.0 + r_off as u32);
                    for (c_off, (raw_cell, sid)) in row_vec.iter().enumerate() {
                        let src_c = clip
                            .source_cols
                            .as_ref()
                            .and_then(|v| v.get(c_off).copied())
                            .unwrap_or(clip_rect.1 + c_off as u32);
                        let (dst_r, dst_c) = if is_col {
                            let Some(&dc) = idx_map.get(&src_c) else { continue };
                            (src_r, dc)
                        } else {
                            let Some(&dr) = idx_map.get(&src_r) else { continue };
                            (dr, src_c)
                        };
                        let inherited =
                            axis.and_then(|a| a.rows.get(&src_r).or_else(|| a.cols.get(&src_c)));
                        let carry_style = match axis.and_then(|a| a.eager_explicit.as_ref()) {
                            Some(keys) => {
                                keys.contains(&sheetcore::CellRef::new(src_r, src_c))
                                    || (axis.is_some_and(|a| !a.rows.contains_key(&src_r))
                                        && *sid != 0)
                            }
                            None => *sid != 0 || inherited.is_some(),
                        };
                        if raw_cell.is_blank() && !carry_style {
                            continue;
                        }
                        let mut cell = raw_cell.clone();
                        if axis.is_some_and(|a| a.value_only(src_r, src_c)) {
                            cell.formula = None;
                        }
                        if !clip_cut
                            && let Some(ref f) = cell.formula
                        {
                            let dr = i64::from(dst_r) - i64::from(src_r);
                            let dc = i64::from(dst_c) - i64::from(src_c);
                            if dr != 0 || dc != 0 {
                                cell.formula = Some(
                                    sheetcore::refs::translate(f, dr, dc, &target_sheet_name).into(),
                                );
                            }
                        }
                        if carry_style {
                            out_style_runs.push((dst_r, dst_c, dst_r, dst_c, *sid));
                        }
                        if !cell.is_blank() {
                            out_cells.push(sheetcore::tx::StyledCellWrite {
                                row: dst_r,
                                col: dst_c,
                                cell: Some(cell),
                                style: None,
                            });
                        }
                    }
                }
                let resolve_row = |v: u32| -> Option<u32> {
                    match clip.source_rows.as_ref() {
                        Some(rows) => v
                            .checked_sub(clip_rect.0)
                            .and_then(|off| rows.get(off as usize).copied()),
                        None => Some(v),
                    }
                };
                let resolve_col = |v: u32| -> Option<u32> {
                    match clip.source_cols.as_ref() {
                        Some(cols) => v
                            .checked_sub(clip_rect.1)
                            .and_then(|off| cols.get(off as usize).copied()),
                        None => Some(v),
                    }
                };
                for &(a, b, c, d) in &clip.merges {
                    let (Some(pa), Some(pb), Some(pc), Some(pd)) = (
                        resolve_row(a),
                        resolve_col(b),
                        resolve_row(c),
                        resolve_col(d),
                    ) else {
                        continue;
                    };
                    if is_col {
                        if let (Some(&nb), Some(&nd)) = (idx_map.get(&pb), idx_map.get(&pd))
                            && nb <= nd
                            && (nd - nb) == (d - b)
                        {
                            out_merges.push((pa, nb, pc, nd));
                        }
                    } else if let (Some(&na), Some(&nc)) = (idx_map.get(&pa), idx_map.get(&pc))
                        && na <= nc
                        && (nc - na) == (c - a)
                    {
                        out_merges.push((na, pb, nc, pd));
                    }
                }
            }
            let clear_src = if clip_cut
                && let Some(src_si) = src_sheet_opt
                && src_si != si
            {
                Some((src_si, src_indices))
            } else {
                None
            };
            (out_cells, inputs, source_styles, out_style_runs, out_merges, out_sizes, out_axis_styles, clear_src)
        };

        let label = match kind {
            crate::ctx_menu_ops::HeadClipInsertKind::CopiedRows(n) => {
                format!("插入已复制的 {n} 行")
            }
            crate::ctx_menu_ops::HeadClipInsertKind::CutRows(n) => {
                format!("插入已剪切的 {n} 行")
            }
            crate::ctx_menu_ops::HeadClipInsertKind::CopiedCols(n) => {
                format!("插入已复制的 {n} 列")
            }
            crate::ctx_menu_ops::HeadClipInsertKind::CutCols(n) => {
                format!("插入已剪切的 {n} 列")
            }
        };
        let focus = if is_col {
            (si, 0, target)
        } else {
            (si, target, 0)
        };
        let intent = sheetcore::tx::TxIntent::InsertCopiedAxis(Box::new(
            sheetcore::tx::InsertCopiedAxisIntent {
                sheet: si,
                is_col,
                target,
                count,
                cells,
                inputs,
                source_styles,
                style_runs,
                merges,
                axis_sizes,
                axis_styles,
                clear_source,
            },
        ));
        if let sheetcore::tx::TxIntent::InsertCopiedAxis(axis) = &intent
            && axis.clear_source.is_some()
            && !self.preflight_formula_observers(&label, |wb| axis.observer_cells(wb))
        {
            return;
        }
        if let Err(err) = self.execute_local_tx(intent, Some(label.clone()), focus) {
            self.status = err.message().into();
            return;
        }
        if is_col {
            self.sel = (0, target);
            self.sel_end = (MAX_ROWS - 1, target + count - 1);
        } else {
            self.sel = (target, 0);
            self.sel_end = (target + count - 1, MAX_COLS - 1);
        }
        self.doc.view.extra_sel.clear();
        if clip_cut {
            self.clipboard.clip = None;
            self.clipboard.eager_cut_source = None;
            self.clipboard.clip_outline = Default::default();
        }
        self.editor.last_paste = None;
        self.status = if !clip_cut
            && self.clipboard.clip_metadata_captured
            && self
                .clipboard
                .clip_outline
                .axis
                .as_deref()
                .is_some_and(|a| a.partial_copy())
        {
            format!("已{label}，不完整的数组仅保留选中的数值（可 Ctrl+Z 撤销）")
        } else {
            format!("已{label}（可 Ctrl+Z 撤销）")
        };
    }
}

#[cfg(test)]
mod tsv_tests {
    use super::*;
    use sheetcore::model::Value;

    #[test]
    fn parse_tsv_handles_crlf_quotes_newlines_formulas_and_leading_zeros() {
        let input = "00123\t=SUM(A1:A2)\t\"line1\n\"\"quoted\"\"\"\r\n42\t中文\t\r\n";
        let rows = SheetApp::parse_clip_text(input, Default::default()).rows;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].len(), 3);
        assert_eq!(rows[0][0].0.value, Value::Text("00123".into()));
        assert_eq!(rows[0][1].0.formula.as_deref(), Some("=SUM(A1:A2)"));
        assert_eq!(rows[0][2].0.value, Value::Text("line1\n\"quoted\"".into()));
        assert_eq!(rows[1].len(), 3);
        assert_eq!(rows[1][0].0.value, Value::Number(42.0));
        assert_eq!(rows[1][1].0.value, Value::Text("中文".into()));
        assert_eq!(rows[1][2].0.value, Value::Empty);
    }
}
