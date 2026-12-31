use super::*;
use sheetcore::{
    model::Sheet,
    sort_filter::{ColMergeIndex, Criterion, Filter, FilterColumn},
};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[inline]
fn is_invisible_char(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '\u{200B}'
                | '\u{200C}'
                | '\u{200D}'
                | '\u{2060}'
                | '\u{FEFF}'
                | '\u{00AD}'
        )
}

#[inline]
fn is_invisible_only(s: &str) -> bool {
    s.chars().all(is_invisible_char)
}

/// 为空白或纯空白字符（如 `" "`、`"  "`、`"\u{3000}"`、`"\u{00A0}"`）生成清晰可见的展示标签，
/// 避免筛选项出现“复选框后什么都不显示”的问题；若格式化文本本身为空白但原始值非空则回退原始值。
fn choice_display_label<'a>(raw: &'a str, formatted: Option<&'a str>) -> Cow<'a, str> {
    let disp = formatted
        .filter(|s| !is_invisible_only(s))
        .unwrap_or(raw);
    if disp.is_empty() {
        return Cow::Borrowed("（空白）");
    }
    if !is_invisible_only(disp) {
        return Cow::Borrowed(disp);
    }
    let count = disp.chars().count();
    if disp.chars().all(|c| c == ' ') {
        if count == 1 {
            Cow::Borrowed("（空格）")
        } else {
            Cow::Owned(format!("（{count}个空格）"))
        }
    } else if disp.chars().all(|c| c == '\u{3000}') {
        if count == 1 {
            Cow::Borrowed("（全角空格）")
        } else {
            Cow::Owned(format!("（{count}个全角空格）"))
        }
    } else if count == 1 {
        Cow::Borrowed("（空白字符）")
    } else {
        Cow::Owned(format!("（空白字符×{count}）"))
    }
}

#[inline]
fn fold_search_into(text: &str, out: &mut String) {
    for ch in text.chars().flat_map(char::to_lowercase) {
        out.push(if ch == '\u{03C2}' { '\u{03C3}' } else { ch });
    }
}

#[inline]
fn fold_search_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    fold_search_into(text, &mut out);
    out
}

#[inline]
fn ascii_contains_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let n = needle_lower.len();
    if n == 0 {
        return true;
    }
    if haystack.len() < n {
        return false;
    }
    let first = needle_lower[0];
    let last_pos = haystack.len() - n;
    for i in 0..=last_pos {
        if haystack[i].to_ascii_lowercase() == first {
            let mut ok = true;
            for j in 1..n {
                if haystack[i + j].to_ascii_lowercase() != needle_lower[j] {
                    ok = false;
                    break;
                }
            }
            if ok {
                return true;
            }
        }
    }
    false
}

#[derive(Default)]
pub(super) struct Choices {
    pub(super) items: Vec<(String, bool)>,
    /// 与 `items` 一一对应的格式化展示文本（空表示直接使用 `items[i].0`）
    pub(super) labels: Vec<String>,
    /// 与 `items` 一一对应的本列同类项行数计数
    pub(super) counts: Vec<u32>,
    /// 本列（经其他列级联后）全部候选行的总计数
    pub(super) total_rows: u64,
    /// 当前搜索可见候选项对应的总行数
    pub(super) shown_rows: u64,
    /// 当前已勾选候选项对应的总行数
    pub(super) checked_rows_total: u64,
    /// 当前搜索可见候选项中、在基础勾选态下已勾选的行数（与 `checked` 同步维护，使 `preview_apply_rows` 保持 O(1)）
    checked_rows_in_shown: u64,
    /// 非 ASCII 项的小写紧凑拼接池；纯 ASCII 项记 `(u32::MAX, 0)` 直接零分配字节匹配，
    /// 百万唯一单号/数字列节省 ~32MB 独立 `String` 分配。
    folded_arena: String,
    folded_spans: Vec<(u32, u32)>,
    /// 格式化展示文本 `labels` 的预折小写索引（与 `folded_arena` 共用内存池）：
    /// `(u32::MAX, 0)` 表示无独立展示文本；`(u32::MAX - 1, 0)` 表示纯 ASCII 零分配匹配。
    label_folded_spans: Vec<(u32, u32)>,
    /// 搜索词非空时的可见下标表；`all_shown == true` 时第 `k` 项即下标 `k`（省 8MB 恒等表）。
    shown: Vec<usize>,
    all_shown: bool,
    /// 点击「(全选)」时的 O(1) 全局基线覆盖，配合稀疏 `toggled` 反转下标集合实现零字符串克隆。
    default_override: Option<bool>,
    toggled: HashSet<usize>,
    bulk_draft: Option<BulkDraft>,
    checked: usize,
    pub(super) checked_total: usize,
    query: String,
    pub(super) numeric: bool,
    pub(super) wake: Option<egui::Context>,
    /// 搜索非空时的「将当前所选内容添加到筛选器」选项（默认 false）
    pub(super) add_search_to_selection: bool,
    /// 搜索模式中用户在当前搜索结果里主动取消勾选的原始下标集合（搜索词改变时清空，默认全选搜索结果）
    search_unchecked: HashSet<usize>,
    /// `search_unchecked` 对应行数的增量汇总（O(1) `search_checked_rows`）
    search_unchecked_rows: u64,
    /// 当前是否处于非空搜索结果模式
    search_active: bool,
    /// 日期层级筛选：是否勾选「(空白)」
    pub(super) date_include_blanks: bool,
    /// 日期层级筛选搜索模式：上次去空白小写搜索词
    pub(super) date_search_query: String,
    /// 日期层级筛选搜索模式：用户在搜索结果中取消勾选的日期集合
    pub(super) date_search_unchecked: HashSet<(i32, u32, u32)>,
    /// 日期层级筛选搜索模式：用户在搜索结果中取消勾选「(空白)」
    pub(super) date_search_blank_unchecked: bool,
    /// 日期层级虚拟化树缓存（仅在元数据/搜索词/展开态/勾选态变更时重建）
    pub(super) date_tree: AutoFilterDateTreeCache,
    /// 筛选弹窗当前宽度（<= 0.0 表示使用默认宽度）
    pub(super) popup_width: f32,
    /// 筛选弹窗列表区域自定义高度（拖拽下边/右下角缩放时更新）
    pub(super) popup_list_height: Option<f32>,
}

// A source refresh can change which spelling represents a checkbox group.
fn draft_choice(changes: &HashMap<String, bool>, raw: &str) -> Option<bool> {
    if changes.is_empty() {
        return None;
    }
    changes.get(raw).or_else(|| changes.get(&raw.to_lowercase())).copied()
}

impl Choices {
    pub(super) fn preserve_ui_state(&mut self, prev: &Self) {
        if prev.search_active && !prev.search_unchecked.is_empty() {
            // A refreshed list may reorder groups and choose a different representative spelling.
            self.sync_search(&prev.query);
            let exclusions: HashSet<_> = prev.search_unchecked.iter()
                .map(|&idx| prev.items[idx].0.to_lowercase())
                .collect();
            for &idx in &self.shown {
                let key = &self.items[idx].0;
                if exclusions.contains(key) || exclusions.contains(&key.to_lowercase()) {
                    self.search_unchecked.insert(idx);
                    self.search_unchecked_rows += u64::from(self.item_count(idx));
                }
            }
        }
        self.add_search_to_selection = prev.add_search_to_selection;
        self.date_include_blanks = prev.date_include_blanks;
        self.date_search_query = prev.date_search_query.clone();
        self.date_search_unchecked = prev.date_search_unchecked.clone();
        self.date_search_blank_unchecked = prev.date_search_blank_unchecked;
        self.popup_width = prev.popup_width;
        self.popup_list_height = prev.popup_list_height;
        if self.wake.is_none() {
            self.wake = prev.wake.clone();
        }
    }

    #[inline]
    pub(super) fn item_checked(&self, idx: usize) -> bool {
        let base = self.default_override.unwrap_or(self.items[idx].1);
        base ^ self.toggled.contains(&idx)
    }

    #[inline]
    pub(super) fn item_count(&self, idx: usize) -> u32 {
        self.counts.get(idx).copied().unwrap_or(0)
    }

    #[inline]
    pub(super) fn shown_len(&self) -> usize {
        if self.all_shown {
            self.items.len()
        } else {
            self.shown.len()
        }
    }

    #[inline]
    pub(super) fn is_search_active(&self) -> bool {
        self.search_active
    }

    #[inline]
    pub(super) fn search_checked_count(&self) -> usize {
        if self.search_active {
            self.shown.len().saturating_sub(self.search_unchecked.len())
        } else {
            self.checked_total
        }
    }

    #[inline]
    pub(super) fn search_checked_rows(&self) -> u64 {
        if !self.search_active {
            return self.checked_rows_total;
        }
        self.shown_rows.saturating_sub(self.search_unchecked_rows)
    }

    /// 预览点击「确定」后将保留的总行数（O(1)）
    #[inline]
    pub(super) fn preview_apply_rows(&self) -> u64 {
        if !self.search_active {
            self.checked_rows_total
        } else if !self.add_search_to_selection {
            self.search_checked_rows()
        } else {
            self.checked_rows_total
                .saturating_sub(self.checked_rows_in_shown)
                + self.search_checked_rows()
        }
    }

    /// 预览点击「确定」后将保留的唯一值数量（O(1)）
    #[inline]
    pub(super) fn preview_apply_count(&self) -> usize {
        if !self.search_active {
            self.checked_total
        } else if !self.add_search_to_selection {
            self.shown.len().saturating_sub(self.search_unchecked.len())
        } else {
            self.checked_total.saturating_sub(self.checked)
                + self.shown.len().saturating_sub(self.search_unchecked.len())
        }
    }

    /// 同步搜索框输入（自动忽略首尾空白）：
    /// - 搜索词从空变非空或变化时，重置 `search_unchecked` 使所有匹配搜索结果默认勾选（对齐 Excel/WPS）；
    /// - 搜索词清空时退出搜索模式并保留原始勾选状态不变。
    pub(super) fn sync_search(&mut self, search: &str) {
        let trimmed = search.trim();
        if trimmed.is_empty() {
            if !self.all_shown || !self.query.is_empty() || self.search_active {
                self.search("");
                self.search_unchecked.clear();
                self.search_unchecked_rows = 0;
                self.search_active = false;
                self.add_search_to_selection = false;
            }
            return;
        }
        if !self.search_active || self.query != trimmed {
            self.search(trimmed);
            self.search_unchecked.clear();
            self.search_unchecked_rows = 0;
            self.search_active = true;
        }
    }

    #[inline]
    fn shown_index(&self, pos: usize) -> usize {
        if self.all_shown {
            pos
        } else {
            self.shown[pos]
        }
    }

    #[inline]
    fn matches_folded(&self, idx: usize, q_lower: &str, q_ascii: bool) -> bool {
        let (off, len) = self.folded_spans[idx];
        let raw_hit = if off == u32::MAX {
            if q_ascii {
                ascii_contains_ci(self.items[idx].0.as_bytes(), q_lower.as_bytes())
            } else {
                false
            }
        } else {
            let s = &self.folded_arena[off as usize..(off + len) as usize];
            s.contains(q_lower)
        };
        if raw_hit {
            return true;
        }
        if let Some(&(loff, llen)) = self.label_folded_spans.get(idx) {
            if loff == u32::MAX - 1 {
                if q_ascii && let Some(lbl) = self.labels.get(idx) {
                    if ascii_contains_ci(lbl.as_bytes(), q_lower.as_bytes()) {
                        return true;
                    }
                }
            } else if loff != u32::MAX {
                let s = &self.folded_arena[loff as usize..(loff + llen) as usize];
                if s.contains(q_lower) {
                    return true;
                }
            }
        } else if let Some(lbl) = self.labels.get(idx) {
            if !lbl.is_empty() && lbl != &self.items[idx].0 {
                if q_ascii && lbl.is_ascii() {
                    if ascii_contains_ci(lbl.as_bytes(), q_lower.as_bytes()) {
                        return true;
                    }
                } else if fold_search_string(lbl).contains(q_lower) {
                    return true;
                }
            }
        }
        let raw = &self.items[idx].0;
        if raw.is_empty()
            || (raw.as_bytes().first().is_some_and(|&b| b <= b' ' || b >= 0x80)
                && is_invisible_only(raw))
        {
            let placeholder = choice_display_label(raw, self.labels.get(idx).map(String::as_str));
            if placeholder.contains(q_lower) {
                return true;
            }
        }
        false
    }

    /// 消费选项表生成最终放行集合（移动已有 `String` 所有权，零克隆）。
    pub(super) fn into_allowed_set(self) -> HashSet<String> {
        let default_override = self.default_override;
        let toggled = self.toggled;
        let mut out = HashSet::with_capacity(self.checked_total);
        for (i, (v, base)) in self.items.into_iter().enumerate() {
            let on = default_override.unwrap_or(base) ^ toggled.contains(&i);
            if on {
                out.insert(v);
            }
        }
        out
    }

    /// 消费选项表按 Excel/WPS 语义生成最终 `(放行集合, 是否全选, 保留项数)`：
    /// - 搜索词为空：保持原全量列表行为；
    /// - 搜索词非空且 `!add_search_to_selection`：仅保留当前可见搜索结果中被勾选的项（排除所有未匹配项）；
    /// - 搜索词非空且 `add_search_to_selection`：将搜索结果中已勾选项与搜索外原本已勾选项求并集。
    pub(super) fn into_allowed_set_for_apply(
        mut self,
        search: &str,
    ) -> (HashSet<String>, bool, usize) {
        self.sync_search(search);
        let total = self.items.len();
        if !self.search_active {
            let count = self.checked_total;
            let all_on = count == total;
            let set = if all_on {
                HashSet::new()
            } else {
                self.into_allowed_set()
            };
            return (set, all_on, count);
        }
        if !self.add_search_to_selection {
            let count = self.shown.len().saturating_sub(self.search_unchecked.len());
            let all_on = count == total;
            if all_on {
                return (HashSet::new(), true, count);
            }
            let mut out = HashSet::with_capacity(count);
            for &idx in &self.shown {
                if !self.search_unchecked.contains(&idx) {
                    out.insert(std::mem::take(&mut self.items[idx].0));
                }
            }
            return (out, false, count);
        }
        let mut in_shown = vec![false; total];
        for &idx in &self.shown {
            in_shown[idx] = true;
        }
        let default_override = self.default_override;
        let toggled = self.toggled;
        let search_unchecked = self.search_unchecked;
        let expected = self.checked_total.saturating_sub(self.checked)
            + self.shown.len().saturating_sub(search_unchecked.len());
        if expected == total {
            return (HashSet::new(), true, expected);
        }
        let mut out = HashSet::with_capacity(expected);
        for (i, (v, base)) in self.items.into_iter().enumerate() {
            let keep = if in_shown[i] {
                !search_unchecked.contains(&i)
            } else {
                default_override.unwrap_or(base) ^ toggled.contains(&i)
            };
            if keep {
                out.insert(v);
            }
        }
        let count = out.len();
        (out, count == total, count)
    }

    /// O(1) 消费选项表并生成「仅筛选此项」的 `(放行集合, 是否全选, 保留项数)`，
    /// 忽略搜索未勾选集合与「添加到筛选器」选项，确保严格仅保留目标项。
    pub(super) fn into_only_item_for_apply(mut self, idx: usize) -> (HashSet<String>, bool, usize) {
        let total = self.items.len();
        if idx >= total {
            return (HashSet::new(), true, total);
        }
        if total == 1 {
            return (HashSet::new(), true, 1);
        }
        let mut out = HashSet::with_capacity(1);
        out.insert(std::mem::take(&mut self.items[idx].0));
        (out, false, 1)
    }

    fn prepare(
        column: FilterColumn,
        allows: Option<&HashSet<String>>,
        changes: &HashMap<String, bool>,
        bulk_draft: Option<BulkDraft>,
        cancel: &AtomicBool,
    ) -> Option<Self> {
        let (values, numeric) = column.choices_with_counts_while(|| !cancel.load(Ordering::Relaxed))?;
        let mut list = Self {
            numeric,
            items: Vec::with_capacity(values.len()),
            counts: Vec::with_capacity(values.len()),
            folded_spans: Vec::with_capacity(values.len()),
            all_shown: true,
            bulk_draft,
            ..Self::default()
        };
        let allows_matcher = allows.map(sheetcore::sort_filter::AllowsMatcher::new);
        for (i, (value, cnt)) in values.into_iter().enumerate() {
            if i % 256 == 0 && cancel.load(Ordering::Relaxed) {
                return None;
            }
            let initial = || allows_matcher.as_ref().is_none_or(|m| m.matches_str(&value));
            let checked = draft_choice(changes, &value).unwrap_or_else(||
                bulk_draft.map_or_else(initial, |draft| draft.checked(cnt, initial))
            );
            list.checked += usize::from(checked);
            let cnt64 = u64::from(cnt);
            list.total_rows += cnt64;
            if checked {
                list.checked_rows_total += cnt64;
            }
            if value.is_ascii() {
                list.folded_spans.push((u32::MAX, 0));
            } else {
                let start = list.folded_arena.len() as u32;
                fold_search_into(&value, &mut list.folded_arena);
                let len = list.folded_arena.len() as u32 - start;
                list.folded_spans.push((start, len));
            }
            list.counts.push(cnt);
            list.items.push((value, checked));
        }
        list.shown_rows = list.total_rows;
        list.checked_total = list.checked;
        list.checked_rows_in_shown = list.checked_rows_total;
        Some(list)
    }

    fn prepare_styled(
        column: FilterColumn,
        styles: &sheetcore::style::StyleTable,
        sys: sheetcore::model::DateSystem,
        allows: Option<&HashSet<String>>,
        changes: &HashMap<String, bool>,
        bulk_draft: Option<BulkDraft>,
        cancel: &AtomicBool,
    ) -> Option<Self> {
        let allows = allows.map(|set| column.current_keys(styles, sys, set));
        let (values, numeric) = column.choices_with_counts_styled_while(styles, sys, || {
            !cancel.load(Ordering::Relaxed)
        })?;
        let mut list = Self {
            numeric,
            items: Vec::with_capacity(values.len()),
            labels: Vec::with_capacity(values.len()),
            counts: Vec::with_capacity(values.len()),
            folded_spans: Vec::with_capacity(values.len()),
            label_folded_spans: Vec::with_capacity(values.len()),
            all_shown: true,
            bulk_draft,
            ..Self::default()
        };
        let allows_matcher = allows.as_deref().map(sheetcore::sort_filter::AllowsMatcher::new);
        for (i, (raw, lbl, cnt)) in values.into_iter().enumerate() {
            if i % 256 == 0 && cancel.load(Ordering::Relaxed) {
                return None;
            }
            let initial = || allows_matcher.as_ref().is_none_or(|m| m.matches_str(&raw));
            let checked = draft_choice(changes, &raw).unwrap_or_else(|| {
                bulk_draft.map_or_else(initial, |draft| draft.checked(cnt, initial))
            });
            list.checked += usize::from(checked);
            let cnt64 = u64::from(cnt);
            list.total_rows += cnt64;
            if checked {
                list.checked_rows_total += cnt64;
            }
            if raw.is_ascii() {
                list.folded_spans.push((u32::MAX, 0));
            } else {
                let start = list.folded_arena.len() as u32;
                fold_search_into(&raw, &mut list.folded_arena);
                let len = list.folded_arena.len() as u32 - start;
                list.folded_spans.push((start, len));
            }
            if lbl.is_empty() || lbl == raw {
                list.label_folded_spans.push((u32::MAX, 0));
            } else if lbl.is_ascii() {
                list.label_folded_spans.push((u32::MAX - 1, 0));
            } else {
                let start = list.folded_arena.len() as u32;
                fold_search_into(&lbl, &mut list.folded_arena);
                let len = list.folded_arena.len() as u32 - start;
                list.label_folded_spans.push((start, len));
            }
            list.labels.push(lbl);
            list.counts.push(cnt);
            list.items.push((raw, checked));
        }
        list.shown_rows = list.total_rows;
        list.checked_total = list.checked;
        list.checked_rows_in_shown = list.checked_rows_total;
        Some(list)
    }

    fn search(&mut self, text: &str) {
        if self.query == text {
            return;
        }
        if text.is_empty() {
            self.query.clear();
            self.shown.clear();
            self.all_shown = true;
            self.checked = self.checked_total;
            self.shown_rows = self.total_rows;
            self.checked_rows_in_shown = self.checked_rows_total;
            return;
        }
        let q = fold_search_string(text);
        let q_ascii = q.is_ascii();
        let prev_lower = fold_search_string(&self.query);
        let narrow = !self.all_shown && !prev_lower.is_empty() && q.starts_with(&prev_lower);
        self.query.clear();
        self.query.push_str(text);
        if narrow {
            let mut checked = 0usize;
            let mut write = 0usize;
            let mut shown_rows = 0u64;
            let mut checked_rows_in_shown = 0u64;
            for read in 0..self.shown.len() {
                let idx = self.shown[read];
                if self.matches_folded(idx, &q, q_ascii) {
                    self.shown[write] = idx;
                    write += 1;
                    let cnt = u64::from(self.item_count(idx));
                    shown_rows += cnt;
                    if self.item_checked(idx) {
                        checked += 1;
                        checked_rows_in_shown += cnt;
                    }
                }
            }
            self.shown.truncate(write);
            self.checked = checked;
            self.shown_rows = shown_rows;
            self.checked_rows_in_shown = checked_rows_in_shown;
            return;
        }
        self.all_shown = false;
        self.shown.clear();
        self.checked = 0;
        self.shown_rows = 0;
        self.checked_rows_in_shown = 0;
        for i in 0..self.items.len() {
            if self.matches_folded(i, &q, q_ascii) {
                self.shown.push(i);
                let cnt = u64::from(self.item_count(i));
                self.shown_rows += cnt;
                if self.item_checked(i) {
                    self.checked += 1;
                    self.checked_rows_in_shown += cnt;
                }
            }
        }
    }

    fn apply_choice_action(
        &mut self,
        action: ChoiceAction,
        changes: &mut Arc<HashMap<String, bool>>,
    ) {
        if self.search_active {
            if action == ChoiceAction::SelectAll {
                if self.search_checked_count() == self.shown_len() {
                    self.search_unchecked.extend(self.shown.iter().copied());
                    self.search_unchecked_rows = self.shown_rows;
                } else {
                    self.search_unchecked.clear();
                    self.search_unchecked_rows = 0;
                }
                return;
            }
            self.search_unchecked_rows = 0;
            for &idx in &self.shown {
                let selected = action.selected(!self.search_unchecked.contains(&idx), self.item_count(idx));
                if selected {
                    self.search_unchecked.remove(&idx);
                } else {
                    self.search_unchecked.insert(idx);
                    self.search_unchecked_rows += u64::from(self.item_count(idx));
                }
            }
            return;
        }

        if action == ChoiceAction::SelectAll {
            let target = self.checked_total != self.items.len();
            self.default_override = Some(target);
            self.toggled.clear();
            self.bulk_draft = Some(BulkDraft::All(target));
            Arc::make_mut(changes).clear();
            self.checked_total = if target { self.items.len() } else { 0 };
            self.checked_rows_total = if target { self.total_rows } else { 0 };
        } else {
            if action == ChoiceAction::Invert {
                for checked in Arc::make_mut(changes).values_mut() {
                    *checked = !*checked;
                }
                self.bulk_draft = match self.bulk_draft {
                    None => Some(BulkDraft::InvertInitial),
                    Some(BulkDraft::InvertInitial) => None,
                    Some(BulkDraft::All(value)) => Some(BulkDraft::All(!value)),
                    Some(BulkDraft::Frequency { duplicates }) => {
                        Some(BulkDraft::Frequency { duplicates: !duplicates })
                    }
                };
            } else {
                Arc::make_mut(changes).clear();
                self.bulk_draft = Some(BulkDraft::Frequency {
                    duplicates: action == ChoiceAction::Duplicates,
                });
            }
            self.checked_total = 0;
            self.checked_rows_total = 0;
            for idx in 0..self.items.len() {
                let count = self.item_count(idx);
                let selected = action.selected(self.item_checked(idx), count);
                self.items[idx].1 = selected;
                if selected {
                    self.checked_total += 1;
                    self.checked_rows_total += u64::from(count);
                }
            }
            self.default_override = None;
            self.toggled.clear();
        }
        self.checked = self.checked_total;
        self.checked_rows_in_shown = self.checked_rows_total;
    }

    pub(super) fn has_bulk_draft(&self) -> bool {
        self.bulk_draft.is_some()
    }

    pub(super) fn clear_drafts_for_color_switch(&mut self) {
        self.bulk_draft = None;
        // Color replaces all value conditions. Large unchanged columns reuse the
        // same snapshot, so do not depend on rebuilding to reset these counts.
        self.default_override = Some(true);
        self.checked_total = self.items.len();
        self.checked_rows_total = self.total_rows;
        self.checked = self.shown_len();
        self.checked_rows_in_shown = self.shown_rows;
        self.toggled.clear();
        self.search_unchecked.clear();
        self.search_unchecked_rows = 0;
    }

    pub(super) fn draw(
        &mut self,
        ui: &mut egui::Ui,
        height: f32,
        search: &str,
        changes: &mut Arc<HashMap<String, bool>>,
        interacted: &mut bool,
    ) -> Option<usize> {
        self.sync_search(search);
        let visible_len = self.shown_len();
        let search_active = self.search_active;
        let show_empty_hint = search_active && visible_len == 0;
        let only_action = ui_kit::ChecklistHoverAction {
            label: crate::i18n::pick("仅筛选此项", "Only"),
            tooltip: crate::i18n::pick(
                "仅筛选此项并立即应用",
                "Filter only this item immediately",
            ),
        };
        let mut only_clicked_idx = None;
        let count = ui_kit::format_count(self.shown_rows);
        let selected = self.search_checked_count();
        let all = visible_len > 0 && selected == visible_len;
        let label = if search_active {
            crate::i18n::pick("(全选搜索结果)", "(Select All Matches)")
        } else {
            crate::i18n::pick("(全选)", "(Select All)")
        };
        let top = ui.next_widget_position().y;
        if let Some(action) = choice_header(ui, label, Some(&count), all, selected > 0 && !all) {
            *interacted = true;
            self.apply_choice_action(action, changes);
        }
        let body_height = (height - (ui.next_widget_position().y - top)).max(0.0);
        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("filter_list")
            .max_height(body_height)
            .auto_shrink([false, false])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .show_rows(ui, 20.0, visible_len + usize::from(show_empty_hint), |ui, rows| {
                for row in rows {
                    if show_empty_hint {
                        ui.horizontal(|ui| {
                            ui.add_space(8.0);
                            ui.label(egui::RichText::new("无匹配项").size(12.0).weak());
                        });
                    } else {
                        let i = self.shown_index(row);
                        let on = if search_active {
                            !self.search_unchecked.contains(&i)
                        } else {
                            self.item_checked(i)
                        };
                        let value = &self.items[i].0;
                        let label =
                            choice_display_label(value.as_str(), self.labels.get(i).map(String::as_str));
                        let cnt = self.item_count(i);
                        let cnt_text = (cnt > 0).then(|| ui_kit::format_count(u64::from(cnt)));
                        let row_res = ui_kit::checklist_row_with_hover_action(
                            ui,
                            ("flt_val", i),
                            label.as_ref(),
                            cnt_text.as_deref(),
                            on,
                            false,
                            20.0,
                            Some(only_action),
                        );
                        if row_res.action_clicked {
                            *interacted = true;
                            only_clicked_idx = Some(i);
                        } else if row_res.toggled {
                            *interacted = true;
                            let next = !on;
                            let c = u64::from(cnt);
                            if search_active {
                                if next {
                                    if self.search_unchecked.remove(&i) {
                                        self.search_unchecked_rows =
                                            self.search_unchecked_rows.saturating_sub(c);
                                    }
                                } else if self.search_unchecked.insert(i) {
                                    self.search_unchecked_rows += c;
                                }
                            } else {
                                if !self.toggled.insert(i) {
                                    self.toggled.remove(&i);
                                }
                                if self.default_override.is_none() {
                                    self.toggled.remove(&i);
                                    self.items[i].1 = next;
                                }
                                Arc::make_mut(changes).insert(self.items[i].0.to_lowercase(), next);
                                if next {
                                    self.checked += 1;
                                    self.checked_total += 1;
                                    self.checked_rows_total += c;
                                    self.checked_rows_in_shown += c;
                                } else {
                                    self.checked -= 1;
                                    self.checked_total -= 1;
                                    self.checked_rows_total =
                                        self.checked_rows_total.saturating_sub(c);
                                    self.checked_rows_in_shown =
                                        self.checked_rows_in_shown.saturating_sub(c);
                                }
                            }
                        }
                    }
                }
            });
        only_clicked_idx
    }
}

/// 栈上日期格式化缓冲（最多 32 字节，零堆分配，用于零分配日期搜索子串匹配）。
struct StackDateBuf {
    buf: [u8; 64],
    len: usize,
}

impl StackDateBuf {
    #[inline]
    fn new() -> Self {
        Self {
            buf: [0u8; 64],
            len: 0,
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.len = 0;
    }

    #[inline]
    fn push_byte(&mut self, b: u8) {
        if self.len < self.buf.len() {
            self.buf[self.len] = b;
            self.len += 1;
        }
    }

    #[inline]
    fn push_str(&mut self, s: &str) {
        let bytes = s.as_bytes();
        if self.len + bytes.len() <= self.buf.len() {
            self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
        }
    }

    #[inline]
    fn push_u32(&mut self, mut v: u32) {
        let mut tmp = [0u8; 10];
        let mut n = 0usize;
        if v == 0 {
            self.push_byte(b'0');
            return;
        }
        while v > 0 {
            tmp[n] = b'0' + (v % 10) as u8;
            v /= 10;
            n += 1;
        }
        while n > 0 {
            n -= 1;
            self.push_byte(tmp[n]);
        }
    }

    #[inline]
    fn push_u32_2(&mut self, v: u32) {
        if v < 10 {
            self.push_byte(b'0');
            self.push_byte(b'0' + v as u8);
        } else if v < 100 {
            self.push_byte(b'0' + (v / 10) as u8);
            self.push_byte(b'0' + (v % 10) as u8);
        } else {
            self.push_u32(v);
        }
    }

    #[inline]
    fn push_i32(&mut self, v: i32) {
        if v < 0 {
            self.push_byte(b'-');
            self.push_u32(v.unsigned_abs());
        } else {
            self.push_u32(v as u32);
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CompiledDateKind {
    Empty,
    Never,
    Structured {
        want_y: Option<i32>,
        want_m: Option<u32>,
        want_d: Option<u32>,
        leading_zero_m: bool,
        leading_zero_d: bool,
    },
    Substring(String),
}

/// 预编译日期查询器：一次解析搜索词，逐日匹配零堆分配。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CompiledDateQuery {
    kind: CompiledDateKind,
}

#[inline]
fn parse_chinese_date_query(q: &str) -> Option<(Option<i32>, Option<u32>, Option<u32>, bool, bool)> {
    if !(q.contains('年') || q.contains('月') || q.contains('日') || q.contains('号')) {
        return None;
    }
    let mut rest = q;
    let mut matched_any = false;
    let mut want_y: Option<i32> = None;
    let mut want_m: Option<u32> = None;
    let mut want_d: Option<u32> = None;
    let mut leading_zero_m = false;
    let mut leading_zero_d = false;
    while !rest.is_empty() {
        let num_end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if num_end == 0 {
            return None;
        }
        let num_str = &rest[..num_end];
        rest = &rest[num_end..];
        if let Some(after) = rest.strip_prefix('年') {
            match num_str.parse::<i32>() {
                Ok(v) if want_y.is_none() => {
                    want_y = Some(v);
                    matched_any = true;
                    rest = after.trim_start();
                }
                _ => return None,
            }
        } else if let Some(after) = rest.strip_prefix('月') {
            match num_str.parse::<u32>() {
                Ok(v) if want_m.is_none() => {
                    want_m = Some(v);
                    matched_any = true;
                    rest = after.trim_start();
                }
                _ => return None,
            }
        } else if let Some(after) = rest.strip_prefix('日').or_else(|| rest.strip_prefix('号')) {
            match num_str.parse::<u32>() {
                Ok(v) if want_d.is_none() => {
                    want_d = Some(v);
                    matched_any = true;
                    rest = after.trim_start();
                }
                _ => return None,
            }
        } else if rest.is_empty() {
            if want_y.is_some() && want_m.is_none() {
                if num_str == "0" {
                    leading_zero_m = true;
                    matched_any = true;
                } else if let Ok(v) = num_str.parse::<u32>() {
                    want_m = Some(v);
                    matched_any = true;
                } else {
                    return None;
                }
            } else if want_m.is_some() && want_d.is_none() {
                if num_str == "0" {
                    leading_zero_d = true;
                    matched_any = true;
                } else if let Ok(v) = num_str.parse::<u32>() {
                    want_d = Some(v);
                    matched_any = true;
                } else {
                    return None;
                }
            } else {
                return None;
            }
            break;
        } else {
            return None;
        }
    }
    matched_any.then_some((want_y, want_m, want_d, leading_zero_m, leading_zero_d))
}

/// 解析分隔符日期词（如 `2026-07`、`2026/7/12`、`7/12`）。
/// 返回 `Some(Some(...))` 表示命中结构化条件，`Some(None)` 表示确定不匹配，`None` 表示回退到子串匹配。
#[inline]
fn parse_sep_date_query(
    q: &str,
) -> Option<Option<(Option<i32>, Option<u32>, Option<u32>, bool, bool)>> {
    if !(q.contains('-') || q.contains('/') || q.contains('.')) {
        return None;
    }
    let mut parts = [""; 4];
    let mut n = 0usize;
    for p in q.split(['-', '/', '.']) {
        if n >= 4 {
            return None;
        }
        parts[n] = p;
        n += 1;
    }
    if !(2..=3).contains(&n)
        || parts[0].is_empty()
        || !parts[..n]
            .iter()
            .all(|p| p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    if parts[0].len() == 4 {
        let Ok(qy) = parts[0].parse::<i32>() else {
            return Some(None);
        };
        if parts[1].is_empty() {
            return Some(Some((Some(qy), None, None, false, false)));
        }
        let (want_m, leading_zero_m) = if parts[1] == "0" {
            (None, true)
        } else {
            let Ok(qm) = parts[1].parse::<u32>() else {
                return Some(None);
            };
            (Some(qm), false)
        };
        if n == 2 || parts[2].is_empty() {
            return Some(Some((Some(qy), want_m, None, leading_zero_m, false)));
        }
        let (want_d, leading_zero_d) = if parts[2] == "0" {
            (None, true)
        } else {
            let Ok(qd) = parts[2].parse::<u32>() else {
                return Some(None);
            };
            (Some(qd), false)
        };
        Some(Some((Some(qy), want_m, want_d, leading_zero_m, leading_zero_d)))
    } else if n == 2 && parts[0].len() <= 2 && parts[1].len() <= 2 {
        let Ok(qm) = parts[0].parse::<u32>() else {
            return Some(None);
        };
        if parts[1].is_empty() {
            return Some(Some((None, Some(qm), None, false, false)));
        }
        let (want_d, leading_zero_d) = if parts[1] == "0" {
            (None, true)
        } else {
            let Ok(qd) = parts[1].parse::<u32>() else {
                return Some(None);
            };
            (Some(qd), false)
        };
        Some(Some((None, Some(qm), want_d, false, leading_zero_d)))
    } else {
        None
    }
}

#[inline]
fn date_day_matches_substring_zero_alloc(year: i32, month: u32, day: u32, q: &str) -> bool {
    let mut sb = StackDateBuf::new();
    // 1. "{year}-{month:02}-{day:02}"
    sb.push_i32(year);
    sb.push_byte(b'-');
    sb.push_u32_2(month);
    sb.push_byte(b'-');
    sb.push_u32_2(day);
    if sb.as_str().contains(q) {
        return true;
    }
    // 2. "{year}/{month}/{day}"
    sb.clear();
    sb.push_i32(year);
    sb.push_byte(b'/');
    sb.push_u32(month);
    sb.push_byte(b'/');
    sb.push_u32(day);
    if sb.as_str().contains(q) {
        return true;
    }
    // 3. "{year}/{month:02}/{day:02}"
    if month < 10 || day < 10 {
        sb.clear();
        sb.push_i32(year);
        sb.push_byte(b'/');
        sb.push_u32_2(month);
        sb.push_byte(b'/');
        sb.push_u32_2(day);
        if sb.as_str().contains(q) {
            return true;
        }
    }
    // 4. "{year}年{month}月{day}日"
    sb.clear();
    sb.push_i32(year);
    sb.push_str("年");
    sb.push_u32(month);
    sb.push_str("月");
    sb.push_u32(day);
    sb.push_str("日");
    if sb.as_str().contains(q) {
        return true;
    }
    // 5. "{year}年{month:02}月{day:02}日"
    if month < 10 || day < 10 {
        sb.clear();
        sb.push_i32(year);
        sb.push_str("年");
        sb.push_u32_2(month);
        sb.push_str("月");
        sb.push_u32_2(day);
        sb.push_str("日");
        if sb.as_str().contains(q) {
            return true;
        }
    }
    false
}

#[inline]
fn date_query_char_possible_in_formats(ch: char) -> bool {
    ch.is_ascii_digit() || matches!(ch, '-' | '/' | '年' | '月' | '日')
}

impl CompiledDateQuery {
    pub(crate) fn compile(raw_query: &str) -> Self {
        let trimmed = raw_query.trim();
        if trimmed.is_empty() {
            return Self {
                kind: CompiledDateKind::Empty,
            };
        }
        let q = trimmed.to_lowercase();
        if let Some((want_y, want_m, want_d, leading_zero_m, leading_zero_d)) =
            parse_chinese_date_query(&q)
        {
            return Self {
                kind: CompiledDateKind::Structured {
                    want_y,
                    want_m,
                    want_d,
                    leading_zero_m,
                    leading_zero_d,
                },
            };
        }
        if let Some(parsed) = parse_sep_date_query(&q) {
            return Self {
                kind: match parsed {
                    Some((want_y, want_m, want_d, leading_zero_m, leading_zero_d)) => {
                        CompiledDateKind::Structured {
                            want_y,
                            want_m,
                            want_d,
                            leading_zero_m,
                            leading_zero_d,
                        }
                    }
                    None => CompiledDateKind::Never,
                },
            };
        }
        if !q.chars().all(date_query_char_possible_in_formats) {
            return Self {
                kind: CompiledDateKind::Never,
            };
        }
        Self {
            kind: CompiledDateKind::Substring(q),
        }
    }

    #[inline]
    pub(crate) fn matches(&self, year: i32, month: u32, day: u32) -> bool {
        match &self.kind {
            CompiledDateKind::Empty => true,
            CompiledDateKind::Never => false,
            CompiledDateKind::Structured {
                want_y,
                want_m,
                want_d,
                leading_zero_m,
                leading_zero_d,
            } => {
                want_y.is_none_or(|y| y == year)
                    && want_m.is_none_or(|m| m == month)
                    && (!*leading_zero_m || (1..=9).contains(&month))
                    && want_d.is_none_or(|d| d == day)
                    && (!*leading_zero_d || (1..=9).contains(&day))
            }
            CompiledDateKind::Substring(q) => {
                date_day_matches_substring_zero_alloc(year, month, day, q)
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct AutoFilterDateMonthNode {
    pub(crate) month: u32,
    pub(crate) day_start: usize,
    pub(crate) day_end: usize,
    pub(crate) count_label: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct AutoFilterDateYearNode {
    pub(crate) year: i32,
    pub(crate) day_start: usize,
    pub(crate) day_end: usize,
    pub(crate) count_label: Option<String>,
    pub(crate) months: Vec<AutoFilterDateMonthNode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AutoFilterDateRow {
    Year { yi: usize },
    Month { yi: usize, mi: usize },
    Day { yi: usize, mi: usize, day_idx: usize },
    Blanks,
    NoMatches,
}

/// 自动筛选日期层级树三层缓存：
/// 1) `valid`: 按元数据 + 搜索词预建年/月/日节点与可见日期扁平切片（零克隆 `BTreeMap`）；
/// 2) `flat_valid`: 按展开态扁平化当前可见行，供 `ScrollArea::show_rows` 虚拟化渲染；
/// 3) `counts_valid`: 按勾选态汇总年/月选中数及底部预览行数（O(1) 渲染与摘要）。
#[derive(Clone, Debug, Default)]
pub(crate) struct AutoFilterDateTreeCache {
    valid: bool,
    cached_query: String,
    cached_has_blanks: bool,
    cached_blank_count: u32,
    cached_dates_len: usize,
    cached_date_counts_len: usize,
    cached_first_last: Option<((i32, u32, u32), (i32, u32, u32))>,

    flat_valid: bool,
    cached_exp_years: Vec<i32>,
    cached_exp_months: Vec<(i32, u32)>,

    counts_valid: bool,
    sel_rev: u64,
    cached_sel_rev: u64,
    cached_sel_len: usize,
    cached_search_uncheck_len: usize,
    cached_include_blanks: bool,
    cached_search_blank_unchecked: bool,

    pub(crate) total_days: usize,
    pub(crate) total_date_rows: u64,
    pub(crate) blank_visible: bool,
    pub(crate) blank_rows: u64,
    pub(crate) blank_count_label: Option<String>,
    pub(crate) vis_rows: u64,
    pub(crate) vis_count_label: Option<String>,

    /// 当前匹配搜索词的所有 `(ymd, row_count)`（按年/月/日有序，供节点按区间切片借用）。
    pub(crate) visible_days: Vec<((i32, u32, u32), u32)>,
    pub(crate) years: Vec<AutoFilterDateYearNode>,
    pub(crate) flat_rows: Vec<AutoFilterDateRow>,

    pub(crate) year_sel: Vec<usize>,
    pub(crate) month_sel: Vec<Vec<usize>>,
    pub(crate) vis_checked_days: usize,
    pub(crate) vis_checked_rows: u64,
    pub(crate) all_selected_rows: u64,

    pub(crate) tree_rebuilds: usize,
    pub(crate) flat_rebuilds: usize,
    pub(crate) count_rebuilds: usize,
}

impl Choices {
    pub(super) fn apply_date_header_action(
        &mut self,
        action: ChoiceAction,
        searching: bool,
        all_checked: bool,
        date_selected: &mut HashSet<(i32, u32, u32)>,
    ) {
        let selected = |old, count| match action {
            ChoiceAction::SelectAll => !all_checked,
            _ => action.selected(old, count),
        };
        // Search stores exclusions. The regular date draft stores inclusions.
        let (dates, blank) = if searching {
            (&mut self.date_search_unchecked, &mut self.date_search_blank_unchecked)
        } else {
            (date_selected, &mut self.date_include_blanks)
        };
        for &(day, count) in &self.date_tree.visible_days {
            let was_checked = dates.contains(&day) != searching;
            if selected(was_checked, count) != searching {
                dates.insert(day);
            } else {
                dates.remove(&day);
            }
        }
        if self.date_tree.blank_visible {
            *blank = selected(*blank != searching, self.date_tree.blank_rows as u32) != searching;
        }
        self.date_tree.mark_selection_changed();
    }
}

impl AutoFilterDateTreeCache {
    pub(crate) fn invalidate(&mut self) {
        self.valid = false;
        self.flat_valid = false;
        self.counts_valid = false;
    }

    pub(crate) fn mark_selection_changed(&mut self) {
        self.sel_rev = self.sel_rev.wrapping_add(1);
        self.counts_valid = false;
    }

    pub(crate) fn mark_expand_changed(&mut self) {
        self.flat_valid = false;
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sync(
        &mut self,
        meta: &sheetcore::sort_filter::ColumnFilterMeta,
        query: &str,
        date_has_blanks: bool,
        expanded_years: &HashSet<i32>,
        expanded_months: &HashSet<(i32, u32)>,
        date_selected: &HashSet<(i32, u32, u32)>,
        date_include_blanks: bool,
        date_search_unchecked: &HashSet<(i32, u32, u32)>,
        date_search_blank_unchecked: bool,
    ) {
        let searching = !query.is_empty();
        let first_last = meta
            .date_counts
            .first_key_value()
            .zip(meta.date_counts.last_key_value())
            .map(|((&a, _), (&b, _))| (a, b));

        let tree_stale = !self.valid
            || self.cached_query != query
            || self.cached_has_blanks != date_has_blanks
            || self.cached_blank_count != meta.blank_count
            || self.cached_dates_len != meta.dates.len()
            || self.cached_date_counts_len != meta.date_counts.len()
            || self.cached_first_last != first_last;

        if tree_stale {
            let compiled = CompiledDateQuery::compile(query);
            self.visible_days.clear();
            self.years.clear();
            let mut total_days = 0usize;
            let mut all_date_rows = 0u64;
            let mut vis_date_rows = 0u64;

            for (&year, months) in &meta.dates {
                let y_start = self.visible_days.len();
                let mut y_rows = 0u64;
                let mut y_months = Vec::new();
                for (&month, days) in months {
                    let m_start = self.visible_days.len();
                    let mut m_rows = 0u64;
                    for &day in days {
                        total_days += 1;
                        let key = (year, month, day);
                        let cnt = meta.date_counts.get(&key).copied().unwrap_or(0);
                        all_date_rows += u64::from(cnt);
                        if !searching || compiled.matches(year, month, day) {
                            self.visible_days.push((key, cnt));
                            m_rows += u64::from(cnt);
                        }
                    }
                    let m_end = self.visible_days.len();
                    if m_end > m_start {
                        y_rows += m_rows;
                        y_months.push(AutoFilterDateMonthNode {
                            month,
                            day_start: m_start,
                            day_end: m_end,
                            count_label: (m_rows > 0).then(|| ui_kit::format_count(m_rows)),
                        });
                    }
                }
                let y_end = self.visible_days.len();
                if y_end > y_start {
                    vis_date_rows += y_rows;
                    self.years.push(AutoFilterDateYearNode {
                        year,
                        day_start: y_start,
                        day_end: y_end,
                        count_label: (y_rows > 0).then(|| ui_kit::format_count(y_rows)),
                        months: y_months,
                    });
                }
            }

            let blank_rows = if date_has_blanks {
                u64::from(meta.blank_count)
            } else {
                0
            };
            let blank_visible =
                date_has_blanks && (!searching || date_blank_matches_query(query));
            self.total_days = total_days;
            self.blank_rows = blank_rows;
            self.blank_visible = blank_visible;
            self.blank_count_label = (blank_rows > 0).then(|| ui_kit::format_count(blank_rows));
            self.total_date_rows = all_date_rows + blank_rows;
            self.vis_rows = vis_date_rows + if blank_visible { blank_rows } else { 0 };
            self.vis_count_label =
                (self.vis_rows > 0).then(|| ui_kit::format_count(self.vis_rows));

            self.cached_query.clear();
            self.cached_query.push_str(query);
            self.cached_has_blanks = date_has_blanks;
            self.cached_blank_count = meta.blank_count;
            self.cached_dates_len = meta.dates.len();
            self.cached_date_counts_len = meta.date_counts.len();
            self.cached_first_last = first_last;
            self.valid = true;
            self.flat_valid = false;
            self.counts_valid = false;
            self.tree_rebuilds += 1;
        }

        let exp_years_same = expanded_years.len() == self.cached_exp_years.len()
            && self
                .cached_exp_years
                .iter()
                .all(|y| expanded_years.contains(y));
        let exp_months_same = expanded_months.len() == self.cached_exp_months.len()
            && self
                .cached_exp_months
                .iter()
                .all(|ym| expanded_months.contains(ym));

        if !self.flat_valid || !exp_years_same || !exp_months_same {
            self.flat_rows.clear();
            for (yi, ynode) in self.years.iter().enumerate() {
                self.flat_rows.push(AutoFilterDateRow::Year { yi });
                let y_exp = searching || expanded_years.contains(&ynode.year);
                if y_exp {
                    for (mi, mnode) in ynode.months.iter().enumerate() {
                        self.flat_rows.push(AutoFilterDateRow::Month { yi, mi });
                        let m_exp =
                            searching || expanded_months.contains(&(ynode.year, mnode.month));
                        if m_exp {
                            for day_idx in mnode.day_start..mnode.day_end {
                                self.flat_rows
                                    .push(AutoFilterDateRow::Day { yi, mi, day_idx });
                            }
                        }
                    }
                }
            }
            if self.blank_visible {
                self.flat_rows.push(AutoFilterDateRow::Blanks);
            }
            if searching && self.years.is_empty() && !self.blank_visible {
                self.flat_rows.push(AutoFilterDateRow::NoMatches);
            }
            self.cached_exp_years.clear();
            self.cached_exp_years.extend(expanded_years.iter().copied());
            self.cached_exp_months.clear();
            self.cached_exp_months
                .extend(expanded_months.iter().copied());
            self.flat_valid = true;
            self.flat_rebuilds += 1;
        }

        let counts_stale = !self.counts_valid
            || self.cached_sel_rev != self.sel_rev
            || self.cached_sel_len != date_selected.len()
            || self.cached_search_uncheck_len != date_search_unchecked.len()
            || self.cached_include_blanks != date_include_blanks
            || self.cached_search_blank_unchecked != date_search_blank_unchecked;

        if counts_stale {
            self.year_sel.clear();
            self.month_sel.clear();
            let mut vis_checked_days = 0usize;
            let mut vis_checked_rows = 0u64;
            for ynode in &self.years {
                let mut y_cnt = 0usize;
                let mut m_counts = Vec::with_capacity(ynode.months.len());
                for mnode in &ynode.months {
                    let mut m_cnt = 0usize;
                    for &(ymd, cnt) in &self.visible_days[mnode.day_start..mnode.day_end] {
                        let on = if searching {
                            !date_search_unchecked.contains(&ymd)
                        } else {
                            date_selected.contains(&ymd)
                        };
                        if on {
                            m_cnt += 1;
                            vis_checked_rows += u64::from(cnt);
                        }
                    }
                    y_cnt += m_cnt;
                    m_counts.push(m_cnt);
                }
                vis_checked_days += y_cnt;
                self.year_sel.push(y_cnt);
                self.month_sel.push(m_counts);
            }
            if searching {
                if self.blank_visible && !date_search_blank_unchecked {
                    vis_checked_rows += self.blank_rows;
                }
                self.all_selected_rows = 0;
            } else {
                if date_has_blanks && date_include_blanks {
                    vis_checked_rows += self.blank_rows;
                }
                self.all_selected_rows = vis_checked_rows;
            }
            self.vis_checked_days = vis_checked_days;
            self.vis_checked_rows = vis_checked_rows;
            self.cached_sel_rev = self.sel_rev;
            self.cached_sel_len = date_selected.len();
            self.cached_search_uncheck_len = date_search_unchecked.len();
            self.cached_include_blanks = date_include_blanks;
            self.cached_search_blank_unchecked = date_search_blank_unchecked;
            self.counts_valid = true;
            self.count_rebuilds += 1;
        }
    }
}

/// 日期层级筛选：判断查询词是否匹配「(空白)」项（ASCII 路径零堆分配）。
pub(crate) fn date_blank_matches_query(raw_query: &str) -> bool {
    let trimmed = raw_query.trim();
    if trimmed.is_empty() {
        return true;
    }
    let owned: String;
    let mut stack = [0u8; 64];
    let q: &str = if trimmed.is_ascii() && trimmed.len() <= stack.len() {
        for (dst, &src) in stack.iter_mut().zip(trimmed.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        std::str::from_utf8(&stack[..trimmed.len()]).unwrap_or("")
    } else {
        owned = trimmed.to_lowercase();
        &owned
    };
    let q_clean = q.trim_matches(|c| matches!(c, '(' | ')' | '（' | '）'));
    if q_clean.is_empty() {
        return false;
    }
    "空白".contains(q_clean)
        || (q_clean.len() >= 2 && ("blank".starts_with(q_clean) || "empty".starts_with(q_clean)))
}

/// 日期层级筛选：灵活匹配年/月/日查询词（支持 `2026`、`2026年`、`2026-07`、`2026/7`、`2026/7/12`、`7月`、`12日`、`7月12日` 等；零堆分配）。
#[cfg(test)]
pub(crate) fn date_day_matches_query(year: i32, month: u32, day: u32, raw_query: &str) -> bool {
    let trimmed = raw_query.trim();
    if trimmed.is_empty() {
        return true;
    }
    let owned: String;
    let mut stack = [0u8; 64];
    let q: &str = if trimmed.is_ascii() && trimmed.len() <= stack.len() {
        for (dst, &src) in stack.iter_mut().zip(trimmed.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        std::str::from_utf8(&stack[..trimmed.len()]).unwrap_or("")
    } else if !trimmed.chars().any(char::is_uppercase) {
        trimmed
    } else {
        owned = trimmed.to_lowercase();
        &owned
    };

    if let Some((want_y, want_m, want_d, leading_zero_m, leading_zero_d)) =
        parse_chinese_date_query(q)
    {
        return want_y.is_none_or(|y| y == year)
            && want_m.is_none_or(|m| m == month)
            && (!leading_zero_m || (1..=9).contains(&month))
            && want_d.is_none_or(|d| d == day)
            && (!leading_zero_d || (1..=9).contains(&day));
    }
    if let Some(parsed) = parse_sep_date_query(q) {
        return match parsed {
            Some((want_y, want_m, want_d, leading_zero_m, leading_zero_d)) => {
                want_y.is_none_or(|y| y == year)
                    && want_m.is_none_or(|m| m == month)
                    && (!leading_zero_m || (1..=9).contains(&month))
                    && want_d.is_none_or(|d| d == day)
                    && (!leading_zero_d || (1..=9).contains(&day))
            }
            None => false,
        };
    }
    if !q.chars().all(date_query_char_possible_in_formats) {
        return false;
    }
    date_day_matches_substring_zero_alloc(year, month, day, q)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChoiceAction {
    SelectAll,
    Duplicates,
    Unique,
    Invert,
}

impl ChoiceAction {
    pub(super) fn selected(self, previous: bool, count: u32) -> bool {
        match self {
            Self::Duplicates => count > 1,
            Self::Unique => count == 1,
            Self::Invert => !previous,
            Self::SelectAll => true,
        }
    }
}

pub(super) fn choice_header(
    ui: &mut egui::Ui,
    label: &str,
    count: Option<&str>,
    checked: bool,
    mixed: bool,
) -> Option<ChoiceAction> {
    let tr = crate::i18n::pick;
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), crate::tokens::size::BTN_H),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 1.0;
            let mut clicked = None;
            for (action, name, tip) in [
                (
                    ChoiceAction::Invert,
                    tr("反选", "Invert"),
                    tr("反转当前列表的勾选", "Invert the choices in this list"),
                ),
                (
                    ChoiceAction::Unique,
                    tr("唯一项", "Unique"),
                    tr("选中只出现一次的值", "Select values occurring once"),
                ),
                (
                    ChoiceAction::Duplicates,
                    tr("重复项", "Duplicates"),
                    tr("选中出现多次的值", "Select values occurring more than once"),
                ),
            ] {
                if ui_kit::pill(ui, name, tip).clicked() {
                    clicked = Some(action);
                }
            }
            if ui_kit::checklist_row_with_count(ui, label, count, checked, mixed, 20.0) {
                clicked = Some(ChoiceAction::SelectAll);
            }
            clicked
        },
    ).inner
}

/// Reapply a bulk draft after a source refresh without retaining one string per value.
#[derive(Clone, Copy)]
enum BulkDraft {
    All(bool),
    Frequency { duplicates: bool },
    InvertInitial,
}

impl BulkDraft {
    fn checked(self, count: u32, initial: impl FnOnce() -> bool) -> bool {
        match self {
            Self::All(value) => value,
            Self::Frequency { duplicates } => (count > 1) == duplicates,
            Self::InvertInitial => !initial(),
        }
    }
}

/// 同一批元数据的日期按 date_counts 的有序键保存初始勾选状态。
/// 重扫前仅记下实际改动，未改动项仍能跟随协作更新和新增日期。
#[derive(Default)]
pub(super) struct DateDraft {
    initial: Vec<bool>,
    changed: HashMap<(i32, u32, u32), bool>,
    initial_blank: bool,
    changed_blank: Option<bool>,
    mode: Option<bool>,
}

impl FilterPopup {
    pub(super) fn date_selection_changed(&self) -> bool {
        self.meta.as_ref().is_some_and(|meta| {
            (meta.has_blanks && self.list.date_include_blanks != self.date_draft.initial_blank)
                || meta.date_counts.keys().zip(&self.date_draft.initial)
                    .any(|(date, &initial)| self.date_selected.contains(date) != initial)
        })
    }

    fn remember_date_draft(&mut self) {
        let Some(meta) = self.meta.as_ref().filter(|meta| !meta.dates.is_empty()) else { return };
        let draft = &mut self.date_draft;
        for (&date, &initial) in meta.date_counts.keys().zip(&draft.initial) {
            let checked = self.date_selected.contains(&date);
            if checked == initial {
                draft.changed.remove(&date);
            } else {
                draft.changed.insert(date, checked);
            }
        }
        if meta.has_blanks {
            let checked = self.list.date_include_blanks;
            draft.changed_blank = (checked != draft.initial_blank).then_some(checked);
        }
        draft.mode = Some(self.date_mode);
    }

    pub(super) fn set_filter_meta(&mut self, filter: &Filter, meta: sheetcore::sort_filter::ColumnFilterMeta) {
        self.date_selected.clear();
        if !meta.dates.is_empty() {
            let groups = filter.date_groups.get(&self.col)
                .map(|items| sheetcore::sort_filter::DateGroupMatcher::new(items));
            let allows = filter.allows.get(&self.col);
            let no_dates = groups.is_none()
                && allows.is_some_and(|values| values.is_empty() || (values.len() == 1 && values.contains("")));
            let draft = &mut self.date_draft;
            draft.initial.clear();
            for &date in meta.date_counts.keys() {
                let (y, m, d) = date;
                let checked = !no_dates && groups.as_ref().is_none_or(|items| items.matches(y, m, d));
                draft.initial.push(checked);
                if draft.changed.get(&date).copied().unwrap_or(checked) {
                    self.date_selected.insert(date);
                }
            }
            draft.initial_blank = allows.map_or(groups.is_none(), |values| values.contains(""));
            self.list.date_include_blanks = draft.changed_blank.unwrap_or(draft.initial_blank);
            self.date_mode = draft.mode.unwrap_or(true);
        }
        self.meta = Some(meta);
        self.list.date_tree.invalidate();
    }

    fn table_name_for_range(sheet: &Sheet, range: grid::CellRect) -> Option<&str> {
        sheet.tables.iter().find(|table| table.filter_range() == Some(range))
            .map(|table| table.name.as_str())
    }

    fn overlapping_active_siblings(sheet: &Sheet, range: (u32, u32, u32, u32)) -> Vec<Filter> {
        sheet
            .filters()
            .filter(|sib| {
                let same_filter = sib.range == range
                    || (sib.range.0 == range.0 && sib.range.1 == range.1 && sib.range.3 == range.3);
                !same_filter
                    && sib.has_any_active()
                    && sib.range.2 > range.0
                    && sib.range.0 < range.2
            })
            .cloned()
            .collect()
    }

    fn has_other_active_filter(
        sheet: &Sheet,
        filter: &Filter,
        effective_range: (u32, u32, u32, u32),
        col: u32,
    ) -> bool {
        filter.has_active_except_col(col)
            || sheet.filters().any(|sib| {
                let same_filter = sib.range == filter.range
                    || sib.range == effective_range
                    || (sib.range.0 == effective_range.0
                        && sib.range.1 == effective_range.1
                        && sib.range.3 == effective_range.3);
                !same_filter
                    && sib.has_any_active()
                    && sib.range.2 > effective_range.0
                    && sib.range.0 < effective_range.2
            })
    }

    pub(super) fn open(sheet: &Sheet, doc_gen: u64, col: u32, anchor: egui::Pos2) -> Option<Self> {
        Self::open_with_ctx(sheet, doc_gen, col, anchor, None)
    }

    pub(super) fn open_with_styles(
        sheet: &Sheet,
        styles: &sheetcore::style::StyleTable,
        sys: sheetcore::model::DateSystem,
        doc_gen: u64,
        col: u32,
        anchor: egui::Pos2,
        wake: Option<egui::Context>,
    ) -> Option<Self> {
        let range = sheet.filters().find(|f| (f.range.1..=f.range.3).contains(&col))?.range;
        Self::open_for_range(sheet, styles, sys, doc_gen, range, col, anchor, wake)
    }

    pub(super) fn open_for_range(
        sheet: &Sheet,
        styles: &sheetcore::style::StyleTable,
        sys: sheetcore::model::DateSystem,
        doc_gen: u64,
        range: (u32, u32, u32, u32),
        col: u32,
        anchor: egui::Pos2,
        wake: Option<egui::Context>,
    ) -> Option<Self> {
        Self::open_for_range_in(sheet, styles, sys, None, doc_gen, range, col, anchor, wake)
    }

    pub(super) fn open_for_range_in_workbook(
        wb: &sheetcore::Workbook,
        sheet_idx: usize,
        doc_gen: u64,
        range: (u32, u32, u32, u32),
        col: u32,
        anchor: egui::Pos2,
        wake: Option<egui::Context>,
    ) -> Option<Self> {
        let sheet = wb.sheets.get(sheet_idx)?;
        Self::open_for_range_in(
            sheet,
            &wb.styles,
            wb.date_system,
            Some((wb, sheet_idx)),
            doc_gen,
            range,
            col,
            anchor,
            wake,
        )
    }

    fn resolve_effective_range(
        sheet: &Sheet,
        wb: Option<(&sheetcore::Workbook, usize)>,
        range: (u32, u32, u32, u32),
        source_table: Option<&str>,
    ) -> (u32, u32, u32, u32) {
        if source_table.is_some() {
            return range;
        }
        match wb {
            Some((book, si)) => book.expanded_ordinary_autofilter_range(si, range),
            None => sheetcore::sort_filter::expanded_ordinary_autofilter_range(sheet, range, &[]),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_for_range_in(
        sheet: &Sheet,
        styles: &sheetcore::style::StyleTable,
        sys: sheetcore::model::DateSystem,
        wb: Option<(&sheetcore::Workbook, usize)>,
        doc_gen: u64,
        range: (u32, u32, u32, u32),
        col: u32,
        anchor: egui::Pos2,
        wake: Option<egui::Context>,
    ) -> Option<Self> {
        if !(range.1..=range.3).contains(&col) {
            return None;
        }
        let filter = sheet.filter_for_range(range)?;
        let source_table = Self::table_name_for_range(sheet, range).map(str::to_owned);
        let effective_range =
            Self::resolve_effective_range(sheet, wb, range, source_table.as_deref());
        let has_user_hidden = effective_range.2 > effective_range.0
            && sheet
                .hidden_rows_user
                .intersects_range(effective_range.0 + 1, effective_range.2);
        let column = FilterColumn::new(sheet, effective_range, col);
        let allows = filter.allows.get(&col).cloned().map(Arc::new);
        let mut popup = Self {
            col,
            list: Choices {
                wake: wake.clone(),
                ..Choices::default()
            },
            loading: None,
            source: (sheet.identity, sheet.cell_revision(), doc_gen, range),
            effective_range,
            hidden_rows_user_rev: sheet.hidden_rows_user.revision(),
            selection_touched: false,
            source_table,
            column_snapshot: column,
            initial_allows: allows.clone(),
            changed_choices: Arc::default(),
            cancel_load: Arc::default(),
            search: String::new(),
            anchor,
            crit_dlg: None,
            crit_and: true,
            crit_op2: None,
            crit_val2: String::new(),
            top_dlg: None,
            ops_open: false,
            ops_anchor: egui::Pos2::ZERO,
            focus_search: true,
            meta: None,
            meta_loading: None,
            date_selected: std::collections::HashSet::new(),
            date_draft: DateDraft::default(),
            date_mode: false,
            color_open: false,
            use_cascading: effective_range.2.saturating_sub(effective_range.0) <= 100_000
                || Self::has_other_active_filter(sheet, filter, effective_range, col)
                || has_user_hidden,
        };
        popup.prepare_styled_choices_in(sheet, filter, styles, sys, wb);
        Some(popup)
    }

    fn prepare_styled_choices_in(
        &mut self,
        sheet: &Sheet,
        filter: &Filter,
        styles: &sheetcore::style::StyleTable,
        sys: sheetcore::model::DateSystem,
        wb: Option<(&sheetcore::Workbook, usize)>,
    ) {
        let popup = self;
        let col = popup.col;
        let range = popup.effective_range;
        let effective_filter_owned;
        let filter = if filter.range == range {
            filter
        } else {
            let mut f = filter.clone();
            f.range = range;
            effective_filter_owned = f;
            &effective_filter_owned
        };
        let wake = popup.list.wake.clone();
        popup.remember_date_draft();
        popup.meta = None;
        popup.meta_loading = None;
        popup.date_mode = false;
        popup.list.date_tree.invalidate();
        if popup.use_cascading {
            popup.cancel_load.store(true, Ordering::Relaxed);
            popup.cancel_load = Arc::default();
            popup.loading = None;
            let allows = popup.initial_allows.clone();
            let changes = popup.changed_choices.clone();
            let bulk_draft = popup.list.bulk_draft;
            let build_cascading = move |sheet: &Sheet,
                                   range: (u32, u32, u32, u32),
                                   col: u32,
                                   styles: &sheetcore::style::StyleTable,
                                   sys: sheetcore::model::DateSystem,
                                   other_hidden: Option<&sheetcore::layout::HiddenIndices>,
                                   allows: Option<&HashSet<String>>,
                                   wake: Option<egui::Context>,
                                   cancel: &AtomicBool|
             -> Option<Choices> {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let (pairs, numeric) =
                    sheetcore::sort_filter::cascading_column_choices_with_counts_and_hidden(
                        sheet,
                        range,
                        col,
                        styles,
                        sys,
                        other_hidden,
                    );
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let mut list = Choices {
                    numeric,
                    items: Vec::with_capacity(pairs.len()),
                    labels: Vec::with_capacity(pairs.len()),
                    counts: Vec::with_capacity(pairs.len()),
                    folded_spans: Vec::with_capacity(pairs.len()),
                    label_folded_spans: Vec::with_capacity(pairs.len()),
                    all_shown: true,
                    bulk_draft,
                    wake,
                    ..Choices::default()
                };
                let allows = allows.map(|set| {
                    sheetcore::sort_filter::current_filter_keys(sheet, range, col, styles, sys, set)
                });
                let allows_matcher =
                    allows.as_deref().map(sheetcore::sort_filter::AllowsMatcher::new);
                for (i, (raw, lbl, cnt)) in pairs.into_iter().enumerate() {
                    if i % 512 == 0 && cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    let initial = || allows_matcher.as_ref().is_none_or(|m| m.matches_str(&raw));
                    let checked = draft_choice(&changes, &raw).unwrap_or_else(||
                        bulk_draft.map_or_else(initial, |draft| draft.checked(cnt, initial))
                    );
                    list.checked += usize::from(checked);
                    let cnt64 = u64::from(cnt);
                    list.total_rows += cnt64;
                    if checked {
                        list.checked_rows_total += cnt64;
                    }
                    if raw.is_ascii() {
                        list.folded_spans.push((u32::MAX, 0));
                    } else {
                        let start = list.folded_arena.len() as u32;
                        fold_search_into(&raw, &mut list.folded_arena);
                        let len = list.folded_arena.len() as u32 - start;
                        list.folded_spans.push((start, len));
                    }
                    if lbl.is_empty() || lbl == raw {
                        list.label_folded_spans.push((u32::MAX, 0));
                    } else if lbl.is_ascii() {
                        list.label_folded_spans.push((u32::MAX - 1, 0));
                    } else {
                        let start = list.folded_arena.len() as u32;
                        fold_search_into(&lbl, &mut list.folded_arena);
                        let len = list.folded_arena.len() as u32 - start;
                        list.label_folded_spans.push((start, len));
                    }
                    list.labels.push(lbl);
                    list.counts.push(cnt);
                    list.items.push((raw, checked));
                }
                list.shown_rows = list.total_rows;
                list.checked_total = list.checked;
                list.checked_rows_in_shown = list.checked_rows_total;
                Some(list)
            };

            if range.2.saturating_sub(range.0) > 2048 && wake.is_some() {
                use sheetcore::sort_filter::CfColorSnapshotMode;
                let sibling_filters = Self::overlapping_active_siblings(sheet, range);
                let merge_cf_mode = |a: CfColorSnapshotMode, b: CfColorSnapshotMode| match (a, b) {
                    (CfColorSnapshotMode::WorkbookCf, _) | (_, CfColorSnapshotMode::WorkbookCf) => {
                        CfColorSnapshotMode::WorkbookCf
                    }
                    (CfColorSnapshotMode::SheetCf, _) | (_, CfColorSnapshotMode::SheetCf) => {
                        CfColorSnapshotMode::SheetCf
                    }
                    _ => CfColorSnapshotMode::None,
                };
                let mut cf_mode =
                    sheetcore::sort_filter::cf_color_filter_snapshot_mode(sheet, filter, col);
                for sib in &sibling_filters {
                    if !sib.color_filters.is_empty() || !sib.multi_color_filters.is_empty() {
                        cf_mode = merge_cf_mode(
                            cf_mode,
                            sheetcore::sort_filter::cf_color_filter_snapshot_mode(
                                sheet,
                                sib,
                                sib.range.1,
                            ),
                        );
                    }
                }
                let snap_wb = match (cf_mode, wb) {
                    (CfColorSnapshotMode::WorkbookCf, Some((book, si))) => {
                        Some((book.filter_cf_snapshot(si), si))
                    }
                    _ => None,
                };
                // Lightweight snapshot: only clone `cf` (or lightweight COW workbook snapshot for
                // formula CF) when color-affecting conditional formatting actually overlaps.
                let snap_sheet = if snap_wb.is_none() {
                    let mut snap = sheet.search_snapshot();
                    snap.hidden_rows = sheet.hidden_rows.clone();
                    snap.hidden_rows_user = sheet.hidden_rows_user.clone();
                    if !sheet.merges.is_empty() {
                        snap.merges = sheet.merges.clone();
                    }
                    if cf_mode != CfColorSnapshotMode::None {
                        snap.cf = sheet.cf.clone();
                    }
                    Some(snap)
                } else {
                    None
                };
                let snap_filter = filter.clone();
                let snap_styles = styles.clone();
                let allows_bg = allows.clone();
                let cancel_bg = popup.cancel_load.clone();
                let wake_bg = wake.clone();
                let (tx, rx) = std::sync::mpsc::channel();
                let (meta_tx, meta_rx) = std::sync::mpsc::channel();
                crate::bg_gate::spawn_named("cellan-filter-choices", move || {
                    let other = snap_filter.without_col(col);
                    let first_row = range.0.saturating_add(1);
                    let (list_opt, meta) = if let Some((ref book, si)) = snap_wb {
                        let sh = book.sheet(si);
                        let mut hidden_intervals: Vec<(u32, u32)> = Vec::new();
                        if other.has_any_active() {
                            hidden_intervals.extend_from_slice(
                                other.hidden_row_intervals_in_workbook(book, si).intervals(),
                            );
                        }
                        for sib in &sibling_filters {
                            hidden_intervals.extend_from_slice(
                                sib.hidden_row_intervals_in_workbook(book, si).intervals(),
                            );
                        }
                        let other_hidden = (!hidden_intervals.is_empty()).then(|| {
                            sheetcore::layout::HiddenIndices::from_intervals(hidden_intervals)
                        });
                        let effective_hidden = sheetcore::sort_filter::merge_hidden_with_user_hidden(
                            other_hidden,
                            &sh.hidden_rows_user,
                            first_row,
                            range.2,
                        );
                        std::thread::scope(|s| {
                            let h_meta = s.spawn(|| {
                                sheetcore::sort_filter::collect_column_dates_and_colors_with_hidden_in_workbook(
                                    book,
                                    si,
                                    range,
                                    col,
                                    effective_hidden.as_ref(),
                                )
                            });
                            let list = build_cascading(
                                sh,
                                range,
                                col,
                                &book.styles,
                                book.date_system,
                                effective_hidden.as_ref(),
                                allows_bg.as_deref(),
                                wake_bg.clone(),
                                &cancel_bg,
                            );
                            let meta = h_meta.join().ok();
                            (list, meta)
                        })
                    } else if let Some(ref sh) = snap_sheet {
                        let mut hidden_intervals: Vec<(u32, u32)> = Vec::new();
                        if other.has_any_active() {
                            hidden_intervals.extend_from_slice(
                                other
                                    .hidden_row_intervals_with_styles(sh, &snap_styles, sys)
                                    .intervals(),
                            );
                        }
                        for sib in &sibling_filters {
                            hidden_intervals.extend_from_slice(
                                sib.hidden_row_intervals_with_styles(sh, &snap_styles, sys)
                                    .intervals(),
                            );
                        }
                        let other_hidden = (!hidden_intervals.is_empty()).then(|| {
                            sheetcore::layout::HiddenIndices::from_intervals(hidden_intervals)
                        });
                        let effective_hidden = sheetcore::sort_filter::merge_hidden_with_user_hidden(
                            other_hidden,
                            &sh.hidden_rows_user,
                            first_row,
                            range.2,
                        );
                        std::thread::scope(|s| {
                            let h_meta = s.spawn(|| {
                                sheetcore::sort_filter::collect_column_dates_and_colors_with_hidden(
                                    sh,
                                    &snap_styles,
                                    sys,
                                    range,
                                    col,
                                    effective_hidden.as_ref(),
                                )
                            });
                            let list = build_cascading(
                                sh,
                                range,
                                col,
                                &snap_styles,
                                sys,
                                effective_hidden.as_ref(),
                                allows_bg.as_deref(),
                                wake_bg.clone(),
                                &cancel_bg,
                            );
                            let meta = h_meta.join().ok();
                            (list, meta)
                        })
                    } else {
                        (None, None)
                    };
                    if let Some(meta) = meta {
                        let _ = meta_tx.send(meta);
                    }
                    if let Some(list) = list_opt
                        && tx.send(list).is_ok()
                        && let Some(ctx) = wake_bg
                    {
                        ctx.request_repaint();
                    }
                });
                popup.loading = Some(rx);
                popup.meta_loading = Some(meta_rx);
            } else {
                let other_hidden = match wb {
                    Some((book, si)) => sheetcore::sort_filter::other_active_filter_hidden_in_workbook(
                        book, si, filter, col,
                    ),
                    None => sheetcore::sort_filter::other_active_filter_hidden_with_styles(
                        sheet, styles, sys, filter, col,
                    ),
                };
                let effective_hidden = sheetcore::sort_filter::merge_hidden_with_user_hidden(
                    other_hidden,
                    &sheet.hidden_rows_user,
                    range.0.saturating_add(1),
                    range.2,
                );
                if let Some(mut list) = build_cascading(
                    sheet,
                    range,
                    col,
                    styles,
                    sys,
                    effective_hidden.as_ref(),
                    allows.as_deref(),
                    wake,
                    &popup.cancel_load,
                ) {
                    list.preserve_ui_state(&popup.list);
                    popup.list = list;
                }
            }
        } else {
            popup.prepare_choices_styled(styles, sys);
            // 保留单列页快照快路径，整列日期与颜色统计同样在后台完成。
            if let Some(ctx) = wake {
                use sheetcore::sort_filter::CfColorSnapshotMode;
                let cf_mode = sheetcore::sort_filter::cf_color_filter_snapshot_mode(sheet, filter, col);
                let snap_wb = match (cf_mode, wb) {
                    (CfColorSnapshotMode::WorkbookCf, Some((book, si))) => {
                        Some((book.filter_cf_snapshot(si), si))
                    }
                    _ => None,
                };
                let snap_sheet = if snap_wb.is_none() {
                    let mut snapshot = sheet.search_snapshot();
                    snapshot.merges = sheet.merges.clone();
                    if cf_mode != CfColorSnapshotMode::None {
                        snapshot.cf = sheet.cf.clone();
                    }
                    Some(snapshot)
                } else {
                    None
                };
                let styles = styles.clone();
                let cancel = popup.cancel_load.clone();
                let (tx, rx) = std::sync::mpsc::channel();
                crate::bg_gate::spawn_named("cellan-filter-choices", move || {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let meta = if let Some((ref book, si)) = snap_wb {
                        sheetcore::sort_filter::collect_column_dates_and_colors_in_workbook(
                            book, si, range, col,
                        )
                    } else if let Some(ref snapshot) = snap_sheet {
                        sheetcore::sort_filter::collect_column_dates_and_colors(
                            snapshot, &styles, sys, range, col,
                        )
                    } else {
                        Default::default()
                    };
                    if tx.send(meta).is_ok() {
                        ctx.request_repaint();
                    }
                });
                popup.meta_loading = Some(rx);
            }
        }
    }

    pub(super) fn open_with_ctx(
        sheet: &Sheet,
        doc_gen: u64,
        col: u32,
        anchor: egui::Pos2,
        wake: Option<egui::Context>,
    ) -> Option<Self> {
        let filter = sheet.filters().find(|f| (f.range.1..=f.range.3).contains(&col))?;
        let range = filter.range;
        let source_table = Self::table_name_for_range(sheet, range).map(str::to_owned);
        let effective_range =
            Self::resolve_effective_range(sheet, None, range, source_table.as_deref());
        let column = FilterColumn::new(sheet, effective_range, col);
        let mut popup = Self {
            col,
            list: Choices {
                wake,
                ..Choices::default()
            },
            loading: None,
            source: (sheet.identity, sheet.cell_revision(), doc_gen, range),
            effective_range,
            hidden_rows_user_rev: sheet.hidden_rows_user.revision(),
            selection_touched: false,
            source_table,
            column_snapshot: column,
            initial_allows: filter.allows.get(&col).cloned().map(Arc::new),
            changed_choices: Arc::default(),
            cancel_load: Arc::default(),
            search: String::new(),
            anchor,
            crit_dlg: None,
            crit_and: true,
            crit_op2: None,
            crit_val2: String::new(),
            top_dlg: None,
            ops_open: false,
            ops_anchor: egui::Pos2::ZERO,
            focus_search: true,
            meta: None,
            meta_loading: None,
            date_selected: std::collections::HashSet::new(),
            date_draft: DateDraft::default(),
            date_mode: false,
            color_open: false,
            use_cascading: false,
        };
        popup.prepare_choices();
        Some(popup)
    }

    pub(super) fn refresh_source(
        &mut self,
        sheet: &Sheet,
        doc_gen: u64,
        styles: &sheetcore::style::StyleTable,
        sys: sheetcore::model::DateSystem,
    ) -> bool {
        self.refresh_source_in(sheet, doc_gen, styles, sys, None)
    }

    pub(super) fn refresh_source_in_workbook(
        &mut self,
        wb: &sheetcore::Workbook,
        sheet_idx: usize,
        doc_gen: u64,
    ) -> bool {
        let Some(sheet) = wb.sheets.get(sheet_idx) else {
            return false;
        };
        self.refresh_source_in(
            sheet,
            doc_gen,
            &wb.styles,
            wb.date_system,
            Some((wb, sheet_idx)),
        )
    }

    fn refresh_source_in(
        &mut self,
        sheet: &Sheet,
        doc_gen: u64,
        styles: &sheetcore::style::StyleTable,
        sys: sheetcore::model::DateSystem,
        wb: Option<(&sheetcore::Workbook, usize)>,
    ) -> bool {
        let (identity, revision, generation, range) = self.source;
        let Some(filter) = sheet.filter_for_range(range) else {
            return false;
        };
        if identity != sheet.identity || !(range.1..=range.3).contains(&self.col)
            || Self::table_name_for_range(sheet, range) != self.source_table.as_deref()
        {
            return false;
        }
        let user_hidden_rev = sheet.hidden_rows_user.revision();
        if revision == sheet.cell_revision()
            && generation == doc_gen
            && self.hidden_rows_user_rev == user_hidden_rev
        {
            return true;
        }
        let new_effective =
            Self::resolve_effective_range(sheet, wb, range, self.source_table.as_deref());
        let effective_changed = self.effective_range != new_effective;
        let user_hidden_changed = self.hidden_rows_user_rev != user_hidden_rev;
        self.source.1 = sheet.cell_revision();
        self.source.2 = doc_gen;
        self.effective_range = new_effective;
        self.hidden_rows_user_rev = user_hidden_rev;
        let updated = FilterColumn::new(sheet, new_effective, self.col);
        let allowed = filter.allows.get(&self.col);
        // 级联列表依赖其他列、同表活跃筛选、单元格、样式与手动隐藏行，不能只比较当前列的页。
        let other_active = Self::has_other_active_filter(sheet, filter, new_effective, self.col);
        let has_user_hidden = new_effective.2 > new_effective.0
            && sheet
                .hidden_rows_user
                .intersects_range(new_effective.0 + 1, new_effective.2);
        if !self.use_cascading
            && !other_active
            && !has_user_hidden
            && !effective_changed
            && !user_hidden_changed
            && sheet.cf.blocks.is_empty()
            && self.column_snapshot.same_pages(&updated)
            && self.initial_allows.as_deref() == allowed
        {
            return true;
        }
        self.column_snapshot = updated;
        self.initial_allows = allowed.cloned().map(Arc::new);
        self.use_cascading = new_effective.2.saturating_sub(new_effective.0) <= 100_000
            || other_active
            || has_user_hidden;
        self.prepare_styled_choices_in(sheet, filter, styles, sys, wb);
        true
    }

    fn prepare_choices(&mut self) {
        self.cancel_load.store(true, Ordering::Relaxed);
        self.cancel_load = Arc::default();
        let column = self.column_snapshot.clone();
        let allows = self.initial_allows.clone();
        let changes = self.changed_choices.clone();
        let bulk_draft = self.list.bulk_draft;
        let wake = self.list.wake.clone();
        let cancel = self.cancel_load.clone();
        let prepare = move || Choices::prepare(column, allows.as_deref(), &changes, bulk_draft, &cancel);
        let range = self.effective_range;
        if range.2.saturating_sub(range.0) <= 2048 {
            if let Some(mut list) = prepare() {
                list.wake = wake;
                list.preserve_ui_state(&self.list);
                self.list = list;
            }
            self.loading = None;
        } else {
            let (tx, rx) = std::sync::mpsc::channel();
            crate::bg_gate::spawn_named("cellan-filter-choices", move || {
                if let Some(mut list) = prepare() {
                    list.wake = wake.clone();
                    if tx.send(list).is_ok() {
                        if let Some(ctx) = wake {
                            ctx.request_repaint();
                        }
                    }
                }
            });
            self.loading = Some(rx);
        }
    }
    fn prepare_choices_styled(
        &mut self,
        styles: &sheetcore::style::StyleTable,
        sys: sheetcore::model::DateSystem,
    ) {
        self.cancel_load.store(true, Ordering::Relaxed);
        self.cancel_load = Arc::default();
        let column = self.column_snapshot.clone();
        let allows = self.initial_allows.clone();
        let changes = self.changed_choices.clone();
        let bulk_draft = self.list.bulk_draft;
        let wake = self.list.wake.clone();
        let cancel = self.cancel_load.clone();
        let range = self.source.3;
        if range.2.saturating_sub(range.0) <= 2048 || wake.is_none() {
            if let Some(mut list) = Choices::prepare_styled(
                column,
                styles,
                sys,
                allows.as_deref(),
                &changes,
                bulk_draft,
                &cancel,
            ) {
                list.wake = wake;
                list.preserve_ui_state(&self.list);
                self.list = list;
            }
            self.loading = None;
        } else {
            let styles = styles.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            crate::bg_gate::spawn_named("cellan-filter-choices", move || {
                if let Some(mut list) = Choices::prepare_styled(
                    column,
                    &styles,
                    sys,
                    allows.as_deref(),
                    &changes,
                    bulk_draft,
                    &cancel,
                ) {
                    list.wake = wake.clone();
                    if tx.send(list).is_ok() {
                        if let Some(ctx) = wake {
                            ctx.request_repaint();
                        }
                    }
                }
            });
            self.loading = Some(rx);
        }
    }
}

impl Drop for FilterPopup {
    fn drop(&mut self) {
        self.cancel_load.store(true, Ordering::Relaxed);
    }
}

// ===== 零堆分配 + 多核加速筛选隐藏行求值器（替代百万行逐格 `Value::display()`） =====

pub(crate) struct CompiledAllows<'a> {
    col: u32,
    matcher: sheetcore::sort_filter::AllowsMatcher<'a>,
    allows_empty: bool,
    allows_true: bool,
    allows_false: bool,
    merges: ColMergeIndex,
}

impl<'a> CompiledAllows<'a> {
    pub(crate) fn new(col: u32, set: &'a HashSet<String>, merges: ColMergeIndex) -> Self {
        let matcher = sheetcore::sort_filter::AllowsMatcher::new(set);
        let allows_empty = matcher.allows_empty();
        let allows_true = matcher.allows_true();
        let allows_false = matcher.allows_false();
        Self {
            col,
            matcher,
            allows_empty,
            allows_true,
            allows_false,
            merges,
        }
    }

    #[inline]
    pub(crate) fn matches_value(&self, value: Option<&sheetcore::Value>) -> bool {
        let Some(v) = value else {
            return self.allows_empty;
        };
        match v {
            sheetcore::Value::Empty => self.allows_empty,
            sheetcore::Value::Text(s) => self.matcher.matches_str(s.as_ref()),
            sheetcore::Value::Bool(b) => {
                if *b {
                    self.allows_true
                } else {
                    self.allows_false
                }
            }
            sheetcore::Value::Error(e) => self.matcher.matches_str(e.text()),
            sheetcore::Value::Number(n) => self.matcher.matches_f64(*n),
        }
    }

    #[inline]
    pub(crate) fn matches_cell(&self, cell: Option<&sheetcore::Cell>) -> bool {
        self.matches_value(cell.map(|c| &c.value))
    }
}

// 选区统计也会单独求值。它必须和工作表使用同一个条件判断器，
// 包括所有行都可见、因而没有缓存隐藏行的情况。
struct CompiledCriterion {
    col: u32,
    matcher: sheetcore::sort_filter::CompiledCriterion,
    empty_passes: bool,
    merges: ColMergeIndex,
}

impl CompiledCriterion {
    fn new(col: u32, raw: &Criterion, merges: ColMergeIndex) -> Self {
        let matcher = sheetcore::sort_filter::CompiledCriterion::new(raw);
        let empty_passes = matcher.matches_value(&sheetcore::Value::Empty);
        Self { col, matcher, empty_passes, merges }
    }

    #[inline]
    fn matches_value(&self, value: Option<&sheetcore::Value>) -> bool {
        value.map_or(self.empty_passes, |v| self.matcher.matches_value(v))
    }
}

pub(crate) struct CompiledFilter<'a> {
    pub(crate) range: (u32, u32, u32, u32),
    allows: Vec<CompiledAllows<'a>>,
    criteria: Vec<CompiledCriterion>,
    blank_row_hidden: bool,
    merge_max_row: u32,
}

impl<'a> CompiledFilter<'a> {
    pub(crate) fn new(sheet: &Sheet, f: &'a Filter) -> Self {
        let (fr1, fc1, fr2, fc2) = f.range;
        let allows: Vec<_> = f
            .allows
            .iter()
            .filter(|&(&c, _)| c >= fc1 && c <= fc2)
            .map(|(&c, s)| CompiledAllows::new(c, s, ColMergeIndex::for_col(sheet, fr1, fr2, c)))
            .collect();
        let criteria: Vec<_> = f
            .criteria
            .iter()
            .filter(|&(&c, _)| c >= fc1 && c <= fc2)
            .map(|(&c, cr)| CompiledCriterion::new(c, cr, ColMergeIndex::for_col(sheet, fr1, fr2, c)))
            .collect();
        let blank_row_hidden = allows.iter().any(|a| !a.allows_empty)
            || criteria.iter().any(|c| !c.empty_passes);
        let merge_max_row = allows
            .iter()
            .map(|a| a.merges.max_row())
            .chain(criteria.iter().map(|c| c.merges.max_row()))
            .max()
            .unwrap_or(0);
        Self {
            range: f.range,
            allows,
            criteria,
            blank_row_hidden,
            merge_max_row,
        }
    }

    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        !self.allows.is_empty() || !self.criteria.is_empty()
    }

    #[inline]
    pub(crate) fn row_hidden(&self, sheet: &Sheet, r: u32) -> bool {
        if r <= self.range.0 || r > self.range.2 {
            return false;
        }
        for a in &self.allows {
            let (er, ec) = a.merges.resolve(r, a.col);
            let val = sheet.get_view(er, ec).map(|v| v.value());
            if !a.matches_value(val.as_deref()) {
                return true;
            }
        }
        for c in &self.criteria {
            let (er, ec) = c.merges.resolve(r, c.col);
            let val = sheet.get_view(er, ec).map(|v| v.value());
            if !c.matches_value(val.as_deref()) {
                return true;
            }
        }
        false
    }
}

/// 高性能筛选隐藏行求值：零 `Value::display()` 堆分配 + 空行带短路 + 大范围多核并行分块，直接输出合并闭区间 `HiddenIndices`（零百万级 `HashSet` 分配）。
pub(crate) fn compute_filter_hidden_fast(
    sheet: &Sheet,
    f: &Filter,
) -> sheetcore::layout::HiddenIndices {
    let compiled = CompiledFilter::new(sheet, f);
    if !compiled.is_active() || f.range.2 <= f.range.0 {
        return sheetcore::layout::HiddenIndices::default();
    }
    let start_r = f.range.0 + 1;
    let mut end_r = f.range.2;
    let mut used_max_r = sheet.used_bounds().map(|(_, _, r2, _)| r2).unwrap_or(f.range.0);
    if !sheet.merges.is_empty() && end_r > used_max_r.saturating_add(64) {
        for &(mr1, _, mr2, _) in &sheet.merges {
            if mr1 > f.range.0 && mr1 <= end_r {
                used_max_r = used_max_r.max(mr2.min(end_r));
            }
        }
    }
    if end_r > used_max_r.saturating_add(64) {
        end_r = used_max_r.saturating_add(1).min(end_r);
    }
    if start_r > end_r {
        return sheetcore::layout::HiddenIndices::default();
    }
    let scan_end = end_r.min(used_max_r.max(compiled.merge_max_row));

    #[inline]
    fn push_run(runs: &mut Vec<(u32, u32)>, r: u32) {
        if let Some(last) = runs.last_mut()
            && r == last.1 + 1
        {
            last.1 = r;
        } else {
            runs.push((r, r));
        }
    }

    let mut runs: Vec<(u32, u32)> = if start_r > scan_end {
        Vec::new()
    } else if scan_end - start_r < 32_768 {
        let mut v = Vec::new();
        for r in start_r..=scan_end {
            if compiled.row_hidden(sheet, r) {
                push_run(&mut v, r);
            }
        }
        v
    } else {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 8))
            .unwrap_or(4);
        let total = (scan_end - start_r + 1) as usize;
        let chunk = total.div_ceil(workers);
        let parts: Vec<Vec<(u32, u32)>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for w in 0..workers {
                let lo = start_r + (w * chunk) as u32;
                if lo > scan_end {
                    break;
                }
                let hi = (lo + chunk as u32 - 1).min(scan_end);
                let comp = &compiled;
                handles.push(s.spawn(move || {
                    let mut local = Vec::new();
                    for r in lo..=hi {
                        if comp.row_hidden(sheet, r) {
                            push_run(&mut local, r);
                        }
                    }
                    local
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_default())
                .collect()
        });
        let cap: usize = parts.iter().map(|p| p.len()).sum();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(cap + 1);
        for p in parts {
            for (lo, hi) in p {
                if let Some(last) = merged.last_mut()
                    && lo == last.1 + 1
                {
                    last.1 = hi;
                } else {
                    merged.push((lo, hi));
                }
            }
        }
        merged
    };

    let tail_start = scan_end.saturating_add(1).max(start_r);
    if compiled.blank_row_hidden && tail_start <= end_r {
        if let Some(last) = runs.last_mut()
            && tail_start == last.1 + 1
        {
            last.1 = end_r;
        } else {
            runs.push((tail_start, end_r));
        }
    }
    sheetcore::layout::HiddenIndices::from_intervals(runs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::sort_filter::CmpOp;

    fn add_filter_table(sheet: &mut Sheet, name: &str, filter: Filter) {
        let range = filter.range;
        sheet.tables.push(sheetcore::table::Table {
            name: name.into(),
            display: name.into(),
            range,
            columns: (range.1..=range.3).map(|col| format!("Column{col}")).collect(),
            filter: Some(Box::new(filter)),
            ..Default::default()
        });
    }

    #[test]
    fn table_filter_popup_counts_only_its_other_columns_and_undo_preserves_neighbor() {
        let _env = crate::test_env::TestEnv::new("neighbor-table-popup");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let sh = app.wb.sheet_mut(0);
        for (r, row) in [
            ["left", "id", "right", "city"],
            ["yes", "1", "yes", "north"],
            ["no", "2", "yes", "south"],
            ["yes", "3", "no", "north"],
            ["yes", "4", "yes", "east"],
        ].into_iter().enumerate() {
            for (c, text) in row.into_iter().enumerate() {
                sh.set(r as u32, c as u32, Cell { value: Value::Text(text.into()), formula: None });
            }
        }
        let mut left = Filter::new(0, 0, 4, 1);
        left.allows.insert(0, ["yes".to_string()].into_iter().collect());
        let mut right = Filter::new(0, 2, 4, 3);
        right.allows.insert(2, ["yes".to_string()].into_iter().collect());
        add_filter_table(sh, "Left", left.clone());
        add_filter_table(sh, "Right", right.clone());
        app.recalc_filter_hidden();
        let before = app.wb.sheet(0).hidden_rows.clone();
        assert!(before.contains(&2) && before.contains(&3) && !before.contains(&1) && !before.contains(&4));
        // Keep the active selection in the other table while committing the popup.
        // Sibling active filter on Left hides row 2 ("south"), so Right's dropdown excludes "south".
        app.sel = (0, 0);
        app.dialogs.data.filter_popup = FilterPopup::open_for_range(
            app.wb.sheet(0), &app.wb.styles, app.wb.date_system, app.doc_gen,
            right.range, 3, egui::pos2(80.0, 60.0), Some(ctx.clone()),
        );
        let list = &app.dialogs.data.filter_popup.as_ref().unwrap().list;
        assert_eq!(list.total_rows, 2);
        assert_eq!(list.items, vec![("east".to_string(), true), ("north".to_string(), true)]);
        assert_eq!(list.counts, vec![1, 1]);
        let run = |app: &mut SheetApp, events| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024., 720.))),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| app.filter_dialog(ctx));
        };
        run(&mut app, vec![]);
        run(&mut app, vec![]);
        run(&mut app, vec![egui::Event::Text("east".into())]);
        run(&mut app, vec![egui::Event::Key {
            key: egui::Key::Enter, physical_key: None, pressed: true,
            repeat: false, modifiers: egui::Modifiers::NONE,
        }]);
        assert!(app.dialogs.data.filter_popup.is_none());
        let sh = app.wb.sheet(0);
        assert_eq!(sh.filter_for_range(left.range), Some(&left));
        let applied = sh.filter_for_range(right.range).unwrap();
        assert_eq!(applied.allows.get(&2), right.allows.get(&2));
        assert!(applied.allows[&3].contains("east") && !applied.allows[&3].contains("north"));
        assert!((1..=3).all(|r| sh.hidden_rows.contains(&r)) && !sh.hidden_rows.contains(&4));
        assert!(app.apply_undo(false));
        let sh = app.wb.sheet(0);
        assert_eq!(sh.filter_for_range(left.range), Some(&left));
        assert_eq!(sh.filter_for_range(right.range), Some(&right));
        assert_eq!(sh.hidden_rows, before);
    }

    #[test]
    fn table_filter_date_draft_survives_neighbor_refresh_and_tracks_new_dates() {
        let _env = crate::test_env::TestEnv::new("date-filter-neighbor-refresh");
        for last in [4, 2050] {
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            let sys = app.wb.date_system;
            let date_style = app.wb.styles.intern(sheetcore::style::CellStyle {
                format: "yyyy-mm-dd".into(), ..Default::default()
            });
            let day = |d| Cell {
                value: Value::Number(sheetcore::formula::functions::date_to_serial_in(sys, 2026, 7, d).unwrap()),
                formula: None,
            };
            let sh = app.wb.sheet_mut(0);
            let left = (0, 0, last, 0);
            let right = (0, 1, 4, 1);
            add_filter_table(sh, "Dates", Filter::new(0, 0, last, 0));
            add_filter_table(sh, "Neighbor", Filter::new(0, 1, 4, 1));
            for r in 1..=2 {
                sh.set(r, 0, day(r));
                sh.set_style(r, 0, date_style);
            }
            for (r, text) in [(1, "keep"), (2, "keep"), (3, "keep"), (4, "hide")] {
                sh.set(r, 1, Cell { value: Value::Text(text.into()), formula: None });
            }
            app.dialogs.data.filter_popup = FilterPopup::open_for_range(
                app.wb.sheet(0), &app.wb.styles, sys, app.doc_gen, left, 0,
                egui::pos2(60., 60.), Some(ctx.clone()),
            );
            let run = |app: &mut SheetApp, events| {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024., 720.))),
                    events,
                    ..Default::default()
                };
                let _ = ctx.run(input, |ctx| app.filter_dialog(ctx));
            };
            let refresh = |app: &mut SheetApp| {
                let start = std::time::Instant::now();
                loop {
                    run(app, vec![]);
                    let popup = app.dialogs.data.filter_popup.as_ref().unwrap();
                    if popup.loading.is_none() && popup.meta.is_some() { break; }
                    assert!(start.elapsed() < std::time::Duration::from_secs(10));
                    std::thread::yield_now();
                }
            };
            refresh(&mut app);
            let popup = app.dialogs.data.filter_popup.as_mut().unwrap();
            assert!(popup.date_selected.remove(&(2026, 7, 1)));
            assert!(popup.list.date_include_blanks);
            popup.list.date_include_blanks = false;
            // A collaborator changes only the neighboring table while this draft is open.
            app.wb.sheet_mut(0).filter_for_range_mut(right).unwrap().allows
                .insert(1, ["keep".to_owned()].into_iter().collect());
            app.recalc_filter_hidden();
            app.doc_gen = app.doc_gen.wrapping_add(1);
            refresh(&mut app);
            let popup = app.dialogs.data.filter_popup.as_ref().unwrap();
            assert_eq!(popup.date_selected, [(2026, 7, 2)].into_iter().collect());
            assert!(!popup.list.date_include_blanks);
            // A new day follows the committed default, while both edits remain unchecked.
            let sh = app.wb.sheet_mut(0);
            sh.set(3, 0, day(3));
            sh.set_style(3, 0, date_style);
            refresh(&mut app);
            let popup = app.dialogs.data.filter_popup.as_ref().unwrap();
            assert_eq!(popup.date_selected, [(2026, 7, 2), (2026, 7, 3)].into_iter().collect());
            assert!(!popup.list.date_include_blanks);
            run(&mut app, vec![egui::Event::Key {
                key: egui::Key::Enter, physical_key: None, pressed: true,
                repeat: false, modifiers: egui::Modifiers::NONE,
            }]);
            assert!(app.dialogs.data.filter_popup.is_none());
            let sh = app.wb.sheet(0);
            assert!(sh.hidden_rows.contains(&1) && sh.hidden_rows.contains(&4));
            assert!(!sh.hidden_rows.contains(&2) && !sh.hidden_rows.contains(&3));
            assert!(!sh.filter_for_range(left).unwrap().allows.contains_key(&0));
            assert!(sh.filter_for_range(right).unwrap().allows[&1].contains("keep"));
        }
    }

    #[test]
    fn table_filter_popup_async_refresh_never_switches_to_another_header_in_same_column() {
        let _env = crate::test_env::TestEnv::new("stacked-table-popup");
        let mut sheet = Sheet::new("Stacked");
        let styles = sheetcore::style::StyleTable::new();
        let sys = sheetcore::model::DateSystem::D1900;
        sheet.filter = Some(Filter::new(0, 0, 3, 1));
        let mut lower = Filter::new(5, 0, 3000, 1);
        let range = lower.range;
        lower.allows.insert(0, ["keep".to_string()].into_iter().collect());
        add_filter_table(&mut sheet, "Lower", lower);
        let text = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
        sheet.set(1, 1, text("upper"));
        sheet.set(6, 0, text("keep"));
        sheet.set(6, 1, text("lower"));
        let mut popup = FilterPopup::open_for_range(
            &sheet, &styles, sys, 0, range, 1, egui::Pos2::ZERO, Some(egui::Context::default()),
        ).unwrap();
        let first_read = popup.cancel_load.clone();
        sheet.set(6, 1, text("edited"));
        assert!(popup.refresh_source(&sheet, 1, &styles, sys));
        assert!(first_read.load(Ordering::Relaxed));
        let list = popup.loading.take().unwrap().recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        assert_eq!(list.items, vec![("edited".to_string(), true)]);
        assert_eq!(list.total_rows, 1);
        sheet.tables[0].name = "Replacement".into();
        assert!(!popup.refresh_source(&sheet, 1, &styles, sys));
        sheet.tables[0].name = "Lower".into();
        sheet.tables[0].filter = None;
        assert!(!popup.refresh_source(&sheet, 1, &styles, sys));
        assert!(sheet.filter.is_some());
    }

    #[test]
    fn table_filter_cell_actions_enable_the_selected_table_and_undo_restores_disabled_dropdown() {
        let _env = crate::test_env::TestEnv::new("cell-filter-stacked");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let style = app.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some([255, 242, 204]), color: [192, 0, 0], ..Default::default()
        });
        let sh = app.wb.sheet_mut(0);
        let mut upper = Filter::new(0, 0, 2, 0);
        upper.allows.insert(0, ["A".to_string()].into_iter().collect());
        add_filter_table(sh, "Upper", upper.clone());
        sh.filter = sh.tables[0].filter.take().map(|f| *f);
        let lower = (4, 0, 6, 0);
        add_filter_table(sh, "Lower", Filter::new(4, 0, 6, 0));
        sh.tables[1].filter = None;
        for (r, text) in [(0, "Key"), (1, "A"), (2, "B"), (4, "Key"), (5, "C"), (6, "D")] {
            sh.set(r, 0, Cell { value: Value::Text(text.into()), formula: None });
        }
        sh.set_style(5, 0, style);
        app.recalc_filter_hidden();
        let before = app.wb.sheet(0).hidden_rows.clone();
        for action in [SheetApp::filter_by_cell_value, SheetApp::filter_by_cell_fill_color, SheetApp::filter_by_cell_font_color] {
            app.sel = (5, 0);
            app.sel_end = app.sel;
            assert!(!app.ctl_state("DataFilter").checked);
            assert!(!app.ctl_state("FilterClear").enabled);
            action(&mut app);
            assert!(app.ctl_state("DataFilter").checked);
            assert!(app.ctl_state("FilterClear").enabled);
            let sh = app.wb.sheet(0);
            assert_eq!(sh.filter_for_range(upper.range), Some(&upper));
            assert!(sh.filter_for_range(lower).unwrap().has_any_active());
            assert!(sh.hidden_rows.contains(&2) && sh.hidden_rows.contains(&6));
            assert!(!sh.hidden_rows.contains(&5));
            assert!(app.apply_undo(false));
            let sh = app.wb.sheet(0);
            assert_eq!(sh.filter_for_range(upper.range), Some(&upper));
            assert!(sh.filter_for_range(lower).is_none());
            assert_eq!(sh.hidden_rows, before);
        }
    }

    #[test]
    fn table_filter_cell_action_separates_legacy_filter_only_for_disjoint_plain_range() {
        let _env = crate::test_env::TestEnv::new("cell-filter-plain");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let sh = app.wb.sheet_mut(0);
        let table = Filter::new(0, 0, 2, 0);
        add_filter_table(sh, "Left", table.clone());
        sh.filter = sh.tables[0].filter.take().map(|f| *f);
        for c in [0, 1, 3] {
            for (r, text) in [(0, "Key"), (1, "A"), (2, "B")] {
                sh.set(r, c, Cell { value: Value::Text(text.into()), formula: None });
            }
        }
        app.sel = (1, 1);
        app.sel_end = app.sel;
        app.filter_by_cell_value();
        assert_eq!(app.wb.sheet(0).filter.as_ref(), Some(&table));
        assert!(app.wb.sheet(0).hidden_rows.is_empty());
        app.sel = (1, 3);
        app.sel_end = app.sel;
        app.filter_by_cell_value();
        let sh = app.wb.sheet(0);
        assert_eq!(sh.filter.as_ref().unwrap().range, (0, 3, 2, 3));
        assert_eq!(sh.filter_for_range(table.range), Some(&table));
        assert!(sh.hidden_rows.contains(&2));
        assert!(app.apply_undo(false));
        let sh = app.wb.sheet(0);
        assert!(sh.filter.is_none());
        assert_eq!(sh.filter_for_range(table.range), Some(&table));
        assert!(sh.hidden_rows.is_empty());
    }

    #[test]
    fn table_filter_advanced_in_place_retains_neighbor_hidden_rows_and_undo() {
        let _env = crate::test_env::TestEnv::new("advanced-filter-neighbor");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let sh = app.wb.sheet_mut(0);
        let mut left = Filter::new(0, 0, 2, 0);
        left.allows.insert(0, ["A".to_string()].into_iter().collect());
        add_filter_table(sh, "Left", left.clone());
        add_filter_table(sh, "Right", Filter::new(0, 1, 2, 1));
        for (r, c, text) in [(0, 0, "Key"), (1, 0, "A"), (2, 0, "B"),
            (0, 1, "City"), (1, 1, "north"), (2, 1, "south"), (0, 3, "City"), (1, 3, "south")]
        {
            sh.set(r, c, Cell { value: Value::Text(text.into()), formula: None });
        }
        app.recalc_filter_hidden();
        let before = app.wb.sheet(0).hidden_rows.clone();
        app.sel = (1, 1);
        app.sel_end = app.sel;
        app.open_adv_filter_dialog();
        let mut dlg = app.dialogs.data.adv_filter_dlg.take().unwrap();
        assert_eq!(dlg.list_range, "B1:B3");
        dlg.criteria_range = "D1:D2".into();
        app.apply_adv_filter_dlg(&dlg).unwrap();
        let sh = app.wb.sheet(0);
        assert!(sh.hidden_rows.contains(&1) && sh.hidden_rows.contains(&2));
        assert_eq!(sh.filter_for_range(left.range), Some(&left));
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).hidden_rows, before);
    }

    #[test]
    fn table_filter_sort_does_not_expand_into_adjacent_table_or_total_row() {
        let _env = crate::test_env::TestEnv::new("table-popup-sort");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let sh = app.wb.sheet_mut(0);
        add_filter_table(sh, "Left", Filter::new(0, 0, 2, 0));
        add_filter_table(sh, "Right", Filter::new(0, 1, 2, 1));
        sh.tables[1].range.2 = 3;
        sh.tables[1].totals_row = true;
        for (r, c, text) in [(0, 0, "ID"), (1, 0, "1"), (2, 0, "2"), (0, 1, "Name"),
            (1, 1, "B"), (2, 1, "A"), (3, 1, "0-total")]
        {
            sh.set(r, c, Cell { value: Value::Text(text.into()), formula: None });
        }
        app.sort_filter_range((0, 1, 2, 1), 1, true);
        assert!(app.dialogs.data.sort_warn_dlg.is_none());
        assert_eq!(app.wb.display_cell(0, 0, 1), "Name");
        assert_eq!(app.wb.display_cell(0, 1, 1), "A");
        assert_eq!(app.wb.display_cell(0, 2, 1), "B");
        assert_eq!(app.wb.display_cell(0, 3, 1), "0-total");
        assert_eq!(app.wb.display_cell(0, 1, 0), "1");
        assert_eq!(app.wb.display_cell(0, 2, 0), "2");
    }

    #[test]
    fn popup_keeps_checked_drafts_on_source_changes_and_cancels_superseded_reads() {
        let mut sheet = Sheet::new("Data");
        let text = |s: &str| Cell {
            value: Value::Text(s.into()),
            formula: None,
        };
        sheet.set(1, 0, text("A"));
        sheet.filter = Some(sheetcore::sort_filter::Filter::new(0, 0, 3, 0));
        let mut popup = FilterPopup::open(&sheet, 0, 0, egui::Pos2::ZERO).unwrap();
        Arc::make_mut(&mut popup.changed_choices).insert("A".into(), false);
        let index = popup.list.items.iter().position(|(v, _)| v == "A").unwrap();
        popup.list.items[index].1 = false;
        sheet.set(1, 1, text("unrelated"));
        let old = popup.cancel_load.clone();
        let styles = sheetcore::style::StyleTable::new();
        let sys = sheetcore::model::DateSystem::D1900;
        assert!(popup.refresh_source(&sheet, 1, &styles, sys));
        assert!(Arc::ptr_eq(&old, &popup.cancel_load));
        sheet.set(2, 0, text("B"));
        assert!(popup.refresh_source(&sheet, 2, &styles, sys));
        assert!(old.load(Ordering::Relaxed));
        assert!(popup.list.items.contains(&("A".into(), false)));
        assert!(popup.list.items.contains(&("B".into(), true)));
        sheet.filter.as_mut().unwrap().range.2 = 100_000;
        assert!(!popup.refresh_source(&sheet, 3, &styles, sys));
        let popup = FilterPopup::open(&sheet, 3, 0, egui::Pos2::ZERO).unwrap();
        let flag = popup.cancel_load.clone();
        assert!(popup.loading.is_some());
        drop(popup);
        assert!(flag.load(Ordering::Relaxed));
    }

    #[test]
    fn large_filter_popup_cascades_past_200k_and_refreshes_other_column_changes() {
        let _env = crate::test_env::TestEnv::new("large-filter-popup-cascade");
        let ctx = egui::Context::default();
        let mut sheet = Sheet::new("Data");
        let styles = sheetcore::style::StyleTable::new();
        let sys = sheetcore::model::DateSystem::D1900;
        let last = 200_003;
        let text = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
        for r in 1..=last {
            sheet.set(r, 0, Cell {
                value: Value::Number(if r == 1 || r == last { 1.0 } else { 0.0 }),
                formula: None,
            });
        }
        for r in [1, 100_001, last] {
            sheet.set(r, 1, text("east"));
        }
        let mut filter = Filter::new(0, 0, last, 1);
        filter.allows.insert(1, ["east".to_owned()].into_iter().collect());
        assert!(!filter.has_active_except_col(1));
        sheet.filter = Some(filter);
        let mut popup = FilterPopup::open_with_styles(
            &sheet, &styles, sys, 0, 1, egui::Pos2::ZERO, Some(ctx),
        ).unwrap();
        assert!(!popup.use_cascading);
        let load = |popup: &mut FilterPopup| {
            let rx = popup.loading.take().unwrap();
            popup.list = rx.recv_timeout(std::time::Duration::from_secs(30)).unwrap();
            popup.list.sync_search("east");
        };
        load(&mut popup);
        assert_eq!(popup.list.preview_apply_rows(), 3);
        sheet.filter.as_mut().unwrap().allows.insert(0, ["1".to_owned()].into_iter().collect());
        assert!(popup.refresh_source(&sheet, 1, &styles, sys));
        assert!(popup.use_cascading);
        load(&mut popup);
        assert_eq!(popup.list.preview_apply_rows(), 2);
        assert_eq!(popup.list.total_rows, 2);

        Arc::make_mut(&mut popup.changed_choices).insert("east".into(), false);
        sheet.set(1, 0, text("no"));
        assert!(popup.refresh_source(&sheet, 2, &styles, sys));
        load(&mut popup);
        assert_eq!(popup.list.preview_apply_rows(), 1);
        assert_eq!(popup.list.checked_rows_total, 0);
        sheet.filter.as_mut().unwrap().allows.remove(&0);
        assert!(popup.refresh_source(&sheet, 3, &styles, sys));
        assert!(!popup.use_cascading);
        load(&mut popup);
        assert_eq!(popup.list.preview_apply_rows(), 3);
    }

    #[test]
    fn filter_snapshot_preserves_blank_numeric_order_and_checked_search_results() {
        let mut sheet = Sheet::new("Filter");
        for (r, v) in [
            (2, "10"),
            (3, "2"),
            (270, "2"),
            (300, "apple"),
            (301, "Apricot"),
        ] {
            sheet.set(
                r,
                1,
                Cell {
                    value: Value::Text(v.into()),
                    formula: None,
                },
            );
        }
        let column = FilterColumn::new(&sheet, (0, 0, 1_048_575, 1), 1);
        sheet.remove(301, 1);
        let mut choices = Choices::prepare(
            column,
            Some(&["2".to_string(), "Apricot".into()].into_iter().collect()),
            &HashMap::new(),
            None,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(!choices.numeric);
        assert_eq!(
            choices.items,
            [
                ("", false),
                ("2", true),
                ("10", false),
                ("Apricot", true),
                ("apple", false)
            ]
            .map(|(s, on)| (s.to_string(), on))
        );
        choices.search("AP");
        assert_eq!(choices.shown, [3, 4]);
        assert_eq!(choices.checked, 1);
        choices.search("apr");
        assert_eq!(choices.shown, [3]);
        assert_eq!(choices.checked, 1);
        choices.search("none");
        assert!(choices.shown.is_empty());
        choices.search("");
        assert_eq!(choices.checked, 2);
        let numeric = FilterColumn::new(&sheet, (0, 1, 299, 1), 1);
        assert!(
            Choices::prepare(numeric, None, &HashMap::new(), None, &AtomicBool::new(false))
                .unwrap()
                .numeric
        );
    }

    #[test]
    fn filter_value_header_actions_match_counts_search_and_refreshed_source() {
        let mut sheet = Sheet::new("Choices");
        for (row, key) in [(1, "East"), (2, "east"), (3, "Eel"), (4, "West")] {
            sheet.set(row, 0, Cell { value: Value::Text(key.into()), formula: None });
        }
        let cancel = AtomicBool::new(false);
        let mut changes = Arc::new(HashMap::new());
        let column = FilterColumn::new(&sheet, (0, 0, 6, 0), 0);
        let mut list = Choices::prepare(column, None, &changes, None, &cancel).unwrap();
        list.apply_choice_action(ChoiceAction::Duplicates, &mut changes);
        assert_eq!((list.preview_apply_count(), list.preview_apply_rows()), (2, 4));
        list.apply_choice_action(ChoiceAction::Invert, &mut changes);
        assert_eq!((list.preview_apply_count(), list.preview_apply_rows()), (2, 2));
        assert!(changes.is_empty(), "bulk selection should not clone every value");

        sheet.set(5, 0, Cell { value: Value::Text("West".into()), formula: None });
        let column = FilterColumn::new(&sheet, (0, 0, 6, 0), 0);
        let mut list = Choices::prepare(column, None, &changes, list.bulk_draft, &cancel).unwrap();
        // West now repeats and only one blank remains.
        assert_eq!((list.preview_apply_count(), list.preview_apply_rows()), (2, 2));
        assert!(list.item_checked(list.items.iter().position(|(v, _)| v.is_empty()).unwrap()));
        list.sync_search("e");
        list.apply_choice_action(ChoiceAction::Unique, &mut changes);
        assert_eq!((list.preview_apply_count(), list.preview_apply_rows()), (1, 1));
        list.add_search_to_selection = true;
        list.apply_choice_action(ChoiceAction::Invert, &mut changes);
        assert_eq!((list.preview_apply_count(), list.preview_apply_rows()), (3, 5));
        sheet.set(1, 0, Cell { value: Value::Text("EAST".into()), formula: None });
        sheet.set(3, 0, Cell { value: Value::Text("eel".into()), formula: None });
        let column = FilterColumn::new(&sheet, (0, 0, 6, 0), 0);
        let mut refreshed = Choices::prepare(column, None, &changes, list.bulk_draft, &cancel).unwrap();
        refreshed.preserve_ui_state(&list);
        assert_eq!((refreshed.preview_apply_count(), refreshed.preview_apply_rows()), (3, 5));
        let (allowed, all, count) = refreshed.into_allowed_set_for_apply("e");
        assert!(!all);
        assert_eq!(count, 3);
        assert_eq!(allowed.iter().map(|s| s.to_lowercase()).collect::<HashSet<_>>(),
                   ["", "east", "west"].into_iter().map(str::to_owned).collect());
    }

    #[test]
    fn select_all_uses_inversion_set_and_fast_filter_matches_reference() {
        let mut sheet = Sheet::new("MillionFast");
        for r in 1..=200u32 {
            sheet.set(
                r,
                0,
                Cell {
                    value: if r % 3 == 0 {
                        Value::Number(r as f64)
                    } else {
                        Value::Text(format!("ID-{r}").into())
                    },
                    formula: None,
                },
            );
        }
        let mut f = Filter::new(0, 0, 500, 0);
        f.allows.insert(
            0,
            ["3".to_string(), "ID-4".to_string(), "".to_string()]
                .into_iter()
                .collect(),
        );
        assert_eq!(compute_filter_hidden_fast(&sheet, &f), f.hidden_rows(&sheet));
        f.allows.clear();
        f.criteria.insert(0, Criterion::between("10", "50"));
        assert_eq!(compute_filter_hidden_fast(&sheet, &f), f.hidden_rows(&sheet));

        // Verify O(1) bulk override + sparse toggle produces exact allowed set
        let col = FilterColumn::new(&sheet, (0, 0, 200, 0), 0);
        let mut choices =
            Choices::prepare(col, None, &HashMap::new(), None, &AtomicBool::new(false)).unwrap();
        choices.default_override = Some(false);
        choices.toggled.insert(1);
        choices.checked_total = 1;
        let expected = choices.items[1].0.clone();
        let allowed = choices.into_allowed_set();
        assert_eq!(allowed, [expected].into_iter().collect());
    }

    #[test]
    fn filter_popup_renders_item_counts_search_totals_and_date_counts() {
        let _env = crate::test_env::TestEnv::new("filter-item-counts-ui");
        assert_eq!(ui_kit::format_count(0), "0");
        assert_eq!(ui_kit::format_count(999), "999");
        assert_eq!(ui_kit::format_count(1_000), "1,000");
        assert_eq!(ui_kit::format_count(12_345), "12,345");
        assert_eq!(ui_kit::format_count(1_048_575), "1,048,575");

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let amt_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "#,##0.00".into(),
            ..Default::default()
        });
        let date_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("客户".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("已付供应商款".into()), formula: None });
            sh.set(0, 2, Cell { value: Value::Text("日期".into()), formula: None });
            let rows: [(&str, Option<f64>, f64); 6] = [
                ("A", Some(20_000.0), 45_658.0), // 2025-01-01
                ("A", Some(20_000.0), 45_658.0), // 2025-01-01
                ("A", Some(18_362.4), 45_659.0), // 2025-01-02
                ("B", Some(20_000.0), 45_658.0), // 2025-01-01
                ("A", None, 45_689.0),           // 2025-02-01
                ("B", None, 45_689.0),           // 2025-02-01
            ];
            for (i, (cust, amt, serial)) in rows.into_iter().enumerate() {
                let r = (i + 1) as u32;
                sh.set(r, 0, Cell { value: Value::Text(cust.into()), formula: None });
                if let Some(n) = amt {
                    sh.set(r, 1, Cell { value: Value::Number(n), formula: None });
                    sh.set_style(r, 1, amt_sid);
                }
                sh.set(r, 2, Cell { value: Value::Number(serial), formula: None });
                sh.set_style(r, 2, date_sid);
            }
            sh.filter = Some(Filter::new(0, 0, 6, 2));
        }

        // 1. 无其他列筛选：金额列共有 6 行（空白 2、18,362.40 共 1、20,000.00 共 3）
        app.dialogs.data.filter_popup = FilterPopup::open_with_styles(
            app.wb.sheet(0),
            &app.wb.styles,
            app.wb.date_system,
            app.doc_gen,
            1,
            egui::pos2(120.0, 80.0),
            Some(ctx.clone()),
        );
        let st = app.dialogs.data.filter_popup.as_ref().expect("amount popup");
        assert_eq!(st.list.total_rows, 6);
        assert_eq!(st.list.shown_rows, 6);
        assert_eq!(st.list.checked_rows_total, 6);
        let pairs: Vec<(&str, u32)> = st
            .list
            .items
            .iter()
            .zip(&st.list.counts)
            .map(|((k, _), &c)| (k.as_str(), c))
            .collect();
        assert_eq!(pairs, vec![("", 2), ("18,362.40", 1), ("20,000.00", 3)]);

        // 渲染并校验无障碍树中的复选框标签带有同类项计数
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0));
        let mut names: Vec<String> = Vec::new();
        for _ in 0..3 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| app.filter_dialog(ctx),
            );
            if let Some(upd) = out.platform_output.accesskit_update {
                names = upd
                    .nodes
                    .iter()
                    .filter_map(|(_, n)| n.label().map(str::to_string))
                    .collect();
            }
        }
        assert!(names.iter().any(|s| s == "(全选) (6)"), "应显示全选总计数: {names:?}");
        assert!(names.iter().any(|s| s == "（空白） (2)"), "应显示空白计数: {names:?}");
        assert!(names.iter().any(|s| s == "18,362.40 (1)"), "应显示 18,362.40 计数: {names:?}");
        assert!(names.iter().any(|s| s == "20,000.00 (3)"), "应显示 20,000.00 计数: {names:?}");

        // 搜索 "20,000" 后，shown_rows 收缩为 3，全选行显示搜索结果总计 3
        app.dialogs.data.filter_popup.as_mut().unwrap().search = "20,000".into();
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| app.filter_dialog(ctx),
        );
        let st = app.dialogs.data.filter_popup.as_ref().unwrap();
        assert_eq!(st.list.shown_rows, 3);
        assert_eq!(st.list.total_rows, 6);
        if let Some(upd) = out.platform_output.accesskit_update {
            let search_names: Vec<String> = upd
                .nodes
                .iter()
                .filter_map(|(_, n)| n.label().map(str::to_string))
                .collect();
            assert!(
                search_names.iter().any(|s| s == "(全选搜索结果) (3)"),
                "搜索后全选行应显示匹配总行数: {search_names:?}"
            );
        }

        // 2. 级联筛选：客户列仅选 "A" 后，金额列总行数变为 4（空白 1、18,362.40 共 1、20,000.00 共 2）
        app.wb
            .sheet_mut(0)
            .filter
            .as_mut()
            .unwrap()
            .allows
            .insert(0, ["A".to_string()].into_iter().collect());
        app.dialogs.data.filter_popup = FilterPopup::open_with_styles(
            app.wb.sheet(0),
            &app.wb.styles,
            app.wb.date_system,
            app.doc_gen,
            1,
            egui::pos2(120.0, 80.0),
            Some(ctx.clone()),
        );
        let st = app.dialogs.data.filter_popup.as_ref().unwrap();
        assert_eq!(st.list.total_rows, 4);
        let casc_pairs: Vec<(&str, u32)> = st
            .list
            .items
            .iter()
            .zip(&st.list.counts)
            .map(|((k, _), &c)| (k.as_str(), c))
            .collect();
        assert_eq!(casc_pairs, vec![("", 1), ("18,362.40", 1), ("20,000.00", 2)]);

        // 3. 日期列（同样受客户="A"级联）：2025年共 4 行（1月 3 行、2月 1 行）
        app.dialogs.data.filter_popup = FilterPopup::open_with_styles(
            app.wb.sheet(0),
            &app.wb.styles,
            app.wb.date_system,
            app.doc_gen,
            2,
            egui::pos2(120.0, 80.0),
            Some(ctx.clone()),
        );
        app.dialogs.data.filter_expanded_years.insert(2025);
        app.dialogs.data.filter_expanded_months.insert((2025, 1));
        let mut date_names: Vec<String> = Vec::new();
        for _ in 0..3 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| app.filter_dialog(ctx),
            );
            if let Some(upd) = out.platform_output.accesskit_update {
                date_names = upd
                    .nodes
                    .iter()
                    .filter_map(|(_, n)| n.label().map(str::to_string))
                    .collect();
            }
        }
        assert!(date_names.iter().any(|s| s == "(全选日期) (4)"), "{date_names:?}");
        assert!(date_names.iter().any(|s| s == "2025年 (4)"), "{date_names:?}");
        assert!(date_names.iter().any(|s| s == "1月 (3)"), "{date_names:?}");
        assert!(date_names.iter().any(|s| s == "1日 (2)"), "{date_names:?}");
        assert!(date_names.iter().any(|s| s == "2日 (1)"), "{date_names:?}");
        assert!(date_names.iter().any(|s| s == "2月 (1)"), "{date_names:?}");
    }

    #[test]
    fn merged_cells_and_whitespace_choices_show_clear_labels_and_match_fast_filter() {
        let _env = crate::test_env::TestEnv::new("filter-merge-whitespace-ui");
        assert_eq!(choice_display_label("", Some("")), "（空白）");
        assert_eq!(choice_display_label(" ", Some(" ")), "（空格）");
        assert_eq!(choice_display_label("  ", Some("  ")), "（2个空格）");
        assert_eq!(choice_display_label("\u{3000}", Some("\u{3000}")), "（全角空格）");
        assert_eq!(choice_display_label("\u{00A0}", Some("\u{00A0}")), "（空白字符）");
        assert_eq!(choice_display_label("0", Some("   ")), "0");

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("客户".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("单号".into()), formula: None });
            // A2:A4 纵向合并 "Mohammed-冈比亚"
            sh.set(1, 0, Cell { value: Value::Text("Mohammed-冈比亚".into()), formula: None });
            sh.merge_range(1, 0, 3, 0);
            // A5 真正空白
            sh.set(4, 1, Cell { value: Value::Text("ORD-BLANK".into()), formula: None });
            // A6 单空格、A7 双空格
            sh.set(5, 0, Cell { value: Value::Text(" ".into()), formula: None });
            sh.set(6, 0, Cell { value: Value::Text("  ".into()), formula: None });
            for r in 1..=6u32 {
                if sh.value(r, 1).is_empty() {
                    sh.set(r, 1, Cell { value: Value::Text(format!("ORD-{r}").into()), formula: None });
                }
            }
            sh.filter = Some(Filter::new(0, 0, 6, 1));
        }

        // 1. 校验快速筛选求值器 compute_filter_hidden_fast 与核心 hidden_rows 在合并单元格上完全一致
        {
            let sh = app.wb.sheet(0);
            let mut f = sh.filter.clone().unwrap();
            f.allows.insert(0, ["".to_string()].into_iter().collect());
            let fast = compute_filter_hidden_fast(sh, &f);
            assert_eq!(fast, f.hidden_row_intervals(sh));
            assert!(!fast.contains(&4));
            assert!(fast.contains(&1) && fast.contains(&2) && fast.contains(&3));
            assert!(fast.contains(&5) && fast.contains(&6));

            f.allows.insert(0, ["Mohammed-冈比亚".to_string()].into_iter().collect());
            let fast_m = compute_filter_hidden_fast(sh, &f);
            assert_eq!(fast_m, f.hidden_row_intervals(sh));
            assert!(!fast_m.contains(&1) && !fast_m.contains(&2) && !fast_m.contains(&3));
            assert!(fast_m.contains(&4) && fast_m.contains(&5) && fast_m.contains(&6));
        }

        // 2. 校验下拉面板展示：无不可见空行，合并从格不计入空白，支持按「空格」「空白」搜索
        app.dialogs.data.filter_popup = FilterPopup::open_with_styles(
            app.wb.sheet(0),
            &app.wb.styles,
            app.wb.date_system,
            app.doc_gen,
            0,
            egui::pos2(100.0, 80.0),
            Some(ctx.clone()),
        );
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0));
        let mut names = Vec::new();
        for _ in 0..3 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| app.filter_dialog(ctx),
            );
            if let Some(upd) = out.platform_output.accesskit_update {
                names = upd
                    .nodes
                    .iter()
                    .filter_map(|(_, n)| n.label().map(str::to_string))
                    .collect();
            }
        }
        assert!(names.iter().any(|s| s == "(全选) (6)"), "{names:?}");
        assert!(names.iter().any(|s| s == "（空白） (1)"), "仅 A5 为真正空白: {names:?}");
        assert!(names.iter().any(|s| s == "（空格） (1)"), "单空格必须可见标注: {names:?}");
        assert!(names.iter().any(|s| s == "（2个空格） (1)"), "多空格必须可见标注: {names:?}");
        assert!(
            names.iter().any(|s| s == "Mohammed-冈比亚 (3)"),
            "纵向合并 3 行应计为 3: {names:?}"
        );

        app.dialogs.data.filter_popup.as_mut().unwrap().search = "空格".into();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| app.filter_dialog(ctx),
        );
        assert_eq!(app.dialogs.data.filter_popup.as_ref().unwrap().list.shown_rows, 2);

        app.dialogs.data.filter_popup.as_mut().unwrap().search = "空白".into();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| app.filter_dialog(ctx),
        );
        assert_eq!(app.dialogs.data.filter_popup.as_ref().unwrap().list.shown_rows, 1);
    }

    #[test]
    fn filter_search_then_ok_excludes_non_matching_and_supports_add_to_selection() {
        let mut sheet = Sheet::new("SearchOK");
        sheet.set(0, 0, Cell { value: Value::Text("单号".into()), formula: None });
        sheet.set(1, 0, Cell { value: Value::Text("CE2868-A".into()), formula: None });
        sheet.set(2, 0, Cell { value: Value::Text("CE2868-B".into()), formula: None });
        for r in 3..=50u32 {
            sheet.set(r, 0, Cell { value: Value::Text(format!("OTHER-{r}").into()), formula: None });
        }

        // 1. Unfiltered column: searching "CE2868" + OK keeps ONLY the 2 matches (not all 50!)
        let col = FilterColumn::new(&sheet, (0, 0, 50, 0), 0);
        let choices =
            Choices::prepare(col.clone(), None, &HashMap::new(), None, &AtomicBool::new(false))
                .unwrap();
        let (allowed, all_on, count) = choices.into_allowed_set_for_apply("CE2868");
        assert!(!all_on, "search-then-OK must not treat all 50 items as selected");
        assert_eq!(count, 2);
        assert_eq!(
            allowed,
            ["CE2868-A".to_string(), "CE2868-B".to_string()].into_iter().collect()
        );

        // 2. Unchecking one match inside search results honors the partial selection
        let mut choices =
            Choices::prepare(col.clone(), None, &HashMap::new(), None, &AtomicBool::new(false))
                .unwrap();
        choices.sync_search("CE2868");
        assert_eq!(choices.shown_len(), 2);
        assert_eq!(choices.search_checked_count(), 2);
        let idx_b = choices
            .shown
            .iter()
            .copied()
            .find(|&i| choices.items[i].0 == "CE2868-B")
            .unwrap();
        choices.search_unchecked.insert(idx_b);
        assert_eq!(choices.search_checked_count(), 1);
        assert_eq!(choices.preview_apply_count(), 1);
        let (allowed, all_on, count) = choices.into_allowed_set_for_apply("CE2868");
        assert!(!all_on);
        assert_eq!(count, 1);
        assert_eq!(allowed, ["CE2868-A".to_string()].into_iter().collect());

        // 3. Already-filtered column + add_search_to_selection unions checked search results with prior outside-search items
        let prev: HashSet<String> = ["OTHER-5".to_string()].into_iter().collect();
        let mut choices =
            Choices::prepare(col.clone(), Some(&prev), &HashMap::new(), None, &AtomicBool::new(false))
                .unwrap();
        choices.sync_search("CE2868");
        let idx_b = choices
            .shown
            .iter()
            .copied()
            .find(|&i| choices.items[i].0 == "CE2868-B")
            .unwrap();
        choices.search_unchecked.insert(idx_b);
        choices.add_search_to_selection = true;
        assert_eq!(choices.preview_apply_count(), 2);
        let (allowed, all_on, count) = choices.into_allowed_set_for_apply("CE2868");
        assert!(!all_on);
        assert_eq!(count, 2);
        assert_eq!(
            allowed,
            ["OTHER-5".to_string(), "CE2868-A".to_string()].into_iter().collect()
        );

        // 4. Clearing search restores original base selection without corruption
        let mut choices =
            Choices::prepare(col, Some(&prev), &HashMap::new(), None, &AtomicBool::new(false))
                .unwrap();
        choices.sync_search("CE2868");
        choices.add_search_to_selection = true;
        choices.sync_search("   ");
        assert!(!choices.is_search_active());
        assert!(!choices.add_search_to_selection);
        assert_eq!(choices.checked_total, 1);
        let (allowed, all_on, count) = choices.into_allowed_set_for_apply("");
        assert!(!all_on);
        assert_eq!(count, 1);
        assert_eq!(allowed, prev);
    }

    #[test]
    fn filter_popup_enter_in_search_box_applies_and_undoes() {
        let _env = crate::test_env::TestEnv::new("filter_enter_apply");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("款号".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("CE2868-1".into()), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("CE2868-2".into()), formula: None });
            sh.set(3, 0, Cell { value: Value::Text("XY9999".into()), formula: None });
        }
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.start_filter();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0));
        app.dialogs.data.filter_popup = FilterPopup::open_with_styles(
            app.wb.sheet(0),
            &app.wb.styles,
            app.wb.date_system,
            app.doc_gen,
            0,
            egui::pos2(80.0, 60.0),
            Some(ctx.clone()),
        );
        let run = |app: &mut SheetApp, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| app.filter_dialog(ctx));
        };
        // Initial frames focus the search input and verify default wider width (280px)
        run(&mut app, vec![]);
        run(&mut app, vec![]);
        let dd_rect = ctx.memory(|m| m.area_rect(egui::Id::new("filter_dd"))).unwrap();
        assert!(dd_rect.width() >= 278.0, "default filter popup width should be ~280, got {}", dd_rect.width());
        // Type "CE2868" into focused search box and press Enter
        run(&mut app, vec![egui::Event::Text("CE2868".into())]);
        assert_eq!(app.dialogs.data.filter_popup.as_ref().unwrap().search, "CE2868");
        run(
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(app.dialogs.data.filter_popup.is_none(), "pressing Enter in search box must apply and close popup");
        let sh = app.wb.sheet(0);
        assert!(!sh.hidden_rows.contains(&1), "CE2868-1 must stay visible");
        assert!(!sh.hidden_rows.contains(&2), "CE2868-2 must stay visible");
        assert!(sh.hidden_rows.contains(&3), "XY9999 must be hidden");
        // Undo restores visibility
        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(0).hidden_rows.is_empty());
    }

    #[test]
    fn filter_date_flexible_search_and_blanks_handling() {
        assert!(date_day_matches_query(2026, 7, 12, "2026"));
        assert!(!date_day_matches_query(2025, 7, 12, "2026"));
        assert!(date_day_matches_query(2026, 7, 12, "2026年"));
        assert!(date_day_matches_query(2026, 7, 12, "2026-07"));
        assert!(date_day_matches_query(2026, 7, 12, "2026/7"));
        assert!(!date_day_matches_query(2026, 8, 12, "2026/7"));
        assert!(date_day_matches_query(2026, 7, 12, "2026/7/12"));
        assert!(!date_day_matches_query(2026, 7, 13, "2026/7/12"));
        assert!(date_day_matches_query(2026, 7, 12, "7月"));
        assert!(!date_day_matches_query(2026, 8, 12, "7月"));
        assert!(date_day_matches_query(2026, 1, 5, "1月"));
        assert!(!date_day_matches_query(2026, 11, 5, "1月"));
        assert!(date_day_matches_query(2026, 7, 12, "12日"));
        assert!(date_day_matches_query(2026, 7, 2, "2日"));
        assert!(!date_day_matches_query(2026, 7, 12, "2日"));
        assert!(date_day_matches_query(2026, 7, 12, "7月12日"));
        assert!(!date_day_matches_query(2026, 7, 12, "空白"));
        assert!(date_blank_matches_query("空白"));
        assert!(date_blank_matches_query("(空白)"));
        assert!(date_blank_matches_query("blank"));
        assert!(!date_blank_matches_query("2026"));

        // Headless egui test: date column with 2 dates + 1 blank row
        let _env = crate::test_env::TestEnv::new("filter_date_blanks");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let date_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let d1 = sheetcore::formula::functions::date_to_serial_in(app.wb.date_system, 2025, 1, 15).unwrap();
        let d2 = sheetcore::formula::functions::date_to_serial_in(app.wb.date_system, 2026, 7, 12).unwrap();
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("日期".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("备注".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(d1), formula: None });
            sh.set_style(1, 0, date_sid);
            sh.set(1, 1, Cell { value: Value::Text("r1".into()), formula: None });
            sh.set(2, 0, Cell { value: Value::Number(d2), formula: None });
            sh.set_style(2, 0, date_sid);
            sh.set(2, 1, Cell { value: Value::Text("r2".into()), formula: None });
            // Row 3 has empty date cell, non-empty col B so row 3 is inside filter range
            sh.set(3, 1, Cell { value: Value::Text("r3-blank".into()), formula: None });
            sh.filter = Some(Filter::new(0, 0, 3, 1));
        }
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0));
        let run = |app: &mut SheetApp, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| app.filter_dialog(ctx));
        };
        let enter_ev = || egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };

        // Case A: Search "空白" + Enter -> blanks only!
        app.dialogs.data.filter_popup = FilterPopup::open_with_styles(
            app.wb.sheet(0), &app.wb.styles, app.wb.date_system, app.doc_gen, 0, egui::pos2(60.0, 60.0), Some(ctx.clone()),
        );
        run(&mut app, vec![]);
        run(&mut app, vec![]);
        assert!(app.dialogs.data.filter_popup.as_ref().unwrap().date_mode);
        assert!(app.dialogs.data.filter_popup.as_ref().unwrap().list.date_include_blanks);
        run(&mut app, vec![egui::Event::Text("空白".into())]);
        run(&mut app, vec![enter_ev()]);
        assert!(app.dialogs.data.filter_popup.is_none());
        {
            let sh = app.wb.sheet(0);
            let f = sh.filter.as_ref().unwrap();
            assert!(!f.date_groups.contains_key(&0), "blanks-only must clear date_groups");
            assert_eq!(f.allows.get(&0), Some(&[String::new()].into_iter().collect()));
            assert!(sh.hidden_rows.contains(&1));
            assert!(sh.hidden_rows.contains(&2));
            assert!(!sh.hidden_rows.contains(&3), "blank row 3 must stay visible");
        }

        // Case B: Reopen popup on blanks-only column -> date_selected empty, date_include_blanks true;
        // then select (2026, 7, 12) + Enter -> dates OR blanks!
        app.dialogs.data.filter_popup = FilterPopup::open_with_styles(
            app.wb.sheet(0), &app.wb.styles, app.wb.date_system, app.doc_gen, 0, egui::pos2(60.0, 60.0), Some(ctx.clone()),
        );
        run(&mut app, vec![]);
        {
            let pop = app.dialogs.data.filter_popup.as_mut().unwrap();
            assert!(pop.date_selected.is_empty(), "blanks-only filter must not pre-check dates");
            assert!(pop.list.date_include_blanks);
            pop.date_selected.insert((2026, 7, 12));
        }
        run(&mut app, vec![]);
        run(&mut app, vec![enter_ev()]);
        {
            let sh = app.wb.sheet(0);
            assert!(sh.hidden_rows.contains(&1), "2025-01-15 must be hidden");
            assert!(!sh.hidden_rows.contains(&2), "2026-07-12 must stay visible");
            assert!(!sh.hidden_rows.contains(&3), "blank row 3 must stay visible with dates+blanks");
        }

        // Case C: Search "2026/7/12" + Enter -> ONLY 2026-07-12 visible (blank hidden!)
        app.dialogs.data.filter_popup = FilterPopup::open_with_styles(
            app.wb.sheet(0), &app.wb.styles, app.wb.date_system, app.doc_gen, 0, egui::pos2(60.0, 60.0), Some(ctx.clone()),
        );
        run(&mut app, vec![]);
        run(&mut app, vec![]);
        run(&mut app, vec![egui::Event::Text("2026/7/12".into())]);
        run(&mut app, vec![enter_ev()]);
        {
            let sh = app.wb.sheet(0);
            assert!(sh.hidden_rows.contains(&1));
            assert!(!sh.hidden_rows.contains(&2));
            assert!(sh.hidden_rows.contains(&3), "blank row must be hidden when searching 2026/7/12");
        }
    }

    #[test]
    fn filter_by_cell_value_fill_font_color_and_stale_cleanup_with_undo() {
        let _env = crate::test_env::TestEnv::new("filter_cell_val_color_undo");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let yellow_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some([255, 242, 204]),
            color: [0, 0, 0],
            ..Default::default()
        });
        let blue_red_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some([217, 225, 242]),
            color: [192, 0, 0],
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("金额".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(100.0), formula: None });
            sh.set_style(1, 0, yellow_sid);
            sh.set(2, 0, Cell { value: Value::Number(200.0), formula: None });
            sh.set_style(2, 0, blue_red_sid);
            sh.set(3, 0, Cell { value: Value::Number(100.0), formula: None });
            sh.set_style(3, 0, blue_red_sid);
        }

        // 1. Whole-axis selection is guarded for color filters
        app.sel = (0, 0);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, 0);
        app.filter_by_cell_fill_color();
        assert!(app.wb.sheet(0).filter.is_none());

        // 2. filter_by_cell_fill_color infers range, filters to yellow only, and undoes cleanly
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        app.filter_by_cell_fill_color();
        assert!(!app.wb.sheet(0).hidden_rows.contains(&1));
        assert!(app.wb.sheet(0).hidden_rows.contains(&2));
        assert!(app.wb.sheet(0).hidden_rows.contains(&3));
        assert!(app.apply_undo(false), "Ctrl+Z must undo filter_by_cell_fill_color");
        assert!(app.wb.sheet(0).filter.is_none());
        assert!(app.wb.sheet(0).hidden_rows.is_empty());

        // 3. filter_by_cell_font_color infers range, filters to red font rows 2 & 3, and undoes cleanly
        app.sel = (2, 0);
        app.sel_end = (2, 0);
        app.filter_by_cell_font_color();
        assert!(app.wb.sheet(0).hidden_rows.contains(&1));
        assert!(!app.wb.sheet(0).hidden_rows.contains(&2));
        assert!(!app.wb.sheet(0).hidden_rows.contains(&3));
        assert!(app.apply_undo(false), "Ctrl+Z must undo filter_by_cell_font_color");
        assert!(app.wb.sheet(0).filter.is_none());

        // 4. filter_by_cell_value clears stale top/dynamic/date/color filters and undoes cleanly
        {
            let sh = app.wb.sheet_mut(0);
            let mut f = Filter::new(0, 0, 3, 0);
            f.top_filters.insert(0, sheetcore::sort_filter::TopFilter { top: true, percent: false, count: 1 });
            f.dynamic_filters.insert(0, sheetcore::sort_filter::DynamicFilter::AboveAverage);
            f.date_groups.insert(0, vec![sheetcore::sort_filter::DateGroupItem { year: 2026, month: None, day: None, clock: Default::default() }]);
            f.set_col_colors(
                0,
                vec![
                    sheetcore::sort_filter::ColorFilter::Fill(Some([255, 242, 204])),
                    sheetcore::sort_filter::ColorFilter::Fill(Some([217, 225, 242])),
                ],
            );
            sh.filter = Some(f);
        }
        app.recalc_filter_hidden();
        let before_hidden = app.wb.sheet(0).hidden_rows.clone();
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        app.filter_by_cell_value();
        {
            let sh = app.wb.sheet(0);
            let f = sh.filter.as_ref().unwrap();
            assert!(f.top_filters.is_empty());
            assert!(f.dynamic_filters.is_empty());
            assert!(f.date_groups.is_empty());
            assert!(f.color_filters.is_empty());
            assert!(f.multi_color_filters.is_empty());
            assert!(!sh.hidden_rows.contains(&1));
            assert!(sh.hidden_rows.contains(&2));
            assert!(!sh.hidden_rows.contains(&3));
        }
        assert!(app.apply_undo(false), "Ctrl+Z must undo filter_by_cell_value");
        assert_eq!(app.wb.sheet(0).hidden_rows, before_hidden);
        assert!(app.wb.sheet(0).filter.as_ref().unwrap().top_filters.contains_key(&0));
    }

    #[test]
    fn filter_switching_to_dynamic_or_custom_clears_stale_date_groups() {
        let _env = crate::test_env::TestEnv::new("filter_clear_stale_date_groups");
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("数值".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Number(50.0), formula: None });
            sh.set(3, 0, Cell { value: Value::Number(90.0), formula: None });
            sh.filter = Some(Filter::new(0, 0, 3, 0));
        }
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0));
        let run = |app: &mut SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| app.filter_dialog(ctx),
            )
        };
        let a11y_pos = |out: &egui::FullOutput, want: &str, exclude: Option<egui::Rect>| -> Option<egui::Pos2> {
            let upd = out.platform_output.accesskit_update.as_ref()?;
            upd.nodes
                .iter()
                .rev()
                .filter(|(_, n)| n.label() == Some(want))
                .filter_map(|(_, n)| n.bounds())
                .map(|b| egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32))
                .find(|p| exclude.is_none_or(|r| !r.contains(*p)))
        };
        let click = |app: &mut SheetApp, pos: egui::Pos2| {
            let _ = run(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            let _ = run(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        };
        let seed_stale_date_group = |app: &mut SheetApp| {
            let f = app.wb.sheet_mut(0).filter.as_mut().unwrap();
            f.date_groups.insert(
                0,
                vec![sheetcore::sort_filter::DateGroupItem {
                    year: 2026,
                    month: Some(1),
                    day: Some(1),
                    clock: Default::default(),
                }],
            );
            app.recalc_filter_hidden();
        };

        // 1. Custom width is honored + dynamic filter ("高于平均值") clears stale date_groups
        seed_stale_date_group(&mut app);
        let mut pop = FilterPopup::open(app.wb.sheet(0), app.doc_gen, 0, egui::pos2(60.0, 60.0)).unwrap();
        pop.list.popup_width = 360.0;
        pop.ops_open = true;
        app.dialogs.data.filter_popup = Some(pop);
        let _ = run(&mut app, vec![]);
        let out = run(&mut app, vec![]);
        let dd_rect = ctx.memory(|m| m.area_rect(egui::Id::new("filter_dd"))).unwrap();
        assert!(dd_rect.width() >= 358.0, "resized popup_width should widen filter_dd, got {}", dd_rect.width());
        let above_avg_pos = a11y_pos(&out, "高于平均值", None).expect("高于平均值 menu item should exist");
        click(&mut app, above_avg_pos);
        {
            let f = app.wb.sheet(0).filter.as_ref().unwrap();
            assert!(!f.date_groups.contains_key(&0), "dyn_req must clear stale date_groups");
            assert!(f.dynamic_filters.contains_key(&0));
            assert!(!app.wb.sheet(0).hidden_rows.contains(&3), "90 is above average and must be visible");
        }

        // 2. Top-N filter clears stale date_groups
        seed_stale_date_group(&mut app);
        let mut pop = FilterPopup::open(app.wb.sheet(0), app.doc_gen, 0, egui::pos2(20.0, 20.0)).unwrap();
        pop.top_dlg = Some((true, false, 1));
        app.dialogs.data.filter_popup = Some(pop);
        let _ = run(&mut app, vec![]);
        let out = run(&mut app, vec![]);
        let dd_rect = ctx.memory(|m| m.area_rect(egui::Id::new("filter_dd"))).unwrap();
        let ok_pos = a11y_pos(&out, "确定", Some(dd_rect)).expect("top_dlg 确定 button should exist");
        click(&mut app, ok_pos);
        {
            let f = app.wb.sheet(0).filter.as_ref().unwrap();
            assert!(!f.date_groups.contains_key(&0), "top_req must clear stale date_groups");
            assert!(f.top_filters.contains_key(&0));
            assert!(!app.wb.sheet(0).hidden_rows.contains(&3));
        }

        // 3. Custom criterion filter clears stale date_groups
        seed_stale_date_group(&mut app);
        let mut pop = FilterPopup::open(app.wb.sheet(0), app.doc_gen, 0, egui::pos2(20.0, 20.0)).unwrap();
        pop.crit_dlg = Some((CmpOp::Ge, "50".into(), String::new()));
        app.dialogs.data.filter_popup = Some(pop);
        let _ = run(&mut app, vec![]);
        let out = run(&mut app, vec![]);
        let dd_rect = ctx.memory(|m| m.area_rect(egui::Id::new("filter_dd"))).unwrap();
        let ok_pos = a11y_pos(&out, "确定", Some(dd_rect)).expect("crit_dlg 确定 button should exist");
        click(&mut app, ok_pos);
        {
            let f = app.wb.sheet(0).filter.as_ref().unwrap();
            assert!(!f.date_groups.contains_key(&0), "crit_req must clear stale date_groups");
            assert!(f.criteria.contains_key(&0));
            assert!(app.wb.sheet(0).hidden_rows.contains(&1));
            assert!(!app.wb.sheet(0).hidden_rows.contains(&2));
            assert!(!app.wb.sheet(0).hidden_rows.contains(&3));
        }
    }

    #[test]
    fn filter_multi_color_popup_toggle_or_semantics_and_clear() {
        let _env = crate::test_env::TestEnv::new("filter_multi_color_popup");
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let y_rgb = [255, 242, 204];
        let b_rgb = [217, 225, 242];
        let g_rgb = [226, 239, 218];
        let r_font = [192, 0, 0];
        let y_sid = app.wb.styles.intern(sheetcore::style::CellStyle { fill: Some(y_rgb), ..Default::default() });
        let b_sid = app.wb.styles.intern(sheetcore::style::CellStyle { fill: Some(b_rgb), ..Default::default() });
        let g_sid = app.wb.styles.intern(sheetcore::style::CellStyle { fill: Some(g_rgb), ..Default::default() });
        let r_sid = app.wb.styles.intern(sheetcore::style::CellStyle { color: r_font, ..Default::default() });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("结转".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("7月".into()), formula: None });
            sh.set_style(1, 0, y_sid);
            sh.set(2, 0, Cell { value: Value::Text("8月".into()), formula: None });
            sh.set_style(2, 0, b_sid);
            sh.set(3, 0, Cell { value: Value::Text("9月".into()), formula: None });
            sh.set_style(3, 0, g_sid);
            sh.set(4, 0, Cell { value: Value::Text("预警".into()), formula: None });
            sh.set_style(4, 0, r_sid);
            sh.filter = Some(Filter::new(0, 0, 4, 0));
        }
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0));
        let run = |app: &mut SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| app.filter_dialog(ctx),
            )
        };
        let a11y_contains = |out: &egui::FullOutput, needle: &str| -> Option<egui::Pos2> {
            let upd = out.platform_output.accesskit_update.as_ref()?;
            upd.nodes
                .iter()
                .filter(|(_, n)| n.label().is_some_and(|l| l.contains(needle)))
                .filter_map(|(_, n)| n.bounds())
                .map(|b| egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32))
                .next()
        };
        let click = |app: &mut SheetApp, pos: egui::Pos2| {
            let _ = run(app, vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }]);
            let _ = run(app, vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }]);
        };

        let mut pop = FilterPopup::open_with_styles(
            app.wb.sheet(0), &app.wb.styles, app.wb.date_system, app.doc_gen, 0, egui::pos2(60.0, 60.0), Some(ctx.clone()),
        ).unwrap();
        pop.color_open = true;
        app.dialogs.data.filter_popup = Some(pop);

        // 1. Single-click yellow swatch applies immediately AND keeps popup open
        let _ = run(&mut app, vec![]);
        let out = run(&mut app, vec![]);
        let y_pos = a11y_contains(&out, "#FFF2CC").expect("yellow swatch should exist");
        click(&mut app, y_pos);
        assert!(app.dialogs.data.filter_popup.is_some(), "popup stays open for multi-color selection");
        assert!(!app.wb.sheet(0).hidden_rows.contains(&1));
        assert!(app.wb.sheet(0).hidden_rows.contains(&2));
        assert!(app.wb.sheet(0).hidden_rows.contains(&3));
        assert!(app.wb.sheet(0).hidden_rows.contains(&4));

        // 2. Click blue swatch -> OR filter (yellow + blue both visible!)
        let out = run(&mut app, vec![]);
        let b_pos = a11y_contains(&out, "#D9E1F2").expect("blue swatch should exist");
        click(&mut app, b_pos);
        {
            let sh = app.wb.sheet(0);
            assert_eq!(sh.filter.as_ref().unwrap().col_colors(0).len(), 2);
            assert!(!sh.hidden_rows.contains(&1), "yellow row must stay visible");
            assert!(!sh.hidden_rows.contains(&2), "blue row must stay visible");
            assert!(sh.hidden_rows.contains(&3), "green row must be hidden");
            assert!(sh.hidden_rows.contains(&4), "red-font row must be hidden");
        }

        // 3. Click red font swatch -> OR filter across fill + font colors!
        let out = run(&mut app, vec![]);
        let r_pos = a11y_contains(&out, "#C00000").expect("red font swatch should exist");
        click(&mut app, r_pos);
        {
            let sh = app.wb.sheet(0);
            assert_eq!(sh.filter.as_ref().unwrap().col_colors(0).len(), 3);
            assert!(!sh.hidden_rows.contains(&1));
            assert!(!sh.hidden_rows.contains(&2));
            assert!(sh.hidden_rows.contains(&3));
            assert!(!sh.hidden_rows.contains(&4), "red-font row must now be visible");
        }

        // 4. Clicking yellow swatch again toggles it OFF
        let out = run(&mut app, vec![]);
        let y_pos = a11y_contains(&out, "#FFF2CC").expect("yellow swatch should still exist");
        click(&mut app, y_pos);
        {
            let sh = app.wb.sheet(0);
            assert_eq!(sh.filter.as_ref().unwrap().col_colors(0).len(), 2);
            assert!(sh.hidden_rows.contains(&1), "yellow row should be hidden after toggling off");
            assert!(!sh.hidden_rows.contains(&2));
            assert!(!sh.hidden_rows.contains(&4));
        }

        // 5. Clicking "清除" clears all color filters
        let out = run(&mut app, vec![]);
        let clr_pos = out
            .platform_output
            .accesskit_update
            .as_ref()
            .and_then(|upd| {
                upd.nodes
                    .iter()
                    .find(|(_, n)| n.label() == Some("清除"))
                    .and_then(|(_, n)| n.bounds())
                    .map(|b| egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32))
            })
            .expect("清除 button should exist");
        click(&mut app, clr_pos);
        {
            let sh = app.wb.sheet(0);
            assert!(sh.filter.as_ref().unwrap().col_colors(0).is_empty());
            assert!(sh.hidden_rows.is_empty());
        }
    }

    #[test]
    fn filter_vertical_data_merge_popup_choices_and_filter_apply() {
        let _env = crate::test_env::TestEnv::new("filter_vertical_merge_app");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("客户".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            // Customer A merged vertically across rows 1..=3
            sh.set(1, 0, Cell { value: Value::Text("客户甲".into()), formula: None });
            sh.merge_range(1, 0, 3, 0);
            sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(20.0), formula: None });
            sh.set(3, 1, Cell { value: Value::Number(30.0), formula: None });
            // Customer B merged vertically across rows 4..=5
            sh.set(4, 0, Cell { value: Value::Text("客户乙".into()), formula: None });
            sh.merge_range(4, 0, 5, 0);
            sh.set(4, 1, Cell { value: Value::Number(40.0), formula: None });
            sh.set(5, 1, Cell { value: Value::Number(50.0), formula: None });
            sh.filter = Some(Filter::new(0, 0, 5, 1));
        }

        // 1. Popup cascading choices resolve vertical merges without bogus blanks
        let pop = FilterPopup::open_with_styles(
            app.wb.sheet(0), &app.wb.styles, app.wb.date_system, app.doc_gen, 0, egui::pos2(60.0, 60.0), Some(ctx.clone()),
        ).unwrap();
        let keys: HashSet<&str> = pop.list.items.iter().map(|(v, _)| v.as_str()).collect();
        assert_eq!(keys, HashSet::from(["客户甲", "客户乙"]));

        // 2. Filtering to "客户甲" via search + Enter keeps ALL 3 merged detail rows (1, 2, 3)!
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0));
        let run = |app: &mut SheetApp, events: Vec<egui::Event>| {
            let _ = ctx.run(
                egui::RawInput { screen_rect: Some(screen), events, ..Default::default() },
                |ctx| app.filter_dialog(ctx),
            );
        };
        app.dialogs.data.filter_popup = Some(pop);
        run(&mut app, vec![]);
        run(&mut app, vec![]);
        run(&mut app, vec![egui::Event::Text("客户甲".into())]);
        run(
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        {
            let sh = app.wb.sheet(0);
            assert!(!sh.hidden_rows.contains(&1));
            assert!(!sh.hidden_rows.contains(&2), "merged slave row 2 must stay visible");
            assert!(!sh.hidden_rows.contains(&3), "merged slave row 3 must stay visible");
            assert!(sh.hidden_rows.contains(&4));
            assert!(sh.hidden_rows.contains(&5));
        }

        // 3. Right-click filter_by_cell_value on a merged slave cell (row 5, col 0 -> anchor "客户乙")
        app.sel = (5, 0);
        app.sel_end = (5, 0);
        app.filter_by_cell_value();
        {
            let sh = app.wb.sheet(0);
            assert!(sh.hidden_rows.contains(&1));
            assert!(sh.hidden_rows.contains(&2));
            assert!(sh.hidden_rows.contains(&3));
            assert!(!sh.hidden_rows.contains(&4));
            assert!(!sh.hidden_rows.contains(&5));
        }
    }

    #[test]
    fn case_group_preview_search_and_refresh_match_applied_rows() {
        let _env = crate::test_env::TestEnv::new("filter-case-group-preview");
        let mut sheet = Sheet::new("Case");
        let txt = |s: &str| Cell { value: Value::Text(s.into()), formula: None };
        for (r, raw) in ["Name", "ABC", "abc", "xyz"].into_iter().enumerate() {
            sheet.set(r as u32, 0, txt(raw));
        }
        let mut filter = Filter::new(0, 0, 3, 0);
        filter.allows.insert(0, HashSet::from(["aBc".to_string()]));
        sheet.filter = Some(filter.clone());
        let styles = sheetcore::style::StyleTable::new();
        let sys = sheetcore::model::DateSystem::D1900;
        let mut popup = FilterPopup::open_with_styles(
            &sheet, &styles, sys, 0, 0, egui::Pos2::ZERO, None,
        ).unwrap();
        let plain = Choices::prepare(
            FilterColumn::new(&sheet, filter.range, 0),
            filter.allows.get(&0), &HashMap::new(), None, &AtomicBool::new(false),
        ).unwrap();
        for mut list in [plain, std::mem::take(&mut popup.list)] {
            assert_eq!(list.items, [("ABC".to_owned(), true), ("xyz".to_owned(), false)]);
            assert_eq!(list.counts, [2, 1]);
            assert_eq!(list.preview_apply_count(), 1);
            assert_eq!(list.preview_apply_rows(), 2);
            list.sync_search("abc");
            assert_eq!(list.shown_len(), 1);
            assert_eq!(list.preview_apply_rows(), 2);
            let (allowed, all, count) = list.into_allowed_set_for_apply("abc");
            assert!(!all);
            assert_eq!(count, 1);
            let mut applied = filter.clone();
            applied.allows.insert(0, allowed);
            let hidden = compute_filter_hidden_fast(&sheet, &applied);
            assert_eq!(hidden, applied.hidden_row_intervals(&sheet));
            assert_eq!(hidden.len(), 1);
            assert!(hidden.contains(&3));
        }

        // The first spelling disappears while the popup is open. The edited
        // checkbox state belongs to the whole group and survives the refresh.
        Arc::make_mut(&mut popup.changed_choices).insert("abc".into(), false);
        sheet.set(1, 0, txt("aBc"));
        assert!(popup.refresh_source(&sheet, 1, &styles, sys));
        assert_eq!(popup.list.checked_rows_total, 0);
        assert_eq!(popup.list.items, [("aBc".to_owned(), false), ("xyz".to_owned(), false)]);
    }

    #[test]
    fn fast_filter_allows_matches_case_insensitively_in_parity_with_sheetcore() {
        let mut sh = Sheet::new("CaseParity");
        sh.set(0, 0, Cell { value: Value::Text("Name".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("ABC".into()), formula: None });
        sh.set(2, 0, Cell { value: Value::Text("abc".into()), formula: None });
        sh.set(3, 0, Cell { value: Value::Text("xyz".into()), formula: None });
        sh.set(4, 0, Cell { value: Value::Bool(true), formula: None });
        sh.set(5, 0, Cell { value: Value::Error(sheetcore::formula::ErrKind::Na), formula: None });

        for allow_vals in [
            vec!["abc"],
            vec!["ABC"],
            vec!["true", "#n/a"],
        ] {
            let mut f = Filter::new(0, 0, 5, 0);
            f.allows.insert(
                0,
                allow_vals.into_iter().map(str::to_owned).collect(),
            );
            let fast = compute_filter_hidden_fast(&sh, &f);
            let core = f.hidden_row_intervals(&sh);
            assert_eq!(fast, core, "compute_filter_hidden_fast must match sheetcore case-insensitively");
            if f.allows[&0].contains("abc") || f.allows[&0].contains("ABC") {
                assert!(!fast.contains(&1), "ABC must remain visible");
                assert!(!fast.contains(&2), "abc must remain visible");
                assert!(fast.contains(&3), "xyz must be hidden");
            }
        }
    }

    #[test]
    fn autofilter_date_header_actions_count_days_blanks_and_limit_search_to_matches() {
        let repeated = (2026, 6, 1);
        let unique = (2026, 6, 2);
        let mut choices = Choices::default();
        choices.date_tree.visible_days = vec![(repeated, 3), (unique, 1)];
        choices.date_tree.blank_visible = true;
        choices.date_tree.blank_rows = 2;
        let mut dates = HashSet::new();

        choices.apply_date_header_action(ChoiceAction::Duplicates, false, false, &mut dates);
        assert_eq!(dates, HashSet::from([repeated]));
        assert!(choices.date_include_blanks);
        choices.apply_date_header_action(ChoiceAction::Invert, false, false, &mut dates);
        assert_eq!(dates, HashSet::from([unique]));
        assert!(!choices.date_include_blanks);

        choices.date_tree.visible_days.truncate(1);
        choices.date_tree.blank_visible = false;
        choices.apply_date_header_action(ChoiceAction::Unique, true, true, &mut dates);
        assert_eq!(choices.date_search_unchecked, HashSet::from([repeated]));
        choices.apply_date_header_action(ChoiceAction::Invert, true, false, &mut dates);
        assert!(choices.date_search_unchecked.is_empty());
        assert!(!choices.date_search_blank_unchecked);
        assert_eq!(dates, HashSet::from([unique]));
    }

    #[test]
    fn autofilter_date_tree_cache_virtualizes_and_skips_rebuilds_on_steady_frames() {
        let mut meta = sheetcore::sort_filter::ColumnFilterMeta::default();
        let mut all_dates = HashSet::new();
        for y in 2022..=2026 {
            for m in 1..=12u32 {
                for d in 1..=28u32 {
                    meta.dates.entry(y).or_default().entry(m).or_default().insert(d);
                    meta.date_counts.insert((y, m, d), 2);
                    all_dates.insert((y, m, d));
                }
            }
        }
        meta.has_blanks = true;
        meta.blank_count = 5;

        let mut cache = AutoFilterDateTreeCache::default();
        let mut exp_years: HashSet<i32> = HashSet::new();
        let mut exp_months: HashSet<(i32, u32)> = HashSet::new();
        let mut selected = all_dates.clone();
        let mut search_unchecked: HashSet<(i32, u32, u32)> = HashSet::new();

        // First frame builds all 3 tiers once.
        cache.sync(&meta, "", true, &exp_years, &exp_months, &selected, true, &search_unchecked, false);
        assert_eq!(cache.tree_rebuilds, 1);
        assert_eq!(cache.flat_rebuilds, 1);
        assert_eq!(cache.count_rebuilds, 1);
        assert_eq!(cache.total_days, 5 * 12 * 28);
        assert_eq!(cache.total_date_rows, (5 * 12 * 28 * 2 + 5) as u64);
        assert_eq!(cache.all_selected_rows, cache.total_date_rows);
        // The pinned header sits above the five years and the blank row.
        assert_eq!(cache.flat_rows.len(), 6);

        // Steady frames (idle / scroll) perform ZERO rebuilds.
        for _ in 0..10 {
            cache.sync(&meta, "", true, &exp_years, &exp_months, &selected, true, &search_unchecked, false);
        }
        assert_eq!(cache.tree_rebuilds, 1);
        assert_eq!(cache.flat_rebuilds, 1);
        assert_eq!(cache.count_rebuilds, 1);

        // Expanding a year + month rebuilds ONLY flat_rows (no tree or count rebuild).
        exp_years.insert(2026);
        exp_months.insert((2026, 7));
        cache.sync(&meta, "", true, &exp_years, &exp_months, &selected, true, &search_unchecked, false);
        assert_eq!(cache.tree_rebuilds, 1);
        assert_eq!(cache.flat_rebuilds, 2);
        assert_eq!(cache.count_rebuilds, 1);
        assert_eq!(cache.flat_rows.len(), 6 + 12 + 28);

        // Toggling a day rebuilds ONLY counts.
        selected.remove(&(2026, 7, 12));
        cache.mark_selection_changed();
        cache.sync(&meta, "", true, &exp_years, &exp_months, &selected, true, &search_unchecked, false);
        assert_eq!(cache.tree_rebuilds, 1);
        assert_eq!(cache.flat_rebuilds, 2);
        assert_eq!(cache.count_rebuilds, 2);
        assert_eq!(cache.all_selected_rows, cache.total_date_rows - 2);

        // Search mode: CompiledDateQuery parity + automatic expansion + NoMatches.
        for q in ["2026-07", "7月12日", "2026/7", "07", "2026年0", "空白", "nonexistent"] {
            let compiled = CompiledDateQuery::compile(q);
            for &(y, m, d) in &all_dates {
                assert_eq!(
                    compiled.matches(y, m, d),
                    date_day_matches_query(y, m, d, q),
                    "CompiledDateQuery parity failed for q={q:?} ({y},{m},{d})"
                );
            }
        }
        cache.sync(&meta, "2026-07", true, &exp_years, &exp_months, &selected, true, &search_unchecked, false);
        assert_eq!(cache.visible_days.len(), 28);
        assert!(!cache.blank_visible);
        assert_eq!(cache.vis_checked_rows, 56);
        search_unchecked.insert((2026, 7, 1));
        cache.mark_selection_changed();
        cache.sync(&meta, "2026-07", true, &exp_years, &exp_months, &selected, true, &search_unchecked, false);
        assert_eq!(cache.vis_checked_days, 27);
        assert_eq!(cache.vis_checked_rows, 54);

        cache.sync(&meta, "zzz-no-match", true, &exp_years, &exp_months, &selected, true, &search_unchecked, false);
        assert_eq!(
            cache.flat_rows,
            vec![AutoFilterDateRow::NoMatches]
        );
    }

    #[test]
    fn choices_preview_apply_rows_o1_matches_exact_sum_across_search_and_add_modes() {
        let mut sheet = Sheet::new("PreviewO1");
        sheet.set(0, 0, Cell { value: Value::Text("Key".into()), formula: None });
        let data = [
            ("apple", 3u32),
            ("apricot", 5),
            ("banana", 7),
            ("berry", 11),
            ("cherry", 13),
        ];
        let mut r = 1u32;
        for &(k, cnt) in &data {
            for _ in 0..cnt {
                sheet.set(r, 0, Cell { value: Value::Text(k.into()), formula: None });
                r += 1;
            }
        }
        let allows = HashSet::from(["apple".to_owned(), "banana".to_owned(), "cherry".to_owned()]);
        let mut list = Choices::prepare(
            FilterColumn::new(&sheet, (0, 0, r - 1, 0), 0),
            Some(&allows),
            &HashMap::new(),
            None,
            &AtomicBool::new(false),
        )
        .unwrap();

        let exact_oracle = |l: &Choices| -> u64 {
            if !l.search_active {
                (0..l.items.len())
                    .filter(|&i| l.item_checked(i))
                    .map(|i| u64::from(l.item_count(i)))
                    .sum()
            } else if !l.add_search_to_selection {
                l.shown
                    .iter()
                    .filter(|&&i| !l.search_unchecked.contains(&i))
                    .map(|&i| u64::from(l.item_count(i)))
                    .sum()
            } else {
                let mut total = 0u64;
                for i in 0..l.items.len() {
                    let keep = if l.shown.contains(&i) {
                        !l.search_unchecked.contains(&i)
                    } else {
                        l.item_checked(i)
                    };
                    if keep {
                        total += u64::from(l.item_count(i));
                    }
                }
                total
            }
        };

        assert_eq!(list.preview_apply_rows(), exact_oracle(&list)); // 3 + 7 + 13 = 23

        // Search "ap" -> matches apple (3, base checked) + apricot (5, base unchecked).
        list.sync_search("ap");
        assert_eq!(list.preview_apply_rows(), 8);
        assert_eq!(list.preview_apply_rows(), exact_oracle(&list));
        list.add_search_to_selection = true;
        // Keeps banana(7) + cherry(13) + apple(3) + apricot(5) = 28
        assert_eq!(list.preview_apply_rows(), 28);
        assert_eq!(list.preview_apply_rows(), exact_oracle(&list));

        // Narrow search "app" -> matches apple (3, base checked) only.
        list.sync_search("app");
        assert_eq!(list.preview_apply_rows(), 23);
        assert_eq!(list.preview_apply_rows(), exact_oracle(&list));

        // Simulate unchecking apple in search mode via draw / helper state check.
        let apple_idx = list.shown[0];
        list.search_unchecked.insert(apple_idx);
        list.search_unchecked_rows += u64::from(list.item_count(apple_idx));
        // add_search_to_selection=true: banana(7) + cherry(13) = 20
        assert_eq!(list.preview_apply_rows(), 20);
        assert_eq!(list.preview_apply_rows(), exact_oracle(&list));
        list.add_search_to_selection = false;
        assert_eq!(list.preview_apply_rows(), 0);
        assert_eq!(list.preview_apply_rows(), exact_oracle(&list));

        // Clear search -> back to baseline 23.
        list.sync_search("");
        assert_eq!(list.preview_apply_rows(), 23);
        assert_eq!(list.preview_apply_rows(), exact_oracle(&list));

        // Boundary check on StackDateBuf / CompiledDateQuery with extreme i32/u32 values
        // ("-2147483648年4294967295月4294967295日" = 40 bytes, must never truncate mid-UTF-8).
        assert!(CompiledDateQuery::compile("年").matches(i32::MIN, u32::MAX, u32::MAX));
        assert!(CompiledDateQuery::compile("日").matches(i32::MIN, u32::MAX, u32::MAX));
        assert!(CompiledDateQuery::compile("4294967295").matches(i32::MIN, u32::MAX, u32::MAX));
    }

    #[test]
    fn filter_popup_hover_only_this_item_applies_immediately_with_undo_search_protection_and_roundtrip() {
        let env = crate::test_env::TestEnv::new("filter-hover-only-this-item");
        fn find_text_rect(
            shapes: &[egui::epaint::Shape],
            needle: &str,
            out: &mut Option<egui::Rect>,
        ) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => {
                        if ts.galley.job.text == needle && out.is_none() {
                            *out = Some(ts.visual_bounding_rect());
                        }
                    }
                    egui::epaint::Shape::Vec(inner) => find_text_rect(inner, needle, out),
                    _ => {}
                }
            }
        }
        let locate = |out: &egui::FullOutput, needle: &str| -> Option<egui::Rect> {
            let mut found = None;
            for clipped in &out.shapes {
                find_text_rect(std::slice::from_ref(&clipped.shape), needle, &mut found);
                if found.is_some() {
                    break;
                }
            }
            found
        };

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("区域".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            for (r, (region, amt)) in [
                (1u32, ("华东", 100.0)),
                (2, ("华南", 200.0)),
                (3, ("华东", 300.0)),
                (4, ("华北", 400.0)),
                (5, ("", 500.0)),
            ] {
                if !region.is_empty() {
                    sh.set(r, 0, Cell { value: Value::Text(region.into()), formula: None });
                }
                sh.set(r, 1, Cell { value: Value::Number(amt), formula: None });
            }
            sh.set(7, 1, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(109,B2:B6)".into()) });
            sh.filter = Some(Filter::new(0, 0, 5, 1));
        }
        app.recalc_all_and_deps_adaptive();
        assert_eq!(app.wb.sheet(0).value(7, 1), Value::Number(1500.0));

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0));
        let run = |app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| app.filter_dialog(ctx),
            )
        };
        let open_popup = |app: &mut SheetApp| {
            let range = app.wb.sheet(0).filter.as_ref().unwrap().range;
            app.dialogs.data.filter_popup = FilterPopup::open_for_range(
                app.wb.sheet(0),
                &app.wb.styles,
                app.wb.date_system,
                app.doc_gen,
                range,
                0,
                egui::pos2(60.0, 60.0),
                Some(ctx.clone()),
            );
            let _ = run(app, vec![egui::Event::PointerMoved(egui::pos2(5.0, 5.0))]);
            run(app, vec![egui::Event::PointerMoved(egui::pos2(5.0, 5.0))])
        };
        let click_at = |app: &mut SheetApp, pos: egui::Pos2| {
            let _ = run(app, vec![egui::Event::PointerMoved(pos)]);
            let _ = run(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            run(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            )
        };

        // 1. Not hovered -> 「仅筛选此项」 is hidden; hovering "(全选)" must NOT show it.
        let out = open_popup(&mut app);
        assert!(locate(&out, "仅筛选此项").is_none());
        let select_all_rect = locate(&out, "(全选)").expect("(全选) row");
        let out_all = run(
            &mut app,
            vec![egui::Event::PointerMoved(select_all_rect.center())],
        );
        assert!(
            locate(&out_all, "仅筛选此项").is_none(),
            "(全选) row must never show 仅筛选此项"
        );

        // 2. Hover "华南" -> reveals 「仅筛选此项」 (including AccessKit button); clicking applies & closes immediately!
        let south_rect = locate(&out_all, "华南").expect("华南 row");
        let out_hov = run(&mut app, vec![egui::Event::PointerMoved(south_rect.center())]);
        let only_rect = locate(&out_hov, "仅筛选此项").expect("hovering 华南 must show 仅筛选此项");
        let has_a11y_only = out_hov
            .platform_output
            .accesskit_update
            .as_ref()
            .is_some_and(|u| u.nodes.iter().any(|(_, n)| n.label() == Some("仅筛选此项")));
        assert!(has_a11y_only, "AccessKit must expose 仅筛选此项 button");
        let undo_before = app.undo.depth().0;
        let _ = click_at(&mut app, only_rect.center());
        assert!(app.dialogs.data.filter_popup.is_none(), "clicking 仅筛选此项 must close popup immediately");
        {
            let sh = app.wb.sheet(0);
            assert!(sh.hidden_rows.contains(&1));
            assert!(!sh.hidden_rows.contains(&2), "华南 row 2 must stay visible");
            assert!(sh.hidden_rows.contains(&3));
            assert!(sh.hidden_rows.contains(&4));
            assert!(sh.hidden_rows.contains(&5));
            assert_eq!(sh.value(7, 1), Value::Number(200.0));
        }
        assert_eq!(app.undo.depth().0, undo_before + 1);

        // 3. No-op when clicking 「仅筛选此项」 on the already-isolated item ("华南"): zero extra undo!
        let out_noop = open_popup(&mut app);
        let south_rect2 = locate(&out_noop, "华南").expect("华南 row on reopen");
        let out_hov2 = run(&mut app, vec![egui::Event::PointerMoved(south_rect2.center())]);
        let only_rect2 = locate(&out_hov2, "仅筛选此项").expect("仅筛选此项 on 华南");
        let depth_before_noop = app.undo.depth();
        let _ = click_at(&mut app, only_rect2.center());
        assert!(app.dialogs.data.filter_popup.is_none());
        assert_eq!(app.undo.depth(), depth_before_noop, "repeating 仅筛选此项 on same item must be a no-op");

        // 4. Undo & Redo work cleanly in one step.
        assert!(app.apply_undo(false));
        assert!(app.wb.sheet(0).hidden_rows.is_empty());
        assert_eq!(app.wb.sheet(0).value(7, 1), Value::Number(1500.0));
        assert!(app.apply_undo(true));
        assert!(!app.wb.sheet(0).hidden_rows.contains(&2));
        assert!(app.wb.sheet(0).hidden_rows.contains(&1));
        assert_eq!(app.wb.sheet(0).value(7, 1), Value::Number(200.0));

        // 5. Search active + add_search_to_selection=true: clicking 「仅筛选此项」 on "华北" still isolates ONLY "华北"!
        let _ = open_popup(&mut app);
        {
            let pop = app.dialogs.data.filter_popup.as_mut().unwrap();
            pop.search = "华".into();
            pop.list.add_search_to_selection = true;
        }
        let out_search = run(&mut app, vec![egui::Event::PointerMoved(egui::pos2(5.0, 5.0))]);
        let north_rect = locate(&out_search, "华北").expect("华北 row in search");
        let out_hov_n = run(&mut app, vec![egui::Event::PointerMoved(north_rect.center())]);
        let only_rect_n = locate(&out_hov_n, "仅筛选此项").expect("仅筛选此项 in search mode");
        let _ = click_at(&mut app, only_rect_n.center());
        assert!(app.dialogs.data.filter_popup.is_none());
        {
            let sh = app.wb.sheet(0);
            assert!(sh.hidden_rows.contains(&1));
            assert!(sh.hidden_rows.contains(&2), "must NOT keep 华南 when clicking 仅筛选此项 on 华北");
            assert!(sh.hidden_rows.contains(&3));
            assert!(!sh.hidden_rows.contains(&4), "华北 row 4 must be visible");
            assert!(sh.hidden_rows.contains(&5));
            assert_eq!(sh.value(7, 1), Value::Number(400.0));
        }

        // 6. Blanks row: clicking 「仅筛选此项」 on "（空白）" keeps ONLY blank row 5.
        let out_b = open_popup(&mut app);
        let blank_rect = locate(&out_b, "（空白）").expect("（空白） row");
        let out_hov_b = run(&mut app, vec![egui::Event::PointerMoved(blank_rect.center())]);
        let only_rect_b = locate(&out_hov_b, "仅筛选此项").expect("仅筛选此项 on blanks");
        let _ = click_at(&mut app, only_rect_b.center());
        assert!(app.dialogs.data.filter_popup.is_none());
        {
            let sh = app.wb.sheet(0);
            assert!(sh.hidden_rows.contains(&1) && sh.hidden_rows.contains(&4));
            assert!(!sh.hidden_rows.contains(&5), "blank row 5 must stay visible");
            assert_eq!(sh.value(7, 1), Value::Number(500.0));
        }

        // 7. Clears stale criteria/top/dynamic rules and isolates "华东" (rows 1 & 3, SUBTOTAL = 400).
        {
            let f = app.wb.sheet_mut(0).filter.as_mut().unwrap();
            f.criteria.insert(0, Criterion::new(CmpOp::Eq, "华北"));
            f.dynamic_filters.insert(0, sheetcore::sort_filter::DynamicFilter::AboveAverage);
        }
        let out_e = open_popup(&mut app);
        let east_rect = locate(&out_e, "华东").expect("华东 row");
        let out_hov_e = run(&mut app, vec![egui::Event::PointerMoved(east_rect.center())]);
        let only_rect_e = locate(&out_hov_e, "仅筛选此项").expect("仅筛选此项 on 华东");
        let _ = click_at(&mut app, only_rect_e.center());
        assert!(app.dialogs.data.filter_popup.is_none());
        {
            let sh = app.wb.sheet(0);
            let f = sh.filter.as_ref().unwrap();
            assert!(f.criteria.is_empty() && f.dynamic_filters.is_empty());
            assert!(!sh.hidden_rows.contains(&1) && !sh.hidden_rows.contains(&3));
            assert!(sh.hidden_rows.contains(&2) && sh.hidden_rows.contains(&4) && sh.hidden_rows.contains(&5));
            assert_eq!(sh.value(7, 1), Value::Number(400.0));
        }

        // 8. Sheet protection (allow_auto_filter = false) rejects 「仅筛选此项」 with zero mutation.
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection {
            sheet: true,
            ..Default::default()
        });
        let depth_prot = app.undo.depth();
        let hidden_prot = app.wb.sheet(0).hidden_rows.clone();
        let out_p = open_popup(&mut app);
        let south_rect_p = locate(&out_p, "华南").expect("华南 row under protection");
        let out_hov_p = run(&mut app, vec![egui::Event::PointerMoved(south_rect_p.center())]);
        let only_rect_p = locate(&out_hov_p, "仅筛选此项").expect("仅筛选此项 under protection");
        let _ = click_at(&mut app, only_rect_p.center());
        assert!(app.dialogs.data.filter_popup.is_none());
        assert_eq!(app.undo.depth(), depth_prot);
        assert_eq!(app.wb.sheet(0).hidden_rows, hidden_prot);
        app.wb.sheet_mut(0).protection = None;

        // 9. XLSX save & reopen roundtrip preserves the 「仅筛选此项」 filter ("华东").
        let path = env.path("hover_only_roundtrip.xlsx");
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        let reloaded = sheetcore::xlsx::load(&path).unwrap();
        let rf = reloaded.sheet(0).filter.as_ref().expect("filter preserved in xlsx");
        assert_eq!(rf.allows.get(&0), Some(&HashSet::from(["华东".to_owned()])));
        assert_eq!(reloaded.sheet(0).hidden_rows, app.wb.sheet(0).hidden_rows);

        // 10. O(1) `into_only_item_for_apply` single-item column returns all_on = true.
        let mut single_sheet = Sheet::new("Single");
        single_sheet.set(0, 0, Cell { value: Value::Text("Col".into()), formula: None });
        single_sheet.set(1, 0, Cell { value: Value::Text("OnlyVal".into()), formula: None });
        let single_list = Choices::prepare(
            FilterColumn::new(&single_sheet, (0, 0, 1, 0), 0),
            None,
            &HashMap::new(),
            None,
            &AtomicBool::new(false),
        )
        .unwrap();
        let (set, all_on, cnt) = single_list.into_only_item_for_apply(0);
        assert!(all_on && set.is_empty() && cnt == 1);
    }

    #[test]
    fn filter_popup_and_context_menu_filter_by_cf_colors_with_undo_and_large_bg_load() {
        use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
        let _env = crate::test_env::TestEnv::new("filter_cf_colors_ui");
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = SheetApp::new_with_context(&ctx, None);

        let pink = [255, 199, 206];
        let dark_red = [156, 0, 6];
        let orange = [237, 125, 49];
        let cf_green_font = [0, 128, 0];

        let pink_red_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some(pink),
            color: dark_red,
            ..Default::default()
        });
        {
            app.wb.sheet_mut(0).name = "Receivable".into();
            let mut ref_sh = Sheet::new("Marked");
            ref_sh.set(0, 0, Cell { value: Value::Text("BH085".into()), formula: None });
            ref_sh.set(1, 0, Cell { value: Value::Text("E5464".into()), formula: None });
            app.wb.sheets.push(ref_sh);

            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("柜号".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("状态".into()), formula: None });
            let rows = [
                ("BH085", "A", true),  // r=1: static pink -> CF orange
                ("E5464", "A", true),  // r=2: static pink -> CF orange
                ("YH909", "B", true),  // r=3: stays pink
                ("BH085", "B", true),  // r=4: static pink -> CF orange
                ("YH275", "B", true),  // r=5: stays pink
                ("PLAIN", "B", false), // r=6: no fill + CF green font
            ];
            for (i, &(code, st, has_pink)) in rows.iter().enumerate() {
                let r = (i + 1) as u32;
                sh.set(r, 0, Cell { value: Value::Text(code.into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Text(st.into()), formula: None });
                if has_pink {
                    sh.set_style(r, 0, pink_red_sid);
                }
            }
            sh.cf.dxfs.push(Dxf { fill: Some(orange), ..Default::default() });
            sh.cf.dxfs.push(Dxf { color: Some(cf_green_font), ..Default::default() });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(1, 0, 6, 0)],
                pivot: false,
                rules: vec![
                    CfRule {
                        priority: 1,
                        stop: false,
                        kind: CfKind::Expr {
                            formula: "COUNTIF(Marked!$A$1:$A$2,A2)>0".into(),
                            dxf: 0,
                        },
                    },
                    CfRule {
                        priority: 2,
                        stop: false,
                        kind: CfKind::Text {
                            contains: "PLAIN".into(),
                            dxf: 1,
                        },
                    },
                ],
            });
            sh.filter = Some(Filter::new(0, 0, 6, 1));
        }

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0));
        let run = |app: &mut SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| app.filter_dialog(ctx),
            )
        };
        let a11y_contains = |out: &egui::FullOutput, needle: &str| -> Option<egui::Pos2> {
            let upd = out.platform_output.accesskit_update.as_ref()?;
            upd.nodes
                .iter()
                .filter(|(_, n)| n.label().is_some_and(|l| l.contains(needle)))
                .filter_map(|(_, n)| n.bounds())
                .map(|b| egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32))
                .next()
        };
        let click = |app: &mut SheetApp, pos: egui::Pos2| {
            let _ = run(app, vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: egui::Modifiers::NONE }]);
            let _ = run(app, vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: egui::Modifiers::NONE }]);
        };

        // 1. Open FilterPopup on Col A: Orange (#ED7D31), Pink (#FFC7CE), and CF Green font (#008000) must all appear!
        let mut pop = FilterPopup::open_for_range_in_workbook(
            &app.wb,
            0,
            app.doc_gen,
            (0, 0, 6, 1),
            0,
            egui::pos2(60.0, 60.0),
            Some(ctx.clone()),
        )
        .unwrap();
        pop.color_open = true;
        app.dialogs.data.filter_popup = Some(pop);
        let _ = run(&mut app, vec![]);
        let out = run(&mut app, vec![]);
        let orange_pos = a11y_contains(&out, "#ED7D31").expect("CF orange fill swatch must exist");
        assert!(a11y_contains(&out, "#FFC7CE").is_some(), "pink fill swatch must exist");
        assert!(a11y_contains(&out, "#008000").is_some(), "CF green font swatch must exist");

        // 2. Click Orange swatch -> keeps rows 1, 2, 4; hides rows 3, 5, 6.
        click(&mut app, orange_pos);
        assert_eq!(
            (1..=6).filter(|r| !app.wb.sheet(0).hidden_rows.contains(r)).collect::<Vec<_>>(),
            vec![1, 2, 4]
        );

        // 3. Multi-select Pink swatch -> OR keeps rows 1..=5; hides row 6.
        let out = run(&mut app, vec![]);
        let pink_pos = a11y_contains(&out, "#FFC7CE").expect("pink swatch");
        click(&mut app, pink_pos);
        assert_eq!(
            (1..=6).filter(|r| !app.wb.sheet(0).hidden_rows.contains(r)).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );

        // 4. Toggle Orange OFF -> keeps ONLY visually-Pink rows 3, 5 (NOT CF-orange rows 1, 2, 4!).
        let out = run(&mut app, vec![]);
        let orange_pos2 = a11y_contains(&out, "#ED7D31").expect("orange swatch still visible");
        click(&mut app, orange_pos2);
        assert_eq!(
            (1..=6).filter(|r| !app.wb.sheet(0).hidden_rows.contains(r)).collect::<Vec<_>>(),
            vec![3, 5]
        );

        // 5. Undo restores OR (1..=5); Redo restores Pink-only (3, 5).
        app.dialogs.data.filter_popup = None;
        app.do_undo(false);
        assert_eq!(
            (1..=6).filter(|r| !app.wb.sheet(0).hidden_rows.contains(r)).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        app.do_undo(true);
        assert_eq!(
            (1..=6).filter(|r| !app.wb.sheet(0).hidden_rows.contains(r)).collect::<Vec<_>>(),
            vec![3, 5]
        );

        // 6. Right-click 「按所选单元格的填充色筛选」 on CF-orange cell (1, 0) must filter by ORANGE, NOT static pink!
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        app.filter_by_cell_fill_color();
        assert_eq!(
            app.wb.sheet(0).filter.as_ref().unwrap().col_colors(0),
            vec![sheetcore::sort_filter::ColorFilter::Fill(Some(orange))]
        );
        assert_eq!(
            (1..=6).filter(|r| !app.wb.sheet(0).hidden_rows.contains(r)).collect::<Vec<_>>(),
            vec![1, 2, 4]
        );

        // 7. Right-click 「按所选单元格的字体色筛选」 on CF-green-font cell (6, 0) must filter by CF green font!
        app.sel = (6, 0);
        app.sel_end = (6, 0);
        app.filter_by_cell_font_color();
        assert_eq!(
            app.wb.sheet(0).filter.as_ref().unwrap().col_colors(0),
            vec![sheetcore::sort_filter::ColorFilter::Font(cf_green_font)]
        );
        assert_eq!(
            (1..=6).filter(|r| !app.wb.sheet(0).hidden_rows.contains(r)).collect::<Vec<_>>(),
            vec![6]
        );

        // 8. Large-range (> 2048 rows) background thread snapshot preserves cross-sheet formula CF colors!
        let mut big_wb = Workbook::new_blank();
        big_wb.sheets[0].name = "Big".into();
        let mut big_ref = Sheet::new("BigMarked");
        big_ref.set(0, 0, Cell { value: Value::Text("HIT".into()), formula: None });
        big_wb.sheets.push(big_ref);
        {
            let sh = &mut big_wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Code".into()), formula: None });
            for r in 1..=2_100u32 {
                let v = if r % 100 == 0 { "HIT" } else { "MISS" };
                sh.set(r, 0, Cell { value: Value::Text(v.into()), formula: None });
            }
            sh.cf.dxfs.push(Dxf { fill: Some(orange), ..Default::default() });
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(1, 0, 2_100, 0)],
                pivot: false,
                rules: vec![CfRule {
                    priority: 1,
                    stop: false,
                    kind: CfKind::Expr {
                        formula: "COUNTIF(BigMarked!$A$1:$A$1,A2)>0".into(),
                        dxf: 0,
                    },
                }],
            });
            sh.filter = Some(Filter::new(0, 0, 2_100, 0));
        }
        let mut big_pop = FilterPopup::open_for_range_in_workbook(
            &big_wb,
            0,
            1,
            (0, 0, 2_100, 0),
            0,
            egui::pos2(20.0, 20.0),
            Some(ctx.clone()),
        )
        .unwrap();
        let meta_rx = big_pop.meta_loading.take().expect("large range spawns background meta worker");
        let meta_big = meta_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("background CF meta completes");
        let orange_idx = meta_big
            .fill_colors
            .iter()
            .position(|&c| c == Some(orange))
            .expect("background meta must include CF orange");
        assert_eq!(meta_big.fill_color_counts[orange_idx], 21);
    }

    #[test]
    fn autofilter_duplicates_expands_contiguous_rows_aligns_user_hidden_and_clears_same_col_color() {
        let env = crate::test_env::TestEnv::new("autofilter_dup_three_root_causes");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        fn find_text_rect(
            shapes: &[egui::epaint::Shape],
            needle: &str,
            out: &mut Option<egui::Rect>,
        ) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => {
                        if ts.galley.job.text == needle && out.is_none() {
                            *out = Some(ts.visual_bounding_rect());
                        }
                    }
                    egui::epaint::Shape::Vec(inner) => find_text_rect(inner, needle, out),
                    _ => {}
                }
            }
        }
        let locate = |out: &egui::FullOutput, needle: &str| -> Option<egui::Rect> {
            let mut found = None;
            for clipped in &out.shapes {
                find_text_rect(std::slice::from_ref(&clipped.shape), needle, &mut found);
                if found.is_some() {
                    break;
                }
            }
            found
        };
        let a11y_contains = |out: &egui::FullOutput, needle: &str| -> Option<egui::Pos2> {
            let upd = out.platform_output.accesskit_update.as_ref()?;
            upd.nodes
                .iter()
                .filter(|(_, n)| n.label().is_some_and(|l| l.contains(needle)))
                .filter_map(|(_, n)| n.bounds())
                .map(|b| egui::pos2(((b.x0 + b.x1) * 0.5) as f32, ((b.y0 + b.y1) * 0.5) as f32))
                .next()
        };

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0));
        let run = |app: &mut SheetApp, events: Vec<egui::Event>| -> egui::FullOutput {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| app.filter_dialog(ctx),
            )
        };
        let click = |app: &mut SheetApp, pos: egui::Pos2| {
            let _ = run(app, vec![egui::Event::PointerMoved(pos)]);
            let _ = run(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            run(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            )
        };
        let open_popup = |app: &mut SheetApp, col: u32| -> egui::FullOutput {
            let range = app.wb.sheet(0).ordinary_filter().unwrap().range;
            app.dialogs.data.filter_popup = FilterPopup::open_for_range_in_workbook(
                &app.wb,
                0,
                app.doc_gen,
                range,
                col,
                egui::pos2(60.0, 60.0),
                Some(ctx.clone()),
            );
            let _ = run(app, vec![]);
            run(app, vec![])
        };

        // ========== Scenario A: Contiguous appended rows below ordinary AutoFilter ==========
        let mut app = SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(1, 0, Cell { value: Value::Text("柜号".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Text("金额".into()), formula: None });
            for (r, code, amt) in [
                (2u32, "宝纺-BH849", 100.0),
                (3, "宝纺-BH849", 200.0),
                (4, "三和-TH062", 300.0),
                (5, "华雅-CE2473", 400.0),
                // Newly appended contiguous single rows directly below filter.range.2 (5)
                (6, "宝纺-BH910", 500.0),
                (7, "宝纺-BH911", 600.0),
                (8, "宝纺-BH912", 700.0),
            ] {
                sh.set(r, 0, Cell { value: Value::Text(code.into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Number(amt), formula: None });
            }
            sh.set(9, 0, Cell { value: Value::Text("合计".into()), formula: None });
            sh.set(
                9,
                1,
                Cell {
                    value: Value::Empty,
                    formula: Some("=SUBTOTAL(109,B3:B9)".into()),
                },
            );
            // Blank row 10 + unrelated note at row 11
            sh.set(11, 0, Cell { value: Value::Text("备注".into()), formula: None });
            sh.filter = Some(Filter::new(1, 0, 5, 1));
        }
        app.recalc_all_and_deps_adaptive();
        app.wb.dirty = false;
        assert_eq!(app.wb.sheet(0).value(9, 1), Value::Number(2800.0));

        // M6 no-op: opening popup on unfiltered sheet and clicking 确定 without changing anything
        // leaves filter.range, undo depth, and dirty untouched.
        let out_noop = open_popup(&mut app, 0);
        assert_eq!(
            app.dialogs.data.filter_popup.as_ref().unwrap().effective_range,
            (1, 0, 8, 1),
            "effective_range must include rows 6..=8 and exclude SUBTOTAL row 9 and row 11"
        );
        assert_eq!(app.dialogs.data.filter_popup.as_ref().unwrap().list.total_rows, 7);
        let ok_noop = locate(&out_noop, "确定").expect("确定 button");
        let _ = click(&mut app, ok_noop.center());
        assert!(app.dialogs.data.filter_popup.is_none());
        assert_eq!(app.wb.sheet(0).ordinary_filter().unwrap().range, (1, 0, 5, 1));
        assert_eq!(app.undo.depth().0, 0);
        assert!(!app.wb.dirty);

        // M6 protection refusal: ProtOp::AutoFilter denied must not expand range or mutate sheet.
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection {
            sheet: true,
            ..Default::default()
        });
        let out_prot = open_popup(&mut app, 0);
        let dup_prot = locate(&out_prot, "重复项").expect("重复项 under protection");
        let out_prot2 = click(&mut app, dup_prot.center());
        let ok_prot = locate(&out_prot2, "确定").expect("确定 under protection");
        let _ = click(&mut app, ok_prot.center());
        assert_eq!(app.wb.sheet(0).ordinary_filter().unwrap().range, (1, 0, 5, 1));
        assert!(app.wb.sheet(0).hidden_rows.is_empty());
        assert_eq!(app.undo.depth().0, 0);
        app.wb.sheet_mut(0).protection = None;

        // Real flow: click 重复项 + 确定 -> appended single rows 6..=8 are hidden, 0 singles copied!
        let out = open_popup(&mut app, 0);
        let dup_rect = locate(&out, "重复项").expect("重复项 pill");
        let out2 = click(&mut app, dup_rect.center());
        assert_eq!(app.dialogs.data.filter_popup.as_ref().unwrap().list.preview_apply_rows(), 2);
        let ok_rect = locate(&out2, "确定").expect("确定 button");
        let _ = click(&mut app, ok_rect.center());
        assert!(app.dialogs.data.filter_popup.is_none());
        {
            let sh = app.wb.sheet(0);
            assert_eq!(sh.ordinary_filter().unwrap().range, (1, 0, 8, 1));
            assert_eq!(
                (2..=8).filter(|r| !sh.hidden_rows.contains(r)).collect::<Vec<_>>(),
                vec![2, 3]
            );
            assert!(!sh.hidden_rows.contains(&9), "trailing SUBTOTAL row must remain visible");
            assert_eq!(sh.value(9, 1), Value::Number(300.0));
        }
        // Full-column Ctrl+C (excluding row 9 & 11 by copying A2:A9, and also verify row 2..=8 copy)
        app.sel = (1, 0);
        app.sel_end = (8, 0);
        app.clip_copy(false, &ctx);
        let copied: Vec<String> = app
            .clipboard
            .clip
            .as_ref()
            .unwrap()
            .cells
            .iter()
            .map(|row| row[0].0.value.display())
            .collect();
        assert_eq!(copied, vec!["柜号", "宝纺-BH849", "宝纺-BH849"]);

        // XLSX save & reload roundtrip preserves expanded <autoFilter ref="A2:B9"/> and hidden rows.
        let rt_path = env.path("expanded_dup_roundtrip.xlsx");
        sheetcore::xlsx::save_atomic(&rt_path, &app.wb).unwrap();
        let reloaded = sheetcore::xlsx::load(&rt_path).unwrap();
        assert_eq!(reloaded.sheet(0).ordinary_filter().unwrap().range, (1, 0, 8, 1));
        assert_eq!(reloaded.sheet(0).hidden_rows, app.wb.sheet(0).hidden_rows);

        // Undo restores original (1,0,5,1) and empty hidden_rows; Redo restores (1,0,8,1).
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).ordinary_filter().unwrap().range, (1, 0, 5, 1));
        assert!(app.wb.sheet(0).hidden_rows.is_empty());
        app.do_undo(true);
        assert_eq!(app.wb.sheet(0).ordinary_filter().unwrap().range, (1, 0, 8, 1));
        assert!(app.wb.sheet(0).hidden_rows.contains(&6));

        // Right-click filter_by_cell_value on a newly appended row below filter.range.2 works!
        app.wb.sheet_mut(0).set(9, 0, Cell { value: Value::Text("宝纺-BH999".into()), formula: None });
        app.wb.sheet_mut(0).set(9, 1, Cell { value: Value::Number(999.0), formula: None });
        app.sel = (9, 0);
        app.sel_end = (9, 0);
        app.filter_by_cell_value();
        assert_eq!(app.wb.sheet(0).ordinary_filter().unwrap().range, (1, 0, 9, 1));
        assert_eq!(
            (2..=9).filter(|r| !app.wb.sheet(0).hidden_rows.contains(r)).collect::<Vec<_>>(),
            vec![9]
        );

        // reapply_filter absorbs another appended contiguous row and hides it cleanly.
        app.wb.sheet_mut(0).set(10, 0, Cell { value: Value::Text("宝纺-BH998".into()), formula: None });
        app.wb.sheet_mut(0).set(10, 1, Cell { value: Value::Number(998.0), formula: None });
        assert!(app.reapply_filter());
        assert_eq!(app.wb.sheet(0).ordinary_filter().unwrap().range, (1, 0, 11, 1));
        assert!(app.wb.sheet(0).hidden_rows.contains(&10));
        assert!(app.wb.sheet(0).hidden_rows.contains(&11));

        // ========== Scenario B: hidden_rows_user (collapsed row outline) alignment ==========
        let mut app_u = SheetApp::new_with_context(&ctx, None);
        let orange = [237, 125, 49];
        let orange_sid = app_u.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some(orange),
            ..Default::default()
        });
        let date_sid = app_u.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        {
            let sh = app_u.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("柜号".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("日期".into()), formula: None });
            let d1 = sheetcore::formula::functions::date_to_serial_in(
                sheetcore::model::DateSystem::D1900, 2026, 12, 14,
            )
            .unwrap();
            let d2 = sheetcore::formula::functions::date_to_serial_in(
                sheetcore::model::DateSystem::D1900, 2026, 12, 15,
            )
            .unwrap();
            for (r, code, d, colored) in [
                (1u32, "宝纺-BH849", d1, true),
                (2, "宝纺-BH849", d1, true),
                (3, "宝纺-BH910", d2, true), // visible
                (4, "宝纺-BH910", d2, true), // collapsed outline / manual hidden!
                (5, "华雅-ONLY", d2, false), // collapsed outline / manual hidden!
                (6, "华雅-ONLY", d2, false), // collapsed outline / manual hidden!
            ] {
                sh.set(r, 0, Cell { value: Value::Text(code.into()), formula: None });
                if colored {
                    sh.set_style(r, 0, orange_sid);
                }
                sh.set(r, 1, Cell { value: Value::Number(d), formula: None });
                sh.set_style(r, 1, date_sid);
            }
            sh.hidden_rows_user.insert_range(4, 6);
            sh.filter = Some(Filter::new(0, 0, 6, 1));
        }
        let _ = open_popup(&mut app_u, 0);
        {
            let pop = app_u.dialogs.data.filter_popup.as_ref().unwrap();
            // Only visible rows 1..=3 are counted: BH849 (2), BH910 (1); 华雅-ONLY excluded completely.
            assert_eq!(pop.list.total_rows, 3);
            let cnt_of = |name: &str| {
                pop.list
                    .items
                    .iter()
                    .position(|(v, _)| v == name)
                    .map(|i| pop.list.counts[i])
            };
            assert_eq!(cnt_of("宝纺-BH849"), Some(2));
            assert_eq!(cnt_of("宝纺-BH910"), Some(1));
            assert_eq!(cnt_of("华雅-ONLY"), None);
            let meta = pop.meta.as_ref().unwrap();
            let orange_idx = meta.fill_colors.iter().position(|&c| c == Some(orange)).unwrap();
            assert_eq!(meta.fill_color_counts[orange_idx], 3, "color count must exclude hidden_rows_user");
        }
        // Unhiding row 4 while popup stays open refreshes popup via hidden_rows_user_rev!
        app_u.wb.sheet_mut(0).hidden_rows_user.remove(&4);
        let _ = run(&mut app_u, vec![]);
        {
            let pop = app_u.dialogs.data.filter_popup.as_ref().unwrap();
            let idx910 = pop.list.items.iter().position(|(v, _)| v == "宝纺-BH910").unwrap();
            assert_eq!(pop.list.counts[idx910], 2, "unhiding row 4 must live-refresh popup count to 2");
        }
        // Re-hide row 4 -> count drops back to 1 -> click 重复项 + 确定 -> 0 visible singles!
        app_u.wb.sheet_mut(0).hidden_rows_user.insert(4);
        let out_u2 = run(&mut app_u, vec![]);
        let dup_u = locate(&out_u2, "重复项").expect("重复项 in outline test");
        let out_u3 = click(&mut app_u, dup_u.center());
        let ok_u = locate(&out_u3, "确定").expect("确定 in outline test");
        let _ = click(&mut app_u, ok_u.center());
        {
            let sh = app_u.wb.sheet(0);
            let visible: Vec<u32> = (1..=6)
                .filter(|r| !sh.hidden_rows.contains(r) && !sh.hidden_rows_user.contains(r))
                .collect();
            assert_eq!(visible, vec![1, 2], "BH910 must NOT leak as a visible single");
            assert_eq!(
                sh.hidden_rows_user.intervals(),
                &[(4, 6)],
                "AutoFilter must preserve hidden_rows_user"
            );
        }
        // Date column meta also excludes hidden_rows_user (row 4..=6 hidden -> 2026-12-15 has count 1, not 4)
        let _ = open_popup(&mut app_u, 1);
        {
            let pop_d = app_u.dialogs.data.filter_popup.as_ref().unwrap();
            let meta_d = pop_d.meta.as_ref().unwrap();
            assert_eq!(meta_d.date_counts.get(&(2026, 12, 14)), Some(&2));
            assert_eq!(meta_d.date_counts.get(&(2026, 12, 15)), None, "filtered + user-hidden rows excluded");
        }
        app_u.dialogs.data.filter_popup = None;

        // Async background worker (> 2048 rows) also excludes hidden_rows_user in both list & meta!
        let mut big_wb = Workbook::new_blank();
        let big_orange = big_wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some(orange),
            ..Default::default()
        });
        {
            let sh = &mut big_wb.sheets[0];
            sh.set(0, 0, Cell { value: Value::Text("Code".into()), formula: None });
            for r in 1..=2_100u32 {
                let code = if r <= 2 { "DUP" } else if r <= 4 { "HALF_HIDDEN" } else { "OTHER" };
                sh.set(r, 0, Cell { value: Value::Text(code.into()), formula: None });
                if r <= 4 {
                    sh.set_style(r, 0, big_orange);
                }
            }
            sh.hidden_rows_user.insert(4); // hides 1 of the 2 HALF_HIDDEN rows
            sh.filter = Some(Filter::new(0, 0, 2_100, 0));
        }
        let mut big_pop = FilterPopup::open_for_range_in_workbook(
            &big_wb,
            0,
            1,
            (0, 0, 2_100, 0),
            0,
            egui::pos2(20.0, 20.0),
            Some(ctx.clone()),
        )
        .unwrap();
        let bg_list = big_pop
            .loading
            .take()
            .expect("bg choices")
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        let bg_meta = big_pop
            .meta_loading
            .take()
            .expect("bg meta")
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        let hh_idx = bg_list.items.iter().position(|(v, _)| v == "HALF_HIDDEN").unwrap();
        assert_eq!(bg_list.counts[hh_idx], 1, "async worker must exclude hidden_rows_user");
        let bg_orange_idx = bg_meta.fill_colors.iter().position(|&c| c == Some(orange)).unwrap();
        assert_eq!(bg_meta.fill_color_counts[bg_orange_idx], 3, "async meta must exclude hidden_rows_user");

        // ========== Scenario C: Same-column color filter mutual exclusion ==========
        let mut app_c = SheetApp::new_with_context(&ctx, None);
        let orange_c = app_c.wb.styles.intern(sheetcore::style::CellStyle {
            fill: Some(orange),
            ..Default::default()
        });
        {
            let sh = app_c.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("柜号".into()), formula: None });
            for (r, code, colored) in [
                (1u32, "宝纺-BH849", true),
                (2, "宝纺-BH849", true),
                (3, "宝纺-BH910", true), // single row manually colored orange!
                (4, "三和-TH062", false),
            ] {
                sh.set(r, 0, Cell { value: Value::Text(code.into()), formula: None });
                if colored {
                    sh.set_style(r, 0, orange_c);
                }
            }
            let mut f = Filter::new(0, 0, 4, 0);
            f.set_col_colors(0, vec![sheetcore::sort_filter::ColorFilter::Fill(Some(orange))]);
            sh.filter = Some(f);
        }
        app_c.recalc_filter_hidden();
        assert_eq!(
            (1..=4).filter(|r| !app_c.wb.sheet(0).hidden_rows.contains(r)).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        // 1. Clicking 重复项 + 确定 clears stale same-column color_filters and hides single BH910!
        let out_c = open_popup(&mut app_c, 0);
        let dup_c = locate(&out_c, "重复项").expect("重复项 over color filter");
        let out_c2 = click(&mut app_c, dup_c.center());
        let ok_c = locate(&out_c2, "确定").expect("确定 over color filter");
        let _ = click(&mut app_c, ok_c.center());
        {
            let sh = app_c.wb.sheet(0);
            let f = sh.filter.as_ref().unwrap();
            assert!(f.color_filters.is_empty() && f.multi_color_filters.is_empty());
            assert_eq!(
                (1..=4).filter(|r| !sh.hidden_rows.contains(r)).collect::<Vec<_>>(),
                vec![1, 2],
                "stale orange color filter must not leak single row 3"
            );
        }
        // Undo restores the Orange color filter cleanly.
        app_c.do_undo(false);
        assert_eq!(
            app_c.wb.sheet(0).filter.as_ref().unwrap().col_colors(0),
            vec![sheetcore::sort_filter::ColorFilter::Fill(Some(orange))]
        );
        // Redo restores the 重复项 allows filter.
        app_c.do_undo(true);

        // 2. Switching from active `allows` to Color Filter via popup clears `allows`, keeps popup open,
        // and clicking 确定 without touching checkboxes preserves the Color Filter!
        let _ = open_popup(&mut app_c, 0);
        app_c.dialogs.data.filter_popup.as_mut().unwrap().color_open = true;
        let _ = run(&mut app_c, vec![]);
        let out_col = run(&mut app_c, vec![]);
        let orange_pos = a11y_contains(&out_col, "#ED7D31").expect("orange swatch");
        let _ = click(&mut app_c, orange_pos);
        assert!(app_c.dialogs.data.filter_popup.is_some(), "popup stays open after color pick");
        {
            let f = app_c.wb.sheet(0).filter.as_ref().unwrap();
            assert!(f.allows.is_empty(), "picking color filter must clear stale allows on same col");
            assert_eq!(f.col_colors(0), vec![sheetcore::sort_filter::ColorFilter::Fill(Some(orange))]);
        }
        let out_after_col = run(&mut app_c, vec![]);
        let ok_keep_col = locate(&out_after_col, "确定").expect("确定 to dismiss after color pick");
        let _ = click(&mut app_c, ok_keep_col.center());
        assert!(app_c.dialogs.data.filter_popup.is_none());
        assert_eq!(
            app_c.wb.sheet(0).filter.as_ref().unwrap().col_colors(0),
            vec![sheetcore::sort_filter::ColorFilter::Fill(Some(orange))],
            "clicking 确定 without touching checkboxes must keep the picked color filter"
        );
    }

    #[test]
    fn fast_numeric_filter_keeps_only_the_requested_large_identifier() {
        let mut wb = sheetcore::Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::text("ID"), formula: None });
        for row in 1..=3 {
            let id = 1_000_000_000_000.0 + (row - 1) as f64;
            sh.set(row, 0, Cell { value: Value::Number(id), formula: None });
        }
        for op in [CmpOp::Eq, CmpOp::Ne] {
            let mut filter = Filter::new(0, 0, 3, 0);
            filter.criteria.insert(0, Criterion::new(op, "1000000000000"));
            let hidden = compute_filter_hidden_fast(wb.sheet(0), &filter);
            assert_eq!(hidden, filter.hidden_row_intervals_in_workbook(&wb, 0));
            for row in 1..=3 {
                assert_eq!(hidden.contains(&row), (op == CmpOp::Eq) != (row == 1));
            }
        }
    }

    #[test]
    fn fast_numeric_filter_matches_calculated_amounts_without_swallowing_cents() {
        use sheetcore::formula::{FValue, recalc_all, set_formula};

        for (formula, amount, criterion) in [
            ("=10000.1+0.2", 10_000.3, "10000.30"),
            ("=-10000.1-0.2", -10_000.3, "-10000.30"),
            ("=10000+0.05+0.05+0.05+0.05", 10_000.2, "10000.20"),
            ("=-10000-0.05-0.05-0.05-0.05", -10_000.2, "-10000.20"),
            ("=10^12", 1_000_000_000_000.0, "1000000000000.00"),
        ] {
            let mut wb = sheetcore::Workbook::new_blank();
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::text("Amount"), formula: None });
            set_formula(sh, 1, 0, formula, FValue::Empty);
            for (r, v) in [(2, amount), (3, amount + 0.01), (4, amount - 0.01)] {
                sh.set(r, 0, Cell { value: Value::Number(v), formula: None });
            }
            recalc_all(&mut wb);
            for op in [CmpOp::Eq, CmpOp::Ne] {
                let mut filter = Filter::new(0, 0, 4, 0);
                filter.criteria.insert(0, Criterion::new(op, criterion));
                let hidden = compute_filter_hidden_fast(wb.sheet(0), &filter);
                assert_eq!(hidden, filter.hidden_row_intervals_in_workbook(&wb, 0));
                for r in 1..=4 {
                    assert_eq!(hidden.contains(&r), (op == CmpOp::Eq) != (r <= 2),
                        "{formula} {op:?} {criterion}, row {r}");
                }
            }
        }
    }

    #[test]
    fn h13_compute_filter_hidden_fast_matches_core_for_float_rounding_non_finite_and_tolerance() {
        let mut wb = sheetcore::Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Val".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(0.1_f64 + 0.2_f64), formula: None });
            sh.set(2, 0, Cell { value: Value::Number(0.3_f64), formula: None });
            sh.set(3, 0, Cell { value: Value::Number(1.0 + 1e-13), formula: None });
            sh.set(4, 0, Cell { value: Value::Number(1.0 + 1e-10), formula: None });
            sh.set(5, 0, Cell { value: Value::Number(f64::NAN), formula: None });
            sh.set(6, 0, Cell { value: Value::Number(f64::INFINITY), formula: None });
            sh.set(7, 0, Cell { value: Value::Number(5.0), formula: None });
        }

        // 1. AllowsMatcher: "0.3" must match BOTH 0.3 and 0.1 + 0.2 (15-digit rounding fallback).
        let mut f_round = Filter::new(0, 0, 7, 0);
        f_round.allows.insert(0, ["0.3".to_string()].into_iter().collect());
        let fast = compute_filter_hidden_fast(wb.sheet(0), &f_round);
        let core = f_round.hidden_row_intervals_in_workbook(&wb, 0);
        assert_eq!(fast, core, "0.1+0.2 allows parity");
        assert!(!fast.contains(&1) && !fast.contains(&2));

        // 2. AllowsMatcher: "#NUM!" must match NaN and Inf just like core.
        let mut f_nan = Filter::new(0, 0, 7, 0);
        f_nan.allows.insert(0, ["#NUM!".to_string()].into_iter().collect());
        let fast_nan = compute_filter_hidden_fast(wb.sheet(0), &f_nan);
        let core_nan = f_nan.hidden_row_intervals_in_workbook(&wb, 0);
        assert_eq!(fast_nan, core_nan, "NaN/Inf #NUM! allows parity");
        assert!(!fast_nan.contains(&5) && !fast_nan.contains(&6));

        // 3. Criterion Eq / Ne roundoff tolerance and non-finite fallback.
        for crit in [
            Criterion::new(CmpOp::Eq, "1"),
            Criterion::new(CmpOp::Ne, "1"),
            Criterion::new(CmpOp::Lt, "5"),
        ] {
            let mut f_c = Filter::new(0, 0, 7, 0);
            f_c.criteria.insert(0, crit);
            let fast_c = compute_filter_hidden_fast(wb.sheet(0), &f_c);
            let core_c = f_c.hidden_row_intervals_in_workbook(&wb, 0);
            assert_eq!(fast_c, core_c, "criterion float tolerance/NaN parity");
        }
    }
}

#[cfg(test)]
mod m5p2a_l;

#[cfg(test)]
mod m5p3a_tests {
    use super::*;

    fn shown_raw_items(list: &Choices) -> Vec<&str> {
        (0..list.shown_len())
            .map(|pos| list.items[list.shown_index(pos)].0.as_str())
            .collect()
    }

    #[test]
    fn m5p3a_510_greek_final_sigma_search_and_narrowing_across_list_sizes() {
        // Test small (3) and large (100_000 / 100_001) styled choice lists.
        // Place "ABC" at row `n` so `effective_filter_last_row` actually spans all `n` data rows.
        for n in [3u32, 100_000, 100_001] {
            let mut wb = Workbook::new_blank();
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Col".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("ΟΣ".into()), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("ΟΣΟ".into()), formula: None });
            sh.set(n, 0, Cell { value: Value::Text("ABC".into()), formula: None });
            sh.filter = Some(Filter::new(0, 0, n, 0));

            let mut popup = FilterPopup::open_for_range(
                wb.sheet(0),
                &wb.styles,
                wb.date_system,
                1,
                (0, 0, n, 0),
                0,
                egui::pos2(24.0, 24.0),
                None,
            )
            .expect("filter popup opens");

            // Direct queries with uppercase final sigma ("ΟΣ"), medial sigma ("ΟΣΟ"),
            // lowercase medial ("οσ"), and lowercase final ("ος").
            popup.list.sync_search("ΟΣ");
            assert_eq!(
                shown_raw_items(&popup.list),
                vec!["ΟΣ", "ΟΣΟ"],
                "n={n}: query \"ΟΣ\" must match both ΟΣ and ΟΣΟ"
            );

            popup.list.sync_search("ΟΣΟ");
            assert_eq!(
                shown_raw_items(&popup.list),
                vec!["ΟΣΟ"],
                "n={n}: query \"ΟΣΟ\" must match ΟΣΟ"
            );

            popup.list.sync_search("οσ");
            assert_eq!(
                shown_raw_items(&popup.list),
                vec!["ΟΣ", "ΟΣΟ"],
                "n={n}: query \"οσ\" must match both ΟΣ and ΟΣΟ"
            );

            popup.list.sync_search("ος");
            assert_eq!(
                shown_raw_items(&popup.list),
                vec!["ΟΣ", "ΟΣΟ"],
                "n={n}: query \"ος\" (final sigma) must match both ΟΣ and ΟΣΟ"
            );

            // Reset, then test incremental narrowing "Ο" -> "ΟΣ" -> "ΟΣΟ".
            popup.list.sync_search("");
            assert!(popup.list.all_shown);

            popup.list.sync_search("Ο");
            assert_eq!(
                shown_raw_items(&popup.list),
                vec!["ΟΣ", "ΟΣΟ"],
                "n={n}: incremental step \"Ο\""
            );

            popup.list.sync_search("ΟΣ");
            assert_eq!(
                shown_raw_items(&popup.list),
                vec!["ΟΣ", "ΟΣΟ"],
                "n={n}: incremental step \"Ο\" -> \"ΟΣ\" must preserve both hits"
            );

            popup.list.sync_search("ΟΣΟ");
            assert_eq!(
                shown_raw_items(&popup.list),
                vec!["ΟΣΟ"],
                "n={n}: incremental step \"ΟΣ\" -> \"ΟΣΟ\""
            );
        }

        // Also verify unstyled Choices::prepare path and styled formatted display labels.
        let mut wb = Workbook::new_blank();
        let greek_fmt_sid = wb.styles.intern(sheetcore::style::CellStyle {
            format: r#"0"ΟΣ""#.into(),
            ..Default::default()
        });
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Col".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("ΟΣ".into()), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("ΟΣΟ".into()), formula: None });
            sh.set(3, 0, Cell { value: Value::Text("ABC".into()), formula: None });
            sh.set(4, 0, Cell { value: Value::Number(7.0), formula: None });
            sh.set_style(4, 0, greek_fmt_sid);
            sh.filter = Some(Filter::new(0, 0, 4, 0));
        }

        let cancel = AtomicBool::new(false);
        let empty_changes = HashMap::new();
        let col_snap = FilterColumn::new(wb.sheet(0), (0, 0, 3, 0), 0);
        let mut unstyled =
            Choices::prepare(col_snap, None, &empty_changes, None, &cancel).expect("prepare");
        unstyled.sync_search("ΟΣ");
        assert_eq!(shown_raw_items(&unstyled), vec!["ΟΣ", "ΟΣΟ"]);
        unstyled.sync_search("ος");
        assert_eq!(shown_raw_items(&unstyled), vec!["ΟΣ", "ΟΣΟ"]);

        // Styled display label "7ΟΣ" (raw value "7") must also match "ΟΣ" and "ος".
        let mut popup = FilterPopup::open_for_range(
            wb.sheet(0),
            &wb.styles,
            wb.date_system,
            1,
            (0, 0, 4, 0),
            0,
            egui::pos2(24.0, 24.0),
            None,
        )
        .expect("styled popup opens");
        popup.list.sync_search("ΟΣ");
        let hits = shown_raw_items(&popup.list);
        assert!(
            hits.contains(&"7ΟΣ") && hits.contains(&"ΟΣ") && hits.contains(&"ΟΣΟ"),
            "styled display label \"7ΟΣ\" must match \"ΟΣ\", got {hits:?}"
        );
        popup.list.sync_search("ος");
        let hits_final = shown_raw_items(&popup.list);
        assert!(
            hits_final.contains(&"7ΟΣ") && hits_final.contains(&"ΟΣ") && hits_final.contains(&"ΟΣΟ"),
            "styled display label \"7ΟΣ\" must match \"ος\", got {hits_final:?}"
        );
    }
}
