//! Status bar statistics for the current selection.

use super::{SheetApp, filter_choices};
use eframe::egui;
use sheetcore::style::StyleTable;

/// 状态栏统计数值分隔方式（对齐 WPS 状态栏统计菜单）：
/// - `0` (`None`): 普通数字（如 `30429.64`）
/// - `1` (`ChineseUnit`): 带中文单位分隔（如 `3万0429.64`、`1亿2345万6789`）
/// - `2` (`Thousands`): 使用千位分隔符（如 `30,429.64`、`123,456,789`）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum StatNumberSep {
    #[default]
    None = 0,
    ChineseUnit = 1,
    Thousands = 2,
}

impl StatNumberSep {
    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::ChineseUnit,
            2 => Self::Thousands,
            _ => Self::None,
        }
    }

    pub(crate) fn toggle(self, target: Self) -> Self {
        if self == target {
            Self::None
        } else {
            target
        }
    }
}

/// 按所选分隔方式格式化状态栏统计数值（保留小数与负号；非纯十进制数字原样透传）。
pub(crate) fn format_stat_display_value(raw: &str, sep: StatNumberSep) -> String {
    if sep == StatNumberSep::None || raw.is_empty() {
        return raw.to_string();
    }
    let (neg, unsigned) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    let (int_part, frac_part) = match unsigned.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (unsigned, None),
    };
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len() + 12);
    if neg {
        out.push('-');
    }
    match sep {
        StatNumberSep::None => out.push_str(int_part),
        StatNumberSep::Thousands => {
            let n = int_part.len();
            for (idx, ch) in int_part.bytes().enumerate() {
                if idx > 0 && (n - idx) % 3 == 0 {
                    out.push(',');
                }
                out.push(ch as char);
            }
        }
        StatNumberSep::ChineseUnit => {
            let n = int_part.len();
            if n <= 4 {
                out.push_str(int_part);
            } else {
                let first = if n % 4 == 0 { 4 } else { n % 4 };
                let groups = 1 + (n - first) / 4;
                let mut pos = 0usize;
                for g in 0..groups {
                    let len = if g == 0 { first } else { 4 };
                    out.push_str(&int_part[pos..pos + len]);
                    pos += len;
                    let rem = groups - 1 - g;
                    if rem > 0 {
                        out.push(if rem % 2 == 1 { '万' } else { '亿' });
                    }
                }
            }
        }
    }
    if let Some(frac) = frac_part {
        out.push('.');
        out.push_str(frac);
    }
    out
}

/// 状态栏统计单项：供状态栏渲染与单击左键直接复制。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StatusStatItem {
    pub(crate) bit: u8,
    pub(crate) label: &'static str,
    /// 按当前分隔方式格式化后的界面展示文本（如 `3万0429.64` / `30,429.64` / `30429.64`）
    pub(crate) display_value: String,
    /// 左键单击复制时的纯净数值文本（不含「万/亿」与逗号，便于直接粘贴参与计算）
    pub(crate) copy_value: String,
}

impl StatusStatItem {
    pub(crate) fn display_text(&self) -> String {
        format!("{}: {}", self.label, self.display_value)
    }

    fn copy_tip(&self, display: &str) -> String {
        let rounded = self.display_value.starts_with('≈')
            || self.display_value.replace([',', '万', '亿'], "").parse::<f64>()
                .is_ok_and(|n| Some(n) != self.copy_value.parse::<f64>().ok());
        let hint = if rounded {
            crate::i18n::pick("显示值已舍入，单击复制原值", "Rounded for display. Click to copy the original value")
        } else {
            crate::i18n::pick("单击复制原值", "Click to copy the original value")
        };
        let menu = crate::i18n::pick("右键选择统计项", "Right-click to choose stats");
        format!("{display}\n{hint} {}\n{menu}", self.copy_value)
    }
}

/// 单击复制采用可还原 f64 的最短文本。极值转成科学计数法，避免几百个零。
fn stat_copy_number(v: f64) -> String {
    if !v.is_finite() || v == 0.0 {
        sheetcore::model::format_number(v)
    } else if v.abs() < 1e-10 || v.abs() >= 1e21 {
        format!("{v:E}")
    } else {
        v.to_string()
    }
}

/// 只在计入的数值具有相同的数字格式时应用。不同字体和填充不影响判断。
#[derive(Clone)]
struct StatFormat {
    style: u16,
    code: std::sync::Arc<str>,
}

impl StatFormat {
    fn from_style(style: u16, styles: &StyleTable) -> Option<Self> {
        let code = styles.get(style).format.trim();
        // 普通金额可重新分组。万元等自定义缩放（尾逗号）不能用原始数值替换显示数字后再拼单位。
        if code.is_empty()
            || sheetcore::style::is_general_format_code(code)
            || !code.contains(['0', '#'])
            || code.contains(['/', '‰'])
            || code.split(',').skip(1).any(|s| !s.starts_with(['#', '0']))
            || code.split(';').any(|s| s.matches('%').count() > 1)
            || sheetcore::style::is_date_format(code)
        {
            return None;
        }
        Some(Self { style, code: code.into() })
    }

    fn display(&self, v: f64, sep: StatNumberSep) -> Option<String> {
        let number = sheetcore::Value::Number(if v == 0.0 { 0.0 } else { v });
        let painted = sheetcore::style::format_value(&number, &self.code);
        let text = painted.trim();
        let mut start = text.find(|ch: char| ch.is_ascii_digit())?;
        let end = text.rfind(|ch: char| ch.is_ascii_digit())? + 1;
        // "#.00" can render .50. The decimal point is part of the value, not a unit.
        if text[..start].ends_with('.') && !text[start..end].contains('.') {
            start -= 1;
        }
        let digits = text[start..end].replace(',', "");
        if digits.contains(['E', 'e']) {
            return None;
        }
        let visible = digits.parse::<f64>().ok()?;
        let amount = if text.contains('%') && sheetcore::style::is_percent_format(&self.code) {
            v.abs() * 100.0
        } else {
            v.abs()
        };
        if !amount.is_finite() || !visible.is_finite() {
            return None;
        }
        let prefix = &text[..start];
        let suffix = &text[end..];
        // 自定义格式可能隐藏负号。统计值不能因此变为正数。
        if v < 0.0 && !prefix.contains(['-', '(', '−']) && !suffix.contains(['-', '−']) {
            return None;
        }
        let mut result = if amount != 0.0 && visible == 0.0 {
            // 例如 0.00002 套用 0.00% 时，用 0.002% 取代 0.00%。
            sheetcore::model::format_number(amount)
        } else if sep == StatNumberSep::None {
            text[start..end].to_owned()
        } else {
            format_stat_display_value(&digits, sep)
        };
        result.insert_str(0, prefix);
        result.push_str(suffix);
        if visible != 0.0 && amount != visible
            && sheetcore::model::format_number(amount) != sheetcore::model::format_number(visible)
        {
            result.insert(0, '≈');
        }
        Some(result)
    }
}

/// 状态栏统计累加器（UI-25）：计数=非空格；数值统计只吃 Number。
#[derive(Default, Clone)]
pub(crate) struct StatsAcc {
    pub(super) count: u64,
    pub(super) nums: u64,
    pub(super) sum: f64,
    total: sheetcore::numeric_total::NumericTotal,
    pub(super) skipped_manual: usize,
    min: f64,
    max: f64,
    format: Option<StatFormat>,
}

#[cfg(test)]
mod m5p2a_b;

impl StatsAcc {
    fn add_cell(
        &mut self,
        sheet: &sheetcore::Sheet,
        styles: Option<&StyleTable>,
        r: u32,
        c: u32,
        v: Option<f64>,
    ) {
        if v.is_some() && let Some(styles) = styles {
            if self.nums == 0 {
                self.format = StatFormat::from_style(sheet.style_of(r, c), styles);
            } else if let Some(fmt) = &self.format {
                let style = sheet.style_of(r, c);
                if fmt.style != style && styles.get(style).format.trim() != fmt.code.as_ref() {
                    self.format = None;
                }
            }
        }
        self.add(v);
    }

    pub(super) fn add(&mut self, v: Option<f64>) {
        self.count += 1;
        if let Some(v) = v {
            if self.nums == 0 {
                self.min = v;
                self.max = v;
            } else {
                self.min = self.min.min(v);
                self.max = self.max.max(v);
            }
            self.nums += 1;
            self.total.push(v);
            self.sum = self.total.sum();
        }
    }

    pub(super) fn merge(&mut self, other: Self) {
        if other.count == 0 {
            return;
        }
        self.count += other.count;
        if other.nums > 0 {
            if self.nums == 0 {
                self.format = other.format;
                self.min = other.min;
                self.max = other.max;
            } else {
                if self.format.as_ref().map(|f| &f.code) != other.format.as_ref().map(|f| &f.code) {
                    self.format = None;
                }
                self.min = self.min.min(other.min);
                self.max = self.max.max(other.max);
            }
            self.nums += other.nums;
            self.total.merge(other.total);
            self.sum = self.total.sum();
        }
    }

    fn stat_text(&self, bit: u8, sep: StatNumberSep) -> (String, String) {
        let v = match bit {
            1 if self.nums > 0 => self.total.mean(self.nums),
            8 if self.nums > 0 => self.sum,
            16 if self.nums > 0 => self.min,
            32 if self.nums > 0 => self.max,
            _ => {
                let n = match bit {
                    2 => self.count,
                    4 => self.nums,
                    _ => 0,
                }.to_string();
                return (format_stat_display_value(&n, sep), n);
            }
        };
        let copy = stat_copy_number(v);
        let display = self.format.as_ref()
            .filter(|_| v.is_finite() && v.abs() < 1e15)
            .and_then(|fmt| fmt.display(v, sep))
            .unwrap_or_else(|| {
                // 普通数使用工作簿的 15 位有效数字。大整数不能因科学计数四舍五入而变动。
                if v.fract() == 0.0 {
                    format_stat_display_value(&copy, sep)
                } else {
                    format_stat_display_value(&sheetcore::model::format_number(v), sep)
                }
            });
        (display, copy)
    }

    pub(crate) fn items_with_sep(&self, mask: u8, sep: StatNumberSep) -> Vec<StatusStatItem> {
        let mut out = Vec::with_capacity(6);
        for (bit, zh, en) in [
            (1, "平均值", "Average"),
            (2, "计数", "Count"),
            (4, "数值计数", "Numerical Count"),
            (8, "求和", "Sum"),
            (16, "最小值", "Min"),
            (32, "最大值", "Max"),
        ] {
            let count = if bit == 2 { self.count } else { self.nums };
            if mask & bit == 0 || count == 0 {
                continue;
            }
            let (display_value, copy_value) = self.stat_text(bit, sep);
            out.push(StatusStatItem {
                bit,
                label: crate::i18n::pick(zh, en),
                display_value,
                copy_value,
            });
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn items(&self, mask: u8) -> Vec<StatusStatItem> {
        self.items_with_sep(mask, StatNumberSep::None)
    }

    pub(crate) fn summary_with_sep(&self, mask: u8, sep: StatNumberSep) -> String {
        self.items_with_sep(mask, sep)
            .into_iter()
            .map(|item| item.display_text())
            .collect::<Vec<_>>()
            .join("    ")
    }

    pub(super) fn text(&self, mask: u8) -> String {
        self.summary_with_sep(mask, StatNumberSep::None)
    }

    /// 返回统计菜单内任意一项的实时展示值（无数值时按 WPS 习惯展示 `0`）。
    pub(crate) fn popup_value(&self, bit: u8, sep: StatNumberSep) -> String {
        self.stat_text(bit, sep).0
    }
}

/// UI-25：统计要排除的行 —— 手动隐藏、分级/组合隐藏、当前筛选隐藏。
///
/// 口径来自本机 Excel 16.0 (Build 20326) 状态栏 UIA 实测
/// （`implementation-evidence/ui25-hidden-marker.txt`）：
/// - 手动隐藏第 2 行后选 A1:A4（1,2,text,4）：计数 3、求和 5、平均 2.5（第 2 行排除）；
/// - 折叠分级隐藏第 7-8 行后选 A6:A8（7,8）：计数 1、求和 7（同样排除）；
/// - 手动隐藏 B 列后选 A1:B1（1,100）：计数 2、求和 101（隐藏列**仍计入**）。
///
/// 隐藏列因此不参与过滤：Excel 状态栏按行隐藏生效，和 SUBTOTAL 的行语义一致。
pub(super) fn stats_hidden_rows(sheet: &sheetcore::model::Sheet) -> std::collections::HashSet<u32> {
    let mut skip = (*sheet.hidden_rows).clone();
    skip.extend(sheet.hidden_rows_user.iter().copied());
    if sheet.hidden_rows.is_empty() {
        for f in sheet.filters().filter(|f| f.has_any_active()) {
            skip.extend(f.hidden_rows(sheet));
        }
    }
    skip
}

#[inline]
fn sheet_has_zero_height_rows(sheet: &sheetcore::model::Sheet) -> bool {
    sheet.rows.default_size() <= 0.0 || sheet.rows.spans().iter().any(|s| s.size <= 0.0)
}

/// Visit each selected, non-empty cell once using zero-clone `CellView` reads.
fn visit_stats_values(
    sheet: &sheetcore::model::Sheet,
    rects: &[(u32, u32, u32, u32)],
    cancel: Option<&std::sync::atomic::AtomicBool>,
    visit: impl FnMut(u32, u32, Option<f64>),
) {
    visit_stats_values_with_disjoint(sheet, rects, false, cancel, visit);
}

fn visit_stats_values_with_disjoint(
    sheet: &sheetcore::model::Sheet,
    rects: &[(u32, u32, u32, u32)],
    known_disjoint: bool,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    mut visit: impl FnMut(u32, u32, Option<f64>),
) {
    if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
        return;
    }
    let compiled_filters: Vec<_> = stats_filters(sheet, rects)
        .map(|f| filter_choices::CompiledFilter::new(sheet, f))
        .collect();
    if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
        return;
    }
    let has_any_hidden = sheet_has_zero_height_rows(sheet)
        || !sheet.hidden_rows.is_empty()
        || !sheet.hidden_rows_user.is_empty()
        || !compiled_filters.is_empty();
    let row_hidden = |r: u32| -> bool {
        if !has_any_hidden {
            return false;
        }
        if sheet.rows.size(r) <= 0.0
            || sheet.hidden_rows.contains(&r)
            || sheet.hidden_rows_user.contains(&r)
        {
            return true;
        }
        compiled_filters.iter().any(|cf| cf.row_hidden(sheet, r))
    };

    let disjoint = known_disjoint
        || rects.len() <= 1
        || crate::selection_index::rects_are_pairwise_disjoint(rects);
    let mut seen_coords: Option<std::collections::HashSet<(u32, u32)>> =
        (!disjoint && rects.len() > 8).then(std::collections::HashSet::new);

    for (i, &rect) in rects.iter().enumerate() {
        let mut previous_row = None;
        let mut hidden = false;
        let mut add = |r, c, view: sheetcore::store::CellView<'_>| {
            if has_any_hidden {
                if previous_row != Some(r) {
                    previous_row = Some(r);
                    hidden = row_hidden(r);
                }
                if hidden {
                    return;
                }
            }
            if disjoint {
                visit(r, c, view.as_f64());
            } else if let Some(seen) = seen_coords.as_mut() {
                if seen.insert((r, c)) {
                    visit(r, c, view.as_f64());
                }
            } else if i == 0
                || !rects[..i].iter().any(|&(r1, c1, r2, c2)| {
                    r1 <= r && r <= r2 && c1 <= c && c <= c2
                })
            {
                visit(r, c, view.as_f64());
            }
        };
        let (r1, c1, r2, c2) = rect;
        let area = (u64::from(r2.saturating_sub(r1)) + 1)
            * (u64::from(c2.saturating_sub(c1)) + 1);
        if area <= 4096 {
            let mut ticks = 0u32;
            for r in r1..=r2 {
                for c in c1..=c2 {
                    ticks = ticks.wrapping_add(1);
                    if (ticks & 255) == 0
                        && cancel.is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed))
                    {
                        return;
                    }
                    if let Some(view) = sheet.get_view(r, c).filter(|v| !v.is_blank()) {
                        add(r, c, view);
                    }
                }
            }
        } else {
            for (key, view) in sheet.iter_rect_views(rect) {
                if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
                    return;
                }
                if !view.is_blank() {
                    add(key.row, key.col, view);
                }
            }
        }
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            return;
        }
    }
}

/// 并行状态栏选区统计累加器：对大单矩形按 `PAGE_ROWS` 页带多核扫描并归约 `StatsAcc`。
#[cfg(test)]
fn compute_stats_acc(
    sheet: &sheetcore::model::Sheet,
    rects: &[(u32, u32, u32, u32)],
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> StatsAcc {
    compute_stats_acc_with_disjoint(sheet, None, rects, false, cancel)
}

/// 行号并集与非连续选区的列无关，同一手动隐藏行只提示一次。
/// 正常路径已按起始行排序，不分配逐行集合，也不在重绘时重扫选区。
fn skipped_manual_rows(
    hidden: &sheetcore::layout::HiddenIndices,
    rects: &[(u32, u32, u32, u32)],
) -> usize {
    if hidden.is_empty() {
        return 0;
    }
    let mut sorted;
    let rects = if rects.is_sorted_by_key(|rect| rect.0) {
        rects
    } else {
        sorted = rects.to_vec();
        sorted.sort_unstable_by_key(|rect| rect.0);
        &sorted
    };
    let mut next = 0;
    let mut skipped = 0;
    for &(r1, _, r2, _) in rects {
        if r2 >= next {
            skipped += crate::structural_ops::count_hidden_in(hidden, r1.max(next), r2);
            next = r2.saturating_add(1);
        }
    }
    skipped
}

fn compute_stats_acc_with_disjoint(
    sheet: &sheetcore::model::Sheet,
    styles: Option<&StyleTable>,
    rects: &[(u32, u32, u32, u32)],
    known_disjoint: bool,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> StatsAcc {
    if rects.len() == 1 && sheet.len() >= 32_768 {
        let (r1, c1, r2, c2) = rects[0];
        let eff_r2 = sheet
            .used_bounds()
            .map_or(r2, |(_, _, ur2, _)| r2.min(ur2));
        let eff_c2 = sheet
            .used_bounds()
            .map_or(c2, |(_, _, _, uc2)| c2.min(uc2));
        if r1 <= eff_r2 && c1 <= eff_c2 {
            let span = eff_r2 - r1;
            let area = (u64::from(span) + 1) * (u64::from(eff_c2 - c1) + 1);
            if area > 4096 && span >= 16_384 {
                let page_rows = sheetcore::store::PAGE_ROWS;
                let p_lo = r1 / page_rows;
                let p_hi = eff_r2 / page_rows;
                let n_pages = (p_hi - p_lo + 1) as usize;
                let workers = std::thread::available_parallelism()
                    .map(|n| n.get().clamp(2, 8))
                    .unwrap_or(4)
                    .min(n_pages);
                if workers >= 2 {
                    let pages_per = n_pages.div_ceil(workers) as u32;
                    let mut total = StatsAcc::default();
                    std::thread::scope(|s| {
                        let mut handles = Vec::with_capacity(workers);
                        let mut p = p_lo;
                        while p <= p_hi {
                            let lo = (p * page_rows).max(r1);
                            let hi = ((p + pages_per) * page_rows)
                                .saturating_sub(1)
                                .min(eff_r2);
                            handles.push(s.spawn(move || {
                                let mut local = StatsAcc::default();
                                visit_stats_values(sheet, &[(lo, c1, hi, eff_c2)], cancel, |r, c, v| {
                                    local.add_cell(sheet, styles, r, c, v)
                                });
                                local
                            }));
                            p += pages_per;
                        }
                        for h in handles {
                            if let Ok(part) = h.join() {
                                total.merge(part);
                            }
                        }
                    });
                    total.skipped_manual = skipped_manual_rows(&sheet.hidden_rows_user, rects);
                    return total;
                }
            }
        }
    }
    let mut acc = StatsAcc::default();
    visit_stats_values_with_disjoint(sheet, rects, known_disjoint, cancel, |r, c, v| {
        acc.add_cell(sheet, styles, r, c, v)
    });
    acc.skipped_manual = skipped_manual_rows(&sheet.hidden_rows_user, rects);
    acc
}

/// O(spans_live + spans_old) 检测两份行高 `Axis::spans()` 中「行高 <= 0」区间的对称差是否与选区重叠。
#[cfg(test)]
fn zero_size_diff_overlaps(
    live_spans: &[sheetcore::layout::Span],
    old_spans: &[sheetcore::layout::Span],
    rects: &[(u32, u32, u32, u32)],
) -> bool {
    zero_size_diff_overlaps_with(live_spans, old_spans, |lo, hi| {
        rects.iter().any(|&(r1, _, r2, _)| lo <= r2 && hi >= r1)
    })
}

fn zero_size_diff_overlaps_with(
    live_spans: &[sheetcore::layout::Span],
    old_spans: &[sheetcore::layout::Span],
    overlaps: impl Fn(u32, u32) -> bool,
) -> bool {
    let mut a: Vec<(u32, u32)> = live_spans
        .iter()
        .filter(|s| s.size <= 0.0)
        .map(|s| (s.start, s.end))
        .collect();
    let mut b: Vec<(u32, u32)> = old_spans
        .iter()
        .filter(|s| s.size <= 0.0)
        .map(|s| (s.start, s.end))
        .collect();
    let merge = |v: &mut Vec<(u32, u32)>| {
        let mut out: Vec<(u32, u32)> = Vec::with_capacity(v.len());
        for (lo, hi) in v.drain(..) {
            if let Some(last) = out.last_mut()
                && lo <= last.1.saturating_add(1)
            {
                last.1 = last.1.max(hi);
            } else {
                out.push((lo, hi));
            }
        }
        *v = out;
    };
    merge(&mut a);
    merge(&mut b);
    let (mut i, mut j) = (0usize, 0usize);
    let mut cur_a = a.first().copied();
    let mut cur_b = b.first().copied();
    while let (Some((a0, a1)), Some((b0, b1))) = (cur_a, cur_b) {
        if a1 < b0 {
            if overlaps(a0, a1) {
                return true;
            }
            i += 1;
            cur_a = a.get(i).copied();
        } else if b1 < a0 {
            if overlaps(b0, b1) {
                return true;
            }
            j += 1;
            cur_b = b.get(j).copied();
        } else {
            if a0 < b0 && overlaps(a0, b0 - 1) {
                return true;
            }
            if b0 < a0 && overlaps(b0, a0 - 1) {
                return true;
            }
            if a1 < b1 {
                cur_b = Some((a1 + 1, b1));
                i += 1;
                cur_a = a.get(i).copied();
            } else if b1 < a1 {
                cur_a = Some((b1 + 1, a1));
                j += 1;
                cur_b = b.get(j).copied();
            } else {
                i += 1;
                j += 1;
                cur_a = a.get(i).copied();
                cur_b = b.get(j).copied();
            }
        }
    }
    if let Some((a0, a1)) = cur_a {
        if overlaps(a0, a1) || a[i + 1..].iter().any(|&(lo, hi)| overlaps(lo, hi)) {
            return true;
        }
    }
    if let Some((b0, b1)) = cur_b {
        if overlaps(b0, b1) || b[j + 1..].iter().any(|&(lo, hi)| overlaps(lo, hi)) {
            return true;
        }
    }
    false
}

#[cfg(test)]
pub(super) fn collect_stats_values(
    sheet: &sheetcore::model::Sheet,
    rects: &[(u32, u32, u32, u32)],
) -> Vec<Option<f64>> {
    let mut vals = Vec::new();
    visit_stats_values(sheet, rects, None, |_, _, v| vals.push(v));
    vals
}

/// 多选区统计入口（测试兼容入口）；隐藏行口径见 [`stats_hidden_rows`]。
#[cfg(test)]
pub(super) fn status_stats_rects(
    sheet: &sheetcore::model::Sheet,
    rects: &[(u32, u32, u32, u32)],
    mask: u8,
) -> String {
    compute_stats_acc(sheet, rects, None).text(mask)
}

/// 状态栏统计文本（C25）：单矩形兼容入口；按位掩码输出 Excel 同名项。
#[cfg(test)]
pub(super) fn status_stats_text(
    sheet: &sheetcore::model::Sheet,
    rect: (u32, u32, u32, u32),
    mask: u8,
) -> String {
    status_stats_rects(sheet, &[rect], mask)
}

#[derive(Clone)]
enum StatsRects {
    Indexed(std::sync::Arc<crate::selection_index::SelectionIndex>),
    #[cfg(test)]
    Raw(Vec<(u32, u32, u32, u32)>),
}

impl StatsRects {
    #[inline]
    fn as_slice(&self) -> &[(u32, u32, u32, u32)] {
        match self {
            Self::Indexed(idx) => idx.all_sorted_raw(),
            #[cfg(test)]
            Self::Raw(v) => v.as_slice(),
        }
    }

    #[inline]
    fn known_disjoint(&self) -> bool {
        match self {
            Self::Indexed(idx) => idx.known_disjoint(),
            #[cfg(test)]
            Self::Raw(_) => false,
        }
    }
}

#[derive(Clone)]
pub(super) struct StatsKey {
    document: u64,
    sheet: u64,
    cells: sheetcore::store::CellVersion,
    style_revision: u64,
    // Only an evaluated filter can turn merge membership into row visibility.
    filter_merges: Option<u64>,
    rows: u64,
    visibility: (u64, u64),
    rects: StatsRects,
    filters: Vec<sheetcore::sort_filter::Filter>,
}

fn stats_filters<'a>(
    sheet: &'a sheetcore::Sheet, rects: &'a [(u32, u32, u32, u32)],
) -> impl Iterator<Item = &'a sheetcore::sort_filter::Filter> {
    let enabled = sheet.hidden_rows.is_empty();
    sheet.filters().filter(move |f| {
        enabled
            && (!f.allows.is_empty() || !f.criteria.is_empty())
            && rects.iter().any(|&(r1, _, r2, _)| r2 > f.range.0 && r1 <= f.range.2)
    })
}

fn stats_filters_indexed<'a>(
    sheet: &'a sheetcore::Sheet,
    sel_idx: &'a crate::selection_index::SelectionIndex,
) -> impl Iterator<Item = &'a sheetcore::sort_filter::Filter> {
    let enabled = sheet.hidden_rows.is_empty();
    sheet.filters().filter(move |f| {
        enabled
            && (!f.allows.is_empty() || !f.criteria.is_empty())
            && f.range.0 < u32::MAX
            && f.range.0 < f.range.2
            && sel_idx.overlaps_rect(f.range.0 + 1, 0, f.range.2, u32::MAX)
    })
}

impl StatsKey {
    #[cfg(test)]
    fn matches_selection_raw(&self, rects: &[(u32, u32, u32, u32)]) -> bool {
        self.rects.as_slice() == rects
    }

    fn matches_selection_indexed(&self, sel_idx: &crate::selection_index::SelectionIndex) -> bool {
        match &self.rects {
            StatsRects::Indexed(prev) => {
                prev.key() == sel_idx.key()
                    || (prev.fingerprint() == sel_idx.fingerprint()
                        && prev.all_sorted_raw() == sel_idx.all_sorted_raw())
            }
            #[cfg(test)]
            StatsRects::Raw(v) => v.as_slice() == sel_idx.all_sorted_raw(),
        }
    }

    #[cfg(test)]
    fn current(
        &mut self,
        doc: u64,
        live: &sheetcore::Sheet,
        rects: &[(u32, u32, u32, u32)],
        source: Option<&sheetcore::Sheet>,
    ) -> bool {
        if self.document != doc
            || self.sheet != live.identity
            || self.style_revision != live.display_style_revision()
            || self
                .filter_merges
                .is_some_and(|rev| rev != live.merges.revision())
            || !self.matches_selection_raw(rects)
        {
            return false;
        }
        let same_filters = if !live.hidden_rows.is_empty()
            && source.is_none_or(|old| !old.hidden_rows.is_empty())
            && self.filters.is_empty()
        {
            true
        } else {
            match source {
                Some(old) => stats_filters(old, rects).eq(stats_filters(live, rects)),
                None => self.filters.iter().eq(stats_filters(live, rects)),
            }
        };
        if !same_filters {
            return false;
        }
        let rows = live.rows.revision();
        let visibility = (live.hidden_rows.revision(), live.hidden_rows_user.revision());
        if self.rows != rows || self.visibility != visibility {
            let Some(old) = source else { return false; };
            let overlaps = |lo: u32, hi: u32| rects.iter().any(|&(r1, _, r2, _)| lo <= r2 && hi >= r1);
            if self.rows != rows && live.rows.zero_size_revision() != old.rows.zero_size_revision() {
                if (live.rows.default_size() <= 0.0) != (old.rows.default_size() <= 0.0) {
                    return false;
                }
                if zero_size_diff_overlaps_with(live.rows.spans(), old.rows.spans(), &overlaps) {
                    return false;
                }
            }
            for (before, after) in [(&old.hidden_rows, &live.hidden_rows), (&old.hidden_rows_user, &live.hidden_rows_user)] {
                if before.revision() != after.revision()
                    && before
                        .symmetric_difference_intervals(after)
                        .into_iter()
                        .any(|(lo, hi)| overlaps(lo, hi))
                {
                    return false;
                }
            }
        }
        if self.cells != *live.cell_version() {
            if self.filter_merges.is_some() && !live.merges.is_empty() {
                // A merged criterion may resolve to a cell outside the selected
                // filter column or row. Recheck in the worker, not on the frame.
                return false;
            }
            let Some(old) = source else { return false; };
            // Avoid synchronous UI-thread multi-thousand rect scan; let StatsWorker recompute.
            if rects.len() > 64 {
                return false;
            }
            if !live.same_cells_in(old, rects, false) {
                return false;
            }
            // A filter column can be outside the selection and still hide one of its rows.
            for f in stats_filters(live, rects) {
                let mut columns = Vec::new();
                for &(r1, _, r2, _) in rects {
                    let start = r1.max(f.range.0.saturating_add(1));
                    let end = r2.min(f.range.2);
                    if start <= end {
                        columns.extend(
                            f.allows
                                .keys()
                                .chain(f.criteria.keys())
                                .filter(|&&c| f.range.1 <= c && c <= f.range.3)
                                .map(|&c| (start, c, end, c)),
                        );
                    }
                }
                if !columns.is_empty() && !live.same_cells_in(old, &columns, false) {
                    return false;
                }
            }
        }
        self.cells = live.cell_version().clone();
        self.rows = rows;
        self.visibility = visibility;
        true
    }

    fn current_indexed(
        &mut self,
        doc: u64,
        live: &sheetcore::Sheet,
        sel_idx: &crate::selection_index::SelectionIndex,
        source: Option<&sheetcore::Sheet>,
    ) -> bool {
        if self.document != doc
            || self.sheet != live.identity
            || self.style_revision != live.display_style_revision()
            || self
                .filter_merges
                .is_some_and(|rev| rev != live.merges.revision())
            || !self.matches_selection_indexed(sel_idx)
        {
            return false;
        }
        let same_filters = if !live.hidden_rows.is_empty()
            && source.is_none_or(|old| !old.hidden_rows.is_empty())
            && self.filters.is_empty()
        {
            true
        } else {
            match source {
                Some(old) => stats_filters_indexed(old, sel_idx).eq(stats_filters_indexed(live, sel_idx)),
                None => self.filters.iter().eq(stats_filters_indexed(live, sel_idx)),
            }
        };
        if !same_filters {
            return false;
        }
        let rows = live.rows.revision();
        let visibility = (live.hidden_rows.revision(), live.hidden_rows_user.revision());
        if self.rows != rows || self.visibility != visibility {
            let Some(old) = source else { return false; };
            let overlaps = |lo: u32, hi: u32| sel_idx.overlaps_rect(lo, 0, hi, u32::MAX);
            if self.rows != rows && live.rows.zero_size_revision() != old.rows.zero_size_revision() {
                if (live.rows.default_size() <= 0.0) != (old.rows.default_size() <= 0.0) {
                    return false;
                }
                if zero_size_diff_overlaps_with(live.rows.spans(), old.rows.spans(), &overlaps) {
                    return false;
                }
            }
            for (before, after) in [(&old.hidden_rows, &live.hidden_rows), (&old.hidden_rows_user, &live.hidden_rows_user)] {
                if before.revision() != after.revision()
                    && before
                        .symmetric_difference_intervals(after)
                        .into_iter()
                        .any(|(lo, hi)| overlaps(lo, hi))
                {
                    return false;
                }
            }
        }
        if self.cells != *live.cell_version() {
            if self.filter_merges.is_some() && !live.merges.is_empty() {
                // A merged criterion may resolve to a cell outside the selected
                // filter column or row. Recheck in the worker, not on the frame.
                return false;
            }
            let Some(old) = source else { return false; };
            let rects = sel_idx.all_sorted_raw();
            if rects.len() > 64 {
                return false;
            }
            if !live.same_cells_in(old, rects, false) {
                return false;
            }
            for f in stats_filters_indexed(live, sel_idx) {
                let mut columns = Vec::new();
                for &(r1, _, r2, _) in rects {
                    let start = r1.max(f.range.0.saturating_add(1));
                    let end = r2.min(f.range.2);
                    if start <= end {
                        columns.extend(
                            f.allows
                                .keys()
                                .chain(f.criteria.keys())
                                .filter(|&&c| f.range.1 <= c && c <= f.range.3)
                                .map(|&c| (start, c, end, c)),
                        );
                    }
                }
                if !columns.is_empty() && !live.same_cells_in(old, &columns, false) {
                    return false;
                }
            }
        }
        self.cells = live.cell_version().clone();
        self.rows = rows;
        self.visibility = visibility;
        true
    }
}

/// 与统计快照一起共享单元格、行和列样式的 COW 存储，继承样式在后台按相同优先级解析。
fn stats_snapshot(sheet: &sheetcore::Sheet, with_filter: bool) -> std::sync::Arc<sheetcore::Sheet> {
    let mut snapshot = sheet.selection_stats_snapshot_with_filter(with_filter);
    if with_filter {
        snapshot.merges = sheet.merges.clone();
    }
    snapshot.styles = sheet.styles.clone();
    snapshot.row_styles = sheet.row_styles.clone();
    snapshot.col_styles = sheet.col_styles.clone();
    std::sync::Arc::new(snapshot)
}

struct StatsWorkItem {
    id: u64,
    snapshot: std::sync::Arc<sheetcore::Sheet>,
    styles: StyleTable,
    rects: StatsRects,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    wake: egui::Context,
}

struct StatsWorkerQueue {
    latest: Option<StatsWorkItem>,
    shutdown: bool,
}

pub(super) struct StatsWorker {
    queue: std::sync::Arc<(std::sync::Mutex<StatsWorkerQueue>, std::sync::Condvar)>,
    rx: std::sync::mpsc::Receiver<(u64, StatsAcc)>,
    next_id: u64,
}

impl StatsWorker {
    fn new() -> Self {
        let queue = std::sync::Arc::new((
            std::sync::Mutex::new(StatsWorkerQueue {
                latest: None,
                shutdown: false,
            }),
            std::sync::Condvar::new(),
        ));
        let (tx, rx) = std::sync::mpsc::channel::<(u64, StatsAcc)>();
        let q = queue.clone();
        crate::bg_gate::spawn_named("cellan-selection-stats", move || {
            let (lock, cvar) = &*q;
            loop {
                let item = {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while guard.latest.is_none() && !guard.shutdown {
                        guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                    if guard.shutdown {
                        break;
                    }
                    guard.latest.take()
                };
                let Some(item) = item else { continue };
                if item.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    continue;
                }
                let acc = compute_stats_acc_with_disjoint(
                    &item.snapshot,
                    Some(&item.styles),
                    item.rects.as_slice(),
                    item.rects.known_disjoint(),
                    Some(&item.cancel),
                );
                if item.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    continue;
                }
                if tx.send((item.id, acc)).is_err() {
                    break;
                }
                item.wake.request_repaint();
            }
        });
        Self {
            queue,
            rx,
            next_id: 1,
        }
    }

    fn submit(
        &mut self,
        snapshot: std::sync::Arc<sheetcore::Sheet>,
        styles: StyleTable,
        rects: StatsRects,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
        wake: egui::Context,
    ) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let (lock, cvar) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.latest.take() {
            prev.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        guard.latest = Some(StatsWorkItem {
            id,
            snapshot,
            styles,
            rects,
            cancel,
            wake,
        });
        cvar.notify_one();
        id
    }
}

impl Drop for StatsWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.latest.take() {
            prev.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        guard.shutdown = true;
        cvar.notify_one();
    }
}

pub(super) struct StatsJob {
    id: u64,
    key: StatsKey,
    pub(super) snapshot: std::sync::Arc<sheetcore::Sheet>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for StatsJob {
    fn drop(&mut self) {
        self.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

impl SheetApp {
    /// Zero-clone per-frame status-bar selection stats backed by cached `SelectionIndex`.
    /// Debounces snapshot/worker submissions while actively dragging a large selection.
    pub(super) fn selection_stats_label_cached_with_area(
        &mut self,
        ctx: &egui::Context,
        mask: u8,
    ) -> (String, u64) {
        use std::sync::atomic::Ordering;
        let sel_idx = self.selection_index();
        let area = sel_idx.total_area();
        let rect_count = sel_idx.rect_count();
        let sheet = self.wb.sheet(self.sheet_idx);
        let mut completed: Option<(u64, StatsAcc)> = None;
        if let Some(worker) = self.caches.stats_worker.as_ref() {
            while let Ok(msg) = worker.rx.try_recv() {
                completed = Some(msg);
            }
        }
        if let Some(job) = self.caches.stats_job.as_mut() {
            let current =
                job.key
                    .current_indexed(self.doc_uid, sheet, &sel_idx, Some(&job.snapshot));
            if !current {
                job.cancel.store(true, Ordering::Relaxed);
                self.caches.stats_job = None;
            } else if let Some((done_id, acc)) = completed.filter(|(id, _)| *id == job.id) {
                let _ = done_id;
                let finished = self.caches.stats_job.take().unwrap();
                if !finished.cancel.load(Ordering::Relaxed) {
                    self.caches.stat_cache =
                        Some((finished.key.clone(), acc, Some(finished.snapshot.clone())));
                }
            }
        }
        if mask == 0 || area == 0 {
            return (String::new(), area);
        }
        if let Some((key, acc, snapshot)) = self.caches.stat_cache.as_mut() {
            if key.current_indexed(self.doc_uid, sheet, &sel_idx, snapshot.as_deref()) {
                return (acc.text(mask), area);
            }
        }
        let dragging_sel =
            self.interaction.grid_press.is_some() || self.interaction.header_sel_drag.is_some();
        let offload = area > 4096 || rect_count > 64 || (dragging_sel && area > 512);
        if offload && self.caches.stats_job.is_some() {
            return (crate::i18n::pick("计算中…", "Calculating…").into(), area);
        }
        if !dragging_sel {
            self.caches.cf_inputs.stats_drag_last_submit = None;
        } else if offload {
            const DRAG_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(80);
            if let Some(last) = self.caches.cf_inputs.stats_drag_last_submit {
                let elapsed = last.elapsed();
                if elapsed < DRAG_DEBOUNCE {
                    ctx.request_repaint_after(DRAG_DEBOUNCE - elapsed);
                    if self
                        .caches
                        .stat_cache
                        .as_ref()
                        .is_some_and(|(k, _, _)| {
                            k.document != self.doc_uid || k.sheet != sheet.identity
                        })
                    {
                        self.caches.stat_cache = None;
                    }
                    let text = self
                        .caches
                        .stat_cache
                        .as_ref()
                        .map(|(_, acc, _)| acc.text(mask))
                        .unwrap_or_default();
                    return (text, area);
                }
            }
            self.caches.cf_inputs.stats_drag_last_submit = Some(std::time::Instant::now());
        }
        let has_active_filter = stats_filters_indexed(sheet, &sel_idx).next().is_some();
        let key = StatsKey {
            document: self.doc_uid,
            sheet: sheet.identity,
            cells: sheet.cell_version().clone(),
            style_revision: sheet.display_style_revision(),
            filter_merges: has_active_filter.then(|| sheet.merges.revision()),
            rows: sheet.rows.revision(),
            visibility: (
                sheet.hidden_rows.revision(),
                sheet.hidden_rows_user.revision(),
            ),
            rects: StatsRects::Indexed(std::sync::Arc::clone(&sel_idx)),
            filters: if !offload && has_active_filter {
                stats_filters_indexed(sheet, &sel_idx).cloned().collect()
            } else {
                Vec::new()
            },
        };
        if !offload {
            let acc = compute_stats_acc_with_disjoint(
                sheet,
                Some(&self.wb.styles),
                sel_idx.all_sorted_raw(),
                sel_idx.known_disjoint(),
                None,
            );
            let result = acc.text(mask);
            self.caches.stat_cache = Some((key, acc, None));
            return (result, area);
        }
        if self.caches.stats_job.is_none() {
            let snapshot = stats_snapshot(sheet, has_active_filter);
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let worker = self.caches.stats_worker.get_or_insert_with(StatsWorker::new);
            let id = worker.submit(
                snapshot.clone(),
                self.wb.styles.clone(),
                StatsRects::Indexed(std::sync::Arc::clone(&sel_idx)),
                cancel.clone(),
                ctx.clone(),
            );
            self.caches.stats_job = Some(StatsJob {
                id,
                key,
                snapshot,
                cancel,
            });
        }
        (crate::i18n::pick("计算中…", "Calculating…").into(), area)
    }

    #[cfg(test)]
    pub(super) fn selection_stats_label_cached(
        &mut self,
        ctx: &egui::Context,
        mask: u8,
    ) -> String {
        self.selection_stats_label_cached_with_area(ctx, mask).0
    }

    #[cfg(test)]
    pub(super) fn selection_stats_label(
        &mut self, ctx: &egui::Context, rects: &[(u32, u32, u32, u32)], area: u64, mask: u8,
    ) -> String {
        use std::sync::atomic::Ordering;
        let sheet = self.wb.sheet(self.sheet_idx);
        let mut completed: Option<(u64, StatsAcc)> = None;
        if let Some(worker) = self.caches.stats_worker.as_ref() {
            while let Ok(msg) = worker.rx.try_recv() {
                completed = Some(msg);
            }
        }
        if let Some(job) = self.caches.stats_job.as_mut() {
            let current = job.key.current(self.doc_uid, sheet, rects, Some(&job.snapshot));
            if !current {
                job.cancel.store(true, Ordering::Relaxed);
                self.caches.stats_job = None;
            } else if let Some((done_id, acc)) = completed.filter(|(id, _)| *id == job.id) {
                let _ = done_id;
                let finished = self.caches.stats_job.take().unwrap();
                if !finished.cancel.load(Ordering::Relaxed) {
                    self.caches.stat_cache = Some((finished.key.clone(), acc, Some(finished.snapshot.clone())));
                }
            }
        }
        if mask == 0 || area == 0 { return String::new(); }
        if let Some((key, acc, snapshot)) = self.caches.stat_cache.as_mut() {
            if key.current(self.doc_uid, sheet, rects, snapshot.as_deref()) { return acc.text(mask); }
        }
        let offload = area > 4096 || rects.len() > 64;
        if offload && self.caches.stats_job.is_some() {
            return crate::i18n::pick("计算中…", "Calculating…").into();
        }
        let has_active_filter = stats_filters(sheet, rects).next().is_some();
        let key = StatsKey {
            document: self.doc_uid, sheet: sheet.identity, cells: sheet.cell_version().clone(),
            style_revision: sheet.display_style_revision(),
            filter_merges: has_active_filter.then(|| sheet.merges.revision()),
            rows: sheet.rows.revision(), visibility: (sheet.hidden_rows.revision(), sheet.hidden_rows_user.revision()),
            rects: StatsRects::Raw(rects.to_vec()), filters: if !offload { stats_filters(sheet, rects).cloned().collect() } else { Vec::new() },
        };
        if !offload {
            let acc = compute_stats_acc_with_disjoint(sheet, Some(&self.wb.styles), rects, false, None);
            let result = acc.text(mask);
            self.caches.stat_cache = Some((key, acc, None));
            return result;
        }
        if self.caches.stats_job.is_none() {
            let snapshot = stats_snapshot(sheet, has_active_filter);
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let worker = self.caches.stats_worker.get_or_insert_with(StatsWorker::new);
            let id = worker.submit(
                snapshot.clone(),
                self.wb.styles.clone(),
                StatsRects::Raw(rects.to_vec()),
                cancel.clone(),
                ctx.clone(),
            );
            self.caches.stats_job = Some(StatsJob { id, key, snapshot, cancel });
        }
        crate::i18n::pick("计算中…", "Calculating…").into()
    }
}

pub(crate) fn is_calculating_stat_label(stat: &str) -> bool {
    stat == "计算中…" || stat == "Calculating…"
}

/// 当前帧状态栏统计快照：供状态栏逐项渲染、浮动统计菜单与右键菜单复用。
pub(crate) struct StatusStatsSnapshot {
    pub(crate) acc: Option<StatsAcc>,
    pub(crate) calculating: bool,
    pub(crate) items: Vec<StatusStatItem>,
    pub(crate) copy_summary: String,
}

/// 读取当前帧与 `selection_stats_label` 对齐的状态栏统计快照。
pub(crate) fn cached_status_stats(
    caches: &crate::app_state::RenderCacheState,
    stat: &str,
    mask: u8,
    sep: StatNumberSep,
    area: u64,
) -> StatusStatsSnapshot {
    let calculating = caches.stats_job.is_some() || is_calculating_stat_label(stat);
    if calculating {
        return StatusStatsSnapshot {
            acc: None,
            calculating: true,
            items: Vec::new(),
            copy_summary: String::new(),
        };
    }
    if area == 0 {
        return StatusStatsSnapshot {
            acc: Some(StatsAcc::default()),
            calculating: false,
            items: Vec::new(),
            copy_summary: String::new(),
        };
    }
    let acc = caches.stat_cache.as_ref().map(|(_, acc, _)| acc.clone());
    if mask == 0 {
        return StatusStatsSnapshot {
            acc,
            calculating: false,
            items: Vec::new(),
            copy_summary: String::new(),
        };
    }
    let items = acc.as_ref()
        .map(|a| a.items_with_sep(mask, sep))
        .unwrap_or_default();
    let copy_summary = items.iter()
        .map(|item| format!("{}: {}", item.label, item.copy_value))
        .collect::<Vec<_>>()
        .join("    ");
    StatusStatsSnapshot {
        acc,
        calculating: false,
        items,
        copy_summary,
    }
}

/// 将状态栏统计纯文本写入系统剪贴板，并退场旧的内部单元格/图片剪贴板。
pub(crate) fn copy_status_bar_text(
    ctx: &egui::Context,
    clipboard: &mut crate::app_state::ClipboardState,
    text: &str,
) {
    if text.is_empty() {
        return;
    }
    clipboard.replace_with_plain_text();
    ctx.copy_text(text.to_string());
    #[cfg(test)]
    crate::clipboard::set_test_clipboard(text);
}

impl SheetApp {
    /// 驱动当前选区的全项统计缓存（供行号/列标右键菜单「行统计 / 列统计」复用，不阻塞 UI 线程）。
    pub(crate) fn ensure_head_stats_cached(&mut self, ctx: &egui::Context) {
        let _ = self.selection_stats_label_cached_with_area(ctx, 0b11_1111);
    }

    /// 读取当前行/列选区的只读统计摘要（选区计数 O(intervals)；格值统计复用缓存或小表稀疏快算，大表走后台工作线程）。
    pub(crate) fn head_selection_stats_snapshot(
        &self,
        is_col: bool,
    ) -> crate::ctx_menu_ops::HeadSelectionSummary {
        let rects = self.sel_rects();
        let sh = self.wb.sheet(self.sheet_idx);
        let (total_selected, interval_count, visible_selected, hidden_selected) =
            crate::ctx_menu_ops::compute_head_selection_metrics(sh, &rects, is_col);
        let sep = StatNumberSep::from_u8(self.app.prefs.stat_num_sep);

        let mut acc_opt: Option<StatsAcc> = None;
        let mut calculating = self.caches.stats_job.is_some();

        // 优先复用状态栏已缓存的当前选区统计结果（零扫描）
        if let Some((key, acc, _snapshot)) = self.caches.stat_cache.as_ref() {
            let same_doc_sheet = key.document == self.doc_uid
                && key.sheet == sh.identity
                && key.style_revision == sh.display_style_revision()
                && key
                    .filter_merges
                    .is_none_or(|rev| rev == sh.merges.revision())
                && key.cells == *sh.cell_version()
                && key.rows == sh.rows.revision()
                && key.visibility
                    == (sh.hidden_rows.revision(), sh.hidden_rows_user.revision());
            let mut sorted_rects = rects.clone();
            sorted_rects.sort_unstable();
            let same_rects = match &key.rects {
                StatsRects::Indexed(prev) => prev.all_sorted_raw() == sorted_rects.as_slice(),
                #[cfg(test)]
                StatsRects::Raw(v) => v.as_slice() == sorted_rects.as_slice(),
            };
            if same_doc_sheet && same_rects {
                acc_opt = Some(acc.clone());
                calculating = false;
            }
        }

        // 未命中缓存且数据区与选区交集较小（<= 4,096 格且 <= 64 块）时同步稀疏快算，首帧即显结果
        if acc_opt.is_none() && !calculating {
            if let Some((ur1, uc1, ur2, uc2)) = sh.used_bounds() {
                if rects.len() <= 64 {
                    let mut clamped = Vec::with_capacity(rects.len());
                    let mut clamped_area: u64 = 0;
                    for &(r1, c1, r2, c2) in &rects {
                        let a = r1.max(ur1);
                        let b = c1.max(uc1);
                        let c = r2.min(ur2);
                        let d = c2.min(uc2);
                        if a <= c && b <= d {
                            clamped.push((a, b, c, d));
                            clamped_area = clamped_area
                                .saturating_add(u64::from(c - a + 1).saturating_mul(u64::from(d - b + 1)));
                        }
                    }
                    if clamped.is_empty() {
                        acc_opt = Some(StatsAcc::default());
                    } else if clamped_area <= 4_096 {
                        acc_opt = Some(compute_stats_acc_with_disjoint(
                            sh,
                            Some(&self.wb.styles),
                            &clamped,
                            false,
                            None,
                        ));
                    } else {
                        calculating = true;
                    }
                } else {
                    calculating = true;
                }
            } else {
                acc_opt = Some(StatsAcc::default());
            }
        }

        let items = acc_opt
            .as_ref()
            .map(|a| a.items_with_sep(0b11_1111, sep))
            .unwrap_or_default();
        let copy_all = if items.is_empty() {
            String::new()
        } else {
            let unit = if is_col {
                crate::i18n::pick("列", "cols")
            } else {
                crate::i18n::pick("行", "rows")
            };
            let prefix = if crate::i18n::is_en() {
                format!("Selected {total_selected} {unit}")
            } else {
                format!("已选 {total_selected} {unit}")
            };
            let joined = items
                .iter()
                .map(|it| format!("{}: {}", it.label, it.copy_value))
                .collect::<Vec<_>>()
                .join("    ");
            format!("{prefix}    {joined}")
        };
        crate::ctx_menu_ops::HeadSelectionSummary {
            total_selected,
            interval_count,
            visible_selected,
            hidden_selected,
            calculating,
            items,
            copy_all,
        }
    }

    /// 复制行号/列标右键菜单中的单项或全部统计值。
    pub(crate) fn copy_head_stat(&mut self, ctx: &egui::Context, is_col: bool, bit: u8) {
        let summary = self.head_selection_stats_snapshot(is_col);
        let unit = if is_col {
            crate::i18n::pick("列", "cols")
        } else {
            crate::i18n::pick("行", "rows")
        };
        if bit == 0 {
            let text = summary.total_selected.to_string();
            copy_status_bar_text(ctx, &mut self.clipboard, &text);
            self.status = if crate::i18n::is_en() {
                format!("Copied selected count: {text} {unit}")
            } else {
                format!("已复制选中{unit}数：{text}")
            };
            return;
        }
        if bit == 255 {
            if !summary.copy_all.is_empty() {
                copy_status_bar_text(ctx, &mut self.clipboard, &summary.copy_all);
                self.status = crate::i18n::pick("已复制全部统计结果", "Copied all statistics").into();
            }
            return;
        }
        if let Some(item) = summary.items.iter().find(|it| it.bit == bit) {
            copy_status_bar_text(ctx, &mut self.clipboard, &item.copy_value);
            self.status = if crate::i18n::is_en() {
                format!("Copied {}: {}", item.label, item.display_value)
            } else {
                format!("已复制{}：{}", item.label, item.display_value)
            };
        }
    }
}

const STAT_COPY_TOAST_HOLD_SECS: f64 = 1.2;
const STAT_COPY_TOAST_FADE_SECS: f64 = 0.3;
const STAT_COPY_TOAST_TOTAL_SECS: f64 = STAT_COPY_TOAST_HOLD_SECS + STAT_COPY_TOAST_FADE_SECS;

#[derive(Clone, Debug, Default)]
struct StatCopyToast {
    bit: u8,
    anchor_x: f32,
    anchor_top: f32,
    copied_at: f64,
}

fn stat_copy_toast_id() -> egui::Id {
    egui::Id::new("status_stat_copy_toast")
}

fn stat_menu_popup_id() -> egui::Id {
    egui::Id::new("status_stats_menu_popup")
}

fn stat_menu_pass_id() -> egui::Id {
    stat_menu_popup_id().with("dismiss_pass")
}

fn stat_menu_trigger_rect_id() -> egui::Id {
    stat_menu_popup_id().with("trigger_rect")
}

pub(crate) fn status_stats_popup_open(ctx: &egui::Context) -> bool {
    ctx.memory(|m| m.is_popup_open(stat_menu_popup_id()))
}

pub(crate) fn close_status_stats_popup(ctx: &egui::Context) {
    if status_stats_popup_open(ctx) {
        ctx.memory_mut(|m| m.close_popup());
    }
    crate::ui_kit::clear_popup_dismiss_pass(ctx, stat_menu_pass_id());
}

fn stat_copy_toast_alpha(elapsed: f64) -> Option<f32> {
    if elapsed < 0.0 || elapsed >= STAT_COPY_TOAST_TOTAL_SECS {
        return None;
    }
    if elapsed <= STAT_COPY_TOAST_HOLD_SECS {
        Some(1.0)
    } else {
        Some((1.0 - ((elapsed - STAT_COPY_TOAST_HOLD_SECS) / STAT_COPY_TOAST_FADE_SECS) as f32).clamp(0.0, 1.0))
    }
}

/// 绘制状态栏统计项配置按钮矢量图标（对齐 WPS 状态栏 `[≡` 统计图标）。
fn draw_status_stats_icon(painter: &egui::Painter, rect: egui::Rect, col: egui::Color32) {
    let s = egui::Stroke::new(1.25_f32, col);
    let l = rect.left() + 1.5;
    let r = rect.right() - 1.5;
    let t = rect.top() + 1.5;
    let b = rect.bottom() - 1.5;
    let mid_y = (t + b) * 0.5;
    let spine_cap = l + 3.2;
    // 左侧卡片边框 `[`
    painter.line_segment([egui::pos2(spine_cap, t), egui::pos2(l, t)], s);
    painter.line_segment([egui::pos2(l, t), egui::pos2(l, b)], s);
    painter.line_segment([egui::pos2(l, b), egui::pos2(spine_cap, b)], s);
    // 右侧三条统计列表线 `≡`
    let line_l = l + 4.8;
    painter.line_segment([egui::pos2(line_l, t + 1.2), egui::pos2(r, t + 1.2)], s);
    painter.line_segment([egui::pos2(line_l, mid_y), egui::pos2(r - 1.6, mid_y)], s);
    painter.line_segment([egui::pos2(line_l, b - 1.2), egui::pos2(r, b - 1.2)], s);
}

const POPUP_STAT_ROWS: [(u8, &str, &str, egui::Key, char); 6] = [
    (1, "平均值(A)", "Average (A)", egui::Key::A, 'a'),
    (2, "计数(C)", "Count (C)", egui::Key::C, 'c'),
    (4, "数值计数(O)", "Numerical Count (O)", egui::Key::O, 'o'),
    (16, "最小值(I)", "Min (I)", egui::Key::I, 'i'),
    (32, "最大值(M)", "Max (M)", egui::Key::M, 'm'),
    (8, "求和(S)", "Sum (S)", egui::Key::S, 's'),
];

/// 在状态栏右侧（`right_to_left` 布局内）绘制统计项配置图标按钮与可逐项左键单击复制的统计项。
/// 返回本次点击（或右键“复制统计结果”）触发的待复制纯文本。
pub(crate) fn draw_status_bar_stats(
    ui: &mut egui::Ui,
    status_pal: crate::theme::ThemePalette,
    stat_mask: &mut u8,
    stat_sep: &mut StatNumberSep,
    stat: &str,
    snapshot: &StatusStatsSnapshot,
) -> Option<String> {
    if ui.available_width() < 36.0 {
        return None;
    }
    let mut copied_text: Option<String> = None;
    let popup_id = stat_menu_popup_id();
    let pass_id = stat_menu_pass_id();
    let popup_open = ui.memory(|m| m.is_popup_open(popup_id));

    ui.add_space(8.0);
    let (sep_r, _) = ui.allocate_exact_size(egui::Vec2::new(1.0, 12.0), egui::Sense::hover());
    ui.painter().rect_filled(sep_r, 0.0, status_pal.chrome_separator());
    ui.add_space(6.0);

    let prev_spacing = ui.spacing().item_spacing.x;
    ui.spacing_mut().item_spacing.x = if ui.max_rect().width() < 760.0 { 2.0 } else { 4.0 };

    // 为左侧 `[≡` 统计菜单按钮预留 28px，确保窄窗下仍可点击打开菜单
    const TRIGGER_BTN_W: f32 = 22.0;
    const TRIGGER_RESERVE_W: f32 = TRIGGER_BTN_W + 6.0;

    let now = ui.ctx().input(|i| i.time);
    let toast_id = stat_copy_toast_id();
    let mut active_toast = ui
        .ctx()
        .data(|d| d.get_temp::<StatCopyToast>(toast_id))
        .filter(|t| stat_copy_toast_alpha(now - t.copied_at).is_some());
    let mut new_toast: Option<StatCopyToast> = None;

    if snapshot.calculating && !stat.is_empty() {
        let item_avail = (ui.available_width() - TRIGGER_RESERVE_W).max(0.0);
        if item_avail >= 28.0 {
            let resp = ui.add(
                egui::Label::new(
                    egui::RichText::new(stat)
                        .size(11.0)
                        .color(status_pal.text_weak),
                )
                .truncate(),
            );
            let stat_tip = if crate::i18n::is_en() {
                format!("{stat}\nRight-click to choose stats")
            } else {
                format!("{stat}\n右键选择统计项")
            };
            resp.clone().on_hover_text(stat_tip);
            resp.context_menu(|ui| {
                if let Some(summary) = stats_mask_menu(ui, stat_mask, stat_sep, snapshot) {
                    copied_text = Some(summary);
                }
            });
        }
    } else if !snapshot.items.is_empty() {
        let pad_x = if ui.max_rect().width() < 880.0 { 3.0_f32 } else { 6.0_f32 };
        let label_font = egui::FontId::proportional(11.0);
        let value_font = egui::FontId::new(
            11.0,
            crate::system_fonts::tabular_family_in(
                ui.ctx(),
                false,
                egui::FontFamily::Monospace,
            ),
        );
        // 父容器使用 right_to_left 布局，逆序绘制以保持从左到右为「平均值 / 计数 / 数值计数 / 求和 / 最小值 / 最大值」
        for (index, item) in snapshot.items.iter().rev().enumerate() {
            let avail = (ui.available_width() - TRIGGER_RESERVE_W).max(0.0);
            if avail < 28.0 {
                break;
            }
            let display = item.display_text();
            let prefix = format!("{}: ", item.label);
            let build_job = |label_col: egui::Color32, val_col: egui::Color32, wrap_w: Option<f32>| {
                let mut job = egui::text::LayoutJob::default();
                job.append(
                    &prefix,
                    0.0,
                    egui::TextFormat {
                        font_id: label_font.clone(),
                        color: label_col,
                        ..Default::default()
                    },
                );
                job.append(
                    &item.display_value,
                    0.0,
                    egui::TextFormat {
                        font_id: value_font.clone(),
                        color: val_col,
                        ..Default::default()
                    },
                );
                if let Some(max_w) = wrap_w {
                    job.wrap = egui::text::TextWrapping::truncate_at_width(max_w);
                } else {
                    job.wrap.max_width = f32::INFINITY;
                }
                job
            };
            let full_w = ui
                .painter()
                .layout_job(build_job(status_pal.text_weak, status_pal.text, None))
                .size()
                .x;
            // Leave the remaining items in the menu rather than showing a bare "Count: …".
            if index > 0 && full_w + pad_x * 2.0 > avail {
                break;
            }
            let btn_w = (full_w + pad_x * 2.0).min(avail);
            let (_, rect) = ui.allocate_space(egui::Vec2::new(btn_w, 18.0));
            let id = ui.make_persistent_id(("status_stat_item", item.bit));
            let resp = ui.interact(rect, id, egui::Sense::click());

            let toast_alpha_here = active_toast
                .as_ref()
                .filter(|t| t.bit == item.bit)
                .and_then(|t| stat_copy_toast_alpha(now - t.copied_at))
                .unwrap_or(0.0);
            if toast_alpha_here > 0.0
                && let Some(t) = active_toast.as_mut()
            {
                t.anchor_x = rect.center().x;
                t.anchor_top = rect.top();
            }

            let clicked = resp.clicked();
            if clicked {
                copied_text = Some(item.copy_value.clone());
                new_toast = Some(StatCopyToast {
                    bit: item.bit,
                    anchor_x: rect.center().x,
                    anchor_top: rect.top(),
                    copied_at: now,
                });
            }

            let hov = crate::ui_kit::anim_hover(ui.ctx(), resp.id.with("hov"), resp.hovered());
            let hi = hov.max(if clicked { 1.0 } else { toast_alpha_here });
            let bg = if resp.is_pointer_button_down_on() {
                status_pal.pressed
            } else {
                crate::ui_kit::lerp_color(egui::Color32::TRANSPARENT, status_pal.hover_on_page, hi)
            };
            if bg != egui::Color32::TRANSPARENT {
                ui.painter().rect_filled(rect, 3.0, bg);
            }
            let label_col = crate::ui_kit::lerp_color(status_pal.text_weak, status_pal.text, hi);
            let val_col = crate::ui_kit::lerp_color(status_pal.text_weak, status_pal.text, 0.65 + hi * 0.35);
            let inner_w = (btn_w - pad_x * 2.0).max(0.0);
            let galley = ui
                .painter()
                .layout_job(build_job(label_col, val_col, Some(inner_w)));
            let text_pos = egui::pos2(
                rect.left() + pad_x,
                rect.center().y - galley.size().y * 0.5,
            );
            ui.painter().galley(text_pos, galley, label_col);

            crate::ui_kit::a11y_name(&resp, &display, true, None);
            crate::ui_kit::focus_ring(ui, &resp, rect, 3.0);
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }

            let showing_toast_here = clicked || toast_alpha_here > 0.0;
            if resp.hovered() && !showing_toast_here && !popup_open {
                resp.clone().on_hover_text(item.copy_tip(&display));
            }
            resp.context_menu(|ui| {
                if let Some(summary) = stats_mask_menu(ui, stat_mask, stat_sep, snapshot) {
                    copied_text = Some(summary);
                }
            });
        }
    }

    // 紧靠统计项最左侧的 `[≡` 统计配置按钮（对齐 WPS 状态栏），点击弹出实时统计与分隔格式面板
    if ui.available_width() >= TRIGGER_BTN_W {
        let (_, trig_rect) = ui.allocate_space(egui::Vec2::new(TRIGGER_BTN_W, 18.0));
        let trig_id = ui.make_persistent_id("status_stats_menu_btn");
        let trig_resp = ui.interact(trig_rect, trig_id, egui::Sense::click());
        let trig_hov = crate::ui_kit::anim_hover(
            ui.ctx(),
            trig_resp.id.with("hov"),
            !popup_open && trig_resp.hovered(),
        );
        let trig_bg = if trig_resp.is_pointer_button_down_on() {
            status_pal.pressed
        } else if popup_open {
            status_pal.hover_on_page
        } else {
            crate::ui_kit::lerp_color(egui::Color32::TRANSPARENT, status_pal.hover_on_page, trig_hov)
        };
        if trig_bg != egui::Color32::TRANSPARENT {
            ui.painter().rect_filled(trig_rect, 3.0, trig_bg);
        }
        let icon_col = if popup_open {
            status_pal.text
        } else {
            crate::ui_kit::lerp_color(status_pal.text_weak, status_pal.text, trig_hov)
        };
        let icon_rect = egui::Rect::from_center_size(trig_rect.center(), egui::Vec2::splat(13.0));
        draw_status_stats_icon(ui.painter(), icon_rect, icon_col);
        let btn_label = crate::i18n::pick("自定义状态栏统计", "Customize Status Bar Statistics");
        crate::ui_kit::a11y_name(&trig_resp, btn_label, true, Some(popup_open));
        crate::ui_kit::focus_ring(ui, &trig_resp, trig_rect, 3.0);
        if trig_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        ui.ctx()
            .data_mut(|d| d.insert_temp(stat_menu_trigger_rect_id(), trig_rect));
        if trig_resp.clicked() {
            ui.memory_mut(|m| m.toggle_popup(popup_id));
            if !popup_open {
                crate::ui_kit::clear_popup_dismiss_pass(ui.ctx(), pass_id);
            }
        }
        if !popup_open {
            trig_resp.on_hover_text(crate::i18n::pick(
                "自定义状态栏统计与分隔格式",
                "Customize status bar statistics & number grouping",
            ));
        }
    }

    ui.spacing_mut().item_spacing.x = prev_spacing;

    if let Some(toast) = new_toast.or(active_toast) {
        ui.ctx().data_mut(|d| d.insert_temp(toast_id, toast));
    }

    copied_text
}

/// 在状态栏统计按钮正上方绘制 WPS 风格浮动统计配置卡片：
/// 6 项统计（带勾选标记与当前实时值）+ 分隔线 +「带中文单位分隔(H)」/「使用千位分隔符(T)」。
/// 返回 `true` 表示当前弹窗保持打开或本帧刚消费了键盘按键（调用方应阻止按键穿透到网格）。
pub(crate) fn draw_status_stats_popup(
    ctx: &egui::Context,
    pal: crate::theme::ThemePalette,
    stat_mask: &mut u8,
    stat_sep: &mut StatNumberSep,
    snapshot: &StatusStatsSnapshot,
) -> bool {
    let popup_id = stat_menu_popup_id();
    let pass_id = stat_menu_pass_id();
    if !ctx.memory(|m| m.is_popup_open(popup_id)) {
        crate::ui_kit::clear_popup_dismiss_pass(ctx, pass_id);
        return false;
    }

    let screen = ctx.screen_rect();
    let trigger_rect = ctx
        .data(|d| d.get_temp::<egui::Rect>(stat_menu_trigger_rect_id()))
        .unwrap_or_else(|| {
            egui::Rect::from_min_size(
                egui::pos2((screen.right() - 280.0).max(screen.left() + 8.0), screen.bottom() - 22.0),
                egui::vec2(22.0, 18.0),
            )
        });

    // 键盘助记符（A/C/O/I/M/S/H/T），在未聚焦文本框时响应并消费事件
    let mut consumed_key = false;
    if !ctx.wants_keyboard_input() {
        let mut strip_chars: Vec<char> = Vec::new();
        ctx.input_mut(|i| {
            for &(bit, _, _, key, ch) in &POPUP_STAT_ROWS {
                if i.consume_key(egui::Modifiers::NONE, key) {
                    *stat_mask ^= bit;
                    strip_chars.push(ch);
                    consumed_key = true;
                }
            }
            if i.consume_key(egui::Modifiers::NONE, egui::Key::H) {
                *stat_sep = stat_sep.toggle(StatNumberSep::ChineseUnit);
                strip_chars.push('h');
                consumed_key = true;
            }
            if i.consume_key(egui::Modifiers::NONE, egui::Key::T) {
                *stat_sep = stat_sep.toggle(StatNumberSep::Thousands);
                strip_chars.push('t');
                consumed_key = true;
            }
            if !strip_chars.is_empty() {
                i.events.retain(|ev| {
                    !matches!(ev, egui::Event::Text(t) if t.chars().all(|c| strip_chars.contains(&c.to_ascii_lowercase())))
                });
            }
        });
    }

    let en = crate::i18n::is_en();
    let acc = snapshot.acc.clone().unwrap_or_default();
    let font = egui::FontId::proportional(12.0);
    let zh_sep_label = if en {
        "Chinese Unit Grouping (H)"
    } else {
        "带中文单位分隔(H)"
    };
    let thou_sep_label = if en {
        "Use Thousands Separator (T)"
    } else {
        "使用千位分隔符(T)"
    };

    let row_values: Vec<String> = POPUP_STAT_ROWS
        .iter()
        .map(|&(bit, _, _, _, _)| {
            if snapshot.calculating {
                "…".to_string()
            } else {
                acc.popup_value(bit, *stat_sep)
            }
        })
        .collect();

    // 预先测算卡片精确尺寸，使首帧弹出即精准贴合按钮正上方且不抖动
    let measure_painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Tooltip,
        popup_id.with("measure"),
    ));
    let value_font = |val: &str| -> egui::FontId {
        if !val.is_empty() && val.is_ascii() {
            egui::FontId::monospace(12.0)
        } else {
            font.clone()
        }
    };
    let mut max_content_w = 0.0_f32;
    for (idx, &(_, zh, en_lbl, _, _)) in POPUP_STAT_ROWS.iter().enumerate() {
        let lbl = if en { en_lbl } else { zh };
        let lw = measure_painter
            .layout_no_wrap(lbl.to_owned(), font.clone(), pal.text)
            .size()
            .x;
        let vw = measure_painter
            .layout_no_wrap(row_values[idx].clone(), value_font(&row_values[idx]), pal.text)
            .size()
            .x;
        max_content_w = max_content_w.max(lw + 28.0 + vw);
    }
    for lbl in [zh_sep_label, thou_sep_label] {
        let lw = measure_painter
            .layout_no_wrap(lbl.to_owned(), font.clone(), pal.text)
            .size()
            .x;
        max_content_w = max_content_w.max(lw + 8.0);
    }
    let check_col_w = 28.0_f32;
    let right_pad = 14.0_f32;
    let inner_w = (check_col_w + max_content_w + right_pad)
        .max(210.0)
        .min((screen.width() - 24.0).max(180.0));
    let pop_w = inner_w + 12.0; // popup_frame 两侧各 6px 内边距

    let row_h = 28.0_f32;
    let row_gap = 2.0_f32;
    let sep_block_h = 11.0_f32;
    let est_h = 12.0 + 8.0 * row_h + 7.0 * row_gap + sep_block_h;
    let last_h = ctx
        .data(|d| d.get_temp::<f32>(popup_id.with("h")))
        .unwrap_or(est_h);
    let pos_x = trigger_rect.left().clamp(
        screen.left() + 6.0,
        (screen.right() - pop_w - 6.0).max(screen.left() + 6.0),
    );
    let pos_y = (trigger_rect.top() - last_h - 4.0).max(screen.top() + 6.0);

    let draw_popup_row = |ui: &mut egui::Ui,
                          id_salt: &str,
                          checked: bool,
                          label: &str,
                          value: Option<&str>|
     -> egui::Response {
        let (_, rect) = ui.allocate_space(egui::Vec2::new(inner_w, row_h));
        let resp = ui.interact(rect, ui.make_persistent_id(id_salt), egui::Sense::click());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let hov = crate::ui_kit::anim_hover(ui.ctx(), resp.id.with("hov"), resp.hovered());
        let bg = if resp.is_pointer_button_down_on() {
            pal.pressed
        } else {
            crate::ui_kit::lerp_color(egui::Color32::TRANSPARENT, pal.hover, hov)
        };
        if bg != egui::Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, 5.0, bg);
        }
        if checked {
            crate::ui_kit::paint_check(
                ui.painter(),
                egui::pos2(rect.left() + 14.0, rect.center().y),
                10.5,
                if pal.theme == crate::theme::AppTheme::HighContrast {
                    pal.text
                } else {
                    pal.text_weak
                },
            );
        }
        ui.painter().text(
            egui::pos2(rect.left() + check_col_w, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            font.clone(),
            pal.text,
        );
        if let Some(val) = value {
            ui.painter().text(
                egui::pos2(rect.right() - right_pad, rect.center().y),
                egui::Align2::RIGHT_CENTER,
                val,
                value_font(val),
                pal.text,
            );
        }
        crate::ui_kit::a11y_name(&resp, label, true, Some(checked));
        crate::ui_kit::focus_ring(ui, &resp, rect, 5.0);
        resp
    };

    let area = egui::Area::new(popup_id)
        .order(egui::Order::Tooltip)
        .movable(false)
        .fade_in(false)
        .fixed_pos(egui::pos2(pos_x, pos_y))
        .default_size(egui::vec2(pop_w, est_h))
        .show(ctx, |ui| {
            crate::ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = row_gap;
                for (idx, &(bit, zh, en_lbl, _, _)) in POPUP_STAT_ROWS.iter().enumerate() {
                    let lbl = if en { en_lbl } else { zh };
                    let checked = *stat_mask & bit != 0;
                    if draw_popup_row(
                        ui,
                        zh,
                        checked,
                        lbl,
                        Some(row_values[idx].as_str()),
                    )
                    .clicked()
                    {
                        *stat_mask ^= bit;
                    }
                }
                let (_, sep_rect) = ui.allocate_space(egui::Vec2::new(inner_w, sep_block_h));
                ui.painter().hline(
                    (sep_rect.left() + 8.0)..=(sep_rect.right() - 8.0),
                    sep_rect.center().y,
                    egui::Stroke::new(1.0_f32, pal.card_border),
                );
                if draw_popup_row(
                    ui,
                    "stat_sep_zh",
                    *stat_sep == StatNumberSep::ChineseUnit,
                    zh_sep_label,
                    None,
                )
                .clicked()
                {
                    *stat_sep = stat_sep.toggle(StatNumberSep::ChineseUnit);
                }
                if draw_popup_row(
                    ui,
                    "stat_sep_thou",
                    *stat_sep == StatNumberSep::Thousands,
                    thou_sep_label,
                    None,
                )
                .clicked()
                {
                    *stat_sep = stat_sep.toggle(StatNumberSep::Thousands);
                }
            });
        });

    ctx.data_mut(|d| d.insert_temp(popup_id.with("h"), area.response.rect.height()));

    let esc_dismiss = ctx.input(|i| i.key_pressed(egui::Key::Escape));
    if crate::ui_kit::should_dismiss_popup(ctx, pass_id, &[trigger_rect, area.response.rect]) {
        if esc_dismiss {
            ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            consumed_key = true;
        }
        close_status_stats_popup(ctx);
        return consumed_key;
    }

    true
}

/// 在全局 Tooltip 浮层绘制状态栏统计项点击后的“复制成功”气泡提示（带向下小三角，自动淡出）。
pub(crate) fn draw_status_stat_copy_toast(
    ctx: &egui::Context,
    pal: crate::theme::ThemePalette,
) -> bool {
    let toast_id = stat_copy_toast_id();
    let Some(toast) = ctx.data(|d| d.get_temp::<StatCopyToast>(toast_id)) else {
        return false;
    };
    let now = ctx.input(|i| i.time);
    let elapsed = now - toast.copied_at;
    let Some(alpha) = stat_copy_toast_alpha(elapsed) else {
        ctx.data_mut(|d| d.remove_temp::<StatCopyToast>(toast_id));
        return false;
    };
    if elapsed <= STAT_COPY_TOAST_HOLD_SECS {
        let remaining_hold = (STAT_COPY_TOAST_HOLD_SECS - elapsed).max(0.016);
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(remaining_hold));
    } else {
        ctx.request_repaint();
    }

    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, toast_id));
    let label = crate::i18n::pick("复制成功", "Copied");
    let bg = pal.dialog_bg.gamma_multiply(alpha);
    let border = pal.card_border.gamma_multiply(alpha);
    let text_col = pal.text.gamma_multiply(alpha);
    let galley = painter.layout_no_wrap(
        label.to_owned(),
        egui::FontId::proportional(12.0),
        text_col,
    );

    let pad_x = 12.0_f32;
    let pad_y = 6.0_f32;
    let box_w = galley.size().x + pad_x * 2.0;
    let box_h = galley.size().y + pad_y * 2.0;
    let caret_h = 5.0_f32;
    let caret_half_w = 5.0_f32;
    let gap = 3.0_f32;

    let screen = ctx.screen_rect();
    let tip_y = toast.anchor_top - gap;
    let box_bottom = tip_y - caret_h;
    let box_top = (box_bottom - box_h).max(screen.top() + 4.0);
    let box_left = (toast.anchor_x - box_w * 0.5).clamp(
        screen.left() + 4.0,
        (screen.right() - 4.0 - box_w).max(screen.left() + 4.0),
    );
    let bubble_rect = egui::Rect::from_min_size(
        egui::pos2(box_left, box_top),
        egui::vec2(box_w, box_h),
    );
    let tip_x = toast
        .anchor_x
        .clamp(bubble_rect.left() + 10.0, bubble_rect.right() - 10.0);

    if pal.theme != crate::theme::AppTheme::HighContrast {
        let mut shadow = crate::ui_kit::card_shadow(pal, 14, 4);
        shadow.color = shadow.color.gamma_multiply(alpha);
        painter.add(shadow.as_shape(bubble_rect, 5.0));
    }
    painter.rect_filled(bubble_rect, 5.0, bg);
    painter.rect_stroke(
        bubble_rect,
        5.0,
        egui::Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let caret_base_y = bubble_rect.bottom();
    painter.add(egui::Shape::convex_polygon(
        vec![
            egui::pos2(tip_x - caret_half_w, caret_base_y - 1.2),
            egui::pos2(tip_x + caret_half_w, caret_base_y - 1.2),
            egui::pos2(tip_x, caret_base_y + caret_h),
        ],
        bg,
        egui::Stroke::NONE,
    ));
    let caret_stroke = egui::Stroke::new(1.0_f32, border);
    painter.line_segment(
        [
            egui::pos2(tip_x - caret_half_w, caret_base_y - 0.5),
            egui::pos2(tip_x, caret_base_y + caret_h),
        ],
        caret_stroke,
    );
    painter.line_segment(
        [
            egui::pos2(tip_x, caret_base_y + caret_h),
            egui::pos2(tip_x + caret_half_w, caret_base_y - 0.5),
        ],
        caret_stroke,
    );
    let text_pos = egui::pos2(
        bubble_rect.center().x - galley.size().x * 0.5,
        bubble_rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, text_col);
    true
}

/// UI-25 状态栏右键统计菜单：六项实时统计开关 + 中文单位/千位分隔格式 + 复制当前结果。
pub(super) fn stats_mask_menu(
    ui: &mut egui::Ui,
    mask: &mut u8,
    sep: &mut StatNumberSep,
    snapshot: &StatusStatsSnapshot,
) -> Option<String> {
    let mut copied = None;
    let en = crate::i18n::is_en();
    let acc = snapshot.acc.clone().unwrap_or_default();
    ui.set_min_width(204.0);
    for &(bit, zh, en_lbl, _, _) in &POPUP_STAT_ROWS {
        let name = if en { en_lbl } else { zh };
        let val = if snapshot.calculating {
            "…".to_string()
        } else {
            acc.popup_value(bit, *sep)
        };
        let mut on = *mask & bit != 0;
        let changed = ui
            .horizontal(|ui| {
                let c = ui.checkbox(&mut on, name).changed();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(val)
                            .size(12.0)
                            .color(crate::theme::palette().text_weak),
                    );
                });
                c
            })
            .inner;
        if changed {
            if on {
                *mask |= bit;
            } else {
                *mask &= !bit;
            }
        }
    }
    ui.separator();
    let mut zh_on = *sep == StatNumberSep::ChineseUnit;
    if ui
        .checkbox(
            &mut zh_on,
            crate::i18n::pick("带中文单位分隔(H)", "Chinese Unit Grouping (H)"),
        )
        .changed()
    {
        *sep = sep.toggle(StatNumberSep::ChineseUnit);
    }
    let mut thou_on = *sep == StatNumberSep::Thousands;
    if ui
        .checkbox(
            &mut thou_on,
            crate::i18n::pick("使用千位分隔符(T)", "Use Thousands Separator (T)"),
        )
        .changed()
    {
        *sep = sep.toggle(StatNumberSep::Thousands);
    }
    ui.separator();
    if crate::ui_kit::popup_item(
        ui,
        crate::i18n::pick("复制统计结果", "Copy Summary"),
        !snapshot.copy_summary.is_empty() && !snapshot.calculating,
        0.0,
    )
        .clicked()
    {
        copied = Some(snapshot.copy_summary.clone());
        ui.close_menu();
    }
    copied
}

#[cfg(test)]
mod perf_tests {
    use super::{
        StatNumberSep, StatsAcc, StatusStatItem, format_stat_display_value,
        stat_menu_trigger_rect_id, status_stats_popup_open, zero_size_diff_overlaps,
    };
    use crate::SheetApp;
    use eframe::egui;
    use sheetcore::layout::Span;
    use sheetcore::model::{Cell, Value};

    fn find_text_rect(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<egui::Rect> {
        fn walk(shape: &egui::Shape, needle: &str) -> Option<egui::Rect> {
            match shape {
                egui::Shape::Text(t) if t.galley.text() == needle => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()))
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, needle)),
                _ => None,
            }
        }
        shapes.iter().find_map(|cs| walk(&cs.shape, needle))
    }

    fn copied_commands(out: &egui::FullOutput) -> Vec<String> {
        out.platform_output
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                egui::OutputCommand::CopyText(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    fn run_status_bar_frame(
        app: &mut SheetApp,
        ctx: &egui::Context,
        screen: egui::Rect,
        time: f64,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ctx| {
                crate::frame_pipeline::update_phase4_status_bar_and_sidebars(app, ctx);
            },
        )
    }

    fn click_events(pos: egui::Pos2) -> Vec<egui::Event> {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    #[test]
    fn zero_size_diff_overlaps_runs_in_o_spans_on_million_rows() {
        let mk = |start, end| Span { start, end, size: 0.0, start_px: 0.0, end_px: 0.0 };
        let a = [mk(100, 999_900)];
        let b_same = [mk(100, 999_900)];
        assert!(!zero_size_diff_overlaps(&a, &b_same, &[(0, 0, 1_000_000, 5)]));

        let b_split = [mk(100, 499_999), mk(500_101, 999_900)];
        assert!(!zero_size_diff_overlaps(&a, &b_split, &[(0, 0, 499_999, 5)]));
        assert!(zero_size_diff_overlaps(&a, &b_split, &[(500_050, 0, 600_000, 5)]));
    }

    #[test]
    fn stats_acc_items_match_summary_and_trim_numeric_values() {
        let _env = crate::test_env::TestEnv::new("stats-acc-items");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let mut acc = StatsAcc::default();
        acc.add(Some(10.0));
        acc.add(Some(20.0));
        acc.add(None); // non-empty text cell
        acc.add(Some(30.5));

        let mk_item = |bit: u8, label: &'static str, v: &str| StatusStatItem {
            bit,
            label,
            display_value: v.into(),
            copy_value: v.into(),
        };
        let average = |label: &'static str| StatusStatItem {
            copy_value: "20.166666666666668".into(),
            ..mk_item(1, label, "20.1666666666667")
        };
        let default_items = acc.items(0b00_1011);
        assert_eq!(
            default_items,
            vec![
                average("平均值"),
                mk_item(2, "计数", "4"),
                mk_item(8, "求和", "60.5"),
            ]
        );
        let all_items = acc.items(0b11_1111);
        assert_eq!(all_items.len(), 6);
        assert!(all_items[0].copy_tip(&all_items[0].display_text()).contains("显示值已舍入"));
        assert_eq!(all_items[2], mk_item(4, "数值计数", "3"));
        assert_eq!(all_items[4], mk_item(16, "最小值", "10"));
        assert_eq!(all_items[5], mk_item(32, "最大值", "30.5"));
        assert_eq!(
            acc.text(0b11_1111),
            "平均值: 20.1666666666667    计数: 4    数值计数: 3    求和: 60.5    最小值: 10    最大值: 30.5"
        );

        let mut neg_zero = StatsAcc::default();
        neg_zero.add(Some(-0.0));
        assert_eq!(neg_zero.items(8)[0].copy_value, "0");

        let mut text_only = StatsAcc::default();
        text_only.add(None);
        assert_eq!(text_only.items(0b11_1111), vec![mk_item(2, "计数", "1")]);

        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::EnUs);
        assert_eq!(
            acc.items(0b00_1011),
            vec![
                average("Average"),
                mk_item(2, "Count", "4"),
                mk_item(8, "Sum", "60.5"),
            ]
        );
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
    }

    #[test]
    fn status_bar_group_click_and_manual_hidden_rows_preserve_selection() {
        let _env = crate::test_env::TestEnv::new("status-bar-group-and-hidden");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.wb.sheets.push(sheetcore::Sheet::new("Second"));
        app.interaction.selected_sheets.extend([0, 1]);
        app.app.prefs.stat_mask = 8;
        app.app.prefs.stat_num_sep = 0;
        app.sel = (0, 0);
        app.sel_end = (2, 0);
        app.doc.view.extra_sel = vec![(1, 2, 3, 2)];
        let sh = app.wb.sheet_mut(0);
        for (r, c, n) in [(0, 0, 1.), (1, 0, 2.), (2, 0, 4.), (1, 2, 8.), (3, 2, 16.)] {
            sh.set(r, c, Cell { value: Value::Number(n), formula: None });
        }
        sh.hidden_rows_user.insert(1);
        sh.hidden_rows_user.insert(8);
        sh.hidden_cols.insert(2);
        let before = (app.wb.dirty, app.undo.depth(), app.wb.sheet(0).cell_version().clone());
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(760.0, 600.0));
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.0, vec![]);
        let group = find_text_rect(&out.shapes, "同步编辑 2 张表 · 取消分组")
            .or_else(|| find_text_rect(&out.shapes, "同步 2 表 · 取消分组")).unwrap();
        let manual = find_text_rect(&out.shapes, "统计已跳过 1 行（手动隐藏）")
            .or_else(|| find_text_rect(&out.shapes, "跳过手动隐藏 1 行")).unwrap();
        assert_eq!(app.selection_stats_label_cached(&ctx, 8), "求和: 21");
        let sum = find_text_rect(&out.shapes, "求和: 21").expect("760 px 必须给一项统计留足位置");
        assert!(group.right() < manual.left() && manual.right() < sum.left());
        assert!(find_text_rect(&out.shapes, "已筛选 3/4 行").is_none());
        let _ = run_status_bar_frame(&mut app, &ctx, screen, 1.1, click_events(group.center()));
        assert!(app.interaction.selected_sheets.is_empty());
        assert_eq!((app.sheet_idx, app.sel, app.sel_end), (0, (0, 0), (2, 0)));
        assert_eq!(app.doc.view.extra_sel, [(1, 2, 3, 2)]);
        assert_eq!(app.app.prefs.stat_mask, 8);
        assert_eq!(before, (app.wb.dirty, app.undo.depth(), app.wb.sheet(0).cell_version().clone()));
        app.wb.sheet_mut(0).hidden_rows_user.clear();
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.2, vec![]);
        assert!(find_text_rect(&out.shapes, "同步编辑 2 张表 · 取消分组").is_none());
        assert!(find_text_rect(&out.shapes, "统计已跳过 1 行（手动隐藏）").is_none());
        assert!(find_text_rect(&out.shapes, "求和: 31").is_some());
        app.app.prefs.stat_mask = 0;
        app.wb.sheet_mut(0).hidden_rows_user.insert(1);
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.3, vec![]);
        assert!(find_text_rect(&out.shapes, "统计已跳过 1 行（手动隐藏）").is_none());
        assert_eq!(app.app.prefs.stat_mask, 0);

        let mut hidden = sheetcore::layout::HiddenIndices::default();
        hidden.insert_range(10, 1_048_575);
        let ranges = [(50, 2, 79, 2), (5, 0, 59, 0), (12, 1, 25, 1), (90, 0, 99, 0)];
        assert_eq!(super::skipped_manual_rows(&hidden, &ranges), 80);
        assert_eq!(super::skipped_manual_rows(&hidden, &[(0, 0, 1_048_575, 0)]), hidden.len());
    }

    #[test]
    fn status_bar_filter_counts_and_condition_popup_follow_active_table() {
        use sheetcore::sort_filter::Filter;
        let _env = crate::test_env::TestEnv::new("status-bar-filter-popup");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.prefs.stat_mask = 8;
        app.doc.view.scroll.y = 3000.0;
        app.sel = (102, 2);
        app.sel_end = (103, 2);
        let sh = app.wb.sheet_mut(0);
        for (r, c, s) in [(0, 0, "部门"), (1, 0, "销售"), (2, 0, "财务"),
            (100, 2, "区域"), (101, 2, "东区"), (102, 2, "西区"), (103, 2, "西区")] {
            sh.set(r, c, Cell { value: Value::Text(s.into()), formula: None });
        }
        sh.filter = Some(Filter::new(0, 0, 2, 0));
        sh.tables.push(sheetcore::table::Table {
            name: "Orders".into(), range: (100, 2, 103, 2), columns: vec!["区域".into()],
            filter: Some(Box::new(Filter::new(100, 2, 103, 2))), ..Default::default()
        });
        sh.hidden_rows_user.insert(103);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0));
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.0, vec![]);
        assert!(find_text_rect(&out.shapes, "已筛选 3/3 行").is_none(), "打开箭头不代表已筛选");
        let sh = app.wb.sheet_mut(0);
        sh.filter.as_mut().unwrap().allows.insert(0, ["财务".to_owned()].into_iter().collect());
        sh.tables[0].filter.as_mut().unwrap().allows.insert(2, ["西区".to_owned()].into_iter().collect());
        assert_eq!(app.wb.reapply_sheet_filters(0).unwrap().0, 2);
        let before = (app.wb.dirty, app.undo.depth(), app.doc.view.scroll, app.sel, app.sel_end);
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.1, vec![]);
        let label = find_text_rect(&out.shapes, "已筛选 2/3 行 +1").unwrap();
        assert!(find_text_rect(&out.shapes, "统计已跳过 1 行（手动隐藏）").is_some());
        let _ = run_status_bar_frame(&mut app, &ctx, screen, 1.2, click_events(label.center()));
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.3, vec![]);
        assert!(find_text_rect(&out.shapes, "当前筛选条件").is_some());
        assert!(find_text_rect(&out.shapes, "Orders · C101:C104").is_some());
        let table = find_text_rect(&out.shapes, "区域 (C101)  ·  西区").unwrap();
        let sheet = find_text_rect(&out.shapes, "部门 (A1)  ·  财务").unwrap();
        assert!(table.center().y < sheet.center().y);
        let _ = run_status_bar_frame(&mut app, &ctx, screen, 1.4, click_events(label.center()));
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.5, vec![]);
        assert!(find_text_rect(&out.shapes, "当前筛选条件").is_none());
        assert_eq!(before, (app.wb.dirty, app.undo.depth(), app.doc.view.scroll, app.sel, app.sel_end));
        let sh = app.wb.sheet_mut(0);
        sh.tables[0].filter.as_mut().unwrap().allows.clear();
        sh.filter.as_mut().unwrap().allows.insert(0, Default::default());
        assert_eq!(app.wb.reapply_sheet_filters(0).unwrap().0, 2);
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::EnUs);
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.6, vec![]);
        assert!(find_text_rect(&out.shapes, "Filtered 0/2 rows").is_some());
        assert!(find_text_rect(&out.shapes, "Stats skip 1 manually hidden row").is_some());
        app.wb.sheet_mut(0).filter.as_mut().unwrap().allows.clear();
        assert_eq!(app.wb.reapply_sheet_filters(0).unwrap().0, 0);
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.7, vec![]);
        assert!(find_text_rect(&out.shapes, "Filtered 0/2 rows").is_none());
        assert!(app.wb.sheet(0).hidden_rows_user.contains(&103));

        // 同一范围再次筛选，缓存必须按新隐藏区间更新。多选值在点击时展开。
        let allowed = ["东区", "North", "South", "East", "West", "Other", "Central"];
        let sh = app.wb.sheet_mut(0);
        sh.tables[0].filter.as_mut().unwrap().allows.insert(
            2, allowed.into_iter().map(str::to_owned).collect(),
        );
        assert_eq!(app.wb.reapply_sheet_filters(0).unwrap().0, 2);
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.8, vec![]);
        let label = find_text_rect(&out.shapes, "Filtered 1/3 rows").unwrap();
        let _ = run_status_bar_frame(&mut app, &ctx, screen, 1.9, click_events(label.center()));
        let out = run_status_bar_frame(&mut app, &ctx, screen, 2.1, vec![]);
        let expand = find_text_rect(&out.shapes, "Show all values").unwrap();
        let _ = run_status_bar_frame(&mut app, &ctx, screen, 2.2, click_events(expand.center()));
        let out = run_status_bar_frame(&mut app, &ctx, screen, 2.5, vec![]);
        assert!(allowed.iter().any(|value| find_text_rect(&out.shapes, value).is_some()));
        assert_eq!(before, (app.wb.dirty, app.undo.depth(), app.doc.view.scroll, app.sel, app.sel_end));
    }

    #[test]
    fn status_bar_whole_column_filter_follows_merged_tail() {
        let _env = crate::test_env::TestEnv::new("status-bar-whole-column-merge");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        app.workspace.show_start = false;
        let sh = app.wb.sheet_mut(0);
        sh.set(0, 0, Cell { value: Value::Text("部门".into()), formula: None });
        sh.set(1, 0, Cell { value: Value::Text("财务".into()), formula: None });
        let mut filter = sheetcore::sort_filter::Filter::new(0, 0, 1_048_575, 0);
        filter.allows.insert(0, ["财务".to_owned()].into_iter().collect());
        let range = filter.range;
        sh.filter = Some(filter);
        app.wb.reapply_sheet_filters(0).unwrap();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 600.0));
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.0, vec![]);
        assert!(find_text_rect(&out.shapes, "已筛选 1/1 行").is_some());
        app.wb.sheet_mut(0).merges.push((1, 0, 4, 0));
        app.wb.reapply_sheet_filters(0).unwrap();
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.1, vec![]);
        assert!(find_text_rect(&out.shapes, "已筛选 4/4 行").is_some());
        assert_eq!(
            crate::structural_ops::filter_match_summary_for_range(&app.wb, 0, range).as_deref(),
            Some("已筛选：找到 4 / 4 条记录")
        );
    }

    #[test]
    fn status_bar_narrow_combined_feedback_remains_clickable() {
        let _env = crate::test_env::TestEnv::new("status-bar-narrow-combined");
        for width in [520.0, 760.0] {
            let ctx = egui::Context::default();
            let mut app = SheetApp::new_with_context(&ctx, None);
            let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::EnUs);
            app.workspace.show_start = false;
            app.workspace.has_open_workbook = true;
            app.wb.sheets.push(sheetcore::Sheet::new("Second"));
            app.interaction.selected_sheets.extend([0, 1]);
            app.app.prefs.stat_mask = 8;
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("Region".into()), formula: None });
            sh.set(1_048_575, 0, Cell { value: Value::Text("West".into()), formula: None });
            let mut filter = sheetcore::sort_filter::Filter::new(0, 0, 1_048_575, 0);
            filter.allows.insert(0, [String::new(), "West".to_owned()].into_iter().collect());
            sh.filter = Some(filter);
            sh.hidden_rows_user.insert(3);
            app.sel = (1, 0);
            app.sel_end = (4, 0);
            app.begin_edit(Some("=SUM(".into()));
            let before = (app.undo.depth(), app.wb.dirty);
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 600.0));
            let out = run_status_bar_frame(&mut app, &ctx, screen, 1.0, vec![]);
            let locate = |out: &egui::FullOutput, labels: &[&str]| {
                let rect = labels.iter().find_map(|s| find_text_rect(&out.shapes, s))
                    .unwrap_or_else(|| panic!("{width}px 未找到 {labels:?}"));
                assert!(out.shapes.iter().any(|shape| {
                    shape.clip_rect.expand(1.0).contains_rect(rect)
                        && labels.iter().any(|s| find_text_rect(std::slice::from_ref(shape), s) == Some(rect))
                }), "{width}px {labels:?} 被裁剪");
                rect
            };
            let mode = locate(&out, &["Pick refs · F2", "Arrows select refs · F2 to switch"]);
            let group_labels = ["Ungroup", "2 sheets · Ungroup", "Editing 2 sheets · Ungroup"];
            let group = locate(&out, &group_labels);
            let filter = locate(&out, &["Filtered", "Filtered 1048575/1048575 rows"]);
            assert!(mode.right() < group.left() && group.right() < filter.left());
            let _ = run_status_bar_frame(&mut app, &ctx, screen, 1.1, click_events(filter.center()));
            let out = run_status_bar_frame(&mut app, &ctx, screen, 1.2, vec![]);
            assert!(find_text_rect(&out.shapes, "Active filters").is_some());
            let _ = run_status_bar_frame(&mut app, &ctx, screen, 1.3, click_events(filter.center()));
            let out = run_status_bar_frame(&mut app, &ctx, screen, 1.4, vec![]);
            let group = locate(&out, &group_labels);
            let _ = run_status_bar_frame(&mut app, &ctx, screen, 1.5, click_events(group.center()));
            assert!(app.interaction.selected_sheets.is_empty());
            assert_eq!(app.editing.as_ref().unwrap().buf, "=SUM(");
            assert_eq!(before, (app.undo.depth(), app.wb.dirty));
        }
    }

    #[test]
    fn status_bar_filter_conditions_use_percent_and_date_labels() {
        let _env = crate::test_env::TestEnv::new("status-bar-filter-formatted-values");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        app.workspace.show_start = false;
        app.wb.date_system = sheetcore::model::DateSystem::D1904;
        let mut style = app.wb.styles.get(0).clone();
        style.format = "0.0%".into();
        let percent = app.wb.styles.intern(style.clone());
        style.format = "yyyy-mm-dd".into();
        let date = app.wb.styles.intern(style);
        let sh = app.wb.sheet_mut(0);
        sh.set_col_style(0, percent);
        sh.set_style(1, 1, date);
        for (col, name, n) in [(0, "比例", 0.125), (1, "日期", 1.0)] {
            sh.set(0, col, Cell { value: Value::Text(name.into()), formula: None });
            sh.set(1, col, Cell { value: Value::Number(n), formula: None });
        }
        let mut filter = sheetcore::sort_filter::Filter::new(0, 0, 1, 1);
        filter.allows.insert(0, ["0.125".to_owned()].into_iter().collect());
        filter.allows.insert(1, ["1".to_owned()].into_iter().collect());
        sh.filter = Some(filter);
        let before = (app.undo.depth(), app.wb.dirty);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 600.0));
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.0, vec![]);
        let button = find_text_rect(&out.shapes, "已筛选 1/1 行").unwrap();
        let _ = run_status_bar_frame(&mut app, &ctx, screen, 1.1, click_events(button.center()));
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.2, vec![]);
        assert!(find_text_rect(&out.shapes, "比例 (A1)  ·  12.5%").is_some());
        assert!(find_text_rect(&out.shapes, "日期 (B1)  ·  1904-01-02").is_some());
        app.wb.date_system = sheetcore::model::DateSystem::D1900;
        app.wb.sheet_mut(0).set_col_style(0, 0);
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.3, vec![]);
        assert!(find_text_rect(&out.shapes, "日期 (B1)  ·  1900-01-01").is_some());
        assert!(find_text_rect(&out.shapes, "比例 (A1)  ·  0.125").is_some());
        assert_eq!(before, (app.undo.depth(), app.wb.dirty));

        // Deterministically hold the worker slot through two changes. No stale
        // result may replace the latest request or leave the popup waiting.
        let pending = std::sync::Arc::new(());
        let slot = egui::Id::new("status_filter_conditions").with("labels_in_flight");
        ctx.data_mut(|data| data.insert_temp(slot, std::sync::Arc::downgrade(&pending)));
        app.wb.sheet_mut(0).filter.as_mut().unwrap().range.2 = 2049;
        let loading = run_status_bar_frame(&mut app, &ctx, screen, 1.4, vec![]);
        assert!(find_text_rect(&loading.shapes, "比例 (A1)  ·  正在读取筛选值…").is_some());
        let sh = app.wb.sheet_mut(0);
        sh.set_col_style(0, percent);
        sh.set(1, 0, Cell { value: Value::Number(0.5), formula: None });
        sh.filter.as_mut().unwrap().allows.insert(0, ["0.5".to_owned()].into_iter().collect());
        let loading = run_status_bar_frame(&mut app, &ctx, screen, 1.5, vec![]);
        assert!(find_text_rect(&loading.shapes, "比例 (A1)  ·  正在读取筛选值…").is_some());
        drop(pending);
        let started = std::time::Instant::now();
        loop {
            let elapsed = started.elapsed().as_secs_f64();
            let out = run_status_bar_frame(&mut app, &ctx, screen, 1.6 + elapsed, vec![]);
            if find_text_rect(&out.shapes, "比例 (A1)  ·  50.0%").is_some() {
                break;
            }
            assert!(elapsed < 5.0, "最新请求未恢复");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn status_bar_formula_arrows_track_f2_and_reference_mode() {
        use crate::EditMode;
        let _env = crate::test_env::TestEnv::new("status-bar-formula-arrows");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.prefs.lang = crate::i18n::AppLang::ZhCn as u8;
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        let before = (app.wb.dirty, app.undo.depth(), app.wb.sheet(0).cell_version().clone());
        app.begin_edit(Some("=SUM(".into()));
        let mut frame = |events| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 720.0))),
                events, ..Default::default()
            };
            let mut window = eframe::Frame::_new_kittest();
            let out = ctx.run(input, |ctx| eframe::App::update(&mut *app, ctx, &mut window));
            (out, app.editing.as_ref().map(|ed| (ed.mode, ed.buf.clone(), ed.caret)))
        };
        let key = |key| vec![egui::Event::Key {
            key, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE,
        }];
        let _ = frame(vec![]);
        let (out, _) = frame(vec![]);
        assert!(find_text_rect(&out.shapes, "方向键选引用 · F2 切换").is_some());
        let (_, edit) = frame(key(egui::Key::ArrowDown));
        assert_eq!(edit, Some((EditMode::Point, "=SUM(A2".into(), 7)));
        let (out, _) = frame(vec![]);
        assert!(find_text_rect(&out.shapes, "方向键选引用 · F2 切换").is_some());
        let _ = frame(key(egui::Key::F2));
        let (out, edit) = frame(vec![]);
        assert!(find_text_rect(&out.shapes, "方向键移光标 · F2 切换").is_some());
        assert_eq!(edit, Some((EditMode::Edit, "=SUM(A2".into(), 7)));
        let (_, edit) = frame(key(egui::Key::ArrowLeft));
        assert_eq!(edit, Some((EditMode::Edit, "=SUM(A2".into(), 6)));
        assert_eq!(before, (app.wb.dirty, app.undo.depth(), app.wb.sheet(0).cell_version().clone()));
    }

    #[test]
    fn status_bar_click_preserves_tiny_and_precise_numbers() {
        let _env = crate::test_env::TestEnv::new("status-bar-precise-click");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        crate::clipboard::clear_test_clipboard();
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.app.prefs.stat_mask = 8;
        app.app.prefs.stat_num_sep = 0;
        app.sel = (0, 0);
        app.sel_end = (1, 0);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
        let mut time = 1.0;
        for (a, b, display, copy) in [
            (0.00002, 0.00002, "0.00004", "0.00004"),
            (-0.12345, 0.0, "-0.12345", "-0.12345"),
            (1.0 / 3.0, 0.0, "0.333333333333333", "0.3333333333333333"),
            (9_007_199_254_740_991.0, 0.0, "9007199254740991", "9007199254740991"),
            (-1e-20, 0.0, "-1E-20", "-1E-20"),
            (-0.0, -0.0, "0", "0"),
        ] {
            for (row, number) in [(0, a), (1, b)] {
                app.wb.sheet_mut(0).set(row, 0, Cell { value: Value::Number(number), formula: None });
            }
            let before = app.wb.sheet(0).cell_version().clone();
            let dirty = app.wb.dirty;
            let out = run_status_bar_frame(&mut app, &ctx, screen, time, vec![]);
            let pos = find_text_rect(&out.shapes, &format!("求和: {display}"))
                .unwrap_or_else(|| panic!("缺少求和 {display}")).center();
            let out = run_status_bar_frame(&mut app, &ctx, screen, time + 0.1, click_events(pos));
            assert_eq!(copied_commands(&out), vec![copy.to_string()]);
            assert_eq!(crate::clipboard::read_text().as_deref(), Some(copy));
            assert_eq!(copy.parse::<f64>().unwrap(), a + b);
            assert_eq!(app.wb.dirty, dirty);
            assert_eq!(app.wb.sheet(0).cell_version(), &before);
            time += 2.0;
        }
    }

    #[test]
    fn status_bar_counts_every_visible_row_for_escaped_wildcards_and_double_conditions() {
        use sheetcore::sort_filter::{CmpOp, Criterion, Filter};
        let _env = crate::test_env::TestEnv::new("status-filter-literal");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.sel = (1, 1);
        app.sel_end = (2, 1);
        let sh = app.wb.sheet_mut(0);
        for (r, text, n) in [(1, "A*B", 10.0), (2, "C*D", 20.0)] {
            sh.set(r, 0, Cell { value: Value::text(text), formula: None });
            sh.set(r, 1, Cell { value: Value::Number(n), formula: None });
        }
        for rule in [
            Criterion::new(CmpOp::Eq, "*~**"),
            Criterion::compound(CmpOp::Eq, "A~*B", false, CmpOp::Eq, "C~*D"),
            Criterion::compound(CmpOp::Ge, "A", true, CmpOp::Le, "D"),
        ] {
            let mut filter = Filter::new(0, 0, 2, 1);
            filter.criteria.insert(0, rule);
            assert!(filter.hidden_row_intervals_in_workbook(&app.wb, 0).is_empty());
            assert!(crate::filter_choices::compute_filter_hidden_fast(app.wb.sheet(0), &filter).is_empty());
            app.wb.sheet_mut(0).filter = Some(filter);
            assert!(app.wb.sheet(0).hidden_rows.is_empty());
            assert_eq!(app.selection_stats_label_cached(&ctx, 8), "求和: 30");
        }
    }

    #[test]
    fn status_bar_formats_visible_numbers_and_refreshes_style_cache() {
        let _env = crate::test_env::TestEnv::new("status-bar-formats");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        crate::clipboard::clear_test_clipboard();
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.app.prefs.stat_mask = 0b00_1011;
        app.app.prefs.stat_num_sep = 0;
        app.sel = (0, 0);
        app.sel_end = (1, 0);
        app.doc.view.extra_sel = vec![(0, 2, 0, 2), (0, 0, 0, 0)];
        let mut style = app.wb.styles.get(0).clone();
        style.format = "0.00%".into();
        let percent = app.wb.styles.intern(style.clone());
        style.bold = true;
        let bold_percent = app.wb.styles.intern(style.clone());
        style.format = "[$€-407]#,##0.00".into();
        let currency = app.wb.styles.intern(style);
        let sh = app.wb.sheet_mut(0);
        sh.set_col_style(0, percent);
        sh.set_style(0, 2, bold_percent);
        sh.set_style(1, 0, currency);
        sh.hidden_rows_user.insert(1);
        for (r, c, n) in [(0, 0, 0.125), (0, 2, 0.25), (1, 0, 50.0)] {
            sh.set(r, c, Cell { value: Value::Number(n), formula: None });
        }
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
        let out = run_status_bar_frame(&mut app, &ctx, screen, 1.0, vec![]);
        let pos = find_text_rect(&out.shapes, "求和: 37.50%").expect("同格式数值去重并跳过隐藏行").center();
        assert!(find_text_rect(&out.shapes, "平均值: 18.75%").is_some());
        assert!(find_text_rect(&out.shapes, "计数: 2").is_some());
        let click = run_status_bar_frame(&mut app, &ctx, screen, 1.1, click_events(pos));
        assert_eq!(copied_commands(&click), vec!["0.375".to_string()]);

        app.wb.sheet_mut(0).set_style(0, 2, currency);
        assert_eq!(app.selection_stats_label_cached(&ctx, 8), "求和: 0.375");
        app.wb.sheet_mut(0).set_col_style(0, currency);
        assert!(app.selection_stats_label_cached(&ctx, 8).starts_with("求和: ≈€"));
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(30_429.0), formula: None });
        app.app.prefs.stat_num_sep = StatNumberSep::ChineseUnit as u8;
        let out = run_status_bar_frame(&mut app, &ctx, screen, 3.0, vec![]);
        let pos = find_text_rect(&out.shapes, "求和: €3万0429.25").expect("保留货币与用户选定的分组").center();
        let click = run_status_bar_frame(&mut app, &ctx, screen, 3.1, click_events(pos));
        assert_eq!(copied_commands(&click), vec!["30429.25".to_string()]);
        let acc = &app.caches.stat_cache.as_ref().unwrap().1;
        assert_eq!(acc.popup_value(8, StatNumberSep::Thousands), "€30,429.25");
        let snap = super::cached_status_stats(&app.caches, "", 8, StatNumberSep::ChineseUnit, 4);
        assert_eq!(snap.copy_summary, "求和: 30429.25");
        let mut scaled = app.wb.styles.get(0).clone();
        scaled.format = r#"0.00,,"百万元""#.into();
        let scaled = app.wb.styles.intern(scaled);
        app.wb.sheet_mut(0).set_col_style(0, scaled);
        app.wb.sheet_mut(0).set_style(0, 2, scaled);
        assert_eq!(app.selection_stats_label_cached(&ctx, 8), "求和: 30429.25");
        for (code, value, expected) in [
            ("#.00", 0.0002, "0.0002"),
            ("#.00%", 0.000002, "0.0002%"),
        ] {
            let fmt = super::StatFormat { style: 0, code: code.into() };
            assert_eq!(fmt.display(value, StatNumberSep::None).as_deref(), Some(expected));
        }
        let fmt = super::StatFormat { style: 0, code: "#.00".into() };
        let half = fmt.display(0.5, StatNumberSep::None).unwrap();
        assert_eq!(half.parse::<f64>().unwrap(), 0.5);
    }

    #[test]
    fn status_bar_worker_tracks_inherited_formats_across_threshold() {
        let _env = crate::test_env::TestEnv::new("status-bar-style-worker");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let mut style = app.wb.styles.get(0).clone();
        style.format = "0.00%".into();
        let percent = app.wb.styles.intern(style);
        let sh = app.wb.sheet_mut(0);
        sh.set_col_style(0, percent);
        sh.set(0, 0, Cell { value: Value::Number(0.00002), formula: None });
        app.sel = (0, 0);
        for area in [4095, 4096, 4097] {
            app.sel_end = (area - 1, 0);
            let first = app.selection_stats_label_cached(&ctx, 8);
            assert_eq!(super::is_calculating_stat_label(&first), area > 4096);
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let result = app.selection_stats_label_cached(&ctx, 8);
                if !super::is_calculating_stat_label(&result) {
                    assert_eq!(result, "求和: 0.002%");
                    break;
                }
                assert!(std::time::Instant::now() < until);
                std::thread::yield_now();
            }
        }
        app.wb.sheet_mut(0).set_style(0, 0, 0);
        assert!(super::is_calculating_stat_label(&app.selection_stats_label_cached(&ctx, 8)));
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while super::is_calculating_stat_label(&app.selection_stats_label_cached(&ctx, 8)) {
            assert!(std::time::Instant::now() < until);
            std::thread::yield_now();
        }
        assert_eq!(app.selection_stats_label_cached(&ctx, 8), "求和: 0.00002");
    }

    #[test]
    fn status_bar_left_click_copies_each_default_stat_and_shows_toast() {
        let _env = crate::test_env::TestEnv::new("status-bar-stat-left-click-copy");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        crate::clipboard::clear_test_clipboard();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.app.prefs.stat_mask = 0b00_1011;
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(20.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Number(30.0), formula: None });
        }
        app.sel = (0, 0);
        app.sel_end = (2, 0);

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));

        // Frame 0: render status bar and locate all three default stat pills.
        let out0 = run_status_bar_frame(&mut app, &ctx, screen, 1.0, Vec::new());
        let avg_rect = find_text_rect(&out0.shapes, "平均值: 20").expect("应渲染平均值项");
        let cnt_rect = find_text_rect(&out0.shapes, "计数: 3").expect("应渲染计数项");
        let sum_rect = find_text_rect(&out0.shapes, "求和: 60").expect("应渲染求和项");
        assert!(
            avg_rect.center().x < cnt_rect.center().x && cnt_rect.center().x < sum_rect.center().x,
            "状态栏三项从左到右应为 平均值 < 计数 < 求和: avg={avg_rect:?} cnt={cnt_rect:?} sum={sum_rect:?}"
        );
        assert!(
            find_text_rect(&out0.shapes, "复制成功").is_none(),
            "未点击前不应弹出复制成功气泡"
        );

        // Pre-populate stale internal cell clip & picture clip to verify stat copy replaces them.
        app.clip_copy(false, &ctx);
        let _ = run_status_bar_frame(&mut app, &ctx, screen, 1.5, Vec::new());
        assert!(app.clipboard.clip.is_some());
        app.clipboard.pic_clip_obj = Some(sheetcore::pic::Picture {
            name: "stale".into(),
            ..Default::default()
        });

        // Right-clicking a stat item opens the context menu and must NOT trigger left-click copy/toast.
        let right_click = vec![
            egui::Event::PointerMoved(sum_rect.center()),
            egui::Event::PointerButton {
                pos: sum_rect.center(),
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: sum_rect.center(),
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let out_rclick = run_status_bar_frame(&mut app, &ctx, screen, 1.8, right_click);
        assert!(copied_commands(&out_rclick).is_empty(), "右键状态栏统计项不应触发左键复制");
        assert!(find_text_rect(&out_rclick.shapes, "复制成功").is_none());
        // Dismiss context menu before testing left-click.
        let _ = run_status_bar_frame(
            &mut app,
            &ctx,
            screen,
            1.9,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );

        // 1) Left-click "求和: 60" -> copies "60", clears stale clips, shows "复制成功" above it.
        let out_sum = run_status_bar_frame(&mut app, &ctx, screen, 2.0, click_events(sum_rect.center()));
        assert_eq!(copied_commands(&out_sum), vec!["60".to_string()]);
        assert_eq!(crate::clipboard::read_text().as_deref(), Some("60"));
        assert!(app.clipboard.clip.is_none(), "复制统计值应清理旧的单元格选区剪贴板");
        assert!(app.clipboard.pic_clip_obj.is_none(), "复制统计值应清理旧的图片剪贴板");
        let toast_sum = find_text_rect(&out_sum.shapes, "复制成功")
            .expect("点击求和后应立即弹出「复制成功」气泡");
        assert!(
            toast_sum.bottom() < sum_rect.top(),
            "「复制成功」气泡应位于状态栏上方: toast={toast_sum:?} sum={sum_rect:?}"
        );
        assert!(
            (toast_sum.center().x - sum_rect.center().x).abs() < 24.0,
            "「复制成功」气泡应居中对齐被点击项: toast={toast_sum:?} sum={sum_rect:?}"
        );

        // Pasting into B1 immediately after clicking "求和: 60" pastes numeric 60, not stale cells/image.
        app.sel = (0, 1);
        app.sel_end = (0, 1);
        app.clip_paste(false, None);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(60.0));
        assert!(app.wb.sheet(0).pictures.is_empty());

        // Restore selection A1:A3 and verify toast fades out cleanly after 1.5s.
        app.sel = (0, 0);
        app.sel_end = (2, 0);
        let out_hold = run_status_bar_frame(&mut app, &ctx, screen, 3.0, Vec::new());
        assert!(find_text_rect(&out_hold.shapes, "复制成功").is_some());
        let out_done = run_status_bar_frame(&mut app, &ctx, screen, 3.6, Vec::new());
        assert!(
            find_text_rect(&out_done.shapes, "复制成功").is_none(),
            "超过 1.5s 后「复制成功」气泡应自动消失"
        );

        // 2) Left-click "计数: 3" -> copies "3" and anchors toast above "计数: 3".
        let cnt_rect2 = find_text_rect(&out_done.shapes, "计数: 3").expect("应渲染计数项");
        let out_cnt = run_status_bar_frame(&mut app, &ctx, screen, 4.0, click_events(cnt_rect2.center()));
        assert_eq!(copied_commands(&out_cnt), vec!["3".to_string()]);
        assert_eq!(crate::clipboard::read_text().as_deref(), Some("3"));
        let toast_cnt = find_text_rect(&out_cnt.shapes, "复制成功").expect("点击计数应弹出气泡");
        assert!((toast_cnt.center().x - cnt_rect2.center().x).abs() < 24.0);

        // 3) Left-click "平均值: 20" -> copies "20" and moves toast above "平均值: 20".
        let avg_rect2 = find_text_rect(&out_cnt.shapes, "平均值: 20").expect("应渲染平均值项");
        let out_avg = run_status_bar_frame(&mut app, &ctx, screen, 4.2, click_events(avg_rect2.center()));
        assert_eq!(copied_commands(&out_avg), vec!["20".to_string()]);
        assert_eq!(crate::clipboard::read_text().as_deref(), Some("20"));
        let toast_avg = find_text_rect(&out_avg.shapes, "复制成功").expect("点击平均值应弹出气泡");
        assert!((toast_avg.center().x - avg_rect2.center().x).abs() < 24.0);
    }

    #[test]
    fn status_bar_stat_copy_handles_all_six_items_narrow_window_and_calculating_state() {
        let _env = crate::test_env::TestEnv::new("status-bar-stat-edge-cases");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        crate::clipboard::clear_test_clipboard();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.app.prefs.stat_mask = 0b11_1111;
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(5.0), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(15.0), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("note".into()), formula: None });
        }
        app.sel = (0, 0);
        app.sel_end = (2, 0);

        let wide = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1400.0, 720.0));
        let out_wide = run_status_bar_frame(&mut app, &ctx, wide, 1.0, Vec::new());
        let min_rect = find_text_rect(&out_wide.shapes, "最小值: 5").expect("应渲染最小值");
        let max_rect = find_text_rect(&out_wide.shapes, "最大值: 15").expect("应渲染最大值");
        let num_rect = find_text_rect(&out_wide.shapes, "数值计数: 2").expect("应渲染数值计数");
        assert!(num_rect.center().x < min_rect.center().x && min_rect.center().x < max_rect.center().x);

        let out_max = run_status_bar_frame(&mut app, &ctx, wide, 1.5, click_events(max_rect.center()));
        assert_eq!(copied_commands(&out_max), vec!["15".to_string()]);

        // Narrow window should render cleanly without panic or overflow.
        let narrow = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(520.0, 480.0));
        let _ = run_status_bar_frame(&mut app, &ctx, narrow, 3.5, Vec::new());

        // Clicking while calculating (>4096 cells, async job pending) must not copy "计算中…".
        app.sel = (0, 0);
        app.sel_end = (12_000, 0);
        let out_calc = run_status_bar_frame(&mut app, &ctx, wide, 4.0, Vec::new());
        if let Some(calc_rect) = find_text_rect(&out_calc.shapes, "计算中…") {
            let out_click = run_status_bar_frame(&mut app, &ctx, wide, 4.05, click_events(calc_rect.center()));
            assert!(
                copied_commands(&out_click).is_empty(),
                "计算中占位文本不可被单击复制"
            );
        }
    }

    #[test]
    fn stat_number_sep_formats_chinese_units_and_thousands_cleanly() {
        let _env = crate::test_env::TestEnv::new("stat-number-sep-format");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);

        // 带中文单位分隔：每 4 位插入万/亿，小于 10000 不插单位，保留小数与负号
        assert_eq!(format_stat_display_value("0", StatNumberSep::ChineseUnit), "0");
        assert_eq!(format_stat_display_value("9999", StatNumberSep::ChineseUnit), "9999");
        assert_eq!(format_stat_display_value("10000", StatNumberSep::ChineseUnit), "1万0000");
        assert_eq!(format_stat_display_value("30429.64", StatNumberSep::ChineseUnit), "3万0429.64");
        assert_eq!(format_stat_display_value("-30429.64", StatNumberSep::ChineseUnit), "-3万0429.64");
        assert_eq!(
            format_stat_display_value("123456789", StatNumberSep::ChineseUnit),
            "1亿2345万6789"
        );
        assert_eq!(
            format_stat_display_value("100000000", StatNumberSep::ChineseUnit),
            "1亿0000万0000"
        );
        assert_eq!(
            format_stat_display_value("1234567890123.5", StatNumberSep::ChineseUnit),
            "1万2345亿6789万0123.5"
        );

        // 使用千位分隔符：每 3 位插入逗号
        assert_eq!(format_stat_display_value("999", StatNumberSep::Thousands), "999");
        assert_eq!(format_stat_display_value("1000", StatNumberSep::Thousands), "1,000");
        assert_eq!(format_stat_display_value("18937.3664", StatNumberSep::Thousands), "18,937.3664");
        assert_eq!(format_stat_display_value("-123456789.5", StatNumberSep::Thousands), "-123,456,789.5");
        assert_eq!(format_stat_display_value("NaN", StatNumberSep::Thousands), "NaN");

        // 互斥切换与取消勾选
        assert_eq!(StatNumberSep::None.toggle(StatNumberSep::ChineseUnit), StatNumberSep::ChineseUnit);
        assert_eq!(StatNumberSep::ChineseUnit.toggle(StatNumberSep::Thousands), StatNumberSep::Thousands);
        assert_eq!(StatNumberSep::Thousands.toggle(StatNumberSep::Thousands), StatNumberSep::None);

        // 展示值带分隔，但 copy_value 始终保持可计算纯数值
        let mut acc = StatsAcc::default();
        acc.add(Some(15000.32));
        acc.add(Some(15429.32));
        let zh_items = acc.items_with_sep(8, StatNumberSep::ChineseUnit);
        assert_eq!(zh_items[0].display_value, "3万0429.64");
        assert_eq!(zh_items[0].copy_value, "30429.64");
        let thou_items = acc.items_with_sep(8, StatNumberSep::Thousands);
        assert_eq!(thou_items[0].display_value, "30,429.64");
        assert_eq!(thou_items[0].copy_value, "30429.64");

        // 纯文本选区在统计菜单里显示 计数=5、其余数值统计为 0（对齐 WPS 截图）
        let mut text_acc = StatsAcc::default();
        for _ in 0..5 {
            text_acc.add(None);
        }
        assert_eq!(text_acc.popup_value(1, StatNumberSep::ChineseUnit), "0");
        assert_eq!(text_acc.popup_value(2, StatNumberSep::ChineseUnit), "5");
        assert_eq!(text_acc.popup_value(4, StatNumberSep::ChineseUnit), "0");
        assert_eq!(text_acc.popup_value(16, StatNumberSep::ChineseUnit), "0");
        assert_eq!(text_acc.popup_value(32, StatNumberSep::ChineseUnit), "0");
        assert_eq!(text_acc.popup_value(8, StatNumberSep::ChineseUnit), "0");
    }

    #[test]
    fn status_bar_ready_context_refreshes_selection_with_all_stats_disabled() {
        let _env = crate::test_env::TestEnv::new("status-ready-context-zero-mask");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.app.prefs.stat_mask = 8;
        app.app.prefs.stat_num_sep = 0;
        for (r, c, v) in [(0, 0, 1.0), (1, 0, 2.0), (0, 1, 10.0), (1, 1, 20.0)] {
            app.wb.sheet_mut(0).set(r, c, Cell { value: Value::Number(v), formula: None });
        }
        app.sel = (0, 0);
        app.sel_end = (1, 0);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
        let mut time = 1.0;
        let mut frame = |app: &mut SheetApp, events| {
            time += 0.1;
            run_status_bar_frame(app, &ctx, screen, time, events)
        };
        let initial = frame(&mut app, vec![]);
        assert!(find_text_rect(&initial.shapes, "求和: 3").is_some());
        let trigger = ctx.data(|d| d.get_temp::<egui::Rect>(stat_menu_trigger_rect_id())).unwrap();
        let _ = frame(&mut app, click_events(trigger.center()));
        let popup = frame(&mut app, vec![]);
        let sum = find_text_rect(&popup.shapes, "求和(S)").unwrap();
        let _ = frame(&mut app, click_events(sum.center()));
        assert_eq!(app.app.prefs.stat_mask, 0);
        let _ = frame(&mut app, vec![egui::Event::Key {
            key: egui::Key::Escape, physical_key: None, pressed: true, repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert!(!status_stats_popup_open(&ctx));

        app.sel = (0, 1);
        app.sel_end = (1, 1);
        let bar = frame(&mut app, vec![]);
        let pos = find_text_rect(&bar.shapes, "就绪").unwrap().center();
        let _ = frame(&mut app, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = frame(&mut app, vec![egui::Event::PointerButton {
                pos, button: egui::PointerButton::Secondary, pressed,
                modifiers: egui::Modifiers::NONE,
            }]);
        }
        let _ = frame(&mut app, vec![]);
        let out = frame(&mut app, vec![]);
        let sum = find_text_rect(&out.shapes, "求和(S)").expect("右键就绪应打开统计菜单");
        let value = find_text_rect(&out.shapes, "30").expect("菜单应显示新选区 B1:B2 的求和");
        assert!((sum.center().y - value.center().y).abs() < 5.0);
        assert!(find_text_rect(&out.shapes, "3").is_none());
        assert_eq!(app.app.prefs.stat_mask, 0, "查询所有统计值不能重新勾选统计项");
    }

    #[test]
    fn status_bar_wps_popup_toggles_stats_and_number_separators_with_live_values() {
        let _env = crate::test_env::TestEnv::new("status-bar-wps-popup");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        crate::clipboard::clear_test_clipboard();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.app.prefs.stat_mask = 0b00_1011;
        app.app.prefs.stat_num_sep = 0;
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(15000.32), formula: None });
            sh.set(1, 0, Cell { value: Value::Number(15429.32), formula: None });
        }
        app.sel = (0, 0);
        app.sel_end = (1, 0);

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
        let out0 = run_status_bar_frame(&mut app, &ctx, screen, 1.0, Vec::new());
        let avg_rect = find_text_rect(&out0.shapes, "平均值: 15214.82").expect("应渲染初始平均值");
        let trig_rect = ctx
            .data(|d| d.get_temp::<egui::Rect>(stat_menu_trigger_rect_id()))
            .expect("状态栏应渲染统计菜单图标按钮");
        assert!(
            trig_rect.right() <= avg_rect.left() + 1.0,
            "统计配置图标按钮应位于平均值左侧: trig={trig_rect:?} avg={avg_rect:?}"
        );
        assert!(!status_stats_popup_open(&ctx));

        // 1) 点击图标按钮弹出 WPS 风格实时统计面板（首个 Area sizing pass 后下一帧立即绘制）
        let _ = run_status_bar_frame(&mut app, &ctx, screen, 1.2, click_events(trig_rect.center()));
        assert!(status_stats_popup_open(&ctx), "点击状态栏统计图标按钮应打开浮动菜单");
        assert!(app.chrome.dialog_modal, "菜单打开时应屏蔽网格键盘穿透");
        let out_open = run_status_bar_frame(&mut app, &ctx, screen, 1.25, Vec::new());
        assert!(status_stats_popup_open(&ctx), "浮动菜单在次帧应保持打开");
        for lbl in [
            "平均值(A)",
            "计数(C)",
            "数值计数(O)",
            "最小值(I)",
            "最大值(M)",
            "求和(S)",
            "带中文单位分隔(H)",
            "使用千位分隔符(T)",
        ] {
            assert!(
                find_text_rect(&out_open.shapes, lbl).is_some(),
                "浮动菜单应显示「{lbl}」"
            );
        }
        // 验证实时数值列已显示（含未勾选的最小值/最大值/数值计数）
        assert!(find_text_rect(&out_open.shapes, "15000.32").is_some());
        assert!(find_text_rect(&out_open.shapes, "15429.32").is_some());
        assert!(find_text_rect(&out_open.shapes, "30429.64").is_some());

        // 2) 点击「带中文单位分隔(H)」：切换为中文单位分隔且保持面板打开
        let zh_rect = find_text_rect(&out_open.shapes, "带中文单位分隔(H)").unwrap();
        let _ = run_status_bar_frame(&mut app, &ctx, screen, 1.4, click_events(zh_rect.center()));
        assert_eq!(app.app.prefs.stat_num_sep, StatNumberSep::ChineseUnit as u8);
        assert!(status_stats_popup_open(&ctx), "点击分隔选项后菜单应保持开启便于连续调整");
        let out_zh = run_status_bar_frame(&mut app, &ctx, screen, 1.5, Vec::new());
        assert!(find_text_rect(&out_zh.shapes, "平均值: 1万5214.82").is_some());
        assert!(find_text_rect(&out_zh.shapes, "求和: 3万0429.64").is_some());

        // 3) 点击「使用千位分隔符(T)」：互斥切换到千位分隔符
        let thou_rect = find_text_rect(&out_zh.shapes, "使用千位分隔符(T)").unwrap();
        let _ = run_status_bar_frame(&mut app, &ctx, screen, 1.7, click_events(thou_rect.center()));
        assert_eq!(app.app.prefs.stat_num_sep, StatNumberSep::Thousands as u8);
        let out_thou = run_status_bar_frame(&mut app, &ctx, screen, 1.8, Vec::new());
        assert!(find_text_rect(&out_thou.shapes, "平均值: 15,214.82").is_some());
        assert!(find_text_rect(&out_thou.shapes, "求和: 30,429.64").is_some());

        // 4) 按助记符 H 切回中文单位分隔，点击「最大值(M)」开启最大值显示
        let out_h = run_status_bar_frame(
            &mut app,
            &ctx,
            screen,
            2.0,
            vec![
                egui::Event::Key {
                    key: egui::Key::H,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Text("h".into()),
            ],
        );
        assert_eq!(app.app.prefs.stat_num_sep, StatNumberSep::ChineseUnit as u8);
        let max_row = find_text_rect(&out_h.shapes, "最大值(M)").unwrap();
        let _ = run_status_bar_frame(&mut app, &ctx, screen, 2.1, click_events(max_row.center()));
        assert_ne!(app.app.prefs.stat_mask & 32, 0);

        // 5) 按 Escape 关闭弹窗
        let _ = run_status_bar_frame(
            &mut app,
            &ctx,
            screen,
            2.2,
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(!status_stats_popup_open(&ctx), "按 Esc 应关闭状态栏统计菜单");

        // 6) 在中文单位分隔显示状态下，左键单击「求和: 3万0429.64」仍复制纯净数值 "30429.64"
        let out_bar = run_status_bar_frame(&mut app, &ctx, screen, 2.3, Vec::new());
        assert!(find_text_rect(&out_bar.shapes, "最大值: 1万5429.32").is_some());
        let sum_zh = find_text_rect(&out_bar.shapes, "求和: 3万0429.64")
            .expect("状态栏应以中文单位分隔显示求和");
        let out_copy = run_status_bar_frame(&mut app, &ctx, screen, 2.4, click_events(sum_zh.center()));
        assert_eq!(copied_commands(&out_copy), vec!["30429.64".to_string()]);
        assert!(find_text_rect(&out_copy.shapes, "复制成功").is_some());
        app.sel = (0, 1);
        app.sel_end = (0, 1);
        app.clip_paste(false, None);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(30429.64));
    }

    use crate::test_env::FixtureSheets as _;

    #[test]
    fn merged_filter_stats_agree_across_background_cutoff() {
        use sheetcore::sort_filter::{CmpOp, Criterion, Filter};
        let env = crate::test_env::TestEnv::new("stats-merge-filter");
        env.sc("SC_AUTO_SHARE", "0");
        let _ = crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        for mode in ["merged", "plain", "unfiltered", "hidden"] {
            for split in [false, true] {
                let mut a = SheetApp::new_with_context(&ctx, None);
                a.app.autosave = false;
                a.doc.collab.auto_share = false;
                a.workspace.show_start = false;
                a.workspace.has_open_workbook = true;
                let t = |s: &str| Cell {
                    formula: None,
                    value: Value::text(s),
                };
                let n = |v| Cell {
                    formula: None,
                    value: Value::Number(v),
                };
                let s = a.wb.fixture_sheet_mut(0);
                s.set(0, 0, t("Tag"));
                s.set(0, 1, t("Amount"));
                s.set(1, 0, t("A"));
                s.set(1, 1, n(10.));
                s.set(2, 1, n(20.));
                if mode == "plain" {
                    s.set(2, 0, t("A"));
                } else {
                    s.merges.push((1, 0, 2, 0));
                }
                if mode == "hidden" {
                    s.set(3, 0, t("B"));
                    s.set(3, 1, n(999.));
                }
                if mode != "unfiltered" {
                    let mut filter = Filter::new(0, 0, if mode == "hidden" { 3 } else { 2 }, 1);
                    filter.criteria.insert(0, Criterion::new(CmpOp::Eq, "A"));
                    s.filter = Some(filter);
                }
                a.recalc_filter_hidden();
                assert!(!a.wb.sheet(0).hidden_rows.contains(&2));
                assert_eq!(a.wb.sheet(0).hidden_rows.contains(&3), mode == "hidden");
                a.sel = (1, 1);
                let mut baseline = String::new();
                for area in [2u32, 4096, 4097] {
                    if split && area > 2 {
                        a.sel_end = (2, 1);
                        // The rest is disjoint and empty, the two input amounts stay selected.
                        a.doc.view.extra_sel = vec![(6, 1, area + 3, 1)];
                        a.doc.view.bump_extra_sel_rev();
                    } else {
                        a.sel_end = (area, 1);
                    }
                    let mut label = a.selection_stats_label_cached(&ctx, 255);
                    assert_eq!(
                        super::is_calculating_stat_label(&label),
                        area > 4096,
                        "{mode}/{area}/{split}"
                    );
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                    while super::is_calculating_stat_label(&label) {
                        assert!(std::time::Instant::now() < deadline);
                        label = a.selection_stats_label_cached(&ctx, 255);
                        std::thread::yield_now();
                    }
                    let parts: Vec<_> = label.split("    ").collect();
                    for item in [
                        "平均值: 15",
                        "计数: 2",
                        "数值计数: 2",
                        "求和: 30",
                        "最小值: 10",
                        "最大值: 20",
                    ] {
                        assert!(parts.contains(&item), "{mode}/{area}/{split} {label}");
                    }
                    if area == 2 {
                        baseline = label.clone();
                    }
                    assert_eq!(label, baseline);
                }
            }
        }
    }
}
