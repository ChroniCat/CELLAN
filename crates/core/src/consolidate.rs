//! 合并计算：把多张表（或多个区域，含外部只读工作簿）按行/列标签汇总到一张表里。
//!
//! 口径照 Excel 的「合并计算」：
//! - 勾了「首行」：每个源区域的第一行是列标签，按标签对齐列
//! - 勾了「最左列」：第一列是行标签，按标签对齐行
//! - 都不勾：按位置（各源左上角对齐）直接相加
//! - 函数支持 求和 / 计数 / 平均值 / 最大值 / 最小值

use crate::model::{Cell, Sheet, Value, Workbook};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ConsFn {
    #[default]
    Sum,
    Count,
    Average,
    Max,
    Min,
}

impl ConsFn {
    pub fn label(self) -> &'static str {
        match self {
            ConsFn::Sum => "求和",
            ConsFn::Count => "计数",
            ConsFn::Average => "平均值",
            ConsFn::Max => "最大值",
            ConsFn::Min => "最小值",
        }
    }
}

/// 紧凑单格在线统计累加器（常数空间 O(1)，零每格 `Vec<f64>` 堆分配）。
///
/// 采用 Welford 递推维护均值与二阶中心矩 `m2`，在单次流式扫描中同时支持
/// 求和、计数、平均值、最大值、最小值、乘积、样本/总体方差与标准差，避免大基数偏移下的灾难性抵消。
#[derive(Clone, Copy, Debug)]
pub struct ConsAcc {
    pub count: u64,
    pub sum: f64,
    total: crate::numeric_total::NumericTotal,
    pub min: f64,
    pub max: f64,
    pub product: f64,
    pub mean: f64,
    pub m2: f64,
}

impl Default for ConsAcc {
    fn default() -> Self {
        Self::new()
    }
}

impl ConsAcc {
    #[inline]
    pub const fn new() -> Self {
        Self {
            count: 0,
            sum: 0.0,
            total: crate::numeric_total::NumericTotal::new(),
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            product: 1.0,
            mean: 0.0,
            m2: 0.0,
        }
    }

    #[inline]
    pub fn push(&mut self, x: f64) {
        self.count += 1;
        self.total.push(x);
        self.sum = self.total.sum();
        if self.count == 1 {
            self.min = x;
            self.max = x;
            self.product = x;
        } else {
            self.min = self.min.min(x);
            self.max = self.max.max(x);
            self.product *= x;
        }
        let delta = x - self.mean;
        self.mean = self.total.mean(self.count);
        let delta2 = x - self.mean;
        self.m2 += delta * delta2;
    }

    #[inline]
    pub fn finish(&self, f: ConsFn) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        match f {
            ConsFn::Sum => self.sum,
            ConsFn::Count => self.count as f64,
            ConsFn::Average => self.mean,
            ConsFn::Max => self.max,
            ConsFn::Min => self.min,
        }
    }

    #[inline]
    pub fn product_val(&self) -> f64 {
        if self.count == 0 { 0.0 } else { self.product }
    }

    #[inline]
    pub fn var_sample(&self) -> Option<f64> {
        (self.count >= 2).then(|| self.m2 / ((self.count - 1) as f64))
    }

    #[inline]
    pub fn var_pop(&self) -> Option<f64> {
        (self.count >= 1).then(|| self.m2 / (self.count as f64))
    }

    #[inline]
    pub fn stddev_sample(&self) -> Option<f64> {
        self.var_sample().map(|v| v.max(0.0).sqrt())
    }

    #[inline]
    pub fn stddev_pop(&self) -> Option<f64> {
        self.var_pop().map(|v| v.max(0.0).sqrt())
    }
}

/// 当前工作簿内的一个来源区域
#[derive(Clone, Debug)]
pub struct Source {
    pub sheet: String,
    pub rect: (u32, u32, u32, u32),
}

/// 指向任意工作表（当前簿或只读外部工作簿）的一个来源区域
pub struct SheetSource<'a> {
    pub label: String,
    pub sheet: &'a Sheet,
    pub rect: (u32, u32, u32, u32),
}

#[derive(Clone, Debug, Default)]
pub struct ConsReport {
    pub rows: usize,
    pub cols: usize,
}

/// 合并计算的写入计划（便于事务式写回、撤销与协作广播）
#[derive(Clone, Debug, Default)]
pub struct ConsPlan {
    pub report: ConsReport,
    pub writes: Vec<((u32, u32), Cell)>,
}

/// 解析后的单行来源引用（支持本簿 `一月!A1:B10` 与外部簿 `'C:\path\[Book.xlsx]Sheet1'!A1:B10`）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSourceRef {
    pub file: Option<PathBuf>,
    pub sheet: Option<String>,
    pub range: String,
}

/// 解析合并计算中的一行引用位置，兼容：
/// - `A1:B10`（当前工作表）
/// - `一月!A1:B10` / `'一月 销量'!A1:B10`（当前工作簿其他表）
/// - `'C:\path\[Book.xlsx]Sheet1'!A1:B10` / `[Book.xlsx]Sheet1!A1:B10`（外部工作簿只读引用）
pub fn parse_source_ref(line: &str) -> Result<ParsedSourceRef, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err("引用位置不能为空".into());
    }
    let Some((lhs_raw, rng_raw)) = trimmed.rsplit_once('!') else {
        return Ok(ParsedSourceRef {
            file: None,
            sheet: None,
            range: trimmed.to_string(),
        });
    };
    let range = rng_raw.trim().to_string();
    if range.is_empty() {
        return Err(format!("引用「{trimmed}」缺少单元格区域"));
    }
    let lhs = lhs_raw.trim();
    let unquoted = if lhs.starts_with('\'') && lhs.ends_with('\'') && lhs.len() >= 2 {
        lhs[1..lhs.len() - 1].replace("''", "'")
    } else {
        lhs.to_string()
    };
    if let Some(close) = unquoted.rfind(']')
        && let Some(open) = unquoted[..close].rfind('[')
    {
        let dir = &unquoted[..open];
        let book = &unquoted[open + 1..close];
        let sheet = unquoted[close + 1..].trim();
        if !book.contains(['\\', '/']) {
            if book.is_empty() {
                return Err(format!("引用「{trimmed}」缺少外部工作簿文件名"));
            }
            if sheet.is_empty() {
                return Err(format!("引用「{trimmed}」缺少外部工作表名称"));
            }
            let file = if dir.is_empty() {
                PathBuf::from(book)
            } else {
                Path::new(dir).join(book)
            };
            return Ok(ParsedSourceRef {
                file: Some(file),
                sheet: Some(sheet.to_string()),
                range,
            });
        }
    }
    if unquoted.is_empty() {
        return Err(format!("引用「{trimmed}」缺少工作表名称"));
    }
    Ok(ParsedSourceRef {
        file: None,
        sheet: Some(unquoted),
        range,
    })
}

/// 将外部工作簿路径、工作表名与区域格式化为 Excel 标准引用串 `'C:\path\[Book.xlsx]Sheet1'!A1:B10`。
pub fn format_external_ref(path: &Path, sheet: &str, range: &str) -> String {
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir = path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let prefix = if dir.is_empty() {
        String::new()
    } else if dir.ends_with('\\') || dir.ends_with('/') {
        dir
    } else {
        let sep = if dir.contains('/') && !dir.contains('\\') {
            '/'
        } else {
            '\\'
        };
        format!("{dir}{sep}")
    };
    let inner = format!("{prefix}[{file_name}]{sheet}").replace('\'', "''");
    format!("'{inner}'!{range}")
}

/// 兼容固定表头模板：无论是否提供标签，数值区均从左上角的下一行、下一列开始。
/// 以选中单元格作为实际输出起点的命令请使用 [`plan_consolidate_at`]。
pub fn plan_consolidate_sheets(
    at: (u32, u32),
    sources: &[SheetSource<'_>],
    f: ConsFn,
    row_labels: bool,
    col_labels: bool,
) -> Result<ConsPlan, String> {
    let origin = (
        at.0.saturating_add(u32::from(!row_labels)),
        at.1.saturating_add(u32::from(!col_labels)),
    );
    plan_consolidate_at(origin, sources, f, row_labels, col_labels)
}

/// 从指定起点规划合并计算。只有选中的标签才占行列，支持本簿和只读外部来源。
///
/// 采用单层跨源稀疏在线统计表（`HashMap<u64, ConsAcc>`）配合稀疏矩形迭代器 `iter_rect_views`，
/// 彻底消除三维 `Vec<Vec<Vec<f64>>>` 槽位与逐格堆分配。
pub fn plan_consolidate_at(
    at: (u32, u32),
    sources: &[SheetSource<'_>],
    f: ConsFn,
    row_labels: bool,
    col_labels: bool,
) -> Result<ConsPlan, String> {
    if sources.is_empty() {
        return Err("至少给一个引用位置".into());
    }
    let mut rows: Vec<String> = Vec::new();
    let mut cols: Vec<String> = Vec::new();
    let mut row_map: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut col_map: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut max_pos_rows: usize = 0;
    let mut max_pos_cols: usize = 0;
    let mut acc_map: std::collections::HashMap<u64, ConsAcc> = std::collections::HashMap::new();
    let mut src_row_ids: Vec<usize> = Vec::new();
    let mut src_col_ids: Vec<usize> = Vec::new();

    for s in sources {
        let sh = s.sheet;
        let (r1, c1, mut r2, mut c2) = s.rect;
        if (r2.saturating_sub(r1) as u64 + 1) * (c2.saturating_sub(c1) as u64 + 1) > 200_000 {
            let Some((_, _, ur2, uc2)) = sh.used_bounds() else {
                return Err(format!("区域 {} 没有有效数据", s.label));
            };
            r2 = r2.min(ur2);
            c2 = c2.min(uc2);
        }
        let (dr, dc) = (
            if row_labels { r1 + 1 } else { r1 },
            if col_labels { c1 + 1 } else { c1 },
        );
        let src_rows = if r2 >= dr { r2 - dr + 1 } else { 0 };
        let src_cols = if c2 >= dc { c2 - dc + 1 } else { 0 };
        if src_rows == 0 || src_cols == 0 {
            return Err(format!(
                "区域 {} 太小（勾了标签时至少要有标签行/列）",
                s.label
            ));
        }
        if (src_rows as u64) * (src_cols as u64) > 500_000 {
            return Err(format!(
                "区域 {} 过大（超过 50 万单元格），请缩小选区范围",
                s.label
            ));
        }

        if col_labels {
            src_row_ids.clear();
            src_row_ids.reserve(src_rows as usize);
            for i in 0..src_rows {
                let lbl = sh.value(dr + i, c1).display();
                let gr = if let Some(&existing) = row_map.get(&lbl) {
                    existing
                } else {
                    let next = rows.len();
                    rows.push(lbl.clone());
                    row_map.insert(lbl, next);
                    next
                };
                src_row_ids.push(gr);
            }
        } else {
            max_pos_rows = max_pos_rows.max(src_rows as usize);
        }

        if row_labels {
            src_col_ids.clear();
            src_col_ids.reserve(src_cols as usize);
            for j in 0..src_cols {
                let lbl = sh.value(r1, dc + j).display();
                let gc = if let Some(&existing) = col_map.get(&lbl) {
                    existing
                } else {
                    let next = cols.len();
                    cols.push(lbl.clone());
                    col_map.insert(lbl, next);
                    next
                };
                src_col_ids.push(gc);
            }
        } else {
            max_pos_cols = max_pos_cols.max(src_cols as usize);
        }

        for (cell_ref, view) in sh.iter_rect_views((dr, dc, r2, c2)) {
            let Some(n) = view.as_f64() else {
                continue;
            };
            let local_r = (cell_ref.row - dr) as usize;
            let local_c = (cell_ref.col - dc) as usize;
            let gr = if col_labels {
                src_row_ids[local_r]
            } else {
                local_r
            };
            let gc = if row_labels {
                src_col_ids[local_c]
            } else {
                local_c
            };
            let key = ((gr as u64) << 32) | (gc as u64);
            acc_map.entry(key).or_default().push(n);
        }
    }

    let total_rows = if col_labels { rows.len() } else { max_pos_rows };
    let total_cols = if row_labels { cols.len() } else { max_pos_cols };
    if (total_rows as u64) * (total_cols as u64) > 500_000 {
        return Err("合并计算结果矩阵超过 50 万单元格上限".into());
    }
    let (ar, ac) = at;
    // 只有勾选的标签才占一行或一列。
    let (label_rows, label_cols) = (u32::from(row_labels), u32::from(col_labels));
    if u64::from(ar) + u64::from(label_rows) + total_rows as u64 > u64::from(crate::sync::MAX_ROWS)
        || u64::from(ac) + u64::from(label_cols) + total_cols as u64 > u64::from(crate::sync::MAX_COLS)
    {
        return Err("合并计算结果超出工作表边界".into());
    }

    // 写结果：左上角标签 + 表头 + 数据
    // 参数语义（与 UI 复选框一致）：
    // - `row_labels`: 首行作为列标签
    // - `col_labels`: 最左列作为行标签
    let est_writes = total_rows * total_cols
        + if row_labels { total_cols } else { 0 }
        + if row_labels && col_labels { 1 } else { 0 }
        + if col_labels { total_rows } else { 0 };
    let mut writes: Vec<((u32, u32), Cell)> = Vec::with_capacity(est_writes);
    if row_labels && col_labels {
        writes.push((
            (ar, ac),
            Cell {
                value: Value::Text("汇总".into()),
                formula: None,
            },
        ));
    }
    if row_labels {
        for (j, c) in cols.iter().enumerate() {
            writes.push((
                (ar, ac + label_cols + j as u32),
                Cell {
                    value: Value::Text(c.clone().into()),
                    formula: None,
                },
            ));
        }
    }
    for i in 0..total_rows {
        let rr = ar + label_rows + i as u32;
        if col_labels {
            writes.push((
                (rr, ac),
                Cell {
                    value: Value::Text(rows[i].clone().into()),
                    formula: None,
                },
            ));
        }
        let row_prefix = (i as u64) << 32;
        for j in 0..total_cols {
            let v = acc_map
                .get(&(row_prefix | (j as u64)))
                .map_or(0.0, |acc| acc.finish(f));
            if !v.is_finite() {
                return Err("合并结果超出数值范围，请检查来源金额或更换汇总方式".into());
            }
            writes.push((
                (rr, ac + label_cols + j as u32),
                Cell {
                    value: Value::Number(v),
                    formula: None,
                },
            ));
        }
    }
    Ok(ConsPlan {
        report: ConsReport {
            rows: total_rows,
            cols: total_cols,
        },
        writes,
    })
}

/// 校验合并计算目标输出矩形不与合并单元格、筛选隐藏行或 CSE 数组公式冲突，也不越界。
pub fn validate_target_sheet(sheet: &Sheet, plan: &ConsPlan) -> Result<(), String> {
    if plan.writes.is_empty() {
        return Ok(());
    }
    let mut r1 = u32::MAX;
    let mut c1 = u32::MAX;
    let mut r2 = 0u32;
    let mut c2 = 0u32;
    for &((r, c), _) in &plan.writes {
        r1 = r1.min(r);
        c1 = c1.min(c);
        r2 = r2.max(r);
        c2 = c2.max(c);
    }
    if r2 >= crate::sync::MAX_ROWS || c2 >= crate::sync::MAX_COLS {
        return Err("合并计算结果超出工作表边界".into());
    }
    if !sheet.merges.overlapping_rect(r1, c1, r2, c2).is_empty() {
        return Err("合并计算目标区域包含合并单元格，请取消合并或更换输出位置".into());
    }
    if sheet.hidden_rows.intersects_range(r1, r2) {
        return Err("合并计算目标区域包含筛选隐藏行，请先取消筛选或更换输出位置".into());
    }
    if sheet
        .arrays
        .iter()
        .any(|&(_, (ar1, ac1, ar2, ac2))| ar1 <= r2 && ar2 >= r1 && ac1 <= c2 && ac2 >= c1)
    {
        return Err("合并计算目标区域包含数组公式，请先清除数组公式或更换输出位置".into());
    }
    Ok(())
}

/// 将 [`ConsPlan`] 写入目标工作表并返回汇总报告。
pub fn apply_plan(wb: &mut Workbook, target_sheet: usize, plan: ConsPlan) -> ConsReport {
    let out = wb.sheet_mut(target_sheet);
    for ((r, c), cell) in plan.writes {
        out.set(r, c, cell);
    }
    plan.report
}

/// 把任意来源工作表（支持外部工作簿只读来源）汇总到 `target_sheet` 以 `at` 为左上角的固定表头模板。
pub fn consolidate_sheets(
    wb: &mut Workbook,
    target_sheet: usize,
    at: (u32, u32),
    sources: &[SheetSource<'_>],
    f: ConsFn,
    row_labels: bool,
    col_labels: bool,
) -> Result<ConsReport, String> {
    let plan = plan_consolidate_sheets(at, sources, f, row_labels, col_labels)?;
    let Some(target) = wb.sheets.get(target_sheet) else {
        return Err("目标工作表不存在".into());
    };
    validate_target_sheet(target, &plan)?;
    Ok(apply_plan(wb, target_sheet, plan))
}

/// 把当前工作簿内的 `sources` 汇总到 `target_sheet` 以 `at` 为左上角的固定表头模板。
pub fn consolidate(
    wb: &mut Workbook,
    target_sheet: usize,
    at: (u32, u32),
    sources: &[Source],
    f: ConsFn,
    row_labels: bool,
    col_labels: bool,
) -> Result<ConsReport, String> {
    let mut sheet_sources: Vec<SheetSource<'_>> = Vec::with_capacity(sources.len());
    for s in sources {
        let Some(sh) = wb.sheets.iter().find(|x| x.name == s.sheet) else {
            return Err(format!("没有工作表「{}」", s.sheet));
        };
        sheet_sources.push(SheetSource {
            label: s.sheet.clone(),
            sheet: sh,
            rect: s.rect,
        });
    }
    let plan = plan_consolidate_sheets(at, &sheet_sources, f, row_labels, col_labels)?;
    let Some(target) = wb.sheets.get(target_sheet) else {
        return Err("目标工作表不存在".into());
    };
    validate_target_sheet(target, &plan)?;
    Ok(apply_plan(wb, target_sheet, plan))
}

#[cfg(test)]
mod m5p1;

#[cfg(test)]
mod tests {
    use super::*;

    fn wb_two_sheets() -> Workbook {
        let mut wb = Workbook::new_blank();
        let mut a = Sheet::new("一月");
        a.set(0, 0, Cell { value: Value::Text("地区".into()), formula: None });
        a.set(0, 1, Cell { value: Value::Text("销售额".into()), formula: None });
        a.set(1, 0, Cell { value: Value::Text("北京".into()), formula: None });
        a.set(1, 1, Cell { value: Value::Number(100.0), formula: None });
        a.set(2, 0, Cell { value: Value::Text("上海".into()), formula: None });
        a.set(2, 1, Cell { value: Value::Number(50.0), formula: None });
        let mut b = Sheet::new("二月");
        b.set(0, 0, Cell { value: Value::Text("地区".into()), formula: None });
        b.set(0, 1, Cell { value: Value::Text("销售额".into()), formula: None });
        b.set(1, 0, Cell { value: Value::Text("上海".into()), formula: None });
        b.set(1, 1, Cell { value: Value::Number(70.0), formula: None });
        b.set(2, 0, Cell { value: Value::Text("广州".into()), formula: None });
        b.set(2, 1, Cell { value: Value::Number(30.0), formula: None });
        wb.sheets = vec![a, b, Sheet::new("汇总")];
        wb
    }

    #[test]
    fn sums_by_row_label() {
        let mut wb = wb_two_sheets();
        let src = vec![
            Source { sheet: "一月".into(), rect: (0, 0, 2, 1) },
            Source { sheet: "二月".into(), rect: (0, 0, 2, 1) },
        ];
        let rep = consolidate(&mut wb, 2, (0, 0), &src, ConsFn::Sum, true, true).unwrap();
        assert_eq!(rep.rows, 3, "北京/上海/广州");
        let out = &wb.sheets[2];
        assert_eq!(out.value(1, 0).display(), "北京");
        assert_eq!(out.value(1, 1).display(), "100");
        assert_eq!(out.value(2, 0).display(), "上海");
        assert_eq!(out.value(2, 1).display(), "120", "50 + 70");
        assert_eq!(out.value(3, 0).display(), "广州");
        assert_eq!(out.value(3, 1).display(), "30");
    }

    #[test]
    fn average_and_count() {
        let mut wb = wb_two_sheets();
        let src = vec![
            Source { sheet: "一月".into(), rect: (0, 0, 2, 1) },
            Source { sheet: "二月".into(), rect: (0, 0, 2, 1) },
        ];
        consolidate(&mut wb, 2, (0, 0), &src, ConsFn::Average, true, true).unwrap();
        assert_eq!(wb.sheets[2].value(2, 1).display(), "60", "(50+70)/2");
        let mut wb2 = wb_two_sheets();
        consolidate(&mut wb2, 2, (0, 0), &src, ConsFn::Count, true, true).unwrap();
        assert_eq!(wb2.sheets[2].value(2, 1).display(), "2");
    }

    #[test]
    fn unknown_sheet_is_reported() {
        let mut wb = wb_two_sheets();
        let src = vec![Source { sheet: "三月".into(), rect: (0, 0, 2, 1) }];
        let err = consolidate(&mut wb, 2, (0, 0), &src, ConsFn::Sum, true, true).unwrap_err();
        assert!(err.contains("三月"), "{err}");
    }

    #[test]
    fn position_mode_aligns_by_offset() {
        let mut wb = wb_two_sheets();
        let src = vec![
            Source { sheet: "一月".into(), rect: (1, 1, 2, 1) },
            Source { sheet: "二月".into(), rect: (1, 1, 2, 1) },
        ];
        // 不勾标签：按位置相加 100+70、50+30
        let rep = consolidate(&mut wb, 2, (0, 0), &src, ConsFn::Sum, false, false).unwrap();
        assert_eq!((rep.rows, rep.cols), (2, 1));
        assert_eq!(wb.sheets[2].value(1, 1).display(), "170");
        assert_eq!(wb.sheets[2].value(2, 1).display(), "80");
    }

    #[test]
    fn all_functions_handle_negatives_duplicates_and_missing_combinations() {
        let mut wb = Workbook::new_blank();
        let mut a = Sheet::new("A");
        a.set(0, 0, Cell { value: Value::Text("区域".into()), formula: None });
        a.set(0, 1, Cell { value: Value::Text("利润".into()), formula: None });
        a.set(0, 2, Cell { value: Value::Text("成本".into()), formula: None });
        // 同一源内重复行标签「华北」应合并统计
        a.set(1, 0, Cell { value: Value::Text("华北".into()), formula: None });
        a.set(1, 1, Cell { value: Value::Number(-12.5), formula: None });
        a.set(1, 2, Cell { value: Value::Number(40.0), formula: None });
        a.set(2, 0, Cell { value: Value::Text("华北".into()), formula: None });
        a.set(2, 1, Cell { value: Value::Number(-3.5), formula: None });
        a.set(2, 2, Cell { value: Value::Text("忽略文本".into()), formula: None });

        let mut b = Sheet::new("B");
        b.set(0, 0, Cell { value: Value::Text("区域".into()), formula: None });
        b.set(0, 1, Cell { value: Value::Text("利润".into()), formula: None });
        b.set(1, 0, Cell { value: Value::Text("华北".into()), formula: None });
        b.set(1, 1, Cell { value: Value::Number(-20.0), formula: None });
        b.set(2, 0, Cell { value: Value::Text("华南".into()), formula: None });
        b.set(2, 1, Cell { value: Value::Number(15.0), formula: None });

        wb.sheets = vec![a, b, Sheet::new("结果")];
        let src = vec![
            Source { sheet: "A".into(), rect: (0, 0, 2, 2) },
            Source { sheet: "B".into(), rect: (0, 0, 2, 1) },
        ];

        // Max on all-negative set {-12.5, -3.5, -20.0} = -3.5; missing (华南, 成本) = 0
        let mut wb_max = wb.clone();
        consolidate(&mut wb_max, 2, (0, 0), &src, ConsFn::Max, true, true).unwrap();
        assert_eq!(wb_max.sheets[2].value(1, 1), Value::Number(-3.5));
        assert_eq!(wb_max.sheets[2].value(2, 2), Value::Number(0.0));

        // Min on {-12.5, -3.5, -20.0} = -20.0
        let mut wb_min = wb.clone();
        consolidate(&mut wb_min, 2, (0, 0), &src, ConsFn::Min, true, true).unwrap();
        assert_eq!(wb_min.sheets[2].value(1, 1), Value::Number(-20.0));
        assert_eq!(wb_min.sheets[2].value(1, 2), Value::Number(40.0));

        // Sum / Count / Average
        let mut wb_sum = wb.clone();
        consolidate(&mut wb_sum, 2, (0, 0), &src, ConsFn::Sum, true, true).unwrap();
        assert_eq!(wb_sum.sheets[2].value(1, 1), Value::Number(-36.0));
        assert_eq!(wb_sum.sheets[2].value(2, 1), Value::Number(15.0));

        let mut wb_cnt = wb.clone();
        consolidate(&mut wb_cnt, 2, (0, 0), &src, ConsFn::Count, true, true).unwrap();
        assert_eq!(wb_cnt.sheets[2].value(1, 1), Value::Number(3.0));
        assert_eq!(wb_cnt.sheets[2].value(1, 2), Value::Number(1.0));
        assert_eq!(wb_cnt.sheets[2].value(2, 2), Value::Number(0.0));

        let mut wb_avg = wb.clone();
        consolidate(&mut wb_avg, 2, (0, 0), &src, ConsFn::Average, true, true).unwrap();
        assert_eq!(wb_avg.sheets[2].value(1, 1), Value::Number(-12.0));
    }

    #[test]
    fn online_accumulator_welford_precision_and_all_stats() {
        // Large offset tests Welford stability (naive E[X^2]-E[X]^2 loses precision here)
        let mut acc = ConsAcc::new();
        for x in [1e9 + 1.0, 1e9 + 2.0, 1e9 + 3.0, 1e9 + 4.0] {
            acc.push(x);
        }
        assert_eq!(acc.count, 4);
        assert!((acc.finish(ConsFn::Sum) - (4e9 + 10.0)).abs() < 1e-6);
        assert!((acc.finish(ConsFn::Average) - (1e9 + 2.5)).abs() < 1e-9);
        assert_eq!(acc.finish(ConsFn::Min), 1e9 + 1.0);
        assert_eq!(acc.finish(ConsFn::Max), 1e9 + 4.0);
        // Var_p({1,2,3,4}) = 1.25, Var_s({1,2,3,4}) = 5/3
        assert!((acc.var_pop().unwrap() - 1.25).abs() < 1e-9);
        assert!((acc.var_sample().unwrap() - (5.0 / 3.0)).abs() < 1e-9);
        assert!((acc.stddev_pop().unwrap() - 1.25_f64.sqrt()).abs() < 1e-9);
        assert!((acc.stddev_sample().unwrap() - (5.0_f64 / 3.0).sqrt()).abs() < 1e-9);

        let mut prod = ConsAcc::new();
        assert_eq!(prod.product_val(), 0.0);
        assert!(prod.var_sample().is_none());
        assert!(prod.var_pop().is_none());
        prod.push(2.0);
        assert!(prod.var_sample().is_none());
        assert_eq!(prod.var_pop(), Some(0.0));
        prod.push(-3.0);
        prod.push(4.0);
        assert_eq!(prod.product_val(), -24.0);
    }

    #[test]
    fn sparse_large_sources_consolidate_without_dense_3d_allocation() {
        // 500x400 = 200,000 cells per source (two sources = 400,000 cells) with sparse data
        let mut a = Sheet::new("S1");
        let mut b = Sheet::new("S2");
        a.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
        a.set(499, 399, Cell { value: Value::Number(25.0), formula: None });
        b.set(0, 0, Cell { value: Value::Number(30.0), formula: None });
        b.set(499, 399, Cell { value: Value::Number(75.0), formula: None });
        let sources = [
            SheetSource { label: "S1".into(), sheet: &a, rect: (0, 0, 499, 399) },
            SheetSource { label: "S2".into(), sheet: &b, rect: (0, 0, 499, 399) },
        ];
        let plan = plan_consolidate_sheets((0, 0), &sources, ConsFn::Sum, false, false).unwrap();
        assert_eq!((plan.report.rows, plan.report.cols), (500, 400));
        let first = plan.writes.iter().find(|(pos, _)| *pos == (1, 1)).unwrap();
        let last = plan.writes.iter().find(|(pos, _)| *pos == (500, 400)).unwrap();
        assert_eq!(first.1.value, Value::Number(40.0));
        assert_eq!(last.1.value, Value::Number(100.0));
    }

    #[test]
    fn consolidate_rejects_target_merges_hidden_rows_and_cse_arrays() {
        let src = vec![
            Source { sheet: "一月".into(), rect: (0, 0, 2, 1) },
            Source { sheet: "二月".into(), rect: (0, 0, 2, 1) },
        ];

        // 1) Merge conflict
        let mut wb_merge = wb_two_sheets();
        wb_merge.sheets[2].merges.push((1, 1, 2, 2));
        let err = consolidate(&mut wb_merge, 2, (0, 0), &src, ConsFn::Sum, true, true).unwrap_err();
        assert!(err.contains("合并单元格"), "{err}");
        assert!(wb_merge.sheets[2].used_bounds().is_none(), "zero side effects on merge reject");

        // 2) Filter-hidden row conflict
        let mut wb_hidden = wb_two_sheets();
        wb_hidden.sheets[2].hidden_rows.insert(2);
        let err = consolidate(&mut wb_hidden, 2, (0, 0), &src, ConsFn::Sum, true, true).unwrap_err();
        assert!(err.contains("筛选隐藏行"), "{err}");
        assert!(wb_hidden.sheets[2].used_bounds().is_none(), "zero side effects on hidden row reject");

        // 3) CSE array conflict
        let mut wb_arr = wb_two_sheets();
        wb_arr.sheets[2].arrays.push((crate::CellRef::new(0, 1), (0, 1, 1, 1)));
        let err = consolidate(&mut wb_arr, 2, (0, 0), &src, ConsFn::Sum, true, true).unwrap_err();
        assert!(err.contains("数组公式"), "{err}");
        assert!(wb_arr.sheets[2].used_bounds().is_none(), "zero side effects on array reject");
    }
}
