//! Background work belongs to one document and moves with its tab.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use sheetcore::{Workbook, xlsx::SaveReceipt};

use super::{egui, OpenMsg};

#[derive(Clone)]
pub(crate) struct StructuralCalculation {
    pub generation: u64,
    pub sheet: usize,
    pub op: sheetcore::structural::Structural,
    pub complex: bool,
    pub graph: std::sync::Arc<sheetcore::formula::deps::Deps>,
}

impl StructuralCalculation {
    /// For a massive single-dominant-sheet formula workbook where a structural edit shifts
    /// a broad fraction of lightweight row/point formulas (e.g. `InsertRows` near the top of
    /// a 200k–500k row sheet), `Deps::recalc_structural` Regime 3 spends more time building
    /// single-threaded `FxHashSet`s + sorting + CSR-merging than parallel
    /// `recalc_all_force_impl + Deps::build_after_recalc_cancellable`.
    ///
    /// Returning `true` lets the background recalc/save worker fall straight through to the
    /// parallel full rebuild while preserving `recalc_structural` for multi-sheet workbooks,
    /// bottom-of-sheet shifts, small/medium workbooks, and heavy lookup/range-formula sheets.
    pub(crate) fn prefers_full_rebuild(&self, wb: &Workbook) -> bool {
        const BROAD_SHIFT_MIN_FORMULAS: usize = 80_000;
        const SAMPLE_LIMIT: usize = 64;
        const CELL_SCAN_BUDGET: usize = 16_384;
        const HEAVY_AREA_MAX_CELLS: u64 = 64;

        let total_formulas = self.graph.refs.len();
        if total_formulas < BROAD_SHIFT_MIN_FORMULAS {
            return false;
        }
        let Some(sh) = wb.sheets.get(self.sheet) else {
            return false;
        };
        if !sh.has_formulas() {
            return false;
        }
        let Some((_, _, max_r, max_c)) = sh.used_bounds() else {
            return false;
        };
        let formula_sheets_cells: usize = wb
            .sheets
            .iter()
            .filter(|s| s.has_formulas())
            .map(sheetcore::model::Sheet::len)
            .sum();
        if sh.len().saturating_mul(4) < formula_sheets_cells.saturating_mul(3) {
            return false;
        }
        let broad_shift = match self.op {
            sheetcore::structural::Structural::InsertRows { at, n }
            | sheetcore::structural::Structural::DeleteRows { at, n } => {
                n > 0 && at.saturating_mul(2) <= max_r
            }
            sheetcore::structural::Structural::InsertCols { at, n }
            | sheetcore::structural::Structural::DeleteCols { at, n } => {
                n > 0 && at.saturating_mul(2) <= max_c
            }
        };
        if !broad_shift {
            return false;
        }
        let scan_rect = match self.op {
            sheetcore::structural::Structural::InsertRows { at, n } => {
                let start = at.saturating_add(n);
                if start > max_r {
                    return false;
                }
                (start, 0, max_r, max_c)
            }
            sheetcore::structural::Structural::DeleteRows { at, .. } => {
                if at > max_r {
                    return false;
                }
                (at, 0, max_r, max_c)
            }
            sheetcore::structural::Structural::InsertCols { at, n } => {
                let start = at.saturating_add(n);
                if start > max_c {
                    return false;
                }
                (0, start, max_r, max_c)
            }
            sheetcore::structural::Structural::DeleteCols { at, .. } => {
                if at > max_c {
                    return false;
                }
                (0, at, max_r, max_c)
            }
        };
        let mut sampled = 0usize;
        let mut visited = 0usize;
        for (pos, view) in sh.iter_rect_views(scan_rect) {
            visited += 1;
            if visited > CELL_SCAN_BUDGET {
                break;
            }
            if view.formula().is_none() {
                continue;
            }
            let old_coord = match self.op {
                sheetcore::structural::Structural::InsertRows { at, n }
                    if pos.row >= at.saturating_add(n) =>
                {
                    Some((pos.row - n, pos.col))
                }
                sheetcore::structural::Structural::DeleteRows { at, n } if pos.row >= at => {
                    pos.row.checked_add(n).map(|r| (r, pos.col))
                }
                sheetcore::structural::Structural::InsertCols { at, n }
                    if pos.col >= at.saturating_add(n) =>
                {
                    Some((pos.row, pos.col - n))
                }
                sheetcore::structural::Structural::DeleteCols { at, n } if pos.col >= at => {
                    pos.col.checked_add(n).map(|c| (pos.row, c))
                }
                _ => None,
            };
            if let Some((old_r, old_c)) = old_coord
                && let Some(refs) = self.graph.refs.get(&(self.sheet, old_r, old_c))
            {
                for rect in refs.as_slice() {
                    let h = u64::from(rect.r2.saturating_sub(rect.r1)) + 1;
                    let w = u64::from(rect.c2.saturating_sub(rect.c1)) + 1;
                    if h.saturating_mul(w) > HEAVY_AREA_MAX_CELLS {
                        return false;
                    }
                }
                sampled += 1;
                if sampled >= SAMPLE_LIMIT {
                    break;
                }
            }
        }
        sampled > 0
    }

    pub fn apply(&self, wb: &mut Workbook, cancel: &std::sync::atomic::AtomicBool)
        -> Option<sheetcore::formula::deps::Deps> {
        if !self.complex && self.prefers_full_rebuild(wb) {
            return None;
        }
        if self.complex {
            self.graph.recalc_structural_sheets(wb, self.sheet, cancel)
        } else {
            self.graph.recalc_structural(wb, self.sheet, &self.op, cancel)
        }
    }
}

impl Drop for StructuralCalculation {
    fn drop(&mut self) {
        if std::sync::Arc::strong_count(&self.graph) == 1 && !self.graph.is_empty() {
            let old = std::mem::take(&mut self.graph);
            crate::recalc_sched::drop_large_deps_and_collect(old);
        }
    }
}

#[derive(Clone)]
pub(crate) struct AuditSaveContext {
    pub baseline: Option<std::sync::Arc<Workbook>>,
    /// 当用户对当前工作簿显式开启审计且尚未落盘创世链时为 `true`，
    /// 保存到 `.xlsx`/`.xlsm` 时以基线建立创世提交 `#1` 并把本轮净改动追加为 `#2`。
    pub auto_enable: bool,
    /// 首次显式开启审计时是否启用「严格防篡改告警」（外部软件修改或清除审计均触发红警）
    pub strict_tamper_alert: bool,
    /// 是否在本次保存时将已有普通编辑审计升级为「严格防篡改模式」（升级后密码学锁定、不可降级）
    pub upgrade_to_strict: bool,
    /// 保存前已确认原链洁净通过核验（或本次将由本机密钥首次建立创世提交），
    /// 允许保存完成后复用已算出的 `current_state_hash` 跳过重复的第 3 遍整簿 SHA-256。
    pub prior_clean_verified: bool,
    pub committer: sheetcore::audit::AuditAuthor,
    pub keypair: sheetcore::audit::AuditKeyPair,
    pub action: String,
    pub cell_attributions: std::sync::Arc<crate::audit_ui::DirtyCellAuthors>,
    pub merge_attributions: std::collections::HashMap<(u64, (u32, u32, u32, u32)), sheetcore::audit::AuditAuthor>,
    pub bulk_ops: Vec<(String, sheetcore::audit::AuditAuthor, String, String)>,
    pub structural_ops: Vec<(String, sheetcore::audit::AuditAuthor, sheetcore::audit_ops::AxisStep)>,
    /// 本轮每步操作，随提交一并签入
    pub steps: Vec<sheetcore::audit_ops::OpStep>,
    /// 有未被撤销的操作：即使净内容没变（如改完又手动改回）也要留下记录
    pub force_steps: bool,
    pub committed_step_seq: u64,
    pub co_signers: Vec<sheetcore::audit::PeerAttestationInput>,
    pub external_gap_hash: Option<String>,
    /// 本次保存快照捕获的事件游标，供保存完成回执精准消费而不清除飞行期间并发新增的事件
    pub committed_bulk_seq: u64,
    pub committed_structural_seq: u64,
    pub committed_merge_seqs: std::collections::HashMap<(u64, (u32, u32, u32, u32)), u64>,
    pub committed_attest_seqs: std::collections::HashMap<u32, u64>,
    pub had_external_gap: bool,
    /// 本次保存启动时的编辑记录绝对序号（含已从内存裁掉的旧记录），用于在统一面板中精准区分“已签名落盘”与“飞行期间新增待保存”
    pub committed_rev_len: usize,
}

#[derive(Clone)]
pub(crate) struct AuditSaveReceipt {
    pub baseline: std::sync::Arc<Workbook>,
    /// 已随提交签入的操作步骤游标；本次没有产生提交时为 0，步骤留待下次
    pub committed_step_seq: u64,
    pub committed_bulk_seq: u64,
    pub committed_structural_seq: u64,
    pub committed_merge_seqs: std::collections::HashMap<(u64, (u32, u32, u32, u32)), u64>,
    pub committed_attest_seqs: std::collections::HashMap<u32, u64>,
    pub committed_cell_authors_id: u64,
    pub consumed_external_gap: bool,
    pub cleared_for_xls: bool,
    pub committed_rev_len: usize,
    /// True only when this save appended at least one new rollup during `compact_if_needed`.
    pub compacted_this_save: bool,
    /// Pre-verified audit result computed on the background save worker (including watermark/trust
    /// persistence) so the UI thread never runs full-workbook SHA-256 / ECDSA / JSON I/O on save.
    pub precomputed_verification: Option<Option<sheetcore::audit::AuditVerification>>,
}

/// Result returned by an asynchronous `AuditSync` verification worker, carrying the exact
/// verified workbook snapshot (`baseline`) plus launch-time `doc_gen`/`event_seq` so concurrent
/// edits made during verification are preserved rather than silently absorbed into the baseline.
pub(crate) struct AuditSyncAsyncResult {
    pub doc_uid: u64,
    pub doc_gen: u64,
    pub event_seq: u64,
    pub verified: Option<(
        std::sync::Arc<sheetcore::audit::AuditLog>,
        Option<sheetcore::audit::AuditVerification>,
        Option<std::sync::Arc<Workbook>>,
    )>,
}

/// Result returned by an asynchronous crash-recovery audit verification worker so large
/// recovered workbooks never block the UI thread reading the original `.xlsx` and hashing.
pub(crate) struct AuditRecoveryAsyncResult {
    pub doc_uid: u64,
    pub doc_gen: u64,
    pub baseline: std::sync::Arc<Workbook>,
    pub verification: Option<sheetcore::audit::AuditVerification>,
    pub external_gap_hash: Option<String>,
    pub gap_note: &'static str,
    pub rev_count_at_last_save: usize,
}

/// Snapshot of workbook- and sheet-level formula invariants captured at `OpenMsg::Loaded` so
/// `OpenMsg::DepsReady` / `OpenMsg::Recalced` only reuse/patch loaded `Deps` when no structural,
/// defined-name, table, filter/hidden-row, array, or calculation-mode mutation occurred in flight.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenBaselineFingerprint {
    coord_epoch: u64,
    date_system: u8,
    compatibility_version: u32,
    calc_manual: bool,
    precision_as_displayed: bool,
    calc_iterate: bool,
    calc_max_iterations: u32,
    calc_max_change_bits: u64,
    names_hash: u64,
    sheets: Vec<OpenSheetBaselineFp>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OpenSheetBaselineFp {
    identity: u64,
    name_hash: u64,
    tables_hash: u64,
    arrays_hash: u64,
    hidden_rows_rev: u64,
    hidden_rows_user_rev: u64,
    display_style_rev: u64,
    merges_rev: u64,
}

impl OpenBaselineFingerprint {
    pub(crate) fn capture(wb: &Workbook) -> Self {
        use std::hash::{Hash, Hasher};
        let mut nh = std::collections::hash_map::DefaultHasher::new();
        wb.names.hash(&mut nh);
        let names_hash = nh.finish();
        let sheets = wb
            .sheets
            .iter()
            .map(|sh| {
                let mut sh_name_h = std::collections::hash_map::DefaultHasher::new();
                sh.name.hash(&mut sh_name_h);
                let mut th = std::collections::hash_map::DefaultHasher::new();
                sh.tables.len().hash(&mut th);
                for t in &sh.tables {
                    t.name.hash(&mut th);
                    t.range.hash(&mut th);
                    t.header_row.hash(&mut th);
                    t.totals_row.hash(&mut th);
                    t.columns.len().hash(&mut th);
                    for col in &t.columns {
                        col.hash(&mut th);
                    }
                }
                let mut ah = std::collections::hash_map::DefaultHasher::new();
                sh.arrays.hash(&mut ah);
                OpenSheetBaselineFp {
                    identity: sh.identity,
                    name_hash: sh_name_h.finish(),
                    tables_hash: th.finish(),
                    arrays_hash: ah.finish(),
                    hidden_rows_rev: sh.hidden_rows.revision(),
                    hidden_rows_user_rev: sh.hidden_rows_user.revision(),
                    display_style_rev: sh.display_style_revision(),
                    merges_rev: sh.merges_revision(),
                }
            })
            .collect();
        Self {
            coord_epoch: wb.coord_epoch(),
            date_system: wb.date_system as u8,
            compatibility_version: wb.compatibility_version,
            calc_manual: wb.calc_manual,
            precision_as_displayed: wb.precision_as_displayed,
            calc_iterate: wb.calc_iterate,
            calc_max_iterations: wb.calc_max_iterations,
            calc_max_change_bits: wb.calc_max_change.to_bits(),
            names_hash,
            sheets,
        }
    }

    pub(crate) fn matches(&self, live: &Workbook) -> bool {
        let cur = Self::capture(live);
        if self.coord_epoch != cur.coord_epoch
            || self.date_system != cur.date_system
            || self.compatibility_version != cur.compatibility_version
            || self.calc_manual != cur.calc_manual
            || self.precision_as_displayed != cur.precision_as_displayed
            || self.calc_iterate != cur.calc_iterate
            || self.calc_max_iterations != cur.calc_max_iterations
            || self.calc_max_change_bits != cur.calc_max_change_bits
            || self.names_hash != cur.names_hash
            || self.sheets.len() != cur.sheets.len()
        {
            return false;
        }
        self.sheets.iter().zip(&cur.sheets).all(|(a, b)| {
            a.identity == b.identity
                && a.name_hash == b.name_hash
                && a.tables_hash == b.tables_hash
                && a.arrays_hash == b.arrays_hash
                && a.hidden_rows_rev == b.hidden_rows_rev
                && a.hidden_rows_user_rev == b.hidden_rows_user_rev
                && a.merges_rev == b.merges_rev
        }) && (self
            .sheets
            .iter()
            .zip(&cur.sheets)
            .all(|(a, b)| a.display_style_rev == b.display_style_rev)
            || !style_may_change_cached_results(live))
    }
}

/// 后台高清 PNG 导出的数据源：命中预览缓存时直接复用 `Arc<Out>`，未命中时在后台线程生成，绝不阻塞 UI。
pub(crate) enum PngExportSource {
    Cached {
        page_size: (f32, f32),
        out: std::sync::Arc<sheetcore::print::Out>,
    },
    RenderInBackground {
        wb: Workbook,
        sheet_idx: usize,
        setup: sheetcore::page::PageSetup,
        regions: Vec<sheetcore::print::PrintRect>,
        req_page: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AutosaveFormatPause {
    pub(crate) doc_gen: Option<u64>,
    pub(crate) last_edit: Option<Instant>,
    pub(crate) target: PathBuf,
    pub(crate) biff8_source: Option<[u8; 32]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ForeignHostSavePause {
    pub(crate) target: PathBuf,
    pub(crate) host: String,
    pub(crate) user: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AutosaveCanSaveCache {
    path: PathBuf,
    load_incomplete: bool,
    has_office_source: bool,
    has_biff8_source: bool,
    has_xlsb_source: bool,
    has_signature_source: bool,
    office_enabled: bool,
    can_save: bool,
}

/// RAII handle around `sheetcore::xlsx::LoadControl` that automatically cancels an
/// in-flight open (including Office COM / BIFF8 loads) if its owning `DocumentTasks`
/// is dropped (tab closed, replaced by a new open, or app exit) without calling `disarm()`.
pub(crate) struct OpenControl {
    ctrl: std::sync::Arc<sheetcore::xlsx::LoadControl>,
    armed: bool,
}

impl OpenControl {
    pub(crate) fn new(ctrl: std::sync::Arc<sheetcore::xlsx::LoadControl>) -> Self {
        Self { ctrl, armed: true }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }

    pub(crate) fn cancel(&self) {
        self.ctrl.cancel();
    }
}

impl std::ops::Deref for OpenControl {
    type Target = sheetcore::xlsx::LoadControl;

    fn deref(&self) -> &Self::Target {
        &self.ctrl
    }
}

impl Drop for OpenControl {
    fn drop(&mut self) {
        if self.armed {
            self.ctrl.cancel();
        }
    }
}

pub(crate) struct PendingCsvExport {
    pub target: PathBuf,
    pub rx: Receiver<Result<(), String>>,
}

/// UI-thread snapshot of backup/history preferences passed into background save workers so
/// saves never re-read `ui.ini` from disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SaveBackupPrefs {
    pub local_history: bool,
    pub backup_enabled: bool,
    pub backup_on_save: bool,
}

impl SaveBackupPrefs {
    pub(crate) fn from_prefs(prefs: &crate::ui_prefs::UiPrefs) -> Self {
        Self {
            local_history: prefs.local_history,
            backup_enabled: prefs.backup_enabled,
            backup_on_save: prefs.backup_on_save,
        }
    }
}

/// Per-tab scheduling context passed from `tick_autosave` into `autosave_due_for_doc_with_ctx`.
#[derive(Clone, Copy, Default)]
pub(crate) struct AutosaveContext<'a> {
    /// Query the room only when the result can change this tab's debounce window.
    pub shared_active_peers: Option<&'a dyn Fn() -> bool>,
    /// Count of currently dirty large (`> 50k` cells) workbooks competing for autosave in this window.
    pub dirty_large_tabs: usize,
    /// True while a cell/note editor or keyboard input is active.
    pub is_editing: bool,
    /// Timestamp of the most recent active typing/IME input event.
    pub last_typing_input: Option<Instant>,
    /// True when a background recalculation (`bg_recalc_rx`) is currently in flight for this tab.
    pub bg_recalc_active: bool,
}

/// Snapshot captured during `DocumentTasks::poll_save` right before receipt adoption so
/// `doc_io::save::poll_save` can distinguish concurrent edits from a non-converging save receipt.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SaveReceiptCheck {
    pub dirty_before_adopt: bool,
    pub save_start_gen: Option<u64>,
    pub bg_adopted_gen_bumps: u64,
}

/// Member-panel requests that explicitly replace this workbook. Save and load
/// receivers already belong to the document. The separate probe needs the
/// request number too, even when the user has asked for the same address again.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum JoinStep {
    Saving,
    AwaitingReload,
    Loading,
    Loaded,
    Probing,
    Connecting(u64),
}

pub(crate) struct MemberJoin {
    pub id: u64,
    pub step: JoinStep,
    pub original: PathBuf,
    pub copy: Option<PathBuf>,
    pub addr: String,
    pub expected_room: Option<String>,
    /// Taken from the matching form at submission, consumed before connecting.
    pub submitted_password: String,
    uid: u64,
    instance: u64,
    session: u64,
    edits: u64,
}

impl MemberJoin {
    pub fn new(
        uid: u64, generation: u64, doc: &crate::doc_session::DocState,
        original: PathBuf, copy: Option<PathBuf>, addr: String, step: JoinStep,
    ) -> Box<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let expected_room = doc.collab.observed_member_room(&original, &addr);
        Box::new(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed), step, original, copy, addr, uid, expected_room,
            submitted_password: String::new(),
            instance: doc.instance_epoch, session: doc.collab.collab_session_epoch,
            edits: generation.wrapping_sub(doc.calc.silent_recalc_gen_bumps),
        })
    }

    pub fn matches(
        &self, uid: u64, generation: u64, doc: &crate::doc_session::DocState, wb: &Workbook,
    ) -> bool {
        // Only a successful copy receipt authorizes moving to the copy. Only
        // the requested Loaded message may move it back to the original.
        let path = match self.step {
            JoinStep::AwaitingReload | JoinStep::Loading => self.copy.as_ref().unwrap_or(&self.original),
            _ => &self.original,
        };
        uid == self.uid && doc.instance_epoch == self.instance
            && !doc.calc.pending_pivot_action()
            && doc.collab.collab_session_epoch == self.session
            && generation.wrapping_sub(doc.calc.silent_recalc_gen_bumps) == self.edits
            && wb.path.as_ref() == Some(path)
            && (!wb.dirty || (self.step == JoinStep::Loading && self.copy.is_none()))
    }

    pub fn accepts_copy(&self, path: &Path, check: Option<SaveReceiptCheck>, before: u64) -> bool {
        self.copy.as_deref() == Some(path) && path != self.original.as_path()
            && check.is_some_and(|c| c.save_start_gen.is_some_and(|start|
                start.wrapping_add(c.bg_adopted_gen_bumps) == before))
    }

    /// Foreground loads allocate a new uid, parked loads keep theirs.
    pub fn loaded(&mut self, uid: u64, generation: u64, doc: &crate::doc_session::DocState) {
        self.uid = uid;
        self.instance = doc.instance_epoch;
        self.session = doc.collab.collab_session_epoch;
        self.edits = generation.wrapping_sub(doc.calc.silent_recalc_gen_bumps);
        self.step = JoinStep::Loaded;
    }

    pub fn connecting(&mut self, connection: u64, session: u64) {
        self.step = JoinStep::Connecting(connection);
        self.session = session;
    }
}

#[derive(Default)]
pub(crate) struct DocumentTasks {
    /// A tab rename can change the next checkpoint without changing doc_gen.
    pub(crate) recovery_name_revision: u64,
    /// 每个文档单独排队，失败的草稿排到尚未尝试的文档后面。
    pub(crate) recovery_last_attempt: Option<Instant>,
    pub(crate) pending_discard: Option<crate::recovery::PendingDiscard>,
    pub(crate) schedule: crate::recalc_sched::BookSchedule,
    pub open_rx: Option<Receiver<OpenMsg>>,
    /// Park with the destination tab. Closing it drops the receiver and any late import.
    pub import_wb_rx: Option<(u64, Receiver<Result<Workbook, String>>)>,
    /// Dedicated side channel for parallel post-open audit verification, revision log, recent list,
    /// and saved views so `open_rx` keeps its exact `Loaded -> DepsReady/Recalced` protocol.
    pub open_aux_rx: Option<Receiver<super::OpenAuxData>>,
    /// Worker-computed external-link trust result (`0 = unknown, 1 = no untrusted links, 2 = untrusted`)
    /// so `poll_open` skips re-scanning 90k+ formulas on the UI thread when `DepsReady`/`Recalced` arrives.
    pub open_untrusted_xlinks: Option<std::sync::Arc<std::sync::atomic::AtomicU8>>,
    /// When `true`, the open worker delivers `OpenAuxData` on `open_aux_rx` in parallel with
    /// dependency building so `OpenMsg::Loaded` does zero sync disk I/O or full-workbook hashing.
    pub open_aux_pending: bool,
    /// Per-document async audit verification channel (carried across tab switches with `ParkedDoc`).
    pub audit_verify_rx: Option<Receiver<(u64, u64, Option<sheetcore::audit::AuditVerification>)>>,
    /// Per-document async `AuditSync` verification channel (carried across tab switches with `ParkedDoc`).
    pub audit_sync_rx: Option<Receiver<AuditSyncAsyncResult>>,
    /// Per-document async crash-recovery audit baseline & verification channel.
    pub audit_recovery_rx: Option<Receiver<AuditRecoveryAsyncResult>>,
    /// Per-document async guest audit attestation digest `(doc_uid, doc_id, base_seq, digest)`.
    pub audit_attest_rx: Option<Receiver<(u64, String, u64, [u8; 32])>>,
    /// Workbook/sheet formula invariants captured when `OpenMsg::Loaded` arrives.
    pub open_baseline_fp: Option<OpenBaselineFingerprint>,
    /// Per-sheet `cell_revision()` updated ONLY after `fast_recalc_cells` records edited keys during open;
    /// any mismatch on `DepsReady`/`Recalced` proves an untracked mutation occurred.
    pub open_tracked_revs: Vec<u64>,
    /// The first visible caches are still being checked by this document's open worker.
    pub checking_open_formulas: bool,
    pub refresh_pivots_on_open: Vec<u64>,
    pub reorder: Option<super::data_reorder::Pending>,
    /// A bulk change still being worked out. The workbook does not contain any of it yet.
    pub(crate) long_edit: Option<Box<super::long_edit::LongEdit>>,
    pub busy: bool,
    pub needs_full: bool,
    pub structural_recalc: Option<StructuralCalculation>,
    /// Retain pending edits until a result for this document generation is applied.
    pub dirty_recalc_seeds: std::collections::BTreeSet<sheetcore::formula::deps::CellKey>,
    pub last_edit: Option<Instant>,
    /// Timestamp of the last background recalculation dispatch (distinguishes an isolated
    /// first edit from a rapid consecutive edit burst).
    pub(crate) bg_recalc_last_dispatch: Option<Instant>,
    /// Most recent `last_edit` timestamp observed by background recalc scheduling.
    pub(crate) bg_recalc_prev_edit: Option<Instant>,
    /// Sticky burst-debounce flag for the current pending recalc wave (250ms quiet window,
    /// 1500ms anti-starvation ceiling). Cleared when a worker dispatches or recalc settles.
    pub(crate) bg_recalc_debouncing: bool,
    pub autosave_dirty_since: Option<Instant>,
    /// First timestamp observed while a live collaboration Guest has unconfirmed local edits
    /// waiting on Host acknowledgment, preventing continuous typing against a stalled Host
    /// from indefinitely resetting the AutoRecover grace window.
    pub(crate) guest_unconfirmed_since: Option<Instant>,
    /// Highest `last_edit` timestamp observed in the current dirty wave (forward-only so tests
    /// rewinding `last_edit` to simulate elapsed time do not look like a burst).
    autosave_observed_edit: Option<Instant>,
    /// Count of distinct forward-advancing edits observed in the current dirty wave.
    autosave_wave_edits: u16,
    /// Timestamp of the most recently completed automatic save for this document.
    pub(crate) last_autosave_completed_at: Option<Instant>,
    pub autosave_retry_at: Option<Instant>,
    /// The user knows that autosave waits for pictures this document never received.
    pub(crate) autosave_missing_pictures_told: bool,
    /// Whether the pictures left in the package can still be found there.
    pub(crate) pictures: crate::doc_io::pictures::PictureCheck,
    /// Only an explicitly requested disconnected copy may omit unavailable pictures.
    pub(crate) picture_copy: Option<Box<PictureCopy>>,
    /// When a BIFF8 `.xls` save hits a deterministic format ceiling or unsupported metadata
    /// error, pause automatic retries until the user edits the workbook, updates its source
    /// baseline, or triggers an explicit manual save.
    pub(crate) autosave_paused_for_format: Option<AutosaveFormatPause>,
    /// Pause background autosave retries for a path actively hosted by another collaborator
    /// so we never spin a 12-second error storm; cleared on save success, Save As, or host departure.
    pub(crate) autosave_paused_for_foreign_host: Option<Box<ForeignHostSavePause>>,
    pub(crate) member_join: Option<Box<MemberJoin>>,
    /// Cached result of `can_save_document_to(wb, wb.path)` for non-OOXML/non-XLS extensions so
    /// per-frame `autosave_due` never repeats filesystem `canonicalize()` or `lossy_features()` scans.
    autosave_can_save_cache: Option<AutosaveCanSaveCache>,
    /// Pure write/commit I/O duration (`write_ms`) of the most recent completed save, excluding
    /// pre-save revision barrier waits, SMB lock probes, recalculation/audit preparation, and
    /// pre-/post-save history/backup captures. Never includes UI polling latency.
    pub last_save_ms: Option<u64>,
    /// Saved generation and adopted generation, only for a clean same-path save.
    pub(crate) clean_save_generations: Option<(u64, u64)>,
    /// Ctrl+S requested a second snapshot while the previous one was being written.
    pub manual_save_queued: bool,
    /// Ctrl+S arrived while this document's formulas were still being calculated by a worker
    /// (background recalculation, open-time check or F9). The save starts as soon as that result
    /// is adopted, instead of recalculating the same snapshot a second time on the save worker.
    pub(crate) save_after_recalc: bool,
    /// A close-time Save As stays on its document through deferral and retry, including
    /// while parked. Clear only on cancellation or after adopting the new file's receipt.
    pub(crate) close_save_as_uid: Option<u64>,
    pub private_part_edit_consent: Option<u64>,
    /// A shared document inherits the host preference until the room switch is changed.
    pub shared_autosave: Option<bool>,
    /// Preserve save authority when a tab leaves its collaboration session.
    /// A former guest must not automatically overwrite a shared workbook.
    pub autosave_after_detach: Option<bool>,
    pub saving: Option<PendingSave>,
    /// Guest `site` IDs waiting on the currently in-flight `saving` task so async failure
    /// sends `Msg::SaveRejected` instead of leaving guests stuck in `delegated_save_pending`.
    pub pending_save_requesters: Vec<u32>,
    /// Guest `site` IDs queued for the follow-up save (`manual_save_queued`) when a `SaveReq`
    /// arrives for newer dirty edits while another save is already in flight on the host.
    pub queued_save_requesters: Vec<u32>,
    /// Save requests (connection, site, name, arrival) that overtook edits still waiting to be
    /// applied. They are answered as soon as the workbook contains those edits.
    pub(crate) deferred_save_requests: Vec<(u64, u32, String, Instant)>,
    /// Most recent `(undo_id, changed_cells)` already attributed by `commit_cow_batch_tx`,
    /// reused by an immediately following `record_cow_batch_revision_and_audit` to avoid rescanning.
    pub(crate) last_cow_audit_undo: Option<(u64, usize)>,
    /// Ordered after the edits represented by the next user-document save.
    pub(crate) revision_barrier: crate::RevisionBarrier,
    /// Set only by a user-document save, never for temporary exports or recovery snapshots.
    pub history_root: Option<PathBuf>,
    pub automatic_history_save: bool,
    /// UI-thread snapshot of `local_history` / `backup_enabled` / `backup_on_save` for the next save.
    pub(crate) save_backup_prefs: Option<SaveBackupPrefs>,
    /// Whether the currently in-flight `saving` job was dispatched as an automatic save.
    save_inflight_is_autosave: bool,
    save_transient_error: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Whether the most recently completed `poll_save` was an automatic save (consumed by `on_backup_doc_saved`).
    last_save_was_autosave: bool,
    /// `(target_path, package_digest)` from this document's most recent successful save in this session.
    last_saved_target_digest: Option<(PathBuf, [u8; 32])>,
    /// Quiet manual, delegated and close saves are not automatic saves.
    pub(crate) large_autosave_running: bool,
    pub history_warning: Option<Receiver<String>>,
    pub pending_host: bool,
    pub pending_join: Option<String>,
    /// 后台全量重算的取消标志与进度（QA-07.3）：Esc 置位，状态栏读计数
    pub recalc_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pub recalc_done: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    pub recalc_total: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    /// UI-29.3：加载遮罩上显示的文件名、起始时刻、路径与字节进度/取消控制器（打开完成即清空）
    pub open_label: Option<String>,
    pub open_started: Option<Instant>,
    pub open_path: Option<PathBuf>,
    pub(crate) pending_duplicate_owner: Option<PathBuf>,
    /// Waiting for the open password on this tab. Only the error text is retained.
    pub(crate) pending_open_password: Option<String>,
    pub open_ctrl: Option<OpenControl>,
    /// 后台加载/手动重算发起时各表的 cell_revision 快照（纯格式变更不丢弃结果）
    pub open_recalc_revs: Vec<u64>,
    /// 大文件快速解锁首屏后，异步补齐的磁盘 SHA-256 基准指纹
    pub base_hash_rx: Option<Receiver<(PathBuf, String)>>,
    /// 打印工作室单页高清 PNG 后台导出通道（光栅化/编码/落盘全在后台线程执行）
    pub png_export: Option<Receiver<Result<(PathBuf, u32), String>>>,
    #[cfg(test)]
    pub png_export_last_cached: Option<bool>,
    pub csv_export: Option<PendingCsvExport>,
    pub multiselect_export: Option<Receiver<Result<(PathBuf, usize), String>>>,
    /// 下一次保存时自动附加防篡改审计提交所需的基线与署名上下文（由 `start_save_checked` 消费）
    pub next_audit_ctx: Option<AuditSaveContext>,
    /// 最近一次发起保存时的本机编辑记录绝对序号（无审计链时也据此区分已保存与待保存）
    pub audit_rev_mark: usize,
    /// 后台保存线程回传的新审计基线与消费游标通道（不改动 `PendingSave` 签名，兼容既有单测）
    audit_baseline_rx: Option<Receiver<AuditSaveReceipt>>,
    /// 最近一次审计保存完成后的回执快照（供 `main.rs` 精准推进基线、清理已提交事件并广播 `AuditSync`）
    pub last_audit_saved_receipt: Option<AuditSaveReceipt>,
    /// Whether the active `saving` worker is running formula recalculation on its snapshot.
    pub(crate) save_recalculating: bool,
    /// Cleared on the save worker thread the instant in-save formula calculation completes
    /// (before audit hashing, PreSave backup, ZIP compression, and SMB replace), so UI
    /// `bg_recalc_rx` adoption and follow-up calculation are never blocked across I/O.
    pub(crate) save_recalc_active: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Per-sheet `cell_revision()` installed by a clean (`!wb.dirty`) `bg_recalc_rx` preview
    /// during the post-recalc I/O phase of an active recalculating save, plus its `doc_gen`
    /// bump count so `poll_save` preserves exact `apply_all` & `clean_save_generations` parity.
    pub(crate) save_bg_adopted_revs: Option<Vec<u64>>,
    pub(crate) save_bg_adopted_gen_bumps: u64,
    /// Set when a post-edit `bg_recalc_rx` has already moved `wb` past the in-flight save's
    /// snapshot so `poll_save` does not overwrite newer UI formula values or re-dirty seeds.
    pub(crate) save_superseded_by_bg_recalc: bool,
    /// Per-sheet `cell_revision()` tracked across `fast_recalc_cells` during a recalculating save.
    pub(crate) save_tracked_revs: Vec<u64>,
    /// Cells edited via `fast_recalc_cells` while a recalculating save is in flight.
    pub(crate) save_concurrent_edits: Vec<sheetcore::formula::deps::CellKey>,
    /// Set if an untracked, structural, or >2048-cell mutation occurred during a recalculating save.
    pub(crate) save_concurrent_edits_overflow: bool,
    /// 正在协作中。此时另存的副本仍会收到主持人的内容，下次另存还要询问是否加密。
    pub(crate) save_in_room: bool,
    /// Export snapshot through the normal checked writer without adopting it.
    pub(crate) exporting_copy: bool,
    /// Optional fresh `Deps` supplied by `doc_io/save.rs` for the current `poll_save` call so
    /// concurrent edits can adopt untainted cross-sheet results. On accepting a worker's
    /// dynamic graph this slot returns it with its calculated cells, preserving
    /// `poll_save`'s public signature.
    pub(crate) save_poll_deps: Option<std::sync::Arc<sheetcore::formula::deps::Deps>>,
    /// Outcome of calculated-snapshot adoption from the most recent completed `poll_save`.
    pub(crate) last_save_adoption: SaveCalcAdoption,
    /// Document generation captured when the current background save started.
    save_start_generation: Option<u64>,
    /// Failure to create a copy must not schedule an autosave of an untouched source.
    save_clean_copy: bool,
    /// BIFF8 in-place save receipt from the most recent completed `poll_save`, consumed by
    /// `doc_io::save::poll_save` to sync `wb_base_hash` and broadcast `Msg::Saved`.
    pub(crate) last_biff8_save_receipt: Option<sheetcore::sync::Biff8SaveReceipt>,
    /// OOXML chart disk-part receipt from the most recent completed `poll_save`, consumed by
    /// `doc_io::save::poll_save` to broadcast `Msg::Saved { ooxml_charts }`.
    pub(crate) last_ooxml_chart_save_receipt: Option<sheetcore::sync::OoxmlChartSaveReceipt>,
    /// `pivots_digest` right before and after the most recent completed room save adopted its
    /// receipt, consumed by `doc_io::save::poll_save` to keep peers' causal bases valid.
    pub(crate) last_save_pivots_rebase: Option<([u8; 32], [u8; 32])>,
    /// Pre-adoption save-receipt check from the most recent `Ok` `poll_save`.
    last_save_receipt_check: Option<SaveReceiptCheck>,
    /// Count of consecutive close-time saves that completed without a concurrent edit yet still
    /// left `wb.dirty == true` after receipt adoption.
    pub(crate) close_save_stall_count: u8,
    /// One-shot open-password override applied only to the next background save snapshot
    /// (used by `save_guest_copy` so live `wb.encryption` is never mutated before save succeeds).
    pub(crate) next_save_encryption_override: Option<sheetcore::crypto::EncryptionSettings>,
}

impl DocumentTasks {
    pub(crate) fn joining_at(&self, step: JoinStep) -> bool {
        self.member_join.as_ref().is_some_and(|j| j.step == step)
    }

    pub(crate) fn take_saving_join(&mut self) -> Option<Box<MemberJoin>> {
        self.member_join.take_if(|j| j.step == JoinStep::Saving)
    }

    /// A picture or a copy the user asked for is still being written. CSV has its own slot.
    pub(crate) fn has_pending_copy(&self) -> bool {
        self.png_export.is_some() || self.multiselect_export.is_some()
    }

    /// A change the user asked for is still being worked out on a worker or over several frames.
    pub(crate) fn has_unfinished_edit(&self) -> bool {
        self.reorder.is_some() || self.long_edit.is_some()
    }

    /// Disarm and release `open_ctrl` once loading has already completed normally.
    pub(crate) fn clear_open_ctrl(&mut self) {
        if let Some(mut ctrl) = self.open_ctrl.take() {
            ctrl.disarm();
        }
    }

    pub(crate) fn take_last_save_receipt_check(&mut self) -> Option<SaveReceiptCheck> {
        self.last_save_receipt_check.take()
    }

    pub(crate) fn arm_format_pause(&mut self, wb: &Workbook, doc_gen: u64) {
        if let Some(target) = wb.path.clone() {
            self.autosave_paused_for_format = Some(AutosaveFormatPause {
                doc_gen: Some(doc_gen),
                last_edit: self.last_edit,
                target,
                biff8_source: wb.biff8_source,
            });
            self.autosave_retry_at = None;
        }
    }

    pub(crate) fn foreign_host_autosave_paused_for(&self, path: Option<&PathBuf>) -> bool {
        let Some(path) = path else {
            return false;
        };
        let Some(pause) = self.autosave_paused_for_foreign_host.as_deref() else {
            return false;
        };
        crate::single_instance::same_path_text(&pause.target, path)
    }

    pub(crate) fn clear_foreign_host_autosave_pause(&mut self) {
        self.autosave_paused_for_foreign_host = None;
    }



    pub(crate) fn active_save_generation(&self) -> Option<u64> {
        self.saving.as_ref().and(self.save_start_generation)
    }

    #[cfg(test)]
    pub(crate) fn set_save_start_generation_for_test(&mut self, generation: Option<u64>) {
        self.save_start_generation = generation;
    }
}

fn is_office_backed_save(wb: &Workbook) -> bool {
    wb.office_source.as_ref().is_some_and(|s| !s.is_fast_native())
}

fn is_legacy_binary_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
        ext.eq_ignore_ascii_case("xls")
            || ext.eq_ignore_ascii_case("xlsb")
            || ext.eq_ignore_ascii_case("et")
            || ext.eq_ignore_ascii_case("ett")
    })
}

pub(crate) fn is_foreign_host_save_error(error: &str) -> bool {
    error.contains("正在主持此文件的实时协作")
}

/// Extract `(user, host)` from `"检测到 {who}（{host}）正在主持此文件的实时协作..."`.
pub(crate) fn parse_foreign_host_save_error(error: &str) -> Option<(String, String)> {
    let marker = "正在主持此文件的实时协作";
    if !error.contains(marker) {
        return None;
    }
    let head = error.split(marker).next()?;
    let after_prefix = head
        .rsplit_once("检测到")
        .map(|(_, rest)| rest)
        .unwrap_or(head)
        .trim();
    let (user_raw, host_raw) = after_prefix
        .rsplit_once('（')
        .and_then(|(u, h)| h.strip_suffix('）').map(|h| (u, h)))
        .or_else(|| {
            after_prefix
                .rsplit_once('(')
                .and_then(|(u, h)| h.strip_suffix(')').map(|h| (u, h)))
        })?;
    let user = user_raw.trim().to_string();
    let host = host_raw.trim().to_string();
    if user.is_empty() && host.is_empty() {
        return None;
    }
    Some((user, host))
}

fn is_deterministic_biff8_save_error(wb: &Workbook, target: &Path, error: &str) -> bool {
    let is_xls = wb.biff8_source.is_some()
        || target
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("xls"));
    if !is_xls {
        return false;
    }
    const TRANSIENT_HINTS: &[&str] = &[
        "文件可能正被其他程序",
        "文件正被其他程序",
        "无法访问网络共享盘或目标路径",
        "没有写入权限",
        "找不到目标目录或路径",
        "目标磁盘空间不足",
        "目标路径过长或包含非法字符",
        "已由其他标签页打开或正在保存",
        "无法启动后台保存线程",
        "保存线程意外退出",
    ];
    if TRANSIENT_HINTS.iter().any(|hint| error.contains(hint)) {
        return false;
    }
    const DETERMINISTIC_HINTS: &[&str] = &[
        "原包写回",
        "原包结构写回",
        "工作簿的保护、设置或对象已改变",
        "超出",
        "超过 .xls",
        "上限",
        "不支持",
        "无法保留",
        "无法原包",
        "来源已被其他进程修改",
        "原文件已被其他进程修改",
        "只能对普通工作表",
        "手动计算工作簿不能保证缓存更新",
        "缺少可验证的自动重算记录",
        "富文本",
        "未完整解析",
        "工作表数据读取不完整",
        "打开不完整",
        "已禁止覆盖保存",
        "文件含加密",
        "工作簿已受保护",
        "文件设置了修改权限",
        "最多 255",
        "受限写回",
    ];
    DETERMINISTIC_HINTS.iter().any(|hint| error.contains(hint))
}

/// Captured before the password prompt. The worker reports the exact set it omitted,
/// so adopting the copy never needs to reopen a potentially remote or encrypted package.
pub(crate) struct PictureCopy {
    uid: u64,
    generation: u64,
    session_matches: bool,
    media_generation: u64,
    media_active: bool,
    pending: usize,
    failed: usize,
    cell_image_count: usize,
    pictures: Vec<(usize, String, bool)>,
    omitted: std::sync::Arc<std::sync::OnceLock<std::collections::HashSet<String>>>,
}

impl PictureCopy {
    fn pictures(wb: &Workbook) -> impl Iterator<Item = (usize, &str, bool)> {
        wb.sheets.iter().enumerate().flat_map(|(sheet, sh)| {
            sh.pictures.iter().map(move |pic| (sheet, pic.part.as_str(), pic.data.is_some()))
        })
    }

    pub(crate) fn new(
        uid: u64, generation: u64, wb: &Workbook, media: &crate::collab_media::GuestMediaState,
    ) -> Box<Self> {
        Box::new(Self {
            uid,
            generation,
            session_matches: false,
            media_generation: media.conn_gen(),
            media_active: media.is_active(),
            pending: media.pending_count(),
            failed: media.failed_count(),
            cell_image_count: wb.cell_images.len(),
            pictures: Self::pictures(wb).map(|(s, p, loaded)| (s, p.to_owned(), loaded)).collect(),
            omitted: Default::default(),
        })
    }

    pub(crate) fn check_session(
        &mut self, uid: u64, generation: u64, media: &crate::collab_media::GuestMediaState,
    ) -> bool {
        self.session_matches = self.uid == uid && self.generation == generation
            && self.media_generation == media.conn_gen()
            && self.media_active == media.is_active()
            && self.pending == media.pending_count() && self.failed == media.failed_count();
        self.session_matches
    }

    pub(crate) fn matches_pictures(&self, wb: &Workbook) -> bool {
        self.cell_image_count == wb.cell_images.len()
            && Self::pictures(wb).eq(self.pictures.iter().map(|(s, p, loaded)| (*s, p.as_str(), *loaded)))
    }
}

/// Only calculators with mutable runtime watches need to carry the isolated
/// index back. It must pass exactly the checks applied to the calculated cells.
pub(crate) struct SaveCalculation {
    snapshot: CalculatedSnapshot,
    graph: Option<std::sync::Arc<sheetcore::formula::deps::Deps>>,
}

pub(crate) struct PendingSave {
    pub target: PathBuf,
    pub rx: Receiver<Result<(SaveReceipt, Option<SaveCalculation>, Duration), String>>,
    pub quiet: bool,
    pub used_dirty_graph: bool,
    /// Host session, collaboration clock, and optional room watermark cursor `(wm_seq, struct_rev)`
    /// represented by this original-file snapshot.
    pub host: Option<(String, u64, Option<(u64, usize)>)>,
    /// The document path when the save started, if it names the same file as `target`.
    /// Decided once: `poll_save` runs every frame and must not resolve paths on a share.
    pub original: Option<PathBuf>,
    /// Open-password override carried by the save snapshot; adopted onto live `wb.encryption`
    /// only when the async save completes with `Ok`.
    pub adopted_encryption: Option<sheetcore::crypto::EncryptionSettings>,
}

impl PendingSave {
    pub(crate) fn changes_path(&self, current: Option<&Path>) -> bool {
        current != Some(self.target.as_path()) && (current.is_none() || current != self.original.as_deref())
    }
}

#[derive(Debug)]
pub(crate) struct CalculatedSnapshot {
    pub revisions: Vec<u64>,
    pub workbook: Box<Workbook>,
}

#[inline]
fn contains_ascii_icase(haystack: &str, needle_lower: &[u8]) -> bool {
    haystack.len() >= needle_lower.len()
        && haystack
            .as_bytes()
            .windows(needle_lower.len())
            .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

// One allowance per result, shared across sheets. A normal incremental recalculation
// visits only forked 256-row column slabs, even on sheets with millions of formulas.
const PARTIAL_CACHE_CELL_LIMIT: usize = 16_384;

fn sheet_calc_is_self_contained(
    sheet: &sheetcore::Sheet,
    other_sheets_have_tables: bool,
    remaining: &mut usize,
) -> bool {
    if !sheet.has_formulas() {
        return true;
    }
    // Without a dependency proof a bare table name (SUM(SalesTbl))
    // is as capable of reading another sheet as a structured reference.
    if other_sheets_have_tables {
        return false;
    }
    for (_, view) in sheet.formula_cells() {
        if *remaining == 0 {
            return false;
        }
        *remaining -= 1;
        let Some(fref) = view.formula_ref() else { continue };
        if fref.contains_bang() {
            return false;
        }
        let has_indirect = match fref {
            sheetcore::store::FormulaRef::Arc(a) => contains_ascii_icase(a.as_ref(), b"indirect"),
            sheetcore::store::FormulaRef::Shared { template, .. } => {
                contains_ascii_icase(template.literals(), b"indirect")
            }
        };
        if has_indirect {
            return false;
        }
    }
    true
}

thread_local! {
    static PARTIAL_SPILL_RESEEDS: std::cell::RefCell<Vec<sheetcore::formula::deps::CellKey>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Drain untainted dynamic-array anchor coordinates collected by the most recent
/// [`CalculatedSnapshot::apply_with_deps_and_edits`] call on this thread so the caller includes
/// them in its follow-up incremental recalculation.
pub(crate) fn take_partial_spill_reseeds() -> Vec<sheetcore::formula::deps::CellKey> {
    PARTIAL_SPILL_RESEEDS.with(|slot| std::mem::take(&mut *slot.borrow_mut()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApplyOutcome {
    /// All sheets matched snapshot revisions and were fully installed.
    FullySynced,
    /// Concurrent edits occurred, but every untainted formula cell across ALL sheets
    /// (including untouched cross-sheet formulas) was safely adopted; only `concurrent_edits`
    /// and their dependents remain dirty.
    PartialUntaintedAdopted,
    /// A dependency query or cache comparison exceeded the synchronous UI work budget, while
    /// workbook invariants and the dependency graph remained valid; an incremental background
    /// job can retry with merged seeds without downgrading to a full-workbook recalculation.
    NeedsIncrementalRetry,
    /// At least one sheet could not be safely partially adopted (e.g. spills, iterative calc,
    /// missing/incomplete dependency graph, or workbook-level invariants changed).
    NeedsFullRecalc,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SaveCalcAdoption {
    /// Save worker ran no calculation, or no calculated caches could be adopted safely.
    #[default]
    None,
    /// All sheets matched snapshot revisions and calculated caches were fully installed.
    FullySynced,
    /// Concurrent edits occurred during save, but untainted sheets/cells were safely adopted
    /// while preserving remaining dirty seeds or full-recalc scheduling.
    PartialAdopted,
}

impl Drop for CalculatedSnapshot {
    fn drop(&mut self) {
        let total_cells: usize = self.workbook.sheets.iter().map(|s| s.len()).sum();
        if total_cells >= crate::recalc_sched::LARGE_WORKBOOK_DISPOSAL_CELLS {
            let old = std::mem::replace(&mut self.workbook, Box::new(Workbook::new_blank()));
            crate::recalc_sched::drop_large_boxed_workbook_and_collect(old);
        }
    }
}

impl CalculatedSnapshot {
    fn workbook_invariants_match(&self, live: &Workbook) -> bool {
        let calc = &self.workbook;
        live.date_system == calc.date_system
            && live.compatibility_version == calc.compatibility_version
            && live.names == calc.names
            && live.calc_manual == calc.calc_manual
            && live.precision_as_displayed == calc.precision_as_displayed
            && (live
                .sheets
                .iter()
                .zip(&calc.sheets)
                .all(|(l, s)| l.display_style_revision() == s.display_style_revision())
                // Conditional formatting and notes share the display revision.
                // Prove that the actual inputs to CELL(format/protect) are still
                // shared before falling back to the bounded formula check.
                || (!live.precision_as_displayed
                    && live.styles.ptr_eq(&calc.styles)
                    && live.sheets.iter().zip(&calc.sheets).all(|(l, s)| {
                        l.styles.version() == s.styles.version()
                            && l.row_styles.ptr_eq(&s.row_styles)
                            && l.col_styles.ptr_eq(&s.col_styles)
                    }))
                || !style_may_change_cached_results(live))
            && live
                .sheets
                .iter()
                .zip(&calc.sheets)
                .all(|(l, s)| l.merges_revision() == s.merges_revision())
            && live.calc_iterate == calc.calc_iterate
            && live.calc_max_iterations == calc.calc_max_iterations
            && live.calc_max_change == calc.calc_max_change
            && live.links.len() == calc.links.len()
            && live.links.iter().zip(&calc.links).all(|(a, b)| {
                std::sync::Arc::ptr_eq(&a.cache.0, &b.cache.0)
                    && a.index == b.index
                    && a.target == b.target
                    && a.abs == b.abs
                    && a.sheets == b.sheets
                    && a.defined_names == b.defined_names
            })
            && live.sheets.len() == self.revisions.len()
            && live.sheets.len() == calc.sheets.len()
            && live
                .sheets
                .iter()
                .zip(&calc.sheets)
                .all(|(sh, result)| sh.identity == result.identity && sh.name == result.name)
    }

    #[inline]
    fn sheet_matches(sh: &sheetcore::Sheet, result: &sheetcore::Sheet, rev: u64) -> bool {
        sh.identity == result.identity
            && sh.cell_revision() == rev
            && sh.name == result.name
            && sh.tables == result.tables
            && sh.hidden_rows == result.hidden_rows
            && sh.hidden_rows_user == result.hidden_rows_user
            && sh.arrays == result.arrays
    }

    /// Strict all-or-nothing installation used when adopting a full save receipt.
    pub fn apply_all(mut self, live: &mut Workbook) -> bool {
        if !self.workbook_invariants_match(live) {
            return false;
        }
        let calc = &mut self.workbook;
        if !live
            .sheets
            .iter()
            .zip(&calc.sheets)
            .zip(&self.revisions)
            .all(|((sh, result), &rev)| Self::sheet_matches(sh, result, rev))
        {
            return false;
        }
        for (sheet, result) in live.sheets.iter_mut().zip(&mut calc.sheets) {
            sheet.take_calculation(result);
        }
        live.calc_pending = calc.calc_pending;
        live.calc_pending_sheets = std::mem::take(&mut calc.calc_pending_sheets);
        live.adopt_runtime_cycles(calc);
        live.mark_recalc_synced();
        true
    }

    /// Install calculated results onto `live`. If all sheets remain untouched, installs everything
    /// and returns `true`. If some sheet was edited concurrently, still preserves calculated caches
    /// for untouched self-contained sheets while returning `false` so dirty sheets remain scheduled.
    pub fn apply(self, live: &mut Workbook) -> bool {
        self.apply_with_deps_and_edits(live, None, &[]) == ApplyOutcome::FullySynced
    }

    #[allow(dead_code)]
    pub(crate) fn apply_with_deps(
        self,
        live: &mut Workbook,
        deps: Option<&sheetcore::formula::deps::Deps>,
    ) -> bool {
        self.apply_with_deps_and_edits(live, deps, &[]) == ApplyOutcome::FullySynced
    }

    /// Install calculated results onto `live`.
    /// - If all sheets stayed untouched, installs everything and returns `ApplyOutcome::FullySynced`.
    /// - If concurrent edits occurred in `concurrent_edits` and `deps` is available (without
    ///   requiring full recalc / iterative calc / spills), adopts calculated formula caches for
    ///   EVERY formula cell OUTSIDE `deps.edit_closure(concurrent_edits)` across ALL sheets
    ///   (including untouched sheets with cross-sheet refs or defined names) and returns
    ///   `ApplyOutcome::PartialUntaintedAdopted`.
    /// - Otherwise returns `ApplyOutcome::NeedsFullRecalc` so callers keep `needs_full = true`
    ///   and preserve `fullCalcOnLoad="1"` on save until recalculation truly finishes.
    pub(crate) fn apply_with_deps_and_edits(
        mut self,
        live: &mut Workbook,
        deps: Option<&sheetcore::formula::deps::Deps>,
        concurrent_edits: &[(usize, u32, u32)],
    ) -> ApplyOutcome {
        PARTIAL_SPILL_RESEEDS.with(|slot| slot.borrow_mut().clear());
        if !self.workbook_invariants_match(live) {
            return ApplyOutcome::NeedsFullRecalc;
        }
        let calc = &mut self.workbook;
        let clean_flags: Vec<bool> = live
            .sheets
            .iter()
            .zip(&calc.sheets)
            .zip(&self.revisions)
            .map(|((sh, result), &rev)| Self::sheet_matches(sh, result, rev))
            .collect();
        if clean_flags.iter().all(|&ok| ok) {
            for (sheet, result) in live.sheets.iter_mut().zip(&mut calc.sheets) {
                sheet.take_calculation(result);
            }
            live.calc_pending = calc.calc_pending;
            live.calc_pending_sheets = std::mem::take(&mut calc.calc_pending_sheets);
            live.adopt_runtime_cycles(calc);
            live.mark_recalc_synced();
            return ApplyOutcome::FullySynced;
        }
        // Below, formula results can be copied without the inputs rounded for them.
        live.discard_displayed_precision_baseline();
        let sheets_structurally_match = live.sheets.iter().zip(&calc.sheets).all(|(sh, res)| {
            sh.tables == res.tables
                && sh.hidden_rows == res.hidden_rows
                && sh.hidden_rows_user == res.hidden_rows_user
                && sh.arrays == res.arrays
        });
        let partial_plan = if !concurrent_edits.is_empty()
            && !live.calc_iterate
            && sheets_structurally_match
            && let Some(d) = deps
            && !d.requires_full_recalc()
        {
            const UI_TAINTED_CLOSURE_LIMIT: usize = 16_384;
            if concurrent_edits.len() > UI_TAINTED_CLOSURE_LIMIT {
                return ApplyOutcome::NeedsIncrementalRetry;
            }
            match d.edit_closure_limited(concurrent_edits, UI_TAINTED_CLOSURE_LIMIT) {
                Some(mut tainted) => {
                    tainted.extend(concurrent_edits.iter().copied());
                    let mut tainted_sheets = vec![false; live.sheets.len()];
                    for &(si, _, _) in &tainted {
                        if let Some(slot) = tainted_sheets.get_mut(si) {
                            *slot = true;
                        }
                    }
                    Some((tainted, tainted_sheets))
                }
                None => return ApplyOutcome::NeedsIncrementalRetry,
            }
        } else {
            None
        };
        let untainted_sheets = partial_plan.as_ref().map(|(_, ts)| ts.as_slice());
        // 1) Adopt completely untouched sheets (either self-contained, or untainted by the
        //    concurrent-edit closure — including cross-sheet refs, defined names and spills!)
        let mut adopted_full = vec![false; live.sheets.len()];
        // A known tainted closure wins over textual self-containment. Visit
        // the remaining formula slabs below instead of installing the sheet.
        let allow_self_contained =
            partial_plan.is_none() && live.names.is_empty() && !live.calc_iterate;
        let mut remaining = PARTIAL_CACHE_CELL_LIMIT;
        if allow_self_contained || untainted_sheets.is_some() {
            let table_sheet_count = if allow_self_contained {
                live.sheets
                    .iter()
                    .zip(&calc.sheets)
                    .filter(|(s, old)| !s.tables.is_empty() || !old.tables.is_empty())
                    .count()
            } else {
                0
            };
            for (si, ((sheet, result), &is_clean)) in live
                .sheets
                .iter_mut()
                .zip(&mut calc.sheets)
                .zip(&clean_flags)
                .enumerate()
            {
                if !is_clean {
                    continue;
                }
                let untainted_clean = untainted_sheets.is_some_and(|ts| !ts[si]);
                let can_take = untainted_clean || {
                    if !allow_self_contained {
                        false
                    } else {
                        let other_sheets_have_tables = if sheet.tables.is_empty() && result.tables.is_empty() {
                            table_sheet_count > 0
                        } else {
                            table_sheet_count > 1
                        };
                        sheet_calc_is_self_contained(sheet, other_sheets_have_tables, &mut remaining)
                    }
                };
                if can_take {
                    sheet.take_calculation(result);
                    live.calc_pending_sheets.remove(&si);
                    adopted_full[si] = true;
                }
            }
        }
        // 2) Partial cell-level adoption across remaining sheets outside the tainted closure.
        if let Some((tainted, _)) = partial_plan {
            // Collect first, so a late overflow cannot leave a half-applied cache on
            // a sheet that is still changing. Whole-sheet adoptions above are independent.
            let mut updates = Vec::new();
            let mut total_reseeds: Vec<(usize, u32, u32)> = Vec::new();
            for (si, (sheet, result)) in live
                .sheets
                .iter_mut()
                .zip(&calc.sheets)
                .enumerate()
            {
                if adopted_full[si] {
                    continue;
                }
                if sheet.cell_version() == result.cell_version()
                    && sheet.spill_shapes.ptr_eq(&result.spill_shapes)
                    && sheet.spilled.ptr_eq(&result.spilled)
                {
                    live.calc_pending_sheets.remove(&si);
                    continue;
                }
                let mut reseeded: Vec<(usize, u32, u32)> = Vec::new();
                if !result.spill_shapes.is_empty() || !sheet.spill_shapes.is_empty() {
                    if let Err(outcome) = Self::collect_spill_reseeds(
                        si, sheet, result, &tainted, &mut reseeded, &mut remaining,
                    ) {
                        return outcome;
                    }
                }
                let reseeded_set: std::collections::HashSet<(usize, u32, u32)> =
                    reseeded.iter().copied().collect();
                for (cref, calc_view) in result.formula_cache_candidates(sheet) {
                    if remaining == 0 {
                        return ApplyOutcome::NeedsIncrementalRetry;
                    }
                    remaining -= 1;
                    let key = (si, cref.row, cref.col);
                    if tainted.contains(&key) || reseeded_set.contains(&key) {
                        continue;
                    }
                    if let Some(live_view) = sheet.get_view(cref.row, cref.col)
                        && live_view.same_formula(&calc_view)
                        && !live_view.same_stored_value(&calc_view)
                    {
                        updates.push((key, calc_view.value_owned()));
                    }
                }
                total_reseeds.extend(reseeded);
            }
            for ((si, r, c), val) in updates {
                live.sheets[si].set_formula_cache(r, c, val);
            }
            if !total_reseeds.is_empty() {
                PARTIAL_SPILL_RESEEDS.with(|slot| *slot.borrow_mut() = total_reseeds);
            }
            live.adopt_runtime_cycles(calc);
            return ApplyOutcome::PartialUntaintedAdopted;
        }
        ApplyOutcome::NeedsFullRecalc
    }

    /// Check whether a sheet with dynamic arrays can still be partially adopted. Requires the
    /// same spill layout in both workbooks; untainted anchors whose calculated output differs
    /// from the live values are reported for re-evaluation instead of being copied.
    fn collect_spill_reseeds(
        si: usize,
        live: &sheetcore::Sheet,
        result: &sheetcore::Sheet,
        tainted: &std::collections::HashSet<(usize, u32, u32)>,
        out: &mut Vec<(usize, u32, u32)>,
        remaining: &mut usize,
    ) -> Result<(), ApplyOutcome> {
        if live.spill_shapes.len() != result.spill_shapes.len() {
            return Err(ApplyOutcome::NeedsFullRecalc);
        }
        if result.spill_shapes.len() > *remaining {
            return Err(ApplyOutcome::NeedsIncrementalRetry);
        }
        if live.spill_shapes != result.spill_shapes {
            return Err(ApplyOutcome::NeedsFullRecalc);
        }
        for (anchor, &(rows, cols)) in &result.spill_shapes {
            let key = (si, anchor.row, anchor.col);
            if tainted.contains(&key) {
                // The follow-up pass re-evaluates every tainted cell, including this anchor.
                continue;
            }
            let (rows, cols) = (rows.max(1), cols.max(1));
            let area = u64::from(rows) * u64::from(cols);
            if area > *remaining as u64 {
                return Err(ApplyOutcome::NeedsIncrementalRetry);
            }
            *remaining -= area as usize;
            let differs = (0..rows).any(|dr| {
                (0..cols).any(|dc| {
                    let (r, c) = (anchor.row.saturating_add(dr), anchor.col.saturating_add(dc));
                    live.value(r, c) != result.value(r, c)
                })
            });
            if differs {
                out.push(key);
            }
        }
        Ok(())
    }
}

impl DocumentTasks {
    /// Disconnect producers immediately, but release already delivered large objects off-frame.
    pub(crate) fn discard_open_results(&mut self) {
        self.member_join.take_if(|j| j.step == JoinStep::Loading);
        self.schedule.cancel_open();
        if let Some(rx) = self.open_rx.take() {
            for msg in rx.try_iter() {
                crate::recalc_sched::dispose_large_value(msg);
            }
        }
        if let Some(rx) = self.open_aux_rx.take() {
            for msg in rx.try_iter() {
                crate::recalc_sched::dispose_large_value(msg);
            }
        }
    }

    /// Retire the original channel before the UI can accidentally adopt a result
    /// already sent by F9. The usual cancellation receipt clears the busy state on
    /// the active or parked tab, even if the job never reached a worker.
    pub(crate) fn cancel_manual_recalc(&mut self) -> bool {
        let Some(flag) = self.recalc_cancel.as_ref() else { return false };
        if flag.load(std::sync::atomic::Ordering::Relaxed) { return true; }
        crate::recalc_sched::cancel_queued(flag);
        if let Some(rx) = self.open_rx.take() {
            let (tx, cancelled) = mpsc::channel();
            let _ = tx.send(OpenMsg::RecalcCancelled);
            self.open_rx = Some(cancelled);
            crate::recalc_sched::dispose_large_value(rx);
        }
        true
    }

    pub fn start_png_export_async(
        &mut self,
        source: PngExportSource,
        dpi: u32,
        target: sheetcore::xlsx::SaveTarget,
    ) {
        #[cfg(test)]
        {
            self.png_export_last_cached = Some(matches!(source, PngExportSource::Cached { .. }));
        }
        let (tx, rx) = mpsc::channel();
        self.png_export = Some(rx);
        let tx_err = tx.clone();
        if let Err(err) = crate::recalc_sched::save_worker_pool().submit(move || {
            let res = match source {
                PngExportSource::Cached {
                    page_size: (pw, ph),
                    out,
                } => crate::native_print::render_out_to_png_bytes(pw, ph, dpi, &out)
                    .and_then(|bytes| {
                        target.write_export(|stage| {
                            std::fs::write(stage, bytes)?;
                            Ok(())
                        })
                    })
                    .map(|()| (target.path().to_owned(), dpi))
                    .map_err(|e| format!("{e:#}")),
                PngExportSource::RenderInBackground {
                    wb,
                    sheet_idx,
                    setup,
                    regions,
                    req_page,
                } => {
                    let render_res = (|| -> anyhow::Result<(PathBuf, u32)> {
                        let sheet = wb.sheet(sheet_idx);
                        let layout = sheetcore::print::paginate_regions(sheet, &setup, &regions);
                        let pi = req_page.min(layout.total_pages().saturating_sub(1));
                        let out = sheetcore::print::page_ops_with(
                            &wb,
                            sheet_idx,
                            &layout,
                            pi,
                            wb.path.as_deref(),
                        );
                        let (pw, ph) = layout.page_size;
                        let bytes =
                            crate::native_print::render_out_to_png_bytes(pw, ph, dpi, &out)?;
                        target.write_export(|stage| {
                            std::fs::write(stage, bytes)?;
                            Ok(())
                        })?;
                        Ok((target.path().to_owned(), dpi))
                    })()
                    .map_err(|e| format!("{e:#}"));
                    crate::recalc_sched::drop_large_workbook_and_collect(wb);
                    render_res
                }
            };
            let _ = tx.send(res);
        }) {
            let _ = tx_err.send(Err(format!("无法启动后台 PNG 导出线程：{err}")));
        }
    }

    pub fn poll_png_export(&mut self, ctx: &egui::Context) -> Option<Result<(PathBuf, u32), String>> {
        let rx = self.png_export.as_ref()?;
        match rx.try_recv() {
            Ok(res) => {
                self.png_export = None;
                ctx.request_repaint();
                Some(res)
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(50));
                None
            }
            Err(TryRecvError::Disconnected) => {
                self.png_export = None;
                ctx.request_repaint();
                Some(Err("后台 PNG 导出线程异常中止".into()))
            }
        }
    }

    /// The old workbook is still installed. F9 uses the same receiver without
    /// an open label, and Loaded clears the label before background recalculation.
    pub(crate) fn awaiting_open_workbook(&self) -> bool {
        self.open_rx.is_some() && self.open_label.is_some()
    }

    pub fn poll_base_hash(&mut self, wb: &Workbook, wb_base_hash: &mut String) -> Option<String> {
        // The hash and Loaded travel on separate channels. Until Loaded installs
        // the new workbook, even a matching path may belong to a previous open.
        if self.awaiting_open_workbook() {
            return None;
        }
        let rx = self.base_hash_rx.as_ref()?;
        match rx.try_recv() {
            Ok((path, hash)) => {
                self.base_hash_rx = None;
                if !wb.dirty
                    && wb.path.as_deref() == Some(path.as_path())
                    && !hash.is_empty()
                    && wb_base_hash.is_empty()
                    && wb
                        .try_shared_disk_digest_for_current_path()
                        .is_none_or(|d| hex::encode(d).eq_ignore_ascii_case(&hash))
                {
                    *wb_base_hash = hash.clone();
                    return Some(hash);
                }
                None
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.base_hash_rx = None;
                None
            }
        }
    }

    /// Cached check for `sheetcore::xlsx::can_save_document_to(wb, wb.path)` so per-frame
    /// UI loops (`autosave_due`, close dialog) never repeat `canonicalize()` syscalls or
    /// `lossy_features()` scans on `.xlsb` / `.et` / `.ett` / `.ods` workbooks.
    pub(crate) fn can_save_original(&mut self, wb: &Workbook) -> bool {
        let Some(path) = wb.path.as_deref() else {
            self.autosave_can_save_cache = None;
            return false;
        };
        if sheetcore::xlsx::can_save_to(path) {
            return true;
        }
        let office_enabled = sheetcore::office_compat::enabled();
        let has_office_source = wb.office_source.is_some();
        let has_biff8_source = wb.biff8_source.is_some();
        let has_xlsb_source = wb.xlsb_source.is_some();
        let has_signature_source = wb.document_signature_source.is_some();
        if let Some(cached) = self.autosave_can_save_cache.as_ref()
            && cached.path.as_path() == path
            && cached.load_incomplete == wb.load_incomplete
            && cached.has_office_source == has_office_source
            && cached.has_biff8_source == has_biff8_source
            && cached.has_xlsb_source == has_xlsb_source
            && cached.has_signature_source == has_signature_source
            && cached.office_enabled == office_enabled
        {
            return cached.can_save;
        }
        let can_save = sheetcore::xlsx::can_save_document_to(wb, path);
        self.autosave_can_save_cache = Some(AutosaveCanSaveCache {
            path: path.to_path_buf(),
            load_incomplete: wb.load_incomplete,
            has_office_source,
            has_biff8_source,
            has_xlsb_source,
            has_signature_source,
            office_enabled,
            can_save,
        });
        can_save
    }

    const LARGE_AUTOSAVE_CELLS: usize = 50_000;

    const LARGE_IDLE_MS: u64 = 1_500;

    fn office_autosave(wb: &Workbook) -> bool {
        is_office_backed_save(wb) || wb.biff8_source.is_some() || wb.xlsb_source.is_some()
    }

    pub(crate) fn large_for_autosave(wb: &Workbook) -> bool {
        let mut cells = 0;
        wb.sheets.iter().any(|sheet| {
            cells += sheet.len();
            cells > Self::LARGE_AUTOSAVE_CELLS
        })
    }

    pub(crate) fn workbook_has_calc_work(wb: &Workbook) -> bool {
        wb.sheets.iter().any(|s| {
            s.has_formulas()
                || !s.spill_shapes.is_empty()
                || !s.spilled.is_empty()
                || !s.arrays.is_empty()
        })
    }

    /// Adaptive quiet debounce for large (`> 50k` cells) OOXML workbooks:
    /// - Single isolated local edit keeps `LARGE_IDLE_MS` (1.5s) for snappy persistence;
    /// - Multi-edit bursts, recent consecutive autosaves, active multi-user shared sessions, or
    ///   multi-tab large-workbook queue pressure scale the quiet window up smoothly (capped at
    ///   `<= 10s` and `<= max_ms`) so intermittent edits coalesce instead of thrashing every 1.5s
    ///   while post-editing drain remains prompt.
    fn adaptive_large_quiet_ms(
        &self,
        total_cells: usize,
        shared_active_peers: Option<&dyn Fn() -> bool>,
        dirty_large_tabs: usize,
        now: Instant,
    ) -> u64 {
        let last_ms = self.last_save_ms.unwrap_or(0);
        let max_ms = last_ms.saturating_mul(8).clamp(5_000, 60_000);
        let recent_window_ms = max_ms.clamp(10_000, 30_000);
        let recent_autosave = self.last_autosave_completed_at.is_some_and(|t| {
            now.saturating_duration_since(t) < Duration::from_millis(recent_window_ms)
        });
        let edit_burst = self.autosave_wave_edits >= 2 || recent_autosave;

        let mut quiet = Self::LARGE_IDLE_MS;
        if edit_burst {
            let size_floor = if total_cells >= 200_000 { 4_000 } else { 3_000 };
            quiet = quiet.max(last_ms.saturating_mul(2).clamp(size_floor, 8_000));
        }
        let shared_quiet = last_ms.saturating_mul(2).clamp(4_000, 8_000);
        if quiet < shared_quiet && shared_active_peers.is_some_and(|has_peers| has_peers()) {
            quiet = shared_quiet;
        }
        if dirty_large_tabs >= 2 {
            let extra = ((dirty_large_tabs - 1).min(4) as u64).saturating_mul(1_000);
            quiet = quiet.saturating_add(extra).min(10_000);
        }
        quiet.min(max_ms)
    }

    /// Compute `(quiet_ms, max_ms)` autosave debounce/cap windows for `wb`.
    #[cfg(test)]
    pub(crate) fn autosave_windows(&self, wb: &Workbook) -> (u64, u64) {
        let total_cells: usize = wb.sheets.iter().map(|s| s.len()).sum();
        let office_backed = Self::office_autosave(wb);
        let legacy_binary = wb.path.as_deref().is_some_and(is_legacy_binary_path);
        self.autosave_windows_for_size(total_cells, office_backed, legacy_binary)
    }

    fn autosave_windows_for_size(
        &self,
        total_cells: usize,
        office_backed: bool,
        legacy_binary: bool,
    ) -> (u64, u64) {
        let last_ms = self.last_save_ms.unwrap_or(0);
        if office_backed {
            // Office COM roundtrips and binary in-place patches spawn external processes
            // or rewrite/hash full containers; avoid interrupting active typing every 400ms-5s
            // while keeping idle saves prompt (<=5s initial idle so existing tests and UX stay
            // snappy; local AutoRecover protects in-flight edits asynchronously as fast .xlsx).
            if self.last_save_ms.is_some() {
                let quiet = last_ms.saturating_mul(6).clamp(5_000, 30_000);
                let max = last_ms.saturating_mul(12).clamp(30_000, 60_000);
                (quiet, max)
            } else {
                (5_000, 30_000)
            }
        } else if legacy_binary {
            // Native .xls rewrites the whole BIFF8 workbook + CFB container on every save
            // (unlike .xlsx delta-zip patching). Back off smoothly during continuous edits.
            if total_cells > Self::LARGE_AUTOSAVE_CELLS {
                let quiet = last_ms.saturating_mul(8).clamp(10_000, 60_000);
                (quiet, quiet.max(30_000))
            } else if last_ms > 250 {
                let quiet = last_ms.saturating_mul(6).clamp(5_000, 30_000);
                let max = last_ms.saturating_mul(12).clamp(15_000, 60_000);
                (quiet, max)
            } else if total_cells > 10_000 {
                (3_000, 15_000)
            } else {
                (1_500, 10_000)
            }
        } else if total_cells > Self::LARGE_AUTOSAVE_CELLS {
            let backoff_ms = last_ms.saturating_mul(8).clamp(5_000, 60_000);
            // A slow save limits the frequency of writes during continuous edits.
            // Once edits stop, waiting another 8x the old latency buys no coalescing.
            (Self::LARGE_IDLE_MS, backoff_ms)
        } else if last_ms > 250 {
            // A slow first write (for example, audit initialization) should not
            // leave subsequent edits to a small workbook unsaved for a minute.
            (5_000, 5_000)
        } else {
            (400, 2_000)
        }
    }

    /// Save a quiet edit promptly, or snapshot an ongoing stream of committed edits.
    pub fn autosave_due(&mut self, wb: &Workbook, ctx: Option<&egui::Context>) -> bool {
        self.autosave_due_while_editing(wb, ctx, false, None)
    }

    /// Diagnostic-aware `autosave_due` for seamless BIFF8 `.xls` and test coverage.
    #[cfg(test)]
    pub(crate) fn autosave_due_with_diag(
        &mut self,
        wb: &Workbook,
        load_diag: Option<&sheetcore::xlsx::LoadDiag>,
        ctx: Option<&egui::Context>,
    ) -> bool {
        self.autosave_due_for_doc(wb, load_diag, None, ctx, false, None, false)
    }

    /// Editing-aware autosave scheduler: defers background `wb.clone()` + ZIP save while
    /// the user is actively typing or editing a cell (bounded by a 30s safety ceiling so
    /// continuous typing cannot starve durability), while explicit Ctrl+S always runs immediately.
    pub fn autosave_due_while_editing(
        &mut self,
        wb: &Workbook,
        ctx: Option<&egui::Context>,
        is_editing: bool,
        last_typing_input: Option<Instant>,
    ) -> bool {
        self.autosave_due_while_editing_and_recalc(wb, ctx, is_editing, last_typing_input, false)
    }

    /// Editing- and recalc-aware autosave scheduler: also defers quiet autosaves briefly while a
    /// background recalculation is already in flight (bounded by a 10s ceiling, never delaying
    /// explicit Ctrl+S) so autosave does not duplicate or starve an almost-finished recalculation.
    pub(crate) fn autosave_due_while_editing_and_recalc(
        &mut self,
        wb: &Workbook,
        ctx: Option<&egui::Context>,
        is_editing: bool,
        last_typing_input: Option<Instant>,
        bg_recalc_active: bool,
    ) -> bool {
        self.autosave_due_for_doc(
            wb,
            None,
            None,
            ctx,
            is_editing,
            last_typing_input,
            bg_recalc_active,
        )
    }

    /// Full document-aware autosave scheduler supporting seamless BIFF8 `.xls` workbooks
    /// (`is_biff8_seamless_open`) and deterministic format-ceiling retry pausing.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn autosave_due_for_doc(
        &mut self,
        wb: &Workbook,
        load_diag: Option<&sheetcore::xlsx::LoadDiag>,
        doc_gen: Option<u64>,
        ctx: Option<&egui::Context>,
        is_editing: bool,
        last_typing_input: Option<Instant>,
        bg_recalc_active: bool,
    ) -> bool {
        self.autosave_due_for_doc_with_ctx(
            wb,
            load_diag,
            doc_gen,
            ctx,
            AutosaveContext {
                shared_active_peers: None,
                dirty_large_tabs: 1,
                is_editing,
                last_typing_input,
                bg_recalc_active,
            },
        )
    }

    /// Context-aware autosave scheduler supporting adaptive large/shared quiet windows,
    /// multi-tab queue pressure, and bounded background-recalc grace windows.
    pub(crate) fn autosave_due_for_doc_with_ctx(
        &mut self,
        wb: &Workbook,
        load_diag: Option<&sheetcore::xlsx::LoadDiag>,
        doc_gen: Option<u64>,
        ctx: Option<&egui::Context>,
        sched: AutosaveContext<'_>,
    ) -> bool {
        // A second Ctrl+S while the first save is running must reach the same
        // source/diagnostic checks as an immediate manual save of a binary edit.
        let queued_binary_save =
            self.manual_save_queued && (wb.xlsb_source.is_some() || wb.biff8_source.is_some());
        let seamless_biff8 =
            load_diag.is_some_and(|d| crate::doc_io::open::is_biff8_seamless_open(wb, d));
        if !wb.dirty
            || wb.document_signature_source.is_some()
            || wb.file_sharing.as_ref().is_some_and(|f| f.requires_password())
            || (wb.load_incomplete && !queued_binary_save && !seamless_biff8)
            || !self.can_save_original(wb)
        {
            self.autosave_dirty_since = None;
            self.autosave_observed_edit = None;
            self.autosave_wave_edits = 0;
            return false;
        }
        if !self.manual_save_queued {
            if self.foreign_host_autosave_paused_for(wb.path.as_ref()) {
                return false;
            }
            if self.autosave_paused_for_foreign_host.is_some() {
                self.autosave_paused_for_foreign_host = None;
            }
        }
        if !self.manual_save_queued
            && let Some(pause) = self.autosave_paused_for_format.as_ref()
        {
            let still_same_state = wb.path.as_deref() == Some(pause.target.as_path())
                && pause.last_edit == self.last_edit
                && pause.doc_gen == doc_gen
                && pause.biff8_source == wb.biff8_source;
            if still_same_state {
                return false;
            }
            self.autosave_paused_for_format = None;
        }
        let now = Instant::now();
        let first = *self.autosave_dirty_since.get_or_insert(now);
        if let Some(edit_ts) = self.last_edit {
            match self.autosave_observed_edit {
                None => {
                    self.autosave_observed_edit = Some(edit_ts);
                    self.autosave_wave_edits = 1;
                }
                Some(prev) if edit_ts > prev => {
                    self.autosave_observed_edit = Some(edit_ts);
                    self.autosave_wave_edits = self.autosave_wave_edits.saturating_add(1);
                }
                Some(_) => {}
            }
        }
        if self.saving.is_some() || self.open_rx.is_some() || self.busy {
            return false;
        }
        if self.manual_save_queued {
            return true;
        }
        let total_cells = wb.sheets.iter().map(|s| s.len()).sum::<usize>();
        let office_backed = Self::office_autosave(wb);
        let legacy_binary = wb.path.as_deref().is_some_and(is_legacy_binary_path);
        let large_ooxml = total_cells > Self::LARGE_AUTOSAVE_CELLS && !legacy_binary && !office_backed;
        let (base_quiet_ms, max_ms) =
            self.autosave_windows_for_size(total_cells, office_backed, legacy_binary);
        let quiet_ms = if large_ooxml {
            self.adaptive_large_quiet_ms(
                total_cells,
                sched.shared_active_peers,
                sched.dirty_large_tabs,
                now,
            )
        } else {
            base_quiet_ms
        };
        // Only defer when a real typing/IME burst (`last_typing_input`) is active; an idle
        // uncommitted editor with no recent keystrokes still follows the normal autosave window
        // so previously committed edits (and parked tabs) are saved on schedule.
        const TYPING_QUIET_MS: u64 = 1_500;
        const EDITING_TYPING_QUIET_MS: u64 = 2_000;
        const TYPING_MAX_DEFER_MS: u64 = 30_000;
        const BG_RECALC_DEFER_MAX_MS: u64 = 10_000;
        let typing_window_ms = if sched.is_editing {
            EDITING_TYPING_QUIET_MS
        } else {
            TYPING_QUIET_MS
        };
        let typing_recent = sched.last_typing_input.is_some_and(|t| {
            now.saturating_duration_since(t) < Duration::from_millis(typing_window_ms)
        });
        let quiet_base = if typing_recent {
            match (self.last_edit, sched.last_typing_input) {
                (Some(a), Some(b)) => a.max(b),
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => first,
            }
        } else {
            self.last_edit.unwrap_or(first)
        };
        let eff_quiet_ms = if typing_recent {
            quiet_ms.max(typing_window_ms)
        } else {
            quiet_ms
        };
        let eff_max_ms = if typing_recent {
            max_ms.max(TYPING_MAX_DEFER_MS)
        } else {
            max_ms
        };
        let quiet = quiet_base + Duration::from_millis(eff_quiet_ms);
        let mut due = quiet.min(first + Duration::from_millis(eff_max_ms));
        if let Some(retry) = self.autosave_retry_at {
            due = due.max(retry);
        }
        if sched.bg_recalc_active {
            let persistence_cap =
                first + Duration::from_millis(eff_max_ms.max(BG_RECALC_DEFER_MAX_MS));
            let mut recalc_cap = persistence_cap;
            if large_ooxml {
                let would_duplicate_calc = !wb.calc_manual
                    && (self.has_pending_calculation(false)
                        || (wb.precision_as_displayed && wb.needs_full_calc_on_load()))
                    && Self::workbook_has_calc_work(wb);
                let grace_ms = if would_duplicate_calc {
                    // Give an in-flight background calculation on a large formula workbook a
                    // bounded grace window tied to `max_ms` before launching a duplicate save
                    // calculation, while `persistence_cap` preserves the M10 durability bound.
                    (eff_max_ms / 2).clamp(4_000, BG_RECALC_DEFER_MAX_MS)
                } else {
                    500
                };
                recalc_cap = recalc_cap.min(quiet + Duration::from_millis(grace_ms));
            }
            if now < recalc_cap {
                if let Some(ctx) = ctx {
                    let wait = recalc_cap
                        .duration_since(now)
                        .min(Duration::from_millis(120));
                    ctx.request_repaint_after(wait);
                }
                return false;
            }
        }
        if due <= now {
            return true;
        }
        if let Some(ctx) = ctx {
            ctx.request_repaint_after(due.duration_since(now));
        }
        false
    }

    /// 无损回收已清空但仍保留大容量槽位的瞬态缓冲，供停放或长会话释放冗余内存。
    pub(crate) fn compact_transient_buffers(&mut self) {
        if self.save_tracked_revs.is_empty() && self.save_tracked_revs.capacity() > 64 {
            self.save_tracked_revs.shrink_to_fit();
        }
        if self.save_concurrent_edits.is_empty() && self.save_concurrent_edits.capacity() > 64 {
            self.save_concurrent_edits.shrink_to_fit();
        }
    }

    pub fn recalc_pending(&self) -> bool {
        self.has_pending_calculation(false)
    }

    pub(crate) fn has_io(&self) -> bool {
        self.saving.is_some() || self.open_rx.is_some() || self.csv_export.is_some()
    }

    /// A copy export owns a snapshot and will never adopt its path, cells or disk base.
    /// A shared-original receipt may still arrive and must be consumed exactly once.
    pub(crate) fn adopting_save_in_flight(&self) -> bool {
        self.saving.is_some() && !self.exporting_copy
    }

    pub(crate) fn has_pending_calculation(&self, deps_pending: bool) -> bool {
        deps_pending || self.checking_open_formulas || self.needs_full || !self.dirty_recalc_seeds.is_empty()
    }

    pub(crate) fn take_last_save_was_autosave(&mut self) -> bool {
        std::mem::take(&mut self.last_save_was_autosave)
    }

    /// True only while the active save worker is still executing in-save formula calculation
    /// (cleared immediately before audit hashing, PreSave backup, ZIP compression, and disk I/O).
    #[inline]
    pub(crate) fn save_recalc_in_progress(&self) -> bool {
        self.saving.is_some()
            && self.save_recalculating
            && self
                .save_recalc_active
                .as_ref()
                .is_none_or(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
    }
}

/// Process-wide serialization gate for heavy autosave compute phases (in-save formula
/// calculation and full-workbook audit hashing/diffing) so concurrent multi-tab autosaves
/// never stampede CPU cores against live interactive UI recalculation. Manual saves bypass it.
fn autosave_compute_gate() -> &'static std::sync::Mutex<()> {
    static GATE: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    GATE.get_or_init(|| std::sync::Mutex::new(()))
}

struct ClearAtomicFlagOnDrop(Option<std::sync::Arc<std::sync::atomic::AtomicBool>>);

impl Drop for ClearAtomicFlagOnDrop {
    fn drop(&mut self) {
        if let Some(flag) = self.0.take() {
            flag.store(false, std::sync::atomic::Ordering::Release);
        }
    }
}

// Count actual dispatches on the calling UI thread, including a same-frame successor
// and a document that has already closed when the frame returns.
#[cfg(test)]
thread_local! {
    static SAVE_DISPATCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn save_dispatches_for_test() -> usize {
    SAVE_DISPATCHES.get()
}

#[cfg(test)]
pub(crate) static DISPOSED_SAVE_RECEIPTS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SavePhaseHookPoint {
    BeforeInSaveRecalc,
    AfterInSaveRecalc,
    BeforeAuditStateHash,
}

#[cfg(test)]
static SAVE_PHASE_HOOK: std::sync::Mutex<
    Option<std::sync::Arc<dyn Fn(SavePhaseHookPoint, bool) + Send + Sync>>,
> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn lock_save_phase_hook_for_test() -> std::sync::MutexGuard<'static, ()> {
    static TEST_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    TEST_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
pub(crate) fn set_save_phase_hook(
    hook: Option<std::sync::Arc<dyn Fn(SavePhaseHookPoint, bool) + Send + Sync>>,
) {
    *SAVE_PHASE_HOOK.lock().unwrap_or_else(|e| e.into_inner()) = hook;
}

#[cfg(test)]
fn invoke_save_phase_hook(point: SavePhaseHookPoint, is_autosave: bool) {
    let hook = SAVE_PHASE_HOOK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(cb) = hook {
        cb(point, is_autosave);
    }
}

/// Reuse the opened `Vault` across background `PreSave` calls while verifying `vault.key`
/// metadata so key changes/deletions or `TestEnv` root switches re-open cleanly without
/// repeating `SetFileSecurityW` / `key.lock` / DPAPI decrypt on every autosave.
fn open_presave_vault_cached(
    vault_root: &Path,
) -> Result<sheetcore::backup::vault::Vault, sheetcore::backup::vault::VaultError> {
    use std::sync::{Mutex, OnceLock};
    use std::time::UNIX_EPOCH;
    type VaultCacheEntry = (PathBuf, u64, u128, sheetcore::backup::vault::Vault);
    static CACHE: OnceLock<Mutex<Option<VaultCacheEntry>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let key_stamp = std::fs::metadata(vault_root.join("vault.key"))
        .ok()
        .and_then(|m| {
            let mtime = m
                .modified()
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_nanos();
            (mtime != 0).then_some((m.len(), mtime))
        });
    if let Some((len, mtime)) = key_stamp
        && let Ok(guard) = cache.lock()
        && let Some((cached_root, cached_len, cached_mtime, cached_vault)) = guard.as_ref()
        && cached_root == vault_root
        && *cached_len == len
        && *cached_mtime == mtime
    {
        return Ok(cached_vault.clone());
    }
    let vault = sheetcore::backup::vault::Vault::open(vault_root.to_path_buf())?;
    if let Ok(m) = std::fs::metadata(vault_root.join("vault.key"))
        && let Ok(t) = m.modified()
        && let Ok(d) = t.duration_since(UNIX_EPOCH)
    {
        let mtime = d.as_nanos();
        if mtime != 0
            && let Ok(mut guard) = cache.lock()
        {
            *guard = Some((vault_root.to_path_buf(), m.len(), mtime, vault.clone()));
        }
    }
    Ok(vault)
}

/// Legacy `versions/*.clv` stores full un-deduplicated workbook copies inside a 512 MiB
/// machine-wide quota. When BackupCenter (`backup_enabled && backup_on_save`) is active,
/// skip redundant legacy timeline writes for workbooks above 32 MiB so large media-heavy
/// workbooks never stall Ctrl+S or evict every other workbook's legacy history.
const LEGACY_TIMELINE_WITH_VAULT_MAX_BYTES: u64 = 32 * 1024 * 1024;
/// How long process exit waits for post-save history copies still queued on `cellan-history`.
pub(crate) const LEGACY_TIMELINE_EXIT_DRAIN: Duration = Duration::from_secs(30);

struct QueuedHistory {
    root: PathBuf,
    target: PathBuf,
    local_source: Option<sheetcore::backup::vault::LocalPackageSource>,
    digest: Option<[u8; 32]>,
    order: sheetcore::backup::timeline::PostSaveOrder,
}

impl QueuedHistory {
    fn new(root: PathBuf, target: PathBuf, receipt: &sheetcore::xlsx::SaveReceipt) -> Self {
        let mut probe = Workbook::new_blank();
        probe.sheets.clear();
        probe.path = Some(target.clone());
        receipt.apply_to(&mut probe);
        let local_source = sheetcore::backup::vault::local_package_source_for_path(&probe, &target);
        Self {
            root,
            target,
            local_source,
            // The retained copy may still be in flight. Resolve it on
            // cellan-history, never before acknowledging Ctrl+S.
            digest: probe.try_shared_disk_digest_for_current_path(),
            order: sheetcore::backup::timeline::PostSaveOrder::reserve(),
        }
    }

    fn publish(self, history_tx: mpsc::Sender<String>) {
        let ready = self.local_source.as_ref().and_then(|s| s.ready_digest());
        let known = self.digest.or(ready);
        let local = self.local_source.as_ref()
            .filter(|_| known.is_some() && known == ready)
            .and_then(|s| s.ready_path());
        if let Err(error) = self.order.capture(&self.root, &self.target, local.as_deref().zip(known), known) {
            let _ = history_tx.send(format!("工作簿已保存，本地版本历史提示：{error:#}"));
        }
    }
}

enum AsyncTimelineMsg {
    Capture(QueuedHistory, mpsc::Sender<String>),
    Barrier(mpsc::Sender<()>),
    #[cfg(test)]
    Hold(mpsc::Receiver<()>),
}

fn async_timeline_worker() -> Option<&'static std::sync::Mutex<mpsc::Sender<AsyncTimelineMsg>>> {
    use std::sync::{Mutex, OnceLock};
    static WORKER: OnceLock<Option<Mutex<mpsc::Sender<AsyncTimelineMsg>>>> = OnceLock::new();
    WORKER
        .get_or_init(|| {
            let (tx, rx) = mpsc::channel::<AsyncTimelineMsg>();
            std::thread::Builder::new()
                .name("cellan-history".into())
                .spawn(move || {
                    for msg in rx {
                        match msg {
                            AsyncTimelineMsg::Capture(job, history_tx) => {
                                let _prio =
                                    crate::recalc_sched::ThreadPriorityGuard::automatic_backup();
                                job.publish(history_tx);
                                crate::recalc_sched::collect_current_thread_heap_light();
                            }
                            AsyncTimelineMsg::Barrier(ack) => {
                                let _ = ack.send(());
                            }
                            #[cfg(test)]
                            AsyncTimelineMsg::Hold(release) => {
                                let _ = release.recv_timeout(Duration::from_secs(30));
                            }
                        }
                    }
                })
                .ok()
                .map(|_| Mutex::new(tx))
        })
        .as_ref()
}

fn submit_async_legacy_timeline_capture(job: QueuedHistory, history_tx: mpsc::Sender<String>) {
    let mut msg = AsyncTimelineMsg::Capture(job, history_tx);
    if let Some(worker) = async_timeline_worker()
        && let Ok(tx) = worker.lock()
    {
        match tx.send(msg) {
            Ok(()) => return,
            Err(err) => msg = err.0,
        }
    }
    if let AsyncTimelineMsg::Capture(job, history_tx) = msg {
        job.publish(history_tx);
    }
}

/// Wait until every history copy queued before this call has finished. Returns `false` when
/// `limit` elapsed first.
pub(crate) fn drain_async_legacy_timeline(limit: Duration) -> bool {
    let (ack_tx, ack_rx) = mpsc::channel();
    let queued = async_timeline_worker()
        .and_then(|worker| worker.lock().ok())
        .is_some_and(|tx| tx.send(AsyncTimelineMsg::Barrier(ack_tx)).is_ok());
    !queued || ack_rx.recv_timeout(limit).is_ok()
}

#[cfg(test)]
pub(crate) fn flush_async_legacy_timeline_for_test() {
    assert!(drain_async_legacy_timeline(Duration::from_secs(30)), "history worker stalled");
}

/// Park the history worker until the returned sender is dropped.
#[cfg(test)]
pub(crate) fn hold_async_legacy_timeline_for_test() -> mpsc::Sender<()> {
    let (release_tx, release_rx) = mpsc::channel();
    let tx = async_timeline_worker().expect("history worker").lock().unwrap();
    tx.send(AsyncTimelineMsg::Hold(release_rx)).unwrap();
    release_tx
}

#[inline]
pub(crate) fn formula_mentions_env(f: &str) -> bool {
    let bytes = f.as_bytes();
    if bytes.len() < 5 {
        return false;
    }
    let mut i = 4usize;
    while let Some(rel) = bytes[i..].iter().position(|&b| b == b'(') {
        let open = i + rel;
        // Keep the conservative substring prefilter (including shared
        // literals), but apply the lexer's whitespace rule before '('.
        let head = f[..open].trim_end().as_bytes();
        let prefix = &head[head.len().saturating_sub(4)..];
        if prefix.eq_ignore_ascii_case(b"cell") || prefix.eq_ignore_ascii_case(b"info") {
            return true;
        }
        i = open + 1;
    }
    false
}

/// Used only with different style revisions or without a trusted index.
/// A positive answer forbids adopting the previous cache. Avoid a synchronous
/// full formula scan while an older worker or its dependency index is pending.
pub(crate) fn style_may_change_cached_results(wb: &Workbook) -> bool {
    if wb.precision_as_displayed {
        return true;
    }
    let mut budget = 1024usize;
    for s in &wb.sheets {
        let Some(left) = budget.checked_sub(s.formula_count()) else {
            return true;
        };
        budget = left;
    }
    if budget == 1024 {
        return false;
    }
    wb.names.len() > budget || workbook_has_env_formula(wb)
}

pub(crate) fn workbook_has_env_formula(wb: &Workbook) -> bool {
    if wb.names.iter().any(|(_, _, f)| formula_mentions_env(f)) {
        return true;
    }
    for sh in &wb.sheets {
        let mut last_ptr: Option<(*const u8, usize)> = None;
        let mut last_tpl: Option<*const sheetcore::refs::SharedFormulaTemplate> = None;
        for (_, view) in sh.formula_cells() {
            let Some(fref) = view.formula_ref() else {
                continue;
            };
            match fref {
                sheetcore::store::FormulaRef::Arc(f_arc) => {
                    let key = (f_arc.as_ptr(), f_arc.len());
                    if last_ptr == Some(key) {
                        continue;
                    }
                    last_ptr = Some(key);
                    if formula_mentions_env(f_arc.as_ref()) {
                        return true;
                    }
                }
                sheetcore::store::FormulaRef::Shared { template, .. } => {
                    let key = template as *const sheetcore::refs::SharedFormulaTemplate;
                    if last_tpl == Some(key) {
                        continue;
                    }
                    last_tpl = Some(key);
                    if formula_mentions_env(template.literals()) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

impl DocumentTasks {

    pub fn start_save(&mut self, wb: &mut Workbook, target: PathBuf) {
        self.start_save_checked(wb, target, None, None, None, |_| None);
    }

    pub fn start_save_checked(
        &mut self,
        wb: &mut Workbook,
        target: PathBuf,
        deps: Option<std::sync::Arc<sheetcore::formula::deps::Deps>>,
        generation: Option<u64>,
        signing_certificate: Option<crate::document_sign_ui::SignatureChoice>,
        check_target: impl FnOnce(&Path) -> Option<String> + Send + 'static,
    ) {
        let approved = sheetcore::xlsx::SaveTarget::prepare_deferred(wb, &target);
        self.start_save_bound(wb, target, approved, deps, generation, signing_certificate, check_target);
    }

    pub fn start_save_bound(
        &mut self,
        wb: &mut Workbook,
        target: PathBuf,
        approved: anyhow::Result<sheetcore::xlsx::SaveTarget>,
        deps: Option<std::sync::Arc<sheetcore::formula::deps::Deps>>,
        generation: Option<u64>,
        signing_certificate: Option<crate::document_sign_ui::SignatureChoice>,
        check_target: impl FnOnce(&Path) -> Option<String> + Send + 'static,
    ) {
        debug_assert!(self.saving.is_none());
        let large_auto = self.automatic_history_save && Self::large_for_autosave(wb);
        self.large_autosave_running = large_auto;
        let encryption_override = self.next_save_encryption_override.take();
        let omitted = self.picture_copy.as_ref().map(|copy| copy.omitted.clone());
        let mut snapshot = if self.exporting_copy { wb.clone() } else { wb.begin_save_snapshot() };
        if let Some(ref enc) = encryption_override {
            snapshot.encryption = Some(enc.clone());
        }
        let (tx, rx) = mpsc::channel();
        let path_changed_with_env =
            wb.path.as_deref() != Some(target.as_path()) && workbook_has_env_formula(wb);
        let use_graph = !self.checking_open_formulas
            && !self.needs_full
            && !snapshot.calc_iterate
            && !path_changed_with_env;
        let used_dirty_graph = deps.is_some() && use_graph;
        self.pending_save_requesters.clear();
        let same_path = wb
            .path
            .as_deref()
            .is_some_and(|p| crate::single_instance::same_save_spelling(p, &target));
        self.save_clean_copy = !snapshot.dirty
            && (self.picture_copy.is_some() || (!same_path && (wb.path.is_some() || self.save_in_room)));
        if same_path {
            for site in self.queued_save_requesters.drain(..) {
                if !self.pending_save_requesters.contains(&site) {
                    self.pending_save_requesters.push(site);
                }
            }
        }
        #[cfg(test)]
        SAVE_DISPATCHES.set(SAVE_DISPATCHES.get() + 1);
        self.saving = Some(PendingSave {
            target: target.clone(),
            rx,
            quiet: false,
            used_dirty_graph,
            host: None,
            original: None,
            adopted_encryption: encryption_override,
        });
        self.save_start_generation = generation;
        self.autosave_paused_for_format = None;
        self.last_biff8_save_receipt = None;
        self.last_ooxml_chart_save_receipt = None;
        self.last_save_pivots_rebase = None;
        // A copy does not consume the original's pending edits or timer.
        if !self.exporting_copy {
            self.autosave_dirty_since = None;
            self.autosave_observed_edit = None;
            self.autosave_wave_edits = 0;
        }
        let has_calc_work = Self::workbook_has_calc_work(&snapshot);
        let pending_recalc = self.recalc_pending() || (snapshot.precision_as_displayed && snapshot.needs_full_calc_on_load());
        let pending_recalc = pending_recalc || path_changed_with_env;
        let recalc = has_calc_work && pending_recalc && !snapshot.calc_manual;
        self.save_recalculating = recalc;
        let save_recalc_flag =
            recalc.then(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)));
        self.save_recalc_active = save_recalc_flag.clone();
        self.save_bg_adopted_revs = None;
        self.save_bg_adopted_gen_bumps = 0;
        self.save_superseded_by_bg_recalc = false;
        self.save_tracked_revs = if recalc {
            snapshot.sheets.iter().map(|sh| sh.cell_revision()).collect()
        } else {
            Vec::new()
        };
        self.save_concurrent_edits.clear();
        self.save_concurrent_edits_overflow = false;
        if pending_recalc && snapshot.calc_manual {
            // 手动计算且存在未重算改动：写出时明确标记 calc_pending，避免 Excel 盲信旧缓存。
            snapshot.calc_pending = true;
        }
        let structure = self.structural_recalc.as_ref()
            .filter(|s| recalc && !self.checking_open_formulas && self.needs_full && !path_changed_with_env && Some(s.generation) == generation).cloned();
        let incremental = deps.filter(|_| recalc && use_graph && !snapshot.precision_as_displayed)
            .map(|graph| (graph, self.dirty_recalc_seeds.iter().copied().collect::<Vec<_>>()));
        let audit_ctx = self.next_audit_ctx.take();
        let audit_my_pubkey: Option<String> = audit_ctx
            .as_ref()
            .map(|c| c.keypair.pubkey_hex.clone());
        let touch_recent_on_save = snapshot.path.as_deref() != Some(target.as_path());
        let history_root = self.history_root.take();
        let revision_barrier = std::mem::take(&mut self.revision_barrier);
        let automatic_history_save = self.automatic_history_save;
        self.save_inflight_is_autosave = automatic_history_save;
        let transient = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.save_transient_error = Some(transient.clone());
        self.last_save_was_autosave = false;
        let save_backup_prefs = self.save_backup_prefs.take();
        let prior_saved_digest = self.last_saved_target_digest.clone();
        let (history_tx, history_rx) = mpsc::channel();
        self.history_warning = Some(history_rx);
        let audit_base_tx = if audit_ctx.is_some() {
            let (atx, arx) = mpsc::channel();
            self.audit_baseline_rx = Some(arx);
            Some(atx)
        } else {
            self.audit_baseline_rx = None;
            None
        };
        let tx_err = tx.clone();
        let pool = if large_auto {
            crate::recalc_sched::large_autosave_pool()
        } else {
            crate::recalc_sched::save_worker_pool()
        };
        if let Err(err) = pool.submit(move || {
            let recalc_active_guard = ClearAtomicFlagOnDrop(save_recalc_flag);
            // 在转换为显示文案前保留本次失败的错误类别，与保存回执一同读取。
            let report_error = |e: &anyhow::Error| {
                if e.chain().any(|cause| cause.is::<sheetcore::xlsx::SaveOccupiedError>()
                    || cause.downcast_ref::<std::io::Error>()
                        .is_some_and(|io| humanize_save_io_error(io).is_some()))
                {
                    transient.store(true, std::sync::atomic::Ordering::Release);
                }
                humanize_save_anyhow(e)
            };
            // Keep all automatic saves (including <=50k heavy-formula/audited workbooks on
            // `save_worker_pool`) at BELOW_NORMAL priority for in-save calculation, audit hashing,
            // PreSave backup, and ZIP compression while manual Ctrl+S saves run full-speed.
            let _autosave_prio = automatic_history_save
                .then(crate::recalc_sched::ThreadPriorityGuard::automatic_backup);
            let approved = match approved {
                Ok(approved) if approved.path() == target => match approved.resolve() {
                    Ok(resolved) => resolved,
                    Err(e) => {
                        let _ = tx.send(Err(report_error(&e)));
                        return;
                    }
                },
                Ok(_) => { let _ = tx.send(Err("保存目标与已确认路径不符".into())); return; }
                Err(e) => { let _ = tx.send(Err(report_error(&e))); return; }
            };
            revision_barrier.wait();
            if let Some(omitted) = omitted {
                let parts = crate::doc_io::save::unhydrated_remote_picture_parts(&snapshot)
                    .into_iter().collect();
                snapshot.strip_unloaded_picture_parts(&parts);
                let _ = omitted.set(parts);
            }
            // A missing original has no package to inherit on Save As.
            let orig_wb_path = snapshot.path.clone();
            let template_path = snapshot.path.take().filter(|p| p.exists());
            snapshot.path = template_path.clone();
            if template_path.is_none()
                && let Some(old_path) = orig_wb_path.as_deref()
                && !snapshot.links.is_empty()
            {
                sheetcore::xlinks::rebase_links_between_paths(&mut snapshot.links, old_path, &target);
            }
            // Saving or closing can beat the editor's debounce. Finish the
            // captured generation before serializing its formula caches.
            let autosave_compute_guard = (automatic_history_save && (recalc || audit_ctx.is_some()))
                .then(|| autosave_compute_gate().lock().unwrap_or_else(|e| e.into_inner()));
            #[cfg(test)]
            if recalc {
                invoke_save_phase_hook(
                    SavePhaseHookPoint::BeforeInSaveRecalc,
                    automatic_history_save,
                );
            }
            if snapshot.calc_manual { sheetcore::formula::normalize_displayed_inputs(&mut snapshot); }
            let mut evaluated_graph = None;
            let revisions = recalc.then(|| {
                let revisions = snapshot.sheets.iter().map(|sh| sh.cell_revision()).collect();
                // Evaluate CELL("filename") / INFO("directory") against the save target path
                // while keeping template_path intact for OOXML package inheritance below.
                snapshot.path = Some(target.clone());
                if let Some((graph, seeds)) = incremental {
                    let graph = if graph.has_dynamic_references() {
                        let private = std::sync::Arc::new(graph.fork_isolated());
                        evaluated_graph = Some(private.clone());
                        private
                    } else {
                        graph
                    };
                    sheetcore::formula::recalc_dirty(&mut snapshot, &graph, &seeds);
                } else if !structure.is_some_and(|s| s.apply(&mut snapshot,&false.into()).is_some()) {
                    sheetcore::formula::recalc_all(&mut snapshot);
                }
                snapshot.path = template_path;
                snapshot.calc_pending = false;
                snapshot.calc_pending_sheets.clear();
                snapshot.mark_recalc_synced();
                revisions
            });
            // In-save formula calculation is complete; unblock UI `bg_recalc_rx` adoption
            // immediately before audit hashing, PreSave backup, ZIP compression, and disk I/O.
            drop(recalc_active_guard);
            #[cfg(test)]
            invoke_save_phase_hook(
                SavePhaseHookPoint::AfterInSaveRecalc,
                automatic_history_save,
            );
            // 若该工作簿已启用防篡改审计且目标为 OOXML（非 .xls），在落盘前于后台线程生成净差并 ECDSA 签名追加提交。
            let is_xls = target
                .extension()
                .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("xls"));
            struct AuditSavePendingMeta {
                committed_step_seq: u64,
                committed_bulk_seq: u64,
                committed_structural_seq: u64,
                committed_merge_seqs: std::collections::HashMap<(u64, (u32, u32, u32, u32)), u64>,
                committed_attest_seqs: std::collections::HashMap<u32, u64>,
                committed_cell_authors_id: u64,
                consumed_external_gap: bool,
                cleared_for_xls: bool,
                committed_rev_len: usize,
                compacted_this_save: bool,
                clean_state_hash: Option<String>,
                path_rebind: crate::audit_store::PathRebind,
            }
            let saved_elsewhere = !automatic_history_save
                && !crate::audit_store::same_document_path(snapshot.path.as_deref(), &target);
            let mut audit_saved_meta: Option<AuditSavePendingMeta> = None;
            if is_xls {
                if let Some(ctx) = audit_ctx {
                    audit_saved_meta = Some(AuditSavePendingMeta {
                        committed_step_seq: 0,
                        committed_bulk_seq: ctx.committed_bulk_seq,
                        committed_structural_seq: ctx.committed_structural_seq,
                        committed_merge_seqs: ctx.committed_merge_seqs,
                        committed_attest_seqs: ctx.committed_attest_seqs,
                        committed_cell_authors_id: ctx.cell_attributions.id(),
                        consumed_external_gap: ctx.had_external_gap,
                        cleared_for_xls: true,
                        committed_rev_len: ctx.committed_rev_len,
                        compacted_this_save: false,
                        clean_state_hash: None,
                        path_rebind: crate::audit_store::PathRebind::Never,
                    });
                }
            } else if let Some(ctx) = audit_ctx
                && !target.extension().is_some_and(|ext|["xlsb","et","ett"].iter().any(|fmt|ext.eq_ignore_ascii_case(fmt))) {
                sheetcore::xlsx::prepare_manual_spills_for_save(&mut snapshot);
                let now_ms = sheetcore::revision::now_ms();
                let mut precomputed_cur_state_hash: Option<String> = None;
                // 显式开启审计：仅当用户在工作簿上主动开启（`ctx.auto_enable`）且无损坏/严格剥离异常时，
                // 先以基线生成创世提交 `#1`，再将本轮净变更追加为 `#2`。
                // 当基线与当前快照独立时并行计算两者的状态根哈希，消除串行双倍整簿 SHA-256。
                let can_init_from_opt_in = snapshot.audit.log.is_none()
                    && ctx.auto_enable
                    && snapshot.audit.parse_error.is_none()
                    && snapshot
                        .audit
                        .stripped_marker
                        .as_deref()
                        .is_none_or(|m| !m.ends_with("|strict"));
                let path_rebind = if saved_elsewhere {
                    crate::audit_store::PathRebind::Confirmed
                } else if can_init_from_opt_in {
                    crate::audit_store::PathRebind::NonStrict
                } else {
                    crate::audit_store::PathRebind::Never
                };
                if can_init_from_opt_in {
                    let strict_mode = ctx.strict_tamper_alert;
                    let enable_res = if let Some(base) = ctx.baseline.as_deref() {
                        if automatic_history_save {
                            // Keep autosave genesis + state hash strictly on this BELOW_NORMAL
                            // thread instead of spawning an extra normal-priority scoped thread.
                            let res = sheetcore::audit::AuditLog::enable_with_policy(
                                base,
                                ctx.committer.clone(),
                                &ctx.keypair,
                                now_ms,
                                strict_mode,
                            );
                            #[cfg(test)]
                            invoke_save_phase_hook(
                                SavePhaseHookPoint::BeforeAuditStateHash,
                                automatic_history_save,
                            );
                            let snap_hash = sheetcore::audit::workbook_state_hash(&snapshot);
                            precomputed_cur_state_hash = Some(snap_hash);
                            res
                        } else {
                            let (res, snap_hash) = std::thread::scope(|s| {
                                let committer = ctx.committer.clone();
                                let keypair = &ctx.keypair;
                                let h_enable = s.spawn(move || {
                                    sheetcore::audit::AuditLog::enable_with_policy(
                                        base,
                                        committer,
                                        keypair,
                                        now_ms,
                                        strict_mode,
                                    )
                                });
                                #[cfg(test)]
                                invoke_save_phase_hook(
                                    SavePhaseHookPoint::BeforeAuditStateHash,
                                    automatic_history_save,
                                );
                                let snap_hash = sheetcore::audit::workbook_state_hash(&snapshot);
                                let res = h_enable
                                    .join()
                                    .unwrap_or_else(|_| Err(anyhow::anyhow!("审计创世签名线程异常退出")));
                                (res, snap_hash)
                            });
                            precomputed_cur_state_hash = Some(snap_hash);
                            res
                        }
                    } else {
                        let res = sheetcore::audit::AuditLog::enable_with_policy(
                            &snapshot,
                            ctx.committer.clone(),
                            &ctx.keypair,
                            now_ms,
                            strict_mode,
                        );
                        if let Ok(ref init_log) = res {
                            precomputed_cur_state_hash =
                                init_log.head_state_hash().map(|s| s.to_string());
                        }
                        res
                    };
                    match enable_res {
                        Ok(init_log) => {
                            init_log.bind_workbook_sheets(&mut snapshot);
                            snapshot.audit.log = Some(init_log.into_shared());
                            snapshot.audit.stripped_marker = None;
                            snapshot.audit.parse_error = None;
                        }
                        Err(e) => {
                            let _ = tx.send(Err(format!("初始化审计记录失败: {e:#}")));
                            return;
                        }
                    }
                }
                if let Some(existing_log) = snapshot.audit.log.as_ref() {
                    let rollups_before = existing_log.rollups.len();
                    let head_seq_before = existing_log.head_seq();
                    let existing_head_hash = existing_log.head_state_hash().map(str::to_string);
                    let existing_is_v1 = existing_head_hash
                        .as_deref()
                        .is_some_and(|h| !sheetcore::audit::is_v2_state_hash(h));
                    let committed_cell_authors_id = ctx.cell_attributions.id();
                    let cur_state_hash = precomputed_cur_state_hash.unwrap_or_else(|| {
                        #[cfg(test)]
                        invoke_save_phase_hook(
                            SavePhaseHookPoint::BeforeAuditStateHash,
                            automatic_history_save,
                        );
                        sheetcore::audit::workbook_state_hash(&snapshot)
                    });
                    let state_changed = if existing_is_v1 {
                        existing_head_hash.as_deref().is_none_or(|exp| {
                            !sheetcore::audit::workbook_state_hash_matches(&snapshot, exp)
                        })
                    } else {
                        existing_head_hash.as_deref() != Some(cur_state_hash.as_str())
                    };
                    let upgrade_strict = ctx.upgrade_to_strict && !existing_log.is_strict_tamper_alert();
                    let mut bulk_ops = ctx.bulk_ops;
                    if upgrade_strict {
                        bulk_ops.push((
                            "(工作簿)".into(),
                            ctx.committer.clone(),
                            "升级严格防篡改".into(),
                            "已升级为严格防篡改模式：外部软件修改或清除审计记录将触发高危红警".into(),
                        ));
                    }
                    let mut effective_gap = ctx.external_gap_hash.clone();
                    let co_signers_empty = ctx.co_signers.is_empty();
                    let had_gap_before = ctx.had_external_gap || effective_gap.is_some();
                    if let Some(base) = ctx.baseline.as_deref() {
                        let mut next_log = (**existing_log).clone();
                        next_log.staged_steps = ctx.steps;
                        if upgrade_strict {
                            next_log.set_strict_tamper_alert();
                        }
                        let commit_ts = now_ms.max(next_log.head().map(|c| c.ts_ms).unwrap_or(0));
                        let cell_attributions = ctx
                            .cell_attributions
                            .materialize_non_committer_map(&ctx.committer);
                        match next_log.append_commit_from_diff_with_state_hash(
                            base,
                            &snapshot,
                            cur_state_hash.clone(),
                            ctx.committer,
                            &ctx.keypair,
                            &ctx.action,
                            &cell_attributions,
                            &ctx.merge_attributions,
                            &bulk_ops,
                            &ctx.structural_ops,
                            &ctx.co_signers,
                            effective_gap.clone(),
                            commit_ts,
                            state_changed || upgrade_strict || ctx.force_steps,
                        ) {
                            Ok(Some(_)) => {
                                next_log.bind_workbook_sheets(&mut snapshot);
                                crate::audit_store::archive_folded(&mut next_log);
                                snapshot.audit.log = Some(next_log.into_shared());
                                snapshot.audit.stripped_marker = None;
                                snapshot.audit.parse_error = None;
                            }
                            Ok(None) => {}
                            Err(e) => {
                                let _ = tx.send(Err(format!("生成审计签名失败: {e:#}")));
                                return;
                            }
                        }
                    } else {
                        // 防御性兜底：若基线意外缺失且正文状态已变更，绝不允许静默签出“0 格修改 / 核验通过”
                        let mut delta = sheetcore::audit::PendingAuditDelta::default();
                        for (sheet_name, author, kind, summary) in &bulk_ops {
                            delta.bulk_ops.push((
                                sheet_name.clone(),
                                author.clone(),
                                kind.clone(),
                                summary.clone(),
                                String::new(),
                            ));
                        }
                        delta.structural_ops.extend(ctx.structural_ops.iter().cloned());
                        for sh in &snapshot.sheets {
                            delta.sheet_bindings.push(sheetcore::audit::SheetAuditBinding {
                                identity: sh.identity,
                                audit_slot_hint: sh.audit_sheet_idx,
                                old_name: sh.audit_sheet_idx.map(|_| sh.name.clone()),
                                new_name: sh.name.clone(),
                            });
                        }
                        if state_changed {
                            if effective_gap.is_none() {
                                effective_gap = Some(cur_state_hash.clone());
                            }
                            delta.bulk_ops.push((
                                "(工作簿)".into(),
                                ctx.committer.clone(),
                                "恢复缺口".into(),
                                "保存前缺少原已签名基线，本次状态变更无法逐格回溯（已记录状态缺口）".into(),
                                String::new(),
                            ));
                        }
                        if !delta.is_empty()
                            || state_changed
                            || effective_gap.is_some()
                            || upgrade_strict
                            || ctx.force_steps
                        {
                            let mut next_log = (**existing_log).clone();
                            next_log.staged_steps = ctx.steps;
                            if upgrade_strict {
                                next_log.set_strict_tamper_alert();
                            }
                            let commit_ts = now_ms.max(next_log.head().map(|c| c.ts_ms).unwrap_or(0));
                            match next_log.append_commit_with_state_hash(
                                &snapshot,
                                cur_state_hash.clone(),
                                ctx.committer,
                                &ctx.keypair,
                                &ctx.action,
                                &delta,
                                &ctx.co_signers,
                                effective_gap.clone(),
                                commit_ts,
                            ) {
                                Ok(_) => {
                                    next_log.bind_workbook_sheets(&mut snapshot);
                                    crate::audit_store::archive_folded(&mut next_log);
                                    snapshot.audit.log = Some(next_log.into_shared());
                                    snapshot.audit.stripped_marker = None;
                                    snapshot.audit.parse_error = None;
                                }
                                Err(e) => {
                                    let _ = tx.send(Err(format!(
                                        "生成编辑审计签名失败：{}",
                                        report_error(&e)
                                    )));
                                    return;
                                }
                            }
                        }
                    }
                    let compacted_this_save = snapshot
                        .audit
                        .log
                        .as_ref()
                        .is_some_and(|l| l.rollups.len() > rollups_before);
                    let final_head_hash = snapshot
                        .audit
                        .log
                        .as_ref()
                        .and_then(|l| l.head_state_hash());
                    let head_matches = final_head_hash == Some(cur_state_hash.as_str())
                        || (existing_is_v1
                            && !state_changed
                            && final_head_hash == existing_head_hash.as_deref());
                    let clean_state_hash = (ctx.prior_clean_verified
                        && co_signers_empty
                        && !had_gap_before
                        && effective_gap.is_none()
                        && head_matches)
                        .then(|| {
                            if final_head_hash == Some(cur_state_hash.as_str()) {
                                cur_state_hash
                            } else {
                                final_head_hash.unwrap_or(cur_state_hash.as_str()).to_string()
                            }
                        });
                    let steps_signed = snapshot
                        .audit
                        .log
                        .as_ref()
                        .is_some_and(|l| l.head_seq() > head_seq_before);
                    audit_saved_meta = Some(AuditSavePendingMeta {
                        committed_step_seq: if steps_signed { ctx.committed_step_seq } else { 0 },
                        committed_bulk_seq: ctx.committed_bulk_seq,
                        committed_structural_seq: ctx.committed_structural_seq,
                        committed_merge_seqs: ctx.committed_merge_seqs,
                        committed_attest_seqs: ctx.committed_attest_seqs,
                        committed_cell_authors_id,
                        consumed_external_gap: ctx.had_external_gap,
                        cleared_for_xls: false,
                        committed_rev_len: ctx.committed_rev_len,
                        compacted_this_save,
                        clean_state_hash,
                        path_rebind,
                    });
                }
            }
            drop(autosave_compute_guard);
            // The core owns the temporary write, history, and atomic replacement.
            if let Some(error) = check_target(&target) {
                let _ = tx.send(Err(error));
                return;
            }
            let backup_root = crate::backup_center::storage_root();
            let backup_prefs = save_backup_prefs.unwrap_or_else(|| {
                let ini_dir = history_root
                    .as_deref()
                    .and_then(Path::parent)
                    .or_else(|| backup_root.as_deref().and_then(Path::parent));
                ini_dir
                    .map(|dir| {
                        SaveBackupPrefs::from_prefs(&crate::ui_prefs::UiPrefs::load_from(
                            &dir.join("ui.ini"),
                        ))
                    })
                    .unwrap_or(SaveBackupPrefs {
                        local_history: true,
                        backup_enabled: true,
                        backup_on_save: true,
                    })
            });
            // Signed writes use a separate replacement path.
            let expected = if signing_certificate.is_none() {
                approved.expected_digest()
            } else {
                None
            };
            let pre_save_local = signing_certificate
                .is_none()
                .then(|| sheetcore::backup::vault::local_package_source_for_path(&snapshot, &target))
                .flatten();
            let target_exists = target.try_exists().unwrap_or(false);
            let pre_save_len = target_exists
                .then(|| std::fs::metadata(&target).ok().map(|m| m.len()))
                .flatten();
            let vault_covers_save = backup_prefs.backup_enabled && backup_prefs.backup_on_save;
            // Skip redundant full-file legacy `timeline` encryption on automatic saves and on
            // large (>32 MiB) workbooks when BackupCenter is already capturing deduplicated
            // incremental snapshots on save (preventing Ctrl+S stalls and 512 MiB quota eviction).
            let skip_legacy_timeline_for_autosave = automatic_history_save && vault_covers_save;
            let skip_legacy_timeline_for_large_vault = vault_covers_save
                && pre_save_len.is_some_and(|len| len > LEGACY_TIMELINE_WITH_VAULT_MAX_BYTES);
            let history_root = history_root.filter(|root| {
                backup_prefs.local_history
                    && !skip_legacy_timeline_for_autosave
                    && (!automatic_history_save
                        || sheetcore::backup::timeline::autosave_due(root, &target).unwrap_or(true))
            });
            if let Some(root) = &history_root
                && !skip_legacy_timeline_for_large_vault
            {
                let initial = (|| -> anyhow::Result<()> {
                    if target.try_exists()? {
                        let verified_local = pre_save_local.as_ref().and_then(|src| {
                            let exp = expected?;
                            (src.ready_digest() == Some(exp))
                                .then(|| src.ready_path().map(|p| (p, exp)))
                                .flatten()
                        });
                        let read_src = verified_local.as_ref().map(|(p, d)| (p.as_path(), *d));
                        sheetcore::backup::timeline::capture_from_verified_source(
                            root, &target, read_src, expected, true,
                        )?;
                    }
                    Ok(())
                })();
                if let Err(error) = initial {
                    let _ = history_tx.send(format!("保存前的本地版本历史提示：{error:#}"));
                }
            }
            let backup_root_for_presave = backup_root.filter(|_| backup_prefs.backup_on_save);
            if let Some(vault_root) = &backup_root_for_presave {
                if target_exists {
                    if let Ok(vault) = open_presave_vault_cached(vault_root) {
                        let norm = sheetcore::backup::vault::saved_doc_path(&target);
                        let title = target
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "工作簿".into());
                        let ext = target
                            .extension()
                            .and_then(|s| s.to_str())
                            .map(|s| s.to_ascii_lowercase());
                        let request = sheetcore::backup::vault::CaptureFileRequest {
                            source_path: target.clone(),
                            doc_key: sheetcore::backup::vault::DocKey::Path(norm),
                            title,
                            original_path: Some(target.clone()),
                            ext,
                            trigger: sheetcore::backup::vault::BackupTrigger::PreSave,
                            note: String::new(),
                            is_unsigned_draft: false,
                            load_incomplete: false,
                            sheet_names: Vec::new(),
                        };
                        let own_prior_save = automatic_history_save
                            && signing_certificate.is_none()
                            && expected.is_some_and(|exp| {
                                prior_saved_digest
                                    .as_ref()
                                    .is_some_and(|(p, d)| p == &target && *d == exp)
                            });
                        let captured = if automatic_history_save && signing_certificate.is_none() {
                            vault.capture_before_autosave_with_source(
                                request,
                                expected,
                                large_auto,
                                own_prior_save,
                                pre_save_local.as_ref(),
                            )
                        } else if signing_certificate.is_none() {
                            vault.capture_before_manual_save(
                                request,
                                expected,
                                pre_save_local.as_ref(),
                            )
                        } else {
                            vault.capture_before_save(request, expected)
                        };
                        if let Err(error) = captured
                            && !matches!(error, sheetcore::backup::vault::VaultError::Busy)
                        {
                            let _ = history_tx.send(format!("保存前的本地备份提示：{error:#}"));
                        }
                    }
                }
            }
            drop(pre_save_local);
            let mut deferred_post_save_timeline = None;
            let write_started = Instant::now();
            let result = match signing_certificate {
                Some(cert) if snapshot.path.as_deref() == Some(target.as_path()) =>
                    sheetcore::document_sign::resign_snapshot_with_wps_mode(
                        snapshot, &cert.thumbprint, cert.use_wps_results,
                    ),
                Some(_) => Err(anyhow::anyhow!("待签署的工作簿路径已变化")),
                None if automatic_history_save => sheetcore::xlsx::save_autosave_snapshot_to_target(&approved, snapshot),
                None => sheetcore::xlsx::save_snapshot_to_target(&approved, snapshot),
            }.map(|(receipt, snapshot)| {
                    // Measure pure save write + atomic replace duration for `last_save_ms`
                    // (excluding pre-save barrier/lock/backup/prep and post-save history/audit).
                    let write_elapsed = write_started.elapsed();
                    if touch_recent_on_save {
                        crate::recent::touch(&target);
                    }
                    if let Some(root) = &history_root {
                        let saved_len = std::fs::metadata(&target).ok().map(|m| m.len());
                        let skip_large_with_vault = vault_covers_save
                            && saved_len
                                .is_some_and(|len| len > LEGACY_TIMELINE_WITH_VAULT_MAX_BYTES);
                        if !skip_large_with_vault {
                            deferred_post_save_timeline = Some(QueuedHistory::new(root.clone(), target.clone(), &receipt));
                        }
                    }
                    if saved_elsewhere
                        && audit_saved_meta.as_ref().is_none_or(|m| m.cleared_for_xls)
                    {
                        // 覆盖后的文件不带审计记录，旧文件在这个路径上的见证随之作废。
                        crate::audit_store::trust_current_file(&target, None);
                    }
                    let mut precomputed_verification = None;
                    if let (Some(_), Some(meta)) = (audit_base_tx.as_ref(), audit_saved_meta.as_ref()) {
                        if !meta.cleared_for_xls && let Some(log) = snapshot.audit.log.as_ref() {
                            let ver = if let Some(clean_hash) = meta.clean_state_hash.as_ref() {
                                Some(crate::audit_store::verify_after_clean_save_with_rebind(
                                    Some(&target),
                                    log,
                                    clean_hash.clone(),
                                    audit_my_pubkey.as_deref(),
                                    meta.path_rebind,
                                ))
                            } else {
                                crate::audit_store::record_rebound_watermark(
                                    Some(&target),
                                    log,
                                    meta.path_rebind,
                                );
                                crate::audit_store::verify_workbook_full(
                                    Some(&target),
                                    &snapshot,
                                    audit_my_pubkey.as_deref(),
                                )
                            };
                            precomputed_verification = Some(ver);
                        }
                    }
                    let (calculated, baseline_for_receipt) = match revisions {
                        Some(revisions) => {
                            let base = audit_saved_meta
                                .as_ref()
                                .map(|m| {
                                    if m.cleared_for_xls {
                                        std::sync::Arc::new(Workbook::new_blank())
                                    } else {
                                        crate::audit_ui::into_audit_baseline_arc(snapshot.clone())
                                    }
                                });
                            (
                                Some(SaveCalculation {
                                    snapshot: CalculatedSnapshot {
                                        revisions,
                                        workbook: Box::new(snapshot),
                                    },
                                    graph: evaluated_graph,
                                }),
                                base,
                            )
                        }
                        None => {
                            let base = audit_saved_meta.as_ref().map(|m| {
                                if m.cleared_for_xls {
                                    std::sync::Arc::new(Workbook::new_blank())
                                } else {
                                    crate::audit_ui::into_audit_baseline_arc(snapshot)
                                }
                            });
                            (None, base)
                        }
                    };
                    if let (Some(atx), Some(meta), Some(baseline)) =
                        (audit_base_tx, audit_saved_meta, baseline_for_receipt)
                    {
                        let _ = atx.send(AuditSaveReceipt {
                            baseline,
                            committed_step_seq: meta.committed_step_seq,
                            committed_bulk_seq: meta.committed_bulk_seq,
                            committed_structural_seq: meta.committed_structural_seq,
                            committed_merge_seqs: meta.committed_merge_seqs,
                            committed_attest_seqs: meta.committed_attest_seqs,
                            committed_cell_authors_id: meta.committed_cell_authors_id,
                            consumed_external_gap: meta.consumed_external_gap,
                            cleared_for_xls: meta.cleared_for_xls,
                            committed_rev_len: meta.committed_rev_len,
                            compacted_this_save: meta.compacted_this_save,
                            precomputed_verification,
                        });
                    }
                    (receipt, calculated, write_elapsed)
                })
                .map_err(|e| report_error(&e));
            // Queue the history copy before publishing the receipt: the UI may close the app as
            // soon as it sees "已保存", and the exit drain only covers jobs already queued.
            if let Some(job) = deferred_post_save_timeline {
                submit_async_legacy_timeline_capture(job, history_tx);
            }
            let _ = tx.send(result);
        }) {
            let _ = tx_err.send(Err(format!("无法启动后台保存线程：{err}")));
        }
    }

    pub fn poll_save(&mut self, wb: &mut Workbook) -> Option<Result<(PathBuf, bool), String>> {
        let pending = self.saving.as_ref()?;
        let result = match pending.rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("保存线程意外退出，改动尚未保存".into()),
        };
        let pending = self.saving.take().unwrap();
        let picture_copy = self.picture_copy.take();
        self.large_autosave_running = false;
        let was_autosave = std::mem::take(&mut self.save_inflight_is_autosave);
        let transient = self.save_transient_error.take()
            .is_some_and(|v| v.load(std::sync::atomic::Ordering::Acquire));
        let save_start_gen = self.save_start_generation.take();
        self.clean_save_generations = None;
        let audit_rx = self.audit_baseline_rx.take();
        self.save_recalculating = false;
        self.save_recalc_active = None;
        let bg_adopted_revs = self.save_bg_adopted_revs.take();
        let bg_adopted_gen_bumps = std::mem::take(&mut self.save_bg_adopted_gen_bumps);
        let superseded_by_bg = std::mem::take(&mut self.save_superseded_by_bg_recalc);
        let tracked_revs = std::mem::take(&mut self.save_tracked_revs);
        let concurrent_edits = std::mem::take(&mut self.save_concurrent_edits);
        let concurrent_overflow = std::mem::take(&mut self.save_concurrent_edits_overflow);
        let poll_deps = self.save_poll_deps.take();
        self.last_save_adoption = SaveCalcAdoption::None;
        self.last_biff8_save_receipt = None;
        self.last_ooxml_chart_save_receipt = None;
        self.last_save_pivots_rebase = None;
        self.last_save_receipt_check = None;
        let adopt = picture_copy.as_ref().is_none_or(|copy| {
            !self.save_in_room && copy.session_matches && !wb.dirty && copy.matches_pictures(wb)
        });
        // Edits made after dispatch already set wb.dirty again. Leave them intact.
        let was_clean = std::mem::take(&mut self.save_clean_copy);
        if std::mem::take(&mut self.exporting_copy) {
            match result {
                Ok(snapshot) => crate::recalc_sched::dispose_large_value(snapshot),
                Err(error) => return Some(Err(error)),
            }
            return None;
        }
        if let Err(error) = &result {
            // A queued Ctrl+S was waiting for the new path. Never redirect it to
            // the source on failure, including when this copy started clean.
            self.manual_save_queued = false;
            self.close_save_stall_count = 0;
            if picture_copy.is_none() || !was_clean {
                self.pause_after_save_failure(wb, &pending.target, save_start_gen, error, transient);
            }
        }
        Some(match result {
            Ok((receipt, calculated, write_elapsed)) if adopt => {
                if let Some(parts) = picture_copy.as_ref().and_then(|copy| copy.omitted.get()) {
                    wb.strip_unloaded_picture_parts(parts);
                }
                self.last_save_ms = Some(write_elapsed.as_millis() as u64);
                if was_autosave {
                    self.last_autosave_completed_at = Some(Instant::now());
                }
                self.autosave_retry_at = None;
                self.pictures.forget();
                self.autosave_paused_for_format = None;
                self.autosave_paused_for_foreign_host = None;
                if wb.path.as_ref() != Some(&pending.target)
                    || (self.autosave_after_detach == Some(true) && !wb.dirty)
                {
                    self.autosave_after_detach = None;
                }
                let mut evaluated_graph = None;
                let calculated = calculated.map(|result| {
                    evaluated_graph = result.graph;
                    result.snapshot
                });
                let calculated_on_save = calculated.is_some();
                let adoption = match calculated {
                    Some(_) if superseded_by_bg => SaveCalcAdoption::None,
                    Some(mut result) if !wb.dirty => {
                        if let Some(ref bg_revs) = bg_adopted_revs
                            && bg_revs.len() == wb.sheets.len()
                            && wb
                                .sheets
                                .iter()
                                .zip(bg_revs)
                                .all(|(sh, &rev)| sh.cell_revision() == rev)
                        {
                            result.revisions = bg_revs.clone();
                        }
                        if result.apply_all(wb) {
                            SaveCalcAdoption::FullySynced
                        } else {
                            SaveCalcAdoption::None
                        }
                    }
                    Some(mut result) => {
                        if let Some(bg_revs) = bg_adopted_revs {
                            result.revisions = bg_revs;
                        }
                        // Concurrent edits occurred during save: adopt untainted sheets/cells
                        // where safe (`CalculatedSnapshot::drop` offloads large workbook disposal).
                        let tracked_revs_ok = !concurrent_overflow
                            && !concurrent_edits.is_empty()
                            && tracked_revs.len() == wb.sheets.len()
                            && wb
                                .sheets
                                .iter()
                                .zip(&tracked_revs)
                                .all(|(sh, &rev)| sh.cell_revision() == rev);
                        let can_partial_cell_adopt = tracked_revs_ok
                            && !wb.precision_as_displayed
                            && !wb.calc_manual
                            && poll_deps.is_some();
                        let (deps_arg, edits_arg) = if can_partial_cell_adopt {
                            // Taint must include dependencies discovered by this calculation.
                            let deps = evaluated_graph.as_deref().or(poll_deps.as_deref());
                            (deps, concurrent_edits.as_slice())
                        } else {
                            (None, &[][..])
                        };
                        let pre_revs: Vec<u64> =
                            wb.sheets.iter().map(|s| s.cell_revision()).collect();
                        let outcome = if evaluated_graph.is_some() && (!can_partial_cell_adopt
                            || edits_arg.len() > crate::recalc_sched::SYNC_DEP_UPDATE_MAX_CELLS)
                        {
                            // An incomplete edit set cannot repair a speculative graph.
                            ApplyOutcome::NeedsIncrementalRetry
                        } else {
                            result.apply_with_deps_and_edits(wb, deps_arg, edits_arg)
                        };
                        let any_sheet_updated = wb
                            .sheets
                            .iter()
                            .zip(&pre_revs)
                            .any(|(s, &r)| s.cell_revision() != r);
                        match outcome {
                            ApplyOutcome::FullySynced if !concurrent_overflow => {
                                SaveCalcAdoption::FullySynced
                            }
                            ApplyOutcome::PartialUntaintedAdopted if can_partial_cell_adopt => {
                                self.structural_recalc = None;
                                self.needs_full = false;
                                self.dirty_recalc_seeds.clear();
                                if let Some(deps) = &mut evaluated_graph {
                                    // The worker has released its isolated index.
                                    std::sync::Arc::make_mut(deps).catch_up(wb, concurrent_edits.iter().copied());
                                }
                                self.dirty_recalc_seeds.extend(concurrent_edits);
                                self.dirty_recalc_seeds.extend(take_partial_spill_reseeds());
                                wb.calc_pending = !self.dirty_recalc_seeds.is_empty();
                                SaveCalcAdoption::PartialAdopted
                            }
                            _ => {
                                // A clean, independent sheet can be installed before the
                                // partial pass asks for a retry. That does not certify the
                                // worker's workbook-wide dynamic watches.
                                if let Some(deps) = evaluated_graph.take() {
                                    crate::recalc_sched::drop_large_deps_and_collect(deps);
                                    if outcome == ApplyOutcome::NeedsFullRecalc {
                                        self.needs_full = true;
                                        wb.calc_pending = true;
                                    }
                                }
                                if outcome == ApplyOutcome::NeedsIncrementalRetry {
                                    // The save finished for the captured generation only. Retain
                                    // its pending seeds as well as edits made during the save.
                                    self.needs_full |= !tracked_revs_ok || !pending.used_dirty_graph
                                        || self.dirty_recalc_seeds.is_empty();
                                    self.dirty_recalc_seeds.extend(concurrent_edits);
                                    wb.calc_pending = true;
                                }
                                if any_sheet_updated {
                                    SaveCalcAdoption::PartialAdopted
                                } else {
                                    SaveCalcAdoption::None
                                }
                            }
                        }
                    }
                    None => SaveCalcAdoption::None,
                };
                if let Some(deps) = evaluated_graph {
                    if adoption != SaveCalcAdoption::None {
                        self.save_poll_deps = Some(deps);
                    } else {
                        crate::recalc_sched::drop_large_deps_and_collect(deps);
                    }
                }
                self.last_save_adoption = adoption;
                let applied = adoption == SaveCalcAdoption::FullySynced;
                if applied {
                    self.structural_recalc = None;
                    self.needs_full = false;
                    self.dirty_recalc_seeds.clear();
                }
                let prev_biff8_source = wb.biff8_source;
                self.last_biff8_save_receipt = receipt.biff8_source().map(|new_source| {
                    sheetcore::sync::Biff8SaveReceipt::new(
                        prev_biff8_source,
                        new_source,
                        receipt.biff8_committed_row_ops(),
                    )
                });
                if !wb.dirty && wb.path.as_ref() == Some(&pending.target) {
                    self.clean_save_generations = save_start_gen.map(|g| {
                        (
                            g,
                            g.wrapping_add(bg_adopted_gen_bumps)
                                .wrapping_add(u64::from(applied)),
                        )
                    });
                }
                let dirty_before_adopt = wb.dirty;
                self.last_save_receipt_check = Some(SaveReceiptCheck {
                    dirty_before_adopt,
                    save_start_gen,
                    bg_adopted_gen_bumps,
                });
                let room_pivots_before = (pending.host.is_some()
                    && !(wb.pivots.is_empty() && wb.pivots_removed_parts.is_empty()))
                .then(|| sheetcore::pivot_sync::pivots_digest(wb));
                let saved_own_copy = pending.changes_path(wb.path.as_deref());
                let retired = receipt.adopt_document_disposing_old(
                    wb,
                    &pending.target,
                    !calculated_on_save || applied,
                );
                if saved_own_copy || !wb.dirty {
                    // Later edits during the write must follow the adopted copy.
                    self.close_save_as_uid = None;
                }
                if let Some(enc) = pending.adopted_encryption
                    && wb.encryption.is_none()
                {
                    wb.encryption = Some(enc);
                }
                if saved_own_copy && !self.save_in_room {
                    // 副本是否加密已由用户决定，不再受主持人原文件的密码约束。
                    wb.host_has_open_password = false;
                }
                self.last_save_pivots_rebase = room_pivots_before
                    .map(|before| (before, sheetcore::pivot_sync::pivots_digest(wb)));
                self.last_ooxml_chart_save_receipt = receipt.ooxml_chart_save_receipt(wb);
                self.last_save_was_autosave = was_autosave;
                self.last_saved_target_digest = wb
                    .package_digest_for_current_path()
                    .map(|d| (pending.target.clone(), d));
                #[cfg(test)]
                DISPOSED_SAVE_RECEIPTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // Always offload `SaveReceipt` (including first-save `OoxmlSheetDirtySnapshot`
                // and `Arc<SourceCells>` when `retired.is_empty()`) to the background disposal
                // worker so UI frames never drop large save receipts synchronously.
                crate::recalc_sched::dispose_large_value((retired, receipt));
                // Autosave completions already trigger off-thread `mi_collect(true)` via
                // `dispose_large_value` and worker `CollectHeapOnDrop`; skip synchronous UI
                // `mi_collect(false)` on autosaves to eliminate 7ms+ UI frame spikes.
                if !was_autosave {
                    crate::recalc_sched::collect_current_thread_heap_light();
                }
                if let Some(audit_rcpt) = audit_rx.and_then(|rx| rx.try_recv().ok()) {
                    self.last_audit_saved_receipt = Some(audit_rcpt);
                }
                Ok((pending.target, applied))
            }
            // A newer edit, hydration or reconnect keeps its own path and media.
            // A copy written separately has no receipt for this live document.
            Err(error) if was_clean => Err(error),
            Ok(separate) if was_clean => {
                crate::recalc_sched::dispose_large_value(separate);
                return None;
            }
            failed_or_separate => {
                wb.dirty = true;
                match failed_or_separate {
                    Err(error) => Err(error),
                    Ok(separate) => {
                        crate::recalc_sched::dispose_large_value(separate);
                        return None;
                    }
                }
            }
        })
    }

    fn pause_after_save_failure(
        &mut self,
        wb: &Workbook,
        target: &Path,
        save_start_gen: Option<u64>,
        error: &str,
        transient: bool,
    ) {
        if is_foreign_host_save_error(error) {
            let (user, host) = parse_foreign_host_save_error(error)
                .unwrap_or_else(|| (String::new(), String::new()));
            self.autosave_paused_for_foreign_host = Some(Box::new(ForeignHostSavePause {
                target: target.to_owned(),
                host,
                user,
            }));
            self.autosave_retry_at = None;
        } else if !transient && is_deterministic_biff8_save_error(wb, target, error) {
            self.autosave_paused_for_format = Some(AutosaveFormatPause {
                doc_gen: save_start_gen,
                last_edit: self.last_edit,
                target: target.to_owned(),
                biff8_source: wb.biff8_source,
            });
            self.autosave_retry_at = None;
        } else {
            self.autosave_retry_at = Some(Instant::now() + Duration::from_secs(12));
        }
    }
}

fn format_save_occupied_message(owner: Option<&str>) -> String {
    match owner.map(str::trim).filter(|s| !s.is_empty()) {
        Some(owner) => format!(
            "文件正被其他程序（如 Excel 或 WPS，占用者：{owner}）打开占用，请关闭后再重试，或点击「另存为」保存到新位置。"
        ),
        None => {
            "文件可能正被其他程序（如 Excel 或 WPS）占用，请关闭后再重试，或点击「另存为」保存到新位置。"
                .into()
        }
    }
}

fn extract_occupied_owner(text: &str) -> Option<&str> {
    let rest = text
        .split_once("占用者：")
        .or_else(|| text.split_once("占用者:"))?
        .1;
    let end = rest
        .find(|c| matches!(c, '）' | ')' | '，' | '；' | ';' | '。' | '\n' | '\r'))
        .unwrap_or(rest.len());
    let owner = rest[..end].trim();
    (!owner.is_empty()).then_some(owner)
}

/// 将底层保存 `anyhow::Error` 链转换为面向普通用户的简洁中文提示（不含重复的「保存失败」前缀）。
pub(crate) fn humanize_save_anyhow(err: &anyhow::Error) -> String {
    for cause in err.chain() {
        if let Some(occ) = cause.downcast_ref::<sheetcore::xlsx::SaveOccupiedError>() {
            return format_save_occupied_message(occ.owner.as_deref());
        }
    }
    for cause in err.chain() {
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            if let Some(msg) = humanize_save_io_error(io_err) {
                return msg.to_string();
            }
        }
    }
    humanize_save_error_text(&format!("{err:#}"))
}

fn humanize_save_io_error(err: &std::io::Error) -> Option<&'static str> {
    match err.raw_os_error() {
        Some(32 | 33) => {
            return Some(
                "文件可能正被其他程序（如 Excel 或 WPS）占用，请关闭后再重试，或点击「另存为」保存到新位置。",
            );
        }
        Some(5) => {
            return Some(
                "没有写入权限，目标文件或文件夹可能为只读，请检查权限或点击「另存为」保存到其他目录。",
            );
        }
        Some(53 | 64 | 67 | 1231) => {
            return Some(
                "无法访问网络共享盘或目标路径，请检查网络连接与共享盘状态，或点击「另存为」保存到本地。",
            );
        }
        Some(2 | 3) => {
            return Some(
                "找不到目标目录或路径，请确认文件夹或网络共享盘仍可访问，或点击「另存为」重新选择位置。",
            );
        }
        Some(39 | 112) => {
            return Some(
                "目标磁盘空间不足，请清理磁盘空间后重试，或点击「另存为」保存到其他磁盘。",
            );
        }
        Some(123 | 206) => {
            return Some(
                "目标路径过长或包含非法字符，请缩短文件名或点击「另存为」保存到更浅的目录。",
            );
        }
        _ => {}
    }
    match err.kind() {
        std::io::ErrorKind::PermissionDenied => Some(
            "没有写入权限，目标文件或文件夹可能为只读，请检查权限或点击「另存为」保存到其他目录。",
        ),
        std::io::ErrorKind::NotFound => Some(
            "找不到目标目录或路径，请确认文件夹或网络共享盘仍可访问，或点击「另存为」重新选择位置。",
        ),
        _ => None,
    }
}

fn contains_os_error_code(lower: &str, code: &str) -> bool {
    let needle = format!("os error {code}");
    let mut start = 0;
    while let Some(pos) = lower[start..].find(&needle) {
        let end = start + pos + needle.len();
        let next_is_digit = lower[end..]
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_digit());
        if !next_is_digit {
            return true;
        }
        start = end;
    }
    false
}

/// 清理保存错误文本：去掉重复的「保存失败」前缀、识别常见系统/IO 错误文案并转为易懂指引，
/// 其他错误保留简洁原因摘要而非原样堆叠底层错误链。
pub(crate) fn humanize_save_error_text(raw: &str) -> String {
    let mut text = raw.trim();
    loop {
        if let Some(rest) = text
            .strip_prefix("保存失败：")
            .or_else(|| text.strip_prefix("保存失败:"))
        {
            text = rest.trim();
        } else {
            break;
        }
    }
    if text.is_empty() {
        return "写入文件时发生未知错误，请重试或点击「另存为」保存到其他位置。".into();
    }
    let lower = text.to_ascii_lowercase();
    if text.contains("打开占用")
        || text.contains("占用者：")
        || text.contains("占用者:")
        || contains_os_error_code(&lower, "32")
        || contains_os_error_code(&lower, "33")
        || lower.contains("being used by another process")
        || lower.contains("sharing violation")
        || lower.contains("lock violation")
        || text.contains("另一个程序正在使用此文件")
        || text.contains("文件被占用")
    {
        return format_save_occupied_message(extract_occupied_owner(text));
    }
    if contains_os_error_code(&lower, "5")
        || lower.contains("access is denied")
        || lower.contains("permission denied")
        || text.contains("拒绝访问")
    {
        return "没有写入权限，目标文件或文件夹可能为只读，请检查权限或点击「另存为」保存到其他目录。".into();
    }
    if contains_os_error_code(&lower, "53")
        || contains_os_error_code(&lower, "64")
        || contains_os_error_code(&lower, "67")
        || contains_os_error_code(&lower, "1231")
        || lower.contains("network path was not found")
        || lower.contains("network name is no longer available")
        || text.contains("找不到网络路径")
        || text.contains("指定的网络名不再可用")
    {
        return "无法访问网络共享盘或目标路径，请检查网络连接与共享盘状态，或点击「另存为」保存到本地。".into();
    }
    if contains_os_error_code(&lower, "112")
        || contains_os_error_code(&lower, "39")
        || lower.contains("not enough space")
        || lower.contains("no space left")
        || lower.contains("disk full")
        || text.contains("磁盘空间不足")
    {
        return "目标磁盘空间不足，请清理磁盘空间后重试，或点击「另存为」保存到其他磁盘。".into();
    }
    if contains_os_error_code(&lower, "2")
        || contains_os_error_code(&lower, "3")
        || lower.contains("cannot find the path")
        || lower.contains("cannot find the file")
        || lower.contains("no such file or directory")
        || text.contains("系统找不到指定的路径")
        || text.contains("系统找不到指定的文件")
    {
        return "找不到目标目录或路径，请确认文件夹或网络共享盘仍可访问，或点击「另存为」重新选择位置。".into();
    }
    if contains_os_error_code(&lower, "206")
        || contains_os_error_code(&lower, "123")
        || lower.contains("filename or extension is too long")
        || text.contains("文件名、目录名或卷标语法不正确")
    {
        return "目标路径过长或包含非法字符，请缩短文件名或点击「另存为」保存到更浅的目录。".into();
    }
    let parts: Vec<&str> = text
        .split(": ")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() > 2 {
        let first = parts[0];
        let last = parts[parts.len() - 1];
        if first == last || first.contains(last) {
            first.to_string()
        } else {
            format!("{first}（{last}）")
        }
    } else {
        text.to_string()
    }
}

#[cfg(test)]
#[path = "save_receipt_tests.rs"]
mod tests;

#[cfg(test)]
mod revision_barrier_tests {
    use super::*;
    use crate::{RevisionBarrier, RevisionLogWriter, test_env::TestEnv};
    use sheetcore::revision::{self, Entry};

    #[test]
    fn unclaimed_and_cancelled_barriers_preserve_log_order_rotation_and_drop() {
        let env = TestEnv::new("revision-barrier-order");
        let path = env.path("document.xlsx");
        let log = revision::audit_log_path(&path);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::File::create(&log).unwrap().set_len(8 * 1024 * 1024).unwrap();
        let mut writer = RevisionLogWriter::default();
        let entry = |label| Entry::new("host", 1, label, "Sheet1");
        writer.enqueue(path.clone(), entry("first"), false);
        let unclaimed = writer.barrier();
        drop(writer.barrier());
        writer.enqueue(path.clone(), entry("second"), false);
        let caught_up = writer.barrier().0.unwrap().recv_timeout(Duration::from_secs(10));
        drop(unclaimed);
        caught_up.unwrap();
        assert!(log.with_extension("jsonl.old").is_file());
        assert_eq!(revision::load_audit(&path, 500).len(), 2);
        writer.enqueue(path.clone(), entry("last"), false);
        writer.enqueue(path.clone(), entry("legacy"), true);
        drop(writer);
        let entries = revision::load_audit(&path, 500);
        let labels: Vec<_> = entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["first", "second", "last"]);
        assert_eq!(revision::load(&path, 200)[0].label, "legacy");
    }

    #[test]
    fn failed_append_is_reported_even_after_barrier_is_abandoned() {
        let env = TestEnv::new("revision-barrier-failure");
        let bad = env.path("blocked.xlsx");
        std::fs::create_dir_all(revision::audit_log_path(&bad)).unwrap();
        let good = env.path("ok.xlsx");
        let mut writer = RevisionLogWriter::default();
        let entry = Entry::new("host", 1, "attempt", "Sheet1");
        writer.enqueue(bad, entry.clone(), false);
        drop(writer.barrier());
        writer.enqueue(good.clone(), entry, false);
        writer.barrier().0.unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(writer.take_write_failures(), 1);
        assert_eq!(writer.take_write_failures(), 0);
        assert_eq!(revision::load_audit(&good, 500).len(), 1);
    }

    #[test]
    fn save_worker_waits_for_revision_barrier_and_preserves_save_errors() {
        let env = TestEnv::new("revision-barrier-save");
        let path = env.path("book.xlsx");
        let mut wb = Workbook::new_blank();
        let mut tasks = DocumentTasks::default();
        let (release, wait) = mpsc::channel();
        let (checked, checks) = mpsc::channel();
        tasks.revision_barrier = RevisionBarrier(Some(wait));
        // A test timeout releases the worker even if a future regression waits on the caller.
        let (resume, gate) = mpsc::channel();
        let watchdog = std::thread::spawn(move || {
            let resumed = gate.recv_timeout(Duration::from_secs(10)).is_ok();
            let _ = release.send(());
            resumed
        });
        tasks.start_save_checked(&mut wb, path.clone(), None, None, None, move |_| {
            checked.send(()).unwrap();
            Some("target rejected".to_string())
        });
        assert!(tasks.saving.is_some());
        assert!(tasks.revision_barrier.0.is_none());
        assert_eq!(checks.recv_timeout(Duration::from_millis(50)), Err(mpsc::RecvTimeoutError::Timeout));
        assert!(tasks.poll_save(&mut wb).is_none());
        resume.send(()).unwrap();
        assert!(watchdog.join().unwrap());
        checks.recv_timeout(Duration::from_secs(10)).unwrap();
        let started = Instant::now();
        loop {
            if let Some(result) = tasks.poll_save(&mut wb) {
                assert_eq!(result.unwrap_err(), "target rejected");
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(wb.dirty);
        assert!(!path.exists());
    }
}

#[cfg(test)]
mod partial_calc_tests {
    use super::*;
    use sheetcore::model::{Cell, Sheet, Value};

    #[test]
    fn stale_display_version_preserves_shared_formats_but_rejects_replaced_axes_and_cells() {
        let _env = crate::test_env::TestEnv::new("recalc-style-snapshot");
        let mut base = Workbook::new_blank();
        let sid = base.styles.intern(sheetcore::style::CellStyle {
            format: "0.00".into(),
            ..Default::default()
        });
        base.sheets[0].set(0, 0, Cell { value: Value::Number(2.0), formula: None });
        base.sheets[0].set(0, 1, Cell {
            value: Value::Empty,
            formula: Some(r#"=CELL("format",A1)"#.into()),
        });
        for change in ["decoration", "cell", "row", "column"] {
            let mut live = base.clone();
            let mut worker = base.clone_for_bg_recalc();
            let revisions = vec![base.sheet(0).cell_revision()];
            sheetcore::formula::recalc_all_force(&mut worker);
            let value = worker.sheet(0).value(0, 1);
            assert_ne!(value, Value::Empty);
            let sheet = &mut live.sheets[0];
            match change {
                "cell" => sheet.set_style(0, 0, sid),
                "row" => sheet.set_row_style(0, sid),
                "column" => sheet.set_col_style(0, sid),
                _ => sheet.bump_display_style_revision(),
            }
            assert_ne!(sheet.display_style_revision(), base.sheet(0).display_style_revision());
            let snapshot = CalculatedSnapshot { revisions, workbook: Box::new(worker) };
            let unchanged = change == "decoration";
            assert_eq!(snapshot.apply_all(&mut live), unchanged, "{change}");
            assert_eq!(live.sheet(0).value(0, 1), if unchanged { value } else { Value::Empty });
        }
    }

    #[test]
    fn concurrent_recalc_checks_only_forked_formula_slabs() {
        let _env = crate::test_env::TestEnv::new("concurrent-recalc-forked-slabs");
        let mut wb = Workbook::new_blank();
        let constant = Cell { value: Value::Number(1.0), formula: Some("=1".into()) };
        for row in 0..100_000 {
            wb.sheets[0].set(row, 1, constant.clone());
        }
        // One worker change in B, plus a concurrent user edit to A on the same page.
        wb.sheets[0].set(500, 1, Cell { value: Value::Empty, formula: Some("=2".into()) });
        wb.sheets[0].set(500, 2, Cell { value: Value::Empty, formula: Some("=A501+1".into()) });
        let deps = sheetcore::formula::deps::Deps::build(&wb);
        let revisions = vec![wb.sheets[0].cell_revision()];
        let mut worker = wb.clone();
        assert_eq!(worker.sheets[0].formula_cache_candidates(&wb.sheets[0]).count(), 0);
        worker.sheets[0].set_formula_cache(500, 1, Value::Number(2.0));
        worker.sheets[0].set_formula_cache(500, 2, Value::Number(1.0));
        wb.sheets[0].set(500, 0, Cell { value: Value::Number(42.0), formula: None });
        // Replacing a formula by a literal in a worker-modified slab must survive.
        wb.sheets[0].set(501, 1, Cell { value: Value::Number(88.0), formula: None });
        let candidates = worker.sheets[0].formula_cache_candidates(&wb.sheets[0]).count();
        assert_eq!(candidates, 257, "one 256-row slab and one dependent");
        let start = Instant::now();
        let outcome = CalculatedSnapshot { revisions, workbook: Box::new(worker) }
            .apply_with_deps_and_edits(&mut wb, Some(&deps), &[(0, 500, 0), (0, 501, 1)]);
        eprintln!("partial recalc: 100001 formulas, {candidates} candidates, {:?}", start.elapsed());
        assert_eq!(outcome, ApplyOutcome::PartialUntaintedAdopted);
        assert_eq!(wb.sheets[0].value(500, 1), Value::Number(2.0));
        assert_eq!(wb.sheets[0].value(500, 2), Value::Empty);
        assert_eq!(wb.sheets[0].value(501, 1), Value::Number(88.0));
        assert!(wb.sheets[0].get(501, 1).unwrap().formula.is_none());
    }

    #[test]
    fn concurrent_recalc_budget_defers_atomically_and_preserves_inputs() {
        let _env = crate::test_env::TestEnv::new("concurrent-recalc-budget");
        let limit = PARTIAL_CACHE_CELL_LIMIT as u32;
        for count in [limit - 1, limit, limit + 1] {
            let mut wb = Workbook::new_blank();
            let constant = Cell { value: Value::Empty, formula: Some("=7".into()) };
            for row in 0..count {
                wb.sheets[0].set(row, 1, constant.clone());
            }
            let revisions = vec![wb.sheets[0].cell_revision()];
            let mut worker = wb.clone();
            for row in 0..count {
                worker.sheets[0].set_formula_cache(row, 1, Value::Number(7.0));
            }
            let deps = sheetcore::formula::deps::Deps::empty();
            wb.sheets[0].set(0, 0, Cell { value: Value::Number(99.0), formula: None });
            let before = wb.sheets[0].cell_revision();
            let outcome = CalculatedSnapshot { revisions, workbook: Box::new(worker) }
                .apply_with_deps_and_edits(&mut wb, Some(&deps), &[(0, 0, 0)]);
            if count <= limit {
                assert_eq!(outcome, ApplyOutcome::PartialUntaintedAdopted);
                assert_eq!(wb.sheets[0].value(count - 1, 1), Value::Number(7.0));
            } else {
                assert_eq!(outcome, ApplyOutcome::NeedsIncrementalRetry);
                assert_eq!(wb.sheets[0].cell_revision(), before);
                assert_eq!(wb.sheets[0].value(0, 1), Value::Empty);
                assert!(take_partial_spill_reseeds().is_empty());
            }
            assert_eq!(wb.sheets[0].value(0, 0), Value::Number(99.0));
        }
    }

    #[test]
    fn save_over_budget_keeps_original_and_concurrent_dirty_seeds() {
        let env = crate::test_env::TestEnv::new("save-recalc-budget");
        let path = env.path("budget.xlsx");
        let mut wb = Workbook::new_blank();
        let last = PARTIAL_CACHE_CELL_LIMIT as u32;
        let number = |v| Cell { value: Value::Number(v), formula: None };
        wb.sheets[0].set(0, 0, number(2.0));
        wb.sheets[0].set(0, 2, number(4.0));
        let formula = Cell { value: Value::Number(0.0), formula: Some("=$A$1+1".into()) };
        for row in 0..=last {
            wb.sheets[0].set(row, 1, formula.clone());
        }
        wb.sheets[0].set(0, 3, Cell { value: Value::Number(40.0), formula: Some("=C1*10".into()) });
        let deps = std::sync::Arc::new(sheetcore::formula::deps::Deps::build(&wb));
        let mut tasks = DocumentTasks::default();
        tasks.dirty_recalc_seeds.insert((0, 0, 0));
        tasks.start_save_checked(&mut wb, path.clone(), Some(deps.clone()), None, None, |_| None);
        assert!(tasks.save_recalculating);
        wb.sheets[0].set(0, 2, number(7.0));
        wb.dirty = true;
        tasks.save_concurrent_edits.push((0, 0, 2));
        tasks.save_tracked_revs[0] = wb.sheets[0].cell_revision();
        let start = Instant::now();
        tasks.save_poll_deps = Some(deps.clone());
        loop {
            if let Some(res) = tasks.poll_save(&mut wb) {
                assert_eq!(res.unwrap(), (path.clone(), false));
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(wb.dirty && wb.calc_pending);
        assert!(!tasks.needs_full);
        let seeds: Vec<_> = tasks.dirty_recalc_seeds.iter().copied().collect();
        assert_eq!(seeds, vec![(0, 0, 0), (0, 0, 2)]);
        assert_eq!(wb.sheets[0].value(0, 2), Value::Number(7.0));
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(0.0));
        sheetcore::formula::recalc_dirty(&mut wb, &deps, &seeds);
        assert_eq!(wb.sheets[0].value(last, 1), Value::Number(3.0));
        assert_eq!(wb.sheets[0].value(0, 3), Value::Number(70.0));
        let saved = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(saved.sheets[0].value(0, 2), Value::Number(4.0));
        assert_eq!(saved.sheets[0].value(last, 1), Value::Number(3.0));
    }

    #[test]
    fn partial_calc_preserves_untouched_self_contained_sheets_and_skips_cross_sheet_refs() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "SelfContained".into();
        wb.sheets.push(Sheet::new("EditedSheet"));
        wb.sheets.push(Sheet::new("CrossRefSheet"));

        // Sheet 0: 纯表内自包含公式 `=A1*3`
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=A1*3".into()) });
        // Sheet 1: 将在后台重算期间被并发编辑
        wb.sheets[1].set(0, 0, Cell { value: Value::Number(5.0), formula: None });
        // Sheet 2: 跨表引用 `=EditedSheet!A1+1`（当 Sheet 1 被并发改动时不得提前采纳旧快照结果）
        wb.sheets[2].set(
            0,
            0,
            Cell {
                value: Value::Empty,
                formula: Some("=EditedSheet!A1+1".into()),
            },
        );
        wb.calc_pending = true;
        wb.calc_pending_sheets.extend([0usize, 1, 2]);

        let revisions: Vec<u64> = wb.sheets.iter().map(|s| s.cell_revision()).collect();
        let mut worker_wb = wb.clone();
        sheetcore::formula::recalc_all(&mut worker_wb);
        let snap = CalculatedSnapshot {
            revisions,
            workbook: Box::new(worker_wb),
        };

        // 模拟后台重算飞行期间用户在 Sheet 1 输入新值 100.0
        wb.sheets[1].set(0, 0, Cell { value: Value::Number(100.0), formula: None });

        // apply 返回 false 以继续排队重算被修改的脏表，但 Sheet 0 的重算结果必须已被就地保留！
        assert!(!snap.apply(&mut wb));
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(30.0));
        assert!(!wb.calc_pending_sheets.contains(&0));
        assert_eq!(
            wb.sheets[2].value(0, 0),
            Value::Empty,
            "跨表依赖页不得写入基于旧 Sheet1=5 计算出的过期缓存"
        );
        assert!(wb.calc_pending_sheets.contains(&2));
    }

    #[test]
    fn concurrent_edit_beside_a_dynamic_array_adopts_partially_and_reseeds_changed_spill() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, Cell { value: Value::Number(1.0), formula: None }); // A1
        sh.set(0, 2, Cell { value: Value::Empty, formula: Some("=SEQUENCE(2)*A1".into()) }); // C1 spills
        sh.set(0, 4, Cell { value: Value::Number(5.0), formula: None }); // E1
        sh.set(0, 5, Cell { value: Value::Empty, formula: Some("=E1*2".into()) }); // F1
        sh.set(0, 6, Cell { value: Value::Empty, formula: Some("=A1+100".into()) }); // G1
        sheetcore::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheets[0].value(1, 2), Value::Number(2.0));
        let deps = sheetcore::formula::deps::Deps::build_after_recalc(&wb);

        // Dispatch: A1 edited to 3; the worker recalculates its closure (C1:C2 and G1).
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(3.0), formula: None });
        let revisions: Vec<u64> = wb.sheets.iter().map(|s| s.cell_revision()).collect();
        let mut worker_wb = wb.clone();
        sheetcore::formula::recalc_dirty(&mut worker_wb, &deps, &[(0, 0, 0)]);
        assert_eq!(worker_wb.sheets[0].value(1, 2), Value::Number(6.0));

        // Meanwhile the user edits E1, unrelated to the dynamic array.
        wb.sheets[0].set(0, 4, Cell { value: Value::Number(7.0), formula: None });
        let snapshot = || CalculatedSnapshot { revisions: revisions.clone(), workbook: Box::new(worker_wb.clone()) };

        let outcome = snapshot().apply_with_deps_and_edits(&mut wb, Some(&deps), &[(0, 0, 4)]);
        let reseeds = take_partial_spill_reseeds();
        assert_eq!(outcome, ApplyOutcome::PartialUntaintedAdopted);
        assert_eq!(wb.sheets[0].value(0, 6), Value::Number(103.0), "untainted scalar adopted");
        assert_eq!(reseeds, vec![(0, 0, 2)], "the changed spill anchor is re-evaluated, not copied");
        assert_eq!(wb.sheets[0].value(1, 2), Value::Number(2.0), "spill tail untouched until re-spilled");
        assert_eq!(wb.sheets[0].value(0, 5), Value::Number(10.0), "tainted F1 left for the follow-up pass");
    }

    #[test]
    fn partial_adoption_swaps_untainted_clean_cross_sheet_spills_in_o1() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets.push(Sheet::new("Report"));
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(2.0), formula: None }); // Data!A1
        wb.sheets[0].set(0, 1, Cell { value: Value::Number(5.0), formula: None }); // Data!B1
        // Report!A1 is a cross-sheet dynamic array depending only on Data!A1.
        wb.sheets[1].set(0, 0, Cell { value: Value::Empty, formula: Some("=SEQUENCE(2)*Data!A1".into()) });
        sheetcore::formula::recalc_all(&mut wb);
        let deps = sheetcore::formula::deps::Deps::build_after_recalc(&wb);

        // Worker recalculates after Data!A1 -> 4.
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(4.0), formula: None });
        let revisions: Vec<u64> = wb.sheets.iter().map(|s| s.cell_revision()).collect();
        let mut worker_wb = wb.clone();
        sheetcore::formula::recalc_dirty(&mut worker_wb, &deps, &[(0, 0, 0)]);
        assert_eq!(worker_wb.sheets[1].value(1, 0), Value::Number(8.0));

        // Concurrent edit to unrelated Data!B1 does not taint Report at all.
        wb.sheets[0].set(0, 1, Cell { value: Value::Number(9.0), formula: None });
        let outcome = CalculatedSnapshot { revisions, workbook: Box::new(worker_wb) }
            .apply_with_deps_and_edits(&mut wb, Some(&deps), &[(0, 0, 1)]);
        let reseeds = take_partial_spill_reseeds();
        assert_eq!(outcome, ApplyOutcome::PartialUntaintedAdopted);
        assert!(reseeds.is_empty(), "untainted clean Report sheet is swapped directly with its spills");
        assert_eq!(wb.sheets[1].value(0, 0), Value::Number(4.0));
        assert_eq!(wb.sheets[1].value(1, 0), Value::Number(8.0));
    }

    #[test]
    fn displayed_precision_follow_up_is_full_after_partial_adoption() {
        let mut wb = Workbook::new_blank();
        let mut cents = wb.styles.get(0).clone();
        cents.format = "0.00".into();
        let cents = wb.styles.intern(cents);
        for (r, n) in [(0, 1.0), (1, 2.0)] {
            wb.sheets[0].set(r, 0, Cell { value: Value::Number(n), formula: None });
            wb.sheets[0].set_style(r, 0, cents);
        }
        for (r, text) in ["=SUM(A1:A2)*100", "=A1*10", "=1+1"].into_iter().enumerate() {
            wb.sheets[0].set(r as u32, 2, Cell { value: Value::Empty, formula: Some(text.into()) });
        }
        wb.precision_as_displayed = true;
        sheetcore::formula::recalc_all(&mut wb);
        let deps = sheetcore::formula::deps::Deps::build_after_recalc(&wb);

        // The worker rounds A1 in its own copy and recomputes only its dependents.
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.2349), formula: None });
        let revisions: Vec<u64> = wb.sheets.iter().map(|s| s.cell_revision()).collect();
        let mut worker_wb = wb.clone();
        assert_eq!(sheetcore::formula::recalc_dirty(&mut worker_wb, &deps, &[(0, 0, 0)]), 2);
        assert_eq!(worker_wb.sheets[0].value(0, 0), Value::Number(1.23));

        // A2 is edited meanwhile, so the rounded A1 stays behind in the worker's copy.
        wb.sheets[0].set(1, 0, Cell { value: Value::Number(2.3449), formula: None });
        let outcome = CalculatedSnapshot { revisions, workbook: Box::new(worker_wb) }
            .apply_with_deps_and_edits(&mut wb, Some(&deps), &[(0, 1, 0)]);
        assert_eq!(outcome, ApplyOutcome::PartialUntaintedAdopted);
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(1.2349));

        assert_eq!(sheetcore::formula::recalc_dirty(&mut wb, &deps, &[(0, 1, 0)]), 3);
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(1.23));
        assert_eq!(wb.sheets[0].value(0, 2), Value::Number(357.0));
        assert_eq!(wb.sheets[0].value(1, 2), Value::Number(12.3));
        // With every input rounded again, edits return to their own dependents.
        wb.sheets[0].set(1, 0, Cell { value: Value::Number(3.0), formula: None });
        assert_eq!(sheetcore::formula::recalc_dirty(&mut wb, &deps, &[(0, 1, 0)]), 1);
    }

    #[test]
    fn autosave_due_while_editing_defers_during_active_typing_up_to_cap() {
        let mut tasks = DocumentTasks::default();
        let mut wb = Workbook::new_blank();
        wb.path = Some(PathBuf::from("typing_smooth.xlsx"));
        wb.dirty = true;
        let now = Instant::now();
        tasks.autosave_dirty_since = Some(now - Duration::from_secs(5));
        tasks.last_edit = Some(now - Duration::from_secs(2));

        // Without editing/typing, a 2s-old dirty .xlsx is immediately due (400ms quiet / 2s max).
        assert!(tasks.autosave_due(&wb, None));
        // An idle open editor with no recent typing input also keeps the normal autosave window.
        assert!(tasks.autosave_due_while_editing(&wb, None, true, None));

        // While actively typing in-cell, autosave defers cleanly past the 2s normal max window.
        assert!(!tasks.autosave_due_while_editing(&wb, None, true, Some(now)));

        // Once the user pauses typing for >2s (even if editor stays open), autosave fires.
        assert!(tasks.autosave_due_while_editing(
            &wb,
            None,
            true,
            Some(now - Duration::from_secs(3)),
        ));

        // Safety ceiling: after 31s dirty, continuous typing can no longer starve durability.
        tasks.autosave_dirty_since = Some(now - Duration::from_secs(31));
        assert!(tasks.autosave_due_while_editing(&wb, None, true, Some(now)));

        // Explicit queued Ctrl+S always fires immediately even mid-keystroke.
        tasks.autosave_dirty_since = Some(now);
        tasks.manual_save_queued = true;
        assert!(tasks.autosave_due_while_editing(&wb, None, true, Some(now)));
    }

    #[test]
    fn autosave_defers_briefly_while_bg_recalc_running_without_delaying_manual_save() {
        let mut tasks = DocumentTasks::default();
        let mut wb = Workbook::new_blank();
        wb.path = Some(PathBuf::from("recalc_defer.xlsx"));
        wb.dirty = true;
        let now = Instant::now();
        tasks.autosave_dirty_since = Some(now - Duration::from_secs(3));
        tasks.last_edit = Some(now - Duration::from_secs(2));

        // Without active bg_recalc, the dirty workbook is due immediately.
        assert!(tasks.autosave_due_while_editing_and_recalc(&wb, None, false, None, false));

        // While bg_recalc is in flight, quiet autosave defers cleanly so bg_recalc finishes first.
        assert!(!tasks.autosave_due_while_editing_and_recalc(&wb, None, false, None, true));

        // Safety ceiling: once dirty >= 10s, autosave proceeds even if bg_recalc is still running.
        tasks.autosave_dirty_since = Some(now - Duration::from_secs(11));
        assert!(tasks.autosave_due_while_editing_and_recalc(&wb, None, false, None, true));

        // Explicit manual Ctrl+S NEVER defers for bg_recalc.
        tasks.autosave_dirty_since = Some(now);
        tasks.manual_save_queued = true;
        assert!(tasks.autosave_due_while_editing_and_recalc(&wb, None, false, None, true));
    }

    #[test]
    fn calculated_snapshot_apply_offloads_large_old_workbook_on_all_exit_paths() {
        use std::sync::atomic::Ordering;

        let mut base = Workbook::new_blank();
        {
            let sh = &mut base.sheets[0];
            for r in 0..crate::recalc_sched::LARGE_WORKBOOK_DISPOSAL_CELLS as u32 {
                sh.set(
                    r,
                    0,
                    Cell {
                        value: Value::Number(f64::from(r % 100)),
                        formula: None,
                    },
                );
            }
            sh.set(
                0,
                1,
                Cell {
                    value: Value::Empty,
                    formula: Some("=A1+5".into()),
                },
            );
            sh.set(
                1,
                1,
                Cell {
                    value: Value::Empty,
                    formula: Some("=A2+10".into()),
                },
            );
        }
        let deps = sheetcore::formula::deps::Deps::build(&base);
        let base_revs: Vec<u64> = base.sheets.iter().map(|s| s.cell_revision()).collect();
        let mut calculated_base = base.clone();
        sheetcore::formula::recalc_all(&mut calculated_base);

        // 1) apply_with_deps_and_edits -> FullySynced offloads swapped old live workbook.
        let mut live1 = base.clone();
        let snap1 = CalculatedSnapshot {
            revisions: base_revs.clone(),
            workbook: Box::new(calculated_base.clone()),
        };
        let c0 = crate::recalc_sched::DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        assert_eq!(
            snap1.apply_with_deps_and_edits(&mut live1, Some(&deps), &[]),
            ApplyOutcome::FullySynced
        );
        let c1 = crate::recalc_sched::DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        assert!(c1 > c0, "FullySynced must offload swapped old workbook");
        assert_eq!(live1.sheets[0].value(0, 1), Value::Number(5.0));

        // 2) apply_with_deps_and_edits -> NeedsFullRecalc (invariant mismatch) offloads snapshot.
        let mut live2 = base.clone();
        live2.calc_manual = true;
        let snap2 = CalculatedSnapshot {
            revisions: base_revs.clone(),
            workbook: Box::new(calculated_base.clone()),
        };
        let c2_before = crate::recalc_sched::DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        assert_eq!(
            snap2.apply_with_deps_and_edits(&mut live2, Some(&deps), &[]),
            ApplyOutcome::NeedsFullRecalc
        );
        let c2_after = crate::recalc_sched::DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        assert!(c2_after > c2_before, "NeedsFullRecalc must offload snapshot");

        // 3) apply_with_deps_and_edits -> PartialUntaintedAdopted offloads snapshot.
        let mut live3 = base.clone();
        live3.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(99.0),
                formula: None,
            },
        );
        let snap3 = CalculatedSnapshot {
            revisions: base_revs.clone(),
            workbook: Box::new(calculated_base.clone()),
        };
        let c3_before = crate::recalc_sched::DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        assert_eq!(
            snap3.apply_with_deps_and_edits(&mut live3, Some(&deps), &[(0, 0, 0)]),
            ApplyOutcome::PartialUntaintedAdopted
        );
        let c3_after = crate::recalc_sched::DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        assert!(
            c3_after > c3_before,
            "PartialUntaintedAdopted must offload snapshot"
        );
        assert_eq!(live3.sheets[0].value(0, 1), Value::Empty);
        assert_eq!(live3.sheets[0].value(1, 1), Value::Number(11.0));

        // 4) apply_all -> both success and mismatch offload snapshot.
        let mut live4 = base.clone();
        let snap4 = CalculatedSnapshot {
            revisions: base_revs.clone(),
            workbook: Box::new(calculated_base.clone()),
        };
        let c4_before = crate::recalc_sched::DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        assert!(snap4.apply_all(&mut live4));
        let c4_after = crate::recalc_sched::DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        assert!(c4_after > c4_before, "apply_all(true) must offload swapped workbook");
        assert_eq!(live4.sheets[0].value(0, 1), Value::Number(5.0));

        let mut live5 = base.clone();
        live5.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(77.0),
                formula: None,
            },
        );
        let snap5 = CalculatedSnapshot {
            revisions: base_revs,
            workbook: Box::new(calculated_base),
        };
        let c5_before = crate::recalc_sched::DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        assert!(!snap5.apply_all(&mut live5));
        let c5_after = crate::recalc_sched::DISPOSED_LARGE_WORKBOOKS.load(Ordering::Relaxed);
        assert!(c5_after > c5_before, "apply_all(false) must offload snapshot");
    }

    #[test]
    fn save_receipt_brings_back_the_cycles_found_while_saving() {
        let mut live = Workbook::new_blank();
        sheetcore::formula::recalc_all(&mut live);
        assert!(live.runtime_cycle_cells_valid && live.runtime_cycle_cells.is_empty());
        let formula = |text: &str| Cell { value: Value::Empty, formula: Some(text.into()) };
        live.sheets[0].set(0, 0, formula("=B1"));
        live.sheets[0].set(0, 1, formula("=A1"));
        let revisions = live.sheets.iter().map(|s| s.cell_revision()).collect();
        let mut calculated = live.clone();
        sheetcore::formula::recalc_all(&mut calculated);
        let snapshot = CalculatedSnapshot { revisions, workbook: Box::new(calculated) };
        assert!(snapshot.apply_all(&mut live));
        assert!(live.runtime_cycle_cells_valid);
        assert_eq!(live.runtime_cycles_on_sheet(0), vec![(0, 0), (0, 1)]);
    }

    #[test]
    fn save_completion_with_concurrent_edits_adopts_untainted_results_and_preserves_invariants() {
        let env = crate::test_env::TestEnv::new("save-concurrent-untainted");
        let wait_save = |tasks: &mut DocumentTasks,
                         wb: &mut Workbook,
                         deps: Option<std::sync::Arc<sheetcore::formula::deps::Deps>>| {
            let start = Instant::now();
            loop {
                tasks.save_poll_deps = deps.clone();
                let res = tasks.poll_save(wb);
                tasks.save_poll_deps = None;
                if let Some(res) = res {
                    let (path, _applied) = res.unwrap();
                    return (path, tasks.last_save_adoption);
                }
                assert!(start.elapsed() < Duration::from_secs(20));
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        // A) Untracked concurrent edit on Sheet 1: Sheet 0 (self-contained) is adopted,
        //    Sheet 2 (cross-sheet ref to Sheet 1) stays empty, needs_full & wb.dirty stay true.
        {
            let path = env.path("untracked.xlsx");
            let mut wb = Workbook::new_blank();
            wb.sheets[0].name = "SelfContained".into();
            wb.sheets.push(Sheet::new("Edited"));
            wb.sheets.push(Sheet::new("CrossRef"));
            wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=A1*3".into()) });
            wb.sheets[1].set(0, 0, Cell { value: Value::Number(5.0), formula: None });
            wb.sheets[2].set(0, 0, Cell { value: Value::Empty, formula: Some("=Edited!A1+1".into()) });
            wb.calc_pending = true;
            wb.calc_pending_sheets.extend([0usize, 1, 2]);

            let mut tasks = DocumentTasks::default();
            tasks.needs_full = true;
            tasks.start_save(&mut wb, path.clone());
            // Concurrent untracked edit during save on Sheet 1
            wb.sheets[1].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
            wb.dirty = true;

            let (saved_path, adoption) = wait_save(&mut tasks, &mut wb, None);
            assert_eq!(saved_path, path);
            assert_eq!(adoption, SaveCalcAdoption::PartialAdopted);
            assert_eq!(wb.sheets[0].value(0, 1), Value::Number(30.0));
            assert_eq!(wb.sheets[2].value(0, 0), Value::Empty);
            assert!(wb.dirty);
            assert!(tasks.needs_full, "untracked edit must keep needs_full=true");
        }

        // B) Tracked concurrent edit + fresh Deps -> PartialUntaintedAdopted adopts BOTH
        //    self-contained sheets AND untainted cross-sheet formulas, downgrading needs_full
        //    to targeted dirty_recalc_seeds while preserving wb.calc_pending and wb.dirty.
        {
            let path = env.path("tracked.xlsx");
            let mut wb = Workbook::new_blank();
            wb.sheets[0].name = "SelfContained".into();
            wb.sheets.push(Sheet::new("Shared"));
            wb.sheets.push(Sheet::new("CrossRef"));
            wb.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
            wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=A1*2".into()) });
            wb.sheets[1].set(0, 0, Cell { value: Value::Number(5.0), formula: None });
            wb.sheets[1].set(0, 1, Cell { value: Value::Number(10.0), formula: None });
            wb.sheets[2].set(0, 0, Cell { value: Value::Empty, formula: Some("=Shared!A1+1".into()) });
            wb.sheets[2].set(0, 1, Cell { value: Value::Empty, formula: Some("=Shared!B1*10".into()) });
            let deps = std::sync::Arc::new(sheetcore::formula::deps::Deps::build(&wb));

            let mut tasks = DocumentTasks::default();
            tasks.needs_full = true;
            tasks.start_save(&mut wb, path.clone());
            assert!(tasks.save_recalculating);
            // Simulate tracked edit on Shared!A1 during save
            wb.sheets[1].set(0, 0, Cell { value: Value::Number(50.0), formula: None });
            wb.dirty = true;
            tasks.save_concurrent_edits.push((1, 0, 0));
            tasks.save_tracked_revs[1] = wb.sheets[1].cell_revision();

            let (saved_path, adoption) = wait_save(&mut tasks, &mut wb, Some(deps));
            assert_eq!(saved_path, path);
            assert_eq!(adoption, SaveCalcAdoption::PartialAdopted);
            assert_eq!(wb.sheets[0].value(0, 1), Value::Number(14.0));
            assert_eq!(
                wb.sheets[2].value(0, 1),
                Value::Number(100.0),
                "untainted cross-sheet formula must be adopted from save calculation"
            );
            assert_eq!(
                wb.sheets[2].value(0, 0),
                Value::Empty,
                "tainted cross-sheet formula must NOT adopt stale pre-edit value"
            );
            assert!(!tasks.needs_full, "partial adoption must downgrade needs_full to dirty seeds");
            assert!(tasks.dirty_recalc_seeds.contains(&(1, 0, 0)));
            assert_eq!(tasks.dirty_recalc_seeds.len(), 1);
            assert!(wb.calc_pending, "dirty seed must keep wb.calc_pending=true");
            assert!(wb.dirty, "concurrent edit must keep wb.dirty=true");
        }

        // C) Pure style edit during save (with !precision_as_displayed) adopts full calculation
        //    without losing the pending style edit (`wb.dirty` and `styles_dirty` remain true).
        {
            let path = env.path("style-during-save.xlsx");
            let mut wb = Workbook::new_blank();
            wb.sheets[0].set(0, 0, Cell { value: Value::Number(12.0), formula: None });
            wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=A1+8".into()) });
            let bold = wb.styles.intern(sheetcore::style::CellStyle { bold: true, ..Default::default() });

            let mut tasks = DocumentTasks::default();
            tasks.needs_full = true;
            tasks.start_save(&mut wb, path.clone());
            wb.sheets[0].set_style(0, 0, bold);
            wb.dirty = true;

            let (_, adoption) = wait_save(&mut tasks, &mut wb, None);
            assert_eq!(adoption, SaveCalcAdoption::FullySynced);
            assert_eq!(wb.sheets[0].value(0, 1), Value::Number(20.0));
            assert!(!tasks.needs_full);
            assert!(wb.dirty, "concurrent style edit must remain dirty for next save");
            assert!(wb.sheets[0].styles_dirty);
        }

        // D) precision_as_displayed style change during save must reject adoption and keep needs_full.
        {
            let path = env.path("precision-style-during-save.xlsx");
            let mut wb = Workbook::new_blank();
            wb.precision_as_displayed = true;
            wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.234), formula: None });
            wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=A1*2".into()) });
            let fmt = wb.styles.intern(sheetcore::style::CellStyle { format: "0.0".into(), ..Default::default() });

            let mut tasks = DocumentTasks::default();
            tasks.needs_full = true;
            tasks.start_save(&mut wb, path.clone());
            wb.sheets[0].set_style(0, 0, fmt);
            wb.sheets[0].bump_display_style_revision();
            wb.dirty = true;

            let (_, adoption) = wait_save(&mut tasks, &mut wb, None);
            assert_eq!(adoption, SaveCalcAdoption::None);
            assert_eq!(wb.sheets[0].value(0, 1), Value::Empty);
            assert!(tasks.needs_full);
            assert!(wb.dirty);
        }

        // E) Filter/hidden-row change during save must prevent Step 2 partial adoption from
        //    overwriting SUBTOTAL with pre-filter caches or clearing needs_full.
        {
            let path = env.path("filter-during-save.xlsx");
            let mut wb = Workbook::new_blank();
            wb.sheets[0].name = "Filtered".into();
            wb.sheets.push(Sheet::new("Edited"));
            wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            wb.sheets[0].set(1, 0, Cell { value: Value::Number(20.0), formula: None });
            wb.sheets[0].set(
                2,
                0,
                Cell {
                    value: Value::Number(30.0),
                    formula: Some("=SUBTOTAL(109,A1:A2)".into()),
                },
            );
            wb.sheets[1].set(0, 0, Cell { value: Value::Number(5.0), formula: None });
            let deps = std::sync::Arc::new(sheetcore::formula::deps::Deps::build(&wb));

            let mut tasks = DocumentTasks::default();
            tasks.needs_full = true;
            tasks.start_save(&mut wb, path.clone());

            // Simulate concurrent filter hiding row 0 (SUBTOTAL becomes 20.0) + tracked edit on Sheet 1.
            wb.sheets[0].hidden_rows.insert(0);
            wb.sheets[0].set_formula_cache(2, 0, Value::Number(20.0));
            wb.sheets[1].set(0, 0, Cell { value: Value::Number(99.0), formula: None });
            wb.dirty = true;
            tasks.save_concurrent_edits.push((1, 0, 0));
            tasks.save_tracked_revs[0] = wb.sheets[0].cell_revision();
            tasks.save_tracked_revs[1] = wb.sheets[1].cell_revision();

            let (_, adoption) = wait_save(&mut tasks, &mut wb, Some(deps));
            assert_eq!(adoption, SaveCalcAdoption::None);
            assert_eq!(
                wb.sheets[0].value(2, 0),
                Value::Number(20.0),
                "stale pre-filter SUBTOTAL cache (30.0) must NOT overwrite post-filter value (20.0)"
            );
            assert!(tasks.needs_full, "filter change during save must keep needs_full=true");
            assert!(wb.dirty);
        }
    }

    #[test]
    fn structural_calculation_drop_offloads_last_deps_ref_off_thread() {
        use std::sync::{Arc, atomic::Ordering};

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(7.0), formula: None });
        wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=A1+3".into()),
            },
        );
        let deps = Arc::new(sheetcore::formula::deps::Deps::build(&wb));
        assert!(!deps.is_empty());
        let weak = Arc::downgrade(&deps);

        // Two holders: simulated live `ctx.calc.deps` + `ctx.tasks.structural_recalc`.
        let mut live_deps = deps.clone();
        let structural = StructuralCalculation {
            generation: 1,
            sheet: 0,
            op: sheetcore::structural::Structural::InsertRows { at: 0, n: 1 },
            complex: false,
            graph: deps,
        };
        assert_eq!(Arc::strong_count(&live_deps), 2);

        // Dropping a clone while strong_count > 1 must only decrement refcount without freeing.
        let extra_clone = structural.clone();
        assert_eq!(Arc::strong_count(&live_deps), 3);
        drop(extra_clone);
        assert_eq!(Arc::strong_count(&live_deps), 2);
        assert_eq!(weak.strong_count(), 2);

        // Replacing `live_deps` drops strong_count 2 -> 1; `structural` still holds the last ref.
        crate::recalc_sched::replace_deps(&mut live_deps, Arc::default());
        assert_eq!(weak.strong_count(), 1);

        // Dropping `structural` (last strong ref) must offload `Deps` via `drop_large_deps_and_collect`.
        let before = crate::recalc_sched::DISPOSED_LARGE_DEPS.load(Ordering::Relaxed);
        drop(structural);
        let after = crate::recalc_sched::DISPOSED_LARGE_DEPS.load(Ordering::Relaxed);
        assert!(
            after > before,
            "dropping StructuralCalculation with the last non-empty Arc<Deps> must offload disposal"
        );
        let start = Instant::now();
        while weak.strong_count() > 0 && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            weak.strong_count(),
            0,
            "disposal worker must release the offloaded Arc<Deps>"
        );

        // Dropping an empty StructuralCalculation should not touch the disposal worker.
        let empty_structural = StructuralCalculation {
            generation: 2,
            sheet: 0,
            op: sheetcore::structural::Structural::DeleteRows { at: 0, n: 1 },
            complex: false,
            graph: Arc::default(),
        };
        drop(empty_structural);
    }

    #[test]
    fn save_error_humanization_maps_os_errors_and_avoids_double_prefix() {
        let locked = anyhow::Error::new(std::io::Error::from_raw_os_error(32))
            .context("写入临时文件失败");
        let locked_msg = humanize_save_anyhow(&locked);
        assert!(locked_msg.contains("占用"), "实际：{locked_msg}");
        assert!(!locked_msg.starts_with("保存失败"), "不应自带重复前缀：{locked_msg}");

        let denied = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Access is denied. (os error 5)",
        ))
        .context("打开目标文件失败");
        let denied_msg = humanize_save_anyhow(&denied);
        assert!(denied_msg.contains("权限") || denied_msg.contains("只读"), "实际：{denied_msg}");
        assert!(!denied_msg.contains("os error 5"), "不应暴露底层错误码：{denied_msg}");

        let disk_full = anyhow::Error::new(std::io::Error::from_raw_os_error(112))
            .context("落盘失败");
        let full_msg = humanize_save_anyhow(&disk_full);
        assert!(full_msg.contains("磁盘空间不足"), "实际：{full_msg}");

        let not_found = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "The system cannot find the path specified. (os error 3)",
        ));
        let nf_msg = humanize_save_anyhow(&not_found);
        assert!(nf_msg.contains("找不到目标目录"), "实际：{nf_msg}");

        let dedup = humanize_save_error_text("保存失败：保存失败: 保存子步骤 layout 失败: 注入的保存子步骤失败: layout");
        assert!(!dedup.starts_with("保存失败"), "应去除重复前缀：{dedup}");
        assert!(dedup.contains("layout"), "应保留简明步骤信息：{dedup}");
        assert!(!dedup.contains("注入的保存子步骤失败"), "应折叠冗余错误链：{dedup}");

        let wb = Workbook::new_blank();
        let detail = crate::doc_io::save::format_save_error_detail(
            &wb,
            "保存失败: The process cannot access the file because it is being used by another process. (os error 32)".into(),
        );
        assert!(detail.contains("占用"), "实际：{detail}");
        assert!(!detail.starts_with("保存失败"), "实际：{detail}");
    }

    #[test]
    fn first_save_and_save_as_refresh_cell_filename_in_live_and_saved_cache() {
        let env = crate::test_env::TestEnv::new("save-as-cell-filename");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "预算".into();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Empty,
                formula: Some(r#"=CELL("filename",A1)"#.into()),
            },
        );
        wb.sheets[0].set(
            0,
            1,
            sheetcore::Cell {
                value: sheetcore::Value::Empty,
                formula: Some(r#"=MID(CELL("filename",A1),FIND("]",CELL("filename",A1))+1,255)"#.into()),
            },
        );
        sheetcore::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheets[0].value(0, 0), sheetcore::Value::Text("".into()));

        let first = env.path("budget_v1.xlsx");
        let mut tasks = DocumentTasks::default();
        tasks.start_save(&mut wb, first.clone());
        let (saved_path, applied) = loop {
            if let Some(res) = tasks.poll_save(&mut wb) {
                break res.unwrap();
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(saved_path, first);
        assert!(applied, "first save should adopt refreshed CELL(\"filename\") values");
        assert!(!wb.dirty, "save adoption must not leave workbook dirty");
        assert!(
            wb.sheets[0].value(0, 0).display().ends_with("[budget_v1.xlsx]预算"),
            "got {}",
            wb.sheets[0].value(0, 0).display()
        );
        assert_eq!(wb.sheets[0].value(0, 1).display(), "预算");

        let reloaded1 = sheetcore::xlsx::load(&first).unwrap();
        assert!(
            reloaded1.sheets[0].value(0, 0).display().ends_with("[budget_v1.xlsx]预算"),
            "saved cache got {}",
            reloaded1.sheets[0].value(0, 0).display()
        );
        assert_eq!(reloaded1.sheets[0].value(0, 1).display(), "预算");

        // Save As to a new path must immediately refresh both live doc and new file cache
        let second = env.path("budget_v2.xlsx");
        tasks.start_save(&mut wb, second.clone());
        let (saved_path2, applied2) = loop {
            if let Some(res) = tasks.poll_save(&mut wb) {
                break res.unwrap();
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(saved_path2, second);
        assert!(applied2);
        assert!(!wb.dirty);
        assert!(
            wb.sheets[0].value(0, 0).display().ends_with("[budget_v2.xlsx]预算"),
            "got {}",
            wb.sheets[0].value(0, 0).display()
        );
        let reloaded2 = sheetcore::xlsx::load(&second).unwrap();
        assert!(
            reloaded2.sheets[0].value(0, 0).display().ends_with("[budget_v2.xlsx]预算"),
            "saved v2 cache got {}",
            reloaded2.sheets[0].value(0, 0).display()
        );

        // Save As while a pending structural_recalc exists must bypass structural fast-path
        // and still refresh CELL("filename") against the new target path.
        let third = env.path("budget_v3.xlsx");
        tasks.needs_full = true;
        tasks.structural_recalc = Some(StructuralCalculation {
            generation: 7,
            sheet: 0,
            op: sheetcore::structural::Structural::InsertRows { at: 5, n: 1 },
            complex: false,
            graph: std::sync::Arc::default(),
        });
        tasks.start_save_checked(&mut wb, third.clone(), None, Some(7), None, |_| None);
        let (saved_path3, applied3) = loop {
            if let Some(res) = tasks.poll_save(&mut wb) {
                break res.unwrap();
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(saved_path3, third);
        assert!(applied3);
        assert!(
            wb.sheets[0].value(0, 0).display().ends_with("[budget_v3.xlsx]预算"),
            "Save As with pending structural_recalc got {}",
            wb.sheets[0].value(0, 0).display()
        );
        let reloaded3 = sheetcore::xlsx::load(&third).unwrap();
        assert!(
            reloaded3.sheets[0].value(0, 0).display().ends_with("[budget_v3.xlsx]预算"),
            "saved v3 cache got {}",
            reloaded3.sheets[0].value(0, 0).display()
        );
    }

    #[test]
    fn workbook_has_env_formula_zero_alloc_case_insensitive_and_names() {
        // Exact equivalence with naive `to_ascii_uppercase().contains("CELL(" | "INFO(")`
        let cases = [
            ("", false),
            ("=1+1", false),
            ("=SUM(A1:A10)", false),
            ("=CELL", false),
            ("=INFO", false),
            ("=CELL(\"filename\",A1)", true),
            ("=cell(\"address\")", true),
            ("=cElL(\"col\")", true),
            ("=InFo(\"directory\")", true),
            ("=MID(\"中文前缀\",1,2)&cell(\"filename\")", true),
            ("=IF(A1>0,INFO(\"system\"),0)", true),
            ("=EXCEL(1)+MYFUNC(2)", false),
            ("=CANCEL(A1)", false),
            ("=MYCELL(A1)", true), // substring "CELL(" matches legacy contract identically
            ("=MYINFO(2)", true),  // substring "INFO(" matches legacy contract identically
            ("=(((cell(\"row\"))))", true),
        ];
        for (formula, expected) in cases {
            let legacy = {
                let up = formula.to_ascii_uppercase();
                up.contains("CELL(") || up.contains("INFO(")
            };
            assert_eq!(legacy, expected, "test case expectation for {formula}");
            assert_eq!(
                formula_mentions_env(formula),
                legacy,
                "zero-alloc scanner must match legacy behavior for {formula}"
            );
        }

        // Shared Arc<str> dedup across many formulas + late hit + defined-name detection
        let mut wb = Workbook::new_blank();
        let shared: std::sync::Arc<str> = "=SUM(A1:A10)".into();
        for r in 0..500u32 {
            wb.sheets[0].set(
                r,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(0.0),
                    formula: Some(shared.clone()),
                },
            );
        }
        assert!(!workbook_has_env_formula(&wb));
        wb.names.push(("FilePath".into(), None, "=InFo(\"directory\")".into()));
        assert!(workbook_has_env_formula(&wb));
        wb.names.clear();
        wb.sheets[0].set(
            499,
            1,
            sheetcore::Cell {
                value: sheetcore::Value::Empty,
                formula: Some("=cell(\"filename\",A1)".into()),
            },
        );
        assert!(workbook_has_env_formula(&wb));
    }

    #[test]
    fn deferred_save_target_rejects_external_overwrite_without_clobbering() {
        let env = crate::test_env::TestEnv::new("deferred-save-target-conflict");
        let path = env.path("report.xlsx");

        let mut initial = Workbook::new_blank();
        initial.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Text("v1".into()),
                formula: None,
            },
        );
        sheetcore::xlsx::save(&path, &initial).unwrap();

        // Simulate Save As onto an existing file where wb has no precomputed digest for `path`.
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Text("ours".into()),
                formula: None,
            },
        );
        let approved = sheetcore::xlsx::SaveTarget::prepare_deferred(&wb, &path).unwrap();
        assert!(
            approved.is_deferred(),
            "UI-thread target prep must defer whole-file SHA-256 to the save worker"
        );

        // Another process atomically replaces the target before the save worker runs.
        let external_path = env.path("external.xlsx");
        let mut external_wb = Workbook::new_blank();
        external_wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Text("external-concurrent-edit".into()),
                formula: None,
            },
        );
        sheetcore::xlsx::save(&external_path, &external_wb).unwrap();
        let expected_bytes = std::fs::read(&external_path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::rename(&external_path, &path).unwrap();

        let mut tasks = DocumentTasks::default();
        tasks.start_save_bound(&mut wb, path.clone(), Ok(approved), None, None, None, |_| None);
        let started = Instant::now();
        let outcome = loop {
            if let Some(res) = tasks.poll_save(&mut wb) {
                break res;
            }
            assert!(started.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        };
        let err = outcome.expect_err("worker resolve must reject externally modified target");
        assert!(
            err.contains("其他进程"),
            "expected external modification conflict message, got: {err}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            expected_bytes,
            "externally modified file must never be clobbered"
        );
    }

    #[test]
    fn autosave_skips_redundant_legacy_timeline_when_backup_center_enabled_but_keeps_manual_and_fallback() {
        let env = crate::test_env::TestEnv::new("autosave-skip-legacy-timeline");
        let path = env.path("ledger.xlsx");
        let versions_root = crate::version_history::storage_root().expect("TestEnv versions root");
        let vault_root = crate::backup_center::storage_root().expect("TestEnv backup root");

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(1.0),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        wb = sheetcore::xlsx::load(&path).unwrap();

        let wait_one_save = |tasks: &mut DocumentTasks, wb: &mut Workbook| {
            let started = Instant::now();
            loop {
                if let Some(res) = tasks.poll_save(wb) {
                    res.unwrap();
                    flush_async_legacy_timeline_for_test();
                    break;
                }
                assert!(started.elapsed() < Duration::from_secs(20), "save timed out");
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        // 1. Autosave with backup_enabled + backup_on_save skips redundant legacy timeline DPAPI write,
        //    while creating the initial PreSave snapshot in Vault.
        let mut tasks = DocumentTasks::default();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(2.0),
                formula: None,
            },
        );
        wb.dirty = true;
        tasks.history_root = Some(versions_root.clone());
        tasks.automatic_history_save = true;
        tasks.save_backup_prefs = Some(SaveBackupPrefs {
            local_history: true,
            backup_enabled: true,
            backup_on_save: true,
        });
        tasks.start_save(&mut wb, path.clone());
        tasks.automatic_history_save = false;
        wait_one_save(&mut tasks, &mut wb);
        assert!(tasks.take_last_save_was_autosave());
        assert!(
            sheetcore::backup::timeline::list(&versions_root, &path)
                .unwrap()
                .is_empty(),
            "autosave must skip redundant legacy timeline when BackupCenter backup_on_save is active"
        );
        let vault = sheetcore::backup::vault::Vault::open(vault_root.clone()).unwrap();
        let doc_id = sheetcore::backup::vault::doc_id_for_path(&path);
        assert_eq!(
            vault.list_snapshots(&doc_id).unwrap().len(),
            1,
            "first autosave must still capture initial PreSave baseline"
        );

        // 2. Second autosave in same session (`own_prior_save`) skips redundant synchronous PreSave.
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(3.0),
                formula: None,
            },
        );
        wb.dirty = true;
        tasks.history_root = Some(versions_root.clone());
        tasks.automatic_history_save = true;
        tasks.save_backup_prefs = Some(SaveBackupPrefs {
            local_history: true,
            backup_enabled: true,
            backup_on_save: true,
        });
        tasks.start_save(&mut wb, path.clone());
        tasks.automatic_history_save = false;
        wait_one_save(&mut tasks, &mut wb);
        assert!(tasks.take_last_save_was_autosave());
        assert_eq!(
            vault.list_snapshots(&doc_id).unwrap().len(),
            1,
            "subsequent autosave matching own prior save must skip redundant synchronous PreSave"
        );

        // 3. Autosave when BackupCenter is disabled still writes legacy timeline (fallback).
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(4.0),
                formula: None,
            },
        );
        wb.dirty = true;
        tasks.history_root = Some(versions_root.clone());
        tasks.automatic_history_save = true;
        tasks.save_backup_prefs = Some(SaveBackupPrefs {
            local_history: true,
            backup_enabled: false,
            backup_on_save: false,
        });
        tasks.start_save(&mut wb, path.clone());
        tasks.automatic_history_save = false;
        wait_one_save(&mut tasks, &mut wb);
        assert!(
            !sheetcore::backup::timeline::list(&versions_root, &path)
                .unwrap()
                .is_empty(),
            "autosave must keep legacy timeline working when BackupCenter is turned off"
        );

        // 4. Manual save (`automatic_history_save = false`) still records legacy timeline when local_history=true.
        let before_manual = sheetcore::backup::timeline::list(&versions_root, &path)
            .unwrap()
            .len();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(5.0),
                formula: None,
            },
        );
        wb.dirty = true;
        tasks.history_root = Some(versions_root.clone());
        tasks.automatic_history_save = false;
        tasks.save_backup_prefs = Some(SaveBackupPrefs {
            local_history: true,
            backup_enabled: true,
            backup_on_save: true,
        });
        tasks.start_save(&mut wb, path.clone());
        wait_one_save(&mut tasks, &mut wb);
        assert!(!tasks.take_last_save_was_autosave());
        assert!(
            sheetcore::backup::timeline::list(&versions_root, &path)
                .unwrap()
                .len()
                > before_manual,
            "manual save must still capture legacy timeline when local_history is enabled"
        );
    }

    #[test]
    fn last_save_ms_measures_pure_write_duration_excluding_presave_lock_and_backup_overhead() {
        let env = crate::test_env::TestEnv::new("p2-last-save-ms-hygiene");
        let wait_one_save = |tasks: &mut DocumentTasks, wb: &mut Workbook| {
            let start = Instant::now();
            loop {
                if let Some(res) = tasks.poll_save(wb) {
                    res.unwrap();
                    return;
                }
                assert!(start.elapsed() < Duration::from_secs(30), "save timed out");
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        // 1. Small workbook with an artificial 200ms pre-save check_target delay (simulating
        //    slow SMB lock probe / barrier wait) + pre-save history/vault work: `last_save_ms`
        //    must reflect pure write/commit I/O, NOT the 200ms pre-save overhead.
        let small_path = env.path("small_write_ms.xlsx");
        let mut small_wb = Workbook::new_blank();
        small_wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(1.0),
                formula: None,
            },
        );
        let mut tasks = DocumentTasks::default();
        tasks.start_save(&mut small_wb, small_path.clone());
        wait_one_save(&mut tasks, &mut small_wb);

        small_wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(2.0),
                formula: None,
            },
        );
        small_wb.dirty = true;
        tasks.automatic_history_save = true;
        tasks.save_backup_prefs = Some(SaveBackupPrefs {
            local_history: true,
            backup_enabled: true,
            backup_on_save: true,
        });
        let wall_start = Instant::now();
        tasks.start_save_checked(&mut small_wb, small_path.clone(), None, None, None, |_| {
            std::thread::sleep(Duration::from_millis(200));
            None
        });
        tasks.automatic_history_save = false;
        wait_one_save(&mut tasks, &mut small_wb);
        let wall_ms = wall_start.elapsed().as_millis() as u64;
        let reported_ms = tasks.last_save_ms.expect("last_save_ms recorded");
        assert!(wall_ms >= 190, "expected >= 190ms wall time, got {wall_ms}ms");
        assert!(
            reported_ms + 140 <= wall_ms,
            "small save last_save_ms ({reported_ms}ms) must exclude 200ms pre-save overhead (wall={wall_ms}ms)"
        );

        // 2. Large automatic save (> 50k cells) with a 260ms pre-save overhead: `last_save_ms`
        //    must likewise exclude pre-save clone/barrier/lock/PreSave time (no longer
        //    contaminated by `snapshot_started.elapsed()`).
        let large_path = env.path("large_write_ms.xlsx");
        let mut large_wb = Workbook::new_blank();
        {
            let sh = &mut large_wb.sheets[0];
            for r in 0..=50_000u32 {
                sh.set(
                    r,
                    0,
                    sheetcore::Cell {
                        value: sheetcore::Value::Number(f64::from(r)),
                        formula: None,
                    },
                );
            }
        }
        assert!(DocumentTasks::large_for_autosave(&large_wb));
        let mut large_tasks = DocumentTasks::default();
        large_tasks.start_save(&mut large_wb, large_path.clone());
        wait_one_save(&mut large_tasks, &mut large_wb);

        large_wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(999.0),
                formula: None,
            },
        );
        large_wb.dirty = true;
        large_tasks.automatic_history_save = true;
        large_tasks.save_backup_prefs = Some(SaveBackupPrefs {
            local_history: true,
            backup_enabled: true,
            backup_on_save: true,
        });
        let large_wall_start = Instant::now();
        large_tasks.start_save_checked(&mut large_wb, large_path.clone(), None, None, None, |_| {
            std::thread::sleep(Duration::from_millis(260));
            None
        });
        large_tasks.automatic_history_save = false;
        wait_one_save(&mut large_tasks, &mut large_wb);
        let large_wall_ms = large_wall_start.elapsed().as_millis() as u64;
        let large_reported_ms = large_tasks.last_save_ms.expect("large last_save_ms recorded");
        assert!(
            large_wall_ms >= 250,
            "expected >= 250ms large wall time, got {large_wall_ms}ms"
        );
        assert!(
            large_reported_ms + 180 <= large_wall_ms,
            "large autosave last_save_ms ({large_reported_ms}ms) must exclude 260ms pre-save overhead (wall={large_wall_ms}ms)"
        );
    }

    #[test]
    fn autosave_reads_the_roster_only_when_peers_can_change_the_deadline() {
        let env = crate::test_env::TestEnv::new("autosave-roster-probe");
        let calls = std::cell::Cell::new(0);
        let has_peers = || {
            calls.set(calls.get() + 1);
            true
        };
        let sched = AutosaveContext {
            shared_active_peers: Some(&has_peers),
            dirty_large_tabs: 1,
            ..Default::default()
        };
        let mut wb = Workbook::new_blank();
        wb.path = Some(env.path("roster.xlsx"));
        let mut tasks = DocumentTasks::default();
        let now = Instant::now();
        tasks.last_edit = Some(now);
        for _ in 0..100 {
            assert!(!tasks.autosave_due_for_doc_with_ctx(&wb, None, None, None, sched));
        }
        wb.dirty = true;
        tasks.autosave_due_for_doc_with_ctx(&wb, None, None, None, sched);
        assert_eq!(calls.get(), 0, "clean and small books need no roster lock");
        assert_eq!(tasks.adaptive_large_quiet_ms(50_001, Some(&has_peers), 1, now), 4_000);
        assert_eq!(calls.get(), 1);
        tasks.autosave_wave_edits = 2;
        for _ in 0..100 {
            assert_eq!(tasks.adaptive_large_quiet_ms(200_000, Some(&has_peers), 1, now), 4_000);
        }
        assert_eq!(calls.get(), 1, "burst already has the shared delay");
        assert_eq!(tasks.adaptive_large_quiet_ms(199_999, Some(&has_peers), 1, now), 4_000);
        assert_eq!(calls.get(), 2, "smaller bursts still need the shared delay");
    }

    #[test]
    fn adaptive_large_quiet_window_scales_for_bursts_shared_and_multitab_while_keeping_isolated_fast()
    {
        let mut wb = Workbook::new_blank();
        wb.path = Some(PathBuf::from("large_adaptive.xlsx"));
        {
            let sh = &mut wb.sheets[0];
            for r in 0..=50_000u32 {
                sh.set(
                    r,
                    0,
                    sheetcore::Cell {
                        value: sheetcore::Value::Number(f64::from(r)),
                        formula: None,
                    },
                );
            }
        }
        wb.dirty = true;
        assert!(DocumentTasks::large_for_autosave(&wb));

        // 1. Single isolated local edit keeps 1.5s quiet window even when last_save_ms is slow.
        let mut tasks = DocumentTasks::default();
        let now = Instant::now();
        tasks.last_save_ms = Some(4_000);
        tasks.autosave_dirty_since = Some(now - Duration::from_secs(4));
        tasks.last_edit = Some(now - Duration::from_millis(1_550));
        let cells = wb.sheet(0).len();
        assert_eq!(tasks.adaptive_large_quiet_ms(cells, None, 1, now), 1_500);
        assert!(tasks.autosave_due_for_doc_with_ctx(
            &wb,
            None,
            None,
            None,
            AutosaveContext {
                shared_active_peers: None,
                dirty_large_tabs: 1,
                ..Default::default()
            },
        ));

        // 2. Forward multi-edit burst in the same dirty wave stretches quiet window to coalesce
        //    intermittent edits (with last_save_ms=2500 -> 5000ms), then drains once edits stop.
        let mut burst_tasks = DocumentTasks::default();
        let now = Instant::now();
        burst_tasks.last_save_ms = Some(2_500);
        burst_tasks.autosave_dirty_since = Some(now - Duration::from_secs(6));
        burst_tasks.last_edit = Some(now - Duration::from_secs(4));
        let _ = burst_tasks.autosave_due_for_doc_with_ctx(
            &wb,
            None,
            None,
            None,
            AutosaveContext {
                dirty_large_tabs: 1,
                ..Default::default()
            },
        );
        // Second strictly newer edit arrives -> enters burst mode (`wave_edits == 2`).
        burst_tasks.last_edit = Some(now - Duration::from_secs(2));
        assert!(
            !burst_tasks.autosave_due_for_doc_with_ctx(
                &wb,
                None,
                None,
                None,
                AutosaveContext {
                    dirty_large_tabs: 1,
                    ..Default::default()
                },
            ),
            "2s quiet pause during multi-edit burst must defer instead of thrashing at 1.5s"
        );
        assert_eq!(burst_tasks.adaptive_large_quiet_ms(cells, None, 1, now), 5_000);
        // Once editing truly stops (> 5s), the burst drains promptly.
        burst_tasks.last_edit = Some(now - Duration::from_millis(5_200));
        assert!(burst_tasks.autosave_due_for_doc_with_ctx(
            &wb,
            None,
            None,
            None,
            AutosaveContext {
                dirty_large_tabs: 1,
                ..Default::default()
            },
        ));

        // 3. Active multi-user shared editing scales quiet floor to 4s (and up to 10s under
        //    multi-tab pressure) while staying strictly <= max_ms and <= 10s for prompt drain.
        let mut shared_tasks = DocumentTasks::default();
        let now = Instant::now();
        shared_tasks.last_save_ms = Some(300);
        shared_tasks.autosave_dirty_since = Some(now - Duration::from_secs(3));
        shared_tasks.last_edit = Some(now - Duration::from_secs(2));
        assert_eq!(shared_tasks.adaptive_large_quiet_ms(cells, Some(&|| true), 1, now), 4_000);
        assert!(!shared_tasks.autosave_due_for_doc_with_ctx(
            &wb,
            None,
            None,
            None,
            AutosaveContext {
                shared_active_peers: Some(&|| true),
                dirty_large_tabs: 1,
                ..Default::default()
            },
        ));
        shared_tasks.last_edit = Some(now - Duration::from_millis(4_200));
        assert!(shared_tasks.autosave_due_for_doc_with_ctx(
            &wb,
            None,
            None,
            None,
            AutosaveContext {
                shared_active_peers: Some(&|| true),
                dirty_large_tabs: 1,
                ..Default::default()
            },
        ));

        // Multi-tab queue pressure (`dirty_large_tabs = 5`) caps cleanly at <= 10s.
        shared_tasks.last_save_ms = Some(2_000);
        let mt_quiet = shared_tasks.adaptive_large_quiet_ms(cells, Some(&|| true), 5, now);
        assert!(
            (6_000..=10_000).contains(&mt_quiet),
            "expected multi-tab shared quiet in 6..=10s, got {mt_quiet}ms"
        );
    }

    #[test]
    fn bounded_bg_recalc_grace_avoids_duplicate_large_recalc_while_respecting_max_ms_ceiling() {
        let env = crate::test_env::TestEnv::new("p2-bg-recalc-grace");
        let path = env.path("large_formula_grace.xlsx");
        let mut wb = Workbook::new_blank();
        wb.path = Some(path.clone());
        {
            let sh = &mut wb.sheets[0];
            for r in 1..=50_000u32 {
                sh.set(
                    r,
                    0,
                    sheetcore::Cell {
                        value: sheetcore::Value::Number(f64::from(r)),
                        formula: None,
                    },
                );
            }
            sh.set(
                0,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(10.0),
                    formula: None,
                },
            );
            sh.set(
                0,
                1,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(20.0),
                    formula: Some("=A1*2".into()),
                },
            );
        }
        wb.dirty = true;
        assert!(DocumentTasks::large_for_autosave(&wb));
        assert!(DocumentTasks::workbook_has_calc_work(&wb));

        let mut tasks = DocumentTasks::default();
        let now = Instant::now();
        tasks.last_save_ms = Some(2_500); // max_ms = 20_000ms -> grace_ms = 10_000ms
        tasks.needs_full = true;
        tasks.autosave_dirty_since = Some(now - Duration::from_secs(5));
        tasks.last_edit = Some(now - Duration::from_secs(3)); // 1.5s past quiet (well past old 500ms cap)

        // 1. While bg_recalc is actively running for a large formula workbook, autosave defers
        //    instead of firing a duplicate in-save recalc at quiet + 500ms.
        assert!(
            !tasks.autosave_due_for_doc_with_ctx(
                &wb,
                None,
                None,
                None,
                AutosaveContext {
                    dirty_large_tabs: 1,
                    bg_recalc_active: true,
                    ..Default::default()
                },
            ),
            "large formula workbook with active bg_recalc must wait past old 500ms cap"
        );

        // 2. Once bg_recalc finishes and clears pending recalc state, autosave fires immediately
        //    and `start_save` does NOT run a redundant recalc (`save_recalculating == false`).
        tasks.needs_full = false;
        tasks.dirty_recalc_seeds.clear();
        wb.calc_pending = false;
        assert!(tasks.autosave_due_for_doc_with_ctx(
            &wb,
            None,
            None,
            None,
            AutosaveContext {
                dirty_large_tabs: 1,
                bg_recalc_active: false,
                ..Default::default()
            },
        ));
        tasks.start_save(&mut wb, path.clone());
        assert!(
            !tasks.save_recalculating,
            "freshly calculated workbook must skip redundant recalculation in save worker"
        );
        let start = Instant::now();
        while tasks.poll_save(&mut wb).is_none() {
            assert!(start.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(5));
        }

        // 3. M10 persistence ceiling: under continuous edits with bg_recalc still running,
        //    once `autosave_dirty_since` exceeds `max_ms` (20s), autosave MUST proceed.
        wb.dirty = true;
        tasks.needs_full = true;
        tasks.last_save_ms = Some(2_500); // max_ms = 20_000ms
        let now2 = Instant::now();
        tasks.last_edit = Some(now2);
        tasks.autosave_dirty_since = Some(now2 - Duration::from_secs(21));
        assert!(
            tasks.autosave_due_for_doc_with_ctx(
                &wb,
                None,
                None,
                None,
                AutosaveContext {
                    dirty_large_tabs: 1,
                    bg_recalc_active: true,
                    ..Default::default()
                },
            ),
            "M10 persistence ceiling must fire once dirty age exceeds max_ms even while bg_recalc is active"
        );

        // 4. Queued Ctrl+S always bypasses bg_recalc deferral immediately.
        tasks.autosave_dirty_since = Some(now2);
        tasks.manual_save_queued = true;
        assert!(tasks.autosave_due_for_doc_with_ctx(
            &wb,
            None,
            None,
            None,
            AutosaveContext {
                dirty_large_tabs: 1,
                bg_recalc_active: true,
                ..Default::default()
            },
        ));
    }

    #[test]
    fn autosave_insave_recalc_and_audit_hash_run_below_normal_while_manual_save_runs_full_speed() {
        use std::sync::{Arc, Mutex};

        let _hook_lock = lock_save_phase_hook_for_test();
        let env = crate::test_env::TestEnv::new("autosave-recalc-audit-budget");
        let path = env.path("audited_formulas.xlsx");

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(12.0), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::Empty, formula: Some("=A1*4".into()) });
        sheetcore::formula::recalc_all(&mut wb);

        let kp = sheetcore::audit::generate_keypair().unwrap();
        let author = sheetcore::audit::AuditAuthor {
            display_name: "Tester".into(),
            os_user: "tester".into(),
            machine: "box".into(),
            pubkey_hex: kp.pubkey_hex.clone(),
        };
        let log = sheetcore::audit::AuditLog::enable(&wb, author.clone(), &kp, 1_700_000_000_000)
            .unwrap();
        log.bind_workbook_sheets(&mut wb);
        wb.audit.log = Some(Arc::new(log));
        sheetcore::xlsx::save(&path, &wb).unwrap();
        let mut wb = sheetcore::xlsx::load(&path).unwrap();

        let mut audit_state = crate::audit_ui::DocAuditState {
            baseline: Some(crate::audit_ui::into_audit_baseline_arc(wb.clone())),
            ..Default::default()
        };
        let mut kp_cache = Some(kp.clone());

        struct HookResetGuard;
        impl Drop for HookResetGuard {
            fn drop(&mut self) {
                set_save_phase_hook(None);
            }
        }
        let _reset = HookResetGuard;

        let observed: Arc<Mutex<Vec<(SavePhaseHookPoint, bool, i32)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let observed_cb = Arc::clone(&observed);
        set_save_phase_hook(Some(Arc::new(move |point, is_autosave| {
            #[cfg(windows)]
            let prio = unsafe {
                use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadPriority};
                GetThreadPriority(GetCurrentThread())
            };
            #[cfg(not(windows))]
            let prio = 0i32;
            observed_cb.lock().unwrap().push((point, is_autosave, prio));
        })));

        let mut tasks = DocumentTasks::default();

        // 1) Automatic save on a <=50k heavy-formula/audited workbook (runs on save_worker_pool):
        //    both in-save recalc and audit workbook_state_hash MUST run at BELOW_NORMAL priority.
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(25.0), formula: None });
        wb.dirty = true;
        tasks.needs_full = true;
        tasks.automatic_history_save = true;
        crate::SheetApp::prepare_audit_save_ctx_for(
            &wb,
            &audit_state,
            &mut tasks,
            None,
            "Tester",
            &mut kp_cache,
            1,
        );
        tasks.start_save(&mut wb, path.clone());
        tasks.automatic_history_save = false;

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(res) = tasks.poll_save(&mut wb) {
                let (saved_path, applied) = res.unwrap();
                assert_eq!(saved_path, path);
                assert!(applied);
                break;
            }
            assert!(Instant::now() < deadline, "autosave must complete");
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = crate::SheetApp::on_audit_save_completed_for(
            &wb,
            &mut audit_state,
            &mut tasks,
            None,
            &path,
            Some(&kp.pubkey_hex),
        );
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(100.0));

        // 2) Manual Ctrl+S save on the exact same workbook:
        //    both in-save recalc and audit workbook_state_hash MUST run at NORMAL priority (full speed).
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(40.0), formula: None });
        wb.dirty = true;
        tasks.needs_full = true;
        tasks.automatic_history_save = false;
        crate::SheetApp::prepare_audit_save_ctx_for(
            &wb,
            &audit_state,
            &mut tasks,
            None,
            "Tester",
            &mut kp_cache,
            2,
        );
        tasks.start_save(&mut wb, path.clone());

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(res) = tasks.poll_save(&mut wb) {
                let (saved_path, applied) = res.unwrap();
                assert_eq!(saved_path, path);
                assert!(applied);
                break;
            }
            assert!(Instant::now() < deadline, "manual save must complete");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(wb.sheets[0].value(0, 1), Value::Number(160.0));

        let events = observed.lock().unwrap().clone();
        let auto_recalc = events
            .iter()
            .find(|(pt, auto, _)| *pt == SavePhaseHookPoint::BeforeInSaveRecalc && *auto)
            .copied()
            .expect("autosave must invoke BeforeInSaveRecalc");
        let auto_hash = events
            .iter()
            .find(|(pt, auto, _)| *pt == SavePhaseHookPoint::BeforeAuditStateHash && *auto)
            .copied()
            .expect("autosave must invoke BeforeAuditStateHash");
        let manual_recalc = events
            .iter()
            .find(|(pt, auto, _)| *pt == SavePhaseHookPoint::BeforeInSaveRecalc && !*auto)
            .copied()
            .expect("manual save must invoke BeforeInSaveRecalc");
        let manual_hash = events
            .iter()
            .find(|(pt, auto, _)| *pt == SavePhaseHookPoint::BeforeAuditStateHash && !*auto)
            .copied()
            .expect("manual save must invoke BeforeAuditStateHash");

        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Threading::{
                THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL,
            };
            assert_eq!(
                auto_recalc.2, THREAD_PRIORITY_BELOW_NORMAL,
                "autosave in-save recalc must run at BELOW_NORMAL priority"
            );
            assert_eq!(
                auto_hash.2, THREAD_PRIORITY_BELOW_NORMAL,
                "autosave audit workbook_state_hash must run at BELOW_NORMAL priority"
            );
            assert_eq!(
                manual_recalc.2, THREAD_PRIORITY_NORMAL,
                "manual Ctrl+S in-save recalc must remain at NORMAL priority"
            );
            assert_eq!(
                manual_hash.2, THREAD_PRIORITY_NORMAL,
                "manual Ctrl+S audit workbook_state_hash must remain at NORMAL priority"
            );
        }

        let reopened = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheets[0].value(0, 1), Value::Number(160.0));
        let reopened_log = reopened.audit.log.as_ref().expect("audit log preserved");
        assert_eq!(reopened_log.head_seq(), 3);
        assert_eq!(
            reopened_log.verify_against_workbook(&reopened).severity,
            sheetcore::audit::AuditSeverity::Verified
        );
    }

    #[test]
    fn first_save_receipt_with_empty_retired_baselines_is_offloaded_to_disposal_worker() {
        use std::sync::atomic::Ordering;

        let env = crate::test_env::TestEnv::new("first-save-receipt-disposal");
        let path = env.path("brand_new_first_save.xlsx");
        // Brand-new unsaved workbook has no prior `base_package`, `package_revision`, or
        // `source_cells`, so `adopt_document_disposing_old` returns `retired.is_empty() == true`.
        let mut wb = Workbook::new_blank();
        assert!(wb.base_package.is_none());
        assert!(wb.package_digest_for_current_path().is_none());
        for r in 0..128u32 {
            wb.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Number(f64::from(r)),
                    formula: None,
                },
            );
        }
        wb.dirty = true;

        let receipts_before = DISPOSED_SAVE_RECEIPTS.load(Ordering::Relaxed);
        let disposed_before = crate::recalc_sched::workload().disposed;

        let mut tasks = DocumentTasks::default();
        tasks.start_save(&mut wb, path.clone());
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(res) = tasks.poll_save(&mut wb) {
                let (saved_path, _) = res.unwrap();
                assert_eq!(saved_path, path);
                break;
            }
            assert!(Instant::now() < deadline, "first save must complete");
            std::thread::sleep(Duration::from_millis(5));
        }

        assert!(
            DISPOSED_SAVE_RECEIPTS.load(Ordering::Relaxed) >= receipts_before + 1,
            "first-save SaveReceipt must be routed to background disposal even when retired.is_empty()"
        );
        let wait_disposal = Instant::now() + Duration::from_secs(5);
        while crate::recalc_sched::workload().disposed <= disposed_before
            && Instant::now() < wait_disposal
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            crate::recalc_sched::workload().disposed > disposed_before,
            "disposal worker must execute background drop of first-save SaveReceipt"
        );
    }

    #[test]
    fn structural_calculation_prefers_full_rebuild_only_for_broad_huge_lightweight_shifts() {
        use sheetcore::{
            formula::deps::Deps,
            structural::{Structural, apply_structural_wb},
            Cell, Sheet, Value,
        };
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        // 1. Small workbook (<80k formulas): keeps `recalc_structural` incremental path.
        let mut small = Workbook::new_blank();
        for r in 0..200u32 {
            small.sheets[0].set(r, 0, Cell { value: Value::Number((r + 1) as f64), formula: None });
            small.sheets[0].set(
                r,
                1,
                Cell {
                    value: Value::Number((r + 1) as f64 * 2.0),
                    formula: Some(format!("=A{}*2", r + 1).into()),
                },
            );
        }
        let small_deps = Arc::new(Deps::build_after_recalc(&small));
        let op_top = Structural::InsertRows { at: 2, n: 50 };
        apply_structural_wb(&mut small, 0, &op_top);
        let small_calc = StructuralCalculation {
            generation: 1,
            sheet: 0,
            op: op_top.clone(),
            complex: false,
            graph: small_deps,
        };
        assert!(!small_calc.prefers_full_rebuild(&small));
        assert!(small_calc.apply(&mut small, &AtomicBool::new(false)).is_some());

        // 2. Huge single-dominant-sheet workbook (>=80k lightweight row formulas):
        //    top-half InsertRows(50) yields immediately to parallel full rebuild.
        let mut huge = Workbook::new_blank();
        let rows = 40_050u32;
        for r in 0..rows {
            huge.sheets[0].set(r, 0, Cell { value: Value::Number((r + 1) as f64), formula: None });
            huge.sheets[0].set(
                r,
                1,
                Cell {
                    value: Value::Number((r + 1) as f64 * 2.0),
                    formula: Some(format!("=A{}*2", r + 1).into()),
                },
            );
            huge.sheets[0].set(
                r,
                2,
                Cell {
                    value: Value::Number((r + 1) as f64 * 2.0 + 1.0),
                    formula: Some(format!("=B{}+1", r + 1).into()),
                },
            );
        }
        let huge_deps = Arc::new(Deps::build_after_recalc(&huge));
        assert!(huge_deps.refs.len() >= 80_000);

        let mut huge_top = huge.clone();
        apply_structural_wb(&mut huge_top, 0, &op_top);
        let calc_top = StructuralCalculation {
            generation: 1,
            sheet: 0,
            op: op_top,
            complex: false,
            graph: huge_deps.clone(),
        };
        assert!(
            calc_top.prefers_full_rebuild(&huge_top),
            "broad top-half shift on >=80k lightweight formulas must prefer parallel full rebuild"
        );
        assert!(
            calc_top.apply(&mut huge_top, &AtomicBool::new(false)).is_none(),
            "apply() must return None immediately so worker takes parallel full rebuild"
        );

        // 3. Bottom-of-sheet shift (at > max_r / 2): keeps `recalc_structural`.
        let op_bot = Structural::InsertRows { at: 35_000, n: 50 };
        let mut huge_bot = huge.clone();
        apply_structural_wb(&mut huge_bot, 0, &op_bot);
        let calc_bot = StructuralCalculation {
            generation: 1,
            sheet: 0,
            op: op_bot,
            complex: false,
            graph: huge_deps.clone(),
        };
        assert!(
            !calc_bot.prefers_full_rebuild(&huge_bot),
            "bottom-half shift must preserve recalc_structural"
        );

        // 4. Multi-sheet workbook where another formula sheet holds >25% of cells: keeps `recalc_structural`.
        let mut multi = huge_top.clone();
        let mut other = Sheet::new("Summary");
        for r in 0..45_000u32 {
            other.set(r, 0, Cell { value: Value::Number(1.0), formula: Some("=1+0".into()) });
        }
        multi.sheets.push(other);
        assert!(
            !calc_top.prefers_full_rebuild(&multi),
            "multi-sheet workbook with large untouched formula sheet must preserve recalc_structural"
        );

        // 5. Heavy range/lookup formulas in shifted rows (area > 64 cells): keeps `recalc_structural`.
        let mut heavy = Workbook::new_blank();
        for r in 0..rows {
            heavy.sheets[0].set(r, 0, Cell { value: Value::Number((r + 1) as f64), formula: None });
            let f1 = if (2..100).contains(&r) {
                "=SUM(A$1:A$40000)".to_string()
            } else {
                format!("=A{}*2", r + 1)
            };
            heavy.sheets[0].set(r, 1, Cell { value: Value::Number(1.0), formula: Some(f1.into()) });
            heavy.sheets[0].set(
                r,
                2,
                Cell { value: Value::Number(1.0), formula: Some(format!("=B{}+1", r + 1).into()) },
            );
        }
        let heavy_deps = Arc::new(Deps::build_after_recalc(&heavy));
        let op_heavy = Structural::InsertRows { at: 2, n: 10 };
        apply_structural_wb(&mut heavy, 0, &op_heavy);
        let calc_heavy = StructuralCalculation {
            generation: 1,
            sheet: 0,
            op: op_heavy,
            complex: false,
            graph: heavy_deps,
        };
        assert!(
            !calc_heavy.prefers_full_rebuild(&heavy),
            "heavy range-formula sheets must preserve recalc_structural"
        );
    }

    #[test]
    fn save_receipt_does_not_wait_for_post_save_history_and_exit_drain_completes_it() {
        let env = crate::test_env::TestEnv::new("deferred-post-save-history");
        let path = env.path("ledger.xlsx");
        let versions_root = crate::version_history::storage_root().expect("TestEnv versions root");
        let mut wb = Workbook::new_blank();
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        wb = sheetcore::xlsx::load(&path).unwrap();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell { value: sheetcore::Value::Number(7.0), formula: None },
        );
        wb.dirty = true;
        let mut tasks = DocumentTasks::default();
        tasks.history_root = Some(versions_root.clone());
        tasks.save_backup_prefs = Some(SaveBackupPrefs {
            local_history: true,
            backup_enabled: false,
            backup_on_save: false,
        });

        let release = hold_async_legacy_timeline_for_test();
        tasks.start_save(&mut wb, path.clone());
        let started = Instant::now();
        while tasks.poll_save(&mut wb).map(|res| res.unwrap()).is_none() {
            assert!(started.elapsed() < Duration::from_secs(20), "receipt waited for history");
            std::thread::sleep(Duration::from_millis(5));
        }
        let versions = || sheetcore::backup::timeline::list(&versions_root, &path).unwrap();
        assert_eq!(versions().len(), 1, "only the pre-save version exists while history is parked");
        assert!(!drain_async_legacy_timeline(Duration::from_millis(20)));

        drop(release);
        assert!(drain_async_legacy_timeline(LEGACY_TIMELINE_EXIT_DRAIN));
        assert_eq!(versions().len(), 2);
        let restored = env.path("restored.xlsx");
        versions()[0].export_new(&restored).unwrap();
        assert_eq!(
            sheetcore::xlsx::load(&restored).unwrap().sheets[0].value(0, 0),
            sheetcore::Value::Number(7.0)
        );
    }

    #[test]
    fn manual_save_large_media_skips_redundant_legacy_timeline_with_vault_and_offloads_when_vault_disabled()
    {
        let env = crate::test_env::TestEnv::new("large-media-manual-save-timeline");
        let versions_root = crate::version_history::storage_root().expect("TestEnv versions root");
        let vault_root = crate::backup_center::storage_root().expect("TestEnv backups root");

        let wait_one_save = |tasks: &mut DocumentTasks, wb: &mut Workbook| {
            let started = Instant::now();
            loop {
                if let Some(res) = tasks.poll_save(wb) {
                    res.unwrap();
                    flush_async_legacy_timeline_for_test();
                    return;
                }
                assert!(started.elapsed() < Duration::from_secs(45), "save timed out");
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        let make_random_blob = |len: usize, mut s: u64| -> Vec<u8> {
            let mut out = vec![0u8; len];
            for b in &mut out {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                *b = (s >> 33) as u8;
            }
            out
        };

        // Plant a small unrelated workbook in legacy `versions/` to verify large media saves
        // with BackupCenter active never evict other workbooks' legacy history.
        let other_small = env.path("other_small.xlsx");
        let mut small_wb = Workbook::new_blank();
        small_wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Text("keep-me".into()),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(&other_small, &small_wb).unwrap();
        sheetcore::backup::timeline::capture(&versions_root, &other_small).unwrap();
        assert_eq!(
            sheetcore::backup::timeline::list(&versions_root, &other_small)
                .unwrap()
                .len(),
            1
        );

        // 1. Build a ~34 MiB (> 32 MiB) media-heavy workbook; manual save with BackupCenter active
        //    must skip redundant legacy timeline writes while Vault PreSave protects the original.
        let large_path = env.path("media_34mb.xlsx");
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(10.0),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(&large_path, &wb).unwrap();
        let media_34mb: Vec<(String, Vec<u8>)> = (0..17u64)
            .map(|i| (format!("xl/media/img_{i}.jpg"), make_random_blob(2 * 1024 * 1024, 0x100 + i)))
            .collect();
        sheetcore::patch::append_entries(&large_path, &media_34mb).unwrap();
        let orig_large_bytes = std::fs::read(&large_path).unwrap();
        assert!(orig_large_bytes.len() as u64 > LEGACY_TIMELINE_WITH_VAULT_MAX_BYTES);

        wb = sheetcore::xlsx::load(&large_path).unwrap();
        wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(20.0),
                formula: None,
            },
        );
        wb.dirty = true;
        let mut tasks = DocumentTasks::default();
        tasks.history_root = Some(versions_root.clone());
        tasks.automatic_history_save = false;
        tasks.save_backup_prefs = Some(SaveBackupPrefs {
            local_history: true,
            backup_enabled: true,
            backup_on_save: true,
        });
        tasks.start_save(&mut wb, large_path.clone());
        wait_one_save(&mut tasks, &mut wb);

        assert!(
            sheetcore::backup::timeline::list(&versions_root, &large_path)
                .unwrap()
                .is_empty(),
            ">32 MiB manual save with BackupCenter active must skip redundant legacy timeline"
        );
        assert_eq!(
            sheetcore::backup::timeline::list(&versions_root, &other_small)
                .unwrap()
                .len(),
            1,
            "large media save must not evict unrelated workbooks from legacy timeline"
        );
        let vault = sheetcore::backup::vault::Vault::open(vault_root).unwrap();
        let doc_id = sheetcore::backup::vault::doc_id_for_path(&large_path);
        let snaps = vault.list_snapshots(&doc_id).unwrap();
        assert_eq!(snaps.len(), 1, "Vault PreSave must still capture the pre-save original");
        let mat = vault.materialize_to_temp(&doc_id, &snaps[0].snap_id).unwrap();
        assert_eq!(std::fs::read(mat.path()).unwrap(), orig_large_bytes);

        // 2. Build an ~18 MiB (> 16 MiB) media workbook with BackupCenter DISABLED (`local_history=true`):
        //    post-save legacy timeline must offload asynchronously after save completion and write CLNHIST2.
        let med_path = env.path("media_18mb_fallback.xlsx");
        let mut med_wb = Workbook::new_blank();
        med_wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(1.0),
                formula: None,
            },
        );
        sheetcore::xlsx::save_atomic(&med_path, &med_wb).unwrap();
        let media_18mb: Vec<(String, Vec<u8>)> = (0..9u64)
            .map(|i| (format!("xl/media/fb_{i}.png"), make_random_blob(2 * 1024 * 1024, 0x900 + i)))
            .collect();
        sheetcore::patch::append_entries(&med_path, &media_18mb).unwrap();
        assert!(
            std::fs::metadata(&med_path).unwrap().len() > 16 * 1024 * 1024
        );

        med_wb = sheetcore::xlsx::load(&med_path).unwrap();
        med_wb.sheets[0].set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(2.0),
                formula: None,
            },
        );
        med_wb.dirty = true;
        let mut med_tasks = DocumentTasks::default();
        med_tasks.history_root = Some(versions_root.clone());
        med_tasks.automatic_history_save = false;
        med_tasks.save_backup_prefs = Some(SaveBackupPrefs {
            local_history: true,
            backup_enabled: false,
            backup_on_save: false,
        });
        med_tasks.start_save(&mut med_wb, med_path.clone());
        wait_one_save(&mut med_tasks, &mut med_wb);
        flush_async_legacy_timeline_for_test();

        let versions = sheetcore::backup::timeline::list(&versions_root, &med_path).unwrap();
        assert_eq!(
            versions.len(),
            2,
            "when BackupCenter is disabled, >16 MiB manual save must still capture pre-save and async post-save CLNHIST2 versions"
        );
        let restored_post = env.path("restored_post_18mb.xlsx");
        versions[0].export_new(&restored_post).unwrap();
        assert_eq!(
            sheetcore::xlsx::load(&restored_post)
                .unwrap()
                .sheets[0]
                .value(0, 0),
            sheetcore::Value::Number(2.0)
        );
    }
}

#[cfg(test)]
#[test]
fn whitespace_env_detection_and_cache_on_first_save_and_save_as() {
    use sheetcore::{Cell, Value, Workbook};
    let env = crate::test_env::TestEnv::new("env-call-path");
    env.sc("SC_AUTO_SHARE", "0");
    for (i, gap) in ["", " ", "  ", "\t", "　"].into_iter().enumerate() {
        let f = format!("=CELL{gap}(\"filename\",B1)");
        assert!(formula_mentions_env(&f), "{gap:?}");
        let info = format!("=InFo{gap}(\"directory\")");
        assert!(formula_mentions_env(&info));
        let mut named = Workbook::new_blank();
        named.names.push(("InfoHere".into(), None, info.into()));
        assert!(workbook_has_env_formula(&named));
        let shared: std::sync::Arc<str> = f.into();
        let mut w = Workbook::new_blank();
        let mut tasks = DocumentTasks::default();
        for r in 0..3 {
            w.sheets[0].set(
                r,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some(shared.clone()),
                },
            );
        }
        sheetcore::formula::recalc_all_force(&mut w);
        for j in 0..2 {
            let filename = format!("current-{i}-{j}.xlsx");
            let path = env.path(&filename);
            tasks.start_save(&mut w, path.clone());
            let now = std::time::Instant::now();
            let (actual, adopted) = loop {
                if let Some(result) = tasks.poll_save(&mut w) {
                    break result.unwrap();
                }
                assert!(now.elapsed().as_secs() < 30);
                std::thread::sleep(std::time::Duration::from_millis(3));
            };
            assert_eq!(actual, path);
            assert!(adopted);
            let disk = sheetcore::xlsx::load(&path).unwrap();
            for wb in [&w, &disk] {
                for r in 0..3 {
                    let value = wb.sheet(0).value(r, 0);
                    assert!(wb.sheet(0).formula_of(r, 0).is_some());
                    assert!(
                        matches!(&value, Value::Text(s) if s.contains(&filename)),
                        "{gap:?} {value:?}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod m5p2c_o_xls_retry;
