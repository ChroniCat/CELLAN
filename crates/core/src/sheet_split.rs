//! 工作表拆分引擎：识别真实表头，按列内容 / 日期粒度 / 行数分组，再并行生成独立结果表。
//!
//! 分三步，全部可以放到后台线程：
//! 1. [`detect_layout`] / [`columns`]：只看表头附近的少量行，给界面提供表头行和列名；
//! 2. [`plan_split`]：一次并行扫描得到「组 → 源行」索引，不复制任何单元格；
//! 3. [`build_sheets`] / [`export_files`]：按 256 行存储页并行生成结果，直接安装整页。
//!
//! 结果是独立快照：公式默认转为当前结果，单元格图片固定到自己的图片编号，
//! 因此拆出来的表不依赖源表，也不会在源表变化后跟着变。
use crate::cell_images::{is_frozen_image_formula as is_image_formula, view_is_blank};
use crate::cf::{CfBlock, CfKind, Cfvo};
use crate::formula::{Node, RefExpr};
use crate::layout::{AxisStyles, StyleSpan};
use crate::merges::MergeRect;
use crate::model::{Cell, CellRef, DateSystem, Sheet, Value, Workbook};
use crate::sort_filter::{FxHashMap, data_pool, skip_super_header_rows};
use crate::store::{
    CellView, LoadedPage, LoadedPagesBuilder, LoadedStylePage, LoadedStylesBuilder, PAGE_ROWS,
};
use crate::structural::RowDeleteMap;
use crate::style::StyleTable;
use anyhow::{Result, bail, ensure};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// 一次分组最多允许的不同取值。再多基本是选错了列（流水号、身份证号），提前停下给出提示。
pub const MAX_GROUPS: usize = 20_000;
/// 拆进工作簿时的工作表上限。
pub const MAX_SHEETS: usize = 1_000;
/// 一次导出的文件上限。
pub const MAX_FILES: usize = 5_000;
/// 同时参与拆分的列数上限。
pub const MAX_KEYS: usize = 3;
/// 空白拆分值的组名。
pub const BLANK_LABEL: &str = "空白";

/// 表头通常在最前面；只看这么多行，打开弹窗时不会随表的大小变慢。
const HEADER_SCAN_ROWS: u32 = 50;
/// 并行扫描的块大小，是存储页的整数倍。
const SCAN_ROWS: u32 = PAGE_ROWS * 32;
/// 单个建表任务覆盖的结果行数，保证一个超大组也能用上多个核心。
const BUILD_ROWS: u32 = PAGE_ROWS * 8;
const NONE: u32 = u32::MAX;
/// 表尾只在数据区最后这么多行里找
const FOOTER_SCAN: u32 = 64;

/// 后台任务的进度与取消开关，界面线程和工作线程共享。
#[derive(Debug, Default)]
pub struct SplitControl {
    done: AtomicUsize,
    total: AtomicUsize,
    cancelled: AtomicBool,
}

impl SplitControl {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
    /// (已完成, 总数)；总数为 0 表示还在准备。
    pub fn progress(&self) -> (usize, usize) {
        (self.done.load(Ordering::Relaxed), self.total.load(Ordering::Relaxed))
    }
    fn begin(&self, total: usize) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }
    fn step(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }
    fn check(&self) -> Result<()> {
        ensure!(!self.is_cancelled(), "已取消拆分");
        Ok(())
    }
}

/// 数据表在工作表里的位置（0 基，闭区间）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SplitLayout {
    /// 最靠近数据的那一行表头；`None` 表示没有表头。
    pub header: Option<u32>,
    pub cols: (u32, u32),
    /// 第一个有内容的行，最后一个数据行。
    pub rows: (u32, u32),
}

impl SplitLayout {
    /// 用户手动改了表头行。
    pub fn with_header(self, header: Option<u32>) -> Self {
        Self { header, ..self }
    }
    pub fn first_data_row(&self) -> u32 {
        self.header.map_or(self.rows.0, |h| h.saturating_add(1))
    }
}

/// 弹窗里的一列：标题可能为空，由界面补成「C 列」。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitColumn {
    pub col: u32,
    pub title: String,
    /// 数据主要是日期，可以按年、季、月、日拆。
    pub date: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DatePart {
    #[default]
    Value,
    Year,
    Quarter,
    Month,
    Day,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SplitKey {
    pub col: u32,
    pub part: DatePart,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BlankKeys {
    /// 放进「空白」表
    #[default]
    Separate,
    /// 沿用上一行的值（没有合并、只填了第一行的分组列）
    FillDown,
    /// 不输出
    Skip,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SplitBy {
    Columns(Vec<SplitKey>),
    /// 每份多少行数据
    Rows(u32),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SplitRequest {
    pub layout: SplitLayout,
    pub by: SplitBy,
    pub blanks: BlankKeys,
    /// 跳过「合计 / 小计」行，避免它们单独成表或混进某一组
    pub skip_totals: bool,
    pub visible_only: bool,
    /// 表头上方的标题、单位、日期等也带进每张结果表
    pub keep_titles: bool,
    /// 只引用本行的公式（如 `=B2*C2`）保留为公式，其余仍转为结果
    pub keep_formulas: bool,
    /// 表尾（末尾的合计行和下方的制表、审核等落款）带进每张结果表，合计按本组重算
    pub keep_footer: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitGroup {
    pub label: String,
    // Most groups need no key allocation beyond their displayed label.
    distinct_key: Option<Box<str>>,
    start: usize,
    len: usize,
}

impl SplitGroup {
    /// Stable across filtering and sorting. Joined captions alone cannot
    /// distinguish an absent value from the literal label for a blank.
    pub fn selection_key(&self) -> &str {
        self.distinct_key.as_deref().unwrap_or(&self.label)
    }

    pub fn rows(&self) -> usize {
        self.len
    }
}

/// 分组结果。只有行号索引，百万行也只占几 MB。
#[derive(Clone, Debug)]
pub struct SplitPlan {
    pub request: SplitRequest,
    pub groups: Vec<SplitGroup>,
    // One compact witness per affected group. Position only, no copies of formula strings.
    snapshot_examples: Vec<(Option<usize>, CellRef, Option<u32>)>,
    /// 参与分组的数据行数
    pub data_rows: usize,
    pub skipped_totals: usize,
    pub skipped_blank: usize,
    pub skipped_hidden: usize,
    /// 识别到的表尾里有内容的行数，没带进结果时也计入
    pub footer_rows: usize,
    // PartBuilder can run without an ambient workbook, including on a worker.
    date_system: DateSystem,
    rows: Vec<u32>,
    /// 每张结果表顶部都要保留的源行（闭区间）
    kept: Option<(u32, u32)>,
    /// 每张结果表末尾都要带上的表尾
    footer: Option<Footer>,
}

/// 数据下方的表尾：最后的合计行，以及其下的落款行。
#[derive(Clone, Debug)]
struct Footer {
    rows: (u32, u32),
    /// 其中的合计行。手填的合计数改为本组求和
    totals: Vec<u32>,
}

impl SplitPlan {
    pub fn snapshot_example(
        &self, sh: &Sheet, selected: &HashSet<String>,
    ) -> Option<crate::formula::SnapshotExample> {
        let &(_, at, missing) = self.snapshot_examples.iter().find(|(group, _, _)|
            group.is_none_or(|g| selected.contains(self.groups[g].selection_key()))
        )?;
        let view = sh.get_view(at.row, at.col)?;
        let f = view.formula_cow()?;
        Some(crate::formula::SnapshotExample::row(sh, at, &f, missing))
    }

    pub fn group_rows(&self, group: usize) -> &[u32] {
        let g = &self.groups[group];
        &self.rows[g.start..g.start + g.len]
    }
    fn kept_len(&self) -> u32 {
        self.kept.map_or(0, |(a, b)| b - a + 1)
    }
    fn footer_len(&self) -> u32 {
        self.footer.as_ref().map_or(0, |f| f.rows.1 - f.rows.0 + 1)
    }
    /// 结果表末尾带着表尾。
    pub fn carries_footer(&self) -> bool {
        self.footer.is_some()
    }
}

/// 一张要生成的结果表。
#[derive(Clone, Debug)]
pub struct SplitPart {
    pub group: usize,
    pub sheet_name: String,
}

// ---------------------------------------------------------------------------
// 表头识别
// ---------------------------------------------------------------------------

/// 识别活动单元格所在数据表的位置。
///
/// 依次采用：智能表格自己的标题行、已有筛选的标题行、前几十行里第一行「像表头」的行。
/// 空行、整行大标题、「单位：… 日期：…」这类信息行和多级表头的上层都会跳过。
pub fn detect_layout(sh: &Sheet, active: (u32, u32)) -> Option<SplitLayout> {
    let (r1, c1, r2, c2) = sh.used_bounds()?;
    if let Some(t) = sh.tables.iter().find(|t| {
        let (a, b, c, d) = t.range;
        t.header_row && (a..=c).contains(&active.0) && (b..=d).contains(&active.1)
    }) {
        let (top, left, bottom, right) = t.range;
        return Some(SplitLayout {
            header: Some(top),
            cols: (left, right),
            rows: (r1.min(top), bottom.saturating_sub(u32::from(t.totals_row)).max(top)),
        });
    }
    let layout = SplitLayout { header: Some(r1), cols: (c1, c2), rows: (r1, r2) };
    if let Some(f) = &sh.filter
        && f.range.0 >= r1
        && f.range.0 < r2
    {
        return Some(layout.with_header(Some(f.range.0)));
    }
    Some(layout.with_header(Some(guess_header(sh, (r1, c1, r2, c2)))))
}

fn guess_header(sh: &Sheet, (r1, c1, r2, c2): (u32, u32, u32, u32)) -> u32 {
    let end = r2.min(r1.saturating_add(HEADER_SCAN_ROWS - 1));
    // 每行有多少列「有标题」：竖向合并的表头在它覆盖的每一行都算数。
    let mut slots = vec![0usize; (end - r1 + 1) as usize];
    let mut labelled = vec![false; slots.len()];
    for (p, view) in sh.iter_rect_views((r1, c1, end, c2)) {
        if view_is_blank(&view) {
            continue;
        }
        let i = (p.row - r1) as usize;
        slots[i] += 1;
        labelled[i] |= view.as_str().is_some_and(|s| s.contains(['：', ':']));
    }
    for (mr1, mc1, mr2, _) in sh.merges.overlapping_rect(r1, c1, end, c2) {
        if mr2 > mr1 && sh.get_view(mr1, mc1).is_some_and(|v| !view_is_blank(&v)) {
            for r in (mr1 + 1).max(r1)..=mr2.min(end) {
                slots[(r - r1) as usize] += 1;
            }
        }
    }
    let most = slots.iter().copied().max().unwrap_or(0);
    let first = if most < 2 {
        slots.iter().position(|&n| n > 0)
    } else {
        // 列标题偶尔会空几格，所以一半以上就认；「单位：」「日期：」信息行要更满才算。
        slots.iter().zip(&labelled).position(|(&n, &labelled)| {
            n >= 2 && if labelled { n * 10 >= most * 7 } else { n * 2 >= most }
        })
    };
    let row = r1 + first.unwrap_or(0) as u32;
    if row < r2 {
        skip_super_header_rows(sh, row, c1, r2, c2, row.saturating_add(8).min(r2 - 1), None)
    } else {
        row
    }
}

/// 多级表头的最上一行。没有上层表头时就是 `header` 自己。
pub(crate) fn header_top(sh: &Sheet, layout: &SplitLayout, header: u32) -> u32 {
    let (c1, c2) = layout.cols;
    let mut top = header;
    while top > layout.rows.0 {
        let above = top - 1;
        let titled = sh
            .iter_rect_views((above, c1, above, c2))
            .filter(|(_, v)| !view_is_blank(v))
            .count();
        let grouped = sh.merges.overlapping_rect(above, c1, above, c2).iter().any(
            |&(_, mc1, mr2, mc2)| mr2 >= top || (mc2 > mc1 && titled >= 2),
        );
        if titled < 2 || !grouped {
            break;
        }
        top = above;
    }
    top
}

/// 表头上方有多少行标题类内容会随 `keep_titles` 一起带走。
pub fn title_rows(sh: &Sheet, layout: &SplitLayout) -> u32 {
    let Some(header) = layout.header else { return 0 };
    let top = header_top(sh, layout, header);
    first_content_row(sh, layout, top).map_or(0, |r| top - r)
}

fn first_content_row(sh: &Sheet, layout: &SplitLayout, before: u32) -> Option<u32> {
    if before <= layout.rows.0 {
        return None;
    }
    let (c1, c2) = layout.cols;
    sh.iter_rect_views((layout.rows.0, c1, before - 1, c2))
        .find(|(_, v)| !view_is_blank(v))
        .map(|(p, _)| p.row)
}

pub(crate) fn column_title(
    sh: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    levels: &[u32],
    col: u32,
) -> String {
    let mut title = String::new();
    let mut last = None;
    for &row in levels {
        let (r, c) = sh.merges.at(row, col).map_or((row, col), |m| (m.0, m.1));
        if last == Some((r, c)) {
            continue;
        }
        last = Some((r, c));
        let text = crate::style::format_cell_display(sh, styles, sys, r, c);
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            if !title.is_empty() {
                title.push_str(" / ");
            }
            title.push_str(&text);
        }
    }
    title
}

/// 列名与类型。多级表头写成「考勤 / 出勤」；完全空白的列不列出。
pub fn columns(
    sh: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    layout: &SplitLayout,
) -> Vec<SplitColumn> {
    let (c1, c2) = layout.cols;
    let first = layout.first_data_row();
    let levels = layout
        .header
        .map(|h| header_top(sh, layout, h)..=h)
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let mut out = Vec::new();
    for col in c1..=c2 {
        let title = column_title(sh, styles, sys, &levels, col);
        let dates = KeyDict::new(DatePart::Day, styles, sys);
        let (mut seen, mut dated) = (0usize, 0usize);
        for (p, view) in sh.iter_rect_views((first, col, layout.rows.1, col)) {
            if view_is_blank(&view) {
                continue;
            }
            seen += 1;
            dated += usize::from(dates.date_of(&view, sh.style_of(p.row, col), false).is_some());
            if seen == 20 {
                break;
            }
        }
        if seen > 0 || !title.is_empty() {
            out.push(SplitColumn { col, title, date: dated > 0 && dated * 2 >= seen });
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 分组
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct KeyLabel {
    text: String,
    /// 日期粒度按时间排；其他值为 0，保持首次出现的顺序
    order: i64,
}

/// 把单元格归到「显示文字」的字典。文本与数字各有一层缓存，重复值不再格式化。
struct KeyDict<'a> {
    part: DatePart,
    styles: &'a StyleTable,
    sys: DateSystem,
    year: i32,
    texts: FxHashMap<&'a str, u32>,
    numbers: FxHashMap<(u64, u16), u32>,
    ids: FxHashMap<KeyLabel, u32>,
    labels: Vec<KeyLabel>,
}

impl<'a> KeyDict<'a> {
    fn new(part: DatePart, styles: &'a StyleTable, sys: DateSystem) -> Self {
        Self {
            part,
            styles,
            sys,
            year: 1900,
            texts: Default::default(),
            numbers: Default::default(),
            ids: Default::default(),
            labels: Vec::new(),
        }
    }

    fn intern(&mut self, label: KeyLabel) -> u32 {
        if let Some(&id) = self.ids.get(&label) {
            return id;
        }
        let id = self.labels.len() as u32;
        self.labels.push(label.clone());
        self.ids.insert(label, id);
        id
    }

    fn id(&mut self, view: &CellView<'a>, style: impl FnOnce() -> u16) -> u32 {
        if let Some(raw) = view.as_str() {
            let text = raw.trim();
            if text.is_empty() {
                return NONE;
            }
            if let Some(&id) = self.texts.get(text) {
                return id;
            }
            let label = self.label(view, 0);
            let id = self.intern(label);
            self.texts.insert(text, id);
            return id;
        }
        if view.value_is_empty() {
            return NONE;
        }
        let style = style();
        if let Some(n) = view.as_f64() {
            let key = (n.to_bits(), style);
            if let Some(&id) = self.numbers.get(&key) {
                return id;
            }
            let label = self.label(view, style);
            let id = self.intern(label);
            self.numbers.insert(key, id);
            return id;
        }
        let label = self.label(view, style);
        self.intern(label)
    }

    fn label(&self, view: &CellView<'_>, style: u16) -> KeyLabel {
        if self.part != DatePart::Value {
            if let Some((y, m, d)) = self.date_of(view, style, true) {
                let (text, order) = match self.part {
                    DatePart::Year => (format!("{y}年"), (y, 0, 0)),
                    DatePart::Quarter => {
                        let q = (m.max(1) - 1) / 3 + 1;
                        (format!("{y}年{q}季度"), (y, q, 0))
                    }
                    DatePart::Month => (format!("{y}年{m:02}月"), (y, m, 0)),
                    _ => (format!("{y}-{m:02}-{d:02}"), (y, m, d)),
                };
                let order = i64::from(order.0) * 10_000 + i64::from(order.1 * 100 + order.2);
                return KeyLabel { text, order };
            }
            return KeyLabel { text: self.display(view, style), order: i64::MAX };
        }
        KeyLabel { text: self.display(view, style), order: 0 }
    }

    fn display(&self, view: &CellView<'_>, style: u16) -> String {
        match view.as_str() {
            Some(s) => s.trim().to_owned(),
            None => crate::style::format_cell_value_display(
                view.value().as_ref(),
                style,
                self.styles,
                self.sys,
            )
            .trim()
            .to_owned(),
        }
    }

    /// 日期单元格、可识别的日期文字，以及 `20240105` / `202401` 这种纯数字日期。
    fn date_of(
        &self,
        view: &CellView<'_>,
        style: u16,
        compact: bool,
    ) -> Option<(i32, u32, u32)> {
        if let Some(n) = view.as_f64() {
            if crate::style::is_calendar_format(&self.styles.get(style).format) {
                return crate::formula::serial_to_date_in(self.sys, n);
            }
            return (compact && n.fract() == 0.0 && n > 0.0 && n < 1e8)
                .then(|| compact_date(n as u32))
                .flatten();
        }
        let text = view.as_str()?.trim();
        if !(4..=32).contains(&text.len()) || !text.bytes().any(|b| b.is_ascii_digit()) {
            return None;
        }
        if text.bytes().all(|b| b.is_ascii_digit()) {
            return compact.then(|| text.parse().ok().and_then(compact_date)).flatten();
        }
        let parsed = crate::input_parse::parse_cell_input_with_year(text, "", self.sys, self.year);
        match (parsed.value, parsed.auto_format) {
            (Value::Number(n), Some(f)) if crate::style::is_calendar_format(&f) => {
                crate::formula::serial_to_date_in(self.sys, n)
            }
            _ => None,
        }
    }
}

fn compact_date(n: u32) -> Option<(i32, u32, u32)> {
    let (y, m, d) = if n >= 1_000_000 {
        (n / 10_000, n / 100 % 100, n % 100)
    } else {
        (n / 100, n % 100, 1)
    };
    ((1900..=2200).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d))
        .then_some((y as i32, m, d))
}

/// 「合计」「本月小计」「华东 汇总」一类的行标签。
fn is_total_label(text: &str) -> bool {
    let text = text.trim().trim_end_matches(['：', ':']).trim_end();
    if text.len() > 96 || !text.ends_with(['计', '总', 'l', 'L']) {
        return false;
    }
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let lower = compact.to_ascii_lowercase();
    ["合计", "总计", "小计", "共计", "累计", "汇总"].iter().any(|s| compact.ends_with(s))
        || matches!(lower.as_str(), "total" | "subtotal" | "grandtotal" | "sub-total")
        || text.to_ascii_lowercase().ends_with(" total")
}

/// 合计行里除标签外只有数字、空白或占位横线。
fn fits_total_row(view: &CellView<'_>) -> bool {
    view.as_str().is_none_or(|s| {
        let s = s.trim();
        s.is_empty() || matches!(s, "-" | "—" | "--" | "/" | "——") || s.parse::<f64>().is_ok()
    })
}

/// 没写「合计」二字的汇总行：第一格就是对上方同一列求和、计数之类的公式。
/// 只读本行的 `=SUM(B5:D5)` 和含本行的累计 `=SUM($E$4:E9)` 不算。
fn is_column_total(view: &CellView<'_>, row: u32) -> bool {
    let Some(f) = view.formula_cow() else { return false };
    let Ok(Node::Func(name, args)) = crate::formula::parse(f.trim_start_matches('=')) else {
        return false;
    };
    matches!(
        name.as_str(),
        "SUM" | "SUBTOTAL" | "AGGREGATE" | "AVERAGE" | "COUNT" | "COUNTA" | "MAX" | "MIN"
    ) && args.iter().any(|a| {
        matches!(a, Node::Range(top, end)
            if top.book.is_none() && top.sheet.is_none() && top.col == end.col
                && end.row > top.row && end.row < i64::from(row))
    })
}

/// 「本月小计」「Subtotal」：分组内的小计，不算表尾。
fn is_subtotal_label(text: &str) -> bool {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    compact.trim_end_matches(['：', ':']).ends_with("小计")
        || compact.to_ascii_lowercase().starts_with("sub")
}

/// 数据区末尾一行的类别。
#[derive(Clone, Copy, PartialEq, Eq)]
enum TailKind {
    Data,
    Total,
    Subtotal,
    /// 「制表人：张三」「备注：」，只会是落款。
    Note,
    /// 「会计」「审核」开头但没有冒号，或带冒号的普通文字，也可能是部门、岗位或摘要。
    NoteOrData,
}

/// 签字栏的用词。后四个同时是岗位名，「会计 | 丙 | 99」可以是一条明细。
const SIGN_WORDS: [&str; 13] = [
    "制表", "审核", "复核", "审批", "经办", "记账", "签字", "签名", "盖章", "负责人", "主管", "会计",
    "出纳",
];
const POST_WORDS: usize = 9;

fn starts_with_sign_word(text: &str) -> bool {
    SIGN_WORDS.iter().any(|w| text.starts_with(w))
}

/// 「会计部」「审核组」「出纳员」：以签字用词开头的部门或岗位。
fn names_a_unit_or_post(text: &str) -> bool {
    text.ends_with(['部', '科', '室', '组', '处', '股', '岗', '课', '司', '员', '师'])
        || text.ends_with("中心")
        || SIGN_WORDS[POST_WORDS..].contains(&text)
}

/// 合计行下方的落款：「制表人：张三」「审核」「备注：」之类。
fn note_kind(text: &str) -> Option<TailKind> {
    let text = text.trim();
    if text.len() > 300 {
        return None;
    }
    let Some((before, after)) = text.split_once(['：', ':']) else {
        return starts_with_sign_word(text).then_some(TailKind::NoteOrData);
    };
    let label = before.trim();
    let certain = after.trim().is_empty()
        || ["备注", "说明", "附注", "注意"].iter().any(|w| label.starts_with(w))
        || label == "注"
        || (starts_with_sign_word(label) && !names_a_unit_or_post(label))
        || SIGN_WORDS[POST_WORDS..].contains(&label);
    Some(if certain { TailKind::Note } else { TailKind::NoteOrData })
}

struct TailRow {
    row: u32,
    kind: TailKind,
    /// 列号和文字，数字没有文字。
    cells: Vec<(u32, Option<String>)>,
}

/// 像落款的行里，填法和上方明细一样的仍是明细：金额列有数，或者文字表每列都填了。
fn settle_notes(rows: &mut [TailRow]) {
    // 每列在明细行里填了几次、其中几次是数字。
    let mut columns: FxHashMap<u32, (usize, usize)> = FxHashMap::default();
    let mut count = 0;
    for row in rows.iter().filter(|r| r.kind == TailKind::Data) {
        count += 1;
        for (col, text) in &row.cells {
            let seen = columns.entry(*col).or_default();
            seen.0 += 1;
            seen.1 += usize::from(text.is_none());
        }
    }
    if count == 0 {
        return;
    }
    let amounts = |col: &u32| columns.get(col).is_some_and(|(_, numbers)| numbers * 2 > count);
    let usual: Vec<u32> = columns.iter().filter(|(_, (n, _))| n * 2 > count).map(|(c, _)| *c).collect();
    let has_amounts = usual.iter().any(&amounts);
    for row in rows.iter_mut().filter(|r| r.kind == TailKind::NoteOrData) {
        let label = row.cells[0].1.as_deref().unwrap_or("");
        let has_amount = row.cells.windows(2).any(|pair| {
            // 「日期 | 46022」是落款日期，不是金额。
            let tag = pair[0].1.as_deref().unwrap_or("");
            pair[1].1.is_none()
                && amounts(&pair[1].0)
                && !tag.ends_with(['：', ':'])
                && !["日期", "时间", "电话", "手机", "账号", "编号"].iter().any(|w| tag.ends_with(w))
        });
        let complete = usual.len() > 1 && usual.iter().all(|c| row.cells.iter().any(|(at, _)| at == c));
        let plain = row.cells[1..].iter().all(|(_, text)| {
            text.as_deref().is_none_or(|t| !t.contains(['：', ':']) && !starts_with_sign_word(t))
        });
        let unit = names_a_unit_or_post(label);
        let fits = !has_amounts && plain && (unit || !starts_with_sign_word(label));
        if has_amount || (complete && (fits || (unit && !SIGN_WORDS.contains(&label)))) {
            row.kind = TailKind::Data;
        }
    }
}

/// 只看数据区最后几十行：从最后一个合计行起，连同下方的落款行算作表尾。
/// 小计行和普通记录会让识别停下，碰巧叫「合计」的普通记录也不会被当成表尾。
/// 合计下方又补了明细时，表尾只剩最末的落款行。
fn find_footer(sh: &Sheet, layout: &SplitLayout) -> Option<Footer> {
    let (first, last) = (layout.first_data_row(), layout.rows.1);
    if first >= last {
        return None;
    }
    let (c1, c2) = layout.cols;
    let lo = last.saturating_sub(FOOTER_SCAN - 1).max(first);
    let mut rows: Vec<TailRow> = Vec::new();
    // 尾部可能全是「审核组」一类的部门。保留首行作明细样本，扫描仍有上限。
    let sample = (first < lo).then_some((first, c1, first, c2));
    let ranges = sample.into_iter().chain([(lo, c1, last, c2)]);
    for (p, view) in ranges.flat_map(|rect| sh.iter_rect_views(rect)) {
        if view_is_blank(&view) {
            continue;
        }
        let text = view.as_str().map(str::trim).filter(|t| t.parse::<f64>().is_err()).map(str::to_owned);
        match rows.last_mut() {
            Some(row) if row.row == p.row => {
                if matches!(row.kind, TailKind::Total | TailKind::Subtotal) && !fits_total_row(&view) {
                    row.kind = TailKind::Data;
                }
                row.cells.push((p.col, text));
            }
            _ => {
                let kind = match view.as_str() {
                    // 第一行必是明细。
                    _ if p.row == first => TailKind::Data,
                    Some(t) if is_total_label(t) && is_subtotal_label(t) => TailKind::Subtotal,
                    Some(t) if is_total_label(t) => TailKind::Total,
                    Some(t) => note_kind(t).unwrap_or(TailKind::Data),
                    None if is_column_total(&view, p.row) => TailKind::Total,
                    None => TailKind::Data,
                };
                rows.push(TailRow { row: p.row, kind, cells: vec![(p.col, text)] });
            }
        }
    }
    settle_notes(&mut rows);
    let mut totals = Vec::new();
    let mut signed_from = None;
    let mut below_data = false;
    for row in rows.iter().rev() {
        match row.kind {
            TailKind::Note | TailKind::NoteOrData if totals.is_empty() => signed_from = Some(row.row),
            TailKind::Note | TailKind::NoteOrData => {}
            TailKind::Total => totals.push(row.row),
            TailKind::Data | TailKind::Subtotal => {
                below_data = row.kind == TailKind::Data;
                break;
            }
        }
    }
    totals.reverse();
    let from = match totals.first() {
        Some(&row) => row,
        None => signed_from.filter(|_| below_data && rows.iter().any(|r| r.kind == TailKind::Total))?,
    };
    Some(Footer { rows: (from, last), totals })
}

/// 表尾所在的源行（闭区间），供界面提示。
pub fn detect_footer(sh: &Sheet, layout: &SplitLayout) -> Option<(u32, u32)> {
    find_footer(sh, layout).map(|f| f.rows)
}

fn copied_columns(src: &Sheet, cols: (u32, u32)) -> (u32, u32) {
    if src.used_bounds().is_none_or(|(_, a, _, b)| cols.0 <= a && b <= cols.1) {
        (0, crate::sync::MAX_COLS - 1)
    } else {
        cols
    }
}

#[derive(Default)]
struct SharedProjectionCache(FxHashMap<(usize, i32, i64), Result<(), Option<u32>>>);

impl SharedProjectionCache {
    fn check(
        &mut self, columns: crate::formula::ProjectedColumns<'_>,
        template: &crate::refs::SharedFormulaTemplate, dr: i32, dc: i32, row: u32,
    ) -> Result<(), Option<u32>> {
        let key = (std::ptr::from_ref(template) as usize, dc, i64::from(row) - i64::from(dr));
        if let Some(&result) = self.0.get(&key) {
            return result;
        }
        let result = columns.check(&template.render_cow(i64::from(dr), i64::from(dc)), row);
        if self.0.len() < 4096 {
            self.0.insert(key, result);
        }
        result
    }
}

struct ScanChunk {
    rows: Vec<u32>,
    totals: usize,
    hidden: usize,
    keys: Vec<(Vec<u32>, Vec<KeyLabel>)>,
    overflow: bool,
}

fn scan_chunk(
    sh: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    req: &SplitRequest,
    keys: &[SplitKey],
    (lo, hi): (u32, u32),
) -> ScanChunk {
    let (c1, c2) = req.layout.cols;
    let mut out =
        ScanChunk { rows: Vec::new(), totals: 0, hidden: 0, keys: Vec::new(), overflow: false };
    let (mut row, mut filled, mut total) = (NONE, false, false);
    let mut close = |row: u32, filled: bool, total: bool| {
        if !filled {
            return;
        }
        if req.visible_only && (sh.hidden_rows.contains(&row) || sh.hidden_rows_user.contains(&row))
        {
            out.hidden += 1;
        } else if total {
            out.totals += 1;
        } else {
            out.rows.push(row);
        }
    };
    for (p, view) in sh.iter_rect_views((lo, c1, hi, c2)) {
        if p.row != row {
            close(row, filled, total);
            (row, filled, total) = (p.row, false, false);
        } else if filled && !total {
            continue;
        }
        if view_is_blank(&view) {
            continue;
        }
        if !filled {
            filled = true;
            total = req.skip_totals && view.as_str().is_some_and(is_total_label);
        } else if !fits_total_row(&view) {
            total = false;
        }
    }
    close(row, filled, total);

    for key in keys {
        let mut dict = KeyDict::new(key.part, styles, sys);
        let mut ids = vec![NONE; out.rows.len()];
        let mut i = 0usize;
        for (p, view) in sh.iter_rect_views((lo, key.col, hi, key.col)) {
            while i < out.rows.len() && out.rows[i] < p.row {
                i += 1;
            }
            if i == out.rows.len() {
                break;
            }
            if out.rows[i] == p.row {
                ids[i] = dict.id(&view, || sh.style_of(p.row, key.col));
                if dict.labels.len() > MAX_GROUPS {
                    out.overflow = true;
                    return out;
                }
            }
        }
        out.keys.push((ids, dict.labels));
    }
    out
}

/// 用数据线程池执行 `n` 个相互独立的任务，按任务序号返回结果。
fn parallel_map<T: Send>(
    n: usize,
    ctl: &SplitControl,
    f: impl Fn(usize) -> T + Sync,
) -> Result<Vec<T>> {
    let slots: Vec<Mutex<Option<T>>> = (0..n).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    data_pool::run_parallel(data_pool::max_workers().min(n), |_| {
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= n || ctl.is_cancelled() {
                break;
            }
            let value = f(i);
            *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
        }
    });
    ctl.check()?;
    Ok(slots
        .into_iter()
        .filter_map(|s| s.into_inner().unwrap_or_else(|e| e.into_inner()))
        .collect())
}

/// 扫描数据并得到分组索引。调用方应先对快照完成待处理的重算。
pub fn plan_split(
    sh: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    req: &SplitRequest,
    ctl: &SplitControl,
) -> Result<SplitPlan> {
    let layout = &req.layout;
    let keys: &[SplitKey] = match &req.by {
        SplitBy::Columns(keys) => {
            ensure!(!keys.is_empty(), "请选择拆分列");
            ensure!(keys.len() <= MAX_KEYS, "最多同时按 {MAX_KEYS} 列拆分");
            ensure!(
                keys.iter().all(|k| (layout.cols.0..=layout.cols.1).contains(&k.col)),
                "拆分列超出数据表"
            );
            keys
        }
        SplitBy::Rows(n) => {
            ensure!(*n > 0, "每份行数至少为 1");
            &[]
        }
    };
    let found = (req.skip_totals || req.keep_footer).then(|| find_footer(sh, layout)).flatten();
    let footer_rows = found.as_ref().map_or(0, |f| {
        let mut rows: Vec<u32> = sh
            .iter_rect_views((f.rows.0, layout.cols.0, f.rows.1, layout.cols.1))
            .filter(|(_, v)| !view_is_blank(v))
            .map(|(p, _)| p.row)
            .collect();
        rows.dedup();
        rows.len()
    });
    let (first, last) =
        (layout.first_data_row(), found.as_ref().map_or(layout.rows.1, |f| f.rows.0 - 1));
    ensure!(first <= last, "表头下方没有数据，请检查表头行");

    // 块边界对齐存储页，避免两个线程重复展开同一页。
    let mut bounds = Vec::new();
    let mut lo = first;
    loop {
        let hi = (lo / SCAN_ROWS).saturating_add(1).saturating_mul(SCAN_ROWS).saturating_sub(1);
        bounds.push((lo, hi.min(last)));
        if hi >= last {
            break;
        }
        lo = hi + 1;
    }
    let chunks = parallel_map(bounds.len(), ctl, |i| {
        scan_chunk(sh, styles, sys, req, keys, bounds[i])
    })?;
    let too_many = || {
        format!("按所选列分组会超过 {MAX_GROUPS} 组的上限，请换一列分组更少的列，或先筛选数据")
    };
    ensure!(!chunks.iter().any(|c| c.overflow), too_many());

    let mut rows = Vec::with_capacity(chunks.iter().map(|c| c.rows.len()).sum());
    let (mut totals, mut hidden) = (0usize, 0usize);
    let mut columns: Vec<(Vec<u32>, KeyDict<'_>)> = keys
        .iter()
        .map(|k| (Vec::with_capacity(rows.capacity()), KeyDict::new(k.part, styles, sys)))
        .collect();
    for chunk in chunks {
        rows.extend_from_slice(&chunk.rows);
        totals += chunk.totals;
        hidden += chunk.hidden;
        for ((ids, dict), (local, labels)) in columns.iter_mut().zip(chunk.keys) {
            let map: Vec<u32> = labels.into_iter().map(|l| dict.intern(l)).collect();
            ids.extend(local.into_iter().map(|i| map.get(i as usize).copied().unwrap_or(NONE)));
            ensure!(dict.labels.len() <= MAX_GROUPS, too_many());
        }
    }
    ensure!(!rows.is_empty(), "没有可拆分的数据行");

    for ((ids, dict), key) in columns.iter_mut().zip(keys) {
        // 合并单元格只有左上角有值，整块都属于同一组。
        for (mr1, mc1, mr2, _) in sh.merges.overlapping_rect(first, key.col, last, key.col) {
            if mr1 < first || (mr1 == mr2 && mc1 == key.col) {
                continue;
            }
            let Some(view) = sh.get_view(mr1, mc1) else { continue };
            let id = dict.id(&view, || sh.style_of(mr1, mc1));
            let from = rows.partition_point(|&r| r < mr1);
            let to = rows.partition_point(|&r| r <= mr2);
            ids[from..to].fill(id);
        }
        if req.blanks == BlankKeys::FillDown {
            let mut prev = NONE;
            for id in ids.iter_mut() {
                if *id == NONE {
                    *id = prev;
                } else {
                    prev = *id;
                }
            }
        }
    }
    ctl.check()?;

    // 每行归到一个组号，组号按首次出现递增。
    let mut skipped_blank = 0usize;
    let mut row_group = vec![NONE; rows.len()];
    let mut combos: Vec<[u32; MAX_KEYS]> = Vec::new();
    if let SplitBy::Rows(n) = req.by {
        for (i, g) in row_group.iter_mut().enumerate() {
            *g = i as u32 / n;
        }
        let count = rows.len().div_ceil(n as usize);
        ensure!(count <= MAX_GROUPS, "每份行数太少，会得到 {count} 份，请调大行数");
        combos.resize(count, [NONE; MAX_KEYS]);
    } else {
        let mut seen: FxHashMap<[u32; MAX_KEYS], u32> = Default::default();
        let mut last: Option<([u32; MAX_KEYS], u32)> = None;
        for (i, g) in row_group.iter_mut().enumerate() {
            let mut combo = [NONE; MAX_KEYS];
            for (slot, (ids, _)) in combo.iter_mut().zip(&columns) {
                *slot = ids[i];
            }
            if req.blanks == BlankKeys::Skip && combo.iter().all(|&id| id == NONE) {
                skipped_blank += 1;
                continue;
            }
            *g = match last {
                Some((c, id)) if c == combo => id,
                _ => match seen.get(&combo) {
                    Some(&id) => id,
                    None => {
                        ensure!(combos.len() < MAX_GROUPS, too_many());
                        let id = combos.len() as u32;
                        seen.insert(combo, id);
                        combos.push(combo);
                        id
                    }
                },
            };
            last = Some((combo, *g));
        }
    }
    ensure!(!combos.is_empty(), "所选列全部为空，没有可拆分的数据");

    // 日期粒度按时间先后排，其余保持表里的出现顺序。
    let mut order: Vec<usize> = (0..combos.len()).collect();
    if keys.iter().any(|k| k.part != DatePart::Value) {
        order.sort_by_cached_key(|&g| {
            let mut rank = [0i64; MAX_KEYS];
            for ((slot, &id), (_, dict)) in rank.iter_mut().zip(&combos[g]).zip(&columns) {
                *slot = dict.labels.get(id as usize).map_or(i64::MAX, |l| l.order);
            }
            rank
        });
    }
    let mut counts = vec![0usize; combos.len()];
    for &g in row_group.iter().filter(|&&g| g != NONE) {
        counts[g as usize] += 1;
    }
    let mut cursor = vec![0usize; combos.len()];
    let mut groups = Vec::with_capacity(combos.len());
    let mut start = 0usize;
    for (n, &g) in order.iter().enumerate() {
        cursor[g] = start;
        let label = if keys.is_empty() {
            (n + 1).to_string()
        } else {
            combos[g]
                .iter()
                .zip(&columns)
                .map(|(&id, (_, d))| {
                    d.labels.get(id as usize).map_or(BLANK_LABEL, |l| l.text.as_str())
                })
                .collect::<Vec<_>>()
                .join("-")
        };
        // Empty components and length-prefixed components are disjoint.
        // A single ordinary label remains its own key for existing clients.
        let distinct_key = if keys.len() > 1
            || (keys.len() == 1 && combos[g][0] != NONE
                && (label == BLANK_LABEL || label.starts_with('\0')))
        {
            use std::fmt::Write;
            let mut id = String::from("\0");
            for (&v, (_, d)) in combos[g].iter().zip(&columns) {
                if let Some(part) = d.labels.get(v as usize) {
                    let _ = write!(id, "v{}:{}:{}", part.order, part.text.len(), part.text);
                } else {
                    id.push('-');
                }
            }
            Some(id.into_boxed_str())
        } else {
            None
        };
        groups.push(SplitGroup { label, distinct_key, start, len: counts[g] });
        start += counts[g];
    }
    let mut grouped = vec![0u32; start];
    for (&row, &g) in rows.iter().zip(&row_group) {
        if g != NONE {
            grouped[cursor[g as usize]] = row;
            cursor[g as usize] += 1;
        }
    }

    let kept = layout.header.map(|h| {
        let top = header_top(sh, layout, h);
        let top = if req.keep_titles {
            first_content_row(sh, layout, top).unwrap_or(top)
        } else {
            top
        };
        (top, h)
    });
    let mut snapshot_examples = Vec::new();
    if req.keep_formulas && sh.has_formulas() {
        let mut rank = vec![0; groups.len()];
        for (i, &g) in order.iter().enumerate() {
            rank[g] = i;
        }
        let mut observed = vec![false; groups.len()];
        let (c1, c2) = copied_columns(sh, layout.cols);
        let columns = crate::formula::ProjectedColumns::Span(c1, c2);
        let dense = rows.first().zip(rows.last()).is_some_and(|(&a, &b)| {
            b - a + 1 == rows.len() as u32
        });
        let mut cache = SharedProjectionCache::default();
        // Only materialized formulas can need consent. Skip nonselected records and
        // the footer (whose subtotal conversion is independent of the record formula option).
        for (i, (at, view)) in sh.formula_cells().enumerate() {
            if i % 4096 == 0 { ctl.check()?; }
            if !(c1..=c2).contains(&at.col) { continue; }
            let selected = if kept.is_some_and(|(lo, hi)| (lo..=hi).contains(&at.row)) {
                None
            } else {
                let index = if dense {
                    let Some(offset) = at.row.checked_sub(rows[0]) else { continue };
                    if offset as usize >= rows.len() { continue; }
                    offset as usize
                } else {
                    let Ok(offset) = rows.binary_search(&at.row) else { continue };
                    offset
                };
                let group = row_group[index];
                if group == NONE || observed[rank[group as usize]] { continue; }
                Some(rank[group as usize])
            };
            let Some(f) = view.formula_ref() else { continue };
            let check = match f {
                crate::store::FormulaRef::Shared { template, dr, dc } => {
                    cache.check(columns, template, dr, dc, at.row)
                }
                crate::store::FormulaRef::Arc(text) if !is_image_formula(text) => {
                    columns.check(text, at.row)
                }
                _ => continue,
            };
            if let Err(missing) = check {
                snapshot_examples.push((selected, at, missing));
                if let Some(group) = selected {
                    observed[group] = true;
                } else {
                    break;
                }
            }
        }
    }
    Ok(SplitPlan {
        request: req.clone(),
        snapshot_examples,
        groups,
        date_system: sys,
        data_rows: start,
        skipped_totals: totals,
        skipped_blank,
        skipped_hidden: hidden,
        footer_rows,
        rows: grouped,
        kept,
        footer: found.filter(|_| req.keep_footer),
    })
}

// ---------------------------------------------------------------------------
// 命名
// ---------------------------------------------------------------------------

/// 命名模板：`{组名}`、`{源表}`、`{序号}`。空模板按 `{组名}` 处理。
pub fn render_name(template: &str, label: &str, sheet: &str, index: usize, count: usize) -> String {
    let template = if template.trim().is_empty() { "{组名}" } else { template };
    let width = count.max(1).to_string().len().max(2);
    template
        .replace("{组名}", &tidy_label(label))
        .replace("{源表}", sheet)
        .replace("{序号}", &format!("{:0width$}", index + 1))
}

/// 日期里的 `/` 不能做表名或文件名，换成 `-` 比下划线更好认。
fn tidy_label(label: &str) -> String {
    if label.contains('/')
        && label.chars().all(|c| c.is_ascii_digit() || matches!(c, '/' | '-' | ' ' | ':'))
    {
        label.replace('/', "-")
    } else {
        label.to_owned()
    }
}

/// 合法且不重复的文件名主干（不含扩展名）。
pub fn unique_file_stem(raw: &str, taken: &mut HashSet<String>) -> String {
    let mut base: String = raw
        .trim()
        .chars()
        .map(|c| if c.is_control() || "\\/:*?\"<>|".contains(c) { '_' } else { c })
        .take(100)
        .collect();
    base.truncate(base.trim_end_matches(['.', ' ']).len());
    let device = base.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let numbered = |p: &str| {
        device.strip_prefix(p).is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
    };
    if base.is_empty() {
        base.push_str(BLANK_LABEL);
    } else if matches!(device.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || numbered("COM")
        || numbered("LPT")
    {
        base.insert(0, '_');
    }
    let mut name = base.clone();
    let mut n = 2u32;
    while !taken.insert(name.to_lowercase()) {
        name = format!("{base} ({n})");
        n += 1;
    }
    name
}

// ---------------------------------------------------------------------------
// 建表
// ---------------------------------------------------------------------------

/// 只属于某一张结果表的零散内容：合并块、批注、超链接、富文本。
#[derive(Default)]
struct PartExtras {
    merges: Vec<MergeRect>,
    /// 合并块被拆开后，首行要补回左上角的值：(结果行, 列, 源锚点)
    fills: Vec<(u32, u32, (u32, u32))>,
    rich: Vec<((u32, u32), (u32, u32))>,
    links: Vec<((u32, u32), (u32, u32))>,
    notes: Vec<(CellRef, CellRef)>,
    native: Vec<(u32, CellRef)>,
}

struct PartBuilder<'a> {
    src: &'a Sheet,
    plan: &'a SplitPlan,
    parts: &'a [SplitPart],
    /// 要带走的列。数据表占满整张表时不设限，数据右侧的空白填写栏、更宽的标题合并也保留。
    cols: (u32, u32),
    extras: Vec<PartExtras>,
    blocks: Vec<CfBlock>,
}

type PartPages = (Vec<LoadedPage>, Vec<LoadedStylePage>);

impl<'a> PartBuilder<'a> {
    fn new(src: &'a Sheet, plan: &'a SplitPlan, parts: &'a [SplitPart]) -> Self {
        let mut this = Self {
            src,
            plan,
            parts,
            cols: copied_columns(src, plan.request.layout.cols),
            extras: parts.iter().map(|_| PartExtras::default()).collect(),
            blocks: src
                .cf
                .blocks
                .iter()
                .filter(|b| !b.pivot)
                .filter_map(portable_cf)
                .collect(),
        };
        this.collect_extras();
        this
    }

    fn collect_extras(&mut self) {
        let src = self.src;
        if src.merges.is_empty()
            && src.rich.is_empty()
            && src.rich_vm.is_empty()
            && src.hyperlinks.is_empty()
            && src.notes.is_empty()
        {
            return;
        }
        let (kept, kept_len) = (self.plan.kept, self.plan.kept_len());
        let (c1, c2) = self.cols;
        let (first, last) =
            (self.plan.request.layout.first_data_row(), self.plan.request.layout.rows.1);
        let footer = self.plan.footer.as_ref().map(|f| f.rows);
        let bases: Vec<u32> = (0..self.parts.len()).map(|i| self.footer_base(i)).collect();
        let in_footer = |row: u32| footer.filter(|&(a, b)| (a..=b).contains(&row)).map(|(a, _)| row - a);
        // 源行 → (第几张结果表, 结果行)
        let mut place = vec![(NONE, 0u32); (last - first + 1) as usize];
        for (i, part) in self.parts.iter().enumerate() {
            for (n, &row) in self.plan.group_rows(part.group).iter().enumerate() {
                place[(row - first) as usize] = (i as u32, kept_len + n as u32);
            }
        }
        let locate = |row: u32| {
            (row >= first && row <= last)
                .then(|| place[(row - first) as usize])
                .filter(|&(part, _)| part != NONE)
        };
        let in_kept = |row: u32| kept.filter(|&(a, b)| (a..=b).contains(&row)).map(|(a, _)| row - a);

        // 某个合并块在每张结果表里占的行；`touched` 记录下标，避免按表数清空。
        let mut slot = vec![NONE; self.parts.len()];
        let mut touched: Vec<(u32, u32, u32, u32)> = Vec::new();
        for &(mr1, mc1, mr2, mc2) in src.merges.iter() {
            if mc1 < c1 || mc2 > c2 {
                continue;
            }
            if let Some((top, bottom)) = kept
                && mr1 <= bottom
            {
                if mr2 >= top && mr1 >= top {
                    let rect = (mr1 - top, mc1, mr2.min(bottom) - top, mc2);
                    for extra in &mut self.extras {
                        extra.merges.push(rect);
                    }
                }
                continue;
            }
            if let Some((f0, f1)) = footer
                && mr1 >= f0
            {
                if mr1 <= f1 {
                    for (extra, &base) in self.extras.iter_mut().zip(&bases) {
                        extra.merges.push((base + mr1 - f0, mc1, base + mr2.min(f1) - f0, mc2));
                    }
                }
                continue;
            }
            for row in mr1..=mr2.min(last) {
                let Some((part, dst)) = locate(row) else { continue };
                let i = slot[part as usize];
                if i == NONE {
                    slot[part as usize] = touched.len() as u32;
                    touched.push((part, dst, dst, row));
                } else {
                    touched[i as usize].2 = dst;
                }
            }
            for &(part, lo, hi, src_row) in &touched {
                slot[part as usize] = NONE;
                let extra = &mut self.extras[part as usize];
                extra.merges.push((lo, mc1, hi, mc2));
                if src_row != mr1 {
                    extra.fills.push((lo, mc1, (mr1, mc1)));
                }
            }
            touched.clear();
        }

        let mut spread = |row: u32, col: u32, put: &mut dyn FnMut(&mut PartExtras, u32)| {
            if col < c1 || col > c2 {
                return;
            }
            if let Some(dst) = in_kept(row) {
                self.extras.iter_mut().for_each(|e| put(e, dst));
            } else if let Some(off) = in_footer(row) {
                for (e, &base) in self.extras.iter_mut().zip(&bases) {
                    put(e, base + off);
                }
            } else if let Some((part, dst)) = locate(row) {
                put(&mut self.extras[part as usize], dst);
            }
        };
        for (&p, &id) in src.rich_vm.iter() {
            spread(p.row, p.col, &mut |e, dst| e.native.push((id, CellRef::new(dst, p.col))));
        }
        for &(r, c) in src.rich.keys() {
            spread(r, c, &mut |e, dst| e.rich.push(((r, c), (dst, c))));
        }
        for &(r, c) in src.hyperlinks.keys() {
            spread(r, c, &mut |e, dst| e.links.push(((r, c), (dst, c))));
        }
        for p in src.notes.keys() {
            spread(p.row, p.col, &mut |e, dst| e.notes.push((*p, CellRef::new(dst, p.col))));
        }
    }

    fn len(&self, part: usize) -> u32 {
        self.footer_base(part) + self.plan.footer_len()
    }

    /// 表尾在这张结果表里的起始行。
    fn footer_base(&self, part: usize) -> u32 {
        self.plan.kept_len() + self.plan.groups[self.parts[part].group].len as u32
    }

    fn source_row(&self, rows: &[u32], dst: u32) -> u32 {
        match self.plan.kept {
            Some((top, bottom)) if dst <= bottom - top => top + dst,
            _ => {
                let i = (dst - self.plan.kept_len()) as usize;
                match rows.get(i) {
                    Some(&row) => row,
                    None => self.plan.footer.as_ref().map_or(0, |f| f.rows.0) + (i - rows.len()) as u32,
                }
            }
        }
    }

    /// 从源表到这张结果表，相当于删掉不属于本组的行。合计公式按这个对应关系改写，
    /// `SUM(E4:E603)` 会像在 Excel 里删行一样收缩到本组的行。
    fn delete_map(&self, part: usize) -> Option<RowDeleteMap> {
        let footer = self.plan.footer.as_ref()?.rows;
        let rows = self.plan.group_rows(self.parts[part].group);
        let mut gone = Vec::new();
        let mut next = match self.plan.kept {
            Some((top, bottom)) => {
                if top > 0 {
                    gone.push((0, top - 1));
                }
                bottom + 1
            }
            None => 0,
        };
        for &row in rows.iter().chain([&footer.0]) {
            if row > next {
                gone.push((next, row - 1));
            }
            next = row + 1;
        }
        if footer.1 + 1 < crate::sync::MAX_ROWS {
            gone.push((footer.1 + 1, crate::sync::MAX_ROWS - 1));
        }
        RowDeleteMap::from_intervals(&gone)
    }

    /// 表尾的一格。公式只算本组；手填在合计行里的数字改为本组求和。
    fn footer_cell(
        &self,
        part: usize,
        row: u32,
        col: u32,
        view: &CellView<'_>,
        map: Option<&RowDeleteMap>,
    ) -> Option<Cell> {
        let value = view.value_owned();
        if let Some(f) = view.formula_cow() {
            if is_image_formula(&f) {
                return Some(Cell { value, formula: Some((*f).into()) });
            }
            return match self.rebind(&f, map) {
                Rebind::Live(text) => Some(Cell { value, formula: Some(text.into()) }),
                Rebind::Fixed => Some(Cell { value, formula: None }),
                Rebind::Lost => None,
            };
        }
        let footer = self.plan.footer.as_ref()?;
        if matches!(value, Value::Number(_)) && footer.totals.binary_search(&row).is_ok() {
            let top = self.plan.kept_len() + 1;
            let bottom = top + self.plan.groups[self.parts[part].group].len as u32 - 1;
            let c = crate::model::col_label(col);
            return Some(Cell { value, formula: Some(format!("=SUM({c}{top}:{c}{bottom})").into()) });
        }
        (!matches!(value, Value::Empty)).then_some(Cell { value, formula: None })
    }

    fn rebind(&self, formula: &str, map: Option<&RowDeleteMap>) -> Rebind {
        let name = &self.src.name;
        match ref_scope(formula, name) {
            // 只引用其他表的常量（如汇率），保留结果即可。
            Some(Scope { local: false, foreign: true, opaque: false }) => Rebind::Fixed,
            Some(Scope { foreign: false, opaque: false, .. }) => {
                let text = map.map_or_else(|| formula.to_owned(), |m| m.rewrite_formula(formula, name, name));
                if text.contains("#REF!") {
                    Rebind::Lost
                } else {
                    // 结果表另有表名，写明本表的引用要改成指自己。
                    Rebind::Live(crate::refs::drop_sheet_qualifier(&text, name))
                }
            }
            // 名称、间接引用、本表与外表混用：无法确定本组的值，宁可留空也不填错数。
            _ => Rebind::Lost,
        }
    }

    /// 改写后的合计公式现算一遍，结果直接写进单元格，导出的文件打开就是对的。
    fn settle_footer(&self, part: usize, sh: Sheet) -> Sheet {
        let len = self.plan.footer_len();
        if len == 0 {
            return sh;
        }
        let base = self.footer_base(part);
        let (c1, c2) = self.cols;
        let live: Vec<(u32, u32)> = sh
            .iter_rect_views((base, c1, base + len - 1, c2))
            .filter(|(_, v)| v.formula_cow().is_some_and(|f| !is_image_formula(&f)))
            .map(|(p, _)| (p.row, p.col))
            .collect();
        if live.is_empty() {
            return sh;
        }
        let mut wb = Workbook::new_blank();
        wb.date_system = self.plan.date_system;
        wb.sheets[0] = sh;
        for (r, c) in live {
            let value = fvalue_to_value(crate::formula::eval_cell(&wb, 0, r, c));
            let sheet = &mut wb.sheets[0];
            let formula = sheet.get_view(r, c).and_then(|v| v.formula_cow().map(|f| (*f).into()));
            sheet.set(r, c, Cell { value, formula });
        }
        wb.sheets.swap_remove(0)
    }

    /// 生成结果行 `[lo, hi)` 的存储页。源行连续的一段一次读完。
    fn pages(&self, part: usize, lo: u32, hi: u32) -> PartPages {
        let src = self.src;
        let rows = self.plan.group_rows(self.parts[part].group);
        let (c1, c2) = self.cols;
        let keep_formulas = self.plan.request.keep_formulas;
        let hint = (hi - lo) as usize;
        let mut cells = LoadedPagesBuilder::new(hint);
        let mut styles = LoadedStylesBuilder::new(hint);
        let styled = !src.styles.is_empty();
        let columns = crate::formula::ProjectedColumns::Span(c1, c2);
        let mut shared_checks = SharedProjectionCache::default();
        let footer_top = self.plan.footer.as_ref().map(|f| f.rows.0);
        let mut deletes: Option<Option<RowDeleteMap>> = None;
        let mut dst = lo;
        while dst < hi {
            let from = self.source_row(rows, dst);
            let mut end = dst + 1;
            while end < hi && self.source_row(rows, end) == from + (end - dst) {
                end += 1;
            }
            let (to, shift) = (from + (end - dst) - 1, i64::from(dst) - i64::from(from));
            let place = |row: u32| (i64::from(row) + shift) as u32;
            for (p, view) in src.iter_rect_views((from, c1, to, c2)) {
                let row = place(p.row);
                if footer_top.is_some_and(|top| p.row >= top) {
                    let map = deletes.get_or_insert_with(|| self.delete_map(part));
                    if let Some(cell) = self.footer_cell(part, p.row, p.col, &view, map.as_ref()) {
                        cells.set(row, p.col, cell);
                    }
                    continue;
                }
                let value = match view {
                    CellView::Number(n) => Value::Number(n),
                    CellView::Value(v) => v.clone(),
                    CellView::Cell(Cell { value, formula: Some(f) }) => {
                        let formula = if is_image_formula(f) {
                            Some(f.clone())
                        } else if keep_formulas && columns.can_keep(f, p.row) {
                            Some(crate::refs::translate(f, shift, 0, &src.name).into())
                        } else {
                            None
                        };
                        cells.set(row, p.col, Cell { value: value.clone(), formula });
                        continue;
                    }
                    CellView::Cell(cell) => cell.value.clone(),
                    CellView::Shared { value, formula } => {
                        let value = value.to_cow().into_owned();
                        let shared = formula.formula_ref();
                        if keep_formulas
                            && let crate::store::FormulaRef::Shared { template, dr, dc } = shared
                            && shared_checks.check(columns, template, dr, dc, p.row).is_ok()
                        {
                            let text = template.render_cow(i64::from(dr) + shift, i64::from(dc));
                            cells.set(row, p.col, Cell { value, formula: Some((*text).into()) });
                            continue;
                        }
                        value
                    }
                };
                cells.set(row, p.col, Cell { value, formula: None });
            }
            if styled {
                src.styles.visit_rect_style_runs((from, c1, to, c2), |col, a, b, id| {
                    for row in a..=b {
                        styles.set(CellRef::new(place(row), col), id);
                    }
                    std::ops::ControlFlow::Continue(())
                });
            }
            dst = end;
        }
        (cells.finish(), styles.finish())
    }

    fn finish(&self, part: usize, pages: impl IntoIterator<Item = PartPages>) -> Sheet {
        let src = self.src;
        let extra = &self.extras[part];
        let rows = self.plan.group_rows(self.parts[part].group);
        let len = self.len(part);
        let mut sh = Sheet::new_blank(self.parts[part].sheet_name.clone());
        let mut cells = Vec::new();
        let mut styles = Vec::new();
        for (c, s) in pages {
            cells.extend(c);
            styles.extend(s);
        }
        sh.cells_mut().install_loaded_pages(cells);
        sh.styles.install_loaded_pages(styles);
        sh.edited = true;
        sh.styles_dirty = true;

        for &(id, to) in &extra.native {
            sh.copy_native_slot(src, id, to);
        }
        for &(row, col, (r, c)) in &extra.fills {
            if let Some(view) = src.get_view(r, c) {
                let formula = view.formula_cow().filter(|f| is_image_formula(f)).map(|f| (*f).into());
                sh.set(row, col, Cell { value: view.value_owned(), formula });
                let to = CellRef::new(row, col);
                sh.rich_vm.remove_if_present(&to);
                if let Some(&id) = src.rich_vm.get(&CellRef::new(r, c)) {
                    sh.copy_native_slot(src, id, to);
                }
            }
            if let Some(id) = src.explicit_style_of(r, c)
                && sh.explicit_style_of(row, col).is_none()
            {
                sh.set_style(row, col, id);
            }
        }

        sh.cols = src.cols.clone();
        sh.hidden_cols = src.hidden_cols.clone();
        sh.col_styles = src.col_styles.clone();
        sh.col_styles_dirty = !sh.col_styles.is_empty();
        sh.rows = crate::layout::Axis::new(src.rows.default_size());
        if !src.rows.spans().is_empty() {
            let base = src.rows.default_size();
            sh.rows.set_many((0..len).filter_map(|dst| {
                let size = src.rows.size(self.source_row(rows, dst));
                (size > 0.0 && size != base).then_some((dst, size))
            }));
        }
        if !src.row_styles.is_empty() {
            sh.row_styles = AxisStyles::from_spans((0..len).filter_map(|dst| {
                let id = *src.row_styles.get(&self.source_row(rows, dst))?;
                Some(StyleSpan::new(dst, dst, id))
            }));
            sh.row_styles_dirty = !sh.row_styles.is_empty();
        }
        sh.layout_dirty = true;

        if !extra.merges.is_empty() {
            sh.merges_dirty = sh.merges.merge_ranges(extra.merges.iter().copied());
        }
        if !extra.rich.is_empty() {
            sh.rich = extra.rich.iter().map(|(from, to)| (*to, src.rich[from].clone())).collect();
            sh.rich_dirty = true;
        }
        if !extra.links.is_empty() {
            sh.hyperlinks = extra
                .links
                .iter()
                .map(|(from, to)| {
                    let mut link = src.hyperlinks[from].clone();
                    link.span.0 = link.span.0.min(sh.merges.at(to.0, to.1).map_or(0, |m| m.2 - to.0));
                    (*to, link)
                })
                .collect();
            sh.hyperlinks_dirty = true;
        }
        if !extra.notes.is_empty() {
            sh.notes = extra
                .notes
                .iter()
                .map(|(from, to)| {
                    let mut note = src.notes[from].clone();
                    (note.r, note.c) = (to.row, to.col);
                    (*to, note)
                })
                .collect();
            sh.notes_dirty = true;
        }
        self.finish_view(&mut sh, rows, len);
        self.settle_footer(part, sh)
    }

    /// 冻结、筛选、打印、条件格式和数据验证：按结果行重新定位。
    fn finish_view(&self, sh: &mut Sheet, rows: &[u32], len: u32) {
        let src = self.src;
        let (c1, c2) = self.cols;
        let kept_len = self.plan.kept_len();
        let top = self.plan.kept.map_or(0, |k| k.0);
        let last = len.saturating_sub(1);
        let data_last = len.saturating_sub(1 + self.plan.footer_len());
        if let Some((fr, fc)) = src.freeze {
            let fr = if fr == 0 { 0 } else { fr.saturating_sub(top).min(kept_len) };
            if fr > 0 || fc > 0 {
                sh.freeze = Some((fr, fc));
                sh.freeze_dirty = true;
            }
        }
        if let (Some(f), Some(header)) = (&src.filter, self.plan.request.layout.header)
            && f.range.0 == header
            && kept_len > 0
            && data_last >= kept_len
        {
            let (fc1, fc2) = (f.range.1.max(c1), f.range.3.min(c2));
            if fc1 <= fc2 {
                sh.filter = Some(crate::sort_filter::Filter {
                    range: (kept_len - 1, fc1, data_last, fc2),
                    ..Default::default()
                });
                sh.filter_dirty = true;
            }
        }
        if src.page != crate::page::PageSetup::default() {
            let mut page = src.page.clone();
            page.row_breaks.clear();
            page.remap_print_areas(|(r1, pc1, _, pc2)| {
                Some((
                    r1.saturating_sub(top).min(kept_len.saturating_sub(1)),
                    pc1,
                    last,
                    pc2,
                ))
            });
            page.title_rows = page.title_rows.and_then(|(a, b)| {
                let (a, b) = (a.max(top), b.min(top + kept_len.max(1) - 1));
                (kept_len > 0 && a <= b).then(|| (a - top, b - top))
            });
            sh.page = page;
            sh.page_dirty = true;
        }
        if (sh.zoom_scale, sh.show_gridlines, sh.show_headings)
            != (src.zoom_scale, src.show_gridlines, src.show_headings)
        {
            sh.zoom_scale = src.zoom_scale;
            sh.show_gridlines = src.show_gridlines;
            sh.show_headings = src.show_headings;
            sh.view_dirty = true;
        }

        // 一段源行在结果表里仍是连续的，因为组内行号递增。
        let map_rect = |(r1, rc1, r2, rc2): MergeRect| -> Option<(MergeRect, i64)> {
            let (mut lo, mut hi, mut base) = (NONE, 0u32, 0i64);
            if let Some((a, b)) = self.plan.kept
                && r1 <= b
                && r2 >= a
            {
                (lo, hi) = (r1.max(a) - a, r2.min(b) - a);
                base = i64::from(lo) - i64::from(r1.max(a));
            }
            let (a, b) = (rows.partition_point(|&r| r < r1), rows.partition_point(|&r| r <= r2));
            if a < b {
                if lo == NONE {
                    lo = kept_len + a as u32;
                    base = i64::from(lo) - i64::from(rows[a]);
                }
                hi = kept_len + b as u32 - 1;
            }
            let (rc1, rc2) = (rc1.max(c1), rc2.min(c2));
            (lo != NONE && rc1 <= rc2).then_some(((lo, rc1, hi, rc2), base))
        };
        for block in &self.blocks {
            let mapped: Vec<_> = block.ranges.iter().filter_map(|&r| map_rect(r)).collect();
            let Some(&((top_row, _, _, _), _)) = mapped.iter().min_by_key(|(r, _)| r.0) else {
                continue;
            };
            let origin = block.ranges.iter().map(|r| r.0).min().unwrap_or(0);
            let shift = i64::from(top_row) - i64::from(origin);
            let mut next = CfBlock {
                ranges: mapped.iter().map(|(r, _)| *r).collect(),
                rules: block.rules.clone(),
                pivot: false,
            };
            if shift != 0 {
                for rule in &mut next.rules {
                    shift_cf(&mut rule.kind, shift, &src.name);
                }
            }
            sh.cf.blocks.push(next);
        }
        if !sh.cf.blocks.is_empty() {
            sh.cf.dxfs = src.cf.dxfs.clone();
            sh.cf_dirty = true;
        }
        for dv in &src.dv {
            if !portable_dv(dv) {
                continue;
            }
            let origin = top_row(&dv.ranges).unwrap_or(0);
            let ranges: Vec<_> =
                dv.ranges.iter().filter_map(|&r| map_rect(r)).map(|(r, _)| r).collect();
            let Some(first) = ranges.iter().map(|r| r.0).min() else { continue };
            let mut dv = dv.clone();
            let shift = i64::from(first) - i64::from(origin);
            if shift != 0 {
                for f in [&mut dv.f1, &mut dv.f2] {
                    shift_formula(f, shift, &src.name);
                }
            }
            dv.ranges = ranges;
            sh.dv.push(dv);
            sh.dv_dirty = true;
        }
    }

    /// 单线程生成一张结果表（每组一个文件时，由文件级并行负责提速）。
    fn build(&self, part: usize) -> Sheet {
        self.finish(part, [self.pages(part, 0, self.len(part))])
    }
}

enum Rebind {
    /// 改写成只算本组的公式
    Live(String),
    /// 不依赖本表数据，保留原结果
    Fixed,
    /// 算不出本组的值，留空
    Lost,
}

#[derive(Default)]
struct Scope {
    local: bool,
    foreign: bool,
    opaque: bool,
}

/// 公式引用了哪些地方：本表、其他表或外部工作簿、名称和间接引用等无法跟着改写的东西。
fn ref_scope(src: &str, own: &str) -> Option<Scope> {
    fn mark(r: &RefExpr, own: &str, seen: &mut Scope) {
        match (&r.book, &r.sheet) {
            (None, None) => seen.local = true,
            (None, Some(s)) if r.sheet2.is_none() => {
                if s.eq_ignore_ascii_case(own) {
                    seen.local = true;
                } else {
                    seen.foreign = true;
                }
            }
            _ => seen.opaque = true,
        }
    }
    fn walk(node: &Node, own: &str, seen: &mut Scope) {
        match node {
            Node::Ref(r) => mark(r, own, seen),
            Node::Range(a, b) => {
                mark(a, own, seen);
                mark(b, own, seen);
            }
            Node::Func(name, args) => {
                if matches!(name.as_str(), "INDIRECT" | "OFFSET" | "GETPIVOTDATA" | "CELL") {
                    seen.opaque = true;
                }
                args.iter().for_each(|a| walk(a, own, seen));
            }
            Node::Union(args) => args.iter().for_each(|a| walk(a, own, seen)),
            Node::Unary(_, x) | Node::Percent(x) | Node::Implicit(x) => walk(x, own, seen),
            Node::Binary(_, l, r) | Node::Intersect(l, r) => {
                walk(l, own, seen);
                walk(r, own, seen);
            }
            Node::Name(_) | Node::ScopedName { .. } | Node::Spill(_) | Node::DynRange(..) => {
                seen.opaque = true
            }
            Node::Empty
            | Node::Number(_)
            | Node::Text(_)
            | Node::Bool(_)
            | Node::Err(_)
            | Node::Array(..) => {}
        }
    }
    let node = crate::formula::parse(src.trim_start_matches('=')).ok()?;
    let mut seen = Scope::default();
    walk(&node, own, &mut seen);
    Some(seen)
}

fn fvalue_to_value(v: crate::formula::FValue) -> Value {
    use crate::formula::FValue;
    match v {
        FValue::Empty => Value::Empty,
        FValue::Number(n) => Value::Number(n),
        FValue::Text(t) => Value::Text(t),
        FValue::Bool(b) => Value::Bool(b),
        FValue::Error(e) => Value::Error(e),
        FValue::Array(a) => a.data.first().cloned().map(fvalue_to_value).unwrap_or(Value::Empty),
        FValue::Lambda(_) => Value::Error(crate::formula::ErrKind::Value),
    }
}

/// 公式的全部引用都在本表的本行、且行号是相对引用，整行搬走后含义不变。
fn row_local(src: &str, row: u32) -> bool {
    fn own(r: &RefExpr, row: u32) -> bool {
        r.book.is_none()
            && r.sheet.is_none()
            && r.sheet2.is_none()
            && !r.row_abs
            && r.row == i64::from(row)
    }
    fn walk(node: &Node, row: u32) -> bool {
        match node {
            Node::Ref(r) => own(r, row),
            Node::Range(a, b) => own(a, row) && own(b, row),
            Node::Func(name, args) => {
                !matches!(
                    name.as_str(),
                    "INDIRECT" | "OFFSET" | "ROW" | "CELL" | "SHEET" | "SHEETS" | "FORMULATEXT"
                        | "ISFORMULA" | "GETPIVOTDATA"
                ) && args.iter().all(|a| walk(a, row))
            }
            Node::Union(args) => args.iter().all(|a| walk(a, row)),
            Node::Unary(_, x) | Node::Percent(x) | Node::Implicit(x) => walk(x, row),
            Node::Binary(_, l, r) | Node::Intersect(l, r) => walk(l, row) && walk(r, row),
            Node::Name(_) | Node::ScopedName { .. } | Node::Spill(_) | Node::DynRange(..) => false,
            Node::Empty
            | Node::Number(_)
            | Node::Text(_)
            | Node::Bool(_)
            | Node::Err(_)
            | Node::Array(..) => true,
        }
    }
    crate::formula::parse(src.trim_start_matches('=')).is_ok_and(|n| walk(&n, row))
}

fn top_row(ranges: &[MergeRect]) -> Option<u32> {
    ranges.iter().map(|r| r.0).min()
}

fn portable_dv(dv: &crate::dv::DataValidation) -> bool {
    let origin = top_row(&dv.ranges).unwrap_or(0);
    [&dv.f1, &dv.f2].into_iter().all(|f| portable_formula(f, origin))
}

/// 条件格式 / 数据验证里的公式能否随行搬走：常量，或只引用本行。
fn portable_formula(f: &str, row: u32) -> bool {
    let f = f.trim();
    f.is_empty() || f.parse::<f64>().is_ok() || row_local(f, row)
}

fn shift_formula(f: &mut String, shift: i64, sheet: &str) {
    if !f.is_empty() && f.parse::<f64>().is_err() {
        *f = crate::refs::translate(f, shift, 0, sheet);
    }
}

fn cf_formulas(kind: &mut CfKind) -> Vec<&mut String> {
    fn stops<'a>(stops: impl IntoIterator<Item = &'a mut Cfvo>) -> Vec<&'a mut String> {
        stops.into_iter().map(|s| &mut s.formula).collect()
    }
    match kind {
        CfKind::CellIs { a, b, .. } => vec![a, b],
        CfKind::Expr { formula, .. } => vec![formula],
        CfKind::Scale { points } => stops(points.iter_mut().map(|(v, _)| v)),
        CfKind::Bar { min, max, .. } => stops([min, max]),
        CfKind::IconSet { thresholds, .. } => stops(thresholds),
        _ => Vec::new(),
    }
}

fn shift_cf(kind: &mut CfKind, shift: i64, sheet: &str) {
    cf_formulas(kind).into_iter().for_each(|f| shift_formula(f, shift, sheet));
}

/// 去掉引用其他行或其他表的规则，剩下的可以跟着行走。
fn portable_cf(block: &CfBlock) -> Option<CfBlock> {
    let origin = top_row(&block.ranges)?;
    let mut out = block.clone();
    out.rules.retain_mut(|rule| {
        cf_formulas(&mut rule.kind).into_iter().all(|f| portable_formula(f, origin))
    });
    (!out.rules.is_empty()).then_some(out)
}

/// 并行生成结果表。样式编号沿用源工作簿，同簿插入时不需要换算。
pub fn build_sheets(
    src: &Sheet,
    plan: &SplitPlan,
    parts: &[SplitPart],
    ctl: &SplitControl,
) -> Result<Vec<Sheet>> {
    ensure!(!parts.is_empty(), "请至少选择一组");
    let builder = PartBuilder::new(src, plan, parts);
    ctl.check()?;
    let mut tasks = Vec::new();
    let mut spans = Vec::with_capacity(parts.len());
    for part in 0..parts.len() {
        let (len, start) = (builder.len(part), tasks.len());
        let mut lo = 0;
        while lo < len {
            let hi = lo.saturating_add(BUILD_ROWS).min(len);
            tasks.push((part, lo, hi));
            lo = hi;
        }
        spans.push(start..tasks.len());
    }
    ctl.begin(tasks.len() + parts.len());
    let pages = parallel_map(tasks.len(), ctl, |i| {
        let (part, lo, hi) = tasks[i];
        let pages = builder.pages(part, lo, hi);
        ctl.step();
        Mutex::new(Some(pages))
    })?;
    parallel_map(parts.len(), ctl, |part| {
        let taken = pages[spans[part].clone()]
            .iter()
            .filter_map(|p| p.lock().unwrap_or_else(|e| e.into_inner()).take());
        let sheet = builder.finish(part, taken);
        ctl.step();
        sheet
    })
}

/// 把样式搬到独立工作簿：主题色换成实际颜色，新文件不依赖源文件的主题。
fn detach_styles(sheets: &mut [Sheet], src: &StyleTable) -> StyleTable {
    let mut dest = StyleTable::new();
    let mut map: FxHashMap<u16, u16> = Default::default();
    let mut put = |id: u16| {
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
            dest.intern_with_ext(src.get(id).clone(), Default::default(), pattern, src.quote_of(id))
        })
    };
    for sh in sheets {
        sh.styles.remap_ids(&mut put);
        for axis in [&mut sh.row_styles, &mut sh.col_styles] {
            if !axis.is_empty() {
                *axis = AxisStyles::from_spans(axis.spans().iter().filter_map(|s| {
                    let id = put(s.style_id);
                    (id != 0).then(|| StyleSpan::new(s.start, s.end, id))
                }));
            }
        }
    }
    dest
}

/// 把结果表装进一个独立的、尚未保存的新工作簿，只带用到的样式和单元格图片。
/// 继承源工作簿的打开密码策略与 `host_has_open_password`，避免拆分导出或新建工作簿时静默降级为明文。
pub fn detached_workbook(book: &Workbook, mut sheets: Vec<Sheet>) -> Workbook {
    let mut out = Workbook::new_blank();
    out.dirty = true;
    out.date_system = book.date_system;
    out.encryption = book.encryption.clone().filter(|e| !e.is_default());
    out.host_has_open_password = book.host_has_open_password && !out.has_open_password();
    out.styles = detach_styles(&mut sheets, &book.styles);
    out.sheets = sheets;
    if !book.cell_images.is_empty() {
        let used = crate::cell_images::formula_image_ids(&out);
        out.cell_images = book
            .cell_images
            .iter()
            .filter(|(id, _)| used.contains(*id))
            .map(|(id, image)| (id.clone(), image.clone()))
            .collect();
    }
    out
}

/// 拆分至新簿前只迁移入选的格内图片，使用已验证来源。
pub fn detached_split_workbook(
    book: &Workbook,
    src: &Sheet,
    mut sheets: Vec<Sheet>,
    ctl: &SplitControl,
) -> Result<Workbook> {
    let mut native = crate::xlsx::NativeProjection::default();
    for sheet in &mut sheets {
        ctl.check()?;
        native.detach(book, src, sheet)?;
    }
    Ok(detached_workbook(book, sheets))
}

/// 每组写成一个 XLSX。逐个生成、写完即释放，内存不随文件数增长。
pub fn export_files(
    book: &Workbook,
    src: &Sheet,
    plan: &SplitPlan,
    parts: &[SplitPart],
    stems: &[String],
    dir: &Path,
    ctl: &SplitControl,
) -> Result<()> {
    ensure!(!parts.is_empty() && parts.len() == stems.len(), "请至少选择一组");
    let builder = PartBuilder::new(src, plan, parts);
    ctl.begin(parts.len());
    let failed = Mutex::new(None);
    let native = Mutex::new(crate::xlsx::NativeProjection::default());
    parallel_map(parts.len(), ctl, |i| {
        if failed.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            return;
        }
        let mut result = builder.build(i);
        if !result.rich_vm.is_empty()
            && let Err(e) = native
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .detach_file(book, src, &mut result)
        {
            failed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert(e);
            return;
        }
        let out = detached_workbook(book, vec![result]);
        let path = dir.join(format!("{}.xlsx", stems[i]));
        match crate::xlsx::save(&path, &out) {
            Ok(()) => ctl.step(),
            Err(e) => {
                failed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert(e.context(format!("写入 {} 失败", path.display())));
            }
        }
    })?;
    match failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
        Some(e) => bail!(e),
        None => Ok(()),
    }
}

/// 在独立快照上备好源表：需要时先补算，再把图片公式固定到图片本身，行移动后照片仍对得上。
pub fn prepare_source(mut book: Workbook, index: usize, recalc: bool) -> (Workbook, Sheet) {
    if recalc {
        crate::formula::recalc_all(&mut book);
    }
    let mut images = book.cell_images.clone();
    let source = crate::wps_data::image_value_sheet(&book, index, &mut images).into_owned();
    book.cell_images = images;
    (book, source)
}

/// 后台建好的表落到当前工作簿之前，按最新状态换算样式并避开新出现的同名表。
/// 样式编号只增不改时直接沿用，不逐格处理。
pub fn settle_sheets(
    mut sheets: Vec<Sheet>,
    built_with: &StyleTable,
    existing: &[Sheet],
    styles: &mut StyleTable,
) -> Vec<Sheet> {
    let mut taken: HashSet<_> = existing.iter().map(|s| s.name.to_lowercase()).collect();
    let remap = styles.unchanged_prefix_len(built_with) < built_with.len();
    for sheet in &mut sheets {
        if remap {
            crate::wps_data::remap_sheet_styles_into(sheet, built_with, styles);
        }
        sheet.name = crate::wps_data::unique_sheet_name(&sheet.name, &mut taken);
    }
    sheets
}

/// 整理成能用一次协作事务发出的结果，超过房间上限时说明原因。
/// 房间只传单元格自己的样式，整行整列的默认样式先落到有内容的格子上。
pub fn prepare_for_room(mut sheets: Vec<Sheet>) -> Result<Vec<Sheet>> {
    flatten_axis_styles(&mut sheets);
    let cells: usize = sheets.iter().map(|s| s.cells.len().max(s.styles.len())).sum();
    let (max_sheets, max_cells) =
        (crate::room_tx::MAX_SHEET_TAB_OPS, crate::room_tx::MAX_SHEET_TAB_CELLS);
    ensure!(
        sheets.len() <= max_sheets && cells <= max_cells,
        "协作房间一次最多新增 {max_sheets} 张表、{max_cells} 个单元格。可以减少勾选，或改为新工作簿、每组一个文件",
    );
    Ok(sheets)
}

fn flatten_axis_styles(sheets: &mut [Sheet]) {
    for sh in sheets {
        if sh.row_styles.is_empty() && sh.col_styles.is_empty() {
            continue;
        }
        let inherited: Vec<_> = sh
            .iter_views()
            .map(|(p, _)| p)
            .filter(|p| sh.explicit_style_of(p.row, p.col).is_none())
            .map(|p| (p, sh.style_of(p.row, p.col)))
            .filter(|&(_, id)| id != 0)
            .collect();
        for (p, id) in inherited {
            sh.set_style(p.row, p.col, id);
        }
    }
}

/// 按模板给选中的组起表名；`taken` 里是目标工作簿已有的表名（小写）。
pub fn name_parts(
    plan: &SplitPlan,
    selected: &[usize],
    template: &str,
    source: &str,
    taken: &mut HashSet<String>,
) -> Vec<SplitPart> {
    selected
        .iter()
        .enumerate()
        .map(|(i, &group)| SplitPart {
            group,
            sheet_name: crate::wps_data::unique_sheet_name(
                &render_name(template, &plan.groups[group].label, source, i, selected.len()),
                taken,
            ),
        })
        .collect()
}

/// 按模板给选中的组起文件名（不含扩展名）。
pub fn name_files(
    plan: &SplitPlan,
    selected: &[usize],
    template: &str,
    source: &str,
) -> Vec<String> {
    let mut taken = HashSet::new();
    selected
        .iter()
        .enumerate()
        .map(|(i, &group)| {
            unique_file_stem(
                &render_name(template, &plan.groups[group].label, source, i, selected.len()),
                &mut taken,
            )
        })
        .collect()
}

/// 结果里带不走的对象，供界面提前说明。
pub fn left_behind(sh: &Sheet) -> Vec<&'static str> {
    let mut out = Vec::new();
    if !sh.charts.is_empty() {
        out.push("图表");
    }
    if !sh.pictures.is_empty() {
        out.push("浮动图片");
    }
    if !sh.textboxes.is_empty() {
        out.push("形状");
    }
    if !sh.sparklines.is_empty() {
        out.push("迷你图");
    }
    if !sh.threads.is_empty() {
        out.push("会话批注");
    }
    if !sh.row_levels.is_empty() || !sh.col_levels.is_empty() {
        out.push("分级显示");
    }
    if sh.protection.is_some() {
        out.push("工作表保护");
    }
    let lossy = |b: &CfBlock| {
        !b.pivot && portable_cf(b).is_none_or(|kept| kept.rules.len() < b.rules.len())
    };
    if sh.cf.blocks.iter().any(lossy) {
        out.push("引用其他行的条件格式");
    }
    if !sh.dv.iter().all(portable_dv) {
        out.push("引用其他行的数据验证");
    }
    out
}

#[cfg(test)]
#[path = "sheet_split_tests.rs"]
mod tests;

#[cfg(test)]
mod m5p1;

#[cfg(test)]
mod ocr_filter_tests {
    use super::*;

    #[test]
    fn split_preserves_a_row_formula_only_if_all_its_columns_follow_the_group() {
        use crate::{formula::recalc_all_force, table::Table, xlsx};
        for (inside, keep, table) in [(true,true,true),(true,true,false),(false,false,true),(false,true,true)] {
            let mut w = Workbook::new_blank();
            let sh = &mut w.sheets[0];
            sh.name = "Source".into();
            let headers = ["Department","Qty","Due","Gap","Rate"];
            for (c, header) in headers.iter().enumerate() { sh.set(0,c as u32,text(header)); }
            for (r, dept, qty, rate) in [(1,"A",10.,7.),(2,"B",9.,22.)] {
                sh.set(r,0,text(dept));
                sh.set(r,1,num(qty));
                sh.set(r,2,Cell { value:Value::Empty, formula:Some(format!("=B{}*$E{}",r+1,r+1).into()) });
                sh.set(r,4,num(rate));
            }
            if table {
                let last = if inside {4u32} else {2};
                sh.tables.push(Table {
                    name:"T_Detail".into(), display:"T_Detail".into(), range:(0,0,2,last),
                    header_row:true, columns:headers[..=last as usize].iter().map(|s|s.to_string()).collect(),
                    column_ids:(1..=last+1).collect(), ..Default::default()
                });
                sh.tables_dirty = true;
            }
            recalc_all_force(&mut w);
            let dir = tempfile::tempdir().unwrap();
            let original = dir.path().join("original.xlsx");
            xlsx::save_atomic(&original,&w).unwrap();
            let (book, src) = prepare_source(xlsx::load(&original).unwrap(),0,true);
            let layout = detect_layout(&src,(0,0)).unwrap();
            assert_eq!(layout.cols,(0,if inside {4} else {2}));
            let request = SplitRequest {
                layout, by:SplitBy::Columns(vec![SplitKey { col:0, part:DatePart::Value }]),
                blanks:BlankKeys::Separate, skip_totals:true, visible_only:false, keep_titles:true,
                keep_formulas:keep, keep_footer:true
            };
            let ctl = SplitControl::default();
            let plan = plan_split(&src,&book.styles,book.date_system,&request,&ctl).unwrap();
            assert_eq!(plan.groups.len(),2);
            let only_b = HashSet::from([String::from("B")]);
            let notice = plan.snapshot_example(&src, &only_b);
            assert_eq!(notice.is_some(), keep && !inside);
            if let Some(warning) = notice {
                assert_eq!(warning.address, "Source!C3");
                assert_eq!(warning.missing.as_deref(), Some("E3"));
                assert!(warning.expression.contains("$E3"));
            }
            let parts = name_parts(&plan,&[0,1],"{组名}",&src.name,&mut HashSet::new());
            let names = [String::from("one"),String::from("two")];
            export_files(&book,&src,&plan,&parts,&names,dir.path(),&ctl).unwrap();
            let mut got = Vec::new();
            for name in names {
                let mut part = xlsx::load(&dir.path().join(format!("{name}.xlsx"))).unwrap();
                let dept = part.sheet(0).value(1,0);
                let amount = if dept == Value::text("A") { 70. } else {
                    assert_eq!(dept, Value::text("B")); 198.
                };
                let before = part.sheet(0).value(1,2);
                let live = part.sheet(0).formula_of(1,2).is_some();
                recalc_all_force(&mut part);
                let after = part.sheet(0).value(1,2);
                eprintln!("inside={inside} keep={keep} table={table} {name} live={live} cached={before:?} calculated={after:?}");
                got.push((before,after,live,amount));
            }
            assert_ne!(got[0].3,got[1].3);
            for (before,after,live,n) in got {
                assert_eq!((before,after),(Value::Number(n),Value::Number(n)));
                assert_eq!(live,inside && keep);
            }
        }
    }

    #[test]
    fn shared_projection_work_tracks_column_offsets_instead_of_rows() {
        let f = crate::refs::SharedFormulaTemplate::compile_normalized("=D2*2");
        let mut checks = SharedProjectionCache::default();
        let cols = crate::formula::ProjectedColumns::Span(0, 3);
        for dr in 0..65_536 {
            let row = 1 + dr as u32;
            assert_eq!(checks.check(cols, &f, dr, 0, row), Ok(()));
            assert_eq!(checks.check(cols, &f, dr, 1, row), Err(Some(4)));
        }
        assert_eq!(checks.0.len(), 2);
        // An unrelated row does not start using D2 because a previous caller did.
        assert_eq!(checks.check(cols, &f, 0, 0, 3), Err(None));
    }

    // 同一模板、同一源行，跨两列的 dc 不同。只按模板地址缓存半径结论会错一格。
    #[test]
    fn split_shared_reference_eligibility_depends_on_the_column_offset() {
        use crate::refs::SharedFormulaTemplate;
        use std::sync::Arc;
        let mut sh = Sheet::new("Source");
        for (i, h) in ["Dept","Units","Gross","Net","Rate"].iter().enumerate() {
            sh.set(0,i as u32,text(h));
        }
        sh.set(1,0,text("A"));
        sh.set(1,1,num(1.));
        sh.set(1,4,num(7.));
        let template = Arc::new(SharedFormulaTemplate::compile_normalized("=D2*2"));
        for (c, dc, value) in [(2,0,28.),(3,1,14.)] {
            sh.set_loaded_shared_formula(1,c,Value::Number(value),template.clone(),0,dc);
            assert!(matches!(sh.get_view(1,c),Some(CellView::Shared { .. })));
        }
        let mut book = Workbook::new_blank();
        book.sheets[0] = sh;
        let req = SplitRequest {
            layout:SplitLayout { rows:(0,1),cols:(0,3),header:Some(0) },
            by:SplitBy::Columns(vec![SplitKey { col:0, part:DatePart::Value }]),
            blanks:BlankKeys::Separate, skip_totals:false, visible_only:false, keep_titles:true,
            keep_formulas:true, keep_footer:false
        };
        let ctl = SplitControl::default();
        let plan = plan_split(book.sheet(0),&book.styles,book.date_system,&req,&ctl).unwrap();
        let parts = name_parts(&plan,&[0],"","Source",&mut HashSet::new());
        let mut out = Workbook::new_blank();
        out.sheets = build_sheets(book.sheet(0),&plan,&parts,&ctl).unwrap();
        assert_eq!(out.sheets.len(),1);
        assert!(out.sheet(0).formula_of(1,2).is_some());
        assert!(out.sheet(0).formula_of(1,3).is_none());
        assert_eq!(out.sheet(0).value(1,4),Value::Empty);
        crate::formula::recalc_all_force(&mut out);
        assert_eq!(out.sheet(0).value(1,2),Value::Number(28.));
        assert_eq!(out.sheet(0).value(1,3),Value::Number(14.));
    }


    fn text(s: &str) -> Cell {
        Cell {
            value: Value::Text(s.into()),
            formula: None,
        }
    }
    fn num(n: f64) -> Cell {
        Cell {
            value: Value::Number(n),
            formula: None,
        }
    }

    #[test]
    fn m14_finish_view_skips_disjoint_autofilter_and_clips_overlapping() {
        // 1. Disjoint AutoFilter (E1:G4) vs split table columns (A1:C4): must omit sh.filter
        // instead of emitting an inverted E1:C... range, and round-trip cleanly through xlsx save.
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.set(0, 0, text("部门"));
            sh.set(0, 1, text("项目"));
            sh.set(0, 2, text("金额"));
            sh.set(1, 0, text("华东"));
            sh.set(1, 1, text("A"));
            sh.set(1, 2, num(100.0));
            sh.set(2, 0, text("华北"));
            sh.set(2, 1, text("B"));
            sh.set(2, 2, num(200.0));
            // Populate a separate side table in E1:G3 so `used_bounds()` spans A:G
            // and `PartBuilder` scopes the split strictly to A:C (`cols = (0, 2)`).
            sh.set(0, 4, text("右侧表头1"));
            sh.set(0, 5, text("右侧表头2"));
            sh.set(0, 6, text("右侧表头3"));
            sh.set(1, 4, text("X"));
            sh.set(1, 6, num(9.0));
            sh.filter = Some(crate::sort_filter::Filter {
                range: (0, 4, 2, 6), // E1:G3, completely disjoint from A:C (0..=2)
                ..Default::default()
            });
        }
        let layout = SplitLayout {
            rows: (0, 2),
            cols: (0, 2),
            header: Some(0),
        };
        let req = SplitRequest {
            layout,
            by: SplitBy::Columns(vec![SplitKey {
                col: 0,
                part: DatePart::Value,
            }]),
            blanks: BlankKeys::Separate,
            skip_totals: true,
            visible_only: false,
            keep_titles: true,
            keep_formulas: false,
            keep_footer: true,
        };
        let plan = plan_split(&wb.sheets[0], &wb.styles, wb.date_system, &req, &SplitControl::default())
            .unwrap();
        let all: Vec<usize> = (0..plan.groups.len()).collect();
        let parts = name_parts(&plan, &all, "", &wb.sheets[0].name, &mut HashSet::new());
        let sheets = build_sheets(&wb.sheets[0], &plan, &parts, &SplitControl::default()).unwrap();
        assert_eq!(sheets.len(), 2);
        for s in &sheets {
            assert!(
                s.filter.is_none(),
                "disjoint sheet filter E1:G3 must not produce inverted filter on A:C split, got {:?}",
                s.filter
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("split_disjoint_filter.xlsx");
        let mut out_wb = Workbook::new_blank();
        out_wb.sheets = sheets;
        crate::xlsx::save_atomic(&out_path, &out_wb).expect("disjoint-filter split workbook must save cleanly");
        let reopened = crate::xlsx::load(&out_path).unwrap();
        assert!(reopened.sheets.iter().all(|s| s.filter.is_none()));

        // 2. Overlapping AutoFilter (B1:F3) vs split table columns (A1:C3): must clip to B1:C2.
        wb.sheets[0].filter = Some(crate::sort_filter::Filter {
            range: (0, 1, 2, 5), // B1:F3 -> clipped to B..=C (1..=2)
            ..Default::default()
        });
        let overlap_sheets =
            build_sheets(&wb.sheets[0], &plan, &parts, &SplitControl::default()).unwrap();
        assert_eq!(overlap_sheets.len(), 2);
        for s in &overlap_sheets {
            let f = s.filter.as_ref().expect("overlapping filter must be preserved");
            assert_eq!(f.range, (0, 1, 1, 2));
            assert!(f.range.1 <= f.range.3);
        }
    }
}
