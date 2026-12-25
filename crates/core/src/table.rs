//! Excel 表格对象（ListObject）：读取 / 写回 / 结构化引用展开。
//!
//! 表格在文件里是独立的部件：`xl/tables/tableN.xml`，
//! 工作表 XML 里用 `<tableParts><tablePart r:id="rIdN"/></tableParts>` 引它。
//! 结构化引用（`Table1[金额]`）在求值前展开成 A1 区域。

use std::collections::{HashMap, BTreeMap};
use std::path::Path;

mod carry;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Table {
    /// 程序用的名字（不能有空格），公式里写这个
    pub name: String,
    /// 显示名（默认同 name）
    pub display: String,
    /// 表格区域（含标题行、含汇总行）
    pub range: (u32, u32, u32, u32),
    /// 列名，顺序与列一致
    pub columns: Vec<String>,
    /// 列稳定标识（tableColumn/@id）；列重命名保持不变
    pub column_ids: Vec<u32>,
    /// 首行是不是标题
    pub header_row: bool,
    /// 末行是不是汇总行
    pub totals_row: bool,
    /// 表格样式名（OOXML tableStyleInfo/@name，默认 TableStyleMedium2）
    pub style_name: String,
    /// 汇总行逐列函数名（OOXML tableColumn/@totalsRowFunction："sum"/"average"/"count"/"countNums"/"max"/"min"/"stdDev"/"var"/"none"）
    pub totals_fns: Vec<String>,
    /// Calculated column definitions, based at the first data row.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub calculated_columns: BTreeMap<String, String>,
    /// The ListObject owns its criteria. A legacy sheet-level filter at this exact
    /// range takes precedence until another worksheet filter is installed.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "filter_wire")]
    pub filter: Option<Box<crate::sort_filter::Filter>>,
}

mod filter_wire {
    use crate::{cell_shift_patch::OverlayFilter, sort_filter::Filter};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(filter: &Option<Box<Filter>>, s: S) -> Result<S::Ok, S::Error> {
        filter.as_deref().map(OverlayFilter::capture).serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Box<Filter>>, D::Error> {
        Ok(Option::<OverlayFilter>::deserialize(d)?.map(|f| Box::new(f.to_filter())))
    }
}

impl Table {
    pub fn filter_range(&self) -> Option<(u32, u32, u32, u32)> {
        let (top, left, bottom, right) = self.range;
        let end = bottom.checked_sub(u32::from(self.totals_row))?;
        (self.header_row && end > top && left <= right).then_some((top, left, end, right))
    }
}

impl Default for Table {
    fn default() -> Self {
        Self {
            name: String::new(),
            display: String::new(),
            range: (0, 0, 0, 0),
            columns: Vec::new(),
            column_ids: Vec::new(),
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".to_string(),
            totals_fns: Vec::new(),
            calculated_columns: Default::default(),
            filter: None,
        }
    }
}

/// 根据 OOXML TableStyle 名返回 `(表头填充, 表头字色, 偶数条纹, 奇数条纹, 边框色)`
pub fn table_style_palette(style_name: &str) -> ([u8; 3], [u8; 3], Option<[u8; 3]>, Option<[u8; 3]>, [u8; 3]) {
    match style_name {
        "TableStyleMedium7" | "TableStyleMedium14" => (
            [33, 115, 70], [255, 255, 255], Some([226, 239, 218]), Some([255, 255, 255]), [169, 208, 142],
        ),
        "TableStyleMedium3" | "TableStyleMedium10" => (
            [237, 125, 49], [255, 255, 255], Some([252, 228, 214]), Some([255, 255, 255]), [244, 176, 132],
        ),
        "TableStyleMedium1" | "TableStyleLight1" => (
            [128, 128, 128], [255, 255, 255], Some([242, 242, 242]), Some([255, 255, 255]), [191, 191, 191],
        ),
        "TableStyleMedium9" | "TableStyleDark2" => (
            [31, 56, 100], [255, 255, 255], Some([217, 225, 242]), Some([248, 250, 252]), [142, 169, 219],
        ),
        "TableStyleDark4" | "TableStyleMedium4" => (
            [21, 96, 58], [255, 255, 255], Some([237, 247, 241]), Some([255, 255, 255]), [140, 196, 164],
        ),
        _ => (
            [68, 114, 196], [255, 255, 255], Some([217, 225, 242]), Some([255, 255, 255]), [142, 169, 219],
        ),
    }
}

/// 汇总行函数名映射到 SUBTOTAL 101-110 函数编号
pub fn totals_fn_code(name: &str) -> Option<u8> {
    Some(match name {
        "average" => 101,
        "countNums" => 102,
        "count" => 103,
        "max" => 104,
        "min" => 105,
        "stdDev" => 107,
        "sum" => 109,
        "var" => 110,
        _ => return None,
    })
}

pub const TOTALS_FN_OPTIONS: &[(&str, &str)] = &[
    ("none", "无"),
    ("sum", "求和 (109)"),
    ("average", "平均值 (101)"),
    ("count", "计数 (103)"),
    ("countNums", "数值计数 (102)"),
    ("max", "最大值 (104)"),
    ("min", "最小值 (105)"),
    ("stdDev", "标准偏差 (107)"),
    ("var", "方差 (110)"),
];

fn col_label(mut c: u32) -> String {
    let mut s = String::new();
    loop {
        s.insert(0, (b'A' + (c % 26) as u8) as char);
        if c < 26 {
            break;
        }
        c = c / 26 - 1;
    }
    s
}

/// 表格 displayName 不能是单元格引用（A1 或 R1C1 形式）。
fn looks_like_cell_ref(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 12 {
        return false;
    }
    // A1：1-3 个字母 + 1-7 位数字
    let letters = b.iter().take_while(|c| c.is_ascii_alphabetic()).count();
    if (1..=3).contains(&letters) {
        let rest = &s[letters..];
        if !rest.is_empty() && rest.len() <= 7 && rest.bytes().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    // R1C1：R<数字>C<数字>
    let up = s.to_ascii_uppercase();
    if let Some(rest) = up.strip_prefix('R') {
        if let Some((r, c)) = rest.split_once('C') {
            return !r.is_empty()
                && !c.is_empty()
                && r.bytes().all(|x| x.is_ascii_digit())
                && c.bytes().all(|x| x.is_ascii_digit());
        }
    }
    false
}

pub fn a1(r: (u32, u32, u32, u32)) -> String {
    format!("{}{}:{}{}", col_label(r.1), r.0 + 1, col_label(r.3), r.2 + 1)
}

pub fn parse_a1(s: &str) -> Option<(u32, u32, u32, u32)> {
    let (a, b) = s.trim().split_once(':')?;
    let (r1, c1) = crate::a1::parse_cell_ignoring_dollar(a)?;
    let (r2, c2) = crate::a1::parse_cell_ignoring_dollar(b)?;
    Some((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
}

fn esc(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    for (i, ch) in s.char_indices() {
        if ch == '_'
            && i + 7 <= bytes.len()
            && bytes[i + 1] == b'x'
            && bytes[i + 6] == b'_'
            && bytes[i + 2..i + 6].iter().all(u8::is_ascii_hexdigit)
        {
            out.push_str("_x005F_");
            continue;
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' | '\n' => out.push(ch),
            '\r' => out.push_str("_x000D_"),
            c if c < ' ' || c == '\u{fffe}' || c == '\u{ffff}' => {
                use std::fmt::Write as _;
                let _ = write!(out, "_x{:04X}_", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn esc_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            '\t' | '\n' => out.push(ch),
            c if c < ' ' || c == '\u{fffe}' || c == '\u{ffff}' => {}
            c => out.push(c),
        }
    }
    out
}

/// 从一段 tableDefinition XML 里抠出字段
pub fn parse_table_xml(xml: &str) -> Option<Table> {
    let (mut table, xml) = parse_table_with_filter(xml)?;
    table.filter = parse_filter(&table, xml, &[]);
    Some(table)
}

pub(crate) fn parse_filter(
    table: &Table,
    xml: Option<&str>,
    dxfs: &[crate::cf::Dxf],
) -> Option<Box<crate::sort_filter::Filter>> {
    // Column ids are relative to the table, even when autoFilter omits its
    // optional ref or still contains an old extent after a resize.
    crate::merges::parse_layout_with_filter_range(xml?, dxfs, Some(table.filter_range()?))
        .filter.map(Box::new)
}

fn parse_table_with_filter(xml: &str) -> Option<(Table, Option<&str>)> {
    let document = roxmltree::Document::parse(xml).ok()?;
    let root = document.root_element();
    if !root.has_tag_name("table") {
        return None;
    }
    let name = crate::xlsx::decode_xstring(root.attribute("name").unwrap_or_default());
    let display = root
        .attribute("displayName")
        .filter(|v| !v.is_empty())
        .map(crate::xlsx::decode_xstring)
        .unwrap_or_else(|| name.clone());
    let mut table = Table {
        name: name.into_owned(),
        display: display.into_owned(),
        range: parse_a1(root.attribute("ref")?)?,
        header_row: root.attribute("headerRowCount") != Some("0"),
        totals_row: root.attribute("totalsRowCount").is_some_and(|v| v != "0"),
        ..Table::default()
    };
    if let Some(style) = root.children().find(|n| n.has_tag_name("tableStyleInfo"))
        .and_then(|n| n.attribute("name")).filter(|v| !v.is_empty())
    {
        table.style_name = style.into();
    }
    if let Some(columns) = root.children().find(|n| n.has_tag_name("tableColumns")) {
        for column in columns.children().filter(|n| n.has_tag_name("tableColumn")) {
            let col_name = crate::xlsx::decode_xstring(column.attribute("name")?);
            table.columns.push(col_name.as_ref().into());
            table.column_ids.push(column.attribute("id").and_then(|v| v.parse().ok()).unwrap_or(0));
            table.totals_fns.push(column.attribute("totalsRowFunction").unwrap_or("none").into());
            if let Some(formula) = column.children().find(|n| n.has_tag_name("calculatedColumnFormula"))
                .and_then(|n| n.text())
            {
                table.calculated_columns.insert(col_name.into_owned(), crate::formula_from_ooxml(formula.trim_start_matches('=')));
            }
        }
    }
    if !table.totals_row && table.totals_fns.iter().all(|v| v == "none") {
        table.totals_fns.clear();
    }
    let filter = root.children().find(|n| n.has_tag_name("autoFilter"))
        .map(|node| &xml[node.range()]);
    Some((table, filter))
}

/// Use the worksheet's relationships for both import and post-save patches.
/// A copied table can still have the same name as one on another worksheet.
pub(crate) fn related_parts(rels: &str, xml: &str) -> Result<Vec<String>, roxmltree::Error> {
    let doc = roxmltree::Document::parse(xml)?;
    Ok(doc.root_element().children().filter(|rel| {
        rel.has_tag_name("Relationship")
            && rel.attribute("Type").is_some_and(|ty| ty.ends_with("/table"))
            && rel.attribute("TargetMode") != Some("External")
    }).filter_map(|rel| rel.attribute("Target"))
        .map(|target| crate::fixups::resolve_target(rels, target))
        .collect())
}

/// 读整本文件：表名 → 该表上的表格对象
pub fn load(path: &Path) -> HashMap<String, Vec<Table>> {
    let dxfs = crate::fixups::read_part_file(path, "xl/styles.xml")
        .and_then(|b| String::from_utf8(b).ok())
        .map(|xml| crate::cf::parse_dxfs_with_theme(&xml, &crate::style_theme::load(path, &[])))
        .unwrap_or_default();
    load_with_filter_xml(path).into_iter().map(|(sheet, entries)| {
        (sheet, entries.into_iter().map(|(mut table, xml)| {
            table.filter = parse_filter(&table, xml.as_deref(), &dxfs);
            table
        }).collect())
    }).collect()
}

// The side scan runs before the workbook's DXFs are available. Keep only
// the filter element so the main reader can resolve colors with its style table.
pub(crate) fn load_with_filter_xml(path: &Path) -> HashMap<String, Vec<(Table, Option<String>)>> {
    let Ok(targets) = crate::patch::sheet_targets(path) else {
        return HashMap::new();
    };
    let Ok(file) = std::fs::File::open(path) else {
        return HashMap::new();
    };
    let Ok(mut zip) = zip::ZipArchive::new(file) else {
        return HashMap::new();
    };
    load_with_filter_xml_from_zip(&mut zip, &targets)
}

pub(crate) fn load_with_filter_xml_from_zip<R: std::io::Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    targets: &HashMap<String, String>,
) -> HashMap<String, Vec<(Table, Option<String>)>> {
    let mut out = HashMap::<String, Vec<(Table, Option<String>)>>::new();
    // 工作表 rels：找 table 类型的关系指向哪个部件
    for (sheet_name, part) in targets.iter() {
        let rels = crate::hyperlinks::rels_part(part);
        let Some(rels_idx) = zip.index_for_name(&rels) else { continue };
        let xml = {
            let Ok(mut f) = zip.by_index(rels_idx) else { continue };
            match crate::fixups::read_zip_entry_string_limited(&mut f, crate::fixups::MAX_META_PART_BYTES) {
                Ok(text) => text,
                Err(_) => continue,
            }
        };
        let Ok(parts) = related_parts(&rels, &xml) else { continue };
        for target in parts {
            let Some(bytes) = crate::fixups::read_zip_part_limited(
                zip,
                &target,
                crate::fixups::MAX_META_PART_BYTES,
            ) else {
                continue;
            };
            let Ok(definition) = crate::xlsx::patch_xml_text(&bytes, &target) else { continue };
            if let Some((table, filter)) = parse_table_with_filter(&definition)
            {
                out.entry(sheet_name.clone()).or_default().push((table, filter.map(str::to_owned)));
            }
        }
    }
    out
}

impl Table {
    /// Apply a column edit to names and their positional OOXML properties together.
    /// Each slot contains its previous index, or None for a newly inserted column.
    pub(crate) fn remap_columns(&mut self, order: &[Option<usize>]) {
        self.remap_filter_columns(order);
        let old_ids = self.stable_column_ids();
        let old_names: std::collections::HashSet<&str> =
            self.columns.iter().map(String::as_str).collect();
        let mut next_name = self.columns.len() + 1;
        let names = order.iter().map(|old| match old {
            Some(i) => self.columns[*i].clone(),
            None => loop {
                let name = format!("列{next_name}");
                next_name += 1;
                if !old_names.contains(name.as_str()) {
                    break name;
                }
            },
        }).collect::<Vec<_>>();
        if self.totals_row || !self.totals_fns.is_empty() {
            self.totals_fns = order.iter().map(|old| match old {
                Some(i) => self.effective_totals_function(*i).to_owned(),
                None => "none".into(),
            }).collect();
        }
        self.column_ids = order.iter().map(|old| old.map_or(0, |i| old_ids[i])).collect();
        self.columns = names;
        self.column_ids = self.stable_column_ids();
        if !self.calculated_columns.is_empty() {
            let kept: std::collections::HashSet<&str> = self.columns.iter().map(String::as_str).collect();
            self.calculated_columns.retain(|name, _| kept.contains(name.as_str()));
        }
    }

    /// Single-pass equivalent of applying `remap_columns` once per single-column insertion
    /// in right-to-left order. Each `None` in `order` receives the exact name and ID it would
    /// have received when inserted from right to left.
    pub(crate) fn remap_columns_multi_insert(&mut self, order: &[Option<usize>]) {
        self.remap_filter_columns(order);
        let old_ids = self.stable_column_ids();
        let mut used_names: std::collections::HashSet<String> =
            self.columns.iter().cloned().collect();
        let mut used_ids: std::collections::HashSet<u32> = old_ids.iter().copied().collect();
        let old_len = self.columns.len();
        let mut names = vec![String::new(); order.len()];
        let mut ids = vec![0u32; order.len()];
        for (slot, old) in order.iter().enumerate() {
            if let Some(i) = *old {
                names[slot] = self.columns[i].clone();
                ids[slot] = old_ids[i];
            }
        }
        let mut inserted_so_far = 0usize;
        let mut next_id = 1u32;
        for (slot, old) in order.iter().enumerate().rev() {
            if old.is_some() {
                continue;
            }
            let mut next_name = old_len + inserted_so_far + 1;
            let name = loop {
                let cand = format!("列{next_name}");
                next_name += 1;
                if used_names.insert(cand.clone()) {
                    break cand;
                }
            };
            while !used_ids.insert(next_id) {
                next_id += 1;
            }
            names[slot] = name;
            ids[slot] = next_id;
            next_id += 1;
            inserted_so_far += 1;
        }
        if self.totals_row || !self.totals_fns.is_empty() {
            self.totals_fns = order.iter().map(|old| match old {
                Some(i) => self.effective_totals_function(*i).to_owned(),
                None => "none".into(),
            }).collect();
        }
        self.columns = names;
        self.column_ids = ids;
        if !self.calculated_columns.is_empty() {
            let kept: std::collections::HashSet<&str> = self.columns.iter().map(String::as_str).collect();
            self.calculated_columns.retain(|name, _| kept.contains(name.as_str()));
        }
    }

    /// Legacy tables can omit trailing functions. Resolve those defaults
    /// before changing column positions or emitting the OOXML attributes.
    fn effective_totals_function(&self, index: usize) -> &str {
        self.totals_fns.get(index).map(String::as_str)
            .filter(|f| !f.is_empty())
            .unwrap_or(if index == 0 { "none" } else { "sum" })
    }

    /// Keep every existing distinct positive ID, then allocate IDs for new columns.
    pub fn stable_column_ids(&self) -> Vec<u32> {
        let mut reserved = std::collections::HashSet::new();
        let mut ids: Vec<_> = (0..self.columns.len()).map(|i| {
            self.column_ids.get(i).copied().filter(|&id| id != 0 && reserved.insert(id)).unwrap_or(0)
        }).collect();
        let mut next = 1;
        for id in ids.iter_mut().filter(|id| **id == 0) {
            while reserved.contains(&next) { next += 1; }
            *id = next;
            next += 1;
        }
        ids
    }
}

/// 生成 tableN.xml
pub fn table_xml(t: &Table, id: u32) -> String {
    let mut self_names = Vec::new();
    for raw in [t.name.as_str(), t.display.as_str()] {
        if !raw.is_empty()
            && !looks_like_cell_ref(raw)
            && !self_names.iter().any(|x: &String| x.eq_ignore_ascii_case(raw))
        {
            self_names.push(raw.to_string());
        }
    }
    table_xml_with_tables(t, id, &crate::FormulaNames { tables: self_names, ..Default::default() })
}

pub(crate) fn table_xml_with_tables(t: &Table, id: u32, formula_names: &crate::FormulaNames) -> String {
    let mut cols = String::new();
    let ids = t.stable_column_ids();
    for (i, name) in t.columns.iter().enumerate() {
        let id = ids[i];
        if t.totals_row {
            let custom_fn = t.effective_totals_function(i);
            if i == 0 && custom_fn == "none" {
                cols.push_str(&format!(
                    "<tableColumn id=\"{}\" name=\"{}\" totalsRowLabel=\"总计\"/>",
                    id,
                    esc(name)
                ));
            } else if custom_fn == "none" {
                cols.push_str(&format!("<tableColumn id=\"{}\" name=\"{}\"/>", id, esc(name)));
            } else {
                cols.push_str(&format!(
                    "<tableColumn id=\"{}\" name=\"{}\" totalsRowFunction=\"{}\"/>",
                    id,
                    esc(name),
                    esc_attr(custom_fn)
                ));
            }
        } else {
            cols.push_str(&format!("<tableColumn id=\"{}\" name=\"{}\"/>", id, esc(name)));
        }
        if let Some(formula) = t.calculated_columns.get(name) {
            cols.truncate(cols.len() - 2); // Replace the empty-element terminator with the column body.
            cols.push_str("><calculatedColumnFormula>");
            let prefixed = crate::add_fn_prefixes_with_names(formula.trim_start_matches('='), formula_names);
            cols.push_str(&esc_attr(&prefixed));
            cols.push_str("</calculatedColumnFormula></tableColumn>");
        }
    }
    let count = t.columns.len();
    // Excel 拒绝把单元格引用当表格 displayName（T1、A1 这类）：
    // 用 name="T1" displayName="T1" 写出来的包 Excel 直接判损坏，
    // 必须像 Excel 自己那样退化成 "T1_"。
    let raw_display = if t.display.is_empty() { t.name.clone() } else { t.display.clone() };
    let display_fixed = if looks_like_cell_ref(&raw_display) {
        format!("{raw_display}_")
    } else {
        raw_display
    };
    let style_name = if t.style_name.is_empty() { "TableStyleMedium2" } else { t.style_name.as_str() };
    let filter_xml = t.filter.as_deref()
        .filter(|f| t.filter_range() == Some(f.range))
        .map(crate::patch::auto_filter_xml)
        .unwrap_or_default();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
<table xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" id=\"{id}\" \
name=\"{name}\" displayName=\"{display}\" ref=\"{range}\"{header_count} totalsRowShown=\"{totals}\"{totals_count}>\
{filter_xml}<tableColumns count=\"{count}\">{cols}</tableColumns>\
<tableStyleInfo name=\"{style}\" showFirstColumn=\"0\" showLastColumn=\"0\" \
showRowStripes=\"1\" showColumnStripes=\"0\"/></table>",
        name = esc(&t.name),
        totals = if t.totals_row { 1 } else { 0 },
        totals_count = if t.totals_row { " totalsRowCount=\"1\"" } else { "" },
        header_count = if t.header_row { "" } else { " headerRowCount=\"0\"" },
        display = esc(&display_fixed),
        range = a1(t.range),
        count = count,
        cols = cols,
        style = esc_attr(style_name)
    )
}

/// 把表格对象写进文件（追加部件 + 工作表 tableParts + 关系 + Content_Types）
pub fn attach(path: &Path, sheet_name: &str, tables: &[Table]) -> anyhow::Result<()> {
    let mut names = Vec::new();
    for t in tables {
        for raw in [t.name.as_str(), t.display.as_str()] {
            if !raw.is_empty()
                && !looks_like_cell_ref(raw)
                && !names.iter().any(|x: &String| x.eq_ignore_ascii_case(raw))
            {
                names.push(raw.to_string());
            }
        }
    }
    attach_with_tables(path, sheet_name, tables, &crate::FormulaNames { tables: names, ..Default::default() }, None)
}

pub(crate) fn attach_with_tables(
    path: &Path,
    sheet_name: &str,
    tables: &[Table],
    formula_names: &crate::FormulaNames,
    sheet: Option<&crate::model::Sheet>,
) -> anyhow::Result<()> {
    attach_replacing(path, sheet_name, tables, formula_names, sheet, &[])
}

fn attach_replacing(
    path: &Path,
    sheet_name: &str,
    tables: &[Table],
    formula_names: &crate::FormulaNames,
    sheet: Option<&crate::model::Sheet>,
    old: &[carry::OldTable],
) -> anyhow::Result<()> {
    if tables.is_empty() {
        return Ok(());
    }
    // Wrap standalone calls in a local patch stage so all XML additions + rewrites
    // flush in ONE single ZIP pass instead of 3-4 full 30MB archive copies.
    let owns_stage = !crate::patch::stage_active_for(path);
    if owns_stage {
        crate::patch::begin_stage_for(path);
    }
    let res = attach_with_tables_inner(path, sheet_name, tables, formula_names, sheet, old);
    if owns_stage {
        match res {
            Ok(()) => {
                crate::patch::commit_stage(path)?;
                return Ok(());
            }
            Err(e) => {
                crate::patch::clear_stage();
                return Err(e);
            }
        }
    }
    res
}

fn collect_rels_ids_and_prefix(xml: &str) -> (std::collections::HashSet<String>, String) {
    let mut ids = std::collections::HashSet::new();
    let mut prefix = String::new();
    if let Ok(doc) = roxmltree::Document::parse(xml) {
        let root = doc.root_element();
        let raw_root = &xml[root.range()];
        if let Some(qname) = raw_root
            .strip_prefix('<')
            .and_then(|s| s.split(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>').next())
            && let Some((pfx, _)) = qname.split_once(':')
        {
            prefix = format!("{pfx}:");
        }
        for node in root.descendants() {
            if node.is_element()
                && node.tag_name().name() == "Relationship"
                && let Some(id) = node.attribute("Id")
            {
                ids.insert(id.to_owned());
            }
        }
    } else {
        for chunk in xml.split("<Relationship").skip(1) {
            let end = chunk.find('>').unwrap_or(chunk.len());
            if let Some(id) = attr_of(&chunk[..end], "Id") {
                ids.insert(id);
            }
        }
    }
    (ids, prefix)
}

fn rels_has_table_relationship(xml: &str) -> bool {
    if let Ok(doc) = roxmltree::Document::parse(xml) {
        return doc.descendants().any(|n| {
            n.is_element()
                && n.tag_name().name() == "Relationship"
                && n.attribute("TargetMode") != Some("External")
                && n.attribute("Type")
                    .is_some_and(|ty| ty.trim_end_matches('/').ends_with("/table"))
        });
    }
    xml.contains("/table\"") || xml.contains("/table'")
}

fn strip_table_relationships_xml(xml: &str) -> String {
    if let Ok(doc) = roxmltree::Document::parse(xml) {
        let mut ranges: Vec<std::ops::Range<usize>> = doc
            .root_element()
            .children()
            .filter(|n| {
                n.is_element()
                    && n.tag_name().name() == "Relationship"
                    && n.attribute("TargetMode") != Some("External")
                    && n.attribute("Type")
                        .is_some_and(|ty| ty.trim_end_matches('/').ends_with("/table"))
            })
            .map(|n| n.range())
            .collect();
        if ranges.is_empty() {
            return xml.to_string();
        }
        ranges.sort_by_key(|r| r.start);
        let mut out = xml.to_string();
        for range in ranges.into_iter().rev() {
            out.replace_range(range, "");
        }
        return out;
    }
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(i) = crate::patch::find_exact_open_tag(rest, "<Relationship") {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let end = crate::patch::xml_element_end(tail, 0, "</Relationship>").unwrap_or(tail.len());
        let tag = &tail[..end];
        if !tag.contains("relationships/table") {
            out.push_str(tag);
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn insert_relationships_xml(xml: &str, rels_add: &str) -> String {
    if let Ok(doc) = roxmltree::Document::parse(xml) {
        let root = doc.root_element();
        if root.tag_name().name() == "Relationships" {
            let range = root.range();
            let raw = &xml[range.clone()];
            let qname = raw
                .strip_prefix('<')
                .and_then(|s| {
                    s.split(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                        .next()
                })
                .unwrap_or("Relationships");
            if raw.ends_with("/>") {
                let mut out = String::with_capacity(xml.len() + rels_add.len() + qname.len() + 4);
                out.push_str(&xml[..range.end - 2]);
                out.push('>');
                out.push_str(rels_add);
                out.push_str("</");
                out.push_str(qname);
                out.push('>');
                out.push_str(&xml[range.end..]);
                return out;
            }
            if let Some(close_rel) = raw.rfind("</") {
                let insert_at = range.start + close_rel;
                let mut out = String::with_capacity(xml.len() + rels_add.len());
                out.push_str(&xml[..insert_at]);
                out.push_str(rels_add);
                out.push_str(&xml[insert_at..]);
                return out;
            }
        }
    }
    xml.replace("</Relationships>", &format!("{rels_add}</Relationships>"))
}

fn read_table_part_id(path: &Path, entry_name: &str) -> Option<u32> {
    let bytes = crate::patch::stage_read_part(path, entry_name)?;
    let xml = std::str::from_utf8(&bytes).ok()?;
    if let Ok(doc) = roxmltree::Document::parse(xml)
        && let Some(id) = doc
            .root_element()
            .attribute("id")
            .and_then(|v| v.parse::<u32>().ok())
        && id > 0
    {
        return Some(id);
    }
    extract_table_id(entry_name, xml)
}

fn attach_with_tables_inner(
    path: &Path,
    sheet_name: &str,
    tables: &[Table],
    formula_names: &crate::FormulaNames,
    sheet: Option<&crate::model::Sheet>,
    old: &[carry::OldTable],
) -> anyhow::Result<()> {
    let targets = crate::patch::sheet_targets(path)?;
    let Some(part) = targets.get(sheet_name) else {
        return Ok(());
    };
    let part = part.clone();
    let rels_path = part.replace("worksheets/", "worksheets/_rels/") + ".rels";

    // Single pass over existing entry names (also sees staged additions/deletions).
    // Keep filename numbering (`table{part_no}.xml`) separate from workbook-unique
    // `table/@id`, which must exceed both existing part numbers and existing `@id`s.
    let mut next_part_no = 1u32;
    let mut max_existing_id = 0u32;
    let mut rels_exists = false;
    for entry_name in crate::patch::stage_entries(path) {
        if entry_name == rels_path {
            rels_exists = true;
        } else if entry_name.starts_with("xl/tables/") && entry_name.ends_with(".xml") {
            if let Some(n) = entry_name.strip_prefix("xl/tables/table")
                && let Some(num) = n.strip_suffix(".xml").and_then(|v| v.parse::<u32>().ok())
            {
                next_part_no = next_part_no.max(num.saturating_add(1));
            }
            if let Some(existing_id) = read_table_part_id(path, &entry_name) {
                max_existing_id = max_existing_id.max(existing_id);
            }
        }
    }
    let next_table_id = max_existing_id.max(next_part_no.saturating_sub(1)).saturating_add(1);

    let (mut taken_rids, rel_pfx) = if rels_exists {
        crate::patch::stage_read_part(path, &rels_path)
            .and_then(|b| String::from_utf8(b).ok())
            .map(|xml| collect_rels_ids_and_prefix(&xml))
            .unwrap_or_default()
    } else {
        (std::collections::HashSet::new(), String::new())
    };

    let mut new_entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(tables.len() + 1);
    let mut assigned: Vec<(u32, String)> = Vec::with_capacity(tables.len());
    let mut refs = String::new();
    let replaced = carry::pair(tables, old);
    for (i, t) in tables.iter().enumerate() {
        let part_no = next_part_no + i as u32;
        let table_id = next_table_id + i as u32;
        let mut rid_num = table_id;
        let rid = loop {
            let cand = format!("rIdTable{rid_num}");
            if taken_rids.insert(cand.clone()) {
                break cand;
            }
            rid_num = rid_num.saturating_add(1);
        };
        new_entries.push((
            format!("xl/tables/table{part_no}.xml"),
            carry::complete(table_xml_with_tables(t, table_id, formula_names), t, replaced[i], sheet, formula_names).into_bytes(),
        ));
        refs.push_str(&format!(
            "<{rel_pfx}Relationship Id=\"{rid}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/table\" Target=\"../tables/table{part_no}.xml\"/>"
        ));
        assigned.push((part_no, rid));
    }
    if !rels_exists {
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">{refs}</Relationships>"
        );
        new_entries.push((rels_path.clone(), body.into_bytes()));
    }
    crate::patch::append_entries(path, &new_entries)?;

    // 工作表：<tableParts>（支持带命名空间前缀的 <x:worksheet>）
    let count = tables.len();
    let rels_add = refs;
    let part_c = part.clone();
    crate::patch::rewrite_zip_where(path, |n| n == part || (rels_exists && n == rels_path) || n == "[Content_Types].xml", |name, buf| {
        if name == part_c {
            if let Ok(mut xml) = String::from_utf8(buf.clone()) {
                let pfx = sheet_root_prefix(&xml);
                let sd_close = format!("</{pfx}sheetData>");
                let sd_empty = format!("<{pfx}sheetData/>");
                let tail_off = xml
                    .rfind(&sd_close)
                    .map(|p| p + sd_close.len())
                    .or_else(|| xml.rfind(&sd_empty).map(|p| p + sd_empty.len()))
                    .unwrap_or(0);
                let tp_open = format!("<{pfx}tableParts");
                if !xml[tail_off..].contains(&tp_open) && !xml[tail_off..].contains("<tableParts") {
                    let has_r_ns = sheet_root_open_tag(&xml).contains("xmlns:r=");
                    let r_ns_attr = if has_r_ns {
                        ""
                    } else {
                        " xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\""
                    };
                    let mut parts_xml = String::new();
                    for (_, rid) in &assigned {
                        parts_xml.push_str(&format!(
                            "<{pfx}tablePart{r_ns_attr} r:id=\"{rid}\"/>"
                        ));
                    }
                    let table_parts = format!(
                        "<{pfx}tableParts count=\"{count}\">{parts_xml}</{pfx}tableParts>"
                    );
                    // schema 顺序：tableParts 在根 <worksheet> 直接子 <extLst> 之前、pageSetup 之后
                    // 不能用子串 find("<extLst")，否则会错插进 <cfRule><extLst> 内部
                    let insert_at = crate::patch::find_worksheet_insert_pos(&xml, pfx, &["extLst"]);
                    if insert_at < xml.len() {
                        xml.insert_str(insert_at, &table_parts);
                        return xml.into_bytes();
                    }
                }
            }
        }
        if name == rels_path {
            if let Ok(xml) = String::from_utf8(buf.clone()) {
                if !rels_has_table_relationship(&xml) {
                    return insert_relationships_xml(&xml, &rels_add).into_bytes();
                }
            }
        }
        if name == "[Content_Types].xml" {
            if let Ok(xml) = String::from_utf8(buf.clone()) {
                let mut add = String::new();
                for (part_no, _) in &assigned {
                    let p = format!("/xl/tables/table{part_no}.xml");
                    if !xml.contains(&p) {
                        add.push_str(&format!(
                            "<Override PartName=\"{p}\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml\"/>"
                        ));
                    }
                }
                if !add.is_empty() {
                    if xml.contains("</Types>") {
                        return xml.replace("</Types>", &format!("{add}</Types>")).into_bytes();
                    }
                    // 根元素带命名空间前缀（`<ct:Types>`）
                    if let Some(at) = xml.rfind("</") {
                        let add = add.replace(
                            "<Override ",
                            "<Override xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\" ",
                        );
                        return format!("{}{add}{}", &xml[..at], &xml[at..]).into_bytes();
                    }
                }
            }
        }
        buf
    })?;
    Ok(())
}

/// 结构化引用展开：`Table1[金额]` → `D2:D9`
///
/// 支持 Excel 的结构化引用主体：
/// - 裸列：`Table[金额]`（默认数据区，不含标题/汇总）
/// - 区域：`Table[[#Data],[金额]]`、`#Headers`、`#Totals`、`#All`
/// - 当前行：`Table[@金额]`、`Table[[#This Row],[金额]]`
/// - 列区间：`Table[[金额]:[税额]]`
///
/// 找不到表格时保留原文（让解析器报 #NAME?）；找到表格但列/区域非法时
/// 返回 Excel 的错误值文本（`#REF!`/`#VALUE!`），不能静默改成别的区域。
/// 结构化引用里的单引号是列名转义符，不是字符串/表名引号；
/// 只有 `'Sheet 1'!` 这类真正的工作表限定符才应跳过。
fn split_quoted_structured(text: &str) -> Vec<(bool, &str)> {
    let bytes = text.as_bytes();
    let mut out: Vec<(bool, &str)> = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            if i > start {
                out.push((false, &text[start..i]));
            }
            let mut j = i + 1;
            let mut end = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'"' {
                    if j + 1 < bytes.len() && bytes[j + 1] == b'"' {
                        j += 2;
                        continue;
                    } else {
                        end = j + 1;
                        break;
                    }
                }
                j += 1;
            }
            out.push((true, &text[i..end]));
            start = end;
            i = j + 1;
            continue;
        }
        if b == b'\'' {
            // 先看这是否是 `'Sheet'!` / `'Start 1:End 3'!`。
            let mut j = i + 1;
            let mut end = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'\'' {
                    if j + 1 < bytes.len() && bytes[j + 1] == b'\'' {
                        j += 2;
                        continue;
                    } else {
                        end = j + 1;
                        break;
                    }
                }
                j += 1;
            }
            if j + 1 < bytes.len() && bytes[j + 1] == b'!' {
                if i > start {
                    out.push((false, &text[start..i]));
                }
                out.push((true, &text[i..end]));
                start = end;
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    if start < text.len() {
        out.push((false, &text[start..]));
    }
    out
}

pub fn expand_structured(wb: &crate::model::Workbook, si: usize, body: &str) -> Option<String> {
    expand_structured_at(wb, si, None, None, body)
}

/// 列名比较：表格列名在 Excel 中不区分大小写。
fn same_col_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// 结构化引用列名的转义：`[ ] # ' @` 在公式里用单引号转义。
fn unescape_ident<'a>(s: &'a str) -> std::borrow::Cow<'a, str> {
    if !s.as_bytes().contains(&b'\'') {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(ch) = it.next() {
        if ch == '\'' {
            if let Some(next) = it.next() {
                out.push(next);
                continue;
            }
        }
        out.push(ch);
    }
    std::borrow::Cow::Owned(out)
}

fn escape_ident(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '[' | ']' | '#' | '\'' | '@') {
            out.push('\'');
        }
        out.push(ch);
    }
    out
}

fn needs_structured_brackets(col: &str) -> bool {
    col.is_empty()
        || col.chars().any(|ch| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    ',' | ':'
                        | '['
                        | ']'
                        | '\''
                        | '#'
                        | '@'
                        | '+'
                        | '-'
                        | '*'
                        | '/'
                        | '^'
                        | '&'
                        | '='
                        | '<'
                        | '>'
                        | '('
                        | ')'
                        | '{'
                        | '}'
                        | '!'
                        | ';'
                        | '"'
                        | '\\'
                        | '|'
                        | '%'
                        | '$'
                        | '~'
                        | '`'
                        | '?'
                )
        })
}

fn needs_outer_column_brackets(col: &str) -> bool {
    col.contains(',') || col.contains(':')
}

fn replace_col_token(
    text: &str,
    old: &str,
    new: &str,
    bracket_if_needed: bool,
    outer_single: bool,
) -> Option<String> {
    if text.trim().is_empty() {
        return None;
    }
    let lead = text.len() - text.trim_start().len();
    let trail = text.len() - text.trim_end().len();
    let core = &text[lead..text.len().saturating_sub(trail)];
    let unescaped = unescape_ident(core);
    if unescaped.is_empty() || !same_col_name(&unescaped, old) {
        return None;
    }
    let escaped = escape_ident(new);
    let wrap = bracket_if_needed
        && if outer_single {
            needs_outer_column_brackets(new)
        } else {
            needs_structured_brackets(new)
        };
    let formatted = if wrap {
        format!("[{escaped}]")
    } else {
        escaped
    };
    Some(format!(
        "{}{}{}",
        &text[..lead],
        formatted,
        &text[text.len() - trail..]
    ))
}

/// 改写一个方括号组内部的列名；只替换完整列名，不碰 #Data/#This Row。
/// `already_bracketed` 为真时说明当前切片本身已被一层 `[...]` 包裹，无需再补外层方括号。
fn rename_specs(inner: &str, old: &str, new: &str, already_bracketed: bool) -> String {
    if let Some(v) = replace_col_token(inner, old, new, !already_bracketed, true) {
        return v;
    }
    let bytes = inner.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let (body, end) = match bracket_group(&inner[i..]) {
                Some(v) => v,
                None => {
                    out.push('[');
                    i += 1;
                    continue;
                }
            };
            out.push('[');
            out.push_str(&rename_specs(body, old, new, true));
            out.push(']');
            i += end;
        } else if bytes[i] == b'@' {
            let rest = &inner[i + 1..];
            if rest.starts_with('[') {
                if let Some((body, end)) = bracket_group(rest) {
                    out.push('@');
                    out.push('[');
                    out.push_str(&rename_specs(body, old, new, true));
                    out.push(']');
                    i += 1 + end;
                    continue;
                }
            }
            let end = rest
                .find(|ch: char| ch == ',' || ch == ']' || ch == ':')
                .unwrap_or(rest.len());
            let token = &rest[..end];
            out.push('@');
            match replace_col_token(token, old, new, true, false) {
                Some(v) => out.push_str(&v),
                None => out.push_str(token),
            }
            i += 1 + end;
        } else {
            let ch = inner[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// 返回方括号组的内部切片和整个组的字节长度。
fn bracket_group(s: &str) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'[') {
        return None;
    }
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            // 结构化引用的单引号是转义符，后面的下一个字符不参与深度计数。
            i += 1;
            if i < bytes.len() {
                i += s[i..].chars().next().map_or(1, char::len_utf8);
            }
            continue;
        }
        match bytes[i] {
            b'[' => depth += 1,
            b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((&s[1..i], i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn rewrite_table_column_refs(
    text: &str,
    table: &str,
    old: &str,
    new: &str,
    bare_inside: bool,
) -> String {
    let mut out = String::new();
    let mut i = 0usize;
    let bytes = text.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(&text[start..i]);
            continue;
        }
        if bytes[i] == b'\'' {
            let mut j = i + 1;
            let mut closed = None;
            while j < bytes.len() {
                if bytes[j] == b'\'' {
                    if j + 1 < bytes.len() && bytes[j + 1] == b'\'' {
                        j += 2;
                        continue;
                    }
                    closed = Some(j + 1);
                    break;
                }
                j += 1;
            }
            if let Some(after_q) = closed
                && bytes.get(after_q) == Some(&b'!')
            {
                out.push_str(&text[i..after_q + 1]);
                i = after_q + 1;
                continue;
            }
        }
        if text.len() >= i + table.len()
            && text.is_char_boundary(i)
            && text.is_char_boundary(i + table.len())
            && text[i..i + table.len()].eq_ignore_ascii_case(table)
            && text[i + table.len()..].starts_with('[')
            && (i == 0
                || !text[..i]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.'))
        {
            // 表名匹配不区分大小写，但输出保留用户原文的写法。
            out.push_str(&text[i..i + table.len()]);
            if let Some((body, end)) = bracket_group(&text[i + table.len()..]) {
                out.push('[');
                out.push_str(&rename_specs(body, old, new, false));
                out.push(']');
                i += table.len() + end;
                continue;
            }
        }
        if bytes[i] == b'[' {
            if let Some(after_ext) = crate::refs::consume_ext_qualifier(bytes, i) {
                out.push_str(&text[i..after_ext]);
                i = after_ext;
                continue;
            }
            if let Some((body, end)) = bracket_group(&text[i..]) {
                let prev_ok = i == 0
                    || !text[..i]
                        .chars()
                        .next_back()
                        .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | ']'));
                let after = text[i + end..].trim_start();
                let looks_like_ext_book = after.starts_with('!')
                    || after.starts_with('\'')
                    || after
                        .chars()
                        .next()
                        .is_some_and(|ch| ch.is_alphabetic() || ch == '_');
                if bare_inside && prev_ok && !looks_like_ext_book {
                    out.push('[');
                    out.push_str(&rename_specs(body, old, new, false));
                    out.push(']');
                } else {
                    out.push_str(&text[i..i + end]);
                }
                i += end;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 表格列重命名：更新表格定义及所有工作表中对该列的引用，保留稳定列 id。
/// 只处理直接写出的列名；括号/单引号转义列名仍是未覆盖边界。
pub fn rename_table_column(
    wb: &mut crate::model::Workbook,
    table_name: &str,
    old: &str,
    new: &str,
) -> bool {
    if old == new || new.trim().is_empty() {
        return false;
    }
    let Some(si) = wb.sheets.iter().position(|s| {
        s.tables.iter().any(|t| {
            t.name.eq_ignore_ascii_case(table_name) || t.display.eq_ignore_ascii_case(table_name)
        })
    }) else {
        return false;
    };
    let Some(ti) = wb.sheets[si].tables.iter().position(|t| {
        t.name.eq_ignore_ascii_case(table_name) || t.display.eq_ignore_ascii_case(table_name)
    }) else {
        return false;
    };
    let (idx, actual_name) = {
        let t = &wb.sheets[si].tables[ti];
        let Some(idx) = t.columns.iter().position(|c| same_col_name(c, old)) else {
            return false;
        };
        if t.columns
            .iter()
            .enumerate()
            .any(|(j, c)| j != idx && same_col_name(c, new))
        {
            return false;
        }
        (idx, t.name.clone())
    };
    for (_, _, refers_to) in &mut wb.names {
        if refers_to.contains('[') {
            let next = rewrite_table_column_refs(refers_to, &actual_name, old, new, false);
            if *refers_to != next {
                *refers_to = next;
                wb.names_dirty = true;
            }
        }
    }
    for (sidx, sh) in wb.sheets.iter_mut().enumerate() {
        for t in &mut sh.tables {
            for definition in t.calculated_columns.values_mut() {
                let renamed = rewrite_table_column_refs(definition, &actual_name, old, new, t.name.eq_ignore_ascii_case(&actual_name));
                if *definition != renamed { *definition = renamed; sh.tables_dirty = true; }
            }
        }
        let table_ranges: Vec<(u32, u32, u32, u32)> = sh
            .tables
            .iter()
            .filter(|t| t.name.eq_ignore_ascii_case(&actual_name))
            .map(|t| t.range)
            .collect();
        let in_table = |ranges: &[(u32, u32, u32, u32)]| -> bool {
            sidx == si
                && crate::transform::ranges_anchor(ranges).is_some_and(|(r, c)| {
                    table_ranges
                        .iter()
                        .any(|&(r1, c1, r2, c2)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
                })
        };
        for blk in &mut sh.cf.blocks {
            let inside = in_table(&blk.ranges);
            for rule in &mut blk.rules {
                if rule.kind.rewrite_formulas(|f| {
                    if f.contains('[') {
                        rewrite_table_column_refs(f, &actual_name, old, new, inside)
                    } else {
                        f.to_string()
                    }
                }) {
                    sh.cf_dirty = true;
                }
            }
        }
        for dv in &mut sh.dv {
            let inside = in_table(&dv.ranges);
            let inline_list = dv.kind == crate::dv::DvKind::List
                && crate::dv::inline_list_literal(&dv.f1).is_some();
            if !inline_list && dv.f1.contains('[') {
                let next = rewrite_table_column_refs(&dv.f1, &actual_name, old, new, inside);
                if dv.f1 != next {
                    dv.f1 = next;
                    sh.dv_dirty = true;
                }
            }
            if dv.f2.contains('[') {
                let next = rewrite_table_column_refs(&dv.f2, &actual_name, old, new, inside);
                if dv.f2 != next {
                    dv.f2 = next;
                    sh.dv_dirty = true;
                }
            }
        }
        for ch in &mut sh.charts {
            if ch.rewrite_refs_with(|f| {
                if f.contains('[') {
                    rewrite_table_column_refs(f, &actual_name, old, new, false)
                } else {
                    f.to_string()
                }
            }) {
                sh.charts_dirty = true;
            }
        }
        if sh.formula_cells().next().is_none() {
            continue;
        }
        let sheet_changed = if table_ranges.is_empty() {
            sh.cells_mut().rewrite_formulas_parallel(None, |f: &str| {
                if !f.contains('[') {
                    return None;
                }
                let nf = rewrite_table_column_refs(f, &actual_name, old, new, false);
                (nf != f).then(|| nf.into())
            })
        } else {
            let cand_pages: Vec<(u32, &std::sync::Arc<crate::store::Page>)> = sh
                .cells()
                .iter_pages()
                .filter(|(_, p)| p.may_have_formula)
                .collect();
            let scan_page = |pi: u32, page: &crate::store::Page, out: &mut Vec<(u32, u32, std::sync::Arc<str>)>| {
                let base = pi * crate::store::PAGE_ROWS;
                for (col, slab) in page.cols.iter_entries() {
                    let crate::store::ColSlab::Mixed(cs) = slab.as_ref() else {
                        continue;
                    };
                    if cs.formula_mask == [0; 4] {
                        continue;
                    }
                    let mut check = |ro: u32, cell: &crate::model::Cell| {
                        let Some(f) = cell.formula.as_deref() else {
                            return;
                        };
                        if !f.contains('[') {
                            return;
                        }
                        let row = base + ro;
                        let inside = table_ranges.iter().any(|&(r1, c1, r2, c2)| {
                            row >= r1 && row <= r2 && col >= c1 && col <= c2
                        });
                        let nf = rewrite_table_column_refs(f, &actual_name, old, new, inside);
                        if nf != f {
                            out.push((row, col, nf.into()));
                        }
                    };
                    match &cs.repr {
                        crate::store::MixedSlabRepr::Sparse(items) => {
                            let mut idx = 0usize;
                            for w in 0..4 {
                                let mut bits = cs.present[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros();
                                    bits &= bits - 1;
                                    check((w as u32) * 64 + tz, &items[idx]);
                                    idx += 1;
                                }
                            }
                        }
                        crate::store::MixedSlabRepr::Dense(cells) => {
                            for w in 0..4 {
                                let mut bits = cs.present[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros();
                                    bits &= bits - 1;
                                    let ro = (w as u32) * 64 + tz;
                                    check(ro, &cells[ro as usize]);
                                }
                            }
                        }
                        crate::store::MixedSlabRepr::NumericWithExceptions(ex) => {
                            for &(ro, ref cell) in &ex.exceptions {
                                check(u32::from(ro), cell);
                            }
                        }
                        crate::store::MixedSlabRepr::Shared(sh) => {
                            for &(ro, ref cell) in &sh.overrides {
                                check(u32::from(ro), cell);
                            }
                            let mut buf = String::new();
                            for run in &sh.runs {
                                if !run.template.has_bracket() {
                                    continue;
                                }
                                for w in 0..4 {
                                    let mut bits = run.mask[w];
                                    while bits != 0 {
                                        let tz = bits.trailing_zeros();
                                        bits &= bits - 1;
                                        let ro = (w as u32) * 64 + tz;
                                        run.template.render_into(
                                            i64::from(run.dr_at(ro)),
                                            i64::from(run.dc),
                                            &mut buf,
                                        );
                                        let row = base + ro;
                                        let inside = table_ranges.iter().any(|&(r1, c1, r2, c2)| {
                                            row >= r1 && row <= r2 && col >= c1 && col <= c2
                                        });
                                        let nf = rewrite_table_column_refs(
                                            &buf,
                                            &actual_name,
                                            old,
                                            new,
                                            inside,
                                        );
                                        if nf != buf {
                                            out.push((row, col, nf.into()));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            };
            let edits: Vec<(u32, u32, std::sync::Arc<str>)> = if cand_pages.len() >= 16 {
                let workers = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1)
                    .min(8)
                    .min(cand_pages.len() / 4);
                let chunk_size = cand_pages.len().div_ceil(workers);
                let mut parts = vec![Vec::new(); workers];
                std::thread::scope(|s| {
                    for (chunk, dst) in cand_pages.chunks(chunk_size).zip(parts.iter_mut()) {
                        let scan_ref = &scan_page;
                        s.spawn(move || {
                            for &(pi, page) in chunk {
                                scan_ref(pi, page, dst);
                            }
                        });
                    }
                });
                parts.into_iter().flatten().collect()
            } else {
                let mut out = Vec::new();
                for &(pi, page) in &cand_pages {
                    scan_page(pi, page, &mut out);
                }
                out
            };
            let changed = !edits.is_empty();
            for (r, c, f) in edits {
                sh.set_formula_in_place(r, c, f);
            }
            changed
        };
        sh.edited |= sheet_changed;
    }
    let (header_row, header_col) = {
        let t = &wb.sheets[si].tables[ti];
        if t.header_row {
            (Some(t.range.0), t.range.1 + idx as u32)
        } else {
            (None, 0)
        }
    };
    let t = &mut wb.sheets[si].tables[ti];
    if let Some(formula) = t.calculated_columns.remove(&t.columns[idx]) {
        t.calculated_columns.insert(new.to_owned(), formula);
    }
    t.columns[idx] = new.to_string();
    t.column_ids = t.stable_column_ids();
    if let Some(hr) = header_row {
        let old_cell = wb.sheets[si].get(hr, header_col).map(|c| c.into_owned());
        let mut cell = old_cell.unwrap_or_default();
        cell.value = crate::model::Value::Text(new.into());
        cell.formula = None;
        wb.sheets[si].set(hr, header_col, cell);
    }
    wb.sheets[si].tables_dirty = true;
    wb.sheets[si].edited = true;
    true
}

/// 只转换引用目标表的结构化引用；其他表的裸 `[@X]` / `Other[Amount]`
/// 原样保留。用于转换区域，不能调用全局 `expand_structured`。
fn convert_target_table_refs(
    wb: &crate::model::Workbook,
    si: usize,
    row: u32,
    col: u32,
    body: &str,
    table_name: &str,
    bare_inside: bool,
) -> Option<String> {
    fn name_len_at(s: &str, name: &str) -> Option<usize> {
        let mut it = s.char_indices();
        let mut end = 0usize;
        for want in name.chars() {
            let (i, ch) = it.next()?;
            if !ch.eq_ignore_ascii_case(&want) {
                return None;
            }
            end = i + ch.len_utf8();
        }
        Some(end)
    }
    let mut out = String::with_capacity(body.len());
    let mut i = 0usize;
    let bytes = body.as_bytes();
    let mut changed = false;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(&body[start..i]);
            continue;
        }
        // 显式表名：大小写不敏感，后面紧跟方括号组。
        let prev_ok = i == 0
            || !(body[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.'));
        if prev_ok {
            if let Some(tlen) = name_len_at(&body[i..], table_name) {
                let after = i + tlen;
                if after < bytes.len() && bytes[after] == b'[' {
                    if let Some((_, end)) = bracket_group(&body[after..]) {
                        let token = &body[i..after + end];
                        if let Some(exp) =
                            expand_structured_at(wb, si, Some(row), Some(col), token)
                        {
                            out.push_str(&exp);
                            changed = true;
                            i = after + end;
                            continue;
                        }
                    }
                }
            }
        }
        if bytes[i] == b'[' {
            if let Some((_, end)) = bracket_group(&body[i..]) {
                let bare_ok = bare_inside
                    && (i == 0
                        || !(body[..i]
                            .chars()
                            .next_back()
                            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == ']')));
                if bare_ok {
                    let token = &body[i..i + end];
                    if let Some(exp) =
                        expand_structured_at(wb, si, Some(row), Some(col), token)
                    {
                        out.push_str(&exp);
                        changed = true;
                        i += end;
                        continue;
                    }
                }
                // 非目标表/非当前表裸引用：整组原样跳过，避免把内部列名当独立引用。
                out.push_str(&body[i..i + end]);
                i += end;
                continue;
            }
        }
        let ch = body[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    if changed { Some(out) } else { None }
}

/// 把表格转换为普通区域：只展开引用目标表的公式，再移除目标 Table 对象。
/// 其他表的结构化引用保持原文；数据、格式和值不动。
pub fn convert_table_to_range(wb: &mut crate::model::Workbook, table_name: &str) -> bool {
    let Some(si) = wb.sheets.iter().position(|s| {
        s.tables.iter().any(|t| {
            t.name.eq_ignore_ascii_case(table_name) || t.display.eq_ignore_ascii_case(table_name)
        })
    }) else {
        return false;
    };
    let (table_name, table_display) = wb.sheets[si]
        .tables
        .iter()
        .find(|t| {
            t.name.eq_ignore_ascii_case(table_name) || t.display.eq_ignore_ascii_case(table_name)
        })
        .map(|t| (t.name.clone(), t.display.clone()))
        .unwrap_or_default();
    let mut edits: Vec<(usize, u32, u32, std::sync::Arc<str>)> = Vec::new();
    for (sidx, sh) in wb.sheets.iter().enumerate() {
        let table_ranges: Vec<(u32, u32, u32, u32)> = if sidx == si {
            sh.tables
                .iter()
                .filter(|t| t.name.eq_ignore_ascii_case(&table_name))
                .map(|t| t.range)
                .collect()
        } else {
            Vec::new()
        };
        let cand_pages: Vec<(u32, &std::sync::Arc<crate::store::Page>)> = sh
            .cells()
            .iter_pages()
            .filter(|(_, p)| p.may_have_formula)
            .collect();
        if cand_pages.is_empty() {
            continue;
        }
        let scan_page = |pi: u32, page: &crate::store::Page, out: &mut Vec<(usize, u32, u32, std::sync::Arc<str>)>| {
            let base = pi * crate::store::PAGE_ROWS;
            for (col, slab) in page.cols.iter_entries() {
                let crate::store::ColSlab::Mixed(cs) = slab.as_ref() else {
                    continue;
                };
                if cs.formula_mask == [0; 4] {
                    continue;
                }
                let mut check = |ro: u32, cell: &crate::model::Cell| {
                    let Some(f) = cell.formula.as_deref() else {
                        return;
                    };
                    if !f.contains('[') {
                        return;
                    }
                    let row = base + ro;
                    let body = f.strip_prefix('=').unwrap_or(f);
                    let inside = table_ranges.iter().any(|&(r1, c1, r2, c2)| {
                        row >= r1 && row <= r2 && col >= c1 && col <= c2
                    });
                    if let Some(e) =
                        convert_target_table_refs(wb, sidx, row, col, body, &table_name, inside)
                    {
                        let nf = format!("={}", e);
                        if nf != f {
                            out.push((sidx, row, col, nf.into()));
                        }
                    }
                };
                match &cs.repr {
                    crate::store::MixedSlabRepr::Sparse(items) => {
                        let mut idx = 0usize;
                        for w in 0..4 {
                            let mut bits = cs.present[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros();
                                bits &= bits - 1;
                                check((w as u32) * 64 + tz, &items[idx]);
                                idx += 1;
                            }
                        }
                    }
                    crate::store::MixedSlabRepr::Dense(cells) => {
                        for w in 0..4 {
                            let mut bits = cs.present[w];
                            while bits != 0 {
                                let tz = bits.trailing_zeros();
                                bits &= bits - 1;
                                let ro = (w as u32) * 64 + tz;
                                check(ro, &cells[ro as usize]);
                            }
                        }
                    }
                    crate::store::MixedSlabRepr::NumericWithExceptions(ex) => {
                        for &(ro, ref cell) in &ex.exceptions {
                            check(u32::from(ro), cell);
                        }
                    }
                    crate::store::MixedSlabRepr::Shared(sh) => {
                        for &(ro, ref cell) in &sh.overrides {
                            check(u32::from(ro), cell);
                        }
                        let mut buf = String::new();
                        for run in &sh.runs {
                            if !run.template.has_bracket() {
                                continue;
                            }
                            for w in 0..4 {
                                let mut bits = run.mask[w];
                                while bits != 0 {
                                    let tz = bits.trailing_zeros();
                                    bits &= bits - 1;
                                    let ro = (w as u32) * 64 + tz;
                                    run.template.render_into(
                                        i64::from(run.dr_at(ro)),
                                        i64::from(run.dc),
                                        &mut buf,
                                    );
                                    let row = base + ro;
                                    let body = buf.strip_prefix('=').unwrap_or(&buf);
                                    let inside = table_ranges.iter().any(|&(r1, c1, r2, c2)| {
                                        row >= r1 && row <= r2 && col >= c1 && col <= c2
                                    });
                                    if let Some(e) = convert_target_table_refs(
                                        wb,
                                        sidx,
                                        row,
                                        col,
                                        body,
                                        &table_name,
                                        inside,
                                    ) {
                                        let nf = format!("={}", e);
                                        if nf != buf {
                                            out.push((sidx, row, col, nf.into()));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };
        if cand_pages.len() >= 16 {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .min(8)
                .min(cand_pages.len() / 4);
            let chunk_size = cand_pages.len().div_ceil(workers);
            let mut parts = vec![Vec::new(); workers];
            std::thread::scope(|s| {
                for (chunk, dst) in cand_pages.chunks(chunk_size).zip(parts.iter_mut()) {
                    let scan_ref = &scan_page;
                    s.spawn(move || {
                        for &(pi, page) in chunk {
                            scan_ref(pi, page, dst);
                        }
                    });
                }
            });
            for p in parts {
                edits.extend(p);
            }
        } else {
            for &(pi, page) in &cand_pages {
                scan_page(pi, page, &mut edits);
            }
        }
    }
    let convert_expr = |sidx: usize, r: u32, c: u32, raw: &str, inside: bool| -> Option<String> {
        if !raw.contains('[') {
            return None;
        }
        let has_eq = raw.starts_with('=');
        let body = raw.strip_prefix('=').unwrap_or(raw);
        let expanded = convert_target_table_refs(wb, sidx, r, c, body, &table_name, inside)?;
        let next = if has_eq { format!("={expanded}") } else { expanded };
        (next != raw).then_some(next)
    };
    let mut name_edits: Vec<(usize, String)> = Vec::new();
    for (ni, (_, _, refers_to)) in wb.names.iter().enumerate() {
        if let Some(next) = convert_expr(usize::MAX, 0, 0, refers_to, false) {
            name_edits.push((ni, next));
        }
    }
    let mut calc_col_edits: Vec<(usize, usize, String, String)> = Vec::new();
    let mut cf_edits: Vec<(usize, usize, crate::cf::CfBlock)> = Vec::new();
    let mut dv_edits: Vec<(usize, usize, String, String)> = Vec::new();
    let mut chart_edits: Vec<(usize, usize, crate::charts::Chart)> = Vec::new();
    for (sidx, sh) in wb.sheets.iter().enumerate() {
        let target_ranges: Vec<(u32, u32, u32, u32)> = if sidx == si {
            sh.tables
                .iter()
                .filter(|t| t.name.eq_ignore_ascii_case(&table_name))
                .map(|t| t.range)
                .collect()
        } else {
            Vec::new()
        };
        for (ti, t) in sh.tables.iter().enumerate() {
            if sidx == si && t.name.eq_ignore_ascii_case(&table_name) {
                continue;
            }
            let data_row = t.range.0 + u32::from(t.header_row);
            for (offset, col_name) in t.columns.iter().enumerate() {
                let Some(def) = t.calculated_columns.get(col_name) else {
                    continue;
                };
                if let Some(next) =
                    convert_expr(sidx, data_row, t.range.1 + offset as u32, def, false)
                {
                    calc_col_edits.push((sidx, ti, col_name.clone(), next));
                }
            }
        }
        for (bi, blk) in sh.cf.blocks.iter().enumerate() {
            let (ar, ac) = crate::transform::ranges_anchor(&blk.ranges).unwrap_or((0, 0));
            let inside = sidx == si
                && target_ranges
                    .iter()
                    .any(|&(r1, c1, r2, c2)| ar >= r1 && ar <= r2 && ac >= c1 && ac <= c2);
            let mut next_blk = blk.clone();
            let mut changed = false;
            for rule in &mut next_blk.rules {
                changed |= rule.kind.rewrite_formulas(|f| {
                    convert_expr(sidx, ar, ac, f, inside).unwrap_or_else(|| f.to_string())
                });
            }
            if changed {
                cf_edits.push((sidx, bi, next_blk));
            }
        }
        for (di, dv) in sh.dv.iter().enumerate() {
            let (ar, ac) = crate::transform::ranges_anchor(&dv.ranges).unwrap_or((0, 0));
            let inside = sidx == si
                && target_ranges
                    .iter()
                    .any(|&(r1, c1, r2, c2)| ar >= r1 && ar <= r2 && ac >= c1 && ac <= c2);
            let inline_list = dv.kind == crate::dv::DvKind::List
                && crate::dv::inline_list_literal(&dv.f1).is_some();
            let f1 = if inline_list {
                dv.f1.clone()
            } else {
                convert_expr(sidx, ar, ac, &dv.f1, inside).unwrap_or_else(|| dv.f1.clone())
            };
            let f2 = convert_expr(sidx, ar, ac, &dv.f2, inside).unwrap_or_else(|| dv.f2.clone());
            if f1 != dv.f1 || f2 != dv.f2 {
                dv_edits.push((sidx, di, f1, f2));
            }
        }
        for (ci, ch) in sh.charts.iter().enumerate() {
            let mut next_ch = ch.clone();
            if next_ch.rewrite_refs_with(|f| {
                convert_expr(usize::MAX, 0, 0, f, false).unwrap_or_else(|| f.to_string())
            }) {
                chart_edits.push((sidx, ci, next_ch));
            }
        }
    }
    for (sidx, r, c, f) in edits {
        wb.sheets[sidx].set_formula_in_place(r, c, f);
    }
    for (ni, next) in name_edits {
        wb.names[ni].2 = next;
        wb.names_dirty = true;
    }
    for (sidx, ti, col_name, next) in calc_col_edits {
        if let Some(slot) = wb.sheets[sidx].tables[ti].calculated_columns.get_mut(&col_name) {
            *slot = next;
            wb.sheets[sidx].tables_dirty = true;
        }
    }
    for (sidx, bi, next_blk) in cf_edits {
        wb.sheets[sidx].cf.blocks[bi] = next_blk;
        wb.sheets[sidx].cf_dirty = true;
    }
    for (sidx, di, f1, f2) in dv_edits {
        wb.sheets[sidx].dv[di].f1 = f1;
        wb.sheets[sidx].dv[di].f2 = f2;
        wb.sheets[sidx].dv_dirty = true;
    }
    for (sidx, ci, next_ch) in chart_edits {
        wb.sheets[sidx].charts[ci] = next_ch;
        wb.sheets[sidx].charts_dirty = true;
    }
    let table_source = crate::pivot_parse::named_pivot_source(wb, Some(si), &table_name);
    let sh = &mut wb.sheets[si];
    let before = sh.tables.len();
    let removed_range = sh.tables.iter().find(|t| t.name.eq_ignore_ascii_case(&table_name))
        .and_then(Table::filter_range);
    sh.tables.retain(|t| !t.name.eq_ignore_ascii_case(&table_name));
    if sh.tables.len() == before {
        return false;
    }
    if removed_range.is_some() {
        if sh.filter.as_ref().is_some_and(|f| Some(f.range) == removed_range) {
            sh.filter = None;
        }
        sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);
        sh.filter_dirty = true;
    }
    sh.tables_dirty = true;
    sh.edited = true;
    for p in &mut wb.pivots {
        if p.source_name.as_deref().is_some_and(|sn| {
            sn.eq_ignore_ascii_case(&table_name)
                || (!table_display.is_empty() && sn.eq_ignore_ascii_case(&table_display))
        }) {
            p.source_name = None;
            // The table can have grown since the last refresh.
            if let Some((_, rect)) = table_source.filter(|(_, rect)| {
                rect.2 > rect.0 && (rect.1, rect.3) == (p.spec.source.1, p.spec.source.3)
            }) {
                p.spec.source = rect;
            }
            p.modified = true;
        }
    }
    true
}

/// 计算列自动填充：把表格该列已有的公式复制到同列其余数据行。
/// 只处理公式，不覆盖已有公式；返回填充的单元格数。
pub fn fill_calculated_column(
    sheet: &mut crate::model::Sheet,
    table_name: &str,
    col_name: &str,
) -> usize {
    let Some(ti) = sheet.tables.iter().position(|t| {
        t.name.eq_ignore_ascii_case(table_name) || t.display.eq_ignore_ascii_case(table_name)
    }) else {
        return 0;
    };
    let t = &sheet.tables[ti];
    let Some(ci) = t.columns.iter().position(|c| same_col_name(c, col_name)) else {
        return 0;
    };
    let col = t.range.1 + ci as u32;
    let data_start = if t.header_row {
        t.range.0 + 1
    } else {
        t.range.0
    };
    let data_end = if t.totals_row {
        t.range.2.saturating_sub(1)
    } else {
        t.range.2
    };
    if data_start > data_end {
        return 0;
    }
    // Find first formula row in `[data_start..=data_end]` scanning only formula-bearing pages/slabs!
    let p1 = data_start / crate::store::PAGE_ROWS;
    let p2 = data_end / crate::store::PAGE_ROWS;
    let mut found_src: Option<(u32, std::sync::Arc<str>)> = None;
    for (pi, page) in sheet.cells().iter_pages_in(p1, p2) {
        if !page.may_have_formula {
            continue;
        }
        let Some(slab) = page.cols.get(col) else {
            continue;
        };
        if !slab.is_mixed() {
            continue;
        }
        let base = pi * crate::store::PAGE_ROWS;
        let lo = data_start.saturating_sub(base);
        let hi = (data_end - base).min(crate::store::PAGE_ROWS - 1);
        for ro in lo..=hi {
            if let Some(f_arc) = slab.formula_arc_of(ro) {
                found_src = Some((base + ro, f_arc.clone()));
                break;
            }
        }
        if found_src.is_some() {
            break;
        }
    }
    let Some((src_row, src_formula_arc)) = found_src else {
        return 0;
    };
    let src_formula = src_formula_arc.as_ref().to_string();
    let mut shift = crate::refs::Shift {
        axis: crate::refs::Axis::Row,
        translate: Some((1, 0)),
        target_sheet: sheet.name.clone(),
        own_sheet: sheet.name.clone(),
        ..Default::default()
    };
    // Fast check: pure structured-ref formulas like `=[@单价]*[@数量]` are invariant under row translation!
    let row_invariant = crate::refs::rewrite(&src_formula, &shift) == src_formula;
    let mut filled = 0;
    for r in data_start..=data_end {
        if r == src_row || sheet.get_view(r, col).is_some_and(|v| !v.is_blank()) {
            continue;
        }
        let formula_arc = if row_invariant {
            src_formula_arc.clone()
        } else {
            shift.translate = Some((r as i64 - src_row as i64, 0));
            crate::refs::rewrite(&src_formula, &shift).into()
        };
        sheet.set(
            r,
            col,
            crate::model::Cell {
                value: crate::model::Value::Empty,
                formula: Some(formula_arc),
            },
        );
        filled += 1;
    }
    if filled > 0 {
        sheet.edited = true;
    }
    filled
}


#[derive(Clone)]
enum StructuredPiece {
    Literal(usize, usize),
    BareThisRow { inner: (usize, usize) },
    BareOther { raw: (usize, usize), inner: (usize, usize) },
    Named { raw: (usize, usize), name: (usize, usize), inner: (usize, usize) },
}

#[derive(Clone)]
struct ParsedStructuredTemplate {
    has_candidates: bool,
    pieces: Vec<StructuredPiece>,
}

fn parse_structured_template(body: &str) -> ParsedStructuredTemplate {
    let mut pieces = Vec::new();
    let mut has_candidates = false;
    let push_lit = |pieces: &mut Vec<StructuredPiece>, a: usize, b: usize| {
        if a >= b {
            return;
        }
        if let Some(StructuredPiece::Literal(_, prev_b)) = pieces.last_mut()
            && *prev_b == a
        {
            *prev_b = b;
        } else {
            pieces.push(StructuredPiece::Literal(a, b));
        }
    };
    let mut start = 0usize;
    let optional = crate::lambda_optional::bracket_ranges(body);
    for decl in optional.into_iter().chain(std::iter::once(body.len()..body.len())) {
        let mut seg_off = start;
        for (in_quote, seg) in split_quoted_structured(&body[start..decl.start]) {
            let seg_len = seg.len();
            if in_quote || !seg.as_bytes().contains(&b'[') {
                push_lit(&mut pieces, seg_off, seg_off + seg_len);
                seg_off += seg_len;
                continue;
            }
            let bytes = seg.as_bytes();
            let mut i = 0usize;
            while i < bytes.len() {
                let b = bytes[i];
                if b == b'['
                    && let Some((inner, end_len)) = bracket_group(&seg[i..])
                {
                    let inner_start = seg_off + i + 1;
                    let inner_end = inner_start + inner.len();
                    let is_this_row = inner.trim_start().starts_with('@')
                        || inner
                            .as_bytes()
                            .windows(9)
                            .any(|w| w.eq_ignore_ascii_case(b"#THIS ROW"));
                    if is_this_row {
                        has_candidates = true;
                        pieces.push(StructuredPiece::BareThisRow {
                            inner: (inner_start, inner_end),
                        });
                        i += end_len;
                        continue;
                    }
                    let after = seg[i + end_len..].trim_start();
                    let looks_like_ext_book = after.starts_with('!')
                        || after.starts_with('\'')
                        || after
                            .chars()
                            .next()
                            .is_some_and(|ch| ch.is_alphabetic() || ch == '_');
                    if !looks_like_ext_book {
                        has_candidates = true;
                        pieces.push(StructuredPiece::BareOther {
                            raw: (seg_off + i, seg_off + i + end_len),
                            inner: (inner_start, inner_end),
                        });
                        i += end_len;
                        continue;
                    }
                }
                let ch0 = if b < 0x80 {
                    b as char
                } else {
                    seg[i..].chars().next().unwrap()
                };
                if ch0.is_alphanumeric() || matches!(ch0, '_' | '.' | '\\') {
                    let ident_start = i;
                    i += ch0.len_utf8();
                    while i < bytes.len() {
                        let nb = bytes[i];
                        if nb < 0x80 {
                            if nb.is_ascii_alphanumeric() || matches!(nb, b'_' | b'.' | b'\\') {
                                i += 1;
                            } else {
                                break;
                            }
                        } else {
                            let ch = seg[i..].chars().next().unwrap();
                            if ch.is_alphanumeric() || matches!(ch, '_' | '.' | '\\') {
                                i += ch.len_utf8();
                            } else {
                                break;
                            }
                        }
                    }
                    if i < bytes.len()
                        && bytes[i] == b'['
                        && let Some((inner, end_len)) = bracket_group(&seg[i..])
                    {
                        has_candidates = true;
                        let inner_start = seg_off + i + 1;
                        pieces.push(StructuredPiece::Named {
                            raw: (seg_off + ident_start, seg_off + i + end_len),
                            name: (seg_off + ident_start, seg_off + i),
                            inner: (inner_start, inner_start + inner.len()),
                        });
                        i += end_len;
                        continue;
                    }
                    push_lit(&mut pieces, seg_off + ident_start, seg_off + i);
                    continue;
                }
                let clen = ch0.len_utf8();
                push_lit(&mut pieces, seg_off + i, seg_off + i + clen);
                i += clen;
            }
            seg_off += seg_len;
        }
        push_lit(&mut pieces, decl.start, decl.end);
        start = decl.end;
    }
    ParsedStructuredTemplate {
        has_candidates,
        pieces,
    }
}

/// 带当前公式位置的结构化引用展开。`cur_row`/`cur_col` 决定 `@` / `#This Row`
/// 的归属表；同一行有多张表时必须用公式列定位，不能取第一张。
pub fn expand_structured_at(
    wb: &crate::model::Workbook,
    si: usize,
    cur_row: Option<u32>,
    cur_col: Option<u32>,
    body: &str,
) -> Option<String> {
    if !body.as_bytes().contains(&b'[') {
        return None;
    }
    // Pure syntax-only 64-slot thread-local template cache: reuses bracket/quote lexing
    // across 100k calculated-column rows sharing the same formula without depending on workbook state.
    thread_local! {
        static TEMPLATE_CACHE: std::cell::RefCell<Vec<(String, std::sync::Arc<ParsedStructuredTemplate>)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    let tmpl = TEMPLATE_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if let Some(pos) = cache.iter().position(|(k, _)| k == body) {
            let arc = cache[pos].1.clone();
            if pos != 0 {
                cache.swap(0, pos);
            }
            return arc;
        }
        let parsed = std::sync::Arc::new(parse_structured_template(body));
        if body.len() <= 2048 {
            if cache.len() >= 64 {
                cache.pop();
            }
            cache.insert(0, (body.to_string(), parsed.clone()));
        }
        parsed
    });
    if !tmpl.has_candidates {
        return None;
    }

    // Lazy output allocation: external refs like `[1]Sheet1!A1` or unknown identifiers do 0 String allocs.
    fn ensure_out<'a>(out: &'a mut Option<String>, body: &str, prefix_end: usize) -> &'a mut String {
        out.get_or_insert_with(|| {
            let mut s = String::with_capacity(body.len() + 16);
            s.push_str(&body[..prefix_end]);
            s
        })
    }
    let mut out: Option<String> = None;
    let mut written_prefix = 0usize;
    let mut scratch = String::new();

    for piece in &tmpl.pieces {
        match *piece {
            StructuredPiece::Literal(a, b) => {
                if let Some(s) = out.as_mut() {
                    s.push_str(&body[a..b]);
                } else {
                    written_prefix = b;
                }
            }
            StructuredPiece::BareThisRow { inner: (ia, ib) } => {
                let s = ensure_out(&mut out, body, written_prefix);
                let (Some(row), Some(col)) = (cur_row, cur_col) else {
                    s.push_str("#VALUE!");
                    continue;
                };
                if let Some((tbl, on_si)) = find_table_at(wb, si, row, col) {
                    push_table_spec(wb, si, on_si, cur_row, tbl, &body[ia..ib], false, s);
                } else {
                    s.push_str("#VALUE!");
                }
            }
            StructuredPiece::BareOther {
                raw: (ra, rb),
                inner: (ia, ib),
            } => {
                if let (Some(row), Some(col)) = (cur_row, cur_col)
                    && let Some((tbl, on_si)) = find_table_at(wb, si, row, col)
                {
                    scratch.clear();
                    push_table_spec(wb, si, on_si, cur_row, tbl, &body[ia..ib], false, &mut scratch);
                    if scratch != "#REF!" {
                        let s = ensure_out(&mut out, body, written_prefix);
                        s.push_str(&scratch);
                        continue;
                    }
                }
                if let Some(s) = out.as_mut() {
                    s.push_str(&body[ra..rb]);
                } else {
                    written_prefix = rb;
                }
            }
            StructuredPiece::Named {
                raw: (ra, rb),
                name: (na, nb),
                inner: (ia, ib),
            } => {
                if let Some((tbl, on_si)) = find_table(wb, si, &body[na..nb]) {
                    let s = ensure_out(&mut out, body, written_prefix);
                    push_table_spec(wb, si, on_si, cur_row, tbl, &body[ia..ib], true, s);
                } else if let Some(s) = out.as_mut() {
                    s.push_str(&body[ra..rb]);
                } else {
                    written_prefix = rb;
                }
            }
        }
    }
    out
}

#[inline]
fn push_col_label(mut col: u32, out: &mut String) {
    let mut buf = [0u8; 4];
    let mut n = 0usize;
    loop {
        buf[n] = b'A' + (col % 26) as u8;
        n += 1;
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    for i in (0..n).rev() {
        out.push(buf[i] as char);
    }
}

#[inline]
fn push_u32_decimal(mut v: u32, out: &mut String) {
    let mut buf = [0u8; 10];
    let mut n = 0usize;
    loop {
        buf[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    for i in (0..n).rev() {
        out.push(buf[i] as char);
    }
}

#[inline]
fn push_sheet_prefix(wb: &crate::model::Workbook, on_si: usize, si: usize, out: &mut String) {
    if on_si == si {
        return;
    }
    out.push('\'');
    let name = &wb.sheets[on_si].name;
    if name.as_bytes().contains(&b'\'') {
        for ch in name.chars() {
            if ch == '\'' {
                out.push('\'');
            }
            out.push(ch);
        }
    } else {
        out.push_str(name);
    }
    out.push_str("'!");
}

#[inline]
fn push_ref_text(r1: u32, c1: u32, r2: u32, c2: u32, out: &mut String) {
    push_col_label(c1, out);
    push_u32_decimal(r1 + 1, out);
    if r1 != r2 || c1 != c2 {
        out.push(':');
        push_col_label(c2, out);
        push_u32_decimal(r2 + 1, out);
    }
}

fn strip_outer_brackets(s: &str) -> &str {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('[') && t.ends_with(']') {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

/// 按顶层逗号切分说明符；列名里的逗号在 `[...]` 内，不切。
fn split_specs(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' {
            i += 1;
            if i < bytes.len() {
                i += s[i..].chars().next().map_or(1, char::len_utf8);
            }
            continue;
        }
        match b {
            b'[' => depth += 1,
            b']' => depth -= 1,
            b',' if depth == 0 => {
                let piece = &s[start..i];
                if !piece.trim().is_empty() {
                    out.push(piece);
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < bytes.len() {
        let piece = &s[start..];
        if !piece.trim().is_empty() {
            out.push(piece);
        }
    }
    out
}

fn split_colon(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            i += 1;
            if i < bytes.len() {
                i += s[i..].chars().next().map_or(1, char::len_utf8);
            }
            continue;
        }
        match bytes[i] {
            b'[' => depth += 1,
            b']' => depth -= 1,
            b':' if depth == 0 => {
                return Some((&s[..i], &s[i + 1..]));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn push_table_spec(
    wb: &crate::model::Workbook,
    si: usize,
    on_si: usize,
    cur_row: Option<u32>,
    tbl: &Table,
    inner: &str,
    allow_empty: bool,
    out: &mut String,
) {
    let (r1, c1, r2, c2) = tbl.range;
    let data_start = if tbl.header_row { r1 + 1 } else { r1 };
    let data_end = if tbl.totals_row {
        r2.saturating_sub(1)
    } else {
        r2
    };
    let col_count = (c2.saturating_sub(c1) + 1) as usize;
    let mut areas = [0u8; 4]; // bitset/list: 1=data, 2=headers, 3=totals, 4=all
    let mut area_len = 0usize;
    let mut this_row = false;
    let mut col_start: Option<usize> = None;
    let mut col_end: Option<usize> = None;
    let mut bad = false;

    let specs = split_specs(inner);
    if specs.is_empty() && !allow_empty {
        out.push_str("#REF!");
        return;
    }
    for raw in specs {
        let outer = raw.trim();
        let mut escaped = outer.starts_with('\'');
        let mut tok = unescape_ident(outer);
        if !escaped && tok.starts_with('@') {
            this_row = true;
            let trimmed = match tok {
                std::borrow::Cow::Borrowed(s) => {
                    std::borrow::Cow::Borrowed(s[1..].trim())
                }
                std::borrow::Cow::Owned(s) => {
                    std::borrow::Cow::Owned(s[1..].trim().to_string())
                }
            };
            escaped = trimmed.starts_with('\'');
            tok = trimmed;
        }
        // Only check `direct_col_match` + `split_colon` when `:` actually appears!
        if tok.as_bytes().contains(&b':') {
            let direct_col_match = tbl.columns.iter().any(|c| c.eq_ignore_ascii_case(&tok));
            if !direct_col_match && let Some((a, b)) = split_colon(&tok) {
                let ca = unescape_ident(strip_outer_brackets(a).trim());
                let cb = unescape_ident(strip_outer_brackets(b).trim());
                if ca.is_empty() || cb.is_empty() {
                    bad = true;
                    continue;
                }
                let ia = tbl
                    .columns
                    .iter()
                    .position(|c| c.eq_ignore_ascii_case(&ca));
                let ib = tbl
                    .columns
                    .iter()
                    .position(|c| c.eq_ignore_ascii_case(&cb));
                match (ia, ib) {
                    (Some(x), Some(y)) => {
                        col_start = Some(x.min(y));
                        col_end = Some(x.max(y));
                    }
                    _ => bad = true,
                }
                continue;
            }
        }
        // 普通说明符去掉一层方括号：[#Data] / [Amount] / [@[Amount]]
        if tok.starts_with('[') && tok.ends_with(']') {
            let inner_t = strip_outer_brackets(&tok);
            escaped = inner_t.starts_with('\'');
            tok = std::borrow::Cow::Owned(unescape_ident(inner_t).into_owned());
        }
        if !escaped && tok.eq_ignore_ascii_case("#THIS ROW") {
            this_row = true;
            continue;
        }
        if !escaped && tok.starts_with('#') {
            let a = if tok.eq_ignore_ascii_case("#DATA") {
                1u8
            } else if tok.eq_ignore_ascii_case("#HEADERS") {
                2u8
            } else if tok.eq_ignore_ascii_case("#TOTALS") {
                3u8
            } else if tok.eq_ignore_ascii_case("#ALL") {
                4u8
            } else {
                bad = true;
                continue;
            };
            if !areas[..area_len].contains(&a) {
                areas[area_len] = a;
                area_len += 1;
            }
            continue;
        }
        if tok.is_empty() {
            if this_row {
                continue;
            }
            bad = true;
            continue;
        }
        let idx = tbl.columns.iter().position(|c| c.eq_ignore_ascii_case(&tok));
        match idx {
            Some(x) => {
                if col_start.is_some() {
                    bad = true;
                } else {
                    col_start = Some(x);
                    col_end = Some(x);
                }
            }
            None => bad = true,
        }
    }

    if bad || (this_row && area_len > 0) {
        out.push_str("#REF!");
        return;
    }

    let (cs, ce) = match (col_start, col_end) {
        (Some(a), Some(b)) => (a, b),
        _ => (0, col_count.saturating_sub(1)),
    };
    if col_count == 0 || cs >= col_count || ce >= col_count {
        out.push_str("#REF!");
        return;
    }
    let abs_c1 = c1 + cs as u32;
    let abs_c2 = c1 + ce as u32;

    if this_row {
        match cur_row {
            Some(row) if row >= data_start && row <= data_end => {
                push_sheet_prefix(wb, on_si, si, out);
                push_ref_text(row, abs_c1, row, abs_c2, out);
            }
            _ => out.push_str("#VALUE!"),
        }
        return;
    }
    if area_len == 0 {
        areas[0] = 1;
        area_len = 1;
    }
    let mut spans = [(0u32, 0u32); 4];
    let mut span_len = 0usize;
    for &area in &areas[..area_len] {
        let sp = match area {
            2 if tbl.header_row => (r1, r1),
            1 if data_start <= data_end => (data_start, data_end),
            3 if tbl.totals_row && r2 > r1 => (r2, r2),
            4 => (r1, r2),
            _ => {
                out.push_str("#REF!");
                return;
            }
        };
        spans[span_len] = sp;
        span_len += 1;
    }
    spans[..span_len].sort_unstable();
    let mut joined = [(0u32, 0u32); 4];
    let mut joined_len = 0usize;
    for &(lo, hi) in &spans[..span_len] {
        if joined_len > 0 && lo <= joined[joined_len - 1].1.saturating_add(1) {
            joined[joined_len - 1].1 = joined[joined_len - 1].1.max(hi);
        } else {
            joined[joined_len] = (lo, hi);
            joined_len += 1;
        }
    }
    if joined_len == 1 {
        let (lo, hi) = joined[0];
        push_sheet_prefix(wb, on_si, si, out);
        push_ref_text(lo, abs_c1, hi, abs_c2, out);
    } else {
        out.push('(');
        for (idx, &(lo, hi)) in joined[..joined_len].iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            push_sheet_prefix(wb, on_si, si, out);
            push_ref_text(lo, abs_c1, hi, abs_c2, out);
        }
        out.push(')');
    }
}

fn find_table_at(
    wb: &crate::model::Workbook,
    si: usize,
    row: u32,
    col: u32,
) -> Option<(&Table, usize)> {
    wb.sheets.get(si)?.tables.iter().find_map(|t| {
        if t.range.0 <= row && row <= t.range.2 && t.range.1 <= col && col <= t.range.3 {
            Some((t, si))
        } else {
            None
        }
    })
}

/// 按表名（不区分大小写，匹配 `name` 或 `display`）定位表格的数据区 `(sheet_idx, (r1, c1, r2, c2))`。
/// 供公式求值器解析裸表名引用（如 `=SUM(Table1)`）使用。
pub fn find_table_data_range(
    wb: &crate::model::Workbook,
    name: &str,
) -> Option<(usize, (u32, u32, u32, u32))> {
    for (idx, sheet) in wb.sheets.iter().enumerate() {
        for t in &sheet.tables {
            if t.name.eq_ignore_ascii_case(name) || t.display.eq_ignore_ascii_case(name) {
                let (r1, c1, r2, c2) = t.range;
                let data_start = if t.header_row { r1 + 1 } else { r1 };
                let data_end = if t.totals_row {
                    r2.checked_sub(1)?
                } else {
                    r2
                };
                if data_start > data_end || c1 > c2 {
                    return None;
                }
                return Some((idx, (data_start, c1, data_end, c2)));
            }
        }
    }
    None
}

fn find_table<'a>(
    wb: &'a crate::model::Workbook,
    si: usize,
    name: &str,
) -> Option<(&'a Table, usize)> {
    // Fast-check active sheet first before scanning other sheets.
    if let Some(sheet) = wb.sheets.get(si) {
        for t in sheet.tables.iter() {
            if t.name.eq_ignore_ascii_case(name) || t.display.eq_ignore_ascii_case(name) {
                return Some((t, si));
            }
        }
    }
    for (idx, sheet) in wb.sheets.iter().enumerate() {
        if idx == si {
            continue;
        }
        for t in sheet.tables.iter() {
            if t.name.eq_ignore_ascii_case(name) || t.display.eq_ignore_ascii_case(name) {
                return Some((t, idx));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_definition() {
        let xml = r#"<table id="1" name="Table1" displayName="Table1" ref="A1:C4" totalsRowShown="{}"><tableColumns count="3"><tableColumn id="1" name="姓名"/><tableColumn id="2" name="部门"/><tableColumn id="3" name="金额"/></tableColumns></table>"#;
        let t = parse_table_xml(xml).unwrap();
        assert_eq!(t.name, "Table1");
        assert_eq!(t.range, (0, 0, 3, 2));
        assert_eq!(t.columns, vec!["姓名", "部门", "金额"]);
        assert!(t.header_row);
    }

    #[test]
    fn a1_roundtrip() {
        assert_eq!(a1((0, 0, 3, 2)), "A1:C4");
        assert_eq!(parse_a1("A1:C4"), Some((0, 0, 3, 2)));
    }

    #[test]
    fn prefixed_table_columns_preserve_names_ids_calculations_and_totals() {
        let xml = r#"<x:table xmlns:x="http://schemas.openxmlformats.org/spreadsheetml/2006/main"
            displayName="Sales" name="Sales" ref="B2:C8" totalsRowCount="1">
            <x:tableColumns count="2">
                <x:tableColumn id="3" name="A&amp;B"/>
                <x:tableColumn id="7" name="Net" totalsRowFunction="sum">
                    <x:calculatedColumnFormula>[@[A&amp;B]]*2</x:calculatedColumnFormula>
                </x:tableColumn>
            </x:tableColumns><x:tableStyleInfo name="TableStyleDark3"/>
        </x:table>"#;
        let table = parse_table_xml(xml).unwrap();
        assert_eq!(table.columns, ["A&B", "Net"]);
        assert_eq!(table.column_ids, [3, 7]);
        assert_eq!(table.totals_fns, ["none", "sum"]);
        assert_eq!(table.calculated_columns["Net"], "[@[A&B]]*2");
        assert_eq!(table.style_name, "TableStyleDark3");
    }
}

fn attr_of(tag: &str, key: &str) -> Option<String> {
    let pat = format!("{key}=\"");
    let i = tag.find(&pat)? + pat.len();
    let rest = &tag[i..];
    let j = rest.find('"')?;
    Some(rest[..j].to_string())
}

fn sheet_root_open_tag(xml: &str) -> &str {
    let mut s = xml.trim_start_matches('\u{feff}').trim_start();
    loop {
        if let Some(rest) = s.strip_prefix("<?") {
            let Some(end) = rest.find("?>") else {
                return "";
            };
            s = rest[end + 2..].trim_start();
        } else if let Some(rest) = s.strip_prefix("<!--") {
            let Some(end) = rest.find("-->") else {
                return "";
            };
            s = rest[end + 3..].trim_start();
        } else {
            break;
        }
    }
    if !s.starts_with('<') {
        return "";
    }
    match s.find('>') {
        Some(end) => &s[..=end],
        None => s,
    }
}

fn sheet_root_prefix(xml: &str) -> &str {
    let trimmed = xml.trim_start_matches('\u{feff}').trim_start();
    let after_decl = if let Some(rest) = trimmed.strip_prefix("<?xml") {
        rest.find("?>").map_or(trimmed, |i| rest[i + 2..].trim_start())
    } else {
        trimmed
    };
    let Some(rest) = after_decl.strip_prefix('<') else {
        return "";
    };
    let name_end = rest
        .bytes()
        .position(|b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
        .unwrap_or(rest.len());
    let qname = &rest[..name_end];
    match qname.split_once(':') {
        Some((p, "worksheet")) if !p.is_empty() => &qname[..p.len() + 1],
        _ => "",
    }
}

fn extract_table_id(part_path: &str, xml: &str) -> Option<u32> {
    if let Some(pos) = xml.find("<table ").or_else(|| xml.find(":table ")) {
        let tail = &xml[pos..];
        let end = tail.find('>').unwrap_or(tail.len());
        if let Some(id) = attr_of(&tail[..end], "id").and_then(|v| v.parse::<u32>().ok())
            && id > 0
        {
            return Some(id);
        }
    }
    part_path
        .rsplit('/')
        .next()
        .and_then(|f| f.strip_prefix("table"))
        .and_then(|s| s.strip_suffix(".xml"))
        .and_then(|n| n.parse::<u32>().ok())
        .filter(|&id| id > 0)
}

/// 把 sheet 的表格部件同步成 `tables`：删除旧的 tableN.xml / rels / tableParts，
/// 再按当前模型重新生成（`tables` 为空就是“转换为区域”）。
pub fn sync(path: &Path, sheet_name: &str, tables: &[Table]) -> anyhow::Result<()> {
    let names = tables.iter().map(|t| t.name.clone()).collect();
    sync_with_tables(
        path,
        sheet_name,
        tables,
        &crate::FormulaNames {
            tables: names,
            ..Default::default()
        },
        None,
    )
}

/// `sheet` supplies the totals row's text and formulas, which the table part repeats.
pub(crate) fn sync_with_tables(
    path: &Path,
    sheet_name: &str,
    tables: &[Table],
    formula_names: &crate::FormulaNames,
    sheet: Option<&crate::model::Sheet>,
) -> anyhow::Result<()> {
    let owns_stage = !crate::patch::stage_active_for(path);
    if owns_stage {
        crate::patch::begin_stage_for(path);
    }
    let res = sync_inner(path, sheet_name, tables, formula_names, sheet);
    if owns_stage {
        match res {
            Ok(()) => {
                crate::patch::commit_stage(path)?;
                return Ok(());
            }
            Err(e) => {
                crate::patch::clear_stage();
                return Err(e);
            }
        }
    }
    res
}

/// Drops the content-type entries of removed parts. `None` if the XML does not parse.
fn without_overrides(xml: &str, removed: &[String]) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let mut out = xml.to_string();
    let ranges: Vec<_> = doc
        .root_element()
        .children()
        .filter(|n| {
            n.tag_name().name() == "Override"
                && n.attribute("PartName")
                    .is_some_and(|p| removed.iter().any(|r| r == p.trim_start_matches('/')))
        })
        .map(|n| n.range())
        .collect();
    for range in ranges.into_iter().rev() {
        out.replace_range(range, "");
    }
    Some(out)
}

fn table_targets_from_text(part: &str, rels_xml: &str) -> Vec<String> {
    let mut old_parts: Vec<String> = Vec::new();
    for chunk in rels_xml.split("<Relationship").skip(1) {
        let end = chunk.find("/>").map(|i| i + 2).unwrap_or(chunk.len());
        let tag = &chunk[..end];
        if tag.contains("relationships/table") {
            if let Some(t) = attr_of(tag, "Target") {
                let p = if let Some(rest) = t.strip_prefix("../") {
                    // 相对 xl/worksheets/ 的上级是 xl/
                    let dir = part.rsplit_once('/').map(|x| x.0).unwrap_or("");
                    let parent = dir.rsplit_once('/').map(|x| x.0).unwrap_or("");
                    format!("{parent}/{rest}")
                } else if let Some(rest) = t.strip_prefix('/') {
                    rest.to_string()
                } else {
                    t
                };
                old_parts.push(p);
            }
        }
    }
    old_parts
}

fn sync_inner(
    path: &Path,
    sheet_name: &str,
    tables: &[Table],
    formula_names: &crate::FormulaNames,
    sheet: Option<&crate::model::Sheet>,
) -> anyhow::Result<()> {
    let targets = crate::patch::sheet_targets(path)?;
    let Some(part) = targets.get(sheet_name).cloned() else {
        return Ok(());
    };
    let rels_path = part.replace("worksheets/", "worksheets/_rels/") + ".rels";

    let rels_xml = crate::patch::stage_read_part(path, &rels_path)
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default();
    // 关系部件可以带命名空间前缀（`<r:Relationship>`），按 XML 读；坏到解析不了的才按文本找。
    let old_parts = related_parts(&rels_path, &rels_xml)
        .unwrap_or_else(|_| table_targets_from_text(&part, &rels_xml));
    if old_parts.is_empty() && tables.is_empty() {
        return Ok(());
    }
    let old_tables = if tables.is_empty() { Vec::new() } else { carry::read_old(path, &old_parts) };
    // Fast in-place table update when the sheet already has the exact same number of table
    // parts: rewrite only the small `xl/tables/tableN.xml` entries without decompressing or
    // recompressing the (potentially 100MB+) worksheet XML or invalidating `trusted_parts`!
    if old_parts.len() == tables.len() && !tables.is_empty() {
        let mut in_place: Vec<(String, Vec<u8>)> = Vec::with_capacity(tables.len());
        let mut seen_ids: std::collections::HashSet<u32> = std::collections::HashSet::new();
        let mut all_valid = true;
        let replaced = carry::pair(tables, &old_tables);
        for ((old_part, t), old) in old_parts.iter().zip(tables.iter()).zip(replaced) {
            let Some(bytes) = crate::patch::stage_read_part(path, old_part) else {
                all_valid = false;
                break;
            };
            let Ok(old_xml) = std::str::from_utf8(&bytes) else {
                all_valid = false;
                break;
            };
            let Some(id) = extract_table_id(old_part, old_xml) else {
                all_valid = false;
                break;
            };
            if !seen_ids.insert(id) {
                all_valid = false;
                break;
            }
            in_place.push((
                old_part.clone(),
                carry::complete(table_xml_with_tables(t, id, formula_names), t, old, sheet, formula_names).into_bytes(),
            ));
        }
        if all_valid {
            crate::patch::append_entries(path, &in_place)?;
            return Ok(());
        }
    }
    let skip: std::collections::HashSet<String> = old_parts.iter().cloned().collect();
    let originals = old_parts;
    crate::patch::rewrite_zip_skip_where(path, &skip, |n| n == part || n == rels_path || n == "[Content_Types].xml", |name, buf| {
        if name == rels_path {
            if let Ok(xml) = String::from_utf8(buf.clone()) {
                return strip_table_relationships_xml(&xml).into_bytes();
            }
        }
        if name == "[Content_Types].xml" {
            if let Ok(xml) = String::from_utf8(buf.clone()) {
                if let Some(out) = without_overrides(&xml, &originals) {
                    return out.into_bytes();
                }
                let mut out = String::with_capacity(xml.len());
                let mut rest = xml.as_str();
                while let Some(i) = crate::patch::find_exact_open_tag(rest, "<Override") {
                    out.push_str(&rest[..i]);
                    let tail = &rest[i..];
                    let end = crate::patch::xml_element_end(tail, 0, "</Override>")
                        .unwrap_or(tail.len());
                    let tag = &tail[..end];
                    let drop = originals.iter().any(|p| tag.contains(&format!("\"/{p}\"")));
                    if !drop {
                        out.push_str(tag);
                    }
                    rest = &tail[end..];
                }
                out.push_str(rest);
                return out.into_bytes();
            }
        }
        if name == part {
            if let Ok(xml) = String::from_utf8(buf.clone()) {
                let pfx = sheet_root_prefix(&xml);
                let sd_close = format!("</{pfx}sheetData>");
                let sd_empty = format!("<{pfx}sheetData/>");
                let tail_off = xml
                    .rfind(&sd_close)
                    .map(|p| p + sd_close.len())
                    .or_else(|| xml.rfind(&sd_empty).map(|p| p + sd_empty.len()))
                    .unwrap_or(0);
                let tp_open = format!("<{pfx}tableParts");
                let tp_close = format!("</{pfx}tableParts>");
                let found = xml[tail_off..]
                    .find(&tp_open)
                    .map(|rel| (rel, tp_close.as_str()))
                    .or_else(|| {
                        if !pfx.is_empty() {
                            xml[tail_off..]
                                .find("<tableParts")
                                .map(|rel| (rel, "</tableParts>"))
                        } else {
                            None
                        }
                    });
                if let Some((rel, close_tag)) = found {
                    let i = tail_off + rel;
                    let tail = &xml[i..];
                    let first_gt = tail.find('>').unwrap_or(tail.len() - 1);
                    let self_closing = tail[..first_gt].trim_end().ends_with('/');
                    let end = if self_closing {
                        first_gt + 1
                    } else {
                        tail.find(close_tag)
                            .map(|c| c + close_tag.len())
                            .unwrap_or(first_gt + 1)
                    };
                    let mut out = String::with_capacity(xml.len());
                    out.push_str(&xml[..i]);
                    out.push_str(&xml[i + end..]);
                    return out.into_bytes();
                }
            }
        }
        buf
    })?;
    if !tables.is_empty() {
        attach_replacing(path, sheet_name, tables, formula_names, sheet, &old_tables)?;
    }
    Ok(())
}

#[cfg(test)]
mod sync_tests {
    use super::*;
    use crate::model::{Cell, Value};

    fn zip_has(path: &Path, prefix: &str) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(file) = std::fs::File::open(path) {
            if let Ok(mut zip) = zip::ZipArchive::new(file) {
                for i in 0..zip.len() {
                    if let Ok(e) = zip.by_index(i) {
                        if e.name().starts_with(prefix) {
                            out.push(e.name().to_string());
                        }
                    }
                }
            }
        }
        out
    }

    fn zip_text(path: &Path, name: &str) -> String {
        let mut s = String::new();
        if let Ok(file) = std::fs::File::open(path) {
            if let Ok(mut zip) = zip::ZipArchive::new(file) {
                if let Ok(mut f) = zip.by_name(name) {
                    use std::io::Read;
                    let _ = f.read_to_string(&mut s);
                }
            }
        }
        s
    }

    #[test]
    fn sync_removes_and_reattaches_table_parts() {
        let dir = std::env::temp_dir().join("sheets_native_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("table_sync_{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("产品".into()), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::Text("数量".into()), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::Text("笔".into()), formula: None });
        wb.sheets[0].set(1, 1, Cell { value: Value::Number(3.0), formula: None });
        crate::xlsx::save(&path, &wb).unwrap();

        let t = Table {
            name: "表1".into(),
            display: "表1".into(),
            range: (0, 0, 1, 1),
            columns: vec!["产品".into(), "数量".into()],
            column_ids: Vec::new(),
            header_row: true,
            totals_row: false,
            ..Default::default()
        };
        attach(&path, &wb.sheets[0].name, std::slice::from_ref(&t)).unwrap();
        assert!(!zip_has(&path, "xl/tables/table").is_empty(), "attach 后应有 table 部件");
        let sheet = &wb.sheets[0].name;
        let targets = crate::patch::sheet_targets(&path).unwrap();
        let part = targets.get(sheet).unwrap().clone();
        assert!(zip_text(&path, &part).contains("<tableParts"), "应有 tableParts");

        sync(&path, sheet, &[]).unwrap();
        assert!(zip_has(&path, "xl/tables/table").is_empty(), "转换后 table 部件应删除");
        assert!(!zip_text(&path, &part).contains("<tableParts"), "转换后不应有 tableParts");
        let rels = part.replace("worksheets/", "worksheets/_rels/") + ".rels";
        assert!(!zip_text(&path, &rels).contains("relationships/table"), "rels 里不应再有 table");
        assert!(!zip_text(&path, "[Content_Types].xml").contains("/xl/tables/"), "CT 里不应再有 table");

        // 再挂回去也要能用
        attach(&path, sheet, std::slice::from_ref(&t)).unwrap();
        assert!(!zip_has(&path, "xl/tables/table").is_empty());
        let back = crate::xlsx::load(&path).unwrap();
        assert_eq!(back.sheets[0].tables.len(), 1, "重新 attach 后能读回表格");
        assert_eq!(back.sheets[0].value(1, 1), Value::Number(3.0), "内容不能丢");
    }

    #[test]
    fn h3_table_xml_encodes_xstring_control_chars_and_roundtrips() {
        let mut t = Table {
            name: "表\x0B\x0C_x000B_1".into(),
            display: "表\x0B\x0C_x000B_1".into(),
            range: (0, 0, 2, 1),
            columns: vec!["品\x00名\x0B\r\u{FFFE}".into(), "金额_x000C_\x0C".into()],
            header_row: true,
            ..Default::default()
        };
        t.calculated_columns
            .insert("金额_x000C_\x0C".into(), "=[@[品名]]\x0B*2".into());
        let xml = table_xml_with_tables(&t, 1, &crate::FormulaNames::default());
        roxmltree::Document::parse(&xml).expect("table XML must be valid XML 1.0");
        assert!(xml.contains("_x000B_"), "{xml}");
        assert!(xml.contains("_x000C_"), "{xml}");
        assert!(xml.contains("_x000D_"), "{xml}");
        assert!(xml.contains("_x005F_x000B_"), "{xml}");
        assert!(!xml.contains('\x00') && !xml.contains('\x0B') && !xml.contains('\x0C'));
        assert!(!xml.contains('\u{FFFE}'));

        let parsed = parse_table_xml(&xml).expect("sanitized table XML must parse");
        assert_eq!(parsed.name, t.name);
        assert_eq!(parsed.display, t.display);
        assert_eq!(parsed.columns, t.columns);
    }

    #[test]
    fn h7_attach_skips_nested_cfrule_extlst_and_sync_strips_prefixed_rels() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h7_table.xlsx");
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(0, 0, Cell { value: Value::Text("产品".into()), formula: None });
        wb.sheets[0].set(0, 1, Cell { value: Value::Text("数量".into()), formula: None });
        wb.sheets[0].set(1, 0, Cell { value: Value::Text("笔".into()), formula: None });
        wb.sheets[0].set(1, 1, Cell { value: Value::Number(3.0), formula: None });
        crate::xlsx::save_atomic(&path, &wb).unwrap();

        let sheet = wb.sheets[0].name.clone();
        let part = crate::patch::sheet_targets(&path).unwrap()[&sheet].clone();
        let rels_path = part.replace("worksheets/", "worksheets/_rels/") + ".rels";

        // Inject a dataBar `<cfRule><extLst>...</extLst></cfRule>` AND a root `<extLst>` into the sheet.
        let orig_ws = zip_text(&path, &part);
        let cf_and_ext = concat!(
            r#"<conditionalFormatting sqref="B2:B2"><cfRule type="dataBar" priority="1">"#,
            r#"<dataBar><cfvo type="min"/><cfvo type="max"/><color rgb="FF638EC6"/></dataBar>"#,
            r#"<extLst><ext uri="{B025F937-C7B1-47D3-B67F-A62EFF666E3E}" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"><x14:id>{11111111-2222-3333-4444-555555555555}</x14:id></ext></extLst>"#,
            r#"</cfRule></conditionalFormatting><extLst><ext uri="{ROOT-EXT}"/></extLst>"#,
        );
        let ws_with_cf = orig_ws.replacen("</worksheet>", &format!("{cf_and_ext}</worksheet>"), 1);
        crate::fixups::write_parts(&path, &[(part.clone(), ws_with_cf.into_bytes())]).unwrap();

        let t1 = Table {
            name: "TableCF".into(),
            display: "TableCF".into(),
            range: (0, 0, 1, 1),
            columns: vec!["产品".into(), "数量".into()],
            header_row: true,
            ..Default::default()
        };
        attach(&path, &sheet, std::slice::from_ref(&t1)).unwrap();

        let ws_after = zip_text(&path, &part);
        let doc = roxmltree::Document::parse(&ws_after).expect("sheet XML after attach must be valid");
        let root_children: Vec<&str> = doc
            .root_element()
            .children()
            .filter(|n| n.is_element())
            .map(|n| n.tag_name().name())
            .collect();
        let tp_idx = root_children
            .iter()
            .position(|&n| n == "tableParts")
            .expect("tableParts must be a direct child of <worksheet>");
        let ext_idx = root_children
            .iter()
            .position(|&n| n == "extLst")
            .expect("root extLst must remain");
        assert!(tp_idx < ext_idx, "tableParts must precede root extLst: {root_children:?}");
        let cf_node = doc
            .root_element()
            .children()
            .find(|n| n.has_tag_name("conditionalFormatting"))
            .unwrap();
        assert!(
            !cf_node.descendants().any(|n| n.tag_name().name() == "tableParts"),
            "tableParts must NOT be spliced inside <cfRule><extLst>: {ws_after}"
        );

        // Rewrite sheet rels to use namespace prefix `<r:Relationships>/<r:Relationship>` and sync to a new table.
        let orig_rels = zip_text(&path, &rels_path);
        let prefixed_rels = orig_rels
            .replace(
                "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">",
                "<r:Relationships xmlns:r=\"http://schemas.openxmlformats.org/package/2006/relationships\">",
            )
            .replace("<Relationship ", "<r:Relationship ")
            .replace("</Relationships>", "</r:Relationships>");
        crate::fixups::write_parts(&path, &[(rels_path.clone(), prefixed_rels.into_bytes())]).unwrap();

        let t2 = Table {
            name: "TableOne".into(),
            display: "TableOne".into(),
            range: (0, 0, 1, 1),
            columns: vec!["产品".into(), "数量".into()],
            header_row: true,
            ..Default::default()
        };
        let t3 = Table {
            name: "TableTwo".into(),
            display: "TableTwo".into(),
            range: (3, 0, 4, 1),
            columns: vec!["A".into(), "B".into()],
            header_row: true,
            ..Default::default()
        };
        sync(&path, &sheet, &[t2, t3]).unwrap();

        let rels_after = zip_text(&path, &rels_path);
        let rels_doc = roxmltree::Document::parse(&rels_after).expect("prefixed rels must parse");
        let table_rels: Vec<_> = rels_doc
            .descendants()
            .filter(|n| {
                n.is_element()
                    && n.tag_name().name() == "Relationship"
                    && n.attribute("Type").is_some_and(|t| t.ends_with("/table"))
            })
            .collect();
        assert_eq!(table_rels.len(), 2, "old prefixed table rel must be stripped and replaced: {rels_after}");
        let loaded = load(&path);
        assert_eq!(loaded[&sheet].len(), 2);
        assert_eq!(loaded[&sheet][0].name, "TableOne");
        assert_eq!(loaded[&sheet][1].name, "TableTwo");
    }
}


// ---- QA-01：表格 displayName 不能是单元格引用 ----

#[test]
fn table_display_name_looking_like_a_cell_reference_gets_underscore() {
    let t = crate::table::Table {
        name: "T1".into(),
        display: "T1".into(),
        range: (0, 0, 4, 1),
        columns: vec!["名称".into(), "金额".into()],
        column_ids: Vec::new(),
        header_row: true,
        totals_row: false,
        ..Default::default()
    };
    let xml = crate::table::table_xml(&t, 1);
    assert!(
        xml.contains("name=\"T1\" displayName=\"T1_\""),
        "T1 是单元格引用，displayName 必须退化：{xml}"
    );
    assert!(xml.contains("ref=\"A1:B5\""), "{xml}");
}

#[test]
fn table_display_name_that_is_not_a_cell_reference_is_kept() {
    let t = crate::table::Table {
        name: "Sales".into(),
        display: "Sales".into(),
        range: (0, 0, 4, 1),
        columns: vec!["名称".into(), "金额".into()],
        column_ids: Vec::new(),
        header_row: true,
        totals_row: false,
        ..Default::default()
    };
    let xml = crate::table::table_xml(&t, 1);
    assert!(xml.contains("displayName=\"Sales\""), "{xml}");
}

#[test]
fn wave5_rename_table_column_keeps_numeric_slabs_unpromoted_and_rewrites_structured_refs() {
    let mut wb = crate::model::Workbook::new_blank();
    wb.sheets[0].name = "订单".into();
    wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::Text("单价".into()), formula: None });
    wb.sheets[0].set(0, 1, crate::model::Cell { value: crate::model::Value::Text("含税".into()), formula: None });
    for r in 1..=20u32 {
        wb.sheets[0].set(r, 0, crate::model::Cell { value: crate::model::Value::Number((r * 10) as f64), formula: None });
        wb.sheets[0].set(
            r,
            1,
            crate::model::Cell {
                value: crate::model::Value::Number(0.0),
                formula: Some("=[@单价]*1.13".into()),
            },
        );
    }
    wb.sheets[0].tables.push(crate::table::Table {
        name: "Orders".into(),
        display: "Orders".into(),
        range: (0, 0, 20, 1),
        columns: vec!["单价".into(), "含税".into()],
        column_ids: vec![1, 2],
        header_row: true,
        totals_row: false,
        ..Default::default()
    });
    let mut summary = crate::model::Sheet::new("汇总");
    summary.set(
        0,
        0,
        crate::model::Cell {
            value: crate::model::Value::Number(0.0),
            formula: Some("=SUM(Orders[单价])".into()),
        },
    );
    wb.sheets.push(summary);

    assert!(rename_table_column(&mut wb, "Orders", "单价", "净价"));
    assert_eq!(wb.sheets[0].formula_of(1, 1), Some("=[@净价]*1.13"));
    assert_eq!(wb.sheets[1].formula_of(0, 0), Some("=SUM(Orders[净价])"));
    // Column 0 on page 0 only changed its row-0 text header; rows 1..=20 + header remain Values (not Mixed!)
    assert!(!wb.sheets[0].cells().page(0).unwrap().cols.get(0).unwrap().is_mixed());
}

#[test]
fn attach_tables_cjk_straddling_byte_2048_does_not_panic_and_checks_root_ns() {
    let dir = std::env::temp_dir().join("sheets_native_test");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("table_utf8_2048_{}.xlsx", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut wb = crate::model::Workbook::new_blank();
    wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::Text("列A".into()), formula: None });
    wb.sheets[0].set(1, 0, crate::model::Cell { value: crate::model::Value::Number(42.0), formula: None });
    crate::xlsx::save(&path, &wb).unwrap();

    // Rewrite sheet1.xml so multi-byte CJK text straddles byte offset 2048 AND
    // `<worksheet>` itself does NOT declare `xmlns:r=` (while a nested element does).
    let targets = crate::patch::sheet_targets(&path).unwrap();
    let part = targets.get(&wb.sheets[0].name).unwrap().clone();
    crate::patch::rewrite_zip_where(&path, |n| n == part, |_, _| {
        let mut xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData><row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>",
        );
        // Pad with ASCII so the next 3-byte CJK character straddles byte 2048 (bytes 2047..2050).
        while xml.len() < 2047 {
            xml.push('x');
        }
        xml.push_str("中文表格边界测试</t></is></c></row></sheetData></worksheet>");
        assert!(!xml.is_char_boundary(2048), "fixture must straddle byte 2048 mid-UTF-8 char");
        xml.into_bytes()
    })
    .unwrap();

    let t = Table {
        name: "表2048".into(),
        display: "表2048".into(),
        range: (0, 0, 1, 0),
        columns: vec!["列A".into()],
        column_ids: Vec::new(),
        header_row: true,
        totals_row: false,
        ..Default::default()
    };
    attach(&path, &wb.sheets[0].name, std::slice::from_ref(&t)).unwrap();

    let file = std::fs::File::open(&path).unwrap();
    let mut zip = zip::ZipArchive::new(file).unwrap();
    let mut sheet_xml = String::new();
    std::io::Read::read_to_string(&mut zip.by_name(&part).unwrap(), &mut sheet_xml).unwrap();
    assert!(
        sheet_xml.contains("<tableParts count=\"1\"><tablePart xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" r:id=\"rIdTable1\"/></tableParts>"),
        "missing root xmlns:r must emit xmlns:r on tablePart without panicking: {sheet_xml}"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn ocr_h10_rename_and_convert_bare_refs_special_chars_and_all_metadata() {
    use crate::cf::{CfBlock, CfKind, CfRule};
    use crate::charts::{Chart, Series};
    use crate::dv::{DataValidation, DvKind};
    use crate::model::{Cell, Sheet, Value, Workbook};

    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Sales".into();
    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, Cell { value: Value::text("Item"), formula: None });
        sh.set(0, 1, Cell { value: Value::text("Amount"), formula: None });
        sh.set(0, 2, Cell { value: Value::text("Double"), formula: None });
        sh.set(1, 0, Cell { value: Value::text("A"), formula: None });
        sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
        sh.set(1, 2, Cell { value: Value::Empty, formula: Some("=[@Amount]*2".into()) });
        sh.set(2, 0, Cell { value: Value::text("B"), formula: None });
        sh.set(2, 1, Cell { value: Value::Number(25.0), formula: None });
        sh.set(2, 2, Cell { value: Value::Empty, formula: Some("=[@Amount]*2".into()) });
        sh.set(3, 0, Cell { value: Value::text("Total"), formula: None });
        sh.set(3, 1, Cell { value: Value::Empty, formula: Some("=SUBTOTAL(109,[Amount])".into()) });
        sh.set(3, 2, Cell { value: Value::Empty, formula: Some("=SUM([Amount])+SUM(Other[Amount])".into()) });
        let mut calc_cols = std::collections::BTreeMap::new();
        calc_cols.insert("Double".into(), "[@Amount]*2".into());
        sh.tables.push(Table {
            name: "Table1".into(),
            display: "Table1".into(),
            range: (0, 0, 3, 2),
            columns: vec!["Item".into(), "Amount".into(), "Double".into()],
            column_ids: vec![1, 2, 3],
            header_row: true,
            totals_row: true,
            calculated_columns: calc_cols,
            ..Default::default()
        });
        // Second table referencing Table1[Amount] in calculated_columns.
        let mut other_calc = std::collections::BTreeMap::new();
        other_calc.insert("Share".into(), "SUM(Table1[Amount])".into());
        sh.tables.push(Table {
            name: "Other".into(),
            display: "Other".into(),
            range: (0, 5, 2, 6),
            columns: vec!["Amount".into(), "Share".into()],
            column_ids: vec![1, 2],
            header_row: true,
            totals_row: false,
            calculated_columns: other_calc,
            ..Default::default()
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(1, 1, 2, 1)],
            rules: vec![CfRule {
                kind: CfKind::Expr { formula: "=[@Amount]>15".into(), dxf: 0 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        sh.dv.push(DataValidation {
            ranges: vec![(5, 0, 5, 0)],
            kind: DvKind::Custom,
            f1: "=SUM(Table1[Amount])>0".into(),
            ..Default::default()
        });
        sh.dv.push(DataValidation {
            ranges: vec![(6, 0, 6, 0)],
            kind: DvKind::List,
            f1: "\"Amount,Qty\"".into(),
            ..Default::default()
        });
        sh.charts.push(Chart {
            source_range: "Table1[Amount]".into(),
            series: vec![Series {
                val_ref: "Table1[Amount]".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
    }
    wb.names.push(("TotalAmt".into(), None, "=SUM(Table1[Amount])".into()));
    let mut s2 = Sheet::new("Dash");
    s2.set(0, 0, Cell { value: Value::Empty, formula: Some("=SUM(Table1[Amount])+[1]Sheet1!A1".into()) });
    wb.sheets.push(s2);

    // Rename "Amount" -> "Unit Price" (whitespace) -> then "A,B" (comma) -> then "Price [USD]" (brackets).
    for (old, new, expected_row, expected_sub, expected_named) in [
        ("Amount", "Unit Price", "=[@[Unit Price]]*2", "=SUBTOTAL(109,[Unit Price])", "=SUM(Table1[Unit Price])"),
        ("Unit Price", "A,B", "=[@[A,B]]*2", "=SUBTOTAL(109,[[A,B]])", "=SUM(Table1[[A,B]])"),
        ("A,B", "Price [USD]", "=[@[Price '[USD']]]*2", "=SUBTOTAL(109,[[Price '[USD']]])", "=SUM(Table1[[Price '[USD']]])"),
    ] {
        assert!(rename_table_column(&mut wb, "Table1", old, new), "rename {old} -> {new}");
        assert_eq!(wb.sheets[0].formula_of(1, 2), Some(expected_row));
        assert_eq!(wb.sheets[0].formula_of(3, 1), Some(expected_sub));
        assert!(wb.sheets[0].formula_of(3, 2).unwrap().contains("Other[Amount]"), "must not rename Other[Amount]");
        assert_eq!(wb.names[0].2, expected_named);
        assert_eq!(wb.sheets[0].tables[1].calculated_columns["Share"], expected_named.trim_start_matches('='));
        assert_eq!(wb.sheets[0].dv[0].f1, format!("{expected_named}>0"));
        assert_eq!(wb.sheets[0].dv[1].f1, "\"Amount,Qty\"", "inline DV literal must stay untouched");
        assert!(wb.sheets[1].formula_of(0, 0).unwrap().ends_with("+[1]Sheet1!A1"));

        // Verify Calc evaluates renamed structured refs cleanly without #REF!.
        crate::formula::recalc_all(&mut wb);
        assert_eq!(wb.sheets[0].value(1, 2), Value::Number(20.0));
        assert_eq!(wb.sheets[0].value(3, 1), Value::Number(35.0));
    }

    // Convert Table1 to range: updates cells, names, CF, DV, charts, and Other's calculated_columns!
    assert!(convert_table_to_range(&mut wb, "Table1"));
    assert_eq!(wb.sheets[0].tables.len(), 1);
    assert_eq!(wb.sheets[0].tables[0].name, "Other");
    assert_eq!(wb.sheets[0].formula_of(1, 2), Some("=B2*2"));
    assert_eq!(wb.sheets[0].formula_of(3, 1), Some("=SUBTOTAL(109,B2:B3)"));
    assert_eq!(wb.names[0].2, "=SUM('Sales'!B2:B3)");
    assert_eq!(wb.sheets[0].tables[0].calculated_columns["Share"], "SUM(B2:B3)");
    assert_eq!(wb.sheets[0].cf.blocks[0].rules[0].kind, CfKind::Expr { formula: "=B2>15".into(), dxf: 0 });
    assert_eq!(wb.sheets[0].dv[0].f1, "=SUM(B2:B3)>0");
    assert_eq!(wb.sheets[0].dv[1].f1, "\"Amount,Qty\"");
    assert_eq!(wb.sheets[0].charts[0].source_range, "'Sales'!B2:B3");
    assert_eq!(wb.sheets[0].charts[0].series[0].val_ref, "'Sales'!B2:B3");
}

#[test]
fn m2a_attach_separates_part_number_from_existing_table_ids() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m2a_table_ids.xlsx");
    let mut wb = crate::model::Workbook::new_blank();
    wb.sheets[0].name = "S1".into();
    wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::text("ColA"), formula: None });
    wb.sheets[0].set(1, 0, crate::model::Cell { value: crate::model::Value::Number(1.0), formula: None });
    let mut s2 = crate::model::Sheet::new("S2");
    s2.set(0, 0, crate::model::Cell { value: crate::model::Value::text("ColB"), formula: None });
    s2.set(1, 0, crate::model::Cell { value: crate::model::Value::Number(2.0), formula: None });
    wb.sheets.push(s2);
    crate::xlsx::save_atomic(&path, &wb).unwrap();

    let t1 = Table {
        name: "TableA".into(),
        display: "TableA".into(),
        range: (0, 0, 1, 0),
        columns: vec!["ColA".into()],
        header_row: true,
        ..Default::default()
    };
    attach(&path, "S1", std::slice::from_ref(&t1)).unwrap();

    // Rewrite xl/tables/table1.xml so its part number is 1 while its workbook-unique `@id` is 7.
    let raw_t1 = String::from_utf8(crate::xlsx::read_part(&path, "xl/tables/table1.xml").unwrap()).unwrap();
    let bumped_t1 = raw_t1.replacen("id=\"1\"", "id=\"7\"", 1);
    crate::fixups::write_parts(&path, &[("xl/tables/table1.xml".into(), bumped_t1.into_bytes())]).unwrap();

    let t2 = Table {
        name: "TableB".into(),
        display: "TableB".into(),
        range: (0, 0, 1, 0),
        columns: vec!["ColB".into()],
        header_row: true,
        ..Default::default()
    };
    attach(&path, "S2", std::slice::from_ref(&t2)).unwrap();

    // Part number must be table2.xml while `@id` must be 8 (max(7, 2 - 1) + 1 = 8).
    let t2_xml = String::from_utf8(
        crate::xlsx::read_part(&path, "xl/tables/table2.xml")
            .expect("table2.xml must be allocated by part number"),
    )
    .unwrap();
    assert!(
        t2_xml.contains(r#" id="8" "#),
        "new table/@id must exceed existing table1.xml @id=7: {t2_xml}"
    );
    let ct = String::from_utf8(crate::xlsx::read_part(&path, "[Content_Types].xml").unwrap()).unwrap();
    assert!(ct.contains("/xl/tables/table2.xml"), "{ct}");
    let (reopened, diag) = crate::xlsx::load_diag(&path).unwrap();
    assert!(diag.is_complete(), "{:?}", diag.problems);
    assert_eq!(reopened.sheets[0].tables.len(), 1);
    assert_eq!(reopened.sheets[1].tables.len(), 1);
    assert_eq!(reopened.sheets[1].tables[0].name, "TableB");
}

#[test]
fn m2b_attach_expands_self_closing_rels_and_avoids_rid_collision() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m2b_rels.xlsx");
    let mut wb = crate::model::Workbook::new_blank();
    wb.sheets[0].name = "SelfClose".into();
    wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::text("H1"), formula: None });
    wb.sheets[0].set(1, 0, crate::model::Cell { value: crate::model::Value::Number(10.0), formula: None });
    let mut s2 = crate::model::Sheet::new("RidCollide");
    s2.set(0, 0, crate::model::Cell { value: crate::model::Value::text("H2"), formula: None });
    s2.set(1, 0, crate::model::Cell { value: crate::model::Value::Number(20.0), formula: None });
    wb.sheets.push(s2);
    crate::xlsx::save_atomic(&path, &wb).unwrap();

    let targets = crate::patch::sheet_targets(&path).unwrap();
    let p1 = targets["SelfClose"].clone();
    let p2 = targets["RidCollide"].clone();
    let r1 = p1.replace("worksheets/", "worksheets/_rels/") + ".rels";
    let r2 = p2.replace("worksheets/", "worksheets/_rels/") + ".rels";

    // Sheet1: self-closing <Relationships .../>
    // Sheet2: existing hyperlink relationships occupying Id="rIdTable2" and Id="rIdTable3"
    crate::fixups::write_parts(
        &path,
        &[
            (
                r1.clone(),
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"/>"#.to_vec(),
            ),
            (
                r2.clone(),
                br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rIdTable2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com/1" TargetMode="External"/><Relationship Id="rIdTable3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="https://example.com/2" TargetMode="External"/></Relationships>"#.to_vec(),
            ),
        ],
    )
    .unwrap();

    let t1 = Table {
        name: "TableOne".into(),
        display: "TableOne".into(),
        range: (0, 0, 1, 0),
        columns: vec!["H1".into()],
        header_row: true,
        ..Default::default()
    };
    let t2 = Table {
        name: "TableTwo".into(),
        display: "TableTwo".into(),
        range: (0, 0, 1, 0),
        columns: vec!["H2".into()],
        header_row: true,
        ..Default::default()
    };
    attach(&path, "SelfClose", std::slice::from_ref(&t1)).unwrap();
    attach(&path, "RidCollide", std::slice::from_ref(&t2)).unwrap();

    let rels1 = String::from_utf8(crate::xlsx::read_part(&path, &r1).unwrap()).unwrap();
    let doc1 = roxmltree::Document::parse(&rels1).unwrap();
    assert!(
        doc1.descendants().any(|n| n.has_tag_name("Relationship")
            && n.attribute("Type").is_some_and(|t| t.ends_with("/table"))),
        "self-closing rels must expand to hold table relationship: {rels1}"
    );

    let rels2 = String::from_utf8(crate::xlsx::read_part(&path, &r2).unwrap()).unwrap();
    let doc2 = roxmltree::Document::parse(&rels2).unwrap();
    let mut ids2 = std::collections::HashSet::new();
    let mut table_rid = None;
    for n in doc2.descendants().filter(|n| n.has_tag_name("Relationship")) {
        let id = n.attribute("Id").unwrap().to_owned();
        assert!(ids2.insert(id.clone()), "duplicate rId {id} in {rels2}");
        if n.attribute("Type").is_some_and(|t| t.ends_with("/table")) {
            table_rid = Some(id);
        }
    }
    let table_rid = table_rid.expect("Sheet2 must have a table relationship");
    assert_ne!(table_rid, "rIdTable2");
    assert_ne!(table_rid, "rIdTable3");
    let sheet2_xml = String::from_utf8(crate::xlsx::read_part(&path, &p2).unwrap()).unwrap();
    assert!(
        sheet2_xml.contains(&format!(r#"r:id="{table_rid}""#)),
        "worksheet tablePart must match collision-free {table_rid}: {sheet2_xml}"
    );

    let (reopened, diag) = crate::xlsx::load_diag(&path).unwrap();
    assert!(diag.is_complete(), "{:?}", diag.problems);
    assert_eq!(reopened.sheets[0].tables.len(), 1);
    assert_eq!(reopened.sheets[0].tables[0].name, "TableOne");
    assert_eq!(reopened.sheets[1].tables.len(), 1);
    assert_eq!(reopened.sheets[1].tables[0].name, "TableTwo");
}

#[test]
fn h8_convert_table_to_range_clears_pivot_source_name_and_rebuilds_xml() {
    use crate::pivot::Agg;
    use crate::pivot_engine::PivotTableModel;
    use crate::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};

    let dir = tempfile::tempdir().unwrap();
    let p1 = dir.path().join("h8_with_table.xlsx");
    let p2 = dir.path().join("h8_after_convert.xlsx");

    let mut wb = crate::model::Workbook::new_blank();
    wb.sheets[0].name = "Sales".into();
    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, crate::model::Cell { value: crate::model::Value::text("Dept"), formula: None });
        sh.set(0, 1, crate::model::Cell { value: crate::model::Value::text("Amount"), formula: None });
        sh.set(1, 0, crate::model::Cell { value: crate::model::Value::text("A"), formula: None });
        sh.set(1, 1, crate::model::Cell { value: crate::model::Value::Number(10.0), formula: None });
        sh.set(2, 0, crate::model::Cell { value: crate::model::Value::text("B"), formula: None });
        sh.set(2, 1, crate::model::Cell { value: crate::model::Value::Number(20.0), formula: None });
        sh.tables.push(Table {
            name: "Table1".into(),
            display: "Table1".into(),
            range: (0, 0, 2, 1),
            columns: vec!["Dept".into(), "Amount".into()],
            header_row: true,
            ..Default::default()
        });
        sh.tables_dirty = true;
    }
    let src_id = wb.sheets[0].identity;
    wb.sheets.push(crate::model::Sheet::new("PivotSheet"));
    let spec = PivotSpec2 {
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
    };
    let mut pv = PivotTableModel::new("Pivot1".into(), "Sales".into(), Some(src_id), 1, (0, 0), spec);
    pv.source_name = Some("table1".into());
    wb.pivots.push(pv);
    crate::xlsx::save_atomic(&p1, &wb).unwrap();

    // Verify initial saved cache uses name="table1" (or Table1).
    let cache1 = String::from_utf8(
        crate::xlsx::read_part(&p1, "xl/pivotCache/pivotCacheDefinition1.xml").unwrap(),
    )
    .unwrap();
    assert!(cache1.contains(r#"name="table1""#) || cache1.contains(r#"name="Table1""#), "{cache1}");

    // Reload, convert Table1 to range, and save again.
    let mut loaded = crate::xlsx::load(&p1).unwrap();
    assert_eq!(loaded.pivots.len(), 1);
    assert!(loaded.pivots[0].source_name.is_some());
    assert!(!loaded.pivots[0].modified);
    assert!(convert_table_to_range(&mut loaded, "Table1"));
    assert_eq!(loaded.pivots[0].source_name, None);
    assert!(loaded.pivots[0].modified);

    crate::xlsx::save_atomic(&p2, &loaded).unwrap();
    let mut cache_xmls = Vec::new();
    {
        let mut z = zip::ZipArchive::new(std::fs::File::open(&p2).unwrap()).unwrap();
        for i in 0..z.len() {
            let name = z.name_for_index(i).unwrap().to_owned();
            if name.contains("pivotCacheDefinition") && name.ends_with(".xml") {
                let mut s = String::new();
                std::io::Read::read_to_string(&mut z.by_index(i).unwrap(), &mut s).unwrap();
                cache_xmls.push(s);
            }
        }
    }
    assert_eq!(cache_xmls.len(), 1);
    let cache2 = &cache_xmls[0];
    assert!(
        !cache2.contains(r#"name="Table1""#) && !cache2.contains(r#"name="table1""#),
        "converted table name must not dangle in pivotCacheDefinition: {cache2}"
    );
    assert!(
        cache2.contains(r#"ref="A1:B3""#) && cache2.contains(r#"sheet="Sales""#),
        "pivotCacheDefinition must fall back to worksheetSource ref + sheet: {cache2}"
    );
    let (reopened, diag) = crate::xlsx::load_diag(&p2).unwrap();
    assert!(diag.is_complete(), "{:?}", diag.problems);
    assert!(reopened.sheets[0].tables.is_empty());
    assert_eq!(reopened.pivots.len(), 1);
    assert_eq!(reopened.pivots[0].source_name, None);
}
