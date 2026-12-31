//! 工资条生成引擎：自动识别单行/多级表头与大标题，过滤合计/空行/隐藏行，
//! 按列裁剪敏感字段，生成可打印单表（重复表头、空行、虚线裁剪线、每 N 条分页符）
//! 或按每人拆分为独立 `.xlsx` 文件。
//!
//! 全部步骤可在后台线程运行，不修改源工作簿：
//! 1. [`detect_layout`] / [`columns`] / [`suggest_name_column`]：快速识别表头范围与列清单；
//! 2. [`plan_payslip`]：扫描记录行、计算总行数与预览样本，校验行数与房间上限；
//! 3. [`build_payslip_sheet`] / [`export_per_person_files`]：使用分页构建器高效生成结果。

use crate::cell_images::{is_frozen_image_formula as is_image_formula, view_is_blank};
use crate::formula::{Node, ProjectedColumns};
use crate::layout::{AxisStyles, StyleSpan};
use crate::merges::MergeRect;
use crate::model::{Cell, CellRef, DateSystem, Sheet, Workbook, col_label};
use crate::refs::{Axis, Shift};
use crate::richtext::RichRun;
use crate::sheet_split::{self, SplitLayout};
use crate::sort_filter::data_pool;
use crate::store::{CellView, LoadedPagesBuilder, LoadedStylesBuilder};
use crate::style::{Border, BorderSide, CellStyle, StyleTable, format_cell_display};
use crate::wps_data::{text_cell, unique_sheet_name};
use anyhow::{Result, bail, ensure};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// 每条工资条之间允许的间隔空行数上限。
pub const MAX_SPACER_ROWS: u32 = 5;
/// 每页最多放置的工资条数（0 表示不强制分页）。
pub const MAX_RECORDS_PER_PAGE: u32 = 20;
/// 预览区展示的样本条数。
pub const MAX_PREVIEW_SAMPLES: usize = 3;
/// 按每人导出独立文件时的数量上限。
pub const MAX_FILES: usize = sheet_split::MAX_FILES;
/// 默认单表名称。
pub const DEFAULT_SHEET_NAME: &str = "工资条";
/// 默认按每人导出的文件命名模板。
pub const DEFAULT_FILE_TEMPLATE: &str = "{源表}_{姓名}_工资条";

const MAX_AUTO_HEADER_DEPTH: u32 = 4;
const BANNER_ROW_HEIGHT: f32 = 26.0;
const CUT_LINE_ROW_HEIGHT: f32 = 14.0;
const CUT_LINE_COLOR: [u8; 3] = [148, 163, 184];
const CUT_LINE_BORDER_STYLE: u8 = 5; // OOXML "dashed"

/// 后台生成/导出的进度与取消控制，界面线程与工作线程共享。
#[derive(Debug, Default)]
pub struct PayslipControl {
    done: AtomicUsize,
    total: AtomicUsize,
    cancelled: AtomicBool,
}

impl PayslipControl {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// `(已完成, 总数)`；总数为 0 表示仍在准备阶段。
    pub fn progress(&self) -> (usize, usize) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }

    pub(crate) fn begin(&self, total: usize) {
        self.done.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }

    pub(crate) fn step(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn check(&self) -> Result<()> {
        ensure!(!self.is_cancelled(), "已取消生成工资条");
        Ok(())
    }
}

/// 源工作表的工资表结构（0 基闭区间）。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PayslipLayout {
    /// 表头行范围 `(起始行, 结束行)`（0 基闭区间，保证 `start <= end`）。
    pub header_rows: (u32, u32),
    /// 数据表列范围 `(起始列, 结束列)`（0 基闭区间）。
    pub cols: (u32, u32),
    /// 工作表内容行范围 `(首行, 末行)`（0 基闭区间）。
    pub rows: (u32, u32),
    /// 表头上方自动识别到的标题横幅文字（如 `"2026年12月工资表"`）。
    pub suggested_banner: Option<String>,
    /// 自动识别标题横幅所在的源行号，用于继承字体/填充风格。
    pub banner_source_row: Option<u32>,
}

impl PayslipLayout {
    /// 手动调整表头起止行（0 基闭区间，自动钳制到有效范围并保证 `start <= end`）。
    pub fn with_header_rows(self, start: u32, end: u32) -> Self {
        let lo = start.clamp(self.rows.0, self.rows.1);
        let hi = end.clamp(lo, self.rows.1);
        Self {
            header_rows: (lo, hi),
            ..self
        }
    }

    /// 表头行数。
    pub fn header_len(&self) -> u32 {
        self.header_rows.1.saturating_sub(self.header_rows.0) + 1
    }

    /// 表头下方第一行数据行号（0 基）。
    pub fn first_data_row(&self) -> u32 {
        self.header_rows.1.saturating_add(1)
    }

    fn as_split_layout(&self) -> SplitLayout {
        SplitLayout {
            header: Some(self.header_rows.1),
            cols: self.cols,
            rows: self.rows,
        }
    }
}

/// 工资表中的一列。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayslipColumn {
    /// 源表 0 基列号。
    pub col: u32,
    /// 合并多级表头后的完整列名（如 `"应发项 / 基本工资"`）；空标题时为空串。
    pub title: String,
    /// 最底层表头名称（如 `"基本工资"`），供姓名列匹配与紧凑预览展示。
    pub leaf_title: String,
}

/// 工资条生成参数。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PayslipRequest {
    pub layout: PayslipLayout,
    /// 要输出的源表列号（0 基，严格升序）。
    pub included_cols: Vec<u32>,
    /// 每条工资条上方附加的标题横幅文字；`None` 或纯空白时不生成标题行。
    pub banner: Option<String>,
    /// 跳过合计、小计、表尾与签字落款行（默认开启）。
    pub skip_totals: bool,
    /// 跳过完全空白的数据行（默认开启）。
    pub skip_blank_rows: bool,
    /// 仅处理可见行（跳过筛选隐藏与手动隐藏行）。
    pub visible_only: bool,
    /// `false`（默认）转为数值快照；`true` 保留仅引用本行且所引列均保留的相对公式。
    pub keep_formulas: bool,
    /// 每两条工资条之间的间隔空行数（`0..=5`，默认 `1`）。
    pub spacer_rows: u32,
    /// 在间隔空行绘制虚线裁剪分隔线（仅在 `spacer_rows > 0` 时生效）。
    pub cut_line: bool,
    /// 每 N 条自动插入水平分页符（`0` 不强制分页，`1..=20` 按条分页）。
    pub records_per_page: u32,
    /// 页面设置自动缩放为「1 页宽 × 自动页高」（默认开启）。
    pub fit_to_width: bool,
    /// 按每人拆分独立文件时用于 `{姓名}` 占位符的源列号。
    pub name_col: Option<u32>,
    /// 按每人拆分独立文件的命名模板（支持 `{姓名}`、`{源表}`、`{序号}`）。
    pub file_template: String,
}

impl PayslipRequest {
    pub fn normalized_banner(&self) -> Option<&str> {
        self.banner.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }

    pub fn spacer_rows_clamped(&self) -> u32 {
        self.spacer_rows.min(MAX_SPACER_ROWS)
    }

    pub fn records_per_page_clamped(&self) -> u32 {
        self.records_per_page.min(MAX_RECORDS_PER_PAGE)
    }
}

/// 预览用的单条工资条样本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PayslipSample {
    /// 源表 0 基行号。
    pub src_row: u32,
    /// 该条记录的人员/标识名称。
    pub label: String,
    /// 前几列 `(简短列名, 格式化显示值)` 摘要。
    pub cells: Vec<(String, String)>,
    /// 在「按每人拆分独立文件」模式下将生成的文件名（含 `.xlsx`）。
    pub file_name: String,
}

/// 工资条扫描与规划结果（仅保存行号与摘要，不复制工作表数据）。
#[derive(Clone, Debug)]
pub struct PayslipPlan {
    pub snapshot_example: Option<crate::formula::SnapshotExample>,
    pub request: PayslipRequest,
    /// 参与生成的源表数据行号（0 基，严格升序）。
    pub record_rows: Vec<u32>,
    /// 与 `record_rows` 一一对应的标识名称（用于按每人导出命名与工作表名）。
    pub record_labels: Vec<String>,
    /// 每条工资条包含的表头行数。
    pub header_row_count: u32,
    /// 单表输出模式下的总行数（使用 `u64` 防止溢出）。
    pub total_output_rows: u64,
    /// 输出列数。
    pub output_cols: u32,
    /// 协作房间预检用的估算单元格/样式写入数。
    pub estimated_cells: usize,
    /// 协作房间预检用的估算合并单元格数。
    pub estimated_merges: usize,
    /// 协作房间预检用的估算不重复单元格图片数（`DISPIMG`）。
    pub estimated_images: usize,
    pub skipped_totals: usize,
    pub skipped_blank: usize,
    pub skipped_hidden: usize,
    /// 前若干条记录的预览样本。
    pub samples: Vec<PayslipSample>,
}

impl PayslipPlan {
    pub fn record_count(&self) -> usize {
        self.record_rows.len()
    }

    pub fn exceeds_sheet_row_limit(&self) -> bool {
        self.total_output_rows > u64::from(crate::sync::MAX_ROWS)
    }
}

// ---------------------------------------------------------------------------
// 1. 表头、标题横幅与列识别
// ---------------------------------------------------------------------------

/// 检测工作表的工资表区域、单行/多级表头范围以及表头上方的可选标题横幅。
pub fn detect_layout(
    sh: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    active: (u32, u32),
) -> Option<PayslipLayout> {
    let base = sheet_split::detect_layout(sh, active)?;
    let leaf_header = base.header.unwrap_or(base.rows.0);
    let top_header = detect_header_top(sh, &base, leaf_header);
    let (suggested_banner, banner_source_row) =
        detect_suggested_banner(sh, styles, sys, base.rows.0, top_header, base.cols);
    Some(PayslipLayout {
        header_rows: (top_header, leaf_header),
        cols: base.cols,
        rows: base.rows,
        suggested_banner,
        banner_source_row,
    })
}

/// 从最底层表头向上回溯多级分组表头（例如 `"应发项 / 扣款项"` + `"基本工资 / 绩效"`）。
/// 整行通栏大标题（仅 1 个有效单元格）或无合并的信息行不会并入表头。
fn detect_header_top(sh: &Sheet, layout: &SplitLayout, leaf: u32) -> u32 {
    let (c1, c2) = layout.cols;
    let table_width = c2.saturating_sub(c1) + 1;
    let mut top = leaf;
    while top > layout.rows.0 && leaf.saturating_sub(top) + 1 < MAX_AUTO_HEADER_DEPTH {
        let above = top - 1;
        let titled = sh
            .iter_rect_views((above, c1, above, c2))
            .filter(|(_, v)| !view_is_blank(v))
            .count();
        if titled < 2 {
            break;
        }
        let merges = sh.merges.overlapping_rect(above, c1, above, c2);
        let has_vertical_into_header = merges
            .iter()
            .any(|&(mr1, _, mr2, _)| mr1 <= above && mr2 >= top);
        let has_group_horizontal = merges.iter().any(|&(mr1, mc1, _, mc2)| {
            mr1 == above && mc2 > mc1 && (mc2 - mc1 + 1) < table_width
        });
        if !has_vertical_into_header && !has_group_horizontal {
            break;
        }
        top = above;
    }
    top
}

/// 在表头上方查找单行大标题（如合并通栏 `"2026年12月工资表"`）。
fn detect_suggested_banner(
    sh: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    first_row: u32,
    header_top: u32,
    cols: (u32, u32),
) -> (Option<String>, Option<u32>) {
    if header_top <= first_row {
        return (None, None);
    }
    let (c1, c2) = cols;
    for row in first_row..header_top {
        let mut found: Option<(u32, String)> = None;
        let mut count = 0usize;
        for (p, view) in sh.iter_rect_views((row, c1, row, c2)) {
            if view_is_blank(&view) {
                continue;
            }
            count += 1;
            if count > 1 {
                break;
            }
            let text = format_cell_display(sh, styles, sys, p.row, p.col);
            let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if !compact.is_empty() {
                found = Some((p.row, compact));
            }
        }
        if count == 1
            && let Some((src_row, text)) = found
            && text.chars().count() <= 120
        {
            return (Some(text), Some(src_row));
        }
    }
    (None, None)
}

/// 列出工资表所有非空列（含多级表头拼接名称与底层列名）。
pub fn columns(
    sh: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    layout: &PayslipLayout,
) -> Vec<PayslipColumn> {
    let (c1, c2) = layout.cols;
    let (h0, h1) = layout.header_rows;
    let first_data = layout.first_data_row();
    let mut headers = std::collections::BTreeMap::<u32, Vec<(u32, String)>>::new();
    let mut add = |r: u32, c: u32, first: u32, last: u32| {
        let text = format_cell_display(sh, styles, sys, r, c);
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            for col in first..=last {
                headers.entry(col).or_default().push((r, text.clone()));
            }
        }
    };
    // Visit merged titles once, including those anchored outside the chosen header.
    for (r, c, _, end) in sh.merges.overlapping_rect(h0, c1, h1, c2) {
        #[cfg(test)]
        crate::m5p2b_s_work::add(1);
        add(r, c, c.max(c1), end.min(c2));
    }
    for (p, _) in sh.iter_rect_views((h0, c1, h1, c2)) {
        #[cfg(test)]
        crate::m5p2b_s_work::add(1);
        if sh.merges.at(p.row, p.col).is_none() {
            add(p.row, p.col, p.col, p.col);
        }
    }
    let mut out = Vec::new();
    for col in c1..=c2 {
        let mut entries = headers.remove(&col).unwrap_or_default();
        entries.sort_unstable_by_key(|&(row, _)| row);
        let parts: Vec<_> = entries.into_iter().map(|(_, text)| text).collect();
        let has_data = parts.is_empty() && first_data <= layout.rows.1
            && sh
                .iter_rect_views((first_data, col, layout.rows.1, col))
                .any(|(_, v)| !view_is_blank(&v));
        if !parts.is_empty() || has_data {
            let leaf_title = parts.last().cloned().unwrap_or_default();
            let title = parts.join(" / ");
            out.push(PayslipColumn {
                col,
                title,
                leaf_title,
            });
        }
    }
    out
}

/// 自动推荐用于「按每人拆分独立文件」命名的列（优先姓名、员工姓名、工号）。
pub fn suggest_name_column(cols: &[PayslipColumn]) -> Option<u32> {
    const EXACT_NAME: &[&str] = &[
        "姓名",
        "员工姓名",
        "职员姓名",
        "成员姓名",
        "人员姓名",
        "name",
        "employee name",
        "staff name",
        "employee",
    ];
    const EXACT_ID: &[&str] = &[
        "工号",
        "员工编号",
        "员工号",
        "职工编号",
        "编号",
        "employee id",
        "emp id",
        "staff id",
        "id",
    ];
    let norm = |s: &str| s.trim().to_ascii_lowercase();
    for c in cols {
        let leaf = norm(&c.leaf_title);
        let full = norm(&c.title);
        if EXACT_NAME.iter().any(|&k| leaf == k || full == k) {
            return Some(c.col);
        }
    }
    for c in cols {
        let leaf = norm(&c.leaf_title);
        let full = norm(&c.title);
        if leaf.contains("姓名")
            || full.contains("姓名")
            || leaf.contains("名字")
            || leaf.contains("name")
        {
            return Some(c.col);
        }
    }
    for c in cols {
        let leaf = norm(&c.leaf_title);
        let full = norm(&c.title);
        if EXACT_ID.iter().any(|&k| leaf == k || full == k)
            || leaf.contains("工号")
            || full.contains("工号")
        {
            return Some(c.col);
        }
    }
    cols.first().map(|c| c.col)
}

// ---------------------------------------------------------------------------
// 2. 合计/表尾/签字行判定与记录扫描
// ---------------------------------------------------------------------------

fn is_total_label(text: &str) -> bool {
    let text = text.trim().trim_end_matches(['：', ':']).trim_end();
    if text.len() > 96 || !text.ends_with(['计', '总', 'l', 'L']) {
        return false;
    }
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let lower = compact.to_ascii_lowercase();
    ["合计", "总计", "小计", "共计", "累计", "汇总"]
        .iter()
        .any(|s| compact.ends_with(s))
        || matches!(lower.as_str(), "total" | "subtotal" | "grandtotal" | "sub-total")
        || text.to_ascii_lowercase().ends_with(" total")
}

fn fits_total_row(view: &CellView<'_>) -> bool {
    view.as_str().is_none_or(|s| {
        let s = s.trim();
        s.is_empty() || matches!(s, "-" | "—" | "--" | "/" | "——") || s.parse::<f64>().is_ok()
    })
}

fn is_column_total_formula(view: &CellView<'_>, row: u32) -> bool {
    let Some(f) = view.formula_cow() else {
        return false;
    };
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

fn is_signature_text(text: &str) -> bool {
    const WORDS: &[&str] = &[
        "制表",
        "审核",
        "复核",
        "审批",
        "经办",
        "负责人",
        "主管",
        "会计",
        "出纳",
        "记账",
        "签字",
        "签名",
        "盖章",
        "审批人",
        "制表人",
        "审核人",
        "核准",
    ];
    let text = text.trim();
    if text.is_empty() || text.len() > 300 {
        return false;
    }
    WORDS.iter().any(|w| text.starts_with(w))
}

/// 判断末尾落款/签字行（仅由签字关键字或说明标签构成、不含工资数字）。
fn is_trailing_signature_row(sh: &Sheet, row: u32, cols: (u32, u32)) -> bool {
    let mut saw_sig = false;
    for (_, view) in sh.iter_rect_views((row, cols.0, row, cols.1)) {
        if view_is_blank(&view) {
            continue;
        }
        let Some(text) = view.as_str() else {
            return false;
        };
        if is_signature_text(text) {
            saw_sig = true;
        } else {
            let trimmed = text.trim();
            if !(trimmed.contains(['：', ':']) && trimmed.len() <= 80) {
                return false;
            }
        }
    }
    saw_sig
}

fn row_is_hidden(sh: &Sheet, row: u32) -> bool {
    sh.hidden_rows.contains(&row) || sh.hidden_rows_user.contains(&row)
}

/// 检查某行在数据区内是否属于合计/小计行。
fn is_inline_total_row(sh: &Sheet, row: u32, cols: (u32, u32)) -> bool {
    let mut first_seen = false;
    let mut candidate = false;
    for (_, view) in sh.iter_rect_views((row, cols.0, row, cols.1)) {
        if view_is_blank(&view) {
            continue;
        }
        if !first_seen {
            first_seen = true;
            candidate = view.as_str().is_some_and(is_total_label)
                || is_column_total_formula(&view, row);
            if !candidate {
                return false;
            }
        } else if !fits_total_row(&view) {
            return false;
        }
    }
    candidate
}

/// 扫描并规划要生成的工资条。调用方应在需要时先完成公式重算。
pub fn plan_payslip(
    sh: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    req: &PayslipRequest,
    ctl: &PayslipControl,
) -> Result<PayslipPlan> {
    let layout = &req.layout;
    ensure!(
        layout.header_rows.0 <= layout.header_rows.1,
        "表头起始行不能大于结束行"
    );
    ensure!(!req.included_cols.is_empty(), "请至少选择一列");
    ensure!(
        req.included_cols
            .windows(2)
            .all(|w| w[0] < w[1]),
        "所选列号必须严格升序且不重复"
    );
    ensure!(
        req.included_cols
            .iter()
            .all(|&c| (layout.cols.0..=layout.cols.1).contains(&c)),
        "所选列超出数据表范围"
    );
    let first_data = layout.first_data_row();
    let last_row = layout.rows.1;
    ensure!(
        first_data <= last_row,
        "表头下方没有可生成的记录行，请检查表头结束行"
    );

    let split_layout = layout.as_split_layout();
    let footer_range = req
        .skip_totals
        .then(|| sheet_split::detect_footer(sh, &split_layout))
        .flatten();
    let mut data_end = footer_range
        .map_or(last_row, |(f_start, _)| f_start.saturating_sub(1));

    // 即使表尾没有「合计」行，也识别紧贴底部的独立签字/制表落款行。
    let mut trailing_sig_rows = 0usize;
    if req.skip_totals {
        while data_end >= first_data {
            let has_any = sh
                .iter_rect_views((data_end, layout.cols.0, data_end, layout.cols.1))
                .any(|(_, v)| !view_is_blank(&v));
            if !has_any {
                if data_end == first_data {
                    break;
                }
                data_end -= 1;
                continue;
            }
            if is_trailing_signature_row(sh, data_end, layout.cols) {
                trailing_sig_rows += 1;
                if data_end == first_data {
                    data_end = first_data.saturating_sub(1);
                    break;
                }
                data_end -= 1;
            } else {
                break;
            }
        }
    }

    let mut skipped_totals = trailing_sig_rows;
    if let Some((f0, f1)) = footer_range {
        let mut f_rows: Vec<u32> = sh
            .iter_rect_views((f0, layout.cols.0, f1, layout.cols.1))
            .filter(|(_, v)| !view_is_blank(v))
            .map(|(p, _)| p.row)
            .collect();
        f_rows.dedup();
        skipped_totals += f_rows.len();
    }

    // 找出数据区内所有含非空单元格的行号（一次区间遍历，避免逐行查询）。
    let mut non_blank_rows: HashSet<u32> = HashSet::new();
    if first_data <= data_end {
        for (p, view) in sh.iter_rect_views((first_data, layout.cols.0, data_end, layout.cols.1)) {
            if !view_is_blank(&view) {
                non_blank_rows.insert(p.row);
            }
        }
        // 数据区内的纵向合并行（如部门合并单元格覆盖多行）视作有内容，不误判为空行。
        for (mr1, mc1, mr2, _) in sh
            .merges
            .overlapping_rect(first_data, layout.cols.0, data_end, layout.cols.1)
        {
            if mr1 >= first_data
                && mr2 > mr1
                && sh.get_view(mr1, mc1).is_some_and(|v| !view_is_blank(&v))
            {
                for r in mr1..=mr2.min(data_end) {
                    non_blank_rows.insert(r);
                }
            }
        }
    }

    let mut record_rows = Vec::new();
    let mut skipped_blank = 0usize;
    let mut skipped_hidden = 0usize;

    if first_data <= data_end {
        for (idx, row) in (first_data..=data_end).enumerate() {
            if idx & 1023 == 0 {
                ctl.check()?;
            }
            let filled = non_blank_rows.contains(&row);
            if !filled {
                if req.skip_blank_rows {
                    skipped_blank += 1;
                } else if req.visible_only && row_is_hidden(sh, row) {
                    skipped_hidden += 1;
                } else {
                    record_rows.push(row);
                }
                continue;
            }
            if req.visible_only && row_is_hidden(sh, row) {
                skipped_hidden += 1;
                continue;
            }
            if req.skip_totals && is_inline_total_row(sh, row, layout.cols) {
                skipped_totals += 1;
                continue;
            }
            record_rows.push(row);
        }
    }
    ctl.check()?;
    ensure!(
        !record_rows.is_empty(),
        "筛选后没有可生成的工资条记录，请检查表头范围或过滤选项"
    );

    let cols_meta = columns(sh, styles, sys, layout);
    let col_title_map: HashMap<u32, String> = cols_meta
        .iter()
        .map(|c| {
            let short = if !c.leaf_title.is_empty() {
                c.leaf_title.clone()
            } else if !c.title.is_empty() {
                c.title.clone()
            } else {
                format!("{} 列", col_label(c.col))
            };
            (c.col, short)
        })
        .collect();
    // A selected label may come from a column omitted from the output.
    // An invalid explicit selection must not fall through to a different field.
    let label_col = req.name_col.or_else(|| req.included_cols.first().copied())
        .filter(|c| (layout.cols.0..=layout.cols.1).contains(c));

    let mut record_labels = Vec::with_capacity(record_rows.len());
    for (idx, &row) in record_rows.iter().enumerate() {
        if idx & 1023 == 0 {
            ctl.check()?;
        }
        let mut label = extract_record_label(sh, styles, sys, row, label_col, first_data);
        if label.is_empty() {
            let width = record_rows.len().to_string().len().max(2);
            label = format!("员工{:0width$}", idx + 1);
        }
        record_labels.push(label);
    }

    let banner_rows = u64::from(req.normalized_banner().is_some());
    let header_row_count = layout.header_len();
    let content_rows = banner_rows + u64::from(header_row_count) + 1;
    let spacer = u64::from(req.spacer_rows_clamped());
    let stride = content_rows + spacer;
    let count = record_rows.len() as u64;
    let total_output_rows = (count - 1).saturating_mul(stride).saturating_add(content_rows);
    let output_cols = req.included_cols.len() as u32;
    let cut_rows = u64::from(req.cut_line && req.spacer_rows_clamped() > 0);
    let est_per_record = (content_rows + cut_rows).saturating_mul(u64::from(output_cols));
    let estimated_cells = count
        .saturating_mul(est_per_record)
        .min(usize::MAX as u64) as usize;

    let (h0, h1) = layout.header_rows;
    let banner_merges = usize::from(req.normalized_banner().is_some() && output_cols > 1);
    let mut header_merge_count = 0usize;
    let mut relocated_header_anchors: HashMap<(u32, u32), (u32, u32)> = HashMap::new();
    for (mr1, mc1, mr2, mc2) in sh.merges.overlapping_rect(h0, layout.cols.0, h1, layout.cols.1) {
        let cr1 = mr1.max(h0);
        let cr2 = mr2.min(h1);
        if cr1 > cr2 {
            continue;
        }
        let Some((dc1, dc2)) = project_col_span(&req.included_cols, mc1, mc2) else {
            continue;
        };
        if cr2 > cr1 || dc2 > dc1 {
            header_merge_count += 1;
        }
        let dst_src_col = req.included_cols[dc1 as usize];
        if mr1 != cr1 || mc1 != dst_src_col {
            relocated_header_anchors.insert((cr1 - h0, dc1), (mr1, mc1));
        }
    }
    let mut data_row_merges = 0usize;
    if !sh.merges.is_empty() {
        for &src_row in &record_rows {
            let mut seen_h: HashSet<(u32, u32)> = HashSet::new();
            for (mr1, mc1, _, mc2) in
                sh.merges
                    .overlapping_rect(src_row, layout.cols.0, src_row, layout.cols.1)
            {
                if mr1 >= first_data
                    && mc2 > mc1
                    && let Some((dc1, dc2)) = project_col_span(&req.included_cols, mc1, mc2)
                    && dc2 > dc1
                    && seen_h.insert((dc1, dc2))
                {
                    data_row_merges = data_row_merges.saturating_add(1);
                }
            }
        }
    }
    let estimated_merges = record_rows
        .len()
        .saturating_mul(banner_merges.saturating_add(header_merge_count))
        .saturating_add(data_row_merges);

    let mut image_ids: HashSet<String> = HashSet::new();
    let mut snapshot_example = None;
    if sh.has_formulas() {
        let projection = ProjectedColumns::Selected(&req.included_cols);
        let mut observe_record = |r: u32, c: u32, data: bool| {
            if let Some(view) = sh.get_view(r, c)
                && let Some(f) = view.formula_cow()
            {
                crate::cell_images::referenced_ids(&f, r, c, &mut image_ids);
                if data && snapshot_example.is_none() && req.keep_formulas && !is_image_formula(&f)
                    && let Err(missing) = projection.check(&f, r)
                {
                    snapshot_example = Some(crate::formula::SnapshotExample::row(
                        sh, crate::CellRef::new(r, c), &f, missing,
                    ));
                }
            }
        };
        for rel_r in 0..header_row_count {
            let src_r = h0 + rel_r;
            for (dst_c, &src_c) in req.included_cols.iter().enumerate() {
                let (er, ec) = relocated_header_anchors
                    .get(&(rel_r, dst_c as u32))
                    .copied()
                    .unwrap_or((src_r, src_c));
                observe_record(er, ec, false);
            }
        }
        for (index, &src_row) in record_rows.iter().enumerate() {
            if index % 1024 == 0 { ctl.check()?; }
            for &src_c in &req.included_cols {
                let Some((er, ec)) = resolve_data_anchor(sh, src_row, src_c, first_data, &req.included_cols)
                    else { continue };
                observe_record(er, ec, (er, ec) == (src_row, src_c));
            }
        }
    }
    let estimated_images = image_ids.len();

    // 计算前若干条记录的紧凑预览样本（含独立文件命名预览）。
    let sample_count = record_rows.len().min(MAX_PREVIEW_SAMPLES);
    let mut preview_taken = HashSet::new();
    let mut samples = Vec::with_capacity(sample_count);
    let preview_cols: Vec<u32> = req.included_cols.iter().copied().take(4).collect();
    for i in 0..sample_count {
        let src_row = record_rows[i];
        let label = &record_labels[i];
        let raw_stem = render_file_name(
            &req.file_template,
            label,
            &sh.name,
            i,
            record_rows.len(),
        );
        let file_name = format!(
            "{}.xlsx",
            sheet_split::unique_file_stem(&raw_stem, &mut preview_taken)
        );
        let cells = preview_cols
            .iter()
            .map(|&col| {
                let anchor = resolve_data_anchor(sh, src_row, col, first_data, &req.included_cols);
                let title = col_title_map
                    .get(&col)
                    .cloned()
                    .unwrap_or_else(|| col_label(col));
                let val = anchor.map(|(r,c)| format_cell_display(sh, styles, sys, r, c)
                    .trim().to_owned()).unwrap_or_default();
                (title, val)
            })
            .collect();
        samples.push(PayslipSample {
            src_row,
            label: label.clone(),
            cells,
            file_name,
        });
    }

    Ok(PayslipPlan {
        snapshot_example,
        request: req.clone(),
        record_rows,
        record_labels,
        header_row_count,
        total_output_rows,
        output_cols,
        estimated_cells,
        estimated_merges,
        estimated_images,
        skipped_totals,
        skipped_blank,
        skipped_hidden,
        samples,
    })
}

/// Only selected data anchors can supply values to a record. Header groups
/// have their own projection and may still move to the first retained field.
fn resolve_data_anchor(
    sh: &Sheet, row: u32, col: u32, first_data: u32, included: &[u32],
) -> Option<(u32,u32)> {
    if let Some((r,c,_,_)) = sh.merges.at(row,col)
        && r >= first_data
    {
        return (col == c || included.binary_search(&c).is_ok()).then_some((r,c));
    }
    Some((row,col))
}

fn extract_record_label(
    sh: &Sheet, styles: &StyleTable, sys: DateSystem,
    row: u32, label_col: Option<u32>, first_data: u32,
) -> String {
    let Some(col) = label_col else { return String::new() };
    let Some((r,c)) = resolve_data_anchor(sh, row, col, first_data, &[col])
        else { return String::new() };
    format_cell_display(sh, styles, sys, r, c).trim().to_owned()
}

// ---------------------------------------------------------------------------
// 3. 文件命名模板
// ---------------------------------------------------------------------------

/// 渲染按每人导出时的文件名主干（支持 `{姓名}`、`{组名}`、`{源表}`、`{序号}`）。
pub fn render_file_name(
    template: &str,
    person_label: &str,
    sheet_name: &str,
    index: usize,
    total: usize,
) -> String {
    let tpl = if template.trim().is_empty() {
        DEFAULT_FILE_TEMPLATE
    } else {
        template
    };
    let width = total.max(1).to_string().len().max(2);
    let seq = format!("{:0width$}", index + 1);
    let person = if person_label.trim().is_empty() {
        format!("员工{seq}")
    } else {
        tidy_label(person_label.trim())
    };
    tpl.replace("{姓名}", &person)
        .replace("{组名}", &person)
        .replace("{源表}", sheet_name)
        .replace("{序号}", &seq)
}

fn tidy_label(label: &str) -> String {
    if label.contains('/')
        && label
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '/' | '-' | ' ' | ':'))
    {
        label.replace('/', "-")
    } else {
        label.to_owned()
    }
}

/// 生成所有记录去重后的安全文件名主干（不含 `.xlsx`）。
pub fn render_file_stems(plan: &PayslipPlan, sheet_name: &str) -> Vec<String> {
    let mut taken = HashSet::new();
    let total = plan.record_rows.len();
    plan.record_labels
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let raw = render_file_name(&plan.request.file_template, label, sheet_name, i, total);
            sheet_split::unique_file_stem(&raw, &mut taken)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 4. 公式平移与表头/记录构建
// ---------------------------------------------------------------------------

/// 将同行公式的列引用按剔除列左移，并将相对行号平移到目标输出行。
fn translate_same_row_formula(
    formula: &str,
    src_row: u32,
    dst_row: u32,
    included: &[u32],
    deleted_cols_desc: &[u32],
    sheet_name: &str,
) -> Option<String> {
    if !ProjectedColumns::Selected(included).can_keep(formula, src_row) {
        return None;
    }
    let mut current = formula.to_owned();
    // 从右向左逐列删除未选中的列，确保绝对列与相对列引用均精准左移。
    for &del_col in deleted_cols_desc {
        let shift = Shift {
            axis: Axis::Col,
            at: del_col,
            n: 1,
            delete: true,
            target_sheet: sheet_name.to_owned(),
            own_sheet: sheet_name.to_owned(),
            ..Default::default()
        };
        current = crate::refs::rewrite(&current, &shift);
        if current.contains("#REF!") {
            return None;
        }
    }
    let dr = i64::from(dst_row) - i64::from(src_row);
    let translated = if dr != 0 {
        crate::refs::translate(&current, dr, 0, sheet_name)
    } else {
        current
    };
    (!translated.contains("#REF!")).then_some(translated)
}

/// 将源表中的列闭区间 `[mc1, mc2]` 投影到 `included_cols` 的输出列闭区间。
/// 因为 `included_cols` 严格升序，任意源列区间投影后必然仍是单个连续输出列区间。
fn project_col_span(included_cols: &[u32], mc1: u32, mc2: u32) -> Option<(u32, u32)> {
    let lo = included_cols.partition_point(|&c| c < mc1);
    let hi = included_cols.partition_point(|&c| c <= mc2);
    (lo < hi).then(|| (lo as u32, (hi - 1) as u32))
}

struct HeaderCellEntry {
    rel_row: u32,
    dst_col: u32,
    cell: Cell,
    style: Option<u16>,
    rich: Option<Vec<RichRun>>,
    native: Option<u32>,
}

struct PayslipTemplate {
    /// `(src_col, dst_col)`
    col_map: Vec<(u32, u32)>,
    included_cols: Vec<u32>,
    /// 所有小于最大保留列的未保留列（降序排列，用于公式列平移）。
    deleted_cols_desc: Vec<u32>,
    header_len: u32,
    header_cells: Vec<HeaderCellEntry>,
    header_merges: Vec<MergeRect>,
    header_row_heights: Vec<(u32, f32)>,
    header_row_styles: Vec<(u32, u16)>,
    banner: Option<String>,
    banner_style: Option<u16>,
    banner_height: f32,
    cut_line_style: Option<u16>,
}

impl PayslipTemplate {
    fn build(
        src: &Sheet,
        styles: &mut StyleTable,
        req: &PayslipRequest,
        include_cut_line: bool,
    ) -> Self {
        let included_cols = &req.included_cols;
        let col_map: Vec<(u32, u32)> = included_cols
            .iter()
            .enumerate()
            .map(|(dst, &sc)| (sc, dst as u32))
            .collect();
        let included_set: HashSet<u32> = included_cols.iter().copied().collect();
        let max_col = included_cols.last().copied().unwrap_or(0);
        let mut deleted_cols_desc: Vec<u32> = (0..max_col)
            .filter(|c| !included_set.contains(c))
            .collect();
        deleted_cols_desc.reverse();

        let (h0, h1) = req.layout.header_rows;
        let header_len = h1 - h0 + 1;
        let (c1, c2) = req.layout.cols;

        // 投影表头合并单元格；若某个水平合并块的左上锚点列被取消勾选，
        // 将锚点内容与样式迁移到投影后的左上角，避免分组标题丢失。
        let mut header_merges = Vec::new();
        let mut relocated_anchors: HashMap<(u32, u32), (u32, u32)> = HashMap::new();
        for (mr1, mc1, mr2, mc2) in src.merges.overlapping_rect(h0, c1, h1, c2) {
            let clamped_r1 = mr1.max(h0);
            let clamped_r2 = mr2.min(h1);
            if clamped_r1 > clamped_r2 {
                continue;
            }
            let Some((dc1, dc2)) = project_col_span(included_cols, mc1, mc2) else {
                continue;
            };
            let rel_r1 = clamped_r1 - h0;
            let rel_r2 = clamped_r2 - h0;
            if rel_r2 > rel_r1 || dc2 > dc1 {
                header_merges.push((rel_r1, dc1, rel_r2, dc2));
            }
            let dst_src_col = included_cols[dc1 as usize];
            if mr1 != clamped_r1 || mc1 != dst_src_col {
                relocated_anchors.insert((rel_r1, dc1), (mr1, mc1));
            }
        }

        let base_row_h = src.rows.default_size();
        let mut header_cells = Vec::new();
        let mut header_row_heights = Vec::new();
        let mut header_row_styles = Vec::new();
        for rel_r in 0..header_len {
            let src_r = h0 + rel_r;
            let rh = src.rows.size(src_r);
            if rh > 0.0 && (rh - base_row_h).abs() > 0.01 {
                header_row_heights.push((rel_r, rh));
            }
            if let Some(&rsid) = src.row_styles.get(&src_r)
                && rsid != 0
            {
                header_row_styles.push((rel_r, rsid));
            }
            for &(src_c, dst_c) in &col_map {
                let (eff_r, eff_c) = relocated_anchors
                    .get(&(rel_r, dst_c))
                    .copied()
                    .unwrap_or((src_r, src_c));
                let cell = src.get_view(eff_r, eff_c).map(|v| {
                    let value = v.value_owned();
                    let formula = v
                        .formula_cow()
                        .filter(|f| is_image_formula(f))
                        .map(|f| (*f).into());
                    Cell { value, formula }
                });
                let style = src
                    .explicit_style_of(eff_r, eff_c)
                    .filter(|&id| id != 0)
                    .or_else(|| {
                        ((eff_r, eff_c) != (src_r, src_c))
                            .then(|| src.style_of(eff_r, eff_c))
                            .filter(|&id| id != 0)
                    });
                let rich = src.rich.get(&(eff_r, eff_c)).cloned();
                if cell.as_ref().is_some_and(|c| !c.is_blank()) || style.is_some() || rich.is_some()
                {
                    header_cells.push(HeaderCellEntry {
                        rel_row: rel_r,
                        dst_col: dst_c,
                        cell: cell.unwrap_or_default(),
                        style,
                        rich,
                        native: src.rich_vm.get(&CellRef::new(eff_r, eff_c)).copied(),
                    });
                }
            }
        }

        let banner = req.normalized_banner().map(str::to_owned);
        let (banner_style, banner_height) = if banner.is_some() {
            let (mut st, mut bh) = (
                CellStyle {
                    bold: true,
                    size: 12.0,
                    halign: 2,
                    valign: 2,
                    ..Default::default()
                },
                BANNER_ROW_HEIGHT,
            );
            if let Some(src_banner_r) = req.layout.banner_source_row {
                let src_h = src.rows.size(src_banner_r);
                if src_h >= 22.0 {
                    bh = src_h;
                }
                if let Some((p, _)) = src
                    .iter_rect_views((src_banner_r, c1, src_banner_r, c2))
                    .find(|(_, v)| !view_is_blank(v))
                {
                    let sid = src.style_of(p.row, p.col);
                    if sid != 0 {
                        let base = styles.get(sid).clone();
                        st.font = base.font;
                        st.color = base.color;
                        st.fill = base.fill;
                        if base.size > 0.0 {
                            st.size = base.size.max(11.0);
                        }
                    }
                }
            }
            (Some(styles.intern(st)), bh)
        } else {
            (None, BANNER_ROW_HEIGHT)
        };

        let cut_line_style = if include_cut_line && req.cut_line && req.spacer_rows_clamped() > 0 {
            let mut st = CellStyle::default();
            st.border[BorderSide::Bottom.idx()] = Border {
                style: CUT_LINE_BORDER_STYLE,
                color: CUT_LINE_COLOR,
            };
            Some(styles.intern(st))
        } else {
            None
        };

        Self {
            col_map,
            included_cols: included_cols.clone(),
            deleted_cols_desc,
            header_len,
            header_cells,
            header_merges,
            header_row_heights,
            header_row_styles,
            banner,
            banner_style,
            banner_height,
            cut_line_style,
        }
    }

    fn emit_record_block(
        &self,
        src: &Sheet,
        src_row: u32,
        first_data_row: u32,
        keep_formulas: bool,
        base_row: u32,
        cells: &mut LoadedPagesBuilder,
        styles_builder: &mut LoadedStylesBuilder,
        merges: &mut Vec<MergeRect>,
        rich_out: &mut HashMap<(u32, u32), Vec<RichRun>>,
        native_out: &mut Vec<(u32, CellRef)>,
        row_heights: &mut Vec<(u32, f32)>,
        row_styles: &mut Vec<StyleSpan>,
    ) -> u32 {
        let num_cols = self.col_map.len() as u32;
        let mut cursor = base_row;

        // 1) 可选标题横幅行
        if let Some(banner_text) = &self.banner {
            cells.set(cursor, 0, text_cell(banner_text.clone()));
            if let Some(bsid) = self.banner_style {
                for dc in 0..num_cols {
                    styles_builder.set(CellRef::new(cursor, dc), bsid);
                }
            }
            if num_cols > 1 {
                merges.push((cursor, 0, cursor, num_cols - 1));
            }
            row_heights.push((cursor, self.banner_height));
            cursor += 1;
        }

        // 2) 多级/单行表头副本
        let hdr_base = cursor;
        for entry in &self.header_cells {
            let dst_r = hdr_base + entry.rel_row;
            if !entry.cell.is_blank() {
                cells.set(dst_r, entry.dst_col, entry.cell.clone());
            }
            if let Some(sid) = entry.style {
                styles_builder.set(CellRef::new(dst_r, entry.dst_col), sid);
            }
            if let Some(id) = entry.native {
                native_out.push((id, CellRef::new(dst_r, entry.dst_col)));
            }
            if let Some(runs) = &entry.rich {
                rich_out.insert((dst_r, entry.dst_col), runs.clone());
            }
        }
        for &(mr1, mc1, mr2, mc2) in &self.header_merges {
            merges.push((hdr_base + mr1, mc1, hdr_base + mr2, mc2));
        }
        for &(rel_r, h) in &self.header_row_heights {
            row_heights.push((hdr_base + rel_r, h));
        }
        for &(rel_r, sid) in &self.header_row_styles {
            row_styles.push(StyleSpan::new(hdr_base + rel_r, hdr_base + rel_r, sid));
        }
        cursor += self.header_len;

        // 3) 员工记录行
        let rec_dst = cursor;
        let base_row_h = src.rows.default_size();
        let rec_h = src.rows.size(src_row);
        if rec_h > 0.0 && (rec_h - base_row_h).abs() > 0.01 {
            row_heights.push((rec_dst, rec_h));
        }
        if let Some(&rsid) = src.row_styles.get(&src_row)
            && rsid != 0
        {
            row_styles.push(StyleSpan::new(rec_dst, rec_dst, rsid));
        }

        let mut emitted_h_merges: HashSet<(u32, u32)> = HashSet::new();
        for &(src_c, dst_c) in &self.col_map {
            // 若数据单元格位于数据区内的合并块（如跨多行合并的「部门」列或同行水平合并），
            // 取出左上锚点的值与样式，确保每条个人工资条字段完整。
            let Some((eff_r, eff_c)) = resolve_data_anchor(
                src, src_row, src_c, first_data_row, &self.included_cols,
            ) else { continue };
            let mut skip_covered_right = false;
            if let Some((mr1,mc1,_,mc2)) = src.merges.at(src_row, src_c)
                && mr1 >= first_data_row && mc2 > mc1
                && let Some((dc1,dc2)) = project_col_span(&self.included_cols, mc1, mc2)
            {
                if dc2 > dc1 && emitted_h_merges.insert((dc1,dc2)) {
                    merges.push((rec_dst,dc1,rec_dst,dc2));
                }
                skip_covered_right = dst_c != dc1;
            }

            if !skip_covered_right
                && let Some(view) = src.get_view(eff_r, eff_c)
            {
                let value = view.value_owned();
                let formula = view.formula_cow().and_then(|f| {
                    if is_image_formula(&f) {
                        Some((*f).into())
                    } else if keep_formulas && eff_r == src_row && eff_c == src_c {
                        translate_same_row_formula(
                            &f,
                            src_row,
                            rec_dst,
                            &self.included_cols,
                            &self.deleted_cols_desc,
                            &src.name,
                        )
                        .map(Into::into)
                    } else {
                        None
                    }
                });
                let cell = Cell { value, formula };
                if !cell.is_blank() {
                    cells.set(rec_dst, dst_c, cell);
                }
                if let Some(&id) = src.rich_vm.get(&CellRef::new(eff_r, eff_c)) {
                    native_out.push((id, CellRef::new(rec_dst, dst_c)));
                }
                if let Some(runs) = src.rich.get(&(eff_r, eff_c)) {
                    rich_out.insert((rec_dst, dst_c), runs.clone());
                }
            }

            let style_id = if (eff_r, eff_c) != (src_row, src_c) {
                src.explicit_style_of(eff_r, eff_c)
                    .filter(|&id| id != 0)
                    .or_else(|| {
                        let inherited = src.style_of(eff_r, eff_c);
                        (inherited != 0).then_some(inherited)
                    })
            } else {
                src.explicit_style_of(src_row, src_c).filter(|&id| id != 0)
            };
            if let Some(sid) = style_id {
                styles_builder.set(CellRef::new(rec_dst, dst_c), sid);
            }
        }
        rec_dst + 1
    }

    fn apply_sheet_chrome(
        &self,
        src: &Sheet,
        sh: &mut Sheet,
        req: &PayslipRequest,
        row_breaks: Vec<u32>,
    ) {
        // 列宽与整列样式按所选列顺次映射到 0..num_cols。
        sh.cols = crate::layout::Axis::new(src.cols.default_size());
        let base_col_w = src.cols.default_size();
        sh.cols.set_many(self.col_map.iter().filter_map(|&(sc, dc)| {
            let w = src.cols.size(sc);
            (w > 0.0 && (w - base_col_w).abs() > 0.01).then_some((dc, w))
        }));
        if !src.col_styles.is_empty() {
            sh.col_styles = AxisStyles::from_spans(self.col_map.iter().filter_map(|&(sc, dc)| {
                let &sid = src.col_styles.get(&sc)?;
                (sid != 0).then(|| StyleSpan::new(dc, dc, sid))
            }));
            sh.col_styles_dirty = !sh.col_styles.is_empty();
        }
        sh.layout_dirty = true;

        // 继承源表页面设置，写入每 N 条水平分页符及「适应 1 页宽」选项。
        let mut page = src.page.clone();
        page.replace_print_area(None);
        page.title_rows = None;
        page.col_breaks.clear();
        page.row_breaks = row_breaks;
        if req.fit_to_width {
            page.fit_to_page = true;
            page.fit_width = 1;
            page.fit_height = 0;
        }
        if page != crate::page::PageSetup::default() || sh.page != page {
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
    }
}

/// 生成单张工资条工作表（写入「本工作簿新工作表」或「新工作簿」）。
pub fn build_payslip_sheet(
    src: &Sheet,
    styles: &mut StyleTable,
    plan: &PayslipPlan,
    sheet_name: &str,
    ctl: &PayslipControl,
) -> Result<Sheet> {
    ensure!(!plan.record_rows.is_empty(), "没有可生成的工资条记录");
    ensure!(!plan.request.included_cols.is_empty(), "请至少选择一列");
    ensure!(
        !plan.exceeds_sheet_row_limit(),
        "生成的工资条共 {} 行，超过单张工作表上限（{} 行）；请减少记录、减少间隔空行，或改用「按每人拆分独立文件」",
        plan.total_output_rows,
        crate::sync::MAX_ROWS
    );
    ctl.check()?;

    let req = &plan.request;
    let template = PayslipTemplate::build(src, styles, req, true);
    let record_count = plan.record_rows.len();
    let num_cols = template.col_map.len() as u32;
    let spacer = req.spacer_rows_clamped();
    let per_page = req.records_per_page_clamped();
    let first_data = req.layout.first_data_row();
    let hint_rows = (plan.total_output_rows as usize).min(crate::sync::MAX_ROWS as usize);

    let mut cells = LoadedPagesBuilder::new(hint_rows);
    let mut styles_builder = LoadedStylesBuilder::new(hint_rows);
    let mut merges = Vec::new();
    let mut rich_out = HashMap::new();
    let mut native_out = Vec::new();
    let mut row_heights = Vec::new();
    let mut row_styles = Vec::new();
    let mut row_breaks = Vec::new();

    ctl.begin(record_count);
    let mut cursor = 0u32;
    for (idx, &src_row) in plan.record_rows.iter().enumerate() {
        if idx & 63 == 0 {
            ctl.check()?;
        }
        if per_page > 0 && idx > 0 && (idx as u32).is_multiple_of(per_page) {
            row_breaks.push(cursor);
        }
        cursor = template.emit_record_block(
            src,
            src_row,
            first_data,
            req.keep_formulas,
            cursor,
            &mut cells,
            &mut styles_builder,
            &mut merges,
            &mut rich_out, &mut native_out,
            &mut row_heights,
            &mut row_styles,
        );
        if idx + 1 < record_count && spacer > 0 {
            if let Some(cut_sid) = template.cut_line_style {
                let cut_row = cursor + (spacer - 1) / 2;
                for dc in 0..num_cols {
                    styles_builder.set(CellRef::new(cut_row, dc), cut_sid);
                }
                row_heights.push((cut_row, CUT_LINE_ROW_HEIGHT));
            }
            cursor = cursor.saturating_add(spacer);
        }
        ctl.step();
    }
    ctl.check()?;

    let mut sh = Sheet::new_blank(sheet_name);
    sh.cells_mut().install_loaded_pages(cells.finish());
    sh.styles.install_loaded_pages(styles_builder.finish());
    sh.edited = true;
    sh.styles_dirty = true;

    sh.rows = crate::layout::Axis::new(src.rows.default_size());
    if !row_heights.is_empty() {
        sh.rows.set_many(row_heights);
    }
    if !row_styles.is_empty() {
        sh.row_styles = AxisStyles::from_spans(row_styles);
        sh.row_styles_dirty = !sh.row_styles.is_empty();
    }
    if !merges.is_empty() {
        sh.merges_dirty = sh.merges.merge_ranges(merges);
    }
    for (id, to) in native_out {
        sh.copy_native_slot(src, id, to);
    }
    if !rich_out.is_empty() {
        sh.rich = rich_out.into();
        sh.rich_dirty = true;
    }
    template.apply_sheet_chrome(src, &mut sh, req, row_breaks);
    Ok(sh)
}

/// 生成单人单页工作表（用于「按每人拆分独立文件」）。
fn build_single_person_sheet(
    src: &Sheet,
    template: &PayslipTemplate,
    req: &PayslipRequest,
    src_row: u32,
    sheet_name: &str,
) -> Sheet {
    let mut cells = LoadedPagesBuilder::new((template.header_len + 2) as usize);
    let mut styles_builder = LoadedStylesBuilder::new((template.header_len + 2) as usize);
    let mut merges = Vec::new();
    let mut rich_out = HashMap::new();
    let mut native_out = Vec::new();
    let mut row_heights = Vec::new();
    let mut row_styles = Vec::new();
    let first_data = req.layout.first_data_row();

    template.emit_record_block(
        src,
        src_row,
        first_data,
        req.keep_formulas,
        0,
        &mut cells,
        &mut styles_builder,
        &mut merges,
        &mut rich_out, &mut native_out,
        &mut row_heights,
        &mut row_styles,
    );

    let mut sh = Sheet::new_blank(sheet_name);
    sh.cells_mut().install_loaded_pages(cells.finish());
    sh.styles.install_loaded_pages(styles_builder.finish());
    sh.edited = true;
    sh.styles_dirty = true;

    sh.rows = crate::layout::Axis::new(src.rows.default_size());
    if !row_heights.is_empty() {
        sh.rows.set_many(row_heights);
    }
    if !row_styles.is_empty() {
        sh.row_styles = AxisStyles::from_spans(row_styles);
        sh.row_styles_dirty = !sh.row_styles.is_empty();
    }
    if !merges.is_empty() {
        sh.merges_dirty = sh.merges.merge_ranges(merges);
    }
    for (id, to) in native_out {
        sh.copy_native_slot(src, id, to);
    }
    if !rich_out.is_empty() {
        sh.rich = rich_out.into();
        sh.rich_dirty = true;
    }
    template.apply_sheet_chrome(src, &mut sh, req, Vec::new());
    sh
}

/// 将每名员工导出为独立 `.xlsx` 文件到暂存目录 `dir`（应配合 `xlsx::export_folder` 原子发布）。
/// 每份文件仅携带该员工用到的样式与单元格图片，不泄漏他人附件。
pub fn export_per_person_files(
    book: &Workbook,
    src: &Sheet,
    plan: &PayslipPlan,
    dir: &Path,
    ctl: &PayslipControl,
) -> Result<usize> {
    let count = plan.record_rows.len();
    ensure!(count > 0, "没有可导出的工资条记录");
    ensure!(
        count <= MAX_FILES,
        "一次最多导出 {MAX_FILES} 份独立文件，当前共 {count} 条记录"
    );
    ctl.check()?;

    let mut working_book = book.clone();
    let template = PayslipTemplate::build(src, &mut working_book.styles, &plan.request, false);
    let stems = render_file_stems(plan, &src.name);
    ctl.begin(count);

    let next = AtomicUsize::new(0);
    let failed: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let native = Mutex::new(crate::xlsx::NativeProjection::default());
    data_pool::run_parallel(data_pool::max_workers().min(count), |_| {
        loop {
            if ctl.is_cancelled()
                || failed.lock().unwrap_or_else(|e| e.into_inner()).is_some()
            {
                break;
            }
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= count {
                break;
            }
            let raw_sheet_name = if plan.record_labels[i].is_empty() {
                DEFAULT_SHEET_NAME
            } else {
                plan.record_labels[i].as_str()
            };
            let mut single_taken = HashSet::new();
            let sheet_name = unique_sheet_name(raw_sheet_name, &mut single_taken);
            let mut person_sheet = build_single_person_sheet(
                src,
                &template,
                &plan.request,
                plan.record_rows[i],
                &sheet_name,
            );
            if !person_sheet.rich_vm.is_empty()
                && let Err(e) = native
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .detach_file(book, src, &mut person_sheet)
            {
                failed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert(e);
                break;
            }
            let out_book = sheet_split::detached_workbook(&working_book, vec![person_sheet]);
            let path = dir.join(format!("{}.xlsx", stems[i]));
            match crate::xlsx::save(&path, &out_book) {
                Ok(()) => ctl.step(),
                Err(e) => {
                    failed
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_or_insert(e.context(format!("写入 {} 失败", path.display())));
                    break;
                }
            }
        }
    });

    ctl.check()?;
    if let Some(err) = failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
        bail!(err);
    }
    Ok(count)
}

/// 包装为带独立样式表与图片资源的未保存新工作簿（用于「新工作簿」目标）。
pub fn build_payslip_workbook(
    book: &Workbook,
    src: &Sheet,
    plan: &PayslipPlan,
    ctl: &PayslipControl,
) -> Result<Workbook> {
    let mut working_book = book.clone();
    let mut sheet = build_payslip_sheet(src, &mut working_book.styles, plan, DEFAULT_SHEET_NAME, ctl)?;
    crate::xlsx::NativeProjection::default().detach(book, src, &mut sheet)?;
    let mut out = sheet_split::detached_workbook(&working_book, vec![sheet]);
    out.draft_title = Some(format!("{} 工资条", src.name));
    Ok(out)
}

// ---------------------------------------------------------------------------
// 5. 核心单元测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn payslip_amount_rectangle(fun: &str, wanted: f64) {
        use crate::{formula::recalc_all_force, xlsx};
        for (keep, take_e, reference) in [
            (false,false,"D2"),
            (true,false,"D2:E2"),
            (true,true,"D2"),
            (true,true,"D2:E2"),
            (true,false,"D2"),
            (true,false,"$D2"),
            (true,false,"D2:D2"),
        ] {
            let mut w = Workbook::new_blank();
            let sh = &mut w.sheets[0];
            sh.name = "Source".into();
            put(sh,0,&["Name","Flag1","Flag2","Part1","Part2","Extra","Amount"]);
            put(sh,1,&["A","1","1","10","20","500"]);
            sh.set(1,6,formula(0.,&format!("={fun}(B2:C2,1,{reference})")));
            recalc_all_force(&mut w);
            let source = w.sheet(0);
            assert_eq!(source.value(1,6),Value::Number(wanted));
            let layout = detect_layout(source,&w.styles,w.date_system,(0,0)).unwrap();
            let mut req = base_req(layout);
            req.keep_formulas = keep;
            if !take_e { req.included_cols.retain(|&c| c != 4); }
            let ctl = PayslipControl::default();
            let plan = plan_payslip(source,&w.styles,w.date_system,&req,&ctl).unwrap();
            assert_eq!(plan.record_count(),1);
            assert_eq!(plan.snapshot_example.is_some(), keep && !take_e);
            if let Some(warning) = &plan.snapshot_example {
                assert_eq!(warning.address, "Source!G2");
                assert_eq!(warning.missing.as_deref(), Some("E2"));
                assert!(warning.expression.contains(fun));
            }
            let dir = tempfile::tempdir().unwrap();
            let n = export_per_person_files(&w,source,&plan,dir.path(),&ctl).unwrap();
            assert_eq!(n,1);
            let stem = &render_file_stems(&plan,&source.name)[0];
            let path = dir.path().join(format!("{stem}.xlsx"));
            let mut disk = xlsx::load(&path).unwrap();
            let mut styles = w.styles.clone();
            let combined = build_payslip_sheet(source,&mut styles,&plan,"Combined",&ctl).unwrap();
            let amount = if take_e {6} else {5};
            let before = disk.sheet(0).value(1,amount);
            assert_eq!(disk.sheet(0).value(1,amount-1),Value::Number(500.));
            let linked = disk.sheet(0).formula_of(1,amount).is_some();
            recalc_all_force(&mut disk);
            let after = disk.sheet(0).value(1,amount);
            eprintln!("{fun} keep={keep} included_E={take_e} ref={reference} cached={before:?} forced={after:?} retained={linked}");
            assert_eq!((before,after),(Value::Number(wanted),Value::Number(wanted)));
            assert_eq!(combined.value(1,amount),Value::Number(wanted));
            assert_eq!(linked,keep && take_e);
            assert_eq!(combined.formula_of(1,amount).is_some(),keep && take_e);
            disk.sheet_mut(0).set(1,3,num(50.));
            recalc_all_force(&mut disk);
            let changed = if keep && take_e { if fun == "SUMIF" {70.} else {35.} } else {wanted};
            assert_eq!(disk.sheet(0).value(1,amount),Value::Number(changed));
        }
    }

    #[test]
    fn payslip_sumif_keeps_the_implicit_amount_rectangle_or_uses_a_snapshot() {
        payslip_amount_rectangle("SUMIF",30.);
    }

    #[test]
    fn payslip_averageif_keeps_the_implicit_amount_rectangle_or_uses_a_snapshot() {
        payslip_amount_rectangle("AVERAGEIF",15.);
    }

    use crate::cell_images::CellImage;
    use crate::model::Value;
    use std::sync::Arc;

    fn text(s: &str) -> Cell {
        text_cell(s)
    }

    fn num(n: f64) -> Cell {
        Cell {
            value: Value::Number(n),
            formula: None,
        }
    }

    fn formula(val: f64, f: &str) -> Cell {
        Cell {
            value: Value::Number(val),
            formula: Some(f.into()),
        }
    }

    fn put(sh: &mut Sheet, row: u32, values: &[&str]) {
        for (c, v) in values.iter().enumerate() {
            if v.is_empty() {
                continue;
            }
            let cell = v.parse::<f64>().map_or_else(|_| text(v), num);
            sh.set(row, c as u32, cell);
        }
    }

    fn base_req(layout: PayslipLayout) -> PayslipRequest {
        let included_cols = (layout.cols.0..=layout.cols.1).collect();
        PayslipRequest {
            layout,
            included_cols,
            banner: None,
            skip_totals: true,
            skip_blank_rows: true,
            visible_only: false,
            keep_formulas: false,
            spacer_rows: 1,
            cut_line: false,
            records_per_page: 0,
            fit_to_width: true,
            name_col: Some(0),
            file_template: DEFAULT_FILE_TEMPLATE.into(),
        }
    }

    #[test]
    fn excluded_header_merges_do_not_underflow_or_change_the_payslip() {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        put(sh, 0, &["身份", "", "金额", "备注", ""]);
        sh.merges.merge_range(0, 0, 0, 1);
        sh.merges.merge_range(0, 3, 0, 4);
        put(sh, 1, &["张三", "销售", "300", "", ""]);
        let mut req = base_req(PayslipLayout {
            header_rows: (0, 0), cols: (0, 4), rows: (0, 1),
            suggested_banner: None, banner_source_row: None,
        });
        req.included_cols = vec![2];
        let ctl = PayslipControl::default();
        let sh = wb.sheet(0);
        let plan = plan_payslip(sh, &wb.styles, wb.date_system, &req, &ctl).unwrap();
        assert_eq!(plan.estimated_merges, 0);
        let out = build_payslip_workbook(&wb, sh, &plan, &ctl).unwrap();
        assert!(out.sheet(0).merges.is_empty());
        assert_eq!(out.sheet(0).value(0, 0), Value::text("金额"));
        assert_eq!(out.sheet(0).value(1, 0), Value::Number(300.));
        assert_eq!(project_col_span(&[2], 0, 1), None);
        assert_eq!(project_col_span(&[2], 3, 4), None);
        assert_eq!(project_col_span(&[1, 3, 5], 2, 6), Some((1, 2)));
        assert_eq!(project_col_span(&[1, 3, 5], 0, 1), Some((0, 0)));
    }

    #[test]
    fn single_row_and_multi_row_merged_headers_preserved() {
        let mut wb = Workbook::new_blank();
        let hdr_style = wb.styles.intern(CellStyle {
            bold: true,
            fill: Some([226, 232, 240]),
            halign: 2,
            ..Default::default()
        });
        let money_style = wb.styles.intern(CellStyle {
            format: "#,##0.00".into(),
            ..Default::default()
        });
        let sh = &mut wb.sheets[0];
        sh.name = "12月薪资".into();
        // 2-row merged header: A1:A2 姓名, B1:B2 部门, C1:D1 应发项, E1:F1 扣款项
        put(sh, 0, &["姓名", "部门", "应发项", "", "扣款项", ""]);
        put(sh, 1, &["", "", "基本工资", "绩效", "社保", "个税"]);
        sh.merges.merge_range(0, 0, 1, 0);
        sh.merges.merge_range(0, 1, 1, 1);
        sh.merges.merge_range(0, 2, 0, 3);
        sh.merges.merge_range(0, 4, 0, 5);
        for r in 0..=1 {
            for c in 0..6 {
                sh.set_style(r, c, hdr_style);
            }
        }
        sh.rows.set(0, 24.0);
        sh.rows.set(1, 22.0);
        sh.rows.set(2, 28.0);
        sh.cols.set(0, 96.0);
        sh.cols.set(2, 118.0);
        put(sh, 2, &["张三", "研发", "12000", "3000", "1500", "450"]);
        put(sh, 3, &["李四", "市场", "10000", "2000", "1200", "300"]);
        for r in 2..=3 {
            for c in 2..6 {
                sh.set_style(r, c, money_style);
            }
        }
        let mut run = RichRun::plain("张三");
        run.bold = true;
        sh.rich.insert((2, 0), vec![run]);

        let layout = detect_layout(&wb.sheets[0], &wb.styles, wb.date_system, (2, 0)).unwrap();
        assert_eq!(layout.header_rows, (0, 1));
        assert_eq!(layout.suggested_banner, None);
        let cols = columns(&wb.sheets[0], &wb.styles, wb.date_system, &layout);
        assert_eq!(
            cols.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(),
            [
                "姓名",
                "部门",
                "应发项 / 基本工资",
                "应发项 / 绩效",
                "扣款项 / 社保",
                "扣款项 / 个税"
            ]
        );
        assert_eq!(suggest_name_column(&cols), Some(0));

        let req = base_req(layout);
        let ctl = PayslipControl::default();
        let plan = plan_payslip(&wb.sheets[0], &wb.styles, wb.date_system, &req, &ctl).unwrap();
        assert_eq!(plan.record_rows, vec![2, 3]);
        assert_eq!(plan.header_row_count, 2);
        // 2 records * (2 hdr + 1 data) + 1 spacer = 7 rows
        assert_eq!(plan.total_output_rows, 7);

        let mut styles = wb.styles.clone();
        let out = build_payslip_sheet(&wb.sheets[0], &mut styles, &plan, "工资条", &ctl).unwrap();

        // Payslip 0: rows 0..=1 header, row 2 data (张三), row 3 spacer
        // Payslip 1: rows 4..=5 header, row 6 data (李四)
        assert_eq!(out.value(0, 0).display(), "姓名");
        assert_eq!(out.value(0, 2).display(), "应发项");
        assert_eq!(out.value(1, 2).display(), "基本工资");
        assert_eq!(out.value(2, 0).display(), "张三");
        assert_eq!(out.value(2, 2), Value::Number(12000.0));
        assert_eq!(out.value(4, 0).display(), "姓名");
        assert_eq!(out.value(4, 4).display(), "扣款项");
        assert_eq!(out.value(5, 5).display(), "个税");
        assert_eq!(out.value(6, 0).display(), "李四");
        assert_eq!(out.value(6, 5), Value::Number(300.0));
        // Header merges repeated cleanly on both payslips
        assert_eq!(out.merges.at(0, 0), Some((0, 0, 1, 0)));
        assert_eq!(out.merges.at(0, 2), Some((0, 2, 0, 3)));
        assert_eq!(out.merges.at(4, 0), Some((4, 0, 5, 0)));
        assert_eq!(out.merges.at(4, 4), Some((4, 4, 4, 5)));
        // Styles, rich text, row heights, col widths preserved
        assert_eq!(out.style_of(4, 2), hdr_style);
        assert_eq!(out.style_of(6, 2), money_style);
        assert!(out.rich.contains_key(&(2, 0)));
        assert!((out.rows.size(0) - 24.0).abs() < 0.1);
        assert!((out.rows.size(4) - 24.0).abs() < 0.1);
        assert!((out.rows.size(2) - 28.0).abs() < 0.1);
        assert!((out.cols.size(0) - 96.0).abs() < 0.1);
        assert!((out.cols.size(2) - 118.0).abs() < 0.1);
    }

    #[test]
    fn title_banner_auto_detected_and_merged_above_each_payslip() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        put(sh, 0, &["2026年12月工资明细表"]);
        sh.merges.merge_range(0, 0, 0, 3);
        put(sh, 1, &["工号", "员工姓名", "基本工资", "实发"]);
        put(sh, 2, &["E01", "王五", "8000", "7500"]);
        put(sh, 3, &["E02", "赵六", "9000", "8200"]);

        let layout = detect_layout(&wb.sheets[0], &wb.styles, wb.date_system, (2, 1)).unwrap();
        assert_eq!(layout.header_rows, (1, 1));
        assert_eq!(
            layout.suggested_banner.as_deref(),
            Some("2026年12月工资明细表")
        );
        let cols = columns(&wb.sheets[0], &wb.styles, wb.date_system, &layout);
        assert_eq!(suggest_name_column(&cols), Some(1));

        let mut req = base_req(layout);
        req.banner = Some("2026年12月工资条".into());
        req.spacer_rows = 1;
        let ctl = PayslipControl::default();
        let plan = plan_payslip(&wb.sheets[0], &wb.styles, wb.date_system, &req, &ctl).unwrap();
        // Each payslip = 1 banner + 1 header + 1 data = 3 rows; 2 payslips + 1 spacer = 7 rows
        assert_eq!(plan.total_output_rows, 7);

        let mut styles = wb.styles.clone();
        let out = build_payslip_sheet(&wb.sheets[0], &mut styles, &plan, "工资条", &ctl).unwrap();
        assert_eq!(out.value(0, 0).display(), "2026年12月工资条");
        assert_eq!(out.merges.at(0, 0), Some((0, 0, 0, 3)));
        assert_eq!(out.value(4, 0).display(), "2026年12月工资条");
        assert_eq!(out.merges.at(4, 0), Some((4, 0, 4, 3)));
        assert!(styles.get(out.style_of(0, 0)).bold);
        assert_eq!(styles.get(out.style_of(0, 0)).halign, 2);
        assert_eq!(out.value(2, 1).display(), "王五");
        assert_eq!(out.value(6, 1).display(), "赵六");
    }

    #[test]
    fn spacer_rows_and_cut_line_border() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        put(sh, 0, &["姓名", "基本工资", "实发"]);
        put(sh, 1, &["甲", "5000", "4800"]);
        put(sh, 2, &["乙", "6000", "5700"]);
        put(sh, 3, &["丙", "7000", "6500"]);

        let layout = detect_layout(&wb.sheets[0], &wb.styles, wb.date_system, (0, 0)).unwrap();
        let ctl = PayslipControl::default();

        // spacer_rows = 0 -> 3 * 2 = 6 rows, no cut line
        let mut req0 = base_req(layout.clone());
        req0.spacer_rows = 0;
        req0.cut_line = true;
        let plan0 = plan_payslip(&wb.sheets[0], &wb.styles, wb.date_system, &req0, &ctl).unwrap();
        assert_eq!(plan0.total_output_rows, 6);
        let mut st0 = wb.styles.clone();
        let out0 = build_payslip_sheet(&wb.sheets[0], &mut st0, &plan0, "工资条", &ctl).unwrap();
        assert_eq!(out0.value(4, 0).display(), "姓名");
        assert_eq!(out0.value(5, 0).display(), "丙");

        // spacer_rows = 1, cut_line = true -> cut line on row 2 and row 5
        let mut req1 = base_req(layout.clone());
        req1.spacer_rows = 1;
        req1.cut_line = true;
        let plan1 = plan_payslip(&wb.sheets[0], &wb.styles, wb.date_system, &req1, &ctl).unwrap();
        assert_eq!(plan1.total_output_rows, 8);
        let mut st1 = wb.styles.clone();
        let out1 = build_payslip_sheet(&wb.sheets[0], &mut st1, &plan1, "工资条", &ctl).unwrap();
        for cut_row in [2u32, 5] {
            for col in 0..3 {
                let s = st1.get(out1.style_of(cut_row, col));
                assert_eq!(
                    s.border[BorderSide::Bottom.idx()].style,
                    CUT_LINE_BORDER_STYLE,
                    "row {cut_row} col {col} should have dashed cut-line"
                );
            }
        }
        // No trailing spacer/cut-line after last payslip (row 7 is last employee)
        assert_eq!(out1.value(7, 0).display(), "丙");
        assert_eq!(out1.style_of(8, 0), 0);

        // spacer_rows = 3, cut_line = true -> cut line in middle spacer row (row 3 and row 8)
        let mut req3 = base_req(layout);
        req3.spacer_rows = 3;
        req3.cut_line = true;
        let plan3 = plan_payslip(&wb.sheets[0], &wb.styles, wb.date_system, &req3, &ctl).unwrap();
        assert_eq!(plan3.total_output_rows, 12);
        let mut st3 = wb.styles.clone();
        let out3 = build_payslip_sheet(&wb.sheets[0], &mut st3, &plan3, "工资条", &ctl).unwrap();
        assert_eq!(
            st3.get(out3.style_of(3, 0)).border[BorderSide::Bottom.idx()].style,
            CUT_LINE_BORDER_STYLE
        );
        assert_eq!(out3.style_of(2, 0), 0);
        assert_eq!(out3.style_of(4, 0), 0);
    }

    #[test]
    fn pagination_page_breaks_and_page_setup_inheritance() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.page.landscape = true;
        sh.page.paper = 8; // A3
        sh.page.margins = [0.4, 0.4, 0.5, 0.5, 0.2, 0.2];
        sh.page.print_area = Some((0, 0, 10, 2));
        sh.page.title_rows = Some((0, 0));
        put(sh, 0, &["姓名", "实发"]);
        for i in 1..=5u32 {
            put(sh, i, &[&format!("员工{i}"), &format!("{}", i * 1000)]);
        }

        let layout = detect_layout(&wb.sheets[0], &wb.styles, wb.date_system, (0, 0)).unwrap();
        let mut req = base_req(layout);
        req.spacer_rows = 1;
        req.records_per_page = 2;
        req.fit_to_width = true;
        let ctl = PayslipControl::default();
        let plan = plan_payslip(&wb.sheets[0], &wb.styles, wb.date_system, &req, &ctl).unwrap();
        let mut styles = wb.styles.clone();
        let out = build_payslip_sheet(&wb.sheets[0], &mut styles, &plan, "工资条", &ctl).unwrap();

        // stride = 1 hdr + 1 data + 1 spacer = 3
        // records 0,1 -> rows 0..=5; break before row 6
        // records 2,3 -> rows 6..=11; break before row 12
        // record 4 -> rows 12..=13
        assert_eq!(out.page.row_breaks, vec![6, 12]);
        assert!(out.page.landscape);
        assert_eq!(out.page.paper, 8);
        assert_eq!(out.page.margins, [0.4, 0.4, 0.5, 0.5, 0.2, 0.2]);
        assert!(out.page.fit_to_page);
        assert_eq!(out.page.fit_width, 1);
        assert_eq!(out.page.fit_height, 0);
        assert_eq!(out.page.print_area, None);
        assert_eq!(out.page.title_rows, None);
    }

    #[test]
    fn skip_totals_blanks_and_hidden_rows() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        put(sh, 0, &["姓名", "基本", "绩效", "实发"]);
        put(sh, 1, &["张三", "5000", "1000", "6000"]);
        // row 2 blank
        put(sh, 3, &["李四", "6000", "500", "6500"]); // will be filter-hidden
        put(sh, 4, &["部门小计", "11000", "1500", "12500"]); // inline subtotal
        put(sh, 5, &["王五", "7000", "800", "7800"]); // will be manually hidden
        put(sh, 6, &["赵六", "8000", "900", "8900"]);
        put(sh, 7, &["合计", "26000", "3200", "29200"]); // footer total
        put(sh, 8, &["制表人：人事部", "", "审核人：财务部", ""]); // footer signature
        sh.hidden_rows.insert(3);
        sh.hidden_rows_user.insert(5);

        let layout = detect_layout(&wb.sheets[0], &wb.styles, wb.date_system, (0, 0)).unwrap();
        let mut req = base_req(layout);
        req.visible_only = true;
        let ctl = PayslipControl::default();
        let plan = plan_payslip(&wb.sheets[0], &wb.styles, wb.date_system, &req, &ctl).unwrap();
        assert_eq!(plan.record_rows, vec![1, 6]);
        assert_eq!(plan.skipped_blank, 1);
        assert_eq!(plan.skipped_hidden, 2);
        assert_eq!(plan.skipped_totals, 3); // inline subtotal + footer total + signature

        // Turning off skip_blank_rows & visible_only includes blank and hidden rows
        req.skip_blank_rows = false;
        req.visible_only = false;
        let plan2 = plan_payslip(&wb.sheets[0], &wb.styles, wb.date_system, &req, &ctl).unwrap();
        assert_eq!(plan2.record_rows, vec![1, 2, 3, 5, 6]);
        assert_eq!(plan2.skipped_blank, 0);
        assert_eq!(plan2.skipped_hidden, 0);
    }

    #[test]
    fn formula_value_snapshot_vs_translated_same_row_formulas() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("税率表"));
        let sh = &mut wb.sheets[0];
        // A:姓名, B:基本, C:内部备注(will exclude in test 2), D:绩效, E:应发(=B+D), F:含内部(=SUM(B:D)), G:跨行(=B2*$B$1), H:跨表(=税率表!A2)
        put(sh, 0, &["姓名", "基本", "内部备注", "绩效", "应发", "全和", "跨行", "跨表"]);
        for (i, (name, base, bonus)) in [("张三", 5000.0, 1000.0), ("李四", 6000.0, 2000.0)]
            .into_iter()
            .enumerate()
        {
            let r = i as u32 + 1;
            let row1 = r + 1;
            sh.set(r, 0, text(name));
            sh.set(r, 1, num(base));
            sh.set(r, 2, num(99.0));
            sh.set(r, 3, num(bonus));
            sh.set(r, 4, formula(base + bonus, &format!("=B{row1}+D{row1}")));
            sh.set(r, 5, formula(base + 99.0 + bonus, &format!("=SUM(B{row1}:D{row1})")));
            sh.set(r, 6, formula(base, &format!("=B{row1}*$B$1")));
            sh.set(r, 7, formula(10.0, &format!("=税率表!A{row1}")));
        }

        let layout = detect_layout(&wb.sheets[0], &wb.styles, wb.date_system, (0, 0)).unwrap();
        let ctl = PayslipControl::default();

        // 1) Default keep_formulas = false -> all formulas become value snapshots
        let req_snap = base_req(layout.clone());
        let plan_snap =
            plan_payslip(&wb.sheets[0], &wb.styles, wb.date_system, &req_snap, &ctl).unwrap();
        let mut st_snap = wb.styles.clone();
        let out_snap =
            build_payslip_sheet(&wb.sheets[0], &mut st_snap, &plan_snap, "快照", &ctl).unwrap();
        assert_eq!(out_snap.value(4, 4), Value::Number(8000.0));
        assert!(out_snap.formula_of(4, 4).is_none());
        assert!(out_snap.formula_of(4, 5).is_none());

        // 2) keep_formulas = true AND exclude column C (2: 内部备注)
        let mut req_keep = base_req(layout);
        req_keep.keep_formulas = true;
        req_keep.included_cols = vec![0, 1, 3, 4, 5, 6, 7];
        let plan_keep =
            plan_payslip(&wb.sheets[0], &wb.styles, wb.date_system, &req_keep, &ctl).unwrap();
        let mut st_keep = wb.styles.clone();
        let out_keep =
            build_payslip_sheet(&wb.sheets[0], &mut st_keep, &plan_keep, "保留公式", &ctl).unwrap();
        // Output cols: 0(A)=姓名, 1(B)=基本, 2(C)=绩效(was D), 3(D)=应发(was E), 4(E)=全和(was F), 5(F)=跨行, 6(G)=跨表
        // Record 0 is at dst row 1 (1-based row 2), Record 1 is at dst row 4 (1-based row 5)
        assert_eq!(out_keep.formula_of(1, 3), Some("=B2+C2"));
        assert_eq!(out_keep.formula_of(4, 3), Some("=B5+C5"));
        // SUM(B:D) spans excluded col C -> MUST fall back to value snapshot so salary sum stays intact!
        assert!(out_keep.formula_of(4, 4).is_none());
        assert_eq!(out_keep.value(4, 4), Value::Number(8099.0));
        // Cross-row absolute ref ($B$1) & cross-sheet ref MUST fall back to value snapshot!
        assert!(out_keep.formula_of(4, 5).is_none());
        assert_eq!(out_keep.value(4, 5), Value::Number(6000.0));
        assert!(out_keep.formula_of(4, 6).is_none());
        assert_eq!(out_keep.value(4, 6), Value::Number(10.0));
    }

    #[test]
    fn column_exclusion_compacts_cols_merges_and_widths_and_fills_vertical_data_merges() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        // Header: A1:A2 部门, B1:B2 姓名, C1:E1 薪酬(C=银行卡内部备注, D=基本, E=实发)
        put(sh, 0, &["部门", "姓名", "薪酬", "", ""]);
        put(sh, 1, &["", "", "银行卡备注", "基本", "实发"]);
        sh.merges.merge_range(0, 0, 1, 0);
        sh.merges.merge_range(0, 1, 1, 1);
        sh.merges.merge_range(0, 2, 0, 4);
        sh.cols.set(0, 88.0);
        sh.cols.set(1, 92.0);
        sh.cols.set(3, 110.0);
        sh.cols.set(4, 120.0);
        // Vertically merged department across two employees
        put(sh, 2, &["研发部", "张三", "卡1", "10000", "9000"]);
        put(sh, 3, &["", "李四", "卡2", "11000", "9800"]);
        sh.merges.merge_range(2, 0, 3, 0);

        let layout = detect_layout(&wb.sheets[0], &wb.styles, wb.date_system, (2, 1)).unwrap();
        let mut req = base_req(layout);
        // Exclude column 2 (leftmost anchor of C1:E1 horizontal merge!)
        req.included_cols = vec![0, 1, 3, 4];
        let ctl = PayslipControl::default();
        let plan = plan_payslip(&wb.sheets[0], &wb.styles, wb.date_system, &req, &ctl).unwrap();
        let mut styles = wb.styles.clone();
        let out = build_payslip_sheet(&wb.sheets[0], &mut styles, &plan, "工资条", &ctl).unwrap();

        // Group header "薪酬" relocated from dropped col C to output col 2 and merged across 2..=3!
        assert_eq!(out.value(0, 2).display(), "薪酬");
        assert_eq!(out.merges.at(0, 2), Some((0, 2, 0, 3)));
        assert_eq!(out.value(1, 2).display(), "基本");
        assert_eq!(out.value(1, 3).display(), "实发");
        assert!((out.cols.size(2) - 110.0).abs() < 0.1);
        assert!((out.cols.size(3) - 120.0).abs() < 0.1);
        // Both employees receive "研发部" from the vertical merge!
        assert_eq!(out.value(2, 0).display(), "研发部");
        assert_eq!(out.value(6, 0).display(), "研发部");
        assert_eq!(out.value(6, 1).display(), "李四");
    }

    #[test]
    fn per_person_xlsx_export_dedup_no_overwrite_cancel_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.name = "12月".into();
        put(sh, 0, &["姓名", "金额", "头像"]);
        put(sh, 1, &["张伟", "9500", ""]);
        put(sh, 2, &["张伟", "8800", ""]); // duplicate name
        put(sh, 3, &["CON/李*明", "7600", ""]); // invalid filename chars
        sh.set(
            1,
            2,
            Cell {
                value: Value::Text("头像A".into()),
                formula: Some("_xlfn.DISPIMG(A2,1)".into()),
            },
        );
        sh.set(
            2,
            2,
            Cell {
                value: Value::Text("头像B".into()),
                formula: Some("_xlfn.DISPIMG(\"imgB\",1)".into()),
            },
        );
        let photo_a = CellImage {
            data: Arc::new(vec![1, 2, 3, 4]),
            alt: "头像A".into(),
            ext: "png".into(),
            width: 4,
            height: 4,
        };
        let photo_b = CellImage {
            data: Arc::new(vec![5, 6, 7, 8]),
            alt: "头像B".into(),
            ext: "png".into(),
            width: 4,
            height: 4,
        };
        wb.cell_images.insert("张伟".into(), photo_a.clone());
        wb.cell_images.insert("imgB".into(), photo_b.clone());

        let (prepared_wb, prepared_src) = sheet_split::prepare_source(wb, 0, false);
        let layout =
            detect_layout(&prepared_src, &prepared_wb.styles, prepared_wb.date_system, (0, 0))
                .unwrap();
        let mut req = base_req(layout);
        req.banner = Some("2026年12月工资条".into());
        let ctl = PayslipControl::default();
        let plan =
            plan_payslip(&prepared_src, &prepared_wb.styles, prepared_wb.date_system, &req, &ctl)
                .unwrap();

        // Pre-create "工资条" folder with a user file -> export must NOT overwrite it!
        std::fs::create_dir(dir.path().join("工资条")).unwrap();
        std::fs::write(dir.path().join("工资条").join("keep.txt"), "safe").unwrap();

        let exported_dir = crate::xlsx::export_folder(dir.path(), "工资条", 1, |stage| {
            let n = export_per_person_files(&prepared_wb, &prepared_src, &plan, stage, &ctl)?;
            assert_eq!(n, 3);
            Ok(())
        })
        .unwrap();

        assert_eq!(exported_dir.file_name().unwrap(), "工资条 (1)");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("工资条").join("keep.txt")).unwrap(),
            "safe"
        );
        assert_eq!(ctl.progress(), (3, 3));

        let mut names: Vec<String> = std::fs::read_dir(&exported_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "12月_CON_李_明_工资条.xlsx",
                "12月_张伟_工资条 (2).xlsx",
                "12月_张伟_工资条.xlsx",
            ]
        );

        // Reload Employee 1's file: verify banner, header, value, and isolated cell image (NO photo_b!).
        let wb1 = crate::xlsx::load(&exported_dir.join("12月_张伟_工资条.xlsx")).unwrap();
        assert_eq!(wb1.sheets[0].value(0, 0).display(), "2026年12月工资条");
        assert_eq!(wb1.sheets[0].merges.at(0, 0), Some((0, 0, 0, 2)));
        assert_eq!(wb1.sheets[0].value(1, 0).display(), "姓名");
        assert_eq!(wb1.sheets[0].value(2, 1), Value::Number(9500.0));
        assert_eq!(wb1.cell_images.get("张伟"), Some(&photo_a));
        assert!(!wb1.cell_images.contains_key("imgB"), "privacy: must not leak other employee's photo");

        // Reload Employee 2's file: has photo_b and NOT photo_a.
        let wb2 = crate::xlsx::load(&exported_dir.join("12月_张伟_工资条 (2).xlsx")).unwrap();
        assert_eq!(wb2.sheets[0].value(2, 1), Value::Number(8800.0));
        assert_eq!(wb2.cell_images.get("imgB"), Some(&photo_b));
        assert!(!wb2.cell_images.contains_key("张伟"));

        // Cancellation leaves NO half-written folder behind!
        let cancelled = PayslipControl::default();
        cancelled.cancel();
        let cancel_res = crate::xlsx::export_folder(dir.path(), "工资条", 1, |stage| {
            export_per_person_files(&prepared_wb, &prepared_src, &plan, stage, &cancelled)?;
            Ok(())
        });
        assert!(cancel_res.is_err());
        assert!(!dir.path().join("工资条 (2)").exists());
    }

    #[test]
    fn row_limit_overflow_guard_rejects_cleanly() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        put(sh, 0, &["姓名", "金额"]);
        put(sh, 1, &["甲", "100"]);
        let layout = detect_layout(&wb.sheets[0], &wb.styles, wb.date_system, (0, 0)).unwrap();
        let req = base_req(layout);
        let ctl = PayslipControl::default();
        let mut plan = plan_payslip(&wb.sheets[0], &wb.styles, wb.date_system, &req, &ctl).unwrap();
        // Simulate an oversized plan exceeding MAX_ROWS (1_048_576)
        plan.total_output_rows = u64::from(crate::sync::MAX_ROWS) + 1;
        assert!(plan.exceeds_sheet_row_limit());
        let mut styles = wb.styles.clone();
        let err = build_payslip_sheet(&wb.sheets[0], &mut styles, &plan, "工资条", &ctl)
            .unwrap_err()
            .to_string();
        assert!(err.contains("1048576") && err.contains("独立文件"), "{err}");
    }

    #[test]
    fn h12_plan_payslip_counts_estimated_merges_and_images() {
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            put(sh, 0, &["姓名", "应发", "", "照片"]);
            put(sh, 1, &["", "基本", "绩效", ""]);
            sh.merges.merge_range(0, 0, 1, 0);
            sh.merges.merge_range(0, 1, 0, 2);
            sh.merges.merge_range(0, 3, 1, 3);
            put(sh, 2, &["张三", "100", "20", ""]);
            sh.set(
                2,
                3,
                Cell {
                    value: Value::Empty,
                    formula: Some("=_xlfn.DISPIMG(\"EMP_1\",1)".into()),
                },
            );
            put(sh, 3, &["李四", "200", "30", ""]);
            sh.set(
                3,
                3,
                Cell {
                    value: Value::Empty,
                    formula: Some("=_xlfn.DISPIMG(\"EMP_2\",1)".into()),
                },
            );
        }
        let layout = detect_layout(&wb.sheets[0], &wb.styles, wb.date_system, (2, 0)).unwrap();
        let mut req = base_req(layout);
        req.banner = Some("工资条标题".into());
        let ctl = PayslipControl::default();
        let plan = plan_payslip(&wb.sheets[0], &wb.styles, wb.date_system, &req, &ctl).unwrap();
        // 2 records * (1 banner merge + 3 header merges) = 8 merges; 2 unique DISPIMG IDs.
        assert_eq!(plan.estimated_merges, 8);
        assert_eq!(plan.estimated_images, 2);
    }
}

#[cfg(test)]
mod record_projection {
    use super::*;
    use crate::model::Value;

    fn generated(horizontal: bool, both_columns: bool, template: &str) -> (PayslipPlan, Workbook, Workbook) {
        let mut book = Workbook::new_blank();
        let sheet = &mut book.sheets[0];
        for (r, values) in [
            ["姓名","金额","备注"],
            ["A","120","normal"],
            ["","12345","normal"],
            ["C","40","normal"],
            ["D","DROP-VALUE",""],
        ].into_iter().enumerate() {
            for (c,s) in values.into_iter().enumerate().filter(|(_, t)| !t.is_empty()) {
                let value = s.parse().map_or_else(|_| Value::text(s), Value::Number);
                sheet.set(r as u32,c as u32,Cell { value, formula: None });
            }
        }
        if horizontal { sheet.merge_range(4,1,4,2); }
        let sh = book.sheet(0);
        let layout = detect_layout(sh, &book.styles, book.date_system, (0,0)).unwrap();
        let request = PayslipRequest {
            layout, included_cols: if both_columns { vec![0,1,2] } else { vec![0,2] },
            skip_totals: true, skip_blank_rows: true, visible_only: false, keep_formulas: false,
            spacer_rows: 1, cut_line: false, records_per_page: 0, fit_to_width: true,
            name_col: Some(0), file_template: template.into(), banner: None,
        };
        let control = PayslipControl::default();
        let plan = plan_payslip(sh, &book.styles, book.date_system, &request, &control).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let written = export_per_person_files(&book, sh, &plan, dir.path(), &control).unwrap();
        assert_eq!(written,4);
        let names = render_file_stems(&plan, &sh.name);
        let open = |k: usize| crate::xlsx::load(&dir.path().join(format!("{}.xlsx",names[k]))).unwrap();
        let second = open(1);
        let fourth = open(3);
        assert_eq!(sh.value(4,1),Value::text("DROP-VALUE"));
        (plan,second,fourth)
    }

    #[test]
    fn horizontal_data_merge_cannot_copy_a_deselected_amount_into_remarks() {
        for merged in [false,true] {
            for included in [true,false] {
                let (_,_,fourth) = generated(merged,included,DEFAULT_FILE_TEMPLATE);
                let row = fourth.sheet(0);
                assert_eq!(row.value(1,0),Value::text("D"));
                if included {
                    assert_eq!(row.value(1,1),Value::text("DROP-VALUE"));
                } else {
                    assert_eq!(row.value(0,1),Value::text("备注"));
                    assert_eq!(row.value(1,1),Value::Empty);
                    assert!(row.formula_of(1,1).is_none());
                }
            }
        }
    }

    #[test]
    fn missing_selected_name_uses_the_record_number_for_both_outputs() {
        for tpl in [DEFAULT_FILE_TEMPLATE,"{序号}"] {
            let (plan,second,_) = generated(false,true,tpl);
            let stems = render_file_stems(&plan,"明细");
            assert_eq!(plan.record_labels[0],"A");
            assert_eq!(plan.record_labels[1],"员工02");
            assert!(!stems[1].contains("12345"));
            if tpl == "{序号}" { assert_eq!(stems[1],"02"); }
            assert_eq!(second.sheet(0).name, "员工02");
            assert_eq!(second.sheet(0).value(1,1),Value::Number(12345.));
        }
    }
}
