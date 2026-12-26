//! Read-only checks on the calculated values and the live sheet's image anchors.
use super::checked_ai_range;
use crate::ai_sandbox::io_helpers::parse_col_0based;
use serde_json::{Value as JsonValue, json};
use sheetcore::{Value, Workbook, formula};

const MAX_ROWS: u32 = 100_000;
const MAX_CELLS: u64 = 1_000_000;
const MAX_SAMPLES: usize = 8;
const MAX_IMAGE_FORMULA_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Default)]
struct Row {
    data: bool,
    embedded: bool,
    floating: bool,
    amount: bool,
}

#[derive(Default)]
struct Issues {
    count: u32,
    rows: Vec<u32>,
}

impl Issues {
    fn record(&mut self, row: u32) {
        self.count += 1;
        if self.rows.len() < MAX_SAMPLES && !self.rows.contains(&(row + 1)) {
            self.rows.push(row + 1);
        }
    }
}

fn column(args: &JsonValue, key: &str, first: u32, last: u32) -> Result<Option<u32>, String> {
    let Some(input) = args.get(key) else {
        return Ok(None);
    };
    let col = parse_col_0based(input).map_err(|e| format!("{key}: {e}"))?;
    if !(first..=last).contains(&col) {
        return Err(format!("{key} 必须在核对区域内"));
    }
    Ok(Some(col))
}

// Work in decimal subunits so half-cent ties, cancellation and the order of sparse
// iteration cannot change a comparison. 100,000 inputs below 10^13 fit in i128
// even at 18 decimal places. Round the aggregate once, never individual rows.
const UNIT: i128 = 1_000_000_000_000_000_000;
const CENT: i128 = UNIT / 100;
const LIMIT: i128 = 10_000_000_000_000 * UNIT;

fn decimal_units(raw: &str) -> Option<i128> {
    let unsigned = raw.strip_prefix(['-', '+']).unwrap_or(raw);
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    if whole.is_empty()
        || whole.len() > 13
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let digits = fraction.len().min(18);
    let fractional = fraction
        .bytes()
        .take(digits)
        .fold(0_i128, |acc, b| acc * 10 + i128::from(b - b'0'));
    let units = whole.parse::<i128>().ok()? * UNIT + fractional * 10_i128.pow(18 - digits as u32);
    Some(if raw.starts_with('-') { -units } else { units })
}

pub(super) fn expected_cents(v: &JsonValue) -> Result<i128, String> {
    let raw = match v {
        JsonValue::String(s) if s.len() <= 32 => s.trim().to_owned(),
        JsonValue::Number(n) => n.to_string(),
        _ => return Err("expected_amount 须为数值或十进制字符串".into()),
    };
    let amount = decimal_units(&raw)
        .filter(|_| {
            raw.split_once('.')
                .is_none_or(|(_, f)| !f.is_empty() && f.trim_end_matches('0').len() <= 2)
        })
        .ok_or("expected_amount 须小于 10^13 且精确到分")?;
    Ok(amount / CENT)
}

fn image_formula(formula: &str) -> Option<(&str, bool)> {
    let src = formula
        .trim()
        .trim_start_matches('=')
        .trim_start_matches('@')
        .trim_start();
    let name = src.split_once('(')?.0.trim().rsplit('.').next()?;
    if name.eq_ignore_ascii_case("DISPIMG") {
        Some((src, false))
    } else if name.eq_ignore_ascii_case("IMAGE") {
        Some((src, true))
    } else {
        None
    }
}

pub(super) fn compute(
    wb: &Workbook,
    live: &Workbook,
    si: usize,
    args: &JsonValue,
) -> Result<JsonValue, String> {
    let sheet = wb.sheets.get(si).ok_or("计算副本中没有目标工作表")?;
    let source = live
        .sheets
        .get(si)
        .filter(|sh| sh.name == sheet.name)
        .ok_or("目标工作表已变化，请重新核对")?;
    if wb.calc_pending {
        return Err("工作簿仍有待重算公式，请在重算完成后核对".into());
    }
    let range = args["range"].as_str().ok_or("请指定 range")?.trim();
    let (r1, c1, r2, c2) = checked_ai_range(range).ok_or("range 必须是有效的 A1 区域")?;
    let height = r2 - r1 + 1;
    if height > MAX_ROWS || u64::from(height) * u64::from(c2 - c1 + 1) > MAX_CELLS {
        return Err("一次核对最多 100,000 行、1,000,000 格，请拆分区域".into());
    }
    let header = args
        .get("header")
        .map_or(Ok(false), |v| v.as_bool().ok_or("header 须为布尔值"))?;
    let first = r1 + u32::from(header);
    if first > r2 {
        return Err("核对区域仅包含表头，请扩大区域".into());
    }
    let image_col = column(args, "image_col", c1, c2)?;
    let amount_col = column(args, "amount_col", c1, c2)?;
    if image_col.is_some() && image_col == amount_col {
        return Err("image_col 和 amount_col 不能为同一列".into());
    }
    let expected = args
        .get("expected_amount")
        .map(expected_cents)
        .transpose()?;
    if expected.is_some() && amount_col.is_none() {
        return Err("指定 expected_amount 时须同时指定 amount_col".into());
    }
    let checks = [
        ("expected_rows", "nonempty_rows"),
        ("expected_data_cells", "data_cells"),
        ("expected_image_rows", "image_rows"),
    ];
    let compared = expected.is_some() || checks.iter().any(|&(key, _)| args.get(key).is_some());
    for (key, _) in checks {
        if args.get(key).is_some_and(|v| v.as_u64().is_none()) {
            return Err(format!("{key} 须为非负整数"));
        }
    }
    if source.pictures.len() > MAX_CELLS as usize {
        return Err("工作表的浮动图片过多，无法一次核对".into());
    }
    let mut rows = vec![Row::default(); (r2 - first + 1) as usize];
    let mut errors = Issues::default();
    let mut unresolved = Issues::default();
    let mut invalid_images = Issues::default();
    let mut bad_amounts = Issues::default();
    let mut data_cells = 0_u32;
    let mut amount_units = 0_i128;
    let mut amount_cells = 0_u32;
    let mut image_bytes = 0;
    let mut images = sheetcore::cell_images::ImageResolver::with_gallery(wb, &live.cell_images);
    let mut image_calc = None;
    let in_image_col = |c| image_col.is_none_or(|col| col == c);
    for (key, cell) in sheet.iter_rect_views((first, c1, r2, c2)) {
        let (r, c) = (key.row, key.col);
        let row = &mut rows[(r - first) as usize];
        let value = cell.value();
        let formula = cell.formula();
        match value.as_ref() {
            Value::Empty if formula.is_some() => unresolved.record(r),
            Value::Error(_) => errors.record(r),
            Value::Number(n) if !n.is_finite() => errors.record(r),
            _ => {}
        }
        if let Some((src, remote)) = formula.and_then(image_formula) {
            if !in_image_col(c) {
                continue;
            }
            image_bytes += src.len();
            if image_bytes > MAX_IMAGE_FORMULA_BYTES {
                return Err("图片公式总长度超过 8 MiB，请拆分区域".into());
            }
            // Match the renderer's top-level DISPIMG convention, using a shared
            // cached evaluator for identifiers such as DISPIMG(A2,1).
            let valid = !remote
                && matches!(value.as_ref(), Value::Text(t) if !t.trim().is_empty())
                && formula::parse(src).is_ok_and(|node| {
                    let formula::Node::Func(_, nodes) = node else {
                        return false;
                    };
                    if !(1..=2).contains(&nodes.len()) {
                        return false;
                    }
                    let calc = image_calc.get_or_insert_with(|| formula::Calc::new_cached(wb));
                    let formula::FValue::Text(id) = calc.eval_node_at(&nodes[0], si, (r, c)) else {
                        return false;
                    };
                    live.cell_images
                        .get(id.as_ref())
                        .is_some_and(|a| !a.data.is_empty())
                });
            if valid {
                row.embedded = true;
            } else {
                invalid_images.record(r);
            }
            continue;
        }
        // A picture that IF, a lookup or a plain reference returns is drawn too. Any other result
        // of such a formula is ordinary data.
        if in_image_col(c)
            && matches!(value.as_ref(), Value::Text(t) if !t.trim().is_empty())
            && let Some(src) = formula
        {
            if sheetcore::cell_images::calls_image_function(src) {
                image_bytes += src.len();
                if image_bytes > MAX_IMAGE_FORMULA_BYTES {
                    return Err("图片公式总长度超过 8 MiB，请拆分区域".into());
                }
            }
            if images.resolve(si, r, c, src).is_some_and(|spec| {
                !spec.remote
                    && live.cell_images.get(&spec.source).is_some_and(|a| !a.data.is_empty())
            }) {
                row.embedded = true;
                continue;
            }
        }
        match value.as_ref() {
            Value::Empty | Value::Error(_) => continue,
            Value::Text(t) if t.trim().is_empty() => continue,
            Value::Number(n) if !n.is_finite() => continue,
            _ => {}
        }
        row.data = true;
        data_cells += 1;
        if amount_col == Some(c) {
            if let Value::Number(n) = value.as_ref()
                && !sheetcore::style::is_date_format(&live.styles.get(source.style_of(r, c)).format)
                && let Some(units) = decimal_units(&n.to_string())
            {
                amount_units += units;
                amount_cells += 1;
                row.amount = true;
            } else {
                bad_amounts.record(r);
            }
        }
    }
    let mut linked_pictures = 0_u32;
    for pic in &source.pictures {
        let (r, c, _, _) = pic.shown_cells(source);
        if !(first..=r2).contains(&r) || !(c1..=c2).contains(&c) || !in_image_col(c) {
            continue;
        }
        // Reopened drawing parts are loaded lazily. Verify their anchors and
        // references without reading the package or decoding image bytes.
        match &pic.data {
            Some(bytes) if !bytes.is_empty() => {}
            None if !pic.part.trim().is_empty() => linked_pictures += 1,
            _ => {
                invalid_images.record(r);
                continue;
            }
        }
        rows[(r - first) as usize].floating = true;
    }
    let mut nonempty_rows = 0_u32;
    let mut data_rows = 0_u32;
    let mut embedded_rows = 0_u32;
    let mut floating_rows = 0_u32;
    let mut image_rows = 0_u32;
    let mut matched_image_rows = 0_u32;
    let mut missing_images = Issues::default();
    let mut extra_images = Issues::default();
    let mut missing_amounts = Issues::default();
    for (i, row) in rows.into_iter().enumerate() {
        let r = first + i as u32;
        let image = row.embedded || row.floating;
        if !row.data && !image {
            continue;
        }
        nonempty_rows += 1;
        data_rows += u32::from(row.data);
        embedded_rows += u32::from(row.embedded);
        floating_rows += u32::from(row.floating);
        image_rows += u32::from(image);
        match (row.data, image) {
            (true, true) => matched_image_rows += 1,
            (true, false) => missing_images.record(r),
            (false, true) => extra_images.record(r),
            _ => {}
        }
        if amount_col.is_some() && !row.amount {
            missing_amounts.record(r);
        }
    }
    let check_images = image_col.is_some()
        || image_rows > 0
        || invalid_images.count > 0
        || args.get("expected_image_rows").is_some_and(|v| v != 0);
    let mut differences = Vec::new();
    let mut samples = json!({});
    for (field, issues, required) in [
        ("error_cells", &errors, true),
        ("unresolved_formulas", &unresolved, true),
        ("invalid_images", &invalid_images, true),
        ("missing_image_rows", &missing_images, check_images),
        ("extra_image_rows", &extra_images, data_rows > 0),
        ("invalid_amounts", &bad_amounts, true),
        ("missing_amount_rows", &missing_amounts, true),
    ] {
        if required && issues.count > 0 {
            differences.push(json!({"field":field,"expected":0,"actual":issues.count}));
            samples[field] = json!(issues.rows);
        }
    }
    if nonempty_rows == 0 {
        differences.push(json!({"field":"nonempty_rows","minimum":1,"actual":0}));
    }
    let cents = (amount_units.abs() + CENT / 2) / CENT * amount_units.signum();
    let amount_cents = (amount_cells > 0 && cents.abs() < LIMIT / CENT).then_some(cents as i64);
    if amount_col.is_some() && amount_cents.is_none() {
        differences.push(json!({"field":"amount_sum","reason":if amount_cells == 0 {"no_numeric_values"} else {"out_of_range"}}));
    }
    let actual = json!({
        "nonempty_rows": nonempty_rows, "data_rows": data_rows, "data_cells": data_cells,
        "image_rows": image_rows, "embedded_rows": embedded_rows, "floating_rows": floating_rows,
        "matched_image_rows": matched_image_rows, "missing_image_rows": if check_images { missing_images.count } else { 0 },
        "extra_image_rows": extra_images.count, "linked_floating_images": linked_pictures,
        "invalid_images": invalid_images.count, "error_cells": errors.count, "unresolved_formulas": unresolved.count,
        "amount_cells": amount_cells, "missing_amount_rows": missing_amounts.count, "invalid_amounts": bad_amounts.count,
        "amount_sum": amount_cents.map(|n| n as f64 / 100.0), "amount_sum_cents": amount_cents,
    });
    for (key, field) in checks {
        if let Some(expected) = args.get(key)
            && expected != &actual[field]
        {
            differences.push(json!({"field":field,"expected":expected,"actual":actual[field]}));
        }
    }
    if let Some(cents) = expected
        && amount_cents != Some(cents as i64)
    {
        differences.push(json!({"field":"amount_sum","expected":cents as f64 / 100.0,"actual":actual["amount_sum"]}));
    }
    Ok(json!({
        "ok":true, "sheet":source.name, "range":range, "header":header, "compared":compared,
        "matched":differences.is_empty(), "actual":actual, "differences":differences, "samples":samples,
        "check_images":check_images, "image_anchor":"top_left", "amount_decimals":2,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;
    use sheetcore::{Cell, cell_images::CellImage, pic::Picture, style::CellStyle};

    fn put(wb: &mut Workbook, row: u32, col: u32, value: Value, formula: Option<&str>) {
        wb.sheet_mut(0).set(
            row,
            col,
            Cell {
                value,
                formula: formula.map(Into::into),
            },
        );
    }

    fn floating(row: u32, col: u32) -> Picture {
        Picture {
            rect: (row, col, row + 3, col + 2),
            data: Some(vec![1, 2, 3].into()),
            ..Default::default()
        }
    }

    #[test]
    fn verification_matches_calculated_rows_and_live_picture_anchors() {
        let _env = TestEnv::new("ai-verify-anchors");
        let mut live = Workbook::new_blank();
        live.cell_images.insert(
            "id1".into(),
            CellImage {
                data: vec![1, 2, 3].into(),
                ext: "png".into(),
                alt: "photo".into(),
                width: 1,
                height: 1,
            },
        );
        put(&mut live, 0, 2, Value::Error(formula::ErrKind::Div0), None);
        put(&mut live, 1, 0, Value::text("id1"), None);
        put(
            &mut live,
            1,
            1,
            Value::text("photo"),
            Some(r#"=_xlfn.DISPIMG("id1",1)"#),
        );
        put(&mut live, 1, 2, Value::Number(0.1), None);
        put(&mut live, 2, 0, Value::text("id2"), None);
        put(&mut live, 2, 2, Value::Number(50.0), Some("=1/5"));
        put(&mut live, 3, 0, Value::text("id1"), None);
        put(&mut live, 3, 1, Value::text("photo"), Some("DISPIMG(A4,1)"));
        put(&mut live, 3, 2, Value::Number(0.0), None);
        live.sheet_mut(0).pictures.push(floating(2, 1));
        live.sheet_mut(0).pictures.push(floating(2, 1));
        live.sheet_mut(0).pictures.push(Picture {
            rect: (3, 1, 5, 2),
            part: "xl/media/image.png".into(),
            ..Default::default()
        });
        live.sheet_mut(0).pictures.push(floating(1, 0));
        let mut calculated = sheetcore::sync::calc_snapshot_workbook(&live);
        put(&mut calculated, 2, 2, Value::Number(0.2), Some("=1/5"));
        calculated.cell_images.clear();
        live.calc_pending = true;
        let args = json!({
            "range":"A1:C7", "header":true, "image_col":"B", "amount_col":3,
            "expected_rows":3, "expected_data_cells":6, "expected_image_rows":3, "expected_amount":"0.30",
        });
        let result = compute(&calculated, &live, 0, &args).unwrap();
        assert_eq!(result["matched"], true, "{result}");
        assert_eq!(result["sheet"], live.sheet(0).name);
        assert_eq!(result["range"], "A1:C7");
        let actual = &result["actual"];
        assert_eq!(actual["data_rows"], 3);
        assert_eq!(actual["embedded_rows"], 2);
        assert_eq!(actual["floating_rows"], 2);
        assert_eq!(actual["matched_image_rows"], 3);
        assert_eq!(actual["missing_image_rows"], 0);
        assert_eq!(actual["amount_sum_cents"], 30);
        assert_eq!(actual["amount_sum"], 0.3);
        assert_eq!(actual["linked_floating_images"], 1);
        assert!(live.calc_pending);
        assert_eq!(live.sheet(0).pictures.len(), 4);
    }

    /// 画面上能看到的嵌套图片也算有图；同样写法但结果是文字的单元格仍是普通数据。
    #[test]
    fn verification_counts_pictures_selected_by_nested_formulas() {
        let _env = TestEnv::new("ai-verify-nested-image");
        let mut wb = Workbook::new_blank();
        wb.cell_images.insert(
            "id1".into(),
            CellImage { data: vec![1].into(), ext: "png".into(), alt: "photo".into(), width: 1, height: 1 },
        );
        for (r, flag, shown) in [(0, 1.0, "photo"), (1, 0.0, "none")] {
            put(&mut wb, r, 0, Value::Number(flag), None);
            let formula = format!(r#"=IF(A{}=1,DISPIMG("id1",1),"none")"#, r + 1);
            put(&mut wb, r, 1, Value::text(shown), Some(&formula));
        }
        put(&mut wb, 2, 1, Value::text("photo"), Some("=B1"));
        put(&mut wb, 3, 1, Value::text("photo"), Some("=VLOOKUP(1,A1:B2,2,FALSE)"));
        put(&mut wb, 4, 1, Value::text("none"), Some("=B2"));
        let mut calculated = sheetcore::sync::calc_snapshot_workbook(&wb);
        calculated.cell_images.clear();
        let result = compute(&calculated, &wb, 0, &json!({"range":"A1:B5", "image_col":"B"})).unwrap();
        assert_eq!(result["actual"]["embedded_rows"], 3, "{result}");
        assert_eq!(result["actual"]["data_rows"], 3, "{result}");
    }

    #[test]
    fn verification_reports_misaligned_images_errors_and_missing_amounts() {
        let _env = TestEnv::new("ai-verify-image-errors");
        let mut wb = Workbook::new_blank();
        for r in 1..=12 {
            put(&mut wb, r, 0, Value::Bool(false), None);
        }
        put(
            &mut wb,
            1,
            1,
            Value::text("photo"),
            Some(r#"DISPIMG("missing",1)"#),
        );
        put(
            &mut wb,
            2,
            1,
            Value::text("photo"),
            Some(r#"IMAGE("https://example.invalid/photo")"#),
        );
        put(&mut wb, 3, 2, Value::text("0"), None);
        put(
            &mut wb,
            4,
            2,
            Value::Error(formula::ErrKind::Ref),
            Some("=#REF!"),
        );
        put(&mut wb, 5, 2, Value::Empty, Some("=1+1"));
        put(&mut wb, 6, 2, Value::Number(45123.0), None);
        let date = wb.styles.intern(CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        wb.sheet_mut(0).set_style(6, 2, date);
        wb.sheet_mut(0).pictures.push(floating(14, 1));
        wb.sheet_mut(0).pictures.push(floating(1, 2));
        let result = compute(
            &wb,
            &wb,
            0,
            &json!({
                "range":"A2:C15", "image_col":"B", "amount_col":"C", "expected_amount":0,
                "expected_rows":12, "expected_image_rows":1,
            }),
        )
        .unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["matched"], false);
        let actual = &result["actual"];
        assert_eq!(actual["nonempty_rows"], 13);
        assert_eq!(actual["error_cells"], 1);
        assert_eq!(actual["unresolved_formulas"], 1);
        assert_eq!(actual["invalid_images"], 2);
        assert_eq!(actual["invalid_amounts"], 2);
        assert_eq!(actual["missing_image_rows"], 12);
        assert_eq!(actual["extra_image_rows"], 1);
        assert_eq!(actual["matched_image_rows"], 0);
        assert_eq!(actual["missing_amount_rows"], 13);
        assert!(actual["amount_sum"].is_null());
        assert_eq!(
            result["samples"]["missing_image_rows"],
            json!([2, 3, 4, 5, 6, 7, 8, 9])
        );
        assert_eq!(result["samples"]["extra_image_rows"], json!([15]));
        assert!(result["differences"].as_array().unwrap().contains(&json!({
            "field":"nonempty_rows","expected":12,"actual":13,
        })));
        assert!(!result.to_string().contains("https://"));
    }

    #[test]
    fn verification_checks_cent_rounding_and_rejects_false_zeroes() {
        let _env = TestEnv::new("ai-verify-cents");
        let mut wb = Workbook::new_blank();
        let args = json!({"range":"A1:A5", "amount_col":"A", "expected_amount":0});
        put(&mut wb, 0, 0, Value::text("   "), None);
        put(&mut wb, 1, 0, Value::text(""), Some("=\"\""));
        let empty = compute(&wb, &wb, 0, &args).unwrap();
        assert_eq!(empty["matched"], false);
        assert_eq!(empty["actual"]["nonempty_rows"], 0);
        assert!(empty["actual"]["amount_sum"].is_null());
        for (r, n) in [9_999_999_999_999.0, -1.005, -9_999_999_999_999.0]
            .into_iter()
            .enumerate()
        {
            put(&mut wb, r as u32, 0, Value::Number(n), None);
        }
        let checked = compute(
            &wb,
            &wb,
            0,
            &json!({
                "range":"A1:A5","amount_col":1,"expected_amount":"-1.01",
            }),
        )
        .unwrap();
        assert_eq!(checked["matched"], true, "{checked}");
        assert_eq!(checked["actual"]["amount_sum_cents"], -101);
        put(&mut wb, 3, 0, Value::Number(0.004), None);
        put(&mut wb, 4, 0, Value::Number(0.004), None);
        let mismatch = compute(&wb, &wb, 0, &args).unwrap();
        assert_eq!(mismatch["matched"], false);
        assert_eq!(mismatch["actual"]["amount_sum_cents"], -100);
        put(&mut wb, 2, 0, Value::Number(2.0), None);
        let huge = compute(&wb, &wb, 0, &args).unwrap();
        assert_eq!(huge["matched"], false);
        assert!(huge["actual"]["amount_sum"].is_null());
        wb.calc_pending = true;
        assert!(compute(&wb, &wb, 0, &args).is_err());
    }

    #[test]
    fn verification_rejects_invalid_scopes_and_limits() {
        let _env = TestEnv::new("ai-verify-limits");
        let mut wb = Workbook::new_blank();
        put(&mut wb, 99_999, 9, Value::Number(0.0), None);
        let args = json!({"range":"$A$1:$J$100000", "amount_col":"J", "expected_amount":"0.00"});
        let check = compute(&wb, &wb, 0, &args).unwrap();
        assert_eq!(check["matched"], true);
        assert_eq!(check["compared"], true);
        assert!(compute(&wb, &wb, 1, &args).is_err());
        put(&mut wb, 0, 0, Value::text("item"), None);
        let basic = compute(&wb, &wb, 0, &json!({"range":"A1"})).unwrap();
        assert_eq!(basic["matched"], true);
        assert_eq!(basic["compared"], false);
        assert_eq!(basic["check_images"], false);
        assert_eq!(basic["actual"]["missing_image_rows"], 0);
        wb.sheet_mut(0).pictures.push(floating(1, 1));
        let only_image =
            compute(&wb, &wb, 0, &json!({"range":"B2","expected_image_rows":1})).unwrap();
        assert_eq!(only_image["matched"], true);
        assert_eq!(only_image["compared"], true);
        assert_eq!(only_image["actual"]["nonempty_rows"], 1);
        assert_eq!(only_image["actual"]["data_rows"], 0);
        for invalid in [
            json!({}),
            json!({"range":"A1:A100001"}),
            json!({"range":"A1:K100000"}),
            json!({"range":"AAAAAAAAAAAAAAAAAAAAAAA1"}),
            json!({"range":"A1", "header":true}),
            json!({"range":"B2:D3","image_col":"A"}),
            json!({"range":"B2:D3","amount_col":5}),
            json!({"range":"B2:D3","amount_col":"C","image_col":3}),
            json!({"range":"A1","expected_rows":-1}),
            json!({"range":"A1","expected_amount":0}),
            json!({"range":"A1","amount_col":"A","expected_amount":"0.009"}),
            json!({"range":"A1","amount_col":"A","expected_amount":"NaN"}),
            json!({"range":"A1","amount_col":"A","expected_amount":10000000000000_i64}),
        ] {
            assert!(compute(&wb, &wb, 0, &invalid).is_err(), "{invalid}");
        }
    }
}
