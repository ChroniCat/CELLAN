//! WPS 数据透视表交互对齐模块（Batch 2）：
//! - 按单元格语义区分的上下文右键菜单（值格 / 行标签 / 列标签 / 总计 / 页筛选 / 表头）
//! - 专用日期/时间/天步长、数值区间与手动分组对话框 + 取消组合
//! - 其他排序选项对话框 + 手动上移/下移/移至开头/移至末尾
//! - 双击行/列标签展开/折叠、自动生成 `=GETPIVOTDATA(...)`、网格原地重命名、`Alt+Down` 打开透视筛选、悬停提示

use super::{
    AxisField, AxisFieldExt, FieldKind, FieldSettingsPopup, FieldSortMode, GroupBy,
    PivotDragPayload, PivotDragSource, PivotFilterTarget, PivotRowKind, PivotTableModel,
    PivotZone, ReportLayout, ShowAs, SubtotalMode, SubtotalPos, ValuesAxis, apply_field_drop,
    pivot_has_fields, profile_source_fields, remove_from_zone,
};
use crate::{CtxAct, CtxRow, SheetApp, ui_icons::Icon, ui_kit};
use eframe::egui;
use sheetcore::model::Value;
use sheetcore::pivot::{Agg, member_caption, member_date, member_is_selected, member_matches};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

const AXIS_DATE_PROBE_MAX_CELLS: usize = 64;

#[derive(Clone, Debug)]
pub(crate) enum PivotRenameTarget {
    ValueCaption { pid: u64, val_idx: usize },
    FieldHeader { pid: u64, is_row: bool, field_idx: usize },
    AxisItem { pid: u64, is_row: bool, field_idx: usize, item_key: String },
    GrandTotal { pid: u64 },
    DataCaption { pid: u64 },
}

#[derive(Clone, Debug)]
pub(crate) enum PivotGroupDialog {
    Date {
        pivot_id: u64,
        is_row: bool,
        field_idx: usize,
        col: u32,
        start_text: String,
        end_text: String,
        auto_start: bool,
        auto_end: bool,
        seconds: bool,
        minutes: bool,
        hours: bool,
        days: bool,
        months: bool,
        quarters: bool,
        years: bool,
        day_step: u32,
        error_msg: Option<String>,
    },
    Numeric {
        pivot_id: u64,
        is_row: bool,
        field_idx: usize,
        col: u32,
        start_text: String,
        end_text: String,
        step_text: String,
        auto_start: bool,
        auto_end: bool,
        error_msg: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct PivotMoreSortDialog {
    pub pivot_id: u64,
    pub is_row: bool,
    pub field_idx: usize,
    pub field_name: String,
    /// 0 = 手动，1 = 升序，2 = 降序，3 = 数据源顺序
    pub direction: u8,
    /// 升序依据：`None` = 按字段标签本身，`Some(vi)` = 按第 vi 个值字段汇总
    pub asc_by_value: Option<usize>,
    /// 降序依据：`None` = 按字段标签本身，`Some(vi)` = 按第 vi 个值字段汇总
    pub desc_by_value: Option<usize>,
    pub value_captions: Vec<String>,
    /// 手动排序项目列表 `(member_key, display_label)`，按当前视觉顺序初始化
    pub manual_items: Vec<(String, String)>,
    pub selected_manual_idx: Option<usize>,
    pub drag_from_idx: Option<usize>,
    pub manual_search: String,
    pub use_custom_lists: bool,
    // Shared across UI frames. This snapshot omits the large computed grid metadata.
    base: Arc<PivotTableModel>,
    manual_items_rev: u64,
    filtered_query: String,
    filtered_rev: u64,
    filtered_len: usize,
    filtered_indices: Vec<usize>,
}

impl PivotMoreSortDialog {
    fn mark_manual_items_dirty(&mut self) {
        self.manual_items_rev = self.manual_items_rev.wrapping_add(1);
    }

    pub(super) fn sort_manual_items_az(&mut self) {
        sort_manual_items_az(&mut self.manual_items, self.use_custom_lists);
        self.selected_manual_idx = None;
        self.mark_manual_items_dirty();
    }

    /// Returns `true` when a non-empty search query is active and `self.filtered_indices`
    /// holds the cached matching item indices into `self.manual_items`.
    fn ensure_filtered_indices(&mut self) -> bool {
        let trimmed = self.manual_search.trim();
        if trimmed.is_empty() {
            if !self.filtered_query.is_empty() {
                self.filtered_query.clear();
                self.filtered_indices.clear();
            }
            return false;
        }
        if self.filtered_query != trimmed
            || self.filtered_rev != self.manual_items_rev
            || self.filtered_len != self.manual_items.len()
        {
            let q = trimmed.to_lowercase();
            self.filtered_indices.clear();
            for (idx, (_, lbl)) in self.manual_items.iter().enumerate() {
                if lbl.to_lowercase().contains(&q) {
                    self.filtered_indices.push(idx);
                }
            }
            self.filtered_query.clear();
            self.filtered_query.push_str(trimmed);
            self.filtered_rev = self.manual_items_rev;
            self.filtered_len = self.manual_items.len();
        }
        true
    }
}

#[derive(Clone, Debug)]
pub(super) enum PivotCellContext {
    EmptyPlaceholder,
    PageFilter {
        filter_idx: usize,
    },
    GrandTotal {
        is_row_grand_col: bool,
        is_col_grand_row: bool,
        val_idx: Option<usize>,
    },
    ValueCell {
        val_idx: usize,
    },
    AxisLabel {
        is_row: bool,
        field_idx: usize,
        item_key: Option<String>,
        path: Vec<String>,
        collapsible: bool,
        collapsed: bool,
    },
    Header {
        is_row: Option<bool>,
        field_idx: Option<usize>,
        val_idx: Option<usize>,
        is_data_caption: bool,
    },
}

fn visible_axis_keys(model: &PivotTableModel, is_row: bool, field: usize) -> Vec<String> {
    let paths = if is_row {
        &model.last_meta.row_paths_by_grid_row
    } else {
        &model.last_meta.col_paths_by_grid_col
    };
    let mut seen = HashSet::new();
    paths.iter().flatten().filter_map(|path| path.get(field))
        .filter(|key| seen.insert(key.as_str())).cloned().collect()
}

/// Both the dialog and grid moves must start with the complete member list.
/// The distinct cache is in ascending label order, including filtered members.
/// Establish their ranks before projecting the visible order onto those slots.
fn manual_axis_order(
    ext: &AxisFieldExt,
    visible: &[String],
    distinct: &[super::DistinctFieldItem],
    custom_lists: bool,
) -> Vec<String> {
    let mut remaining: HashSet<&str> = distinct.iter().map(|it| it.key.as_str()).collect();
    if ext.sort == FieldSortMode::Manual && !ext.manual_order.is_empty() {
        return ext.manual_order.iter().chain(visible).chain(distinct.iter().map(|it| &it.key))
            .filter(|key| remaining.remove(key.as_str())).cloned().collect();
    }
    let mut full: Vec<_> = distinct.iter().map(|it| it.key.clone()).collect();
    if custom_lists && full.len() > visible.len()
        && matches!(ext.sort, FieldSortMode::PinyinAsc | FieldSortMode::PinyinDesc)
    {
        // Keep the typed numeric/date prefix and the cached collation within each rank.
        full.sort_by_cached_key(|key| {
            let text = sheetcore::pivot::member_number(key).is_none();
            let rank = sheetcore::pivot_engine::custom_list_rank(&member_caption(key));
            (text, rank.unwrap_or((usize::MAX, 0)))
        });
    }
    if ext.sort == FieldSortMode::PinyinDesc {
        full.reverse();
    }
    let slots: HashSet<&str> = visible.iter().map(String::as_str).collect();
    let mut replacements = visible.iter().filter(|key| remaining.contains(key.as_str()));
    for key in &mut full {
        if slots.contains(key.as_str()) && let Some(next) = replacements.next() {
            key.clone_from(next);
        }
    }
    full
}

fn quote_gpd_str(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn format_pivot_item_default_caption(
    ds: sheetcore::model::DateSystem,
    group: &GroupBy,
    raw_key: &str,
) -> String {
    if *group == GroupBy::None
        && let Some(serial) = member_date(raw_key)
        && let Some(label) = sheetcore::pivot_engine::format_date_serial_label_in(serial, ds)
    {
        return label;
    }
    member_caption(raw_key).into_owned()
}

fn format_exact_gpd_number(n: f64) -> String {
    let n = if n == 0.0 { 0.0 } else { n };
    let short = sheetcore::model::format_number(n);
    if short.parse::<f64>().ok().is_some_and(|p| p == n) {
        short
    } else {
        format!("{n}")
    }
}

fn gpd_item_expr(
    raw_key: &str,
    group: &GroupBy,
    custom_caption: Option<&str>,
    ds: sheetcore::model::DateSystem,
) -> Option<String> {
    if let Some(custom) = custom_caption.filter(|s| !s.is_empty()) {
        return Some(quote_gpd_str(custom));
    }
    if *group != GroupBy::None {
        return Some(quote_gpd_str(member_caption(raw_key).as_ref()));
    }
    if let Some(rest) = raw_key.strip_prefix("\u{e000}pt:") {
        let (&tag, payload) = rest.as_bytes().split_first().map(|(b, _)| (b, &rest[1..]))?;
        return match tag {
            b'd' => {
                let serial = payload.parse::<f64>().ok()?;
                if !serial.is_finite() {
                    return None;
                }
                if serial.fract() == 0.0 {
                    if let Some((y, m, d)) = sheetcore::formula::serial_to_date_in(ds, serial)
                        && sheetcore::formula::date_to_serial_in(ds, y, m, d) == Some(serial)
                    {
                        return Some(format!("DATE({y},{m},{d})"));
                    }
                    return Some(format_exact_gpd_number(serial));
                }
                let day_s = serial.floor();
                let total_secs = ((serial - day_s) * 86_400.0).round() as u32;
                if total_secs > 0
                    && total_secs < 86_400
                    && let Some((y, m, d)) = sheetcore::formula::serial_to_date_in(ds, day_s)
                    && sheetcore::formula::date_to_serial_in(ds, y, m, d) == Some(day_s)
                    && day_s + (f64::from(total_secs) / 86_400.0) == serial
                {
                    let hh = total_secs / 3600;
                    let mm = (total_secs % 3600) / 60;
                    let ss = total_secs % 60;
                    return Some(format!("DATE({y},{m},{d})+TIME({hh},{mm},{ss})"));
                }
                Some(format_exact_gpd_number(serial))
            }
            b'g' | b'n' => {
                let n = payload.parse::<f64>().ok()?;
                n.is_finite().then(|| format_exact_gpd_number(n))
            }
            b'b' => match payload {
                "TRUE" => Some("TRUE".into()),
                "FALSE" => Some("FALSE".into()),
                _ => None,
            },
            b'm' => Some("\"\"".into()),
            // Error values propagate if passed bare and collide with text if quoted;
            // empty text `""` and literal `"(空白)"` are collapsed to `Value::Empty` by
            // `GETPIVOTDATA`, so fall back to direct cell reference instead of `#REF!`/wrong row.
            b'e' => None,
            b's' if payload.is_empty() || payload == "(空白)" => None,
            b's' => Some(quote_gpd_str(payload)),
            _ => Some(quote_gpd_str(member_caption(raw_key).as_ref())),
        };
    }
    Some(quote_gpd_str(raw_key))
}

fn path_matches_saved(actual: &[String], saved: &[String]) -> bool {
    actual.len() == saved.len()
        && actual
            .iter()
            .zip(saved)
            .all(|(a, s)| member_matches(a, s))
}

fn axis_path_is_collapsed(
    model: &PivotTableModel,
    is_row: bool,
    field_idx: usize,
    path: &[String],
) -> bool {
    if path.is_empty() {
        return false;
    }
    let (paths, exts) = if is_row {
        (&model.options.collapsed_rows, &model.options.row_ext)
    } else {
        (&model.options.collapsed_cols, &model.options.col_ext)
    };
    if paths.iter().any(|saved| path_matches_saved(path, saved)) {
        return true;
    }
    if path.len() == field_idx + 1
        && let Some(actual) = path.get(field_idx)
        && exts
            .get(field_idx)
            .is_some_and(|e| e.collapsed_items.iter().any(|saved| member_matches(actual, saved)))
    {
        return true;
    }
    false
}

fn ungrouped_manual_key(raw_key: &str) -> String {
    let cap = member_caption(raw_key);
    if cap.is_empty() {
        "(空白)".to_owned()
    } else if cap.starts_with("\u{e000}pt:") {
        format!("\u{e000}pt:s{cap}")
    } else {
        cap.into_owned()
    }
}

fn dedup_preserve_order<T: Eq + std::hash::Hash + Clone>(items: Vec<T>) -> Vec<T> {
    let mut seen = HashSet::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

fn pivot_member_class(key: &str) -> u8 {
    if let Some(rest) = key.strip_prefix("\u{e000}pt:") {
        match rest.as_bytes().first() {
            Some(b'n' | b'g') => 0,
            Some(b'd') => 1,
            Some(b'b') => 3,
            Some(b'e') => 4,
            Some(b'm') => 5,
            _ => 2,
        }
    } else {
        2
    }
}

pub(super) fn sort_manual_items_az(items: &mut [(String, String)], use_custom_lists: bool) {
    struct SortEntry {
        idx: usize,
        class: u8,
        num: Option<f64>,
        limit: u8,
        bucket: Option<(u8, f64)>,
        caption: sheetcore::pivot_engine::PivotCaptionSortKey,
    }
    let mut entries: Vec<SortEntry> = items
        .iter()
        .enumerate()
        .map(|(idx, (key, label))| {
            let class = pivot_member_class(key);
            let num = sheetcore::pivot::member_number(key);
            let bucket = if num.is_none() {
                sheetcore::pivot::bucket_sort_key(key)
            } else {
                None
            };
            let limit = if num.is_none() {
                sheetcore::pivot::date_limit_rank(key)
            } else {
                1
            };
            let caption =
                sheetcore::pivot_engine::pivot_caption_sort_key(label, use_custom_lists);
            SortEntry {
                idx,
                class,
                num,
                limit,
                bucket,
                caption,
            }
        })
        .collect();
    entries.sort_unstable_by(|a, b| {
        a.class
            .cmp(&b.class)
            .then_with(|| match (a.num, b.num) {
                (Some(x), Some(y)) => x.total_cmp(&y),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.limit.cmp(&b.limit).then_with(|| match (a.bucket, b.bucket) {
                    (Some((ga, xa)), Some((gb, xb))) => ga.cmp(&gb).then_with(|| xa.total_cmp(&xb)),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => a.caption.cmp(&b.caption),
                }),
            })
            .then_with(|| items[a.idx].0.cmp(&items[b.idx].0))
    });
    let reordered: Vec<(String, String)> =
        entries.into_iter().map(|e| items[e.idx].clone()).collect();
    items.clone_from_slice(&reordered);
}

fn is_valid_pivot_date_serial(ds: sheetcore::model::DateSystem, n: f64) -> bool {
    n.is_finite()
        && (ds.is_1904() || n >= 1.0)
        && sheetcore::formula::serial_to_date_in(ds, n).is_some()
}

fn axis_row_field_for_label_col(
    model: &PivotTableModel,
    rel_r: usize,
    rel_c: usize,
    rk: PivotRowKind,
    path_len: usize,
) -> Option<usize> {
    if model.spec.rows.is_empty() {
        return None;
    }
    let total_vals = model.spec.values.len() + model.options.calc_fields.len();
    let values_on_rows = total_vals >= 2 && model.options.values_axis == ValuesAxis::Row;
    let vp = model
        .options
        .values_pos
        .unwrap_or(model.spec.rows.len())
        .min(model.spec.rows.len());
    if model.options.report_layout == ReportLayout::Compact {
        if values_on_rows {
            if vp >= model.spec.rows.len() {
                if rk == PivotRowKind::Detail
                    && model
                        .last_meta
                        .row_value_idx
                        .get(rel_r)
                        .copied()
                        .flatten()
                        .is_some()
                {
                    return None;
                }
            } else if rk == PivotRowKind::GroupHeader(vp)
                && path_len == vp
                && model
                    .last_meta
                    .row_value_idx
                    .get(rel_r)
                    .copied()
                    .flatten()
                    .is_none()
            {
                return None;
            }
        }
        return Some(path_len.saturating_sub(1).min(model.spec.rows.len() - 1));
    }
    if values_on_rows {
        if rel_c == vp {
            return None;
        }
        let fi = if rel_c > vp { rel_c - 1 } else { rel_c };
        (fi < model.spec.rows.len()).then_some(fi)
    } else {
        (rel_c < model.spec.rows.len()).then_some(rel_c)
    }
}

fn axis_col_field_for_header_row(model: &PivotTableModel, header_rel_r: usize) -> Option<usize> {
    if model.spec.cols.is_empty() || header_rel_r == 0 {
        return None;
    }
    let total_vals = model.spec.values.len() + model.options.calc_fields.len();
    let values_on_rows = total_vals >= 2 && model.options.values_axis == ValuesAxis::Row;
    let val_col_pos = model
        .options
        .values_pos
        .unwrap_or(model.spec.cols.len())
        .min(model.spec.cols.len());
    let interleaved = !values_on_rows && total_vals >= 2 && val_col_pos < model.spec.cols.len();
    let lvl = header_rel_r - 1;
    if interleaved {
        if lvl == val_col_pos {
            return None;
        }
        let fi = if lvl > val_col_pos { lvl - 1 } else { lvl };
        (fi < model.spec.cols.len()).then_some(fi)
    } else {
        (lvl < model.spec.cols.len()).then_some(lvl)
    }
}

fn format_date_ymd_input(serial: f64, ds: sheetcore::DateSystem) -> String {
    if let Some((y, m, d)) = sheetcore::formula::serial_to_date_in(ds, serial) {
        format!("{y:04}-{m:02}-{d:02}")
    } else {
        String::new()
    }
}

impl SheetApp {
    pub(super) fn pivot_axis_field_display_name(
        &self,
        model: &PivotTableModel,
        is_row: bool,
        field_idx: usize,
    ) -> String {
        let ext = if is_row {
            model.options.row_ext.get(field_idx)
        } else {
            model.options.col_ext.get(field_idx)
        };
        if let Some(cap) = ext
            .and_then(|e| e.custom_caption.as_deref())
            .filter(|s| !s.is_empty())
        {
            return cap.to_owned();
        }
        let field = if is_row {
            model.spec.rows.get(field_idx)
        } else {
            model.spec.cols.get(field_idx)
        };
        let Some(f) = field else {
            return "字段".into();
        };
        let base = self.field_header_name(model, f.col);
        if f.group == GroupBy::None {
            base
        } else {
            format!("{base}（{}）", f.group.label())
        }
    }

    pub(super) fn pivot_cell_context_at(&self, pidx: usize, r: u32, c: u32) -> PivotCellContext {
        self.pivot_cell_context(pidx, r, c, true)
    }

    // A selection needs member keys, not the collapse state displayed by a context menu.
    fn pivot_cell_context(&self, pidx: usize, r: u32, c: u32, buttons: bool) -> PivotCellContext {
        let model = &self.wb.pivots[pidx];
        if !pivot_has_fields(model) {
            return PivotCellContext::EmptyPlaceholder;
        }
        let meta = &model.last_meta;
        if !meta.contains(r, c) {
            return PivotCellContext::EmptyPlaceholder;
        }
        let rel_r = (r - meta.anchor.0) as usize;
        let rel_c = (c - meta.anchor.1) as usize;
        let rk = meta.row_kinds.get(rel_r).copied().unwrap_or(PivotRowKind::Detail);

        if rk == PivotRowKind::PageFilter {
            let fi = meta
                .page_filter_offsets
                .iter()
                .enumerate()
                .find(|&(_, &(pr, c1, c2))| pr == rel_r as u32 && (rel_c as u32) >= c1 && (rel_c as u32) <= c2)
                .map(|(i, _)| i)
                .unwrap_or(rel_r.min(model.spec.filters.len().saturating_sub(1)));
            return PivotCellContext::PageFilter { filter_idx: fi };
        }

        if rk == PivotRowKind::Header {
            let hr = rel_r.saturating_sub(meta.page_filter_rows as usize);
            // 1) 命中筛选按钮 -> 字段标题
            if let Some(fb) = meta.filter_buttons.iter().find(|b| b.row == r && b.col == c) {
                match fb.target {
                    PivotFilterTarget::RowField(fi) => {
                        return PivotCellContext::Header {
                            is_row: Some(true),
                            field_idx: Some(fi),
                            val_idx: None,
                            is_data_caption: false,
                        };
                    }
                    PivotFilterTarget::ColField(fi) => {
                        return PivotCellContext::Header {
                            is_row: Some(false),
                            field_idx: Some(fi),
                            val_idx: None,
                            is_data_caption: false,
                        };
                    }
                    PivotFilterTarget::PageFilter(fi) => {
                        return PivotCellContext::PageFilter { filter_idx: fi };
                    }
                }
            }
            // 2) 列总计表头
            if rel_c >= meta.row_label_cols as usize
                && meta.col_is_grand_total.get(rel_c).copied().unwrap_or(false)
            {
                return PivotCellContext::GrandTotal {
                    is_row_grand_col: true,
                    is_col_grand_row: false,
                    val_idx: meta.col_value_idx.get(rel_c).copied().flatten(),
                };
            }
            let total_vals = model.spec.values.len() + model.options.calc_fields.len();
            let values_on_rows = total_vals >= 2 && model.options.values_axis == ValuesAxis::Row;
            // 2.5) 列小计表头（排除在列项 AxisLabel 与值标题之外，防止 F2 改写成员名或误判可折叠）
            if rel_c >= meta.row_label_cols as usize
                && meta.col_is_subtotal.get(rel_c).copied().unwrap_or(false)
            {
                if !values_on_rows && total_vals > 1 && hr == 0 {
                    let cell_txt = sheetcore::style::format_cell_display(
                        self.wb.sheet(model.target_sheet),
                        &self.wb.styles,
                        self.wb.date_system,
                        r,
                        c,
                    );
                    if !cell_txt.is_empty() && cell_txt == model.options.data_caption {
                        return PivotCellContext::Header {
                            is_row: None,
                            field_idx: None,
                            val_idx: None,
                            is_data_caption: true,
                        };
                    }
                }
                return PivotCellContext::Header {
                    is_row: None,
                    field_idx: None,
                    val_idx: None,
                    is_data_caption: false,
                };
            }
            // 3) 列项标签单元格（可折叠/排序/筛选/重命名）
            if rel_c >= meta.row_label_cols as usize
                && let Some(fi) = axis_col_field_for_header_row(model, hr)
                && let Some(cp) = meta.col_paths_by_grid_col.get(rel_c).and_then(|o| o.as_ref())
                && fi < cp.len()
            {
                let path = cp[..=fi].to_vec();
                let item_key = cp.get(fi).cloned();
                let cb = if buttons {
                    meta.collapse_buttons.iter().find(|b| {
                        #[cfg(test)]
                        crate::m5p2b_s_work::add(1);
                        !b.is_row && b.path == path
                    })
                } else {
                    None
                };
                let collapsible = cb.is_some() || fi + 1 < model.spec.cols.len();
                let collapsed = cb.is_some_and(|b| b.collapsed)
                    || (buttons && axis_path_is_collapsed(model, false, fi, &path));
                return PivotCellContext::AxisLabel {
                    is_row: false,
                    field_idx: fi,
                    item_key,
                    path,
                    collapsible,
                    collapsed,
                };
            }
            // 4) 行区“值”虚拟列头
            if values_on_rows
                && rel_c < meta.row_label_cols as usize
                && model.options.report_layout != ReportLayout::Compact
            {
                let vp = model
                    .options
                    .values_pos
                    .unwrap_or(model.spec.rows.len())
                    .min(model.spec.rows.len());
                if rel_c == vp {
                    return PivotCellContext::Header {
                        is_row: None,
                        field_idx: None,
                        val_idx: None,
                        is_data_caption: true,
                    };
                }
            }
            // 5) 值字段标题格
            if !values_on_rows && total_vals > 1 {
                let cell_txt = sheetcore::style::format_cell_display(
                    self.wb.sheet(model.target_sheet),
                    &self.wb.styles,
                    self.wb.date_system,
                    r,
                    c,
                );
                if !cell_txt.is_empty() && cell_txt == model.options.data_caption {
                    return PivotCellContext::Header {
                        is_row: None,
                        field_idx: None,
                        val_idx: None,
                        is_data_caption: true,
                    };
                }
            }
            if let Some(vi) = meta.col_value_idx.get(rel_c).copied().flatten() {
                return PivotCellContext::Header {
                    is_row: None,
                    field_idx: None,
                    val_idx: Some(vi),
                    is_data_caption: false,
                };
            }
            // 单值带列字段时左上角是值标题
            if !values_on_rows && hr == 0 && rel_c == 0 && total_vals == 1 && !model.spec.cols.is_empty() {
                return PivotCellContext::Header {
                    is_row: None,
                    field_idx: None,
                    val_idx: Some(0),
                    is_data_caption: false,
                };
            }
            return PivotCellContext::Header {
                is_row: None,
                field_idx: None,
                val_idx: None,
                is_data_caption: false,
            };
        }

        // 空分隔行不是可编辑/可折叠标签也不是数据值格
        if rk == PivotRowKind::Blank {
            return PivotCellContext::EmptyPlaceholder;
        }

        // 数据区（Detail / Subtotal / GroupHeader / GrandTotal / CalcItem）
        let is_grand_row = rk == PivotRowKind::GrandTotal;
        let is_grand_col =
            rel_c >= meta.row_label_cols as usize && meta.col_is_grand_total.get(rel_c).copied().unwrap_or(false);
        if is_grand_row && rel_c < meta.row_label_cols as usize {
            return PivotCellContext::GrandTotal {
                is_row_grand_col: false,
                is_col_grand_row: true,
                val_idx: meta.row_value_idx.get(rel_r).copied().flatten(),
            };
        }
        if rel_c < meta.row_label_cols as usize {
            let rp = meta
                .row_paths_by_grid_row
                .get(rel_r)
                .and_then(|o| o.clone())
                .unwrap_or_default();
            if let Some(fi) = axis_row_field_for_label_col(model, rel_r, rel_c, rk, rp.len()) {
                let effective_fi = match rk {
                    PivotRowKind::Subtotal(d) | PivotRowKind::GroupHeader(d)
                        if model.options.report_layout == ReportLayout::Compact =>
                    {
                        d.min(model.spec.rows.len().saturating_sub(1))
                    }
                    _ => fi,
                };
                let path = if rp.len() > effective_fi {
                    rp[..=effective_fi].to_vec()
                } else {
                    rp.clone()
                };
                let has_exact_depth = path.len() == effective_fi + 1;
                let item_key = path.get(effective_fi).cloned();
                let cb = if buttons {
                    meta
                        .collapse_buttons
                        .iter()
                        .find(|b| {
                            #[cfg(test)]
                            crate::m5p2b_s_work::add(1);
                            b.is_row && b.row == r && b.col == c
                        })
                        .or_else(|| {
                            meta.collapse_buttons
                                .iter()
                                .find(|b| {
                                    #[cfg(test)]
                                    crate::m5p2b_s_work::add(1);
                                    b.is_row && has_exact_depth && b.path == path
                                })
                        })
                } else {
                    None
                };
                let collapsible = cb.is_some()
                    || (has_exact_depth && effective_fi + 1 < model.spec.rows.len());
                let collapsed = cb.is_some_and(|b| b.collapsed)
                    || (buttons && has_exact_depth && axis_path_is_collapsed(model, true, effective_fi, &path));
                return PivotCellContext::AxisLabel {
                    is_row: true,
                    field_idx: effective_fi,
                    item_key,
                    path,
                    collapsible,
                    collapsed,
                };
            }
            // Values-on-rows 的「值」标签列（如 "求和项:金额"），含位于行区前/中段的 GroupHeader(vp)
            let row_vi = meta.row_value_idx.get(rel_r).copied().flatten().or_else(|| {
                let total_vals = model.spec.values.len() + model.options.calc_fields.len();
                let values_on_rows =
                    total_vals >= 2 && model.options.values_axis == ValuesAxis::Row;
                let vp = model
                    .options
                    .values_pos
                    .unwrap_or(model.spec.rows.len())
                    .min(model.spec.rows.len());
                (values_on_rows && rk == PivotRowKind::GroupHeader(vp) && rp.len() == vp)
                    .then(|| meta.row_value_idx.get(rel_r + 1).copied().flatten())
                    .flatten()
            });
            if let Some(vi) = row_vi {
                return PivotCellContext::Header {
                    is_row: None,
                    field_idx: None,
                    val_idx: Some(vi),
                    is_data_caption: false,
                };
            }
        }
        if let Some(vi) = meta.value_idx_at(rel_r, rel_c) {
            if is_grand_row || is_grand_col {
                return PivotCellContext::GrandTotal {
                    is_row_grand_col: is_grand_col,
                    is_col_grand_row: is_grand_row,
                    val_idx: Some(vi),
                };
            }
            return PivotCellContext::ValueCell { val_idx: vi };
        }
        PivotCellContext::EmptyPlaceholder
    }

    fn axis_field_looks_like_date(&self, model: &PivotTableModel, col: u32, group: &GroupBy) -> bool {
        if *group != GroupBy::None {
            return false;
        }
        let Some(si) = self.source_sheet_index_of(model) else {
            return false;
        };
        let sh = self.wb.sheet(si);
        let (r1, _, r2, _) = model.spec.source;
        let start = r1.saturating_add(1);
        if start > r2 {
            return false;
        }
        // 右键菜单每帧都会走到这里：使用 column_typed_slices 按页扫描，并同时限制
        // 「已检查非空格」与「已检查数值格」上限，确保 50 万行文本列 O(1) 返回。
        let ds = self.wb.date_system;
        let mut checked = 0usize;
        let mut seen = 0usize;
        let mut date_hits = 0usize;
        let mut num_hits = 0usize;
        'slices: for (base_row, slice) in sh.column_typed_slices(start, r2, col) {
            match slice {
                sheetcore::store::ColSlice::Numbers {
                    present,
                    start: slice_start,
                    values,
                } => {
                    for (off, &n) in values.iter().enumerate() {
                        let r_off = slice_start + off;
                        if (present[r_off / 64] & (1u64 << (r_off % 64))) == 0 {
                            continue;
                        }
                        seen += 1;
                        num_hits += 1;
                        let row = base_row + off as u32;
                        let fmt = &self.wb.styles.get(sh.style_of(row, col)).format;
                        if sheetcore::style::is_calendar_format(fmt) && is_valid_pivot_date_serial(ds, n) {
                            date_hits += 1;
                        }
                        checked += 1;
                        if checked >= 24 || seen >= AXIS_DATE_PROBE_MAX_CELLS {
                            break 'slices;
                        }
                    }
                }
                sheetcore::store::ColSlice::Values(vals) => {
                    for (off, v) in vals.iter().enumerate() {
                        if matches!(v, Value::Empty) {
                            continue;
                        }
                        seen += 1;
                        if let Value::Number(n) = v {
                            num_hits += 1;
                            let row = base_row + off as u32;
                            let fmt = &self.wb.styles.get(sh.style_of(row, col)).format;
                            if sheetcore::style::is_calendar_format(fmt) && is_valid_pivot_date_serial(ds, *n) {
                                date_hits += 1;
                            }
                            checked += 1;
                            if checked >= 24 {
                                break 'slices;
                            }
                        }
                        if seen >= AXIS_DATE_PROBE_MAX_CELLS {
                            break 'slices;
                        }
                    }
                }
                sheetcore::store::ColSlice::Mixed(cells) => {
                    for (off, cell) in cells.iter().enumerate() {
                        if matches!(cell.value, Value::Empty) {
                            continue;
                        }
                        seen += 1;
                        if let Value::Number(n) = cell.value {
                            num_hits += 1;
                            let row = base_row + off as u32;
                            let fmt = &self.wb.styles.get(sh.style_of(row, col)).format;
                            if sheetcore::style::is_calendar_format(fmt) && is_valid_pivot_date_serial(ds, n) {
                                date_hits += 1;
                            }
                            checked += 1;
                            if checked >= 24 {
                                break 'slices;
                            }
                        }
                        if seen >= AXIS_DATE_PROBE_MAX_CELLS {
                            break 'slices;
                        }
                    }
                }
            }
        }
        date_hits > 0 && date_hits * 2 >= num_hits
    }

    /// WPS 语义分角色数据透视表右键菜单
    pub(crate) fn pivot_ctx_menu_rows(&self) -> Vec<CtxRow> {
        let Some(pidx) = self.pivot_at_sel() else {
            return Vec::new();
        };
        let model = &self.wb.pivots[pidx];
        let ctx = self.pivot_cell_context_at(pidx, self.sel.0, self.sel.1);
        let field_list_label = if self.is_native_pivot_sidebar_open() {
            crate::i18n::pick("隐藏字段列表", "Hide Field List")
        } else {
            crate::i18n::pick("显示字段列表", "Show Field List")
        };

        let en = crate::i18n::is_en();
        let tr = crate::i18n::pick;
        let dbl = tr("双击", "Dbl-click");
        let has_values = !model.spec.values.is_empty() || !model.options.calc_fields.is_empty();
        let any_collapsible = model.spec.rows.len() > 1 || model.spec.cols.len() > 1;
        let any_filtered = model.spec.filters.iter().any(|f| !f.keep.is_empty())
            || model.options.row_ext.iter().any(AxisFieldExt::is_filtered)
            || model.options.col_ext.iter().any(AxisFieldExt::is_filtered)
            || !model.options.slicer_filters.is_empty()
            || model
                .options
                .slicers
                .iter()
                .any(|s| s.timeline_range.is_some());

        let refresh_row = || {
            CtxRow::split(
                tr("刷新透视表", "Refresh PivotTable"),
                Some(Icon::PivotRefresh),
                "Alt+F5",
                CtxAct::PivotRefresh,
                vec![
                    CtxRow::item(
                        tr("刷新当前透视表", "Refresh PivotTable"),
                        Some(Icon::PivotRefresh),
                        "Alt+F5",
                        CtxAct::PivotRefresh,
                    ),
                    CtxRow::item(
                        tr("全部刷新", "Refresh All"),
                        Some(Icon::Refresh),
                        "Ctrl+Alt+F5",
                        CtxAct::PivotRefreshAll,
                    ),
                ],
            )
        };

        let all_show_as_rows = |cur_sa: Option<ShowAs>| -> Vec<CtxRow> {
            ShowAs::ALL
                .iter()
                .map(|&sa| {
                    CtxRow::item(crate::i18n::tr(sa.label()), None, "", CtxAct::PivotShowAs(sa))
                        .with_checked(cur_sa == Some(sa))
                })
                .collect()
        };
        let all_agg_rows = |cur_agg: Option<Agg>| -> Vec<CtxRow> {
            Agg::NATIVE
                .iter()
                .map(|&agg| {
                    CtxRow::item(crate::i18n::tr(agg.label()), None, "", CtxAct::PivotAgg(agg))
                        .with_checked(cur_agg == Some(agg))
                })
                .collect()
        };

        let build_axis_sort_menu = |cur_sort: FieldSortMode| -> CtxRow {
            CtxRow::parent(
                tr("排序", "Sort"),
                Some(Icon::SortAsc),
                vec![
                    CtxRow::item(
                        tr("升序 (A→Z)", "Sort A to Z"),
                        Some(Icon::SortAsc),
                        "",
                        CtxAct::PivotSortLabelAsc,
                    )
                    .with_checked(cur_sort == FieldSortMode::PinyinAsc),
                    CtxRow::item(
                        tr("降序 (Z→A)", "Sort Z to A"),
                        Some(Icon::SortDesc),
                        "",
                        CtxAct::PivotSortLabelDesc,
                    )
                    .with_checked(cur_sort == FieldSortMode::PinyinDesc),
                    CtxRow::item(
                        tr("按汇总值降序", "Sort by Values (High→Low)"),
                        Some(Icon::SortDesc),
                        "",
                        CtxAct::PivotSortValDesc,
                    )
                    .with_enabled(has_values)
                    .with_checked(matches!(cur_sort, FieldSortMode::ValueDesc(_))),
                    CtxRow::item(
                        tr("按汇总值升序", "Sort by Values (Low→High)"),
                        Some(Icon::SortAsc),
                        "",
                        CtxAct::PivotSortValAsc,
                    )
                    .with_enabled(has_values)
                    .with_checked(matches!(cur_sort, FieldSortMode::ValueAsc(_))),
                    CtxRow::sep(),
                    CtxRow::item(
                        tr("其他排序选项…", "More Sort Options…"),
                        Some(Icon::SortDialog),
                        "",
                        CtxAct::PivotMoreSortOptions,
                    ),
                ],
            )
        };

        let build_subtotal_pos_items = || -> Vec<CtxRow> {
            let pos = model.options.subtotal_pos;
            vec![
                CtxRow::item(
                    tr("在组底部显示分类汇总", "Show Subtotals at Bottom of Group"),
                    None,
                    "",
                    CtxAct::PivotSubtotalPos(SubtotalPos::Bottom),
                )
                .with_checked(pos == SubtotalPos::Bottom),
                CtxRow::item(
                    tr("在组顶部显示分类汇总", "Show Subtotals at Top of Group"),
                    None,
                    "",
                    CtxAct::PivotSubtotalPos(SubtotalPos::Top),
                )
                .with_checked(pos == SubtotalPos::Top),
                CtxRow::item(
                    tr("不显示所有分类汇总", "Do Not Show Subtotals"),
                    None,
                    "",
                    CtxAct::PivotSubtotalPos(SubtotalPos::Off),
                )
                .with_checked(pos == SubtotalPos::Off),
            ]
        };

        let build_subtotal_split_row = |is_row: bool, field_idx: usize, include_siblings: bool| -> CtxRow {
            let fname = self.pivot_axis_field_display_name(model, is_row, field_idx);
            let ext = if is_row {
                model.options.row_ext.get(field_idx)
            } else {
                model.options.col_ext.get(field_idx)
            };
            let pos_off = model.options.subtotal_pos == SubtotalPos::Off;
            let eff_mode = ext
                .map(AxisFieldExt::effective_subtotal_mode)
                .unwrap_or(SubtotalMode::Auto);
            let sub_on = eff_mode.is_enabled() && !pos_off;
            let custom_aggs = if !pos_off { eff_mode.custom_aggs() } else { None };
            let mut kids = vec![
                CtxRow::item(tr("自动", "Automatic"), None, "", CtxAct::PivotSubtotalAuto)
                    .with_checked(!pos_off && matches!(eff_mode, SubtotalMode::Auto)),
                CtxRow::item(tr("无", "None"), None, "", CtxAct::PivotSubtotalNone)
                    .with_checked(!sub_on),
                CtxRow::sep(),
            ];
            for &agg in Agg::NATIVE {
                kids.push(
                    CtxRow::item(
                        crate::i18n::tr(agg.label()),
                        None,
                        "",
                        CtxAct::PivotSubtotalCustomAgg(agg),
                    )
                    .with_checked(custom_aggs.is_some_and(|v| v.contains(&agg))),
                );
            }
            if include_siblings {
                let axis_len = if is_row {
                    model.spec.rows.len()
                } else {
                    model.spec.cols.len()
                };
                if axis_len > 1 {
                    kids.push(CtxRow::sep());
                    for other_i in 0..axis_len {
                        if other_i == field_idx {
                            continue;
                        }
                        let oname = self.pivot_axis_field_display_name(model, is_row, other_i);
                        let oext = if is_row {
                            model.options.row_ext.get(other_i)
                        } else {
                            model.options.col_ext.get(other_i)
                        };
                        let o_on = !pos_off
                            && oext.is_none_or(|e| e.effective_subtotal_mode().is_enabled());
                        kids.push(
                            CtxRow::item(
                                if en {
                                    format!("Subtotal \"{oname}\"")
                                } else {
                                    format!("分类汇总“{oname}”")
                                },
                                None,
                                "",
                                CtxAct::PivotToggleSubtotalAxisField(is_row, other_i),
                            )
                            .with_checked(o_on),
                        );
                    }
                }
            }
            kids.push(CtxRow::sep());
            kids.extend(build_subtotal_pos_items());
            CtxRow::split(
                if en {
                    format!("Subtotal \"{fname}\"")
                } else {
                    format!("分类汇总“{fname}”")
                },
                Some(Icon::Sum),
                "",
                CtxAct::PivotToggleSubtotalField,
                kids,
            )
            .with_checked(sub_on)
        };

        let build_expand_menu = |item_state: Option<(bool, bool)>,
                                 axis_field: Option<(bool, usize)>|
         -> CtxRow {
            let mut expand_kids = Vec::new();
            if let Some((collapsible, collapsed)) = item_state
                && collapsible
            {
                expand_kids.push(CtxRow::item(
                    if collapsed {
                        tr("展开", "Expand")
                    } else {
                        tr("折叠", "Collapse")
                    },
                    Some(if collapsed {
                        Icon::ShowDetail
                    } else {
                        Icon::HideDetail
                    }),
                    dbl,
                    if collapsed {
                        CtxAct::PivotExpandItem
                    } else {
                        CtxAct::PivotCollapseItem
                    },
                ));
                expand_kids.push(CtxRow::sep());
            }
            if let Some((is_r, fi)) = axis_field {
                let axis_len = if is_r {
                    model.spec.rows.len()
                } else {
                    model.spec.cols.len()
                };
                let field_collapsible = fi + 1 < axis_len;
                expand_kids.push(
                    CtxRow::item(
                        tr("展开整个字段", "Expand Entire Field"),
                        Some(Icon::ShowDetail),
                        "",
                        CtxAct::PivotExpandEntireField,
                    )
                    .with_enabled(field_collapsible),
                );
                expand_kids.push(
                    CtxRow::item(
                        tr("折叠整个字段", "Collapse Entire Field"),
                        Some(Icon::HideDetail),
                        "",
                        CtxAct::PivotCollapseEntireField,
                    )
                    .with_enabled(field_collapsible),
                );
                expand_kids.push(CtxRow::sep());
            }
            expand_kids.push(
                CtxRow::item(
                    tr("展开全部字段", "Expand All Fields"),
                    Some(Icon::ShowDetail),
                    "",
                    CtxAct::PivotExpandAll,
                )
                .with_enabled(any_collapsible),
            );
            expand_kids.push(
                CtxRow::item(
                    tr("折叠全部字段", "Collapse All Fields"),
                    Some(Icon::HideDetail),
                    "",
                    CtxAct::PivotCollapseAll,
                )
                .with_enabled(any_collapsible),
            );
            let lvl_axis = match axis_field {
                Some((is_r, _)) => {
                    let n = if is_r {
                        model.spec.rows.len()
                    } else {
                        model.spec.cols.len()
                    };
                    (n >= 3).then_some((is_r, n))
                }
                None if model.spec.rows.len() >= 3 => Some((true, model.spec.rows.len())),
                None if model.spec.cols.len() >= 3 => Some((false, model.spec.cols.len())),
                None => None,
            };
            if let Some((is_r, n)) = lvl_axis {
                expand_kids.push(CtxRow::sep());
                for lvl in 0..n {
                    let nm = self.pivot_axis_field_display_name(model, is_r, lvl);
                    let lbl = if lvl == 0 {
                        if en {
                            format!("Level 1: \"{nm}\" only")
                        } else {
                            format!("仅显示“{nm}” (第1级)")
                        }
                    } else if lvl + 1 == n {
                        if en {
                            format!("Expand to \"{nm}\" (All)")
                        } else {
                            format!("展开至“{nm}” (全部)")
                        }
                    } else if en {
                        format!("Expand to \"{nm}\" (Level {})", lvl + 1)
                    } else {
                        format!("展开至“{nm}” (第{}级)", lvl + 1)
                    };
                    expand_kids.push(CtxRow::item(
                        lbl,
                        None,
                        "",
                        CtxAct::PivotExpandToLevel(is_r, lvl),
                    ));
                }
            }
            CtxRow::parent(
                tr("展开/折叠", "Expand/Collapse"),
                Some(Icon::ShowDetail),
                expand_kids,
            )
            .with_enabled(any_collapsible)
        };

        let build_axis_filter_menu =
            |is_row: bool, field_idx: usize, item_key: Option<&str>, with_item_ops: bool| -> CtxRow {
                let fname = self.pivot_axis_field_display_name(model, is_row, field_idx);
                let ext = if is_row {
                    model.options.row_ext.get(field_idx)
                } else {
                    model.options.col_ext.get(field_idx)
                };
                let axis_field = if is_row {
                    model.spec.rows.get(field_idx)
                } else {
                    model.spec.cols.get(field_idx)
                };
                let is_filtered = ext.is_some_and(AxisFieldExt::is_filtered);
                let is_date = ext.is_some_and(|e| e.date_filter.is_some())
                    || axis_field.is_some_and(|f| self.axis_field_looks_like_date(model, f.col, &f.group));
                let mut kids = Vec::new();
                if with_item_ops {
                    kids.push(
                        CtxRow::item(
                            tr("仅保留所选项目", "Keep Only Selected Items"),
                            Some(Icon::Filter),
                            "",
                            CtxAct::PivotFilterKeepOnly,
                        )
                        .with_enabled(item_key.is_some()),
                    );
                    kids.push(
                        CtxRow::item(
                            tr("隐藏所选项目", "Hide Selected Items"),
                            Some(Icon::HideDetail),
                            "",
                            CtxAct::PivotFilterHideSelected,
                        )
                        .with_enabled(item_key.is_some()),
                    );
                    kids.push(CtxRow::sep());
                }
                kids.push(CtxRow::item(
                    tr("打开筛选下拉菜单…", "Open Filter Dropdown…"),
                    Some(Icon::Filter),
                    "Alt+↓",
                    CtxAct::PivotFilterOpenPopup(0),
                ));
                kids.push(
                    CtxRow::item(
                        if en {
                            format!("Clear Filter from \"{fname}\"")
                        } else {
                            format!("从“{fname}”中清除筛选")
                        },
                        Some(Icon::Eraser),
                        "",
                        CtxAct::PivotFilterClearField,
                    )
                    .with_enabled(is_filtered),
                );
                kids.push(
                    CtxRow::item(
                        tr("清除全部筛选", "Clear All Filters"),
                        Some(Icon::Eraser),
                        "",
                        CtxAct::PivotClearAllFilters,
                    )
                    .with_enabled(any_filtered),
                );
                kids.push(CtxRow::sep());
                kids.push(CtxRow::item(
                    tr("标签筛选…", "Label Filters…"),
                    Some(Icon::Filter),
                    "",
                    CtxAct::PivotFilterOpenPopup(2),
                ));
                if is_date {
                    kids.push(CtxRow::item(
                        tr("日期筛选…", "Date Filters…"),
                        Some(Icon::Filter),
                        "",
                        CtxAct::PivotFilterOpenPopup(4),
                    ));
                }
                kids.push(
                    CtxRow::item(
                        tr("值筛选…", "Value Filters…"),
                        Some(Icon::Sum),
                        "",
                        CtxAct::PivotFilterOpenPopup(3),
                    )
                    .with_enabled(has_values),
                );
                kids.push(
                    CtxRow::item(
                        tr("前 10 项…", "Top 10…"),
                        Some(Icon::Filter),
                        "",
                        CtxAct::PivotFilterOpenPopup(1),
                    )
                    .with_enabled(has_values),
                );
                CtxRow::parent(tr("筛选", "Filter"), Some(Icon::Filter), kids)
            };

        let build_move_field_menu = |zone: PivotZone, idx: usize, len: usize| -> CtxRow {
            let mut kids = Vec::new();
            if len > 1 {
                kids.push(
                    CtxRow::item(tr("移至开头", "Move to Beginning"), None, "", CtxAct::PivotMoveField(-2))
                        .with_enabled(idx > 0),
                );
                kids.push(
                    CtxRow::item(tr("上移", "Move Up"), None, "", CtxAct::PivotMoveField(-1))
                        .with_enabled(idx > 0),
                );
                kids.push(
                    CtxRow::item(tr("下移", "Move Down"), None, "", CtxAct::PivotMoveField(1))
                        .with_enabled(idx + 1 < len),
                );
                kids.push(
                    CtxRow::item(tr("移至末尾", "Move to End"), None, "", CtxAct::PivotMoveField(2))
                        .with_enabled(idx + 1 < len),
                );
                kids.push(CtxRow::sep());
            }
            for (z, zh, en_z, op) in [
                (PivotZone::Row, "移动到「行」", "Move to Rows", 10i8),
                (PivotZone::Col, "移动到「列」", "Move to Columns", 11i8),
                (PivotZone::Filter, "移动到「筛选器」", "Move to Filters", 12i8),
                (PivotZone::Value, "移动到「值」", "Move to Values", 13i8),
            ] {
                if z != zone {
                    kids.push(CtxRow::item(tr(zh, en_z), None, "", CtxAct::PivotMoveField(op)));
                }
            }
            CtxRow::parent(tr("移动字段", "Move Field"), Some(Icon::SortDialog), kids)
        };

        let build_layout_display_menu = || -> CtxRow {
            let layout = model.options.report_layout;
            let any_blank = model.options.row_ext.iter().any(|e| e.blank_line);
            CtxRow::parent(
                tr("布局与显示", "Layout & Display"),
                Some(Icon::Table),
                vec![
                    CtxRow::item(
                        tr("以压缩形式显示", "Show in Compact Form"),
                        None,
                        "",
                        CtxAct::PivotReportLayout(ReportLayout::Compact),
                    )
                    .with_checked(layout == ReportLayout::Compact),
                    CtxRow::item(
                        tr("以大纲形式显示", "Show in Outline Form"),
                        None,
                        "",
                        CtxAct::PivotReportLayout(ReportLayout::Outline),
                    )
                    .with_checked(layout == ReportLayout::Outline),
                    CtxRow::item(
                        tr("以表格形式显示", "Show in Tabular Form"),
                        None,
                        "",
                        CtxAct::PivotReportLayout(ReportLayout::Tabular),
                    )
                    .with_checked(layout == ReportLayout::Tabular),
                    CtxRow::sep(),
                    CtxRow::item(
                        tr("重复所有项目标签", "Repeat All Item Labels"),
                        None,
                        "",
                        CtxAct::PivotToggleRepeatLabels,
                    )
                    .with_checked(model.options.repeat_labels),
                    CtxRow::item(
                        tr("每项后插入空行", "Insert Blank Line After Each Item"),
                        None,
                        "",
                        CtxAct::PivotToggleBlankLines,
                    )
                    .with_checked(any_blank),
                    CtxRow::sep(),
                    CtxRow::item(
                        tr("显示 +/- 按钮", "Show +/- Buttons"),
                        None,
                        "",
                        CtxAct::PivotToggleDrillButtons,
                    )
                    .with_checked(model.options.show_drill),
                    CtxRow::item(
                        tr("显示字段标题", "Show Field Headers"),
                        None,
                        "",
                        CtxAct::PivotToggleFieldHeaders,
                    )
                    .with_checked(model.options.show_headers),
                ],
            )
        };

        let build_grand_totals_kids = || -> Vec<CtxRow> {
            let rg = model.options.row_grand_totals;
            let cg = model.options.col_grand_totals;
            vec![
                CtxRow::item(
                    tr("对行和列启用", "On for Rows and Columns"),
                    None,
                    "",
                    CtxAct::PivotGrandTotals(true, true),
                )
                .with_checked(rg && cg),
                CtxRow::item(
                    tr("仅对行启用", "On for Rows Only"),
                    None,
                    "",
                    CtxAct::PivotGrandTotals(true, false),
                )
                .with_checked(rg && !cg),
                CtxRow::item(
                    tr("仅对列启用", "On for Columns Only"),
                    None,
                    "",
                    CtxAct::PivotGrandTotals(false, true),
                )
                .with_checked(!rg && cg),
                CtxRow::item(
                    tr("对行和列禁用", "Off for Rows and Columns"),
                    None,
                    "",
                    CtxAct::PivotGrandTotals(false, false),
                )
                .with_checked(!rg && !cg),
            ]
        };

        match ctx {
            PivotCellContext::ValueCell { val_idx } => {
                let vf = model.spec.values.get(val_idx);
                let cur_agg = vf.map(|v| v.agg);
                let cur_sa = vf.map(|v| v.show_as);
                let mut rows = vec![
                    CtxRow::item(tr("复制", "Copy"), Some(Icon::Copy), "Ctrl+C", CtxAct::Copy),
                    CtxRow::item(tr("设置单元格格式…", "Format Cells…"), Some(Icon::FontColor), "Ctrl+1", CtxAct::FormatCells),
                    CtxRow::item(tr("数字格式…", "Number Format…"), Some(Icon::Percent), "", CtxAct::PivotNumberFormat),
                    CtxRow::sep(),
                    refresh_row(),
                    CtxRow::item(tr("更改数据源…", "Change Data Source…"), Some(Icon::Table), "", CtxAct::PivotChangeSource),
                    CtxRow::sep(),
                    CtxRow::parent(
                        tr("排序", "Sort"),
                        Some(Icon::SortDesc),
                        vec![
                            CtxRow::item(tr("升序（低→高）", "Sort Smallest to Largest"), Some(Icon::SortAsc), "", CtxAct::PivotSortValAsc),
                            CtxRow::item(tr("降序（高→低）", "Sort Largest to Smallest"), Some(Icon::SortDesc), "", CtxAct::PivotSortValDesc),
                            CtxRow::sep(),
                            CtxRow::item(tr("其他排序选项…", "More Sort Options…"), Some(Icon::SortDialog), "", CtxAct::PivotMoreSortOptions),
                        ],
                    ),
                    CtxRow::parent(tr("值汇总方式", "Summarize Values By"), Some(Icon::Sum), all_agg_rows(cur_agg)),
                    CtxRow::parent(tr("值显示方式", "Show Values As"), Some(Icon::Percent), all_show_as_rows(cur_sa)),
                ];
                if any_collapsible {
                    rows.push(build_expand_menu(None, None));
                }
                rows.extend([
                    CtxRow::sep(),
                    CtxRow::item(tr("查看明细（下钻）", "Show Details (Drill Down)"), Some(Icon::Find), dbl, CtxAct::PivotDrillDown),
                    CtxRow::item(tr("值字段设置…", "Value Field Settings…"), Some(Icon::PivotOptions), "", CtxAct::PivotFieldSettings),
                    CtxRow::item(tr("插入切片器…", "Insert Slicer…"), Some(Icon::Filter), "", CtxAct::PivotInsertSlicer),
                    CtxRow::item(tr("透视表选项…", "PivotTable Options…"), Some(Icon::PivotOptions), "", CtxAct::PivotOptions),
                    CtxRow::item(field_list_label, Some(Icon::ViewPane), "", CtxAct::PivotToggleFieldList),
                    CtxRow::item(tr("删除透视表", "Delete PivotTable"), Some(Icon::Eraser), "", CtxAct::PivotDelete),
                ]);
                rows
            }
            PivotCellContext::AxisLabel {
                is_row,
                field_idx,
                item_key,
                collapsible,
                collapsed,
                ..
            } => {
                let fname = self.pivot_axis_field_display_name(model, is_row, field_idx);
                let ext = if is_row {
                    model.options.row_ext.get(field_idx)
                } else {
                    model.options.col_ext.get(field_idx)
                };
                let axis_field = if is_row {
                    model.spec.rows.get(field_idx)
                } else {
                    model.spec.cols.get(field_idx)
                };
                let cur_sort = ext.map(|e| e.sort).unwrap_or_default();
                let is_grouped = axis_field.is_some_and(|f| f.group != GroupBy::None);
                let item_disp = item_key
                    .as_deref()
                    .map(|k| {
                        ext.and_then(|e| e.item_captions.get(k))
                            .filter(|s| !s.is_empty())
                            .cloned()
                            .unwrap_or_else(|| {
                                format_pivot_item_default_caption(
                                    self.wb.date_system,
                                    axis_field.map_or(&GroupBy::None, |f| &f.group),
                                    k,
                                )
                            })
                    })
                    .unwrap_or_else(|| tr("当前项", "Item").into());
                let short_item: String = item_disp.chars().take(12).collect();

                vec![
                    CtxRow::item(tr("复制", "Copy"), Some(Icon::Copy), "Ctrl+C", CtxAct::Copy),
                    CtxRow::item(tr("设置单元格格式…", "Format Cells…"), Some(Icon::FontColor), "Ctrl+1", CtxAct::FormatCells),
                    CtxRow::sep(),
                    refresh_row(),
                    CtxRow::item(tr("更改数据源…", "Change Data Source…"), Some(Icon::Table), "", CtxAct::PivotChangeSource),
                    CtxRow::sep(),
                    build_axis_sort_menu(cur_sort),
                    build_axis_filter_menu(is_row, field_idx, item_key.as_deref(), true),
                    CtxRow::parent(
                        tr("移动", "Move"),
                        Some(Icon::SortDialog),
                        vec![
                            CtxRow::item(if en { format!("Move \"{short_item}\" to Beginning") } else { format!("将“{short_item}”移至开头") }, None, "", CtxAct::PivotMoveItem(-2))
                                .with_enabled(item_key.is_some()),
                            CtxRow::item(if en { format!("Move \"{short_item}\" Up") } else { format!("上移“{short_item}”") }, None, "", CtxAct::PivotMoveItem(-1))
                                .with_enabled(item_key.is_some()),
                            CtxRow::item(if en { format!("Move \"{short_item}\" Down") } else { format!("下移“{short_item}”") }, None, "", CtxAct::PivotMoveItem(1))
                                .with_enabled(item_key.is_some()),
                            CtxRow::item(if en { format!("Move \"{short_item}\" to End") } else { format!("将“{short_item}”移至末尾") }, None, "", CtxAct::PivotMoveItem(2))
                                .with_enabled(item_key.is_some()),
                        ],
                    ),
                    CtxRow::sep(),
                    build_subtotal_split_row(is_row, field_idx, false),
                    build_expand_menu(Some((collapsible, collapsed)), Some((is_row, field_idx))),
                    CtxRow::item(tr("创建组…", "Group…"), Some(Icon::GroupRows), "Shift+Alt+→", CtxAct::PivotGroupSelection),
                    CtxRow::item(tr("取消组合", "Ungroup"), Some(Icon::UngroupRows), "Shift+Alt+←", CtxAct::PivotUngroup)
                        .with_enabled(is_grouped),
                    build_layout_display_menu(),
                    CtxRow::sep(),
                    CtxRow::item(if en { format!("Remove \"{fname}\"") } else { format!("删除“{fname}”") }, Some(Icon::Eraser), "", CtxAct::PivotRemoveField),
                    CtxRow::item(tr("字段设置…", "Field Settings…"), Some(Icon::PivotOptions), "", CtxAct::PivotFieldSettings),
                    CtxRow::item(tr("插入切片器…", "Insert Slicer…"), Some(Icon::Filter), "", CtxAct::PivotInsertSlicer),
                    CtxRow::item(tr("透视表选项…", "PivotTable Options…"), Some(Icon::PivotOptions), "", CtxAct::PivotOptions),
                    CtxRow::item(field_list_label, Some(Icon::ViewPane), "", CtxAct::PivotToggleFieldList),
                    CtxRow::item(tr("删除透视表", "Delete PivotTable"), Some(Icon::Eraser), "", CtxAct::PivotDelete),
                ]
            }
            PivotCellContext::GrandTotal { val_idx, .. } => {
                let mut rows = vec![
                    CtxRow::item(tr("复制", "Copy"), Some(Icon::Copy), "Ctrl+C", CtxAct::Copy),
                    CtxRow::item(tr("设置单元格格式…", "Format Cells…"), Some(Icon::FontColor), "Ctrl+1", CtxAct::FormatCells),
                    CtxRow::item(tr("数字格式…", "Number Format…"), Some(Icon::Percent), "", CtxAct::PivotNumberFormat),
                    CtxRow::sep(),
                    refresh_row(),
                    CtxRow::item(tr("更改数据源…", "Change Data Source…"), Some(Icon::Table), "", CtxAct::PivotChangeSource),
                    CtxRow::item(tr("查看明细（下钻）", "Show Details (Drill Down)"), Some(Icon::Find), dbl, CtxAct::PivotDrillDown)
                        .with_enabled(val_idx.is_some()),
                ];
                if let Some(vi) = val_idx {
                    let vf = model.spec.values.get(vi);
                    rows.push(CtxRow::sep());
                    rows.push(CtxRow::parent(
                        tr("排序", "Sort"),
                        Some(Icon::SortDesc),
                        vec![
                            CtxRow::item(tr("升序（低→高）", "Sort Smallest to Largest"), Some(Icon::SortAsc), "", CtxAct::PivotSortValAsc),
                            CtxRow::item(tr("降序（高→低）", "Sort Largest to Smallest"), Some(Icon::SortDesc), "", CtxAct::PivotSortValDesc),
                            CtxRow::sep(),
                            CtxRow::item(tr("其他排序选项…", "More Sort Options…"), Some(Icon::SortDialog), "", CtxAct::PivotMoreSortOptions),
                        ],
                    ));
                    rows.push(CtxRow::parent(tr("值汇总方式", "Summarize Values By"), Some(Icon::Sum), all_agg_rows(vf.map(|v| v.agg))));
                    rows.push(CtxRow::parent(tr("值显示方式", "Show Values As"), Some(Icon::Percent), all_show_as_rows(vf.map(|v| v.show_as))));
                }
                rows.push(CtxRow::sep());
                rows.push(CtxRow::split(
                    tr("删除总计", "Remove Grand Total"),
                    Some(Icon::Eraser),
                    "",
                    CtxAct::PivotRemoveGrandTotal,
                    build_grand_totals_kids(),
                ));
                rows.push(CtxRow::item(tr("透视表选项…", "PivotTable Options…"), Some(Icon::PivotOptions), "", CtxAct::PivotOptions));
                rows.push(CtxRow::item(field_list_label, Some(Icon::ViewPane), "", CtxAct::PivotToggleFieldList));
                rows.push(CtxRow::item(tr("删除透视表", "Delete PivotTable"), Some(Icon::Eraser), "", CtxAct::PivotDelete));
                rows
            }
            PivotCellContext::Header {
                is_row,
                field_idx,
                val_idx,
                is_data_caption,
            } => {
                let mut rows = vec![
                    CtxRow::item(tr("复制", "Copy"), Some(Icon::Copy), "Ctrl+C", CtxAct::Copy),
                    CtxRow::item(tr("设置单元格格式…", "Format Cells…"), Some(Icon::FontColor), "Ctrl+1", CtxAct::FormatCells),
                ];
                if val_idx.is_some() {
                    rows.push(CtxRow::item(
                        tr("数字格式…", "Number Format…"),
                        Some(Icon::Percent),
                        "",
                        CtxAct::PivotNumberFormat,
                    ));
                }
                rows.push(CtxRow::sep());
                rows.push(refresh_row());
                rows.push(CtxRow::item(
                    tr("更改数据源…", "Change Data Source…"),
                    Some(Icon::Table),
                    "",
                    CtxAct::PivotChangeSource,
                ));
                if let Some(vi) = val_idx {
                    let vf = model.spec.values.get(vi);
                    rows.push(CtxRow::sep());
                    rows.push(CtxRow::parent(
                        tr("排序", "Sort"),
                        Some(Icon::SortDesc),
                        vec![
                            CtxRow::item(tr("升序（低→高）", "Sort Smallest to Largest"), Some(Icon::SortAsc), "", CtxAct::PivotSortValAsc),
                            CtxRow::item(tr("降序（高→低）", "Sort Largest to Smallest"), Some(Icon::SortDesc), "", CtxAct::PivotSortValDesc),
                            CtxRow::sep(),
                            CtxRow::item(tr("其他排序选项…", "More Sort Options…"), Some(Icon::SortDialog), "", CtxAct::PivotMoreSortOptions),
                        ],
                    ));
                    rows.push(CtxRow::parent(tr("值汇总方式", "Summarize Values By"), Some(Icon::Sum), all_agg_rows(vf.map(|v| v.agg))));
                    rows.push(CtxRow::parent(tr("值显示方式", "Show Values As"), Some(Icon::Percent), all_show_as_rows(vf.map(|v| v.show_as))));
                    if any_collapsible {
                        rows.push(build_expand_menu(None, None));
                    }
                    rows.push(CtxRow::sep());
                    if vi < model.spec.values.len() {
                        let vname = vf
                            .and_then(|v| v.label.clone())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| {
                                vf.map(|v| self.field_header_name(model, v.col))
                                    .unwrap_or_else(|| tr("值", "Value").into())
                            });
                        if model.spec.values.len() > 1 {
                            rows.push(build_move_field_menu(PivotZone::Value, vi, model.spec.values.len()));
                        }
                        rows.push(CtxRow::item(
                            if en { format!("Remove \"{vname}\"") } else { format!("删除“{vname}”") },
                            Some(Icon::Eraser),
                            "",
                            CtxAct::PivotRemoveField,
                        ));
                    }
                    rows.push(CtxRow::item(tr("值字段设置…", "Value Field Settings…"), Some(Icon::PivotOptions), "", CtxAct::PivotFieldSettings));
                } else if let (Some(ir), Some(fi)) = (is_row, field_idx) {
                    let fname = self.pivot_axis_field_display_name(model, ir, fi);
                    let ext = if ir {
                        model.options.row_ext.get(fi)
                    } else {
                        model.options.col_ext.get(fi)
                    };
                    let axis_field = if ir {
                        model.spec.rows.get(fi)
                    } else {
                        model.spec.cols.get(fi)
                    };
                    let cur_sort = ext.map(|e| e.sort).unwrap_or_default();
                    let is_grouped = axis_field.is_some_and(|f| f.group != GroupBy::None);
                    let axis_len = if ir {
                        model.spec.rows.len()
                    } else {
                        model.spec.cols.len()
                    };
                    let zone = if ir { PivotZone::Row } else { PivotZone::Col };
                    let include_compact_siblings =
                        model.options.report_layout == ReportLayout::Compact && axis_len > 1;
                    rows.push(CtxRow::sep());
                    rows.push(build_axis_sort_menu(cur_sort));
                    rows.push(build_axis_filter_menu(ir, fi, None, false));
                    rows.push(build_move_field_menu(zone, fi, axis_len));
                    rows.push(CtxRow::sep());
                    rows.push(build_subtotal_split_row(ir, fi, include_compact_siblings));
                    rows.push(build_expand_menu(None, Some((ir, fi))));
                    rows.push(CtxRow::item(
                        tr("创建组…", "Group…"),
                        Some(Icon::GroupRows),
                        "Shift+Alt+→",
                        CtxAct::PivotGroupField,
                    ));
                    rows.push(
                        CtxRow::item(
                            tr("取消组合", "Ungroup"),
                            Some(Icon::UngroupRows),
                            "Shift+Alt+←",
                            CtxAct::PivotUngroup,
                        )
                        .with_enabled(is_grouped),
                    );
                    rows.push(build_layout_display_menu());
                    rows.push(CtxRow::sep());
                    rows.push(CtxRow::item(
                        if en { format!("Remove \"{fname}\"") } else { format!("删除“{fname}”") },
                        Some(Icon::Eraser),
                        "",
                        CtxAct::PivotRemoveField,
                    ));
                    rows.push(CtxRow::item(
                        tr("字段设置…", "Field Settings…"),
                        Some(Icon::PivotOptions),
                        "",
                        CtxAct::PivotFieldSettings,
                    ));
                } else if is_data_caption {
                    let on_rows = model.options.values_axis == ValuesAxis::Row;
                    rows.push(CtxRow::sep());
                    rows.push(CtxRow::item(
                        if on_rows {
                            tr("将“值”移动到列", "Move Values to Columns")
                        } else {
                            tr("将“值”移动到行", "Move Values to Rows")
                        },
                        Some(Icon::SortDialog),
                        "",
                        CtxAct::PivotMoveField(if on_rows { 11 } else { 10 }),
                    ));
                    if any_collapsible {
                        rows.push(build_expand_menu(None, None));
                    }
                    rows.push(build_layout_display_menu());
                } else {
                    rows.push(CtxRow::sep());
                    if any_collapsible {
                        rows.push(build_expand_menu(None, None));
                    }
                    rows.push(CtxRow::parent(
                        tr("分类汇总", "Subtotals"),
                        Some(Icon::Sum),
                        build_subtotal_pos_items(),
                    ));
                    rows.push(build_layout_display_menu());
                }
                rows.push(CtxRow::sep());
                rows.push(CtxRow::item(tr("插入切片器…", "Insert Slicer…"), Some(Icon::Filter), "", CtxAct::PivotInsertSlicer));
                rows.push(CtxRow::item(tr("透视表选项…", "PivotTable Options…"), Some(Icon::PivotOptions), "", CtxAct::PivotOptions));
                rows.push(CtxRow::item(field_list_label, Some(Icon::ViewPane), "", CtxAct::PivotToggleFieldList));
                rows.push(CtxRow::item(tr("删除透视表", "Delete PivotTable"), Some(Icon::Eraser), "", CtxAct::PivotDelete));
                rows
            }
            PivotCellContext::PageFilter { filter_idx } => {
                let ff = model.spec.filters.get(filter_idx);
                let fname = ff
                    .map(|f| self.field_header_name(model, f.col))
                    .unwrap_or_else(|| tr("筛选字段", "Filter Field").into());
                let is_filtered = ff.is_some_and(|f| !f.keep.is_empty());
                let pos_off = model.options.subtotal_pos == SubtotalPos::Off;
                let mut subtotal_kids = Vec::new();
                for (ri, _) in model.spec.rows.iter().enumerate() {
                    if ri + 1 < model.spec.rows.len() {
                        let rname = self.pivot_axis_field_display_name(model, true, ri);
                        let ron = !pos_off
                            && model
                                .options
                                .row_ext
                                .get(ri)
                                .is_none_or(|e| e.effective_subtotal_mode().is_enabled());
                        subtotal_kids.push(
                            CtxRow::item(
                                if en { format!("Subtotal \"{rname}\"") } else { format!("分类汇总“{rname}”") },
                                None,
                                "",
                                CtxAct::PivotToggleSubtotalAxisField(true, ri),
                            )
                            .with_checked(ron),
                        );
                    }
                }
                for (ci, _) in model.spec.cols.iter().enumerate() {
                    if ci + 1 < model.spec.cols.len() {
                        let cname = self.pivot_axis_field_display_name(model, false, ci);
                        let con = !pos_off
                            && model
                                .options
                                .col_ext
                                .get(ci)
                                .is_none_or(|e| e.effective_subtotal_mode().is_enabled());
                        subtotal_kids.push(
                            CtxRow::item(
                                if en { format!("Subtotal \"{cname}\"") } else { format!("分类汇总“{cname}”") },
                                None,
                                "",
                                CtxAct::PivotToggleSubtotalAxisField(false, ci),
                            )
                            .with_checked(con),
                        );
                    }
                }
                if !subtotal_kids.is_empty() {
                    subtotal_kids.push(CtxRow::sep());
                }
                subtotal_kids.extend(build_subtotal_pos_items());

                let mut rows = vec![
                    CtxRow::item(tr("复制", "Copy"), Some(Icon::Copy), "Ctrl+C", CtxAct::Copy),
                    CtxRow::item(tr("设置单元格格式…", "Format Cells…"), Some(Icon::FontColor), "Ctrl+1", CtxAct::FormatCells),
                    CtxRow::sep(),
                    refresh_row(),
                    CtxRow::item(tr("更改数据源…", "Change Data Source…"), Some(Icon::Table), "", CtxAct::PivotChangeSource),
                    CtxRow::sep(),
                    CtxRow::parent(
                        tr("筛选", "Filter"),
                        Some(Icon::Filter),
                        vec![
                            CtxRow::item(
                                tr("打开筛选下拉菜单…", "Open Filter Dropdown…"),
                                Some(Icon::Filter),
                                "Alt+↓",
                                CtxAct::PivotFilterOpenPopup(0),
                            ),
                            CtxRow::item(
                                if en {
                                    format!("Clear Filter from \"{fname}\"")
                                } else {
                                    format!("从“{fname}”中清除筛选")
                                },
                                Some(Icon::Eraser),
                                "",
                                CtxAct::PivotFilterClearField,
                            )
                            .with_enabled(is_filtered),
                            CtxRow::item(
                                tr("清除全部筛选", "Clear All Filters"),
                                Some(Icon::Eraser),
                                "",
                                CtxAct::PivotClearAllFilters,
                            )
                            .with_enabled(any_filtered),
                            CtxRow::sep(),
                            CtxRow::item(
                                tr("显示报表筛选页…", "Show Report Filter Pages…"),
                                Some(Icon::Table),
                                "",
                                CtxAct::PivotShowFilterPages,
                            ),
                        ],
                    ),
                    build_move_field_menu(PivotZone::Filter, filter_idx, model.spec.filters.len()),
                    CtxRow::sep(),
                    CtxRow::parent(tr("分类汇总", "Subtotals"), Some(Icon::Sum), subtotal_kids),
                ];
                if any_collapsible {
                    rows.push(build_expand_menu(None, None));
                }
                rows.extend([
                    build_layout_display_menu(),
                    CtxRow::sep(),
                    CtxRow::item(
                        if en { format!("Remove \"{fname}\"") } else { format!("删除“{fname}”") },
                        Some(Icon::Eraser),
                        "",
                        CtxAct::PivotRemoveField,
                    ),
                    CtxRow::item(tr("字段设置…", "Field Settings…"), Some(Icon::PivotOptions), "", CtxAct::PivotFieldSettings),
                    CtxRow::item(tr("插入切片器…", "Insert Slicer…"), Some(Icon::Filter), "", CtxAct::PivotInsertSlicer),
                    CtxRow::item(tr("透视表选项…", "PivotTable Options…"), Some(Icon::PivotOptions), "", CtxAct::PivotOptions),
                    CtxRow::item(field_list_label, Some(Icon::ViewPane), "", CtxAct::PivotToggleFieldList),
                    CtxRow::item(tr("删除透视表", "Delete PivotTable"), Some(Icon::Eraser), "", CtxAct::PivotDelete),
                ]);
                rows
            }
            PivotCellContext::EmptyPlaceholder => {
                vec![
                    CtxRow::item(tr("复制", "Copy"), Some(Icon::Copy), "Ctrl+C", CtxAct::Copy),
                    CtxRow::sep(),
                    refresh_row(),
                    CtxRow::item(tr("更改数据源…", "Change Data Source…"), Some(Icon::Table), "", CtxAct::PivotChangeSource),
                    CtxRow::item(tr("查看明细（下钻）", "Show Details (Drill Down)"), Some(Icon::Find), dbl, CtxAct::PivotDrillDown)
                        .with_enabled(false),
                    CtxRow::item(tr("插入切片器…", "Insert Slicer…"), Some(Icon::Filter), "", CtxAct::PivotInsertSlicer),
                    CtxRow::item(tr("透视表选项…", "PivotTable Options…"), Some(Icon::PivotOptions), "", CtxAct::PivotOptions),
                    CtxRow::item(field_list_label, Some(Icon::ViewPane), "", CtxAct::PivotToggleFieldList),
                    CtxRow::item(tr("删除透视表", "Delete PivotTable"), Some(Icon::Eraser), "", CtxAct::PivotDelete),
                ]
            }
        }
    }

    /// 定位当前光标对应的行/列轴字段 `(pidx, is_row, field_idx)`
    fn active_axis_field_target(&self) -> Option<(usize, bool, usize)> {
        let pidx = self.active_pivot_index()?;
        match self.pivot_cell_context_at(pidx, self.sel.0, self.sel.1) {
            PivotCellContext::AxisLabel { is_row, field_idx, .. } => Some((pidx, is_row, field_idx)),
            PivotCellContext::Header {
                is_row: Some(is_row),
                field_idx: Some(field_idx),
                ..
            } => Some((pidx, is_row, field_idx)),
            _ => {
                let m = &self.wb.pivots[pidx];
                if !m.spec.rows.is_empty() {
                    Some((pidx, true, 0))
                } else if !m.spec.cols.is_empty() {
                    Some((pidx, false, 0))
                } else {
                    None
                }
            }
        }
    }

    pub(crate) fn pivot_toggle_subtotal_at_sel(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let Some((pidx, is_row, fi)) = self.active_axis_field_target() else {
            return;
        };
        self.pivot_toggle_subtotal_for_pidx_field(pidx, is_row, fi);
    }

    pub(crate) fn pivot_toggle_subtotal_for_axis_field(&mut self, is_row: bool, fi: usize) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        self.pivot_toggle_subtotal_for_pidx_field(pidx, is_row, fi);
    }

    fn pivot_toggle_subtotal_for_pidx_field(&mut self, pidx: usize, is_row: bool, fi: usize) {
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        let axis_len = if is_row {
            self.wb.pivots[pidx].spec.rows.len()
        } else {
            self.wb.pivots[pidx].spec.cols.len()
        };
        if fi >= axis_len {
            return;
        }
        self.capture_pivot_undo_before();
        let pid = self.wb.pivots[pidx].id;
        self.wb.pivots[pidx].ensure_ext_synced();
        let model = &mut self.wb.pivots[pidx];
        let exts = if is_row {
            &mut model.options.row_ext
        } else {
            &mut model.options.col_ext
        };
        let sub_off = model.options.subtotal_pos == SubtotalPos::Off;
        let mut need_enable_pos = false;
        let mut changed = false;
        if let Some(ext) = exts.get_mut(fi) {
            let currently_on = ext.effective_subtotal_mode().is_enabled() && !sub_off;
            if currently_on {
                ext.set_subtotal_mode(SubtotalMode::None);
            } else {
                let next_mode = match &ext.subtotal_mode {
                    SubtotalMode::Custom(v) if !v.is_empty() => SubtotalMode::Custom(v.clone()),
                    _ => SubtotalMode::Auto,
                };
                ext.set_subtotal_mode(next_mode);
                if sub_off {
                    need_enable_pos = true;
                }
            }
            changed = true;
        }
        if need_enable_pos {
            model.options.subtotal_pos = SubtotalPos::Bottom;
        }
        if changed {
            self.recompute_pivot_by_id(pid, "切换字段分类汇总", true);
        }
    }

    /// 筛选下拉中分类汇总的当前状态：外层字段单独关闭时按「不显示」呈现，与报表所见一致。
    pub(super) fn pivot_filter_subtotal_state(
        &self,
        pidx: usize,
        target: PivotFilterTarget,
    ) -> SubtotalPos {
        let model = &self.wb.pivots[pidx];
        let (exts, len, fi) = match target {
            PivotFilterTarget::RowField(fi) => (&model.options.row_ext, model.spec.rows.len(), fi),
            PivotFilterTarget::ColField(fi) => (&model.options.col_ext, model.spec.cols.len(), fi),
            PivotFilterTarget::PageFilter(_) => return model.options.subtotal_pos,
        };
        let field_off = fi + 1 < len
            && exts
                .get(fi)
                .is_some_and(|e| !e.effective_subtotal_mode().is_enabled());
        if field_off { SubtotalPos::Off } else { model.options.subtotal_pos }
    }

    /// 从筛选下拉设置分类汇总位置；选择顶部或底部时，同时恢复该字段被单独关闭的分类汇总。
    pub(super) fn pivot_set_subtotal_pos_from_filter(
        &mut self,
        pid: u64,
        target: PivotFilterTarget,
        pos: SubtotalPos,
    ) {
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) else {
            return;
        };
        if self.pivot_filter_subtotal_state(pidx, target) == pos || self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        self.capture_pivot_undo_before();
        let model = &mut self.wb.pivots[pidx];
        model.ensure_ext_synced();
        model.options.subtotal_pos = pos;
        let ext = match target {
            PivotFilterTarget::RowField(fi) => model.options.row_ext.get_mut(fi),
            PivotFilterTarget::ColField(fi) => model.options.col_ext.get_mut(fi),
            PivotFilterTarget::PageFilter(_) => None,
        };
        if pos != SubtotalPos::Off
            && let Some(ext) = ext
            && !ext.effective_subtotal_mode().is_enabled()
        {
            ext.set_subtotal_mode(SubtotalMode::Auto);
        }
        self.recompute_pivot_by_id(pid, "调整透视表分类汇总", true);
    }

    /// 设置当前活动轴字段的分类汇总模式为「自动」或「无」。
    pub(crate) fn pivot_set_subtotal_mode_at_sel(&mut self, auto: bool) {
        if self.edit_blocked() {
            return;
        }
        let Some((pidx, is_row, fi)) = self.active_axis_field_target() else {
            return;
        };
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        let target_mode = if auto {
            SubtotalMode::Auto
        } else {
            SubtotalMode::None
        };
        let cur = &self.wb.pivots[pidx];
        let cur_ext = if is_row {
            cur.options.row_ext.get(fi)
        } else {
            cur.options.col_ext.get(fi)
        };
        let cur_mode = cur_ext
            .map(AxisFieldExt::effective_subtotal_mode)
            .unwrap_or(SubtotalMode::Auto);
        let sub_off = cur.options.subtotal_pos == SubtotalPos::Off;
        if cur_mode == target_mode && (!auto || !sub_off) {
            return;
        }
        self.capture_pivot_undo_before();
        let pid = self.wb.pivots[pidx].id;
        self.wb.pivots[pidx].ensure_ext_synced();
        let model = &mut self.wb.pivots[pidx];
        let ext = if is_row {
            &mut model.options.row_ext[fi]
        } else {
            &mut model.options.col_ext[fi]
        };
        ext.set_subtotal_mode(target_mode);
        if auto && model.options.subtotal_pos == SubtotalPos::Off {
            model.options.subtotal_pos = SubtotalPos::Bottom;
        }
        self.recompute_pivot_by_id(
            pid,
            if auto {
                "字段分类汇总设为自动"
            } else {
                "关闭字段分类汇总"
            },
            true,
        );
    }

    /// 切换当前活动轴字段的自定义多函数分类汇总（例如同时显示求和、平均值、最大值）。
    pub(crate) fn pivot_toggle_subtotal_custom_agg_at_sel(&mut self, agg: Agg) {
        if self.edit_blocked() {
            return;
        }
        let Some((pidx, is_row, fi)) = self.active_axis_field_target() else {
            return;
        };
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        self.capture_pivot_undo_before();
        let pid = self.wb.pivots[pidx].id;
        self.wb.pivots[pidx].ensure_ext_synced();
        let model = &mut self.wb.pivots[pidx];
        let sub_off = model.options.subtotal_pos == SubtotalPos::Off;
        let ext = if is_row {
            &mut model.options.row_ext[fi]
        } else {
            &mut model.options.col_ext[fi]
        };
        let mut aggs = match ext.effective_subtotal_mode() {
            SubtotalMode::Custom(v) if !sub_off => v,
            _ => Vec::new(),
        };
        if aggs.contains(&agg) {
            aggs.retain(|&x| x != agg);
        } else {
            aggs.push(agg);
        }
        let next_mode = if aggs.is_empty() {
            SubtotalMode::None
        } else {
            let ordered: Vec<Agg> = Agg::NATIVE
                .iter()
                .copied()
                .filter(|a| aggs.contains(a))
                .collect();
            SubtotalMode::Custom(ordered)
        };
        let enable_pos = next_mode.is_enabled() && sub_off;
        ext.set_subtotal_mode(next_mode);
        if enable_pos {
            model.options.subtotal_pos = SubtotalPos::Bottom;
        }
        self.recompute_pivot_by_id(pid, &format!("自定义分类汇总（{}）", agg.label()), true);
    }

    pub(crate) fn pivot_remove_active_field(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        let (zone, fi) = match self.pivot_cell_context_at(pidx, self.sel.0, self.sel.1) {
            PivotCellContext::PageFilter { filter_idx }
                if filter_idx < self.wb.pivots[pidx].spec.filters.len() =>
            {
                (PivotZone::Filter, filter_idx)
            }
            PivotCellContext::Header {
                val_idx: Some(vi), ..
            } if vi < self.wb.pivots[pidx].spec.values.len() => (PivotZone::Value, vi),
            _ => {
                let Some((_, is_row, fi)) = self.active_axis_field_target() else {
                    return;
                };
                (if is_row { PivotZone::Row } else { PivotZone::Col }, fi)
            }
        };
        self.capture_pivot_undo_before();
        let pid = self.wb.pivots[pidx].id;
        remove_from_zone(&mut self.wb.pivots[pidx], zone, fi);
        self.recompute_pivot_by_id(pid, "从透视表删除字段", true);
    }

    /// 移动当前选中的透视表字段（表头/页筛选/值标题/`Σ 值`）：
    /// `-2` 移至开头, `-1` 上移, `1` 下移, `2` 移至末尾,
    /// `10` 移动到「行」, `11` 移动到「列」, `12` 移动到「筛选器」, `13` 移动到「值」。
    pub(crate) fn pivot_move_active_field(&mut self, op: i8) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        let model = &self.wb.pivots[pidx];
        let Some(src_si) = self.source_sheet_index_of(model) else {
            return;
        };
        let (payload, cur_zone, cur_idx, cur_len) =
            match self.pivot_cell_context_at(pidx, self.sel.0, self.sel.1) {
                PivotCellContext::PageFilter { filter_idx }
                    if filter_idx < model.spec.filters.len() =>
                {
                    let col = model.spec.filters[filter_idx].col;
                    let lbl = self.field_header_name(model, col);
                    (
                        PivotDragPayload {
                            source: PivotDragSource::Zone(PivotZone::Filter, filter_idx),
                            col,
                            label: lbl,
                        },
                        PivotZone::Filter,
                        filter_idx,
                        model.spec.filters.len(),
                    )
                }
                PivotCellContext::Header {
                    is_data_caption: true,
                    ..
                } => {
                    let cur_z = if model.options.values_axis == ValuesAxis::Row {
                        PivotZone::Row
                    } else {
                        PivotZone::Col
                    };
                    (
                        PivotDragPayload {
                            source: PivotDragSource::ValuesVirtual,
                            col: u32::MAX,
                            label: model.options.data_caption.clone(),
                        },
                        cur_z,
                        0,
                        1,
                    )
                }
                PivotCellContext::Header {
                    val_idx: Some(vi), ..
                } if vi < model.spec.values.len() => {
                    let col = model.spec.values[vi].col;
                    let lbl = self.field_header_name(model, col);
                    (
                        PivotDragPayload {
                            source: PivotDragSource::Zone(PivotZone::Value, vi),
                            col,
                            label: lbl,
                        },
                        PivotZone::Value,
                        vi,
                        model.spec.values.len(),
                    )
                }
                _ => {
                    let Some((_, is_row, fi)) = self.active_axis_field_target() else {
                        return;
                    };
                    let (zone, fields) = if is_row {
                        (PivotZone::Row, &model.spec.rows)
                    } else {
                        (PivotZone::Col, &model.spec.cols)
                    };
                    let Some(f) = fields.get(fi) else {
                        return;
                    };
                    let lbl = self.field_header_name(model, f.col);
                    (
                        PivotDragPayload {
                            source: PivotDragSource::Zone(zone, fi),
                            col: f.col,
                            label: lbl,
                        },
                        zone,
                        fi,
                        fields.len(),
                    )
                }
            };

        let (target_zone, slot) = match op {
            -2 => (cur_zone, Some(0)),
            -1 => {
                if cur_idx == 0 {
                    return;
                }
                (cur_zone, Some(cur_idx - 1))
            }
            1 => {
                if cur_idx + 1 >= cur_len {
                    return;
                }
                (cur_zone, Some(cur_idx + 2))
            }
            2 => {
                if cur_idx + 1 >= cur_len {
                    return;
                }
                (cur_zone, Some(cur_len))
            }
            10 => (PivotZone::Row, None),
            11 => (PivotZone::Col, None),
            12 => (PivotZone::Filter, None),
            13 => (PivotZone::Value, None),
            _ => return,
        };
        let mut edited = Self::clone_pivot_light(&self.wb.pivots[pidx]);
        let changed = sheetcore::formula::with_date_system(self.wb.date_system, || {
            apply_field_drop(
                &mut edited,
                &payload,
                target_zone,
                slot,
                self.wb.sheet(src_si),
                &self.wb.styles,
            )
        });
        if !changed {
            return;
        }
        let pid = self.wb.pivots[pidx].id;
        self.capture_pivot_undo_before();
        let meta = std::mem::take(&mut self.wb.pivots[pidx].last_meta);
        edited.last_meta = meta;
        self.wb.pivots[pidx] = edited;
        self.recompute_pivot_by_id(pid, &format!("移动字段「{}」", payload.label), true);
    }

    pub(crate) fn pivot_remove_grand_total_at_sel(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        let ctx = self.pivot_cell_context_at(pidx, self.sel.0, self.sel.1);
        let pid = self.wb.pivots[pidx].id;
        self.capture_pivot_undo_before();
        match ctx {
            PivotCellContext::GrandTotal {
                is_row_grand_col,
                is_col_grand_row,
                ..
            } => {
                if is_row_grand_col {
                    self.wb.pivots[pidx].options.row_grand_totals = false;
                }
                if is_col_grand_row || !is_row_grand_col {
                    self.wb.pivots[pidx].options.col_grand_totals = false;
                }
            }
            _ => {
                self.wb.pivots[pidx].options.row_grand_totals = false;
                self.wb.pivots[pidx].options.col_grand_totals = false;
            }
        }
        self.recompute_pivot_by_id(pid, "删除总计", true);
    }

    /// 收集当前选区在活动行/列字段上的所有不重复项键
    fn selected_axis_item_keys(&self, pidx: usize, is_row: bool, field_idx: usize) -> Vec<String> {
        let model = &self.wb.pivots[pidx];
        let meta = &model.last_meta;
        let mut keys = Vec::new();
        let mut seen = HashSet::new();
        for (r1, c1, r2, c2) in self.sel_rects() {
            let r1 = r1.max(meta.rect.0);
            let r2 = r2.min(meta.rect.2);
            let c1 = c1.max(meta.rect.1);
            let c2 = c2.min(meta.rect.3);
            if r1 > r2 || c1 > c2 {
                continue;
            }
            for r in r1..=r2 {
                for c in c1..=c2 {
                    if let PivotCellContext::AxisLabel {
                        is_row: ir,
                        field_idx: fi,
                        item_key: Some(k),
                        ..
                    } = self.pivot_cell_context(pidx, r, c, false)
                        && ir == is_row
                        && fi == field_idx
                        && seen.insert(k.clone())
                    {
                        keys.push(k);
                    }
                }
            }
        }
        keys
    }

    pub(crate) fn pivot_filter_keep_or_hide_selected(&mut self, keep_only: bool) {
        let Some((pidx, is_row, fi)) = self.active_axis_field_target() else {
            return;
        };
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        let picked = self.selected_axis_item_keys(pidx, is_row, fi);
        if picked.is_empty() {
            self.status = "请先选中透视表中的行/列项目标签".into();
            return;
        }
        let model_clone = Self::clone_pivot_light(&self.wb.pivots[pidx]);
        let axis_field = if is_row {
            model_clone.spec.rows.get(fi).cloned()
        } else {
            model_clone.spec.cols.get(fi).cloned()
        };
        let Some(field) = axis_field else { return };
        let all_items = self.distinct_items_for_col_arc(&model_clone, field.col, &field.group);
        let picked_set: HashSet<&str> = picked.iter().map(String::as_str).collect();
        let old = if is_row { &model_clone.options.row_ext } else { &model_clone.options.col_ext };
        let hidden = old.get(fi).map_or(&[][..], |ext| ext.hidden_items.as_slice());
        // Validate a draft, including the last member left after other filters.
        // Refusal must not modify the live model or discard an unrelated undo snapshot.
        let next: Vec<String> = if keep_only {
            all_items.iter().filter(|it| !member_is_selected(&it.key, &picked_set))
                .map(|it| it.key.clone()).collect()
        } else {
            let saved: sheetcore::pivot::MemberSelection<'_> = hidden.iter().map(String::as_str).collect();
            let mut next = hidden.to_vec();
            next.extend(picked.iter().filter(|key| !saved.contains(key)).cloned());
            next
        };
        let excluded: sheetcore::pivot::MemberSelection<'_> = next.iter().map(String::as_str).collect();
        if all_items.iter().all(|it| excluded.contains(&it.key))
            || (!keep_only && visible_axis_keys(&self.wb.pivots[pidx], is_row, fi)
                .iter().all(|key| excluded.contains(key)))
        {
            self.status = "至少需要保留一个可见项目，无法隐藏全部项目".into();
            return;
        }
        if next == hidden {
            return;
        }
        self.capture_pivot_undo_before();
        let pid = self.wb.pivots[pidx].id;
        self.wb.pivots[pidx].ensure_ext_synced();
        let ext = if is_row {
            &mut self.wb.pivots[pidx].options.row_ext[fi]
        } else {
            &mut self.wb.pivots[pidx].options.col_ext[fi]
        };
        ext.hidden_items = next;
        let label = if keep_only { "仅保留所选透视项" } else { "隐藏所选透视项" };
        self.recompute_pivot_by_id(pid, label, true);
    }

    pub(crate) fn pivot_clear_active_field_filter(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        if let PivotCellContext::PageFilter { filter_idx } =
            self.pivot_cell_context_at(pidx, self.sel.0, self.sel.1)
        {
            if self.wb.pivots[pidx]
                .spec
                .filters
                .get(filter_idx)
                .is_none_or(|f| f.keep.is_empty())
            {
                return;
            }
            self.capture_pivot_undo_before();
            let pid = self.wb.pivots[pidx].id;
            self.wb.pivots[pidx].spec.filters[filter_idx].keep.clear();
            self.recompute_pivot_by_id(pid, "清除页筛选条件", true);
            return;
        }
        let Some((pidx, is_row, fi)) = self.active_axis_field_target() else {
            return;
        };
        let cur_filtered = if is_row {
            self.wb.pivots[pidx]
                .options
                .row_ext
                .get(fi)
                .is_some_and(AxisFieldExt::is_filtered)
        } else {
            self.wb.pivots[pidx]
                .options
                .col_ext
                .get(fi)
                .is_some_and(AxisFieldExt::is_filtered)
        };
        if !cur_filtered {
            return;
        }
        self.capture_pivot_undo_before();
        let pid = self.wb.pivots[pidx].id;
        self.wb.pivots[pidx].ensure_ext_synced();
        let ext = if is_row {
            &mut self.wb.pivots[pidx].options.row_ext[fi]
        } else {
            &mut self.wb.pivots[pidx].options.col_ext[fi]
        };
        ext.hidden_items.clear();
        ext.top_n = None;
        ext.label_filter = None;
        ext.date_filter = None;
        ext.value_filter = None;
        self.recompute_pivot_by_id(pid, "清除字段筛选", true);
    }

    pub(crate) fn pivot_open_filter_popup_for_sel(&mut self, mode: u8) {
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        let pid = self.wb.pivots[pidx].id;
        let target = match self.pivot_cell_context_at(pidx, self.sel.0, self.sel.1) {
            PivotCellContext::PageFilter { filter_idx } => PivotFilterTarget::PageFilter(filter_idx),
            PivotCellContext::AxisLabel { is_row, field_idx, .. } => {
                if is_row {
                    PivotFilterTarget::RowField(field_idx)
                } else {
                    PivotFilterTarget::ColField(field_idx)
                }
            }
            PivotCellContext::Header {
                is_row: Some(is_row),
                field_idx: Some(field_idx),
                ..
            } => {
                if is_row {
                    PivotFilterTarget::RowField(field_idx)
                } else {
                    PivotFilterTarget::ColField(field_idx)
                }
            }
            _ => {
                if !self.wb.pivots[pidx].spec.rows.is_empty() {
                    PivotFilterTarget::RowField(0)
                } else if !self.wb.pivots[pidx].spec.cols.is_empty() {
                    PivotFilterTarget::ColField(0)
                } else {
                    return;
                }
            }
        };
        let pos = self
            .interaction.ctx_menu
            .as_ref()
            .map(|m| m.pos)
            .unwrap_or(egui::pos2(260.0, 220.0));
        self.open_pivot_grid_filter_mode(pid, target, pos, mode);
    }

    pub(crate) fn pivot_expand_or_collapse_at_sel(&mut self, collapse: bool, entire_field: bool) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        let pid = self.wb.pivots[pidx].id;
        let (is_row, field_idx, path) =
            match self.pivot_cell_context_at(pidx, self.sel.0, self.sel.1) {
                PivotCellContext::AxisLabel {
                    is_row,
                    field_idx,
                    path,
                    ..
                } => (is_row, field_idx, path),
                PivotCellContext::Header {
                    is_row: Some(is_row),
                    field_idx: Some(field_idx),
                    ..
                } if entire_field => (is_row, field_idx, Vec::new()),
                _ => return,
            };
        if entire_field {
            self.pivot_expand_or_collapse_field_by_id(pid, is_row, field_idx, collapse);
            return;
        }
        let axis_len = if is_row {
            self.wb.pivots[pidx].spec.rows.len()
        } else {
            self.wb.pivots[pidx].spec.cols.len()
        };
        if field_idx + 1 >= axis_len {
            self.status = crate::i18n::pick(
                "最内层字段没有可展开或折叠的下级项",
                "Innermost field has no child items to expand or collapse",
            )
            .into();
            return;
        }
        if !path.is_empty() {
            let currently_collapsed =
                axis_path_is_collapsed(&self.wb.pivots[pidx], is_row, field_idx, &path);
            if collapse == currently_collapsed {
                return;
            }
            let ext_len = if is_row {
                self.wb.pivots[pidx].options.row_ext.len()
            } else {
                self.wb.pivots[pidx].options.col_ext.len()
            };
            if path.len() == field_idx + 1 && ext_len > field_idx {
                self.toggle_pivot_collapse(pid, is_row, path);
                return;
            }
            self.capture_pivot_undo_before();
            self.wb.pivots[pidx].ensure_ext_synced();
            let model = &mut self.wb.pivots[pidx];
            let (exts, paths) = if is_row {
                (&mut model.options.row_ext, &mut model.options.collapsed_rows)
            } else {
                (&mut model.options.col_ext, &mut model.options.collapsed_cols)
            };
            if collapse {
                if !paths.iter().any(|saved| path_matches_saved(&path, saved)) {
                    paths.push(path);
                }
            } else {
                paths.retain(|saved| !path_matches_saved(&path, saved));
                if let Some(last) = path.last() {
                    exts[field_idx]
                        .collapsed_items
                        .retain(|saved| !member_matches(last, saved));
                }
            }
            self.recompute_pivot_by_id(pid, if collapse { "折叠项" } else { "展开项" }, true);
        }
    }

    pub(crate) fn pivot_expand_to_level_at_sel(&mut self, is_row: bool, target_depth: usize) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        let pid = self.wb.pivots[pidx].id;
        self.pivot_expand_to_level_by_id(pid, is_row, target_depth);
    }

    /// 手动移动行/列字段中的单个项目（-2 移至开头, -1 上移, 1 下移, 2 移至末尾）
    pub(crate) fn pivot_move_selected_item(&mut self, dir: i8) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        let PivotCellContext::AxisLabel {
            is_row,
            field_idx,
            item_key: Some(item_key),
            ..
        } = self.pivot_cell_context_at(pidx, self.sel.0, self.sel.1)
        else {
            self.status = "请先选中一个透视表行或列项目".into();
            return;
        };
        self.pivot_move_item(pidx, is_row, field_idx, &item_key, dir);
    }

    pub(crate) fn pivot_move_item(
        &mut self,
        pidx: usize,
        is_row: bool,
        field_idx: usize,
        item_key: &str,
        dir: i8,
    ) {
        if self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        let model = &self.wb.pivots[pidx];
        let pid = model.id;
        let mut order = visible_axis_keys(model, is_row, field_idx);
        let Some(pos) = order.iter().position(|k| k == item_key) else {
            return;
        };
        let new_pos = match dir {
            -2 => 0,
            -1 => pos.saturating_sub(1),
            1 => (pos + 1).min(order.len().saturating_sub(1)),
            2 => order.len().saturating_sub(1),
            _ => pos,
        };
        if new_pos == pos {
            return;
        }
        let snapshot = Self::clone_pivot_light(model);
        let (fields, extensions) = if is_row {
            (&snapshot.spec.rows, &snapshot.options.row_ext)
        } else {
            (&snapshot.spec.cols, &snapshot.options.col_ext)
        };
        let Some(field) = fields.get(field_idx) else { return };
        let distinct = self.distinct_items_for_col_arc(&snapshot, field.col, &field.group);
        let ext = extensions.get(field_idx).cloned().unwrap_or_default();
        let mut full = manual_axis_order(&ext, &order, &distinct, snapshot.options.use_custom_lists);
        let moved = order.remove(pos);
        order.insert(new_pos, moved);
        // Reorder only the visible slots. Filtered or collapsed members retain
        // their exact ranks when their labels reappear.
        let visible: HashSet<&str> = order.iter().map(String::as_str).collect();
        let mut replacements = order.iter();
        for key in &mut full {
            if visible.contains(key.as_str()) {
                key.clone_from(replacements.next().unwrap());
            }
        }
        if replacements.next().is_some() {
            self.status = "透视表项目已更改，请刷新后再排序".into();
            return;
        }
        self.capture_pivot_undo_before();
        self.wb.pivots[pidx].ensure_ext_synced();
        let ext = if is_row {
            &mut self.wb.pivots[pidx].options.row_ext[field_idx]
        } else {
            &mut self.wb.pivots[pidx].options.col_ext[field_idx]
        };
        ext.sort = FieldSortMode::Manual;
        ext.manual_order = full;
        self.recompute_pivot_by_id(pid, "手动排序透视项", true);
    }

    pub(crate) fn pivot_open_field_settings_at_sel(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.active_pivot_index() else {
            return;
        };
        let model = self.wb.pivots[pidx].clone();
        let pid = model.id;
        match self.pivot_cell_context_at(pidx, self.sel.0, self.sel.1) {
            PivotCellContext::ValueCell { val_idx }
            | PivotCellContext::Header {
                val_idx: Some(val_idx),
                ..
            }
            | PivotCellContext::GrandTotal {
                val_idx: Some(val_idx),
                ..
            } => {
                if let Some(vf) = model.spec.values.get(val_idx) {
                    let fmt = model
                        .options
                        .val_ext
                        .get(val_idx)
                        .and_then(|e| e.num_format.clone())
                        .unwrap_or_default();
                    self.pivot_ui.field_settings = Some(FieldSettingsPopup::Value {
                        pivot_id: pid,
                        val_idx,
                        name_draft: vf.label.clone().unwrap_or_default(),
                        fmt_draft: fmt,
                        field: vf.clone(),
                        extra: model
                            .options
                            .val_ext
                            .get(val_idx)
                            .cloned()
                            .unwrap_or_default(),
                    });
                } else {
                    self.open_pivot_options_dialog(pid);
                }
            }
            PivotCellContext::AxisLabel { is_row, field_idx, .. }
            | PivotCellContext::Header {
                is_row: Some(is_row),
                field_idx: Some(field_idx),
                ..
            } => {
                let field = if is_row {
                    model.spec.rows.get(field_idx).cloned()
                } else {
                    model.spec.cols.get(field_idx).cloned()
                };
                let ext = if is_row {
                    model.options.row_ext.get(field_idx).cloned()
                } else {
                    model.options.col_ext.get(field_idx).cloned()
                }
                .unwrap_or_default();
                let Some(field) = field else { return };
                let items = self.distinct_items_for_col(&model, field.col, &field.group);
                let step = match field.group {
                    GroupBy::Bucket(w) => format!("{w}"),
                    GroupBy::BoundedBucket { step, .. } => format!("{step}"),
                    _ => "100".into(),
                };
                let tn = ext
                    .top_n
                    .map(|t| t.threshold.to_string())
                    .unwrap_or_else(|| "10".into());
                let fkind = self
                    .source_sheet_index_of(&model)
                    .map(|si| {
                        sheetcore::formula::with_date_system(self.wb.date_system, || {
                            profile_source_fields(
                                &self.wb.sheets[si],
                                &self.wb.styles,
                                model.spec.source,
                            )
                        })
                        .into_iter()
                        .find(|p| p.col == field.col)
                        .map(|p| p.kind)
                        .unwrap_or(FieldKind::Text)
                    })
                    .unwrap_or(FieldKind::Text);
                let selected = super::grid_filter::selected_member_keys(&items, &ext.hidden_items, false);
                self.pivot_ui.field_settings = Some(FieldSettingsPopup::Axis {
                    pivot_id: pid,
                    is_row,
                    field_idx,
                    field,
                    ext,
                    field_kind: fkind,
                    bucket_step: step,
                    top_n_count: tn,
                    search: String::new(),
                    selected,
                    distinct_items: items,
                    scope: Default::default(),
                });
            }
            PivotCellContext::PageFilter { filter_idx } => {
                if let Some(ff) = model.spec.filters.get(filter_idx) {
                    let items = self.distinct_items_for_col(&model, ff.col, &GroupBy::None);
                    let selected = super::grid_filter::selected_member_keys(&items, &ff.keep, true);
                    self.pivot_ui.field_settings = Some(FieldSettingsPopup::Filter {
                        pivot_id: pid,
                        filter_idx,
                        selected,
                        search: String::new(),
                        distinct_items: items,
                        scope: Default::default(),
                    });
                }
            }
            _ => {
                self.open_pivot_options_dialog(pid);
            }
        }
    }

    // =========================================================================
    // 其他排序选项对话框（WPS 对齐 + 对话框内可视化拖拽手动排序）
    // =========================================================================

    pub(crate) fn pivot_open_more_sort_dialog(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let Some((pidx, is_row, field_idx)) = self.active_axis_field_target() else {
            self.status = crate::i18n::pick(
                "请先选中透视表中的一个行或列字段",
                "Select a Row or Column field in the PivotTable first",
            )
            .into();
            return;
        };
        let pid = self.wb.pivots[pidx].id;
        self.pivot_open_more_sort_dialog_for_target(pid, is_row, field_idx);
    }

    pub(crate) fn pivot_open_more_sort_dialog_for_target(
        &mut self,
        pivot_id: u64,
        is_row: bool,
        field_idx: usize,
    ) {
        if self.edit_blocked() {
            return;
        }
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pivot_id) else {
            return;
        };
        let model_snap = Self::clone_pivot_light(&self.wb.pivots[pidx]);
        let axis_field = if is_row {
            model_snap.spec.rows.get(field_idx).cloned()
        } else {
            model_snap.spec.cols.get(field_idx).cloned()
        };
        let Some(axis_field) = axis_field else {
            return;
        };
        let ext = if is_row {
            model_snap.options.row_ext.get(field_idx).cloned()
        } else {
            model_snap.options.col_ext.get(field_idx).cloned()
        }
        .unwrap_or_default();
        let sort = ext.sort;
        let (direction, asc_by_value, desc_by_value) = match sort {
            FieldSortMode::Manual => (0, None, None),
            FieldSortMode::PinyinAsc => (1, None, None),
            FieldSortMode::PinyinDesc => (2, None, None),
            FieldSortMode::ValueAsc(vi) => (1, Some(vi), Some(vi)),
            FieldSortMode::ValueDesc(vi) => (2, Some(vi), Some(vi)),
            FieldSortMode::Source => (3, None, None),
        };
        let value_captions = self
            .source_sheet_index_of(&model_snap)
            .map(|si| model_snap.all_value_captions(&self.wb.sheets[si]))
            .unwrap_or_default();

        // 收集当前字段的全部不重复项，按：已有 manual_order（若当前为手动）或当前透视表视觉展示顺序优先排列
        let distinct = self.distinct_items_for_col(&model_snap, axis_field.col, &axis_field.group);
        let label_by_key: std::collections::HashMap<String, String> = distinct
            .iter()
            .map(|it| {
                let disp = ext
                    .item_captions
                    .get(&it.key)
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| it.label.clone());
                (it.key.clone(), disp)
            })
            .collect();

        let visible = visible_axis_keys(&self.wb.pivots[pidx], is_row, field_idx);
        let ordered_keys = manual_axis_order(&ext, &visible, &distinct, model_snap.options.use_custom_lists);
        let manual_items: Vec<(String, String)> = ordered_keys
            .into_iter()
            .map(|k| {
                let lbl = label_by_key.get(&k).cloned().unwrap_or_else(|| {
                    format_pivot_item_default_caption(self.wb.date_system, &axis_field.group, &k)
                });
                (k, lbl)
            })
            .collect();

        let field_name = self.pivot_axis_field_display_name(&model_snap, is_row, field_idx);
        let use_custom_lists = model_snap.options.use_custom_lists;
        self.pivot_ui.more_sort = Some(PivotMoreSortDialog {
            pivot_id: model_snap.id,
            is_row,
            field_idx,
            field_name,
            direction,
            asc_by_value,
            desc_by_value,
            value_captions,
            manual_items,
            selected_manual_idx: None,
            drag_from_idx: None,
            manual_search: String::new(),
            use_custom_lists,
            base: Arc::new(model_snap),
            manual_items_rev: 0,
            filtered_query: String::new(),
            filtered_rev: u64::MAX,
            filtered_len: 0,
            filtered_indices: Vec::new(),
        });
    }

    pub(crate) fn draw_pivot_more_sort_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.pivot_ui.more_sort.take() else {
            return;
        };
        let en = crate::i18n::is_en();
        let pal = crate::theme::palette();
        let mut open = true;
        let mut apply = false;
        let mut cancel = false;
        let win_title = if en {
            format!("Sort ({})", dlg.field_name)
        } else {
            format!("排序（{}）", dlg.field_name)
        };
        let win_w = if en { 420.0_f32 } else { 376.0_f32 };
        let combo_w = win_w - 50.0;
        let draw_sort_key_combo =
            |ui: &mut egui::Ui,
             id_salt: &str,
             enabled: bool,
             field_name: &str,
             value_captions: &[String],
             selected: &mut Option<usize>| {
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    ui.add_enabled_ui(enabled, |ui| {
                        let cur_label = match *selected {
                            None => field_name.to_owned(),
                            Some(vi) => value_captions
                                .get(vi)
                                .cloned()
                                .unwrap_or_else(|| {
                                    if en {
                                        format!("Value Field {}", vi + 1)
                                    } else {
                                        format!("值字段 {}", vi + 1)
                                    }
                                }),
                        };
                        let mut picked: Option<Option<usize>> = None;
                        ui_kit::combo_box_custom(
                            ui,
                            id_salt,
                            &cur_label,
                            combo_w,
                            |ui, close| {
                                if ui_kit::combo_option_row(
                                    ui,
                                    field_name,
                                    selected.is_none(),
                                    combo_w - 12.0,
                                )
                                .clicked()
                                {
                                    picked = Some(None);
                                    *close = true;
                                }
                                for (vi, cap) in value_captions.iter().enumerate() {
                                    if ui_kit::combo_option_row(
                                        ui,
                                        cap,
                                        *selected == Some(vi),
                                        combo_w - 12.0,
                                    )
                                    .clicked()
                                    {
                                        picked = Some(Some(vi));
                                        *close = true;
                                    }
                                }
                            },
                        );
                        if let Some(p) = picked {
                            *selected = p;
                        }
                    });
                });
            };

        ui_kit::window(ctx, win_title, win_w)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::dialog_section_title(
                        ui,
                        crate::i18n::pick("排序选项", "Sort Options"),
                    );
                    ui.add_space(6.0);

                    // 1. 手动排序（WPS 红框项 + 内置可视化拖拽重排面板）
                    ui.radio_value(
                        &mut dlg.direction,
                        0,
                        crate::i18n::pick(
                            "手动(可以拖动项目以重新编排)(M)",
                            "Manual (you can drag items to rearrange them)",
                        ),
                    );
                    if dlg.direction == 0 && !dlg.manual_items.is_empty() {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.add_space(22.0);
                            ui.vertical(|ui| {
                                let panel_w = (combo_w - 16.0).max(260.0);
                                ui.set_width(panel_w);
                                // 顶部操作工具栏：移至顶部/上移/下移/移至底部 + 倒序 + A→Z 重置
                                let sel = dlg
                                    .selected_manual_idx
                                    .filter(|&i| i < dlg.manual_items.len());
                                let total_n = dlg.manual_items.len();
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    if ui
                                        .add_enabled_ui(sel.is_some_and(|i| i > 0), |ui| {
                                            ui_kit::compact_button(
                                                ui,
                                                crate::i18n::pick("置顶", "Top"),
                                            )
                                            .clicked()
                                        })
                                        .inner
                                        && let Some(i) = sel
                                    {
                                        let it = dlg.manual_items.remove(i);
                                        dlg.manual_items.insert(0, it);
                                        dlg.selected_manual_idx = Some(0);
                                        dlg.mark_manual_items_dirty();
                                    }
                                    if ui
                                        .add_enabled_ui(sel.is_some_and(|i| i > 0), |ui| {
                                            ui_kit::compact_button(
                                                ui,
                                                crate::i18n::pick("上移", "Up"),
                                            )
                                            .clicked()
                                        })
                                        .inner
                                        && let Some(i) = sel
                                    {
                                        dlg.manual_items.swap(i, i - 1);
                                        dlg.selected_manual_idx = Some(i - 1);
                                        dlg.mark_manual_items_dirty();
                                    }
                                    if ui
                                        .add_enabled_ui(sel.is_some_and(|i| i + 1 < total_n), |ui| {
                                            ui_kit::compact_button(
                                                ui,
                                                crate::i18n::pick("下移", "Down"),
                                            )
                                            .clicked()
                                        })
                                        .inner
                                        && let Some(i) = sel
                                    {
                                        dlg.manual_items.swap(i, i + 1);
                                        dlg.selected_manual_idx = Some(i + 1);
                                        dlg.mark_manual_items_dirty();
                                    }
                                    if ui
                                        .add_enabled_ui(sel.is_some_and(|i| i + 1 < total_n), |ui| {
                                            ui_kit::compact_button(
                                                ui,
                                                crate::i18n::pick("置底", "End"),
                                            )
                                            .clicked()
                                        })
                                        .inner
                                        && let Some(i) = sel
                                    {
                                        let it = dlg.manual_items.remove(i);
                                        dlg.manual_items.push(it);
                                        dlg.selected_manual_idx = Some(dlg.manual_items.len() - 1);
                                        dlg.mark_manual_items_dirty();
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui_kit::compact_button(
                                                ui,
                                                crate::i18n::pick("A→Z", "A→Z"),
                                            )
                                            .on_hover_text(crate::i18n::pick(
                                                "按 A→Z 重置列表顺序",
                                                "Reset list order A to Z",
                                            ))
                                            .clicked()
                                            {
                                                dlg.sort_manual_items_az();
                                            }
                                            if ui_kit::compact_button(
                                                ui,
                                                crate::i18n::pick("倒序", "Rev"),
                                            )
                                            .on_hover_text(crate::i18n::pick(
                                                "反转当前排列顺序",
                                                "Reverse current order",
                                            ))
                                            .clicked()
                                            {
                                                dlg.manual_items.reverse();
                                                if let Some(i) = sel {
                                                    dlg.selected_manual_idx =
                                                        Some(total_n.saturating_sub(1 + i));
                                                }
                                                dlg.mark_manual_items_dirty();
                                            }
                                        },
                                    );
                                });
                                if total_n > 10 {
                                    ui.add_space(3.0);
                                    let _ = ui_kit::singleline_input(
                                        ui,
                                        &mut dlg.manual_search,
                                        panel_w,
                                        crate::i18n::pick("定位项目…", "Find item…"),
                                    );
                                }
                                ui.add_space(3.0);
                                let searching = dlg.ensure_filtered_indices();
                                let visible_count = if searching {
                                    dlg.filtered_indices.len()
                                } else {
                                    dlg.manual_items.len()
                                };
                                let ptr = ui.ctx().input(|i| {
                                    i.pointer.interact_pos().or_else(|| i.pointer.hover_pos())
                                });
                                let released = ui.ctx().input(|i| {
                                    i.pointer.primary_released() || !i.pointer.primary_down()
                                });
                                let mut swap_req: Option<(usize, usize)> = None;
                                let mut drop_target: Option<usize> = None;

                                ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                                    let inner_w = (panel_w - 10.0).max(140.0);
                                    ui.set_min_width(inner_w);
                                    ui.set_max_width(inner_w);
                                    ui.spacing_mut().item_spacing.y = 1.0;
                                    let base_widgets = ui.visuals().widgets.clone();
                                    ui_kit::style_list_scrollbar(ui);
                                    egui::ScrollArea::vertical()
                                        .id_salt("pivot_more_sort_manual_list")
                                        .max_height(180.0)
                                        .min_scrolled_height(96.0)
                                        .auto_shrink([false, false])
                                        .scroll_bar_visibility(
                                            egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                                        )
                                        .show_rows(ui, 22.0, visible_count, |ui, row_range| {
                                            ui.visuals_mut().widgets = base_widgets;
                                            ui.set_min_width(inner_w);
                                            for vis_i in row_range {
                                                let idx = if searching {
                                                    dlg.filtered_indices[vis_i]
                                                } else {
                                                    vis_i
                                                };
                                                let lbl = &dlg.manual_items[idx].1;
                                                let is_sel = dlg.selected_manual_idx == Some(idx);
                                                let is_dragging_me = dlg.drag_from_idx == Some(idx);
                                                let (rect, resp) = ui.allocate_exact_size(
                                                    egui::vec2(ui.available_width(), 22.0),
                                                    egui::Sense::click_and_drag(),
                                                );
                                                if resp.drag_started() {
                                                    dlg.drag_from_idx = Some(idx);
                                                    dlg.selected_manual_idx = Some(idx);
                                                }
                                                if resp.clicked() {
                                                    dlg.selected_manual_idx = Some(idx);
                                                }
                                                if let Some(p) = ptr
                                                    && dlg.drag_from_idx.is_some()
                                                    && rect.contains(p)
                                                {
                                                    drop_target = Some(idx);
                                                }
                                                let bg = if is_dragging_me {
                                                    pal.accent.gamma_multiply(0.18)
                                                } else if is_sel {
                                                    pal.accent_tint
                                                } else if resp.hovered() {
                                                    pal.hover
                                                } else {
                                                    egui::Color32::TRANSPARENT
                                                };
                                                if bg != egui::Color32::TRANSPARENT {
                                                    ui.painter().rect_filled(rect, 3.0, bg);
                                                }
                                                if resp.hovered() {
                                                    ui.ctx().set_cursor_icon(
                                                        if dlg.drag_from_idx.is_some() {
                                                            egui::CursorIcon::Grabbing
                                                        } else {
                                                            egui::CursorIcon::Grab
                                                        },
                                                    );
                                                }
                                                // 拖拽手柄 ⋮⋮ + 序号 + 项名称
                                                ui.painter().text(
                                                    egui::pos2(rect.left() + 8.0, rect.center().y),
                                                    egui::Align2::CENTER_CENTER,
                                                    "⋮⋮",
                                                    egui::FontId::proportional(11.0),
                                                    pal.text_muted,
                                                );
                                                ui.painter().text(
                                                    egui::pos2(rect.left() + 26.0, rect.center().y),
                                                    egui::Align2::RIGHT_CENTER,
                                                    format!("{}.", idx + 1),
                                                    egui::FontId::proportional(11.0),
                                                    pal.text_weak,
                                                );
                                                let wt: egui::WidgetText = egui::RichText::new(lbl)
                                                    .size(12.0)
                                                    .color(if is_sel { pal.accent } else { pal.text })
                                                    .into();
                                                let galley = wt.into_galley(
                                                    ui,
                                                    Some(egui::TextWrapMode::Truncate),
                                                    (rect.width() - 42.0).max(40.0),
                                                    egui::TextStyle::Body,
                                                );
                                                ui.painter().galley(
                                                    egui::pos2(
                                                        rect.left() + 32.0,
                                                        rect.center().y - galley.size().y * 0.5,
                                                    ),
                                                    galley,
                                                    if is_sel { pal.accent } else { pal.text },
                                                );
                                                // 拖放插入预览线
                                                if let Some(from) = dlg.drag_from_idx
                                                    && drop_target == Some(idx)
                                                    && from != idx
                                                {
                                                    let line_y = if idx < from {
                                                        rect.top()
                                                    } else {
                                                        rect.bottom()
                                                    };
                                                    ui.painter().line_segment(
                                                        [
                                                            egui::pos2(rect.left() + 4.0, line_y),
                                                            egui::pos2(rect.right() - 4.0, line_y),
                                                        ],
                                                        egui::Stroke::new(2.0_f32, pal.accent),
                                                    );
                                                }
                                            }
                                        });
                                });
                                if let Some(from) = dlg.drag_from_idx {
                                    if released {
                                        if let Some(to) = drop_target
                                            && from != to
                                        {
                                            swap_req = Some((from, to));
                                        }
                                        dlg.drag_from_idx = None;
                                    }
                                }
                                if let Some((from, to)) = swap_req {
                                    let moved = dlg.manual_items.remove(from);
                                    let dest = to.min(dlg.manual_items.len());
                                    dlg.manual_items.insert(dest, moved);
                                    dlg.selected_manual_idx = Some(dest);
                                    dlg.mark_manual_items_dirty();
                                }
                            });
                        });
                    }

                    ui.add_space(6.0);
                    // 2. 升序排序(A 到 Z)依据 + 专属下拉框（严格对齐 WPS 截图 2）
                    ui.radio_value(
                        &mut dlg.direction,
                        1,
                        crate::i18n::pick("升序排序(A 到 Z)依据(A)", "Ascending (A to Z) by:"),
                    );
                    draw_sort_key_combo(
                        ui,
                        "pivot_more_sort_asc_key",
                        dlg.direction == 1,
                        &dlg.field_name,
                        &dlg.value_captions,
                        &mut dlg.asc_by_value,
                    );

                    ui.add_space(6.0);
                    // 3. 降序排序(Z 到 A)依据 + 专属下拉框（严格对齐 WPS 截图 2）
                    ui.radio_value(
                        &mut dlg.direction,
                        2,
                        crate::i18n::pick("降序排序(Z 到 A)依据(D)", "Descending (Z to A) by:"),
                    );
                    draw_sort_key_combo(
                        ui,
                        "pivot_more_sort_desc_key",
                        dlg.direction == 2,
                        &dlg.field_name,
                        &dlg.value_captions,
                        &mut dlg.desc_by_value,
                    );

                    ui.add_space(6.0);
                    // 4. 数据源原始顺序
                    ui.radio_value(
                        &mut dlg.direction,
                        3,
                        crate::i18n::pick("按数据源原始顺序", "Data Source Order"),
                    );
                });

                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.checkbox(
                        &mut dlg.use_custom_lists,
                        crate::i18n::pick(
                            "排序时使用自定义序列（月份 / 季度 / 星期 / 年月周次）",
                            "Use Custom Lists when sorting (months/quarters/weekdays/year-month)",
                        ),
                    );
                });

                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    crate::i18n::pick("确定", "OK"),
                    true,
                    crate::i18n::pick("取消", "Cancel"),
                );
                apply = ok_clicked;
                cancel = cancel_clicked;
            });
        if !ctx.memory(|m| m.any_popup_open())
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            cancel = true;
        }
        if cancel || !open {
            self.pivot_ui.more_sort = None;
            return;
        }
        if apply {
            self.pivot_ui.more_sort = None;
            self.apply_pivot_more_sort(dlg);
            return;
        }
        self.pivot_ui.more_sort = Some(dlg);
    }

    pub(super) fn apply_pivot_more_sort(&mut self, dlg: PivotMoreSortDialog) {
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == dlg.pivot_id) else {
            return;
        };
        let live = &self.wb.pivots[pidx];
        let base = &dlg.base;
        // An index alone may now identify a different field or measure after a remote edit.
        if base.spec != live.spec || base.options != live.options
            || base.source_sheet != live.source_sheet || base.source_sheet_id != live.source_sheet_id
            || base.source_name != live.source_name || base.target_sheet != live.target_sheet
            || base.anchor != live.anchor || live.target_sheet != self.sheet_idx
        {
            self.status = crate::i18n::pick(
                "透视表字段已更改，请重新打开排序选项",
                "PivotTable fields changed. Please reopen the sort options.",
            ).into();
            return;
        }
        let mode = match dlg.direction {
            0 => FieldSortMode::Manual,
            1 => dlg.asc_by_value.map_or(FieldSortMode::PinyinAsc, FieldSortMode::ValueAsc),
            2 => dlg.desc_by_value.map_or(FieldSortMode::PinyinDesc, FieldSortMode::ValueDesc),
            _ => FieldSortMode::Source,
        };
        let original = if dlg.is_row {
            base.options.row_ext.get(dlg.field_idx)
        } else {
            base.options.col_ext.get(dlg.field_idx)
        };
        let manual_order = (mode == FieldSortMode::Manual)
            .then(|| dlg.manual_items.into_iter().map(|(k, _)| k).collect::<Vec<_>>());
        let changed = mode != original.map(|e| e.sort).unwrap_or_default()
            || manual_order.as_deref().is_some_and(|keys| {
                keys != original.map_or(&[][..], |e| e.manual_order.as_slice())
            })
            || dlg.use_custom_lists != base.options.use_custom_lists;
        if !changed || self.pivot_fields_edit_blocked(pidx) {
            return;
        }
        self.capture_pivot_undo_before();
        let model = &mut self.wb.pivots[pidx];
        model.ensure_ext_synced();
        model.options.use_custom_lists = dlg.use_custom_lists;
        let ext = if dlg.is_row {
            &mut model.options.row_ext[dlg.field_idx]
        } else {
            &mut model.options.col_ext[dlg.field_idx]
        };
        ext.sort = mode;
        if let Some(keys) = manual_order {
            ext.manual_order = keys;
        }
        self.recompute_pivot_by_id(
            dlg.pivot_id,
            crate::i18n::pick("应用透视排序选项", "Apply PivotTable Sort Options"),
            true,
        );
    }

    // =========================================================================
    // 分组对话框与组合/取消组合（日期/时间/天步长、数值区间、手动组合）
    // =========================================================================

    pub(crate) fn pivot_group_selection(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let Some((pidx, is_row, fi)) = self.active_axis_field_target() else {
            self.status = "请先选中透视表中的行或列项目".into();
            return;
        };
        let picked = self.selected_axis_item_keys(pidx, is_row, fi);
        if picked.len() >= 2 {
            if self.pivot_fields_edit_blocked(pidx) {
                return;
            }
            // 选中 >= 2 个同字段项 -> 直接手动创建分组（数据分组1、数据分组2…）
            let model = &self.wb.pivots[pidx];
            let pid = model.id;
            let field = if is_row {
                &model.spec.rows[fi]
            } else {
                &model.spec.cols[fi]
            };
            let was_none = matches!(field.group, GroupBy::None);
            let was_manual = matches!(field.group, GroupBy::Manual(_));
            let mut map = match &field.group {
                GroupBy::Manual(existing) => (**existing).clone(),
                _ => BTreeMap::new(),
            };
            let Some(si) = self.source_sheet_index_of(model) else { return };
            let src = &self.wb.sheets[si];
            let mut existing_groups: HashSet<String> = map.values().cloned().collect();
            let ext = if is_row { model.options.row_ext.get(fi) } else { model.options.col_ext.get(fi) };
            if let Some(ext) = ext {
                existing_groups.extend(ext.item_captions.values().cloned());
            }
            // Reserve hidden and unselected names too. Turning an interval axis
            // into a manual axis requires raw keys for every interval, including
            // the intervals the user did not select.
            let (r1, _, r2, _) = model.spec.source;
            sheetcore::formula::with_date_system(self.wb.date_system, || {
                use sheetcore::pivot_engine::source_member_key;
                for row in r1.saturating_add(1)..=r2 {
                    let raw = source_member_key(src, &self.wb.styles, row, field.col, &GroupBy::None);
                    existing_groups.insert(member_caption(&raw).into_owned());
                    if !was_none && !was_manual && !map.contains_key(&raw) {
                        let old = source_member_key(src, &self.wb.styles, row, field.col, &field.group);
                        let label = member_caption(&old).into_owned();
                        existing_groups.insert(label.clone());
                        map.insert(raw, label);
                    }
                }
            });
            let mut g_idx = 1usize;
            let group_name = loop {
                let cand = format!("数据分组{g_idx}");
                if !existing_groups.contains(&cand) {
                    break cand;
                }
                g_idx += 1;
            };
            let picked_set: HashSet<String> = picked.iter().cloned().collect();
            let mut merged = HashSet::new();
            for group in map.values_mut() {
                if picked_set.contains(group) {
                    merged.insert(group.clone());
                    group.clone_from(&group_name);
                }
            }
            for key in &picked {
                if !merged.contains(key) {
                    map.insert(key.clone(), group_name.clone());
                }
            }
            self.capture_pivot_undo_before();
            self.wb.pivots[pidx].ensure_ext_synced();
            let model = &mut self.wb.pivots[pidx];
            let (target_field, ext, collapsed_paths) = if is_row {
                (
                    &mut model.spec.rows[fi],
                    &mut model.options.row_ext[fi],
                    &mut model.options.collapsed_rows,
                )
            } else {
                (
                    &mut model.spec.cols[fi],
                    &mut model.options.col_ext[fi],
                    &mut model.options.collapsed_cols,
                )
            };
            target_field.group = GroupBy::Manual(Arc::new(map));
            if was_none {
                // Under `GroupBy::Manual`, ungrouped items lose their `\u{e000}pt:` type tags.
                // Migrate hidden_items / manual_order / collapsed state so previously hidden
                // numeric/date/bool/blank items stay hidden and never silently reappear.
                let migrated_hidden: Vec<String> = ext
                    .hidden_items
                    .iter()
                    .filter(|k| !picked_set.contains(k.as_str()))
                    .map(|k| ungrouped_manual_key(k))
                    .collect();
                ext.hidden_items = dedup_preserve_order(migrated_hidden);

                let migrated_order: Vec<String> = ext
                    .manual_order
                    .iter()
                    .map(|k| {
                        if picked_set.contains(k.as_str()) {
                            group_name.clone()
                        } else {
                            ungrouped_manual_key(k)
                        }
                    })
                    .collect();
                ext.manual_order = dedup_preserve_order(migrated_order);

                let migrated_collapsed: Vec<String> = ext
                    .collapsed_items
                    .iter()
                    .filter(|k| !picked_set.contains(k.as_str()))
                    .map(|k| ungrouped_manual_key(k))
                    .collect();
                ext.collapsed_items = dedup_preserve_order(migrated_collapsed);

                let old_caps = std::mem::take(&mut ext.item_captions);
                for (k, v) in old_caps {
                    if !picked_set.contains(&k) {
                        ext.item_captions
                            .entry(ungrouped_manual_key(&k))
                            .or_insert(v);
                    }
                }

                let mut migrated_paths = Vec::with_capacity(collapsed_paths.len());
                for mut p in collapsed_paths.drain(..) {
                    if let Some(seg) = p.get_mut(fi) {
                        if picked_set.contains(seg.as_str()) {
                            continue;
                        }
                        *seg = ungrouped_manual_key(seg);
                    }
                    migrated_paths.push(p);
                }
                *collapsed_paths = dedup_preserve_order(migrated_paths);
            } else {
                let migrated_order: Vec<String> = ext
                    .manual_order
                    .iter()
                    .map(|k| {
                        if picked_set.contains(k.as_str()) {
                            group_name.clone()
                        } else {
                            k.clone()
                        }
                    })
                    .collect();
                ext.manual_order = dedup_preserve_order(migrated_order);
                ext.collapsed_items
                    .retain(|k| !picked_set.contains(k.as_str()));
                collapsed_paths.retain(|p| {
                    p.get(fi)
                        .is_none_or(|seg| !picked_set.contains(seg.as_str()))
                });
                ext.hidden_items.retain(|key| !picked_set.contains(key));
                ext.item_captions.retain(|key, _| !picked_set.contains(key));
            }
            self.recompute_pivot_by_id(pid, &format!("创建手动分组「{group_name}」"), true);
            return;
        }
        // 单选时：如果是日期或数值字段，自动打开对应的日期/数值分组对话框（对齐 WPS）
        self.pivot_open_group_dialog();
    }

    pub(crate) fn pivot_open_group_dialog(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let Some((pidx, is_row, fi)) = self.active_axis_field_target() else {
            self.status = crate::i18n::pick(
                "请先选中透视表中的行或列字段",
                "Select a Row or Column field in the PivotTable first",
            )
            .into();
            return;
        };
        let model = &self.wb.pivots[pidx];
        let pid = model.id;
        let field = if is_row {
            model.spec.rows[fi].clone()
        } else {
            model.spec.cols[fi].clone()
        };
        let Some(src_si) = self.source_sheet_index_of(model) else {
            return;
        };
        let src_sh = &self.wb.sheets[src_si];
        let ds = self.wb.date_system;
        let profile = sheetcore::formula::with_date_system(ds, || {
            profile_source_fields(src_sh, &self.wb.styles, model.spec.source)
        })
        .into_iter()
        .find(|p| p.col == field.col);
        let kind = profile.as_ref().map(|p| p.kind).unwrap_or(FieldKind::Text);
        let axes = if is_row { &model.spec.rows } else { &model.spec.cols };

        match kind {
            FieldKind::Date => {
                // 使用 column_typed_slices 按页扫描源列日期最小/最大值，避免逐格 value_ref 查找
                let mut min_d: Option<f64> = None;
                let mut max_d: Option<f64> = None;
                let (r1, _, r2, _) = model.spec.source;
                let start = r1.saturating_add(1);
                let mut record_serial = |s: f64| {
                    min_d = Some(min_d.map_or(s, |a| a.min(s)));
                    max_d = Some(max_d.map_or(s, |a| a.max(s)));
                };
                if start <= r2 {
                    sheetcore::formula::with_date_system(ds, || {
                        for (_base_row, slice) in src_sh.column_typed_slices(start, r2, field.col) {
                            match slice {
                                sheetcore::store::ColSlice::Numbers {
                                    present,
                                    start: slice_start,
                                    values,
                                } => {
                                    if sheetcore::store::ColSlice::numbers_all_present(
                                        &present,
                                        slice_start,
                                        values.len(),
                                    ) {
                                        for &n in values {
                                            if is_valid_pivot_date_serial(ds, n) {
                                                record_serial(n);
                                            }
                                        }
                                    } else {
                                        for (off, &n) in values.iter().enumerate() {
                                            let r_off = slice_start + off;
                                            if (present[r_off / 64] & (1u64 << (r_off % 64))) != 0
                                                && is_valid_pivot_date_serial(ds, n)
                                            {
                                                record_serial(n);
                                            }
                                        }
                                    }
                                }
                                sheetcore::store::ColSlice::Values(vals) => {
                                    for v in vals {
                                        let serial = match v {
                                            Value::Empty => None,
                                            Value::Number(n)
                                                if is_valid_pivot_date_serial(ds, *n) =>
                                            {
                                                Some(*n)
                                            }
                                            other => sheetcore::pivot::parse_date_ymd(other)
                                                .and_then(|(y, m, d)| {
                                                    sheetcore::formula::date_to_serial_in(
                                                        ds, y, m, d,
                                                    )
                                                }),
                                        };
                                        if let Some(s) = serial {
                                            record_serial(s);
                                        }
                                    }
                                }
                                sheetcore::store::ColSlice::Mixed(cells) => {
                                    for c in cells {
                                        let serial = match &c.value {
                                            Value::Empty => None,
                                            Value::Number(n)
                                                if is_valid_pivot_date_serial(ds, *n) =>
                                            {
                                                Some(*n)
                                            }
                                            other => sheetcore::pivot::parse_date_ymd(other)
                                                .and_then(|(y, m, d)| {
                                                    sheetcore::formula::date_to_serial_in(
                                                        ds, y, m, d,
                                                    )
                                                }),
                                        };
                                        if let Some(s) = serial {
                                            record_serial(s);
                                        }
                                    }
                                }
                            }
                        }
                    });
                }
                let mut seconds = false;
                let mut minutes = false;
                let mut hours = false;
                let mut days = false;
                let mut months = false;
                let mut quarters = false;
                let mut years = false;
                let mut day_step = 7u32;
                let mut auto_start = true;
                let mut auto_end = true;
                for f in axes.iter().filter(|f| f.col == field.col) {
                    if let GroupBy::DateBounds { start, end, .. } = &f.group {
                        auto_start = start.is_none();
                        auto_end = end.is_none();
                        min_d = start.or(min_d);
                        max_d = end.or(max_d);
                    }
                    match *f.group.part() {
                        GroupBy::Seconds => seconds = true,
                        GroupBy::Minutes => minutes = true,
                        GroupBy::Hours => hours = true,
                        GroupBy::Day => days = true,
                        GroupBy::DayInterval { step_days, start, end, auto_start: a_s, auto_end: a_e } => {
                            days = true;
                            day_step = step_days.clamp(1, 365);
                            auto_start = a_s;
                            auto_end = a_e;
                            if !a_s { min_d = Some(start); }
                            if !a_e { max_d = Some(end); }
                        }
                        GroupBy::Month | GroupBy::MonthOfYear => months = true,
                        GroupBy::Quarter | GroupBy::QuarterOfYear => quarters = true,
                        GroupBy::Year => years = true,
                        _ => {}
                    }
                }
                if !(seconds || minutes || hours || days || months || quarters || years) {
                    years = true;
                    months = true;
                }
                self.pivot_ui.group_dialog = Some(PivotGroupDialog::Date {
                    pivot_id: pid,
                    is_row,
                    field_idx: fi,
                    col: field.col,
                    start_text: min_d.map(|s| format_date_ymd_input(s, self.wb.date_system)).unwrap_or_default(),
                    end_text: max_d.map(|s| format_date_ymd_input(s, self.wb.date_system)).unwrap_or_default(),
                    auto_start,
                    auto_end,
                    seconds,
                    minutes,
                    hours,
                    days,
                    months,
                    quarters,
                    years,
                    day_step,
                    error_msg: None,
                });
            }
            FieldKind::Numeric => {
                let (min_n, max_n) = (
                    profile.as_ref().and_then(|p| p.min_num).unwrap_or(0.0),
                    profile.as_ref().and_then(|p| p.max_num).unwrap_or(100.0),
                );
                let default_step = ((max_n - min_n) / 5.0).abs();
                let nice_step = if default_step >= 100.0 {
                    (default_step / 100.0).ceil() * 100.0
                } else if default_step >= 10.0 {
                    (default_step / 10.0).ceil() * 10.0
                } else if default_step > 0.0 {
                    default_step.ceil()
                } else {
                    10.0
                };
                let (start, end, step, auto_start, auto_end) = match field.group {
                    GroupBy::BoundedBucket {
                        start,
                        end,
                        step,
                        auto_start,
                        auto_end,
                    } => (start, end, step, auto_start, auto_end),
                    GroupBy::Bucket(step) => (min_n, max_n, step, true, true),
                    _ => (min_n, max_n, nice_step, true, true),
                };
                self.pivot_ui.group_dialog = Some(PivotGroupDialog::Numeric {
                    pivot_id: pid,
                    is_row,
                    field_idx: fi,
                    col: field.col,
                    start_text: format!("{start}"),
                    end_text: format!("{end}"),
                    step_text: format!("{step}"),
                    auto_start,
                    auto_end,
                    error_msg: None,
                });
            }
            FieldKind::Text => {
                self.status = crate::i18n::pick(
                    "文本字段请按住 Ctrl 或拖拽选中 2 个及以上项目后点击「组合选择」",
                    "For text fields, hold Ctrl or drag to select 2 or more items, then click \"Group Selection\"",
                )
                .into();
            }
        }
    }

    pub(crate) fn pivot_ungroup_active_field(&mut self) {
        if self.edit_blocked() {
            return;
        }
        let Some((pidx, is_row, fi)) = self.active_axis_field_target() else {
            return;
        };
        let pid = self.wb.pivots[pidx].id;
        let field = if is_row {
            self.wb.pivots[pidx].spec.rows[fi].clone()
        } else {
            self.wb.pivots[pidx].spec.cols[fi].clone()
        };
        if field.group == GroupBy::None {
            self.status = "当前字段未分组".into();
            return;
        }
        self.capture_pivot_undo_before();
        self.wb.pivots[pidx].ensure_ext_synced();
        if let GroupBy::Manual(existing) = &field.group {
            let selected = self.selected_axis_item_keys(pidx, is_row, fi);
            let mut map = (**existing).clone();
            let before_len = map.len();
            if !selected.is_empty() {
                map.retain(|_, g| !selected.iter().any(|s| s == g));
            }
            // 若选中的不是组名或已无剩余组，则整体取消手动分组
            let next_group = if map.is_empty() || map.len() == before_len {
                GroupBy::None
            } else {
                GroupBy::Manual(Arc::new(map))
            };
            let target = if is_row {
                &mut self.wb.pivots[pidx].spec.rows[fi]
            } else {
                &mut self.wb.pivots[pidx].spec.cols[fi]
            };
            target.group = next_group;
            self.recompute_pivot_by_id(pid, "取消手动分组", true);
            return;
        }
        // 日期/时间/数值分组：把同一源列的全部派生分组字段合并还原为单个原始字段
        let col = field.col;
        let model = &mut self.wb.pivots[pidx];
        let (axes, exts) = if is_row {
            (&mut model.spec.rows, &mut model.options.row_ext)
        } else {
            (&mut model.spec.cols, &mut model.options.col_ext)
        };
        let first_idx = axes.iter().position(|f| f.col == col).unwrap_or(fi);
        let mut keep_axes = Vec::with_capacity(axes.len());
        let mut keep_exts = Vec::with_capacity(exts.len());
        let mut inserted = false;
        for (i, (af, ext)) in axes.drain(..).zip(exts.drain(..)).enumerate() {
            if af.col == col {
                if !inserted && i >= first_idx {
                    keep_axes.push(AxisField::plain(col));
                    keep_exts.push(AxisFieldExt::default());
                    inserted = true;
                }
            } else {
                keep_axes.push(af);
                keep_exts.push(ext);
            }
        }
        *axes = keep_axes;
        *exts = keep_exts;
        if is_row {
            self.wb.pivots[pidx].options.collapsed_rows.clear();
        } else {
            self.wb.pivots[pidx].options.collapsed_cols.clear();
        }
        self.recompute_pivot_by_id(pid, "取消字段分组", true);
    }

    pub(crate) fn draw_pivot_group_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dlg) = self.pivot_ui.group_dialog.clone() else {
            return;
        };
        let en = crate::i18n::is_en();
        let mut open = true;
        let mut apply = false;
        let mut cancel = false;
        let title = match dlg {
            PivotGroupDialog::Date { .. } => {
                crate::i18n::pick("组合（日期 / 时间）", "Grouping (Date / Time)")
            }
            PivotGroupDialog::Numeric { .. } => {
                crate::i18n::pick("组合（数值区间）", "Grouping (Numeric)")
            }
        };
        let pal = crate::theme::palette();
        ui_kit::window(ctx, title, if en { 440.0_f32 } else { 360.0_f32 })
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                match &mut dlg {
                    PivotGroupDialog::Date {
                        start_text,
                        end_text,
                        auto_start,
                        auto_end,
                        seconds,
                        minutes,
                        hours,
                        days,
                        months,
                        quarters,
                        years,
                        day_step,
                        error_msg,
                        ..
                    } => {
                        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui_kit::dialog_section_title(
                                ui,
                                crate::i18n::pick("自动范围", "Auto Range"),
                            );
                            ui.add_space(4.0);
                            egui::Grid::new("pivot_grp_date_range")
                                .num_columns(2)
                                .spacing([8.0, 6.0])
                                .show(ui, |ui| {
                                    ui.checkbox(
                                        auto_start,
                                        crate::i18n::pick("起始于：", "Starting at:"),
                                    );
                                    ui.add_enabled_ui(!*auto_start, |ui| {
                                        let _ = ui_kit::singleline_edit(ui, start_text, |te| {
                                            te.desired_width(140.0)
                                        });
                                    });
                                    ui.end_row();
                                    ui.checkbox(
                                        auto_end,
                                        crate::i18n::pick("终止于：", "Ending at:"),
                                    );
                                    ui.add_enabled_ui(!*auto_end, |ui| {
                                        let _ = ui_kit::singleline_edit(ui, end_text, |te| {
                                            te.desired_width(140.0)
                                        });
                                    });
                                    ui.end_row();
                                });
                        });
                        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui_kit::dialog_section_title(
                                ui,
                                crate::i18n::pick(
                                    "步长（可多选构建多级分组）",
                                    "By (select one or more levels)",
                                ),
                            );
                            ui.add_space(4.0);
                            egui::Grid::new("pivot_grp_date_levels")
                                .num_columns(4)
                                .spacing([12.0, 4.0])
                                .show(ui, |ui| {
                                    ui.checkbox(years, crate::i18n::pick("年", "Years"));
                                    ui.checkbox(quarters, crate::i18n::pick("季度", "Quarters"));
                                    ui.checkbox(months, crate::i18n::pick("月", "Months"));
                                    ui.checkbox(days, crate::i18n::pick("日", "Days"));
                                    ui.end_row();
                                    ui.checkbox(hours, crate::i18n::pick("小时", "Hours"));
                                    ui.checkbox(minutes, crate::i18n::pick("分", "Minutes"));
                                    ui.checkbox(seconds, crate::i18n::pick("秒", "Seconds"));
                                    ui.end_row();
                                });
                            let only_days = *days
                                && !(*years
                                    || *quarters
                                    || *months
                                    || *hours
                                    || *minutes
                                    || *seconds);
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.add_enabled_ui(only_days, |ui| {
                                    ui.label(crate::i18n::pick("天数：", "Number of days:"));
                                    let mut step_f = f64::from((*day_step).clamp(1, 365));
                                    if ui_kit::spin(ui, &mut step_f, 1.0, 365.0, 1.0, 64.0) {
                                        *day_step = (step_f.round() as u32).clamp(1, 365);
                                    }
                                    ui.label(
                                        egui::RichText::new(crate::i18n::pick(
                                            "（仅勾选「日」时生效）",
                                            "(Available when only Days is selected)",
                                        ))
                                        .size(11.0)
                                        .color(pal.text_weak),
                                    );
                                });
                            });
                        });
                        if let Some(err) = error_msg.as_deref() {
                            egui::Frame::NONE
                                .fill(pal.err_bg)
                                .stroke(egui::Stroke::new(1.0_f32, pal.err_border()))
                                .corner_radius(6.0)
                                .inner_margin(egui::Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(
                                        egui::RichText::new(err)
                                            .size(ui_kit::T_SMALL)
                                            .color(pal.err_fg),
                                    );
                                });
                        }
                    }
                    PivotGroupDialog::Numeric {
                        start_text,
                        end_text,
                        step_text,
                        auto_start,
                        auto_end,
                        error_msg,
                        ..
                    } => {
                        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui_kit::dialog_section_title(
                                ui,
                                crate::i18n::pick("数值区间分组", "Numeric Range Grouping"),
                            );
                            ui.add_space(4.0);
                            egui::Grid::new("pivot_grp_num_grid")
                                .num_columns(2)
                                .spacing([8.0, 6.0])
                                .show(ui, |ui| {
                                    ui.checkbox(
                                        auto_start,
                                        crate::i18n::pick("起始于：", "Starting at:"),
                                    );
                                    ui.add_enabled_ui(!*auto_start, |ui| {
                                        let _ = ui_kit::singleline_edit(ui, start_text, |te| {
                                            te.desired_width(150.0)
                                        });
                                    });
                                    ui.end_row();
                                    ui.checkbox(
                                        auto_end,
                                        crate::i18n::pick("终止于：", "Ending at:"),
                                    );
                                    ui.add_enabled_ui(!*auto_end, |ui| {
                                        let _ = ui_kit::singleline_edit(ui, end_text, |te| {
                                            te.desired_width(150.0)
                                        });
                                    });
                                    ui.end_row();
                                    ui.label(crate::i18n::pick("步长：", "By:"));
                                    let _ = ui_kit::singleline_edit(ui, step_text, |te| {
                                        te.desired_width(150.0)
                                    });
                                    ui.end_row();
                                });
                        });
                        if let Some(err) = error_msg.as_deref() {
                            egui::Frame::NONE
                                .fill(pal.err_bg)
                                .stroke(egui::Stroke::new(1.0_f32, pal.err_border()))
                                .corner_radius(6.0)
                                .inner_margin(egui::Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(
                                        egui::RichText::new(err)
                                            .size(ui_kit::T_SMALL)
                                            .color(pal.err_fg),
                                    );
                                });
                        }
                    }
                }
                let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                    ui,
                    crate::i18n::pick("确定", "OK"),
                    true,
                    crate::i18n::pick("取消", "Cancel"),
                );
                apply = ok_clicked;
                cancel = cancel_clicked;
            });
        if cancel || !open {
            self.pivot_ui.group_dialog = None;
            return;
        }
        if apply {
            self.pivot_ui.group_dialog = self.apply_pivot_group_dialog(dlg);
            return;
        }
        self.pivot_ui.group_dialog = Some(dlg);
    }

    pub(super) fn apply_pivot_group_dialog(
        &mut self,
        mut dlg: PivotGroupDialog,
    ) -> Option<PivotGroupDialog> {
        match &mut dlg {
            PivotGroupDialog::Date {
                pivot_id,
                is_row,
                field_idx,
                col,
                start_text,
                end_text,
                auto_start,
                auto_end,
                seconds,
                minutes,
                hours,
                days,
                months,
                quarters,
                years,
                day_step,
                error_msg,
            } => {
                *error_msg = None;
                let only_days = *days
                    && !(*years || *quarters || *months || *hours || *minutes || *seconds);
                let mut chosen: Vec<GroupBy> = Vec::new();
                if only_days && *day_step > 1 {
                    let start = if *auto_start {
                        sheetcore::pivot_field_filter::date::parse_input(
                            self.wb.date_system,
                            start_text,
                        )
                        .filter(|v| v.is_finite())
                        .unwrap_or(0.0)
                    } else {
                        let Some(s) = sheetcore::pivot_field_filter::date::parse_input(
                            self.wb.date_system,
                            start_text,
                        )
                        .filter(|v| v.is_finite()) else {
                            *error_msg = Some(
                                crate::i18n::pick(
                                    "起始日期格式无效（示例：2025-01-01）",
                                    "Invalid start date format (e.g. 2025-01-01)",
                                )
                                .into(),
                            );
                            return Some(dlg);
                        };
                        s
                    };
                    let end = if *auto_end {
                        sheetcore::pivot_field_filter::date::parse_input(
                            self.wb.date_system,
                            end_text,
                        )
                        .filter(|v| v.is_finite())
                        .unwrap_or(start)
                    } else {
                        let Some(e) = sheetcore::pivot_field_filter::date::parse_input(
                            self.wb.date_system,
                            end_text,
                        )
                        .filter(|v| v.is_finite()) else {
                            *error_msg = Some(
                                crate::i18n::pick(
                                    "终止日期格式无效（示例：2025-12-31）",
                                    "Invalid end date format (e.g. 2025-12-31)",
                                )
                                .into(),
                            );
                            return Some(dlg);
                        };
                        e
                    };
                    if !*auto_start && !*auto_end && end < start {
                        *error_msg = Some(
                            crate::i18n::pick(
                                "终止日期不能早于起始日期",
                                "Ending date cannot be earlier than starting date",
                            )
                            .into(),
                        );
                        return Some(dlg);
                    }
                    chosen.push(GroupBy::DayInterval {
                        start,
                        end,
                        step_days: (*day_step).clamp(1, 365),
                        auto_start: *auto_start,
                        auto_end: *auto_end,
                    });
                } else {
                    if *years {
                        chosen.push(GroupBy::Year);
                    }
                    if *quarters {
                        chosen.push(if *years {
                            GroupBy::QuarterOfYear
                        } else {
                            GroupBy::Quarter
                        });
                    }
                    if *months {
                        chosen.push(if *years || *quarters {
                            GroupBy::MonthOfYear
                        } else {
                            GroupBy::Month
                        });
                    }
                    if *days {
                        chosen.push(GroupBy::Day);
                    }
                    if *hours {
                        chosen.push(GroupBy::Hours);
                    }
                    if *minutes {
                        chosen.push(GroupBy::Minutes);
                    }
                    if *seconds {
                        chosen.push(GroupBy::Seconds);
                    }
                    if chosen.is_empty() {
                        *error_msg = Some(
                            crate::i18n::pick(
                                "请至少勾选一个分组粒度",
                                "Select at least one grouping level",
                            )
                            .into(),
                        );
                        return Some(dlg);
                    }
                    if !*auto_start || !*auto_end {
                        let edge = |auto: bool, text: &str| {
                            if auto {
                                Ok(None)
                            } else {
                                sheetcore::pivot_field_filter::date::parse_input(
                                    self.wb.date_system,
                                    text,
                                )
                                .filter(|v| v.is_finite())
                                .map(Some)
                                .ok_or(())
                            }
                        };
                        let (Ok(start), Ok(end)) =
                            (edge(*auto_start, start_text), edge(*auto_end, end_text))
                        else {
                            *error_msg = Some(
                                crate::i18n::pick(
                                    "起止日期格式无效（示例：2025-12-31）",
                                    "Invalid start or end date (e.g. 2025-12-31)",
                                )
                                .into(),
                            );
                            return Some(dlg);
                        };
                        if let (Some(s), Some(e)) = (start, end)
                            && e < s
                        {
                            *error_msg = Some(
                                crate::i18n::pick(
                                    "终止日期不能早于起始日期",
                                    "Ending date cannot be earlier than starting date",
                                )
                                .into(),
                            );
                            return Some(dlg);
                        }
                        for part in &mut chosen {
                            *part = GroupBy::DateBounds {
                                part: Box::new(part.clone()),
                                start,
                                end,
                            };
                        }
                    }
                }
                if chosen.is_empty() {
                    *error_msg = Some(
                        crate::i18n::pick(
                            "请至少勾选一个分组粒度",
                            "Select at least one grouping level",
                        )
                        .into(),
                    );
                    return Some(dlg);
                }
                let pid = *pivot_id;
                let ir = *is_row;
                let _fi = *field_idx;
                let col = *col;
                if let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) {
                    if self.pivot_fields_edit_blocked(pidx) {
                        return None;
                    }
                    let first_idx = {
                        let axes = if ir {
                            &self.wb.pivots[pidx].spec.rows
                        } else {
                            &self.wb.pivots[pidx].spec.cols
                        };
                        // Confirming the existing grouping must not rebuild axis
                        // extensions, remove exclusions or clear collapsed fields.
                        if axes
                            .iter()
                            .filter(|f| f.col == col)
                            .map(|f| &f.group)
                            .eq(chosen.iter())
                        {
                            return None;
                        }
                        axes.iter().position(|f| f.col == col)
                    };
                    let Some(first_idx) = first_idx else {
                        self.status = crate::i18n::pick(
                            "目标分组字段已移除，请重新打开分组对话框",
                            "Target field was removed; please reopen the Grouping dialog",
                        )
                        .into();
                        return None;
                    };
                    self.capture_pivot_undo_before();
                    self.wb.pivots[pidx].ensure_ext_synced();
                    let model = &mut self.wb.pivots[pidx];
                    let (axes, exts) = if ir {
                        (&mut model.spec.rows, &mut model.options.row_ext)
                    } else {
                        (&mut model.spec.cols, &mut model.options.col_ext)
                    };
                    let mut new_axes = Vec::new();
                    let mut new_exts = Vec::new();
                    let mut inserted = false;
                    for (i, (af, ext)) in axes.drain(..).zip(exts.drain(..)).enumerate() {
                        if af.col == col {
                            if !inserted && i >= first_idx {
                                for g in &chosen {
                                    new_axes.push(AxisField {
                                        col,
                                        group: g.clone(),
                                    });
                                    new_exts.push(AxisFieldExt::default());
                                }
                                inserted = true;
                            }
                        } else {
                            new_axes.push(af);
                            new_exts.push(ext);
                        }
                    }
                    *axes = new_axes;
                    *exts = new_exts;
                    if ir {
                        self.wb.pivots[pidx].options.collapsed_rows.clear();
                    } else {
                        self.wb.pivots[pidx].options.collapsed_cols.clear();
                    }
                    self.recompute_pivot_by_id(
                        pid,
                        crate::i18n::pick("应用日期/时间分组", "Apply Date/Time Grouping"),
                        true,
                    );
                }
                None
            }
            PivotGroupDialog::Numeric {
                pivot_id,
                is_row,
                field_idx,
                col,
                start_text,
                end_text,
                step_text,
                auto_start,
                auto_end,
                error_msg,
            } => {
                *error_msg = None;
                let Ok(step) = step_text.trim().parse::<f64>() else {
                    *error_msg = Some(
                        crate::i18n::pick(
                            "步长必须是有效正数",
                            "Interval must be a valid positive number",
                        )
                        .into(),
                    );
                    return Some(dlg);
                };
                if !step.is_finite() || step <= 0.0 {
                    *error_msg = Some(
                        crate::i18n::pick(
                            "步长必须大于 0",
                            "Interval must be greater than 0",
                        )
                        .into(),
                    );
                    return Some(dlg);
                }
                let start = if *auto_start {
                    start_text
                        .trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite())
                        .unwrap_or(0.0)
                } else {
                    match start_text.trim().parse::<f64>() {
                        Ok(v) if v.is_finite() => v,
                        _ => {
                            *error_msg = Some(
                                crate::i18n::pick(
                                    "起始值必须是有效有限数字",
                                    "Starting value must be a valid finite number",
                                )
                                .into(),
                            );
                            return Some(dlg);
                        }
                    }
                };
                let end = if *auto_end {
                    end_text
                        .trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite())
                        .unwrap_or_else(|| {
                            if (start + step).is_finite() {
                                start + step
                            } else {
                                start
                            }
                        })
                } else {
                    match end_text.trim().parse::<f64>() {
                        Ok(v) if v.is_finite() => v,
                        _ => {
                            *error_msg = Some(
                                crate::i18n::pick(
                                    "终止值必须是有效有限数字",
                                    "Ending value must be a valid finite number",
                                )
                                .into(),
                            );
                            return Some(dlg);
                        }
                    }
                };
                if !*auto_start && !*auto_end && end < start {
                    *error_msg = Some(
                        crate::i18n::pick(
                            "终止值不能小于起始值",
                            "Ending value cannot be less than starting value",
                        )
                        .into(),
                    );
                    return Some(dlg);
                }
                let pid = *pivot_id;
                let ir = *is_row;
                let fi = *field_idx;
                let target_col = *col;
                let grp = GroupBy::BoundedBucket {
                    start,
                    end,
                    step,
                    auto_start: *auto_start,
                    auto_end: *auto_end,
                };
                if let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) {
                    if self.pivot_fields_edit_blocked(pidx) {
                        return None;
                    }
                    let target_fi = {
                        let axes = if ir {
                            &self.wb.pivots[pidx].spec.rows
                        } else {
                            &self.wb.pivots[pidx].spec.cols
                        };
                        axes.get(fi)
                            .filter(|f| f.col == target_col)
                            .map(|_| fi)
                            .or_else(|| axes.iter().position(|f| f.col == target_col))
                    };
                    let Some(target_fi) = target_fi else {
                        self.status = crate::i18n::pick(
                            "目标分组字段已移除，请重新打开分组对话框",
                            "Target field was removed; please reopen the Grouping dialog",
                        )
                        .into();
                        return None;
                    };
                    let model = &self.wb.pivots[pidx];
                    let old = if ir {
                        &model.spec.rows[target_fi]
                    } else {
                        &model.spec.cols[target_fi]
                    };
                    if old.group == grp
                        || matches!(&old.group, GroupBy::Bucket(previous)
                        if *auto_start && *auto_end && *previous == step)
                    {
                        return None;
                    }
                    self.capture_pivot_undo_before();
                    self.wb.pivots[pidx].ensure_ext_synced();
                    if ir {
                        if let Some(f) = self.wb.pivots[pidx].spec.rows.get_mut(target_fi) {
                            f.group = grp;
                        }
                        if let Some(e) = self.wb.pivots[pidx].options.row_ext.get_mut(target_fi) {
                            e.hidden_items.clear();
                        }
                    } else {
                        if let Some(f) = self.wb.pivots[pidx].spec.cols.get_mut(target_fi) {
                            f.group = grp;
                        }
                        if let Some(e) = self.wb.pivots[pidx].options.col_ext.get_mut(target_fi) {
                            e.hidden_items.clear();
                        }
                    }
                    self.recompute_pivot_by_id(
                        pid,
                        crate::i18n::pick("应用数值区间分组", "Apply Numeric Grouping"),
                        true,
                    );
                }
                None
            }
        }
    }

    // =========================================================================
    // 双击行/列标签切换展开/折叠 + Alt+Down 打开格内透视筛选
    // =========================================================================

    pub(crate) fn try_toggle_pivot_label_collapse_at(&mut self, r: u32, c: u32) -> bool {
        if self.edit_blocked() {
            return false;
        }
        let Some(pidx) = self
            .wb
            .pivots
            .iter()
            .position(|p| p.contains_cell(self.sheet_idx, r, c))
        else {
            return false;
        };
        let PivotCellContext::AxisLabel {
            is_row,
            path,
            collapsible: true,
            ..
        } = self.pivot_cell_context_at(pidx, r, c)
        else {
            return false;
        };
        if path.is_empty() {
            return false;
        }
        let pid = self.wb.pivots[pidx].id;
        self.toggle_pivot_collapse(pid, is_row, path);
        true
    }

    pub(crate) fn try_open_pivot_filter_at_sel(&mut self) -> bool {
        if self.edit_blocked() {
            return false;
        }
        let Some(pidx) = self.pivot_at_sel() else {
            return false;
        };
        let model = &self.wb.pivots[pidx];
        let Some(fb) = model
            .last_meta
            .filter_buttons
            .iter()
            .find(|b| b.row == self.sel.0 && b.col == self.sel.1)
            .cloned()
        else {
            return false;
        };
        let pid = model.id;
        self.open_pivot_grid_filter(pid, fb.target, egui::pos2(240.0, 220.0));
        true
    }

    // =========================================================================
    // 自动生成 GETPIVOTDATA(...) 引用（对齐 WPS/Excel 公式点选）
    // =========================================================================

    pub(crate) fn build_getpivotdata_formula_at(&self, r: u32, c: u32) -> Option<String> {
        if !self.app.prefs.generate_getpivotdata {
            return None;
        }
        let pidx = self
            .wb
            .pivots
            .iter()
            .position(|p| p.contains_cell(self.sheet_idx, r, c))?;
        let model = &self.wb.pivots[pidx];
        if !pivot_has_fields(model) {
            return None;
        }
        let meta = &model.last_meta;
        let rel_r = r.checked_sub(meta.anchor.0)? as usize;
        let rel_c = c.checked_sub(meta.anchor.1)? as usize;
        let rk = *meta.row_kinds.get(rel_r)?;
        if !matches!(
            rk,
            PivotRowKind::Detail | PivotRowKind::Subtotal(_) | PivotRowKind::GrandTotal
        ) {
            return None;
        }
        if rel_c < meta.row_label_cols as usize {
            return None;
        }
        let vi = meta.value_idx_at(rel_r, rel_c)?;
        let src_si = self.source_sheet_index_of(model)?;
        let src_sh = &self.wb.sheets[src_si];
        let val_caps = model.value_captions(src_sh);
        let data_caption = if vi < val_caps.len() {
            val_caps[vi].clone()
        } else {
            model
                .options
                .calc_fields
                .get(vi - val_caps.len())
                .map(|(n, _)| n.clone())?
        };
        // 锚点：透视表主体左上角（含页筛选时跳到表头首格）
        let anchor_r = meta.anchor.0 + meta.page_filter_rows;
        let anchor_c = meta.anchor.1;
        let anchor_cell = format!(
            "${}${}",
            sheetcore::model::col_label(anchor_c),
            anchor_r + 1
        );
        let anchor_ref = self.qualify_ref(&anchor_cell);
        let mut args = vec![quote_gpd_str(&data_caption), anchor_ref];

        let mut push_axis_pairs = |is_row: bool, path: &[String]| -> Option<()> {
            let fields = if is_row {
                &model.spec.rows
            } else {
                &model.spec.cols
            };
            let exts = if is_row {
                &model.options.row_ext
            } else {
                &model.options.col_ext
            };
            for (depth, raw_key) in path.iter().enumerate() {
                let Some(f) = fields.get(depth) else { break };
                let fname = self.pivot_axis_field_display_name(model, is_row, depth);
                let custom = exts
                    .get(depth)
                    .and_then(|e| e.item_captions.get(raw_key))
                    .map(String::as_str);
                // A direct cell reference is the only unambiguous expression
                // for equal date/number serials and multiple aggregations
                // sharing one subtotal path. Never infer identity from amounts.
                if (f.group == GroupBy::None && meta.ambiguous_serial(is_row, depth, raw_key))
                    || (depth + 1 == path.len() && path.len() < fields.len()
                        && exts.get(depth).is_some_and(|ext| matches!(
                            ext.effective_subtotal_mode(), SubtotalMode::Custom(aggs) if aggs.len() > 1
                        )))
                {
                    return None;
                }
                let expr = gpd_item_expr(raw_key, &f.group, custom, self.wb.date_system)?;
                args.push(quote_gpd_str(&fname));
                args.push(expr);
            }
            Some(())
        };

        if let Some(rp) = meta.row_paths_by_grid_row.get(rel_r).and_then(|o| o.as_ref()) {
            push_axis_pairs(true, rp)?;
        }
        if !meta.col_is_grand_total.get(rel_c).copied().unwrap_or(false)
            && let Some(cp) = meta.col_paths_by_grid_col.get(rel_c).and_then(|o| o.as_ref())
        {
            push_axis_pairs(false, cp)?;
        }
        Some(format!("GETPIVOTDATA({})", args.join(",")))
    }

    // =========================================================================
    // 网格原地重命名（表头、字段名、行/列项标签、总计标题、值标题；绝不放开空白占位与数据格）
    // =========================================================================

    pub(crate) fn pivot_inline_rename_target(
        &self,
        sheet_idx: usize,
        r: u32,
        c: u32,
    ) -> Option<PivotRenameTarget> {
        let pidx = self
            .wb
            .pivots
            .iter()
            .position(|p| p.contains_cell(sheet_idx, r, c))?;
        let model = &self.wb.pivots[pidx];
        if !pivot_has_fields(model) {
            return None;
        }
        let pid = model.id;
        match self.pivot_cell_context_at(pidx, r, c) {
            PivotCellContext::Header {
                is_data_caption: true,
                ..
            } => Some(PivotRenameTarget::DataCaption { pid }),
            PivotCellContext::Header {
                val_idx: Some(val_idx),
                ..
            } => (val_idx < model.spec.values.len())
                .then_some(PivotRenameTarget::ValueCaption { pid, val_idx }),
            PivotCellContext::Header {
                is_row: Some(is_row),
                field_idx: Some(field_idx),
                ..
            } => (model.options.report_layout != ReportLayout::Compact).then_some(
                PivotRenameTarget::FieldHeader {
                    pid,
                    is_row,
                    field_idx,
                },
            ),
            PivotCellContext::AxisLabel {
                is_row,
                field_idx,
                item_key: Some(item_key),
                collapsed,
                ..
            } => {
                // 不对纯小计汇总标题行（如 "East 汇总"）/列小计或空分隔行触发 item 重命名；
                // 但已折叠分组行及顶部小计组头行直接展示项本身名称，仍允许原地重命名。
                let rel_r = (r - model.last_meta.anchor.0) as usize;
                let rel_c = (c - model.last_meta.anchor.1) as usize;
                let rk = model.last_meta.row_kinds.get(rel_r).copied();
                if rk == Some(PivotRowKind::Blank)
                    || (!is_row
                        && model
                            .last_meta
                            .col_is_subtotal
                            .get(rel_c)
                            .copied()
                            .unwrap_or(false))
                {
                    return None;
                }
                if let Some(PivotRowKind::Subtotal(d)) = rk {
                    let top_auto_subtotal = model.options.report_layout != ReportLayout::Tabular
                        && model.options.subtotal_pos == SubtotalPos::Top
                        && model
                            .options
                            .row_ext
                            .get(d)
                            .is_none_or(|e| e.effective_subtotal_mode().custom_aggs().is_none());
                    let is_item_header_row = is_row
                        && field_idx == d
                        && (collapsed || top_auto_subtotal)
                        && model
                            .last_meta
                            .row_value_idx
                            .get(rel_r)
                            .copied()
                            .flatten()
                            .is_none_or(|vi| vi == 0);
                    if !is_item_header_row {
                        return None;
                    }
                }
                Some(PivotRenameTarget::AxisItem {
                    pid,
                    is_row,
                    field_idx,
                    item_key,
                })
            }
            PivotCellContext::GrandTotal {
                val_idx: None, ..
            } => Some(PivotRenameTarget::GrandTotal { pid }),
            _ => None,
        }
    }

    pub(crate) fn commit_pivot_inline_rename(
        &mut self,
        target: PivotRenameTarget,
        raw: &str,
    ) -> bool {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            self.status = "透视表标题或项目名称不能为空".into();
            return false;
        }
        if trimmed.starts_with('=') {
            self.status = "透视表标题或项目名称不支持输入公式".into();
            return false;
        }
        let pid = match &target {
            PivotRenameTarget::ValueCaption { pid, .. }
            | PivotRenameTarget::FieldHeader { pid, .. }
            | PivotRenameTarget::AxisItem { pid, .. }
            | PivotRenameTarget::GrandTotal { pid }
            | PivotRenameTarget::DataCaption { pid } => *pid,
        };
        let Some(pidx) = self.wb.pivots.iter().position(|p| p.id == pid) else {
            return false;
        };
        if self.pivot_fields_edit_blocked(pidx) {
            return false;
        }
        // Strict no-op guard for unchanged AxisItem rename (e.g. F2+Enter on date/manual items).
        if let PivotRenameTarget::AxisItem {
            is_row,
            field_idx,
            ref item_key,
            ..
        } = target
        {
            let model = &self.wb.pivots[pidx];
            let field = if is_row {
                model.spec.rows.get(field_idx)
            } else {
                model.spec.cols.get(field_idx)
            };
            let ext = if is_row {
                model.options.row_ext.get(field_idx)
            } else {
                model.options.col_ext.get(field_idx)
            };
            let Some(field) = field else {
                return false;
            };
            let raw_old = member_caption(item_key);
            let is_manual_group = matches!(
                &field.group,
                GroupBy::Manual(existing) if existing.values().any(|g| g == item_key || g == raw_old.as_ref())
            );
            if is_manual_group {
                if raw_old.as_ref() == trimmed {
                    return true;
                }
            } else {
                let default_caption = format_pivot_item_default_caption(
                    self.wb.date_system,
                    &field.group,
                    item_key,
                );
                let cur_custom = ext
                    .and_then(|e| e.item_captions.get(item_key))
                    .map(String::as_str);
                if (default_caption == trimmed && cur_custom.is_none())
                    || cur_custom == Some(trimmed)
                {
                    return true;
                }
            }
            let Some(si) = self.source_sheet_index_of(model) else { return false };
            let items = sheetcore::formula::with_date_system(self.wb.date_system, || {
                sheetcore::pivot_engine::distinct_field_items_with_styles_arc(self.wb.sheet(si), Some(&self.wb.styles),
                    model.spec.source, field.col, &field.group)
            });
            let same = |s: &str| sheetcore::pivot::fold_case(s.trim()) == sheetcore::pivot::fold_case(trimmed);
            if items.iter().any(|item| item.key != *item_key && (same(&item.label) || same(&member_caption(&item.key))))
                || ext.is_some_and(|ext| ext.item_captions.iter().any(|(key, caption)| key != item_key && same(caption)))
            {
                self.status = crate::i18n::pick("此字段已有同名项目，请使用其他名称。", "This field already has an item with that name.").into();
                return false;
            }
        }
        self.capture_pivot_undo_before();
        self.wb.pivots[pidx].ensure_ext_synced();
        let ds = self.wb.date_system;
        let label = match target {
            PivotRenameTarget::ValueCaption { val_idx, .. } => {
                if let Some(vf) = self.wb.pivots[pidx].spec.values.get_mut(val_idx) {
                    vf.label = Some(trimmed.to_owned());
                }
                "重命名值字段"
            }
            PivotRenameTarget::FieldHeader {
                is_row, field_idx, ..
            } => {
                let ext = if is_row {
                    self.wb.pivots[pidx].options.row_ext.get_mut(field_idx)
                } else {
                    self.wb.pivots[pidx].options.col_ext.get_mut(field_idx)
                };
                if let Some(ext) = ext {
                    ext.custom_caption = Some(trimmed.to_owned());
                }
                "重命名透视字段标题"
            }
            PivotRenameTarget::AxisItem {
                is_row,
                field_idx,
                item_key,
                ..
            } => {
                let model = &mut self.wb.pivots[pidx];
                let (field, ext, collapsed_paths) = if is_row {
                    (
                        &mut model.spec.rows[field_idx],
                        &mut model.options.row_ext[field_idx],
                        &mut model.options.collapsed_rows,
                    )
                } else {
                    (
                        &mut model.spec.cols[field_idx],
                        &mut model.options.col_ext[field_idx],
                        &mut model.options.collapsed_cols,
                    )
                };
                let raw_old = member_caption(&item_key).into_owned();
                if let GroupBy::Manual(existing) = &field.group
                    && existing.values().any(|g| g == &item_key || g == &raw_old)
                {
                    let mut map = (**existing).clone();
                    for v in map.values_mut() {
                        if v == &item_key || v == &raw_old {
                            *v = trimmed.to_owned();
                        }
                    }
                    field.group = GroupBy::Manual(Arc::new(map));
                    let new_key = if trimmed.starts_with("\u{e000}pt:") {
                        format!("\u{e000}pt:s{trimmed}")
                    } else {
                        trimmed.to_owned()
                    };
                    let renamed_order: Vec<String> = ext
                        .manual_order
                        .iter()
                        .map(|k| {
                            if k == &item_key || member_matches(&item_key, k) {
                                new_key.clone()
                            } else {
                                k.clone()
                            }
                        })
                        .collect();
                    ext.manual_order = dedup_preserve_order(renamed_order);
                    let renamed_collapsed: Vec<String> = ext
                        .collapsed_items
                        .iter()
                        .map(|k| {
                            if k == &item_key || member_matches(&item_key, k) {
                                new_key.clone()
                            } else {
                                k.clone()
                            }
                        })
                        .collect();
                    ext.collapsed_items = dedup_preserve_order(renamed_collapsed);
                    let renamed_hidden: Vec<String> = ext
                        .hidden_items
                        .iter()
                        .map(|k| {
                            if k == &item_key || member_matches(&item_key, k) {
                                new_key.clone()
                            } else {
                                k.clone()
                            }
                        })
                        .collect();
                    ext.hidden_items = dedup_preserve_order(renamed_hidden);
                    ext.item_captions.remove(&item_key);
                    for path in collapsed_paths.iter_mut() {
                        if let Some(seg) = path.get_mut(field_idx)
                            && (seg == &item_key || member_matches(&item_key, seg))
                        {
                            *seg = new_key.clone();
                        }
                    }
                    *collapsed_paths = dedup_preserve_order(std::mem::take(collapsed_paths));
                } else {
                    let default_caption =
                        format_pivot_item_default_caption(ds, &field.group, &item_key);
                    if default_caption == trimmed {
                        ext.item_captions.remove(&item_key);
                    } else {
                        ext.item_captions.insert(item_key, trimmed.to_owned());
                    }
                }
                "重命名透视项目"
            }
            PivotRenameTarget::GrandTotal { .. } => {
                self.wb.pivots[pidx].options.grand_total_caption = Some(trimmed.to_owned());
                "重命名总计标题"
            }
            PivotRenameTarget::DataCaption { .. } => {
                self.wb.pivots[pidx].options.data_caption = trimmed.to_owned();
                "重命名值区标题"
            }
        };
        self.recompute_pivot_by_id(pid, label, true);
        true
    }

    // =========================================================================
    // 透视表数据格悬停提示文本（对齐 WPS show_tooltips）
    // =========================================================================

    pub(super) fn pivot_hover_tooltip_text(
        &self,
        model: &PivotTableModel,
        r: u32,
        c: u32,
    ) -> Option<String> {
        if !model.options.show_tooltips || !pivot_has_fields(model) {
            return None;
        }
        let meta = &model.last_meta;
        if !meta.contains(r, c) {
            return None;
        }
        let rel_r = (r - meta.anchor.0) as usize;
        let rel_c = (c - meta.anchor.1) as usize;
        let rk = *meta.row_kinds.get(rel_r)?;
        if !matches!(
            rk,
            PivotRowKind::Detail | PivotRowKind::Subtotal(_) | PivotRowKind::GrandTotal
        ) || rel_c < meta.row_label_cols as usize
        {
            return None;
        }
        let vi = meta.value_idx_at(rel_r, rel_c)?;
        let src_si = self.source_sheet_index_of(model)?;
        let val_caps = model.value_captions(&self.wb.sheets[src_si]);
        let vname = val_caps
            .get(vi)
            .cloned()
            .or_else(|| {
                model
                    .options
                    .calc_fields
                    .get(vi.saturating_sub(val_caps.len()))
                    .map(|(n, _)| n.clone())
            })
            .unwrap_or_else(|| "值".into());
        let sh = self.wb.sheet(model.target_sheet);
        let ds = self.wb.date_system;
        let val_str = sheetcore::style::format_cell_display(sh, &self.wb.styles, ds, r, c);
        let mut lines = vec![format!("{vname}: {val_str}")];
        if let Some(rp) = meta.row_paths_by_grid_row.get(rel_r).and_then(|o| o.as_ref())
            && !rp.is_empty()
        {
            let parts: Vec<String> = rp
                .iter()
                .enumerate()
                .map(|(d, k)| {
                    let fnm = self.pivot_axis_field_display_name(model, true, d);
                    let group = model
                        .spec
                        .rows
                        .get(d)
                        .map_or(&GroupBy::None, |f| &f.group);
                    let cap = model
                        .options
                        .row_ext
                        .get(d)
                        .and_then(|e| e.item_captions.get(k))
                        .filter(|s| !s.is_empty())
                        .cloned()
                        .unwrap_or_else(|| format_pivot_item_default_caption(ds, group, k));
                    format!("{fnm}: {cap}")
                })
                .collect();
            lines.push(format!("行: {}", parts.join(" / ")));
        }
        if let Some(cp) = meta.col_paths_by_grid_col.get(rel_c).and_then(|o| o.as_ref())
            && !cp.is_empty()
        {
            let parts: Vec<String> = cp
                .iter()
                .enumerate()
                .map(|(d, k)| {
                    let fnm = self.pivot_axis_field_display_name(model, false, d);
                    let group = model
                        .spec
                        .cols
                        .get(d)
                        .map_or(&GroupBy::None, |f| &f.group);
                    let cap = model
                        .options
                        .col_ext
                        .get(d)
                        .and_then(|e| e.item_captions.get(k))
                        .filter(|s| !s.is_empty())
                        .cloned()
                        .unwrap_or_else(|| format_pivot_item_default_caption(ds, group, k));
                    format!("{fnm}: {cap}")
                })
                .collect();
            lines.push(format!("列: {}", parts.join(" / ")));
        }
        Some(lines.join("\n"))
    }
}

#[cfg(test)]
mod perf_budget_tests {
    use super::*;
    use crate::test_env::TestEnv;

    fn count_galleys(shape: &egui::epaint::Shape) -> usize {
        match shape {
            egui::epaint::Shape::Text(_) => 1,
            egui::epaint::Shape::Vec(v) => v.iter().map(count_galleys).sum(),
            _ => 0,
        }
    }

    fn dummy_pivot_model() -> PivotTableModel {
        PivotTableModel::new(
            "BudgetPivot".into(),
            "Sheet1".into(),
            None,
            0,
            (0, 0),
            sheetcore::pivot_multi::PivotSpec2 {
                source: (0, 0, 10, 2),
                rows: vec![],
                cols: vec![],
                values: vec![],
                filters: vec![],
                layout: Default::default(),
            },
        )
    }

    fn render_more_sort_primitives(item_count: usize) -> (usize, usize) {
        let _env = TestEnv::new(&format!("more_sort_budget_{item_count}"));
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let manual_items: Vec<(String, String)> = (0..item_count)
            .map(|i| (format!("Store_{i:04}"), format!("Store_{i:04}")))
            .collect();
        let base = dummy_pivot_model();
        app.pivot_ui.more_sort = Some(PivotMoreSortDialog {
            pivot_id: 1,
            is_row: true,
            field_idx: 0,
            field_name: "Store".into(),
            direction: 0, // Manual sort mode with scrollable item list
            asc_by_value: None,
            desc_by_value: None,
            value_captions: vec!["Sum of Sales".into()],
            manual_items,
            selected_manual_idx: Some(0),
            drag_from_idx: None,
            manual_search: String::new(),
            use_custom_lists: true,
            base: Arc::new(base),
            manual_items_rev: 0,
            filtered_query: String::new(),
            filtered_rev: u64::MAX,
            filtered_len: 0,
            filtered_indices: Vec::new(),
        });
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input.clone(), |ctx| {
            app.draw_pivot_more_sort_dialog(ctx);
        });
        // Second settled frame so ScrollArea viewport height is finalized
        let out = ctx.run(input, |ctx| {
            app.draw_pivot_more_sort_dialog(ctx);
        });
        assert!(app.pivot_ui.more_sort.is_some());
        let clipped_shapes = out.shapes.len();
        let text_galleys: usize = out.shapes.iter().map(|s| count_galleys(&s.shape)).sum();
        (clipped_shapes, text_galleys)
    }

    #[test]
    fn pivot_more_sort_dialog_virtualized_o_viewport_and_cache_invalidation() {
        let (shapes_250, galleys_250) = render_more_sort_primitives(250);
        let (shapes_2500, galleys_2500) = render_more_sort_primitives(2_500);

        // 10x item count growth must keep both ClippedShapes and text galleys strictly O(viewport).
        assert!(
            galleys_2500 < 150,
            "2,500 manual sort items must be virtualized to O(viewport) galleys, got {galleys_2500}"
        );
        assert!(
            galleys_2500.abs_diff(galleys_250) <= 10,
            "text galleys must not scale linearly with N: 250 -> {galleys_250}, 2500 -> {galleys_2500}"
        );
        assert!(
            shapes_2500.abs_diff(shapes_250) <= 16,
            "ClippedShapes must not scale linearly with N: 250 -> {shapes_250}, 2500 -> {shapes_2500}"
        );

        // Verify search cache & manual_items_rev invalidation correctness
        let mut dlg = PivotMoreSortDialog {
            pivot_id: 1,
            is_row: true,
            field_idx: 0,
            field_name: "Store".into(),
            direction: 0,
            asc_by_value: None,
            desc_by_value: None,
            value_captions: Vec::new(),
            manual_items: vec![
                ("alpha".into(), "Alpha".into()),
                ("beta".into(), "Beta".into()),
                ("gamma".into(), "Gamma".into()),
                ("alphabet".into(), "Alphabet".into()),
            ],
            selected_manual_idx: None,
            drag_from_idx: None,
            manual_search: String::new(),
            use_custom_lists: true,
            base: Arc::new(dummy_pivot_model()),
            manual_items_rev: 0,
            filtered_query: String::new(),
            filtered_rev: u64::MAX,
            filtered_len: 0,
            filtered_indices: Vec::new(),
        };
        assert!(!dlg.ensure_filtered_indices());
        assert!(dlg.filtered_indices.is_empty(), "unfiltered path must not allocate index vec");

        dlg.manual_search = "alph".into();
        assert!(dlg.ensure_filtered_indices());
        assert_eq!(dlg.filtered_indices, vec![0, 3]);

        // Reorder items and bump rev -> cache must rebuild to reflect new indices
        dlg.manual_items.swap(0, 2);
        dlg.manual_items_rev = dlg.manual_items_rev.wrapping_add(1);
        assert!(dlg.ensure_filtered_indices());
        assert_eq!(dlg.filtered_indices, vec![2, 3]);

        // Clearing search returns to zero-alloc unfiltered fast path
        dlg.manual_search.clear();
        assert!(!dlg.ensure_filtered_indices());
        assert!(dlg.filtered_indices.is_empty());
    }

    #[test]
    fn axis_date_probe_caps_large_text_column_and_detects_date_column() {
        let _env = crate::test_env::TestEnv::new("pivot-axis-date-probe");
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let sh = &mut app.wb.sheets[0];
        sh.set(0, 0, sheetcore::model::Cell { value: Value::text("Dept"), formula: None });
        sh.set(0, 1, sheetcore::model::Cell { value: Value::text("Date"), formula: None });
        let date_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..sheetcore::style::CellStyle::default_dark()
        });
        let sh = &mut app.wb.sheets[0];
        sh.loading = true;
        for r in 1..=20_000u32 {
            sh.set(r, 0, sheetcore::model::Cell { value: Value::text("Engineering"), formula: None });
            sh.set(r, 1, sheetcore::model::Cell { value: Value::Number(45000.0 + (r % 365) as f64), formula: None });
        }
        sh.set_style_rect(1, 1, 20_000, 1, date_sid);
        sh.loading = false;

        let model = PivotTableModel::new(
            "P".into(),
            sh.name.clone(),
            Some(sh.identity),
            0,
            (0, 4),
            sheetcore::pivot_multi::PivotSpec2 {
                source: (0, 0, 20_000, 1),
                rows: vec![AxisField::plain(0), AxisField::plain(1)],
                cols: vec![],
                filters: vec![],
                values: vec![],
                layout: Default::default(),
            },
        );
        assert!(!app.axis_field_looks_like_date(&model, 0, &GroupBy::None));
        assert!(app.axis_field_looks_like_date(&model, 1, &GroupBy::None));
    }

    fn make_pivot_app(
        tag: &str,
        headers: &[&str],
        rows_data: &[Vec<(Value, Option<&str>)>],
        rows: Vec<AxisField>,
        cols: Vec<AxisField>,
        values: Vec<sheetcore::pivot_multi::ValueField>,
        layout: ReportLayout,
    ) -> (TestEnv, Box<SheetApp>, u64) {
        let env = TestEnv::new(tag);
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].name = "Data".into();
        for (c, h) in headers.iter().enumerate() {
            app.wb.sheets[0].set(
                0,
                c as u32,
                sheetcore::model::Cell {
                    value: Value::text(*h),
                    formula: None,
                },
            );
        }
        for (ri, row) in rows_data.iter().enumerate() {
            let r = ri as u32 + 1;
            for (ci, (val, fmt)) in row.iter().enumerate() {
                app.wb.sheets[0].set(
                    r,
                    ci as u32,
                    sheetcore::model::Cell {
                        value: val.clone(),
                        formula: None,
                    },
                );
                if let Some(f) = fmt {
                    let sid = app.wb.styles.intern(sheetcore::style::CellStyle {
                        format: (*f).to_owned(),
                        ..Default::default()
                    });
                    app.wb.sheets[0].set_style(r, ci as u32, sid);
                }
            }
        }
        let src_id = app.wb.sheets[0].identity;
        let max_r = rows_data.len() as u32;
        let max_c = headers.len().saturating_sub(1) as u32;
        let mut model = PivotTableModel::new(
            "Pivot".into(),
            "Data".into(),
            Some(src_id),
            1,
            (0, 0),
            sheetcore::pivot_multi::PivotSpec2 {
                source: (0, 0, max_r, max_c),
                rows,
                cols,
                values,
                filters: vec![],
                layout: Default::default(),
            },
        );
        model.options.report_layout = layout;
        model.ensure_ext_synced();
        let pid = model.id;
        app.wb.sheets.push(sheetcore::model::Sheet::new("Report"));
        app.wb.pivots.push(model);
        app.load_sheet_view(1);
        app.recompute_pivot_by_id(pid, "init", false);
        (env, app, pid)
    }

    #[test]
    fn ocr_pivot_ui_h15_compact_values_on_rows_header_rename_and_remove() {
        use sheetcore::pivot_multi::ValueField;
        let (_env, mut app, pid) = make_pivot_app(
            "ocr-pivot-ui-h15-compact-values-rows",
            &["Region", "Sales", "Cost"],
            &[
                vec![
                    (Value::text("East"), None),
                    (Value::Number(100.0), None),
                    (Value::Number(40.0), None),
                ],
                vec![
                    (Value::text("West"), None),
                    (Value::Number(200.0), None),
                    (Value::Number(80.0), None),
                ],
            ],
            vec![AxisField::plain(0)],
            vec![],
            vec![
                ValueField {
                    col: 1,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                },
                ValueField {
                    col: 2,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                },
            ],
            ReportLayout::Compact,
        );
        app.wb.pivots[0].options.values_axis = ValuesAxis::Row;
        app.recompute_pivot_by_id(pid, "values_on_rows", false);

        // Locate the "求和项:Sales" detail row label and the "East" group header row in column 0
        let (sales_r, east_r) = {
            let p = &app.wb.pivots[0];
            let sh = app.wb.sheet(p.target_sheet);
            let mut s_r = None;
            let mut e_r = None;
            for (rel_r, rk) in p.last_meta.row_kinds.iter().enumerate() {
                let r = p.anchor.0 + rel_r as u32;
                let txt = sh.value(r, p.anchor.1).display();
                if *rk == PivotRowKind::Detail && txt.contains("Sales") && s_r.is_none() {
                    s_r = Some(r);
                }
                if matches!(rk, PivotRowKind::GroupHeader(_)) && txt == "East" && e_r.is_none() {
                    e_r = Some(r);
                }
            }
            (s_r.expect("Sales value row"), e_r.expect("East header row"))
        };

        // 1) "East" group header is still an AxisLabel; "求和项:Sales" MUST be Header { val_idx: Some(0) }
        assert!(matches!(
            app.pivot_cell_context_at(0, east_r, 0),
            PivotCellContext::AxisLabel { is_row: true, field_idx: 0, item_key: Some(ref k), .. } if k == "East"
        ));
        assert!(matches!(
            app.pivot_cell_context_at(0, sales_r, 0),
            PivotCellContext::Header {
                is_row: None,
                field_idx: None,
                val_idx: Some(0),
                is_data_caption: false,
            }
        ));

        // 2) Inline rename on "求和项:Sales" renames the VALUE field, NOT row item "East"
        let target = app
            .pivot_inline_rename_target(1, sales_r, 0)
            .expect("value caption rename target");
        assert!(matches!(target, PivotRenameTarget::ValueCaption { val_idx: 0, .. }));
        assert!(app.commit_pivot_inline_rename(target, "Revenue"));
        assert_eq!(app.wb.pivots[0].spec.values[0].label.as_deref(), Some("Revenue"));
        assert!(
            app.wb.pivots[0].options.row_ext[0].item_captions.is_empty(),
            "renaming value caption must never mutate row_ext item_captions"
        );

        // 3) values_pos = Some(0) ([Σ Values, Region] in Compact): value group header is Header { val_idx },
        //    while leaf row item "East" stays AxisLabel!
        app.wb.pivots[0].options.values_pos = Some(0);
        app.recompute_pivot_by_id(pid, "values_pos_0", false);
        let (rev_hdr_r, leaf_east_r) = {
            let p = &app.wb.pivots[0];
            let sh = app.wb.sheet(p.target_sheet);
            let mut rv = None;
            let mut ef = None;
            for (rel_r, rk) in p.last_meta.row_kinds.iter().enumerate() {
                let r = p.anchor.0 + rel_r as u32;
                let txt = sh.value(r, p.anchor.1).display();
                if matches!(rk, PivotRowKind::GroupHeader(0)) && txt == "Revenue" && rv.is_none() {
                    rv = Some(r);
                }
                if *rk == PivotRowKind::Detail && txt == "East" && ef.is_none() {
                    ef = Some(r);
                }
            }
            (rv.expect("Revenue group header"), ef.expect("East leaf row"))
        };
        assert!(matches!(
            app.pivot_cell_context_at(0, rev_hdr_r, 0),
            PivotCellContext::Header { val_idx: Some(0), .. }
        ));
        assert!(matches!(
            app.pivot_cell_context_at(0, leaf_east_r, 0),
            PivotCellContext::AxisLabel { is_row: true, field_idx: 0, item_key: Some(ref k), .. } if k == "East"
        ));

        // 4) Removing active field on "Revenue" removes the VALUE field, NOT the Region row field!
        app.wb.pivots[0].options.values_pos = None;
        app.recompute_pivot_by_id(pid, "restore_values_pos", false);
        app.sel = (sales_r, 0);
        app.sel_end = (sales_r, 0);
        app.pivot_remove_active_field();
        assert_eq!(app.wb.pivots[0].spec.rows.len(), 1, "Region row field must survive");
        assert_eq!(app.wb.pivots[0].spec.values.len(), 1, "Sales value field should be removed");
        assert_eq!(app.wb.pivots[0].spec.values[0].col, 2, "Cost value field should remain");
    }

    #[test]
    fn ocr_pivot_ui_h17_getpivotdata_datetime_bool_error_and_blank_text() {
        use sheetcore::formula::{ErrKind, eval_formula};
        use sheetcore::model::DateSystem;
        use sheetcore::pivot_multi::ValueField;

        let day = sheetcore::formula::date_to_serial_in(DateSystem::D1900, 2024, 3, 15).unwrap();
        let dt_1430 = day + (14.0 * 3600.0 + 30.0 * 60.0) / 86_400.0;
        let dt_subsec = day + (14.0 * 3600.0 + 30.0 * 60.0 + 0.5) / 86_400.0;

        // 1) Date-time fractions (exact 00:00, 14:30:00, and sub-second 14:30:00.5)
        {
            let (_env, mut app, _pid) = make_pivot_app(
                "ocr-pivot-ui-h17-datetime",
                &["When", "Amt"],
                &[
                    vec![(Value::Number(day), Some("yyyy-mm-dd hh:mm:ss")), (Value::Number(10.0), None)],
                    vec![(Value::Number(dt_1430), Some("yyyy-mm-dd hh:mm:ss")), (Value::Number(25.0), None)],
                    vec![(Value::Number(dt_subsec), Some("yyyy-mm-dd hh:mm:ss")), (Value::Number(77.0), None)],
                ],
                vec![AxisField::plain(0)],
                vec![],
                vec![ValueField {
                    col: 1,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                ReportLayout::Tabular,
            );
            app.app.prefs.generate_getpivotdata = true;
            let p = &app.wb.pivots[0];
            let mut found = 0usize;
            for (rel_r, rk) in p.last_meta.row_kinds.iter().enumerate() {
                if *rk != PivotRowKind::Detail {
                    continue;
                }
                let r = p.anchor.0 + rel_r as u32;
                let c = p.anchor.1 + p.last_meta.row_label_cols;
                let expected = app.wb.sheet(1).value(r, c);
                let gpd = app
                    .build_getpivotdata_formula_at(r, c)
                    .expect("datetime GETPIVOTDATA must succeed");
                if expected == Value::Number(25.0) {
                    assert!(
                        gpd.contains("DATE(2024,3,15)+TIME(14,30,0)"),
                        "14:30 datetime should preserve time via DATE+TIME, got {gpd}"
                    );
                }
                let got = eval_formula(&app.wb, 1, &format!("={gpd}"));
                assert_eq!(
                    sheetcore::formula::from_fvalue(&got),
                    expected,
                    "formula ={gpd} must evaluate to {expected:?}, got {got:?}"
                );
                found += 1;
            }
            assert_eq!(found, 3);
        }

        // 2) Booleans vs text "TRUE", Empty vs "" vs "(空白)", and Error items
        {
            let (_env, mut app, _pid) = make_pivot_app(
                "ocr-pivot-ui-h17-mixed-types",
                &["Key", "Amt"],
                &[
                    vec![(Value::Bool(true), None), (Value::Number(11.0), None)],
                    vec![(Value::Bool(false), None), (Value::Number(22.0), None)],
                    vec![(Value::text("TRUE"), None), (Value::Number(33.0), None)],
                    vec![(Value::Empty, None), (Value::Number(44.0), None)],
                    vec![(Value::text(""), None), (Value::Number(55.0), None)],
                    vec![(Value::text("(空白)"), None), (Value::Number(66.0), None)],
                    vec![(Value::Error(ErrKind::Div0), None), (Value::Number(77.0), None)],
                ],
                vec![AxisField::plain(0)],
                vec![],
                vec![ValueField {
                    col: 1,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                ReportLayout::Tabular,
            );
            app.app.prefs.generate_getpivotdata = true;
            let p = &app.wb.pivots[0];
            for (rel_r, rk) in p.last_meta.row_kinds.iter().enumerate() {
                if *rk != PivotRowKind::Detail {
                    continue;
                }
                let r = p.anchor.0 + rel_r as u32;
                let c = p.anchor.1 + p.last_meta.row_label_cols;
                let key = &p.last_meta.row_paths_by_grid_row[rel_r].as_ref().unwrap()[0];
                let expected = app.wb.sheet(1).value(r, c);
                let gpd = app.build_getpivotdata_formula_at(r, c);
                match key.as_str() {
                    "\u{e000}pt:bTRUE" => {
                        let f = gpd.expect("TRUE bool should build GETPIVOTDATA");
                        assert!(f.ends_with(",TRUE)"), "expected bare TRUE, got {f}");
                        assert_eq!(sheetcore::formula::from_fvalue(&eval_formula(&app.wb, 1, &format!("={f}"))), expected);
                    }
                    "\u{e000}pt:bFALSE" => {
                        let f = gpd.expect("FALSE bool should build GETPIVOTDATA");
                        assert!(f.ends_with(",FALSE)"), "expected bare FALSE, got {f}");
                        assert_eq!(sheetcore::formula::from_fvalue(&eval_formula(&app.wb, 1, &format!("={f}"))), expected);
                    }
                    "\u{e000}pt:sTRUE" => {
                        let f = gpd.expect("text \"TRUE\" should build GETPIVOTDATA");
                        assert!(f.ends_with(",\"TRUE\")"), "expected quoted \"TRUE\", got {f}");
                        assert_eq!(sheetcore::formula::from_fvalue(&eval_formula(&app.wb, 1, &format!("={f}"))), expected);
                    }
                    "\u{e000}pt:m" => {
                        let f = gpd.expect("Value::Empty should build GETPIVOTDATA");
                        assert!(f.ends_with(",\"\")"), "expected empty string for Empty, got {f}");
                        assert_eq!(sheetcore::formula::from_fvalue(&eval_formula(&app.wb, 1, &format!("={f}"))), expected);
                    }
                    "\u{e000}pt:s" | "\u{e000}pt:s(空白)" | "\u{e000}pt:e#DIV/0!" => {
                        assert!(
                            gpd.is_none(),
                            "unaddressable key {key:?} must return None so formula-pick falls back to cell ref instead of #REF!/wrong row, got {gpd:?}"
                        );
                    }
                    other => panic!("unexpected key {other:?}"),
                }
            }
        }

        // 3) 1904 mode serial 0.0 (1904-01-01) and 0.5 (1904-01-01 12:00:00)
        {
            let (_env, mut app, pid) = make_pivot_app(
                "ocr-pivot-ui-h17-1904-zero",
                &["Date", "Amt"],
                &[
                    vec![(Value::Number(0.0), Some("yyyy-mm-dd hh:mm")), (Value::Number(100.0), None)],
                    vec![(Value::Number(0.5), Some("yyyy-mm-dd hh:mm")), (Value::Number(250.0), None)],
                ],
                vec![AxisField::plain(0)],
                vec![],
                vec![ValueField {
                    col: 1,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                ReportLayout::Tabular,
            );
            app.wb.date_system = DateSystem::D1904;
            app.recompute_pivot_by_id(pid, "recompute_1904", false);
            app.app.prefs.generate_getpivotdata = true;
            let p = &app.wb.pivots[0];
            for (rel_r, rk) in p.last_meta.row_kinds.iter().enumerate() {
                if *rk != PivotRowKind::Detail {
                    continue;
                }
                let r = p.anchor.0 + rel_r as u32;
                let c = p.anchor.1 + p.last_meta.row_label_cols;
                let expected = app.wb.sheet(1).value(r, c);
                let gpd = app.build_getpivotdata_formula_at(r, c).expect("1904 GETPIVOTDATA");
                let got = eval_formula(&app.wb, 1, &format!("={gpd}"));
                assert_eq!(sheetcore::formula::from_fvalue(&got), expected, "={gpd}");
            }
        }
    }

    #[test]
    fn ocr_pivot_ui_h18_manual_group_migrates_typed_hidden_items() {
        use sheetcore::pivot_multi::ValueField;
        let (_env, mut app, pid) = make_pivot_app(
            "ocr-pivot-ui-h18-manual-group-hidden",
            &["Code", "Amt"],
            &[
                vec![(Value::Number(10.0), None), (Value::Number(100.0), None)],
                vec![(Value::Number(20.0), None), (Value::Number(100.0), None)],
                vec![(Value::Number(30.0), None), (Value::Number(100.0), None)],
                vec![(Value::Number(40.0), None), (Value::Number(100.0), None)],
                vec![(Value::Bool(false), None), (Value::Number(100.0), None)],
                vec![(Value::Empty, None), (Value::Number(100.0), None)],
            ],
            vec![AxisField::plain(0)],
            vec![],
            vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            ReportLayout::Tabular,
        );
        // Hide 40, FALSE, and Empty under GroupBy::None using typed keys -> visible total = 300
        app.wb.pivots[0].options.row_ext[0].hidden_items = vec![
            sheetcore::pivot::member_key(&Value::Number(40.0), &GroupBy::None),
            sheetcore::pivot::member_key(&Value::Bool(false), &GroupBy::None),
            sheetcore::pivot::member_key(&Value::Empty, &GroupBy::None),
        ];
        app.recompute_pivot_by_id(pid, "hide_typed", false);
        let grand_total = |app: &SheetApp| -> Value {
            let p = &app.wb.pivots[0];
            app.wb.sheet(1).value(p.rect.2, p.rect.3)
        };
        assert_eq!(grand_total(&app), Value::Number(300.0));

        // Select the first two visible items (10 and 20) and create a manual group
        let first_data_r = app.wb.pivots[0].anchor.0 + app.wb.pivots[0].last_meta.header_rows;
        app.sel = (first_data_r, 0);
        app.sel_end = (first_data_r + 1, 0);
        app.pivot_group_selection();

        assert!(matches!(app.wb.pivots[0].spec.rows[0].group, GroupBy::Manual(_)));
        assert_eq!(
            app.wb.pivots[0].options.row_ext[0].hidden_items,
            vec!["40".to_owned(), "FALSE".to_owned(), "(空白)".to_owned()],
            "typed hidden_items must migrate to untagged manual keys"
        );
        assert_eq!(
            grand_total(&app),
            Value::Number(300.0),
            "previously hidden 40/FALSE/(空白) must stay hidden after manual grouping"
        );

        // Undo restores GroupBy::None and original typed hidden_items
        app.do_undo(false);
        assert_eq!(app.wb.pivots[0].spec.rows[0].group, GroupBy::None);
        assert_eq!(grand_total(&app), Value::Number(300.0));
    }

    #[test]
    fn ocr_pivot_ui_h19_collapse_without_drill_buttons_and_legacy_numeric_keys() {
        use sheetcore::pivot_multi::ValueField;
        let (_env, mut app, pid) = make_pivot_app(
            "ocr-pivot-ui-h19-collapse-no-drill",
            &["NumGrp", "Item", "Year", "Qtr", "Amt"],
            &[
                vec![
                    (Value::Number(100.0), None),
                    (Value::text("A"), None),
                    (Value::text("2024"), None),
                    (Value::text("Q1"), None),
                    (Value::Number(10.0), None),
                ],
                vec![
                    (Value::Number(100.0), None),
                    (Value::text("B"), None),
                    (Value::text("2024"), None),
                    (Value::text("Q2"), None),
                    (Value::Number(20.0), None),
                ],
                vec![
                    (Value::Number(200.0), None),
                    (Value::text("C"), None),
                    (Value::text("2025"), None),
                    (Value::text("Q1"), None),
                    (Value::Number(30.0), None),
                ],
            ],
            vec![AxisField::plain(0), AxisField::plain(1)],
            vec![AxisField::plain(2), AxisField::plain(3)],
            vec![ValueField {
                col: 4,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            ReportLayout::Tabular,
        );
        // Disable +/- drill buttons AND collapse via legacy untagged key "100" / "2024" in collapsed_items
        app.wb.pivots[0].options.show_drill = false;
        app.wb.pivots[0].options.row_ext[0].collapsed_items = vec!["100".into()];
        app.wb.pivots[0].options.col_ext[0].collapsed_items = vec!["2024".into()];
        app.recompute_pivot_by_id(pid, "collapse_no_drill", false);
        assert!(app.wb.pivots[0].last_meta.collapse_buttons.is_empty());

        // Find the row for NumGrp=100 and the col header for Year=2024
        let row_100 = {
            let p = &app.wb.pivots[0];
            p.last_meta
                .row_paths_by_grid_row
                .iter()
                .enumerate()
                .find_map(|(rel_r, rp)| {
                    rp.as_ref()
                        .filter(|path| path.first().is_some_and(|k| member_matches(k, "100")))
                        .map(|_| p.anchor.0 + rel_r as u32)
                })
                .expect("row 100")
        };
        let (col_2024_r, col_2024_c) = {
            let p = &app.wb.pivots[0];
            let hr = p.anchor.0 + p.last_meta.page_filter_rows + 1;
            let c = p
                .last_meta
                .col_paths_by_grid_col
                .iter()
                .enumerate()
                .find_map(|(rel_c, cp)| {
                    cp.as_ref()
                        .filter(|path| path.first().is_some_and(|k| member_matches(k, "2024")))
                        .map(|_| p.anchor.1 + rel_c as u32)
                })
                .expect("col 2024");
            (hr, c)
        };

        // Context MUST report collapsed == true for BOTH row and col even with show_drill == false
        assert!(matches!(
            app.pivot_cell_context_at(0, row_100, 0),
            PivotCellContext::AxisLabel { is_row: true, collapsible: true, collapsed: true, .. }
        ));
        assert!(matches!(
            app.pivot_cell_context_at(0, col_2024_r, col_2024_c),
            PivotCellContext::AxisLabel { is_row: false, collapsible: true, collapsed: true, .. }
        ));

        // Expanding row 100 via pivot_expand_or_collapse_at_sel MUST clear legacy "100"
        app.sel = (row_100, 0);
        app.sel_end = (row_100, 0);
        app.pivot_expand_or_collapse_at_sel(false, false);
        assert!(
            app.wb.pivots[0].options.row_ext[0].collapsed_items.is_empty(),
            "legacy numeric key '100' must be removed on expand"
        );
        assert!(matches!(
            app.pivot_cell_context_at(0, row_100, 0),
            PivotCellContext::AxisLabel { is_row: true, collapsed: false, .. }
        ));

        // Expanding col 2024 via pivot_expand_or_collapse_at_sel MUST also work without drill buttons
        app.sel = (col_2024_r, col_2024_c);
        app.sel_end = (col_2024_r, col_2024_c);
        app.pivot_expand_or_collapse_at_sel(false, false);
        assert!(app.wb.pivots[0].options.col_ext[0].collapsed_items.is_empty());
    }

    #[test]
    fn ocr_pivot_ui_m11_group_dialog_validation_stale_index_and_1904_zero() {
        use sheetcore::model::DateSystem;
        use sheetcore::pivot_multi::ValueField;

        // 1) Date grouping rejects start > end for both DayInterval and DateBounds, and 1904 scan includes 0.0
        {
            let (_env, mut app, pid) = make_pivot_app(
                "ocr-pivot-ui-m11-date-1904",
                &["Date", "Amt"],
                &[
                    vec![(Value::Number(0.0), Some("yyyy-mm-dd")), (Value::Number(10.0), None)],
                    vec![(Value::Number(30.0), Some("yyyy-mm-dd")), (Value::Number(20.0), None)],
                ],
                vec![AxisField::plain(0)],
                vec![],
                vec![ValueField {
                    col: 1,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                ReportLayout::Tabular,
            );
            app.wb.date_system = DateSystem::D1904;
            app.recompute_pivot_by_id(pid, "recompute_1904", false);
            let data_r = app.wb.pivots[0].anchor.0 + app.wb.pivots[0].last_meta.header_rows;
            app.sel = (data_r, 0);
            app.sel_end = (data_r, 0);
            app.pivot_open_group_dialog();
            let dlg = app
                .pivot_ui
                .group_dialog
                .take()
                .expect("date group dialog must open for 1904 serial 0.0");
            match dlg {
                PivotGroupDialog::Date {
                    ref start_text,
                    ref end_text,
                    ..
                } => {
                    assert_eq!(start_text, "1904-01-01", "1904 min scan must include serial 0.0");
                    assert_eq!(end_text, "1904-01-31");
                }
                other => panic!("expected Date dialog, got {other:?}"),
            }

            // DayInterval with start > end must be rejected
            let bad_interval = PivotGroupDialog::Date {
                pivot_id: pid,
                is_row: true,
                field_idx: 0,
                col: 0,
                start_text: "2025-12-31".into(),
                end_text: "2025-01-01".into(),
                auto_start: false,
                auto_end: false,
                seconds: false,
                minutes: false,
                hours: false,
                days: true,
                months: false,
                quarters: false,
                years: false,
                day_step: 7,
                error_msg: None,
            };
            let ret = app.apply_pivot_group_dialog(bad_interval);
            assert!(
                matches!(ret, Some(PivotGroupDialog::Date { error_msg: Some(_), .. })),
                "DayInterval start > end must be rejected"
            );
            assert_eq!(app.wb.pivots[0].spec.rows[0].group, GroupBy::None);

            // DateBounds with start > end must be rejected
            let bad_bounds = PivotGroupDialog::Date {
                pivot_id: pid,
                is_row: true,
                field_idx: 0,
                col: 0,
                start_text: "2025-12-31".into(),
                end_text: "2025-01-01".into(),
                auto_start: false,
                auto_end: false,
                seconds: false,
                minutes: false,
                hours: false,
                days: false,
                months: true,
                quarters: false,
                years: true,
                day_step: 7,
                error_msg: None,
            };
            let ret = app.apply_pivot_group_dialog(bad_bounds);
            assert!(
                matches!(ret, Some(PivotGroupDialog::Date { error_msg: Some(_), .. })),
                "DateBounds start > end must be rejected"
            );
            assert_eq!(app.wb.pivots[0].spec.rows[0].group, GroupBy::None);
        }

        // 2) Numeric grouping rejects invalid/NaN/Inf bounds AND resolves by (is_row, col) when field_idx is stale
        {
            let (_env, mut app, pid) = make_pivot_app(
                "ocr-pivot-ui-m11-numeric-stale",
                &["Dept", "Score", "Amt"],
                &[
                    vec![(Value::text("A"), None), (Value::Number(10.0), None), (Value::Number(1.0), None)],
                    vec![(Value::text("B"), None), (Value::Number(50.0), None), (Value::Number(2.0), None)],
                ],
                vec![AxisField::plain(0), AxisField::plain(1)],
                vec![],
                vec![ValueField {
                    col: 2,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                ReportLayout::Tabular,
            );
            for (bad_s, bad_e) in [("abc", "100"), ("NaN", "100"), ("inf", "100"), ("0", "NaN"), ("0", "-inf"), ("0", "xyz")] {
                let dlg = PivotGroupDialog::Numeric {
                    pivot_id: pid,
                    is_row: true,
                    field_idx: 1,
                    col: 1,
                    start_text: bad_s.into(),
                    end_text: bad_e.into(),
                    step_text: "10".into(),
                    auto_start: false,
                    auto_end: false,
                    error_msg: None,
                };
                let ret = app.apply_pivot_group_dialog(dlg);
                assert!(
                    matches!(ret, Some(PivotGroupDialog::Numeric { error_msg: Some(_), .. })),
                    "invalid numeric bounds ({bad_s}, {bad_e}) must be rejected"
                );
                assert_eq!(app.wb.pivots[0].spec.rows[1].group, GroupBy::None);
            }

            // Simulate field reordering/deletion while non-modal dialog is open:
            // Dialog recorded field_idx = 1, col = 1; now remove col 0 so col 1 shifts to index 0!
            app.wb.pivots[0].spec.rows.remove(0);
            app.wb.pivots[0].options.row_ext.remove(0);
            let stale_dlg = PivotGroupDialog::Numeric {
                pivot_id: pid,
                is_row: true,
                field_idx: 1, // stale!
                col: 1,
                start_text: "0".into(),
                end_text: "100".into(),
                step_text: "20".into(),
                auto_start: false,
                auto_end: false,
                error_msg: None,
            };
            assert!(app.apply_pivot_group_dialog(stale_dlg).is_none());
            assert!(
                matches!(
                    app.wb.pivots[0].spec.rows[0].group,
                    GroupBy::BoundedBucket { start: 0.0, end: 100.0, step: 20.0, .. }
                ),
                "numeric group must resolve by (is_row, col) when field_idx shifts"
            );
        }
    }

    #[test]
    fn ocr_pivot_ui_m12_col_subtotal_header_and_blank_row_excluded_from_axis_label() {
        use sheetcore::pivot_multi::ValueField;
        let (_env, mut app, pid) = make_pivot_app(
            "ocr-pivot-ui-m12-subtotal-blank",
            &["Region", "Prod", "Year", "Qtr", "Amt"],
            &[
                vec![
                    (Value::text("East"), None),
                    (Value::text("Tea"), None),
                    (Value::text("2024"), None),
                    (Value::text("Q1"), None),
                    (Value::Number(10.0), None),
                ],
                vec![
                    (Value::text("East"), None),
                    (Value::text("Coffee"), None),
                    (Value::text("2024"), None),
                    (Value::text("Q2"), None),
                    (Value::Number(20.0), None),
                ],
                vec![
                    (Value::text("West"), None),
                    (Value::text("Tea"), None),
                    (Value::text("2025"), None),
                    (Value::text("Q1"), None),
                    (Value::Number(30.0), None),
                ],
            ],
            vec![AxisField::plain(0), AxisField::plain(1)],
            vec![AxisField::plain(2), AxisField::plain(3)],
            vec![ValueField {
                col: 4,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            ReportLayout::Tabular,
        );
        app.wb.pivots[0].options.row_ext[0].blank_line = true;
        app.recompute_pivot_by_id(pid, "blank_and_col_subtotal", false);

        let (sub_c, blank_r) = {
            let p = &app.wb.pivots[0];
            let sub_c = p
                .last_meta
                .col_is_subtotal
                .iter()
                .position(|&b| b)
                .expect("expected column subtotal");
            let blank_r = p
                .last_meta
                .row_kinds
                .iter()
                .position(|&rk| rk == PivotRowKind::Blank)
                .expect("expected blank separator row");
            (p.anchor.1 + sub_c as u32, p.anchor.0 + blank_r as u32)
        };
        let col_hdr_r = app.wb.pivots[0].anchor.0 + app.wb.pivots[0].last_meta.page_filter_rows + 1;

        // 1) Column subtotal header ("2024 汇总") must NOT be AxisLabel and NOT be ValueCaption
        assert!(matches!(
            app.pivot_cell_context_at(0, col_hdr_r, sub_c),
            PivotCellContext::Header {
                is_row: None,
                field_idx: None,
                val_idx: None,
                is_data_caption: false,
            }
        ));
        assert!(app.pivot_inline_rename_target(1, col_hdr_r, sub_c).is_none());
        assert!(!app.try_toggle_pivot_label_collapse_at(col_hdr_r, sub_c));

        // 2) Blank separator row cells must be EmptyPlaceholder (not AxisLabel or ValueCell)
        assert!(matches!(
            app.pivot_cell_context_at(0, blank_r, 0),
            PivotCellContext::EmptyPlaceholder
        ));
        assert!(matches!(
            app.pivot_cell_context_at(0, blank_r, sub_c),
            PivotCellContext::EmptyPlaceholder
        ));
        assert!(app.pivot_inline_rename_target(1, blank_r, 0).is_none());
        assert!(!app.try_toggle_pivot_label_collapse_at(blank_r, 0));

        // 3) Trailing row subtotal ("East 汇总") must still refuse inline rename
        let trail_sub_r = {
            let p = &app.wb.pivots[0];
            let sh = app.wb.sheet(p.target_sheet);
            p.last_meta
                .row_kinds
                .iter()
                .enumerate()
                .find_map(|(rel_r, rk)| {
                    matches!(rk, PivotRowKind::Subtotal(0))
                        .then(|| p.anchor.0 + rel_r as u32)
                        .filter(|&r| sh.value(r, 0).display().contains("汇总"))
                })
                .expect("trailing row subtotal")
        };
        assert!(app.pivot_inline_rename_target(1, trail_sub_r, 0).is_none());
    }

    #[test]
    fn ocr_pivot_ui_m13_1904_tooltip_move_menu_and_date_inline_rename_noop() {
        use sheetcore::model::DateSystem;
        use sheetcore::pivot_multi::ValueField;

        let serial_2024_1904 =
            sheetcore::formula::date_to_serial_in(DateSystem::D1904, 2024, 1, 1).unwrap();
        let (_env, mut app, pid) = make_pivot_app(
            "ocr-pivot-ui-m13-1904-tooltip-rename",
            &["OrderDate", "ShipDate"],
            &[
                vec![
                    (Value::Number(0.0), Some("yyyy-mm-dd")),
                    (Value::Number(366.0), Some("yyyy-mm-dd")),
                ],
                vec![
                    (Value::Number(serial_2024_1904), Some("yyyy-mm-dd")),
                    (Value::Number(serial_2024_1904 + 10.0), Some("yyyy-mm-dd")),
                ],
            ],
            vec![AxisField::plain(0)],
            vec![],
            vec![ValueField {
                col: 1,
                agg: Agg::Max,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            ReportLayout::Tabular,
        );
        app.wb.date_system = DateSystem::D1904;
        app.wb.pivots[0].options.val_ext[0].num_format = Some("yyyy-mm-dd".into());
        app.wb.pivots[0].options.show_tooltips = true;
        app.recompute_pivot_by_id(pid, "recompute_1904", false);

        let data_r0 = app.wb.pivots[0].anchor.0 + app.wb.pivots[0].last_meta.header_rows;
        let data_r1 = data_r0 + 1;
        let val_c = app.wb.pivots[0].anchor.1 + app.wb.pivots[0].last_meta.row_label_cols;

        // 1) Hover tooltip uses 1904 DateSystem for BOTH value cell (366 -> 1905-01-01, NOT 1901-01-01)
        //    AND row date label (1904/1/1 & 2024/1/1, NOT raw serial 0 / 43830)
        let tip0 = app
            .pivot_hover_tooltip_text(&app.wb.pivots[0], data_r0, val_c)
            .expect("tooltip row 0");
        assert!(tip0.contains("1905-01-01"), "1904 value 366 should format as 1905-01-01, got:\n{tip0}");
        assert!(tip0.contains("1904/1/1"), "1904 row date 0 should format as 1904/1/1, got:\n{tip0}");
        let tip1 = app
            .pivot_hover_tooltip_text(&app.wb.pivots[0], data_r1, val_c)
            .expect("tooltip row 1");
        assert!(tip1.contains("2024/1/1"), "1904 row date should format as 2024/1/1, got:\n{tip1}");
        assert!(
            !tip1.contains(&format!("{}", serial_2024_1904 as i64)),
            "tooltip must not leak raw serial number:\n{tip1}"
        );

        // 2) Right-click Move submenu displays formatted date "2024/1/1", NOT raw serial "43830"
        app.sel = (data_r1, 0);
        app.sel_end = (data_r1, 0);
        let menu = app.pivot_ctx_menu_rows();
        let move_row = menu
            .iter()
            .find(|r| r.label == "移动" || r.label == "Move")
            .expect("Move submenu");
        assert!(
            move_row.children.iter().any(|c| c.label.contains("2024/1/1")),
            "Move menu must display formatted date 2024/1/1, got: {:?}",
            move_row.children.iter().map(|c| &c.label).collect::<Vec<_>>()
        );
        assert!(
            move_row
                .children
                .iter()
                .all(|c| !c.label.contains(&format!("{}", serial_2024_1904 as i64))),
            "Move menu must not leak raw serial number"
        );

        // 3) Unchanged F2+Enter on date item ("2024/1/1") MUST be a strict no-op (no item_captions, no undo)
        let depth = app.undo.depth();
        let target = app
            .pivot_inline_rename_target(1, data_r1, 0)
            .expect("date item rename target");
        assert!(app.commit_pivot_inline_rename(target, "2024/1/1"));
        assert!(
            app.wb.pivots[0].options.row_ext[0].item_captions.is_empty(),
            "unchanged F2+Enter on date item must NOT pollute item_captions"
        );
        assert_eq!(app.undo.depth(), depth, "unchanged date rename must be a no-op");
        app.app.prefs.generate_getpivotdata = true;
        let gpd = app
            .build_getpivotdata_formula_at(data_r1, val_c)
            .expect("GETPIVOTDATA after noop rename");
        assert!(gpd.contains("DATE(2024,1,1)"), "GETPIVOTDATA must keep DATE(2024,1,1), got {gpd}");
    }

    #[test]
    fn ocr_pivot_ui_l1_time_only_column_not_detected_as_calendar_date() {
        use sheetcore::pivot_multi::ValueField;
        let (_env, mut app, _pid) = make_pivot_app(
            "ocr-pivot-ui-l1-time-only-not-date",
            &["PureTime", "Elapsed", "CalendarDate", "MagentaNum", "Amt"],
            &[
                vec![
                    (Value::Number(0.5), Some("hh:mm:ss")),
                    (Value::Number(1.25), Some("[h]:mm:ss")),
                    (Value::Number(45292.0), Some("yyyy-mm-dd")),
                    (Value::Number(100.0), Some("[Magenta]0.00")),
                    (Value::Number(10.0), None),
                ],
                vec![
                    (Value::Number(0.75), Some("hh:mm:ss")),
                    (Value::Number(2.5), Some("[h]:mm:ss")),
                    (Value::Number(45293.0), Some("yyyy-mm-dd")),
                    (Value::Number(200.0), Some("[Magenta]0.00")),
                    (Value::Number(20.0), None),
                ],
            ],
            vec![AxisField::plain(0), AxisField::plain(1), AxisField::plain(2), AxisField::plain(3)],
            vec![],
            vec![ValueField {
                col: 4,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            ReportLayout::Tabular,
        );
        let model = &app.wb.pivots[0];
        assert!(!app.axis_field_looks_like_date(model, 0, &GroupBy::None), "hh:mm:ss is not calendar date");
        assert!(!app.axis_field_looks_like_date(model, 1, &GroupBy::None), "[h]:mm:ss is not calendar date");
        assert!(app.axis_field_looks_like_date(model, 2, &GroupBy::None), "yyyy-mm-dd is calendar date");
        assert!(!app.axis_field_looks_like_date(model, 3, &GroupBy::None), "[Magenta]0.00 is not calendar date");

        // Context menu on pure-time column (col 0) must NOT show "日期筛选…"
        let data_r = app.wb.pivots[0].anchor.0 + app.wb.pivots[0].last_meta.header_rows;
        app.sel = (data_r, 0);
        app.sel_end = (data_r, 0);
        let menu = app.pivot_ctx_menu_rows();
        let filter_row = menu
            .iter()
            .find(|r| r.label == "筛选" || r.label == "Filter")
            .expect("Filter submenu");
        assert!(
            filter_row
                .children
                .iter()
                .all(|c| c.label != "日期筛选…" && c.label != "Date Filters…"),
            "pure-time column must not offer Date Filters"
        );
    }

    #[test]
    fn ocr_pivot_ui_l2_more_sort_az_uses_typed_numeric_date_and_bucket_order() {
        let mut num_items = vec![
            (sheetcore::pivot::member_key(&Value::Number(10.0), &GroupBy::None), "10".into()),
            (sheetcore::pivot::member_key(&Value::Number(2.0), &GroupBy::None), "2".into()),
            (sheetcore::pivot::member_key(&Value::Number(-5.0), &GroupBy::None), "-5".into()),
            (sheetcore::pivot::member_key(&Value::Number(100.0), &GroupBy::None), "100".into()),
        ];
        sort_manual_items_az(&mut num_items, true);
        let num_labels: Vec<&str> = num_items.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(num_labels, vec!["-5", "2", "10", "100"]);

        let mut date_items = vec![
            (sheetcore::pivot::typed_member_key(&Value::Number(45301.0), &GroupBy::None, true), "2024/1/10".into()),
            (sheetcore::pivot::typed_member_key(&Value::Number(45293.0), &GroupBy::None, true), "2024/1/2".into()),
            (sheetcore::pivot::typed_member_key(&Value::Number(45291.0), &GroupBy::None, true), "2023/12/31".into()),
        ];
        sort_manual_items_az(&mut date_items, true);
        let date_labels: Vec<&str> = date_items.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(date_labels, vec!["2023/12/31", "2024/1/2", "2024/1/10"]);

        // Mixed bucket + non-bucket text must obey strict total weak ordering without panic
        let mut bucket_items = vec![
            ("100~110".into(), "100~110".into()),
            ("15abc".into(), "15abc".into()),
            ("20~30".into(), "20~30".into()),
            (">200".into(), ">200".into()),
            ("<10".into(), "<10".into()),
        ];
        sort_manual_items_az(&mut bucket_items, true);
        let bucket_labels: Vec<&str> = bucket_items.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(bucket_labels, vec!["<10", "20~30", "100~110", ">200", "15abc"]);
    }

    #[test]
    fn ocr_pivot_ui_l3_manual_group_rename_syncs_order_and_collapse_state() {
        use sheetcore::pivot_multi::ValueField;
        let (_env, mut app, pid) = make_pivot_app(
            "ocr-pivot-ui-l3-manual-rename-sync",
            &["Region", "Prod", "Amt"],
            &[
                vec![(Value::text("East"), None), (Value::text("Tea"), None), (Value::Number(10.0), None)],
                vec![(Value::text("North"), None), (Value::text("Coffee"), None), (Value::Number(20.0), None)],
                vec![(Value::text("South"), None), (Value::text("Tea"), None), (Value::Number(30.0), None)],
                vec![(Value::text("West"), None), (Value::text("Tea"), None), (Value::Number(40.0), None)],
            ],
            vec![AxisField::plain(0), AxisField::plain(1)],
            vec![],
            vec![ValueField {
                col: 2,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            ReportLayout::Tabular,
        );
        let mut grp = BTreeMap::new();
        grp.insert("East".to_owned(), "数据分组1".to_owned());
        grp.insert("North".to_owned(), "数据分组1".to_owned());
        app.wb.pivots[0].spec.rows[0].group = GroupBy::Manual(Arc::new(grp));
        app.wb.pivots[0].options.row_ext[0].sort = FieldSortMode::Manual;
        app.wb.pivots[0].options.row_ext[0].manual_order =
            vec!["South".into(), "数据分组1".into(), "West".into()];
        app.wb.pivots[0].options.row_ext[0].collapsed_items = vec!["数据分组1".into()];
        app.wb.pivots[0].options.collapsed_rows = vec![
            vec!["数据分组1".into()],
            vec!["数据分组1".into(), "Tea".into()],
        ];
        app.recompute_pivot_by_id(pid, "setup_manual_group", false);

        // Locate "数据分组1" row in column 0
        let grp_r = {
            let p = &app.wb.pivots[0];
            let sh = app.wb.sheet(p.target_sheet);
            (p.rect.0..=p.rect.2)
                .find(|&r| sh.value(r, 0) == Value::text("数据分组1"))
                .expect("manual group row")
        };
        let target = app
            .pivot_inline_rename_target(1, grp_r, 0)
            .expect("manual group rename target");
        assert!(app.commit_pivot_inline_rename(target, "核心大区"));

        let p = &app.wb.pivots[0];
        assert_eq!(
            p.options.row_ext[0].manual_order,
            vec!["South".to_owned(), "核心大区".to_owned(), "West".to_owned()]
        );
        assert_eq!(
            p.options.row_ext[0].collapsed_items,
            vec!["核心大区".to_owned()]
        );
        assert_eq!(
            p.options.collapsed_rows,
            vec![
                vec!["核心大区".to_owned()],
                vec!["核心大区".to_owned(), "Tea".to_owned()],
            ]
        );
        // Verify visual order still places "核心大区" between "South" and "West" and stays collapsed
        let sh = app.wb.sheet(p.target_sheet);
        let row_regions: Vec<String> = p
            .last_meta
            .row_kinds
            .iter()
            .enumerate()
            .filter(|&(_, rk)| matches!(rk, PivotRowKind::Detail | PivotRowKind::Subtotal(_)))
            .map(|(rel_r, _)| sh.value(p.anchor.0 + rel_r as u32, 0).display())
            .filter(|s| !s.is_empty() && !s.ends_with("汇总"))
            .collect();
        assert_eq!(row_regions, vec!["South", "核心大区", "West"]);
    }
}

#[cfg(test)]
mod m5p2b_s_view;
