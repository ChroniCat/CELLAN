#![cfg(test)]

use std::collections::HashSet;
use std::io::{Cursor, Read};
use std::sync::Arc;

use crate::chart_engine::compute_trendline;
use crate::chart_svg::render_chart_svg;
use crate::charts::{Chart, ChartKind, Series, Trendline, TrendlineKind};
use crate::image_embed;
use crate::model::{Cell, CellRef, DateSystem, Sheet, Value, Workbook};
use crate::notes::Note;
use crate::pdf::Font;
use crate::pic::Picture;
use crate::print::{
    comment_summary_pages, effective_page_setup, export_pdf_pages_with_fonts, page_ops, paginate,
};
use crate::proof::{self, ProofKind, ProofRules};
use crate::sheet_split::{
    self, BlankKeys, DatePart, SplitBy, SplitControl, SplitKey, SplitRequest,
};
use crate::sparkline::{SparkKind, Sparkline};

fn text_cell(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn num_cell(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn put_row(sh: &mut Sheet, row: u32, cells: &[&str]) {
    for (col, val) in cells.iter().enumerate() {
        if val.is_empty() {
            continue;
        }
        let cell = if let Ok(n) = val.parse::<f64>() {
            num_cell(n)
        } else {
            text_cell(val)
        };
        sh.set(row, col as u32, cell);
    }
}

fn subset_font() -> Font {
    Font::parse_static(include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf"
    )))
    .expect("embedded subset font")
}

/// Evaluate a standard polynomial equation string such as `y = 1x^2 - 2x + 1`
/// or `y = -0.5x^3 + 2x^2 - 1x + 3` at `x`. Returns `None` for non-equations
/// (e.g., descriptive labels like `"2 阶多项式回归"`).
fn eval_poly_equation(eq: &str, x: f64) -> Option<f64> {
    let body = eq.trim().strip_prefix("y")?.trim().strip_prefix('=')?.trim();
    if body.is_empty() {
        return None;
    }
    let compact: String = body
        .replace('²', "^2")
        .replace('³', "^3")
        .replace('⁴', "^4")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if compact.is_empty() {
        return None;
    }
    let bytes = compact.as_bytes();
    let mut terms: Vec<&str> = Vec::new();
    let mut start = 0usize;
    for i in 1..bytes.len() {
        if (bytes[i] == b'+' || bytes[i] == b'-')
            && !matches!(bytes[i - 1], b'e' | b'E' | b'^')
        {
            terms.push(&compact[start..i]);
            start = i;
        }
    }
    terms.push(&compact[start..]);

    let mut total = 0.0_f64;
    for term in terms {
        if let Some((coeff_s, rest)) = term.split_once('x') {
            let coeff = match coeff_s {
                "" | "+" => 1.0_f64,
                "-" => -1.0_f64,
                other => other.trim_end_matches('*').parse::<f64>().ok()?,
            };
            let exp = if rest.is_empty() {
                1_i32
            } else if let Some(p) = rest.strip_prefix('^') {
                p.parse::<i32>().ok()?
            } else {
                return None;
            };
            total += coeff * x.powi(exp);
        } else {
            total += term.parse::<f64>().ok()?;
        }
    }
    total.is_finite().then_some(total)
}

/// Pure-Rust 24-bit uncompressed BMP encoder (row-major RGB8 -> top-down BMP)
/// so core tests do not depend on `image`'s optional `bmp` feature.
fn encode_rgb_bmp(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    assert_eq!(rgb.len(), w as usize * h as usize * 3);
    let row_stride = ((w as usize * 3) + 3) & !3;
    let pixel_bytes = row_stride * h as usize;
    let file_size = 54 + pixel_bytes;
    let mut out = Vec::with_capacity(file_size);
    // BITMAPFILEHEADER (14 bytes)
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    // BITMAPINFOHEADER (40 bytes), negative height = top-down scanlines
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(-(h as i32)).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    let pad = row_stride - w as usize * 3;
    for y in 0..h as usize {
        for x in 0..w as usize {
            let i = (y * w as usize + x) * 3;
            out.push(rgb[i + 2]);
            out.push(rgb[i + 1]);
            out.push(rgb[i]);
        }
        out.extend(std::iter::repeat_n(0u8, pad));
    }
    out
}

/// Insert an EXIF APP1 orientation tag immediately after JPEG SOI (`FF D8`).
fn inject_exif_orientation(jpeg: &[u8], orientation: u16) -> Vec<u8> {
    assert!(jpeg.starts_with(&[0xFF, 0xD8]));
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42u16.to_le_bytes());
    tiff.extend_from_slice(&8u32.to_le_bytes());
    tiff.extend_from_slice(&1u16.to_le_bytes());
    tiff.extend_from_slice(&0x0112u16.to_le_bytes());
    tiff.extend_from_slice(&3u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&orientation.to_le_bytes());
    tiff.extend_from_slice(&[0u8, 0u8]);
    tiff.extend_from_slice(&0u32.to_le_bytes());

    let mut out = Vec::with_capacity(jpeg.len() + tiff.len() + 10);
    out.extend_from_slice(&jpeg[..2]);
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&((tiff.len() + 8) as u16).to_be_bytes());
    out.extend_from_slice(b"Exif\0\0");
    out.extend_from_slice(&tiff);
    out.extend_from_slice(&jpeg[2..]);
    out
}

#[test]
fn m5p3c_1264_long_first_note_summary_has_no_empty_title_only_page() {
    // 1. Single 80-line first note must start directly on summary page 0 and spill onto page 1
    //    (2 pages total, never a 3-page layout with an empty title-only cover page).
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).name = "明细".into();
    wb.sheet_mut(0).set(0, 0, text_cell("A"));
    wb.sheet_mut(0).page.print_comments = 1;
    let body80 = (0..80)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    wb.sheet_mut(0).notes.insert(
        CellRef::new(0, 0),
        Note {
            r: 0,
            c: 0,
            text: body80,
            author: "Tester".into(),
        },
    );

    let layout = paginate(wb.sheet(0), &effective_page_setup(&wb, 0));
    let summaries = comment_summary_pages(&wb, 0, &layout);
    assert_eq!(
        summaries.len(),
        2,
        "80-line first note should occupy 2 summary pages without an empty cover page, got counts={:?}",
        summaries.iter().map(|p| p.texts.len()).collect::<Vec<_>>()
    );
    assert_eq!(layout.total_pages(), layout.pages.len() + summaries.len());
    for (idx, page) in summaries.iter().enumerate() {
        assert!(
            page.texts.len() > 1,
            "summary page {idx} must include note content, not only the title: {:?}",
            page.texts.iter().map(|t| &t.text).collect::<Vec<_>>()
        );
    }
    assert!(
        summaries[0].texts.iter().any(|t| t.text.contains("1. 单元格 A1")),
        "first summary page must contain note 1 heading"
    );
    assert!(
        summaries[0].texts.iter().any(|t| t.text == "line 0"),
        "first summary page must contain line 0"
    );
    let all_summary_texts: Vec<&str> = summaries
        .iter()
        .flat_map(|p| p.texts.iter().map(|t| t.text.as_str()))
        .collect();
    for i in 0..80 {
        let needle = format!("line {i}");
        assert_eq!(
            all_summary_texts.iter().filter(|&&t| t == needle).count(),
            1,
            "missing or duplicated {needle} in summary pages"
        );
    }
    let page_via_ops = page_ops(&wb, 0, &layout, layout.pages.len());
    assert_eq!(page_via_ops.texts.len(), summaries[0].texts.len());

    // 2. Control: 1-line note produces 1 summary page with title + heading + 1 body line.
    wb.sheet_mut(0).notes.insert(
        CellRef::new(0, 0),
        Note {
            r: 0,
            c: 0,
            text: "line 0".into(),
            author: "Tester".into(),
        },
    );
    let layout_one = paginate(wb.sheet(0), &effective_page_setup(&wb, 0));
    let summaries_one = comment_summary_pages(&wb, 0, &layout_one);
    assert_eq!(summaries_one.len(), 1);
    assert_eq!(summaries_one[0].texts.len(), 3);

    // 3. Control: hidden row note produces 0 summary pages.
    wb.sheet_mut(0).hidden_rows.insert(0);
    let layout_hidden = paginate(wb.sheet(0), &effective_page_setup(&wb, 0));
    assert!(comment_summary_pages(&wb, 0, &layout_hidden).is_empty());

    // 4. Short first note + 80-line second note: no summary page is title-only.
    wb.sheet_mut(0).hidden_rows.remove(&0);
    wb.sheet_mut(0).set(1, 0, text_cell("B"));
    let body80_b = (0..80)
        .map(|i| format!("second {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    wb.sheet_mut(0).notes.insert(
        CellRef::new(1, 0),
        Note {
            r: 1,
            c: 0,
            text: body80_b,
            author: "Tester".into(),
        },
    );
    let layout_two = paginate(wb.sheet(0), &effective_page_setup(&wb, 0));
    let summaries_two = comment_summary_pages(&wb, 0, &layout_two);
    assert!(summaries_two.len() >= 2);
    for (idx, page) in summaries_two.iter().enumerate() {
        assert!(
            page.texts.len() > 1,
            "summary page {idx} in multi-note layout must not be title-only"
        );
    }
}

#[test]
fn m5p3c_1300_multi_column_skip_blank_only_omits_all_blank_rows() {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.name = "明细".into();
    put_row(sh, 0, &["部门", "岗位", "金额"]);
    put_row(sh, 1, &["市场", "销售", "10"]);
    put_row(sh, 2, &["研发", "", "20"]);
    put_row(sh, 3, &["", "", "30"]);
    put_row(sh, 4, &["", "开发", "40"]);

    let layout = sheet_split::detect_layout(wb.sheet(0), (0, 0)).expect("layout");
    let ctl = SplitControl::default();

    // Multi-column Skip: omits ONLY row 3 where ALL grouping columns (col 0 & col 1) are blank.
    let multi_req = SplitRequest {
        layout,
        by: SplitBy::Columns(vec![
            SplitKey { col: 0, part: DatePart::Value },
            SplitKey { col: 1, part: DatePart::Value },
        ]),
        blanks: BlankKeys::Skip,
        skip_totals: true,
        visible_only: false,
        keep_titles: true,
        keep_formulas: false,
        keep_footer: false,
    };
    let multi_plan =
        sheet_split::plan_split(wb.sheet(0), &wb.styles, wb.date_system, &multi_req, &ctl)
            .expect("multi-column skip plan");
    let multi_groups: Vec<(&str, usize)> = multi_plan
        .groups
        .iter()
        .map(|g| (g.label.as_str(), g.rows()))
        .collect();
    assert_eq!(
        multi_groups,
        vec![("市场-销售", 1), ("研发-空白", 1), ("空白-开发", 1)],
        "multi-column Skip must keep partially blank composite keys"
    );
    assert_eq!(multi_plan.skipped_blank, 1);

    let chosen: Vec<usize> = (0..multi_plan.groups.len()).collect();
    let parts = sheet_split::name_parts(
        &multi_plan,
        &chosen,
        "{组名}",
        "明细",
        &mut HashSet::new(),
    );
    let built = sheet_split::build_sheets(wb.sheet(0), &multi_plan, &parts, &ctl)
        .expect("build multi-column sheets");
    assert_eq!(built.len(), 3);
    assert_eq!(built[0].value(1, 2), Value::Number(10.0));
    assert_eq!(built[1].value(1, 2), Value::Number(20.0));
    assert_eq!(built[2].value(1, 2), Value::Number(40.0));

    // Single-column Skip (col 0): omits both rows 3 and 4 where col 0 is blank.
    let single_req = SplitRequest {
        by: SplitBy::Columns(vec![SplitKey { col: 0, part: DatePart::Value }]),
        ..multi_req
    };
    let single_plan =
        sheet_split::plan_split(wb.sheet(0), &wb.styles, wb.date_system, &single_req, &ctl)
            .expect("single-column skip plan");
    let single_groups: Vec<(&str, usize)> = single_plan
        .groups
        .iter()
        .map(|g| (g.label.as_str(), g.rows()))
        .collect();
    assert_eq!(single_groups, vec![("市场", 1), ("研发", 1)]);
    assert_eq!(single_plan.skipped_blank, 2);
}

#[test]
fn m5p3c_1301_visible_only_fill_down_distinguishes_unmerged_blank_from_merged_anchor() {
    let ctl = SplitControl::default();
    let run_case = |merged: bool, visible_only: bool| -> Vec<(String, Vec<f64>)> {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        sh.name = "明细".into();
        put_row(sh, 0, &["部门", "金额"]);
        put_row(sh, 1, &["市场", "10"]);
        put_row(sh, 2, &["研发", "20"]);
        put_row(sh, 3, &["", "30"]);
        if merged {
            sh.merges.merge_ranges([(2, 0, 3, 0)]);
        }
        sh.hidden_rows.insert(2);

        let layout = sheet_split::detect_layout(wb.sheet(0), (0, 0)).expect("layout");
        let req = SplitRequest {
            layout,
            by: SplitBy::Columns(vec![SplitKey { col: 0, part: DatePart::Value }]),
            blanks: BlankKeys::FillDown,
            skip_totals: true,
            visible_only,
            keep_titles: true,
            keep_formulas: false,
            keep_footer: false,
        };
        let plan = sheet_split::plan_split(wb.sheet(0), &wb.styles, wb.date_system, &req, &ctl)
            .expect("plan");
        let chosen: Vec<usize> = (0..plan.groups.len()).collect();
        let parts = sheet_split::name_parts(&plan, &chosen, "{组名}", "明细", &mut HashSet::new());
        let sheets = sheet_split::build_sheets(wb.sheet(0), &plan, &parts, &ctl).expect("sheets");
        sheets
            .into_iter()
            .map(|s| {
                let mut vals = Vec::new();
                for r in 1..=3 {
                    if let Value::Number(v) = s.value(r, 1) {
                        vals.push(v);
                    }
                }
                (s.name, vals)
            })
            .collect()
    };

    // Unmerged + visible_only=true: blank row 3 inherits previous visible row 1 ("市场").
    assert_eq!(run_case(false, true), vec![("市场".into(), vec![10.0, 30.0])]);
    // Merged A3:A4 + visible_only=true: row 3 belongs to merged anchor A3 ("研发").
    assert_eq!(
        run_case(true, true),
        vec![("市场".into(), vec![10.0]), ("研发".into(), vec![30.0])]
    );
    // visible_only=false: both unmerged and merged group rows 2 and 3 under "研发".
    let both_all = vec![("市场".into(), vec![10.0]), ("研发".into(), vec![20.0, 30.0])];
    assert_eq!(run_case(false, false), both_all);
    assert_eq!(run_case(true, false), both_all);

    // Hidden first data row: unmerged row 2 stays blank ("空白"); merged A2:A3 inherits "研发".
    for merged in [false, true] {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        put_row(sh, 0, &["部门", "金额"]);
        put_row(sh, 1, &["研发", "10"]);
        put_row(sh, 2, &["", "20"]);
        if merged {
            sh.merges.merge_ranges([(1, 0, 2, 0)]);
        }
        sh.hidden_rows.insert(1);
        let layout = sheet_split::detect_layout(wb.sheet(0), (0, 0)).expect("layout");
        let req = SplitRequest {
            layout,
            by: SplitBy::Columns(vec![SplitKey { col: 0, part: DatePart::Value }]),
            blanks: BlankKeys::FillDown,
            skip_totals: true,
            visible_only: true,
            keep_titles: true,
            keep_formulas: false,
            keep_footer: false,
        };
        let plan = sheet_split::plan_split(wb.sheet(0), &wb.styles, wb.date_system, &req, &ctl)
            .expect("hidden first row plan");
        let labels: Vec<&str> = plan.groups.iter().map(|g| g.label.as_str()).collect();
        if merged {
            assert_eq!(labels, vec!["研发"]);
        } else {
            assert_eq!(labels, vec![sheet_split::BLANK_LABEL]);
        }
    }
}

#[test]
fn m5p3c_1325_polynomial_trendline_outputs_evaluable_equation_and_renders_in_svg() {
    // 1. Category line series [0, 1, 4, 9] at x = 1..=4 -> y = (x - 1)^2 = x^2 - 2x + 1.
    let pts_cat = vec![(1.0, 0.0), (2.0, 1.0), (3.0, 4.0), (4.0, 9.0)];
    let tl2 = Trendline {
        kind: TrendlineKind::Polynomial(2),
        show_equation: true,
        show_r2: true,
        ..Default::default()
    };
    let comp2 = compute_trendline(&pts_cat, &tl2).expect("quadratic trendline");
    assert!(
        !comp2.equation.contains("多项式回归"),
        "polynomial equation must be a real formula, got: {}",
        comp2.equation
    );
    assert!(
        comp2.equation.starts_with("y = "),
        "polynomial equation must start with 'y = ', got: {}",
        comp2.equation
    );
    for &(x, y) in &pts_cat {
        let got = eval_poly_equation(&comp2.equation, x).unwrap_or_else(|| {
            panic!("failed to parse polynomial equation {:?}", comp2.equation)
        });
        assert!(
            (got - y).abs() < 1e-2,
            "equation {:?} evaluated at x={x} gave {got}, expected {y}",
            comp2.equation
        );
    }

    // Line chart SVG must render the mathematical equation (not descriptive text).
    let line_chart = Chart {
        kind: ChartKind::Line,
        series: vec![Series {
            name: "Y".into(),
            cats: vec!["A".into(), "B".into(), "C".into(), "D".into()],
            vals: vec![0.0, 1.0, 4.0, 9.0],
            trendlines: vec![tl2.clone()],
            ..Default::default()
        }],
        ..Default::default()
    };
    let line_svg = render_chart_svg(&line_chart, 640.0, 400.0, DateSystem::D1900);
    assert!(
        line_svg.contains(&comp2.equation),
        "line chart SVG must contain polynomial equation {:?}, svg={line_svg}",
        comp2.equation
    );
    assert!(line_svg.contains("R² = 1.0000"), "line chart SVG must retain R²");
    assert!(
        !line_svg.contains("多项式回归"),
        "line chart SVG must not show descriptive fallback text"
    );

    // 2. General quadratic y = 2x^2 - 3x + 5 on x = 0..=4.
    let pts_quad: Vec<(f64, f64)> = (0..=4)
        .map(|i| {
            let x = i as f64;
            (x, 2.0 * x * x - 3.0 * x + 5.0)
        })
        .collect();
    let comp_quad = compute_trendline(&pts_quad, &tl2).expect("general quadratic");
    for &(x, y) in &pts_quad {
        let got = eval_poly_equation(&comp_quad.equation, x).unwrap_or_else(|| {
            panic!("failed to parse quadratic equation {:?}", comp_quad.equation)
        });
        assert!(
            (got - y).abs() < 1e-2,
            "quadratic {:?} at x={x}: got {got}, expected {y}",
            comp_quad.equation
        );
    }

    // 3. Cubic y = 0.5x^3 - 2x^2 + x - 4 on x = -2..=3.
    let pts_cubic: Vec<(f64, f64)> = (-2..=3)
        .map(|i| {
            let x = i as f64;
            (x, 0.5 * x.powi(3) - 2.0 * x.powi(2) + x - 4.0)
        })
        .collect();
    let tl3 = Trendline {
        kind: TrendlineKind::Polynomial(3),
        show_equation: true,
        show_r2: true,
        ..Default::default()
    };
    let comp3 = compute_trendline(&pts_cubic, &tl3).expect("cubic trendline");
    for &(x, y) in &pts_cubic {
        let got = eval_poly_equation(&comp3.equation, x).unwrap_or_else(|| {
            panic!("failed to parse cubic equation {:?}", comp3.equation)
        });
        assert!(
            (got - y).abs() < 1e-2,
            "cubic {:?} at x={x}: got {got}, expected {y}",
            comp3.equation
        );
    }

    // 4. Quartic y = x^4 - 3x^2 + 2 on x = -2..=2.
    let pts_quartic: Vec<(f64, f64)> = (-2..=2)
        .map(|i| {
            let x = i as f64;
            (x, x.powi(4) - 3.0 * x.powi(2) + 2.0)
        })
        .collect();
    let tl4 = Trendline {
        kind: TrendlineKind::Polynomial(4),
        show_equation: true,
        show_r2: false,
        ..Default::default()
    };
    let comp4 = compute_trendline(&pts_quartic, &tl4).expect("quartic trendline");
    for &(x, y) in &pts_quartic {
        let got = eval_poly_equation(&comp4.equation, x).unwrap_or_else(|| {
            panic!("failed to parse quartic equation {:?}", comp4.equation)
        });
        assert!(
            (got - y).abs() < 1e-2,
            "quartic {:?} at x={x}: got {got}, expected {y}",
            comp4.equation
        );
    }

    // 5. Scatter chart SVG also renders the polynomial equation.
    let scatter_chart = Chart {
        kind: ChartKind::Scatter,
        series: vec![Series {
            name: "S".into(),
            xv: pts_quad.iter().map(|p| p.0).collect(),
            vals: pts_quad.iter().map(|p| p.1).collect(),
            trendlines: vec![tl2],
            ..Default::default()
        }],
        ..Default::default()
    };
    let scatter_svg = render_chart_svg(&scatter_chart, 640.0, 400.0, DateSystem::D1900);
    assert!(
        scatter_svg.contains(&comp_quad.equation),
        "scatter SVG must contain polynomial equation {:?}",
        comp_quad.equation
    );
    assert!(!scatter_svg.contains("多项式回归"));
}

#[test]
fn m5p3c_1502_winloss_sparkline_print_axis_respects_toggle_and_uses_midpoint() {
    let render_spark = |kind: SparkKind, vals: [f64; 4], axis: bool| {
        let mut wb = Workbook::new_blank();
        let sh = wb.sheet_mut(0);
        for (c, v) in vals.into_iter().enumerate() {
            sh.set(0, c as u32, num_cell(v));
        }
        sh.sparklines.push(Sparkline {
            r: 0,
            c: 4,
            rect: (0, 0, 0, 3),
            kind,
            negative: true,
            axis,
            ..Default::default()
        });
        sh.page.gridlines = false;
        sh.page.print_area = Some((0, 4, 0, 4));
        let layout = paginate(wb.sheet(0), &effective_page_setup(&wb, 0));
        page_ops(&wb, 0, &layout, 0)
    };

    // 1. Balanced Win/Loss with axis=true: axis sits at exact midpoint junction of +/- bars.
    let balanced = render_spark(SparkKind::WinLoss, [1.0, -1.0, 1.0, -1.0], true);
    assert_eq!(balanced.rects.len(), 4);
    assert_eq!(balanced.lines.len(), 1);
    let mid_y = balanced.rects[0].1;
    let neg_top = balanced.rects[1].1 + balanced.rects[1].3;
    assert!((mid_y - neg_top).abs() < 1e-3);
    assert!(
        (balanced.lines[0].1 - mid_y).abs() < 1e-3,
        "balanced WinLoss axis_y={} should match midpoint={mid_y}",
        balanced.lines[0].1
    );

    // 2. All-positive Win/Loss with axis=true: axis must STILL be at vertical midpoint (bar base),
    //    not dropped down to numeric 0 at the bottom padding edge.
    let positive = render_spark(SparkKind::WinLoss, [1.0, 2.0, 3.0, 4.0], true);
    assert_eq!(positive.rects.len(), 4);
    assert_eq!(positive.lines.len(), 1);
    let pos_mid = positive.rects[0].1;
    assert!(
        (positive.lines[0].1 - pos_mid).abs() < 1e-3,
        "all-positive WinLoss axis_y={} must sit at vertical midpoint={pos_mid}",
        positive.lines[0].1
    );

    // 3. Skewed Win/Loss [1, 1, 1, -100] with axis=true: axis must sit at vertical midpoint
    //    between positive and negative bars, not shifted toward the top by numeric -100.
    let skewed = render_spark(SparkKind::WinLoss, [1.0, 1.0, 1.0, -100.0], true);
    assert_eq!(skewed.rects.len(), 4);
    assert_eq!(skewed.lines.len(), 1);
    let skewed_mid = skewed.rects[0].1;
    let skewed_neg_top = skewed.rects[3].1 + skewed.rects[3].3;
    assert!((skewed_mid - skewed_neg_top).abs() < 1e-3);
    assert!(
        (skewed.lines[0].1 - skewed_mid).abs() < 1e-3,
        "skewed WinLoss axis_y={} must match bar junction midpoint={skewed_mid}",
        skewed.lines[0].1
    );

    // 4. Win/Loss with axis=false: MUST NOT emit any horizontal axis line!
    let no_axis = render_spark(SparkKind::WinLoss, [1.0, 1.0, 1.0, -100.0], false);
    assert_eq!(no_axis.rects.len(), 4);
    assert!(
        no_axis.lines.is_empty(),
        "WinLoss with axis=false must emit 0 axis lines, got {:?}",
        no_axis.lines
    );

    // 5. Control: Column sparkline preserves numeric zero axis when axis=true and omits when false.
    let col_on = render_spark(SparkKind::Column, [1.0, 1.0, 1.0, -100.0], true);
    assert_eq!(col_on.lines.len(), 1);
    let col_pos_base = col_on.rects[0].1;
    assert!(
        (col_on.lines[0].1 - col_pos_base).abs() < 1e-3,
        "Column axis_y={} must stay aligned with numeric zero base={col_pos_base}",
        col_on.lines[0].1
    );
    assert!(
        (col_on.lines[0].1 - skewed_mid).abs() > 1.0,
        "skewed Column numeric zero axis should differ from WinLoss midpoint"
    );
    let col_off = render_spark(SparkKind::Column, [1.0, 1.0, 1.0, -100.0], false);
    assert!(col_off.lines.is_empty());
}

#[test]
fn m5p3c_1653_proof_distinguishes_mixed_punct_advisory_from_fixable_repeat_punct() {
    let rules = ProofRules::default();
    let scan_one = |text: &str| {
        let mut sh = Sheet::new("S");
        sh.set(0, 0, text_cell(text));
        proof::scan(&sh, &rules)
    };

    // 1. Ellipsis is ignored (0 issues) and untouched by fix_text.
    assert!(scan_one("想想……").is_empty());
    assert_eq!(proof::fix_text("想想……", &rules), "想想……");

    // 2. Identical repeated CJK punctuation is RepeatPunct and auto-fixable.
    let dup = scan_one("两句。。");
    assert_eq!(dup.len(), 1);
    assert_eq!(dup[0].kind, ProofKind::RepeatPunct);
    let fixed_dup = proof::fix_text("两句。。", &rules);
    assert_eq!(fixed_dup, "两句。");
    assert!(scan_one(&fixed_dup).is_empty());

    // 3. Mixed adjacent CJK punctuation ("？！", "，。") cannot be auto-merged safely:
    //    must be reported with a distinct advisory-only kind (NOT RepeatPunct), and fix_text
    //    must keep the text unchanged.
    for sample in ["可以吗？！", "标点，。"] {
        let issues = scan_one(sample);
        assert_eq!(issues.len(), 1, "expected 1 advisory issue for {sample:?}");
        assert_ne!(
            issues[0].kind,
            ProofKind::RepeatPunct,
            "mixed adjacent punctuation {sample:?} must not be classified as auto-fixable RepeatPunct"
        );
        assert!(
            issues[0].kind.detail().contains("仅提示"),
            "advisory detail for {sample:?} should clarify manual review, got: {}",
            issues[0].kind.detail()
        );
        assert_eq!(
            proof::fix_text(sample, &rules),
            sample,
            "fix_text must not guess between mixed punctuation in {sample:?}"
        );
    }

    // 4. Cell with BOTH mixed punctuation and an auto-fixable identical repeat must surface
    //    the auto-fixable issue first; after fix_text, only the advisory mixed issue remains.
    let combo = scan_one("可以吗？！好的。。");
    assert_eq!(combo.len(), 1);
    assert_eq!(
        combo[0].kind,
        ProofKind::RepeatPunct,
        "auto-fixable RepeatPunct should take priority over earlier advisory mixed punctuation"
    );
    let combo_fixed = proof::fix_text("可以吗？！好的。。", &rules);
    assert_eq!(combo_fixed, "可以吗？！好的。");
    let after = scan_one(&combo_fixed);
    assert_eq!(after.len(), 1);
    assert_ne!(after[0].kind, ProofKind::RepeatPunct);
}

#[test]
fn m5p3c_1677_pdf_jpeg_crop_physically_strips_cropped_pixels_like_bmp() {
    // 20x10 two-color image: left 8 columns (40%) solid red, right 12 columns (60%) solid blue.
    let rgb_img = image::RgbImage::from_fn(20, 10, |x, _| {
        if x < 8 {
            image::Rgb([255u8, 0, 0])
        } else {
            image::Rgb([0u8, 0, 255])
        }
    });
    let mut jpg_cur = Cursor::new(Vec::new());
    rgb_img
        .write_to(&mut jpg_cur, image::ImageFormat::Jpeg)
        .expect("encode jpeg");
    let jpg = jpg_cur.into_inner();
    let bmp = encode_rgb_bmp(20, 10, rgb_img.as_raw());

    let dir = tempfile::tempdir().expect("tempdir");

    for (ext, raw) in [("jpg", &jpg), ("bmp", &bmp)] {
        // 1. Uncropped (0%): full 20x10 preserved, baked=false, no clip operator.
        let (full_img, full_baked) =
            image_embed::make_with_crop("full", ext, raw, [0.0; 4]).expect("full embed");
        assert!(!full_baked, "{ext} uncropped should not bake crop");
        assert_eq!((full_img.width, full_img.height), (20, 10));
        if ext == "jpg" {
            assert!(full_img.dct, "uncropped JPEG keeps DCTDecode passthrough");
            assert_eq!(full_img.data, *raw);
        }

        // 2. Left-cropped 40%: BOTH JPEG and BMP must physically strip cropped pixels to 12x10!
        let crop = [0.4_f32, 0.0, 0.0, 0.0];
        let (cropped_img, baked) =
            image_embed::make_with_crop("cropped", ext, raw, crop).expect("cropped embed");
        assert!(
            baked,
            "{ext} 40% crop must physically bake cropped pixels (baked_crop=true)"
        );
        assert_eq!(
            (cropped_img.width, cropped_img.height),
            (12, 10),
            "{ext} 40% left crop must reduce embedded dimensions from 20x10 to 12x10"
        );

        // Verify decoded pixels of the cropped object contain no red cropped region.
        let decoded_rgb: Vec<u8> = if cropped_img.dct {
            image::ImageReader::with_format(Cursor::new(&cropped_img.data), image::ImageFormat::Jpeg)
                .decode()
                .expect("decode cropped jpeg")
                .into_rgb8()
                .into_raw()
        } else {
            let mut v = Vec::new();
            flate2::read::ZlibDecoder::new(cropped_img.data.as_slice())
                .read_to_end(&mut v)
                .expect("inflate cropped rgb");
            v
        };
        assert_eq!(decoded_rgb.len(), 12 * 10 * 3);
        // Sample right-hand interior columns (away from original JPEG 8x8 block seam) -> solid blue.
        for y in 0..10usize {
            for x in 4..12usize {
                let p = &decoded_rgb[(y * 12 + x) * 3..(y * 12 + x) * 3 + 3];
                assert!(
                    p[2] > 200 && p[0] < 50,
                    "{ext} cropped pixel ({x},{y}) expected blue, got {p:?}"
                );
            }
        }

        // 3. End-to-end PDF export: cropped PDF embeds 12x10 only, never leaks original bytes.
        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(0, 0, num_cell(1.0));
        wb.sheet_mut(0).pictures.push(Picture {
            rect: (1, 0, 5, 3),
            part: format!("xl/media/crop40.{ext}"),
            ext: ext.into(),
            data: Some(Arc::new(raw.clone())),
            name: format!("pic_{ext}"),
            crop,
            ..Default::default()
        });
        let pdf_path = dir.path().join(format!("crop40_{ext}.pdf"));
        export_pdf_pages_with_fonts(&wb, 0, &pdf_path, subset_font(), None, None, None)
            .expect("export cropped pdf");
        let pdf_bytes = std::fs::read(&pdf_path).expect("read pdf");
        let pdf_text = String::from_utf8_lossy(&pdf_bytes);
        assert!(
            pdf_text.contains("/Width 12 /Height 10"),
            "{ext} cropped PDF must embed /Width 12 /Height 10"
        );
        assert!(
            !pdf_text.contains("/Width 20 /Height 10"),
            "{ext} cropped PDF must not embed uncropped /Width 20 /Height 10"
        );
        assert!(
            !pdf_bytes.windows(raw.len()).any(|w| w == raw.as_slice()),
            "{ext} cropped PDF must not leak full uncropped source bytes"
        );
        assert!(
            !pdf_text.contains(" re W n "),
            "{ext} physically cropped PDF image should not require display-only re W n clip"
        );
    }

    // 4. EXIF orientation=6 (90 deg CW) JPEG + 50% top crop:
    //    Stored 20x10 has left 10x10 red, right 10x10 blue.
    //    Upright (rotated 90 deg CW) is 10x20: top 10x10 red, bottom 10x10 blue.
    //    Cropping top 50% ([0, 0.5, 0, 0]) must yield upright 10x10 blue with no double-rotation cm.
    let raw_orient = image::RgbImage::from_fn(20, 10, |x, _| {
        if x < 10 {
            image::Rgb([255u8, 0, 0])
        } else {
            image::Rgb([0u8, 0, 255])
        }
    });
    let mut orient_cur = Cursor::new(Vec::new());
    raw_orient
        .write_to(&mut orient_cur, image::ImageFormat::Jpeg)
        .expect("encode orient jpeg");
    let exif6_jpg = inject_exif_orientation(&orient_cur.into_inner(), 6);
    assert_eq!(image_embed::exif_orientation(&exif6_jpg), 6);

    let (orient_img, orient_baked) =
        image_embed::make_with_crop("exif6", "jpg", &exif6_jpg, [0.0, 0.5, 0.0, 0.0])
            .expect("exif6 cropped");
    assert!(orient_baked, "EXIF-oriented cropped JPEG must bake crop");
    assert_eq!(
        (orient_img.width, orient_img.height),
        (10, 10),
        "EXIF-6 20x10 (upright 10x20) cropped 50% top must be 10x10"
    );
    let orient_rgb: Vec<u8> = if orient_img.dct {
        image::ImageReader::with_format(Cursor::new(&orient_img.data), image::ImageFormat::Jpeg)
            .decode()
            .expect("decode exif6 cropped jpeg")
            .into_rgb8()
            .into_raw()
    } else {
        let mut v = Vec::new();
        flate2::read::ZlibDecoder::new(orient_img.data.as_slice())
            .read_to_end(&mut v)
            .expect("inflate exif6 cropped rgb");
        v
    };
    // Interior of the 10x10 upright bottom half must be blue (not the cropped top red half).
    let center_px = &orient_rgb[(5 * 10 + 5) * 3..(5 * 10 + 5) * 3 + 3];
    assert!(
        center_px[2] > 200 && center_px[0] < 50,
        "EXIF-6 top-50%-cropped upright image center expected blue, got {center_px:?}"
    );

    let mut wb_exif = Workbook::new_blank();
    wb_exif.sheet_mut(0).set(0, 0, num_cell(1.0));
    wb_exif.sheet_mut(0).pictures.push(Picture {
        rect: (1, 0, 5, 3),
        part: "xl/media/exif6.jpg".into(),
        ext: "jpg".into(),
        data: Some(Arc::new(exif6_jpg.clone())),
        name: "exif6".into(),
        crop: [0.0, 0.5, 0.0, 0.0],
        ..Default::default()
    });
    let exif_pdf = dir.path().join("exif6_crop.pdf");
    export_pdf_pages_with_fonts(&wb_exif, 0, &exif_pdf, subset_font(), None, None, None)
        .expect("export exif6 pdf");
    let exif_pdf_bytes = std::fs::read(&exif_pdf).expect("read exif6 pdf");
    let exif_pdf_text = String::from_utf8_lossy(&exif_pdf_bytes);
    assert!(exif_pdf_text.contains("/Width 10 /Height 10"));
    assert!(
        !exif_pdf_text.contains("0 -1 1 0 0 1 cm"),
        "baked upright cropped JPEG must not apply EXIF-6 upright rotation a second time"
    );
}
