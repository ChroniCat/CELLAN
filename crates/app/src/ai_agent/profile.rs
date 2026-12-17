use super::*;
use sheetcore::model::Sheet;
use sheetcore::style::StyleTable;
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

fn sample_text(value: &Value) -> String {
    match value {
        Value::Text(text) => text.chars().take(96).collect(),
        _ => value.display(),
    }
}

#[derive(Default)]
struct Column {
    numbers: u32,
    dates: u32,
    texts: u32,
    booleans: u32,
    errors: u32,
    formulas: u32,
    min: Option<f64>,
    max: Option<f64>,
    sum: f64,
    correction: f64,
    samples: Vec<String>,
    unique: std::collections::HashSet<String>,
    unique_truncated: bool,
}

pub(super) fn compute(
    sheet: &Sheet,
    styles: &StyleTable,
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
    let first = r1 + u32::from(header);
    let last = if exact {
        r2
    } else {
        r2.min(first + SAMPLE_ROWS - 1)
    };
    let rows = (last + 1).saturating_sub(first);
    let mut columns: Vec<_> = (c1..=c2).map(|_| Column::default()).collect();
    if rows > 0 {
        for (i, (key, cell)) in sheet.iter_rect_views((first, c1, last, c2)).enumerate() {
            if i % 1024 == 0 && cancel.load(Ordering::Relaxed) {
                return Err("列统计已取消".into());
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
                Value::Error(_) => col.errors += 1,
            }
            if col.samples.len() < 4 {
                let display = sample_text(&value);
                if !col.samples.contains(&display) {
                    col.samples.push(display);
                }
            }
            if !exact && !col.unique_truncated {
                let v = match value.as_ref() {
                    Value::Number(n) => {
                        format!("n{:016x}", if *n == 0.0 { 0 } else { n.to_bits() })
                    }
                    Value::Bool(b) => format!("b{b}"),
                    Value::Error(e) => format!("e{e:?}"),
                    Value::Text(t) if t.len() <= 512 => format!("t{t}"),
                    _ => {
                        col.unique_truncated = true;
                        continue;
                    }
                };
                if col.unique.len() == UNIQUE_LIMIT {
                    col.unique_truncated = !col.unique.contains(&v);
                } else {
                    col.unique.insert(v);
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
            "column":sheetcore::model::col_label(idx), "blank": rows-filled, "nonblank":filled,
            "numeric":c.numbers, "date_formatted_numeric":c.dates, "text":c.texts, "boolean":c.booleans,
            "errors":c.errors, "formulas":c.formulas, "min":c.min, "max":c.max,
            "sum":sum.is_finite().then_some(sum), "mean":(c.numbers>0 && sum.is_finite()).then(||sum/f64::from(c.numbers)),
            "sum_overflow":!sum.is_finite(),"samples":c.samples
        });
        if header {
            out["header"] = json!(sample_text(&sheet.value_ref(r1,idx)));
        }
        if !exact {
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
    Ok(
        json!({"ok":true, "sheet":sheet.name, "range":range_label((r1,c1),(r2,c2)), "mode":if exact {"exact"} else {"sample"},
        "header":header, "scanned_rows":rows, "total_data_rows":(r2+1).saturating_sub(first),
        "truncated":last<r2, "next_columns_range":next_range, "columns":output}),
    )
}
