//! 选区 / 整表 AI 智能翻译核心引擎：选区收集、智能跳过规则、去重分批、
//! 严格 JSON 响应解析与三种输出模式规划（原地替换 / 右侧对照列 / 新建译文工作表）。
//!
//! 本模块保持纯 Rust 无 UI、无网络依赖，所有写入计划最终由宿主经统一事务入口原子提交。

use crate::model::{Cell, CellRef, Sheet, Value, Workbook, cell_name};
use crate::style::{Border, BorderSide, CellStyle, StyleTable, is_date_format};
use crate::tx::CellWrite;
use crate::wps_data::{text_cell, unique_sheet_name};
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::{Map as JsonMap, Value as JsonValue};
use std::collections::{BTreeMap, HashMap, HashSet};

/// 单元格最大文本长度（UTF-16 码元，与 Excel 规范一致）。
pub const MAX_UTF16: usize = 32_767;
/// 默认每批最大唯一文本条数。
pub const DEFAULT_BATCH_MAX_ITEMS: usize = 40;
/// 默认每批最大字符数预算。
pub const DEFAULT_BATCH_MAX_CHARS: usize = 4_000;
/// 单次翻译最大目标单元格数上限，防止误操作导致超长等待或内存飙升。
pub const MAX_TARGETS: usize = 200_000;
/// 单次翻译最大去重后唯一文本条数上限。
pub const MAX_UNIQUE_TEXTS: usize = 20_000;
const CANCEL_EVERY: usize = 4_096;

/// 预置语言选项。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LangPreset {
    #[default]
    Auto,
    ZhHans,
    ZhHant,
    En,
    Ja,
    Ko,
    Fr,
    De,
    Es,
    Custom,
}

impl LangPreset {
    pub const SOURCE_PRESETS: [Self; 9] = [
        Self::Auto,
        Self::ZhHans,
        Self::ZhHant,
        Self::En,
        Self::Ja,
        Self::Ko,
        Self::Fr,
        Self::De,
        Self::Es,
    ];

    pub const TARGET_PRESETS: [Self; 9] = [
        Self::ZhHans,
        Self::ZhHant,
        Self::En,
        Self::Ja,
        Self::Ko,
        Self::Fr,
        Self::De,
        Self::Es,
        Self::Custom,
    ];

    #[must_use]
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Auto => "自动检测",
            Self::ZhHans => "简体中文",
            Self::ZhHant => "繁体中文",
            Self::En => "English",
            Self::Ja => "日本語",
            Self::Ko => "한국어",
            Self::Fr => "Français",
            Self::De => "Deutsch",
            Self::Es => "Español",
            Self::Custom => "自定义语言…",
        }
    }

    #[must_use]
    pub const fn label_en(self) -> &'static str {
        match self {
            Self::Auto => "Auto Detect",
            Self::ZhHans => "Simplified Chinese",
            Self::ZhHant => "Traditional Chinese",
            Self::En => "English",
            Self::Ja => "Japanese",
            Self::Ko => "Korean",
            Self::Fr => "French",
            Self::De => "German",
            Self::Es => "Spanish",
            Self::Custom => "Custom…",
        }
    }

    #[must_use]
    pub const fn prompt_name(self) -> &'static str {
        match self {
            Self::Auto => "auto-detected source language",
            Self::ZhHans => "Simplified Chinese (简体中文)",
            Self::ZhHant => "Traditional Chinese (繁體中文)",
            Self::En => "English",
            Self::Ja => "Japanese (日本語)",
            Self::Ko => "Korean (한국어)",
            Self::Fr => "French (Français)",
            Self::De => "German (Deutsch)",
            Self::Es => "Spanish (Español)",
            Self::Custom => "",
        }
    }

    /// 用于右侧对照列表头与新工作表名后缀的简短标签。
    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::ZhHans => "中文",
            Self::ZhHant => "繁體",
            Self::En => "English",
            Self::Ja => "日本語",
            Self::Ko => "한국어",
            Self::Fr => "Français",
            Self::De => "Deutsch",
            Self::Es => "Español",
            Self::Custom => "",
        }
    }
}

/// 源语言与目标语言配置。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LanguageSpec {
    pub source: LangPreset,
    pub target: LangPreset,
    pub custom_target: String,
}

impl Default for LanguageSpec {
    fn default() -> Self {
        Self {
            source: LangPreset::Auto,
            target: LangPreset::En,
            custom_target: String::new(),
        }
    }
}

impl LanguageSpec {
    /// `None` 表示由模型自动检测源语言。
    #[must_use]
    pub fn source_prompt_name(&self) -> Option<&'static str> {
        match self.source {
            LangPreset::Auto | LangPreset::Custom => None,
            other => Some(other.prompt_name()),
        }
    }

    /// 返回目标语言提示词名称；自定义目标语言为空时返回 `None`。
    #[must_use]
    pub fn target_prompt_name(&self) -> Option<String> {
        match self.target {
            LangPreset::Auto => None,
            LangPreset::Custom => {
                let trimmed = self.custom_target.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }
            other => Some(other.prompt_name().to_owned()),
        }
    }

    /// 返回适合表头后缀与工作表名后缀的简短目标语言名称。
    #[must_use]
    pub fn target_short_label(&self) -> String {
        match self.target {
            LangPreset::Custom => {
                let trimmed = self.custom_target.trim();
                if trimmed.is_empty() {
                    "译文".to_owned()
                } else {
                    trimmed.chars().take(12).collect()
                }
            }
            LangPreset::Auto => "译文".to_owned(),
            other => other.short_label().to_owned(),
        }
    }

    /// 快速互换源语言与目标语言。
    pub fn swap(&mut self) {
        if self.target == LangPreset::Custom {
            if self.source != LangPreset::Auto {
                self.target = self.source;
                self.source = LangPreset::Auto;
            }
            return;
        }
        if self.source == LangPreset::Auto {
            let old_target = self.target;
            self.source = old_target;
            self.target = if old_target == LangPreset::ZhHans {
                LangPreset::En
            } else {
                LangPreset::ZhHans
            };
            return;
        }
        std::mem::swap(&mut self.source, &mut self.target);
    }
}

/// 翻译范围。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TranslateScope {
    #[default]
    Selection,
    ActiveSheet,
}

/// 译文输出模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TranslateOutputMode {
    /// 原地替换选区/工作表内的译文单元格（单步撤销）。
    #[default]
    InPlace,
    /// 在选区/数据表右侧新增对照列并写入译文与表头（单步撤销）。
    AdjacentRightColumn,
    /// 生成独立的新工作表（单步撤销）。
    NewBilingualSheet,
}

/// 新工作表输出样式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum NewSheetStyle {
    /// 保留完整表格布局、公式、数值、样式、合并与列宽，仅替换已翻译的文本单元格。
    #[default]
    TranslatedCopy,
    /// 生成简洁的三列双语对照表：`单元格位置 | 原文 | 译文`。
    BilingualTable,
}

/// 收集与分批选项。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TranslateOptions {
    pub scope: TranslateScope,
    pub output_mode: TranslateOutputMode,
    pub new_sheet_style: NewSheetStyle,
    /// 跳过纯编号/代码/符号（如 `E001`、`SKU-123`、`---`、URL、邮箱）。
    pub skip_codes: bool,
    /// 跳过包含局部富文本格式的单元格（原地替换模式默认开启，避免丢失分段样式）。
    pub skip_rich_text: bool,
    pub batch_max_items: usize,
    pub batch_max_chars: usize,
}

impl Default for TranslateOptions {
    fn default() -> Self {
        Self {
            scope: TranslateScope::Selection,
            output_mode: TranslateOutputMode::InPlace,
            new_sheet_style: NewSheetStyle::TranslatedCopy,
            skip_codes: true,
            skip_rich_text: true,
            batch_max_items: DEFAULT_BATCH_MAX_ITEMS,
            batch_max_chars: DEFAULT_BATCH_MAX_CHARS,
        }
    }
}

/// 透明跳过计数，用于界面预览与完成提示。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SkipStats {
    pub formulas: usize,
    pub spilled: usize,
    pub numbers: usize,
    pub dates: usize,
    pub bools_and_errors: usize,
    pub codes: usize,
    pub hidden_rows: usize,
    pub rich_text: usize,
}

impl SkipStats {
    #[must_use]
    pub const fn numbers_and_dates(self) -> usize {
        self.numbers + self.dates
    }

    #[must_use]
    pub const fn total(self) -> usize {
        self.formulas
            + self.spilled
            + self.numbers
            + self.dates
            + self.bools_and_errors
            + self.codes
            + self.hidden_rows
            + self.rich_text
    }
}

/// 待翻译的单个源单元格记录。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranslateTarget {
    pub row: u32,
    pub col: u32,
    pub unique_idx: usize,
    pub had_rich_text: bool,
}

/// 发送给模型的一批去重文本索引。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslateBatch {
    pub batch_index: usize,
    pub unique_indices: Vec<usize>,
}

/// 选区收集、去重与分批结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranslateCollectPlan {
    pub targets: Vec<TranslateTarget>,
    pub unique_texts: Vec<String>,
    /// 每条唯一文本在待翻译单元格中的出现次数。
    pub unique_counts: Vec<usize>,
    /// 每条唯一文本首次出现的单元格坐标 `(row, col)`。
    pub unique_first_cell: Vec<(u32, u32)>,
    pub batches: Vec<TranslateBatch>,
    pub skipped: SkipStats,
    pub effective_rects: Vec<(u32, u32, u32, u32)>,
}

impl TranslateCollectPlan {
    #[must_use]
    pub fn cell_count(&self) -> usize {
        self.targets.len()
    }

    #[must_use]
    pub fn unique_count(&self) -> usize {
        self.unique_texts.len()
    }

    #[must_use]
    pub fn batch_count(&self) -> usize {
        self.batches.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }
}

/// 工作表过期校验戳：防止翻译期间或预览编辑期间源表被改动而覆盖新数据。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SheetTranslateStamp {
    pub sheet_identity: u64,
    pub cell_rev: u64,
    pub style_rev: u64,
    pub hidden_rev: u64,
    pub hidden_user_rev: u64,
    pub rich_rev: u64,
}

impl SheetTranslateStamp {
    #[must_use]
    pub fn capture(sheet: &Sheet) -> Self {
        Self {
            sheet_identity: sheet.identity,
            cell_rev: sheet.cell_revision(),
            style_rev: sheet.display_style_revision(),
            hidden_rev: sheet.hidden_rows.revision(),
            hidden_user_rev: sheet.hidden_rows_user.revision(),
            rich_rev: sheet.rich.revision(),
        }
    }
}

/// 校验目标工作表自抓取翻译计划以来是否发生变更。
pub fn check_not_stale(expected: SheetTranslateStamp, current: &Sheet) -> Result<()> {
    ensure!(
        current.identity == expected.sheet_identity,
        "当前工作表已切换，请重新核对后再应用译文"
    );
    ensure!(
        current.cell_revision() == expected.cell_rev
            && current.display_style_revision() == expected.style_rev
            && current.hidden_rows.revision() == expected.hidden_rev
            && current.hidden_rows_user.revision() == expected.hidden_user_rev
            && current.rich.revision() == expected.rich_rev,
        "工作表内容或筛选状态已发生变化，为避免覆盖最新数据已取消写入，请重新翻译或刷新"
    );
    Ok(())
}

/// 判断文本是否属于无需翻译的纯编号、代码、符号、URL 或邮箱。
///
/// 规则刻意保持保守：
/// - 含任意中文/日文/韩文等非 ASCII 自然语言字母的文本一律视为可翻译（如 `"部门01"`、`"第1季度"`）；
/// - 不含任何字母（仅数字、标点、货币符号、日期串等）的文本跳过；
/// - 含空格的自然英文短语（如 `"Finance Dept"`、`"Q1 Revenue"`）与纯英文单词（如 `"TOTAL"`、`"Sales"`）保留翻译；
/// - 无空格的 ASCII 字母+数字代码（如 `E001`、`SKU-123`、`INV_2026_001`、`v2.13`）、URL、邮箱、路径跳过。
#[must_use]
pub fn looks_like_code_or_symbol(raw: &str) -> bool {
    let text = raw.trim();
    if text.is_empty() {
        return true;
    }

    let mut has_alpha = false;
    let mut has_non_ascii_alpha = false;
    for ch in text.chars() {
        if ch.is_alphabetic() {
            has_alpha = true;
            if !ch.is_ascii_alphabetic() {
                has_non_ascii_alpha = true;
            }
        }
    }

    // 纯数字、纯标点、符号、日期/金额文本串（无任何字母）直接跳过。
    if !has_alpha {
        return true;
    }
    // 含汉字、假名、韩文等自然语言字符的一律参与翻译。
    if has_non_ascii_alpha {
        return false;
    }

    // 含空白字符的短语/句子通常为自然语言，不按编号跳过。
    if text.chars().any(char::is_whitespace) {
        return false;
    }

    let lower = text.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("www.")
        || lower.starts_with("ftp://")
        || lower.starts_with("mailto:")
    {
        return true;
    }

    // 简单邮箱判定：local@domain.tld
    if let Some((local, domain)) = text.split_once('@')
        && !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
    {
        return true;
    }

    // Windows 盘符路径（如 `C:\foo\bar`）或 Unix 路径（如 `/etc/hosts`）
    let bytes = text.as_bytes();
    if (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/'))
        || (bytes.len() >= 2 && bytes[0] == b'/' && text[1..].contains('/'))
    {
        return true;
    }

    // 仅由 ASCII 字母、数字与常见编号分隔符组成，且至少包含 1 个数字。
    let allowed_code_char = |c: char| {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '#' | '+')
    };
    let digit_count = text.chars().filter(char::is_ascii_digit).count();
    let letter_count = text.chars().filter(char::is_ascii_alphabetic).count();
    if digit_count > 0 && text.chars().all(allowed_code_char) {
        // 检查是否存在像自然词的长小写字母段（如 `Revenue2026` 中 `evenue` 有 6 个连续小写字母）。
        let mut max_lower_run = 0usize;
        let mut cur_lower_run = 0usize;
        for ch in text.chars() {
            if ch.is_ascii_lowercase() {
                cur_lower_run += 1;
                max_lower_run = max_lower_run.max(cur_lower_run);
            } else {
                cur_lower_run = 0;
            }
        }
        if max_lower_run < 5 || digit_count >= letter_count {
            return true;
        }
    }

    false
}

/// 扫描选区或整表，按智能跳过规则筛选出待翻译单元格、去重并分批。
pub fn collect_translation_plan(
    sheet: &Sheet,
    styles: &StyleTable,
    rects: &[(u32, u32, u32, u32)],
    options: &TranslateOptions,
    cancelled: &dyn Fn() -> bool,
) -> Result<TranslateCollectPlan> {
    let mut plan = TranslateCollectPlan::default();
    let Some((ur1, uc1, ur2, uc2)) = sheet.used_bounds() else {
        return Ok(plan);
    };

    // 整列/整表选区安全裁剪到 used_bounds()，避免遍历百万空行。
    let clamped_rects: Vec<(u32, u32, u32, u32)> = match options.scope {
        TranslateScope::ActiveSheet => vec![(ur1, uc1, ur2, uc2)],
        TranslateScope::Selection => {
            let mut out = Vec::with_capacity(rects.len());
            for &(r1, c1, r2, c2) in rects {
                let (lo_r, hi_r) = (r1.min(r2), r1.max(r2));
                let (lo_c, hi_c) = (c1.min(c2), c1.max(c2));
                ensure!(
                    hi_r < crate::sync::MAX_ROWS && hi_c < crate::sync::MAX_COLS,
                    "选区超出工作表范围"
                );
                let cr1 = lo_r.max(ur1);
                let cc1 = lo_c.max(uc1);
                let cr2 = hi_r.min(ur2);
                let cc2 = hi_c.min(uc2);
                if cr1 <= cr2 && cc1 <= cc2 {
                    out.push((cr1, cc1, cr2, cc2));
                }
            }
            out
        }
    };
    plan.effective_rects = clamped_rects.clone();
    if clamped_rects.is_empty() {
        return Ok(plan);
    }

    // 收集去重坐标并按阅读顺序 (row, col) 排序，保证去重结果与分批 100% 确定性。
    let mut coords: Vec<(u32, u32)> = Vec::new();
    let mut seen_coords: HashSet<(u32, u32)> = HashSet::new();
    let mut scanned = 0usize;
    for &rect in &clamped_rects {
        for (pos, _) in sheet.iter_rect(rect) {
            scanned += 1;
            if scanned.is_multiple_of(CANCEL_EVERY) {
                ensure!(!cancelled(), "已取消扫描");
            }
            let key = (pos.row, pos.col);
            if clamped_rects.len() == 1 || seen_coords.insert(key) {
                coords.push(key);
            }
        }
    }
    coords.sort_unstable();

    let mut unique_map: HashMap<String, usize> = HashMap::new();
    for (idx, (row, col)) in coords.into_iter().enumerate() {
        if idx.is_multiple_of(CANCEL_EVERY) {
            ensure!(!cancelled(), "已取消扫描");
        }
        if sheet.spilled.contains(&CellRef::new(row, col)) {
            plan.skipped.spilled += 1;
            continue;
        }
        let Some(input) = sheet.authored_input(row, col) else {
            continue;
        };
        if input.formula.is_none() && matches!(input.value, Value::Empty) {
            continue;
        }
        if sheet.hidden_rows.contains(&row) || sheet.hidden_rows_user.contains(&row) {
            plan.skipped.hidden_rows += 1;
            continue;
        }
        if input.formula.is_some() {
            plan.skipped.formulas += 1;
            continue;
        }

        match &input.value {
            Value::Empty => continue,
            Value::Number(_) => {
                let fmt = &styles.get(sheet.style_of(row, col)).format;
                if is_date_format(fmt) {
                    plan.skipped.dates += 1;
                } else {
                    plan.skipped.numbers += 1;
                }
            }
            Value::Bool(_) | Value::Error(_) => {
                plan.skipped.bools_and_errors += 1;
            }
            Value::Text(text) => {
                let s = text.as_ref();
                if s.trim().is_empty() {
                    continue;
                }
                let is_rich = sheet.rich.contains_key(&(row, col))
                    || sheet.has_source_character_data(row, col);
                if is_rich && options.skip_rich_text {
                    plan.skipped.rich_text += 1;
                    continue;
                }
                if options.skip_codes && looks_like_code_or_symbol(s) {
                    plan.skipped.codes += 1;
                    continue;
                }

                ensure!(
                    plan.targets.len() < MAX_TARGETS,
                    "待翻译单元格超过上限（最多 {MAX_TARGETS} 格），请缩小翻译范围"
                );
                let unique_idx = if let Some(&existing) = unique_map.get(s) {
                    plan.unique_counts[existing] += 1;
                    existing
                } else {
                    ensure!(
                        plan.unique_texts.len() < MAX_UNIQUE_TEXTS,
                        "去重后的唯一文本超过上限（最多 {MAX_UNIQUE_TEXTS} 条），请分区域翻译"
                    );
                    let next_idx = plan.unique_texts.len();
                    let owned = s.to_owned();
                    unique_map.insert(owned.clone(), next_idx);
                    plan.unique_texts.push(owned);
                    plan.unique_counts.push(1);
                    plan.unique_first_cell.push((row, col));
                    next_idx
                };
                plan.targets.push(TranslateTarget {
                    row,
                    col,
                    unique_idx,
                    had_rich_text: is_rich,
                });
            }
        }
    }

    plan.batches = build_batches(
        &plan.unique_texts,
        options.batch_max_items,
        options.batch_max_chars,
    );
    Ok(plan)
}

/// 按条目数与字符数双上限将唯一文本列表确定性切分为多个批次。
#[must_use]
pub fn build_batches(
    unique_texts: &[String],
    max_items: usize,
    max_chars: usize,
) -> Vec<TranslateBatch> {
    if unique_texts.is_empty() {
        return Vec::new();
    }
    let max_items = max_items.max(1);
    let max_chars = max_chars.max(1);
    let mut batches = Vec::new();
    let mut cur_indices = Vec::new();
    let mut cur_chars = 0usize;

    for (idx, text) in unique_texts.iter().enumerate() {
        let len = text.chars().count();
        if !cur_indices.is_empty()
            && (cur_indices.len() >= max_items || cur_chars.saturating_add(len) > max_chars)
        {
            batches.push(TranslateBatch {
                batch_index: batches.len(),
                unique_indices: std::mem::take(&mut cur_indices),
            });
            cur_chars = 0;
        }
        cur_indices.push(idx);
        cur_chars = cur_chars.saturating_add(len);
    }
    if !cur_indices.is_empty() {
        batches.push(TranslateBatch {
            batch_index: batches.len(),
            unique_indices: cur_indices,
        });
    }
    batches
}

/// 构造严格 JSON 输出协议的系统提示词。
pub fn build_system_prompt(spec: &LanguageSpec, glossary_hint: &str) -> Result<String> {
    let target = spec
        .target_prompt_name()
        .ok_or_else(|| anyhow!("请填写目标语言"))?;
    let source_clause = match spec.source_prompt_name() {
        Some(src) => format!("from {src} into {target}"),
        None => format!("into {target} (auto-detecting the source language of each item)"),
    };
    let mut prompt = format!(
        "You are a professional spreadsheet translator. Translate each string value in the user's JSON object {source_clause}.\n\
         Rules:\n\
         1. Return ONLY a single valid JSON object with the EXACT same string integer keys (\"0\", \"1\", ...) mapped to the translated strings.\n\
         2. Do NOT omit any key, do NOT merge or split items, and do NOT wrap output in markdown fences or add commentary.\n\
         3. Preserve line breaks (\\n), numbers, currency symbols, units, placeholders (e.g. {{0}}, %s), and embedded product/account codes verbatim.\n\
         4. Keep spreadsheet headers, department names, and business/financial terminology concise, idiomatic, and consistent across all items.\n\
         5. If an item is already in the target language or is an untranslatable proper code, keep it accurate and natural."
    );
    let hint = glossary_hint.trim();
    if !hint.is_empty() {
        prompt.push_str("\n6. Domain glossary / style requirement from user: ");
        prompt.push_str(hint);
    }
    Ok(prompt)
}

/// 构造单批次用户输入 JSON：`{"0": "...", "1": "..."}`。
#[must_use]
pub fn build_batch_user_prompt(unique_texts: &[String], batch: &TranslateBatch) -> String {
    let mut map = JsonMap::with_capacity(batch.unique_indices.len());
    for (local_idx, &unique_idx) in batch.unique_indices.iter().enumerate() {
        let text = unique_texts
            .get(unique_idx)
            .map(String::as_str)
            .unwrap_or("");
        map.insert(local_idx.to_string(), JsonValue::String(text.to_owned()));
    }
    serde_json::to_string(&JsonValue::Object(map)).unwrap_or_else(|_| "{}".to_owned())
}

/// 剥离推理模型输出的 `<think>...</think>` 思考块（大小写不敏感）。
pub fn strip_think_blocks(raw: &str) -> Result<String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(open) = lower.find("<think>") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..open]);
        let after_open = &rest[open + "<think>".len()..];
        let after_lower = after_open.to_ascii_lowercase();
        let Some(close) = after_lower.find("</think>") else {
            bail!("模型仅输出了未闭合的思考内容，未返回译文 JSON");
        };
        rest = &after_open[close + "</think>".len()..];
    }
    Ok(out)
}

fn strip_markdown_code_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some(after_open) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let after_lang = match after_open.find('\n') {
        Some(nl) => &after_open[nl + 1..],
        None => return trimmed,
    };
    if let Some(close) = after_lang.rfind("```") {
        after_lang[..close].trim()
    } else {
        after_lang.trim()
    }
}

/// 从带前后说明文字的响应中提取最外层平衡 JSON 对象或数组切片（严格尊重字符串引号与转义）。
fn extract_balanced_json(raw: &str, open_ch: char, close_ch: char) -> Option<&str> {
    let mut start: Option<usize> = None;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in raw.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            continue;
        }
        if ch == open_ch {
            if depth == 0 {
                start = Some(idx);
            }
            depth += 1;
        } else if ch == close_ch && depth > 0 {
            depth -= 1;
            if depth == 0
                && let Some(s) = start
            {
                return Some(&raw[s..=idx]);
            }
        }
    }
    None
}

/// 单批次 JSON 译文解析结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchParseResult {
    /// 长度严格等于 `expected_count`；缺失条目保持 `None`，绝不静默篡改原单元格。
    pub translations: Vec<Option<String>>,
    /// 模型漏译或类型异常的批内下标（0 基）。
    pub missing_indices: Vec<usize>,
    /// 模型多返回的未知键个数。
    pub extra_keys: usize,
}

fn validate_cell_utf16(text: &str) -> Result<()> {
    ensure!(
        text.len() <= MAX_UTF16 || text.encode_utf16().count() <= MAX_UTF16,
        "译文超过 {MAX_UTF16} 个字符，超出单元格容量上限"
    );
    Ok(())
}

/// 只有空白或看不见的零宽字符的译文，写进单元格等于清空原文，一律按未译处理。
pub fn is_blank_translation(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_whitespace() || matches!(c, '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}'))
}

/// 第 `idx` 条原文的可用译文，空白译文视为没有。
fn usable(translations: &[Option<String>], idx: usize) -> Option<&str> {
    translations[idx].as_deref().filter(|t| !is_blank_translation(t))
}

/// 弹性解析模型返回的单批次译文 JSON：
/// - 自动剥离 `<think>...</think>` 与 Markdown 代码围栏；
/// - 容忍模型附带的少量说明文字，精确定位平衡 JSON 对象；
/// - 精确映射 `"0".."N"` 键，明确汇报缺失/多出条目，绝不静默错位或覆盖；
/// - 空白译文计为缺失；整批从 1 开始编号时每条都会错一位，整批拒绝。
pub fn parse_batch_response(raw: &str, expected_count: usize) -> Result<BatchParseResult> {
    if expected_count == 0 {
        return Ok(BatchParseResult {
            translations: Vec::new(),
            missing_indices: Vec::new(),
            extra_keys: 0,
        });
    }
    let without_think = strip_think_blocks(raw)?;
    let unfenced = strip_markdown_code_fence(&without_think);
    ensure!(!unfenced.is_empty(), "模型返回为空，未包含译文 JSON");

    let parsed: JsonValue = serde_json::from_str(unfenced)
        .or_else(|_| {
            extract_balanced_json(unfenced, '{', '}')
                .ok_or_else(|| anyhow!("missing object"))
                .and_then(|slice| serde_json::from_str(slice).map_err(anyhow::Error::from))
        })
        .or_else(|_| {
            extract_balanced_json(unfenced, '[', ']')
                .ok_or_else(|| anyhow!("missing array"))
                .and_then(|slice| serde_json::from_str(slice).map_err(anyhow::Error::from))
        })
        .map_err(|_| anyhow!("无法解析模型返回的译文 JSON，请重试或更换模型"))?;

    // 兼容模型多包一层 {"translations": {...}} 或 {"items": [...]} 的情况。
    let effective = match &parsed {
        JsonValue::Object(map)
            if map.len() == 1
                && map.keys().next().is_some_and(|k| {
                    matches!(
                        k.to_ascii_lowercase().as_str(),
                        "translations" | "items" | "result" | "results" | "data"
                    )
                }) =>
        {
            map.values().next().unwrap_or(&parsed)
        }
        _ => &parsed,
    };

    let mut translations: Vec<Option<String>> = vec![None; expected_count];
    let mut extra_keys = 0usize;
    let mut blanks = 0usize;
    let mut take = |slot: &mut Option<String>, val: &JsonValue| -> Result<()> {
        if let Some(s) = val.as_str() {
            validate_cell_utf16(s)?;
            if is_blank_translation(s) {
                blanks += 1;
            } else {
                *slot = Some(s.to_owned());
            }
        }
        Ok(())
    };

    match effective {
        JsonValue::Object(map) => {
            let has = |n: usize| map.keys().any(|k| k.trim().parse() == Ok(n));
            ensure!(
                expected_count < 2 || has(0) || !(has(1) || has(expected_count)),
                "模型返回的编号没有从 0 开始，译文会错位到别的单元格，本批没有采用，请重试"
            );
            for (key, val) in map {
                let parsed_idx = key.trim().parse::<usize>().ok();
                match parsed_idx {
                    Some(idx) if idx < expected_count => take(&mut translations[idx], val)?,
                    _ => {
                        extra_keys += 1;
                    }
                }
            }
        }
        JsonValue::Array(arr) => {
            ensure!(
                arr.len() == expected_count,
                "模型返回了 {} 条译文，与本批 {} 条不匹配",
                arr.len(),
                expected_count
            );
            for (slot, val) in translations.iter_mut().zip(arr) {
                take(slot, val)?;
            }
        }
        _ => bail!("模型返回的 JSON 根节点不是对象或数组"),
    }

    let missing_indices: Vec<usize> = translations
        .iter()
        .enumerate()
        .filter_map(|(i, v)| v.is_none().then_some(i))
        .collect();

    ensure!(
        missing_indices.len() < expected_count || blanks == 0,
        "模型返回的译文全是空白，原文没有改动，请重试或更换模型"
    );
    ensure!(
        missing_indices.len() < expected_count,
        "模型响应中未找到有效编号键（期望 \"0\"..\"{}\"）",
        expected_count - 1
    );

    Ok(BatchParseResult {
        translations,
        missing_indices,
        extra_keys,
    })
}

/// 原地替换模式的输出计划。
#[derive(Clone, Debug, Default)]
pub struct InPlacePlan {
    pub writes: Vec<CellWrite>,
    pub translated_cells: usize,
    pub unchanged_cells: usize,
    pub untranslated_cells: usize,
    pub cleared_rich_cells: usize,
}

/// 根据已翻译的唯一文本列表生成原地替换写入计划。
pub fn build_in_place_writes(
    plan: &TranslateCollectPlan,
    translations: &[Option<String>],
) -> Result<InPlacePlan> {
    ensure!(
        translations.len() == plan.unique_texts.len(),
        "译文数量与待翻译文本数不匹配"
    );
    let mut out = InPlacePlan::default();
    for target in &plan.targets {
        let Some(translated) = usable(translations, target.unique_idx) else {
            out.untranslated_cells += 1;
            continue;
        };
        if translated == plan.unique_texts[target.unique_idx] {
            out.unchanged_cells += 1;
            continue;
        }
        ensure!(
            translated.len() <= MAX_UTF16 || translated.encode_utf16().count() <= MAX_UTF16,
            "{} 的译文超过 {MAX_UTF16} 个字符，单元格放不下",
            cell_name(target.row, target.col)
        );
        out.writes
            .push(CellWrite::cell(target.row, target.col, text_cell(translated)));
        out.translated_cells += 1;
        if target.had_rich_text {
            out.cleared_rich_cells += 1;
        }
    }
    Ok(out)
}

/// 右侧对照列模式的单格写入记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdjacentColumnWrite {
    pub row: u32,
    pub col: u32,
    pub text: String,
    pub style_id: u16,
}

/// 右侧对照列模式的输出计划（由宿主经 `execute_sheet_paste_edit` 单步提交）。
#[derive(Clone, Debug, Default)]
pub struct AdjacentColumnPlan {
    pub writes: Vec<AdjacentColumnWrite>,
    /// 新增对照列 `(dest_col, width_px, source_col)`。
    pub new_columns: Vec<(u32, f32, u32)>,
    pub translated_cells: usize,
    pub header_cells: usize,
    pub untranslated_cells: usize,
}

/// 启发式判断选区首行是否属于数据表头行（避免把普通无表头双行文本误判成表头）。
fn row_looks_like_table_header(sheet: &Sheet, styles: &StyleTable, row: u32, col: u32) -> bool {
    if sheet
        .tables
        .iter()
        .any(|t| t.header_row && t.range.0 == row && (t.range.1..=t.range.3).contains(&col))
    {
        return true;
    }
    if sheet
        .filter
        .as_ref()
        .is_some_and(|f| f.range.0 == row && (f.range.1..=f.range.3).contains(&col))
    {
        return true;
    }
    let st_top = styles.get(sheet.style_of(row, col));
    let st_next = styles.get(sheet.style_of(row.saturating_add(1), col));
    let top_styled_distinct = (st_top.bold && !st_next.bold)
        || (st_top.fill.is_some() && st_top.fill != st_next.fill)
        || (!st_top.border[BorderSide::Bottom.idx()].is_none()
            && st_next.border[BorderSide::Bottom.idx()].is_none());
    if top_styled_distinct {
        return true;
    }
    // 同行另一列为文本而下一行同列为数值（典型的“列标题 + 数值明细”表格）。
    if let Some((_, uc1, ur2, uc2)) = sheet.used_bounds()
        && row < ur2
    {
        let next_row = row + 1;
        for c in uc1..=uc2.min(uc1.saturating_add(32)) {
            if c == col {
                continue;
            }
            if matches!(sheet.value(row, c), Value::Text(ref t) if !t.trim().is_empty())
                && matches!(sheet.value(next_row, c), Value::Number(_))
            {
                return true;
            }
        }
    }
    false
}

/// 生成「写入右侧新增对照列」计划：为每个有译文的源列在数据表右侧开辟新列，
/// 附加 `"{原表头} ({目标语言})"` 表头并匹配源列宽。
pub fn build_adjacent_column_plan(
    sheet: &Sheet,
    styles: &StyleTable,
    plan: &TranslateCollectPlan,
    translations: &[Option<String>],
    target_label: &str,
) -> Result<AdjacentColumnPlan> {
    ensure!(
        translations.len() == plan.unique_texts.len(),
        "译文数量与待翻译文本数不匹配"
    );
    let label = if target_label.trim().is_empty() {
        "译文"
    } else {
        target_label.trim()
    };

    let mut by_col: BTreeMap<u32, Vec<&TranslateTarget>> = BTreeMap::new();
    let mut untranslated = 0usize;
    for target in &plan.targets {
        if usable(translations, target.unique_idx).is_some() {
            by_col.entry(target.col).or_default().push(target);
        } else {
            untranslated += 1;
        }
    }
    let mut out = AdjacentColumnPlan {
        untranslated_cells: untranslated,
        ..Default::default()
    };
    if by_col.is_empty() {
        return Ok(out);
    }

    let used_right = sheet.used_bounds().map_or(0, |b| b.3);
    let max_src_col = by_col.keys().next_back().copied().unwrap_or(0);
    let start_col = used_right.max(max_src_col).saturating_add(1);
    let needed = by_col.len() as u32;
    ensure!(
        start_col.saturating_add(needed) <= crate::sync::MAX_COLS,
        "工作表右侧没有足够的空列（需要 {needed} 列）"
    );

    let mut next_dest_col = start_col;
    for (src_col, col_targets) in by_col {
        let dest_col = next_dest_col;
        next_dest_col += 1;
        out.new_columns
            .push((dest_col, sheet.cols.size(src_col), src_col));

        let min_row = col_targets[0].row;
        let mut col_has_header = false;
        let mut header_consumed_row: Option<u32> = None;

        // 情况 1：选区紧上方（如用户选中 A2:A20，A1 为表头）有可见文本标题，直接在同行补写新表头。
        if min_row > 0 {
            let above_row = min_row - 1;
            if !sheet.hidden_rows.contains(&above_row)
                && !sheet.hidden_rows_user.contains(&above_row)
                && let Value::Text(hdr) = sheet.value(above_row, src_col)
            {
                let hdr_trimmed = hdr.trim();
                if !hdr_trimmed.is_empty() {
                    let header_text = format!("{hdr_trimmed} ({label})");
                    validate_cell_utf16(&header_text)?;
                    out.writes.push(AdjacentColumnWrite {
                        row: above_row,
                        col: dest_col,
                        text: header_text,
                        style_id: sheet.style_of(above_row, src_col),
                    });
                    out.header_cells += 1;
                    col_has_header = true;
                }
            }
        }

        // 情况 2：选区本身包含表头行（如用户选中 A1:A20 且 A1 被识别为表头）。
        if !col_has_header
            && col_targets.len() >= 2
            && row_looks_like_table_header(sheet, styles, min_row, src_col)
        {
            let orig = plan.unique_texts[col_targets[0].unique_idx].trim();
            if !orig.is_empty() {
                let header_text = format!("{orig} ({label})");
                validate_cell_utf16(&header_text)?;
                out.writes.push(AdjacentColumnWrite {
                    row: min_row,
                    col: dest_col,
                    text: header_text,
                    style_id: sheet.style_of(min_row, src_col),
                });
                out.header_cells += 1;
                header_consumed_row = Some(min_row);
            }
        }

        for target in col_targets {
            if header_consumed_row == Some(target.row) {
                continue;
            }
            let Some(translated) = usable(translations, target.unique_idx) else {
                continue;
            };
            validate_cell_utf16(translated)?;
            out.writes.push(AdjacentColumnWrite {
                row: target.row,
                col: dest_col,
                text: translated.to_owned(),
                style_id: sheet.style_of(target.row, src_col),
            });
            out.translated_cells += 1;
        }
    }

    Ok(out)
}

/// 新工作表模式的输出产物。
#[derive(Clone, Debug)]
pub struct TranslatedSheetOutput {
    pub sheet: Sheet,
    pub styles: StyleTable,
    pub translated_cells: usize,
    pub untranslated_cells: usize,
}

/// 生成独立译文新工作表（支持「保留原表布局的译文副本」与「三列双语对照表」两种样式）。
pub fn build_translated_sheet(
    wb: &Workbook,
    sheet_idx: usize,
    plan: &TranslateCollectPlan,
    translations: &[Option<String>],
    style: NewSheetStyle,
    target_label: &str,
) -> Result<TranslatedSheetOutput> {
    let src = wb
        .sheets
        .get(sheet_idx)
        .ok_or_else(|| anyhow!("源工作表已被删除"))?;
    ensure!(
        translations.len() == plan.unique_texts.len(),
        "译文数量与待翻译文本数不匹配"
    );
    let label = if target_label.trim().is_empty() {
        "译文"
    } else {
        target_label.trim()
    };

    let mut taken: HashSet<String> = wb
        .sheets
        .iter()
        .map(|s| s.name.to_lowercase())
        .collect();
    let mut styles = wb.styles.clone();
    let mut translated_cells = 0usize;
    let mut untranslated_cells = 0usize;

    let sheet = match style {
        NewSheetStyle::TranslatedCopy => {
            let mut copy = src.clone();
            let orig_name = copy.name.clone();
            let desired = format!("{orig_name} ({label})");
            copy.name = unique_sheet_name(&desired, &mut taken);
            copy.hidden = false;
            copy.very_hidden = false;
            copy.source_part = None;
            copy.audit_sheet_idx = None;
            copy.biff8_imports = None;
            copy.biff8_origin = None;
            copy.protection = None;
            copy.protected_ranges.clear();
            crate::sheet_ops::prepare_cloned_sheet_objects(wb, &mut copy, &orig_name);

            for target in &plan.targets {
                let Some(translated) = usable(translations, target.unique_idx) else {
                    untranslated_cells += 1;
                    continue;
                };
                validate_cell_utf16(translated)?;
                copy.set(
                    target.row,
                    target.col,
                    Cell {
                        value: Value::text(translated),
                        formula: None,
                    },
                );
                if copy.rich.remove(&(target.row, target.col)).is_some() {
                    copy.rich_dirty = true;
                }
                translated_cells += 1;
            }
            copy
        }
        NewSheetStyle::BilingualTable => {
            let desired = format!("{}_双语", src.name);
            let mut out = Sheet::new_blank(unique_sheet_name(&desired, &mut taken));
            let mut hdr_style = CellStyle::default();
            hdr_style.bold = true;
            hdr_style.fill = Some([238, 244, 252]);
            hdr_style.border[BorderSide::Bottom.idx()] = Border {
                style: 1,
                color: [180, 196, 220],
            };
            let hdr_sid = styles.intern(hdr_style);

            let mut wrap_style = CellStyle::default();
            wrap_style.wrap = true;
            let wrap_sid = styles.intern(wrap_style);

            out.set(0, 0, text_cell("单元格位置"));
            out.set(0, 1, text_cell("原文"));
            out.set(0, 2, text_cell(format!("译文 ({label})")));
            for col in 0..3 {
                out.set_style(0, col, hdr_sid);
            }
            out.cols.set(0, 108.0_f32);
            out.cols.set(1, 260.0_f32);
            out.cols.set(2, 260.0_f32);
            out.layout_dirty = true;

            for (idx, target) in plan.targets.iter().enumerate() {
                let dst_row = idx as u32 + 1;
                ensure!(
                    dst_row < crate::sync::MAX_ROWS,
                    "双语对照表行数超出单张工作表上限"
                );
                out.set(dst_row, 0, text_cell(cell_name(target.row, target.col)));
                out.set(dst_row, 1, text_cell(&plan.unique_texts[target.unique_idx]));
                out.set_style(dst_row, 1, wrap_sid);
                if let Some(translated) = usable(translations, target.unique_idx) {
                    validate_cell_utf16(translated)?;
                    out.set(dst_row, 2, text_cell(translated));
                    out.set_style(dst_row, 2, wrap_sid);
                    translated_cells += 1;
                } else {
                    untranslated_cells += 1;
                }
            }
            out
        }
    };

    ensure!(translated_cells > 0, "没有可写入的已翻译单元格");
    Ok(TranslatedSheetOutput {
        sheet,
        styles,
        translated_cells,
        untranslated_cells,
    })
}

#[cfg(test)]
mod m5p1;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_and_symbol_classifier_preserves_natural_words_and_skips_codes() {
        for code in [
            "E001",
            "SKU-123",
            "INV_2026_0089",
            "A1",
            "v2.13.1",
            "PO#8821",
            "---",
            "123-456",
            "¥1,234.56",
            "https://example.com/report",
            "finance@corp.com",
            r"C:\Users\Admin\data.xlsx",
            "/var/log/app.log",
            "Q1",
        ] {
            assert!(
                looks_like_code_or_symbol(code),
                "expected code/symbol to be skipped: {code:?}"
            );
        }

        for natural in [
            "财务部",
            "第1季度营收",
            "部门01",
            "TOTAL",
            "Revenue",
            "Sales Department",
            "Q1 Revenue Report",
            "Revenue2026",
            "営業部",
            "재무팀",
        ] {
            assert!(
                !looks_like_code_or_symbol(natural),
                "expected natural text to be translated: {natural:?}"
            );
        }
    }

    #[test]
    fn collect_skips_formulas_spills_numbers_dates_errors_hidden_codes_and_rich_text() {
        let mut wb = Workbook::new_blank();
        let mut date_style = wb.styles.get(0).clone();
        date_style.format = "yyyy-mm-dd".into();
        let date_sid = wb.styles.intern(date_style);

        let sh = &mut wb.sheets[0];
        sh.set(0, 0, text_cell("财务部"));
        sh.set(1, 0, text_cell("财务部")); // duplicate -> deduplicated!
        sh.set(2, 0, text_cell("研发部"));
        sh.set(3, 0, Cell { value: Value::Number(123.45), formula: None });
        sh.set(4, 0, Cell { value: Value::Number(46000.0), formula: None });
        sh.set_style(4, 0, date_sid);
        sh.set(5, 0, Cell { value: Value::Bool(true), formula: None });
        sh.set(6, 0, Cell { value: Value::Error(crate::formula::ErrKind::Div0), formula: None });
        sh.set(7, 0, Cell { value: Value::text("汇总"), formula: Some("=A1&A3".into()) });
        sh.set(8, 0, text_cell("SKU-123"));
        sh.set(9, 0, text_cell("隐藏行文字"));
        sh.hidden_rows.insert(9);
        sh.set(10, 0, text_cell("富文本内容"));
        sh.rich
            .insert((10, 0), vec![crate::richtext::RichRun::plain("富文本内容")]);
        sh.set(11, 0, Cell { value: Value::Empty, formula: Some("=SEQUENCE(2)&\"项\"".into()) });
        crate::formula::recalc_all_force(&mut wb);
        assert!(wb.sheets[0].spilled.contains(&CellRef::new(12, 0)));

        // Whole-column selection safely clamped to used_bounds().
        let rects = [(0, 0, crate::sync::MAX_ROWS - 1, 0)];
        let plan = collect_translation_plan(
            &wb.sheets[0],
            &wb.styles,
            &rects,
            &TranslateOptions::default(),
            &|| false,
        )
        .unwrap();

        assert_eq!(plan.cell_count(), 3);
        assert_eq!(plan.unique_texts, vec!["财务部", "研发部"]);
        assert_eq!(plan.unique_counts, vec![2, 1]);
        assert_eq!(plan.unique_first_cell, vec![(0, 0), (2, 0)]);
        assert_eq!(plan.skipped.formulas, 2);
        assert_eq!(plan.skipped.spilled, 1);
        assert_eq!(plan.skipped.numbers, 1);
        assert_eq!(plan.skipped.dates, 1);
        assert_eq!(plan.skipped.bools_and_errors, 2);
        assert_eq!(plan.skipped.codes, 1);
        assert_eq!(plan.skipped.hidden_rows, 1);
        assert_eq!(plan.skipped.rich_text, 1);

        // When skip_codes=false and skip_rich_text=false (e.g. AdjacentRightColumn), both are included.
        let opts = TranslateOptions {
            skip_codes: false,
            skip_rich_text: false,
            ..Default::default()
        };
        let plan_all =
            collect_translation_plan(&wb.sheets[0], &wb.styles, &rects, &opts, &|| false).unwrap();
        assert_eq!(plan_all.cell_count(), 5);
        assert_eq!(
            plan_all.unique_texts,
            vec!["财务部", "研发部", "SKU-123", "富文本内容"]
        );
        assert_eq!(plan_all.skipped.codes, 0);
        assert_eq!(plan_all.skipped.rich_text, 0);
    }

    #[test]
    fn deduplication_and_batching_respect_item_and_char_bounds() {
        let mut texts = Vec::new();
        for i in 0..85 {
            texts.push(format!("条目-{i:03}"));
        }
        let by_items = build_batches(&texts, 40, 4_000);
        assert_eq!(by_items.len(), 3);
        assert_eq!(by_items[0].unique_indices.len(), 40);
        assert_eq!(by_items[1].unique_indices.len(), 40);
        assert_eq!(by_items[2].unique_indices.len(), 5);

        let long_texts = vec!["甲".repeat(2_500), "乙".repeat(2_500), "丙".repeat(5_000)];
        let by_chars = build_batches(&long_texts, 40, 4_000);
        assert_eq!(by_chars.len(), 3, "oversized single text stays in its own batch");
        assert_eq!(by_chars[0].unique_indices, vec![0]);
        assert_eq!(by_chars[1].unique_indices, vec![1]);
        assert_eq!(by_chars[2].unique_indices, vec![2]);
    }

    #[test]
    fn batch_response_parser_handles_think_blocks_fences_missing_ids_and_preambles() {
        let raw = "<think>先判断财务术语：财务部 -> Finance Department</think>\n\
                   Here is the JSON:\n\
                   ```json\n\
                   {\"0\": \"Finance Department\", \"2\": \"R&D\", \"99\": \"extra\"}\n\
                   ```";
        let res = parse_batch_response(raw, 3).unwrap();
        assert_eq!(
            res.translations,
            vec![
                Some("Finance Department".to_owned()),
                None,
                Some("R&D".to_owned()),
            ]
        );
        assert_eq!(res.missing_indices, vec![1]);
        assert_eq!(res.extra_keys, 1);

        // Nested object fallback
        let nested = r#"{"translations": {"0": "Hello", "1": "World"}}"#;
        let res2 = parse_batch_response(nested, 2).unwrap();
        assert_eq!(res2.missing_indices, Vec::<usize>::new());
        assert_eq!(
            res2.translations,
            vec![Some("Hello".to_owned()), Some("World".to_owned())]
        );

        // Array fallback with exact count
        let arr = r#"["A", "B"]"#;
        let res3 = parse_batch_response(arr, 2).unwrap();
        assert_eq!(res3.translations, vec![Some("A".into()), Some("B".into())]);

        // Unclosed <think> fails cleanly
        assert!(parse_batch_response("<think>still thinking...", 1).is_err());
        // Completely missing keys fails cleanly
        assert!(parse_batch_response(r#"{"foo": "bar"}"#, 2).is_err());
    }

    #[test]
    fn all_three_output_modes_and_stale_checks_work_cleanly() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "预算表".into();
        let mut bold_hdr = CellStyle::default();
        bold_hdr.bold = true;
        let hdr_sid = wb.styles.intern(bold_hdr);

        {
            let sh = &mut wb.sheets[0];
            sh.cols.set(0, 128.0_f32);
            sh.set(0, 0, text_cell("部门"));
            sh.set_style(0, 0, hdr_sid);
            sh.set(0, 1, text_cell("金额"));
            sh.set_style(0, 1, hdr_sid);
            sh.set(1, 0, text_cell("财务部"));
            sh.set(1, 1, Cell { value: Value::Number(500.0), formula: None });
            sh.set(2, 0, text_cell("研发部"));
            sh.set(2, 1, Cell { value: Value::Number(800.0), formula: None });
            sh.set(3, 0, text_cell("财务部"));
            sh.set(3, 1, Cell { value: Value::Number(1300.0), formula: Some("=SUM(B2:B3)".into()) });
        }

        let stamp = SheetTranslateStamp::capture(&wb.sheets[0]);
        assert!(check_not_stale(stamp, &wb.sheets[0]).is_ok());

        let plan = collect_translation_plan(
            &wb.sheets[0],
            &wb.styles,
            &[(1, 0, 3, 0)],
            &TranslateOptions::default(),
            &|| false,
        )
        .unwrap();
        assert_eq!(plan.unique_texts, vec!["财务部", "研发部"]);
        let translations = vec![Some("Finance".to_owned()), Some("R&D".to_owned())];

        // 1. InPlace
        let inplace = build_in_place_writes(&plan, &translations).unwrap();
        assert_eq!(inplace.translated_cells, 3);
        assert_eq!(inplace.writes.len(), 3);
        assert_eq!(
            inplace.writes[0].cell.as_ref().unwrap().value,
            Value::text("Finance")
        );

        // 2. AdjacentRightColumn (picks header from row 0 directly above selection A2:A4!)
        let adj =
            build_adjacent_column_plan(&wb.sheets[0], &wb.styles, &plan, &translations, "English")
                .unwrap();
        assert_eq!(adj.new_columns, vec![(2, 128.0_f32, 0)]);
        assert_eq!(adj.header_cells, 1);
        assert_eq!(adj.translated_cells, 3);
        assert_eq!(adj.writes[0].row, 0);
        assert_eq!(adj.writes[0].col, 2);
        assert_eq!(adj.writes[0].text, "部门 (English)");
        assert_eq!(adj.writes[0].style_id, hdr_sid);
        assert_eq!(adj.writes[1].row, 1);
        assert_eq!(adj.writes[1].text, "Finance");

        // 3a. NewBilingualSheet (TranslatedCopy preserves formulas, numbers, widths!)
        let copy_out = build_translated_sheet(
            &wb,
            0,
            &plan,
            &translations,
            NewSheetStyle::TranslatedCopy,
            "English",
        )
        .unwrap();
        assert_eq!(copy_out.sheet.name, "预算表 (English)");
        assert_eq!(copy_out.sheet.value(1, 0), Value::text("Finance"));
        assert_eq!(copy_out.sheet.value(2, 0), Value::text("R&D"));
        assert_eq!(copy_out.sheet.value(3, 0), Value::text("Finance"));
        assert_eq!(copy_out.sheet.value(1, 1), Value::Number(500.0));
        assert_eq!(copy_out.sheet.formula_of(3, 1), Some("=SUM(B2:B3)"));
        assert!((copy_out.sheet.cols.size(0) - 128.0_f32).abs() < 0.01_f32);

        // 3b. NewBilingualSheet (BilingualTable 3-column sheet)
        let table_out = build_translated_sheet(
            &wb,
            0,
            &plan,
            &translations,
            NewSheetStyle::BilingualTable,
            "English",
        )
        .unwrap();
        assert_eq!(table_out.sheet.name, "预算表_双语");
        assert_eq!(table_out.sheet.value(0, 0), Value::text("单元格位置"));
        assert_eq!(table_out.sheet.value(1, 0), Value::text("A2"));
        assert_eq!(table_out.sheet.value(1, 1), Value::text("财务部"));
        assert_eq!(table_out.sheet.value(1, 2), Value::text("Finance"));

        // Stale check fails immediately after cell mutation.
        wb.sheets[0].set(1, 0, text_cell("已修改"));
        assert!(check_not_stale(stamp, &wb.sheets[0]).is_err());

        // Multi-column AdjacentRightColumn gives every source column its own header & matched width.
        let mut wb2 = Workbook::new_blank();
        let mut hdr_style = CellStyle::default();
        hdr_style.bold = true;
        let bold_sid = wb2.styles.intern(hdr_style);
        {
            let sh = &mut wb2.sheets[0];
            sh.cols.set(0, 110.0_f32);
            sh.cols.set(1, 145.0_f32);
            sh.set(0, 0, text_cell("部门"));
            sh.set_style(0, 0, bold_sid);
            sh.set(0, 1, text_cell("备注"));
            sh.set_style(0, 1, bold_sid);
            sh.set(1, 0, text_cell("财务部"));
            sh.set(1, 1, text_cell("总部"));
            sh.set(2, 0, text_cell("研发部"));
            sh.set(2, 1, text_cell("分部"));
        }
        let multi_plan = collect_translation_plan(
            &wb2.sheets[0],
            &wb2.styles,
            &[(0, 0, 2, 1)],
            &TranslateOptions::default(),
            &|| false,
        )
        .unwrap();
        let multi_tr: Vec<Option<String>> = multi_plan
            .unique_texts
            .iter()
            .map(|s| Some(format!("EN:{s}")))
            .collect();
        let multi_adj = build_adjacent_column_plan(
            &wb2.sheets[0],
            &wb2.styles,
            &multi_plan,
            &multi_tr,
            "English",
        )
        .unwrap();
        assert_eq!(multi_adj.header_cells, 2);
        assert_eq!(multi_adj.new_columns, vec![(2, 110.0_f32, 0), (3, 145.0_f32, 1)]);
        assert!(multi_adj.writes.iter().any(|w| w.row == 0 && w.col == 2 && w.text == "部门 (English)"));
        assert!(multi_adj.writes.iter().any(|w| w.row == 0 && w.col == 3 && w.text == "备注 (English)"));
    }

    #[test]
    fn language_spec_swap_and_custom_target_validation() {
        let mut spec = LanguageSpec::default();
        assert_eq!(spec.source, LangPreset::Auto);
        assert_eq!(spec.target, LangPreset::En);
        spec.swap();
        assert_eq!(spec.source, LangPreset::En);
        assert_eq!(spec.target, LangPreset::ZhHans);
        spec.swap();
        assert_eq!(spec.source, LangPreset::ZhHans);
        assert_eq!(spec.target, LangPreset::En);

        spec.target = LangPreset::Custom;
        spec.custom_target = "   ".into();
        assert!(build_system_prompt(&spec, "").is_err());
        spec.custom_target = "Portuguese".into();
        let prompt = build_system_prompt(&spec, "财务口径准确").unwrap();
        assert!(prompt.contains("Portuguese"));
        assert!(prompt.contains("财务口径准确"));
    }
}
