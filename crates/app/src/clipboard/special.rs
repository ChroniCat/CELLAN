//! Paste Special options, source-coordinate translation and undo.

use crate::{SheetApp, office_clipboard};
use eframe::egui;
use sheetcore::transfer::{
    CellTransferPlan, CellTransferPolicy, SourceAxis, TilingOutcome, TransferExecutionStrategy,
    TransferOpKind, resolve_tiling,
};

impl SheetApp {
    /// Paste Special keeps physical coordinates through tiling and transpose.
    /// Captured comments are sorted by compact row and column; the copied
    /// axes are monotonically increasing, including filtered and multi-area copies.
    fn special_comment_pair(
        &self, source: Option<usize>, sr: u32, sc: u32,
    ) -> (Option<&sheetcore::notes::Note>, Option<&sheetcore::notes::ThreadedComment>) {
        fn lookup<'a, T>(
            items: &'a [(u32, u32, T)], clip: &super::Clip, key: (u32, u32),
        ) -> Option<&'a T> {
            let i = items.binary_search_by_key(&key, |(r, c, _)| {
                (clip.source_row(*r as usize), clip.source_col(*c as usize))
            }).ok()?;
            Some(&items[i].2)
        }
        if self.clipboard.clip_metadata_captured
            && let Some(clip) = self.clipboard.clip.as_ref().filter(|c| !c.cut)
        {
            return (
                lookup(&self.clipboard.clip_notes, clip, (sr, sc)),
                lookup(&self.clipboard.clip_threads, clip, (sr, sc)),
            );
        }
        let Some(sh) = source.and_then(|si| self.wb.sheets.get(si)) else {
            return (None, None);
        };
        let key = sheetcore::CellRef::new(sr, sc);
        (sh.notes.get(&key), sh.threads.get(&key))
    }

    // Cross-workbook eager cell pastes need external formats to avoid leaking
    // raw style IDs. Comment-only transfers use the captured metadata alone.
    fn eager_comment_snapshot(&self) -> bool {
        TransferOpKind::from_paste_special_kind(self.dialogs.cell_sheet.ps_kind)
            == Some(TransferOpKind::PasteComments)
            && self.eager_paste_needs_external_data()
            && self.clipboard.clip.as_ref().is_some_and(|c| !c.cut)
            && self.clipboard.clip_metadata_captured
            && self.clipboard.clip_stamp.is_some()
    }

    fn current_comment_snapshot(&self, text: Option<&str>) -> bool {
        if !self.eager_comment_snapshot() {
            return false;
        }
        let seq = super::current_os_clipboard_seq();
        !self.clipboard_seq_changed_now(seq)
            && match text {
                Some(text) => self.clipboard.clip_stamp.as_ref()
                    .is_some_and(|stamp| super::copied_text_matches(stamp, text)),
                None => self.clipboard.clip_seq.is_some_and(|saved| Some(saved) == seq),
            }
    }

    /// 选择性粘贴对话框
    pub(crate) fn paste_special_dialog(&mut self, ctx: &egui::Context) {
        self.draw_paste_special_wps(ctx);
    }

    pub(super) fn xmlss_values_only_for_policy(policy: &CellTransferPolicy) -> bool {
        policy.evaluates_formulas_to_values() && !policy.writes_styles()
    }

    /// 执行选择性粘贴：内部剪贴板优先，其次系统剪贴板（富格式 XMLSS/HTML 优先于纯文本）
    fn paste_special_ready(&mut self) -> bool {
        if !self.finish_edit_for_selection_command() {
            return false;
        }
        let reads_values = TransferOpKind::from_paste_special_kind(self.dialogs.cell_sheet.ps_kind)
            .is_some_and(|op| {
                let policy = CellTransferPolicy::for_op(op);
                policy.evaluates_formulas_to_values()
                    || (self.dialogs.cell_sheet.ps_op != 0 && policy.writes_cells())
            });
        !reads_values || self.clipboard_values_ready()
    }

    pub(crate) fn paste_special_apply(&mut self, ctx: &egui::Context) {
        if !self.paste_special_ready() {
            return;
        }
        let seq_now = super::current_os_clipboard_seq();
        let unchanged = self.deferred_clip_current() == Some(true)
            || self.current_comment_snapshot(None)
            || (!self.eager_paste_needs_external_data()
                && self.clipboard.clip.is_some()
                && self.clipboard.clip_stamp.is_some()
                && self.clipboard.clip_seq.is_some_and(|saved| seq_now == Some(saved)));
        if unchanged {
            self.paste_special_apply_impl(ctx, None, None, true);
            return;
        }
        let options = self.paste_special_options();
        if self.paste_waits_for_clipboard(|| super::foreign::PasteCommand::Special(options)) {
            return;
        }
        if !super::foreign::readable() {
            let ext_text = self.system_paste_text();
            self.paste_special_apply_impl(ctx, ext_text, None, true);
            return;
        }
        // When `clip_seq` is unavailable (`None`) and no native delayed owner exists, passing
        // `ext_text = None` into `internal_clip_for(None, true)` would wrongly treat a stale
        // internal clip as current. Verify bounded OS clipboard text first before falling back.
        let needs_stamp_verify = self.clipboard.clip.is_some()
            && self.deferred_clip_current().is_none()
            && (!self.eager_paste_needs_external_data() || self.eager_comment_snapshot())
            && !self.clipboard_seq_changed_now(seq_now);
        if !needs_stamp_verify {
            self.paste_special_apply_impl(ctx, None, None, true);
            return;
        }
        let mut force_external = false;
        let ext_text = match office_clipboard::read_raw_unicode_text_checked(
            super::paste::MAX_TSV_INPUT_BYTES,
        ) {
            Some(office_clipboard::RawTextRead::TooLarge { .. }) => {
                force_external = true;
                None
            }
            Some(office_clipboard::RawTextRead::Utf16(words)) => {
                if self.eager_comment_snapshot()
                    && self.clipboard.clip_stamp.as_ref()
                        .is_some_and(|stamp| super::utf16_matches_copied_text(stamp, &words))
                {
                    self.clipboard.clip_stamp.clone()
                } else if self.internal_clip_matches_utf16(&words) {
                    None
                } else {
                    force_external = true;
                    if words.len().saturating_mul(2) <= super::paste::BG_TSV_PARSE_THRESHOLD_BYTES {
                        let decoded = String::from_utf16_lossy(&words);
                        (!decoded.is_empty()).then_some(decoded)
                    } else {
                        None
                    }
                }
            }
            None => {
                if office_clipboard::has_rich_table_format() {
                    force_external = true;
                    None
                } else {
                    let sys = super::read_system_clip();
                    (!sys.text.is_empty()).then_some(sys.text)
                }
            }
        };
        if force_external {
            self.clipboard.bg_paste = Some(super::BackgroundPaste::force_external(self));
        }
        self.paste_special_apply_impl(ctx, ext_text, None, true);
        let _ = super::BackgroundPaste::take_force_external(&mut self.clipboard.bg_paste);
    }


    /// text 是系统剪贴板文本；None/空 表示没有可粘贴的外部文本。
    #[cfg(test)]
    pub(crate) fn paste_special_apply_text(&mut self, ctx: &egui::Context, ext_text: Option<String>) {
        self.paste_special_apply_impl(ctx, ext_text, None, false);
    }

    #[cfg(test)]
    pub(crate) fn paste_special_apply_rich(
        &mut self,
        ctx: &egui::Context,
        ext_text: Option<String>,
        ext_rich: Option<office_clipboard::RichClipboard>,
    ) {
        self.paste_special_apply_impl(ctx, ext_text, ext_rich, false);
    }

    fn paste_special_options(&self) -> super::sparse::PasteSpecialBgConfig {
        let chosen = &self.dialogs.cell_sheet;
        super::sparse::PasteSpecialBgConfig {
            ps_kind: chosen.ps_kind,
            ps_op: chosen.ps_op,
            ps_transpose: chosen.ps_transpose,
            ps_skip_blanks: chosen.ps_skip_blanks,
        }
    }

    fn set_paste_special_options(&mut self, options: super::sparse::PasteSpecialBgConfig) {
        let chosen = &mut self.dialogs.cell_sheet;
        chosen.ps_kind = options.ps_kind;
        chosen.ps_op = options.ps_op;
        chosen.ps_transpose = options.ps_transpose;
        chosen.ps_skip_blanks = options.ps_skip_blanks;
    }

    /// Runs `paste` with the options it was asked for, whatever the dialog shows by now.
    pub(super) fn with_paste_special_options(
        &mut self,
        options: super::sparse::PasteSpecialBgConfig,
        paste: impl FnOnce(&mut Self),
    ) {
        let shown = self.paste_special_options();
        self.set_paste_special_options(options);
        paste(self);
        self.set_paste_special_options(shown);
    }

    pub(super) fn apply_paste_special_bg_payload(
        &mut self,
        cfg: super::sparse::PasteSpecialBgConfig,
        payload: super::sparse::BackgroundPastePayload,
    ) -> bool {
        let undo_before = self.undo.top_undo_id();
        let dummy_ctx = egui::Context::default();
        self.with_paste_special_options(cfg, |app| match payload {
            super::sparse::BackgroundPastePayload::Xmlss(sparse) => {
                app.paste_special_apply_impl(
                    &dummy_ctx,
                    None,
                    Some(office_clipboard::RichClipboard::Sparse(sparse)),
                    false,
                );
            }
            super::sparse::BackgroundPastePayload::Html(block) => {
                app.paste_special_apply_impl(
                    &dummy_ctx,
                    None,
                    Some(office_clipboard::RichClipboard::Block(block)),
                    false,
                );
            }
            super::sparse::BackgroundPastePayload::HtmlTruncated(limit) => {
                app.report_html_clipboard_limit(limit);
            }
            super::sparse::BackgroundPastePayload::Tsv(table)
            | super::sparse::BackgroundPastePayload::Landed(table, _) => {
                app.clipboard.bg_paste = Some(super::BackgroundPaste::ready_tsv(app, table, None));
                app.paste_special_apply_impl(&dummy_ctx, None, None, false);
                let _ = super::BackgroundPaste::take_ready_tsv(&mut app.clipboard.bg_paste);
            }
        });
        self.undo.top_undo_id() != undo_before
    }

    fn paste_special_apply_impl(
        &mut self,
        _ctx: &egui::Context,
        ext_text: Option<String>,
        ext_rich: Option<office_clipboard::RichClipboard>,
        allow_os_rich: bool,
    ) {
        if !self.paste_special_ready() {
            return;
        }
        let pre_parsed_tsv = super::BackgroundPaste::take_ready_tsv(&mut self.clipboard.bg_paste)
            .map(|(table, _)| table);
        let force_external = super::BackgroundPaste::take_force_external(&mut self.clipboard.bg_paste);
        let allow_bg = pre_parsed_tsv.is_none() && ext_rich.is_none();
        let op = TransferOpKind::from_paste_special_kind(self.dialogs.cell_sheet.ps_kind);
        let ps_op = self.dialogs.cell_sheet.ps_op;
        let arithmetic = ps_op != 0 && op.is_some_and(|op| CellTransferPolicy::for_op(op).writes_cells());
        // A skipped operand can still transfer just its format. Defer cell locks
        // to the content and format coordinates of the actual transfer below.
        if arithmetic || matches!(self.dialogs.cell_sheet.ps_kind, 3 | 5) {
            if self.edit_blocked_non_lock() {
                return;
            }
        } else if self.edit_blocked() {
            return;
        }
        let (r0, c0) = self.sel;
        let target_sheet_name = self.wb.sheet(self.sheet_idx).name.clone();

        // 内部剪贴板：matrix 是要粘贴的格子，coords 记录每格在源表里的绝对坐标。
        // 外部文本没有源坐标，公式只能按原文粘贴（不偏移）。
        // 关键：内部 Clip 不能遮盖后复制到系统剪贴板的新内容——与普通粘贴同一判定。
        let use_internal = !force_external
            && pre_parsed_tsv.is_none()
            && ext_rich.is_none()
            && (self.paste_matrix_for(ext_text.as_deref(), true).is_some()
                || self.current_comment_snapshot(ext_text.as_deref()));
        if use_internal && !self.refresh_cut_sheet() { return; }
        let internal = self.clipboard.clip.as_ref().filter(|_| use_internal);
        let Some(op) = op else {
            let Some(clip) = internal.filter(|_| !self.clipboard.clip_outline.values_only) else {
                self.status = "剪贴板不含源列宽信息".into();
                return;
            };
            if !self.doc.view.extra_sel.is_empty() && clip.cut {
                self.status = crate::i18n::pick(
                    "剪切内容不支持粘贴到多个不连续区域",
                    "Cut cells cannot be pasted into multiple non-contiguous selections",
                )
                .into();
                return;
            }
            let (first_row, first_col, last_row, last_col) = clip.rect;
            let source = if let Some(range) = &clip.deferred { range.book().sheet(0) }
                else if let Some(sh) = self.wb.sheets.get(clip.sheet) { sh }
                else { self.status = "找不到复制列宽的工作表".into(); return };
            let height = clip.source_rows.as_ref().map_or(last_row - first_row + 1, |rows| rows.len() as u32);
            let width = if self.dialogs.cell_sheet.ps_transpose {
                height
            } else {
                clip.source_cols
                    .as_ref()
                    .map_or(last_col - first_col + 1, |cols| cols.len() as u32)
            };
            if !self.doc.view.extra_sel.is_empty() {
                if width == 0 || width > sheetcore::sync::MAX_COLS {
                    self.status = "选择性粘贴超出工作表行列边界".into();
                    return;
                }
                let widths: Vec<f32> = (0..width)
                    .map(|j| {
                        source.cols.size(if self.dialogs.cell_sheet.ps_transpose {
                            clip.source_col(0)
                        } else {
                            clip.source_col(j as usize)
                        })
                    })
                    .collect();
                let _ = self.paste_multi_selection_col_widths(&widths);
                return;
            }
            let si = self.sheet_idx;
            let Some(mapped_cols) =
                sheetcore::transfer::MappedCols::from_sheet_anchor_visible(self.wb.sheet(si), c0, width)
            else {
                self.status = "选择性粘贴超出工作表行列边界".into();
                return;
            };
            // Paste Widths changes the entire columns, independent of selected row
            // count. Check column-format permission and all leases on these columns.
            let widths: Vec<_> = (0..width)
                .map(|j| {
                    source.cols.size(if self.dialogs.cell_sheet.ps_transpose {
                        clip.source_col(0)
                    } else {
                        clip.source_col(j as usize)
                    })
                })
                .collect();
            for run in mapped_cols.runs() {
                if !self.preflight_paste_widths(run.phys_start, run.len()) {
                    return;
                }
            }
            let target_cols: Vec<u32> = (0..width).map(|j| mapped_cols.at(j)).collect();
            let was_shared_only = self.only_shared_cell_edits();
            let layout_ok_before = {
                let sh = self.wb.sheet(si);
                !sh.layout_dirty || self.sheet_layout_is_synced(sh)
            };
            let sh = self.wb.sheet_mut(si);
            let prior_revision = sh.cols.revision();
            let before_widths: Vec<(u32, Option<f32>, Option<f32>)> = target_cols
                .iter()
                .zip(&widths)
                .map(|(&col, &w)| {
                    let old = sh.cols.size(col);
                    (col, Some(old), Some(w))
                })
                .collect();
            let sync_widths: Vec<(u32, f32)> = target_cols
                .iter()
                .zip(&widths)
                .map(|(&col, &w)| (col, w))
                .collect();
            sh.cols.set_many(target_cols.iter().copied().zip(widths));
            if prior_revision != sh.cols.revision() {
                sh.layout_dirty = true;
                if self.net.is_some() {
                    let synced = self.send_ordered_sheet_meta(si, sheetcore::sync::SheetMetaKind::ColWidths(sync_widths));
                    self.mark_sheet_layout_synced(si, synced && layout_ok_before);
                }
                let changed_cols: Vec<u32> = before_widths
                    .iter()
                    .filter(|&&(_, b, a)| b != a)
                    .map(|&(col, _, _)| col)
                    .collect();
                self.commit_meta_tx(
                    "粘贴列宽",
                    (si, r0, c0),
                    sheetcore::undo::MetaEdit {
                        sheet: si,
                        col_widths: before_widths,
                        ..Default::default()
                    },
                    sheetcore::tx::RecalcScope::None,
                    false,
                    Vec::new(),
                );
                if was_shared_only && self.is_delegated_collab_client() {
                    self.doc.collab.shared_cell_generation = Some((self.doc_uid, self.doc_gen));
                }
                if !changed_cols.is_empty() {
                    let _ = self.sync_wrap_rows_for_cols(&changed_cols, None, self.undo.top_undo_id());
                }
            }
            self.editor.last_paste = None;
            self.status = format!("已粘贴 {width} 列宽");
            return;
        };
        let op = if use_internal && self.clipboard.clip_outline.values_only {
            if !CellTransferPolicy::for_op(op).writes_cells() {
                self.status = "仅复制了数值，没有可粘贴的格式、批注或数据验证".into();
                return;
            }
            TransferOpKind::PasteValues
        } else {
            op
        };
        let policy = CellTransferPolicy::for_op(op);
        if use_internal && policy.writes_cells() && !policy.evaluates_formulas_to_values()
            && let Some(reason) = self.computed_image_conflict() {
            self.status = reason.into();
            return;
        }
        if let Some(clip) = internal {
            if !self.doc.view.extra_sel.is_empty() && clip.cut {
                self.status = crate::i18n::pick(
                    "剪切内容不支持粘贴到多个不连续区域",
                    "Cut cells cannot be pasted into multiple non-contiguous selections",
                )
                .into();
                return;
            }
            if policy.op == TransferOpKind::PasteAll
                && self.clipboard.clip_outline.native.is_some()
                && (clip.cut || arithmetic || !self.clipboard.clip_metadata_captured)
            {
                self.status = crate::i18n::pick(
                    "含单元格图片的全部粘贴仅支持复制且不做运算，请重新复制后再试。源和目标均未更改。",
                    "Copy the cells with pictures again and use Paste All without arithmetic. No cells changed.",
                )
                .into();
                return;
            }
            let clip_h = clip
                .source_rows
                .as_ref()
                .map_or_else(|| u64::from(clip.rect.2 - clip.rect.0 + 1), |v| v.len() as u64);
            let clip_w = clip
                .source_cols
                .as_ref()
                .map_or_else(|| u64::from(clip.rect.3 - clip.rect.1 + 1), |v| v.len() as u64);
            let clip_area = clip_h.saturating_mul(clip_w);
            let plain_streaming_ok = self.dialogs.cell_sheet.ps_op == 0
                && !self.dialogs.cell_sheet.ps_transpose
                && !self.dialogs.cell_sheet.ps_skip_blanks;
            if office_clipboard::delayed::is_full_columns(clip.rect) {
                if !self.doc.view.extra_sel.is_empty() {
                    self.status = crate::i18n::pick(
                        "整列不支持粘贴到多个不连续区域，请先选中具体数据区域后再复制",
                        "Whole columns cannot be pasted into multiple non-contiguous selections",
                    )
                    .into();
                    return;
                }
                if clip.source_rows.is_none() && !self.wb.sheet(self.sheet_idx).hidden_rows.is_empty() {
                    self.status = crate::i18n::pick(
                        "目标工作表存在筛选隐藏行，不支持整列粘贴，请取消筛选或复制具体数据区域",
                        "Cannot paste whole columns onto a sheet with filter-hidden rows; clear the filter or copy a bounded range",
                    )
                    .into();
                    return;
                }
                if plain_streaming_ok
                    && matches!(policy.op, TransferOpKind::PasteAll | TransferOpKind::PasteValues)
                {
                    self.clip_paste(policy.op == TransferOpKind::PasteValues, ext_text);
                } else if plain_streaming_ok
                    && clip.deferred.is_some()
                    && clip.source_cols.is_none()
                    && !clip.cut
                    && matches!(
                        policy.op,
                        TransferOpKind::PasteFormulas | TransferOpKind::PasteFormats
                    )
                {
                    self.paste_deferred_sparse_for_op(policy.op);
                } else {
                    self.status = "整列支持普通粘贴和粘贴数值，其他选项请先选中数据区域".into();
                }
                return;
            }
            // Check clip dimensions BEFORE materializing `clip.cells()` so a filtered Ctrl+A
            // or wide-row copy (>500k cells) never OOMs allocating a dense matrix.
            if clip_area > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
                if !self.doc.view.extra_sel.is_empty() {
                    self.status = "选择性粘贴范围过大（单次最多支持 50 万个单元格）".into();
                    return;
                }
                if plain_streaming_ok
                    && clip.deferred.is_some()
                    && clip.source_cols.is_none()
                    && !clip.cut
                    && matches!(
                        policy.op,
                        TransferOpKind::PasteAll
                            | TransferOpKind::PasteValues
                            | TransferOpKind::PasteFormulas
                            | TransferOpKind::PasteFormats
                    )
                {
                    self.paste_deferred_sparse_for_op(policy.op);
                } else {
                    self.status = "选择性粘贴范围过大（单次最多支持 50 万个单元格）".into();
                }
                return;
            }
            if self.doc.view.extra_sel.is_empty()
                && self.dialogs.cell_sheet.ps_kind == 0
                && plain_streaming_ok
                && !clip.cut
                && clip_h > 0
                && clip_w > 0
                // A single cell goes into the anchor of a merge without splitting it.
                && !((clip_h, clip_w) == (1, 1) && {
                    let (r1, c1, r2, c2) = self.sel_rect();
                    !self.wb.sheet(self.sheet_idx).merges.overlapping_rect(r1, c1, r2, c2).is_empty()
                })
            {
                if matches!(
                    resolve_tiling(
                        self.wb.sheet(self.sheet_idx),
                        clip_h as u32,
                        clip_w as u32,
                        self.sel_rect(),
                        self.sel,
                        true,
                        sheetcore::undo::MAX_DENSE_RECT_KEYS,
                    ),
                    TilingOutcome::OversizedTiled { .. }
                ) {
                    self.status = "选择性粘贴范围过大（单次最多支持 50 万个单元格）".into();
                    return;
                }
                let paste_text = self.internal_clip_stamp_for_paste();
                self.clip_paste(false, paste_text);
                return;
            }
        }
        let src_sheet_idx = internal
            .filter(|_| !self.clipboard.clip_outline.values_only)
            .and_then(|clip| clip.live_sheet_index(&self.wb));
        let src_rows_axis = internal.map(|clip| {
            SourceAxis::from_bounds_and_explicit(clip.rect.0, clip.rect.2, clip.source_rows.as_deref())
        });
        let src_cols_axis = internal.map(|clip| {
            SourceAxis::from_bounds_and_explicit(clip.rect.1, clip.rect.3, clip.source_cols.as_deref())
        });
        let deferred_remap = if self.is_cross_doc_clip() {
            internal.and_then(|clip| clip.deferred.clone())
        } else {
            None
        };
        let mut src_sheet_name: Option<String> = None;
        // Imported style IDs stay private until the entire paste passes preflight.
        let mut paste_styles = self.wb.styles.clone();
        let mut xmlss_formulas = false;
        let date_system = self.wb.date_system;
        let mut clip_text = super::text::ClipText::default();
        let ps_cfg = self.paste_special_options();
        let (mut matrix, mut coords) = if let Some(clip) = internal {
            src_sheet_name = clip.deferred.as_ref().map(|range| range.book().sheet(0).name.clone())
                .or_else(|| src_sheet_idx.and_then(|si| self.wb.sheets.get(si)).map(|sh| sh.name.clone()));
            let mut coords: Vec<Vec<(u32, u32)>> = Vec::new();
            for (i, row) in clip.cells().iter().enumerate() {
                coords.push(
                    (0..row.len())
                        .map(|j| (clip.source_row(i), clip.source_col(j)))
                        .collect(),
                );
            }
            (clip.cells().to_vec(), Some(coords))
        } else if let Some(table) = pre_parsed_tsv {
            clip_text = table.text;
            (table.rows, None)
        } else {
            let mut resolved_rich = ext_rich;
            if resolved_rich.is_none()
                && allow_os_rich
                && super::foreign::readable()
                && office_clipboard::has_rich_table_format()
            {
                let mut skip_html = false;
                if office_clipboard::has_xml_spreadsheet() {
                    if let Some(raw) = office_clipboard::read_raw_xmlss() {
                        let xmlss_values_only = Self::xmlss_values_only_for_policy(&policy);
                        if allow_bg && raw.len() > super::paste::BG_XMLSS_PARSE_THRESHOLD_BYTES {
                            let mb = raw.len() as f64 / (1024.0 * 1024.0);
                            let tx = self.begin_background_paste_payload(xmlss_values_only, Some(ps_cfg));
                            self.status = format!("正在后台解析选择性粘贴数据（{mb:.1} MB）…");
                            crate::bg_gate::spawn_named("cellan-clipboard-special", move || {
                                let res = match office_clipboard::parse_raw_xmlss_checked(&raw, xmlss_values_only) {
                                    office_clipboard::XmlssRawParse::Sparse(sparse) => {
                                        Ok(super::sparse::BackgroundPastePayload::Xmlss(sparse))
                                    }
                                    office_clipboard::XmlssRawParse::Block(block) => {
                                        Ok(super::sparse::BackgroundPastePayload::Html(block))
                                    }
                                    _ => Err("无法解析剪贴板中的表格数据".to_string()),
                                };
                                let _ = tx.send(res);
                            });
                            return;
                        }
                        match office_clipboard::parse_raw_xmlss_checked(&raw, xmlss_values_only) {
                            office_clipboard::XmlssRawParse::Sparse(sparse) => {
                                resolved_rich = Some(office_clipboard::RichClipboard::Sparse(sparse));
                            }
                            office_clipboard::XmlssRawParse::Block(block) => {
                                resolved_rich = Some(office_clipboard::RichClipboard::Block(block));
                            }
                            office_clipboard::XmlssRawParse::ExplicitEmptyTable => {
                                skip_html = true;
                            }
                            office_clipboard::XmlssRawParse::NoTable => {}
                        }
                    }
                }
                if resolved_rich.is_none() && !skip_html && office_clipboard::has_html_format() {
                    match office_clipboard::read_raw_html_checked() {
                        Some(office_clipboard::RawHtmlRead::TooLarge(limit)) => {
                            self.report_html_clipboard_limit(limit);
                            return;
                        }
                        Some(office_clipboard::RawHtmlRead::Bytes(raw)) => {
                            if allow_bg && raw.len() > super::paste::BG_HTML_PARSE_THRESHOLD_BYTES {
                                let mb = raw.len() as f64 / (1024.0 * 1024.0);
                                let tx = self.begin_background_paste_payload(
                                    policy.evaluates_formulas_to_values(),
                                    Some(ps_cfg),
                                );
                                self.status = format!("正在后台解析选择性粘贴 HTML（{mb:.1} MB）…");
                                let fallback_text = ext_text;
                                crate::bg_gate::spawn_named("cellan-clipboard-special", move || {
                                    let res = match office_clipboard::parse_raw_html_checked(&raw) {
                                        Some(Ok(block)) => {
                                            Ok(super::sparse::BackgroundPastePayload::Html(block))
                                        }
                                        Some(Err(limit)) => Ok(
                                            super::sparse::BackgroundPastePayload::HtmlTruncated(
                                                limit,
                                            ),
                                        ),
                                        None => {
                                            if let Some(t) = fallback_text.filter(|s| !s.is_empty()) {
                                                Self::parse_tsv_checked(
                                                    &t,
                                                    date_system,
                                                    super::paste::MAX_TSV_INPUT_BYTES,
                                                    sheetcore::undo::MAX_DENSE_RECT_KEYS,
                                                )
                                                .map(super::sparse::BackgroundPastePayload::Tsv)
                                            } else {
                                                #[cfg(not(test))]
                                                {
                                                    match office_clipboard::read_raw_unicode_text_checked(
                                                        super::paste::MAX_TSV_INPUT_BYTES,
                                                    ) {
                                                        Some(office_clipboard::RawTextRead::TooLarge {
                                                            actual_bytes,
                                                            limit_bytes,
                                                        }) => Err(super::paste::format_tsv_size_limit_msg(
                                                            actual_bytes,
                                                            limit_bytes,
                                                        )),
                                                        Some(office_clipboard::RawTextRead::Utf16(words)) => {
                                                            let decoded = String::from_utf16_lossy(&words);
                                                            if decoded.is_empty() {
                                                                Err("剪贴板是空的".to_string())
                                                            } else {
                                                                Self::parse_tsv_checked(
                                                                    &decoded,
                                                                    date_system,
                                                                    super::paste::MAX_TSV_INPUT_BYTES,
                                                                    sheetcore::undo::MAX_DENSE_RECT_KEYS,
                                                                )
                                                                .map(super::sparse::BackgroundPastePayload::Tsv)
                                                            }
                                                        }
                                                        None => Err("剪贴板是空的".to_string()),
                                                    }
                                                }
                                                #[cfg(test)]
                                                {
                                                    Err("剪贴板是空的".to_string())
                                                }
                                            }
                                        }
                                    };
                                    let _ = tx.send(res);
                                });
                                return;
                            }
                            match office_clipboard::parse_raw_html_checked(&raw) {
                                Some(Ok(block)) => {
                                    resolved_rich = Some(office_clipboard::RichClipboard::Block(block));
                                }
                                Some(Err(limit)) => {
                                    resolved_rich = Some(office_clipboard::RichClipboard::HtmlTruncated(limit));
                                }
                                None => {}
                            }
                        }
                        None => {}
                    }
                }
            }
            if let Some(rich) = resolved_rich {
                xmlss_formulas = matches!(rich, office_clipboard::RichClipboard::Sparse(_));
                let Some(table) = self.materialize_rich_clipboard_matrix(rich, &mut paste_styles) else {
                    return;
                };
                clip_text = table.text;
                (table.rows, None)
            } else {
                let text = if let Some(t) = ext_text.filter(|s| !s.is_empty()) {
                    t
                } else if allow_os_rich && super::foreign::readable() {
                    match office_clipboard::read_raw_unicode_text_checked(
                        super::paste::MAX_TSV_INPUT_BYTES,
                    ) {
                        Some(office_clipboard::RawTextRead::TooLarge {
                            actual_bytes,
                            limit_bytes,
                        }) => {
                            self.status =
                                super::paste::format_tsv_size_limit_msg(actual_bytes, limit_bytes);
                            return;
                        }
                        Some(office_clipboard::RawTextRead::Utf16(words)) => {
                            let approx_bytes = words.len().saturating_mul(2);
                            if allow_bg && approx_bytes > super::paste::BG_TSV_PARSE_THRESHOLD_BYTES {
                                let mb = approx_bytes as f64 / (1024.0 * 1024.0);
                                let tx = self.begin_background_paste_payload(
                                    policy.evaluates_formulas_to_values(),
                                    Some(ps_cfg),
                                );
                                self.status = format!("正在后台解析选择性粘贴文本（{mb:.1} MB）…");
                                crate::bg_gate::spawn_named("cellan-clipboard-special", move || {
                                    let decoded = String::from_utf16_lossy(&words);
                                    let res = Self::parse_tsv_checked(
                                        &decoded,
                                        date_system,
                                        super::paste::MAX_TSV_INPUT_BYTES,
                                        sheetcore::undo::MAX_DENSE_RECT_KEYS,
                                    )
                                    .map(super::sparse::BackgroundPastePayload::Tsv);
                                    let _ = tx.send(res);
                                });
                                return;
                            }
                            String::from_utf16_lossy(&words)
                        }
                        None => super::read_system_clip().text,
                    }
                } else {
                    String::new()
                };
                if text.is_empty() {
                    self.status = "剪贴板是空的".into();
                    return;
                }
                if text.len() > super::paste::MAX_TSV_INPUT_BYTES {
                    self.status = super::paste::format_tsv_size_limit_msg(
                        text.len(),
                        super::paste::MAX_TSV_INPUT_BYTES,
                    );
                    return;
                }
                if allow_bg && text.len() > super::paste::BG_TSV_PARSE_THRESHOLD_BYTES {
                    let mb = text.len() as f64 / (1024.0 * 1024.0);
                    let tx = self.begin_background_paste_payload(
                        policy.evaluates_formulas_to_values(),
                        Some(ps_cfg),
                    );
                    self.status = format!("正在后台解析选择性粘贴文本（{mb:.1} MB）…");
                    crate::bg_gate::spawn_named("cellan-clipboard-special", move || {
                        let res = Self::parse_tsv_checked(
                            &text,
                            date_system,
                            super::paste::MAX_TSV_INPUT_BYTES,
                            sheetcore::undo::MAX_DENSE_RECT_KEYS,
                        )
                        .map(super::sparse::BackgroundPastePayload::Tsv);
                        let _ = tx.send(res);
                    });
                    return;
                }
                match Self::parse_tsv_checked(
                    &text,
                    date_system,
                    super::paste::MAX_TSV_INPUT_BYTES,
                    sheetcore::undo::MAX_DENSE_RECT_KEYS,
                ) {
                    Ok(table) => {
                        clip_text = table.text;
                        (table.rows, None)
                    }
                    Err(msg) => {
                        self.status = msg;
                        return;
                    }
                }
            }
        };
        if matrix.is_empty() {
            self.status = "剪贴板是空的".into();
            return;
        }
        self.lock_clip_text_formats(&mut clip_text);
        let init_h = matrix.len() as u64;
        let init_w = matrix.iter().map(|r| r.len()).max().unwrap_or(0) as u64;
        let declarations = super::PasteDeclarations::new(self, use_internal, (init_h as u32, init_w as u32));
        if init_h * init_w > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
            self.status = "选择性粘贴范围过大（单次最多支持 50 万个单元格）".into();
            return;
        }
        if let Some(range) = deferred_remap.as_ref() {
            Self::remap_deferred_matrix_styles(&mut paste_styles, &mut matrix, range);
        }
        if self.dialogs.cell_sheet.ps_transpose {
            let h = matrix.len();
            let w = matrix.iter().map(|r| r.len()).max().unwrap_or(0);
            let mut t = vec![
                vec![
                    (
                        sheetcore::model::Cell {
                            value: sheetcore::model::Value::Empty,
                            formula: None,
                        },
                        0u16,
                    );
                    h
                ];
                w
            ];
            for (r, row) in matrix.iter().enumerate() {
                for (c, cell) in row.iter().enumerate() {
                    t[c][r] = cell.clone();
                }
            }
            matrix = t;
            if let Some(co) = coords.take() {
                let mut tc = vec![vec![(0u32, 0u32); h]; w];
                for (r, row) in co.iter().enumerate() {
                    for (c, rc) in row.iter().enumerate() {
                        tc[c][r] = *rc;
                    }
                }
                coords = Some(tc);
            }
        }
        let base_rows = matrix.len() as u32;
        let base_cols = matrix.iter().map(|r| r.len()).max().unwrap_or(0) as u32;
        if base_rows == 0 || base_cols == 0 {
            return;
        }
        if !self.doc.view.extra_sel.is_empty() {
            let comments_only = policy.op == TransferOpKind::PasteComments;
            let ps_transpose = self.dialogs.cell_sheet.ps_transpose;
            let ps_skip_blanks = self.dialogs.cell_sheet.ps_skip_blanks;
            let (clip_notes, clip_threads) = if use_internal
                && policy.writes_comments()
                && !comments_only
                && ps_op == 0
                && !ps_transpose
                && !ps_skip_blanks
                && let Some(clip) = self.clipboard.clip.as_ref()
            {
                self.resolve_clip_notes_for_paste(clip)
            } else {
                (Vec::new(), Vec::new())
            };
            let (comments_only_notes, comments_only_threads) = if comments_only
                && let Some(co) = &coords
            {
                let mut notes = Vec::with_capacity(co.len());
                let mut threads = Vec::with_capacity(co.len());
                for row in co {
                    let mut row_notes = Vec::with_capacity(row.len());
                    let mut row_threads = Vec::with_capacity(row.len());
                    for &(sr, sc) in row {
                        let (note, thread) = self.special_comment_pair(src_sheet_idx, sr, sc);
                        row_notes.push(note.cloned());
                        row_threads.push(thread.cloned());
                    }
                    notes.push(row_notes);
                    threads.push(row_threads);
                }
                (Some(notes), Some(threads))
            } else {
                (None, None)
            };
            let cross_book = if (!arithmetic && policy.writes_cells() && !policy.evaluates_formulas_to_values())
                || policy.writes_data_validation() || policy.writes_conditional_format() {
                deferred_remap
                    .as_ref()
                    .and_then(|range| self.cross_book_session_for_deferred(range))
                    .or_else(|| (xmlss_formulas || clip_text.has_book_candidates()).then(|| self.cross_book_session_for_xmlss()))
            } else {
                None
            };
            let clip_dynamic = use_internal.then(|| self.clipboard.clip_dynamic.clone());
            let clip_runs = (use_internal && self.clipboard.clip_metadata_captured)
                .then(|| self.clipboard.clip_runs.clone());
            let clip_cf = (use_internal && policy.writes_conditional_format())
                .then(|| self.clipboard.clip_cf.clone());
            let clip_dv = (use_internal
                && self.clipboard.clip_metadata_captured
                && policy.writes_data_validation())
            .then(|| self.clipboard.clip_dv.clone());
            let handle_special_all_merges = self.dialogs.cell_sheet.ps_kind == 0
                && policy.writes_merges()
                && ps_op == 0
                && !ps_transpose
                && !ps_skip_blanks;
            let compact_merges: Vec<(u32, u32, u32, u32)> = if handle_special_all_merges
                && use_internal
                && let Some(clip) = self.clipboard.clip.as_ref()
            {
                Self::compact_clip_merges(clip)
            } else {
                Vec::new()
            };
            let source = super::multi_paste::MultiPasteSource {
                sheet: self.sheet_idx,
                policy,
                matrix: &matrix,
                text: Some(&clip_text),
                pre_transpose_tile: (init_h as u32, init_w as u32),
                source_styles: &paste_styles,
                styles_already_in_wb: use_internal && deferred_remap.is_none(),
                coords: coords.as_deref(),
                xmlss_formulas,
                ps_op,
                transpose: ps_transpose,
                skip_blanks: ps_skip_blanks,
                handle_merges: handle_special_all_merges,
                compact_merges: &compact_merges,
                clear_added_merge_interiors: false,
                dynamic_anchors: clip_dynamic.as_ref(),
                copied_runs: clip_runs.as_ref(),
                clip_cf: clip_cf.as_ref(),
                clip_dv: clip_dv.as_ref(),
                clip_notes: &clip_notes,
                clip_threads: &clip_threads,
                comments_only_notes: comments_only_notes.as_deref(),
                comments_only_threads: comments_only_threads.as_deref(),
                src_col_widths: &[],
            };
            let label = match policy.op {
                TransferOpKind::PasteFormats => "粘贴单元格格式",
                TransferOpKind::PasteValidation => "选择性粘贴数据验证",
                TransferOpKind::PasteComments => "选择性粘贴批注",
                _ => "选择性粘贴",
            };
            let _ = self.paste_multi_selection_exec(
                source,
                cross_book,
                label,
                "已选择性粘贴到",
                "Pasted special",
            );
            return;
        }
        // 选择性粘贴平铺扩展 + 筛选可见行语义（复用 sheetcore::transfer::resolve_tiling）
        let si_cur = self.sheet_idx;
        let sel_rect = self.sel_rect();
        let (sel_r1, sel_c1, sel_r2, sel_c2) = sel_rect;
        let src_rows_axis = src_rows_axis.unwrap_or(SourceAxis::Contiguous {
            start: r0,
            len: init_h as u32,
        });
        let src_cols_axis = src_cols_axis.unwrap_or(SourceAxis::Contiguous {
            start: c0,
            len: init_w as u32,
        });
        let tiling = resolve_tiling(
            self.wb.sheet(si_cur),
            base_rows,
            base_cols,
            sel_rect,
            (r0, c0),
            true,
            sheetcore::undo::MAX_DENSE_RECT_KEYS,
        );
        let (r0, c0, tile_r, tile_c, mapped_rows) = match tiling {
            TilingOutcome::NoVisibleCells => {
                self.status = "所选区域内没有可粘贴的可见单元格".into();
                return;
            }
            TilingOutcome::OutOfBounds => {
                self.status = "选择性粘贴超出工作表行列边界".into();
                return;
            }
            TilingOutcome::OversizedTiled {
                dst_rows,
                dst_col,
                dst_width: sel_w,
                repeat_rows,
                repeat_cols,
            } => {
                let in_room = self.net.is_some() || self.doc.collab.room_lost;
                let oversized_plan = CellTransferPlan::new(
                    policy,
                    src_sheet_idx,
                    si_cur,
                    src_rows_axis,
                    src_cols_axis,
                    base_rows,
                    base_cols,
                    repeat_rows,
                    repeat_cols,
                    dst_rows,
                    dst_col,
                    self.dialogs.cell_sheet.ps_transpose,
                    self.dialogs.cell_sheet.ps_skip_blanks,
                    None,
                );
                if oversized_plan.select_strategy(
                    in_room,
                    sheetcore::undo::MAX_DENSE_RECT_KEYS,
                    sheetcore::undo::COW_BATCH_THRESHOLD,
                    false,
                ) == TransferExecutionStrategy::MetadataIntervalOnly
                    && policy.op == TransferOpKind::PasteValidation
                    && use_internal
                    && self.clipboard.clip_metadata_captured
                    && !self.dialogs.cell_sheet.ps_skip_blanks
                    && base_rows == 1
                    && (!self.dialogs.cell_sheet.ps_transpose || base_cols == 1)
                {
                    let vis_intervals = oversized_plan.dst_rows.intervals();
                    let total_vis_rows = u64::from(oversized_plan.dest_height());
                    if self.rect_overlaps_any_pivot(si_cur, (sel_r1, sel_c1, sel_r2, sel_c2)) {
                        self.status = "不能粘贴覆盖数据透视表区域".into();
                        return;
                    }
                    if !self.can_paste_validations_for_paste(true) {
                        return;
                    }
                    let carry_dv = self
                        .clipboard
                        .clip_dv
                        .touches_plan(self.wb.sheet(si_cur), &oversized_plan);
                    if !carry_dv {
                        self.editor.last_paste = None;
                        self.status = "所选来源和目标均不包含数据验证".into();
                        return;
                    }
                    let mut req = crate::tx_exec::AccessRequirements::for_sheet(si_cur);
                    for &(vr1, vr2) in &vis_intervals {
                        req = req.with_content_rect((vr1, sel_c1, vr2, sel_c2));
                    }
                    if self.preflight_access(&req, "选择性粘贴数据验证").is_err() {
                        return;
                    }
                    let room_original = self.room_paste_original(true);
                    let mut owner = deferred_remap.as_ref().and_then(|r| self.cross_book_session_for_deferred(r));
                    let before_dv = self.wb.sheet(si_cur).dv.clone();
                    self.clipboard
                        .clip_dv.bound(owner.as_mut())
                        .paste_plan(self.wb.sheet_mut(si_cur), &oversized_plan);
                    if let Some(original) = room_original {
                        self.submit_room_paste_with_sources(original, false, None, [], owner);
                        return;
                    }
                    let after_dv = self.wb.sheet(si_cur).dv.clone();
                    if before_dv != after_dv {
                        if let Some(cb) = owner {
                            let old = self.wb.capture_external_links();
                            let shared = self.only_shared_cell_edits();
                            self.commit_cross_book_links(cb,old,shared);
                        }
                        self.commit_meta_tx(
                            "选择性粘贴数据验证",
                            (si_cur, sel_r1, sel_c1),
                            sheetcore::undo::MetaEdit {
                                sheet: si_cur,
                                dv: Some((before_dv, after_dv)),
                                ..Default::default()
                            },
                            sheetcore::tx::RecalcScope::None,
                            true,
                            Vec::new(),
                        );
                    }
                    self.editor.last_paste = None;
                    self.status = format!("已选择性粘贴数据验证（{total_vis_rows} 行 × {sel_w} 列）");
                    return;
                }
                self.status = "选择性粘贴范围过大（单次最多支持 50 万个单元格）".into();
                return;
            }
            TilingOutcome::Tiled {
                dst_rows,
                dst_col,
                repeat_rows,
                repeat_cols,
                ..
            } => {
                let start_r = dst_rows.first_row().unwrap_or(sel_r1);
                (start_r, dst_col, repeat_rows, repeat_cols, dst_rows)
            }
            TilingOutcome::ExactSelection { dst_rows, dst_col } => {
                let start_r = dst_rows.first_row().unwrap_or(sel_r1);
                (start_r, dst_col, 1, 1, dst_rows)
            }
            TilingOutcome::AnchorOnly { dst_rows, dst_col } => {
                (r0, dst_col, 1, 1, dst_rows)
            }
        };
        if tile_r > 1 || tile_c > 1 {
            let orig_m = std::mem::take(&mut matrix);
            let orig_co = coords.take();
            let mut tiled_m = Vec::with_capacity((base_rows * tile_r) as usize);
            let mut tiled_co = orig_co.as_ref().map(|_| Vec::with_capacity((base_rows * tile_r) as usize));
            for _tr in 0..tile_r {
                for (i, row) in orig_m.iter().enumerate() {
                    let mut out_r = Vec::with_capacity((base_cols * tile_c) as usize);
                    let mut out_c = orig_co.as_ref().map(|_| Vec::with_capacity((base_cols * tile_c) as usize));
                    for _tc in 0..tile_c {
                        for j in 0..(base_cols as usize) {
                            out_r.push(row.get(j).cloned().unwrap_or_else(|| (sheetcore::model::Cell::default(), 0)));
                            if let (Some(co_src), Some(oc)) = (&orig_co, &mut out_c) {
                                oc.push(co_src.get(i).and_then(|r| r.get(j)).copied().unwrap_or((0, 0)));
                            }
                        }
                    }
                    tiled_m.push(out_r);
                    if let (Some(tco), Some(oc)) = (&mut tiled_co, out_c) {
                        tco.push(oc);
                    }
                }
            }
            matrix = tiled_m;
            coords = tiled_co;
        }
        let rows = matrix.len() as u32;
        let cols = matrix.iter().map(|r| r.len()).max().unwrap_or(0) as u32;
        if rows == 0 || cols == 0 {
            return;
        }
        if (rows as u64) * (cols as u64) > sheetcore::undo::MAX_DENSE_RECT_KEYS as u64 {
            self.status = "选择性粘贴范围过大（单次最多支持 50 万个单元格）".into();
            return;
        }
        let dst_rows: Option<Vec<u32>> = mapped_rows
            .is_filtered()
            .then(|| mapped_rows.to_dense_rows(sheetcore::undo::MAX_DENSE_RECT_KEYS))
            .flatten();
        let target_last_row = mapped_rows
            .last_row()
            .unwrap_or_else(|| r0.saturating_add(rows - 1));
        if target_last_row > 1_048_575 || c0.saturating_add(cols - 1) > 16_383 {
            self.status = "选择性粘贴超出工作表行列边界".into();
            return;
        }
        if self.rect_overlaps_any_pivot(si_cur, (r0, c0, target_last_row, c0 + cols - 1)) {
            self.status = "不能粘贴覆盖数据透视表区域".into();
            return;
        }
        let scalar = (base_rows, base_cols) == (1, 1) && !matrix[0][0].0.is_blank();
        if scalar && policy.writes_cells() {
            super::blank_merge_slaves(
                self.wb.sheet(si_cur),
                &mut matrix,
                |i| mapped_rows.at(i as u32),
                c0,
            );
        }
        let mut keys = if arithmetic {
            Vec::new()
        } else {
            mapped_rows.keys(c0, c0 + cols - 1)
        };
        let skip_blanks = self.dialogs.cell_sheet.ps_skip_blanks;
        if skip_blanks {
            keys.retain(|&(r, c)| {
                let i = mapped_rows.logical_of(r).unwrap() as usize;
                matrix[i].get((c - c0) as usize).is_some_and(|(cell, _)| !cell.is_blank())
            });
        }
        let sh = self.wb.sheet(si_cur);
        let source_cf = use_internal
            && policy.writes_conditional_format()
            && (!self.clipboard.clip_cf.is_empty() || !sh.cf.blocks.is_empty());
        let source_dv = use_internal
            && self.clipboard.clip_metadata_captured
            && policy.writes_data_validation()
            && (!self.clipboard.clip_dv.is_empty() || !sh.dv.is_empty());
        let carry_runs = self.dialogs.cell_sheet.ps_op == 0 && policy.writes_cells()
            && declarations.touches_runs(sh, &keys, !policy.strips_rich_text());
        let carry_native = use_internal
            && self.clipboard.clip_metadata_captured
            && policy.op == TransferOpKind::PasteAll
            && !arithmetic
            && self.clipboard.clip.as_ref().is_some_and(|clip| !clip.cut)
            && (self.clipboard.clip_outline.native.is_some() || !sh.rich_vm.is_empty());
        let mask = (skip_blanks && (source_cf || source_dv || carry_runs || carry_native)).then(|| {
            let mut ranges = Vec::new();
            for (i, row) in matrix.iter().enumerate() {
                let r = mapped_rows.at(i as u32);
                let mut j = 0;
                while j < row.len() {
                    if row[j].0.is_blank() {
                        j += 1;
                        continue;
                    }
                    let start = j;
                    while j < row.len() && !row[j].0.is_blank() {
                        j += 1;
                    }
                    ranges.push((r, c0 + start as u32, r, c0 + j as u32 - 1));
                }
            }
            ranges
        });
        let plan = CellTransferPlan::new(
            policy,
            src_sheet_idx,
            si_cur,
            src_rows_axis,
            src_cols_axis,
            base_rows,
            base_cols,
            tile_r,
            tile_c,
            mapped_rows,
            c0,
            self.dialogs.cell_sheet.ps_transpose,
            skip_blanks,
            mask,
        );
        let carry_cf = source_cf && self.clipboard.clip_cf.touches_plan(&self.wb.sheet(si_cur).cf, &plan);
        let carry_dv = source_dv && self.clipboard.clip_dv.touches_plan(self.wb.sheet(si_cur), &plan);
        let comments_only = policy.op == TransferOpKind::PasteComments;
        let carry_all_comments = use_internal
            && policy.writes_comments()
            && !comments_only
            && self.dialogs.cell_sheet.ps_op == 0
            && !self.dialogs.cell_sheet.ps_transpose
            && !self.dialogs.cell_sheet.ps_skip_blanks;
        let (all_clip_notes, all_clip_threads) = if carry_all_comments {
            if let Some(clip) = self.clipboard.clip.as_ref() {
                self.resolve_clip_notes_for_paste(clip)
            } else {
                (Vec::new(), Vec::new())
            }
        } else {
            (Vec::new(), Vec::new())
        };
        // Plan from the immutable source, including overlap with the target.
        // Retain only the last source row/column pair at each real anchor.
        let mut extra_comment_anchors = Vec::new();
        let mut comment_edit = sheetcore::undo::MetaEdit::default();
        let mut merged_comment_inputs = false;
        let mut carry_all_hits_redirected_thread = false;
        if comments_only {
            // A copied source may be in another tab or already closed. Its
            // physical source coordinates still index the immutable snapshot.
            if let Some(co) = &coords {
                let mut projected = super::multi_paste::CommentTargets::default();
                let sh = self.wb.sheet(si_cur);
                for (i, row) in matrix.iter().enumerate() {
                    let r = plan.dst_rows.at(i as u32);
                    for (j, (cell, _)) in row.iter().enumerate() {
                        if skip_blanks && cell.is_blank() {
                            continue;
                        }
                        let Some(&(sr, sc)) = co.get(i).and_then(|cols| cols.get(j)) else {
                            continue;
                        };
                        let (note, thread) = self.special_comment_pair(src_sheet_idx, sr, sc);
                        if note.is_none() && thread.is_none() {
                            continue;
                        }
                        let c = c0 + j as u32;
                        let pos = sh.merge_at(r, c).map_or((r, c), |m| (m.0, m.1));
                        if sh.hidden_rows.contains(&pos.0) {
                            self.status =
                                "目标合并单元格的首行位于筛选隐藏行中，不能粘贴批注".into();
                            return;
                        }
                        if pos != (r, c) {
                            extra_comment_anchors.push(pos);
                        }
                        projected.project(pos, note, thread);
                    }
                }
                merged_comment_inputs = projected.merged_inputs;
                comment_edit = projected.finish(si_cur, sh);
            }
        } else if carry_all_comments {
            match self.plan_pasted_note_anchors(
                si_cur,
                (r0, c0),
                dst_rows.as_deref().map(super::notes::NoteRows::Explicit),
                rows,
                cols,
                base_rows,
                base_cols,
                &all_clip_notes,
                &all_clip_threads,
                false,
            ) {
                Ok((anchors, hits_thread)) => {
                    extra_comment_anchors.extend(anchors);
                    carry_all_hits_redirected_thread = hits_thread;
                }
                Err(()) => {
                    self.status = "目标合并单元格的首行位于筛选隐藏行中，不能粘贴批注".into();
                    return;
                }
            }
        }
        if !extra_comment_anchors.is_empty() {
            extra_comment_anchors.sort_unstable();
            extra_comment_anchors.dedup();
        }
        if comments_only && self.net.as_ref().is_some_and(|net| !net.supports_thread_changes()) {
            if !self.thread_change_allowed(!comment_edit.threads.is_empty()) {
                return;
            }
        }
        if carry_all_comments && self.net.as_ref().is_some_and(|net| !net.supports_thread_changes()) {
            let target_rows = dst_rows.as_deref();
            let affects_threads = carry_all_hits_redirected_thread
                || !all_clip_threads.is_empty()
                || self.wb.sheet(si_cur).threads.keys().any(|k| {
                    (r0..=target_last_row).contains(&k.row)
                        && (c0..=c0 + cols - 1).contains(&k.col)
                        && target_rows.is_none_or(|vr| vr.binary_search(&k.row).is_ok())
                });
            if !self.thread_change_allowed(affects_threads) {
                return;
            }
        }
        let destination_row = |i: usize| {
            dst_rows.as_ref().and_then(|rows| rows.get(i).copied()).unwrap_or(r0 + i as u32)
        };
        let mut no_border_cache = std::collections::HashMap::new();
        let mut fmt_merge_cache = std::collections::HashMap::new();
        let mut project = |styles: &mut sheetcore::style::StyleTable, old: u16, sid: u16| {
            if policy.strips_style_borders() {
                *no_border_cache.entry(sid).or_insert_with(|| {
                    super::paste_style(styles, policy.style, old, sid)
                })
            } else if policy.copies_number_format_only() {
                *fmt_merge_cache.entry((old, sid)).or_insert_with(|| {
                    super::paste_style(styles, policy.style, old, sid)
                })
            } else {
                sid
            }
        };
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si_cur);
        let mut arithmetic_format_changed = false;
        let mut precision_format_changed = false;
        let has_extra_comment_anchors = !extra_comment_anchors.is_empty();
        let preflight_label = if arithmetic {
            // Freeze against one destination snapshot. Writing an array anchor can
            // immediately remove the values below it. Reuse the owned matrix for
            // results; the ordered content keys identify which entries to consume.
            let sh = self.wb.sheet(si_cur);
            let protected = sh.protection.as_ref().is_some_and(|p| p.sheet);
            let operands = super::multi_paste::ArithmeticTargets::new(sh);
            let copy_style = policy.writes_styles() && !clip_text.plain;
            for (i, row) in matrix.iter_mut().enumerate() {
                let r = destination_row(i);
                for (j, (src, sid)) in row.iter_mut().enumerate() {
                    if skip_blanks && src.is_blank() {
                        continue;
                    }
                    let c = c0 + j as u32;
                    let result = match operands.result(r, c, src, ps_op) {
                        Ok(result) => result,
                        Err(err) => {
                            self.status = err.message().into();
                            return;
                        }
                    };
                    let style_changed = if copy_style {
                        let old = sh.style_of(r, c);
                        let raw = project(&mut paste_styles, old, *sid);
                        let same = if protected {
                            paste_styles.same_except_protection(old, raw)
                        } else {
                            super::multi_paste::styles_visually_equal(
                                &paste_styles, old, &paste_styles, raw, true,
                            )
                        };
                        *sid = if same { old } else { raw };
                        if self.wb.precision_as_displayed && !same {
                            precision_format_changed |= paste_styles.get(old).format != paste_styles.get(raw).format;
                        }
                        !same
                    } else {
                        false
                    };
                    arithmetic_format_changed |= style_changed;
                    if let Some(cell) = result {
                        // Only numeric operands yield results, all non-blank.
                        // Skip-blank and intact-merge tests retain the source mask.
                        *src = cell;
                        req.content_cells.push((r, c));
                    } else {
                        if style_changed || carry_cf || carry_dv {
                            req.format_cell_coords.push((r, c));
                        }
                        if !style_changed {
                            continue;
                        }
                    }
                    keys.push((r, c));
                }
            }
            if arithmetic_format_changed {
                req = req.with_format_cells();
            }
            "选择性粘贴"
        } else if policy.op == TransferOpKind::PasteFormats {
            req.format_cell_coords = keys.clone();
            "粘贴单元格格式"
        } else {
            req.content_cells = keys.clone();
            if has_extra_comment_anchors {
                req.content_cells.extend(extra_comment_anchors);
                req.content_cells.sort_unstable();
                req.content_cells.dedup();
            }
            let style_changes = policy.style.writes_destination()
                && self.needs_format_cells_permission(si_cur, |sheet, _| {
                    super::format_access::matrix_changes(
                        sheet,
                        &paste_styles,
                        &matrix,
                        &plan.dst_rows,
                        c0,
                        policy.style,
                        skip_blanks,
                    )
                });
            let run_changes = carry_runs && self.needs_copied_runs_permission(&plan);
            if style_changes || run_changes {
                req = req.with_format_cells();
            }
            let dst_has_existing_comments = carry_all_comments && {
                let target_rows = dst_rows.as_deref();
                let dst_sh = self.wb.sheet(si_cur);
                let in_rect = |k: &sheetcore::model::CellRef| {
                    (r0..=target_last_row).contains(&k.row)
                        && (c0..=c0 + cols - 1).contains(&k.col)
                        && target_rows.is_none_or(|vr| vr.binary_search(&k.row).is_ok())
                };
                dst_sh.notes.keys().any(in_rect) || dst_sh.threads.keys().any(in_rect)
            };
            if comments_only
                || (carry_all_comments
                    && (!all_clip_notes.is_empty()
                        || !all_clip_threads.is_empty()
                        || has_extra_comment_anchors
                        || dst_has_existing_comments))
            {
                req = req.with_edit_objects();
            }
            "选择性粘贴"
        };
        // Project from the original compact axes exactly once. The plan already
        // describes the transposed tile, repeated rows and skip-blank holes.
        let native = match self.native_bindings_for_paste(&plan, carry_native) {
            Ok(placement) => placement,
            Err(reason) => {
                self.status = reason.into();
                return;
            }
        };
        let assigns_picture = native.assigns_picture();
        if assigns_picture {
            req = req.with_edit_objects();
        }
        let Some(spills) = self.projected_clip_spills(use_internal && !arithmetic, &plan) else { return };
        let mut array_edit = if policy.writes_cells() && !self.wb.sheet(si_cur).arrays.is_empty() {
            let content = if arithmetic { &req.content_cells } else { &keys };
            let Ok(edit) = self.paste_array_edit(si_cur, content, &[]) else { return };
            edit
        } else {
            None
        };
        if let Err(msg) = spills.add_copied_arrays(si_cur, self.wb.sheet(si_cur), &mut array_edit, self.net.is_some() || self.doc.collab.room_lost) { self.status = msg.into(); return; }
        if !self.preflight_paste_access(&req, preflight_label) {
            return;
        }
        if !self.can_paste_rules(carry_cf)
            || !self.can_paste_validations_for_paste(
                carry_dv || policy.op == TransferOpKind::PasteValidation,
            )
        {
            return;
        }
        if policy.op == TransferOpKind::PasteValidation && !carry_dv {
            self.editor.last_paste = None;
            self.status = "所选来源和目标均不包含数据验证".into();
            return;
        }
        // Destination merge integrity check (H-22):
        // Single-selection internal non-cut Paste Special -> All already delegated to
        // `clip_paste` above. Remaining Paste Special modes preserve intact destination
        // merges and reject partial merge overlaps or non-blank writes/ops into slave cells.
        if !policy.is_metadata_only() && !self.wb.sheet(si_cur).merges.is_empty() {
            // Judge a tiled single cell by the whole selection, not by the emptied covered cells.
            let merge_cuts: Vec<(u32, u32, u32, u32)> = if scalar {
                plan.dst_rows.rects(c0, c0 + cols - 1).collect()
            } else if skip_blanks {
                let mut ranges = Vec::new();
                for (i, row) in matrix.iter().enumerate() {
                    let rr = plan.dst_rows.at(i as u32);
                    let mut j = 0;
                    while j < row.len() {
                        if row[j].0.is_blank() {
                            j += 1;
                            continue;
                        }
                        let start = j;
                        while j < row.len() && !row[j].0.is_blank() {
                            j += 1;
                        }
                        ranges.push((rr, c0 + start as u32, rr, c0 + j as u32 - 1));
                    }
                }
                ranges
            } else {
                plan.target_rects()
            };
            let sh = self.wb.sheet(si_cur);
            if let Err(msg) = super::validate_intact_destination_merges(
                sh,
                &merge_cuts,
                policy.writes_cells(),
                || {
                    for (i, row) in matrix.iter().enumerate() {
                        let rr = plan.dst_rows.at(i as u32);
                        for (j, (src, _)) in row.iter().enumerate() {
                            if src.is_blank() {
                                continue;
                            }
                            let cc = c0 + j as u32;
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
        if arithmetic && keys.is_empty() && !carry_cf && !carry_dv {
            self.editor.last_paste = None;
            self.status = crate::i18n::pick("所选单元格内容无变化", "Selected cells unchanged").into();
            return;
        }
        let carries_cell_images = !arithmetic && policy.writes_cells()
            && !policy.evaluates_formulas_to_values()
            && deferred_remap
                .as_ref()
                .is_some_and(|r| !r.cell_images().is_empty());
        let room_original = self.room_paste_original(
            native.changed() || carry_cf || carry_dv || carry_runs || carries_cell_images
                || (!arithmetic && policy.writes_cells() && !policy.evaluates_formulas_to_values()
                    && (deferred_remap.is_some() || xmlss_formulas || clip_text.has_book_candidates())
                    && matrix.iter().flatten().any(|(cell,_)| cell.formula.as_deref()
                        .is_some_and(|f| f.contains('!'))))
                || array_edit.is_some() || !spills.is_empty(),
        );
        let before_rules = (carry_cf || carry_dv || array_edit.is_some() || !spills.is_empty() || room_original.is_some())
            .then(|| self.wb.sheet(si_cur).clone());
        if policy.writes_styles() && (!arithmetic || arithmetic_format_changed) {
            self.wb.styles = paste_styles;
        }
        let txn = if policy.is_metadata_only() || (arithmetic && before_rules.is_some()) {
            Vec::new()
        } else {
            self.txn_begin(&keys)
        };
        let mut before_runs = super::PasteRunHistory::capture(&self.wb,txn.iter());
        let mut wire_styles = Vec::new();
        // Style-only edits need wire ownership if no value was written.
        let mut owners = Vec::new();
        let mut touched = Vec::new();
        let collect_wrap_cells = !policy.is_metadata_only()
            && (dst_rows.is_some() || self.dialogs.cell_sheet.ps_skip_blanks);
        let mut wrap_cells: Vec<(u32, u32)> = Vec::new();
        let before_links = self.wb.capture_external_links();
        let was_shared_links = self.only_shared_cell_edits();
        let mut cross_book = if (!arithmetic && policy.writes_cells() && !policy.evaluates_formulas_to_values())
            || carry_cf || carry_dv {
            deferred_remap
                .as_ref()
                .and_then(|range| self.cross_book_session_for_deferred(range))
                .or_else(|| (xmlss_formulas || clip_text.has_book_candidates()).then(|| self.cross_book_session_for_xmlss()))
        } else {
            None
        };
        let mut fill_cache = sheetcore::refs::FillFormulas::default();
        let mut arithmetic_cells = req.content_cells.iter().copied().peekable();
        for (i, row) in matrix.iter_mut().enumerate() {
            let r = destination_row(i);
            for (j, (src, sid)) in row.iter_mut().enumerate() {
                if skip_blanks && src.is_blank() {
                    continue;
                }
                let c = c0 + j as u32;
                if policy.is_metadata_only() {
                    continue;
                }
                let dst_sid = self.wb.sheet(self.sheet_idx).style_of(r, c);
                let write_operand = arithmetic && arithmetic_cells.next_if_eq(&(r, c)).is_some();
                let write_format = policy.writes_styles() && !clip_text.plain && *sid != dst_sid;
                if arithmetic && !write_operand && !write_format {
                    continue;
                }
                if collect_wrap_cells && wrap_cells.len() < 65_536 {
                    wrap_cells.push((r, c));
                }
                // 公式按“目标位置 - 源绝对坐标”平移；负偏移由 refs::translate 产出 #REF!
                let mut shifted_formula = |f: &str| -> String {
                    match (&coords, &src_sheet_name) {
                        (Some(co), Some(_)) => {
                            let (sr, sc) = co[i][j];
                            let dr = r as i64 - sr as i64;
                            let dc = c as i64 - sc as i64;
                            if let Some(cb) = cross_book.as_mut() {
                                cb.translate_and_rewrite(
                                    f,
                                    dr,
                                    dc,
                                    &target_sheet_name,
                                    &mut fill_cache,
                                )
                            } else if !f.contains('!') {
                                fill_cache.translate(f, dr, dc)
                            } else {
                                sheetcore::refs::translate(f, dr, dc, &target_sheet_name)
                            }
                        }
                        _ if xmlss_formulas => {
                            let a1 = sheetcore::clipboard_xmlss::r1c1_to_a1(f, r, c);
                            if let Some(cb) = cross_book.as_mut() {
                                cb.normalize_xmlss_formula(&a1)
                            } else {
                                a1
                            }
                        }
                        _ => f.to_string(),
                    }
                };
                let mut cell = if arithmetic {
                    write_operand.then(|| std::mem::take(src))
                } else {
                    policy.transform_cell(src, &mut shifted_formula)
                };
                let style = if arithmetic {
                    // Already projected during preflight. A skipped or identical
                    // format must not pin an inherited style or claim wire ownership.
                    write_format.then(|| self.paste_only_format_id(dst_sid, *sid))
                } else {
                    let raw = project(&mut self.wb.styles, dst_sid, *sid);
                    Some(if policy.copies_number_format_only() {
                        raw
                    } else {
                        self.paste_only_format_id(dst_sid, raw)
                    })
                };
                let plain_cell = clip_text.plain && policy.writes_cells();
                let text_style = (self.dialogs.cell_sheet.ps_op == 0
                    && policy.writes_cells()
                    && (plain_cell || !policy.writes_styles()))
                .then(|| {
                    let source = if self.dialogs.cell_sheet.ps_transpose { (j, i) } else { (i, j) };
                    clip_text.land(source, cell.as_mut()?, dst_sid, &mut self.wb.styles)
                })
                .flatten();
                if !arithmetic && let Some(input) = cell.as_mut() {
                    clip_text.bind_landed_formula(input, cross_book.as_mut());
                }
                let sheet = self.wb.sheet_mut(self.sheet_idx);
                let writes_cell = cell.is_some();
                if let Some(cell) = cell {
                    let declared = if self.dialogs.cell_sheet.ps_op != 0 {
                        sheet.is_declared_dynamic_formula(r, c)
                    } else if !policy.carries_dynamic_declaration() {
                        false
                    } else if self.dialogs.cell_sheet.ps_transpose {
                        declarations.at(j, i)
                    } else {
                        declarations.at(i, j)
                    };
                    sheet.set_with_dynamic_declaration(r, c, cell, declared);
                    touched.push((si_cur, r, c));
                }
                let style = if plain_cell || !policy.writes_styles() { text_style } else { style };
                if let Some(style) = style {
                    sheet.set_style(r, c, style);
                    if self.net.is_some() || self.doc.collab.room_lost {
                        wire_styles.push((r, c, self.wb.styles.get(style).clone()));
                        if !writes_cell {
                            owners.push((si_cur, r, c));
                        }
                    }
                }
            }
        }
        debug_assert!(!arithmetic || arithmetic_cells.next().is_none());
        if arithmetic {
            self.wb.normalize_displayed_paste_inputs(si_cur, &keys);
        }
        if carry_runs || carry_native {
            let runs = declarations.runs.as_ref().filter(|_| carry_runs);
            self.wb.apply_copy_bindings(&plan, runs, &native);
        }
        let pasted_all_note_edit = if carry_all_comments {
            self.apply_pasted_notes(
                si_cur,
                (r0, c0),
                dst_rows.as_deref().map(super::notes::NoteRows::Explicit),
                rows,
                cols,
                base_rows,
                base_cols,
                &all_clip_notes,
                &all_clip_threads,
                None,
            )
        } else {
            sheetcore::undo::NoteUndoEdit::default()
        };
        let special_delegated_eligible = !comments_only
            && before_rules.is_none()
            && !policy.is_metadata_only()
            && self.tasks.saving.is_none()
            && self.room_gets_edit(!pasted_all_note_edit.is_empty())
            && self.only_shared_or_pending_outbox_edits()
            && pasted_all_note_edit
                .rich
                .iter()
                .all(|(_, _, _, after)| after.is_none());
        let special_note_for_cov = (special_delegated_eligible && !pasted_all_note_edit.is_empty())
            .then(|| pasted_all_note_edit.clone());
        let special_rec_cov_before = if special_delegated_eligible {
            self.capture_record_meta_coverage(&[si_cur])
        } else {
            Vec::new()
        };
        let full_cow_recalc = before_rules.is_some()
            && (array_edit.is_some() || !spills.is_empty() || (arithmetic_format_changed && self.wb.precision_as_displayed));
        let undo_id_before = self.undo.top_undo_id();
        let mut cell_images_finalized = false;
        if comments_only {
            if comment_edit.notes.is_empty() && comment_edit.threads.is_empty() {
                self.editor.last_paste = None;
                self.status = crate::i18n::pick("批注无变化", "Comments unchanged").into();
                return;
            }
            if self.doc.collab.room_lost && self.net.is_none() {
                self.status = crate::i18n::pick(
                    "协作已中断，未粘贴批注",
                    "Disconnected. Comments were not pasted.",
                )
                .into();
                return;
            }
            // A conditional room patch carries both members of the pair and
            // rejects the entire batch on a competing update. Retain legacy
            // ordered metadata for versions predating conditional paste.
            if merged_comment_inputs
                && self
                    .net
                    .as_ref()
                    .is_some_and(|n| n.supports_conditional_paste())
            {
                let mut intent = sheetcore::tx::SheetPasteIntent::new(si_cur);
                intent.notes.extend(
                    comment_edit
                        .notes
                        .into_iter()
                        .filter_map(|(pos, old, new)| (old != new).then_some((pos, new))),
                );
                intent.threads.extend(
                    comment_edit
                        .threads
                        .into_iter()
                        .filter_map(|(pos, old, new)| (old != new).then_some((pos, new))),
                );
                if let Err(e) =
                    self.execute_sheet_paste_edit(intent, &req, "粘贴批注", (si_cur, r0, c0))
                    && !matches!(
                        e,
                        sheetcore::tx::TxError::CollabRejected
                            | sheetcore::tx::TxError::WriteBlocked
                    )
                {
                    self.status = e.message().into();
                }
                return;
            }
            let unsent = self.send_comment_diffs_ordered(
                si_cur,
                &comment_edit.notes,
                &comment_edit.threads,
                true,
            );
            if !unsent.is_empty() {
                comment_edit
                    .notes
                    .retain(|(pos, _, _)| !unsent.contains(pos));
                comment_edit
                    .threads
                    .retain(|(pos, _, _)| !unsent.contains(pos));
                self.status = format!("另有 {} 格批注未同步，已保留原批注", unsent.len());
                if comment_edit.notes.is_empty() && comment_edit.threads.is_empty() {
                    return;
                }
            }
            self.wb.apply_accepted_comments(&comment_edit);
            let _delegated_scope = self
                .net
                .is_some()
                .then(crate::collab_session::scoped_delegated_pre_broadcast_meta);
            self.commit_meta_tx(
                "粘贴批注",
                (si_cur, r0, c0),
                comment_edit,
                sheetcore::tx::RecalcScope::None,
                false,
                Vec::new(),
            );
            if !unsent.is_empty() {
                return;
            }
        } else if let Some(before) = before_rules {
            let sh = self.wb.sheet_mut(si_cur);
            if let Some(edit) = &array_edit {
                edit.install(sh);
            }
            spills.bind_written_results(sh);
            if carry_cf {
                self.clipboard.clip_cf.bound(cross_book.as_mut()).paste_plan(sh, &plan);
            }
            if carry_dv {
                self.clipboard.clip_dv.bound(cross_book.as_mut()).paste_plan(sh, &plan);
            }
            if let Some(original) = room_original {
                if let Some(cb) = cross_book.as_ref() {
                    let _ = self.stage_cross_book_cell_images(cb);
                }
                self.submit_room_paste_with_sources(original, false, None, [], cross_book);
                return;
            }
            let img_stage = cross_book
                .as_ref()
                .and_then(|cb| self.stage_cross_book_cell_images(cb));
            let committed_cow = self.commit_cow_batch_tx(
                "选择性粘贴",
                si_cur,
                &before,
                (si_cur, r0, c0),
                if full_cow_recalc { sheetcore::tx::RecalcScope::Full } else { sheetcore::tx::RecalcScope::None },
                true,
            );
            if let Some(stage) = img_stage {
                if let Some(entry_id) = committed_cow {
                    self.finalize_staged_cell_images(entry_id, stage);
                    cell_images_finalized = true;
                } else {
                    self.rollback_staged_cell_images(stage);
                }
            }
        } else if !policy.is_metadata_only() {
            let img_stage = cross_book
                .as_ref()
                .and_then(|cb| self.stage_cross_book_cell_images(cb));
            if assigns_picture {
                before_runs.include_new_native(&native);
            }
            before_runs.complete_deltas(&self.wb, txn.iter());
            let changes = sheetcore::undo::finish(txn, self.wb.sheet(si_cur));
            before_runs.record(self, "选择性粘贴", changes);
            if !pasted_all_note_edit.is_empty() {
                self.broadcast_note_undo_edit(&pasted_all_note_edit);
                if self.undo.top_undo_id() != undo_id_before {
                    self.undo.attach_notes_to_last(pasted_all_note_edit);
                } else {
                    let notes = pasted_all_note_edit
                        .notes
                        .into_iter()
                        .map(|(_, pos, b, a)| (pos, b, a))
                        .collect();
                    let threads = pasted_all_note_edit
                        .threads
                        .into_iter()
                        .map(|(_, pos, b, a)| (pos, b, a))
                        .collect();
                    self.commit_meta_tx(
                        "选择性粘贴",
                        (si_cur, r0, c0),
                        sheetcore::undo::MetaEdit {
                            sheet: si_cur,
                            notes,
                            threads,
                            ..Default::default()
                        },
                        sheetcore::tx::RecalcScope::None,
                        false,
                        Vec::new(),
                    );
                }
            }
            if let Some(stage) = img_stage {
                let entry_id = self.undo.top_undo_id();
                if entry_id != undo_id_before {
                    self.finalize_staged_cell_images(entry_id.unwrap_or(0), stage);
                    cell_images_finalized = true;
                } else {
                    self.rollback_staged_cell_images(stage);
                }
            }
        }
        let committed = self.undo.top_undo_id() != undo_id_before;
        if committed {
            if !cell_images_finalized
                && let Some(cb) = cross_book.as_ref()
                && let Some(stage) = self.stage_cross_book_cell_images(cb)
            {
                let entry_id = self.undo.top_undo_id().unwrap_or(0);
                self.finalize_staged_cell_images(entry_id, stage);
            }
            if let Some(cb) = cross_book {
                self.commit_cross_book_links(cb, before_links, was_shared_links);
            }
            // The transaction already scheduled the full recalculation. Send
            // each accepted cell once, without another incremental evaluation.
            if (arithmetic && (full_cow_recalc || precision_format_changed))
                || (full_cow_recalc && !spills.is_empty())
            {
                if owners.is_empty() {
                    owners = std::mem::take(&mut touched);
                } else {
                    owners.append(&mut touched);
                }
            }
            let sent_owners = !owners.is_empty();
            if sent_owners {
                self.broadcast_cells(&owners);
            }
            self.queue_or_broadcast_style(si_cur, wire_styles);
            if !touched.is_empty() {
                self.recalc_and_broadcast(&touched);
            }
            if special_delegated_eligible {
                if let Some(ref ne) = special_note_for_cov {
                    self.mark_note_undo_edit_record_metadata_synced(ne, &special_rec_cov_before);
                }
                let _ = self.certify_delegated_edit(sent_owners || !touched.is_empty());
            }
            if !policy.is_metadata_only() && rows > 0 && cols > 0 {
                let undo_id = self.undo.top_undo_id();
                if arithmetic && !collect_wrap_cells && keys.len() < rows as usize * cols as usize {
                    // Some untouched rows may already contain wrapped text. Use the
                    // same bounded set of actual edits as multi-selection paste.
                    if !keys.is_empty() && keys.len() <= 65_536 {
                        let _ = self.sync_edited_cells_for_wrap(&keys, None, undo_id);
                    }
                } else if collect_wrap_cells {
                    if !wrap_cells.is_empty() {
                        let _ = self.sync_edited_cells_for_wrap(&wrap_cells, None, undo_id);
                    }
                } else {
                    self.sync_rect_for_wrap(
                        (r0, c0, target_last_row, c0.saturating_add(cols.saturating_sub(1))),
                        undo_id,
                    );
                }
            }
        }
        self.editor.last_paste = None;
        self.sel_end = (target_last_row, c0 + cols - 1);
        self.status = format!("已选择性粘贴 {rows} 行 × {cols} 列");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::dv::{DataValidation, DvKind};

    #[test]
    fn paste_special_validation_skips_blanks_and_preserves_unwritten_rules() {
        let _env = crate::test_env::TestEnv::new("paste-validation-skipped-blanks");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let sh = app.wb.sheet_mut(0);
        let source = DataValidation {
            ranges: vec![(0, 0, 2, 2)],
            kind: DvKind::List,
            f1: r#""red,green""#.into(),
            ..Default::default()
        };
        sh.dv.push(source.clone());
        sh.dv.push(DataValidation {
            ranges: vec![(5, 0, 8, 2)],
            f1: r#""yes,no""#.into(),
            ..source
        });
        for (r, c) in [(0, 0), (0, 2), (1, 0), (1, 2), (2, 1)] {
            sh.set(r, c, sheetcore::Cell { value: sheetcore::Value::Number(1.0), formula: None });
        }
        sh.hidden_rows.insert(7);
        app.sel = (0, 0);
        app.sel_end = (2, 2);
        app.clip_copy(false, &ctx);
        app.sel = (5, 0);
        app.sel_end = app.sel;
        app.dialogs.cell_sheet.ps_kind = 9;
        app.dialogs.cell_sheet.ps_skip_blanks = true;
        app.paste_special_apply_text(&ctx, None);
        let rules = &app.wb.sheet(0).dv;
        for (row, col) in [(5, 0), (5, 2), (6, 0), (6, 2), (8, 1)] {
            assert_eq!(sheetcore::dv::find(rules, row, col).unwrap().f1, r#""red,green""#);
        }
        for (row, col) in [(5, 1), (6, 1), (7, 0), (7, 1), (7, 2), (8, 0), (8, 2)] {
            assert_eq!(sheetcore::dv::find(rules, row, col).unwrap().f1, r#""yes,no""#);
        }
        assert!(app.wb.sheet(0).get(5, 0).is_none());
    }

    #[test]
    fn paste_special_validation_tiles_large_blank_range_with_one_rectangle() {
        let _env = crate::test_env::TestEnv::new("paste-special-tiled-validation");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheet_mut(0).dv.push(DataValidation {
            ranges: vec![(0, 0, 0, 0)],
            kind: DvKind::List,
            f1: r#""red,green""#.into(),
            ..Default::default()
        });
        app.sel = (0, 0);
        app.sel_end = app.sel;
        app.clip_copy(false, &ctx);
        app.sel = (10, 2);
        app.sel_end = (2009, 6);
        app.dialogs.cell_sheet.ps_kind = 9;
        app.paste_special_apply_text(&ctx, None);
        let rules = &app.wb.sheet(0).dv;
        let pasted = sheetcore::dv::find(rules, 2009, 6).unwrap();
        assert!(pasted.ranges.contains(&(10, 2, 2009, 6)));
        assert!(sheetcore::dv::find(rules, 2010, 6).is_none());
        app.do_undo(false);
        assert!(sheetcore::dv::find(&app.wb.sheet(0).dv, 10, 2).is_none());
    }

    #[test]
    fn perf_4c_paste_special_values_and_numfmt_xmlss_and_stale_clip_guards() {
        let _env = crate::test_env::TestEnv::new("ps-values-numfmt-and-stale-clip");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // 1) PasteValuesAndNumberFormats (ps_kind = 6) must keep XMLSS styles so number formats
        //    survive while formulas are flattened and non-number-format styles are not copied.
        let values_only_policy = CellTransferPolicy::for_op(TransferOpKind::PasteValues);
        let values_numfmt_policy =
            CellTransferPolicy::for_op(TransferOpKind::PasteValuesAndNumberFormats);
        assert!(SheetApp::xmlss_values_only_for_policy(&values_only_policy));
        assert!(!SheetApp::xmlss_values_only_for_policy(&values_numfmt_policy));

        let xml = r##"<?xml version="1.0"?>
<Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"
 xmlns:ss="urn:schemas-microsoft-com:office:spreadsheet">
 <Styles>
  <Style ss:ID="Default" ss:Name="Normal"/>
  <Style ss:ID="sCur">
   <Font ss:Bold="1"/>
   <Interior ss:Color="#FFF2CC" ss:Pattern="Solid"/>
   <NumberFormat ss:Format="#,##0.00"/>
  </Style>
 </Styles>
 <Worksheet ss:Name="Sheet1">
  <Table ss:ExpandedColumnCount="1" ss:ExpandedRowCount="1">
   <Row>
    <Cell ss:StyleID="sCur" ss:Formula="=RC[-1]*2"><Data ss:Type="Number">1234.5</Data></Cell>
   </Row>
  </Table>
 </Worksheet>
</Workbook>"##;

        let parsed = office_clipboard::parse_raw_xmlss_checked(
            xml.as_bytes(),
            SheetApp::xmlss_values_only_for_policy(&values_numfmt_policy),
        );
        let office_clipboard::XmlssRawParse::Sparse(sparse) = parsed else {
            panic!("expected Sparse XMLSS parse");
        };
        assert!(sparse.styles.len() > 1, "styles must be retained for ps_kind = 6");

        // Sync Paste Special ps_kind = 6
        app.sel = (0, 2); // C1
        app.sel_end = app.sel;
        app.dialogs.cell_sheet.ps_kind = 6;
        app.dialogs.cell_sheet.ps_op = 0;
        app.dialogs.cell_sheet.ps_transpose = false;
        app.dialogs.cell_sheet.ps_skip_blanks = false;
        app.paste_special_apply_rich(
            &ctx,
            None,
            Some(office_clipboard::RichClipboard::Sparse(sparse.clone())),
        );
        assert_eq!(app.wb.sheet(0).value(0, 2), sheetcore::Value::Number(1234.5));
        assert!(app.wb.sheet(0).formula_of(0, 2).is_none(), "formula must be flattened to value");
        let c1_st = app.wb.styles.get(app.wb.sheet(0).style_of(0, 2));
        assert_eq!(c1_st.format, "#,##0.00");
        assert!(!c1_st.bold && c1_st.fill.is_none());

        // Async background Paste Special ps_kind = 6 path
        app.sel = (1, 2); // C2
        app.sel_end = app.sel;
        let ps_cfg = super::super::sparse::PasteSpecialBgConfig {
            ps_kind: 6,
            ps_op: 0,
            ps_transpose: false,
            ps_skip_blanks: false,
        };
        let tx = app.begin_background_paste_payload(false, Some(ps_cfg));
        tx.send(Ok(super::super::sparse::BackgroundPastePayload::Xmlss(sparse)))
            .unwrap();
        app.poll_background_paste();
        assert_eq!(app.wb.sheet(0).value(1, 2), sheetcore::Value::Number(1234.5));
        assert!(app.wb.sheet(0).formula_of(1, 2).is_none());
        assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(1, 2)).format, "#,##0.00");

        // 2) UTF-16 stamp comparison & ForceExternal prevent stale internal clip hijack when clip_seq is None.
        app.wb.sheet_mut(0).set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Text("内部旧值".into()),
                formula: None,
            },
        );
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.clip_copy(false, &ctx);
        app.clipboard.clip_seq = None;
        let stamp_u16: Vec<u16> = "内部旧值\r\n".encode_utf16().collect();
        assert!(app.internal_clip_matches_utf16(&stamp_u16));
        let ext_u16: Vec<u16> = "外部新值\r\n".encode_utf16().collect();
        assert!(!app.internal_clip_matches_utf16(&ext_u16));
        let giant_u16 = vec![b'A' as u16; 300_000];
        assert!(!app.internal_clip_matches_utf16(&giant_u16));

        app.sel = (3, 0);
        app.sel_end = (3, 0);
        app.dialogs.cell_sheet.ps_kind = 0;
        app.clipboard.bg_paste = Some(super::super::BackgroundPaste::force_external(&app));
        app.paste_special_apply_impl(&ctx, Some("外部新值".into()), None, false);
        assert_eq!(app.wb.sheet(0).value(3, 0), sheetcore::Value::Text("外部新值".into()));
    }

    #[test]
    fn h21_paste_comments_guards_hidden_merge_anchor_and_locked_redirected_anchor() {
        use sheetcore::model::CellRef;
        use sheetcore::notes::Note;
        use sheetcore::protection::SheetProtection;
        use sheetcore::style::CellStyle;

        let _env = crate::test_env::TestEnv::new("h21-paste-comments-merge-anchor");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        {
            let sh = app.wb.sheet_mut(0);
            sh.notes.insert(
                CellRef::new(3, 4),
                Note { r: 3, c: 4, author: "src".into(), text: "from-e4".into() },
            );
            sh.merges.push((0, 0, 2, 0)); // A1:A3
            sh.hidden_rows.insert(0); // anchor row 0 hidden
        }
        app.sel = (3, 4);
        app.sel_end = (3, 4);
        app.clip_copy(false, &ctx);
        let stamp = app.clipboard.clip_stamp.clone();

        // Single-selection Paste Comments onto visible slave A3 (2,0) with hidden anchor A1 (0,0) -> rejected!
        app.sel = (2, 0);
        app.sel_end = (2, 0);
        app.dialogs.cell_sheet.ps_kind = 8; // Comments
        app.dialogs.cell_sheet.ps_op = 0;
        app.dialogs.cell_sheet.ps_transpose = false;
        app.dialogs.cell_sheet.ps_skip_blanks = false;
        app.paste_special_apply_text(&ctx, stamp.clone());
        assert!(app.wb.sheet(0).notes.get(&CellRef::new(0, 0)).is_none());
        assert!(app.status.contains("隐藏行"), "single hidden anchor: {}", app.status);

        // Multi-selection Paste Comments onto slave A3 (2,0) + B3 (2,1) -> atomic rejection!
        app.sel = (2, 0);
        app.sel_end = (2, 0);
        app.doc.view.extra_sel = vec![(2, 1, 2, 1)];
        app.doc.view.bump_extra_sel_rev();
        app.paste_special_apply_text(&ctx, stamp.clone());
        assert!(app.wb.sheet(0).notes.get(&CellRef::new(0, 0)).is_none());
        assert!(app.wb.sheet(0).notes.get(&CellRef::new(2, 1)).is_none());
        assert!(app.status.contains("隐藏行"), "multi hidden anchor: {}", app.status);

        // Visible anchor A1 (0,0) LOCKED on protected sheet, slave A3 (2,0) UNLOCKED -> rejected!
        let unlocked = app.wb.styles.intern(CellStyle { locked: false, ..Default::default() });
        {
            let sh = app.wb.sheet_mut(0);
            sh.hidden_rows.clear();
            sh.set_style(0, 0, 0); // locked
            sh.set_style(2, 0, unlocked);
            sh.set_style(2, 1, unlocked);
            sh.protection = Some(SheetProtection::new_with_password("pw"));
        }
        app.doc.view.extra_sel.clear();
        app.doc.view.bump_extra_sel_rev();
        app.sel = (2, 0);
        app.sel_end = (2, 0);
        app.paste_special_apply_text(&ctx, stamp.clone());
        assert!(app.wb.sheet(0).notes.get(&CellRef::new(0, 0)).is_none(), "locked anchor blocked");

        // Multi-selection onto unlocked slave (2,0) + unlocked (2,1) -> locked anchor (0,0) blocks whole batch!
        app.sel = (2, 0);
        app.sel_end = (2, 0);
        app.doc.view.extra_sel = vec![(2, 1, 2, 1)];
        app.doc.view.bump_extra_sel_rev();
        app.paste_special_apply_text(&ctx, stamp);
        assert!(app.wb.sheet(0).notes.get(&CellRef::new(0, 0)).is_none());
        assert!(app.wb.sheet(0).notes.get(&CellRef::new(2, 1)).is_none());
    }

    #[test]
    fn h22_paste_special_all_handles_merges_and_values_reject_partial_or_slave_merge_writes() {
        use sheetcore::model::{Cell, Value};

        let _env = crate::test_env::TestEnv::new("h22-paste-special-and-values-merges");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // Source A1:B1 merged with value 10.
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.merges.push((0, 0, 0, 1));
            // Source A3:B3 unmerged [100, 200].
            sh.set(2, 0, Cell { value: Value::Number(100.0), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(200.0), formula: None });
            // Destination D1:E1 merged with value 7.
            sh.set(0, 3, Cell { value: Value::Number(7.0), formula: None });
            sh.merges.push((0, 3, 0, 4));
        }

        // 1) Paste Special -> All copies source merge (A1:B1 -> D3:E3) in single and multi-select, with Undo/Redo!
        app.sel = (0, 0);
        app.sel_end = (0, 1);
        app.clip_copy(false, &ctx);
        let merged_stamp = app.clipboard.clip_stamp.clone();

        app.sel = (2, 3);
        app.sel_end = (2, 3);
        app.dialogs.cell_sheet.ps_kind = 0; // All
        app.dialogs.cell_sheet.ps_op = 0;
        app.dialogs.cell_sheet.ps_transpose = false;
        app.dialogs.cell_sheet.ps_skip_blanks = false;
        app.paste_special_apply_text(&ctx, merged_stamp.clone());
        assert!(app.wb.sheet(0).merges.contains(&(2, 3, 2, 4)), "Paste Special All must copy merge");
        assert!(app.apply_undo(false));
        assert!(!app.wb.sheet(0).merges.contains(&(2, 3, 2, 4)), "Undo removes pasted merge");
        assert!(app.apply_undo(true));
        assert!(app.wb.sheet(0).merges.contains(&(2, 3, 2, 4)), "Redo restores pasted merge");

        // Multi-select Paste Special -> All copies merge to both blocks!
        app.sel = (4, 3);
        app.sel_end = (4, 4);
        app.doc.view.extra_sel = vec![(6, 3, 6, 4)];
        app.doc.view.bump_extra_sel_rev();
        app.paste_special_apply_text(&ctx, merged_stamp.clone());
        assert!(app.wb.sheet(0).merges.contains(&(4, 3, 4, 4)));
        assert!(app.wb.sheet(0).merges.contains(&(6, 3, 6, 4)));
        app.doc.view.extra_sel.clear();
        app.doc.view.bump_extra_sel_rev();

        // 2) Copying merged A1:B1 (anchor=10, slave=Empty) and PasteValues onto merged D1:E1 SUCCEEDS!
        app.sel = (0, 3);
        app.sel_end = (0, 4);
        app.clip_paste(true, merged_stamp);
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(10.0));
        assert_eq!(app.wb.sheet(0).value(0, 4), Value::Empty);
        assert!(app.wb.sheet(0).merges.contains(&(0, 3, 0, 4)));

        // 3) Copying unmerged A3:B3 ([100, 200]) and pasting values/ops onto intact merge D1:E1 REJECTS!
        app.sel = (2, 0);
        app.sel_end = (2, 1);
        app.clip_copy(false, &ctx);
        let unmerged_stamp = app.clipboard.clip_stamp.clone();

        // (a) Ctrl+Shift+V (PasteValues) onto D1:E1 -> rejected (non-blank 200 into slave E1)
        app.sel = (0, 3);
        app.sel_end = (0, 4);
        app.clip_paste(true, unmerged_stamp.clone());
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(10.0), "D1 untouched");
        assert_eq!(app.wb.sheet(0).value(0, 4), Value::Empty, "slave E1 must stay empty");
        assert!(app.status.contains("合并"), "{}", app.status);

        // (b) Paste Special -> Values onto D1:E1 -> rejected
        app.dialogs.cell_sheet.ps_kind = 1;
        app.dialogs.cell_sheet.ps_op = 0;
        app.paste_special_apply_text(&ctx, unmerged_stamp.clone());
        assert_eq!(app.wb.sheet(0).value(0, 4), Value::Empty);
        assert!(app.status.contains("合并"), "{}", app.status);

        // (c) Paste Special -> Add (ps_op=1) onto D1:E1 -> rejected
        app.dialogs.cell_sheet.ps_kind = 0;
        app.dialogs.cell_sheet.ps_op = 1;
        app.paste_special_apply_text(&ctx, unmerged_stamp.clone());
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(10.0));
        assert_eq!(app.wb.sheet(0).value(0, 4), Value::Empty);
        assert!(app.status.contains("合并"), "{}", app.status);

        // (d) paste_values_visible onto D1:E1 -> rejected
        app.paste_values_visible_ext(unmerged_stamp.clone(), None);
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(10.0));
        assert_eq!(app.wb.sheet(0).value(0, 4), Value::Empty);
        assert!(app.status.contains("合并"), "{}", app.status);

        // (e) Clicking a merge selects only its anchor: a single value goes there.
        app.sel = (2, 0);
        app.sel_end = (2, 0);
        app.clip_copy(false, &ctx);
        let scalar_stamp = app.clipboard.clip_stamp.clone();
        app.sel = (0, 3);
        app.sel_end = (0, 3);
        app.clip_paste(true, scalar_stamp.clone());
        assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(100.0), "{}", app.status);
        assert_eq!(app.wb.sheet(0).value(0, 4), Value::Empty);

        // (f) A selection that holds only the covered cell E1 is still a partial overlap.
        app.sel = (0, 4);
        app.sel_end = (0, 4);
        app.clip_paste(true, scalar_stamp);
        assert_eq!(app.wb.sheet(0).value(0, 4), Value::Empty);
        assert!(app.status.contains("部分合并"), "{}", app.status);
    }

    #[test]
    fn h24_h25_h27_single_pass_formula_translate_last_paste_merge_and_insert_copied_axis_merges() {
        use sheetcore::model::{Cell, Value};

        let _env = crate::test_env::TestEnv::new("h24-h25-h27-paste-fixes");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // [H-24] Single-pass formula translation:
        // Copy B2 (`=A2`), select backwards C2..=B2 (sel=(1,2), sel_end=(1,1)) or tile over A2:C2
        // where `self.sel = (1, 0)` would have prematurely turned `=A2` into `=#REF!`.
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(1, 0, Cell { value: Value::Number(5.0), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(5.0), formula: Some("=A2".into()) });
        }
        app.sel = (1, 1);
        app.sel_end = (1, 1);
        app.clip_copy(false, &ctx);
        let stamp_f = app.clipboard.clip_stamp.clone();

        // Select A2:C2 with sel=(1,0) -> A2 gets #REF!, B2 gets =A2 (NOT #REF!), C2 gets =B2 (NOT #REF!).
        app.sel = (1, 0);
        app.sel_end = (1, 2);
        app.clip_paste(false, stamp_f.clone());
        assert_eq!(app.wb.sheet(0).formula_of(1, 1), Some("=A2"), "B2 must not double-translate into #REF!");
        assert_eq!(app.wb.sheet(0).formula_of(1, 2), Some("=B2"), "C2 must not double-translate into #REF!");

        // Filtered anchor shift: copy A5 (`=A2`), filter rows 0..=3 hidden, paste at anchor B1 -> lands on B5 (`=B2`)!
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(4, 0, Cell { value: Value::Empty, formula: Some("=A2".into()) });
        }
        app.sel = (4, 0);
        app.sel_end = (4, 0);
        app.clip_copy(false, &ctx);
        let stamp_row5 = app.clipboard.clip_stamp.clone();
        for hr in 0..=3u32 {
            app.wb.sheet_mut(0).hidden_rows.insert(hr);
        }
        app.sel = (0, 1);
        app.sel_end = (0, 1);
        app.clip_paste(false, stamp_row5);
        assert_eq!(
            app.wb.sheet(0).formula_of(4, 1),
            Some("=B2"),
            "filtered anchor must translate in one pass without premature #REF!"
        );
        app.wb.sheet_mut(0).hidden_rows.clear();

        // [H-25] LastPasteState:
        // (a) Paste with merge_edit.is_some() must NOT install LastPasteState.
        {
            let sh = app.wb.sheet_mut(0);
            sh.merges.push((8, 0, 8, 1));
            sh.set(8, 0, Cell { value: Value::Text("M".into()), formula: None });
        }
        app.sel = (8, 0);
        app.sel_end = (8, 1);
        app.clip_copy(false, &ctx);
        let stamp_m = app.clipboard.clip_stamp.clone();
        app.sel = (10, 0);
        app.sel_end = (10, 0);
        app.clip_paste(false, stamp_m);
        assert!(
            app.editor.last_paste.is_none(),
            "LastPasteState must not be installed when paste modified merges"
        );

        // (b) Paste without merges installs LastPasteState with untranslated source formulas for Transpose!
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(12, 1, Cell { value: Value::Number(10.0), formula: None }); // B13
            sh.set(12, 2, Cell { value: Value::Number(20.0), formula: Some("=B13*2".into()) }); // C13
        }
        app.sel = (12, 1);
        app.sel_end = (12, 2);
        app.clip_copy(false, &ctx);
        let stamp_tr = app.clipboard.clip_stamp.clone();
        app.sel = (13, 1); // B14:C14
        app.sel_end = (13, 1);
        app.clip_paste(false, stamp_tr);
        let lp = app.editor.last_paste.as_ref().expect("non-merge paste installs LastPasteState");
        // Transposed position of C13 (src_i=0, src_j=1) placed at B15 (row 14, col 1):
        // dr = 14 - 12 = +2, dc = 1 - 2 = -1 -> `=A15*2`!
        let sheet_name = app.wb.sheet(0).name.clone();
        assert_eq!(
            lp.formula_for_target(0, 1, 14, 1, &sheet_name).as_deref(),
            Some("=A15*2")
        );

        // [H-27] insert_copied_axis with compacted clip.merges on non-deferred small clip
        // (source_rows=[0, 5, 6], compacted merge (1, 0, 2, 1) -> physical rows 5..=6 -> target 11..=12):
        let mut app2 = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app2.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("R0".into()), formula: None });
            sh.set(5, 0, Cell { value: Value::Text("M56".into()), formula: None });
            sh.merges.push((5, 0, 6, 1));
        }
        app2.clipboard.clip = Some(super::super::Clip {
            deferred: None,
            sheet: 0,
            rect: (0, 0, 6, sheetcore::sync::MAX_COLS - 1),
            cells: vec![
                vec![(Cell { value: Value::Text("R0".into()), formula: None }, 0)],
                vec![(Cell { value: Value::Text("M56".into()), formula: None }, 0)],
                vec![(Cell::default(), 0)],
            ],
            source_rows: Some(vec![0, 5, 6]),
            source_cols: None,
            merges: vec![(1, 0, 2, 1)], // compacted rows 1..=2 representing physical 5..=6
            cut: false,
        });
        app2.sel = (10, 0);
        app2.sel_end = (10, sheetcore::sync::MAX_COLS - 1);
        app2.insert_copied_axis(false);
        assert!(
            app2.wb.sheet(0).merges.contains(&(11, 0, 12, 1)),
            "insert_copied_axis must resolve compacted clip.merges via source_rows, got {:?}",
            app2.wb.sheet(0).merges
        );
    }

    #[test]
    fn v216_single_cell_paste_reaches_merged_cells_through_every_entry() {
        use crate::wps_menus::PasteMode;
        use sheetcore::model::{Cell, Value};

        let _env = crate::test_env::TestEnv::new("v216-single-cell-into-merge");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let text = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, text("one"));
            sh.set(4, 0, text("a"));
            sh.set(4, 1, text("b"));
            sh.merges.push((0, 3, 1, 4)); // D1:E2
        }
        let copy = |app: &mut SheetApp, from: (u32, u32), to: (u32, u32)| {
            app.sel = from;
            app.sel_end = to;
            app.clip_copy(false, &ctx);
            app.clipboard.clip_stamp.clone()
        };
        let select = |app: &mut SheetApp, end: (u32, u32)| {
            app.sel = (0, 3);
            app.sel_end = end;
        };
        let check = |app: &mut SheetApp, expected: &str, what: &str| {
            let sh = app.wb.sheet(0);
            assert_eq!(sh.value(0, 3), Value::Text(expected.into()), "{what}: {}", app.status);
            for (r, c) in [(0, 4), (1, 3), (1, 4)] {
                assert_eq!(sh.value(r, c), Value::Empty, "{what}: covered cell {r},{c}");
            }
            assert_eq!(sh.merges.to_vec(), vec![(0, 3, 1, 4)], "{what}");
            assert!(app.apply_undo(false), "{what}: {}", app.status);
            assert_eq!(app.wb.sheet(0).value(0, 3), Value::Empty, "{what}: undo");
        };

        // Clicking the merge selects D1 only; dragging selects all of D1:E2.
        for end in [(0, 3), (1, 4)] {
            select(&mut app, end);
            app.clip_paste(false, Some("typed elsewhere".into()));
            check(&mut app, "typed elsewhere", "plain text");

            let stamp = copy(&mut app, (0, 0), (0, 0));
            select(&mut app, end);
            app.clip_paste(true, stamp.clone());
            check(&mut app, "one", "paste values");

            for (kind, skip) in [(0, false), (1, false), (1, true), (2, false)] {
                app.dialogs.cell_sheet.ps_kind = kind;
                app.dialogs.cell_sheet.ps_op = 0;
                app.dialogs.cell_sheet.ps_transpose = false;
                app.dialogs.cell_sheet.ps_skip_blanks = skip;
                select(&mut app, end);
                app.paste_special_apply_text(&ctx, stamp.clone());
                check(&mut app, "one", &format!("special kind {kind} skip {skip}"));
            }
            app.dialogs.cell_sheet.ps_skip_blanks = false;

            select(&mut app, end);
            app.paste_values_visible_ext(stamp.clone(), None);
            check(&mut app, "one", "visible values");

            for mode in [PasteMode::Values, PasteMode::Formulas, PasteMode::NoBorders] {
                select(&mut app, end);
                app.apply_wps_paste_variant_rich(mode, stamp.clone(), None);
                check(&mut app, "one", "ribbon variant");
            }
        }

        // Multi-selection: the merge plus an ordinary cell.
        let stamp = copy(&mut app, (0, 0), (0, 0));
        select(&mut app, (1, 4));
        app.doc.view.extra_sel = vec![(3, 6, 3, 6)];
        app.doc.view.bump_extra_sel_rev();
        app.clip_paste(true, stamp);
        assert_eq!(app.wb.sheet(0).value(3, 6), Value::Text("one".into()), "{}", app.status);
        check(&mut app, "one", "multi selection");
        app.doc.view.extra_sel.clear();
        app.doc.view.bump_extra_sel_rev();
    }

    #[test]
    fn v216_ribbon_paste_variants_never_write_under_a_merge() {
        use crate::wps_menus::PasteMode;
        use sheetcore::model::{Cell, Value};

        let _env = crate::test_env::TestEnv::new("v216-ribbon-variants-merge");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            for (r, c, n) in [(0, 0, 10.), (0, 1, 20.), (1, 0, 30.), (1, 1, 40.)] {
                sh.set(r, c, Cell { value: Value::Number(n), formula: None });
            }
            sh.merges.push((0, 3, 1, 4)); // D1:E2
        }
        app.sel = (0, 0);
        app.sel_end = (1, 1);
        app.clip_copy(false, &ctx);
        let stamp = app.clipboard.clip_stamp.clone();
        let history = app.undo.depth();
        for mode in [
            PasteMode::Values,
            PasteMode::ValuesNumFmt,
            PasteMode::ValuesSourceFmt,
            PasteMode::Formulas,
            PasteMode::FormulasNumFmt,
            PasteMode::NoBorders,
            PasteMode::ColWidths,
        ] {
            // The full merge, then a block that cuts through it.
            for start in [(0, 3), (1, 3)] {
                app.sel = start;
                app.sel_end = (start.0 + 1, 4);
                app.apply_wps_paste_variant_rich(mode, stamp.clone(), None);
                assert!(app.status.contains("合并"), "{}", app.status);
                for (r, c) in [(0, 3), (0, 4), (1, 3), (1, 4), (2, 3)] {
                    assert_eq!(app.wb.sheet(0).value(r, c), Value::Empty);
                }
                assert_eq!(app.undo.depth(), history);
            }
        }
    }
}
