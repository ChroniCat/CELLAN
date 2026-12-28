//! 二维/一维表互转引擎（逆透视 Unpivot 与交叉表展开 Pivot Expand）。
//!
//! 本模块对源工作表只读、不改工作簿，全部规划与建表都可放到后台线程执行，
//! 并通过 [`SplitControl`] 支持及时取消。
//!
//! 两种模式：
//! 1. **二维表转一维表（逆透视 / Unpivot）**：保留指定标识列，将其余待转置列展开为
//!    「属性列 + 数值列」规范长表；支持跳过空白、跳过 0 值、跳过合计/小计行、自动排除末尾合计列、
//!    仅处理可见行、保留数字/日期格式与单元格图片（`DISPIMG`/`IMAGE`）。
//! 2. **一维表转二维表（交叉表展开 / Pivot Expand）**：按 1..=3 个行标签列与 1 个列标题列
//!    分组聚合生成独立二维汇总表；支持 8 种聚合方式（求和、计数、非空计数、平均值、最大值、最小值、
//!    文本拼接（可选分隔符与去重）、取第一条），可选行/列合计（可加聚合写实时 `=SUM(...)` 公式，
//!    非可加聚合写整体汇总结果）、空值填 0、列顺序控制与列爆炸保护。

use crate::cell_images::{is_frozen_image_formula as is_image_formula, view_is_blank};
use crate::display::excel_autofit_chars_styled;
use crate::formula::Node;
use crate::layout::col_width_to_px;
use crate::lookup_fill::{anchor, is_blank};
use crate::model::{Cell, CellRef, DateSystem, Sheet, Value, Workbook, col_label};
use crate::sheet_split::{
    SplitColumn, SplitControl, SplitLayout, columns, detached_workbook, detect_footer,
    prepare_source,
};
use crate::sort_filter::FxHashMap;
use crate::store::{CellView, LoadedPagesBuilder, LoadedStylesBuilder};
use crate::style::{
    Border, CellStyle, StyleTable, format_cell_value_display, is_calendar_format,
};
use crate::wps_data::text_cell;
use anyhow::{Result, ensure};
use std::collections::{HashMap, HashSet};

/// 单个工作表最大行数（含表头）。
pub const MAX_OUTPUT_ROWS: usize = crate::sync::MAX_ROWS as usize;
/// 单个工作表最大列数。
pub const MAX_OUTPUT_COLS: usize = crate::sync::MAX_COLS as usize;
/// 交叉表展开允许同时选择的行标签列数上限。
pub const MAX_ROW_KEYS: usize = 3;
/// 交叉表展开列标题去重上限，防止误选流水号/金额列导致列爆炸。
pub const MAX_PIVOT_COLUMNS: usize = 2_000;
/// 预览表格展示的示例行数。
pub const PREVIEW_SAMPLE_ROWS: usize = 5;
/// 预览表格展示的示例列数上限。
pub const PREVIEW_SAMPLE_COLS: usize = 12;
/// 空白列标题的默认显示名称。
pub const BLANK_KEY_LABEL: &str = "空白";

/// 单个单元格文本拼接的最大 UTF-16 码元长度（与 Excel 限制一致）。
const MAX_CELL_UTF16_LEN: usize = 32_767;
/// 每处理这么多行检查一次取消开关。
const CHECK_INTERVAL: usize = 4096;
/// 列画像分析采样行数上限。
const PROFILE_SAMPLE_LIMIT: usize = 50;
/// 列宽自适应采样行数上限（避免百万行表逐格排版拖慢建表）。
const AUTOFIT_SAMPLE_ROWS: usize = 5_000;

/// 列画像：用于界面自动推荐标识列、待转置列、合计列与交叉表默认字段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnProfile {
    pub col: u32,
    pub title: String,
    /// 采样非空数据主要为非日期数值。
    pub numeric: bool,
    /// 采样非空数据主要为日期。
    pub date: bool,
    /// 列标题看起来像合计/小计列。
    pub total_col: bool,
    /// 采样到的非空单元格数。
    pub non_blank_sample: usize,
}

impl ColumnProfile {
    pub fn display_name(&self) -> String {
        column_display_name(self.col, &self.title)
    }
}

/// 公共列名兜底：标题为空时返回「A 列」。
pub fn column_display_name(col: u32, title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        format!("{} 列", col_label(col))
    } else {
        trimmed.to_owned()
    }
}

/// 判断列标题是否像「合计 / 总计 / 小计 / Total」列。
pub fn is_total_column_title(title: &str) -> bool {
    is_total_label(title)
}

/// 分析表头与各列的数据特征（只采样前少量非空单元格，不随全表行数变慢）。
pub fn analyze_columns(
    sh: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    layout: &SplitLayout,
) -> Vec<ColumnProfile> {
    let cols = columns(sh, styles, sys, layout);
    let first = layout.first_data_row();
    let last = detect_footer(sh, layout)
        .map_or(layout.rows.1, |f| f.0.saturating_sub(1))
        .max(first);
    cols.into_iter()
        .map(|SplitColumn { col, title, date }| {
            let (mut seen, mut num_count) = (0usize, 0usize);
            if first <= last {
                for (p, view) in sh.iter_rect_views((first, col, last, col)) {
                    if view_is_blank(&view) {
                        continue;
                    }
                    seen += 1;
                    if let Some(n) = view.as_f64()
                        && n.is_finite()
                    {
                        let fmt = &styles.get(sh.style_of(p.row, col)).format;
                        if !is_calendar_format(fmt) {
                            num_count += 1;
                        }
                    }
                    if seen >= PROFILE_SAMPLE_LIMIT {
                        break;
                    }
                }
            }
            let numeric = !date && seen > 0 && num_count * 2 >= seen;
            let total_col = is_total_column_title(&title);
            ColumnProfile {
                col,
                title,
                numeric,
                date,
                total_col,
                non_blank_sample: seen,
            }
        })
        .collect()
}

/// 末尾是否存在可自动排除的合计列。
pub fn trailing_total_column(profiles: &[ColumnProfile]) -> Option<u32> {
    if profiles.len() < 2 {
        return None;
    }
    profiles.last().filter(|p| p.total_col).map(|p| p.col)
}

/// 为逆透视推荐默认标识列（靠左的连续非数值/日期列，且至少留出 1 列待转置列）。
pub fn suggest_unpivot_id_columns(profiles: &[ColumnProfile]) -> Vec<u32> {
    if profiles.len() <= 1 {
        return Vec::new();
    }
    // 末尾如果是合计列，至少为前面留 1 列正常待转置列。
    let reserve_tail = if trailing_total_column(profiles).is_some() && profiles.len() >= 3 {
        2
    } else {
        1
    };
    let max_ids = profiles.len().saturating_sub(reserve_tail);
    let mut ids = Vec::new();
    for p in profiles.iter().take(max_ids) {
        if !p.numeric && !p.total_col {
            ids.push(p.col);
        } else {
            break;
        }
    }
    if ids.is_empty() && max_ids > 0 {
        ids.push(profiles[0].col);
    }
    ids
}

/// 为交叉表展开推荐默认字段：`(row_keys, col_field, value_field)`。
pub fn suggest_pivot_expand(
    profiles: &[ColumnProfile],
) -> (Vec<u32>, Option<u32>, Option<u32>) {
    if profiles.is_empty() {
        return (Vec::new(), None, None);
    }
    if profiles.len() == 1 {
        return (vec![profiles[0].col], None, None);
    }
    let non_numeric: Vec<u32> = profiles
        .iter()
        .filter(|p| !p.numeric && !p.total_col)
        .map(|p| p.col)
        .collect();
    let numeric: Vec<u32> = profiles
        .iter()
        .filter(|p| p.numeric && !p.total_col)
        .map(|p| p.col)
        .collect();

    let row_key = non_numeric.first().copied().unwrap_or(profiles[0].col);
    let col_field = non_numeric
        .iter()
        .copied()
        .find(|&c| c != row_key)
        .or_else(|| profiles.iter().map(|p| p.col).find(|&c| c != row_key));
    let value_field = numeric
        .iter()
        .copied()
        .find(|&c| c != row_key && Some(c) != col_field)
        .or_else(|| {
            profiles
                .iter()
                .rev()
                .map(|p| p.col)
                .find(|&c| c != row_key && Some(c) != col_field)
        })
        .or_else(|| numeric.first().copied());
    (vec![row_key], col_field, value_field)
}

// ---------------------------------------------------------------------------
// Mode 1: 二维表转一维表（逆透视 / Unpivot）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UnpivotRequest {
    pub layout: SplitLayout,
    /// 保留的标识列（按原顺序输出在左侧）。
    pub id_cols: Vec<u32>,
    /// 待转置的列（按顺序展开为属性列 + 数值列）。
    pub unpivot_cols: Vec<u32>,
    /// 输出属性列名（留空默认「项目」）。
    pub attr_name: String,
    /// 输出数值列名（留空默认「数值」）。
    pub value_name: String,
    /// 跳过空白值单元格（默认开）。
    pub skip_blanks: bool,
    /// 跳过数值 0 单元格（默认关）。
    pub skip_zeros: bool,
    /// 跳过合计/小计行与表尾（默认开）。
    pub skip_totals: bool,
    /// 自动排除待转置列最右侧的合计列（默认开）。
    pub exclude_trailing_total_col: bool,
    /// 仅处理可见行（跳过筛选隐藏与手动隐藏行）。
    pub visible_only: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnpivotPreview {
    pub input_rows: usize,
    pub input_cols: usize,
    /// 输出数据行数（不含表头行）。
    pub output_rows: usize,
    /// 输出总列数（`id_cols.len() + 2`）。
    pub output_cols: usize,
    pub skipped_blanks: usize,
    pub skipped_zeros: usize,
    pub skipped_totals: usize,
    pub skipped_hidden: usize,
    /// 若自动排除了末尾合计列，记录被排除的列名。
    pub excluded_total_col: Option<String>,
    pub headers: Vec<String>,
    pub sample_rows: Vec<Vec<String>>,
    /// 结果单元格数是否超过协作房间单次新表上限。
    pub room_exceeds_limit: bool,
}

struct PreparedUnpivot {
    id_cols: Vec<(u32, String)>,
    unpivot_cols: Vec<(u32, String)>,
    attr_name: String,
    value_name: String,
    excluded_total_col: Option<String>,
    data_rows: Vec<u32>,
    skipped_totals: usize,
    skipped_hidden: usize,
}

fn prepare_unpivot(
    sh: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    req: &UnpivotRequest,
    ctl: &SplitControl,
) -> Result<PreparedUnpivot> {
    check_cancelled(ctl)?;
    let (c1, c2) = req.layout.cols;
    let col_map: HashMap<u32, String> = columns(sh, styles, sys, &req.layout)
        .into_iter()
        .map(|c| (c.col, column_display_name(c.col, &c.title)))
        .collect();
    let col_title = |col: u32| -> String {
        col_map
            .get(&col)
            .cloned()
            .unwrap_or_else(|| column_display_name(col, ""))
    };

    let mut id_seen = HashSet::new();
    let mut id_cols = Vec::with_capacity(req.id_cols.len());
    for &c in &req.id_cols {
        ensure!((c1..=c2).contains(&c), "标识列超出数据表范围");
        if id_seen.insert(c) {
            id_cols.push((c, col_title(c)));
        }
    }

    let mut unpivot_seen = HashSet::new();
    let mut unpivot_cols = Vec::with_capacity(req.unpivot_cols.len());
    for &c in &req.unpivot_cols {
        ensure!((c1..=c2).contains(&c), "待转置列超出数据表范围");
        ensure!(!id_seen.contains(&c), "同一列不能同时作为标识列和待转置列");
        if unpivot_seen.insert(c) {
            unpivot_cols.push((c, col_title(c)));
        }
    }
    ensure!(!unpivot_cols.is_empty(), "请至少保留 1 列待转置列");

    let mut excluded_total_col = None;
    if req.exclude_trailing_total_col && unpivot_cols.len() > 1 {
        if let Some((_, last_title)) = unpivot_cols.last()
            && is_total_column_title(last_title)
        {
            excluded_total_col = unpivot_cols.pop().map(|(_, t)| t);
        }
    }
    ensure!(!unpivot_cols.is_empty(), "排除合计列后没有待转置列，请检查列选择");

    let output_cols = id_cols.len() + 2;
    ensure!(output_cols <= MAX_OUTPUT_COLS, "输出列数超过工作表上限（{MAX_OUTPUT_COLS} 列）");

    let attr_name = if req.attr_name.trim().is_empty() {
        "项目".to_owned()
    } else {
        req.attr_name.trim().to_owned()
    };
    let value_name = if req.value_name.trim().is_empty() {
        "数值".to_owned()
    } else {
        req.value_name.trim().to_owned()
    };

    let (data_rows, skipped_totals, skipped_hidden) =
        collect_data_rows(sh, &req.layout, req.skip_totals, req.visible_only, ctl)?;
    ensure!(!data_rows.is_empty(), "表头下方没有可处理的数据行");

    Ok(PreparedUnpivot {
        id_cols,
        unpivot_cols,
        attr_name,
        value_name,
        excluded_total_col,
        data_rows,
        skipped_totals,
        skipped_hidden,
    })
}

/// 规划二维表转一维表（只读扫描，返回行列统计与前 5 行示例，不构建整张结果表）。
pub fn plan_unpivot(
    sh: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    req: &UnpivotRequest,
    ctl: &SplitControl,
) -> Result<UnpivotPreview> {
    let prep = prepare_unpivot(sh, styles, sys, req, ctl)?;
    let output_cols = prep.id_cols.len() + 2;
    let mut headers: Vec<String> = prep.id_cols.iter().map(|(_, t)| t.clone()).collect();
    headers.push(prep.attr_name.clone());
    headers.push(prep.value_name.clone());

    let mut output_rows = 0usize;
    let mut skipped_blanks = 0usize;
    let mut skipped_zeros = 0usize;
    let mut sample_rows = Vec::with_capacity(PREVIEW_SAMPLE_ROWS);

    for (idx, &row) in prep.data_rows.iter().enumerate() {
        if idx % CHECK_INTERVAL == 0 {
            check_cancelled(ctl)?;
        }
        for (ucol, uname) in &prep.unpivot_cols {
            let (sr, sc) = anchor(sh, row, *ucol);
            let cell = read_snapshot_cell(sh, sr, sc);
            if is_unpivot_blank(&cell) {
                if req.skip_blanks {
                    skipped_blanks += 1;
                    continue;
                }
            } else if req.skip_zeros && is_unpivot_zero(&cell, sh.style_of(sr, sc), styles) {
                skipped_zeros += 1;
                continue;
            }
            output_rows += 1;
            ensure!(
                output_rows < MAX_OUTPUT_ROWS,
                "转置后将产生超过 {MAX_OUTPUT_ROWS} 行（含表头），超出工作表最大行数限制；请减少待转置列或勾选跳过空白/0 值"
            );
            if sample_rows.len() < PREVIEW_SAMPLE_ROWS {
                let mut sample = Vec::with_capacity(output_cols);
                for &(icol, _) in &prep.id_cols {
                    let (ir, ic) = anchor(sh, row, icol);
                    let id_val = sh.value(ir, ic);
                    sample.push(format_cell_value_display(
                        &id_val,
                        sh.style_of(ir, ic),
                        styles,
                        sys,
                    ));
                }
                sample.push(uname.clone());
                sample.push(format_cell_value_display(
                    &cell.value,
                    sh.style_of(sr, sc),
                    styles,
                    sys,
                ));
                sample_rows.push(sample);
            }
        }
    }
    ensure!(output_rows > 0, "按当前筛选条件转置后没有数据行");
    let room_exceeds_limit =
        (output_rows + 1).saturating_mul(output_cols) > crate::room_tx::MAX_SHEET_TAB_CELLS;

    Ok(UnpivotPreview {
        input_rows: prep.data_rows.len(),
        input_cols: prep.id_cols.len() + prep.unpivot_cols.len(),
        output_rows,
        output_cols,
        skipped_blanks,
        skipped_zeros,
        skipped_totals: prep.skipped_totals,
        skipped_hidden: prep.skipped_hidden,
        excluded_total_col: prep.excluded_total_col,
        headers,
        sample_rows,
        room_exceeds_limit,
    })
}

/// 生成逆透视结果表。调用前若需保留动态图片公式，应先经 `prepare_source` 冻结图片编号。
pub fn build_unpivot_sheet(
    sh: &Sheet,
    styles: &mut StyleTable,
    sys: DateSystem,
    req: &UnpivotRequest,
    sheet_name: &str,
    ctl: &SplitControl,
) -> Result<(Sheet, UnpivotPreview)> {
    let prep = prepare_unpivot(sh, styles, sys, req, ctl)?;
    let output_cols = prep.id_cols.len() + 2;
    let mut headers: Vec<String> = prep.id_cols.iter().map(|(_, t)| t.clone()).collect();
    headers.push(prep.attr_name.clone());
    headers.push(prep.value_name.clone());

    let src_styles = styles.clone();
    let header_sid = intern_header_style(styles);
    let mut fmt_cache = FormatStyleCache::new();

    let hint = prep.data_rows.len().saturating_mul(prep.unpivot_cols.len()).min(262_144);
    let mut cells_builder = LoadedPagesBuilder::new(hint);
    let mut styles_builder = LoadedStylesBuilder::new(hint);
    let mut widths: Vec<f32> = headers
        .iter()
        .map(|h| excel_autofit_chars_styled(h, true, 0))
        .collect();

    for (c, title) in headers.iter().enumerate() {
        cells_builder.set(0, c as u32, text_cell(title.as_str()));
        styles_builder.set(CellRef::new(0, c as u32), header_sid);
    }

    let mut out_row = 1u32;
    let mut skipped_blanks = 0usize;
    let mut skipped_zeros = 0usize;
    let mut sample_rows = Vec::with_capacity(PREVIEW_SAMPLE_ROWS);

    for (idx, &row) in prep.data_rows.iter().enumerate() {
        if idx % CHECK_INTERVAL == 0 {
            check_cancelled(ctl)?;
        }
        // 预先读取本行所有标识列，避免同一源行被展开成几十列时重复查表。
        let id_cells: Vec<(Cell, u16)> = prep
            .id_cols
            .iter()
            .map(|&(icol, _)| {
                let (ir, ic) = anchor(sh, row, icol);
                let cell = read_snapshot_cell(sh, ir, ic);
                let sid = fmt_cache.format_only(&src_styles, styles, sh.style_of(ir, ic));
                (cell, sid)
            })
            .collect();

        for (ucol, uname) in &prep.unpivot_cols {
            let (sr, sc) = anchor(sh, row, *ucol);
            let val_cell = read_snapshot_cell(sh, sr, sc);
            let src_sid = sh.style_of(sr, sc);
            if is_unpivot_blank(&val_cell) {
                if req.skip_blanks {
                    skipped_blanks += 1;
                    continue;
                }
            } else if req.skip_zeros && is_unpivot_zero(&val_cell, src_sid, &src_styles) {
                skipped_zeros += 1;
                continue;
            }
            ensure!(
                (out_row as usize) < MAX_OUTPUT_ROWS,
                "转置后将产生超过 {MAX_OUTPUT_ROWS} 行（含表头），超出工作表最大行数限制；请减少待转置列或勾选跳过空白/0 值"
            );

            let collect_sample = sample_rows.len() < PREVIEW_SAMPLE_ROWS;
            let update_width = (out_row as usize) <= AUTOFIT_SAMPLE_ROWS;
            let mut sample = if collect_sample {
                Vec::with_capacity(output_cols)
            } else {
                Vec::new()
            };

            for (ci, (id_cell, id_sid)) in id_cells.iter().enumerate() {
                let c = ci as u32;
                if !matches!(id_cell.value, Value::Empty) || id_cell.formula.is_some() {
                    cells_builder.set(out_row, c, id_cell.clone());
                }
                if *id_sid != 0 {
                    styles_builder.set(CellRef::new(out_row, c), *id_sid);
                }
                if collect_sample || update_width {
                    let disp = format_cell_value_display(&id_cell.value, *id_sid, styles, sys);
                    if update_width && !disp.is_empty() {
                        widths[ci] = widths[ci].max(excel_autofit_chars_styled(&disp, false, 0));
                    }
                    if collect_sample {
                        sample.push(disp);
                    }
                }
            }

            let attr_col = prep.id_cols.len() as u32;
            cells_builder.set(out_row, attr_col, text_cell(uname.as_str()));
            if update_width {
                widths[attr_col as usize] =
                    widths[attr_col as usize].max(excel_autofit_chars_styled(uname, false, 0));
            }
            if collect_sample {
                sample.push(uname.clone());
            }

            let val_col = attr_col + 1;
            let val_sid = fmt_cache.format_only(&src_styles, styles, src_sid);
            if !matches!(val_cell.value, Value::Empty) || val_cell.formula.is_some() {
                cells_builder.set(out_row, val_col, val_cell.clone());
            }
            if val_sid != 0 {
                styles_builder.set(CellRef::new(out_row, val_col), val_sid);
            }
            if collect_sample || update_width {
                let disp = format_cell_value_display(&val_cell.value, val_sid, styles, sys);
                if update_width && !disp.is_empty() {
                    widths[val_col as usize] =
                        widths[val_col as usize].max(excel_autofit_chars_styled(&disp, false, 0));
                }
                if collect_sample {
                    sample.push(disp);
                }
            }

            if collect_sample {
                sample_rows.push(sample);
            }
            out_row += 1;
        }
    }

    let output_rows = (out_row - 1) as usize;
    ensure!(output_rows > 0, "按当前筛选条件转置后没有数据行");

    let mut out = Sheet::new(sanitize_sheet_name(sheet_name, "逆透视结果"));
    out.cells_mut().install_loaded_pages(cells_builder.finish());
    out.styles.install_loaded_pages(styles_builder.finish());
    out.cols.set_many(
        widths
            .into_iter()
            .enumerate()
            .map(|(c, chars)| (c as u32, col_width_to_px(chars + 1.5).clamp(72.0, 280.0))),
    );
    out.freeze = Some((1, 0));
    out.layout_dirty = true;
    out.freeze_dirty = true;
    out.styles_dirty = true;
    out.edited = true;

    let room_exceeds_limit =
        (output_rows + 1).saturating_mul(output_cols) > crate::room_tx::MAX_SHEET_TAB_CELLS;
    let preview = UnpivotPreview {
        input_rows: prep.data_rows.len(),
        input_cols: prep.id_cols.len() + prep.unpivot_cols.len(),
        output_rows,
        output_cols,
        skipped_blanks,
        skipped_zeros,
        skipped_totals: prep.skipped_totals,
        skipped_hidden: prep.skipped_hidden,
        excluded_total_col: prep.excluded_total_col,
        headers,
        sample_rows,
        room_exceeds_limit,
    };
    Ok((out, preview))
}

// ---------------------------------------------------------------------------
// Mode 2: 一维表转二维表（交叉表展开 / Pivot Expand）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AggFunc {
    #[default]
    Sum,
    Count,
    CountA,
    Average,
    Max,
    Min,
    JoinText,
    First,
}

impl AggFunc {
    pub const ALL: [Self; 8] = [
        Self::Sum,
        Self::Count,
        Self::CountA,
        Self::Average,
        Self::Max,
        Self::Min,
        Self::JoinText,
        Self::First,
    ];

    /// 可加聚合：行/列合计可直接写出实时 `=SUM(...)` 公式。
    pub fn is_additive(self) -> bool {
        matches!(self, Self::Sum | Self::Count | Self::CountA)
    }

    /// 聚合结果是否为数值（可搭配空值填 0、默认开合计）。
    pub fn is_numeric(self) -> bool {
        matches!(
            self,
            Self::Sum | Self::Count | Self::CountA | Self::Average | Self::Max | Self::Min
        )
    }

    /// 是否必须指定数值/内容列（`Count` 可按记录行数统计而不必指定数值列）。
    pub fn requires_value_col(self) -> bool {
        !matches!(self, Self::Count)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ColumnOrder {
    #[default]
    FirstSeen,
    ByName,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum BlankFill {
    #[default]
    Empty,
    Zero,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PivotExpandRequest {
    pub layout: SplitLayout,
    /// 1..=3 个行标签列。
    pub row_keys: Vec<u32>,
    /// 1 个列标题列（去重值成为横向表头）。
    pub col_field: u32,
    /// 数值/内容列（仅 `AggFunc::Count` 允许为 `None`）。
    pub value_field: Option<u32>,
    pub agg: AggFunc,
    /// `AggFunc::JoinText` 的拼接分隔符（默认 `"、"`）。
    pub join_sep: String,
    /// `AggFunc::JoinText` 是否去重（默认开）。
    pub join_dedup: bool,
    pub col_order: ColumnOrder,
    pub blank_fill: BlankFill,
    /// 在最右侧添加行合计/汇总列。
    pub add_row_total: bool,
    /// 在最底部添加列合计/汇总行。
    pub add_col_total: bool,
    /// 跳过合计/小计行与表尾（默认开）。
    pub skip_totals: bool,
    /// 仅处理可见行。
    pub visible_only: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PivotExpandPreview {
    pub input_rows: usize,
    pub row_groups: usize,
    pub col_groups: usize,
    /// 输出数据行数（含可选的列合计行，不含表头行）。
    pub output_rows: usize,
    /// 输出总列数（行标签列 + 展开列 + 可选行合计列）。
    pub output_cols: usize,
    pub non_empty_cells: usize,
    pub skipped_totals: usize,
    pub skipped_hidden: usize,
    pub non_numeric_values: usize,
    pub headers: Vec<String>,
    /// 预览里因超出列数上限被折叠的列数。
    pub truncated_cols: usize,
    pub sample_rows: Vec<Vec<String>>,
    pub room_exceeds_limit: bool,
}

#[derive(Clone)]
struct KeyCell {
    cell: Cell,
    src_style: u16,
    display: String,
}

#[derive(Clone)]
struct RowGroup {
    keys: Vec<KeyCell>,
}

#[derive(Clone)]
struct AggAcc {
    count_rows: u64,
    count_non_blank: u64,
    count_num: u64,
    sum: f64,
    sum_comp: f64,
    min: f64,
    max: f64,
    texts: Vec<String>,
    text_set: HashSet<String>,
    first: Option<(Cell, u16)>,
}

impl Default for AggAcc {
    fn default() -> Self {
        Self {
            count_rows: 0,
            count_non_blank: 0,
            count_num: 0,
            sum: 0.0,
            sum_comp: 0.0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            texts: Vec::new(),
            text_set: HashSet::new(),
            first: None,
        }
    }
}

impl AggAcc {
    fn push(
        &mut self,
        agg: AggFunc,
        cell: Option<&Cell>,
        src_style: u16,
        styles: &StyleTable,
        sys: DateSystem,
        join_dedup: bool,
        non_numeric: &mut usize,
    ) {
        self.count_rows += 1;
        let Some(cell) = cell else {
            return;
        };
        let blank = is_unpivot_blank(cell);
        if !blank {
            self.count_non_blank += 1;
        }
        match agg {
            AggFunc::Count | AggFunc::CountA => {}
            AggFunc::Sum | AggFunc::Average | AggFunc::Max | AggFunc::Min => {
                if blank {
                    return;
                }
                if let Value::Number(n) = cell.value
                    && n.is_finite()
                {
                    // Kahan 补偿求和，避免大批量小数累加误差。
                    let y = n - self.sum_comp;
                    let t = self.sum + y;
                    self.sum_comp = (t - self.sum) - y;
                    self.sum = t;
                    if n < self.min {
                        self.min = n;
                    }
                    if n > self.max {
                        self.max = n;
                    }
                    self.count_num += 1;
                } else {
                    *non_numeric += 1;
                }
            }
            AggFunc::JoinText => {
                if blank {
                    return;
                }
                let text = format_cell_value_display(&cell.value, src_style, styles, sys)
                    .trim()
                    .to_owned();
                if text.is_empty() {
                    return;
                }
                if !join_dedup || self.text_set.insert(text.clone()) {
                    self.texts.push(text);
                }
            }
            AggFunc::First => {
                if self.first.is_none() && !blank {
                    self.first = Some((cell.clone(), src_style));
                }
            }
        }
    }

    fn resolve(
        &self,
        agg: AggFunc,
        join_sep: &str,
        blank_fill: BlankFill,
        dominant_num_style: u16,
    ) -> Result<Option<(Cell, u16)>> {
        let zero_cell = || {
            if blank_fill == BlankFill::Zero && agg.is_numeric() {
                let sid = if matches!(agg, AggFunc::Count | AggFunc::CountA) {
                    0
                } else {
                    dominant_num_style
                };
                Some((Cell { value: Value::Number(0.0), formula: None }, sid))
            } else {
                None
            }
        };
        match agg {
            AggFunc::Sum => {
                if self.count_num > 0 {
                    Ok(Some((
                        Cell { value: Value::Number(clean_float(self.sum)), formula: None },
                        dominant_num_style,
                    )))
                } else {
                    Ok(zero_cell())
                }
            }
            AggFunc::Count => {
                if self.count_rows > 0 {
                    Ok(Some((
                        Cell { value: Value::Number(self.count_rows as f64), formula: None },
                        0,
                    )))
                } else {
                    Ok(zero_cell())
                }
            }
            AggFunc::CountA => {
                if self.count_non_blank > 0 {
                    Ok(Some((
                        Cell { value: Value::Number(self.count_non_blank as f64), formula: None },
                        0,
                    )))
                } else {
                    Ok(zero_cell())
                }
            }
            AggFunc::Average => {
                if self.count_num > 0 {
                    Ok(Some((
                        Cell {
                            value: Value::Number(clean_float(self.sum / self.count_num as f64)),
                            formula: None,
                        },
                        dominant_num_style,
                    )))
                } else {
                    Ok(zero_cell())
                }
            }
            AggFunc::Max => {
                if self.count_num > 0 {
                    Ok(Some((
                        Cell { value: Value::Number(clean_float(self.max)), formula: None },
                        dominant_num_style,
                    )))
                } else {
                    Ok(zero_cell())
                }
            }
            AggFunc::Min => {
                if self.count_num > 0 {
                    Ok(Some((
                        Cell { value: Value::Number(clean_float(self.min)), formula: None },
                        dominant_num_style,
                    )))
                } else {
                    Ok(zero_cell())
                }
            }
            AggFunc::JoinText => {
                if self.texts.is_empty() {
                    Ok(None)
                } else {
                    let joined = self.texts.join(join_sep);
                    ensure!(
                        joined.encode_utf16().count() <= MAX_CELL_UTF16_LEN,
                        "文本拼接结果超过单个单元格 {MAX_CELL_UTF16_LEN} 字符限制，请增加行标签列或改用其他汇总方式"
                    );
                    Ok(Some((text_cell(joined), 0)))
                }
            }
            AggFunc::First => Ok(self.first.clone()),
        }
    }

    fn numeric_total(&self, agg: AggFunc) -> f64 {
        match agg {
            AggFunc::Sum => clean_float(self.sum),
            AggFunc::Count => self.count_rows as f64,
            AggFunc::CountA => self.count_non_blank as f64,
            _ => 0.0,
        }
    }
}

struct PivotComputed {
    row_key_titles: Vec<String>,
    row_groups: Vec<RowGroup>,
    col_headers: Vec<String>,
    /// 只保留一套聚合桶，`order` 将输出列映射回采集列。
    order: Vec<usize>,
    cells: FxHashMap<(u32, u32), AggAcc>,
    row_totals: Vec<AggAcc>,
    col_totals: Vec<AggAcc>,
    grand_total: AggAcc,
    dominant_num_style: u16,
    input_rows: usize,
    skipped_totals: usize,
    skipped_hidden: usize,
    non_numeric_values: usize,
}

fn fills_missing(req: &PivotExpandRequest) -> bool {
    req.blank_fill == BlankFill::Zero && req.agg.is_numeric()
}

// All counts grow monotonically as distinct combinations arrive. Before accepting
// a new bucket, include the full projection for Zero, but only real slots for Empty.
fn check_expand_layout(req: &PivotExpandRequest, rows: usize, cols: usize, entries: usize) -> Result<()> {
    use crate::capacity::report_add;
    let keys = req.row_keys.len();
    let mut bytes = report_add::<((u32, u32), AggAcc)>(0, entries, 1)?;
    if fills_missing(req) {
        bytes = report_add::<(Cell, u16)>(bytes, rows, cols)?;
    } else {
        bytes = report_add::<(u32, u32)>(bytes, entries, 1)?;
        bytes = report_add::<(Cell, u16)>(bytes, entries, 1)?;
    }
    // Row labels, their lookup keys and final sheet cells.
    bytes = report_add::<RowGroup>(bytes, rows, 1)?;
    bytes = report_add::<(KeyCell, String)>(bytes, rows, keys)?;
    bytes = report_add::<(Cell, u16)>(bytes, rows, keys)?;
    if req.add_row_total {
        bytes = report_add::<(AggAcc, Cell, u16)>(bytes, rows, 1)?;
    }
    if req.add_col_total {
        bytes = report_add::<AggAcc>(bytes, cols, 1)?;
    }
    let titles = keys + cols + usize::from(req.add_row_total);
    report_add::<(Cell, u16)>(bytes, titles, 1 + usize::from(req.add_col_total))?;
    Ok(())
}

fn compute_pivot_expand(
    sh: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    req: &PivotExpandRequest,
    ctl: &SplitControl,
) -> Result<PivotComputed> {
    check_cancelled(ctl)?;
    let (c1, c2) = req.layout.cols;
    ensure!(!req.row_keys.is_empty(), "请至少选择 1 个行标签列");
    ensure!(
        req.row_keys.len() <= MAX_ROW_KEYS,
        "最多同时选择 {MAX_ROW_KEYS} 个行标签列"
    );
    let mut rk_seen = HashSet::new();
    for &c in &req.row_keys {
        ensure!((c1..=c2).contains(&c), "行标签列超出数据表范围");
        ensure!(rk_seen.insert(c), "行标签列不能重复选择");
    }
    ensure!((c1..=c2).contains(&req.col_field), "列标题列超出数据表范围");
    ensure!(
        !rk_seen.contains(&req.col_field),
        "列标题列不能与行标签列相同"
    );
    if req.agg.requires_value_col() {
        ensure!(req.value_field.is_some(), "当前汇总方式需要选择数值/内容列");
    }
    if let Some(vc) = req.value_field {
        ensure!((c1..=c2).contains(&vc), "数值/内容列超出数据表范围");
    }

    let col_map: HashMap<u32, String> = columns(sh, styles, sys, &req.layout)
        .into_iter()
        .map(|c| (c.col, column_display_name(c.col, &c.title)))
        .collect();
    let row_key_titles: Vec<String> = req
        .row_keys
        .iter()
        .map(|&c| {
            col_map
                .get(&c)
                .cloned()
                .unwrap_or_else(|| column_display_name(c, ""))
        })
        .collect();

    let (data_rows, skipped_totals, skipped_hidden) =
        collect_data_rows(sh, &req.layout, req.skip_totals, req.visible_only, ctl)?;
    ensure!(!data_rows.is_empty(), "表头下方没有可处理的数据行");

    let mut row_map: FxHashMap<Vec<String>, u32> = Default::default();
    let mut row_groups: Vec<RowGroup> = Vec::new();
    let mut col_map_idx: FxHashMap<Option<String>, u32> = Default::default();
    let mut col_keys: Vec<Option<String>> = Vec::new();
    let mut raw_cells: FxHashMap<(u32, u32), AggAcc> = Default::default();
    let mut row_totals: Vec<AggAcc> = Vec::new();
    let mut col_totals: Vec<AggAcc> = Vec::new();
    let mut grand_total = AggAcc::default();
    let mut non_numeric_values = 0usize;
    let mut num_style_counts: HashMap<u16, usize> = HashMap::new();

    for (idx, &row) in data_rows.iter().enumerate() {
        if idx % CHECK_INTERVAL == 0 {
            check_cancelled(ctl)?;
        }
        let mut rk_strings = Vec::with_capacity(req.row_keys.len());
        let mut rk_cells = Vec::with_capacity(req.row_keys.len());
        for &rcol in &req.row_keys {
            let (ar, ac) = anchor(sh, row, rcol);
            let cell = read_snapshot_cell(sh, ar, ac);
            let sid = sh.style_of(ar, ac);
            let disp = format_cell_value_display(&cell.value, sid, styles, sys)
                .trim()
                .to_owned();
            rk_strings.push(disp.clone());
            rk_cells.push(KeyCell {
                cell,
                src_style: sid,
                display: disp,
            });
        }

        let (cr, cc) = anchor(sh, row, req.col_field);
        let c_val = sh.value(cr, cc);
        let c_sid = sh.style_of(cr, cc);
        let c_label = format_cell_value_display(&c_val, c_sid, styles, sys)
            .trim()
            .to_owned();
        let c_key = (!c_label.is_empty()).then_some(c_label);

        let col_idx = match col_map_idx.get(&c_key) {
            Some(&i) => i,
            None => {
                ensure!(
                    col_keys.len() < MAX_PIVOT_COLUMNS,
                    "列标题列的不同取值超过 {MAX_PIVOT_COLUMNS} 个，可能误选了编号或金额列作为列标题"
                );
                let i = col_keys.len() as u32;
                col_map_idx.insert(c_key.clone(), i);
                col_keys.push(c_key);
                if req.add_col_total {
                    col_totals.push(AggAcc::default());
                }
                i
            }
        };

        let row_idx = match row_map.get(&rk_strings) {
            Some(&i) => i,
            None => {
                let next_rows = row_groups.len() + 1 + usize::from(req.add_col_total);
                ensure!(
                    next_rows < MAX_OUTPUT_ROWS,
                    "展开后的行数超过工作表上限（{MAX_OUTPUT_ROWS} 行）"
                );
                let i = row_groups.len() as u32;
                row_map.insert(rk_strings, i);
                row_groups.push(RowGroup { keys: rk_cells });
                if req.add_row_total {
                    row_totals.push(AggAcc::default());
                }
                i
            }
        };

        let (val_cell, val_sid) = match req.value_field {
            Some(vcol) => {
                let (vr, vc) = anchor(sh, row, vcol);
                let cell = read_snapshot_cell(sh, vr, vc);
                let sid = sh.style_of(vr, vc);
                if matches!(cell.value, Value::Number(_)) && !is_general_style(styles, sid) {
                    *num_style_counts.entry(sid).or_default() += 1;
                }
                (Some(cell), sid)
            }
            None => (None, 0),
        };

        let next = raw_cells.len() + 1;
        let acc = match raw_cells.entry((row_idx, col_idx)) {
            std::collections::hash_map::Entry::Occupied(old) => old.into_mut(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                check_expand_layout(req, row_groups.len(), col_keys.len(), next)?;
                slot.insert(AggAcc::default())
            }
        };
        acc.push(
            req.agg,
            val_cell.as_ref(),
            val_sid,
            styles,
            sys,
            req.join_dedup,
            &mut non_numeric_values,
        );
        if req.add_row_total {
            let mut ignore = 0usize;
            row_totals[row_idx as usize].push(
                req.agg,
                val_cell.as_ref(),
                val_sid,
                styles,
                sys,
                req.join_dedup,
                &mut ignore,
            );
        }
        if req.add_col_total {
            let mut ignore = 0usize;
            col_totals[col_idx as usize].push(
                req.agg,
                val_cell.as_ref(),
                val_sid,
                styles,
                sys,
                req.join_dedup,
                &mut ignore,
            );
        }
        if req.add_row_total && req.add_col_total {
            let mut ignore = 0usize;
            grand_total.push(
                req.agg,
                val_cell.as_ref(),
                val_sid,
                styles,
                sys,
                req.join_dedup,
                &mut ignore,
            );
        }
    }

    ensure!(
        !row_groups.is_empty() && !col_keys.is_empty(),
        "没有可展开的数据"
    );

    // 区分真正的空单元格 (`None`) 与字面文本 `"空白"` (`Some("空白")`)：
    // 若两者同时存在，为真正的空单元格列生成不与任何已有分类名冲突的表头。
    let non_blank_labels: HashSet<&str> = col_keys
        .iter()
        .filter_map(|k| k.as_deref())
        .collect();
    let blank_header = if !non_blank_labels.contains(BLANK_KEY_LABEL) {
        BLANK_KEY_LABEL.to_owned()
    } else if !non_blank_labels.contains("（空白）") {
        "（空白）".to_owned()
    } else {
        let mut n = 2usize;
        loop {
            let cand = format!("（空白）({n})");
            if !non_blank_labels.contains(cand.as_str()) {
                break cand;
            }
            n += 1;
        }
    };
    let col_headers: Vec<String> = col_keys
        .iter()
        .map(|k| match k {
            Some(s) => s.clone(),
            None => blank_header.clone(),
        })
        .collect();

    let total_cols =
        req.row_keys.len() + col_headers.len() + usize::from(req.add_row_total);
    ensure!(
        total_cols <= MAX_OUTPUT_COLS,
        "展开后总列数（{total_cols} 列）超过工作表上限（{MAX_OUTPUT_COLS} 列）"
    );

    // 按请求重排列顺序。
    let mut order: Vec<usize> = (0..col_headers.len()).collect();
    if req.col_order == ColumnOrder::ByName {
        order.sort_by(|&a, &b| natural_cmp(&col_headers[a], &col_headers[b]));
    }
    let ordered_headers: Vec<String> = order.iter().map(|&i| col_headers[i].clone()).collect();
    let ordered_col_totals: Vec<AggAcc> = if req.add_col_total {
        order.iter().map(|&i| col_totals[i].clone()).collect()
    } else {
        Vec::new()
    };

    // 选出最常用的非 General 数字格式作为数值聚合的默认数字格式。
    let dominant_num_style = num_style_counts
        .into_iter()
        .max_by_key(|&(sid, count)| (count, std::cmp::Reverse(sid)))
        .map_or(0, |(sid, _)| sid);

    Ok(PivotComputed {
        row_key_titles,
        row_groups,
        col_headers: ordered_headers,
        cells: raw_cells,
        order,
        row_totals,
        col_totals: ordered_col_totals,
        grand_total,
        dominant_num_style,
        input_rows: data_rows.len(),
        skipped_totals,
        skipped_hidden,
        non_numeric_values,
    })
}

fn build_pivot_preview(
    comp: &PivotComputed,
    styles: &StyleTable,
    sys: DateSystem,
    req: &PivotExpandRequest,
    ctl: &SplitControl,
) -> Result<PivotExpandPreview> {
    let total_label = if req.agg.is_additive() { "合计" } else { "汇总" };
    let rk_len = comp.row_key_titles.len();
    let full_output_cols = rk_len + comp.col_headers.len() + usize::from(req.add_row_total);
    let output_rows = comp.row_groups.len() + usize::from(req.add_col_total);

    let max_pivot_cols_in_preview = PREVIEW_SAMPLE_COLS
        .saturating_sub(rk_len + usize::from(req.add_row_total))
        .max(1);
    let shown_pivot_cols = comp.col_headers.len().min(max_pivot_cols_in_preview);
    let truncated_cols = comp.col_headers.len().saturating_sub(shown_pivot_cols);

    let mut headers = comp.row_key_titles.clone();
    headers.extend(comp.col_headers.iter().take(shown_pivot_cols).cloned());
    if req.add_row_total {
        headers.push(total_label.to_owned());
    }

    // 验证所有单元格（尤其是 JoinText）不超 32,767 字符限制并统计非空格数。
    let mut non_empty_cells = 0usize;
    for (i, acc) in comp.cells.values().enumerate() {
        if i % CHECK_INTERVAL == 0 {
            check_cancelled(ctl)?;
        }
        if acc
            .resolve(req.agg, &req.join_sep, BlankFill::Empty, comp.dominant_num_style)?
            .is_some()
        {
            non_empty_cells += 1;
        }
    }

    let mut sample_rows = Vec::with_capacity(PREVIEW_SAMPLE_ROWS + 1);
    for (r_idx, rg) in comp.row_groups.iter().take(PREVIEW_SAMPLE_ROWS).enumerate() {
        let mut line = Vec::with_capacity(headers.len());
        for k in &rg.keys {
            line.push(k.display.clone());
        }
        for c_idx in 0..shown_pivot_cols {
            let text = match comp.cells.get(&(r_idx as u32, comp.order[c_idx] as u32)) {
                Some(acc) => match acc.resolve(
                    req.agg,
                    &req.join_sep,
                    req.blank_fill,
                    comp.dominant_num_style,
                )? {
                    Some((cell, sid)) => format_cell_value_display(&cell.value, sid, styles, sys),
                    None => String::new(),
                },
                None if fills_missing(req) => {
                    let sid = if matches!(req.agg, AggFunc::Count | AggFunc::CountA) {
                        0
                    } else {
                        comp.dominant_num_style
                    };
                    format_cell_value_display(&Value::Number(0.0), sid, styles, sys)
                }
                None => String::new(),
            };
            line.push(text);
        }
        if req.add_row_total {
            let text = format_agg_preview_total(
                &comp.row_totals[r_idx],
                req,
                comp.dominant_num_style,
                styles,
                sys,
            )?;
            line.push(text);
        }
        sample_rows.push(line);
    }

    if req.add_col_total && comp.row_groups.len() <= PREVIEW_SAMPLE_ROWS {
        let mut line = Vec::with_capacity(headers.len());
        line.push(total_label.to_owned());
        for _ in 1..rk_len {
            line.push(String::new());
        }
        for c_idx in 0..shown_pivot_cols {
            line.push(format_agg_preview_total(
                &comp.col_totals[c_idx],
                req,
                comp.dominant_num_style,
                styles,
                sys,
            )?);
        }
        if req.add_row_total {
            line.push(format_agg_preview_total(
                &comp.grand_total,
                req,
                comp.dominant_num_style,
                styles,
                sys,
            )?);
        }
        sample_rows.push(line);
    }

    let room_exceeds_limit =
        (output_rows + 1).saturating_mul(full_output_cols) > crate::room_tx::MAX_SHEET_TAB_CELLS;

    Ok(PivotExpandPreview {
        input_rows: comp.input_rows,
        row_groups: comp.row_groups.len(),
        col_groups: comp.col_headers.len(),
        output_rows,
        output_cols: full_output_cols,
        non_empty_cells,
        skipped_totals: comp.skipped_totals,
        skipped_hidden: comp.skipped_hidden,
        non_numeric_values: comp.non_numeric_values,
        headers,
        truncated_cols,
        sample_rows,
        room_exceeds_limit,
    })
}

fn format_agg_preview_total(
    acc: &AggAcc,
    req: &PivotExpandRequest,
    dominant_num_style: u16,
    styles: &StyleTable,
    sys: DateSystem,
) -> Result<String> {
    if req.agg.is_additive() {
        let sid = if matches!(req.agg, AggFunc::Count | AggFunc::CountA) {
            0
        } else {
            dominant_num_style
        };
        Ok(format_cell_value_display(
            &Value::Number(acc.numeric_total(req.agg)),
            sid,
            styles,
            sys,
        ))
    } else {
        Ok(match acc.resolve(req.agg, &req.join_sep, BlankFill::Empty, dominant_num_style)? {
            Some((cell, sid)) => format_cell_value_display(&cell.value, sid, styles, sys),
            None => String::new(),
        })
    }
}

/// 规划一维表转二维表（只读扫描，返回分组规模与示例表格）。
pub fn plan_pivot_expand(
    sh: &Sheet,
    styles: &StyleTable,
    sys: DateSystem,
    req: &PivotExpandRequest,
    ctl: &SplitControl,
) -> Result<PivotExpandPreview> {
    let comp = compute_pivot_expand(sh, styles, sys, req, ctl)?;
    build_pivot_preview(&comp, styles, sys, req, ctl)
}

/// 生成交叉表展开结果工作表。
pub fn build_pivot_expand_sheet(
    sh: &Sheet,
    styles: &mut StyleTable,
    sys: DateSystem,
    req: &PivotExpandRequest,
    sheet_name: &str,
    ctl: &SplitControl,
) -> Result<(Sheet, PivotExpandPreview)> {
    let src_styles = styles.clone();
    let comp = compute_pivot_expand(sh, &src_styles, sys, req, ctl)?;
    let preview = build_pivot_preview(&comp, &src_styles, sys, req, ctl)?;

    let total_label = if req.agg.is_additive() { "合计" } else { "汇总" };
    let rk_len = comp.row_key_titles.len();
    let n_rows = comp.row_groups.len();
    let n_cols = comp.col_headers.len();
    let full_cols = rk_len + n_cols + usize::from(req.add_row_total);

    check_cancelled(ctl)?;
    let dense = fills_missing(req);
    // Preserve output order without constructing a second map of aggregation buckets.
    let mut occupied = if dense {
        Vec::new()
    } else {
        let mut col = vec![0u32; n_cols];
        for (dest, &src) in comp.order.iter().enumerate() { col[src] = dest as u32; }
        let mut positions: Vec<_> = comp.cells.keys().map(|&(r, c)| (r, col[c as usize])).collect();
        positions.sort_unstable();
        positions
    }.into_iter().peekable();
    check_cancelled(ctl)?;
    let header_sid = intern_header_style(styles);
    let mut fmt_cache = FormatStyleCache::new();
    let num_sid = if matches!(req.agg, AggFunc::Count | AggFunc::CountA) {
        0
    } else {
        fmt_cache.format_only(&src_styles, styles, comp.dominant_num_style)
    };
    let total_label_sid = intern_total_style(styles, None);
    let total_num_sid = intern_total_style(
        styles,
        (num_sid != 0).then(|| styles.get(num_sid).format.clone()),
    );

    let hint = (n_rows + 2).saturating_mul(full_cols).min(262_144);
    let mut cells_builder = LoadedPagesBuilder::new(hint);
    let mut styles_builder = LoadedStylesBuilder::new(hint);
    let mut widths = vec![0.0f32; full_cols];

    // 表头行
    for (i, title) in comp.row_key_titles.iter().enumerate() {
        cells_builder.set(0, i as u32, text_cell(title.as_str()));
        styles_builder.set(CellRef::new(0, i as u32), header_sid);
        widths[i] = widths[i].max(excel_autofit_chars_styled(title, true, 0));
    }
    for (i, title) in comp.col_headers.iter().enumerate() {
        let c = rk_len + i;
        cells_builder.set(0, c as u32, text_cell(title.as_str()));
        styles_builder.set(CellRef::new(0, c as u32), header_sid);
        widths[c] = widths[c].max(excel_autofit_chars_styled(title, true, 0));
    }
    if req.add_row_total {
        let tc = rk_len + n_cols;
        cells_builder.set(0, tc as u32, text_cell(total_label));
        styles_builder.set(CellRef::new(0, tc as u32), header_sid);
        widths[tc] = widths[tc].max(excel_autofit_chars_styled(total_label, true, 0));
    }

    let first_data_col_lbl = col_label(rk_len as u32);
    let last_data_col_lbl = col_label((rk_len + n_cols - 1) as u32);

    // 数据行
    for (r_idx, rg) in comp.row_groups.iter().enumerate() {
        if r_idx % CHECK_INTERVAL == 0 {
            check_cancelled(ctl)?;
        }
        let out_row = r_idx as u32 + 1;
        let update_width = r_idx < AUTOFIT_SAMPLE_ROWS;

        for (ki, kc) in rg.keys.iter().enumerate() {
            let sid = fmt_cache.format_only(&src_styles, styles, kc.src_style);
            if !matches!(kc.cell.value, Value::Empty) || kc.cell.formula.is_some() {
                cells_builder.set(out_row, ki as u32, kc.cell.clone());
            }
            if sid != 0 {
                styles_builder.set(CellRef::new(out_row, ki as u32), sid);
            }
            if update_width && !kc.display.is_empty() {
                widths[ki] = widths[ki].max(excel_autofit_chars_styled(&kc.display, false, 0));
            }
        }

        check_cancelled(ctl)?;
        let mut next = 0;
        loop {
            let c_idx = if dense {
                if next == n_cols { break; }
                next += 1;
                next - 1
            } else if let Some((_, c)) = occupied.next_if(|&(r, _)| r == r_idx as u32) {
                c as usize
            } else {
                break;
            };
            let col = (rk_len + c_idx) as u32;
            #[cfg(test)]
            crate::capacity::expansion_cost::add("expand.visits", 1);
            let resolved = match comp.cells.get(&(r_idx as u32, comp.order[c_idx] as u32)) {
                Some(acc) => {
                    acc.resolve(req.agg, &req.join_sep, req.blank_fill, comp.dominant_num_style)?
                }
                None if dense => {
                    Some((Cell { value: Value::Number(0.0), formula: None }, comp.dominant_num_style))
                }
                None => None,
            };
            if let Some((cell, raw_sid)) = resolved {
                let sid = if matches!(req.agg, AggFunc::Count | AggFunc::CountA) {
                    0
                } else {
                    fmt_cache.format_only(&src_styles, styles, raw_sid)
                };
                #[cfg(test)]
                crate::capacity::expansion_cost::add("expand.writes", 1);
                cells_builder.set(out_row, col, cell.clone());
                if sid != 0 {
                    styles_builder.set(CellRef::new(out_row, col), sid);
                }
                if update_width {
                    let disp = format_cell_value_display(&cell.value, sid, styles, sys);
                    if !disp.is_empty() {
                        widths[col as usize] =
                            widths[col as usize].max(excel_autofit_chars_styled(&disp, false, 0));
                    }
                }
            }
        }

        if req.add_row_total {
            let tc = (rk_len + n_cols) as u32;
            let acc = &comp.row_totals[r_idx];
            if req.agg.is_additive() {
                let r1 = out_row + 1;
                let total_val = acc.numeric_total(req.agg);
                let formula = format!("=SUM({first_data_col_lbl}{r1}:{last_data_col_lbl}{r1})");
                cells_builder.set(
                    out_row,
                    tc,
                    Cell {
                        value: Value::Number(total_val),
                        formula: Some(formula.into()),
                    },
                );
                styles_builder.set(CellRef::new(out_row, tc), total_num_sid);
                if update_width {
                    let disp =
                        format_cell_value_display(&Value::Number(total_val), total_num_sid, styles, sys);
                    widths[tc as usize] =
                        widths[tc as usize].max(excel_autofit_chars_styled(&disp, true, 0));
                }
            } else {
                if let Some((cell, raw_sid)) =
                    acc.resolve(req.agg, &req.join_sep, BlankFill::Empty, comp.dominant_num_style)?
                {
                    let sid = if req.agg == AggFunc::First {
                        let base = fmt_cache.format_only(&src_styles, styles, raw_sid);
                        intern_total_style(
                            styles,
                            (base != 0).then(|| styles.get(base).format.clone()),
                        )
                    } else if req.agg.is_numeric() {
                        total_num_sid
                    } else {
                        total_label_sid
                    };
                    cells_builder.set(out_row, tc, cell.clone());
                    styles_builder.set(CellRef::new(out_row, tc), sid);
                    if update_width {
                        let disp = format_cell_value_display(&cell.value, sid, styles, sys);
                        widths[tc as usize] =
                            widths[tc as usize].max(excel_autofit_chars_styled(&disp, true, 0));
                    }
                } else {
                    styles_builder.set(CellRef::new(out_row, tc), total_label_sid);
                }
            }
        }
    }

    // 列合计/汇总行
    if req.add_col_total {
        let tot_row = n_rows as u32 + 1;
        let last_r1 = n_rows + 1;
        cells_builder.set(tot_row, 0, text_cell(total_label));
        for ki in 0..rk_len {
            styles_builder.set(CellRef::new(tot_row, ki as u32), total_label_sid);
        }
        widths[0] = widths[0].max(excel_autofit_chars_styled(total_label, true, 0));

        for c_idx in 0..n_cols {
            let col = (rk_len + c_idx) as u32;
            let acc = &comp.col_totals[c_idx];
            if req.agg.is_additive() {
                let cl = col_label(col);
                let total_val = acc.numeric_total(req.agg);
                let formula = format!("=SUM({cl}2:{cl}{last_r1})");
                cells_builder.set(
                    tot_row,
                    col,
                    Cell {
                        value: Value::Number(total_val),
                        formula: Some(formula.into()),
                    },
                );
                styles_builder.set(CellRef::new(tot_row, col), total_num_sid);
                let disp = format_cell_value_display(
                    &Value::Number(total_val),
                    total_num_sid,
                    styles,
                    sys,
                );
                widths[col as usize] =
                    widths[col as usize].max(excel_autofit_chars_styled(&disp, true, 0));
            } else if let Some((cell, raw_sid)) =
                acc.resolve(req.agg, &req.join_sep, BlankFill::Empty, comp.dominant_num_style)?
            {
                let sid = if req.agg == AggFunc::First {
                    let base = fmt_cache.format_only(&src_styles, styles, raw_sid);
                    intern_total_style(
                        styles,
                        (base != 0).then(|| styles.get(base).format.clone()),
                    )
                } else if req.agg.is_numeric() {
                    total_num_sid
                } else {
                    total_label_sid
                };
                cells_builder.set(tot_row, col, cell.clone());
                styles_builder.set(CellRef::new(tot_row, col), sid);
                let disp = format_cell_value_display(&cell.value, sid, styles, sys);
                widths[col as usize] =
                    widths[col as usize].max(excel_autofit_chars_styled(&disp, true, 0));
            } else {
                styles_builder.set(CellRef::new(tot_row, col), total_label_sid);
            }
        }

        if req.add_row_total {
            let tc = (rk_len + n_cols) as u32;
            if req.agg.is_additive() {
                let cl = col_label(tc);
                let grand_val = comp.grand_total.numeric_total(req.agg);
                let formula = format!("=SUM({cl}2:{cl}{last_r1})");
                cells_builder.set(
                    tot_row,
                    tc,
                    Cell {
                        value: Value::Number(grand_val),
                        formula: Some(formula.into()),
                    },
                );
                styles_builder.set(CellRef::new(tot_row, tc), total_num_sid);
                let disp = format_cell_value_display(
                    &Value::Number(grand_val),
                    total_num_sid,
                    styles,
                    sys,
                );
                widths[tc as usize] =
                    widths[tc as usize].max(excel_autofit_chars_styled(&disp, true, 0));
            } else if let Some((cell, raw_sid)) = comp.grand_total.resolve(
                req.agg,
                &req.join_sep,
                BlankFill::Empty,
                comp.dominant_num_style,
            )? {
                let sid = if req.agg == AggFunc::First {
                    let base = fmt_cache.format_only(&src_styles, styles, raw_sid);
                    intern_total_style(
                        styles,
                        (base != 0).then(|| styles.get(base).format.clone()),
                    )
                } else if req.agg.is_numeric() {
                    total_num_sid
                } else {
                    total_label_sid
                };
                cells_builder.set(tot_row, tc, cell.clone());
                styles_builder.set(CellRef::new(tot_row, tc), sid);
                let disp = format_cell_value_display(&cell.value, sid, styles, sys);
                widths[tc as usize] =
                    widths[tc as usize].max(excel_autofit_chars_styled(&disp, true, 0));
            } else {
                styles_builder.set(CellRef::new(tot_row, tc), total_label_sid);
            }
        }
    }

    let mut out = Sheet::new(sanitize_sheet_name(sheet_name, "交叉表结果"));
    out.cells_mut().install_loaded_pages(cells_builder.finish());
    out.styles.install_loaded_pages(styles_builder.finish());
    out.cols.set_many(
        widths
            .into_iter()
            .enumerate()
            .map(|(c, chars)| (c as u32, col_width_to_px(chars + 1.5).clamp(72.0, 280.0))),
    );
    out.freeze = Some((1, 0));
    out.layout_dirty = true;
    out.freeze_dirty = true;
    out.styles_dirty = true;
    out.edited = true;

    Ok((out, preview))
}

// ---------------------------------------------------------------------------
// 统一后台快照入口
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ReshapeRequest {
    Unpivot(UnpivotRequest),
    PivotExpand(PivotExpandRequest),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReshapePreview {
    Unpivot(UnpivotPreview),
    PivotExpand(PivotExpandPreview),
}

impl ReshapePreview {
    pub fn room_exceeds_limit(&self) -> bool {
        match self {
            Self::Unpivot(p) => p.room_exceeds_limit,
            Self::PivotExpand(p) => p.room_exceeds_limit,
        }
    }
}

pub struct BuiltReshape {
    pub sheet: Sheet,
    pub styles: StyleTable,
    pub images: crate::cell_images::Assets,
    pub preview: ReshapePreview,
}

/// 在后台线程快照上规划预览（需要时先重算待处理公式）。
pub fn plan_on_snapshot(
    book: Workbook,
    sheet_index: usize,
    recalc: bool,
    req: &ReshapeRequest,
    ctl: &SplitControl,
) -> Result<ReshapePreview> {
    ensure!(sheet_index < book.sheets.len(), "所选工作表已被删除");
    // 与生成结果时用同一份冻结过图片的源表，预览的行数才会和结果一致。
    let (book, source) = prepare_source(book, sheet_index, recalc);
    check_cancelled(ctl)?;
    let sh = &source;
    match req {
        ReshapeRequest::Unpivot(r) => {
            plan_unpivot(sh, &book.styles, book.date_system, r, ctl).map(ReshapePreview::Unpivot)
        }
        ReshapeRequest::PivotExpand(r) => {
            plan_pivot_expand(sh, &book.styles, book.date_system, r, ctl)
                .map(ReshapePreview::PivotExpand)
        }
    }
}

/// 在后台线程快照上生成结果表（自动重算并冻结图片公式；协作模式下检查房间上限）。
pub fn build_on_snapshot(
    book: Workbook,
    sheet_index: usize,
    recalc: bool,
    room: bool,
    req: &ReshapeRequest,
    sheet_name: &str,
    ctl: &SplitControl,
) -> Result<BuiltReshape> {
    ensure!(sheet_index < book.sheets.len(), "所选工作表已被删除");
    let (mut book, source) = prepare_source(book, sheet_index, recalc);
    check_cancelled(ctl)?;
    let (sheet, preview) = match req {
        ReshapeRequest::Unpivot(r) => {
            let (sh, p) =
                build_unpivot_sheet(&source, &mut book.styles, book.date_system, r, sheet_name, ctl)?;
            (sh, ReshapePreview::Unpivot(p))
        }
        ReshapeRequest::PivotExpand(r) => {
            let (sh, p) = build_pivot_expand_sheet(
                &source,
                &mut book.styles,
                book.date_system,
                r,
                sheet_name,
                ctl,
            )?;
            (sh, ReshapePreview::PivotExpand(p))
        }
    };
    let sheet = if room {
        let mut sheets = crate::room_tx::prepare_sheets_for_room(vec![sheet])?;
        sheets.pop().ok_or_else(|| anyhow::anyhow!("未能生成结果表"))?
    } else {
        sheet
    };
    Ok(BuiltReshape {
        sheet,
        styles: book.styles,
        images: book.cell_images,
        preview,
    })
}

/// 在后台线程快照上直接生成独立的新工作簿，完整保留日期体系、用到的样式与图片资产。
pub fn build_new_workbook(
    book: Workbook,
    sheet_index: usize,
    recalc: bool,
    req: &ReshapeRequest,
    sheet_name: &str,
    draft_title: String,
    ctl: &SplitControl,
) -> Result<(Workbook, ReshapePreview)> {
    ensure!(sheet_index < book.sheets.len(), "所选工作表已被删除");
    let (mut book, source) = prepare_source(book, sheet_index, recalc);
    check_cancelled(ctl)?;
    let (sheet, preview) = match req {
        ReshapeRequest::Unpivot(r) => {
            let (sh, p) =
                build_unpivot_sheet(&source, &mut book.styles, book.date_system, r, sheet_name, ctl)?;
            (sh, ReshapePreview::Unpivot(p))
        }
        ReshapeRequest::PivotExpand(r) => {
            let (sh, p) = build_pivot_expand_sheet(
                &source,
                &mut book.styles,
                book.date_system,
                r,
                sheet_name,
                ctl,
            )?;
            (sh, ReshapePreview::PivotExpand(p))
        }
    };
    let mut out = detached_workbook(&book, vec![sheet]);
    out.draft_title = Some(draft_title);
    Ok((out, preview))
}

// ---------------------------------------------------------------------------
// 内部辅助函数
// ---------------------------------------------------------------------------

fn check_cancelled(ctl: &SplitControl) -> Result<()> {
    ensure!(!ctl.is_cancelled(), "已取消转换");
    Ok(())
}

/// 清理结果表名：剔除首尾单引号、替换 Excel 禁止字符 `[]:*?/\` 与控制字符，并截断到 31 字符。
fn sanitize_sheet_name(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim().trim_matches('\'').trim();
    let candidate = if trimmed.is_empty() { fallback } else { trimmed };
    let mut taken = HashSet::new();
    let name = crate::wps_data::unique_sheet_name(candidate, &mut taken);
    let cleaned = name.trim().trim_matches('\'').trim();
    if cleaned.is_empty() {
        fallback.to_owned()
    } else {
        cleaned.to_owned()
    }
}

fn read_snapshot_cell(sh: &Sheet, row: u32, col: u32) -> Cell {
    match sh.get_view(row, col) {
        Some(view) => {
            let formula = view
                .formula_cow()
                .filter(|f| is_image_formula(f))
                .map(|f| (*f).into());
            Cell {
                value: view.value_owned(),
                formula,
            }
        }
        None => Cell::default(),
    }
}

fn is_unpivot_blank(cell: &Cell) -> bool {
    if cell.formula.as_deref().is_some_and(is_image_formula) {
        return false;
    }
    is_blank(&cell.value)
}

fn is_unpivot_zero(cell: &Cell, style_id: u16, styles: &StyleTable) -> bool {
    if cell.formula.as_deref().is_some_and(is_image_formula) {
        return false;
    }
    matches!(cell.value, Value::Number(n) if n == 0.0)
        && !is_calendar_format(&styles.get(style_id).format)
}

fn is_general_style(styles: &StyleTable, id: u16) -> bool {
    if id == 0 {
        return true;
    }
    let f = &styles.get(id).format;
    f.is_empty() || f.eq_ignore_ascii_case("General")
}

struct FormatStyleCache {
    map: HashMap<u16, u16>,
}

impl FormatStyleCache {
    fn new() -> Self {
        Self { map: HashMap::new() }
    }

    fn format_only(&mut self, src: &StyleTable, dst: &mut StyleTable, src_id: u16) -> u16 {
        if src_id == 0 {
            return 0;
        }
        if let Some(&mapped) = self.map.get(&src_id) {
            return mapped;
        }
        let quote = src.quote_of(src_id);
        let fmt = src.get(src_id).format.clone();
        let mapped = if (fmt.is_empty() || fmt.eq_ignore_ascii_case("General")) && !quote {
            0
        } else {
            let style = CellStyle {
                format: fmt,
                ..Default::default()
            };
            if quote {
                dst.intern_with_quote(style, true)
            } else {
                dst.intern(style)
            }
        };
        self.map.insert(src_id, mapped);
        mapped
    }
}

fn intern_header_style(styles: &mut StyleTable) -> u16 {
    let mut border = [Border::default(); 4];
    border[crate::style::BorderSide::Bottom.idx()] = Border {
        style: 1,
        color: [208, 213, 221],
    };
    styles.intern(CellStyle {
        bold: true,
        fill: Some([242, 244, 247]),
        border,
        ..Default::default()
    })
}

fn intern_total_style(styles: &mut StyleTable, format: Option<String>) -> u16 {
    let mut border = [Border::default(); 4];
    border[crate::style::BorderSide::Top.idx()] = Border {
        style: 1,
        color: [208, 213, 221],
    };
    styles.intern(CellStyle {
        bold: true,
        fill: Some([247, 249, 252]),
        border,
        format: format.unwrap_or_default(),
        ..Default::default()
    })
}

/// 扫描源表数据行，按需过滤空行、隐藏行、合计/小计行及表尾。
fn collect_data_rows(
    sh: &Sheet,
    layout: &SplitLayout,
    skip_totals: bool,
    visible_only: bool,
    ctl: &SplitControl,
) -> Result<(Vec<u32>, usize, usize)> {
    let (c1, c2) = layout.cols;
    let first = layout.first_data_row();
    let footer = skip_totals.then(|| detect_footer(sh, layout)).flatten();
    let mut skipped_totals = 0usize;
    let mut skipped_hidden = 0usize;
    let body_last = match footer {
        Some((f0, f1)) if f0 > first => {
            // 统计表尾里实际有内容的行数。
            let mut f_rows: Vec<u32> = sh
                .iter_rect_views((f0, c1, f1, c2))
                .filter(|(_, v)| !view_is_blank(v))
                .map(|(p, _)| p.row)
                .collect();
            f_rows.dedup();
            skipped_totals += f_rows.len();
            f0 - 1
        }
        _ => layout.rows.1,
    };

    if first > body_last {
        return Ok((Vec::new(), skipped_totals, skipped_hidden));
    }

    let mut data_rows = Vec::new();
    let mut cur_row = u32::MAX;
    let mut filled = false;
    let mut is_total = false;
    let mut row_counter = 0usize;

    let close_row = |row: u32,
                     filled: bool,
                     is_total: bool,
                     data_rows: &mut Vec<u32>,
                     skipped_totals: &mut usize,
                     skipped_hidden: &mut usize| {
        if !filled {
            return;
        }
        if visible_only
            && (sh.hidden_rows.contains(&row) || sh.hidden_rows_user.contains(&row))
        {
            *skipped_hidden += 1;
        } else if is_total {
            *skipped_totals += 1;
        } else {
            data_rows.push(row);
        }
    };

    for (p, view) in sh.iter_rect_views((first, c1, body_last, c2)) {
        if p.row != cur_row {
            close_row(
                cur_row,
                filled,
                is_total,
                &mut data_rows,
                &mut skipped_totals,
                &mut skipped_hidden,
            );
            cur_row = p.row;
            filled = false;
            is_total = false;
            row_counter += 1;
            if row_counter % CHECK_INTERVAL == 0 {
                check_cancelled(ctl)?;
            }
        } else if filled && !is_total {
            continue;
        }
        if view_is_blank(&view) {
            continue;
        }
        if !filled {
            filled = true;
            is_total = skip_totals
                && (view.as_str().is_some_and(is_total_label)
                    || is_column_total(&view, p.row));
        } else if !fits_total_row(&view) {
            is_total = false;
        }
    }
    close_row(
        cur_row,
        filled,
        is_total,
        &mut data_rows,
        &mut skipped_totals,
        &mut skipped_hidden,
    );

    Ok((data_rows, skipped_totals, skipped_hidden))
}

fn is_total_label(text: &str) -> bool {
    let text = text.trim().trim_end_matches(['：', ':']).trim_end();
    if text.is_empty() || text.len() > 96 || !text.ends_with(['计', '总', 'l', 'L']) {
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

fn is_column_total(view: &CellView<'_>, row: u32) -> bool {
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

fn clean_float(v: f64) -> f64 {
    if !v.is_finite() {
        return v;
    }
    if v == 0.0 {
        return 0.0;
    }
    if v.abs() < 1e11 {
        let rounded = (v * 1e9).round() / 1e9;
        if (v - rounded).abs() <= v.abs().max(1.0) * 1e-12 {
            return if rounded == 0.0 { 0.0 } else { rounded };
        }
    }
    v
}

/// 自然排序：让 `"1月" < "2月" < "10月"`、`"Q1" < "Q2" < "Q10"` 更符合报表阅读习惯。
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let mut ia = a.char_indices().peekable();
    let mut ib = b.char_indices().peekable();
    loop {
        match (ia.peek(), ib.peek()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&(sa, ca)), Some(&(sb, cb)))
                if ca.is_ascii_digit() && cb.is_ascii_digit() =>
            {
                let mut ea = sa;
                while let Some(&(idx, ch)) = ia.peek() {
                    if ch.is_ascii_digit() {
                        ea = idx + ch.len_utf8();
                        ia.next();
                    } else {
                        break;
                    }
                }
                let mut eb = sb;
                while let Some(&(idx, ch)) = ib.peek() {
                    if ch.is_ascii_digit() {
                        eb = idx + ch.len_utf8();
                        ib.next();
                    } else {
                        break;
                    }
                }
                let na = a[sa..ea].trim_start_matches('0');
                let nb = b[sb..eb].trim_start_matches('0');
                let cmp = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb));
                if cmp != Ordering::Equal {
                    return cmp;
                }
            }
            (Some(&(_, ca)), Some(&(_, cb))) => {
                ia.next();
                ib.next();
                let cmp = ca
                    .to_lowercase()
                    .cmp(cb.to_lowercase())
                    .then_with(|| ca.cmp(&cb));
                if cmp != Ordering::Equal {
                    return cmp;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sheet_split::detect_layout;

    fn cell(text: &str) -> Cell {
        let value = match text.strip_prefix('\'') {
            Some(t) => Value::text(t),
            None => text
                .parse::<f64>()
                .map_or_else(|_| Value::text(text), Value::Number),
        };
        Cell {
            value,
            formula: None,
        }
    }

    fn make_sheet(name: &str, rows: &[&[&str]]) -> Sheet {
        let mut sh = Sheet::new(name);
        for (r, row) in rows.iter().enumerate() {
            for (c, text) in row.iter().enumerate().filter(|(_, t)| !t.is_empty()) {
                sh.set(r as u32, c as u32, cell(text));
            }
        }
        sh
    }

    fn row_display(sh: &Sheet, styles: &StyleTable, sys: DateSystem, row: u32) -> Vec<String> {
        let last = sh.used_bounds().map_or(0, |b| b.3);
        (0..=last)
            .map(|c| crate::style::format_cell_display(sh, styles, sys, row, c))
            .collect()
    }

    #[test]
    fn unpivot_basic_multi_id_and_smart_defaults() {
        let sh = make_sheet(
            "月度销售",
            &[
                &["部门", "产品", "1月", "2月", "3月", "合计"],
                &["市场", "A", "100", "200", "300", "600"],
                &["市场", "B", "150", "", "250", "400"],
                &["研发", "A", "0", "90", "100", "190"],
                &["合计", "", "250", "290", "650", "1190"],
            ],
        );
        let mut styles = StyleTable::new();
        let layout = detect_layout(&sh, (0, 0)).unwrap();
        let profiles = analyze_columns(&sh, &styles, DateSystem::D1900, &layout);
        assert_eq!(suggest_unpivot_id_columns(&profiles), vec![0, 1]);
        assert_eq!(trailing_total_column(&profiles), Some(5));

        let req = UnpivotRequest {
            layout,
            id_cols: vec![0, 1],
            unpivot_cols: vec![2, 3, 4, 5],
            attr_name: "月份".into(),
            value_name: "金额".into(),
            skip_blanks: true,
            skip_zeros: false,
            skip_totals: true,
            exclude_trailing_total_col: true,
            visible_only: false,
        };
        let ctl = SplitControl::default();
        let preview = plan_unpivot(&sh, &styles, DateSystem::D1900, &req, &ctl).unwrap();
        assert_eq!(preview.input_rows, 3);
        assert_eq!(preview.output_rows, 8);
        assert_eq!(preview.output_cols, 4);
        assert_eq!(preview.skipped_blanks, 1);
        assert_eq!(preview.skipped_zeros, 0);
        assert_eq!(preview.skipped_totals, 1);
        assert_eq!(preview.excluded_total_col.as_deref(), Some("合计"));
        assert_eq!(preview.headers, ["部门", "产品", "月份", "金额"]);
        assert_eq!(preview.sample_rows.len(), 5);

        let (out, built_prev) =
            build_unpivot_sheet(&sh, &mut styles, DateSystem::D1900, &req, "逆透视", &ctl)
                .unwrap();
        assert_eq!(built_prev.output_rows, 8);
        assert_eq!(
            row_display(&out, &styles, DateSystem::D1900, 0),
            ["部门", "产品", "月份", "金额"]
        );
        assert_eq!(
            row_display(&out, &styles, DateSystem::D1900, 1),
            ["市场", "A", "1月", "100"]
        );
        assert_eq!(
            row_display(&out, &styles, DateSystem::D1900, 5),
            ["市场", "B", "3月", "250"]
        );
        assert_eq!(
            row_display(&out, &styles, DateSystem::D1900, 6),
            ["研发", "A", "1月", "0"]
        );
        assert_eq!(out.freeze, Some((1, 0)));
        assert!(out.layout_dirty && out.freeze_dirty);
    }

    #[test]
    fn unpivot_skips_zeros_hidden_subtotals_and_preserves_merges_formats_and_images() {
        let mut sh = make_sheet(
            "资产",
            &[
                &["部门", "员工", "入职日期", "奖金", "照片"],
                &["市场", "张三", "45000", "0", "头像1"],
                &["", "李四", "45001", "500", ""],
                &["市场小计", "", "", "500", ""],
                &["研发", "王五", "45002", "800", ""],
            ],
        );
        sh.merges.push((1, 0, 2, 0));
        sh.hidden_rows.insert(4);

        let mut wb = Workbook::new_blank();
        let date_sid = wb.styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let money_sid = wb.styles.intern(CellStyle {
            format: "¥#,##0.00".into(),
            ..Default::default()
        });
        sh.set_style(1, 2, date_sid);
        sh.set_style(2, 2, date_sid);
        sh.set_style(1, 3, money_sid);
        sh.set_style(2, 3, money_sid);
        sh.set(
            1,
            4,
            Cell {
                value: Value::text("头像1"),
                formula: Some("_xlfn.DISPIMG(B2,1)".into()),
            },
        );
        wb.cell_images.insert(
            "张三".into(),
            crate::cell_images::CellImage {
                data: std::sync::Arc::new(vec![9, 8, 7]),
                alt: "头像1".into(),
                ext: "png".into(),
                width: 10,
                height: 10,
            },
        );
        wb.sheets[0] = sh;

        let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
        let req = ReshapeRequest::Unpivot(UnpivotRequest {
            layout,
            id_cols: vec![0, 1],
            unpivot_cols: vec![2, 3, 4],
            attr_name: "字段".into(),
            value_name: "内容".into(),
            skip_blanks: true,
            skip_zeros: true,
            skip_totals: true,
            exclude_trailing_total_col: false,
            visible_only: true,
        });
        let ctl = SplitControl::default();
        let built = build_on_snapshot(wb, 0, false, false, &req, "逆透视", &ctl).unwrap();
        let ReshapePreview::Unpivot(prev) = &built.preview else {
            panic!("expected unpivot preview");
        };
        // Row 1: date(kept), 0(skipped), image(kept) -> 2
        // Row 2: date(kept), 500(kept), blank(skipped) -> 2
        // Row 3: subtotal(skipped), Row 4: hidden(skipped)
        assert_eq!(prev.output_rows, 4);
        assert_eq!(prev.skipped_zeros, 1);
        assert_eq!(prev.skipped_blanks, 1);
        assert_eq!(prev.skipped_totals, 1);
        assert_eq!(prev.skipped_hidden, 1);

        let out = &built.sheet;
        // Row 1: 张三 / 入职日期 -> formatted as date
        assert_eq!(
            crate::style::format_cell_display(out, &built.styles, DateSystem::D1900, 1, 3),
            "2023-03-15"
        );
        // Row 2: 张三 / 照片 -> frozen DISPIMG formula preserved!
        assert_eq!(
            out.formula_of(2, 3),
            Some("_xlfn.DISPIMG(\"张三\",1)")
        );
        // Row 3 & 4: 李四 inherited merged "市场" from (1, 0)!
        assert_eq!(out.value(3, 0), Value::text("市场"));
        assert_eq!(out.value(4, 0), Value::text("市场"));
        assert_eq!(
            crate::style::format_cell_display(out, &built.styles, DateSystem::D1900, 4, 3),
            "¥500.00"
        );
    }

    #[test]
    fn unpivot_enforces_max_row_limit_and_cancellation() {
        let mut sh = Sheet::new("大表");
        sh.set(0, 0, text_cell("ID"));
        for c in 1..=20u32 {
            sh.set(0, c, text_cell(format!("C{c}")));
        }
        // 60,000 rows * 20 cols = 1,200,000 > 1,048,576!
        for r in 1..=60_000u32 {
            sh.set(r, 0, Cell { value: Value::Number(f64::from(r)), formula: None });
            for c in 1..=20u32 {
                sh.set(r, c, Cell { value: Value::Number(1.0), formula: None });
            }
        }
        let styles = StyleTable::new();
        let layout = detect_layout(&sh, (0, 0)).unwrap();
        let req = UnpivotRequest {
            layout,
            id_cols: vec![0],
            unpivot_cols: (1..=20).collect(),
            attr_name: "项".into(),
            value_name: "值".into(),
            skip_blanks: true,
            skip_zeros: false,
            skip_totals: false,
            exclude_trailing_total_col: false,
            visible_only: false,
        };
        let err = plan_unpivot(&sh, &styles, DateSystem::D1900, &req, &SplitControl::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("1048576"), "{err}");

        let ctl = SplitControl::default();
        ctl.cancel();
        let cancelled = plan_unpivot(&sh, &styles, DateSystem::D1900, &req, &ctl)
            .unwrap_err()
            .to_string();
        assert!(cancelled.contains("取消"), "{cancelled}");
    }

    #[test]
    fn roundtrip_unpivot_then_pivot_expand_recovers_exact_matrix() {
        let orig = make_sheet(
            "预算",
            &[
                &["部门", "产品", "1月", "2月", "3月"],
                &["市场", "A", "100", "200", "300"],
                &["市场", "B", "150", "", "250"],
                &["研发", "A", "80", "90", "100"],
            ],
        );
        let mut styles = StyleTable::new();
        let ctl = SplitControl::default();
        let unpivot_req = UnpivotRequest {
            layout: detect_layout(&orig, (0, 0)).unwrap(),
            id_cols: vec![0, 1],
            unpivot_cols: vec![2, 3, 4],
            attr_name: "月份".into(),
            value_name: "金额".into(),
            skip_blanks: true,
            skip_zeros: false,
            skip_totals: true,
            exclude_trailing_total_col: false,
            visible_only: false,
        };
        let (long_sh, _) =
            build_unpivot_sheet(&orig, &mut styles, DateSystem::D1900, &unpivot_req, "一维", &ctl)
                .unwrap();
        assert_eq!(long_sh.used_bounds(), Some((0, 0, 8, 3)));

        let pivot_req = PivotExpandRequest {
            layout: detect_layout(&long_sh, (0, 0)).unwrap(),
            row_keys: vec![0, 1],
            col_field: 2,
            value_field: Some(3),
            agg: AggFunc::Sum,
            join_sep: "、".into(),
            join_dedup: true,
            col_order: ColumnOrder::FirstSeen,
            blank_fill: BlankFill::Empty,
            add_row_total: false,
            add_col_total: false,
            skip_totals: true,
            visible_only: false,
        };
        let (wide_sh, prev) = build_pivot_expand_sheet(
            &long_sh,
            &mut styles,
            DateSystem::D1900,
            &pivot_req,
            "二维恢复",
            &ctl,
        )
        .unwrap();
        assert_eq!((prev.row_groups, prev.col_groups), (3, 3));
        for r in 0..=3u32 {
            assert_eq!(
                row_display(&wide_sh, &styles, DateSystem::D1900, r),
                row_display(&orig, &styles, DateSystem::D1900, r),
                "row {r} mismatch"
            );
        }
        assert_eq!(wide_sh.value(2, 3), Value::Empty, "blank cell preserved");
    }

    #[test]
    fn pivot_expand_all_eight_aggregations_and_totals() {
        let sh = make_sheet(
            "流水",
            &[
                &["部门", "科目", "金额", "经手人"],
                &["市场", "差旅", "100", "张三"],
                &["市场", "差旅", "200", "李四"],
                &["市场", "差旅", "300", "张三"],
                &["市场", "差旅", "", ""],
                &["市场", "办公", "50", "王五"],
                &["研发", "办公", "80", "赵六"],
            ],
        );
        let ctl = SplitControl::default();
        let layout = detect_layout(&sh, (0, 0)).unwrap();
        let base = |agg: AggFunc, val_col: Option<u32>| PivotExpandRequest {
            layout,
            row_keys: vec![0],
            col_field: 1,
            value_field: val_col,
            agg,
            join_sep: "、".into(),
            join_dedup: true,
            col_order: ColumnOrder::FirstSeen,
            blank_fill: BlankFill::Empty,
            add_row_total: true,
            add_col_total: true,
            skip_totals: true,
            visible_only: false,
        };

        // 1. Sum + live =SUM(...) totals
        let mut st = StyleTable::new();
        let (out, _) = build_pivot_expand_sheet(
            &sh,
            &mut st,
            DateSystem::D1900,
            &base(AggFunc::Sum, Some(2)),
            "Sum",
            &ctl,
        )
        .unwrap();
        assert_eq!(out.value(1, 1), Value::Number(600.0));
        assert_eq!(out.value(1, 2), Value::Number(50.0));
        assert_eq!(out.value(1, 3), Value::Number(650.0));
        assert_eq!(out.formula_of(1, 3), Some("=SUM(B2:C2)"));
        assert_eq!(out.value(3, 1), Value::Number(600.0));
        assert_eq!(out.value(3, 2), Value::Number(130.0));
        assert_eq!(out.value(3, 3), Value::Number(730.0));
        assert_eq!(out.formula_of(3, 3), Some("=SUM(D2:D3)"));

        // 2. Count (without value_field!) counts all rows including blank value row
        let (out, _) = build_pivot_expand_sheet(
            &sh,
            &mut st,
            DateSystem::D1900,
            &base(AggFunc::Count, None),
            "Count",
            &ctl,
        )
        .unwrap();
        assert_eq!(out.value(1, 1), Value::Number(4.0));
        assert_eq!(out.value(1, 2), Value::Number(1.0));
        assert_eq!(out.value(3, 3), Value::Number(6.0));

        // 3. CountA skips blank cells in value_field
        let (out, _) = build_pivot_expand_sheet(
            &sh,
            &mut st,
            DateSystem::D1900,
            &base(AggFunc::CountA, Some(2)),
            "CountA",
            &ctl,
        )
        .unwrap();
        assert_eq!(out.value(1, 1), Value::Number(3.0));
        assert_eq!(out.value(3, 3), Value::Number(5.0));

        // 4. Average (row/grand totals use true weighted average, not avg of avgs!)
        let (out, _) = build_pivot_expand_sheet(
            &sh,
            &mut st,
            DateSystem::D1900,
            &base(AggFunc::Average, Some(2)),
            "Avg",
            &ctl,
        )
        .unwrap();
        assert_eq!(out.value(1, 1), Value::Number(200.0));
        assert_eq!(out.value(1, 2), Value::Number(50.0));
        // (100+200+300+50)/4 = 162.5 (NOT (200+50)/2 = 125!)
        assert_eq!(out.value(1, 3), Value::Number(162.5));
        assert!(out.formula_of(1, 3).is_none());
        // Grand average: (100+200+300+50+80)/5 = 146.0
        assert_eq!(out.value(3, 3), Value::Number(146.0));

        // 5. Max
        let (out, _) = build_pivot_expand_sheet(
            &sh,
            &mut st,
            DateSystem::D1900,
            &base(AggFunc::Max, Some(2)),
            "Max",
            &ctl,
        )
        .unwrap();
        assert_eq!(out.value(1, 1), Value::Number(300.0));
        assert_eq!(out.value(3, 2), Value::Number(80.0));
        assert_eq!(out.value(3, 3), Value::Number(300.0));

        // 6. Min
        let (out, _) = build_pivot_expand_sheet(
            &sh,
            &mut st,
            DateSystem::D1900,
            &base(AggFunc::Min, Some(2)),
            "Min",
            &ctl,
        )
        .unwrap();
        assert_eq!(out.value(1, 1), Value::Number(100.0));
        assert_eq!(out.value(1, 3), Value::Number(50.0));
        assert_eq!(out.value(3, 3), Value::Number(50.0));

        // 7. JoinText (with dedup vs without dedup)
        let mut join_req = base(AggFunc::JoinText, Some(3));
        join_req.add_row_total = false;
        join_req.add_col_total = false;
        let (out, _) = build_pivot_expand_sheet(
            &sh,
            &mut st,
            DateSystem::D1900,
            &join_req,
            "JoinDedup",
            &ctl,
        )
        .unwrap();
        assert_eq!(out.value(1, 1), Value::text("张三、李四"));
        join_req.join_dedup = false;
        join_req.join_sep = ", ".into();
        let (out, _) = build_pivot_expand_sheet(
            &sh,
            &mut st,
            DateSystem::D1900,
            &join_req,
            "JoinAll",
            &ctl,
        )
        .unwrap();
        assert_eq!(out.value(1, 1), Value::text("张三, 李四, 张三"));

        // 8. First
        let mut first_req = base(AggFunc::First, Some(3));
        first_req.add_row_total = false;
        first_req.add_col_total = false;
        let (out, _) = build_pivot_expand_sheet(
            &sh,
            &mut st,
            DateSystem::D1900,
            &first_req,
            "First",
            &ctl,
        )
        .unwrap();
        assert_eq!(out.value(1, 1), Value::text("张三"));
        assert_eq!(out.value(2, 2), Value::text("赵六"));
    }

    #[test]
    fn pivot_expand_natural_column_sort_blank_fill_zero_and_date_number_keys() {
        let mut sh = make_sheet(
            "按月",
            &[
                &["日期", "月份", "金额"],
                &["45000", "10月", "100"],
                &["45000", "2月", "20"],
                &["45001", "1月", "10"],
            ],
        );
        let mut styles = StyleTable::new();
        let date_sid = styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let money_sid = styles.intern(CellStyle {
            format: "#,##0.00".into(),
            ..Default::default()
        });
        for r in 1..=3 {
            sh.set_style(r, 0, date_sid);
            sh.set_style(r, 2, money_sid);
        }
        let req = PivotExpandRequest {
            layout: detect_layout(&sh, (0, 0)).unwrap(),
            row_keys: vec![0],
            col_field: 1,
            value_field: Some(2),
            agg: AggFunc::Sum,
            join_sep: "、".into(),
            join_dedup: true,
            col_order: ColumnOrder::ByName,
            blank_fill: BlankFill::Zero,
            add_row_total: false,
            add_col_total: false,
            skip_totals: true,
            visible_only: false,
        };
        let (out, _) = build_pivot_expand_sheet(
            &sh,
            &mut styles,
            DateSystem::D1900,
            &req,
            "排序",
            &SplitControl::default(),
        )
        .unwrap();
        assert_eq!(
            row_display(&out, &styles, DateSystem::D1900, 0),
            ["日期", "1月", "2月", "10月"]
        );
        assert_eq!(
            row_display(&out, &styles, DateSystem::D1900, 1),
            ["2023-03-15", "0.00", "20.00", "100.00"]
        );
        assert_eq!(
            row_display(&out, &styles, DateSystem::D1900, 2),
            ["2023-03-16", "10.00", "0.00", "0.00"]
        );
        // Row keys remain numeric date serials with date formatting (not degraded to plain text).
        assert_eq!(out.value(1, 0), Value::Number(45000.0));
    }

    #[test]
    fn pivot_expand_guards_against_column_explosion() {
        let mut sh = Sheet::new("流水");
        sh.set(0, 0, text_cell("部门"));
        sh.set(0, 1, text_cell("单号"));
        sh.set(0, 2, text_cell("金额"));
        for r in 1..=(MAX_PIVOT_COLUMNS as u32 + 5) {
            sh.set(r, 0, text_cell("市场"));
            sh.set(r, 1, text_cell(format!("ORD-{r}")));
            sh.set(r, 2, Cell { value: Value::Number(1.0), formula: None });
        }
        let styles = StyleTable::new();
        let req = PivotExpandRequest {
            layout: detect_layout(&sh, (0, 0)).unwrap(),
            row_keys: vec![0],
            col_field: 1,
            value_field: Some(2),
            agg: AggFunc::Sum,
            join_sep: "、".into(),
            join_dedup: true,
            col_order: ColumnOrder::FirstSeen,
            blank_fill: BlankFill::Empty,
            add_row_total: true,
            add_col_total: true,
            skip_totals: false,
            visible_only: false,
        };
        let err = plan_pivot_expand(&sh, &styles, DateSystem::D1900, &req, &SplitControl::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("2000"), "{err}");
    }

    #[test]
    fn pivot_expand_multi_row_keys_blank_col_non_numeric_and_d1904_new_workbook() {
        let mut wb = Workbook::new_blank();
        wb.date_system = DateSystem::D1904;
        let date_sid = wb.styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let mut sh = make_sheet(
            "明细",
            &[
                &["大区", "部门", "日期", "科目", "金额"],
                &["华东", "市场", "0", "差旅", "100"],
                &["华东", "市场", "0", "差旅", "备注文字"],
                &["华东", "市场", "0", "", "50"],
                &["华南", "研发", "1", "差旅", "200"],
            ],
        );
        for r in 1..=4 {
            sh.set_style(r, 2, date_sid);
        }
        wb.sheets[0] = sh;

        let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
        let req = ReshapeRequest::PivotExpand(PivotExpandRequest {
            layout,
            row_keys: vec![0, 1, 2],
            col_field: 3,
            value_field: Some(4),
            agg: AggFunc::Sum,
            join_sep: "、".into(),
            join_dedup: true,
            col_order: ColumnOrder::FirstSeen,
            blank_fill: BlankFill::Empty,
            add_row_total: true,
            add_col_total: true,
            skip_totals: true,
            visible_only: false,
        });
        let ctl = SplitControl::default();
        let (out_wb, prev) = build_new_workbook(
            wb,
            0,
            false,
            &req,
            "交叉结果",
            "交叉表".into(),
            &ctl,
        )
        .unwrap();
        assert_eq!(out_wb.date_system, DateSystem::D1904);
        assert!(out_wb.dirty);
        let ReshapePreview::PivotExpand(p) = prev else {
            panic!("expected pivot expand preview");
        };
        assert_eq!(p.row_groups, 2);
        assert_eq!(p.col_groups, 2);
        assert_eq!(p.non_numeric_values, 1);

        let out = &out_wb.sheets[0];
        assert_eq!(
            row_display(out, &out_wb.styles, out_wb.date_system, 0),
            ["大区", "部门", "日期", "差旅", "空白", "合计"]
        );
        assert_eq!(
            row_display(out, &out_wb.styles, out_wb.date_system, 1),
            ["华东", "市场", "1904-01-01", "100", "50", "150"]
        );
        assert_eq!(
            row_display(out, &out_wb.styles, out_wb.date_system, 2),
            ["华南", "研发", "1904-01-02", "200", "", "200"]
        );
        assert_eq!(
            row_display(out, &out_wb.styles, out_wb.date_system, 3),
            ["合计", "", "", "300", "50", "350"]
        );
        // Formula on row 2 total spans D2:E2 (3 row key cols -> data starts at col D)
        assert_eq!(out.formula_of(1, 5), Some("=SUM(D2:E2)"));
    }

    #[test]
    fn reshape_validation_rejects_invalid_requests() {
        let sh = make_sheet("表", &[&["A", "B", "C"], &["x", "y", "1"]]);
        let styles = StyleTable::new();
        let layout = detect_layout(&sh, (0, 0)).unwrap();
        let ctl = SplitControl::default();

        // Unpivot with 0 unpivot cols
        let bad_u = UnpivotRequest {
            layout,
            id_cols: vec![0, 1, 2],
            unpivot_cols: vec![],
            attr_name: "项目".into(),
            value_name: "数值".into(),
            skip_blanks: true,
            skip_zeros: false,
            skip_totals: true,
            exclude_trailing_total_col: false,
            visible_only: false,
        };
        assert!(plan_unpivot(&sh, &styles, DateSystem::D1900, &bad_u, &ctl).is_err());

        // Unpivot with overlap
        let overlap_u = UnpivotRequest {
            id_cols: vec![0, 1],
            unpivot_cols: vec![1, 2],
            ..bad_u
        };
        assert!(plan_unpivot(&sh, &styles, DateSystem::D1900, &overlap_u, &ctl).is_err());

        // Pivot with col_field in row_keys
        let bad_p = PivotExpandRequest {
            layout,
            row_keys: vec![0],
            col_field: 0,
            value_field: Some(2),
            agg: AggFunc::Sum,
            join_sep: "、".into(),
            join_dedup: true,
            col_order: ColumnOrder::FirstSeen,
            blank_fill: BlankFill::Empty,
            add_row_total: true,
            add_col_total: true,
            skip_totals: true,
            visible_only: false,
        };
        assert!(plan_pivot_expand(&sh, &styles, DateSystem::D1900, &bad_p, &ctl).is_err());

        // Pivot Sum without value_field
        let no_val_p = PivotExpandRequest {
            col_field: 1,
            value_field: None,
            ..bad_p
        };
        assert!(plan_pivot_expand(&sh, &styles, DateSystem::D1900, &no_val_p, &ctl).is_err());
    }

    #[test]
    fn reshape_new_workbook_sanitizes_overlong_cjk_and_illegal_sheet_names_on_save_reopen() {
        let ctl = SplitControl::default();
        let unique = format!(
            "cellan-reshape-sanitize-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. 超过 31 个中文字符的源表名拼接 "-逆透视" -> 截断至 <=31 字符并成功保存重开
        let long_cjk = "二零二五年度华东大区季度财务经营分析汇总明细总表一二三四五六";
        assert!(long_cjk.chars().count() >= 28);
        let mut wb = Workbook::new_blank();
        wb.sheets[0] = make_sheet(
            long_cjk,
            &[&["部门", "1月", "2月"], &["市场", "10", "20"]],
        );
        let layout = detect_layout(&wb.sheets[0], (0, 0)).unwrap();
        let ureq = ReshapeRequest::Unpivot(UnpivotRequest {
            layout,
            id_cols: vec![0],
            unpivot_cols: vec![1, 2],
            attr_name: "月份".into(),
            value_name: "金额".into(),
            skip_blanks: true,
            skip_zeros: false,
            skip_totals: true,
            exclude_trailing_total_col: false,
            visible_only: false,
        });
        let raw_overlong = format!("{long_cjk}-逆透视");
        assert!(raw_overlong.chars().count() > 31);
        let (out_wb, _) = build_new_workbook(
            wb.clone(),
            0,
            false,
            &ureq,
            &raw_overlong,
            "新工作簿".into(),
            &ctl,
        )
        .unwrap();
        let name1 = &out_wb.sheets[0].name;
        assert!(
            !name1.is_empty() && name1.chars().count() <= 31,
            "sheet name must fit <=31 chars: {name1:?}"
        );
        let p1 = dir.join("overlong_cjk.xlsx");
        crate::xlsx::save_atomic(&p1, &out_wb).unwrap();
        let back1 = crate::xlsx::load(&p1).unwrap();
        assert_eq!(back1.sheets[0].name, *name1);
        assert_eq!(back1.sheets[0].value(1, 2), Value::Number(10.0));

        // 2. 含非法字符 `[]:*?/\` 与首尾单引号的自定义表名 -> 清理后可正常保存重开
        let mut wb2 = Workbook::new_blank();
        wb2.sheets[0] = make_sheet(
            "流水",
            &[&["部门", "科目", "金额"], &["市场", "差旅", "100"], &["研发", "办公", "80"]],
        );
        let preq = ReshapeRequest::PivotExpand(PivotExpandRequest {
            layout: detect_layout(&wb2.sheets[0], (0, 0)).unwrap(),
            row_keys: vec![0],
            col_field: 1,
            value_field: Some(2),
            agg: AggFunc::Sum,
            join_sep: "、".into(),
            join_dedup: true,
            col_order: ColumnOrder::FirstSeen,
            blank_fill: BlankFill::Empty,
            add_row_total: true,
            add_col_total: true,
            skip_totals: true,
            visible_only: false,
        });
        let (out_wb2, _) = build_new_workbook(
            wb2.clone(),
            0,
            false,
            &preq,
            "'Q1/表:1*?[\\]'",
            "交叉新簿".into(),
            &ctl,
        )
        .unwrap();
        let name2 = &out_wb2.sheets[0].name;
        assert!(
            !name2.is_empty()
                && name2.chars().count() <= 31
                && !name2.starts_with('\'')
                && !name2.ends_with('\'')
                && !name2.chars().any(|c| "[]:*?/\\".contains(c)),
            "illegal chars not sanitized: {name2:?}"
        );
        let p2 = dir.join("illegal_chars.xlsx");
        crate::xlsx::save_atomic(&p2, &out_wb2).unwrap();
        let back2 = crate::xlsx::load(&p2).unwrap();
        assert_eq!(back2.sheets[0].name, *name2);
        assert_eq!(back2.sheets[0].value(1, 3), Value::Number(100.0));
        assert_eq!(back2.sheets[0].formula_of(1, 3), Some("=SUM(B2:C2)"));

        // 3. 纯引号/空白回退到安全默认名
        let (out_wb3, _) =
            build_new_workbook(wb2, 0, false, &preq, "'''", "交叉新簿".into(), &ctl).unwrap();
        assert_eq!(out_wb3.sheets[0].name, "交叉表结果");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m16_pivot_expand_distinguishes_blank_cell_from_literal_blank_category() {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, text_cell("样品"));
        sh.set(0, 1, text_cell("分组"));
        sh.set(0, 2, text_cell("数值"));
        // Row 1: literal "空白" category -> 25
        sh.set(1, 0, text_cell("S1"));
        sh.set(1, 1, text_cell("空白"));
        sh.set(1, 2, Cell { value: Value::Number(25.0), formula: None });
        // Row 2: empty cell in col_field -> 10
        sh.set(2, 0, text_cell("S1"));
        sh.set(2, 2, Cell { value: Value::Number(10.0), formula: None });
        // Row 3: another normal category -> 5
        sh.set(3, 0, text_cell("S1"));
        sh.set(3, 1, text_cell("对照"));
        sh.set(3, 2, Cell { value: Value::Number(5.0), formula: None });

        let layout = crate::sheet_split::detect_layout(sh, (0, 0)).unwrap();
        let req = PivotExpandRequest {
            layout,
            row_keys: vec![0],
            col_field: 1,
            value_field: Some(2),
            agg: AggFunc::Sum,
            join_sep: "、".into(),
            join_dedup: true,
            col_order: ColumnOrder::FirstSeen,
            blank_fill: BlankFill::Empty,
            add_row_total: true,
            add_col_total: false,
            skip_totals: true,
            visible_only: false,
        };
        let ctl = SplitControl::default();
        let mut styles = wb.styles.clone();
        let (out, preview) = build_pivot_expand_sheet(
            &wb.sheets[0],
            &mut styles,
            wb.date_system,
            &req,
            "交叉表",
            &ctl,
        )
        .unwrap();
        assert_eq!(preview.col_groups, 3, "literal '空白' and empty cell must be separate columns");
        assert_eq!(out.value(0, 1).display(), "空白");
        assert_eq!(out.value(0, 2).display(), "（空白）");
        assert_eq!(out.value(0, 3).display(), "对照");
        assert_eq!(out.value(1, 1), Value::Number(25.0));
        assert_eq!(out.value(1, 2), Value::Number(10.0));
        assert_eq!(out.value(1, 3), Value::Number(5.0));
    }
}

#[cfg(test)]
mod expanded_cost_tests {
    use super::*;
    use crate::capacity::expansion_cost::observe;
    use crate::model::Workbook;

    #[test]
    fn sparse_expansion_visits_combinations_and_zero_fill_writes_the_cross_product() {
        let mut src = Sheet::new("流水");
        for (i, name) in ["部门", "科目", "金额"].iter().enumerate() {
            src.set(0, i as u32, text_cell(*name));
        }
        for i in 0..48 {
            src.set(i + 1, 0, text_cell(&format!("G{i}")));
            src.set(i + 1, 1, text_cell(&format!("K{}", i % 24)));
            src.set(i + 1, 2, Cell { value: Value::Number(1.0), formula: None });
        }
        let mut wb = Workbook::new_blank();
        let sys = DateSystem::D1900;
        let mut sparse = Vec::new();
        for (agg, blank_fill, totals) in [
            (AggFunc::Sum, BlankFill::Zero, false),
            (AggFunc::Sum, BlankFill::Empty, true),
            (AggFunc::First, BlankFill::Zero, false),
            (AggFunc::Sum, BlankFill::Empty, false),
        ] {
            let req = PivotExpandRequest {
                layout: crate::sheet_split::detect_layout(&src, (0, 0)).unwrap(),
                row_keys: vec![0],
                col_field: 1,
                value_field: Some(2),
                agg,
                join_sep: "、".into(),
                join_dedup: true,
                col_order: ColumnOrder::FirstSeen,
                blank_fill,
                add_row_total: totals,
                add_col_total: totals,
                skip_totals: false,
                visible_only: false,
            };
            let stopped = SplitControl::default();
            stopped.cancel();
            assert!(plan_pivot_expand(&src, &wb.styles, sys, &req, &stopped).is_err());
            assert!(build_pivot_expand_sheet(&src, &mut wb.styles, sys, &req, "结果", &stopped).is_err());
            let ctl = SplitControl::default();
            let pre = plan_pivot_expand(&src, &wb.styles, sys, &req, &ctl).unwrap();
            let ((out, actual), cost) = observe(None, || {
                build_pivot_expand_sheet(&src, &mut wb.styles, sys, &req, "结果", &ctl).unwrap()
            });
            assert_eq!((pre.non_empty_cells, actual.non_empty_cells), (48, 48));
            assert_eq!((pre.row_groups, pre.col_groups), (48, 24));
            assert_eq!(
                (pre.output_rows, pre.output_cols),
                (48 + usize::from(totals), 25 + usize::from(totals))
            );
            assert_eq!(pre, actual);
            let dense = blank_fill == BlankFill::Zero && agg == AggFunc::Sum;
            let body = if dense { 48 * 24 } else { 48 };
            assert_eq!(out.value(1, 1), Value::Number(1.0));
            assert_eq!(out.value(48, 24), Value::Number(1.0));
            assert_eq!(out.value(48, 1), if dense { Value::Number(0.0) } else { Value::Empty });
            if totals {
                assert_eq!(out.value(49, 25), Value::Number(48.0));
                assert_eq!(out.value(1, 25), Value::Number(1.0));
                assert_eq!(out.value(49, 1), Value::Number(2.0));
                assert!(out.formula_of(1, 25).is_some());
            }
            let expected = 25 + 48 + body + if totals { 1 + 48 + 26 } else { 0 };
            let visits = cost.get("expand.visits");
            let writes = cost.get("expand.writes");
            eprintln!(
                "agg={agg:?} fill={blank_fill:?} totals={totals} visits={visits} writes={writes} cells={}",
                out.len()
            );
            assert_eq!(out.len(), expected);
            assert_eq!(writes, body);
            let exact = cost.get("report.bytes");
            assert!(exact > 0);
            for limit in [exact, exact - 1] {
                let (plan, _) = observe(Some(("report.layout", limit)), || {
                    plan_pivot_expand(&src, &wb.styles, sys, &req, &ctl)
                });
                let (built, meter) = observe(Some(("report.layout", limit)), || {
                    build_pivot_expand_sheet(&src, &mut wb.styles, sys, &req, "结果", &ctl)
                });
                assert_eq!(plan.is_ok(), limit == exact);
                assert_eq!(built.is_ok(), limit == exact);
                if limit < exact {
                    assert!(built.err().unwrap().to_string().contains("布局预算"));
                    assert_eq!(meter.get("expand.writes"), 0);
                }
            }
            assert!(visits >= writes, "记录每个实际候选组合，不能只数非空输出");
            if !dense {
                sparse.push(visits);
            }
        }
        // 48 个组合和 1,152 个潜在交点足以区分两条路径。不是工作簿容量限制。
        assert!(sparse.iter().all(|&n| n <= 2 * 48), "{sparse:?}");

        // Original sparse/dense comparison, including natural reordering of headers.
        for i in 0..1_000 {
            src.set(i + 1, 0, text_cell(&format!("G{i}")));
            src.set(i + 1, 1, text_cell(&format!("K{}", 499 - i % 500)));
            src.set(i + 1, 2, Cell { value: Value::Number(1.0), formula: None });
        }
        for blank_fill in [BlankFill::Empty, BlankFill::Zero] {
            let req = PivotExpandRequest {
                layout: crate::sheet_split::detect_layout(&src, (0, 0)).unwrap(),
                row_keys: vec![0],
                col_field: 1,
                value_field: Some(2),
                agg: AggFunc::Sum,
                join_sep: "、".into(),
                join_dedup: true,
                col_order: ColumnOrder::ByName,
                blank_fill,
                add_row_total: false,
                add_col_total: false,
                skip_totals: false,
                visible_only: false,
            };
            let ctl = SplitControl::default();
            let ((out, p), meter) = observe(None, || {
                build_pivot_expand_sheet(&src, &mut wb.styles, sys, &req, "输出", &ctl).unwrap()
            });
            let body = if blank_fill == BlankFill::Empty { 1_000 } else { 500_000 };
            assert_eq!((p.non_empty_cells, out.len()), (1_000, body + 1_501));
            assert_eq!(out.value(1, 500), Value::Number(1.));
            assert_eq!(out.value(1000, 1), Value::Number(1.));
            assert_eq!(meter.get("expand.visits"), body);
            eprintln!(
                "1000x500 {blank_fill:?} visits={body} cells={} layout={}",
                out.len(),
                meter.get("report.bytes")
            );
            assert!(check_expand_layout(&req, 1000, 500, 1000).is_ok());
            // 8,000,000 populated numeric cells exceed the real layout budget even before
            // allocating any output. The same axes with only 4,000 real entries still fit.
            assert_eq!(check_expand_layout(&req, 4000, 2000, 4000).is_err(), blank_fill == BlankFill::Zero);
        }
    }
}
