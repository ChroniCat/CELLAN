//! 「查找录入」引擎：按关键列在数据源表里找到对应行，把选中的列填进录入表。
//!
//! 这里只算出要写哪些格，不改工作簿。[`plan_lookup`] 可放到后台线程，
//! 写入、撤销和协作由调用方走统一事务。
//!
//! 匹配规则：
//! - 去掉首尾空白，不分大小写；
//! - 文本型编号与数值型编号互认（文本 `1001` = 数字 1001），但 `001` 不等于 1；
//! - 数值达到 16 位时末尾已经失真，只和数值比，不和文本比；
//! - 关键列有空白或错误值的行不参与。
use crate::model::{Sheet, Value, Workbook};
use crate::other_book::Snapshot;
use crate::sheet_split::{SplitColumn, SplitLayout, detect_footer};
use crate::sort_filter::FxHashMap;
use crate::style::{StyleTable, format_cell_display};
use anyhow::{Result, bail, ensure};
use std::collections::HashSet;

/// 同时用来匹配的列数上限。
pub const MAX_KEYS: usize = 3;
/// 一次最多填写的单元格数。
pub const MAX_WRITES: usize = 2_000_000;
/// 结果里列出的示例个数。
pub(crate) const SAMPLES: usize = 5;
/// 每处理这么多行看一次是否已取消。
pub(crate) const CHECK_ROWS: usize = 4096;

/// 数据源里同一关键字有多行，且要录入的内容不一致时怎么办。内容一致时直接录入。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Duplicates {
    /// 不填，留给用户核对
    #[default]
    Skip,
    First,
    Last,
}

/// 要录入的一列。`target` 为 `None` 时在录入表右侧新增一列。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LookupColumn {
    pub source: u32,
    pub target: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LookupRequest {
    pub target: SplitLayout,
    pub source: SplitLayout,
    /// (录入表的列, 数据源表的列)，全部相等才算匹配
    pub keys: Vec<(u32, u32)>,
    pub columns: Vec<LookupColumn>,
    pub duplicates: Duplicates,
    /// 覆盖已有的内容；公式始终保留
    pub overwrite: bool,
}

/// 要写的一格。
#[derive(Clone, Debug, PartialEq)]
pub struct LookupWrite {
    pub row: u32,
    pub col: u32,
    /// `None` 表示只补外观，不写内容
    pub value: Option<Value>,
    /// (外观取自, 数字格式取自)；`None` 表示不改格式
    pub style: Option<(u16, u16)>,
}

#[derive(Clone, Debug, Default)]
pub struct LookupPlan {
    pub writes: Vec<LookupWrite>,
    /// 新增列的 (列, 宽度)
    pub new_columns: Vec<(u32, f32)>,
    /// 参与匹配的行数
    pub rows: usize,
    pub matched: usize,
    pub unmatched: usize,
    pub unmatched_samples: Vec<String>,
    /// 数据源里有多行且内容不一致、因此没有填写的行数
    pub conflicts: usize,
    pub conflict_samples: Vec<String>,
    /// 筛选隐藏、没有处理的行数
    pub hidden: usize,
    /// 要填写的数据格数，不含新增的表头
    pub filled: usize,
    /// 其中会改掉已有内容的格数
    pub replaced: usize,
    /// 已有不同内容、按设置保留的格数
    pub kept: usize,
    /// 目标是公式或数组结果、因此保留的格数
    pub kept_formulas: usize,
    /// 数据源对应格为空的格数
    pub blank_source: usize,
    /// 数据源对应格是错误值的格数
    pub error_source: usize,
    /// `writes` 里数字格式所在的样式表
    pub styles: StyleTable,
}

/// 比较列名时忽略空白和大小写。
pub fn title_key(title: &str) -> String {
    title.chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect()
}

/// 录入表里与 `title` 同名的列。
pub fn same_title(columns: &[SplitColumn], title: &str) -> Option<u32> {
    let wanted = title_key(title);
    (!wanted.is_empty())
        .then(|| columns.iter().find(|c| title_key(&c.title) == wanted).map(|c| c.col))
        .flatten()
}

/// 编号类的列最可靠，其次是姓名、名称。
fn key_rank(title: &str) -> u8 {
    const IDS: [&str; 11] =
        ["身份证", "工号", "编号", "编码", "代码", "学号", "账号", "帐号", "卡号", "单号", "条码"];
    let t = title_key(title);
    if IDS.iter().any(|w| t.contains(w)) || t == "sku" || t.ends_with("id") || t.ends_with("code") {
        0
    } else if t.contains("姓名") || t.contains("名称") || t.ends_with("name") {
        1
    } else {
        2
    }
}

/// 两张表里最适合用来匹配的同名列。
pub fn suggest_key(target: &[SplitColumn], source: &[SplitColumn]) -> Option<(u32, u32)> {
    target
        .iter()
        .filter_map(|t| Some((key_rank(&t.title), t.col, same_title(source, &t.title)?)))
        .min()
        .map(|(_, t, s)| (t, s))
}

/// 合并区域里的格子都按左上角算。
pub(crate) fn anchor(sh: &Sheet, row: u32, col: u32) -> (u32, u32) {
    if sh.merges.is_empty() {
        return (row, col);
    }
    sh.merges.at(row, col).map_or((row, col), |m| (m.0, m.1))
}

pub(crate) fn cell_value(sh: &Sheet, row: u32, col: u32) -> Value {
    let (r, c) = anchor(sh, row, col);
    sh.value(r, c)
}

pub(crate) fn is_blank(value: &Value) -> bool {
    match value {
        Value::Empty => true,
        Value::Text(t) => t.trim().is_empty(),
        _ => false,
    }
}

fn push_key(out: &mut String, value: &Value) -> bool {
    use std::fmt::Write;
    match value {
        Value::Text(t) => {
            let t = t.trim();
            if t.is_empty() {
                return false;
            }
            out.push('T');
            out.extend(t.chars().flat_map(char::to_lowercase));
        }
        Value::Number(n) if *n == 0.0 => out.push_str("T0"),
        Value::Number(n) if n.abs() < 1e15 => {
            let _ = write!(out, "T{n}");
        }
        Value::Number(n) => {
            let _ = write!(out, "N{:x}", n.to_bits());
        }
        Value::Bool(b) => out.push_str(if *b { "B1" } else { "B0" }),
        Value::Empty | Value::Error(_) => return false,
    }
    out.push('\u{1}');
    true
}

pub(crate) fn row_key(sh: &Sheet, row: u32, cols: impl Iterator<Item = u32>) -> Option<String> {
    let mut key = String::new();
    for col in cols {
        if !push_key(&mut key, &cell_value(sh, row, col)) {
            return None;
        }
    }
    Some(key)
}

/// 数据行，不含表头和末尾的合计、落款。
pub(crate) fn data_rows(sh: &Sheet, layout: &SplitLayout) -> std::ops::Range<u32> {
    let end = detect_footer(sh, layout).map_or(layout.rows.1.saturating_add(1), |f| f.0);
    let first = layout.first_data_row();
    first..end.max(first)
}

enum Found {
    Missing,
    Row(u32),
    Conflict,
}

fn resolve(source: &Sheet, rows: &[u32], req: &LookupRequest) -> Found {
    let (Some(&first), Some(&last)) = (rows.first(), rows.last()) else { return Found::Missing };
    match req.duplicates {
        Duplicates::First => Found::Row(first),
        Duplicates::Last => Found::Row(last),
        Duplicates::Skip => {
            let same = req.columns.iter().all(|c| {
                let value = cell_value(source, first, c.source);
                rows[1..].iter().all(|&r| cell_value(source, r, c.source) == value)
            });
            if same { Found::Row(first) } else { Found::Conflict }
        }
    }
}

/// 对照最终会写入的格数。值与格式一起写只算一格，单独补样式和标题也算。
fn push_write(writes: &mut Vec<LookupWrite>, write: LookupWrite) -> Result<()> {
    let limit = MAX_WRITES;
    #[cfg(test)]
    let limit = crate::capacity::expansion_cost::limit("lookup.writes", limit);
    ensure!(
        crate::capacity::checked_total(writes.len(), 1, 1, limit).is_some(),
        "一次最多填写 {MAX_WRITES} 格（含标题和格式），请减少录入的列"
    );
    #[cfg(test)]
    crate::capacity::expansion_cost::add("lookup.writes", 1);
    writes.push(write);
    Ok(())
}

fn check_request(req: &LookupRequest) -> Result<()> {
    ensure!(!req.keys.is_empty(), "请选择用来匹配的列");
    ensure!(req.keys.len() <= MAX_KEYS, "最多同时用 {MAX_KEYS} 列匹配");
    ensure!(!req.columns.is_empty(), "请勾选要录入的列");
    let mut used = HashSet::new();
    for col in req.columns.iter().filter_map(|c| c.target) {
        ensure!(
            req.keys.iter().all(|k| k.0 != col),
            "{} 列正用来匹配，不能同时作为填写位置",
            crate::model::col_label(col)
        );
        ensure!(
            used.insert(col),
            "有两列都要填到 {} 列，请改成不同的位置",
            crate::model::col_label(col)
        );
    }
    Ok(())
}

/// 算出要写的格子。`cancelled` 返回真时尽快停下。
pub fn plan_lookup(
    book: &Workbook,
    target: usize,
    source: usize,
    req: &LookupRequest,
    cancelled: &dyn Fn() -> bool,
) -> Result<LookupPlan> {
    check_request(req)?;
    ensure!(target != source, "录入表和数据源表不能是同一张表");
    let (Some(dst), Some(src)) = (book.sheets.get(target), book.sheets.get(source)) else {
        bail!("所选工作表已被删除");
    };
    let mut plan = LookupPlan::default();

    // 只登记录入表里出现过的关键字，数据源再大也不会全部留在内存里。
    let mut wanted: FxHashMap<String, u32> = Default::default();
    let mut hits: Vec<Vec<u32>> = Vec::new();
    let mut rows: Vec<(u32, u32)> = Vec::new();
    for (i, row) in data_rows(dst, &req.target).enumerate() {
        ensure!(i % CHECK_ROWS != 0 || !cancelled(), "已取消查找");
        let Some(key) = row_key(dst, row, req.keys.iter().map(|k| k.0)) else { continue };
        if dst.hidden_rows.contains(&row) {
            plan.hidden += 1;
            continue;
        }
        let next = hits.len() as u32;
        let id = *wanted.entry(key).or_insert(next);
        if id == next {
            hits.push(Vec::new());
        }
        rows.push((row, id));
    }
    plan.rows = rows.len();
    for (i, row) in data_rows(src, &req.source).enumerate() {
        ensure!(i % CHECK_ROWS != 0 || !cancelled(), "已取消查找");
        if let Some(id) = row_key(src, row, req.keys.iter().map(|k| k.1))
            .and_then(|key| wanted.get(&key))
        {
            hits[*id as usize].push(row);
        }
    }
    let mut found = Vec::with_capacity(hits.len());
    for (i, rows) in hits.iter().enumerate() {
        ensure!(i % CHECK_ROWS != 0 || !cancelled(), "已取消查找");
        found.push(resolve(src, rows, req));
    }

    // 新增列放在录入表所有内容的右边，不会压到旁边的数据（同时计入覆盖表行的合并区域右边界）。
    let table_r1 = req.target.header.map_or(req.target.rows.0, |h| h.min(req.target.rows.0));
    let table_r2 = req.target.header.map_or(req.target.rows.1, |h| h.max(req.target.rows.1));
    let merge_right = dst
        .merges
        .iter()
        .filter(|&&(mr1, _, mr2, _)| mr1 <= table_r2 && mr2 >= table_r1)
        .map(|&(_, _, _, mc2)| mc2)
        .max();
    let used_right = dst
        .used_bounds()
        .map_or(0, |b| b.3)
        .max(req.target.cols.1)
        .max(merge_right.unwrap_or(0));
    let mut next_col = used_right + 1;
    let columns: Vec<(u32, u32, bool)> = req
        .columns
        .iter()
        .map(|c| {
            let col = c.target.unwrap_or_else(|| {
                next_col += 1;
                next_col - 1
            });
            (c.source, col, c.target.is_none())
        })
        .collect();
    ensure!(next_col <= crate::sync::MAX_COLS, "右侧没有足够的空列");
    let look = req.target.cols.1;
    for &(from, col, _) in columns.iter().filter(|c| c.2) {
        plan.new_columns.push((col, src.cols.size(from)));
    }

    let arrays: Vec<_> = columns.iter().map(|&(_, col, _)| array_rows(dst, col)).collect();
    let mut listed = HashSet::new();
    for (i, &(row, id)) in rows.iter().enumerate() {
        ensure!(i % CHECK_ROWS != 0 || !cancelled(), "已取消查找");
        let from_row = match found[id as usize] {
            Found::Row(r) => r,
            Found::Missing | Found::Conflict => {
                let conflict = matches!(found[id as usize], Found::Conflict);
                let (count, samples) = if conflict {
                    (&mut plan.conflicts, &mut plan.conflict_samples)
                } else {
                    (&mut plan.unmatched, &mut plan.unmatched_samples)
                };
                *count += 1;
                if samples.len() < SAMPLES && listed.insert(id) {
                    samples.push(caption(book, dst, row, req.keys.iter().map(|k| k.0)));
                }
                continue;
            }
        };
        plan.matched += 1;
        for (i, &(from, col, fresh)) in columns.iter().enumerate() {
            // A physical key may live in an output column if both share a
            // merged anchor. "Overwrite" never grants writes to the key.
            if !dst.merges.is_empty()
                && req
                    .keys
                    .iter()
                    .any(|&(key_col, _)| anchor(dst, row, key_col) == (row, col))
            {
                plan.kept += 1;
                continue;
            }
            let (sr, sc) = anchor(src, from_row, from);
            let value = src.value(sr, sc);
            if is_blank(&value) {
                plan.blank_source += 1;
                continue;
            }
            if matches!(value, Value::Error(_)) {
                plan.error_source += 1;
                continue;
            }
            let from_style = src.style_of(sr, sc);
            if fresh {
                if anchor(dst, row, col) != (row, col) {
                    continue;
                }
                let base = dst.style_of(row, look);
                plan.filled += 1;
                push_write(&mut plan.writes, LookupWrite {
                    row,
                    col,
                    value: Some(value),
                    style: Some((base, from_style)),
                })?;
            } else {
                // 合并区域只写左上角；该行不是左上角时，由左上角那一行负责。
                if anchor(dst, row, col) != (row, col) {
                    continue;
                }
                let state = dst.input_state(row, col);
                if state.is_spill_tail()
                    || state.input.as_ref().is_some_and(|c| c.formula.is_some())
                    || in_array(&arrays[i], row)
                {
                    plan.kept_formulas += 1;
                    continue;
                }
                let old = dst.value(row, col);
                if old == value {
                    continue;
                }
                if !is_blank(&old) {
                    if !req.overwrite {
                        plan.kept += 1;
                        continue;
                    }
                    plan.replaced += 1;
                }
                let base = dst.style_of(row, col);
                // 目标没设过数字格式时带上来源的，日期才不会显示成一串数字。
                let style = (matches!(value, Value::Number(_))
                    && is_general(&book.styles, base)
                    && !is_general(&book.styles, from_style))
                .then_some((base, from_style));
                plan.filled += 1;
                push_write(&mut plan.writes, LookupWrite { row, col, value: Some(value), style })?;
            }
        }
    }

    if plan.filled == 0 {
        // 一格数据都没有时不留下空的新列。
        plan.new_columns.clear();
        return Ok(plan);
    }
    if !plan.new_columns.is_empty() {
        extend_look(dst, req, &mut plan, cancelled)?;
    }
    if let Some(header) = req.target.header {
        let base = dst.style_of(header, look);
        for &(from, col, _) in columns.iter().filter(|c| c.2) {
            if anchor(dst, header, col) != (header, col) {
                continue;
            }
            let title = req.source.header.map_or_else(String::new, |h| {
                let (r, c) = anchor(src, h, from);
                format_cell_display(src, &book.styles, book.date_system, r, c)
            });
            if !title.trim().is_empty() {
                push_write(&mut plan.writes, LookupWrite {
                    row: header,
                    col,
                    value: Some(Value::text(title.trim())),
                    style: Some((base, base)),
                })?;
            }
        }
    }
    // 单元格按列存放，同一列连着写最快。在这里排好，提交时不占用界面。
    plan.writes.sort_unstable_by_key(|w| (w.col, w.row));
    Ok(plan)
}

/// 某一列上被数组公式占用的行段，按起始行排好。数组区域互不重叠。
fn array_rows(sh: &Sheet, col: u32) -> Vec<(u32, u32)> {
    let mut rows: Vec<_> = sh
        .arrays
        .iter()
        .filter(|(_, a)| (a.1..=a.3).contains(&col))
        .map(|(_, a)| (a.0, a.2))
        .collect();
    rows.sort_unstable();
    rows
}

fn in_array(rows: &[(u32, u32)], row: u32) -> bool {
    let after = rows.partition_point(|r| r.0 <= row);
    after > 0 && rows[after - 1].1 >= row
}

/// 在独立快照上匹配。数据源可以是另一个文件里的表。
pub fn plan_on_snapshot(
    snapshot: Snapshot,
    target: usize,
    source: usize,
    req: &LookupRequest,
    cancelled: &dyn Fn() -> bool,
) -> Result<LookupPlan> {
    let book = snapshot.settle()?;
    let mut plan = plan_lookup(&book, target, source, req, cancelled)?;
    plan.styles = book.styles.clone();
    Ok(plan)
}

/// 新增列里没填到的行也沿用左边一列的边框和底色，表格看起来才是完整的。
fn extend_look(
    dst: &Sheet,
    req: &LookupRequest,
    plan: &mut LookupPlan,
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    let written: HashSet<(u32, u32)> = plan.writes.iter().map(|w| (w.row, w.col)).collect();
    for (i, row) in (req.target.first_data_row()..=req.target.rows.1).enumerate() {
        ensure!(i % CHECK_ROWS != 0 || !cancelled(), "已取消查找");
        let base = dst.style_of(row, req.target.cols.1);
        if base == 0 || dst.hidden_rows.contains(&row) {
            continue;
        }
        for &(col, _) in &plan.new_columns {
            if !written.contains(&(row, col)) && anchor(dst, row, col) == (row, col) {
                push_write(&mut plan.writes, LookupWrite { row, col, value: None, style: Some((base, base)) })?;
            }
        }
    }
    Ok(())
}

fn is_general(styles: &StyleTable, id: u16) -> bool {
    let f = &styles.get(id).format;
    f.is_empty() || f.eq_ignore_ascii_case("General")
}

/// 一行在匹配列上显示的内容，用来告诉用户是哪一条。
pub(crate) fn caption(
    book: &Workbook,
    sh: &Sheet,
    row: u32,
    cols: impl Iterator<Item = u32>,
) -> String {
    let parts: Vec<_> = cols
        .map(|col| {
            let (r, c) = anchor(sh, row, col);
            format_cell_display(sh, &book.styles, book.date_system, r, c).trim().to_owned()
        })
        .collect();
    parts.join(" / ")
}

/// 外观取自 `base`、数字格式取自 `from` 的样式编号。
pub fn merged_style(
    styles: &mut StyleTable,
    base: u16,
    source: &StyleTable,
    from: u16,
) -> Result<u16> {
    ensure!(
        usize::from(base) < styles.len() && usize::from(from) < source.len(),
        "无法识别单元格格式，没有写入"
    );
    let format = source.get(from).format.clone();
    if styles.get(base).format == format || (is_general(styles, base) && is_general(source, from)) {
        return Ok(base);
    }
    let mut style = styles.get(base).clone();
    style.format = format;
    styles
        .try_intern_derived(base, style)
        .ok_or_else(|| anyhow::anyhow!("工作簿样式数量已达上限，没有写入"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Cell;
    use crate::sheet_split::{columns, detect_layout};

    fn cell(text: &str) -> Cell {
        let value = match text.strip_prefix('\'') {
            Some(t) => Value::text(t),
            None => text.parse::<f64>().map_or_else(|_| Value::text(text), Value::Number),
        };
        Cell { value, formula: None }
    }

    fn sheet(name: &str, top: u32, rows: &[&[&str]]) -> Sheet {
        let mut sh = Sheet::new(name);
        for (r, row) in rows.iter().enumerate() {
            for (c, text) in row.iter().enumerate().filter(|(_, t)| !t.is_empty()) {
                sh.set(top + r as u32, c as u32, cell(text));
            }
        }
        sh
    }

    fn book(target: Sheet, source: Sheet) -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets = vec![target, source];
        wb
    }

    fn request(wb: &Workbook, keys: &[(u32, u32)], cols: &[(u32, Option<u32>)]) -> LookupRequest {
        LookupRequest {
            target: detect_layout(&wb.sheets[0], (0, 0)).unwrap(),
            source: detect_layout(&wb.sheets[1], (0, 0)).unwrap(),
            keys: keys.to_vec(),
            columns: cols.iter().map(|&(source, target)| LookupColumn { source, target }).collect(),
            duplicates: Duplicates::Skip,
            overwrite: false,
        }
    }

    fn run(wb: &Workbook, req: &LookupRequest) -> LookupPlan {
        plan_lookup(wb, 0, 1, req, &|| false).unwrap()
    }

    fn at(plan: &LookupPlan, row: u32, col: u32) -> Option<Value> {
        plan.writes.iter().find(|w| (w.row, w.col) == (row, col)).and_then(|w| w.value.clone())
    }

    #[test]
    fn lookup_ids_match_across_text_and_numbers_without_false_hits() {
        let wb = book(
            sheet(
                "名单",
                0,
                &[
                    &["编号", "部门"],
                    &["'1001"],
                    &["1002"],
                    &["'001"],
                    &[" ab-7　"],
                    &["'6222021234567890123"],
                    &["6222021234567890000"],
                    &["1.5"],
                    &["0"],
                ],
            ),
            sheet(
                "档案",
                0,
                &[
                    &["编号", "部门"],
                    &["1001", "甲"],
                    &["'1002", "乙"],
                    &["1", "错"],
                    &["AB-7", "丙"],
                    &["6222021234567890000", "丁"],
                    &["'1.5", "戊"],
                    &["-0", "己"],
                ],
            ),
        );
        let plan = run(&wb, &request(&wb, &[(0, 0)], &[(1, Some(1))]));
        let got: Vec<_> = (1..=8).map(|r| at(&plan, r, 1).map(|v| v.display())).collect();
        let want = [Some("甲"), Some("乙"), None, Some("丙"), None, Some("丁"), Some("戊"), Some("己")];
        assert_eq!(got, want.map(|v| v.map(str::to_owned)));
        assert_eq!((plan.rows, plan.matched, plan.unmatched), (8, 6, 2));
        assert_eq!(plan.unmatched_samples, ["001", "6222021234567890123"]);
    }

    #[test]
    fn lookup_duplicates_fill_only_when_the_answer_is_unambiguous() {
        let wb = book(
            sheet("名单", 0, &[&["姓名", "电话"], &["张三"], &["李四"], &["王五"]]),
            sheet(
                "档案",
                0,
                &[
                    &["姓名", "电话", "部门"],
                    &["张三", "11", "甲"],
                    &["张三", "12", "乙"],
                    &["李四", "20", "甲"],
                    &["李四", "20", "乙"],
                ],
            ),
        );
        let mut req = request(&wb, &[(0, 0)], &[(1, Some(1))]);
        let plan = run(&wb, &req);
        assert_eq!(at(&plan, 1, 1), None);
        assert_eq!(at(&plan, 2, 1), Some(Value::Number(20.0)), "多行内容一致时可以放心填");
        assert_eq!((plan.conflicts, plan.unmatched, plan.matched), (1, 1, 1));
        assert_eq!(plan.conflict_samples, ["张三"]);
        assert_eq!(plan.unmatched_samples, ["王五"]);
        req.duplicates = Duplicates::First;
        assert_eq!(at(&run(&wb, &req), 1, 1), Some(Value::Number(11.0)));
        req.duplicates = Duplicates::Last;
        assert_eq!(at(&run(&wb, &req), 1, 1), Some(Value::Number(12.0)));
    }

    #[test]
    fn lookup_second_key_tells_same_names_apart() {
        let wb = book(
            sheet("名单", 0, &[&["姓名", "部门", "电话"], &["张三", "乙"], &["张三", "甲"], &["张三"]]),
            sheet("档案", 0, &[&["部门", "姓名", "电话"], &["甲", "张三", "11"], &["乙", "张三", "12"]]),
        );
        let plan = run(&wb, &request(&wb, &[(0, 1), (1, 0)], &[(2, Some(2))]));
        assert_eq!(at(&plan, 1, 2), Some(Value::Number(12.0)));
        assert_eq!(at(&plan, 2, 2), Some(Value::Number(11.0)));
        assert_eq!((plan.rows, plan.filled), (2, 2), "关键列没填全的行不参与");
    }

    #[test]
    fn lookup_keeps_existing_content_formulas_and_hidden_rows() {
        let mut target = sheet(
            "名单",
            0,
            &[&["编号", "数量"], &["1", "5"], &["2", "7"], &["3"], &["4"], &["5"], &["6"]],
        );
        target.set(3, 1, Cell { value: Value::Number(9.0), formula: Some("=4+5".into()) });
        target.hidden_rows.insert(4);
        let mut source = sheet(
            "档案",
            0,
            &[&["编号", "数量"], &["1", "5"], &["2", "8"], &["3", "3"], &["4", "4"], &["5"], &["6", "0"]],
        );
        source.set(6, 1, Cell { value: Value::Error(crate::formula::ErrKind::Na), formula: None });
        let wb = book(target, source);
        let mut req = request(&wb, &[(0, 0)], &[(1, Some(1))]);
        let plan = run(&wb, &req);
        assert!(plan.writes.is_empty());
        assert_eq!((plan.kept, plan.kept_formulas, plan.hidden), (1, 1, 1));
        assert_eq!((plan.blank_source, plan.error_source), (1, 1));
        req.overwrite = true;
        let plan = run(&wb, &req);
        assert_eq!((plan.filled, plan.replaced, plan.kept_formulas), (1, 1, 1));
        assert_eq!(at(&plan, 2, 1), Some(Value::Number(8.0)));
    }

    #[test]
    fn lookup_new_columns_carry_title_format_and_width_and_skip_the_footer() {
        let mut target = sheet(
            "名单",
            2,
            &[&["编号", "姓名"], &["1", "甲"], &["2", "乙"], &["合计", "2"], &["制表人：丁"]],
        );
        target.set(0, 5, cell("旁边的备注"));
        let mut source = sheet("档案", 0, &[&["编号", "入职日期"], &["2", "45000"], &["1", "45001"]]);
        let mut wb = book(Sheet::new("x"), Sheet::new("y"));
        let mut bold = wb.styles.get(0).clone();
        bold.bold = true;
        let bold = wb.styles.intern(bold);
        let mut date = wb.styles.get(0).clone();
        date.format = "yyyy-mm-dd".into();
        let date = wb.styles.intern(date);
        // 新列的外观取自录入表最右边的 F 列，合计行没有数据也要补上。
        target.set_style(3, 5, bold);
        target.set_style(5, 5, bold);
        source.set_style(1, 1, date);
        source.set_style(2, 1, date);
        source.cols.set_many(vec![(1, 133.0)]);
        wb.sheets = vec![target, source];
        // 备注在 F 列，识别出的录入表包含到 F 列，新列落在 G 列。
        let plan = run(&wb, &request(&wb, &[(0, 0)], &[(1, None)]));
        assert_eq!(plan.new_columns, [(6, 133.0)]);
        assert_eq!(at(&plan, 2, 6), Some(Value::text("入职日期")));
        assert_eq!(at(&plan, 3, 6), Some(Value::Number(45001.0)));
        assert_eq!(at(&plan, 4, 6), Some(Value::Number(45000.0)));
        assert_eq!((plan.rows, plan.filled, plan.writes.len()), (2, 2, 4));
        assert!(plan.writes.iter().any(|w| {
            (w.row, w.col, &w.value, w.style) == (5, 6, &None, Some((bold, bold)))
        }));

        let source = wb.styles.clone();
        let id = merged_style(&mut wb.styles, bold, &source, date).unwrap();
        let st = wb.styles.get(id);
        assert!(st.bold && st.format == "yyyy-mm-dd");
        assert_eq!(merged_style(&mut wb.styles, bold, &source, 0).unwrap(), bold);
    }

    #[test]
    fn lookup_merged_keys_cover_every_row_and_no_match_adds_nothing() {
        let mut target = sheet("名单", 0, &[&["部门", "姓名", "主管"], &["甲", "a"], &["", "b"], &["乙", "c"]]);
        target.merges.push((1, 0, 2, 0));
        let mut wb = book(target, sheet("档案", 0, &[&["部门", "主管"], &["甲", "赵"], &["丙", "钱"]]));
        let plan = run(&wb, &request(&wb, &[(0, 0)], &[(1, Some(2))]));
        assert_eq!(at(&plan, 1, 2), Some(Value::text("赵")));
        assert_eq!(at(&plan, 2, 2), Some(Value::text("赵")));
        assert_eq!(plan.unmatched, 1);
        wb.sheets[1] = sheet("档案", 0, &[&["部门", "主管"], &["丁", "赵"]]);
        let plan = run(&wb, &request(&wb, &[(0, 0)], &[(1, None)]));
        assert!(plan.writes.is_empty() && plan.new_columns.is_empty());
    }

    #[test]
    fn lookup_suggests_id_before_name_and_rejects_bad_requests() {
        let wb = book(
            sheet("名单", 0, &[&["部门", "姓 名", "工号", "电话"], &["甲", "a", "1"]]),
            sheet("档案", 0, &[&["姓名", "工号", "部门", "电话"], &["a", "1", "甲", "9"]]),
        );
        let cols = |i: usize| {
            let sh = &wb.sheets[i];
            columns(sh, &wb.styles, wb.date_system, &detect_layout(sh, (0, 0)).unwrap())
        };
        assert_eq!(suggest_key(&cols(0), &cols(1)), Some((2, 1)));
        assert_eq!(same_title(&cols(0), "姓名"), Some(1));
        assert_eq!(same_title(&cols(0), " "), None);
        for req in [
            request(&wb, &[], &[(3, Some(3))]),
            request(&wb, &[(2, 1)], &[]),
            request(&wb, &[(2, 1)], &[(3, Some(2))]),
            request(&wb, &[(2, 1)], &[(3, Some(3)), (0, Some(3))]),
        ] {
            assert!(plan_lookup(&wb, 0, 1, &req, &|| false).is_err(), "{req:?}");
        }
        let ok = request(&wb, &[(2, 1)], &[(3, Some(3))]);
        assert!(plan_lookup(&wb, 0, 0, &ok, &|| false).is_err());
        assert!(plan_lookup(&wb, 0, 1, &ok, &|| true).is_err(), "取消后不返回半截结果");
    }

    /// 重复关键字多时，工作量仍随行数线性增长。
    #[test]
    fn lookup_keeps_every_array_block_and_writes_column_by_column() {
        let mut target = sheet("名单", 0, &[&["编号", "甲", "乙"]]);
        let mut source = sheet("档案", 0, &[&["编号", "甲", "乙"]]);
        for r in 1..=60 {
            target.set(r, 0, cell(&r.to_string()));
            for c in 0..3 {
                source.set(61 - r, c, cell(&r.to_string()));
            }
        }
        // 甲列每 10 行有一段 3 行的数组，登记顺序故意打乱；乙列没有数组。
        for top in [41, 1, 21, 51, 11, 31] {
            target.arrays.push((crate::CellRef::new(top, 1), (top, 1, top + 2, 1)));
        }
        let wb = book(target, source);
        let plan = run(&wb, &request(&wb, &[(0, 0)], &[(1, Some(1)), (2, Some(2))]));
        for r in 1..=60 {
            let want = Some(Value::Number(f64::from(r)));
            let kept = r % 10 >= 1 && r % 10 <= 3;
            assert_eq!(at(&plan, r, 1), if kept { None } else { want.clone() }, "第 {r} 行");
            assert_eq!(at(&plan, r, 2), want, "第 {r} 行");
        }
        assert_eq!((plan.filled, plan.kept_formulas), (102, 18));
        assert!(plan.writes.is_sorted_by(|a, b| (a.col, a.row) < (b.col, b.row)));
    }

    #[test]
    fn lookup_heavy_duplicates_stay_linear() {
        let fill = |name: &str| {
            let mut sh = Sheet::new(name);
            sh.set(0, 0, cell("编号"));
            sh.set(0, 1, cell("值"));
            for r in 1..=60_000 {
                sh.set(r, 0, cell("7"));
                sh.set(r, 1, cell("1"));
            }
            sh
        };
        let mut target = fill("名单");
        for r in 1..=60_000 {
            target.set(r, 1, Cell::default());
        }
        let wb = book(target, fill("档案"));
        let start = std::time::Instant::now();
        let plan = run(&wb, &request(&wb, &[(0, 0)], &[(1, Some(1))]));
        assert_eq!(plan.filled, 60_000);
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
    }

    #[test]
    fn lookup_fresh_column_skips_overlapping_merges_and_never_writes_merge_slaves() {
        let mut target = sheet("名单", 0, &[&["编号", "姓名"], &["1", "甲"], &["2", "乙"]]);
        // Empty merge B1:E3 extends past used_bounds().3 (col 1) across table rows 0..=2.
        target.merges.push((0, 1, 2, 4));
        let source = sheet("档案", 0, &[&["编号", "部门"], &["1", "财务"], &["2", "研发"]]);
        let wb = book(target, source);

        let req = request(&wb, &[(0, 0)], &[(1, None)]);
        let plan = run(&wb, &req);
        assert_eq!(plan.new_columns.len(), 1);
        assert_eq!(
            plan.new_columns[0].0, 5,
            "fresh column must be placed past rightmost overlapping merge col 4"
        );
        assert_eq!(at(&plan, 0, 5), Some(Value::text("部门")));
        assert_eq!(at(&plan, 1, 5), Some(Value::text("财务")));
        assert_eq!(at(&plan, 2, 5), Some(Value::text("研发")));
        for w in &plan.writes {
            assert_eq!(
                anchor(&wb.sheets[0], w.row, w.col),
                (w.row, w.col),
                "lookup must never write into a merge slave cell ({}, {})",
                w.row,
                w.col
            );
        }
    }
}

#[cfg(test)]
mod full_lookup_cost_tests {
    use super::*;
    use crate::capacity::expansion_cost::observe;
    use crate::model::Cell;
    use crate::sheet_split::detect_layout;
    use crate::style::CellStyle;
    use crate::wps_data::text_cell;

    fn sample(styled: bool, key: f64) -> Workbook {
        let mut w = Workbook::new_blank();
        w.sheets = vec![Sheet::new("台账"), Sheet::new("导入")];
        let sid = w.styles.intern(CellStyle { bold: true, ..Default::default() });
        let dst = &mut w.sheets[0];
        dst.set(0, 0, text_cell("ID"));
        dst.set(0, 1, text_cell("备注"));
        for i in 1..=10 {
            dst.set(i, 0, Cell { value: Value::Number(i as f64), formula: None });
        }
        if styled {
            dst.row_styles.set_range(1, 10, sid);
        }
        let src = &mut w.sheets[1];
        src.set(0, 0, text_cell("ID"));
        src.set(1, 0, Cell { value: Value::Number(key), formula: None });
        for i in 1..=3 {
            src.set(0, i, text_cell(&format!("项{i}")));
            src.set(1, i, Cell { value: Value::Number(i as f64), formula: None });
        }
        w
    }

    fn look(w: &Workbook, limit: usize, expected: usize) -> bool {
        let req = LookupRequest {
            target: detect_layout(&w.sheets[0], (0, 0)).unwrap().with_header(Some(0)),
            source: detect_layout(&w.sheets[1], (0, 0)).unwrap().with_header(Some(0)),
            keys: vec![(0, 0)],
            columns: (1..=3).map(|source| LookupColumn { source, target: None }).collect(),
            duplicates: Default::default(),
            overwrite: false,
        };
        let (r, cost) = observe(Some(("lookup.writes", limit)), || plan_lookup(w, 0, 1, &req, &|| false));
        let n = cost.get("lookup.writes");
        eprintln!("limit={limit} expected={expected} writes={n} accepted={}", r.is_ok());
        assert_eq!(w.sheets[0].value(1, 2), Value::Empty);
        if let Ok(ref plan) = r {
            assert_eq!(plan.filled, if expected == 0 { 0 } else { 3 });
            assert_eq!(plan.writes.len(), expected);
            assert_eq!(n, expected);
            let keys: HashSet<_> = plan.writes.iter().map(|w| (w.row, w.col)).collect();
            assert_eq!(keys.len(), expected);
            assert_eq!(plan.writes.iter().filter(|w| w.row == 0).count(), if expected == 0 { 0 } else { 3 });
            if expected == 0 {
                assert!(plan.new_columns.is_empty());
            }
        } else {
            assert!(r.as_ref().err().unwrap().to_string().contains("最多填写"));
        }
        n <= limit && r.is_ok() == (expected <= limit)
    }

    #[test]
    fn fresh_columns_count_style_only_and_header_writes_before_each_append() {
        let plain = sample(false, 1.0);
        let mut styled = sample(true, 1.0);
        assert!(look(&sample(true, 55.0), 1, 0));
        assert!(look(&plain, 6, 6));
        assert!(look(&styled, 33, 33));
        let hard = [look(&plain, 2, 6), look(&plain, 5, 6), look(&styled, 8, 33), look(&styled, 32, 33)];
        styled.sheets[0].hidden_rows.insert(9);
        assert!(look(&styled, 30, 30));
        assert_eq!(hard, [true; 4]);
    }
}
