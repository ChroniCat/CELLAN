//! 合并单元格读取：直接扫 xl/worksheets/*.xml 里的 <mergeCells>。
//! calamine 不暴露合并区域，所以这里单独解析一次（只读 workbook.xml 与 rels 定位表名）。

use anyhow::{Context, Result};
use quick_xml::events::Event;
use quick_xml::Reader;
use std::collections::HashMap;
use std::path::Path;

/// 一张表除单元格之外的版式信息
#[derive(Default, Clone, Debug)]
pub struct SheetLayout {
    pub merges: Merges,
    /// 列号（0-based）→ 像素宽
    pub col_widths: Vec<(u32, f32)>,
    /// `<col min=1 max=16384>` 这种整表默认宽度（按列展开会变成上万条，改用默认值）
    pub col_default: Option<f32>,
    /// 行号（0-based）→ 像素高
    pub row_heights: Vec<(u32, f32)>,
    /// 行高来自未显式标记 `customHeight="1"` 的非默认 `ht`（如 Excel/WPS 自动换行自动撑高的行）
    pub auto_row_heights: Vec<u32>,
    /// `<sheetFormatPr defaultRowHeight="14.25">` → 像素（Excel/WPS 的整表默认行高）
    pub row_default: Option<f32>,
    /// 隐藏的列（0-based）
    pub hidden_cols: Vec<u32>,
    /// 手动隐藏的行（0-based）
    pub hidden_rows: Vec<u32>,
    /// 分级显示设置（None 表示文件里没写，用默认值）
    pub outline_pr: Option<(bool, bool, bool)>,
    /// 方案管理器里的方案
    pub scenarios: Vec<crate::scenarios::Scenario>,
    pub scenario_settings: crate::scenarios::ScenarioSettings,
    /// 被忽略错误的单元格（0-based）
    pub ignored_errors: Vec<(u32, u32)>,
    /// 分级显示级别（0-based 行列 → 1..=7）
    pub row_levels: Vec<(u32, u8)>,
    pub col_levels: Vec<(u32, u8)>,
    /// 整列 / 整行样式索引（0-based 行列 → xl/styles.xml cellXfs 索引）
    pub col_xfs: Vec<(u32, u32)>,
    pub(crate) invalid_column_bounds: bool,
    pub row_xfs: Vec<(u32, u32)>,
    /// 条件格式
    pub cf: Vec<crate::cf::CfBlock>,
    /// 是否有未建模的 x14 扩展条件格式
    pub cf_ext: bool,
    /// 差异格式里是否有未建模的边框方向
    pub dxf_ext: bool,
    /// 差异格式表
    pub dxfs: Vec<crate::cf::Dxf>,
    /// 数据验证
    pub dv: Vec<crate::dv::DataValidation>,
    /// 冻结窗格（行, 列），None 表示没冻结
    pub freeze: Option<(u32, u32)>,
    /// 自动筛选区域 + 每列允许值
    pub filter: Option<crate::sort_filter::Filter>,
    /// 工作表标签颜色
    pub tab_color: Option<[u8; 3]>,
    /// 工作表保护
    pub protection: Option<crate::protection::SheetProtection>,
    /// 允许编辑的区域（`<protectedRanges>`）
    pub protected_ranges: Vec<crate::protection::ProtectedRange>,
    /// 每表视图缩放百分比（`<sheetView zoomScale="..."/>`）
    pub zoom_scale: Option<u16>,
    /// 是否显示网格线（`<sheetView showGridLines="0/1"/>`）
    pub show_gridlines: Option<bool>,
    /// 是否显示行列标题（`<sheetView showRowColHeaders="0/1"/>`）
    pub show_headings: Option<bool>,
    /// 主视图是否标记 `tabSelected="1"`（`<workbookView activeTab>` 缺失时的兜底依据）
    pub tab_selected: bool,
    /// 主视图初始左上角可见滚动位置 `(row, col)`（0-based；冻结表优先取 `<pane topLeftCell>`）
    pub top_left_cell: Option<(u32, u32)>,
    /// 主视图初始活动单元格 `(row, col)`（0-based，来自 `<selection activeCell / sqref>`）
    pub active_cell: Option<(u32, u32)>,
}

/// 返回 表名 → 版式
pub fn load_layout(path: &Path) -> Result<HashMap<String, SheetLayout>> {
    let file = std::fs::File::open(path).with_context(|| format!("打开 {}", path.display()))?;
    let mut zip = zip::ZipArchive::new(file).context("不是有效的 xlsx（zip 打不开）")?;

    // 1) workbook.xml：表名与 r:id 的顺序
    let mut order: Vec<(String, String)> = Vec::new(); // (name, r:id)
    if let Some(xml) = crate::fixups::read_zip_part_string_limited(
        &mut zip,
        "xl/workbook.xml",
        crate::fixups::MAX_META_PART_BYTES,
    ) {
        let mut r = Reader::from_str(&xml);
        loop {
            match r.read_event() {
                Ok(Event::Empty(e)) | Ok(Event::Start(e)) if e.name().as_ref().ends_with("sheet") => {
                    let mut name = String::new();
                    let mut rid = String::new();
                    for a in e.attributes().flatten() {
                        let key = a.key.as_ref();
                        let val = crate::model::xml_unescape(&a.value.to_string());
                        if key.ends_with("name") {
                            name = val;
                        } else if key == "r:id" || key.ends_with(":id") {
                            rid = val;
                        }
                    }
                    if !name.is_empty() {
                        order.push((name, rid));
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => break,
                _ => {}
            }
        }
    }

    // 2) rels：r:id → 目标文件
    let mut targets: HashMap<String, String> = HashMap::new();
    let mut rels_xml = String::new();
    if let Ok(xml) = crate::xlsx::read_zip_text(&mut zip, crate::package_rels::WORKBOOK) {
        rels_xml = xml;
        for rel in crate::package_rels::list(&rels_xml) {
            if !rel.id.is_empty() && !rel.target.is_empty() {
                targets.insert(rel.id, rel.target);
            }
        }
    }

    let (styles_part, theme_part) = crate::style_theme::parse_workbook_style_theme_rels(&rels_xml);
    let mut theme_palette = crate::style_theme::read_theme_xml_from_zip(&mut zip, theme_part.as_deref())
        .map(|xml| crate::style_theme::parse_palette(&xml))
        .unwrap_or_default();
    if theme_palette.is_empty() {
        theme_palette = crate::style_theme::DEFAULT_THEME_PALETTE.to_vec();
    }

    // dxf 格式表与自定义索引色（styles.xml，全局一份，挂到每张表上）
    let styles_xml = styles_part
        .as_deref()
        .and_then(|p| crate::style_theme::read_zip_text_ci(&mut zip, p))
        .or_else(|| crate::style_theme::read_zip_text_ci(&mut zip, "xl/styles.xml"))
        .unwrap_or_default();
    let indexed_palette = crate::style_theme::parse_indexed_palette(&styles_xml);
    let dxfs = if styles_xml.is_empty() {
        Vec::new()
    } else {
        let theme_for_dxf = crate::style_theme::ThemeBook {
            palette: theme_palette.clone(),
            indexed_palette,
            ..Default::default()
        };
        crate::cf::parse_dxfs_with_theme(&styles_xml, &theme_for_dxf)
    };

    let mut out: HashMap<String, SheetLayout> = HashMap::new();
    for (idx, (name, rid)) in order.iter().enumerate() {
        let target = targets
            .get(rid)
            .cloned()
            .unwrap_or_else(|| format!("worksheets/sheet{}.xml", idx + 1));
        let entry = if target.starts_with('/') {
            target.trim_start_matches('/').to_string()
        } else {
            format!("xl/{target}")
        };
        let Some(xml) = crate::fixups::read_zip_part_string_limited(
            &mut zip,
            &entry,
            crate::fixups::MAX_SHEET_PART_BYTES,
        ) else { continue };
        let lay = sheet_layout_with_palettes(
            &xml,
            &dxfs,
            crate::cf::dxfs_unsupported(&styles_xml),
            &theme_palette,
            &indexed_palette,
        );
        if !lay.merges.is_empty()
            || lay.col_default.is_some()
            || !lay.col_widths.is_empty()
            || !lay.row_heights.is_empty()
            || lay.row_default.is_some()
            || lay.outline_pr.is_some()
            || lay.scenario_settings.has_source() || !lay.scenarios.is_empty()
            || !lay.ignored_errors.is_empty()
            || !lay.row_levels.is_empty()
            || !lay.col_levels.is_empty()
            || !lay.hidden_rows.is_empty()
            || !lay.hidden_cols.is_empty()
            || !lay.col_xfs.is_empty()
            || !lay.row_xfs.is_empty()
            || !lay.cf.is_empty()
            || !lay.dv.is_empty()
            || lay.freeze.is_some()
            || lay.filter.is_some()
            || lay.tab_color.is_some()
            || lay.protection.is_some()
        {
            out.insert(name.clone(), lay);
        }
    }
    Ok(out)
}

pub(crate) fn sheet_layout_with_theme(
    xml: &str,
    dxfs: &[crate::cf::Dxf],
    dxf_ext: bool,
    theme: &crate::style_theme::ThemeBook,
) -> SheetLayout {
    sheet_layout_with_palettes(xml, dxfs, dxf_ext, &theme.palette, &theme.indexed_palette)
}

pub(crate) fn sheet_layout_with_palettes(
    xml: &str,
    dxfs: &[crate::cf::Dxf],
    dxf_ext: bool,
    theme_palette: &[[u8; 3]],
    indexed_palette: &[[u8; 3]; 64],
) -> SheetLayout {
    let mut layout = parse_layout_with_palettes(xml, dxfs, None, theme_palette, indexed_palette);
    (layout.scenario_settings, layout.scenarios) = crate::scenarios::parse_with_settings(xml);
    layout.cf = crate::cf::parse_cf_blocks_with_palettes(xml, theme_palette, indexed_palette);
    layout.cf_ext = crate::cf::xml_has_cf_ext(xml);
    layout.dxfs = dxfs.to_vec();
    layout.dxf_ext = dxf_ext;
    layout.dv = crate::dv::parse_validations(xml);
    layout
}

/// 一次扫描拿到合并区域、列宽、行高、冻结窗格
#[cfg(test)]
fn parse_layout(xml: &str) -> SheetLayout {
    parse_layout_with_dxfs(xml, &[])
}

pub(crate) fn parse_layout_with_dxfs(xml: &str, dxfs: &[crate::cf::Dxf]) -> SheetLayout {
    parse_layout_with_filter_range(xml, dxfs, None)
}

pub(crate) fn parse_layout_with_filter_range(
    xml: &str,
    dxfs: &[crate::cf::Dxf],
    table_range: Option<(u32, u32, u32, u32)>,
) -> SheetLayout {
    parse_layout_with_palettes(
        xml,
        dxfs,
        table_range,
        &crate::style_theme::DEFAULT_THEME_PALETTE,
        &crate::style_theme::DEFAULT_INDEXED_PALETTE,
    )
}

/// 先按属性合并半开列区间。每个边界最多保存一次，重叠的整表定义不会逐条展开。
#[derive(Default)]
pub(crate) struct ColumnRuns<T>(std::collections::BTreeMap<u32, Option<T>>);

impl<T: Copy> ColumnRuns<T> {
    pub(crate) fn at(&self, index: u32) -> Option<T> {
        self.0.range(..=index).next_back().and_then(|(_, v)| *v)
    }

    pub(crate) fn assign(&mut self, start: u32, end: u32, value: T) {
        let rest = self.at(end);
        while let Some((&at, _)) = self.0.range(start..end).next() {
            self.0.remove(&at);
        }
        self.0.insert(start, Some(value));
        self.0.insert(end, rest);
    }

    fn runs(&self) -> impl Iterator<Item = (std::ops::Range<u32>, T)> + '_ {
        self.0.iter().zip(self.0.keys().skip(1)).filter_map(|((&start, &v), &end)| {
            v.map(|value| (start..end, value))
        })
    }
}

pub(crate) fn parse_layout_with_palettes(
    xml: &str,
    dxfs: &[crate::cf::Dxf],
    table_range: Option<(u32, u32, u32, u32)>,
    theme_palette: &[[u8; 3]],
    indexed_palette: &[[u8; 3]; 64],
) -> SheetLayout {
    #[inline]
    fn attr_cow<'a>(raw: &'a str) -> std::borrow::Cow<'a, str> {
        if raw.as_bytes().contains(&b'&') {
            std::borrow::Cow::Owned(crate::model::xml_unescape(raw))
        } else {
            std::borrow::Cow::Borrowed(raw)
        }
    }
    let mut out = SheetLayout::default();
    let mut merges_vec: Vec<MergeRect> = Vec::new();
    let mut af_range = table_range;
    let mut cur_col: Option<u32> = None;
    let mut af_criteria: std::collections::HashMap<u32, crate::sort_filter::Criterion> =
        std::collections::HashMap::new();
    let mut af_allows: std::collections::HashMap<u32, std::collections::HashSet<String>> =
        std::collections::HashMap::new();
    let mut af_lists = std::collections::HashSet::new();
    let mut af_date_groups: std::collections::HashMap<u32, Vec<crate::sort_filter::DateGroupItem>> =
        std::collections::HashMap::new();
    let mut af_color_filters: std::collections::HashMap<u32, crate::sort_filter::ColorFilter> =
        std::collections::HashMap::new();
    let mut af_multi_colors = std::collections::HashMap::new();
    let mut af_top_filters: std::collections::HashMap<u32, crate::sort_filter::TopFilter> =
        std::collections::HashMap::new();
    let mut af_dynamic_filters: std::collections::HashMap<u32, crate::sort_filter::DynamicFilter> =
        std::collections::HashMap::new();
    let mut cur_custom_and = false;
    let mut freeze_y = 0u32;
    let mut freeze_x = 0u32;
    let mut saw_pane = false;
    let mut sheet_views_seen = 0usize;
    let mut in_primary_sheet_view = false;
    let mut pane_frozen_top_left: Option<(u32, u32)> = None;
    let mut active_pane_name: Option<String> = None;
    let mut matched_active_cell: Option<(u32, u32)> = None;
    let mut fallback_active_cell: Option<(u32, u32)> = None;
    let mut default_row_ht = 15.0f32;
    let mut widths = ColumnRuns::default();
    let mut hidden_columns = ColumnRuns::default();
    let mut column_levels = ColumnRuns::default();
    let mut column_styles = ColumnRuns::default();
    let mut defined_through = 0;
    let mut depth = 0usize;
    let mut worksheet = false;
    let mut scope = crate::xlsx::sheets::PartNamespace::default();
    let mut in_filter = table_range.is_some();
    let mut in_views = false;
    let mut in_ignored = false;
    let mut r = Reader::from_str(xml);
    loop {
        match r.read_event() {
            ev @ (Ok(Event::Empty(_)) | Ok(Event::Start(_))) => {
                let is_start = matches!(&ev, Ok(Event::Start(_)));
                let e = match &ev {
                    Ok(Event::Empty(e)) | Ok(Event::Start(e)) => e,
                    _ => unreachable!(),
                };
                let nm = e.name();
                let name = nm.as_ref();
                let parent = depth;
                depth += usize::from(is_start);
                // No namespace lookup per cell or row. Only the primary view
                // and filter subtrees need per-element bindings here.
                if !in_filter
                    && !in_views
                    && !in_ignored
                    && matches!(name, "c" | "v" | "f" | "t" | "is" | "r")
                {
                    continue;
                }
                let local = e.local_name();
                let tag = local.as_ref();
                if parent == 0 && tag == "worksheet" {
                    worksheet = scope.set_root(e).is_ok();
                    continue;
                }
                let section = matches!(tag, "sheetViews" | "autoFilter" | "ignoredErrors");
                if matches!(tag, "extLst" | "customSheetViews")
                    || (worksheet
                        && (section || in_filter || in_views || in_ignored)
                        && ((section && parent != 1) || !scope.enter(e, is_start).unwrap_or(false)))
                {
                    if is_start {
                        depth -= 1;
                        if r.read_to_end(e.name()).is_err() { break; }
                    }
                    continue;
                }
                if (worksheet || parent == 0) && section {
                    in_filter = is_start && tag == "autoFilter";
                    in_views = is_start && tag == "sheetViews";
                    in_ignored = is_start && tag == "ignoredErrors";
                }
                if name == "row" || name.ends_with(":row") {
                    let mut idx = 0u32;
                    let mut ht = 0f32;
                    let mut custom = false;
                    let mut hidden = false;
                    let mut row_s = 0u32;
                    let mut row_lv = 0u8;
                    for a in e.attributes().flatten() {
                        let key = a.key.as_ref();
                        let val = attr_cow(a.value.as_ref());
                        match key {
                            "r" => idx = val.parse().unwrap_or(0),
                            "ht" => ht = val.parse().unwrap_or(0.0),
                            "customHeight" => custom = val == "1" || val == "true",
                            "hidden" => hidden = val == "1" || val == "true",
                            "s" => row_s = val.parse().unwrap_or(0),
                            "outlineLevel" => row_lv = val.parse::<u8>().unwrap_or(0),
                            _ => {}
                        }
                    }
                    if row_lv > 0 && idx >= 1 {
                        out.row_levels.push((idx - 1, row_lv));
                    }
                    if row_s > 0 && idx >= 1 {
                        out.row_xfs.push((idx - 1, row_s));
                    }
                    if hidden && idx >= 1 {
                        out.hidden_rows.push(idx - 1);
                    }
                    if idx >= 1 && ht.is_finite() && ht > 0.0 {
                        let px = crate::layout::pt_to_px(ht);
                        let default_px = out.row_default.unwrap_or(crate::layout::DEFAULT_ROW_H);
                        if custom {
                            if (px - default_px).abs() > 0.5
                                || (px - crate::layout::DEFAULT_ROW_H).abs() > 0.5
                            {
                                out.row_heights.push((idx - 1, px));
                            }
                        } else if (default_row_ht == 0.0 || (ht - default_row_ht).abs() > 0.05)
                            && (px - default_px).abs() > 0.5
                        {
                            out.row_heights.push((idx - 1, px));
                            out.auto_row_heights.push(idx - 1);
                        }
                    }
                } else if name.ends_with("mergeCell") {
                    for a in e.attributes().flatten() {
                        if a.key.as_ref().ends_with("ref") {
                            let val = attr_cow(a.value.as_ref());
                            if let Some(rect) = parse_range(&val) {
                                merges_vec.push(rect);
                            }
                        }
                    }
                } else if name.ends_with("sheetProtection") {
                    let mut tag = String::from("<sheetProtection");
                    for a in e.attributes().flatten() {
                        tag.push(' ');
                        tag.push_str(a.key.as_ref());
                        tag.push_str("=\"");
                        tag.push_str(&crate::model::xml_unescape(&a.value.to_string()));
                        tag.push('"');
                    }
                    tag.push_str("/>");
                    // A model with protection means locked cells. A tag which only covers objects or
                    // scenarios stays in the package and is written back unchanged.
                    out.protection = crate::protection::parse_tag(&tag).filter(|p| p.sheet);
                } else if name == "protectedRange" || name.ends_with(":protectedRange") {
                    let mut tag = String::from("<protectedRange");
                    for a in e.attributes().flatten() {
                        tag.push(' ');
                        tag.push_str(a.key.as_ref());
                        tag.push_str("=\"");
                        tag.push_str(&crate::model::xml_escape(&crate::model::xml_unescape(&a.value.to_string())));
                        tag.push('"');
                    }
                    tag.push_str("/>");
                    if let Some(pr) = crate::protection::parse_protected_range_tag(&tag) {
                        out.protected_ranges.push(pr);
                    }
                } else if name == "sheetView" || name.ends_with(":sheetView") {
                    sheet_views_seen += 1;
                    if sheet_views_seen == 1 {
                        if is_start {
                            in_primary_sheet_view = true;
                        }
                        for a in e.attributes().flatten() {
                            let k = a.key.as_ref();
                            let v = crate::model::xml_unescape(&a.value.to_string());
                            if k == "zoomScale" {
                                if let Ok(z) = v.trim().parse::<u16>() {
                                    out.zoom_scale = Some(z.clamp(10, 400));
                                }
                            } else if k == "showGridLines" {
                                out.show_gridlines = Some(v != "0" && !v.eq_ignore_ascii_case("false"));
                            } else if k == "showRowColHeaders" {
                                out.show_headings = Some(v != "0" && !v.eq_ignore_ascii_case("false"));
                            } else if k == "tabSelected" {
                                out.tab_selected = v == "1" || v.eq_ignore_ascii_case("true");
                            } else if k == "topLeftCell" {
                                if let Some(rc) = parse_cell(&v) {
                                    out.top_left_cell = Some(rc);
                                }
                            }
                        }
                    }
                } else if in_primary_sheet_view && (name == "selection" || name.ends_with(":selection")) {
                    let mut pane_attr: Option<String> = None;
                    let mut active_cell_attr: Option<(u32, u32)> = None;
                    let mut sqref_first: Option<(u32, u32)> = None;
                    for a in e.attributes().flatten() {
                        let k = a.key.as_ref();
                        let v = crate::model::xml_unescape(&a.value.to_string());
                        match k {
                            "pane" => {
                                if !v.is_empty() {
                                    pane_attr = Some(v);
                                }
                            }
                            "activeCell" => {
                                active_cell_attr = parse_cell(&v);
                            }
                            "sqref" => {
                                if let Some(first_tok) = v.split_whitespace().next() {
                                    sqref_first = parse_cell(first_tok)
                                        .or_else(|| parse_range(first_tok).map(|(r1, c1, _, _)| (r1, c1)));
                                }
                            }
                            _ => {}
                        }
                    }
                    if let Some(cell) = active_cell_attr.or(sqref_first) {
                        if fallback_active_cell.is_none() {
                            fallback_active_cell = Some(cell);
                        }
                        let pane_matches = match (active_pane_name.as_deref(), pane_attr.as_deref()) {
                            (Some(want), Some(got)) => want == got,
                            (None, None) => true,
                            _ => false,
                        };
                        if pane_matches {
                            matched_active_cell = Some(cell);
                        }
                    }
                } else if name == "tabColor" || name.ends_with(":tabColor") {
                    out.tab_color = crate::style_theme::resolve_color_attrs(
                        e,
                        theme_palette,
                        indexed_palette,
                    );
                } else if name.ends_with("outlinePr") {
                    let (mut below, mut right, mut symbols) = (true, true, true);
                    for a in e.attributes().flatten() {
                        let k = a.key.as_ref();
                        let v = crate::model::xml_unescape(&a.value.to_string());
                        let on = v == "1" || v == "true";
                        if k == "summaryBelow" {
                            below = on;
                        } else if k == "summaryRight" {
                            right = on;
                        } else if k == "showOutlineSymbols" {
                            symbols = on;
                        }
                    }
                    out.outline_pr = Some((below, right, symbols));
                } else if name == "col" || name.ends_with(":col") {
                    let mut min = 0u32;
                    let mut max = 0u32;
                    let mut width = 0f32;
                    let mut custom = false;
                    let mut hidden = false;
                    let mut style_xf = 0u32;
                    let mut outline_lv = 0u8;
                    for a in e.attributes().flatten() {
                        let key = a.key.as_ref();
                        let val = attr_cow(a.value.as_ref());
                        match key {
                            "min" => min = val.parse().unwrap_or(0),
                            "max" => max = val.parse().unwrap_or(0),
                            "width" => {
                                width = val.parse().unwrap_or(0.0);
                            }
                            "customWidth" => {
                                custom = val == "1" || val.eq_ignore_ascii_case("true");
                            }
                            "hidden" => hidden = val == "1" || val.eq_ignore_ascii_case("true"),
                            "style" => style_xf = val.parse().unwrap_or(0),
                            "outlineLevel" => outline_lv = val.parse::<u8>().unwrap_or(0),
                            _ => {}
                        }
                    }
                    if min == 0 || max < min || max > crate::sync::MAX_COLS {
                        out.invalid_column_bounds = true;
                        max = max.min(crate::sync::MAX_COLS);
                    }
                    if min >= 1 && max >= min {
                        let start = min - 1;
                        if start <= defined_through {
                            defined_through = defined_through.max(max);
                        }
                        if outline_lv > 0 {
                            column_levels.assign(start, max, outline_lv);
                        }
                        if style_xf > 0 {
                            column_styles.assign(start, max, style_xf);
                        }
                        if hidden {
                            hidden_columns.assign(start, max, ());
                        }
                        if width.is_finite() && width > 0.0 {
                            let is_default = (width - 8.43).abs() < 0.05;
                            let px = crate::layout::col_width_to_px(width);
                            if start == 0 && max == crate::sync::MAX_COLS {
                                if custom || !is_default || out.col_default.is_some() {
                                    out.col_default = Some(px);
                                }
                            } else {
                                widths.assign(start, max, (px, custom, is_default));
                            }
                        }
                    }
                } else if name == "sheetFormatPr" || name.ends_with(":sheetFormatPr") {
                    let mut zero_height = false;
                    for a in e.attributes().flatten() {
                        let key = a.key.as_ref();
                        if key == "zeroHeight" || key.ends_with(":zeroHeight") {
                            let v = attr_cow(a.value.as_ref());
                            if v == "1" || v.eq_ignore_ascii_case("true") {
                                zero_height = true;
                            }
                        } else if key == "defaultRowHeight" || key.ends_with(":defaultRowHeight") {
                            let v = attr_cow(a.value.as_ref());
                            if let Ok(pt) = v.parse::<f32>()
                                && pt.is_finite()
                                && pt > 0.0
                            {
                                default_row_ht = pt;
                                out.row_default = Some(crate::layout::pt_to_px(pt));
                            }
                        } else if key == "defaultColWidth" {
                            let v = attr_cow(a.value.as_ref());
                            if let Ok(w) = v.parse::<f32>()
                                && w.is_finite()
                                && w > 0.0
                            {
                                out.col_default = Some(crate::layout::col_width_to_px(w));
                            }
                        }
                    }
                    if zero_height {
                        default_row_ht = 0.0;
                        out.row_default = Some(0.0);
                    }
                } else if tag == "ignoredError" && in_ignored && parent == 2 {
                    for a in e.attributes().flatten() {
                        if a.key.as_ref() == "sqref" {
                            let v = crate::model::xml_unescape(&a.value.to_string());
                            for tok in v.split_whitespace() {
                                ignored_token(tok, &mut out.ignored_errors);
                            }
                        }
                    }
                } else if tag == "autoFilter" && table_range.is_none() {
                    for a in e.attributes().flatten() {
                        if a.key.as_ref() == "ref" {
                            let v = crate::model::xml_unescape(&a.value.to_string());
                            if let Some(rect) = crate::cf::parse_sqref(&v).into_iter().next() {
                                af_range = Some(rect);
                            }
                        }
                    }
                } else if in_filter && tag == "filterColumn" {
                    cur_custom_and = false;
                    cur_col = None;
                    for a in e.attributes().flatten() {
                        if a.key.as_ref() == "colId" {
                            cur_col = crate::model::xml_unescape(&a.value.to_string()).parse().ok()
                                .filter(|&col| af_range.is_some_and(|(_, left, _, right)| {
                                    left.checked_add(col).is_some_and(|absolute| absolute <= right)
                                }));
                        }
                    }
                } else if in_filter && tag == "customFilters" {
                    cur_custom_and = false;
                    for a in e.attributes().flatten() {
                        if a.key.as_ref() == "and" {
                            let v = crate::model::xml_unescape(&a.value.to_string());
                            cur_custom_and = v == "1" || v.eq_ignore_ascii_case("true");
                        }
                    }
                } else if in_filter && tag == "top10" {
                    if let (Some(col), Some(range)) = (cur_col, af_range) {
                        let mut top = true;
                        let mut percent = false;
                        let mut count = 10u32;
                        for a in e.attributes().flatten() {
                            let k = a.key.as_ref();
                            let v = crate::model::xml_unescape(&a.value.to_string());
                            if k == "top" {
                                top = v != "0" && !v.eq_ignore_ascii_case("false");
                            } else if k == "percent" {
                                percent = v == "1" || v.eq_ignore_ascii_case("true");
                            } else if k == "val" {
                                count = v.parse::<f64>().map(|x| x.round().max(1.0) as u32).unwrap_or(10);
                            }
                        }
                        if let Some(key) = range.1.checked_add(col).filter(|&k| k < 16_384) {
                            af_top_filters.insert(
                                key,
                                crate::sort_filter::TopFilter { top, count, percent }.normalized(),
                            );
                        }
                    }
                } else if in_filter && tag == "dynamicFilter" {
                    if let (Some(col), Some(range)) = (cur_col, af_range) {
                        for a in e.attributes().flatten() {
                            if a.key.as_ref() == "type" {
                                let v = crate::model::xml_unescape(&a.value.to_string());
                                if let Some(df) = crate::sort_filter::DynamicFilter::from_ooxml(&v) {
                                    if let Some(key) = range.1.checked_add(col).filter(|&k| k < 16_384) {
                                        af_dynamic_filters.insert(key, df);
                                    }
                                }
                            }
                        }
                    }
                } else if in_filter && tag == "customFilter" {
                    // OOXML 标准：文本筛选使用 equal/notEqual + *通配符；Between 为 Ge + Le 两条 and="1"
                    if let (Some(col), Some(range)) = (cur_col, af_range)
                        && let Some(key) = range.1.checked_add(col).filter(|&k| k < 16_384)
                    {
                        let mut op_s = String::new();
                        let mut val = String::new();
                        for a in e.attributes().flatten() {
                            let k = a.key.as_ref();
                            let v = crate::model::xml_unescape(&a.value.to_string());
                            if k == "operator" {
                                op_s = v;
                            } else if k == "val" {
                                val = v;
                            }
                        }
                        let op_key = if op_s.is_empty() { "equal" } else { op_s.as_str() };
                        if let Some(raw_op) = crate::sort_filter::CmpOp::from_xml(op_key) {
                            use crate::sort_filter::{CmpOp, Criterion, normalize_wildcard_op};
                            let (op, val) = normalize_wildcard_op(raw_op, val, true);
                            match af_criteria.get_mut(&key) {
                                Some(c) if c.op == CmpOp::Between && c.val2.is_none() => {
                                    c.val2 = Some(val);
                                }
                                Some(c) if c.second.is_none() && c.val2.is_none() => {
                                    *c = Criterion::from_custom_pair(
                                        c.op, std::mem::take(&mut c.val), cur_custom_and, op, val,
                                    );
                                }
                                Some(_) => {}
                                None => {
                                    af_criteria.insert(key, Criterion::new(op, val));
                                }
                            }
                        }
                    }
                } else if in_filter && tag == "filters" {
                    if let (Some(col), Some(range)) = (cur_col, af_range)
                        && let Some(key) = range.1.checked_add(col).filter(|&k| k < 16_384)
                    {
                        af_lists.insert(key);
                        for a in e.attributes().flatten() {
                            if a.key.as_ref() == "blank" {
                                let v = crate::model::xml_unescape(&a.value.to_string());
                                if v == "1" || v.eq_ignore_ascii_case("true") {
                                    af_allows.entry(key).or_default().insert(String::new());
                                }
                            }
                        }
                    }
                } else if in_filter && tag == "filter" {
                    if let (Some(col), Some(range)) = (cur_col, af_range)
                        && let Some(key) = range.1.checked_add(col).filter(|&k| k < 16_384)
                    {
                        for a in e.attributes().flatten() {
                            if a.key.as_ref() == "val" {
                                let v = crate::model::xml_unescape(&a.value.to_string());
                                af_allows
                                    .entry(key)
                                    .or_default()
                                    .insert(v);
                            }
                        }
                    }
                } else if in_filter && tag == "dateGroupItem" {
                    if let (Some(col), Some(range)) = (cur_col, af_range)
                        && let Some(key) = range.1.checked_add(col).filter(|&k| k < 16_384)
                    {
                        let mut year: Option<i32> = None;
                        let mut month: Option<u32> = None;
                        let mut day: Option<u32> = None;
                        let (mut hour, mut minute, mut second) =
                            (None::<u8>, None::<u8>, None::<u8>);
                        let mut grouping = String::new();
                        for a in e.attributes().flatten() {
                            let k = a.key.as_ref();
                            let v = crate::model::xml_unescape(&a.value.to_string());
                            if k == "year" {
                                year = v.parse().ok();
                            } else if k == "month" {
                                month = v.parse().ok();
                            } else if k == "day" {
                                day = v.parse().ok();
                            } else if k == "hour" {
                                hour = v.parse().ok().filter(|&h| h <= 23);
                            } else if k == "minute" {
                                minute = v.parse().ok().filter(|&m| m <= 59);
                            } else if k == "second" {
                                second = v.parse().ok().filter(|&s| s <= 59);
                            } else if k == "dateTimeGrouping" {
                                grouping = v;
                            }
                        }
                        if let Some(y) = year {
                            use crate::sort_filter::{DateClock, DateGroupItem};
                            let clock = match (grouping.as_str(), month, day, hour, minute, second)
                            {
                                ("hour", Some(_), Some(_), Some(h), _, _) => DateClock::Hour(h),
                                ("minute", Some(_), Some(_), Some(h), Some(m), _) => {
                                    DateClock::Minute(h, m)
                                }
                                ("second", Some(_), Some(_), Some(h), Some(m), Some(s)) => {
                                    DateClock::Second(h, m, s)
                                }
                                ("hour" | "minute" | "second", ..) => continue,
                                _ => DateClock::Unspecified,
                            };
                            if grouping == "year" {
                                month = None;
                            }
                            if grouping == "month" || grouping == "year" {
                                day = None;
                            }
                            af_date_groups.entry(key).or_default().push(DateGroupItem {
                                year: y,
                                month,
                                day,
                                clock,
                            });
                        }
                    }
                } else if in_filter && tag == "colorFilter" {
                    if let (Some(col), Some(range)) = (cur_col, af_range)
                        && let Some(key) = range.1.checked_add(col).filter(|&k| k < 16_384)
                    {
                        let mut dxf_id: Option<usize> = None;
                        let mut cell_color = true;
                        let mut colors = None;
                        for a in e.attributes().flatten() {
                            let k = a.key.as_ref();
                            let v = crate::model::xml_unescape(&a.value.to_string());
                            if k == "dxfId" {
                                dxf_id = v.parse().ok();
                            } else if k == "cln:colors" {
                                colors = serde_json::from_str::<Vec<crate::sort_filter::ColorFilter>>(&v).ok();
                            } else if k == "cellColor" {
                                cell_color = v != "0" && !v.eq_ignore_ascii_case("false");
                            }
                        }
                        if cell_color {
                            match dxf_id.and_then(|id| dxfs.get(id)) {
                                Some(dxf) if dxf.fill.is_some() => {
                                    af_color_filters.insert(key, crate::sort_filter::ColorFilter::Fill(dxf.fill));
                                }
                                None => {
                                    af_color_filters.insert(key, crate::sort_filter::ColorFilter::Fill(None));
                                }
                                _ => {}
                            }
                        } else if let Some(rgb) = dxf_id.and_then(|id| dxfs.get(id)).and_then(|d| d.color) {
                            af_color_filters.insert(key, crate::sort_filter::ColorFilter::Font(rgb));
                        }
                        // An external editor may have changed the standard color.
                        if let Some(colors) = colors
                            && colors.len() > 1 && colors.first() == af_color_filters.get(&key)
                        {
                            af_multi_colors.insert(key, colors);
                        }
                    }
                } else if (in_primary_sheet_view || sheet_views_seen <= 1) && (name == "pane" || name.ends_with(":pane")) {
                    let mut x = 0u32;
                    let mut y = 0u32;
                    let mut state = String::new();
                    let mut pane_tl: Option<(u32, u32)> = None;
                    let mut pane_act: Option<String> = None;
                    for a in e.attributes().flatten() {
                        let k = a.key.as_ref();
                        let v = crate::model::xml_unescape(&a.value.to_string());
                        match k {
                            "xSplit" => x = v.parse::<f32>().unwrap_or(0.0) as u32,
                            "ySplit" => y = v.parse::<f32>().unwrap_or(0.0) as u32,
                            "state" => state = v,
                            "topLeftCell" => pane_tl = parse_cell(&v),
                            "activePane" if !v.is_empty() => pane_act = Some(v),
                            _ => {}
                        }
                    }
                    if state.starts_with("frozen") {
                        saw_pane = true;
                        freeze_x = x;
                        freeze_y = y;
                        if pane_tl.is_some() {
                            pane_frozen_top_left = pane_tl;
                        }
                        active_pane_name = pane_act;
                    } else if active_pane_name.is_none() && pane_act.is_some() {
                        active_pane_name = pane_act;
                    }
                }
            }
            Ok(Event::End(e)) => {
                depth = depth.saturating_sub(1);
                if in_filter && e.local_name().as_ref() == "filterColumn" {
                    cur_col = None;
                }
                if worksheet && (in_filter || in_views || in_ignored) {
                    scope.leave();
                    if depth == 1 {
                        in_filter = false;
                        in_views = false;
                        in_ignored = false;
                    }
                }
                if in_primary_sheet_view {
                    let nm = e.name();
                    let name = nm.as_ref();
                    if name == "sheetView" || name.ends_with(":sheetView") {
                        in_primary_sheet_view = false;
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    for (span, ()) in hidden_columns.runs() {
        out.hidden_cols.extend(span);
    }
    for (span, level) in column_levels.runs() {
        out.col_levels.extend(span.map(|c| (c, level)));
    }
    for (span, xf) in column_styles.runs() {
        out.col_xfs.extend(span.map(|c| (c, xf)));
    }
    // Excel 也会拆成多段写出整表列宽。仅在所有列都有定义时压缩，多数列的宽度作默认，
    // 只带样式等属性的列仍保留原来的隐式宽度。
    let standard = crate::layout::DEFAULT_COL_W;
    let mut split_default = false;
    if defined_through == crate::sync::MAX_COLS && out.col_default.is_none()
        && let Some((_, (px, _, _))) = widths.runs().find(|(span, (px, custom, normal))| {
            span.len() > crate::sync::MAX_COLS as usize / 2
                && (*custom || !*normal) && (*px - standard).abs() > 0.5
        })
    {
        out.col_default = Some(px);
        split_default = true;
    }
    let default = out.col_default.unwrap_or(standard);
    let mut next = 0;
    for (span, (px, custom, normal)) in widths.runs() {
        if split_default {
            out.col_widths.extend((next..span.start).map(|c| (c, standard)));
        }
        next = span.end;
        if (px - default).abs() > 0.5 && (custom || !normal || (default - standard).abs() > 0.5) {
            out.col_widths.extend(span.map(|c| (c, px)));
        }
    }
    if split_default {
        out.col_widths.extend((next..crate::sync::MAX_COLS).map(|c| (c, standard)));
    }
    if !merges_vec.is_empty() {
        out.merges = merges_vec.into();
    }
    if saw_pane && (freeze_x > 0 || freeze_y > 0) {
        out.freeze = Some((freeze_y, freeze_x));
    }
    if let Some(tl) = pane_frozen_top_left {
        out.top_left_cell = Some(tl);
    }
    out.active_cell = matched_active_cell.or(fallback_active_cell);
    if let Some(range) = af_range {
        let mut f = crate::sort_filter::Filter::new(range.0, range.1, range.2, range.3);
        // An empty list selects no values. Date-only lists use their own predicate.
        for key in af_lists {
            if !af_date_groups.contains_key(&key) {
                af_allows.entry(key).or_default();
            }
        }
        f.allows = af_allows.into();
        f.criteria = af_criteria;
        f.date_groups = af_date_groups;
        f.color_filters = af_color_filters;
        for (col, colors) in af_multi_colors {
            f.set_col_colors(col, colors);
        }
        f.top_filters = af_top_filters;
        f.dynamic_filters = af_dynamic_filters;
        out.filter = Some(f);
    }
    out
}

#[cfg(test)]
fn parse_merges(xml: &str) -> Vec<(u32, u32, u32, u32)> {
    let mut out = Vec::new();
    let mut r = Reader::from_str(xml);
    loop {
        match r.read_event() {
            Ok(Event::Empty(e)) | Ok(Event::Start(e)) if e.name().as_ref().ends_with("mergeCell") => {
                for a in e.attributes().flatten() {
                    if a.key.as_ref().ends_with("ref") {
                        let v = crate::model::xml_unescape(&a.value.to_string());
                        if let Some(rect) = parse_range(&v) {
                            out.push(rect);
                        }
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    out
}

/// "A1:B2" → (r1, c1, r2, c2)，0-based
/// Append the same small editable projection used on load. False means
/// that this is a coarse representative, not the extent of the XML record.
pub(crate) fn ignored_token(tok: &str, out: &mut Vec<(u32, u32)>) -> bool {
    if let Some((r1, c1, r2, c2)) = parse_range(tok) {
        let area = (r2 as u64 - r1 as u64 + 1).saturating_mul(c2 as u64 - c1 as u64 + 1);
        if area > 4096 {
            out.push((r1, c1));
            return false;
        }
        for r in r1..=r2 {
            for c in c1..=c2 {
                out.push((r, c));
            }
        }
    } else if let Some(pos) = parse_cell(tok) {
        out.push(pos);
    } else {
        return false;
    }
    true
}

pub(crate) fn parse_range(s: &str) -> Option<(u32, u32, u32, u32)> {
    let (a, b) = s.split_once(':')?;
    let (r1, c1) = parse_cell(a)?;
    let (r2, c2) = parse_cell(b)?;
    Some((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
}

pub(crate) fn parse_cell(s: &str) -> Option<(u32, u32)> {
    crate::a1::parse_cell_ignoring_dollar(s.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    // 每张表只带一条规则。每次加载后重新求值，不能依赖文件里缓存的隐藏行。
    fn check_custom_filter_roundtrips(
        extension: &str,
        values: &[crate::Value],
        cases: &[(crate::sort_filter::Criterion, crate::sort_filter::Criterion, &[u32])],
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut wb = crate::Workbook::new_blank();
        for (index, (input, _, _)) in cases.iter().enumerate() {
            if index > 0 {
                wb.sheets.push(crate::Sheet::new(format!("Case{index}")));
            }
            let sh = wb.sheet_mut(index);
            sh.set(0, 0, crate::Cell { value: crate::Value::text("Value"), formula: None });
            for (r, value) in (1u32..).zip(values) {
                sh.set(r, 0, crate::Cell { value: value.clone(), formula: None });
            }
            let mut filter = crate::sort_filter::Filter::new(0, 0, values.len() as u32, 0);
            filter.criteria.insert(0, input.clone());
            sh.filter = Some(filter);
        }
        for pass in 0..=2 {
            for (index, (input, decoded, rows)) in cases.iter().enumerate() {
                let sh = wb.sheet_mut(index);
                let filter = sh.filter.as_ref().unwrap();
                let criterion = &filter.criteria[&0];
                let expected = if pass == 0 { input } else { decoded };
                assert_eq!(criterion, expected, "pass {pass}, {input:?}");
                let hidden = filter.hidden_rows(sh);
                let visible: Vec<_> = (1..=values.len() as u32)
                    .filter(|r| !hidden.contains(r))
                    .collect();
                assert_eq!(visible.as_slice(), *rows, "pass {pass}, {input:?}");
                for (r, value) in (1u32..).zip(values) {
                    assert_eq!(criterion.matches(&value.display()), rows.contains(&r), "{input:?}, row {r}");
                }
                sh.filter_dirty = true;
            }
            if pass < 2 {
                let path = dir.path().join(format!("filter-{pass}.{extension}"));
                crate::xlsx::save_atomic(&path, &wb).unwrap();
                wb = crate::xlsx::load(&path).unwrap();
            }
        }
    }

    #[test]
    fn mixed_between_bounds_keep_visible_rows_after_two_xls_and_xlsx_saves() {
        use crate::sort_filter::{CmpOp::*, Criterion};
        let values = [
            crate::Value::Number(5.0),
            crate::Value::Number(15.0),
            crate::Value::Number(25.0),
            crate::Value::text("3x"),
            crate::Value::text("A"),
            crate::Value::text("B"),
            crate::Value::text("2"),
        ];
        for ext in ["xls", "xlsx"] {
            check_custom_filter_roundtrips(
                ext,
                &values,
                &[
                    (Criterion::between("10", "z"), Criterion::compound(Ge, "10", true, Le, "z"), &[2, 3, 4, 5, 6]),
                    (Criterion::between("z", "10"), Criterion::compound(Ge, "z", true, Le, "10"), &[]),
                    (Criterion::between("0a", "10"), Criterion::compound(Ge, "0a", true, Le, "10"), &[1, 7]),
                ],
            );
        }
    }

    #[test]
    fn xlsx_custom_filter_preserves_inverted_and_but_orders_between_bounds() {
        use crate::sort_filter::{CmpOp::*, Criterion};
        let inverted = Criterion::compound(Ge, "20", true, Le, "10");
        let reversed = Criterion::compound(Le, "10", true, Ge, "20");
        let either = Criterion::compound(Ge, "20", false, Le, "10");
        let mixed = Criterion::compound(Ge, "10", true, Le, "z");
        let ordered = Criterion::between("10", "20");
        check_custom_filter_roundtrips(
            "xlsx",
            &[5.0, 15.0, 25.0].map(crate::Value::Number),
            &[
                (inverted.clone(), inverted, &[]),
                (reversed.clone(), reversed, &[]),
                (either.clone(), either, &[1, 3]),
                (mixed.clone(), mixed, &[2, 3]),
                (Criterion::between("20", "10"), ordered.clone(), &[2]),
                (Criterion::compound(Ge, "10", true, Le, "20"), ordered.clone(), &[2]),
                (Criterion::compound(Le, "20", true, Ge, "10"), ordered, &[2]),
                (Criterion::compound(Ge, "5", true, Le, "25"), Criterion::between("5", "25"), &[1, 2, 3]),
            ],
        );
        let ordered = Criterion::between("5", "25");
        check_custom_filter_roundtrips(
            "xlsx",
            &[
                crate::Value::Number(5.0),
                crate::Value::Number(15.0),
                crate::Value::Number(25.0),
                crate::Value::text("3x"),
                crate::Value::text("3号"),
                crate::Value::text("15"),
            ],
            &[
                (Criterion::compound(Ge, "5", true, Le, "25"), ordered.clone(), &[1, 2, 3, 6]),
                (Criterion::compound(Le, "25", true, Ge, "5"), ordered.clone(), &[1, 2, 3, 6]),
                (Criterion::between("25", "5"), ordered, &[1, 2, 3, 6]),
            ],
        );
        let inverted = Criterion::compound(Le, "a", true, Ge, "Z");
        check_custom_filter_roundtrips(
            "xlsx",
            &["A", "m", "z"].map(crate::Value::text),
            &[
                (inverted.clone(), inverted, &[]),
                (Criterion::between("Z", "a"), Criterion::between("a", "Z"), &[1, 2, 3]),
            ],
        );
    }

    #[test]
    fn xlsx_custom_filter_keeps_wildcards_and_odd_even_tilde_escapes() {
        use crate::sort_filter::{CmpOp::*, Criterion};
        let eq = |s: &str| Criterion::new(Eq, s);
        let ne = |s: &str| Criterion::new(Ne, s);
        check_custom_filter_roundtrips(
            "xlsx",
            &["A*B", "AB", "tail", "A?B", "A~B", "A~~B", "A~*", "星?", "*start"].map(crate::Value::text),
            &[
                (eq("*~**"), eq("*~**"), &[1, 7, 9]),
                (ne("*~**"), ne("*~**"), &[2, 3, 4, 5, 6, 8]),
                (eq("*~?*"), eq("*~?*"), &[4, 8]),
                (eq("*~~*"), eq("*~~*"), &[5, 6, 7]),
                (eq("A~*"), eq("A~*"), &[]),
                (eq("A~~*"), eq("A~~*"), &[5, 6, 7]),
                (eq("A~~~*"), eq("A~~~*"), &[7]),
                (eq("A~~~~*"), eq("A~~~~*"), &[6]),
                (eq("~**"), eq("~**"), &[9]),
                (
                    Criterion::new(Ge, "A*B"),
                    Criterion::new(Ge, "A*B"),
                    &[1, 2, 3, 4, 5, 6, 7, 8],
                ),
                (Criterion::new(Contains, "~*"), eq("*~**"), &[1, 7, 9]),
                (Criterion::new(Contains, "A?B"), eq("*A?B*"), &[1, 4, 5]),
                (Criterion::new(NotContains, "~?"), ne("*~?*"), &[1, 2, 3, 5, 6, 7, 9]),
                (Criterion::new(Begins, "A~"), eq("A~~*"), &[5, 6, 7]),
                (Criterion::new(Begins, "A~~"), eq("A~~*"), &[5, 6, 7]),
                (Criterion::new(Ends, "~*"), eq("*~*"), &[7]),
                (Criterion::new(Contains, "tail"), Criterion::new(Contains, "tail"), &[3]),
                (
                    Criterion::compound(Eq, "*~**", false, Ends, "~?"),
                    Criterion::compound(Eq, "*~**", false, Eq, "*~?"),
                    &[1, 7, 8, 9],
                ),
            ],
        );
    }

    #[test]
    fn parses_merge_refs() {
        assert_eq!(parse_range("A1:B2"), Some((0, 0, 1, 1)));
        assert_eq!(parse_range("C3:C10"), Some((2, 2, 9, 2)));
        assert_eq!(parse_range("$AA$1:$AB$5"), Some((0, 26, 4, 27)));
        assert_eq!(parse_range("bad"), None);
    }

    #[test]
    fn parses_tab_color() {
        let xml = r#"<worksheet><sheetPr><tabColor rgb="0070AD47" /><outlinePr/><pageSetUpPr /></sheetPr><cols/><sheetData/></worksheet>"#;
        let lay = parse_layout(xml);
        assert_eq!(lay.tab_color, Some([0x70, 0xAD, 0x47]));
    }

    #[test]
    fn parses_tab_color_theme_indexed_tint_and_auto() {
        let mut custom_theme = crate::style_theme::DEFAULT_THEME_PALETTE.to_vec();
        custom_theme[4] = [0x5B, 0x9B, 0xD5]; // WPS Office accent1
        custom_theme[5] = [0xED, 0x7D, 0x31]; // accent2
        let mut custom_indexed = crate::style_theme::DEFAULT_INDEXED_PALETTE;
        custom_indexed[10] = [0x33, 0xCC, 0x99];

        // 1) Base theme color (WPS "主题颜色" first row)
        let xml_theme = r#"<worksheet><sheetPr><tabColor theme="4"/></sheetPr><sheetData/></worksheet>"#;
        let lay = sheet_layout_with_palettes(xml_theme, &[], false, &custom_theme, &custom_indexed);
        assert_eq!(lay.tab_color, Some([0x5B, 0x9B, 0xD5]));

        // 2) Tinted theme color (WPS "主题颜色" lighter/darker rows)
        let xml_tint = r#"<worksheet><sheetPr><tabColor theme="4" tint="0.39997558519241921"/></sheetPr><sheetData/></worksheet>"#;
        let lay = sheet_layout_with_palettes(xml_tint, &[], false, &custom_theme, &custom_indexed);
        assert_eq!(
            lay.tab_color,
            Some(crate::style_theme::tint_rgb([0x5B, 0x9B, 0xD5], 0.3999756))
        );

        // 3) Theme 0 = lt1 (white) with negative tint, Theme 1 = dk1 (black)
        let xml_lt1 = r#"<worksheet><sheetPr><tabColor theme="0" tint="-0.15"/></sheetPr><sheetData/></worksheet>"#;
        let lay = sheet_layout_with_palettes(xml_lt1, &[], false, &custom_theme, &custom_indexed);
        assert_eq!(
            lay.tab_color,
            Some(crate::style_theme::tint_rgb([0xFF, 0xFF, 0xFF], -0.15))
        );
        let xml_dk1 = r#"<worksheet><sheetPr><tabColor theme="1"/></sheetPr><sheetData/></worksheet>"#;
        let lay = sheet_layout_with_palettes(xml_dk1, &[], false, &custom_theme, &custom_indexed);
        assert_eq!(lay.tab_color, Some([0, 0, 0]));

        // 4) Indexed color (default palette + custom <indexedColors> + tint)
        let xml_idx_def = r#"<worksheet><sheetPr><tabColor indexed="51"/></sheetPr><sheetData/></worksheet>"#;
        let lay = parse_layout(xml_idx_def);
        assert_eq!(lay.tab_color, Some([255, 204, 0]));

        let xml_idx_custom = r#"<worksheet><sheetPr><tabColor indexed="10" tint="0.5"/></sheetPr><sheetData/></worksheet>"#;
        let lay = sheet_layout_with_palettes(xml_idx_custom, &[], false, &custom_theme, &custom_indexed);
        assert_eq!(
            lay.tab_color,
            Some(crate::style_theme::tint_rgb([0x33, 0xCC, 0x99], 0.5))
        );

        // 5) RGB + tint and prefixed non-self-closing <x:tabColor>
        let xml_rgb_tint = r#"<x:worksheet><x:sheetPr><x:tabColor rgb="FFFF0000" tint="-0.25"></x:tabColor></x:sheetPr><x:sheetData/></x:worksheet>"#;
        let lay = sheet_layout_with_palettes(xml_rgb_tint, &[], false, &custom_theme, &custom_indexed);
        assert_eq!(
            lay.tab_color,
            Some(crate::style_theme::tint_rgb([0xFF, 0x00, 0x00], -0.25))
        );

        // 6) Auto / system indexed >= 64 -> None
        for xml_none in [
            r#"<worksheet><sheetPr><tabColor auto="1"/></sheetPr><sheetData/></worksheet>"#,
            r#"<worksheet><sheetPr><tabColor indexed="64"/></sheetPr><sheetData/></worksheet>"#,
            r#"<worksheet><sheetPr><tabColor indexed="65"/></sheetPr><sheetData/></worksheet>"#,
        ] {
            let lay = sheet_layout_with_palettes(xml_none, &[], false, &custom_theme, &custom_indexed);
            assert_eq!(lay.tab_color, None, "{xml_none}");
        }

        // 7) Nested <extLst> elements must not clobber sheetPr/tabColor
        let xml_ext = r#"<worksheet><sheetPr><tabColor theme="5"/></sheetPr><sheetData/><extLst><ext uri="{1}"><tabColor rgb="FF112233"/></ext></extLst></worksheet>"#;
        let lay = sheet_layout_with_palettes(xml_ext, &[], false, &custom_theme, &custom_indexed);
        assert_eq!(lay.tab_color, Some([0xED, 0x7D, 0x31]));
    }

#[test]
    fn parses_cols_and_rows() {
        let xml = r#"<worksheet><cols><col min="1" max="3" width="16.0" customWidth="1"/><col min="5" max="5" width="8.43"/></cols><sheetData><row r="2" ht="30" customHeight="1"><c r="A2" s="1"/></row></sheetData></worksheet>"#;
        let lay = parse_layout(xml);
        assert_eq!(lay.col_widths.len(), 3, "第 1-3 列应为自定义宽度");
        assert_eq!(lay.col_widths[0].0, 0);
        assert!((lay.col_widths[0].1 - 133.0).abs() < 1.0); // 16 字符 × 8 + 5
        assert_eq!(lay.row_heights, vec![(1, 40.0)]);
        assert!(lay.merges.is_empty());
    }

    #[test]
    fn wide_column_spans_roundtrip_hidden_outline_and_local_widths() {
        let dir = tempfile::tempdir().unwrap();
        for span in [1024u32, 1025, crate::sync::MAX_COLS] {
            let first = u32::from(span < crate::sync::MAX_COLS);
            let end = first + span;
            let path = dir.path().join(format!("wide-{span}.xlsx"));
            crate::xlsx::save(&path, &crate::Workbook::new_blank()).unwrap();
            let part = crate::patch::sheet_targets(&path).unwrap()["Sheet1"].clone();
            let xml = format!(
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
                    <sheetFormatPr defaultColWidth="11"/>
                    <cols><col min="{}" max="{end}" width="15" customWidth="1"
                        hidden="1" outlineLevel="2"/></cols><sheetData/></worksheet>"#,
                first + 1,
            );
            crate::fixups::write_parts(&path, &[(part, xml.into_bytes())]).unwrap();
            let check = |sheet: &crate::Sheet| {
                assert_eq!(sheet.hidden_cols.len(), span as usize);
                assert_eq!(sheet.col_levels.len(), span as usize);
                for col in [first, end - 1] {
                    assert!(sheet.hidden_cols.contains(&col));
                    assert_eq!(sheet.col_levels.get(&col), Some(&2));
                    assert_eq!(sheet.cols.size(col), crate::layout::col_width_to_px(15.0));
                }
                if first > 0 {
                    let base = crate::layout::col_width_to_px(11.0);
                    assert_eq!(sheet.cols.default_size(), base);
                    for col in [0, end] {
                        assert_eq!(sheet.cols.size(col), base);
                        assert!(!sheet.hidden_cols.contains(&col));
                        assert!(!sheet.col_levels.contains_key(&col));
                    }
                } else {
                    assert_eq!(sheet.cols.default_size(), crate::layout::col_width_to_px(15.0));
                    assert_eq!(sheet.cols.len(), 0);
                }
            };
            let mut wb = crate::xlsx::load(&path).unwrap();
            check(wb.sheet(0));
            wb.sheet_mut(0).rows.set(2, 35.0);
            wb.sheet_mut(0).layout_dirty = true;
            crate::xlsx::save_atomic(&path, &wb).unwrap();
            check(crate::xlsx::load(&path).unwrap().sheet(0));
        }
    }

    #[test]
    fn overlapping_column_spans_are_clipped_and_expanded_once() {
        let repeated = r#"<col min="2" max="4294967295" width="15" hidden="1" outlineLevel="1" style="6"/>"#;
        let xml = format!(
            r#"<worksheet><cols>{}<col min="5" max="6" width="20" outlineLevel="3" style="9"/>
               <col min="16385" max="4294967295" width="11"/></cols><sheetData/></worksheet>"#,
            repeated.repeat(256),
        );
        let lay = parse_layout(&xml);
        let count = crate::sync::MAX_COLS as usize - 1;
        assert!(lay.invalid_column_bounds);
        assert_eq!(lay.col_default, None);
        assert_eq!(lay.col_widths.len(), count);
        assert_eq!(lay.hidden_cols.len(), count);
        assert_eq!(lay.col_levels.len(), count);
        assert_eq!(lay.col_xfs.len(), count);
        assert_eq!(lay.hidden_cols[0], 1);
        assert_eq!(lay.hidden_cols[count - 1], crate::sync::MAX_COLS - 1);
        assert_eq!(lay.col_levels[3], (4, 3));
        assert_eq!(lay.col_levels[5], (6, 1));
        assert_eq!(lay.col_xfs[4], (5, 9));
        assert_eq!(lay.col_widths[3], (4, crate::layout::col_width_to_px(20.0)));
        assert_eq!(lay.col_widths[5], (6, crate::layout::col_width_to_px(15.0)));
    }

    #[test]
    fn parses_zero_height_default_col_width_and_15pt_vs_13_5pt_rows() {
        // 1) zeroHeight="1" overrides defaultRowHeight -> row_default = Some(0.0), explicit positive rows kept.
        let xml_zh = r#"<worksheet><sheetFormatPr defaultRowHeight="14.25" zeroHeight="1"/><sheetData><row r="1" ht="14.25"/><row r="2" ht="13.5" customHeight="1"/><row r="3"/></sheetData></worksheet>"#;
        let lay_zh = parse_layout(xml_zh);
        assert_eq!(lay_zh.row_default, Some(0.0));
        assert_eq!(lay_zh.row_heights, vec![(0, 19.0), (1, 18.0)]);
        assert_eq!(lay_zh.auto_row_heights, vec![0]);

        // 2) defaultColWidth + narrow 72px col before/after wide col span.
        let xml_dcw = r#"<worksheet><sheetFormatPr defaultColWidth="15"/><sheetData/></worksheet>"#;
        let lay_dcw = parse_layout(xml_dcw);
        assert_eq!(lay_dcw.col_default, Some(crate::layout::col_width_to_px(15.0)));

        let xml_wide_after = r#"<worksheet><cols><col min="2" max="2" width="8.38" customWidth="1"/><col min="1" max="16384" width="15" customWidth="1"/></cols><sheetData/></worksheet>"#;
        let lay_wa = parse_layout(xml_wide_after);
        assert_eq!(lay_wa.col_default, Some(crate::layout::col_width_to_px(15.0)));
        assert_eq!(lay_wa.col_widths, vec![(1, crate::layout::DEFAULT_COL_W)]);

        // 3) defaultRowHeight="15" (20px) keeps explicit 13.5pt (18px) rows.
        let xml_15 = r#"<worksheet><sheetFormatPr defaultRowHeight="15"/><sheetData><row r="5" ht="13.5" customHeight="1"/><row r="6" ht="13.5"/></sheetData></worksheet>"#;
        let lay_15 = parse_layout(xml_15);
        assert_eq!(lay_15.row_default, Some(20.0));
        assert_eq!(lay_15.row_heights, vec![(4, 18.0), (5, 18.0)]);
        assert_eq!(lay_15.auto_row_heights, vec![5]);
    }

    #[test]
    fn parses_outline_levels() {
        let xml = r#"<worksheet><sheetData><row r="2" outlineLevel="1"><c r="A2"/></row><row r="3" outlineLevel="2"><c r="A3"/></row></sheetData></worksheet>"#;
        let lay = parse_layout(xml);
        assert_eq!(lay.row_levels, vec![(1, 1), (2, 2)], "行分级应被读出");
    }

    #[test]
    fn parses_merge_xml() {
        let xml = r#"<worksheet><mergeCells count="2"><mergeCell ref="A1:B2"/><mergeCell ref="D5:F9"/></mergeCells></worksheet>"#;
        let m = parse_merges(xml);
        assert_eq!(m, vec![(0, 0, 1, 1), (4, 3, 8, 5)]);
    }

    #[test]
    fn page_bucket_and_tall_preserve_overlapping_index_precedence() {
        // Overlapping imported merges: earlier index must win regardless of tall vs bucketed.
        let tall_first = vec![(0, 0, 100_000, 0), (10, 0, 12, 2), (2_000_000, 3, 2_000_002, 5)];
        let m1 = Merges::from(tall_first.clone());
        let mut idx1 = MergeIndex::default();
        idx1.refresh(&tall_first);
        let mut idx1_ref = MergeIndex::default();
        idx1_ref.refresh_merges(&m1);
        for (r, c, want) in [
            (10, 0, Some((0, 0, 100_000, 0))),
            (10, 1, Some((10, 0, 12, 2))),
            (50_000, 0, Some((0, 0, 100_000, 0))),
            (2_000_001, 4, Some((2_000_000, 3, 2_000_002, 5))),
            (2_000_001, 0, None),
        ] {
            assert_eq!(m1.at(r, c), want, "m1 at ({r},{c})");
            assert_eq!(idx1.at(r, c), want, "idx1 at ({r},{c})");
            assert_eq!(idx1_ref.at(r, c), want, "idx1_ref at ({r},{c})");
        }

        let short_first = vec![(10, 0, 12, 2), (0, 0, 100_000, 0)];
        let m2 = Merges::from(short_first.clone());
        let mut idx2 = MergeIndex::default();
        idx2.refresh(&short_first);
        assert_eq!(m2.at(10, 0), Some((10, 0, 12, 2)));
        assert_eq!(idx2.at(10, 0), Some((10, 0, 12, 2)));
        assert_eq!(m2.at(13, 0), Some((0, 0, 100_000, 0)));
        assert_eq!(idx2.at(13, 0), Some((0, 0, 100_000, 0)));
    }

    #[test]
    fn batch_merge_ranges_matches_sequential_semantics_including_transitive_overlaps() {
        let mut expected: Vec<MergeRect> = Vec::new();
        let mut naive_merge = |batch: &[MergeRect]| {
            for &(r1, c1, r2, c2) in batch {
                let (r1, r2) = (r1.min(r2), r1.max(r2));
                let (c1, c2) = (c1.min(c2), c1.max(c2));
                if r1 == r2 && c1 == c2 {
                    continue;
                }
                expected.retain(|&(a, b, cc, d)| a > r2 || cc < r1 || b > c2 || d < c1);
                expected.push((r1, c1, r2, c2));
            }
            expected.sort_unstable();
        };

        let base: Vec<MergeRect> = vec![
            (10, 0, 11, 1),     // killed by incoming X (which is later killed by Y)
            (0, 10, 50_000, 10), // tall existing merge
            (500, 0, 502, 2),
            (1000, 1, 1001, 3),
        ];
        let incoming: Vec<MergeRect> = vec![
            (0, 0, 1, 1),        // A: killed by B
            (1, 1, 2, 2),        // B: kills A, killed by C
            (2, 2, 3, 3),        // C: kills B, survives
            (11, 1, 12, 2),      // X: kills existing (10,0,11,1), killed by Y
            (12, 2, 13, 3),      // Y: kills X, survives
            (25_000, 9, 25_001, 11), // kills tall existing merge
            (500, 0, 502, 2),    // exact duplicate
            (500, 0, 502, 2),    // exact duplicate again
            (7, 7, 7, 7),        // single cell ignored
            (800, 5, 799, 4),    // reversed coords normalized
            (0, 20, 60_000, 20), // tall incoming
            (100, 20, 101, 21),  // kills tall incoming
        ];

        naive_merge(&base);
        naive_merge(&incoming);

        let mut actual = Merges::new();
        assert!(actual.merge_ranges(base));
        assert!(actual.merge_ranges(incoming));
        assert_eq!(actual.as_ref(), expected.as_slice());

        // Verify spatial queries match brute force on all corners and interiors.
        for &(r1, c1, r2, c2) in &expected {
            assert_eq!(actual.at(r1, c1), Some((r1, c1, r2, c2)));
            assert_eq!(actual.at(r2, c2), Some((r1, c1, r2, c2)));
        }
        assert_eq!(actual.at(0, 0), None);
        assert_eq!(actual.at(10, 0), None);
        assert_eq!(actual.at(0, 10), None);
        assert_eq!(actual.at(0, 20), None);
    }

    #[test]
    fn merges_overlapping_rect_matches_bruteforce_including_multipage_tall_and_overflow() {
        let rects: Vec<MergeRect> = vec![
            (0, 0, 1, 2),                // page 0
            (254, 1, 260, 3),            // spans pages 0..=1 (multi-page dedup!)
            (510, 4, 1025, 5),           // spans pages 1..=4
            (100, 10, 20_000, 12),       // tall merge (>16 pages)
            (1_048_570, 0, 1_048_600, 2), // crosses MAX_DENSE_PAGES (4096) into overflow
            (2_000_000, 3, 2_000_010, 5), // deep overflow bucket
        ];
        let merges = Merges::from(rects.clone());
        let mut idx = MergeIndex::default();
        idx.refresh_merges(&merges);

        let queries = [
            (0, 0, 0, 0),
            (0, 0, 500, 20),
            (255, 0, 257, 5),
            (256, 2, 256, 2),
            (300, 0, 509, 9),
            (500, 11, 15_000, 11),
            (0, 0, 1_048_575, 16_383),
            (1_048_500, 0, 1_048_700, 5),
            (1_999_999, 0, 2_000_020, 6),
            (3_000_000, 0, 3_000_100, 10),
            (5, 5, 4, 5), // inverted r1 > r2
            (5, 6, 10, 5), // inverted c1 > c2
        ];
        for (r1, c1, r2, c2) in queries {
            let expected: Vec<MergeRect> = if r1 > r2 || c1 > c2 {
                Vec::new()
            } else {
                rects
                    .iter()
                    .copied()
                    .filter(|&m| rects_overlap(m, (r1, c1, r2, c2)))
                    .collect()
            };
            assert_eq!(
                merges.any_overlapping_rect(r1, c1, r2, c2),
                !expected.is_empty(),
                "any_overlapping_rect mismatch for ({r1},{c1},{r2},{c2})"
            );
            assert_eq!(
                idx.any_overlapping_rect(r1, c1, r2, c2),
                !expected.is_empty(),
                "MergeIndex::any_overlapping_rect mismatch for ({r1},{c1},{r2},{c2})"
            );
            assert_eq!(
                merges.overlapping_rect(r1, c1, r2, c2),
                expected,
                "overlapping_rect mismatch for ({r1},{c1},{r2},{c2})"
            );
            assert_eq!(
                idx.overlapping_rect(r1, c1, r2, c2),
                expected,
                "MergeIndex::overlapping_rect mismatch for ({r1},{c1},{r2},{c2})"
            );
        }
        assert_eq!(merges.max_row(), Some(2_000_010));
        assert_eq!(merges.max_col(), Some(12));
        assert!(!Merges::new().any_overlapping_rect(0, 0, 100, 100));
        assert!(Merges::new().overlapping_rect(0, 0, 100, 100).is_empty());
    }
}


pub type MergeRect = (u32, u32, u32, u32);

fn next_merge_revision() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

const MERGE_PAGE_SHIFT: u32 = 8; // 256 rows per page
const TALL_PAGE_LIMIT: u32 = 16; // spans > 16 pages go into `tall`
const MAX_DENSE_PAGES: usize = 4096; // covers rows 0..1_048_576 in O(1)

#[derive(Clone, Debug, Default)]
struct PageBucket {
    entries: Vec<(usize, MergeRect)>,
    ends: Vec<u32>,
}

impl PageBucket {
    fn finalize(&mut self) {
        if self.entries.len() > 1
            && !self
                .entries
                .windows(2)
                .all(|w| (w[0].1.0, w[0].0) <= (w[1].1.0, w[1].0))
        {
            self.entries.sort_unstable_by_key(|&(i, rect)| (rect.0, i));
        }
        self.ends.clear();
        self.ends.reserve(self.entries.len());
        let mut bottom = 0u32;
        for &(_, rect) in &self.entries {
            bottom = bottom.max(rect.2);
            self.ends.push(bottom);
        }
    }
}

#[derive(Clone, Debug, Default)]
struct MergesMeta {
    max_row: Option<u32>,
    max_col: Option<u32>,
    dense_buckets: Vec<PageBucket>,
    overflow_buckets: HashMap<u32, PageBucket>,
    tall: Vec<(usize, MergeRect)>,
}

impl MergesMeta {
    fn build(rects: &[MergeRect]) -> Self {
        if rects.is_empty() {
            return Self::default();
        }
        let mut max_r = 0u32;
        let mut max_c = 0u32;
        let mut max_dense_page: Option<usize> = None;
        for &(r1, c1, r2, c2) in rects {
            max_r = max_r.max(r2);
            max_c = max_c.max(c2);
            if r1 <= r2 && c1 <= c2 {
                let p1 = r1 >> MERGE_PAGE_SHIFT;
                let p2 = r2 >> MERGE_PAGE_SHIFT;
                if p2 - p1 < TALL_PAGE_LIMIT && (p2 as usize) < MAX_DENSE_PAGES {
                    let p2_u = p2 as usize;
                    max_dense_page = Some(max_dense_page.map_or(p2_u, |cur| cur.max(p2_u)));
                }
            }
        }

        let mut dense_buckets = match max_dense_page {
            Some(mp) => vec![PageBucket::default(); mp + 1],
            None => Vec::new(),
        };
        let mut overflow_buckets: HashMap<u32, PageBucket> = HashMap::new();
        let mut tall: Vec<(usize, MergeRect)> = Vec::new();

        for (idx, &rect) in rects.iter().enumerate() {
            let (r1, c1, r2, c2) = rect;
            if r1 > r2 || c1 > c2 {
                continue;
            }
            let p1 = r1 >> MERGE_PAGE_SHIFT;
            let p2 = r2 >> MERGE_PAGE_SHIFT;
            if p2 - p1 >= TALL_PAGE_LIMIT {
                tall.push((idx, rect));
            } else {
                for p in p1..=p2 {
                    if let Some(bucket) = dense_buckets.get_mut(p as usize) {
                        bucket.entries.push((idx, rect));
                    } else {
                        overflow_buckets.entry(p).or_default().entries.push((idx, rect));
                    }
                }
            }
        }

        for bucket in &mut dense_buckets {
            if !bucket.entries.is_empty() {
                bucket.finalize();
            }
        }
        for bucket in overflow_buckets.values_mut() {
            bucket.finalize();
        }

        Self {
            max_row: Some(max_r),
            max_col: Some(max_c),
            dense_buckets,
            overflow_buckets,
            tall,
        }
    }

    #[inline]
    fn at(&self, r: u32, c: u32) -> Option<MergeRect> {
        if r > self.max_row? || c > self.max_col? {
            return None;
        }
        let mut best: Option<(usize, MergeRect)> = None;
        // `tall` is ordered by ascending original index, so the first match is minimal in `tall`.
        for &(idx, rect) in &self.tall {
            if rect.0 <= r && r <= rect.2 && rect.1 <= c && c <= rect.3 {
                best = Some((idx, rect));
                break;
            }
        }
        let page = r >> MERGE_PAGE_SHIFT;
        let bucket = if let Some(b) = self.dense_buckets.get(page as usize) {
            (!b.entries.is_empty()).then_some(b)
        } else {
            self.overflow_buckets.get(&page)
        };
        if let Some(bucket) = bucket {
            let entries = &bucket.entries;
            let slice = if entries.len() <= 8 {
                entries.as_slice()
            } else {
                let start = bucket.ends.partition_point(|&end| end < r);
                let end = entries.partition_point(|&(_, rect)| rect.0 <= r);
                if start < end {
                    &entries[start..end]
                } else {
                    &[]
                }
            };
            for &(idx, rect) in slice {
                if let Some((best_idx, _)) = best
                    && idx >= best_idx
                {
                    continue;
                }
                if rect.0 <= r && r <= rect.2 && rect.1 <= c && c <= rect.3 {
                    best = Some((idx, rect));
                }
            }
        }
        best.map(|(_, rect)| rect)
    }

    fn any_overlapping_rect(&self, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
        if r1 > r2 || c1 > c2 {
            return false;
        }
        let Some(max_r) = self.max_row else {
            return false;
        };
        let Some(max_c) = self.max_col else {
            return false;
        };
        if r1 > max_r || c1 > max_c {
            return false;
        }
        let query = (r1, c1, r2, c2);
        for &(_, rect) in &self.tall {
            if rects_overlap(rect, query) {
                return true;
            }
        }
        let r2_clamped = r2.min(max_r);
        let p1 = r1 >> MERGE_PAGE_SHIFT;
        let p2 = r2_clamped >> MERGE_PAGE_SHIFT;
        let bucket_hits = |bucket: &PageBucket| -> bool {
            let entries = &bucket.entries;
            if entries.is_empty() {
                return false;
            }
            let slice = if entries.len() <= 8 {
                entries.as_slice()
            } else {
                let start = bucket.ends.partition_point(|&end| end < r1);
                let end = entries.partition_point(|&(_, rect)| rect.0 <= r2_clamped);
                if start < end {
                    &entries[start..end]
                } else {
                    &[]
                }
            };
            slice.iter().any(|&(_, rect)| rects_overlap(rect, query))
        };

        if !self.dense_buckets.is_empty() {
            let dense_hi = p2.min((self.dense_buckets.len() - 1) as u32);
            if p1 <= dense_hi {
                for p in p1..=dense_hi {
                    if bucket_hits(&self.dense_buckets[p as usize]) {
                        return true;
                    }
                }
            }
        }
        if !self.overflow_buckets.is_empty() {
            let ov_p1 = p1.max(self.dense_buckets.len() as u32);
            if ov_p1 <= p2 {
                let span = (p2 - ov_p1) as usize;
                if self.overflow_buckets.len() <= span {
                    for (&p, bucket) in &self.overflow_buckets {
                        if p >= ov_p1 && p <= p2 && bucket_hits(bucket) {
                            return true;
                        }
                    }
                } else {
                    for p in ov_p1..=p2 {
                        if let Some(bucket) = self.overflow_buckets.get(&p)
                            && bucket_hits(bucket)
                        {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    fn overlapping_rect(&self, r1: u32, c1: u32, r2: u32, c2: u32) -> Vec<MergeRect> {
        if r1 > r2 || c1 > c2 {
            return Vec::new();
        }
        let Some(max_r) = self.max_row else {
            return Vec::new();
        };
        let Some(max_c) = self.max_col else {
            return Vec::new();
        };
        if r1 > max_r || c1 > max_c {
            return Vec::new();
        }
        let query = (r1, c1, r2, c2);
        let r2_clamped = r2.min(max_r);
        let p1 = r1 >> MERGE_PAGE_SHIFT;
        let p2 = r2_clamped >> MERGE_PAGE_SHIFT;
        let mut hits: Vec<(usize, MergeRect)> = Vec::new();
        for &(idx, rect) in &self.tall {
            if rects_overlap(rect, query) {
                hits.push((idx, rect));
            }
        }
        let mut collect_bucket = |p: u32, bucket: &PageBucket| {
            let entries = &bucket.entries;
            if entries.is_empty() {
                return;
            }
            let slice = if entries.len() <= 8 {
                entries.as_slice()
            } else {
                let start = bucket.ends.partition_point(|&end| end < r1);
                let end = entries.partition_point(|&(_, rect)| rect.0 <= r2_clamped);
                if start < end {
                    &entries[start..end]
                } else {
                    &[]
                }
            };
            for &(idx, rect) in slice {
                if (p == p1 || (rect.0 >> MERGE_PAGE_SHIFT) == p) && rects_overlap(rect, query) {
                    hits.push((idx, rect));
                }
            }
        };

        if !self.dense_buckets.is_empty() {
            let dense_hi = p2.min((self.dense_buckets.len() - 1) as u32);
            if p1 <= dense_hi {
                for p in p1..=dense_hi {
                    collect_bucket(p, &self.dense_buckets[p as usize]);
                }
            }
        }
        if !self.overflow_buckets.is_empty() {
            let ov_p1 = p1.max(self.dense_buckets.len() as u32);
            if ov_p1 <= p2 {
                let span = (p2 - ov_p1) as usize;
                if self.overflow_buckets.len() <= span {
                    for (&p, bucket) in &self.overflow_buckets {
                        if p >= ov_p1 && p <= p2 {
                            collect_bucket(p, bucket);
                        }
                    }
                } else {
                    for p in ov_p1..=p2 {
                        if let Some(bucket) = self.overflow_buckets.get(&p) {
                            collect_bucket(p, bucket);
                        }
                    }
                }
            }
        }
        hits.sort_unstable_by_key(|&(idx, _)| idx);
        hits.into_iter().map(|(_, rect)| rect).collect()
    }
}

#[inline]
fn rects_overlap(a: MergeRect, b: MergeRect) -> bool {
    a.0 <= b.2 && a.2 >= b.0 && a.1 <= b.3 && a.3 >= b.1
}

#[inline]
fn rect_contains(outer: MergeRect, inner: MergeRect) -> bool {
    outer.0 <= inner.0 && outer.1 <= inner.1 && outer.2 >= inner.2 && outer.3 >= inner.3
}

/// Temporary fine-grained page-bucket conflict index for O(K + M) batch `merge_ranges`.
#[derive(Default)]
struct ConflictIndex {
    buckets: std::collections::BTreeMap<u32, Vec<MergeRect>>,
    tall: Vec<MergeRect>,
}

impl ConflictIndex {
    const SHIFT: u32 = 4; // 16 rows per bucket
    const TALL_SPAN: u32 = 16; // > 256 rows goes to `tall`

    fn insert(&mut self, rect: MergeRect) {
        let p1 = rect.0 >> Self::SHIFT;
        let p2 = rect.2 >> Self::SHIFT;
        if p2 - p1 >= Self::TALL_SPAN {
            self.tall.push(rect);
        } else {
            for p in p1..=p2 {
                self.buckets.entry(p).or_default().push(rect);
            }
        }
    }

    fn overlaps_status(&self, rect: MergeRect) -> (bool, bool) {
        for &o in &self.tall {
            if rects_overlap(o, rect) {
                return (true, rect_contains(o, rect));
            }
        }
        let p1 = rect.0 >> Self::SHIFT;
        let p2 = rect.2 >> Self::SHIFT;
        if p2 - p1 < Self::TALL_SPAN {
            for p in p1..=p2 {
                if let Some(list) = self.buckets.get(&p) {
                    for &o in list {
                        if rects_overlap(o, rect) {
                            return (true, rect_contains(o, rect));
                        }
                    }
                }
            }
        } else {
            for (_, list) in self.buckets.range(p1..=p2) {
                for &o in list {
                    if rects_overlap(o, rect) {
                        return (true, rect_contains(o, rect));
                    }
                }
            }
        }
        (false, false)
    }

    #[inline]
    fn overlaps_any(&self, rect: MergeRect) -> bool {
        self.overlaps_status(rect).0
    }
}

/// Sweep inclusive row intervals. Active column intervals remain disjoint,
/// so only the last one starting at or before the new right edge can collide.
/// Unlike row buckets this stays O(n log n) even for very wide or tall blocks.
pub(crate) fn are_disjoint(rects: &[MergeRect]) -> bool {
    if rects.len() <= 32 {
        return rects.iter().enumerate().all(|(i, &rect)| {
            rect.0 <= rect.2 && rect.1 <= rect.3
                && !rects[..i].iter().any(|&other| rects_overlap(rect, other))
        });
    }
    let mut events = Vec::with_capacity(2 * rects.len());
    for &(top, left, bottom, right) in rects {
        if top > bottom || left > right {
            return false;
        }
        // Starts sort before ends on the same row, including one-row merges.
        events.push((top, false, left, right));
        events.push((bottom, true, left, right));
    }
    events.sort_unstable();
    let mut active = std::collections::BTreeMap::new();
    for (_, ending, left, right) in events {
        if ending {
            active.remove(&left);
        } else {
            if active.range(..=right).next_back().is_some_and(|(_, &end)| end >= left) {
                return false;
            }
            active.insert(left, right);
        }
    }
    true
}

pub(crate) fn groups_overlap(
    existing: impl Iterator<Item = MergeRect>, mut incoming: impl Iterator<Item = MergeRect>,
) -> bool {
    let mut existing = existing.peekable();
    if existing.peek().is_none() { return false; }
    let mut index = ConflictIndex::default();
    for rect in existing { index.insert(rect); }
    incoming.any(|rect| index.overlaps_any(rect))
}

#[derive(Debug)]
struct MergesInner {
    rects: Vec<MergeRect>,
    revision: u64,
    sorted: bool,
    max_row: Option<u32>,
    meta: std::sync::OnceLock<MergesMeta>,
}

impl Clone for MergesInner {
    fn clone(&self) -> Self {
        Self {
            rects: self.rects.clone(),
            revision: next_merge_revision(),
            sorted: self.sorted,
            max_row: self.max_row,
            meta: std::sync::OnceLock::new(),
        }
    }
}

/// Copy-on-write merge list with monotonic `revision()`, cached `max_row()` / `max_col()`,
/// and built-in 256-row page-bucketed spatial lookup (`at(r, c)`).
#[derive(Clone, Debug)]
pub struct Merges(std::sync::Arc<MergesInner>);

impl Default for Merges {
    fn default() -> Self {
        static EMPTY: std::sync::OnceLock<std::sync::Arc<MergesInner>> = std::sync::OnceLock::new();
        Self(
            EMPTY
                .get_or_init(|| {
                    std::sync::Arc::new(MergesInner {
                        rects: Vec::new(),
                        revision: 0,
                        sorted: true,
                        max_row: None,
                        meta: std::sync::OnceLock::from(MergesMeta::default()),
                    })
                })
                .clone(),
        )
    }
}

impl From<Vec<MergeRect>> for Merges {
    fn from(rects: Vec<MergeRect>) -> Self {
        if rects.is_empty() {
            return Self::default();
        }
        Self(std::sync::Arc::new(MergesInner {
            rects,
            revision: next_merge_revision(),
            sorted: false,
            max_row: None,
            meta: std::sync::OnceLock::new(),
        }))
    }
}

impl FromIterator<MergeRect> for Merges {
    fn from_iter<T: IntoIterator<Item = MergeRect>>(iter: T) -> Self {
        let rects: Vec<MergeRect> = iter.into_iter().collect();
        Self::from(rects)
    }
}

impl Merges {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn revision(&self) -> u64 {
        self.0.revision
    }

    #[inline]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }

    #[inline]
    fn meta(&self) -> &MergesMeta {
        self.0.meta.get_or_init(|| MergesMeta::build(&self.0.rects))
    }

    #[inline]
    pub fn max_row(&self) -> Option<u32> {
        if self.0.rects.is_empty() {
            return None;
        }
        self.meta().max_row
    }

    #[inline]
    pub fn max_col(&self) -> Option<u32> {
        if self.0.rects.is_empty() {
            return None;
        }
        self.meta().max_col
    }

    #[inline]
    pub fn at(&self, r: u32, c: u32) -> Option<MergeRect> {
        if self.0.rects.is_empty() {
            return None;
        }
        self.meta().at(r, c)
    }

    /// Spatial range overlap test using 256-row page buckets (`O(pages_hit * log M_page + |tall|)`).
    #[inline]
    pub fn any_overlapping_rect(&self, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
        if self.0.rects.is_empty() || r1 > r2 || c1 > c2 {
            return false;
        }
        self.meta().any_overlapping_rect(r1, c1, r2, c2)
    }

    /// Return all merges overlapping `(r1, c1, r2, c2)` in their original list order, without
    /// scanning merges outside the queried row pages (except `tall` merges spanning >=16 pages).
    pub fn overlapping_rect(&self, r1: u32, c1: u32, r2: u32, c2: u32) -> Vec<MergeRect> {
        if self.0.rects.is_empty() || r1 > r2 || c1 > c2 {
            return Vec::new();
        }
        self.meta().overlapping_rect(r1, c1, r2, c2)
    }

    pub fn merge_range(&mut self, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
        let (r1, r2) = (r1.min(r2), r1.max(r2));
        let (c1, c2) = (c1.min(c2), c1.max(c2));
        if r1 == r2 && c1 == c2 {
            return false;
        }
        let rect = (r1, c1, r2, c2);
        let inner = std::sync::Arc::make_mut(&mut self.0);
        inner.revision = next_merge_revision();
        inner.meta.take();

        // O(1) amortized fast path for sequential non-overlapping row-order merges (e.g. 50k-row Merge Across).
        if inner.sorted && inner.max_row.is_none_or(|mr| r1 > mr) {
            inner.rects.push(rect);
            inner.max_row = Some(r2);
            return true;
        }

        if inner.sorted {
            inner
                .rects
                .retain(|&(a, b, cc, d)| a > r2 || cc < r1 || b > c2 || d < c1);
            let pos = inner.rects.partition_point(|&m| m < rect);
            inner.rects.insert(pos, rect);
            inner.max_row = inner.rects.iter().map(|m| m.2).max();
            return true;
        }

        inner
            .rects
            .retain(|&(a, b, cc, d)| a > r2 || cc < r1 || b > c2 || d < c1);
        inner.rects.push(rect);
        inner.rects.sort_unstable();
        inner.sorted = true;
        inner.max_row = inner.rects.iter().map(|m| m.2).max();
        true
    }

    pub fn merge_ranges(&mut self, incoming: impl IntoIterator<Item = MergeRect>) -> bool {
        let normalized: Vec<MergeRect> = incoming
            .into_iter()
            .filter_map(|(r1, c1, r2, c2)| {
                let (r1, r2) = (r1.min(r2), r1.max(r2));
                let (c1, c2) = (c1.min(c2), c1.max(c2));
                (r1 != r2 || c1 != c2).then_some((r1, c1, r2, c2))
            })
            .collect();
        if normalized.is_empty() {
            return false;
        }
        let rects: &mut Vec<MergeRect> = &mut *self;
        if normalized.len() <= 4 && rects.len() <= 32 {
            if !rects.is_empty() {
                rects.retain(|&existing| normalized.iter().all(|&inc| !rects_overlap(existing, inc)));
            }
            for rect in normalized {
                rects.retain(|&existing| !rects_overlap(existing, rect));
                rects.push(rect);
            }
            rects.sort_unstable();
            return true;
        }

        // Process incoming in reverse: an incoming rect survives iff no later incoming rect
        // overlaps it, and every incoming rect (even one killed by a later rect) kills any
        // earlier incoming or existing rect it overlaps.
        let mut seen = ConflictIndex::default();
        let mut kept_incoming = Vec::with_capacity(normalized.len());
        for rect in normalized.into_iter().rev() {
            let (overlaps, covered) = seen.overlaps_status(rect);
            if !overlaps {
                kept_incoming.push(rect);
            }
            if !covered {
                seen.insert(rect);
            }
        }
        if !rects.is_empty() {
            rects.retain(|&existing| !seen.overlaps_any(existing));
        }
        rects.extend(kept_incoming);
        rects.sort_unstable();
        true
    }

    /// 拆掉与给定区域相交的所有合并
    pub fn unmerge_range(&mut self, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
        if self.0.rects.is_empty() {
            return false;
        }
        let (r1, r2) = (r1.min(r2), r1.max(r2));
        let (c1, c2) = (c1.min(c2), c1.max(c2));
        if !self.any_overlapping_rect(r1, c1, r2, c2) {
            return false;
        }
        let before = self.0.rects.len();
        let rects: &mut Vec<MergeRect> = &mut *self;
        rects.retain(|&(a, b, cc, d)| a > r2 || cc < r1 || b > c2 || d < c1);
        rects.len() != before
    }

    /// 批量拆掉与任一给定区域相交的所有合并（单遍 O(M) 过滤，避免对每个合并循环调用 O(M²)）
    pub fn unmerge_rects(&mut self, incoming: &[(u32, u32, u32, u32)]) -> bool {
        if self.0.rects.is_empty() || incoming.is_empty() {
            return false;
        }
        let mut norm: Vec<MergeRect> = incoming
            .iter()
            .map(|&(r1, c1, r2, c2)| (r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
            .collect();
        norm.sort_unstable();
        if !norm
            .iter()
            .any(|&(r1, c1, r2, c2)| self.any_overlapping_rect(r1, c1, r2, c2))
        {
            return false;
        }
        let mut prefix_max_r2 = Vec::with_capacity(norm.len());
        let mut cur_max = 0u32;
        for &(_, _, r2, _) in &norm {
            cur_max = cur_max.max(r2);
            prefix_max_r2.push(cur_max);
        }
        let before = self.0.rects.len();
        let rects: &mut Vec<MergeRect> = &mut *self;
        rects.retain(|&(a, b, cc, d)| {
            let start = prefix_max_r2.partition_point(|&end| end < a);
            let end = norm.partition_point(|r| r.0 <= cc);
            !norm[start..end]
                .iter()
                .any(|&(r1, c1, r2, c2)| a <= r2 && cc >= r1 && b <= c2 && d >= c1)
        });
        rects.len() != before
    }
}

impl std::ops::Deref for Merges {
    type Target = Vec<MergeRect>;
    fn deref(&self) -> &Self::Target {
        &self.0.rects
    }
}

impl std::ops::DerefMut for Merges {
    fn deref_mut(&mut self) -> &mut Self::Target {
        let inner = std::sync::Arc::make_mut(&mut self.0);
        inner.revision = next_merge_revision();
        inner.sorted = false;
        inner.max_row = None;
        inner.meta.take();
        &mut inner.rects
    }
}

impl AsRef<[MergeRect]> for Merges {
    fn as_ref(&self) -> &[MergeRect] {
        &self.0.rects
    }
}

impl PartialEq for Merges {
    fn eq(&self, other: &Self) -> bool {
        self.0.revision == other.0.revision || self.0.rects == other.0.rects
    }
}

impl Eq for Merges {}

impl PartialEq<Vec<MergeRect>> for Merges {
    fn eq(&self, other: &Vec<MergeRect>) -> bool {
        self.0.rects.as_slice() == other.as_slice()
    }
}

impl PartialEq<[MergeRect]> for Merges {
    fn eq(&self, other: &[MergeRect]) -> bool {
        self.0.rects.as_slice() == other
    }
}

impl PartialEq<&[MergeRect]> for Merges {
    fn eq(&self, other: &&[MergeRect]) -> bool {
        self.0.rects.as_slice() == *other
    }
}

impl<const N: usize> PartialEq<[MergeRect; N]> for Merges {
    fn eq(&self, other: &[MergeRect; N]) -> bool {
        self.0.rects.as_slice() == other.as_slice()
    }
}

impl IntoIterator for Merges {
    type Item = MergeRect;
    type IntoIter = std::vec::IntoIter<MergeRect>;
    fn into_iter(self) -> Self::IntoIter {
        std::sync::Arc::unwrap_or_clone(self.0).rects.into_iter()
    }
}

impl<'a> IntoIterator for &'a Merges {
    type Item = &'a MergeRect;
    type IntoIter = std::slice::Iter<'a, MergeRect>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.rects.iter()
    }
}

impl<'a> IntoIterator for &'a mut Merges {
    type Item = &'a mut MergeRect;
    type IntoIter = std::slice::IterMut<'a, MergeRect>;
    fn into_iter(self) -> Self::IntoIter {
        (&mut **self).iter_mut()
    }
}

/// 256-row page-bucketed spatial index with a separate `tall` list for >16-page merges.
/// Retains source indices so overlapping imported merges keep their original precedence.
#[derive(Default, Clone, Debug)]
pub struct MergeIndex {
    revision: Option<u64>,
    shared: Option<std::sync::Arc<MergesInner>>,
    source: Vec<MergeRect>,
    meta: MergesMeta,
}

impl MergeIndex {
    /// O(1) revision-checked refresh against `Sheet::merges`, sharing the CoW `MergesMeta` index.
    pub fn refresh_merges(&mut self, merges: &Merges) {
        let rev = merges.revision();
        if self.revision == Some(rev) {
            return;
        }
        self.shared = Some(merges.0.clone());
        self.revision = Some(rev);
        self.source.clear();
    }

    pub fn refresh(&mut self, merges: &[MergeRect]) {
        if self.revision.is_none() && self.shared.is_none() && self.source == merges {
            return;
        }
        self.shared = None;
        self.revision = None;
        self.source.clear();
        self.source.extend_from_slice(merges);
        self.meta = MergesMeta::build(&self.source);
    }

    #[inline]
    fn active_meta(&self) -> &MergesMeta {
        if let Some(ref inner) = self.shared {
            inner.meta.get_or_init(|| MergesMeta::build(&inner.rects))
        } else {
            &self.meta
        }
    }

    #[inline]
    pub fn max_row(&self) -> Option<u32> {
        self.active_meta().max_row
    }

    #[inline]
    pub fn max_col(&self) -> Option<u32> {
        self.active_meta().max_col
    }

    #[inline]
    pub fn at(&self, r: u32, c: u32) -> Option<MergeRect> {
        self.active_meta().at(r, c)
    }

    #[inline]
    pub fn any_overlapping_rect(&self, r1: u32, c1: u32, r2: u32, c2: u32) -> bool {
        self.active_meta().any_overlapping_rect(r1, c1, r2, c2)
    }

    pub fn overlapping_rect(&self, r1: u32, c1: u32, r2: u32, c2: u32) -> Vec<MergeRect> {
        self.active_meta().overlapping_rect(r1, c1, r2, c2)
    }
}

#[cfg(test)]
mod open_view_tests {
    use super::*;

    #[test]
    fn parse_layout_reads_tab_selected_top_left_frozen_pane_and_active_selection() {
        // 1) Normal sheet with secondary sheetView that must be ignored.
        let xml_normal = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetViews>
    <sheetView tabSelected="1" topLeftCell="B12" workbookViewId="0">
      <selection activeCell="D15" sqref="D15:E20"/>
    </sheetView>
    <sheetView topLeftCell="Z99" workbookViewId="1">
      <selection activeCell="Z99" sqref="Z99"/>
    </sheetView>
  </sheetViews>
  <sheetData/>
</worksheet>"#;
        let lay = parse_layout(xml_normal);
        assert!(lay.tab_selected);
        assert_eq!(lay.top_left_cell, Some((11, 1)));
        assert_eq!(lay.active_cell, Some((14, 3)));

        // 2) Frozen-pane sheet: <pane topLeftCell> overrides <sheetView topLeftCell="A1">
        //    and <selection pane="bottomRight"> matches activePane="bottomRight".
        let xml_frozen = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetViews>
    <sheetView topLeftCell="A1" workbookViewId="0">
      <pane xSplit="1" ySplit="2" topLeftCell="B50" activePane="bottomRight" state="frozen"/>
      <selection pane="topLeft" activeCell="A1" sqref="A1"/>
      <selection pane="bottomRight" activeCell="E55" sqref="E55:F60"/>
    </sheetView>
  </sheetViews>
  <sheetData/>
</worksheet>"#;
        let lay_frozen = parse_layout(xml_frozen);
        assert!(!lay_frozen.tab_selected);
        assert_eq!(lay_frozen.freeze, Some((2, 1)));
        assert_eq!(lay_frozen.top_left_cell, Some((49, 1)));
        assert_eq!(lay_frozen.active_cell, Some((54, 4)));

        // 3) Fallback to sqref when activeCell is omitted.
        let xml_sqref_only = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetViews>
    <sheetView workbookViewId="0">
      <selection sqref="C8:D10"/>
    </sheetView>
  </sheetViews>
  <sheetData/>
</worksheet>"#;
        let lay_sqref = parse_layout(xml_sqref_only);
        assert_eq!(lay_sqref.top_left_cell, None);
        assert_eq!(lay_sqref.active_cell, Some((7, 2)));
    }
}
