//! 「两表核对」引擎：按关键列把两张表逐行配对，找出值不同、只在一张表里、重复的记录。
//!
//! 这里只读工作簿，算出要标色的格子并建好结果表。[`plan_on_snapshot`] 可放到后台线程，
//! 写入、撤销和协作由调用方走统一事务。
//!
//! 关键列的匹配规则与「查找录入」相同，见 [`crate::lookup_fill`]。比较内容时：
//! - 文字去掉首尾空白，区分大小写；
//! - 一边是数值、另一边是写成文本的数字（如 `1,234.50`）时按数值比，`001` 这类编号不转换；
//! - 允许误差只用于数值，日期和时间必须相同；
//! - 错误值没法核对，两边都有同样的错误也会列出来。
use crate::lookup_fill::{
    CHECK_ROWS, MAX_KEYS, SAMPLES, anchor, caption, cell_value, data_rows, is_blank, row_key,
};
use crate::model::{Cell, Sheet, Value, Workbook};
use crate::other_book::Snapshot;
use crate::sheet_split::{SplitColumn, SplitLayout};
use crate::sort_filter::FxHashMap;
use crate::style::{CellStyle, StyleTable, format_cell_display, is_date_format};
use crate::wps_data::text_cell;
use anyhow::{Result, bail, ensure};
use std::collections::HashMap;

/// 一次最多标色的单元格数。
pub const MAX_MARKS: usize = 1_000_000;
/// 结果表里最多的记录数，留一行给表头。
const MAX_RECORDS: usize = 1_048_575;
const NONE: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Issue {
    /// 两边都有，但内容不同
    Differ,
    /// 另一张表里没有
    Single,
    /// 同一张表里出现多次，分不清该和哪一行比
    Duplicate,
    /// 关键列是空白或错误值
    NoKey,
}

impl Issue {
    pub const ALL: [Self; 4] = [Self::Differ, Self::Single, Self::Duplicate, Self::NoKey];

    /// 原表标色和结果表共用底色。颜色只用于显示，不能单独证明本格由工具写入。
    pub fn fill(self) -> [u8; 3] {
        match self {
            Self::Differ => [255, 224, 158],
            Self::Single => [250, 199, 206],
            Self::Duplicate => [217, 208, 235],
            Self::NoKey => [218, 218, 214],
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReconcileRequest {
    /// 左表、右表的位置
    pub layouts: [SplitLayout; 2],
    /// (左表的列, 右表的列)，全部相等才算同一条记录
    pub keys: Vec<(u32, u32)>,
    /// 要核对的 (左表的列, 右表的列)
    pub columns: Vec<(u32, u32)>,
    /// 数值相差不超过它就算一致
    pub tolerance: f64,
}

/// 要改底色的一格。`issue` 为 `None` 表示清掉上次核对留下的颜色。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    pub row: u32,
    pub col: u32,
    /// 当前的样式编号
    pub base: u16,
    pub issue: Option<Issue>,
}

/// One immutable local receipt per sheet. Coordinates use the same ordering as
/// the final mark list. Never claim an unchanged fill merely because it matches.
#[derive(Debug)]
pub(crate) struct OwnedFills {
    identity: u64,
    coords: u64,
    merges: u64,
    styles: u64,
    points: std::sync::Arc<Vec<(u32, u32)>>,
}

impl OwnedFills {
    fn live(sheet: &Sheet) -> Option<&Self> {
        sheet.reconciliation.as_deref().filter(|p| {
            p.identity == sheet.identity
                && p.coords == sheet.coordinate_revision()
                && p.merges == sheet.merges_revision()
                && p.styles == sheet.display_style_revision()
        })
    }

    fn install(sheet: &mut Sheet, points: std::sync::Arc<Vec<(u32, u32)>>) {
        sheet.reconciliation = (!points.is_empty()).then(|| {
            std::sync::Arc::new(OwnedFills {
                identity: sheet.identity,
                coords: sheet.coordinate_revision(),
                merges: sheet.merges_revision(),
                styles: sheet.display_style_revision(),
                points,
            })
        });
    }

    fn next(
        sheet: &Sheet,
        marks: &[Mark],
        check: &dyn Fn(usize) -> Result<()>,
    ) -> Result<Option<std::sync::Arc<Vec<(u32, u32)>>>> {
        let old = Self::live(sheet).map_or(&[][..], |p| p.points.as_slice());
        // Both inputs are sorted and unique by (col,row). Keep existing
        // owned highlights for cells whose correct color was already present.
        let mut next = Vec::with_capacity((old.len() + marks.len()).min(MAX_MARKS));
        let mut cursor = 0;
        for (i, m) in marks.iter().enumerate() {
            check(i)?;
            let key = (m.col, m.row);
            while cursor < old.len() && old[cursor] < key {
                check(cursor)?;
                if next.len() == MAX_MARKS {
                    return Ok(None);
                }
                next.push(old[cursor]);
                cursor += 1;
            }
            if old.get(cursor) == Some(&key) {
                cursor += 1;
            }
            if m.issue.is_some() {
                if next.len() == MAX_MARKS {
                    return Ok(None);
                }
                next.push(key);
            }
        }
        if old.len() - cursor > MAX_MARKS - next.len() {
            return Ok(None);
        }
        next.extend_from_slice(&old[cursor..]);
        Ok(Some(std::sync::Arc::new(next)))
    }
}

/// 下标 0 是左表，1 是右表。
#[derive(Clone, Debug, Default)]
pub struct ReconcilePlan {
    /// Only keys were matched. No value columns were compared.
    pub keys_only: bool,
    /// 有内容的数据行数
    pub rows: [usize; 2],
    /// 其中被筛选隐藏的行数；隐藏行照常核对
    pub hidden: [usize; 2],
    /// 一对一配上的记录数，以及其中有差异的
    pub paired: usize,
    pub differing: usize,
    pub differing_samples: Vec<String>,
    pub different_cells: usize,
    /// 有出入、但在允许误差以内的格数
    pub tolerated: usize,
    pub single: [usize; 2],
    pub single_samples: [Vec<String>; 2],
    pub duplicate: [usize; 2],
    /// 重复的关键字个数
    pub duplicate_keys: usize,
    pub duplicate_samples: Vec<String>,
    pub no_key: [usize; 2],
    pub marks: [Vec<Mark>; 2],
    /// 要标色的格子太多，没有列全
    pub marks_overflow: bool,
    /// 核对结果表；没有问题时为空
    pub reports: Vec<Sheet>,
    /// 结果表太大放不下时的原因
    pub reports_error: Option<String>,
    /// `reports` 使用的样式表
    pub styles: StyleTable,
    // Prepared in the existing background task. Not bound to a sheet until
    // the actual style batch is accepted. Foreign and unchanged sides carry none.
    pending: [Option<(u64, std::sync::Arc<Vec<(u32, u32)>>)>; 2],
}

impl Workbook {
    /// Attach after the matching, nonempty, fully applied LOCAL transaction.
    /// Receipts are not inferred from remote palette identifiers.
    pub fn acknowledge_local_marks(&mut self, plan: &ReconcilePlan, sheets: [usize; 2]) {
        for (side, index) in sheets.into_iter().enumerate() {
            if let Some((identity, points)) = &plan.pending[side]
                && let Some(sh) = self.sheets.get_mut(index)
                && *identity == sh.identity
            {
                OwnedFills::install(sh, points.clone());
            }
        }
    }
}

impl ReconcilePlan {
    /// 需要用户核对的记录数。
    pub fn issues(&self) -> usize {
        let both = |n: [usize; 2]| n[0] + n[1];
        self.differing + both(self.single) + both(self.duplicate) + both(self.no_key)
    }

    pub fn mark_count(&self) -> usize {
        self.marks.iter().map(Vec::len).sum()
    }
}

/// 序号只是行的编号，两张表里几乎总是不同，默认不核对。
pub fn is_serial_title(title: &str) -> bool {
    matches!(crate::lookup_fill::title_key(title).as_str(), "序号" | "行号" | "no" | "no." | "#")
}

/// 写成文本的数字。带前导零的多半是编号，不当数字。
fn text_number(text: &str) -> Option<f64> {
    let t = text.trim();
    let body = t.strip_prefix(['+', '-']).unwrap_or(t);
    let (whole, fraction) = body.split_once('.').map_or((body, None), |(w, f)| (w, Some(f)));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if fraction.is_some_and(|f| !digits(f)) || (whole.starts_with('0') && whole.len() > 1) {
        return None;
    }
    let mut groups = whole.split(',');
    let first = groups.next().filter(|g| digits(g))?;
    let mut grouped = false;
    for g in groups {
        if g.len() != 3 || !digits(g) || first.len() > 3 {
            return None;
        }
        grouped = true;
    }
    let n: f64 = if grouped { t.replace(',', "").parse() } else { t.parse() }.ok()?;
    (n.abs() < 1e15).then_some(n)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Verdict {
    Same,
    Tolerated,
    /// 左减右；不是两个数值时为 `None`
    Differ(Option<f64>),
}

fn compare(left: &Value, right: &Value, tolerance: f64, dated: impl FnOnce() -> bool) -> Verdict {
    let pair = match (left, right) {
        (Value::Error(_), _) | (_, Value::Error(_)) => return Verdict::Differ(None),
        (Value::Number(a), Value::Number(b)) => Some((*a, *b)),
        (Value::Number(a), Value::Text(t)) => text_number(t).map(|b| (*a, b)),
        (Value::Text(t), Value::Number(b)) => text_number(t).map(|a| (a, *b)),
        _ => None,
    };
    let Some((a, b)) = pair else {
        let same = match (left, right) {
            (Value::Text(a), Value::Text(b)) => a.trim() == b.trim(),
            (Value::Bool(a), Value::Bool(b)) => a == b,
            _ => is_blank(left) && is_blank(right),
        };
        return if same { Verdict::Same } else { Verdict::Differ(None) };
    };
    if a == b {
        return Verdict::Same;
    }
    if dated() {
        return Verdict::Differ(None);
    }
    let gap = a - b;
    // 公式算出来的 0.1+0.2 与 0.3 差在第十七位，不算不一致。
    let noise = (a.abs().max(b.abs()) * 1e-12).min(1e-6);
    if gap.abs() <= noise {
        return Verdict::Same;
    }
    if tolerance > 0.0 && gap.abs() <= tolerance + noise {
        return Verdict::Tolerated;
    }
    // 差额同样去掉末尾的浮点误差，100.1-100 显示成 0.1。
    let clean = if gap.abs() < 1e6 { (gap * 1e9).round() / 1e9 } else { gap };
    Verdict::Differ(Some(if clean == 0.0 { gap } else { clean }))
}

/// 同一关键字在两张表里的第一行和行数。
struct Entry {
    first: [u32; 2],
    count: [u32; 2],
}

impl Entry {
    fn duplicated(&self) -> bool {
        self.count[0] > 1 || self.count[1] > 1
    }
}

fn side_of(pair: &(u32, u32), side: usize) -> u32 {
    if side == 0 { pair.0 } else { pair.1 }
}

/// 有内容的行，从 `first` 行开始数。
fn filled_rows(sh: &Sheet, layout: &SplitLayout, rows: &std::ops::Range<u32>) -> Vec<bool> {
    let mut filled = vec![false; rows.len()];
    if rows.is_empty() {
        return filled;
    }
    let (c1, c2) = layout.cols;
    for (p, view) in sh.iter_rect_views((rows.start, c1, rows.end - 1, c2)) {
        let slot = &mut filled[(p.row - rows.start) as usize];
        *slot = *slot
            || match view.as_str() {
                Some(s) => !s.trim().is_empty(),
                None => !view.value_is_empty(),
            };
    }
    filled
}

/// 核对两张表。`cancelled` 返回真时尽快停下。
pub fn plan_reconcile(
    book: &Workbook,
    sheets: [usize; 2],
    req: &ReconcileRequest,
    cancelled: &dyn Fn() -> bool,
) -> Result<ReconcilePlan> {
    plan_with_marks(book, sheets, req, [true; 2], cancelled)
}

fn plan_with_marks(
    book: &Workbook,
    sheets: [usize; 2],
    req: &ReconcileRequest,
    writable: [bool; 2],
    cancelled: &dyn Fn() -> bool,
) -> Result<ReconcilePlan> {
    ensure!(!req.keys.is_empty(), "请选择用来匹配的列");
    ensure!(req.keys.len() <= MAX_KEYS, "最多同时用 {MAX_KEYS} 列匹配");
    ensure!(sheets[0] != sheets[1], "请选择两张不同的工作表");
    ensure!(req.tolerance.is_finite() && req.tolerance >= 0.0, "允许误差不能是负数");
    let (Some(left), Some(right)) = (book.sheets.get(sheets[0]), book.sheets.get(sheets[1])) else {
        bail!("所选工作表已被删除");
    };
    let sides = [left, right];
    let mut plan = ReconcilePlan { keys_only: req.columns.is_empty(), ..Default::default() };
    let check = |i: usize| -> Result<()> {
        ensure!(i % CHECK_ROWS != 0 || !cancelled(), "已取消核对");
        Ok(())
    };

    let mut ids: FxHashMap<String, u32> = Default::default();
    let mut entries: Vec<Entry> = Vec::new();
    // 每张表的 (行, 关键字编号)；没有关键字的行编号为 NONE。
    let mut rows: [Vec<(u32, u32)>; 2] = Default::default();
    for (side, sh) in sides.into_iter().enumerate() {
        let range = data_rows(sh, &req.layouts[side]);
        let filled = filled_rows(sh, &req.layouts[side], &range);
        for (i, row) in range.enumerate() {
            check(i)?;
            if !filled[i] {
                continue;
            }
            plan.hidden[side] += usize::from(sh.hidden_rows.contains(&row));
            let cols = req.keys.iter().map(|k| side_of(k, side));
            let id = row_key(sh, row, cols).map_or(NONE, |key| {
                let next = entries.len() as u32;
                let id = *ids.entry(key).or_insert(next);
                if id == next {
                    entries.push(Entry { first: [NONE; 2], count: [0; 2] });
                }
                let entry = &mut entries[id as usize];
                if entry.count[side] == 0 {
                    entry.first[side] = row;
                }
                entry.count[side] += 1;
                id
            });
            rows[side].push((row, id));
        }
        plan.rows[side] = rows[side].len();
    }
    drop(ids);

    let mut dates: HashMap<u16, bool> = HashMap::new();
    let mut differences = Vec::new();
    // (问题, 哪张表, 行, 关键字编号)
    let mut leftovers: Vec<(Issue, usize, u32, u32)> = Vec::new();
    let limit = MAX_MARKS;
    #[cfg(test)]
    let limit = crate::capacity::expansion_cost::limit("reconcile.marks", limit);
    // 依次处理差异格、按 Issue 优先级排好的关键列和旧底色。即使颜色已正确，
    // 也要记住这个锚点，不能在后面的步骤将它改色或清空。每个 8×8 块只需一个位图。
    let mut seen: [FxHashMap<(u32, u32), u64>; 2] = Default::default();
    let ours = Issue::ALL.map(Issue::fill);
    let owned = sides.map(OwnedFills::live);
    let mut mark = |side: usize, row: u32, col: u32, issue: Option<Issue>| {
        if !writable[side] {
            return true;
        }
        let (row, col) = anchor(sides[side], row, col);
        let base = sides[side].style_of(row, col);
        let old = book.styles.get(base).fill;
        if issue.is_none()
            && (!old.is_some_and(|f| ours.contains(&f))
                || !owned[side].is_some_and(|p| p.points.binary_search(&(col, row)).is_ok()))
        {
            return true;
        }
        let block = seen[side].entry((row / 8, col / 8)).or_default();
        let bit = 1_u64 << ((row % 8) * 8 + col % 8);
        if *block & bit != 0 {
            return true;
        }
        *block |= bit;
        if old == issue.map(Issue::fill) {
            return true;
        }
        if plan.marks[0].len() + plan.marks[1].len() >= limit {
            return false;
        }
        #[cfg(test)]
        if issue.is_none() {
            crate::capacity::expansion_cost::add("reconcile.stale", 1);
        }
        plan.marks[side].push(Mark { row, col, base, issue });
        true
    };
    let mut fits = true;
    for (side, sh) in sides.into_iter().enumerate() {
        for (i, &(row, id)) in rows[side].iter().enumerate() {
            check(i)?;
            let name = || caption(book, sh, row, req.keys.iter().map(|k| side_of(k, side)));
            let entry = (id != NONE).then(|| &entries[id as usize]);
            let issue = match entry {
                None => {
                    plan.no_key[side] += 1;
                    Issue::NoKey
                }
                Some(e) if e.duplicated() => {
                    plan.duplicate[side] += 1;
                    if row == e.first[side] && (side == 0 || e.count[0] == 0) {
                        plan.duplicate_keys += 1;
                        if plan.duplicate_samples.len() < SAMPLES {
                            plan.duplicate_samples.push(name());
                        }
                    }
                    Issue::Duplicate
                }
                Some(e) if e.count[1 - side] == 0 => {
                    plan.single[side] += 1;
                    if plan.single_samples[side].len() < SAMPLES {
                        plan.single_samples[side].push(name());
                    }
                    Issue::Single
                }
                // 配上的记录在左表这一轮一起比完。
                Some(_) if side == 1 => continue,
                Some(e) => {
                    let other = e.first[1];
                    plan.paired += 1;
                    let mut differs = false;
                    for (column, &(lc, rc)) in req.columns.iter().enumerate() {
                        let (a, b) = (cell_value(left, row, lc), cell_value(right, other, rc));
                        let verdict = compare(&a, &b, req.tolerance, || {
                            [(left, row, lc), (right, other, rc)].into_iter().any(|(sh, r, c)| {
                                let (r, c) = anchor(sh, r, c);
                                let style = sh.style_of(r, c);
                                *dates.entry(style).or_insert_with(|| {
                                    is_date_format(&book.styles.get(style).format)
                                })
                            })
                        });
                        let gap = match verdict {
                            Verdict::Same => continue,
                            Verdict::Tolerated => {
                                plan.tolerated += 1;
                                continue;
                            }
                            Verdict::Differ(gap) => gap,
                        };
                        differs = true;
                        plan.different_cells += 1;
                        if fits {
                            fits = mark(0, row, lc, Some(Issue::Differ))
                                && mark(1, other, rc, Some(Issue::Differ));
                        }
                        if differences.len() <= MAX_RECORDS {
                            differences.push(Difference { rows: [row, other], column, gap });
                        }
                    }
                    if differs {
                        plan.differing += 1;
                        if plan.differing_samples.len() < SAMPLES {
                            plan.differing_samples.push(name());
                        }
                    }
                    continue;
                }
            };
            leftovers.push((issue, side, row, id));
        }
    }

    // 重复的按关键字放在一起，方便对着看。
    leftovers.sort_by_key(|&(issue, side, row, id)| match issue {
        Issue::Duplicate => (issue, id, side, row),
        _ => (issue, 0, side, row),
    });
    if fits && writable.contains(&true) {
        for (i, &(issue, side, row, _)) in leftovers.iter().enumerate() {
            check(i)?;
            fits = req.keys.iter().all(|key| mark(side, row, side_of(key, side), Some(issue)));
            if !fits {
                break;
            }
        }
        if fits && owned.iter().any(Option::is_some) {
            'stale: for side in 0..2 {
                if !writable[side] || owned[side].is_none() || rows[side].is_empty() {
                    continue;
                }
                let (first, last) = req.layouts[side].cols;
                for col in first..=last {
                    for (i, &(row, _)) in rows[side].iter().enumerate() {
                        check(i)?;
                        if !mark(side, row, col, None) {
                            fits = false;
                            break 'stale;
                        }
                    }
                }
            }
        }
    }
    if fits {
        for marks in &mut plan.marks {
            marks.sort_unstable_by_key(|m| (m.col, m.row));
        }
        for (side, marks) in plan.marks.iter().enumerate() {
            if !marks.is_empty() {
                let Some(next) = OwnedFills::next(sides[side], marks, &check)? else {
                    fits = false;
                    break;
                };
                plan.pending[side] = Some((sides[side].identity, next));
            }
        }
    }
    if !fits {
        plan.pending = Default::default();
        plan.marks_overflow = true;
        plan.marks = Default::default();
    }
    drop(seen);
    ensure!(!cancelled(), "已取消核对");
    plan.styles = book.styles.clone();
    if differences.len().max(leftovers.len()) > MAX_RECORDS {
        plan.reports_error =
            Some("差异太多，一张工作表放不下，请检查匹配列是否选对".into());
        return Ok(plan);
    }
    let mut writer = ReportWriter::new(book, sides, req, &mut plan.styles);
    let mut reports = Vec::new();
    if !differences.is_empty() {
        reports.push(writer.differences(&differences, &check)?);
    }
    if !leftovers.is_empty() {
        reports.push(writer.leftovers(&leftovers, &check)?);
    }
    plan.reports = reports;
    Ok(plan)
}

/// 在独立快照上核对。`room` 时按协作房间的上限整理结果表。右表来自另一个文件时只给左表标色。
pub fn plan_on_snapshot(
    snapshot: Snapshot,
    room: bool,
    sheets: [usize; 2],
    req: &ReconcileRequest,
    cancelled: &dyn Fn() -> bool,
) -> Result<ReconcilePlan> {
    plan_on_snapshot_with_marks(snapshot, room, sheets, req, true, cancelled)
}

/// 仅生成结果表时不读取旧底色。外部文件只参与比对，不占用原表的标色额度。
pub fn plan_on_snapshot_with_marks(
    snapshot: Snapshot,
    room: bool,
    sheets: [usize; 2],
    req: &ReconcileRequest,
    highlight: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<ReconcilePlan> {
    let writable = [highlight, highlight && snapshot.other.is_none()];
    let book = snapshot.settle()?;
    let mut plan = plan_with_marks(&book, sheets, req, writable, cancelled)?;
    if room {
        match crate::sheet_split::prepare_for_room(std::mem::take(&mut plan.reports)) {
            Ok(reports) => plan.reports = reports,
            Err(_) => {
                plan.reports_error = Some(format!(
                    "协作房间一次最多新增 {} 个单元格，核对结果放不下。可以少核对几列，或只在原表上标色",
                    crate::room_tx::MAX_SHEET_TAB_CELLS
                ));
            }
        }
    }
    Ok(plan)
}

/// 标色后的样式编号，只改底色。
pub fn mark_style(styles: &mut StyleTable, base: u16, issue: Option<Issue>) -> Result<u16> {
    let mut style = styles.get(base).clone();
    style.fill = issue.map(Issue::fill);
    style.fill_pattern = None;
    if styles.get(base) == &style {
        return Ok(base);
    }
    let id = styles.intern_derived(base, style.clone());
    ensure!(styles.get(id).fill == style.fill, "工作簿样式数量已达上限，没有写入");
    Ok(id)
}

struct Difference {
    rows: [u32; 2],
    column: usize,
    gap: Option<f64>,
}

struct ReportWriter<'a> {
    book: &'a Workbook,
    sides: [&'a Sheet; 2],
    req: &'a ReconcileRequest,
    styles: &'a mut StyleTable,
    /// 原样式编号 → 只保留数字格式的编号
    formats: HashMap<u16, u16>,
    header: u16,
    levels: [Vec<u32>; 2],
    issues: [u16; 4],
}

impl<'a> ReportWriter<'a> {
    fn new(
        book: &'a Workbook,
        sides: [&'a Sheet; 2],
        req: &'a ReconcileRequest,
        styles: &'a mut StyleTable,
    ) -> Self {
        let header = styles.intern(CellStyle {
            bold: true,
            fill: Some([242, 242, 242]),
            ..Default::default()
        });
        let issues = Issue::ALL
            .map(|i| styles.intern(CellStyle { fill: Some(i.fill()), ..Default::default() }));
        let levels = [0, 1].map(|side| {
            let layout = &req.layouts[side];
            layout.header.map(|h| {
                (crate::sheet_split::header_top(sides[side], layout, h)..=h).collect()
            }).unwrap_or_default()
        });
        Self { book, sides, req, styles, formats: HashMap::new(), header, levels, issues }
    }

    fn title(&self, side: usize, col: u32) -> String {
        let sh = self.sides[side];
        let text = crate::sheet_split::column_title(
            sh, &self.book.styles, self.book.date_system, &self.levels[side], col,
        );
        if text.is_empty() { format!("{} 列", crate::model::col_label(col)) } else { text }
    }

    fn format_only(&mut self, from: u16) -> u16 {
        let styles = &mut *self.styles;
        *self.formats.entry(from).or_insert_with(|| {
            let format = styles.get(from).format.clone();
            styles.intern(CellStyle { format, ..Default::default() })
        })
    }

    /// 抄一格原表的内容和数字格式。
    fn copy(&mut self, out: &mut Sheet, at: (u32, u32), side: usize, row: u32, col: u32) -> u16 {
        let sh = self.sides[side];
        let (r, c) = anchor(sh, row, col);
        let value = sh.value(r, c);
        if matches!(value, Value::Empty) {
            return 0;
        }
        let style = self.format_only(sh.style_of(r, c));
        out.set(at.0, at.1, Cell { value, formula: None });
        if style != 0 {
            out.set_style(at.0, at.1, style);
        }
        style
    }

    /// 建表头。`titles` 的第二项是列宽。
    fn sheet(&self, name: &str, titles: Vec<(String, f32)>) -> Sheet {
        let mut out = Sheet::new_blank(name);
        let mut widths = Vec::new();
        for (c, (title, width)) in titles.into_iter().enumerate() {
            out.set(0, c as u32, text_cell(title));
            out.set_style(0, c as u32, self.header);
            widths.push((c as u32, width));
        }
        out.cols.set_many(widths);
        out.freeze = Some((1, 0));
        // 没有这两个标记，保存时不会写出列宽和冻结。
        out.layout_dirty = true;
        out.freeze_dirty = true;
        out
    }

    fn width(&self, side: usize, col: u32) -> f32 {
        self.sides[side].cols.size(col).clamp(72.0, 280.0)
    }

    fn differences(
        &mut self,
        items: &[Difference],
        check: &dyn Fn(usize) -> Result<()>,
    ) -> Result<Sheet> {
        let req = self.req;
        let keys = req.keys.len() as u32;
        let mut titles: Vec<_> =
            req.keys.iter().map(|k| (self.title(0, k.0), self.width(0, k.0))).collect();
        let names = self.sides.map(|s| s.name.as_str());
        let wide = |pick: fn(&(u32, u32)) -> u32, side: usize| {
            req.columns.iter().map(|c| self.width(side, pick(c))).fold(96.0, f32::max)
        };
        titles.extend([
            ("不一致的列".to_owned(), 110.0),
            (format!("左表：{}", names[0]), wide(|c| c.0, 0)),
            (format!("右表：{}", names[1]), wide(|c| c.1, 1)),
            ("差额（左-右）".to_owned(), 120.0),
            ("左表行号".to_owned(), 84.0),
            ("右表行号".to_owned(), 84.0),
        ]);
        let mut out = self.sheet("核对差异", titles);
        let fields: Vec<_> = req
            .columns
            .iter()
            .map(|&(l, r)| {
                let (a, b) = (self.title(0, l), self.title(1, r));
                if a == b { a } else { format!("{a} / {b}") }
            })
            .collect();
        for (i, item) in items.iter().enumerate() {
            check(i)?;
            let at = i as u32 + 1;
            for (c, key) in req.keys.iter().enumerate() {
                self.copy(&mut out, (at, c as u32), 0, item.rows[0], key.0);
            }
            out.set(at, keys, text_cell(fields[item.column].as_str()));
            out.set_style(at, keys, self.issues[Issue::Differ as usize]);
            let (lc, rc) = req.columns[item.column];
            let ls = self.copy(&mut out, (at, keys + 1), 0, item.rows[0], lc);
            let rs = self.copy(&mut out, (at, keys + 2), 1, item.rows[1], rc);
            if let Some(gap) = item.gap {
                out.set(at, keys + 3, number(gap));
                let style = if ls != 0 { ls } else { rs };
                if style != 0 {
                    out.set_style(at, keys + 3, style);
                }
            }
            for side in 0..2 {
                out.set(at, keys + 4 + side as u32, number(f64::from(item.rows[side] + 1)));
            }
        }
        Ok(out)
    }

    fn leftovers(
        &mut self,
        items: &[(Issue, usize, u32, u32)],
        check: &dyn Fn(usize) -> Result<()>,
    ) -> Result<Sheet> {
        let req = self.req;
        let cols: Vec<_> = req.keys.iter().chain(&req.columns).copied().collect();
        let mut titles = vec![
            ("核对结果".to_owned(), 96.0),
            ("所在工作表".to_owned(), 120.0),
            ("行号".to_owned(), 64.0),
        ];
        titles.extend(cols.iter().map(|c| (self.title(0, c.0), self.width(0, c.0))));
        let mut out = self.sheet("核对未匹配", titles);
        for (i, &(issue, side, row, _)) in items.iter().enumerate() {
            check(i)?;
            let at = i as u32 + 1;
            let text = match (issue, side) {
                (Issue::Single, 0) => "仅左表有",
                (Issue::Single, _) => "仅右表有",
                (Issue::Duplicate, _) => "重复",
                _ => "匹配列为空",
            };
            out.set(at, 0, text_cell(text));
            out.set_style(at, 0, self.issues[issue as usize]);
            out.set(at, 1, text_cell(self.sides[side].name.as_str()));
            out.set(at, 2, number(f64::from(row + 1)));
            for (c, pair) in cols.iter().enumerate() {
                self.copy(&mut out, (at, 3 + c as u32), side, row, side_of(pair, side));
            }
        }
        Ok(out)
    }
}

fn number(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}

/// 右表里没有对应、因此不会核对的列名。
pub fn uncompared_titles(right: &[SplitColumn], req: &ReconcileRequest) -> Vec<String> {
    let compared: std::collections::HashSet<_> = req.keys.iter().chain(&req.columns).map(|p| p.1).collect();
    right
        .iter()
        .filter(|c| !c.title.is_empty() && !is_serial_title(&c.title))
        .filter(|c| !compared.contains(&c.col))
        .map(|c| c.title.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sheet_split::{columns, detect_layout};

    fn cell(text: &str) -> Cell {
        let value = match text.strip_prefix('\'') {
            Some(t) => Value::text(t),
            None => text.parse::<f64>().map_or_else(|_| Value::text(text), Value::Number),
        };
        Cell { value, formula: None }
    }

    fn sheet(name: &str, rows: &[&[&str]]) -> Sheet {
        let mut sh = Sheet::new(name);
        for (r, row) in rows.iter().enumerate() {
            for (c, text) in row.iter().enumerate().filter(|(_, t)| !t.is_empty()) {
                sh.set(r as u32, c as u32, cell(text));
            }
        }
        sh
    }

    fn book(left: &[&[&str]], right: &[&[&str]]) -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets = vec![sheet("账面", left), sheet("银行", right)];
        wb
    }

    fn request(wb: &Workbook, keys: &[(u32, u32)], cols: &[(u32, u32)]) -> ReconcileRequest {
        ReconcileRequest {
            layouts: [0, 1].map(|i| detect_layout(&wb.sheets[i], (0, 0)).unwrap()),
            keys: keys.to_vec(),
            columns: cols.to_vec(),
            tolerance: 0.0,
        }
    }

    fn run(wb: &Workbook, req: &ReconcileRequest) -> ReconcilePlan {
        plan_reconcile(wb, [0, 1], req, &|| false).unwrap()
    }

    fn line(sh: &Sheet, row: u32) -> Vec<String> {
        let last = sh.used_bounds().unwrap().3;
        (0..=last).map(|c| sh.value(row, c).display()).collect()
    }

    fn marks(plan: &ReconcilePlan, side: usize) -> Vec<(u32, u32, Option<Issue>)> {
        plan.marks[side].iter().map(|m| (m.row, m.col, m.issue)).collect()
    }

    #[test]
    fn reconcile_lists_every_kind_of_problem_without_stopping_at_duplicates() {
        let wb = book(
            &[
                &["单号", "客户", "金额"],
                &["'001", "甲", "35"],
                &["'002", "乙", "10"],
                &["'003", "丙", "7"],
                &["'004", "丁", "8"],
                &["'004", "丁", "9"],
                &["", "无单号", "5"],
                &[],
                &["合计", "", "74"],
            ],
            &[
                &["金额", "单号", "客户"],
                &["36", "'001", "甲 "],
                &["10", "'002", "乙"],
                &["8", "'004", "丁"],
                &["42", "'005", "戊"],
            ],
        );
        let plan = run(&wb, &request(&wb, &[(0, 1)], &[(1, 2), (2, 0)]));
        assert_eq!((plan.rows, plan.paired, plan.differing), ([6, 4], 2, 1), "合计行不参与");
        assert_eq!((plan.single, plan.duplicate, plan.no_key), ([1, 1], [2, 1], [1, 0]));
        assert_eq!(plan.issues(), 7);
        assert_eq!(plan.duplicate_samples, ["004"]);
        assert_eq!(plan.single_samples, [vec!["003".to_owned()], vec!["005".to_owned()]]);

        let [diff, left] = &plan.reports[..] else { panic!("{:?}", plan.reports.len()) };
        assert_eq!(diff.used_bounds().unwrap().2, 1, "尾随空格不算不同");
        assert_eq!(line(diff, 0)[..5], ["单号", "不一致的列", "左表：账面", "右表：银行", "差额（左-右）"]);
        assert_eq!(line(diff, 1), ["001", "金额", "35", "36", "-1", "2", "2"]);
        assert_eq!(line(left, 0), ["核对结果", "所在工作表", "行号", "单号", "客户", "金额"]);
        let rows: Vec<_> = (1..=left.used_bounds().unwrap().2).map(|r| line(left, r)).collect();
        assert_eq!(
            rows,
            [
                ["仅左表有", "账面", "4", "003", "丙", "7"],
                ["仅右表有", "银行", "5", "005", "戊", "42"],
                ["重复", "账面", "5", "004", "丁", "8"],
                ["重复", "账面", "6", "004", "丁", "9"],
                ["重复", "银行", "4", "004", "丁", "8"],
                ["匹配列为空", "账面", "7", "", "无单号", "5"],
            ]
        );
        assert_eq!(
            marks(&plan, 0),
            [
                (3, 0, Some(Issue::Single)),
                (4, 0, Some(Issue::Duplicate)),
                (5, 0, Some(Issue::Duplicate)),
                (6, 0, Some(Issue::NoKey)),
                (1, 2, Some(Issue::Differ)),
            ]
        );
        assert_eq!(
            marks(&plan, 1),
            [(1, 0, Some(Issue::Differ)), (3, 1, Some(Issue::Duplicate)), (4, 1, Some(Issue::Single))]
        );
    }

    #[test]
    fn reconcile_several_key_columns_pair_rows_that_one_column_cannot() {
        let wb = book(
            &[&["日期", "单号", "金额"], &["45001", "1", "5"], &["45002", "1", "6"]],
            &[&["日期", "单号", "金额"], &["45002", "'1", "6"], &["45001", "'1", "5"]],
        );
        let one = run(&wb, &request(&wb, &[(1, 1)], &[(2, 2)]));
        assert_eq!((one.paired, one.duplicate), (0, [2, 2]));
        let two = run(&wb, &request(&wb, &[(0, 0), (1, 1)], &[(2, 2)]));
        assert_eq!((two.paired, two.issues(), two.mark_count()), (2, 0, 0));
        assert!(two.reports.is_empty());
    }

    #[test]
    fn reconcile_tolerance_covers_amounts_but_never_dates_text_or_errors() {
        let num = |n| Value::Number(n);
        let check = |a: &Value, b: &Value, tol| compare(a, b, tol, || false);
        assert_eq!(check(&num(0.1 + 0.2), &num(0.3), 0.0), Verdict::Same);
        assert_eq!(check(&num(100.01), &num(100.0), 0.0), Verdict::Differ(Some(0.01)));
        assert_eq!(check(&num(100.01), &num(100.0), 0.01), Verdict::Tolerated);
        assert_eq!(check(&num(100.02), &num(100.0), 0.01), Verdict::Differ(Some(0.02)));
        // 长编号差一位也要查出来。
        assert_eq!(check(&num(1e14 + 1.0), &num(1e14), 0.0), Verdict::Differ(Some(1.0)));
        assert_eq!(check(&num(1234.5), &Value::text(" 1,234.50 "), 0.0), Verdict::Same);
        assert_eq!(check(&Value::text("-1,000"), &num(-1000.0), 0.0), Verdict::Same);
        for text in ["001", "1,23", "1e3", "12,3456", "", "."] {
            assert_eq!(text_number(text), None, "{text}");
        }
        assert_eq!(check(&num(1.0), &Value::text("001"), 5.0), Verdict::Differ(None));
        assert_eq!(check(&Value::Empty, &Value::text("  "), 0.0), Verdict::Same);
        assert_eq!(check(&Value::Empty, &num(0.0), 5.0), Verdict::Differ(None), "空白不等于 0");
        assert_eq!(check(&Value::text("a"), &Value::text("A"), 0.0), Verdict::Differ(None));
        let error = Value::Error(crate::formula::ErrKind::Na);
        assert_eq!(check(&error, &error.clone(), 9.0), Verdict::Differ(None));

        let mut wb = book(
            &[&["编号", "到期", "金额"], &["1", "45001", "10.01"]],
            &[&["编号", "到期", "金额"], &["1", "45002", "10"]],
        );
        let date = wb.styles.intern(CellStyle { format: "yyyy-mm-dd".into(), ..Default::default() });
        wb.sheets[1].set_style(1, 1, date);
        let mut req = request(&wb, &[(0, 0)], &[(1, 1), (2, 2)]);
        req.tolerance = 1.0;
        let plan = run(&wb, &req);
        assert_eq!((plan.different_cells, plan.tolerated), (1, 1), "差一天不能算误差");
        let report = &plan.reports[0];
        assert_eq!(report.value(1, 1).display(), "到期");
        assert_eq!(report.value(1, 4), Value::Empty, "日期不写差额");
        assert_eq!(
            format_cell_display(report, &plan.styles, wb.date_system, 1, 3),
            "2023-03-17",
            "结果表沿用原来的日期格式"
        );
    }

    #[test]
    fn reconcile_again_clears_only_the_colors_it_left_behind() {
        let mut wb = book(
            &[&["编号", "金额", "备注"], &["1", "5", "x"], &["2", "6", "y"]],
            &[&["编号", "金额"], &["1", "4"], &["2", "6"]],
        );
        let own = wb.styles.intern(CellStyle {
            fill: Some([1, 2, 3]),
            bold: true,
            ..Default::default()
        });
        wb.sheets[0].set_style(1, 1, own);
        wb.sheets[0].set_style(1, 2, own);
        let req = request(&wb, &[(0, 0)], &[(1, 1)]);
        let paint = |wb: &mut Workbook, plan: &ReconcilePlan| {
            for side in 0..2 {
                for m in &plan.marks[side] {
                    let id = mark_style(&mut wb.styles, m.base, m.issue).unwrap();
                    wb.sheets[side].set_style(m.row, m.col, id);
                }
            }
            wb.acknowledge_local_marks(&plan, [0, 1]);
        };
        let plan = run(&wb, &req);
        assert_eq!(plan.mark_count(), 2);
        paint(&mut wb, &plan);
        let shown = |wb: &Workbook, r, c| wb.styles.get(wb.sheets[0].style_of(r, c)).clone();
        assert_eq!(shown(&wb, 1, 1).fill, Some(Issue::Differ.fill()));
        assert!(shown(&wb, 1, 1).bold, "只改底色");
        assert_eq!(run(&wb, &req).mark_count(), 0, "已经标好的不重复写");

        wb.sheets[1].set(1, 1, cell("5"));
        let plan = run(&wb, &req);
        assert_eq!((plan.issues(), marks(&plan, 0)), (0, vec![(1, 1, None)]));
        paint(&mut wb, &plan);
        assert_eq!(shown(&wb, 1, 1).fill, None);
        assert_eq!(shown(&wb, 1, 2).fill, Some([1, 2, 3]), "用户自己的底色不动");
        assert_eq!(run(&wb, &req).mark_count(), 0);
    }

    #[test]
    fn reconcile_handles_merges_hidden_rows_and_bad_requests() {
        let mut wb = book(
            &[&["部门", "姓名", "金额"], &["市场", "甲", "1"], &["", "乙", "2"], &["研发", "甲", "3"]],
            &[&["部门", "姓名", "金额"], &["市场", "甲", "9"], &["市场", "乙", "9"], &["研发", "甲", "3"]],
        );
        wb.sheets[0].merges.push((1, 0, 2, 0));
        wb.sheets[0].merges.push((1, 2, 2, 2));
        wb.sheets[0].hidden_rows.insert(3);
        let req = request(&wb, &[(0, 0), (1, 1)], &[(2, 2)]);
        let plan = run(&wb, &req);
        assert_eq!((plan.paired, plan.differing, plan.hidden), (3, 2, [1, 0]));
        assert_eq!(marks(&plan, 0), [(1, 2, Some(Issue::Differ))], "合并单元格只标一次");
        assert_eq!(marks(&plan, 1).len(), 2);

        let columns = columns(&wb.sheets[1], &wb.styles, wb.date_system, &req.layouts[1]);
        let none = ReconcileRequest { columns: vec![], ..req.clone() };
        assert_eq!(uncompared_titles(&columns, &none), ["金额"]);
        assert_eq!(run(&wb, &none).issues(), 0, "只看有没有对应记录");

        let fails = |sheets, req: &ReconcileRequest| {
            plan_reconcile(&wb, sheets, req, &|| false).unwrap_err().to_string()
        };
        assert!(fails([0, 0], &req).contains("两张不同"));
        assert!(fails([0, 5], &req).contains("已被删除"));
        assert!(fails([0, 1], &ReconcileRequest { keys: vec![], ..req.clone() }).contains("匹配"));
        let bad = ReconcileRequest { tolerance: f64::NAN, ..req.clone() };
        assert!(fails([0, 1], &bad).contains("误差"));
        let stopped = plan_reconcile(&wb, [0, 1], &req, &|| true).unwrap_err().to_string();
        assert!(stopped.contains("已取消"));
    }

    #[test]
    fn reconcile_uses_fresh_results_and_explains_the_room_limit() {
        let mut wb = book(&[&["编号", "金额"], &["1", "0"]], &[&["编号", "金额"], &["1", "3"]]);
        wb.sheets[0].set(1, 1, Cell { value: Value::Number(0.0), formula: Some("1+2".into()) });
        let req = request(&wb, &[(0, 0)], &[(1, 1)]);
        let go = |wb: &Workbook, recalc, room| {
            plan_on_snapshot(Snapshot { book: wb.clone(), recalc, other: None }, room, [0, 1], &req, &|| false).unwrap()
        };
        assert_eq!(go(&wb, false, false).issues(), 1);
        assert_eq!(go(&wb, true, true).issues(), 0);

        let rows = 60_000;
        for side in 0..2 {
            for r in 1..=rows {
                wb.sheets[side].set(r, 0, cell(&(r + side as u32 * rows).to_string()));
                wb.sheets[side].set(r, 1, cell("1"));
            }
        }
        let mut req = req.clone();
        req.layouts = [0, 1].map(|i| detect_layout(&wb.sheets[i], (0, 0)).unwrap());
        let plan =
            plan_on_snapshot(Snapshot { book: wb.clone(), recalc: false, other: None }, true, [0, 1], &req, &|| false).unwrap();
        assert_eq!(plan.single, [rows as usize; 2]);
        assert!(plan.reports.is_empty());
        assert!(plan.reports_error.unwrap().contains("协作房间"));
        assert_eq!(plan.marks[0].len(), rows as usize, "仍然可以标色");
    }

    #[test]
    fn reconcile_settle_marks_clears_stale_mark_on_merge_anchor_once() {
        // Vertical merge C2:C3 (rows 1..=2, col 2) previously marked as Differ on anchor (1, 2).
        let mut wb = book(
            &[&["部门", "姓名", "金额"], &["市场", "甲", "10"], &["", "乙", ""], &["研发", "丙", "30"]],
            &[&["部门", "姓名", "金额"], &["市场", "甲", "99"], &["市场", "乙", "99"], &["研发", "丙", "30"]],
        );
        wb.sheets[0].merges.push((1, 0, 2, 0));
        wb.sheets[0].merges.push((1, 2, 2, 2));
        let req = request(&wb, &[(0, 0), (1, 1)], &[(2, 2)]);

        // First reconcile: C2:C3 differs -> marks anchor (1, 2) once.
        let plan1 = run(&wb, &req);
        assert_eq!(marks(&plan1, 0), [(1, 2, Some(Issue::Differ))]);
        let marked_sid = mark_style(&mut wb.styles, 0, Some(Issue::Differ)).unwrap();
        wb.sheets[0].set_style(1, 2, marked_sid);
        // Only the left side was painted in this fixture.
        wb.acknowledge_local_marks(&plan1, [0, usize::MAX]);

        // Re-reconcile while still differing: anchor already has Differ fill -> no-op (must NOT emit stale clear for slave (2, 2)).
        let plan_same = run(&wb, &req);
        assert!(marks(&plan_same, 0).is_empty(), "anchor already marked and slave must not clear it: {:?}", plan_same.marks[0]);

        // Fix right sheet so both rows match left sheet's merged value 10.
        wb.sheets[1].set(1, 2, cell("10"));
        wb.sheets[1].set(2, 2, cell("10"));
        let plan2 = run(&wb, &req);
        assert_eq!(
            marks(&plan2, 0),
            [(1, 2, None)],
            "resolved merge must emit exactly one stale clear on anchor (1, 2), deduplicated across rows 1..=2"
        );

        // Even when only the slave row (row 2) is visible because row 1 is filter-hidden,
        // settle_marks must still resolve the anchor (1, 2) and clear its stale mark.
        wb.sheets[0].hidden_rows.insert(1);
        let plan3 = run(&wb, &req);
        assert_eq!(
            marks(&plan3, 0),
            [(1, 2, None)],
            "slave row alone must still resolve anchor (1, 2) to clear stale mark"
        );
    }
}

#[cfg(test)]
mod final_mark_tests {
    use super::*;
    use crate::capacity::expansion_cost::observe;
    use crate::sheet_split::detect_layout;

    fn pair() -> Workbook {
        let mut w = Workbook::new_blank();
        w.sheets = vec![Sheet::new("左"), Sheet::new("右")];
        for sh in &mut w.sheets {
            sh.set(0, 0, text_cell("ID"));
            sh.set(0, 1, text_cell("金额"));
            sh.set(0, 11, text_cell("备注"));
            for row in 1..=10 {
                sh.set(row, 0, Cell { value: Value::Number(row as f64), formula: None });
                sh.set(row, 1, Cell { value: Value::Number(23.0), formula: None });
            }
        }
        w
    }

    fn plan(w: &Workbook, limit: usize) -> (ReconcilePlan, usize) {
        let req = ReconcileRequest {
            layouts: [0, 1].map(|i| detect_layout(&w.sheets[i], (0, 0)).unwrap().with_header(Some(0))),
            keys: vec![(0, 0)],
            columns: vec![(1, 1)],
            tolerance: 0.0,
        };
        let (p, cost) =
            observe(Some(("reconcile.marks", limit)), || plan_reconcile(w, [0, 1], &req, &|| false).unwrap());
        let stale = cost.get("reconcile.stale");
        eprintln!(
            "limit={limit} paired={} kept={} stale={stale} overflow={} reports={}",
            p.paired,
            p.mark_count(),
            p.marks_overflow,
            p.reports.len()
        );
        assert_eq!(p.paired, 10);
        (p, stale)
    }

    #[test]
    fn stale_marks_share_the_final_budget_across_sheets_and_keep_reports_available() {
        let mut w = pair();
        let sid = w.styles.intern(CellStyle { fill: Some(Issue::Differ.fill()), ..Default::default() });
        let other = w.styles.intern(CellStyle { fill: Some([1, 2, 3]), ..Default::default() });
        w.sheets[0].row_styles.set_range(1, 10, other);
        let (plain, _) = plan(&w, 1);
        assert_eq!((plain.mark_count(), plain.marks_overflow), (0, false));
        for sh in &mut w.sheets {
            sh.row_styles.set_range(1, 5, sid);
        }
        // Matching inherited color alone cannot authorize any erasure.
        let (unowned, _) = plan(&w, 120);
        assert_eq!((unowned.mark_count(), unowned.marks_overflow), (0, false));
        for sh in &mut w.sheets {
            let previous = (0..12).flat_map(|c| (1..=5).map(move |r| (c, r))).collect();
            OwnedFills::install(sh, std::sync::Arc::new(previous));
        }
        let (exact, recorded) = plan(&w, 120);
        assert_eq!((exact.issues(), exact.mark_count(), exact.marks_overflow), (0, 120, false));
        assert_eq!(recorded, 120);
        let (one_more, _) = plan(&w, 119);
        let (early, attempted) = plan(&w, 18);
        w.sheets[1].set(6, 1, Cell { value: Value::Number(60.0), formula: None });
        let (reports, _) = plan(&w, 120);
        assert_eq!(reports.issues(), 1);
        assert!(reports.reports_error.is_none() && !reports.reports.is_empty());
        assert!(one_more.marks_overflow && one_more.mark_count() <= 119);
        assert!(early.marks_overflow && early.mark_count() <= 18 && attempted <= 19);
        assert!(reports.marks_overflow && reports.mark_count() <= 120);
    }

    #[test]
    fn repeated_merge_anchors_and_already_correct_fills_are_not_extra_changes() {
        let mut w = pair();
        let sid = w.styles.intern(CellStyle { fill: Some(Issue::Differ.fill()), ..Default::default() });
        w.sheets[0].merges.push((2, 3, 2, 6));
        w.sheets[0].set_style(2, 3, sid);
        assert_eq!(
            plan(&w, 1).0.mark_count(),
            0,
            "an unowned matching tint is kept"
        );
        OwnedFills::install(&mut w.sheets[0], std::sync::Arc::new(vec![(3, 2)]));
        let (merged, _) = plan(&w, 1);
        assert_eq!((merged.mark_count(), merged.marks_overflow), (1, false));
        let mark = &merged.marks[0][0];
        assert_eq!((mark.row, mark.col, mark.issue), (2, 3, None));

        let mut w = pair();
        let sid = w.styles.intern(CellStyle { fill: Some(Issue::Differ.fill()), ..Default::default() });
        w.sheets[0].set_style(1, 1, sid);
        w.sheets[1].set(1, 1, Cell { value: Value::Number(45.0), formula: None });
        let (different, _) = plan(&w, 1);
        assert_eq!((different.issues(), different.mark_count(), different.marks_overflow), (1, 1, false));
        assert!(different.marks[0].is_empty());
        assert_eq!(different.marks[1][0].issue, Some(Issue::Differ));
    }
}
