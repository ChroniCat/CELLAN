//! Pure read-only inspector for worksheet & workbook objects (merges, charts, pivots, tables,
//! conditional formats, data validations, filters, floating & embedded images, shapes,
//! sparklines, hyperlinks, rich-text cells, defined names, and sheet metadata).
//!
//! Intentionally depends only on `sheetcore` types (`&Workbook`, `usize`, etc.) so it remains
//! completely decoupled from UI/session state and satisfies M6 architectural guardrails.

use serde_json::{json, Value as JsonValue};
use sheetcore::cell_images::{calls_image_function, ImageResolver};
use sheetcore::cf::CfKind;
use sheetcore::layout::HiddenIndices;
use sheetcore::model::{cell_name, col_label, Sheet, SheetVisibility, Workbook};
use sheetcore::pic::PicturePlacement;
use sheetcore::pivot_engine::{AxisFieldExt, PivotTableModel, ReportLayout, TopNKind, TopNMode};
use sheetcore::pivot_multi::AxisField;
use sheetcore::pivot_parse::external::{ExternalPivot, SourceKind};
use sheetcore::richtext::runs_text;
use sheetcore::sort_filter::{ColorFilter, Filter};
use sheetcore::sparkline::SparkKind;
use sheetcore::style::format_cell_display;
use sheetcore::textbox::AnchorEditAs;

pub(super) const SHEET_OBJECT_LIST_LIMIT: usize = 200;
pub(super) const SHEET_RICH_CELLS_LIMIT: usize = 100;

const ALL_OBJECT_KINDS: &[&str] = &[
    "merges",
    "charts",
    "pivots",
    "tables",
    "conditional_formats",
    "validations",
    "filters",
    "images",
    "shapes",
    "sparklines",
    "hyperlinks",
    "rich_cells",
    "defined_names",
    "sheet_meta",
];

fn rgb_hex(rgb: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2])
}

fn rect_a1((r1, c1, r2, c2): (u32, u32, u32, u32)) -> String {
    if r1 == r2 && c1 == c2 {
        cell_name(r1, c1)
    } else {
        format!("{}:{}", cell_name(r1, c1), cell_name(r2, c2))
    }
}

fn normalize_kind(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "all" | "*" => Some("*"),
        "merges" | "merge" => Some("merges"),
        "charts" | "chart" => Some("charts"),
        "pivots" | "pivot" | "pivot_tables" => Some("pivots"),
        "tables" | "table" => Some("tables"),
        "conditional_formats" | "conditional_format" | "cf" => Some("conditional_formats"),
        "validations" | "validation" | "data_validations" | "dv" => Some("validations"),
        "filters" | "filter" | "autofilter" => Some("filters"),
        "images" | "image" | "pictures" => Some("images"),
        "shapes" | "shape" | "textboxes" | "textbox" => Some("shapes"),
        "sparklines" | "sparkline" => Some("sparklines"),
        "hyperlinks" | "hyperlink" | "links" => Some("hyperlinks"),
        "rich_cells" | "rich_text" | "rich" => Some("rich_cells"),
        "defined_names" | "names" | "named_ranges" => Some("defined_names"),
        "sheet_meta" | "meta" | "metadata" => Some("sheet_meta"),
        _ => None,
    }
}

/// Parses optional `"kinds"` tool argument (`null`, string, or array of strings).
pub(super) fn parse_object_kinds(args: &JsonValue) -> Result<Option<Vec<String>>, String> {
    let Some(val) = args.get("kinds") else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        return Ok(Some(vec![trimmed.to_owned()]));
    }
    let Some(arr) = val.as_array() else {
        return Err("kinds 需为字符串数组（如 [\"charts\", \"pivots\"]）".into());
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err("kinds 数组中的每一项都需为字符串".into());
        };
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
    }
    Ok((!out.is_empty()).then_some(out))
}

fn resolve_requested_kinds(kinds: Option<&[String]>) -> (Vec<&'static str>, Vec<String>) {
    let Some(list) = kinds.filter(|s| !s.is_empty()) else {
        return (ALL_OBJECT_KINDS.to_vec(), Vec::new());
    };
    let mut selected: Vec<&'static str> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    for raw in list {
        match normalize_kind(raw) {
            Some("*") => return (ALL_OBJECT_KINDS.to_vec(), unknown),
            Some(canon) => {
                if !selected.contains(&canon) {
                    selected.push(canon);
                }
            }
            None => unknown.push(raw.clone()),
        }
    }
    (selected, unknown)
}

fn pivot_col_header(wb: &Workbook, p: &PivotTableModel, abs_col: u32) -> String {
    if let Some(rel) = abs_col.checked_sub(p.spec.source.1)
        && let Some(name) = p.options.source_fields.get(rel as usize)
        && !name.is_empty()
    {
        return name.clone();
    }
    let src_sh = p
        .source_sheet_id
        .and_then(|id| wb.sheets.iter().find(|s| s.identity == id))
        .or_else(|| wb.sheets.iter().find(|s| s.name == p.source_sheet));
    if let Some(sh) = src_sh {
        let text = format_cell_display(sh, &wb.styles, wb.date_system, p.spec.source.0, abs_col);
        if !text.trim().is_empty() {
            return text;
        }
    }
    col_label(abs_col)
}

fn report_layout_name(layout: ReportLayout) -> &'static str {
    match layout {
        ReportLayout::Compact => "compact",
        ReportLayout::Outline => "outline",
        ReportLayout::Tabular => "tabular",
    }
}

/// Members as the pivot shows them. Stored keys carry a type tag, and dates a serial number.
fn pivot_members_json(wb: &Workbook, keys: &[String]) -> JsonValue {
    let sample: Vec<String> = keys
        .iter()
        .take(20)
        .map(|key| {
            sheetcore::pivot::member_date(key)
                .and_then(|d| sheetcore::pivot_engine::format_date_serial_label_in(d, wb.date_system))
                .unwrap_or_else(|| sheetcore::pivot::member_caption(key).into_owned())
        })
        .collect();
    json!({ "count": keys.len(), "items": sample })
}

fn pivot_axis_json(
    wb: &Workbook,
    p: &PivotTableModel,
    fields: &[AxisField],
    exts: &[AxisFieldExt],
) -> Vec<JsonValue> {
    fields
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let mut obj = json!({
                "column": col_label(f.col),
                "name": pivot_col_header(wb, p, f.col),
            });
            if !matches!(f.group, sheetcore::pivot::GroupBy::None) {
                obj["group_by"] = json!(f.group.label());
            }
            let Some(ext) = exts.get(i).filter(|ext| ext.is_filtered()) else {
                return obj;
            };
            let mut filter = json!({});
            if !ext.hidden_items.is_empty() {
                filter["hidden"] = pivot_members_json(wb, &ext.hidden_items);
            }
            if let Some(top) = &ext.top_n {
                filter["rank"] = json!({
                    "kind": match top.kind { TopNKind::Top => "top", TopNKind::Bottom => "bottom" },
                    "by": match top.mode {
                        TopNMode::Items => "items",
                        TopNMode::Percent => "percent",
                        TopNMode::Sum => "sum",
                    },
                    "threshold": top.threshold,
                    "value_index": top.value_idx,
                });
            }
            for (key, set) in [
                ("label_condition", ext.label_filter.is_some()),
                ("date_condition", ext.date_filter.is_some()),
                ("value_condition", ext.value_filter.is_some()),
            ] {
                if set {
                    filter[key] = json!(true);
                }
            }
            obj["filter"] = filter;
            obj
        })
        .collect()
}

fn pivot_model_json(wb: &Workbook, p: &PivotTableModel) -> JsonValue {
    let rows = pivot_axis_json(wb, p, &p.spec.rows, &p.options.row_ext);
    let cols = pivot_axis_json(wb, p, &p.spec.cols, &p.options.col_ext);
    let values: Vec<JsonValue> = p
        .spec
        .values
        .iter()
        .map(|v| {
            let agg_name = v.agg.ooxml_subtotal().unwrap_or_else(|| match v.agg {
                sheetcore::pivot::Agg::DistinctCount => "distinctCount",
                sheetcore::pivot::Agg::Median => "median",
                _ => "sum",
            });
            let mut obj = json!({
                "column": col_label(v.col),
                "name": pivot_col_header(wb, p, v.col),
                "aggregation": agg_name,
            });
            if let Some(lbl) = v.label.as_deref().filter(|s| !s.is_empty()) {
                obj["label"] = json!(lbl);
            }
            if let Some(show_as) = v.show_as.xml() {
                obj["show_as"] = json!(show_as);
            }
            obj
        })
        .collect();
    let filters: Vec<JsonValue> = p
        .spec
        .filters
        .iter()
        .map(|f| {
            let mut obj = json!({
                "column": col_label(f.col),
                "name": pivot_col_header(wb, p, f.col),
                "selected_count": f.keep.len(),
            });
            if f.keep.is_empty() {
                obj["all"] = json!(true);
            } else {
                obj["selected"] = pivot_members_json(wb, &f.keep)["items"].take();
                if f.keep.len() > 20 {
                    obj["selected_truncated"] = json!(true);
                }
            }
            obj
        })
        .collect();
    let style = p
        .options
        .style_name
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| p.options.style_theme.ooxml_name());
    let mut out = json!({
        "name": p.name,
        "rect": rect_a1(p.rect),
        "has_active_filter": p.has_active_filter(),
        "source_sheet": p.source_sheet,
        "source_range": rect_a1(p.spec.source),
        "rows": rows,
        "cols": cols,
        "values": values,
        "filters": filters,
        "layout": report_layout_name(p.options.report_layout),
        "style": style,
    });
    let slicers: Vec<JsonValue> = p
        .options
        .slicer_filters
        .iter()
        .filter(|(_, keep)| !keep.is_empty())
        .map(|(&col, keep)| {
            json!({
                "column": col_label(col),
                "name": pivot_col_header(wb, p, col),
                "selected": pivot_members_json(wb, keep),
            })
        })
        .collect();
    if !slicers.is_empty() {
        out["slicer_filters"] = json!(slicers);
    }
    if !p.options.calc_fields.is_empty() {
        out["calculated_fields"] =
            json!(p.options.calc_fields.iter().map(|(name, _)| name).collect::<Vec<_>>());
    }
    out
}

fn external_pivot_json(ep: &ExternalPivot) -> JsonValue {
    let source_kind = match ep.cache.kind {
        SourceKind::Relational => "relational",
        SourceKind::Olap => "olap",
        SourceKind::WorkbookModel => "workbook_model",
        SourceKind::LinkedWorkbook => "linked_workbook",
    };
    let fields: Vec<JsonValue> = ep
        .cache
        .fields
        .iter()
        .filter(|f| !f.hidden)
        .take(50)
        .map(|f| {
            json!({
                "name": f.name,
                "caption": f.caption,
                "measure": f.measure,
            })
        })
        .collect();
    let fields_total = ep.cache.fields.iter().filter(|f| !f.hidden).count();
    json!({
        "name": ep.name,
        "rect": rect_a1(ep.rect),
        "source_sheet": "",
        "source_range": "",
        "rows": [],
        "cols": [],
        "values": [],
        "filters": [],
        "layout": "external",
        "style": "",
        "external": true,
        "connection_name": ep.cache.connection_name,
        "source_kind": source_kind,
        "fields": fields,
        "fields_total": fields_total,
    })
}

fn cf_kind_tag(kind: &CfKind) -> &'static str {
    match kind {
        CfKind::CellIs { .. } => "cell_is",
        CfKind::Text { .. } => "text",
        CfKind::TextMatch { .. } => "text_match",
        CfKind::TimePeriod { .. } => "time_period",
        CfKind::Blanks { blank: true, .. } => "blanks",
        CfKind::Blanks { blank: false, .. } => "not_blanks",
        CfKind::Errors { error: true, .. } => "errors",
        CfKind::Errors { error: false, .. } => "not_errors",
        CfKind::Dup { unique: false, .. } => "duplicate",
        CfKind::Dup { unique: true, .. } => "unique",
        CfKind::Top { top: true, .. } => "top",
        CfKind::Top { top: false, .. } => "bottom",
        CfKind::Avg { above: true, .. } => "above_average",
        CfKind::Avg { above: false, .. } => "below_average",
        CfKind::Expr { .. } => "formula",
        CfKind::Scale { .. } => "color_scale",
        CfKind::Bar { .. } => "data_bar",
        CfKind::IconSet { .. } => "icon_set",
    }
}

fn color_filter_json(cf: ColorFilter) -> JsonValue {
    match cf {
        ColorFilter::Fill(rgb) => json!({
            "kind": "fill",
            "color_hex": rgb.map(rgb_hex),
        }),
        ColorFilter::Font(rgb) => json!({
            "kind": "font",
            "color_hex": rgb_hex(rgb),
        }),
    }
}

fn serialize_filter(f: &Filter, hidden_row_count: usize) -> JsonValue {
    let mut allows_keys: Vec<u32> = f.allows.keys().copied().collect();
    allows_keys.sort_unstable();
    let allows_cols: Vec<JsonValue> = allows_keys
        .into_iter()
        .map(|c| {
            let set = &f.allows[&c];
            let mut vals: Vec<&str> = set.iter().map(String::as_str).collect();
            vals.sort_unstable();
            let sample: Vec<&str> = vals.iter().copied().take(10).collect();
            let mut obj = json!({
                "col": col_label(c),
                "allowed_count": set.len(),
                "sample_values": sample,
            });
            if set.len() > 10 {
                obj["truncated"] = json!(true);
            }
            obj
        })
        .collect();

    let mut crit_keys: Vec<u32> = f.criteria.keys().copied().collect();
    crit_keys.sort_unstable();
    let criteria: Vec<JsonValue> = crit_keys
        .into_iter()
        .map(|c| {
            let crit = &f.criteria[&c];
            let mut obj = json!({
                "col": col_label(c),
                "operator": crit.op.xml_operator(),
                "value": crit.val,
            });
            if let Some(val2) = crit.val2.as_deref() {
                obj["value2"] = json!(val2);
            }
            if let Some((is_and, op2, val2)) = &crit.second {
                obj["second"] = json!({
                    "and": is_and,
                    "operator": op2.xml_operator(),
                    "value": val2,
                });
            }
            obj
        })
        .collect();

    let mut color_keys: Vec<u32> = f
        .color_filters
        .keys()
        .chain(f.multi_color_filters.keys())
        .copied()
        .collect();
    color_keys.sort_unstable();
    color_keys.dedup();
    let mut color_filters: Vec<JsonValue> = Vec::new();
    for c in color_keys {
        if let Some(&cf) = f.color_filters.get(&c) {
            let mut obj = color_filter_json(cf);
            obj["col"] = json!(col_label(c));
            color_filters.push(obj);
        }
        if let Some(list) = f.multi_color_filters.get(&c) {
            let colors: Vec<JsonValue> = list.iter().copied().map(color_filter_json).collect();
            color_filters.push(json!({
                "col": col_label(c),
                "multi": colors,
            }));
        }
    }

    let mut top_keys: Vec<u32> = f.top_filters.keys().copied().collect();
    top_keys.sort_unstable();
    let top_filters: Vec<JsonValue> = top_keys
        .into_iter()
        .map(|c| {
            let tf = f.top_filters[&c];
            json!({
                "col": col_label(c),
                "top": tf.top,
                "count": tf.count,
                "percent": tf.percent,
            })
        })
        .collect();

    let mut dyn_keys: Vec<u32> = f.dynamic_filters.keys().copied().collect();
    dyn_keys.sort_unstable();
    let dynamic_filters: Vec<JsonValue> = dyn_keys
        .into_iter()
        .map(|c| {
            let df = f.dynamic_filters[&c];
            json!({
                "col": col_label(c),
                "kind": df.as_ooxml(),
            })
        })
        .collect();

    let mut obj = json!({
        "range": rect_a1(f.range),
        "allows_cols": allows_cols,
        "criteria": criteria,
        "color_filters": color_filters,
        "top_filters": top_filters,
        "dynamic_filters": dynamic_filters,
        "hidden_row_count": hidden_row_count,
    });
    if !f.date_groups.is_empty() {
        let mut dg_keys: Vec<u32> = f.date_groups.keys().copied().collect();
        dg_keys.sort_unstable();
        let dg: Vec<JsonValue> = dg_keys
            .into_iter()
            .map(|c| {
                json!({
                    "col": col_label(c),
                    "group_count": f.date_groups[&c].len(),
                })
            })
            .collect();
        obj["date_group_cols"] = json!(dg);
    }
    obj
}

const MAX_EMBEDDED_IMAGE_RESOLVES: usize = SHEET_OBJECT_LIST_LIMIT * 4;
/// Listing runs on the interface thread.
const EMBEDDED_IMAGE_BUDGET: std::time::Duration = std::time::Duration::from_millis(150);

/// Whether an image call has to calculate other cells to find its picture. A formula that is
/// the call itself is evaluated without the results on screen, whatever it depends on.
fn needs_calculation(formula: &str) -> bool {
    if !sheetcore::cell_images::is_direct_image_formula(formula) {
        return false;
    }
    let args = formula.split_once('(').map_or("", |(_, args)| args);
    let mut quoted = false;
    args.chars().any(|ch| {
        if ch == '"' {
            quoted = !quoted;
        }
        !quoted && !matches!(ch, '"' | ',' | ')' | ' ' | '.' | '-' | '0'..='9')
    })
}

struct EmbeddedImagesReport {
    items: Vec<JsonValue>,
    truncated: bool,
    candidate_count: usize,
}

fn count_hidden_in_row_range(hidden: &HiddenIndices, r1: u32, r2: u32) -> usize {
    if r1 > r2 || hidden.is_empty() {
        return 0;
    }
    let mut count = 0usize;
    for &(lo, hi) in hidden.intervals() {
        if hi < r1 {
            continue;
        }
        if lo > r2 {
            break;
        }
        count += (hi.min(r2) - lo.max(r1)) as usize + 1;
    }
    count
}

fn collect_embedded_images(wb: &Workbook, si: usize, sh: &Sheet) -> EmbeddedImagesReport {
    if !sh.has_formulas() {
        return EmbeddedImagesReport {
            items: Vec::new(),
            truncated: false,
            candidate_count: 0,
        };
    }
    let mut candidates: Vec<(u32, u32, Option<String>)> = Vec::new();
    for (cr, view) in sh.formula_cells() {
        if let Some(formula) = view.formula_cow()
            && calls_image_function(&formula)
        {
            if wb.is_formula_hidden(si, cr.row, cr.col) {
                candidates.push((cr.row, cr.col, None));
            } else {
                candidates.push((cr.row, cr.col, Some(formula.into_owned())));
            }
        }
    }
    if candidates.is_empty() {
        return EmbeddedImagesReport {
            items: Vec::new(),
            truncated: false,
            candidate_count: 0,
        };
    }
    candidates.sort_unstable_by_key(|&(r, c, _)| (r, c));
    let candidate_count = candidates.len();

    // Never evaluate formulas directly against live `wb` with `wb.path` intact.
    let scrubbed_snap = candidates.iter().any(|(_, _, f)| f.is_some()).then(|| {
        let mut snap = sheetcore::sync::calc_snapshot_workbook(wb);
        snap.path = None;
        snap
    });
    let mut resolver = scrubbed_snap.as_ref().map(ImageResolver::new);

    let mut embedded = Vec::new();
    let mut truncated = false;
    let mut resolve_attempts = 0usize;
    let started = std::time::Instant::now();
    for (r, c, formula_opt) in candidates {
        if embedded.len() >= SHEET_OBJECT_LIST_LIMIT {
            truncated = true;
            break;
        }
        let Some(formula) = formula_opt else {
            embedded.push(json!({
                "cell": cell_name(r, c),
                "hidden_formula": true,
            }));
            continue;
        };
        if resolve_attempts >= MAX_EMBEDDED_IMAGE_RESOLVES {
            truncated = true;
            break;
        }
        if needs_calculation(&formula) || started.elapsed() > EMBEDDED_IMAGE_BUDGET {
            embedded.push(json!({ "cell": cell_name(r, c), "unresolved": true }));
            continue;
        }
        resolve_attempts += 1;
        let Some(spec) = resolver
            .as_mut()
            .and_then(|res| res.resolve(si, r, c, &formula))
        else {
            continue;
        };
        let (raw_alt, width, height, ext) = if !spec.remote
            && let Some(asset) = wb.cell_images.get(&spec.source)
        {
            let alt = if asset.alt.is_empty() {
                spec.alt.clone()
            } else {
                asset.alt.clone()
            };
            (alt, asset.width, asset.height, asset.ext.clone())
        } else {
            (
                spec.alt.clone(),
                spec.width.map_or(0, |w| w.max(0.0).round() as u32),
                spec.height.map_or(0, |h| h.max(0.0).round() as u32),
                if spec.remote {
                    "remote".to_owned()
                } else {
                    String::new()
                },
            )
        };
        let safe_id =
            super::sheet_results::scrub_eval_preview_output(&spec.source, wb.path.as_deref());
        let safe_alt =
            super::sheet_results::scrub_eval_preview_output(&raw_alt, wb.path.as_deref());
        embedded.push(json!({
            "cell": cell_name(r, c),
            "id": safe_id,
            "alt": safe_alt,
            "width": width,
            "height": height,
            "ext": ext,
        }));
    }
    EmbeddedImagesReport {
        items: embedded,
        truncated,
        candidate_count,
    }
}

fn truncate_preview_text(text: String, max_chars: usize) -> String {
    if text.len() <= max_chars || text.chars().count() <= max_chars {
        text
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn sheet_meta_json(wb: &Workbook, sh: &Sheet) -> JsonValue {
    let visibility = match sh.visibility() {
        SheetVisibility::Visible => "visible",
        SheetVisibility::Hidden => "hidden",
        SheetVisibility::VeryHidden => "very_hidden",
    };
    let protected = sh.protection.as_ref().is_some_and(|p| p.sheet);
    let mut page_setup = json!({
        "landscape": sh.page.landscape,
        "paper": sh.page.paper,
        "scale": sh.page.scale,
        "fit_to_page": sh.page.fit_to_page,
        "fit_width": sh.page.fit_width,
        "fit_height": sh.page.fit_height,
        "header": sh.page.header,
        "footer": sh.page.footer,
    });
    if let Some(pa) = sh.page.print_area {
        page_setup["print_area"] = json!(rect_a1(pa));
    }
    if let Some((r1, r2)) = sh.page.title_rows {
        page_setup["title_rows"] = json!([r1 + 1, r2 + 1]);
    }
    if let Some((c1, c2)) = sh.page.title_cols {
        page_setup["title_cols"] = json!([col_label(c1), col_label(c2)]);
    }
    if sh.page.watermark.is_active() {
        page_setup["watermark"] = json!({
            "text": sh.page.watermark.text,
            "font_size": sh.page.watermark.font_size,
            "angle_deg": sh.page.watermark.angle_deg,
            "color_hex": rgb_hex(sh.page.watermark.color),
            "opacity": sh.page.watermark.opacity,
            "tiled": sh.page.watermark.tiled,
        });
    }
    let mut meta = json!({
        "visibility": visibility,
        "zoom_scale": sh.zoom_scale,
        "show_gridlines": sh.show_gridlines,
        "show_headings": sh.show_headings,
        "protected": protected,
        "protected_ranges_count": sh.protected_ranges.len(),
        "hidden_rows_filter_count": sh.hidden_rows.len(),
        "hidden_rows_user_count": sh.hidden_rows_user.len(),
        "hidden_cols_count": sh.hidden_cols.len(),
        "row_outline_count": sh.row_levels.len(),
        "col_outline_count": sh.col_levels.len(),
        "page_setup": page_setup,
        "calc": {
            "manual": wb.calc_manual,
            "iterate": wb.calc_iterate,
            "date_1904": wb.date_system.is_1904(),
            "precision_as_displayed": wb.precision_as_displayed,
        },
        "external_links_count": wb.links.len(),
        "audit_commits_count": wb.audit.log.as_ref().map_or(0, |log| log.commits.len()),
    });
    if let Some(rgb) = sh.tab_color {
        meta["tab_color_hex"] = json!(rgb_hex(rgb));
    }
    if let Some((fr, fc)) = sh.freeze
        && (fr > 0 || fc > 0)
    {
        meta["freeze"] = json!({"rows": fr, "cols": fc});
    }
    if let Some(prot) = sh.protection.as_ref().filter(|p| p.sheet) {
        meta["protection_perms"] = json!({
            "select_locked": prot.perms.select_locked,
            "select_unlocked": prot.perms.select_unlocked,
            "format_cells": prot.perms.format_cells,
            "format_columns": prot.perms.format_columns,
            "format_rows": prot.perms.format_rows,
            "insert_columns": prot.perms.insert_columns,
            "insert_rows": prot.perms.insert_rows,
            "delete_columns": prot.perms.delete_columns,
            "delete_rows": prot.perms.delete_rows,
            "insert_links": prot.perms.insert_links,
            "sort": prot.perms.sort,
            "auto_filter": prot.perms.auto_filter,
            "pivot_tables": prot.perms.pivot_tables,
            "edit_objects": prot.perms.edit_objects,
            "edit_scenarios": prot.perms.edit_scenarios,
        });
    }
    meta
}

/// Inspect non-cell objects and metadata on sheet `si` of `wb`.
///
/// When `kinds` is `None` (or empty), all compact sections are returned. Each list section is
/// capped (`SHEET_OBJECT_LIST_LIMIT = 200`, `SHEET_RICH_CELLS_LIMIT = 100`) and emits a matching
/// `<section>_total` key whenever truncated.
pub(super) fn inspect_sheet_objects(
    wb: &Workbook,
    si: usize,
    kinds: Option<&[String]>,
) -> JsonValue {
    let Some(sh) = wb.sheets.get(si) else {
        return json!({"ok": false, "error": "未找到指定工作表"});
    };
    let (selected, unknown) = resolve_requested_kinds(kinds);
    let mut out = serde_json::Map::new();
    out.insert("ok".into(), json!(true));
    out.insert("sheet".into(), json!(sh.name));
    if !unknown.is_empty() {
        out.insert("unknown_kinds".into(), json!(unknown));
    }

    for section in selected {
        match section {
            "merges" => {
                let all = sh.merges();
                let items: Vec<String> = all
                    .iter()
                    .take(SHEET_OBJECT_LIST_LIMIT)
                    .map(|&r| rect_a1(r))
                    .collect();
                out.insert("merges".into(), json!(items));
                if all.len() > SHEET_OBJECT_LIST_LIMIT {
                    out.insert("merges_total".into(), json!(all.len()));
                }
            }
            "charts" => {
                let total = sh.charts.len();
                let items: Vec<JsonValue> = sh
                    .charts
                    .iter()
                    .take(SHEET_OBJECT_LIST_LIMIT)
                    .map(|ch| {
                        let mut obj = json!({
                            "uid": ch.uid.raw(),
                            "title": ch.title,
                            "kind": ch.kind.ext_code(),
                            "anchor": rect_a1(ch.anchor),
                            "series_count": ch.series.len(),
                            "legend": ch.legend,
                        });
                        if !ch.subtitle.is_empty() {
                            obj["subtitle"] = json!(ch.subtitle);
                        }
                        if !ch.source_range.is_empty() {
                            obj["source_range"] = json!(ch.source_range);
                        }
                        if !ch.pivot_source.is_empty() {
                            obj["pivot_source"] = json!(ch.pivot_source);
                        }
                        obj
                    })
                    .collect();
                out.insert("charts".into(), json!(items));
                if total > SHEET_OBJECT_LIST_LIMIT {
                    out.insert("charts_total".into(), json!(total));
                }
            }
            "pivots" => {
                let mut items: Vec<JsonValue> = Vec::new();
                let mut total = 0usize;
                for p in wb.pivots.iter().filter(|p| p.target_sheet == si) {
                    total += 1;
                    if items.len() < SHEET_OBJECT_LIST_LIMIT {
                        items.push(pivot_model_json(wb, p));
                    }
                }
                for ep in wb
                    .external_pivots
                    .iter()
                    .filter(|ep| ep.sheet_id == sh.identity)
                {
                    total += 1;
                    if items.len() < SHEET_OBJECT_LIST_LIMIT {
                        items.push(external_pivot_json(ep));
                    }
                }
                out.insert("pivots".into(), json!(items));
                if total > SHEET_OBJECT_LIST_LIMIT {
                    out.insert("pivots_total".into(), json!(total));
                }
            }
            "tables" => {
                let total = sh.tables.len();
                let items: Vec<JsonValue> = sh
                    .tables
                    .iter()
                    .take(SHEET_OBJECT_LIST_LIMIT)
                    .map(|t| {
                        json!({
                            "name": t.name,
                            "display": t.display,
                            "range": rect_a1(t.range),
                            "columns": t.columns,
                            "header_row": t.header_row,
                            "totals_row": t.totals_row,
                            "style_name": t.style_name,
                            "has_filter": t.filter.is_some(),
                        })
                    })
                    .collect();
                out.insert("tables".into(), json!(items));
                if total > SHEET_OBJECT_LIST_LIMIT {
                    out.insert("tables_total".into(), json!(total));
                }
            }
            "conditional_formats" => {
                let total = sh.cf.blocks.len();
                let items: Vec<JsonValue> = sh
                    .cf
                    .blocks
                    .iter()
                    .take(SHEET_OBJECT_LIST_LIMIT)
                    .map(|block| {
                        let ranges: Vec<String> = block.ranges.iter().map(|&r| rect_a1(r)).collect();
                        let rules: Vec<JsonValue> = block
                            .rules
                            .iter()
                            .map(|rule| {
                                json!({
                                    "kind": cf_kind_tag(&rule.kind),
                                    "detail": rule.kind.describe(),
                                    "priority": rule.priority,
                                    "stop": rule.stop,
                                })
                            })
                            .collect();
                        json!({
                            "ranges": ranges,
                            "rules": rules,
                        })
                    })
                    .collect();
                out.insert("conditional_formats".into(), json!(items));
                if total > SHEET_OBJECT_LIST_LIMIT {
                    out.insert("conditional_formats_total".into(), json!(total));
                }
            }
            "validations" => {
                let total = sh.dv.len();
                let items: Vec<JsonValue> = sh
                    .dv
                    .iter()
                    .take(SHEET_OBJECT_LIST_LIMIT)
                    .map(|dv| {
                        let ranges: Vec<String> = dv.ranges.iter().map(|&r| rect_a1(r)).collect();
                        let mut obj = json!({
                            "ranges": ranges,
                            "kind": dv.kind.to_xml(),
                            "operator": dv.op.to_xml(),
                            "formula1": dv.f1,
                            "formula2": dv.f2,
                            "allow_blank": dv.allow_blank,
                            "multi_select": dv.multi_select,
                            "show_dropdown": dv.show_dropdown,
                            "pill_style": dv.pill_style,
                            "error_style": dv.error_style.to_xml(),
                        });
                        if !dv.prompt_title.is_empty() {
                            obj["prompt_title"] = json!(dv.prompt_title);
                        }
                        if !dv.prompt_msg.is_empty() {
                            obj["prompt_msg"] = json!(dv.prompt_msg);
                        }
                        if !dv.error_title.is_empty() {
                            obj["error_title"] = json!(dv.error_title);
                        }
                        if !dv.error_msg.is_empty() {
                            obj["error_msg"] = json!(dv.error_msg);
                        }
                        obj
                    })
                    .collect();
                out.insert("validations".into(), json!(items));
                if total > SHEET_OBJECT_LIST_LIMIT {
                    out.insert("validations_total".into(), json!(total));
                }
            }
            "filters" => {
                let mut filter_json = match sh.filter.as_ref() {
                    Some(f) => serialize_filter(
                        f,
                        count_hidden_in_row_range(&sh.hidden_rows, f.range.0, f.range.2),
                    ),
                    None => json!({
                        "range": JsonValue::Null,
                        "allows_cols": [],
                        "criteria": [],
                        "color_filters": [],
                        "top_filters": [],
                        "dynamic_filters": [],
                        "hidden_row_count": sh.hidden_rows.len(),
                    }),
                };
                let table_filters: Vec<JsonValue> = sh
                    .tables
                    .iter()
                    .filter_map(|t| {
                        let f = t.filter.as_deref()?;
                        let hidden_in_table =
                            count_hidden_in_row_range(&sh.hidden_rows, f.range.0, f.range.2);
                        let mut tf = serialize_filter(f, hidden_in_table);
                        tf["table"] = json!(t.name);
                        Some(tf)
                    })
                    .take(SHEET_OBJECT_LIST_LIMIT)
                    .collect();
                if !table_filters.is_empty() {
                    filter_json["table_filters"] = json!(table_filters);
                }
                out.insert("filters".into(), filter_json);
            }
            "images" => {
                let floating_total = sh.pictures.len();
                let floating: Vec<JsonValue> = sh
                    .pictures
                    .iter()
                    .enumerate()
                    .take(SHEET_OBJECT_LIST_LIMIT)
                    .map(|(index, pic)| {
                        let placement = match pic.placement {
                            PicturePlacement::TwoCell { edit_as } => match edit_as {
                                AnchorEditAs::TwoCell => "two_cell",
                                AnchorEditAs::OneCell => "two_cell_move_only",
                                AnchorEditAs::Absolute => "two_cell_absolute",
                            },
                            PicturePlacement::OneCell { .. } => "one_cell",
                            PicturePlacement::Absolute { .. } => "absolute",
                        };
                        json!({
                            "index": index,
                            "name": pic.name,
                            "anchor": rect_a1(pic.rect),
                            "placement": placement,
                            "rot_deg": pic.rot_deg,
                            "ext": pic.ext,
                        })
                    })
                    .collect();
                let emb = collect_embedded_images(wb, si, sh);
                let mut img_obj = json!({
                    "floating": floating,
                    "embedded": emb.items,
                });
                if floating_total > SHEET_OBJECT_LIST_LIMIT {
                    img_obj["floating_total"] = json!(floating_total);
                }
                if emb.truncated {
                    img_obj["embedded_truncated"] = json!(true);
                    img_obj["embedded_candidates"] = json!(emb.candidate_count);
                }
                out.insert("images".into(), img_obj);
            }
            "shapes" => {
                let total = sh.textboxes.len();
                let items: Vec<JsonValue> = sh
                    .textboxes
                    .iter()
                    .take(SHEET_OBJECT_LIST_LIMIT)
                    .map(|tb| {
                        let anchor = rect_a1(super::ai_objects_ops::shape_cells(tb));
                        let mut obj = json!({
                            "id": tb.id,
                            "name": tb.name,
                            "kind": tb.kind.prst_geom(),
                            "anchor": anchor,
                            "text": tb.text,
                            "rot_deg": tb.rot_deg,
                        });
                        if let Some(fill) = tb.fill {
                            obj["fill_hex"] = json!(rgb_hex(fill));
                        }
                        if let Some(line) = tb.line {
                            obj["line_hex"] = json!(rgb_hex(line));
                        }
                        obj
                    })
                    .collect();
                out.insert("shapes".into(), json!(items));
                if total > SHEET_OBJECT_LIST_LIMIT {
                    out.insert("shapes_total".into(), json!(total));
                }
            }
            "sparklines" => {
                let total = sh.sparklines.len();
                let items: Vec<JsonValue> = sh
                    .sparklines
                    .iter()
                    .take(SHEET_OBJECT_LIST_LIMIT)
                    .map(|sp| {
                        let kind = match sp.kind {
                            SparkKind::Line => "line",
                            SparkKind::Column => "column",
                            SparkKind::WinLoss => "win_loss",
                        };
                        let mut obj = json!({
                            "cell": cell_name(sp.r, sp.c),
                            "source_range": rect_a1(sp.rect),
                            "kind": kind,
                            "color_hex": rgb_hex(sp.color),
                        });
                        if let Some(src_sh) = sp.source_sheet.as_deref() {
                            obj["source_sheet"] = json!(src_sh);
                        }
                        obj
                    })
                    .collect();
                out.insert("sparklines".into(), json!(items));
                if total > SHEET_OBJECT_LIST_LIMIT {
                    out.insert("sparklines_total".into(), json!(total));
                }
            }
            "hyperlinks" => {
                let mut entries: Vec<((u32, u32), &sheetcore::hyperlinks::Hyperlink)> =
                    sh.hyperlinks.iter().map(|(&pos, link)| (pos, link)).collect();
                entries.sort_unstable_by_key(|&(pos, _)| pos);
                let total = entries.len();
                let items: Vec<JsonValue> = entries
                    .into_iter()
                    .take(SHEET_OBJECT_LIST_LIMIT)
                    .map(|((r, c), link)| {
                        let mut obj = json!({
                            "cell": cell_name(r, c),
                            "target": link.target,
                            "location": link.location,
                            "tooltip": link.tooltip,
                            "external": link.external,
                        });
                        if link.span != (0, 0) {
                            obj["range"] = json!(rect_a1(link.rect((r, c))));
                        }
                        obj
                    })
                    .collect();
                out.insert("hyperlinks".into(), json!(items));
                if total > SHEET_OBJECT_LIST_LIMIT {
                    out.insert("hyperlinks_total".into(), json!(total));
                }
            }
            "rich_cells" => {
                let mut entries: Vec<((u32, u32), &[sheetcore::richtext::RichRun])> = sh
                    .rich
                    .iter()
                    .filter(|(_, runs)| !runs.is_empty())
                    .map(|(&pos, runs)| (pos, runs.as_slice()))
                    .collect();
                entries.sort_unstable_by_key(|&(pos, _)| pos);
                let total = entries.len();
                let items: Vec<JsonValue> = entries
                    .into_iter()
                    .take(SHEET_RICH_CELLS_LIMIT)
                    .map(|((r, c), runs)| {
                        json!({
                            "cell": cell_name(r, c),
                            "text": truncate_preview_text(runs_text(runs), 256),
                            "run_count": runs.len(),
                        })
                    })
                    .collect();
                out.insert("rich_cells".into(), json!(items));
                if total > SHEET_RICH_CELLS_LIMIT {
                    out.insert("rich_cells_total".into(), json!(total));
                }
            }
            "defined_names" => {
                let visible: Vec<&(String, Option<usize>, String)> = wb
                    .names
                    .iter()
                    .filter(|(name, scope, _)| !wb.is_name_hidden(name, *scope))
                    .collect();
                let total = visible.len();
                let items: Vec<JsonValue> = visible
                    .into_iter()
                    .take(SHEET_OBJECT_LIST_LIMIT)
                    .map(|(name, scope, formula)| {
                        let mut obj = json!({
                            "name": name,
                            "formula": formula,
                        });
                        if let Some(scope_si) = scope
                            && let Some(scope_sh) = wb.sheets.get(*scope_si)
                        {
                            obj["scope_sheet"] = json!(scope_sh.name);
                        }
                        obj
                    })
                    .collect();
                out.insert("defined_names".into(), json!(items));
                if total > SHEET_OBJECT_LIST_LIMIT {
                    out.insert("defined_names_total".into(), json!(total));
                }
            }
            "sheet_meta" => {
                out.insert("sheet_meta".into(), sheet_meta_json(wb, sh));
            }
            _ => {}
        }
    }

    JsonValue::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::cell_images::CellImage;
    use sheetcore::cf::{CfBlock, CfOp, CfRule};
    use sheetcore::charts::{Chart, ChartKind};
    use sheetcore::dv::{DataValidation, DvKind, DvOp, DvStyle};
    use sheetcore::hyperlinks::Hyperlink;
    use sheetcore::model::{Cell, Value};
    use sheetcore::pic::Picture;
    use sheetcore::pivot::Agg;
    use sheetcore::pivot_multi::{AxisField, FilterField, PivotLayout, PivotSpec2, ShowAs, ValueField};
    use sheetcore::protection::{ProtPerms, SheetProtection};
    use sheetcore::richtext::RichRun;
    use sheetcore::sort_filter::{CmpOp, Criterion, DynamicFilter, TopFilter};
    use sheetcore::sparkline::Sparkline;
    use sheetcore::table::Table;
    use sheetcore::textbox::{ShapeKind, TextBox};
    use std::collections::HashSet;
    use std::sync::Arc;

    #[test]
    fn inspect_sheet_objects_covers_all_sections_and_respects_kinds_and_hidden_names() {
        let mut wb = Workbook::new_blank();
        wb.calc_manual = true;
        wb.calc_iterate = true;
        wb.precision_as_displayed = true;
        wb.names.push(("TaxRate".into(), None, "=0.13".into()));
        wb.names.push(("LocalCap".into(), Some(0), "=100".into()));
        wb.names.push(("_xlnm._FilterDatabase".into(), Some(0), "Sheet1!$A$1:$C$5".into()));
        wb.hidden_names
            .insert(("_xlnm._filterdatabase".into(), Some(0)));
        wb.cell_images.insert(
            "ID_PHOTO_1".into(),
            CellImage {
                data: Arc::new(vec![0x89, 0x50, 0x4E, 0x47]),
                ext: "png".into(),
                alt: "合同扫描件".into(),
                width: 320,
                height: 240,
            },
        );

        let sheet_id = wb.sheet(0).identity;
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("部门".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            sh.set(
                1,
                4,
                Cell {
                    value: Value::Text("合同扫描件".into()),
                    formula: Some("=DISPIMG(\"ID_PHOTO_1\",1)".into()),
                },
            );
            sh.merges.merge_range(0, 0, 1, 2);

            let mut chart = Chart::default();
            chart.title = "月度营收".into();
            chart.subtitle = "单位：万元".into();
            chart.kind = ChartKind::Waterfall;
            chart.anchor = (2, 5, 14, 11);
            chart.source_range = "Sheet1!$A$1:$B$5".into();
            sh.charts.push(chart);

            let mut table = Table::default();
            table.name = "SalesTbl".into();
            table.display = "SalesTbl".into();
            table.range = (0, 0, 10, 2);
            table.columns = vec!["部门".into(), "金额".into(), "备注".into()];
            table.totals_row = true;
            table.filter = Some(Box::new(Filter {
                range: (0, 0, 9, 2),
                top_filters: [(1, TopFilter { top: true, count: 5, percent: false })]
                    .into_iter()
                    .collect(),
                ..Default::default()
            }));
            sh.tables.push(table);

            sh.cf.blocks.push(CfBlock {
                ranges: vec![(1, 1, 10, 1)],
                rules: vec![CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "100".into(),
                        b: String::new(),
                        dxf: 0,
                    },
                    stop: true,
                    priority: 1,
                }],
                pivot: false,
            });

            sh.dv.push(DataValidation {
                ranges: vec![(1, 0, 10, 0)],
                kind: DvKind::List,
                op: DvOp::Between,
                f1: "\"华东,华南\"".into(),
                f2: String::new(),
                allow_blank: true,
                show_dropdown: true,
                multi_select: true,
                pill_style: true,
                option_colors: Vec::new(),
                cascade_clear: false,
                error_style: DvStyle::Warning,
                show_error: true,
                show_prompt: true,
                error_title: "输入警告".into(),
                error_msg: "请从列表选择".into(),
                prompt_title: "区域".into(),
                prompt_msg: "可多选".into(),
            });

            let mut allows = sheetcore::model::CellMetadata::new();
            allows.insert(0, HashSet::from(["华东".to_owned()]));
            sh.filter = Some(Filter {
                range: (0, 0, 10, 2),
                allows,
                criteria: [(1, Criterion::new(CmpOp::Gt, "50"))].into_iter().collect(),
                date_groups: Default::default(),
                color_filters: [(0, ColorFilter::Fill(Some([0xFF, 0xEE, 0x00])))]
                    .into_iter()
                    .collect(),
                multi_color_filters: Default::default(),
                top_filters: Default::default(),
                dynamic_filters: [(2, DynamicFilter::ThisMonth)].into_iter().collect(),
            });
            sh.hidden_rows = HiddenIndices::from_intervals([(3, 4)]);
            sh.hidden_rows_user = HiddenIndices::from_intervals([(7, 7)]);
            sh.hidden_cols = HiddenIndices::from_intervals([(5, 5)]);
            sh.row_levels.insert(1, 1);
            sh.col_levels.insert(2, 1);

            sh.pictures.push(Picture {
                rect: (3, 3, 8, 6),
                off: [0; 4],
                placement: PicturePlacement::OneCell {
                    width_emu: 952500,
                    height_emu: 952500,
                },
                part: "xl/media/image1.png".into(),
                data: None,
                ext: "png".into(),
                name: "签章图".into(),
                rot_deg: 15.0,
                flip_h: false,
                flip_v: false,
                crop: [0.0; 4],
            });

            let mut tb = TextBox::default();
            tb.from = (2, 0, 4, 0);
            tb.to = (5, 0, 7, 0);
            tb.id = 12;
            tb.name = "批注框".into();
            tb.kind = ShapeKind::RoundedRect;
            tb.text = "审阅通过".into();
            tb.fill = Some([0xFF, 0xFA, 0xCD]);
            tb.line = Some([0x33, 0x66, 0x99]);
            tb.rot_deg = 5.0;
            sh.textboxes.push(tb);

            sh.sparklines.push(Sparkline {
                r: 1,
                c: 3,
                source_sheet: Some("Sheet1".into()),
                rect: (1, 1, 1, 2),
                kind: SparkKind::Column,
                color: [0x11, 0x88, 0x44],
                ..Default::default()
            });

            sh.hyperlinks.insert(
                (0, 2),
                Hyperlink {
                    target: "https://example.org".into(),
                    location: String::new(),
                    tooltip: "官网".into(),
                    external: true,
                    span: (0, 0),
                    attributes: Vec::new(),
                },
            );

            sh.rich.insert(
                (0, 0),
                vec![RichRun::plain("主"), RichRun::plain("标题")],
            );

            sh.tab_color = Some([0x22, 0x77, 0xCC]);
            sh.freeze = Some((1, 2));
            sh.zoom_scale = 125;
            sh.show_gridlines = false;
            sh.protection = Some(SheetProtection {
                perms: ProtPerms {
                    sort: true,
                    auto_filter: true,
                    ..ProtPerms::select_only()
                },
                ..Default::default()
            });
            sh.page.landscape = true;
            sh.page.print_area = Some((0, 0, 20, 5));
            sh.page.title_rows = Some((0, 1));
            sh.page.title_cols = Some((0, 0));
            sh.page.watermark.text = "内部机密".into();
        }

        let spec = PivotSpec2 {
            source: (0, 0, 10, 1),
            rows: vec![AxisField::plain(0)],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: Some("金额合计".into()),
                show_as: ShowAs::PercentOfTotal,
                base: None,
            }],
            filters: vec![FilterField {
                col: 0,
                keep: vec!["华东".into()],
            }],
            layout: PivotLayout::default(),
        };
        wb.pivots.push(PivotTableModel::new(
            "Pivot1".into(),
            "Sheet1".into(),
            Some(sheet_id),
            0,
            (0, 7),
            spec,
        ));
        wb.external_pivots.push(ExternalPivot::stub_for_test(
            sheet_id,
            "ExtPivot1".into(),
            "xl/pivotTables/pivotTable2.xml".into(),
            (12, 7, 16, 9),
        ));

        let full = inspect_sheet_objects(&wb, 0, None);
        assert_eq!(full["ok"], true);
        assert_eq!(full["merges"], json!(["A1:C2"]));
        assert_eq!(full["charts"][0]["kind"], "waterfall");
        assert_eq!(full["charts"][0]["subtitle"], "单位：万元");
        assert_eq!(full["pivots"].as_array().unwrap().len(), 2);
        assert_eq!(full["pivots"][0]["name"], "Pivot1");
        assert_eq!(full["pivots"][0]["rows"][0]["name"], "部门");
        assert_eq!(full["pivots"][0]["values"][0]["show_as"], "percentOfTotal");
        assert_eq!(full["pivots"][1]["external"], true);
        assert_eq!(full["tables"][0]["name"], "SalesTbl");
        assert_eq!(full["tables"][0]["has_filter"], true);
        assert_eq!(full["conditional_formats"][0]["rules"][0]["kind"], "cell_is");
        assert_eq!(full["validations"][0]["kind"], "list");
        assert_eq!(full["validations"][0]["multi_select"], true);
        assert_eq!(full["validations"][0]["prompt_title"], "区域");
        assert_eq!(full["filters"]["hidden_row_count"], 2);
        assert_eq!(full["filters"]["table_filters"][0]["table"], "SalesTbl");
        assert_eq!(full["images"]["floating"][0]["placement"], "one_cell");
        assert_eq!(full["images"]["embedded"][0]["cell"], "E2");
        assert_eq!(full["images"]["embedded"][0]["id"], "ID_PHOTO_1");
        assert_eq!(full["images"]["embedded"][0]["width"], 320);
        // from=(col 2, row 4), to=(col 5, row 7) at offset 0: it ends on the edge before F8.
        assert_eq!(full["shapes"][0]["anchor"], "C5:E7");
        assert_eq!(full["shapes"][0]["kind"], "roundRect");
        assert_eq!(full["shapes"][0]["fill_hex"], "#FFFACD");
        assert_eq!(full["sparklines"][0]["cell"], "D2");
        assert_eq!(full["sparklines"][0]["kind"], "column");
        assert_eq!(full["hyperlinks"][0]["cell"], "C1");
        assert_eq!(full["rich_cells"][0]["text"], "主标题");
        assert_eq!(full["rich_cells"][0]["run_count"], 2);
        // Hidden name excluded
        assert_eq!(full["defined_names"].as_array().unwrap().len(), 2);
        assert_eq!(full["defined_names"][0]["name"], "TaxRate");
        assert_eq!(full["defined_names"][1]["scope_sheet"], "Sheet1");
        assert_eq!(full["sheet_meta"]["visibility"], "visible");
        assert_eq!(full["sheet_meta"]["tab_color_hex"], "#2277CC");
        assert_eq!(full["sheet_meta"]["freeze"], json!({"rows": 1, "cols": 2}));
        assert_eq!(full["sheet_meta"]["protected"], true);
        assert_eq!(full["sheet_meta"]["protection_perms"]["sort"], true);
        assert_eq!(full["sheet_meta"]["hidden_rows_filter_count"], 2);
        assert_eq!(full["sheet_meta"]["hidden_rows_user_count"], 1);
        assert_eq!(full["sheet_meta"]["hidden_cols_count"], 1);
        assert_eq!(full["sheet_meta"]["page_setup"]["print_area"], "A1:F21");
        assert_eq!(full["sheet_meta"]["page_setup"]["title_rows"], json!([1, 2]));
        assert_eq!(full["sheet_meta"]["page_setup"]["watermark"]["text"], "内部机密");
        assert_eq!(full["sheet_meta"]["calc"]["manual"], true);

        // Filtered kinds only emit requested sections.
        let filtered = inspect_sheet_objects(&wb, 0, Some(&["charts".into(), "merges".into()]));
        assert_eq!(filtered["ok"], true);
        assert!(filtered.get("charts").is_some());
        assert!(filtered.get("merges").is_some());
        assert!(filtered.get("pivots").is_none());
        assert!(filtered.get("sheet_meta").is_none());
    }

    #[test]
    fn inspect_sheet_objects_caps_large_lists_with_total_counts() {
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            for r in 0..210u32 {
                sh.merges.merge_range(r, 0, r, 1);
            }
            for r in 0..105u32 {
                sh.rich.insert((r, 3), vec![RichRun::plain("hi")]);
            }
        }
        let res = inspect_sheet_objects(&wb, 0, Some(&["merges".into(), "rich_cells".into()]));
        assert_eq!(res["merges"].as_array().unwrap().len(), SHEET_OBJECT_LIST_LIMIT);
        assert_eq!(res["merges_total"], 210);
        assert_eq!(res["rich_cells"].as_array().unwrap().len(), SHEET_RICH_CELLS_LIMIT);
        assert_eq!(res["rich_cells_total"], 105);
    }

    #[test]
    fn inspect_sheet_objects_redacts_hidden_embedded_images_scrubs_paths_and_scopes_table_hidden_rows()
    {
        let mut wb = Workbook::new_blank();
        wb.path = Some(std::path::PathBuf::from(
            r"C:\Users\secret_alice\Documents\Finance\ledger.xlsx",
        ));
        wb.names.push(("solver_opt".into(), Some(0), "=1".into()));
        wb.names.push(("ÉtéHidden".into(), None, "=42".into()));
        wb.mark_name_hidden("ÉtéHidden", None);
        wb.names.push(("VisibleRate".into(), None, "=0.05".into()));
        wb.cell_images.insert(
            "SECRET_IMG".into(),
            CellImage {
                data: Arc::new(vec![1, 2, 3]),
                ext: "png".into(),
                alt: "机密图片".into(),
                width: 64,
                height: 64,
            },
        );
        let hidden_sid = wb.styles.intern(sheetcore::style::CellStyle {
            hidden: true,
            ..Default::default()
        });
        {
            let sh = wb.sheet_mut(0);
            sh.protection = Some(SheetProtection::default());
            sh.set(
                0,
                0,
                Cell {
                    value: Value::Text("机密图片".into()),
                    formula: Some("=DISPIMG(\"SECRET_IMG\",1)".into()),
                },
            );
            sh.set_style(0, 0, hidden_sid);
            // Visible IMAGE formula referencing INFO("directory") must not leak wb.path.
            sh.set(
                1,
                0,
                Cell {
                    value: Value::Text("图片".into()),
                    formula: Some(r#"=IMAGE("https://example.com/p.png", INFO("directory"))"#.into()),
                },
            );
            // Table 1 covers rows 0..=5 (intersects hidden rows 2..=3), Table 2 covers rows 20..=25 (0 hidden).
            let mut t1 = Table::default();
            t1.name = "Tbl1".into();
            t1.range = (0, 0, 5, 1);
            t1.filter = Some(Box::new(Filter {
                range: (0, 0, 5, 1),
                ..Default::default()
            }));
            let mut t2 = Table::default();
            t2.name = "Tbl2".into();
            t2.range = (20, 0, 25, 1);
            t2.filter = Some(Box::new(Filter {
                range: (20, 0, 25, 1),
                ..Default::default()
            }));
            sh.tables.push(t1);
            sh.tables.push(t2);
            sh.hidden_rows = HiddenIndices::from_intervals([(2, 3)]);
        }

        let res = inspect_sheet_objects(
            &wb,
            0,
            Some(&["images".into(), "defined_names".into(), "filters".into()]),
        );
        let embedded = res["images"]["embedded"].as_array().unwrap();
        assert_eq!(embedded.len(), 2);
        assert_eq!(embedded[0], json!({"cell": "A1", "hidden_formula": true}));
        assert!(!res.to_string().contains("SECRET_IMG"));
        assert!(!res.to_string().contains("secret_alice"));
        assert!(!res.to_string().contains("ledger.xlsx"));

        // Solver hidden name & non-ASCII hidden name are both excluded via wb.is_name_hidden.
        let names = res["defined_names"].as_array().unwrap();
        assert_eq!(names.len(), 1);
        assert_eq!(names[0]["name"], "VisibleRate");

        // Table filter hidden_row_count is scoped per table range.
        let tfs = res["filters"]["table_filters"].as_array().unwrap();
        assert_eq!(tfs[0]["table"], "Tbl1");
        assert_eq!(tfs[0]["hidden_row_count"], 2);
        assert_eq!(tfs[1]["table"], "Tbl2");
        assert_eq!(tfs[1]["hidden_row_count"], 0);
    }

    #[test]
    fn inspect_sheet_objects_caps_embedded_image_resolution_at_list_limit() {
        let mut wb = Workbook::new_blank();
        wb.cell_images.insert(
            "ID_1".into(),
            CellImage {
                data: Arc::new(vec![1]),
                ext: "png".into(),
                alt: "img".into(),
                width: 10,
                height: 10,
            },
        );
        {
            let sh = wb.sheet_mut(0);
            for r in 0..(SHEET_OBJECT_LIST_LIMIT as u32 + 5) {
                sh.set(
                    r,
                    0,
                    Cell {
                        value: Value::Text("img".into()),
                        formula: Some("=DISPIMG(\"ID_1\",1)".into()),
                    },
                );
            }
        }
        let res = inspect_sheet_objects(&wb, 0, Some(&["images".into()]));
        assert_eq!(
            res["images"]["embedded"].as_array().unwrap().len(),
            SHEET_OBJECT_LIST_LIMIT
        );
        assert_eq!(res["images"]["embedded_truncated"], true);
        assert_eq!(
            res["images"]["embedded_candidates"],
            SHEET_OBJECT_LIST_LIMIT + 5
        );
    }
}
