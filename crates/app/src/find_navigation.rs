use super::*;
use sheetcore::search::{self, CompiledSearch, Hit, SearchOpts, SearchOrder};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};

type Rect = (u32, u32, u32, u32);

/// 全部替换切换为后台异步 CoW 分片准备的命中数阈值（供 M5.5 `T-1/T/T+1` 阈值回归直接引用）。
pub(crate) const ASYNC_REPLACE_THRESHOLD: usize = 1_024;

#[derive(Clone, PartialEq)]
struct SearchSheetRevision {
    identity: u64,
    cells: sheetcore::store::CellVersion,
    styles: u64,
    coordinates: u64,
    // Filtering, manual row hiding and column hiding each invalidate visible-only results.
    visibility: [u64; 3],
    // Sheet protection changes whether hidden formulas are searchable/visible.
    protected: bool,
}

#[derive(Clone, PartialEq)]
struct Query {
    needle: String,
    options: SearchOpts,
    order: SearchOrder,
    sheet: Option<usize>,
    rects: Vec<Rect>,
    gate: crate::bg_gate::CoordGate,
    revisions: Vec<SearchSheetRevision>,
    dates: sheetcore::model::DateSystem,
}

impl Query {
    fn same_scope(&self, other: &Self) -> bool {
        self.gate.doc_uid == other.gate.doc_uid
            && self.sheet == other.sheet
            && self.revisions.iter().map(|v| v.identity).eq(other.revisions.iter().map(|v| v.identity))
    }

    fn same_request(&self, other: &Self) -> bool {
        self.same_scope(other)
            && self.gate == other.gate
            && self.needle == other.needle
            && self.options == other.options
            && self.order == other.order
            && self.rects == other.rects
            && self.dates == other.dates
            && self.revisions.iter().zip(&other.revisions).all(|(a, b)| {
                a.coordinates == b.coordinates
                    && a.visibility == b.visibility
                    && a.protected == b.protected
            })
    }


    fn compile(&self, wb: &Workbook) -> CompiledSearch {
        CompiledSearch::new(wb, self.sheet, &self.rects, &self.needle, &self.options)
    }

    fn all(&self, wb: &Workbook, cancel: &AtomicBool) -> Vec<Hit> {
        self.compile(wb).scoped_hits(wb, self.order, cancel)
    }

    fn collect(&self, wb: &Workbook, cancel: &AtomicBool, clipped: &AtomicBool) -> Vec<Hit> {
        if !self.options.includes_styled_blanks(&self.needle) {
            return self.all(wb, cancel);
        }
        let (hits, omitted) = self.compile(wb).scoped_hits_with_status(wb, self.order, cancel);
        clipped.store(omitted, Ordering::Relaxed);
        hits
    }

    /// Test at most one short, contiguous stretch in search order. If it has
    /// no result, the sparse index handles distant cells, other sheets and wrapping.
    fn nearby(&self, wb: &Workbook, start: Hit, backwards: bool) -> Option<Hit> {
        // Early-exit before compiling `StyleSearchCache` when query/scope/bounds
        // cannot be answered by a bounded nearby scan (comments & styled-blank fill
        // hits can sit outside `sh.cells().used_bounds()`).
        if self.sheet.is_some_and(|only| only != start.sheet)
            || (self.needle.is_empty() && !self.options.has_format_filter())
            || self.options.in_comments
            || self.options.includes_styled_blanks(&self.needle)
        {
            return None;
        }
        let sh = wb.sheets.get(start.sheet)?;
        let bounds = sh.used_bounds()?;
        let column_order = self.order == SearchOrder::ColumnMajor;
        let (low, high, first, last, mut major, mut minor) = if column_order {
            (bounds.1, bounds.3, bounds.0, bounds.2, start.col, start.row)
        } else {
            (bounds.0, bounds.2, bounds.1, bounds.3, start.row, start.col)
        };
        if !(low..=high).contains(&major) || !(first..=last).contains(&minor) {
            return None;
        }
        if (backwards && major == low && minor == first)
            || (!backwards && major == high && minor == last)
        {
            return None;
        }
        let compiled = self.compile(wb);
        for _ in 0..512 {
            if backwards {
                if minor > first {
                    minor -= 1;
                } else if major > low {
                    major -= 1;
                    minor = last;
                } else {
                    return None;
                }
            } else if minor < last {
                minor += 1;
            } else if major < high {
                major += 1;
                minor = first;
            } else {
                return None;
            }
            let (row, col) = if column_order {
                (minor, major)
            } else {
                (major, minor)
            };
            if compiled.matches_cell(wb, start.sheet, row, col) {
                return Some(Hit {
                    sheet: start.sheet,
                    row,
                    col,
                });
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
enum FindStep {
    Next,
    Previous,
    Last,
}

impl FindStep {
    fn index(self, wb: &Workbook, hits: &[Hit], cursor: Hit, order: SearchOrder) -> Option<(usize, bool)> {
        let (index, wrapped) = match self {
            Self::Last => hits.len().checked_sub(1).map(|index| (index, true)),
            Self::Next => search::next_index(hits, cursor, true, order),
            Self::Previous => search::next_index(hits, cursor, false, order),
        }?;
        visible_find_index(wb, hits, index, matches!(self, Self::Next), wrapped)
    }
}

// Results are grouped by sheet in either search order. Skip each hidden sheet
// as one block while retaining the complete index for counts and replacements.
fn visible_find_index(
    wb: &Workbook, hits: &[Hit], mut index: usize, forward: bool, mut wrapped: bool,
) -> Option<(usize, bool)> {
    let start = hits[index].sheet;
    loop {
        let sheet = hits[index].sheet;
        if wb.sheets.get(sheet).is_some_and(|sh| !sh.hidden) {
            return Some((index, wrapped));
        }
        if forward {
            index = hits.partition_point(|h| h.sheet <= sheet);
            if index == hits.len() {
                index = 0;
                wrapped = true;
            }
        } else {
            let first = hits.partition_point(|h| h.sheet < sheet);
            if first == 0 {
                index = hits.len() - 1;
                wrapped = true;
            } else {
                index = first - 1;
            }
        }
        if hits[index].sheet == start {
            return None;
        }
    }
}

struct Pending {
    cursor: Hit,
    selection_end: (u32, u32),
    extra_selection: Vec<Rect>,
    status: String,
    /// Directions pressed before a distant first hit was known.
    steps: Vec<FindStep>,
}

pub(super) struct Navigation {
    visited_hit: bool,
    query: Arc<Query>,
    gate: crate::bg_gate::CoordGate,
    hits: Arc<Vec<Hit>>,
    snapshot: Arc<Workbook>,
    verified: std::cell::RefCell<Option<Query>>,
    summary: Option<bool>,
    receiver: Option<mpsc::Receiver<Vec<Hit>>>,
    // Only read after receiving this index and accepting its snapshot.
    clipped: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    pending: Option<Pending>,
}

pub(super) struct Replacement {
    query: Arc<Query>,
    gate: crate::bg_gate::CoordGate,
    commit_guard: crate::tx_exec::ReplacementGuard,
    snapshot: Arc<Workbook>,
    text: String,
    replace_formula_results: bool,
    worker: Option<mpsc::Receiver<ReplacementPlan>>,
    review: Option<Box<FormulaReview>>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for Replacement {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(review) = self.review.take()
            && review.plan.hits >= ASYNC_REPLACE_THRESHOLD
        {
            crate::recalc_sched::dispose_large_value(review);
        }
    }
}

/// Keep the exact staged changes while the dialog asks for consent. No write
/// permissions are cached here. They are checked just before the actual commit.
struct FormulaReview {
    query: Query,
    plan: ReplacementPlan,
    confirmed: bool,
}

pub(super) struct FormulaImpact {
    pub(super) count: usize,
    pub(super) cleared: usize,
    pub(super) example: sheetcore::undo::CellDelta,
}

impl Replacement {
    pub(super) fn formula_review(&self) -> Option<(usize, &FormulaImpact)> {
        let review = self.review.as_ref()?;
        Some((review.plan.changes, review.plan.overwrite.as_ref()?))
    }

    pub(super) fn confirm_formula_review(&mut self) {
        if let Some(review) = self.review.as_mut() {
            review.confirmed = true;
        }
    }
}

#[cfg(test)]
impl Replacement {
    pub(crate) fn is_worker_started(&self) -> bool {
        self.worker.is_some()
    }
}

/// 单格替换前将「查询命中判定」与「写入资格检查」清晰分离的结果。
pub(super) enum SingleReplacePlan {
    /// 搜索词为空（含仅按底色/字色/加粗等格式查找）：禁止替换，防止误改单元格。
    EmptyNeedle,
    /// 当前活动格不满足统一查询命中条件（文本/大小写/全格/通配符/格式/隐藏行/选区/工作表/模式）。
    NotAMatch,
    /// 批注模式命中：转交批注正文替换（仅作者名命中时不会改写批注正文）。
    Comment,
    /// 值模式命中公式计算结果且未勾选“将匹配的公式改为固定值”。
    FormulaResultProtected,
    FormatLiteral,
    /// 命中但替换后文本无变化。
    NoChange,
    /// 命中数据透视表结果区。
    PivotProtected,
    /// 通过查询命中与基础替换资格校验，待写前门禁（受保护单元格/协作锁）后写入。
    Ready(Cell),
}

#[derive(Debug)]
pub(super) enum ReplacementSkip {
    Unchanged,
    FormatLiteral,
}

#[allow(clippy::too_many_arguments)]
fn replacement_with_compiled(
    wb: &Workbook,
    si: usize,
    r: u32,
    c: u32,
    cell: &Cell,
    opts: &SearchOpts,
    replacer: &search::CompiledReplace,
    scratch: &mut search::ReplaceScratch,
    replace_results: bool,
) -> Result<Cell, ReplacementSkip> {
    if !opts.in_formula && cell.formula.is_some() && !replace_results {
        return Err(ReplacementSkip::Unchanged);
    }
    let text = search::cell_text_at(wb, si, r, c, cell, opts.in_formula)
        .ok_or(ReplacementSkip::Unchanged)?;
    let next = replacer
        .replace_if_changed(&text, scratch)
        .ok_or(ReplacementSkip::Unchanged)?;
    if opts.in_formula {
        if next.is_empty() { return Ok(Cell::default()); }
        Ok(Cell { formula: Some(next.into()), value: cell.value.clone() })
    } else {
        let existing_format = wb.styles.get(wb.sheet(si).style_of(r, c)).format.as_str();
        let is_text_fmt = existing_format.trim() == "@";
        // Match the displayed text, but replace the body only. A match that
        // changes decoration cannot be represented by editing that body.
        let next = if let Value::Text(raw) = &cell.value
            && !existing_format.trim().is_empty()
            && !is_text_fmt
            && !existing_format.trim().eq_ignore_ascii_case("general")
        {
            let body = replacer
                .replace_if_changed(raw, scratch)
                .ok_or(ReplacementSkip::FormatLiteral)?;
            let preview = Value::text(body.as_str());
            if sheetcore::style::format_value_in(wb.date_system, &preview, existing_format) != next
            {
                return Err(ReplacementSkip::FormatLiteral);
            }
            body
        } else {
            next
        };
        if replace_results && cell.formula.is_some() && next.starts_with('=') {
            return Ok(Cell {
                value: Value::text(next),
                formula: None,
            });
        }
        if !is_text_fmt && next.starts_with('=') {
            let formula: std::sync::Arc<str> = next.into();
            Ok(Cell { value: Value::Text(formula.clone().into()), formula: Some(formula) })
        } else {
            // The preview and the committed value must use the source workbook's date system
            // and the target cell's existing number format (preserving Text '@' & '%' scaling).
            // Text cells hold imported codes and account numbers, so they follow the external-text
            // rule: removing a separator must not drop leading zeros or guess a date.
            use sheetcore::input_parse as input;
            let parsed = if matches!(cell.value, Value::Text(_)) {
                input::parse_external_text(&next, existing_format, wb.date_system)
            } else {
                input::parse_cell_input(&next, existing_format, wb.date_system)
            };
            // Replace never writes number formats.
            let value = match &parsed.auto_format {
                Some(format) if input::applies_external_format(existing_format, format) => {
                    input::value_without_format(parsed.value, format, &next)
                }
                _ => parsed.value,
            };
            Ok(Cell { value, formula: None })
        }
    }
}

pub(super) fn replacement(wb: &Workbook, si: usize, r: u32, c: u32, cell: &Cell, needle: &str,
    opts: &SearchOpts, replace: &str, replace_results: bool) -> Result<Cell, ReplacementSkip> {
    if needle.is_empty() { return Err(ReplacementSkip::Unchanged); }
    let replacer = search::CompiledReplace::new(needle, replace, opts);
    let mut scratch = search::ReplaceScratch::default();
    replacement_with_compiled(wb, si, r, c, cell, opts, &replacer, &mut scratch, replace_results)
}

struct ReplacementPlan {
    before: Arc<Workbook>,
    sheets: std::collections::BTreeMap<usize, (sheetcore::Sheet, Vec<(u32,u32)>)>,
    history: Option<sheetcore::undo::PreparedAction>,
    sample: Vec<sheetcore::undo::CellDelta>,
    hits: usize,
    changes: usize,
    conflicts: usize,
    formulas: usize,
    format_literals: usize,
    overwrite: Option<FormulaImpact>,
    formula_edit: bool,
}

impl ReplacementPlan {
    fn build(baseline: &Workbook, before: Arc<Workbook>, hits: &[Hit], needle: &str,
        opts: &SearchOpts, replace: &str, replace_results: bool, cancelled: &AtomicBool) -> Option<Self> {
        let mut result = Self { before, sheets: Default::default(), history: None, sample: Vec::new(),
            hits: hits.len(), changes: 0, conflicts: 0, formulas: 0, format_literals: 0, overwrite: None, formula_edit: false };
        if needle.is_empty() {
            return Some(result);
        }
        // Hits belong to the command-time snapshot. A concurrent style-only edit
        // can remove eligibility without changing the value or its number format.
        let format_query = opts.has_format_filter().then(|| {
            CompiledSearch::without_style_cache(None, &[], &search::normalize_needle(needle, opts), opts)
        });
        let replacer = search::CompiledReplace::new(needle, replace, opts);
        let mut replace_scratch = search::ReplaceScratch::default();
        let mut deltas = Vec::new();
        for (n, &Hit { sheet: si, row, col }) in hits.iter().enumerate() {
            if n % 128 == 0 && cancelled.load(Ordering::Relaxed) { return None; }
            let live = result.before.sheet(si);
            let prior = baseline.sheet(si);
            let Some(cell) = live.get(row, col) else { result.conflicts += 1; continue };
            let old = prior.get(row,col);
            let input = live.input_state(row, col);
            let old_input = prior.input_state(row, col);
            let key = sheetcore::CellRef::new(row, col);
            let conflict = live.rich_vm.get(&key) != prior.rich_vm.get(&key)
                || input.origin != old_input.origin
                || input.declared_dynamic != old_input.declared_dynamic
                || if opts.in_formula { old.as_deref().and_then(|c| c.formula.as_ref()) != cell.formula.as_ref() }
                else { old.as_deref() != Some(cell.as_ref()) || baseline.styles.get(prior.style_of(row,col)).format
                    != result.before.styles.get(live.style_of(row,col)).format };
            if conflict || (prior.display_style_revision() != live.display_style_revision()
                && format_query.as_ref().is_some_and(|q| !q.matches_cell(&result.before, si, row, col)))
            {
                result.conflicts += 1;
                continue;
            }
            if !opts.in_formula && !replace_results && cell.formula.is_some() { result.formulas += 1; continue; }
            let after = match replacement_with_compiled(
                &result.before, si, row, col, cell.as_ref(), opts, &replacer, &mut replace_scratch, replace_results,
            ) {
                Ok(cell) => cell,
                Err(ReplacementSkip::Unchanged) => continue,
                Err(ReplacementSkip::FormatLiteral) => {
                    result.format_literals += 1;
                    continue;
                }
            };
            // Match the displayed value, but undo the input. A generated tail has
            // no literal to restore, and clearing an absent input is a no-op.
            let before = input.input.map(|v| v.into_owned()).unwrap_or_default();
            // Different rendered strings can parse to the same literal. A live
            // spill tail, in contrast, has no authored input even at equal value.
            if before.same_input(&after) { continue; }
            let dynamic = input.declared_dynamic.then_some((true, false));
            result.formula_edit |= cell.formula != after.formula;
            let (prepared, keys) = result.sheets.entry(si).or_insert_with(||
                (if hits.len() >= ASYNC_REPLACE_THRESHOLD { live.search_snapshot() } else { sheetcore::Sheet::default() }, Vec::new()));
            prepared.set(row,col,after.clone());
            keys.push((row,col));
            let style = live.style_of(row,col);
            let delta = sheetcore::undo::CellDelta { dynamic, sheet: si, row, col, before, after,
                before_style: style, after_style: style };
            if delta.before.formula.is_some() && delta.after.formula.is_none() {
                let impact = result.overwrite.get_or_insert_with(|| FormulaImpact {
                    count: 0, cleared: 0, example: delta.clone(),
                });
                impact.count += 1;
                impact.cleared += usize::from(delta.after.value.is_empty());
            }
            deltas.push(delta);
        }
        for (_, keys) in result.sheets.values_mut() {
            if !keys.is_sorted() { keys.sort_unstable(); }
        }
        if !deltas.is_sorted_by_key(|d| (d.sheet,d.row,d.col)) { deltas.sort_unstable_by_key(|d| (d.sheet,d.row,d.col)); }
        if let Some(first) = deltas.first() {
            result.changes = deltas.len();
            result.sample = deltas.iter().take(sheetcore::revision::MAX_CELLS).cloned().collect();
            result.history = Some(sheetcore::undo::Action { label: "全部替换".into(), focus: (first.sheet,first.row,first.col),
                deltas, merges: None, pictures: None, shapes: None, snap_before: None, snap_after: None,
                refresh_sizes: None, by_site: 0 }.prepare());
            if result.changes > sheetcore::undo::COW_BATCH_THRESHOLD
                && !cancelled.load(Ordering::Relaxed)
            {
                result
                    .history
                    .as_mut()
                    .unwrap()
                    .precompress_replacement_with_before(&result.before);
            }
        }
        Some(result)
    }

    fn status(&self) -> String {
        if self.hits == 0 { return "没找到可替换的内容".into(); }
        let mut status = format!("找到 {} 处，替换 {} 处", self.hits, self.changes);
        if self.formulas != 0 { status.push_str(&format!("，跳过 {} 处公式结果，已保留公式", self.formulas)); }
        if let Some(impact) = &self.overwrite {
            if impact.count > impact.cleared {
                status.push_str(&format!("，其中 {} 个公式已转为固定值", impact.count - impact.cleared));
            }
            if impact.cleared > 0 {
                status.push_str(&format!("，已清空 {} 个公式单元格", impact.cleared));
            }
        }
        if self.conflicts != 0 { status.push_str(&format!("；跳过扫描后已更改的 {} 处", self.conflicts)); }
        if self.format_literals > 0 {
            status.push_str(&format!(
                "，跳过 {} 处涉及显示格式的匹配",
                self.format_literals
            ));
        }
        if self.formulas == 0 && self.conflicts == 0 && self.format_literals == 0 {
            if self.changes == self.hits { status.push_str("（全部成功）"); }
            else { status.push_str("（其余替换后没有变化）"); }
        }
        status
    }
}

impl Navigation {
    // A peer can replace a spill result with the same literal without changing
    // the searchable text. Reuse the index, but never reuse stale input ownership.
    fn replacement_snapshot(&self, app: &SheetApp, now: &Query) -> Arc<Workbook> {
        if self.query.revisions == now.revisions && now.revisions.iter().enumerate().all(|(n, _)| {
            let i = now.sheet.unwrap_or(n);
            let prior = self.snapshot.sheet(i);
            let live = app.wb.sheet(i);
            prior.spilled.ptr_eq(&live.spilled)
                && prior.rich_vm.ptr_eq(&live.rich_vm)
                && prior.dynamic_formula_declarations().ptr_eq(live.dynamic_formula_declarations())
        }) {
            self.snapshot.clone()
        } else {
            app.search_workbook(now)
        }
    }

    fn current(&self, now: &Query, wb: &Workbook) -> bool {
        if self.gate.is_stale(now.gate.doc_uid, wb) { return false; }
        if *self.query == *now || self.verified.borrow().as_ref() == Some(now) { return true; }
        if !self.query.same_request(now) { return false; }
        let strict_style = now.options.in_comments || now.options.has_format_filter();
        let matches = self.query.revisions.iter().zip(&now.revisions).enumerate().all(|(n, (a,b))| {
            let i = self.query.sheet.unwrap_or(n);
            let live = &wb.sheets[i];
            let prior = &self.snapshot.sheets[i];
            (a.styles == b.styles
                || (!strict_style
                    && live.same_display_styles_in(prior, &now.rects, &wb.styles, &self.snapshot.styles)))
                && (a.cells == b.cells || live.same_cells_in(prior, &now.rects, now.options.in_formula))
        });
        if matches { *self.verified.borrow_mut() = Some(now.clone()); }
        matches
    }
}

impl Drop for Navigation {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl SheetApp {
    pub(super) fn search_scope(&self) -> (Option<usize>, Vec<Rect>) {
        let sheet = (self.find.scope != 1).then_some(self.sheet_idx);
        let rects = self
            .find_rects()
            .into_iter()
            .map(|(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
            .collect();
        (sheet, rects)
    }

    pub(super) fn compiled_search(&self) -> CompiledSearch {
        let opts = self.search_opts();
        let needle = search::normalize_needle(&self.find.find, &opts);
        let (sheet, rects) = self.search_scope();
        CompiledSearch::new(&self.wb, sheet, &rects, &needle, &opts)
    }

    pub(super) fn compiled_single_cell_search(&self) -> CompiledSearch {
        let opts = self.search_opts();
        let needle = search::normalize_needle(&self.find.find, &opts);
        let (sheet, rects) = self.search_scope();
        CompiledSearch::without_style_cache(sheet, &rects, &needle, &opts)
    }

    pub(super) fn plan_single_replace(&self, si: usize, r: u32, c: u32) -> SingleReplacePlan {
        let query = self.compiled_single_cell_search();
        if !query.is_replaceable() {
            return SingleReplacePlan::EmptyNeedle;
        }
        if !query.matches_cell(&self.wb, si, r, c) {
            return SingleReplacePlan::NotAMatch;
        }
        if query.opts().in_comments {
            return SingleReplacePlan::Comment;
        }
        let Some(cell) = self.wb.sheet(si).get(r, c) else {
            return SingleReplacePlan::NotAMatch;
        };
        if !query.opts().in_formula
            && cell.formula.is_some()
            && !self.find.replace_formula_results
        {
            return SingleReplacePlan::FormulaResultProtected;
        }
        let new_cell = match replacement(
            &self.wb,
            si,
            r,
            c,
            cell.as_ref(),
            &self.find.find,
            query.opts(),
            &self.find.replace,
            self.find.replace_formula_results,
        ) {
            Ok(cell) => cell,
            Err(ReplacementSkip::Unchanged) => return SingleReplacePlan::NoChange,
            Err(ReplacementSkip::FormatLiteral) => return SingleReplacePlan::FormatLiteral,
        };
        if self.cell_in_any_pivot(si, r, c) {
            return SingleReplacePlan::PivotProtected;
        }
        SingleReplacePlan::Ready(new_cell)
    }

    pub(super) fn start_replace_scan(&mut self) {
        self.find_jobs.find_scan = None;
        if self.find.find.is_empty() {
            if self.find.has_format_filter() {
                self.status = "仅按格式查找不支持空关键词替换，请先输入要查找的内容".into();
            }
            return;
        }
        if self.find.in_comments {
            self.replace_all();
            return;
        }
        self.ensure_navigation(true);
        let Some(nav) = self.find_jobs.find_navigation.as_ref() else { return };
        // A reused index can have identical displayed hits after pre-command
        // edits (e.g. a formula replaced by the same literal value). Guard the
        // transaction with the actual input when the user requested Replace All.
        let snapshot = nav.replacement_snapshot(self, &self.navigation_query());
        let commit_guard = self.capture_replacement_guard(nav.query.sheet);
        let nav = self.find_jobs.find_navigation.as_mut().unwrap();
        nav.pending = None;
        nav.summary = None;
        self.find_jobs.find_scan = Some(Replacement {
            snapshot,
            gate: nav.gate,
            commit_guard,
            query: Arc::clone(&nav.query),
            text: self.find.replace.clone(),
            replace_formula_results: self.find.replace_formula_results,
            review: None,
            worker: None, cancelled: Arc::new(AtomicBool::new(false)),
        });
        if nav.receiver.is_some() {
            self.status = "正在查找可替换的单元格，可点“取消”…".into();
        } else {
            self.poll_find_scan();
        }
    }

    pub(super) fn poll_find_scan(&mut self) {
        let Some(scan) = &self.find_jobs.find_scan else { return };
        let current = self.navigation_query();
        if self.verify_replacement_guard(&scan.commit_guard).is_err()
            || !scan.query.same_scope(&current)
        {
            self.cancel_find_scan();
            self.status = "文档已切换，已取消扫描".into();
            return;
        }
        if scan.gate.is_stale(self.doc_uid, &self.wb)
            || !scan.query.same_request(&current)
            || scan.text != self.find.replace
            || scan.replace_formula_results != self.find.replace_formula_results
        {
            self.cancel_find_scan();
            self.status = "工作簿或替换条件已更改，已取消替换".into();
            return;
        }
        self.finish_navigation_index();
        let Some(nav) = &self.find_jobs.find_navigation else { self.cancel_find_scan(); return };
        if !Arc::ptr_eq(&nav.query, &self.find_jobs.find_scan.as_ref().unwrap().query) {
            self.cancel_find_scan();
            return;
        }
        if nav.receiver.is_some() { return; }
        let hits = nav.hits.clone();
        let scan = self.find_jobs.find_scan.as_ref().unwrap();
        let large = hits.len() >= ASYNC_REPLACE_THRESHOLD;
        if let Some(review) = &scan.review {
            // Unlike normal index reuse, an approval is for exactly the inputs
            // shown. A concurrent edit must not silently change its scope.
            if !self.find.open || self.find.tab != 1 || current != review.query
                || review.plan.sheets.keys().any(|&si| {
                    let live = self.wb.sheet(si);
                    let before = review.plan.before.sheet(si);
                    !live.spilled.ptr_eq(&before.spilled)
                        || (!live.rich_vm.ptr_eq(&before.rich_vm) && review.plan.sheets[&si].1.iter().any(|&(r, c)| {
                        let k = sheetcore::CellRef::new(r, c);
                        live.rich_vm.get(&k) != before.rich_vm.get(&k)
                    }))
                        || !live.dynamic_formula_declarations().ptr_eq(before.dynamic_formula_declarations())
                })
            {
                self.cancel_find_scan();
                self.status = crate::i18n::pick("替换预览已失效，请重新执行全部替换", "Preview expired. Run Replace All again.").into();
            } else if review.confirmed {
                let review = self.find_jobs.find_scan.as_mut().unwrap().review.take().unwrap();
                self.publish_replace_plan(review.plan);
            }
            return;
        }
        let plan = if let Some(rx) = &scan.worker {
            match rx.try_recv() {
                Ok(plan) => plan,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.cancel_find_scan(); self.status = "替换准备未完成".into(); return;
                }
            }
        } else {
            let baseline = scan.snapshot.clone();
            let live = nav.replacement_snapshot(self, &current);
            let needle = self.find.find.clone();
            let opts = scan.query.options.clone();
            let text = scan.text.clone();
            let replace_results = scan.replace_formula_results;
            let cancelled = scan.cancelled.clone();
            let prepare = move || ReplacementPlan::build(&baseline, live, &hits, &needle, &opts,
                &text, replace_results, &cancelled);
            if large {
                // A cancelled result is freed by the sender even if it is already ready.
                let (tx, rx) = mpsc::sync_channel(0);
                self.find_jobs.find_scan.as_mut().unwrap().worker = Some(rx);
                self.status = "正在准备全部替换，可点“取消”…".into();
                crate::bg_gate::spawn_named("cellan-find-navigation", move || { if let Some(plan) = prepare() { let _ = tx.send(plan); } });
                return;
            }
            prepare().unwrap()
        };
        let mut plan = plan;
        let filter_by_format = scan.query.options.has_format_filter();
        // Validate all sheets before publishing any. Preserve edits to other cells,
        // including those in the same COW slab, and honour late protection/leases.
        let mut conflicts = Vec::new();
        for (&si, (prepared, keys)) in &mut plan.sheets {
            if large {
                let live = self.wb.sheet(si);
                // A late style change needs the full filter predicate, which the
                // number-format rebase below does not check. Restage off-thread
                // before publishing any sheet, retaining the original hit set.
                let prior = plan.before.sheet(si);
                let ownership_changed = (!live.spilled.ptr_eq(&prior.spilled)
                    || !live.dynamic_formula_declarations().ptr_eq(prior.dynamic_formula_declarations()))
                    && keys.iter().any(|&(r, c)| {
                        let a = live.input_state(r, c);
                        let b = prior.input_state(r, c);
                        a.is_spill_tail() != b.is_spill_tail() || a.declared_dynamic != b.declared_dynamic
                    });
                // Replay checks the style of a regenerated tail even for a
                // value-only edit. Its history must use the commit-time style.
                let style_changed = live.display_style_revision() != prior.display_style_revision()
                    && (filter_by_format || (!live.spilled.is_empty() && keys.iter().any(|&(r, c)| {
                        live.style_of(r, c) != prior.style_of(r, c) && live.input_state(r, c).is_spill_tail()
                    })));
                if ownership_changed || style_changed
                {
                    self.find_jobs.find_scan.as_mut().unwrap().worker = None;
                    crate::recalc_sched::dispose_large_value(plan);
                    return;
                }
                let Some(skip) = live.rebase_replacement(plan.before.sheet(si), prepared, keys,
                    !self.find.in_formula, &self.wb.styles, &plan.before.styles) else {
                    self.find_jobs.find_scan.as_mut().unwrap().worker = None;
                    crate::recalc_sched::dispose_large_value(plan);
                    return;
                };
                if !skip.is_empty() {
                    let remove: Vec<_> = skip.iter().map(|k| keys.binary_search(k).unwrap()).collect();
                    for i in remove.into_iter().rev() { keys.swap_remove(i); }
                    conflicts.extend(skip.into_iter().map(|(r,c)| (si,r,c)));
                }
            }
        }
        if !conflicts.is_empty() {
            if plan.overwrite.is_some()
                || plan.changes > sheetcore::undo::COW_BATCH_THRESHOLD
            {
                // Rebuild compressed history or the exact formula preview off-thread.
                // The original hit set and command-time values remain authoritative.
                self.find_jobs.find_scan.as_mut().unwrap().worker = None;
                crate::recalc_sched::dispose_large_value(plan);
                return;
            }
            let deltas = plan.history.as_mut().unwrap().skip_sorted_cells(&conflicts);
            plan.changes = deltas.len();
            plan.sample = deltas.iter().take(sheetcore::revision::MAX_CELLS).cloned().collect();
            plan.conflicts += conflicts.len();
            if plan.changes == 0 { plan.history = None; }
            plan.sheets.retain(|_,(_,keys)| !keys.is_empty());
        }
        if plan.overwrite.is_some() {
            if !self.find.open || self.find.tab != 1 {
                self.cancel_find_scan();
                return;
            }
            let scan = self.find_jobs.find_scan.as_mut().unwrap();
            scan.worker = None;
            scan.review = Some(Box::new(FormulaReview { query: current, plan, confirmed: false }));
            self.status = crate::i18n::pick("等待确认将公式转为固定值", "Waiting for confirmation to replace formulas with values").into();
            return;
        }
        self.publish_replace_plan(plan);
    }

    fn publish_replace_plan(&mut self, plan: ReplacementPlan) {
        let large = plan.hits >= ASYNC_REPLACE_THRESHOLD;
        let commit_guard = self.find_jobs.find_scan.as_ref().unwrap().commit_guard.clone();
        let status = plan.status();
        let prepared = match self.prepare_replacement_tx(
            &commit_guard,
            large,
            plan.before,
            plan.sheets,
            plan.history,
            plan.sample,
            plan.changes,
            plan.formula_edit,
            None,
            status,
        ) {
            Ok(prepared) => prepared,
            Err(_) => {
                self.find_jobs.find_scan = None;
                return;
            }
        };
        self.find_jobs.find_scan = None;
        let _ = self.commit_prepared_replacement_tx(prepared);
    }

    fn find_cursor(&self) -> Hit {
        Hit {
            sheet: self.sheet_idx,
            row: self.sel.0,
            col: self.sel.1,
        }
    }

    fn navigation_query(&self) -> Query {
        let options = self.search_opts();
        let skip_hidden = options.skip_hidden;
        let track_style = !options.in_formula
            || options.in_comments
            || options.has_format_filter();
        let (sheet, rects) = self.search_scope();
        let gate = match sheet {
            Some(si) => crate::bg_gate::CoordGate::sheet(self.doc_uid, &self.wb, si)
                .unwrap_or_else(|| crate::bg_gate::CoordGate::workbook(self.doc_uid, &self.wb)),
            None => crate::bg_gate::CoordGate::workbook(self.doc_uid, &self.wb),
        };
        Query {
            needle: search::normalize_needle(&self.find.find, &options),
            order: self.search_order(),
            options,
            sheet,
            rects,
            gate,
            revisions: self
                .wb
                .sheets
                .iter()
                .enumerate()
                .filter(|(i, _)| sheet.is_none_or(|si| si == *i))
                .map(|(_, sh)| {
                    let protected = sh.protection.as_ref().is_some_and(|p| p.sheet);
                    SearchSheetRevision {
                        identity: sh.identity,
                        cells: sh.cell_version().clone(),
                        styles: if track_style || protected {
                            sh.display_style_revision()
                        } else {
                            0
                        },
                        coordinates: sh.coordinate_revision(),
                        visibility: if skip_hidden {
                            [
                                sh.hidden_rows.revision(),
                                sh.hidden_rows_user.revision(),
                                sh.hidden_cols.revision(),
                            ]
                        } else {
                            [0; 3]
                        },
                        protected,
                    }
                })
                .collect(),
            dates: if self.find.in_formula { Default::default() } else { self.wb.date_system },
        }
    }

    fn navigate_to_hit(
        &mut self,
        hit: Hit,
        rank: Option<(usize, usize)>,
        backwards: bool,
        wrapped: bool,
    ) {
        if self.sel_blocked_on(hit.sheet, hit.row, hit.col) {
            self.block_selection();
            return;
        }
        if hit.sheet != self.sheet_idx && !self.switch_sheet_view(hit.sheet) {
            return;
        }
        self.sel = (hit.row, hit.col);
        self.sel_end = self.sel;
        self.doc.view.extra_sel.clear();
        self.interaction.nav_rect = None;
        if let Some(nav) = &mut self.find_jobs.find_navigation {
            nav.visited_hit = true;
        }
        self.find.observed_sel = Some(self.current_sel_signature());
        self.find.scroll_to_hit = Some(hit);
        self.ensure_visible();
        self.find_location_status(hit, rank, backwards, wrapped);
    }

    /// 在查找结果中从 `start_idx` 沿指定方向最多遍历一圈，寻找首个位于可见工作表且允许选中的命中项。
    fn find_next_selectable_hit(
        &self,
        hits: &[Hit],
        start_idx: usize,
        backwards: bool,
        start_wrap: bool,
    ) -> Option<(usize, bool)> {
        let total = hits.len();
        if total == 0 {
            return None;
        }
        let mut wrap = start_wrap;
        let mut idx = start_idx % total;
        for step_n in 0..total {
            if step_n > 0 {
                if backwards {
                    if idx == 0 {
                        idx = total - 1;
                        wrap = true;
                    } else {
                        idx -= 1;
                    }
                } else if idx + 1 >= total {
                    idx = 0;
                    wrap = true;
                } else {
                    idx += 1;
                }
            }
            let h = hits[idx];
            if h.sheet < self.wb.sheets.len()
                && !self.wb.sheet(h.sheet).is_hidden()
                && !self.sel_blocked_on(h.sheet, h.row, h.col)
            {
                return Some((idx, wrap));
            }
        }
        None
    }

    /// 从查找结果列表点击跳转到指定命中单元格；若处于选区查找且尚未锁定选区，先锁定再跳转，
    /// 确保跳转后选区查找范围与结果列表保持完整。返回是否实际完成跳转。
    pub(super) fn jump_to_find_hit(&mut self, hit: Hit, rank: Option<(usize, usize)>) -> bool {
        if self.find.scope == 2 && self.find.session_rects.is_empty() {
            self.lock_find_rects();
        }
        let target = hit.sheet.min(self.wb.sheets.len().saturating_sub(1));
        if self.sel_blocked_on(target, hit.row, hit.col) {
            self.block_selection();
            return false;
        }
        if target != self.sheet_idx && !self.switch_sheet_view(target) {
            return false;
        }
        self.sel = (hit.row, hit.col);
        self.sel_end = (hit.row, hit.col);
        self.doc.view.extra_sel.clear();
        self.interaction.nav_rect = None;
        if let Some(nav) = &mut self.find_jobs.find_navigation {
            nav.visited_hit = true;
        }
        self.find.observed_sel = Some(self.current_sel_signature());
        self.ensure_visible();
        if let Some((i, total)) = rank {
            let where_ = &self.wb.sheet(target).name;
            let name = cell_name(hit.row, hit.col);
            self.status = format!("找到 {where_}!{name}（第 {}/{total} 处）", i + 1);
            self.note_truncated_navigation();
        }
        true
    }

    /// 在内嵌查找结果列表中用键盘 `↑`/`↓` 逐条切换并定位到目标命中单元格。
    pub(super) fn step_find_result_list(&mut self, hits: &[Hit], backwards: bool) {
        if hits.is_empty() {
            return;
        }
        let total = hits.len();
        let cur = Hit {
            sheet: self.sheet_idx,
            row: self.sel.0,
            col: self.sel.1,
        };
        let order = self
            .find_jobs
            .find_navigation
            .as_ref()
            .map_or_else(|| self.search_order(), |nav| nav.query.order);
        let cur_idx = search::position(hits, cur, order);
        let start_idx = match cur_idx {
            Some(i) if backwards => (i + total - 1) % total,
            Some(i) => (i + 1) % total,
            None if backwards => total - 1,
            None => 0,
        };
        let Some((visible_idx, _)) = visible_find_index(&self.wb, hits, start_idx, !backwards, false) else {
            self.status = "可见工作表中没找到".into();
            return;
        };
        let Some((next_idx, _)) = self.find_next_selectable_hit(hits, visible_idx, backwards, false) else {
            self.block_selection();
            return;
        };
        let hit = hits[next_idx];
        self.find.record_history();
        if self.jump_to_find_hit(hit, Some((next_idx, total))) {
            self.find.scroll_to_hit = Some(hit);
        }
    }

    /// 一键全选当前工作表的全部查找命中单元格（上限 2000 格），方便批量标色/加粗/复制/清除。
    pub(super) fn select_all_find_hits(&mut self) -> usize {
        const MAX_SELECT_ALL_HITS: usize = 2_000;
        if !self.find.has_query() {
            return 0;
        }
        if self.find.scope == 2 && self.find.session_rects.is_empty() {
            self.lock_find_rects();
        }
        self.ensure_navigation(true);
        let hits = {
            let Some(nav) = self.find_jobs.find_navigation.as_ref() else {
                return 0;
            };
            if nav.receiver.is_some() {
                self.status = "正在检索匹配结果，请等待完成后再全选命中".into();
                return 0;
            }
            Arc::clone(&nav.hits)
        };
        if hits.is_empty() {
            self.status = "没有可全选的命中单元格".into();
            return 0;
        }
        // `nav.hits` is strictly sorted by `SearchOrder` (with `sheet` as primary key) and unique
        // per `(sheet, row, col)`. Locate the target sheet slice in O(log H) without allocating a HashSet.
        fn sheet_slice(all: &[Hit], sheet: usize) -> &[Hit] {
            let start = all.partition_point(|h| h.sheet < sheet);
            let end = start + all[start..].partition_point(|h| h.sheet == sheet);
            &all[start..end]
        }
        let mut target_sheet = self.sheet_idx;
        if sheet_slice(&hits, target_sheet).is_empty() {
            let first_selectable_sheet = hits
                .iter()
                .find(|h| {
                    let si = h.sheet.min(self.wb.sheets.len().saturating_sub(1));
                    !self.wb.sheet(si).is_hidden() && !self.sel_blocked_on(si, h.row, h.col)
                })
                .map(|h| h.sheet.min(self.wb.sheets.len().saturating_sub(1)));
            let Some(next_sheet) = first_selectable_sheet else {
                if hits.iter().all(|h| self.wb.sheets.get(h.sheet).is_none_or(|s| s.is_hidden())) {
                    self.status = "可见的工作表中没有命中，命中单元格都在隐藏的工作表里".into();
                } else {
                    self.block_selection();
                }
                return 0;
            };
            if next_sheet != self.sheet_idx && !self.switch_sheet_view(next_sheet) {
                return 0;
            }
            target_sheet = self.sheet_idx;
        }
        let target_hits = sheet_slice(&hits, target_sheet);
        let sheet_total = target_hits.len();
        let other_sheets = hits.len().saturating_sub(sheet_total);
        let mut coords: Vec<(u32, u32)> = Vec::with_capacity(sheet_total.min(MAX_SELECT_ALL_HITS));
        let mut prev: Option<(u32, u32)> = None;
        let mut blocked_any = false;
        for h in target_hits.iter() {
            let pos = (h.row, h.col);
            if prev == Some(pos) {
                continue;
            }
            prev = Some(pos);
            if self.sel_blocked_on(target_sheet, pos.0, pos.1) {
                blocked_any = true;
                continue;
            }
            coords.push(pos);
            if coords.len() >= MAX_SELECT_ALL_HITS {
                break;
            }
        }
        if coords.is_empty() {
            if blocked_any {
                self.block_selection();
            } else {
                self.status = "当前工作表没有可全选的命中单元格".into();
            }
            return 0;
        }
        let first = coords[0];
        self.sel = first;
        self.sel_end = first;
        self.doc.view.extra_sel = coords[1..].iter().map(|&(r, c)| (r, c, r, c)).collect();
        self.interaction.nav_rect = None;
        self.find.observed_sel = Some(self.current_sel_signature());
        self.ensure_visible();
        let selected = coords.len();
        self.status = if self.find.clipped(&hits) {
            format!("已从当前清单选中 {selected} 处，{}", crate::find_replace::blank_limit_notice(false))
        } else if sheet_total > MAX_SELECT_ALL_HITS && other_sheets > 0 {
            format!(
                "已全选当前工作表前 {selected} 个命中单元格（本表共 {sheet_total} 处，上限 {MAX_SELECT_ALL_HITS}；另有 {other_sheets} 处位于其他工作表）"
            )
        } else if sheet_total > MAX_SELECT_ALL_HITS {
            format!(
                "已全选当前工作表前 {selected} 个命中单元格（共 {sheet_total} 处，上限 {MAX_SELECT_ALL_HITS}）"
            )
        } else if other_sheets > 0 {
            format!(
                "已全选当前工作表 {selected} 个命中单元格（另有 {other_sheets} 处位于其他工作表）"
            )
        } else {
            format!("已全选 {selected} 个命中单元格")
        };
        selected
    }

    fn find_location_status(
        &mut self,
        hit: Hit,
        rank: Option<(usize, usize)>,
        backwards: bool,
        wrapped: bool,
    ) {
        let where_ = &self.wb.sheet(hit.sheet).name;
        let name = cell_name(hit.row, hit.col);
        let edge = if !wrapped {
            ""
        } else if backwards {
            "，已到最前，从末尾继续"
        } else {
            "，已回到开头"
        };
        self.status = match rank {
            Some((i, total)) => format!("找到 {where_}!{name}（第 {}/{total} 处{edge}）", i + 1),
            None => format!("找到 {where_}!{name}（正在统计总数）"),
        };
        self.note_truncated_navigation();
    }

    fn note_truncated_navigation(&mut self) {
        if self.find_jobs.find_navigation.as_ref().is_some_and(|nav| self.find.clipped(&nav.hits)) {
            self.status.push_str("，");
            self.status.push_str(&crate::find_replace::blank_limit_notice(false));
        }
    }

    fn search_workbook(&self, query: &Query) -> Arc<Workbook> {
        let mut snapshot = Workbook::new_blank();
        snapshot.date_system = self.wb.date_system;
        let any_protected = self.wb.sheets.iter().enumerate().any(|(i, sh)| {
            query.sheet.is_none_or(|si| si == i)
                && sh.protection.as_ref().is_some_and(|p| p.sheet)
        });
        let needs_styles =
            !query.options.in_formula || query.options.has_format_filter() || any_protected;
        if needs_styles {
            snapshot.styles = self.wb.styles.clone();
        }
        snapshot.sheets = self.wb.sheets.iter().enumerate().map(|(i, sh)| {
            if query.sheet.is_none_or(|si| si == i) {
                let mut snap = sh.search_snapshot();
                // Read-only ownership snapshot. The worker's writable pages
                // intentionally omit it until rebase excludes conflicting hits.
                snap.spilled = sh.spilled.clone();
                if query.options.skip_hidden {
                    snap.hidden_rows = sh.hidden_rows.clone();
                    snap.hidden_rows_user = sh.hidden_rows_user.clone();
                    snap.hidden_cols = sh.hidden_cols.clone();
                }
                if query.options.in_comments {
                    snap.notes = sh.notes.clone();
                    snap.threads = sh.threads.clone();
                }
                snap
            } else {
                sheetcore::Sheet::default()
            }
        }).collect();
        Arc::new(snapshot)
    }

    fn ensure_navigation(&mut self, lock_rects: bool) {
        if lock_rects && self.find.scope == 2 && self.find.session_rect.is_none() {
            self.lock_find_rects();
        }
        let query = self.navigation_query();
        if self
            .find_jobs.find_navigation
            .as_ref()
            .is_none_or(|n| !n.current(&query, &self.wb))
        {
            self.find_jobs.find_navigation = None;
            self.find.hits = 0;
            let count: usize = self
                .wb
                .sheets
                .iter()
                .enumerate()
                .filter(|(i, _)| query.sheet.is_none_or(|si| si == *i))
                .map(|(_, sh)| {
                    let mut n = sh.len();
                    if query.options.includes_styled_blanks(&query.needle) {
                        n = n.saturating_add(sh.styles.len());
                    }
                    if query.options.in_comments {
                        n = n.saturating_add(sh.notes.len()).saturating_add(sh.threads.len());
                    }
                    n
                })
                .sum();
            let gate = query.gate;
            let query = Arc::new(query);
            let snapshot = self.search_workbook(&query);
            let mut nav = Navigation {
                visited_hit: false,
                query: query.clone(),
                gate,
                hits: Arc::default(),
                snapshot: snapshot.clone(),
                verified: Default::default(),
                summary: None,
                receiver: None,
                clipped: Arc::default(),
                cancel: Arc::new(AtomicBool::new(false)),
                pending: None,
            };
            if count <= 4096 {
                nav.hits = Arc::new(query.collect(&self.wb, &nav.cancel, &nav.clipped));
                if nav.clipped.load(Ordering::Relaxed) {
                    self.find.clipped_hits = Arc::downgrade(&nav.hits);
                }
            } else {
                let (tx, rx) = mpsc::channel();
                let cancel = nav.cancel.clone();
                let clipped = nav.clipped.clone();
                crate::bg_gate::spawn_named("cellan-find-navigation", move || {
                    let _ = tx.send(query.collect(&snapshot, &cancel, &clipped));
                });
                nav.receiver = Some(rx);
            }
            self.find_jobs.find_navigation = Some(nav);
        }
        self.finish_navigation_index();
    }

    pub(super) fn find_summary(&mut self, list: bool) {
        if list {
            self.find_jobs.find_scan = None;
        }
        if !self.find.has_query() {
            if !list {
                self.find.hits = 0;
                self.status = "命中 0 处".into();
            }
            return;
        }
        self.find.record_history();
        if let Some(nav) = self.find_jobs.find_navigation.as_mut() {
            nav.pending = None;
        }
        self.ensure_navigation(list);
        let Some(nav) = self.find_jobs.find_navigation.as_mut() else {
            return;
        };
        nav.pending = None;
        if nav.receiver.is_some() {
            nav.summary = Some(list);
            self.status = "正在统计查找结果…".into();
        } else {
            self.show_find_summary(list);
        }
    }

    fn show_find_summary(&mut self, list: bool) {
        let Some(nav) = self.find_jobs.find_navigation.as_ref() else {
            return;
        };
        self.find.hits = nav.hits.len();
        if list {
            self.find.find_all = nav.hits.clone();
            self.find.find_all_open = true;
            self.find.results_collapsed = false;
            self.status = format!("查找全部：{} 处", self.find.hits);
        } else {
            if self.find.open || self.find.find_all_open {
                self.find.find_all = nav.hits.clone();
            }
            let scope = match self.find.scope {
                1 => "整个工作簿",
                2 => "当前选区",
                _ => "当前工作表",
            };
            let mode = if self.find.in_formula {
                "公式"
            } else {
                "值"
            };
            let order = if self.find.order_column {
                "按列"
            } else {
                "按行"
            };
            self.status = format!("{scope}（{mode}/{order}）命中 {} 处", self.find.hits);
        }
        if self.find.clipped(&nav.hits) {
            self.status = format!("已列出 {} 处，{}", self.find.hits, crate::find_replace::blank_limit_notice(false));
        }
    }

    /// Only display completed hits for the search currently shown in the form.
    pub(super) fn current_find_hits(&self) -> Option<Arc<Vec<Hit>>> {
        let nav = self.find_jobs.find_navigation.as_ref()?;
        if nav.receiver.is_some() || !self.find.has_query() {
            return None;
        }
        let query = self.navigation_query();
        let current = *nav.query == query || nav.verified.borrow().as_ref() == Some(&query);
        current.then(|| Arc::clone(&nav.hits))
    }

    /// Only display a completed count for the search currently shown in the form.
    #[cfg(test)]
    pub(super) fn current_find_count(&self) -> Option<usize> {
        let nav = self.find_jobs.find_navigation.as_ref()?;
        if nav.receiver.is_some() || !self.find.has_query() {
            return None;
        }
        let query = self.navigation_query();
        let current = *nav.query == query || nav.verified.borrow().as_ref() == Some(&query);
        current.then(|| nav.hits.len())
    }

    pub(super) fn is_find_indexing(&self) -> bool {
        self.find_jobs.find_navigation
            .as_ref()
            .is_some_and(|nav| nav.receiver.is_some())
    }

    pub(super) fn refresh_inline_find_hits(&mut self) {
        if !self.find.has_query() {
            self.find.hits = 0;
            self.find.find_all = Default::default();
            return;
        }
        self.ensure_navigation(false);
        if let Some(hits) = self.current_find_hits() {
            self.find.hits = hits.len();
            self.find.find_all = hits;
        }
    }

    pub(super) fn indexing_find_summary(&self) -> bool {
        self.find_jobs.find_navigation
            .as_ref()
            .is_some_and(|nav| nav.summary.is_some())
    }

    pub(super) fn find_next(&mut self, backwards: bool) {
        if !self.find.has_query() {
            return;
        }
        self.find.record_history();
        self.ensure_navigation(true);
        let cur = self.find_cursor();
        let Some(nav) = self.find_jobs.find_navigation.as_mut() else {
            return;
        };
        nav.summary = None;
        let step = if !backwards {
            FindStep::Next
        } else if (self.find.open || self.find.find_all_open) && !nav.visited_hit {
            FindStep::Last
        } else {
            FindStep::Previous
        };
        if nav.receiver.is_none() {
            self.find.hits = nav.hits.len();
            if self.find.open || self.find.find_all_open {
                self.find.find_all = nav.hits.clone();
            }
            if let Some((start_i, start_wrap)) =
                step.index(&self.wb, &nav.hits, cur, nav.query.order)
            {
                let hits_arc = Arc::clone(&nav.hits);
                let total = hits_arc.len();
                if let Some((i, w)) =
                    self.find_next_selectable_hit(&hits_arc, start_i, backwards, start_wrap)
                {
                    self.navigate_to_hit(hits_arc[i], Some((i, total)), backwards, w);
                } else {
                    self.block_selection();
                }
            } else if nav.hits.is_empty() {
                self.status = "没找到".into();
            } else {
                self.status = "可见工作表中没找到".into();
            }
        } else {
            if let Some(p) = nav.pending.as_mut() {
                if !p.steps.is_empty()
                    && p.cursor == cur
                    && p.selection_end == self.sel_end
                    && p.extra_selection == self.doc.view.extra_sel
                {
                    p.steps.push(if backwards { FindStep::Previous } else { FindStep::Next });
                    return;
                }
            }
            let nearby = match step {
                FindStep::Last => None,
                _ => nav.query.nearby(&self.wb, cur, backwards),
            };
            let mut steps = Vec::new();
            if let Some(hit) = nearby {
                self.navigate_to_hit(hit, None, backwards, false);
            } else {
                self.status = "正在查找…".into();
                steps.push(step);
            }
            let pending = Pending {
                cursor: self.find_cursor(),
                selection_end: self.sel_end,
                extra_selection: self.doc.view.extra_sel.clone(),
                status: self.status.clone(),
                steps,
            };
            self.find_jobs.find_navigation.as_mut().unwrap().pending = Some(pending);
        }
    }

    fn accepts_pending_index(&self, nav: &Navigation) -> bool {
        if nav.gate.is_stale(self.doc_uid, &self.wb) {
            return false;
        }
        let current = self.navigation_query();
        if self.find_jobs.find_scan.as_ref().is_some_and(|r| Arc::ptr_eq(&r.query, &nav.query)) {
            return nav.query.same_request(&current);
        }
        nav.current(&current, &self.wb)
    }

    pub(super) fn poll_navigation(&mut self, ctx: &egui::Context) {
        if self
            .find_jobs.find_navigation
            .as_ref()
            .is_some_and(|nav| nav.receiver.is_some() && !self.accepts_pending_index(nav))
        {
            self.find_jobs.find_navigation = None;
            return;
        }
        self.finish_navigation_index();
        if self.find_jobs.find_scan.as_ref().is_some_and(|s| s.review.is_none()) {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
        if self
            .find_jobs.find_navigation
            .as_ref()
            .is_some_and(|n| n.receiver.is_some())
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
    }

    fn finish_navigation_index(&mut self) {
        let Some(rx) = self
            .find_jobs.find_navigation
            .as_ref()
            .and_then(|nav| nav.receiver.as_ref())
        else {
            return;
        };
        let hits = match rx.try_recv() {
            Ok(hits) => hits,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.find_jobs.find_navigation = None;
                return;
            }
        };
        if !self.accepts_pending_index(self.find_jobs.find_navigation.as_ref().unwrap()) {
            self.find_jobs.find_navigation = None;
            return;
        }
        let cur = self.find_cursor();
        let nav = self.find_jobs.find_navigation.as_mut().unwrap();
        nav.receiver = None;
        nav.hits = Arc::new(hits);
        if nav.clipped.load(Ordering::Relaxed) {
            self.find.clipped_hits = Arc::downgrade(&nav.hits);
        }
        self.find.hits = nav.hits.len();
        if self.find.open || self.find.find_all_open {
            self.find.find_all = nav.hits.clone();
        }
        if let Some(list) = nav.summary.take() {
            self.show_find_summary(list);
            return;
        }
        let hits = Arc::clone(&nav.hits);
        let order = nav.query.order;
        let Some(p) = nav.pending.take() else { return };
        if p.cursor != cur || p.selection_end != self.sel_end || p.extra_selection != self.doc.view.extra_sel
        {
            return;
        }
        if hits.is_empty() {
            if p.status == self.status {
                self.status = "没找到".into();
            }
            return;
        }
        let mut hit = cur;
        let mut rank = search::position(&hits, hit, order);
        if p.steps.is_empty() {
            if let Some(i) = rank.filter(|_| p.status == self.status) {
                let total = hits.len();
                self.find_location_status(hit, Some((i, total)), false, false);
            }
            return;
        }
        let mut wrap = false;
        let mut backwards = false;
        for step in p.steps {
            let Some((start_i, start_wrap)) = step.index(&self.wb, &hits, hit, order) else {
                if self.status == p.status {
                    self.status = "可见工作表中没找到".into();
                }
                return;
            };
            let step_backwards = !matches!(step, FindStep::Next);
            let Some((i, wrapped)) =
                self.find_next_selectable_hit(&hits, start_i, step_backwards, start_wrap)
            else {
                if self.status == p.status {
                    self.block_selection();
                }
                return;
            };
            hit = hits[i];
            rank = Some(i);
            wrap = wrapped;
            backwards = step_backwards;
        }
        if let Some(i) = rank {
            let total = hits.len();
            let status = (self.status != p.status).then(|| self.status.clone());
            self.navigate_to_hit(hit, Some((i, total)), backwards, wrap);
            if let Some(status) = status {
                self.status = status;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Small fixtures, real replacement plan. The presentation and the handler must both enforce completeness.
    fn m309_replaced(path: &std::path::Path, base: Workbook) -> Box<SheetApp> {
        sheetcore::xlsx::save_atomic(path, &base).unwrap();
        let mut a = SheetApp::new_with_context(&egui::Context::default(), None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.autosave = false;
        a.wb = sheetcore::xlsx::load(path).unwrap();
        a.find.open = true;
        a.find.tab = 1;
        a.find.find = "X".into();
        a.find.replace = "Y".into();
        a.find.scope = 1;
        a.find.in_formula = false;
        a.find.use_wildcards = false;
        a.find.whole_cell = true;
        a.find.match_case = false;
        a.ensure_navigation(false);
        a.replace_all();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while a.find_jobs.find_scan.is_some() {
            a.poll_find_scan();
            assert!(std::time::Instant::now() < deadline, "replace: {}", a.status);
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
        assert!(!a.doc.audit.rev.is_empty(), "need a local revision for a named workbook");
        a
    }

    #[test]
    fn m309_only_complete_revisions_can_revert_at_the_sample_limit() {
        let env = crate::test_env::TestEnv::new("m309-rev-sample");
        env.sc("SC_AUTO_SHARE", "0");
        let lim = sheetcore::revision::MAX_CELLS as u32;
        for n in [lim - 1, lim, lim + 1] {
            let path = env.path(&format!("sample-{n}.xlsx"));
            let mut w = Workbook::new_blank();
            for r in 0..n {
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, 0).set(
                    r,
                    0,
                    Cell { value: Value::text("X"), formula: None },
                );
            }
            let mut a = m309_replaced(&path, w);
            let check = |w: &Workbook, text: &str| {
                for r in 0..n {
                    assert_eq!(w.sheet(0).value(r, 0), Value::text(text), "row {}", r + 1);
                }
            };
            check(&a.wb, "Y");
            let idx = a.doc.audit.rev.len() - 1;
            assert_eq!(a.doc.audit.rev[idx].cells.len(), lim.min(n) as usize);
            let rows = a.build_operation_rows();
            assert!(!rows.is_empty(), "sample must stay visible");
            let clickable = rows.iter().any(|r| r.revert_rev_idx == Some(idx));
            let before = (a.undo.depth(), a.doc_gen, a.wb.dirty);
            // Also simulate a stale row command after the UI has lost the option.
            a.revert_revision(idx);
            if n <= lim {
                assert!(clickable, "all entries fit exactly");
                check(&a.wb, "X");
            } else {
                assert_eq!((a.undo.depth(), a.doc_gen, a.wb.dirty), before);
                check(&a.wb, "Y");
                assert!(!clickable, "truncated sample must be read-only");
                assert!(a.apply_undo(false), "normal history must still restore every row");
                check(&a.wb, "X");
            }
            let p = env.path(&format!("end-{n}.xlsx"));
            sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
            check(&sheetcore::xlsx::load(&p).unwrap(), "X");
        }
    }

    #[test]
    fn m309_two_sheet_revision_does_not_revert_a_bystander_at_the_same_address() {
        let env = crate::test_env::TestEnv::new("m309-rev-sheets");
        env.sc("SC_AUTO_SHARE", "0");
        for (r, c, other, ordinary_undo) in
            [(0, 1, "Y", true), (0, 1, "Y", false), (7, 3, "Y", false), (0, 1, "Z", false)]
        {
            let path = env.path(&format!("pair-{r}-{other}-{ordinary_undo}.xlsx"));
            let mut w = Workbook::new_blank();
            w.sheets.push(sheetcore::Sheet::new("Other"));
            for (si, row, col, v) in [(0, 0, 0, "X"), (0, r, c, other), (1, r, c, "X")] {
                crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, si).set(
                    row,
                    col,
                    Cell { value: Value::text(v), formula: None },
                );
            }
            let mut a = m309_replaced(&path, w);
            let check = |w: &Workbook, v: &str| {
                assert_eq!(w.sheet(0).value(0, 0), Value::text(v));
                assert_eq!(w.sheet(0).value(r, c), Value::text(other), "first sheet bystander");
                assert_eq!(w.sheet(1).value(r, c), Value::text(v), "second sheet target");
            };
            check(&a.wb, "Y");
            if ordinary_undo {
                assert!(a.apply_undo(false));
            } else {
                let idx = a.doc.audit.rev.len() - 1;
                assert!(a.build_operation_rows().iter().any(|row| row.revert_rev_idx == Some(idx)));
                a.revert_revision(idx);
            }
            check(&a.wb, "X");
            let out = env.path(&format!("restored-{r}-{other}-{ordinary_undo}.xlsx"));
            sheetcore::xlsx::save_atomic(&out, &a.wb).unwrap();
            check(&sheetcore::xlsx::load(&out).unwrap(), "X");
            if !ordinary_undo {
                assert!(crate::structural_ops::apply_undo_atomic(&mut *a, false));
                check(&a.wb, "Y");
            }
        }
    }

    // Additional guard. A real post-edit to the second target must reject the whole revert.
    #[test]
    fn m309_late_change_on_second_revision_target_preserves_both_sheets() {
        let env = crate::test_env::TestEnv::new("m309-rev-batch-conflict");
        env.sc("SC_AUTO_SHARE", "0");
        let path = env.path("conflict.xlsx");
        let mut w = Workbook::new_blank();
        w.sheets.push(sheetcore::Sheet::new("Other"));
        for (si, r, c, v) in [(0, 0, 0, "X"), (0, 7, 3, "Y"), (1, 7, 3, "X")] {
            crate::test_env::FixtureSheets::fixture_sheet_mut(&mut w, si).set(
                r,
                c,
                Cell { value: Value::text(v), formula: None },
            );
        }
        let mut a = m309_replaced(&path, w);
        let idx = a.doc.audit.rev.len() - 1;
        assert_eq!(a.wb.sheet(1).value(7, 3), Value::text("Y"));
        a.switch_sheet_view(1);
        assert_eq!(a.sheet_idx, 1);
        a.sel = (7, 3);
        a.sel_end = a.sel;
        a.begin_edit(Some("Z".into()));
        assert!(a.commit_edit(None));
        let before = (a.doc_gen, a.undo.depth(), a.undo.top_undo_id());
        a.revert_revision(idx);
        assert_eq!(a.wb.sheet(0).value(0, 0), Value::text("Y"));
        assert_eq!(a.wb.sheet(0).value(7, 3), Value::text("Y"));
        assert_eq!(a.wb.sheet(1).value(7, 3), Value::text("Z"));
        assert_eq!((a.doc_gen, a.undo.depth(), a.undo.top_undo_id()), before);
    }

    // Two physical B1 entries, two different source values restored by one command,
    // two later structural operations, and the previous name assigned to a third sheet.
    // A duplicate display text cannot identify the target.
    #[test]
    fn m309_pending_revert_keeps_two_same_addresses_distinct_through_later_structure() {
        use crate::test_env::FixtureSheets as _;
        use sheetcore::{structural::Structural, xlsx};
        let env = crate::test_env::TestEnv::new("m309-pending-join");
        env.sc("SC_AUTO_SHARE", "0");
        for changed in [false, true] {
            let path = env.path(&format!("pending-{changed}.xlsx"));
            let mut w = Workbook::new_blank();
            w.fixture_sheet_mut(0).name = "Origin".into();
            w.sheets.push(sheetcore::Sheet::new("Second"));
            w.sheets.push(sheetcore::Sheet::new("Decoy"));
            for (si, row, col, v) in [(0, 0, 1, "X"), (1, 0, 1, "x"), (0, 0, 2, "Y"), (2, 0, 1, "Y")] {
                w.fixture_sheet_mut(si).set(row, col, Cell { value: Value::text(v), formula: None });
            }
            let mut a = m309_replaced(&path, w);
            let idx = a.doc.audit.rev.len() - 1;
            assert_eq!(a.doc.audit.rev[idx].cells.len(), 2, "case-insensitive replacement");
            for si in 0..3 {
                assert_eq!(a.wb.sheets[si].value(0, 1), Value::text("Y"));
            }
            assert!(a.set_sheet_name(0, "Renamed"));
            assert!(a.set_sheet_name(2, "Origin"));
            a.apply_local_structural(0, Structural::DeleteCols { at: 0, n: 1 });
            a.switch_sheet_view(1);
            a.apply_local_structural(1, Structural::InsertRows { at: 0, n: 1 });
            let verify = |b: &Workbook, v0: &str, v1: &str| {
                assert_eq!(b.sheets[0].name, "Renamed");
                assert_eq!(b.sheets[2].name, "Origin");
                assert_eq!(b.sheets[0].value(0, 0), Value::text(v0));
                assert_eq!(b.sheets[0].value(0, 1), Value::text("Y"), "decoy at old B1");
                assert_eq!(b.sheets[1].value(0, 1), Value::Empty);
                assert_eq!(b.sheets[1].value(1, 1), Value::text(v1));
                assert_eq!(b.sheets[2].value(0, 1), Value::text("Y"), "sheet-name reuse");
            };
            verify(&a.wb, "Y", "Y");
            if changed {
                assert_eq!(a.sheet_idx, 1);
                crate::audit_history_tests::type_in(&mut a, 1, 1, "Z");
                verify(&a.wb, "Y", "Z");
            }
            let stamp = |a: &SheetApp| {
                (a.doc_gen, a.undo.depth(), a.undo.top_undo_id(), a.wb.dirty, a.doc.audit.rev.len())
            };
            let before = stamp(&a);
            let visible = a.build_operation_rows().iter().any(|row| row.revert_rev_idx == Some(idx));
            a.revert_revision(idx);
            if changed {
                assert_eq!(stamp(&a), before);
                verify(&a.wb, "Y", "Z");
            } else {
                assert!(visible, "complete two-cell operation");
                verify(&a.wb, "X", "x");
                assert!(crate::structural_ops::apply_undo_atomic(&mut *a, false));
                verify(&a.wb, "Y", "Y");
                assert!(crate::structural_ops::apply_undo_atomic(&mut *a, true));
                verify(&a.wb, "X", "x");
            }
            let out = env.path(&format!("out-{changed}.xlsx"));
            xlsx::save_atomic(&out, &a.wb).unwrap();
            let disk = xlsx::load(&out).unwrap();
            if changed {
                verify(&disk, "Y", "Z");
            } else {
                verify(&disk, "X", "x");
            }
        }
    }

    // A single surviving target is insufficient for a two-sheet group.
    #[test]
    fn m309_deleted_revision_owner_cannot_be_replaced_by_a_sheet_with_the_same_name_and_value() {
        use crate::test_env::FixtureSheets as _;
        let env = crate::test_env::TestEnv::new("m309-deleted-owner");
        env.sc("SC_AUTO_SHARE", "0");
        let mut w = Workbook::new_blank();
        w.fixture_sheet_mut(0).name = "Keep".into();
        w.sheets.push(sheetcore::Sheet::new("Deleted"));
        w.sheets.push(sheetcore::Sheet::new("Decoy"));
        for (si, text) in [(0, "X"), (1, "x"), (2, "Y")] {
            w.fixture_sheet_mut(si).set(0, 1, Cell { value: Value::text(text), formula: None });
        }
        let mut a = m309_replaced(&env.path("input.xlsx"), w);
        let idx = a.doc.audit.rev.len() - 1;
        assert_eq!(a.doc.audit.rev[idx].cells.len(), 2);
        let owner = a.wb.sheet(1).identity;
        let decoy = a.wb.sheet(2).identity;
        a.delete_sheet_immediate(1);
        assert_eq!(a.wb.sheets.len(), 2, "{}", a.status);
        assert_eq!(a.wb.sheet(1).identity, decoy);
        assert_ne!(owner, decoy);
        assert!(a.set_sheet_name(1, "Deleted"));
        assert_eq!(a.doc.audit.rev[idx].cells.len(), 2);
        let stamp = |a: &SheetApp| (a.doc_gen, a.undo.depth(), a.undo.top_undo_id(), a.wb.dirty);
        let before = stamp(&a);
        assert!(!a.build_operation_rows().iter().any(|row| row.revert_rev_idx == Some(idx)));
        a.revert_revision(idx);
        assert_eq!(stamp(&a), before);
        let check = |w: &Workbook| {
            assert_eq!(w.sheets.len(), 2);
            assert_eq!(w.sheet(1).name, "Deleted");
            for si in 0..2 {
                assert_eq!(w.sheet(si).value(0, 1), Value::text("Y"));
            }
        };
        check(&a.wb);
        let dst = env.path("after.xlsx");
        sheetcore::xlsx::save_atomic(&dst, &a.wb).unwrap();
        check(&sheetcore::xlsx::load(&dst).unwrap());
    }

    #[test]
    fn rendered_text_replacement_roundtrips_the_body_without_its_format_literals() {
        use crate::test_env::FixtureSheets as _;
        let env = crate::test_env::TestEnv::new("m2-replace-rendered");
        let _lang = env.chinese_controls();
        for all in [false, true] {
            for (find, replace, stored) in [
                ("TAG", "NEW", Some("NEW")),
                ("TAG", "名称", Some("名称")),
                ("PRE", "prefix", None),
                ("E-T", "XX", None),
            ] {
                let ctx = egui::Context::default();
                let mut a = SheetApp::new_with_context(&ctx, None);
                let format = a.wb.styles.intern(sheetcore::style::CellStyle {
                    format: r#"0.00;-0.00;0;"PRE-"@"-件""#.into(),
                    ..Default::default()
                });
                let s = a.wb.fixture_sheet_mut(0);
                s.set(
                    0,
                    0,
                    Cell {
                        value: Value::text("TAG"),
                        formula: None,
                    },
                );
                s.set_style(0, 0, format);
                a.wb.dirty = false;
                a.find.open = true;
                a.find.tab = 1;
                a.find.find = find.into();
                a.find.replace = replace.into();
                assert_eq!(a.wb.display_cell(0, 0, 0), "PRE-TAG-件");
                if all {
                    a.replace_all();
                } else {
                    a.replace_current();
                }
                let wanted = stored.unwrap_or("TAG");
                let check = |w: &Workbook| {
                    assert_eq!(w.sheet(0).value(0, 0), Value::text(wanted));
                    assert_eq!(w.display_cell(0, 0, 0), format!("PRE-{wanted}-件"));
                };
                assert_eq!(a.undo.depth(), (usize::from(stored.is_some()), 0));
                assert_eq!(a.wb.dirty, stored.is_some());
                check(&a.wb);
                if stored.is_none() {
                    assert!(a.status.contains("显示格式"), "{}", a.status);
                    continue;
                }
                let path = env.path(&format!("decorated-{replace}-{all}.xlsx"));
                let choice = if replace.is_ascii() { replace } else { "cn" };
                sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
                env.retain_xlsx(&format!("render462-{all}-{choice}"), &path);
                check(&sheetcore::xlsx::load(&path).unwrap());
                assert!(a.apply_undo(false));
                assert_eq!(a.wb.sheet(0).value(0, 0), Value::text("TAG"));
                assert!(a.apply_undo(true));
                check(&a.wb);
            }
        }
    }

    #[test]
    fn replacing_a_complete_expression_with_nothing_removes_its_cached_value() {
        let env = crate::test_env::TestEnv::new("m2-replace-clear");
        for all in [false, true] {
            for manual in [true, false] {
                let ctx = egui::Context::default();
                let mut a = formula_review_app(&ctx, 0);
                a.wb.calc_manual = manual;
                a.doc.calc.manual_calc = manual;
                a.find.in_formula = true;
                a.find.replace_formula_results = false;
                a.find.find = "=2+2".into();
                a.find.replace.clear();
                if all {
                    a.replace_all();
                    await_formula_review(&mut a, 1);
                    let job = a.find_jobs.find_scan.as_mut().unwrap();
                    assert_eq!(job.formula_review().unwrap().1.cleared, 1);
                    job.confirm_formula_review();
                    a.poll_find_scan();
                } else {
                    a.replace_current();
                }
                let check = |w: &Workbook| {
                    assert_eq!(w.sheet(0).value(0, 0), Value::Empty);
                    assert!(w.sheet(0).authored_input(0, 0).is_none());
                    assert_eq!(w.sheet(0).formula_of(0, 1), Some("=2+2"));
                };
                check(&a.wb);
                assert_eq!(a.undo.depth(), (1, 0));
                let path = env.path(&format!("cleared-{all}-{manual}.xlsx"));
                sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
                env.retain_xlsx(&format!("clear501-{all}-{manual}"), &path);
                check(&sheetcore::xlsx::load(&path).unwrap());
                assert!(a.apply_undo(false));
                assert_eq!(a.wb.sheet(0).formula_of(0, 0), Some("=2+2"));
                assert!(a.apply_undo(true));
                check(&a.wb);
            }
        }
    }

    #[test]
    fn replacing_a_formula_result_with_an_equals_sign_keeps_the_confirmed_value_literal() {
        use crate::test_env::FixtureSheets as _;
        let env = crate::test_env::TestEnv::new("m2-replace-fixed");
        for all in [false, true] {
            let ctx = egui::Context::default();
            let mut a = formula_review_app(&ctx, 0);
            a.find.replace = "=C1".into();
            if all {
                a.replace_all();
                await_formula_review(&mut a, 1);
                let job = a.find_jobs.find_scan.as_mut().unwrap();
                assert!(
                    job.formula_review()
                        .unwrap()
                        .1
                        .example
                        .after
                        .formula
                        .is_none()
                );
                job.confirm_formula_review();
                a.poll_find_scan();
            } else {
                a.replace_current();
            }
            let check = |w: &Workbook| {
                assert_eq!(w.sheet(0).value(0, 0), Value::text("=C1"));
                assert!(w.sheet(0).formula_of(0, 0).is_none());
            };
            check(&a.wb);
            assert!(a.apply_undo(false));
            assert_eq!(a.wb.sheet(0).formula_of(0, 0), Some("=2+2"));
            assert!(a.apply_undo(true));
            a.wb.fixture_sheet_mut(0).set(
                0,
                2,
                Cell {
                    value: Value::Number(81.),
                    formula: None,
                },
            );
            sheetcore::formula::recalc_all_force(&mut a.wb);
            check(&a.wb);
            let path = env.path(&format!("literal-{all}.xlsx"));
            sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
            env.retain_xlsx(&format!("literal534-{all}"), &path);
            check(&sheetcore::xlsx::load(&path).unwrap());
        }
    }

    fn formula_review_app(ctx: &egui::Context, literals: usize) -> Box<SheetApp> {
        let mut app = SheetApp::new_with_context(ctx, None);
        let matching = Cell { value: Value::Number(4.), formula: Some("=2+2".into()) };
        app.wb.sheets[0].set(0, 0, matching.clone());
        app.wb.sheets[0].set(0, 1, matching);
        app.wb.sheets[0].hidden_cols.insert(1);
        app.wb.sheets[0].set(0, 2, Cell { value: Value::Number(5.), formula: Some("=2+3".into()) });
        for r in 1..=literals as u32 {
            app.wb.sheets[0].set(r, 0, Cell { value: Value::Number(4.), formula: None });
        }
        app.find.open = true;
        app.find.tab = 1;
        app.find.find = "4".into();
        app.find.replace = "9".into();
        app.find.whole_cell = true;
        app.find.skip_hidden = true;
        app.find.replace_formula_results = true;
        app
    }

    fn await_formula_review(app: &mut SheetApp, expected: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while app.find_jobs.find_scan.as_ref().is_some_and(|s| s.formula_review().is_none()) {
            app.poll_find_scan();
            assert!(std::time::Instant::now() < deadline, "{}", app.status);
            std::thread::yield_now();
        }
        let (total, impact) = app.find_jobs.find_scan.as_ref().and_then(Replacement::formula_review)
            .unwrap_or_else(|| panic!("missing formula review: {}", app.status));
        assert_eq!((total, impact.count), (expected, 1));
        assert_eq!((impact.example.sheet, impact.example.row, impact.example.col), (0, 0, 0));
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
    }

    #[test]
    fn formula_review_click_cancel_confirm_undo_and_roundtrip() {
        let env = crate::test_env::TestEnv::new("replace-review-dialog");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = formula_review_app(&ctx, 1);
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let draw = |app: &mut SheetApp, events| {
            ctx.run(egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024., 720.))),
                events, ..Default::default()
            }, |ctx| {
                app.poll_find_scan();
                app.poll_navigation(ctx);
                app.find_dialog(ctx);
            })
        };
        let click = |app: &mut SheetApp, label: &str| {
            for _ in 0..4 { let _ = draw(app, vec![]); }
            let out = draw(app, vec![]);
            let texts: Vec<_> = out.shapes.iter().filter_map(|s| match &s.shape {
                egui::Shape::Text(t) if s.clip_rect.contains(t.pos + t.galley.size() * 0.5) =>
                    Some((t.galley.text(), t.pos + t.galley.size() * 0.5)),
                _ => None,
            }).collect();
            let pos = texts.iter().find(|(t, _)| *t == label)
                .unwrap_or_else(|| panic!("missing {label}: {texts:?}")).1;
            if label == "确认替换" {
                for expected in ["将修改 2 个单元格，其中 1 个公式将变为固定值", "!A1", "=2+2", "替换后  9"] {
                    assert!(texts.iter().any(|(t, _)| t.contains(expected)), "{texts:?}");
                }
            }
            let _ = draw(app, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = draw(app, vec![egui::Event::PointerButton {
                    pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
                }]);
            }
            let _ = draw(app, vec![]);
        };
        click(&mut app, "全部替换");
        await_formula_review(&mut app, 2);
        let selected = app.sel;
        for key in [egui::Key::ArrowDown, egui::Key::Enter] {
            for pressed in [true, false] {
                let _ = draw(&mut app, vec![egui::Event::Key {
                    key, physical_key: None, pressed, repeat: false, modifiers: egui::Modifiers::NONE,
                }]);
            }
        }
        assert_eq!(app.sel, selected);
        await_formula_review(&mut app, 2);
        click(&mut app, "取消");
        assert!(app.find_jobs.find_scan.is_none());
        assert!(!app.wb.dirty);
        assert_eq!(app.undo.depth(), (0, 0));
        click(&mut app, "全部替换");
        await_formula_review(&mut app, 2);
        click(&mut app, "确认替换");
        assert_eq!(app.undo.depth(), (1, 0), "{}", app.status);
        let check = |wb: &Workbook| {
            assert_eq!(wb.sheet(0).value(0, 0), Value::Number(9.));
            assert!(wb.sheet(0).get(0, 0).unwrap().formula.is_none());
            assert_eq!(wb.sheet(0).value(1, 0), Value::Number(9.));
            assert_eq!(wb.sheet(0).get(0, 1).unwrap().formula.as_deref(), Some("=2+2"));
            assert_eq!(wb.sheet(0).get(0, 2).unwrap().formula.as_deref(), Some("=2+3"));
        };
        check(&app.wb);
        let path = env.path("reviewed.xlsx");
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        check(&sheetcore::xlsx::load(&path).unwrap());
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).get(0, 0).unwrap().formula.as_deref(), Some("=2+2"));
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(4.));
        assert!(app.apply_undo(true));
        check(&app.wb);
        app.find.clear_session_transient();
        assert!(!app.find.replace_formula_results);
    }

    #[test]
    fn formula_review_uses_workbook_date_system_for_display_and_commit() {
        let _env = crate::test_env::TestEnv::new("replace-review-date");
        let ctx = egui::Context::default();
        let mut app = formula_review_app(&ctx, 0);
        app.wb.date_system = sheetcore::model::DateSystem::D1904;
        let mut style = app.wb.styles.get(0).clone();
        style.format = "yyyy-mm-dd".into();
        let style = app.wb.styles.intern(style);
        let value = sheetcore::input_parse::parse_cell_input("2026-11-25", "", app.wb.date_system).value;
        app.wb.sheets[0].set(0, 0, Cell { value, formula: Some("=DATE(2026,11,25)".into()) });
        app.wb.sheets[0].set_style(0, 0, style);
        app.find.find = "2026".into();
        app.find.replace = "2027".into();
        app.find.whole_cell = false;
        app.replace_all();
        await_formula_review(&mut app, 1);
        let scan = app.find_jobs.find_scan.as_mut().unwrap();
        let example = &scan.formula_review().unwrap().1.example;
        assert_eq!(sheetcore::style::format_cell_value_display(
            &example.after.value, example.after_style, &app.wb.styles, app.wb.date_system,
        ), "2027-11-25");
        scan.confirm_formula_review();
        app.poll_find_scan();
        assert_eq!(sheetcore::style::format_cell_display(
            app.wb.sheet(0), &app.wb.styles, app.wb.date_system, 0, 0,
        ), "2027-11-25");
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).get(0, 0).unwrap().formula.as_deref(), Some("=DATE(2026,11,25)"));
    }

    #[test]
    fn formula_review_rejects_stale_inputs_visibility_and_late_locks() {
        let _env = crate::test_env::TestEnv::new("replace-review-stale");
        let ctx = egui::Context::default();
        for change in 0..6 {
            let mut app = formula_review_app(&ctx, 1);
            app.replace_all();
            await_formula_review(&mut app, 2);
            app.find_jobs.find_scan.as_mut().unwrap().confirm_formula_review();
            match change {
                0 => { app.wb.sheets[0].hidden_cols.remove(&1); }
                1 => app.find.replace = "12".into(),
                2 => app.find.open = false,
                3 => app.wb.sheets[0].set(1, 0, text("peer edit")),
                4 => { app.doc.collab.locks.request(0, 1, 0, 66, "late holder", app.lock_now()); }
                _ => app.find.replace_formula_results = false,
            }
            app.poll_find_scan();
            assert!(app.find_jobs.find_scan.is_none(), "change {change}: {}", app.status);
            assert_eq!(app.undo.depth(), (0, 0), "change {change}: {}", app.status);
            assert!(!app.wb.dirty);
            assert_eq!(app.wb.sheet(0).get(0, 0).unwrap().formula.as_deref(), Some("=2+2"));
            if change == 3 { assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("peer edit".into())); }
        }
    }

    #[test]
    fn formula_review_counts_only_changes_across_worker_threshold() {
        let _env = crate::test_env::TestEnv::new("replace-review-worker");
        let ctx = egui::Context::default();
        for total in [ASYNC_REPLACE_THRESHOLD - 1, ASYNC_REPLACE_THRESHOLD, ASYNC_REPLACE_THRESHOLD + 1] {
            let mut app = formula_review_app(&ctx, total - 1);
            app.replace_all();
            await_formula_review(&mut app, total);
            app.find_jobs.find_scan.as_mut().unwrap().confirm_formula_review();
            app.poll_find_scan();
            assert_eq!(app.undo.depth(), (1, 0), "{}", app.status);
            assert_eq!(app.wb.sheet(0).value(total as u32 - 1, 0), Value::Number(9.));
            assert!(app.apply_undo(false));
            assert_eq!(app.wb.sheet(0).get(0, 0).unwrap().formula.as_deref(), Some("=2+2"));
        }
        let mut app = formula_review_app(&ctx, 1);
        app.find.replace = "4".into();
        app.replace_all();
        assert!(app.find_jobs.find_scan.is_none());
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
        app.find.replace.clear();
        app.replace_all();
        await_formula_review(&mut app, 2);
        let scan = app.find_jobs.find_scan.as_ref().unwrap();
        assert_eq!(scan.formula_review().unwrap().1.cleared, 1);
        app.cancel_find_scan();
        assert_eq!(app.wb.sheet(0).get(0, 0).unwrap().formula.as_deref(), Some("=2+2"));
    }

    #[test]
    fn selection_search_reuses_unaffected_hits_and_uses_command_time_replacement_baseline() {
        let _env = crate::test_env::TestEnv::new("selection-find-inputs");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(sheetcore::Sheet::new("Other"));
        let value = |f| Cell { value: Value::Number(0.5), formula: f };
        app.wb.sheets[0].set(5,0,value(Some("=1/2".into())));
        app.sel = (1,0);
        app.sel_end = (7,0);
        app.find.scope = 2;
        app.find.find = "0.5".into();
        app.ensure_navigation(true);
        let original = app.find_jobs.find_navigation.as_ref().unwrap().query.clone();
        let mut percentage = app.wb.styles.get(0).clone();
        percentage.format = "0%".into();
        let percent = app.wb.styles.intern(percentage);
        app.wb.sheets[0].set_style(20,0,percent);
        app.wb.sheets[0].set(8,0,text("0.5"));
        app.wb.sheets[1].set(5,0,text("0.5"));
        app.doc_gen += 1;
        app.workspace.wb_epoch += 1;
        app.wb.sheets[0].set(5,0,value(None)); // same displayed value before Replace All
        app.ensure_navigation(true);
        assert!(Arc::ptr_eq(&original, &app.find_jobs.find_navigation.as_ref().unwrap().query));
        app.find.replace = "7".into();
        app.start_replace_scan();
        assert_eq!(app.wb.sheets[0].value(5,0), Value::Number(7.0));
        app.find.find = "700%".into();
        app.ensure_navigation(true);
        assert!(app.find_jobs.find_navigation.as_ref().unwrap().hits.is_empty());
        app.wb.sheets[0].set_style(5,0,percent);
        app.ensure_navigation(true);
        assert_eq!(app.find_jobs.find_navigation.as_ref().unwrap().hits.len(), 1);
    }

    #[test]
    fn replacement_during_collaboration_preserves_changed_hits_and_commits_survivors() {
        let _env = crate::test_env::TestEnv::new("replace-concurrent-room");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(sheetcore::Sheet::new("Other"));
        for r in 0..5_000 { app.wb.sheets[0].set(r, 0, text(if r < 2 { "old" } else { "x" })); }
        app.find.find = "old".into();
        app.find.replace = "new".into();
        app.find.scope = 2;
        app.sel_end = (4_999, 0);
        app.ensure_navigation(true);
        // Stage worker completion so a real inbound Ops batch deterministically
        // lands after the search snapshot and before the replacement transaction.
        let nav = app.find_jobs.find_navigation.as_mut().unwrap();
        let (tx, rx) = mpsc::channel();
        nav.receiver = Some(rx);
        let hits = nav.query.all(&nav.snapshot, &AtomicBool::new(false));
        app.start_replace_scan();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        app.net = Some(crate::net::host_on(listener, 1, "host".into(), "test".into(), "pw".into()).unwrap());
        app.doc.collab.peer = Some(sheetcore::sync::Peer::new(1));
        let op = |sheet, row, col, val: &str| sheetcore::sync::Op {
            sheet, row, col, value: sheetcore::sync::ValueWire::Text(val.into()),
            formula: None, ts: 3, site: 2,
        };
        app.net.as_ref().unwrap().inject_event_for_test(crate::net::NetEvent::Ops(vec![
            op(1, 0, 0, "old on another sheet"), op(0, 0, 1, "old outside selection"),
            op(0, 1, 0, "old updated by collaborator"), op(0, 2, 0, "old added during scan"),
        ]));
        app.poll_net();
        app.workspace.wb_epoch += 1;
        app.poll_find_scan();
        assert!(app.find_jobs.find_scan.is_some());
        tx.send(hits).unwrap();
        app.poll_find_scan();
        assert!(app.find_jobs.find_scan.is_none());
        assert_eq!(app.wb.sheets[0].get(0, 0).as_deref(), Some(&text("new")));
        assert_eq!(app.wb.sheets[0].get(1, 0).as_deref(), Some(&text("old updated by collaborator")));
        assert_eq!(app.wb.sheets[0].get(2, 0).as_deref(), Some(&text("old added during scan")));
        assert_eq!(app.wb.sheets[0].get(0, 1).as_deref(), Some(&text("old outside selection")));
        assert_eq!(app.wb.sheets[1].get(0, 0).as_deref(), Some(&text("old on another sheet")));
        assert!(app.status.contains("已更改的 1 处"), "{}", app.status);
    }

    #[test]
    fn m41_replace_spill_tail_undo_restores_formula_ownership() {
        let env = crate::test_env::TestEnv::new("m41-replace-spill-history");
        for others in [0, 1024, sheetcore::undo::COW_BATCH_THRESHOLD as u32] {
            let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
            app.wb.sheets[0].set_with_dynamic_declaration(
                0, 0, Cell { formula: Some("=SEQUENCE(3)".into()), ..Cell::default() }, true,
            );
            for r in 0..others {
                app.wb.sheets[0].set(r, 1, Cell { value: Value::Number(2.), formula: None });
            }
            sheetcore::formula::recalc_all_force(&mut app.wb);
            app.doc.calc.manual_calc = true;
            app.wb.calc_manual = true;
            app.find.find = "2".into();
            app.find.replace = "77".into();
            app.replace_all();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while app.find_jobs.find_scan.is_some() {
                app.poll_find_scan();
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(77.), "{}", app.status);
            if others > 0 {
                assert_eq!(app.wb.sheet(0).value(others - 1, 1), Value::Number(77.));
            }
            let path = env.path(&format!("replace-{others}.xlsx"));
            sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
            let mut reopened = sheetcore::xlsx::load(&path).unwrap();
            sheetcore::formula::recalc_all_force(&mut reopened);
            assert_eq!(reopened.sheet(0).value(1, 0), Value::Number(77.));
            assert!(app.apply_undo(false));
            sheetcore::formula::recalc_all_force(&mut app.wb);
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(2.));
            assert!(app.wb.sheet(0).authored_input(1, 0).is_none(), "other hits: {others}");
            assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(3.));
            assert!(app.apply_undo(true));
            sheetcore::formula::recalc_all_force(&mut app.wb);
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(77.));
        }
    }

    #[test]
    fn m41_replace_does_not_overwrite_a_concurrent_same_value_spill_edit() {
        let _env = crate::test_env::TestEnv::new("m41-replace-spill-conflict");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets[0].set(0, 0, Cell { formula: Some("=SEQUENCE(3)".into()), ..Cell::default() });
        let two = Cell { value: Value::Number(2.), formula: None };
        for r in 0..1024 {
            app.wb.sheets[0].set(r, 1, two.clone());
        }
        sheetcore::formula::recalc_all_force(&mut app.wb);
        app.find.find = "2".into();
        app.find.replace = "77".into();
        app.replace_all();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while app.find_jobs.find_scan.as_ref().unwrap().worker.is_none() {
            app.poll_find_scan();
            std::thread::yield_now();
            assert!(std::time::Instant::now() < deadline);
        }
        app.wb.sheets[0].set(1, 0, two.clone());
        while app.find_jobs.find_scan.is_some() {
            app.poll_find_scan();
            std::thread::yield_now();
            assert!(std::time::Instant::now() < deadline);
        }
        assert_eq!(app.wb.sheet(0).authored_input(1, 0).as_deref(), Some(&two));
        assert_eq!(app.wb.sheet(0).value(1023, 1), Value::Number(77.));
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).authored_input(1, 0).as_deref(), Some(&two));
    }

    #[test]
    fn m5_audit_style_change_during_replace_keeps_spill_redo_replayable() {
        let _env = crate::test_env::TestEnv::new("m5-replace-tail-style");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let mut style = app.wb.styles.get(0).clone();
        style.bold = true;
        let bold = app.wb.styles.intern(style);
        app.wb.sheets[0].set(0, 0, Cell { formula: Some("=SEQUENCE(3)".into()), ..Cell::default() });
        for r in 0..1024 {
            app.wb.sheets[0].set(r, 1, Cell { value: Value::Number(2.), formula: None });
        }
        sheetcore::formula::recalc_all_force(&mut app.wb);
        app.find.find = "2".into();
        app.find.replace = "77".into();
        app.replace_all();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while app.find_jobs.find_scan.as_ref().unwrap().worker.is_none() {
            app.poll_find_scan();
            std::thread::yield_now();
            assert!(std::time::Instant::now() < deadline);
        }
        app.wb.sheets[0].set_style(1, 0, bold);
        while app.find_jobs.find_scan.is_some() {
            app.poll_find_scan();
            std::thread::yield_now();
            assert!(std::time::Instant::now() < deadline);
        }
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(77.));
        assert!(app.apply_undo(false));
        sheetcore::formula::recalc_all_force(&mut app.wb);
        assert!(app.wb.sheet(0).input_state(1, 0).is_spill_tail());
        assert!(app.apply_undo(true));
        sheetcore::formula::recalc_all_force(&mut app.wb);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(77.));
        assert_eq!(app.wb.sheet(0).style_of(1, 0), bold);
    }

    #[test]
    fn m41_stale_match() {
        let _env = crate::test_env::TestEnv::new("m41-format-race");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let mut st = app.wb.styles.get(0).clone();
        st.fill = Some([255, 255, 0]);
        let id = app.wb.styles.intern(st);
        for r in 0..2500 {
            app.wb.sheets[0].set(r, 0, text("old"));
            app.wb.sheets[0].set_style(r, 0, id);
        }
        app.find.find = "old".into();
        app.find.replace = "new".into();
        app.find.match_fill = Some(Some([255, 255, 0]));
        app.replace_all();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while app.find_jobs.find_scan.as_ref().unwrap().worker.is_none() {
            app.poll_find_scan();
            std::thread::yield_now();
            assert!(std::time::Instant::now() < deadline);
        }
        // The worker now owns a snapshot with the original fill.
        app.wb.sheets[0].set_style(10, 0, 0);
        while app.find_jobs.find_scan.is_some() {
            app.poll_find_scan();
            std::thread::yield_now();
            assert!(std::time::Instant::now() < deadline);
        }
        assert_eq!(app.wb.sheets[0].value(10, 0), Value::Text("old".into()));
        assert_eq!(app.wb.sheets[0].value(2499, 0), Value::Text("new".into()));
        assert_eq!(app.undo.depth(), (1, 0));
        app.do_undo(false);
        assert_eq!(app.wb.sheets[0].style_of(10, 0), 0);
        assert_eq!(app.wb.sheets[0].value(2499, 0), Value::Text("old".into()));
        app.do_undo(true);
        assert_eq!(app.wb.sheets[0].value(10, 0), Value::Text("old".into()));
        assert_eq!(app.wb.sheets[0].value(2499, 0), Value::Text("new".into()));
    }

    #[test]
    fn m41_formula_replace_rechecks_font_filter_after_index_scan() {
        let _env = crate::test_env::TestEnv::new("m41-font-index-race");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let mut st = app.wb.styles.get(0).clone();
        st.bold = true;
        st.color = [123, 23, 45];
        let both = app.wb.styles.intern(st.clone());
        st.bold = false;
        let color_only = app.wb.styles.intern(st);
        for r in 0..3 {
            app.wb.sheets[0].set(r, 0, Cell { value: Value::Number(1.), formula: Some("=1".into()) });
            app.wb.sheets[0].set_style(r, 0, both);
        }
        app.find.find = "1".into();
        app.find.replace = "2".into();
        app.find.in_formula = true;
        app.find.match_font_color = Some([123, 23, 45]);
        app.find.match_bold = true;
        app.ensure_navigation(true);
        let nav = app.find_jobs.find_navigation.as_mut().unwrap();
        let (tx, rx) = mpsc::channel();
        nav.receiver = Some(rx);
        let hits = nav.query.all(&nav.snapshot, &AtomicBool::new(false));
        assert_eq!(hits.len(), 3);
        app.start_replace_scan();
        app.wb.sheets[0].set_style(0, 0, 0);
        app.wb.sheets[0].set_style(1, 0, color_only);
        tx.send(hits).unwrap();
        app.poll_find_scan();
        assert!(app.find_jobs.find_scan.is_none());
        for (row, expected) in [(0, "=1"), (1, "=1"), (2, "=2")] {
            assert_eq!(app.wb.sheets[0].get(row, 0).unwrap().formula.as_deref(), Some(expected));
        }
    }

    #[test]
    fn prepared_replace_rechecks_late_locks_and_conflicts_and_cancels_atomically() {
        let _env = crate::test_env::TestEnv::new("staged-replace");
        let mut app = SheetApp::new_with_context(&egui::Context::default(),None);
        app.wb.sheets.push(sheetcore::Sheet::new("Other"));
        for r in 0..2500 { app.wb.sheets[0].set(r,0,text("old")); }
        app.wb.sheets[1].set(1,2,text("old"));
        app.find.find = "old".into();
        app.find.replace = "new".into();
        app.find.scope = 1;
        let stage = |app: &mut SheetApp| {
            app.replace_all();
            wait_for_index(app);
            app.poll_find_scan();
            assert!(app.find_jobs.find_scan.as_ref().unwrap().worker.is_some());
        };
        let finish = |app: &mut SheetApp| {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while app.find_jobs.find_scan.is_some() { app.poll_find_scan(); assert!(std::time::Instant::now()<until); std::thread::yield_now(); }
        };
        stage(&mut app);
        app.cancel_find_scan();
        assert_eq!(app.undo.depth(),(0,0));
        assert_eq!(app.wb.sheets[0].get(0,0).as_deref(),Some(&text("old")));
        stage(&mut app);
        app.doc.collab.locks.request(1,1,2,66,"late holder",app.lock_now());
        finish(&mut app);
        assert!(app.status.contains("late holder"));
        assert_eq!(app.undo.depth(),(0,0));
        app.doc.collab.locks.release(1,1,2,66);
        stage(&mut app);
        app.wb.sheets[0].set(5,0,text("old edited by another user"));
        app.wb.sheets[0].set(4,1,text("unrelated"));
        finish(&mut app);
        assert_eq!(app.wb.sheets[0].value(2499,0),Value::Text("new".into()));
        assert_eq!(app.wb.sheets[1].value(1,2),Value::Text("new".into()));
        assert!(app.status.contains("已更改的 1 处"));
        assert_eq!(app.undo.depth(),(1,0));
        app.do_undo(false);
        assert_eq!(app.wb.sheets[1].value(1,2),Value::Text("old".into()));
        assert_eq!(app.wb.sheets[0].value(2499,0),Value::Text("old".into()));
        assert_eq!(app.wb.sheets[0].value(5,0),Value::Text("old edited by another user".into()));
        assert_eq!(app.wb.sheets[0].value(4,1),Value::Text("unrelated".into()));
    }

    #[test]
    fn worker_compressed_replace_replays_once_and_preserves_late_edits() {
        let _env = crate::test_env::TestEnv::new("compressed-replace");
        let end = sheetcore::undo::COW_BATCH_THRESHOLD as u32 + 2;
        for conflict in [false, true] {
            let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
            for r in 0..end { app.wb.sheets[0].set(r, 0, text("old")); }
            app.find.find = "old".into();
            app.find.replace = "new".into();
            app.replace_all();
            wait_for_index(&mut app);
            app.poll_find_scan();
            assert!(app.find_jobs.find_scan.as_ref().unwrap().is_worker_started());
            if conflict { app.wb.sheets[0].set(7, 0, text("late")); }
            let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while app.find_jobs.find_scan.is_some() {
                app.poll_find_scan();
                assert!(std::time::Instant::now() < until);
                std::thread::yield_now();
            }
            assert_eq!(app.undo.depth(), (1, 0));
            for (redo, expected) in [(false, "old"), (true, "new")] {
                app.do_undo(redo);
                for r in [0, 7, end - 1] {
                    let value = if conflict && r == 7 { "late" } else { expected };
                    assert_eq!(app.wb.sheets[0].get(r, 0).as_deref(), Some(&text(value)));
                }
            }
        }
    }

    #[test]
    #[ignore = "explicit large-sheet latency measurement"]
    fn benchmark_large_replace_ui_commit() {
        let _env = crate::test_env::TestEnv::new("benchmark-large-replace");
        let mut app = SheetApp::new_with_context(&egui::Context::default(),None);
        let rows = std::env::var("CELLAN_REPLACE_PROBE_ROWS").ok().and_then(|s| s.parse().ok()).unwrap_or(100_000u32);
        for r in 0..rows { app.wb.sheets[0].set(r,0,text("old")); }
        app.find.find = "old".into();
        app.find.replace = "new".into();
        let start = std::time::Instant::now();
        app.replace_all();
        let mut worst = start.elapsed();
        let mut commit = Default::default();
        while app.find_jobs.find_scan.is_some() {
            let tick = std::time::Instant::now();
            app.poll_find_scan();
            let elapsed = tick.elapsed();
            worst = worst.max(elapsed);
            if app.find_jobs.find_scan.is_none() { commit = elapsed; }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(app.wb.sheets[0].get(rows-1,0).as_deref(),Some(&text("new")));
        assert_eq!(app.undo.depth(),(1,0));
        eprintln!("replace {rows} matches total={:?} max_ui_poll={worst:?} commit={commit:?}",start.elapsed());
    }

    fn wait_for_index(app: &mut SheetApp) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app
            .find_jobs.find_navigation
            .as_ref()
            .is_some_and(|nav| nav.receiver.is_some())
        {
            app.finish_navigation_index();
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
    }

    fn text(value: &str) -> Cell {
        Cell {
            value: Value::Text(value.into()),
            formula: None,
        }
    }

    #[test]
    fn large_search_navigates_immediately_then_reuses_ordered_hits_and_invalidates_on_edit() {
        let _env = crate::test_env::TestEnv::new("find-navigation");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        for r in 0..12_000 {
            app.wb.sheet_mut(0).set(
                r,
                0,
                text(if [1, 2, 11_000].contains(&r) {
                    "Target"
                } else {
                    "other"
                }),
            );
        }
        app.find.find = "target".into();
        app.find_next(false);
        assert_eq!(app.sel, (1, 0));
        app.find_next(false);
        assert_eq!(app.sel, (2, 0));
        wait_for_index(&mut app);
        assert_eq!(app.find.hits, 3);
        assert!(app.status.contains("第 2/3"));
        let query = app.find_jobs.find_navigation.as_ref().unwrap().query.clone();
        app.find_next(false);
        assert_eq!(app.sel, (11_000, 0));
        app.find_next(false);
        assert_eq!(app.sel, (1, 0));
        assert!(app.status.contains("回到开头"));
        assert!(Arc::ptr_eq(
            &query,
            &app.find_jobs.find_navigation.as_ref().unwrap().query
        ));

        app.wb.sheet_mut(0).set(11_000, 0, text("gone"));
        app.find_next(true);
        wait_for_index(&mut app);
        assert_eq!(app.sel, (2, 0));
        assert_eq!(app.find.hits, 2);
        assert!(app.status.contains("从末尾继续"));
        app.find.match_case = true;
        app.find_next(false);
        wait_for_index(&mut app);
        assert_eq!(app.find.hits, 0);
        assert_eq!(app.status, "没找到");
    }

    #[test]
    fn previous_in_new_find_dialog_jumps_to_last_then_wraps_in_both_directions() {
        let _env = crate::test_env::TestEnv::new("find-last-from-dialog");
        for (count, standalone) in [(7, true), (12_000, false)] {
            let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
            for row in 0..count {
                app.wb.sheet_mut(0).set(row, 0, text("match"));
            }
            app.sel = (count / 2, 0);
            app.sel_end = app.sel;
            app.find_open_new_session();
            app.find.find = "match".into();
            if standalone {
                app.find_summary(true);
                app.find.open = false;
            }
            app.find_next(true);
            wait_for_index(&mut app);
            assert_eq!(app.sel, (count - 1, 0));
            assert_eq!(app.find.scroll_to_hit, Some(app.find_cursor()));
            assert_eq!(app.find.hits, count as usize);
            app.find_next(false);
            assert_eq!(app.sel, (0, 0));
            app.find_next(true);
            assert_eq!(app.sel, (count - 1, 0));
            app.find_next(true);
            assert_eq!(app.sel, (count - 2, 0));
        }
    }

    #[test]
    fn find_cycles_visible_workbook_hits_and_counts_hidden_sheet_matches() {
        let _env = crate::test_env::TestEnv::new("find-last-visible-sheet");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        for name in ["visible", "hidden"] {
            app.wb.sheets.push(sheetcore::Sheet::new(name));
        }
        for sh in &mut app.wb.sheets {
            sh.set(1, 0, text("match"));
        }
        app.wb.sheets[2].hidden = true;
        app.find_open_new_session();
        app.find.scope = 1;
        app.find.find = "match".into();
        app.find_next(true);
        assert_eq!((app.sheet_idx, app.sel), (1, (1, 0)));
        assert_eq!(app.find.hits, 3);
        app.find_next(false);
        assert_eq!(app.sheet_idx, 0);
        app.find_next(true);
        assert_eq!(app.sheet_idx, 1);
        app.wb.sheets[2].set(1, 0, text("hidden only"));
        app.find.find = "hidden only".into();
        app.find_next(true);
        assert_eq!(app.find.hits, 1);
        assert_eq!(app.sheet_idx, 1);
        assert_eq!(app.status, "可见工作表中没找到");
    }

    #[test]
    fn opening_goto_discards_pending_reverse_find_navigation() {
        let _env = crate::test_env::TestEnv::new("goto-pending-find");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheet_mut(0).set(20, 0, text("match"));
        app.find_open_new_session();
        app.find.find = "match".into();
        app.ensure_navigation(true);
        let (tx, rx) = mpsc::channel();
        let nav = app.find_jobs.find_navigation.as_mut().unwrap();
        let cancel = nav.cancel.clone();
        let hits = (*nav.hits).clone();
        nav.receiver = Some(rx);
        app.find_next(true);
        assert_eq!(app.sel, (0, 0));
        app.open_goto_dlg(0);
        assert!(cancel.load(Ordering::Relaxed));
        assert!(tx.send(hits).is_err());
        app.poll_navigation(&ctx);
        assert_eq!(app.sel, (0, 0));
    }

    #[test]
    fn delayed_navigation_keeps_unrelated_status_and_shares_counts_with_workbook_results() {
        let _env = crate::test_env::TestEnv::new("pending-find-status");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(sheetcore::Sheet::new("Other"));
        app.wb.sheets[0].set(0, 0, text("start"));
        app.wb.sheets[0].set(8_000, 0, text("target"));
        app.wb.sheets[1].set(0, 0, text("target"));
        app.find.scope = 1;
        app.find.find = "target".into();
        app.ensure_navigation(true);
        // Hold the result until an unrelated save has written the status bar.
        let nav = app.find_jobs.find_navigation.as_mut().unwrap();
        let (tx, rx) = mpsc::channel();
        nav.receiver = Some(rx);
        let expected_hits = (*nav.hits).clone();
        app.find_next(false);
        assert_eq!(app.sel, (0, 0));
        app.status = "保存完成".into();
        tx.send(expected_hits).unwrap();
        app.finish_navigation_index();
        assert_eq!(app.sel, (8_000, 0));
        assert_eq!(app.status, "保存完成");
        app.find_summary(false);
        assert!(app.status.contains("整个工作簿") && app.status.contains("2 处"));
        app.start_scan(0);
        assert!(app.find.find_all_open && app.find.find_all[1].sheet == 1);
        assert!(Arc::ptr_eq(
            &app.find.find_all,
            &app.find_jobs.find_navigation.as_ref().unwrap().hits
        ));
    }

    #[test]
    fn search_cache_follows_number_format_and_discards_a_superseded_query() {
        let _env = crate::test_env::TestEnv::new("find-style-revision");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Number(0.5),
                formula: None,
            },
        );
        app.find.find = "50.00%".into();
        app.find_next(false);
        assert_eq!(app.find.hits, 0);
        let mut style = app.wb.styles.get(0).clone();
        style.format = "0.00%".into();
        let id = app.wb.styles.intern(style);
        app.wb.sheet_mut(0).set_style(1, 0, id);
        app.find_next(false);
        assert_eq!(app.find.hits, 1);
        assert_eq!(app.sel, (1, 0));
        for r in 2..12_000 {
            app.wb.sheet_mut(0).set(r, 0, text("other"));
        }
        app.wb.sheet_mut(0).set(11_999, 0, text("far"));
        app.find.find = "far".into();
        app.find_next(false);
        app.find.find = "replacement query".into();
        app.status = "other action".into();
        let cursor = app.sel;
        wait_for_index(&mut app);
        assert_eq!(app.sel, cursor);
        assert_eq!(app.status, "other action");
    }

    #[test]
    fn phase5_bg_gate_find_navigation_rejects_stale_index_and_replace_on_coord_epoch() {
        use sheetcore::structural::{Structural, apply_structural_wb};

        let _env = crate::test_env::TestEnv::new("phase5-bg-gate-find-nav");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets.push(sheetcore::Sheet::new("Other"));
        for r in 0..1_500u32 {
            app.wb.sheets[0].set(r, 0, text("old"));
        }
        app.find.scope = 0; // current sheet
        app.find.find = "old".into();
        app.find.replace = "new".into();

        // 1. Ordinary edit on sheet 1 must NOT invalidate sheet-0 find navigation cache.
        app.ensure_navigation(true);
        let original = app.find_jobs.find_navigation.as_ref().unwrap().query.clone();
        app.wb.sheets[1].set(0, 0, text("unrelated"));
        app.doc_gen += 1;
        app.ensure_navigation(true);
        assert!(Arc::ptr_eq(&original, &app.find_jobs.find_navigation.as_ref().unwrap().query));

        // 2. Pending background find index is discarded when wb.coord_epoch() advances.
        let (tx, rx) = mpsc::channel();
        let stale_hits = (*app.find_jobs.find_navigation.as_ref().unwrap().hits).clone();
        app.find_jobs.find_navigation.as_mut().unwrap().receiver = Some(rx);
        app.sel = (0, 0);
        app.find_next(false);
        let cursor = app.sel;
        apply_structural_wb(&mut app.wb, 1, &Structural::InsertRows { at: 0, n: 1 });
        tx.send(stale_hits).unwrap();
        app.poll_navigation(&ctx);
        assert!(app.find_jobs.find_navigation.is_none());
        assert_eq!(app.sel, cursor);

        // 3. Background Replace All worker is cancelled cleanly when wb.coord_epoch() advances.
        app.start_replace_scan();
        assert!(app.find_jobs.find_scan.as_ref().unwrap().worker.is_some());
        apply_structural_wb(&mut app.wb, 1, &Structural::InsertCols { at: 0, n: 1 });
        app.poll_find_scan();
        assert!(app.find_jobs.find_scan.is_none());
        assert!(app.status.contains("已取消替换"), "{}", app.status);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("old".into()));
        assert_eq!(app.undo.depth(), (0, 0));
    }

    #[test]
    fn find_selecting_column_b_auto_scopes_and_restores_sheet_on_single_cell() {
        let _env = crate::test_env::TestEnv::new("find-col-b-auto-scope");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(1982, 1, text("华雅-CE2868"));
        app.wb.sheets[0].set(
            1998,
            9,
            text("2026.8.10日张总特批华雅hollantree: CE2835/CE2836/CE2838/CE2868/CE2869"),
        );
        app.wb.sheets[0].set(2009, 1, text("华雅-CE2868-补发"));

        // 选中整列 B 后打开查找：必须自动切为「当前选区（B 列）」，不跨到 J1999。
        assert!(app.select_axis_header(1, true, false, false));
        app.find_open_new_session();
        assert_eq!(app.find.scope, 2, "选中 B 列打开查找应自动限定为当前选区");
        assert_eq!(format_find_scope_rects(&app.find_rects()), "B 列");

        app.find.find = "CE2868".into();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 720.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw.clone(), |ctx| app.find_dialog(ctx));
        let hits = app.current_find_hits().expect("内嵌结果列表应立即就绪");
        assert_eq!(
            hits.iter().map(|h| (h.row, h.col)).collect::<Vec<_>>(),
            vec![(1982, 1), (2009, 1)],
            "选中 B 列查找不能命中 J1999"
        );
        assert_eq!(app.sel, (0, 1), "列出结果本身不应强制把视角跳走");

        // 直接点选第 2 条 B2010：应立即跳到该行，且保持 B 列范围锁定不缩水。
        app.jump_to_find_hit(hits[1], Some((1, hits.len())));
        assert_eq!(app.sel, (2009, 1));
        assert!(!app.find.session_rects.is_empty(), "跳转前必须锁定 B 列选区");
        let after_jump = app.current_find_hits().expect("跳转后结果缓存仍有效");
        assert_eq!(after_jump.len(), 2, "跳转后 B 列结果列表不能缩成单格");

        // 在 B 列内点“查找下一个”应回绕到 B1983，绝不能跳去 J1999。
        app.find_next(false);
        assert_eq!(app.sel, (1982, 1));

        // 回到单格重新打开查找：自动恢复为「当前工作表」，此时可查到全部 3 处（含 J1999）。
        app.find.open = false;
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.doc.view.extra_sel.clear();
        app.find_open_new_session();
        assert_eq!(app.find.scope, 0, "单格新会话必须自动恢复为当前工作表");
        let _ = ctx.run(raw, |ctx| app.find_dialog(ctx));
        let full_hits = app.current_find_hits().expect("全表查找应立即就绪");
        assert_eq!(full_hits.len(), 3);

        // 全选整表与单个合并单元格均不算局部多格选区，保持「当前工作表」。
        app.sel = (0, 0);
        app.sel_end = (sheetcore::sync::MAX_ROWS - 1, sheetcore::sync::MAX_COLS - 1);
        assert!(!app.has_multi_cell_selection(), "全选整表不应切到当前选区");

        app.wb.sheets[0].merges.push((0, 0, 2, 0));
        app.sel = (0, 0);
        app.sel_end = (2, 0);
        assert!(!app.has_multi_cell_selection(), "单个合并单元格不应切到当前选区");
    }

    #[test]
    fn find_inline_dialog_lists_matches_and_clicking_row_jumps_directly() {
        let _env = crate::test_env::TestEnv::new("find-inline-click-row");
        let ctx = egui::Context::default();
        ctx.set_visuals(egui::Visuals::light());
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(9, 1, text("华雅-CE2868"));
        app.wb.sheets[0].set(
            11,
            9,
            text("2026.8.10日张总特批华雅hollantree: CE2835/CE2836/CE2838/CE2868/CE2869"),
        );
        app.wb.sheets[0].set(24, 1, text("华雅-CE2868-补发"));
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.find.find = "CE2868".into();
        app.find_open_new_session();

        let run_frame = |app: &mut SheetApp, events: Vec<egui::Event>| {
            ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(1000.0, 720.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    app.find_dialog(ctx);
                    app.find_all_window(ctx);
                },
            )
        };
        let _warm = run_frame(&mut app, vec![]);
        let out = run_frame(&mut app, vec![]);

        let texts: Vec<(String, egui::Rect)> = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some((t.galley.job.text.clone(), t.visual_bounding_rect())),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|(t, _)| t == "B10"), "应内嵌显示 B10: {texts:?}");
        assert!(texts.iter().any(|(t, _)| t == "J12"), "应内嵌显示 J12: {texts:?}");
        let b25_rect = texts
            .iter()
            .find_map(|(t, r)| (t == "B25").then_some(*r))
            .expect("应内嵌显示 B25");
        assert!(
            texts.iter().any(|(t, _)| t.contains("华雅-CE2868-补发")),
            "应展示命中字段内容: {texts:?}"
        );
        assert!(
            !texts.iter().any(|(t, _)| t == "查找全部结果"),
            "主查找窗打开时不应重复弹出独立“查找全部结果”窗口"
        );

        // 直接点击第 3 条 B25，一步跳转到 B25，无需从第 1 条逐个跳。
        let pt = b25_rect.center();
        let _ = run_frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(pt),
                egui::Event::PointerButton {
                    pos: pt,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: pt,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        assert_eq!(app.sel, (24, 1), "点击内嵌结果行应直接定位到 B25");
    }

    #[test]
    fn replace_current_outside_locked_selection_only_navigates_to_a_match() {
        let _env = crate::test_env::TestEnv::new("find-replace-locked-selection");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        for c in [1, 2] {
            app.wb.sheet_mut(0).set(1, c, text("旧值"));
        }
        app.find.find = "旧值".into();
        app.find.replace = "新值".into();
        assert!(app.select_axis_header(1, true, false, false));
        app.find_open_new_session();
        app.jump_to_find_hit(app.find_hits()[0], Some((0, 1)));
        app.sel = (1, 2);
        app.sel_end = app.sel;
        app.sync_find_scope_with_grid_selection();

        app.replace_current();
        assert_eq!(app.sel, (1, 1));
        assert_eq!(app.wb.sheet(0).value(1, 2), text("旧值").value);
        assert_eq!(app.wb.sheet(0).value(1, 1), text("旧值").value);
        app.replace_current();
        assert_eq!(app.wb.sheet(0).value(1, 1), text("新值").value);
        assert_eq!(app.wb.sheet(0).value(1, 2), text("旧值").value);
    }

    #[test]
    fn find_switching_grid_selection_while_dialog_open_updates_scope_and_preserves_lock() {
        let _env = crate::test_env::TestEnv::new("find-live-grid-selection");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(2, 1, text("华雅-CE2868"));
        app.wb.sheets[0].set(5, 9, text("特批 CE2868 备注"));
        app.wb.sheets[0].set(8, 1, text("华雅-CE2868-二柜"));
        app.find.find = "CE2868".into();
        app.find_open_new_session();

        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 720.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw.clone(), |ctx| app.find_dialog(ctx));
        assert_eq!(app.find.scope, 0);
        assert_eq!(app.current_find_hits().unwrap().len(), 3);

        // 对话框开着时在背景网格点中 B 列：自动切到 B 列并刷新结果。
        assert!(app.select_axis_header(1, true, false, false));
        let _ = ctx.run(raw.clone(), |ctx| app.find_dialog(ctx));
        assert_eq!(app.find.scope, 2);
        let b_hits = app.current_find_hits().unwrap();
        assert_eq!(b_hits.len(), 2);

        // 点结果跳到 B9 锁定 B 列后，用户再去点旁边单格 C9 编辑数据，不应丢掉 B 列锁定。
        app.jump_to_find_hit(b_hits[1], Some((1, b_hits.len())));
        app.sel = (8, 2);
        app.sel_end = (8, 2);
        let _ = ctx.run(raw.clone(), |ctx| app.find_dialog(ctx));
        assert_eq!(app.find.scope, 2);
        assert_eq!(app.current_find_hits().unwrap().len(), 2);

        // 用户在网格改选 J 列：立即解锁旧 B 列并切换为 J 列结果。
        assert!(app.select_axis_header(9, true, false, false));
        let _ = ctx.run(raw, |ctx| app.find_dialog(ctx));
        assert_eq!(app.find.scope, 2);
        assert_eq!(format_find_scope_rects(&app.find_rects()), "J 列");
        let j_hits = app.current_find_hits().unwrap();
        assert_eq!(j_hits.len(), 1);
        assert_eq!((j_hits[0].row, j_hits[0].col), (5, 9));
    }

    #[test]
    fn find_highlight_span_and_scope_label_helpers_handle_unicode_and_wildcards() {
        let s = "2026.8.10日张总特批华雅: CE2835/CE2868/CE2869";
        let span = find_highlight_span(s, "ce2868", false, false).unwrap();
        assert_eq!(&s[span.0..span.1], "CE2868");
        assert!(find_highlight_span(s, "ce2868", true, false).is_none());

        // 土耳其语大 I 带点（大小写字节长度不同）不得越界 panic。
        let turkish = "prefix İSTANBUL suffix";
        let span_tr = find_highlight_span(turkish, "istanbul", false, false);
        if let Some((a, b)) = span_tr {
            assert!(turkish.is_char_boundary(a) && turkish.is_char_boundary(b));
        }

        // 通配符锚点提取（含转义 `~`）。
        let w = find_highlight_span("华雅-CE2868*批", "*ce2868~*", false, true).unwrap();
        assert_eq!(&"华雅-CE2868*批"[w.0..w.1], "CE2868*");

        use sheetcore::sync::{MAX_COLS, MAX_ROWS};
        assert_eq!(format_find_scope_rects(&[(0, 1, MAX_ROWS - 1, 1)]), "B 列");
        assert_eq!(format_find_scope_rects(&[(0, 1, MAX_ROWS - 1, 3)]), "B:D 列");
        assert_eq!(format_find_scope_rects(&[(10, 0, 10, MAX_COLS - 1)]), "第 11 行");
        assert_eq!(format_find_scope_rects(&[(11, 1, 199, 1)]), "B12:B200");
        assert_eq!(
            format_find_scope_rects(&[(0, 1, MAX_ROWS - 1, 1), (0, 3, MAX_ROWS - 1, 3)]),
            "B 列, D 列"
        );
    }

    #[test]
    fn find_and_replace_visible_only_skips_hidden_rows_and_honors_toggle() {
        let _env = crate::test_env::TestEnv::new("find-visible-only");
        let ctx = egui::Context::default();
        ctx.set_visuals(egui::Visuals::light());
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(0, 0, text("单号"));
        app.wb.sheets[0].set(1, 0, text("CE2868-可见1"));
        app.wb.sheets[0].set(2, 0, text("CE2868-筛选隐藏"));
        app.wb.sheets[0].set(3, 0, text("CE2868-手动隐藏"));
        app.wb.sheets[0].set(4, 0, text("CE2868-可见2"));
        app.wb.sheets[0].hidden_rows.insert(2);
        app.wb.sheets[0].hidden_rows_user.insert(3);

        // 打开新查找会话时存在筛选隐藏行 -> 自动开启「仅可见单元格」
        app.find.find = "CE2868".into();
        app.find_open_new_session();
        assert!(app.find.skip_hidden, "筛选隐藏行存在时应默认开启仅可见单元格");

        // 渲染对话框应展示「已跳过隐藏行」提示且结果列表只含可见行 (1, 4)
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 720.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw.clone(), |ctx| app.find_dialog(ctx));
        let out = ctx.run(raw.clone(), |ctx| app.find_dialog(ctx));
        let rendered_texts: Vec<String> = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            rendered_texts.iter().any(|t| t == "已跳过隐藏行"),
            "筛选状态下应显示「已跳过隐藏行」徽章: {rendered_texts:?}"
        );
        let hits = app.current_find_hits().unwrap();
        assert_eq!(
            hits.iter().map(|h| h.row).collect::<Vec<_>>(),
            vec![1, 4],
            "仅可见模式必须跳过筛选隐藏行与手动隐藏行"
        );

        // 光标落在隐藏行时点单格替换：不得修改隐藏格，应跳到下一个可见命中
        app.sel = (2, 0);
        app.sel_end = (2, 0);
        app.find.replace = "NEW".into();
        app.replace_current();
        assert_eq!(
            app.wb.sheets[0].value(2, 0),
            Value::Text("CE2868-筛选隐藏".into()),
            "replace_current 不得修改隐藏行"
        );
        assert_eq!(app.sel, (4, 0));

        // 全部替换只改可见行 (1, 4)，隐藏行 (2, 3) 完好无损
        app.replace_all();
        assert_eq!(app.wb.sheets[0].value(1, 0), Value::Text("NEW-可见1".into()));
        assert_eq!(app.wb.sheets[0].value(2, 0), Value::Text("CE2868-筛选隐藏".into()));
        assert_eq!(app.wb.sheets[0].value(3, 0), Value::Text("CE2868-手动隐藏".into()));
        assert_eq!(app.wb.sheets[0].value(4, 0), Value::Text("NEW-可见2".into()));

        // 取消筛选（清空 hidden_rows）必须立即失效查找缓存
        app.find.find = "CE2868".into();
        app.ensure_navigation(false);
        assert_eq!(app.current_find_hits().unwrap().len(), 0);
        app.wb.sheets[0].hidden_rows.clear();
        app.ensure_navigation(false);
        assert_eq!(
            app.current_find_hits().unwrap().iter().map(|h| h.row).collect::<Vec<_>>(),
            vec![2],
            "筛选取消后应立刻命中原筛选隐藏行"
        );

        // 关闭仅可见选项后，手动隐藏行也能被查找与全部替换
        app.find.skip_hidden = false;
        app.find.skip_hidden_user_override = true;
        app.ensure_navigation(false);
        assert_eq!(
            app.current_find_hits().unwrap().iter().map(|h| h.row).collect::<Vec<_>>(),
            vec![2, 3]
        );
        app.replace_all();
        assert_eq!(app.wb.sheets[0].value(2, 0), Value::Text("NEW-筛选隐藏".into()));
        assert_eq!(app.wb.sheets[0].value(3, 0), Value::Text("NEW-手动隐藏".into()));
    }

    #[test]
    fn visible_only_rechecks_hidden_columns_in_workbook_navigation_and_replacement() {
        let _env = crate::test_env::TestEnv::new("visible-workbook-columns");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(sheetcore::Sheet::new("Other"));
        for si in 0..=1 {
            app.wb.sheets[si].set(0, 1, text("old"));
            app.wb.sheets[si].set(0, 2, text("old"));
        }
        app.wb.sheets[0].hidden_cols.insert(1);
        app.find.scope = 1;
        app.find.find = "old".into();
        app.find.replace = "new".into();
        app.find.skip_hidden = true;
        app.sel = (0, 1);
        app.sel_end = app.sel;
        app.replace_current();
        assert_eq!(app.sel, (0, 2));
        assert_eq!(app.undo.depth(), (0, 0));
        assert_eq!(app.current_find_count(), Some(3));

        // An inactive sheet's column visibility must invalidate the workbook index.
        app.wb.sheets[1].hidden_cols.insert(2);
        assert!(app.current_find_hits().is_none());
        app.refresh_inline_find_hits();
        assert_eq!(app.current_find_hits().unwrap().as_slice(), &[
            Hit { sheet: 0, row: 0, col: 2 },
            Hit { sheet: 1, row: 0, col: 1 },
        ]);
        app.replace_all();
        assert_eq!(app.undo.depth(), (1, 0));
        let check = |app: &SheetApp, visible: &str| {
            for (si, hidden_col, visible_col) in [(0, 1, 2), (1, 2, 1)] {
                assert_eq!(app.wb.sheets[si].value(0, hidden_col), Value::Text("old".into()));
                assert_eq!(app.wb.sheets[si].value(0, visible_col), Value::Text(visible.into()));
            }
        };
        check(&app, "new");
        app.do_undo(false);
        check(&app, "old");
        app.do_undo(true);
        check(&app, "new");

        app.find.skip_hidden = false;
        app.refresh_inline_find_hits();
        assert_eq!(app.current_find_count(), Some(2));
        app.wb.sheets[1].hidden_cols.clear();
        assert_eq!(app.current_find_count(), Some(2), "unfiltered queries ignore visibility changes");
        app.replace_all();
        assert_eq!(app.wb.sheets[0].value(0, 1), Value::Text("new".into()));
        assert_eq!(app.wb.sheets[1].value(0, 2), Value::Text("new".into()));
    }

    #[test]
    fn visible_only_discards_pending_replace_after_hiding_columns() {
        let _env = crate::test_env::TestEnv::new("visible-columns-pending-replace");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        for row in 0..ASYNC_REPLACE_THRESHOLD as u32 {
            app.wb.sheets[0].set(row, 0, text("old"));
        }
        app.wb.sheets[0].set(0, 1, text("old"));
        app.find.find = "old".into();
        app.find.replace = "new".into();
        app.find.skip_hidden = true;
        app.replace_all();
        assert!(app.find_jobs.find_scan.as_ref().unwrap().is_worker_started());
        app.wb.sheets[0].hidden_cols.insert(0);
        app.poll_find_scan();
        assert!(app.find_jobs.find_scan.is_none());
        assert_eq!(app.undo.depth(), (0, 0));
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("old".into()));
        assert_eq!(app.wb.sheets[0].value(0, 1), Value::Text("old".into()));

        // Retrying uses a fresh index, leaving only the visible B1 to replace.
        app.replace_all();
        assert_eq!(app.undo.depth(), (1, 0));
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("old".into()));
        assert_eq!(app.wb.sheets[0].value(0, 1), Value::Text("new".into()));
    }

    #[test]
    fn clear_filter_criteria_clears_top_dynamic_multi_color_and_undo_restores_all() {
        use sheetcore::sort_filter::{ColorFilter, DynamicFilter, Filter, TopFilter};

        let _env = crate::test_env::TestEnv::new("clear-filter-criteria-undo");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let red_id = {
            let mut st = app.wb.styles.get(0).clone();
            st.fill = Some([255, 200, 200]);
            app.wb.styles.intern(st)
        };
        let blue_id = {
            let mut st = app.wb.styles.get(0).clone();
            st.fill = Some([200, 220, 255]);
            app.wb.styles.intern(st)
        };
        app.wb.sheets[0].set(0, 0, text("名称"));
        app.wb.sheets[0].set(0, 1, text("金额"));
        for r in 1..=5u32 {
            app.wb.sheets[0].set(r, 0, text(&format!("项{r}")));
            app.wb.sheets[0].set(r, 1, Cell { value: Value::Number((r * 100) as f64), formula: None });
        }
        app.wb.sheets[0].set_style(1, 0, red_id);
        app.wb.sheets[0].set_style(2, 0, blue_id);

        // 1. 仅存在 top_filters 时，clear_filter_criteria 必须生效且 Ctrl+Z 完整恢复
        let mut f = Filter::new(0, 0, 5, 1);
        f.top_filters.insert(1, TopFilter { top: true, percent: false, count: 2 });
        app.wb.sheets[0].filter = Some(f);
        app.recalc_filter_hidden();
        assert_eq!(app.wb.sheets[0].hidden_rows.len(), 3);
        let rows_menu = app.cell_ctx_menu_rows();
        let filter_sub = rows_menu.iter().find(|r| r.label == "筛选").unwrap();
        let clear_item = filter_sub.children.iter().find(|r| r.label == "清除筛选条件").unwrap();
        assert!(clear_item.enabled, "仅 top_filters 活动时右键清除筛选条件必须可用");

        assert!(app.clear_filter_criteria());
        assert!(!app.wb.sheets[0].filter.as_ref().unwrap().has_any_active());
        assert!(app.wb.sheets[0].hidden_rows.is_empty());

        app.do_undo(false);
        assert!(
            app.wb.sheets[0].filter.as_ref().unwrap().top_filters.contains_key(&1),
            "Ctrl+Z 必须恢复 top_filters"
        );
        assert_eq!(app.wb.sheets[0].hidden_rows.len(), 3);

        // 2. 同时存在 allows + dynamic_filters + multi_color_filters 时，全部清除且 Ctrl+Z 全部恢复
        let mut f2 = Filter::new(0, 0, 5, 1);
        f2.allows.insert(0, ["项1".to_owned(), "项2".to_owned()].into_iter().collect());
        f2.dynamic_filters.insert(1, DynamicFilter::AboveAverage);
        f2.set_col_colors(
            0,
            vec![
                ColorFilter::Fill(Some([255, 200, 200])),
                ColorFilter::Fill(Some([200, 220, 255])),
            ],
        );
        app.wb.sheets[0].filter = Some(f2);
        app.recalc_filter_hidden();
        let hidden_before = app.wb.sheets[0].hidden_rows.clone();
        assert!(!hidden_before.is_empty(), "multi_color_filters + dynamic_filters 应隐藏不匹配行");

        assert!(app.clear_filter_criteria());
        let cleared = app.wb.sheets[0].filter.as_ref().unwrap();
        assert!(!cleared.has_any_active());
        assert!(cleared.allows.is_empty());
        assert!(cleared.dynamic_filters.is_empty());
        assert!(cleared.multi_color_filters.is_empty());
        assert!(app.wb.sheets[0].hidden_rows.is_empty());

        app.do_undo(false);
        let restored = app.wb.sheets[0].filter.as_ref().unwrap();
        assert_eq!(restored.allows.get(&0).map(|s| s.len()), Some(2), "Ctrl+Z 必须恢复 allows");
        assert!(restored.dynamic_filters.contains_key(&1), "Ctrl+Z 必须恢复 dynamic_filters");
        assert_eq!(restored.col_colors(0).len(), 2, "Ctrl+Z 必须恢复 multi_color_filters");
        assert_eq!(app.wb.sheets[0].hidden_rows, hidden_before);
    }

    #[test]
    fn replace_comment_does_not_change_authors_in_generated_summaries() {
        use sheetcore::{model::CellRef, notes::{ThreadEntry, ThreadedComment}};
        let _env = crate::test_env::TestEnv::new("find-comment-author");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let key = CellRef::new(0, 0);
        let thread = ThreadedComment {
            r: 0, c: 0, resolved: false,
            entries: [("甲", "请核对"), ("张三", "收到")].into_iter()
                .map(|(author, text)| ThreadEntry {
                    id: sheetcore::notes::new_ooxml_guid(), author: author.into(),
                    text: text.into(), timestamp: String::new(),
                })
                .collect(),
        };
        app.wb.sheet_mut(0).notes.insert(key, thread.summary_note());
        app.wb.sheet_mut(0).threads.insert(key, thread.clone());
        let opts = app.search_opts();
        assert!(!app.replace_comment_text_at_opts(0, 0, 0, "张三", "李四", &opts).unwrap());
        assert!(!app.replace_comment_text_at(0, 0, 0, "张三", "李四", false, false).unwrap());
        assert_eq!(app.wb.sheet(0).notes[&key], thread.summary_note());
        assert_eq!(app.wb.sheet(0).threads[&key], thread);
    }

    #[test]
    fn replace_all_comments_preflights_the_entire_batch_for_plain_and_wildcard_queries() {
        use sheetcore::{model::CellRef, notes::Note};
        let _env = crate::test_env::TestEnv::new("find-replace-comment-limit");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        for (r, count) in [(0, 1), (1, 8_000)] {
            app.wb.sheet_mut(0).notes.insert(
                CellRef::new(r, 0),
                Note { r, c: 0, text: "A".repeat(count), author: "张".into() },
            );
        }
        app.find.in_comments = true;
        app.find.replace = "已完成".into();
        for (wildcards, needle) in [(false, "A"), (true, "?")] {
            app.find.use_wildcards = wildcards;
            app.find.find = needle.into();
            app.replace_all();
            assert!(app.status.contains("64 KB"), "{}", app.status);
            assert_eq!(app.wb.sheet(0).notes[&CellRef::new(0, 0)].text, "A");
            assert_eq!(app.wb.sheet(0).notes[&CellRef::new(1, 0)].text, "A".repeat(8_000));
            assert_eq!(app.undo.depth(), (0, 0));
        }
    }

    #[test]
    fn replace_all_comments_keeps_the_original_when_the_broadcast_fails() {
        use sheetcore::{model::CellRef, notes::Note};
        let env = crate::test_env::TestEnv::new("find-replace-comment-disconnected");
        env.sc("SC_HOST_ADDR", "127.0.0.1");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let key = CellRef::new(0, 0);
        app.wb.sheet_mut(0).notes.insert(
            key, Note { r: 0, c: 0, text: "原文".into(), author: "张".into() },
        );
        let net = crate::net::host(1, "甲".into(), "批注".into(), 0, "t".into()).unwrap();
        net.shutdown();
        app.net = Some(net);
        app.find.in_comments = true;
        app.find.find = "原文".into();
        app.find.replace = "新文".into();
        assert_eq!(app.replace_all_comments_with_opts(), 0);
        assert!(app.status.contains("未能同步"), "{}", app.status);
        assert_eq!(app.wb.sheet(0).notes[&key].text, "原文");
        assert_eq!(app.undo.depth(), (0, 0));
    }

    #[test]
    fn replace_wildcards_and_comment_replace_all_support_undo_and_skip_hidden() {
        use sheetcore::model::CellRef;
        use sheetcore::notes::{Note, ThreadEntry, ThreadedComment};

        let _env = crate::test_env::TestEnv::new("replace-wildcards-and-comments");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets[0].set(0, 0, text("华雅-CE2868-批次1"));
        app.wb.sheets[0].set(1, 0, text("华雅-CE2869-批次2"));
        app.wb.sheets[0].set(2, 0, text("保留CE*原样"));

        // 1. 单元格通配符单格替换 + 全部替换
        app.find.find = "CE286?".into();
        app.find.replace = "NEW".into();
        app.find.use_wildcards = true;
        app.sel = (0, 0);
        app.replace_current();
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("华雅-NEW-批次1".into()));

        app.replace_all();
        assert_eq!(app.wb.sheets[0].value(1, 0), Value::Text("华雅-NEW-批次2".into()));
        assert_eq!(app.wb.sheets[0].value(2, 0), Value::Text("保留CE*原样".into()));

        // 转义通配符 `~*`
        app.find.find = "CE~*".into();
        app.find.replace = "XX".into();
        app.replace_all();
        assert_eq!(app.wb.sheets[0].value(2, 0), Value::Text("保留XX原样".into()));

        // 2. 批注全部替换（普通 + 通配符 + 线程回复 + 仅可见单元格 + 撤销）
        app.wb.sheets[0].notes.insert(
            CellRef::new(0, 1),
            Note { r: 0, c: 1, text: "审核CE2868通过".into(), author: "张总".into() },
        );
        app.wb.sheets[0].notes.insert(
            CellRef::new(1, 1),
            Note { r: 1, c: 1, text: "隐藏行CE2869".into(), author: "张总".into() },
        );
        app.wb.sheets[0].notes.insert(
            CellRef::new(0, 2),
            Note { r: 0, c: 2, text: "隐藏列CE2869".into(), author: "张总".into() },
        );
        app.wb.sheets[0].hidden_cols.insert(2);
        let tc = ThreadedComment {
            r: 2,
            c: 1,
            resolved: false,
            entries: vec![
                ThreadEntry {
                    id: "t1".into(),
                    author: "李会计".into(),
                    timestamp: "2026-08-10T09:00:00Z".into(),
                    text: "待核对CE2860".into(),
                },
                ThreadEntry {
                    id: "t2".into(),
                    author: "王出纳".into(),
                    timestamp: "2026-08-10T10:00:00Z".into(),
                    text: "已核对CE2861".into(),
                },
            ],
        };
        app.wb.sheets[0].threads.insert(CellRef::new(2, 1), tc);
        app.wb.sheets[0].hidden_rows.insert(1);

        app.find.in_comments = true;
        app.find.skip_hidden = true;
        app.find.use_wildcards = true;
        app.find.find = "CE286?".into();
        app.find.replace = "OK".into();
        app.replace_all();

        assert_eq!(app.wb.sheets[0].notes.get(&CellRef::new(0, 1)).unwrap().text, "审核OK通过");
        assert_eq!(app.wb.sheets[0].notes.get(&CellRef::new(0, 2)).unwrap().text, "隐藏列CE2869");
        assert_eq!(
            app.wb.sheets[0].notes.get(&CellRef::new(1, 1)).unwrap().text,
            "隐藏行CE2869",
            "批注全部替换在仅可见模式下不得修改隐藏行批注"
        );
        let updated_tc = app.wb.sheets[0].threads.get(&CellRef::new(2, 1)).unwrap();
        assert_eq!(updated_tc.entries[0].text, "待核对OK");
        assert_eq!(updated_tc.entries[1].text, "已核对OK");

        // 撤销应一步恢复批注与线程原文
        app.do_undo(false);
        assert_eq!(app.wb.sheets[0].notes.get(&CellRef::new(0, 1)).unwrap().text, "审核CE2868通过");
        let restored_tc = app.wb.sheets[0].threads.get(&CellRef::new(2, 1)).unwrap();
        assert_eq!(restored_tc.entries[0].text, "待核对CE2860");
        assert_eq!(restored_tc.entries[1].text, "已核对CE2861");
    }

    #[test]
    fn find_by_fill_and_font_color_works_with_empty_query_text() {
        let _env = crate::test_env::TestEnv::new("find-format-only-colors");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let blue = [180, 210, 255];
        let red_font = [210, 30, 30];
        let blue_id = {
            let mut st = app.wb.styles.get(0).clone();
            st.fill = Some(blue);
            app.wb.styles.intern(st)
        };
        let red_font_id = {
            let mut st = app.wb.styles.get(0).clone();
            st.color = red_font;
            app.wb.styles.intern(st)
        };
        app.wb.sheets[0].set(1, 0, text("8月结转-客户A"));
        app.wb.sheets[0].set_style(1, 0, blue_id);
        // 带底色的空白格也应被按底色查到
        app.wb.sheets[0].set_style(3, 0, blue_id);
        app.wb.sheets[0].set(2, 0, text("逾期红字警告"));
        app.wb.sheets[0].set_style(2, 0, red_font_id);
        app.wb.sheets[0].set(4, 0, text("普通单元格"));

        // 空查询文本 + 按底色查找
        app.find.find.clear();
        app.find.match_fill = Some(Some(blue));
        app.find_open_new_session();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 720.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw.clone(), |ctx| app.find_dialog(ctx));
        let fill_hits = app.current_find_hits().expect("空文本按底色查找应立即可用");
        assert_eq!(
            fill_hits.iter().map(|h| (h.row, h.col)).collect::<Vec<_>>(),
            vec![(1, 0), (3, 0)]
        );

        // 切为按红字查找（空查询文本）
        app.find.match_fill = None;
        app.find.match_font_color = Some(red_font);
        app.find.results_dirty = true;
        let _ = ctx.run(raw, |ctx| app.find_dialog(ctx));
        let font_hits = app.current_find_hits().expect("空文本按字色查找应立即可用");
        assert_eq!(
            font_hits.iter().map(|h| (h.row, h.col)).collect::<Vec<_>>(),
            vec![(2, 0)]
        );
        app.find_next(false);
        assert_eq!(app.sel, (2, 0));

        // 单元格样式变更后缓存应自动刷新
        app.wb.sheets[0].set_style(4, 0, red_font_id);
        app.ensure_navigation(false);
        assert_eq!(app.current_find_hits().unwrap().len(), 2);

        // 格式过滤 + 单格替换：光标落在文本匹配但底色不匹配的普通格上时，不得误改，应跳向匹配格
        let yellow = [255, 245, 180];
        let yellow_id = {
            let mut st = app.wb.styles.get(0).clone();
            st.fill = Some(yellow);
            app.wb.styles.intern(st)
        };
        app.wb.sheets[0].set(6, 0, text("foo"));
        app.wb.sheets[0].set(7, 0, text("foo"));
        app.wb.sheets[0].set_style(7, 0, yellow_id);
        app.find.find = "foo".into();
        app.find.replace = "bar".into();
        app.find.match_font_color = None;
        app.find.match_fill = Some(Some(yellow));
        app.sel = (6, 0);
        app.sel_end = (6, 0);
        app.replace_current();
        assert_eq!(
            app.wb.sheets[0].value(6, 0),
            Value::Text("foo".into()),
            "底色不匹配的普通格不得被单格替换覆盖"
        );
        assert_eq!(app.sel, (7, 0), "应自动跳到下一个满足底色条件的命中格");
        app.replace_current();
        assert_eq!(
            app.wb.sheets[0].value(7, 0),
            Value::Text("bar".into()),
            "满足底色条件的命中格应被正常替换"
        );
    }

    #[test]
    fn find_power_ux_f3_select_all_history_arrow_nav_and_merged_col_a_context() {
        let _env = crate::test_env::TestEnv::new("find-power-ux");
        let ctx = egui::Context::default();
        ctx.set_visuals(egui::Visuals::light());
        let mut app = SheetApp::new_with_context(&ctx, None);

        // 构造类似财务台账：表头第 1 行，A2:A5 纵向合并为客户「华雅」，B/J 列有多条命中
        app.wb.sheets[0].set(0, 0, text("客户"));
        app.wb.sheets[0].set(0, 1, text("型号"));
        app.wb.sheets[0].set(0, 9, text("备注"));
        app.wb.sheets[0].set(1, 0, text("华雅"));
        app.wb.sheets[0].merges.push((1, 0, 4, 0));
        app.wb.sheets[0].set(1, 1, text("CE2868-A"));
        app.wb.sheets[0].set(3, 9, text("特批 CE2868 说明"));
        app.wb.sheets[0].set(4, 1, text("CE2868-B"));

        // 1. 合并 A 列行上下文线索：J4 (row=3, col=9) 必须穿透 A2:A5 合并拿到「华雅」与列头「备注」
        let (hdr, col_a) = app.find_hit_row_context(0, 3, 9);
        assert_eq!(hdr.as_deref(), Some("备注"));
        assert_eq!(col_a.as_deref(), Some("华雅"));

        // 2. 键盘 ↑ / ↓ 在打开的查找对话框内直接逐条切换命中，且不触发网格额外移动
        app.find.find = "CE2868".into();
        app.find_open_new_session();
        let run_key = |app: &mut SheetApp, key: Key, shift: bool| {
            let mods = if shift {
                egui::Modifiers::SHIFT
            } else {
                egui::Modifiers::NONE
            };
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(1000.0, 720.0),
                    )),
                    modifiers: mods,
                    events: vec![egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: mods,
                    }],
                    ..Default::default()
                },
                |ctx| {
                    app.find_dialog(ctx);
                    app.handle_keys(ctx);
                },
            );
        };
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 720.0))),
                ..Default::default()
            },
            |ctx| app.find_dialog(ctx),
        );
        assert_eq!(app.current_find_hits().unwrap().len(), 3);

        run_key(&mut app, Key::ArrowDown, false);
        assert_eq!(app.sel, (1, 1), "首次 ↓ 应定位到第 1 条命中 B2");
        run_key(&mut app, Key::ArrowDown, false);
        assert_eq!(app.sel, (3, 9), "再次 ↓ 应定位到第 2 条命中 J4");
        run_key(&mut app, Key::ArrowUp, false);
        assert_eq!(app.sel, (1, 1), "按 ↑ 应回到第 1 条命中 B2");

        // 3. 一键「全选命中」：选中当前工作表全部 3 个命中且不破坏当前范围
        assert_eq!(app.select_all_find_hits(), 3);
        assert_eq!(app.sel, (1, 1));
        assert_eq!(app.doc.view.extra_sel, vec![(3, 9, 3, 9), (4, 1, 4, 1)]);
        // 下一帧 find_dialog 渲染后不得误把 scope 改写成 2
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1000.0, 720.0))),
                ..Default::default()
            },
            |ctx| app.find_dialog(ctx),
        );
        assert_eq!(app.find.scope, 0, "全选命中后不应误触自动切选区");

        // 4. 关闭查找对话框后，全局 F3 / Shift+F3 仍可前后跳转命中
        app.find.open = false;
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.doc.view.extra_sel.clear();
        run_key(&mut app, Key::F3, false);
        assert_eq!(app.sel, (1, 1), "关闭对话框后 F3 应跳到下一个命中");
        run_key(&mut app, Key::F3, false);
        assert_eq!(app.sel, (3, 9), "继续 F3 应跳到第 2 个命中");
        run_key(&mut app, Key::F3, true);
        assert_eq!(app.sel, (1, 1), "Shift+F3 应跳回上一个命中");

        // 5. 搜索历史：去重 MRU 且上限 10 条
        app.find.history.clear();
        for i in 1..=12 {
            app.find.find = format!("term-{i}");
            app.find.record_history();
        }
        assert_eq!(app.find.history.len(), 10);
        assert_eq!(app.find.history[0], "term-12");
        assert_eq!(app.find.history[9], "term-3");
        app.find.find = "term-5".into();
        app.find.record_history();
        assert_eq!(app.find.history[0], "term-5");
        assert_eq!(app.find.history.len(), 10);

        // 6. 选区模式 (scope == 2) 下点「全选命中」：必须先锁定原选区，再把命中写入 sel/extra_sel
        app.find.find = "CE2868".into();
        assert!(app.select_axis_header(1, true, false, false));
        app.find_open_new_session();
        assert_eq!(app.find.scope, 2);
        assert_eq!(app.select_all_find_hits(), 2);
        assert!(!app.find.session_rects.is_empty(), "全选命中必须先锁定 B 列选区");
        assert_eq!(app.sel, (1, 1));
        assert_eq!(app.doc.view.extra_sel, vec![(4, 1, 4, 1)]);
        assert_eq!(app.current_find_hits().unwrap().len(), 2);
    }

    #[test]
    fn find_large_sheet_background_worker_and_nearby_respect_skip_hidden() {
        let _env = crate::test_env::TestEnv::new("find-bg-skip-hidden");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        for r in 0..5_000u32 {
            app.wb.sheets[0].set(
                r,
                0,
                text(if [1, 2, 4_500].contains(&r) { "TARGET" } else { "pad" }),
            );
        }
        // 近处和远处都有隐藏行、隐藏列命中。
        app.wb.sheets[0].set(0, 1, text("TARGET"));
        app.wb.sheets[0].set(4_501, 1, text("TARGET"));
        app.wb.sheets[0].hidden_cols.insert(1);
        app.wb.sheets[0].hidden_rows.insert(1);
        app.wb.sheets[0].hidden_rows_user.insert(4_500);
        app.find.find = "TARGET".into();
        app.find.skip_hidden = true;
        app.sel = (0, 0);
        app.find_next(false);
        // nearby() 必须跳过隐藏的 B1 和 A2，直接落到可见的 A3。
        assert_eq!(app.sel, (2, 0));
        wait_for_index(&mut app);
        // 后台线程快照必须保留筛选隐藏行与手动隐藏的行、列。
        assert_eq!(app.find.hits, 1);
        assert_eq!(
            app.current_find_hits().unwrap().iter().map(|h| h.row).collect::<Vec<_>>(),
            vec![2]
        );
    }

    #[test]
    fn context_menu_filter_by_cell_fill_and_font_color_and_fingerprint_multi_color() {
        use sheetcore::sort_filter::{ColorFilter, Filter};

        let _env = crate::test_env::TestEnv::new("ctx-menu-color-filter");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let blue = [180, 210, 255];
        let red = [210, 30, 30];
        let blue_id = {
            let mut st = app.wb.styles.get(0).clone();
            st.fill = Some(blue);
            app.wb.styles.intern(st)
        };
        let red_id = {
            let mut st = app.wb.styles.get(0).clone();
            st.color = red;
            app.wb.styles.intern(st)
        };
        app.wb.sheets[0].set(0, 0, text("单号"));
        app.wb.sheets[0].set(1, 0, text("A1"));
        app.wb.sheets[0].set(2, 0, text("A2"));
        app.wb.sheets[0].set(3, 0, text("A3"));
        app.wb.sheets[0].set_style(1, 0, blue_id);
        app.wb.sheets[0].set_style(2, 0, red_id);

        // 右键菜单必须暴露底色/字色筛选入口
        let rows = app.cell_ctx_menu_rows();
        let filter_sub = rows.iter().find(|r| r.label == "筛选").unwrap();
        assert!(filter_sub.children.iter().any(|r| r.act == Some(CtxAct::FilterByCellFillColor) && r.enabled));
        assert!(filter_sub.children.iter().any(|r| r.act == Some(CtxAct::FilterByCellFontColor) && r.enabled));

        // 选中蓝色行 -> 右键按底色筛选 -> 隐藏第 2、3 行 -> Ctrl+Z 完整撤销
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        app.ctx_menu_run(CtxAct::FilterByCellFillColor, 0, &ctx);
        assert!(app.wb.sheets[0].hidden_rows.contains(&2));
        assert!(app.wb.sheets[0].hidden_rows.contains(&3));
        assert!(!app.wb.sheets[0].hidden_rows.contains(&1));
        app.do_undo(false);
        assert!(app.wb.sheets[0].hidden_rows.is_empty());

        // 选中红字行 -> 右键按字色筛选 -> 仅保留红字行
        app.sel = (2, 0);
        app.sel_end = (2, 0);
        app.ctx_menu_run(CtxAct::FilterByCellFontColor, 0, &ctx);
        assert!(app.wb.sheets[0].hidden_rows.contains(&1));
        assert!(app.wb.sheets[0].hidden_rows.contains(&3));
        assert!(!app.wb.sheets[0].hidden_rows.contains(&2));

        // grid_render_cache::filter_fingerprint 必须区分 multi_color_filters
        let base_f = Filter::new(0, 0, 3, 0);
        let mut multi_f = Filter::new(0, 0, 3, 0);
        multi_f.set_col_colors(0, vec![ColorFilter::Fill(Some(blue)), ColorFilter::Font(red)]);
        assert_ne!(
            crate::grid_render_cache::filter_fingerprint(Some(&base_f)),
            crate::grid_render_cache::filter_fingerprint(Some(&multi_f)),
            "多色筛选必须改变 filter_fingerprint 以刷新表头漏斗图标"
        );
    }

    #[test]
    fn unified_query_semantics_across_find_next_find_all_replace_current_and_replace_all() {
        use sheetcore::model::CellRef;
        use sheetcore::notes::Note;

        let _env = crate::test_env::TestEnv::new("unified-query-semantics");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));

        let yellow = [255u8, 245, 160];
        let red_font = [200u8, 25, 25];
        let yellow_bold_sid = {
            let mut st = app.wb.styles.get(0).clone();
            st.fill = Some(yellow);
            st.color = red_font;
            st.bold = true;
            app.wb.styles.intern(st)
        };
        let plain_bold_sid = {
            let mut st = app.wb.styles.get(0).clone();
            st.bold = true;
            app.wb.styles.intern(st)
        };

        // Sheet 0: multi-rect selection A1:A5 + C1:C5, with column B as out-of-scope gap.
        // Row 2 is filter-hidden, Row 3 is user-hidden.
        for r in 0..5u32 {
            app.wb.sheets[0].set(r, 0, text(&format!("CE286{r}-a")));
            app.wb.sheets[0].set(r, 1, text(&format!("CE286{r}-gap")));
            app.wb.sheets[0].set(r, 2, text(&format!("CE286{r}-c")));
            app.wb.sheets[0].set_style(r, 0, yellow_bold_sid);
            app.wb.sheets[0].set_style(r, 1, yellow_bold_sid);
            app.wb.sheets[0].set_style(r, 2, yellow_bold_sid);
        }
        // Make (4, 0) wrong format (bold only, no yellow fill / red font)
        app.wb.sheets[0].set_style(4, 0, plain_bold_sid);
        app.wb.sheets[0].hidden_rows.insert(2);
        app.wb.sheets[0].hidden_rows_user.insert(3);

        // Sheet 1: cross-sheet matching & non-matching cells
        app.wb.sheets[1].set(0, 0, text("CE2869-s2"));
        app.wb.sheets[1].set_style(0, 0, yellow_bold_sid);
        app.wb.sheets[1].set(1, 0, text("CE2869-s2-plain"));

        // 1. Multi-selection + wildcard + format filter + skip_hidden
        app.find.find = "ce286?".into();
        app.find.replace = "OK".into();
        app.find.use_wildcards = true;
        app.find.skip_hidden = true;
        app.find.match_fill = Some(Some(yellow));
        app.find.match_font_color = Some(red_font);
        app.find.match_bold = true;
        app.find.scope = 2;
        app.sel = (0, 0);
        app.sel_end = (4, 0);
        app.doc.view.extra_sel = vec![(0, 2, 4, 2)];

        let expected = vec![
            Hit { sheet: 0, row: 0, col: 0 },
            Hit { sheet: 0, row: 0, col: 2 },
            Hit { sheet: 0, row: 1, col: 0 },
            Hit { sheet: 0, row: 1, col: 2 },
            Hit { sheet: 0, row: 4, col: 2 },
        ];
        assert_eq!(app.find_hits(), expected);
        app.ensure_navigation(true);
        assert_eq!(*app.current_find_hits().unwrap(), expected);

        // Verify find_next forward & backward walk the exact same hit list
        app.sel = (0, 0);
        app.find_next(false);
        assert_eq!(app.sel, (0, 2));
        app.find_next(false);
        assert_eq!(app.sel, (1, 0));
        app.find_next(true);
        assert_eq!(app.sel, (0, 2));
        app.find_next(true);
        assert_eq!(app.sel, (0, 0));

        // Verify replace_current refuses out-of-selection (1, 1), hidden (2, 0), and wrong-format (4, 0)
        for bad in [(1u32, 1u32), (2, 0), (4, 0)] {
            let before = app.wb.sheets[0].value(bad.0, bad.1);
            app.sel = bad;
            app.sel_end = bad;
            app.replace_current();
            assert_eq!(
                app.wb.sheets[0].value(bad.0, bad.1),
                before,
                "replace_current 不得修改不符合统一查询条件的单元格 {bad:?}"
            );
            assert!(
                expected.contains(&Hit { sheet: 0, row: app.sel.0, col: app.sel.1 }),
                "跳过非命中格后应跳向有效命中，实际={:?}",
                app.sel
            );
        }

        // Replace All must update ONLY the exact 5 hits in multi-selection
        app.replace_all();
        for &h in &expected {
            assert!(
                app.wb.sheets[0].value(h.row, h.col).display().starts_with("OK-"),
                "命中格 {:?} 应被替换",
                h
            );
        }
        assert_eq!(app.wb.sheets[0].value(0, 1), Value::Text("CE2860-gap".into()), "多选区中间列 B 不能动");
        assert_eq!(app.wb.sheets[0].value(2, 0), Value::Text("CE2862-a".into()), "筛选隐藏行不能动");
        assert_eq!(app.wb.sheets[0].value(3, 2), Value::Text("CE2863-c".into()), "手动隐藏行不能动");
        assert_eq!(app.wb.sheets[0].value(4, 0), Value::Text("CE2864-a".into()), "格式不匹配格不能动");
        assert_eq!(app.wb.sheets[1].value(0, 0), Value::Text("CE2869-s2".into()), "选区模式不能动其他表");

        // 2. Cross-sheet workbook scope (scope == 1) with format filter
        app.find.scope = 1;
        app.find.session_rect = None;
        app.find.session_rects.clear();
        app.find_jobs.find_navigation = None;
        let wb_hits = app.find_hits();
        assert_eq!(
            wb_hits,
            vec![
                Hit { sheet: 0, row: 0, col: 1 },
                Hit { sheet: 0, row: 1, col: 1 },
                Hit { sheet: 0, row: 4, col: 1 },
                Hit { sheet: 1, row: 0, col: 0 },
            ]
        );
        app.ensure_navigation(false);
        assert_eq!(*app.current_find_hits().unwrap(), wb_hits);
        app.replace_all();
        assert_eq!(app.wb.sheets[1].value(0, 0), Value::Text("OK-s2".into()));
        assert_eq!(app.wb.sheets[1].value(1, 0), Value::Text("CE2869-s2-plain".into()));

        // 3. Comment mode with format filter + multi-selection + skip_hidden + wildcards
        app.wb.sheets[0].notes.insert(
            CellRef::new(0, 0),
            Note { r: 0, c: 0, author: "审".into(), text: "批注CE2861".into() },
        );
        app.wb.sheets[0].notes.insert(
            CellRef::new(2, 0), // hidden row
            Note { r: 2, c: 0, author: "审".into(), text: "批注CE2862".into() },
        );
        app.wb.sheets[0].notes.insert(
            CellRef::new(0, 1), // outside multi-rect
            Note { r: 0, c: 1, author: "审".into(), text: "批注CE2863".into() },
        );
        app.wb.sheets[0].notes.insert(
            CellRef::new(4, 0), // wrong format
            Note { r: 4, c: 0, author: "审".into(), text: "批注CE2864".into() },
        );
        app.find.in_comments = true;
        app.find.scope = 2;
        app.sel = (0, 0);
        app.sel_end = (4, 0);
        app.doc.view.extra_sel = vec![(0, 2, 4, 2)];
        app.find.session_rect = None;
        app.find.session_rects.clear();
        app.find_jobs.find_navigation = None;
        let cmt_hits = app.find_hits();
        assert_eq!(cmt_hits, vec![Hit { sheet: 0, row: 0, col: 0 }]);
        app.ensure_navigation(true);
        assert_eq!(*app.current_find_hits().unwrap(), cmt_hits);
        app.replace_all();
        assert_eq!(app.wb.sheets[0].notes[&CellRef::new(0, 0)].text, "批注OK");
        assert_eq!(app.wb.sheets[0].notes[&CellRef::new(2, 0)].text, "批注CE2862");
        assert_eq!(app.wb.sheets[0].notes[&CellRef::new(0, 1)].text, "批注CE2863");
        assert_eq!(app.wb.sheets[0].notes[&CellRef::new(4, 0)].text, "批注CE2864");
    }

    #[test]
    fn replace_write_eligibility_protects_formulas_pivots_protected_sheets_empty_fill_and_comment_authors() {
        use sheetcore::model::CellRef;
        use sheetcore::notes::{Note, ThreadEntry, ThreadedComment};
        use sheetcore::pivot::Agg;
        use sheetcore::pivot_engine::PivotTableModel;
        use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};

        let _env = crate::test_env::TestEnv::new("replace-write-eligibility");
        let ctx = egui::Context::default();

        // 1. Formula result protection + non-matching formula cell must not trigger false rejection
        {
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.wb.sheets[0].set(0, 0, Cell { value: Value::Number(4.0), formula: Some("=2+2".into()) });
            app.wb.sheets[0].set(1, 0, Cell { value: Value::Number(100.0), formula: Some("=50*2".into()) });
            app.wb.sheets[0].set(2, 0, text("100"));
            app.find.find = "100".into();
            app.find.replace = "999".into();

            // Cursor on non-matching formula A1 (=2+2 -> "4"): should simply jump to next hit without formula error
            app.sel = (0, 0);
            app.sel_end = (0, 0);
            app.replace_current();
            assert_eq!(app.sel, (1, 0));
            assert!(!app.status.contains("公式结果"), "未命中的公式格不应误报公式保护: {}", app.status);
            assert_eq!(app.wb.sheets[0].get(0, 0).unwrap().formula.as_deref(), Some("=2+2"));

            // Now on matching formula A2 (=50*2 -> "100"): must refuse and jump to A3 while keeping formula reason
            app.replace_current();
            assert_eq!(app.wb.sheets[0].get(1, 0).unwrap().formula.as_deref(), Some("=50*2"));
            assert!(app.status.contains("公式结果"), "{}", app.status);
            assert_eq!(app.sel, (2, 0));
            assert_eq!(app.undo.depth(), (0, 0));

            // Replace All skips formula A2, replaces literal A3
            app.replace_all();
            assert_eq!(app.wb.sheets[0].get(1, 0).unwrap().formula.as_deref(), Some("=50*2"));
            assert_eq!(app.wb.sheets[0].value(2, 0), Value::Number(999.0));
            assert!(app.status.contains("公式结果"), "{}", app.status);
        }

        // 2. Pivot table result protection (find hits pivot, replace_current & replace_all both block)
        {
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.wb.sheets[0].set(0, 0, text("部门"));
            app.wb.sheets[0].set(0, 1, text("金额"));
            app.wb.sheets[0].set(1, 0, text("华东"));
            app.wb.sheets[0].set(1, 1, Cell { value: Value::Number(10.0), formula: None });
            app.wb.sheets[0].set(2, 0, text("华南"));
            app.wb.sheets[0].set(2, 1, Cell { value: Value::Number(5.0), formula: None });
            let src_name = app.wb.sheets[0].name.clone();
            let src_id = Some(app.wb.sheets[0].identity);
            let model = PivotTableModel::new(
                "PT_PROTECT".into(),
                src_name,
                src_id,
                0,
                (5, 0),
                PivotSpec2 {
                    source: (0, 0, 2, 1),
                    rows: vec![AxisField::plain(0)],
                    cols: Vec::new(),
                    values: vec![ValueField {
                        col: 1,
                        agg: Agg::Sum,
                        label: None,
                        show_as: ShowAs::Normal,
                        base: None,
                    }],
                    filters: Vec::new(),
                    layout: PivotLayout::default(),
                },
            );
            let pid = model.id;
            app.wb.pivots.push(model);
            app.recompute_pivot_by_id(pid, "生成透视表", false);
            let prect = app.wb.pivots[0].rect;
            let total_pos = (prect.2, prect.1 + 1);
            assert_eq!(app.wb.sheets[0].value(total_pos.0, total_pos.1), Value::Number(15.0));

            app.undo.clear();
            app.wb.dirty = false;
            app.find.find = "15".into();
            app.find.replace = "99".into();
            let hits = app.find_hits();
            assert!(
                hits.contains(&Hit { sheet: 0, row: total_pos.0, col: total_pos.1 }),
                "查找必须能命中透视表结果单元格: {hits:?}"
            );

            app.sel = total_pos;
            app.sel_end = total_pos;
            app.replace_current();
            assert!(app.status.contains("数据透视表"), "{}", app.status);
            assert_eq!(app.wb.sheets[0].value(total_pos.0, total_pos.1), Value::Number(15.0));
            assert_eq!(app.undo.depth(), (0, 0));
            assert!(!app.wb.dirty);

            app.replace_all();
            assert!(app.status.contains("数据透视表"), "{}", app.status);
            assert_eq!(app.wb.sheets[0].value(total_pos.0, total_pos.1), Value::Number(15.0));
            let writes = vec![sheetcore::tx::CellWrite::cell(total_pos.0, total_pos.1, text("覆盖"))];
            use crate::tx_exec::AccessRequirements;
            let access = || AccessRequirements::for_sheet(0);
            for req in [
                access().with_content_rect((prect.2, prect.3, prect.0, prect.1)),
                access().with_source_clear(0, vec![total_pos], vec![], false),
                access().with_source_clear(0, vec![], vec![prect], true),
            ] {
                assert_eq!(app.preflight_access(&req, "测试"), Err(sheetcore::tx::TxError::WriteBlocked));
                assert!(app.status.contains("数据透视表"), "{}", app.status);
            }
            assert!(app.preflight_access(&access().with_format_rect(prect), "格式").is_ok());
            app.wb.pivots.clear();
            app.wb.external_pivots.push(sheetcore::pivot_parse::external::ExternalPivot::stub_for_test(
                app.wb.sheet(0).identity, "External".into(), "xl/pivotTables/pivotTable9.xml".into(), prect,
            ));
            assert_eq!(app.preflight_access(&access().with_content_rect(prect), "改外部透视表"),
                Err(sheetcore::tx::TxError::WriteBlocked));
            assert!(matches!(
                app.execute_cell_batch_edit(sheetcore::tx::CellBatchIntent::new(0, writes), "编辑", (0, 0, 0)),
                Err(sheetcore::tx::TxError::WriteBlocked)
            ));
            assert_eq!(app.wb.sheets[0].value(total_pos.0, total_pos.1), Value::Number(15.0));
            assert_eq!(app.undo.depth(), (0, 0));
            assert!(!app.wb.dirty);
        }

        // 3. Sheet protection (locked cell blocked, unlocked cell allowed)
        {
            let mut app = SheetApp::new_with_context(&ctx, None);
            let unlocked_sid = {
                let mut st = app.wb.styles.get(0).clone();
                st.locked = false;
                app.wb.styles.intern(st)
            };
            app.wb.sheets[0].set(0, 0, text("OLD"));
            app.wb.sheets[0].set(1, 0, text("OLD"));
            app.wb.sheets[0].set_style(1, 0, unlocked_sid);
            app.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection::default());
            app.wb.dirty = false;
            app.find.find = "OLD".into();
            app.find.replace = "NEW".into();

            // Query finds BOTH locked and unlocked cells
            assert_eq!(app.find_hits().len(), 2);

            // Single replace on locked A1 must be blocked
            app.sel = (0, 0);
            app.sel_end = (0, 0);
            app.replace_current();
            assert!(app.status.contains("受保护"), "{}", app.status);
            assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("OLD".into()));
            assert_eq!(app.undo.depth(), (0, 0));
            assert!(!app.wb.dirty);

            // Replace All across sheet hits locked A1 -> entire batch refused atomically
            app.replace_all();
            assert!(app.status.contains("受保护"), "{}", app.status);
            assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("OLD".into()));
            assert_eq!(app.wb.sheets[0].value(1, 0), Value::Text("OLD".into()));
            assert_eq!(app.undo.depth(), (0, 0));
            assert!(!app.wb.dirty);

            // Single replace on unlocked A2 succeeds
            app.sel = (1, 0);
            app.sel_end = (1, 0);
            app.replace_current();
            assert_eq!(app.wb.sheets[0].value(1, 0), Value::Text("NEW".into()));
            assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("OLD".into()));
            assert_eq!(app.undo.depth(), (1, 0));
            assert!(app.wb.dirty);
        }

        // 4. Empty search needle with fill-only format filter: finds hits, NEVER replaces!
        {
            let mut app = SheetApp::new_with_context(&ctx, None);
            let yellow = [255u8, 250, 150];
            let yellow_sid = {
                let mut st = app.wb.styles.get(0).clone();
                st.fill = Some(yellow);
                app.wb.styles.intern(st)
            };
            app.wb.sheets[0].set(0, 0, text("保留文本"));
            app.wb.sheets[0].set_style(0, 0, yellow_sid);
            app.wb.sheets[0].set_style(1, 0, yellow_sid); // styled blank
            app.wb.dirty = false;

            app.find.find.clear();
            app.find.replace = "误替换".into();
            app.find.match_fill = Some(Some(yellow));

            assert_eq!(
                app.find_hits(),
                vec![Hit { sheet: 0, row: 0, col: 0 }, Hit { sheet: 0, row: 1, col: 0 }]
            );
            assert!(!app.compiled_search().is_replaceable());

            // Try replace_current on both non-empty and styled blank yellow cells
            for pos in [(0u32, 0u32), (1, 0)] {
                app.sel = pos;
                app.sel_end = pos;
                app.replace_current();
                assert!(app.status.contains("空关键词"), "{}", app.status);
            }
            // Try replace_all and start_replace_scan
            app.replace_all();
            app.start_replace_scan();
            assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("保留文本".into()));
            assert_eq!(app.wb.sheets[0].value(1, 0), Value::Empty);
            assert_eq!(app.undo.depth(), (0, 0));
            assert!(!app.wb.dirty);
        }

        // 5. Comment author match must NOT overwrite comment text or thread summary
        {
            let mut app = SheetApp::new_with_context(&ctx, None);
            let k1 = CellRef::new(0, 0);
            let k2 = CellRef::new(1, 0);
            let note = Note { r: 0, c: 0, author: "王复核".into(), text: "请核对科目余额".into() };
            let thread = ThreadedComment {
                r: 1,
                c: 0,
                resolved: false,
                entries: vec![
                    ThreadEntry {
                        id: "e1".into(),
                        author: "王复核".into(),
                        timestamp: String::new(),
                        text: "凭证齐全".into(),
                    },
                ],
            };
            app.wb.sheets[0].notes.insert(k1, note.clone());
            app.wb.sheets[0].notes.insert(k2, thread.summary_note());
            app.wb.sheets[0].threads.insert(k2, thread.clone());
            app.wb.dirty = false;

            app.find.in_comments = true;
            app.find.find = "王复核".into();
            app.find.replace = "李复核".into();
            assert_eq!(app.find_hits(), vec![Hit { sheet: 0, row: 0, col: 0 }, Hit { sheet: 0, row: 1, col: 0 }]);

            app.sel = (0, 0);
            app.replace_current();
            app.sel = (1, 0);
            app.replace_current();
            app.replace_all();

            assert_eq!(app.wb.sheets[0].notes[&k1], note);
            assert_eq!(app.wb.sheets[0].notes[&k2], thread.summary_note());
            assert_eq!(app.wb.sheets[0].threads[&k2], thread);
            assert_eq!(app.undo.depth(), (0, 0));
            assert!(!app.wb.dirty);
        }
    }

    #[test]
    fn high_style_count_3000_styles_nearby_find_and_replace_stay_fast() {
        let _env = crate::test_env::TestEnv::new("find-3000-styles-perf");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);

        // Intern 3,000 strictly distinct styles (unique RGB fills)
        let mut target_sid = 0u16;
        for i in 1..=3_000u32 {
            let r = ((i >> 8) & 0xFF) as u8;
            let g = (i & 0xFF) as u8;
            let b = ((i * 7) & 0xFF) as u8;
            let mut st = app.wb.styles.get(0).clone();
            st.fill = Some([r, g, b]);
            st.bold = i == 3_000;
            let sid = app.wb.styles.intern(st);
            if i == 3_000 {
                target_sid = sid;
            }
        }
        assert!(app.wb.styles.len() >= 3_001);
        let target_fill = app.wb.styles.get(target_sid).fill;

        // Populate 5,000 rows (> 4096 async threshold so `find_next` exercises `Query::nearby`)
        for r in 0..5_000u32 {
            let label = if r == 50 || r == 80 || r == 4_800 {
                "TARGET"
            } else {
                "pad"
            };
            app.wb.sheets[0].set(r, 0, text(label));
            let sid = if r == 80 || r == 4_800 {
                target_sid
            } else {
                ((r % 2_900) + 1) as u16
            };
            app.wb.sheets[0].set_style(r, 0, sid);
        }

        app.find.find = "TARGET".into();
        app.find.replace = "REPLACED".into();
        app.find.match_fill = Some(target_fill);
        app.find.match_bold = true;
        app.sel = (0, 0);
        app.sel_end = (0, 0);

        let started = std::time::Instant::now();
        // Triggers async indexing + `Query::nearby` scanning past row 50 (wrong style) to row 80
        app.find_next(false);
        assert_eq!(app.sel, (80, 0), "nearby 必须跳过样式不匹配的 row 50 并命中 row 80");
        wait_for_index(&mut app);
        let nav_elapsed = started.elapsed();

        let expected = vec![
            Hit { sheet: 0, row: 80, col: 0 },
            Hit { sheet: 0, row: 4_800, col: 0 },
        ];
        assert_eq!(app.find_hits(), expected);
        assert_eq!(*app.current_find_hits().unwrap(), expected);

        // Single replace on wrong-style row 50 must skip without rebuilding full style table
        app.sel = (50, 0);
        app.sel_end = (50, 0);
        app.replace_current();
        assert_eq!(app.wb.sheets[0].value(50, 0), Value::Text("TARGET".into()));
        assert_eq!(app.sel, (80, 0));

        // Replace row 80, then Replace All for row 4,800
        app.replace_current();
        assert_eq!(app.wb.sheets[0].value(80, 0), Value::Text("REPLACED".into()));
        app.replace_all();
        let finish_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.find_jobs.find_scan.is_some() {
            app.poll_find_scan();
            assert!(std::time::Instant::now() < finish_deadline);
            std::thread::yield_now();
        }
        assert_eq!(app.wb.sheets[0].value(4_800, 0), Value::Text("REPLACED".into()));
        assert_eq!(app.wb.sheets[0].value(50, 0), Value::Text("TARGET".into()));
        let budget = if cfg!(debug_assertions) {
            std::time::Duration::from_secs(10)
        } else {
            std::time::Duration::from_secs(2)
        };
        assert!(
            nav_elapsed < budget,
            "3000 样式下查找不应出现明显退化: {nav_elapsed:?} (budget={budget:?})"
        );

        // Verify `Query::nearby` early-exits before compiling `StyleSearchCache`
        // for out-of-bounds cursor, boundary edge, comments with format filter, and fill-only styled blanks.
        let cur_q = app.navigation_query();
        assert!(cur_q.nearby(&app.wb, Hit { sheet: 0, row: 9_999, col: 0 }, false).is_none());
        assert!(cur_q.nearby(&app.wb, Hit { sheet: 0, row: 0, col: 0 }, true).is_none());
        assert!(cur_q.nearby(&app.wb, Hit { sheet: 0, row: 4_999, col: 0 }, false).is_none());
        assert!(cur_q.nearby(&app.wb, Hit { sheet: 1, row: 0, col: 0 }, false).is_none());

        app.find.in_comments = true;
        let cmt_q = app.navigation_query();
        assert!(cmt_q.nearby(&app.wb, Hit { sheet: 0, row: 10, col: 0 }, false).is_none());

        app.find.in_comments = false;
        app.find.find.clear();
        let fill_only_q = app.navigation_query();
        assert!(fill_only_q.options.includes_styled_blanks(&fill_only_q.needle));
        assert!(fill_only_q.nearby(&app.wb, Hit { sheet: 0, row: 10, col: 0 }, false).is_none());
    }

    #[test]
    fn m53c_protected_sheet_format_replace_refused_atomically_zero_residue() {
        let _env = crate::test_env::TestEnv::new("m53c-protected-format-replace");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);

        let yellow = [255u8, 250, 150];
        let yellow_locked_sid = {
            let mut st = app.wb.styles.get(0).clone();
            st.fill = Some(yellow);
            st.locked = true;
            app.wb.styles.intern(st)
        };
        let yellow_unlocked_sid = {
            let mut st = app.wb.styles.get(0).clone();
            st.fill = Some(yellow);
            st.locked = false;
            app.wb.styles.intern(st)
        };
        let plain_unlocked_sid = {
            let mut st = app.wb.styles.get(0).clone();
            st.locked = false;
            app.wb.styles.intern(st)
        };
        let blue_unlocked_sid = {
            let mut st = app.wb.styles.get(0).clone();
            st.fill = Some([180, 210, 255]);
            st.locked = false;
            app.wb.styles.intern(st)
        };

        // A1: locked + yellow ("OLD"), A2: unlocked + yellow ("OLD"), A3: unlocked + plain ("OLD")
        app.wb.sheets[0].set(0, 0, text("OLD"));
        app.wb.sheets[0].set_style(0, 0, yellow_locked_sid);
        app.wb.sheets[0].set(1, 0, text("OLD"));
        app.wb.sheets[0].set_style(1, 0, yellow_unlocked_sid);
        app.wb.sheets[0].set(2, 0, text("OLD"));
        app.wb.sheets[0].set_style(2, 0, plain_unlocked_sid);
        app.wb.sheets[0].protection = Some(sheetcore::protection::SheetProtection {
            sheet: true,
            ..Default::default()
        });
        app.wb.sheets[0].protection.as_mut().unwrap().perms.format_cells = false;
        app.undo.clear();
        app.wb.dirty = false;
        let gen0 = app.doc_gen;

        // 1. Format-filtered Replace All hitting locked A1 + unlocked A2 must refuse ENTIRE batch atomically.
        app.find.find = "OLD".into();
        app.find.replace = "NEW".into();
        app.find.match_fill = Some(Some(yellow));
        app.replace_all();
        assert!(app.status.contains("受保护"), "status={}", app.status);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("OLD".into()));
        assert_eq!(app.wb.sheets[0].value(1, 0), Value::Text("OLD".into()));
        assert_eq!(app.wb.sheets[0].value(2, 0), Value::Text("OLD".into()));
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, gen0);

        // 2. AccessRequirements distinguishes content write vs `ProtOp::FormatCells` on unlocked A2:
        //    - format_cells=false + replace_style=Some(...) -> refused with zero residue!
        let fmt_err = app
            .execute_single_replace_tx(0, 1, 0, text("NEW_FMT"), Some(blue_unlocked_sid))
            .expect_err("format-changing single replace must be blocked when format_cells=false");
        assert_eq!(fmt_err, sheetcore::tx::TxError::WriteBlocked);
        assert_eq!(app.wb.sheets[0].value(1, 0), Value::Text("OLD".into()));
        assert_eq!(app.wb.sheets[0].style_of(1, 0), yellow_unlocked_sid);
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);

        //    - Batch Replace All with `replace_style: Some(...)` also enforces `ProtOp::FormatCells` atomically.
        let guard = app.capture_replacement_guard(Some(0));
        let mut staged = sheetcore::Sheet::default();
        staged.set(1, 0, text("NEW_BATCH_FMT"));
        let mut sheets = std::collections::BTreeMap::new();
        sheets.insert(0, (staged, vec![(1, 0)]));
        let batch_fmt_err = app
            .prepare_replacement_tx(
                &guard,
                false,
                Arc::new(app.wb.clone()),
                sheets,
                None,
                Vec::new(),
                1,
                false,
                Some(blue_unlocked_sid),
                "ok".into(),
            )
            .err()
            .expect("format-changing Replace All must be blocked when format_cells=false");
        assert_eq!(batch_fmt_err, sheetcore::tx::TxError::WriteBlocked);
        assert_eq!(app.wb.sheets[0].value(1, 0), Value::Text("OLD".into()));
        assert_eq!(app.wb.sheets[0].style_of(1, 0), yellow_unlocked_sid);
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);

        //    - Content-only single replace on unlocked A2 succeeds even when format_cells=false.
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        app.replace_current();
        assert_eq!(app.wb.sheets[0].value(1, 0), Value::Text("NEW".into()));
        assert_eq!(app.wb.sheets[0].style_of(1, 0), yellow_unlocked_sid);
        assert_eq!(app.undo.depth(), (1, 0));
        assert!(app.wb.dirty);

        //    - Enabling format_cells=true allows format-changing single replace cleanly.
        app.wb.sheets[0].protection.as_mut().unwrap().perms.format_cells = true;
        let changed = app
            .execute_single_replace_tx(0, 1, 0, text("NEW_FMT_OK"), Some(blue_unlocked_sid))
            .expect("format-changing replace must succeed when format_cells=true");
        assert!(changed);
        assert_eq!(app.wb.sheets[0].value(1, 0), Value::Text("NEW_FMT_OK".into()));
        assert_eq!(app.wb.sheets[0].style_of(1, 0), blue_unlocked_sid);
        assert_eq!(app.undo.depth(), (2, 0));
    }

    #[test]
    fn m53c_async_replace_commit_guard_intercepts_doc_switch_and_sheet_drift_zero_residue() {
        let _env = crate::test_env::TestEnv::new("m53c-async-replace-commit-guard");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        for r in 0..ASYNC_REPLACE_THRESHOLD as u32 {
            app.wb.sheets[0].set(r, 0, text("OLD"));
        }
        app.wb.sheets[1].set(0, 0, text("OLD"));
        app.undo.clear();
        app.wb.dirty = false;
        let gen0 = app.doc_gen;

        // 1. Sheet switch while async Replace All (`>= ASYNC_REPLACE_THRESHOLD`) is in flight
        //    must be intercepted by ReplacementGuard with zero residue.
        app.find.find = "OLD".into();
        app.find.replace = "NEW".into();
        app.find.scope = 0; // current sheet
        app.replace_all();
        let wait_worker = std::time::Instant::now();
        while app
            .find_jobs
            .find_scan
            .as_ref()
            .is_some_and(|s| s.worker.is_none())
        {
            app.poll_find_scan();
            assert!(wait_worker.elapsed().as_secs() < 5);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            app.find_jobs.find_scan.as_ref().is_some_and(|s| s.worker.is_some()),
            "ASYNC_REPLACE_THRESHOLD ({ASYNC_REPLACE_THRESHOLD}) hits must enter async worker path"
        );
        // Switch active sheet before async worker result is consumed.
        app.sheet_idx = 1;
        app.poll_find_scan();
        assert!(app.find_jobs.find_scan.is_none());
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("OLD".into()));
        assert_eq!(
            app.wb.sheets[0].value(ASYNC_REPLACE_THRESHOLD as u32 - 1, 0),
            Value::Text("OLD".into())
        );
        assert_eq!(app.wb.sheets[1].value(0, 0), Value::Text("OLD".into()));
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, gen0);
        assert!(app.doc.collab.outbox.is_empty());

        // 2. Direct CommitGuard drift checks on `commit_prepared_replacement_tx`:
        //    (a) Document switch (`doc_uid` drift) after prepare -> Err(InvalidSheet), zero residue.
        app.sheet_idx = 0;
        let guard_a = app.capture_replacement_guard(Some(0));
        let mut staged_a = sheetcore::Sheet::default();
        staged_a.set(0, 0, text("DRIFTED_DOC"));
        let mut sheets_a = std::collections::BTreeMap::new();
        sheets_a.insert(0, (staged_a, vec![(0, 0)]));
        let prepared_a = app
            .prepare_replacement_tx(
                &guard_a,
                false,
                Arc::new(app.wb.clone()),
                sheets_a,
                None,
                Vec::new(),
                1,
                false,
                None,
                "ok".into(),
            )
            .expect("prepare on Doc A must succeed");

        app.open_in_new_tab(std::path::PathBuf::new());
        let doc_b_gen = app.doc_gen;
        let err_doc = app
            .commit_prepared_replacement_tx(prepared_a)
            .expect_err("stale PreparedReplacement from Doc A must be rejected on Doc B");
        assert_eq!(err_doc, sheetcore::tx::TxError::InvalidSheet);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Empty);
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, doc_b_gen);
        assert!(app.doc.collab.outbox.is_empty());

        //    (b) Sheet identity drift (sheet replaced at same index) after prepare -> Err(InvalidSheet), zero residue.
        app.switch_tab(0);
        let guard_id = app.capture_replacement_guard(Some(0));
        let mut staged_id = sheetcore::Sheet::default();
        staged_id.set(0, 0, text("DRIFTED_SHEET"));
        let mut sheets_id = std::collections::BTreeMap::new();
        sheets_id.insert(0, (staged_id, vec![(0, 0)]));
        let prepared_id = app
            .prepare_replacement_tx(
                &guard_id,
                false,
                Arc::new(app.wb.clone()),
                sheets_id,
                None,
                Vec::new(),
                1,
                false,
                None,
                "ok".into(),
            )
            .expect("prepare before sheet drift must succeed");
        app.wb.sheets[0].identity = app.wb.sheets[0].identity.wrapping_add(999);
        let gen_before_drift = app.doc_gen;
        let err_sheet = app
            .commit_prepared_replacement_tx(prepared_id)
            .expect_err("PreparedReplacement must reject sheet identity drift");
        assert_eq!(err_sheet, sheetcore::tx::TxError::InvalidSheet);
        assert_eq!(app.wb.sheets[0].value(0, 0), Value::Text("OLD".into()));
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
        assert_eq!(app.doc_gen, gen_before_drift);
        assert!(app.doc.collab.outbox.is_empty());
    }

    #[test]
    fn find_navigation_reveals_hits_past_large_frozen_panes_in_rendered_viewport() {
        let _env = crate::test_env::TestEnv::new("find-large-frozen-panes-visible");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(960.0, 640.0));

        let render_grid = |app: &mut SheetApp, step: usize| {
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(step as f64 * 0.05),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| app.draw_grid_pane(ui, ctx, false));
            });
        };

        // Independent geometry check against the actual painted `last_grid_hit` viewport snapshot.
        let assert_sel_unobstructed = |app: &mut SheetApp, step: &mut usize, label: &str| {
            *step += 1;
            render_grid(app, *step);
            let snap = app
                .interaction
                .last_grid_hit
                .as_ref()
                .expect("draw_grid_pane must record last_grid_hit");
            let (cols, rows) = app.view_axes();
            let (fy, fx) = snap.frozen;
            let (r1, c1, r2, c2) = app
                .merge_rect_at(app.sel.0, app.sel.1)
                .unwrap_or((app.sel.0, app.sel.1, app.sel.0, app.sel.1));
            let body_x = snap.body.x;
            let body_y = snap.body.y;
            let frozen_w = cols.pos(fx);
            let frozen_h = rows.pos(fy);

            if r1 >= fy {
                let y_top = body_y + rows.pos(r1) - frozen_h - snap.scroll.y;
                let y_bot = body_y + rows.pos(r2) + rows.size(r2) - frozen_h - snap.scroll.y;
                let body_h = snap.rect.bottom() - body_y;
                assert!(
                    y_top >= body_y - 0.5,
                    "[{label}] sel=({r1},{c1})..=({r2},{c2}) top {y_top:.1} is occluded by frozen rows ending at body_y={body_y:.1} (scroll.y={:.1}, frozen_h={frozen_h:.1})",
                    snap.scroll.y
                );
                assert!(
                    y_top < snap.rect.bottom(),
                    "[{label}] sel top {y_top:.1} fell below viewport bottom {:.1}",
                    snap.rect.bottom()
                );
                if y_bot - y_top <= body_h + 0.5 {
                    assert!(
                        y_bot <= snap.rect.bottom() + 0.5,
                        "[{label}] sel bottom {y_bot:.1} clipped past viewport bottom {:.1}",
                        snap.rect.bottom()
                    );
                }
            }
            if c1 >= fx {
                let x_left = body_x + cols.pos(c1) - frozen_w - snap.scroll.x;
                let x_right = body_x + cols.pos(c2) + cols.size(c2) - frozen_w - snap.scroll.x;
                let body_w = snap.rect.right() - body_x;
                assert!(
                    x_left >= body_x - 0.5,
                    "[{label}] sel=({r1},{c1})..=({r2},{c2}) left {x_left:.1} is occluded by frozen cols ending at body_x={body_x:.1} (scroll.x={:.1}, frozen_w={frozen_w:.1})",
                    snap.scroll.x
                );
                assert!(
                    x_left < snap.rect.right(),
                    "[{label}] sel left {x_left:.1} fell past viewport right {:.1}",
                    snap.rect.right()
                );
                if x_right - x_left <= body_w + 0.5 {
                    assert!(
                        x_right <= snap.rect.right() + 0.5,
                        "[{label}] sel right {x_right:.1} clipped past viewport right {:.1}",
                        snap.rect.right()
                    );
                }
            }
        };

        // Configure Sheet1 with large frozen header rows (8 rows * 35px = 280px)
        // and wide frozen columns (4 cols * 115px = 460px) on a 960x640 viewport.
        {
            let sh = app.wb.sheet_mut(0);
            sh.freeze = Some((8, 4));
            sh.rows.set_default(22.0);
            sh.cols.set_default(80.0);
            for r in 0..8 {
                sh.rows.set(r, 35.0);
            }
            for c in 0..4 {
                sh.cols.set(c, 115.0);
            }
            // Hits:
            // (2, 1): inside frozen corner
            // (2, 14): frozen row + body col
            // (9, 5): right next to freeze seam (classic wrap-around / blind-spot victim)
            // (11, 6): inside the [scroll, scroll + frozen) blind spot when scrolled moderately
            // (35, 10)..=(48, 15): oversized merged cell larger than remaining body pane
            // (80, 24): far down-right body hit
            sh.set(2, 1, text("NEEDLE_CORNER"));
            sh.set(2, 14, text("NEEDLE_TOP_BODY"));
            sh.set(9, 5, text("NEEDLE_NEAR_SEAM"));
            sh.set(11, 6, text("NEEDLE_BLIND_SPOT"));
            sh.merges.push((35, 10, 48, 15));
            sh.set(35, 10, text("NEEDLE_BIG_MERGE"));
            sh.set(80, 24, text("NEEDLE_FAR"));
        }
        // Sheet2 with even taller frozen rows (12 * 30px = 360px) for cross-sheet find check
        app.wb.sheets.push(sheetcore::Sheet::new("Frozen2"));
        {
            let sh2 = app.wb.sheet_mut(1);
            sh2.freeze = Some((12, 3));
            sh2.rows.set_default(22.0);
            sh2.cols.set_default(85.0);
            for r in 0..12 {
                sh2.rows.set(r, 30.0);
            }
            for c in 0..3 {
                sh2.cols.set(c, 130.0);
            }
            sh2.set(13, 4, text("CROSS_NEEDLE"));
        }

        let mut step = 0usize;
        render_grid(&mut app, step);

        // --- Scenario A: Forward, wrap-around, backward, blind-spot & oversized merge ---
        app.find.find = "NEEDLE".into();
        app.find.scope = 0; // active sheet
        app.sel = (0, 0);
        app.sel_end = (0, 0);

        // Walk all 6 hits forward, then wrap back around to (2, 1) -> (2, 14) -> (9, 5)!
        let expected_order = [
            (2, 1),
            (2, 14),
            (9, 5),
            (11, 6),
            (35, 10),
            (80, 24),
            (2, 1),
            (2, 14),
            (9, 5),
        ];
        for (idx, &(er, ec)) in expected_order.iter().enumerate() {
            let before_scroll = app.doc.view.scroll;
            app.find_next(false);
            assert_eq!(app.sel, (er, ec), "forward step {idx} mismatch");
            if (er, ec) == (2, 1) {
                // Fully inside frozen corner: must not jump body scroll
                assert_eq!(
                    app.doc.view.scroll, before_scroll,
                    "frozen corner hit must not disturb body scroll"
                );
            } else if (er, ec) == (2, 14) {
                // Row frozen, col in body: vertical scroll must remain unchanged
                assert_eq!(
                    app.doc.view.scroll.y, before_scroll.y,
                    "frozen-row body-col hit must not disturb vertical scroll"
                );
            }
            assert_sel_unobstructed(&mut app, &mut step, &format!("forward[{idx}]"));
        }

        // Explicitly park scroll so (11, 6) sits deep inside the old [scroll, scroll + frozen) blind spot
        app.doc.view.scroll = egui::vec2(260.0, 180.0);
        app.sel = (80, 24);
        app.sel_end = (80, 24);
        step += 1;
        render_grid(&mut app, step);
        app.jump_to_find_hit(Hit { sheet: 0, row: 11, col: 6 }, Some((3, 6)));
        assert_eq!(app.sel, (11, 6));
        assert_sel_unobstructed(&mut app, &mut step, "blind-spot jump_to_find_hit");

        // Backward find from far cell directly onto oversized merge & near-seam cell
        app.sel = (80, 24);
        app.sel_end = (80, 24);
        app.ensure_visible();
        step += 1;
        render_grid(&mut app, step);
        app.find_next(true); // -> (35, 10) big merge
        assert_eq!(app.sel, (35, 10));
        assert_sel_unobstructed(&mut app, &mut step, "backward big merge");
        app.find_next(true); // -> (11, 6)
        assert_eq!(app.sel, (11, 6));
        assert_sel_unobstructed(&mut app, &mut step, "backward blind spot");
        app.find_next(true); // -> (9, 5)
        assert_eq!(app.sel, (9, 5));
        assert_sel_unobstructed(&mut app, &mut step, "backward near seam");

        // --- Scenario B: 150% zoom makes frozen panes even larger (~420px tall, ~690px wide) ---
        app.set_zoom(1.5);
        app.doc.view.scroll = egui::vec2(900.0, 900.0);
        step += 1;
        render_grid(&mut app, step);
        app.jump_to_find_hit(Hit { sheet: 0, row: 9, col: 5 }, None);
        assert_sel_unobstructed(&mut app, &mut step, "zoom 150% jump near seam");
        app.jump_to_find_hit(Hit { sheet: 0, row: 80, col: 24 }, None);
        assert_sel_unobstructed(&mut app, &mut step, "zoom 150% jump far");

        // --- Scenario C: Cross-sheet find into Sheet2 whose saved scroll puts (13, 4) under freeze ---
        app.set_zoom(1.0);
        // Pre-seed Sheet2 with a scrolled view so (13, 4) starts behind Sheet2's 360x390 frozen pane
        assert!(app.switch_sheet_view(1));
        app.doc.view.scroll = egui::vec2(250.0, 250.0);
        assert!(app.switch_sheet_view(0));
        app.find.find = "CROSS_NEEDLE".into();
        app.find.scope = 1; // entire workbook
        app.find_next(false);
        assert_eq!(app.sheet_idx, 1);
        assert_eq!(app.sel, (13, 4));
        assert_sel_unobstructed(&mut app, &mut step, "cross-sheet large frozen hit");
    }

    #[test]
    fn spill_and_multi_sheet_large_replace_precompresses_off_thread_and_roundtrips_undo() {
        let _env = crate::test_env::TestEnv::new("precompress-spill-and-multisheet");

        // Scenario A: Single-sheet replacement > COW_BATCH_THRESHOLD with dynamic array spills
        // must still precompress off-thread into CowBatch (preserving spill_styles).
        {
            let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
            app.wb.sheets[0].set_with_dynamic_declaration(
                0,
                0,
                Cell {
                    formula: Some("=SEQUENCE(3)".into()),
                    ..Cell::default()
                },
                true,
            );
            let extra = sheetcore::undo::COW_BATCH_THRESHOLD as u32 + 2;
            for r in 0..extra {
                app.wb.sheets[0].set(r, 1, Cell { value: Value::Number(2.0), formula: None });
            }
            sheetcore::formula::recalc_all_force(&mut app.wb);
            assert!(!app.wb.sheet(0).spilled.is_empty());

            let opts = SearchOpts::default();
            let hits = CompiledSearch::new(&app.wb, Some(0), &[], "2", &opts)
                .all_hits(&app.wb, SearchOrder::RowMajor);
            assert!(hits.len() > sheetcore::undo::COW_BATCH_THRESHOLD);
            let before = Arc::new(app.wb.clone());
            let plan = ReplacementPlan::build(
                &app.wb,
                Arc::clone(&before),
                &hits,
                "2",
                &opts,
                "77",
                false,
                &AtomicBool::new(false),
            )
            .expect("plan built");
            assert!(
                plan.history.as_ref().is_some_and(|h| h.has_precompressed()),
                "single-sheet spill replacement > COW_BATCH_THRESHOLD must precompress off-thread"
            );

            app.doc.calc.manual_calc = true;
            app.wb.calc_manual = true;
            app.find.find = "2".into();
            app.find.replace = "77".into();
            app.replace_all();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while app.find_jobs.find_scan.is_some() {
                app.poll_find_scan();
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(77.0));
            assert_eq!(app.wb.sheet(0).value(extra - 1, 1), Value::Number(77.0));
            assert!(app.apply_undo(false));
            sheetcore::formula::recalc_all_force(&mut app.wb);
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(2.0));
            assert!(app.wb.sheet(0).authored_input(1, 0).is_none());
            assert_eq!(app.wb.sheet(0).value(2, 0), Value::Number(3.0));
            assert_eq!(app.wb.sheet(0).value(extra - 1, 1), Value::Number(2.0));
            assert!(app.apply_undo(true));
            sheetcore::formula::recalc_all_force(&mut app.wb);
            assert_eq!(app.wb.sheet(0).value(1, 0), Value::Number(77.0));
            assert_eq!(app.wb.sheet(0).value(extra - 1, 1), Value::Number(77.0));
        }

        // Scenario B: Multi-sheet replacement > COW_BATCH_THRESHOLD (Sheet 0 + Sheet 1,
        // with dynamic spill + rich text + late concurrent edit conflict) precompresses off-thread
        // into unified multi-sheet CowBatchAction and roundtrips undo/redo across both sheets atomically.
        for inject_conflict in [false, true] {
            let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
            app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
            app.wb.sheets[0].set_with_dynamic_declaration(
                0,
                2,
                Cell {
                    formula: Some("=SEQUENCE(3)".into()),
                    ..Cell::default()
                },
                true,
            );
            let s0_rows = 10_000u32;
            let s1_rows = 8_000u32;
            for r in 0..s0_rows {
                app.wb.sheets[0].set(r, 0, text("old_tok"));
            }
            app.wb.sheets[0].rich.insert(
                (3, 0),
                vec![sheetcore::richtext::RichRun {
                    bold: true,
                    ..sheetcore::richtext::RichRun::plain("old_tok")
                }],
            );
            for r in 0..s1_rows {
                app.wb.sheets[1].set(r, 0, text("old_tok"));
            }
            sheetcore::formula::recalc_all_force(&mut app.wb);

            if !inject_conflict {
                let opts = SearchOpts::default();
                let hits = CompiledSearch::new(&app.wb, None, &[], "old_tok", &opts)
                    .all_hits(&app.wb, SearchOrder::RowMajor);
                assert_eq!(hits.len(), (s0_rows + s1_rows) as usize);
                let plan = ReplacementPlan::build(
                    &app.wb,
                    Arc::new(app.wb.clone()),
                    &hits,
                    "old_tok",
                    &opts,
                    "new_tok",
                    false,
                    &AtomicBool::new(false),
                )
                .expect("multi-sheet plan built");
                assert!(
                    plan.history.as_ref().is_some_and(|h| h.has_precompressed()),
                    "multi-sheet replacement > COW_BATCH_THRESHOLD must precompress off-thread"
                );
            }

            app.find.scope = 1; // whole workbook
            app.find.find = "old_tok".into();
            app.find.replace = "new_tok".into();
            app.replace_all();
            wait_for_index(&mut app);
            app.poll_find_scan();
            assert!(app.find_jobs.find_scan.as_ref().unwrap().is_worker_started());
            if inject_conflict {
                app.wb.sheets[1].set(5, 0, text("late_edit"));
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while app.find_jobs.find_scan.is_some() {
                app.poll_find_scan();
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            assert_eq!(app.undo.depth(), (1, 0));
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("new_tok".into()));
            assert_eq!(app.wb.sheet(0).value(s0_rows - 1, 0), Value::Text("new_tok".into()));
            assert!(app.wb.sheet(0).rich.get(&(3, 0)).is_none());
            assert_eq!(app.wb.sheet(1).value(0, 0), Value::Text("new_tok".into()));
            assert_eq!(app.wb.sheet(1).value(s1_rows - 1, 0), Value::Text("new_tok".into()));
            if inject_conflict {
                assert_eq!(app.wb.sheet(1).value(5, 0), Value::Text("late_edit".into()));
            } else {
                assert_eq!(app.wb.sheet(1).value(5, 0), Value::Text("new_tok".into()));
            }

            // Undo must restore both sheets + rich runs while preserving late concurrent edit.
            assert!(app.apply_undo(false), "{}", app.status);
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("old_tok".into()));
            assert_eq!(app.wb.sheet(0).value(s0_rows - 1, 0), Value::Text("old_tok".into()));
            assert!(app.wb.sheet(0).rich.contains_key(&(3, 0)));
            assert_eq!(app.wb.sheet(1).value(0, 0), Value::Text("old_tok".into()));
            assert_eq!(app.wb.sheet(1).value(s1_rows - 1, 0), Value::Text("old_tok".into()));
            if inject_conflict {
                assert_eq!(app.wb.sheet(1).value(5, 0), Value::Text("late_edit".into()));
            }

            // Redo must re-apply across both sheets.
            assert!(app.apply_undo(true), "{}", app.status);
            assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("new_tok".into()));
            assert_eq!(app.wb.sheet(0).value(s0_rows - 1, 0), Value::Text("new_tok".into()));
            assert!(app.wb.sheet(0).rich.get(&(3, 0)).is_none());
            assert_eq!(app.wb.sheet(1).value(0, 0), Value::Text("new_tok".into()));
            assert_eq!(app.wb.sheet(1).value(s1_rows - 1, 0), Value::Text("new_tok".into()));
            if inject_conflict {
                assert_eq!(app.wb.sheet(1).value(5, 0), Value::Text("late_edit".into()));
            }
        }
    }

    #[test]
    fn select_all_find_hits_truncates_over_2000_with_exact_sheet_and_other_counts() {
        let _env = crate::test_env::TestEnv::new("select-all-hits-trunc");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        app.wb.sheets.push(sheetcore::Sheet::new("Sheet3"));
        for r in 0..1_250u32 {
            app.wb.sheets[0].set(r, 0, text("HIT_VAL"));
            app.wb.sheets[0].set(r, 2, text("HIT_VAL"));
        }
        for r in 0..123u32 {
            app.wb.sheets[1].set(r, 1, text("HIT_VAL"));
        }

        for order_column in [false, true] {
            app.sheet_idx = 0;
            app.find.scope = 1; // whole workbook
            app.find.order_column = order_column;
            app.find.find = "HIT_VAL".into();
            app.ensure_navigation(true);
            wait_for_index(&mut app);

            let selected = app.select_all_find_hits();
            assert_eq!(selected, 2_000);
            assert_eq!(app.doc.view.extra_sel.len(), 1_999);
            assert!(
                app.status.contains("本表共 2500 处，上限 2000；另有 123 处位于其他工作表"),
                "order_column={order_column}, status={}",
                app.status
            );
            if order_column {
                // ColumnMajor: all 1,250 hits in col 0 first, then first 750 hits in col 2.
                assert_eq!(app.sel, (0, 0));
                assert_eq!(app.doc.view.extra_sel[1_248], (1_249, 0, 1_249, 0));
                assert_eq!(app.doc.view.extra_sel[1_249], (0, 2, 0, 2));
                assert_eq!(app.doc.view.extra_sel[1_998], (749, 2, 749, 2));
            } else {
                // RowMajor: rows 0..1000 alternating col 0 and col 2.
                assert_eq!(app.sel, (0, 0));
                assert_eq!(app.doc.view.extra_sel[0], (0, 2, 0, 2));
                assert_eq!(app.doc.view.extra_sel[1_998], (999, 2, 999, 2));
            }
        }

        // Starting on Sheet3 (0 hits) switches to Sheet1 and selects 2,000 hits accurately.
        app.sheet_idx = 2;
        app.find.order_column = false;
        assert_eq!(app.select_all_find_hits(), 2_000);
        assert_eq!(app.sheet_idx, 0);
        assert!(app.status.contains("本表共 2500 处"));
        assert!(app.status.contains("另有 123 处位于其他工作表"));
    }

    #[test]
    fn step_find_result_list_binary_search_row_and_column_major() {
        let _env = crate::test_env::TestEnv::new("step-result-list-bsearch");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        for r in 0..500u32 {
            app.wb.sheets[0].set(r, 0, text("STEP_HIT"));
            app.wb.sheets[0].set(r, 1, text("STEP_HIT"));
        }

        for order_column in [false, true] {
            app.find.scope = 0;
            app.find.order_column = order_column;
            app.find.find = "STEP_HIT".into();
            app.ensure_navigation(true);
            wait_for_index(&mut app);
            let hits = app.current_find_hits().expect("hits ready");
            assert_eq!(hits.len(), 1_000);

            // Non-hit cursor: forward lands on index 0, backward lands on last index.
            app.sel = (999, 9);
            app.step_find_result_list(&hits, false);
            assert_eq!(app.sel, (hits[0].row, hits[0].col));
            assert_eq!(app.find.scroll_to_hit, Some(hits[0]));
            assert!(app.status.contains("第 1/1000 处"), "{}", app.status);

            // Backward from index 0 wraps to last index (999).
            app.step_find_result_list(&hits, true);
            assert_eq!(app.sel, (hits[999].row, hits[999].col));
            assert!(app.status.contains("第 1000/1000 处"), "{}", app.status);

            // Forward from last index wraps back to index 0.
            app.step_find_result_list(&hits, false);
            assert_eq!(app.sel, (hits[0].row, hits[0].col));
            assert!(app.status.contains("第 1/1000 处"), "{}", app.status);

            // Middle hit step forward & backward matches exact SearchOrder adjacency.
            let mid = 500usize;
            app.sel = (hits[mid].row, hits[mid].col);
            app.step_find_result_list(&hits, false);
            assert_eq!(app.sel, (hits[mid + 1].row, hits[mid + 1].col));
            assert!(app.status.contains("第 502/1000 处"), "{}", app.status);
            app.step_find_result_list(&hits, true);
            assert_eq!(app.sel, (hits[mid].row, hits[mid].col));
            assert!(app.status.contains("第 501/1000 处"), "{}", app.status);
            app.step_find_result_list(&hits, true);
            assert_eq!(app.sel, (hits[mid - 1].row, hits[mid - 1].col));
            assert!(app.status.contains("第 500/1000 处"), "{}", app.status);
        }
    }
}

#[cfg(test)]
mod m5p2b_calc;
