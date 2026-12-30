#![cfg(test)]
//! Checks what actually reaches the PDF content stream: which glyphs are drawn, in which colour,
//! and whether they stay inside the clip of their cell.
use super::*;
use crate::{
    Cell, Sheet, Value, Workbook,
    charts::{BlankPolicy, Chart, ChartKind, Series},
    currency::{self, CurrencyDisplayMode},
    pdf::Font,
    style::CellStyle,
    textbox::TextBox,
    xlsx,
};
use std::{collections::HashMap, io::Read};

fn regular() -> Font {
    Font::parse_static(include_bytes!("../../../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf")).unwrap()
}
fn bold() -> Font {
    Font::parse_static(include_bytes!("../../../../assets/fonts/subset/NotoSansSC-Bold.subset.ttf")).unwrap()
}

/// One text run as painted, in page points.
#[derive(Clone, Debug)]
struct Run {
    text: String,
    color: [f32; 3],
    /// Smallest rectangle around the glyph advances.
    bounds: [f32; 4],
    clip: Option<[f32; 4]>,
}

#[derive(Default)]
struct Painted {
    runs: Vec<Run>,
    /// Filled rectangles with their colour, in paint order.
    fills: Vec<([f32; 4], [f32; 3])>,
    ops: String,
}

fn streams(pdf: &[u8]) -> String {
    let mut out = String::new();
    let mut at = 0;
    while let Some(i) = pdf[at..].windows(8).position(|w| w == b"\nstream\n") {
        let start = at + i + 8;
        let end = start + pdf[start..].windows(9).position(|w| w == b"endstream").unwrap();
        let head = String::from_utf8_lossy(&pdf[start.saturating_sub(80)..start]).into_owned();
        let mut bytes = Vec::new();
        if head.contains("/FlateDecode") {
            let _ = flate2::read::ZlibDecoder::new(&pdf[start..end]).read_to_end(&mut bytes);
        } else {
            bytes.extend_from_slice(&pdf[start..end]);
        }
        if let Ok(text) = String::from_utf8(bytes)
            && (text.contains(" Tj") || text.contains(" re ") || text.contains(" l S"))
        {
            out.push_str(&text);
        }
        at = end;
    }
    out
}

/// A small PDF interpreter for the operators this writer uses.
fn painted(pdf: &[u8]) -> Painted {
    let faces = [regular(), bold()];
    let glyphs: Vec<HashMap<u16, char>> = faces
        .iter()
        .map(|f| (' '..='\u{ffff}').rev().filter_map(|c| f.has_char(c).then(|| (f.gid(c), c))).collect())
        .collect();
    let mut out = Painted { ops: streams(pdf), ..Default::default() };
    #[derive(Clone, Copy)]
    struct State {
        color: [f32; 3],
        clip: Option<[f32; 4]>,
    }
    let mut st = State { color: [0.; 3], clip: None };
    let mut saved = Vec::new();
    let mut args: Vec<&str> = Vec::new();
    let (mut rect, mut face, mut size, mut tm) = ([0f32; 4], 0usize, 0f32, [0f32; 6]);
    let ops = out.ops.clone();
    let num = |s: &&str| s.parse::<f32>().unwrap_or(f32::NAN);
    for tok in ops.split_ascii_whitespace() {
        let take = |n: usize| args[args.len().saturating_sub(n)..].iter().map(num).collect::<Vec<_>>();
        match tok {
            "q" => saved.push(st),
            "Q" => st = saved.pop().unwrap(),
            "re" => rect = take(4).try_into().unwrap(),
            "W" => st.clip = Some(rect),
            "rg" => st.color = take(3).try_into().unwrap(),
            "f" => out.fills.push((rect, st.color)),
            "Tf" => {
                face = usize::from(args[args.len() - 2] == "/F2");
                size = num(&args[args.len() - 1]);
            }
            "Tm" => tm = take(6).try_into().unwrap(),
            "Tj" => {
                let hex = args[args.len() - 1].trim_matches(['<', '>']);
                let ids: Vec<u16> =
                    (0..hex.len() / 4).map(|i| u16::from_str_radix(&hex[i * 4..i * 4 + 4], 16).unwrap()).collect();
                // A missing glyph becomes U+FFFD, which no assertion accepts.
                let text: String = ids.iter().map(|g| glyphs[face].get(g).copied().unwrap_or('\u{fffd}')).collect();
                let w = faces[face].text_width(&text, size);
                let pts = [(0., 0.), (w, 0.), (0., size * 0.7), (w, size * 0.7)]
                    .map(|(x, y)| (tm[0] * x + tm[2] * y + tm[4], tm[1] * x + tm[3] * y + tm[5]));
                let lo = |f: fn(&(f32, f32)) -> f32| pts.iter().map(f).fold(f32::INFINITY, f32::min);
                let hi = |f: fn(&(f32, f32)) -> f32| pts.iter().map(f).fold(f32::NEG_INFINITY, f32::max);
                out.runs.push(Run {
                    text,
                    color: st.color,
                    bounds: [lo(|p| p.0), lo(|p| p.1), hi(|p| p.0), hi(|p| p.1)],
                    clip: st.clip,
                });
            }
            _ => {
                args.push(tok);
                continue;
            }
        }
        args.clear();
    }
    out
}

fn export(w: &Workbook) -> Painted {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("out.pdf");
    export_pdf_pages_with_fonts(w, 0, &p, regular(), Some(bold()), None, None).unwrap();
    painted(&std::fs::read(&p).unwrap())
}

fn reopen(w: &Workbook) -> Workbook {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("book.xlsx");
    xlsx::save(&p, w).unwrap();
    xlsx::load(&p).unwrap()
}

fn num(sh: &mut Sheet, r: u32, c: u32, v: f64) {
    sh.set(r, c, Cell { value: Value::Number(v), formula: None });
}
fn styled(w: &mut Workbook, r: u32, c: u32, v: f64, st: CellStyle) {
    let id = w.styles.intern(st);
    let sh = w.sheet_mut(0);
    num(sh, r, c, v);
    sh.set_style(r, c, id);
}
fn fmt(f: &str) -> CellStyle {
    CellStyle { format: f.into(), ..Default::default() }
}

/// Text painted inside the cell that starts at column `c`, row `r`, plus whether every glyph
/// lies inside the horizontal clip.
fn cell_text(p: &Painted, w: &Workbook, r: u32, c: u32) -> (String, bool) {
    let sh = w.sheet(0);
    let setup = effective_page_setup(w, 0);
    let (left, _, top, _) = margins_pt(&setup);
    let page = paginate(sh, &setup).page_size;
    let x0 = left + (0..c).map(|i| col_w(sh, i)).sum::<f32>() * 0.75;
    let y1 = page.1 - top - (0..r).map(|i| row_h(sh, i)).sum::<f32>() * 0.75;
    let y0 = y1 - row_h(sh, r) * 0.75;
    let mut hits: Vec<&Run> = p
        .runs
        .iter()
        .filter(|t| t.clip.is_some_and(|k| (k[0] - x0).abs() < 0.1 && k[1] < y1 - 0.5 && k[1] + k[3] > y0 + 0.5))
        .collect();
    hits.sort_by(|a, b| a.bounds[0].total_cmp(&b.bounds[0]));
    let inside = hits.iter().all(|t| {
        let k = t.clip.unwrap();
        t.bounds[0] >= k[0] - 0.05 && t.bounds[2] <= k[0] + k[2] + 0.6
    });
    (hits.iter().map(|t| t.text.as_str()).collect(), inside)
}

#[test]
fn m5p1_1200_narrow_columns_print_hashes_instead_of_cutting_sign_or_cents() {
    let formats = [
        currency::quick_currency_format_by_code("CNY"),
        currency::quick_accounting_format_by_code("CNY"),
        currency::build_accounting_format(currency::find_by_code("CNY").unwrap(), CurrencyDisplayMode::IsoCode, 2),
        "#,##0.00".to_owned(),
        "0.00;[Red]-0.00".to_owned(),
    ];
    let mut w = Workbook::new_blank();
    for (c, px) in [72., 72., 145., 72.].into_iter().enumerate() {
        w.sheet_mut(0).cols.set(c as u32, px);
    }
    for (i, f) in formats.iter().enumerate() {
        for (j, v) in [123_456.78, -123_456.78].into_iter().enumerate() {
            let r = (i * 2 + j) as u32;
            styled(&mut w, r, 0, v, fmt(f));
            // The same amounts with every alignment and wrapping still have nowhere to go.
            styled(&mut w, r, 1, v, CellStyle { halign: [1, 2][j], wrap: i % 2 == 0, bold: true, ..fmt(f) });
            styled(&mut w, r, 2, v, fmt(f));
            w.sheet_mut(0).set(r, 3, Cell { value: Value::Text("ok".into()), formula: None });
        }
    }
    for w in [w.clone(), reopen(&w)] {
        let p = export(&w);
        for r in 0..10 {
            let full = w.display_cell(0, r, 0);
            let full: String = full.split_whitespace().collect();
            for c in 0..3 {
                let (text, inside) = cell_text(&p, &w, r, c);
                let text: String = text.split_whitespace().collect();
                assert!(inside, "row {r} column {c} is cut by its cell: {text:?}");
                if c == 2 {
                    assert_eq!(text, full, "row {r} fits the wide column");
                } else {
                    assert!(
                        text == full || (!text.is_empty() && text.chars().all(|ch| ch == '#')),
                        "row {r} column {c} shows {text:?} instead of {full:?}"
                    );
                }
            }
        }
        // 72 px has room for eight digits at most, so the signed currency amounts cannot be there.
        assert!(cell_text(&p, &w, 1, 0).0.starts_with("##"));
        assert!(cell_text(&p, &w, 3, 0).0.starts_with("##"));
    }
}

#[test]
fn m5p1_1200_rotated_stacked_and_shrunk_amounts_are_whole_or_marked() {
    let mut w = Workbook::new_blank();
    let money = currency::quick_currency_format_by_code("CNY");
    w.sheet_mut(0).rows.set(0, 24.);
    w.sheet_mut(0).rows.set(1, 220.);
    for r in 0..2 {
        styled(&mut w, r, 0, -123_456.78, CellStyle { rotation: 90, ..fmt(&money) });
        styled(&mut w, r, 1, -123_456.78, CellStyle { vertical_text: true, ..fmt("0.0") });
        styled(&mut w, r, 2, -123_456.78, CellStyle { shrink_to_fit: true, ..fmt(&money) });
        styled(&mut w, r, 3, 123_456_789_012., CellStyle::default());
    }
    w.sheet_mut(0).cols.set(2, 40.);
    w.sheet_mut(0).cols.set(3, 40.);
    let p = export(&w);
    assert!(cell_text(&p, &w, 0, 0).0.chars().all(|c| c == '#'), "{:?}", cell_text(&p, &w, 0, 0));
    assert_eq!(cell_text(&p, &w, 1, 0).0, "-¥123,456.78");
    let stacked = |r| {
        let (text, _) = cell_text(&p, &w, r, 1);
        text
    };
    assert!(stacked(0).chars().all(|c| c == '#'), "{:?}", stacked(0));
    assert_eq!(stacked(1).chars().count(), 9);
    assert!(!stacked(1).contains('#'));
    // Shrink to fit keeps the amount, as in Excel.
    let (small, inside) = cell_text(&p, &w, 0, 2);
    assert_eq!((small.as_str(), inside), ("-¥123,456.78", true));
    // General numbers fall back to a shorter scientific form or to the marks.
    let (general, inside) = cell_text(&p, &w, 0, 3);
    assert!(inside && (general.contains('E') || general.chars().all(|c| c == '#')), "{general:?}");
}

#[test]
fn m5p1_1200_center_across_selection_borrows_blank_neighbours_only() {
    let money = CellStyle { halign: 4, ..fmt("\"¥\"#,##0.00") };
    let mut w = Workbook::new_blank();
    let id = w.styles.intern(money.clone());
    for r in 0..2 {
        styled(&mut w, r, 0, -123_456.78, money.clone());
        for c in 1..3 {
            w.sheet_mut(0).set_style(r, c, id);
        }
    }
    // A value next to it ends the span.
    num(w.sheet_mut(0), 1, 1, 5.);
    for c in 0..3 {
        w.sheet_mut(0).cols.set(c, 40.);
    }
    let p = export(&w);
    let runs: Vec<_> = p.runs.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(runs.iter().filter(|t| **t == "-¥123,456.78").count(), 1, "{runs:?}");
    assert!(runs.iter().any(|t| t.starts_with("##")), "{runs:?}");
    let whole = p.runs.iter().find(|r| r.text == "-¥123,456.78").unwrap();
    let clip = whole.clip.unwrap();
    assert!(whole.bounds[0] >= clip[0] && whole.bounds[2] <= clip[0] + clip[2] + 0.6);
}

#[test]
fn m5p1_1199_currency_without_a_glyph_prints_its_iso_code() {
    let mut w = Workbook::new_blank();
    for c in 0..4 {
        w.sheet_mut(0).cols.set(c, 150.);
    }
    let codes = [
        "THB", "INR", "RUB", "TRY", "AMD", "AZN", "BDT", "GEL", "GHS", "KHR", "KZT", "PYG", "UAH", "KRW", "USD", "CNY",
    ];
    for (r, code) in codes.iter().enumerate() {
        let r = r as u32;
        styled(&mut w, r, 0, -1234.5, fmt(&currency::quick_currency_format_by_code(code)));
        styled(&mut w, r, 1, 1234.5, fmt(&currency::quick_accounting_format_by_code(code)));
        styled(&mut w, r, 2, 1234.5, CellStyle { bold: true, ..fmt(&currency::quick_currency_format_by_code(code)) });
        let iso = currency::build_accounting_format(currency::find_by_code(code).unwrap(), CurrencyDisplayMode::IsoCode, 2);
        styled(&mut w, r, 3, 1234.5, fmt(&iso));
    }
    let p = export(&w);
    for (r, code) in codes.iter().enumerate() {
        let symbol = currency::get(currency::find_by_code(code).unwrap()).symbol;
        let shown = if matches!(*code, "USD" | "CNY") { symbol } else { code };
        let tail = if matches!(*code, "PYG" | "KRW") { "1,235" } else { "1,234.50" };
        for c in 0..3 {
            let (text, inside) = cell_text(&p, &w, r as u32, c);
            let text: String = text.split_whitespace().collect();
            let sign = if c == 0 { "-" } else { "" };
            assert_eq!(text, format!("{sign}{shown}{tail}"), "{code} column {c}");
            assert!(inside, "{code} column {c}");
        }
        assert!(cell_text(&p, &w, r as u32, 3).0.contains(code));
    }
    assert!(p.runs.iter().all(|r| !r.text.contains('\u{fffd}')));
    // The longer code counts when deciding whether an amount fits.
    let mut w = Workbook::new_blank();
    w.sheet_mut(0).cols.set(0, 62.);
    styled(&mut w, 0, 0, 1234.5, fmt(&currency::quick_currency_format_by_code("THB")));
    styled(&mut w, 1, 0, 1234.5, fmt(&currency::quick_currency_format_by_code("USD")));
    let p = export(&w);
    assert!(cell_text(&p, &w, 0, 0).0.chars().all(|c| c == '#'), "{:?}", cell_text(&p, &w, 0, 0));
    assert_eq!(cell_text(&p, &w, 1, 0).0, "$1,234.50");
}

#[test]
fn m5p1_1199_chart_labels_and_axis_keep_the_currency_too() {
    let mut w = Workbook::new_blank();
    let mut ch = Chart {
        kind: ChartKind::Column,
        anchor: (0, 0, 18, 6),
        series: vec![Series { vals: vec![100., 250.], cats: vec!["A".into(), "B".into()], ..Default::default() }],
        ..Default::default()
    };
    ch.show_labels = true;
    ch.y_axis.num_fmt = "[$฿-41E]#,##0".into();
    ch.label_opts.num_fmt = "[$฿-41E]#,##0".into();
    w.sheet_mut(0).charts.push(ch);
    w.sheet_mut(0).page.print_area = Some((0, 0, 19, 7));
    let p = export(&w);
    let texts: Vec<&str> = p.runs.iter().map(|r| r.text.as_str()).collect();
    assert!(texts.iter().any(|t| *t == "THB250"), "{texts:?}");
    assert!(texts.iter().any(|t| *t == "THB100"), "{texts:?}");
    assert!(texts.iter().all(|t| !t.contains('\u{fffd}')), "{texts:?}");
}

fn luma(c: [f32; 3]) -> f32 {
    c[0] * 0.299 + c[1] * 0.587 + c[2] * 0.114
}
/// Colour under the middle of a run: the last fill covering it, or white paper.
fn ground(p: &Painted, r: &Run) -> [f32; 3] {
    let (x, y) = ((r.bounds[0] + r.bounds[2]) / 2., (r.bounds[1] + r.bounds[3]) / 2.);
    p.fills
        .iter()
        .rev()
        .find(|(b, _)| x >= b[0] && x <= b[0] + b[2] && y >= b[1] && y <= b[1] + b[3])
        .map_or([1.; 3], |f| f.1)
}

#[test]
fn m5p1_1278_light_amounts_stay_readable_when_the_fill_is_dropped() {
    let mut w = Workbook::new_blank();
    let dark = Some([10, 20, 56]);
    let white = CellStyle { color: [255; 3], fill: dark, ..Default::default() };
    styled(&mut w, 0, 0, 7290., white.clone());
    styled(&mut w, 1, 0, 7290., CellStyle { color: [240, 244, 200], fill: dark, ..Default::default() });
    // No fill at all: light text on paper.
    styled(&mut w, 2, 0, 7290., CellStyle { color: [250, 250, 210], ..Default::default() });
    // Characters formatted on their own, and stacked text, take the same route.
    let id = w.styles.intern(white.clone());
    let sh = w.sheet_mut(0);
    sh.set(3, 0, Cell { value: Value::Text("A7290".into()), formula: None });
    sh.set_style(3, 0, id);
    let run = |text: &str, bold| crate::richtext::RichRun { bold, color: Some([255; 3]), ..crate::richtext::RichRun::plain(text) };
    sh.rich.insert((3, 0), vec![run("A", true), run("7290", false)]);
    sh.textboxes.push(TextBox {
        text: "7290".into(),
        from: (3, 0, 1, 0),
        to: (6, 0, 5, 0),
        fill: dark,
        color: [255; 3],
        ..Default::default()
    });
    styled(&mut w, 6, 0, 7290., CellStyle { color: [192, 0, 0], ..Default::default() });
    for (bw, draft) in [(false, false), (true, false), (false, true), (true, true)] {
        w.sheet_mut(0).page.black_and_white = bw;
        w.sheet_mut(0).page.draft = draft;
        let p = export(&w);
        let shown: Vec<_> = p.runs.iter().filter(|r| r.text.contains('7')).collect();
        assert_eq!(shown.len(), 6, "bw={bw} draft={draft}");
        for r in &shown {
            let light_on_paper = !bw && r.color[2] > 0.8 && r.color[0] > 0.97 && r.color[0] < 0.99;
            let gap = (luma(r.color) - luma(ground(&p, r))).abs();
            // Colour that has no fill keeps the user's choice unless the page is black and white.
            assert!(gap > 0.45 || light_on_paper, "bw={bw} draft={draft} {r:?} on {:?}", ground(&p, r));
        }
        if !bw {
            // The colour of dark text does not change in a draft.
            assert!(shown.iter().any(|r| (r.color[0] - 192. / 255.).abs() < 0.01 && r.color[1] == 0.));
        }
        if !bw && !draft {
            assert!(shown.iter().any(|r| r.color == [1.; 3]), "the normal page keeps white on dark");
        }
    }
}

fn radar_book(filled: bool, blank: BlankPolicy, second: Option<f64>) -> Workbook {
    let mut w = Workbook::new_blank();
    let sh = w.sheet_mut(0);
    for (r, v) in [Some(5.), second, Some(8.), Some(3.)].into_iter().enumerate() {
        if let Some(v) = v {
            num(sh, r as u32, 0, v);
        }
    }
    sh.name = "明细".into();
    let mut ch = Chart {
        kind: ChartKind::Radar,
        anchor: (4, 1, 18, 6),
        legend: false,
        series: vec![Series { val_ref: "'明细'!$A$1:$A$4".into(), color: Some([190, 11, 43]), ..Default::default() }],
        ..Default::default()
    };
    ch.radar_style = if filled { "filled" } else { "standard" }.into();
    ch.style.blank_policy = blank;
    sh.page.print_area = Some((0, 0, 19, 7));
    crate::charts::refresh_chart_from_sheets(&mut ch, &w.sheets, 0, Some(&w.styles), w.date_system);
    w.sheet_mut(0).charts.push(ch);
    w.sheet_mut(0).charts_dirty = true;
    w
}

#[test]
fn m5p1_1268_radar_gap_never_writes_nan_and_leaves_the_page_readable() {
    for filled in [false, true] {
        for policy in [BlankPolicy::Gap, BlankPolicy::Zero, BlankPolicy::Span] {
            for w in [radar_book(filled, policy, None), reopen(&radar_book(filled, policy, None))] {
                let p = export(&w);
                for bad in ["NaN", "inf"] {
                    assert!(!p.ops.contains(bad), "filled={filled} {policy:?}: {bad} in the page");
                }
                let amounts: Vec<&str> = p.runs.iter().map(|r| r.text.as_str()).collect();
                for v in ["5", "8", "3"] {
                    assert!(amounts.contains(&v), "filled={filled} {policy:?}: {amounts:?}");
                }
                // The series outline, in the page's own operators.
                let edges = p
                    .ops
                    .lines()
                    .filter(|l| l.starts_with("0.745 0.043 0.169 RG 1.20 w") && l.ends_with("l S"))
                    .count();
                let want = match (filled, policy) {
                    // Excel leaves a gap open on a line radar and fills an area from the centre.
                    (false, BlankPolicy::Gap) => 2,
                    (_, BlankPolicy::Span) => 3,
                    _ => 4,
                };
                assert_eq!(edges, want, "filled={filled} {policy:?}");
            }
        }
        let full = export(&radar_book(filled, BlankPolicy::Gap, Some(6.)));
        assert!(!full.ops.contains("NaN"));
        assert_eq!(full.ops.lines().filter(|l| l.starts_with("0.745 0.043 0.169 RG 1.20 w")).count(), 4);
    }
}

#[test]
fn m5p1_1268_page_primitives_skip_points_that_are_not_finite() {
    let mut page = crate::pdf::Page::new(200., 200.);
    page.line(1., 1., f32::NAN, 5., 1., [0; 3]);
    page.line_styled(1., 1., f32::INFINITY, 5., 1., [0; 3], &[1., 2.]);
    page.rect_fill(f32::NAN, 1., 5., 5., [0; 3]);
    page.rect_fill_alpha(1., f32::NAN, 5., 5., [0; 3], 0.5);
    page.poly(&[(1., 1.), (f32::NAN, 2.), (3., 3.)], [0; 3], true);
    page.poly_styled(&[(1., 1.), (2., f32::INFINITY)], 1., [0; 3], &[], false, 1.);
    assert!(!page.ops.contains("NaN") && !page.ops.contains("inf"), "{}", page.ops);
    page.line(1., 1., 4., 5., 1., [0; 3]);
    assert!(page.ops.contains("4.00 5.00 l S"));
}

fn linked_book() -> Workbook {
    let mut w = Workbook::new_blank();
    let mut other = Sheet::new("明细 (2)");
    num(&mut other, 1, 1, 620.);
    w.sheet_mut(0).name = "Sheet1".into();
    w.sheets.push(other);
    let id = w.styles.intern(fmt("\"¥\"#,##0.00;[Red]-\"¥\"#,##0.00"));
    num(w.sheet_mut(0), 0, 0, 620.);
    w.sheet_mut(0).set_style(0, 0, id);
    let tb = |n: u32, text: &str, link: &str| TextBox {
        id: 10 + n,
        name: format!("T{n}"),
        text: text.into(),
        textlink: link.into(),
        from: (2, 0, 1 + n * 3, 0),
        to: (6, 0, 3 + n * 3, 0),
        ..Default::default()
    };
    w.sheet_mut(0).textboxes = vec![
        tb(0, "¥620.00", "Sheet1!$A$1"),
        tb(1, "620", "='明细 (2)'!$B$2"),
        tb(2, "620 static", ""),
        tb(3, "620 other file", "[1]Sheet1!$A$1"),
        tb(4, "620 lost", "Sheet1!#REF!"),
    ];
    w.sheet_mut(0).textboxes_dirty = true;
    w
}

#[test]
fn m5p1_1306_linked_shapes_print_the_current_amount_of_their_cell() {
    let texts = |w: &Workbook| export(w).runs.into_iter().map(|r| r.text).collect::<Vec<_>>();
    let mut w = reopen(&linked_book());
    let first = texts(&w);
    assert_eq!(first.iter().filter(|t| *t == "¥620.00").count(), 2, "{first:?}");
    num(w.sheet_mut(0), 0, 0, -840.);
    num(w.sheet_mut(1), 1, 1, 9310.);
    w.dirty = true;
    let saved = reopen(&w);
    let boxes = &saved.sheet(0).textboxes;
    assert_eq!(boxes[0].text, "-¥840.00");
    assert_eq!(boxes[1].text, "9310");
    assert_eq!(boxes[2].text, "620 static");
    assert_eq!(boxes[3].text, "620 other file");
    assert_eq!(boxes[4].text, "620 lost");
    for w in [w.clone(), saved] {
        let t = texts(&w);
        assert_eq!(t.iter().filter(|t| *t == "-¥840.00").count(), 2, "{t:?}");
        assert!(!t.iter().any(|t| t == "¥620.00" || t == "620"), "{t:?}");
        assert!(t.iter().any(|t| t == "9310"), "{t:?}");
        // Without a readable local cell the saved text is all there is.
        for keep in ["620 static", "620 other file", "620 lost"] {
            assert!(t.iter().any(|t| t == keep), "{keep}: {t:?}");
        }
        assert_eq!(w.sheet(0).textboxes[0].textlink, "Sheet1!$A$1");
    }
}

#[test]
fn m5p1_1306_link_names_stay_in_their_own_sheet_and_workbook() {
    let mut w = linked_book();
    w.names.push(("Amount".into(), None, "Sheet1!$A$1".into()));
    w.names.push(("Amount".into(), Some(1), "$B$2".into()));
    num(w.sheet_mut(1), 1, 1, 9310.);
    let shown = |link: &str| {
        TextBox { textlink: link.into(), text: "saved".into(), ..Default::default() }
            .shown_text(&w, 0)
            .into_owned()
    };
    assert_eq!(shown("=Amount"), "¥620.00");
    assert_eq!(shown("='明细 (2)'!Amount"), "9310");
    for link in ["[1]Sheet1!Amount", "Deleted!Amount", "Sheet1!A1:B3"] {
        assert_eq!(shown(link), "saved", "{link}");
    }
}
