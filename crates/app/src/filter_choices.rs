use super::*;
use sheetcore::{
    model::Sheet,
    sort_filter::{CmpOp, ColMergeIndex, Criterion, Filter, FilterColumn},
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
    bulk_draft: Option<bool>,
    checked: usize,
    pub(super) checked_total: usize,
    query: String,
    pub(super) numeric: bool,
    pub(super) wake: Option<egui::Context>,
}

impl Choices {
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
    fn shown_len(&self) -> usize {
        if self.all_shown {
            self.items.len()
        } else {
            self.shown.len()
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
                } else if lbl.to_lowercase().contains(q_lower) {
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

    fn prepare(
        column: FilterColumn,
        allows: Option<&HashSet<String>>,
        changes: &HashMap<String, bool>,
        bulk_draft: Option<bool>,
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
        for (i, (value, cnt)) in values.into_iter().enumerate() {
            if i % 256 == 0 && cancel.load(Ordering::Relaxed) {
                return None;
            }
            let checked = changes
                .get(&value)
                .copied()
                .or(bulk_draft)
                .unwrap_or_else(|| allows.is_none_or(|a| a.contains(&value)));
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
                for ch in value.chars().flat_map(|c| c.to_lowercase()) {
                    list.folded_arena.push(ch);
                }
                let len = list.folded_arena.len() as u32 - start;
                list.folded_spans.push((start, len));
            }
            list.counts.push(cnt);
            list.items.push((value, checked));
        }
        list.shown_rows = list.total_rows;
        list.checked_total = list.checked;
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
            return;
        }
        let q = text.to_lowercase();
        let q_ascii = q.is_ascii();
        let prev_lower = self.query.to_lowercase();
        let narrow = !self.all_shown && !prev_lower.is_empty() && q.starts_with(&prev_lower);
        self.query.clear();
        self.query.push_str(text);
        if narrow {
            let mut checked = 0usize;
            let mut write = 0usize;
            let mut shown_rows = 0u64;
            for read in 0..self.shown.len() {
                let idx = self.shown[read];
                if self.matches_folded(idx, &q, q_ascii) {
                    self.shown[write] = idx;
                    write += 1;
                    checked += usize::from(self.item_checked(idx));
                    shown_rows += u64::from(self.item_count(idx));
                }
            }
            self.shown.truncate(write);
            self.checked = checked;
            self.shown_rows = shown_rows;
            return;
        }
        self.all_shown = false;
        self.shown.clear();
        self.checked = 0;
        self.shown_rows = 0;
        for i in 0..self.items.len() {
            if self.matches_folded(i, &q, q_ascii) {
                self.shown.push(i);
                self.checked += usize::from(self.item_checked(i));
                self.shown_rows += u64::from(self.item_count(i));
            }
        }
    }

    pub(super) fn draw(
        &mut self,
        ui: &mut egui::Ui,
        height: f32,
        search: &str,
        changes: &mut Arc<HashMap<String, bool>>,
    ) {
        self.search(search);
        let visible_len = self.shown_len();
        ui_kit::style_list_scrollbar(ui);
        egui::ScrollArea::vertical()
            .id_salt("filter_list")
            .max_height(height)
            .auto_shrink([false, false])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .show_rows(ui, 20.0, 1 + visible_len, |ui, rows| {
                for row in rows {
                    if row == 0 {
                        let all = visible_len > 0 && self.checked == visible_len;
                        let all_label = if self.all_shown {
                            "(全选)"
                        } else {
                            "(全选搜索结果)"
                        };
                        let all_count = ui_kit::format_count(self.shown_rows);
                        if checkbox_with_count(
                            ui,
                            all_label,
                            Some(all_count.as_str()),
                            all,
                            self.checked > 0 && !all,
                        ) {
                            let target = !all;
                            if self.all_shown {
                                // O(1) 全选/取消全选：零循环、零 String 克隆！
                                self.default_override = Some(target);
                                self.toggled.clear();
                                self.bulk_draft = Some(target);
                                Arc::make_mut(changes).clear();
                                self.checked = if target { visible_len } else { 0 };
                                self.checked_total = self.checked;
                                self.checked_rows_total = if target { self.total_rows } else { 0 };
                            } else {
                                for pos in 0..visible_len {
                                    let i = self.shown[pos];
                                    if self.item_checked(i) != target {
                                        if !self.toggled.insert(i) {
                                            self.toggled.remove(&i);
                                        }
                                        let c = u64::from(self.item_count(i));
                                        if target {
                                            self.checked_rows_total += c;
                                        } else {
                                            self.checked_rows_total =
                                                self.checked_rows_total.saturating_sub(c);
                                        }
                                    }
                                    if visible_len <= 4_096 {
                                        Arc::make_mut(changes)
                                            .insert(self.items[i].0.clone(), target);
                                    }
                                }
                                self.checked_total -= self.checked;
                                self.checked = if target { visible_len } else { 0 };
                                self.checked_total += self.checked;
                            }
                        }
                    } else {
                        let i = self.shown_index(row - 1);
                        let on = self.item_checked(i);
                        let value = &self.items[i].0;
                        let label =
                            choice_display_label(value.as_str(), self.labels.get(i).map(String::as_str));
                        let cnt = self.item_count(i);
                        let cnt_text = (cnt > 0).then(|| ui_kit::format_count(u64::from(cnt)));
                        if checkbox_with_count(ui, label.as_ref(), cnt_text.as_deref(), on, false) {
                            let next = !on;
                            if !self.toggled.insert(i) {
                                self.toggled.remove(&i);
                            }
                            if self.default_override.is_none() {
                                self.toggled.remove(&i);
                                self.items[i].1 = next;
                            }
                            Arc::make_mut(changes).insert(self.items[i].0.clone(), next);
                            let c = u64::from(cnt);
                            if next {
                                self.checked += 1;
                                self.checked_total += 1;
                                self.checked_rows_total += c;
                            } else {
                                self.checked -= 1;
                                self.checked_total -= 1;
                                self.checked_rows_total =
                                    self.checked_rows_total.saturating_sub(c);
                            }
                        }
                    }
                }
            });
    }
}

fn checkbox_with_count(
    ui: &mut egui::Ui,
    label: &str,
    count_text: Option<&str>,
    checked: bool,
    mixed: bool,
) -> bool {
    ui_kit::checklist_row_with_count(ui, label, count_text, checked, mixed, 20.0)
}

impl FilterPopup {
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
        let filter = sheet.filter.as_ref()?;
        let range = filter.range;
        let column = FilterColumn::new(sheet, range, col);
        let allows = filter.allows.get(&col).cloned().map(Arc::new);
        let mut popup = Self {
            col,
            list: Choices {
                wake: wake.clone(),
                ..Choices::default()
            },
            loading: None,
            source: (sheet.identity, sheet.cell_revision(), doc_gen, range),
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
            date_mode: false,
            color_open: false,
            use_cascading: range.2.saturating_sub(range.0) <= 100_000,
        };
        if popup.use_cascading {
            let build_cascading = |sheet: &Sheet,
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
                    wake,
                    ..Choices::default()
                };
                for (i, (raw, lbl, cnt)) in pairs.into_iter().enumerate() {
                    if i % 512 == 0 && cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    let checked = allows.is_none_or(|a| a.contains(&raw));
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
                        for ch in raw.chars().flat_map(|c| c.to_lowercase()) {
                            list.folded_arena.push(ch);
                        }
                        let len = list.folded_arena.len() as u32 - start;
                        list.folded_spans.push((start, len));
                    }
                    if lbl.is_empty() || lbl == raw {
                        list.label_folded_spans.push((u32::MAX, 0));
                    } else if lbl.is_ascii() {
                        list.label_folded_spans.push((u32::MAX - 1, 0));
                    } else {
                        let start = list.folded_arena.len() as u32;
                        for ch in lbl.chars().flat_map(|c| c.to_lowercase()) {
                            list.folded_arena.push(ch);
                        }
                        let len = list.folded_arena.len() as u32 - start;
                        list.label_folded_spans.push((start, len));
                    }
                    list.labels.push(lbl);
                    list.counts.push(cnt);
                    list.items.push((raw, checked));
                }
                list.shown_rows = list.total_rows;
                list.checked_total = list.checked;
                Some(list)
            };

            if range.2.saturating_sub(range.0) > 2048 && wake.is_some() {
                // Lightweight snapshot: cells, styles, merges, and hidden-row intervals needed by
                // `cascading_column_choices` + `collect_column_dates_and_colors` (no charts/pics/cf/dv).
                let mut snap_sheet = sheet.search_snapshot();
                snap_sheet.hidden_rows = sheet.hidden_rows.clone();
                snap_sheet.hidden_rows_user = sheet.hidden_rows_user.clone();
                if !sheet.merges.is_empty() {
                    snap_sheet.merges = sheet.merges.clone();
                }
                let snap_filter = filter.clone();
                let snap_styles = styles.clone();
                let allows_bg = allows.clone();
                let cancel_bg = popup.cancel_load.clone();
                let wake_bg = wake.clone();
                let (tx, rx) = std::sync::mpsc::channel();
                let (meta_tx, meta_rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let other = snap_filter.without_col(col);
                    let other_hidden = if other.has_any_active() {
                        Some(other.hidden_row_intervals_with_styles(
                            &snap_sheet,
                            &snap_styles,
                            sys,
                        ))
                    } else {
                        None
                    };
                    let (list_opt, meta) = std::thread::scope(|s| {
                        let h_meta = s.spawn(|| {
                            sheetcore::sort_filter::collect_column_dates_and_colors_with_hidden(
                                &snap_sheet,
                                &snap_styles,
                                sys,
                                range,
                                col,
                                other_hidden.as_ref(),
                            )
                        });
                        let list = build_cascading(
                            &snap_sheet,
                            range,
                            col,
                            &snap_styles,
                            sys,
                            other_hidden.as_ref(),
                            allows_bg.as_deref(),
                            wake_bg.clone(),
                            &cancel_bg,
                        );
                        let meta = h_meta.join().ok();
                        (list, meta)
                    });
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
                let other = filter.without_col(col);
                let other_hidden = if other.has_any_active() {
                    Some(other.hidden_row_intervals_with_styles(sheet, styles, sys))
                } else {
                    None
                };
                if let Some(list) = build_cascading(
                    sheet,
                    range,
                    col,
                    styles,
                    sys,
                    other_hidden.as_ref(),
                    allows.as_deref(),
                    wake,
                    &popup.cancel_load,
                ) {
                    popup.list = list;
                }
            }
        } else {
            popup.prepare_choices();
        }
        Some(popup)
    }

    pub(super) fn open_with_ctx(
        sheet: &Sheet,
        doc_gen: u64,
        col: u32,
        anchor: egui::Pos2,
        wake: Option<egui::Context>,
    ) -> Option<Self> {
        let filter = sheet.filter.as_ref()?;
        let range = filter.range;
        let column = FilterColumn::new(sheet, range, col);
        let mut popup = Self {
            col,
            list: Choices {
                wake,
                ..Choices::default()
            },
            loading: None,
            source: (sheet.identity, sheet.cell_revision(), doc_gen, range),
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
            date_mode: false,
            color_open: false,
            use_cascading: false,
        };
        popup.prepare_choices();
        Some(popup)
    }

    pub(super) fn refresh_source(&mut self, sheet: &Sheet, doc_gen: u64) -> bool {
        let Some(filter) = &sheet.filter else {
            return false;
        };
        let (identity, revision, generation, range) = self.source;
        if identity != sheet.identity || range != filter.range {
            return false;
        }
        if revision == sheet.cell_revision() && generation == doc_gen {
            return true;
        }
        self.source.1 = sheet.cell_revision();
        self.source.2 = doc_gen;
        let updated = FilterColumn::new(sheet, range, self.col);
        let allowed = filter.allows.get(&self.col);
        if self.column_snapshot.same_pages(&updated) && self.initial_allows.as_deref() == allowed {
            return true;
        }
        self.column_snapshot = updated;
        self.initial_allows = allowed.cloned().map(Arc::new);
        self.prepare_choices();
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
        let range = self.source.3;
        if range.2.saturating_sub(range.0) <= 2048 {
            if let Some(mut list) = prepare() {
                list.wake = wake;
                self.list = list;
            }
            self.loading = None;
        } else {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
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
}

impl Drop for FilterPopup {
    fn drop(&mut self) {
        self.cancel_load.store(true, Ordering::Relaxed);
    }
}

// ===== 零堆分配 + 多核加速筛选隐藏行求值器（替代百万行逐格 `Value::display()`） =====

#[inline]
fn canonical_f64_bits(n: f64) -> u64 {
    if n == 0.0 {
        0.0f64.to_bits()
    } else {
        n.to_bits()
    }
}

#[inline]
fn format_int_stack(mut n: i64, buf: &mut [u8; 24]) -> &str {
    if n == 0 {
        return "0";
    }
    let neg = n < 0;
    let mut abs = n.unsigned_abs();
    let mut pos = buf.len();
    while abs > 0 {
        pos -= 1;
        buf[pos] = b'0' + (abs % 10) as u8;
        abs /= 10;
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-';
    }
    std::str::from_utf8(&buf[pos..]).unwrap_or("")
}

pub(crate) struct CompiledAllows<'a> {
    col: u32,
    set: &'a HashSet<String>,
    allows_empty: bool,
    allows_true: bool,
    allows_false: bool,
    num_bits: Option<HashSet<u64>>,
    merges: ColMergeIndex,
}

impl<'a> CompiledAllows<'a> {
    pub(crate) fn new(col: u32, set: &'a HashSet<String>, merges: ColMergeIndex) -> Self {
        let allows_empty = set.contains("");
        let allows_true = set.contains("TRUE");
        let allows_false = set.contains("FALSE");
        let num_bits = (set.len() <= 131_072).then(|| {
            let mut bits = HashSet::new();
            for s in set {
                if let Ok(n) = s.parse::<f64>() {
                    if sheetcore::Value::Number(n).display() == *s {
                        bits.insert(canonical_f64_bits(n));
                    }
                }
            }
            bits
        });
        Self {
            col,
            set,
            allows_empty,
            allows_true,
            allows_false,
            num_bits,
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
            sheetcore::Value::Text(s) => self.set.contains(s.as_ref()),
            sheetcore::Value::Bool(b) => {
                if *b {
                    self.allows_true
                } else {
                    self.allows_false
                }
            }
            sheetcore::Value::Error(e) => self.set.contains(e.text()),
            sheetcore::Value::Number(n) => {
                if let Some(bits) = &self.num_bits {
                    return bits.contains(&canonical_f64_bits(*n));
                }
                if n.is_finite() && n.fract() == 0.0 && n.abs() < 1e15 {
                    let mut buf = [0u8; 24];
                    let s = format_int_stack(*n as i64, &mut buf);
                    return self.set.contains(s);
                }
                sheetcore::Value::Number(*n).with_display_str(|s| self.set.contains(s))
            }
        }
    }

    #[inline]
    pub(crate) fn matches_cell(&self, cell: Option<&sheetcore::Cell>) -> bool {
        self.matches_value(cell.map(|c| &c.value))
    }
}

pub(crate) struct CompiledCriterion<'a> {
    col: u32,
    raw: &'a Criterion,
    v1_num: Option<f64>,
    v2_num: Option<f64>,
    v1_lower: String,
    v2_lower: String,
    empty_passes: bool,
    merges: ColMergeIndex,
}

impl<'a> CompiledCriterion<'a> {
    pub(crate) fn new(col: u32, raw: &'a Criterion, merges: ColMergeIndex) -> Self {
        let v1_num = raw.val.trim().parse::<f64>().ok();
        let v2_num = raw
            .val2
            .as_deref()
            .and_then(|v| v.trim().parse::<f64>().ok());
        let v1_lower = raw.val.to_lowercase();
        let v2_lower = raw.val2.as_deref().unwrap_or(&raw.val).to_lowercase();
        let empty_passes = raw.matches("");
        Self {
            col,
            raw,
            v1_num,
            v2_num,
            v1_lower,
            v2_lower,
            empty_passes,
            merges,
        }
    }

    #[inline]
    fn compare_num(&self, a: f64, b: f64) -> bool {
        match self.raw.op {
            CmpOp::Eq => a == b,
            CmpOp::Ne => a != b,
            CmpOp::Gt => a > b,
            CmpOp::Ge => a >= b,
            CmpOp::Lt => a < b,
            CmpOp::Le => a <= b,
            CmpOp::Between => {
                let hi = self.v2_num.unwrap_or(b);
                a >= b.min(hi) && a <= b.max(hi)
            }
            _ => true,
        }
    }

    #[inline]
    fn matches_str(&self, text: &str) -> bool {
        match self.raw.op {
            CmpOp::Contains => {
                if text.is_ascii() && self.v1_lower.is_ascii() {
                    ascii_contains_ci(text.as_bytes(), self.v1_lower.as_bytes())
                } else {
                    text.to_lowercase().contains(&self.v1_lower)
                }
            }
            CmpOp::NotContains => {
                if text.is_ascii() && self.v1_lower.is_ascii() {
                    !ascii_contains_ci(text.as_bytes(), self.v1_lower.as_bytes())
                } else {
                    !text.to_lowercase().contains(&self.v1_lower)
                }
            }
            CmpOp::Begins => {
                if text.is_ascii() && self.v1_lower.is_ascii() {
                    text.len() >= self.v1_lower.len()
                        && text.as_bytes()[..self.v1_lower.len()]
                            .eq_ignore_ascii_case(self.v1_lower.as_bytes())
                } else {
                    text.to_lowercase().starts_with(&self.v1_lower)
                }
            }
            CmpOp::Ends => {
                if text.is_ascii() && self.v1_lower.is_ascii() {
                    text.len() >= self.v1_lower.len()
                        && text.as_bytes()[text.len() - self.v1_lower.len()..]
                            .eq_ignore_ascii_case(self.v1_lower.as_bytes())
                } else {
                    text.to_lowercase().ends_with(&self.v1_lower)
                }
            }
            _ => {
                if let Some(b) = self.v1_num {
                    if let Ok(a) = text.trim().parse::<f64>() {
                        return self.compare_num(a, b);
                    }
                }
                if text.is_ascii() && self.v1_lower.is_ascii()
                    && (self.raw.op != CmpOp::Between || self.v2_lower.is_ascii())
                {
                    let cmp_lower = |a: &str, b_lower: &str| -> std::cmp::Ordering {
                        for (&ba, &bb) in a.as_bytes().iter().zip(b_lower.as_bytes().iter()) {
                            let ord = ba.to_ascii_lowercase().cmp(&bb);
                            if ord != std::cmp::Ordering::Equal {
                                return ord;
                            }
                        }
                        a.len().cmp(&b_lower.len())
                    };
                    let v = &self.v1_lower;
                    return match self.raw.op {
                        CmpOp::Eq => text.eq_ignore_ascii_case(v),
                        CmpOp::Ne => !text.eq_ignore_ascii_case(v),
                        CmpOp::Gt => cmp_lower(text, v).is_gt(),
                        CmpOp::Ge => cmp_lower(text, v).is_ge(),
                        CmpOp::Lt => cmp_lower(text, v).is_lt(),
                        CmpOp::Le => cmp_lower(text, v).is_le(),
                        CmpOp::Between => {
                            let hi = &self.v2_lower;
                            let (lo, hi) = if v <= hi { (v, hi) } else { (hi, v) };
                            cmp_lower(text, lo).is_ge() && cmp_lower(text, hi).is_le()
                        }
                        _ => true,
                    };
                }
                let t = text.to_lowercase();
                let v = &self.v1_lower;
                match self.raw.op {
                    CmpOp::Eq => t == *v,
                    CmpOp::Ne => t != *v,
                    CmpOp::Gt => t > *v,
                    CmpOp::Ge => t >= *v,
                    CmpOp::Lt => t < *v,
                    CmpOp::Le => t <= *v,
                    CmpOp::Between => {
                        let hi = &self.v2_lower;
                        let (lo, hi) = if v <= hi { (v, hi) } else { (hi, v) };
                        &t >= lo && &t <= hi
                    }
                    _ => true,
                }
            }
        }
    }

    #[inline]
    pub(crate) fn matches_value(&self, value: Option<&sheetcore::Value>) -> bool {
        let Some(v) = value else {
            return self.empty_passes;
        };
        match v {
            sheetcore::Value::Empty => self.empty_passes,
            sheetcore::Value::Number(a) => {
                if !self.raw.op.is_text() {
                    if let Some(b) = self.v1_num {
                        return self.compare_num(*a, b);
                    }
                }
                if a.is_finite() && a.fract() == 0.0 && a.abs() < 1e15 {
                    let mut buf = [0u8; 24];
                    return self.matches_str(format_int_stack(*a as i64, &mut buf));
                }
                sheetcore::Value::Number(*a).with_display_str(|s| self.matches_str(s))
            }
            sheetcore::Value::Text(s) => self.matches_str(s),
            sheetcore::Value::Bool(b) => self.matches_str(if *b { "TRUE" } else { "FALSE" }),
            sheetcore::Value::Error(e) => self.matches_str(e.text()),
        }
    }

    #[inline]
    pub(crate) fn matches_cell(&self, cell: Option<&sheetcore::Cell>) -> bool {
        self.matches_value(cell.map(|c| &c.value))
    }
}

pub(crate) struct CompiledFilter<'a> {
    pub(crate) range: (u32, u32, u32, u32),
    allows: Vec<CompiledAllows<'a>>,
    criteria: Vec<CompiledCriterion<'a>>,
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
        assert!(popup.refresh_source(&sheet, 1));
        assert!(Arc::ptr_eq(&old, &popup.cancel_load));
        sheet.set(2, 0, text("B"));
        assert!(popup.refresh_source(&sheet, 2));
        assert!(old.load(Ordering::Relaxed));
        assert!(popup.list.items.contains(&("A".into(), false)));
        assert!(popup.list.items.contains(&("B".into(), true)));
        sheet.filter.as_mut().unwrap().range.2 = 100_000;
        assert!(!popup.refresh_source(&sheet, 3));
        let popup = FilterPopup::open(&sheet, 3, 0, egui::Pos2::ZERO).unwrap();
        let flag = popup.cancel_load.clone();
        assert!(popup.loading.is_some());
        drop(popup);
        assert!(flag.load(Ordering::Relaxed));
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
        app.filter_popup = FilterPopup::open_with_styles(
            app.wb.sheet(0),
            &app.wb.styles,
            app.wb.date_system,
            app.doc_gen,
            1,
            egui::pos2(120.0, 80.0),
            Some(ctx.clone()),
        );
        let st = app.filter_popup.as_ref().expect("amount popup");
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
        assert_eq!(pairs, vec![("", 2), ("18362.4", 1), ("20000", 3)]);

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
        app.filter_popup.as_mut().unwrap().search = "20,000".into();
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| app.filter_dialog(ctx),
        );
        let st = app.filter_popup.as_ref().unwrap();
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
        app.filter_popup = FilterPopup::open_with_styles(
            app.wb.sheet(0),
            &app.wb.styles,
            app.wb.date_system,
            app.doc_gen,
            1,
            egui::pos2(120.0, 80.0),
            Some(ctx.clone()),
        );
        let st = app.filter_popup.as_ref().unwrap();
        assert_eq!(st.list.total_rows, 4);
        let casc_pairs: Vec<(&str, u32)> = st
            .list
            .items
            .iter()
            .zip(&st.list.counts)
            .map(|((k, _), &c)| (k.as_str(), c))
            .collect();
        assert_eq!(casc_pairs, vec![("", 1), ("18362.4", 1), ("20000", 2)]);

        // 3. 日期列（同样受客户="A"级联）：2025年共 4 行（1月 3 行、2月 1 行）
        app.filter_popup = FilterPopup::open_with_styles(
            app.wb.sheet(0),
            &app.wb.styles,
            app.wb.date_system,
            app.doc_gen,
            2,
            egui::pos2(120.0, 80.0),
            Some(ctx.clone()),
        );
        app.filter_expanded_years.insert(2025);
        app.filter_expanded_months.insert((2025, 1));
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
        app.filter_popup = FilterPopup::open_with_styles(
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

        app.filter_popup.as_mut().unwrap().search = "空格".into();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| app.filter_dialog(ctx),
        );
        assert_eq!(app.filter_popup.as_ref().unwrap().list.shown_rows, 2);

        app.filter_popup.as_mut().unwrap().search = "空白".into();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| app.filter_dialog(ctx),
        );
        assert_eq!(app.filter_popup.as_ref().unwrap().list.shown_rows, 1);
    }
}
