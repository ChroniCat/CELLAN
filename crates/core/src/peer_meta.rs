//! Gen 6 Peer-Equality Metadata Admission, Local/Remote Application & Rollback Helpers.
//!
//! Centralizes CAS checks, password verification, `ProtOp` enforcement, dirty-flag hygiene,
//! and redacted host rollback corrections for all Batch 1 Gen 6 `SheetMetaKind` variants so
//! `crates/app` never touches `&mut Workbook`, `wb.sheet_mut`, or `wb.dirty =` directly.

use crate::{
    Workbook,
    axis_structural_sync::rect_has_any_locked_cell,
    external::{Kind as ExternalKind, Source as ExternalSource},
    model::{CellRef, DateSystem, Sheet, Value},
    page::PageSetup,
    protection::ProtOp,
    sparkline::Sparkline,
    sync::{
        CalcSettings, MAX_COLS, MAX_COMPACT_TEXT_BYTES, MAX_ROOM_TX_WIRE_JSON_BYTES, MAX_ROWS,
        MAX_SHEET_INDEX, MAX_SHORT_TEXT, MAX_THREAD_ENTRY_TEXT_BYTES, OutlineState, ScenarioState,
        SheetMetaKind,
    },
    undo::MetaEdit,
    xlinks::ExternalBook,
};
use std::collections::{HashMap, HashSet};

pub(crate) const MAX_EXTERNAL_LINKS: usize = 512;
pub(crate) const MAX_EXTERNAL_LINK_CACHE_ENTRIES: usize = 200_000;
pub(crate) const MAX_EXTERNAL_LINK_CACHE_TEXT_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_EXTERNAL_SOURCES: usize = 1_024;
pub(crate) const MAX_LEGACY_ARRAYS: usize = 10_000;

pub(crate) fn canonical_legacy_arrays(
    list: &[(CellRef, (u32, u32, u32, u32))],
) -> Vec<(CellRef, (u32, u32, u32, u32))> {
    let mut out = list.to_vec();
    out.sort_unstable_by_key(|&(anchor, rect)| (anchor.row, anchor.col, rect));
    out
}

pub(crate) fn valid_legacy_arrays_list(
    list: &[(CellRef, (u32, u32, u32, u32))],
    require_unique_anchors: bool,
) -> bool {
    if list.len() > MAX_LEGACY_ARRAYS {
        return false;
    }
    let mut seen = if require_unique_anchors {
        Some(HashSet::with_capacity(list.len()))
    } else {
        None
    };
    list.iter().all(|&(anchor, (r1, c1, r2, c2))| {
        let bounds_ok = r1 <= r2
            && c1 <= c2
            && r2 < MAX_ROWS
            && c2 < MAX_COLS
            && anchor.row >= r1
            && anchor.row <= r2
            && anchor.col >= c1
            && anchor.col <= c2;
        if !bounds_ok {
            return false;
        }
        seen.as_mut().is_none_or(|s| s.insert(anchor))
    })
}

pub(crate) fn valid_external_source_kind(kind: &ExternalKind, depth: u8) -> bool {
    match kind {
        ExternalKind::Csv { path, .. } => path.len() <= 4_096,
        ExternalKind::Internal {
            sheet,
            rect: (r1, c1, r2, c2),
        } => {
            !sheet.is_empty()
                && sheet.len() <= MAX_SHORT_TEXT
                && *r1 <= *r2
                && *c1 <= *c2
                && *r2 < MAX_ROWS
                && *c2 < MAX_COLS
        }
        ExternalKind::Unbound(inner) => depth == 0 && valid_external_source_kind(inner, 1),
    }
}

pub(crate) fn valid_external_source(s: &ExternalSource) -> bool {
    !s.name.is_empty()
        && s.name.len() <= MAX_SHORT_TEXT
        && s.at.0 < MAX_ROWS
        && s.at.1 < MAX_COLS
        && s.rows <= MAX_ROWS
        && s.cols <= MAX_COLS
        && s.target_sheet
            .as_ref()
            .is_none_or(|t| !t.is_empty() && t.len() <= MAX_SHORT_TEXT)
        && s.csv_opts.as_ref().is_none_or(|o| {
            o.text_cols.len() <= MAX_COLS as usize && o.text_cols.iter().all(|&c| c < MAX_COLS)
        })
        && valid_external_source_kind(&s.kind, 0)
}

pub(crate) fn valid_external_sources_list(list: &[ExternalSource]) -> bool {
    if list.len() > MAX_EXTERNAL_SOURCES {
        return false;
    }
    let mut seen = HashSet::with_capacity(list.len());
    list.iter()
        .all(|s| valid_external_source(s) && seen.insert(s.name.as_str()))
}

pub(crate) fn valid_external_book(b: &ExternalBook) -> bool {
    b.index >= 1
        && b.index <= MAX_SHEET_INDEX
        && b.part.len() <= MAX_SHORT_TEXT
        && b.target.len() <= 4_096
        && b.abs.as_ref().is_none_or(|a| a.len() <= 4_096)
        && b.sheets.len() <= MAX_SHEET_INDEX
        && b.sheets.iter().all(|s| s.len() <= MAX_SHORT_TEXT)
        && b.defined_names.len() <= 16_384
        && b.defined_names.iter().all(|(n, sc, f)| {
            n.len() <= MAX_SHORT_TEXT
                && sc.is_none_or(|i| i < MAX_SHEET_INDEX)
                && f.len() <= MAX_THREAD_ENTRY_TEXT_BYTES
        })
        && b.cache.len() <= MAX_EXTERNAL_LINK_CACHE_ENTRIES
        && b.cache.iter().all(|(&(si, r, c), v)| {
            si < MAX_SHEET_INDEX
                && r < MAX_ROWS
                && c < MAX_COLS
                && match v {
                    Value::Number(n) => n.is_finite(),
                    Value::Text(s) => s.len() <= MAX_COMPACT_TEXT_BYTES,
                    Value::Empty | Value::Bool(_) | Value::Error(_) => true,
                }
        })
}

pub(crate) fn valid_external_links_list(list: &[ExternalBook]) -> bool {
    if list.len() > MAX_EXTERNAL_LINKS {
        return false;
    }
    let mut seen = HashSet::with_capacity(list.len());
    list.iter()
        .all(|b| valid_external_book(b) && seen.insert(b.index))
}

pub(crate) fn external_links_cache_budget_ok<'a>(
    books: impl Iterator<Item = &'a ExternalBook>,
) -> bool {
    let mut total_entries = 0usize;
    let mut total_text_bytes = 0usize;
    for b in books {
        total_entries = total_entries.saturating_add(b.cache.len());
        if total_entries > MAX_EXTERNAL_LINK_CACHE_ENTRIES {
            return false;
        }
        for v in b.cache.values() {
            if let Value::Text(s) = v {
                total_text_bytes = total_text_bytes.saturating_add(s.len());
                if total_text_bytes > MAX_EXTERNAL_LINK_CACHE_TEXT_BYTES {
                    return false;
                }
            }
        }
    }
    true
}

fn cell_is_locked_on_sheet(wb: &Workbook, sh: &Sheet, r: u32, c: u32) -> bool {
    if sh.protection.as_ref().is_none_or(|p| !p.sheet) {
        return false;
    }
    if !wb.styles.get(sh.style_of(r, c)).locked {
        return false;
    }
    !sh.protected_ranges
        .iter()
        .any(|pr| !pr.has_password() && pr.contains(r, c))
}

pub(crate) fn install_legacy_arrays_on_sheet(
    sh: &mut Sheet,
    desired_raw: &[(CellRef, (u32, u32, u32, u32))],
) -> bool {
    let prev = canonical_legacy_arrays(&sh.arrays);
    let next = canonical_legacy_arrays(desired_raw);
    if prev == next {
        return false;
    }
    let next_set: HashSet<(CellRef, (u32, u32, u32, u32))> = next.iter().copied().collect();
    for &(anchor, (r1, c1, r2, c2)) in &prev {
        if !next_set.contains(&(anchor, (r1, c1, r2, c2))) {
            sh.spill_shapes.remove(&anchor);
            let (r1, r2) = (r1.min(r2), r1.max(r2));
            let (c1, c2) = (c1.min(c2), c1.max(c2));
            let area = (u64::from(r2 - r1) + 1).saturating_mul(u64::from(c2 - c1) + 1);
            if area <= 4_096 {
                for r in r1..=r2 {
                    for c in c1..=c2 {
                        let k = CellRef::new(r, c);
                        if k != anchor && sh.spilled.remove_if_present(&k) {
                            sh.remove(r, c);
                        }
                    }
                }
            } else {
                let to_clear: Vec<CellRef> = sh
                    .spilled
                    .iter()
                    .copied()
                    .filter(|k| {
                        *k != anchor && k.row >= r1 && k.row <= r2 && k.col >= c1 && k.col <= c2
                    })
                    .collect();
                for k in to_clear {
                    if sh.spilled.remove_if_present(&k) {
                        sh.remove(k.row, k.col);
                    }
                }
            }
        }
    }
    sh.arrays = next;
    sh.edited = true;
    sh.bump_display_style_revision();
    true
}

#[inline]
fn constant_time_str_eq(a: &str, b: &str) -> bool {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let mut diff = ab.len() ^ bb.len();
    let n = ab.len().min(bb.len());
    for i in 0..n {
        diff |= usize::from(ab[i] ^ bb[i]);
    }
    diff == 0
}

pub(crate) fn canonical_sparklines(list: &[Sparkline]) -> Vec<Sparkline> {
    let mut out = list.to_vec();
    out.sort_by_key(|sp| (sp.c, sp.r));
    out
}

fn sparklines_have_unique_anchors(list: &[Sparkline]) -> bool {
    let mut seen = HashSet::with_capacity(list.len());
    list.iter().all(|sp| seen.insert((sp.r, sp.c)))
}

fn calc_settings_need_recalc(before: &CalcSettings, after: &CalcSettings) -> bool {
    let value_affecting = before.date_1904 != after.date_1904
        || before.precision_as_displayed != after.precision_as_displayed
        || before.calc_iterate != after.calc_iterate
        || before.calc_max_iterations != after.calc_max_iterations
        || before.calc_max_change.to_bits() != after.calc_max_change.to_bits();
    let turned_auto = before.calc_manual && !after.calc_manual;
    !after.calc_manual && (value_affecting || turned_auto)
}

impl Workbook {
    /// Capture current worksheet `PageSetup` for building a CAS `SheetMetaKind::PageSetup`.
    pub fn capture_page_setup(&self, sheet: usize) -> Option<PageSetup> {
        self.sheets.get(sheet).map(|sh| sh.page.clone())
    }

    /// Capture canonical worksheet outline state for building a CAS `SheetMetaKind::Outline`.
    pub fn capture_outline_state(&self, sheet: usize) -> Option<OutlineState> {
        self.sheets.get(sheet).map(OutlineState::capture)
    }

    /// Capture canonical `(c, r)`-sorted sparklines for building a CAS `SheetMetaKind::Sparklines`.
    pub fn capture_sparklines_canonical(&self, sheet: usize) -> Option<Vec<Sparkline>> {
        self.sheets
            .get(sheet)
            .map(|sh| canonical_sparklines(&sh.sparklines))
    }

    /// Capture current worksheet scenarios + settings for building a CAS `SheetMetaKind::Scenarios`.
    pub fn capture_scenario_state(&self, sheet: usize) -> Option<ScenarioState> {
        self.sheets.get(sheet).map(ScenarioState::capture)
    }

    /// Capture current workbook calculation & date-system settings.
    pub fn capture_calc_settings(&self) -> CalcSettings {
        CalcSettings::capture(self)
    }

    /// Capture current workbook external links & removal state for CAS `SheetMetaKind::ExternalLinks`.
    pub fn capture_external_links(&self) -> (Vec<ExternalBook>, bool) {
        (self.links.clone(), self.links_removed)
    }

    /// Capture current workbook external CSV / internal data sources for CAS `SheetMetaKind::ExternalSources`.
    pub fn capture_external_sources(&self) -> Vec<ExternalSource> {
        self.sources.clone()
    }

    /// Capture canonical sorted legacy CSE array regions for CAS `SheetMetaKind::LegacyArrays`.
    pub fn capture_legacy_arrays_canonical(
        &self,
        sheet: usize,
    ) -> Option<Vec<(CellRef, (u32, u32, u32, u32))>> {
        self.sheets
            .get(sheet)
            .map(|sh| canonical_legacy_arrays(&sh.arrays))
    }

    /// Check whether an `ExternalLinks` (or other large `SheetMetaKind`) frame fits safely within
    /// the single-frame plaintext wire limit (`MAX_ROOM_TX_WIRE_JSON_BYTES`).
    pub fn meta_kind_fits_wire_limit(kind: &SheetMetaKind) -> bool {
        serde_json::to_vec(kind).is_ok_and(|bytes| bytes.len() <= MAX_ROOM_TX_WIRE_JSON_BYTES)
    }

    /// Update per-user viewport zoom (`10..=400`) strictly locally without dirtying `wb.dirty`
    /// or `sh.view_dirty` and without syncing across peers.
    pub fn set_sheet_zoom_local(&mut self, sheet: usize, zoom_scale: u16) -> bool {
        let Some(sh) = self.sheets.get_mut(sheet) else {
            return false;
        };
        let clamped = zoom_scale.clamp(10, 400);
        if sh.zoom_scale == clamped {
            return false;
        }
        sh.zoom_scale = clamped;
        true
    }

    /// Restore workbook open-password encryption state after a rejected/failed send.
    pub fn restore_open_password(
        &mut self,
        prev: Option<crate::crypto::EncryptionSettings>,
        prev_dirty: bool,
    ) {
        self.encryption = prev;
        self.dirty = prev_dirty;
    }

    /// Use the same selection for host verification and the guest receipt.
    pub fn protected_range_for_unlock(
        &self,
        sheet: usize,
        key: &str,
    ) -> Result<&crate::protection::ProtectedRange, &'static str> {
        let sh = self.sheets.get(sheet).ok_or("目标工作表不存在")?;
        let tagged = key.starts_with('\u{1e}');
        if tagged && sh.protected_ranges.iter().any(|r| r.title == key) {
            return Err("区域标识冲突，请重新命名");
        }
        let mut found = sh.protected_ranges.iter().filter(|r| {
            if tagged {
                r.coordinate_unlock_key(&sh.name) == key
            } else {
                r.title == key
            }
        });
        let pr = found.next().ok_or("未找到对应的可编辑区域")?;
        if found.next().is_some() || (tagged && pr.unlock_key(&sh.protected_ranges, &sh.name) != key) {
            return Err("区域名称或范围不唯一，请重新选择");
        }
        Ok(pr)
    }

    /// Host-side verification for `Msg::RangeUnlockReq`: finds the matching protected range
    /// by its unique title or a sheet-qualified key and verifies `password`, returning a cloned `ProtectedRange` on success.
    pub fn verify_protected_range_unlock(
        &self,
        sheet: usize,
        title: &str,
        password: &str,
    ) -> Result<crate::protection::ProtectedRange, &'static str> {
        let pr = self.protected_range_for_unlock(sheet, title)?;
        if !pr.verify(password) {
            return Err("区域密码不正确");
        }
        Ok(pr.clone())
    }

    /// Whether applying `kind` requires a full formula recalculation when automatic calculation is active.
    pub fn meta_kind_needs_recalc(&self, kind: &SheetMetaKind) -> bool {
        match kind {
            SheetMetaKind::CalcSettings { before, after } => {
                calc_settings_need_recalc(before, after)
            }
            SheetMetaKind::SheetFilter { .. }
            | SheetMetaKind::TableFilter { .. }
            | SheetMetaKind::AutoFilter { .. }
            | SheetMetaKind::HiddenRows(_)
            | SheetMetaKind::ExternalLinks { .. }
            | SheetMetaKind::LegacyArrays { .. } => !self.calc_manual,
            SheetMetaKind::SheetProtection { .. } => {
                !self.calc_manual && self.reads_formula_text()
            }
            _ => false,
        }
    }

    /// FORMULATEXT stops returning hidden formulas while a sheet is protected, so its results
    /// change with protection.
    pub fn reads_formula_text(&self) -> bool {
        const NAME: &[u8] = b"FORMULATEXT";
        let uses = |f: &str| {
            f.len() > NAME.len()
                && f.as_bytes().windows(NAME.len()).any(|w| w.eq_ignore_ascii_case(NAME))
        };
        let named = self.names.iter().any(|(_, _, body)| uses(body));
        let reads =
            std::cell::LazyCell::new(|| crate::formula::deps::FormulaSnapshotReads::new(self));
        self.sheets.iter().enumerate().any(|(si, sheet)| {
            sheet.formula_cells().any(|(cr, view)| {
                view.formula_ref().is_some_and(|f| {
                    let text = f.as_cow();
                    uses(text.as_ref())
                        || (named && reads.reads_formula_text((si, cr.row, cr.col), text.as_ref()))
                })
            })
        })
    }

    /// Host-side admission check for incoming (and local) `SheetMetaKind` mutations:
    /// - validates wire bounds (`kind.valid(sheet)`);
    /// - verifies worksheet/workbook existence (`sheet == 0` for workbook-level variants);
    /// - enforces CAS (`before == current`) for all CAS variants;
    /// - enforces host-side password verification for unprotecting/modifying password-protected
    ///   worksheets, protected ranges on protected sheets, workbook protection, and clearing
    ///   workbook open passwords;
    /// - enforces matching `ProtOp` / `lock_structure` / `lock_windows` permissions.
    pub fn sheet_meta_admission(
        &self,
        sheet: usize,
        kind: &SheetMetaKind,
    ) -> Result<(), &'static str> {
        if !kind.valid(sheet) {
            return Err("无效的元数据同步参数");
        }
        match kind {
            SheetMetaKind::PageSetup { before, .. } => {
                let sh = self.sheets.get(sheet).ok_or("目标工作表不存在")?;
                if sh.protection.is_some() {
                    return Err("工作表受保护，无法更改页面设置");
                }
                if sh.page != **before {
                    return Err("页面设置已被其他成员修改，已恢复最新状态");
                }
                Ok(())
            }
            SheetMetaKind::Outline { before, after } => {
                let sh = self.sheets.get(sheet).ok_or("目标工作表不存在")?;
                let canon_before = before.canonical();
                let canon_after = after.canonical();
                if OutlineState::capture(sh) != canon_before {
                    return Err("分级显示已被其他成员修改，已恢复最新状态");
                }
                if let Some(p) = sh.protection.as_ref() {
                    if canon_before.row_levels != canon_after.row_levels
                        && !p.can(ProtOp::FormatRows)
                    {
                        return Err("工作表受保护，无法更改行分级显示");
                    }
                    if canon_before.col_levels != canon_after.col_levels
                        && !p.can(ProtOp::FormatColumns)
                    {
                        return Err("工作表受保护，无法更改列分级显示");
                    }
                    let pr_changed = canon_before.summary_below != canon_after.summary_below
                        || canon_before.summary_right != canon_after.summary_right
                        || canon_before.symbols != canon_after.symbols;
                    if pr_changed
                        && !p.can(ProtOp::FormatRows)
                        && !p.can(ProtOp::FormatColumns)
                    {
                        return Err("工作表受保护，无法更改分级显示设置");
                    }
                }
                Ok(())
            }
            SheetMetaKind::Sparklines { before, after } => {
                let sh = self.sheets.get(sheet).ok_or("目标工作表不存在")?;
                if sh
                    .protection
                    .as_ref()
                    .is_some_and(|p| !p.can(ProtOp::EditObjects))
                {
                    return Err("工作表受保护，无法编辑迷你图");
                }
                if !sparklines_have_unique_anchors(after) {
                    return Err("迷你图目标位置包含重复单元格");
                }
                if canonical_sparklines(&sh.sparklines) != canonical_sparklines(before) {
                    return Err("迷你图已被其他成员修改，已恢复最新状态");
                }
                Ok(())
            }
            SheetMetaKind::TabColor { before, .. } => {
                let sh = self.sheets.get(sheet).ok_or("目标工作表不存在")?;
                if self.protection.as_ref().is_some_and(|p| p.lock_structure) {
                    return Err("工作簿结构受保护，无法更改工作表标签颜色");
                }
                if sh.tab_color != *before {
                    return Err("工作表标签颜色已被其他成员修改，已恢复最新状态");
                }
                Ok(())
            }
            SheetMetaKind::Scenarios { before, .. } => {
                let sh = self.sheets.get(sheet).ok_or("目标工作表不存在")?;
                if sh
                    .protection
                    .as_ref()
                    .is_some_and(|p| !p.can(ProtOp::EditScenarios))
                {
                    return Err("工作表受保护，无法编辑方案");
                }
                if ScenarioState::capture(sh) != **before {
                    return Err("方案列表已被其他成员修改，已恢复最新状态");
                }
                Ok(())
            }
            SheetMetaKind::IgnoredErrors(items) => {
                let sh = self.sheets.get(sheet).ok_or("目标工作表不存在")?;
                if sh.protection.is_some() {
                    for &(r, c, _) in items {
                        let locked = self.styles.get(sh.style_of(r, c)).locked;
                        let open_range = sh
                            .protected_ranges
                            .iter()
                            .any(|pr| !pr.has_password() && pr.contains(r, c));
                        if locked && !open_range {
                            return Err("工作表受保护，无法更改锁定单元格的错误忽略状态");
                        }
                    }
                }
                Ok(())
            }
            SheetMetaKind::SheetView { .. } => {
                if sheet >= self.sheets.len() {
                    return Err("目标工作表不存在");
                }
                Ok(())
            }
            SheetMetaKind::Freeze(_) => {
                if sheet >= self.sheets.len() {
                    return Err("目标工作表不存在");
                }
                if self.protection.as_ref().is_some_and(|p| p.lock_windows) {
                    return Err("工作簿窗口受保护，无法更改冻结窗格");
                }
                Ok(())
            }
            SheetMetaKind::SheetProtection {
                before,
                after,
                before_ranges,
                after_ranges,
                password,
            } => {
                let sh = self.sheets.get(sheet).ok_or("目标工作表不存在")?;
                if after.as_deref().is_some_and(|p| !p.sheet) {
                    return Err("无效的工作表保护配置");
                }
                if sh.protection.as_ref() != before.as_deref()
                    || sh.protected_ranges != *before_ranges
                {
                    return Err("工作表保护状态已被其他成员修改，已恢复最新状态");
                }
                if let Some(prev) = before.as_deref()
                    && (after.as_deref() != Some(prev) || after_ranges != before_ranges)
                    && prev.has_password()
                {
                    let ok = password.as_deref().is_some_and(|pw| prev.verify(pw));
                    if !ok {
                        return Err("工作表密码不正确");
                    }
                }
                Ok(())
            }
            SheetMetaKind::WorkbookProtection {
                before,
                after,
                password,
            } => {
                if sheet != 0 {
                    return Err("无效的工作簿保护请求");
                }
                if after
                    .as_deref()
                    .is_some_and(|p| !p.lock_structure && !p.lock_windows && !p.has_revision_protection())
                {
                    return Err("无效的工作簿保护配置");
                }
                if self.protection.as_ref() != before.as_deref() {
                    return Err("工作簿保护状态已被其他成员修改，已恢复最新状态");
                }
                if let Some(prev) = before.as_deref()
                    && after.as_deref() != Some(prev)
                    && prev.has_password()
                {
                    let ok = password.as_deref().is_some_and(|pw| prev.verify(pw));
                    if !ok {
                        return Err("工作簿结构保护密码不正确");
                    }
                }
                Ok(())
            }
            SheetMetaKind::ClearOpenPassword { password } => {
                if sheet != 0 {
                    return Err("无效的取消打开密码请求");
                }
                let Some(enc) = self.encryption.as_ref() else {
                    return Err("当前工作簿未设置打开密码");
                };
                if password.is_empty() || !constant_time_str_eq(&enc.password, password) {
                    return Err("工作簿打开密码不正确");
                }
                Ok(())
            }
            SheetMetaKind::CalcSettings { before, .. } => {
                if sheet != 0 {
                    return Err("无效的计算设置请求");
                }
                if CalcSettings::capture(self) != **before {
                    return Err("工作簿计算设置已被其他成员修改，已恢复最新状态");
                }
                Ok(())
            }
            SheetMetaKind::ExternalLinks {
                before,
                removed_before,
                ..
            } => {
                if sheet != 0 {
                    return Err("无效的外部链接同步请求");
                }
                if self.links != *before || self.links_removed != *removed_before {
                    return Err("外部链接已被其他成员修改，已恢复最新状态");
                }
                Ok(())
            }
            SheetMetaKind::ExternalSources { before, after } => {
                if sheet != 0 {
                    return Err("无效的外部数据源同步请求");
                }
                if self.sources != crate::cell_shift_patch::merge_overlay_full_sources(&self.sources, before, false) {
                    return Err("外部数据源已被其他成员修改，已恢复最新状态");
                }
                let before_map: HashMap<&str, &ExternalSource> =
                    before.iter().map(|s| (s.name.as_str(), s)).collect();
                let after_map: HashMap<&str, &ExternalSource> =
                    after.iter().map(|s| (s.name.as_str(), s)).collect();
                for s in before.iter().chain(after.iter()) {
                    let unchanged = before_map.get(s.name.as_str()) == after_map.get(s.name.as_str());
                    if unchanged {
                        continue;
                    }
                    let target_sh = if let Some(name) = s.target_sheet.as_deref() {
                        self.sheets
                            .iter()
                            .find(|sh| sh.name.eq_ignore_ascii_case(name))
                    } else if self.sheets.len() == 1 {
                        self.sheets.first()
                    } else {
                        None
                    };
                    if let Some(sh) = target_sh
                        && cell_is_locked_on_sheet(self, sh, s.at.0, s.at.1)
                    {
                        return Err("工作表受保护，无法修改锁定区域上的外部数据源");
                    }
                }
                Ok(())
            }
            SheetMetaKind::LegacyArrays { before, after } => {
                let sh = self.sheets.get(sheet).ok_or("目标工作表不存在")?;
                let canon_before = canonical_legacy_arrays(before);
                let canon_after = canonical_legacy_arrays(after);
                if canonical_legacy_arrays(&sh.arrays) != canon_before {
                    return Err("数组公式区域已被其他成员修改，已恢复最新状态");
                }
                if sh.protection.as_ref().is_some_and(|p| p.sheet) {
                    let bset: HashSet<_> = canon_before.iter().copied().collect();
                    let aset: HashSet<_> = canon_after.iter().copied().collect();
                    for &(anchor, rect) in bset.symmetric_difference(&aset) {
                        if cell_is_locked_on_sheet(self, sh, anchor.row, anchor.col)
                            || rect_has_any_locked_cell(self, sh, rect)
                        {
                            return Err("工作表受保护，无法更改锁定单元格上的数组公式区域");
                        }
                    }
                }
                Ok(())
            }
            SheetMetaKind::SheetFilter {
                before,
                after,
                before_hidden,
                ..
            } => {
                if self.check_sheet_filter_cas(
                    sheet,
                    before.as_deref(),
                    after.as_deref(),
                    before_hidden.as_deref(),
                ) {
                    Ok(())
                } else {
                    Err("工作表筛选已变化或受限，已恢复主持人的筛选状态")
                }
            }
            _ => {
                if sheet >= self.sheets.len() {
                    return Err("目标工作表不存在");
                }
                Ok(())
            }
        }
    }

    /// Build a redacted authoritative host rollback correction frame for a rejected `SheetMetaKind`.
    /// Never leaks plaintext passwords.
    pub fn capture_meta_correction(
        &self,
        sheet: usize,
        rejected: &SheetMetaKind,
    ) -> Option<SheetMetaKind> {
        match rejected {
            SheetMetaKind::PageSetup { .. } => {
                let sh = self.sheets.get(sheet)?;
                let cur = Box::new(sh.page.clone());
                Some(SheetMetaKind::PageSetup {
                    before: cur.clone(),
                    after: cur,
                })
            }
            SheetMetaKind::Outline { .. } => {
                let sh = self.sheets.get(sheet)?;
                let cur = Box::new(OutlineState::capture(sh));
                Some(SheetMetaKind::Outline {
                    before: cur.clone(),
                    after: cur,
                })
            }
            SheetMetaKind::Sparklines { .. } => {
                let sh = self.sheets.get(sheet)?;
                let cur = canonical_sparklines(&sh.sparklines);
                Some(SheetMetaKind::Sparklines {
                    before: cur.clone(),
                    after: cur,
                })
            }
            SheetMetaKind::TabColor { .. } => {
                let sh = self.sheets.get(sheet)?;
                Some(SheetMetaKind::TabColor {
                    before: sh.tab_color,
                    after: sh.tab_color,
                })
            }
            SheetMetaKind::Scenarios { .. } => {
                let sh = self.sheets.get(sheet)?;
                let cur = Box::new(ScenarioState::capture(sh));
                Some(SheetMetaKind::Scenarios {
                    before: cur.clone(),
                    after: cur,
                })
            }
            SheetMetaKind::IgnoredErrors(items) => {
                let sh = self.sheets.get(sheet)?;
                Some(SheetMetaKind::IgnoredErrors(
                    items
                        .iter()
                        .map(|&(r, c, _)| (r, c, sh.ignored_errors.contains(&(r, c))))
                        .collect(),
                ))
            }
            SheetMetaKind::SheetView { .. } => {
                let sh = self.sheets.get(sheet)?;
                Some(SheetMetaKind::SheetView {
                    show_gridlines: sh.show_gridlines,
                    show_headings: sh.show_headings,
                })
            }
            SheetMetaKind::Freeze(_) => {
                let sh = self.sheets.get(sheet)?;
                Some(SheetMetaKind::Freeze(sh.freeze))
            }
            SheetMetaKind::SheetProtection { .. } => {
                let sh = self.sheets.get(sheet)?;
                let cur = sh.protection.clone().map(Box::new);
                Some(SheetMetaKind::SheetProtection {
                    before: cur.clone(),
                    after: cur,
                    before_ranges: sh.protected_ranges.clone(),
                    after_ranges: sh.protected_ranges.clone(),
                    password: None,
                })
            }
            SheetMetaKind::WorkbookProtection { .. } => {
                let cur = self.protection.clone().map(Box::new);
                Some(SheetMetaKind::WorkbookProtection {
                    before: cur.clone(),
                    after: cur,
                    password: None,
                })
            }
            SheetMetaKind::CalcSettings { .. } => {
                let cur = Box::new(CalcSettings::capture(self));
                Some(SheetMetaKind::CalcSettings {
                    before: cur.clone(),
                    after: cur,
                })
            }
            SheetMetaKind::ExternalLinks { .. } => Some(SheetMetaKind::ExternalLinks {
                before: self.links.clone(),
                after: self.links.clone(),
                removed_before: self.links_removed,
                removed_after: self.links_removed,
            }),
            SheetMetaKind::ExternalSources { .. } => Some(SheetMetaKind::ExternalSources {
                before: self.sources.clone(),
                after: self.sources.clone(),
            }),
            SheetMetaKind::LegacyArrays { .. } => {
                let sh = self.sheets.get(sheet)?;
                let cur = canonical_legacy_arrays(&sh.arrays);
                Some(SheetMetaKind::LegacyArrays {
                    before: cur.clone(),
                    after: cur,
                })
            }
            SheetMetaKind::SheetFilter { .. } => self.capture_sheet_filter_correction(sheet),
            // Never transmit plaintext open passwords on rollback corrections.
            SheetMetaKind::ClearOpenPassword { .. } | _ => None,
        }
    }

    /// Apply a local `SheetMetaKind` edit onto `self`, setting the exact dirty flags and `self.dirty`.
    ///
    /// - Returns `None` on invalid target or exact no-op (zero dirtying!).
    /// - A reversible single-cell link removal returns its complete link in MetaEdit.hyperlinks.
    /// - Returns `Some(MetaEdit)` with `MetaEdit.kinds` populated for undoable variants
    ///   (`PageSetup`, `Outline`, `Sparklines`, `TabColor`, `Scenarios`, `IgnoredErrors`, `CalcSettings`),
    ///   or an empty `MetaEdit` (`edit.is_empty() == true`) for non-undoable variants
    ///   (`Freeze`, `SheetView`, `SheetProtection`, `WorkbookProtection`, `ClearOpenPassword`)
    ///   so `commit_meta_tx` skips UndoStack while still broadcasting syncs and bumping `doc_gen`.
    pub fn apply_local_sheet_meta(&mut self, sheet: usize, kind: &SheetMetaKind) -> Option<MetaEdit> {
        if !kind.valid(sheet) {
            return None;
        }
        match kind {
            // This ordered operation is reversible only if the peer can reconstruct
            // every field from an address and tooltip. Leave spans, extra OOXML
            // attributes and compound destinations for a conditional transaction.
            SheetMetaKind::Hyperlink { row, col, target: None, tooltip } if tooltip.is_empty() => {
                use crate::hyperlinks::{Hyperlink, sync_kind};
                let pos = (*row, *col);
                let sh = self.sheets.get_mut(sheet)?;
                let link = sh.hyperlinks.get(&pos)?;
                let restore = sync_kind(pos, Some(link));
                if !restore.valid(sheet) {
                    return None;
                }
                let SheetMetaKind::Hyperlink { target: Some(target), tooltip, .. } = restore else {
                    return None;
                };
                if target.is_empty() || Hyperlink::retarget(None, &target, tooltip) != *link {
                    return None;
                }
                let old = sh.hyperlinks.remove(&pos)?;
                sh.hyperlinks_dirty = true;
                sh.bump_display_style_revision();
                self.dirty = true;
                Some(MetaEdit {
                    sheet,
                    hyperlinks: vec![(pos, Some(old), None)],
                    ..Default::default()
                })
            }
            SheetMetaKind::PageSetup { after, .. } => {
                let sh = self.sheets.get_mut(sheet)?;
                if sh.page == **after {
                    return None;
                }
                let prev = Box::new(sh.page.clone());
                sh.page = (**after).clone();
                sh.page_dirty = true;
                sh.bump_display_style_revision();
                self.dirty = true;
                Some(MetaEdit {
                    sheet,
                    kinds: vec![SheetMetaKind::PageSetup {
                        before: prev,
                        after: after.clone(),
                    }],
                    ..Default::default()
                })
            }
            SheetMetaKind::Outline { after, .. } => {
                let sh = self.sheets.get_mut(sheet)?;
                let prev = OutlineState::capture(sh);
                let next = after.canonical();
                if prev == next {
                    return None;
                }
                let levels_changed =
                    prev.row_levels != next.row_levels || prev.col_levels != next.col_levels;
                let pr_changed = prev.summary_below != next.summary_below
                    || prev.summary_right != next.summary_right
                    || prev.symbols != next.symbols;
                if levels_changed {
                    sh.row_levels = next.row_levels.iter().copied().collect();
                    sh.col_levels = next.col_levels.iter().copied().collect();
                    sh.layout_dirty = true;
                }
                if pr_changed {
                    sh.outline_summary_below = next.summary_below;
                    sh.outline_summary_right = next.summary_right;
                    sh.outline_symbols = next.symbols;
                    sh.outline_pr_dirty = true;
                }
                sh.bump_display_style_revision();
                self.dirty = true;
                Some(MetaEdit {
                    sheet,
                    kinds: vec![SheetMetaKind::Outline {
                        before: Box::new(prev),
                        after: Box::new(next),
                    }],
                    ..Default::default()
                })
            }
            SheetMetaKind::Sparklines { after, .. } => {
                if !sparklines_have_unique_anchors(after) {
                    return None;
                }
                let sh = self.sheets.get_mut(sheet)?;
                let prev = canonical_sparklines(&sh.sparklines);
                let next = canonical_sparklines(after);
                if prev == next {
                    return None;
                }
                sh.sparklines = next.clone();
                sh.sparklines_dirty = true;
                sh.bump_display_style_revision();
                self.dirty = true;
                Some(MetaEdit {
                    sheet,
                    kinds: vec![SheetMetaKind::Sparklines {
                        before: prev,
                        after: next,
                    }],
                    ..Default::default()
                })
            }
            SheetMetaKind::TabColor { after, .. } => {
                let sh = self.sheets.get_mut(sheet)?;
                if sh.tab_color == *after {
                    return None;
                }
                let prev = sh.tab_color;
                sh.tab_color = *after;
                sh.tab_color_dirty = true;
                self.dirty = true;
                Some(MetaEdit {
                    sheet,
                    kinds: vec![SheetMetaKind::TabColor {
                        before: prev,
                        after: *after,
                    }],
                    ..Default::default()
                })
            }
            SheetMetaKind::Scenarios { after, .. } => {
                let sh = self.sheets.get_mut(sheet)?;
                let prev = ScenarioState::capture(sh);
                if prev == **after {
                    return None;
                }
                sh.scenarios = crate::scenarios::portable_records(&sh.scenarios, &after.scenarios);
                sh.scenario_settings.current = after.current;
                sh.scenario_settings.show = after.show;
                sh.scenario_settings.sqref.clone_from(&after.sqref);
                sh.scenarios_dirty = true;
                self.dirty = true;
                Some(MetaEdit {
                    sheet,
                    kinds: vec![SheetMetaKind::Scenarios {
                        before: Box::new(prev),
                        after: after.clone(),
                    }],
                    ..Default::default()
                })
            }
            SheetMetaKind::IgnoredErrors(items) => {
                let sh = self.sheets.get_mut(sheet)?;
                let mut changed_items = Vec::new();
                for &(r, c, ig) in items {
                    let cur = sh.ignored_errors.contains(&(r, c));
                    if cur != ig {
                        if ig {
                            sh.ignored_errors.insert((r, c));
                        } else {
                            sh.ignored_errors.remove(&(r, c));
                        }
                        changed_items.push((r, c, ig));
                    }
                }
                if changed_items.is_empty() {
                    return None;
                }
                sh.ignored_errors_dirty = true;
                sh.bump_display_style_revision();
                self.dirty = true;
                Some(MetaEdit {
                    sheet,
                    kinds: vec![SheetMetaKind::IgnoredErrors(changed_items)],
                    ..Default::default()
                })
            }
            SheetMetaKind::SheetView {
                show_gridlines,
                show_headings,
            } => {
                let sh = self.sheets.get_mut(sheet)?;
                if sh.show_gridlines == *show_gridlines && sh.show_headings == *show_headings {
                    return None;
                }
                sh.show_gridlines = *show_gridlines;
                sh.show_headings = *show_headings;
                sh.view_dirty = true;
                sh.bump_display_style_revision();
                self.dirty = true;
                Some(MetaEdit {
                    sheet,
                    ..Default::default()
                })
            }
            SheetMetaKind::Freeze(freeze) => {
                let sh = self.sheets.get_mut(sheet)?;
                if sh.freeze == *freeze {
                    return None;
                }
                sh.freeze = *freeze;
                sh.freeze_dirty = true;
                self.dirty = true;
                Some(MetaEdit {
                    sheet,
                    ..Default::default()
                })
            }
            SheetMetaKind::SheetProtection {
                after,
                after_ranges,
                ..
            } => {
                if after.as_deref().is_some_and(|p| !p.sheet) {
                    return None;
                }
                let sh = self.sheets.get_mut(sheet)?;
                let prot_changed = sh.protection.as_ref() != after.as_deref();
                let ranges_changed = sh.protected_ranges != *after_ranges;
                if !prot_changed && !ranges_changed {
                    return None;
                }
                if prot_changed {
                    sh.protection = after.as_deref().cloned();
                    sh.protect_dirty = true;
                }
                if ranges_changed {
                    sh.protected_ranges.clone_from(after_ranges);
                    sh.protected_ranges_dirty = true;
                }
                sh.bump_display_style_revision();
                self.dirty = true;
                Some(MetaEdit {
                    sheet,
                    ..Default::default()
                })
            }
            SheetMetaKind::WorkbookProtection { after, .. } => {
                if sheet != 0 {
                    return None;
                }
                if after
                    .as_deref()
                    .is_some_and(|p| !p.lock_structure && !p.lock_windows && !p.has_revision_protection())
                {
                    return None;
                }
                if self.protection.as_ref() == after.as_deref() {
                    return None;
                }
                self.protection = after.as_deref().cloned();
                self.protection_dirty = true;
                self.dirty = true;
                Some(MetaEdit {
                    sheet: 0,
                    ..Default::default()
                })
            }
            SheetMetaKind::ClearOpenPassword { .. } => {
                if sheet == 0 {
                    self.host_has_open_password = false;
                }
                if sheet != 0 || self.encryption.is_none() {
                    return None;
                }
                self.encryption = None;
                self.dirty = true;
                Some(MetaEdit {
                    sheet: 0,
                    ..Default::default()
                })
            }
            SheetMetaKind::CalcSettings { after, .. } => {
                if sheet != 0 {
                    return None;
                }
                let prev = CalcSettings::capture(self);
                if prev == **after {
                    return None;
                }
                self.install_calc_settings(after);
                self.dirty = true;
                Some(MetaEdit {
                    sheet: 0,
                    kinds: vec![SheetMetaKind::CalcSettings {
                        before: Box::new(prev),
                        after: after.clone(),
                    }],
                    ..Default::default()
                })
            }
            SheetMetaKind::ExternalLinks {
                after,
                removed_after,
                ..
            } => {
                if sheet != 0 {
                    return None;
                }
                if self.links == *after && self.links_removed == *removed_after {
                    return None;
                }
                self.links.clone_from(after);
                self.links_removed = *removed_after;
                self.dirty = true;
                Some(MetaEdit {
                    sheet: 0,
                    ..Default::default()
                })
            }
            SheetMetaKind::ExternalSources { after, .. } => {
                if sheet != 0 {
                    return None;
                }
                if self.sources == *after {
                    return None;
                }
                let prev = self.sources.clone();
                self.sources.clone_from(after);
                self.dirty = true;
                Some(MetaEdit {
                    sheet: 0,
                    kinds: vec![SheetMetaKind::ExternalSources {
                        before: prev,
                        after: after.clone(),
                    }],
                    ..Default::default()
                })
            }
            SheetMetaKind::LegacyArrays { after, .. } => {
                let sh = self.sheets.get_mut(sheet)?;
                let prev = canonical_legacy_arrays(&sh.arrays);
                if !install_legacy_arrays_on_sheet(sh, after) {
                    return None;
                }
                let next = sh.arrays.clone();
                self.dirty = true;
                Some(MetaEdit {
                    sheet,
                    kinds: vec![SheetMetaKind::LegacyArrays {
                        before: prev,
                        after: next,
                    }],
                    ..Default::default()
                })
            }
            _ => None,
        }
    }

    pub(crate) fn install_calc_settings(&mut self, settings: &CalcSettings) -> bool {
        let prev = CalcSettings::capture(self);
        if prev == *settings {
            return false;
        }
        let date_changed = prev.date_1904 != settings.date_1904;
        self.calc_manual = settings.calc_manual;
        self.calc_iterate = settings.calc_iterate;
        self.calc_max_iterations = settings.calc_max_iterations;
        self.calc_max_change = if settings.calc_max_change == 0.0 {
            0.0
        } else {
            settings.calc_max_change
        };
        self.precision_as_displayed = settings.precision_as_displayed;
        self.date_system = if settings.date_1904 {
            DateSystem::D1904
        } else {
            DateSystem::D1900
        };
        if date_changed {
            for sh in &mut self.sheets {
                sh.bump_display_style_revision();
            }
        }
        true
    }

    /// Apply an authoritative remote (or site-0 rollback correction) Gen 6 peer-equality
    /// `SheetMetaKind` payload onto `self` without re-checking CAS/passwords (the host already
    /// arbitrated). Returns `(changed, needs_full_recalc)`. Does NOT set `self.dirty` directly
    /// (caller `WorkbookTx::apply_remote_sync` owns `wb.dirty`).
    pub fn apply_remote_peer_eq_meta(
        &mut self,
        sheet: usize,
        kind: &SheetMetaKind,
    ) -> (bool, bool) {
        if !kind.valid(sheet) {
            return (false, false);
        }
        match kind {
            SheetMetaKind::PageSetup { after, .. } => {
                let Some(sh) = self.sheets.get_mut(sheet) else {
                    return (false, false);
                };
                if sh.page == **after {
                    return (false, false);
                }
                sh.page = (**after).clone();
                sh.page_dirty = true;
                sh.bump_display_style_revision();
                (true, false)
            }
            SheetMetaKind::Outline { after, .. } => {
                let Some(sh) = self.sheets.get_mut(sheet) else {
                    return (false, false);
                };
                let prev = OutlineState::capture(sh);
                let next = after.canonical();
                if prev == next {
                    return (false, false);
                }
                if prev.row_levels != next.row_levels || prev.col_levels != next.col_levels {
                    sh.row_levels = next.row_levels.iter().copied().collect();
                    sh.col_levels = next.col_levels.iter().copied().collect();
                    sh.layout_dirty = true;
                }
                if prev.summary_below != next.summary_below
                    || prev.summary_right != next.summary_right
                    || prev.symbols != next.symbols
                {
                    sh.outline_summary_below = next.summary_below;
                    sh.outline_summary_right = next.summary_right;
                    sh.outline_symbols = next.symbols;
                    sh.outline_pr_dirty = true;
                }
                sh.bump_display_style_revision();
                (true, false)
            }
            SheetMetaKind::Sparklines { after, .. } => {
                if !sparklines_have_unique_anchors(after) {
                    return (false, false);
                }
                let Some(sh) = self.sheets.get_mut(sheet) else {
                    return (false, false);
                };
                let prev = canonical_sparklines(&sh.sparklines);
                let next = canonical_sparklines(after);
                if prev == next {
                    return (false, false);
                }
                sh.sparklines = next;
                sh.sparklines_dirty = true;
                sh.bump_display_style_revision();
                (true, false)
            }
            SheetMetaKind::TabColor { after, .. } => {
                let Some(sh) = self.sheets.get_mut(sheet) else {
                    return (false, false);
                };
                if sh.tab_color == *after {
                    return (false, false);
                }
                sh.tab_color = *after;
                sh.tab_color_dirty = true;
                (true, false)
            }
            SheetMetaKind::Scenarios { after, .. } => {
                let Some(sh) = self.sheets.get_mut(sheet) else {
                    return (false, false);
                };
                if ScenarioState::capture(sh) == **after {
                    return (false, false);
                }
                sh.scenarios = crate::scenarios::portable_records(&sh.scenarios, &after.scenarios);
                sh.scenario_settings.current = after.current;
                sh.scenario_settings.show = after.show;
                sh.scenario_settings.sqref.clone_from(&after.sqref);
                sh.scenarios_dirty = true;
                (true, false)
            }
            SheetMetaKind::IgnoredErrors(items) => {
                let Some(sh) = self.sheets.get_mut(sheet) else {
                    return (false, false);
                };
                let mut changed = false;
                for &(r, c, ig) in items {
                    let cur = sh.ignored_errors.contains(&(r, c));
                    if cur != ig {
                        if ig {
                            sh.ignored_errors.insert((r, c));
                        } else {
                            sh.ignored_errors.remove(&(r, c));
                        }
                        changed = true;
                    }
                }
                if changed {
                    sh.ignored_errors_dirty = true;
                    sh.bump_display_style_revision();
                }
                (changed, false)
            }
            SheetMetaKind::SheetView {
                show_gridlines,
                show_headings,
            } => {
                let Some(sh) = self.sheets.get_mut(sheet) else {
                    return (false, false);
                };
                if sh.show_gridlines == *show_gridlines && sh.show_headings == *show_headings {
                    return (false, false);
                }
                sh.show_gridlines = *show_gridlines;
                sh.show_headings = *show_headings;
                sh.view_dirty = true;
                sh.bump_display_style_revision();
                (true, false)
            }
            SheetMetaKind::SheetProtection {
                after,
                after_ranges,
                ..
            } => {
                if after.as_deref().is_some_and(|p| !p.sheet) {
                    return (false, false);
                }
                let Some(sh) = self.sheets.get_mut(sheet) else {
                    return (false, false);
                };
                let mut changed = false;
                if sh.protection.as_ref() != after.as_deref() {
                    sh.protection = after.as_deref().cloned();
                    sh.protect_dirty = true;
                    changed = true;
                }
                if sh.protected_ranges != *after_ranges {
                    sh.protected_ranges.clone_from(after_ranges);
                    sh.protected_ranges_dirty = true;
                    changed = true;
                }
                if changed {
                    sh.bump_display_style_revision();
                }
                (changed, changed && !self.calc_manual && self.reads_formula_text())
            }
            SheetMetaKind::WorkbookProtection { after, .. } => {
                if sheet != 0
                    || after
                        .as_deref()
                        .is_some_and(|p| !p.lock_structure && !p.lock_windows && !p.has_revision_protection())
                {
                    return (false, false);
                }
                if self.protection.as_ref() == after.as_deref() {
                    return (false, false);
                }
                self.protection = after.as_deref().cloned();
                self.protection_dirty = true;
                (true, false)
            }
            SheetMetaKind::ClearOpenPassword { .. } => {
                if sheet == 0 {
                    self.host_has_open_password = false;
                }
                if sheet != 0 || self.encryption.is_none() {
                    return (false, false);
                }
                self.encryption = None;
                (true, false)
            }
            SheetMetaKind::CalcSettings { after, .. } => {
                if sheet != 0 {
                    return (false, false);
                }
                let prev = CalcSettings::capture(self);
                if !self.install_calc_settings(after) {
                    return (false, false);
                }
                let needs_recalc = calc_settings_need_recalc(&prev, after);
                (true, needs_recalc)
            }
            SheetMetaKind::ExternalLinks {
                after,
                removed_after,
                ..
            } => {
                if sheet != 0 {
                    return (false, false);
                }
                if self.links == *after && self.links_removed == *removed_after {
                    return (false, false);
                }
                self.links.clone_from(after);
                self.links_removed = *removed_after;
                (true, !self.calc_manual)
            }
            SheetMetaKind::ExternalSources { before, after } => {
                if sheet != 0 { return (false, false); }
                let mut merged = crate::cell_shift_patch::merge_overlay_full_sources(&self.sources, after, false);
                let prior = before.iter().map(|s| (s.name.as_str(), s)).collect::<HashMap<_, _>>();
                let local = self.sources.iter().map(|s| (s.name.as_str(), s)).collect::<HashMap<_, _>>();
                for (out, remote) in merged.iter_mut().zip(after) {
                    if let Some(base) = prior.get(remote.name.as_str())
                        && local.get(remote.name.as_str()) == Some(base) && *base != remote {
                        *out = remote.clone();
                    }
                }
                if self.sources == merged { return (false, false); }
                self.sources = merged;
                (true, false)
            }
            SheetMetaKind::LegacyArrays { after, .. } => {
                let Some(sh) = self.sheets.get_mut(sheet) else {
                    return (false, false);
                };
                if !install_legacy_arrays_on_sheet(sh, after) {
                    return (false, false);
                }
                (true, !self.calc_manual)
            }
            _ => (false, false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cell_shift_patch::CellShiftOverlay,
        crypto::EncryptionSettings,
        file_sharing::FileSharing,
        protection::{ProtPerms, ProtectedRange, SheetProtection, WorkbookProtection},
        scenarios::Scenario,
        sparkline::{EmptyAs, SparkKind},
        sync::{
            HELLO_CAPABILITY_REGISTRY, Msg, PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_MIN_SUPPORTED,
            decode_msg_compact, encode_msg_compact,
        },
        tx::{RecalcScope, TxCollabPayload, WorkbookTx},
        undo::UndoStack,
    };

    #[test]
    fn h9_protection_from_a_peer_recalculates_formulatext() {
        let mut wb = Workbook::new_blank();
        let protection = |on: bool| SheetMetaKind::SheetProtection {
            before: None,
            after: on.then(Box::default),
            before_ranges: Vec::new(),
            after_ranges: Vec::new(),
            password: None,
        };
        assert_eq!(wb.apply_remote_peer_eq_meta(0, &protection(true)), (true, false));
        assert_eq!(wb.apply_remote_peer_eq_meta(0, &protection(false)), (true, false));
        wb.sheet_mut(0).set(
            0,
            0,
            crate::Cell { value: crate::Value::Empty, formula: Some("=FORMULATEXT(B1)".into()) },
        );
        assert_eq!(wb.apply_remote_peer_eq_meta(0, &protection(true)), (true, true));
        assert_eq!(wb.apply_remote_peer_eq_meta(0, &protection(true)), (false, false));
        assert_eq!(wb.apply_remote_peer_eq_meta(0, &protection(false)), (true, true));
    }

    #[test]
    fn h9_protecting_a_sheet_recalculates_formulatext() {
        let mut wb = Workbook::new_blank();
        let kind = SheetMetaKind::SheetProtection {
            before: None,
            after: Some(Box::default()),
            before_ranges: Vec::new(),
            after_ranges: Vec::new(),
            password: None,
        };
        assert!(!wb.meta_kind_needs_recalc(&kind));
        wb.sheet_mut(0).set(
            0,
            0,
            crate::Cell { value: crate::Value::Empty, formula: Some("=formulatext(B1)".into()) },
        );
        assert!(wb.meta_kind_needs_recalc(&kind));
        wb.calc_manual = true;
        assert!(!wb.meta_kind_needs_recalc(&kind));
    }

    #[test]
    fn gen6_peer_eq_wire_roundtrip_bounds_redaction_and_audit_mode_req() {
        // The Gen 6 metadata wire format is still supported without another Hello flag.
        assert_eq!(PROTOCOL_GEN_CURRENT, 15);
        assert_eq!(PROTOCOL_GEN_MIN_SUPPORTED, 14);
        assert_eq!(crate::sync::PROTOCOL_GEN_PEER_EQ_META, 6);
        assert_eq!(HELLO_CAPABILITY_REGISTRY.len(), 14);

        let mut page = PageSetup::default();
        page.landscape = true;
        page.print_area = Some((0, 0, 10, 5));
        page.row_breaks = vec![4, 8];
        let page_kind = SheetMetaKind::PageSetup {
            before: Box::new(PageSetup::default()),
            after: Box::new(page.clone()),
        };
        assert!(page_kind.valid(0));
        assert!(page_kind.is_peer_eq_meta());
        assert!(page_kind.is_host_arbitrated_meta());
        assert!(page_kind.requires_gen6_sync());
        assert!(!page_kind.is_workbook_level());

        // Non-finite margin rejected by valid().
        let mut bad_page = PageSetup::default();
        bad_page.margins[0] = f32::NAN;
        assert!(!SheetMetaKind::PageSetup {
            before: Box::new(PageSetup::default()),
            after: Box::new(bad_page),
        }
        .valid(0));

        // Outline bounds check.
        let outline_kind = SheetMetaKind::Outline {
            before: Box::new(OutlineState::default()),
            after: Box::new(OutlineState {
                row_levels: vec![(1, 1), (2, 2)],
                col_levels: vec![(0, 1)],
                summary_below: false,
                summary_right: false,
                symbols: false,
            }),
        };
        assert!(outline_kind.valid(0));
        assert!(!SheetMetaKind::Outline {
            before: Box::new(OutlineState::default()),
            after: Box::new(OutlineState {
                row_levels: vec![(1, 8)],
                ..Default::default()
            }),
        }
        .valid(0));

        // Protection redaction strips plaintext passwords while keeping hashes & ranges.
        let sp = SheetProtection::new_with_password("s3cret");
        let pr = ProtectedRange::new("AllowEdit", vec![(0, 0, 2, 2)], "rngpw");
        let prot_kind = SheetMetaKind::SheetProtection {
            before: Some(Box::new(sp.clone())),
            after: None,
            before_ranges: vec![pr.clone()],
            after_ranges: Vec::new(),
            password: Some("s3cret".into()),
        };
        assert!(prot_kind.valid(0));
        let redacted = prot_kind.redacted();
        match &redacted {
            SheetMetaKind::SheetProtection { password, .. } => assert!(password.is_none()),
            other => panic!("expected SheetProtection, got {other:?}"),
        }
        assert!(prot_kind.inverted().is_none());

        // Workbook-level variants reject sheet != 0.
        let wb_prot = SheetMetaKind::WorkbookProtection {
            before: None,
            after: Some(Box::new(WorkbookProtection::new_with_password(
                "wbpw", true, false,
            ))),
            password: Some("wbpw".into()),
        };
        assert!(wb_prot.valid(0));
        assert!(!wb_prot.valid(1));
        assert!(wb_prot.is_workbook_level());
        assert!(matches!(
            wb_prot.redacted(),
            SheetMetaKind::WorkbookProtection { password: None, .. }
        ));

        let clear_pw = SheetMetaKind::ClearOpenPassword {
            password: "open-secret".into(),
        };
        assert!(clear_pw.valid(0));
        assert!(!clear_pw.valid(2));
        assert!(matches!(
            clear_pw.redacted(),
            SheetMetaKind::ClearOpenPassword { ref password } if password.is_empty()
        ));

        let calc_kind = SheetMetaKind::CalcSettings {
            before: Box::new(CalcSettings {
                calc_manual: false,
                calc_iterate: false,
                calc_max_iterations: 100,
                calc_max_change: 0.001,
                precision_as_displayed: false,
                date_1904: false,
            }),
            after: Box::new(CalcSettings {
                calc_manual: true,
                calc_iterate: true,
                calc_max_iterations: 50,
                calc_max_change: 0.01,
                precision_as_displayed: true,
                date_1904: true,
            }),
        };
        assert!(calc_kind.valid(0));
        assert!(!calc_kind.valid(1));
        assert!(!SheetMetaKind::CalcSettings {
            before: Box::new(CalcSettings {
                calc_manual: false,
                calc_iterate: false,
                calc_max_iterations: 0,
                calc_max_change: 0.001,
                precision_as_displayed: false,
                date_1904: false,
            }),
            after: Box::new(CalcSettings {
                calc_manual: false,
                calc_iterate: false,
                calc_max_iterations: 100,
                calc_max_change: 0.001,
                precision_as_displayed: false,
                date_1904: false,
            }),
        }
        .valid(0));

        // JSON + compact v3 roundtrip for AuditModeReq and SheetMetaOp.
        let audit_req = Msg::AuditModeReq {
            site: 2,
            strict: true,
        };
        assert!(audit_req.is_within_limits());
        assert!(audit_req.validate_guest_write(10).is_ok());
        let compact = encode_msg_compact(&audit_req);
        match decode_msg_compact(&compact) {
            Some(Msg::AuditModeReq {
                site: 2,
                strict: true,
            }) => {}
            other => panic!("expected AuditModeReq compact roundtrip, got {other:?}"),
        }

        // SaveRejected & AuditModeRejected: host-only (guests cannot spoof), bounded length, compact roundtrip.
        for msg in [
            Msg::SaveRejected {
                reason: "主持人工作簿尚未保存，无法远程写入".into(),
            },
            Msg::AuditModeRejected {
                reason: "仅 .xlsx 工作簿支持内嵌编辑审计".into(),
            },
        ] {
            assert!(msg.is_within_limits());
            assert!(msg.validate_guest_write(10).is_err());
            let c = encode_msg_compact(&msg);
            let dec = decode_msg_compact(&c).expect("compact roundtrip");
            assert!(dec.is_within_limits());
        }
        assert!(!Msg::SaveRejected {
            reason: "x".repeat(crate::sync::MAX_SHORT_TEXT + 1),
        }
        .is_within_limits());
        assert!(!Msg::AuditModeRejected {
            reason: "x".repeat(crate::sync::MAX_SHORT_TEXT + 1),
        }
        .is_within_limits());

        // RangeUnlockReq (guest -> host) and RangeUnlockResult (host -> guest only): bounds & compact v3 roundtrip.
        let unlock_req = Msg::RangeUnlockReq {
            site: 2,
            sheet: 0,
            title: "AreaA".into(),
            password: "rng1".into(),
        };
        assert!(unlock_req.is_within_limits());
        assert!(unlock_req.validate_guest_write(10).is_ok());
        match decode_msg_compact(&encode_msg_compact(&unlock_req)) {
            Some(Msg::RangeUnlockReq {
                site: 2,
                sheet: 0,
                ref title,
                ref password,
            }) if title == "AreaA" && password == "rng1" => {}
            other => panic!("expected RangeUnlockReq compact roundtrip, got {other:?}"),
        }
        assert!(!Msg::RangeUnlockReq {
            site: 2,
            sheet: crate::sync::MAX_SHEET_INDEX,
            title: "AreaA".into(),
            password: "rng1".into(),
        }
        .is_within_limits());
        assert!(!Msg::RangeUnlockReq {
            site: 2,
            sheet: 0,
            title: String::new(),
            password: "rng1".into(),
        }
        .is_within_limits());
        assert!(!Msg::RangeUnlockReq {
            site: 2,
            sheet: 0,
            title: "x".repeat(crate::sync::MAX_SHORT_TEXT + 1),
            password: "rng1".into(),
        }
        .is_within_limits());
        assert!(!Msg::RangeUnlockReq {
            site: 2,
            sheet: 0,
            title: "AreaA".into(),
            password: "x".repeat(crate::sync::MAX_SHORT_TEXT + 1),
        }
        .is_within_limits());

        let unlock_res = Msg::RangeUnlockResult {
            sheet: 0,
            title: "AreaA".into(),
            granted: true,
            reason: String::new(),
        };
        assert!(unlock_res.is_within_limits());
        assert!(unlock_res.validate_guest_write(10).is_err());
        match decode_msg_compact(&encode_msg_compact(&unlock_res)) {
            Some(Msg::RangeUnlockResult {
                sheet: 0,
                ref title,
                granted: true,
                ref reason,
            }) if title == "AreaA" && reason.is_empty() => {}
            other => panic!("expected RangeUnlockResult compact roundtrip, got {other:?}"),
        }
        assert!(!Msg::RangeUnlockResult {
            sheet: crate::sync::MAX_SHEET_INDEX,
            title: "AreaA".into(),
            granted: false,
            reason: String::new(),
        }
        .is_within_limits());
        assert!(!Msg::RangeUnlockResult {
            sheet: 0,
            title: "x".repeat(crate::sync::MAX_SHORT_TEXT + 1),
            granted: false,
            reason: String::new(),
        }
        .is_within_limits());
        assert!(!Msg::RangeUnlockResult {
            sheet: 0,
            title: "AreaA".into(),
            granted: false,
            reason: "x".repeat(crate::sync::MAX_SHORT_TEXT + 1),
        }
        .is_within_limits());

        let meta_msg = Msg::SheetMetaOp {
            site: 2,
            sheet: 0,
            ts: 5,
            kind: outline_kind.clone(),
        };
        assert!(meta_msg.is_within_limits());
        assert!(meta_msg.validate_guest_write(10).is_ok());
        let compact_meta = encode_msg_compact(&meta_msg);
        match decode_msg_compact(&compact_meta) {
            Some(Msg::SheetMetaOp {
                site: 2,
                sheet: 0,
                kind,
                ..
            }) => assert_eq!(kind, outline_kind),
            other => panic!("expected SheetMetaOp Outline compact roundtrip, got {other:?}"),
        }
    }

    #[test]
    fn gen6_peer_eq_protection_security_and_protop_admission() {
        let mut wb = Workbook::new_blank();
        let sheet_pw = SheetProtection::new_with_password("sh-pass");
        let wb_pw = WorkbookProtection::new_with_password("wb-pass", true, true);
        let pr = ProtectedRange::new("EditBox", vec![(1, 1, 2, 2)], "rng-pass");

        // 1. Protect sheet via local helper & check admission.
        let protect_kind = SheetMetaKind::SheetProtection {
            before: None,
            after: Some(Box::new(sheet_pw.clone())),
            before_ranges: Vec::new(),
            after_ranges: vec![pr.clone()],
            password: None,
        };
        assert!(wb.sheet_meta_admission(0, &protect_kind).is_ok());
        let edit = wb.apply_local_sheet_meta(0, &protect_kind).expect("protect applied");
        assert!(edit.is_empty(), "protection changes are non-undoable");
        assert!(wb.sheets[0].protect_dirty && wb.sheets[0].protected_ranges_dirty && wb.dirty);

        // 2. Forged unprotect without password or with wrong password MUST be rejected.
        let forged_no_pw = SheetMetaKind::SheetProtection {
            before: Some(Box::new(sheet_pw.clone())),
            after: None,
            before_ranges: vec![pr.clone()],
            after_ranges: vec![pr.clone()],
            password: None,
        };
        assert!(wb.sheet_meta_admission(0, &forged_no_pw).is_err());

        let forged_bad_pw = SheetMetaKind::SheetProtection {
            before: Some(Box::new(sheet_pw.clone())),
            after: None,
            before_ranges: vec![pr.clone()],
            after_ranges: vec![pr.clone()],
            password: Some("wrong".into()),
        };
        assert!(wb.sheet_meta_admission(0, &forged_bad_pw).is_err());

        // 3. Forged protected-range injection/removal while sheet is protected MUST require sheet password.
        let forged_range_edit = SheetMetaKind::SheetProtection {
            before: Some(Box::new(sheet_pw.clone())),
            after: Some(Box::new(sheet_pw.clone())),
            before_ranges: vec![pr.clone()],
            after_ranges: vec![ProtectedRange::new("Bypass", vec![(0, 0, 10, 10)], "")],
            password: None,
        };
        assert!(wb.sheet_meta_admission(0, &forged_range_edit).is_err());

        // 4. Stale CAS (before == None while protected) MUST be rejected.
        let stale_cas = SheetMetaKind::SheetProtection {
            before: None,
            after: None,
            before_ranges: Vec::new(),
            after_ranges: Vec::new(),
            password: Some("sh-pass".into()),
        };
        assert!(wb.sheet_meta_admission(0, &stale_cas).is_err());

        // 5. ProtOp enforcement on protected sheet (select-only perms deny page, outline, sparklines, scenarios, locked ignored_errors).
        let mut page2 = PageSetup::default();
        page2.landscape = true;
        assert!(wb
            .sheet_meta_admission(
                0,
                &SheetMetaKind::PageSetup {
                    before: Box::new(PageSetup::default()),
                    after: Box::new(page2),
                },
            )
            .is_err());
        assert!(wb
            .sheet_meta_admission(
                0,
                &SheetMetaKind::Outline {
                    before: Box::new(OutlineState::default()),
                    after: Box::new(OutlineState {
                        row_levels: vec![(1, 1)],
                        ..Default::default()
                    }),
                },
            )
            .is_err());
        assert!(wb
            .sheet_meta_admission(
                0,
                &SheetMetaKind::Sparklines {
                    before: Vec::new(),
                    after: vec![Sparkline {
                        r: 0,
                        c: 0,
                        rect: (0, 1, 0, 3),
                        ..Default::default()
                    }],
                },
            )
            .is_err());
        assert!(wb
            .sheet_meta_admission(
                0,
                &SheetMetaKind::Scenarios {
                    before: Box::new(ScenarioState::default()),
                    after: Box::new(ScenarioState {
                        scenarios: vec![crate::cell_shift_patch::PortableScenario::capture(
                            &Scenario::new("S1"),
                        )],
                        ..Default::default()
                    }),
                },
            )
            .is_err());
        // Locked cell ignored-error denied on protected sheet; SheetView still allowed.
        assert!(wb
            .sheet_meta_admission(0, &SheetMetaKind::IgnoredErrors(vec![(0, 0, true)]))
            .is_err());
        assert!(wb
            .sheet_meta_admission(
                0,
                &SheetMetaKind::SheetView {
                    show_gridlines: false,
                    show_headings: false,
                },
            )
            .is_ok());

        // 6. Correct password unprotects cleanly.
        let valid_unprotect = SheetMetaKind::SheetProtection {
            before: Some(Box::new(sheet_pw.clone())),
            after: None,
            before_ranges: vec![pr.clone()],
            after_ranges: vec![pr.clone()],
            password: Some("sh-pass".into()),
        };
        assert!(wb.sheet_meta_admission(0, &valid_unprotect).is_ok());

        // 7. WorkbookProtection lock_structure blocks TabColor; lock_windows blocks Freeze; unprotect requires wb password.
        let lock_wb = SheetMetaKind::WorkbookProtection {
            before: None,
            after: Some(Box::new(wb_pw.clone())),
            password: None,
        };
        assert!(wb.sheet_meta_admission(0, &lock_wb).is_ok());
        assert!(wb.apply_local_sheet_meta(0, &lock_wb).is_some());
        assert!(wb
            .sheet_meta_admission(
                0,
                &SheetMetaKind::TabColor {
                    before: None,
                    after: Some([255, 0, 0]),
                },
            )
            .is_err());
        assert!(wb
            .sheet_meta_admission(0, &SheetMetaKind::Freeze(Some((1, 0))))
            .is_err());
        assert!(wb
            .sheet_meta_admission(
                0,
                &SheetMetaKind::WorkbookProtection {
                    before: Some(Box::new(wb_pw.clone())),
                    after: None,
                    password: Some("wrong".into()),
                },
            )
            .is_err());
        assert!(wb
            .sheet_meta_admission(
                0,
                &SheetMetaKind::WorkbookProtection {
                    before: Some(Box::new(wb_pw.clone())),
                    after: None,
                    password: Some("wb-pass".into()),
                },
            )
            .is_ok());

        // 8. ClearOpenPassword requires exact open password; wrong/empty password rejected.
        wb.encryption = Some(EncryptionSettings {
            password: "open-123".into(),
            spin: 100_000,
        });
        assert!(wb
            .sheet_meta_admission(
                0,
                &SheetMetaKind::ClearOpenPassword {
                    password: String::new(),
                },
            )
            .is_err());
        assert!(wb
            .sheet_meta_admission(
                0,
                &SheetMetaKind::ClearOpenPassword {
                    password: "wrong".into(),
                },
            )
            .is_err());
        assert!(wb
            .sheet_meta_admission(
                0,
                &SheetMetaKind::ClearOpenPassword {
                    password: "open-123".into(),
                },
            )
            .is_ok());

        // 9. Host correction frames never leak passwords.
        let corr = wb.capture_meta_correction(0, &forged_bad_pw).unwrap();
        match corr {
            SheetMetaKind::SheetProtection {
                after, password, ..
            } => {
                assert_eq!(after.as_deref(), Some(&sheet_pw));
                assert!(password.is_none());
            }
            other => panic!("expected SheetProtection correction, got {other:?}"),
        }
        assert!(wb
            .capture_meta_correction(
                0,
                &SheetMetaKind::ClearOpenPassword {
                    password: "x".into(),
                },
            )
            .is_none());

        // 10. Permitting FormatRows unlocks row outline edits while still blocking col outline edits.
        let mut row_only_prot = SheetProtection::default();
        row_only_prot.perms = ProtPerms {
            format_rows: true,
            ..ProtPerms::select_only()
        };
        wb.sheets[0].protection = Some(row_only_prot);
        assert!(wb
            .sheet_meta_admission(
                0,
                &SheetMetaKind::Outline {
                    before: Box::new(OutlineState::default()),
                    after: Box::new(OutlineState {
                        row_levels: vec![(2, 1)],
                        ..Default::default()
                    }),
                },
            )
            .is_ok());
        assert!(wb
            .sheet_meta_admission(
                0,
                &SheetMetaKind::Outline {
                    before: Box::new(OutlineState::default()),
                    after: Box::new(OutlineState {
                        col_levels: vec![(2, 1)],
                        ..Default::default()
                    }),
                },
            )
            .is_err());

        // 11. Host-side verify_protected_range_unlock validates range title & password.
        assert!(wb.verify_protected_range_unlock(0, "EditBox", "rng-pass").is_ok());
        assert!(wb.verify_protected_range_unlock(0, "EditBox", "wrong").is_err());
        assert!(wb.verify_protected_range_unlock(0, "Missing", "rng-pass").is_err());
        assert!(wb.verify_protected_range_unlock(9, "EditBox", "rng-pass").is_err());
    }

    #[test]
    fn gen6_peer_eq_undo_redo_respects_sheet_and_workbook_protection() {
        let mut wb = Workbook::new_blank();
        let mut undo = UndoStack::new();
        undo.site = 2;

        // Record a PageSetup edit and a TabColor edit while unprotected.
        let mut p2 = PageSetup::default();
        p2.landscape = true;
        let e_page = wb
            .apply_local_sheet_meta(
                0,
                &SheetMetaKind::PageSetup {
                    before: Box::new(PageSetup::default()),
                    after: Box::new(p2.clone()),
                },
            )
            .expect("page setup applied");
        undo.push_meta("页面设置", (0, 0, 0), e_page);

        let e_tab = wb
            .apply_local_sheet_meta(
                0,
                &SheetMetaKind::TabColor {
                    before: None,
                    after: Some([10, 20, 30]),
                },
            )
            .expect("tab color applied");
        undo.push_meta("标签颜色", (0, 0, 0), e_tab);

        // Lock workbook structure -> TabColor undo MUST be blocked without popping undo stack or mutating tab_color!
        wb.protection = Some(WorkbookProtection::new_with_password("wbpw", true, false));
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
        assert_eq!(wb.sheets[0].tab_color, Some([10, 20, 30]));
        assert_eq!(undo.undo_label(), Some("标签颜色"));

        // Unlock workbook structure -> TabColor undo succeeds cleanly.
        wb.protection = None;
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].tab_color, None);

        // Protect sheet -> PageSetup undo MUST be blocked without popping undo stack or mutating sh.page!
        wb.sheets[0].protection = Some(SheetProtection::new_with_password("shpw"));
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
        assert_eq!(wb.sheets[0].page, p2);
        assert_eq!(undo.undo_label(), Some("页面设置"));

        // Unprotect sheet -> PageSetup undo and redo both succeed cleanly.
        wb.sheets[0].protection = None;
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].page, PageSetup::default());

        // Re-protect sheet -> PageSetup redo MUST also be blocked without mutating sh.page!
        wb.sheets[0].protection = Some(SheetProtection::new_with_password("shpw"));
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_none());
        assert_eq!(wb.sheets[0].page, PageSetup::default());

        wb.sheets[0].protection = None;
        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[0].page, p2);
    }

    #[test]
    fn gen6_peer_eq_local_apply_remote_sync_undo_redo_and_zoom_local() {
        let mut host = Workbook::new_blank();
        let mut peer = Workbook::new_blank();
        let mut undo = UndoStack::new();
        undo.site = 2;

        // 1. Local zoom stays strictly non-dirty.
        assert!(host.set_sheet_zoom_local(0, 150));
        assert_eq!(host.sheets[0].zoom_scale, 150);
        assert!(!host.dirty && !host.sheets[0].view_dirty);
        assert!(!host.set_sheet_zoom_local(0, 150));

        // 2. Apply PageSetup, Outline, Sparklines (unsorted input -> canonical (c, r)), TabColor, Scenarios, IgnoredErrors, CalcSettings.
        let mut p_after = PageSetup::default();
        p_after.landscape = true;
        p_after.row_breaks = vec![5];
        let k_page = SheetMetaKind::PageSetup {
            before: Box::new(host.capture_page_setup(0).unwrap()),
            after: Box::new(p_after.clone()),
        };
        let e_page = host.apply_local_sheet_meta(0, &k_page).unwrap();
        assert!(host.apply_local_sheet_meta(0, &k_page).is_none(), "repeat must be no-op");
        undo.push_meta("页面设置", (0, 0, 0), e_page);
        assert!(undo.next_changes_peer_eq_meta(false));

        let sp_b = Sparkline {
            r: 0,
            c: 3,
            rect: (0, 0, 0, 2),
            kind: SparkKind::Column,
            empty: EmptyAs::Zero,
            ..Default::default()
        };
        let sp_a = Sparkline {
            r: 5,
            c: 1,
            rect: (5, 0, 5, 0),
            ..Default::default()
        };
        let k_spark = SheetMetaKind::Sparklines {
            before: Vec::new(),
            after: vec![sp_b.clone(), sp_a.clone()],
        };
        let e_spark = host.apply_local_sheet_meta(0, &k_spark).unwrap();
        // Stored sorted by (c, r) for O(log S) binary search.
        assert_eq!(host.sheets[0].sparklines, vec![sp_a.clone(), sp_b.clone()]);
        undo.push_meta("迷你图", (0, 0, 0), e_spark);

        let k_calc = SheetMetaKind::CalcSettings {
            before: Box::new(host.capture_calc_settings()),
            after: Box::new(CalcSettings {
                calc_manual: false,
                calc_iterate: true,
                calc_max_iterations: 40,
                calc_max_change: 0.005,
                precision_as_displayed: true,
                date_1904: true,
            }),
        };
        let e_calc = host.apply_local_sheet_meta(0, &k_calc).unwrap();
        undo.push_meta("计算设置", (0, 0, 0), e_calc);

        let k_freeze = SheetMetaKind::Freeze(Some((2, 1)));
        assert!(host.apply_local_sheet_meta(0, &k_freeze).unwrap().is_empty());
        assert!(host.sheets[0].freeze_dirty && !host.sheets[0].layout_dirty);

        // 3. Apply all frames on peer via WorkbookTx::apply_remote_sync.
        let commit = WorkbookTx::apply_remote_sync(
            &mut peer,
            &TxCollabPayload {
                meta: vec![
                    (0, k_page.clone()),
                    (0, k_spark.clone()),
                    (0, k_calc.clone()),
                    (0, k_freeze.clone()),
                ],
                ..Default::default()
            },
        )
        .expect("remote sync");
        assert_eq!(commit.effects.recalc, RecalcScope::Full);
        assert_eq!(peer.sheets[0].page, p_after);
        assert_eq!(peer.sheets[0].sparklines, vec![sp_a, sp_b]);
        assert_eq!(peer.date_system, DateSystem::D1904);
        assert!(peer.precision_as_displayed && peer.calc_iterate);
        assert_eq!(peer.sheets[0].freeze, Some((2, 1)));
        assert!(peer.sheets[0].freeze_dirty && !peer.sheets[0].layout_dirty);

        // 4. Undo CalcSettings -> reverts date_system/calc_iterate, emits inverted CalcSettings, sets recalc.
        assert!(undo.undo_workbook(&mut host, |_, _, _, _| true).is_some());
        assert_eq!(host.date_system, DateSystem::D1900);
        assert!(!host.calc_iterate);
        assert!(undo.take_needs_recalc());
        let calc_undo_sync = undo.take_meta_sync();
        assert!(matches!(
            calc_undo_sync.as_slice(),
            [(0, SheetMetaKind::CalcSettings { after, .. })] if !after.date_1904 && !after.calc_iterate
        ));
        // Redo CalcSettings restores D1904 & emits forward CalcSettings.
        assert!(undo.redo_workbook(&mut host, |_, _, _, _| true).is_some());
        assert_eq!(host.date_system, DateSystem::D1904);
        assert!(undo.take_needs_recalc());
        assert!(matches!(
            undo.take_meta_sync().as_slice(),
            [(0, SheetMetaKind::CalcSettings { after, .. })] if after.date_1904
        ));

        // Undo CalcSettings, Sparklines, PageSetup and verify CAS blocks stale undo!
        assert!(undo.undo_workbook(&mut host, |_, _, _, _| true).is_some());
        // Simulate concurrent peer changing sparklines before our undo: CAS must leave history intact!
        host.sheets[0].sparklines.clear();
        assert!(undo.undo_workbook(&mut host, |_, _, _, _| true).is_none());
        assert_eq!(undo.undo_label(), Some("迷你图"));
    }

    #[test]
    fn gen6_overlay_captures_outline_pr_wb_protection_file_sharing_and_gen5_compat() {
        let mut host = Workbook::new_blank();
        host.sheets[0].outline_summary_below = false;
        host.sheets[0].outline_summary_right = false;
        host.sheets[0].outline_symbols = false;
        host.sheets[0].protected_ranges.push(ProtectedRange::new(
            "TeamA",
            vec![(0, 0, 5, 2)],
            "pw1",
        ));
        host.protection = Some(WorkbookProtection::new_with_password("wb1", true, false));
        let mut fs = FileSharing::new(true, "Alice".into(), Some(0x1234));
        let _ = fs.authorize("wrong"); // remains false; test true via direct policy match below
        host.file_sharing = Some(fs.clone());
        host.encryption = Some(EncryptionSettings {
            password: "secret".into(),
            spin: 100_000,
        });
        host.document_signature_source = Some([0xAB; 32]);

        let overlay = CellShiftOverlay::capture(&host);
        assert!(overlay.wire_valid());
        assert!(overlay.has_gen6_metadata());
        assert_eq!(overlay.has_open_password(), Some(true));
        assert_eq!(overlay.has_document_signature(), Some(true));
        assert_eq!(overlay.wb_protection(), host.protection.as_ref());
        assert!(overlay
            .file_sharing()
            .is_some_and(|f| f.same_policy(&fs)));

        // Plaintext open password MUST NEVER appear in serialized overlay JSON!
        let json = serde_json::to_string(&overlay).unwrap();
        assert!(!json.contains("secret"));
        let decoded: CellShiftOverlay = serde_json::from_str(&json).unwrap();
        assert!(decoded.wire_valid());

        // Blank guest adopts all Gen 6 overlay metadata cleanly.
        let mut guest = Workbook::new_blank();
        assert!(decoded.apply_to_adopting_sheets(&mut guest));
        assert!(!guest.sheets[0].outline_summary_below);
        assert!(!guest.sheets[0].outline_summary_right);
        assert!(!guest.sheets[0].outline_symbols);
        assert_eq!(guest.sheets[0].protected_ranges, host.sheets[0].protected_ranges);
        assert_eq!(guest.protection, host.protection);
        assert!(guest.file_sharing.as_ref().is_some_and(|f| f.same_policy(&fs)));
        assert!(guest.encryption.is_none());
        assert!(guest.host_has_open_password, "受邀者要知道原文件有密码");
        // 受邀者接手主持后，后来加入的人同样要知道。
        assert_eq!(CellShiftOverlay::capture(&guest).has_open_password(), Some(true));
        assert!(guest.document_signature_source.is_none());

        // Clean disk-backed guest joining identical host stays 100% clean (zero spurious dirty).
        let mut disk_guest = host.clone();
        disk_guest.dirty = false;
        disk_guest.protection_dirty = false;
        disk_guest.sheets[0].outline_pr_dirty = false;
        disk_guest.sheets[0].protected_ranges_dirty = false;
        assert!(decoded.apply_to(&mut disk_guest));
        assert!(!disk_guest.host_has_open_password, "自己有密码的不用再提醒");
        assert!(!disk_guest.dirty);
        assert!(!disk_guest.protection_dirty);
        assert!(!disk_guest.sheets[0].outline_pr_dirty);

        // Host clears open password & resets outline_pr back to true -> disk guest converges!
        host.encryption = None;
        host.sheets[0].outline_summary_below = true;
        host.sheets[0].outline_summary_right = true;
        host.sheets[0].outline_symbols = true;
        host.protection = None;
        let cleared_overlay = CellShiftOverlay::capture(&host);
        assert!(cleared_overlay.apply_to(&mut disk_guest));
        assert!(disk_guest.encryption.is_none());
        assert!(cleared_overlay.apply_to(&mut guest) && !guest.host_has_open_password);
        assert!(disk_guest.protection.is_none());
        assert!(disk_guest.sheets[0].outline_summary_below);
        assert!(disk_guest.sheets[0].outline_pr_dirty);

        // Simulated Gen 5 overlay (no `has_gen6_metadata`, no `wb_protection`, no `outline_summary_*`)
        // MUST NOT wipe a Gen 6 disk guest's local protection or outline_pr!
        let mut v: serde_json::Value = serde_json::to_value(&cleared_overlay).unwrap();
        let obj = v.as_object_mut().unwrap();
        obj.remove("has_gen6_metadata");
        obj.remove("wb_protection");
        obj.remove("file_sharing");
        obj.remove("has_open_password");
        obj.remove("has_document_signature");
        let gen5_overlay: CellShiftOverlay = serde_json::from_value(v).unwrap();
        assert!(!gen5_overlay.has_gen6_metadata());

        let mut gen6_disk = Workbook::new_blank();
        gen6_disk.protection = Some(WorkbookProtection::new_with_password("keep", true, false));
        gen6_disk.sheets[0].outline_summary_below = false;
        gen6_disk.encryption = Some(EncryptionSettings {
            password: "keep".into(),
            spin: 100_000,
        });
        assert!(gen5_overlay.apply_to(&mut gen6_disk));
        assert!(gen6_disk.protection.is_some());
        assert!(!gen6_disk.sheets[0].outline_summary_below);
        assert!(gen6_disk.encryption.is_some());
    }

    #[test]
    fn b3_gen6_external_links_sources_and_legacy_arrays_meta_overlay_and_undo() {
        use crate::external::{CsvOpts, Kind, Source};
        use crate::model::{Cell, CellRef, Value};
        use crate::xlinks::{ExternalBook, ExternalCache};
        use std::sync::Arc;

        // 1. ExternalLinks: cache with number, error, bool, and text roundtrips cleanly!
        let mut cache = ExternalCache::default();
        cache.insert((0, 0, 0), Value::Number(42.5));
        cache.insert((0, 0, 1), Value::Text("孤立代理\u{200b}text".into()));
        cache.insert((0, 1, 0), Value::Bool(true));
        let book = ExternalBook {
            index: 1,
            part: "xl/externalLinks/externalLink1.xml".into(),
            target: "budget.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            cache,
            ..Default::default()
        };

        let mut host = Workbook::new_blank();
        let before_links = host.capture_external_links();
        assert!(before_links.0.is_empty() && !before_links.1);

        let links_kind = SheetMetaKind::ExternalLinks {
            before: Vec::new(),
            after: vec![book.clone()],
            removed_before: false,
            removed_after: false,
        };
        assert!(links_kind.is_peer_eq_meta());
        assert!(links_kind.is_workbook_level());
        assert!(links_kind.valid(0));
        assert!(!links_kind.valid(1)); // workbook-level requires sheet == 0!
        assert!(host.meta_kind_needs_recalc(&links_kind));

        // Compact v3 wire roundtrip of ExternalLinks.
        let msg = Msg::SheetMetaOp {
            site: 2,
            sheet: 0,
            ts: 10,
            kind: links_kind.clone(),
        };
        assert!(msg.is_within_limits());
        let wire = encode_msg_compact(&msg);
        let decoded = decode_msg_compact(&wire).expect("decode ExternalLinks v3");
        assert!(matches!(
            decoded,
            Msg::SheetMetaOp {
                site: 2,
                sheet: 0,
                ts: 10,
                ref kind,
            } if *kind == links_kind
        ));

        assert!(host.sheet_meta_admission(0, &links_kind).is_ok());
        let edit = host
            .apply_local_sheet_meta(0, &links_kind)
            .expect("apply_local_sheet_meta ExternalLinks");
        assert!(edit.is_empty()); // ExternalLinks intentionally non-undoable via MetaEdit
        assert_eq!(host.links, vec![book.clone()]);

        // Stale CAS rejected, and capture_meta_correction returns authoritative state!
        assert!(host.sheet_meta_admission(0, &links_kind).is_err());
        let corr = host
            .capture_meta_correction(0, &links_kind)
            .expect("correction");
        let mut guest = Workbook::new_blank();
        let (applied, needs_recalc) = guest.apply_remote_peer_eq_meta(0, &corr);
        assert!(applied && needs_recalc);
        assert_eq!(guest.links, host.links);

        // 2. ExternalSources: live sync + CAS + undo/redo via record_link_registration & refresh_sizes!
        let src1 = Source {
            name: "csv_sales".into(),
            kind: Kind::Csv {
                path: "D:\\host\\sales.csv".into(),
                delim: ',',
                header: true,
            },
            at: (0, 0),
            target_sheet: Some("Sheet1".into()),
            rows: 10,
            cols: 3,
            csv_opts: Some(CsvOpts::default()),
        };
        let src_kind = SheetMetaKind::ExternalSources {
            before: Vec::new(),
            after: vec![src1.clone()],
        };
        assert!(src_kind.is_peer_eq_meta());
        assert!(src_kind.is_workbook_level());
        assert!(src_kind.valid(0));
        assert!(src_kind.inverted().is_some());
        assert!(host.sheet_meta_admission(0, &src_kind).is_ok());
        assert!(host.apply_local_sheet_meta(0, &src_kind).is_some());
        assert_eq!(host.sources, vec![src1.clone()]);
        assert!(guest.apply_remote_peer_eq_meta(0, &src_kind).0);
        assert_eq!(guest.sources, host.sources);

        // 3. LegacyArrays: validation, locked-cell protection, CAS, recalc, & UndoStack ArrayEdit emission!
        let bad_arr = SheetMetaKind::LegacyArrays {
            before: Vec::new(),
            after: vec![(CellRef::new(5, 5), (0, 0, 2, 2))], // anchor outside rect!
        };
        assert!(!bad_arr.valid(0));

        let arr_kind = SheetMetaKind::LegacyArrays {
            before: Vec::new(),
            after: vec![(CellRef::new(0, 0), (0, 0, 1, 1))],
        };
        assert!(arr_kind.is_peer_eq_meta());
        assert!(!arr_kind.is_workbook_level());
        assert!(arr_kind.valid(0));
        assert!(host.meta_kind_needs_recalc(&arr_kind));

        // Sheet protection blocks LegacyArrays on locked cells!
        let mut prot = SheetProtection::default();
        prot.sheet = true;
        host.sheets[0].protection = Some(prot);
        assert!(host.sheet_meta_admission(0, &arr_kind).is_err());
        host.sheets[0].protection = None;

        assert!(host.sheet_meta_admission(0, &arr_kind).is_ok());
        assert!(host.apply_local_sheet_meta(0, &arr_kind).is_some());
        assert_eq!(
            host.capture_legacy_arrays_canonical(0),
            Some(vec![(CellRef::new(0, 0), (0, 0, 1, 1))])
        );
        let (applied, recalc) = guest.apply_remote_peer_eq_meta(0, &arr_kind);
        assert!(applied && recalc);
        assert_eq!(guest.sheets[0].arrays, host.sheets[0].arrays);

        // UndoStack emits LegacyArrays on ArrayEdit undo/redo AND ExternalSources on link/refresh_sizes undo/redo!
        let mut undo_wb = Workbook::new_blank();
        let mut undo = UndoStack::new();
        undo_wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(1.0),
                formula: Some(Arc::from("={1,2}")),
            },
        );
        undo_wb.sheets[0].arrays.push((CellRef::new(0, 0), (0, 0, 0, 1)));
        undo.push_with_arrays(
            crate::undo::Action {
                label: "数组公式".into(),
                deltas: vec![crate::undo::CellDelta {
                    sheet: 0,
                    row: 0,
                    col: 0,
                    before: Cell::default(),
                    after: undo_wb.sheets[0].get(0, 0).unwrap().into_owned(),
                    before_style: 0,
                    after_style: 0,
                    dynamic: None,
                }],
                focus: (0, 0, 0),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                shapes: None,
                pictures: None,
                merges: None,
                refresh_sizes: None,
            },
            Some(crate::undo::ArrayEdit {
                sheet: 0,
                before: Vec::new(),
                after: vec![(CellRef::new(0, 0), (0, 0, 0, 1))],
            }),
        );
        assert!(undo.undo_workbook(&mut undo_wb, |_, _, _, _| true).is_some());
        assert!(undo.take_needs_recalc());
        assert!(matches!(
            undo.take_meta_sync().as_slice(),
            [(0, SheetMetaKind::LegacyArrays { before, after })]
                if before.len() == 1 && after.is_empty()
        ));
        assert!(undo.redo_workbook(&mut undo_wb, |_, _, _, _| true).is_some());
        assert!(matches!(
            undo.take_meta_sync().as_slice(),
            [(0, SheetMetaKind::LegacyArrays { before, after })]
                if before.is_empty() && after.len() == 1
        ));

        // Link registration undo/redo emits ExternalSources!
        let prior_top = undo.top_undo_id();
        undo_wb.sources.push(src1.clone());
        undo_wb.sheets[0].set(5, 0, Cell { value: Value::Number(9.0), formula: None });
        undo.push_tx(crate::tx::TxCommit::from_cell_batch(
            "导入外部数据",
            (0, 0, 0),
            vec![crate::undo::CellDelta {
                sheet: 0,
                row: 5,
                col: 0,
                before: Cell::default(),
                after: Cell { value: Value::Number(9.0), formula: None },
                before_style: 0,
                after_style: 0,
                dynamic: None,
            }],
            vec![(0, undo_wb.sheets[0].identity)],
            Vec::new(),
            Vec::new(),
            false,
        ));
        undo.record_link_registration(prior_top, (0, 0, 0), src1.clone());
        assert!(undo.undo_workbook(&mut undo_wb, |_, _, _, _| true).is_some());
        assert!(undo_wb.sources.is_empty());
        assert!(matches!(
            undo.take_meta_sync().as_slice(),
            [(0, SheetMetaKind::ExternalSources { before, after })]
                if before.len() == 1 && after.is_empty()
        ));
        assert!(undo.redo_workbook(&mut undo_wb, |_, _, _, _| true).is_some());
        assert_eq!(undo_wb.sources.len(), 1);
        assert!(matches!(
            undo.take_meta_sync().as_slice(),
            [(0, SheetMetaKind::ExternalSources { before, after })]
                if before.is_empty() && after.len() == 1
        ));

        // 4. CellShiftOverlay: links, links_removed, full_sources + peer-local CSV path preservation + Gen 5 compat!
        host.links_removed = true;
        let overlay = CellShiftOverlay::capture(&host);
        assert!(overlay.wire_valid());
        let decoded_overlay: CellShiftOverlay =
            serde_json::from_str(&serde_json::to_string(&overlay).unwrap()).unwrap();
        assert!(decoded_overlay.wire_valid());

        // Blank guest adopts external_links, links_removed, full_sources, and arrays!
        let mut blank_guest = Workbook::new_blank();
        assert!(decoded_overlay.apply_to_adopting_sheets(&mut blank_guest));
        assert_eq!(blank_guest.links, host.links);
        assert!(blank_guest.links_removed);
        assert_eq!(blank_guest.sources, host.sources);
        assert_eq!(blank_guest.sheets[0].arrays, host.sheets[0].arrays);

        // Disk guest with a DIFFERENT local CSV path preserves its own path while adopting updated rows/cols!
        let mut local_path_guest = host.clone();
        if let Kind::Csv { ref mut path, .. } = local_path_guest.sources[0].kind {
            *path = "E:\\guest_local\\sales.csv".into();
        }
        local_path_guest.sources[0].rows = 5;
        assert!(decoded_overlay.apply_to(&mut local_path_guest));
        assert_eq!(local_path_guest.sources[0].rows, 10); // adopted from host!
        match &local_path_guest.sources[0].kind {
            Kind::Csv { path, .. } => assert_eq!(path, "E:\\guest_local\\sales.csv"),
            other => panic!("expected Kind::Csv, got {other:?}"),
        }

        // Gen 5 overlay (without `has_gen6_metadata`) MUST NOT wipe Gen 6 local links or sources!
        let mut v: serde_json::Value = serde_json::to_value(&decoded_overlay).unwrap();
        let obj = v.as_object_mut().unwrap();
        obj.remove("has_gen6_metadata");
        obj.remove("external_links");
        obj.remove("links_removed");
        obj.remove("full_sources");
        let gen5_ov: CellShiftOverlay = serde_json::from_value(v).unwrap();
        let mut gen6_keep = host.clone();
        assert!(gen5_ov.apply_to(&mut gen6_keep));
        assert_eq!(gen6_keep.links, host.links);
        assert_eq!(gen6_keep.sources, host.sources);

        // C1 guard: Over-budget `wb.links` or invalid/over-budget `wb.sources` omitted from overlay
        // MUST set `*_omitted = true` and MUST NOT wipe a disk-backed guest's existing `links` / `sources`!
        let mut over_host = Workbook::new_blank();
        let mut huge_cache = ExternalCache::default();
        let chunk_val = Value::Text("x".repeat(65_536).into());
        for row in 0..257u32 {
            huge_cache.insert((0, row, 0), chunk_val.clone());
        }
        over_host.links.push(ExternalBook {
            index: 1,
            part: "xl/externalLinks/externalLink1.xml".into(),
            target: "huge.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            cache: huge_cache,
            ..Default::default()
        });
        over_host.sources.push(src1.clone());
        over_host.sources.push(src1.clone()); // duplicate name -> invalid full_sources list
        let omitted_ov = CellShiftOverlay::capture(&over_host);
        assert!(omitted_ov.wire_valid());
        assert!(omitted_ov.external_links_omitted());
        assert!(omitted_ov.full_sources_omitted());
        let omitted_rt: CellShiftOverlay =
            serde_json::from_str(&serde_json::to_string(&omitted_ov).unwrap()).unwrap();
        assert!(omitted_rt.wire_valid());
        assert!(omitted_rt.external_links_omitted());
        assert!(omitted_rt.full_sources_omitted());
        let mut disk_guest = host.clone();
        assert!(omitted_rt.apply_to(&mut disk_guest));
        assert_eq!(disk_guest.links, host.links);
        assert_eq!(disk_guest.links_removed, host.links_removed);
        assert_eq!(disk_guest.sources, host.sources);
    }

    #[test]
    fn hidden_rows_user_meta_undo_redo_and_remote_sync_require_recalc() {
        use crate::model::Cell;
        use crate::tx::{TxCollabPayload, WorkbookTx};
        use crate::undo::{MetaEdit, UndoStack};

        // 1. Peer-meta recalc flag includes HiddenRows (when auto-calc is enabled).
        let mut wb = Workbook::new_blank();
        assert!(wb.meta_kind_needs_recalc(&SheetMetaKind::HiddenRows(vec![(1, true)])));
        assert!(wb.meta_kind_needs_recalc(&SheetMetaKind::HiddenRows(vec![(1, false)])));

        // 2. Undo & redo of HiddenRows meta edit returns needs_recalc = true and updates SUBTOTAL(109) & AGGREGATE(9,5/7).
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(20.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Number(30.0), formula: None });
            sh.set(0, 1, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(109,A1:A3)".into()) });
            sh.set(1, 1, Cell { value: Value::Empty, formula: Some("=AGGREGATE(9,5,A1:A3)".into()) });
            sh.set(2, 1, Cell { value: Value::Empty, formula: Some("=AGGREGATE(9,7,A1:A3)".into()) });
        }
        crate::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(60.0));
        assert_eq!(wb.sheet(0).value(1, 1), Value::Number(60.0));
        assert_eq!(wb.sheet(0).value(2, 1), Value::Number(60.0));

        wb.sheet_mut(0).hidden_rows_user.insert(1);
        crate::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(40.0));
        assert_eq!(wb.sheet(0).value(1, 1), Value::Number(40.0));
        assert_eq!(wb.sheet(0).value(2, 1), Value::Number(40.0));

        let mut undo = UndoStack::default();
        undo.push_meta(
            "隐藏行",
            (0, 1, 0),
            MetaEdit {
                sheet: 0,
                hidden_rows_user: vec![(1, false, true)],
                ..Default::default()
            },
        );
        assert!(undo.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(undo.take_needs_recalc(), "undoing hidden_rows_user must request recalc");
        assert!(!wb.sheet(0).hidden_rows_user.contains(&1));
        crate::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(60.0));
        assert_eq!(wb.sheet(0).value(1, 1), Value::Number(60.0));
        assert_eq!(wb.sheet(0).value(2, 1), Value::Number(60.0));

        assert!(undo.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(undo.take_needs_recalc(), "redoing hidden_rows_user must request recalc");
        assert!(wb.sheet(0).hidden_rows_user.contains(&1));
        crate::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(40.0));
        assert_eq!(wb.sheet(0).value(1, 1), Value::Number(40.0));
        assert_eq!(wb.sheet(0).value(2, 1), Value::Number(40.0));

        // 3. Remote sync batch containing SheetMetaKind::HiddenRows must request recalc via WorkbookTx::apply_remote_sync.
        let payload = TxCollabPayload {
            meta: vec![(0, SheetMetaKind::HiddenRows(vec![(1, false)]))],
            ..Default::default()
        };
        let commit = WorkbookTx::apply_remote_sync(&mut wb, &payload).expect("remote sync ok");
        assert!(
            !matches!(commit.effects.recalc, crate::tx::RecalcScope::None),
            "remote HiddenRows sync must trigger recalc, got {:?}",
            commit.effects.recalc
        );
        assert!(!wb.sheet(0).hidden_rows_user.contains(&1));
        crate::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheet(0).value(0, 1), Value::Number(60.0));
        assert_eq!(wb.sheet(0).value(1, 1), Value::Number(60.0));
        assert_eq!(wb.sheet(0).value(2, 1), Value::Number(60.0));
    }
}

#[cfg(test)]
#[path = "m5p2c_m_peer.rs"]
mod m5p2c_m;

#[cfg(test)]
mod m5p2d_sync;
