//! 从 `.xlsx` 包内解析既有的 `xl/pivotTables/pivotTable*.xml` 与 `xl/pivotCache/pivotCacheDefinition*.xml`，
//! 还原为 CELLAN 原生可交互、可编辑、可刷新、可下钻的 [`PivotTableModel`]。
//!
//! 兼容 Excel、WPS 以及 CELLAN 自身保存的数据透视表；解析容错，单个不支持的高级特性不会阻断打开。

use crate::model::Workbook;
use crate::pivot::Agg;
use crate::pivot_engine::{
    AxisFieldExt, FieldSortMode, PivotFilterButton, PivotFilterTarget,
    PivotRowKind, PivotStyleTheme, PivotTableModel, PivotTableOptions, ReportLayout, SubtotalPos, TopNFilter, TopNKind,
    ValueFieldExt,
};
use crate::pivot_multi::{AxisField, AxisSort, FilterField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use std::collections::HashMap;
use std::io::{Read, Seek};

fn attr(e: &BytesStart<'_>, name: &str) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.as_ref() == name)
        .map(|a| crate::xlsx::decode_xstring(&crate::model::xml_unescape(&a.value)).into_owned())
}

/// Cached values are decoded together with their type.
fn raw_attr(e: &BytesStart<'_>, name: &str) -> Option<String> {
    e.attributes().flatten().find(|a| a.key.as_ref() == name).map(|a| crate::model::xml_unescape(&a.value))
}

/// Attribute text with Excel's `_x000a_` escapes resolved.
fn text_attr(node: roxmltree::Node<'_, '_>, name: &str) -> Option<String> {
    node.attribute(name).map(|text| crate::xlsx::decode_xstring(text).into_owned())
}

fn rel_id_attr(e: &BytesStart<'_>) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.as_ref().ends_with(":id"))
        .map(|a| crate::model::xml_unescape(&a.value))
}

fn rels_path(part: &str) -> String {
    let (dir, file) = part.rsplit_once('/').unwrap_or(("", part));
    if dir.is_empty() {
        format!("_rels/{file}.rels")
    } else {
        format!("{dir}/_rels/{file}.rels")
    }
}

fn resolve_target(owner: &str, target: &str) -> String {
    let mut parts: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        owner
            .rsplit_once('/')
            .map(|(dir, _)| dir.split('/').filter(|s| !s.is_empty()).collect())
            .unwrap_or_default()
    };
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

fn read_zip_part<R: Read + Seek>(zip: &mut zip::ZipArchive<R>, name: &str) -> Option<Vec<u8>> {
    crate::fixups::read_zip_part_limited(zip, name, crate::fixups::open_part_cap(name))
}

fn parse_rels(xml: &[u8], owner: &str) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let mut reader = Reader::from_reader(xml);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e))
                if e.local_name().as_ref() == "Relationship" =>
            {
                if let (Some(id), Some(kind), Some(target)) =
                    (attr(&e, "Id"), attr(&e, "Type"), attr(&e, "Target"))
                {
                    if attr(&e, "TargetMode").as_deref() != Some("External") {
                        out.push((id, kind, resolve_target(owner, &target)));
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

fn parse_cell_a1(s: &str) -> Option<(u32, u32)> {
    let s = s.trim();
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut col: u32 = 0;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        let v = (bytes[i].to_ascii_uppercase() - b'A') as u32 + 1;
        col = col.checked_mul(26)?.checked_add(v)?;
        i += 1;
    }
    if col == 0 || i >= bytes.len() {
        return None;
    }
    let row: u32 = s[i..].parse().ok()?;
    if row == 0 || row > crate::sync::MAX_ROWS || col > crate::sync::MAX_COLS {
        return None;
    }
    Some((row - 1, col - 1))
}

pub fn parse_a1_range(raw: &str) -> Option<(u32, u32, u32, u32)> {
    let clean = raw.trim().replace('$', "");
    if let Some((a, b)) = clean.split_once(':') {
        let (r1, c1) = parse_cell_a1(a)?;
        let (r2, c2) = parse_cell_a1(b)?;
        Some((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
    } else {
        let (r, c) = parse_cell_a1(&clean)?;
        Some((r, c, r, c))
    }
}

/// Columns written without rows, such as `A:E`.
pub(crate) fn parse_whole_columns(raw: &str) -> Option<(u32, u32, u32, u32)> {
    let clean = raw.trim().replace('$', "");
    let (a, b) = clean.split_once(':')?;
    let ((_, c1), (_, c2)) = (parse_cell_a1(&format!("{a}1"))?, parse_cell_a1(&format!("{b}1"))?);
    Some((0, c1.min(c2), crate::sync::MAX_ROWS - 1, c1.max(c2)))
}

/// Resolve a structured table or a defined name referring to a single worksheet range.
pub fn named_pivot_source(
    wb: &Workbook,
    scope_sheet: Option<usize>,
    name: &str,
) -> Option<(usize, (u32, u32, u32, u32))> {
    for (si, sh) in wb.sheets.iter().enumerate() {
        if let Some(table) = sh.tables.iter().find(|t|
            t.name.eq_ignore_ascii_case(name) || t.display.eq_ignore_ascii_case(name))
        {
            let (r, c, end, last) = table.range;
            return Some((si, (r, c, end.checked_sub(u32::from(table.totals_row))?, last)));
        }
    }
    let (_, scope, definition) = wb.names.iter()
        .filter(|(n, local, _)| n.eq_ignore_ascii_case(name)
            && (local.is_none() || scope_sheet.is_none() || *local == scope_sheet))
        .min_by_key(|(_, local, _)| usize::from(*local != scope_sheet))?;
    let definition = definition.trim().trim_start_matches('=');
    let (si, range) = if let Some((sheet, range)) = definition.rsplit_once('!') {
        let sheet = sheet.strip_prefix('\'').and_then(|n| n.strip_suffix('\'')).unwrap_or(sheet)
            .replace("''", "'");
        (wb.sheets.iter().position(|s| s.name.eq_ignore_ascii_case(&sheet))?, range)
    } else {
        ((*scope).or(scope_sheet)?, definition)
    };
    Some((si, parse_a1_range(range)?))
}

#[derive(Clone)]
struct ParsedCache {
    source_sheet: String,
    source_name: Option<String>,
    whole_columns: bool,
    refresh_on_load: bool,
    save_data: bool,
    missing_items_limit: Option<u32>,
    source_rect: (u32, u32, u32, u32),
    /// 每个缓存字段的 (名称, sharedItems 字符串表, 可选公式)
    fields: Vec<(String, Vec<String>, Option<String>)>,
    groups: HashMap<usize, crate::pivot_groups::ParsedLevel>,
    /// Native calculated items: field, item name and formula in calculation order.
    calc_items: Vec<(usize, String, String)>,
}

fn parse_cache_def(xml: &[u8], wb: &Workbook) -> Option<ParsedCache> {
    let mut reader = Reader::from_reader(xml);
    let mut source_sheet = String::new();
    let mut source_name = None;
    let mut source_rect: Option<(u32, u32, u32, u32)> = None;
    let mut fields: Vec<(String, Vec<String>, Option<String>)> = Vec::new();
    let mut in_shared = false;
    let mut refresh_on_load = false;
    let mut save_data = true;
    let mut missing_items_limit: Option<u32> = None;
    let mut calc_items: Vec<(usize, String, String)> = Vec::new();
    let mut calc_formula: Option<String> = None;
    let mut calc_field: Option<usize> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e) | Event::Empty(e)) if calc_formula.is_some() && e.local_name().as_ref() == "reference" => {
                calc_field = attr(&e, "field").and_then(|f| f.parse().ok());
            }
            Ok(Event::Start(e) | Event::Empty(e)) if calc_field.is_some() && e.local_name().as_ref() == "x" => {
                let index = attr(&e, "v").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
                if let (Some(formula), Some(field)) = (calc_formula.take(), calc_field.take())
                    && let Some(key) = fields.get(field).and_then(|f| f.1.get(index))
                {
                    calc_items.push((field, crate::pivot::member_caption(key).into_owned(), formula));
                }
            }
            Ok(Event::Start(e)) if e.local_name().as_ref() == "calculatedItem" => {
                calc_formula = attr(&e, "formula");
                calc_field = None;
            }
            Ok(Event::Start(e) | Event::Empty(e)) if in_shared && matches!(e.local_name().as_ref(), "s" | "n" | "d" | "b" | "e" | "m") => {
                if let Some((_, items, _)) = fields.last_mut()
                    && let Some(key) = crate::pivot_parts2::cache_items::parse_member(
                        e.local_name().as_ref(), &raw_attr(&e, "v").unwrap_or_default(), wb.date_system)
                {
                    items.push(key);
                }
            }
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "pivotCacheDefinition" => {
                    refresh_on_load = matches!(attr(&e, "refreshOnLoad").as_deref(), Some("1" | "true"));
                    save_data = !matches!(attr(&e, "saveData").as_deref(), Some("0" | "false"));
                    missing_items_limit = attr(&e, "missingItemsLimit").and_then(|s| s.parse().ok());
                }
                "worksheetSource" => {
                    if e.attributes()
                        .flatten()
                        .any(|a| a.key.as_ref().ends_with(":id"))
                    {
                        return None;
                    }
                    source_name = attr(&e, "name");
                    if let Some(s) = attr(&e, "sheet") {
                        source_sheet = s;
                    }
                    if let Some(rf) = attr(&e, "ref") {
                        source_rect = parse_a1_range(&rf).or_else(|| parse_whole_columns(&rf));
                    }
                }
                "cacheField" => {
                    let name = attr(&e, "name").unwrap_or_default();
                    let formula = attr(&e, "formula");
                    fields.push((name, Vec::new(), formula));
                }
                "sharedItems" => {
                    in_shared = true;
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                "worksheetSource" => {
                    if e.attributes()
                        .flatten()
                        .any(|a| a.key.as_ref().ends_with(":id"))
                    {
                        return None;
                    }
                    source_name = attr(&e, "name");
                    if let Some(s) = attr(&e, "sheet") {
                        source_sheet = s;
                    }
                    if let Some(rf) = attr(&e, "ref") {
                        source_rect = parse_a1_range(&rf).or_else(|| parse_whole_columns(&rf));
                    }
                }
                "cacheField" => {
                    let name = attr(&e, "name").unwrap_or_default();
                    let formula = attr(&e, "formula");
                    fields.push((name, Vec::new(), formula));
                }
                _ => {}
            },
            Ok(Event::End(e)) => {
                if e.local_name().as_ref() == "sharedItems" {
                    in_shared = false;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    if source_rect.is_none()
        && let Some(name) = source_name.as_deref()
    {
        let scope = wb.sheets.iter().position(|s| s.name.eq_ignore_ascii_case(&source_sheet));
        let (si, rect) = named_pivot_source(wb, scope, name)?;
        source_sheet = wb.sheets[si].name.clone();
        source_rect = Some(rect);
    }
    let mut rect = source_rect?;
    if source_sheet.is_empty() {
        return None;
    }
    let whole_columns = rect.2 >= crate::sync::MAX_ROWS - 1;
    if whole_columns {
        rect = match wb.sheets.iter().find(|s| s.name == source_sheet) {
            Some(source) => crate::pivot_source::whole_column_source(source, rect, &[]),
            None => rect,
        };
    }
    // Older CELLAN caches stored worksheet dates as numeric shared items. Preserve a
    // historical selection of either representation if that serial was saved without a type.
    let date_styles = crate::pivot_field_filter::date::DateStyles::new(&wb.styles);
    if date_styles.has_dates() && let Some(source) = wb.sheets.iter().find(|s| s.name == source_sheet) {
        let data_r1 = rect.0.saturating_add(1);
        let data_r2 = rect.2;
        let has_date_row_style = source
            .row_styles
            .iter()
            .any(|(&r, &id)| r >= data_r1 && r <= data_r2 && date_styles.contains(id));
        let mut col_date_runs: HashMap<u32, Vec<(u32, u32)>> = HashMap::new();
        if !has_date_row_style {
            source.styles.visit_column_style_runs(|c, r1, r2, id| {
                if c >= rect.1
                    && c <= rect.3
                    && r2 >= data_r1
                    && r1 <= data_r2
                    && date_styles.contains(id)
                {
                    col_date_runs
                        .entry(c)
                        .or_default()
                        .push((r1.max(data_r1), r2.min(data_r2)));
                }
            });
        }
        for (i, (_, items, _)) in fields.iter_mut().enumerate() {
            if items.iter().any(|k| crate::pivot::member_date(k).is_some())
                || !items.iter().any(|k| crate::pivot::member_number(k).is_some()) { continue; }
            let col = rect.1 + i as u32;
            if col > rect.3 { break; }
            let col_has_axis_date = source
                .col_styles
                .get(&col)
                .is_some_and(|&id| date_styles.contains(id));
            let dates: std::collections::HashSet<u64> = if has_date_row_style || col_has_axis_date {
                source.iter_rect_views((data_r1, col, data_r2, col))
                    .filter_map(|(pos, cell)| match cell.value().as_ref() {
                        crate::Value::Number(n) if date_styles.contains(source.style_of(pos.row, col)) => Some(n.to_bits()),
                        _ => None,
                    }).collect()
            } else if let Some(runs) = col_date_runs.get(&col) {
                let mut set = std::collections::HashSet::new();
                for &(r1, r2) in runs {
                    for (pos, cell) in source.iter_rect_views((r1, col, r2, col)) {
                        if let crate::Value::Number(n) = cell.value().as_ref()
                            && date_styles.contains(source.style_of(pos.row, col))
                        {
                            set.insert(n.to_bits());
                        }
                    }
                }
                set
            } else {
                continue;
            };
            if dates.is_empty() {
                continue;
            }
            for key in items {
                if let Some(n) = crate::pivot::member_number(key) && dates.contains(&n.to_bits()) {
                    *key = crate::pivot::legacy_number_key(n);
                }
            }
        }
    }
    Some(ParsedCache {
        source_sheet,
        source_name,
        refresh_on_load,
        save_data,
        missing_items_limit,
        source_rect: rect,
        whole_columns,
        fields,
        groups: crate::formula::with_date_system(wb.date_system, || crate::pivot_groups::parse_levels(xml, wb.date_system)),
        calc_items,
    })
}

/// 在 `xlsx::load` 阶段直接从打开的 ZIP 包还原所有工作表关联的透视表对象。
pub fn load_pivots_from_zip<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    wb: &Workbook,
) -> Vec<PivotTableModel> {
    load_all_from_zip(zip, wb).0
}

#[path = "pivot_external.rs"]
pub mod external;

fn read_theme_palette_from_zip<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    wb_rels: &[(String, String, String)],
) -> [[u8; 3]; 12] {
    let theme_part = wb_rels
        .iter()
        .find(|(_, kind, _)| kind.ends_with("/theme"))
        .map(|(_, _, target)| target.as_str())
        .unwrap_or("xl/theme/theme1.xml");
    let Some(bytes) = read_zip_part(zip, theme_part) else {
        return crate::style_theme::DEFAULT_THEME_PALETTE;
    };
    let Ok(xml) = std::str::from_utf8(&bytes) else {
        return crate::style_theme::DEFAULT_THEME_PALETTE;
    };
    let parsed = crate::style_theme::parse_palette(xml);
    if parsed.len() >= 12 {
        let mut out = crate::style_theme::DEFAULT_THEME_PALETTE;
        out.copy_from_slice(&parsed[..12]);
        out
    } else {
        crate::style_theme::DEFAULT_THEME_PALETTE
    }
}

fn read_pivot_styles<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    wb_rels: &[(String, String, String)],
) -> Option<crate::pivot_xml::number_formats::PivotStyles> {
    let styles_part = wb_rels
        .iter()
        .find(|(_, kind, _)| kind.ends_with("/styles"))
        .map(|(_, _, target)| target.as_str())
        .unwrap_or("xl/styles.xml");
    let bytes = read_zip_part(zip, styles_part)?;
    crate::pivot_xml::number_formats::PivotStyles::read(&bytes).ok()
}

fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() || haystack.len() < needle_lower.len() {
        return false;
    }
    haystack
        .windows(needle_lower.len())
        .any(|w| w.iter().zip(needle_lower).all(|(&a, &b)| a.to_ascii_lowercase() == b))
}

fn zip_may_have_pivots_or_controls<R: Read + Seek>(zip: &mut zip::ZipArchive<R>) -> bool {
    if zip.file_names().any(|name| {
        let b = name.as_bytes();
        contains_ascii_ci(b, b"pivot")
            || contains_ascii_ci(b, b"slicer")
            || contains_ascii_ci(b, b"timeline")
    }) {
        return true;
    }
    // Fallback for non-standard part paths: check tiny [Content_Types].xml before bailing.
    if let Some(ct) = read_zip_part(zip, "[Content_Types].xml") {
        if contains_ascii_ci(&ct, b"pivottable")
            || contains_ascii_ci(&ct, b"slicer")
            || contains_ascii_ci(&ct, b"timeline")
        {
            return true;
        }
    }
    false
}

pub(crate) fn load_all_from_zip<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    wb: &Workbook,
) -> (Vec<PivotTableModel>, Vec<external::ExternalPivot>) {
    load_all_from_zip_with_cache(zip, wb, None)
}

pub(crate) fn load_all_from_zip_with_cache<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    wb: &Workbook,
    drawing_cache: Option<&crate::xlsx::DrawingXmlCache>,
) -> (Vec<PivotTableModel>, Vec<external::ExternalPivot>) {
    let mut out = Vec::new();
    let mut external_pivots = Vec::new();
    if !zip_may_have_pivots_or_controls(zip) {
        return (out, external_pivots);
    }
    let Some(wb_xml) = read_zip_part(zip, "xl/workbook.xml") else {
        return (out, external_pivots);
    };
    let Some(wb_rels_xml) = read_zip_part(zip, "xl/_rels/workbook.xml.rels") else {
        return (out, external_pivots);
    };
    let wb_rels = parse_rels(&wb_rels_xml, "xl/workbook.xml");
    let mut theme_palette: Option<[[u8; 3]; 12]> = None;
    let mut pivot_styles = None;
    let mut connections = None;
    let mut external_caches = HashMap::new();
    let rid_to_target: HashMap<String, String> = wb_rels
        .iter()
        .map(|(id, _, target)| (id.clone(), target.clone()))
        .collect();

    // 1. 解析 workbook.xml 的 sheet 顺序 -> worksheet part 路径 & cacheId -> cache part 路径
    let mut sheet_parts: Vec<(String, String)> = Vec::new();
    let mut external_sheet_ids=HashMap::new();
    let mut cache_parts: HashMap<u32, String> = HashMap::new();
    {
        let mut reader = Reader::from_reader(wb_xml.as_slice());
        loop {
            match reader.read_event() {
                Ok(Event::Start(e)) | Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                    "sheet" => {
                        if let (Some(name), Some(rid)) = (attr(&e, "name"), rel_id_attr(&e))
                            && let Some(target) = rid_to_target.get(&rid)
                        {
                            if let Some(tab_id)=attr(&e,"sheetId") {external_sheet_ids.insert(tab_id,name.clone());}
                            sheet_parts.push((name, target.clone()));
                        }
                    }
                    "pivotCache" => {
                        if let (Some(cid_s), Some(rid)) = (attr(&e, "cacheId"), rel_id_attr(&e))
                            && let Ok(cid) = cid_s.parse::<u32>()
                            && let Some(target) = rid_to_target.get(&rid)
                        {
                            cache_parts.insert(cid, target.clone());
                        }
                    }
                    _ => {}
                },
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
        }
    }

    // 2. 遍历每个工作表的 rels，找出挂载的 pivotTable 部件
    let mut parsed_caches: HashMap<String, Option<std::sync::Arc<ParsedCache>>> = HashMap::new();
    for (sheet_name, sheet_part) in &sheet_parts {
        let Some(target_sheet_idx) = wb.sheets.iter().position(|s| s.name == *sheet_name) else {
            continue;
        };
        let Some(srels_xml) = read_zip_part(zip, &rels_path(sheet_part)) else {
            continue;
        };
        let srels = parse_rels(&srels_xml, sheet_part);
        for (_, kind, pt_part) in srels {
            if !kind.ends_with("/pivotTable") {
                continue;
            }
            let Some(pt_xml) = read_zip_part(zip, &pt_part) else {
                continue;
            };
            let tp = *theme_palette.get_or_insert_with(|| read_theme_palette_from_zip(zip, &wb_rels));
            let styles = pivot_styles.get_or_insert_with(|| read_pivot_styles(zip, &wb_rels).unwrap_or_default());
            let mut cache_part_opt: Option<String> = None;
            if let Some(pt_rels_xml) = read_zip_part(zip, &rels_path(&pt_part)) {
                for (_, rk, rt) in parse_rels(&pt_rels_xml, &pt_part) {
                    if rk.ends_with("/pivotCacheDefinition") {
                        cache_part_opt = Some(rt);
                        break;
                    }
                }
            }
            if let Some(mut model) = parse_pivot_table_xml(
                &pt_xml,
                &pt_part,
                target_sheet_idx,
                wb,
                tp,
                styles,
                |cid| {
                    let cp = cache_part_opt
                        .clone()
                        .or_else(|| cache_parts.get(&cid).cloned())?;
                    if !parsed_caches.contains_key(&cp) {
                        let parsed = read_zip_part(zip, &cp)
                            .and_then(|b| parse_cache_def(&b, wb))
                            .map(std::sync::Arc::new);
                        parsed_caches.insert(cp.clone(), parsed);
                    }
                    parsed_caches.get(&cp).and_then(|o| o.as_ref()).cloned()
                },
            ) {
                model.imported_cache=cache_part_opt;
                out.push(model);
            } else if let Some((name, rect, cache_id)) = external::location(&pt_xml)
                && let Some(part) = cache_part_opt.as_ref().or_else(|| cache_parts.get(&cache_id))
            {
                let conns = connections.get_or_insert_with(|| {
                    wb_rels
                        .iter()
                        .find(|(_, kind, _)| kind.ends_with("/connections"))
                        .and_then(|(_, _, part)| read_zip_part(zip, part))
                        .map(|bytes| external::connections(&bytes))
                        .unwrap_or_default()
                });
                let cache = external_caches.entry(part.clone()).or_insert_with(||
                    read_zip_part(zip, part).and_then(|bytes| external::cache(&bytes, conns))
                        .map(std::sync::Arc::new));
                if let Some(cache) = cache {
                    external_pivots.push(external::ExternalPivot {
                        sheet_id: wb.sheets[target_sheet_idx].identity(), lookup:std::sync::Arc::new(external::lookup::layout(&pt_xml).unwrap_or_default()), controls:Vec::new(), name, part: pt_part, original_rect: rect, rect, cache: cache.clone(),
                    });
                }
            }
        }
    }
    external::load_controls(zip,wb,&external_sheet_ids,&wb_rels,&mut external_pivots);
    controls::load(zip, wb, &sheet_parts, &wb_rels, &mut out, drawing_cache);
    (out, external_pivots)
}

#[path = "pivot_controls.rs"]
pub(crate) mod controls;

#[derive(Default)]
struct RawPivotField {
    item_indices: Vec<Option<usize>>,
    hidden_indices: Vec<usize>,
    page_multiple: bool,
    sort_desc: bool,
    subtotal_off: bool,
    outline_attr: Option<bool>,
}

fn parse_pivot_table_xml(
    xml: &[u8],
    part_path: &str,
    target_sheet: usize,
    wb: &Workbook,
    theme_palette: [[u8; 3]; 12],
    styles: &crate::pivot_xml::number_formats::PivotStyles,
    mut load_cache: impl FnMut(u32) -> Option<std::sync::Arc<ParsedCache>>,
) -> Option<PivotTableModel> {
    let mut reader = Reader::from_reader(xml);
    let mut name = "数据透视表".to_string();
    let mut cache_id: u32 = 0;
    let mut compact = false;
    let mut data_caption = "值".to_owned();
    let mut grand_total_caption: Option<String> = None;
    let mut data_on_rows = false;
    let mut preserve_formatting = true;
    let mut show_drill = true;
    let mut show_headers = true;
    let mut outline = true;
    let mut row_grand = true;
    let mut col_grand = true;
    let mut empty_caption = String::new();
    let mut page_wrap: u32 = 0;
    let mut page_over_then_down = false;
    let mut show_drop_downs = true;
    let mut loc_rect: Option<(u32, u32, u32, u32)> = None;
    let mut loc_first_header_row: Option<u32> = None;
    let mut loc_first_data_row: Option<u32> = None;
    let mut loc_first_data_col: Option<u32> = None;
    let mut loc_row_page_count: Option<u32> = None;
    let mut loc_col_page_count: Option<u32> = None;
    let mut has_style_info = false;
    let mut raw_style_name: Option<String> = None;
    let mut style_theme = PivotStyleTheme::Blue;
    let mut show_row_headers = true;
    let mut show_col_headers = true;
    let mut show_last_column = true;
    let mut banded_rows = false;
    let mut banded_cols = false;

    let mut pivot_fields: Vec<RawPivotField> = Vec::new();
    let mut row_field_ids: Vec<i32> = Vec::new();
    let mut col_field_ids: Vec<i32> = Vec::new();
    let mut page_fields: Vec<(usize, Option<usize>)> = Vec::new();
    let mut data_fields = Vec::new();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Sec {
        None,
        PivotFields,
        RowFields,
        ColFields,
        PageFields,
        DataFields,
    }
    let mut sec = Sec::None;

    let parse_location = |e: &BytesStart<'_>,
                          loc_rect: &mut Option<(u32, u32, u32, u32)>,
                          fhr: &mut Option<u32>,
                          fdr: &mut Option<u32>,
                          fdc: &mut Option<u32>,
                          rpc: &mut Option<u32>,
                          cpc: &mut Option<u32>| {
        if let Some(rf) = attr(e, "ref") {
            *loc_rect = parse_a1_range(&rf);
        }
        if let Some(v) = attr(e, "firstHeaderRow").and_then(|s| s.parse().ok()) {
            *fhr = Some(v);
        }
        if let Some(v) = attr(e, "firstDataRow").and_then(|s| s.parse().ok()) {
            *fdr = Some(v);
        }
        if let Some(v) = attr(e, "firstDataCol").and_then(|s| s.parse().ok()) {
            *fdc = Some(v);
        }
        if let Some(v) = attr(e, "rowPageCount").and_then(|s| s.parse().ok()) {
            *rpc = Some(v);
        }
        if let Some(v) = attr(e, "colPageCount").and_then(|s| s.parse().ok()) {
            *cpc = Some(v);
        }
    };

    let parse_style_info = |e: &BytesStart<'_>,
                            has_style_info: &mut bool,
                            raw_style_name: &mut Option<String>,
                            style_theme: &mut PivotStyleTheme,
                            show_row_headers: &mut bool,
                            show_col_headers: &mut bool,
                            show_last_column: &mut bool,
                            banded_rows: &mut bool,
                            banded_cols: &mut bool| {
        *has_style_info = true;
        *raw_style_name = attr(e, "name");
        *style_theme = PivotStyleTheme::from_ooxml_name(raw_style_name.as_deref());
        *show_row_headers = attr(e, "showRowHeaders").as_deref() == Some("1");
        *show_col_headers = attr(e, "showColHeaders").as_deref() == Some("1");
        *show_last_column = attr(e, "showLastColumn").as_deref() == Some("1");
        *banded_rows = attr(e, "showRowStripes").as_deref() == Some("1");
        *banded_cols = attr(e, "showColStripes").as_deref() == Some("1");
    };

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "pivotTableDefinition" => {
                    if let Some(caption) = attr(&e, "dataCaption") {
                        data_caption = caption;
                    }
                    if let Some(gc) = attr(&e, "grandTotalCaption").filter(|s| !s.is_empty()) {
                        grand_total_caption = Some(gc);
                    }
                    data_on_rows = matches!(attr(&e, "dataOnRows").as_deref(), Some("1" | "true"));
                    preserve_formatting = !matches!(attr(&e, "preserveFormatting").as_deref(), Some("0" | "false"));
                    show_drill = !matches!(attr(&e, "showDrill").as_deref(), Some("0" | "false"));
                    show_headers = !matches!(attr(&e, "showHeaders").as_deref(), Some("0" | "false"));
                    if let Some(n) = attr(&e, "name") {
                        name = n;
                    }
                    if let Some(c) = attr(&e, "cacheId").and_then(|s| s.parse().ok()) {
                        cache_id = c;
                    }
                    compact = !matches!(attr(&e, "compact").as_deref(), Some("0" | "false"));
                    outline = attr(&e, "outline").as_deref() != Some("0");
                    row_grand = attr(&e, "rowGrandTotals").as_deref() != Some("0");
                    col_grand = attr(&e, "colGrandTotals").as_deref() != Some("0");
                    if let Some(mc) = attr(&e, "missingCaption") {
                        empty_caption = mc;
                    }
                    if let Some(pw) = attr(&e, "pageWrap").and_then(|s| s.parse().ok()) {
                        page_wrap = pw;
                    }
                    page_over_then_down = attr(&e, "pageOverThenDown").as_deref() == Some("1");
                    show_drop_downs = attr(&e, "showDropDowns").as_deref() != Some("0");
                }
                "location" => {
                    parse_location(
                        &e,
                        &mut loc_rect,
                        &mut loc_first_header_row,
                        &mut loc_first_data_row,
                        &mut loc_first_data_col,
                        &mut loc_row_page_count,
                        &mut loc_col_page_count,
                    );
                }
                "pivotFields" => sec = Sec::PivotFields,
                "rowFields" => sec = Sec::RowFields,
                "colFields" => sec = Sec::ColFields,
                "pageFields" => sec = Sec::PageFields,
                "dataFields" => sec = Sec::DataFields,
                "pivotField" if sec == Sec::PivotFields => {
                    let sort_desc = attr(&e, "sortType").as_deref() == Some("descending");
                    let subtotal_off = attr(&e, "defaultSubtotal").as_deref() == Some("0");
                    let outline_attr = attr(&e, "outline").map(|s| s != "0");
                    pivot_fields.push(RawPivotField {
                        item_indices: Vec::new(),
                        hidden_indices: Vec::new(),
                        page_multiple: matches!(attr(&e, "multipleItemSelectionAllowed").as_deref(), Some("1" | "true")),
                        sort_desc,
                        subtotal_off,
                        outline_attr,
                    });
                }
                "pivotTableStyleInfo" => {
                    parse_style_info(
                        &e,
                        &mut has_style_info,
                        &mut raw_style_name,
                        &mut style_theme,
                        &mut show_row_headers,
                        &mut show_col_headers,
                        &mut show_last_column,
                        &mut banded_rows,
                        &mut banded_cols,
                    );
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                "location" => {
                    parse_location(
                        &e,
                        &mut loc_rect,
                        &mut loc_first_header_row,
                        &mut loc_first_data_row,
                        &mut loc_first_data_col,
                        &mut loc_row_page_count,
                        &mut loc_col_page_count,
                    );
                }
                "pivotField" if sec == Sec::PivotFields => {
                    let sort_desc = attr(&e, "sortType").as_deref() == Some("descending");
                    let subtotal_off = attr(&e, "defaultSubtotal").as_deref() == Some("0");
                    let outline_attr = attr(&e, "outline").map(|s| s != "0");
                    pivot_fields.push(RawPivotField {
                        item_indices: Vec::new(),
                        hidden_indices: Vec::new(),
                        page_multiple: matches!(attr(&e, "multipleItemSelectionAllowed").as_deref(), Some("1" | "true")),
                        sort_desc,
                        subtotal_off,
                        outline_attr,
                    });
                }
                "item" if sec == Sec::PivotFields => {
                    if let Some(pf) = pivot_fields.last_mut() {
                        pf.item_indices
                            .push(attr(&e, "x").and_then(|s| s.parse().ok()));
                    }
                    if attr(&e, "h").as_deref() == Some("1")
                        && let Some(x) = attr(&e, "x").and_then(|s| s.parse::<usize>().ok())
                        && let Some(pf) = pivot_fields.last_mut()
                    {
                        pf.hidden_indices.push(x);
                    }
                }
                "field" if sec == Sec::RowFields => {
                    if let Some(x) = attr(&e, "x").and_then(|s| s.parse::<i32>().ok()) {
                        row_field_ids.push(x);
                    }
                }
                "field" if sec == Sec::ColFields => {
                    if let Some(x) = attr(&e, "x").and_then(|s| s.parse::<i32>().ok()) {
                        col_field_ids.push(x);
                    }
                }
                "pageField" if sec == Sec::PageFields => {
                    if let Some(fld) = attr(&e, "fld").and_then(|s| s.parse::<usize>().ok()) {
                        let item = attr(&e, "item").and_then(|s| s.parse::<usize>().ok());
                        page_fields.push((fld, item));
                    }
                }
                "pivotTableStyleInfo" => {
                    parse_style_info(
                        &e,
                        &mut has_style_info,
                        &mut raw_style_name,
                        &mut style_theme,
                        &mut show_row_headers,
                        &mut show_col_headers,
                        &mut show_last_column,
                        &mut banded_rows,
                        &mut banded_cols,
                    );
                }
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "pivotFields" | "rowFields" | "colFields" | "pageFields" | "dataFields" => {
                    sec = Sec::None;
                }
                _ => {}
            },
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    let _ = loc_first_header_row;
    let style_name = if has_style_info {
        // `<pivotTableStyleInfo .../>` 存在但无 name 属性在 Excel 中表示「无样式（None）」
        match raw_style_name {
            Some(s) if !s.is_empty() => Some(s),
            _ => {
                style_theme = PivotStyleTheme::Minimal;
                Some(String::new())
            }
        }
    } else if let Some(def) = styles.default_style.as_deref() {
        style_theme = PivotStyleTheme::from_ooxml_name(Some(def));
        Some(def.to_string())
    } else {
        None
    };

    let xml_text = std::str::from_utf8(xml).ok()?;
    let document = roxmltree::Document::parse(xml_text).ok()?;
    let hide_values_row = document.descendants().any(|n| {
        n.has_tag_name(("http://schemas.microsoft.com/office/spreadsheetml/2009/9/main", "pivotTableDefinition"))
            && matches!(n.attribute("hideValuesRow"), Some("1" | "true"))
    });
    let calc_items: Vec<(String, String)> = document
        .descendants()
        .filter(|n| n.has_tag_name((crate::pivot_parts2::REFRESH_POLICY_NS, "calcItem")))
        .filter_map(|n| {
            let (name, expr) = (text_attr(n, "name")?, text_attr(n, "expr")?);
            let (name, expr) = (name.trim(), expr.trim());
            (!name.is_empty() && !expr.is_empty()).then(|| (name.to_owned(), expr.to_owned()))
        })
        .collect();
    let private_calc_items = calc_items;
    let refresh_policy = document.descendants().find(|n| {
        n.has_tag_name((crate::pivot_parts2::REFRESH_POLICY_NS, "refreshPolicy"))
    });
    if let Some(fields) = document
        .root_element()
        .children()
        .find(|n| n.has_tag_name("dataFields"))
    {
        for n in fields.children().filter(|n| n.has_tag_name("dataField")) {
            let Some(fld) = n.attribute("fld").and_then(|v| v.parse::<usize>().ok()) else {
                continue;
            };
            let agg = Agg::from_ooxml_subtotal(n.attribute("subtotal"));
            let label = text_attr(n, "name");
            let show_as = ShowAs::from_ooxml(
                n.descendants()
                    .find_map(|child| child.attribute("pivotShowAs"))
                    .or_else(|| n.attribute("showDataAs")),
            );
            let base: Option<(usize, usize)> = matches!(
                show_as,
                ShowAs::DifferencePrev
                    | ShowAs::PercentDifferencePrev
                    | ShowAs::PercentOfItem
                    | ShowAs::PercentOfParent
                    | ShowAs::RunningTotal
                    | ShowAs::PercentRunningTotal
                    | ShowAs::RankAsc
                    | ShowAs::RankDesc
            )
            .then(|| {
                Some((
                    n.attribute("baseField")?.parse().ok()?,
                    n.attribute("baseItem").unwrap_or("0").parse().ok()?,
                ))
            })
            .flatten();
            let number_format = n.attribute("numFmtId").and_then(|v| v.parse().ok()).and_then(|id| styles.code(id));
            data_fields.push((fld, agg, label, show_as, base, number_format));
        }
    }
    let rect = loc_rect?;
    let cache = load_cache(cache_id)?;
    let (_, c1, _, c2) = cache.source_rect;
    let n_src_cols = (c2.saturating_sub(c1) + 1) as usize;

    let aliases: HashMap<usize, usize> = document.descendants()
        .filter(|n| n.has_tag_name((crate::pivot_parts2::REFRESH_POLICY_NS, "axis")))
        .filter_map(|n| Some((n.attribute("field")?.parse().ok()?, n.attribute("groupedField")?.parse().ok()?))).collect();
    let item_captions = crate::pivot_groups::captioned_axes(&document, &cache.fields);
    let axis_group = |fi: usize| cache.groups.get(aliases.get(&fi).unwrap_or(&fi)).or_else(|| item_captions.get(&fi));
    let parse_axis = |ids: &[i32]| {
        let mut axes = Vec::new();
        let mut extras = Vec::new();
        let mut indices = Vec::new();
        for fi in ids.iter().filter_map(|&id| usize::try_from(id).ok()) {
            let group = axis_group(fi);
            let base = group.map_or(fi, |g| g.base);
            if base >= n_src_cols { continue }
            let col = c1 + base as u32;
            let mut ext = AxisFieldExt::default();
            if let Some(pf) = pivot_fields.get(fi) {
                if pf.sort_desc { ext.sort = FieldSortMode::PinyinDesc; }
                ext.show_subtotal = !pf.subtotal_off;
                if let Some(g) = group {
                    ext.hidden_items = pf.hidden_indices.iter().filter_map(|&i| g.keys.get(i)).flatten().cloned().collect();
                } else if let Some((_, shared, _)) = cache.fields.get(fi) {
                    ext.hidden_items = pf.hidden_indices.iter().filter_map(|&idx| shared.get(idx).cloned()).collect();
                }
            }
            axes.push(AxisField { col, group: group.map(|g| g.mode.clone()).unwrap_or_default() });
            extras.push(ext);
            indices.push(fi);
        }
        (axes, extras, indices)
    };
    let (rows, mut row_ext, row_axis_ids) = parse_axis(&row_field_ids);
    let (cols, mut col_ext, col_axis_ids) = parse_axis(&col_field_ids);

    let native_fields = document.root_element().children().find(|n| n.has_tag_name("pivotFields"))
        .into_iter().flat_map(|n| n.children().filter(|f| f.has_tag_name("pivotField"))).collect::<Vec<_>>();
    let mut cellan_manual_orders: HashMap<usize, Vec<String>> = HashMap::new();
    for mo in document
        .descendants()
        .filter(|n| n.has_tag_name((crate::pivot_parts2::REFRESH_POLICY_NS, "manualOrder")))
    {
        if let Some(fld) = mo.attribute("fld").and_then(|s| s.parse::<usize>().ok()) {
            let keys: Vec<String> = mo
                .children()
                .filter(|c| c.has_tag_name((crate::pivot_parts2::REFRESH_POLICY_NS, "item")))
                .filter_map(|c| text_attr(c, "key"))
                .collect();
            if !keys.is_empty() {
                cellan_manual_orders.insert(fld, keys);
            }
        }
    }
    let mut cellan_item_captions: HashMap<usize, Vec<(String, String)>> = HashMap::new();
    for ic in document
        .descendants()
        .filter(|n| n.has_tag_name((crate::pivot_parts2::REFRESH_POLICY_NS, "itemCaption")))
    {
        if let (Some(fld), Some(key), Some(cap)) = (
            ic.attribute("fld").and_then(|s| s.parse::<usize>().ok()),
            text_attr(ic, "key"),
            text_attr(ic, "caption"),
        ) && !cap.is_empty()
        {
            cellan_item_captions
                .entry(fld)
                .or_default()
                .push((key, cap));
        }
    }
    for (&idx, ext) in row_axis_ids.iter().zip(&mut row_ext).chain(col_axis_ids.iter().zip(&mut col_ext)) {
        let Some(pf) = native_fields.get(idx) else { continue };
        if let Some(cap) = text_attr(*pf, "name").filter(|s| !s.is_empty()) {
            let orig_name = cache.fields.get(idx).map(|(n, _, _)| n);
            if orig_name != Some(&cap) {
                ext.custom_caption = Some(cap);
            }
        }
        let mut raw_item_keys: Vec<String> = Vec::new();
        let mut raw_item_indices: Vec<usize> = Vec::new();
        for item in pf.children().filter(|n| n.has_tag_name("items")).flat_map(|n| n.children())
            .filter(|n| n.has_tag_name("item")) {
            let Some(i) = item.attribute("x").and_then(|x| x.parse::<usize>().ok()) else { continue };
            raw_item_indices.push(i);
            let resolved_key = if let Some(group) = axis_group(idx) {
                group.keys.get(i).and_then(|v| v.first()).cloned()
            } else {
                cache.fields.get(idx).and_then(|f| f.1.get(i)).cloned()
            };
            if let Some(ref k) = resolved_key {
                raw_item_keys.push(k.clone());
                if axis_group(idx).is_none()
                    && let Some(n_cap) = text_attr(item, "n").filter(|s| !s.is_empty())
                    && crate::pivot::member_caption(k) != n_cap
                {
                    ext.item_captions.insert(k.clone(), n_cap);
                }
            }
            if matches!(item.attribute("sd"), Some("0" | "false")) {
                if let Some(group) = axis_group(idx) {
                    if let Some(keys) = group.keys.get(i) { ext.collapsed_items.extend(keys.iter().cloned()); }
                } else if let Some(key) = cache.fields.get(idx).and_then(|f| f.1.get(i)) {
                    ext.collapsed_items.push(key.clone());
                }
            }
        }
        if let Some(caps) = cellan_item_captions.get(&idx) {
            for (k, cap) in caps {
                ext.item_captions.insert(k.clone(), cap.clone());
            }
        }
        // The attribute defaults to true, and Excel leaves it out when the option is on.
        ext.show_all_items = !matches!(pf.attribute("showAll"), Some("0" | "false"));
        let mut custom_subs = Vec::new();
        for &(attr_name, agg) in &[
            ("sumSubtotal", Agg::Sum),
            ("countASubtotal", Agg::Count),
            ("avgSubtotal", Agg::Avg),
            ("maxSubtotal", Agg::Max),
            ("minSubtotal", Agg::Min),
            ("productSubtotal", Agg::Product),
            ("countSubtotal", Agg::CountNums),
            ("stdDevSubtotal", Agg::StdDev),
            ("stdDevPSubtotal", Agg::StdDevP),
            ("varSubtotal", Agg::Var),
            ("varPSubtotal", Agg::VarP),
        ] {
            if matches!(pf.attribute(attr_name), Some("1" | "true")) {
                custom_subs.push(agg);
            }
        }
        if !custom_subs.is_empty() {
            ext.set_subtotal_mode(crate::pivot_engine::SubtotalMode::Custom(custom_subs));
        } else if !ext.show_subtotal {
            ext.set_subtotal_mode(crate::pivot_engine::SubtotalMode::None);
        }
        ext.blank_line = matches!(pf.attribute("insertBlankRow"), Some("1" | "true"));
        ext.repeat_labels = pf.descendants().any(|n|
            n.has_tag_name(("http://schemas.microsoft.com/office/spreadsheetml/2009/9/main", "pivotField"))
            && matches!(n.attribute("fillDownLabels"), Some("1" | "true")));
        let measure = pf.children().find(|n| n.has_tag_name("autoSortScope"))
            .and_then(|n| n.descendants().find(|n| n.has_tag_name("reference") && n.attribute("field") == Some("4294967294")))
            .and_then(|n| n.children().find(|x| x.has_tag_name("x")))
            .and_then(|x| x.attribute("v").unwrap_or("0").parse::<usize>().ok());
        ext.sort = match (pf.attribute("sortType"), measure) {
            (Some("ascending"), Some(i)) => FieldSortMode::ValueAsc(i),
            (Some("descending"), Some(i)) => FieldSortMode::ValueDesc(i),
            (Some("manual"), _) => {
                if let Some(order) = cellan_manual_orders.get(&idx) {
                    ext.manual_order = order.clone();
                    FieldSortMode::Manual
                } else if raw_item_indices.len() >= 2
                    && raw_item_indices.windows(2).any(|w| w[0] > w[1])
                {
                    ext.manual_order = raw_item_keys;
                    FieldSortMode::Manual
                } else {
                    FieldSortMode::Source
                }
            }
            _ => ext.sort,
        };
    }
    let mut date_snapshot: Option<(f64, f64)> = None;
    for filter in document.root_element().children().filter(|n| n.has_tag_name("filters"))
        .flat_map(|n| n.children().filter(|f| f.has_tag_name("filter")))
    {
        let Some(field) = filter.attribute("fld").and_then(|f| f.parse::<usize>().ok()) else { continue };
        let Some((_, ext)) = row_axis_ids.iter().zip(&mut row_ext).chain(col_axis_ids.iter().zip(&mut col_ext))
            .find(|(idx, _)| **idx == field) else { continue };
        if let Some(date) = crate::pivot_field_filter::date::read_filter(filter, wb.date_system) {
            if let Some((lo, hi)) =
                crate::pivot_field_filter::date::cached_reference(filter, date.kind, wb.date_system)
            {
                date_snapshot = Some(date_snapshot.map_or((lo, hi), |(a, b)| (a.max(lo), b.min(hi))));
            }
            ext.date_filter = Some(date);
            continue;
        }
        if let Some((measure, condition)) = crate::pivot_field_filter::read_filter(filter) {
            if let Some(vi) = measure { ext.value_filter = Some((vi, condition)); }
            else { ext.label_filter = Some(condition); }
            continue;
        }
        let mode = match filter.attribute("type") {
            Some("count") => crate::pivot_engine::TopNMode::Items,
            Some("percent") => crate::pivot_engine::TopNMode::Percent,
            Some("sum") => crate::pivot_engine::TopNMode::Sum,
            _ => continue,
        };
        let Some(top) = filter.descendants().find(|n| n.has_tag_name("top10")) else { continue };
        let Some(threshold) = top.attribute("val").and_then(|v| v.parse().ok()).filter(|&n| mode.valid_threshold(n)) else { continue };
        ext.top_n = Some(TopNFilter {
                kind: if matches!(top.attribute("top"), Some("0" | "false")) { TopNKind::Bottom } else { TopNKind::Top },
                mode,
                threshold,
                value_idx: filter.attribute("iMeasureFld").and_then(|v| v.parse().ok()).unwrap_or(0),
        });
    }
    // CELLAN keeps the text the user typed; other files only have the native definition.
    let calc_items = if private_calc_items.is_empty() {
        cache.calc_items.iter()
            .filter(|(field, _, _)| row_axis_ids.contains(field) || col_axis_ids.contains(field))
            .map(|(_, name, formula)| (name.clone(), formula.clone()))
            .collect()
    } else {
        private_calc_items
    };
    let mut filters: Vec<FilterField> = Vec::new();
    let mut page_multiple = std::collections::HashSet::new();
    let mut page_groups: std::collections::BTreeMap<u32, (crate::pivot::GroupBy, Vec<String>)> = document.descendants()
        .find(|n| n.has_tag_name((crate::pivot_parts2::REFRESH_POLICY_NS, "pageGroups")))
        .and_then(|n| serde_json::from_str::<Vec<(u32, (crate::pivot::GroupBy, Vec<String>))>>(n.text()?).ok())
        .into_iter().flatten()
        .map(|(field, rule)| (c1 + field, rule))
        .collect();
    for (fi, item_opt) in page_fields {
        // A filter on the year, quarter or month of a date selects the dates in those periods.
        if fi >= n_src_cols
            && let Some(group) = axis_group(fi)
            && group.base < n_src_cols
        {
            let pf = pivot_fields.get(fi);
            let labels: Vec<String> = match item_opt {
                Some(item) => {
                    let index = pf.and_then(|pf| pf.item_indices.get(item)).copied().flatten().unwrap_or(item);
                    group.keys.get(index).cloned().unwrap_or_default()
                }
                None => match pf.filter(|pf| !pf.hidden_indices.is_empty()) {
                    Some(pf) => group.keys.iter().enumerate().filter(|(i, _)| !pf.hidden_indices.contains(i))
                        .flat_map(|(_, keys)| keys.iter().cloned()).collect(),
                    None => Vec::new(),
                },
            };
            let col = c1 + group.base as u32;
            let mut keep: Vec<String> = Vec::new();
            if !labels.is_empty()
                && let Some((_, members, _)) = cache.fields.get(group.base)
            {
                keep = crate::formula::with_date_system(wb.date_system, || members.iter().filter(|key| {
                    let value = crate::pivot::member_number(key).map_or_else(
                        || crate::Value::text(crate::pivot::member_caption(key).as_ref()), crate::Value::Number);
                    labels.contains(&crate::pivot::member_key(&value, &group.mode))
                }).cloned().collect());
            }
            if !keep.is_empty() {
                page_groups.insert(col, (group.mode.clone(), labels));
                page_multiple.insert(col);
            }
            match filters.iter_mut().find(|f| f.col == col) {
                // Two levels of one date: both have to match.
                Some(filter) if !keep.is_empty() => {
                    if filter.keep.is_empty() {
                        filter.keep = keep;
                    } else {
                        filter.keep.retain(|key| keep.contains(key));
                        page_groups.remove(&col);
                    }
                }
                Some(_) => {}
                None => filters.push(FilterField { col, keep }),
            }
            continue;
        }
        if fi < n_src_cols {
            if pivot_fields.get(fi).is_some_and(|pf| pf.page_multiple) { page_multiple.insert(c1 + fi as u32); }
            let mut keep = Vec::new();
            if let Some(item_idx) = item_opt
                && let Some((_, shared, _)) = cache.fields.get(fi)
            {
                let shared_idx = pivot_fields
                    .get(fi)
                    .and_then(|pf| pf.item_indices.get(item_idx))
                    .copied()
                    .flatten()
                    .unwrap_or(item_idx);
                if let Some(val) = shared.get(shared_idx) {
                    keep.push(val.clone());
                }
            } else if let Some(pf) = pivot_fields.get(fi)
                && !pf.hidden_indices.is_empty()
                && let Some((_, shared, _)) = cache.fields.get(fi)
            {
                let hid: std::collections::HashSet<usize> =
                    pf.hidden_indices.iter().copied().collect();
                for (idx, val) in shared.iter().enumerate() {
                    if !hid.contains(&idx) {
                        keep.push(val.clone());
                    }
                }
            }
            filters.push(FilterField {
                col: c1 + fi as u32,
                keep,
            });
        }
    }

    let mut values = Vec::new();
    let mut val_ext = Vec::new();
    let mut calc_fields = Vec::new();
    let mut used_captions = cache.fields.iter().filter(|(_, _, formula)| formula.is_some())
        .map(|(name, _, _)| name.to_lowercase()).collect();
    for (fi, agg, label, show_as, base_opt, num_format) in data_fields {
        if fi < n_src_cols {
            let base = base_opt.and_then(|(bf, bi)| {
                let item = match bi {
                    1_048_828 => crate::pivot_multi::PREVIOUS_ITEM.to_owned(),
                    1_048_829 => crate::pivot_multi::NEXT_ITEM.to_owned(),
                    _ => {
                        let index = pivot_fields.get(bf)?.item_indices.get(bi).copied().flatten().unwrap_or(bi);
                        if let Some(group) = axis_group(bf) {
                            group.keys.get(index)?.first()?.clone()
                        } else { cache.fields.get(bf)?.1.get(index)?.clone() }
                    }
                };
                let base = axis_group(bf).map_or(bf, |g| g.base);
                (base < n_src_cols).then(|| (c1 + base as u32, item))
            });
            // 自动默认标题（如 "求和项:金额"）还原为 None，避免重载后切换汇总方式标题被写死
            let default_auto_label = cache.fields.get(fi).map(|(name, _, _)| {
                crate::pivot_engine::available_value_caption(
                    &format!("{}:{name}", crate::pivot::agg_prefix(agg)), &used_captions)
            });
            let label = label.filter(|l| {
                !l.is_empty() && default_auto_label.as_deref() != Some(l.as_str())
            });
            if let Some(caption) = label.as_ref().or(default_auto_label.as_ref()) {
                used_captions.insert(caption.to_lowercase());
            }
            values.push(ValueField {
                col: c1 + fi as u32,
                agg,
                label,
                show_as,
                base,
            });
            val_ext.push(ValueFieldExt { num_format, ..ValueFieldExt::default() });
        } else if let Some((cf_name, _, Some(formula))) = cache.fields.get(fi) {
            calc_fields.push((cf_name.clone(), formula.clone()));
        }
    }

    let root_outline = matches!(document.root_element().attribute("outline"), Some("1" | "true"));
    let has_row_outline = row_field_ids.iter().any(|&fid| {
        fid >= 0
            && pivot_fields
                .get(fid as usize)
                .is_some_and(|pf| pf.outline_attr.unwrap_or(root_outline))
    });
    let report_layout = if compact {
        ReportLayout::Compact
    } else if has_row_outline && outline {
        ReportLayout::Outline
    } else {
        ReportLayout::Tabular
    };
    let has_any_subtotal = row_ext.iter().any(|e| e.show_subtotal) || row_ext.is_empty();
    let spec = PivotSpec2 {
        source: cache.source_rect,
        rows,
        cols,
        values,
        filters,
        layout: PivotLayout {
            tabular: report_layout == ReportLayout::Tabular,
            subtotals: has_any_subtotal,
            grand_totals: row_grand || col_grand,
            sort: AxisSort::Pinyin,
        },
    };
    let field_name_for_col = |col: u32| -> String {
        let fi = col.saturating_sub(c1) as usize;
        cache
            .fields
            .get(fi)
            .map(|(n, _, _)| n.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("字段{}", fi + 1))
    };

    let target_sh = wb.sheets.get(target_sheet);
    let target_cell_text = |r: u32, c: u32| -> String {
        target_sh
            .map(|sh| sh.value(r, c).display().trim().to_string())
            .unwrap_or_default()
    };

    // 按 OOXML `<location>` 语义拆分主体区域 `body_rect` 与页筛选区：
    // - Excel/WPS 标准：`<location ref>` 仅覆盖主体，页筛选位于其上方（`rowPageCount` 行 + 1 空行）。
    // - 兼容旧版 CELLAN 存档：若未写 `rowPageCount` 且 `rect.0` 单元格本身就是首个页筛选字段名，则 `rect` 已含页筛选。
    let n_pages = spec.filters.len() as u32;
    let first_page_name = spec.filters.first().map(|f| field_name_for_col(f.col));
    let build_page_offsets = |n_pages: u32, rpc: u32, cpc: u32| -> Vec<(u32, u32, u32)> {
        let mut out = Vec::with_capacity(n_pages as usize);
        let rows_per_col = if page_wrap > 0 && !page_over_then_down {
            page_wrap
        } else {
            rpc.max(1)
        };
        let cols_per_row = if page_wrap > 0 && page_over_then_down {
            page_wrap
        } else {
            cpc.max(1)
        };
        for fi in 0..n_pages {
            let (r_off, c_group) = if cpc <= 1 && page_wrap == 0 {
                (fi, 0)
            } else if page_over_then_down {
                (fi / cols_per_row.max(1), fi % cols_per_row.max(1))
            } else {
                (fi % rows_per_col.max(1), fi / rows_per_col.max(1))
            };
            let rel_c1 = c_group * 3;
            out.push((r_off, rel_c1, rel_c1 + 1));
        }
        out
    };

    let (body_rect, full_rect, page_filter_offsets) = if n_pages == 0 {
        (rect, rect, Vec::new())
    } else if let Some(rpc) = loc_row_page_count.filter(|&v| v > 0) {
        let cpc = loc_col_page_count.unwrap_or(1).max(1);
        let offsets = build_page_offsets(n_pages, rpc, cpc);
        let page_rows = offsets.iter().map(|&(r, _, _)| r + 1).max().unwrap_or(rpc).max(rpc);
        let need = page_rows.saturating_add(1);
        let page_offset = if rect.0 >= need {
            need
        } else if rect.0 >= page_rows {
            page_rows
        } else {
            0
        };
        let page_start = rect.0.saturating_sub(page_offset);
        let max_val_col = offsets
            .iter()
            .map(|&(_, _, c2)| rect.1 + c2)
            .max()
            .unwrap_or(rect.3);
        let full = (page_start, rect.1, rect.2, rect.3.max(max_val_col));
        let final_offsets = if page_offset > 0 { offsets } else { Vec::new() };
        (rect, full, final_offsets)
    } else {
        // 无 rowPageCount：检查 rect 首格是否为首个页筛选字段（旧版 CELLAN 存档），否则按标准上方回溯
        let starts_with_page = first_page_name.as_deref().is_some_and(|fname| {
            !fname.is_empty() && target_cell_text(rect.0, rect.1).eq_ignore_ascii_case(fname)
        });
        let need = n_pages.saturating_add(1);
        if starts_with_page && rect.2 >= rect.0 + need {
            let body = (rect.0 + need, rect.1, rect.2, rect.3);
            let offsets = build_page_offsets(n_pages, n_pages, 1);
            (body, rect, offsets)
        } else if rect.0 >= need {
            let offsets = build_page_offsets(n_pages, n_pages, 1);
            let full = (rect.0 - need, rect.1, rect.2, rect.3.max(rect.1 + 1));
            (rect, full, offsets)
        } else {
            (rect, rect, Vec::new())
        }
    };
    let page_offset = body_rect.0.saturating_sub(full_rect.0);
    let body_h = (body_rect.2 - body_rect.0 + 1) as usize;
    let body_w = (body_rect.3 - body_rect.1 + 1) as usize;

    let source_sheet_id = wb
        .sheets
        .iter()
        .find(|s| s.name == cache.source_sheet)
        .map(|s| s.identity);
    let mut model = PivotTableModel::new(
        name,
        cache.source_sheet.clone(),
        source_sheet_id,
        target_sheet,
        (full_rect.0, full_rect.1),
        spec,
    );
    model.rect = full_rect;
    model.source_name = cache.source_name.clone();
    model.imported_part = Some(part_path.to_string());
    model.modified = false;
    let row_val_pos = row_field_ids.iter().position(|&id| id == -2);
    let col_val_pos = col_field_ids.iter().position(|&id| id == -2);
    let (values_axis, values_pos) = if data_on_rows || row_val_pos.is_some() {
        (crate::pivot_engine::ValuesAxis::Row, row_val_pos)
    } else {
        (crate::pivot_engine::ValuesAxis::Col, col_val_pos)
    };
    let root_el = document.root_element();
    const SML_NS_URI: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    const KNOWN_PIVOT_HOST_NS: &[(&str, &str)] = &[
        ("mc", "http://schemas.openxmlformats.org/markup-compatibility/2006"),
        ("xr", "http://schemas.microsoft.com/office/spreadsheetml/2014/revision"),
        ("x14", "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"),
        ("xm", "http://schemas.microsoft.com/office/excel/2006/main"),
    ];
    let raw_direct_child = |tag: &str| -> Option<String> {
        let node = root_el.children().find(|n| {
            n.is_element()
                && n.tag_name().name() == tag
                && n.tag_name().namespace().is_none_or(|ns| ns == SML_NS_URI)
        })?;
        let raw = xml_text.get(node.range())?;
        let open_end = raw.find('>')?;
        let open_tag = &raw[..=open_end];
        let mut extra_attrs = String::new();
        for ns in node.namespaces() {
            let Some(prefix) = ns.name() else { continue };
            if prefix == "xml" {
                continue;
            }
            let uri = ns.uri();
            if KNOWN_PIVOT_HOST_NS
                .iter()
                .any(|&(kp, ku)| kp == prefix && ku == uri)
            {
                continue;
            }
            let needle = format!("{prefix}:");
            let decl_dq = format!("xmlns:{prefix}=\"");
            let decl_sq = format!("xmlns:{prefix}='");
            if raw.contains(&needle) && !open_tag.contains(&decl_dq) && !open_tag.contains(&decl_sq) {
                extra_attrs.push_str(&format!(" xmlns:{prefix}=\"{}\"", uri.replace('"', "&quot;")));
            }
        }
        let candidate = if extra_attrs.is_empty() {
            raw.to_owned()
        } else {
            let bytes = raw.as_bytes();
            let mut i = 1usize;
            while i < bytes.len()
                && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')
            {
                i += 1;
            }
            if i <= 1 || i >= bytes.len() {
                return None;
            }
            let mut out = String::with_capacity(raw.len() + extra_attrs.len());
            out.push_str(&raw[..i]);
            out.push_str(&extra_attrs);
            out.push_str(&raw[i..]);
            out
        };
        let mut probe = format!("<pivotTableDefinition xmlns=\"{SML_NS_URI}\"");
        for &(kp, ku) in KNOWN_PIVOT_HOST_NS {
            probe.push_str(&format!(" xmlns:{kp}=\"{ku}\""));
        }
        probe.push('>');
        probe.push_str(&candidate);
        probe.push_str("</pivotTableDefinition>");
        let doc = roxmltree::Document::parse(&probe).ok()?;
        let captured = doc.root_element().first_element_child()?;
        if captured.tag_name().namespace() != Some(SML_NS_URI) {
            return None;
        }
        Some(candidate)
    };
    model.preserved_formats_xml = raw_direct_child("formats");
    model.preserved_cf_xml = raw_direct_child("conditionalFormats");
    model.preserved_chart_formats_xml = raw_direct_child("chartFormats");
    let compact_indent = root_el
        .attribute("indent")
        .and_then(|s| s.parse::<u8>().ok())
        .map(|v| v.min(127))
        .unwrap_or(1);
    let multiple_field_filters = !matches!(root_el.attribute("multipleFieldFilters"), Some("0" | "false"));
    let subtotal_hidden_items = matches!(root_el.attribute("subtotalHiddenItems"), Some("1" | "true"));
    let use_custom_lists = !matches!(root_el.attribute("customListSort"), Some("0" | "false"));
    let classic_layout = matches!(root_el.attribute("gridDropZones"), Some("1" | "true"));
    // Excel honors the report option only for OLAP sources. Elsewhere the fields decide, so the
    // option stands for "every field on the axis" and the fields go back to their own setting.
    let axis_option = |name: &str, exts: &mut [AxisFieldExt]| {
        let on = matches!(root_el.attribute(name), Some("1" | "true")) && exts.iter().all(|ext| ext.show_all_items);
        if on {
            exts.iter_mut().for_each(|ext| ext.show_all_items = false);
        }
        on
    };
    let show_empty_rows = axis_option("showEmptyRow", &mut row_ext);
    let show_empty_cols = axis_option("showEmptyCol", &mut col_ext);
    let field_list_sort_az = matches!(root_el.attribute("fieldListSortAscending"), Some("1" | "true"));
    let print_drill = matches!(root_el.attribute("printDrill"), Some("1" | "true"));
    let item_print_titles = matches!(root_el.attribute("itemPrintTitles"), Some("1" | "true"));
    let field_print_titles = matches!(root_el.attribute("fieldPrintTitles"), Some("1" | "true"));
    let enable_drill = !matches!(root_el.attribute("enableDrill"), Some("0" | "false"));
    let (alt_title, alt_desc) = document
        .descendants()
        .find(|n| {
            n.has_tag_name((crate::pivot_parts2::REFRESH_POLICY_NS, "altText"))
                || n.has_tag_name("altText")
        })
        .map(|n| {
            (
                text_attr(n, "title").or_else(|| text_attr(n, "altTextSummary")).unwrap_or_default(),
                text_attr(n, "desc").or_else(|| text_attr(n, "altText")).unwrap_or_default(),
            )
        })
        .unwrap_or_default();
    let solve_order: Vec<(String, i32)> = document
        .descendants()
        .filter(|n| n.has_tag_name((crate::pivot_parts2::REFRESH_POLICY_NS, "entry")))
        .filter_map(|n| {
            let nm = text_attr(n, "name")?;
            let nm = nm.trim();
            let ord = n.attribute("order")?.parse::<i32>().ok()?;
            (!nm.is_empty()).then(|| (nm.to_owned(), ord))
        })
        .collect();
    let mut slicer_filters = std::collections::BTreeMap::new();
    for sf in document
        .descendants()
        .filter(|n| n.has_tag_name((crate::pivot_parts2::REFRESH_POLICY_NS, "sf")))
    {
        if let Some(fld) = sf.attribute("fld").and_then(|s| s.parse::<u32>().ok()) {
            let keys: Vec<String> = sf
                .children()
                .filter(|c| c.has_tag_name((crate::pivot_parts2::REFRESH_POLICY_NS, "k")))
                .filter_map(|c| text_attr(c, "v"))
                .collect();
            if !keys.is_empty() {
                slicer_filters.insert(c1 + fld, keys);
            }
        }
    }
    let mut cell_style_overrides = std::collections::BTreeMap::new();
    if let Some(node) = document.descendants().find(|n| {
        n.has_tag_name((crate::pivot_parts2::REFRESH_POLICY_NS, "styleOverrides"))
    }) && let Some(txt) = node.text()
        && let Ok(entries) = serde_json::from_str::<Vec<(crate::pivot_engine::PivotStyleKey, crate::style::CellStyle)>>(txt)
    {
        for (k, v) in entries {
            cell_style_overrides.insert(k, v);
        }
    }
    model.options = PivotTableOptions {
        page_multiple,
        report_layout,
        data_caption,
        grand_total_caption,
        values_axis,
        values_pos,
        hide_values_row,
        preserve_formatting,
        show_drill,
        show_headers,
        compact_indent,
        page_over_then_down,
        page_wrap,
        multiple_field_filters,
        subtotal_hidden_items,
        use_custom_lists,
        classic_layout,
        show_empty_rows,
        show_empty_cols,
        field_list_sort_az,
        print_drill,
        item_print_titles,
        field_print_titles,
        save_data: cache.save_data,
        enable_drill,
        missing_items_limit: cache.missing_items_limit,
        alt_title,
        alt_desc,
        solve_order,
        page_groups,
        source_fields: cache.fields.iter().take(n_src_cols).map(|(name, _, _)| name.clone()).collect(),
        slicer_filters,
        cell_style_overrides,
        merge_labels: matches!(root_el.attribute("mergeItem"), Some("1" | "true")),
        repeat_labels: document.descendants().any(|n| n.has_tag_name(("http://schemas.microsoft.com/office/spreadsheetml/2009/9/main", "pivotTableDefinition"))
            && matches!(n.attribute("fillDownLabelsDefault"), Some("1" | "true")))
            && row_ext.iter().chain(&col_ext).all(|f| f.repeat_labels),
        row_grand_totals: row_grand,
        col_grand_totals: col_grand,
        subtotal_pos: if !has_any_subtotal {
            SubtotalPos::Off
        } else if report_layout != ReportLayout::Tabular && !row_field_ids.iter().copied()
            .filter_map(|i| usize::try_from(i).ok().and_then(|i| native_fields.get(i)))
            .any(|f| matches!(f.attribute("subtotalTop"), Some("0" | "false"))) {
            SubtotalPos::Top
        } else {
            SubtotalPos::Bottom
        },
        empty_cell_text: if matches!(document.root_element().attribute("showMissing"), Some("0" | "false")) { String::new() } else { empty_caption },
        error_cell_text: matches!(document.root_element().attribute("showError"), Some("1" | "true"))
            .then(|| text_attr(document.root_element(), "errorCaption").unwrap_or_default()),
        autofit_cols: !matches!(document.root_element().attribute("useAutoFormatting"), Some("0" | "false")),
        style_theme,
        style_name,
        show_row_headers,
        show_col_headers,
        show_last_column,
        banded_rows,
        banded_cols,
        row_ext,
        col_ext,
        val_ext,
        calc_fields,
        calc_items,
        refresh_on_load: cache.refresh_on_load,
        auto_refresh: refresh_policy.is_some_and(|n| n.attribute("onSourceEdit") == Some("1")),
        source_whole_columns: cache.whole_columns,
        auto_expand_source: refresh_policy.is_some_and(|n| n.attribute("expandRange") == Some("1")),
        ..PivotTableOptions::default()
    };
    model.ensure_ext_synced();
    if let Some(source) = wb.sheets.iter().find(|s| s.name == model.source_sheet) {
        model.source_sheet_id = Some(source.identity);
        model.last_source_rev = source.cell_revision();
        let reference = date_snapshot.and_then(|(a, b)| (a < b).then_some(a));
        model.last_meta = crate::formula::with_date_system(wb.date_system, || {
            crate::pivot_engine::compute_table_inner(source, Some(&wb.styles), &model, reference).meta
        });
    }

    // 无论源表是否命中、缓存行数是否与现算一致，都以 OOXML `<location>` / `<rowItems>` / `<colItems>`
    // 对齐导入透视表的渲染元数据与筛选按钮坐标，确保打开即与 Excel 一致。
    {
        let meta = &mut model.last_meta;
        meta.anchor = model.anchor;
        meta.rect = model.rect;
        if model.options.merge_labels {
            let (r,c,rr,cc) = model.rect;
            meta.label_merges = wb.sheet(target_sheet).merges.iter()
                .filter(|&&(a,b,e,f)| a >= r && b >= c && e <= rr && f <= cc)
                .map(|&(a,b,e,f)| (a-r,b-c,e-r,f-c)).collect();
        }
        meta.body_cols = body_w as u32;
        meta.page_filter_rows = page_offset;
        meta.page_filter_offsets = page_filter_offsets.clone();
        meta.theme_accent_palette = Some(theme_palette);

        let p_off = page_offset as usize;
        let location = document.descendants().find(|n| n.has_tag_name("location"));
        let xml_first_data_row = loc_first_data_row.or_else(|| {
            location
                .and_then(|l| l.attribute("firstDataRow"))
                .and_then(|s| s.parse::<u32>().ok())
        });
        let xml_first_data_col = loc_first_data_col.or_else(|| {
            location
                .and_then(|l| l.attribute("firstDataCol"))
                .and_then(|s| s.parse::<u32>().ok())
        });

        let mut rows_populated_from_xml = false;
        if let Some(location) = location {
            for (is_rows, ids, attr_name, items_tag) in [
                (true, &row_field_ids, "firstDataRow", "rowItems"),
                (false, &col_field_ids, "firstDataCol", "colItems"),
            ] {
                let Some(offset) = location
                    .attribute(attr_name)
                    .and_then(|s| s.parse::<usize>().ok())
                else {
                    continue;
                };
                let Some(list) = document.descendants().find(|n| n.has_tag_name(items_tag)) else {
                    continue;
                };
                let entries: Vec<_> = list.children().filter(|n| n.has_tag_name("i")).collect();
                let len = if is_rows { body_h } else { body_w };
                if offset + entries.len() != len {
                    continue;
                }
                let mut path = Vec::<String>::new();
                let mut prev_measure = 0usize;
                let xml_values_on_rows = model.options.values_axis == crate::pivot_engine::ValuesAxis::Row
                    && (model.spec.values.len() + model.options.calc_fields.len()) >= 2;
                if is_rows {
                    rows_populated_from_xml = true;
                    meta.row_kinds.resize(p_off + len, PivotRowKind::Header);
                    meta.row_paths_by_grid_row.resize(p_off + len, None);
                    meta.row_value_idx.resize(p_off + len, None);
                    meta.row_indents.resize(p_off + len, 0);
                    for i in 0..p_off {
                        meta.row_kinds[i] = if page_filter_offsets
                            .iter()
                            .any(|&(pr, _, _)| pr == i as u32)
                        {
                            PivotRowKind::PageFilter
                        } else {
                            PivotRowKind::Blank
                        };
                        meta.row_paths_by_grid_row[i] = None;
                        meta.row_value_idx[i] = None;
                        meta.row_indents[i] = 0;
                    }
                    for i in 0..offset {
                        meta.row_kinds[p_off + i] = PivotRowKind::Header;
                        meta.row_paths_by_grid_row[p_off + i] = None;
                        meta.row_value_idx[p_off + i] = None;
                        meta.row_indents[p_off + i] = 0;
                    }
                    meta.header_rows = offset as u32;
                } else {
                    meta.col_paths_by_grid_col.resize(len, None);
                    meta.col_value_idx.resize(len, None);
                    meta.col_is_grand_total.resize(len, false);
                    meta.col_is_subtotal.resize(len, false);
                    meta.row_label_cols = offset as u32;
                }
                for (i, node) in entries.into_iter().enumerate() {
                    let ty = node.attribute("t").unwrap_or("data");
                    let repeat = node
                        .attribute("r")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let real_prefix = ids.iter().take(repeat).filter(|&&id| id >= 0).count();
                    let kept_val = ids.iter().take(repeat).any(|&id| id < 0);
                    path.truncate(real_prefix);
                    let mut measure = node
                        .attribute("i")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(if kept_val { prev_measure } else { 0 });
                    if !ids.is_empty() {
                        for (fid, x) in ids
                            .iter()
                            .skip(repeat)
                            .zip(node.children().filter(|n| n.has_tag_name("x")))
                        {
                            let v = x
                                .attribute("v")
                                .and_then(|s| s.parse::<usize>().ok())
                                .unwrap_or(0);
                            if *fid < 0 {
                                measure = v;
                                continue;
                            }
                            let idx = *fid as usize;
                            let Some(label) = pivot_fields
                                .get(idx)
                                .and_then(|f| f.item_indices.get(v))
                                .copied()
                                .flatten()
                                .and_then(|idx2| if let Some(group) = axis_group(idx) {
                                    let keys = group.keys.get(idx2)?;
                                    keys.iter().find(|key| path.iter().any(|parent| key.strip_prefix(parent)
                                        .is_some_and(|suffix| suffix.starts_with('-')))).or_else(|| keys.first())
                                } else { cache.fields.get(idx)?.1.get(idx2) })
                            else {
                                break;
                            };
                            path.push(label.clone());
                        }
                    }
                    prev_measure = measure;
                    let grand = ty == "grand";
                    let blank = ty == "blank";
                    let subtotal = !matches!(ty, "data" | "grand" | "blank");
                    let p = (!grand && !blank && !path.is_empty()).then(|| path.clone());
                    let total_vals = model.spec.values.len() + model.options.calc_fields.len();
                    if is_rows {
                        let rk = if grand {
                            PivotRowKind::GrandTotal
                        } else if blank {
                            PivotRowKind::Blank
                        } else if subtotal {
                            PivotRowKind::Subtotal(path.len().saturating_sub(1))
                        } else if !path.is_empty() && path.len() < model.spec.rows.len() {
                            let depth = path.len() - 1;
                            let folded = model.options.row_ext.get(depth).is_some_and(|e|
                                e.collapsed_items.iter().any(|k| crate::pivot::member_matches(&path[depth], k)));
                            if folded { PivotRowKind::Subtotal(depth) } else { PivotRowKind::GroupHeader(depth) }
                        } else {
                            PivotRowKind::Detail
                        };
                        meta.row_kinds[p_off + offset + i] = rk;
                        meta.row_paths_by_grid_row[p_off + offset + i] = p;
                        meta.row_value_idx[p_off + offset + i] = (xml_values_on_rows
                            && matches!(rk, PivotRowKind::Detail | PivotRowKind::Subtotal(_) | PivotRowKind::GrandTotal)
                            && measure < total_vals)
                            .then_some(measure);
                    } else {
                        meta.col_paths_by_grid_col[offset + i] = p;
                        meta.col_value_idx[offset + i] = (!xml_values_on_rows && measure < total_vals).then_some(measure);
                        meta.col_is_grand_total[offset + i] = grand;
                        meta.col_is_subtotal[offset + i] = subtotal;
                    }
                }
            }
        }

        // 若 XML 缺少 rowItems 或行数不匹配，按 location 几何兜底填充行语义，保证动态着色不失效
        if !rows_populated_from_xml {
            let hdr_rows = xml_first_data_row
                .filter(|&v| v > 0)
                .unwrap_or_else(|| meta.header_rows.max(1))
                .min(body_h as u32);
            meta.header_rows = hdr_rows;
            if let Some(fdc) = xml_first_data_col {
                meta.row_label_cols = fdc;
            }
            let total_len = p_off + body_h;
            if meta.row_kinds.len() != total_len {
                meta.row_kinds.resize(total_len, PivotRowKind::Detail);
                meta.row_paths_by_grid_row.resize(total_len, None);
                meta.row_indents.resize(total_len, 0);
                for i in 0..p_off {
                    meta.row_kinds[i] = if page_filter_offsets
                        .iter()
                        .any(|&(pr, _, _)| pr == i as u32)
                    {
                        PivotRowKind::PageFilter
                    } else {
                        PivotRowKind::Blank
                    };
                }
                for i in 0..(hdr_rows as usize) {
                    meta.row_kinds[p_off + i] = PivotRowKind::Header;
                }
                for i in (hdr_rows as usize)..body_h {
                    meta.row_kinds[p_off + i] = if row_grand && i + 1 == body_h {
                        PivotRowKind::GrandTotal
                    } else {
                        PivotRowKind::Detail
                    };
                }
            }
        } else if let Some(fdc) = xml_first_data_col
            && meta.row_label_cols == 0
        {
            meta.row_label_cols = fdc;
        }

        // 依据 OOXML `<location>` 实际表头几何 + 工作表单元格文本精确重建筛选下拉按钮，
        // 避免自算表头行数/页筛选偏移与 Excel 实际版面不一致导致按钮漂移。
        meta.filter_buttons.clear();
        if show_drop_downs {
            let body_r0 = body_rect.0;
            let body_c0 = body_rect.1;
            let body_c2 = body_rect.3;
            let hdr_rows = xml_first_data_row
                .filter(|&v| v > 0)
                .unwrap_or_else(|| meta.header_rows.max(1))
                .min(body_h as u32)
                .max(1);
            let first_data_col = xml_first_data_col.unwrap_or(meta.row_label_cols);

            // 1) 页筛选下拉按钮（严格对齐 page_filter_offsets）
            for (fi, &(rel_r, _rel_c1, rel_c2)) in page_filter_offsets.iter().enumerate() {
                let Some(ff) = model.spec.filters.get(fi) else {
                    break;
                };
                meta.filter_buttons.push(PivotFilterButton {
                    row: full_rect.0 + rel_r,
                    col: full_rect.1 + rel_c2,
                    target: PivotFilterTarget::PageFilter(fi),
                    active: !ff.keep.is_empty(),
                    label: field_name_for_col(ff.col),
                });
            }

            // 2) 列字段下拉按钮
            if !model.spec.cols.is_empty() {
                let col_start = (body_c0 + first_data_col).min(body_c2);
                if model.options.report_layout == ReportLayout::Compact {
                    let active = model
                        .options
                        .col_ext
                        .iter()
                        .any(AxisFieldExt::is_filtered);
                    meta.filter_buttons.push(PivotFilterButton {
                        row: body_r0,
                        col: col_start,
                        target: PivotFilterTarget::ColField(0),
                        active,
                        label: field_name_for_col(model.spec.cols[0].col),
                    });
                } else {
                    let mut used_col_pos: Vec<(u32, u32)> = Vec::new();
                    for (di, cf) in model.spec.cols.iter().enumerate() {
                        let fname = field_name_for_col(cf.col);
                        let matched = (body_r0..body_r0 + hdr_rows).find_map(|r| {
                            (col_start..=body_c2).find_map(|c| {
                                (!used_col_pos.contains(&(r, c))
                                    && target_cell_text(r, c).eq_ignore_ascii_case(&fname))
                                .then_some((r, c))
                            })
                        });
                        let pos = matched
                            .unwrap_or((body_r0, (col_start + di as u32).min(body_c2)));
                        if !used_col_pos.contains(&pos) {
                            used_col_pos.push(pos);
                            let active = model
                                .options
                                .col_ext
                                .get(di)
                                .is_some_and(AxisFieldExt::is_filtered);
                            meta.filter_buttons.push(PivotFilterButton {
                                row: pos.0,
                                col: pos.1,
                                target: PivotFilterTarget::ColField(di),
                                active,
                                label: fname,
                            });
                        }
                    }
                }
            }

            // 3) 行字段下拉按钮（位于主体最后一行表头，如 2 行表头时的 Row 6 = A6）
            if !model.spec.rows.is_empty() {
                let row_hdr_row = body_r0 + hdr_rows.saturating_sub(1);
                let row_col_max = (body_c0 + first_data_col.max(1).saturating_sub(1)).min(body_c2);
                if model.options.report_layout == ReportLayout::Compact {
                    let active = model
                        .options
                        .row_ext
                        .iter()
                        .any(AxisFieldExt::is_filtered);
                    meta.filter_buttons.push(PivotFilterButton {
                        row: row_hdr_row,
                        col: body_c0,
                        target: PivotFilterTarget::RowField(0),
                        active,
                        label: field_name_for_col(model.spec.rows[0].col),
                    });
                } else {
                    let mut used_row_pos: Vec<(u32, u32)> = Vec::new();
                    for (ri, rf) in model.spec.rows.iter().enumerate() {
                        let fname = field_name_for_col(rf.col);
                        let matched = (body_r0..body_r0 + hdr_rows).find_map(|r| {
                            (body_c0..=row_col_max).find_map(|c| {
                                (!used_row_pos.contains(&(r, c))
                                    && target_cell_text(r, c).eq_ignore_ascii_case(&fname))
                                .then_some((r, c))
                            })
                        });
                        let pos = matched
                            .unwrap_or((row_hdr_row, (body_c0 + ri as u32).min(row_col_max)));
                        if !used_row_pos.contains(&pos) {
                            used_row_pos.push(pos);
                            let active = model
                                .options
                                .row_ext
                                .get(ri)
                                .is_some_and(AxisFieldExt::is_filtered);
                            meta.filter_buttons.push(PivotFilterButton {
                                row: pos.0,
                                col: pos.1,
                                target: PivotFilterTarget::RowField(ri),
                                active,
                                label: fname,
                            });
                        }
                    }
                }
            }
        }
    }
    if let Some(target_sh) = wb.sheets.get(target_sheet) {
        model.last_meta.record_written_styles(target_sh);
    }
    Some(model)
}

#[cfg(test)]
mod tests {
    use crate::model::{Cell, Sheet, Value, Workbook};
    use crate::pivot::Agg;
    use crate::pivot_engine::{
        compute_table, write_table_styled, PivotStyleTheme, PivotTableModel,
    };
    use crate::pivot_multi::{AxisField, FilterField, PivotLayout, PivotSpec2, ShowAs, ValueField};

    #[test]
    fn pivot_source_and_location_must_fit_the_excel_grid() {
        assert!(super::parse_a1_range("A1:XFD1048576").is_some());
        assert!(super::parse_a1_range("A1:XFE1048576").is_none());
        assert!(super::parse_a1_range("A1:XFD1048577").is_none());
    }

    #[test]
    fn cross_sheet_pivot_saves_to_ooxml_and_reloads_as_live_model() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "数据源".into();
        for (c, h) in ["区域", "渠道", "品类", "金额", "数量"].iter().enumerate() {
            wb.sheets[0].set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
        }
        let rows = [
            ("华东", "线上", "手机", 100.0, 2.0),
            ("华东", "线下", "电脑", 300.0, 3.0),
            ("华北", "线上", "手机", 500.0, 5.0),
            ("华南", "线上", "平板", 80.0, 1.0),
        ];
        for (i, (reg, ch, cat, amt, qty)) in rows.into_iter().enumerate() {
            let r = i as u32 + 1;
            wb.sheets[0].set(r, 0, Cell { value: Value::Text(reg.into()), formula: None });
            wb.sheets[0].set(r, 1, Cell { value: Value::Text(ch.into()), formula: None });
            wb.sheets[0].set(r, 2, Cell { value: Value::Text(cat.into()), formula: None });
            wb.sheets[0].set(r, 3, Cell { value: Value::Number(amt), formula: None });
            wb.sheets[0].set(r, 4, Cell { value: Value::Number(qty), formula: None });
        }
        wb.sheets.push(Sheet::new("透视报表"));

        let spec = PivotSpec2 {
            source: (0, 0, 4, 4),
            rows: vec![AxisField::plain(0)],
            cols: vec![AxisField::plain(2)],
            values: vec![ValueField {
                col: 3,
                agg: Agg::Sum,
                label: Some("销售额".into()),
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![FilterField {
                col: 1,
                keep: vec!["线上".into()],
            }],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new(
            "销售透视".into(),
            "数据源".into(),
            Some(wb.sheets[0].identity),
            1,
            (1, 0),
            spec,
        );
        model.options.style_theme = PivotStyleTheme::Green;
        model.options.row_ext[0].hidden_items.push("华南".into());
        model.options.calc_fields.push(("单价".into(), "金额/数量".into()));

        let computed = compute_table(&wb.sheets[0], &model);
        let rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, (1, 0), &computed, &model);
        model.rect = rect;
        model.last_meta = computed.meta;
        wb.pivots.push(model);

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cross_pivot.xlsx");
        crate::xlsx::save_atomic(&path, &wb).unwrap();

        let reloaded = crate::xlsx::load(&path).unwrap();
        assert_eq!(reloaded.pivots.len(), 1, "重开文件应自动还原透视表对象");
        let p = &reloaded.pivots[0];
        assert_eq!(p.name, "销售透视");
        assert_eq!(p.source_sheet, "数据源");
        assert_eq!(p.target_sheet, 1);
        assert_eq!(p.spec.source, (0, 0, 4, 4));
        assert_eq!(p.spec.rows.len(), 1);
        assert_eq!(p.spec.cols.len(), 1);
        assert_eq!(p.spec.filters.len(), 1);
        assert_eq!(p.spec.filters[0].keep, vec!["线上".to_string()]);
        assert!(p.options.row_ext[0].hidden_items.contains(&"华南".to_string()));
        assert_eq!(p.options.style_theme, PivotStyleTheme::Green);
        assert_eq!(p.options.calc_fields.len(), 1);
        assert_eq!(p.options.calc_fields[0].0, "单价");
        assert!(!p.modified, "刚加载未修改的透视表 modified 应为 false");
        // 验证回环加载后锚点、页筛选与两行表头筛选按钮位置精确保持一致
        assert_eq!(p.anchor, (1, 0), "带页筛选的透视表锚点应回到页筛选首行 A2");
        assert_eq!(p.last_meta.page_filter_rows, 2);
        assert_eq!(p.last_meta.header_rows, 3, "1 列字段 + 2 值字段（含计算字段）应为 3 行表头");
    }

    fn write_minimal_excel_pivot_xlsx(
        path: &std::path::Path,
        style_info_xml: &str,
        pt_extra_attrs: &str,
        location_xml: &str,
        page_fields_xml: &str,
    ) {
        use std::io::Write;
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();

        let entries: &[(&str, String)] = &[
            (
                "[Content_Types].xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/>
  <Override PartName="/xl/theme/theme1.xml" ContentType="application/vnd.openxmlformats-officedocument.theme+xml"/>
  <Override PartName="/xl/pivotTables/pivotTable1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.pivotTable+xml"/>
  <Override PartName="/xl/pivotCache/pivotCacheDefinition1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheDefinition+xml"/>
  <Override PartName="/xl/pivotCache/pivotCacheRecords1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheRecords+xml"/>
</Types>"#.into(),
            ),
            (
                "_rels/.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#.into(),
            ),
            (
                "xl/workbook.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="纯翻单查询表" sheetId="1" r:id="rId1"/>
    <sheet name="源数据" sheetId="2" r:id="rId2"/>
  </sheets>
  <pivotCaches><pivotCache cacheId="0" r:id="rId5"/></pivotCaches>
</workbook>"#.into(),
            ),
            (
                "xl/_rels/workbook.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
  <Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
  <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme" Target="theme/theme1.xml"/>
  <Relationship Id="rId5" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheDefinition" Target="pivotCache/pivotCacheDefinition1.xml"/>
</Relationships>"#.into(),
            ),
            (
                "xl/theme/theme1.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="Office">
  <a:themeElements>
    <a:clrScheme name="Office">
      <a:dk1><a:sysClr val="windowText" lastClr="000000"/></a:dk1>
      <a:lt1><a:sysClr val="window" lastClr="FFFFFF"/></a:lt1>
      <a:dk2><a:srgbClr val="1F497D"/></a:dk2>
      <a:lt2><a:srgbClr val="EEECE1"/></a:lt2>
      <a:accent1><a:srgbClr val="4F81BD"/></a:accent1>
      <a:accent2><a:srgbClr val="C0504D"/></a:accent2>
      <a:accent3><a:srgbClr val="9BBB59"/></a:accent3>
      <a:accent4><a:srgbClr val="8064A2"/></a:accent4>
      <a:accent5><a:srgbClr val="4BACC6"/></a:accent5>
      <a:accent6><a:srgbClr val="F79646"/></a:accent6>
      <a:hlink><a:srgbClr val="0000FF"/></a:hlink>
      <a:folHlink><a:srgbClr val="800080"/></a:folHlink>
    </a:clrScheme>
  </a:themeElements>
</a:theme>"#.into(),
            ),
            (
                "xl/styles.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <fonts count="1"><font><sz val="11"/><name val="宋体"/></font></fonts>
  <fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>
  <borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>
  <cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>
  <cellXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/></cellXfs>
  <tableStyles count="0" defaultTableStyle="TableStyleMedium2" defaultPivotStyle="PivotStyleLight16"/>
</styleSheet>"#.into(),
            ),
            (
                "xl/worksheets/_rels/sheet1.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotTable" Target="../pivotTables/pivotTable1.xml"/>
</Relationships>"#.into(),
            ),
            // 关键：模拟真实 Excel/WPS，sheet1.xml 所有单元格均无 s="..." 属性，且 C5 单元格缺省空白
            (
                "xl/worksheets/sheet1.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <dimension ref="A2:C8"/>
  <sheetData>
    <row r="2"><c r="A2" t="inlineStr"><is><t>日期</t></is></c><c r="B2" t="inlineStr"><is><t>(多项)</t></is></c></row>
    <row r="3"><c r="A3" t="inlineStr"><is><t>设计师</t></is></c><c r="B3" t="inlineStr"><is><t>(全部)</t></is></c></row>
    <row r="5"><c r="A5" t="inlineStr"><is><t>计数项:下单情况</t></is></c><c r="B5" t="inlineStr"><is><t>下单情况</t></is></c></row>
    <row r="6"><c r="A6" t="inlineStr"><is><t>关联编号</t></is></c><c r="B6" t="inlineStr"><is><t>翻单</t></is></c><c r="C6" t="inlineStr"><is><t>总计</t></is></c></row>
    <row r="7"><c r="A7" t="inlineStr"><is><t>YF16412</t></is></c><c r="B7"><v>2</v></c><c r="C7"><v>2</v></c></row>
    <row r="8"><c r="A8" t="inlineStr"><is><t>总计</t></is></c><c r="B8"><v>2</v></c><c r="C8"><v>2</v></c></row>
  </sheetData>
</worksheet>"#.into(),
            ),
            (
                "xl/worksheets/sheet2.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <dimension ref="A1:D4"/>
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>关联编号</t></is></c><c r="B1" t="inlineStr"><is><t>设计师</t></is></c><c r="C1" t="inlineStr"><is><t>下单情况</t></is></c><c r="D1" t="inlineStr"><is><t>日期</t></is></c></row>
    <row r="2"><c r="A2" t="inlineStr"><is><t>YF16412</t></is></c><c r="B2" t="inlineStr"><is><t>张三</t></is></c><c r="C2" t="inlineStr"><is><t>翻单</t></is></c><c r="D2" t="inlineStr"><is><t>2025-05</t></is></c></row>
    <row r="3"><c r="A3" t="inlineStr"><is><t>YF16412</t></is></c><c r="B3" t="inlineStr"><is><t>李四</t></is></c><c r="C3" t="inlineStr"><is><t>翻单</t></is></c><c r="D3" t="inlineStr"><is><t>2025-05</t></is></c></row>
    <row r="4"><c r="A4" t="inlineStr"><is><t>OTHER01</t></is></c><c r="B4" t="inlineStr"><is><t>张三</t></is></c><c r="C4" t="inlineStr"><is><t>首单</t></is></c><c r="D4" t="inlineStr"><is><t>2025-04</t></is></c></row>
  </sheetData>
</worksheet>"#.into(),
            ),
            (
                "xl/pivotTables/_rels/pivotTable1.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheDefinition" Target="../pivotCache/pivotCacheDefinition1.xml"/>
</Relationships>"#.into(),
            ),
            (
                "xl/pivotCache/_rels/pivotCacheDefinition1.xml.rels",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/pivotCacheRecords" Target="pivotCacheRecords1.xml"/>
</Relationships>"#.into(),
            ),
            (
                "xl/pivotCache/pivotCacheDefinition1.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<pivotCacheDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" r:id="rId1" createdVersion="5" refreshedVersion="5" minRefreshableVersion="3" recordCount="3">
  <cacheSource type="worksheet"><worksheetSource ref="A1:D4" sheet="源数据"/></cacheSource>
  <cacheFields count="4">
    <cacheField name="关联编号" numFmtId="0"><sharedItems count="2"><s v="YF16412"/><s v="OTHER01"/></sharedItems></cacheField>
    <cacheField name="设计师" numFmtId="0"><sharedItems count="2"><s v="张三"/><s v="李四"/></sharedItems></cacheField>
    <cacheField name="下单情况" numFmtId="0"><sharedItems count="2"><s v="翻单"/><s v="首单"/></sharedItems></cacheField>
    <cacheField name="日期" numFmtId="0"><sharedItems count="2"><s v="2025-05"/><s v="2025-04"/></sharedItems></cacheField>
  </cacheFields>
</pivotCacheDefinition>"#.into(),
            ),
            (
                "xl/pivotCache/pivotCacheRecords1.xml",
                r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<pivotCacheRecords xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="3">
  <r><x v="0"/><x v="0"/><x v="0"/><x v="0"/></r>
  <r><x v="0"/><x v="1"/><x v="0"/><x v="0"/></r>
  <r><x v="1"/><x v="0"/><x v="1"/><x v="1"/></r>
</pivotCacheRecords>"#.into(),
            ),
            (
                "xl/pivotTables/pivotTable1.xml",
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<pivotTableDefinition xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" name="数据透视表1" cacheId="0" compact="0" outline="1" compactData="0" outlineData="1"{pt_extra_attrs}>
  {location_xml}
  <pivotFields count="4">
    <pivotField axis="axisRow" compact="0" showAll="0"><items count="3"><item x="0"/><item h="1" x="1"/><item t="default"/></items></pivotField>
    <pivotField axis="axisPage" compact="0" showAll="0"><items count="3"><item x="0"/><item x="1"/><item t="default"/></items></pivotField>
    <pivotField axis="axisCol" dataField="1" compact="0" showAll="0"><items count="3"><item x="0"/><item h="1" x="1"/><item t="default"/></items></pivotField>
    <pivotField axis="axisPage" compact="0" showAll="0"><items count="3"><item x="0"/><item h="1" x="1"/><item t="default"/></items></pivotField>
  </pivotFields>
  <rowFields count="1"><field x="0"/></rowFields>
  <rowItems count="2"><i><x v="0"/></i><i t="grand"><x/></i></rowItems>
  <colFields count="1"><field x="2"/></colFields>
  <colItems count="2"><i><x v="0"/></i><i t="grand"><x/></i></colItems>
  {page_fields_xml}
  <dataFields count="1"><dataField name="计数项:下单情况" fld="2" subtotal="count" baseField="0" baseItem="0"/></dataFields>
  {style_info_xml}
</pivotTableDefinition>"#
                ),
            ),
        ];

        for (name, body) in entries {
            zip.start_file(*name, opts).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn excel_imported_pivot_page_filters_two_row_header_buttons_and_dynamic_style() {
        use crate::pivot_engine::{PivotFilterTarget, PivotRowKind};
        use crate::style::BorderSide;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("excel_pivot_light16.xlsx");
        write_minimal_excel_pivot_xlsx(
            &path,
            r#"<pivotTableStyleInfo name="PivotStyleLight16" showRowHeaders="1" showColHeaders="1" showLastColumn="1"/>"#,
            "",
            r#"<location ref="A5:C8" firstHeaderRow="1" firstDataRow="2" firstDataCol="1" rowPageCount="2" colPageCount="1"/>"#,
            r#"<pageFields count="2"><pageField fld="3"/><pageField fld="1"/></pageFields>"#,
        );

        let wb = crate::xlsx::load(&path).unwrap();
        assert_eq!(wb.pivots.len(), 1);
        let p = &wb.pivots[0];

        // 1. 锚点与全区应回溯包含上方页筛选区 A2:B3 + 空行 Row 4
        assert_eq!(p.anchor, (1, 0), "锚点应为 A2");
        assert_eq!(p.rect, (1, 0, 7, 2), "全区应为 A2:C8");
        assert_eq!(p.last_meta.page_filter_rows, 3);
        assert_eq!(p.last_meta.header_rows, 2);
        assert_eq!(p.last_meta.row_label_cols, 1);
        assert_eq!(
            p.last_meta.row_kinds,
            vec![
                PivotRowKind::PageFilter, // Row 2
                PivotRowKind::PageFilter, // Row 3
                PivotRowKind::Blank,      // Row 4
                PivotRowKind::Header,     // Row 5
                PivotRowKind::Header,     // Row 6
                PivotRowKind::Detail,     // Row 7
                PivotRowKind::GrandTotal, // Row 8
            ]
        );

        // 2. 四个筛选下拉按钮必须与 Excel 完全逐格对齐（B2、B3、B5、A6）
        let btns: Vec<(u32, u32, PivotFilterTarget, bool)> = p
            .last_meta
            .filter_buttons
            .iter()
            .map(|b| (b.row, b.col, b.target, b.active))
            .collect();
        assert_eq!(
            btns,
            vec![
                (1, 1, PivotFilterTarget::PageFilter(0), true),  // B2: 日期（已筛选）
                (2, 1, PivotFilterTarget::PageFilter(1), false), // B3: 设计师（全部）
                (4, 1, PivotFilterTarget::ColField(0), true),    // B5: 下单情况（已筛选）
                (5, 0, PivotFilterTarget::RowField(0), true),    // A6: 关联编号（已筛选）
            ]
        );

        // 3. 动态样式必须精确还原 Office 主题 #4F81BD 的 PivotStyleLight16（#DCE6F2 底色 + #95B3D7 细边框 + 表头/总计加粗）
        let expected_fill = crate::style_theme::tint_rgb([0x4F, 0x81, 0xBD], 0.8);
        let expected_border = crate::style_theme::tint_rgb([0x4F, 0x81, 0xBD], 0.4);
        assert_eq!(p.options.style_name.as_deref(), Some("PivotStyleLight16"));

        // 页筛选区 A2:B3 有浅蓝底色、不加粗，仅末行 A3:B3 有底边框；右侧 C2/C3 无填充
        for (r, c, has_bottom) in [(1, 0, false), (1, 1, false), (2, 0, true), (2, 1, true)] {
            let v = p.render_cell_style(r, c).expect("页筛选格应有样式");
            assert_eq!(v.fill, Some(expected_fill));
            assert!(!v.bold);
            assert_eq!(
                v.borders[BorderSide::Bottom.idx()].map(|b| (b.style, b.color)),
                has_bottom.then_some((1, expected_border))
            );
        }
        assert_eq!(p.render_cell_style(1, 2), None, "C2 不属于页筛选区");
        assert_eq!(p.render_cell_style(2, 2), None, "C3 不属于页筛选区");
        assert_eq!(p.render_cell_style(3, 0), None, "第 4 行空行不应着色");

        // 表头区 A5:C6（含空单元格 C5）有浅蓝底色 + 加粗，末行 A6:C6 有底边框
        for r in [4u32, 5] {
            for c in 0..=2u32 {
                let v = p.render_cell_style(r, c).expect("表头格应有样式");
                assert_eq!(v.fill, Some(expected_fill));
                assert!(v.bold);
                assert_eq!(
                    v.borders[BorderSide::Bottom.idx()].map(|b| (b.style, b.color)),
                    (r == 5).then_some((1, expected_border))
                );
            }
        }
        // 明细行 A7:C7（showRowStripes 关闭）保持白底常规体
        for c in 0..=2u32 {
            assert_eq!(p.render_cell_style(6, c), None);
        }
        // 总计行 A8:C8 有浅蓝底色 + 加粗 + 顶边框
        for c in 0..=2u32 {
            let v = p.render_cell_style(7, c).expect("总计行应有样式");
            assert_eq!(v.fill, Some(expected_fill));
            assert!(v.bold);
            assert_eq!(
                v.borders[BorderSide::Top.idx()].map(|b| (b.style, b.color)),
                Some((1, expected_border))
            );
        }

        // 4. 打印/显示统一视图（display::view_at）对空表头 C5 与总计行 A8 也应生效
        let c5_view = crate::display::view_at(&wb, wb.sheet(0), 4, 2, None).expect("空表头 C5 也应有动态样式视图");
        assert_eq!(c5_view.fill, Some(expected_fill));
        let a8_view = crate::display::view_at(&wb, wb.sheet(0), 7, 0, None).unwrap();
        assert_eq!(a8_view.fill, Some(expected_fill));
        assert!(a8_view.bold);
        // F53: the view carries the pivot fallback borders resolved in the same scan, and the
        // print path (explicit sheet index) resolves exactly the same visual as the public path.
        assert_eq!(a8_view.pivot_borders, p.render_cell_style(7, 0).unwrap().borders);
        for (r, c) in [(4u32, 2u32), (7, 0), (5, 1), (6, 0), (2, 1)] {
            let public = crate::display::view_at(&wb, wb.sheet(0), r, c, None);
            let print = crate::display::view_with_merge(
                &wb, wb.sheet(0), r, c, None, None, None,
                crate::display::merge_span(wb.sheet(0), r, c),
                crate::display::pivot_visual_at(&wb, Some(0), r, c),
            );
            assert_eq!(public, print, "print and public pivot views must match at ({r},{c})");
        }
        assert_eq!(crate::display::pivot_visual_at(&wb, Some(1), 7, 0), None, "other sheet has no pivot visual");

        // 5. 引擎自身重算（compute_table）也应保持单值 2 行表头，刷新后按钮不漂移
        let recomputed = compute_table(wb.sheet(1), p);
        assert_eq!(recomputed.grid.headers.len(), 2, "1 列字段 + 1 值字段重算后应为 2 行表头");
        assert_eq!(recomputed.grid.headers[0][0], "计数项:下单情况");
        assert_eq!(recomputed.grid.headers[0][1], "下单情况");
        assert_eq!(recomputed.grid.headers[1][0], "关联编号");
        assert_eq!(recomputed.grid.headers[1][1], "翻单");
        assert_eq!(recomputed.grid.headers[1][2], "总计");
        let recomputed_btns: Vec<(u32, u32, PivotFilterTarget, bool)> = recomputed
            .meta
            .filter_buttons
            .iter()
            .map(|b| (b.row, b.col, b.target, b.active))
            .collect();
        assert_eq!(recomputed_btns, btns, "刷新重算后的筛选按钮位置必须与打开导入态完全一致");

        // 6. 标脏保存后应写出标准 OOXML location（含 rowPageCount 且 ref 仅指向主体 A5:C8）并无损重开
        let mut wb2 = wb.clone();
        wb2.pivots[0].modified = true;
        let out_path = tmp.path().join("resaved_excel_pivot.xlsx");
        crate::xlsx::save_atomic(&out_path, &wb2).unwrap();
        let saved_xml = String::from_utf8(
            crate::fixups::read_part(&out_path, "xl/pivotTables/pivotTable1.xml").unwrap(),
        )
        .unwrap();
        assert!(saved_xml.contains(r#"ref="A5:C8""#), "保存的 location ref 应指向主体 A5:C8：{saved_xml}");
        assert!(saved_xml.contains(r#"rowPageCount="2""#), "应写出 rowPageCount=2：{saved_xml}");
        assert!(saved_xml.contains(r#"name="PivotStyleLight16""#), "应保留原样式名：{saved_xml}");
        let reopened = crate::xlsx::load(&out_path).unwrap();
        let rp = &reopened.pivots[0];
        assert_eq!(rp.anchor, (1, 0));
        assert_eq!(rp.rect, (1, 0, 7, 2));
        let reopened_btns: Vec<(u32, u32, PivotFilterTarget, bool)> = rp
            .last_meta
            .filter_buttons
            .iter()
            .map(|b| (b.row, b.col, b.target, b.active))
            .collect();
        assert_eq!(reopened_btns, btns);
    }

    #[test]
    fn excel_pivot_none_style_medium_dark_styles_and_hidden_dropdowns() {
        let tmp = tempfile::tempdir().unwrap();

        // A. Excel「无样式」（pivotTableStyleInfo 无 name 属性）+ showDropDowns="0"
        let p_none = tmp.path().join("none_style.xlsx");
        write_minimal_excel_pivot_xlsx(
            &p_none,
            r#"<pivotTableStyleInfo showRowHeaders="1" showColHeaders="1"/>"#,
            r#" showDropDowns="0""#,
            r#"<location ref="A5:C8" firstHeaderRow="1" firstDataRow="2" firstDataCol="1" rowPageCount="2" colPageCount="1"/>"#,
            r#"<pageFields count="2"><pageField fld="3"/><pageField fld="1"/></pageFields>"#,
        );
        let wb_none = crate::xlsx::load(&p_none).unwrap();
        assert_eq!(wb_none.pivots[0].render_cell_style(4, 0), None, "无样式透视表不应强加底色");
        assert!(wb_none.pivots[0].last_meta.filter_buttons.is_empty(), "showDropDowns=0 时不应画筛选按钮");

        // B. Medium 样式（深色表头配白字）+ 横向排布页筛选（rowPageCount=1, colPageCount=2）
        let p_med = tmp.path().join("medium_style.xlsx");
        write_minimal_excel_pivot_xlsx(
            &p_med,
            r#"<pivotTableStyleInfo name="PivotStyleMedium2" showRowHeaders="1" showColHeaders="1" showRowStripes="1" showLastColumn="1"/>"#,
            r#" pageOverThenDown="1""#,
            r#"<location ref="A4:C7" firstHeaderRow="1" firstDataRow="2" firstDataCol="1" rowPageCount="1" colPageCount="2"/>"#,
            r#"<pageFields count="2"><pageField fld="3"/><pageField fld="1"/></pageFields>"#,
        );
        let wb_med = crate::xlsx::load(&p_med).unwrap();
        let pm = &wb_med.pivots[0];
        assert_eq!(pm.anchor, (1, 0), "rowPageCount=1 + 空行=2 -> 从 A4 回溯到 A2");
        let hdr = pm.render_cell_style(3, 0).expect("Medium2 表头应有深蓝填充");
        assert_eq!(hdr.fill, Some([0x4F, 0x81, 0xBD]));
        assert_eq!(hdr.fg, Some([255, 255, 255]));
        assert!(hdr.bold);
        // 两个横向页筛选按钮分别落在 B2 (r=1,c=1) 与 E2 (r=1,c=4)
        let page_btns: Vec<(u32, u32)> = pm
            .last_meta
            .filter_buttons
            .iter()
            .filter(|b| matches!(b.target, crate::pivot_engine::PivotFilterTarget::PageFilter(_)))
            .map(|b| (b.row, b.col))
            .collect();
        assert_eq!(page_btns, vec![(1, 1), (1, 4)]);
    }

    #[test]
    fn audit_ooxml_roundtrip_subtotals_outline_default_label_rename_undo_and_delete_source_save() {
        use crate::model::{Cell, Sheet, Value, Workbook};
        use crate::pivot::Agg;
        use crate::pivot_engine::{compute_table, write_table_styled, PivotTableModel, ReportLayout};
        use crate::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
        use crate::structural::{apply_structural_wb, Structural};
        use crate::tx::{SheetTabIntent, TxIntent, WorkbookTx};
        use crate::undo::UndoStack;

        let tmp = tempfile::tempdir().unwrap();
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "数据".into();
        {
            let sh = wb.sheet_mut(0);
            for (c, h) in ["区域", "品类", "金额"].iter().enumerate() {
                sh.set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
            }
            for (i, &(r, c, a)) in [("华东", "手机", 100.0), ("华东", "电脑", 200.0), ("华北", "手机", 300.0)].iter().enumerate() {
                let row = i as u32 + 1;
                sh.set(row, 0, Cell { value: Value::Text(r.into()), formula: None });
                sh.set(row, 1, Cell { value: Value::Text(c.into()), formula: None });
                sh.set(row, 2, Cell { value: Value::Number(a), formula: None });
            }
        }
        wb.sheets.push(Sheet::new("透视页"));

        let spec = PivotSpec2 {
            source: (0, 0, 3, 2),
            rows: vec![AxisField::plain(0), AxisField::plain(1)],
            cols: vec![],
            values: vec![ValueField {
                col: 2,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: vec![],
            layout: PivotLayout::default(),
        };
        let mut model = PivotTableModel::new(
            "大纲透视".into(),
            "数据".into(),
            Some(wb.sheets[0].identity),
            1,
            (1, 0),
            spec,
        );
        model.options.report_layout = ReportLayout::Outline;
        let comp = compute_table(&wb.sheets[0], &model);
        let rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, (1, 0), &comp, &model);
        model.rect = rect;
        model.last_meta = comp.meta;
        model.last_meta.rect = rect;
        wb.pivots.push(model);

        // 1) 保存并校验 XML：小计行 <i t="default"> 仅输出 1 个 <x v="..."/>，不得补写多余 <x/>
        let path = tmp.path().join("outline_subtotals.xlsx");
        crate::xlsx::save(&path, &wb).unwrap();
        let pt_xml = String::from_utf8(
            crate::fixups::read_part(&path, "xl/pivotTables/pivotTable1.xml").unwrap(),
        )
        .unwrap();
        assert!(
            !pt_xml.contains(r#"t="default"><x v="0"/><x/>"#)
                && !pt_xml.contains(r#"t="default"><x v="1"/><x/>"#),
            "1 级小计项不应写出多余的尾随 <x/>：{pt_xml}"
        );

        // 2) 重载后：ReportLayout::Outline 保留、默认汇总标签不写死（label == None）
        let mut reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.pivots.len(), 1);
        assert_eq!(reopened.pivots[0].options.report_layout, ReportLayout::Outline);
        assert_eq!(reopened.pivots[0].spec.values[0].label, None, "自动默认标题不应被冻结进自定义 label");

        // 3) 重命名源工作表 + Ctrl+Z 撤销：source_sheet 必须同步回退
        let mut undo = UndoStack::new();
        let c_ren = WorkbookTx::execute(
            &mut reopened,
            TxIntent::from_sheet_tab(SheetTabIntent::Rename {
                index: 0,
                name: "源明细".into(),
            }),
            (0, 0, 0),
        )
        .unwrap();
        undo.push_tx(c_ren);
        assert_eq!(reopened.pivots[0].source_sheet, "源明细");
        undo.undo_workbook(&mut reopened, |_, _, _, _| true).unwrap();
        assert_eq!(reopened.pivots[0].source_sheet, "数据", "撤销工作表重命名后透视表 source_sheet 应回退");

        // 4) 在透视表上方插入 2 行 + 左侧插入 1 列：覆盖层按钮与数据条列号同步平移
        let orig_flt: Vec<(u32, u32)> = reopened.pivots[0].last_meta.filter_buttons.iter().map(|b| (b.row, b.col)).collect();
        apply_structural_wb(&mut reopened, 1, &Structural::InsertRows { at: 0, n: 2 });
        apply_structural_wb(&mut reopened, 1, &Structural::InsertCols { at: 0, n: 1 });
        let shifted_flt: Vec<(u32, u32)> = reopened.pivots[0].last_meta.filter_buttons.iter().map(|b| (b.row, b.col)).collect();
        let expected_flt: Vec<(u32, u32)> = orig_flt.into_iter().map(|(r, c)| (r + 2, c + 1)).collect();
        assert_eq!(shifted_flt, expected_flt, "行列插入后透视表筛选按钮坐标应同步平移");

        // 5) 删除源工作表后，工作簿仍可安全保存（不阻断 Ctrl+S）
        reopened.pivots[0].modified = true;
        assert!(crate::sheet_ops::delete_sheet(&mut reopened, 0));
        let path_after_del = tmp.path().join("after_delete_source_sheet.xlsx");
        crate::xlsx::save(&path_after_del, &reopened).expect("删除透视表源表后工作簿保存不得失败");
    }
}
