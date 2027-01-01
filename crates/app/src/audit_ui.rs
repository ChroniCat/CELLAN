//! 防篡改审计记录的文档生命周期、协作归属追踪与完整 UI 面板。
//!
//! 包含：
//! - `DocAuditState`：随文档标签页停放/切换的单文档审计上下文（CoW 基线、核验结果、多作者归属、协作联署）
//! - 启用审计确认弹窗、状态栏核验徽章、Backstage 审计卡片、「不可篡改审计记录」主面板
//! - 单元格右键「查看修改溯源 (Blame)」弹窗
//! - 「导出干净副本 (.xlsx)」、「导出审计 CSV」、「导出/验证冷归档包 (.cellan-audit)」

use crate::audit_store::{self, AuthorTrustBadge};
use crate::document_tasks::{AuditSaveContext, DocumentTasks};
use crate::{egui, net, ui_icons, ui_kit, NoticeAction, NoticeBanner, NoticeLevel, SheetApp};
use eframe::egui::{Color32, RichText};
use sheetcore::audit::{
    AuditAuthor, AuditColdArchive, AuditIssueKind, AuditLog, AuditSeverity, AuditSnap,
    AuditVerification, ColdArchiveVerifyResult, PeerAttestationInput,
};
use sheetcore::audit_ops::AxisStep;
use sheetcore::model::Workbook;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::audit_view::{self, AuditTimeRange};

/// 未落盘的样式/保护/恢复缺口等批量摘要事件（带单调序号、工作表稳定 ID 与可选撤销 ID，确保保存并发安全、重命名不串表且支持 Ctrl+Z 还原）
#[derive(Clone)]
pub(crate) struct PendingBulkOp {
    pub seq: u64,
    pub undo_id: Option<u64>,
    pub sheet_id: Option<u64>,
    pub sheet_name: String,
    pub author: AuditAuthor,
    pub kind: String,
    pub summary: String,
}

fn resolve_bulk_op_sheet_name(wb: &Workbook, b: &PendingBulkOp) -> String {
    if let Some(id) = b.sheet_id {
        if let Some(sh) = wb.sheets.iter().find(|sh| sh.identity == id) {
            return sh.name.clone();
        }
        // Original sheet was deleted; if a newly created sheet now reuses the same name,
        // disambiguate so `assemble_bulk_ops` never attributes old ops to the new sheet.
        if wb.sheets.iter().any(|sh| sh.name == b.sheet_name) {
            return format!("{} (已删除)", b.sheet_name);
        }
    }
    b.sheet_name.clone()
}

/// 尚未随提交签入的一步操作。`step.structural_before` 在保存时按 `seq` 计算。
#[derive(Clone)]
pub(crate) struct PendingStep {
    pub seq: u64,
    pub undo_id: Option<u64>,
    pub sheet_id: u64,
    /// 已被撤销抵消（含撤销动作本身）：照常记录，但不单独促成一次提交
    pub cancelled: bool,
    /// 对应的编辑记录（绝对序号，首尾），供面板提供「撤回」
    pub revisions: Option<(usize, usize)>,
    // Stable if the background open worker prepends persisted rows.
    revision_key: Option<sheetcore::revision::RevisionKey>,
    pub step: sheetcore::audit_ops::OpStep,
}

/// 撤销栈条目里没有、由专门入口补充的步骤信息（整行整列格式的范围、插删行列的说明）。
#[derive(Clone)]
pub(crate) struct StepHint {
    undo_id: u64,
    area: Option<(u32, u32, u32, u32)>,
    cells: u64,
    detail: String,
}

#[inline]
fn normalize_dirty_author<'a>(au: &'a AuditAuthor, committer: &'a AuditAuthor) -> &'a AuditAuthor {
    if au.pubkey_hex.is_empty() && au.display_name == committer.display_name {
        committer
    } else {
        au
    }
}

static NEXT_DIRTY_CELL_AUTHORS_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

#[inline]
fn next_dirty_cell_authors_id() -> u64 {
    NEXT_DIRTY_CELL_AUTHORS_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

const LARGE_DIRTY_CELL_AUTHORS_DISPOSAL_LEN: usize = 4_096;
const MAX_UI_DIRTY_CELL_AUTHORS_RETAIN: usize = 8_192;

#[cfg(test)]
pub(crate) static DISPOSED_DIRTY_CELL_AUTHORS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[inline]
fn drop_dirty_cell_authors_arc(old: Arc<DirtyCellAuthors>) {
    if old.has_large_payload() {
        #[cfg(test)]
        DISPOSED_DIRTY_CELL_AUTHORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        crate::recalc_sched::dispose_large_value(old);
    }
}

fn drop_pending_structural_op_authors(op: PendingStructuralOp) {
    if let Some(prev) = op.prev_dirty_cell_authors {
        drop_dirty_cell_authors_arc(prev);
    }
}

fn clear_pending_structural_ops(ops: &mut Vec<PendingStructuralOp>) {
    for op in ops.drain(..) {
        drop_pending_structural_op_authors(op);
    }
}

fn retain_pending_structural_ops(
    ops: &mut Vec<PendingStructuralOp>,
    mut keep: impl FnMut(&PendingStructuralOp) -> bool,
) {
    let mut kept = Vec::with_capacity(ops.len());
    for op in ops.drain(..) {
        if keep(&op) {
            kept.push(op);
        } else {
            drop_pending_structural_op_authors(op);
        }
    }
    *ops = kept;
}

/// 紧凑的未落盘单元格作者归属表：
/// - `authors` 以 `Arc<Vec<AuditAuthor>>` 驻留去重作者字典，避免批量编辑按格复制 4 个堆 `String`；
/// - `author_counts` 记录每个槽位当前引用的脏格数，使 `has_other_authors` 与访客联署筛选始终为 O(作者数)；
/// - `cells` 仅存 `(sheet_identity, row, col) -> u16` 紧凑索引，保存派发时通过 `Arc::clone` 零拷贝传给后台线程；
/// - 当后台保存持有强引用（`Arc::strong_count > 1`）期间发生并发单元格编辑时，通过 `fork_or_mut` O(1)
///   冻结旧层为 `base` 并在新顶层记录并发编辑，保存完成时按 `id` O(1) 剥离并后台释放已提交旧层，
///   消除 UI 线程 O(200k) HashMap 深拷贝与 `retain` 扫描。
#[derive(Clone, Debug)]
pub(crate) struct DirtyCellAuthors {
    id: u64,
    authors: Arc<Vec<AuditAuthor>>,
    author_counts: Vec<usize>,
    cells: HashMap<(u64, u32, u32), u16>,
    base: Option<Arc<DirtyCellAuthors>>,
    /// 已把 `id` 交给在途保存或验签。此后的登记必须换用新的 `id`，否则回执会连同新改动一起清掉。
    handed_out: std::sync::OnceLock<()>,
}

impl Default for DirtyCellAuthors {
    fn default() -> Self {
        Self {
            id: next_dirty_cell_authors_id(),
            authors: Arc::new(Vec::new()),
            author_counts: Vec::new(),
            cells: HashMap::new(),
            base: None,
            handed_out: std::sync::OnceLock::new(),
        }
    }
}

impl DirtyCellAuthors {
    #[inline]
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// 取快照编号并封存当前层。空表以及后台提前释放引用时，后续登记同样落到新的编号上。
    pub(crate) fn hand_out(&self) -> u64 {
        let _ = self.handed_out.set(());
        self.id
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.cells.is_empty() && self.base.as_ref().is_none_or(|b| b.is_empty())
    }

    #[inline]
    fn total_entries_upper_bound(&self) -> usize {
        self.cells.len().saturating_add(
            self.base
                .as_ref()
                .map_or(0, |b| b.total_entries_upper_bound()),
        )
    }

    #[inline]
    fn has_large_payload(&self) -> bool {
        self.cells.len() >= LARGE_DIRTY_CELL_AUTHORS_DISPOSAL_LEN
            || self.base.as_ref().is_some_and(|b| b.has_large_payload())
    }

    fn has_base_id(&self, target_id: u64) -> bool {
        self.base
            .as_ref()
            .is_some_and(|b| b.id == target_id || b.has_base_id(target_id))
    }

    fn detach_base_matching(&mut self, target_id: u64) {
        if let Some(base) = self.base.as_mut() {
            if base.id == target_id {
                if let Some(old_base) = self.base.take() {
                    drop_dirty_cell_authors_arc(old_base);
                }
            } else if base.has_base_id(target_id) {
                Arc::make_mut(base).detach_base_matching(target_id);
            }
        }
    }

    /// Mutate in-place when uniquely owned (`Arc::strong_count == 1`), or O(1)-fork a fresh
    /// overlay layer backed by `base` when a background save or undo snapshot shares the `Arc`.
    pub(crate) fn fork_or_mut(slot: &mut Arc<Self>) -> &mut Self {
        let handed_out = slot.handed_out.get().is_some();
        if handed_out && slot.is_empty() {
            *slot = Arc::new(Self::default());
        } else if (handed_out || Arc::strong_count(slot) > 1) && !slot.is_empty() {
            // Always wrap `slot` itself (even when `slot.cells.is_empty() && slot.base.is_some()`)
            // so `slot.id` stays in the overlay chain and `detach_committed_snapshot(slot, id)`
            // always finds and drops the exact committed snapshot on save completion.
            let frozen_base = Some(Arc::clone(slot));
            *slot = Arc::new(Self {
                id: next_dirty_cell_authors_id(),
                authors: Arc::new(Vec::new()),
                author_counts: Vec::new(),
                cells: HashMap::new(),
                base: frozen_base,
                handed_out: std::sync::OnceLock::new(),
            });
        }
        Arc::make_mut(slot)
    }

    /// Detach a committed snapshot (`id == committed_id`) in O(1) and offload large disposal
    /// off the UI thread. Returns `true` when the entire `slot` matched `committed_id` and was
    /// cleared cleanly (zero concurrent cell edits while the save was in flight).
    pub(crate) fn detach_committed_snapshot(slot: &mut Arc<Self>, committed_id: u64) -> bool {
        if slot.id == committed_id {
            let old = std::mem::replace(slot, Arc::new(Self::default()));
            drop_dirty_cell_authors_arc(old);
            return true;
        }
        if slot.has_base_id(committed_id) {
            Arc::make_mut(slot).detach_base_matching(committed_id);
        }
        false
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn len(&self) -> usize {
        if self.base.is_none() {
            return self.cells.len();
        }
        let mut keys = std::collections::HashSet::with_capacity(self.total_entries_upper_bound());
        let mut cur = Some(self);
        while let Some(layer) = cur {
            keys.extend(layer.cells.keys().copied());
            cur = layer.base.as_deref();
        }
        keys.len()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn top_layer_len(&self) -> usize {
        self.cells.len()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn has_base(&self) -> bool {
        self.base.is_some()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn author_palette_len(&self) -> usize {
        self.authors.len()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn get(&self, coord: &(u64, u32, u32)) -> Option<&AuditAuthor> {
        if let Some(&idx) = self.cells.get(coord) {
            return self.authors.get(idx as usize);
        }
        self.base.as_deref()?.get(coord)
    }

    #[inline]
    pub(crate) fn reserve(&mut self, additional: usize) {
        self.cells.reserve(additional);
    }

    pub(crate) fn intern_author(&mut self, author: &AuditAuthor) -> u16 {
        if let Some(pos) = self.authors.iter().position(|a| a == author) {
            return pos as u16;
        }
        if self.authors.len() <= u16::MAX as usize {
            let idx = self.authors.len() as u16;
            Arc::make_mut(&mut self.authors).push(author.clone());
            self.author_counts.push(0);
            idx
        } else {
            // 极端兜底（超过 65,536 个不同作者）以维持 u16 索引与计数数组长度一致
            u16::MAX
        }
    }

    #[inline]
    pub(crate) fn insert_idx(&mut self, coord: (u64, u32, u32), idx: u16) {
        debug_assert!((idx as usize) < self.author_counts.len());
        if let Some(old_idx) = self.cells.insert(coord, idx) {
            if old_idx != idx {
                if let Some(c) = self.author_counts.get_mut(old_idx as usize) {
                    *c = c.saturating_sub(1);
                }
                if let Some(c) = self.author_counts.get_mut(idx as usize) {
                    *c += 1;
                }
            }
        } else if let Some(c) = self.author_counts.get_mut(idx as usize) {
            *c += 1;
        }
    }

    #[cfg(test)]
    pub(crate) fn insert(&mut self, coord: (u64, u32, u32), author: &AuditAuthor) {
        let idx = self.intern_author(author);
        self.insert_idx(coord, idx);
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&(u64, u32, u32)) -> bool) {
        self.retain_inner(&mut keep);
    }

    fn retain_inner(&mut self, keep: &mut impl FnMut(&(u64, u32, u32)) -> bool) {
        if let Some(base) = self.base.as_mut() {
            Arc::make_mut(base).retain_inner(keep);
            if base.is_empty() {
                if let Some(old_base) = self.base.take() {
                    drop_dirty_cell_authors_arc(old_base);
                }
            }
        }
        let counts = &mut self.author_counts;
        self.cells.retain(|coord, idx| {
            if keep(coord) {
                true
            } else {
                if let Some(c) = counts.get_mut(*idx as usize) {
                    *c = c.saturating_sub(1);
                }
                false
            }
        });
        if self.cells.is_empty() {
            self.authors = Arc::new(Vec::new());
            self.author_counts.clear();
        }
    }

    pub(crate) fn has_other_authors(&self, committer: &AuditAuthor) -> bool {
        let top_has = self
            .authors
            .iter()
            .zip(self.author_counts.iter())
            .any(|(au, &count)| {
                if count == 0 {
                    return false;
                }
                let norm = normalize_dirty_author(au, committer);
                !norm.pubkey_hex.eq_ignore_ascii_case(&committer.pubkey_hex)
            });
        top_has
            || self
                .base
                .as_deref()
                .is_some_and(|b| b.has_other_authors(committer))
    }

    fn fill_non_committer_map(
        &self,
        committer: &AuditAuthor,
        out: &mut HashMap<(u64, u32, u32), AuditAuthor>,
    ) {
        if let Some(base) = self.base.as_deref() {
            base.fill_non_committer_map(committer, out);
        }
        if self.cells.is_empty() {
            return;
        }
        let mut non_committer_slots: Vec<Option<&AuditAuthor>> =
            Vec::with_capacity(self.authors.len());
        let mut needed = 0usize;
        for (au, &count) in self.authors.iter().zip(self.author_counts.iter()) {
            if count > 0 {
                let norm = normalize_dirty_author(au, committer);
                if norm != committer {
                    non_committer_slots.push(Some(norm));
                    needed += count;
                    continue;
                }
            }
            non_committer_slots.push(None);
        }
        if needed == 0 && out.is_empty() {
            return;
        }
        out.reserve(needed);
        for (&coord, &idx) in &self.cells {
            match non_committer_slots.get(idx as usize).copied().flatten() {
                Some(au) => {
                    out.insert(coord, au.clone());
                }
                None => {
                    out.remove(&coord);
                }
            }
        }
    }

    /// 将与 `committer` 不同的条目展开为 `sheetcore::audit` 所需的 `HashMap`（在后台保存线程调用）。
    /// `sheetcore::audit::append_commit_from_diff_with_state_hash` 对未出现在映射中的单元格默认归属
    /// `committer` 并走指针相等 O(1) 快路径，因此单人编辑（即使 200k 格）直接返回空 `HashMap`，零堆分配。
    pub(crate) fn materialize_non_committer_map(
        &self,
        committer: &AuditAuthor,
    ) -> HashMap<(u64, u32, u32), AuditAuthor> {
        if self.is_empty() {
            return HashMap::new();
        }
        if self.base.is_none() {
            let mut non_committer_slots: Vec<Option<&AuditAuthor>> =
                Vec::with_capacity(self.authors.len());
            let mut needed = 0usize;
            for (au, &count) in self.authors.iter().zip(self.author_counts.iter()) {
                if count > 0 {
                    let norm = normalize_dirty_author(au, committer);
                    if norm != committer {
                        non_committer_slots.push(Some(norm));
                        needed += count;
                        continue;
                    }
                }
                non_committer_slots.push(None);
            }
            if needed == 0 {
                return HashMap::new();
            }
            let mut out = HashMap::with_capacity(needed);
            for (&coord, &idx) in &self.cells {
                if let Some(Some(au)) = non_committer_slots.get(idx as usize) {
                    out.insert(coord, (*au).clone());
                }
            }
            return out;
        }
        let mut out = HashMap::new();
        self.fill_non_committer_map(committer, &mut out);
        out
    }

    pub(crate) fn any_affected_by_structural(
        &self,
        sheet_id: u64,
        op: &AxisStep,
    ) -> bool {
        let top = self.cells.keys().any(|&(sid, r, c)| {
            sid == sheet_id && op.map(r, c) != Some((r, c))
        });
        top || self
            .base
            .as_deref()
            .is_some_and(|b| b.any_affected_by_structural(sheet_id, op))
    }

    pub(crate) fn shifted_structural(
        &self,
        sheet_id: u64,
        op: &AxisStep,
    ) -> Self {
        let shifted_base = self
            .base
            .as_ref()
            .map(|b| Self::shifted_structural_arc(b, sheet_id, op))
            .filter(|b| !b.is_empty());
        let mut cells = HashMap::with_capacity(self.cells.len());
        let mut author_counts = vec![0usize; self.authors.len()];
        for (&(sid, r, c), &idx) in &self.cells {
            if sid == sheet_id {
                if let Some((nr, nc)) = op.map(r, c) {
                    cells.insert((sid, nr, nc), idx);
                    if let Some(cnt) = author_counts.get_mut(idx as usize) {
                        *cnt += 1;
                    }
                }
            } else {
                cells.insert((sid, r, c), idx);
                if let Some(cnt) = author_counts.get_mut(idx as usize) {
                    *cnt += 1;
                }
            }
        }
        if cells.is_empty() && shifted_base.is_none() {
            Self::default()
        } else if cells.is_empty() {
            Self {
                id: next_dirty_cell_authors_id(),
                authors: Arc::new(Vec::new()),
                author_counts: Vec::new(),
                cells,
                base: shifted_base,
                handed_out: std::sync::OnceLock::new(),
            }
        } else {
            Self {
                id: next_dirty_cell_authors_id(),
                authors: Arc::clone(&self.authors),
                author_counts,
                cells,
                base: shifted_base,
                handed_out: std::sync::OnceLock::new(),
            }
        }
    }

    pub(crate) fn shift_structural_in_place(
        &mut self,
        sheet_id: u64,
        op: &AxisStep,
    ) {
        self.id = next_dirty_cell_authors_id();
        self.handed_out = std::sync::OnceLock::new();
        if let Some(base) = self.base.take() {
            let shifted = Self::shifted_structural_arc(&base, sheet_id, op);
            drop_dirty_cell_authors_arc(base);
            if !shifted.is_empty() {
                self.base = Some(shifted);
            }
        }
        let old_cells = std::mem::take(&mut self.cells);
        let mut cells = HashMap::with_capacity(old_cells.len());
        self.author_counts.fill(0);
        for ((sid, r, c), idx) in old_cells {
            if sid == sheet_id {
                if let Some((nr, nc)) = op.map(r, c) {
                    cells.insert((sid, nr, nc), idx);
                    if let Some(cnt) = self.author_counts.get_mut(idx as usize) {
                        *cnt += 1;
                    }
                }
            } else {
                cells.insert((sid, r, c), idx);
                if let Some(cnt) = self.author_counts.get_mut(idx as usize) {
                    *cnt += 1;
                }
            }
        }
        if cells.is_empty() {
            self.authors = Arc::new(Vec::new());
            self.author_counts.clear();
        } else {
            self.cells = cells;
        }
    }

    pub(crate) fn shifted_structural_arc(
        this: &Arc<Self>,
        sheet_id: u64,
        op: &AxisStep,
    ) -> Arc<Self> {
        if this.is_empty() || !this.any_affected_by_structural(sheet_id, op) {
            Arc::clone(this)
        } else {
            Arc::new(this.shifted_structural(sheet_id, op))
        }
    }

    /// Returns `true` if any entry in this overlay chain lies inside the deleted row/col band of `op`.
    pub(crate) fn any_in_deleted_band(
        &self,
        sheet_id: u64,
        op: &AxisStep,
    ) -> bool {
        let top = self.cells.keys().any(|&(sid, r, c)| sid == sheet_id && op.deletes(r, c));
        top || self
            .base
            .as_deref()
            .is_some_and(|b| b.any_in_deleted_band(sheet_id, op))
    }

    /// Restore ONLY cell attributions from `prev` that fell inside the deleted row/col band
    /// of `op`, preserving all newer remote/local edits outside that band.
    pub(crate) fn restore_deleted_band_from(
        &mut self,
        prev: &Self,
        sheet_id: u64,
        op: &AxisStep,
    ) {
        if let Some(base) = prev.base.as_deref() {
            self.restore_deleted_band_from(base, sheet_id, op);
        }
        if prev.cells.is_empty() {
            return;
        }
        let mut slot_remap: Vec<Option<u16>> = vec![None; prev.authors.len()];
        for (&(sid, r, c), &old_idx) in &prev.cells {
            if sid != sheet_id {
                continue;
            }
            if !op.deletes(r, c) {
                continue;
            }
            let Some(author) = prev.authors.get(old_idx as usize) else {
                continue;
            };
            let new_idx = if let Some(mapped) = slot_remap.get(old_idx as usize).copied().flatten() {
                mapped
            } else {
                let idx = self.intern_author(author);
                if let Some(slot) = slot_remap.get_mut(old_idx as usize) {
                    *slot = Some(idx);
                }
                idx
            };
            self.insert_idx((sid, r, c), new_idx);
        }
    }
}

/// 未落盘的插删行列结构操作（不直接改写内存 `wb.audit.log.blame`，仅在落盘签名时提交；支持 Ctrl+Z/Ctrl+Y 精确回滚）
#[derive(Clone)]
pub(crate) struct PendingStructuralOp {
    pub seq: u64,
    pub undo_id: Option<u64>,
    pub sheet_id: u64,
    pub sheet_name: String,
    pub author: AuditAuthor,
    pub op: AxisStep,
    pub prev_dirty_cell_authors: Option<Arc<DirtyCellAuthors>>,
    /// 撤销一次已落盘的插删时登记的反操作
    pub reverses_saved: bool,
    /// 从待提交列表撤出时的事件序号，用于判断撤销是否发生在保存飞行期间
    pub undone_seq: u64,
}

impl PendingStructuralOp {
    fn without_authors(&self) -> Self {
        Self { author: self.author.clone(), sheet_name: self.sheet_name.clone(), op: self.op.clone(), prev_dirty_cell_authors: None, ..*self }
    }
}

/// 统一审计面板缓存键（用于零分配判断是否需重建 `all_rows` 与 `user_counts`）
#[derive(Clone, Debug, PartialEq, Eq)]
struct AuditRowsCacheKey {
    lang: crate::i18n::AppLang,
    doc_uid: u64,
    doc_gen: u64,
    wb_epoch: u64,
    rev_len: usize,
    rev_count_at_last_save: usize,
    archives_version: u64,
    view_sig: (bool, usize, u64, u64),
    rev_first_ts: Option<u64>,
    rev_last_sig: Option<(u64, usize, usize, usize, usize, bool)>,
    log_sig: Option<(String, usize, Option<u64>, String, bool, usize)>,
    auto_enable_active: bool,
    path: Option<PathBuf>,
}

impl AuditRowsCacheKey {
    #[allow(clippy::too_many_arguments)]
    fn matches(
        &self,
        doc_uid: u64,
        doc_gen: u64,
        wb_epoch: u64,
        rev_len: usize,
        rev_count_at_last_save: usize,
        archives_version: u64,
        view_sig: (bool, usize, u64, u64),
        rev_first_ts: Option<u64>,
        rev_last_sig: Option<(u64, usize, usize, usize, usize, bool)>,
        log: Option<&AuditLog>,
        auto_enable_active: bool,
        path: Option<&Path>,
    ) -> bool {
        if self.lang != crate::i18n::current_lang()
            || self.doc_uid != doc_uid
            || self.doc_gen != doc_gen
            || self.wb_epoch != wb_epoch
            || self.rev_len != rev_len
            || self.rev_count_at_last_save != rev_count_at_last_save
            || self.archives_version != archives_version
            || self.view_sig != view_sig
            || self.rev_first_ts != rev_first_ts
            || self.rev_last_sig != rev_last_sig
            || self.auto_enable_active != auto_enable_active
            || self.path.as_deref() != path
        {
            return false;
        }
        match (&self.log_sig, log) {
            (None, None) => true,
            (Some((doc_id, commits_len, head_seq, head_hash, strict, authors_len)), Some(l)) => {
                *commits_len == l.commits.len()
                    && *strict == l.is_strict_tamper_alert()
                    && *authors_len == l.author_dict.len()
                    && *head_seq == l.commits.last().map(|c| c.seq)
                    && doc_id.as_str() == l.doc_id.as_str()
                    && head_hash.as_str()
                        == l.commits
                            .last()
                            .map(|c| c.commit_hash.as_str())
                            .unwrap_or("")
            }
            _ => false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn from_state(
        doc_uid: u64,
        doc_gen: u64,
        wb_epoch: u64,
        rev_len: usize,
        rev_count_at_last_save: usize,
        archives_version: u64,
        view_sig: (bool, usize, u64, u64),
        rev_first_ts: Option<u64>,
        rev_last_sig: Option<(u64, usize, usize, usize, usize, bool)>,
        log: Option<&AuditLog>,
        auto_enable_active: bool,
        path: Option<&Path>,
    ) -> Self {
        Self {
            lang: crate::i18n::current_lang(),
            doc_uid,
            doc_gen,
            wb_epoch,
            rev_len,
            rev_count_at_last_save,
            archives_version,
            view_sig,
            rev_first_ts,
            rev_last_sig,
            log_sig: log.map(|l| {
                (
                    l.doc_id.clone(),
                    l.commits.len(),
                    l.commits.last().map(|c| c.seq),
                    l.commits
                        .last()
                        .map(|c| c.commit_hash.clone())
                        .unwrap_or_default(),
                    l.is_strict_tamper_alert(),
                    l.author_dict.len(),
                )
            }),
            auto_enable_active,
            path: path.map(Path::to_path_buf),
        }
    }
}

/// 统一审计面板的缓存数据（`Arc` 共享使 `DocAuditState::clone` 与每帧命中均 O(1) 零拷贝）
#[derive(Clone, Default)]
pub(crate) struct UnifiedAuditPanelCache {
    rows_key: Option<AuditRowsCacheKey>,
    rows_version: u64,
    all_rows: Arc<Vec<UnifiedAuditRow>>,
    user_counts: Arc<Vec<(String, usize)>>,
    sheet_counts: Arc<Vec<(String, usize)>>,
    action_counts: Arc<Vec<(String, usize)>>,
    children: Option<(crate::audit_view::OpRef, Arc<Vec<UnifiedAuditRow>>)>,
    filter_view: (u64, String, String),
    filter_valid: bool,
    filter_rows_version: u64,
    filter_who: String,
    filter_kw: String,
    filtered_indices: Arc<Vec<usize>>,
    pub(crate) rows_builds: u64,
    pub(crate) filter_builds: u64,
    pub(crate) last_visible_rows: usize,
}

const AUDIT_SYNC_VERIFY_IDLE_TTL: std::time::Duration = std::time::Duration::from_secs(10);

/// Process-wide serialization gate around heavy full-workbook `AuditSync` verification so
/// multiple open shared tabs autosaving together never stampede 8-core `workbook_state_hash`.
static AUDIT_SYNC_VERIFY_GATE: std::sync::LazyLock<std::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(()));

fn set_audit_worker_below_normal_priority() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

#[inline]
fn audit_payload_digest(payload_b64: &str) -> [u8; 32] {
    use sha2::Digest as _;
    sha2::Sha256::digest(payload_b64.as_bytes()).into()
}

/// Keep the room header and body together through coalescing and background verification.
#[derive(Clone, Debug)]
pub(crate) struct AuditPayload {
    encoded: String,
    expected: Option<(String, u64)>,
}

impl AuditPayload {
    pub(crate) fn from_room(doc_id: String, head_seq: u64, encoded: String) -> Self {
        Self {
            encoded,
            expected: Some((doc_id, head_seq)),
        }
    }

    fn can_apply(header: &(String, u64), current: Option<&AuditLog>) -> bool {
        let (id, seq) = header;
        !id.is_empty() && *seq > 0
            && current.is_none_or(|log| log.doc_id == *id && log.head_seq() <= *seq)
    }

    fn matches(&self, wb: &Workbook, decoded: Option<&AuditLog>) -> bool {
        let Some(header @ (doc_id, head_seq)) = &self.expected else { return true };
        Self::can_apply(header, wb.audit.log.as_deref())
            && decoded.is_none_or(|log| log.doc_id == *doc_id && log.head_seq() == *head_seq)
    }
}

impl From<String> for AuditPayload {
    fn from(encoded: String) -> Self {
        Self { encoded, expected: None }
    }
}

impl From<&String> for AuditPayload {
    fn from(encoded: &String) -> Self {
        Self::from(encoded.clone())
    }
}

#[derive(Clone, Debug)]
struct PendingAuditSync {
    payload: AuditPayload,
    payload_digest: [u8; 32],
    my_pk: Option<String>,
}

#[derive(Clone, Debug)]
struct InFlightAuditSyncMeta {
    expected: Option<(String, u64)>,
    doc_uid: u64,
    doc_gen: u64,
    cell_authors_id: u64,
    payload_digest: [u8; 32],
}

struct AuditSyncVerifyJob {
    doc_uid: u64,
    doc_gen: u64,
    event_seq: u64,
    dispatch_gen: u64,
    payload: AuditPayload,
    wb_snap: Workbook,
    path: Option<PathBuf>,
    my_pk: Option<String>,
    tx: std::sync::mpsc::Sender<crate::document_tasks::AuditSyncAsyncResult>,
    wake: Option<egui::Context>,
}

#[derive(Default)]
struct AuditSyncVerifyWorkerState {
    job: Option<AuditSyncVerifyJob>,
    enqueued: bool,
    worker_armed: bool,
    stopped: bool,
    latest_dispatch_gen: u64,
    #[cfg(test)]
    in_flight: usize,
    #[cfg(test)]
    max_in_flight: usize,
    #[cfg(test)]
    executed_runs: usize,
    #[cfg(test)]
    worker_spawns: usize,
    #[cfg(test)]
    before_verify_hook: Option<Arc<dyn Fn(u64) + Send + Sync>>,
}

type AuditSyncVerifySlot = Arc<(std::sync::Mutex<AuditSyncVerifyWorkerState>, std::sync::Condvar)>;

#[derive(Default)]
struct SharedAuditVerifyQueue {
    queue: std::collections::VecDeque<AuditSyncVerifySlot>,
    worker_armed: bool,
    #[cfg(test)]
    global_worker_spawns: usize,
    #[cfg(test)]
    completed_jobs_collected: usize,
}

/// Process-wide single coalescing worker for all guest `AuditSync` verifications across all
/// open tabs and rooms (replacing per-document OS threads that all serialized behind
/// `AUDIT_SYNC_VERIFY_GATE` anyway), calling `collect_current_thread_heap()` after every job
/// so mimalloc promptly returns committed pages to Windows.
static SHARED_AUDIT_VERIFY_WORKER: std::sync::LazyLock<(
    std::sync::Mutex<SharedAuditVerifyQueue>,
    std::sync::Condvar,
)> = std::sync::LazyLock::new(|| {
    (
        std::sync::Mutex::new(SharedAuditVerifyQueue::default()),
        std::sync::Condvar::new(),
    )
});

#[cfg(test)]
pub(crate) fn shared_audit_verify_stats() -> (usize, usize) {
    let (lock, _) = &*SHARED_AUDIT_VERIFY_WORKER;
    let g = lock.lock().unwrap_or_else(|e| e.into_inner());
    (g.global_worker_spawns, g.completed_jobs_collected)
}

fn enqueue_shared_audit_verify_slot(slot: AuditSyncVerifySlot) -> bool {
    let (shared_lock, shared_cvar) = &*SHARED_AUDIT_VERIFY_WORKER;
    let mut sg = shared_lock.lock().unwrap_or_else(|e| e.into_inner());
    sg.queue.push_back(slot);
    if sg.worker_armed {
        shared_cvar.notify_one();
        return true;
    }
    sg.worker_armed = true;
    #[cfg(test)]
    {
        sg.global_worker_spawns += 1;
    }
    let spawned = std::thread::Builder::new()
        .name("cellan-audit-verify".into())
        .spawn(move || {
            set_audit_worker_below_normal_priority();
            let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
            let (shared_lock, shared_cvar) = &*SHARED_AUDIT_VERIFY_WORKER;
            loop {
                let slot = {
                    let mut sg = shared_lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(next_slot) = sg.queue.pop_front() {
                            break next_slot;
                        }
                        let (sg2, wait_res) = shared_cvar
                            .wait_timeout(sg, AUDIT_SYNC_VERIFY_IDLE_TTL)
                            .unwrap_or_else(|e| e.into_inner());
                        sg = sg2;
                        if sg.queue.is_empty() && wait_res.timed_out() {
                            sg.worker_armed = false;
                            return;
                        }
                    }
                };
                run_audit_sync_verify_slot(&slot);
                // Purge committed mimalloc pages back to Windows after every verification job
                // (never wait for the 10s idle thread exit TTL).
                crate::recalc_sched::collect_current_thread_heap();
                #[cfg(test)]
                {
                    let mut sg = shared_lock.lock().unwrap_or_else(|e| e.into_inner());
                    sg.completed_jobs_collected += 1;
                }
            }
        });
    if spawned.is_err() {
        sg.worker_armed = false;
        sg.queue.pop_back();
        return false;
    }
    true
}

fn run_audit_sync_verify_slot(slot: &AuditSyncVerifySlot) {
    let (lock, _) = &**slot;
    let (job, cancelled_early) = {
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.enqueued = false;
        if g.stopped {
            if let Some(leftover) = g.job.take() {
                drop(g);
                crate::recalc_sched::drop_large_workbook_and_collect(leftover.wb_snap);
            }
            return;
        }
        let Some(job) = g.job.take() else {
            return;
        };
        #[cfg(test)]
        {
            g.in_flight += 1;
            if g.in_flight > g.max_in_flight {
                g.max_in_flight = g.in_flight;
            }
            g.executed_runs += 1;
        }
        let cancelled_early = g.latest_dispatch_gen != job.dispatch_gen;
        (job, cancelled_early)
    };

    #[cfg(test)]
    let hook = lock
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .before_verify_hook
        .clone();
    #[cfg(test)]
    if let Some(cb) = hook {
        cb(job.dispatch_gen);
    }

    let is_cancelled = || -> bool {
        let st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.stopped || st.latest_dispatch_gen != job.dispatch_gen
    };

    let AuditSyncVerifyJob {
        doc_uid,
        doc_gen,
        event_seq,
        dispatch_gen: _,
        payload,
        mut wb_snap,
        path,
        my_pk,
        tx,
        wake,
    } = job;

    if cancelled_early || is_cancelled() {
        crate::recalc_sched::drop_large_workbook_and_collect(wb_snap);
    } else if let Ok(log) = AuditLog::decode_base64(&payload.encoded)
        && payload.matches(&wb_snap, Some(&log))
    {
        let arc = log.into_shared();
        if is_cancelled() {
            crate::recalc_sched::drop_large_workbook_and_collect(wb_snap);
        } else {
            // Register with `parallel_budget` and hold `AUDIT_SYNC_VERIFY_GATE` while running
            // full-workbook hashing so frequent autosaves never starve UI frames.
            let _budget_job = sheetcore::parallel_budget::workbook_job();
            let _serial = AUDIT_SYNC_VERIFY_GATE
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if is_cancelled() {
                drop(_serial);
                drop(_budget_job);
                crate::recalc_sched::drop_large_workbook_and_collect(wb_snap);
            } else {
                let core_check = arc.verify_against_workbook(&wb_snap);
                let chain_ok = !core_check.issues.iter().any(|i| {
                    matches!(
                        i.kind,
                        sheetcore::audit::AuditIssueKind::BrokenHashChain
                            | sheetcore::audit::AuditIssueKind::InvalidCommitSignature
                            | sheetcore::audit::AuditIssueKind::InvalidRollupSignature
                    )
                });
                if !chain_ok {
                    drop(_serial);
                    drop(_budget_job);
                    if !is_cancelled() {
                        let _ = tx.send(crate::document_tasks::AuditSyncAsyncResult {
                            doc_uid,
                            doc_gen,
                            event_seq,
                            verified: None,
                        });
                    }
                    crate::recalc_sched::drop_large_workbook_and_collect(wb_snap);
                } else if is_cancelled() {
                    drop(_serial);
                    drop(_budget_job);
                    crate::recalc_sched::drop_large_workbook_and_collect(wb_snap);
                } else {
                    let state_matches = !core_check.has_external_gap()
                        && core_check.expected_state_hash.as_deref()
                            == Some(core_check.current_state_hash.as_str());
                    if state_matches {
                        arc.bind_workbook_sheets(&mut wb_snap);
                        wb_snap.audit.log = Some(arc.clone());
                        wb_snap.audit.stripped_marker = None;
                        wb_snap.audit.parse_error = None;
                        audit_store::record_verified_watermark(path.as_deref(), &arc);
                        let ver = audit_store::verify_workbook_full(
                            path.as_deref(),
                            &wb_snap,
                            my_pk.as_deref(),
                        );
                        drop(_serial);
                        drop(_budget_job);
                        if is_cancelled() {
                            crate::recalc_sched::drop_large_workbook_and_collect(wb_snap);
                        } else {
                            let baseline = into_audit_baseline_arc(wb_snap);
                            let _ = tx.send(crate::document_tasks::AuditSyncAsyncResult {
                                doc_uid,
                                doc_gen,
                                event_seq,
                                verified: Some((arc, ver, Some(baseline))),
                            });
                        }
                    } else {
                        // `wb_snap` already contains uncommitted concurrent edits whose state hash
                        // differs from `arc.head_state_hash()`. Record the verified chain watermark
                        // and deliver `arc`, but NEVER promote the dirty `wb_snap` into `baseline`
                        // or wipe pending attributions.
                        audit_store::record_verified_watermark(path.as_deref(), &arc);
                        drop(_serial);
                        drop(_budget_job);
                        crate::recalc_sched::drop_large_workbook_and_collect(wb_snap);
                        if !is_cancelled() {
                            let _ = tx.send(crate::document_tasks::AuditSyncAsyncResult {
                                doc_uid,
                                doc_gen,
                                event_seq,
                                verified: Some((arc, None, None)),
                            });
                        }
                    }
                }
            }
        }
    } else {
        crate::recalc_sched::drop_large_workbook_and_collect(wb_snap);
    }

    if let Some(ctx) = wake {
        ctx.request_repaint();
    }

    #[cfg(test)]
    {
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.in_flight = g.in_flight.saturating_sub(1);
    }
}

/// Bounded single-slot, shared-worker coalescing verifier for guest `AuditSync` payloads:
/// - At most 1 verification in flight per document, processed sequentially on ONE shared
///   process-wide `cellan-audit-verify` thread (cutting N-tab threads down to 1).
/// - Superseding `AuditSync` arrivals overwrite `pending` in O(1) without cloning `Workbook`,
///   decoding Base64, or spawning extra threads.
/// - Deferring `wb.clone()` until dispatch guarantees at most one cloned snapshot per document.
/// - Dropping `DocAuditState` on tab close/replace marks `stopped = true` so queued work is
///   discarded cleanly and never persists stale watermarks (M9).
pub(crate) struct AuditSyncVerifier {
    pending: Option<PendingAuditSync>,
    in_flight: Option<InFlightAuditSyncMeta>,
    last_verified: Option<(u64, [u8; 32])>,
    last_accepted_cell_authors_id: Option<u64>,
    next_dispatch_gen: u64,
    worker: AuditSyncVerifySlot,
    #[cfg(test)]
    wb_clones: usize,
    #[cfg(test)]
    coalesced_overwrites: usize,
    #[cfg(test)]
    stale_discards: usize,
}

impl Default for AuditSyncVerifier {
    fn default() -> Self {
        Self {
            pending: None,
            in_flight: None,
            last_verified: None,
            last_accepted_cell_authors_id: None,
            next_dispatch_gen: 0,
            worker: Arc::new((
                std::sync::Mutex::new(AuditSyncVerifyWorkerState::default()),
                std::sync::Condvar::new(),
            )),
            #[cfg(test)]
            wb_clones: 0,
            #[cfg(test)]
            coalesced_overwrites: 0,
            #[cfg(test)]
            stale_discards: 0,
        }
    }
}

impl Clone for AuditSyncVerifier {
    fn clone(&self) -> Self {
        // Never alias a live background verification worker across cloned `DocAuditState` snapshots.
        Self::default()
    }
}

impl Drop for AuditSyncVerifier {
    fn drop(&mut self) {
        self.stop_worker();
    }
}

impl AuditSyncVerifier {
    pub(crate) fn stop_worker(&mut self) {
        self.pending = None;
        self.in_flight = None;
        self.last_accepted_cell_authors_id = None;
        let (lock, _) = &*self.worker;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.stopped = true;
        g.enqueued = false;
        if let Some(job) = g.job.take() {
            crate::recalc_sched::dispose_large_value(job.wb_snap);
        }
    }

    #[inline]
    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    #[inline]
    pub(crate) fn is_already_verified(&self, doc_gen: u64, digest: [u8; 32]) -> bool {
        self.last_verified == Some((doc_gen, digest))
    }

    #[inline]
    pub(crate) fn is_in_flight_same(&self, doc_uid: u64, doc_gen: u64, digest: [u8; 32]) -> bool {
        self.in_flight.as_ref().is_some_and(|m| {
            m.doc_uid == doc_uid && m.doc_gen == doc_gen && m.payload_digest == digest
        })
    }

    #[inline]
    pub(crate) fn note_verified(&mut self, doc_gen: u64, digest: [u8; 32]) {
        self.last_verified = Some((doc_gen, digest));
    }

    pub(crate) fn queue_pending(
        &mut self,
        payload: AuditPayload,
        payload_digest: [u8; 32],
        my_pk: Option<String>,
    ) {
        // A reconnect snapshot can race a newer broadcast. Keep the highest
        // revision for the same document, even before its verification finishes.
        if let Some((id, seq)) = &payload.expected
            && [
                self.in_flight.as_ref().and_then(|m| m.expected.as_ref()),
                self.pending.as_ref().and_then(|p| p.payload.expected.as_ref()),
            ].into_iter().flatten().any(|(other, version)| other == id && version > seq)
        {
            return;
        }
        self.next_dispatch_gen = self.next_dispatch_gen.saturating_add(1);
        let latest = self.next_dispatch_gen;
        if self
            .pending
            .replace(PendingAuditSync {
                payload,
                payload_digest,
                my_pk,
            })
            .is_some()
        {
            #[cfg(test)]
            {
                self.coalesced_overwrites += 1;
            }
        }
        let (lock, _) = &*self.worker;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        g.latest_dispatch_gen = latest;
    }

    pub(crate) fn take_pending(&mut self) -> Option<(AuditPayload, [u8; 32], Option<String>)> {
        self.pending
            .take()
            .map(|p| (p.payload, p.payload_digest, p.my_pk))
    }

    /// Validates a completed async result from `tasks.audit_sync_rx`.
    /// Returns `Some(payload_digest)` only when the result belongs to the current document,
    /// matches our tracked in-flight dispatch, and has NOT been superseded by a newer pending payload.
    pub(crate) fn finish_in_flight(
        &mut self,
        res_doc_uid: u64,
        live_doc_uid: u64,
        current: Option<&AuditLog>,
    ) -> Option<[u8; 32]> {
        let meta = self.in_flight.take();
        self.last_accepted_cell_authors_id = None;
        if res_doc_uid != live_doc_uid || self.pending.is_some()
            || meta.as_ref().and_then(|m| m.expected.as_ref())
                .is_some_and(|header| !AuditPayload::can_apply(header, current))
        {
            #[cfg(test)]
            {
                self.stale_discards += 1;
            }
            return None;
        }
        match meta {
            Some(m) if m.doc_uid == live_doc_uid => {
                self.last_accepted_cell_authors_id = Some(m.cell_authors_id);
                Some(m.payload_digest)
            }
            _ => {
                #[cfg(test)]
                {
                    self.stale_discards += 1;
                }
                None
            }
        }
    }

    pub(crate) fn clear_in_flight(&mut self) {
        self.in_flight = None;
        self.last_accepted_cell_authors_id = None;
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn dispatch(
        &mut self,
        wb: &Workbook,
        doc_uid: u64,
        doc_gen: u64,
        event_seq: u64,
        cell_authors_id: u64,
        payload: impl Into<AuditPayload>,
        payload_digest: [u8; 32],
        my_pk: Option<String>,
        wake: Option<egui::Context>,
    ) -> Option<std::sync::mpsc::Receiver<crate::document_tasks::AuditSyncAsyncResult>> {
        self.next_dispatch_gen = self.next_dispatch_gen.saturating_add(1);
        let dispatch_gen = self.next_dispatch_gen;
        #[cfg(test)]
        {
            self.wb_clones += 1;
        }
        let wb_snap = wb.clone();
        let path = wb.path.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let payload = payload.into();
        let expected = payload.expected.clone();
        let job = AuditSyncVerifyJob {
            doc_uid,
            doc_gen,
            event_seq,
            dispatch_gen,
            payload,
            wb_snap,
            path,
            my_pk,
            tx,
            wake,
        };
        let need_enqueue = {
            let (lock, _) = &*self.worker;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            if g.stopped {
                crate::recalc_sched::dispose_large_value(job.wb_snap);
                return None;
            }
            g.latest_dispatch_gen = dispatch_gen;
            if let Some(old_job) = g.job.replace(job) {
                crate::recalc_sched::dispose_large_value(old_job.wb_snap);
            }
            if !g.worker_armed {
                g.worker_armed = true;
                #[cfg(test)]
                {
                    g.worker_spawns += 1;
                }
            }
            let was_enqueued = g.enqueued;
            g.enqueued = true;
            !was_enqueued
        };
        self.in_flight = Some(InFlightAuditSyncMeta {
            expected,
            doc_uid,
            doc_gen,
            cell_authors_id,
            payload_digest,
        });
        if need_enqueue && !enqueue_shared_audit_verify_slot(Arc::clone(&self.worker)) {
            let (lock, _) = &*self.worker;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.enqueued = false;
            g.worker_armed = false;
            if let Some(failed) = g.job.take() {
                crate::recalc_sched::dispose_large_value(failed.wb_snap);
            }
            self.in_flight = None;
            return None;
        }
        Some(rx)
    }
}

/// 本机归档明细的后台载入状态。`slot` 由载入线程写入，界面线程取走。
#[derive(Clone, Default)]
pub(crate) struct LocalArchives {
    key: Option<(String, u64)>,
    slot: Arc<std::sync::Mutex<Option<audit_store::LoadedArchives>>>,
    pub(crate) loaded: Arc<audit_store::LoadedArchives>,
    pub(crate) version: u64,
}

impl LocalArchives {
    /// 文件内有折叠锚点时按需载入对应归档；折叠点变化后自动重新载入。
    pub(crate) fn poll(&mut self, log: Option<&Arc<AuditLog>>, ctx: &egui::Context) {
        let key = log.and_then(|l| l.rollups.last().map(|r| (l.doc_id.clone(), r.to_seq)));
        if self.key != key {
            if self.key.as_ref().map(|k| &k.0) != key.as_ref().map(|k| &k.0)
                && !self.loaded.archives.is_empty()
            {
                self.loaded = Arc::default();
                self.version += 1;
            }
            self.slot = Arc::default();
            self.key = key;
            if self.key.is_some() && let Some(log) = log {
                let (log, slot, ctx) = (Arc::clone(log), Arc::clone(&self.slot), ctx.clone());
                let _ = std::thread::Builder::new()
                    .name("cellan-audit-archive".into())
                    .spawn(move || {
                        set_audit_worker_below_normal_priority();
                        let loaded = audit_store::load_archives(&log, true);
                        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(loaded);
                        ctx.request_repaint();
                    });
            }
        }
        let ready = self.slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(loaded) = ready {
            self.loaded = Arc::new(loaded);
            self.version += 1;
        }
    }
}

/// 单人编辑时逐格登记作者的上限。更大的批量改动按提交者归属，避免白占内存。
const SOLO_CELL_AUTHOR_LIMIT: usize = 10_000;

/// 单份文档标签页专属的审计运行态（与 `ParkedDoc` 一同停放/恢复）
#[derive(Clone, Default)]
pub(crate) struct DocAuditState {
    /// 上次已落盘（或打开时）的 CoW 工作簿基线，用于保存时 O(变化页数) 计算净差（`Arc` 共享消除保存派发时的整簿克隆）
    pub baseline: Option<Arc<Workbook>>,
    /// 最近一次完整核验结果（哈希链 + 签名 + 状态根 + 本机水印 + TOFU）
    pub verification: Option<AuditVerification>,
    /// 收到主持人的新签名链、但当时本机内容已有别的改动，基线没能跟上时的事件序号。
    pub(crate) unmatched_sync_seq: Option<u64>,
    /// 打开或恢复时若检测到绕过审计的外部修改/基线缺口，暂存当时观察到的正文哈希，下次合规保存永久写入链中
    pub pending_external_gap: Option<String>,
    /// 本轮未保存期间每个单元格的真实修改者归属：(sheet_identity, row, col) -> 驻留 AuditAuthor
    /// 使用 `Arc<DirtyCellAuthors>` 共享作者字典与紧凑 `u16` 索引表，消除批量编辑 `String` 膨胀与保存派发深拷贝。
    pub dirty_cell_authors: Arc<DirtyCellAuthors>,
    /// 本轮未保存期间每个合并区域的真实操作者归属：(sheet_identity, rect) -> (seq, AuditAuthor)
    pub dirty_merge_authors: HashMap<(u64, (u32, u32, u32, u32)), (u64, AuditAuthor)>,
    /// 本轮未保存期间的结构/样式/保护等摘要事件（带单调 seq 与可选 undo_id）
    pub dirty_bulk_ops: Vec<PendingBulkOp>,
    /// 被 Ctrl+Z 撤销的摘要事件（供 Ctrl+Y 重做恢复）
    pub redo_bulk_ops: Vec<PendingBulkOp>,
    /// 本轮未保存期间的插删行列结构操作（落盘前绝不直接改写 `wb.audit.log.blame`）
    pub pending_structural_ops: Vec<PendingStructuralOp>,
    /// 被 Ctrl+Z 撤销的结构操作（供 Ctrl+Y 重做恢复）
    pub redo_structural_ops: Vec<PendingStructuralOp>,
    /// 本协作会话中已通过 ECDSA 验签的在线成员身份：site -> AuditAuthor
    pub peer_identities: HashMap<u32, AuditAuthor>,
    /// 本轮已收到的远端协作者独立联署证明：site -> (seq, PeerAttestationInput)
    pub peer_attestations: HashMap<u32, (u64, PeerAttestationInput)>,
    /// 单调事件序号（用于保存完成回执精准消费快照内事件，保留保存飞行期间并发新增事件）
    pub next_event_seq: u64,
    /// 已导入并通过 Merkle/签名验真的冷归档包（供在审计面板中展开查阅历史明细）
    pub verified_cold_archive: Option<(ColdArchiveVerifyResult, AuditColdArchive)>,
    /// 为 `true` 时禁用保存时自动开启审计（默认关闭，含 `.xls`/`.xlsb`/`.ods`、未显式开启的普通文档或存在高危异常的文档）
    pub auto_enable_disabled: bool,
    /// 用户是否对当前工作簿显式点击开启了编辑审计（默认 `false`；按需开启后保存 `.xlsx` 时生成签名链）
    pub opt_in_enable: bool,
    /// 用户显式开启审计时是否同时选择了「严格防篡改告警」（外部软件修改或清除审计均触发高危红警）
    pub pending_strict_tamper_alert: bool,
    /// 用户是否请求将当前已开启的普通审计工作簿升级为「严格防篡改模式」（下次保存时签入链头并锁定）
    pub pending_upgrade_strict: bool,
    /// 上次打开或保存落盘时的 `self.rev.len()` 游标，用于在统一面板中仅把「尚未落盘的新编辑」标为待保存
    pub rev_count_at_last_save: usize,
    /// 编辑记录超出上限后累计裁掉的旧条数。保存飞行期间游标用绝对序号，避免裁剪后错位
    pub rev_dropped: usize,
    /// 已随保存落盘、仍可被 Ctrl+Z 撤销的插删行列。撤销它们时要登记反操作，否则下次保存会整表错位
    pub saved_structural_ops: Vec<PendingStructuralOp>,
    /// 上次保存以来从待提交列表撤出的插删行列（保存回执据此识别飞行期间的撤销）
    pub(crate) popped_structural_ops: Vec<PendingStructuralOp>,
    /// 本轮每步操作，按发生先后排列
    pub(crate) pending_steps: Vec<PendingStep>,
    /// 最近一次交给保存的步骤序号。不大于它的步骤已在快照里，不能再并入、抵消或跨界压缩。
    pub(crate) steps_handed_out_seq: std::cell::Cell<u64>,
    pub(crate) step_hint: Option<Box<StepHint>>,
    /// 撤销栈中已登记到的位置
    pub(crate) step_cursor: u64,
    /// 本机归档的已折叠明细（后台载入）
    pub(crate) local_archives: LocalArchives,
    /// 协作访客提交单元格后的延迟 ECDSA 联署时间戳（首次与最近一次变脏时刻），
    /// 将每次提交的 O(K) 脏格扫描 + SHA-256 摘要 + CNG 签名防抖合并到停手后异步执行。
    pub guest_attest_first_dirty: Option<std::time::Instant>,
    pub guest_attest_last_dirty: Option<std::time::Instant>,
    /// 统一编辑与审计记录面板行/用户汇总/筛选结果缓存（避免 60fps 每帧全量重建与 lowercase）
    pub(crate) panel_cache: UnifiedAuditPanelCache,
    /// 访客接收 `AuditSync` 的有界单槽/单工作线程防风暴验签器
    pub(crate) audit_sync_verifier: AuditSyncVerifier,
}

pub(crate) fn is_ooxml_audit_unsupported_path(path: Option<&Path>) -> bool {
    path.and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("xls")
                || ext.eq_ignore_ascii_case("xlsb")
                || ext.eq_ignore_ascii_case("et")
                || ext.eq_ignore_ascii_case("ett")
                || ext.eq_ignore_ascii_case("ods")
                || ext.eq_ignore_ascii_case("csv")
                || ext.eq_ignore_ascii_case("tsv")
        })
}

impl DocAuditState {
    /// 为新建空白工作簿初始化默认关闭审计的运行态（不向普通 `.xlsx` 静默写入审计数据，零克隆/零磁盘 I/O）
    pub(crate) fn new_for_blank(_wb: &Workbook) -> Self {
        Self {
            baseline: None,
            auto_enable_disabled: true,
            ..Self::default()
        }
    }

    /// 当前工作簿是否允许用户显式开启审计（仅限 `.xlsx`/`.xlsm`/未命名簿，且无高危异常/解析损坏/严格剥离）
    pub(crate) fn can_opt_in(&self, wb: &Workbook) -> bool {
        if wb.audit.log.is_some() || wb.audit.parse_error.is_some() {
            return false;
        }
        if wb
            .audit
            .stripped_marker
            .as_deref()
            .is_some_and(|m| m.ends_with("|strict"))
        {
            return false;
        }
        if self
            .verification
            .as_ref()
            .is_some_and(|v| v.severity == AuditSeverity::Tampered)
        {
            return false;
        }
        !is_ooxml_audit_unsupported_path(wb.path.as_deref())
    }

    /// 当前已开启普通编辑审计的工作簿是否可升级为「严格防篡改模式」
    pub(crate) fn can_upgrade_to_strict(&self, wb: &Workbook) -> bool {
        wb.audit
            .log
            .as_ref()
            .is_some_and(|log| !log.is_strict_tamper_alert())
            && !self.pending_upgrade_strict
            && self
                .verification
                .as_ref()
                .is_none_or(|v| v.severity != AuditSeverity::Tampered)
    }

    /// 当前工作簿是否处于「用户已显式开启、待保存写入创世审计链」状态
    pub(crate) fn auto_enable_active(&self, wb: &Workbook) -> bool {
        if !self.opt_in_enable || self.auto_enable_disabled || wb.audit.log.is_some() {
            return false;
        }
        self.can_opt_in(wb)
    }

    /// 是否需要跟踪本轮未保存的归属/样式/结构事件（已落盘审计链或已显式开启待落盘）
    pub(crate) fn tracking_active(&self, wb: &Workbook) -> bool {
        wb.audit.log.is_some() || self.auto_enable_active(wb)
    }

    /// 编辑记录头部被裁掉 `n` 条后同步游标，否则新编辑会被误认为已保存而从列表消失。
    pub(crate) fn note_rev_dropped(&mut self, n: usize) {
        self.rev_dropped += n;
        self.rev_count_at_last_save = self.rev_count_at_last_save.saturating_sub(n);
    }

    /// 保存回执到达：把已落盘的插删行列移出待提交列表，并留存可撤销的部分。
    ///
    /// 保存飞行期间被撤销（或重做抵消）的条目已写进新基线，这里补登反操作，
    /// 否则下次差分的基线与当前表错位，会把整表数据误记为修改。
    fn settle_structural_ops(&mut self, committed_seq: u64) {
        const MAX_SAVED: usize = 1024;
        let popped = std::mem::take(&mut self.popped_structural_ops);
        let in_flight = |o: &PendingStructuralOp| o.seq <= committed_seq && o.undone_seq > committed_seq;
        let committed: Vec<PendingStructuralOp> = self
            .pending_structural_ops
            .iter()
            .filter(|o| o.seq <= committed_seq)
            .chain(popped.iter().filter(|o| in_flight(o)))
            .filter(|o| o.undo_id.is_some() && !o.reverses_saved)
            .map(PendingStructuralOp::without_authors)
            .collect();
        for op in committed {
            if !self.is_saved_structural(&op) {
                self.saved_structural_ops.push(op);
            }
        }
        let excess = self.saved_structural_ops.len().saturating_sub(MAX_SAVED);
        self.saved_structural_ops.drain(..excess);

        retain_pending_structural_ops(&mut self.pending_structural_ops, |s| s.seq > committed_seq);
        self.pending_structural_ops.extend(popped.iter().filter(|o| in_flight(o)).map(|o| {
            PendingStructuralOp {
                seq: o.undone_seq,
                undone_seq: 0,
                op: o.op.inverse(),
                reverses_saved: !o.reverses_saved,
                ..o.without_authors()
            }
        }));
        self.pending_structural_ops.sort_by_key(|o| o.seq);

        // 尚未落盘就被撤销的操作之后仍可重做；归属快照属于旧基线，一并释放。
        let redo = std::mem::take(&mut self.redo_structural_ops);
        self.redo_structural_ops =
            redo.iter().filter(|o| !in_flight(o)).map(PendingStructuralOp::without_authors).collect();
        for op in redo {
            drop_pending_structural_op_authors(op);
        }
    }

    fn is_saved_structural(&self, op: &PendingStructuralOp) -> bool {
        self.saved_structural_ops
            .iter()
            .any(|s| s.undo_id == op.undo_id && s.sheet_id == op.sheet_id && s.op == op.op)
    }

    /// 取出末尾与撤销步 `id` 对应的待提交插删行列。
    fn pop_structural_op(&mut self, id: u64, reverses_saved: bool) -> Option<PendingStructuralOp> {
        let mut op = self
            .pending_structural_ops
            .pop_if(|e| e.undo_id == Some(id) && e.reverses_saved == reverses_saved)?;
        op.undone_seq = self.alloc_seq();
        self.popped_structural_ops.push(op.without_authors());
        Some(op)
    }

    fn commit_rev_mark(&mut self, absolute: usize) {
        self.rev_count_at_last_save =
            self.rev_count_at_last_save.max(absolute.saturating_sub(self.rev_dropped));
    }

    pub(crate) fn alloc_seq(&mut self) -> u64 {
        self.next_event_seq = self.next_event_seq.saturating_add(1);
        self.next_event_seq
    }

    pub(crate) fn push_bulk_op(
        &mut self,
        undo_id: Option<u64>,
        sheet_id: Option<u64>,
        sheet_name: String,
        author: AuditAuthor,
        kind: impl Into<String>,
        summary: impl Into<String>,
    ) {
        let seq = self.alloc_seq();
        if undo_id.is_some() {
            self.redo_bulk_ops.clear();
        }
        self.dirty_bulk_ops.push(PendingBulkOp {
            seq,
            undo_id,
            sheet_id,
            sheet_name,
            author,
            kind: kind.into(),
            summary: summary.into(),
        });
    }

    /// 登记一步操作。`undo_id` 相同的上一步视为被它抵消（撤销或再次重做）。
    pub(crate) fn push_step(
        &mut self,
        undo_id: Option<u64>,
        sheet_id: u64,
        mut step: sheetcore::audit_ops::OpStep,
        replay: bool,
    ) {
        /// 长时间不保存时的内存上限；超出后把较早的一半压缩成摘要。
        const MAX_PENDING: usize = 4_096;
        step.action = step.action.chars().take(40).collect();
        let mut cancelled = false;
        let handed_out = self.steps_handed_out_seq.get();
        if replay && let Some(prev) = self
            .pending_steps
            .iter_mut()
            .rev()
            .find(|s| s.undo_id == undo_id && !s.cancelled)
            .filter(|s| s.seq > handed_out)
        {
            prev.cancelled = true;
            cancelled = true;
        }
        if self.pending_steps.len() >= MAX_PENDING {
            let mut saving: Vec<PendingStep> = self.pending_steps.drain(..MAX_PENDING / 2).collect();
            // 在途保存已带走的步骤与其后的步骤分开压缩，回执才能只清掉前一段。
            let later = saving.split_off(saving.partition_point(|s| s.seq <= handed_out));
            let mut condensed = Vec::new();
            for part in [saving, later] {
                let seq = part.last().map_or(0, |s| s.seq);
                let steps = part
                    .into_iter()
                    .map(|s| self.with_structural_before(&s))
                    .collect();
                // 压缩后不再区分先后坐标系，范围转为文字保留。
                condensed.extend(sheetcore::audit_ops::condense_steps(steps, MAX_PENDING / 16).into_iter().map(|mut step| {
                    step.detail = step.summary();
                    step.area = None;
                    step.merged = 1;
                    PendingStep { seq, undo_id: None, sheet_id: 0, cancelled: false, revisions: None, revision_key: None, step }
                }));
            }
            self.pending_steps.splice(0..0, condensed);
        }
        let seq = self.alloc_seq();
        self.pending_steps.push(PendingStep { seq, undo_id, sheet_id, cancelled, revisions: None, revision_key: None, step });
    }

    /// 把刚写入的编辑记录与对应步骤关联。`rev_len` 为写入后的记录条数。
    pub(crate) fn link_last_revision(
        &mut self, undo_id: Option<u64>, rev_len: usize,
        key: Option<sheetcore::revision::RevisionKey>,
    ) {
        let at = self.rev_dropped + rev_len.saturating_sub(1);
        if undo_id.is_some()
            && let Some(s) = self.pending_steps.last_mut().filter(|s| s.undo_id == undo_id)
        {
            s.revision_key = if s.revisions.is_none() { key } else { None };
            s.revisions = Some((s.revisions.map_or(at, |(a, _)| a), at));
        }
    }

    fn with_structural_before(&self, s: &PendingStep) -> sheetcore::audit_ops::OpStep {
        let before = self.pending_structural_ops.partition_point(|o| o.seq < s.seq);
        sheetcore::audit_ops::OpStep { structural_before: before as u32, ..s.step.clone() }
    }

    fn fill_step(step: &mut sheetcore::audit_ops::OpStep, hint: &StepHint) {
        step.area = hint.area;
        step.cells = hint.cells;
        step.detail.clone_from(&hint.detail);
    }

    /// 补充某一步的范围或说明；该步可能已登记，也可能稍后才从撤销栈取到。
    fn note_step_hint(&mut self, hint: StepHint) {
        match self.pending_steps.iter_mut().rev().take(4).find(|s| s.undo_id == Some(hint.undo_id)) {
            Some(s) => Self::fill_step(&mut s.step, &hint),
            None => self.step_hint = Some(Box::new(hint)),
        }
    }

    pub(crate) fn record_peer_attestation(&mut self, site: u32, attest: PeerAttestationInput) {
        let seq = self.alloc_seq();
        self.peer_attestations.insert(site, (seq, attest));
    }

    pub(crate) fn record_merge_author(
        &mut self,
        sheet_id: u64,
        rect: (u32, u32, u32, u32),
        author: AuditAuthor,
    ) {
        let seq = self.alloc_seq();
        self.dirty_merge_authors.insert((sheet_id, rect), (seq, author));
    }
}

fn collect_guest_attest_cells(
    wb: &Workbook,
    baseline: &Workbook,
    structural: &[PendingStructuralOp],
    dirty_cell_authors: &DirtyCellAuthors,
    my_pk: &str,
) -> Vec<(String, u32, u32, AuditSnap, AuditSnap)> {
    if dirty_cell_authors.is_empty() {
        return Vec::new();
    }
    let aligned = aligned_baseline(baseline, wb, structural);
    let baseline: &Workbook = &aligned;
    let cur_sheets: HashMap<u64, usize> = wb
        .sheets
        .iter()
        .enumerate()
        .map(|(i, s)| (s.identity, i))
        .collect();
    let base_sheets: HashMap<u64, usize> = baseline
        .sheets
        .iter()
        .enumerate()
        .map(|(i, s)| (s.identity, i))
        .collect();
    let mut my_cells = Vec::new();
    let mut visited: Option<std::collections::HashSet<(u64, u32, u32)>> =
        dirty_cell_authors.base.as_ref().map(|_| std::collections::HashSet::new());
    let mut layer = Some(dirty_cell_authors);
    while let Some(cur) = layer {
        let matching_slots: Vec<bool> = cur
            .authors
            .iter()
            .zip(cur.author_counts.iter())
            .map(|(au, &count)| count > 0 && au.pubkey_hex.eq_ignore_ascii_case(my_pk))
            .collect();
        let any_match = matching_slots.iter().any(|&m| m);
        for (&(sid, r, c), &idx) in &cur.cells {
            if let Some(seen) = visited.as_mut()
                && !seen.insert((sid, r, c))
            {
                continue;
            }
            if !any_match || !matching_slots.get(idx as usize).copied().unwrap_or(false) {
                continue;
            }
            let Some(&ci) = cur_sheets.get(&sid) else {
                continue;
            };
            let csh = &wb.sheets[ci];
            let bsh = base_sheets.get(&sid).map(|&bi| &baseline.sheets[bi]);
            let before = bsh
                .and_then(|s| s.get_view(r, c))
                .map(|v| AuditSnap::from_cell_view(Some(v)))
                .unwrap_or(AuditSnap::Empty);
            let after = AuditSnap::from_cell_view(csh.get_view(r, c));
            if before != after {
                my_cells.push((csh.name.clone(), r, c, before, after));
            }
        }
        layer = cur.base.as_deref();
    }
    my_cells
}

/// 把基线平移到当前坐标系，使未落盘插删行列之后仍能逐格比较。
fn aligned_baseline<'a>(
    baseline: &'a Workbook,
    wb: &Workbook,
    structural: &[PendingStructuralOp],
) -> std::borrow::Cow<'a, Workbook> {
    sheetcore::audit_ops::align_baseline(baseline, wb, &structural_op_tuples(wb, structural)).workbook
}

fn structural_op_tuples(
    wb: &Workbook,
    structural: &[PendingStructuralOp],
) -> Vec<(String, AuditAuthor, AxisStep)> {
    structural
        .iter()
        .map(|s| {
            let cur_name = wb
                .sheets
                .iter()
                .find(|sh| sh.identity == s.sheet_id)
                .map(|sh| sh.name.clone())
                .unwrap_or_else(|| s.sheet_name.clone());
            (cur_name, s.author.clone(), s.op.clone())
        })
        .collect()
}

/// 剔除已回到基线内容的格子，只保留仍与基线不同的归属。
fn retain_changed_cell_authors(
    dirty: &mut Arc<DirtyCellAuthors>,
    wb: &Workbook,
    baseline: &Workbook,
    structural: &[PendingStructuralOp],
) {
    let base = aligned_baseline(baseline, wb, structural);
    let by_id = |w: &Workbook| -> HashMap<u64, usize> {
        w.sheets.iter().enumerate().map(|(i, s)| (s.identity, i)).collect()
    };
    let (cur_sheets, base_sheets) = (by_id(wb), by_id(&base));
    Arc::make_mut(dirty).retain(|&(sid, r, c)| {
        let Some(&ci) = cur_sheets.get(&sid) else {
            return false;
        };
        let before = base_sheets
            .get(&sid)
            .and_then(|&bi| base.sheets[bi].get_view(r, c))
            .map(|v| AuditSnap::from_cell_view(Some(v)))
            .unwrap_or(AuditSnap::Empty);
        before != AuditSnap::from_cell_view(wb.sheets[ci].get_view(r, c))
    });
}

/// Strip non-audit fields (`base_package`, `package_revision`, `source_cells`, `saved_cells`,
/// styles, CF/DV, charts/pictures/pivots/shapes) from a background workbook snapshot retained
/// solely as `DocAuditState::baseline`, preventing old `%TEMP%` packages and large `SourceCells`
/// from staying pinned across saves while preserving every field read by `sheetcore::audit`.
pub(crate) fn into_audit_baseline_arc(wb: Workbook) -> Arc<Workbook> {
    let mut stripped = Workbook::default();
    stripped.names = wb.names;
    stripped.hidden_names = wb.hidden_names;
    stripped.sheets = wb.sheets;
    stripped.date_system = wb.date_system;
    stripped.protection = wb.protection;
    stripped.encryption = wb.encryption;
    for sh in stripped.sheets.iter_mut() {
        let orig_identity = sh.identity;
        let orig_audit_slot = sh.audit_sheet_idx;
        sh.renew_identity();
        sh.identity = orig_identity;
        sh.audit_sheet_idx = orig_audit_slot;
        sh.styles = Default::default();
        sh.row_styles.clear();
        sh.col_styles.clear();
        sh.style_edits = Default::default();
        sh.cleared = Default::default();
        sh.cf = Default::default();
        sh.dv.clear();
        sh.notes.clear();
        sh.threads.clear();
        sh.rich.clear();
        sh.hyperlinks.clear();
        sh.charts = Default::default();
        sh.pictures.clear();
        sh.textboxes.clear();
        sh.display_shapes.clear();
        sh.sparklines.clear();
        sh.row_levels.clear();
        sh.col_levels.clear();
        sh.tables.clear();
        sh.arrays.clear();
        sh.cols = Default::default();
        sh.rows = Default::default();
        sh.hidden_rows = Default::default();
        sh.hidden_rows_user = Default::default();
        sh.hidden_cols = Default::default();
    }
    Arc::new(stripped)
}

/// Drop an old audit baseline workbook off the UI thread when we hold the last strong reference.
#[inline]
pub(crate) fn drop_audit_baseline_arc(old: Arc<Workbook>) {
    if let Ok(wb) = Arc::try_unwrap(old) {
        crate::drop_large_workbook_and_collect(wb);
    }
}

/// Drop an old audit baseline workbook off the UI thread when it is large.
pub(crate) fn replace_audit_baseline(
    slot: &mut Option<Arc<Workbook>>,
    next: Option<Arc<Workbook>>,
) {
    if let Some(old) = std::mem::replace(slot, next) {
        drop_audit_baseline_arc(old);
    }
}

/// Fast UI-thread initialization for a freshly loaded workbook (O(sheets), zero hashing / disk I/O).
/// Full verification arrives asynchronously via `OpenMsg::AuxLoaded` and is applied with
/// `apply_loaded_audit_verification`.
pub(crate) fn init_audit_state_fast(wb: &mut Workbook, path: Option<&Path>) -> DocAuditState {
    if let Some(log) = wb.audit.log.as_ref().cloned() {
        log.bind_workbook_sheets(wb);
    }
    let has_log = wb.audit.log.is_some();
    let unsupported = is_ooxml_audit_unsupported_path(path);
    DocAuditState {
        // 仅已开启审计的文档才保留 CoW 对比基线；普通未开启审计的 .xlsx 不额外整簿克隆
        baseline: has_log.then(|| Arc::new(wb.clone())),
        auto_enable_disabled: !has_log || unsupported || wb.audit.has_anomaly(),
        ..DocAuditState::default()
    }
}

/// Apply precomputed full audit verification to an already-initialized `DocAuditState`.
pub(crate) fn apply_loaded_audit_verification(
    state: &mut DocAuditState,
    wb: &Workbook,
    path: Option<&Path>,
    ver: Option<AuditVerification>,
    doc_uid: u64,
) -> Option<NoticeBanner> {
    let mut banner = None;
    if let Some(ref v) = ver {
        if v.has_external_gap() {
            state.pending_external_gap = Some(v.current_state_hash.clone());
        }
        // 仅在真正密码学篡改 / 严格模式红警 / 作者身份公钥指纹变化时才弹顶部横幅；
        // 普通审计模式下的 WPS/Excel 外部编辑、历史外部衔接、外部清理 customXml 与时钟偏差均不弹窗打扰。
        if v.should_show_top_banner() {
            match v.severity {
                AuditSeverity::Tampered => {
                    let first_msg = v
                        .issues
                        .iter()
                        .find(|i| i.severity == AuditSeverity::Tampered)
                        .or_else(|| v.issues.first())
                        .map(|i| i.message.clone())
                        .unwrap_or_else(|| "内嵌审计记录校验未通过".into());
                    banner = Some(NoticeBanner {
                        level: NoticeLevel::Error,
                        title: "防篡改审计异常警告".into(),
                        detail: first_msg,
                        actions: vec![("查看审计记录".into(), NoticeAction::OpenAudit)],
                        tag: Some("audit_tamper"),
                        target_doc_uid: Some(doc_uid),
                    });
                }
                AuditSeverity::Warning => {
                    let first_msg = v
                        .issues
                        .iter()
                        .find(|i| i.kind == AuditIssueKind::IdentityKeyChanged)
                        .or_else(|| v.issues.first())
                        .map(|i| i.message.clone())
                        .unwrap_or_else(|| "作者身份指纹发生变化".into());
                    banner = Some(NoticeBanner {
                        level: NoticeLevel::Warn,
                        title: "作者身份指纹变化提醒".into(),
                        detail: first_msg,
                        actions: vec![("查看审计记录".into(), NoticeAction::OpenAudit)],
                        tag: Some("audit_warn"),
                        target_doc_uid: Some(doc_uid),
                    });
                }
                AuditSeverity::Verified => {}
            }
        }
    }
    let unsupported = is_ooxml_audit_unsupported_path(path);
    let blocked = unsupported
        || wb.audit.parse_error.is_some()
        || wb
            .audit
            .stripped_marker
            .as_deref()
            .is_some_and(|m| m.ends_with("|strict"))
        || ver
            .as_ref()
            .is_some_and(|v| v.severity == AuditSeverity::Tampered);
    if blocked {
        state.opt_in_enable = false;
        state.pending_strict_tamper_alert = false;
        state.auto_enable_disabled = true;
    } else if wb.audit.log.is_some() {
        state.auto_enable_disabled = false;
    } else {
        // 未开启审计的普通文档默认保持关闭；若异步回调前用户已主动点击开启则保留其选择
        state.auto_enable_disabled = !state.opt_in_enable;
    }
    state.verification = ver;
    banner
}

/// 独立初始化已加载工作簿的审计运行态与告警横幅（同时用于前台标签与后台停放标签 `ParkedDoc`）
pub(crate) fn init_audit_state_for_loaded(
    wb: &mut Workbook,
    path: Option<&Path>,
    my_pk: Option<&str>,
    doc_uid: u64,
) -> (DocAuditState, Option<NoticeBanner>) {
    let mut state = init_audit_state_fast(wb, path);
    let ver = audit_store::verify_workbook_full(path, wb, my_pk);
    let banner = apply_loaded_audit_verification(&mut state, wb, path, ver, doc_uid);
    (state, banner)
}

/// 根据最新核验结果同步清除已过期的高危/提醒顶部横幅（避免保存或重新核验已恢复正常后红条仍残留）
pub(crate) fn sync_audit_notice_for(
    notice: &mut Option<NoticeBanner>,
    verification: Option<&AuditVerification>,
    doc_uid: u64,
) {
    let Some(cur) = notice.as_ref() else {
        return;
    };
    if cur.target_doc_uid != Some(doc_uid) {
        return;
    }
    let should_clear = match verification {
        None => matches!(cur.tag, Some("audit_tamper") | Some("audit_warn")),
        Some(v) => match v.severity {
            AuditSeverity::Verified => {
                matches!(cur.tag, Some("audit_tamper") | Some("audit_warn"))
            }
            AuditSeverity::Warning => {
                if v.should_show_top_banner() {
                    cur.tag == Some("audit_tamper")
                } else {
                    matches!(cur.tag, Some("audit_tamper") | Some("audit_warn"))
                }
            }
            AuditSeverity::Tampered => false,
        },
    };
    if should_clear {
        *notice = None;
    }
}

const RECOVERY_GAP_NOTE: &str = "从异常退出恢复草稿另存：崩溃前未落盘的改动无法取得原签名基线逐格回溯，已永久标记状态缺口";
const TAKEOVER_GAP_NOTE: &str = "接管共享工作簿：原主持人最后一次保存之后的改动无法取得签名基线逐格回溯，已永久标记状态缺口";

/// 软件内改名后让本机水印跟着文件走。核验异常的文件只移动旧记录，不登记新的见证。
pub(crate) fn move_audit_watermark(
    wb: &Workbook,
    audit_state: &DocAuditState,
    old_path: std::path::PathBuf,
    new_path: std::path::PathBuf,
) {
    let trusted = audit_state
        .verification
        .as_ref()
        .is_none_or(|v| v.severity != AuditSeverity::Tampered);
    let log = wb.audit.log.as_ref().filter(|_| trusted).map(Arc::clone);
    audit_store::move_watermark_in_background(old_path, new_path, log);
}

impl SheetApp {
    /// 懒加载或首次生成本机 DPAPI 保护的 ECDSA P-256 签名密钥对
    pub(crate) fn ensure_audit_keypair(&mut self) -> Result<sheetcore::audit::AuditKeyPair, String> {
        if let Some(kp) = self.app.audit_keypair.clone() {
            return Ok(kp);
        }
        match audit_store::load_or_create_device_keypair() {
            Ok(kp) => {
                self.app.audit_keypair = Some(kp.clone());
                Ok(kp)
            }
            Err(e) => Err(format!("初始化本机签名密钥失败：{e:#}")),
        }
    }

    pub(crate) fn my_audit_author(&mut self) -> Option<AuditAuthor> {
        let kp = self.ensure_audit_keypair().ok()?;
        Some(audit_store::current_author(&self.app.my_name, &kp))
    }

    pub(crate) fn my_audit_pubkey(&self) -> Option<&str> {
        self.app.audit_keypair.as_ref().map(|k| k.pubkey_hex.as_str())
    }

    /// 打开工作簿完成后执行完整防篡改核验，并建立 CoW 基线与告警横幅
    pub(crate) fn on_workbook_loaded_audit(&mut self) {
        self.dialogs.review.rev_msg.clear();
        self.dialogs.review.audit_archive_msg = None;

        let my_pk = self
            .ensure_audit_keypair()
            .ok()
            .map(|k| k.pubkey_hex);
        let path = self.wb.path.clone();
        let (state, banner) = init_audit_state_for_loaded(
            &mut self.wb,
            path.as_deref(),
            my_pk.as_deref(),
            self.doc_uid,
        );
        if let Some(b) = banner {
            self.set_notice(b);
        }
        self.doc.audit.audit_state = state;
        self.doc.audit.audit_state.rev_count_at_last_save = self.doc.audit.rev.len();
    }

    /// 异常退出恢复草稿后初始化审计基线：
    /// - 若原磁盘文件可读且状态根与草稿所携审计链头一致，直接以其作为精确基线，另存时完整记录逐格净变更；
    /// - 否则（原文件不可得或已偏离）以当前草稿为后续基线，并显式标记「恢复缺口」与 `pending_external_gap`，
    ///   杜绝另存后签出“0 格修改 / 核验通过”的失真提交。
    pub(crate) fn on_workbook_recovered_audit(&mut self, original_path: Option<&str>) {
        let gap_note = if self.doc.audit.audit_state.unmatched_sync_seq.is_some() {
            TAKEOVER_GAP_NOTE
        } else {
            RECOVERY_GAP_NOTE
        };
        self.doc.audit.audit_state = DocAuditState::default();
        self.dialogs.review.rev_msg.clear();
        self.dialogs.review.audit_archive_msg = None;

        let Some(log) = self.wb.audit.log.as_ref().cloned() else {
            self.doc.audit.audit_state.baseline = None;
            self.doc.audit.audit_state.auto_enable_disabled = true;
            self.doc.audit.audit_state.rev_count_at_last_save = 0;
            return;
        };
        log.bind_workbook_sheets(&mut self.wb);
        let expected_hash = log.head_state_hash().map(|s| s.to_string());
        let total_cells: usize = self.wb.sheets.iter().map(|s| s.len()).sum();
        if !cfg!(test) && (total_cells > 4_096 || original_path.is_some()) {
            // Defer original-file load & dual SHA-256 verification off the UI thread so crash
            // recovery never freezes rendering. Keep a CoW baseline until the worker returns.
            self.doc.audit.audit_state.baseline = Some(Arc::new(self.wb.clone()));
            let wb_snap = self.wb.clone();
            let orig_owned = original_path.map(str::to_owned);
            let doc_uid = self.doc_uid;
            let doc_gen = self.doc_gen;
            let rev_count = self.doc.audit.rev.len();
            let (tx, rx) = std::sync::mpsc::channel();
            self.tasks.audit_recovery_rx = Some(rx);
            let _ = std::thread::Builder::new()
                .name("cellan-audit-recover".into())
                .spawn(move || {
                    let cur_hash = sheetcore::audit::workbook_state_hash(&wb_snap);
                    let recovered_base = orig_owned
                        .as_deref()
                        .zip(expected_hash.as_deref())
                        .and_then(|(orig_str, exp)| {
                            sheetcore::audit::load_verified_recovery_baseline(
                                Path::new(orig_str),
                                exp,
                                &log,
                                &wb_snap,
                            )
                        });
                    let ver = sheetcore::audit::verify_workbook_audit(&wb_snap);
                    let (baseline, external_gap_hash) = if let Some(orig_base) = recovered_base {
                        (Arc::new(orig_base), None)
                    } else {
                        let matches = expected_hash.as_deref().is_some_and(|exp| {
                            if sheetcore::audit::is_v2_state_hash(exp) {
                                exp == cur_hash.as_str()
                            } else {
                                sheetcore::audit::workbook_state_hash_matches(&wb_snap, exp)
                            }
                        });
                        let gap = (!matches).then_some(cur_hash);
                        (Arc::new(wb_snap), gap)
                    };
                    let _ = tx.send(crate::document_tasks::AuditRecoveryAsyncResult {
                        doc_uid,
                        doc_gen,
                        baseline,
                        verification: ver,
                        external_gap_hash,
                        gap_note,
                        rev_count_at_last_save: rev_count,
                    });
                    crate::recalc_sched::collect_current_thread_heap_light();
                });
            return;
        }
        let cur_hash = sheetcore::audit::workbook_state_hash(&self.wb);

        // 1. 尝试从原文件加载与审计链头精确匹配的已签名基线
        let recovered_base = original_path
            .zip(expected_hash.as_deref())
            .and_then(|(orig_str, exp)| {
                sheetcore::audit::load_verified_recovery_baseline(
                    Path::new(orig_str),
                    exp,
                    &log,
                    &self.wb,
                )
            });

        if let Some(orig_base) = recovered_base {
            self.doc.audit.audit_state.baseline = Some(Arc::new(orig_base));
            self.doc.audit.audit_state.verification = sheetcore::audit::verify_workbook_audit(&self.wb);
            self.doc.audit.audit_state.rev_count_at_last_save = self.doc.audit.rev.len();
            return;
        }

        // 2. 无法取得原已签名基线：以当前恢复草稿作为后续编辑基线；若与上次签名状态不同，显式钉下恢复缺口
        self.doc.audit.audit_state.baseline = Some(Arc::new(self.wb.clone()));
        let ver = sheetcore::audit::verify_workbook_audit(&self.wb);
        let hash_matches = expected_hash.as_deref().is_some_and(|exp| {
            if sheetcore::audit::is_v2_state_hash(exp) {
                exp == cur_hash.as_str()
            } else {
                sheetcore::audit::workbook_state_hash_matches(&self.wb, exp)
            }
        });
        if !hash_matches {
            self.doc.audit.audit_state.pending_external_gap = Some(cur_hash);
            let author = self.my_audit_author().unwrap_or_else(|| AuditAuthor {
                display_name: self.app.my_name.clone(),
                ..Default::default()
            });
            self.doc.audit.audit_state.push_bulk_op(
                None,
                None,
                "(工作簿)".into(),
                author,
                "恢复缺口",
                gap_note,
            );
        }
        self.doc.audit.audit_state.verification = ver;
        self.doc.audit.audit_state.rev_count_at_last_save = self.doc.audit.rev.len();
    }

    /// 访客接管共享工作簿：如果主持人最后一次保存时本机正好有别的改动，签名链已前进而基线还是旧的。
    /// 直接沿用会把已保存的改动再记一遍，插删行列还会错位，因此先对齐到最后一次保存的版本。
    pub(crate) fn realign_audit_after_takeover(&mut self) {
        let Some(synced_seq) = self.doc.audit.audit_state.unmatched_sync_seq else {
            return;
        };
        let pending = DocAuditState { unmatched_sync_seq: Some(synced_seq), ..Default::default() };
        let old = std::mem::replace(&mut self.doc.audit.audit_state, pending);
        // 磁盘版本之后又插删过行列时，无法判断哪些已包含在内，只能如实登记缺口。
        let path = self
            .wb
            .path
            .as_ref()
            .filter(|_| old.pending_structural_ops.is_empty())
            .map(|p| p.display().to_string());
        self.on_workbook_recovered_audit(path.as_deref());
        let state = &mut self.doc.audit.audit_state;
        state.peer_identities = old.peer_identities;
        state.rev_dropped = old.rev_dropped;
        state.next_event_seq = state.next_event_seq.max(old.next_event_seq);
        if path.is_some() {
            state.dirty_cell_authors = old.dirty_cell_authors;
            state.dirty_merge_authors = old.dirty_merge_authors;
            let newer = old.dirty_bulk_ops.into_iter().filter(|e| e.seq > synced_seq);
            state.dirty_bulk_ops.splice(0..0, newer);
            state.pending_steps = old.pending_steps;
            state.pending_steps.retain(|s| s.seq > synced_seq);
        }
        state.step_cursor = old.step_cursor;
    }

    /// 打开「编辑与防篡改记录」统一面板
    pub(crate) fn open_audit_panel(&mut self) {
        self.dialogs.review.rev_open = true;
        self.refresh_audit_verification_now();
    }

    /// 用户确认替换到此路径的文件可信：本机改按当前文件核对，不再反复告警。
    pub(crate) fn trust_replaced_audit_file(&mut self) {
        let Some(path) = self.wb.path.clone() else {
            return;
        };
        let Some(ver) = self.doc.audit.audit_state.verification.as_mut() else {
            return;
        };
        if !ver.path_replacement_can_be_trusted() {
            return;
        }
        let log = self.wb.audit.log.clone();
        audit_store::trust_current_file(&path, log.as_deref());
        ver.issues.retain(|i| i.kind != AuditIssueKind::PathReplaced);
        ver.severity =
            ver.issues.iter().map(|i| i.severity).max().unwrap_or(AuditSeverity::Verified);
        ver.strict_tamper_alert = log.as_ref().is_some_and(|l| l.is_strict_tamper_alert());
        if log.is_none() && ver.issues.is_empty() {
            self.doc.audit.audit_state.verification = None;
        }
        sync_audit_notice_for(
            &mut self.doc.load.notice,
            self.doc.audit.audit_state.verification.as_ref(),
            self.doc_uid,
        );
        self.refresh_audit_verification_now();
        self.status = "已信任此文件，今后以当前文件为准核对".into();
    }

    /// 重新核算当前审计状态（不含未保存改动时做完整比对；大工作簿走后台线程防止卡顿主线程）
    pub(crate) fn refresh_audit_verification_now(&mut self) {
        if self.wb.audit.log.is_none() && !self.wb.audit.has_anomaly() && self.doc.audit.audit_state.verification.is_none() {
            return;
        }
        // 若文档尚未落盘且已有本地编辑，仅在未脏时重跑完整状态根比对（否则保留上次落盘/打开时的核验快照，避免把正常未保存编辑误报成“外部修改”）
        if !self.wb.dirty {
            let my_pk = self.ensure_audit_keypair().ok().map(|k| k.pubkey_hex);
            let path = self.wb.path.clone();
            let total_cells: usize = self.wb.sheets.iter().map(|s| s.len()).sum();
            if total_cells > 4_096 {
                let wb_snap = self.wb.clone();
                let doc_uid = self.doc_uid;
                let doc_gen = self.doc_gen;
                let (tx, rx) = std::sync::mpsc::channel();
                self.tasks.audit_verify_rx = Some(rx);
                crate::bg_gate::spawn_named("cellan-audit-ui", move || {
                    let ver = audit_store::verify_workbook_full(
                        path.as_deref(),
                        &wb_snap,
                        my_pk.as_deref(),
                    );
                    let _ = tx.send((doc_uid, doc_gen, ver));
                    drop(wb_snap);
                });
                return;
            }
            self.doc.audit.audit_state.verification =
                audit_store::verify_workbook_full(path.as_deref(), &self.wb, my_pk.as_deref());
            sync_audit_notice_for(
                &mut self.doc.load.notice,
                self.doc.audit.audit_state.verification.as_ref(),
                self.doc_uid,
            );
        }
    }

    /// 轮询活动标签页与所有后台停放标签页的异步审计核验、远端 `AuditSync` 验签结果与访客防抖联署
    pub(crate) fn poll_audit_async(&mut self) {
        self.poll_audit_async_with_ctx(None);
    }

    pub(crate) fn poll_audit_async_with_ctx(&mut self, ctx: Option<&egui::Context>) {
        self.audit_sync_undo_steps();
        if let Some(notice) = audit_store::take_store_problem_notice() {
            self.set_status_warn(notice);
        }
        if let Some(rx) = &self.tasks.audit_verify_rx {
            match rx.try_recv() {
                Ok((uid, doc_gen, ver)) => {
                    self.tasks.audit_verify_rx = None;
                    if uid == self.doc_uid && doc_gen == self.doc_gen && !self.wb.dirty {
                        self.doc.audit.audit_state.verification = ver;
                        sync_audit_notice_for(
                            &mut self.doc.load.notice,
                            self.doc.audit.audit_state.verification.as_ref(),
                            self.doc_uid,
                        );
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.tasks.audit_verify_rx = None;
                }
            }
        }
        if let Some(rx) = &self.tasks.audit_sync_rx {
            match rx.try_recv() {
                Ok(res) => {
                    self.tasks.audit_sync_rx = None;
                    let current = self.wb.audit.log.clone();
                    if let Some(accepted_digest) = self
                        .doc
                        .audit
                        .audit_state
                        .audit_sync_verifier
                        .finish_in_flight(res.doc_uid, self.doc_uid, current.as_deref())
                    {
                        match res.verified {
                            Some((arc, ver, verified_base)) => {
                                let state_matched = verified_base.is_some();
                                let had_concurrent = res.doc_gen != self.doc_gen || self.wb.dirty;
                                Self::apply_verified_audit_sync_for(
                                    &mut self.wb,
                                    &mut self.doc.audit.audit_state,
                                    &mut self.doc.load.notice,
                                    self.doc_uid,
                                    self.doc.audit.rev.len(),
                                    arc,
                                    ver,
                                    verified_base,
                                    res.event_seq,
                                    had_concurrent,
                                );
                                if state_matched && !had_concurrent {
                                    self.doc
                                        .audit
                                        .audit_state
                                        .audit_sync_verifier
                                        .note_verified(self.doc_gen, accepted_digest);
                                }
                            }
                            None => {
                                self.status = "收到异常审计同步包（哈希链或签名校验失败），已拒绝".into();
                            }
                        }
                    } else if let Some((_, _, Some(base))) = res.verified {
                        drop_audit_baseline_arc(base);
                    }
                    if let Some(c) = ctx {
                        c.request_repaint();
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.tasks.audit_sync_rx = None;
                    self.doc.audit.audit_state.audit_sync_verifier.clear_in_flight();
                }
            }
        }
        if self.tasks.audit_sync_rx.is_none()
            && self.doc.audit.audit_state.audit_sync_verifier.has_pending()
        {
            self.dispatch_pending_audit_sync(ctx);
        }
        if let Some(rx) = &self.tasks.audit_recovery_rx {
            match rx.try_recv() {
                Ok(res) => {
                    self.tasks.audit_recovery_rx = None;
                    if res.doc_uid == self.doc_uid {
                        replace_audit_baseline(&mut self.doc.audit.audit_state.baseline, Some(res.baseline));
                        if let Some(gap_hash) = res.external_gap_hash {
                            self.doc.audit.audit_state.pending_external_gap = Some(gap_hash);
                            let author = self.my_audit_author().unwrap_or_else(|| AuditAuthor {
                                display_name: self.app.my_name.clone(),
                                ..Default::default()
                            });
                            self.doc.audit.audit_state.push_bulk_op(
                                None,
                                None,
                                "(工作簿)".into(),
                                author,
                                "恢复缺口",
                                res.gap_note,
                            );
                        }
                        if res.doc_gen == self.doc_gen {
                            self.doc.audit.audit_state.verification = res.verification;
                            sync_audit_notice_for(
                                &mut self.doc.load.notice,
                                self.doc.audit.audit_state.verification.as_ref(),
                                self.doc_uid,
                            );
                        }
                        self.doc.audit.audit_state.rev_count_at_last_save = res.rev_count_at_last_save;
                    } else {
                        drop_audit_baseline_arc(res.baseline);
                    }
                    if let Some(c) = ctx {
                        c.request_repaint();
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.tasks.audit_recovery_rx = None;
                }
            }
        }
        self.poll_guest_audit_attest_active(ctx);
        // Poll parked tabs too so switching away during an async audit verification, AuditSync,
        // or debounced guest attestation never drops or stalls completion for the parked document.
        let cached_kp = self.app.audit_keypair.clone();
        for tab in &mut self.workspace.tabs {
            let crate::TabSlot::Parked(doc) = tab else { continue };
            if let Some(rx) = &doc.core.tasks.audit_verify_rx {
                match rx.try_recv() {
                    Ok((uid, doc_gen, ver)) => {
                        doc.core.tasks.audit_verify_rx = None;
                        if uid == doc.core.doc_uid && doc_gen == doc.core.doc_gen && !doc.core.wb.dirty {
                            doc.state.audit.audit_state.verification = ver;
                            sync_audit_notice_for(
                                &mut doc.state.load.notice,
                                doc.state.audit.audit_state.verification.as_ref(),
                                doc.core.doc_uid,
                            );
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        doc.core.tasks.audit_verify_rx = None;
                    }
                }
            }
            if let Some(rx) = &doc.core.tasks.audit_sync_rx {
                match rx.try_recv() {
                    Ok(res) => {
                        doc.core.tasks.audit_sync_rx = None;
                        if let Some(accepted_digest) = doc
                            .state
                            .audit
                            .audit_state
                            .audit_sync_verifier
                            .finish_in_flight(res.doc_uid, doc.core.doc_uid, doc.core.wb.audit.log.as_deref())
                        {
                            if let Some((arc, ver, verified_base)) = res.verified {
                                let state_matched = verified_base.is_some();
                                let had_concurrent = res.doc_gen != doc.core.doc_gen || doc.core.wb.dirty;
                                Self::apply_verified_audit_sync_for(
                                    &mut doc.core.wb,
                                    &mut doc.state.audit.audit_state,
                                    &mut doc.state.load.notice,
                                    doc.core.doc_uid,
                                    doc.state.audit.rev.len(),
                                    arc,
                                    ver,
                                    verified_base,
                                    res.event_seq,
                                    had_concurrent,
                                );
                                if state_matched && !had_concurrent {
                                    doc.state
                                        .audit
                                        .audit_state
                                        .audit_sync_verifier
                                        .note_verified(doc.core.doc_gen, accepted_digest);
                                }
                            }
                        } else if let Some((_, _, Some(base))) = res.verified {
                            drop_audit_baseline_arc(base);
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        doc.core.tasks.audit_sync_rx = None;
                        doc.state
                            .audit
                            .audit_state
                            .audit_sync_verifier
                            .clear_in_flight();
                    }
                }
            }
            if doc.core.tasks.audit_sync_rx.is_none()
                && doc.state.audit.audit_state.audit_sync_verifier.has_pending()
            {
                Self::dispatch_pending_audit_sync_for(
                    &doc.core.wb,
                    &mut doc.state.audit.audit_state,
                    &mut doc.core.tasks,
                    doc.core.doc_uid,
                    doc.core.doc_gen,
                    cached_kp.as_ref().map(|k| k.pubkey_hex.clone()),
                    ctx,
                );
            }
            if let Some(rx) = &doc.core.tasks.audit_recovery_rx {
                match rx.try_recv() {
                    Ok(res) => {
                        doc.core.tasks.audit_recovery_rx = None;
                        if res.doc_uid == doc.core.doc_uid {
                            replace_audit_baseline(
                                &mut doc.state.audit.audit_state.baseline,
                                Some(res.baseline),
                            );
                            if let Some(gap_hash) = res.external_gap_hash {
                                doc.state.audit.audit_state.pending_external_gap = Some(gap_hash);
                                let author = AuditAuthor {
                                    display_name: self.app.my_name.clone(),
                                    ..Default::default()
                                };
                                doc.state.audit.audit_state.push_bulk_op(
                                    None,
                                    None,
                                    "(工作簿)".into(),
                                    author,
                                    "恢复缺口",
                                    res.gap_note,
                                );
                            }
                            if res.doc_gen == doc.core.doc_gen {
                                doc.state.audit.audit_state.verification = res.verification;
                                sync_audit_notice_for(
                                    &mut doc.state.load.notice,
                                    doc.state.audit.audit_state.verification.as_ref(),
                                    doc.core.doc_uid,
                                );
                            }
                            doc.state.audit.audit_state.rev_count_at_last_save =
                                res.rev_count_at_last_save;
                        } else {
                            drop_audit_baseline_arc(res.baseline);
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        doc.core.tasks.audit_recovery_rx = None;
                    }
                }
            }
            if let Some(rx) = &doc.core.tasks.audit_attest_rx {
                match rx.try_recv() {
                    Ok((uid, doc_id, base_seq, digest)) => {
                        doc.core.tasks.audit_attest_rx = None;
                        if uid == doc.core.doc_uid
                            && doc
                                .core.wb
                                .audit
                                .log
                                .as_ref()
                                .is_some_and(|l| l.doc_id == doc_id && l.head_seq() == base_seq)
                        {
                            if let (Some(net), Some(kp)) =
                                (doc.core.net.as_ref().filter(|n| !n.hosting), cached_kp.as_ref())
                            {
                                net.send_audit_attest(&doc_id, base_seq, &digest, kp);
                            }
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        doc.core.tasks.audit_attest_rx = None;
                    }
                }
            }
            if doc.core.tasks.audit_attest_rx.is_none()
                && let Some(last_dirty) = doc.state.audit.audit_state.guest_attest_last_dirty
            {
                let guest_live = doc.core.net.as_ref().is_some_and(|n| !n.hosting);
                if !guest_live || doc.core.wb.audit.log.is_none() || doc.state.audit.audit_state.baseline.is_none() {
                    doc.state.audit.audit_state.guest_attest_first_dirty = None;
                    doc.state.audit.audit_state.guest_attest_last_dirty = None;
                } else {
                    const GUEST_ATTEST_DEBOUNCE: std::time::Duration =
                        std::time::Duration::from_millis(500);
                    let elapsed = last_dirty.elapsed();
                    if elapsed < GUEST_ATTEST_DEBOUNCE {
                        if let Some(ctx) = ctx {
                            ctx.request_repaint_after(GUEST_ATTEST_DEBOUNCE - elapsed);
                        }
                    } else if let Some(kp) = cached_kp.as_ref() {
                        doc.state.audit.audit_state.guest_attest_first_dirty = None;
                        doc.state.audit.audit_state.guest_attest_last_dirty = None;
                        if let Some(rx) = Self::spawn_guest_audit_attest_bg_for(
                            doc.core.doc_uid,
                            &doc.core.wb,
                            &doc.state.audit.audit_state,
                            kp,
                            ctx.cloned(),
                        ) {
                            doc.core.tasks.audit_attest_rx = Some(rx);
                        }
                    }
                }
            }
        }
    }

    fn poll_guest_audit_attest_active(&mut self, ctx: Option<&egui::Context>) {
        if let Some(rx) = &self.tasks.audit_attest_rx {
            match rx.try_recv() {
                Ok((uid, doc_id, base_seq, digest)) => {
                    self.tasks.audit_attest_rx = None;
                    if uid == self.doc_uid
                        && self
                            .wb
                            .audit
                            .log
                            .as_ref()
                            .is_some_and(|l| l.doc_id == doc_id && l.head_seq() == base_seq)
                    {
                        if let Ok(kp) = self.ensure_audit_keypair() {
                            if let Some(net) = self.net.as_ref().filter(|n| !n.hosting) {
                                net.send_audit_attest(&doc_id, base_seq, &digest, &kp);
                            }
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.tasks.audit_attest_rx = None;
                }
            }
        }
        if self.tasks.audit_attest_rx.is_some() {
            return;
        }
        let Some(last_dirty) = self.doc.audit.audit_state.guest_attest_last_dirty else {
            return;
        };
        let guest_live = self.net.as_ref().is_some_and(|n| !n.hosting);
        if !guest_live || self.wb.audit.log.is_none() || self.doc.audit.audit_state.baseline.is_none() {
            self.doc.audit.audit_state.guest_attest_first_dirty = None;
            self.doc.audit.audit_state.guest_attest_last_dirty = None;
            return;
        }
        const GUEST_ATTEST_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(500);
        const GUEST_ATTEST_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
        let now = std::time::Instant::now();
        let first = self
            .doc.audit.audit_state
            .guest_attest_first_dirty
            .unwrap_or(last_dirty);
        let last_activity = match self.app.last_typing_input {
            Some(t) => last_dirty.max(t),
            None => last_dirty,
        };
        let quiet_due = last_activity + GUEST_ATTEST_DEBOUNCE;
        let max_due = first + GUEST_ATTEST_MAX_WAIT;
        let due = if self.editing.is_some() {
            quiet_due.max(now + GUEST_ATTEST_DEBOUNCE).min(max_due)
        } else {
            quiet_due.min(max_due)
        };
        if now < due {
            if let Some(ctx) = ctx {
                ctx.request_repaint_after(due.duration_since(now));
            }
            return;
        }
        self.doc.audit.audit_state.guest_attest_first_dirty = None;
        self.doc.audit.audit_state.guest_attest_last_dirty = None;
        let Ok(kp) = self.ensure_audit_keypair() else {
            return;
        };
        if let Some(rx) = Self::spawn_guest_audit_attest_bg_for(
            self.doc_uid,
            &self.wb,
            &self.doc.audit.audit_state,
            &kp,
            ctx.cloned(),
        ) {
            self.tasks.audit_attest_rx = Some(rx);
        }
    }

    fn spawn_guest_audit_attest_bg_for(
        doc_uid: u64,
        wb: &Workbook,
        audit_state: &DocAuditState,
        kp: &sheetcore::audit::AuditKeyPair,
        wake: Option<egui::Context>,
    ) -> Option<std::sync::mpsc::Receiver<(u64, String, u64, [u8; 32])>> {
        let log = wb.audit.log.as_ref()?;
        let baseline = audit_state.baseline.as_ref()?;
        let doc_id = log.doc_id.clone();
        let base_seq = log.head_seq();
        let structural = &audit_state.pending_structural_ops;
        // 有未落盘插删行列时需先平移基线（可能涉及整簿公式改写），连同逐格收集一起放到后台。
        let collect: Box<dyn FnOnce() -> Vec<(String, u32, u32, AuditSnap, AuditSnap)> + Send> =
            if structural.is_empty() {
                let cells = collect_guest_attest_cells(
                    wb,
                    baseline,
                    &[],
                    &audit_state.dirty_cell_authors,
                    &kp.pubkey_hex,
                );
                if cells.is_empty() {
                    return None;
                }
                Box::new(move || cells)
            } else {
                let (wb, baseline) = (wb.clone(), Arc::clone(baseline));
                let structural: Vec<_> =
                    structural.iter().map(PendingStructuralOp::without_authors).collect();
                let dirty = Arc::clone(&audit_state.dirty_cell_authors);
                let my_pk = kp.pubkey_hex.clone();
                Box::new(move || {
                    let cells = collect_guest_attest_cells(&wb, &baseline, &structural, &dirty, &my_pk);
                    crate::recalc_sched::drop_large_workbook_and_collect(wb);
                    cells
                })
            };
        let (tx, rx) = std::sync::mpsc::channel();
        if crate::recalc_sched::bg_calc_worker_pool()
            .submit(move || {
                let my_cells = collect();
                if my_cells.is_empty() {
                    return;
                }
                let digest =
                    sheetcore::audit::author_contribution_digest(&doc_id, base_seq, &my_cells);
                let _ = tx.send((doc_uid, doc_id, base_seq, digest));
                if let Some(ctx) = wake {
                    ctx.request_repaint();
                }
            })
            .is_err()
        {
            return None;
        }
        Some(rx)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_verified_audit_sync_for(
        wb: &mut Workbook,
        audit_state: &mut DocAuditState,
        notice: &mut Option<NoticeBanner>,
        doc_uid: u64,
        rev_len: usize,
        arc: Arc<AuditLog>,
        ver: Option<AuditVerification>,
        verified_baseline: Option<Arc<Workbook>>,
        synced_event_seq: u64,
        had_concurrent_edits: bool,
    ) {
        arc.bind_workbook_sheets(wb);
        wb.audit.log = Some(arc);
        wb.audit.stripped_marker = None;
        wb.audit.parse_error = None;
        let Some(verified_baseline) = verified_baseline else {
            // `wb_snap` had uncommitted concurrent edits not yet covered by `arc.head_state_hash()`.
            // Keep existing `baseline` and all pending attributions/structural ops/steps intact.
            audit_state
                .audit_sync_verifier
                .last_accepted_cell_authors_id
                .take();
            audit_state.unmatched_sync_seq = Some(synced_event_seq);
            return;
        };
        audit_state.unmatched_sync_seq = None;
        replace_audit_baseline(&mut audit_state.baseline, Some(verified_baseline));
        if !had_concurrent_edits {
            if !audit_state.dirty_cell_authors.is_empty() {
                let old = std::mem::replace(
                    &mut audit_state.dirty_cell_authors,
                    Arc::new(DirtyCellAuthors::default()),
                );
                drop_dirty_cell_authors_arc(old);
            }
            audit_state.dirty_merge_authors.clear();
            audit_state.dirty_bulk_ops.clear();
            audit_state.pending_steps.clear();
            audit_state.redo_bulk_ops.clear();
            audit_state.settle_structural_ops(u64::MAX);
            audit_state.guest_attest_first_dirty = None;
            audit_state.guest_attest_last_dirty = None;
            audit_state.verification = ver;
            sync_audit_notice_for(notice, audit_state.verification.as_ref(), doc_uid);
            audit_state.rev_count_at_last_save = rev_len;
        } else {
            // Retain all local/remote edits made while async verification was in flight so they
            // are NEVER silently absorbed into the verified baseline.
            let synced_authors_id = audit_state.audit_sync_verifier.last_accepted_cell_authors_id.take();
            let fully_cleared = synced_authors_id.is_some_and(|id| {
                DirtyCellAuthors::detach_committed_snapshot(&mut audit_state.dirty_cell_authors, id)
            });
            if !fully_cleared
                && !audit_state.dirty_cell_authors.is_empty()
                && audit_state.dirty_cell_authors.total_entries_upper_bound()
                    <= MAX_UI_DIRTY_CELL_AUTHORS_RETAIN
                && let Some(base) = audit_state.baseline.as_deref()
            {
                retain_changed_cell_authors(
                    &mut audit_state.dirty_cell_authors,
                    wb,
                    base,
                    &audit_state.pending_structural_ops,
                );
            }
            audit_state
                .dirty_merge_authors
                .retain(|_, (seq, _)| *seq > synced_event_seq);
            audit_state
                .dirty_bulk_ops
                .retain(|e| e.seq > synced_event_seq);
            audit_state.pending_steps.retain(|s| s.seq > synced_event_seq);
            audit_state.settle_structural_ops(synced_event_seq);
            if !wb.dirty {
                audit_state.verification = ver;
                sync_audit_notice_for(notice, audit_state.verification.as_ref(), doc_uid);
            }
        }
    }

    // A solo workbook still has a cancellable choice until its next save.
    // Once another member is present both actions must publish the same chain.
    fn shared_audit_writer(&self) -> bool {
        self.net.as_ref().and_then(|n| n.host_peer_count()).is_some_and(|count| count > 1)
    }

    fn audit_mode_available(&self) -> bool {
        !self.doc.collab.room_lost && self.net.as_ref().is_none_or(|n| {
            n.hosting || (n.is_live() && n.supports_peer_eq_meta() && self.doc.collab.joined_doc)
        })
    }

    fn publish_shared_audit_choice(&mut self, strict: bool) {
        let name = self.app.my_name.clone();
        match self.handle_guest_audit_mode_request(&name, strict) {
            Ok(log) => {
                if let Some(net) = &self.net {
                    net.publish_audit_sync_arc(log);
                }
                self.status = if strict {
                    crate::i18n::pick("已为所有成员开启严格防篡改，请保存共享原件。", "Strict mode is on for everyone. Save the shared original.")
                } else {
                    crate::i18n::pick("已为所有成员开启编辑审计，请保存共享原件。", "Edit audit is on for everyone. Save the shared original.")
                }.into();
            }
            Err(reason) => self.set_status_warn(reason),
        }
    }

    /// 为当前工作簿显式开启编辑审计。
    /// - `strict == false`：普通编辑审计（兼容 WPS/Excel 交叉使用，外部修改温和记录不弹红警）；
    /// - `strict == true`：严格防篡改模式（外部修改、清除审计或策略降级均触发高危红警）。
    pub(crate) fn opt_in_audit_for_current_workbook(&mut self, strict: bool) {
        if !strict && self.doc.audit.audit_state.auto_enable_active(&self.wb)
            && self.doc.audit.audit_state.pending_strict_tamper_alert
        {
            self.status = crate::i18n::pick(
                "严格防篡改已勾选。要取消，请点击「改回普通审计」。",
                "Strict mode is pending. Select Use standard audit to cancel it.",
            ).into();
            return;
        }
        if let Some(log) = self.wb.audit.log.as_ref() {
            if strict && !log.is_strict_tamper_alert() {
                self.upgrade_audit_to_strict_for_current_workbook();
            } else {
                self.status = if log.is_strict_tamper_alert() {
                    crate::i18n::pick("当前工作簿已开启严格防篡改审计", "Strict audit is already enabled for this workbook").into()
                } else {
                    crate::i18n::pick("当前工作簿已开启编辑审计记录", "Edit audit is already enabled for this workbook").into()
                };
                self.open_audit_panel();
            }
            return;
        }
        if let Some(net) = self.net.as_ref().filter(|n| !n.hosting) {
            if self.doc.collab.room_lost || !net.is_live() || !self.doc.collab.joined_doc {
                self.set_status_warn(crate::i18n::pick("请等待协作连接就绪后再开启编辑审计", "Wait for the collaboration connection before enabling edit audit."));
                return;
            }
            if !net.supports_peer_eq_meta() {
                self.set_status_warn(crate::i18n::pick("协作者版本较旧，请升级客户端后再开启编辑审计", "Update CELLAN on all devices before enabling shared audit."));
                return;
            }
            if net.request_audit_mode(strict) {
                self.status = if strict {
                    crate::i18n::pick("正在同步严格防篡改审计设置…", "Syncing strict audit settings…").into()
                } else {
                    crate::i18n::pick("正在同步编辑审计设置…", "Syncing edit audit settings…").into()
                };
            } else {
                self.set_status_warn(crate::i18n::pick("编辑审计设置未同步，请检查协作连接", "Could not sync edit audit settings. Check the collaboration connection."));
            }
            return;
        }
        if self.shared_audit_writer() {
            self.publish_shared_audit_choice(strict);
            return;
        }
        if is_ooxml_audit_unsupported_path(self.wb.path.as_deref()) {
            self.status = crate::i18n::pick("当前文件格式不支持内嵌审计记录，请先「另存为」.xlsx 后再开启", "Save the workbook as .xlsx to enable embedded audit records.").into();
            return;
        }
        if !self.doc.audit.audit_state.can_opt_in(&self.wb) {
            self.status = crate::i18n::pick("当前文档存在防篡改高危异常或审计损坏，无法直接覆盖开启审计", "Audit records are damaged or a high-risk issue was detected. Cannot overwrite audit history.").into();
            return;
        }
        if self.doc.audit.audit_state.baseline.is_none() {
            self.doc.audit.audit_state.baseline = Some(Arc::new(self.wb.clone()));
        }
        self.doc.audit.audit_state.opt_in_enable = true;
        self.doc.audit.audit_state.auto_enable_disabled = false;
        self.doc.audit.audit_state.pending_strict_tamper_alert = strict;
        if self
            .doc
            .audit
            .audit_state
            .verification
            .as_ref()
            .is_some_and(|v| v.severity != AuditSeverity::Tampered)
        {
            self.doc.audit.audit_state.verification = None;
        }
        self.finish_post_mutation_effects(
            &sheetcore::tx::RecalcScope::None,
            false,
            false,
            false,
            None,
        );
        self.status = if strict {
            crate::i18n::pick("已勾选开启「严格防篡改审计」，按 Ctrl+S 保存为 .xlsx 后生效", "Strict audit selected. Press Ctrl+S to save as .xlsx and enable it.").into()
        } else {
            crate::i18n::pick("已勾选开启「编辑审计记录」（兼容 WPS/Excel），按 Ctrl+S 保存为 .xlsx 后生效", "Edit audit selected (WPS/Excel compatible). Press Ctrl+S to save as .xlsx and enable it.").into()
        };
    }

    /// 将当前已开启普通编辑审计的工作簿升级为「严格防篡改模式」（保存时签入链头并密码学锁定）
    pub(crate) fn upgrade_audit_to_strict_for_current_workbook(&mut self) {
        let Some(log) = self.wb.audit.log.as_ref() else {
            self.opt_in_audit_for_current_workbook(true);
            return;
        };
        if log.is_strict_tamper_alert() {
            self.status = crate::i18n::pick("当前工作簿已是严格防篡改模式", "This workbook already uses strict mode.").into();
            return;
        }
        if let Some(net) = self.net.as_ref().filter(|n| !n.hosting) {
            if self.doc.collab.room_lost || !net.is_live() || !self.doc.collab.joined_doc {
                self.set_status_warn(crate::i18n::pick("请等待协作连接就绪后再升级严格防篡改模式", "Wait for the collaboration connection before switching to strict mode."));
                return;
            }
            if !net.supports_peer_eq_meta() {
                self.set_status_warn(crate::i18n::pick("协作者版本较旧，请升级客户端后再启用严格防篡改模式", "Update CELLAN on all devices before switching to strict mode."));
                return;
            }
            if net.request_audit_mode(true) {
                self.status = crate::i18n::pick("正在同步严格防篡改模式…", "Syncing strict mode…").into();
            } else {
                self.set_status_warn(crate::i18n::pick("严格防篡改设置未同步，请检查协作连接", "Could not sync strict mode. Check the collaboration connection."));
            }
            return;
        }
        if self.shared_audit_writer() {
            self.publish_shared_audit_choice(true);
            return;
        }
        if !self.doc.audit.audit_state.can_upgrade_to_strict(&self.wb) {
            self.status = crate::i18n::pick("当前文档存在高危异常或已待保存升级，无法重复升级", "Strict mode is already pending or the audit has high-risk issues.").into();
            return;
        }
        self.doc.audit.audit_state.pending_upgrade_strict = true;
        self.finish_post_mutation_effects(
            &sheetcore::tx::RecalcScope::None,
            false,
            false,
            false,
            None,
        );
        self.status = crate::i18n::pick("已标记升级为「严格防篡改模式」，按 Ctrl+S 保存后密码学锁定生效", "Strict mode pending. Press Ctrl+S to save and lock strict mode.").into();
    }

    /// 宿主响应 Gen 6 协作访客发来的开启编辑审计或升级严格防篡改请求，
    /// 校验后签发审计基线/升级提交并返回最新 `AuditLog` 由协作传输层全员发布。
    pub(crate) fn handle_guest_audit_mode_request(
        &mut self,
        name: &str,
        strict: bool,
    ) -> Result<Arc<AuditLog>, String> {
        if self.tasks.saving.is_some() {
            return Err("正在保存共享原件，请稍后再试".into());
        }
        // A choice made before joining may still own unsaved edits and a
        // baseline. Creating a new genesis here would discard both.
        let audit = &self.doc.audit.audit_state;
        if audit.auto_enable_active(&self.wb) || audit.pending_upgrade_strict {
            return Err(crate::i18n::pick(
                "已有待保存的审计设置。请先按 Ctrl+S 保存共享原件，再确认审计模式。",
                "An audit setting is pending. Press Ctrl+S to save the shared original, then check the audit mode.",
            ).into());
        }
        if let Some(existing) = self.wb.audit.log.clone() {
            if !strict || existing.is_strict_tamper_alert() {
                return Ok(existing);
            }
            if !self.doc.audit.audit_state.can_upgrade_to_strict(&self.wb) {
                return Err("当前文档存在高危异常或已待升级，无法升级严格防篡改模式".into());
            }
            self.audit_sync_undo_steps();
            let kp = self.ensure_audit_keypair()?;
            let committer = audit_store::current_author(&self.app.my_name, &kp);
            let normalize_author = |au: &AuditAuthor| -> AuditAuthor {
                normalize_dirty_author(au, &committer).clone()
            };
            let cur_state_hash = sheetcore::audit::workbook_state_hash(&self.wb);
            let existing_head_hash = existing.head_state_hash();
            let state_changed = match existing_head_hash {
                Some(exp) if !sheetcore::audit::is_v2_state_hash(exp) => {
                    !sheetcore::audit::workbook_state_hash_matches(&self.wb, exp)
                }
                Some(exp) => exp != cur_state_hash.as_str(),
                None => true,
            };
            let mut bulk_ops: Vec<(String, AuditAuthor, String, String)> = self
                .doc
                .audit
                .audit_state
                .dirty_bulk_ops
                .iter()
                .map(|b| {
                    (
                        resolve_bulk_op_sheet_name(&self.wb, b),
                        normalize_author(&b.author),
                        b.kind.clone(),
                        b.summary.clone(),
                    )
                })
                .collect();
            bulk_ops.push((
                "(工作簿)".into(),
                committer.clone(),
                "升级严格防篡改".into(),
                format!("协作成员「{name}」已升级为严格防篡改模式：外部软件修改或清除审计记录将触发高危红警"),
            ));
            let structural_ops: Vec<(String, AuditAuthor, AxisStep)> =
                structural_op_tuples(&self.wb, &self.doc.audit.audit_state.pending_structural_ops)
                    .into_iter()
                    .map(|(sname, au, op)| (sname, normalize_author(&au), op))
                    .collect();
            let merge_attributions: HashMap<(u64, (u32, u32, u32, u32)), AuditAuthor> = self
                .doc
                .audit
                .audit_state
                .dirty_merge_authors
                .iter()
                .map(|(&k, (_, au))| (k, normalize_author(au)))
                .collect();
            let steps: Vec<sheetcore::audit_ops::OpStep> = self
                .doc
                .audit
                .audit_state
                .pending_steps
                .iter()
                .map(|s| {
                    let mut step = self.doc.audit.audit_state.with_structural_before(s);
                    step.author = normalize_author(&step.author);
                    if let Some(sh) = self.wb.sheets.iter().find(|sh| sh.identity == s.sheet_id) {
                        step.sheet_name.clone_from(&sh.name);
                    }
                    step
                })
                .collect();
            let co_signers: Vec<PeerAttestationInput> = self
                .doc
                .audit
                .audit_state
                .peer_attestations
                .values()
                .map(|(_, att)| att.clone())
                .collect();
            let external_gap_hash = self.doc.audit.audit_state.pending_external_gap.clone();
            let now_ms = sheetcore::revision::now_ms();
            let mut upgraded = (*existing).clone();
            upgraded.staged_steps = steps;
            upgraded.set_strict_tamper_alert();
            let commit_ts = now_ms.max(upgraded.head().map(|c| c.ts_ms).unwrap_or(0));
            let action = format!("升级严格防篡改（{name}请求）");
            if let Some(base) = self.doc.audit.audit_state.baseline.as_deref() {
                let cell_attributions = self
                    .doc
                    .audit
                    .audit_state
                    .dirty_cell_authors
                    .materialize_non_committer_map(&committer);
                upgraded
                    .append_commit_from_diff_with_state_hash(
                        base,
                        &self.wb,
                        cur_state_hash,
                        committer,
                        &kp,
                        &action,
                        &cell_attributions,
                        &merge_attributions,
                        &bulk_ops,
                        &structural_ops,
                        &co_signers,
                        external_gap_hash,
                        commit_ts,
                        true,
                    )
                    .map_err(|e| format!("升级严格防篡改失败：{e:#}"))?;
            } else if state_changed {
                return Err(
                    "当前工作簿有未保存改动且缺少审计基线，请先保存共享原件再升级严格防篡改模式"
                        .into(),
                );
            } else {
                let mut delta = sheetcore::audit::PendingAuditDelta::default();
                for (sname, au, kind, summary) in &bulk_ops {
                    delta.bulk_ops.push((
                        sname.clone(),
                        au.clone(),
                        kind.clone(),
                        summary.clone(),
                        String::new(),
                    ));
                }
                delta.structural_ops.extend(structural_ops);
                for sh in &self.wb.sheets {
                    delta.sheet_bindings.push(sheetcore::audit::SheetAuditBinding {
                        identity: sh.identity,
                        audit_slot_hint: sh.audit_sheet_idx,
                        old_name: sh.audit_sheet_idx.map(|_| sh.name.clone()),
                        new_name: sh.name.clone(),
                    });
                }
                upgraded
                    .append_commit_with_state_hash(
                        &self.wb,
                        cur_state_hash,
                        committer,
                        &kp,
                        &action,
                        &delta,
                        &co_signers,
                        external_gap_hash,
                        commit_ts,
                    )
                    .map_err(|e| format!("升级严格防篡改失败：{e:#}"))?;
            }
            audit_store::archive_folded(&mut upgraded);
            let arc = upgraded.into_shared();
            for sh in self.wb.sheets.iter_mut() {
                sh.audit_sheet_idx = arc.resolve_sheet_slot_by_name(&sh.name);
            }
            self.wb.audit.log = Some(arc.clone());
            self.wb.audit.stripped_marker = None;
            self.wb.audit.parse_error = None;
            self.doc.audit.audit_state.pending_upgrade_strict = false;
            replace_audit_baseline(
                &mut self.doc.audit.audit_state.baseline,
                Some(into_audit_baseline_arc(self.wb.clone())),
            );
            if !self.doc.audit.audit_state.dirty_cell_authors.is_empty() {
                let old = std::mem::replace(
                    &mut self.doc.audit.audit_state.dirty_cell_authors,
                    Arc::new(DirtyCellAuthors::default()),
                );
                drop_dirty_cell_authors_arc(old);
            }
            self.doc.audit.audit_state.dirty_merge_authors.clear();
            self.doc.audit.audit_state.dirty_bulk_ops.clear();
            self.doc.audit.audit_state.pending_steps.clear();
            self.doc.audit.audit_state.redo_bulk_ops.clear();
            self.doc.audit.audit_state.settle_structural_ops(u64::MAX);
            self.doc.audit.audit_state.peer_attestations.clear();
            self.doc.audit.audit_state.pending_external_gap = None;
            self.doc.audit.audit_state.guest_attest_first_dirty = None;
            self.doc.audit.audit_state.guest_attest_last_dirty = None;
            self.doc.audit.audit_state.verification =
                Some(arc.verify_against_workbook(&self.wb));
            self.finish_post_mutation_effects(
                &sheetcore::tx::RecalcScope::None,
                false,
                false,
                false,
                None,
            );
            self.status = format!("协作成员「{name}」已升级为严格防篡改模式");
            return Ok(arc);
        }
        if is_ooxml_audit_unsupported_path(self.wb.path.as_deref()) {
            return Err(
                "当前文件格式不支持内嵌审计记录，请先将共享原件另存为 .xlsx 后再开启".into(),
            );
        }
        if !self.doc.audit.audit_state.can_opt_in(&self.wb) {
            return Err("当前文档存在防篡改高危异常或审计损坏，无法直接开启审计".into());
        }
        let kp = self.ensure_audit_keypair()?;
        let author = audit_store::current_author(&self.app.my_name, &kp);
        let log = AuditLog::enable_with_policy(
            &self.wb,
            author,
            &kp,
            sheetcore::revision::now_ms(),
            strict,
        )
        .map_err(|e| format!("开启防篡改审计失败：{e:#}"))?;
        let arc = log.into_shared();
        for sh in self.wb.sheets.iter_mut() {
            sh.audit_sheet_idx = arc.resolve_sheet_slot_by_name(&sh.name);
        }
        self.wb.audit.log = Some(arc.clone());
        self.wb.audit.stripped_marker = None;
        self.wb.audit.parse_error = None;
        self.wb.audit.strip_on_save = false;
        self.doc.audit.audit_state.opt_in_enable = false;
        self.doc.audit.audit_state.auto_enable_disabled = false;
        self.doc.audit.audit_state.pending_strict_tamper_alert = false;
        self.doc.audit.audit_state.pending_upgrade_strict = false;
        replace_audit_baseline(
            &mut self.doc.audit.audit_state.baseline,
            Some(into_audit_baseline_arc(self.wb.clone())),
        );
        if !self.doc.audit.audit_state.dirty_cell_authors.is_empty() {
            let old = std::mem::replace(
                &mut self.doc.audit.audit_state.dirty_cell_authors,
                Arc::new(DirtyCellAuthors::default()),
            );
            drop_dirty_cell_authors_arc(old);
        }
        self.doc.audit.audit_state.dirty_merge_authors.clear();
        self.doc.audit.audit_state.dirty_bulk_ops.clear();
        self.doc.audit.audit_state.pending_steps.clear();
        self.doc.audit.audit_state.redo_bulk_ops.clear();
        clear_pending_structural_ops(&mut self.doc.audit.audit_state.pending_structural_ops);
        clear_pending_structural_ops(&mut self.doc.audit.audit_state.redo_structural_ops);
        self.doc.audit.audit_state.saved_structural_ops.clear();
        self.doc.audit.audit_state.popped_structural_ops.clear();
        self.doc.audit.audit_state.peer_attestations.clear();
        self.doc.audit.audit_state.pending_external_gap = None;
        self.doc.audit.audit_state.guest_attest_first_dirty = None;
        self.doc.audit.audit_state.guest_attest_last_dirty = None;
        self.doc.audit.audit_state.step_cursor = self.undo.checkpoint();
        self.doc.audit.audit_state.verification =
            Some(arc.verify_against_workbook(&self.wb));
        self.finish_post_mutation_effects(
            &sheetcore::tx::RecalcScope::None,
            false,
            false,
            false,
            None,
        );
        self.status = if strict {
            format!("协作成员「{name}」已开启严格防篡改审计")
        } else {
            format!("协作成员「{name}」已开启编辑审计记录")
        };
        Ok(arc)
    }

    /// 为当前工作簿显式写入创世提交 #1（供单测使用，默认普通审计模式）
    #[cfg(test)]
    pub(crate) fn enable_audit_for_current_workbook(&mut self) {
        self.enable_audit_for_current_workbook_with_policy(false);
    }

    /// 为当前工作簿显式写入严格防篡改创世提交 #1（供单测使用）
    #[cfg(test)]
    pub(crate) fn enable_strict_audit_for_current_workbook(&mut self) {
        self.enable_audit_for_current_workbook_with_policy(true);
    }

    #[cfg(test)]
    fn enable_audit_for_current_workbook_with_policy(&mut self, strict: bool) {
        if self.wb.audit.log.is_some() {
            self.status = "当前工作簿已开启编辑审计记录（开启后不可关闭）".into();
            self.open_audit_panel();
            return;
        }
        if self.net.as_ref().is_some_and(|n| !n.hosting) {
            self.opt_in_audit_for_current_workbook(strict);
            return;
        }
        if let Some(p) = self.wb.path.as_ref() {
            let is_xls = p
                .extension()
                .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("xls"));
            if is_xls {
                self.status = "老格式 .xls 不支持内嵌防篡改审计，请先「另存为」.xlsx 后再开启".into();
                return;
            }
        }
        let kp = match self.ensure_audit_keypair() {
            Ok(kp) => kp,
            Err(e) => {
                self.status = e;
                return;
            }
        };
        let author = audit_store::current_author(&self.app.my_name, &kp);
        match AuditLog::enable_with_policy(
            &self.wb,
            author,
            &kp,
            sheetcore::revision::now_ms(),
            strict,
        ) {
            Ok(log) => {
                let arc = log.into_shared();
                arc.bind_workbook_sheets(&mut self.wb);
                self.wb.audit.log = Some(arc.clone());
                self.wb.audit.stripped_marker = None;
                self.wb.audit.parse_error = None;
                self.wb.audit.strip_on_save = false;
                self.wb.dirty = true;
                self.doc.audit.audit_state.baseline = Some(Arc::new(self.wb.clone()));
                if !self.doc.audit.audit_state.dirty_cell_authors.is_empty() {
                    self.doc.audit.audit_state.dirty_cell_authors =
                        Arc::new(DirtyCellAuthors::default());
                }
                self.doc.audit.audit_state.dirty_merge_authors.clear();
                self.doc.audit.audit_state.dirty_bulk_ops.clear();
                self.doc.audit.audit_state.pending_steps.clear();
                self.doc.audit.audit_state.redo_bulk_ops.clear();
                self.doc.audit.audit_state.pending_structural_ops.clear();
                self.doc.audit.audit_state.redo_structural_ops.clear();
                self.doc.audit.audit_state.pending_external_gap = None;
                self.doc.audit.audit_state.verification = Some(arc.verify_against_workbook(&self.wb));
                if let Some(net) = self.net.as_ref().filter(|n| n.hosting) {
                    net.publish_audit_sync_arc(Arc::clone(&arc));
                }
                self.status = "已开启编辑审计记录（创世基线 #1 已生成，请按 Ctrl+S 保存生效）".into();
                self.dialogs.review.rev_open = true;
            }
            Err(e) => {
                self.status = format!("开启防篡改审计失败：{e:#}");
            }
        }
    }

    /// 轻量获取当前本机作者：若密钥尚未加载且工作簿处于默认开启待首次保存态，
    /// 先返回占位作者（避免纯内存编辑触发 DPAPI 盘读写），保存前由 `prepare_audit_save_ctx_for` 补全真实公钥与签名。
    fn local_audit_author_lightweight(&mut self) -> Option<AuditAuthor> {
        if self.wb.audit.log.is_some() {
            return self.my_audit_author();
        }
        if let Some(kp) = self.app.audit_keypair.as_ref() {
            return Some(audit_store::current_author(&self.app.my_name, kp));
        }
        Some(AuditAuthor {
            display_name: self.app.my_name.clone(),
            ..Default::default()
        })
    }

    /// 本地单元格编辑归属登记（默认开启时亦跟踪纯格式变更与协作联署）
    pub(crate) fn audit_note_local_deltas(&mut self, label: &str, deltas: &[sheetcore::undo::CellDelta]) {
        if !self.doc.audit.audit_state.tracking_active(&self.wb) || deltas.is_empty() {
            return;
        }
        let Some(author) = self.local_audit_author_lightweight() else {
            return;
        };
        let mut only_style = true;
        if let Some(first_pos) = deltas
            .iter()
            .position(|d| d.before.value != d.after.value || d.before.formula != d.after.formula)
        {
            only_style = false;
            let map = DirtyCellAuthors::fork_or_mut(&mut self.doc.audit.audit_state.dirty_cell_authors);
            if map.is_empty() {
                map.reserve(deltas.len().saturating_sub(first_pos));
            }
            let idx = map.intern_author(&author);
            for d in &deltas[first_pos..] {
                if d.before.value != d.after.value || d.before.formula != d.after.formula {
                    if let Some(sh) = self.wb.sheets.get(d.sheet) {
                        map.insert_idx((sh.identity, d.row, d.col), idx);
                    }
                }
            }
        }
        if only_style {
            let first_sh = deltas.first().and_then(|d| self.wb.sheets.get(d.sheet));
            let sheet_id = first_sh.map(|s| s.identity);
            let sheet_name = first_sh.map(|s| s.name.clone()).unwrap_or_default();
            let first = &deltas[0];
            let (mut r1, mut c1, mut r2, mut c2) = (first.row, first.col, first.row, first.col);
            for d in deltas {
                r1 = r1.min(d.row);
                c1 = c1.min(d.col);
                r2 = r2.max(d.row);
                c2 = c2.max(d.col);
            }
            let range = if (r1, c1) == (r2, c2) {
                sheetcore::model::cell_name(r1, c1)
            } else {
                format!(
                    "{}:{}",
                    sheetcore::model::cell_name(r1, c1),
                    sheetcore::model::cell_name(r2, c2)
                )
            };
            let undo_id = self.undo.top_undo_id();
            self.doc.audit.audit_state.push_bulk_op(
                undo_id,
                sheet_id,
                sheet_name,
                author,
                "格式变更",
                format!("{label} {range}（{} 格）", deltas.len()),
            );
        } else if self.net.as_ref().is_some_and(|n| !n.hosting) {
            // 协作访客提交单元格时仅 O(1) 标记待联署，避免每次 Enter 都同步遍历全量脏格并执行
            // SHA-256 / CNG ECDSA P-256 签名；由 `poll_audit_async_with_ctx` 在停手 500ms 后
            // 后台计算摘要并发送，请求宿主保存前仍由 `guest_send_audit_attest_before_save()` 同步补齐。
            let now = std::time::Instant::now();
            self.doc.audit.audit_state.guest_attest_first_dirty.get_or_insert(now);
            self.doc.audit.audit_state.guest_attest_last_dirty = Some(now);
        }
    }

    /// 仅按 CoW 页级/列块级 `Arc::ptr_eq` 快路径全量归属值/公式发生变更的单元格，并置访客待联署标记。
    /// 返回本次发生值/公式变更的单元格数量（纯样式批改返回 0）。
    pub(crate) fn audit_note_local_cow_cells_only(
        &mut self,
        sheet_idx: usize,
        before: &sheetcore::Sheet,
    ) -> usize {
        if !self.doc.audit.audit_state.tracking_active(&self.wb) {
            return 0;
        }
        let Some(author) = self.local_audit_author_lightweight() else {
            return 0;
        };
        let Some(sh) = self.wb.sheets.get(sheet_idx) else {
            return 0;
        };
        let sheet_id = sh.identity;
        let mut changed_cells = 0usize;
        let mut author_idx: Option<u16> = None;
        let limit = if self.audit_edits_all_mine(&author) { SOLO_CELL_AUTHOR_LIMIT } else { usize::MAX };
        sheetcore::audit::for_each_changed_cell(before, sh, |r, c| {
            if changed_cells >= limit {
                changed_cells += 1;
                return;
            }
            let map = DirtyCellAuthors::fork_or_mut(&mut self.doc.audit.audit_state.dirty_cell_authors);
            let idx = *author_idx.get_or_insert_with(|| map.intern_author(&author));
            map.insert_idx((sheet_id, r, c), idx);
            changed_cells += 1;
        });
        if changed_cells > 0 && self.net.as_ref().is_some_and(|n| !n.hosting) {
            let now = std::time::Instant::now();
            self.doc.audit.audit_state.guest_attest_first_dirty.get_or_insert(now);
            self.doc.audit.audit_state.guest_attest_last_dirty = Some(now);
        }
        changed_cells
    }

    /// 只有本人在编辑时，没登记的格子保存时本来就算在本人名下，不必逐格记录。
    fn audit_edits_all_mine(&self, author: &AuditAuthor) -> bool {
        self.net.is_none()
            && !self.doc.audit.audit_state.dirty_cell_authors.has_other_authors(author)
    }

    /// 本地大批量 CoW 单表编辑（粘贴/排序/去重/填充/导入，可能超过 200 格采样上限）全量审计归属：
    /// 利用页级/列块级 `Arc::ptr_eq` 快路径精确登记所有发生值/公式变更的单元格（绝不按 200 格截断），
    /// 若纯样式改动则按当前 `undo.top_undo_id()` 登记单条批量格式摘要，并在访客侧标记待联署。
    pub(crate) fn audit_note_local_cow_sheet_diff(
        &mut self,
        label: &str,
        sheet_idx: usize,
        before: &sheetcore::Sheet,
        sample: &[sheetcore::undo::CellDelta],
        total: usize,
    ) {
        if !self.doc.audit.audit_state.tracking_active(&self.wb) {
            return;
        }
        let top_id = self.undo.top_undo_id();
        let changed_cells = match self
            .tasks
            .last_cow_audit_undo
            .take_if(|(id, _)| Some(*id) == top_id)
        {
            Some((_, n)) => n,
            None => self.audit_note_local_cow_cells_only(sheet_idx, before),
        };
        if changed_cells == 0 && (!sample.is_empty() || total > 0) {
            let Some(author) = self.local_audit_author_lightweight() else {
                return;
            };
            let Some(sh) = self.wb.sheets.get(sheet_idx) else {
                return;
            };
            let sheet_id = sh.identity;
            let sheet_name = sh.name.clone();
            let range = if let Some(first) = sample.first() {
                let (mut r1, mut c1, mut r2, mut c2) = (first.row, first.col, first.row, first.col);
                for d in sample {
                    r1 = r1.min(d.row);
                    c1 = c1.min(d.col);
                    r2 = r2.max(d.row);
                    c2 = c2.max(d.col);
                }
                if (r1, c1) == (r2, c2) {
                    sheetcore::model::cell_name(r1, c1)
                } else {
                    format!(
                        "{}:{}",
                        sheetcore::model::cell_name(r1, c1),
                        sheetcore::model::cell_name(r2, c2)
                    )
                }
            } else {
                String::new()
            };
            let count = total.max(sample.len());
            let undo_id = self.undo.top_undo_id();
            self.doc.audit.audit_state.push_bulk_op(
                undo_id,
                Some(sheet_id),
                sheet_name,
                author,
                "格式变更",
                if range.is_empty() {
                    format!("{label}（{count} 格）")
                } else {
                    format!("{label} {range}（{count} 格）")
                },
            );
        }
    }

    /// 本地跨表批量按键归属（如「全部替换」修改超过 200 格）：
    /// 逐格登记所有 `keys` 中值/公式相对 `before` 发生变更的单元格；纯样式替换按工作表登记格式摘要。
    pub(crate) fn audit_note_local_sheet_keys_diff<'a>(
        &mut self,
        label: &str,
        before: &Workbook,
        sheets_keys: impl IntoIterator<Item = (usize, &'a [(u32, u32)])>,
        sample: &[sheetcore::undo::CellDelta],
        total: usize,
    ) {
        if !self.doc.audit.audit_state.tracking_active(&self.wb) {
            return;
        }
        let Some(author) = self.local_audit_author_lightweight() else {
            return;
        };
        let mut changed_cells = 0usize;
        let mut author_idx: Option<u16> = None;
        let mut first_sheet: Option<(u64, String)> = None;
        for (si, keys) in sheets_keys {
            let Some(after_sh) = self.wb.sheets.get(si) else {
                continue;
            };
            let before_sh = before.sheets.get(si);
            let sheet_id = after_sh.identity;
            if first_sheet.is_none() && !keys.is_empty() {
                first_sheet = Some((sheet_id, after_sh.name.clone()));
            }
            for &(r, c) in keys {
                let b_val = before_sh.and_then(|s| s.get_view(r, c));
                let a_val = after_sh.get_view(r, c);
                let changed = match (b_val, a_val) {
                    (Some(bv), Some(av)) => bv.value() != av.value() || bv.formula() != av.formula(),
                    (None, Some(_)) | (Some(_), None) => true,
                    (None, None) => false,
                };
                if changed {
                    let map = DirtyCellAuthors::fork_or_mut(
                        &mut self.doc.audit.audit_state.dirty_cell_authors,
                    );
                    let idx = *author_idx.get_or_insert_with(|| map.intern_author(&author));
                    map.insert_idx((sheet_id, r, c), idx);
                    changed_cells += 1;
                }
            }
        }
        if changed_cells > 0 {
            if self.net.as_ref().is_some_and(|n| !n.hosting) {
                let now = std::time::Instant::now();
                self.doc.audit.audit_state.guest_attest_first_dirty.get_or_insert(now);
                self.doc.audit.audit_state.guest_attest_last_dirty = Some(now);
            }
        } else if !sample.is_empty() || total > 0 {
            let (sheet_id, sheet_name) = first_sheet.map_or_else(
                || {
                    let sh = sample.first().and_then(|d| self.wb.sheets.get(d.sheet));
                    (sh.map(|s| s.identity), sh.map(|s| s.name.clone()).unwrap_or_default())
                },
                |(id, name)| (Some(id), name),
            );
            let count = total.max(sample.len());
            let undo_id = self.undo.top_undo_id();
            self.doc.audit.audit_state.push_bulk_op(
                undo_id,
                sheet_id,
                sheet_name,
                author,
                "格式变更",
                format!("{label}（{count} 格）"),
            );
        }
    }

    /// 本地批量 CoW 样式操作（如 `A1:A1025` 大选区改百分比、整行整列格式、格式刷、清除格式）登记审计摘要
    pub(crate) fn audit_note_style_rects(
        &mut self,
        label: &str,
        sheet_idx: usize,
        rects: &[(u32, u32, u32, u32)],
        undo_id: Option<u64>,
    ) {
        if !self.doc.audit.audit_state.tracking_active(&self.wb) || rects.is_empty() {
            return;
        }
        let Some(sh) = self.wb.sheets.get(sheet_idx) else {
            return;
        };
        let sheet_id = sh.identity;
        let sheet_name = sh.name.clone();
        let Some(author) = self.local_audit_author_lightweight() else {
            return;
        };
        let (mut r1, mut c1, mut r2, mut c2) = rects[0];
        let mut total_cells: u64 = 0;
        for &(a, b, c, d) in rects {
            r1 = r1.min(a);
            c1 = c1.min(b);
            r2 = r2.max(c);
            c2 = c2.max(d);
            total_cells = total_cells.saturating_add(
                (c.saturating_sub(a) as u64 + 1).saturating_mul(d.saturating_sub(b) as u64 + 1),
            );
        }
        let range = if (r1, c1) == (r2, c2) {
            sheetcore::model::cell_name(r1, c1)
        } else {
            format!(
                "{}:{}",
                sheetcore::model::cell_name(r1, c1),
                sheetcore::model::cell_name(r2, c2)
            )
        };
        if let Some(undo_id) = undo_id {
            self.doc.audit.audit_state.note_step_hint(StepHint {
                undo_id,
                area: Some((r1, c1, r2, c2)),
                cells: total_cells,
                detail: String::new(),
            });
        }
        self.doc.audit.audit_state.push_bulk_op(
            undo_id,
            Some(sheet_id),
            sheet_name,
            author,
            "格式变更",
            format!("{label} {range}（{total_cells} 格）"),
        );
    }

    /// 远端协作样式/轴样式等批量操作登记审计摘要（精确归属协作访客，不再漏记）
    pub(crate) fn audit_note_remote_bulk(
        &mut self,
        site: u32,
        sheet_idx: usize,
        kind: &str,
        summary: String,
    ) {
        if !self.doc.audit.audit_state.tracking_active(&self.wb) {
            return;
        }
        let Some(sh) = self.wb.sheets.get(sheet_idx) else {
            return;
        };
        let sheet_id = sh.identity;
        let sheet_name = sh.name.clone();
        let author = self.audit_author_for_site(site);
        self.doc.audit.audit_state
            .push_bulk_op(None, Some(sheet_id), sheet_name, author, kind, summary);
    }

    /// 本地或远端协作合并/取消合并操作归属登记（使净差中的合并变更精确归属真实操作者）
    pub(crate) fn audit_note_merge(
        &mut self,
        site: Option<u32>,
        sheet_idx: usize,
        rect: (u32, u32, u32, u32),
    ) {
        if !self.doc.audit.audit_state.tracking_active(&self.wb) {
            return;
        }
        let Some(sh) = self.wb.sheets.get(sheet_idx) else {
            return;
        };
        let sheet_id = sh.identity;
        let author = match site {
            Some(s) => self.audit_author_for_site(s),
            None => self.local_audit_author_lightweight().unwrap_or_else(|| AuditAuthor {
                display_name: self.app.my_name.clone(),
                ..Default::default()
            }),
        };
        self.doc.audit.audit_state.record_merge_author(sheet_id, rect, author);
    }

    /// 协作事务（排序、去重、粘贴、单元格位移及其撤销重做）实际改动的格子，按发起人登记。
    pub(crate) fn audit_note_room_cells(&mut self, site: u32, cells: &[(usize, u32, u32)]) {
        if cells.is_empty() || !self.doc.audit.audit_state.tracking_active(&self.wb) {
            return;
        }
        let author = if self.net.as_ref().is_some_and(|n| n.site == site) {
            self.local_audit_author_lightweight()
        } else {
            Some(self.audit_author_for_site(site))
        };
        let Some(author) = author else {
            return;
        };
        let map = DirtyCellAuthors::fork_or_mut(&mut self.doc.audit.audit_state.dirty_cell_authors);
        let idx = map.intern_author(&author);
        for &(si, r, c) in cells {
            if let Some(sh) = self.wb.sheets.get(si) {
                map.insert_idx((sh.identity, r, c), idx);
            }
        }
    }

    /// 远端协作单元格编辑归属登记
    pub(crate) fn audit_note_remote_ops(&mut self, ops: &[sheetcore::sync::Op]) {
        if !self.doc.audit.audit_state.tracking_active(&self.wb) || ops.is_empty() {
            return;
        }
        let mut last_site_idx: Option<(u32, u16)> = None;
        for op in ops {
            let Some(sh) = self.wb.sheets.get(op.sheet) else {
                continue;
            };
            let sheet_id = sh.identity;
            let idx = if let Some((site, cached_idx)) = last_site_idx
                && site == op.site
            {
                cached_idx
            } else {
                let author = self.audit_author_for_site(op.site);
                let i = DirtyCellAuthors::fork_or_mut(
                    &mut self.doc.audit.audit_state.dirty_cell_authors,
                )
                .intern_author(&author);
                last_site_idx = Some((op.site, i));
                i
            };
            DirtyCellAuthors::fork_or_mut(&mut self.doc.audit.audit_state.dirty_cell_authors)
                .insert_idx((sheet_id, op.row, op.col), idx);
        }
    }

    /// 远端或本地结构变动（插删行列）登记：
    /// 不再提前改写内存中的 `wb.audit.log.blame`，改为记录在 `pending_structural_ops` 中，
    /// 支持 Ctrl+Z / Ctrl+Y 完整回滚，并在保存签名时仅对最终留存的结构变更平移 Blame 与写入摘要。
    pub(crate) fn audit_note_structural(
        &mut self,
        site: Option<u32>,
        sheet_idx: usize,
        op: &sheetcore::structural::Structural,
        undo_id: Option<u64>,
    ) {
        self.audit_track_structural(site, sheet_idx, &op.clone().into(), undo_id);
        if site.is_some() || !self.doc.audit.audit_state.tracking_active(&self.wb) {
            return; // 他人的插删行列由协作回调登记步骤
        }
        let detail = op.label();
        match undo_id {
            Some(undo_id) => self.doc.audit.audit_state.note_step_hint(StepHint {
                undo_id,
                area: None,
                cells: 0,
                detail,
            }),
            // 表太大、无法撤销的插删不进撤销栈，直接登记。
            None => {
                let author = self.local_audit_author_lightweight();
                let (kind, _) = detail.split_once(' ').unwrap_or((&detail, ""));
                let kind = format!("{kind}行列");
                self.push_audit_step(author, sheet_idx, kind, None, 0, detail);
            }
        }
    }

    fn audit_track_structural(
        &mut self,
        site: Option<u32>,
        sheet_idx: usize,
        op: &AxisStep,
        undo_id: Option<u64>,
    ) {
        if !self.doc.audit.audit_state.tracking_active(&self.wb) {
            return;
        }
        let Some(sh) = self.wb.sheets.get(sheet_idx) else {
            return;
        };
        let sheet_id = sh.identity;
        let sheet_name = sh.name.clone();
        let author = match site {
            Some(s) => self.audit_author_for_site(s),
            None => self.local_audit_author_lightweight().unwrap_or_else(|| AuditAuthor {
                display_name: self.app.my_name.clone(),
                ..Default::default()
            }),
        };
        // 平移未落盘单元格归属坐标：
        // - 若无任何脏格受该结构操作影响，直接共享原 Arc（零分配、零拷贝）；
        // - 远端无 undo_id 且无并发保存持有时，`Arc::try_unwrap` 就地重排紧凑 u16 索引表；
        // - 本地有 undo_id 时仅留存 `prev_dirty_cell_authors`（共享 `authors` 字典、零 String 克隆），
        //   且当前活动 `dirty_cell_authors` 保持强引用计数为 1，后续单元格编辑无需再触发 CoW 整表克隆。
        let old = std::mem::take(&mut self.doc.audit.audit_state.dirty_cell_authors);
        let prev_authors = if old.is_empty() || !old.any_affected_by_structural(sheet_id, op) {
            let prev = undo_id.map(|_| Arc::clone(&old));
            self.doc.audit.audit_state.dirty_cell_authors = old;
            prev
        } else if undo_id.is_some() {
            let shifted = Arc::new(old.shifted_structural(sheet_id, op));
            self.doc.audit.audit_state.dirty_cell_authors = shifted;
            Some(old)
        } else {
            let shifted = match Arc::try_unwrap(old) {
                Ok(mut owned) => {
                    owned.shift_structural_in_place(sheet_id, op);
                    Arc::new(owned)
                }
                Err(shared) => Arc::new(shared.shifted_structural(sheet_id, op)),
            };
            self.doc.audit.audit_state.dirty_cell_authors = shifted;
            None
        };
        let seq = self.doc.audit.audit_state.alloc_seq();
        if undo_id.is_some() {
            self.doc.audit.audit_state.redo_structural_ops.clear();
        }
        self.doc.audit.audit_state.pending_structural_ops.push(PendingStructuralOp {
            seq,
            undo_id,
            sheet_id,
            sheet_name,
            author,
            op: op.clone(),
            prev_dirty_cell_authors: prev_authors,
            reverses_saved: false,
            undone_seq: 0,
        });
    }

    fn push_audit_step(
        &mut self,
        author: Option<AuditAuthor>,
        sheet_idx: usize,
        action: String,
        area: Option<(u32, u32, u32, u32)>,
        cells: u64,
        detail: String,
    ) {
        let (Some(author), Some(sh)) = (author, self.wb.sheets.get(sheet_idx)) else { return };
        let step = sheetcore::audit_ops::OpStep {
            ts_ms: sheetcore::revision::now_ms(),
            author,
            sheet_name: sh.name.clone(),
            action,
            area,
            cells,
            detail,
            structural_before: 0,
            merged: 1,
        };
        let sheet_id = sh.identity;
        self.doc.audit.audit_state.push_step(None, sheet_id, step, false);
    }

    /// 从撤销栈取走新增动作登记为操作步骤。所有可撤销的编辑都会进撤销栈，
    /// 因此排序、合并、图表、改表名等无需各自登记。没有新动作时只比较一次计数器。
    pub(crate) fn audit_sync_undo_steps(&mut self) {
        Self::audit_sync_undo_steps_for(
            &self.wb,
            &self.undo,
            &mut self.doc.audit.audit_state,
            &self.app.my_name,
            self.app.audit_keypair.as_ref(),
        );
    }

    /// 无须持有整应用借用即可为活动或后台停放标签页同步撤销栈步骤（供保存前统一调用）。
    pub(crate) fn audit_sync_undo_steps_for(
        wb: &Workbook,
        undo: &sheetcore::undo::UndoStack,
        audit_state: &mut DocAuditState,
        my_name: &str,
        keypair: Option<&sheetcore::audit::AuditKeyPair>,
    ) {
        let next = undo.checkpoint();
        let cursor = std::mem::replace(&mut audit_state.step_cursor, next);
        if cursor == next || !audit_state.tracking_active(wb) {
            return;
        }
        let author = match keypair {
            Some(kp) => audit_store::current_author(my_name, kp),
            None => AuditAuthor {
                display_name: my_name.to_string(),
                ..Default::default()
            },
        };
        for info in undo.steps_since(cursor) {
            Self::push_undo_step_for(wb, audit_state, author.clone(), info, None);
        }
    }

    fn push_undo_step(&mut self, info: sheetcore::undo::StepInfo, replay: Option<bool>) {
        let Some(author) = self.local_audit_author_lightweight() else { return };
        Self::push_undo_step_for(&self.wb, &mut self.doc.audit.audit_state, author, info, replay);
    }

    fn push_undo_step_for(
        wb: &Workbook,
        state: &mut DocAuditState,
        author: AuditAuthor,
        info: sheetcore::undo::StepInfo,
        replay: Option<bool>,
    ) {
        let Some(sh) = wb.sheets.get(info.sheet).or_else(|| wb.sheets.last()) else { return };
        let detail = match info.single.as_ref() {
            Some((b, a)) if b.value != a.value || b.formula != a.formula => {
                let (from, to) = if replay == Some(false) { (a, b) } else { (b, a) };
                format!(
                    "{} → {}",
                    AuditSnap::from_cell(Some(from)).summary(),
                    AuditSnap::from_cell(Some(to)).summary()
                )
            }
            _ => String::new(),
        };
        let mut step = sheetcore::audit_ops::OpStep {
            ts_ms: sheetcore::revision::now_ms(),
            author,
            sheet_name: sh.name.clone(),
            action: match replay {
                None => info.label,
                Some(false) => format!("撤销{}", info.label),
                Some(true) => format!("重做{}", info.label),
            },
            area: info.area,
            cells: info.cells,
            detail,
            structural_before: 0,
            merged: 1,
        };
        let sheet_id = sh.identity;
        if replay.is_none() && let Some(hint) = state.step_hint.take_if(|h| h.undo_id == info.id) {
            DocAuditState::fill_step(&mut step, &hint);
        }
        state.push_step(Some(info.id), sheet_id, step, replay.is_some());
    }

    /// 协作成员的单元格改动登记为操作步骤；同一人连续到达的分批改动并为一步。
    pub(crate) fn audit_note_remote_steps(
        &mut self,
        ops: &[sheetcore::sync::Op],
        befores: &[Option<sheetcore::model::Cell>],
    ) {
        const ACTION: &str = "编辑";
        const SAME_STEP_MS: u64 = 1_500;
        if !self.doc.audit.audit_state.tracking_active(&self.wb) {
            return;
        }
        let mut start = 0;
        for group in ops.chunk_by(|a, b| a.site == b.site && a.sheet == b.sheet) {
            let first = &group[0];
            let before = befores.get(start).and_then(Option::as_ref);
            start += group.len();
            let Some(sh) = self.wb.sheets.get(first.sheet) else { continue };
            let area = group.iter().fold((first.row, first.col, first.row, first.col), |a, o| {
                (a.0.min(o.row), a.1.min(o.col), a.2.max(o.row), a.3.max(o.col))
            });
            let detail = if group.len() == 1 {
                let after = AuditSnap::from_cell_view(sh.get_view(first.row, first.col));
                let before = AuditSnap::from_cell(before);
                if before == after {
                    continue;
                }
                format!("{} → {}", before.summary(), after.summary())
            } else {
                String::new()
            };
            let (sheet_id, author) = (sh.identity, self.audit_author_for_site(first.site));
            let now = sheetcore::revision::now_ms();
            let state = &mut self.doc.audit.audit_state;
            let last_structural = state.pending_structural_ops.last().map_or(0, |o| o.seq);
            let handed_out = state.steps_handed_out_seq.get();
            let step = sheetcore::audit_ops::OpStep {
                ts_ms: now,
                author,
                sheet_name: sh.name.clone(),
                action: ACTION.into(),
                area: Some(area),
                cells: group.len() as u64,
                detail,
                structural_before: 0,
                merged: 1,
            };
            if let Some(last) = state.pending_steps.last_mut()
                && last.undo_id.is_none()
                && last.sheet_id == sheet_id
                && last.seq > last_structural
                && last.seq > handed_out
                && last.step.action == ACTION
                && last.step.author == step.author
                && now.saturating_sub(last.step.ts_ms) < SAME_STEP_MS
            {
                last.step.absorb(&step);
                last.step.merged = 1;
                continue;
            }
            state.push_step(None, sheet_id, step, false);
        }
    }

    /// 协作成员的非单元格操作（插删行列、移动、图表等）登记为操作步骤。
    pub(crate) fn audit_note_remote_step(&mut self, site: u32, label: &str, sheet_idx: usize, note: &str) {
        if !self.doc.audit.audit_state.tracking_active(&self.wb) {
            return;
        }
        let action = label.trim_start_matches("远端").to_string();
        let detail = if note == action { String::new() } else { note.to_string() };
        let author = self.audit_author_for_site(site);
        self.push_audit_step(Some(author), sheet_idx, action, None, 0, detail);
    }

    /// 一次删除多段不连续的行。坐标为删除前的闭区间，按由下到上逐段登记即互不影响。
    pub(crate) fn audit_note_deleted_row_bands(
        &mut self,
        site: Option<u32>,
        sheet_idx: usize,
        bands: &[(u32, u32)],
        undo_id: Option<u64>,
    ) {
        /// 段数过多时逐段登记的摘要会撑大审计链，改为整步登记一条。
        const MAX_BANDS: usize = 512;
        let mut bands = bands.to_vec();
        bands.sort_unstable_by(|a, b| b.cmp(a));
        if let Some(undo_id) = undo_id {
            let rows: u64 = bands.iter().map(|(lo, hi)| u64::from(hi - lo + 1)).sum();
            self.doc.audit.audit_state.note_step_hint(StepHint {
                undo_id,
                area: None,
                cells: 0,
                detail: format!("删除 {rows} 行（{} 段）", bands.len()),
            });
        }
        if bands.len() > MAX_BANDS {
            bands.reverse();
            if let Some(step) = AxisStep::delete_rows(bands) {
                self.audit_track_structural(site, sheet_idx, &step, undo_id);
            }
            return;
        }
        for (lo, hi) in bands {
            let op = sheetcore::structural::Structural::DeleteRows { at: lo, n: hi - lo + 1 };
            self.audit_track_structural(site, sheet_idx, &op.into(), undo_id);
        }
    }

    /// 撤销或重做一次已随保存落盘的插删行列：登记对应的反操作或原操作，让下次差分仍能对齐。
    fn audit_note_saved_structural(&mut self, id: u64, redo: bool) {
        let state = &self.doc.audit.audit_state;
        let mut ops: Vec<PendingStructuralOp> = state
            .saved_structural_ops
            .iter()
            .filter(|o| o.undo_id == Some(id))
            .cloned()
            .collect();
        if !redo {
            ops.reverse();
        }
        for o in ops {
            let Some(si) = self.wb.sheets.iter().position(|s| s.identity == o.sheet_id) else {
                continue;
            };
            let op = if redo { o.op } else { o.op.inverse() };
            // 不带 undo_id 登记，避免清空重做栈；随后补上标识供下一次撤销或重做配对。
            self.audit_track_structural(None, si, &op, None);
            if let Some(last) = self.doc.audit.audit_state.pending_structural_ops.last_mut() {
                last.undo_id = Some(id);
                last.reverses_saved = !redo;
            }
        }
    }

    /// 撤销（Ctrl+Z）后同步回滚关联的未落盘结构位移与格式摘要，防止撤销后仍留幽灵结构日志或 Blame 错位
    pub(crate) fn audit_on_undo(&mut self, undone_id: u64) {
        if !self.doc.audit.audit_state.tracking_active(&self.wb) {
            return;
        }
        self.note_replayed_step(undone_id, false);
        let mut matched = false;
        while let Some(entry) = self.doc.audit.audit_state.pop_structural_op(undone_id, false) {
            matched = true;
            // Shift current live authors inversely instead of blindly restoring `prev`,
            // so newer remote/local edits made after the structural op are preserved;
            // then restore ONLY deleted-band entries from `prev` (for DeleteRows/DeleteCols).
            let inv = entry.op.inverse();
            self.shift_dirty_authors(entry.sheet_id, &inv);
            if let Some(prev) = entry.prev_dirty_cell_authors.as_ref()
                && prev.any_in_deleted_band(entry.sheet_id, &entry.op)
            {
                DirtyCellAuthors::fork_or_mut(&mut self.doc.audit.audit_state.dirty_cell_authors)
                    .restore_deleted_band_from(prev, entry.sheet_id, &entry.op);
            }
            // 重做已落盘操作时登记的条目由 `saved_structural_ops` 再次生成，不进重做栈。
            if !self.doc.audit.audit_state.is_saved_structural(&entry) {
                self.doc.audit.audit_state.redo_structural_ops.push(entry);
            }
        }
        if !matched {
            self.audit_note_saved_structural(undone_id, false);
        }
        while let Some(pos) = self
            .doc
            .audit
            .audit_state
            .dirty_bulk_ops
            .iter()
            .rposition(|e| e.undo_id == Some(undone_id))
        {
            let entry = self.doc.audit.audit_state.dirty_bulk_ops.remove(pos);
            self.doc.audit.audit_state.redo_bulk_ops.push(entry);
        }
    }

    /// 重做（Ctrl+Y）后同步恢复关联的未落盘结构位移与格式摘要
    pub(crate) fn audit_on_redo(&mut self, redone_id: u64) {
        if !self.doc.audit.audit_state.tracking_active(&self.wb) {
            return;
        }
        self.note_replayed_step(redone_id, true);
        let mut matched = false;
        while let Some(entry) = self.doc.audit.audit_state.pop_structural_op(redone_id, true) {
            matched = true;
            self.shift_dirty_authors(entry.sheet_id, &entry.op.inverse());
        }
        while let Some(mut entry) = self
            .doc
            .audit
            .audit_state
            .redo_structural_ops
            .pop_if(|e| e.undo_id == Some(redone_id))
        {
            matched = true;
            self.shift_dirty_authors(entry.sheet_id, &entry.op);
            entry.seq = self.doc.audit.audit_state.alloc_seq();
            self.doc.audit.audit_state.pending_structural_ops.push(entry);
        }
        if !matched {
            self.audit_note_saved_structural(redone_id, true);
        }
        while let Some(pos) = self
            .doc
            .audit
            .audit_state
            .redo_bulk_ops
            .iter()
            .rposition(|e| e.undo_id == Some(redone_id))
        {
            let mut entry = self.doc.audit.audit_state.redo_bulk_ops.remove(pos);
            entry.seq = self.doc.audit.audit_state.alloc_seq();
            self.doc.audit.audit_state.dirty_bulk_ops.push(entry);
        }
    }

    /// 撤销/重做实际改动了单元格或合并区域时，同步更新 `dirty_cell_authors`、`dirty_merge_authors`
    /// 与访客待联署标记，避免已保存后的撤销/重做归属错配或漏联署。
    pub(crate) fn audit_note_undo_applied(&mut self, applied: &sheetcore::undo::Applied) {
        if !self.doc.audit.audit_state.tracking_active(&self.wb) {
            return;
        }
        // 插删行列的撤销由 `audit_on_undo` / `audit_on_redo` 平移作者；这里再登记会把别人的改动记成自己的。
        if !applied.style_only && !applied.structural {
            let mut recorded_cells = false;
            if let Some(author) = self.local_audit_author_lightweight() {
                let limit =
                    if self.audit_edits_all_mine(&author) { SOLO_CELL_AUTHOR_LIMIT } else { usize::MAX };
                if let Some((si, journal)) = applied.recalc_journal.as_ref() {
                    if !journal.is_empty()
                        && let Some(sh) = self.wb.sheets.get(*si)
                    {
                        let sheet_id = sh.identity;
                        let map = DirtyCellAuthors::fork_or_mut(
                            &mut self.doc.audit.audit_state.dirty_cell_authors,
                        );
                        let idx = map.intern_author(&author);
                        for cell_ref in journal.iter().take(limit) {
                            map.insert_idx((sheet_id, cell_ref.row, cell_ref.col), idx);
                            recorded_cells = true;
                        }
                    }
                } else if !applied.touched.is_empty() {
                    let map = DirtyCellAuthors::fork_or_mut(
                        &mut self.doc.audit.audit_state.dirty_cell_authors,
                    );
                    let idx = map.intern_author(&author);
                    for &(si, r, c) in &applied.touched {
                        if let Some(sh) = self.wb.sheets.get(si) {
                            map.insert_idx((sh.identity, r, c), idx);
                            recorded_cells = true;
                        }
                    }
                }
            }
            if recorded_cells && self.net.as_ref().is_some_and(|n| !n.hosting) {
                let now = std::time::Instant::now();
                self.doc.audit.audit_state.guest_attest_first_dirty.get_or_insert(now);
                self.doc.audit.audit_state.guest_attest_last_dirty = Some(now);
            }
        }
        for &(si, rect, _on) in &applied.merge_changes {
            self.audit_note_merge(None, si, rect);
        }
    }

    fn note_replayed_step(&mut self, id: u64, redo: bool) {
        self.audit_sync_undo_steps();
        if let Some(mut info) = self.undo.step_info(id) {
            // 范围和说明以原步骤登记的为准（可能含补充信息）。
            let known = self
                .doc
                .audit
                .audit_state
                .pending_steps
                .iter()
                .rev()
                .find(|s| s.undo_id == Some(id))
                .map(|s| (s.step.area, s.step.cells, s.step.detail.clone()));
            if info.single.is_none() && let Some((area, cells, detail)) = known {
                info.area = area;
                info.cells = cells;
                self.push_undo_step(info, Some(redo));
                if let Some(s) = self.doc.audit.audit_state.pending_steps.last_mut() {
                    s.step.detail = detail;
                }
                return;
            }
            self.push_undo_step(info, Some(redo));
        }
    }

    fn shift_dirty_authors(&mut self, sheet_id: u64, op: &AxisStep) {
        let authors = &mut self.doc.audit.audit_state.dirty_cell_authors;
        *authors = DirtyCellAuthors::shifted_structural_arc(authors, sheet_id, op);
    }

    pub(crate) fn audit_author_for_site(&self, site: u32) -> AuditAuthor {
        if let Some(au) = self.doc.audit.audit_state.peer_identities.get(&site) {
            return au.clone();
        }
        AuditAuthor {
            display_name: self.peer_display_name(site),
            os_user: String::new(),
            machine: String::new(),
            pubkey_hex: String::new(),
        }
    }

    /// 协作访客在请求宿主保存前，对自己本轮所做的单元格改动计算摘要并用本机私钥独立联署（同步立即刷出）
    pub(crate) fn guest_send_audit_attest_before_save(&mut self) {
        self.doc.audit.audit_state.guest_attest_first_dirty = None;
        self.doc.audit.audit_state.guest_attest_last_dirty = None;
        self.tasks.audit_attest_rx = None;
        if !self.net.as_ref().is_some_and(|n| !n.hosting) {
            return;
        }
        let Ok(kp) = self.ensure_audit_keypair() else {
            return;
        };
        let Some(log) = self.wb.audit.log.as_ref() else {
            return;
        };
        let doc_id = log.doc_id.clone();
        let base_seq = log.head_seq();
        let Some(baseline) = self.doc.audit.audit_state.baseline.as_deref() else {
            return;
        };
        let my_cells = collect_guest_attest_cells(
            &self.wb,
            baseline,
            &self.doc.audit.audit_state.pending_structural_ops,
            &self.doc.audit.audit_state.dirty_cell_authors,
            &kp.pubkey_hex,
        );
        if my_cells.is_empty() {
            return;
        }
        let digest = sheetcore::audit::author_contribution_digest(&doc_id, base_seq, &my_cells);
        if let Some(net) = self.net.as_ref().filter(|n| !n.hosting) {
            net.send_audit_attest(&doc_id, base_seq, &digest, &kp);
        }
    }

    /// 在发起保存前组装防篡改审计提交上下文（同时支持活动标签页与后台停放标签页；
    /// 对新建工作簿与首次在 CELLAN 编辑保存的旧 `.xlsx` 默认自动启用审计链）
    pub(crate) fn prepare_audit_save_ctx_for(
        wb: &Workbook,
        audit_state: &DocAuditState,
        tasks: &mut DocumentTasks,
        net: Option<&net::Net>,
        my_name: &str,
        keypair_cache: &mut Option<sheetcore::audit::AuditKeyPair>,
        rev_len: usize,
    ) {
        let rev_mark = audit_state.rev_dropped + rev_len;
        tasks.audit_rev_mark = rev_mark;
        let auto_enable = wb.audit.log.is_none() && audit_state.auto_enable_active(wb);
        let upgrade_to_strict = audit_state.pending_upgrade_strict
            && wb
                .audit
                .log
                .as_ref()
                .is_some_and(|l| !l.is_strict_tamper_alert());
        if wb.audit.log.is_none() && !auto_enable {
            tasks.next_audit_ctx = None;
            return;
        }
        let kp = if let Some(k) = keypair_cache.clone() {
            k
        } else if let Ok(k) = audit_store::load_or_create_device_keypair() {
            *keypair_cache = Some(k.clone());
            k
        } else {
            tasks.next_audit_ctx = None;
            return;
        };
        let committer = audit_store::current_author(my_name, &kp);
        let normalize_author = |au: &AuditAuthor| -> AuditAuthor {
            normalize_dirty_author(au, &committer).clone()
        };
        let cell_attributions = Arc::clone(&audit_state.dirty_cell_authors);
        cell_attributions.hand_out();
        let bulk_ops: Vec<(String, AuditAuthor, String, String)> = audit_state
            .dirty_bulk_ops
            .iter()
            .map(|b| {
                (
                    resolve_bulk_op_sheet_name(wb, b),
                    normalize_author(&b.author),
                    b.kind.clone(),
                    b.summary.clone(),
                )
            })
            .collect();
        let structural_ops: Vec<(String, AuditAuthor, AxisStep)> =
            structural_op_tuples(wb, &audit_state.pending_structural_ops)
                .into_iter()
                .map(|(name, au, op)| (name, normalize_author(&au), op))
                .collect();
        let merge_attributions: HashMap<(u64, (u32, u32, u32, u32)), AuditAuthor> = audit_state
            .dirty_merge_authors
            .iter()
            .map(|(&k, (_, au))| (k, normalize_author(au)))
            .collect();
        let steps: Vec<sheetcore::audit_ops::OpStep> = audit_state
            .pending_steps
            .iter()
            .map(|s| {
                let mut step = audit_state.with_structural_before(s);
                step.author = normalize_author(&step.author);
                if let Some(sh) = wb.sheets.iter().find(|sh| sh.identity == s.sheet_id) {
                    step.sheet_name.clone_from(&sh.name);
                }
                step
            })
            .collect();
        let has_other_authors = cell_attributions.has_other_authors(&committer)
            || bulk_ops
                .iter()
                .any(|(_, a, _, _)| !a.pubkey_hex.eq_ignore_ascii_case(&committer.pubkey_hex))
            || merge_attributions
                .values()
                .any(|a| !a.pubkey_hex.eq_ignore_ascii_case(&committer.pubkey_hex))
            || structural_ops
                .iter()
                .any(|(_, a, _)| !a.pubkey_hex.eq_ignore_ascii_case(&committer.pubkey_hex));
        let head_seq = wb.audit.log.as_ref().map(|l| l.head_seq()).unwrap_or(0);
        let action = if net.is_some() && (has_other_authors || !audit_state.peer_attestations.is_empty()) {
            "协作保存".to_string()
        } else if upgrade_to_strict
            && cell_attributions.is_empty()
            && bulk_ops.is_empty()
            && structural_ops.is_empty()
            && merge_attributions.is_empty()
        {
            "升级严格防篡改".to_string()
        } else if head_seq == 1
            && cell_attributions.is_empty()
            && bulk_ops.is_empty()
            && structural_ops.is_empty()
            && merge_attributions.is_empty()
            && steps.is_empty()
        {
            "启用审计记录".to_string()
        } else {
            "保存修改".to_string()
        };
        let committed_bulk_seq = audit_state.dirty_bulk_ops.last().map(|b| b.seq).unwrap_or(0);
        let committed_structural_seq = audit_state
            .pending_structural_ops
            .last()
            .map(|s| s.seq)
            .unwrap_or(0);
        let committed_merge_seqs: HashMap<(u64, (u32, u32, u32, u32)), u64> = audit_state
            .dirty_merge_authors
            .iter()
            .map(|(&k, (seq, _))| (k, *seq))
            .collect();
        let co_signers: Vec<PeerAttestationInput> = audit_state
            .peer_attestations
            .values()
            .map(|(_, att)| att.clone())
            .collect();
        let committed_attest_seqs: HashMap<u32, u64> = audit_state
            .peer_attestations
            .iter()
            .map(|(&site, (seq, _))| (site, *seq))
            .collect();

        let prior_clean_verified = (wb.audit.log.is_none() && auto_enable)
            || audit_state.verification.as_ref().is_some_and(|v| {
                v.severity == AuditSeverity::Verified
                    && v.issues.is_empty()
                    && !v.has_external_gap()
            });

        tasks.next_audit_ctx = Some(AuditSaveContext {
            baseline: audit_state.baseline.clone(),
            auto_enable,
            strict_tamper_alert: audit_state.pending_strict_tamper_alert,
            upgrade_to_strict,
            prior_clean_verified,
            committer,
            keypair: kp,
            action,
            cell_attributions,
            merge_attributions,
            bulk_ops,
            structural_ops,
            steps,
            force_steps: audit_state.pending_steps.iter().any(|s| !s.cancelled),
            committed_step_seq: audit_state.pending_steps.last().map_or(0, |s| s.seq),
            co_signers,
            external_gap_hash: audit_state.pending_external_gap.clone(),
            committed_bulk_seq,
            committed_structural_seq,
            committed_merge_seqs,
            committed_attest_seqs,
            had_external_gap: audit_state.pending_external_gap.is_some(),
            committed_rev_len: rev_mark,
        });
        if let Some(last) = audit_state.pending_steps.last() {
            audit_state.steps_handed_out_seq.set(last.seq);
        }
    }

    /// 后台保存成功回包后推进基线、精准消费已提交事件（保留保存飞行期间并发新增事件）、
    /// 处理另存 `.xls` 审计丢失清理、刷新本机防回滚水印，并在宿主侧广播 `AuditSync`。
    /// 返回 `(状态提示文案, 是否因另存 .xls 丢失了审计链)`。
    pub(crate) fn on_audit_save_completed_for(
        wb: &Workbook,
        audit_state: &mut DocAuditState,
        tasks: &mut DocumentTasks,
        net: Option<&net::Net>,
        saved_path: &Path,
        my_pubkey: Option<&str>,
    ) -> (Option<String>, bool) {
        let mut extra_note = None;
        let mut audit_rcpt = tasks.last_audit_saved_receipt.take();
        let is_xls = saved_path
            .extension()
            .is_some_and(|e| e.to_string_lossy().eq_ignore_ascii_case("xls"));

        if is_xls || audit_rcpt.as_ref().is_some_and(|r| r.cleared_for_xls) || wb.audit.log.is_none() {
            let had_audit = audit_rcpt.as_ref().is_some_and(|r| r.cleared_for_xls)
                || audit_state.verification.is_some();
            if let Some(old_base) = audit_state.baseline.take() {
                drop_audit_baseline_arc(old_base);
            }
            if let Some(rcpt) = audit_rcpt {
                drop_audit_baseline_arc(rcpt.baseline);
            }
            let old_authors = std::mem::replace(
                &mut audit_state.dirty_cell_authors,
                Arc::new(DirtyCellAuthors::default()),
            );
            drop_dirty_cell_authors_arc(old_authors);
            clear_pending_structural_ops(&mut audit_state.pending_structural_ops);
            clear_pending_structural_ops(&mut audit_state.redo_structural_ops);
            audit_state.commit_rev_mark(tasks.audit_rev_mark);
            *audit_state = DocAuditState {
                auto_enable_disabled: true,
                rev_count_at_last_save: audit_state.rev_count_at_last_save,
                rev_dropped: audit_state.rev_dropped,
                step_cursor: audit_state.step_cursor,
                ..DocAuditState::default()
            };
            if is_xls && had_audit {
                return (
                    Some("已另存为 .xls：旧版格式不支持内嵌审计记录，当前文档审计链已停止并清零".into()),
                    true,
                );
            }
            return (None, false);
        }

        audit_state.opt_in_enable = false;
        audit_state.pending_strict_tamper_alert = false;
        audit_state.pending_upgrade_strict = false;
        audit_state.auto_enable_disabled = false;

        let had_receipt = audit_rcpt.is_some();
        let compacted_this_save = audit_rcpt.as_ref().is_some_and(|r| r.compacted_this_save);
        let precomputed_ver = audit_rcpt
            .as_mut()
            .and_then(|r| r.precomputed_verification.take());
        let committed_cell_authors_id = audit_rcpt.as_ref().map(|r| r.committed_cell_authors_id);

        if let Some(rcpt) = audit_rcpt {
            replace_audit_baseline(&mut audit_state.baseline, Some(rcpt.baseline));
            // 仅消费本次保存快照覆盖到的事件，严禁误删保存飞行期间并发产生的样式/结构/合并/联署事件！
            audit_state
                .dirty_bulk_ops
                .retain(|b| b.seq > rcpt.committed_bulk_seq);
            audit_state.redo_bulk_ops.clear();
            audit_state.pending_steps.retain(|s| s.seq > rcpt.committed_step_seq);
            audit_state.settle_structural_ops(rcpt.committed_structural_seq);
            audit_state.dirty_merge_authors.retain(|k, (seq, _)| {
                rcpt.committed_merge_seqs
                    .get(k)
                    .is_none_or(|&cseq| *seq > cseq)
            });
            audit_state.peer_attestations.retain(|site, (seq, _)| {
                rcpt.committed_attest_seqs
                    .get(site)
                    .is_none_or(|&cseq| *seq > cseq)
            });
            if rcpt.consumed_external_gap {
                audit_state.pending_external_gap = None;
            }
            audit_state.commit_rev_mark(rcpt.committed_rev_len);
        } else {
            // Never synchronously `wb.clone()` on the UI thread when no background `AuditSaveReceipt`
            // arrived: no new audit commit was appended during this save, so keeping the existing
            // signed baseline intact avoids both UI-thread cloning and silent baseline drift.
            audit_state.dirty_bulk_ops.clear();
            audit_state.pending_steps.clear();
            audit_state.redo_bulk_ops.clear();
            clear_pending_structural_ops(&mut audit_state.pending_structural_ops);
            clear_pending_structural_ops(&mut audit_state.redo_structural_ops);
            audit_state.dirty_merge_authors.clear();
            audit_state.peer_attestations.clear();
            audit_state.pending_external_gap = None;
        }

        if !wb.dirty {
            if !audit_state.dirty_cell_authors.is_empty() {
                let old = std::mem::replace(
                    &mut audit_state.dirty_cell_authors,
                    Arc::new(DirtyCellAuthors::default()),
                );
                drop_dirty_cell_authors_arc(old);
            }
        } else if let Some(committed_id) = committed_cell_authors_id {
            // O(1) detach the already-committed snapshot layer (and offload its drop off UI);
            // only the small set of cells edited concurrently while the save was in flight remains.
            let fully_cleared = DirtyCellAuthors::detach_committed_snapshot(
                &mut audit_state.dirty_cell_authors,
                committed_id,
            );
            if !fully_cleared
                && !audit_state.dirty_cell_authors.is_empty()
                && audit_state.dirty_cell_authors.total_entries_upper_bound()
                    <= MAX_UI_DIRTY_CELL_AUTHORS_RETAIN
                && let Some(base) = audit_state.baseline.as_deref()
            {
                retain_changed_cell_authors(
                    &mut audit_state.dirty_cell_authors,
                    wb,
                    base,
                    &audit_state.pending_structural_ops,
                );
            }
        }

        if let Some(log) = wb.audit.log.as_ref() {
            if let Some(ver) = precomputed_ver {
                // Watermark + trust store + full verification already ran on the background save worker.
                if !wb.dirty {
                    audit_state.verification = ver;
                }
            } else if had_receipt && !wb.dirty {
                audit_state.verification =
                    audit_store::verify_workbook_full(Some(saved_path), wb, my_pubkey);
            } else {
                // Monotonic watermark advance; keep the JSON read-modify-write off the UI thread.
                audit_store::record_verified_watermark_in_background(
                    saved_path.to_path_buf(),
                    Arc::clone(log),
                );
            }
            if let Some(n) = net.filter(|n| n.hosting) {
                n.publish_audit_sync_arc(Arc::clone(log));
            }
            if compacted_this_save && let Some(arch) = log.last_compacted.as_ref() {
                let where_to = if log.unarchived.is_empty() {
                    "明细已归档到本机，仍可在审计窗口查看"
                } else {
                    "明细暂未能归档到本机，下次保存会重试；也可在审计窗口导出冷归档包留存"
                };
                extra_note = Some(format!(
                    "审计日志已自动滚动折叠 #{}..#{} 以控制文件体积（{where_to}）",
                    arch.rollup.from_seq, arch.rollup.to_seq
                ));
            }
        }
        (extra_note, false)
    }

    /// 收到宿主广播的 `AuditSync`：访客通过单槽/单工作线程合并验签器异步更新本地可见审计链、
    /// 基线并刷新本机防回滚水印（绝不在 UI 线程解包/全簿哈希，突发连发只保留并执行最新一版）。
    pub(crate) fn on_receive_audit_sync(&mut self, incoming: impl Into<AuditPayload>) {
        let payload = incoming.into();
        if payload.encoded.is_empty() || !payload.matches(&self.wb, None) {
            return;
        }
        let payload_digest = audit_payload_digest(&payload.encoded);
        let verifier = &self.doc.audit.audit_state.audit_sync_verifier;
        if self.tasks.audit_sync_rx.is_none()
            && !verifier.has_pending()
            && !self.wb.dirty
            && self.wb.audit.log.is_some()
            && payload.matches(&self.wb, self.wb.audit.log.as_deref())
            && verifier.is_already_verified(self.doc_gen, payload_digest)
        {
            return;
        }
        if self.tasks.audit_sync_rx.is_some()
            && !verifier.has_pending()
            && !self.wb.dirty
            && verifier.is_in_flight_same(self.doc_uid, self.doc_gen, payload_digest)
        {
            return;
        }
        let my_pk = self.ensure_audit_keypair().ok().map(|k| k.pubkey_hex);
        if self.tasks.audit_sync_rx.is_some() {
            // 已有验签任务在飞行：O(1) 覆写单槽待验载荷，延迟 wb.clone() 至真正派发且不新开线程
            self.doc
                .audit
                .audit_state
                .audit_sync_verifier
                .queue_pending(payload, payload_digest, my_pk);
            return;
        }
        let event_seq = self.doc.audit.audit_state.next_event_seq;
        let cell_authors_id = self.doc.audit.audit_state.dirty_cell_authors.hand_out();
        let rx = self.doc.audit.audit_state.audit_sync_verifier.dispatch(
            &self.wb,
            self.doc_uid,
            self.doc_gen,
            event_seq,
            cell_authors_id,
            payload,
            payload_digest,
            my_pk,
            None,
        );
        self.tasks.audit_sync_rx = rx;
    }

    fn dispatch_pending_audit_sync(&mut self, ctx: Option<&egui::Context>) {
        let fallback_pk = self.ensure_audit_keypair().ok().map(|k| k.pubkey_hex);
        Self::dispatch_pending_audit_sync_for(
            &self.wb,
            &mut self.doc.audit.audit_state,
            &mut self.tasks,
            self.doc_uid,
            self.doc_gen,
            fallback_pk,
            ctx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_pending_audit_sync_for(
        wb: &Workbook,
        audit_state: &mut DocAuditState,
        tasks: &mut DocumentTasks,
        doc_uid: u64,
        doc_gen: u64,
        fallback_pk: Option<String>,
        ctx: Option<&egui::Context>,
    ) {
        if tasks.audit_sync_rx.is_some() {
            return;
        }
        let Some((payload, payload_digest, pending_pk)) =
            audit_state.audit_sync_verifier.take_pending()
        else {
            return;
        };
        if !wb.dirty
            && wb.audit.log.is_some()
            && payload.matches(wb, wb.audit.log.as_deref())
            && audit_state
                .audit_sync_verifier
                .is_already_verified(doc_gen, payload_digest)
        {
            return;
        }
        let event_seq = audit_state.next_event_seq;
        let cell_authors_id = audit_state.dirty_cell_authors.hand_out();
        let rx = audit_state.audit_sync_verifier.dispatch(
            wb,
            doc_uid,
            doc_gen,
            event_seq,
            cell_authors_id,
            payload,
            payload_digest,
            pending_pk.or(fallback_pk),
            ctx.cloned(),
        );
        tasks.audit_sync_rx = rx;
        if let Some(c) = ctx {
            c.request_repaint();
        }
    }

    const CLEAN_COPY_PICTURES_MISSING: &str =
        "仍有远端图片或单元格图片尚未同步完成或拉取失败，已阻止导出不完整的对外副本；请等待图片同步完成或重新连接后再试";

    fn check_clean_copy_export_guards(&mut self) -> Result<(), String> {
        if self.wb.lacks_local_open_password() {
            return Err(
                "原协作工作簿设有打开密码，不能直接导出未加密的对外副本；请先另存为带密码的本地副本，或在原文件取消密码后再导出"
                    .to_string(),
            );
        }
        // While the pictures are still being looked up, the export worker decides.
        if crate::doc_io::save::media_known_missing(
            &self.wb,
            &mut self.tasks,
            &self.doc.collab.media,
        ) {
            return Err(Self::CLEAN_COPY_PICTURES_MISSING.to_string());
        }
        Ok(())
    }

    /// 导出不含任何审计日志与标记的「干净副本」`.xlsx`（用于安全发给外部客户/甲方/供应商）
    pub(crate) fn export_clean_copy_dialog(&mut self) {
        if !self.finish_pending_edit() {
            return;
        }
        if let Err(msg) = self.check_clean_copy_export_guards() {
            self.status = msg.clone();
            self.dialogs.review.audit_archive_msg = Some((false, msg));
            return;
        }
        let stem = self
            .wb
            .path
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("未命名");
        let ext = crate::backstage_ui::clean_copy_ext(self.wb.has_vba);
        let dest = match std::env::var("SC_CLEAN_EXPORT") {
            Ok(p) if !p.trim().is_empty() => Some(PathBuf::from(p)),
            _ => crate::native_dialog::FileDialog::new()
                .set_file_name(format!("{stem}-对外干净副本.{ext}"))
                .add_filter("Excel 工作簿（不含审计记录）", &[ext])
                .save_file(),
        };
        let Some(dest) = dest else {
            return;
        };
        let sync_override = std::env::var("SC_CLEAN_EXPORT").is_ok_and(|p| !p.trim().is_empty());
        self.export_clean_copy_to_path(dest, sync_override);
    }

    pub(crate) fn export_clean_copy_to_path(&mut self, dest: PathBuf, sync_override: bool) {
        self.export_checked_copy(dest, sync_override, None);
    }

    pub(crate) fn poll_clean_targets(&mut self) {
        while let Some((uid, result)) = self.app.outputs.take_clean_target() {
            let msg = match result {
                Ok((generation, selection))
                    if uid == self.doc_uid && generation == self.doc_gen =>
                {
                    self.export_checked_copy(selection.path().to_owned(), false, Some(selection));
                    continue;
                }
                Ok(_) => "工作簿已切换或更改，请重新选择干净副本的导出位置".to_owned(),
                Err(msg) => msg,
            };
            self.report_clean_copy_failure(uid, msg);
        }
    }

    fn report_clean_copy_failure(&mut self, uid: u64, msg: String) {
        if self.doc_uid == uid {
            self.dialogs.review.audit_archive_msg = Some((false, msg.clone()));
        }
        self.app.apply_explicit_status(
            crate::app_state::StatusLevel::Error,
            &msg,
            crate::app_state::StatusSource::Output,
        );
        self.status = msg;
        crate::doc_io::save::keep_window_open_after_failure(self);
    }

    fn export_checked_copy(
        &mut self,
        dest: PathBuf,
        sync_override: bool,
        checked: Option<sheetcore::xlsx::SaveTarget>,
    ) {
        match self.try_export_checked_copy(dest, sync_override, checked) {
            Ok(msg) => {
                self.status = msg.clone();
                self.dialogs.review.audit_archive_msg = Some((true, msg));
            }
            Err(msg) => self.report_clean_copy_failure(self.doc_uid, msg),
        }
    }

    fn try_export_checked_copy(
        &mut self,
        dest: PathBuf,
        sync_override: bool,
        checked: Option<sheetcore::xlsx::SaveTarget>,
    ) -> Result<String, String> {
        self.check_clean_copy_export_guards()?;
        let mut protected_paths: Vec<PathBuf> = Vec::new();
        protected_paths.extend(self.wb.path.iter().cloned());
        protected_paths.extend(self.tasks.open_path.iter().cloned());
        protected_paths.extend(self.tasks.saving.iter().map(|s| s.target.clone()));
        protected_paths.extend(self.tasks.csv_export.iter().map(|j| j.target.clone()));
        protected_paths.extend(
            self.doc
                .collab
                .shared_client_source
                .as_ref()
                .map(|(_, p)| p.clone()),
        );
        for tab in &self.workspace.tabs {
            let crate::doc_session::TabSlot::Parked(doc) = tab else { continue };
            protected_paths.extend(doc.core.wb.path.iter().cloned());
            protected_paths.extend(doc.core.tasks.open_path.iter().cloned());
            protected_paths.extend(doc.core.tasks.saving.iter().map(|s| s.target.clone()));
            protected_paths.extend(doc.core.tasks.csv_export.iter().map(|j| j.target.clone()));
            protected_paths.extend(
                doc.state
                    .collab
                    .shared_client_source
                    .as_ref()
                    .map(|(_, p)| p.clone()),
            );
        }
        if protected_paths
            .iter()
            .any(|p| crate::single_instance::same_file_path(p, &dest))
        {
            let msg = if self
                .wb
                .path
                .as_deref()
                .is_some_and(|p| crate::single_instance::same_file_path(p, &dest))
            {
                "对外干净副本不能直接覆盖当前受审计原文件，请另选路径".to_string()
            } else {
                "对外干净副本不能直接覆盖已打开、正在保存或协作中的工作簿文件，请另选路径"
                    .to_string()
            };
            return Err(msg);
        }
        #[cfg(test)]
        let test_delivery = COPY_TEST_DELIVERY.with_borrow(Clone::clone);
        #[cfg(test)]
        let use_background = test_delivery.is_some();
        #[cfg(not(test))]
        let use_background = true;
        // An existing file needs an authoritative digest before asking for
        // overwrite approval. Keep the chosen identity across both handoffs.
        let selection = if let Some(target) = checked {
            target
        } else {
            let result = if use_background && !sync_override {
                sheetcore::xlsx::SaveTarget::prepare_deferred(&self.wb, &dest)
            } else {
                #[cfg(test)]
                m5p2b_jobs::record();
                sheetcore::xlsx::SaveTarget::for_workbook(&self.wb, &dest)
            };
            match result {
                Ok(target) if use_background && !sync_override && target.exists_at_selection() => {
                    let (uid, generation) = (self.doc_uid, self.doc_gen);
                    self.app.outputs.check_clean_target(uid, generation, &self.wb, target)?;
                    return Ok("正在后台核验现有副本，完成后确认是否替换…".to_owned());
                }
                Ok(target) => target,
                Err(e) => return Err(format!("无法核验导出目标：{e:#}")),
            }
        };
        let selection = if sync_override {
            selection
        } else {
            let Some(approved) = Self::confirm_bound_export(selection) else {
                return Ok("已取消导出干净副本".to_owned());
            };
            approved
        };
        let my_host_session = self
            .net
            .as_ref()
            .filter(|n| n.hosting)
            .map(|n| n.session_id.clone());
        let pictures = crate::doc_io::pictures::PictureGate::new(&self.wb);
        let check_collab = |target: &std::path::Path, session: Option<&str>| -> Result<(), String> {
            if pictures.has_missing() {
                return Err(Self::CLEAN_COPY_PICTURES_MISSING.to_string());
            }
            if let Some(msg) = crate::doc_io::save::check_save_host(target, session) {
                return Err(msg);
            }
            if crate::session_lock::has_fresh_election(target) {
                return Err(
                    "检测到其他同事正在启动此文件的实时协作，已阻止导出覆盖原文件，请另选路径"
                        .into(),
                );
            }
            Ok(())
        };
        if use_background && !sync_override {
            let (tx, rx) = std::sync::mpsc::channel();
            self.app.outputs.register_clean(self.doc_uid, &self.wb, dest.clone(), rx)?;
            let wb_snap = self.wb.clone();
            let dest_bg = dest.clone();
            let msg = format!("正在后台导出对外干净副本：{}…", dest.display());
            let tx_err = tx.clone();
            if let Err(err) = crate::recalc_sched::save_worker_pool().submit(move || {
                let res = check_collab(&dest_bg, my_host_session.as_deref()).and_then(|()| {
                    sheetcore::audit::save_clean_copy_to(&selection, &wb_snap)
                        .map(|()| dest_bg)
                        .map_err(|e| format!("{e:#}"))
                });
                crate::recalc_sched::drop_large_workbook_and_collect(wb_snap);
                #[cfg(test)]
                if let Some(delivery) = test_delivery {
                    let _ = delivery.send((tx, res));
                    return;
                }
                let _ = tx.send(res);
            }) {
                let _ = tx_err.send(Err(format!("无法启动后台导出线程：{err}")));
            }
            return Ok(msg);
        }
        check_collab(&dest, my_host_session.as_deref())?;
        sheetcore::audit::save_clean_copy_to(&selection, &self.wb)
            .map_err(|e| format!("导出干净副本失败：{e:#}"))?;
        Ok(format!("已导出对外干净副本（不含审计记录）：{}", dest.display()))
    }

    /// 导出已折叠明细的 `.cellan-audit` 冷归档包：本机只有一批时另存单个文件，多批时选文件夹全部导出
    pub(crate) fn export_cold_archive_dialog(&mut self) {
        let Some(log) = self.wb.audit.log.clone() else { return };
        let mut archives = audit_store::load_archives(&log, false).archives;
        if archives.is_empty() {
            archives.extend(log.last_compacted.clone());
        }
        if archives.len() > 1 {
            self.export_all_cold_archives(&archives);
            return;
        }
        let Some(archive) = archives.pop() else {
            self.dialogs.review.audit_archive_msg =
                Some((false, "这台电脑上没有可导出的已折叠明细（归档只保存在执行折叠的电脑上）".into()));
            return;
        };
        let stem = self
            .wb
            .path
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("workbook");
        let default_name = format!(
            "{stem}-审计归档-{}-{}.cellan-audit",
            archive.rollup.from_seq, archive.rollup.to_seq
        );
        let Some(dest) = crate::native_dialog::FileDialog::new()
            .set_file_name(default_name)
            .add_filter("CELLAN 审计冷归档包", &["cellan-audit"])
            .save_file()
        else {
            return;
        };
        let Some(target) = self.selected_export_target(&dest) else { return };
        match target.write_export(|stage| Ok(std::fs::write(stage, serde_json::to_vec_pretty(&archive)?)?)) {
            Ok(()) => {
                self.dialogs.review.audit_archive_msg = Some((
                    true,
                    format!(
                        "已导出冷归档包 #{}..#{}（{} 条）至 {}",
                        archive.rollup.from_seq,
                        archive.rollup.to_seq,
                        archive.commits.len(),
                        dest.display()
                    ),
                ));
            }
            Err(e) => {
                self.dialogs.review.audit_archive_msg = Some((false, format!("导出冷归档包失败：{e}")));
            }
        }
    }

    fn export_all_cold_archives(&mut self, archives: &[Arc<AuditColdArchive>]) {
        let Some(dir) = crate::native_dialog::FileDialog::new().set_title("选择保存全部冷归档包的文件夹").pick_folder() else {
            return;
        };
        let stem = self
            .wb
            .path
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("workbook");
        let targets: Vec<PathBuf> = archives
            .iter()
            .map(|a| {
                dir.join(format!("{stem}-审计归档-{}-{}.cellan-audit", a.rollup.from_seq, a.rollup.to_seq))
            })
            .collect();
        for (archive, dest) in archives.iter().zip(&targets) {
            let Some(target) = self.selected_export_target(dest) else { return };
            if let Err(e) = target
                .write_export(|stage| Ok(std::fs::write(stage, serde_json::to_vec_pretty(archive)?)?))
            {
                self.dialogs.review.audit_archive_msg =
                    Some((false, format!("导出冷归档包失败（{}）：{e}", dest.display())));
                return;
            }
        }
        self.dialogs.review.audit_archive_msg =
            Some((true, format!("已导出 {} 个冷归档包至 {}", archives.len(), dir.display())));
    }

    /// 导入并对照当前文件内嵌的 Rollup 锚点密码学验真 `.cellan-audit` 冷归档包
    pub(crate) fn verify_cold_archive_dialog(&mut self) {
        let Some(log) = self.wb.audit.log.as_ref().cloned() else {
            self.dialogs.review.audit_archive_msg = Some((false, "当前工作簿未开启编辑审计".into()));
            return;
        };
        let Some(src) = crate::native_dialog::FileDialog::new()
            .add_filter("CELLAN 审计冷归档包", &["cellan-audit"])
            .pick_file()
        else {
            return;
        };
        let raw = match std::fs::read(&src) {
            Ok(b) => b,
            Err(e) => {
                self.dialogs.review.audit_archive_msg = Some((false, format!("读取冷归档包失败：{e}")));
                return;
            }
        };
        let archive: AuditColdArchive = match serde_json::from_slice(&raw) {
            Ok(a) => a,
            Err(e) => {
                self.dialogs.review.audit_archive_msg = Some((false, format!("冷归档包格式损坏：{e}")));
                return;
            }
        };
        let res = log.verify_cold_archive(&archive);
        let ok = res.valid;
        let summary = res.summary.clone();
        if ok {
            self.doc.audit.audit_state.verified_cold_archive = Some((res, archive));
        }
        self.dialogs.review.audit_archive_msg = Some((ok, summary));
    }

    // -----------------------------------------------------------------------
    // 统一面板数据模型与 UI 渲染：状态栏徽章、Backstage、单页融合记录窗口、Blame 溯源弹窗
    // -----------------------------------------------------------------------

    /// Only update live pointers after the exact axis operation has been accepted.
    pub(crate) fn follow_revision_axis(
        &mut self,
        si: usize,
        (identity, before): (u64, u64),
        op: &sheetcore::structural::Structural,
    ) {
        let Some(sh) = self.wb.sheets.get(si) else {
            return;
        };
        if sh.identity != identity || before == sh.coordinate_revision() {
            return;
        }
        let after = sh.coordinate_revision();
        let owner = self.doc_uid;
        for entry in &mut self.doc.audit.rev {
            if entry.local_key(owner).is_some() {
                entry.follow_axis(identity, before, after, op);
            }
        }
    }

    fn revision_unavailable(row: &mut UnifiedAuditRow, e: &sheetcore::revision::Entry) {
        use crate::i18n::pick;
        let reason = if e.total.is_some_and(|total| total > e.cells.len()) {
            pick(
                "这里只保留了部分单元格，不能按样本撤回整步。",
                "Only a sample was recorded. Use Undo for the full step.",
            )
        } else if e.total.is_none() {
            pick(
                "旧记录缺少完整数量及逐格所属工作表，只能查看原地址。",
                "Legacy entry without full count or sheet identities. Original address only.",
            )
        } else if e.live.is_none() {
            pick(
                "未保留本次会话的完整目标，只能查看记录中的原地址。",
                "Full live targets unavailable. Original address only.",
            )
        } else {
            pick(
                "无法确认此次编辑的当前位置，已停用撤回。",
                "The current location cannot be established. Revert is disabled.",
            )
        };
        row.hover_tip = format!("{} {}", row.hover_tip, reason).into();
    }

    fn attach_revision_address(&self, row: &mut UnifiedAuditRow, idx: usize) {
        row.revert_rev_idx = None;
        row.local_key = None;
        let Some(entry) = self.doc.audit.rev.get(idx) else {
            row.jump = None;
            return;
        };
        let Some(key) = entry.local_key(self.doc_uid) else {
            // Retain historical address navigation after reopening, clearly labeled
            // as such. A pending row has to prove its current address instead.
            if row.pending {
                row.jump = None;
            }
            if !entry.cells.is_empty() {
                Self::revision_unavailable(row, entry);
            }
            return;
        };
        row.jump = None;
        let Some(targets) = entry.targets(&self.wb, key) else {
            Self::revision_unavailable(row, entry);
            return;
        };
        let Some(anchor) = targets.first() else {
            return;
        };
        let name = &self.wb.sheets[anchor.sheet].name;
        let mut bounds = (anchor.row, anchor.col, anchor.row, anchor.col);
        let mut many = false;
        for t in &targets {
            if t.sheet != anchor.sheet {
                many = true;
                continue;
            }
            bounds.0 = bounds.0.min(t.row);
            bounds.1 = bounds.1.min(t.col);
            bounds.2 = bounds.2.max(t.row);
            bounds.3 = bounds.3.max(t.col);
        }
        let (r, c, b, d) = bounds;
        let mut loc = format!("{}!{}{}", name, sheetcore::model::col_label(c), r + 1);
        if (b, d) != (r, c) {
            loc += &format!(":{}{}", sheetcore::model::col_label(d), b + 1);
        }
        if many {
            loc += crate::i18n::pick(" 等多张工作表", " and other sheets");
        }
        if row.location != loc {
            row.search_haystack.push(' ');
            row.search_haystack.push_str(&loc.to_lowercase());
        }
        row.location = loc;
        row.sheet = name.clone();
        row.jump = Some((name.clone(), anchor.row, anchor.col));
        row.revert_rev_idx = Some(idx);
        row.local_key = Some(key);
    }

    /// 「操作记录」视图的全部行（最新在前）。
    pub(crate) fn build_operation_rows(&self) -> Vec<UnifiedAuditRow> {
        let state = &self.doc.audit.audit_state;
        let tracking = state.tracking_active(&self.wb);
        let saved = state.rev_count_at_last_save.min(self.doc.audit.rev.len());
        let first = if self.wb.audit.log.is_some() { saved } else { 0 };
        let mut linked: std::collections::HashSet<usize> = Default::default();
        let mut rows: Vec<UnifiedAuditRow> = Vec::new();
        let slots: std::collections::HashMap<_, _> = self.doc.audit.rev.iter().enumerate()
            .filter_map(|(i, e)| Some((e.local_key(self.doc_uid)?, i))).collect();
        for s in state.pending_steps.iter().rev() {
            // 记录超过上限被丢弃后，绝对序号可能已不在列表中。
            let local = |at: usize| at.checked_sub(state.rev_dropped);
            let bound = s.revision_key.and_then(|key| slots.get(&key).copied());
            if let Some(i) = bound {
                linked.insert(i);
            } else if s.revision_key.is_none() && let Some((a, b)) = s.revisions
                && let Some(end) = local(b)
            {
                linked.extend(local(a).unwrap_or(0)..=end);
            }
            let owner = self.wb.sheets.iter().find(|sh| sh.identity == s.sheet_id);
            let sheet = owner.map_or(s.step.sheet_name.as_str(), |sh| sh.name.as_str());
            let mut row = audit_view::pending_step_row(s, sheet, None);
            // The absolute ordinal is a display aid, never a write credential.
            if let Some(idx) = bound.filter(|_| !s.cancelled) {
                self.attach_revision_address(&mut row, idx);
            } else if let Some((a,b)) = s.revisions {
                if a == b && let Some(i) = local(a) && let Some(e) = self.doc.audit.rev.get(i)
                    && s.revision_key.is_none() && !s.cancelled && !e.remote
                {
                    Self::revision_unavailable(&mut row, e);
                }
                // Evicted steps retain their own location, even if the local log
                // sample can no longer be undone. Resolve it on its original sheet.
                row.jump = owner.and_then(|sh| {
                    let (_, mut r, mut c) = row.jump.take()?;
                    let split = state.pending_structural_ops.partition_point(|op| op.seq <= s.seq);
                    for op in &state.pending_structural_ops[split..] {
                        if op.sheet_id == s.sheet_id {
                            (r,c) = op.op.map(r, c)?;
                        }
                    }
                    Some((sh.name.clone(), r, c))
                });
            }
            rows.push(row);
        }
        for idx in (first..self.doc.audit.rev.len()).rev() {
            // 已登记为操作步骤的不重复列出。
            if tracking && idx >= saved && (linked.contains(&idx) || self.doc.audit.rev[idx].remote) {
                continue;
            }
            rows.push(self.revision_row(idx, saved));
        }
        rows.sort_by(|a, b| b.pending.cmp(&a.pending).then(b.ts_ms.cmp(&a.ts_ms)));

        if let Some(log) = self.wb.audit.log.as_ref() {
            audit_view::committed_operation_rows(&mut rows, log, &state.local_archives.loaded.archives);
        }
        rows
    }

    /// 展开一条操作时显示的明细行。
    pub(crate) fn audit_operation_children(&self, op: audit_view::OpRef) -> Vec<UnifiedAuditRow> {
        let archives = &self.doc.audit.audit_state.local_archives.loaded.archives;
        self.wb
            .audit
            .log
            .as_ref()
            .map_or_else(Vec::new, |log| audit_view::operation_children(log, archives, op))
    }

    /// 本机编辑记录（尚未签名，或没有审计链时的历史）展开为面板行。
    pub(crate) fn revision_row(&self, idx: usize, saved: usize) -> UnifiedAuditRow {
        let will_sign =
            self.wb.audit.log.is_some() || self.doc.audit.audit_state.auto_enable_active(&self.wb);
        let pending = idx >= saved;
        let e = &self.doc.audit.rev[idx];
        let user_name = normalize_user_name(&e.who);
        let loc = if e.sheet.is_empty() {
            crate::i18n::pick("(工作簿)", "(Workbook)").to_string()
        } else {
            format!("{}!{}", e.sheet, e.range())
        };
        let jump = e
            .cells
            .first()
            .map(|ch| (e.sheet.clone(), ch.r, ch.c));
        let detail = e.delta_text();
        let action = if pending && will_sign {
            crate::i18n::format_ui!("待保存·{}", "Pending · {}", e.label)
        } else {
            e.label.clone()
        };
        let hover_tip: Arc<str> = if !pending {
            crate::i18n::pick("本机编辑记录：只保存在这台电脑上，没有写入文件，其他人看不到。", "Local changes are visible on this computer only. They are not stored in the file.").to_string()
        } else if will_sign {
            crate::i18n::pick("尚未保存落盘的编辑记录；按 Ctrl+S 保存 .xlsx 后将自动计算净变更并写入防篡改编辑审计记录。", "Unsaved changes. Press Ctrl+S to calculate net changes and save the audit history in .xlsx.").to_string()
        } else if is_ooxml_audit_unsupported_path(self.wb.path.as_deref()) {
            crate::i18n::pick("本次会话编辑记录（当前文件格式不支持内嵌审计签名链）", "Session edits only. This format does not support signed audit records.").to_string()
        } else {
            crate::i18n::pick("本次会话编辑记录（尚未开启内嵌审计；如需持久化记录可在上方开启编辑审计）", "Session edits only. Enable edit audit above to keep them in the file.").to_string()
        }
        .into();
        let search_haystack = format!(
            "{} {} {} {} {}",
            action, loc, detail, user_name, e.note
        )
        .to_lowercase();
        let mut row = UnifiedAuditRow {
            ts_ms: e.ts,
            kind: e.label.clone(),
            sheet: e.sheet.clone(),
            change: match e.cells.as_slice() {
                [only] => Some((only.before.summary(), only.after.summary())),
                _ => None,
            },
            pending,
            commit_seq: None,
            sheet_slot: None,
            user_name,
            author: (!e.remote)
                .then(|| self.app.audit_keypair.as_ref())
                .flatten()
                .filter(|_| self.wb.audit.log.is_some())
                .map(|kp| AuditAuthor {
                    display_name: e.who.clone(),
                    ..audit_store::current_author(&self.app.my_name, kp)
                }),
            action,
            location: loc,
            jump,
            detail,
            hover_tip,
            local_key: None,
            revert_rev_idx: None,
            badge_text: Some(if pending { crate::i18n::pick("待保存", "Pending") } else { crate::i18n::pick("本机记录", "Local") }.into()),
            badge_is_warn: false,
            search_haystack,
            ..UnifiedAuditRow::default()
        };
        if !e.remote {
            self.attach_revision_address(&mut row, idx);
        }
        row
    }

    /// 组装统一「编辑与防篡改记录」面板的展示行（最新在前）：
    /// 1. 尚未保存落盘的本次编辑（`self.rev[rev_count_at_last_save..]`，标记为待保存，本地格改支持「撤回」）；
    /// 2. 已签名落盘的防篡改审计提交明细（单元格净变更、批量/结构/样式/恢复缺口摘要、非创世状态变更）。
    ///    纯空创世快照 `#1` 展示于顶部核验横幅，不重复计入用户修改记录条数，使动态用户筛选下拉计数与表格行严格一致。
    pub(crate) fn build_unified_audit_rows(&self) -> Vec<UnifiedAuditRow> {
        let mut rows = Vec::new();

        // 1. 尚未签名落盘的本地/协作会话修订（最新在前）
        // 已签名的历史由审计链展示；没有审计链时，已保存的历史仍列出并标为本机记录。
        let saved = self.doc.audit.audit_state.rev_count_at_last_save.min(self.doc.audit.rev.len());
        let first = if self.wb.audit.log.is_some() { saved } else { 0 };
        for idx in (first..self.doc.audit.rev.len()).rev() {
            rows.push(self.revision_row(idx, saved));
        }

        // 2. 已签名落盘的不可篡改审计链提交（最新在前）
        if let Some(log) = self.wb.audit.log.as_ref() {
            for commit in log.commits.iter().rev() {
                push_commit_rows(&mut rows, log, commit, &log.author_dict, false);
            }
            for a in self.doc.audit.audit_state.local_archives.loaded.archives.iter().rev() {
                for commit in a.commits.iter().rev() {
                    push_commit_rows(&mut rows, log, commit, &a.author_dict, true);
                }
            }
        }

        rows
    }

    /// 把一条已签名记录当时的位置换算到当前工作簿：之后的插删行列会让数据换位。
    /// 数据已被删除或工作表已不存在时返回 `None`。
    pub(crate) fn resolve_audit_jump(&self, row: &UnifiedAuditRow) -> Option<(String, u32, u32)> {
        if let Some(key) = row.local_key {
            if self.doc_uid != key.owner { return None; }
            let e = self.doc.audit.rev.get(row.revert_rev_idx?)?;
            let t = *e.targets(&self.wb, key)?.first()?;
            return Some((self.wb.sheets[t.sheet].name.clone(), t.row, t.col));
        }
        let (name, r, c) = row.jump.clone()?;
        let (Some(seq), Some(slot), Some(log)) = (row.commit_seq, row.sheet_slot, self.wb.audit.log.as_ref())
        else {
            return Some((name, r, c));
        };
        let archives = &self.doc.audit.audit_state.local_archives.loaded.archives;
        let later = archives
            .iter()
            .flat_map(|a| a.commits.iter())
            .chain(log.commits.iter())
            .filter(|c| c.seq > seq)
            .map(Arc::as_ref);
        let (mut r, mut c) = sheetcore::audit_ops::map_coord_forward(later, slot, r, c)?;
        let sheet = self
            .wb
            .sheets
            .iter()
            .find(|s| s.audit_sheet_idx == Some(slot))
            .or_else(|| self.wb.sheets.iter().find(|s| s.name == name))?;
        for op in &self.doc.audit.audit_state.pending_structural_ops {
            if op.sheet_id == sheet.identity {
                (r, c) = op.op.map(r, c)?;
            }
        }
        Some((sheet.name.clone(), r, c))
    }

    /// 缓存并按需刷新统一审计面板的 `all_rows`、`user_counts` 与 `filtered_indices`。
    /// 稳态帧零分配、仅返回 `Arc` 引用计数克隆；仅改筛选词或筛选用户时只重算 `filtered_indices`。
    pub(crate) fn refresh_unified_audit_panel_cache(
        &mut self,
    ) -> (
        Arc<Vec<UnifiedAuditRow>>,
        Arc<Vec<(String, usize)>>,
        Arc<Vec<usize>>,
    ) {
        let doc_uid = self.doc_uid;
        let doc_gen = self.doc_gen;
        let wb_epoch = self.workspace.wb_epoch;
        let rev_len = self.doc.audit.rev.len();
        let rev_count_at_last_save = self.doc.audit.audit_state.rev_count_at_last_save;
        let archives_version = self.doc.audit.audit_state.local_archives.version;
        let net_detail = self.dialogs.review.rev_filter.net_detail;
        let steps = &self.doc.audit.audit_state.pending_steps;
        let view_sig = steps.last().map_or((net_detail, 0, 0, 0), |s| {
            (net_detail, steps.len(), s.seq, s.step.cells)
        });
        let rev_first_ts = self.doc.audit.rev.first().map(|e| e.ts);
        let rev_last_sig = self
            .doc
            .audit
            .rev
            .last()
            .map(|e| (e.ts, e.cells.len(), e.who.len(), e.label.len(), e.note.len(), e.remote));
        let auto_enable_active = self.doc.audit.audit_state.auto_enable_active(&self.wb);

        let rows_hit = self
            .doc
            .audit
            .audit_state
            .panel_cache
            .rows_key
            .as_ref()
            .is_some_and(|k| {
                k.matches(
                    doc_uid,
                    doc_gen,
                    wb_epoch,
                    rev_len,
                    rev_count_at_last_save,
                    archives_version,
                    view_sig,
                    rev_first_ts,
                    rev_last_sig,
                    self.wb.audit.log.as_deref(),
                    auto_enable_active,
                    self.wb.path.as_deref(),
                )
            });

        if !rows_hit {
            let mut built_rows = if net_detail {
                self.build_unified_audit_rows()
            } else {
                self.build_operation_rows()
            };
            crate::audit_view::resolve_user_labels(&mut built_rows);
            let sheets = crate::audit_view::count_values(built_rows.iter().map(|r| r.sheet.as_str()));
            let actions = crate::audit_view::count_values(
                built_rows.iter().map(|r| crate::audit_view::action_group(&r.kind)),
            );
            let built_counts = collect_user_filter_counts(&built_rows);
            let new_key = AuditRowsCacheKey::from_state(
                doc_uid,
                doc_gen,
                wb_epoch,
                rev_len,
                rev_count_at_last_save,
                archives_version,
                view_sig,
                rev_first_ts,
                rev_last_sig,
                self.wb.audit.log.as_deref(),
                auto_enable_active,
                self.wb.path.as_deref(),
            );
            let cache = &mut self.doc.audit.audit_state.panel_cache;
            cache.rows_key = Some(new_key);
            cache.rows_version = cache.rows_version.wrapping_add(1);
            cache.all_rows = Arc::new(built_rows);
            cache.user_counts = Arc::new(built_counts);
            cache.sheet_counts = Arc::new(sheets);
            cache.action_counts = Arc::new(actions);
            cache.children = None;
            cache.filter_valid = false;
            cache.rows_builds = cache.rows_builds.saturating_add(1);
        }

        if !self.dialogs.review.rev_filter_who.is_empty()
            && !self
                .doc
                .audit
                .audit_state
                .panel_cache
                .user_counts
                .iter()
                .any(|(u, _)| u == &self.dialogs.review.rev_filter_who)
        {
            self.dialogs.review.rev_filter_who.clear();
        }

        let cache = &mut self.doc.audit.audit_state.panel_cache;
        let filter = &mut self.dialogs.review.rev_filter;
        for (value, options) in
            [(&mut filter.sheet, &cache.sheet_counts), (&mut filter.action, &cache.action_counts)]
        {
            if !value.is_empty() && !options.iter().any(|(v, _)| v == value) {
                value.clear();
            }
        }
        let since = filter.range.since(sheetcore::revision::now_ms());
        let (only_sheet, only_action) = (filter.sheet.as_str(), filter.action.as_str());
        let filter_hit = cache.filter_valid
            && cache.filter_view.0 == since
            && cache.filter_view.1 == only_sheet
            && cache.filter_view.2 == only_action
            && cache.filter_rows_version == cache.rows_version
            && cache.filter_who == self.dialogs.review.rev_filter_who
            && cache.filter_kw == self.dialogs.review.rev_filter_kw;

        if !filter_hit {
            let who = self.dialogs.review.rev_filter_who.as_str();
            let kw_q = self.dialogs.review.rev_filter_kw.trim().to_lowercase();
            let filtered: Vec<usize> = cache
                .all_rows
                .iter()
                .enumerate()
                .filter(|(_, r)| {
                    if !who.is_empty() && r.user_name != who {
                        return false;
                    }
                    if r.ts_ms < since
                        || (!only_sheet.is_empty() && r.sheet != only_sheet)
                        || (!only_action.is_empty()
                            && crate::audit_view::action_group(&r.kind) != only_action)
                    {
                        return false;
                    }
                    if !kw_q.is_empty() && !r.search_haystack.contains(&kw_q) {
                        return false;
                    }
                    true
                })
                .map(|(i, _)| i)
                .collect();
            cache.filtered_indices = Arc::new(filtered);
            cache.filter_rows_version = cache.rows_version;
            cache.filter_view = (since, only_sheet.to_string(), only_action.to_string());
            cache.filter_who.clear();
            cache.filter_who.push_str(&self.dialogs.review.rev_filter_who);
            cache.filter_kw.clear();
            cache.filter_kw.push_str(&self.dialogs.review.rev_filter_kw);
            cache.filter_valid = true;
            cache.filter_builds = cache.filter_builds.saturating_add(1);
        }

        (
            Arc::clone(&cache.all_rows),
            Arc::clone(&cache.user_counts),
            Arc::clone(&cache.filtered_indices),
        )
    }

    /// 底部状态栏右侧审计状态徽章（未开启审计的普通文档不显示，避免打扰；点击直达统一编辑与审计记录面板）
    pub(crate) fn draw_audit_status_pill(&mut self, ui: &mut egui::Ui) {
        let pal = crate::theme::palette();
        let pending_upgrade = self.doc.audit.audit_state.pending_upgrade_strict;
        let en = crate::i18n::is_en();
        let (label, fg, bg, normal, show_warn_icon, tip) =
            if let Some(ver) = self.doc.audit.audit_state.verification.as_ref() {
                match ver.severity {
                    AuditSeverity::Verified => {
                        let lbl = if pending_upgrade {
                            if en { format!("Pending Strict #{}", ver.head_seq) } else { format!("待升严格 #{}", ver.head_seq) }
                        } else if ver.strict_tamper_alert {
                            if en { format!("Strict Audit #{}", ver.head_seq) } else { format!("严格防篡改 #{}", ver.head_seq) }
                        } else if en {
                            format!("Audit #{}", ver.head_seq)
                        } else {
                            format!("审计记录 #{}", ver.head_seq)
                        };
                        let mode_desc = if ver.strict_tamper_alert {
                            crate::i18n::pick("严格防篡改审计链完整", "Strict tamper-evident audit chain verified")
                        } else {
                            crate::i18n::pick("编辑审计记录完整（兼容 WPS/Excel）", "Edit audit chain verified (WPS/Excel compatible)")
                        };
                        let tip = if en {
                            format!(
                                "{mode_desc} ({} rev, {:.1} KB) · Click to inspect",
                                ver.head_seq,
                                ver.embedded_bytes as f64 / 1024.0
                            )
                        } else {
                            format!(
                                "{mode_desc}（共 {} 版，{:.1} KB）· 点击查看记录",
                                ver.head_seq,
                                ver.embedded_bytes as f64 / 1024.0
                            )
                        };
                        (lbl, pal.accent, pal.accent_tint, true, false, tip)
                    }
                    AuditSeverity::Warning if ver.is_external_or_info_only() => {
                        let is_stripped = ver
                            .issues
                            .iter()
                            .any(|i| i.kind == AuditIssueKind::AuditStripped);
                        if ver.has_external_gap() {
                            (
                                if en { format!("External Edit #{}", ver.head_seq) } else { format!("外部已改 #{}", ver.head_seq) },
                                pal.text_weak,
                                pal.hover,
                                true,
                                false,
                                crate::i18n::pick(
                                    "检测到 WPS/Excel 等外部软件修改过文件（普通审计模式不触发红警）；在 CELLAN 保存后将自动衔接记录 · 点击查看",
                                    "Modified externally in WPS/Excel (standard audit mode). Saving in CELLAN will continue the chain · Click to inspect",
                                )
                                .to_string(),
                            )
                        } else if is_stripped {
                            (
                                crate::i18n::pick("审计已清除", "Audit Cleared").to_string(),
                                pal.text_weak,
                                pal.hover,
                                true,
                                false,
                                crate::i18n::pick(
                                    "外部软件另存时清理了内嵌审计数据 · 点击查看或重新开启",
                                    "Embedded audit log was removed by external software · Click to inspect or re-enable",
                                )
                                .to_string(),
                            )
                        } else {
                            let lbl = if pending_upgrade {
                                if en { format!("Pending Strict #{}", ver.head_seq) } else { format!("待升严格 #{}", ver.head_seq) }
                            } else if ver.strict_tamper_alert {
                                if en { format!("Strict Audit #{}", ver.head_seq) } else { format!("严格防篡改 #{}", ver.head_seq) }
                            } else if en {
                                format!("Audit #{}", ver.head_seq)
                            } else {
                                format!("审计记录 #{}", ver.head_seq)
                            };
                            let tip = if en {
                                format!(
                                    "Audit chain continued ({} rev, {} notes) · Click to inspect",
                                    ver.head_seq,
                                    ver.issues.len()
                                )
                            } else {
                                format!(
                                    "审计记录已衔接（共 {} 版，含 {} 项说明）· 点击查看",
                                    ver.head_seq,
                                    ver.issues.len()
                                )
                            };
                            (lbl, pal.accent, pal.accent_tint, true, false, tip)
                        }
                    }
                    AuditSeverity::Warning => (
                        if en { format!("Key Changed #{}", ver.head_seq) } else { format!("身份变更 #{}", ver.head_seq) },
                        pal.warn_fg,
                        pal.warn_bg,
                        false,
                        true,
                        crate::i18n::pick(
                            "检测到作者签名公钥指纹发生变化（请核实是否更换设备）· 点击查看",
                            "Author signing key fingerprint changed (verify device change) · Click to inspect",
                        )
                        .to_string(),
                    ),
                    AuditSeverity::Tampered => (
                        crate::i18n::pick("防篡改异常", "Tamper Alert").to_string(),
                        pal.err_fg,
                        pal.err_bg,
                        false,
                        true,
                        if en {
                            format!(
                                "{} critical tamper alert(s) detected · Click to inspect",
                                ver.issues.len()
                            )
                        } else {
                            format!(
                                "检测到 {} 项防篡改高危异常 · 立即点击查看",
                                ver.issues.len()
                            )
                        },
                    ),
                }
            } else if self.doc.audit.audit_state.auto_enable_active(&self.wb) {
                let strict = self.doc.audit.audit_state.pending_strict_tamper_alert;
                (
                    if strict {
                        crate::i18n::pick("严格审计待保存", "Strict Audit Pending").to_string()
                    } else {
                        crate::i18n::pick("审计待保存", "Audit Pending").to_string()
                    },
                    pal.accent,
                    pal.accent_tint,
                    true,
                    false,
                    if strict {
                        crate::i18n::pick(
                            "已开启严格防篡改审计：按 Ctrl+S 保存 .xlsx 后生成签名链 · 点击查看",
                            "Strict tamper-evident audit enabled: press Ctrl+S to sign .xlsx chain · Click to inspect",
                        )
                        .to_string()
                    } else {
                        crate::i18n::pick(
                            "已开启编辑审计记录（兼容 WPS/Excel）：按 Ctrl+S 保存 .xlsx 后生成签名链 · 点击查看",
                            "Edit audit enabled (WPS/Excel compatible): press Ctrl+S to sign .xlsx chain · Click to inspect",
                        )
                        .to_string()
                    },
                )
            } else {
                return;
            };
        ui.add_space(6.0);
        let text_col = if normal { pal.text_weak } else { fg };
        let galley = ui.painter().layout_no_wrap(
            label.clone(),
            egui::FontId::proportional(11.0),
            text_col,
        );
        let icon_extra = if show_warn_icon { 15.0 } else { 0.0 };
        let pad_x = 6.0;
        let pill_size = egui::Vec2::new(galley.size().x + pad_x * 2.0 + icon_extra, 18.0);
        let (rect, response) = ui.allocate_exact_size(pill_size, egui::Sense::click());
        if response.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let fill = if !normal {
            if response.hovered() {
                ui_kit::lerp_color(bg, fg, 0.12)
            } else {
                bg
            }
        } else if response.hovered() {
            pal.hover
        } else {
            Color32::TRANSPARENT
        };
        if fill != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, 3.0, fill);
        }
        if !normal {
            let border = if fg == pal.err_fg {
                pal.err_border()
            } else if fg == pal.warn_fg {
                pal.warn_border()
            } else {
                pal.info_border()
            };
            ui.painter().rect_stroke(
                rect,
                3.0,
                egui::Stroke::new(1.0_f32, border),
                egui::StrokeKind::Inside,
            );
        }
        let mut tx_x = rect.left() + pad_x;
        if show_warn_icon {
            let icon_r = egui::Rect::from_center_size(
                egui::pos2(tx_x + 5.5, rect.center().y),
                egui::Vec2::splat(11.0),
            );
            ui_icons::draw_warn_vector(ui.painter(), icon_r, fg);
            tx_x += icon_extra;
        }
        let tpos = egui::Align2::LEFT_CENTER
            .anchor_size(egui::pos2(tx_x, rect.center().y), galley.size())
            .min;
        ui.painter().galley(tpos, galley, text_col);
        ui_kit::focus_ring(ui, &response, rect, 3.0);
        ui_kit::a11y_name(&response, &label, true, None);
        if response.on_hover_text(tip).clicked() {
            self.open_audit_panel();
        }
    }

    fn strict_audit_warning(shared: bool) -> &'static str {
        if shared {
            crate::i18n::pick(
                "确认后无法撤回。通过校验后，严格防篡改立即对所有协作者生效且不可降级。请保存共享原件。外部修改或清除审计记录将触发高危告警。",
                "You cannot withdraw this choice. Once validated, strict mode takes effect immediately for everyone and cannot be reversed. Save the shared original. External edits or removal of audit records trigger high-risk alerts.",
            )
        } else {
            crate::i18n::pick(
                "严格防篡改在保存后不可降级。用 WPS 或 Excel 修改文件或清除审计记录会触发高危告警。",
                "Strict mode cannot be reversed after saving. External edits in WPS or Excel and removal of audit records will trigger high-risk alerts.",
            )
        }
    }

    // Keep confirmation local to this document and this open panel. Do not mark the
    // workbook dirty or send a guest request until the explicit second click.
    fn strict_audit_controls(&mut self, ui: &mut egui::Ui, requested: bool, panel: &str) {
        use crate::i18n::pick;
        let audit = &self.doc.audit.audit_state;
        let guest = self.net.as_ref().is_some_and(|n| !n.hosting);
        let saving = self.tasks.saving.is_some();
        let pending = audit.pending_upgrade_strict
            || (audit.auto_enable_active(&self.wb) && audit.pending_strict_tamper_alert);
        if pending && !guest && !self.wb.audit.log.as_ref().is_some_and(|l| l.is_strict_tamper_alert()) {
            if ui.add_enabled_ui(!saving, |ui| {
                ui_kit::secondary_button(ui, pick("改回普通审计", "Use standard audit"))
            }).inner.clicked() {
                self.doc.audit.audit_state.pending_strict_tamper_alert = false;
                self.doc.audit.audit_state.pending_upgrade_strict = false;
                self.finish_post_mutation_effects(
                    &sheetcore::tx::RecalcScope::None, false, false, false, None,
                );
                self.status = pick("已取消严格防篡改，保留普通审计", "Strict mode cancelled. Standard audit retained.").into();
            }
            return;
        }
        if !(audit.can_opt_in(&self.wb) || audit.can_upgrade_to_strict(&self.wb)) {
            return;
        }
        let shared = guest || self.shared_audit_writer();
        let id = ui.make_persistent_id(("strict_audit_confirm", panel, self.doc_uid, guest, shared));
        let pass = ui.ctx().cumulative_pass_nr();
        let confirming = ui.data(|d| d.get_temp::<u64>(id)).is_some_and(|last| pass <= last + 1);
        if !requested && !confirming {
            return;
        }
        ui.label(RichText::new(Self::strict_audit_warning(shared)).color(crate::theme::palette().warn_fg));
        let (cancel, confirm) = ui.horizontal_wrapped(|ui| {
            let cancel = ui_kit::secondary_button(ui, pick("取消", "Cancel")).clicked();
            let label = pick("确认开启严格防篡改", "Confirm strict mode");
            let confirm = ui.add_enabled_ui(!saving && !requested, |ui| {
                ui_kit::danger_button(ui, label, true)
            }).inner.clicked();
            (cancel, confirm)
        }).inner;
        if cancel || confirm {
            ui.data_mut(|d| d.remove::<u64>(id));
            if confirm && !cancel {
                self.opt_in_audit_for_current_workbook(true);
            }
        } else {
            ui.data_mut(|d| d.insert_temp(id, pass));
        }
    }

    /// Backstage「文件 → 信息」中的编辑审计与防篡改状态卡片
    pub(crate) fn draw_backstage_audit_section(&mut self, ui: &mut egui::Ui, close: &mut bool) {
        let pal = crate::theme::palette();
        let mut request_strict = false;
        let audit_available = self.audit_mode_available();
        ui.add_space(8.0);
        ui.separator();
        ui.add_space(6.0);
        ui.label(RichText::new(crate::i18n::pick("编辑审计", "Edit audit")).strong().size(13.0));
        ui.label(
            RichText::new(crate::i18n::pick("按单元格记录修改人、时间与前后变化，便于追溯单格改动（区别于上方按保存时间恢复的本地版本历史）。", "Track who changed each cell, when, and what changed. Local version history above restores entire saved files."))
                .size(11.0)
                .color(pal.text_weak),
        );
        ui.add_space(4.0);
        if let Some(ver) = self.doc.audit.audit_state.verification.clone() {
            let is_stripped = ver
                .issues
                .iter()
                .any(|i| i.kind == AuditIssueKind::AuditStripped);
            let (badge, col, warn_icon) = match ver.severity {
                AuditSeverity::Verified => (
                    if ver.strict_tamper_alert {
                        crate::i18n::pick("严格防篡改 · 密码学核验完整", "Strict mode · Verified")
                    } else {
                        crate::i18n::pick("编辑审计已开启 · 核验完整（兼容 WPS/Excel）", "Edit audit enabled · Verified (WPS/Excel compatible)")
                    },
                    pal.accent,
                    false,
                ),
                AuditSeverity::Warning if ver.is_external_or_info_only() => {
                    if ver.has_external_gap() {
                        (
                            crate::i18n::pick("编辑审计已开启 · 外部软件曾修改（保存后自动衔接）", "Edit audit enabled · External changes detected. Save to reconnect the history."),
                            pal.brand_ink(),
                            false,
                        )
                    } else if is_stripped {
                        (crate::i18n::pick("审计记录已被外部软件清理", "Audit records removed by another application"), pal.text, false)
                    } else {
                        (crate::i18n::pick("编辑审计已开启 · 含外部编辑衔接记录", "Edit audit enabled · Includes external edits"), pal.accent, false)
                    }
                }
                AuditSeverity::Warning => (crate::i18n::pick("审计提醒 · 作者身份指纹发生变化", "Audit warning · Author fingerprint changed"), pal.warn_fg, true),
                AuditSeverity::Tampered => (crate::i18n::pick("检测到防篡改高危异常", "High-risk tampering detected"), pal.err_fg, true),
            };
            ui.horizontal(|ui| {
                if warn_icon {
                    let (irect, _) =
                        ui.allocate_exact_size(egui::Vec2::splat(14.0), egui::Sense::hover());
                    ui_icons::draw_warn_vector(ui.painter(), irect, col);
                }
                ui.label(RichText::new(badge).size(13.0).strong().color(col));
            });
            if let Some(log) = self.wb.audit.log.as_ref() {
                let mode_tag = if log.is_strict_tamper_alert() {
                    crate::i18n::pick("严格防篡改", "Strict")
                } else if self.doc.audit.audit_state.pending_upgrade_strict {
                    crate::i18n::pick("待保存升级严格防篡改", "Strict mode pending save")
                } else {
                    crate::i18n::pick("普通审计（兼容 WPS/Excel）", "Standard (WPS/Excel compatible)")
                };
                ui.label(
                    RichText::new(crate::i18n::format_ui!(
                        "模式：{mode_tag} · 文档标识：{} · 审计链高度：#{}（明细 {} 条 + 折叠 {} 条）· {:.1} / {} KB", "{mode_tag} · ID {} · Revision #{} ({} detailed + {} archived) · {:.1} / {} KB",
                        audit_store::safe_prefix(&log.doc_id, 12),
                        ver.head_seq,
                        ver.detailed_commit_count,
                        ver.rolled_up_commit_count,
                        ver.embedded_bytes as f64 / 1024.0,
                        log.max_embedded_bytes / 1024,
                    ))
                    .size(11.0)
                    .weak(),
                );
            }
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if ui_kit::primary_button(ui, crate::i18n::pick("查看编辑审计记录", "View audit log")).clicked() {
                    self.open_audit_panel();
                    *close = true;
                }
                if audit_available && self.doc.audit.audit_state.can_upgrade_to_strict(&self.wb) {
                    if ui_kit::secondary_button(ui, crate::i18n::pick("升级为严格防篡改", "Upgrade to strict mode")).clicked() {
                        request_strict = true;
                    }
                }
                if audit_available
                    && self.wb.audit.log.is_none()
                    && self.doc.audit.audit_state.can_opt_in(&self.wb)
                {
                    if ui_kit::secondary_button(ui, crate::i18n::pick("重新开启编辑审计", "Enable audit again")).clicked() {
                        self.opt_in_audit_for_current_workbook(false);
                    }
                }
                let clean_lbl = if self.wb.has_vba {
                    crate::i18n::pick(
                        "导出对外副本（无审计记录）(.xlsm)…",
                        "Export copy without audit history (.xlsm)…",
                    )
                } else {
                    crate::i18n::pick(
                        "导出对外副本（无审计记录）(.xlsx)…",
                        "Export copy without audit history (.xlsx)…",
                    )
                };
                if self.wb.audit.log.is_some()
                    && ui_kit::secondary_button(ui, clean_lbl).clicked()
                {
                    *close = true;
                    self.export_clean_copy_dialog();
                }
            });
        } else if self.doc.audit.audit_state.auto_enable_active(&self.wb) {
            let strict = self.doc.audit.audit_state.pending_strict_tamper_alert;
            ui.label(
                RichText::new(if strict {
                    crate::i18n::pick("已勾选严格防篡改 · 按 Ctrl+S 保存 .xlsx 后生效", "Strict mode pending · Press Ctrl+S to save as .xlsx")
                } else {
                    crate::i18n::pick("已勾选编辑审计 · 按 Ctrl+S 保存 .xlsx 后生效", "Edit audit pending · Press Ctrl+S to save as .xlsx")
                })
                .size(13.0)
                .strong()
                .color(pal.accent),
            );
            ui.label(
                RichText::new(if strict {
                    crate::i18n::pick("保存时将内嵌防篡改修改记录并锁定严格告警：外部软件修改或清除审计记录将触发高危红警。", "Saving embeds the audit history and locks strict mode. External edits or removal of audit records will trigger high-risk alerts.")
                } else {
                    crate::i18n::pick("保存时将内嵌防篡改修改记录与单元格修改历史；与 WPS/Excel 交叉编辑时仅温和衔接，不弹红警。", "Saving embeds the audit history. Changes made in WPS or Excel are tracked without high-risk alerts.")
                })
                .size(11.0)
                .weak(),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if ui_kit::primary_button(ui, crate::i18n::pick("查看编辑审计记录", "View audit log")).clicked() {
                    self.open_audit_panel();
                    *close = true;
                }
                if !strict
                    && audit_available
                    && ui_kit::secondary_button(ui, crate::i18n::pick("改用严格防篡改", "Use strict mode")).clicked()
                {
                    request_strict = true;
                }
            });
        } else if self.doc.audit.audit_state.can_opt_in(&self.wb) {
            ui.label(
                RichText::new(crate::i18n::pick("未开启（默认关闭，方便与 WPS / Excel 交替编辑）", "Off by default for easy editing in WPS or Excel"))
                    .size(12.0)
                    .color(pal.text_weak),
            );
            ui.label(
                RichText::new(crate::i18n::pick("按需开启后，保存 .xlsx 时内嵌防篡改修改记录与单元格修改历史，便于追溯单元格改动。", "Enable audit to store tamper-evident cell history when you save an .xlsx file."))
                    .size(11.0)
                    .weak(),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if audit_available && ui_kit::primary_button(ui, crate::i18n::pick("开启编辑审计", "Enable edit audit")).clicked() {
                    self.opt_in_audit_for_current_workbook(false);
                }
                if audit_available && ui_kit::secondary_button(ui, crate::i18n::pick("开启严格防篡改", "Enable strict mode")).clicked() {
                    request_strict = true;
                }
                if ui_kit::secondary_button(ui, crate::i18n::pick("查看本次编辑记录", "View session changes")).clicked() {
                    self.open_audit_panel();
                    *close = true;
                }
            });
        } else {
            ui.label(
                RichText::new(crate::i18n::pick("当前文件格式不支持内嵌审计签名链；如需开启请先另存为 .xlsx。", "To embed a signed audit history, save as .xlsx first."))
                    .size(11.0)
                    .weak(),
            );
            ui.add_space(4.0);
            if ui_kit::secondary_button(ui, crate::i18n::pick("查看本次编辑记录", "View session changes")).clicked() {
                self.open_audit_panel();
                *close = true;
            }
        }
        self.strict_audit_controls(ui, request_strict, "backstage");
    }

    /// 统一的「编辑与审计记录」单页列表面板（融合 P2 表格体验、动态用户下拉筛选、审计算法验真与导出）
    pub(crate) fn draw_unified_audit_panel(
        &mut self,
        ui: &mut egui::Ui,
        jump: &mut Option<(String, u32, u32)>,
        revert: &mut Option<(usize, sheetcore::revision::RevisionKey)>,
    ) {
        let pal = crate::theme::palette();
        let audit_available = self.audit_mode_available();
        let mut do_export_csv = false;
        let mut do_export_clean = false;
        let mut do_export_archive = false;
        let mut do_verify_archive = false;
        let mut do_reverify = false;
        let mut do_trust = false;
        let mut do_opt_in_normal = false;
        let mut do_opt_in_strict = false;
        let mut do_upgrade_strict = false;

        let log_opt = self.wb.audit.log.clone();
        let ver_opt = self.doc.audit.audit_state.verification.clone();

        // 1. 顶部紧凑审计状态横幅
        if let Some(ref ver) = ver_opt {
            let is_stripped = ver
                .issues
                .iter()
                .any(|i| i.kind == AuditIssueKind::AuditStripped);
            let calm_info_only =
                ver.severity == AuditSeverity::Warning && ver.is_external_or_info_only();
            let (title, fg, bg, border_col) = match ver.severity {
                AuditSeverity::Verified => {
                    let t = if self.doc.audit.audit_state.pending_upgrade_strict {
                        crate::i18n::format_ui!("编辑审计核验完整（共 #{} 版 · 待保存升级严格防篡改）", "Audit verified (#{} · Strict mode pending save)", ver.head_seq)
                    } else if ver.strict_tamper_alert {
                        crate::i18n::format_ui!("严格防篡改核验完整（共 #{} 版）", "Strict mode verified (#{})", ver.head_seq)
                    } else {
                        crate::i18n::format_ui!("编辑审计核验完整（共 #{} 版 · 兼容 WPS/Excel）", "Audit verified (#{} · WPS/Excel compatible)", ver.head_seq)
                    };
                    (t, pal.accent, pal.accent_tint, pal.accent_border())
                }
                AuditSeverity::Warning if calm_info_only => {
                    let t = if ver.has_external_gap() {
                        crate::i18n::format_ui!("外部软件已修改（共 #{} 版 · 保存后自动衔接）", "External changes (#{} · Save to reconnect history)", ver.head_seq)
                    } else if is_stripped {
                        crate::i18n::pick("审计记录已被外部软件清理", "Audit records removed by another application").to_string()
                    } else if ver.strict_tamper_alert {
                        crate::i18n::format_ui!("严格防篡改核验通过（共 #{} 版 · 含 {} 项说明）", "Strict mode verified (#{} · {} notes)", ver.head_seq, ver.issues.len())
                    } else {
                        crate::i18n::format_ui!("编辑审计完整（共 #{} 版 · 含外部编辑衔接记录）", "Audit verified (#{} · Includes external edits)", ver.head_seq)
                    };
                    (t, pal.brand_ink(), pal.info_bg, pal.info_border())
                }
                AuditSeverity::Warning => (
                    crate::i18n::format_ui!("审计提醒：作者身份指纹发生变化（共 #{} 版）", "Author fingerprint changed (#{})", ver.head_seq),
                    pal.warn_fg,
                    pal.warn_bg,
                    pal.warn_border(),
                ),
                AuditSeverity::Tampered => (
                    crate::i18n::format_ui!("检测到 {} 项高危防篡改异常！", "High-risk audit issues detected ({})", ver.issues.len()),
                    pal.err_fg,
                    pal.err_bg,
                    pal.err_border(),
                ),
            };
            egui::Frame::NONE
                .fill(bg)
                .stroke(egui::Stroke::new(1.0_f32, border_col))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui_kit::compact_button(ui, crate::i18n::pick("重新核验", "Verify again")).clicked() {
                                do_reverify = true;
                            }
                            if ver.path_replacement_can_be_trusted() {
                                let confirm_id = ui.id().with("trust_replaced_audit_file");
                                let confirming = ui.data(|d| d.get_temp(confirm_id).unwrap_or(false));
                                let label = if confirming { crate::i18n::pick("确认信任？", "Confirm trust?") } else { crate::i18n::pick("信任此文件", "Trust this file") };
                                if ui_kit::compact_button(ui, label)
                                    .on_hover_text(crate::i18n::pick("确认同事或您本人替换了这份文件时使用。之后本机以当前文件为准核对，不再提示审计链不一致", "Only use this if you or a colleague replaced this file. This computer will use the current file as the audit baseline."))
                                    .clicked()
                                {
                                    do_trust = confirming;
                                    ui.data_mut(|d| d.insert_temp(confirm_id, !confirming));
                                }
                            }
                            if audit_available && self.doc.audit.audit_state.can_upgrade_to_strict(&self.wb)
                            {
                                if ui_kit::compact_button(ui, crate::i18n::pick("升级严格防篡改", "Use strict mode"))
                                    .on_hover_text(Self::strict_audit_warning(self.shared_audit_writer() || self.net.as_ref().is_some_and(|n| !n.hosting)))
                                    .clicked()
                                {
                                    do_upgrade_strict = true;
                                }
                            }
                            if audit_available
                                && log_opt.is_none()
                                && self.doc.audit.audit_state.can_opt_in(&self.wb)
                            {
                                if ui_kit::compact_button(ui, crate::i18n::pick("重新开启编辑审计", "Enable audit again")).clicked() {
                                    do_opt_in_normal = true;
                                }
                            }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                let (irect, _) = ui.allocate_exact_size(
                                    egui::Vec2::splat(14.0),
                                    egui::Sense::hover(),
                                );
                                match ver.severity {
                                    AuditSeverity::Verified => {
                                        ui_kit::paint_check(ui.painter(), irect.center(), 11.0, fg);
                                    }
                                    AuditSeverity::Warning if calm_info_only => {
                                        ui_icons::draw_info_vector(ui.painter(), irect, fg);
                                    }
                                    AuditSeverity::Warning | AuditSeverity::Tampered => {
                                        ui_icons::draw_warn_vector(ui.painter(), irect, fg);
                                    }
                                }
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&title).strong().size(12.0).color(fg),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&title);
                            });
                        });
                    });
                    if let Some(ref log) = log_opt {
                        let genesis_who = log
                            .commits
                            .first()
                            .and_then(|c| log.author_of(c.committer_idx))
                            .map(|a| a.display_name.as_str())
                            .unwrap_or("");
                        let genesis_hint = if genesis_who.is_empty() {
                            String::new()
                        } else {
                            crate::i18n::format_ui!("基线:{genesis_who} · ", "Baseline {genesis_who} · ")
                        };
                        ui.add_space(2.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(crate::i18n::format_ui!(
                                    "{genesis_hint}ID:{} · {:.1}/{}KB · 溯源 {}格", "{genesis_hint}ID {} · {:.1}/{} KB · {} cells",
                                    audit_store::safe_prefix(&log.doc_id, 8),
                                    ver.embedded_bytes as f64 / 1024.0,
                                    log.max_embedded_bytes / 1024,
                                    ver.blame_count
                                ))
                                .size(11.0)
                                .color(pal.text_weak),
                            )
                            .wrap(),
                        );
                    }
                    if !ver.issues.is_empty() {
                        ui.add_space(3.0);
                        for issue in &ver.issues {
                            let icol = match issue.severity {
                                AuditSeverity::Tampered => pal.err_fg,
                                AuditSeverity::Warning
                                    if issue.kind == AuditIssueKind::IdentityKeyChanged =>
                                {
                                    pal.warn_fg
                                }
                                AuditSeverity::Warning => pal.text_weak,
                                AuditSeverity::Verified => pal.accent,
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("• {}", issue.message))
                                        .size(11.0)
                                        .color(icol),
                                )
                                .wrap(),
                            );
                        }
                    }
                });
        } else if self.doc.audit.audit_state.auto_enable_active(&self.wb) {
            let strict = self.doc.audit.audit_state.pending_strict_tamper_alert;
            egui::Frame::NONE
                .fill(pal.accent_tint)
                .stroke(egui::Stroke::new(1.0_f32, pal.accent_border()))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if !strict && audit_available && ui_kit::compact_button(ui, crate::i18n::pick("改为严格防篡改", "Use strict mode")).clicked() {
                                do_opt_in_strict = true;
                            }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                let (irect, _) = ui.allocate_exact_size(
                                    egui::Vec2::splat(14.0),
                                    egui::Sense::hover(),
                                );
                                ui_kit::paint_check(ui.painter(), irect.center(), 11.0, pal.accent);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(if strict {
                                            crate::i18n::pick("已勾选「严格防篡改审计」· 按 Ctrl+S 保存 .xlsx 后生成签名链并锁定严格告警", "Strict mode selected. Press Ctrl+S to save as .xlsx and lock strict alerts.")
                                        } else {
                                            crate::i18n::pick("已勾选「编辑审计记录」· 按 Ctrl+S 保存 .xlsx 后生成防篡改修改记录（兼容 WPS/Excel）", "Audit selected. Press Ctrl+S to save a tamper-evident history in .xlsx (WPS/Excel compatible).")
                                        })
                                        .size(12.0)
                                        .color(pal.accent),
                                    )
                                    .wrap(),
                                );
                            });
                        });
                    });
                });
        } else if self.doc.audit.audit_state.can_opt_in(&self.wb) {
            egui::Frame::NONE
                .fill(pal.info_bg)
                .stroke(egui::Stroke::new(1.0_f32, pal.info_border()))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_top(|ui| {
                        let (irect, _) =
                            ui.allocate_exact_size(egui::Vec2::splat(14.0), egui::Sense::hover());
                        ui_icons::draw_info_vector(ui.painter(), irect, pal.brand_ink());
                        ui.vertical(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(crate::i18n::pick("编辑审计默认关闭，方便与 WPS / Excel 自由交替编辑；按需开启后可留存防篡改修改记录与单元格修改历史。", "Edit audit is off by default for compatibility with WPS and Excel. Enable it to keep tamper-evident cell history."))
                                        .size(12.0)
                                        .color(pal.text),
                                )
                                .wrap(),
                            );
                            if audit_available {
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    if ui_kit::primary_button(ui, crate::i18n::pick("开启编辑审计（兼容 WPS）", "Enable edit audit")).clicked() {
                                        do_opt_in_normal = true;
                                    }
                                    if ui_kit::secondary_button(ui, crate::i18n::pick("开启严格防篡改", "Enable strict mode")).clicked() {
                                        do_opt_in_strict = true;
                                    }
                                });
                            }
                        });
                    });
                });
        } else {
            egui::Frame::NONE
                .fill(pal.info_bg)
                .stroke(egui::Stroke::new(1.0_f32, pal.info_border()))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_top(|ui| {
                        let (irect, _) =
                            ui.allocate_exact_size(egui::Vec2::splat(14.0), egui::Sense::hover());
                        ui_icons::draw_info_vector(ui.painter(), irect, pal.brand_ink());
                        ui.add(
                            egui::Label::new(
                                RichText::new(crate::i18n::pick("当前格式不支持内嵌审计签名链，仅展示本次会话编辑记录；另存为 .xlsx 后可按需开启编辑审计。", "Only session edits are available in this format. Save as .xlsx to enable signed audit history."))
                                    .size(12.0)
                                    .color(pal.text),
                            )
                            .wrap(),
                        );
                    });
                });
        }

        ui.add_space(6.0);

        self.strict_audit_controls(ui, do_opt_in_strict || do_upgrade_strict, "audit_panel");

        // 2. 从文档缓存读取统一记录行、动态用户下拉选项与筛选索引（稳态帧零重建/零分配）
        self.doc.audit.audit_state.local_archives.poll(self.wb.audit.log.as_ref(), ui.ctx());
        let (all_rows, user_counts, filtered_indices) = self.refresh_unified_audit_panel_cache();

        let sheet_counts = Arc::clone(&self.doc.audit.audit_state.panel_cache.sheet_counts);
        let action_counts = Arc::clone(&self.doc.audit.audit_state.panel_cache.action_counts);
        // 展开的操作：明细行紧跟其后。同时只展开一条，虚拟化行号可直接换算。
        let expanded = self.dialogs.review.rev_filter.expanded.and_then(|op| {
            let pos = filtered_indices.iter().position(|&i| all_rows[i].op == Some(op))?;
            let cached = self.doc.audit.audit_state.panel_cache.children.clone();
            let children = cached.filter(|(o, _)| *o == op).map(|(_, c)| c).unwrap_or_else(|| {
                let built = Arc::new(self.audit_operation_children(op));
                self.doc.audit.audit_state.panel_cache.children = Some((op, Arc::clone(&built)));
                built
            });
            Some((pos, children))
        });
        let line_at = |pos: usize| -> (&UnifiedAuditRow, bool) {
            match &expanded {
                Some((p, kids)) if pos > *p && pos <= p + kids.len() => (&kids[pos - p - 1], true),
                Some((p, kids)) if pos > *p => (&all_rows[filtered_indices[pos - kids.len()]], false),
                _ => (&all_rows[filtered_indices[pos]], false),
            }
        };
        let expanded_op = self.dialogs.review.rev_filter.expanded;
        let line_count = filtered_indices.len() + expanded.as_ref().map_or(0, |(_, k)| k.len());

        // 3. 统一筛选与导出工具栏（动态用户下拉框 + 关键词搜索 + 导出功能）
        let all_users_label = format_all_users_filter_label(user_counts.len());
        let selected_user_text = if self.dialogs.review.rev_filter_who.is_empty() {
            all_users_label.clone()
        } else {
            let cnt = user_counts
                .iter()
                .find(|(u, _)| u == &self.dialogs.review.rev_filter_who)
                .map(|(_, c)| *c)
                .unwrap_or(0);
            format_user_filter_option(&self.dialogs.review.rev_filter_who, cnt)
        };

        ui_kit::dialog_card_frame(pal)
            .inner_margin(egui::Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    let view = self.dialogs.review.rev_filter.net_detail;
                    if let Some(picked) = ui_kit::dialog_segmented_pills(
                        ui,
                        Some(view),
                        &[(false, crate::i18n::pick("操作记录", "Operations")), (true, crate::i18n::pick("净变更明细", "Net changes"))],
                    ) && picked != view
                    {
                        self.dialogs.review.rev_filter.net_detail = picked;
                        self.dialogs.review.rev_filter.action.clear();
                        self.dialogs.review.rev_filter.expanded = None;
                        ui.ctx().request_repaint();
                    }
                    ui.label(
                        RichText::new(crate::i18n::format_ui!(
                            "显示 {} / {} 条", "Showing {} / {}",
                            filtered_indices.len(),
                            all_rows.len()
                        ))
                        .font(ui_kit::medium_in(ui.ctx(), ui_kit::T_BODY))
                        .color(pal.text),
                    );
                    ui_kit::combo_box_custom(
                        ui,
                        "audit_user_filter_combo",
                        &selected_user_text,
                        168.0,
                        |ui, close| {
                            if ui_kit::combo_option_row(
                                ui,
                                &all_users_label,
                                self.dialogs.review.rev_filter_who.is_empty(),
                                152.0,
                            )
                            .clicked()
                            {
                                self.dialogs.review.rev_filter_who.clear();
                                *close = true;
                            }
                            if !user_counts.is_empty() {
                                ui.separator();
                                for (uname, cnt) in user_counts.iter() {
                                    let opt_label = format_user_filter_option(uname, *cnt);
                                    if ui_kit::combo_option_row(
                                        ui,
                                        &opt_label,
                                        self.dialogs.review.rev_filter_who == *uname,
                                        152.0,
                                    )
                                    .clicked()
                                    {
                                        self.dialogs.review.rev_filter_who = uname.clone();
                                        *close = true;
                                    }
                                }
                            }
                        },
                    );
                    let filter = &mut self.dialogs.review.rev_filter;
                    ui_kit::combo_box_custom(
                        ui,
                        "audit_time_filter_combo",
                        filter.range.label(),
                        96.0,
                        |ui, close| {
                            for range in AuditTimeRange::ALL {
                                if ui_kit::combo_option_row(ui, range.label(), filter.range == range, 116.0).clicked() {
                                    filter.range = range;
                                    *close = true;
                                }
                            }
                        },
                    );
                    audit_value_combo(ui, "audit_sheet_filter_combo", crate::i18n::pick("全部工作表", "All sheets"), &mut filter.sheet, &sheet_counts);
                    audit_value_combo(ui, "audit_action_filter_combo", crate::i18n::pick("全部操作", "All actions"), &mut filter.action, &action_counts);
                    let _ = ui_kit::singleline_input(
                        ui,
                        &mut self.dialogs.review.rev_filter_kw,
                        155.0,
                        crate::i18n::pick("按表/位置/内容筛选", "Filter by sheet, cell or text"),
                    );
                    if ui_kit::compact_button(ui, crate::i18n::pick("导出 CSV…", "Export CSV…")).clicked() {
                        do_export_csv = true;
                    }
                    if log_opt.is_some() {
                        let clean_tip = if self.wb.has_vba {
                            crate::i18n::pick(
                                "生成不含审计记录的脱敏 .xlsm，用于发给外部客户/供应商",
                                "Create a shareable .xlsm copy without audit records",
                            )
                        } else {
                            crate::i18n::pick(
                                "生成不含审计记录的脱敏 .xlsx，用于发给外部客户/供应商",
                                "Create a shareable .xlsx copy without audit records",
                            )
                        };
                        if ui_kit::compact_button(ui, crate::i18n::pick("导出干净副本…", "Export clean copy…"))
                            .on_hover_text(clean_tip)
                            .clicked()
                        {
                            do_export_clean = true;
                        }
                        if ui_kit::compact_button(ui, crate::i18n::pick("验证冷归档…", "Verify archive…"))
                            .on_hover_text(crate::i18n::pick("导入历史折叠导出的 .cellan-audit 归档包并核验 Merkle 根", "Import a .cellan-audit archive and verify its Merkle root"))
                            .clicked()
                        {
                            do_verify_archive = true;
                        }
                        if log_opt.as_ref().is_some_and(|l| {
                            l.last_compacted.is_some()
                                || !self.doc.audit.audit_state.local_archives.loaded.archives.is_empty()
                        })
                            && ui_kit::compact_button(ui, crate::i18n::pick("导出冷归档…", "Export archive…")).clicked()
                        {
                            do_export_archive = true;
                        }
                    }
                });
            });

        if let Some((ok, ref msg)) = self.dialogs.review.audit_archive_msg {
            ui.add_space(3.0);
            ui.label(
                RichText::new(msg)
                    .size(12.0)
                    .color(if ok { pal.accent } else { pal.err_fg }),
            );
        } else if !self.dialogs.review.rev_msg.is_empty() {
            ui.add_space(3.0);
            ui.label(
                RichText::new(&self.dialogs.review.rev_msg)
                    .size(12.0)
                    .color(pal.err_fg),
            );
        }

        ui.add_space(4.0);

        // 4. 响应式列宽计算（「改动」列随剩余宽度自适应，窄屏通过双向滚动兜底）
        let ts_w = 136.0;
        let user_w = 108.0;
        let action_w = 124.0;
        let loc_w = 116.0;
        let status_w = 72.0;
        let spacing_w = ui.spacing().item_spacing.x * 5.0;
        let avail_w = ui.available_width();
        let detail_w = (avail_w - (ts_w + user_w + action_w + loc_w + status_w + spacing_w + 24.0))
            .max(140.0);
        let table_w = ts_w + user_w + action_w + loc_w + detail_w + status_w + spacing_w;

        let my_pk = self.my_audit_pubkey().map(|s| s.to_string());

        // 5. 统一记录表：外层横向滚动同步固定表头与虚拟化行区，内层 `show_rows` 仅布局可见行
        const AUDIT_ROW_H: f32 = 26.0;
        let has_rollups = log_opt.as_ref().is_some_and(|l| !l.rollups.is_empty());
        let mut rendered_rows = 0usize;
        let mut jump_row: Option<usize> = None;
        let mut toggle_op = None;
        ui_kit::dialog_list_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let base_widgets = ui.visuals().widgets.clone();
            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::horizontal()
                .id_salt("unified_audit_hscroll")
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.visuals_mut().widgets = base_widgets;
                    ui.set_min_width(table_w);
                    egui::Frame::NONE
                        .fill(pal.surface_subtle())
                        .inner_margin(egui::Margin::symmetric(4, 4))
                        .show(ui, |ui| {
                            ui.set_min_width(table_w);
                            ui.horizontal(|ui| {
                                crate::dlg_col(ui, ts_w, |ui| {
                                    ui.label(RichText::new(crate::i18n::pick("时间", "Time")).font(ui_kit::medium_in(ui.ctx(), 11.0)).color(pal.text_weak));
                                });
                                crate::dlg_col(ui, user_w, |ui| {
                                    ui.label(RichText::new(crate::i18n::pick("用户", "User")).font(ui_kit::medium_in(ui.ctx(), 11.0)).color(pal.text_weak));
                                });
                                crate::dlg_col(ui, action_w, |ui| {
                                    ui.label(RichText::new(crate::i18n::pick("动作", "Action")).font(ui_kit::medium_in(ui.ctx(), 11.0)).color(pal.text_weak));
                                });
                                crate::dlg_col(ui, loc_w, |ui| {
                                    ui.label(RichText::new(crate::i18n::pick("位置", "Location")).font(ui_kit::medium_in(ui.ctx(), 11.0)).color(pal.text_weak));
                                });
                                crate::dlg_col(ui, detail_w, |ui| {
                                    ui.label(RichText::new(crate::i18n::pick("改动", "Change")).font(ui_kit::medium_in(ui.ctx(), 11.0)).color(pal.text_weak));
                                });
                                crate::dlg_col(ui, status_w, |ui| {
                                    ui.label(RichText::new(crate::i18n::pick("状态", "Status")).font(ui_kit::medium_in(ui.ctx(), 11.0)).color(pal.text_weak));
                                });
                            });
                        });
                    ui.separator();

                    if filtered_indices.is_empty() && !has_rollups {
                        ui.add_space(12.0);
                        let empty_txt = if all_rows.is_empty() {
                            if self.wb.audit.log.is_some() {
                                crate::i18n::pick(
                                    "尚无编辑修改记录。修改单元格后会实时记录，按 Ctrl+S 保存 .xlsx 时自动签名保护。",
                                    "No edits yet. Cell changes appear here as you work. Press Ctrl+S to sign and save in .xlsx.",
                                )
                            } else if self.doc.audit.audit_state.auto_enable_active(&self.wb) {
                                crate::i18n::pick(
                                    "尚无编辑修改记录。已勾选开启编辑审计，修改单元格后会实时记录，按 Ctrl+S 保存 .xlsx 后生成签名审计链。",
                                    "No edits yet. Edit audit is pending; cell changes appear here as you work, and pressing Ctrl+S to save as .xlsx will create the signed audit chain.",
                                )
                            } else if self.doc.audit.audit_state.can_opt_in(&self.wb) {
                                crate::i18n::pick(
                                    "尚无编辑修改记录。当前未开启编辑审计，修改单元格后仅展示本次会话记录，按 Ctrl+S 保存不会写入审计签名；如需留存防篡改历史，请先点击上方开启编辑审计。",
                                    "No edits yet. Edit audit is currently off: cell changes appear for this session only and Ctrl+S will not embed a signed audit chain. Enable edit audit above to save tamper-evident history.",
                                )
                            } else if is_ooxml_audit_unsupported_path(self.wb.path.as_deref()) {
                                crate::i18n::pick(
                                    "尚无编辑修改记录。当前文件格式不支持内嵌审计签名链，修改单元格后仅展示本次会话记录；如需开启请先另存为 .xlsx。",
                                    "No edits yet. This file format does not support an embedded signed audit chain; cell changes appear for this session only. Save as .xlsx to enable edit audit.",
                                )
                            } else {
                                crate::i18n::pick(
                                    "尚无编辑修改记录。修改单元格后将在此展示本次会话记录。",
                                    "No edits yet. Cell changes in this session will appear here.",
                                )
                            }
                        } else {
                            crate::i18n::pick("没有匹配的编辑记录。", "No matching edits.")
                        };
                        ui.label(RichText::new(empty_txt).color(pal.text_weak));
                        ui.add_space(12.0);
                    } else if !filtered_indices.is_empty() {
                        let rows_max_h = if has_rollups { 260.0 } else { 380.0 };
                        let sep_stroke = ui.visuals().widgets.noninteractive.bg_stroke;
                        ui.scope(|ui| {
                            let row_widgets = ui.visuals().widgets.clone();
                            ui_kit::style_list_scrollbar(ui);
                            ui.spacing_mut().item_spacing.y = 0.0;
                            egui::ScrollArea::vertical()
                                .id_salt("unified_audit_scroll")
                                .max_height(rows_max_h)
                                .auto_shrink([false, false])
                                .show_rows(ui, AUDIT_ROW_H, line_count, |ui, row_range| {
                                    ui.visuals_mut().widgets = row_widgets;
                                    rendered_rows = row_range.len();
                                    for pos in row_range {
                                        let (row, is_child) = line_at(pos);
                                        ui.push_id(pos, |ui| {
                                            let row_bg_rect = egui::Rect::from_min_size(
                                                ui.cursor().min,
                                                egui::Vec2::new(table_w, AUDIT_ROW_H),
                                            );
                                            let row_hovered = ui.rect_contains_pointer(row_bg_rect);
                                            if row_hovered {
                                                ui.painter().rect_filled(row_bg_rect, 2.0, pal.hover);
                                            } else if pos % 2 == 1
                                                && pal.theme != crate::theme::AppTheme::HighContrast
                                            {
                                                ui.painter().rect_filled(
                                                    row_bg_rect,
                                                    0.0,
                                                    ui_kit::lerp_color(pal.card_bg, pal.surface_subtle(), 0.5),
                                                );
                                            }
                                            let row_resp = ui.allocate_ui_with_layout(
                                                egui::Vec2::new(table_w, AUDIT_ROW_H),
                                                egui::Layout::left_to_right(egui::Align::Center),
                                                |ui| {
                                                    crate::dlg_col(ui, ts_w, |ui| {
                                                        let ts_txt = if is_child {
                                                            String::new()
                                                        } else if row.ts_ms == 0 {
                                                            "-".to_string()
                                                        } else {
                                                            sheetcore::audit::format_local_ms(row.ts_ms)
                                                        };
                                                        let lbl = ui.add(
                                                            egui::Label::new(
                                                                RichText::new(&ts_txt)
                                                                    .size(11.0)
                                                                    .color(pal.text_weak),
                                                            )
                                                            .truncate(),
                                                        );
                                                        if row.pending && row.ts_ms > 0 {
                                                            let rel = crate::rel_time(row.ts_ms);
                                                            let tip = if row.hover_tip.is_empty() {
                                                                format!("{ts_txt}（{rel}）")
                                                            } else {
                                                                format!("{ts_txt}（{rel}）\n{}", row.hover_tip)
                                                            };
                                                            lbl.on_hover_text(tip);
                                                        } else if !row.hover_tip.is_empty() {
                                                            lbl.on_hover_text(&*row.hover_tip);
                                                        }
                                                    });
                                                    crate::dlg_col(ui, user_w, |ui| {
                                                        let mut key_changed = false;
                                                        let mut name_color: Option<Color32> = None;
                                                        let mut author_tip = String::new();
                                                        if let Some(ref au) = row.author {
                                                            let badge = audit_store::poll_author_badge(
                                                                au,
                                                                my_pk.as_deref(),
                                                            );
                                                            let bt = match badge {
                                                                None => {
                                                                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
                                                                    crate::i18n::pick("正在读取设备记录", "Checking device record")
                                                                }
                                                                Some(AuthorTrustBadge::SelfDevice) => crate::i18n::pick("本机签名", "Local signature"),
                                                                Some(AuthorTrustBadge::KnownTrusted) => crate::i18n::pick("已信任设备", "Trusted device"),
                                                                Some(AuthorTrustBadge::FirstSeen) => crate::i18n::pick("首次见设备", "New device"),
                                                                Some(AuthorTrustBadge::KeyChanged) => {
                                                                    key_changed = true;
                                                                    name_color = Some(pal.err_fg);
                                                                    crate::i18n::pick("警告：身份密钥发生变化", "Warning · Identity key changed")
                                                                }
                                                            };
                                                            author_tip = crate::i18n::format_ui!(
                                                                "{}（Windows：{} · 设备：{}）\n信任状态：{bt} · 指纹：{}", "{} (Windows {} · Device {})\nTrust {bt} · Fingerprint {}",
                                                                au.display_name,
                                                                if au.os_user.is_empty() { "-" } else { &au.os_user },
                                                                if au.machine.is_empty() { "-" } else { &au.machine },
                                                                au.fingerprint(),
                                                            );
                                                            if let Some(aka) = &row.aka {
                                                                author_tip.push('\n');
                                                                author_tip.push_str(aka);
                                                            }
                                                        }
                                                        if key_changed {
                                                            let (irect, _) = ui.allocate_exact_size(
                                                                egui::Vec2::splat(12.0),
                                                                egui::Sense::hover(),
                                                            );
                                                            ui_icons::draw_warn_vector(
                                                                ui.painter(),
                                                                irect,
                                                                pal.err_fg,
                                                            );
                                                        }
                                                        let mut rt =
                                                            RichText::new(&row.user_name).strong().size(12.0);
                                                        if let Some(c) = name_color {
                                                            rt = rt.color(c);
                                                        }
                                                        let lbl = ui.add(egui::Label::new(rt).truncate());
                                                        if !author_tip.is_empty() {
                                                            lbl.on_hover_text(author_tip);
                                                        } else {
                                                            lbl.on_hover_text(&row.user_name);
                                                        }
                                                    });
                                                    crate::dlg_col(ui, action_w, |ui| {
                                                        if let Some(op) = row.op {
                                                            let mut open = expanded_op == Some(op);
                                                            let short = clip_label(&row.action, 7);
                                                            let resp = ui_kit::disclosure_header(ui, &mut open, &short);
                                                            if resp.clicked() {
                                                                toggle_op = Some(op);
                                                            }
                                                            resp.on_hover_text(crate::i18n::format_ui!(
                                                                "{} · 点击查看涉及的单元格\n\n{}", "{} · Click to see affected cells\n\n{}",
                                                                row.action, row.hover_tip
                                                            ));
                                                            return;
                                                        }
                                                        let rt = if row.pending {
                                                            RichText::new(&row.action)
                                                                .size(11.0)
                                                                .color(pal.warn_fg)
                                                        } else {
                                                            RichText::new(&row.action).size(12.0)
                                                        };
                                                        let lbl = ui.add(egui::Label::new(rt).truncate());
                                                        if !row.hover_tip.is_empty() {
                                                            lbl.on_hover_text(&*row.hover_tip);
                                                        }
                                                    });
                                                    crate::dlg_col(ui, loc_w, |ui| {
                                                        if row.jump.is_some() {
                                                            let mut job = egui::text::LayoutJob::simple_singleline(
                                                                row.location.clone(),
                                                                egui::FontId::proportional(11.0),
                                                                pal.accent,
                                                            );
                                                            job.wrap = egui::text::TextWrapping::truncate_at_width(
                                                                (loc_w - 6.0).max(20.0),
                                                            );
                                                            let resp = ui.add(
                                                                egui::Label::new(job)
                                                                    .sense(egui::Sense::click()),
                                                            );
                                                            if resp.hovered() {
                                                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                                            }
                                                            if resp.on_hover_text(&row.location).clicked() {
                                                                jump_row = Some(pos);
                                                            }
                                                        } else {
                                                            ui.add(
                                                                egui::Label::new(
                                                                    RichText::new(&row.location)
                                                                        .size(11.0)
                                                                        .color(pal.text_weak),
                                                                )
                                                                .truncate(),
                                                            );
                                                        }
                                                    });
                                                    crate::dlg_col(ui, detail_w, |ui| {
                                                        let lbl = ui.add(
                                                            egui::Label::new(
                                                                RichText::new(&row.detail).size(11.0),
                                                            )
                                                            .truncate(),
                                                        );
                                                        if !row.hover_tip.is_empty() {
                                                            lbl.on_hover_text(format!(
                                                                "{}\n\n{}",
                                                                row.detail, row.hover_tip
                                                            ));
                                                        } else {
                                                            lbl.on_hover_text(&row.detail);
                                                        }
                                                    });
                                                    crate::dlg_col(ui, status_w, |ui| {
                                                        if let (Some(rev_idx), Some(key)) = (row.revert_rev_idx, row.local_key) {
                                                            if ui_kit::compact_button(ui, crate::i18n::pick("撤回", "Revert")).clicked() {
                                                                *revert = Some((rev_idx,key));
                                                            }
                                                        } else if let Some(ref btxt) = row.badge_text {
                                                            let col = if row.badge_is_warn {
                                                                pal.err_fg
                                                            } else if row.pending {
                                                                pal.warn_fg
                                                            } else {
                                                                pal.accent
                                                            };
                                                            if row.badge_is_warn {
                                                                let (irect, _) = ui.allocate_exact_size(
                                                                    egui::Vec2::splat(12.0),
                                                                    egui::Sense::hover(),
                                                                );
                                                                ui_icons::draw_warn_vector(
                                                                    ui.painter(),
                                                                    irect,
                                                                    pal.err_fg,
                                                                );
                                                            }
                                                            let lbl = ui.add(
                                                                egui::Label::new(
                                                                    RichText::new(btxt)
                                                                        .size(11.0)
                                                                        .color(col),
                                                                )
                                                                .truncate(),
                                                            );
                                                            if !row.hover_tip.is_empty() {
                                                                lbl.on_hover_text(&*row.hover_tip);
                                                            }
                                                        }
                                                    });
                                                },
                                            );
                                            let rect = row_resp.response.rect;
                                            ui.painter().hline(
                                                rect.left()..=rect.right(),
                                                rect.bottom() - 0.5,
                                                sep_stroke,
                                            );
                                        });
                                    }
                                });
                        });
                    }

                    // 历史滚动折叠归档节点
                    if let Some(ref log) = log_opt
                        && !log.rollups.is_empty()
                    {
                        ui.add_space(4.0);
                        let rollup_max_h = if filtered_indices.is_empty() { 380.0 } else { 120.0 };
                        ui.scope(|ui| {
                            let rollup_widgets = ui.visuals().widgets.clone();
                            ui_kit::style_list_scrollbar(ui);
                            egui::ScrollArea::vertical()
                                .id_salt("unified_audit_rollups_scroll")
                                .max_height(rollup_max_h)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    ui.visuals_mut().widgets = rollup_widgets;
                                    for (ridx, rollup) in log.rollups.iter().enumerate().rev() {
                                        let authors_txt: String = rollup
                                            .author_counts
                                            .iter()
                                            .filter_map(|&(au, cnt)| {
                                                log.author_of(au)
                                                    .map(|a| crate::i18n::format_ui!("{}({cnt}次)", "{} (×{cnt})", a.display_name))
                                            })
                                            .collect::<Vec<_>>()
                                            .join("、");
                                        ui_kit::dialog_card_frame(pal)
                                            .corner_radius(5.0)
                                            .inner_margin(egui::Margin::symmetric(8, 6))
                                            .show(ui, |ui| {
                                                ui.set_width((table_w - 18.0).max(260.0));
                                                ui.horizontal(|ui| {
                                                    let (irect, _) = ui.allocate_exact_size(
                                                        egui::Vec2::splat(14.0),
                                                        egui::Sense::hover(),
                                                    );
                                                    ui_icons::draw_mono(
                                                        ui.painter(),
                                                        irect,
                                                        ui_icons::Icon::Open,
                                                        pal.text_weak,
                                                    );
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(crate::i18n::format_ui!(
                                                                "历史归档折叠 #{}..#{}（{} ~ {}）", "Archived revisions #{}..#{} ({} – {})",
                                                                rollup.from_seq,
                                                                rollup.to_seq,
                                                                sheetcore::audit::format_local_ms(
                                                                    rollup.from_ts_ms
                                                                ),
                                                                sheetcore::audit::format_local_ms(
                                                                    rollup.to_ts_ms
                                                                ),
                                                            ))
                                                            .strong()
                                                            .size(12.0),
                                                        )
                                                        .wrap(),
                                                    );
                                                });
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(crate::i18n::format_ui!(
                                                            "参与人：{authors_txt} · 累计 {} 格改动 · Merkle根：{}…（可导入 .cellan-audit 归档包验真）", "Contributors {authors_txt} · {} cell changes · Merkle root {}… (verify with a .cellan-audit archive)",
                                                            rollup.total_cell_changes,
                                                            audit_store::safe_prefix(&rollup.commit_merkle_root, 14),
                                                        ))
                                                        .size(11.0)
                                                        .color(pal.text_weak),
                                                    )
                                                    .wrap(),
                                                );
                                                if let Some((ref res, ref arch)) =
                                                    self.doc.audit.audit_state.verified_cold_archive
                                                    && res.matched_rollup_idx == Some(ridx)
                                                {
                                                    ui.add_space(4.0);
                                                    ui.horizontal(|ui| {
                                                        let (crect, _) = ui.allocate_exact_size(
                                                            egui::Vec2::splat(12.0),
                                                            egui::Sense::hover(),
                                                        );
                                                        ui_kit::paint_check(
                                                            ui.painter(),
                                                            crect.center(),
                                                            10.0,
                                                            pal.accent,
                                                        );
                                                        ui.label(
                                                            RichText::new(crate::i18n::format_ui!(
                                                                "已加载冷归档包：{}", "Loaded archive · {}",
                                                                res.summary
                                                            ))
                                                            .size(11.0)
                                                            .color(pal.accent),
                                                        );
                                                    });
                                                    for hc in arch.commits.iter().rev().take(30) {
                                                        let who = arch
                                                            .author_dict
                                                            .get(hc.committer_idx as usize)
                                                            .map(|a| a.display_name.as_str())
                                                            .unwrap_or("?");
                                                        ui.label(
                                                            RichText::new(crate::i18n::format_ui!(
                                                                "  #{} {} · {} · {}（{} 格）", "  #{} {} · {} · {} ({} cells)",
                                                                hc.seq,
                                                                sheetcore::audit::format_local_ms(hc.ts_ms),
                                                                who,
                                                                hc.action,
                                                                hc.total_cell_changes
                                                            ))
                                                            .size(11.0),
                                                        );
                                                    }
                                                }
                                            });
                                        ui.add_space(4.0);
                                    }
                                });
                        });
                    }
                });
        });
        self.doc.audit.audit_state.panel_cache.last_visible_rows = rendered_rows;
        if let Some(toggled) = toggle_op {
            let current = &mut self.dialogs.review.rev_filter.expanded;
            *current = (*current != Some(toggled)).then_some(toggled);
            ui.ctx().request_repaint();
        }
        if let Some(pos) = jump_row {
            let (row, _) = line_at(pos);
            *jump = self.resolve_audit_jump(row);
            if jump.is_none() {
                self.dialogs.review.audit_archive_msg = Some((
                    false,
                    crate::i18n::format_ui!("{} 所在的行、列或工作表后来已被删除，无法跳转", "Cannot navigate to {} because its row, column or worksheet has been deleted", row.location),
                ));
            }
        }

        if do_trust {
            self.trust_replaced_audit_file();
        }
        if do_reverify {
            self.refresh_audit_verification_now();
        }
        if do_opt_in_normal {
            self.opt_in_audit_for_current_workbook(false);
        }
        if do_export_csv {
            let rows_to_export: Vec<&UnifiedAuditRow> =
                filtered_indices.iter().map(|&i| &all_rows[i]).collect();
            if let Some(dest) = crate::native_dialog::FileDialog::new()
                .set_file_name(crate::i18n::pick("编辑审计记录.csv", "Edit audit.csv"))
                .add_filter(crate::i18n::pick("CSV 表格", "CSV"), &["csv"])
                .save_file()
            {
                let Some(target) = self.selected_export_target(&dest) else { return };
                match target.write_export(|stage| Ok(std::fs::write(stage, crate::audit_view::export_audit_csv(&rows_to_export))?)) {
                    Ok(_) => {
                        self.dialogs.review.audit_archive_msg = Some((
                            true,
                            crate::i18n::format_ui!("已导出 {} 条记录至 {}", "Exported {} records to {}", rows_to_export.len(), dest.display()),
                        ));
                    }
                    Err(e) => {
                        self.dialogs.review.audit_archive_msg = Some((false, crate::i18n::format_ui!("导出失败：{e}", "Export failed. {e}")));
                    }
                }
            }
        }
        if do_export_clean {
            self.export_clean_copy_dialog();
        }
        if do_export_archive {
            self.export_cold_archive_dialog();
        }
        if do_verify_archive {
            self.verify_cold_archive_dialog();
        }
    }

    /// 渲染单元格最后修改溯源（Blame）弹窗
    pub(crate) fn draw_audit_dialogs(&mut self, ctx: &egui::Context) {
        if let Some((sheet_name, row, col)) = self.dialogs.review.audit_blame_popup.clone() {
            let en = crate::i18n::is_en();
            let mut open = true;
            let mut do_close = false;
            let mut open_full_audit = false;
            let mut do_opt_in_from_blame = false;
            let cell_coord = format!("{sheet_name}!{}", sheetcore::model::cell_name(row, col));
            let cur_summary = self
                .wb
                .sheets
                .iter()
                .find(|s| s.name == sheet_name)
                .and_then(|s| s.get_view(row, col))
                .map(|v| AuditSnap::from_cell_view(Some(v)).summary())
                .unwrap_or_else(|| if en { "(Empty)" } else { "(空)" }.into());
            let my_pk = self.my_audit_pubkey().map(|s| s.to_string());
            self.doc.audit.audit_state.local_archives.poll(self.wb.audit.log.as_ref(), ctx);

            let win_title = if en {
                format!("Cell Edit History — {cell_coord}")
            } else {
                format!("单元格修改溯源 — {cell_coord}")
            };
            ui_kit::window(ctx, win_title, if en { 500.0_f32 } else { 480.0_f32 })
                .open(&mut open)
                .collapsible(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, -20.0])
                .show(ctx, |ui| {
                    let pal = crate::theme::palette();
                    ui.label(
                        RichText::new(if en {
                            format!("Current value: {cur_summary}")
                        } else {
                            format!("当前内容：{cur_summary}")
                        })
                        .strong()
                        .size(13.0),
                    );
                    ui.add_space(6.0);
                    if let Some(log) = self.wb.audit.log.as_ref() {
                        let live_sheet = self.wb.sheets.iter().find(|s| s.name == sheet_name);
                        // 若存在未落盘的插删行列操作，将当前坐标逆映射回已提交坐标查询 Blame
                        let committed_coord = live_sheet.and_then(|sh| {
                            let mut cur = Some((row, col));
                            for sop in self.doc.audit.audit_state.pending_structural_ops.iter().rev() {
                                if sop.sheet_id == sh.identity {
                                    cur = cur.and_then(|(r, c)| {
                                        sop.op.unmap(r, c)
                                    });
                                }
                            }
                            cur
                        });
                        use sheetcore::audit::LastChange;
                        let last = match (live_sheet, committed_coord) {
                            (Some(sh), Some((cr, cc))) => {
                                log.last_change_for_sheet(&self.wb, sh, cr, cc)
                            }
                            (None, _) => log.last_change(&sheet_name, row, col),
                            _ => LastChange::NotFound,
                        };
                        let unconfirmed = matches!(last, LastChange::Unconfirmed { .. });
                        if let LastChange::Known(blame) = last {
                            let badge = audit_store::poll_author_badge(&blame.author, my_pk.as_deref());
                            let (bt, bc, key_changed) = match badge {
                                None => {
                                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
                                    (crate::i18n::pick("正在读取设备记录", "Checking device record"), pal.text_weak, false)
                                }
                                Some(AuthorTrustBadge::SelfDevice) => (
                                    if en { "Signed on this device" } else { "本机签名" },
                                    pal.accent,
                                    false,
                                ),
                                Some(AuthorTrustBadge::KnownTrusted) => (
                                    if en { "Trusted device" } else { "已信任设备" },
                                    pal.accent,
                                    false,
                                ),
                                Some(AuthorTrustBadge::FirstSeen) => (
                                    if en { "First-seen device" } else { "首次见设备" },
                                    pal.text_weak,
                                    false,
                                ),
                                Some(AuthorTrustBadge::KeyChanged) => (
                                    if en { "Identity key changed" } else { "身份指纹变化" },
                                    pal.err_fg,
                                    true,
                                ),
                            };
                            let (role_title, who_prefix) = if blame.is_baseline {
                                if en {
                                    (
                                        "Baseline Registrar (existed when audit was enabled; no post-audit edits yet)",
                                        "Registered by",
                                    )
                                } else {
                                    ("基线登记人（开启审计时已存在，尚未发生审计后修改）", "登记人")
                                }
                            } else if en {
                                ("Last Modified By (Persistent Blame)", "Author")
                            } else {
                                ("最后修改人（持久 Blame 溯源）", "作者")
                            };
                            egui::Frame::NONE
                                .fill(pal.accent_tint)
                                .stroke(egui::Stroke::new(1.0_f32, pal.accent_border()))
                                .corner_radius(6.0)
                                .inner_margin(egui::Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(RichText::new(role_title).strong().size(12.0));
                                    let os_u = if blame.author.os_user.is_empty() { "-" } else { &blame.author.os_user };
                                    let mach = if blame.author.machine.is_empty() { "-" } else { &blame.author.machine };
                                    ui.label(if en {
                                        format!(
                                            "{who_prefix}: {} (Windows user: {os_u} · Device: {mach})",
                                            blame.author.display_name,
                                        )
                                    } else {
                                        format!(
                                            "{who_prefix}：{}（Windows 账户：{os_u} · 设备：{mach}）",
                                            blame.author.display_name,
                                        )
                                    });
                                    ui.horizontal(|ui| {
                                        let ts = sheetcore::audit::format_local_ms(blame.ts_ms);
                                        ui.label(if en {
                                            format!("Revision: #{} · Time: {ts}", blame.seq)
                                        } else {
                                            format!("提交版本：#{} · 时间：{ts}", blame.seq)
                                        });
                                    });
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(if en {
                                                format!("Public Key Fingerprint: {}", blame.author.fingerprint())
                                            } else {
                                                format!("公钥指纹：{}", blame.author.fingerprint())
                                            })
                                            .size(11.0)
                                            .weak(),
                                        );
                                        if key_changed {
                                            let (irect, _) = ui.allocate_exact_size(
                                                egui::Vec2::splat(12.0),
                                                egui::Sense::hover(),
                                            );
                                            ui_icons::draw_warn_vector(ui.painter(), irect, bc);
                                        }
                                        ui.label(RichText::new(format!("[{bt}]")).size(11.0).color(bc));
                                    });
                                });
                        } else if let LastChange::Unconfirmed { seq, ts_ms, changes } = last {
                            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                let ts = sheetcore::audit::format_local_ms(ts_ms);
                                ui.label(
                                    RichText::new(if en {
                                        "The last editor cannot be confirmed"
                                    } else {
                                        "无法确认最后修改人"
                                    })
                                    .strong()
                                    .size(12.0),
                                );
                                ui.label(if en {
                                    format!(
                                        "Revision #{seq} ({ts}) changed {changes} cells, more than the log keeps one by one. \
                                         This cell may be among them. Open the author and sheet list of that revision to check."
                                    )
                                } else {
                                    format!(
                                        "第 #{seq} 版（{ts}）一次改了 {changes} 格，超过逐格记录的上限，此格可能就在其中。请在修改记录中查看该版的作者和工作表"
                                    )
                                });
                            });
                        } else {
                            ui.label(
                                RichText::new(if en {
                                    "No saved audit record for this cell yet (may be an unsaved new entry or empty cell)."
                                } else {
                                    "该单元格尚无已落盘的审计记录（可能为本次未保存新建或空单元格）。"
                                })
                                .weak(),
                            );
                        }

                        ui.add_space(8.0);
                        let history = match (live_sheet, committed_coord) {
                            (Some(sh), Some((cr, cc))) => {
                                let archives = &self.doc.audit.audit_state.local_archives.loaded.archives;
                                log.resolve_sheet_slot_in_wb(&self.wb, sh).map_or_else(Vec::new, |si| {
                                    log.cell_history_with_archives(si, cr, cc, archives)
                                })
                            }
                            (None, _) => log.cell_history(&sheet_name, row, col),
                            _ => Vec::new(),
                        };
                        let hist_title = if en {
                            format!("Recent Detailed Changes ({})", history.len())
                        } else {
                            format!("近期详细修改记录（{} 条）", history.len())
                        };
                        ui_kit::dialog_section_title(ui, &hist_title);
                        ui.add_space(4.0);
                        if history.is_empty() {
                            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new(if unconfirmed {
                                        if en {
                                            "No cell-level change details in the recent window."
                                        } else {
                                            "当前详细窗口内无逐格变动明细。"
                                        }
                                    } else if en {
                                        "No cell-level change details in the recent window (older changes are archived, while Blame above preserves the last editor)."
                                    } else {
                                        "当前详细窗口内无逐格变动明细（早期修改已归档折叠，但上方 Blame 仍保留最后修改人）。"
                                    })
                                    .size(11.0)
                                    .color(pal.text_weak),
                                );
                            });
                        } else {
                            ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                let base_widgets = ui.visuals().widgets.clone();
                                ui_kit::style_list_scrollbar(ui);
                                egui::ScrollArea::vertical()
                                    .id_salt("audit_blame_history_scroll")
                                    .max_height(220.0)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        ui.visuals_mut().widgets = base_widgets;
                                        ui.spacing_mut().item_spacing.y = 5.0;
                                        for h in &history {
                                            ui_kit::dialog_card_frame(pal)
                                                .inner_margin(egui::Margin::symmetric(10, 7))
                                                .show(ui, |ui| {
                                                    ui.set_width(ui.available_width());
                                                    let author_lbl = h.author.short_label();
                                                    let ts_lbl = sheetcore::audit::format_local_ms(h.ts_ms);
                                                    ui.horizontal(|ui| {
                                                        ui.with_layout(
                                                            egui::Layout::right_to_left(egui::Align::Center),
                                                            |ui| {
                                                                egui::Frame::NONE
                                                                    .fill(pal.accent_tint)
                                                                    .stroke(egui::Stroke::new(
                                                                        1.0_f32,
                                                                        pal.accent_border(),
                                                                    ))
                                                                    .corner_radius(4.0)
                                                                    .inner_margin(egui::Margin::symmetric(6, 1))
                                                                    .show(ui, |ui| {
                                                                        ui.label(
                                                                            RichText::new(format!("#{}", h.seq))
                                                                                .font(ui_kit::medium_in(ctx, 11.0))
                                                                                .color(pal.accent),
                                                                        );
                                                                    });
                                                                ui.label(
                                                                    RichText::new(&ts_lbl)
                                                                        .size(11.0)
                                                                        .color(pal.text_weak),
                                                                );
                                                                ui.with_layout(
                                                                    egui::Layout::left_to_right(
                                                                        egui::Align::Center,
                                                                    ),
                                                                    |ui| {
                                                                        ui.add(
                                                                            egui::Label::new(
                                                                                RichText::new(&author_lbl)
                                                                                    .font(ui_kit::medium_in(
                                                                                        ctx, 12.0,
                                                                                    ))
                                                                                    .color(pal.text),
                                                                            )
                                                                            .truncate(),
                                                                        )
                                                                        .on_hover_text(&author_lbl);
                                                                    },
                                                                );
                                                            },
                                                        );
                                                    });
                                                    ui.add_space(3.0);
                                                    let diff_txt = format!(
                                                        "{} → {}",
                                                        h.before.summary(),
                                                        h.after.summary()
                                                    );
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(&diff_txt)
                                                                .size(12.0)
                                                                .color(pal.text_weak),
                                                        )
                                                        .truncate(),
                                                    )
                                                    .on_hover_text(&diff_txt);
                                                });
                                        }
                                    });
                            });
                        }
                        let (ok, cancel) = ui_kit::footer_ok_cancel(
                            ui,
                            if en { "View Full Edit Audit Log" } else { "查看全部编辑审计记录" },
                            true,
                            if en { "Close" } else { "关闭" },
                        );
                        if ok {
                            open_full_audit = true;
                        }
                        if cancel {
                            do_close = true;
                        }
                    } else if self.doc.audit.audit_state.auto_enable_active(&self.wb) {
                        ui.label(if en {
                            "Edit audit logging is enabled. Press Ctrl+S to save as .xlsx to generate a signed audit chain and view cell authors and edit history."
                        } else {
                            "已开启编辑审计记录。按 Ctrl+S 保存为 .xlsx 后，将自动生成签名审计链并可查看该单元格的修改人与历史记录。"
                        });
                        let (ok, cancel) = ui_kit::footer_ok_cancel(
                            ui,
                            if en { "View Edit Audit Log" } else { "查看编辑审计记录" },
                            true,
                            if en { "Close" } else { "关闭" },
                        );
                        if ok {
                            open_full_audit = true;
                        }
                        if cancel {
                            do_close = true;
                        }
                    } else if self.doc.audit.audit_state.can_opt_in(&self.wb)
                        && !self.net.as_ref().is_some_and(|n| {
                            !n.hosting && (!n.supports_peer_eq_meta() || self.doc.collab.room_lost)
                        })
                    {
                        ui.label(if en {
                            "Edit audit is not yet enabled for this workbook (disabled by default for compatibility with WPS / Excel). Click below to enable and save as .xlsx to track cell authors and edit history."
                        } else {
                            "当前工作簿尚未开启编辑审计（默认关闭以便与 WPS / Excel 交替编辑）。如需记录单元格修改人与历史溯源，可点击下方按钮开启并保存为 .xlsx。"
                        });
                        let (ok, cancel) = ui_kit::footer_ok_cancel(
                            ui,
                            if en { "Enable Edit Audit" } else { "开启编辑审计" },
                            true,
                            if en { "Close" } else { "关闭" },
                        );
                        if ok {
                            do_opt_in_from_blame = true;
                        }
                        if cancel {
                            do_close = true;
                        }
                    } else {
                        ui.label(if en {
                            "This file format does not support embedded audit logs or an audit error occurred. No signed cell history is available."
                        } else {
                            "当前文档格式不支持内嵌审计或存在审计异常，暂无可用的已签名单元格溯源记录。"
                        });
                        let (ok, cancel) = ui_kit::footer_ok_cancel(
                            ui,
                            if en { "View Edit History" } else { "查看编辑记录" },
                            true,
                            if en { "Close" } else { "关闭" },
                        );
                        if ok {
                            open_full_audit = true;
                        }
                        if cancel {
                            do_close = true;
                        }
                    }
                });
            if do_opt_in_from_blame {
                self.dialogs.review.audit_blame_popup = None;
                self.opt_in_audit_for_current_workbook(false);
            } else if open_full_audit {
                self.dialogs.review.audit_blame_popup = None;
                self.open_audit_panel();
            } else if do_close || !open {
                self.dialogs.review.audit_blame_popup = None;
            }
        }
    }
}

fn clip_label(s: &str, max: usize) -> std::borrow::Cow<'_, str> {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]).into(),
        None => s.into(),
    }
}

/// 按取值筛选的下拉框（工作表、操作类型），选项附条数。
fn audit_value_combo(
    ui: &mut egui::Ui,
    id: &str,
    all_label: &str,
    value: &mut String,
    options: &[(String, usize)],
) {
    let current = if value.is_empty() { all_label } else { value.as_str() }.to_string();
    ui_kit::combo_box_custom(ui, id, &current, 116.0, |ui, close| {
        if ui_kit::combo_option_row(ui, all_label, value.is_empty(), 152.0).clicked() {
            value.clear();
            *close = true;
        }
        for (v, n) in options {
            if ui_kit::combo_option_row(ui, &crate::i18n::format_ui!("{v} ({n}条)", "{v} ({n})"), value == v, 152.0).clicked() {
                value.clone_from(v);
                *close = true;
            }
        }
    });
}

/// 一次已签名提交的签名人、提示与状态标记；仅含初始化记录的创世提交返回 `None`。
pub(crate) fn audit_commit_context(
    log: &AuditLog,
    commit: &sheetcore::audit::AuditCommit,
    authors: &[AuditAuthor],
    archived: bool,
) -> Option<AuditCommitContext> {
    // 纯创世基线提交（#1 仅含「启用审计」初始化记录、无任何格改与缺口）由顶部核验横幅展示，
    // 不计入用户修改记录条数，保证「动态用户筛选下拉」仅显示实际编辑修改过的用户及准确条数。
    let is_pure_genesis = commit.seq == 1
        && commit.cells.is_empty()
        && commit.external_gap_hash.is_none()
        && commit.bulk_ops.iter().all(|b| b.kind == "启用审计");
    if is_pure_genesis {
        return None;
    }
    let author_of = |idx: u16| authors.get(idx as usize);
    let committer = author_of(commit.committer_idx);
    let committer_name = committer
        .map(|a| normalize_user_name(&a.display_name))
        .unwrap_or_else(|| crate::i18n::pick("未知用户", "Unknown user").into());

    let mut tip_lines = vec![
        crate::i18n::format_ui!(
            "防篡改提交 #{} · 时间：{}", "Signed revision #{} · {}",
            commit.seq,
            sheetcore::audit::format_local_ms(commit.ts_ms)
        ),
        crate::i18n::format_ui!(
            "提交签名人：{}", "Signed by {}",
            committer
                .map(|a| crate::i18n::format_ui!("{}（指纹 {}）", "{} (fingerprint {})", a.short_label(), a.fingerprint()))
                .unwrap_or_else(|| committer_name.clone())
        ),
        crate::i18n::format_ui!(
            "提交哈希：{}…  |  状态根：{}…", "Commit hash {}…  ·  State root {}…",
            audit_store::safe_prefix(&commit.commit_hash, 16),
            audit_store::safe_prefix(&commit.state_hash, 16),
        ),
    ];
    for co in &commit.co_signers {
        let cname = author_of(co.author_idx)
            .map(|a| a.short_label())
            .unwrap_or_else(|| crate::i18n::pick("未知", "Unknown").into());
        let ctag = if co.attested_by_peer {
            crate::i18n::pick("已验签：协作者独立私钥联署", "Verified co-signature")
        } else {
            crate::i18n::pick("主持人代签", "Signed by host")
        };
        tip_lines.push(crate::i18n::format_ui!("协作参与：{cname}（{} 格 · {ctag}）", "Contributor {cname} ({} cells · {ctag})", co.change_count));
    }
    let strict_mode = log.is_strict_tamper_alert();
    if commit.external_gap_hash.is_some() {
        if strict_mode {
            tip_lines.push(crate::i18n::pick("警告：本次提交记录了绕过严格防篡改审计的外部修改/恢复状态缺口", "Warning · This revision records a gap in strict audit caused by an external edit or restore").into());
        } else {
            tip_lines.push(crate::i18n::pick("说明：此版本前文件曾被外部软件（如 WPS/Excel）修改，本次保存已自动衔接记录", "An external application edited the file before this revision. Saving reconnected the history.").into());
        }
    }
    if archived {
        tip_lines.push(crate::i18n::pick("此版本明细已从文件折叠，来自本机归档并通过签名核验", "This verified revision was loaded from the local archive.").into());
    }
    let hover_tip: Arc<str> = tip_lines.join("\n").into();

    let (badge_text, badge_is_warn) = if commit.external_gap_hash.is_some() {
        if strict_mode {
            (Some(crate::i18n::pick("缺口", "Gap").into()), true)
        } else {
            (Some(crate::i18n::pick("外部衔接", "External").into()), false)
        }
    } else if !commit.co_signers.is_empty() {
        let attested = commit.co_signers.iter().filter(|c| c.attested_by_peer).count();
        (Some(crate::i18n::format_ui!("联署{attested}/{}", "Signed {attested}/{}", commit.co_signers.len())), false)
    } else {
        (Some(if archived { crate::i18n::pick("本机归档", "Archived") } else { crate::i18n::pick("已签名", "Signed") }.into()), false)
    };
    Some(AuditCommitContext {
        committer: committer.cloned(),
        committer_name,
        hover_tip,
        badge_text,
        badge_is_warn,
    })
}

/// 把一次已签名提交展开为面板行。`authors` 为该提交所属的作者字典（归档包自带一份）。
pub(crate) fn push_commit_rows(
    rows: &mut Vec<UnifiedAuditRow>,
    log: &AuditLog,
    commit: &sheetcore::audit::AuditCommit,
    authors: &[AuditAuthor],
    archived: bool,
) {
    let Some(AuditCommitContext { committer, committer_name, hover_tip, badge_text, badge_is_warn }) =
        audit_commit_context(log, commit, authors, archived)
    else {
        return;
    };
    let committer = committer.as_ref();
    let author_of = |idx: u16| authors.get(idx as usize);

    // 2a. 逐格净变更明细
    for ch in &commit.cells {
        let sh = log.sheet_of(ch.sheet_idx);
        let loc = format!("{sh}!{}", sheetcore::model::cell_name(ch.row, ch.col));
        let ch_author = author_of(ch.author_idx).or(committer).cloned();
        let user_name = ch_author
            .as_ref()
            .map(|a| normalize_user_name(&a.display_name))
            .unwrap_or_else(|| committer_name.clone());
        let action = format!("#{} {}", commit.seq, commit.action);
        let detail = format!("{} → {}", ch.before.summary(), ch.after.summary());
        let search_haystack = format!(
            "#{} {} {} {} {}",
            commit.seq, action, loc, detail, user_name
        )
        .to_lowercase();
        rows.push(UnifiedAuditRow {
            ts_ms: commit.ts_ms,
            pending: false,
            commit_seq: Some(commit.seq),
            sheet_slot: Some(ch.sheet_idx),
            user_name,
            author: ch_author,
            action,
            location: loc,
            jump: Some((sh.to_string(), ch.row, ch.col)),
            detail,
            hover_tip: hover_tip.clone(),
            local_key: None,
            revert_rev_idx: None,
            badge_text: badge_text.clone(),
            badge_is_warn,
            search_haystack,
            kind: commit.action.clone(),
            sheet: sh.to_string(),
            change: Some((ch.before.summary(), ch.after.summary())),
            ..UnifiedAuditRow::default()
        });
    }

    // 2b. 批量/结构/样式/合并/恢复缺口摘要
    // 操作步骤与净变更描述的是同一批改动，由「操作记录」视图展示。
    for bo in commit.bulk_ops.iter().filter(|b| !sheetcore::audit_ops::is_step(&b.range_digest)) {
        let sh = log.sheet_of(bo.sheet_idx).to_string();
        let bo_author = author_of(bo.author_idx).or(committer).cloned();
        let user_name = bo_author
            .as_ref()
            .map(|a| normalize_user_name(&a.display_name))
            .unwrap_or_else(|| committer_name.clone());
        let action = format!("#{} {}", commit.seq, bo.kind);
        let detail = bo.summary.clone();
        let search_haystack = format!(
            "#{} {} {} {} {} {}",
            commit.seq, action, sh, detail, user_name, commit.action
        )
        .to_lowercase();
        rows.push(UnifiedAuditRow {
            ts_ms: commit.ts_ms,
            pending: false,
            commit_seq: Some(commit.seq),
            sheet_slot: Some(bo.sheet_idx),
            user_name,
            author: bo_author,
            action,
            location: sh,
            jump: None,
            detail,
            hover_tip: hover_tip.clone(),
            local_key: None,
            revert_rev_idx: None,
            badge_text: badge_text.clone(),
            badge_is_warn: badge_is_warn || bo.kind.contains("缺口"),
            search_haystack,
            kind: bo.kind.clone(),
            sheet: log.sheet_of(bo.sheet_idx).to_string(),
            ..UnifiedAuditRow::default()
        });
    }

    // 2c. 工作簿级变更（例如公式名称/表属性改动或带缺口提交，无逐格与批量摘要时保底展示）
    if commit.cells.is_empty()
        && commit.bulk_ops.iter().all(|b| sheetcore::audit_ops::is_step(&b.range_digest))
    {
        let action = format!("#{} {}", commit.seq, commit.action);
        let detail = if commit.external_gap_hash.is_some() {
            crate::i18n::pick("检测到绕过审计的外部修改/恢复状态缺口", "External changes or restoration bypassed the audit").to_string()
        } else if commit.total_cell_changes > 0 {
            crate::i18n::format_ui!("{} 格改动（明细已折叠）", "{} changed cells (details archived)", commit.total_cell_changes)
        } else if !commit.bulk_ops.is_empty() {
            crate::i18n::pick("没有单元格净变化，每步经过见「操作记录」", "No net cell changes. See Operations for individual steps.").to_string()
        } else {
            crate::i18n::pick("工作簿结构/名称或元数据变更", "Structure, name or metadata changes").to_string()
        };
        let search_haystack = format!(
            "#{} {} {} {}",
            commit.seq, action, detail, committer_name
        )
        .to_lowercase();
        rows.push(UnifiedAuditRow {
            ts_ms: commit.ts_ms,
            pending: false,
            commit_seq: Some(commit.seq),
            sheet_slot: None,
            user_name: committer_name,
            author: committer.cloned(),
            action,
            location: crate::i18n::pick("(工作簿)", "(Workbook)").into(),
            jump: None,
            detail,
            hover_tip,
            local_key: None,
            revert_rev_idx: None,
            badge_text,
            badge_is_warn,
            search_haystack,
            kind: commit.action.clone(),
            ..UnifiedAuditRow::default()
        });
    }
}

/// 一次提交内各行共用的展示信息
pub(crate) struct AuditCommitContext {
    pub committer: Option<AuditAuthor>,
    pub committer_name: String,
    pub hover_tip: Arc<str>,
    pub badge_text: Option<String>,
    pub badge_is_warn: bool,
}

/// 统一「编辑与防篡改记录」面板的单行展示结构
#[derive(Clone, Debug)]
pub(crate) struct UnifiedAuditRow {
    pub ts_ms: u64,
    pub pending: bool,
    pub commit_seq: Option<u64>,
    /// 审计链内的工作表持久槽位（改名后仍可定位）
    pub sheet_slot: Option<u16>,
    pub user_name: String,
    pub author: Option<AuditAuthor>,
    pub action: String,
    pub location: String,
    pub jump: Option<(String, u32, u32)>,
    pub detail: String,
    pub hover_tip: Arc<str>,
    pub revert_rev_idx: Option<usize>,
    pub local_key: Option<sheetcore::revision::RevisionKey>,
    pub badge_text: Option<String>,
    pub badge_is_warn: bool,
    pub search_haystack: String,
    /// 不带版本号的动作名，用于筛选与导出
    pub kind: String,
    pub sheet: String,
    /// 单格改动的原值与新值
    pub change: Option<(String, String)>,
    /// 可展开查看明细的操作
    pub op: Option<crate::audit_view::OpRef>,
    /// 该用户用过的其他名字
    pub aka: Option<Arc<str>>,
}

impl Default for UnifiedAuditRow {
    fn default() -> Self {
        Self {
            ts_ms: 0,
            pending: false,
            commit_seq: None,
            sheet_slot: None,
            user_name: String::new(),
            author: None,
            action: String::new(),
            location: String::new(),
            jump: None,
            detail: String::new(),
            hover_tip: "".into(),
            local_key: None,
            revert_rev_idx: None,
            badge_text: None,
            badge_is_warn: false,
            search_haystack: String::new(),
            kind: String::new(),
            sheet: String::new(),
            change: None,
            op: None,
            aka: None,
        }
    }
}

pub(crate) fn normalize_user_name(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        "未知用户".to_string()
    } else {
        t.to_string()
    }
}

/// 动态汇总编辑修改过该工作簿的用户及其记录数，严格按记录数降序排列（同数按用户名升序）
pub(crate) fn collect_user_filter_counts(rows: &[UnifiedAuditRow]) -> Vec<(String, usize)> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for r in rows {
        *counts.entry(normalize_user_name(&r.user_name)).or_insert(0) += 1;
    }
    let mut list: Vec<(String, usize)> = counts.into_iter().collect();
    list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    list
}

/// 格式化“全部用户”筛选下拉标签：明确标注实际参与修改的用户人数，避免误把修改条数当成用户数
pub(crate) fn format_all_users_filter_label(user_count: usize) -> String {
    crate::i18n::format_ui!("全部用户 ({user_count}人)", "All users ({user_count})")
}

/// 格式化单用户筛选下拉选项：明确标注该用户的修改记录条数
pub(crate) fn format_user_filter_option(user_name: &str, record_count: usize) -> String {
    crate::i18n::format_ui!("{user_name} ({record_count}条)", "{user_name} ({record_count})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::audit::{
        author_contribution_digest, generate_keypair, verify_workbook_audit, AuditIssueKind,
        AuditLog, AuditSeverity, AuditSnap,
    };
    use sheetcore::model::{Cell, Value, Workbook};
    use std::time::{Duration, Instant};

    fn wait_event(
        net: &crate::net::Net,
        timeout: Duration,
        mut pred: impl FnMut(&crate::net::NetEvent) -> bool,
    ) -> Option<crate::net::NetEvent> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            while let Ok(ev) = net.events.try_recv() {
                if pred(&ev) {
                    return Some(ev);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    #[test]
    fn lan_collab_verified_identity_cosign_and_p2p_watermark_sync() {
        let env = crate::test_env::TestEnv::new("audit-lan-collab");
        let shared_file = env.root().join("shared_ledger.xlsx");

        let host_kp = generate_keypair().unwrap();
        let guest_kp = generate_keypair().unwrap();
        let host_author = audit_store::current_author("宿主张三", &host_kp);
        let guest_author = audit_store::current_author("访客李四", &guest_kp);

        // 1. 宿主新建工作簿并开启防篡改审计，保存基线 #1
        let mut host_wb = Workbook::new_blank();
        host_wb.sheets[0].set(0, 0, Cell { value: Value::Number(1000.0), formula: None });
        let init_log = AuditLog::enable(&host_wb, host_author.clone(), &host_kp, 1_700_000_000_000).unwrap();
        host_wb.audit.log = Some(Arc::new(init_log.clone()));
        sheetcore::xlsx::save_atomic(&shared_file, &host_wb).unwrap();
        host_wb.path = Some(shared_file.clone());

        // 2. 启动真实本地环回协作房间，宿主宣告审计身份并发布 AuditSync
        let host_net = crate::net::host_auto_initialized(
            1,
            "宿主张三".into(),
            "shared_ledger.xlsx".into(),
            "room-secret".into(),
            "sess-audit-1".into(),
            1_700_000_000_000,
            |n| {
                let mut peer = sheetcore::sync::Peer::new(1);
                peer.seed_workbook(&host_wb);
                n.seed_snapshot(
                    &peer,
                    &host_wb,
                    sheetcore::sync::Cursor {
                        sheet: 0,
                        site: 1,
                        name: "宿主张三".into(),
                        color: 1,
                        row: 0,
                        col: 0,
                        end_row: None,
                        end_col: None,
                    },
                );
            },
        )
        .unwrap();
        host_net.announce_audit_identity("宿主张三", &host_kp);
        host_net.broadcast_audit_sync(&init_log);

        // 3. 访客连入，自动收到宿主身份与 AuditSync；随后宣告自己的签名身份
        let addr = format!("127.0.0.1:{}", host_net.port);
        let guest_net = crate::net::join(
            2,
            "访客李四".into(),
            "shared_ledger.xlsx".into(),
            &addr,
            "room-secret".into(),
        )
        .unwrap();

        let got_sync = wait_event(&guest_net, Duration::from_secs(5), |ev| {
            matches!(ev, crate::net::NetEvent::AuditSync { head_seq: 1, .. })
        });
        assert!(got_sync.is_some(), "访客入房必须收到宿主当前的 AuditSync");

        guest_net.announce_audit_identity("访客李四", &guest_kp);
        let host_got_id = wait_event(&host_net, Duration::from_secs(5), |ev| {
            matches!(ev, crate::net::NetEvent::PeerAuditIdentity { site: 2, .. })
        });
        let verified_guest = match host_got_id {
            Some(crate::net::NetEvent::PeerAuditIdentity { author, .. }) => author,
            other => panic!("宿主必须收到并验签通过访客身份，实际：{other:?}"),
        };
        assert_eq!(verified_guest.pubkey_hex, guest_kp.pubkey_hex);

        // 4. 访客编辑 B1=520 并发送 ECDSA P-256 独立联署
        let guest_cells = vec![(
            "Sheet1".to_string(),
            0,
            1,
            AuditSnap::Empty,
            AuditSnap::Num(520.0),
        )];
        let g_digest = author_contribution_digest(&init_log.doc_id, 1, &guest_cells);
        guest_net.send_audit_attest(&init_log.doc_id, 1, &g_digest, &guest_kp);

        let host_got_attest = wait_event(&host_net, Duration::from_secs(5), |ev| {
            matches!(ev, crate::net::NetEvent::PeerAuditAttest { site: 2, .. })
        });
        let (att_digest, att_sig) = match host_got_attest {
            Some(crate::net::NetEvent::PeerAuditAttest { changes_digest, sig_hex, .. }) => {
                (changes_digest, sig_hex)
            }
            other => panic!("宿主必须收到并验签通过访客独立联署，实际：{other:?}"),
        };

        // 5. 宿主应用访客改动并通过 DocumentTasks 后台保存生成第 #2 版协作提交
        let mut host_audit_state = DocAuditState::default();
        host_audit_state.baseline = Some(Arc::new(host_wb.clone()));
        host_audit_state.peer_identities.insert(2, verified_guest.clone());
        Arc::make_mut(&mut host_audit_state.dirty_cell_authors).insert(
            (host_wb.sheets[0].identity, 0, 1),
            &verified_guest,
        );
        host_audit_state.record_peer_attestation(
            2,
            PeerAttestationInput {
                author: guest_author.clone(),
                changes_digest: att_digest,
                sig_hex: att_sig,
                attested_by_peer: true,
            },
        );
        host_wb.sheets[0].set(0, 1, Cell { value: Value::Number(520.0), formula: None });
        host_wb.dirty = true;

        let mut tasks = DocumentTasks::default();
        let mut kp_cache = Some(host_kp.clone());
        SheetApp::prepare_audit_save_ctx_for(
            &host_wb,
            &host_audit_state,
            &mut tasks,
            Some(&host_net),
            "宿主张三",
            &mut kp_cache,
            0,
        );
        tasks.start_save(&mut host_wb, shared_file.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saved = false;
        while Instant::now() < deadline {
            if let Some(res) = tasks.poll_save(&mut host_wb) {
                res.expect("后台审计保存必须成功");
                saved = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(saved, "后台保存应在超时前完成");

        let _ = SheetApp::on_audit_save_completed_for(
            &host_wb,
            &mut host_audit_state,
            &mut tasks,
            Some(&host_net),
            &shared_file,
            Some(&host_kp.pubkey_hex),
        );

        // 6. 访客必须收到宿主广播的第 #2 版 AuditSync，刷新本机水印，且落盘文件校验完全通过！
        let got_sync2 = wait_event(&guest_net, Duration::from_secs(5), |ev| {
            matches!(ev, crate::net::NetEvent::AuditSync { head_seq: 2, .. })
        });
        let payload2 = match got_sync2 {
            Some(crate::net::NetEvent::AuditSync { payload_b64, .. }) => payload_b64,
            other => panic!("访客必须收到第 2 版 AuditSync，实际：{other:?}"),
        };
        let synced_log = AuditLog::decode_base64(&payload2).unwrap();
        assert_eq!(synced_log.head_seq(), 2);
        assert_eq!(synced_log.commits[1].action, "协作保存");
        assert_eq!(synced_log.commits[1].co_signers.len(), 1);
        assert!(synced_log.commits[1].co_signers[0].attested_by_peer);

        // 从磁盘重新打开，验证 ECDSA 主签 + 访客独立联署 + Blame 精确归属访客李四！
        let reopened = sheetcore::xlsx::load(&shared_file).unwrap();
        let v = verify_workbook_audit(&reopened).unwrap();
        assert_eq!(v.severity, AuditSeverity::Verified, "{:?}", v.issues);
        let blame = reopened
            .audit
            .log
            .as_ref()
            .unwrap()
            .lookup_blame("Sheet1", 0, 1)
            .expect("B1 Blame 必须存在");
        assert_eq!(blame.author.pubkey_hex, guest_kp.pubkey_hex);
        assert_eq!(blame.seq, 2);

        // 7. 模拟事后有人拿旧备份（第 #1 版）覆盖共享文件 -> 本机防回滚水印立刻抓出！
        let mut old_backup = Workbook::new_blank();
        old_backup.sheets[0].set(0, 0, Cell { value: Value::Number(1000.0), formula: None });
        old_backup.audit.log = Some(Arc::new(init_log));
        let v_rb = audit_store::verify_workbook_full(
            Some(&shared_file),
            &old_backup,
            Some(&host_kp.pubkey_hex),
        )
        .unwrap();
        assert_eq!(v_rb.severity, AuditSeverity::Tampered);
        assert!(v_rb.issues.iter().any(|i| i.kind == AuditIssueKind::RollbackDetected));

        guest_net.shutdown();
        host_net.shutdown();
    }

    #[test]
    fn sheet_app_end_to_end_enable_net_diff_external_tamper_gap_and_clean_export() {
        let env = crate::test_env::TestEnv::new("audit-sheetapp-e2e");
        let ledger = env.root().join("finance_ledger.xlsx");
        let clean_copy = env.root().join("finance_ledger_clean.xlsx");

        // 1. 创建普通工作簿并落盘
        let mut init_wb = Workbook::new_blank();
        init_wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        init_wb.sheets[0].set(0, 1, Cell { value: Value::Number(10.0), formula: None });
        sheetcore::xlsx::save_atomic(&ledger, &init_wb).unwrap();

        let wait_open = |app: &mut SheetApp| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.tasks.open_rx.is_some() && Instant::now() < deadline {
                app.poll_open();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(app.tasks.open_rx.is_none(), "打开工作簿超时");
        };
        let wait_save = |app: &mut SheetApp| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.has_pending_save() && Instant::now() < deadline {
                app.poll_save();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!app.has_pending_save(), "保存工作簿超时");
        };

        // 2. 通过真实 SheetApp 打开并开启防篡改审计（保存 #1 基线）
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.app.my_name = "王财务".into();
        app.open_path(ledger.clone());
        wait_open(&mut app);
        assert!(app.wb.audit.log.is_none());

        app.enable_strict_audit_for_current_workbook();
        app.save(false);
        wait_save(&mut app);
        let ver1 = app.doc.audit.audit_state.verification.as_ref().expect("开启审计后应有核验状态");
        assert_eq!(ver1.severity, AuditSeverity::Verified, "{:?}", ver1.issues);
        assert!(ver1.strict_tamper_alert);
        assert_eq!(ver1.head_seq, 1);

        // 3. 会话内多次改写与撤回对冲：A1: 100->200->150，B1: 10->999->10
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(200.0), formula: None });
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(150.0), formula: None });
        app.wb.sheets[0].set(0, 1, Cell { value: Value::Number(999.0), formula: None });
        app.wb.sheets[0].set(0, 1, Cell { value: Value::Number(10.0), formula: None });
        app.wb.dirty = true;
        app.save(false);
        wait_save(&mut app);

        let log2 = app.wb.audit.log.as_ref().unwrap();
        assert_eq!(log2.head_seq(), 2);
        let c2 = &log2.commits[1];
        assert_eq!(c2.total_cell_changes, 1, "B1 撤回对冲应自动抵消，仅留 A1 净变更");
        assert_eq!(c2.cells.len(), 1);
        assert_eq!((c2.cells[0].row, c2.cells[0].col), (0, 0));
        assert_eq!(c2.cells[0].before, AuditSnap::Num(100.0));
        assert_eq!(c2.cells[0].after, AuditSnap::Num(150.0));

        // 4. 模拟外部 Excel/WPS 绕过 CELLAN 偷偷把 A1 改成 88888（保留 customXml 但不追加签名提交）
        let mut ext_wb = sheetcore::xlsx::load(&ledger).unwrap();
        ext_wb.sheets[0].set(0, 0, Cell { value: Value::Number(88888.0), formula: None });
        sheetcore::xlsx::save_atomic(&ledger, &ext_wb).unwrap();

        // 5. 新 SheetApp 重新打开：必须亮红灯 NoticeBanner + ExternalModification + pending_external_gap
        let mut app2 = SheetApp::new_with_context(&egui::Context::default(), None);
        app2.app.my_name = "赵审核".into();
        app2.open_path(ledger.clone());
        wait_open(&mut app2);
        let ver_ext = app2.doc.audit.audit_state.verification.as_ref().expect("打开被外改文件必须有核验结论");
        assert_eq!(ver_ext.severity, AuditSeverity::Tampered);
        assert!(ver_ext
            .issues
            .iter()
            .any(|i| i.kind == AuditIssueKind::ExternalModification));
        assert!(app2.doc.audit.audit_state.pending_external_gap.is_some());
        assert!(app2.doc.load.notice.as_ref().is_some_and(|n| {
            n.actions.iter().any(|(_, a)| matches!(a, NoticeAction::OpenAudit))
        }));

        // 6. 赵审核继续合法修改 C1=42 并保存：永久把外部修改缺口钉在 #3 提交里
        app2.wb.sheets[0].set(0, 2, Cell { value: Value::Number(42.0), formula: None });
        app2.wb.dirty = true;
        app2.save(false);
        wait_save(&mut app2);

        let log3 = app2.wb.audit.log.as_ref().unwrap();
        assert_eq!(log3.head_seq(), 3);
        assert!(log3.commits[2].external_gap_hash.is_some(), "#3 提交必须永久记录外部修改缺口指纹");
        assert!(app2.doc.audit.audit_state.pending_external_gap.is_none());

        // 重新从磁盘加载，确认状态为 Warning（永久提示曾存在外部修改缺口，绝不默默洗白为 Verified）
        let reopened3 = sheetcore::xlsx::load(&ledger).unwrap();
        let ver3 = verify_workbook_audit(&reopened3).unwrap();
        assert_eq!(ver3.severity, AuditSeverity::Warning);
        assert!(ver3
            .issues
            .iter()
            .any(|i| i.kind == AuditIssueKind::HistoricalExternalGap));

        // 7. 导出对外干净副本：业务数据完全保留，审计数据与标记彻底剥离，且原活文档不受影响
        sheetcore::audit::save_clean_copy(&clean_copy, &app2.wb).unwrap();
        let mut app_clean = SheetApp::new_with_context(&egui::Context::default(), None);
        app_clean.open_path(clean_copy.clone());
        wait_open(&mut app_clean);
        assert_eq!(app_clean.wb.sheets[0].value(0, 0), Value::Number(88888.0));
        assert_eq!(app_clean.wb.sheets[0].value(0, 2), Value::Number(42.0));
        assert!(app_clean.wb.audit.log.is_none());
        assert!(app_clean.wb.audit.stripped_marker.is_none());
        assert!(app_clean.doc.audit.audit_state.verification.is_none());
        assert!(app2.wb.audit.log.is_some(), "导出干净副本绝不能影响原活文档的审计状态");
    }

    #[test]
    fn review_182_parked_tab_load_initializes_baseline_and_records_first_edit() {
        let env = crate::test_env::TestEnv::new("audit-parked-load");
        let ledger = env.root().join("parked_ledger.xlsx");

        let kp = generate_keypair().unwrap();
        let alice = audit_store::current_author("王会计", &kp);
        let mut init_wb = Workbook::new_blank();
        init_wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        let log1 = AuditLog::enable(&init_wb, alice, &kp, 1_700_000_000_000).unwrap();
        init_wb.audit.log = Some(Arc::new(log1));
        sheetcore::xlsx::save_atomic(&ledger, &init_wb).unwrap();

        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.app.my_name = "王会计".into();
        app.workspace.has_open_workbook = true;
        // 发起打开后立刻切到新建标签，使账本在后台 Parked 状态完成加载
        app.open_path(ledger.clone());
        app.open_in_new_tab(PathBuf::new());

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            app.poll_open();
            let loaded = matches!(
                app.workspace.tabs.first(),
                Some(crate::TabSlot::Parked(doc)) if doc.core.tasks.open_rx.is_none() && doc.core.wb.audit.log.is_some()
            );
            if loaded {
                break;
            }
            assert!(Instant::now() < deadline, "后台标签加载超时");
            std::thread::sleep(Duration::from_millis(10));
        }

        // 切回账本标签页，把 A1 从 100 改成 275 并保存
        app.switch_tab(0);
        assert!(app.doc.audit.audit_state.baseline.is_some(), "后台加载完成后必须建立审计基线");
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(275.0), formula: None });
        app.wb.dirty = true;
        app.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!app.has_pending_save());

        let reopened = sheetcore::xlsx::load(&ledger).unwrap();
        let ver = verify_workbook_audit(&reopened).unwrap();
        assert_eq!(ver.severity, AuditSeverity::Verified, "{:?}", ver.issues);
        let rlog = reopened.audit.log.as_ref().unwrap();
        assert_eq!(rlog.head_seq(), 2);
        assert_eq!(rlog.commits[1].total_cell_changes, 1, "后台加载切回后首次编辑必须记录 1 格改动而非 0 格");
        assert_eq!(rlog.commits[1].cells[0].before, AuditSnap::Num(100.0));
        assert_eq!(rlog.commits[1].cells[0].after, AuditSnap::Num(275.0));
    }

    #[test]
    fn review_182_crash_recovery_marks_gap_without_baseline_and_diffs_with_baseline() {
        let env = crate::test_env::TestEnv::new("audit-crash-recovery");
        let orig_path = env.root().join("orig_ledger.xlsx");
        let missing_path = env.root().join("deleted_orig.xlsx");
        let save_a = env.root().join("recovered_no_base.xlsx");
        let save_b = env.root().join("recovered_with_base.xlsx");

        let kp = generate_keypair().unwrap();
        let alice = audit_store::current_author("财务甲", &kp);
        let mut orig_wb = Workbook::new_blank();
        orig_wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        let log1 = AuditLog::enable(&orig_wb, alice, &kp, 1_700_000_000_000).unwrap();
        orig_wb.audit.log = Some(Arc::new(log1.clone()));
        sheetcore::xlsx::save_atomic(&orig_path, &orig_wb).unwrap();

        // 模拟崩溃草稿：正文 A1 已改为 20，内嵌审计日志仍停在 #1（A1=10）
        let mut draft_wb = orig_wb.clone();
        draft_wb.sheets[0].set(0, 0, Cell { value: Value::Number(20.0), formula: None });
        draft_wb.path = None;
        draft_wb.dirty = true;

        // 情况 A：原文件不可得 -> 另存必须记录恢复缺口与 HistoricalExternalGap，绝不签出“核验通过 + 0 格修改”
        let mut app_a = SheetApp::new_with_context(&egui::Context::default(), None);
        app_a.app.my_name = "财务甲".into();
        app_a.wb = draft_wb.clone();
        app_a.on_workbook_recovered_audit(Some(missing_path.to_string_lossy().as_ref()));
        assert!(app_a.doc.audit.audit_state.pending_external_gap.is_some());
        app_a.wb.path = Some(save_a.clone());
        app_a.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app_a.has_pending_save() && Instant::now() < deadline {
            app_a.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }
        let reopened_a = sheetcore::xlsx::load(&save_a).unwrap();
        let ver_a = verify_workbook_audit(&reopened_a).unwrap();
        assert_eq!(ver_a.severity, AuditSeverity::Warning);
        assert!(ver_a.issues.iter().any(|i| i.kind == AuditIssueKind::HistoricalExternalGap));
        assert!(reopened_a.audit.log.as_ref().unwrap().commits[1]
            .bulk_ops
            .iter()
            .any(|b| b.kind == "恢复缺口"));

        // 情况 B：原文件在磁盘完好且匹配 #1 哈希 -> 自动恢复精确基线，另存记录 A1: 10 -> 20
        let mut app_b = SheetApp::new_with_context(&egui::Context::default(), None);
        app_b.app.my_name = "财务甲".into();
        app_b.wb = draft_wb;
        app_b.on_workbook_recovered_audit(Some(orig_path.to_string_lossy().as_ref()));
        assert!(app_b.doc.audit.audit_state.pending_external_gap.is_none());
        app_b.wb.path = Some(save_b.clone());
        app_b.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app_b.has_pending_save() && Instant::now() < deadline {
            app_b.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }
        let reopened_b = sheetcore::xlsx::load(&save_b).unwrap();
        let ver_b = verify_workbook_audit(&reopened_b).unwrap();
        assert_eq!(ver_b.severity, AuditSeverity::Verified, "{:?}", ver_b.issues);
        let log_b = reopened_b.audit.log.as_ref().unwrap();
        assert_eq!(log_b.commits[1].total_cell_changes, 1);
        assert_eq!(log_b.commits[1].cells[0].before, AuditSnap::Num(10.0));
        assert_eq!(log_b.commits[1].cells[0].after, AuditSnap::Num(20.0));
    }

    #[test]
    fn review_182_insert_row_then_ctrl_z_restores_blame_and_clears_structural_log() {
        let env = crate::test_env::TestEnv::new("audit-insert-undo");
        let ledger = env.root().join("undo_row.xlsx");

        let mut init_wb = Workbook::new_blank();
        init_wb.sheets[0].set(0, 0, Cell { value: Value::Number(500.0), formula: None });
        sheetcore::xlsx::save_atomic(&ledger, &init_wb).unwrap();

        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.app.my_name = "李出纳".into();
        app.open_path(ledger.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.tasks.open_rx.is_some() && Instant::now() < deadline {
            app.poll_open();
            std::thread::sleep(Duration::from_millis(10));
        }
        app.enable_audit_for_current_workbook();
        app.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }

        // 在 A1 前插入 1 行，再立即 Ctrl+Z 撤销，然后保存
        app.apply_local_structural(0, sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
        assert_eq!(app.doc.audit.audit_state.pending_structural_ops.len(), 1);
        assert!(app.apply_undo(false), "Ctrl+Z 撤销插行应成功");
        assert!(app.doc.audit.audit_state.pending_structural_ops.is_empty(), "撤销插行后待提交结构列表必须清空");
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Number(500.0));

        app.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }

        let reopened = sheetcore::xlsx::load(&ledger).unwrap();
        let log = reopened.audit.log.as_ref().unwrap();
        assert_eq!(log.head_seq(), 1, "插行后撤销再保存不得产生幽灵「插入 1 行」提交");
        assert!(log.lookup_blame("Sheet1", 0, 0).is_some(), "A1 必须保留原 Blame 归属");
        assert!(log.lookup_blame("Sheet1", 1, 0).is_none(), "空白 A2 不得残留错位 Blame");
    }

    #[test]
    fn review_182_save_as_xls_warns_clears_audit_and_does_not_poison_watermark() {
        let env = crate::test_env::TestEnv::new("audit-save-xls");
        let xlsx_path = env.root().join("audited.xlsx");
        let xls_path = env.root().join("downgraded.xls");

        let mut init_wb = Workbook::new_blank();
        init_wb.sheets[0].set(0, 0, Cell { value: Value::Number(88.0), formula: None });
        sheetcore::xlsx::save_atomic(&xlsx_path, &init_wb).unwrap();

        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.app.my_name = "周经理".into();
        app.open_path(xlsx_path.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.tasks.open_rx.is_some() && Instant::now() < deadline {
            app.poll_open();
            std::thread::sleep(Duration::from_millis(10));
        }
        app.enable_audit_for_current_workbook();
        app.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }

        // 1. 兼容警告必须明确指出 .xls 将丢失审计链
        let warns = sheetcore::xls_write::compatibility_warnings(&app.wb);
        assert!(
            warns.iter().any(|w| w.contains("审计")),
            "另存为 .xls 兼容提示不能为空且须提醒审计链丢失: {warns:?}"
        );

        // 2. 真实另存为 .xls
        app.wb.path = Some(xls_path.clone());
        app.wb.dirty = true;
        app.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(app.wb.audit.log.is_none(), "另存为 .xls 后内存工作簿不得继续残留启用态");
        assert!(app.doc.audit.audit_state.verification.is_none(), "另存为 .xls 后界面核验态必须清空");
        assert!(
            app.doc.load.notice.as_ref().is_some_and(|n| n.tag == Some("audit_xls_loss")),
            "另存为 .xls 后必须弹出审计丢失警告横幅"
        );

        // 3. 同机重新打开该 .xls，绝不能误触发路径水印回滚告警
        let mut app2 = SheetApp::new_with_context(&egui::Context::default(), None);
        app2.open_path(xls_path.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        while app2.tasks.open_rx.is_some() && Instant::now() < deadline {
            app2.poll_open();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            app2.doc.audit.audit_state.verification.is_none(),
            "重开另存出的 .xls 不得命中路径水印回滚告警: {:?}",
            app2.doc.audit.audit_state.verification
        );
    }

    #[test]
    fn review_182_bulk_style_over_1024_and_concurrent_style_during_save_are_recorded() {
        let env = crate::test_env::TestEnv::new("audit-style-paths");
        let ledger = env.root().join("styles.xlsx");

        let mut init_wb = Workbook::new_blank();
        init_wb.sheets[0].set(0, 0, Cell { value: Value::Number(0.25), formula: None });
        sheetcore::xlsx::save_atomic(&ledger, &init_wb).unwrap();

        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.app.my_name = "孙会计".into();
        app.open_path(ledger.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.tasks.open_rx.is_some() && Instant::now() < deadline {
            app.poll_open();
            std::thread::sleep(Duration::from_millis(10));
        }
        app.enable_audit_for_current_workbook();
        app.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }

        // 路径 A：一次性给 A1:A1025（>1024 格，走 CoW 批量路径）设置百分比格式
        app.sel = (0, 0);
        app.sel_end = (1024, 0);
        app.apply_style(|st| st.format = "0.00%".into());
        app.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }
        let log2 = app.wb.audit.log.as_ref().unwrap();
        assert_eq!(log2.head_seq(), 2, "超过 1024 格的纯格式批量设置必须记入审计日志");
        assert!(log2.commits[1].bulk_ops.iter().any(|b| b.kind == "格式变更"));

        // 路径 B：修改金额并启动后台保存，在保存完成回执到达前设置 B1 百分比格式，随后再保存一次
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(0.5), formula: None });
        app.wb.dirty = true;
        app.save(false);
        // 在 poll_save 之前（模拟后台写盘飞行期间）追加新格式改动
        app.sel = (0, 1);
        app.sel_end = (0, 1);
        app.apply_style(|st| st.format = "0.00%".into());
        assert!(!app.doc.audit.audit_state.dirty_bulk_ops.is_empty());

        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !app.doc.audit.audit_state.dirty_bulk_ops.is_empty(),
            "上一轮保存回执到达时绝不能清空飞行期间新增的格式事件"
        );

        // 第二次保存必须把飞行期间新增的格式事件记为第 #4 版
        app.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }
        let log4 = app.wb.audit.log.as_ref().unwrap();
        assert_eq!(log4.head_seq(), 4, "并发新增的纯格式事件必须在下一次保存落账");
        assert!(log4.commits[3].bulk_ops.iter().any(|b| b.kind == "格式变更"));
    }

    #[test]
    fn review_182_collab_guest_style_and_peer_left_preserve_attestation() {
        let env = crate::test_env::TestEnv::new("audit-collab-regress");
        let ledger = env.root().join("collab_reg.xlsx");

        let host_kp = generate_keypair().unwrap();
        let guest_kp = generate_keypair().unwrap();
        let host_author = audit_store::current_author("宿主", &host_kp);
        let guest_author = audit_store::current_author("访客", &guest_kp);

        let mut host_wb = Workbook::new_blank();
        host_wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        let log1 = AuditLog::enable(&host_wb, host_author, &host_kp, 1_700_000_000_000).unwrap();
        host_wb.audit.log = Some(Arc::new(log1.clone()));
        sheetcore::xlsx::save_atomic(&ledger, &host_wb).unwrap();

        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.app.my_name = "宿主".into();
        app.app.audit_keypair = Some(host_kp.clone());
        app.open_path(ledger.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.tasks.open_rx.is_some() && Instant::now() < deadline {
            app.poll_open();
            std::thread::sleep(Duration::from_millis(10));
        }

        // 1. 访客仅对已有单元格加粗（纯样式操作）
        app.doc.audit.audit_state.peer_identities.insert(2, guest_author.clone());
        app.audit_note_remote_bulk(2, 0, "格式变更", "格式变更（1 格）".into());
        app.wb.dirty = true;
        app.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }
        let log2 = app.wb.audit.log.as_ref().unwrap();
        assert_eq!(log2.head_seq(), 2, "访客纯格式修改必须产生审计提交");
        let bold_op = log2.commits[1]
            .bulk_ops
            .iter()
            .find(|b| b.kind == "格式变更")
            .expect("应包含访客格式变更摘要");
        assert_eq!(
            log2.author_of(bold_op.author_idx).unwrap().pubkey_hex,
            guest_kp.pubkey_hex
        );

        // 2. 访客编辑 B1=300 并提交独立联署，随后离线（移除 peer_identities 但保留 peer_attestations）
        app.doc.audit.audit_state.peer_identities.insert(2, guest_author.clone());
        let g_cells = vec![("Sheet1".to_string(), 0, 1, AuditSnap::Empty, AuditSnap::Num(300.0))];
        let g_dig = author_contribution_digest(&log2.doc_id, 2, &g_cells);
        let g_sig = guest_kp.sign_digest(&g_dig).unwrap();
        Arc::make_mut(&mut app.doc.audit.audit_state.dirty_cell_authors).insert(
            (app.wb.sheets[0].identity, 0, 1),
            &guest_author,
        );
        app.doc.audit.audit_state.record_peer_attestation(
            2,
            PeerAttestationInput {
                author: guest_author.clone(),
                changes_digest: sheetcore::audit::hex_encode(&g_dig),
                sig_hex: g_sig,
                attested_by_peer: true,
            },
        );
        app.wb.sheets[0].set(0, 1, Cell { value: Value::Number(300.0), formula: None });
        app.wb.dirty = true;
        // 模拟访客正常离线（只移除在线身份表，不删已收到的联署证明）
        app.doc.audit.audit_state.peer_identities.remove(&2);

        app.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }
        let log3 = app.wb.audit.log.as_ref().unwrap();
        assert_eq!(log3.head_seq(), 3);
        assert_eq!(log3.commits[2].co_signers.len(), 1);
        assert!(
            log3.commits[2].co_signers[0].attested_by_peer,
            "访客提交联署后离线，宿主保存时必须保留其有效独立联署"
        );
    }

    #[test]
    fn ux_default_off_plain_and_blank_xlsx_stay_clean_across_wps_roundtrip() {
        let env = crate::test_env::TestEnv::new("audit-default-off-clean");
        let blank_target = env.root().join("brand_new.xlsx");
        let legacy_target = env.root().join("legacy_book.xlsx");

        let wait_open = |app: &mut SheetApp| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while (app.tasks.open_rx.is_some() || app.tasks.open_aux_rx.is_some())
                && Instant::now() < deadline
            {
                app.poll_open();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(app.tasks.open_rx.is_none() && app.tasks.open_aux_rx.is_none());
        };
        let wait_save = |app: &mut SheetApp| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.has_pending_save() && Instant::now() < deadline {
                app.poll_save();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!app.has_pending_save());
        };

        // 1. 新建空白工作簿默认关闭审计：不克隆基线，保存普通 .xlsx 不写入 customXml 也不触碰 DPAPI 密钥
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.app.my_name = "陈会计".into();
        assert!(!app.doc.audit.audit_state.auto_enable_active(&app.wb));
        assert!(app.doc.audit.audit_state.can_opt_in(&app.wb));
        assert!(app.doc.audit.audit_state.baseline.is_none());

        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(123.0), formula: None });
        app.wb.path = Some(blank_target.clone());
        app.wb.dirty = true;
        app.save(false);
        wait_save(&mut app);

        let reopened = sheetcore::xlsx::load(&blank_target).unwrap();
        assert!(reopened.audit.log.is_none(), "默认关闭时新建保存不得静默写入审计日志");
        assert!(verify_workbook_audit(&reopened).is_none());
        assert!(
            !env.profile().join("CELLAN").join("audit_identity.dpapi").exists(),
            "默认关闭审计的普通保存不应初始化本机审计密钥"
        );

        // 2. 打开并编辑保存已有普通 .xlsx，再经 WPS 外部改数重开 -> 全程零审计注入、零告警横幅
        let mut raw_wb = Workbook::new_blank();
        raw_wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        sheetcore::xlsx::save_atomic(&legacy_target, &raw_wb).unwrap();

        let mut app2 = SheetApp::new_with_context(&egui::Context::default(), None);
        app2.open_path(legacy_target.clone());
        wait_open(&mut app2);
        assert!(!app2.doc.audit.audit_state.auto_enable_active(&app2.wb));
        assert!(app2.doc.audit.audit_state.baseline.is_none());
        app2.wb.sheets[0].set(0, 0, Cell { value: Value::Number(200.0), formula: None });
        app2.wb.dirty = true;
        app2.save(false);
        wait_save(&mut app2);

        // 模拟 WPS 编辑保存后在 CELLAN 重新打开
        let mut wps_wb = sheetcore::xlsx::load(&legacy_target).unwrap();
        assert!(wps_wb.audit.log.is_none());
        wps_wb.sheets[0].set(0, 0, Cell { value: Value::Number(300.0), formula: None });
        sheetcore::xlsx::save_atomic(&legacy_target, &wps_wb).unwrap();

        let mut app3 = SheetApp::new_with_context(&egui::Context::default(), None);
        app3.open_path(legacy_target.clone());
        wait_open(&mut app3);
        assert!(app3.doc.audit.audit_state.verification.is_none());
        assert!(app3.doc.load.notice.is_none(), "未开启审计的普通文件经 WPS 修改后绝不能弹出告警");
    }

    #[test]
    fn ux_opt_in_normal_audit_is_wps_friendly_and_upgrade_to_strict_locks_alerts() {
        let env = crate::test_env::TestEnv::new("audit-optin-wps-and-strict");
        let ledger = env.root().join("optin_book.xlsx");

        let wait_open = |app: &mut SheetApp| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while (app.tasks.open_rx.is_some() || app.tasks.open_aux_rx.is_some())
                && Instant::now() < deadline
            {
                app.poll_open();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(app.tasks.open_rx.is_none() && app.tasks.open_aux_rx.is_none());
        };
        let wait_save = |app: &mut SheetApp| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.has_pending_save() && Instant::now() < deadline {
                app.poll_save();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!app.has_pending_save());
        };

        let mut raw_wb = Workbook::new_blank();
        raw_wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        raw_wb.sheets[0].set(0, 1, Cell { value: Value::Number(50.0), formula: None });
        sheetcore::xlsx::save_atomic(&ledger, &raw_wb).unwrap();

        // 1. 显式开启普通编辑审计（兼容 WPS/Excel），修改 A1=260 并保存 -> #1 基线 + #2 净变更
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.app.my_name = "林审核".into();
        app.open_path(ledger.clone());
        wait_open(&mut app);
        app.opt_in_audit_for_current_workbook(false);
        assert!(app.doc.audit.audit_state.auto_enable_active(&app.wb));
        assert!(app.wb.dirty);

        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(260.0), formula: None });
        app.save(false);
        wait_save(&mut app);

        let log2 = app.wb.audit.log.as_ref().expect("显式开启并保存后应生成审计链");
        assert!(!log2.is_strict_tamper_alert());
        assert_eq!(log2.head_seq(), 2);
        assert!(log2.lookup_blame("Sheet1", 0, 1).unwrap().is_baseline);
        assert!(!log2.lookup_blame("Sheet1", 0, 0).unwrap().is_baseline);

        // 2. 模拟 WPS 修改 A1=999（保留 customXml）-> CELLAN 重开温和记为 Warning，但绝不弹顶部横幅！
        let mut wps_edit = sheetcore::xlsx::load(&ledger).unwrap();
        wps_edit.sheets[0].set(0, 0, Cell { value: Value::Number(999.0), formula: None });
        sheetcore::xlsx::save_atomic(&ledger, &wps_edit).unwrap();

        let mut app2 = SheetApp::new_with_context(&egui::Context::default(), None);
        app2.app.my_name = "林审核".into();
        app2.open_path(ledger.clone());
        wait_open(&mut app2);
        let ver_ext = app2.doc.audit.audit_state.verification.as_ref().unwrap();
        assert_eq!(ver_ext.severity, AuditSeverity::Warning);
        assert!(ver_ext.has_external_gap());
        assert!(!ver_ext.should_show_top_banner());
        assert!(
            app2.doc.load.notice.is_none(),
            "普通编辑审计下 WPS 外改绝不能弹红条/黄条横幅: {:?}",
            app2.doc.load.notice
        );

        // 在 CELLAN 继续保存 -> 自动衔接为 #3，随后重开同样不弹顶部横幅
        app2.wb.sheets[0].set(0, 2, Cell { value: Value::Number(7.0), formula: None });
        app2.wb.dirty = true;
        app2.save(false);
        wait_save(&mut app2);
        assert_eq!(app2.wb.audit.log.as_ref().unwrap().head_seq(), 3);

        let mut app3 = SheetApp::new_with_context(&egui::Context::default(), None);
        app3.app.my_name = "林审核".into();
        app3.open_path(ledger.clone());
        wait_open(&mut app3);
        let ver3 = app3.doc.audit.audit_state.verification.as_ref().unwrap();
        assert_eq!(ver3.severity, AuditSeverity::Warning);
        assert!(ver3.issues.iter().any(|i| i.kind == AuditIssueKind::HistoricalExternalGap));
        assert!(app3.doc.load.notice.is_none(), "历史外部衔接记录重开时绝不能弹横幅");

        // 3. 模拟 WPS 另存时彻底剥离 customXml -> 普通模式下温和提示 Warning(AuditStripped)、不弹横幅、允许一键重新开启
        {
            sheetcore::patch::begin_stage_for(&ledger);
            let _ = sheetcore::patch::remove_entry(&ledger, sheetcore::audit::AUDIT_CUSTOM_XML_PART);
            sheetcore::patch::commit_stage(&ledger).unwrap();
        }
        let mut app4 = SheetApp::new_with_context(&egui::Context::default(), None);
        app4.app.my_name = "林审核".into();
        app4.open_path(ledger.clone());
        wait_open(&mut app4);
        let ver4 = app4.doc.audit.audit_state.verification.as_ref().unwrap();
        assert_eq!(ver4.severity, AuditSeverity::Warning);
        assert!(ver4.issues.iter().any(|i| i.kind == AuditIssueKind::AuditStripped));
        assert!(app4.doc.load.notice.is_none(), "普通模式审计被 WPS 清理时不应弹红警横幅");
        assert!(app4.doc.audit.audit_state.can_opt_in(&app4.wb));

        // 一键重新开启普通审计并保存 -> 恢复 Verified，随后再一键升级为「严格防篡改」
        app4.opt_in_audit_for_current_workbook(false);
        app4.save(false);
        wait_save(&mut app4);
        assert!(app4.wb.audit.log.is_some());
        assert!(!app4.wb.audit.log.as_ref().unwrap().is_strict_tamper_alert());
        assert_eq!(
            app4.doc.audit.audit_state.verification.as_ref().map(|v| v.severity),
            Some(AuditSeverity::Verified)
        );

        app4.upgrade_audit_to_strict_for_current_workbook();
        assert!(app4.doc.audit.audit_state.pending_upgrade_strict);
        app4.save(false);
        wait_save(&mut app4);
        let strict_log = app4.wb.audit.log.as_ref().unwrap();
        assert!(strict_log.is_strict_tamper_alert(), "保存后必须锁定为严格防篡改模式");
        assert!(!app4.doc.audit.audit_state.pending_upgrade_strict);

        // 4. 升级严格模式后，WPS 外部改数必须立刻亮红警横幅！
        let mut wps_edit2 = sheetcore::xlsx::load(&ledger).unwrap();
        wps_edit2.sheets[0].set(0, 0, Cell { value: Value::Number(12345.0), formula: None });
        sheetcore::xlsx::save_atomic(&ledger, &wps_edit2).unwrap();

        let mut app5 = SheetApp::new_with_context(&egui::Context::default(), None);
        app5.app.my_name = "林审核".into();
        app5.open_path(ledger.clone());
        wait_open(&mut app5);
        assert_eq!(
            app5.doc.audit.audit_state.verification.as_ref().map(|v| v.severity),
            Some(AuditSeverity::Tampered)
        );
        assert_eq!(
            app5.doc.load.notice.as_ref().and_then(|n| n.tag),
            Some("audit_tamper"),
            "严格防篡改模式下 WPS 外改必须弹出高危红警"
        );
    }

    #[test]
    fn ux_unified_rows_and_dynamic_user_dropdown_sorted_by_count_desc() {
        let env = crate::test_env::TestEnv::new("audit-unified-user-dropdown");
        let ledger = env.root().join("multi_user.xlsx");

        let kp_alice = generate_keypair().unwrap();
        let kp_bob = generate_keypair().unwrap();
        let kp_carol = generate_keypair().unwrap();
        let alice = audit_store::current_author("张三", &kp_alice);
        let bob = audit_store::current_author("李四", &kp_bob);
        let carol = audit_store::current_author("王五", &kp_carol);

        // 构造多用户真实签名审计链：张三改 1 格，李四改 3 格，王五改 2 格
        let mut wb = Workbook::new_blank();
        let mut log = AuditLog::enable(&wb, alice.clone(), &kp_alice, 1_700_000_000_000).unwrap();

        let base1 = wb.clone();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        let d2 = sheetcore::audit::compute_net_diff(&base1, &wb, &alice, &HashMap::new(), &[]);
        log.append_commit(&wb, alice.clone(), &kp_alice, "保存修改", &d2, &[], None, 1_700_000_010_000)
            .unwrap();

        let base2 = wb.clone();
        wb.sheets[0].set(1, 0, Cell { value: Value::Number(2.0), formula: None });
        wb.sheets[0].set(2, 0, Cell { value: Value::Number(3.0), formula: None });
        wb.sheets[0].set(3, 0, Cell { value: Value::Number(4.0), formula: None });
        let d3 = sheetcore::audit::compute_net_diff(&base2, &wb, &bob, &HashMap::new(), &[]);
        log.append_commit(&wb, bob.clone(), &kp_bob, "保存修改", &d3, &[], None, 1_700_000_020_000)
            .unwrap();

        let base3 = wb.clone();
        wb.sheets[0].set(4, 0, Cell { value: Value::Number(5.0), formula: None });
        wb.sheets[0].set(5, 0, Cell { value: Value::Number(6.0), formula: None });
        let d4 = sheetcore::audit::compute_net_diff(&base3, &wb, &carol, &HashMap::new(), &[]);
        log.append_commit(&wb, carol.clone(), &kp_carol, "保存修改", &d4, &[], None, 1_700_000_030_000)
            .unwrap();

        wb.audit.log = Some(Arc::new(log));
        sheetcore::xlsx::save_atomic(&ledger, &wb).unwrap();

        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.app.my_name = "张三".into();
        app.open_path(ledger.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.tasks.open_rx.is_some() && Instant::now() < deadline {
            app.poll_open();
            std::thread::sleep(Duration::from_millis(10));
        }

        // 1. 刚打开：只有 3 位编辑过的用户，下拉列表严格按记录数降序：李四(3) > 王五(2) > 张三(1)
        let rows = app.build_unified_audit_rows();
        assert_eq!(rows.len(), 6, "空创世 #1 不应计入修改行，总修改行应为 1+3+2=6");
        let counts = collect_user_filter_counts(&rows);
        assert_eq!(
            counts,
            vec![
                ("李四".to_string(), 3),
                ("王五".to_string(), 2),
                ("张三".to_string(), 1),
            ],
            "动态用户下拉框必须仅含修改过的用户且按记录数降序排列"
        );

        // 2. 张三继续在会话内未保存修改 3 格 -> 待保存行自动并入同一列表，张三跃升至第一：张三(4) > 李四(3) > 王五(2)
        for r in 10..13u32 {
            let new_cell = Cell { value: Value::Number(f64::from(r)), formula: None };
            let mut entry = sheetcore::revision::Entry {
                total: None, live: None,
                ts: 1_700_000_040_000 + u64::from(r),
                who: "张三".into(),
                site: 0,
                remote: false,
                label: "输入".into(),
                sheet: "Sheet1".into(),
                cells: vec![sheetcore::revision::Change {
                    r,
                    c: 0,
                    before: sheetcore::revision::Snap::default(),
                    after: sheetcore::revision::Snap::from_cell(&new_cell),
                    before_style: None,
                    after_style: None,
                }],
                note: String::new(),
            };
            entry.bind_local(app.doc_uid, &app.wb, [(0,r,0)].into_iter(), 1);
            app.doc.audit.rev.push(entry);
            app.wb.sheets[0].set(r, 0, new_cell);
        }
        app.wb.dirty = true;

        let rows_pending = app.build_unified_audit_rows();
        assert_eq!(rows_pending.len(), 9);
        assert!(rows_pending[0].pending && rows_pending[0].revert_rev_idx.is_some());
        let counts_pending = collect_user_filter_counts(&rows_pending);
        assert_eq!(
            counts_pending,
            vec![
                ("张三".to_string(), 4),
                ("李四".to_string(), 3),
                ("王五".to_string(), 2),
            ]
        );

        // 3. 保存落盘后，待保存记录无缝转为已签名记录，不重复计数（仍为 4+3+2=9 条）
        app.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }
        let rows_after = app.build_unified_audit_rows();
        assert_eq!(rows_after.len(), 9, "保存后待保存项应无缝转为已签名项且绝不重复");
        assert!(rows_after.iter().all(|r| !r.pending));
        let counts_after = collect_user_filter_counts(&rows_after);
        assert_eq!(
            counts_after,
            vec![
                ("张三".to_string(), 4),
                ("李四".to_string(), 3),
                ("王五".to_string(), 2),
            ]
        );
        // 4. 下拉标签必须明确区分“人数”与“修改条数”
        assert_eq!(format_all_users_filter_label(counts_after.len()), "全部用户 (3人)");
        assert_eq!(format_all_users_filter_label(1), "全部用户 (1人)");
        assert_eq!(
            format_user_filter_option("Administrator@设计部-柳保华", 136),
            "Administrator@设计部-柳保华 (136条)"
        );
    }

    #[test]
    fn high_precision_float_reopen_has_no_banner_and_save_clears_stale_tamper_banner() {
        let env = crate::test_env::TestEnv::new("audit-float-and-banner-sync");
        let file = env.root().join("ledger_float.xlsx");

        let wait_open = |app: &mut SheetApp| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.tasks.open_rx.is_some() && Instant::now() < deadline {
                app.poll_open();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(app.tasks.open_rx.is_none(), "打开工作簿超时");
        };
        let wait_save = |app: &mut SheetApp| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.has_pending_save() && Instant::now() < deadline {
                app.poll_save();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!app.has_pending_save(), "保存工作簿超时");
        };

        // 1. 通过真实 SheetApp 保存包含高精度浮点（日期时间、税率小数等）与多行公式的多次提交
        let mut init_wb = Workbook::new_blank();
        init_wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        sheetcore::xlsx::save_atomic(&file, &init_wb).unwrap();

        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.app.my_name = "王财务".into();
        app.open_path(file.clone());
        wait_open(&mut app);
        app.opt_in_audit_for_current_workbook(true);

        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(200.0), formula: None });
        app.wb.dirty = true;
        app.save(false);
        wait_save(&mut app);
        assert_eq!(app.wb.audit.log.as_ref().unwrap().head_seq(), 2);

        // #3 提交写入易触发旧版 serde_json 1-ULP 漂移的浮点与含 CRLF 公式
        app.wb.sheets[0].set(
            1,
            0,
            Cell {
                value: Value::Number(51.248178375505404_f64),
                formula: None,
            },
        );
        app.wb.sheets[0].set(
            2,
            0,
            Cell {
                value: Value::Number(45000.0 + 12.0 / 86400.0),
                formula: None,
            },
        );
        app.wb.sheets[0].set(
            3,
            0,
            Cell {
                value: Value::Number(201.0),
                formula: Some("=A1\r\n+1".into()),
            },
        );
        app.wb.dirty = true;
        app.save(false);
        wait_save(&mut app);
        assert_eq!(app.wb.audit.log.as_ref().unwrap().head_seq(), 3);

        // 2. 新 SheetApp 重开：必须 Verified 且绝不弹出防篡改异常红条
        let mut app2 = SheetApp::new_with_context(&egui::Context::default(), None);
        app2.app.my_name = "王财务".into();
        app2.open_path(file.clone());
        wait_open(&mut app2);
        let ver2 = app2.doc.audit.audit_state.verification.as_ref().expect("应有核验结论");
        assert_eq!(ver2.severity, AuditSeverity::Verified, "{:?}", ver2.issues);
        assert!(app2.doc.load.notice.is_none(), "正常高精度浮点文件重开绝不能弹告警横幅: {:?}", app2.doc.load.notice);

        // 3. 若外部修改触发了红条，后续在 CELLAN 合规保存后必须自动清除过期的 audit_tamper 红条
        let mut ext_wb = sheetcore::xlsx::load(&file).unwrap();
        ext_wb.sheets[0].set(0, 0, Cell { value: Value::Number(7777.0), formula: None });
        sheetcore::xlsx::save_atomic(&file, &ext_wb).unwrap();

        let mut app3 = SheetApp::new_with_context(&egui::Context::default(), None);
        app3.app.my_name = "王财务".into();
        app3.open_path(file.clone());
        wait_open(&mut app3);
        assert_eq!(
            app3.doc.load.notice.as_ref().and_then(|n| n.tag),
            Some("audit_tamper"),
            "外部改数打开时必须先亮红条"
        );

        app3.wb.sheets[0].set(0, 1, Cell { value: Value::Number(1.0), formula: None });
        app3.wb.dirty = true;
        app3.save(false);
        wait_save(&mut app3);
        assert_eq!(
            app3.doc.audit.audit_state.verification.as_ref().map(|v| v.severity),
            Some(AuditSeverity::Warning)
        );
        assert!(
            app3.doc.load.notice.as_ref().and_then(|n| n.tag) != Some("audit_tamper"),
            "合规保存将状态降级为历史提醒后必须清除过期的 audit_tamper 红条: {:?}",
            app3.doc.load.notice
        );
    }

    #[test]
    fn unified_audit_panel_cache_invalidation_and_virtualized_rendering() {
        let _env = crate::test_env::TestEnv::new("audit-panel-cache-virt");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        let make_entry = |i: usize, who: &str| {
            let new_cell = Cell {
                value: Value::Text(format!("VAL_{i}").into()),
                formula: None,
            };
            sheetcore::revision::Entry {
                total: None, live: None,
                ts: 1_700_000_000_000 + i as u64 * 1000,
                who: who.to_string(),
                site: 0,
                remote: false,
                sheet: "Sheet1".to_string(),
                label: "输入".to_string(),
                cells: vec![sheetcore::revision::Change {
                    r: i as u32,
                    c: 0,
                    before: sheetcore::revision::Snap::default(),
                    after: sheetcore::revision::Snap::from_cell(&new_cell),
                    before_style: None,
                    after_style: None,
                }],
                note: String::new(),
            }
        };

        for i in 0..1200 {
            let who = if i % 2 == 0 { "张三" } else { "李四" };
            app.doc.audit.rev.push(make_entry(i, who));
        }

        // 1. 首次刷新建立缓存，稳态二次调用直接命中（Arc 指针一致，零重建）
        let (rows1, users1, filt1) = app.refresh_unified_audit_panel_cache();
        assert_eq!(rows1.len(), 1200);
        assert_eq!(users1.len(), 2);
        assert_eq!(filt1.len(), 1200);
        assert_eq!(app.doc.audit.audit_state.panel_cache.rows_builds, 1);
        assert_eq!(app.doc.audit.audit_state.panel_cache.filter_builds, 1);

        let (rows2, users2, filt2) = app.refresh_unified_audit_panel_cache();
        assert!(Arc::ptr_eq(&rows1, &rows2));
        assert!(Arc::ptr_eq(&users1, &users2));
        assert!(Arc::ptr_eq(&filt1, &filt2));
        assert_eq!(app.doc.audit.audit_state.panel_cache.rows_builds, 1);
        assert_eq!(app.doc.audit.audit_state.panel_cache.filter_builds, 1);

        // 2. 仅更改关键词/用户筛选：只重算 filtered_indices，不重建 all_rows 与 user_counts
        app.dialogs.review.rev_filter_kw = "val_999".into();
        let (rows3, users3, filt3) = app.refresh_unified_audit_panel_cache();
        assert!(Arc::ptr_eq(&rows1, &rows3));
        assert!(Arc::ptr_eq(&users1, &users3));
        assert_eq!(filt3.len(), 1);
        assert_eq!(app.doc.audit.audit_state.panel_cache.rows_builds, 1);
        assert_eq!(app.doc.audit.audit_state.panel_cache.filter_builds, 2);

        app.dialogs.review.rev_filter_kw.clear();
        app.dialogs.review.rev_filter_who = "张三".into();
        let (rows4, _, filt4) = app.refresh_unified_audit_panel_cache();
        assert!(Arc::ptr_eq(&rows1, &rows4));
        assert_eq!(filt4.len(), 600);
        assert_eq!(app.doc.audit.audit_state.panel_cache.rows_builds, 1);
        assert_eq!(app.doc.audit.audit_state.panel_cache.filter_builds, 3);

        // 3. 清除筛选并用 egui 连续渲染两帧：验证虚拟化仅布局可见窗口内的少量行，且零行重建
        app.dialogs.review.rev_filter_who.clear();
        for _ in 0..2 {
            let mut jump = None;
            let mut revert = None;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(1200.0, 800.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::Window::new("audit_virtual_test")
                        .default_width(900.0)
                        .show(ctx, |ui| {
                            app.draw_unified_audit_panel(ui, &mut jump, &mut revert);
                        });
                },
            );
        }
        assert_eq!(app.doc.audit.audit_state.panel_cache.rows_builds, 1);
        assert_eq!(app.doc.audit.audit_state.panel_cache.filter_builds, 4);
        let visible_rows = app.doc.audit.audit_state.panel_cache.last_visible_rows;
        assert!(
            visible_rows > 0 && visible_rows <= 40,
            "1200 行审计表必须走 show_rows 虚拟化，实际渲染行数={visible_rows}"
        );

        // 4. 新增修订或变更 doc_gen / auto_enable 时缓存必须失效并重建
        app.doc.audit.rev.push(make_entry(1200, "王五"));
        let (rows5, users5, filt5) = app.refresh_unified_audit_panel_cache();
        assert_eq!(rows5.len(), 1201);
        assert_eq!(users5.len(), 3);
        assert_eq!(filt5.len(), 1201);
        assert_eq!(app.doc.audit.audit_state.panel_cache.rows_builds, 2);

        app.doc_gen = app.doc_gen.wrapping_add(1);
        let _ = app.refresh_unified_audit_panel_cache();
        assert_eq!(app.doc.audit.audit_state.panel_cache.rows_builds, 3);

        app.doc.audit.audit_state.opt_in_enable = true;
        app.doc.audit.audit_state.auto_enable_disabled = false;
        let _ = app.refresh_unified_audit_panel_cache();
        assert_eq!(app.doc.audit.audit_state.panel_cache.rows_builds, 4);
    }

    #[test]
    fn shared_audit_preserves_pending_strict_choice_and_publishes_host_changes() {
        let env = crate::test_env::TestEnv::new("shared-audit-choice");
        let (path, mut host, mut guest) =
            crate::document_tests::sharing_fixes_tests::connect_shared_drive_delegated_pair(
                &env, "audit.xlsx", crate::document_tests::book(1.0),
            );
        host.app.autosave = false;
        assert!(host.shared_audit_writer());
        let wait = |host: &mut SheetApp, guest: &mut SheetApp, strict| {
            let deadline = Instant::now() + Duration::from_secs(8);
            while guest.wb.audit.log.as_ref().is_none_or(|l| l.is_strict_tamper_alert() != strict) {
                host.poll_net();
                guest.poll_net();
                guest.poll_audit_async_with_ctx(None);
                assert!(Instant::now() < deadline, "{} / {}", host.status, guest.status);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        host.opt_in_audit_for_current_workbook(false);
        wait(&mut host, &mut guest, false);
        host.upgrade_audit_to_strict_for_current_workbook();
        wait(&mut host, &mut guest, true);
        assert!(host.wb.dirty);
        assert!(sheetcore::xlsx::load(&path).unwrap().audit.log.is_none());
        let log = host.handle_guest_audit_mode_request("member", false).unwrap();
        assert!(log.is_strict_tamper_alert());
        host.save(false);
        let end = Instant::now() + Duration::from_secs(10);
        while host.tasks.saving.is_some() {
            host.poll_save();
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(sheetcore::xlsx::load(&path).unwrap().audit.log.unwrap().is_strict_tamper_alert());
        guest.leave_session();
        host.leave_session();

        let mut solo = crate::document_tests::app();
        solo.opt_in_audit_for_current_workbook(true);
        let before = (solo.doc_gen, solo.wb.dirty, solo.undo.depth());
        solo.opt_in_audit_for_current_workbook(false);
        let reason = solo.handle_guest_audit_mode_request("member", false).err().unwrap();
        assert!(reason.contains("Ctrl+S"));
        assert!(solo.doc.audit.audit_state.pending_strict_tamper_alert);
        assert!(solo.wb.audit.log.is_none());
        assert_eq!(before, (solo.doc_gen, solo.wb.dirty, solo.undo.depth()));
    }

    #[test]
    fn strict_audit_click_requires_confirmation_and_can_be_cancelled_until_save() {
        let _env = crate::test_env::TestEnv::new("strict-audit-two-step");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        assert!(SheetApp::strict_audit_warning(true).contains("立即对所有协作者生效"));
        assert!(SheetApp::strict_audit_warning(false).contains("保存后不可降级"));
        crate::i18n::set_current_lang(crate::i18n::AppLang::EnUs);
        assert!(SheetApp::strict_audit_warning(true).contains("immediately for everyone"));
        assert!(SheetApp::strict_audit_warning(false).contains("after saving"));
        let render = |app: &mut SheetApp, events| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0))),
                events,
                ..Default::default()
            };
            ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    app.draw_backstage_audit_section(ui, &mut false);
                });
            })
        };
        let click = |app: &mut SheetApp, label: &str| {
            let output = render(app, vec![]);
            let pos = output.shapes.iter().find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == label => Some(t.pos + t.galley.size() * 0.5),
                _ => None,
            }).unwrap_or_else(|| panic!("missing button {label}"));
            for pressed in [true, false] {
                let _ = render(app, vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos, pressed, button: egui::PointerButton::Primary, modifiers: Default::default(),
                    },
                ]);
            }
        };
        let before = (app.wb.dirty, app.doc_gen);
        click(&mut app, "Enable strict mode");
        assert!(!app.doc.audit.audit_state.opt_in_enable);
        click(&mut app, "Cancel");
        assert_eq!((app.wb.dirty, app.doc_gen), before);
        assert!(!app.doc.audit.audit_state.pending_strict_tamper_alert);
        click(&mut app, "Enable strict mode");
        click(&mut app, "Confirm strict mode");
        assert!(app.doc.audit.audit_state.pending_strict_tamper_alert);
        click(&mut app, "Use standard audit");
        assert!(app.doc.audit.audit_state.opt_in_enable);
        assert!(!app.doc.audit.audit_state.pending_strict_tamper_alert);
    }

    #[test]
    fn audit_copy_has_no_dead_whole_workbook_signature_pointers_or_ecdsa_jargon() {
        let _env = crate::test_env::TestEnv::new("audit-copy-clean");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        fn collect_texts(out: &egui::FullOutput) -> String {
            fn walk(shape: &egui::epaint::Shape, buf: &mut Vec<String>) {
                match shape {
                    egui::epaint::Shape::Text(t) => buf.push(t.galley.text().to_string()),
                    egui::epaint::Shape::Vec(v) => {
                        for s in v {
                            walk(s, buf);
                        }
                    }
                    _ => {}
                }
            }
            let mut buf = Vec::new();
            for c in &out.shapes {
                walk(&c.shape, &mut buf);
            }
            buf.join("\n")
        }

        // 1. 默认未开启状态下渲染「文件 → 信息」审计区块与统一审计面板
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1024.0, 720.0))),
            ..Default::default()
        };
        let out_off = ctx.run(raw.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut close = false;
                app.draw_backstage_audit_section(ui, &mut close);
                let mut jump = None;
                let mut revert = None;
                app.draw_unified_audit_panel(ui, &mut jump, &mut revert);
            });
        });
        let text_off = collect_texts(&out_off);
        assert!(!text_off.contains("整簿数字签名"), "未开启界面不得残留无效「整簿数字签名」指引：{text_off}");
        assert!(!text_off.contains("ECDSA"), "普通说明文案不得暴露 ECDSA 术语：{text_off}");
        assert!(text_off.contains("本地版本历史"), "应说明与本地版本历史的区别：{text_off}");

        // 2. 勾选开启编辑审计（待保存状态）后同样不得出现 ECDSA / 整簿数字签名
        app.opt_in_audit_for_current_workbook(false);
        let out_opt_in = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut close = false;
                app.draw_backstage_audit_section(ui, &mut close);
                let mut jump = None;
                let mut revert = None;
                app.draw_unified_audit_panel(ui, &mut jump, &mut revert);
            });
        });
        let text_opt_in = collect_texts(&out_opt_in);
        assert!(!text_opt_in.contains("整簿数字签名"), "待保存界面不得残留「整簿数字签名」：{text_opt_in}");
        assert!(!text_opt_in.contains("ECDSA"), "待保存界面不得暴露 ECDSA 术语：{text_opt_in}");
        assert!(!text_opt_in.contains("编辑与审计记录"), "应统一使用编辑审计记录术语：{text_opt_in}");
    }

    #[test]
    fn audit_dirty_cell_authors_interning_counts_retain_and_materialize() {
        let host = AuditAuthor {
            display_name: "宿主张三".into(),
            os_user: "zhangsan".into(),
            machine: "FIN-PC-01".into(),
            pubkey_hex: "aa".repeat(64),
        };
        let host_lightweight = AuditAuthor {
            display_name: "宿主张三".into(),
            os_user: String::new(),
            machine: String::new(),
            pubkey_hex: String::new(),
        };
        let host_renamed = AuditAuthor {
            display_name: "张三改名".into(),
            os_user: "zhangsan".into(),
            machine: "FIN-PC-01".into(),
            pubkey_hex: "aa".repeat(64),
        };
        let guest = AuditAuthor {
            display_name: "访客李四".into(),
            os_user: "lisi".into(),
            machine: "FIN-PC-02".into(),
            pubkey_hex: "bb".repeat(64),
        };

        let mut dirty = DirtyCellAuthors::default();
        let host_idx = dirty.intern_author(&host);
        for r in 0..5_000u32 {
            dirty.insert_idx((1, r, 0), host_idx);
        }
        // 轻量未加载密钥的本地作者与宿主规范化后一致
        dirty.insert((1, 5_000, 0), &host_lightweight);
        assert_eq!(dirty.len(), 5_001);
        assert_eq!(dirty.author_palette_len(), 2, "5001 格仅驻留 2 个去重作者槽位");
        assert!(!dirty.has_other_authors(&host));
        assert!(
            dirty.materialize_non_committer_map(&host).is_empty(),
            "单人编辑（含轻量归一化作者）应返回空 HashMap 走 committer 默认快路径"
        );

        // 协作者写入两格，随后宿主覆盖其中一格
        dirty.insert((1, 10, 1), &guest);
        dirty.insert((1, 11, 1), &guest);
        assert_eq!(dirty.author_palette_len(), 3);
        assert!(dirty.has_other_authors(&host));
        let non_comm = dirty.materialize_non_committer_map(&host);
        assert_eq!(non_comm.len(), 2);
        assert_eq!(non_comm.get(&(1, 10, 1)), Some(&guest));
        assert_eq!(non_comm.get(&(1, 11, 1)), Some(&guest));

        dirty.insert((1, 10, 1), &host);
        let non_comm2 = dirty.materialize_non_committer_map(&host);
        assert_eq!(non_comm2.len(), 1);
        assert_eq!(non_comm2.get(&(1, 11, 1)), Some(&guest));

        // 宿主覆盖最后一格协作者编辑后，has_other_authors 立刻回到 false
        dirty.insert((1, 11, 1), &host);
        assert!(!dirty.has_other_authors(&host));
        assert!(dirty.materialize_non_committer_map(&host).is_empty());

        // 同公钥但不同显示名时，materialize 必须保留精确 AuditAuthor
        dirty.insert((1, 12, 1), &host_renamed);
        assert!(!dirty.has_other_authors(&host), "同公钥不算其他协作者");
        let non_comm3 = dirty.materialize_non_committer_map(&host);
        assert_eq!(non_comm3.len(), 1);
        assert_eq!(non_comm3.get(&(1, 12, 1)), Some(&host_renamed));

        // retain 精准维护计数并在清空后回收字典
        dirty.insert((1, 13, 1), &guest);
        assert!(dirty.has_other_authors(&host));
        dirty.retain(|&(_, r, c)| !(r == 13 && c == 1));
        assert!(!dirty.has_other_authors(&host));
        dirty.retain(|_| false);
        assert!(dirty.is_empty());
        assert_eq!(dirty.author_palette_len(), 0);
    }

    #[test]
    fn audit_dirty_cell_authors_structural_undo_redo_and_zero_clone_save() {
        let env = crate::test_env::TestEnv::new("audit-compact-dirty-authors-save");
        let file = env.root().join("compact_audit.xlsx");

        let mut init_wb = Workbook::new_blank();
        init_wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        sheetcore::xlsx::save_atomic(&file, &init_wb).unwrap();

        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.app.my_name = "宿主张三".into();
        app.open_path(file.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.tasks.open_rx.is_some() && Instant::now() < deadline {
            app.poll_open();
            std::thread::sleep(Duration::from_millis(10));
        }
        app.enable_audit_for_current_workbook();
        app.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }

        let sid = app.wb.sheets[0].identity;
        let guest = AuditAuthor {
            display_name: "访客李四".into(),
            os_user: "lisi".into(),
            machine: "GUEST-PC".into(),
            pubkey_hex: "bb".repeat(64),
        };
        app.doc.audit.audit_state.peer_identities.insert(2, guest.clone());

        // 1. 宿主编辑 A1=100、A2=200，访客编辑 B1=300、B2=400
        let local_deltas = vec![
            sheetcore::undo::CellDelta {
                dynamic: None,
                sheet: 0,
                row: 0,
                col: 0,
                before: Cell { value: Value::Number(10.0), formula: None },
                after: Cell { value: Value::Number(100.0), formula: None },
                before_style: 0,
                after_style: 0,
            },
            sheetcore::undo::CellDelta {
                dynamic: None,
                sheet: 0,
                row: 1,
                col: 0,
                before: Cell::default(),
                after: Cell { value: Value::Number(200.0), formula: None },
                before_style: 0,
                after_style: 0,
            },
        ];
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(100.0), formula: None });
        app.wb.sheets[0].set(1, 0, Cell { value: Value::Number(200.0), formula: None });
        app.audit_note_local_deltas("编辑", &local_deltas);

        let remote_ops = vec![
            sheetcore::sync::Op {
                sheet: 0,
                row: 0,
                col: 1,
                site: 2,
                ts: 1,
                value: sheetcore::sync::ValueWire::Number(300.0),
                formula: None,
            },
            sheetcore::sync::Op {
                sheet: 0,
                row: 1,
                col: 1,
                site: 2,
                ts: 2,
                value: sheetcore::sync::ValueWire::Number(400.0),
                formula: None,
            },
        ];
        app.wb.sheets[0].set(0, 1, Cell { value: Value::Number(300.0), formula: None });
        app.wb.sheets[0].set(1, 1, Cell { value: Value::Number(400.0), formula: None });
        app.audit_note_remote_ops(&remote_ops);
        assert_eq!(app.doc.audit.audit_state.dirty_cell_authors.len(), 4);
        assert_eq!(app.doc.audit.audit_state.dirty_cell_authors.author_palette_len(), 2);

        // 2. 不影响任何脏格的结构操作（在第 50 行插入 1 行）直接共享原 Arc，零拷贝
        let before_noop_ptr = Arc::as_ptr(&app.doc.audit.audit_state.dirty_cell_authors);
        app.audit_note_structural(
            None,
            0,
            &sheetcore::structural::Structural::InsertRows { at: 50, n: 1 },
            Some(9001),
        );
        assert_eq!(
            Arc::as_ptr(&app.doc.audit.audit_state.dirty_cell_authors),
            before_noop_ptr,
            "未命中任何脏格的结构操作应直接共享原 Arc"
        );
        app.audit_on_undo(9001);
        assert!(app.doc.audit.audit_state.pending_structural_ops.is_empty());
        // 清理 redo 栈释放对旧 Arc 的额外引用
        app.doc.audit.audit_state.redo_structural_ops.clear();

        // 3. 在第 0 行前插入 1 行（有 undo_id）：共享作者字典（零 String 克隆），且活动 map 强引用计数保持为 1
        let authors_ptr_before = Arc::as_ptr(&app.doc.audit.audit_state.dirty_cell_authors.authors);
        app.wb.sheets[0].apply_structural(&sheetcore::structural::Structural::InsertRows { at: 0, n: 1 });
        app.audit_note_structural(
            None,
            0,
            &sheetcore::structural::Structural::InsertRows { at: 0, n: 1 },
            Some(9002),
        );
        assert_eq!(
            Arc::as_ptr(&app.doc.audit.audit_state.dirty_cell_authors.authors),
            authors_ptr_before,
            "结构平移必须共享作者字典，不得克隆任何 AuditAuthor 字符串"
        );
        assert_eq!(
            Arc::strong_count(&app.doc.audit.audit_state.dirty_cell_authors),
            1,
            "结构平移后当前活动 dirty_cell_authors 强引用计数应为 1，避免下一次编辑触发 CoW 整表克隆"
        );
        assert_eq!(
            app.doc.audit.audit_state.dirty_cell_authors.get(&(sid, 1, 1)),
            Some(&guest)
        );
        assert_eq!(
            app.doc.audit.audit_state.dirty_cell_authors.get(&(sid, 2, 1)),
            Some(&guest)
        );

        // 4. 删除第 1 行（会删除移到第 1 行的 A2/B2），再 Ctrl+Z 撤销恢复访客归属，再 Ctrl+Y 重做
        app.audit_note_structural(
            None,
            0,
            &sheetcore::structural::Structural::DeleteRows { at: 1, n: 1 },
            Some(9003),
        );
        assert_eq!(app.doc.audit.audit_state.dirty_cell_authors.len(), 2);
        assert_eq!(app.doc.audit.audit_state.dirty_cell_authors.get(&(sid, 1, 1)), Some(&guest));

        app.audit_on_undo(9003);
        assert_eq!(app.doc.audit.audit_state.dirty_cell_authors.len(), 4);
        assert_eq!(app.doc.audit.audit_state.dirty_cell_authors.get(&(sid, 1, 1)), Some(&guest));
        assert_eq!(app.doc.audit.audit_state.dirty_cell_authors.get(&(sid, 2, 1)), Some(&guest));

        app.audit_on_redo(9003);
        assert_eq!(app.doc.audit.audit_state.dirty_cell_authors.len(), 2);
        app.audit_on_undo(9003);
        app.doc.audit.audit_state.redo_structural_ops.clear();

        // 5. prepare_audit_save_ctx_for 必须 O(1) 共享 Arc（零 UI 线程 HashMap 克隆），且后台保存精确归属双作者
        app.wb.dirty = true;
        SheetApp::prepare_audit_save_ctx_for(
            &app.wb,
            &app.doc.audit.audit_state,
            &mut app.tasks,
            None,
            &app.app.my_name,
            &mut app.app.audit_keypair,
            app.doc.audit.rev.len(),
        );
        let ctx_arc = app
            .tasks
            .next_audit_ctx
            .as_ref()
            .expect("应生成 AuditSaveContext");
        assert!(
            Arc::ptr_eq(&ctx_arc.cell_attributions, &app.doc.audit.audit_state.dirty_cell_authors),
            "AuditSaveContext 必须通过 Arc::clone 零拷贝共享 dirty_cell_authors"
        );

        app.save(false);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.has_pending_save() && Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(Duration::from_millis(10));
        }

        let reopened = sheetcore::xlsx::load(&file).unwrap();
        let log = reopened.audit.log.as_ref().expect("重开后应保留审计日志");
        assert_eq!(log.head_seq(), 2);
        let b2_blame = log.lookup_blame("Sheet1", 1, 1).expect("B2 必须有访客归属");
        assert_eq!(
            b2_blame.author.pubkey_hex,
            guest.pubkey_hex,
            "插行并保存后 B2 必须精确归属访客李四"
        );
        let b3_blame = log.lookup_blame("Sheet1", 2, 1).expect("B3 必须有访客归属");
        assert_eq!(
            b3_blame.author.pubkey_hex,
            guest.pubkey_hex,
            "插行并保存后 B3 必须精确归属访客李四"
        );
        let a2_blame = log.lookup_blame("Sheet1", 1, 0).expect("A2 必须有宿主归属");
        assert_eq!(
            a2_blame.author.display_name,
            "宿主张三",
            "插行并保存后 A2 必须精确归属宿主张三"
        );
    }

    #[test]
    fn guest_audit_sync_burst_coalesces_to_latest_discards_stale_and_detects_tampering() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Condvar, Mutex};

        let _env = crate::test_env::TestEnv::new("audit-sync-guest-coalesce");
        let host_kp = generate_keypair().unwrap();
        let host_author = audit_store::current_author("宿主", &host_kp);

        // Build a 5-commit valid audit chain (#1..=#5) plus one cryptographically tampered chain.
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: None,
            },
        );
        let mut log = AuditLog::enable(&wb, host_author.clone(), &host_kp, 1_700_000_000_000)
            .expect("enable audit");
        let mut payloads: Vec<String> = Vec::with_capacity(5);
        payloads.push(log.encode_base64().unwrap());

        for seq in 2..=5u64 {
            wb.sheets[0].set(
                0,
                0,
                Cell {
                    value: Value::Number(seq as f64),
                    formula: None,
                },
            );
            let delta = sheetcore::audit::PendingAuditDelta::default();
            log.append_commit(
                &wb,
                host_author.clone(),
                &host_kp,
                "自动保存",
                &delta,
                &[],
                None,
                1_700_000_000_000 + seq * 1000,
            )
            .expect("append commit");
            payloads.push(log.encode_base64().unwrap());
        }

        let mut tampered_log = log.clone();
        Arc::make_mut(tampered_log.commits.last_mut().unwrap()).sig_hex = "00".repeat(64);
        let tampered_payload = tampered_log.encode_base64().unwrap();

        // Prepare guest SheetApp aligned to latest workbook state #5.
        let mut guest = SheetApp::new_with_context(&egui::Context::default(), None);
        guest.wb = wb.clone();
        guest.wb.dirty = false;
        guest.doc_gen = 7;

        // Deterministic gate: pause worker #1 inside before_verify_hook until payloads #2..#5 arrive.
        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let gate_cb = Arc::clone(&gate);
        let armed_once = Arc::new(AtomicBool::new(false));
        let armed_cb = Arc::clone(&armed_once);
        {
            let (lock, _) = &*guest.doc.audit.audit_state.audit_sync_verifier.worker;
            lock.lock().unwrap().before_verify_hook = Some(Arc::new(move |_gen| {
                if !armed_cb.swap(true, Ordering::SeqCst) {
                    let (m, cv) = &*gate_cb;
                    let mut st = m.lock().unwrap();
                    st.0 = true; // worker #1 has entered
                    cv.notify_all();
                    while !st.1 {
                        st = cv.wait(st).unwrap();
                    }
                }
            }));
        }

        // 1. Dispatch payload #1 -> enters single worker and blocks at gate.
        guest.on_receive_audit_sync(&payloads[0]);
        assert!(guest.tasks.audit_sync_rx.is_some());
        {
            let (m, cv) = &*gate;
            let mut st = m.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !st.0 {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "worker #1 must start promptly");
                let (next, _) = cv.wait_timeout(st, rem).unwrap();
                st = next;
            }
        }

        // 2. Burst payloads #2, #3, #4, #5 while worker #1 is busy:
        //    must NOT clone workbook or spawn extra workers; intermediate #2..#4 overwrite single pending slot.
        for payload in &payloads[1..] {
            guest.on_receive_audit_sync(payload);
        }
        assert_eq!(
            guest.doc.audit.audit_state.audit_sync_verifier.wb_clones, 1,
            "burst while busy must defer wb.clone() until single worker is free"
        );
        assert_eq!(
            guest
                .doc
                .audit
                .audit_state
                .audit_sync_verifier
                .coalesced_overwrites,
            3,
            "#3, #4, #5 must overwrite intermediate pending payloads (#2, #3, #4)"
        );

        // Release worker #1 and poll until the coalesced #5 finishes.
        {
            let (m, cv) = &*gate;
            let mut st = m.lock().unwrap();
            st.1 = true;
            cv.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            guest.poll_audit_async();
            if guest.tasks.audit_sync_rx.is_none()
                && !guest
                    .doc
                    .audit
                    .audit_state
                    .audit_sync_verifier
                    .has_pending()
                && guest
                    .wb
                    .audit
                    .log
                    .as_ref()
                    .is_some_and(|l| l.head_seq() == 5)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let applied = guest
            .wb
            .audit
            .log
            .as_ref()
            .expect("coalesced latest AuditSync #5 must be applied");
        assert_eq!(applied.head_seq(), 5);
        assert_eq!(
            guest
                .doc
                .audit
                .audit_state
                .verification
                .as_ref()
                .map(|v| v.severity),
            Some(AuditSeverity::Verified)
        );
        assert_eq!(
            guest.doc.audit.audit_state.audit_sync_verifier.wb_clones, 2,
            "only #1 (initial) and #5 (coalesced latest) may clone Workbook"
        );
        {
            let (lock, _) = &*guest.doc.audit.audit_state.audit_sync_verifier.worker;
            let st = lock.lock().unwrap();
            assert_eq!(st.max_in_flight, 1, "at most 1 verification in flight at any time");
            assert_eq!(st.worker_spawns, 1, "must reuse the single bounded worker thread");
            assert_eq!(
                st.executed_runs, 2,
                "intermediate #2..#4 must be dropped without ever running verification"
            );
        }

        // 3. Duplicate #5 on clean unchanged workbook is suppressed in O(1) with zero extra clones/runs.
        guest.on_receive_audit_sync(&payloads[4]);
        assert!(guest.tasks.audit_sync_rx.is_none());
        assert_eq!(guest.doc.audit.audit_state.audit_sync_verifier.wb_clones, 2);

        // 4. Tampered AuditSync MUST still be verified and rejected without overwriting valid log #5.
        guest.status.clear();
        guest.on_receive_audit_sync(&tampered_payload);
        assert!(guest.tasks.audit_sync_rx.is_some());
        let deadline = Instant::now() + Duration::from_secs(10);
        while guest.tasks.audit_sync_rx.is_some() && Instant::now() < deadline {
            guest.poll_audit_async();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            guest.tasks.audit_sync_rx.is_none(),
            "tampered verification must finish promptly"
        );
        assert!(
            guest.status.contains("已拒绝"),
            "tampered AuditSync must report rejection status, got: {}",
            guest.status
        );
        assert_eq!(
            guest.wb.audit.log.as_ref().map(|l| l.head_seq()),
            Some(5),
            "tampered AuditSync must not clobber previously verified log"
        );

        // 5. Stale result from a superseded doc_uid (closed/replaced tab) MUST be discarded cleanly.
        let (stale_tx, stale_rx) = std::sync::mpsc::channel();
        guest.tasks.audit_sync_rx = Some(stale_rx);
        let stale_doc_uid = guest.doc_uid + 999;
        let stale_log = Arc::new(AuditLog::decode_base64(&payloads[0]).unwrap());
        let stale_wb = Arc::new(wb.clone());
        stale_tx
            .send(crate::document_tasks::AuditSyncAsyncResult {
                doc_uid: stale_doc_uid,
                doc_gen: guest.doc_gen,
                event_seq: 0,
                verified: Some((stale_log, None, Some(stale_wb))),
            })
            .unwrap();
        guest.poll_audit_async();
        assert!(guest.tasks.audit_sync_rx.is_none());
        assert_eq!(
            guest.wb.audit.log.as_ref().map(|l| l.head_seq()),
            Some(5),
            "stale AuditSync result from another doc_uid must be discarded"
        );
        assert!(
            guest
                .doc
                .audit
                .audit_state
                .audit_sync_verifier
                .stale_discards
                >= 1
        );
    }

    #[test]
    fn audit_save_completion_detaches_large_dirty_cell_authors_in_o1_avoids_ui_clone_and_strips_baseline() {
        use std::sync::atomic::Ordering;

        let _env = crate::test_env::TestEnv::new("audit-save-completion-o1-cleanup");
        let kp = sheetcore::audit::generate_keypair().unwrap();
        let host_author = AuditAuthor {
            display_name: "Host".into(),
            os_user: "h".into(),
            machine: "m1".into(),
            pubkey_hex: kp.pubkey_hex.clone(),
        };
        let guest_kp = sheetcore::audit::generate_keypair().unwrap();
        let guest_author = AuditAuthor {
            display_name: "Guest".into(),
            os_user: "g".into(),
            machine: "m2".into(),
            pubkey_hex: guest_kp.pubkey_hex.clone(),
        };

        let mut wb = Workbook::new_blank();
        let sid = wb.sheets[0].identity;
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        let style_id = wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        wb.sheets[0].set_style(0, 0, style_id);
        let init_log = AuditLog::enable(&wb, host_author.clone(), &kp, 1_700_000_000_000).unwrap();
        init_log.bind_workbook_sheets(&mut wb);
        wb.audit.log = Some(Arc::new(init_log));

        // 1. `into_audit_baseline_arc` strips heavy non-audit fields (styles/base_package/etc.)
        //    while preserving exact `workbook_state_hash` and `encryption` metadata parity
        //    (no bogus "设置工作簿打开密码" diff entries on encrypted audited workbooks).
        wb.encryption = Some(sheetcore::crypto::EncryptionSettings {
            password: "secret".into(),
            spin: 100_000,
        });
        let orig_hash = sheetcore::audit::workbook_state_hash(&wb);
        let stripped_base = into_audit_baseline_arc(wb.clone());
        assert_eq!(sheetcore::audit::workbook_state_hash(&stripped_base), orig_hash);
        assert!(stripped_base.base_package.is_none());
        assert!(stripped_base.sheets[0].styles.is_empty());
        assert!(stripped_base.encryption.is_some());
        let enc_diff = sheetcore::audit::compute_net_diff(
            &stripped_base,
            &wb,
            &host_author,
            &HashMap::new(),
            &[],
        );
        assert!(
            enc_diff.bulk_ops.is_empty() && enc_diff.is_empty(),
            "encrypted workbook baseline must emit 0 spurious password-change audit ops, got {:?}",
            enc_diff.bulk_ops
        );
        wb.encryption = None;

        // 1b. Empty top layer + non-empty `base` MUST preserve `slot.id` across `fork_or_mut`
        //     so `detach_committed_snapshot` still finds and drops the committed base in O(1).
        {
            let mut layered = Arc::new(DirtyCellAuthors::default());
            DirtyCellAuthors::fork_or_mut(&mut layered).insert((sid, 0, 0), &guest_author);
            let _hold_first = Arc::clone(&layered);
            DirtyCellAuthors::fork_or_mut(&mut layered).insert((sid, 0, 1), &host_author);
            // Empty top layer while retaining `base` (e.g. post-`retain` or post-structural shift).
            Arc::make_mut(&mut layered).cells.clear();
            Arc::make_mut(&mut layered).author_counts.clear();
            assert!(layered.has_base() && layered.top_layer_len() == 0 && !layered.is_empty());
            let save_hold = Arc::clone(&layered);
            let saved_id = save_hold.id();
            DirtyCellAuthors::fork_or_mut(&mut layered).insert((sid, 0, 2), &guest_author);
            drop(save_hold);
            assert!(
                !DirtyCellAuthors::detach_committed_snapshot(&mut layered, saved_id),
                "concurrent edit on top layer must remain after detaching committed id"
            );
            assert!(
                !layered.has_base(),
                "committed base with empty top layer must be detached cleanly by saved_id"
            );
            assert_eq!(layered.len(), 1);
            assert_eq!(layered.get(&(sid, 0, 2)), Some(&guest_author));
        }

        let mut audit_state = DocAuditState {
            baseline: Some(Arc::clone(&stripped_base)),
            ..Default::default()
        };

        // 2. Populate 6,000 dirty cell authors (>= LARGE_DIRTY_CELL_AUTHORS_DISPOSAL_LEN)
        //    before starting save.
        {
            let map = DirtyCellAuthors::fork_or_mut(&mut audit_state.dirty_cell_authors);
            let h_idx = map.intern_author(&host_author);
            let g_idx = map.intern_author(&guest_author);
            for r in 0..6_000u32 {
                map.insert_idx((sid, r, 0), if r % 10 == 0 { g_idx } else { h_idx });
            }
        }
        assert_eq!(audit_state.dirty_cell_authors.len(), 6_000);
        assert!(!audit_state.dirty_cell_authors.has_base());

        // 3. prepare_audit_save_ctx_for shares the Arc in O(1) (strong_count becomes 2).
        let mut tasks = DocumentTasks::default();
        let mut kp_cache = Some(kp.clone());
        SheetApp::prepare_audit_save_ctx_for(
            &wb,
            &audit_state,
            &mut tasks,
            None,
            "Host",
            &mut kp_cache,
            1,
        );
        let save_ctx = tasks.next_audit_ctx.take().expect("AuditSaveContext");
        let committed_id = save_ctx.cell_attributions.id();
        assert!(Arc::ptr_eq(&save_ctx.cell_attributions, &audit_state.dirty_cell_authors));
        assert_eq!(Arc::strong_count(&audit_state.dirty_cell_authors), 2);

        // 4. Concurrent cell edit during save forks an O(1) overlay layer without cloning
        //    the 6,000-entry map on the UI thread.
        wb.sheets[0].set(0, 5, Cell { value: Value::Text("concurrent".into()), formula: None });
        wb.dirty = true;
        {
            let map = DirtyCellAuthors::fork_or_mut(&mut audit_state.dirty_cell_authors);
            map.insert((sid, 0, 5), &guest_author);
        }
        assert!(audit_state.dirty_cell_authors.has_base());
        assert_eq!(audit_state.dirty_cell_authors.top_layer_len(), 1);
        assert_eq!(audit_state.dirty_cell_authors.len(), 6_001);
        assert_eq!(audit_state.dirty_cell_authors.get(&(sid, 0, 5)), Some(&guest_author));
        assert_eq!(audit_state.dirty_cell_authors.get(&(sid, 10, 0)), Some(&guest_author));

        // 5. Complete save with `wb.dirty == true` and receipt carrying `committed_id`:
        //    the 6,000-entry base is detached in O(1) and offloaded to disposal, leaving ONLY
        //    the 1 concurrent cell edit (0 scan of the 6,000 committed entries!).
        let disposed_before = DISPOSED_DIRTY_CELL_AUTHORS.load(Ordering::Relaxed);
        let next_base = into_audit_baseline_arc(Workbook::new_blank());
        tasks.last_audit_saved_receipt = Some(crate::document_tasks::AuditSaveReceipt {
            committed_step_seq: 0,
            baseline: Arc::clone(&next_base),
            committed_bulk_seq: 0,
            committed_structural_seq: 0,
            committed_merge_seqs: HashMap::new(),
            committed_attest_seqs: HashMap::new(),
            committed_cell_authors_id: committed_id,
            consumed_external_gap: false,
            cleared_for_xls: false,
            committed_rev_len: 1,
            compacted_this_save: false,
            precomputed_verification: Some(None),
        });
        drop(save_ctx);
        let dummy_path = PathBuf::from("o1_audit_save.xlsx");
        let _ = SheetApp::on_audit_save_completed_for(
            &wb,
            &mut audit_state,
            &mut tasks,
            None,
            &dummy_path,
            Some(&kp.pubkey_hex),
        );
        assert!(
            DISPOSED_DIRTY_CELL_AUTHORS.load(Ordering::Relaxed) >= disposed_before + 1,
            "detached 6,000-entry base must be offloaded off the UI thread"
        );
        assert!(!audit_state.dirty_cell_authors.has_base());
        assert_eq!(audit_state.dirty_cell_authors.len(), 1);
        assert_eq!(audit_state.dirty_cell_authors.get(&(sid, 0, 5)), Some(&guest_author));

        // 6. When `audit_rcpt.is_none()`, `on_audit_save_completed_for` must NOT synchronously
        //    clone `wb` on the UI thread (baseline Arc pointer stays identical!).
        wb.dirty = false;
        let baseline_before = audit_state.baseline.as_ref().map(Arc::as_ptr);
        let _ = SheetApp::on_audit_save_completed_for(
            &wb,
            &mut audit_state,
            &mut tasks,
            None,
            &dummy_path,
            Some(&kp.pubkey_hex),
        );
        assert_eq!(
            audit_state.baseline.as_ref().map(Arc::as_ptr),
            baseline_before,
            "audit_rcpt.is_none() must not synchronously clone wb on UI thread"
        );
        assert!(audit_state.dirty_cell_authors.is_empty());
    }

    #[test]
    fn audit_sync_verifier_shares_single_process_worker_and_collects_heap_across_multiple_tabs() {
        let _env = crate::test_env::TestEnv::new("audit-sync-shared-worker");
        let kp = sheetcore::audit::generate_keypair().unwrap();
        let author = AuditAuthor {
            display_name: "Host".into(),
            os_user: "h".into(),
            machine: "box".into(),
            pubkey_hex: kp.pubkey_hex.clone(),
        };

        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        let style_id = wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        wb.sheets[0].set_style(0, 0, style_id);
        let log = AuditLog::enable(&wb, author, &kp, 1_700_000_000_000).unwrap();
        let payload = log.encode_base64().unwrap();
        let digest = audit_payload_digest(&payload);

        let (spawns_before, collected_before) = shared_audit_verify_stats();
        let mut verifiers: Vec<AuditSyncVerifier> = (0..6).map(|_| AuditSyncVerifier::default()).collect();
        let mut receivers = Vec::with_capacity(6);
        for (i, v) in verifiers.iter_mut().enumerate() {
            let rx = v
                .dispatch(
                    &wb,
                    100 + i as u64,
                    1,
                    0,
                    0,
                    payload.clone(),
                    digest,
                    Some(kp.pubkey_hex.clone()),
                    None,
                )
                .expect("dispatch must succeed");
            receivers.push(rx);
        }

        for (i, rx) in receivers.into_iter().enumerate() {
            let res = rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("shared audit verify worker must complete every tab's verification");
            assert_eq!(res.doc_uid, 100 + i as u64);
            let (verified_log, ver, baseline) = res.verified.expect("payload must verify cleanly");
            assert_eq!(verified_log.head_seq(), 1);
            assert_eq!(ver.map(|v| v.severity), Some(AuditSeverity::Verified));
            let baseline = baseline.expect("clean state must produce verified baseline");
            assert!(
                baseline.sheets[0].styles.is_empty(),
                "verified baseline must strip non-audit visual styles"
            );
        }

        // Wait briefly for the final post-job `collect_current_thread_heap()` counter update.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while shared_audit_verify_stats().1 < collected_before + 6
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let (spawns_after, collected_after) = shared_audit_verify_stats();
        assert!(
            spawns_after.saturating_sub(spawns_before) <= 1,
            "6 tabs must share ONE process-wide cellan-audit-verify worker (spawns delta = {})",
            spawns_after.saturating_sub(spawns_before)
        );
        assert!(
            collected_after >= collected_before + 6,
            "shared audit verify worker must run per-job heap collection after every job"
        );
    }

    #[test]
    fn audit_compaction_notice_fires_only_on_new_rollup_and_cold_archive_stays_exportable() {
        let env = crate::test_env::TestEnv::new("audit-rollup-notice");
        let path = env.path("rollup_twice.xlsx");
        let mut init_wb = Workbook::new_blank();
        init_wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        sheetcore::xlsx::save_atomic(&path, &init_wb).unwrap();

        let wait_open = |app: &mut SheetApp| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.tasks.open_rx.is_some() && Instant::now() < deadline {
                app.poll_open();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(app.tasks.open_rx.is_none(), "打开工作簿超时");
        };
        let wait_save = |app: &mut SheetApp| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.has_pending_save() && Instant::now() < deadline {
                app.poll_save();
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!app.has_pending_save(), "保存工作簿超时");
        };

        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.app.my_name = "王财务".into();
        app.open_path(path.clone());
        wait_open(&mut app);

        app.enable_audit_for_current_workbook();
        app.save(false);
        wait_save(&mut app);

        // Lower max_detailed_commits to 4 so the 5th commit triggers compaction.
        {
            let mut next = (**app.wb.audit.log.as_ref().unwrap()).clone();
            next.max_detailed_commits = 4;
            app.wb.audit.log = Some(Arc::new(next));
        }
        // Saves #2, #3, #4 stay within limit (4 commits, 0 rollups).
        for step in 1..=3u32 {
            app.wb.sheets[0].set(step, 0, Cell { value: Value::Number(step as f64), formula: None });
            app.wb.dirty = true;
            app.save(false);
            wait_save(&mut app);
            assert!(
                !app.status.contains("审计日志已自动滚动折叠"),
                "no compaction toast expected before limit at step {step}: {}",
                app.status
            );
        }
        assert_eq!(app.wb.audit.log.as_ref().unwrap().rollups.len(), 0);

        // Save #5 exceeds max_detailed_commits=4 -> triggers compaction and fires toast ONCE.
        app.wb.sheets[0].set(4, 0, Cell { value: Value::Number(4.0), formula: None });
        app.wb.dirty = true;
        app.save(false);
        wait_save(&mut app);
        let log_after_compact = app.wb.audit.log.as_ref().unwrap().clone();
        assert_eq!(log_after_compact.rollups.len(), 1, "save #5 must add a rollup");
        assert!(
            app.status.contains("审计日志已自动滚动折叠"),
            "compaction save must surface rollup notice, got: {}",
            app.status
        );
        let arch1 = log_after_compact
            .last_compacted
            .clone()
            .expect("last_compacted must remain populated for cold-archive export");
        assert!(log_after_compact.verify_cold_archive(&arch1).valid);

        // Save #6 does NOT add another rollup -> must NOT repeat the compaction notice,
        // and `last_compacted` must stay shared and exportable for the rest of the session.
        app.status.clear();
        app.wb.sheets[0].set(5, 0, Cell { value: Value::Number(5.0), formula: None });
        app.wb.dirty = true;
        app.save(false);
        wait_save(&mut app);
        let log_after_second = app.wb.audit.log.as_ref().unwrap().clone();
        assert_eq!(log_after_second.rollups.len(), 1, "save #6 must not add another rollup");
        assert!(
            !app.status.contains("审计日志已自动滚动折叠"),
            "subsequent non-compacting save must NOT repeat old compaction toast, got: {}",
            app.status
        );
        let arch2 = log_after_second
            .last_compacted
            .clone()
            .expect("cold archive must still be exportable after subsequent saves");
        assert!(
            Arc::ptr_eq(&arch1, &arch2),
            "subsequent save must share Arc<AuditColdArchive> without deep-cloning it"
        );
        let exported_json = serde_json::to_vec_pretty(arch2.as_ref()).unwrap();
        let reimported: AuditColdArchive = serde_json::from_slice(&exported_json).unwrap();
        assert!(
            log_after_second.verify_cold_archive(&reimported).valid,
            "exported cold archive must still verify cryptographically"
        );
        drop(env);
    }

    #[test]
    fn c11_guest_strict_upgrade_on_dirty_workbook_commits_real_diff_and_avoids_double_shift() {
        let env = crate::test_env::TestEnv::new("audit-c11-strict-upgrade");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.my_name = "Host".into();
        app.wb.sheets[0].set(1, 0, Cell { value: Value::Number(100.0), formula: None }); // A2 = 100
        app.enable_audit_for_current_workbook();
        assert_eq!(app.wb.audit.log.as_ref().unwrap().head_seq(), 1);
        assert!(!app.wb.audit.log.as_ref().unwrap().is_strict_tamper_alert());

        // Perform an unsaved structural op (insert row 0 -> A2 moves to A3) + a guest cell edit
        // at B3 (row 2, col 1) + a bulk format op.
        let ins_op = sheetcore::structural::Structural::InsertRows { at: 0, n: 1 };
        sheetcore::structural::apply_structural_wb(&mut app.wb, 0, &ins_op);
        app.audit_note_structural(None, 0, &ins_op, Some(7001));
        assert_eq!(app.wb.sheets[0].value(2, 0), Value::Number(100.0));

        let guest_kp = sheetcore::audit::generate_keypair().unwrap();
        let guest_author = AuditAuthor {
            display_name: "李四".into(),
            os_user: "lisi".into(),
            machine: "PC-2".into(),
            pubkey_hex: guest_kp.pubkey_hex.clone(),
        };
        app.wb.sheets[0].set(2, 1, Cell { value: Value::Number(777.0), formula: None });
        let sid = app.wb.sheets[0].identity;
        DirtyCellAuthors::fork_or_mut(&mut app.doc.audit.audit_state.dirty_cell_authors)
            .insert((sid, 2, 1), &guest_author);
        // Attach a valid peer attestation for guest's B3=777 edit so C11 also verifies
        // co-signer forwarding & clearing (producing strict `Verified` with zero warnings).
        {
            let log_ref = app.wb.audit.log.as_ref().unwrap();
            let guest_cells = vec![(
                "Sheet1".to_string(),
                2u32,
                1u32,
                sheetcore::audit::AuditSnap::Empty,
                sheetcore::audit::AuditSnap::Num(777.0),
            )];
            let g_digest = sheetcore::audit::author_contribution_digest(
                &log_ref.doc_id,
                log_ref.head_seq(),
                &guest_cells,
            );
            let g_sig = guest_kp.sign_digest(&g_digest).unwrap();
            let g_hex: String = g_digest.iter().map(|b| format!("{b:02x}")).collect();
            app.doc.audit.audit_state.record_peer_attestation(
                2,
                sheetcore::audit::PeerAttestationInput {
                    author: guest_author.clone(),
                    changes_digest: g_hex,
                    sig_hex: g_sig,
                    attested_by_peer: true,
                },
            );
        }
        app.doc.audit.audit_state.push_bulk_op(
            None,
            Some(sid),
            app.wb.sheets[0].name.clone(),
            guest_author.clone(),
            "格式变更",
            "加粗 B3",
        );

        // Upgrade via guest request while dirty: MUST record real diff & settle all pending buffers.
        let upgraded = app
            .handle_guest_audit_mode_request("李四", true)
            .expect("strict upgrade on dirty workbook must succeed");
        assert!(upgraded.is_strict_tamper_alert());
        assert_eq!(upgraded.head_seq(), 2);
        assert_eq!(
            upgraded.verify_against_workbook(&app.wb).severity,
            AuditSeverity::Verified
        );

        // Commit #2 must include B3=777 attributed to Guest AND the InsertRows structural op (not empty!).
        let c2 = upgraded.head().unwrap();
        assert!(
            c2.cells.iter().any(|c| c.row == 2 && c.col == 1
                && upgraded.author_of(c.author_idx).is_some_and(|a| a.display_name == "李四")),
            "C11: dirty guest cell edit B3=777 must NOT be laundered out of commit #2"
        );
        assert!(
            c2.bulk_ops.iter().any(|b| b.kind == "结构变更"),
            "C11: pending structural op must be committed in #2"
        );
        assert!(
            c2.bulk_ops.iter().any(|b| b.kind == "格式变更" && b.summary == "加粗 B3"),
            "C11: pending bulk format op must be committed in #2"
        );

        // All dirty/pending buffers must be settled so next save never double-shifts!
        assert!(app.doc.audit.audit_state.pending_structural_ops.is_empty());
        assert!(app.doc.audit.audit_state.dirty_cell_authors.is_empty());
        assert!(app.doc.audit.audit_state.dirty_bulk_ops.is_empty());
        assert!(app.doc.audit.audit_state.peer_attestations.is_empty());
        assert!(
            app.doc.audit.audit_state.saved_structural_ops.iter().any(|o| o.undo_id == Some(7001)),
            "committed undoable structural op must move to saved_structural_ops"
        );

        // Saving to disk next must NOT double-shift or emit duplicate structural ops.
        let path = env.path("c11_after_upgrade.xlsx");
        app.wb.path = Some(path.clone());
        app.wb.dirty = true;
        app.save(false);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while app.tasks.saving.is_some() && std::time::Instant::now() < deadline {
            app.poll_save();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let disk = sheetcore::xlsx::load(&path).unwrap();
        let disk_log = disk.audit.log.as_ref().expect("audit log persisted");
        assert_eq!(disk_log.head_seq(), 2, "clean follow-up save must not append duplicate structural commit");
        assert!(disk_log.is_strict_tamper_alert());
        assert_eq!(disk_log.verify_against_workbook(&disk).severity, AuditSeverity::Verified);
        drop(env);
    }

    #[test]
    fn h16_audit_sync_with_dirty_concurrent_wb_does_not_poison_baseline_or_wipe_authors() {
        let env = crate::test_env::TestEnv::new("audit-h16-concurrent-sync");
        let ctx = egui::Context::default();
        let kp = sheetcore::audit::generate_keypair().unwrap();
        let host_author = AuditAuthor {
            display_name: "Host".into(),
            os_user: "h".into(),
            machine: "m1".into(),
            pubkey_hex: kp.pubkey_hex.clone(),
        };
        let guest_kp = sheetcore::audit::generate_keypair().unwrap();
        let guest_author = AuditAuthor {
            display_name: "Guest".into(),
            os_user: "g".into(),
            machine: "m2".into(),
            pubkey_hex: guest_kp.pubkey_hex.clone(),
        };

        let mut base_wb = Workbook::new_blank();
        base_wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        let mut log = AuditLog::enable(&base_wb, host_author.clone(), &kp, 1_700_000_000_000).unwrap();

        let mut host_v2 = base_wb.clone();
        host_v2.sheets[0].set(0, 0, Cell { value: Value::Number(20.0), formula: None });
        let diff = sheetcore::audit::compute_net_diff(&base_wb, &host_v2, &host_author, &HashMap::new(), &[]);
        log.append_commit(&host_v2, host_author.clone(), &kp, "保存", &diff, &[], None, 1_700_000_060_000)
            .unwrap();
        let payload_v2 = log.encode_base64().unwrap();

        let mut guest = SheetApp::new_with_context(&ctx, None);
        guest.wb = host_v2.clone();
        guest.doc.audit.audit_state.baseline = Some(Arc::new(base_wb.clone()));
        // Guest has an uncommitted local concurrent edit C1 = 555 that is NOT in commit #2.
        let sid = guest.wb.sheets[0].identity;
        guest.wb.sheets[0].set(0, 2, Cell { value: Value::Number(555.0), formula: None });
        guest.wb.dirty = true;
        DirtyCellAuthors::fork_or_mut(&mut guest.doc.audit.audit_state.dirty_cell_authors)
            .insert((sid, 0, 2), &guest_author);

        guest.on_receive_audit_sync(&payload_v2);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while guest.tasks.audit_sync_rx.is_some() && std::time::Instant::now() < deadline {
            guest.poll_audit_async();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(guest.tasks.audit_sync_rx.is_none());
        // Log must advance to #2, while dirty `wb_snap` must NOT replace `baseline` or wipe `dirty_cell_authors`.
        assert_eq!(guest.wb.audit.log.as_ref().map(|l| l.head_seq()), Some(2));
        assert_eq!(
            guest.doc.audit.audit_state.baseline.as_deref().unwrap().sheets[0].value(0, 2),
            Value::Empty,
            "H16: dirty concurrent wb_snap must NOT poison guest baseline"
        );
        assert_eq!(
            guest.doc.audit.audit_state.dirty_cell_authors.get(&(sid, 0, 2)),
            Some(&guest_author),
            "H16: uncommitted dirty_cell_authors must NOT be wiped on mismatched AuditSync"
        );

        // Once guest's workbook matches commit #2 cleanly, AuditSync advances baseline cleanly.
        guest.wb = host_v2.clone();
        guest.wb.dirty = false;
        guest.on_receive_audit_sync(&payload_v2);
        let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while guest.tasks.audit_sync_rx.is_some() && std::time::Instant::now() < deadline2 {
            guest.poll_audit_async();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            guest.doc.audit.audit_state.baseline.as_deref().unwrap().sheets[0].value(0, 0),
            Value::Number(20.0),
            "clean matching AuditSync must advance baseline"
        );
        assert!(guest.doc.audit.audit_state.dirty_cell_authors.is_empty());
        drop(env);
    }

    #[test]
    fn h17_large_batch_over_200_cells_attributes_all_cells_and_syncs_undo_steps() {
        let env = crate::test_env::TestEnv::new("audit-h17-large-batch");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.my_name = "Alice".into();
        app.enable_audit_for_current_workbook();
        let sid = app.wb.sheets[0].identity;

        // 1. CoW batch modifying 350 cells (>200 revision sample cap): ALL 350 must be attributed!
        let before_sheet = app.wb.sheets[0].clone();
        let mut sample = Vec::with_capacity(sheetcore::revision::MAX_CELLS);
        for r in 0..350u32 {
            let after = Cell { value: Value::Number(r as f64 + 1.0), formula: None };
            if sample.len() < sheetcore::revision::MAX_CELLS {
                sample.push(sheetcore::undo::CellDelta {
                    dynamic: None,
                    sheet: 0,
                    row: r,
                    col: 0,
                    before: Cell::default(),
                    after: after.clone(),
                    before_style: 0,
                    after_style: 0,
                });
            }
            app.wb.sheets[0].set(r, 0, after);
        }
        assert_eq!(sample.len(), sheetcore::revision::MAX_CELLS);
        let entry_id = app
            .commit_cow_batch_tx(
                "大批量填充",
                0,
                &before_sheet,
                (0, 0, 0),
                sheetcore::tx::RecalcScope::None,
                false,
            )
            .expect("CoW batch must push undo entry");
        app.record_cow_batch_revision_and_audit("大批量填充", 0, &before_sheet, &sample, 350);

        assert_eq!(
            app.doc.audit.audit_state.dirty_cell_authors.len(),
            350,
            "H17: all 350 modified cells (not just 200-cell sample) must be attributed"
        );
        assert!(app.doc.audit.audit_state.dirty_cell_authors.get(&(sid, 349, 0)).is_some());
        assert!(
            app.doc.audit.audit_state.pending_steps.iter().any(|s| s.undo_id == Some(entry_id)),
            "H17: undo step must be pushed BEFORE audit sync so pending_steps captures entry_id"
        );

        // 2. Style-only CoW batch (>200 cells) gets matching `undo_id` so Ctrl+Z pops it cleanly.
        let before_style_sheet = app.wb.sheets[0].clone();
        let bold_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            ..Default::default()
        });
        let mut style_sample = Vec::with_capacity(sheetcore::revision::MAX_CELLS);
        for r in 0..250u32 {
            app.wb.sheets[0].set_style(r, 1, bold_sid);
            if style_sample.len() < sheetcore::revision::MAX_CELLS {
                style_sample.push(sheetcore::undo::CellDelta {
                    dynamic: None,
                    sheet: 0,
                    row: r,
                    col: 1,
                    before: Cell::default(),
                    after: Cell::default(),
                    before_style: 0,
                    after_style: bold_sid,
                });
            }
        }
        let style_entry_id = app
            .commit_cow_batch_tx(
                "批量样式",
                0,
                &before_style_sheet,
                (0, 0, 1),
                sheetcore::tx::RecalcScope::None,
                false,
            )
            .expect("style CoW batch must push undo entry");
        app.record_cow_batch_revision_and_audit("批量样式", 0, &before_style_sheet, &style_sample, 250);
        assert_eq!(
            app.doc.audit.audit_state.dirty_bulk_ops.last().and_then(|b| b.undo_id),
            Some(style_entry_id),
            "H17: style-only CoW batch bulk op must tag the newly pushed undo_id"
        );

        // 3. `audit_sync_undo_steps_for` syncs an unsynced undo entry prior to `prepare_audit_save_ctx_for`.
        app.wb.sheets[0].set(0, 5, Cell { value: Value::Number(99.0), formula: None });
        app.undo.push(sheetcore::undo::Action {
            label: "未同步步骤".into(),
            deltas: vec![sheetcore::undo::CellDelta {
                dynamic: None,
                sheet: 0,
                row: 0,
                col: 5,
                before: Cell::default(),
                after: Cell { value: Value::Number(99.0), formula: None },
                before_style: 0,
                after_style: 0,
            }],
            focus: (0, 0, 5),
            merges: None,
            snap_before: None,
            snap_after: None,
            by_site: 0,
            pictures: None,
            shapes: None,
            refresh_sizes: None,
        });
        let extra_id = app.undo.top_undo_id().expect("pushed unsynced undo entry");
        assert!(!app.doc.audit.audit_state.pending_steps.iter().any(|s| s.undo_id == Some(extra_id)));
        SheetApp::audit_sync_undo_steps_for(
            &app.wb,
            &app.undo,
            &mut app.doc.audit.audit_state,
            &app.app.my_name,
            app.app.audit_keypair.as_ref(),
        );
        assert!(app.doc.audit.audit_state.pending_steps.iter().any(|s| s.undo_id == Some(extra_id)));

        // 4. Direct `commit_cow_batch_tx` (WITHOUT `record_cow_batch_revision_and_audit`, e.g.
        //    `clear_rects(ClearContents)` / sparse paste / Excel paste / Paste Special) MUST
        //    overwrite prior remote `dirty_cell_authors` across >200 cells and sync undo steps.
        let guest_kp = sheetcore::audit::generate_keypair().unwrap();
        let guest_author = AuditAuthor {
            display_name: "GuestBatch".into(),
            os_user: "guest".into(),
            machine: "PC-G".into(),
            pubkey_hex: guest_kp.pubkey_hex.clone(),
        };
        let host_author = app.my_audit_author().unwrap();
        {
            let map = DirtyCellAuthors::fork_or_mut(&mut app.doc.audit.audit_state.dirty_cell_authors);
            for r in 0..300u32 {
                map.insert((sid, r, 0), &guest_author);
            }
        }
        let before_direct_clear = app.wb.sheets[0].clone();
        for r in 0..300u32 {
            app.wb.sheets[0].set(r, 0, Cell::default());
        }
        let direct_id = app
            .commit_cow_batch_tx(
                "清除内容",
                0,
                &before_direct_clear,
                (0, 0, 0),
                sheetcore::tx::RecalcScope::None,
                false,
            )
            .expect("direct CoW clear must push undo entry");
        for r in [0u32, 199, 200, 299] {
            assert_eq!(
                app.doc.audit.audit_state.dirty_cell_authors.get(&(sid, r, 0)),
                Some(&host_author),
                "H17: direct commit_cow_batch_tx must overwrite stale guest author at row {r}"
            );
        }
        assert!(
            app.doc.audit.audit_state.pending_steps.iter().any(|s| s.undo_id == Some(direct_id)),
            "H17: direct commit_cow_batch_tx must sync undo step"
        );
        drop(env);
    }

    #[test]
    fn h18_undo_preserves_remote_authors_pops_interleaved_bulk_and_tracks_local_merges() {
        let env = crate::test_env::TestEnv::new("audit-h18-undo-and-merge");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.my_name = "Host".into();
        app.enable_audit_for_current_workbook();
        let sid = app.wb.sheets[0].identity;

        let host_author = app.my_audit_author().unwrap();
        let remote_kp = sheetcore::audit::generate_keypair().unwrap();
        let remote_author = AuditAuthor {
            display_name: "RemotePeer".into(),
            os_user: "peer".into(),
            machine: "PC-R".into(),
            pubkey_hex: remote_kp.pubkey_hex.clone(),
        };

        // (a) Structural undo MUST shift newer remote edits inversely AND restore deleted-band entries
        //     instead of blindly restoring `prev_dirty_cell_authors` (which wiped newer remote edits).
        {
            let map = DirtyCellAuthors::fork_or_mut(&mut app.doc.audit.audit_state.dirty_cell_authors);
            map.insert((sid, 4, 0), &host_author); // A5 = Host
            map.insert((sid, 1, 1), &remote_author); // B2 (inside deleted row 2) = RemotePeer
        }
        let del_row2 = sheetcore::structural::Structural::DeleteRows { at: 1, n: 1 };
        app.audit_note_structural(None, 0, &del_row2, Some(8001));
        assert_eq!(app.doc.audit.audit_state.dirty_cell_authors.get(&(sid, 3, 0)), Some(&host_author));
        assert_eq!(app.doc.audit.audit_state.dirty_cell_authors.get(&(sid, 1, 1)), None);

        // Remote peer edits C10 (row 9, col 2) AFTER host's DeleteRows.
        DirtyCellAuthors::fork_or_mut(&mut app.doc.audit.audit_state.dirty_cell_authors)
            .insert((sid, 9, 2), &remote_author);

        app.audit_on_undo(8001);
        assert_eq!(
            app.doc.audit.audit_state.dirty_cell_authors.get(&(sid, 10, 2)),
            Some(&remote_author),
            "H18a: newer remote edit C10 must shift to C11 and survive structural undo"
        );
        assert_eq!(
            app.doc.audit.audit_state.dirty_cell_authors.get(&(sid, 4, 0)),
            Some(&host_author),
            "H18a: A4 must shift back to A5"
        );
        assert_eq!(
            app.doc.audit.audit_state.dirty_cell_authors.get(&(sid, 1, 1)),
            Some(&remote_author),
            "H18a: deleted-row entry B2 must be restored from prev snapshot"
        );

        // (b) Interleaved remote bulk op after local bulk op: undo must scan via rposition, not .last().
        app.doc.audit.audit_state.push_bulk_op(
            Some(8002),
            Some(sid),
            app.wb.sheets[0].name.clone(),
            host_author.clone(),
            "格式变更",
            "本地加粗",
        );
        app.doc.audit.audit_state.push_bulk_op(
            None,
            Some(sid),
            app.wb.sheets[0].name.clone(),
            remote_author.clone(),
            "格式变更",
            "远端边框",
        );
        app.audit_on_undo(8002);
        assert!(
            !app.doc.audit.audit_state.dirty_bulk_ops.iter().any(|b| b.undo_id == Some(8002)),
            "H18b: undone local bulk op must be removed even when followed by a remote bulk op"
        );
        assert!(
            app.doc.audit.audit_state.dirty_bulk_ops.iter().any(|b| b.summary == "远端边框"),
            "H18b: intervening remote bulk op must remain intact"
        );

        // (c) Local merge commits through `commit_cell_action_tx` MUST populate `dirty_merge_authors`,
        //     and `apply_undo` MUST attribute touched cells & merge changes.
        let before_merges = app.wb.sheets[0].merges.clone();
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Text("合并".into()), formula: None });
        app.wb.sheets[0].merges.push((0, 0, 1, 1));
        let merge_edit =
            sheetcore::undo::MergeEdit::between(0, &before_merges, &app.wb.sheets[0].merges);
        app.commit_cell_action_tx(
            sheetcore::undo::Action {
                label: "合并单元格".into(),
                deltas: vec![sheetcore::undo::CellDelta {
                    dynamic: None,
                    sheet: 0,
                    row: 0,
                    col: 0,
                    before: Cell::default(),
                    after: Cell { value: Value::Text("合并".into()), formula: None },
                    before_style: 0,
                    after_style: 0,
                }],
                focus: (0, 0, 0),
                merges: merge_edit,
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            true,
            sheetcore::tx::RecalcScope::None,
            false,
        );
        assert!(
            app.doc.audit.audit_state.dirty_merge_authors.contains_key(&(sid, (0, 0, 1, 1))),
            "H18d: local merge must record local author in dirty_merge_authors"
        );

        // Clear dirty maps (simulating post-save state) then run `apply_undo(false)`:
        app.doc.audit.audit_state.dirty_cell_authors = Arc::new(DirtyCellAuthors::default());
        app.doc.audit.audit_state.dirty_merge_authors.clear();
        assert!(app.apply_undo(false));
        assert!(
            app.doc.audit.audit_state.dirty_cell_authors.get(&(sid, 0, 0)).is_some(),
            "H18c: apply_undo must record touched cell in dirty_cell_authors"
        );
        assert!(
            app.doc.audit.audit_state.dirty_merge_authors.contains_key(&(sid, (0, 0, 1, 1))),
            "H18c: apply_undo must record merge change in dirty_merge_authors"
        );
        drop(env);
    }

    #[test]
    fn m6_pending_bulk_op_resolves_live_sheet_id_after_rename_and_recreate() {
        let env = crate::test_env::TestEnv::new("audit-m6-bulk-sheet-id");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.my_name = "Alice".into();
        app.enable_audit_for_current_workbook();

        // Record a style bulk op on Sheet1 (identity = id0).
        let id0 = app.wb.sheets[0].identity;
        app.audit_note_style_rects("设置百分比", 0, &[(0, 0, 9, 0)], Some(9001));
        assert_eq!(app.doc.audit.audit_state.dirty_bulk_ops.last().unwrap().sheet_id, Some(id0));

        // Rename original Sheet1 -> "历史表" and create a NEW sheet named "Sheet1".
        app.wb.sheets[0].name = "历史表".into();
        app.wb.sheets.push(sheetcore::model::Sheet::new("Sheet1"));

        let mut tasks = DocumentTasks::default();
        let mut kp_cache = app.app.audit_keypair.clone();
        SheetApp::prepare_audit_save_ctx_for(
            &app.wb,
            &app.doc.audit.audit_state,
            &mut tasks,
            None,
            &app.app.my_name,
            &mut kp_cache,
            0,
        );
        let save_ctx = tasks.next_audit_ctx.take().expect("AuditSaveContext");
        assert!(
            save_ctx
                .bulk_ops
                .iter()
                .any(|(sname, _, kind, _)| sname == "历史表" && kind == "格式变更"),
            "M6: bulk op must resolve via sheet_id to live renamed sheet '历史表', got: {:?}",
            save_ctx.bulk_ops.iter().map(|(s, _, k, _)| (s, k)).collect::<Vec<_>>()
        );
        assert!(
            !save_ctx.bulk_ops.iter().any(|(sname, _, _, _)| sname == "Sheet1"),
            "M6: bulk op must NOT misattribute to newly recreated 'Sheet1'"
        );

        // Edge case: deleting original sheet while new "Sheet1" exists must still disambiguate.
        app.wb.sheets.remove(0);
        assert_eq!(app.wb.sheets[0].name, "Sheet1");
        let resolved = resolve_bulk_op_sheet_name(
            &app.wb,
            app.doc.audit.audit_state.dirty_bulk_ops.last().unwrap(),
        );
        assert_eq!(resolved, "Sheet1 (已删除)");
        drop(env);
    }

    #[test]
    fn h19_audit_ui_renders_multibyte_doc_id_and_hashes_without_panic() {
        let env = crate::test_env::TestEnv::new("save-ocr-h19-audit-ui");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.app.my_name = "财务复核".into();
        app.enable_audit_for_current_workbook();

        let kp = app.ensure_audit_keypair().unwrap();
        let author = audit_store::current_author(&app.app.my_name, &kp);
        let mut log = sheetcore::audit::AuditLog::enable_with_policy(
            &app.wb,
            author.clone(),
            &kp,
            1_700_000_000_000,
            false,
        )
        .unwrap();
        // Inject multi-byte UTF-8 values whose byte offsets 8, 12, 14, 16 fall mid-character.
        log.doc_id = "财务总账审计标识二零二五".into();
        let mut c2 = (*log.commits[0]).clone();
        c2.seq = 2;
        c2.commit_hash = "提交哈希甲乙丙丁戊己庚辛壬癸子丑".into();
        c2.state_hash = "状态根哈希甲乙丙丁戊己庚辛壬癸".into();
        c2.bulk_ops.push(sheetcore::audit::AuditBulkOp {
            sheet_idx: 0,
            author_idx: 0,
            kind: "手动调整".into(),
            summary: "测试".into(),
            range_digest: String::new(),
        });
        log.commits.push(Arc::new(c2.clone()));
        log.rollups.push(sheetcore::audit::AuditRollup {
            from_seq: 1,
            to_seq: 1,
            from_ts_ms: 1_700_000_000_000,
            to_ts_ms: 1_700_000_000_000,
            prev_anchor_hash: "首提交哈希甲乙丙丁戊己".into(),
            anchor_hash: "末提交哈希甲乙丙丁戊己".into(),
            commit_merkle_root: "默克尔根哈希甲乙丙丁戊己庚辛".into(),
            author_counts: vec![(0, 3)],
            total_cell_changes: 3,
            compacted_by_idx: 0,
            compacted_ts_ms: 1_700_000_000_000,
            rollup_hash: "折叠哈希甲乙丙丁".into(),
            sig_hex: String::new(),
        });

        // 1) `audit_commit_context` formats commit_hash & state_hash (audit_ui.rs:7167-7168).
        let ctx_info = audit_commit_context(&log, &c2, &log.author_dict, false)
            .expect("non-genesis commit must build tooltip");
        assert!(ctx_info.hover_tip.contains("提交哈希甲乙丙丁戊己庚辛壬癸子丑"));

        // 2) Render backstage audit card & audit panel (audit_ui.rs:5676, 5938, 6619) without panic.
        app.wb.audit.log = Some(Arc::new(log));
        app.doc.audit.audit_state.verification = Some(sheetcore::audit::AuditVerification {
            severity: sheetcore::audit::AuditSeverity::Verified,
            doc_id: Some("财务总账审计标识二零二五".into()),
            head_seq: 2,
            head_hash: "提交哈希甲乙丙丁戊己庚辛壬癸子丑".into(),
            current_state_hash: "状态根哈希甲乙丙丁戊己庚辛壬癸".into(),
            expected_state_hash: Some("状态根哈希甲乙丙丁戊己庚辛壬癸".into()),
            detailed_commit_count: 2,
            rolled_up_commit_count: 1,
            blame_count: 1,
            embedded_bytes: 1024,
            strict_tamper_alert: false,
            issues: Vec::new(),
        });
        app.open_audit_panel();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut close = false;
                app.draw_backstage_audit_section(ui, &mut close);
                let mut jump = None;
                let mut revert = None;
                app.draw_unified_audit_panel(ui, &mut jump, &mut revert);
            });
        });
        drop(env);
    }

    #[test]
    fn h21_clean_copy_export_blocks_lacks_local_open_password_and_unhydrated_remote_media() {
        let env = crate::test_env::TestEnv::new("save-ocr-h21-clean-copy");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(888.0), formula: None });

        // 1) Guest lacking host open password must be blocked upfront (both dialog & direct path).
        app.wb.host_has_open_password = true;
        app.wb.encryption = None;
        let out_pw = env.path("must_not_export_plaintext.xlsx");
        app.export_clean_copy_dialog();
        assert!(
            matches!(&app.dialogs.review.audit_archive_msg, Some((false, m)) if m.contains("打开密码")),
            "H21: export_clean_copy_dialog must refuse guest lacking open password, got {:?}",
            app.dialogs.review.audit_archive_msg
        );
        app.dialogs.review.audit_archive_msg = None;
        app.export_clean_copy_to_path(out_pw.clone(), true);
        assert!(
            matches!(&app.dialogs.review.audit_archive_msg, Some((false, m)) if m.contains("打开密码")),
            "H21: export_clean_copy_to_path must refuse guest lacking open password"
        );
        assert!(!out_pw.exists(), "H21: plaintext clean copy must not be created");

        // 2) Unhydrated remote DISPIMG cell image must also block clean copy export.
        app.wb.host_has_open_password = false;
        app.wb.sheets[0].set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some(r#"=DISPIMG("ID_H21_REMOTE",1)"#.into()),
            },
        );
        app.doc.collab.media.reset_from_manifest(
            7,
            true,
            Vec::new(),
            vec![crate::collab_media::PendingCellImageMeta {
                id: "ID_H21_REMOTE".into(),
                ext: "png".into(),
                alt: "remote".into(),
                width: 16,
                height: 16,
                sha256: [0x22; 32],
                byte_len: 32,
                needs_fetch: true,
            }],
            false,
        );
        let out_img = env.path("must_not_export_unhydrated.xlsx");
        app.export_clean_copy_to_path(out_img.clone(), true);
        assert!(
            matches!(&app.dialogs.review.audit_archive_msg, Some((false, m)) if m.contains("图片")),
            "H21: export_clean_copy_to_path must block unhydrated remote DISPIMG, got {:?}",
            app.dialogs.review.audit_archive_msg
        );
        assert!(!out_img.exists(), "H21: incomplete clean copy must not be created");
    }
}

#[cfg(test)]
pub(crate) type CopyTestReceipt = (
    std::sync::mpsc::Sender<Result<std::path::PathBuf, String>>,
    Result<std::path::PathBuf, String>,
);

#[cfg(test)]
std::thread_local! {
    static COPY_TEST_DELIVERY: std::cell::RefCell<Option<std::sync::mpsc::Sender<CopyTestReceipt>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn dispatch_copy_for_delivery_test(
    app: &mut crate::SheetApp,
    dest: std::path::PathBuf,
) -> std::sync::mpsc::Receiver<CopyTestReceipt> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            COPY_TEST_DELIVERY.set(None);
        }
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let _reset = Reset;
    assert!(COPY_TEST_DELIVERY.replace(Some(tx)).is_none());
    assert!(!dest.exists());
    app.export_clean_copy_to_path(dest, false);
    rx
}

#[cfg(test)]
mod m5p2b_jobs;
