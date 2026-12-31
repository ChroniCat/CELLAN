use super::*;
use sheetcore::formula::ErrKind;
use sheetcore::layout::HiddenIndices;
use sheetcore::model::{DateSystem, Sheet};
use sheetcore::style::{format_cell_display, format_cell_value_display, StyleTable};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) const SAMPLE_ROWS: u32 = 4_000;
const UNIQUE_LIMIT: usize = 1_000;

/// Exact cell rectangle actually scanned by [`compute`], including any header row.
pub(super) fn sampled_rect(rect: (u32, u32, u32, u32), exact: bool, header: bool) -> (u32, u32, u32, u32) {
    let (r1, c1, r2, c2) = rect;
    let first = r1.saturating_add(u32::from(header));
    let last = if exact {
        r2
    } else {
        r2.min(first.saturating_add(SAMPLE_ROWS - 1))
    };
    (r1, c1, last.max(r1), c2)
}

fn truncate_sample(text: String) -> String {
    if text.len() <= 96 || text.chars().count() <= 96 {
        text
    } else {
        text.chars().take(96).collect()
    }
}

/// Exact number of distinct hidden rows in `[lo, hi]` across both filter-hidden and user-hidden sets.
fn count_hidden_rows_in_range(a: &HiddenIndices, b: &HiddenIndices, lo: u32, hi: u32) -> u32 {
    if lo > hi || (a.is_empty() && b.is_empty()) {
        return 0;
    }
    let mut spans: Vec<(u32, u32)> = Vec::new();
    for src in [a.intervals(), b.intervals()] {
        for &(l, r) in src {
            if r < lo {
                continue;
            }
            if l > hi {
                break;
            }
            spans.push((l.max(lo), r.min(hi)));
        }
    }
    if spans.is_empty() {
        return 0;
    }
    spans.sort_unstable_by_key(|&(l, _)| l);
    let mut total = 0u32;
    let mut cur = spans[0];
    for (l, r) in spans.into_iter().skip(1) {
        if l <= cur.1.saturating_add(1) {
            cur.1 = cur.1.max(r);
        } else {
            total = total.saturating_add(cur.1 - cur.0 + 1);
            cur = (l, r);
        }
    }
    total.saturating_add(cur.1 - cur.0 + 1)
}

#[derive(PartialEq, Eq, Hash)]
enum UniqueKey {
    Num(u64),
    Bool(bool),
    Err(ErrKind),
    Text(String),
}

#[derive(Default)]
struct Column {
    numbers: u32,
    dates: u32,
    texts: u32,
    booleans: u32,
    errors: u32,
    error_counts: BTreeMap<String, u32>,
    formulas: u32,
    min: Option<f64>,
    max: Option<f64>,
    sum: f64,
    correction: f64,
    samples: Vec<String>,
    unique: std::collections::HashSet<UniqueKey>,
    unique_truncated: bool,
}

pub(super) fn compute(
    sheet: &Sheet,
    styles: &StyleTable,
    date_system: DateSystem,
    args: &JsonValue,
    cancel: &AtomicBool,
) -> Result<JsonValue, String> {
    let (r1, c1, r2, c2) = args["range"]
        .as_str()
        .and_then(checked_ai_range)
        .ok_or("需要指定有效的 range")?;
    if c2 - c1 >= 64 {
        return Err("一次列统计最多返回 64 列，请拆分区域".into());
    }
    let exact = match args.get("mode").map(JsonValue::as_str) {
        None | Some(Some("sample")) => false,
        Some(Some("exact")) => true,
        _ => return Err("mode 需为 sample 或 exact".into()),
    };
    let header = match args.get("header") {
        None => false,
        Some(v) => v.as_bool().ok_or("header 需为布尔值")?,
    };
    let skip_hidden = match args.get("skip_hidden") {
        None => false,
        Some(v) => v.as_bool().ok_or("skip_hidden 需为布尔值")?,
    };
    let first = r1 + u32::from(header);
    let last = if exact {
        r2
    } else {
        r2.min(first + SAMPLE_ROWS - 1)
    };
    let rows = if last >= first { last - first + 1 } else { 0 };
    let hidden_in_scan = if skip_hidden && rows > 0 {
        count_hidden_rows_in_range(&sheet.hidden_rows, &sheet.hidden_rows_user, first, last)
    } else {
        0
    };
    let effective_rows = rows.saturating_sub(hidden_in_scan);
    let mut columns: Vec<_> = (c1..=c2).map(|_| Column::default()).collect();
    if rows > 0 {
        for (i, (key, cell)) in sheet.iter_rect_views((first, c1, last, c2)).enumerate() {
            if i % 1024 == 0 && cancel.load(Ordering::Relaxed) {
                return Err("列统计已取消".into());
            }
            if skip_hidden
                && (sheet.hidden_rows.contains(&key.row)
                    || sheet.hidden_rows_user.contains(&key.row))
            {
                continue;
            }
            let col = &mut columns[(key.col - c1) as usize];
            col.formulas += u32::from(cell.formula().is_some());
            let value = cell.value();
            match value.as_ref() {
                Value::Empty => continue,
                Value::Number(n) => {
                    col.numbers += 1;
                    if sheetcore::style::is_date_format(
                        &styles.get(sheet.style_of(key.row, key.col)).format,
                    ) {
                        col.dates += 1;
                    }
                    col.min = Some(col.min.map_or(*n, |a| a.min(*n)));
                    col.max = Some(col.max.map_or(*n, |a| a.max(*n)));
                    let next = col.sum + n;
                    col.correction += if col.sum.abs() >= n.abs() {
                        (col.sum - next) + n
                    } else {
                        (n - next) + col.sum
                    };
                    col.sum = next;
                }
                Value::Text(_) => col.texts += 1,
                Value::Bool(_) => col.booleans += 1,
                Value::Error(e) => {
                    col.errors += 1;
                    *col.error_counts.entry(e.text().to_owned()).or_insert(0) += 1;
                }
            }
            if col.samples.len() < 4 {
                let display = truncate_sample(format_cell_value_display(
                    value.as_ref(),
                    sheet.style_of(key.row, key.col),
                    styles,
                    date_system,
                ));
                if !col.samples.contains(&display) {
                    col.samples.push(display);
                }
            }
            if !col.unique_truncated {
                let unique_key = match value.as_ref() {
                    Value::Number(n) => {
                        UniqueKey::Num(if *n == 0.0 { 0 } else { n.to_bits() })
                    }
                    Value::Bool(b) => UniqueKey::Bool(*b),
                    Value::Error(e) => UniqueKey::Err(*e),
                    Value::Text(t) if t.len() <= 512 => UniqueKey::Text(t.to_string()),
                    _ => {
                        col.unique_truncated = true;
                        continue;
                    }
                };
                if col.unique.len() == UNIQUE_LIMIT {
                    col.unique_truncated = !col.unique.contains(&unique_key);
                } else {
                    col.unique.insert(unique_key);
                }
            }
        }
    }
    let mut output = Vec::new();
    let mut payload_bytes = 0;
    let mut next_range = None;
    for (offset, c) in columns.into_iter().enumerate() {
        let idx = c1 + offset as u32;
        let sum = c.sum + c.correction;
        let filled = c.numbers + c.texts + c.booleans + c.errors;
        let mut out = json!({
            "column": sheetcore::model::col_label(idx),
            "blank": effective_rows.saturating_sub(filled),
            "nonblank": filled,
            "numeric": c.numbers,
            "date_formatted_numeric": c.dates,
            "text": c.texts,
            "boolean": c.booleans,
            "errors": c.errors,
            "formulas": c.formulas,
            "min": c.min,
            "max": c.max,
            "sum": sum.is_finite().then_some(sum),
            "mean": (c.numbers > 0 && sum.is_finite()).then(|| sum / f64::from(c.numbers)),
            "sum_overflow": !sum.is_finite(),
            "samples": c.samples,
        });
        if c.errors > 0 {
            out["error_counts"] = json!(c.error_counts);
        }
        if header {
            out["header"] = json!(truncate_sample(format_cell_display(
                sheet,
                styles,
                date_system,
                r1,
                idx,
            )));
        }
        if exact {
            out["distinct_count"] = json!(c.unique.len());
            out["distinct_truncated"] = json!(c.unique_truncated);
        } else {
            out["sample_distinct_at_least"] = json!(c.unique.len());
            out["distinct_truncated"] = json!(c.unique_truncated);
        }
        payload_bytes += out.to_string().len() + 1;
        if payload_bytes > 14 * 1024 {
            next_range = Some(range_label((r1, idx), (r2, c2)));
            break;
        }
        output.push(out);
    }
    let mut result = json!({
        "ok": true,
        "sheet": sheet.name,
        "range": range_label((r1, c1), (r2, c2)),
        "mode": if exact { "exact" } else { "sample" },
        "header": header,
        "scanned_rows": effective_rows,
        "total_data_rows": (r2 + 1).saturating_sub(first),
        "truncated": last < r2,
        "next_columns_range": next_range,
        "columns": output,
    });
    if skip_hidden {
        result["skip_hidden"] = json!(true);
        result["skipped_hidden_rows"] = json!(hidden_in_scan);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::{Cell, Workbook};
    use sheetcore::style::CellStyle;

    #[test]
    fn profile_formats_dates_in_header_and_samples_and_tracks_errors_and_distinct() {
        let mut wb = Workbook::new_blank();
        let date_sid = wb.styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        let sh = wb.sheet_mut(0);
        // Header row A1 is a date serial (2023-07-16 = 45123 in 1900 system), B1 is plain text.
        sh.set(0, 0, Cell { value: Value::Number(45123.0), formula: None });
        sh.set_style(0, 0, date_sid);
        sh.set(0, 1, Cell { value: Value::Text("指标".into()), formula: None });

        // Data rows: dates + duplicates + errors.
        sh.set(1, 0, Cell { value: Value::Number(45123.0), formula: None });
        sh.set_style(1, 0, date_sid);
        sh.set(2, 0, Cell { value: Value::Number(45124.0), formula: None });
        sh.set_style(2, 0, date_sid);
        sh.set(3, 0, Cell { value: Value::Number(45123.0), formula: None });
        sh.set_style(3, 0, date_sid);

        sh.set(1, 1, Cell { value: Value::Error(ErrKind::Div0), formula: Some("=1/0".into()) });
        sh.set(2, 1, Cell { value: Value::Error(ErrKind::Div0), formula: Some("=2/0".into()) });
        sh.set(3, 1, Cell { value: Value::Error(ErrKind::Na), formula: None });

        let cancel = AtomicBool::new(false);
        let res = compute(
            wb.sheet(0),
            &wb.styles,
            DateSystem::D1900,
            &json!({"range": "A1:B4", "header": true, "mode": "exact"}),
            &cancel,
        )
        .expect("profile exact");

        let col_a = &res["columns"][0];
        assert_eq!(col_a["header"], "2023-07-16");
        assert_eq!(col_a["samples"], json!(["2023-07-16", "2023-07-17"]));
        assert_eq!(col_a["date_formatted_numeric"], 3);
        assert_eq!(col_a["distinct_count"], 2);
        assert_eq!(col_a["distinct_truncated"], false);
        assert!(col_a.get("error_counts").is_none());

        let col_b = &res["columns"][1];
        assert_eq!(col_b["header"], "指标");
        assert_eq!(col_b["errors"], 3);
        assert_eq!(col_b["error_counts"], json!({"#DIV/0!": 2, "#N/A": 1}));
        assert_eq!(col_b["distinct_count"], 2);
        assert_eq!(col_b["distinct_truncated"], false);
    }

    #[test]
    fn profile_skip_hidden_excludes_filter_and_user_hidden_rows() {
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("金额".into()), formula: None });
            for (r, v) in [(1, 10.0), (2, 20.0), (3, 30.0), (4, 40.0)] {
                sh.set(r, 0, Cell { value: Value::Number(v), formula: None });
            }
            // Row 2 hidden by filter, row 3 hidden by user, row 5 blank & user-hidden.
            sh.hidden_rows = HiddenIndices::from_intervals([(2, 2)]);
            sh.hidden_rows_user = HiddenIndices::from_intervals([(3, 3), (5, 5)]);
        }
        let cancel = AtomicBool::new(false);
        let res = compute(
            wb.sheet(0),
            &wb.styles,
            DateSystem::D1900,
            &json!({"range": "A1:A7", "header": true, "mode": "exact", "skip_hidden": true}),
            &cancel,
        )
        .expect("profile skip_hidden");

        assert_eq!(res["skip_hidden"], true);
        assert_eq!(res["skipped_hidden_rows"], 3);
        assert_eq!(res["scanned_rows"], 3); // rows 1, 4, 6 visible
        let col = &res["columns"][0];
        assert_eq!(col["nonblank"], 2);
        assert_eq!(col["blank"], 1); // row 6 blank
        assert_eq!(col["sum"], 50.0); // 10 + 40
    }

    #[test]
    fn profile_exact_caps_distinct_count_at_unique_limit() {
        let mut wb = Workbook::new_blank();
        {
            let sh = wb.sheet_mut(0);
            for r in 0..=(UNIQUE_LIMIT as u32 + 5) {
                sh.set(r, 0, Cell { value: Value::Number(f64::from(r)), formula: None });
            }
        }
        let cancel = AtomicBool::new(false);
        let res = compute(
            wb.sheet(0),
            &wb.styles,
            DateSystem::D1900,
            &json!({"range": format!("A1:A{}", UNIQUE_LIMIT + 6), "mode": "exact"}),
            &cancel,
        )
        .expect("profile distinct cap");
        let col = &res["columns"][0];
        assert_eq!(col["distinct_count"], UNIQUE_LIMIT);
        assert_eq!(col["distinct_truncated"], true);
    }
}
