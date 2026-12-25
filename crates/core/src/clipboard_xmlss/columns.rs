//! Excel XML Spreadsheet representation of one or more complete worksheet columns.
use crate::model::{Cell, Value, Workbook};
use crate::style::StyleTable;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

const LAST_ROW: u32 = 1_048_575;

/// Escape text or attribute values for SpreadsheetML 2003 (`XML Spreadsheet`).
///
/// Escapes `&`, `<`, `>`, `"`, plus `\t`/`\n`/`\r` as `&#9;`/`&#10;`/`&#13;` (preserving
/// whitespace inside attributes under XML 1.0 §3.3.3 normalization), and strips XML 1.0
/// forbidden characters (`\0`, other C0 controls `\x01..=\x1f`, `\u{FFFE}`, `\u{FFFF}`).
pub fn escape_xmlss_into(out: &mut String, s: &str) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut last = 0usize;
    let mut i = 0usize;
    while i < len {
        let b = bytes[i];
        let (rep, skip) = match b {
            b'&' => ("&amp;", 1),
            b'<' => ("&lt;", 1),
            b'>' => ("&gt;", 1),
            b'"' => ("&quot;", 1),
            b'\t' => ("&#9;", 1),
            b'\n' => ("&#10;", 1),
            b'\r' => ("&#13;", 1),
            0x00..=0x1f => ("", 1),
            0xef if i + 2 < len
                && bytes[i + 1] == 0xbf
                && matches!(bytes[i + 2], 0xbe | 0xbf) =>
            {
                ("", 3)
            }
            _ => {
                i += 1;
                continue;
            }
        };
        if i > last {
            out.push_str(&s[last..i]);
        }
        out.push_str(rep);
        i += skip;
        last = i;
    }
    if last < len {
        out.push_str(&s[last..]);
    }
}

fn rgb([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

fn pattern_name(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "solid" => "Solid",
        "darkGray" => "Gray75",
        "mediumGray" => "Gray50",
        "lightGray" => "Gray25",
        "gray125" => "Gray125",
        "gray0625" => "Gray0625",
        "darkHorizontal" => "HorzStripe",
        "darkVertical" => "VertStripe",
        "darkUp" => "DiagStripe",
        "darkDown" => "ReverseDiagStripe",
        "darkGrid" => "DiagCross",
        "darkTrellis" => "ThickDiagCross",
        "lightHorizontal" => "ThinHorzStripe",
        "lightVertical" => "ThinVertStripe",
        "lightUp" => "ThinDiagStripe",
        "lightDown" => "ThinReverseDiagStripe",
        "lightGrid" => "ThinHorzCross",
        "lightTrellis" => "ThinDiagCross",
        _ => return None,
    })
}

fn xmlss_border(style: &str) -> (&'static str, u8) {
    match style {
        "none" => ("None", 0),
        "double" => ("Double", 3),
        "dashed" => ("Dash", 1),
        "mediumDashed" => ("Dash", 2),
        "dotted" => ("Dot", 1),
        "dashDot" => ("DashDot", 1),
        "mediumDashDot" => ("DashDot", 2),
        "dashDotDot" => ("DashDotDot", 1),
        "mediumDashDotDot" => ("DashDotDot", 2),
        "slantDashDot" => ("SlantDashDot", 2),
        "hair" => ("Continuous", 0),
        "medium" => ("Continuous", 2),
        "thick" => ("Continuous", 3),
        _ => ("Continuous", 1),
    }
}

/// Map a `Border::style` code (`0..=13`) to SpreadsheetML `(LineStyle, Weight)`.
pub fn xmlss_border_style(style: u8) -> (&'static str, u8) {
    xmlss_border(crate::style::Border::ooxml_name(style))
}

fn write_style(xml: &mut String, id: u16, styles: &StyleTable) {
    let s = styles.get(id);
    if id == 0 {
        xml.push_str("<Style ss:ID=\"Default\" ss:Name=\"Normal\">");
    } else {
        write!(xml, "<Style ss:ID=\"s{id}\">").unwrap();
    }
    let h = [
        "Automatic",
        "Left",
        "Center",
        "Right",
        "CenterAcrossSelection",
        "Distributed",
    ]
    .get(s.halign as usize)
    .unwrap_or(&"Automatic");
    let v = ["Bottom", "Top", "Center", "Bottom"]
        .get(s.valign as usize)
        .unwrap_or(&"Bottom");
    write!(xml, "<Alignment ss:Horizontal=\"{h}\" ss:Vertical=\"{v}\"").unwrap();
    if s.wrap {
        xml.push_str(" ss:WrapText=\"1\"");
    }
    if s.shrink_to_fit {
        xml.push_str(" ss:ShrinkToFit=\"1\"");
    }
    if s.rotation != 0 {
        write!(xml, " ss:Rotate=\"{}\"", s.rotation.clamp(-90, 90)).unwrap();
    }
    if s.vertical_text {
        xml.push_str(" ss:VerticalText=\"1\"");
    }
    if s.indent != 0 {
        write!(xml, " ss:Indent=\"{}\"", s.indent).unwrap();
    }
    xml.push_str("/><Borders>");
    for (position, b) in ["Left", "Right", "Top", "Bottom"]
        .into_iter()
        .zip(&s.border)
    {
        if b.is_none() { continue; }
        let (line, weight) = xmlss_border_style(b.style);
        write!(xml, "<Border ss:Position=\"{position}\" ss:LineStyle=\"{line}\" ss:Weight=\"{weight}\" ss:Color=\"{}\"/>", rgb(b.color)).unwrap();
    }
    if let Some(d) = styles.diag_of(id) {
        let (line, weight) = xmlss_border(&d.style);
        for (position, enabled) in [("DiagonalLeft", d.down), ("DiagonalRight", d.up)] {
            if enabled {
                write!(xml, "<Border ss:Position=\"{position}\" ss:LineStyle=\"{line}\" ss:Weight=\"{weight}\" ss:Color=\"{}\"/>", rgb(d.color)).unwrap();
            }
        }
    }
    xml.push_str("</Borders><Font");
    if !s.font.is_empty() {
        xml.push_str(" ss:FontName=\"");
        escape_xmlss_into(xml, &s.font);
        xml.push('"');
    }
    if s.size.is_finite() && s.size > 0.0 {
        write!(xml, " ss:Size=\"{}\"", s.size).unwrap();
    }
    write!(xml, " ss:Color=\"{}\"", rgb(s.color)).unwrap();
    if s.bold {
        xml.push_str(" ss:Bold=\"1\"");
    }
    if s.italic {
        xml.push_str(" ss:Italic=\"1\"");
    }
    xml.push_str(super::underline_attribute(s));
    if s.strikethrough {
        xml.push_str(" ss:StrikeThrough=\"1\"");
    }
    xml.push_str("/>");
    write_interior(xml, styles, id);
    if !s.format.is_empty() {
        xml.push_str("<NumberFormat ss:Format=\"");
        escape_xmlss_into(xml, &s.format);
        xml.push_str("\"/>");
    }
    write!(
        xml,
        "<Protection ss:Protected=\"{}\" x:HideFormula=\"{}\"/></Style>",
        u8::from(s.locked),
        u8::from(s.hidden)
    )
    .unwrap();
}

/// Write the same SpreadsheetML fill for rectangular and whole-column copies.
pub fn write_interior(xml: &mut String, styles: &StyleTable, id: u16) {
    let s = styles.get(id);
    let effective = styles.display_pattern_of(id);
    let pattern = effective
        .as_deref()
        .and_then(|p| Some((p, pattern_name(&p.kind)?)));
    if let Some((p, name)) = pattern.filter(|(_, name)| *name != "Solid") {
        write!(xml, "<Interior ss:Pattern=\"{name}\"").unwrap();
        // SpreadsheetML Color is the background; OOXML fgColor is the ink.
        if let Some(bg) = p.bg {
            write!(xml, " ss:Color=\"{}\"", rgb(bg)).unwrap();
        }
        if let Some(fg) = p.fg {
            write!(xml, " ss:PatternColor=\"{}\"", rgb(fg)).unwrap();
        }
        xml.push_str("/>");
    } else if let Some(color) = s.fill.or_else(|| pattern.and_then(|(p, _)| p.fg)) {
        write!(
            xml,
            "<Interior ss:Color=\"{}\" ss:Pattern=\"Solid\"/>",
            rgb(color)
        )
        .unwrap();
    }
}

fn style_attr(xml: &mut String, ids: &mut BTreeSet<u16>, id: u16) {
    ids.insert(id);
    if id == 0 {
        xml.push_str(" ss:StyleID=\"Default\"");
    } else {
        write!(xml, " ss:StyleID=\"s{id}\"").unwrap();
    }
}

#[allow(clippy::too_many_arguments)]
fn write_cell(
    wb: &Workbook,
    xml: &mut String,
    cell: Option<&Cell>,
    r: u32,
    c: u32,
    is_date: bool,
    quote: bool,
    hide_formula: bool,
) {
    let Some(cell) = cell else {
        xml.push_str("/>");
        return;
    };
    if !hide_formula
        && let Some(f) = &cell.formula
    {
        let prepared = super::prepare_formula_for_xmlss(wb, f);
        let formula = super::a1_to_r1c1(prepared.as_ref(), r, c);
        xml.push_str(" ss:Formula=\"");
        escape_xmlss_into(xml, &formula);
        xml.push('"');
    }
    match &cell.value {
        Value::Empty => {
            xml.push_str("/>");
        }
        Value::Text(t) => {
            let ticked = if quote { " x:Ticked=\"1\"" } else { "" };
            write!(xml, "><Data ss:Type=\"String\"{ticked}>").unwrap();
            escape_xmlss_into(xml, t);
            xml.push_str("</Data></Cell>");
        }
        Value::Bool(b) => {
            write!(
                xml,
                "><Data ss:Type=\"Boolean\">{}</Data></Cell>",
                u8::from(*b)
            )
            .unwrap();
        }
        Value::Number(n) if n.is_finite() => {
            if is_date
                && let Some(iso) = super::serial_to_iso(wb.date_system, *n)
            {
                write!(xml, "><Data ss:Type=\"DateTime\">{iso}</Data></Cell>").unwrap();
            } else {
                let v = if *n == 0.0 { 0.0 } else { *n };
                write!(xml, "><Data ss:Type=\"Number\">{v}</Data></Cell>").unwrap();
            }
        }
        Value::Number(_) => {
            xml.push_str("><Data ss:Type=\"Error\">#NUM!</Data></Cell>");
        }
        Value::Error(e) => {
            xml.push_str("><Data ss:Type=\"Error\">");
            escape_xmlss_into(xml, e.text());
            xml.push_str("</Data></Cell>");
        }
    }
}

/// Encode the entire logical selection with ss:Index on occupied rows/cells.
/// No matrix is allocated. Merges straddling the column boundary are omitted as merge tags
/// while their cells inside `c1..=c2` remain encoded (matching WPS/Excel).
pub fn sparse_column_xmlss(wb: &Workbook, si: usize, rect: (u32, u32, u32, u32)) -> Option<String> {
    let (r1, c1, r2, c2) = rect;
    if (r1, r2) != (0, LAST_ROW) || c1 > c2 || c2 >= 16_384 {
        return None;
    }
    let sh = wb.sheets.get(si)?;
    let mut rows: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (key, _) in sh.iter_rect_views(rect) {
        rows.entry(key.row).or_default().push(key.col);
    }
    for (key, _) in sh.styles.iter_rect(rect) {
        rows.entry(key.row).or_default().push(key.col);
    }
    let mut merges = Vec::new();
    for &(a, b, z, d) in &sh.merges {
        if d < c1 || b > c2 || b < c1 || d > c2 {
            continue;
        }
        if a > z || z > LAST_ROW {
            return None;
        }
        rows.entry(a).or_default().push(b);
        merges.push((a, b, z, d));
    }
    // Collect closed row intervals that carry custom row height, hidden state, or row style
    // without expanding million-row spans into per-row `BTreeMap` entries.
    let mut row_bounds: Vec<u32> = Vec::new();
    let push_interval_bounds = |bounds: &mut Vec<u32>, lo: u32, hi: u32| {
        if lo > LAST_ROW {
            return;
        }
        let hi = hi.min(LAST_ROW);
        if lo <= hi {
            bounds.push(lo);
            if hi < LAST_ROW {
                bounds.push(hi + 1);
            } else {
                bounds.push(LAST_ROW + 1);
            }
        }
    };
    for sp in sh.rows.spans() {
        push_interval_bounds(&mut row_bounds, sp.start, sp.end);
    }
    for &(lo, hi) in sh.hidden_rows.intervals() {
        push_interval_bounds(&mut row_bounds, lo, hi);
    }
    for &(lo, hi) in sh.hidden_rows_user.intervals() {
        push_interval_bounds(&mut row_bounds, lo, hi);
    }
    for sp in sh.row_styles.spans() {
        push_interval_bounds(&mut row_bounds, sp.start, sp.end);
    }
    row_bounds.sort_unstable();
    row_bounds.dedup();
    let mut styled_empty_runs: Vec<(u32, u32, f32, bool, Option<u16>)> = Vec::new();
    let def_row_h = sh.rows.default_size();
    let push_empty_run = |runs: &mut Vec<(u32, u32, f32, bool, Option<u16>)>,
                          lo: u32,
                          hi: u32,
                          height: f32,
                          hidden: bool,
                          row_style: Option<u16>| {
        if let Some(prev) = runs.last_mut()
            && prev.1.saturating_add(1) == lo
            && prev.2 == height
            && prev.3 == hidden
            && prev.4 == row_style
        {
            prev.1 = hi;
        } else {
            runs.push((lo, hi, height, hidden, row_style));
        }
    };
    for win in row_bounds.windows(2) {
        let lo = win[0];
        let hi = win[1] - 1;
        if lo > hi || lo > LAST_ROW {
            continue;
        }
        let height = sh.rows.size(lo);
        let hidden = height == 0.0 || sh.hidden_rows.contains(&lo) || sh.hidden_rows_user.contains(&lo);
        let custom_h = height != def_row_h && height > 0.0;
        let row_style = sh.row_styles.get(&lo).copied();
        if !hidden && !custom_h && row_style.is_none() {
            continue;
        }
        // Split around any occupied rows inside `[lo, hi]` so output `<Row>` elements stay strictly ordered.
        let mut cur = lo;
        for (&occ_r, _) in rows.range(lo..=hi) {
            if cur < occ_r {
                push_empty_run(&mut styled_empty_runs, cur, occ_r - 1, height, hidden, row_style);
            }
            cur = occ_r.saturating_add(1);
            if cur > hi {
                break;
            }
        }
        if cur <= hi {
            push_empty_run(&mut styled_empty_runs, cur, hi, height, hidden, row_style);
        }
    }

    let mut index = crate::merges::MergeIndex::default();
    index.refresh(&merges);
    let mut ids = BTreeSet::from([0]);
    let mut date_style_cache: std::collections::HashMap<u16, bool> = std::collections::HashMap::new();
    let mut body = String::new();
    for c in c1..=c2 {
        let width = sh.cols.size(c);
        let hidden = sh.hidden_cols.contains(&c) || width == 0.0;
        if width == sh.cols.default_size() && !hidden && !sh.col_styles.contains_key(&c) {
            continue;
        }
        write!(body, "<Column ss:Index=\"{}\"", c - c1 + 1).unwrap();
        if width > 0.0 {
            write!(body, " ss:AutoFitWidth=\"0\" ss:Width=\"{}\"", width * 0.75).unwrap();
        }
        if hidden {
            body.push_str(" ss:Hidden=\"1\"");
        }
        if let Some(&id) = sh.col_styles.get(&c) {
            style_attr(&mut body, &mut ids, id);
        }
        body.push_str("/>");
    }

    let emit_empty_run = |body: &mut String,
                          ids: &mut BTreeSet<u16>,
                          lo: u32,
                          hi: u32,
                          height: f32,
                          hidden: bool,
                          row_style: Option<u16>| {
        write!(body, "<Row ss:Index=\"{}\"", lo + 1).unwrap();
        if hi > lo {
            write!(body, " ss:Span=\"{}\"", hi - lo).unwrap();
        }
        if height != def_row_h && height > 0.0 {
            write!(
                body,
                " ss:AutoFitHeight=\"0\" ss:Height=\"{}\"",
                height * 0.75
            )
            .unwrap();
        }
        if hidden {
            body.push_str(" ss:Hidden=\"1\"");
        }
        if let Some(id) = row_style {
            style_attr(body, ids, id);
        }
        body.push_str("/>");
    };

    let mut run_idx = 0usize;
    for (r, mut cols) in rows {
        if r > LAST_ROW {
            continue;
        }
        while run_idx < styled_empty_runs.len() && styled_empty_runs[run_idx].0 < r {
            let (lo, hi, height, hidden, row_style) = styled_empty_runs[run_idx];
            emit_empty_run(&mut body, &mut ids, lo, hi, height, hidden, row_style);
            run_idx += 1;
        }
        write!(body, "<Row ss:Index=\"{}\"", r + 1).unwrap();
        let height = sh.rows.size(r);
        if height != def_row_h && height > 0.0 {
            write!(
                body,
                " ss:AutoFitHeight=\"0\" ss:Height=\"{}\"",
                height * 0.75
            )
            .unwrap();
        }
        if height == 0.0 || sh.hidden_rows.contains(&r) || sh.hidden_rows_user.contains(&r) {
            body.push_str(" ss:Hidden=\"1\"");
        }
        if let Some(&id) = sh.row_styles.get(&r) {
            style_attr(&mut body, &mut ids, id);
        }
        body.push('>');
        cols.sort_unstable();
        cols.dedup();
        for c in cols {
            let merge = index.at(r, c);
            if merge.is_some_and(|(a, b, _, _)| (a, b) != (r, c)) {
                continue;
            }
            write!(body, "<Cell ss:Index=\"{}\"", c - c1 + 1).unwrap();
            let id = sh.style_of(r, c);
            style_attr(&mut body, &mut ids, id);
            if let Some((a, b, z, d)) = merge {
                if d > b {
                    write!(body, " ss:MergeAcross=\"{}\"", d - b).unwrap();
                }
                if z > a {
                    write!(body, " ss:MergeDown=\"{}\"", z - a).unwrap();
                }
            }
            let is_date = *date_style_cache
                .entry(id)
                // Times and durations stay plain numbers: as a DateTime they would carry a day that
                // moves by 1,462 days between the 1900 and the 1904 date system.
                .or_insert_with(|| crate::style::is_calendar_format(&wb.styles.get(id).format));
            let cell = sh.get(r, c);
            write_cell(
                wb,
                &mut body,
                cell.as_deref(),
                r,
                c,
                is_date,
                wb.styles.quote_of(id),
                wb.is_formula_hidden(si, r, c),
            );
        }
        body.push_str("</Row>");
    }
    while run_idx < styled_empty_runs.len() {
        let (lo, hi, height, hidden, row_style) = styled_empty_runs[run_idx];
        emit_empty_run(&mut body, &mut ids, lo, hi, height, hidden, row_style);
        run_idx += 1;
    }
    let mut xml = String::from(
        "<?xml version=\"1.0\"?><?mso-application progid=\"Excel.Sheet\"?><Workbook xmlns=\"urn:schemas-microsoft-com:office:spreadsheet\" xmlns:ss=\"urn:schemas-microsoft-com:office:spreadsheet\" xmlns:x=\"urn:schemas-microsoft-com:office:excel\">",
    );
    if wb.date_system.is_1904() {
        xml.push_str("<x:ExcelWorkbook><x:Date1904/></x:ExcelWorkbook>");
    }
    xml.push_str("<Styles>");
    for id in ids {
        write_style(&mut xml, id, &wb.styles);
    }
    xml.push_str("</Styles><Worksheet ss:Name=\"");
    escape_xmlss_into(&mut xml, &sh.name);
    write!(
        xml,
        "\"><Table ss:ExpandedColumnCount=\"{}\" ss:ExpandedRowCount=\"1048576\" x:FullColumns=\"1\" ss:DefaultColumnWidth=\"{}\" ss:DefaultRowHeight=\"{}\">",
        c2 - c1 + 1,
        sh.cols.default_size() * 0.75,
        sh.rows.default_size() * 0.75
    )
    .unwrap();
    xml.push_str(&body);
    xml.push_str("</Table></Worksheet></Workbook>");
    Some(xml)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::DateSystem;
    use crate::style::CellStyle;

    #[test]
    fn full_columns_keep_sparse_coordinates_layout_formulas_and_styles() {
        let mut wb = Workbook::new_blank();
        wb.date_system = DateSystem::D1904;
        let colstyle = wb.styles.intern(CellStyle {
            bold: true,
            ..CellStyle::default()
        });
        let mut cellstyle = CellStyle {
            fill: Some([1, 2, 3]),
            ..CellStyle::default()
        };
        cellstyle.border[0].style = 2;
        let sid = wb.styles.intern(cellstyle);
        wb.styles.set_diag(
            sid,
            crate::style_ext::DiagBorder {
                style: "mediumDashed".into(),
                up: true,
                down: true,
                color: [7, 8, 9],
                color_theme: None,
            },
        );
        wb.styles.set_pattern(
            sid,
            crate::style_ext::FillPattern {
                kind: "lightGrid".into(),
                fg: Some([1, 2, 3]),
                bg: Some([4, 5, 6]),
                fg_theme: None,
                bg_theme: None,
                fg_indexed: None,
                bg_indexed: None,
            },
        );
        let sh = &mut wb.sheets[0];
        sh.set_col_style_loaded(2, colstyle);
        sh.set_row_style_loaded(700_000, sid);
        sh.set_style_loaded(800_000, 2, 0);
        sh.set_style_loaded(800_001, 3, sid);
        sh.cols.set(2, 160.0);
        sh.rows.set(700_000, 40.0);
        sh.hidden_cols.insert(4);
        sh.hidden_rows_user.insert(700_001);
        sh.merge_range(30, 2, 31, 3);
        sh.set(
            900_000,
            3,
            Cell {
                value: Value::Number(6.0),
                formula: Some("=C$1*2".into()),
            },
        );
        sh.set(
            LAST_ROW,
            4,
            Cell {
                value: Value::Text("x&\t\n\r\0\u{1}\u{fffe}\u{ffff}y".into()),
                ..Cell::default()
            },
        );
        let xml = sparse_column_xmlss(&wb, 0, (0, 2, LAST_ROW, 4)).unwrap();
        for expected in [
            r#"ss:ExpandedColumnCount="3" ss:ExpandedRowCount="1048576" x:FullColumns="1""#,
            "<x:Date1904/>",
            r#"<Column ss:Index="1" ss:AutoFitWidth="0" ss:Width="120""#,
            r#"ss:MergeAcross="1" ss:MergeDown="1""#,
            r#"ss:Height="30""#,
            r#"<Row ss:Index="700002" ss:Hidden="1""#,
            r#"<Row ss:Index="800001"><Cell ss:Index="1" ss:StyleID="Default"/>"#,
            r#"<Row ss:Index="900001"><Cell ss:Index="2""#,
            r#"ss:Formula="=R1C[-1]*2""#,
            r#"<Row ss:Index="1048576"><Cell ss:Index="3""#,
            "x&amp;&#9;&#10;&#13;y",
            r#"ss:Position="DiagonalRight" ss:LineStyle="Dash""#,
            r##"ss:Pattern="ThinHorzCross" ss:Color="#040506" ss:PatternColor="#010203""##,
            r#"ss:Position="Left""#,
        ] {
            assert!(xml.contains(expected), "missing {expected} from {xml}");
        }
        assert!(roxmltree::Document::parse(&xml).is_ok(), "must be strict valid XML 1.0: {xml}");
        assert_eq!(xml.matches("<Row ").count(), 7);
        assert!(super::super::parse(&xml).is_empty());
    }

    #[test]
    fn h12_escape_xmlss_into_strips_illegal_xml_chars_and_preserves_whitespace_refs() {
        let mut out = String::new();
        let input = "a&b<c>d\"e\tf\ng\rh\0\x01\x08\x0b\x0c\x1f\u{fffe}\u{ffff}中文\u{fffd}z";
        escape_xmlss_into(&mut out, input);
        assert_eq!(out, "a&amp;b&lt;c&gt;d&quot;e&#9;f&#10;g&#13;h中文\u{fffd}z");
        let doc = format!("<root attr=\"{out}\">{out}</root>");
        let parsed = roxmltree::Document::parse(&doc).expect("valid XML 1.0");
        assert_eq!(
            parsed.root_element().attribute("attr"),
            Some("a&b<c>d\"e\tf\ng\rh中文\u{fffd}z")
        );
        assert_eq!(
            parsed.root_element().text(),
            Some("a&b<c>d\"e\tf\ng\rh中文\u{fffd}z")
        );
        assert!(!out.contains('\0'));
        assert!(!out.contains("&#0;"));
        assert!(!out.contains("&#1;"));
        assert!(!out.contains("&#65534;"));
        assert!(!out.contains("&#65535;"));
    }

    #[test]
    fn xmlss_border_style_matches_ooxml_border_codes() {
        assert_eq!(xmlss_border_style(0), ("None", 0));
        assert_eq!(xmlss_border_style(1), ("Continuous", 1)); // thin
        assert_eq!(xmlss_border_style(2), ("Continuous", 2)); // medium
        assert_eq!(xmlss_border_style(3), ("Continuous", 3)); // thick
        assert_eq!(xmlss_border_style(4), ("Double", 3)); // double
        assert_eq!(xmlss_border_style(5), ("Dash", 1)); // dashed
        assert_eq!(xmlss_border_style(6), ("Dot", 1)); // dotted
        assert_eq!(xmlss_border_style(7), ("Continuous", 0)); // hair
        assert_eq!(xmlss_border_style(8), ("DashDot", 1)); // dashDot
        assert_eq!(xmlss_border_style(9), ("DashDotDot", 1)); // dashDotDot
        assert_eq!(xmlss_border_style(10), ("Dash", 2)); // mediumDashed
        assert_eq!(xmlss_border_style(11), ("DashDot", 2)); // mediumDashDot
        assert_eq!(xmlss_border_style(12), ("DashDotDot", 2)); // mediumDashDotDot
        assert_eq!(xmlss_border_style(13), ("SlantDashDot", 2)); // slantDashDot
    }

    #[test]
    fn m17_sparse_column_xmlss_emits_datetime_for_date_formatted_numbers() {
        let mut wb = Workbook::new_blank();
        wb.date_system = DateSystem::D1900;
        let zh_date = wb.styles.intern(CellStyle {
            format: "yyyy年m月d日".into(),
            ..CellStyle::default()
        });
        let time_fmt = wb.styles.intern(CellStyle {
            format: "h:mm:ss".into(),
            ..CellStyle::default()
        });
        let num_fmt = wb.styles.intern(CellStyle {
            format: "0.00".into(),
            ..CellStyle::default()
        });
        let sh = &mut wb.sheets[0];
        // 2026-03-15 serial in 1900 system
        let d_serial = crate::formula::date_to_serial_in(DateSystem::D1900, 2026, 3, 15).unwrap();
        sh.set(0, 0, Cell { value: Value::Number(d_serial), formula: None });
        sh.set_style(0, 0, zh_date);
        // A time without a day stays a number, so it survives a paste into a 1904 workbook.
        sh.set(1, 0, Cell { value: Value::Number(0.5), formula: None });
        sh.set_style(1, 0, time_fmt);
        // Negative serial with date format -> falls back to Number
        sh.set(2, 0, Cell { value: Value::Number(-5.0), formula: None });
        sh.set_style(2, 0, zh_date);
        // Plain number with non-date format stays Number
        sh.set(3, 0, Cell { value: Value::Number(d_serial), formula: None });
        sh.set_style(3, 0, num_fmt);

        let xml = sparse_column_xmlss(&wb, 0, (0, 0, LAST_ROW, 0)).unwrap();
        assert!(
            xml.contains("<Data ss:Type=\"DateTime\">2026-03-15T00:00:00.000</Data>"),
            "missing Chinese date DateTime in {xml}"
        );
        assert!(
            xml.contains("<Data ss:Type=\"Number\">0.5</Data>"),
            "a time must stay a number in {xml}"
        );
        assert!(
            xml.contains("<Data ss:Type=\"Number\">-5</Data>"),
            "negative date serial should fall back to Number in {xml}"
        );
        assert!(
            xml.contains(&format!("<Data ss:Type=\"Number\">{d_serial}</Data>")),
            "non-date formatted number should stay Number in {xml}"
        );

        // Verify D1904 workbook emits D1904 ISO date cleanly
        let mut wb04 = Workbook::new_blank();
        wb04.date_system = DateSystem::D1904;
        let dot_date = wb04.styles.intern(CellStyle {
            format: "yyyy.mm.dd".into(),
            ..CellStyle::default()
        });
        wb04.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
        wb04.sheets[0].set_style(0, 0, dot_date);
        let xml04 = sparse_column_xmlss(&wb04, 0, (0, 0, LAST_ROW, 0)).unwrap();
        assert!(xml04.contains("<x:Date1904/>"));
        assert!(
            xml04.contains("<Data ss:Type=\"DateTime\">1904-01-02T00:00:00.000</Data>"),
            "missing D1904 DateTime in {xml04}"
        );
    }

    #[test]
    fn m18_sparse_column_xmlss_compresses_million_row_styles_into_compact_spans() {
        let mut wb = Workbook::new_blank();
        let row_sid = wb.styles.intern(CellStyle {
            bold: true,
            fill: Some([255, 240, 200]),
            ..CellStyle::default()
        });
        {
            let sh = &mut wb.sheets[0];
            sh.row_styles = crate::layout::AxisStyles::from_spans([crate::layout::StyleSpan {
                start: 0,
                end: LAST_ROW,
                style_id: row_sid,
            }]);
            sh.set(
                250_000,
                0,
                Cell {
                    value: Value::Text("mid".into()),
                    formula: None,
                },
            );
        }
        let xml = sparse_column_xmlss(&wb, 0, (0, 0, LAST_ROW, 0)).unwrap();
        assert_eq!(
            xml.matches("<Row ").count(),
            3,
            "million styled rows around 1 cell must emit only 3 <Row> tags, got {}",
            xml.matches("<Row ").count()
        );
        assert!(xml.len() < 4096, "compact XML expected, len={}", xml.len());
        assert!(
            xml.contains(&format!(
                r#"<Row ss:Index="1" ss:Span="249999" ss:StyleID="s{row_sid}"/>"#
            )),
            "missing leading styled row span: {xml}"
        );
        assert!(
            xml.contains(&format!(
                r#"<Row ss:Index="250002" ss:Span="798574" ss:StyleID="s{row_sid}"/>"#
            )),
            "missing trailing styled row span: {xml}"
        );
        assert!(
            xml.contains(&format!(r#"<Style ss:ID="s{row_sid}">"#)),
            "row span style must be registered in <Styles>: {xml}"
        );
        let parsed = super::super::parse_sparse(&xml).expect("parse_sparse must accept span rows");
        assert_eq!(parsed.rows, 1_048_576);
        assert_eq!(parsed.cells.len(), 1);
        assert_eq!(parsed.cells[0].row, 250_000);
        assert!(parsed.styles[parsed.cells[0].style_idx as usize].bold);
    }

    #[test]
    fn skips_straddling_merges_and_retains_the_full_extent_of_empty_columns() {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].set(0, 2, Cell { value: Value::Text("Title".into()), formula: None });
        wb.sheets[0].merge_range(0, 2, 0, 4); // C1:E1 straddles B:D
        wb.sheets[0].set(1, 2, Cell { value: Value::Text("Group".into()), formula: None });
        wb.sheets[0].merge_range(1, 2, 3, 2); // C2:C4 wholly contained in B:D
        let partial = sparse_column_xmlss(&wb, 0, (0, 1, LAST_ROW, 3)).unwrap();
        assert!(partial.contains(r#"ss:ExpandedColumnCount="3" ss:ExpandedRowCount="1048576""#));
        assert!(partial.contains("Title"));
        assert!(!partial.contains(r#"ss:MergeAcross="2""#));
        assert!(partial.contains(r#"ss:MergeDown="2""#));
        let xml = sparse_column_xmlss(&wb, 0, (0, 5, LAST_ROW, 5)).unwrap();
        assert!(xml.contains(r#"ss:ExpandedColumnCount="1" ss:ExpandedRowCount="1048576""#));
        assert!(!xml.contains("<Row "));
        assert!(sparse_column_xmlss(&wb, 0, (1, 0, LAST_ROW, 2)).is_none());
    }

    #[test]
    fn h9_sparse_column_xmlss_omits_hidden_formula_on_protected_sheet() {
        let mut wb = Workbook::new_blank();
        let hidden_sid = wb.styles.intern(CellStyle {
            hidden: true,
            ..CellStyle::default()
        });
        {
            let sh = &mut wb.sheets[0];
            sh.set(
                0,
                0,
                Cell {
                    value: Value::Number(3.0),
                    formula: Some("=1+2".into()),
                },
            );
            sh.set_style(0, 0, hidden_sid);
            sh.set(
                1,
                0,
                Cell {
                    value: Value::Number(9.0),
                    formula: Some("=4+5".into()),
                },
            );
            sh.protection = Some(crate::protection::SheetProtection::default());
        }
        let xml = sparse_column_xmlss(&wb, 0, (0, 0, LAST_ROW, 0)).unwrap();
        assert!(!xml.contains("=1+2"), "hidden formula must be omitted: {xml}");
        assert!(xml.contains("<Data ss:Type=\"Number\">3</Data>"), "{xml}");
        assert!(xml.contains("ss:Formula=\"=4+5\""), "{xml}");
    }
}
