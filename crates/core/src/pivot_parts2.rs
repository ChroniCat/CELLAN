//! 现代化数据透视表（`PivotTableModel`）→ 真 OOXML `pivotTable` 部件。
//!
//! 关键优化：
//! 1. 直接接收内存 `&Workbook`（零磁盘二次加载）；
//! 2. `sharedItems` 去重、`idx_of` 与缓存记录写入全部改为 `HashMap<String, usize>` `O(1)` 查找；
//! 3. 直接使用 `sheet.value_ref` 与单缓冲流式拼接，消除百万次 `Value::clone` 与 `O(N * U)` 线性扫描。

use crate::model::{col_label, Value, Workbook};
use crate::pivot::Agg;
use crate::pivot_multi::ShowAs;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

fn col_name(mut c: u32) -> String {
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

fn esc(s: &str) -> String {
    if !s.bytes().any(|b| matches!(b, b'&' | b'<' | b'>' | b'"')) {
        return s.to_string();
    }
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn push_esc(out: &mut String, s: &str) {
    if !s.bytes().any(|b| matches!(b, b'&' | b'<' | b'>' | b'"')) {
        out.push_str(s);
        return;
    }
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
}

#[inline]
fn idx_of(shared: &mut Vec<String>, map: &mut HashMap<String, usize>, v: &str) -> usize {
    if let Some(&i) = map.get(v) {
        return i;
    }
    let idx = shared.len();
    let owned = v.to_string();
    map.insert(owned.clone(), idx);
    shared.push(owned);
    idx
}

#[inline]
fn idx_of_owned(shared: &mut Vec<String>, map: &mut HashMap<String, usize>, v: String) -> usize {
    if let Some(&i) = map.get(&v) {
        return i;
    }
    let idx = shared.len();
    map.insert(v.clone(), idx);
    shared.push(v);
    idx
}

fn agg_label(a: Agg) -> String {
    format!("{}:", crate::pivot::agg_prefix(a))
}

/// 从一等公民 [`crate::pivot_engine::PivotTableModel`] 生成跨表兼容、含页筛选/隐藏项/排序/主题样式的真 OOXML 三件套。
pub fn build_model_wb(
    wb: &Workbook,
    model: &crate::pivot_engine::PivotTableModel,
    cache_id: u32,
    table_name: &str,
    refreshed_by: &str,
) -> Result<(String, String, String)> {
    let source_sheet = wb
        .sheets
        .iter()
        .find(|s| {
            model.source_sheet_id == Some(s.identity)
                || s.name.eq_ignore_ascii_case(&model.source_sheet)
        })
        .with_context(|| format!("透视表：源工作表 {} 不存在", model.source_sheet))?;
    let spec = &model.spec;
    let opts = &model.options;
    let computed = crate::pivot_engine::compute_table(source_sheet, model);
    let meta=if model.last_meta.row_kinds.is_empty(){&computed.meta}else{&model.last_meta};

    let (r1, c1, r2, c2) = spec.source;
    let n_fields = (c2.saturating_sub(c1) + 1) as usize;
    let value_cols: Vec<u32> = spec.values.iter().map(|v| v.col).collect();
    let mut names = Vec::with_capacity(n_fields);
    for i in 0..n_fields {
        let col = c1 + i as u32;
        let name = source_sheet
            .get(r1, col)
            .map(|c| c.value.display())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| col_label(col));
        names.push(name);
    }

    let mut shared: Vec<Vec<String>> = vec![Vec::new(); n_fields];
    let mut shared_map: Vec<HashMap<String, usize>> = vec![HashMap::new(); n_fields];
    let mut numeric = vec![false; n_fields];
    let mut number_items = vec![true; n_fields];
    let mut bounds: Vec<(Option<f64>, Option<f64>)> = vec![(None, None); n_fields];
    for i in 0..n_fields {
        let col = c1 + i as u32;
        let is_value = value_cols.contains(&col)
            && !wb.pivots.iter().filter(|p| model.shares_cache(p)).any(|p| {
                p.spec.rows.iter().chain(&p.spec.cols).any(|f| f.col == col)
                    || p.spec.filters.iter().any(|f| f.col == col)
                    || p.options.slicers.iter().any(|f| f.col == col)
            })
            && !spec.rows.iter().any(|f| f.col == col)
            && !spec.cols.iter().any(|f| f.col == col)
            && !spec.filters.iter().any(|f| f.col == col)
            && !opts.slicers.iter().any(|s| s.col == col);
        let mut saw_num = false;
        for r in (r1 + 1)..=r2 {
            let cell_val = source_sheet.value_ref(r, col);
            match cell_val.as_ref() {
                Value::Empty => {}
                Value::Number(v) => {
                    let v = *v;
                    saw_num = true;
                    let (lo, hi) = bounds[i];
                    bounds[i] = (
                        Some(lo.map_or(v, |x: f64| x.min(v))),
                        Some(hi.map_or(v, |x: f64| x.max(v))),
                    );
                    if !is_value {
                        let s = crate::model::format_number(v);
                        idx_of_owned(&mut shared[i], &mut shared_map[i], s);
                    }
                }
                Value::Text(t) => {
                    number_items[i] = false;
                    if !t.is_empty() {
                        idx_of(&mut shared[i], &mut shared_map[i], t.as_ref());
                    }
                }
                other => {
                    number_items[i] = false;
                    let s = other.display();
                    if !s.is_empty() {
                        idx_of_owned(&mut shared[i], &mut shared_map[i], s);
                    }
                }
            }
        }
        number_items[i] &= saw_num;
        numeric[i] = is_value && saw_num;
        if numeric[i] {
            shared[i].clear();
            shared_map[i].clear();
        }
    }

    let row_fields: Vec<usize> = spec
        .rows
        .iter()
        .filter_map(|f| f.col.checked_sub(c1).map(|d| d as usize).filter(|&x| x < n_fields))
        .collect();
    let col_fields: Vec<usize> = spec
        .cols
        .iter()
        .filter_map(|f| f.col.checked_sub(c1).map(|d| d as usize).filter(|&x| x < n_fields))
        .collect();
    let page_fields: Vec<(usize, &crate::pivot_multi::FilterField)> = spec
        .filters
        .iter()
        .filter_map(|f| f.col.checked_sub(c1).map(|d| (d as usize, f)).filter(|&(x, _)| x < n_fields))
        .collect();

    // 缓存字段 XML（含计算字段）
    let mut caches = String::new();
    for i in 0..n_fields {
        if numeric[i] {
            let (lo, hi) = bounds[i];
            let _ = write!(
                caches,
                "<cacheField name=\"{}\" numFmtId=\"0\"><sharedItems containsSemiMixedTypes=\"0\" containsString=\"0\" containsNumber=\"1\"",
                esc(&names[i])
            );
            if let Some(v) = lo {
                let _ = write!(caches, " minValue=\"{v}\"");
            }
            if let Some(v) = hi {
                let _ = write!(caches, " maxValue=\"{v}\"");
            }
            caches.push_str("/></cacheField>");
        } else if number_items[i] {
            let (lo,hi)=bounds[i];
            let is_integer=shared[i].iter().all(|v|v.parse::<f64>().is_ok_and(|v|v.fract()==0.));
            let (lo,hi)=(lo.unwrap_or_default(),hi.unwrap_or_default());
            let _ = write!(
                caches,
                r#"<cacheField name="{}" numFmtId="0"><sharedItems containsSemiMixedTypes="0" containsString="0" containsNumber="1" containsInteger="{}" minValue="{lo}" maxValue="{hi}" count="{}">"#,
                esc(&names[i]),u8::from(is_integer),
                shared[i].len()
            );
            for v in &shared[i] {
                let _ = write!(caches, r#"<n v="{v}"/>"#);
            }
            caches.push_str("</sharedItems></cacheField>");
        } else {
            let _ = write!(
                caches,
                "<cacheField name=\"{}\" numFmtId=\"0\"><sharedItems count=\"{}\">",
                esc(&names[i]),
                shared[i].len()
            );
            for s in &shared[i] {
                caches.push_str("<s v=\"");
                push_esc(&mut caches, s);
                caches.push_str("\"/>");
            }
            caches.push_str("</sharedItems></cacheField>");
        }
    }
    let calc_field_base_idx = n_fields;
    for (cname, cformula) in &opts.calc_fields {
        let _ = write!(
            caches,
            "<cacheField name=\"{}\" numFmtId=\"0\" databaseField=\"0\" formula=\"{}\"/>",
            esc(cname),
            esc(cformula)
        );
    }
    let total_cache_fields = n_fields + opts.calc_fields.len();

    let n_records = r2.saturating_sub(r1) as usize;
    let mut recs = String::with_capacity(n_records.saturating_mul(n_fields * 12 + 8));
    for r in (r1 + 1)..=r2 {
        recs.push_str("<r>");
        for i in 0..n_fields {
            let col = c1 + i as u32;
            let v = source_sheet.value_ref(r, col);
            if numeric[i] {
                match v.as_ref() {
                    Value::Number(n) => {
                        let _ = write!(recs, "<n v=\"{n}\"/>");
                    }
                    Value::Empty => recs.push_str("<m/>"),
                    other => {
                        recs.push_str("<s v=\"");
                        push_esc(&mut recs, &other.display());
                        recs.push_str("\"/>");
                    }
                }
            } else {
                let idx_opt = match v.as_ref() {
                    Value::Empty => None,
                    Value::Text(t) if !t.is_empty() => shared_map[i].get(t.as_ref()).copied(),
                    other => {
                        let key = other.display();
                        (!key.is_empty()).then(|| shared_map[i].get(&key).copied()).flatten()
                    }
                };
                match idx_opt {
                    Some(idx) => {
                        let _ = write!(recs, "<x v=\"{idx}\"/>");
                    }
                    None => recs.push_str("<m/>"),
                }
            }
        }
        recs.push_str("</r>");
    }

    let src = format!("{}{}:{}{}", col_name(c1), r1 + 1, col_name(c2), r2 + 1);
    let cache = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><pivotCacheDefinition xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" r:id=\"rId1\" refreshedBy=\"{}\" createdVersion=\"8\" refreshedVersion=\"8\" minRefreshableVersion=\"3\" refreshOnLoad=\"1\" recordCount=\"{n_records}\"><cacheSource type=\"worksheet\"><worksheetSource ref=\"{src}\" sheet=\"{}\"/></cacheSource><cacheFields count=\"{total_cache_fields}\">{caches}</cacheFields></pivotCacheDefinition>",
        esc(refreshed_by),
        esc(&source_sheet.name)
    );
    let records = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><pivotCacheRecords xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" count=\"{n_records}\">{recs}</pivotCacheRecords>"
    );

    // pivotFields：写出 axis / hidden items / sortType / defaultSubtotal
    let mut pfields = String::new();
    for i in 0..total_cache_fields {
        if i >= n_fields {
            pfields.push_str("<pivotField dataField=\"1\" compact=\"0\" outline=\"0\" showAll=\"0\"/>");
            continue;
        }
        let col = c1 + i as u32;
        let row_pos = spec.rows.iter().position(|f| f.col == col);
        let col_pos = spec.cols.iter().position(|f| f.col == col);
        let page_pos = spec.filters.iter().position(|f| f.col == col);
        let is_val = value_cols.contains(&col);
        let mut attrs = String::new();
        let mut hidden_set: HashSet<&str> = HashSet::new();
        if let Some(rp) = row_pos {
            attrs.push_str(" axis=\"axisRow\"");
            if let Some(ext) = opts.row_ext.get(rp) {
                for h in &ext.hidden_items {
                    hidden_set.insert(h.as_str());
                }
                if matches!(ext.sort, crate::pivot_engine::FieldSortMode::PinyinDesc) {
                    attrs.push_str(" sortType=\"descending\"");
                }
                if !ext.show_subtotal || opts.subtotal_pos == crate::pivot_engine::SubtotalPos::Off {
                    attrs.push_str(" defaultSubtotal=\"0\"");
                }
            }
        } else if let Some(cp) = col_pos {
            attrs.push_str(" axis=\"axisCol\"");
            if let Some(ext) = opts.col_ext.get(cp) {
                for h in &ext.hidden_items {
                    hidden_set.insert(h.as_str());
                }
                if matches!(ext.sort, crate::pivot_engine::FieldSortMode::PinyinDesc) {
                    attrs.push_str(" sortType=\"descending\"");
                }
                if !ext.show_subtotal || opts.subtotal_pos == crate::pivot_engine::SubtotalPos::Off {
                    attrs.push_str(" defaultSubtotal=\"0\"");
                }
            }
        } else if let Some(pp) = page_pos {
            attrs.push_str(" axis=\"axisPage\"");
            let keep = &spec.filters[pp].keep;
            if !keep.is_empty() {
                let keep_set: HashSet<&str> = keep.iter().map(String::as_str).collect();
                for s in &shared[i] {
                    if !keep_set.contains(s.as_str()) {
                        hidden_set.insert(s.as_str());
                    }
                }
            }
        }
        if is_val {
            attrs.push_str(" dataField=\"1\"");
        }
        if row_pos.is_some() || col_pos.is_some() || page_pos.is_some() {
            let mut items_xml = String::new();
            for (k_idx, s) in shared[i].iter().enumerate() {
                if hidden_set.contains(s.as_str()) {
                    let _ = write!(items_xml, "<item h=\"1\" x=\"{k_idx}\"/>");
                } else {
                    let _ = write!(items_xml, "<item x=\"{k_idx}\"/>");
                }
            }
            items_xml.push_str("<item t=\"default\"/>");
            let pf_compact = u8::from(
                row_pos.is_some()
                    && opts.report_layout == crate::pivot_engine::ReportLayout::Compact,
            );
            let pf_outline = u8::from(
                row_pos.is_some()
                    && opts.report_layout == crate::pivot_engine::ReportLayout::Outline,
            );
            let _ = write!(
                pfields,
                "<pivotField{attrs} compact=\"{pf_compact}\" outline=\"{pf_outline}\" showAll=\"0\"><items count=\"{}\">{items_xml}</items></pivotField>",
                shared[i].len() + 1
            );
        } else {
            let _ = write!(pfields, "<pivotField{attrs} compact=\"0\" outline=\"0\" showAll=\"0\"/>");
        }
    }

    // rowFields / colFields / pageFields / dataFields
    let k = spec.values.len() + opts.calc_fields.len();
    let axis_items =
        |fields: &[usize], path: Option<&Vec<String>>, kind: &str, value: Option<usize>| {
            let mut item = "<i".to_owned();
            if !kind.is_empty() {
                let _ = write!(item, r#" t="{kind}""#);
            }
            if let Some(v) = value
                && v > 0
            {
                let _ = write!(item, r#" i="{v}""#);
            }
            item.push('>');
            if kind == "grand" {
                item.push_str("<x/>");
            } else {
                // 小计或分组标题行仅输出实际前缀层数，避免补写多余 `<x/>` 破坏 Excel 小计与下钻
                let emit_len = match path {
                    Some(p) if !p.is_empty() && p.len() < fields.len() => p.len(),
                    _ => fields.len(),
                };
                for (i, &f) in fields.iter().take(emit_len).enumerate() {
                    let idx = path
                        .and_then(|p| p.get(i))
                        .and_then(|key| shared_map[f].get(key));
                    if let Some(idx) = idx {
                        let _ = write!(item, r#"<x v="{idx}"/>"#);
                    } else {
                        item.push_str("<x/>");
                    }
                }
                if k > 1
                    && let Some(v) = value
                {
                    let _ = write!(item, r#"<x v="{v}"/>"#);
                }
            }
            item.push_str("</i>");
            item
        };
    let row_fields_xml = if row_fields.is_empty() {
        String::new()
    } else {
        use crate::pivot_engine::PivotRowKind::*;
        let inner = row_fields
            .iter()
            .map(|f| format!(r#"<field x="{f}"/>"#))
            .collect::<String>();
        let items = meta.row_kinds
            .iter()
            .enumerate()
            .filter_map(|(i, kind)| {
                let kind = match kind {
                    Detail | CalcItem | GroupHeader(_) => "",
                    Subtotal(_) => "default",
                    GrandTotal => "grand",
                    _ => return None,
                };
                Some(axis_items(
                    &row_fields,
                    meta.row_paths_by_grid_row
                        .get(i)
                        .and_then(Option::as_ref),
                    kind,
                    None,
                ))
            })
            .collect::<Vec<_>>();
        let (row_items_count, row_items_body) = if items.is_empty() {
            (1, "<i/>".to_owned())
        } else {
            (items.len(), items.concat())
        };
        format!(
            r#"<rowFields count="{}">{inner}</rowFields><rowItems count="{row_items_count}">{row_items_body}</rowItems>"#,
            row_fields.len(),
        )
    };
    let col_fields_xml = if col_fields.is_empty() && k <= 1 {
        "<colItems count=\"1\"><i/></colItems>".to_owned()
    } else {
        let mut inner = col_fields
            .iter()
            .map(|f| format!(r#"<field x="{f}"/>"#))
            .collect::<String>();
        if k > 1 {
            inner.push_str(r#"<field x="-2"/>"#);
        }
        let items = meta.col_value_idx
            .iter()
            .enumerate()
            .filter_map(|(i, v)| {
                let measure = (*v)?;
                let kind = if meta.col_is_grand_total[i] {
                    "grand"
                } else if meta.col_is_subtotal[i] {
                    "default"
                } else {
                    ""
                };
                Some(axis_items(
                    &col_fields,
                    meta.col_paths_by_grid_col
                        .get(i)
                        .and_then(Option::as_ref),
                    kind,
                    Some(measure),
                ))
            })
            .collect::<Vec<_>>();
        let (col_items_count, col_items_body) = if items.is_empty() {
            (1, "<i/>".to_owned())
        } else {
            (items.len(), items.concat())
        };
        format!(
            r#"<colFields count="{}">{inner}</colFields><colItems count="{col_items_count}">{col_items_body}</colItems>"#,
            col_fields.len() + usize::from(k > 1),
        )
    };
    let page_fields_xml = if page_fields.is_empty() {
        String::new()
    } else {
        let mut inner = String::new();
        for (fi, ff) in &page_fields {
            if ff.keep.len() == 1
                && let Some(&item_idx) = shared_map[*fi].get(&ff.keep[0])
            {
                let _ = write!(inner, "<pageField fld=\"{fi}\" item=\"{item_idx}\" hier=\"-1\"/>");
            } else {
                let _ = write!(inner, "<pageField fld=\"{fi}\" hier=\"-1\"/>");
            }
        }
        format!("<pageFields count=\"{}\">{inner}</pageFields>", page_fields.len())
    };

    let mut data_fields_xml = String::new();
    for v in &spec.values {
        let fi = v.col.saturating_sub(c1) as usize;
        if fi >= n_fields {
            continue;
        }
        let default_name = format!("{}{}", agg_label(v.agg), names[fi]);
        let disp = v.label.as_deref().filter(|s| !s.is_empty()).unwrap_or(&default_name);
        let sub = match v.agg.ooxml_subtotal() {
            Some(s) => format!(" subtotal=\"{s}\""),
            None => String::new(),
        };
        let (show, end) = show_as_xml(v.show_as);
        let (bf, bi) = match &v.base {
            Some((col, item)) => {
                let idx = col.saturating_sub(c1) as usize;
                let pos = match item.as_str() {
                    crate::pivot_multi::PREVIOUS_ITEM => 1_048_828,
                    crate::pivot_multi::NEXT_ITEM => 1_048_829,
                    _ => shared_map
                        .get(idx)
                        .and_then(|m| m.get(item).copied())
                        .unwrap_or(0),
                };
                (idx.to_string(), pos.to_string())
            }
            None if matches!(
                v.show_as,
                ShowAs::DifferencePrev | ShowAs::PercentDifferencePrev | ShowAs::PercentOfItem
            ) =>
            {
                let field = spec
                    .cols
                    .last()
                    .or_else(|| spec.rows.last())
                    .map_or(c1, |f| f.col);
                ((field - c1).to_string(), "1048828".to_owned())
            }
            None if matches!(
                v.show_as,
                ShowAs::RunningTotal
                    | ShowAs::PercentRunningTotal
                    | ShowAs::RankAsc
                    | ShowAs::RankDesc
            ) =>
            {
                let field = spec
                    .rows
                    .last()
                    .or_else(|| spec.cols.last())
                    .map_or(c1, |f| f.col);
                ((field - c1).to_string(), "0".to_owned())
            }
            None => ("0".to_string(), "0".to_string()),
        };
        let _ = write!(
            data_fields_xml,
            "<dataField name=\"{}\" fld=\"{fi}\"{sub}{show} baseField=\"{bf}\" baseItem=\"{bi}\"{end}",
            esc(disp)
        );
    }
    for (ci, (cname, _)) in opts.calc_fields.iter().enumerate() {
        let fi = calc_field_base_idx + ci;
        let _ = write!(
            data_fields_xml,
            "<dataField name=\"{}\" fld=\"{fi}\" baseField=\"0\" baseItem=\"0\"/>",
            esc(cname)
        );
    }
    let data_fields_section = if k > 0 {
        format!("<dataFields count=\"{k}\">{data_fields_xml}</dataFields>")
    } else {
        String::new()
    };

    let out_rect = model.rect;
    let body_r1 = if !page_fields.is_empty()
        && meta.page_filter_rows > 0
        && out_rect.0 + meta.page_filter_rows <= out_rect.2
    {
        out_rect.0 + meta.page_filter_rows
    } else {
        out_rect.0
    };
    let body_c2 = if meta.body_cols > 0 {
        (out_rect.1 + meta.body_cols - 1).min(out_rect.3)
    } else {
        out_rect.3
    };
    let loc = format!(
        "{}{}:{}{}",
        col_name(out_rect.1),
        body_r1 + 1,
        col_name(body_c2),
        out_rect.2 + 1
    );
    let page_count_attrs = if page_fields.is_empty() {
        String::new()
    } else {
        format!(" rowPageCount=\"{}\" colPageCount=\"1\"", page_fields.len())
    };
    let compact_flag = u8::from(opts.report_layout == crate::pivot_engine::ReportLayout::Compact);
    let outline_flag = u8::from(opts.report_layout != crate::pivot_engine::ReportLayout::Compact);
    let rgrand_attr = if opts.row_grand_totals { "" } else { " rowGrandTotals=\"0\"" };
    let cgrand_attr = if opts.col_grand_totals { "" } else { " colGrandTotals=\"0\"" };
    let missing_attr = if opts.empty_cell_text.is_empty() {
        String::new()
    } else {
        format!(" missingCaption=\"{}\"", esc(&opts.empty_cell_text))
    };
    let first_data_row = meta.header_rows.max(1);
    let first_data_col = meta.row_label_cols.max(1);
    let raw_style = opts
        .style_name
        .as_deref()
        .unwrap_or_else(|| opts.style_theme.ooxml_name());
    let style_name_attr = if raw_style.is_empty() {
        String::new()
    } else {
        format!(" name=\"{}\"", esc(raw_style))
    };
    let r_headers = u8::from(opts.show_row_headers);
    let c_headers = u8::from(opts.show_col_headers);
    let r_stripes = u8::from(opts.banded_rows);
    let c_stripes = u8::from(opts.banded_cols);
    let last_col = u8::from(opts.show_last_column);

    let table = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><pivotTableDefinition xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" name=\"{}\" cacheId=\"{cache_id}\" dataCaption=\"值\" updatedVersion=\"6\" minRefreshableVersion=\"3\" createdVersion=\"6\" applyWidthHeightFormats=\"1\" useAutoFormatting=\"1\" itemPrintTitles=\"1\" indent=\"0\" outline=\"{outline_flag}\" outlineData=\"{outline_flag}\" compact=\"{compact_flag}\" compactData=\"{compact_flag}\" multipleFieldFilters=\"1\"{rgrand_attr}{cgrand_attr}{missing_attr}><location ref=\"{loc}\" firstHeaderRow=\"1\" firstDataRow=\"{first_data_row}\" firstDataCol=\"{first_data_col}\"{page_count_attrs}/><pivotFields count=\"{total_cache_fields}\">{pfields}</pivotFields>{row_fields_xml}{col_fields_xml}{page_fields_xml}{data_fields_section}<pivotTableStyleInfo{style_name_attr} showRowHeaders=\"{r_headers}\" showColHeaders=\"{c_headers}\" showRowStripes=\"{r_stripes}\" showColStripes=\"{c_stripes}\" showLastColumn=\"{last_col}\"/></pivotTableDefinition>",
        esc(table_name)
    );

    Ok((cache, records, table))
}

fn show_as_xml(mode: ShowAs) -> (String, String) {
    let mut attributes = String::new();
    let mut end = "/>".to_string();
    if let Some(value) = mode.xml() {
        if matches!(
            mode,
            ShowAs::PercentOfParentRow
                | ShowAs::PercentOfParentCol
                | ShowAs::PercentRunningTotal
                | ShowAs::RankAsc
                | ShowAs::RankDesc
        ) {
            end = format!(
                r#"><extLst><ext uri="{{E15A36E0-9728-4e99-A89B-3F7291B0FE68}}"><x14:dataField xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main" pivotShowAs="{value}"/></ext></extLst></dataField>"#
            );
        } else {
            attributes = format!(r#" showDataAs="{value}""#);
        }
    }
    if mode.percent_format() {
        attributes.push_str(r#" numFmtId="10""#);
    }
    (attributes, end)
}
