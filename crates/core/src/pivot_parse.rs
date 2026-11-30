//! 从 `.xlsx` 包内解析既有的 `xl/pivotTables/pivotTable*.xml` 与 `xl/pivotCache/pivotCacheDefinition*.xml`，
//! 还原为 CELLAN 原生可交互、可编辑、可刷新、可下钻的 [`PivotTableModel`]。
//!
//! 兼容 Excel、WPS 以及 CELLAN 自身保存的数据透视表；解析容错，单个不支持的高级特性不会阻断打开。

use crate::model::Workbook;
use crate::pivot::Agg;
use crate::pivot_engine::{
    compute_table, AxisFieldExt, FieldSortMode, PivotStyleTheme, PivotTableModel, PivotTableOptions,
    ReportLayout, SubtotalPos, ValueFieldExt,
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
        .map(|a| crate::model::xml_unescape(&a.value))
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
    let mut entry = zip.by_name(name).ok()?;
    let mut buf = Vec::new();
    entry.read_to_end(&mut buf).ok()?;
    Some(buf)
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

#[derive(Clone)]
struct ParsedCache {
    source_sheet: String,
    source_name: Option<String>,
    source_rect: (u32, u32, u32, u32),
    /// 每个缓存字段的 (名称, sharedItems 字符串表, 可选公式)
    fields: Vec<(String, Vec<String>, Option<String>)>,
}

fn parse_cache_def(xml: &[u8], wb: &Workbook) -> Option<ParsedCache> {
    let mut reader = Reader::from_reader(xml);
    let mut source_sheet = String::new();
    let mut source_name = None;
    let mut source_rect: Option<(u32, u32, u32, u32)> = None;
    let mut fields: Vec<(String, Vec<String>, Option<String>)> = Vec::new();
    let mut in_shared = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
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
                        source_rect = parse_a1_range(&rf);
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
                        source_rect = parse_a1_range(&rf);
                    }
                }
                "cacheField" => {
                    let name = attr(&e, "name").unwrap_or_default();
                    let formula = attr(&e, "formula");
                    fields.push((name, Vec::new(), formula));
                }
                "s" | "n" | "d" | "b" if in_shared => {
                    if let Some((_, items, _)) = fields.last_mut() {
                        let mut v = attr(&e, "v").unwrap_or_default();
                        if e.local_name().as_ref() == "d"
                            && let Some((y, m, d)) = crate::pivot::parse_date_ymd(
                                &crate::model::Value::Text(v.as_str().into()),
                            )
                            && let Some(serial) =
                                crate::formula::date_to_serial_in(wb.date_system, y, m, d)
                        {
                            v = crate::model::format_number(serial);
                        }

                        items.push(v);
                    }
                }
                "m" if in_shared => {
                    if let Some((_, items, _)) = fields.last_mut() {
                        items.push("(空白)".into());
                    }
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
        if let Some((sheet, table)) = wb.sheets.iter().find_map(|sh| {
            sh.tables
                .iter()
                .find(|t| {
                    t.name.eq_ignore_ascii_case(&name) || t.display.eq_ignore_ascii_case(&name)
                })
                .map(|t| (sh, t))
        }) {
            source_sheet = sheet.name.clone();
            let (r, c, r2, c2) = table.range;
            source_rect = Some((r, c, r2.saturating_sub(u32::from(table.totals_row)), c2));
        } else if let Some((_, scope, definition)) = wb.names.iter().find(|(n, scope, _)| {
            n.eq_ignore_ascii_case(&name)
                && scope.is_none_or(|i| {
                    wb.sheets.get(i).is_some_and(|sh| {
                        source_sheet.is_empty() || sh.name.eq_ignore_ascii_case(&source_sheet)
                    })
                })
        }) {
            let definition = definition.trim().trim_start_matches('=');
            if let Some((sheet, range)) = definition.rsplit_once('!') {
                source_sheet = sheet.trim_matches('\'').replace("''", "'");
                source_rect = parse_a1_range(range);
            } else if let Some(si) = scope {
                source_sheet = wb.sheets.get(*si)?.name.clone();
                source_rect = parse_a1_range(definition);
            }
        }
    }
    let rect = source_rect?;
    if source_sheet.is_empty() {
        return None;
    }
    Some(ParsedCache {
        source_sheet,
        source_name,
        source_rect: rect,
        fields,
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

pub(crate) fn load_all_from_zip<R: Read + Seek>(
    zip: &mut zip::ZipArchive<R>,
    wb: &Workbook,
) -> (Vec<PivotTableModel>, Vec<external::ExternalPivot>) {
    let mut out = Vec::new();
    let mut external_pivots = Vec::new();
    let Some(wb_xml) = read_zip_part(zip, "xl/workbook.xml") else {
        return (out, external_pivots);
    };
    let Some(wb_rels_xml) = read_zip_part(zip, "xl/_rels/workbook.xml.rels") else {
        return (out, external_pivots);
    };
    let wb_rels = parse_rels(&wb_rels_xml, "xl/workbook.xml");
    let connections = wb_rels.iter().find(|(_, kind, _)| kind.ends_with("/connections"))
        .and_then(|(_, _, part)| read_zip_part(zip, part))
        .map(|bytes| external::connections(&bytes)).unwrap_or_default();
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
    let mut parsed_caches: HashMap<String, Option<ParsedCache>> = HashMap::new();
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
                |cid| {
                    let cp = cache_part_opt
                        .clone()
                        .or_else(|| cache_parts.get(&cid).cloned())?;
                    if !parsed_caches.contains_key(&cp) {
                        let parsed = read_zip_part(zip, &cp).and_then(|b| parse_cache_def(&b, wb));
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
                let cache = external_caches.entry(part.clone()).or_insert_with(||
                    read_zip_part(zip, part).and_then(|bytes| external::cache(&bytes, &connections))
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
    controls::load(zip, wb, &sheet_parts, &wb_rels, &mut out);
    (out, external_pivots)
}

#[path = "pivot_controls.rs"]
pub(crate) mod controls;

#[derive(Default)]
struct RawPivotField {
    item_indices: Vec<Option<usize>>,
    hidden_indices: Vec<usize>,
    sort_desc: bool,
    subtotal_off: bool,
}

fn parse_pivot_table_xml(
    xml: &[u8],
    part_path: &str,
    target_sheet: usize,
    wb: &Workbook,
    mut load_cache: impl FnMut(u32) -> Option<ParsedCache>,
) -> Option<PivotTableModel> {
    let mut reader = Reader::from_reader(xml);
    let mut name = "数据透视表".to_string();
    let mut cache_id: u32 = 0;
    let mut compact = false;
    let mut outline = true;
    let mut row_grand = true;
    let mut col_grand = true;
    let mut empty_caption = String::new();
    let mut loc_rect: Option<(u32, u32, u32, u32)> = None;
    let mut row_page_count: u32 = 0;
    let mut style_theme = PivotStyleTheme::Blue;
    let mut banded_rows = true;
    let mut banded_cols = false;

    let mut pivot_fields: Vec<RawPivotField> = Vec::new();
    let mut row_field_ids: Vec<i32> = Vec::new();
    let mut col_field_ids: Vec<i32> = Vec::new();
    let mut page_fields: Vec<(usize, Option<usize>)> = Vec::new();
    let mut data_fields: Vec<(usize, Agg, Option<String>, ShowAs, Option<(usize, usize)>)> =
        Vec::new();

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

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "pivotTableDefinition" => {
                    if let Some(n) = attr(&e, "name") {
                        name = n;
                    }
                    if let Some(c) = attr(&e, "cacheId").and_then(|s| s.parse().ok()) {
                        cache_id = c;
                    }
                    compact = attr(&e, "compact").as_deref() == Some("1")
                        || attr(&e, "compactData").as_deref() == Some("1");
                    outline = attr(&e, "outline").as_deref() != Some("0");
                    row_grand = attr(&e, "rowGrandTotals").as_deref() != Some("0");
                    col_grand = attr(&e, "colGrandTotals").as_deref() != Some("0");
                    if let Some(mc) = attr(&e, "missingCaption") {
                        empty_caption = mc;
                    }
                }
                "location" => {
                    if let Some(rf) = attr(&e, "ref") {
                        loc_rect = parse_a1_range(&rf);
                    }
                    if let Some(rpc) = attr(&e, "rowPageCount").and_then(|s| s.parse().ok()) {
                        row_page_count = rpc;
                    }
                }
                "pivotFields" => sec = Sec::PivotFields,
                "rowFields" => sec = Sec::RowFields,
                "colFields" => sec = Sec::ColFields,
                "pageFields" => sec = Sec::PageFields,
                "dataFields" => sec = Sec::DataFields,
                "pivotField" if sec == Sec::PivotFields => {
                    let sort_desc = attr(&e, "sortType").as_deref() == Some("descending");
                    let subtotal_off = attr(&e, "defaultSubtotal").as_deref() == Some("0");
                    pivot_fields.push(RawPivotField {
                        item_indices: Vec::new(),
                        hidden_indices: Vec::new(),
                        sort_desc,
                        subtotal_off,
                    });
                }
                "pivotTableStyleInfo" => {
                    style_theme = PivotStyleTheme::from_ooxml_name(attr(&e, "name").as_deref());
                    banded_rows = attr(&e, "showRowStripes").as_deref() == Some("1");
                    banded_cols = attr(&e, "showColStripes").as_deref() == Some("1");
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                "location" => {
                    if let Some(rf) = attr(&e, "ref") {
                        loc_rect = parse_a1_range(&rf);
                    }
                    if let Some(rpc) = attr(&e, "rowPageCount").and_then(|s| s.parse().ok()) {
                        row_page_count = rpc;
                    }
                }
                "pivotField" if sec == Sec::PivotFields => {
                    let sort_desc = attr(&e, "sortType").as_deref() == Some("descending");
                    let subtotal_off = attr(&e, "defaultSubtotal").as_deref() == Some("0");
                    pivot_fields.push(RawPivotField {
                        item_indices: Vec::new(),
                        hidden_indices: Vec::new(),
                        sort_desc,
                        subtotal_off,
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
                    style_theme = PivotStyleTheme::from_ooxml_name(attr(&e, "name").as_deref());
                    banded_rows = attr(&e, "showRowStripes").as_deref() == Some("1");
                    banded_cols = attr(&e, "showColStripes").as_deref() == Some("1");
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

    let document = roxmltree::Document::parse(std::str::from_utf8(xml).ok()?).ok()?;
    if let Some(fields) = document
        .root_element()
        .children()
        .find(|n| n.has_tag_name("dataFields"))
    {
        for n in fields.children().filter(|n| n.has_tag_name("dataField")) {
            let Some(fld) = n.attribute("fld").and_then(|v| v.parse().ok()) else {
                continue;
            };
            let agg = Agg::from_ooxml_subtotal(n.attribute("subtotal"));
            let label = n.attribute("name").map(str::to_owned);
            let show_as = ShowAs::from_ooxml(
                n.descendants()
                    .find_map(|child| child.attribute("pivotShowAs"))
                    .or_else(|| n.attribute("showDataAs")),
            );
            let base = matches!(
                show_as,
                ShowAs::DifferencePrev
                    | ShowAs::PercentDifferencePrev
                    | ShowAs::PercentOfItem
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
            data_fields.push((fld, agg, label, show_as, base));
        }
    }
    let rect = loc_rect?;
    let cache = load_cache(cache_id)?;
    let (_, c1, _, c2) = cache.source_rect;
    let n_src_cols = (c2.saturating_sub(c1) + 1) as usize;

    let mut rows = Vec::new();
    let mut row_ext = Vec::new();
    for &fid in &row_field_ids {
        if fid >= 0 && (fid as usize) < n_src_cols {
            let fi = fid as usize;
            rows.push(AxisField::plain(c1 + fi as u32));
            let mut ext = AxisFieldExt::default();
            if let Some(pf) = pivot_fields.get(fi) {
                if pf.sort_desc {
                    ext.sort = FieldSortMode::PinyinDesc;
                }
                ext.show_subtotal = !pf.subtotal_off;
                if let Some((_, shared, _)) = cache.fields.get(fi) {
                    ext.hidden_items = pf
                        .hidden_indices
                        .iter()
                        .filter_map(|&idx| shared.get(idx).cloned())
                        .collect();
                }
            }
            row_ext.push(ext);
        }
    }

    let mut cols = Vec::new();
    let mut col_ext = Vec::new();
    for &fid in &col_field_ids {
        if fid >= 0 && (fid as usize) < n_src_cols {
            let fi = fid as usize;
            cols.push(AxisField::plain(c1 + fi as u32));
            let mut ext = AxisFieldExt::default();
            if let Some(pf) = pivot_fields.get(fi) {
                if pf.sort_desc {
                    ext.sort = FieldSortMode::PinyinDesc;
                }
                ext.show_subtotal = !pf.subtotal_off;
                if let Some((_, shared, _)) = cache.fields.get(fi) {
                    ext.hidden_items = pf
                        .hidden_indices
                        .iter()
                        .filter_map(|&idx| shared.get(idx).cloned())
                        .collect();
                }
            }
            col_ext.push(ext);
        }
    }

    let mut filters = Vec::new();
    for (fi, item_opt) in page_fields {
        if fi < n_src_cols {
            let mut keep = Vec::new();
            if let Some(item_idx) = item_opt
                && let Some((_, shared, _)) = cache.fields.get(fi)
                && let Some(val) = shared.get(item_idx)
            {
                keep.push(val.clone());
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
    for (fi, agg, label, show_as, base_opt) in data_fields {
        if fi < n_src_cols {
            let base = base_opt.and_then(|(bf, bi)| {
                let item = match bi {
                    1_048_828 => crate::pivot_multi::PREVIOUS_ITEM.to_owned(),
                    1_048_829 => crate::pivot_multi::NEXT_ITEM.to_owned(),
                    _ => cache
                        .fields
                        .get(bf)?
                        .1
                        .get(
                            pivot_fields
                                .get(bf)?
                                .item_indices
                                .get(bi)
                                .copied()
                                .flatten()
                                .unwrap_or(bi),
                        )?
                        .clone(),
                };
                Some((c1 + bf as u32, item))
            });
            values.push(ValueField {
                col: c1 + fi as u32,
                agg,
                label,
                show_as,
                base,
            });
            val_ext.push(ValueFieldExt::default());
        } else if let Some((cf_name, _, Some(formula))) = cache.fields.get(fi) {
            calc_fields.push((cf_name.clone(), formula.clone()));
        }
    }

    let report_layout = if compact {
        ReportLayout::Compact
    } else if outline {
        ReportLayout::Tabular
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
    let source_sheet_id = wb
        .sheets
        .iter()
        .find(|s| s.name == cache.source_sheet)
        .map(|s| s.identity);
    let body_rect = rect;
    let page_offset = if !spec.filters.is_empty() {
        let pages = row_page_count.max(spec.filters.len() as u32);
        let need = pages.saturating_add(1);
        if body_rect.0 >= need { need } else { 0 }
    } else {
        0
    };
    let full_rect = (
        body_rect.0.saturating_sub(page_offset),
        body_rect.1,
        body_rect.2,
        body_rect.3,
    );
    let mut model = PivotTableModel::new(
        name,
        cache.source_sheet,
        source_sheet_id,
        target_sheet,
        (full_rect.0, full_rect.1),
        spec,
    );
    model.rect = full_rect;
    model.source_name = cache.source_name.clone();
    model.imported_part = Some(part_path.to_string());
    model.modified = false;
    model.options = PivotTableOptions {
        report_layout,
        row_grand_totals: row_grand,
        col_grand_totals: col_grand,
        subtotal_pos: if has_any_subtotal {
            SubtotalPos::Bottom
        } else {
            SubtotalPos::Off
        },
        empty_cell_text: empty_caption,
        style_theme,
        banded_rows,
        banded_cols,
        row_ext,
        col_ext,
        val_ext,
        calc_fields,
        ..PivotTableOptions::default()
    };
    model.ensure_ext_synced();
    if let Some(source) = wb.sheets.iter().find(|s| s.name == model.source_sheet) {
        model.source_sheet_id = Some(source.identity);
        model.last_source_rev = source.cell_revision();
        model.last_meta = compute_table(source, &model).meta;
        model.last_meta.rect = model.rect;
        {
            if let Some(location) = document.descendants().find(|n| n.has_tag_name("location")) {
                for (rows, ids, attr, items) in [
                    (true, &row_field_ids, "firstDataRow", "rowItems"),
                    (false, &col_field_ids, "firstDataCol", "colItems"),
                ] {
                    let Some(offset) = location
                        .attribute(attr)
                        .and_then(|s| s.parse::<usize>().ok())
                    else {
                        continue;
                    };
                    let Some(list) = document.descendants().find(|n| n.has_tag_name(items)) else {
                        continue;
                    };
                    let entries: Vec<_> = list.children().filter(|n| n.has_tag_name("i")).collect();
                    let len = if rows {
                        (body_rect.2 - body_rect.0 + 1) as usize
                    } else {
                        (body_rect.3 - body_rect.1 + 1) as usize
                    };
                    if ids.is_empty() || offset + entries.len() != len {
                        continue;
                    }
                    let mut path = Vec::<String>::new();
                    let meta = &mut model.last_meta;
                    let p_off = if rows { page_offset as usize } else { 0 };
                    if rows {
                        use crate::pivot_engine::PivotRowKind;
                        meta.page_filter_rows = page_offset;
                        meta.row_kinds.resize(p_off + len, PivotRowKind::Header);
                        meta.row_paths_by_grid_row.resize(p_off + len, None);
                        meta.row_indents.resize(p_off + len, 0);
                        for i in 0..p_off {
                            meta.row_kinds[i] = if i + 1 == p_off {
                                PivotRowKind::Blank
                            } else {
                                PivotRowKind::PageFilter
                            };
                            meta.row_paths_by_grid_row[i] = None;
                        }
                        for i in 0..offset {
                            meta.row_kinds[p_off + i] = PivotRowKind::Header;
                            meta.row_paths_by_grid_row[p_off + i] = None;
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
                        path.truncate(repeat);
                        let mut measure = node
                            .attribute("i")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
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
                                .and_then(|idx2| cache.fields.get(idx)?.1.get(idx2))
                            else {
                                break;
                            };
                            path.push(label.clone());
                        }
                        let grand = ty == "grand";
                        let subtotal = !matches!(ty, "data" | "grand" | "blank");
                        let p = (!grand && !path.is_empty()).then(|| path.clone());
                        if rows {
                            use crate::pivot_engine::PivotRowKind::*;
                            meta.row_kinds[p_off + offset + i] = if grand {
                                GrandTotal
                            } else if subtotal {
                                Subtotal(path.len().saturating_sub(1))
                            } else {
                                Detail
                            };
                            meta.row_paths_by_grid_row[p_off + offset + i] = p;
                        } else {
                            meta.col_paths_by_grid_col[offset + i] = p;
                            meta.col_value_idx[offset + i] = Some(measure);
                            meta.col_is_grand_total[offset + i] = grand;
                            meta.col_is_subtotal[offset + i] = subtotal;
                        }
                    }
                }
            }
        }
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
    }
}
