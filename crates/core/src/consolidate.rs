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
    fn fold(self, vals: &[f64]) -> f64 {
        if vals.is_empty() {
            return 0.0;
        }
        match self {
            ConsFn::Sum => vals.iter().sum(),
            ConsFn::Count => vals.len() as f64,
            ConsFn::Average => vals.iter().sum::<f64>() / vals.len() as f64,
            ConsFn::Max => vals.iter().cloned().fold(f64::MIN, f64::max),
            ConsFn::Min => vals.iter().cloned().fold(f64::MAX, f64::min),
        }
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

/// 对任意来源工作表集合规划合并计算输出（不直接修改目标工作簿，支持跨工作簿来源）。
pub fn plan_consolidate_sheets(
    at: (u32, u32),
    sources: &[SheetSource<'_>],
    f: ConsFn,
    row_labels: bool,
    col_labels: bool,
) -> Result<ConsPlan, String> {
    if sources.is_empty() {
        return Err("至少给一个引用位置".into());
    }
    // 收集每个源的数值网格
    struct Grid {
        row_map: std::collections::HashMap<String, usize>,
        col_map: std::collections::HashMap<String, usize>,
        row_labels: Vec<String>,
        col_labels: Vec<String>,
        vals: Vec<Vec<Vec<f64>>>,
    }
    let mut grids: Vec<Grid> = Vec::new();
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
        let rows = if r2 >= dr { r2 - dr + 1 } else { 0 };
        let cols = if c2 >= dc { c2 - dc + 1 } else { 0 };
        if rows == 0 || cols == 0 {
            return Err(format!(
                "区域 {} 太小（勾了标签时至少要有标签行/列）",
                s.label
            ));
        }
        if (rows as u64) * (cols as u64) > 500_000 {
            return Err(format!(
                "区域 {} 过大（超过 50 万单元格），请缩小选区范围",
                s.label
            ));
        }
        let mut g = Grid {
            row_map: std::collections::HashMap::with_capacity(rows as usize),
            col_map: std::collections::HashMap::with_capacity(cols as usize),
            row_labels: Vec::with_capacity(rows as usize),
            col_labels: Vec::with_capacity(cols as usize),
            vals: vec![vec![Vec::new(); cols as usize]; rows as usize],
        };
        for i in 0..rows {
            let lbl = if col_labels {
                sh.value(dr + i, c1).display()
            } else {
                format!("第{}行", i + 1)
            };
            g.row_map.entry(lbl.clone()).or_insert(i as usize);
            g.row_labels.push(lbl);
        }
        for j in 0..cols {
            let lbl = if row_labels {
                sh.value(r1, dc + j).display()
            } else {
                format!("第{}列", j + 1)
            };
            g.col_map.entry(lbl.clone()).or_insert(j as usize);
            g.col_labels.push(lbl);
        }
        for i in 0..rows {
            for j in 0..cols {
                if let Value::Number(n) = sh.value(dr + i, dc + j) {
                    let ri = *g
                        .row_map
                        .get(&g.row_labels[i as usize])
                        .unwrap_or(&(i as usize));
                    let cj = *g
                        .col_map
                        .get(&g.col_labels[j as usize])
                        .unwrap_or(&(j as usize));
                    g.vals[ri][cj].push(n);
                }
            }
        }
        grids.push(g);
    }
    // 汇总标签（保持出现顺序，O(1) 哈希去重替代 O(N^2) Vec::contains）
    let mut rows: Vec<String> = Vec::new();
    let mut cols: Vec<String> = Vec::new();
    let mut seen_rows: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen_cols: std::collections::HashSet<String> = std::collections::HashSet::new();
    for g in &grids {
        for r in &g.row_labels {
            if seen_rows.insert(r.clone()) {
                rows.push(r.clone());
            }
        }
        for c in &g.col_labels {
            if seen_cols.insert(c.clone()) {
                cols.push(c.clone());
            }
        }
    }
    if (rows.len() as u64) * (cols.len() as u64) > 500_000 {
        return Err("合并计算结果矩阵超过 50 万单元格上限".into());
    }
    // 写结果：左上角标签 + 表头 + 数据
    // 参数语义（与 UI 复选框一致）：
    // - `row_labels`: 首行作为列标签
    // - `col_labels`: 最左列作为行标签
    let (ar, ac) = at;
    let mut writes: Vec<((u32, u32), Cell)> = Vec::new();
    if row_labels {
        writes.push((
            (ar, ac),
            Cell {
                value: Value::Text(if col_labels { "汇总" } else { "" }.into()),
                formula: None,
            },
        ));
        for (j, c) in cols.iter().enumerate() {
            writes.push((
                (ar, ac + 1 + j as u32),
                Cell {
                    value: Value::Text(c.clone().into()),
                    formula: None,
                },
            ));
        }
    }
    for (i, r) in rows.iter().enumerate() {
        let rr = ar + 1 + i as u32;
        if col_labels {
            writes.push((
                (rr, ac),
                Cell {
                    value: Value::Text(r.clone().into()),
                    formula: None,
                },
            ));
        }
        for (j, c) in cols.iter().enumerate() {
            let mut vals: Vec<f64> = Vec::new();
            for g in &grids {
                let Some(&ri) = g.row_map.get(r) else {
                    continue;
                };
                let Some(&cj) = g.col_map.get(c) else {
                    continue;
                };
                vals.extend(g.vals[ri][cj].iter().copied());
            }
            let v = f.fold(&vals);
            writes.push((
                (rr, ac + 1 + j as u32),
                Cell {
                    value: Value::Number(v),
                    formula: None,
                },
            ));
        }
    }
    Ok(ConsPlan {
        report: ConsReport {
            rows: rows.len(),
            cols: cols.len(),
        },
        writes,
    })
}

/// 将 [`ConsPlan`] 写入目标工作表并返回汇总报告。
pub fn apply_plan(wb: &mut Workbook, target_sheet: usize, plan: ConsPlan) -> ConsReport {
    let out = wb.sheet_mut(target_sheet);
    for ((r, c), cell) in plan.writes {
        out.set(r, c, cell);
    }
    plan.report
}

/// 把任意来源工作表（支持外部工作簿只读来源）汇总到 `target_sheet` 的 `at` 位置。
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
    Ok(apply_plan(wb, target_sheet, plan))
}

/// 把当前工作簿内的 `sources` 汇总到 `target_sheet` 的 `at` 位置。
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
    Ok(apply_plan(wb, target_sheet, plan))
}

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
}
