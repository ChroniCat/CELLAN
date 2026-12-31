//! 批量工作表管理与「按工作表拆分工作簿」核心引擎。
//!
//! 全部规划函数均只读访问工作簿，返回可预览、可验证的纯计划或 `Vec<SheetTabOp>`，
//! 不直接修改在线 `Workbook`；按工作表拆分为独立 `.xlsx` 文件支持后台并行、
//! 进度回报、随时取消与原子目录落盘（不覆盖已有文件，取消不留半成品）。

use crate::charts::ChartUid;
use crate::collate::sort_key;
use crate::formula::{Node, RefExpr};
use crate::hyperlinks::Hyperlink;
use crate::layout::{AxisStyles, StyleSpan};
use crate::model::{Cell, CellRef, Sheet, SheetVisibility, Value, Workbook};
use crate::room_tx::{MAX_SHEET_TAB_OPS, SheetTabOp};
use crate::sheet_split::{MAX_FILES, unique_file_stem};
use crate::sort_filter::{FxHashMap, data_pool};
use crate::style::{Border, CellStyle, StyleTable, format_cell_display};
use crate::wps_data::{image_live_sheet, text_cell, unique_sheet_name};
use anyhow::{Result, anyhow, bail, ensure};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// 单次批量复制每张工作表的最大副本数。
pub const MAX_COPIES_PER_SHEET: u32 = 20;

/// 预设标签颜色（与功能区标签颜色色板一致）。
pub const TAB_COLOR_PRESETS: &[(&str, &str, Option<[u8; 3]>)] = &[
    ("无颜色", "No Color", None),
    ("红色", "Red", Some([192, 0, 0])),
    ("橙色", "Orange", Some([237, 125, 49])),
    ("黄色", "Yellow", Some([255, 192, 0])),
    ("绿色", "Green", Some([112, 173, 71])),
    ("青色", "Teal", Some([0, 176, 176])),
    ("蓝色", "Blue", Some([68, 114, 196])),
    ("紫色", "Purple", Some([112, 48, 160])),
    ("灰色", "Gray", Some([128, 128, 128])),
];

/// 目录工作表默认名称。
pub const DIRECTORY_SHEET_NAME: &str = "工作表目录";

// ---------------------------------------------------------------------------
// 后台导出控制（进度与取消）
// ---------------------------------------------------------------------------

/// 后台批量导出任务的进度与取消开关，界面线程和工作线程共享。
#[derive(Debug, Default)]
pub struct ExportControl {
    done: AtomicUsize,
    total: AtomicUsize,
    cancelled: AtomicBool,
}

impl ExportControl {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// `(已完成, 总数)`；总数为 0 表示正在准备。
    pub fn progress(&self) -> (usize, usize) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }

    pub fn begin(&self, total: usize) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }

    pub fn step(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }

    pub fn check(&self) -> Result<()> {
        ensure!(!self.is_cancelled(), "已取消导出");
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 工作表总览信息
// ---------------------------------------------------------------------------

/// 单张工作表的轻量级总览信息，供界面列表展示（不遍历全部单元格）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SheetSummary {
    pub index: usize,
    pub identity: u64,
    pub name: String,
    pub visibility: SheetVisibility,
    pub tab_color: Option<[u8; 3]>,
    pub used_rows: u32,
    pub used_cols: u32,
    pub cell_count: usize,
    pub has_formulas: bool,
    pub pivot_count: usize,
    pub chart_count: usize,
    pub protected: bool,
}

impl SheetSummary {
    pub fn is_hidden(&self) -> bool {
        self.visibility != SheetVisibility::Visible
    }
}

/// 轻量收集工作簿全部工作表（含可见、隐藏、深度隐藏）的总览元数据。
pub fn inspect_workbook(wb: &Workbook) -> Vec<SheetSummary> {
    let mut pivot_counts = vec![0usize; wb.sheets.len()];
    for p in &wb.pivots {
        if let Some(slot) = pivot_counts.get_mut(p.target_sheet) {
            *slot += 1;
        }
    }
    wb.sheets
        .iter()
        .enumerate()
        .map(|(index, sh)| {
            let (used_rows, used_cols) = sh
                .used_bounds()
                .map_or((0, 0), |(r1, c1, r2, c2)| (r2 - r1 + 1, c2 - c1 + 1));
            SheetSummary {
                index,
                identity: sh.identity,
                name: sh.name.clone(),
                visibility: sh.visibility(),
                tab_color: sh.tab_color,
                used_rows,
                used_cols,
                cell_count: sh.len(),
                has_formulas: sh.has_formulas(),
                pivot_count: pivot_counts[index],
                chart_count: sh.charts.len(),
                protected: sh.protection.as_ref().is_some_and(|p| p.sheet),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 通用校验与解析辅助
// ---------------------------------------------------------------------------

/// 解析 A1 风格的单元格地址（如 `"A1"`, `"$B$2"`, `"aa10"`）为 0-based `(row, col)`。
pub fn parse_cell_ref(raw: &str) -> Option<(u32, u32)> {
    crate::a1::parse_cell_anchored(raw.trim())
}

/// 工作表名的首尾不能是撇号。两者可能交错，空白也一并去掉。
fn trim_name_edges(name: &str) -> &str {
    name.trim_matches(|c: char| c == '\'' || c.is_whitespace())
}

/// 截到 `units` 个 UTF-16 单元（Excel 的长度口径），截断处不留撇号和空白。
pub(crate) fn cut_sheet_name(name: &str, units: usize) -> &str {
    let mut used = 0;
    let end = name
        .char_indices()
        .find(|(_, c)| {
            used += c.len_utf16();
            used > units
        })
        .map_or(name.len(), |(i, _)| i);
    if end == name.len() { name } else { trim_name_edges(&name[..end]) }
}

/// 清洗为合法 Excel 工作表名称（去除首尾空白与撇号、将 `[]:*?/\\` 及控制字符替换为 `_`、截断至 31 个 UTF-16 单元）。
/// 返回 `(清洗后名称, 是否发生非法字符替换或超长截断)`；清洗后为空则返回 `None`。
pub fn sanitize_sheet_name(raw: &str) -> Option<(String, bool)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut modified = false;
    let mut cleaned = String::with_capacity(trimmed.len());
    for c in trimmed.chars() {
        if c.is_control() || "[]:*?/\\".contains(c) {
            cleaned.push('_');
            modified = true;
        } else {
            cleaned.push(c);
        }
    }
    let name = cut_sheet_name(trim_name_edges(&cleaned), 31);
    if name.is_empty() {
        return None;
    }
    modified |= name.len() != cleaned.len();
    Some((name.to_owned(), modified))
}

/// 新建空白工作簿，首张表按外来标题命名。标题清理后为空时沿用默认表名。
pub fn blank_workbook(title: &str) -> Workbook {
    let mut wb = Workbook::new_blank();
    if let Some((name, _)) = sanitize_sheet_name(title) {
        wb.sheets[0].name = name;
    }
    wb
}

/// 大小写不敏感子串替换（Unicode 字符边界安全）。
fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_owned();
    }
    let needle_chars: Vec<String> = needle
        .chars()
        .map(|c| c.to_lowercase().collect())
        .collect();
    let hay_chars: Vec<(usize, char, String)> = haystack
        .char_indices()
        .map(|(byte_idx, c)| (byte_idx, c, c.to_lowercase().collect()))
        .collect();
    let nlen = needle_chars.len();
    let mut out = String::with_capacity(haystack.len());
    let mut i = 0usize;
    while i < hay_chars.len() {
        if i + nlen <= hay_chars.len()
            && (0..nlen).all(|k| hay_chars[i + k].2 == needle_chars[k])
        {
            out.push_str(replacement);
            i += nlen;
        } else {
            out.push(hay_chars[i].1);
            i += 1;
        }
    }
    out
}

/// 在 `taken`（小写集合）中分配唯一表名，返回 `(最终表名, 是否因冲突加了去重后缀)`。
fn allocate_unique_name(base: &str, taken: &mut HashSet<String>) -> (String, bool) {
    let lower = base.to_lowercase();
    if taken.insert(lower) {
        return (base.to_owned(), false);
    }
    for n in 2u32.. {
        let suffix = format!(" ({n})");
        let candidate = format!("{}{suffix}", cut_sheet_name(base, 31 - suffix.len()));
        if !candidate.is_empty() && taken.insert(candidate.to_lowercase()) {
            return (candidate, true);
        }
    }
    unreachable!()
}

/// 将选中的 `identities` 解析为升序、去重的有效工作表索引。
fn resolve_selected_indices(wb: &Workbook, selected_ids: &[u64]) -> Vec<usize> {
    let want: HashSet<u64> = selected_ids.iter().copied().collect();
    wb.sheets
        .iter()
        .enumerate()
        .filter(|(_, s)| want.contains(&s.identity))
        .map(|(i, _)| i)
        .collect()
}

// ---------------------------------------------------------------------------
// 1. 批量重命名
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RenameMode {
    Prefix {
        text: String,
    },
    Suffix {
        text: String,
    },
    Numbered {
        prefix: String,
        suffix: String,
        start: u32,
        /// 序号补零位数（1..=6，默认 2 => 01, 02）
        pad_width: u8,
    },
    FindReplace {
        find: String,
        replace: String,
        case_sensitive: bool,
    },
    FromCell {
        /// 单元格引用（如 `"A1"`, `"$B$2"`）
        cell_ref: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenameStatus {
    /// 正常更名
    Changed,
    /// 因重名自动追加去重后缀
    Deduplicated,
    /// 包含非法字符被清洗或超 31 字截断
    Sanitized,
    /// 与原表名一致，无需更改
    Unchanged,
    /// 单元格为空（或替换后为空），保留原表名
    BlankCellKept,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenameEntry {
    pub index: usize,
    pub identity: u64,
    pub old_name: String,
    pub new_name: String,
    pub status: RenameStatus,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RenamePlan {
    pub entries: Vec<RenameEntry>,
    pub ops: Vec<SheetTabOp>,
    pub changed_count: usize,
    pub blank_cell_count: usize,
    pub dedup_count: usize,
    pub sanitized_count: usize,
}

/// 生成批量重命名预览计划与无冲突、可单步撤销的 `Vec<SheetTabOp::Rename>` 序列。
///
/// 当多张表形成链式碰撞（如 `A->B, B->C`）或循环交换（如 `A->B, B->A`）时，
/// 自动拓扑排序并在必要时引入唯一临时名破环，保证跨表公式引用精确跟随原表。
pub fn plan_rename(wb: &Workbook, selected_ids: &[u64], mode: &RenameMode) -> Result<RenamePlan> {
    let indices = resolve_selected_indices(wb, selected_ids);
    ensure!(!indices.is_empty(), "请至少选择 1 张工作表");
    let selected_set: HashSet<usize> = indices.iter().copied().collect();

    let cell_coord = match mode {
        RenameMode::Prefix { text } => {
            ensure!(!text.is_empty(), "请输入要添加的前缀");
            None
        }
        RenameMode::Suffix { text } => {
            ensure!(!text.is_empty(), "请输入要添加的后缀");
            None
        }
        RenameMode::Numbered { .. } => None,
        RenameMode::FindReplace { find, .. } => {
            ensure!(!find.is_empty(), "请输入要查找的文字");
            None
        }
        RenameMode::FromCell { cell_ref } => Some(
            parse_cell_ref(cell_ref)
                .ok_or_else(|| anyhow!("请输入有效的单元格地址（如 A1、B2）"))?,
        ),
    };

    // 第 1 步：计算每张选中表的原始候选名（空单元格/空结果直接标记保留原名）。
    struct RawCandidate {
        index: usize,
        sanitized: Option<(String, bool)>,
    }
    let mut candidates = Vec::with_capacity(indices.len());
    for (seq, &idx) in indices.iter().enumerate() {
        let sh = &wb.sheets[idx];
        let raw_opt: Option<String> = match mode {
            RenameMode::Prefix { text } => Some(format!("{text}{}", sh.name)),
            RenameMode::Suffix { text } => Some(format!("{}{text}", sh.name)),
            RenameMode::Numbered {
                prefix,
                suffix,
                start,
                pad_width,
            } => {
                let width = (*pad_width).clamp(1, 6) as usize;
                let num = start.saturating_add(seq as u32);
                Some(format!("{prefix}{num:0width$}{suffix}"))
            }
            RenameMode::FindReplace {
                find,
                replace,
                case_sensitive,
            } => {
                let replaced = if *case_sensitive {
                    sh.name.replace(find.as_str(), replace.as_str())
                } else {
                    replace_case_insensitive(&sh.name, find, replace)
                };
                Some(replaced)
            }
            RenameMode::FromCell { .. } => {
                let (r, c) = cell_coord.unwrap();
                let display = format_cell_display(sh, &wb.styles, wb.date_system, r, c);
                let trimmed = display.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
        };
        let sanitized = raw_opt.and_then(|s| sanitize_sheet_name(&s));
        candidates.push(RawCandidate {
            index: idx,
            sanitized,
        });
    }

    // 第 2 步：未选中的表 + 因单元格/结果为空而保留原名的表，先行占据名称池，
    // 防止其他选中表的新名字与保留原名的表冲突。
    let mut taken: HashSet<String> = wb
        .sheets
        .iter()
        .enumerate()
        .filter(|(i, _)| !selected_set.contains(i))
        .map(|(_, s)| s.name.to_lowercase())
        .collect();
    for cand in &candidates {
        if cand.sanitized.is_none() {
            taken.insert(wb.sheets[cand.index].name.to_lowercase());
        }
    }

    // 第 3 步：逐表分配最终唯一名称并记录预览状态。
    let mut entries = Vec::with_capacity(indices.len());
    let mut targets: Vec<(usize, String)> = Vec::new();
    let mut changed_count = 0usize;
    let mut blank_cell_count = 0usize;
    let mut dedup_count = 0usize;
    let mut sanitized_count = 0usize;

    for cand in candidates {
        let sh = &wb.sheets[cand.index];
        let old_name = sh.name.clone();
        match cand.sanitized {
            None => {
                blank_cell_count += 1;
                entries.push(RenameEntry {
                    index: cand.index,
                    identity: sh.identity,
                    old_name: old_name.clone(),
                    new_name: old_name,
                    status: RenameStatus::BlankCellKept,
                });
            }
            Some((clean, was_sanitized)) => {
                let (final_name, was_dedup) = allocate_unique_name(&clean, &mut taken);
                let status = if final_name == old_name {
                    RenameStatus::Unchanged
                } else if was_dedup {
                    dedup_count += 1;
                    if was_sanitized {
                        sanitized_count += 1;
                    }
                    RenameStatus::Deduplicated
                } else if was_sanitized {
                    sanitized_count += 1;
                    RenameStatus::Sanitized
                } else {
                    RenameStatus::Changed
                };
                if final_name != old_name {
                    changed_count += 1;
                    targets.push((cand.index, final_name.clone()));
                }
                entries.push(RenameEntry {
                    index: cand.index,
                    identity: sh.identity,
                    old_name,
                    new_name: final_name,
                    status,
                });
            }
        }
    }

    // 第 4 步：将目标映射编译为严格无中间碰撞的 `Vec<SheetTabOp::Rename>` 序列。
    ensure!(
        targets.len() <= MAX_SHEET_TAB_OPS,
        "一次最多执行 {MAX_SHEET_TAB_OPS} 步重命名，至少需要 {} 步，请减少勾选数量",
        targets.len()
    );
    let ops = compile_rename_ops(wb, &targets)?;
    ensure!(
        ops.len() <= MAX_SHEET_TAB_OPS,
        "一次最多执行 {MAX_SHEET_TAB_OPS} 步重命名，当前需要 {} 步，请减少勾选数量",
        ops.len()
    );

    Ok(RenamePlan {
        entries,
        ops,
        changed_count,
        blank_cell_count,
        dedup_count,
        sanitized_count,
    })
}

/// 将 `(sheet_index, target_name)` 集合编译成无中间名称碰撞的有序 `SheetTabOp::Rename` 列表。
fn compile_rename_ops(wb: &Workbook, targets: &[(usize, String)]) -> Result<Vec<SheetTabOp>> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let mut current: Vec<String> = wb.sheets.iter().map(|s| s.name.clone()).collect();
    let mut pending: std::collections::BTreeMap<usize, String> = targets.iter().cloned().collect();
    let mut ops = Vec::with_capacity(targets.len() + 2);

    // 用于生成绝不碰撞的临时破环表名。
    let mut forbidden: HashSet<String> = current.iter().map(|n| n.to_lowercase()).collect();
    for (_, dst) in targets {
        forbidden.insert(dst.to_lowercase());
    }
    let mut temp_seq = 1u32;
    let mut next_temp = || -> String {
        loop {
            let cand = format!("__cellan_tmp_{temp_seq}");
            temp_seq += 1;
            if forbidden.insert(cand.to_lowercase()) {
                return cand;
            }
        }
    };

    // Every destination is unique. Releasing an old name can unblock
    // at most one other operation. Preserve the smallest-ready-index order.
    let owners: HashMap<_, _> = current.iter().enumerate()
        .map(|(i, name)| (name.to_ascii_lowercase(), i)).collect();
    let mut waiting = HashMap::new();
    let mut ready = std::collections::BTreeSet::new();
    for (&idx, dst) in &pending {
        #[cfg(test)]
        crate::capacity::expansion_cost::add("rename.candidates", 1);
        if let Some(&owner) = owners.get(&dst.to_ascii_lowercase())
            && owner != idx
        {
            ensure!(pending.contains_key(&owner) && waiting.insert(owner, idx).is_none(),
                "工作表名称冲突，请调整重命名规则");
        } else {
            ready.insert(idx);
        }
    }
    while let Some((&first, _)) = pending.first_key_value() {
        #[cfg(test)]
        crate::capacity::expansion_cost::add("rename.candidates", 1);
        let (idx, new_name) = if let Some(idx) = ready.pop_first() {
            (idx, pending.remove(&idx).unwrap())
        } else {
            // Only cycles remain. The temporary name cannot be anyone's destination.
            ensure!(waiting.contains_key(&first), "工作表名称冲突，请调整重命名规则");
            (first, next_temp())
        };
        let old_name = std::mem::replace(&mut current[idx], new_name.clone());
        if let Some(waiter) = waiting.remove(&idx) {
            ready.insert(waiter);
        }
        if old_name != new_name {
            ops.push(SheetTabOp::Rename { index: idx, old_name, new_name });
        }
    }

    Ok(ops)
}

// ---------------------------------------------------------------------------
// 2. 批量复制 / 删除 / 隐藏与取消隐藏 / 标签颜色
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateRequest {
    /// 每张选中工作表复制几份（1..=20）
    pub copies_per_sheet: u32,
    /// 自定义后缀；留空时默认追加 `" (2)"`
    pub suffix: String,
}

impl Default for DuplicateRequest {
    fn default() -> Self {
        Self {
            copies_per_sheet: 1,
            suffix: String::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateItem {
    pub source_index: usize,
    pub source_name: String,
    pub new_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicatePlan {
    pub items: Vec<DuplicateItem>,
}

/// 生成批量复制计划。
pub fn plan_duplicate(
    wb: &Workbook,
    selected_ids: &[u64],
    req: &DuplicateRequest,
) -> Result<DuplicatePlan> {
    let indices = resolve_selected_indices(wb, selected_ids);
    ensure!(!indices.is_empty(), "请至少选择 1 张工作表");
    ensure!(
        (1..=MAX_COPIES_PER_SHEET).contains(&req.copies_per_sheet),
        "每张工作表副本数须在 1 到 {MAX_COPIES_PER_SHEET} 之间"
    );
    let total_new = indices.len().saturating_mul(req.copies_per_sheet as usize);
    ensure!(
        total_new <= MAX_SHEET_TAB_OPS,
        "一次最多批量复制 {MAX_SHEET_TAB_OPS} 张工作表，当前计划生成 {total_new} 张"
    );
    ensure!(
        wb.sheets.len().saturating_add(total_new) <= crate::sync::MAX_SHEET_INDEX,
        "复制后工作表总数将超过上限（{}）",
        crate::sync::MAX_SHEET_INDEX
    );

    let mut taken: HashSet<String> = wb.sheets.iter().map(|s| s.name.to_lowercase()).collect();
    let suffix = req.suffix.trim();
    let mut items = Vec::with_capacity(total_new);
    for &idx in &indices {
        let base = wb.sheets[idx].name.clone();
        for _ in 0..req.copies_per_sheet {
            let proposed = if suffix.is_empty() {
                format!("{base} (2)")
            } else {
                format!("{base}{suffix}")
            };
            let new_name = unique_sheet_name(&proposed, &mut taken);
            items.push(DuplicateItem {
                source_index: idx,
                source_name: base.clone(),
                new_name,
            });
        }
    }
    Ok(DuplicatePlan { items })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeletePlan {
    /// 待删除的原始工作表 0-based 下标（升序）
    pub indices: Vec<usize>,
    pub names: Vec<String>,
    pub remaining_total: usize,
    pub remaining_visible: usize,
    pub non_empty_count: usize,
    pub pivot_count: usize,
}

/// 生成批量删除计划，严格校验至少保留 1 张可见工作表。
pub fn plan_delete(wb: &Workbook, selected_ids: &[u64]) -> Result<DeletePlan> {
    let indices = resolve_selected_indices(wb, selected_ids);
    ensure!(!indices.is_empty(), "请至少选择 1 张要删除的工作表");
    ensure!(
        indices.len() <= MAX_SHEET_TAB_OPS,
        "一次最多批量删除 {MAX_SHEET_TAB_OPS} 张工作表"
    );
    let del_set: HashSet<usize> = indices.iter().copied().collect();
    let remaining_total = wb.sheets.len().saturating_sub(del_set.len());
    let remaining_visible = wb
        .sheets
        .iter()
        .enumerate()
        .filter(|(i, s)| !del_set.contains(i) && !s.is_hidden())
        .count();
    ensure!(
        remaining_total >= 1 && remaining_visible >= 1,
        "至少需保留 1 张可见工作表，无法删除所选全部可见表"
    );

    let names: Vec<String> = indices
        .iter()
        .map(|&i| wb.sheets[i].name.clone())
        .collect();
    let non_empty_count = indices
        .iter()
        .filter(|&&i| !wb.sheets[i].is_empty())
        .count();
    let pivot_count = wb
        .pivots
        .iter()
        .filter(|p| del_set.contains(&p.target_sheet))
        .count();

    Ok(DeletePlan {
        indices,
        names,
        remaining_total,
        remaining_visible,
        non_empty_count,
        pivot_count,
    })
}

/// 将删除索引转为降序的 `Vec<SheetTabOp::Delete>`（供协作房间 `SheetTabPatch` 使用）。
pub fn delete_ops_descending(wb: &Workbook, indices: &[usize]) -> Result<Vec<SheetTabOp>> {
    let mut desc = indices.to_vec();
    desc.sort_unstable();
    desc.dedup();
    desc.reverse();
    let mut ops = Vec::with_capacity(desc.len());
    for idx in desc {
        let sh = wb
            .sheets
            .get(idx)
            .ok_or_else(|| anyhow!("工作表下标越界"))?;
        ops.push(SheetTabOp::Delete {
            index: idx,
            name: sh.name.clone(),
        });
    }
    Ok(ops)
}

#[derive(Clone, Debug, PartialEq)]
pub struct VisibilityPlan {
    pub target: SheetVisibility,
    pub changed: Vec<(usize, String, SheetVisibility)>,
    pub ops: Vec<SheetTabOp>,
    pub unchanged_count: usize,
}

/// 生成批量隐藏 / 取消隐藏计划，隐藏时严格校验至少保留 1 张可见工作表。
pub fn plan_visibility(
    wb: &Workbook,
    selected_ids: &[u64],
    target: SheetVisibility,
) -> Result<VisibilityPlan> {
    let indices = resolve_selected_indices(wb, selected_ids);
    ensure!(!indices.is_empty(), "请至少选择 1 张工作表");
    let sel_set: HashSet<usize> = indices.iter().copied().collect();

    if target != SheetVisibility::Visible {
        let remaining_visible = wb
            .sheets
            .iter()
            .enumerate()
            .filter(|(i, s)| !sel_set.contains(i) && !s.is_hidden())
            .count();
        ensure!(
            remaining_visible >= 1,
            "至少需保留 1 张可见工作表，无法隐藏所选全部可见表"
        );
    }

    let (after_hidden, after_very_hidden) = match target {
        SheetVisibility::Visible => (false, false),
        SheetVisibility::Hidden => (true, false),
        SheetVisibility::VeryHidden => (true, true),
    };

    let mut changed = Vec::new();
    let mut ops = Vec::new();
    let mut unchanged_count = 0usize;
    for &idx in &indices {
        let sh = &wb.sheets[idx];
        if sh.visibility() == target {
            unchanged_count += 1;
            continue;
        }
        changed.push((idx, sh.name.clone(), sh.visibility()));
        ops.push(SheetTabOp::Visibility {
            index: idx,
            name: sh.name.clone(),
            before_hidden: sh.hidden,
            before_very_hidden: sh.very_hidden,
            after_hidden,
            after_very_hidden,
        });
    }
    ensure!(
        ops.len() <= MAX_SHEET_TAB_OPS,
        "一次最多调整 {MAX_SHEET_TAB_OPS} 张工作表的可见性"
    );

    Ok(VisibilityPlan {
        target,
        changed,
        ops,
        unchanged_count,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabColorPlan {
    /// `(sheet_index, sheet_name, before_color, after_color)`（仅含实际有变更的表）
    pub updates: Vec<(usize, String, Option<[u8; 3]>, Option<[u8; 3]>)>,
    pub unchanged_count: usize,
}

/// 生成批量设置/清除标签颜色计划。
pub fn plan_tab_color(
    wb: &Workbook,
    selected_ids: &[u64],
    target: Option<[u8; 3]>,
) -> Result<TabColorPlan> {
    let indices = resolve_selected_indices(wb, selected_ids);
    ensure!(!indices.is_empty(), "请至少选择 1 张工作表");
    let mut updates = Vec::new();
    let mut unchanged_count = 0usize;
    for &idx in &indices {
        let sh = &wb.sheets[idx];
        if sh.tab_color == target {
            unchanged_count += 1;
            continue;
        }
        updates.push((idx, sh.name.clone(), sh.tab_color, target));
    }
    Ok(TabColorPlan {
        updates,
        unchanged_count,
    })
}

// ---------------------------------------------------------------------------
// 3. 工作表排序
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortOrder {
    /// 表名升序（A→Z / 中文拼音序）
    NameAsc,
    /// 表名降序（Z→A / 中文拼音序）
    NameDesc,
    /// 按标签颜色分组排序（有色按色相分组，无色置后，组内保持原顺序）
    TabColorGroup,
    /// 反转顺序
    Reverse,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SortPreviewRow {
    pub identity: u64,
    pub name: String,
    pub from_index: usize,
    pub to_index: usize,
    pub tab_color: Option<[u8; 3]>,
    pub visibility: SheetVisibility,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortPlan {
    /// 目标全簿顺序（元素为原 `wb.sheets` 的 0-based 下标）
    pub permutation: Vec<usize>,
    /// 最小 `SheetTabOp::Move` 步数序列
    pub ops: Vec<SheetTabOp>,
    /// 预览列表（按排序后的目标顺序排列）
    pub rows: Vec<SortPreviewRow>,
    pub moved_count: usize,
}

/// 为 RGB 标签颜色生成稳定排序键：彩色按色相顺排、灰度居中、无色置后；
/// 相同 RGB 始终得到完全一致的键，确保同色表严格聚在一起。
fn tab_color_sort_key(color: Option<[u8; 3]>) -> (u8, u32, [u8; 3]) {
    let Some([r, g, b]) = color else {
        return (2, u32::MAX, [255, 255, 255]);
    };
    let rf = f32::from(r);
    let gf = f32::from(g);
    let bf = f32::from(b);
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;
    if delta < 12.0 {
        // 灰度色排在彩色之后、无色之前，按明度从深到浅
        return (1, (r as u32) * 256 + g as u32, [r, g, b]);
    }
    let hue = if (max - rf).abs() < f32::EPSILON {
        60.0 * (((gf - bf) / delta).rem_euclid(6.0))
    } else if (max - gf).abs() < f32::EPSILON {
        60.0 * (((bf - rf) / delta) + 2.0)
    } else {
        60.0 * (((rf - gf) / delta) + 4.0)
    };
    let hue_milli = (hue * 1000.0).round().clamp(0.0, 360_000.0) as u32;
    (0, hue_milli, [r, g, b])
}

/// 生成工作表排序计划与最少步数的 `Vec<SheetTabOp::Move>`。
///
/// 若 `selected_ids` 为全簿子集，未选中的工作表原地不动，仅在已选槽位间重排已选工作表；
/// 勾选全部工作表时重排整本工作簿。
pub fn plan_sort(wb: &Workbook, selected_ids: &[u64], order: SortOrder) -> Result<SortPlan> {
    let slots = resolve_selected_indices(wb, selected_ids);
    ensure!(slots.len() >= 2, "请至少选择 2 张工作表进行排序");

    let mut reordered = slots.clone();
    match order {
        SortOrder::NameAsc => {
            let keys: Vec<Vec<u8>> = wb.sheets.iter().map(|s| sort_key(&s.name)).collect();
            reordered.sort_by(|&a, &b| keys[a].cmp(&keys[b]).then_with(|| a.cmp(&b)));
        }
        SortOrder::NameDesc => {
            let keys: Vec<Vec<u8>> = wb.sheets.iter().map(|s| sort_key(&s.name)).collect();
            reordered.sort_by(|&a, &b| keys[b].cmp(&keys[a]).then_with(|| a.cmp(&b)));
        }
        SortOrder::TabColorGroup => {
            reordered.sort_by(|&a, &b| {
                tab_color_sort_key(wb.sheets[a].tab_color)
                    .cmp(&tab_color_sort_key(wb.sheets[b].tab_color))
                    .then_with(|| a.cmp(&b))
            });
        }
        SortOrder::Reverse => {
            reordered.reverse();
        }
    }

    let n = wb.sheets.len();
    let mut permutation: Vec<usize> = (0..n).collect();
    for (&slot, &orig) in slots.iter().zip(&reordered) {
        permutation[slot] = orig;
    }

    let ops = compile_move_ops(&permutation);
    ensure!(
        ops.len() <= MAX_SHEET_TAB_OPS,
        "排序需要 {} 次移动，超过单批上限（{MAX_SHEET_TAB_OPS}），请减少勾选数量",
        ops.len()
    );

    let mut rows = Vec::with_capacity(n);
    let mut moved_count = 0usize;
    for (to_index, &from_index) in permutation.iter().enumerate() {
        let sh = &wb.sheets[from_index];
        if from_index != to_index {
            moved_count += 1;
        }
        rows.push(SortPreviewRow {
            identity: sh.identity,
            name: sh.name.clone(),
            from_index,
            to_index,
            tab_color: sh.tab_color,
            visibility: sh.visibility(),
        });
    }

    Ok(SortPlan {
        permutation,
        ops,
        rows,
        moved_count,
    })
}

/// 利用最长递增子序列（LIS）将任意排列编译为最少步数的 `SheetTabOp::Move { from, to }` 序列。
///
/// 满足不变量：`ops.len() == n - LIS(permutation)`，且顺次执行 `remove(from); insert(to)`
/// 后 `cur == permutation`。
fn compile_move_ops(permutation: &[usize]) -> Vec<SheetTabOp> {
    let n = permutation.len();
    if n <= 1 || permutation.iter().enumerate().all(|(i, &v)| i == v) {
        return Vec::new();
    }

    // 计算 permutation 的 LIS（元素值严格递增，即保持相对顺序不变的最大集合）
    let mut tails: Vec<usize> = Vec::with_capacity(n); // 存 permutation 中的下标
    let mut prev_pos: Vec<usize> = vec![usize::MAX; n];
    for i in 0..n {
        let val = permutation[i];
        let pos = tails.partition_point(|&ti| permutation[ti] < val);
        if pos > 0 {
            prev_pos[i] = tails[pos - 1];
        }
        if pos == tails.len() {
            tails.push(i);
        } else {
            tails[pos] = i;
        }
    }
    let mut in_lis = vec![false; n];
    let mut walk = tails.last().copied().unwrap_or(usize::MAX);
    while walk != usize::MAX {
        in_lis[permutation[walk]] = true;
        walk = prev_pos[walk];
    }

    let mut cur: Vec<usize> = (0..n).collect();
    let mut ops = Vec::with_capacity(n.saturating_sub(tails.len()));
    for (pos, &sheet) in permutation.iter().enumerate() {
        if in_lis[sheet] {
            continue;
        }
        let from = cur.iter().position(|&x| x == sheet).unwrap();
        let item = cur.remove(from);
        let to = if pos == 0 {
            0
        } else {
            let anchor = permutation[pos - 1];
            cur.iter().position(|&x| x == anchor).unwrap() + 1
        };
        cur.insert(to, item);
        if from != to {
            ops.push(SheetTabOp::Move { from, to });
        }
    }
    debug_assert_eq!(cur, permutation);
    ops
}

// ---------------------------------------------------------------------------
// 4. 按工作表拆分导出为独立工作簿（WPS 会员「按工作表拆分工作簿」）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExportContentMode {
    /// 保留本表公式、样式、合并、列宽行高、打印设置及自包含图表/图片/透视表；
    /// 引用其他工作表或外部工作簿的公式自动固化为当前计算结果，避免产生失效外部链接。
    #[default]
    PreserveFormulas,
    /// 将全部公式固化为纯数值快照（保留单元格内嵌图片及表格样式布局）。
    ValuesOnly,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportFileEntry {
    pub index: usize,
    pub identity: u64,
    pub sheet_name: String,
    pub file_stem: String,
    pub file_name: String,
}

/// 渲染导出文件名模板：`{表名}`、`{原簿}`、`{序号}`。空模板按 `{表名}` 处理。
pub fn render_export_template(
    template: &str,
    sheet_name: &str,
    book_name: &str,
    seq_index: usize,
    total_count: usize,
) -> String {
    let tpl = if template.trim().is_empty() {
        "{表名}"
    } else {
        template
    };
    let width = total_count.max(1).to_string().len().max(2);
    tpl.replace("{表名}", sheet_name)
        .replace("{原簿}", book_name)
        .replace("{序号}", &format!("{:0width$}", seq_index + 1))
}

/// 规划按工作表拆分为独立 `.xlsx` 的文件清单（含自动碰撞去重与文件名合法化）。
pub fn plan_export_files(
    wb: &Workbook,
    selected_ids: &[u64],
    template: &str,
    book_title: &str,
) -> Result<Vec<ExportFileEntry>> {
    let indices = resolve_selected_indices(wb, selected_ids);
    ensure!(!indices.is_empty(), "请至少选择 1 张要导出的工作表");
    ensure!(
        indices.len() <= MAX_FILES,
        "一次最多导出 {MAX_FILES} 个文件，当前勾选 {} 张表",
        indices.len()
    );
    let clean_book = book_title
        .trim()
        .strip_suffix(".xlsx")
        .or_else(|| book_title.trim().strip_suffix(".xlsm"))
        .or_else(|| book_title.trim().strip_suffix(".xls"))
        .or_else(|| book_title.trim().strip_suffix(".xlsb"))
        .unwrap_or(book_title.trim());
    let book_label = if clean_book.is_empty() {
        "工作簿"
    } else {
        clean_book
    };
    let mut taken = HashSet::new();
    let mut out = Vec::with_capacity(indices.len());
    for (seq, &idx) in indices.iter().enumerate() {
        let sh = &wb.sheets[idx];
        let raw = render_export_template(template, &sh.name, book_label, seq, indices.len());
        let stem = unique_file_stem(&raw, &mut taken);
        out.push(ExportFileEntry {
            index: idx,
            identity: sh.identity,
            sheet_name: sh.name.clone(),
            file_name: format!("{stem}.xlsx"),
            file_stem: stem,
        });
    }
    Ok(out)
}

fn is_image_formula(f: &str) -> bool {
    let s = f.trim_start().trim_start_matches('=').trim_start();
    s.starts_with("_xlfn.DISPIMG(\"")
        || s.starts_with("_xlfn.IMAGE(\"")
        || s.starts_with("DISPIMG(\"")
        || s.starts_with("IMAGE(\"")
}

/// 检查公式是否完全自包含在 `own_sheet` 内（不依赖其他工作表、三维引用、外部工作簿、
/// 定义名称或动态间接函数）。
pub fn formula_is_self_contained(formula: &str, own_sheet: &str) -> bool {
    standalone_dependencies(formula, own_sheet, &HashSet::new(), &mut Vec::new())
}

fn standalone_dependencies(
    formula: &str, own_sheet: &str, defined: &HashSet<String>, spill: &mut Vec<CellRef>,
) -> bool {
    fn ref_ok(r: &RefExpr, own: &str) -> bool {
        if r.book.is_some() || r.sheet2.is_some() {
            return false;
        }
        match &r.sheet {
            None => true,
            Some(s) => s.eq_ignore_ascii_case(own),
        }
    }
    fn walk(node: &Node, own: &str, defined: &HashSet<String>, spill: &mut Vec<CellRef>) -> bool {
        match node {
            Node::Ref(r) => ref_ok(r, own),
            Node::Range(a, b) => ref_ok(a, own) && ref_ok(b, own),
            Node::Func(name, args) => {
                (defined.is_empty() || !defined.contains(&name.as_str().to_ascii_uppercase()))
                    && !matches!(
                    name.as_str(),
                    "INDIRECT" | "OFFSET" | "GETPIVOTDATA" | "SHEETS" | "SHEET"
                ) && args.iter().all(|a| walk(a, own, defined, spill))
            }
            Node::Union(args) => args.iter().all(|a| walk(a, own, defined, spill)),
            Node::Unary(_, x) | Node::Percent(x) | Node::Implicit(x) => walk(x, own, defined, spill),
            Node::Binary(_, l, r) | Node::Intersect(l, r) => walk(l, own, defined, spill) && walk(r, own, defined, spill),
            Node::Name(_) | Node::ScopedName { .. } => false,
            Node::Spill(r) => {
                let (Ok(row),Ok(col)) = (u32::try_from(r.row),u32::try_from(r.col))
                    else { return false };
                spill.push(CellRef::new(row,col));
                ref_ok(r,own)
            }
            Node::DynRange(a, b) => walk(a, own, defined, spill) && walk(b, own, defined, spill),
            Node::Empty
            | Node::Number(_)
            | Node::Text(_)
            | Node::Bool(_)
            | Node::Err(_)
            | Node::Array(..) => true,
        }
    }
    crate::formula::parse(formula.trim_start_matches('=')).is_ok_and(|n| walk(&n, own_sheet, defined, spill))
}

/// 检查图表引用字符串（如 `Sheet1!$A$1:$B$5` 或 `'1月'!$A$1:$A$5`）是否只指向 `own_sheet`。
fn chart_ref_is_self_contained(r: &str, own_sheet: &str) -> bool {
    let trimmed = r.trim();
    if trimmed.is_empty() {
        return true;
    }
    // 含外部工作簿引用 `[...]` 直接视为外部依赖
    if trimmed.contains('[') && trimmed.contains(']') {
        return false;
    }
    if let Some((sheet_part, _)) = trimmed.rsplit_once('!') {
        let unquoted = sheet_part
            .trim()
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .map(|s| s.replace("''", "'"))
            .unwrap_or_else(|| sheet_part.trim().to_owned());
        if unquoted.contains(':') {
            return false;
        }
        return unquoted.eq_ignore_ascii_case(own_sheet);
    }
    true
}

/// 检查图表是否完全自包含在单张导出的工作表中。
fn chart_is_self_contained(
    ch: &crate::charts::Chart,
    own_sheet: &str,
    kept_pivots: &HashSet<String>,
) -> bool {
    if !ch.pivot_source.is_empty() {
        let pname = ch
            .pivot_source
            .rsplit_once('!')
            .map_or(ch.pivot_source.as_str(), |(_, n)| n);
        if !kept_pivots.contains(&pname.to_lowercase()) {
            return false;
        }
    }
    if !chart_ref_is_self_contained(&ch.source_range, own_sheet) {
        return false;
    }
    ch.series.iter().all(|s| {
        chart_ref_is_self_contained(&s.name_ref, own_sheet)
            && chart_ref_is_self_contained(&s.cat_ref, own_sheet)
            && chart_ref_is_self_contained(&s.val_ref, own_sheet)
            && chart_ref_is_self_contained(&s.size_ref, own_sheet)
    })
}

/// Empty destination for a formula-preserving export. Inherit numerical
/// semantics, never pending work, the source manual mode, history or paths.
/// Callers still own sheet projection, styles and the existing save policy.
pub fn blank_formula_projection(source: &Workbook) -> Workbook {
    let mut out = Workbook::new_blank();
    out.date_system = source.date_system;
    out.compatibility_version = source.compatibility_version;
    out.precision_as_displayed = source.precision_as_displayed;
    out.calc_iterate = source.calc_iterate;
    out.calc_max_iterations = source.calc_max_iterations;
    out.calc_max_change = source.calc_max_change;
    out
}

/// 将单张工作表独立封装为可安全落盘的单表 `Workbook`。
///
/// 主题色展开为确定 RGB、浮动图片与内嵌单元格图片自给自足、跨表/外部公式与断链引用自动固化或清理。
pub fn build_standalone_workbook(
    book: &Workbook,
    sheet_idx: usize,
    mode: ExportContentMode,
) -> Result<Workbook> {
    let src_orig = book
        .sheets
        .get(sheet_idx)
        .ok_or_else(|| anyhow!("源工作表不存在"))?;
    let orig_name = src_orig.name.clone();

    // 1. 先固化动态内嵌图片公式（如 DISPIMG(A2, 1) -> _xlfn.DISPIMG("id", 1)）
    let mut assets = book.cell_images.clone();
    let defined: HashSet<String> = book.names.iter()
        .filter(|(_,scope,_)| scope.is_none_or(|i| i == sheet_idx))
        .map(|(name,_,_)| name.to_ascii_uppercase()).collect();
    let keep = |f: &str| {
        mode == ExportContentMode::PreserveFormulas
            && standalone_dependencies(f, &orig_name, &defined, &mut Vec::new())
    };
    let mut sh = image_live_sheet(book, sheet_idx, &mut assets, &keep).into_owned();
    sh.renew_identity();
    sh.source_part = None;
    sh.source_cells = None;
    sh.saved_cells = None;
    sh.source_needs_dom_repair = false;
    sh.biff8_origin = None;
    sh.biff8_imports = None;
    sh.hidden = false;
    sh.very_hidden = false;
    sh.deleted_charts.clear();
    sh.audit_sheet_idx = None;

    // 2. 处理公式：ValuesOnly 固化全部非图片公式；PreserveFormulas 仅固化跨表/外部/不透明公式
    let mut frozen_coords: Vec<(u32, u32, Value)> = Vec::new();
    let mut readers: HashMap<CellRef, Vec<CellRef>> = HashMap::new();
    let mut spills = Vec::new();
    for (pos, view) in sh.formula_cells() {
        let Some(fr) = view.formula_ref() else {
            continue;
        };
        let f_cow = fr.as_cow();
        let f_str = f_cow.as_ref();
        if is_image_formula(f_str) {
            continue;
        }
        spills.clear();
        if mode == ExportContentMode::ValuesOnly
            || !standalone_dependencies(f_str, &orig_name, &defined, &mut spills)
        {
            frozen_coords.push((pos.row,pos.col,view.value_owned()));
        } else {
            for &anchor in &spills {
                readers.entry(anchor).or_default().push(pos);
            }
        }
    }
    if !frozen_coords.is_empty() {
        let mut frozen_set: HashSet<(u32, u32)> =
            frozen_coords.iter().map(|&(r, c, _)| (r, c)).collect();
        // A1:A2 can still read frozen values. A1# requires a live formula at A1.
        // Walk each affected reader once, including chained spill anchors.
        let mut next = 0;
        while !readers.is_empty() && next < frozen_coords.len() {
            let (r,c,_) = frozen_coords[next];
            if let Some(dependents) = readers.remove(&CellRef::new(r,c)) {
                for pos in dependents {
                    if frozen_set.insert((pos.row,pos.col)) {
                        frozen_coords.push((pos.row,pos.col,sh.value(pos.row,pos.col)));
                    }
                }
            }
            next += 1;
        }
        for &(r, c, _) in &frozen_coords {
            let anchor = CellRef::new(r, c);
            if let Some(&(rows, cols)) = sh.spill_shapes.get(&anchor) {
                for dr in 0..rows {
                    for dc in 0..cols {
                        if dr != 0 || dc != 0 {
                            sh.spilled.remove(&CellRef::new(r + dr, c + dc));
                        }
                    }
                }
            }
            sh.spill_shapes.remove_if_present(&anchor);
            sh.declared_dynamic_formulas.remove(&anchor);
        }
        for (r, c, val) in frozen_coords {
            sh.set(
                r,
                c,
                Cell {
                    value: val,
                    formula: None,
                },
            );
        }
        sh.arrays
            .retain(|(anchor, _)| !frozen_set.contains(&(anchor.row, anchor.col)));
    }
    if mode == ExportContentMode::ValuesOnly {
        sh.arrays.clear();
        sh.spilled.clear();
        sh.spill_shapes.clear();
        sh.declared_dynamic_formulas.clear();
    }

    // 3. 保留自包含的透视表（目标与数据源均在本表，仅 PreserveFormulas 模式）
    let mut kept_pivots = Vec::new();
    let mut kept_pivot_names = HashSet::new();
    if mode == ExportContentMode::PreserveFormulas {
        for p in &book.pivots {
            if p.target_sheet == sheet_idx
                && (p.source_sheet_id == Some(src_orig.identity)
                    || p.source_sheet.eq_ignore_ascii_case(&orig_name))
            {
                let mut cloned = p.clone();
                cloned.target_sheet = 0;
                cloned.source_sheet = orig_name.clone();
                cloned.source_sheet_id = Some(sh.identity);
                cloned.imported_part = None;
                cloned.imported_cache = None;
                // These refer to style records which the new file does not have.
                cloned.preserved_formats_xml = None;
                cloned.preserved_cf_xml = None;
                cloned.preserved_chart_formats_xml = None;
                cloned.modified = true;
                for slicer in &mut cloned.options.slicers {
                    slicer.native_name.clear();
                    slicer.display_sheet = None;
                }
                kept_pivot_names.insert(cloned.name.to_lowercase());
                kept_pivots.push(cloned);
            }
        }
    }

    // 4. 实体化浮动图片字节（原文件加载时可能只存 zip 部件路径），支持加密 .xlsx 与 office_source 归一化包
    if !sh.pictures.is_empty() {
        const LOCAL_READ_LIMIT: usize = 256 * 1024 * 1024;
        let need_zip = sh
            .pictures
            .iter()
            .any(|p| p.data.is_none() && !p.part.is_empty());
        let mut media_src = need_zip.then(|| book.open_media_zip_source()).flatten();
        let mut kept_pics = Vec::with_capacity(sh.pictures.len());
        let mut unreadable = Vec::new();
        for mut pic in std::mem::take(&mut sh.pictures) {
            if pic.data.is_none()
                && !pic.part.is_empty()
                && let Some(src) = media_src.as_mut()
                && let Some(bytes) = src.read_part(&pic.part, LOCAL_READ_LIMIT)
            {
                pic.data = Some(std::sync::Arc::new(bytes));
            }
            if pic.data.is_some() {
                kept_pics.push(pic);
            } else if !pic.part.is_empty()
                && !pic.part.rsplit('/').next().is_some_and(|name| name.eq_ignore_ascii_case("NULL"))
            {
                unreadable.push(pic);
            }
        }
        if !unreadable.is_empty() {
            let missing = book.unhydrated_picture_parts();
            unreadable.retain(|pic| {
                missing.contains(&pic.part) || media_src.as_mut().is_some_and(|src| src.has_part(&pic.part))
            });
            if let Some(first) = unreadable.first() {
                let name = if first.name.is_empty() { &first.part } else { &first.name };
                return Err(anyhow!(
                    "工作表「{orig_name}」有 {} 张图片读取不到（如「{name}」），未导出，以免图片丢失",
                    unreadable.len()
                ));
            }
        }
        sh.pictures = kept_pics;
        sh.pictures_dirty = !sh.pictures.is_empty();
    }

    // 5. 保留自包含图表并重置为独立新部件
    if !sh.charts.is_empty() {
        let mut kept_charts = Vec::with_capacity(sh.charts.len());
        for mut ch in sh.charts.iter().cloned() {
            if chart_is_self_contained(&ch, &orig_name, &kept_pivot_names) {
                ch.uid = ChartUid::next();
                ch.part.clear();
                ch.drawing.clear();
                ch.ref_fixes.clear();
                kept_charts.push(ch);
            }
        }
        sh.charts = kept_charts.into();
        sh.charts_dirty = !sh.charts.is_empty();
    }

    // 6. 保留本表迷你图与合法超链接（剔除指向已剥离工作表的内部跳转链接）
    sh.sparklines.retain(|sp| {
        sp.source_sheet
            .as_deref()
            .is_none_or(|s| s.eq_ignore_ascii_case(&orig_name))
    });
    sh.sparklines_dirty = !sh.sparklines.is_empty();

    if !sh.hyperlinks.is_empty() {
        let kept_links: HashMap<(u32, u32), Hyperlink> = sh
            .hyperlinks
            .iter()
            .filter(|(_, link)| {
                link.external
                    || link.location.is_empty()
                    || chart_ref_is_self_contained(link.location.trim_start_matches('#'), &orig_name)
            })
            .map(|(&k, v)| (k, v.clone()))
            .collect();
        sh.hyperlinks = kept_links.into();
        sh.hyperlinks_dirty = !sh.hyperlinks.is_empty();
    }

    // 7. 标记全部已保留状态需要全新落盘
    sh.edited = true;
    sh.styles_dirty = true;
    sh.col_styles_dirty = !sh.col_styles.is_empty();
    sh.row_styles_dirty = !sh.row_styles.is_empty();
    sh.layout_dirty = true;
    sh.merges_dirty = !sh.merges.is_empty();
    sh.rich_dirty = !sh.rich.is_empty();
    sh.notes_dirty = !sh.notes.is_empty();
    sh.threads_dirty = !sh.threads.is_empty();
    sh.tables_dirty = !sh.tables.is_empty();
    sh.textboxes_dirty = !sh.textboxes.is_empty();
    sh.cf_dirty = !sh.cf.blocks.is_empty();
    sh.dv_dirty = !sh.dv.is_empty();
    sh.page_dirty = sh.page != crate::page::PageSetup::default();
    sh.freeze_dirty = sh.freeze.is_some();
    sh.filter_dirty = sh.filter.is_some();
    sh.tab_color_dirty = sh.tab_color.is_some();
    sh.protect_dirty = sh.protection.is_some();
    sh.protected_ranges_dirty = !sh.protected_ranges.is_empty();
    sh.scenarios_dirty = !sh.scenarios.is_empty();
    sh.ignored_errors_dirty = !sh.ignored_errors.is_empty();
    sh.outline_pr_dirty = !sh.row_levels.is_empty() || !sh.col_levels.is_empty();
    sh.view_dirty = true;

    // 8. 构造独立工作簿，剥离主题色依赖并仅保留本表用到的样式与内嵌图片
    let mut out = if mode == ExportContentMode::PreserveFormulas {
        blank_formula_projection(book)
    } else {
        let mut out = Workbook::new_blank();
        out.date_system = book.date_system;
        out
    };
    // 与按列拆分一致：原工作簿设了打开密码，拆出的文件不能变成明文。
    out.encryption = book.encryption.clone().filter(|e| !e.is_default());
    out.host_has_open_password = book.host_has_open_password && !out.has_open_password();
    out.styles = detach_sheet_styles(&mut sh, &book.styles);
    out.sheets = vec![sh];
    out.pivots = kept_pivots;
    if !assets.is_empty() {
        let used = crate::cell_images::formula_image_ids(&out);
        out.cell_images = assets
            .into_iter()
            .filter(|(id, _)| used.contains(id))
            .collect();
    }
    Ok(out)
}

/// 将单张表的样式表脱离原主题色复制到全新的 `StyleTable`。
fn detach_sheet_styles(sh: &mut Sheet, src: &StyleTable) -> StyleTable {
    let mut dest = StyleTable::new();
    let mut map: FxHashMap<u16, u16> = Default::default();
    let mut put = |id: u16| -> u16 {
        if id == 0 {
            return 0;
        }
        *map.entry(id).or_insert_with(|| {
            let pattern = src.pattern_of(id).and(src.display_pattern_of(id)).map(|p| {
                let mut p = p.into_owned();
                if p.fg.is_some() {
                    (p.fg_theme, p.fg_indexed) = (None, None);
                }
                if p.bg.is_some() {
                    (p.bg_theme, p.bg_indexed) = (None, None);
                }
                p
            });
            dest.intern_with_ext(
                src.get(id).clone(),
                Default::default(),
                pattern,
                src.quote_of(id),
            )
        })
    };
    sh.styles.remap_ids(&mut put);
    for axis in [&mut sh.row_styles, &mut sh.col_styles] {
        if !axis.is_empty() {
            *axis = AxisStyles::from_spans(axis.spans().iter().filter_map(|s| {
                let id = put(s.style_id);
                (id != 0).then(|| StyleSpan::new(s.start, s.end, id))
            }));
        }
    }
    dest
}

/// 清洗导出目标子目录名，过滤 Windows 非法文件名字符、尾部点/空格及系统保留设备名。
fn sanitize_folder_name(raw: &str) -> String {
    let mut base: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_control() || "\\/:*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .take(100)
        .collect();
    base.truncate(base.trim_end_matches(['.', ' ']).len());
    let trimmed = base.trim();
    if trimmed.is_empty() || trimmed.chars().all(|c| c == '_') {
        return "拆分工作簿结果".to_owned();
    }
    let mut stem = trimmed.to_owned();
    let device = stem
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let numbered = |p: &str| {
        device
            .strip_prefix(p)
            .is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
    };
    if matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || numbered("COM")
        || numbered("LPT")
    {
        stem.insert(0, '_');
    }
    stem
}

/// 将选中的每张工作表导出为独立 `.xlsx` 文件，原子落盘到 `parent` 下新建的结果目录。
///
/// - 绝不覆盖已有目录或文件（自动追加 `(1)`, `(2)` 后缀）；
/// - 随时响应 `ctl.cancel()`，取消后自动清理临时暂存目录，不残留半成品文件；
/// - 逐张生成并立即写盘释放内存，支持多线程并行加速。
pub fn export_worksheets_to_folder(
    mut book: Workbook,
    entries: &[ExportFileEntry],
    mode: ExportContentMode,
    recalc: bool,
    parent: &Path,
    base_folder_name: &str,
    ctl: &ExportControl,
) -> Result<PathBuf> {
    ensure!(!entries.is_empty(), "请至少选择 1 张要导出的工作表");
    ensure!(entries.len() <= MAX_FILES, "一次最多导出 {MAX_FILES} 个文件");
    ctl.check()?;
    if recalc {
        crate::formula::recalc_all(&mut book);
    }
    ctl.check()?;
    let base = sanitize_folder_name(base_folder_name);
    crate::xlsx::export_folder(parent, &base, 1, |stage| {
        export_worksheets_into_dir(&book, entries, mode, stage, ctl)
    })
}

fn export_worksheets_into_dir(
    book: &Workbook,
    entries: &[ExportFileEntry],
    mode: ExportContentMode,
    dir: &Path,
    ctl: &ExportControl,
) -> Result<()> {
    ctl.begin(entries.len());
    let next = AtomicUsize::new(0);
    let failed: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let workers = data_pool::max_workers().min(entries.len()).max(1);

    data_pool::run_parallel(workers, |_| loop {
        if ctl.is_cancelled() || failed.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            break;
        }
        let i = next.fetch_add(1, Ordering::Relaxed);
        if i >= entries.len() {
            break;
        }
        let entry = &entries[i];
        let res = build_standalone_workbook(book, entry.index, mode).and_then(|out| {
            ctl.check()?;
            let path = dir.join(&entry.file_name);
            crate::xlsx::save(&path, &out)
                .map_err(|e| e.context(format!("写入 {} 失败", path.display())))
        });
        match res {
            Ok(()) => ctl.step(),
            Err(e) => {
                if !ctl.is_cancelled() {
                    failed
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_or_insert(e);
                }
                break;
            }
        }
    });

    ctl.check()?;
    if let Some(err) = failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
        bail!(err);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 5. 生成 / 更新超链接目录
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryOptions {
    /// 目录工作表名称（默认 `"工作表目录"`）
    pub sheet_name: String,
    /// 若已存在同名目录表且工作簿另有可见表，是否直接替换更新
    pub replace_existing: bool,
    /// 新建目录表时是否放在最前面（第 1 张标签页）
    pub insert_first: bool,
}

impl Default for DirectoryOptions {
    fn default() -> Self {
        Self {
            sheet_name: DIRECTORY_SHEET_NAME.to_owned(),
            replace_existing: true,
            insert_first: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryRowPreview {
    pub seq: usize,
    pub sheet_name: String,
    pub used_rows: u32,
    pub used_cols: u32,
    pub cell_count: usize,
    pub visibility: SheetVisibility,
}

#[derive(Clone, Debug)]
pub struct DirectoryBuild {
    pub sheet: Sheet,
    pub styles: StyleTable,
    pub replace_index: Option<usize>,
    pub insert_first: bool,
    pub rows: Vec<DirectoryRowPreview>,
}

/// 粗略估算文本在默认 11pt 字体下所需的像素列宽（中文按双宽字符计）。
fn estimate_col_width_px(text: &str) -> f32 {
    let units: f32 = text
        .chars()
        .map(|c| if c.is_ascii() { 1.0 } else { 1.9 })
        .sum();
    (units * 7.8 + 24.0).clamp(64.0, 360.0)
}

/// 预览目录条目（轻量，不构造样式与 `Sheet`）。
pub fn preview_directory_rows(
    wb: &Workbook,
    selected_ids: &[u64],
    opts: &DirectoryOptions,
) -> (Vec<DirectoryRowPreview>, Option<usize>) {
    let dir_name = sanitize_sheet_name(&opts.sheet_name)
        .map(|(s, _)| s)
        .unwrap_or_else(|| DIRECTORY_SHEET_NAME.to_owned());
    let existing_idx = wb
        .sheets
        .iter()
        .position(|s| s.name.eq_ignore_ascii_case(&dir_name));
    let can_replace = opts.replace_existing
        && existing_idx.is_some_and(|idx| {
            let target_id = wb.sheets[idx].identity;
            !wb.sheets[idx].protection.as_ref().is_some_and(|p| p.sheet)
                && !wb.pivots.iter().any(|p| p.target_sheet == idx)
                && !wb.external_pivots.iter().any(|p| p.sheet_id == target_id)
                && wb
                    .sheets
                    .iter()
                    .enumerate()
                    .any(|(i, s)| i != idx && !s.is_hidden())
        });
    let replace_index = can_replace.then(|| existing_idx.unwrap());

    let indices = resolve_selected_indices(wb, selected_ids);
    let mut rows = Vec::with_capacity(indices.len());
    for &idx in &indices {
        if replace_index == Some(idx) {
            continue;
        }
        let sh = &wb.sheets[idx];
        let (used_rows, used_cols) = sh
            .used_bounds()
            .map_or((0, 0), |(r1, c1, r2, c2)| (r2 - r1 + 1, c2 - c1 + 1));
        rows.push(DirectoryRowPreview {
            seq: rows.len() + 1,
            sheet_name: sh.name.clone(),
            used_rows,
            used_cols,
            cell_count: sh.len(),
            visibility: sh.visibility(),
        });
    }
    (rows, replace_index)
}

/// 构建带样式、内部跳转超链接、列宽自适应与首行冻结的升级版「工作表目录」。
pub fn build_directory(
    wb: &Workbook,
    selected_ids: &[u64],
    opts: &DirectoryOptions,
) -> Result<DirectoryBuild> {
    let (rows, replace_index) = preview_directory_rows(wb, selected_ids, opts);
    ensure!(!rows.is_empty(), "请至少选择 1 张目标工作表生成目录");

    let base_name = sanitize_sheet_name(&opts.sheet_name)
        .map(|(s, _)| s)
        .unwrap_or_else(|| DIRECTORY_SHEET_NAME.to_owned());
    let final_name = if let Some(idx) = replace_index {
        wb.sheets[idx].name.clone()
    } else {
        let mut taken: HashSet<String> = wb.sheets.iter().map(|s| s.name.to_lowercase()).collect();
        unique_sheet_name(&base_name, &mut taken)
    };

    let mut styles = StyleTable::new();
    let grid_border = Border {
        style: 1,
        color: [216, 222, 233],
    };
    let header_bottom = Border {
        style: 2,
        color: [148, 163, 184],
    };

    let header_style = |halign: u8| {
        let mut st = CellStyle::default();
        st.bold = true;
        st.color = [30, 41, 59];
        st.fill = Some([232, 240, 254]);
        st.halign = halign;
        st.valign = 2;
        st.border = [grid_border, grid_border, grid_border, header_bottom];
        st
    };
    let s_hdr_center = styles.intern(header_style(2));
    let s_hdr_left = styles.intern(header_style(1));
    let s_hdr_right = styles.intern(header_style(3));

    let body_style = |halign: u8, num_fmt: &str, zebra: bool, color: [u8; 3], underline: bool| {
        let mut st = CellStyle::default();
        st.halign = halign;
        st.valign = 2;
        st.color = color;
        st.underline = underline;
        st.format = num_fmt.to_owned();
        if zebra {
            st.fill = Some([248, 250, 252]);
        }
        st.border = [grid_border; 4];
        st
    };

    let s_seq = [
        styles.intern(body_style(2, "0", false, [51, 65, 85], false)),
        styles.intern(body_style(2, "0", true, [51, 65, 85], false)),
    ];
    let s_link = [
        styles.intern(body_style(1, "", false, [17, 85, 204], true)),
        styles.intern(body_style(1, "", true, [17, 85, 204], true)),
    ];
    let s_num = [
        styles.intern(body_style(3, "#,##0", false, [30, 41, 59], false)),
        styles.intern(body_style(3, "#,##0", true, [30, 41, 59], false)),
    ];
    let s_status_vis = [
        styles.intern(body_style(2, "", false, [22, 101, 52], false)),
        styles.intern(body_style(2, "", true, [22, 101, 52], false)),
    ];
    let s_status_hid = [
        styles.intern(body_style(2, "", false, [146, 64, 14], false)),
        styles.intern(body_style(2, "", true, [146, 64, 14], false)),
    ];

    let mut out = Sheet::new_blank(final_name);
    let headers: [(&str, u16); 6] = [
        ("序号", s_hdr_center),
        ("工作表名称", s_hdr_left),
        ("数据行数", s_hdr_right),
        ("数据列数", s_hdr_right),
        ("非空单元格", s_hdr_right),
        ("状态", s_hdr_center),
    ];
    let mut max_w = [68.0f32, 140.0, 92.0, 92.0, 104.0, 84.0];
    for (c, &(title, sid)) in headers.iter().enumerate() {
        out.set(0, c as u32, text_cell(title));
        out.set_style(0, c as u32, sid);
        max_w[c] = max_w[c].max(estimate_col_width_px(title));
    }
    out.rows.set(0, 26.0);

    for (i, item) in rows.iter().enumerate() {
        let r = (i + 1) as u32;
        let z = i % 2;
        out.set(
            r,
            0,
            Cell {
                value: Value::Number(item.seq as f64),
                formula: None,
            },
        );
        out.set_style(r, 0, s_seq[z]);

        out.set(r, 1, text_cell(&item.sheet_name));
        out.set_style(r, 1, s_link[z]);
        out.hyperlinks.insert(
            (r, 1),
            Hyperlink {
                location: format!("'{}'!A1", item.sheet_name.replace('\'', "''")),
                tooltip: format!("跳转到「{}」", item.sheet_name),
                ..Default::default()
            },
        );
        max_w[1] = max_w[1].max(estimate_col_width_px(&item.sheet_name));

        out.set(
            r,
            2,
            Cell {
                value: Value::Number(f64::from(item.used_rows)),
                formula: None,
            },
        );
        out.set_style(r, 2, s_num[z]);

        out.set(
            r,
            3,
            Cell {
                value: Value::Number(f64::from(item.used_cols)),
                formula: None,
            },
        );
        out.set_style(r, 3, s_num[z]);

        out.set(
            r,
            4,
            Cell {
                value: Value::Number(item.cell_count as f64),
                formula: None,
            },
        );
        out.set_style(r, 4, s_num[z]);

        let status_label = match item.visibility {
            SheetVisibility::Visible => "可见",
            SheetVisibility::Hidden => "隐藏",
            SheetVisibility::VeryHidden => "深度隐藏",
        };
        out.set(r, 5, text_cell(status_label));
        out.set_style(
            r,
            5,
            if item.visibility == SheetVisibility::Visible {
                s_status_vis[z]
            } else {
                s_status_hid[z]
            },
        );
        max_w[5] = max_w[5].max(estimate_col_width_px(status_label));
        out.rows.set(r, 22.0);
    }

    for (c, &w) in max_w.iter().enumerate() {
        out.cols.set(c as u32, w);
    }
    out.freeze = Some((1, 0));
    out.freeze_dirty = true;
    out.hyperlinks_dirty = true;
    out.styles_dirty = true;
    out.layout_dirty = true;
    out.edited = true;

    Ok(DirectoryBuild {
        sheet: out,
        styles,
        replace_index,
        insert_first: opts.insert_first,
        rows,
    })
}

// ---------------------------------------------------------------------------
// 单元测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::room_tx::SheetTabPatch;
    use crate::style::CellStyle;

    fn sample_workbook(names: &[&str]) -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets.clear();
        for name in names {
            wb.sheets.push(Sheet::new(*name));
        }
        wb
    }

    fn all_ids(wb: &Workbook) -> Vec<u64> {
        wb.sheets.iter().map(|s| s.identity).collect()
    }

    #[test]
    fn parse_cell_ref_handles_valid_and_invalid_inputs() {
        assert_eq!(parse_cell_ref("A1"), Some((0, 0)));
        assert_eq!(parse_cell_ref(" $b$2 "), Some((1, 1)));
        assert_eq!(parse_cell_ref("AA10"), Some((9, 26)));
        assert_eq!(parse_cell_ref("XFD1048576"), Some((1_048_575, 16_383)));
        assert_eq!(parse_cell_ref(""), None);
        assert_eq!(parse_cell_ref("A0"), None);
        assert_eq!(parse_cell_ref("XFE1"), None);
        assert_eq!(parse_cell_ref("A1048577"), None);
        assert_eq!(parse_cell_ref("A1:B2"), None);
        assert_eq!(parse_cell_ref("123"), None);
    }

    #[test]
    fn rename_prefix_suffix_numbered_find_replace_and_cycle_swap() {
        let mut wb = sample_workbook(&["台账01", "台账02", "汇总"]);
        let ids = vec![wb.sheets[0].identity, wb.sheets[1].identity];

        // 编号命名造成链式冲突：台账01 -> 台账02, 台账02 -> 台账03
        let plan = plan_rename(
            &wb,
            &ids,
            &RenameMode::Numbered {
                prefix: "台账".into(),
                suffix: String::new(),
                start: 2,
                pad_width: 2,
            },
        )
        .unwrap();
        assert_eq!(plan.changed_count, 2);
        assert_eq!(plan.entries[0].new_name, "台账02");
        assert_eq!(plan.entries[1].new_name, "台账03");
        // 编译后的操作顺序应先改 台账02->台账03 再改 台账01->台账02，零临时表
        assert_eq!(plan.ops.len(), 2);
        let patch = SheetTabPatch::prepare_ops(&wb, plan.ops).unwrap();
        assert!(patch.apply_committed(&mut wb, true));
        assert_eq!(
            wb.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["台账02", "台账03", "汇总"]
        );
        // 反向撤销精确还原
        assert!(patch.apply_committed(&mut wb, false));
        assert_eq!(
            wb.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["台账01", "台账02", "汇总"]
        );

        // 循环交换（A <-> B）通过唯一临时名破环并保留跨表公式
        let mut swap_wb = sample_workbook(&["A", "B"]);
        swap_wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(10.0),
                formula: Some("=B!A1".into()),
            },
        );
        swap_wb.sheets[1].set(
            0,
            0,
            Cell {
                value: Value::Number(10.0),
                formula: None,
            },
        );
        // 用 FromCell 实现 A->B、B->A 循环互换
        swap_wb.sheets[0].set(1, 0, text_cell("B"));
        swap_wb.sheets[1].set(1, 0, text_cell("A"));
        let swap_plan = plan_rename(
            &swap_wb,
            &all_ids(&swap_wb),
            &RenameMode::FromCell {
                cell_ref: "A2".into(),
            },
        )
        .unwrap();
        let swap_patch = SheetTabPatch::prepare_ops(&swap_wb, swap_plan.ops).unwrap();
        assert!(swap_patch.apply_committed(&mut swap_wb, true));
        assert_eq!(swap_wb.sheets[0].name, "B");
        assert_eq!(swap_wb.sheets[1].name, "A");
        // 原来在 A 中引用 B!A1 的公式，现 B 已改名为 A，公式应自动改写为引用 A（含单引号规避列名歧义）
        assert_eq!(swap_wb.sheets[0].formula_of(0, 0), Some("='A'!A1"));
        assert!(swap_patch.apply_committed(&mut swap_wb, false));
        assert_eq!(swap_wb.sheets[0].name, "A");
        assert_eq!(swap_wb.sheets[1].name, "B");
        assert!(matches!(
            swap_wb.sheets[0].formula_of(0, 0),
            Some("=B!A1") | Some("='B'!A1")
        ));
    }

    #[test]
    fn rename_from_cell_formats_dates_sanitizes_truncates_and_keeps_blanks() {
        let mut wb = sample_workbook(&["S1", "S2", "S3", "S4", "S5"]);
        // S1: 日期单元格（使用 format_cell_display，不得裸用 Value::display()）
        let date_sid = wb.styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(46023.0), // 2026-01-01
                formula: None,
            },
        );
        wb.sheets[0].set_style(0, 0, date_sid);

        // S2: 含非法字符 []:*?/\
        wb.sheets[1].set(0, 0, text_cell("2026/Q1:[销售]?*\\表"));

        // S3: 超过 31 个中文字符
        let long_cjk = "华东大区二零二六年第一季度财务核算明细台账报表汇总最终确认版本超长测试";
        assert!(long_cjk.chars().count() > 31);
        wb.sheets[2].set(0, 0, text_cell(long_cjk));

        // S4: 空白单元格 -> 保留原名 S4
        // S5: 单元格值为 "S4" -> 因 S4 保留原名，S5 自动去重为 "S4 (2)"
        wb.sheets[4].set(0, 0, text_cell("S4"));

        let plan = plan_rename(
            &wb,
            &all_ids(&wb),
            &RenameMode::FromCell {
                cell_ref: "A1".into(),
            },
        )
        .unwrap();

        assert_eq!(plan.entries[0].new_name, "2026-01-01");
        assert_eq!(plan.entries[0].status, RenameStatus::Changed);

        assert_eq!(plan.entries[1].new_name, "2026_Q1__销售____表");
        assert_eq!(plan.entries[1].status, RenameStatus::Sanitized);

        assert_eq!(plan.entries[2].new_name.chars().count(), 31);
        assert_eq!(plan.entries[2].status, RenameStatus::Sanitized);

        assert_eq!(plan.entries[3].new_name, "S4");
        assert_eq!(plan.entries[3].status, RenameStatus::BlankCellKept);
        assert_eq!(plan.blank_cell_count, 1);

        assert_eq!(plan.entries[4].new_name, "S4 (2)");
        assert_eq!(plan.entries[4].status, RenameStatus::Deduplicated);
        assert_eq!(plan.dedup_count, 1);

        // Patch 合法可执行
        let patch = SheetTabPatch::prepare_ops(&wb, plan.ops).unwrap();
        assert!(patch.apply_committed(&mut wb, true));
        assert_eq!(wb.sheets[0].name, "2026-01-01");
        assert_eq!(wb.sheets[3].name, "S4");
        assert_eq!(wb.sheets[4].name, "S4 (2)");
    }

    #[test]
    fn rename_find_replace_case_insensitive_and_unicode_safe() {
        let wb = sample_workbook(&["Sales_Jan", "SALES_Feb", "研发_部"]);
        let plan = plan_rename(
            &wb,
            &all_ids(&wb),
            &RenameMode::FindReplace {
                find: "sales".into(),
                replace: "销售".into(),
                case_sensitive: false,
            },
        )
        .unwrap();
        assert_eq!(plan.entries[0].new_name, "销售_Jan");
        assert_eq!(plan.entries[1].new_name, "销售_Feb");
        assert_eq!(plan.entries[2].new_name, "研发_部");
        assert_eq!(plan.entries[2].status, RenameStatus::Unchanged);
        assert_eq!(plan.changed_count, 2);
    }

    #[test]
    fn sort_pinyin_reverse_and_tab_color_grouping_with_minimal_moves() {
        // 中文拼音：李(li) < 王(wang) < 张(zhang) < 赵(zhao)
        let mut wb = sample_workbook(&["赵", "张", "李", "王"]);
        wb.sheets[0].tab_color = None;
        wb.sheets[1].tab_color = Some([68, 114, 196]); // 蓝
        wb.sheets[2].tab_color = Some([192, 0, 0]); // 红
        wb.sheets[3].tab_color = Some([68, 114, 196]); // 蓝

        // 拼音升序
        let asc = plan_sort(&wb, &all_ids(&wb), SortOrder::NameAsc).unwrap();
        let patch_asc = SheetTabPatch::prepare_ops(&wb, asc.ops.clone()).unwrap();
        let mut wb_asc = wb.clone();
        assert!(patch_asc.apply_committed(&mut wb_asc, true));
        assert_eq!(
            wb_asc.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["李", "王", "张", "赵"]
        );
        // 单步撤销完整复原
        assert!(patch_asc.apply_committed(&mut wb_asc, false));
        assert_eq!(
            wb_asc.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["赵", "张", "李", "王"]
        );

        // 拼音降序
        let desc = plan_sort(&wb, &all_ids(&wb), SortOrder::NameDesc).unwrap();
        let patch_desc = SheetTabPatch::prepare_ops(&wb, desc.ops).unwrap();
        let mut wb_desc = wb.clone();
        assert!(patch_desc.apply_committed(&mut wb_desc, true));
        assert_eq!(
            wb_desc.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["赵", "张", "王", "李"]
        );

        // 标签颜色分组：红 -> 蓝(张, 王 保持相对顺序) -> 无色(赵)
        let color_plan = plan_sort(&wb, &all_ids(&wb), SortOrder::TabColorGroup).unwrap();
        let patch_color = SheetTabPatch::prepare_ops(&wb, color_plan.ops).unwrap();
        let mut wb_color = wb.clone();
        assert!(patch_color.apply_committed(&mut wb_color, true));
        assert_eq!(
            wb_color.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["李", "张", "王", "赵"]
        );

        // 反转顺序（仅选中子集 [0, 2, 3] 时，位置 1 的 "张" 原地不动）
        let sub_ids = vec![
            wb.sheets[0].identity,
            wb.sheets[2].identity,
            wb.sheets[3].identity,
        ];
        let rev = plan_sort(&wb, &sub_ids, SortOrder::Reverse).unwrap();
        let patch_rev = SheetTabPatch::prepare_ops(&wb, rev.ops).unwrap();
        let mut wb_rev = wb.clone();
        assert!(patch_rev.apply_committed(&mut wb_rev, true));
        assert_eq!(
            wb_rev.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            vec!["王", "张", "李", "赵"]
        );
    }

    #[test]
    fn delete_and_hide_strictly_guard_at_least_one_visible_sheet() {
        let mut wb = sample_workbook(&["Visible1", "Visible2", "Hidden1"]);
        wb.sheets[2].set_visibility(SheetVisibility::VeryHidden);

        // 试图删除全部 2 张可见表（只剩隐藏表）-> 必须拒绝
        let both_vis = vec![wb.sheets[0].identity, wb.sheets[1].identity];
        assert!(plan_delete(&wb, &both_vis).is_err());
        assert!(plan_visibility(&wb, &both_vis, SheetVisibility::Hidden).is_err());

        // 只删 Visible2 + Hidden1（保留 Visible1）-> 允许
        let ok_del = vec![wb.sheets[1].identity, wb.sheets[2].identity];
        let del_plan = plan_delete(&wb, &ok_del).unwrap();
        assert_eq!(del_plan.indices, vec![1, 2]);
        assert_eq!(del_plan.remaining_visible, 1);
        let del_ops = delete_ops_descending(&wb, &del_plan.indices).unwrap();
        let del_patch = SheetTabPatch::prepare_ops(&wb, del_ops).unwrap();
        let mut wb_del = wb.clone();
        assert!(del_patch.apply_committed(&mut wb_del, true));
        assert_eq!(wb_del.sheets.len(), 1);
        assert_eq!(wb_del.sheets[0].name, "Visible1");

        // 批量取消隐藏：VeryHidden 表恢复为 Visible
        let unhide_plan =
            plan_visibility(&wb, &[wb.sheets[2].identity], SheetVisibility::Visible).unwrap();
        assert_eq!(unhide_plan.ops.len(), 1);
        let vis_patch = SheetTabPatch::prepare_ops(&wb, unhide_plan.ops).unwrap();
        assert!(vis_patch.apply_committed(&mut wb, true));
        assert_eq!(wb.sheets[2].visibility(), SheetVisibility::Visible);
        assert!(vis_patch.apply_committed(&mut wb, false));
        assert_eq!(wb.sheets[2].visibility(), SheetVisibility::VeryHidden);
    }

    #[test]
    fn export_worksheets_preserves_local_formulas_freezes_cross_sheet_and_handles_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let mut wb = sample_workbook(&["参数", "华东", "华南"]);
        wb.sheets[0].set(
            0,
            0,
            Cell {
                value: Value::Number(0.13),
                formula: None,
            },
        );
        // 华东：本表公式 + 跨表公式 + 单元格内嵌图片
        wb.sheets[1].set(
            0,
            0,
            Cell {
                value: Value::Number(100.0),
                formula: None,
            },
        );
        wb.sheets[1].set(
            0,
            1,
            Cell {
                value: Value::Number(200.0),
                formula: Some("=A1*2".into()),
            },
        );
        wb.sheets[1].set(
            0,
            2,
            Cell {
                value: Value::Number(13.0),
                formula: Some("=A1*参数!A1".into()),
            },
        );
        wb.sheets[1].set(1, 0, text_cell("IMG01"));
        wb.sheets[1].set(
            1,
            1,
            Cell {
                value: Value::Text("凭证".into()),
                formula: Some("_xlfn.DISPIMG(A2,1)".into()),
            },
        );
        wb.sheets[1].tab_color = Some([68, 114, 196]);
        wb.sheets[1].merges.merge_range(2, 0, 2, 2);
        wb.cell_images.insert(
            "IMG01".into(),
            crate::cell_images::CellImage {
                data: std::sync::Arc::new(vec![137, 80, 78, 71]),
                alt: "凭证".into(),
                ext: "png".into(),
                width: 4,
                height: 4,
            },
        );
        wb.sheets[2].set(
            0,
            0,
            Cell {
                value: Value::Number(50.0),
                formula: None,
            },
        );
        wb.sheets[2].set(
            0,
            1,
            Cell {
                value: Value::Number(150.0),
                formula: Some("=A1*3".into()),
            },
        );

        let ids = vec![wb.sheets[1].identity, wb.sheets[2].identity];
        let entries = plan_export_files(&wb, &ids, "{原簿}_{序号}_{表名}", "年度台账.xlsx").unwrap();
        assert_eq!(entries[0].file_name, "年度台账_01_华东.xlsx");
        assert_eq!(entries[1].file_name, "年度台账_02_华南.xlsx");

        // 1. PreserveFormulas 模式导出并校验重开结果
        let ctl = ExportControl::default();
        let out_dir = export_worksheets_to_folder(
            wb.clone(),
            &entries,
            ExportContentMode::PreserveFormulas,
            true,
            dir.path(),
            "拆分结果",
            &ctl,
        )
        .unwrap();
        assert_eq!(ctl.progress(), (2, 2));
        let east = crate::xlsx::load(&out_dir.join("年度台账_01_华东.xlsx")).unwrap();
        assert_eq!(east.sheets.len(), 1);
        assert_eq!(east.sheets[0].name, "华东");
        assert_eq!(east.sheets[0].formula_of(0, 1), Some("=A1*2"));
        assert_eq!(east.sheets[0].value(0, 1), Value::Number(200.0));
        // 跨表公式必须固化为计算结果，不留断链
        assert_eq!(east.sheets[0].formula_of(0, 2), None);
        assert_eq!(east.sheets[0].value(0, 2), Value::Number(13.0));
        assert_eq!(east.sheets[0].tab_color, Some([68, 114, 196]));
        assert!(east.sheets[0].merges.at(2, 0).is_some());
        // 单元格图片已固化为静态 ID 并带入独立工作簿（xlsx::load 规范化为 =DISPIMG("IMG01",1)）
        let img_f = east.sheets[0].formula_of(1, 1).unwrap();
        assert_eq!(
            crate::cell_images::resolve(&east, 0, 1, 1, img_f)
                .unwrap()
                .source,
            "IMG01"
        );
        assert!(east.cell_images.contains_key("IMG01"));

        // 华南不应带入无关的 IMG01 图片
        let south = crate::xlsx::load(&out_dir.join("年度台账_02_华南.xlsx")).unwrap();
        assert!(south.cell_images.is_empty());

        // 2. ValuesOnly 模式导出不覆盖已有目录，并固化全部公式
        let ctl2 = ExportControl::default();
        let out_dir2 = export_worksheets_to_folder(
            wb.clone(),
            &entries,
            ExportContentMode::ValuesOnly,
            true,
            dir.path(),
            "拆分结果",
            &ctl2,
        )
        .unwrap();
        assert_ne!(out_dir, out_dir2, "不应覆盖已有导出目录");
        let east_val = crate::xlsx::load(&out_dir2.join("年度台账_01_华东.xlsx")).unwrap();
        assert_eq!(east_val.sheets[0].formula_of(0, 1), None);
        assert_eq!(east_val.sheets[0].value(0, 1), Value::Number(200.0));
        let img_f_val = east_val.sheets[0].formula_of(1, 1).unwrap();
        assert_eq!(
            crate::cell_images::resolve(&east_val, 0, 1, 1, img_f_val)
                .unwrap()
                .source,
            "IMG01"
        );

        // 3. 提前取消不产生任何残留输出目录或半成品文件
        let before_entries: usize = std::fs::read_dir(dir.path()).unwrap().count();
        let ctl_cancel = ExportControl::default();
        ctl_cancel.cancel();
        let err = export_worksheets_to_folder(
            wb,
            &entries,
            ExportContentMode::ValuesOnly,
            false,
            dir.path(),
            "取消测试",
            &ctl_cancel,
        );
        assert!(err.is_err());
        let after_entries: usize = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(before_entries, after_entries);
    }

    #[test]
    fn build_directory_includes_metrics_links_and_handles_replace() {
        let mut wb = sample_workbook(&["工作表目录", "1月'明细", "隐藏台账"]);
        wb.sheets[1].set(0, 0, text_cell("日期"));
        wb.sheets[1].set(1, 0, text_cell("2026-01-01"));
        wb.sheets[1].set(1, 1, Cell { value: Value::Number(88.0), formula: None });
        wb.sheets[2].set_visibility(SheetVisibility::Hidden);

        let built = build_directory(&wb, &all_ids(&wb), &DirectoryOptions::default()).unwrap();
        assert_eq!(built.replace_index, Some(0));
        assert_eq!(built.rows.len(), 2, "替换已有目录时跳过目录表自身");
        assert_eq!(built.sheet.name, "工作表目录");
        assert_eq!(built.sheet.value(0, 1).display(), "工作表名称");
        assert_eq!(built.sheet.value(1, 1).display(), "1月'明细");
        assert_eq!(built.sheet.value(1, 2), Value::Number(2.0));
        assert_eq!(built.sheet.value(1, 3), Value::Number(2.0));
        assert_eq!(built.sheet.value(1, 4), Value::Number(3.0));
        assert_eq!(built.sheet.value(1, 5).display(), "可见");
        assert_eq!(built.sheet.value(2, 5).display(), "隐藏");
        let link = built.sheet.hyperlinks.get(&(1, 1)).unwrap();
        assert_eq!(link.location, "'1月''明细'!A1");
        assert_eq!(built.sheet.freeze, Some((1, 0)));
    }

    #[test]
    fn directory_replace_sanitizes_name_and_skips_pivot_host_sheets() {
        let mut wb = sample_workbook(&["目录_1", "明细表"]);
        let opts = DirectoryOptions {
            sheet_name: "目录/1".into(),
            replace_existing: true,
            insert_first: true,
        };
        let (rows, replace_idx) = preview_directory_rows(&wb, &all_ids(&wb), &opts);
        assert_eq!(replace_idx, Some(0), "预览应按清洗后的名称命中已有目录表");
        assert_eq!(rows.len(), 1);
        let built = build_directory(&wb, &all_ids(&wb), &opts).unwrap();
        assert_eq!(built.replace_index, Some(0));
        assert_eq!(built.sheet.name, "目录_1");

        // 若同名工作表承载数据透视表，严禁替换，改建不重名的新目录表
        wb.pivots.push(crate::pivot_engine::PivotTableModel::new(
            "透视表1".into(),
            "明细表".into(),
            Some(wb.sheets[1].identity),
            0,
            (0, 0),
            crate::pivot_multi::PivotSpec2 {
                source: (0, 0, 1, 1),
                rows: Vec::new(),
                cols: Vec::new(),
                values: Vec::new(),
                filters: Vec::new(),
                layout: Default::default(),
            },
        ));
        let (rows_p, replace_p) = preview_directory_rows(&wb, &all_ids(&wb), &opts);
        assert_eq!(replace_p, None, "承载透视表的工作表不得被目录直接替换");
        assert_eq!(rows_p.len(), 2);
        let built_p = build_directory(&wb, &all_ids(&wb), &opts).unwrap();
        assert_eq!(built_p.replace_index, None);
        assert_eq!(built_p.sheet.name, "目录_1 (2)");
    }

    #[test]
    fn export_sanitizes_illegal_folder_name_and_clears_provenance_fields() {
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("source.xlsx");
        let mut init = sample_workbook(&["华东", "华南"]);
        init.sheets[0].set(0, 0, text_cell("收入"));
        init.sheets[0].set(1, 0, Cell { value: Value::Number(123.0), formula: None });
        crate::xlsx::save_atomic(&src_path, &init).unwrap();

        let mut loaded = crate::xlsx::load(&src_path).unwrap();
        loaded.sheets[0].source_needs_dom_repair = true;
        let standalone =
            build_standalone_workbook(&loaded, 0, ExportContentMode::PreserveFormulas).unwrap();
        let out_sh = &standalone.sheets[0];
        assert!(out_sh.source_part.is_none());
        assert!(out_sh.source_cells.is_none());
        assert!(out_sh.saved_cells.is_none());
        assert!(!out_sh.source_needs_dom_repair);

        let entries = plan_export_files(&loaded, &[loaded.sheets[0].identity], "{表名}", "Q1:表/1").unwrap();
        let ctl = ExportControl::default();
        let out_dir = export_worksheets_to_folder(
            loaded.clone(),
            &entries,
            ExportContentMode::PreserveFormulas,
            false,
            dir.path(),
            "Q1:报表/2026?*<>|...",
            &ctl,
        )
        .unwrap();
        assert!(out_dir.join("华东.xlsx").exists());
        let folder_name = out_dir.file_name().unwrap().to_string_lossy();
        assert!(!folder_name.contains([':', '/', '\\', '?', '*', '"', '<', '>', '|']));

        // 全非法字符或空白回退至默认目录名
        let ctl2 = ExportControl::default();
        let fallback_dir = export_worksheets_to_folder(
            loaded,
            &entries,
            ExportContentMode::ValuesOnly,
            false,
            dir.path(),
            ":///...",
            &ctl2,
        )
        .unwrap();
        assert_eq!(fallback_dir.file_name().unwrap().to_string_lossy(), "拆分工作簿结果");
    }

    #[test]
    fn standalone_workbook_keeps_open_password_policy() {
        let mut wb = Workbook::new_blank();
        wb.encryption = Some(crate::crypto::EncryptionSettings::new("one-file"));
        let out = build_standalone_workbook(&wb, 0, ExportContentMode::ValuesOnly).unwrap();
        assert!(out.has_open_password());
        wb.encryption = None;
        wb.host_has_open_password = true;
        let out = build_standalone_workbook(&wb, 0, ExportContentMode::PreserveFormulas).unwrap();
        assert!(out.host_has_open_password && !out.has_open_password());
    }

    #[test]
    fn standalone_workbook_reports_pictures_it_cannot_read() {
        let mut wb = sample_workbook(&["带图表", "明细"]);
        wb.sheets[0].pictures.push(crate::pic::Picture {
            part: "xl/media/gone.png".into(),
            name: "公章".into(),
            ..Default::default()
        });
        let err = build_standalone_workbook(&wb, 0, ExportContentMode::PreserveFormulas).unwrap_err();
        assert!(err.to_string().contains("公章"), "{err:#}");
        assert!(build_standalone_workbook(&wb, 1, ExportContentMode::PreserveFormulas).is_ok());

        // The placeholder Excel leaves for a picture it lost itself does not block the export.
        wb.sheets[0].pictures[0].part = "xl/NULL".into();
        let out = build_standalone_workbook(&wb, 0, ExportContentMode::PreserveFormulas).unwrap();
        assert!(out.sheets[0].pictures.is_empty());
    }

    #[test]
    fn h4_build_standalone_workbook_hydrates_lazy_pictures_from_encrypted_xlsx() {
        let dir = tempfile::tempdir().unwrap();
        let enc_path = dir.path().join("encrypted_pic.xlsx");

        // Minimal valid 1x1 PNG bytes.
        let png_bytes: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let mut wb = sample_workbook(&["带图加密表", "明细"]);
        wb.sheets[0].set(0, 0, text_cell("印章"));
        let pic = crate::pic::Picture {
            rect: (0, 1, 2, 3),
            off: [0; 4],
            part: "xl/media/image1.png".into(),
            data: Some(std::sync::Arc::new(png_bytes.clone())),
            ext: "png".into(),
            name: "stamp".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        };
        wb.sheets[0].pictures.push(pic);
        wb.sheets[0].pictures_dirty = true;
        wb.encryption = Some(crate::crypto::EncryptionSettings::new("secret123"));
        crate::xlsx::save_atomic(&enc_path, &wb).unwrap();

        let mut loaded = crate::xlsx::load_with_password(&enc_path, "secret123").unwrap();
        // Force lazy state (decrypted temp cleared, pic.data = None) to prove open_media_zip_source decrypts OLE.
        loaded.decrypted = None;
        assert_eq!(loaded.sheets[0].pictures.len(), 1);
        loaded.sheets[0].pictures[0].data = None;
        assert!(!loaded.sheets[0].pictures[0].part.is_empty());

        let standalone =
            build_standalone_workbook(&loaded, 0, ExportContentMode::PreserveFormulas).unwrap();
        assert_eq!(
            standalone.sheets[0].pictures.len(),
            1,
            "lazy floating picture in encrypted .xlsx must be hydrated, not silently dropped"
        );
        assert_eq!(
            standalone.sheets[0].pictures[0]
                .data
                .as_deref()
                .map(Vec::as_slice),
            Some(png_bytes.as_slice())
        );
    }

    #[test]
    fn h8_preview_directory_rows_skips_external_pivot_host_sheet() {
        let mut wb = sample_workbook(&["工作表目录", "明细表"]);
        let dir_id = wb.sheets[0].identity;
        wb.external_pivots.push(
            crate::pivot_parse::external::ExternalPivot::stub_for_test(
                dir_id,
                "ExtPivot1".into(),
                "xl/pivotTables/pivotTable1.xml".into(),
                (0, 0, 5, 3),
            ),
        );
        let opts = DirectoryOptions::default();
        let (rows, replace_idx) = preview_directory_rows(&wb, &all_ids(&wb), &opts);
        assert_eq!(
            replace_idx, None,
            "external_pivots host sheet must not be selected for directory replacement"
        );
        assert_eq!(rows.len(), 2);
        let built = build_directory(&wb, &all_ids(&wb), &opts).unwrap();
        assert_eq!(built.replace_index, None);
        assert_eq!(built.sheet.name, "工作表目录 (2)");

        // Worksheet-protected directory sheet is likewise skipped for in-place replacement.
        wb.external_pivots.clear();
        wb.sheets[0].protection = Some(crate::protection::SheetProtection::default());
        let (_, prot_replace_idx) = preview_directory_rows(&wb, &all_ids(&wb), &opts);
        assert_eq!(
            prot_replace_idx, None,
            "worksheet-protected sheet must not be selected for directory replacement"
        );
    }
}

#[cfg(test)]
mod m5p1;

#[cfg(test)]
mod projection_dependencies {
    use super::*;
    use crate::{formula::recalc_all_force,xlsx};

    #[test]
    fn standalone_keeps_ranges_but_not_readers_of_a_frozen_spill_or_missing_lambda() {
        let dir = tempfile::tempdir().unwrap();
        for local in [true,false] {
            let mut w=Workbook::new_blank();
            w.sheets[0].name="Data".into();
            w.sheets[0].set(0,0,Cell{value:Value::Number(2.),formula:None});
            w.sheets[0].set(0,1,Cell{value:Value::Number(6.),formula:None});
            w.sheets.push(Sheet::new("Report"));
            w.names.extend([
                ("ReadTarget".into(),None,"_xlfn.LAMBDA(_xlpm.addr,INDIRECT(_xlpm.addr))".into()),
                ("ReadAlias".into(),None,"ReadTarget".into()),
                ("ReadTotal".into(),Some(1),"LAMBDA(addr,ReadAlias(addr)+1)".into())
            ]);
            w.names_dirty=true;
            for (col,f) in [
                if local { "=SEQUENCE(2)" } else { "=SEQUENCE(Data!A1)" },
                "=SUM(A1#)", "=SUM(A1:A2)", r#"=ReadTotal("Data!B1")"#, "=D1*10",
            ].into_iter().enumerate() {
                w.sheets[1].set(0,col as u32,Cell{value:Value::Empty,formula:Some(f.into())});
            }
            recalc_all_force(&mut w);
            let row=|w:&Workbook,i:usize| [1,2,3,4].map(|c| w.sheet(i).value(0,c));
            let expected=[3.,3.,7.,70.].map(Value::Number);
            assert_eq!(row(&w,1),expected);
            for values in [true,false] {
                let mode=if values {ExportContentMode::ValuesOnly} else {ExportContentMode::PreserveFormulas};
                let copy=build_standalone_workbook(&w,1,mode).unwrap();
                let q=dir.path().join(format!("{local}-{values}.xlsx"));
                xlsx::save_atomic(&q,&copy).unwrap();
                let mut out=xlsx::load(&q).unwrap();
                assert_eq!(row(&out,0),expected);
                recalc_all_force(&mut out);
                assert_eq!(row(&out,0),expected);
                for (c,retained) in [local,local,true,false,true].into_iter().enumerate() {
                    assert_eq!(out.sheet(0).formula_of(0,c as u32).is_some(), retained && !values);
                }
            }
            assert!(w.sheet(1).formula_of(0,3).is_some());
        }
    }
}
