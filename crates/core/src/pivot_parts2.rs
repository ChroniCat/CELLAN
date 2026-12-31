//! 现代化数据透视表（`PivotTableModel`）→ 真 OOXML `pivotTable` 部件。
//!
//! 关键优化：
//! 1. 直接接收内存 `&Workbook`（零磁盘二次加载）；
//! 2. 共享项按源值类型去重，保留数字、同名文本、错误值与空白；
//! 3. 直接使用 `sheet.value_ref` 与单缓冲流式拼接，消除百万次 `Value::clone` 与 `O(N * U)` 线性扫描。

use crate::model::{DateSystem, Sheet, Value, Workbook};
use crate::pivot::{member_caption, member_is_selected};
use crate::pivot_engine::{FieldSortMode, TopNKind, TopNMode};
use crate::pivot_multi::ShowAs;
use crate::pivot_xml::{X14_FIELD, X14_MEASURE, X14_NS, X14_TABLE};
use crate::sort_filter::{FxHashMap, FxHashSet, data_pool};
use crate::store::{ColSlab, PAGE_ROWS, StyleColumn};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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

pub(crate) use crate::xml_text::xstring_attr as esc;
use crate::xml_text::push_xstring_attr as push_esc;

/// Shortest round-trip form; large and tiny magnitudes use an exponent, which Excel requires.
fn push_number(out: &mut String, n: f64) {
    let mut buf = Vec::with_capacity(24);
    push_f64_bytes(&mut buf, n);
    out.push_str(std::str::from_utf8(&buf).unwrap_or("0"));
}

#[path = "pivot_cache_items.rs"]
pub(crate) mod cache_items;
use cache_items::CacheItems;

/// Excel drops a calculated field on refresh unless its axis flags are switched off.
const CALC_PIVOT_FIELD: &str = r#" compact="0" outline="0" dragToRow="0" dragToCol="0" dragToPage="0" showAll="0" defaultSubtotal="0"/>"#;

pub(crate) const REFRESH_POLICY_NS: &str = "urn:cellan:spreadsheet:pivot";

/// Deterministic 64-bit content signature of a [`crate::pivot_engine::PivotTableModel`] excluding
/// persistence-only fields (`imported_part`, `imported_cache`, `modified`). Used by F10 to:
/// 1. Detect concurrent live edits during background save in `SaveReceipt::adopt_document`;
/// 2. Verify whether a session-written cache in `base` matches the live/undone model in `strip_plan`.
pub(crate) fn pivot_content_sig(
    model: &crate::pivot_engine::PivotTableModel,
    wb: &Workbook,
) -> u64 {
    use sha2::{Digest, Sha256};
    #[derive(serde::Serialize)]
    struct SigPayload<'a> {
        portable: crate::pivot_sync::PortablePivotModel,
        target_sheet_name: &'a str,
        last_source_rev: u64,
        date_1904: bool,
        sheet_calc_fields: Vec<(&'a str, &'a str)>,
    }
    let mut portable = crate::pivot_sync::PortablePivotModel::from_model(model, wb);
    portable.clear_save_bookkeeping();
    if let Some(sid) = model.source_sheet_id
        && let Some(sh) = wb.sheets.iter().find(|s| s.identity == sid)
    {
        portable.source_sheet = sh.name.clone();
    }
    let target_sheet_name = wb
        .sheets
        .get(model.target_sheet)
        .map(|s| s.name.as_str())
        .unwrap_or("");
    let mut sheet_calc_fields: Vec<(&str, &str)> = wb
        .pivot_calc_fields
        .iter()
        .filter(|(si, _, _)| *si == model.target_sheet)
        .map(|(_, n, f)| (n.as_str(), f.as_str()))
        .collect();
    sheet_calc_fields.sort();
    let payload = SigPayload {
        portable,
        target_sheet_name,
        last_source_rev: model.last_source_rev,
        date_1904: wb.date_system.is_1904(),
        sheet_calc_fields,
    };
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    let hash = Sha256::digest(&bytes);
    u64::from_le_bytes(hash[0..8].try_into().unwrap())
}

/// Deterministic 64-bit signature of a shared cache group's member `(table_part, content_sig)` set.
pub(crate) fn cache_group_sig(members: &[(&str, u64)]) -> u64 {
    use sha2::{Digest, Sha256};
    let mut sorted: Vec<(&str, u64)> = members.to_vec();
    sorted.sort();
    let mut hasher = Sha256::new();
    for (part, sig) in sorted {
        hasher.update((part.len() as u32).to_le_bytes());
        hasher.update(part.as_bytes());
        hasher.update(sig.to_le_bytes());
    }
    let hash = hasher.finalize();
    u64::from_le_bytes(hash[0..8].try_into().unwrap())
}

/// Grouping key identifying pivots that can safely share one freshly built `pivotCacheDefinition`
/// (and `pivotCacheRecords`) during OOXML save without creating redundant caches (F10).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CacheShareKey {
    source_sheet_lower: String,
    source: (u32, u32, u32, u32),
    source_name: Option<String>,
    whole_columns: bool,
    save_data: bool,
    refresh_on_load: bool,
    missing_items_limit: Option<u32>,
}

pub(crate) fn cache_share_key(
    model: &crate::pivot_engine::PivotTableModel,
    wb: &Workbook,
) -> CacheShareKey {
    let source_sheet_name = model
        .source_sheet_id
        .and_then(|sid| wb.sheets.iter().find(|s| s.identity == sid))
        .map(|s| s.name.as_str())
        .unwrap_or(&model.source_sheet);
    CacheShareKey {
        source_sheet_lower: source_sheet_name.to_ascii_lowercase(),
        source: model.spec.source,
        source_name: model.source_name.clone(),
        whole_columns: model.options.source_whole_columns,
        save_data: model.options.save_data,
        refresh_on_load: model.options.refresh_on_load,
        missing_items_limit: model.options.missing_items_limit,
    }
}

/// Grouped fields as `(column, grouping, months are split by year)`.
fn groupings(model: &crate::pivot_engine::PivotTableModel) -> Vec<(u32, &crate::pivot::GroupBy, bool)> {
    let mut groupings: Vec<(u32, &crate::pivot::GroupBy, bool)> = Vec::new();
    for (axis, extras) in [
        (&model.spec.rows, &model.options.row_ext),
        (&model.spec.cols, &model.options.col_ext),
    ] {
        for (i, f) in axis
            .iter()
            .enumerate()
            .filter(|(_, f)| f.group != crate::pivot::GroupBy::None)
        {
            let calendar_part = axis
                .iter()
                .any(|g| g.col == f.col && *g.group.part() == crate::pivot::GroupBy::Year)
                && extras.get(i).is_none_or(|e| e.hidden_items.is_empty());
            groupings.push((f.col, &f.group, calendar_part));
        }
    }
    groupings.sort_by(|(a, x, _), (b, y, _)| a.cmp(b).then_with(|| x.label().cmp(&y.label())));
    groupings
}

/// One cache can hold several groupings of a column, but not two meanings of the same one.
fn groupings_can_coexist(
    a: &crate::pivot_engine::PivotTableModel,
    b: &crate::pivot_engine::PivotTableModel,
) -> bool {
    let theirs = groupings(b);
    groupings(a).iter().all(|(col, mode, by_year)| {
        theirs.iter().all(|(c, m, y)| c != col || m != mode || y == by_year)
    })
}

/// Calculated fields and items live in the cache, so every table on it sees them. Tables may
/// share one unless a name means two things or a table would gain an item it does not have.
///
/// Tables which already belong to one cache may group its fields differently. Unrelated tables
/// are only put together when their groupings are the same.
pub(crate) fn can_share_cache(
    a: &crate::pivot_engine::PivotTableModel,
    b: &crate::pivot_engine::PivotTableModel,
    wb: &Workbook,
) -> bool {
    (a.shares_cache(b) || groupings(a) == groupings(b)) && could_share_cache(a, b, wb)
}

/// Whether one cache can serve both tables once they are connected to each other.
pub(crate) fn could_share_cache(
    a: &crate::pivot_engine::PivotTableModel,
    b: &crate::pivot_engine::PivotTableModel,
    wb: &Workbook,
) -> bool {
    if !groupings_can_coexist(a, b) {
        return false;
    }
    let conflict = a.options.calc_fields.iter().any(|(name, formula)| {
        b.options.calc_fields.iter().any(|(n, f)| n.eq_ignore_ascii_case(name) && f != formula)
    });
    if conflict {
        return false;
    }
    let (items_a, items_b) = (model_items(a, wb), model_items(b, wb));
    let agrees = |items: &[crate::pivot_source::BoundItem], others: &[crate::pivot_source::BoundItem], other: &crate::pivot_engine::PivotTableModel| {
        items.iter().all(|item| {
            others.contains(item)
                || !other.spec.rows.iter().chain(&other.spec.cols).map(|f| f.col)
                    .chain(other.spec.filters.iter().map(|f| f.col))
                    .chain(other.options.slicers.iter().map(|s| s.col))
                    .any(|col| col == item.col)
        })
    };
    agrees(&items_a, &items_b, b) && agrees(&items_b, &items_a, a)
}

fn model_items(model: &crate::pivot_engine::PivotTableModel, wb: &Workbook) -> Vec<crate::pivot_source::BoundItem> {
    wb.sheets.iter()
        .find(|s| model.source_sheet_id == Some(s.identity) || s.name.eq_ignore_ascii_case(&model.source_sheet))
        .map(|sheet| crate::formula::with_date_system(wb.date_system, || crate::pivot_source::bound_items(sheet, &wb.styles, model)))
        .unwrap_or_default()
}

/// Reusable pivot cache build shared across one or more compatible `PivotTableModel`s (F10).
pub(crate) struct PreparedSharedCache {
    source_sheet_idx: usize,
    source: (u32, u32, u32, u32),
    whole_columns: bool,
    n_fields: usize,
    names: Vec<String>,
    shared: Vec<CacheItems>,
    groups: crate::pivot_groups::Groups,
    calc_field_base_idx: usize,
    valid_calc_fields: Vec<(String, String)>,
    calculated_items_xml: String,
    total_cache_fields: usize,
    save_data: bool,
    refresh_on_load: bool,
    missing_items_limit: Option<u32>,
    n_records: usize,
    caches_xml: String,
    pub(crate) records_xml: Option<RecordStream>,
}

impl PreparedSharedCache {
    pub(crate) fn build_cache_def_xml(&self, wb: &Workbook, refreshed_by: &str) -> String {
        let source_sheet = &wb.sheets[self.source_sheet_idx];
        let (r1, c1, last, c2) = self.source;
        let r2 = if self.whole_columns { crate::sync::MAX_ROWS - 1 } else { last };
        let src = format!("{}{}:{}{}", col_name(c1), r1 + 1, col_name(c2), r2 + 1);
        let refresh_on_load = u8::from(self.refresh_on_load);
        let (rid_attr, save_data_attr, record_count) = if self.save_data {
            (" r:id=\"rId1\"", "", self.n_records)
        } else {
            ("", " saveData=\"0\"", 0)
        };
        let missing_limit_attr = self
            .missing_items_limit
            .map(|lim| format!(" missingItemsLimit=\"{lim}\""))
            .unwrap_or_default();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><pivotCacheDefinition xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"{rid_attr} refreshedBy=\"{}\" createdVersion=\"8\" refreshedVersion=\"8\" minRefreshableVersion=\"3\" refreshOnLoad=\"{refresh_on_load}\"{save_data_attr}{missing_limit_attr} recordCount=\"{record_count}\"><cacheSource type=\"worksheet\"><worksheetSource ref=\"{src}\" sheet=\"{}\"/></cacheSource><cacheFields count=\"{}\">{}</cacheFields>{}</pivotCacheDefinition>",
            esc(refreshed_by),
            esc(&source_sheet.name),
            self.total_cache_fields,
            self.caches_xml,
            self.calculated_items_xml,
        )
    }
}

/// 从一等公民 [`crate::pivot_engine::PivotTableModel`] 生成跨表兼容、含页筛选/隐藏项/排序/主题样式的真 OOXML 三件套。
pub fn build_model_wb(
    wb: &Workbook,
    model: &crate::pivot_engine::PivotTableModel,
    cache_id: u32,
    table_name: &str,
    refreshed_by: &str,
) -> Result<(String, String, String)> {
    let (def, records, table) =
        build_model_with_formats(wb, model, cache_id, table_name, refreshed_by, &[])?;
    Ok((def, records.map(|r| r.xml()).unwrap_or_default(), table))
}

pub(crate) fn build_model_with_formats(
    wb: &Workbook,
    model: &crate::pivot_engine::PivotTableModel,
    cache_id: u32,
    table_name: &str,
    refreshed_by: &str,
    value_formats: &[Option<u32>],
) -> Result<(String, Option<RecordStream>, String)> {
    let cache = build_shared_cache(wb, model, &[model])?;
    let def = cache.build_cache_def_xml(wb, refreshed_by);
    let table =
        build_table_xml_from_cache(wb, model, &cache, cache_id, table_name, value_formats)?;
    Ok((def, cache.records_xml, table))
}

pub(crate) fn build_shared_cache(
    wb: &Workbook,
    host: &crate::pivot_engine::PivotTableModel,
    peers: &[&crate::pivot_engine::PivotTableModel],
) -> Result<PreparedSharedCache> {
    let source_sheet_idx = wb
        .sheets
        .iter()
        .position(|s| {
            host.source_sheet_id == Some(s.identity)
                || s.name.eq_ignore_ascii_case(&host.source_sheet)
        })
        .with_context(|| format!("透视表：源工作表 {} 不存在", host.source_sheet))?;
    let source_sheet = &wb.sheets[source_sheet_idx];
    let spec = &host.spec;
    let opts = &host.options;
    for peer in peers {
        for value in &peer.spec.values {
            if !value.agg.is_native() {
                let field = source_sheet.value(peer.spec.source.0, value.col).display();
                anyhow::bail!("透视表「{}」的值字段「{}」使用了普通工作表透视表无法保存的「{}」。请在值字段设置中选择求和、计数等标准汇总方式后重新保存。",
                    peer.name, value.label.as_deref().unwrap_or(&field), value.agg.label());
            }
        }
    }

    let (r1, c1, r2, c2) = spec.source;
    let n_fields = (c2.saturating_sub(c1) + 1) as usize;
    let names = crate::pivot_engine::source_field_names(source_sheet, spec.source);

    // Trim trailing completely-empty rows beyond the populated extent in `c1..=c2` while
    // preserving `<worksheetSource ref="..."/>` and blank records within the populated extent.
    let first_rec_row = r1.saturating_add(1);
    let rec_r2 = trim_trailing_empty_rows(source_sheet, r1, c1, r2, c2);
    let n_records = if rec_r2 >= first_rec_row {
        (rec_r2 - first_rec_row + 1) as usize
    } else {
        0
    };

    let date_styles = crate::pivot_field_filter::date::DateStyles::new(&wb.styles);
    let any_date_style = date_styles.has_dates();
    let any_row_date = any_date_style
        && source_sheet
            .row_styles
            .values()
            .any(|&sid| date_styles.contains(sid));

    let mut non_value_only_cols: FxHashSet<u32> = FxHashSet::default();
    let mut value_col_set: FxHashSet<u32> = FxHashSet::default();
    for p in wb
        .pivots
        .iter()
        .filter(|p| host.shares_cache(p))
        .chain(peers.iter().copied())
    {
        for f in p.spec.rows.iter().chain(&p.spec.cols) {
            non_value_only_cols.insert(f.col);
        }
        for f in &p.spec.filters {
            non_value_only_cols.insert(f.col);
        }
        for s in &p.options.slicers {
            non_value_only_cols.insert(s.col);
        }
        for v in &p.spec.values {
            value_col_set.insert(v.col);
        }
    }

    let col_data = build_column_records(
        source_sheet,
        wb.date_system,
        &date_styles,
        any_date_style,
        any_row_date,
        first_rec_row,
        rec_r2,
        c1,
        n_fields,
        &value_col_set,
        &non_value_only_cols,
        opts.save_data,
    );

    let mut shared: Vec<CacheItems> = Vec::with_capacity(n_fields);
    let mut numeric = vec![false; n_fields];
    let mut bounds = vec![None::<(f64, f64)>; n_fields];
    let mut blanks = vec![false; n_fields];
    let mut rec_cols: Vec<RecCol> = if opts.save_data {
        Vec::with_capacity(n_fields)
    } else {
        Vec::new()
    };
    for (i, cd) in col_data.into_iter().enumerate() {
        match cd {
            ColBuildOut::Numeric { vals, bounds: b, has_blank } => {
                blanks[i] = has_blank;
                numeric[i] = true;
                bounds[i] = b;
                shared.push(CacheItems::default());
                if opts.save_data {
                    rec_cols.push(RecCol::Numeric { vals });
                }
            }
            ColBuildOut::Shared { items, ids, blank_id } => {
                shared.push(items);
                if opts.save_data {
                    rec_cols.push(RecCol::Shared { ids, blank_id });
                }
            }
        }
    }

    let mut calculated_items = Vec::new();
    for item in peers.iter().copied().chain([host]).flat_map(|p| model_items(p, wb)) {
        if !calculated_items.contains(&item) {
            calculated_items.push(item);
        }
    }
    let mut calculated_items_xml = String::new();
    for item in &calculated_items {
        let field = (item.col - c1) as usize;
        let index = shared[field].insert_calculated(&item.name);
        let _ = write!(
            calculated_items_xml,
            r#"<calculatedItem formula="{}"><pivotArea cacheIndex="1" outline="0" fieldPosition="0"><references count="1"><reference field="{field}" count="1"><x v="{index}"/></reference></references></pivotArea></calculatedItem>"#,
            esc(&item.formula)
        );
    }
    if !calculated_items.is_empty() {
        calculated_items_xml = format!(
            r#"<calculatedItems count="{}">{calculated_items_xml}</calculatedItems>"#, calculated_items.len()
        );
    }

    let groups = crate::pivot_groups::Groups::new(wb, source_sheet, host, peers, &shared, &names);

    // 缓存字段 XML（含计算字段）
    let total_shared_items: usize = shared.iter().map(|s| s.values.len()).sum();
    let mut caches = if n_fields >= 2 && total_shared_items >= 4_096 {
        let mut per_field: Vec<String> = vec![String::new(); n_fields];
        let per_ptr = per_field.as_mut_ptr() as usize;
        let next_f = AtomicUsize::new(0);
        let workers = data_pool::max_workers().min(n_fields);
        data_pool::run_parallel(workers, |_| {
            loop {
                let i = next_f.fetch_add(1, Ordering::Relaxed);
                if i >= n_fields {
                    break;
                }
                let mut buf = String::with_capacity(shared[i].values.len().saturating_mul(24) + 128);
                write_cache_field_xml(
                    &mut buf,
                    &names[i],
                    numeric[i],
                    bounds[i],
                    blanks[i],
                    &shared[i],
                    wb.date_system,
                    groups.date_items(i),
                    groups.base_group(i),
                );
                // Safety: each index `i` is claimed at most once by a single worker.
                unsafe {
                    *(per_ptr as *mut String).add(i) = buf;
                }
            }
        });
        let total_len: usize = per_field.iter().map(String::len).sum();
        let mut out = String::with_capacity(total_len + 256);
        for s in per_field {
            out.push_str(&s);
        }
        out
    } else {
        let mut out = String::with_capacity(total_shared_items.saturating_mul(24) + n_fields * 128);
        for i in 0..n_fields {
            write_cache_field_xml(
                &mut out,
                &names[i],
                numeric[i],
                bounds[i],
                blanks[i],
                &shared[i],
                wb.date_system,
                groups.date_items(i),
                groups.base_group(i),
            );
        }
        out
    };
    groups.write_fields(&mut caches);
    let calc_field_base_idx = n_fields + groups.levels.len();
    let mut valid_calc_fields: Vec<(String, String)> = Vec::new();
    for cf in opts.calc_fields.iter().chain(peers.iter().flat_map(|p| &p.options.calc_fields)) {
        if !valid_calc_fields.iter().any(|(name, _)| name.eq_ignore_ascii_case(&cf.0)) {
            valid_calc_fields.push(cf.clone());
        }
    }
    crate::pivot_engine::keep_computable_calc_fields(&mut valid_calc_fields, &names);
    let calc_names: Vec<String> = valid_calc_fields.iter().map(|(name, _)| name.clone()).collect();
    for (cname, cformula) in &valid_calc_fields {
        let expr = crate::pivot_engine::native_calc_formula(cformula, &names, &calc_names);
        let _ = write!(
            caches,
            "<cacheField name=\"{}\" numFmtId=\"0\" databaseField=\"0\" formula=\"{}\"/>",
            esc(cname),
            esc(&expr)
        );
    }
    let total_cache_fields = calc_field_base_idx + valid_calc_fields.len();

    let records_xml = opts.save_data.then_some(RecordStream { n_records, cols: rec_cols });

    Ok(PreparedSharedCache {
        source_sheet_idx,
        source: spec.source,
        whole_columns: opts.source_whole_columns,
        n_fields,
        names,
        shared,
        groups,
        calc_field_base_idx,
        valid_calc_fields,
        calculated_items_xml,
        total_cache_fields,
        save_data: opts.save_data,
        refresh_on_load: opts.refresh_on_load,
        missing_items_limit: opts.missing_items_limit,
        n_records,
        caches_xml: caches,
        records_xml,
    })
}

pub(crate) fn build_table_xml_from_cache(
    wb: &Workbook,
    model: &crate::pivot_engine::PivotTableModel,
    cache: &PreparedSharedCache,
    cache_id: u32,
    table_name: &str,
    value_formats: &[Option<u32>],
) -> Result<String> {
    let source_sheet = &wb.sheets[cache.source_sheet_idx];
    let spec = &model.spec;
    let opts = &model.options;
    let (_, c1, _, _) = cache.source;
    let n_fields = cache.n_fields;
    let shared = &cache.shared;
    let groups = &cache.groups;
    let calc_field_base_idx = cache.calc_field_base_idx;
    let mut measure_remap: Vec<Option<usize>> =
        Vec::with_capacity(spec.values.len() + opts.calc_fields.len());
    let mut valid_value_entries: Vec<(usize, usize)> = Vec::with_capacity(spec.values.len());
    let mut next_measure = 0usize;
    for (idx, v) in spec.values.iter().enumerate() {
        if let Some(fi) = v
            .col
            .checked_sub(c1)
            .map(|d| d as usize)
            .filter(|&fi| fi < n_fields)
        {
            measure_remap.push(Some(next_measure));
            valid_value_entries.push((idx, fi));
            next_measure += 1;
        } else {
            measure_remap.push(None);
        }
    }
    let mut valid_calc_fields: Vec<(usize, &str)> = Vec::new();
    let mut seen_calc: Vec<&str> = Vec::new();
    for (own_name, _) in &opts.calc_fields {
        if seen_calc.iter().any(|s| s.eq_ignore_ascii_case(own_name)) {
            measure_remap.push(None);
            continue;
        }
        if let Some((ci, (cname, _))) = cache
            .valid_calc_fields
            .iter()
            .enumerate()
            .find(|(_, (name, _))| name.eq_ignore_ascii_case(own_name))
        {
            seen_calc.push(cname.as_str());
            valid_calc_fields.push((calc_field_base_idx + ci, cname.as_str()));
            measure_remap.push(Some(next_measure));
            next_measure += 1;
        } else {
            measure_remap.push(None);
        }
    }
    let emitted_data_fields_count = next_measure;
    let remap_measure = |old_idx: usize| -> Option<usize> {
        measure_remap.get(old_idx).copied().flatten()
    };
    // The report on the sheet shows an error for a measure that cannot be stored. Its rows and
    // columns have no item in the file.
    let stored_measure = |shown: Option<usize>| match shown {
        Some(old_idx) => remap_measure(old_idx).map(Some),
        None => Some(None),
    };
    let total_cache_fields = cache.total_cache_fields;
    let value_cols: Vec<u32> = valid_value_entries
        .iter()
        .map(|&(idx, _)| spec.values[idx].col)
        .collect();

    let computed_owned = model.last_meta.row_kinds.is_empty().then(|| {
        crate::formula::with_date_system(wb.date_system, || {
            crate::pivot_engine::compute_table_inner(
                source_sheet,
                Some(&wb.styles),
                model,
                model.last_meta.date_reference_day,
            )
        })
    });
    if let Some(computed) = &computed_owned {
        computed.check_capacity()?;
    }
    let meta = computed_owned
        .as_ref()
        .map_or(&model.last_meta, |c| &c.meta);

    let row_fields: Vec<usize> = spec
        .rows
        .iter()
        .filter_map(|f| groups.field_index(f, c1))
        .collect();
    let col_fields: Vec<usize> = spec
        .cols
        .iter()
        .filter_map(|f| groups.field_index(f, c1))
        .collect();
    let page_fields: Vec<(usize, &crate::pivot_multi::FilterField)> = spec
        .filters
        .iter()
        .filter_map(|f| f.col.checked_sub(c1).map(|d| (d as usize, f)).filter(|&(x, _)| x < n_fields))
        .collect();

    let page_selections: Vec<Vec<usize>> = page_fields.iter().map(|(fi, field)| {
        let keep: HashSet<_> = field.keep.iter().map(String::as_str).collect();
        if keep.is_empty() { return Vec::new() }
        shared[*fi].member_keys.iter().enumerate()
            .filter_map(|(i, key)| member_is_selected(key, &keep).then_some(i)).collect()
    }).collect();

    // pivotFields：写出 axis / hidden items / sortType / defaultSubtotal / custom caption / manual order
    let mut pfields = String::new();
    let mut filters = Vec::new();
    let mut manual_orders_xml = String::new();
    let mut item_captions_xml = String::new();
    // References elsewhere in the part name a position in `<items>`, not a shared item index.
    let mut item_positions: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut emitted_pivot_field_items: Vec<usize> = vec![0; total_cache_fields];
    let mut cache_field_items: Vec<usize> = vec![0; total_cache_fields];
    for i in 0..total_cache_fields {
        if i >= calc_field_base_idx {
            let used = valid_calc_fields.iter().any(|&(field, _)| field == i);
            let _ = write!(pfields, "<pivotField{}{CALC_PIVOT_FIELD}", if used { r#" dataField="1""# } else { "" });
            continue;
        }
        let group = groups.at(i);
        let items = group.map(|level| &level.items).unwrap_or_else(|| &shared[i].member_keys);
        cache_field_items[i] = group.map_or_else(|| shared[i].values.len(), |level| level.items.len());
        let row_pos = row_fields.iter().position(|&f| f == i);
        let col_pos = col_fields.iter().position(|&f| f == i);
        let page_pos = page_fields.iter().position(|(f, _)| *f == i);
        let col_for_field = (i < n_fields).then_some(c1 + i as u32);
        let has_regular_slicer = col_for_field.is_some_and(|col| {
            opts.slicers.iter().any(|s| !s.timeline && s.col == col)
        });
        let has_timeline_only = col_for_field.is_some_and(|col| {
            !has_regular_slicer && opts.slicers.iter().any(|s| s.timeline && s.col == col)
        });
        let slicer_keep = col_for_field
            .filter(|_| !has_timeline_only && group.is_none())
            .and_then(|col| opts.slicer_filters.get(&col))
            .filter(|keep| !keep.is_empty());
        let on_slicer = has_regular_slicer
            || (col_for_field.is_some_and(|col| opts.slicer_filters.contains_key(&col))
                && !has_timeline_only);
        let is_val = i < n_fields && value_cols.contains(&(c1 + i as u32));
        let mut attrs = String::new();
        let mut hidden_set: HashSet<&str> = HashSet::new();
        if let Some(rp) = row_pos {
            attrs.push_str(" axis=\"axisRow\"");
            if let Some(ext) = opts.row_ext.get(rp) {
                if let Some(cap) = ext.custom_caption.as_deref().filter(|s| !s.is_empty()) {
                    let _ = write!(attrs, r#" name="{}""#, esc(cap));
                }
                if ext.blank_line { attrs.push_str(r#" insertBlankRow="1""#); }
                for h in &ext.hidden_items {
                    hidden_set.insert(h.as_str());
                }
                let sub_mode = ext.effective_subtotal_mode();
                if opts.subtotal_pos == crate::pivot_engine::SubtotalPos::Off || !sub_mode.is_enabled() {
                    attrs.push_str(" defaultSubtotal=\"0\"");
                } else if let Some(aggs) = sub_mode.custom_aggs() {
                    attrs.push_str(" defaultSubtotal=\"0\"");
                    for &agg in aggs {
                        if let Some((attr_name, _)) = ooxml_field_subtotal_attr(agg) {
                            let _ = write!(attrs, " {attr_name}=\"1\"");
                        }
                    }
                }
            }
        } else if let Some(cp) = col_pos {
            attrs.push_str(" axis=\"axisCol\"");
            if let Some(ext) = opts.col_ext.get(cp) {
                if let Some(cap) = ext.custom_caption.as_deref().filter(|s| !s.is_empty()) {
                    let _ = write!(attrs, r#" name="{}""#, esc(cap));
                }
                for h in &ext.hidden_items {
                    hidden_set.insert(h.as_str());
                }
                let sub_mode = ext.effective_subtotal_mode();
                if opts.subtotal_pos == crate::pivot_engine::SubtotalPos::Off || !sub_mode.is_enabled() {
                    attrs.push_str(" defaultSubtotal=\"0\"");
                } else if let Some(aggs) = sub_mode.custom_aggs() {
                    attrs.push_str(" defaultSubtotal=\"0\"");
                    for &agg in aggs {
                        if let Some((attr_name, _)) = ooxml_field_subtotal_attr(agg) {
                            let _ = write!(attrs, " {attr_name}=\"1\"");
                        }
                    }
                }
            }
        } else if let Some(pp) = page_pos {
            attrs.push_str(" axis=\"axisPage\"");
            let keep = &page_fields[pp].1.keep;
            if page_selections[pp].len() > 1 || opts.page_multiple.contains(&page_fields[pp].1.col) {
                attrs.push_str(r#" multipleItemSelectionAllowed="1""#);
            }
            if !keep.is_empty() {
                let keep_set: HashSet<&str> = keep.iter().map(String::as_str).collect();
                for s in items {
                    if !member_is_selected(s, &keep_set) {
                        hidden_set.insert(s.as_str());
                    }
                }
            }
        }
        if page_pos.is_none()
            && let Some(keep) = slicer_keep
        {
            let keep_set: HashSet<&str> = keep.iter().map(String::as_str).collect();
            for s in items {
                if !member_is_selected(s, &keep_set) {
                    hidden_set.insert(s.as_str());
                }
            }
        }
        if is_val {
            attrs.push_str(" dataField=\"1\"");
        }
        let mut sort_scope = String::new();
        let axis_ext = row_pos
            .and_then(|p| opts.row_ext.get(p))
            .or_else(|| col_pos.and_then(|p| opts.col_ext.get(p)));
        if let Some(ext) = axis_ext {
            let effective_sort = match ext.sort {
                FieldSortMode::ValueAsc(idx) => {
                    remap_measure(idx).map_or(FieldSortMode::Source, FieldSortMode::ValueAsc)
                }
                FieldSortMode::ValueDesc(idx) => {
                    remap_measure(idx).map_or(FieldSortMode::Source, FieldSortMode::ValueDesc)
                }
                other => other,
            };
            let sort_type = match effective_sort {
                FieldSortMode::PinyinDesc | FieldSortMode::ValueDesc(_) => "descending",
                FieldSortMode::PinyinAsc | FieldSortMode::ValueAsc(_) => "ascending",
                FieldSortMode::Source | FieldSortMode::Manual => "manual",
            };
            // Groups are listed in their natural order, which Excel keeps unless told to sort:
            // it would sort their captions as text and put November before February.
            if !(effective_sort == FieldSortMode::PinyinAsc && groups.at(i).is_some()) {
                let _ = write!(attrs, r#" sortType="{sort_type}""#);
            }
            if ext.sort == FieldSortMode::Manual && !ext.manual_order.is_empty() {
                let _ = write!(manual_orders_xml, r#"<cellan:manualOrder fld="{i}">"#);
                for key in &ext.manual_order {
                    let _ = write!(manual_orders_xml, r#"<cellan:item key="{}"/>"#, esc(key));
                }
                manual_orders_xml.push_str("</cellan:manualOrder>");
            }
            for (k, cap) in &ext.item_captions {
                if !cap.is_empty() {
                    let _ = write!(
                        item_captions_xml,
                        r#"<cellan:itemCaption fld="{i}" key="{}" caption="{}"/>"#,
                        esc(k),
                        esc(cap)
                    );
                }
            }
            if opts.subtotal_pos == crate::pivot_engine::SubtotalPos::Bottom {
                attrs.push_str(r#" subtotalTop="0""#);
            }
            if let FieldSortMode::ValueAsc(new_idx) | FieldSortMode::ValueDesc(new_idx) =
                effective_sort
            {
                sort_scope = format!(r#"<autoSortScope><pivotArea fieldPosition="0"><references count="1"><reference field="4294967294" count="1" selected="0"><x v="{new_idx}"/></reference></references></pivotArea></autoSortScope>"#);
            }
            let mut emitted_measure_filter = false;
            if let Some(date) = ext.date_filter
                && let Some(xml) = crate::pivot_field_filter::date::write_filter(
                    i, filters.len() + 1, date, wb.date_system,
                    meta.date_reference_day.unwrap_or_else(|| crate::pivot_field_filter::date::today(wb.date_system)),
                )
            {
                filters.push(xml);
            }
            if let Some(condition) = &ext.label_filter
                && let Some(xml) = crate::pivot_field_filter::write_filter(i, filters.len() + 1, None, condition) {
                filters.push(xml);
            }
            if let Some((vi, condition)) = &ext.value_filter
                && let Some(new_vi) = remap_measure(*vi)
                && let Some(xml) = crate::pivot_field_filter::write_filter(i, filters.len() + 1, Some(new_vi), condition) {
                filters.push(xml);
                emitted_measure_filter = true;
            }
            if let Some(rank) = ext.top_n
                && let Some(new_vi) = remap_measure(rank.value_idx)
            {
                // WPS treats the presence of top as Bottom even when its value is 1.
                // The OOXML default is Top.
                let direction = if rank.kind == TopNKind::Top { "" } else { r#" top="0""# };
                let (mode, percent) = match rank.mode {
                    TopNMode::Items => ("count", ""),
                    TopNMode::Percent => ("percent", r#" percent="1""#),
                    TopNMode::Sum => ("sum", ""),
                };
                let id = filters.len() + 1;
                let threshold = rank.threshold;
                filters.push(format!(r#"<filter evalOrder="-1" fld="{i}" type="{mode}" id="{id}" iMeasureFld="{new_vi}"><autoFilter ref="A1"><filterColumn colId="0"><top10{direction}{percent} filterVal="{threshold}" val="{threshold}"/></filterColumn></autoFilter></filter>"#));
                emitted_measure_filter = true;
            }
            if emitted_measure_filter {
                attrs.push_str(r#" measureFilter="1""#);
            }
        }
        let timeline = (i < n_fields)
            .then(|| crate::pivot_field_filter::date::timeline_filter(model, c1 + i as u32, &shared[i].member_keys, wb.date_system))
            .flatten()
            .and_then(|date| crate::pivot_field_filter::date::write_timeline_filter(i, filters.len() + 1, date, wb.date_system));
        let on_timeline = timeline.is_some();
        filters.extend(timeline);
        if row_pos.is_some() || col_pos.is_some() || page_pos.is_some() || on_timeline || on_slicer {
            let (saved, ext, depth) = if let Some(r) = row_pos {
                (&opts.collapsed_rows, opts.row_ext.get(r), r)
            } else {
                let c = col_pos.unwrap_or(0);
                (&opts.collapsed_cols, col_pos.and_then(|i| opts.col_ext.get(i)), c)
            };
            let on_axis = row_pos.is_some() || col_pos.is_some();
            let closed: HashSet<&str> = ext.into_iter().flat_map(|e| &e.collapsed_items).map(String::as_str)
                .chain(saved.iter().filter(|p| on_axis && p.len() == depth + 1).map(|p| p[depth].as_str())).collect();
            let ordered_indices: Vec<usize> = if let Some(ext) = ext
                && ext.sort == FieldSortMode::Manual
                && !ext.manual_order.is_empty()
            {
                let mut order = Vec::with_capacity(items.len());
                let mut seen = vec![false; items.len()];
                for key in &ext.manual_order {
                    let position = group.map_or_else(|| shared[i].member_index(key), |g| g.item_index(key));
                    if let Some(pos) = position
                        && !seen[pos]
                    {
                        seen[pos] = true;
                        order.push(pos);
                    }
                }
                for (pos, used) in seen.into_iter().enumerate() {
                    if !used {
                        order.push(pos);
                    }
                }
                order
            } else {
                (0..items.len()).collect()
            };
            let mut positions = vec![0; items.len()];
            for (position, &index) in ordered_indices.iter().enumerate() {
                positions[index] = position;
            }
            item_positions.insert(i, positions);
            // Cache items keep the first live spelling; the saved exclusion
            // can have a spelling no longer found anywhere in the column.
            let excluded: crate::pivot::MemberSelection<'_> = hidden_set.iter().copied().collect();
            let mut items_xml = String::new();
            for k_idx in ordered_indices {
                let s = &items[k_idx];
                let custom_cap = ext.and_then(|e| e.item_captions.get(s)).filter(|c| !c.is_empty());
                let caption = if let Some(cap) = custom_cap {
                    format!(r#" n="{}""#, esc(cap))
                } else if groups.aliased(i) {
                    format!(r#" n="{}""#, esc(&member_caption(s)))
                } else {
                    String::new()
                };
                let caption = if group.is_none() && shared[i].is_calculated(k_idx) {
                    format!(r#"{caption} f="1""#)
                } else {
                    caption
                };
                let folded = if group.map_or_else(|| member_is_selected(s, &closed), |g| g.hidden(k_idx, &closed)) { r#" sd="0""# } else { "" };
                if group.map_or_else(|| excluded.contains(s), |g| g.hidden(k_idx, &hidden_set)) {
                    let _ = write!(items_xml, "<item{caption}{folded} h=\"1\" x=\"{k_idx}\"/>");
                } else {
                    let _ = write!(items_xml, "<item{caption}{folded} x=\"{k_idx}\"/>");
                }
            }
            let mut extra_sub_items = 0usize;
            if let Some(ext) = ext
                && opts.subtotal_pos != crate::pivot_engine::SubtotalPos::Off
                && let Some(aggs) = ext.effective_subtotal_mode().custom_aggs()
            {
                for &agg in aggs {
                    if let Some((_, item_t)) = ooxml_field_subtotal_attr(agg) {
                        let _ = write!(items_xml, "<item t=\"{item_t}\"/>");
                        extra_sub_items += 1;
                    }
                }
            } else if !on_axis || opts.subtotal_pos != crate::pivot_engine::SubtotalPos::Off
                && ext.is_none_or(|e| e.effective_subtotal_mode().is_enabled())
            {
                items_xml.push_str("<item t=\"default\"/>");
                extra_sub_items = 1;
            }
            let pf_compact = u8::from(
                row_pos.is_some()
                    && opts.report_layout == crate::pivot_engine::ReportLayout::Compact,
            );
            let pf_outline = u8::from(
                row_pos.is_some()
                    && opts.report_layout != crate::pivot_engine::ReportLayout::Tabular,
            );
            let pf_show_all = u8::from(
                ext.is_some_and(|e| e.show_all_items)
                    || row_pos.is_some() && opts.show_empty_rows
                    || col_pos.is_some() && opts.show_empty_cols,
            );
            let repeat = row_pos.and_then(|p| opts.row_ext.get(p))
                .or_else(|| col_pos.and_then(|p| opts.col_ext.get(p))).is_some_and(|f| f.repeat_labels)
                || opts.repeat_labels && (row_pos.is_some() || col_pos.is_some());
            emitted_pivot_field_items[i] = items.len() + extra_sub_items;
            let _ = write!(
                pfields,
                "<pivotField{attrs} compact=\"{pf_compact}\" outline=\"{pf_outline}\" showAll=\"{pf_show_all}\"><items count=\"{}\">{items_xml}</items>{sort_scope}",
                emitted_pivot_field_items[i]
            );
            if repeat {
                let _ = write!(pfields, r#"<extLst><ext uri="{X14_FIELD}"><x14:pivotField xmlns:x14="{X14_NS}" fillDownLabels="1"/></ext></extLst>"#);
            }
            pfields.push_str("</pivotField>");
        } else {
            let _ = write!(pfields, "<pivotField{attrs} compact=\"0\" outline=\"0\" showAll=\"0\"/>");
        }
    }

    // rowFields / colFields / pageFields / dataFields
    let k = emitted_data_fields_count;
    let values_on_rows = k > 1 && opts.values_axis == crate::pivot_engine::ValuesAxis::Row;
    let val_row_pos = opts.values_pos.unwrap_or(row_fields.len()).min(row_fields.len());
    let val_col_pos = opts.values_pos.unwrap_or(col_fields.len()).min(col_fields.len());
    let position_of = |field: usize, index: usize| {
        item_positions.get(&field).and_then(|positions| positions.get(index)).copied().unwrap_or(index)
    };
    let axis_items = |fields: &[usize],
                      path: Option<&Vec<String>>,
                      kind: &str,
                      value: Option<usize>,
                      val_pos: Option<usize>| {
        if kind == "blank" {
            return "<i t=\"blank\"/>".to_owned();
        }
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
            if let Some(v) = value
                && val_pos.is_some()
                && v > 0
            {
                let _ = write!(item, r#"<x v="{v}"/>"#);
            } else {
                item.push_str("<x/>");
            }
        } else {
            let emit_len = match path {
                Some(p) if !p.is_empty() && p.len() < fields.len() => p.len(),
                _ => fields.len(),
            };
            let mut emitted_val = false;
            for i in 0..emit_len {
                if val_pos == Some(i)
                    && let Some(v) = value
                {
                    let _ = write!(item, r#"<x v="{v}"/>"#);
                    emitted_val = true;
                }
                let f = fields[i];
                let idx = path
                    .and_then(|p| p.get(i))
                    .and_then(|key| match groups.at(f) {
                        Some(g) => g.item_index(key),
                        None => shared[f].member_index(key),
                    })
                    .map(|index| position_of(f, index));
                if let Some(idx) = idx {
                    let _ = write!(item, r#"<x v="{idx}"/>"#);
                } else {
                    item.push_str("<x/>");
                }
            }
            if !emitted_val
                && val_pos.is_some()
                && let Some(v) = value
            {
                let _ = write!(item, r#"<x v="{v}"/>"#);
            }
        }
        item.push_str("</i>");
        item
    };
    let row_fields_xml = if row_fields.is_empty() && !values_on_rows {
        if !col_fields.is_empty() || k > 1 {
            r#"<rowItems count="1"><i/></rowItems>"#.to_owned()
        } else {
            String::new()
        }
    } else {
        use crate::pivot_engine::PivotRowKind::*;
        let mut inner = String::new();
        for idx in 0..=row_fields.len() {
            if values_on_rows && idx == val_row_pos {
                inner.push_str(r#"<field x="-2"/>"#);
            }
            if let Some(&f) = row_fields.get(idx) {
                let _ = write!(inner, r#"<field x="{f}"/>"#);
            }
        }
        let items = meta
            .row_kinds
            .iter()
            .enumerate()
            .filter_map(|(i, kind)| {
                let kind = match kind {
                    Detail | CalcItem | GroupHeader(_) => "",
                    Subtotal(_) => meta
                        .row_subtotal_agg
                        .get(i)
                        .copied()
                        .flatten()
                        .and_then(ooxml_field_subtotal_attr)
                        .map(|(_, t)| t)
                        .unwrap_or("default"),
                    GrandTotal => "grand",
                    Blank if i >= (meta.page_filter_rows + meta.header_rows) as usize => "blank",
                    _ => return None,
                };
                let rv = stored_measure(meta.row_value_idx.get(i).copied().flatten())?
                    .filter(|_| values_on_rows);
                Some(axis_items(
                    &row_fields,
                    meta.row_paths_by_grid_row.get(i).and_then(Option::as_ref),
                    kind,
                    rv,
                    values_on_rows.then_some(val_row_pos),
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
            row_fields.len() + usize::from(values_on_rows),
        )
    };
    let col_has_values_field = !values_on_rows && k > 1;
    let col_fields_xml = if col_fields.is_empty() && row_fields.is_empty() && !col_has_values_field && !values_on_rows {
        String::new()
    } else if col_fields.is_empty() && !col_has_values_field {
        "<colItems count=\"1\"><i/></colItems>".to_owned()
    } else {
        let mut inner = String::new();
        for idx in 0..=col_fields.len() {
            if col_has_values_field && idx == val_col_pos {
                inner.push_str(r#"<field x="-2"/>"#);
            }
            if let Some(&f) = col_fields.get(idx) {
                let _ = write!(inner, r#"<field x="{f}"/>"#);
            }
        }
        let items = meta
            .col_paths_by_grid_col
            .iter()
            .enumerate()
            .filter_map(|(i, cp)| {
                if i < meta.row_label_cols as usize {
                    return None;
                }
                let kind = if meta.col_is_grand_total.get(i).copied().unwrap_or(false) {
                    "grand"
                } else if meta.col_is_subtotal.get(i).copied().unwrap_or(false) {
                    meta.col_subtotal_agg
                        .get(i)
                        .copied()
                        .flatten()
                        .and_then(ooxml_field_subtotal_attr)
                        .map(|(_, t)| t)
                        .unwrap_or("default")
                } else {
                    ""
                };
                let cv = stored_measure(meta.col_value_idx.get(i).copied().flatten())?
                    .filter(|_| col_has_values_field);
                Some(axis_items(
                    &col_fields,
                    cp.as_ref(),
                    kind,
                    cv,
                    col_has_values_field.then_some(val_col_pos),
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
            col_fields.len() + usize::from(col_has_values_field),
        )
    };
    let page_fields_xml = if page_fields.is_empty() {
        String::new()
    } else {
        let mut inner = String::new();
        for ((fi, field), selected) in page_fields.iter().zip(&page_selections) {
            if let [item_idx] = selected.as_slice() && !opts.page_multiple.contains(&field.col) {
                let _ = write!(inner, "<pageField fld=\"{fi}\" item=\"{}\" hier=\"-1\"/>", position_of(*fi, *item_idx));
            } else {
                let _ = write!(inner, "<pageField fld=\"{fi}\" hier=\"-1\"/>");
            }
        }
        format!("<pageFields count=\"{}\">{inner}</pageFields>", page_fields.len())
    };

    // Native indices cannot name a member absent from the current cache. Preserve
    // only the unresolved choices by key so they can match again on a later refresh.
    let mut missing = String::new();
    for ((fi, field), selected) in page_fields.iter().zip(&page_selections) {
        if selected.len() < field.keep.len()
            && let Ok(keys) = serde_json::to_string(&field.keep)
        {
            let _ = write!(missing, r#"<cellan:page fld="{fi}">{}</cellan:page>"#, esc(&keys));
        }
    }
    let mut data_fields_xml = String::new();
    let captions = model.value_captions(source_sheet);
    // A data field may not reuse the name of a cache field, so the calculated one gets the usual
    // trailing blank that keeps its caption looking the same.
    let mut used_names: HashSet<String> = cache.names.iter().chain(&captions)
        .chain(cache.valid_calc_fields.iter().map(|(name, _)| name)).map(|name| name.to_lowercase()).collect();
    for (measure, &(idx, fi)) in valid_value_entries.iter().enumerate() {
        let v = &spec.values[idx];
        let caption = &captions[idx];
        let sub = match v.agg.ooxml_subtotal() {
            Some("sum") | None => String::new(),
            Some(s) => format!(" subtotal=\"{s}\""),
        };
        let (show, end) = show_as_xml(v.show_as);
        let number_format = value_formats.get(idx).copied().flatten()
            .or_else(|| v.show_as.percent_format().then_some(10))
            .map(|id| format!(r#" numFmtId="{id}""#)).unwrap_or_default();
        let (bf, bi) = match &v.base {
            Some((col, item)) => {
                let axes = spec.rows.iter().chain(&spec.cols).filter(|f| f.col == *col);
                let idx = axes.clone().filter_map(|f| groups.field_index(f, c1))
                    .find(|&i| groups.at(i).is_some_and(|g| g.item_index(item).is_some()))
                    .or_else(|| axes.last().and_then(|f| groups.field_index(f, c1)))
                    .unwrap_or_else(|| col.saturating_sub(c1) as usize);
                let pos = match item.as_str() {
                    crate::pivot_multi::PREVIOUS_ITEM => Some(1_048_828),
                    crate::pivot_multi::NEXT_ITEM => Some(1_048_829),
                    _ => groups.at(idx).and_then(|g| g.item_index(item))
                        .or_else(|| shared.get(idx).and_then(|m| m.member_index(item)))
                        .map(|index| position_of(idx, index))
                        .or_else(|| {
                            if matches!(v.show_as, ShowAs::DifferencePrev | ShowAs::PercentDifferencePrev | ShowAs::PercentOfItem) {
                                let _ = write!(missing, r#"<cellan:base measure="{measure}" fld="{idx}" key="{}"/>"#, esc(item));
                                // Never silently bind the first item of an unrelated group.
                                None
                            } else {
                                Some(0)
                            }
                        }),
                };
                (idx, pos)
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
                    .and_then(|f| groups.field_index(f, c1)).unwrap_or(0);
                (field, Some(1_048_828))
            }
            // The default denominator in the engine is the first row (then column) level.
            None if v.show_as == ShowAs::PercentOfParent => {
                let field = spec.rows.first().or_else(|| spec.cols.first())
                    .and_then(|f| groups.field_index(f, c1)).unwrap_or(0);
                (field, Some(0))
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
                    .and_then(|f| groups.field_index(f, c1)).unwrap_or(0);
                (field, Some(0))
            }
            None => (0, Some(0)),
        };
        let base_item = bi.map(|i| format!(r#" baseItem="{i}""#)).unwrap_or_default();
        let _ = write!(
            data_fields_xml,
            "<dataField name=\"{}\" fld=\"{fi}\"{sub}{show}{number_format} baseField=\"{bf}\"{base_item}{end}",
            esc(&caption)
        );
    }
    for (fi, cname) in &valid_calc_fields {
        let mut caption = format!("{cname} ");
        while !used_names.insert(caption.to_lowercase()) {
            caption.push(' ');
        }
        let _ = write!(
            data_fields_xml,
            "<dataField name=\"{}\" fld=\"{fi}\" baseField=\"0\" baseItem=\"0\"/>",
            esc(&caption)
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
        let rpc = meta
            .page_filter_offsets
            .iter()
            .map(|&(r, _, _)| r + 1)
            .max()
            .unwrap_or(page_fields.len() as u32);
        let cpc = meta
            .page_filter_offsets
            .iter()
            .map(|&(_, c1, _)| c1 / 3 + 1)
            .max()
            .unwrap_or(1);
        format!(" rowPageCount=\"{rpc}\" colPageCount=\"{cpc}\"")
    };
    let fit = u8::from(opts.autofit_cols);
    let error_attr = opts.error_cell_text.as_ref().map(|s| format!(r#" showError="1" errorCaption="{}""#, esc(s))).unwrap_or_default();
    let merge_attr = if opts.merge_labels { r#" mergeItem="1""# } else { "" };
    let compact_flag = u8::from(opts.report_layout == crate::pivot_engine::ReportLayout::Compact);
    let outline_flag = u8::from(opts.report_layout != crate::pivot_engine::ReportLayout::Tabular);
    let rgrand_attr = if opts.row_grand_totals { "" } else { " rowGrandTotals=\"0\"" };
    let cgrand_attr = if opts.col_grand_totals { "" } else { " colGrandTotals=\"0\"" };
    let missing_attr = if opts.empty_cell_text.is_empty() {
        String::new()
    } else {
        format!(" missingCaption=\"{}\"", esc(&opts.empty_cell_text))
    };
    let first_data_row = meta.header_rows.max(1);
    let first_data_col = meta.row_label_cols;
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
    let filters = if filters.is_empty() { String::new() } else {
        format!(r#"<filters count="{}">{}</filters>"#, filters.len(), filters.concat())
    };
    let mut extensions = groups.alias_extension();
    if k > 1 && opts.hide_values_row || opts.repeat_labels {
        let hide_values = if k > 1 && opts.hide_values_row { r#" hideValuesRow="1""# } else { "" };
        let repeat = if opts.repeat_labels { r#" fillDownLabelsDefault="1""# } else { "" };
        let _ = write!(extensions, r#"<ext uri="{X14_TABLE}"><x14:pivotTableDefinition xmlns:x14="{X14_NS}"{repeat}{hide_values}/></ext>"#);
    }
    if opts.auto_refresh || opts.auto_expand_source {
        let _ = write!(extensions, r#"<ext uri="{{40919084-33EC-4671-9FCB-57B6FF79922B}}"><cellan:refreshPolicy xmlns:cellan="{REFRESH_POLICY_NS}" onSourceEdit="{}" expandRange="{}"/></ext>"#,
            u8::from(opts.auto_refresh), u8::from(opts.auto_expand_source));
    }
    if !opts.calc_items.is_empty() {
        let _ = write!(
            extensions,
            r#"<ext uri="{{7B64C5A2-82A1-4E53-93B9-9A41D352C8E1}}"><cellan:calcItems xmlns:cellan="{REFRESH_POLICY_NS}">"#
        );
        for (cname, cexpr) in &opts.calc_items {
            let _ = write!(
                extensions,
                r#"<cellan:calcItem name="{}" expr="{}"/>"#,
                esc(cname),
                esc(cexpr)
            );
        }
        extensions.push_str("</cellan:calcItems></ext>");
    }
    if !manual_orders_xml.is_empty() {
        let _ = write!(
            extensions,
            r#"<ext uri="{{91C7E2D4-3B58-49F2-A48C-2B6E9A74C103}}"><cellan:manualOrders xmlns:cellan="{REFRESH_POLICY_NS}">{manual_orders_xml}</cellan:manualOrders></ext>"#
        );
    }
    if !item_captions_xml.is_empty() {
        let _ = write!(
            extensions,
            r#"<ext uri="{{62A8D5E1-9C47-4B83-85F6-1E9D2A4C7B12}}"><cellan:itemCaptions xmlns:cellan="{REFRESH_POLICY_NS}">{item_captions_xml}</cellan:itemCaptions></ext>"#
        );
    }
    if !opts.alt_title.is_empty() || !opts.alt_desc.is_empty() {
        let _ = write!(
            extensions,
            r#"<ext uri="{{31E5A9B2-7D04-4F6E-9B18-5C4A2D8E6F01}}"><cellan:altText xmlns:cellan="{REFRESH_POLICY_NS}" title="{}" desc="{}"/></ext>"#,
            esc(&opts.alt_title),
            esc(&opts.alt_desc)
        );
    }
    if !opts.solve_order.is_empty() {
        let _ = write!(
            extensions,
            r#"<ext uri="{{8D34B7C9-2E61-4A12-B5F0-7A9C3E1D4B22}}"><cellan:solveOrder xmlns:cellan="{REFRESH_POLICY_NS}">"#
        );
        for (cname, order) in &opts.solve_order {
            let _ = write!(
                extensions,
                r#"<cellan:entry name="{}" order="{order}"/>"#,
                esc(cname)
            );
        }
        extensions.push_str("</cellan:solveOrder></ext>");
    }
    if !missing.is_empty() {
        let _ = write!(extensions, r#"<ext uri="{{8359C6D2-D491-4534-854E-505F6A83C1EA}}"><cellan:missingMembers xmlns:cellan="{REFRESH_POLICY_NS}">{missing}</cellan:missingMembers></ext>"#);
    }
    if !opts.page_groups.is_empty()
        && let Ok(json) = serde_json::to_string(
            &opts.page_groups.iter().filter_map(|(col, rule)| Some((col.checked_sub(c1)?, rule))).collect::<Vec<_>>())
    {
        let _ = write!(
            extensions,
            r#"<ext uri="{{0B7D2C35-41C8-4E0B-9C0F-6D0E5A8F7721}}"><cellan:pageGroups xmlns:cellan="{REFRESH_POLICY_NS}">{}</cellan:pageGroups></ext>"#,
            esc(&json)
        );
    }
    if !opts.additional_page_groups.is_empty()
        && let Ok(json) = serde_json::to_string(
            &opts.additional_page_groups.iter().filter_map(|(col, rules)| Some((col.checked_sub(c1)?, rules))).collect::<Vec<_>>())
    {
        let _ = write!(extensions,
            r#"<ext uri="{{949CC228-42F6-489A-99FE-1B058E43B44B}}"><cellan:pageIntersections xmlns:cellan="{REFRESH_POLICY_NS}">{}</cellan:pageIntersections></ext>"#,
            esc(&json));
    }
    if !opts.slicer_filters.is_empty() {
        let _ = write!(
            extensions,
            r#"<ext uri="{{54C9E1A7-8F20-4D31-A6B2-9E0F1C3D8A44}}"><cellan:slicerFilters xmlns:cellan="{REFRESH_POLICY_NS}">"#
        );
        for (&col, keep) in &opts.slicer_filters {
            if let Some(fld) = col.checked_sub(c1)
                && !keep.is_empty()
            {
                let _ = write!(extensions, r#"<cellan:sf fld="{fld}">"#);
                for k in keep {
                    let _ = write!(extensions, r#"<cellan:k v="{}"/>"#, esc(k));
                }
                extensions.push_str("</cellan:sf>");
            }
        }
        extensions.push_str("</cellan:slicerFilters></ext>");
    }
    let effective_overrides = model.effective_style_overrides(wb.sheets.get(model.target_sheet), &wb.styles);
    if opts.preserve_formatting
        && !effective_overrides.is_empty()
        && let Ok(json) = serde_json::to_string(&effective_overrides.into_iter().collect::<Vec<_>>())
    {
        let _ = write!(
            extensions,
            r#"<ext uri="{{A4E2F91C-6B38-4D12-8E7A-3C9B5F1D2E88}}"><cellan:styleOverrides xmlns:cellan="{REFRESH_POLICY_NS}">{}</cellan:styleOverrides></ext>"#,
            esc(&json)
        );
    }
    if !extensions.is_empty() {
        extensions = format!("<extLst>{extensions}</extLst>");
    }

    let data_caption = esc(&opts.data_caption);
    let data_on_rows_attr = if values_on_rows { r#" dataOnRows="1""# } else { "" };
    let grand_caption_attr = opts
        .grand_total_caption
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| format!(r#" grandTotalCaption="{}""#, esc(s)))
        .unwrap_or_default();
    let preserve_fmt_attr = if opts.preserve_formatting { "" } else { r#" preserveFormatting="0""# };
    let show_drill_attr = if opts.show_drill { "" } else { r#" showDrill="0""# };
    let show_headers_attr = if opts.show_headers { "" } else { r#" showHeaders="0""# };
    let show_drop_downs_attr = if opts.show_drop_downs { "" } else { r#" showDropDowns="0""# };
    let indent_val = opts.compact_indent.min(127);
    let page_over_attr = if opts.page_over_then_down { r#" pageOverThenDown="1""# } else { "" };
    let page_wrap_attr = if opts.page_wrap > 0 {
        format!(r#" pageWrap="{}""#, opts.page_wrap)
    } else {
        String::new()
    };
    let mult_flt = u8::from(opts.multiple_field_filters);
    let sub_hidden_attr = if opts.subtotal_hidden_items { r#" subtotalHiddenItems="1""# } else { "" };
    let custom_list_attr = if opts.use_custom_lists { "" } else { r#" customListSort="0""# };
    let grid_drop_attr = if opts.classic_layout { r#" gridDropZones="1""# } else { "" };
    let empty_row_attr = if opts.show_empty_rows { r#" showEmptyRow="1""# } else { "" };
    let empty_col_attr = if opts.show_empty_cols { r#" showEmptyCol="1""# } else { "" };
    let fl_sort_attr = if opts.field_list_sort_az { r#" fieldListSortAscending="1""# } else { "" };
    let print_drill_attr = if opts.print_drill { r#" printDrill="1""# } else { "" };
    let item_print_titles = u8::from(opts.item_print_titles);
    let field_print_titles_attr = if opts.field_print_titles { r#" fieldPrintTitles="1""# } else { "" };
    let enable_drill_attr = if opts.enable_drill { "" } else { r#" enableDrill="0""# };
    let measures_shifted = measure_remap
        .iter()
        .enumerate()
        .any(|(old, new)| *new != Some(old));
    let val_remap_fn: Option<&dyn Fn(usize) -> Option<usize>> =
        measures_shifted.then_some(&remap_measure as &dyn Fn(usize) -> Option<usize>);
    let target_pivot_cf_priorities = collect_target_pivot_cf_priorities(wb, model.target_sheet);
    let preserved_formats = sanitize_preserved_pivot_xml(
        model.preserved_formats_xml.as_deref(),
        "formats",
        "format",
        total_cache_fields,
        &emitted_pivot_field_items,
        &cache_field_items,
        &position_of,
        emitted_data_fields_count,
        val_remap_fn,
        None,
    );
    let preserved_cf = sanitize_preserved_pivot_xml(
        model.preserved_cf_xml.as_deref(),
        "conditionalFormats",
        "conditionalFormat",
        total_cache_fields,
        &emitted_pivot_field_items,
        &cache_field_items,
        &position_of,
        emitted_data_fields_count,
        val_remap_fn,
        Some(&target_pivot_cf_priorities),
    );
    let preserved_chart_formats = sanitize_preserved_pivot_xml(
        model.preserved_chart_formats_xml.as_deref(),
        "chartFormats",
        "chartFormat",
        total_cache_fields,
        &emitted_pivot_field_items,
        &cache_field_items,
        &position_of,
        emitted_data_fields_count,
        val_remap_fn,
        None,
    );
    let preserved_has = |needle: &str| {
        preserved_formats.contains(needle)
            || preserved_cf.contains(needle)
            || preserved_chart_formats.contains(needle)
    };
    let mut preserved_ns_attrs = String::new();
    let has_xr = preserved_has("xr:");
    if preserved_has("mc:") || has_xr {
        preserved_ns_attrs.push_str(
            r#" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006""#,
        );
    }
    if has_xr {
        preserved_ns_attrs.push_str(
            r#" mc:Ignorable="xr" xmlns:xr="http://schemas.microsoft.com/office/spreadsheetml/2014/revision""#,
        );
    }
    if preserved_has("x14:") {
        preserved_ns_attrs.push_str(
            r#" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main""#,
        );
    }
    if preserved_has("xm:") {
        preserved_ns_attrs.push_str(
            r#" xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main""#,
        );
    }
    let chart_format_attr = if !preserved_chart_formats.is_empty() {
        r#" chartFormat="1""#
    } else {
        ""
    };
    let table = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><pivotTableDefinition xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"{preserved_ns_attrs} name=\"{}\" cacheId=\"{cache_id}\" dataCaption=\"{data_caption}\"{data_on_rows_attr}{grand_caption_attr}{preserve_fmt_attr}{show_drill_attr}{show_headers_attr}{show_drop_downs_attr}{page_over_attr}{page_wrap_attr}{sub_hidden_attr}{custom_list_attr}{grid_drop_attr}{empty_row_attr}{empty_col_attr}{fl_sort_attr}{print_drill_attr}{field_print_titles_attr}{enable_drill_attr}{chart_format_attr} updatedVersion=\"6\" minRefreshableVersion=\"3\" createdVersion=\"6\" applyWidthHeightFormats=\"1\" useAutoFormatting=\"{fit}\" itemPrintTitles=\"{item_print_titles}\" indent=\"{indent_val}\" outline=\"{outline_flag}\" outlineData=\"{outline_flag}\" compact=\"{compact_flag}\" compactData=\"{compact_flag}\" multipleFieldFilters=\"{mult_flt}\"{rgrand_attr}{cgrand_attr}{missing_attr}{merge_attr}{error_attr}><location ref=\"{loc}\" firstHeaderRow=\"1\" firstDataRow=\"{first_data_row}\" firstDataCol=\"{first_data_col}\"{page_count_attrs}/><pivotFields count=\"{total_cache_fields}\">{pfields}</pivotFields>{row_fields_xml}{col_fields_xml}{page_fields_xml}{data_fields_section}{preserved_formats}{preserved_cf}{preserved_chart_formats}<pivotTableStyleInfo{style_name_attr} showRowHeaders=\"{r_headers}\" showColHeaders=\"{c_headers}\" showRowStripes=\"{r_stripes}\" showColStripes=\"{c_stripes}\" showLastColumn=\"{last_col}\"/>{filters}{extensions}</pivotTableDefinition>",
        esc(table_name)
    );

    Ok(table)
}

const PRESERVED_XML_WRAP_OPEN: &str = concat!(
    r#"<root xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main""#,
    r#" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#,
    r#" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006""#,
    r#" xmlns:xr="http://schemas.microsoft.com/office/spreadsheetml/2014/revision""#,
    r#" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main""#,
    r#" xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main">"#,
);
const PRESERVED_XML_WRAP_CLOSE: &str = "</root>";
const DATA_FIELD_SENTINEL: u32 = 4_294_967_294;

fn find_open_tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, &b) in s.as_bytes().iter().enumerate() {
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i + 1);
        }
    }
    None
}

fn rebuild_preserved_container(
    wrapped: &str,
    container: roxmltree::Node<'_, '_>,
    kept: &[String],
) -> Option<String> {
    if kept.is_empty() {
        return None;
    }
    let c_range = container.range();
    let c_slice = wrapped.get(c_range.clone())?;
    let open_rel_end = find_open_tag_end(c_slice)?;
    let mut open_tag = c_slice[..open_rel_end].to_owned();
    let count_text = kept.len().to_string();
    if let Some(count_attr) = container.attribute_node("count") {
        let vrange = count_attr.range_value();
        if vrange.start >= c_range.start && vrange.end <= c_range.start + open_rel_end {
            open_tag.replace_range(
                (vrange.start - c_range.start)..(vrange.end - c_range.start),
                &count_text,
            );
        }
    } else if let Some(gt) = open_tag.rfind('>') {
        open_tag.insert_str(gt, &format!(r#" count="{count_text}""#));
    }
    let close_start = c_slice.rfind("</")?;
    let close_tag = &c_slice[close_start..];
    Some(format!("{open_tag}{}{close_tag}", kept.concat()))
}

fn apply_range_edits(
    base: &str,
    base_offset: usize,
    mut edits: Vec<(std::ops::Range<usize>, String)>,
) -> String {
    if edits.is_empty() {
        return base.to_owned();
    }
    edits.sort_by_key(|(r, _)| std::cmp::Reverse(r.start));
    let mut out = base.to_owned();
    let mut last_start = usize::MAX;
    for (r, repl) in edits {
        if r.start < base_offset || r.end < r.start {
            continue;
        }
        let rel_start = r.start - base_offset;
        let rel_end = r.end - base_offset;
        if rel_end > out.len() || rel_end > last_start {
            continue;
        }
        out.replace_range(rel_start..rel_end, &repl);
        last_start = rel_start;
    }
    out
}

pub(crate) fn remap_preserved_xml_fragment(
    raw: &str,
    container_tag: &str,
    child_tag: &str,
    old_n_fields: usize,
    schema_changed: bool,
    field_map: &dyn Fn(usize) -> Option<usize>,
    val_map: Option<&dyn Fn(usize) -> Option<usize>>,
) -> Option<String> {
    if raw.trim().is_empty() {
        return None;
    }
    let wrapped = format!("{PRESERVED_XML_WRAP_OPEN}{raw}{PRESERVED_XML_WRAP_CLOSE}");
    let doc = roxmltree::Document::parse(&wrapped).ok()?;
    let container = doc
        .root_element()
        .children()
        .find(|n| n.has_tag_name(container_tag))?;
    let mut kept = Vec::new();
    for child in container.children().filter(|n| n.has_tag_name(child_tag)) {
        let child_range = child.range();
        let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
        let mut valid = true;
        for area in child.descendants().filter(|n| n.has_tag_name("pivotArea")) {
            if let Some(attr) = area.attribute_node("field") {
                match attr.value().parse::<i64>() {
                    Ok(f) if f == -2 || f == i64::from(DATA_FIELD_SENTINEL) => {}
                    Ok(f) if f >= 0 && (f as usize) < old_n_fields => {
                        match field_map(f as usize) {
                            Some(nf) => {
                                if nf != f as usize {
                                    edits.push((attr.range_value(), nf.to_string()));
                                }
                            }
                            None => {
                                valid = false;
                                break;
                            }
                        }
                    }
                    Ok(_) => {
                        if schema_changed {
                            valid = false;
                            break;
                        }
                    }
                    Err(_) => {
                        valid = false;
                        break;
                    }
                }
            }
            for ref_node in area.descendants().filter(|n| n.has_tag_name("reference")) {
                if let Some(attr) = ref_node.attribute_node("field") {
                    match attr.value().parse::<i64>() {
                        Ok(f) if f == i64::from(DATA_FIELD_SENTINEL) || f == -2 => {
                            if let Some(vm) = val_map {
                                for x in ref_node.children().filter(|n| n.has_tag_name("x")) {
                                    if let Some(v_attr) = x.attribute_node("v") {
                                        let Ok(old_v) = v_attr.value().parse::<usize>() else {
                                            valid = false;
                                            break;
                                        };
                                        match vm(old_v) {
                                            Some(nv) => {
                                                if nv != old_v {
                                                    edits.push((
                                                        v_attr.range_value(),
                                                        nv.to_string(),
                                                    ));
                                                }
                                            }
                                            None => {
                                                valid = false;
                                                break;
                                            }
                                        }
                                    } else {
                                        match vm(0) {
                                            Some(0) => {}
                                            Some(nv) => {
                                                let xr = x.range();
                                                if let Some(slice) = wrapped.get(xr.clone())
                                                    && let Some(end_off) = slice
                                                        .rfind("/>")
                                                        .or_else(|| slice.rfind('>'))
                                                {
                                                    let at = xr.start + end_off;
                                                    edits.push((at..at, format!(r#" v="{nv}""#)));
                                                } else {
                                                    valid = false;
                                                    break;
                                                }
                                            }
                                            None => {
                                                valid = false;
                                                break;
                                            }
                                        }
                                    }
                                }
                                if !valid {
                                    break;
                                }
                            }
                        }
                        Ok(f) if f >= 0 && (f as usize) < old_n_fields => {
                            match field_map(f as usize) {
                                Some(nf) => {
                                    if nf != f as usize {
                                        edits.push((attr.range_value(), nf.to_string()));
                                    }
                                }
                                None => {
                                    valid = false;
                                    break;
                                }
                            }
                        }
                        Ok(_) => {
                            if schema_changed {
                                valid = false;
                                break;
                            }
                        }
                        Err(_) => {
                            valid = false;
                            break;
                        }
                    }
                }
            }
            if !valid {
                break;
            }
        }
        if valid && let Some(slice) = wrapped.get(child_range.clone()) {
            kept.push(apply_range_edits(slice, child_range.start, edits));
        }
    }
    rebuild_preserved_container(&wrapped, container, &kept)
}

fn collect_target_pivot_cf_priorities(wb: &Workbook, target_sheet: usize) -> HashSet<u32> {
    let Some(sh) = wb.sheets.get(target_sheet) else {
        return HashSet::new();
    };
    let blocks = &sh.cf.blocks;
    let mut used: HashSet<u32> = blocks
        .iter()
        .flat_map(|b| b.rules.iter().map(|r| r.priority).filter(|p| *p > 0))
        .collect();
    let mut next = 1u32;
    let mut pivot_priorities = HashSet::new();
    for b in blocks {
        let mut block_prios = Vec::with_capacity(b.rules.len());
        for r in &b.rules {
            if r.priority > 0 {
                block_prios.push(r.priority);
            } else {
                while used.contains(&next) {
                    next += 1;
                }
                used.insert(next);
                block_prios.push(next);
            }
        }
        if b.pivot && !b.ranges.is_empty() && !b.rules.is_empty() {
            pivot_priorities.extend(block_prios);
        }
    }
    pivot_priorities
}

#[allow(clippy::too_many_arguments)]
fn sanitize_preserved_pivot_xml(
    raw: Option<&str>,
    container_tag: &str,
    child_tag: &str,
    total_cache_fields: usize,
    pivot_field_items: &[usize],
    cache_field_items: &[usize],
    position_of: &dyn Fn(usize, usize) -> usize,
    data_fields_count: usize,
    val_remap: Option<&dyn Fn(usize) -> Option<usize>>,
    required_cf_priorities: Option<&HashSet<u32>>,
) -> String {
    let Some(raw) = raw.filter(|s| !s.trim().is_empty()) else {
        return String::new();
    };
    let wrapped = format!("{PRESERVED_XML_WRAP_OPEN}{raw}{PRESERVED_XML_WRAP_CLOSE}");
    let Ok(doc) = roxmltree::Document::parse(&wrapped) else {
        return String::new();
    };
    let Some(container) = doc
        .root_element()
        .children()
        .find(|n| n.has_tag_name(container_tag))
    else {
        return String::new();
    };
    let mut kept = Vec::new();
    for child in container.children().filter(|n| n.has_tag_name(child_tag)) {
        if let Some(valid_prios) = required_cf_priorities {
            let prio_ok = child
                .attribute("priority")
                .and_then(|s| s.parse::<u32>().ok())
                .is_some_and(|p| valid_prios.contains(&p));
            if !prio_ok {
                continue;
            }
        }
        let child_range = child.range();
        let mut edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
        let mut valid = true;
        let mut area_count = 0usize;
        for area in child.descendants().filter(|n| n.has_tag_name("pivotArea")) {
            area_count += 1;
            let area_is_data_field = if let Some(raw_f) = area.attribute("field") {
                match raw_f.parse::<i64>() {
                    Ok(f) if f == -2 || f == i64::from(DATA_FIELD_SENTINEL) => {
                        if data_fields_count == 0 {
                            valid = false;
                            break;
                        }
                        true
                    }
                    Ok(f) if f >= 0 && (f as usize) < total_cache_fields => false,
                    _ => {
                        valid = false;
                        break;
                    }
                }
            } else {
                false
            };
            let use_cache_index = matches!(area.attribute("cacheIndex"), Some("1" | "true"));
            for ref_node in area.descendants().filter(|n| n.has_tag_name("reference")) {
                if let Some(raw_f) = ref_node.attribute("field") {
                    match raw_f.parse::<i64>() {
                        Ok(f) if f == i64::from(DATA_FIELD_SENTINEL) || f == -2 => {
                            if data_fields_count == 0 {
                                valid = false;
                                break;
                            }
                            for x in ref_node.children().filter(|n| n.has_tag_name("x")) {
                                let old_v = match x.attribute("v") {
                                    Some(s) => match s.parse::<usize>() {
                                        Ok(v) => v,
                                        Err(_) => {
                                            valid = false;
                                            break;
                                        }
                                    },
                                    None => 0,
                                };
                                let resolved_v = match val_remap {
                                    Some(vm) => match vm(old_v) {
                                        Some(nv) => {
                                            if nv != old_v {
                                                if let Some(v_attr) = x.attribute_node("v") {
                                                    edits.push((
                                                        v_attr.range_value(),
                                                        nv.to_string(),
                                                    ));
                                                } else if let Some(slice) =
                                                    wrapped.get(x.range())
                                                    && let Some(end_off) = slice
                                                        .rfind("/>")
                                                        .or_else(|| slice.rfind('>'))
                                                {
                                                    let at = x.range().start + end_off;
                                                    edits.push((at..at, format!(r#" v="{nv}""#)));
                                                } else {
                                                    valid = false;
                                                    break;
                                                }
                                            }
                                            nv
                                        }
                                        None => {
                                            valid = false;
                                            break;
                                        }
                                    },
                                    None => old_v,
                                };
                                if resolved_v >= data_fields_count {
                                    valid = false;
                                    break;
                                }
                            }
                        }
                        Ok(f) if f >= 0 && (f as usize) < total_cache_fields => {
                            let fi = f as usize;
                            let limit = if use_cache_index {
                                cache_field_items.get(fi).copied().unwrap_or(0)
                            } else {
                                pivot_field_items.get(fi).copied().unwrap_or(0)
                            };
                            for x in ref_node.children().filter(|n| n.has_tag_name("x")) {
                                let v = match x.attribute("v") {
                                    Some(s) => match s.parse::<usize>() {
                                        Ok(v) => v,
                                        Err(_) => {
                                            valid = false;
                                            break;
                                        }
                                    },
                                    None => 0,
                                };
                                let mapped = if use_cache_index { v } else { position_of(fi, v) };
                                if mapped >= limit {
                                    valid = false;
                                    break;
                                }
                                if mapped != v {
                                    if let Some(attr) = x.attribute_node("v") {
                                        edits.push((attr.range_value(), mapped.to_string()));
                                    } else {
                                        let at = x.range().start + wrapped[x.range()].find([' ', '\t', '\r', '\n', '/', '>']).unwrap();
                                        edits.push((at..at, format!(r#" v="{mapped}""#)));
                                    }
                                }
                            }
                        }
                        _ => {
                            valid = false;
                            break;
                        }
                    }
                } else {
                    let mut x_iter = ref_node.children().filter(|n| n.has_tag_name("x"));
                    if let Some(first_x) = x_iter.next() {
                        if !area_is_data_field {
                            valid = false;
                            break;
                        }
                        for x in std::iter::once(first_x).chain(x_iter) {
                            let v = match x.attribute("v") {
                                Some(s) => match s.parse::<usize>() {
                                    Ok(v) => v,
                                    Err(_) => {
                                        valid = false;
                                        break;
                                    }
                                },
                                None => 0,
                            };
                            if v >= data_fields_count {
                                valid = false;
                                break;
                            }
                        }
                    }
                }
                if !valid {
                    break;
                }
            }
            if !valid {
                break;
            }
        }
        if required_cf_priorities.is_some() && area_count == 0 {
            valid = false;
        }
        if valid && let Some(slice) = wrapped.get(child_range.clone()) {
            kept.push(apply_range_edits(slice, child_range.start, edits));
        }
    }
    rebuild_preserved_container(&wrapped, container, &kept).unwrap_or_default()
}

fn ooxml_field_subtotal_attr(agg: crate::pivot::Agg) -> Option<(&'static str, &'static str)> {
    use crate::pivot::Agg::*;
    match agg {
        Sum => Some(("sumSubtotal", "sum")),
        Count => Some(("countASubtotal", "countA")),
        Avg => Some(("avgSubtotal", "avg")),
        Max => Some(("maxSubtotal", "max")),
        Min => Some(("minSubtotal", "min")),
        Product => Some(("productSubtotal", "product")),
        CountNums => Some(("countSubtotal", "count")),
        StdDev => Some(("stdDevSubtotal", "stdDev")),
        StdDevP => Some(("stdDevPSubtotal", "stdDevP")),
        Var => Some(("varSubtotal", "var")),
        VarP => Some(("varPSubtotal", "varP")),
        _ => None,
    }
}

fn show_as_xml(mode: ShowAs) -> (String, String) {
    let mut attributes = String::new();
    let mut end = "/>".to_string();
    if let Some(value) = mode.xml() {
        if matches!(
            mode,
            ShowAs::PercentOfParentRow
                | ShowAs::PercentOfParentCol
                | ShowAs::PercentOfParent
                | ShowAs::PercentRunningTotal
                | ShowAs::RankAsc
                | ShowAs::RankDesc
        ) {
            end = format!(
                r#"><extLst><ext uri="{X14_MEASURE}"><x14:dataField xmlns:x14="{X14_NS}" pivotShowAs="{value}"/></ext></extLst></dataField>"#
            );
        } else {
            attributes = format!(r#" showDataAs="{value}""#);
        }
    }
    (attributes, end)
}

// Slab scans append rows in order. A column with a few values near the sheet
// limits must not reserve a row-sized vector for every empty field.
enum RecordValues<T> {
    Sparse(Vec<(u32, T)>),
    Dense { values: Vec<T>, present: Vec<u64> },
}

impl<T: Copy + Default> RecordValues<T> {
    fn new() -> Self {
        Self::Sparse(Vec::new())
    }

    fn put(&mut self, row: usize, value: T, len: usize) {
        match self {
            Self::Sparse(entries) => {
                debug_assert!(entries.last().is_none_or(|&(r, _)| (r as usize) < row));
                entries.push((row as u32, value));
                if entries.len() * 4 >= len {
                    let mut values = vec![T::default(); len];
                    let mut present = vec![0u64; len.div_ceil(64)];
                    for &(i, v) in entries.iter() {
                        let i = i as usize;
                        values[i] = v;
                        present[i / 64] |= 1 << (i % 64);
                    }
                    *self = Self::Dense { values, present };
                }
            }
            Self::Dense { values, present } => {
                values[row] = value;
                present[row / 64] |= 1 << (row % 64);
            }
        }
    }

    fn get(&self, row: usize) -> Option<T> {
        match self {
            Self::Sparse(entries) => entries
                .binary_search_by_key(&(row as u32), |&(i, _)| i)
                .ok()
                .map(|i| entries[i].1),
            Self::Dense { values, present } => {
                (present[row / 64] & (1 << (row % 64)) != 0).then(|| values[row])
            }
        }
    }

    #[cfg(test)]
    fn bytes(&self) -> usize {
        match self {
            Self::Sparse(entries) => entries.capacity() * size_of::<(u32, T)>(),
            Self::Dense { values, present } => {
                values.capacity() * size_of::<T>() + present.capacity() * size_of::<u64>()
            }
        }
    }
}

enum ColBuildOut {
    Numeric {
        vals: RecordValues<f64>,
        bounds: Option<(f64, f64)>,
        has_blank: bool,
    },
    Shared {
        items: CacheItems,
        ids: RecordValues<u32>,
        blank_id: Option<u32>,
    },
}

enum RecCol {
    Numeric { vals: RecordValues<f64> },
    Shared { ids: RecordValues<u32>, blank_id: Option<u32> },
}

pub(crate) fn trim_trailing_empty_rows(sheet: &Sheet, r1: u32, c1: u32, r2: u32, c2: u32) -> u32 {
    let first_rec = r1.saturating_add(1);
    if first_rec > r2 {
        return r1;
    }
    let Some((_, _, ur2, _)) = sheet.used_bounds() else {
        return r1;
    };
    let scan_hi = r2.min(ur2);
    if scan_hi < first_rec {
        return r1;
    }
    let p_lo = first_rec / PAGE_ROWS;
    let p_hi = scan_hi / PAGE_ROWS;
    let mut max_pop: Option<u32> = None;
    for (pi, page) in sheet.cells().iter_pages_in(p_lo, p_hi) {
        let base = pi * PAGE_ROWS;
        let lo = first_rec.saturating_sub(base) as usize;
        let hi_excl = ((scan_hi - base) as usize + 1).min(PAGE_ROWS as usize);
        if lo >= hi_excl {
            continue;
        }
        for (_, slab) in page.cols.iter_entries_in(c1, c2) {
            match slab.as_ref() {
                ColSlab::Numbers(ns) => {
                    if let Some(off) = ns.prev_occupied_before(hi_excl)
                        && (off as usize) >= lo
                    {
                        let r = base + off;
                        max_pop = Some(max_pop.map_or(r, |m| m.max(r)));
                    }
                }
                ColSlab::Values(vs) => {
                    if let Some(off) = vs.prev_occupied_before(hi_excl)
                        && (off as usize) >= lo
                    {
                        let r = base + off;
                        max_pop = Some(max_pop.map_or(r, |m| m.max(r)));
                    }
                }
                ColSlab::Mixed(cs) => {
                    let mut cur_hi = hi_excl;
                    while let Some(off) = cs.prev_occupied_before(cur_hi) {
                        if (off as usize) < lo {
                            break;
                        }
                        if cs
                            .get_cell(off as usize)
                            .is_some_and(|c| !matches!(c.value, Value::Empty))
                        {
                            let r = base + off;
                            max_pop = Some(max_pop.map_or(r, |m| m.max(r)));
                            break;
                        }
                        cur_hi = off as usize;
                    }
                }
            }
        }
    }
    max_pop.unwrap_or(r1)
}

fn col_slabs_pure_numeric(
    col_slabs: &[Option<&ColSlab>],
    p_lo: u32,
    first_rec_row: u32,
    rec_r2: u32,
) -> bool {
    for (idx, slab_opt) in col_slabs.iter().enumerate() {
        let Some(slab) = *slab_opt else {
            continue;
        };
        let base = (p_lo + idx as u32) * PAGE_ROWS;
        let lo = first_rec_row.saturating_sub(base) as usize;
        let hi = (rec_r2 - base).min(PAGE_ROWS - 1) as usize;
        match slab {
            ColSlab::Numbers(_) => {}
            ColSlab::Values(vs) => {
                if vs.is_dict_text() {
                    if vs.has_any_in(lo, (hi + 1).min(vs.len())) {
                        return false;
                    }
                    continue;
                }
                let end = (hi + 1).min(vs.len());
                if lo >= end {
                    continue;
                }
                let hi_idx = end - 1;
                for w in (lo / 64)..=(hi_idx / 64) {
                    let mut bits = vs.present[w];
                    if w == lo / 64 {
                        bits &= !0u64 << (lo % 64);
                    }
                    if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                        bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                    }
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        if let Some(v) = vs.get_val(w * 64 + tz)
                            && !matches!(v, Value::Empty | Value::Number(_))
                        {
                            return false;
                        }
                    }
                }
            }
            ColSlab::Mixed(cs) => {
                let end = (hi + 1).min(cs.len());
                if lo >= end {
                    continue;
                }
                let hi_idx = end - 1;
                let pm = cs.row_mask();
                for w in (lo / 64)..=(hi_idx / 64) {
                    let mut bits = pm[w];
                    if w == lo / 64 {
                        bits &= !0u64 << (lo % 64);
                    }
                    if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                        bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                    }
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        bits &= bits - 1;
                        if let Some(cell) = cs.get_cell(w * 64 + tz)
                            && !matches!(cell.value, Value::Empty | Value::Number(_))
                        {
                            return false;
                        }
                    }
                }
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn build_one_column(
    sheet: &Sheet,
    date_system: DateSystem,
    date_styles: &crate::pivot_field_filter::date::DateStyles,
    any_date_style: bool,
    any_row_date: bool,
    first_rec_row: u32,
    rec_r2: u32,
    col: u32,
    value_only: bool,
    collect_records: bool,
) -> ColBuildOut {
    let n_records = if rec_r2 >= first_rec_row {
        (rec_r2 - first_rec_row + 1) as usize
    } else {
        0
    };
    if n_records == 0 {
        return if value_only {
            ColBuildOut::Numeric {
                vals: RecordValues::new(),
                bounds: None,
                has_blank: false,
            }
        } else {
            ColBuildOut::Shared {
                items: CacheItems::default(),
                ids: RecordValues::new(),
                blank_id: None,
            }
        };
    }

    let p_lo = first_rec_row / PAGE_ROWS;
    let p_hi = rec_r2 / PAGE_ROWS;
    let col_slabs = sheet.cells().col_page_slices(col, p_lo, p_hi);
    let is_numeric = value_only && col_slabs_pure_numeric(&col_slabs, p_lo, first_rec_row, rec_r2);

    if is_numeric {
        let mut vals = RecordValues::new();
        let mut bounds: Option<(f64, f64)> = None;
        let mut found = 0usize;
        for (page_idx, slab_opt) in col_slabs.iter().enumerate() {
            let Some(slab) = *slab_opt else {
                continue;
            };
            let pi = p_lo + page_idx as u32;
            let base = pi * PAGE_ROWS;
            let lo = first_rec_row.saturating_sub(base) as usize;
            let hi = (rec_r2 - base).min(PAGE_ROWS - 1) as usize;
            let end = (hi + 1).min(slab.len());
            if lo >= end {
                continue;
            }
            let hi_idx = end - 1;
            match slab {
                ColSlab::Numbers(ns) => {
                    for w in (lo / 64)..=(hi_idx / 64) {
                        let mut bits = ns.present[w];
                        if w == lo / 64 {
                            bits &= !0u64 << (lo % 64);
                        }
                        if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                            bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                        }
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let r_off = w * 64 + tz;
                            let n = ns.get_present(r_off);
                            if collect_records {
                                let row_idx = (base + r_off as u32 - first_rec_row) as usize;
                                vals.put(row_idx, n, n_records);
                            }
                            found += 1;
                            bounds = Some(match bounds {
                                Some((mn, mx)) => (mn.min(n), mx.max(n)),
                                None => (n, n),
                            });
                        }
                    }
                }
                ColSlab::Values(vs) => {
                    for w in (lo / 64)..=(hi_idx / 64) {
                        let mut bits = vs.present[w];
                        if w == lo / 64 {
                            bits &= !0u64 << (lo % 64);
                        }
                        if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                            bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                        }
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let r_off = w * 64 + tz;
                            if let Some(Value::Number(n)) = vs.get_val(r_off) {
                                if collect_records {
                                    let row_idx = (base + r_off as u32 - first_rec_row) as usize;
                                    vals.put(row_idx, *n, n_records);
                                }
                                found += 1;
                            bounds = Some(match bounds {
                                    Some((mn, mx)) => (mn.min(*n), mx.max(*n)),
                                    None => (*n, *n),
                                });
                            }
                        }
                    }
                }
                ColSlab::Mixed(cs) => {
                    let pm = cs.row_mask();
                    for w in (lo / 64)..=(hi_idx / 64) {
                        let mut bits = pm[w];
                        if w == lo / 64 {
                            bits &= !0u64 << (lo % 64);
                        }
                        if w == hi_idx / 64 && (hi_idx % 64) < 63 {
                            bits &= (1u64 << ((hi_idx % 64) + 1)) - 1;
                        }
                        while bits != 0 {
                            let tz = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            let r_off = w * 64 + tz;
                            if let Some(cell) = cs.get_cell(r_off)
                                && let Value::Number(n) = cell.value
                            {
                                if collect_records {
                                    let row_idx = (base + r_off as u32 - first_rec_row) as usize;
                                    vals.put(row_idx, n, n_records);
                                }
                                found += 1;
                            bounds = Some(match bounds {
                                    Some((mn, mx)) => (mn.min(n), mx.max(n)),
                                    None => (n, n),
                                });
                            }
                        }
                    }
                }
            }
        }
        return ColBuildOut::Numeric { vals, bounds, has_blank: found < n_records };
    }

    // Shared dictionary column: single columnar pass with fast FxHash dedup + cached date styles.
    let mut items = CacheItems::default();
    let mut ids = RecordValues::new();
    let mut blank_id: Option<u32> = None;
    let mut ptr_cache: FxHashMap<usize, u32> = FxHashMap::default();
    let mut str_cache: FxHashMap<&str, u32> = FxHashMap::default();
    let mut num_cache: FxHashMap<u64, u32> = FxHashMap::default();
    let mut date_cache: FxHashMap<u64, u32> = FxHashMap::default();
    let mut bool_ids: [Option<u32>; 2] = [None, None];
    let mut err_ids: Vec<(crate::formula::ErrKind, u32)> = Vec::new();

    #[inline]
    fn ensure_blank(items: &mut CacheItems, blank_id: &mut Option<u32>) {
        if blank_id.is_none() {
            let id = items.insert(&Value::Empty, false) as u32;
            *blank_id = Some(id);
        }
    }

    let mut intern_num = |n: f64, is_date_style: bool, items: &mut CacheItems| -> u32 {
        let bits = if n == 0.0 { 0u64 } else { n.to_bits() };
        if is_date_style {
            if let Some(&id) = date_cache.get(&bits) {
                return id;
            }
            if crate::formula::serial_to_date_in(date_system, n).is_some() {
                let id = items.insert(&Value::Number(n), true) as u32;
                date_cache.insert(bits, id);
                return id;
            }
        }
        if let Some(&id) = num_cache.get(&bits) {
            return id;
        }
        let id = items.insert(&Value::Number(n), false) as u32;
        num_cache.insert(bits, id);
        id
    };

    #[derive(Clone, Copy)]
    enum PageDateMode {
        AllFalse,
        AllTrue,
        PerRow,
    }

    let col_fb_date = any_date_style
        && date_styles.contains(sheet.col_styles.get(&col).copied().unwrap_or(0));

    for (page_idx, slab_opt) in col_slabs.iter().enumerate() {
        let pi = p_lo + page_idx as u32;
        let base = pi * PAGE_ROWS;
        let lo = first_rec_row.saturating_sub(base) as usize;
        let hi = (rec_r2 - base).min(PAGE_ROWS - 1) as usize;
        let Some(slab) = *slab_opt else {
            ensure_blank(&mut items, &mut blank_id);
            continue;
        };

        let page_date = if !any_date_style {
            PageDateMode::AllFalse
        } else {
            match sheet.styles.page_col(pi, col).map(Arc::as_ref) {
                Some(StyleColumn::Uniform(sid)) => {
                    if date_styles.contains(*sid) {
                        PageDateMode::AllTrue
                    } else {
                        PageDateMode::AllFalse
                    }
                }
                None if !any_row_date => {
                    if col_fb_date {
                        PageDateMode::AllTrue
                    } else {
                        PageDateMode::AllFalse
                    }
                }
                _ => PageDateMode::PerRow,
            }
        };

        match slab {
            ColSlab::Values(vs) if vs.is_dict_text() => {
                let (codes, dict) = vs.dict_text().unwrap();
                let mut dict_to_id = [u32::MAX; crate::store::DICT_TEXT_TABLE_LEN];
                let code_len = codes.len();
                for r_off in lo..=hi {
                    let row_idx = (base + r_off as u32 - first_rec_row) as usize;
                    if r_off >= code_len {
                        ensure_blank(&mut items, &mut blank_id);
                        continue;
                    }
                    let code = codes[r_off] as usize;
                    if code == 0 {
                        ensure_blank(&mut items, &mut blank_id);
                        continue;
                    }
                    let mut cid = dict_to_id[code];
                    if cid == u32::MAX {
                        cid = match &dict[code] {
                            Value::Text(s) => {
                                let shared = Arc::strong_count(s) > 1;
                                let ptr = Arc::as_ptr(s) as *const () as usize;
                                if shared
                                    && let Some(&existing) = ptr_cache.get(&ptr)
                                {
                                    existing
                                } else if let Some(&existing) = str_cache.get(s.as_ref()) {
                                    if shared {
                                        ptr_cache.insert(ptr, existing);
                                    }
                                    existing
                                } else {
                                    let id = items.insert(&dict[code], false) as u32;
                                    str_cache.insert(s.as_ref(), id);
                                    if shared {
                                        ptr_cache.insert(ptr, id);
                                    }
                                    id
                                }
                            }
                            other => {
                                let id = items.insert(other, false) as u32;
                                id
                            }
                        };
                        dict_to_id[code] = cid;
                    }
                    if collect_records {
                        ids.put(row_idx, cid, n_records);
                    }
                }
            }
            ColSlab::Numbers(ns) => {
                let nlen = ns.len();
                for r_off in lo..=hi {
                    let row_idx = (base + r_off as u32 - first_rec_row) as usize;
                    if r_off >= nlen || (ns.present[r_off / 64] & (1u64 << (r_off % 64))) == 0 {
                        ensure_blank(&mut items, &mut blank_id);
                        continue;
                    }
                    let is_d = match page_date {
                        PageDateMode::AllFalse => false,
                        PageDateMode::AllTrue => true,
                        PageDateMode::PerRow => {
                            date_styles.contains(sheet.style_of(base + r_off as u32, col))
                        }
                    };
                    let id = intern_num(ns.get_present(r_off), is_d, &mut items);
                    if collect_records {
                        ids.put(row_idx, id, n_records);
                    }
                }
            }
            ColSlab::Values(vs) => {
                let vlen = vs.len();
                for r_off in lo..=hi {
                    let row_idx = (base + r_off as u32 - first_rec_row) as usize;
                    let Some(v) = (r_off < vlen).then(|| vs.get_val(r_off)).flatten() else {
                        ensure_blank(&mut items, &mut blank_id);
                        continue;
                    };
                    match v {
                        Value::Empty => ensure_blank(&mut items, &mut blank_id),
                        Value::Number(n) => {
                            let is_d = match page_date {
                                PageDateMode::AllFalse => false,
                                PageDateMode::AllTrue => true,
                                PageDateMode::PerRow => {
                                    date_styles.contains(sheet.style_of(base + r_off as u32, col))
                                }
                            };
                            let id = intern_num(*n, is_d, &mut items);
                            if collect_records {
                                ids.put(row_idx, id, n_records);
                            }
                        }
                        Value::Text(s) => {
                            let shared = Arc::strong_count(s) > 1;
                            let ptr = Arc::as_ptr(s) as *const () as usize;
                            let id = if shared
                                && let Some(&existing) = ptr_cache.get(&ptr)
                            {
                                existing
                            } else if let Some(&existing) = str_cache.get(s.as_ref()) {
                                if shared {
                                    ptr_cache.insert(ptr, existing);
                                }
                                existing
                            } else {
                                let id = items.insert(v, false) as u32;
                                str_cache.insert(s.as_ref(), id);
                                if shared {
                                    ptr_cache.insert(ptr, id);
                                }
                                id
                            };
                            if collect_records {
                                ids.put(row_idx, id, n_records);
                            }
                        }
                        Value::Bool(b) => {
                            let slot = &mut bool_ids[usize::from(*b)];
                            let id = *slot.get_or_insert_with(|| {
                                let id = items.insert(v, false) as u32;
                                id
                            });
                            if collect_records {
                                ids.put(row_idx, id, n_records);
                            }
                        }
                        Value::Error(e) => {
                            let id = if let Some(&(_, id)) = err_ids.iter().find(|&&(ek, _)| ek == *e)
                            {
                                id
                            } else {
                                let id = items.insert(v, false) as u32;
                                err_ids.push((*e, id));
                                id
                            };
                            if collect_records {
                                ids.put(row_idx, id, n_records);
                            }
                        }
                    }
                }
            }
            ColSlab::Mixed(cs) => {
                let clen = cs.len();
                for r_off in lo..=hi {
                    let row_idx = (base + r_off as u32 - first_rec_row) as usize;
                    let Some(cell) = (r_off < clen).then(|| cs.get_cell(r_off)).flatten() else {
                        ensure_blank(&mut items, &mut blank_id);
                        continue;
                    };
                    match &cell.value {
                        Value::Empty => ensure_blank(&mut items, &mut blank_id),
                        Value::Number(n) => {
                            let is_d = match page_date {
                                PageDateMode::AllFalse => false,
                                PageDateMode::AllTrue => true,
                                PageDateMode::PerRow => {
                                    date_styles.contains(sheet.style_of(base + r_off as u32, col))
                                }
                            };
                            let id = intern_num(*n, is_d, &mut items);
                            if collect_records {
                                ids.put(row_idx, id, n_records);
                            }
                        }
                        Value::Text(s) => {
                            let shared = Arc::strong_count(s) > 1;
                            let ptr = Arc::as_ptr(s) as *const () as usize;
                            let id = if shared
                                && let Some(&existing) = ptr_cache.get(&ptr)
                            {
                                existing
                            } else if let Some(&existing) = str_cache.get(s.as_ref()) {
                                if shared {
                                    ptr_cache.insert(ptr, existing);
                                }
                                existing
                            } else {
                                let id = items.insert(&cell.value, false) as u32;
                                str_cache.insert(s.as_ref(), id);
                                if shared {
                                    ptr_cache.insert(ptr, id);
                                }
                                id
                            };
                            if collect_records {
                                ids.put(row_idx, id, n_records);
                            }
                        }
                        Value::Bool(b) => {
                            let slot = &mut bool_ids[usize::from(*b)];
                            let id = *slot.get_or_insert_with(|| {
                                let id = items.insert(&cell.value, false) as u32;
                                id
                            });
                            if collect_records {
                                ids.put(row_idx, id, n_records);
                            }
                        }
                        Value::Error(e) => {
                            let id = if let Some(&(_, id)) = err_ids.iter().find(|&&(ek, _)| ek == *e)
                            {
                                id
                            } else {
                                let id = items.insert(&cell.value, false) as u32;
                                err_ids.push((*e, id));
                                id
                            };
                            if collect_records {
                                ids.put(row_idx, id, n_records);
                            }
                        }
                    }
                }
            }
        }
    }

    ColBuildOut::Shared { items, ids, blank_id }
}

#[allow(clippy::too_many_arguments)]
fn build_column_records(
    sheet: &Sheet,
    date_system: DateSystem,
    date_styles: &crate::pivot_field_filter::date::DateStyles,
    any_date_style: bool,
    any_row_date: bool,
    first_rec_row: u32,
    rec_r2: u32,
    c1: u32,
    n_fields: usize,
    value_col_set: &FxHashSet<u32>,
    non_value_only_cols: &FxHashSet<u32>,
    collect_records: bool,
) -> Vec<ColBuildOut> {
    let n_records = if rec_r2 >= first_rec_row {
        (rec_r2 - first_rec_row + 1) as usize
    } else {
        0
    };
    let workers = data_pool::max_workers().min(n_fields);
    if workers >= 2 && n_records >= 2_048 {
        let mut slots: Vec<Option<ColBuildOut>> = (0..n_fields).map(|_| None).collect();
        let slots_ptr = slots.as_mut_ptr() as usize;
        let next_col = AtomicUsize::new(0);
        data_pool::run_parallel(workers, |_| {
            loop {
                let i = next_col.fetch_add(1, Ordering::Relaxed);
                if i >= n_fields {
                    break;
                }
                let col = c1 + i as u32;
                let value_only =
                    value_col_set.contains(&col) && !non_value_only_cols.contains(&col);
                let out = build_one_column(
                    sheet,
                    date_system,
                    date_styles,
                    any_date_style,
                    any_row_date,
                    first_rec_row,
                    rec_r2,
                    col,
                    value_only,
                    collect_records,
                );
                // Safety: each index `i` is claimed at most once across all workers.
                unsafe {
                    *(slots_ptr as *mut Option<ColBuildOut>).add(i) = Some(out);
                }
            }
        });
        slots.into_iter().map(Option::unwrap).collect()
    } else {
        (0..n_fields)
            .map(|i| {
                let col = c1 + i as u32;
                let value_only =
                    value_col_set.contains(&col) && !non_value_only_cols.contains(&col);
                build_one_column(
                    sheet,
                    date_system,
                    date_styles,
                    any_date_style,
                    any_row_date,
                    first_rec_row,
                    rec_r2,
                    col,
                    value_only,
                    collect_records,
                )
            })
            .collect()
    }
}

#[allow(clippy::too_many_arguments)]
fn write_cache_field_xml(
    out: &mut String,
    name: &str,
    is_numeric: bool,
    bounds: Option<(f64, f64)>,
    has_blank: bool,
    shared: &CacheItems,
    date_system: DateSystem,
    grouped_dates: bool,
    base_group: Option<usize>,
) {
    let as_dates = grouped_dates || shared.uses_date_format();
    let _ = write!(
        out,
        r#"<cacheField name="{}" numFmtId="{}">"#,
        esc(name),
        if as_dates { 14 } else { 0 }
    );
    if is_numeric {
        cache_items::append_numeric_xml(out, bounds, has_blank, date_system);
    } else {
        shared.append_xml(out, date_system, grouped_dates);
    }
    if let Some(parent) = base_group {
        let _ = write!(out, r#"<fieldGroup par="{parent}"/>"#);
    }
    out.push_str("</cacheField>");
}

#[inline]
fn push_u32_bytes(out: &mut Vec<u8>, mut v: u32) {
    if v < 10 {
        out.push(b'0' + v as u8);
        return;
    }
    let mut tmp = [0u8; 10];
    let mut len = 0usize;
    while v > 0 {
        tmp[len] = b'0' + (v % 10) as u8;
        len += 1;
        v /= 10;
    }
    for i in (0..len).rev() {
        out.push(tmp[i]);
    }
}

#[inline]
fn push_i64_bytes(out: &mut Vec<u8>, v: i64) {
    let mut mag = if v < 0 {
        out.push(b'-');
        v.unsigned_abs()
    } else {
        v as u64
    };
    if mag < 10 {
        out.push(b'0' + mag as u8);
        return;
    }
    let mut tmp = [0u8; 20];
    let mut len = 0usize;
    while mag > 0 {
        tmp[len] = b'0' + (mag % 10) as u8;
        len += 1;
        mag /= 10;
    }
    for i in (0..len).rev() {
        out.push(tmp[i]);
    }
}

#[inline]
fn push_f64_bytes(out: &mut Vec<u8>, n: f64) {
    if n == 0.0 {
        if n.is_sign_negative() {
            out.extend_from_slice(b"-0");
        } else {
            out.push(b'0');
        }
        return;
    }
    let iv = n as i64;
    if (iv as f64) == n && iv.unsigned_abs() < 10_000_000_000_000_000 {
        push_i64_bytes(out, iv);
    } else if n.is_finite() {
        let _ = serde_json::to_writer(&mut *out, &n);
    } else {
        use std::io::Write as _;
        let _ = write!(out, "{n}");
    }
}

fn write_record_rows_chunk(out: &mut Vec<u8>, cols: &[RecCol], r_start: usize, r_end: usize) {
    for r in r_start..r_end {
        out.extend_from_slice(b"<r>");
        for col in cols {
            match col {
                RecCol::Numeric { vals } => {
                    if let Some(value) = vals.get(r) {
                        out.extend_from_slice(b"<n v=\"");
                        push_f64_bytes(out, value);
                        out.extend_from_slice(b"\"/>");
                    } else {
                        out.extend_from_slice(b"<m/>");
                    }
                }
                RecCol::Shared { ids, blank_id } => {
                    match ids.get(r).or(*blank_id) {
                        Some(idx) => {
                            out.extend_from_slice(b"<x v=\"");
                            push_u32_bytes(out, idx);
                            out.extend_from_slice(b"\"/>");
                        }
                        None => out.extend_from_slice(b"<m/>"),
                    }
                }
            }
        }
        out.extend_from_slice(b"</r>");
    }
}

/// Keep only field values during package staging. Record XML contains only
/// generated indices and numbers, so the ZIP writer needs no text sanitization.
pub(crate) struct RecordStream {
    n_records: usize,
    cols: Vec<RecCol>,
}

impl RecordStream {
    pub(crate) fn write(&self, out: &mut dyn std::io::Write) -> std::io::Result<()> {
        let n_records = self.n_records;
        let prefix = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><pivotCacheRecords xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" count=\"{n_records}\">"
        );
        out.write_all(prefix.as_bytes())?;
        const CHUNK_BYTES: usize = 32 * 1024;
        let rows = (CHUNK_BYTES / (self.cols.len() * 16 + 8)).max(1);
        let mut buf = Vec::with_capacity(CHUNK_BYTES.min((self.cols.len() * 16 + 8).saturating_mul(n_records)));
        for start in (0..n_records).step_by(rows) {
            buf.clear();
            write_record_rows_chunk(&mut buf, &self.cols, start, (start + rows).min(n_records));
            out.write_all(&buf)?;
        }
        #[cfg(test)]
        crate::m5p2b_s_work::add(
            buf.capacity() + self.cols.capacity() * size_of::<RecCol>()
                + self.cols.iter().map(|col| match col {
                    RecCol::Numeric { vals } => vals.bytes(),
                    RecCol::Shared { ids, .. } => ids.bytes(),
                }).sum::<usize>()
        );
        out.write_all(b"</pivotCacheRecords>")
    }

    // Only callers explicitly requesting an XML string pay for materializing it.
    pub(crate) fn xml(&self) -> String {
        let mut buf = Vec::new();
        self.write(&mut buf).expect("in-memory pivot records");
        #[cfg(test)]
        crate::m5p2b_s_work::add(buf.capacity());
        String::from_utf8(buf).expect("pivotCacheRecords XML is pure ASCII/UTF-8")
    }

    pub(crate) fn head(&self, limit: usize) -> Vec<u8> {
        let mut buf = vec![0; limit];
        let mut target = buf.as_mut_slice();
        // A full slice stops the stream with WriteZero.
        if let Err(err) = self.write(&mut target) {
            debug_assert_eq!(err.kind(), std::io::ErrorKind::WriteZero);
        }
        let read = limit - target.len();
        buf.truncate(read);
        buf
    }
}

#[cfg(test)]
mod rt_pivot_tests {
    use super::*;
    use crate::cf::{CfBlock, CfKind, CfOp, CfRule};
    use crate::model::{Cell, Sheet, Value, Workbook};
    use crate::pivot::{Agg, GroupBy};
    use crate::pivot_engine::{
        FieldSortMode, PivotSlicerSpec, PivotTableModel, TopNFilter, TopNKind, TopNMode,
        next_pivot_id,
    };
    use crate::pivot_field_filter::PivotPredicate;
    use crate::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
    use crate::sort_filter::CmpOp;

    fn sample_wb() -> Workbook {
        let mut wb = Workbook::new_blank();
        {
            let sh = &mut wb.sheets[0];
            sh.name = "Data".into();
            for (c, h) in ["Region", "Category", "Sales", "Qty"].iter().enumerate() {
                sh.set(0, c as u32, Cell { value: Value::Text((*h).into()), formula: None });
            }
            let rows = [
                ("East", "Food", 100.0, 2.0),
                ("West", "Tech", 250.0, 5.0),
                ("East", "Tech", 150.0, 3.0),
            ];
            for (idx, (reg, cat, sales, qty)) in rows.iter().enumerate() {
                let r = (idx + 1) as u32;
                sh.set(r, 0, Cell { value: Value::Text((*reg).into()), formula: None });
                sh.set(r, 1, Cell { value: Value::Text((*cat).into()), formula: None });
                sh.set(r, 2, Cell { value: Value::Number(*sales), formula: None });
                sh.set(r, 3, Cell { value: Value::Number(*qty), formula: None });
            }
        }
        wb.sheets.push(Sheet::new("Report"));
        wb
    }

    #[test]
    fn pivot_h21_remap_source_columns_remaps_and_drops_preserved_xml() {
        let wb = sample_wb();
        let mut model = PivotTableModel::new(
            "P1".into(),
            "Data".into(),
            Some(wb.sheets[0].identity),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 3, 3),
                rows: vec![AxisField { col: 0, group: GroupBy::None }],
                cols: vec![],
                filters: vec![],
                values: vec![
                    ValueField { col: 1, agg: Agg::Count, label: None, show_as: ShowAs::Normal, base: None },
                    ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
                ],
                layout: PivotLayout::default(),
            },
        );
        model.preserved_formats_xml = Some(
            r#"<formats count="4"><format dxfId="0"><pivotArea><references count="1"><reference field="1" count="1"><x v="0"/></reference></references></pivotArea></format><format dxfId="1"><pivotArea><references count="1"><reference field="2" count="1"><x v="0"/></reference></references></pivotArea></format><format dxfId="2"><pivotArea><references count="1"><reference field="4294967294" count="1"><x v="0"/></reference></references></pivotArea></format><format dxfId="3" xr:uid="{11111111-1111-1111-1111-111111111111}"><pivotArea><references count="1"><reference field="4294967294" count="1"><x v="1"/></reference></references></pivotArea></format></formats>"#.into(),
        );
        model.preserved_cf_xml = Some(
            r#"<conditionalFormats count="2"><conditionalFormat priority="1"><pivotAreas count="1"><pivotArea field="1"><references count="1"><reference field="1" count="1"><x v="0"/></reference></references></pivotArea></pivotAreas></conditionalFormat><conditionalFormat priority="2"><pivotAreas count="1"><pivotArea field="3"><references count="1"><reference field="3" count="1"><x v="0"/></reference></references></pivotArea></pivotAreas></conditionalFormat></conditionalFormats>"#.into(),
        );
        model.preserved_chart_formats_xml = Some(
            r#"<chartFormats count="1"><chartFormat chart="0" format="0"><pivotArea><references count="1"><reference field="1" count="1"><x v="0"/></reference></references></pivotArea></chartFormat></chartFormats>"#.into(),
        );

        // Delete col 1 (field 1): col 0 -> 0, col 1 -> None, col 2 -> 1, col 3 -> 2
        let changed = model.remap_source_columns_between(
            (0, 0, 3, 3),
            (0, 0, 3, 2),
            &|col| match col {
                0 => Some(0),
                1 => None,
                c => Some(c - 1),
            },
        );
        assert!(changed);
        let fmt = model.preserved_formats_xml.as_deref().unwrap();
        assert!(fmt.contains(r#"<formats count="2">"#), "expected 2 surviving formats: {fmt}");
        assert!(fmt.contains(r#"dxfId="1""#) && fmt.contains(r#"field="1""#), "old field 2 must remap to field 1: {fmt}");
        assert!(fmt.contains(r#"dxfId="3""#) && fmt.contains(r#"<x v="0"/>"#), "old data field 1 must remap to 0: {fmt}");
        assert!(!fmt.contains(r#"dxfId="0""#), "deleted field 1 format must be dropped: {fmt}");
        assert!(!fmt.contains(r#"dxfId="2""#), "deleted value 0 format must be dropped: {fmt}");

        let cf = model.preserved_cf_xml.as_deref().unwrap();
        assert!(cf.contains(r#"<conditionalFormats count="1">"#), "{cf}");
        assert!(cf.contains(r#"priority="2""#) && cf.contains(r#"field="2""#), "old field 3 must remap to 2: {cf}");
        assert!(!cf.contains(r#"priority="1""#), "{cf}");

        assert!(model.preserved_chart_formats_xml.is_none(), "all-dropped chartFormats must become None");
    }

    #[test]
    fn pivot_h21_build_table_validates_preserved_xml_items_cf_priority_and_chart_format_attr() {
        let mut wb = sample_wb();
        // Target sheet has non-pivot CF priority 1 and pivot CF priority 2.
        wb.sheets[1].cf.blocks.push(CfBlock {
            ranges: vec![(0, 0, 3, 0)],
            rules: vec![CfRule {
                kind: CfKind::CellIs { op: CfOp::Greater, a: "10".into(), b: String::new(), dxf: 0 },
                stop: false,
                priority: 1,
            }],
            pivot: false,
        });
        wb.sheets[1].cf.blocks.push(CfBlock {
            ranges: vec![(1, 1, 3, 1)],
            rules: vec![CfRule {
                kind: CfKind::CellIs { op: CfOp::Greater, a: "50".into(), b: String::new(), dxf: 0 },
                stop: false,
                priority: 2,
            }],
            pivot: true,
        });

        let mut model = PivotTableModel::new(
            "PivotH21".into(),
            "Data".into(),
            Some(wb.sheets[0].identity),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 3, 3),
                rows: vec![AxisField { col: 0, group: GroupBy::None }], // 2 items + default => count 3
                cols: vec![],
                filters: vec![],
                values: vec![ValueField {
                    col: 2,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                layout: PivotLayout::default(),
            },
        );
        model.ensure_ext_synced();
        model.preserved_formats_xml = Some(concat!(
            r#"<formats count="5">"#,
            r#"<format dxfId="1"><pivotArea><references count="1"><reference field="0" count="1"><x v="1"/></reference></references></pivotArea></format>"#,
            r#"<format dxfId="2"><pivotArea><references count="1"><reference field="0" count="1"><x v="9"/></reference></references></pivotArea></format>"#,
            r#"<format dxfId="3"><pivotArea><references count="1"><reference field="1" count="1"><x v="0"/></reference></references></pivotArea></format>"#,
            r#"<format dxfId="4"><pivotArea><references count="1"><reference field="4294967294" count="1"><x v="0"/></reference></references></pivotArea></format>"#,
            r#"<format dxfId="5"><pivotArea><references count="1"><reference field="4294967294" count="1"><x v="4"/></reference></references></pivotArea></format>"#,
            r#"</formats>"#,
        ).into());
        model.preserved_cf_xml = Some(concat!(
            r#"<conditionalFormats count="3">"#,
            r#"<conditionalFormat priority="1"><pivotAreas count="1"><pivotArea><references count="1"><reference field="0" count="1"><x v="0"/></reference></references></pivotArea></pivotAreas></conditionalFormat>"#,
            r#"<conditionalFormat priority="2"><pivotAreas count="1"><pivotArea><references count="1"><reference field="0" count="1"><x v="0"/></reference></references></pivotArea></pivotAreas></conditionalFormat>"#,
            r#"<conditionalFormat priority="99"><pivotAreas count="1"><pivotArea><references count="1"><reference field="0" count="1"><x v="0"/></reference></references></pivotArea></pivotAreas></conditionalFormat>"#,
            r#"</conditionalFormats>"#,
        ).into());
        // Invalid chartFormat only -> chartFormat="1" MUST NOT be emitted!
        model.preserved_chart_formats_xml = Some(
            r#"<chartFormats count="1"><chartFormat chart="0" format="0"><pivotArea><references count="1"><reference field="99" count="1"><x v="0"/></reference></references></pivotArea></chartFormat></chartFormats>"#.into(),
        );

        let (_, _, table) = build_model_wb(&wb, &model, 1, "PivotH21", "test").unwrap();
        assert!(table.contains(r#"<formats count="2">"#), "only valid field/sentinel formats survive: {table}");
        assert!(table.contains(r#"dxfId="1""#) && table.contains(r#"dxfId="4""#), "{table}");
        assert!(!table.contains(r#"dxfId="2""#) && !table.contains(r#"dxfId="3""#) && !table.contains(r#"dxfId="5""#), "{table}");
        assert!(table.contains(r#"<conditionalFormats count="1">"#), "{table}");
        assert!(table.contains(r#"priority="2""#), "{table}");
        assert!(!table.contains(r#"priority="1""#) && !table.contains(r#"priority="99""#), "{table}");
        assert!(!table.contains("<chartFormats"), "invalid chartFormats must be dropped: {table}");
        assert!(!table.contains(r#"chartFormat="1""#), "chartFormat=1 must NOT be emitted without valid chartFormats: {table}");

        // Valid chartFormat -> both <chartFormats count="1"> AND chartFormat="1" MUST be emitted.
        model.preserved_chart_formats_xml = Some(
            r#"<chartFormats count="1"><chartFormat chart="0" format="0"><pivotArea><references count="1"><reference field="0" count="1"><x v="0"/></reference></references></pivotArea></chartFormat></chartFormats>"#.into(),
        );
        let (_, _, table2) = build_model_wb(&wb, &model, 1, "PivotH21", "test").unwrap();
        assert!(table2.contains(r#"<chartFormats count="1">"#), "{table2}");
        assert!(table2.contains(r#"chartFormat="1""#), "{table2}");
    }

    #[test]
    fn pivot_h24_build_table_remaps_and_drops_measure_sort_and_filters() {
        let wb = sample_wb();
        let make_model = |sort: FieldSortMode, vf: Option<usize>, top_n: Option<usize>| {
            let mut m = PivotTableModel::new(
                "PivotH24".into(),
                "Data".into(),
                Some(wb.sheets[0].identity),
                1,
                (0, 0),
                PivotSpec2 {
                    source: (0, 0, 3, 3),
                    rows: vec![AxisField { col: 0, group: GroupBy::None }],
                    cols: vec![],
                    filters: vec![],
                    values: vec![
                        // Old idx 0: invalid column outside source (skipped!)
                        ValueField { col: 99, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
                        // Old idx 1: Sales -> new idx 0
                        ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None },
                    ],
                    layout: PivotLayout::default(),
                },
            );
            m.options.calc_fields = vec![
                // Old idx 2: invalid formula (skipped!)
                ("BadCalc".into(), "=1/".into()),
                // Old idx 3: valid calc field -> new idx 1
                ("GoodCalc".into(), "=Sales*2".into()),
            ];
            m.ensure_ext_synced();
            m.options.row_ext[0].sort = sort;
            m.options.row_ext[0].value_filter = vf.map(|vi| (vi, PivotPredicate::new(CmpOp::Gt, "50")));
            m.options.row_ext[0].top_n = top_n.map(|vi| TopNFilter {
                kind: TopNKind::Top,
                mode: TopNMode::Items,
                threshold: 5.0,
                value_idx: vi,
            });
            m
        };

        // 1) Surviving measures remap: old 1 -> 0, old 3 -> 1
        let m_valid = make_model(FieldSortMode::ValueDesc(3), Some(1), Some(3));
        let (_, _, xml_valid) = build_model_wb(&wb, &m_valid, 1, "PivotH24", "test").unwrap();
        assert!(xml_valid.contains(r#"<dataFields count="2">"#), "must count only emitted dataFields: {xml_valid}");
        assert!(xml_valid.contains(r#"<reference field="4294967294" count="1" selected="0"><x v="1"/></reference>"#), "autoSortScope must remap 3 -> 1: {xml_valid}");
        assert!(xml_valid.contains(r#"iMeasureFld="0""#), "value_filter must remap 1 -> 0: {xml_valid}");
        assert!(xml_valid.contains(r#"iMeasureFld="1""#), "top_n must remap 3 -> 1: {xml_valid}");
        assert!(xml_valid.contains(r#"measureFilter="1""#), "{xml_valid}");

        // 2) Dropped measures: old 0 (bad col) and old 2 (bad calc) -> omit sortScope, filters, AND measureFilter="1"!
        let m_dropped = make_model(FieldSortMode::ValueDesc(2), Some(0), Some(2));
        let (_, _, xml_dropped) = build_model_wb(&wb, &m_dropped, 1, "PivotH24", "test").unwrap();
        assert!(!xml_dropped.contains("<autoSortScope"), "dropped sort measure must omit autoSortScope: {xml_dropped}");
        assert!(!xml_dropped.contains("<filters"), "dropped measure filters must be omitted: {xml_dropped}");
        assert!(!xml_dropped.contains(r#"measureFilter="1""#), "must NOT emit measureFilter=1 when no valid measure filter remains: {xml_dropped}");

        // 3) Shared cache with reversed calc_fields order preserves each table's own opts.calc_fields order
        let mut host = PivotTableModel::new(
            "Host".into(),
            "Data".into(),
            Some(wb.sheets[0].identity),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 3, 3),
                rows: vec![AxisField { col: 0, group: GroupBy::None }],
                cols: vec![],
                filters: vec![],
                values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
                layout: PivotLayout::default(),
            },
        );
        host.options.calc_fields = vec![("CalcA".into(), "=Sales*2".into()), ("CalcB".into(), "=Qty*3".into())];
        host.ensure_ext_synced();
        let mut peer = host.clone();
        peer.id = next_pivot_id();
        peer.name = "Peer".into();
        peer.options.calc_fields = vec![("CalcB".into(), "=Qty*3".into()), ("CalcA".into(), "=Sales*2".into())];
        peer.options.row_ext[0].sort = FieldSortMode::ValueDesc(1); // CalcB in peer's own order (index 1 after Sales)
        let shared = build_shared_cache(&wb, &host, &[&host, &peer]).unwrap();
        let peer_xml = build_table_xml_from_cache(&wb, &peer, &shared, 1, "Peer", &[]).unwrap();
        let pos_b = peer_xml.find(r#"name="CalcB "#).unwrap();
        let pos_a = peer_xml.find(r#"name="CalcA "#).unwrap();
        assert!(pos_b < pos_a, "peer dataFields must follow peer's opts.calc_fields order: {peer_xml}");
        assert!(peer_xml.contains(r#"<reference field="4294967294" count="1" selected="0"><x v="1"/></reference>"#), "{peer_xml}");
    }

    #[test]
    fn calculated_fields_shown_in_the_report_are_stored_and_the_rest_leave_no_items() {
        let wb = sample_wb();
        let make = |fields: &[(&str, &str)]| {
            let mut m = PivotTableModel::new(
                "Calc".into(),
                "Data".into(),
                Some(wb.sheets[0].identity),
                1,
                (0, 0),
                PivotSpec2 {
                    source: (0, 0, 3, 3),
                    rows: vec![AxisField { col: 0, group: GroupBy::None }],
                    cols: vec![],
                    filters: vec![],
                    values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
                    layout: PivotLayout::default(),
                },
            );
            m.options.calc_fields = fields.iter().map(|(n, f)| ((*n).into(), (*f).into())).collect();
            m.ensure_ext_synced();
            build_model_wb(&wb, &m, 1, "Calc", "test").unwrap()
        };
        // `First` uses a field that is defined after it.
        let (cache, _, table) = make(&[("First", "=Second+1"), ("Second", "=Sales*2")]);
        assert!(cache.contains(r#"<cacheField name="First""#) && cache.contains(r#"<cacheField name="Second""#), "{cache}");
        assert!(table.contains(r#"<dataFields count="3">"#), "{table}");
        assert!(table.contains(r#"<colItems count="3">"#), "{table}");
        // A cycle and a broken formula cannot be stored. `Good` moves up to the second place.
        let (cache, _, table) = make(&[("A", "=B+1"), ("B", "=A+1"), ("Bad", "=1/"), ("Good", "=Sales*2")]);
        for name in ["A", "B", "Bad"] {
            assert!(!cache.contains(&format!(r#"<cacheField name="{name}""#)), "{cache}");
        }
        assert!(table.contains(r#"<dataFields count="2">"#), "{table}");
        assert!(table.contains(r#"<colItems count="2">"#), "{table}");
        assert!(table.contains(r#"<i i="1"><x v="1"/></i>"#), "{table}");
        assert!(!table.contains(r#"i="4""#), "{table}");
    }

    #[test]
    fn pivot_h27_off_axis_regular_slicer_emits_pivot_field_items_matching_slicer_cache() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h27_off_axis.xlsx");
        let mut wb = sample_wb();
        // Region (col 0) is OFF-AXIS; Category (col 1) is on rows; regular slicer filters col 0 to ["East"].
        let mut model = PivotTableModel::new(
            "PivotH27".into(),
            "Data".into(),
            Some(wb.sheets[0].identity),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 3, 3),
                rows: vec![AxisField { col: 1, group: GroupBy::None }],
                cols: vec![],
                filters: vec![],
                values: vec![ValueField { col: 2, agg: Agg::Sum, label: None, show_as: ShowAs::Normal, base: None }],
                layout: PivotLayout::default(),
            },
        );
        model.options.slicers.push(PivotSlicerSpec {
            id: next_pivot_id(),
            col: 0,
            title: "Region".into(),
            native_name: "Slicer_Region".into(),
            cache_name: "Slicer_Region_Cache".into(),
            ..Default::default()
        });
        model.options.slicer_filters.insert(0, vec!["East".into()]);
        model.ensure_ext_synced();
        model.modified = true;
        wb.pivots.push(model);

        crate::xlsx::save(&path, &wb).unwrap();
        let table_xml = String::from_utf8(
            crate::xlsx::read_part(&path, "xl/pivotTables/pivotTable1.xml").unwrap(),
        ).unwrap();
        let slicer_cache_xml = String::from_utf8(
            crate::xlsx::read_part(&path, "xl/slicerCaches/slicerCache1.xml").unwrap(),
        ).unwrap();
        let tdoc = roxmltree::Document::parse(&table_xml).unwrap();
        let pf0 = tdoc.descendants().filter(|n| n.has_tag_name("pivotField")).next().unwrap();
        let items = pf0.children().find(|n| n.has_tag_name("items")).expect("off-axis slicer pivotField must emit <items>");
        let item_nodes: Vec<_> = items.children().filter(|n| n.has_tag_name("item")).collect();
        assert_eq!(item_nodes.len(), 3, "expected East, West, default: {table_xml}");
        assert_eq!(item_nodes[0].attribute("x"), Some("0"));
        assert_eq!(item_nodes[0].attribute("h"), None);
        assert_eq!(item_nodes[1].attribute("x"), Some("1"));
        assert_eq!(item_nodes[1].attribute("h"), Some("1"));
        assert_eq!(item_nodes[2].attribute("t"), Some("default"));
        assert!(slicer_cache_xml.contains(r#"<i x="0" s="1"/><i x="1" s="0"/>"#), "{slicer_cache_xml}");
    }
}
