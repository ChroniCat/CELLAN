//! 审计记录的坐标对齐与归属辅助。
//!
//! 审计差分按「上次落盘基线 ↔ 当前工作簿」逐坐标比较。插删行列会让后续数据整体换位，
//! 直接比较会把没动过的数据全部算成“被修改”。本模块负责：
//! - 在差分前把基线按同样的插删行列操作平移（[`align_baseline`]）；
//! - 在查询单格历史时沿提交链反推坐标（[`CellLineage`]），使历史跟着数据走；
//! - 在单次提交的明细名额内按人公平分配（[`KeptCellSelector`]）。

use crate::audit::{AuditAuthor, AuditBulkOp, AuditCellChange, AuditColdArchive, AuditCommit, AuditSnap, MAX_COMMIT_CELLS};
use crate::model::{cell_name, col_label, Workbook};
use crate::structural::Structural;
use anyhow::{Context, Result};
use flate2::{read::DeflateDecoder, write::DeflateEncoder, Compression};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::io::Read;
use std::sync::Arc;

/// 插删行列在提交中的事件类别（旧版本已写入文件，不可改名）。
pub const KIND_STRUCTURAL: &str = "结构变更";
/// 明细名额用尽后的按人汇总事件类别（旧版本已写入文件，不可改名）。
pub const KIND_OVERFLOW: &str = "批量截断摘要";

/// 删除行列时摘要中附带的被删内容样本数。
const DELETED_SAMPLE_CELLS: usize = 3;
const DELETED_SAMPLE_CHARS: usize = 16;

// ---------------------------------------------------------------------------
// 插删行列：摘要解析与坐标映射
// ---------------------------------------------------------------------------

fn parse_col_label(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 3 {
        return None;
    }
    let mut v = 0u32;
    for b in s.bytes() {
        if !b.is_ascii_uppercase() {
            return None;
        }
        v = v * 26 + u32::from(b - b'A' + 1);
    }
    (v <= crate::sync::MAX_COLS).then(|| v - 1)
}

/// 从 `Structural::label()` 写入的摘要还原结构操作；摘要后可附带补充说明。
/// 「合并区域变更」等同类别但不移动坐标的摘要返回 `None`。
pub fn parse_structural_summary(summary: &str) -> Option<Structural> {
    let (insert, rest) = if let Some(r) = summary.strip_prefix("插入 ") {
        (true, r)
    } else {
        (false, summary.strip_prefix("删除 ")?)
    };
    let (n, rest) = rest.split_once(' ')?;
    let n: u32 = n.parse().ok().filter(|n| *n > 0)?;
    let (rows, rest) = if let Some(r) = rest.strip_prefix("行（第 ") {
        (true, r)
    } else {
        (false, rest.strip_prefix("列（第 ")?)
    };
    let (pos, tail) = rest.split_once(' ')?;
    let unit = if rows { "行" } else { "列" };
    let tail = tail.strip_prefix(unit)?;
    let tail = if insert { tail } else { tail.strip_prefix('起')? };
    tail.strip_prefix('）')?;
    let at = if rows {
        pos.parse::<u32>().ok()?.checked_sub(1)?
    } else {
        parse_col_label(pos)?
    };
    Some(match (rows, insert) {
        (true, true) => Structural::InsertRows { at, n },
        (true, false) => Structural::DeleteRows { at, n },
        (false, true) => Structural::InsertCols { at, n },
        (false, false) => Structural::DeleteCols { at, n },
    })
}

/// 由操作后的坐标反推操作前的坐标；落在新插入行列内的格子此前不存在，返回 `None`。
pub fn invert_structural_coord(row: u32, col: u32, op: &Structural) -> Option<(u32, u32)> {
    let ins = |v: u32, at: u32, n: u32| {
        if v < at {
            Some(v)
        } else if v < at.saturating_add(n) {
            None
        } else {
            Some(v - n)
        }
    };
    let del = |v: u32, at: u32, n: u32| if v < at { v } else { v.saturating_add(n) };
    match *op {
        Structural::InsertRows { at, n } => ins(row, at, n).map(|r| (r, col)),
        Structural::DeleteRows { at, n } => Some((del(row, at, n), col)),
        Structural::InsertCols { at, n } => ins(col, at, n).map(|c| (row, c)),
        Structural::DeleteCols { at, n } => Some((row, del(col, at, n))),
    }
}

/// 结构操作的反操作（撤销一次已落盘的插删时登记）。
pub fn inverse_structural(op: &Structural) -> Structural {
    match *op {
        Structural::InsertRows { at, n } => Structural::DeleteRows { at, n },
        Structural::DeleteRows { at, n } => Structural::InsertRows { at, n },
        Structural::InsertCols { at, n } => Structural::DeleteCols { at, n },
        Structural::DeleteCols { at, n } => Structural::InsertCols { at, n },
    }
}

const ROW_BANDS_PREFIX: &str = "rows1;";

/// Many separate rows deleted by one step, or put back by its undo. Written as one record:
/// one record per band would make the signed log grow with every filtered deletion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowBands {
    insert: bool,
    /// Ascending closed bands, numbered as in the table that still contains the rows.
    bands: Arc<[(u32, u32)]>,
    /// Rows in all bands before each band, then the total.
    before: Arc<[u32]>,
}

impl RowBands {
    /// `None` unless the bands are ascending, separate and inside the sheet.
    fn new(insert: bool, bands: Vec<(u32, u32)>) -> Option<Self> {
        let mut before = Vec::with_capacity(bands.len() + 1);
        let (mut total, mut next) = (0u32, 0u32);
        for &(a, b) in &bands {
            if a < next || b < a || b >= crate::sync::MAX_ROWS {
                return None;
            }
            before.push(total);
            total += b - a + 1;
            next = b + 1;
        }
        before.push(total);
        (!bands.is_empty()).then(|| Self { insert, bands: bands.into(), before: before.into() })
    }

    fn holds(&self, row: u32) -> bool {
        let i = self.bands.partition_point(|b| b.1 < row);
        self.bands.get(i).is_some_and(|b| b.0 <= row)
    }

    fn without(&self, row: u32) -> Option<u32> {
        let i = self.bands.partition_point(|b| b.1 < row);
        (!self.holds(row)).then(|| row - self.before[i])
    }

    fn with(&self, row: u32) -> u32 {
        let (mut lo, mut hi) = (0, self.bands.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.bands[mid].0 - self.before[mid] <= row {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        row.saturating_add(self.before[lo])
    }

    fn rows(&self) -> u32 {
        self.before[self.bands.len()]
    }

    fn encode(&self) -> String {
        use std::fmt::Write as _;
        let mut out = format!("{ROW_BANDS_PREFIX}{};", if self.insert { "ins" } else { "del" });
        for (i, (a, b)) in self.bands.iter().enumerate() {
            let sep = if i == 0 { "" } else { "," };
            let _ = if a == b { write!(out, "{sep}{a}") } else { write!(out, "{sep}{a}-{b}") };
        }
        out
    }

    fn decode(text: &str) -> Option<Self> {
        let (kind, list) = text.strip_prefix(ROW_BANDS_PREFIX)?.split_once(';')?;
        let insert = match kind {
            "ins" => true,
            "del" => false,
            _ => return None,
        };
        let bands = list
            .split(',')
            .map(|item| {
                let (a, b) = item.split_once('-').unwrap_or((item, item));
                Some((a.parse().ok()?, b.parse().ok()?))
            })
            .collect::<Option<Vec<_>>>()?;
        Self::new(insert, bands)
    }
}

/// One recorded insertion or deletion of rows or columns.
#[derive(Clone, Debug, PartialEq)]
pub enum AxisStep {
    One(Structural),
    Rows(RowBands),
}

impl From<Structural> for AxisStep {
    fn from(op: Structural) -> Self {
        Self::One(op)
    }
}

impl AxisStep {
    pub fn delete_rows(bands: Vec<(u32, u32)>) -> Option<Self> {
        RowBands::new(false, bands).map(Self::Rows)
    }

    /// Where a cell is after this step; `None` if the step deletes it.
    pub fn map(&self, row: u32, col: u32) -> Option<(u32, u32)> {
        match self {
            Self::One(op) => crate::sync::shift_structural_coord(row, col, op),
            Self::Rows(b) if b.insert => {
                Some((b.with(row), col)).filter(|(r, _)| *r < crate::sync::MAX_ROWS)
            }
            Self::Rows(b) => b.without(row).map(|r| (r, col)),
        }
    }

    /// Where a cell was before this step; `None` if the step inserted it.
    pub fn unmap(&self, row: u32, col: u32) -> Option<(u32, u32)> {
        match self {
            Self::One(op) => invert_structural_coord(row, col, op),
            Self::Rows(b) if b.insert => b.without(row).map(|r| (r, col)),
            Self::Rows(b) => Some((b.with(row), col)),
        }
    }

    pub fn inverse(&self) -> Self {
        match self {
            Self::One(op) => Self::One(inverse_structural(op)),
            Self::Rows(b) => Self::Rows(RowBands { insert: !b.insert, ..b.clone() }),
        }
    }

    /// Whether this step deletes the given cell.
    pub fn deletes(&self, row: u32, col: u32) -> bool {
        match self {
            Self::One(Structural::DeleteRows { .. } | Structural::DeleteCols { .. }) => {
                self.map(row, col).is_none()
            }
            Self::One(_) => false,
            Self::Rows(b) => !b.insert && b.holds(row),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::One(op) => op.label(),
            Self::Rows(b) => format!(
                "{} {} 行（共 {} 段）",
                if b.insert { "插入" } else { "删除" },
                b.rows(),
                b.bands.len()
            ),
        }
    }

    /// Text for the record's `range_digest`; a single step is fully described by its summary.
    pub(crate) fn digest(&self) -> String {
        match self {
            Self::One(_) => String::new(),
            Self::Rows(b) => b.encode(),
        }
    }

    pub fn of_record(b: &AuditBulkOp) -> Option<Self> {
        if b.kind != KIND_STRUCTURAL {
            return None;
        }
        RowBands::decode(&b.range_digest)
            .map(Self::Rows)
            .or_else(|| parse_structural_summary(&b.summary).map(Self::One))
    }
}

fn commit_structural_ops(c: &AuditCommit, si: u16) -> impl DoubleEndedIterator<Item = AxisStep> + '_ {
    c.bulk_ops.iter().filter(move |b| b.sheet_idx == si).filter_map(AxisStep::of_record)
}

/// 沿提交链由新到旧追踪一个格子。每个提交内的单元格坐标以该提交完成插删行列后为准。
pub struct CellLineage {
    si: u16,
    pos: Option<(u32, u32)>,
}

impl CellLineage {
    pub fn new(si: u16, row: u32, col: u32) -> Self {
        Self { si, pos: Some((row, col)) }
    }

    /// 该格在 `c` 中的修改，并把追踪坐标退回到 `c` 之前。返回 `None` 且
    /// [`Self::is_finished`] 为真时，表示格子由更新的插入产生，更早没有历史。
    pub fn step_back<'a>(&mut self, c: &'a AuditCommit) -> Option<&'a AuditCellChange> {
        let (row, col) = self.pos?;
        let hit = c
            .cells
            .iter()
            .find(|ch| ch.sheet_idx == self.si && ch.row == row && ch.col == col);
        self.pos = commit_structural_ops(c, self.si)
            .rev()
            .try_fold((row, col), |(r, k), op| op.unmap(r, k));
        hit
    }

    pub fn is_finished(&self) -> bool {
        self.pos.is_none()
    }
}

/// 把某次提交中的坐标沿之后的提交（由旧到新）推到最新；途中被删除则返回 `None`。
pub fn map_coord_forward<'a>(
    later_commits: impl Iterator<Item = &'a AuditCommit>,
    si: u16,
    row: u32,
    col: u32,
) -> Option<(u32, u32)> {
    let mut pos = (row, col);
    for c in later_commits {
        for op in commit_structural_ops(c, si) {
            pos = op.map(pos.0, pos.1)?;
        }
    }
    Some(pos)
}

// ---------------------------------------------------------------------------
// 差分前的基线对齐
// ---------------------------------------------------------------------------

pub struct AlignedBaseline<'a> {
    pub workbook: Cow<'a, Workbook>,
    /// 与 `structural_ops` 一一对应的摘要补充说明（被删内容样本），可为空串。
    pub notes: Vec<String>,
}

enum AlignStep {
    One(Structural),
    /// 互不相邻的多段删行，坐标为整批删除前的闭区间，由下到上存放。
    DeleteRowBands(Vec<(u32, u32)>),
}

type Rect = (u32, u32, u32, u32);

/// What one recorded operation removes, in the coordinates its whole step starts from.
struct Removed<'a> {
    op: usize,
    author: &'a AuditAuthor,
    rects: Vec<Rect>,
}

impl<'a> Removed<'a> {
    /// Operations of one person that join into one step share a note; another person gets their own.
    fn add(parts: &mut Vec<Self>, op: usize, author: &'a AuditAuthor, rects: Vec<Rect>) {
        match parts.last_mut() {
            Some(last) if last.author == author => {
                last.op = op;
                last.rects.extend(rects);
            }
            _ => parts.push(Self { op, author, rects }),
        }
    }
}

/// The part of `op` that `prev`, already joined with it into one step, does not remove itself.
fn joined_rects(prev: &Structural, op: &Structural) -> Vec<Rect> {
    let split = |at: u32, n: u32, b: u32, m: u32| {
        let above = at.saturating_sub(b).min(m);
        [(b, above), (at.saturating_add(n), m - above)].into_iter().filter(|(_, n)| *n > 0)
    };
    match (prev, op) {
        (Structural::DeleteRows { at, n }, Structural::DeleteRows { at: b, n: m }) => split(*at, *n, *b, *m)
            .flat_map(|(at, n)| deleted_rects(&Structural::DeleteRows { at, n }))
            .collect(),
        (Structural::DeleteCols { at, n }, Structural::DeleteCols { at: b, n: m }) => split(*at, *n, *b, *m)
            .flat_map(|(at, n)| deleted_rects(&Structural::DeleteCols { at, n }))
            .collect(),
        _ => Vec::new(),
    }
}

fn merge_ops(a: &Structural, b: &Structural) -> Option<Structural> {
    use Structural as S;
    let ins = |a: u32, n: u32, b: u32, m: u32| (b >= a && b <= a.saturating_add(n)).then(|| (a, n.saturating_add(m)));
    let del = |a: u32, n: u32, b: u32, m: u32| (b <= a && a <= b.saturating_add(m)).then(|| (b, n.saturating_add(m)));
    match (a, b) {
        (S::InsertRows { at, n }, S::InsertRows { at: b, n: m }) => {
            ins(*at, *n, *b, *m).map(|(at, n)| S::InsertRows { at, n })
        }
        (S::InsertCols { at, n }, S::InsertCols { at: b, n: m }) => {
            ins(*at, *n, *b, *m).map(|(at, n)| S::InsertCols { at, n })
        }
        (S::DeleteRows { at, n }, S::DeleteRows { at: b, n: m }) => {
            del(*at, *n, *b, *m).map(|(at, n)| S::DeleteRows { at, n })
        }
        (S::DeleteCols { at, n }, S::DeleteCols { at: b, n: m }) => {
            del(*at, *n, *b, *m).map(|(at, n)| S::DeleteCols { at, n })
        }
        _ => None,
    }
}

fn deleted_rects(op: &Structural) -> Vec<Rect> {
    let (max_r, max_c) = (crate::sync::MAX_ROWS - 1, crate::sync::MAX_COLS - 1);
    match op {
        Structural::DeleteRows { at, n } => vec![(*at, 0, at.saturating_add(n - 1).min(max_r), max_c)],
        Structural::DeleteCols { at, n } => vec![(0, *at, max_r, at.saturating_add(n - 1).min(max_c))],
        _ => Vec::new(),
    }
}

/// 整行整列删除不会留下逐格明细，这里把被删内容的数量与样本写进摘要，免得账面上看不出删了什么。
fn deleted_note(sheet: &crate::model::Sheet, rects: &[Rect]) -> String {
    let mut count = 0usize;
    let mut samples: Vec<String> = Vec::new();
    for &rect in rects {
        for (cref, view) in sheet.iter_rect_views(rect) {
            let snap = AuditSnap::from_cell_view(Some(view));
            if snap == AuditSnap::Empty {
                continue;
            }
            count += 1;
            if samples.len() < DELETED_SAMPLE_CELLS {
                let full = snap.summary();
                let mut text: String = full.chars().take(DELETED_SAMPLE_CHARS).collect();
                if text.len() < full.len() {
                    text.push('…');
                }
                let text = text.replace(['\r', '\n'], " ");
                samples.push(format!("{}={}", cell_name(cref.row, cref.col), text));
            }
        }
    }
    match count {
        0 => String::new(),
        n if n <= samples.len() => format!("，删除内容：{}", samples.join("、")),
        n => format!("，删除内容共 {n} 格：{} 等", samples.join("、")),
    }
}

/// 把基线按本轮留存的插删行列平移到与当前工作簿相同的坐标系。没有结构操作时零拷贝返回原基线。
pub fn align_baseline<'a>(
    baseline: &'a Workbook,
    current: &Workbook,
    structural_ops: &[(String, AuditAuthor, AxisStep)],
) -> AlignedBaseline<'a> {
    /// Rows put back one band at a time each move the whole table. Past this many the
    /// comparison falls back to positions, as it does without any record.
    const MAX_INSERTED_BANDS: usize = 4096;
    let mut notes = vec![String::new(); structural_ops.len()];
    if structural_ops.is_empty() {
        return AlignedBaseline { workbook: Cow::Borrowed(baseline), notes };
    }
    // (基线表下标, 步骤, 各操作删除的内容)
    let mut steps: Vec<(usize, AlignStep, Vec<Removed>)> = Vec::new();
    for (i, (name, author, op)) in structural_ops.iter().enumerate() {
        let identity = current.sheets.iter().find(|s| s.name == *name).map(|s| s.identity);
        // 基线里没有的表是本轮新建的，全部内容本就按新增记录，无需对齐。
        let Some(bi) = baseline.sheets.iter().position(|s| match identity {
            Some(id) => s.identity == id,
            None => s.name == *name,
        }) else {
            continue;
        };
        let op = match op {
            AxisStep::One(op) => op,
            AxisStep::Rows(b) if b.insert => {
                if b.bands.len() <= MAX_INSERTED_BANDS {
                    steps.extend(b.bands.iter().map(|&(at, end)| {
                        (bi, AlignStep::One(Structural::InsertRows { at, n: end - at + 1 }), Vec::new())
                    }));
                }
                continue;
            }
            AxisStep::Rows(b) => {
                let max_c = crate::sync::MAX_COLS - 1;
                let rects = b.bands.iter().map(|&(lo, hi)| (lo, 0, hi, max_c)).collect();
                let bands = b.bands.iter().rev().copied().collect();
                steps.push((bi, AlignStep::DeleteRowBands(bands), vec![Removed { op: i, author, rects }]));
                continue;
            }
        };
        if let Some((last_bi, last, removed)) = steps.last_mut()
            && *last_bi == bi
        {
            match (&mut *last, op) {
                (AlignStep::One(prev), _) if merge_ops(prev, op).is_some() => {
                    Removed::add(removed, i, author, joined_rects(prev, op));
                    *prev = merge_ops(prev, op).unwrap_or_else(|| op.clone());
                    continue;
                }
                (AlignStep::One(Structural::DeleteRows { at, n }), Structural::DeleteRows { at: b, n: m })
                    if b.saturating_add(*m) < *at =>
                {
                    *last = AlignStep::DeleteRowBands(vec![(*at, at.saturating_add(*n - 1)), (*b, b + m - 1)]);
                    Removed::add(removed, i, author, deleted_rects(op));
                    continue;
                }
                (AlignStep::DeleteRowBands(bands), Structural::DeleteRows { at: b, n: m })
                    if bands.last().is_some_and(|f| b.saturating_add(*m) < f.0) =>
                {
                    bands.push((*b, b + m - 1));
                    Removed::add(removed, i, author, deleted_rects(op));
                    continue;
                }
                _ => {}
            }
        }
        let removed = vec![Removed { op: i, author, rects: deleted_rects(op) }];
        steps.push((bi, AlignStep::One(op.clone()), removed));
    }
    if steps.is_empty() {
        return AlignedBaseline { workbook: Cow::Borrowed(baseline), notes };
    }
    let mut wb = baseline.clone();
    for (bi, step, removed) in &mut steps {
        for part in removed.iter_mut().filter(|p| !p.rects.is_empty()) {
            part.rects.sort_unstable();
            notes[part.op] = deleted_note(&wb.sheets[*bi], &part.rects);
        }
        match step {
            AlignStep::One(op) => crate::structural::apply_structural_wb(&mut wb, *bi, op),
            AlignStep::DeleteRowBands(bands) => {
                bands.reverse();
                crate::structural::delete_row_intervals_wb(&mut wb, *bi, bands)
            }
        }
    }
    AlignedBaseline { workbook: Cow::Owned(wb), notes }
}

// ---------------------------------------------------------------------------
// 单次提交明细名额：按人公平分配
// ---------------------------------------------------------------------------

struct AuthorKept {
    author_idx: u16,
    total: u32,
    /// Changed cells per sheet, in stream order.
    sheets: Vec<(u16, u32)>,
    /// `(全局流序号, 明细)`，至多 `MAX_COMMIT_CELLS` 条
    cells: Vec<(usize, AuditCellChange)>,
}

pub(crate) struct OmittedCells {
    pub author_idx: u16,
    pub sheet_idx: u16,
    pub total: u32,
    pub kept: u32,
}

pub(crate) struct KeptCells {
    pub cells: Vec<AuditCellChange>,
    pub overflow_digest: String,
    pub omitted: Vec<OmittedCells>,
}

/// 在 `MAX_COMMIT_CELLS` 名额内挑选逐格明细。每位作者先各留一份候选，结束时按注水法分配名额，
/// 改动少的人全部保留，剩余名额给改动多的人。未入选的格子进入溢出摘要。
/// 只有一位作者时，明细与摘要同旧版逐比特一致。
#[derive(Default)]
pub(crate) struct KeptCellSelector {
    total: usize,
    authors: Vec<AuthorKept>,
    last_author: usize,
    hasher: Option<Sha256>,
    buf: Vec<u8>,
}

const OVERFLOW_FLUSH_BYTES: usize = 16 * 1024;

impl KeptCellSelector {
    pub fn total(&self) -> usize {
        self.total
    }

    /// 登记一格，返回是否作为候选保留。保留时调用方随后调用 [`Self::keep`]，否则写入 [`Self::overflow_buf`]。
    pub fn admit(&mut self, author_idx: u16, sheet_idx: u16) -> bool {
        self.total += 1;
        if self.authors.get(self.last_author).is_none_or(|a| a.author_idx != author_idx) {
            self.last_author = match self.authors.iter().position(|a| a.author_idx == author_idx) {
                Some(i) => i,
                None => {
                    self.authors.push(AuthorKept {
                        author_idx,
                        total: 0,
                        sheets: Vec::new(),
                        cells: Vec::new(),
                    });
                    self.authors.len() - 1
                }
            };
        }
        let a = &mut self.authors[self.last_author];
        a.total += 1;
        // Cells arrive sheet by sheet, so the current one is last.
        match a.sheets.last_mut().filter(|(s, _)| *s == sheet_idx) {
            Some((_, n)) => *n += 1,
            None => a.sheets.push((sheet_idx, 1)),
        }
        a.cells.len() < MAX_COMMIT_CELLS
    }

    pub fn keep(&mut self, change: AuditCellChange) {
        let idx = self.total - 1;
        self.authors[self.last_author].cells.push((idx, change));
    }

    /// 溢出摘要的待哈希缓冲；写完一格后调用 [`Self::overflow_written`]。
    pub fn overflow_buf(&mut self) -> &mut Vec<u8> {
        &mut self.buf
    }

    pub fn overflow_written(&mut self) {
        if self.buf.len() >= OVERFLOW_FLUSH_BYTES {
            self.flush();
        }
    }

    fn flush(&mut self) {
        let h = self.hasher.get_or_insert_with(|| {
            let mut h = Sha256::new();
            h.update(b"CELLAN-AUDIT-OVERFLOW-V1\n");
            h
        });
        h.update(&self.buf);
        self.buf.clear();
    }

    fn quotas(&self) -> Vec<usize> {
        let mut quota = vec![0usize; self.authors.len()];
        let mut left = MAX_COMMIT_CELLS;
        loop {
            let open: Vec<usize> = (0..quota.len())
                .filter(|&i| quota[i] < self.authors[i].cells.len())
                .collect();
            if left == 0 || open.is_empty() {
                return quota;
            }
            let share = (left / open.len()).max(1);
            for i in open {
                let take = share.min(self.authors[i].cells.len() - quota[i]).min(left);
                quota[i] += take;
                left -= take;
            }
        }
    }

    pub fn finish(mut self) -> KeptCells {
        let quotas = self.quotas();
        let mut kept: Vec<(usize, AuditCellChange)> = Vec::with_capacity(self.total.min(MAX_COMMIT_CELLS));
        let mut evicted: Vec<(usize, AuditCellChange)> = Vec::new();
        let mut omitted = Vec::new();
        for (a, quota) in self.authors.iter_mut().zip(quotas) {
            if (quota as u32) < a.total {
                for &(sheet_idx, total) in &a.sheets {
                    let kept = a.cells[..quota].iter().filter(|(_, c)| c.sheet_idx == sheet_idx).count() as u32;
                    if kept < total {
                        omitted.push(OmittedCells { author_idx: a.author_idx, sheet_idx, total, kept });
                    }
                }
            }
            evicted.extend(a.cells.drain(quota..));
            kept.append(&mut a.cells);
        }
        kept.sort_unstable_by_key(|(i, _)| *i);
        evicted.sort_unstable_by_key(|(i, _)| *i);
        for (_, c) in &evicted {
            crate::audit::push_change_canonical_buf(c, &mut self.buf);
            self.overflow_written();
        }
        if !self.buf.is_empty() {
            self.flush();
        }
        KeptCells {
            cells: kept.into_iter().map(|(_, c)| c).collect(),
            overflow_digest: self
                .hasher
                .map(|h| crate::audit::hex_encode(&h.finalize()))
                .unwrap_or_default(),
            omitted,
        }
    }
}

// ---------------------------------------------------------------------------
// 操作步骤：一次提交内按时间先后记录每步操作
// ---------------------------------------------------------------------------
//
// 每步写成一条普通的 `AuditBulkOp`，不改变文件格式：`kind` 是动作名，`summary` 是可读说明，
// `range_digest` 以 `op1;` 开头存放时间、范围等。旧版本照常验签并显示说明文字。

const STEP_PREFIX: &str = "op1;";
/// 单次提交最多逐条写入的操作步骤数。
pub const MAX_COMMIT_STEPS: usize = 200;
const STEP_DETAIL_CHARS: usize = 80;

/// 尚未落盘的一步操作。
#[derive(Clone, Debug, PartialEq)]
pub struct OpStep {
    pub ts_ms: u64,
    pub author: AuditAuthor,
    pub sheet_name: String,
    pub action: String,
    /// 操作当时的坐标
    pub area: Option<(u32, u32, u32, u32)>,
    pub cells: u64,
    /// 单格的前后内容，或不针对单元格的说明
    pub detail: String,
    /// 本次提交内，此步之前已发生的插删行列数（用于把 `area` 换算到提交后的坐标）
    pub structural_before: u32,
    /// 由多少步合并而来
    pub merged: u32,
}

/// 从已签名记录还原的步骤信息。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StepMeta {
    pub ts_ms: u64,
    pub area: Option<(u32, u32, u32, u32)>,
    pub cells: u64,
    pub structural_before: u32,
    pub merged: u32,
}

impl OpStep {
    pub fn summary(&self) -> String {
        let detail = clip(&self.detail, STEP_DETAIL_CHARS);
        let mut s = match self.area {
            Some(a) if detail.is_empty() => format!("{}：共 {} 格", rect_label(a), self.cells),
            Some(a) => format!("{}：{detail}", rect_label(a)),
            None => detail,
        };
        if self.merged > 1 {
            s.push_str(&format!("（合并 {} 步）", self.merged));
        }
        s
    }

    pub(crate) fn meta_string(&self) -> String {
        let mut s = format!("{STEP_PREFIX}t={};n={}", self.ts_ms, self.cells);
        if let Some((r1, c1, r2, c2)) = self.area {
            s.push_str(&format!(";r={r1},{c1},{r2},{c2}"));
        }
        if self.structural_before > 0 {
            s.push_str(&format!(";q={}", self.structural_before));
        }
        if self.merged > 1 {
            s.push_str(&format!(";m={}", self.merged));
        }
        s
    }

    /// 同一人在同一张表、同一坐标系内连续做的同名单元格操作可以合并。
    fn merges_with(&self, next: &OpStep) -> bool {
        self.author == next.author
            && self.sheet_name == next.sheet_name
            && self.action == next.action
            && self.structural_before == next.structural_before
            && self.area.is_some()
            && next.area.is_some()
    }

    pub fn absorb(&mut self, next: &OpStep) {
        if let (Some(a), Some(b)) = (self.area, next.area) {
            self.area = Some((a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)));
        }
        self.cells += next.cells;
        self.merged += next.merged;
        self.detail.clear();
    }
}

fn clip(s: &str, max: usize) -> String {
    let one_line = s.replace(['\r', '\n'], " ");
    match one_line.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &one_line[..i]),
        None => one_line,
    }
}

/// 是否为操作步骤；为真时该条目与净变更明细描述的是同一批改动，不应重复计数。
pub fn is_step(range_digest: &str) -> bool {
    range_digest.starts_with(STEP_PREFIX)
}

/// 解析步骤信息；未知字段忽略，便于以后扩展。
pub fn parse_step(range_digest: &str) -> Option<StepMeta> {
    let mut m = StepMeta { merged: 1, ..StepMeta::default() };
    for part in range_digest.strip_prefix(STEP_PREFIX)?.split(';') {
        let Some((k, v)) = part.split_once('=') else { continue };
        match k {
            "t" => m.ts_ms = v.parse().ok()?,
            "n" => m.cells = v.parse().ok()?,
            "q" => m.structural_before = v.parse().ok()?,
            "m" => m.merged = v.parse().ok()?,
            "r" => {
                let n: Vec<u32> = v.split(',').map(str::parse).collect::<Result<_, _>>().ok()?;
                let &[r1, c1, r2, c2] = n.as_slice() else { return None };
                (r1 <= r2 && c1 <= c2).then_some(())?;
                m.area = Some((r1, c1, r2, c2));
            }
            _ => {}
        }
    }
    Some(m)
}

/// 把步骤数压到 `max` 以内：先合并相邻的同类操作，仍超出时按人均分名额，
/// 每人保留最近的若干步，更早的并成一条「其余操作」并写明步数。
pub fn condense_steps(steps: Vec<OpStep>, max: usize) -> Vec<OpStep> {
    if steps.len() <= max {
        return steps;
    }
    let mut merged: Vec<OpStep> = Vec::new();
    for s in steps {
        match merged.last_mut() {
            Some(last) if last.merges_with(&s) => last.absorb(&s),
            _ => merged.push(s),
        }
    }
    if merged.len() <= max {
        return merged;
    }
    let mut authors: Vec<(AuditAuthor, usize)> = Vec::new();
    let owner: Vec<usize> = merged
        .iter()
        .map(|s| {
            let i = authors.iter().position(|(a, _)| *a == s.author).unwrap_or_else(|| {
                authors.push((s.author.clone(), 0));
                authors.len() - 1
            });
            authors[i].1 += 1;
            i
        })
        .collect();
    // 每人预留一条汇总，其余名额注水分配：步数少的人全部保留。
    let mut left = max.saturating_sub(authors.len());
    let mut order: Vec<usize> = (0..authors.len()).collect();
    order.sort_by_key(|&i| authors[i].1);
    let mut quota = vec![0usize; authors.len()];
    for (done, &i) in order.iter().enumerate() {
        quota[i] = authors[i].1.min(left / (authors.len() - done));
        left -= quota[i];
    }
    let mut drop_left: Vec<usize> =
        authors.iter().zip(&quota).map(|((_, n), q)| n - q).collect();
    let mut rest: Vec<Option<usize>> = vec![None; authors.len()];
    let mut out: Vec<OpStep> = Vec::with_capacity(max);
    for (s, &i) in merged.iter().zip(&owner) {
        if drop_left[i] == 0 {
            out.push(s.clone());
            continue;
        }
        drop_left[i] -= 1;
        let at = *rest[i].get_or_insert_with(|| {
            out.push(OpStep {
                action: "其余操作".into(),
                area: None,
                cells: 0,
                detail: String::new(),
                merged: 0,
                ..s.clone()
            });
            out.len() - 1
        });
        out[at].cells += s.cells;
        out[at].merged += s.merged;
    }
    for at in rest.into_iter().flatten() {
        let o = &mut out[at];
        o.detail = format!("另有 {} 步较早的操作未逐条列出，涉及 {} 格", o.merged, o.cells);
        o.merged = 1;
    }
    out
}

// ---------------------------------------------------------------------------
// 冷归档包的紧凑编码（本机归档目录使用；对外导出仍为 `.cellan-audit` JSON）
// ---------------------------------------------------------------------------

const PACKED_ARCHIVE_MAGIC: &[u8; 8] = b"CLNARC01";
/// 解压上限：单批折叠明细远小于此值，防止损坏文件耗尽内存。
const PACKED_ARCHIVE_MAX_BYTES: u64 = 256 * 1024 * 1024;

pub fn pack_archive(archive: &AuditColdArchive) -> Result<Vec<u8>> {
    let mut enc = DeflateEncoder::new(PACKED_ARCHIVE_MAGIC.to_vec(), Compression::default());
    serde_json::to_writer(&mut enc, archive)?;
    Ok(enc.finish()?)
}

pub fn unpack_archive(bytes: &[u8]) -> Result<AuditColdArchive> {
    let body = bytes.strip_prefix(PACKED_ARCHIVE_MAGIC).context("不是 CELLAN 本机审计归档")?;
    let reader = DeflateDecoder::new(body).take(PACKED_ARCHIVE_MAX_BYTES);
    Ok(serde_json::from_reader(std::io::BufReader::new(reader))?)
}

// ---------------------------------------------------------------------------
// CSV 导出
// ---------------------------------------------------------------------------

/// 转义一个 CSV 字段。以 `= + - @` 或制表符开头且不是普通数字的内容会加前导单引号，
/// 否则 Excel 打开审计报告时会把被审计的公式文本当成公式执行。
pub fn csv_field(s: &str) -> String {
    let risky = s.starts_with(['=', '+', '-', '@', '\t', '\r']) && s.parse::<f64>().is_err();
    let quoted = s.contains([',', '"', '\n', '\r']);
    match (risky, quoted) {
        (false, false) => s.to_string(),
        (true, false) => format!("'{s}"),
        (false, true) => format!("\"{}\"", s.replace('"', "\"\"")),
        (true, true) => format!("\"'{}\"", s.replace('"', "\"\"")),
    }
}

/// 供界面拼接的 `A1` / `A1:C20` 范围文本。
pub fn rect_label((r1, c1, r2, c2): (u32, u32, u32, u32)) -> String {
    if r1 == 0 && r2 >= crate::sync::MAX_ROWS - 1 {
        format!("{}:{}", col_label(c1), col_label(c2))
    } else if c1 == 0 && c2 >= crate::sync::MAX_COLS - 1 {
        format!("{}:{}", r1 + 1, r2 + 1)
    } else if (r1, c1) == (r2, c2) {
        cell_name(r1, c1)
    } else {
        format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::{generate_keypair, workbook_state_hash, AuditKeyPair, AuditLog};
    use crate::model::{Cell, Value};
    use std::collections::HashMap;
    use std::sync::Arc;

    fn author(name: &str, kp: &AuditKeyPair) -> AuditAuthor {
        AuditAuthor {
            display_name: name.into(),
            os_user: name.into(),
            machine: "PC".into(),
            pubkey_hex: kp.pubkey_hex.clone(),
        }
    }

    fn num(wb: &mut Workbook, r: u32, c: u32, v: f64) {
        wb.sheets[0].set(r, c, Cell { value: Value::Number(v), formula: None });
    }

    struct Rig {
        log: AuditLog,
        kp: AuditKeyPair,
        me: AuditAuthor,
        ts: u64,
    }

    impl Rig {
        fn new(wb: &Workbook) -> Self {
            let kp = generate_keypair().unwrap();
            let me = author("主持人", &kp);
            let log = AuditLog::enable(wb, me.clone(), &kp, 1_700_000_000_000).unwrap();
            Self { log, kp, me, ts: 1_700_000_000_000 }
        }

        fn save(
            &mut self,
            base: &Workbook,
            cur: &Workbook,
            attrs: &HashMap<(u64, u32, u32), AuditAuthor>,
            ops: &[Structural],
        ) -> AuditCommit {
            self.ts += 1000;
            let ops: Vec<_> = ops
                .iter()
                .map(|o| (cur.sheets[0].name.clone(), self.me.clone(), o.clone().into()))
                .collect();
            let c = self
                .log
                .append_commit_from_diff_with_state_hash(
                    base,
                    cur,
                    workbook_state_hash(cur),
                    self.me.clone(),
                    &self.kp,
                    "保存修改",
                    attrs,
                    &HashMap::new(),
                    &[],
                    &ops,
                    &[],
                    None,
                    self.ts,
                    false,
                )
                .unwrap()
                .unwrap()
                .clone();
            let v = self.log.verify_against_workbook(cur);
            assert_ne!(v.severity, crate::audit::AuditSeverity::Tampered, "{:?}", v.issues);
            c
        }
    }

    #[test]
    fn structural_summary_round_trips_and_ignores_other_text() {
        for op in [
            Structural::InsertRows { at: 0, n: 1 },
            Structural::DeleteRows { at: 41, n: 7 },
            Structural::InsertCols { at: 27, n: 2 },
            Structural::DeleteCols { at: 701, n: 3 },
            Structural::InsertCols { at: 16_383, n: 1 },
        ] {
            assert_eq!(parse_structural_summary(&op.label()), Some(op.clone()));
            let noted = format!("{}，删除内容：A1=插入 3 行（第 9 行）", op.label());
            assert_eq!(parse_structural_summary(&noted), Some(op));
        }
        for bad in [
            "合并区域变更（0 → 1 处：合并 A1:B2）",
            "插入 0 行（第 1 行）",
            "插入 1 行（第 0 行）",
            "删除 1 行（第 3 行）",
            "插入 1 列（第 ZZZZ 列）",
            "",
        ] {
            assert_eq!(parse_structural_summary(bad), None, "{bad}");
        }
    }

    #[test]
    fn inserting_a_row_keeps_untouched_cells_out_of_the_diff() {
        let mut base = Workbook::new_blank();
        for r in 0..1000 {
            num(&mut base, r, 0, f64::from(r));
        }
        base.sheets[0].set(0, 1, Cell { value: Value::Number(0.0), formula: Some("=SUM(A1:A1000)".into()) });
        base.sheets[0].merges.push((5, 2, 6, 3));
        let mut rig = Rig::new(&base);
        let mut cur = base.clone();
        let op = Structural::InsertRows { at: 0, n: 1 };
        crate::structural::apply_structural_wb(&mut cur, 0, &op);
        num(&mut cur, 0, 0, 7.0);
        let c = rig.save(&base, &cur, &HashMap::new(), &[op]);
        assert_eq!(c.total_cell_changes, 1, "只有新行填入的一格算修改：{:?}", c.cells);
        assert_eq!((c.cells[0].row, c.cells[0].col), (0, 0));
        assert_eq!(c.bulk_ops.len(), 1, "平移后的合并与公式不得再记一笔：{:?}", c.bulk_ops);
        assert_eq!(rig.log.lookup_blame("Sheet1", 500, 0).map_or(1, |b| b.seq), 1, "未动过的格子不换最后修改人");
    }

    #[test]
    fn cell_history_follows_the_data_across_inserts_and_deletes() {
        let mut w0 = Workbook::new_blank();
        num(&mut w0, 4, 0, 100.0);
        let mut rig = Rig::new(&w0);
        let mut w1 = w0.clone();
        num(&mut w1, 4, 0, 250.0);
        rig.save(&w0, &w1, &HashMap::new(), &[]);
        let mut w2 = w1.clone();
        let ins = Structural::InsertRows { at: 2, n: 3 };
        crate::structural::apply_structural_wb(&mut w2, 0, &ins);
        rig.save(&w1, &w2, &HashMap::new(), &[ins]);
        let mut w3 = w2.clone();
        let del = Structural::DeleteRows { at: 0, n: 1 };
        crate::structural::apply_structural_wb(&mut w3, 0, &del);
        num(&mut w3, 6, 0, 300.0);
        rig.save(&w2, &w3, &HashMap::new(), &[del]);

        let hist = rig.log.cell_history("Sheet1", 6, 0);
        let vals: Vec<_> = hist.iter().map(|h| (h.seq, h.before.summary(), h.after.summary())).collect();
        assert_eq!(vals, vec![(4, "250".into(), "300".into()), (2, "100".into(), "250".into())]);
        assert!(rig.log.cell_history("Sheet1", 4, 0).is_empty(), "旧地址不得残留别的数据的历史");
        assert!(rig.log.cell_history("Sheet1", 2, 0).is_empty(), "插入产生的格子没有更早历史");
        let later = rig.log.commits.iter().filter(|c| c.seq > 2).map(Arc::as_ref);
        let si = rig.log.resolve_sheet_slot_by_name("Sheet1").unwrap();
        assert_eq!(map_coord_forward(later, si, 4, 0), Some((6, 0)));
    }

    #[test]
    fn deleted_rows_record_what_was_lost_and_bands_align_in_one_pass() {
        let mut base = Workbook::new_blank();
        for r in 0..50 {
            num(&mut base, r, 0, f64::from(r));
        }
        let mut rig = Rig::new(&base);
        let mut cur = base.clone();
        crate::structural::delete_row_intervals_wb(&mut cur, 0, &[(3, 4), (10, 10), (20, 22)]);
        let ops = [
            Structural::DeleteRows { at: 20, n: 3 },
            Structural::DeleteRows { at: 10, n: 1 },
            Structural::DeleteRows { at: 3, n: 2 },
        ];
        let c = rig.save(&base, &cur, &HashMap::new(), &ops);
        assert_eq!(c.total_cell_changes, 0, "{:?}", c.cells);
        assert_eq!(c.bulk_ops.len(), 3);
        assert!(c.bulk_ops[2].summary.contains("删除内容共 6 格：A4=3、A5=4、A11=10 等"), "{}", c.bulk_ops[2].summary);
        assert_eq!(parse_structural_summary(&c.bulk_ops[2].summary), Some(ops[2].clone()));
    }

    #[test]
    fn m3x398_row_bands_move_cells_like_their_single_deletions() {
        let bands = vec![(0, 0), (3, 4), (6, 6), (9, 12)];
        let step = AxisStep::delete_rows(bands.clone()).unwrap();
        let back = step.inverse();
        for row in 0..40 {
            let one_by_one = bands.iter().rev().try_fold((row, 2), |(r, c), &(a, b)| {
                crate::sync::shift_structural_coord(r, c, &Structural::DeleteRows { at: a, n: b - a + 1 })
            });
            assert_eq!(step.map(row, 2), one_by_one, "row {row}");
            assert_eq!(step.deletes(row, 2), one_by_one.is_none());
            assert_eq!(back.unmap(row, 2), one_by_one);
            assert_eq!(step.unmap(row, 2), back.map(row, 2));
            assert_eq!(step.map(back.map(row, 2).unwrap().0, 2), Some((row, 2)));
        }
        for s in [step, back] {
            let record = AuditBulkOp {
                author_idx: 0,
                sheet_idx: 0,
                kind: KIND_STRUCTURAL.into(),
                summary: s.label(),
                range_digest: s.digest(),
            };
            assert_eq!(AxisStep::of_record(&record), Some(s));
        }
        for bad in [vec![], vec![(2, 1)], vec![(1, 3), (3, 4)], vec![(0, crate::sync::MAX_ROWS)]] {
            assert_eq!(AxisStep::delete_rows(bad), None);
        }
    }

    #[test]
    fn detail_quota_is_shared_per_person() {
        let base = Workbook::new_blank();
        let mut rig = Rig::new(&base);
        let guest_kp = generate_keypair().unwrap();
        let guest = author("访客", &guest_kp);
        let mut cur = base.clone();
        let sid = cur.sheets[0].identity;
        let mut attrs = HashMap::new();
        for r in 0..190 {
            num(&mut cur, r, 0, f64::from(r) + 1.0);
            if r >= 150 {
                attrs.insert((sid, r, 0), guest.clone());
            }
        }
        let c = rig.save(&base, &cur, &attrs, &[]);
        let guest_idx = rig.log.author_dict.iter().position(|a| *a == guest).unwrap() as u16;
        assert_eq!(c.cells.len(), MAX_COMMIT_CELLS);
        assert_eq!(c.cells.iter().filter(|x| x.author_idx == guest_idx).count(), 40, "改动少的人必须全部保留");
        assert!(c.cells.windows(2).all(|w| w[0].row < w[1].row), "明细仍按行序");
        let over: Vec<_> = c.bulk_ops.iter().filter(|b| b.kind == KIND_OVERFLOW).collect();
        assert_eq!(over.len(), 1);
        assert_ne!(over[0].author_idx, guest_idx, "溢出归到真正超出名额的人");
        assert!(over[0].summary.contains("共变更 150 格（已精确记录 80 格，其余 70 格"), "{}", over[0].summary);
        assert_eq!(over[0].range_digest, c.overflow_digest);
    }

    #[test]
    fn history_continues_into_contiguous_archives_only() {
        let mut wb = Workbook::new_blank();
        num(&mut wb, 0, 0, 0.0);
        let mut rig = Rig::new(&wb);
        rig.log.max_detailed_commits = 4;
        for i in 1..=12 {
            let base = wb.clone();
            num(&mut wb, 0, 0, f64::from(i));
            rig.save(&base, &wb, &HashMap::new(), &[]);
        }
        let archives = rig.log.unarchived.clone();
        assert!(archives.len() >= 2 && archives.len() == rig.log.rollups.len(), "每次折叠都要留待归档");
        assert!(archives.iter().all(|a| rig.log.verify_cold_archive(a).valid));
        let packed = pack_archive(&archives[0]).unwrap();
        assert_eq!(unpack_archive(&packed).unwrap(), *archives[0]);
        assert!(unpack_archive(&packed[..packed.len() / 2]).is_err());
        assert!(unpack_archive(b"junk").is_err());
        let si = rig.log.resolve_sheet_slot_by_name("Sheet1").unwrap();
        let embedded = rig.log.cell_history("Sheet1", 0, 0).len();
        assert!(embedded < 12);
        assert_eq!(rig.log.cell_history_with_archives(si, 0, 0, &archives).len(), 12);
        assert_eq!(
            rig.log.cell_history_with_archives(si, 0, 0, &archives[..archives.len() - 1]).len(),
            embedded,
            "归档中断后不得越过缺口"
        );
    }

    #[test]
    fn csv_field_neutralizes_formulas_but_keeps_numbers() {
        assert_eq!(csv_field("=SUM(A1:A3)"), "'=SUM(A1:A3)");
        assert_eq!(csv_field("=IF(A1,1,2)"), "\"'=IF(A1,1,2)\"");
        assert_eq!(csv_field("@cmd"), "'@cmd");
        assert_eq!(csv_field("-12.5"), "-12.5");
        assert_eq!(csv_field("-a"), "'-a");
        assert_eq!(csv_field("a\"b"), "\"a\"\"b\"");
        assert_eq!(csv_field("普通"), "普通");
    }

    fn step(who: &str, action: &str, r: u32, ts: u64) -> OpStep {
        OpStep {
            ts_ms: ts,
            author: AuditAuthor { display_name: who.into(), ..Default::default() },
            sheet_name: "Sheet1".into(),
            action: action.into(),
            area: Some((r, 0, r, 0)),
            cells: 1,
            detail: "1 → 2".into(),
            structural_before: 0,
            merged: 1,
        }
    }

    #[test]
    fn steps_round_trip_and_only_travel_with_a_commit() {
        let mut s = step("甲", "粘贴", 4, 77);
        s.area = Some((4, 1, 9, 3));
        s.cells = 18;
        s.detail = String::new();
        s.structural_before = 2;
        assert_eq!(s.summary(), "B5:D10：共 18 格");
        let m = parse_step(&s.meta_string()).unwrap();
        assert_eq!((m.ts_ms, m.area, m.cells, m.structural_before, m.merged), (77, s.area, 18, 2, 1));
        assert!(parse_step("op1;t=1;n=2;r=5,0,4,0").is_none());
        assert!(!is_step("") && !is_step("deadbeef"));
        assert_eq!(parse_step("op1;t=1;n=2;z=未来字段").unwrap().cells, 2);

        let mut base = Workbook::new_blank();
        num(&mut base, 0, 0, 1.0);
        let mut rig = Rig::new(&base);
        rig.log.staged_steps = vec![s.clone()];
        let hash = crate::audit::workbook_state_hash(&base);
        let none = rig.log.append_commit_from_diff_with_state_hash(
            &base, &base, hash, rig.me.clone(), &rig.kp, "保存修改",
            &HashMap::new(), &HashMap::new(), &[], &[], &[], None, 9, false,
        );
        assert!(none.unwrap().is_none(), "步骤本身不得凭空产生提交");

        let mut cur = base.clone();
        num(&mut cur, 0, 0, 2.0);
        rig.log.staged_steps = vec![s.clone()];
        let c = rig.save(&base, &cur, &HashMap::new(), &[]);
        assert!(rig.log.staged_steps.is_empty());
        let signed: Vec<_> = c.bulk_ops.iter().filter(|b| is_step(&b.range_digest)).collect();
        assert_eq!(signed.len(), 1);
        assert_eq!((signed[0].kind.as_str(), signed[0].summary.as_str()), ("粘贴", "B5:D10：共 18 格"));
        assert_eq!(rig.log.author_of(signed[0].author_idx).unwrap().display_name, "甲");
    }

    #[test]
    fn condensing_steps_keeps_everyone_and_counts_what_was_dropped() {
        // 连续录入合并为一段。
        let typed: Vec<_> = (0..300).map(|i| step("甲", "编辑", i, u64::from(i))).collect();
        let c = condense_steps(typed, 200);
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].cells, c[0].merged, c[0].area), (300, 300, Some((0, 0, 299, 0))));

        // 无法合并时按人分配，步数少的人一步不丢。
        let mut mixed = Vec::new();
        for i in 0..400u32 {
            mixed.push(step("甲", if i % 2 == 0 { "编辑" } else { "清除" }, i, u64::from(i)));
            if i % 40 == 0 {
                mixed.push(step("乙", "粘贴", i, u64::from(i)));
            }
        }
        let c = condense_steps(mixed, 200);
        assert!(c.len() <= 200, "{}", c.len());
        assert_eq!(c.iter().filter(|s| s.author.display_name == "乙").count(), 10);
        let rest = c.iter().find(|s| s.action == "其余操作").unwrap();
        let kept = c.iter().filter(|s| s.author.display_name == "甲").count() - 1;
        assert!(rest.detail.contains(&format!("另有 {} 步", 400 - kept)), "{}", rest.detail);
        assert_eq!(c.last().unwrap().ts_ms, 399, "保留的是最近的操作");
    }
}
