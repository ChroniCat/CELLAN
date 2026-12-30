//! Sparse and deferred range paste, including background XMLSS results.

use super::foreign::{self, Copied, Hold, PasteCommand, Reading, Stamp, Wants};
use crate::office_clipboard::RawTextRead;
use crate::{sheet_edit_target::SheetEditTarget, SheetApp};
use sheetcore::transfer::{
    CellTransferPlan, CellTransferPolicy, MappedRows, SourceAxis, TransferExecutionStrategy,
    TransferOpKind,
};
use sheetcore::{Cell, Value};
use std::sync::mpsc;

thread_local! {
    static SPARSE_OP_OVERRIDE: std::cell::Cell<Option<TransferOpKind>> = const { std::cell::Cell::new(None) };
}

type ParsedPaste = Result<sheetcore::clipboard_xmlss::SparseBlock, String>;

pub(super) enum BackgroundPastePayload {
    Xmlss(sheetcore::clipboard_xmlss::SparseBlock),
    Html(crate::office_clipboard::OfficeBlock),
    HtmlTruncated(crate::office_clipboard::HtmlLimitKind),
    Tsv(super::text::ClipTable),
    /// A large table that is already written into a snapshot of the sheet.
    Landed(super::text::ClipTable, Box<super::landing::Landed>),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PasteSpecialBgConfig {
    pub(super) ps_kind: u8,
    pub(super) ps_op: u8,
    pub(super) ps_transpose: bool,
    pub(super) ps_skip_blanks: bool,
}

enum BackgroundPasteReceiver {
    Xmlss(mpsc::Receiver<ParsedPaste>),
    Payload(mpsc::Receiver<Result<BackgroundPastePayload, String>>),
    ReadyTsv(super::text::ClipTable, Option<Box<super::landing::Landed>>),
    ForceExternal,
    /// Another program is still preparing what it copied.
    Reading(Reading),
}

pub(crate) struct BackgroundPaste {
    target: SheetEditTarget,
    sel_end: (u32, u32),
    extra_sel: Vec<crate::grid::CellRect>,
    nav_rect: Option<crate::grid::CellRect>,
    gate: crate::bg_gate::CoordGate,
    values_only: bool,
    special: Option<PasteSpecialBgConfig>,
    /// Newest local change when the paste was asked for, kept when the data comes from another
    /// program. The paste belongs before every later change, so with one it is dropped.
    before_edit: Option<Option<u64>>,
    result: BackgroundPasteReceiver,
}

impl BackgroundPaste {
    pub(crate) fn is_pending(&self) -> bool {
        !matches!(
            self.result,
            BackgroundPasteReceiver::ReadyTsv(..) | BackgroundPasteReceiver::ForceExternal
        )
    }

    pub(super) fn is_reading(&self) -> bool {
        matches!(self.result, BackgroundPasteReceiver::Reading(_))
    }

    pub(super) fn reading(app: &SheetApp, reading: Reading) -> Self {
        Self {
            before_edit: Some(app.undo.top_undo_id()),
            ..Self::here(app, BackgroundPasteReceiver::Reading(reading))
        }
    }

    /// A paste into the current selection.
    fn here(app: &SheetApp, result: BackgroundPasteReceiver) -> Self {
        let gate = crate::bg_gate::CoordGate::sheet(app.doc_uid, &app.wb, app.sheet_idx)
            .unwrap_or_else(|| crate::bg_gate::CoordGate::workbook(app.doc_uid, &app.wb));
        Self {
            target: SheetEditTarget::current(app, app.sel),
            sel_end: app.sel_end,
            extra_sel: app.doc.view.extra_sel.clone(),
            nav_rect: app.interaction.nav_rect,
            gate,
            values_only: false,
            special: None,
            // Parsing what was read is still the same paste.
            before_edit: foreign::is_ordered().then(|| app.undo.top_undo_id()),
            result,
        }
    }

    pub(super) fn ready_tsv(
        app: &SheetApp,
        table: super::text::ClipTable,
        landed: Option<Box<super::landing::Landed>>,
    ) -> Self {
        Self::here(app, BackgroundPasteReceiver::ReadyTsv(table, landed))
    }

    pub(super) fn take_ready_tsv(
        slot: &mut Option<Self>,
    ) -> Option<(super::text::ClipTable, Option<Box<super::landing::Landed>>)> {
        if matches!(
            slot.as_ref().map(|p| &p.result),
            Some(BackgroundPasteReceiver::ReadyTsv(..))
        ) {
            match slot.take().map(|p| p.result) {
                Some(BackgroundPasteReceiver::ReadyTsv(table, landed)) => Some((table, landed)),
                _ => None,
            }
        } else {
            None
        }
    }

    pub(super) fn force_external(app: &SheetApp) -> Self {
        Self::here(app, BackgroundPasteReceiver::ForceExternal)
    }

    pub(super) fn take_force_external(slot: &mut Option<Self>) -> bool {
        if matches!(
            slot.as_ref().map(|p| &p.result),
            Some(BackgroundPasteReceiver::ForceExternal)
        ) {
            *slot = None;
            true
        } else {
            false
        }
    }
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

    pub(super) fn append_format_rects(
        &self,
        req: &mut crate::tx_exec::AccessRequirements,
        left: u32,
        right: u32,
    ) {
        req.format_cell_rects.extend(self.rects(left, right));
    }
}

impl SheetApp {
    pub(crate) fn begin_background_paste(&mut self, values_only: bool) -> mpsc::Sender<ParsedPaste> {
        let (tx, result) = mpsc::channel();
        self.clipboard.bg_paste = Some(BackgroundPaste {
            values_only,
            ..BackgroundPaste::here(self, BackgroundPasteReceiver::Xmlss(result))
        });
        tx
    }

    pub(super) fn begin_background_paste_payload(
        &mut self,
        values_only: bool,
        special: Option<PasteSpecialBgConfig>,
    ) -> mpsc::Sender<Result<BackgroundPastePayload, String>> {
        let (tx, result) = mpsc::channel();
        self.clipboard.bg_paste = Some(BackgroundPaste {
            values_only,
            special,
            ..BackgroundPaste::here(self, BackgroundPasteReceiver::Payload(result))
        });
        tx
    }

    /// Writes a large text table on a worker. The paste command runs again with the result and
    /// checks everything anew before it takes the cells over.
    pub(super) fn write_text_in_background(
        &mut self,
        table: super::text::ClipTable,
        target: sheetcore::matrix_write::MatrixTarget,
        mapping: Option<MappedRows>,
        values_only: bool,
    ) {
        let (before, styles) = (self.wb.sheet(target.sheet).clone(), self.wb.styles.clone());
        let tx = self.begin_background_paste_payload(values_only, None);
        self.status = crate::i18n::pick(
            "正在后台写入粘贴内容…（按 Esc 取消）",
            "Writing the pasted cells in the background… (press Esc to cancel)",
        )
        .into();
        crate::bg_gate::spawn_named("cellan-clipboard-land", move || {
            let landed = Box::new(super::landing::Landed::write(
                &table, target, mapping, before, styles,
            ));
            let _ = tx.send(Ok(BackgroundPastePayload::Landed(table, landed)));
        });
    }

    /// Starts reading another program's copy for `command`. `true`: the command is waiting for
    /// it, so the caller stops here. `false`: the clipboard can be read right away.
    pub(crate) fn paste_waits_for_clipboard(&mut self, command: impl FnOnce() -> PasteCommand) -> bool {
        if foreign::running() || !foreign::copied_elsewhere() {
            return false;
        }
        if self.clipboard.bg_paste.as_ref().is_some_and(BackgroundPaste::is_reading) {
            self.set_status_warn(crate::i18n::pick(
                "上一次粘贴还在读取剪贴板，请稍候；按 Esc 可取消",
                "The previous paste is still reading the clipboard; press Esc to cancel it",
            ));
            return true;
        }
        let command = command();
        // A copy made here can only be told apart by its text when no number was kept for it.
        let compares = self.clipboard.clip.is_some() && self.clipboard.clip_seq.is_none();
        let wants = match &command {
            PasteCommand::Paste { values_only, .. } => {
                Wants { html: !values_only, text: compares, ..Wants::TABLES }
            }
            PasteCommand::Special(_) => Wants { text: compares, ..Wants::TABLES },
            // Asked for at once by these, before they look for a table.
            PasteCommand::ValuesVisible | PasteCommand::Variant(_) => {
                Wants { text: true, ..Wants::TABLES }
            }
            PasteCommand::Link => Wants::TEXT,
            PasteCommand::Picture => Wants { picture: true, ..Wants::TEXT },
        };
        self.start_reading(command, wants, Stamp::now());
        true
    }

    fn start_reading(&mut self, command: PasteCommand, wants: Wants, stamp: Stamp) {
        self.clipboard.bg_paste =
            Some(BackgroundPaste::reading(self, Reading::start(command, wants, stamp)));
        self.status = crate::i18n::pick(
            "正在读取剪贴板…（按 Esc 取消）",
            "Reading the clipboard… (press Esc to cancel)",
        )
        .into();
    }

    /// Gives up a paste that is still waiting for its data. The worker may go on waiting for the
    /// other program; nobody listens to it any more.
    pub(crate) fn cancel_waiting_paste(&mut self) -> bool {
        if !self.clipboard.bg_paste.as_ref().is_some_and(BackgroundPaste::is_pending) {
            return false;
        }
        self.clipboard.bg_paste = None;
        self.status = crate::i18n::pick("已取消粘贴", "Paste cancelled").into();
        true
    }

    /// Runs the waiting command on what the worker read. The caller has checked the target and
    /// restored the selection the command was given for.
    pub(super) fn run_waiting_paste(&mut self, reading: Reading, (copied, stamp): (Copied, Stamp)) {
        let Reading { command, wants, .. } = reading;
        if Stamp::now() != stamp {
            self.set_status_warn(foreign::changed_message());
            return;
        }
        let too_large = match &copied.text {
            Some(Some(RawTextRead::TooLarge { actual_bytes, limit_bytes })) => {
                Some((*actual_bytes, *limit_bytes))
            }
            _ => None,
        };
        // These two take the text as it is and would report an empty clipboard.
        if let Some((actual, limit)) = too_large
            && matches!(command, PasteCommand::ValuesVisible | PasteCommand::Variant(_))
            && !copied.has_xml
            && !copied.has_html
        {
            self.set_status_warn(super::paste::format_tsv_size_limit_msg(actual, limit));
            return;
        }
        let undo_before = self.undo.top_undo_id();
        let hold = Hold::new(copied);
        let ctx = eframe::egui::Context::default();
        match command.clone() {
            PasteCommand::Paste { values_only, text } => self.clip_paste(values_only, text),
            PasteCommand::Special(options) => {
                self.with_paste_special_options(options, |app| app.paste_special_apply(&ctx));
            }
            PasteCommand::ValuesVisible => self.paste_values_visible(&ctx),
            PasteCommand::Variant(mode) => self.apply_wps_paste_variant(&ctx, mode),
            PasteCommand::Link => self.paste_link(),
            PasteCommand::Picture => self.paste_as_picture(&ctx),
        }
        drop(hold);
        // The table that was read turned out to be unusable, so the command went on to a format
        // nobody had asked for. Read all of them and let it choose again.
        if foreign::missed_a_format()
            && wants.tables
            && !wants.all
            && self.undo.top_undo_id() == undo_before
            && !self.clipboard.bg_paste.as_ref().is_some_and(BackgroundPaste::is_pending)
        {
            self.start_reading(command, Wants { text: true, all: true, ..wants }, stamp);
        }
    }

    pub(crate) fn poll_background_paste(&mut self) {
        enum Arrived {
            Parsed(BackgroundPastePayload),
            Read((Copied, Stamp)),
        }
        let Some(paste) = &self.clipboard.bg_paste else { return };
        let recv_res = match &paste.result {
            BackgroundPasteReceiver::Xmlss(rx) => rx
                .try_recv()
                .map(|res| res.map(|block| Arrived::Parsed(BackgroundPastePayload::Xmlss(block)))),
            BackgroundPasteReceiver::Payload(rx) => {
                rx.try_recv().map(|res| res.map(Arrived::Parsed))
            }
            BackgroundPasteReceiver::Reading(reading) => {
                reading.result.try_recv().map(|res| res.map(Arrived::Read))
            }
            BackgroundPasteReceiver::ReadyTsv(..) | BackgroundPasteReceiver::ForceExternal => {
                self.clipboard.bg_paste = None;
                return;
            }
        };
        let result = match recv_res {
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
        if self.editing.is_some() || !self.finish_edit_for_selection_command() {
            self.status = "正在编辑单元格，已取消后台粘贴".into();
            return;
        }
        let valid = !self.workspace.show_start
            && paste.gate.matches_sheet(self.doc_uid, &self.wb) == Some(self.sheet_idx)
            && self.sheet_idx == paste.target.sheet
            && paste.target.valid(self)
            && !self.doc.collab.in_snapshot
            && self.net.as_ref().is_none_or(|net| net.is_live())
            && !self.net.as_ref().is_some_and(crate::net::Net::pending_structure);
        let values_only = paste.values_only;
        let special = paste.special;
        if !valid {
            self.status = "目标工作表或行列结构已改变，已取消后台粘贴".into();
            return;
        }
        if paste.before_edit.is_some_and(|top| top != self.undo.top_undo_id()) {
            self.set_status_warn(crate::i18n::pick(
                "读取剪贴板期间已有新的修改，已取消后台粘贴，请重新粘贴",
                "The workbook was changed while the clipboard was being read; paste cancelled, please paste again",
            ));
            return;
        }
        // Reading and parsing may each finish in a different frame. Apply the entire
        // original selection at both boundaries, even when it had no extra ranges.
        let moved = self.sel != paste.target.at || self.sel_end != paste.sel_end
            || self.interaction.nav_rect != paste.nav_rect || self.doc.view.extra_sel != paste.extra_sel;
        let previous = if moved {
            self.doc.view.bump_extra_sel_rev();
            (
                std::mem::replace(&mut self.sel, paste.target.at),
                std::mem::replace(&mut self.sel_end, paste.sel_end),
                std::mem::replace(&mut self.interaction.nav_rect, paste.nav_rect),
                std::mem::replace(&mut self.doc.view.extra_sel, paste.extra_sel),
            )
        } else {
            (paste.target.at, paste.sel_end, paste.nav_rect, paste.extra_sel)
        };
        let _ordered = paste.before_edit.is_some().then(foreign::Ordered::enter);
        let applied = match (result, paste.result) {
            (Ok(Arrived::Read(copied)), BackgroundPasteReceiver::Reading(reading)) => {
                self.run_waiting_paste(reading, copied);
                true
            }
            (Ok(Arrived::Parsed(payload)), _) => self.apply_background_payload(payload, values_only, special),
            (Err(e), BackgroundPasteReceiver::Reading(_)) => {
                self.set_status_warn(e);
                false
            }
            (Err(e), _) => {
                self.status = format!("粘贴解析失败：{e}");
                false
            }
            (Ok(Arrived::Read(_)), _) => false,
        };
        if moved || !applied {
            (self.sel, self.sel_end, self.interaction.nav_rect, self.doc.view.extra_sel) = previous;
            self.doc.view.bump_extra_sel_rev();
        }
    }

    fn apply_background_payload(
        &mut self,
        payload: BackgroundPastePayload,
        values_only: bool,
        special: Option<PasteSpecialBgConfig>,
    ) -> bool {
        if values_only && !self.clipboard_values_ready() {
            return false;
        }
        let prior_clock = self.doc.collab.peer.as_ref().map(|p| p.clock);
        let applied = if let Some(cfg) = special {
            self.apply_paste_special_bg_payload(cfg, payload)
        } else {
            match payload {
                BackgroundPastePayload::Xmlss(sparse) => self.paste_sparse_xmlss_ext(&sparse, values_only),
                BackgroundPastePayload::Html(block) => self.paste_office_block(&block),
                BackgroundPastePayload::HtmlTruncated(limit) => {
                    self.report_html_clipboard_limit(limit);
                    false
                }
                BackgroundPastePayload::Tsv(_) | BackgroundPastePayload::Landed(..) => {
                    let (table, landed) = match payload {
                        BackgroundPastePayload::Landed(table, landed) => (table, Some(landed)),
                        BackgroundPastePayload::Tsv(table) => (table, None),
                        _ => unreachable!("matched above"),
                    };
                    let undo_before = self.undo.top_undo_id();
                    self.clipboard.bg_paste = Some(BackgroundPaste::ready_tsv(self, table, landed));
                    self.clip_paste(values_only, None);
                    let _ = BackgroundPaste::take_ready_tsv(&mut self.clipboard.bg_paste);
                    self.undo.top_undo_id() != undo_before
                }
            }
        };
        if applied && let (Some(first), Some(peer)) = (prior_clock, self.doc.collab.peer.as_ref()) {
            self.track_deferred_paste(first, peer.clock);
        }
        applied
    }

    /// 内部延迟大选区（含超 50 万格稀疏区域与筛选可见行）稀疏粘贴路径：
    /// 零空格稠密物化、完整记录稀疏 `CellDelta` 并将 `self.last_paste` 置 `None`。
    pub(crate) fn paste_deferred_sparse_for_op(&mut self, op: TransferOpKind) {
        struct SparseOpGuard(Option<TransferOpKind>);
        impl Drop for SparseOpGuard {
            fn drop(&mut self) {
                SPARSE_OP_OVERRIDE.with(|slot| slot.set(self.0));
            }
        }
        let prev = SPARSE_OP_OVERRIDE.with(|slot| slot.replace(Some(op)));
        let _guard = SparseOpGuard(prev);
        self.paste_deferred_sparse(op == TransferOpKind::PasteValues);
    }

    /// Adds one entry to the version history for the paste that was just committed.
    fn record_deferred_paste(&mut self, label: &str, si: usize, before: &sheetcore::Sheet) {
        let Some((cells, total)) =
            self.undo.top_cow_batch_changes(sheetcore::revision::MAX_CELLS)
        else {
            return;
        };
        let after = self.wb.sheet(si);
        let cell = |sh: &sheetcore::Sheet, r, c| sh.get(r, c).map(|v| v.into_owned()).unwrap_or_default();
        let sample: Vec<_> = cells
            .into_iter()
            .filter(|&(sheet, ..)| sheet == si)
            .map(|(sheet, row, col)| sheetcore::undo::CellDelta {
                dynamic: None,
                sheet,
                row,
                col,
                before: cell(before, row, col),
                after: cell(after, row, col),
                before_style: before.style_of(row, col),
                after_style: after.style_of(row, col),
            })
            .collect();
        self.record_cow_batch_revision_and_audit(label, si, before, &sample, total);
    }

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
        let op = SPARSE_OP_OVERRIDE
            .with(|slot| slot.take())
            .unwrap_or_else(|| TransferOpKind::for_paste(clip_cut, values_only, false));
        let policy = CellTransferPolicy::for_op(op);
        if policy.writes_cells() && !policy.evaluates_formulas_to_values()
            && let Some(reason) = self.computed_image_conflict() {
            self.status = reason.into();
            return;
        }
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
        let Some(spills) = self.projected_clip_spills(true, &plan) else { return };
        let target_rect = (r, c, dest_rows.at(h - 1), c + w - 1);
        if self.rect_overlaps_any_pivot(si, target_rect) {
            self.status = "不能粘贴覆盖数据透视表区域".into();
            return;
        }
        let movement = self.clipboard.clip.as_ref().filter(|clip| clip.cut)
            .map(|clip| super::cut::CutRange::new(clip, &self.wb, si, (r,c),
                dest_rows.filtered.then(|| (0..h).map(|i|dest_rows.at(i)).collect())));
        let native = match self.native_bindings_for_paste(&plan, !clip_cut) {
            Ok(p) => p,
            Err(message) => {
                self.status = message.into();
                return;
            }
        };
        if policy.writes_comments() {
            let (clip_notes, clip_threads) = self
                .clipboard
                .clip
                .as_ref()
                .map(|clip| self.resolve_clip_notes_for_paste(clip))
                .unwrap_or_default();
            let dst_sh = self.wb.sheet(si);
            let dst_has_comments = super::notes::comment_targets(
                dst_sh, Some(dest_rows.as_mapped()), c, target_rect.3,
            ).next().is_some();
            let src_has_comments = clip_cut && {
                let src_sh = self.wb.sheet(clip_sheet);
                let in_src = |k: &sheetcore::model::CellRef| {
                    (clip_rect.0..=clip_rect.2).contains(&k.row)
                        && (clip_rect.1..=clip_rect.3).contains(&k.col)
                        && clip_source_rows
                            .as_deref()
                            .is_none_or(|rows| rows.binary_search(&k.row).is_ok())
                };
                src_sh.notes.keys().any(in_src) || src_sh.threads.keys().any(in_src)
            };
            let comment_lbl = if clip_cut { "剪切粘贴" } else { "粘贴" };
            if !clip_notes.is_empty() || !clip_threads.is_empty() || dst_has_comments {
                if !self.write_preflight_on_op(
                    si,
                    &[],
                    comment_lbl,
                    Some(sheetcore::protection::ProtOp::EditObjects),
                ) {
                    return;
                }
            }
            if src_has_comments
                && !self.write_preflight_on_op(
                    clip_sheet,
                    &[],
                    comment_lbl,
                    Some(sheetcore::protection::ProtOp::EditObjects),
                )
            {
                return;
            }
            if self.net.as_ref().is_some_and(|net| !net.supports_thread_changes()) {
                let carries_threads = !clip_threads.is_empty();
                if !self.thread_change_allowed(carries_threads) || !dest_rows.rects(c, target_rect.3).all(|rect| self.thread_rects_allowed(si, &[rect]))
                    || (clip_cut && !self.thread_rects_allowed(clip_sheet, &[clip_rect])) { return; }
            }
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
        let write_target_styles = self.write_paste_styles(si, &policy);
        let preserve_protection_flags = policy.writes_styles()
            && self
                .wb
                .sheet(si)
                .protection
                .as_ref()
                .is_some_and(|p| p.sheet);
        // Stream into a local CoW batch or a draft for the room transaction:
        // stream directly from `range.book().sheet(0)` without building a multi-million-entry
        // `BTreeSet` + intermediate `Vec` in `sparse_entries_with_limit(None)`.
        if streaming_cow {
            let full_column_styles =
                plan.replaces_full_column_styles() && !preserve_protection_flags;
            let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
            if policy.writes_cells() {
                dest_rows.append_content_rects(&mut req, c, target_rect.3);
            } else if policy.writes_styles() {
                dest_rows.append_format_rects(&mut req, c, target_rect.3);
            }
            if target_format_needed {
                req = req.with_format_cells();
            }
            if native.assigns_picture() { req = req.with_edit_objects(); }
            if !self.preflight_paste_access(&req, "粘贴") {
                return;
            }
            let Ok(mut array_edit) = self.paste_array_edit(si, &[], &req.content_rects) else {
                return;
            };
            if let Err(msg) = spills.add_copied_arrays(si, self.wb.sheet(si), &mut array_edit, in_room) { self.status = msg.into(); return; }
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
                if !self.wb.sheet(si).merges.is_empty() {
                    let cuts: Vec<(u32, u32, u32, u32)> = dest_rows.rects(c, target_rect.3).collect();
                    let dst_sh = self.wb.sheet(si);
                    let src_sh = range.book().sheet(0);
                    let vis_map_check: Option<HashMap<u32, u32>> = range.visible_rows().map(|rows| {
                        rows.iter()
                            .enumerate()
                            .map(|(idx, &row)| (row, idx as u32))
                            .collect()
                    });
                    let unfiltered_check = !dest_rows.filtered && vis_map_check.is_none();
                    if let Err(msg) = super::validate_intact_destination_merges(
                        dst_sh,
                        &cuts,
                        policy.writes_cells(),
                        || {
                            for (k, view) in src_sh.iter_rect_views(clip_rect) {
                                if view.is_blank() {
                                    continue;
                                }
                                let rr = if unfiltered_check {
                                    r + (k.row - sr1)
                                } else {
                                    let Some(rel_r) = vis_map_check
                                        .as_ref()
                                        .map_or(Some(k.row - sr1), |m| m.get(&k.row).copied())
                                    else {
                                        continue;
                                    };
                                    dest_rows.at(rel_r)
                                };
                                let cc = c + (k.col - sc1);
                                if let Some((mr1, mc1, _, _)) = dst_sh.merge_at(rr, cc)
                                    && (rr, cc) != (mr1, mc1)
                                {
                                    return true;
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
            let carries_cell_images = policy.writes_cells()
                && !policy.evaluates_formulas_to_values()
                && self.is_cross_doc_clip()
                && !range.cell_images().is_empty();
            let needs_receipt = native.changed() || room_columns || carries_cell_images || array_edit.is_some();
            let maybe_linked = self.is_cross_doc_clip() && !policy.clears_source()
                && ((policy.writes_cells() && !policy.evaluates_formulas_to_values() && range.book().sheet(0).has_formulas())
                    || carry_cf || carry_dv);
            let room_original = self.room_paste_original(needs_receipt || maybe_linked);
            let before_sheet = self.wb.sheet(si).clone();
            if let Some(edit) = &merge_edit {
                if edit.apply(&mut self.wb.sheets, true).is_none() {
                    self.status = "粘贴区域中的合并单元格相互冲突".into();
                    return;
                }
            }
            // Clear and write through the same streaming transaction. Full-column
            // replacements supply their own defaults and sparse overrides below.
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
            let before_links = self.wb.capture_external_links();
            let was_shared_links = self.only_shared_cell_edits();
            let mut cross_book = ((policy.writes_cells() && !policy.evaluates_formulas_to_values()) || carry_cf || carry_dv)
                .then(|| self.cross_book_session_for_deferred(&range))
                .flatten();
            let mut fill_cache = sheetcore::refs::FillFormulas::default();
            let unfiltered_contiguous = !dest_rows.filtered && vis_map.is_none();
            let src_has_formulas =
                policy.writes_cells() && !policy.evaluates_formulas_to_values() && src_sh.has_formulas();
            {
                let dst_sh = self.wb.sheet_mut(si);
                if full_column_styles {
                    if policy.writes_cells() {
                        dst_sh.clear_cells_rect(r, c, target_rect.2, target_rect.3);
                    }
                } else if !preserve_protection_flags {
                    if policy.writes_styles()
                        && !in_room
                        && c == 0
                        && w == sheetcore::sync::MAX_COLS
                    {
                        // Drop old whole-row defaults before the reset creates explicit masks.
                        for run in dest_rows.as_mapped().runs() {
                            dst_sh.set_row_style_range(run.phys_start, run.phys_end, 0);
                        }
                    }
                    dest_rows.clear(dst_sh, c, target_rect.3, &policy);
                } else if policy.writes_cells() {
                    for run in dest_rows.as_mapped().runs() {
                        dst_sh.clear_cells_rect(run.phys_start, c, run.phys_end, target_rect.3);
                    }
                }
                for (k, view) in policy
                    .writes_cells()
                    .then(|| src_sh.iter_rect_views(clip_rect))
                    .into_iter()
                    .flatten()
                {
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
                            let nf: std::sync::Arc<str> = if let Some(cb) = cross_book.as_mut() {
                                cb.translate_and_rewrite(
                                    f,
                                    row_shift,
                                    dc,
                                    &target_sheet_name,
                                    &mut fill_cache,
                                )
                                .into()
                            } else if !f.contains('!') {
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
            } else if write_target_styles && preserve_protection_flags {
                self.wb.paste_protected_deferred_format_runs(
                    si,
                    &before_sheet,
                    src_sh,
                    &range.book().styles,
                    clip_rect,
                    r,
                    c,
                    dest_rows.as_mapped(),
                    unfiltered_contiguous,
                    range.visible_rows(),
                    &map_row,
                );
            } else if write_target_styles {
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
                // In source order a row overrides column defaults. Map runs, not individual
                // cells. Explicit cell overrides (including General) are copied last.
                for span in src_sh.row_styles.spans_in_range(sr1, sr2) {
                    let Some((lo, hi)) = sheetcore::transfer::compact_axis_range(
                        span.start,
                        span.end,
                        (sr1, sr2),
                        range.visible_rows(),
                    ) else {
                        continue;
                    };
                    let mapped = map_sid(&mut self.wb.styles, span.style_id);
                    let dst_sh = self.wb.sheet_mut(si);
                    for (first, last) in dest_rows.as_mapped().physical_runs(lo, hi) {
                        if !in_room && c == 0 && w == sheetcore::sync::MAX_COLS {
                            dst_sh.clear_explicit_styles_in_rect(first, c, last, target_rect.3);
                            dst_sh.set_row_style_range(first, last, mapped);
                        } else {
                            dst_sh.set_style_rect(first, c, last, target_rect.3, mapped);
                        }
                    }
                }
                drop(map_sid);
                let vis_rows_slice = range.visible_rows();
                self.wb.paste_deferred_style_runs_from(
                    si,
                    src_sh,
                    src_styles,
                    clip_rect,
                    r,
                    c,
                    unfiltered_contiguous,
                    vis_rows_slice,
                    |src_r| map_row(src_r).map(|rel| dest_rows.at(rel)),
                    &mut style_map,
                );
            }
            self.install_copied_character_data(&plan, self.clipboard.clip_metadata_captured, &native);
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
            let copied = self.bind_clip_rules(carry_cf, carry_dv, cross_book.as_mut());
            if carry_cf {
                self.clipboard.clip_cf.paste_plan(self.wb.sheet_mut(si), &plan);
            }
            if carry_dv {
                self.clipboard.clip_dv.paste_plan(self.wb.sheet_mut(si), &plan);
            }
            self.restore_clip_rules(copied);
            self.install_overwrite_arrays(si, array_edit.as_ref(), &spills);
            if let Some(original) = room_original.filter(|_| needs_receipt
                || cross_book.as_ref().is_some_and(|cb| cb.has_staged_links())) {
                if let Some(cb) = cross_book.as_ref() {
                    let _ = self.stage_cross_book_cell_images(cb);
                }
                self.submit_room_paste_with_sources(original, false, None, [], cross_book);
                return;
            }
            let img_stage = cross_book
                .as_ref()
                .and_then(|cb| self.stage_cross_book_cell_images(cb));
            if let Some(cb) = cross_book {
                self.commit_cross_book_links(cb, before_links, was_shared_links);
            }
            let label = match policy.op {
                TransferOpKind::PasteValues => "粘贴数值",
                TransferOpKind::PasteFormulas => "粘贴公式",
                TransferOpKind::PasteFormats => "粘贴格式",
                _ => "粘贴",
            };
            let recalc = if policy.writes_cells() || self.wb.precision_as_displayed {
                sheetcore::tx::RecalcScope::Full
            } else {
                sheetcore::tx::RecalcScope::None
            };
            let committed = self.commit_cow_batch_tx(
                label,
                si,
                &before_sheet,
                (si, r, c),
                recalc,
                carry_cf || carry_dv || merge_edit.is_some() || array_edit.is_some(),
            );
            if committed.is_some() {
                self.record_deferred_paste(label, si, &before_sheet);
            }
            if let Some(stage) = img_stage {
                if let Some(entry_id) = committed {
                    self.finalize_staged_cell_images(entry_id, stage);
                } else {
                    self.rollback_staged_cell_images(stage);
                }
            }
            self.editor.last_paste = None;
            self.status = format!("已粘贴 {h} 行 × {w} 列");
            crate::recalc_sched::dispose_large_value(before_sheet);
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
            if policy.writes_cells() {
                dest_rows.append_content_rects(&mut req, c, target_rect.3);
            } else if policy.writes_styles() {
                dest_rows.append_format_rects(&mut req, c, target_rect.3);
            }
            if target_format_needed {
                req = req.with_format_cells();
            }
            if native.assigns_picture() { req = req.with_edit_objects(); }
            if !self.preflight_paste_access(&req, "粘贴") {
                return;
            }
            let Ok(mut array_edit) = self.paste_array_edit(si, &[], &req.content_rects) else {
                return;
            };
            if let Err(msg) = spills.add_copied_arrays(si, self.wb.sheet(si), &mut array_edit, in_room) { self.status = msg.into(); return; }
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
                if !self.wb.sheet(si).merges.is_empty() {
                    let cuts: Vec<(u32, u32, u32, u32)> = dest_rows.rects(c, target_rect.3).collect();
                    let dst_sh = self.wb.sheet(si);
                    if let Err(msg) = super::validate_intact_destination_merges(
                        dst_sh,
                        &cuts,
                        policy.writes_cells(),
                        || {
                            sparse_entries.iter().any(|(rel_r, rel_c, _, cell_opt, _)| {
                                cell_opt.as_ref().is_some_and(|cell| !cell.is_blank()) && {
                                    let rr = dest_rows.at(*rel_r);
                                    let cc = c + *rel_c;
                                    dst_sh
                                        .merge_at(rr, cc)
                                        .is_some_and(|(mr1, mc1, _, _)| (rr, cc) != (mr1, mc1))
                                }
                            })
                        },
                    ) {
                        self.status = msg.into();
                        return;
                    }
                }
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
            let mut prot_cache: HashMap<(bool, bool, u16), u16> = HashMap::new();
            if preserve_protection_flags {
                self.wb.apply_protected_format_reset_rows(
                    si,
                    &before_sheet,
                    c,
                    target_rect.3,
                    dest_rows.as_mapped(),
                );
            }
            let target_sheet_name = self.wb.sheet(si).name.clone();
            let mut style_map: HashMap<u16, u16> = HashMap::new();
            let before_links = self.wb.capture_external_links();
            let was_shared_links = self.only_shared_cell_edits();
            let mut cross_book = ((policy.writes_cells() && !policy.evaluates_formulas_to_values()) || carry_cf || carry_dv)
                .then(|| self.cross_book_session_for_deferred(&range))
                .flatten();
            let mut fill_cache = sheetcore::refs::FillFormulas::default();
            for (rel_r, rel_c, src_r, cell_opt, src_sid) in sparse_entries {
                let rr = dest_rows.at(rel_r);
                let cc = c + rel_c;
                if policy.writes_cells() && let Some(mut cell) = cell_opt {
                    if !policy.evaluates_formulas_to_values() {
                        let row_shift = rr as i64 - src_r as i64;
                        if let Some(f) = cell.formula.as_deref() {
                            let nf: std::sync::Arc<str> = if let Some(cb) = cross_book.as_mut() {
                                cb.translate_and_rewrite(
                                    f,
                                    row_shift,
                                    dc,
                                    &target_sheet_name,
                                    &mut fill_cache,
                                )
                                .into()
                            } else if !f.contains('!') {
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
                    let mapped_sid = if preserve_protection_flags {
                        let old_sid = before_sheet.style_of(rr, cc);
                        self.wb.protected_format_id(old_sid, mapped_sid, &mut prot_cache)
                    } else {
                        mapped_sid
                    };
                    self.wb.sheet_mut(si).set_style(rr, cc, mapped_sid);
                }
            }
            self.install_copied_character_data(&plan, self.clipboard.clip_metadata_captured, &native);
            if policy.writes_comments() {
                let (notes, threads) = self.resolve_clip_notes_for_paste(self.clipboard.clip.as_ref().unwrap());
                self.apply_pasted_notes(si, (r,c), Some(super::notes::NoteRows::Sparse(&dest_rows)),
                    h, w, h, w, &notes, &threads, None);
            }
            let copied = self.bind_clip_rules(carry_cf, carry_dv, cross_book.as_mut());
            if carry_cf {
                self.clipboard.clip_cf.paste_plan(self.wb.sheet_mut(si), &plan);
            }
            if carry_dv {
                self.clipboard.clip_dv.paste_plan(self.wb.sheet_mut(si), &plan);
            }
            self.restore_clip_rules(copied);
            self.install_overwrite_arrays(si, array_edit.as_ref(), &spills);
            let img_stage = cross_book
                .as_ref()
                .and_then(|cb| self.stage_cross_book_cell_images(cb));
            if let Some(cb) = cross_book {
                self.commit_cross_book_links(cb, before_links, was_shared_links);
            }
            let label = match policy.op {
                TransferOpKind::PasteValues => "粘贴数值",
                TransferOpKind::PasteFormulas => "粘贴公式",
                TransferOpKind::PasteFormats => "粘贴格式",
                _ => "粘贴",
            };
            let recalc = if policy.writes_cells() || self.wb.precision_as_displayed {
                sheetcore::tx::RecalcScope::Full
            } else {
                sheetcore::tx::RecalcScope::None
            };
            let committed = self.commit_cow_batch_tx(
                label,
                si,
                &before_sheet,
                (si, r, c),
                recalc,
                carry_cf || carry_dv || merge_edit.is_some() || array_edit.is_some(),
            );
            if committed.is_some() {
                self.record_deferred_paste(label, si, &before_sheet);
            }
            if let Some(stage) = img_stage {
                if let Some(entry_id) = committed {
                    self.finalize_staged_cell_images(entry_id, stage);
                } else {
                    self.rollback_staged_cell_images(stage);
                }
            }
            self.editor.last_paste = None;
            self.status = format!("已粘贴 {h} 行 × {w} 列");
            crate::recalc_sched::dispose_large_value(before_sheet);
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
        let transfers_style = |source_row: u32, rel_col: u32, id: u16| {
            write_target_styles
                && (id != 0
                    || range
                        .book()
                        .sheet(0)
                        .explicit_style_of(source_row, clip_rect.1 + rel_col)
                        .is_some())
        };
        for (rel_r, rel_c, src_r, cell_opt, src_sid) in &sparse_entries {
            if (policy.writes_cells() && cell_opt.is_some())
                || transfers_style(*src_r, *rel_c, *src_sid)
            {
                target_coord_set.insert((dest_rows.at(*rel_r), c + *rel_c));
            }
        }
        {
            let target_sh = self.wb.sheet(si);
            for (k, _) in policy
                .writes_cells()
                .then(|| target_sh.iter_rect(target_rect))
                .into_iter()
                .flatten()
            {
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
            for &k in policy
                .writes_cells()
                .then_some(&target_sh.spilled)
                .into_iter()
                .flatten()
            {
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
        let mut move_refs = movement.as_ref().map_or_else(Default::default, |m| {
            m.workbook_references(&self.wb, self.follows_moves_on_protected_sheets())
        });
        let cut_links = movement.as_ref().map_or_else(Vec::new, |m| m.link_changes_for_policy(&self.wb, si, &policy));
        let cut_rich = movement.as_ref().map_or_else(Vec::new, |m| m.rich_changes_for_policy(&self.wb, si, &policy));

        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
        if policy.writes_cells() {
            req.content_cells = target_keys.clone();
            dest_rows.append_content_rects(&mut req, c, target_rect.3);
        } else if policy.writes_styles() {
            req.format_cell_coords = target_keys.clone();
            dest_rows.append_format_rects(&mut req, c, target_rect.3);
        }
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
        if native.assigns_picture() { req = req.with_edit_objects(); }
        let preflight_label = if cut_keys.is_some() { "剪切粘贴" } else { "粘贴" };
        if !self.preflight_paste_access(&req, preflight_label) {
            return;
        }
        let array_plan = match super::cut::ArrayPaste::plan(
            &self.wb, si, movement.as_ref(), &policy, &spills, in_room, &[], &req.content_rects,
        ) {
            Ok(plan) => plan,
            Err(reason) => {
                self.status = reason.into();
                return;
            }
        };
        let arrays_changed = array_plan.changed();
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
            if !self.wb.sheet(si).merges.is_empty() {
                let cuts: Vec<(u32, u32, u32, u32)> = dest_rows.rects(c, target_rect.3).collect();
                let dst_sh = self.wb.sheet(si);
                if let Err(msg) = super::validate_intact_destination_merges(
                    dst_sh,
                    &cuts,
                    policy.writes_cells(),
                    || {
                        sparse_entries.iter().any(|(rel_r, rel_c, _, cell_opt, _)| {
                            cell_opt.as_ref().is_some_and(|cell| !cell.is_blank()) && {
                                let rr = dest_rows.at(*rel_r);
                                let cc = c + *rel_c;
                                dst_sh
                                    .merge_at(rr, cc)
                                    .is_some_and(|(mr1, mc1, _, _)| (rr, cc) != (mr1, mc1))
                            }
                        })
                    },
                ) {
                    self.status = msg.into();
                    return;
                }
            }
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
        let carries_cell_images = policy.writes_cells()
            && !policy.evaluates_formulas_to_values()
            && self.is_cross_doc_clip()
            && !range.cell_images().is_empty();
        let needs_receipt = native.changed() || clip_cut || carry_cf || carry_dv || carries_runs || carries_cell_images || arrays_changed;
        let maybe_linked = self.is_cross_doc_clip() && !policy.clears_source()
            && ((policy.writes_cells() && !policy.evaluates_formulas_to_values() && range.book().sheet(0).has_formulas())
                || carry_cf || carry_dv);
        let room_original = self.room_paste_original(needs_receipt || maybe_linked);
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
        let cache_results = !in_room
            && self.wb.calc_manual
            && (movement.is_some() || !spills.is_empty() || arrays_changed);
        let results_before =
            cache_results.then(|| sheetcore::undo::PasteResults::capture(&self.wb, &before));
        if write_target_styles || clip_cut {
            move_refs.capture_inherited_styles(&self.wb, &before);
        }
        let mut before_runs = super::PasteRunHistory::capture(&self.wb, before.iter().flat_map(|(_, cells)| cells));

        if let Some((src_si, ref src_keys)) = cut_keys {
            let src_protected = self
                .wb
                .sheet(src_si)
                .protection
                .as_ref()
                .is_some_and(|p| p.sheet);
            let mut src_prot_cache: HashMap<(bool, bool, u16), u16> = HashMap::new();
            for &(rr, cc) in src_keys {
                if src_si == si && policy.writes_styles() && target_coord_set.contains(&(rr, cc)) {
                    // Destination clearing below preserves inherited bindings.
                    continue;
                }
                if src_protected {
                    self.wb
                        .clear_cell_preserving_protection(src_si, rr, cc, &mut src_prot_cache);
                    continue;
                }
                self.wb.sheet_mut(src_si).set(rr, cc, Cell::default());
                self.wb.sheet_mut(src_si).set_style(rr, cc, 0);
            }
        }
        let old_styles_for_prot: HashMap<(u32, u32), u16> = if write_target_styles && preserve_protection_flags {
            let dst_sh = self.wb.sheet(si);
            target_coord_set
                .iter()
                .map(|&(rr, cc)| ((rr, cc), dst_sh.style_of(rr, cc)))
                .collect()
        } else {
            HashMap::new()
        };
        // 先清空目标矩形中原本存在而本次可能被空单元格覆盖的稀疏旧值与显式样式
        self.wb.clear_paste_targets(
            si,
            &target_coord_set,
            policy.writes_cells(),
            write_target_styles,
        );
        if !old_styles_for_prot.is_empty() {
            self.wb.apply_protected_format_reset_cells(si, &old_styles_for_prot);
        }

        let before_links = self.wb.capture_external_links();
        let was_shared_links = self.only_shared_cell_edits();
        let mut cross_book = (((policy.writes_cells() && !policy.evaluates_formulas_to_values())
            || carry_cf || carry_dv) && movement.is_none())
            .then(|| self.cross_book_session_for_deferred(&range))
            .flatten();
        let mut fill_cache = sheetcore::refs::FillFormulas::default();
        let target_sheet_name = self.wb.sheet(si).name.clone();
        let mut style_map: HashMap<u16, u16> = HashMap::new();
        for (rel_r, rel_c, src_r, cell_opt, src_sid) in sparse_entries {
            let rr = dest_rows.at(rel_r);
            let cc = c + rel_c;
            if policy.writes_cells() && let Some(mut cell) = cell_opt {
                if !policy.evaluates_formulas_to_values() {
                    let row_shift = rr as i64 - src_r as i64;
                    if let Some(f) = &cell.formula {
                        let nf = match &movement {
                            Some(m) => m.moved_formula(f),
                            None => match cross_book.as_mut() {
                                Some(cb) => cb.translate_and_rewrite(
                                    f,
                                    row_shift,
                                    dc,
                                    &target_sheet_name,
                                    &mut fill_cache,
                                ),
                                None => sheetcore::refs::translate(f, row_shift, dc, &target_sheet_name),
                            },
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
            if transfers_style(src_r, rel_c, src_sid) {
                let mapped_sid = *style_map.entry(src_sid).or_insert_with(|| {
                    if src_sid == 0 {
                        return 0;
                    }
                    let src_styles = &range.book().styles;
                    self.wb
                        .styles
                        .intern_with_quote(src_styles.get(src_sid).clone(), src_styles.quote_of(src_sid))
                });
                let mapped_sid = if preserve_protection_flags {
                    let old_sid = old_styles_for_prot
                        .get(&(rr, cc))
                        .copied()
                        .unwrap_or_else(|| self.wb.sheet(si).style_of(rr, cc));
                    self.paste_only_format_id_on(si, old_sid, mapped_sid)
                } else {
                    mapped_sid
                };
                self.wb.apply_paste_style(si, rr, cc, mapped_sid, &move_refs);
            }
        }

        self.wb.apply_move_formula_rewrites(&rewrites);
        let names_changed = move_refs.replay(&mut self.wb, true);
        self.install_copied_character_data(&plan, copy_runs, &native);
        before_runs.complete_deltas(&self.wb,before.iter().flat_map(|(_,cells)|cells));
        before_runs.attach(&mut self.wb,&mut move_refs,cut_rich);
        let copied = self.bind_clip_rules(carry_cf, carry_dv, cross_book.as_mut());
        if carry_cf {
            self.paste_rules_with_plan(&plan, &mut move_refs);
        }
        if carry_dv {
            self.paste_validations_with_plan(&plan, movement.as_ref(), &mut move_refs);
        }
        self.restore_clip_rules(copied);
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
        if movement.is_none() {
            deferred_note_edit.vm.extend(before_runs.finish_native(&self.wb));
            deferred_note_edit.vm.extend(native.new_bindings());
        }
        self.install_paste_arrays(si, array_plan, &spills, &mut move_refs);
        if let Some(original) = room_original.filter(|_| needs_receipt
            || cross_book.as_ref().is_some_and(|cb| cb.has_staged_links())) {
            if let Some(cb) = cross_book.as_ref() {
                let _ = self.stage_cross_book_cell_images(cb);
            }
            self.doc.collab.shift_intro.pending_room_move_range = movement.as_ref().and_then(|m| {
                sheetcore::cell_shift_patch::PortableMoveRange::from_external_ref_change(
                    m.to_external_ref_change(),
                )
            });
            self.submit_room_paste_with_sources(original, clip_cut, None, target_coord_set, cross_book);
            self.doc.collab.shift_intro.pending_room_move_range = None;
            return;
        }
        let label = if cut_keys.is_some() {
            "剪切粘贴"
        } else {
            match policy.op {
                sheetcore::transfer::TransferOpKind::PasteValues => "粘贴数值",
                sheetcore::transfer::TransferOpKind::PasteFormulas => "粘贴公式",
                sheetcore::transfer::TransferOpKind::PasteFormats => "粘贴格式",
                _ => "粘贴",
            }
        };
        let mut deltas = Vec::new();
        let mut touched = Vec::new();
        let result_pair = results_before.map(|old| (old, sheetcore::undo::PasteResults::capture(&self.wb, &before)));
        for (sheet, captured) in before {
            let changes = sheetcore::undo::finish(captured, self.wb.sheet(sheet));
            if !changes.is_empty() {
                for d in &changes {
                    touched.push((d.sheet, d.row, d.col));
                }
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
            && self.room_gets_edit(!deferred_note_edit.is_empty())
            && self.only_shared_or_pending_outbox_edits()
            && !carry_cf
            && !carry_dv
            && !names_changed
            && move_refs.is_empty()
            && deferred_note_edit
                .rich
                .iter()
                .all(|(_, _, _, after)| after.is_none());
        let paste_note_for_cov = (paste_delegated_eligible && !deferred_note_edit.is_empty())
            .then(|| deferred_note_edit.clone());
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
        let recalc = if names_changed || arrays_changed {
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
        if let Some(stage) = img_stage {
            if let Some(entry_id) = committed {
                self.finalize_staged_cell_images(entry_id, stage);
            } else {
                self.rollback_staged_cell_images(stage);
            }
        }
        if let Some(entry_id) = committed
            && let Some(ref movement) = movement
        {
            self.propagate_external_ref_changes(
                &[movement.to_external_ref_change()],
                Some(entry_id),
            );
        }
        if cut_keys.is_some() {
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
        if !self.doc.view.extra_sel.is_empty() {
            return self.paste_sparse_xmlss_multi(block, values_only);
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
            if policy.writes_styles() && !block.col_styles.is_empty() {
                for &(rel_col, _) in &block.col_styles {
                    if rel_col >= block.cols {
                        continue;
                    }
                    if u64::from(block.rows) > max_keys as u64 {
                        self.status = "粘贴区域实际变更超过 50 万格，请分批粘贴".into();
                        return true;
                    }
                    let cc = c0 + rel_col;
                    for rr in 0..block.rows {
                        coord_set.insert((dest_rows.at(rr), cc));
                        if coord_set.len() > max_keys {
                            self.status = "粘贴区域实际变更超过 50 万格，请分批粘贴".into();
                            return true;
                        }
                    }
                }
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
                let mut preview_col_styles: HashMap<u32, u16> = HashMap::new();
                for &(rel_col, style_idx) in &block.col_styles {
                    if rel_col < block.cols
                        && let Some(style) = block.styles.get(style_idx as usize)
                        && let Some(sid) = super::office::OfficeStyleKey::from_xmlss(0, style)
                            .resolve(&mut preview)
                    {
                        preview_col_styles.insert(rel_col, sid);
                    }
                }
                let columns: Vec<Option<u16>> = (0..block.cols)
                    .map(|rel_c| {
                        preview_col_styles
                            .get(&rel_c)
                            .copied()
                            .or_else(|| use_cow.then_some(0))
                    })
                    .collect();
                let cleared = super::format_access::inherited_changes(
                    sh, &plan, &columns, &Default::default(), |id| id,
                );
                let mut restored = std::collections::HashSet::new();
                let inherited = |r, c| {
                    if let Some(&sid) = preview_col_styles.get(&(c - c0)) {
                        sid
                    } else if use_cow {
                        0
                    } else {
                        sh.row_styles.get(&r).or_else(|| sh.col_styles.get(&c)).copied().unwrap_or(0)
                    }
                };
                for sc in &block.cells {
                    let (r, c) = (dest_rows.at(sc.row), c0 + sc.col);
                    let style = block.styles.get(sc.style_idx as usize);
                    let col_has_src = preview_col_styles.contains_key(&sc.col);
                    let mut had_date_fallback = false;
                    let mut base = if col_has_src && sc.has_explicit_style {
                        0
                    } else {
                        inherited(r, c)
                    };
                    if sc.kind == Kind::DateTime && sc.r1c1_formula.is_none()
                        && style.is_none_or(|s| s.num_format.trim().is_empty())
                        && sheetcore::clipboard_xmlss::iso_to_serial(date_system, sc.text.trim()).is_some()
                    {
                        had_date_fallback = true;
                        base = preview.intern(sheetcore::style::CellStyle {
                            format: "yyyy-mm-dd".into(),
                            ..Default::default()
                        });
                    }
                    if sc.style_idx != 0 && let Some(style) = style {
                        let resolve_base = if col_has_src && !had_date_fallback { 0 } else { base };
                        base = super::office::OfficeStyleKey::from_xmlss(resolve_base, style)
                            .resolve(&mut preview)
                            .unwrap_or(resolve_base);
                    } else if sc.has_explicit_style && col_has_src && !had_date_fallback {
                        base = 0;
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
            let sh = self.wb.sheet(si);
            if let Err(reason) = super::validate_intact_destination_merges(
                sh,
                &req.content_rects,
                policy.writes_cells(),
                || {
                    block.cells.iter().any(|src| {
                        if !super::is_merge_slave(sh, dest_rows.at(src.row), c0 + src.col) {
                            return false;
                        }
                        let format = block
                            .styles
                            .get(src.style_idx as usize)
                            .map_or("", |style| style.num_format.as_str());
                        let formula =
                            !policy.evaluates_formulas_to_values() && src.r1c1_formula.is_some();
                        formula
                            || !matches!(
                                super::text::clip_value(
                                    Some(src.kind),
                                    &src.text,
                                    format,
                                    false,
                                    self.wb.date_system,
                                )
                                .0,
                                Value::Empty
                            )
                    })
                },
            ) {
                self.status = reason.into();
                return true;
            }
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
        let Ok(array_edit) = self.paste_array_edit(si, &[], &req.content_rects) else {
            return true;
        };
        let room_original = self.room_paste_original(change_runs || array_edit.is_some()
            || (in_room && !policy.evaluates_formulas_to_values()
                && block.cells.iter().any(|c| c.r1c1_formula.as_ref().is_some_and(|f| f.contains('[')))));
        let before_cow = (use_cow || array_edit.is_some()).then(|| self.wb.sheet(si).clone());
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
        let mut resolved_col_styles: HashMap<u32, u16> = HashMap::new();
        let mut resolved_col_styles_list: Vec<(u32, u16)> = Vec::new();
        if policy.writes_styles() && !block.col_styles.is_empty() {
            for &(rel_col, style_idx) in &block.col_styles {
                if rel_col < block.cols
                    && let Some(style) = block.styles.get(style_idx as usize)
                    && let Some(sid) = super::office::OfficeStyleKey::from_xmlss(0, style)
                        .resolve(&mut self.wb.styles)
                {
                    resolved_col_styles.insert(rel_col, sid);
                    resolved_col_styles_list.push((rel_col, sid));
                }
            }
        }
        let dst_protected = self
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| p.sheet);
        let mut prot_cache: HashMap<(bool, bool, u16), u16> = HashMap::new();
        let full_col_styles =
            use_cow && block.full_columns && !dest_rows.filtered && policy.writes_styles();
        if full_col_styles {
            self.wb.apply_xmlss_col_styles(
                si,
                c0,
                block.cols,
                true,
                policy.writes_cells().then_some((r0, c0, target_rect.2, target_rect.3)),
                &[],
                &resolved_col_styles_list,
            );
        } else if use_cow {
            dest_rows.clear(self.wb.sheet_mut(si), c0, target_rect.3, &policy);
            if dst_protected
                && policy.writes_styles()
                && let Some(ref before_sheet) = before_cow
            {
                self.wb.apply_protected_format_reset_rows(
                    si,
                    before_sheet,
                    c0,
                    target_rect.3,
                    dest_rows.as_mapped(),
                );
            }
            if !resolved_col_styles_list.is_empty() {
                let runs = dest_rows.as_mapped().intervals();
                self.wb.apply_xmlss_col_styles(
                    si,
                    c0,
                    block.cols,
                    false,
                    None,
                    &runs,
                    &resolved_col_styles_list,
                );
            }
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
                    let inherited = if dst_protected {
                        let old_sid = self.wb.sheet(si).style_of(rr, cc);
                        self.wb
                            .protected_format_id(old_sid, inherited, &mut prot_cache)
                    } else {
                        inherited
                    };
                    self.wb.sheet_mut(si).set_style(rr, cc, inherited);
                }
            }
            if !resolved_col_styles_list.is_empty() {
                let runs = dest_rows.as_mapped().intervals();
                self.wb.apply_xmlss_col_styles(
                    si,
                    c0,
                    block.cols,
                    false,
                    None,
                    &runs,
                    &resolved_col_styles_list,
                );
            }
        }

        let mut style_cache: HashMap<(u16, u32), Option<u16>> = HashMap::new();
        // Write in `(col, row)` column-major order so writes land in contiguous 256-row `ColSlab` pages.
        let mut order: Vec<usize> = (0..block.cells.len()).collect();
        order.sort_unstable_by_key(|&idx| {
            let sc = &block.cells[idx];
            (sc.col, sc.row)
        });

        let before_links = self.wb.capture_external_links();
        let was_shared_links = self.only_shared_cell_edits();
        let mut xmlss_links = (!policy.evaluates_formulas_to_values())
            .then(|| self.cross_book_session_for_xmlss());
        for idx in order {
            let sc = &block.cells[idx];
            let r = dest_rows.at(sc.row);
            let c = c0 + sc.col;
            let formula = if policy.evaluates_formulas_to_values() {
                None
            } else {
                sc.r1c1_formula.as_deref().map(|f| {
                    let a1 = sheetcore::clipboard_xmlss::r1c1_to_a1(f, r, c);
                    match xmlss_links.as_mut() {
                        Some(cb) => cb.normalize_xmlss_formula(&a1),
                        None => a1,
                    }
                })
            };
            let source_format =
                block.styles.get(sc.style_idx as usize).map_or("", |style| style.num_format.as_str());
            let (value, suggested) = super::text::clip_value(
                Some(sc.kind), &sc.text, source_format, formula.is_some(), self.wb.date_system,
            );
            // 来源没有给日期格式时补一个，与下面的来源样式合并后一次写入。
            let date_style = suggested.filter(|_| policy.writes_styles()).map(|format| {
                self.wb.styles.intern(sheetcore::style::CellStyle { format, ..Default::default() })
            });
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

            if policy.writes_styles()
                && (sc.style_idx != 0 || sc.has_explicit_style || date_style.is_some())
            {
                let col_has_src_style = resolved_col_styles.contains_key(&sc.col);
                let resolved_id = if sc.style_idx != 0 {
                    let base_id = date_style.unwrap_or_else(|| {
                        if col_has_src_style { 0 } else { self.wb.sheet(si).style_of(r, c) }
                    });
                    let mapped = *style_cache
                        .entry((base_id, sc.style_idx))
                        .or_insert_with(|| {
                            let cell = block.styles.get(sc.style_idx as usize)?;
                            super::office::OfficeStyleKey::from_xmlss(base_id, cell).resolve(&mut self.wb.styles)
                        });
                    mapped.or(date_style).or(col_has_src_style.then_some(0))
                } else {
                    date_style.or(col_has_src_style.then_some(0))
                };
                if let Some(id) = resolved_id {
                    let id = if dst_protected {
                        let old_sid = self.wb.sheet(si).style_of(r, c);
                        self.wb
                            .protected_format_id(old_sid, id, &mut prot_cache)
                    } else {
                        id
                    };
                    self.wb.sheet_mut(si).set_style(r, c, id);
                }
            }
        }

        if let Some(edit) = &array_edit {
            self.wb.apply_array_edits(std::slice::from_ref(edit));
        }
        if let Some(original) = room_original {
            self.submit_room_paste_with_sources(original, false, None, [], xmlss_links);
            return true;
        }
        self.editor.last_paste = None;
        if let Some(before_sheet) = before_cow {
            if let Some(cb) = xmlss_links {
                self.commit_cross_book_links(cb, before_links, was_shared_links);
            }
            self.commit_cow_batch_tx(
                label,
                si,
                &before_sheet,
                (si, r0, c0),
                sheetcore::tx::RecalcScope::Full,
                merge_edit.is_some() || array_edit.is_some(),
            );
            crate::recalc_sched::dispose_large_value(before_sheet);
        } else {
            let paste_delegated_eligible = self.tasks.saving.is_none()
                && self.room_gets_edit(false)
                && self.only_shared_or_pending_outbox_edits();
            let deltas = sheetcore::undo::finish(txn, self.wb.sheet(si));
            let touched: Vec<(usize, u32, u32)> = deltas
                .iter()
                .filter(|d| d.before != d.after)
                .map(|d| (d.sheet, d.row, d.col))
                .collect();
            if !touched.is_empty() {
                if let Some(cb) = xmlss_links {
                    self.commit_cross_book_links(cb, before_links, was_shared_links);
                }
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
            let before_id = self.undo.top_undo_id();
            before_runs.record_with_merges(self, label, deltas, merge_edit);
            if self.undo.top_undo_id() != before_id && !touched.is_empty() {
                self.broadcast_cells(&touched);
            }
            if self.undo.top_undo_id() != before_id && paste_delegated_eligible {
                let _ = self.certify_delegated_edit(!touched.is_empty());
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

    fn paste_sparse_xmlss_multi(
        &mut self,
        block: &sheetcore::clipboard_xmlss::SparseBlock,
        values_only: bool,
    ) -> bool {
        use std::collections::HashMap;
        if block.full_columns {
            self.status = crate::i18n::pick(
                "整列不支持粘贴到多个不连续区域，请先选中具体数据区域后再复制",
                "Whole columns cannot be pasted into multiple non-contiguous selections",
            )
            .into();
            return true;
        }
        let in_room = self.net.is_some() || self.doc.collab.room_lost;
        let max_cells = if in_room {
            200_000u64
        } else {
            sheetcore::undo::MAX_DENSE_RECT_KEYS as u64
        };
        if u64::from(block.rows).saturating_mul(u64::from(block.cols)) > max_cells {
            self.status = if in_room {
                "粘贴内容过大（单次最多支持 20 万个单元格）"
            } else {
                "粘贴内容过大（单次最多支持 50 万个单元格）"
            }
            .into();
            return true;
        }
        let policy =
            CellTransferPolicy::for_op(TransferOpKind::for_paste(false, values_only, false));
        let (rows, cols) = (block.rows as usize, block.cols as usize);
        let date_system = self.wb.date_system;
        let mut paste_styles = self.wb.styles.clone();
        let mut matrix = vec![vec![(Cell::default(), 0u16); cols]; rows];
        let mut col_style_ids: HashMap<u32, u16> = HashMap::new();
        if policy.writes_styles() && !block.col_styles.is_empty() {
            for &(rel_col, style_idx) in &block.col_styles {
                if rel_col < block.cols
                    && let Some(style) = block.styles.get(style_idx as usize)
                    && let Some(sid) = super::office::OfficeStyleKey::from_xmlss(0, style)
                        .resolve(&mut paste_styles)
                {
                    col_style_ids.insert(rel_col, sid);
                    for row in &mut matrix {
                        row[rel_col as usize].1 = sid;
                    }
                }
            }
        }
        let mut style_cache: HashMap<(u16, u32), Option<u16>> = HashMap::new();
        let mut compact_merges: Vec<(u32, u32, u32, u32)> = Vec::new();
        for sc in &block.cells {
            let (rr, cc) = (sc.row as usize, sc.col as usize);
            if rr >= rows || cc >= cols {
                continue;
            }
            if !values_only && (sc.rowspan > 1 || sc.colspan > 1) {
                compact_merges.push((
                    sc.row,
                    sc.col,
                    sc.row + sc.rowspan.max(1) - 1,
                    sc.col + sc.colspan.max(1) - 1,
                ));
            }
            let formula: Option<std::sync::Arc<str>> = if policy.evaluates_formulas_to_values() {
                None
            } else {
                sc.r1c1_formula.as_deref().map(Into::into)
            };
            let mut base_id = 0u16;
            let mut had_date_fallback = false;
            let source_format =
                block.styles.get(sc.style_idx as usize).map_or("", |style| style.num_format.as_str());
            let (value, suggested) = super::text::clip_value(
                Some(sc.kind), &sc.text, source_format, formula.is_some(), date_system,
            );
            if let Some(format) = suggested.filter(|_| policy.writes_styles()) {
                base_id = paste_styles.intern(sheetcore::style::CellStyle {
                    format,
                    ..Default::default()
                });
                had_date_fallback = true;
            }
            let sid = if policy.writes_styles() {
                if sc.style_idx != 0 {
                    let mapped = *style_cache
                        .entry((base_id, sc.style_idx))
                        .or_insert_with(|| {
                            let st = block.styles.get(sc.style_idx as usize)?;
                            super::office::OfficeStyleKey::from_xmlss(base_id, st)
                                .resolve(&mut paste_styles)
                        });
                    mapped.unwrap_or(if had_date_fallback {
                        base_id
                    } else if sc.has_explicit_style {
                        0
                    } else {
                        col_style_ids.get(&sc.col).copied().unwrap_or(0)
                    })
                } else if had_date_fallback {
                    base_id
                } else if sc.has_explicit_style {
                    0
                } else {
                    col_style_ids.get(&sc.col).copied().unwrap_or(0)
                }
            } else {
                0
            };
            matrix[rr][cc] = (Cell { value, formula }, sid);
        }
        let cross_book = (!policy.evaluates_formulas_to_values())
            .then(|| self.cross_book_session_for_xmlss());
        let source = super::multi_paste::MultiPasteSource {
            sheet: self.sheet_idx,
            policy,
            matrix: &matrix,
            text: None,
            pre_transpose_tile: (block.rows, block.cols),
            source_styles: &paste_styles,
            styles_already_in_wb: false,
            coords: None,
            xmlss_formulas: !policy.evaluates_formulas_to_values(),
            ps_op: 0,
            transpose: false,
            skip_blanks: false,
            handle_merges: !values_only,
            compact_merges: &compact_merges,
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
        let (label, zh, en) = if values_only {
            ("粘贴数值", "已粘贴 Excel 数值到", "Pasted Excel values")
        } else {
            ("从 Excel 粘贴", "已粘贴 Excel 区域到", "Pasted Excel block")
        };
        let _ = self.paste_multi_selection_exec(source, cross_book, label, zh, en);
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
    fn async_html_and_xml_keep_original_extra_ranges_and_later_navigation() {
        use crate::office_clipboard::{OfficeBlock, OfficeCell};
        let _env = TestEnv::new("background-paste-ranges");
        for html in [false, true] {
            for multi in [false, true] {
                let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
                app.workspace.show_start = false;
                app.workspace.has_open_workbook = true;
                app.sel = (0, 0);
                app.sel_end = app.sel;
                if multi {
                    app.doc.view.extra_sel.push((4, 4, 4, 4));
                    app.doc.view.bump_extra_sel_rev();
                }
                let tx = app.begin_background_paste_payload(false, None);
                // A later selection has its own navigation range and an extra F6.
                app.sel = (0, 1);
                app.sel_end = (3, 3);
                app.interaction.nav_rect = Some((0, 0, 3, 3));
                app.doc.view.extra_sel = vec![(5, 5, 5, 5)];
                app.doc.view.bump_extra_sel_rev();
                let later = app.sel_rects();
                let payload = if html {
                    let cell = OfficeCell { text: "42".into(), ..Default::default() };
                    BackgroundPastePayload::Html(OfficeBlock { rows: vec![vec![cell]] })
                } else {
                    BackgroundPastePayload::Xmlss(parsed_cell().unwrap())
                };
                tx.send(Ok(payload)).unwrap();
                app.poll_background_paste();
                assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(42.0));
                assert_eq!(app.wb.sheet(0).len(), if multi { 2 } else { 1 }, "{}", app.status);
                if multi {
                    assert_eq!(app.wb.sheet(0).value(4, 4), Value::Number(42.0));
                }
                assert_eq!((app.sel, app.sel_end), ((0, 1), (3, 3)));
                assert_eq!(app.sel_rects(), later);
                assert_eq!(app.undo.depth().0, 1);
                app.do_undo(false);
                assert!(app.wb.sheet(0).is_empty());
            }
        }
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

    fn wait_for_bg_paste(app: &mut SheetApp) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.clipboard.bg_paste.is_some() {
            app.poll_background_paste();
            if app.clipboard.bg_paste.is_none() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for background paste (status={})",
                app.status
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn perf_4c_large_external_html_and_tsv_paste_offload_to_background_and_respect_staleness() {
        let _env = TestEnv::new("bg-paste-html-tsv");
        let ctx = eframe::egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        // 1) Large external HTML (> 256 KiB) offloads to background thread, completes via poll, and undoes.
        let mut big_html = String::with_capacity(340_000);
        big_html.push_str("<table>");
        for r in 0..600u32 {
            big_html.push_str("<tr>");
            for c in 0..10u32 {
                if r == 0 && c == 0 {
                    big_html.push_str("<td style=\"font-weight:bold\">HDR_0_0_PADDING_TEXT</td>");
                } else {
                    big_html.push_str(&format!("<td>CELL_{r:04}_{c:02}_PADDING_PAYLOAD_VALUE</td>"));
                }
            }
            big_html.push_str("</tr>");
        }
        big_html.push_str("</table>");
        assert!(big_html.len() > super::super::paste::BG_HTML_PARSE_THRESHOLD_BYTES);

        app.sel = (0, 0);
        app.sel_end = app.sel;
        assert!(app.paste_external_html_bytes(big_html.as_bytes().to_vec()));
        assert!(
            app.clipboard.bg_paste.is_some(),
            "large HTML must run on background thread"
        );
        assert_eq!(
            app.wb.sheet(0).value(0, 0),
            Value::Empty,
            "UI thread must not block and mutate sheet synchronously"
        );
        wait_for_bg_paste(&mut app);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("HDR_0_0_PADDING_TEXT".into()));
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);
        assert_eq!(
            app.wb.sheet(0).value(599, 9),
            Value::Text("CELL_0599_09_PADDING_PAYLOAD_VALUE".into())
        );
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(599, 9), Value::Empty);

        // 2) Staleness guard cancels in-flight large HTML paste if row structure changes before poll.
        app.sel = (2, 0);
        app.sel_end = app.sel;
        assert!(app.paste_external_html_bytes(big_html.into_bytes()));
        assert!(app.clipboard.bg_paste.is_some());
        app.structural(sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
        let hist_before = app.undo.depth();
        wait_for_bg_paste(&mut app);
        assert_eq!(app.wb.sheet(0).value(2, 0), Value::Empty);
        assert_eq!(app.undo.depth(), hist_before);
        assert!(app.status.contains("已取消后台粘贴"), "{}", app.status);

        // 3) Large external TSV (> 512 KiB) offloads to background thread, commits on poll, and undoes.
        let mut big_tsv = String::with_capacity(640_000);
        for r in 0..4_500u32 {
            for c in 0..8u32 {
                if c > 0 {
                    big_tsv.push('\t');
                }
                big_tsv.push_str(&format!("ROW{r:04}_COL{c}_PAYLOAD"));
            }
            big_tsv.push('\n');
        }
        assert!(big_tsv.len() > super::super::paste::BG_TSV_PARSE_THRESHOLD_BYTES);

        app.sel = (0, 0);
        app.sel_end = app.sel;
        app.clip_paste(false, Some(big_tsv.clone()));
        assert!(
            app.clipboard.bg_paste.is_some(),
            "large TSV must run on background thread"
        );
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        wait_for_bg_paste(&mut app);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("ROW0000_COL0_PAYLOAD".into()));
        assert_eq!(app.wb.sheet(0).value(4_499, 7), Value::Text("ROW4499_COL7_PAYLOAD".into()));
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(4_499, 7), Value::Empty);

        // 4) Staleness guard cancels in-flight large TSV paste on document switch.
        app.sel = (1, 1);
        app.sel_end = app.sel;
        app.clip_paste(false, Some(big_tsv));
        assert!(app.clipboard.bg_paste.is_some());
        app.doc_uid = app.doc_uid.wrapping_add(1);
        wait_for_bg_paste(&mut app);
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty);
        assert!(app.status.contains("已取消后台粘贴"), "{}", app.status);

        // 5) Large external TSV in Paste Special (> 512 KiB) also offloads and applies values cleanly.
        let mut big_num_tsv = String::with_capacity(600_000);
        for r in 0..6_000u32 {
            for c in 0..8u32 {
                if c > 0 {
                    big_num_tsv.push('\t');
                }
                big_num_tsv.push_str(&format!("{}.{:06}", r + c, r));
            }
            big_num_tsv.push('\n');
        }
        assert!(big_num_tsv.len() > super::super::paste::BG_TSV_PARSE_THRESHOLD_BYTES);
        app.sel = (0, 0);
        app.sel_end = app.sel;
        app.dialogs.cell_sheet.ps_kind = 1; // Paste Values
        app.dialogs.cell_sheet.ps_op = 0;
        app.dialogs.cell_sheet.ps_transpose = false;
        app.dialogs.cell_sheet.ps_skip_blanks = false;
        app.paste_special_apply_text(&ctx, Some(big_num_tsv));
        assert!(
            app.clipboard.bg_paste.is_some(),
            "large Paste Special TSV must offload to background thread"
        );
        wait_for_bg_paste(&mut app);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(0.0));
        assert_eq!(app.wb.sheet(0).value(5_999, 7), Value::Number(6006.005999));
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(5_999, 7), Value::Empty);

        // 6) parse_tsv_checked rejects byte overflow and cell-count overflow cleanly.
        let too_many_bytes = SheetApp::parse_tsv_checked("1234567890", Default::default(), 4, 100);
        assert!(too_many_bytes.is_err());
        let too_many_cells = SheetApp::parse_tsv_checked("1\t2\t3\n4\t5\t6\n", Default::default(), 1024, 4);
        assert!(too_many_cells.is_err());
    }

    #[test]
    fn background_paste_cancels_cleanly_when_user_enters_cell_edit_mode() {
        let _env = TestEnv::new("bg-paste-active-editor-guard");
        let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);

        // 1. XMLSS background paste arrives while user is actively editing another cell:
        //    must discard cleanly without mutating cells, `sel`/`sel_end`, `undo`, or `editing`.
        app.sel = (1, 1);
        app.sel_end = (1, 1);
        let xmlss_tx = app.begin_background_paste(false);
        app.sel = (3, 2);
        app.sel_end = (3, 2);
        app.begin_edit(Some("typing-in-progress".into()));
        assert!(app.editing.is_some());
        let history_before = app.undo.depth();

        xmlss_tx.send(parsed_cell()).unwrap();
        app.poll_background_paste();
        assert!(app.clipboard.bg_paste.is_none());
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(3, 2), Value::Empty);
        assert_eq!(app.sel, (3, 2));
        assert_eq!(app.sel_end, (3, 2));
        assert_eq!(app.undo.depth(), history_before);
        assert_eq!(
            app.editing.as_ref().map(|e| e.buf.as_str()),
            Some("typing-in-progress"),
            "active cell editor buffer must remain intact"
        );
        assert!(app.status.contains("已取消后台粘贴"), "{}", app.status);

        // 2. Async external TSV payload also cancels cleanly underneath active editor.
        app.editing = None;
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        let tsv_tx = app.begin_background_paste_payload(false, None);
        app.sel = (2, 4);
        app.sel_end = (2, 4);
        app.begin_edit(Some("=SUM(A1:A3".into()));
        tsv_tx
            .send(Ok(BackgroundPastePayload::Tsv(SheetApp::parse_clip_text("999", app.wb.date_system))))
            .unwrap();
        app.poll_background_paste();
        assert!(app.clipboard.bg_paste.is_none());
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.sel, (2, 4));
        assert_eq!(app.sel_end, (2, 4));
        assert_eq!(app.undo.depth(), history_before);
        assert_eq!(
            app.editing.as_ref().map(|e| e.buf.as_str()),
            Some("=SUM(A1:A3")
        );
        assert!(app.status.contains("已取消后台粘贴"), "{}", app.status);
    }

    #[test]
    fn h23_deferred_sparse_paste_formats_enforces_locks_and_preserves_protection_flags() {
        use sheetcore::protection::SheetProtection;
        use sheetcore::style::CellStyle;
        use sheetcore::sync::MAX_ROWS;

        let _env = TestEnv::new("h23-deferred-sparse-paste-formats");
        let ctx = eframe::egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        let src_unlocked_green = app.wb.styles.intern(CellStyle {
            locked: false,
            hidden: false,
            fill: Some([0, 200, 0]),
            ..Default::default()
        });
        let dst_unlocked_red = app.wb.styles.intern(CellStyle {
            locked: false,
            hidden: false,
            fill: Some([200, 0, 0]),
            ..Default::default()
        });
        let dst_locked_hidden_blue = app.wb.styles.intern(CellStyle {
            locked: true,
            hidden: true,
            fill: Some([0, 0, 200]),
            ..Default::default()
        });

        // 1) Full-column deferred clip (streaming CoW path): source col B is unlocked+green.
        {
            let sh = app.wb.sheet_mut(0);
            sh.set_col_style(1, src_unlocked_green);
            sh.set_style(4, 3, dst_unlocked_red); // D5 unlocked
            sh.set_style(9, 3, dst_locked_hidden_blue); // D10 locked+hidden
            // D1 (0,3) inherits default style 0 (locked=true, hidden=false).
        }
        app.sel = (0, 1);
        app.sel_end = (MAX_ROWS - 1, 1);
        app.clip_copy(false, &ctx);
        assert!(app.clipboard.clip.as_ref().is_some_and(|c| c.deferred.is_some()));

        // (a) Protected sheet with format_cells=false rejects PasteFormats!
        {
            let mut prot = SheetProtection::new_with_password("pw");
            prot.perms.format_cells = false;
            app.wb.sheet_mut(0).protection = Some(prot);
        }
        app.sel = (0, 3);
        app.sel_end = (0, 3);
        app.paste_deferred_sparse_for_op(TransferOpKind::PasteFormats);
        assert_eq!(
            app.wb.styles.get(app.wb.sheet(0).style_of(0, 3)).fill,
            None,
            "PasteFormats must reject when format_cells=false"
        );

        // (b) Collab peer lock on D8 (7,3) blocks PasteFormats even when format_cells=true!
        {
            let mut prot = SheetProtection::new_with_password("pw");
            prot.perms.format_cells = true;
            app.wb.sheet_mut(0).protection = Some(prot);
        }
        let now = app.lock_now();
        app.doc.collab.locks.request(0, 7, 3, 99, "Peer", now);
        app.sel = (0, 3);
        app.sel_end = (0, 3);
        app.paste_deferred_sparse_for_op(TransferOpKind::PasteFormats);
        assert_eq!(
            app.wb.styles.get(app.wb.sheet(0).style_of(0, 3)).fill,
            None,
            "PasteFormats must enforce collab locks on target rect"
        );
        app.doc.collab.locks.release(0, 7, 3, 99);

        // (c) Protected sheet with format_cells=true applies visual fill while strictly preserving
        //     each destination cell's (locked, hidden) flags (zero privilege escalation)!
        app.sel = (0, 3);
        app.sel_end = (0, 3);
        app.paste_deferred_sparse_for_op(TransferOpKind::PasteFormats);
        let st_d1 = app.wb.styles.get(app.wb.sheet(0).style_of(0, 3));
        assert_eq!(st_d1.fill, Some([0, 200, 0]));
        assert!(st_d1.locked && !st_d1.hidden, "D1 must stay locked=true, hidden=false");
        let st_d5 = app.wb.styles.get(app.wb.sheet(0).style_of(4, 3));
        assert_eq!(st_d5.fill, Some([0, 200, 0]));
        assert!(!st_d5.locked && !st_d5.hidden, "D5 must stay unlocked");
        let st_d10 = app.wb.styles.get(app.wb.sheet(0).style_of(9, 3));
        assert_eq!(st_d10.fill, Some([0, 200, 0]));
        assert!(st_d10.locked && st_d10.hidden, "D10 must stay locked=true, hidden=true");

        // 2) Dense-sparse deferred clip (100x50 = 5000 cells, > 4096 deferred threshold, <= 16384):
        //    verifies Branch 3 also enforces collab locks and preserves (locked, hidden).
        app.wb.sheet_mut(0).protection = None;
        {
            let sh = app.wb.sheet_mut(0);
            sh.set_style(0, 5, src_unlocked_green);
            sh.set_style(0, 60, dst_locked_hidden_blue);
        }
        app.sel = (0, 5);
        app.sel_end = (99, 54);
        app.clip_copy(false, &ctx);
        assert!(app.clipboard.clip.as_ref().is_some_and(|c| c.deferred.is_some()));
        {
            let mut prot = SheetProtection::new_with_password("pw");
            prot.perms.format_cells = true;
            app.wb.sheet_mut(0).protection = Some(prot);
        }
        let now2 = app.lock_now();
        app.doc.collab.locks.request(0, 2, 62, 99, "Peer", now2);
        app.sel = (0, 60);
        app.sel_end = (0, 60);
        app.paste_deferred_sparse_for_op(TransferOpKind::PasteFormats);
        assert_eq!(
            app.wb.styles.get(app.wb.sheet(0).style_of(0, 60)).fill,
            Some([0, 0, 200]),
            "dense-sparse PasteFormats must enforce collab locks"
        );
        app.doc.collab.locks.release(0, 2, 62, 99);

        app.paste_deferred_sparse_for_op(TransferOpKind::PasteFormats);
        let st_60 = app.wb.styles.get(app.wb.sheet(0).style_of(0, 60));
        assert_eq!(st_60.fill, Some([0, 200, 0]));
        assert!(st_60.locked && st_60.hidden, "dense-sparse must preserve locked+hidden");

        // 3) H-22: deferred sparse PasteValues rejects non-blank write into intact destination merge slave.
        app.wb.sheet_mut(0).protection = None;
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 5, Cell { value: Value::Number(1.0), formula: None });
            sh.set(0, 6, Cell { value: Value::Number(2.0), formula: None });
            sh.merges.push((0, 60, 0, 61));
        }
        app.sel = (0, 5);
        app.sel_end = (99, 54);
        app.clip_copy(false, &ctx);
        app.sel = (0, 60);
        app.sel_end = (0, 60);
        app.paste_deferred_sparse_for_op(TransferOpKind::PasteValues);
        assert_eq!(app.wb.sheet(0).value(0, 61), Value::Empty, "deferred PasteValues must not write merge slave");
        assert!(app.status.contains("合并"), "{}", app.status);
    }

    #[test]
    fn v216_full_column_paste_needs_cell_formatting_but_not_column_formatting() {
        use sheetcore::protection::SheetProtection;
        use sheetcore::style::CellStyle;
        use sheetcore::sync::MAX_ROWS;

        let _env = TestEnv::new("v216-full-column-format-permission");
        let ctx = eframe::egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let style = |fill| CellStyle { locked: false, fill, ..Default::default() };
        let green = app.wb.styles.intern(style(Some([0, 200, 0])));
        let plain = app.wb.styles.intern(style(None));
        {
            let sh = app.wb.sheet_mut(0);
            sh.set_col_style(1, green);
            sh.set_col_style(3, plain);
            sh.set(2, 1, Cell { value: Value::Number(5.0), formula: None });
        }
        app.sel = (0, 1);
        app.sel_end = (MAX_ROWS - 1, 1);
        app.clip_copy(false, &ctx);
        for allowed in [false, true] {
            let mut prot = SheetProtection::new_with_password("pw");
            prot.perms.format_cells = allowed;
            prot.perms.format_columns = false;
            app.wb.sheet_mut(0).protection = Some(prot);
            app.sel = (0, 3);
            app.sel_end = (MAX_ROWS - 1, 3);
            app.clip_paste(false, None);
            let pasted = app.wb.sheet(0).value(2, 3) == Value::Number(5.0);
            assert_eq!(pasted, allowed, "{}", app.status);
        }
        assert_eq!(app.wb.sheet(0).style_of(500_000, 3), green);
    }

    #[test]
    fn h10_sparse_deferred_paste_with_comments_enforces_edit_objects() {
        use sheetcore::model::CellRef;
        use sheetcore::notes::Note;
        use sheetcore::protection::SheetProtection;
        use sheetcore::style::CellStyle;

        let _env = TestEnv::new("h10-sparse-paste-edit-objects");
        let ctx = eframe::egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let unlocked = app.wb.styles.intern(CellStyle {
            locked: false,
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            for col in 0..120u32 {
                sh.set_col_style(col, unlocked);
            }
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.notes.insert(
                CellRef::new(0, 0),
                Note {
                    r: 0,
                    c: 0,
                    text: "src-note".into(),
                    author: "Tester".into(),
                },
            );
            sh.set(0, 60, Cell { value: Value::Number(99.0), formula: None });
        }

        // Copy large deferred range (100x50 = 5,000 cells) carrying a note at top-left.
        app.sel = (0, 0);
        app.sel_end = (99, 49);
        app.clip_copy(false, &ctx);
        assert!(app.clipboard.clip.as_ref().unwrap().deferred.is_some());

        // 1) Protected sheet with EditObjects == false: sparse paste carrying note must be blocked!
        let mut prot = SheetProtection::default();
        prot.perms.edit_objects = false;
        prot.perms.format_cells = true;
        app.wb.sheet_mut(0).protection = Some(prot);
        app.wb.dirty = false;

        app.sel = (0, 60);
        app.sel_end = (0, 60);
        app.paste_deferred_sparse(false);
        assert!(
            !app.wb.sheet(0).notes.contains_key(&CellRef::new(0, 60)),
            "sparse deferred paste must not write notes when EditObjects == false"
        );
        assert_eq!(app.wb.sheet(0).value(0, 60), Value::Number(99.0));
        assert!(!app.wb.dirty);

        // 2) Plain sparse paste without comments on unlocked cells STILL succeeds when EditObjects == false!
        app.wb.sheet_mut(0).notes.remove(&CellRef::new(0, 0));
        app.sel = (0, 0);
        app.sel_end = (99, 49);
        app.clip_copy(false, &ctx);
        app.sel = (0, 60);
        app.sel_end = (0, 60);
        app.paste_deferred_sparse(false);
        assert_eq!(app.wb.sheet(0).value(0, 60), Value::Number(10.0));

        // 3) Re-enable EditObjects == true: sparse paste with note succeeds!
        app.wb.sheet_mut(0).notes.insert(
            CellRef::new(0, 0),
            Note {
                r: 0,
                c: 0,
                text: "src-note".into(),
                author: "Tester".into(),
            },
        );
        app.wb.sheet_mut(0).protection.as_mut().unwrap().perms.edit_objects = true;
        app.sel = (0, 0);
        app.sel_end = (99, 49);
        app.clip_copy(false, &ctx);
        app.sel = (0, 60);
        app.sel_end = (0, 60);
        app.paste_deferred_sparse(false);
        assert_eq!(
            app.wb.sheet(0).notes.get(&CellRef::new(0, 60)).map(|n| n.text.as_str()),
            Some("src-note")
        );
    }
}
