//! 图表 OOXML 读写与增量写回：支持 22 种图型、趋势线、误差线、双轴、CELLAN `<c:extLst>` 无损扩展。
//!
//! - 严格遵循 OOXML Schema 子元素顺序（`CT_BarSer` / `CT_LineSer` / `CT_ScatterSer` / `CT_BubbleSer` / `CT_ValAx`）。
//! - `Waterfall` / `Funnel` / `Treemap` / `Histogram` / `BoxWhisker` 同时写出兼容回退图与 `<c:extLst>` 完整元数据，
//!   确保 Microsoft Excel 打开不报损坏且 CELLAN 重开 100% 无损还原。

use crate::xml_scope::UnqualifiedAttrs;
use crate::charts::{
    AxisConfig, Chart, ChartKind, ErrorBarDir, ErrorBarKind, LineDash, MarkerStyle, RefLineAxis,
    RefLineMode, Series, TrendlineKind,
};
use anyhow::{Context, Result};
use std::io::Read;
use std::path::Path;

fn any_labels(ch: &Chart) -> bool {
    let o = &ch.label_opts;
    ch.show_labels
        || o.show_cat
        || o.show_ser
        || o.show_pct
        || o.show_legend_key
        || o.leader_lines
        || !o.position.is_empty()
        || !o.num_fmt.is_empty()
}

fn any_labels_for_series(ch: &Chart, s: &Series) -> bool {
    any_labels(ch)
        || !s.raw_dlbls.is_empty()
        || !s.raw_dlbls_ext.is_empty()
        || !ch.label_opts.raw_dlbls.is_empty()
        || !ch.label_opts.raw_dlbls_ext.is_empty()
}

/// Excel reports the whole workbook as damaged when a chart type gets a label position that it
/// does not know, e.g. `bestFit` kept while a pie is turned into columns.
fn label_position_for_file(kind: ChartKind, position: &str) -> Option<&'static str> {
    use ChartKind::*;
    match kind {
        _ if position.is_empty() => None,
        Area | AreaStacked | AreaStacked100 | Doughnut | Radar => None,
        Pie if position == "bestFit" => Some("bestFit"),
        _ => Some(crate::chart_engine::effective_label_position(kind, position)),
    }
}

fn dlbls_xml_for_series(ch: &Chart, ser: &Series) -> String {
    let o = &ch.label_opts;
    let b = |v: bool| if v { "1" } else { "0" };
    let mut s = String::from("<c:dLbls>");
    let raw_dlbls = if !ser.raw_dlbls.is_empty() {
        &ser.raw_dlbls
    } else {
        &o.raw_dlbls
    };
    for raw in raw_dlbls {
        s.push_str(raw);
    }
    if !o.num_fmt.is_empty() {
        s.push_str(&format!(
            "<c:numFmt formatCode=\"{}\" sourceLinked=\"0\"/>",
            crate::xml_text::attr(&o.num_fmt)
        ));
    }
    // 严格按 ECMA-376 CT_DLbls / EG_DLblShared 顺序输出：
    // dLbl* -> numFmt -> dLblPos -> showLegendKey -> showVal -> showCatName -> showSerName -> showPercent -> showLeaderLines -> extLst
    if let Some(position) = label_position_for_file(ser.effective_kind(ch.kind), &o.position) {
        s.push_str(&format!("<c:dLblPos val=\"{position}\"/>"));
    }
    s.push_str(&format!(
        "<c:showLegendKey val=\"{}\"/>",
        b(o.show_legend_key)
    ));
    s.push_str(&format!("<c:showVal val=\"{}\"/>", b(ch.show_labels)));
    s.push_str(&format!("<c:showCatName val=\"{}\"/>", b(o.show_cat)));
    s.push_str(&format!("<c:showSerName val=\"{}\"/>", b(o.show_ser)));
    s.push_str(&format!("<c:showPercent val=\"{}\"/>", b(o.show_pct)));
    if o.leader_lines {
        s.push_str("<c:showLeaderLines val=\"1\"/>");
    }
    let raw_ext = if !ser.raw_dlbls_ext.is_empty() {
        ser.raw_dlbls_ext.as_str()
    } else {
        o.raw_dlbls_ext.as_str()
    };
    if !raw_ext.is_empty() {
        s.push_str(raw_ext);
    }
    s.push_str("</c:dLbls>");
    s
}

fn extra_chart_namespaces(ch: &Chart, extra_fragments: &[&str]) -> String {
    let has = |needle: &str| -> bool {
        extra_fragments.iter().any(|s| s.contains(needle))
            || ch.label_opts.raw_dlbls.iter().any(|s| s.contains(needle))
            || ch.label_opts.raw_dlbls_ext.contains(needle)
            || ch.series.iter().any(|ser| {
                ser.raw_dpts.iter().any(|s| s.contains(needle))
                    || ser.raw_dlbls.iter().any(|s| s.contains(needle))
                    || ser.raw_dlbls_ext.contains(needle)
                    || ser.raw_ser_ext.contains(needle)
                    || ser.raw_custom_err_bars.iter().any(|s| s.contains(needle))
            })
    };
    let mut ns = String::new();
    let has_xr = has("xr:");
    for (prefix, uri) in [
        ("a14:", "xmlns:a14=\"http://schemas.microsoft.com/office/drawing/2010/main\""),
        ("c14:", "xmlns:c14=\"http://schemas.microsoft.com/office/drawing/2007/8/2/chart\""),
        ("c15:", "xmlns:c15=\"http://schemas.microsoft.com/office/drawing/2012/chart\""),
        ("c16:", "xmlns:c16=\"http://schemas.microsoft.com/office/drawing/2014/chart\""),
        ("c16r2:", "xmlns:c16r2=\"http://schemas.microsoft.com/office/drawing/2015/06/chart\""),
        ("c16r3:", "xmlns:c16r3=\"http://schemas.microsoft.com/office/drawing/2017/03/chart\""),
        ("mc:", "xmlns:mc=\"http://schemas.openxmlformats.org/markup-compatibility/2006\""),
        ("xr:", "xmlns:xr=\"http://schemas.microsoft.com/office/spreadsheetml/2014/revision\""),
    ] {
        if has(prefix) || (prefix == "mc:" && has_xr) {
            ns.push(' ');
            ns.push_str(uri);
        }
    }
    if has_xr {
        ns.push_str(" mc:Ignorable=\"xr\"");
    }
    ns
}

fn hex_rgb(c: [u8; 3]) -> String {
    format!("{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

/// 选区坐标 → 图表（首行表头、首列分类；保持既有行为契约）
pub fn chart_from_selection(
    sheet: &crate::model::Sheet,
    sheet_name: &str,
    rect: (u32, u32, u32, u32),
    title: &str,
    kind: ChartKind,
) -> Chart {
    if !crate::chart_engine::chart_selection_supported(rect, false) {
        return Chart { kind, ..Chart::default() };
    }
    let (r1, c1, r2, c2) = rect;
    let escaped_sheet = sheet_name.replace('\'', "''");
    let mut series = Vec::new();
    for c in (c1 + 1)..=c2 {
        let name = sheet
            .get(r1, c)
            .map(|x| x.value.display())
            .unwrap_or_else(|| format!("系列{}", c - c1));
        let mut cats = Vec::new();
        let mut vals = Vec::new();
        let mut xv = Vec::new();
        let num = |v: &crate::model::Value| -> Option<f64> {
            match v {
                crate::model::Value::Number(n) => Some(*n),
                other => other.display().trim().parse::<f64>().ok(),
            }
        };
        for r in (r1 + 1)..=r2 {
            let cell = sheet.get(r, c1);
            cats.push(cell.as_deref().map(|v| v.value.display()).unwrap_or_default());
            let y = sheet.get(r, c).and_then(|v| num(&v.value));
            if kind == ChartKind::Scatter {
                let x = cell.as_deref().and_then(|v| num(&v.value));
                if let (Some(x), Some(y)) = (x, y) {
                    xv.push(x);
                    vals.push(y);
                }
            } else {
                vals.push(y.unwrap_or(f64::NAN));
            }
        }
        if !vals.iter().any(|v| v.is_finite()) {
            vals.clear();
        }
        let range_col = crate::model::col_label(c);
        let cat_col = crate::model::col_label(c1);
        series.push(Series {
            name,
            cats,
            vals,
            name_ref: format!("'{}'!${}${}", escaped_sheet, range_col, r1 + 1),
            cat_ref: format!(
                "'{}'!${}${}:${}${}",
                escaped_sheet,
                cat_col,
                r1 + 2,
                cat_col,
                r2 + 1
            ),
            val_ref: format!(
                "'{}'!${}${}:${}${}",
                escaped_sheet,
                range_col,
                r1 + 2,
                range_col,
                r2 + 1
            ),
            xv,
            ..Series::default()
        });
    }
    let src_ref = format!(
        "'{}'!${}${}:${}${}",
        escaped_sheet,
        crate::model::col_label(c1),
        r1 + 1,
        crate::model::col_label(c2),
        r2 + 1
    );
    Chart {
        kind,
        title: title.to_string(),
        series,
        legend: true,
        anchor: (r1, c2 + 2, r1 + 15, c2 + 9),
        legend_pos: "r".into(),
        source_range: src_ref,
        ..Chart::default()
    }
}

fn trendlines_xml(s: &Series) -> String {
    let mut out = String::new();
    for tl in &s.trendlines {
        out.push_str("<c:trendline>");
        if !tl.name.is_empty() {
            out.push_str(&format!("<c:name>{}</c:name>", crate::xml_text::text(&tl.name)));
        }
        if tl.color.is_some() || tl.dash != LineDash::Solid {
            out.push_str("<c:spPr><a:ln w=\"19050\">");
            if let Some(rgb) = tl.color {
                out.push_str(&format!(
                    "<a:solidFill><a:srgbClr val=\"{}\"/></a:solidFill>",
                    hex_rgb(rgb)
                ));
            }
            if tl.dash != LineDash::Solid {
                out.push_str(&format!("<a:prstDash val=\"{}\"/>", tl.dash.code()));
            }
            out.push_str("</a:ln></c:spPr>");
        }
        match tl.kind {
            TrendlineKind::Linear => {
                out.push_str("<c:trendlineType val=\"linear\"/>");
            }
            TrendlineKind::Polynomial(ord) => {
                out.push_str(&format!(
                    "<c:trendlineType val=\"poly\"/><c:order val=\"{}\"/>",
                    ord.clamp(2, 4)
                ));
            }
            TrendlineKind::Exponential => {
                out.push_str("<c:trendlineType val=\"exp\"/>");
            }
            TrendlineKind::Logarithmic => {
                out.push_str("<c:trendlineType val=\"log\"/>");
            }
            TrendlineKind::Power => {
                out.push_str("<c:trendlineType val=\"power\"/>");
            }
            TrendlineKind::MovingAverage(p) => {
                out.push_str(&format!(
                    "<c:trendlineType val=\"movingAvg\"/><c:period val=\"{}\"/>",
                    p.clamp(2, 30)
                ));
            }
        }
        if tl.forward.is_finite() && tl.forward > 0.0 {
            out.push_str(&format!("<c:forward val=\"{}\"/>", tl.forward));
        }
        if tl.backward.is_finite() && tl.backward > 0.0 {
            out.push_str(&format!("<c:backward val=\"{}\"/>", tl.backward));
        }
        out.push_str(&format!(
            "<c:dispRSqr val=\"{}\"/><c:dispEq val=\"{}\"/>",
            if tl.show_r2 { "1" } else { "0" },
            if tl.show_equation { "1" } else { "0" }
        ));
        out.push_str("</c:trendline>");
    }
    out
}

fn error_bars_xml(s: &Series, horizontal: bool, xy: bool) -> String {
    let mut out = String::new();
    let mut custom = String::new();
    if let Some(eb) = &s.error_bars {
        let dir = match eb.dir {
            ErrorBarDir::Both => "both",
            ErrorBarDir::Plus => "plus",
            ErrorBarDir::Minus => "minus",
        };
        let (vtype, val_attr) = match eb.kind {
            ErrorBarKind::Fixed(v) => ("fixedVal", Some(v)),
            ErrorBarKind::Percent(v) => ("percentage", Some(v)),
            ErrorBarKind::StdDev(v) => ("stdDev", Some(v)),
            ErrorBarKind::StdErr => ("stdErr", None),
        };
        if val_attr.is_none_or(f64::is_finite) {
            let err_dir = if horizontal { "x" } else { "y" };
            out.push_str(&format!(
                "<c:errBars><c:errDir val=\"{err_dir}\"/><c:errBarType val=\"{dir}\"/><c:errValType val=\"{vtype}\"/>"
            ));
            if let Some(v) = val_attr {
                out.push_str(&format!("<c:val val=\"{v}\"/>"));
            }
            out.push_str("</c:errBars>");
        }
    }
    for raw in &s.raw_custom_err_bars {
        // One `errBars` per direction (only XY series have two): the modelled ones win.
        let replaced = !out.is_empty() && (!xy || !raw.contains("errDir val=\"x\""));
        if !replaced {
            custom.push_str(raw);
        }
    }
    out.push_str(&custom);
    out
}

fn cat_ref_is_multi_col(ch: &Chart, s: &Series) -> bool {
    let text = s.cat_ref.trim();
    if text.is_empty() {
        return false;
    }
    let inner = text
        .strip_prefix('(')
        .and_then(|x| x.strip_suffix(')'))
        .unwrap_or(text);
    let mut quoted = false;
    let mut start = 0usize;
    let is_pivot = !ch.pivot_source.is_empty();
    for (i, b) in inner.bytes().chain(std::iter::once(b',')).enumerate() {
        if b == b'\'' {
            quoted = !quoted;
        }
        if b == b',' && !quoted {
            let area = inner[start..i].trim();
            if let Some((_, (r1, c1, r2, c2))) = crate::charts::parse_ref_rect(area) {
                if (r2 > r1 && c2 > c1) || (is_pivot && r1 == r2 && c2 > c1 && s.cats.len() <= 1) {
                    return true;
                }
            }
            start = i + 1;
        }
    }
    false
}

fn series_sp_pr(color: &str, is_line: bool, s: &Series) -> String {
    if is_line {
        let w_emu = if s.line_width > 0.0 {
            (s.line_width as f64 * 12700.0).round() as u32
        } else {
            28575
        };
        let dash = if s.dash != LineDash::Solid {
            format!("<a:prstDash val=\"{}\"/>", s.dash.code())
        } else {
            String::new()
        };
        format!(
            "<c:spPr><a:ln w=\"{w_emu}\"><a:solidFill><a:srgbClr val=\"{color}\"/></a:solidFill>{dash}</a:ln></c:spPr>"
        )
    } else {
        format!("<c:spPr><a:solidFill><a:srgbClr val=\"{color}\"/></a:solidFill></c:spPr>")
    }
}

fn series_body(ch: &Chart) -> String {
    series_body_at(ch, &[])
}

fn series_body_at(ch: &Chart, indices: &[usize]) -> String {
    let ordered = ch.series.iter().enumerate()
        .map(|(slot, s)| (indices.get(slot).copied().unwrap_or(slot), s));
    series_xml(ch, ordered, "c:ser")
}

fn series_xml<'a>(
    ch: &Chart,
    series: impl Iterator<Item = (usize, &'a Series)>,
    tag: &str,
) -> String {
    let theme = crate::chart_engine::theme_spec(ch.style.theme);
    let mut out = String::new();
    let is_radar = ch.kind == ChartKind::Radar;
    let is_line_like = matches!(ch.kind, ChartKind::Line | ChartKind::LineStacked | ChartKind::Radar);
    let is_smooth_line = matches!(ch.kind, ChartKind::Line | ChartKind::LineStacked);
    let is_pie = matches!(ch.kind, ChartKind::Pie | ChartKind::Doughnut);
    let is_horiz = ch.kind.is_horizontal();
    for (i, s) in series {
        let color = match s.color {
            Some(c) => hex_rgb(c),
            None => hex_rgb(theme.palette[i % theme.palette.len()]),
        };
        out.push_str(&format!("<{tag}><c:idx val=\"{i}\"/><c:order val=\"{i}\"/>"));
        if !s.name_ref.is_empty() {
            out.push_str(&format!(
                "<c:tx><c:strRef><c:f>{}</c:f><c:strCache><c:ptCount val=\"1\"/><c:pt idx=\"0\"><c:v>{}</c:v></c:pt></c:strCache></c:strRef></c:tx>",
                crate::xml_text::text(&s.name_ref),
                crate::xml_text::text(&s.name)
            ));
        } else if !s.name.is_empty() {
            out.push_str(&format!("<c:tx><c:v>{}</c:v></c:tx>", crate::xml_text::text(&s.name)));
        }
        if !is_pie {
            out.push_str(&series_sp_pr(&color, is_line_like, s));
        }
        if is_pie && ch.style.pie_explosion > 0 {
            out.push_str(&format!("<c:explosion val=\"{}\"/>", ch.style.pie_explosion));
        }
        if is_line_like {
            let sym = if s.marker == MarkerStyle::Auto {
                "none"
            } else {
                s.marker.ooxml_val()
            };
            out.push_str(&format!("<c:marker><c:symbol val=\"{sym}\"/></c:marker>"));
        }
        for dpt in &s.raw_dpts {
            out.push_str(dpt);
        }
        if any_labels_for_series(ch, s) {
            out.push_str(&dlbls_xml_for_series(ch, s));
        }
        if !is_pie && !is_radar {
            out.push_str(&trendlines_xml(s));
            out.push_str(&error_bars_xml(s, is_horiz, false));
        }
        if !s.cat_ref.is_empty() || !s.cats.is_empty() {
            out.push_str("<c:cat>");
            if !s.cat_ref.is_empty() {
                if cat_ref_is_multi_col(ch, s) {
                    out.push_str(&format!(
                        "<c:multiLvlStrRef><c:f>{}</c:f><c:multiLvlStrCache><c:ptCount val=\"{}\"/><c:lvl>",
                        crate::xml_text::text(&s.cat_ref),
                        s.cats.len()
                    ));
                    for (k, c) in s.cats.iter().enumerate() {
                        out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{}</c:v></c:pt>", crate::xml_text::text(c)));
                    }
                    out.push_str("</c:lvl></c:multiLvlStrCache></c:multiLvlStrRef>");
                } else {
                    out.push_str(&format!(
                        "<c:strRef><c:f>{}</c:f><c:strCache><c:ptCount val=\"{}\"/>",
                        crate::xml_text::text(&s.cat_ref),
                        s.cats.len()
                    ));
                    for (k, c) in s.cats.iter().enumerate() {
                        out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{}</c:v></c:pt>", crate::xml_text::text(c)));
                    }
                    out.push_str("</c:strCache></c:strRef>");
                }
            } else {
                out.push_str(&format!("<c:strLit><c:ptCount val=\"{}\"/>", s.cats.len()));
                for (k, c) in s.cats.iter().enumerate() {
                    out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{}</c:v></c:pt>", crate::xml_text::text(c)));
                }
                out.push_str("</c:strLit>");
            }
            out.push_str("</c:cat>");
        }
        out.push_str("<c:val>");
        if !s.val_ref.is_empty() {
            out.push_str(&format!(
                "<c:numRef><c:f>{}</c:f><c:numCache><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>",
                crate::xml_text::text(&s.val_ref),
                s.vals.len()
            ));
            for (k, &v) in s.vals.iter().enumerate() {
                if v.is_finite() {
                    out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{v}</c:v></c:pt>"));
                }
            }
            out.push_str("</c:numCache></c:numRef>");
        } else {
            out.push_str(&format!(
                "<c:numLit><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>",
                s.vals.len()
            ));
            for (k, &v) in s.vals.iter().enumerate() {
                if v.is_finite() {
                    out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{v}</c:v></c:pt>"));
                }
            }
            out.push_str("</c:numLit>");
        }
        out.push_str("</c:val>");
        if is_smooth_line && s.smooth {
            out.push_str("<c:smooth val=\"1\"/>");
        }
        if !s.raw_ser_ext.is_empty() {
            out.push_str(&s.raw_ser_ext);
        }
        out.push_str(&format!("</{tag}>"));
    }
    out
}

fn scatter_or_bubble_body(ch: &Chart, is_bubble: bool, indices: &[usize]) -> String {
    let theme = crate::chart_engine::theme_spec(ch.style.theme);
    let mut out = String::new();
    for (slot, s) in ch.series.iter().enumerate() {
        let i = indices.get(slot).copied().unwrap_or(slot);
        let color = match s.color {
            Some(c) => hex_rgb(c),
            None => hex_rgb(theme.palette[i % theme.palette.len()]),
        };
        out.push_str(&format!("<c:ser><c:idx val=\"{i}\"/><c:order val=\"{i}\"/>"));
        if !s.name_ref.is_empty() {
            out.push_str(&format!(
                "<c:tx><c:strRef><c:f>{}</c:f><c:strCache><c:ptCount val=\"1\"/><c:pt idx=\"0\"><c:v>{}</c:v></c:pt></c:strCache></c:strRef></c:tx>",
                crate::xml_text::text(&s.name_ref),
                crate::xml_text::text(&s.name)
            ));
        } else if !s.name.is_empty() {
            out.push_str(&format!("<c:tx><c:v>{}</c:v></c:tx>", crate::xml_text::text(&s.name)));
        }
        if is_bubble {
            out.push_str(&series_sp_pr(&color, false, s));
        } else {
            out.push_str(&series_sp_pr(&color, true, s));
            let sym = if s.marker == MarkerStyle::Auto {
                "circle"
            } else {
                s.marker.ooxml_val()
            };
            out.push_str(&format!("<c:marker><c:symbol val=\"{sym}\"/></c:marker>"));
        }
        for dpt in &s.raw_dpts {
            out.push_str(dpt);
        }
        if any_labels_for_series(ch, s) {
            out.push_str(&dlbls_xml_for_series(ch, s));
        }
        out.push_str(&trendlines_xml(s));
        out.push_str(&error_bars_xml(s, false, true));
        let xs: Vec<f64> = if !s.xv.is_empty() {
            s.xv.clone()
        } else {
            s.cats
                .iter()
                .enumerate()
                .map(|(k, c)| c.trim().parse::<f64>().unwrap_or(k as f64 + 1.0))
                .collect()
        };
        out.push_str("<c:xVal>");
        if !s.cat_ref.is_empty() {
            out.push_str(&format!(
                "<c:numRef><c:f>{}</c:f><c:numCache><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>",
                crate::xml_text::text(&s.cat_ref),
                xs.len()
            ));
            for (k, &x) in xs.iter().enumerate() {
                if x.is_finite() {
                    out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{x}</c:v></c:pt>"));
                }
            }
            out.push_str("</c:numCache></c:numRef>");
        } else {
            out.push_str(&format!(
                "<c:numLit><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>",
                xs.len()
            ));
            for (k, &x) in xs.iter().enumerate() {
                if x.is_finite() {
                    out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{x}</c:v></c:pt>"));
                }
            }
            out.push_str("</c:numLit>");
        }
        out.push_str("</c:xVal>");
        out.push_str("<c:yVal>");
        if !s.val_ref.is_empty() {
            out.push_str(&format!(
                "<c:numRef><c:f>{}</c:f><c:numCache><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>",
                crate::xml_text::text(&s.val_ref),
                s.vals.len()
            ));
            for (k, &v) in s.vals.iter().enumerate() {
                if v.is_finite() {
                    out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{v}</c:v></c:pt>"));
                }
            }
            out.push_str("</c:numCache></c:numRef>");
        } else {
            out.push_str(&format!(
                "<c:numLit><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>",
                s.vals.len()
            ));
            for (k, &v) in s.vals.iter().enumerate() {
                if v.is_finite() {
                    out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{v}</c:v></c:pt>"));
                }
            }
            out.push_str("</c:numLit>");
        }
        out.push_str("</c:yVal>");
        if is_bubble {
            let sz: Vec<f64> = if !s.sizes.is_empty() {
                s.sizes.clone()
            } else {
                vec![10.0; s.vals.len()]
            };
            out.push_str("<c:bubbleSize>");
            if !s.size_ref.is_empty() {
                out.push_str(&format!(
                    "<c:numRef><c:f>{}</c:f><c:numCache><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>",
                    crate::xml_text::text(&s.size_ref),
                    sz.len()
                ));
                for (k, &v) in sz.iter().enumerate() {
                    if v.is_finite() {
                        out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{v}</c:v></c:pt>"));
                    }
                }
                out.push_str("</c:numCache></c:numRef>");
            } else {
                out.push_str(&format!(
                    "<c:numLit><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>",
                    sz.len()
                ));
                for (k, &v) in sz.iter().enumerate() {
                    if v.is_finite() {
                        out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{v}</c:v></c:pt>"));
                    }
                }
                out.push_str("</c:numLit>");
            }
            out.push_str("</c:bubbleSize>");
        } else if s.smooth {
            out.push_str("<c:smooth val=\"1\"/>");
        }
        if !s.raw_ser_ext.is_empty() {
            out.push_str(&s.raw_ser_ext);
        }
        out.push_str("</c:ser>");
    }
    out
}

fn title_xml(title: &str, title_ref: &str) -> String {
    if !title_ref.is_empty() {
        let cache = if title.is_empty() {
            String::new()
        } else {
            format!(
                "<c:strCache><c:ptCount val=\"1\"/><c:pt idx=\"0\"><c:v>{}</c:v></c:pt></c:strCache>",
                crate::xml_text::text(title)
            )
        };
        format!(
            "<c:title><c:tx><c:strRef><c:f>{}</c:f>{cache}</c:strRef></c:tx><c:overlay val=\"0\"/></c:title>",
            crate::xml_text::text(title_ref)
        )
    } else if !title.is_empty() {
        format!(
            "<c:title><c:tx><c:rich><a:bodyPr/><a:p><a:r><a:t>{}</a:t></a:r></a:p></c:rich></c:tx><c:overlay val=\"0\"/></c:title>",
            crate::xml_text::text(title)
        )
    } else {
        String::new()
    }
}

fn axis_title_xml(t: &str, title_ref: &str) -> String {
    title_xml(t, title_ref)
}

fn scaling_xml(ax: &AxisConfig) -> String {
    let orient = if ax.reverse { "maxMin" } else { "minMax" };
    let mut s = String::from("<c:scaling>");
    if let Some(b) = ax.log_base.filter(|b| *b > 1.0) {
        s.push_str(&format!("<c:logBase val=\"{b}\"/>"));
    }
    s.push_str(&format!("<c:orientation val=\"{orient}\"/>"));
    // OOXML Schema 顺序：logBase -> orientation -> max -> min（两个独立子元素！）
    if let Some(mx) = ax.max.filter(|v| v.is_finite()) {
        s.push_str(&format!("<c:max val=\"{mx}\"/>"));
    }
    if let Some(mn) = ax.min.filter(|v| v.is_finite()) {
        s.push_str(&format!("<c:min val=\"{mn}\"/>"));
    }
    s.push_str("</c:scaling>");
    s
}

fn cat_ax_xml(
    ax_id: usize,
    cross_ax: usize,
    pos: &str,
    ax: &AxisConfig,
    hidden: bool,
    crosses_max: bool,
) -> String {
    let del = if hidden || ax.hidden { "1" } else { "0" };
    let tag = if ax.is_date_axis { "dateAx" } else { "catAx" };
    let mut s = format!(
        "<c:{tag}><c:axId val=\"{ax_id}\"/>{}<c:delete val=\"{del}\"/><c:axPos val=\"{pos}\"/>",
        scaling_xml(ax)
    );
    if ax.show_major_grid {
        s.push_str("<c:majorGridlines/>");
    }
    if ax.show_minor_grid {
        s.push_str("<c:minorGridlines/>");
    }
    s.push_str(&axis_title_xml(&ax.title, &ax.title_ref));
    if !ax.num_fmt.is_empty() {
        s.push_str(&format!(
            "<c:numFmt formatCode=\"{}\" sourceLinked=\"0\"/>",
            crate::xml_text::attr(&ax.num_fmt)
        ));
    }
    s.push_str(&format!("<c:crossAx val=\"{cross_ax}\"/>"));
    if crosses_max {
        s.push_str("<c:crosses val=\"max\"/>");
    }
    if ax.is_date_axis {
        // ECMA-376 CT_DateAx: crossAx -> crosses -> baseTimeUnit -> majorUnit -> majorTimeUnit -> minorTimeUnit
        let valid_unit = |u: &str| matches!(u, "days" | "months" | "years");
        if valid_unit(&ax.base_time_unit) {
            s.push_str(&format!("<c:baseTimeUnit val=\"{}\"/>", ax.base_time_unit));
        }
        if let Some(u) = ax.major_unit.filter(|u| u.is_finite() && *u > 0.0) {
            s.push_str(&format!("<c:majorUnit val=\"{u}\"/>"));
        }
        if valid_unit(&ax.major_time_unit) {
            s.push_str(&format!("<c:majorTimeUnit val=\"{}\"/>", ax.major_time_unit));
        }
        if valid_unit(&ax.minor_time_unit) {
            s.push_str(&format!("<c:minorTimeUnit val=\"{}\"/>", ax.minor_time_unit));
        }
    }
    s.push_str(&format!("</c:{tag}>"));
    s
}

fn val_ax_xml(
    ax_id: usize,
    cross_ax: usize,
    pos: &str,
    ax: &AxisConfig,
    crosses_max: bool,
) -> String {
    let del = if ax.hidden { "1" } else { "0" };
    let mut s = format!(
        "<c:valAx><c:axId val=\"{ax_id}\"/>{}<c:delete val=\"{del}\"/><c:axPos val=\"{pos}\"/>",
        scaling_xml(ax)
    );
    if ax.show_major_grid {
        s.push_str("<c:majorGridlines/>");
    }
    if ax.show_minor_grid {
        s.push_str("<c:minorGridlines/>");
    }
    s.push_str(&axis_title_xml(&ax.title, &ax.title_ref));
    if !ax.num_fmt.is_empty() {
        s.push_str(&format!(
            "<c:numFmt formatCode=\"{}\" sourceLinked=\"0\"/>",
            crate::xml_text::attr(&ax.num_fmt)
        ));
    }
    s.push_str(&format!("<c:crossAx val=\"{cross_ax}\"/>"));
    if crosses_max {
        s.push_str("<c:crosses val=\"max\"/>");
    }
    if let Some(u) = ax.major_unit.filter(|u| u.is_finite() && *u > 0.0) {
        s.push_str(&format!("<c:majorUnit val=\"{u}\"/>"));
    }
    s.push_str("</c:valAx>");
    s
}

fn cellan_ext_xml(ch: &Chart) -> String {
    let needs_ext = matches!(
        ch.kind,
        ChartKind::Waterfall
            | ChartKind::Funnel
            | ChartKind::Treemap
            | ChartKind::Histogram
            | ChartKind::BoxWhisker
    ) || ch.style.theme != crate::charts::ChartThemeId::CellanModern
        || !ch.subtitle.is_empty()
        || !ch.source_range.is_empty()
        || !ch.ref_lines.is_empty()
        || ch.analytics.highlight_extrema
        || ch.analytics.show_growth_badge
        || ch.analytics.show_summary_bar
        || ch.analytics.show_pareto_line
        || ch.analytics.hist_bins.is_some()
        || !ch.analytics.waterfall_totals.is_empty()
        || !ch.analytics.waterfall_deltas.is_empty()
        || ch.analytics.show_center_kpi
        || !ch.analytics.center_kpi_title.is_empty()
        || !ch.style.rounded_bars
        || !ch.style.show_card_shadow
        || ch.style.transparent_bg
        || ch.style.bg_color.is_some()
        || ch.style.border_color.is_some()
        || ch.style.no_border
        || (ch.style.border_width_pt.is_finite() && ch.style.border_width_pt > 0.0)
        || ch.style.effective_font_scale_pct() != 100
        || ch.style.switch_row_col
        || !ch.hidden_categories.is_empty()
        || !ch.series_name_mode.is_auto()
        || !ch.cat_name_mode.is_auto()
        || ch.series.iter().any(|s| s.stepped || s.hidden);
    if !needs_ext {
        return String::new();
    }
    let b = |v: bool| if v { "1" } else { "0" };
    let mut meta = format!(
        "<cellan:meta kind=\"{}\" theme=\"{}\" roundedBars=\"{}\" shadow=\"{}\" transparentBg=\"{}\" switchRowCol=\"{}\" extrema=\"{}\" growthBadge=\"{}\" summaryBar=\"{}\" pareto=\"{}\" centerKpi=\"{}\"",
        ch.kind.ext_code(),
        ch.style.theme.code(),
        b(ch.style.rounded_bars),
        b(ch.style.show_card_shadow),
        b(ch.style.transparent_bg),
        b(ch.style.switch_row_col),
        b(ch.analytics.highlight_extrema),
        b(ch.analytics.show_growth_badge),
        b(ch.analytics.show_summary_bar),
        b(ch.analytics.show_pareto_line),
        b(ch.analytics.show_center_kpi),
    );
    if !ch.subtitle.is_empty() {
        meta.push_str(&format!(" subtitle=\"{}\"", crate::xml_text::attr(&ch.subtitle)));
    }
    if !ch.source_range.is_empty() {
        meta.push_str(&format!(" sourceRange=\"{}\"", crate::xml_text::attr(&ch.source_range)));
    }
    if let Some(bg) = ch.style.bg_color
        && !ch.style.transparent_bg
    {
        meta.push_str(&format!(" bgColor=\"{}\"", hex_rgb(bg)));
    }
    if ch.style.no_border {
        meta.push_str(" noBorder=\"1\"");
    } else {
        if let Some(bc) = ch.style.border_color {
            meta.push_str(&format!(" borderColor=\"{}\"", hex_rgb(bc)));
        }
        if ch.style.border_width_pt.is_finite() && ch.style.border_width_pt > 0.0 {
            meta.push_str(&format!(" borderW=\"{:.2}\"", ch.style.border_width_pt.clamp(0.5, 6.0)));
        }
    }
    if ch.style.effective_font_scale_pct() != 100 {
        meta.push_str(&format!(" fontScale=\"{}\"", ch.style.effective_font_scale_pct()));
    }
    if let Some(bins) = ch.analytics.hist_bins {
        meta.push_str(&format!(" histBins=\"{bins}\""));
    }
    if !ch.analytics.center_kpi_title.is_empty() {
        meta.push_str(&format!(
            " centerKpiTitle=\"{}\"",
            crate::xml_text::attr(&ch.analytics.center_kpi_title)
        ));
    }
    if !ch.analytics.waterfall_deltas.is_empty() {
        let encoded = crate::charts::encode_hidden_categories_attr(&ch.analytics.waterfall_deltas);
        meta.push_str(&format!(" wfDeltas=\"{encoded}\""));
    }
    if !ch.analytics.waterfall_totals.is_empty() {
        let joined: Vec<String> = ch
            .analytics
            .waterfall_totals
            .iter()
            .map(|i| i.to_string())
            .collect();
        meta.push_str(&format!(" wfTotals=\"{}\"", joined.join(",")));
    }
    if ch.series.iter().any(|s| s.stepped) {
        let mask: Vec<&str> = ch.series.iter().map(|s| b(s.stepped)).collect();
        meta.push_str(&format!(" steppedMask=\"{}\"", mask.join(",")));
    }
    if ch.series.iter().any(|s| s.hidden) {
        let mask: Vec<&str> = ch.series.iter().map(|s| b(s.hidden)).collect();
        meta.push_str(&format!(" hiddenMask=\"{}\"", mask.join(",")));
    }
    if !ch.hidden_categories.is_empty() {
        let encoded = crate::charts::encode_hidden_categories_attr(&ch.hidden_categories);
        if !encoded.is_empty() {
            meta.push_str(&format!(" hiddenCats=\"{encoded}\""));
        }
    }
    if !ch.series_name_mode.is_auto() {
        meta.push_str(&format!(" serNameMode=\"{}\"", ch.series_name_mode.code()));
    }
    if !ch.cat_name_mode.is_auto() {
        meta.push_str(&format!(" catNameMode=\"{}\"", ch.cat_name_mode.code()));
    }
    meta.push('>');
    for rl in &ch.ref_lines {
        let ax = match rl.axis {
            RefLineAxis::YPrimary => "y1",
            RefLineAxis::YSecondary => "y2",
            RefLineAxis::X => "x",
        };
        let (mode, v1, v2) = match rl.mode {
            RefLineMode::Fixed(v) => ("fixed", Some(v), None),
            RefLineMode::Mean => ("mean", None, None),
            RefLineMode::Median => ("median", None, None),
            RefLineMode::Min => ("min", None, None),
            RefLineMode::Max => ("max", None, None),
            RefLineMode::Percentile(p) => ("pct", Some(p), None),
            RefLineMode::Band { low, high } => ("band", Some(low), Some(high)),
            RefLineMode::StdDevBand => ("stdBand", None, None),
        };
        if v1.is_some_and(|x| !x.is_finite()) || v2.is_some_and(|x| !x.is_finite()) {
            continue;
        }
        meta.push_str(&format!(
            "<cellan:refLine label=\"{}\" axis=\"{ax}\" mode=\"{mode}\" color=\"{}\" dash=\"{}\"",
            crate::xml_text::attr(&rl.label),
            hex_rgb(rl.color),
            rl.dash.code()
        ));
        if let Some(a) = v1 {
            meta.push_str(&format!(" v1=\"{a}\""));
        }
        if let Some(c) = v2 {
            meta.push_str(&format!(" v2=\"{c}\""));
        }
        meta.push_str("/>");
    }
    meta.push_str("</cellan:meta>");
    format!(
        "<c:extLst><c:ext uri=\"{{8B62D2D1-4C5E-4A91-9A63-CELLANCHART1}}\" xmlns:cellan=\"urn:cellan:chart:v1\">{meta}</c:ext></c:extLst>"
    )
}

#[derive(Default)]
struct PreservedChartMeta {
    lang: String,
    rounded_corners: String,
    style: String,
    clr_map_ovr: String,
    pivot_fmt_id: Option<String>,
    pivot_source_ext: String,
    protection: String,
    pivot_fmts: String,
    view3d: String,
    floor: String,
    side_wall: String,
    back_wall: String,
    chart_ext_lst: String,
    print_settings: String,
    space_extra_exts: Vec<String>,
}

impl PreservedChartMeta {
    fn from_existing_xml(xml: &str, keep_pivot_meta: bool) -> Self {
        let mut meta = Self::default();
        let Ok(doc) = roxmltree::Document::parse(xml) else {
            return meta;
        };
        let root = doc.root_element();
        if root.tag_name().name() != "chartSpace" {
            return meta;
        }
        for child in root.children().filter(|n| n.is_element()) {
            match child.tag_name().name() {
                "lang" => {
                    if let Some(raw) = crate::charts::capture_chart_fragment(child, xml) {
                        meta.lang = raw;
                    }
                }
                "roundedCorners" => {
                    if let Some(raw) = crate::charts::capture_chart_fragment(child, xml) {
                        meta.rounded_corners = raw;
                    }
                }
                "style" => {
                    if let Some(raw) = crate::charts::capture_chart_fragment(child, xml) {
                        meta.style = raw;
                    }
                }
                "clrMapOvr" => {
                    if let Some(raw) = crate::charts::capture_chart_fragment(child, xml) {
                        meta.clr_map_ovr = raw;
                    }
                }
                "pivotSource" if keep_pivot_meta => {
                    if let Some(fmt_id) = child
                        .children()
                        .find(|n| n.is_element() && n.tag_name().name() == "fmtId")
                        .and_then(|n| n.attribute("val"))
                    {
                        meta.pivot_fmt_id = Some(fmt_id.to_owned());
                    }
                    if let Some(ext) = child
                        .children()
                        .find(|n| n.is_element() && n.tag_name().name() == "extLst")
                        && let Some(raw) = crate::charts::capture_chart_fragment(ext, xml)
                    {
                        meta.pivot_source_ext = raw;
                    }
                }
                "protection" => {
                    if let Some(raw) = crate::charts::capture_chart_fragment(child, xml) {
                        meta.protection = raw;
                    }
                }
                "chart" => {
                    for c_child in child.children().filter(|n| n.is_element()) {
                        match c_child.tag_name().name() {
                            "pivotFmts" if keep_pivot_meta => {
                                if let Some(raw) = crate::charts::capture_chart_fragment(c_child, xml)
                                {
                                    meta.pivot_fmts = raw;
                                }
                            }
                            "view3D" => {
                                if let Some(raw) = crate::charts::capture_chart_fragment(c_child, xml)
                                {
                                    meta.view3d = raw;
                                }
                            }
                            "floor" => {
                                if let Some(raw) = crate::charts::capture_chart_fragment(c_child, xml)
                                {
                                    meta.floor = raw;
                                }
                            }
                            "sideWall" => {
                                if let Some(raw) = crate::charts::capture_chart_fragment(c_child, xml)
                                {
                                    meta.side_wall = raw;
                                }
                            }
                            "backWall" => {
                                if let Some(raw) = crate::charts::capture_chart_fragment(c_child, xml)
                                {
                                    meta.back_wall = raw;
                                }
                            }
                            "extLst" => {
                                if keep_pivot_meta
                                    || !xml[c_child.range()].contains("pivotOptions")
                                {
                                    if let Some(raw) =
                                        crate::charts::capture_chart_fragment(c_child, xml)
                                    {
                                        meta.chart_ext_lst = raw;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "printSettings" => {
                    if let Some(raw) = crate::charts::capture_chart_fragment(child, xml) {
                        meta.print_settings = raw;
                    }
                }
                "extLst" => {
                    for ext in child
                        .children()
                        .filter(|n| n.is_element() && n.tag_name().name() == "ext")
                    {
                        let uri = ext.attribute("uri").unwrap_or("");
                        if uri.contains("CELLANCHART") {
                            continue;
                        }
                        if !keep_pivot_meta && xml[ext.range()].contains("pivotOptions") {
                            continue;
                        }
                        if let Some(raw) = crate::charts::capture_chart_fragment(ext, xml) {
                            meta.space_extra_exts.push(raw);
                        }
                    }
                }
                _ => {}
            }
        }
        meta
    }

    fn all_fragments(&self) -> Vec<&str> {
        let mut v: Vec<&str> = vec![
            &self.lang,
            &self.rounded_corners,
            &self.style,
            &self.clr_map_ovr,
            &self.pivot_source_ext,
            &self.protection,
            &self.pivot_fmts,
            &self.view3d,
            &self.floor,
            &self.side_wall,
            &self.back_wall,
            &self.chart_ext_lst,
            &self.print_settings,
        ];
        for ext in &self.space_extra_exts {
            v.push(ext.as_str());
        }
        v
    }
}

/// 测试用：直接拿到整段 chart XML
pub fn chart_xml_for_test(ch: &Chart) -> String {
    chart_xml(ch, crate::model::DateSystem::D1900)
}

/// 测试用：按指定日期体系生成整段 chart XML
pub fn chart_xml_for_test_in(ch: &Chart, date_system: crate::model::DateSystem) -> String {
    chart_xml(ch, date_system)
}

fn normalize_pivot_source(raw: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = raw.strip_prefix("[]") {
        std::borrow::Cow::Owned(format!("[0]{rest}"))
    } else if let Some(rest) = raw.strip_prefix("'[]") {
        std::borrow::Cow::Owned(format!("'[0]{rest}"))
    } else {
        std::borrow::Cow::Borrowed(raw)
    }
}

fn chart_xml(ch: &Chart, date_system: crate::model::DateSystem) -> String {
    chart_xml_with_preserved(ch, date_system, None)
}

fn chart_xml_with_preserved(
    ch: &Chart,
    date_system: crate::model::DateSystem,
    preserved: Option<&PreservedChartMeta>,
) -> String {
    use ChartKind::*;
    let x_ax = ch.effective_x_axis();
    let y_ax = ch.effective_y_axis();
    let y2_ax = &ch.y2_axis;
    let gap = ch.style.gap_width.clamp(0, 500);

    let extra_frags: Vec<&str> = preserved.map_or_else(Vec::new, PreservedChartMeta::all_fragments);
    let extra_ns = extra_chart_namespaces(ch, &extra_frags);
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <c:chartSpace xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\" \
         xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
         xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"{extra_ns}>",
    );
    // ECMA-376 CT_ChartSpace sequence:
    // date1904 -> lang -> roundedCorners -> style -> clrMapOvr -> pivotSource -> protection -> chart -> spPr -> txPr -> externalData -> printSettings -> userShapes -> extLst
    if date_system.is_1904() {
        out.push_str("<c:date1904 val=\"1\"/>");
    }
    if let Some(p) = preserved {
        out.push_str(&p.lang);
        out.push_str(&p.rounded_corners);
        out.push_str(&p.style);
        out.push_str(&p.clr_map_ovr);
    }
    if !ch.pivot_source.is_empty() {
        let source = normalize_pivot_source(&ch.pivot_source);
        let fmt_id = preserved
            .and_then(|p| p.pivot_fmt_id.as_deref())
            .unwrap_or("0");
        let ps_ext = preserved.map_or("", |p| p.pivot_source_ext.as_str());
        out.push_str(&format!(
            "<c:pivotSource><c:name>{}</c:name><c:fmtId val=\"{}\"/>{ps_ext}</c:pivotSource>",
            crate::xml_text::text(&source),
            crate::xml_text::attr(fmt_id)
        ));
    }
    if let Some(p) = preserved {
        out.push_str(&p.protection);
    }
    out.push_str("<c:chart>");
    out.push_str(&title_xml(&ch.title, &ch.title_ref));
    if let Some(p) = preserved {
        if !ch.pivot_source.is_empty() {
            out.push_str(&p.pivot_fmts);
        }
        out.push_str(&p.view3d);
        out.push_str(&p.floor);
        out.push_str(&p.side_wall);
        out.push_str(&p.back_wall);
    }
    out.push_str("<c:plotArea><c:layout/>");

    let is_multi_series_combo = matches!(ch.kind, Combo)
        || ch
            .series
            .iter()
            .any(|s| s.kind.is_some_and(|k| k != ch.kind && !matches!(k, Combo)) || s.secondary);

    let emit_minimal_bar_fallback = |out: &mut String| {
        out.push_str(&format!(
            "<c:barChart><c:barDir val=\"col\"/><c:grouping val=\"clustered\"/><c:varyColors val=\"0\"/><c:gapWidth val=\"{gap}\"/><c:axId val=\"1\"/><c:axId val=\"2\"/></c:barChart>"
        ));
        out.push_str(&cat_ax_xml(1, 2, "b", &x_ax, false, false));
        out.push_str(&val_ax_xml(2, 1, "l", &y_ax, false));
    };

    if is_multi_series_combo
        && !matches!(
            ch.kind,
            Pie | Doughnut | Radar | Waterfall | Funnel | Treemap | Histogram | BoxWhisker | Unknown
        )
    {
        let mut groups: Vec<(ChartKind, bool, Vec<usize>)> = Vec::new();
        for (i, se) in ch.series.iter().enumerate() {
            let gk = se.effective_kind(ch.kind);
            match groups.iter_mut().find(|g| g.0 == gk && g.1 == se.secondary) {
                Some(g) => g.2.push(i),
                None => groups.push((gk, se.secondary, vec![i])),
            }
        }
        if groups.is_empty() {
            emit_minimal_bar_fallback(&mut out);
        } else {
            let numeric_x = |kind: ChartKind| matches!(kind, Scatter | Bubble);
            let has_primary = groups.iter().any(|g| !g.1);
            let has_sub = groups.iter().any(|g| g.1);
            let any_cat = groups.iter().any(|&(k, _, _)| !numeric_x(k));
            let any_xy = groups.iter().any(|&(k, _, _)| numeric_x(k));
            let same_side_mixed = [false, true].into_iter().any(|sub| {
                groups.iter().any(|&(k, s, _)| s == sub && !numeric_x(k))
                    && groups.iter().any(|&(k, s, _)| s == sub && numeric_x(k))
            });

            // ECMA-376 allows at most 2 symmetric axis pairs (4 axes total).
            // When Category and XY coexist on the same side, dedicate pair (1,2) to Category
            // and pair (3,4) to XY so every pair has strictly symmetric crossAx and <= 4 axes.
            let pair_for = |gk: ChartKind, sub: bool| -> (usize, usize) {
                if same_side_mixed {
                    if numeric_x(gk) { (3, 4) } else { (1, 2) }
                } else if sub {
                    (3, 4)
                } else {
                    (1, 2)
                }
            };

            for (gk, sub, idxs) in &groups {
                let mut tmp = ch.clone();
                tmp.kind = *gk;
                tmp.series = idxs.iter().filter_map(|i| ch.series.get(*i).cloned()).collect();
                let (a1, a2) = pair_for(*gk, *sub);
                match gk {
                    Column | ColumnStacked | ColumnStacked100 | Bar | BarStacked | BarStacked100 => {
                        let dir = if gk.is_horizontal() { "bar" } else { "col" };
                        let grp = if gk.is_percent_stacked() {
                            "percentStacked"
                        } else if gk.is_stacked() {
                            "stacked"
                        } else {
                            "clustered"
                        };
                        out.push_str(&format!(
                            "<c:barChart><c:barDir val=\"{dir}\"/><c:grouping val=\"{grp}\"/><c:varyColors val=\"0\"/>"
                        ));
                        out.push_str(&series_body_at(&tmp, idxs));
                        out.push_str(&format!(
                            "<c:gapWidth val=\"{gap}\"/><c:axId val=\"{a1}\"/><c:axId val=\"{a2}\"/></c:barChart>"
                        ));
                    }
                    Area | AreaStacked | AreaStacked100 => {
                        let grp = if gk.is_percent_stacked() {
                            "percentStacked"
                        } else if gk.is_stacked() {
                            "stacked"
                        } else {
                            "standard"
                        };
                        out.push_str(&format!(
                            "<c:areaChart><c:grouping val=\"{grp}\"/><c:varyColors val=\"0\"/>"
                        ));
                        out.push_str(&series_body_at(&tmp, idxs));
                        out.push_str(&format!(
                            "<c:axId val=\"{a1}\"/><c:axId val=\"{a2}\"/></c:areaChart>"
                        ));
                    }
                    Scatter => {
                        out.push_str(
                            "<c:scatterChart><c:scatterStyle val=\"lineMarker\"/><c:varyColors val=\"0\"/>",
                        );
                        out.push_str(&scatter_or_bubble_body(&tmp, false, idxs));
                        out.push_str(&format!(
                            "<c:axId val=\"{a1}\"/><c:axId val=\"{a2}\"/></c:scatterChart>"
                        ));
                    }
                    Bubble => {
                        out.push_str("<c:bubbleChart><c:varyColors val=\"0\"/>");
                        out.push_str(&scatter_or_bubble_body(&tmp, true, idxs));
                        out.push_str(&format!(
                            "<c:bubbleScale val=\"100\"/><c:axId val=\"{a1}\"/><c:axId val=\"{a2}\"/></c:bubbleChart>"
                        ));
                    }
                    _ => {
                        let grp = if matches!(gk, LineStacked) {
                            "stacked"
                        } else {
                            "standard"
                        };
                        out.push_str(&format!(
                            "<c:lineChart><c:grouping val=\"{grp}\"/><c:varyColors val=\"0\"/>"
                        ));
                        out.push_str(&series_body_at(&tmp, idxs));
                        out.push_str(&format!(
                            "<c:marker val=\"0\"/><c:axId val=\"{a1}\"/><c:axId val=\"{a2}\"/></c:lineChart>"
                        ));
                    }
                }
            }

            if same_side_mixed {
                // Pair (1, 2): Category groups; Pair (3, 4): XY groups.
                if any_cat {
                    let cat_horiz = groups
                        .iter()
                        .filter(|&&(k, _, _)| !numeric_x(k))
                        .all(|&(k, _, _)| k.is_horizontal());
                    let (cpos, vpos) = if cat_horiz { ("l", "b") } else { ("b", "l") };
                    out.push_str(&cat_ax_xml(1, 2, cpos, &x_ax, false, false));
                    out.push_str(&val_ax_xml(2, 1, vpos, &y_ax, false));
                }
                if any_xy {
                    let xy_secondary = groups.iter().any(|&(k, s, _)| numeric_x(k) && s);
                    let mut xy_x = x_ax.clone();
                    xy_x.hidden = true;
                    out.push_str(&val_ax_xml(3, 4, "b", &xy_x, false));
                    if xy_secondary {
                        out.push_str(&val_ax_xml(4, 3, "r", y2_ax, true));
                    } else {
                        let mut xy_y = y_ax.clone();
                        xy_y.hidden = true;
                        out.push_str(&val_ax_xml(4, 3, "l", &xy_y, false));
                    }
                }
            } else {
                for sub in [false, true] {
                    if (!sub && !has_primary) || (sub && !has_sub) {
                        continue;
                    }
                    let (xid, yid) = if sub { (3, 4) } else { (1, 2) };
                    let side_is_xy = groups
                        .iter()
                        .filter(|&&(_, s, _)| s == sub)
                        .all(|&(k, _, _)| numeric_x(k));
                    let side_horiz = !side_is_xy
                        && groups
                            .iter()
                            .filter(|&&(_, s, _)| s == sub)
                            .all(|&(k, _, _)| k.is_horizontal());
                    let hide_x = sub && has_primary;
                    let (xpos, ypos) = if side_horiz {
                        if sub { ("r", "t") } else { ("l", "b") }
                    } else if sub {
                        ("b", "r")
                    } else {
                        ("b", "l")
                    };
                    if side_is_xy {
                        let mut xy = x_ax.clone();
                        xy.hidden |= hide_x;
                        out.push_str(&val_ax_xml(xid, yid, xpos, &xy, false));
                    } else {
                        out.push_str(&cat_ax_xml(xid, yid, xpos, &x_ax, hide_x, false));
                    }
                    let cfg = if sub { y2_ax } else { &y_ax };
                    // `crosses` says where this axis meets its crossAx: the secondary value axis
                    // sits at the far end of its category axis.
                    out.push_str(&val_ax_xml(yid, xid, ypos, cfg, sub));
                }
            }
        }
    } else {
        match ch.kind {
            Column | ColumnStacked | ColumnStacked100 | Bar | BarStacked | BarStacked100
            | Waterfall | Funnel | Treemap | Histogram | BoxWhisker => {
                let dir = if ch.kind.is_horizontal() { "bar" } else { "col" };
                let grp = if ch.kind.is_percent_stacked() {
                    "percentStacked"
                } else if ch.kind.is_stacked() {
                    "stacked"
                } else {
                    "clustered"
                };
                out.push_str(&format!(
                    "<c:barChart><c:barDir val=\"{dir}\"/><c:grouping val=\"{grp}\"/><c:varyColors val=\"0\"/>"
                ));
                out.push_str(&series_body(ch));
                out.push_str(&format!(
                    "<c:gapWidth val=\"{gap}\"/><c:axId val=\"1\"/><c:axId val=\"2\"/></c:barChart>"
                ));
                let (cat_pos, val_pos) = if ch.kind.is_horizontal() {
                    ("l", "b")
                } else {
                    ("b", "l")
                };
                out.push_str(&cat_ax_xml(1, 2, cat_pos, &x_ax, false, false));
                out.push_str(&val_ax_xml(2, 1, val_pos, &y_ax, false));
            }
            Line | LineStacked | Area | AreaStacked | AreaStacked100 => {
                let is_line = matches!(ch.kind, Line | LineStacked);
                let tag = if is_line { "lineChart" } else { "areaChart" };
                let grp = if ch.kind.is_percent_stacked() {
                    "percentStacked"
                } else if ch.kind.is_stacked() {
                    "stacked"
                } else {
                    "standard"
                };
                out.push_str(&format!(
                    "<c:{tag}><c:grouping val=\"{grp}\"/><c:varyColors val=\"0\"/>"
                ));
                out.push_str(&series_body(ch));
                if is_line {
                    out.push_str("<c:marker val=\"1\"/>");
                }
                out.push_str(&format!(
                    "<c:axId val=\"1\"/><c:axId val=\"2\"/></c:{tag}>"
                ));
                out.push_str(&cat_ax_xml(1, 2, "b", &x_ax, false, false));
                out.push_str(&val_ax_xml(2, 1, "l", &y_ax, false));
            }
            Pie | Doughnut => {
                let tag = if matches!(ch.kind, Pie) {
                    "pieChart"
                } else {
                    "doughnutChart"
                };
                out.push_str(&format!("<c:{tag}><c:varyColors val=\"1\"/>"));
                if matches!(ch.kind, Pie) {
                    out.push_str(&series_xml(ch, ch.visible_plot_series(), "c:ser"));
                } else {
                    out.push_str(&series_body(ch));
                }
                out.push_str(&format!(
                    "<c:firstSliceAng val=\"{}\"/>",
                    ch.style.first_slice_ang % 360
                ));
                if matches!(ch.kind, Doughnut) {
                    out.push_str(&format!(
                        "<c:holeSize val=\"{}\"/>",
                        ch.style.hole_size.clamp(10, 90)
                    ));
                }
                if matches!(ch.kind, Pie) {
                    // Only the visible slice source belongs in the standard pie.
                    // Keep the others in the plot extension with their original order.
                    // The parser and in-place reference updates both use c:order, so
                    // sheet edits can still move the other series' references.
                    let active = ch.visible_plot_series().next().map(|(i, _)| i);
                    if ch.series.len() > usize::from(active.is_some()) {
                        let others = ch.series.iter().enumerate().filter(|(i, _)| Some(*i) != active);
                        out.push_str(r#"<c:extLst><c:ext uri="{8B62D2D1-4C5E-4A91-9A63-CELLANCHART1}" xmlns:cellan="urn:cellan:chart:v1"><cellan:pieAlternates>"#);
                        out.push_str(&series_xml(ch, others, "cellan:ser"));
                        out.push_str("</cellan:pieAlternates></c:ext></c:extLst>");
                    }
                }
                out.push_str(&format!("</c:{tag}>"));
            }
            Radar => {
                let style = match ch.radar_style.as_str() {
                    "standard" | "marker" | "filled" => ch.radar_style.as_str(),
                    _ => "marker",
                };
                out.push_str(&format!(
                    "<c:radarChart><c:radarStyle val=\"{style}\"/><c:varyColors val=\"0\"/>"
                ));
                out.push_str(&series_body(ch));
                out.push_str("<c:axId val=\"1\"/><c:axId val=\"2\"/></c:radarChart>");
                out.push_str(&cat_ax_xml(1, 2, "b", &x_ax, false, false));
                out.push_str(&val_ax_xml(2, 1, "l", &y_ax, false));
            }
            Scatter => {
                out.push_str(
                    "<c:scatterChart><c:scatterStyle val=\"lineMarker\"/><c:varyColors val=\"0\"/>",
                );
                out.push_str(&scatter_or_bubble_body(ch, false, &[]));
                out.push_str("<c:axId val=\"1\"/><c:axId val=\"2\"/></c:scatterChart>");
                out.push_str(&val_ax_xml(1, 2, "b", &x_ax, false));
                out.push_str(&val_ax_xml(2, 1, "l", &y_ax, false));
            }
            Bubble => {
                out.push_str("<c:bubbleChart><c:varyColors val=\"0\"/>");
                out.push_str(&scatter_or_bubble_body(ch, true, &[]));
                out.push_str("<c:bubbleScale val=\"100\"/><c:showNegBubbles val=\"0\"/><c:axId val=\"1\"/><c:axId val=\"2\"/></c:bubbleChart>");
                out.push_str(&val_ax_xml(1, 2, "b", &x_ax, false));
                out.push_str(&val_ax_xml(2, 1, "l", &y_ax, false));
            }
            Combo | Unknown => {
                // Never emit an invalid empty <c:plotArea><c:layout/></c:plotArea>.
                emit_minimal_bar_fallback(&mut out);
            }
        }
    }

    out.push_str("</c:plotArea>");
    if ch.legend {
        let pos = match ch.legend_pos.as_str() {
            "t" => "t",
            "b" => "b",
            "l" => "l",
            _ => "r",
        };
        out.push_str(&format!(
            "<c:legend><c:legendPos val=\"{pos}\"/><c:overlay val=\"0\"/></c:legend>"
        ));
    }
    out.push_str(&format!(
        "<c:plotVisOnly val=\"{}\"/><c:dispBlanksAs val=\"{}\"/>",
        if ch.style.plot_vis_only { "1" } else { "0" },
        ch.style.blank_policy.ooxml_val()
    ));
    if let Some(p) = preserved {
        out.push_str(&p.chart_ext_lst);
    }
    out.push_str("</c:chart>");
    out.push_str(&chart_space_sp_pr_xml(ch));
    if let Some(p) = preserved {
        out.push_str(&p.print_settings);
    }
    let cellan_ext = cellan_ext_xml(ch);
    let extra_space_exts = preserved.map_or(&[][..], |p| p.space_extra_exts.as_slice());
    if !extra_space_exts.is_empty() {
        if !cellan_ext.is_empty() {
            let inner = cellan_ext
                .strip_prefix("<c:extLst>")
                .and_then(|s| s.strip_suffix("</c:extLst>"))
                .unwrap_or(&cellan_ext);
            out.push_str("<c:extLst>");
            for ext in extra_space_exts {
                out.push_str(ext);
            }
            out.push_str(inner);
            out.push_str("</c:extLst>");
        } else {
            out.push_str("<c:extLst>");
            for ext in extra_space_exts {
                out.push_str(ext);
            }
            out.push_str("</c:extLst>");
        }
    } else {
        out.push_str(&cellan_ext);
    }
    out.push_str("</c:chartSpace>");
    out
}

/// 标准 OOXML `<c:chartSpace>/<c:spPr>`：将自定义图表区域背景填充与外框轮廓写回标准 DrawingML，
/// 使 Excel / WPS 打开也能直接还原图表底色、无填充、边框色、无轮廓与线宽。
fn chart_space_sp_pr_xml(ch: &Chart) -> String {
    if !ch.style.has_custom_surface() {
        return String::new();
    }
    let mut s = String::from("<c:spPr>");
    if ch.style.transparent_bg {
        s.push_str("<a:noFill/>");
    } else if let Some(bg) = ch.style.bg_color {
        s.push_str(&format!(
            "<a:solidFill><a:srgbClr val=\"{}\"/></a:solidFill>",
            hex_rgb(bg)
        ));
    }
    if ch.style.no_border {
        s.push_str("<a:ln><a:noFill/></a:ln>");
    } else if ch.style.border_color.is_some()
        || (ch.style.border_width_pt.is_finite() && ch.style.border_width_pt > 0.0)
    {
        let w_emu = (ch.style.effective_border_width_pt() as f64 * 12700.0).round() as i64;
        s.push_str(&format!("<a:ln w=\"{w_emu}\">"));
        if let Some(bc) = ch.style.border_color {
            s.push_str(&format!(
                "<a:solidFill><a:srgbClr val=\"{}\"/></a:solidFill>",
                hex_rgb(bc)
            ));
        }
        s.push_str("</a:ln>");
    }
    s.push_str("</c:spPr>");
    s
}

/// 一个图表的绘图锚点片段：
/// - `ChartPlacement::FreeSize` 写出标准 OOXML `oneCellAnchor`（精确左上偏移 + 固定 EMU 宽高）；
/// - `ChartPlacement::CellFit` 写出 `twoCellAnchor`（严格贴合单元格网格线，偏移为 0）。
fn anchor_xml(ch: &Chart, rid: &str, docpr: u32) -> String {
    let (r1, c1, r2, c2) = ch.anchor;
    let r2 = r2.max(r1.saturating_add(1));
    let c2 = c2.max(c1.saturating_add(1));
    let rotation = if ch.rotation == 0 {
        String::new()
    } else {
        format!(" rot=\"{}\"", ch.rotation)
    };
    let cnv_pr = if ch.lock_aspect {
        "<xdr:cNvGraphicFramePr><a:graphicFrameLocks noChangeAspect=\"1\"/></xdr:cNvGraphicFramePr>"
    } else {
        "<xdr:cNvGraphicFramePr/>"
    };
    let frame = format!(
        "<xdr:graphicFrame macro=\"\"><xdr:nvGraphicFramePr><xdr:cNvPr id=\"{docpr}\" name=\"图表 {docpr}\"/>{cnv_pr}</xdr:nvGraphicFramePr>\
         <xdr:xfrm{rotation}><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/></xdr:xfrm>\
         <a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/chart\">\
         <c:chart xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" r:id=\"{rid}\"/></a:graphicData></a:graphic></xdr:graphicFrame>\
         <xdr:clientData/>"
    );
    match ch.placement.normalized() {
        crate::charts::ChartPlacement::FreeSize {
            col_off,
            row_off,
            width_emu,
            height_emu,
        } => format!(
            "<xdr:oneCellAnchor>\
             <xdr:from><xdr:col>{c1}</xdr:col><xdr:colOff>{col_off}</xdr:colOff><xdr:row>{r1}</xdr:row><xdr:rowOff>{row_off}</xdr:rowOff></xdr:from>\
             <xdr:ext cx=\"{width_emu}\" cy=\"{height_emu}\"/>\
             {frame}</xdr:oneCellAnchor>"
        ),
        crate::charts::ChartPlacement::CellFit => format!(
            "<xdr:twoCellAnchor editAs=\"twoCell\">\
             <xdr:from><xdr:col>{c1}</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>{r1}</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>\
             <xdr:to><xdr:col>{c2}</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>{r2}</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>\
             {frame}</xdr:twoCellAnchor>"
        ),
    }
}

fn drawing_xml(ch: &Chart, rid: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <xdr:wsDr xmlns:xdr=\"http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing\" \
         xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
         xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\" \
         xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">{}</xdr:wsDr>",
        anchor_xml(ch, rid, 2)
    )
}

pub(crate) fn rewrite_with_additions_pub<F>(
    path: &Path,
    additions: Vec<(String, Vec<u8>)>,
    targets: &[&str],
    mut edit: F,
) -> Result<()>
where
    F: FnMut(&str, Vec<u8>) -> Vec<u8>,
{
    rewrite_with_additions_checked(path, additions, targets, |name, bytes| Ok(edit(name, bytes)))
}

pub(crate) fn rewrite_with_additions_checked(
    path: &Path,
    additions: Vec<(String, Vec<u8>)>,
    targets: &[&str],
    mut edit: impl FnMut(&str, Vec<u8>) -> Result<Vec<u8>>,
) -> Result<()> {
    if crate::patch::stage_active_for(path) {
        let existing: std::collections::HashSet<String> =
            crate::patch::stage_entries(path).into_iter().collect();
        let mut pending: Vec<_> = additions
            .into_iter()
            .filter(|(name, _)| !existing.contains(name))
            .collect();
        let mut seen = std::collections::HashSet::new();
        for &name in targets {
            if !seen.insert(name) {
                continue;
            }
            let Some(original) = crate::patch::stage_read_part(path, name) else {
                continue;
            };
            let updated = edit(name, original.clone())?;
            if updated != original {
                pending.push((name.to_owned(), updated));
            }
        }
        return crate::patch::append_entries(path, &pending);
    }
    let mut zip = zip::ZipArchive::new(std::io::BufReader::with_capacity(
        64 * 1024,
        std::fs::File::open(path)?,
    ))?;
    let mut pending: Vec<_> = additions
        .into_iter()
        .filter(|(name, _)| zip.index_for_name(name).is_none())
        .collect();
    let mut seen = std::collections::HashSet::new();
    for &name in targets {
        if !seen.insert(name) {
            continue;
        }
        let Some(index) = zip.index_for_name(name) else {
            continue;
        };
        let mut original = Vec::new();
        zip.by_index(index)?.read_to_end(&mut original)?;
        let updated = edit(name, original.clone())?;
        if updated != original {
            pending.push((name.to_owned(), updated));
        }
    }
    drop(zip);
    crate::patch::append_entries(path, &pending)
}

fn next_index_from_names<'a>(names: impl IntoIterator<Item = &'a str>, prefix: &str) -> u32 {
    let mut max_n = 0u32;
    for name in names {
        if let Some(rest) = name.strip_prefix(prefix) {
            if let Some(num) = rest.strip_suffix(".xml") {
                if let Ok(v) = num.parse::<u32>() {
                    max_n = max_n.max(v);
                }
            }
        }
    }
    max_n + 1
}

fn read_part_utf8(path: &Path, part: &str) -> Result<String> {
    let bytes = crate::patch::stage_read_part(path, part)
        .with_context(|| format!("缺少部件 {part}"))?;
    String::from_utf8(bytes).with_context(|| format!("部件 {part} 不是有效 UTF-8"))
}

/// 把图表写进文件（新增 chart/drawing 部件，并挂到工作表上）
pub fn insert_chart(path: &Path, sheet_name: &str, ch: &Chart) -> Result<()> {
    insert_chart_returning(path, sheet_name, ch, crate::model::DateSystem::D1900).map(|_| ())
}


fn max_cnvpr_id_in_drawing(dxml: &str) -> u32 {
    if let Ok(doc) = roxmltree::Document::parse(dxml) {
        return doc
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == "cNvPr")
            .filter_map(|n| n.unqualified_attr("id")?.parse::<u32>().ok())
            .max()
            .unwrap_or(1);
    }
    let mut reader = quick_xml::Reader::from_str(dxml);
    let mut max_id = 1u32;
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(e)) | Ok(quick_xml::events::Event::Empty(e))
                if e.local_name().as_ref() == "cNvPr" =>
            {
                for a in e.attributes().flatten() {
                    if a.key.as_ref() == "id"
                        && let Ok(v) = crate::model::xml_unescape(&a.value.to_string()).parse::<u32>()
                    {
                        max_id = max_id.max(v);
                    }
                }
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    max_id
}


fn append_anchor_to_wsdr(dxml: &str, anchor: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(dxml).ok()?;
    let root = doc.root_element();
    let xdr = root.tag_name().namespace()?;
    let main = xml_scope::drawing_main(xdr)?;
    if root.tag_name().name() != "wsDr" {
        return None;
    }
    // 此处的 anchor 完全由 anchor_xml 生成。a 可能被根节点用作 XDR 的别名，
    // 所以将冲突声明限制在新锚点内，不能影响旧图或把 a:graphic 写入 XDR。
    let p = node_prefix(dxml, root);
    let mut payload = if p == "a:" {
        anchor.replacen("CellAnchor", &format!(r#"CellAnchor xmlns:xdr="{xdr}""#), 1)
    } else {
        anchor.replace("xdr:", p)
    };
    if root.lookup_namespace_uri(Some("a")) != Some(main) {
        payload = payload.replacen("CellAnchor", &format!(r#"CellAnchor xmlns:a="{main}""#), 1);
    }
    let range = root.range();
    let raw = &dxml[range.clone()];
    let mut out = dxml.to_owned();
    if raw.ends_with("/>") {
        out.replace_range(range.end - 2..range.end, &format!(">{payload}</{p}wsDr>"));
    } else {
        out.insert_str(range.start + raw.rfind("</")?, &payload);
    }
    Some(out)
}

fn content_types_has_override(xml: &str, part_name: &str) -> bool {
    if let Ok(doc) = roxmltree::Document::parse(xml) {
        return doc
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == "Override")
            .filter_map(|n| n.unqualified_attr("PartName"))
            .any(|pn| pn.eq_ignore_ascii_case(part_name));
    }
    xml.contains(&format!("PartName=\"{part_name}\""))
        || xml.contains(&format!("PartName='{part_name}'"))
}

fn append_content_type_override(xml: &str, part_name: &str, content_type: &str) -> String {
    if content_types_has_override(xml, part_name) {
        return xml.to_owned();
    }
    let tag = format!("<Override PartName=\"{part_name}\" ContentType=\"{content_type}\"/>");
    if let Ok(doc) = roxmltree::Document::parse(xml) {
        let root = doc.root_element();
        if root.tag_name().name() == "Types" {
            let range = root.range();
            let raw = &xml[range.clone()];
            if let Some(close_pos) = raw.rfind("</") {
                let insert_at = range.start + close_pos;
                let mut out = String::with_capacity(xml.len() + tag.len());
                out.push_str(&xml[..insert_at]);
                out.push_str(&tag);
                out.push_str(&xml[insert_at..]);
                return out;
            }
            if raw.ends_with("/>") {
                let pfx = node_prefix(xml, root);
                let cut = range.end - 2;
                let mut out = String::with_capacity(xml.len() + tag.len() + 16);
                out.push_str(&xml[..cut]);
                out.push('>');
                out.push_str(&tag);
                out.push_str(&format!("</{pfx}Types>"));
                out.push_str(&xml[range.end..]);
                return out;
            }
        }
    }
    xml.replace("</Types>", &format!("{tag}</Types>"))
}


/// 阶段感知版 `insert_chart`：直接返回新写入的 `(chart_part, drawing_part)`，
/// 让批量保存无需为每张新图重开 ZIP 调用 `charts::load_charts`。
pub(crate) fn insert_chart_returning(
    path: &Path,
    sheet_name: &str,
    ch: &Chart,
    date_system: crate::model::DateSystem,
) -> Result<(String, String)> {
    anyhow::ensure!(
        !matches!(ch.kind, ChartKind::Unknown),
        "未知/不支持的图表类型不能作为新图表写入"
    );
    use crate::package_rels as rels;
    let targets = crate::patch::sheet_targets(path)?;
    let Some(sheet_path) = targets.get(sheet_name).cloned() else {
        return Err(anyhow::anyhow!("找不到工作表 {sheet_name}"));
    };
    let sheet_rels_part = rels::part_for(&sheet_path);

    let entries = crate::patch::stage_entries(path);
    let chart_no = next_index_from_names(entries.iter().map(String::as_str), "xl/charts/chart");
    let drawing_no =
        next_index_from_names(entries.iter().map(String::as_str), "xl/drawings/drawing");
    let sheet_rels_xml = rels::read(path, &sheet_rels_part)?.filter(|xml| !xml.is_empty());
    let has_sheet_rels = sheet_rels_xml.is_some();
    let drawing_rid = rels::next_id_in(sheet_rels_xml.as_deref().unwrap_or_default());

    let chart_part = format!("xl/charts/chart{chart_no}.xml");
    let drawing_part = format!("xl/drawings/drawing{drawing_no}.xml");
    let drawing_rels_part = format!("xl/drawings/_rels/drawing{drawing_no}.xml.rels");

    let existing_drawing = if let Some(xml) = sheet_rels_xml.as_deref() {
        let rel_targets: std::collections::HashMap<_, _> = rels::parse(xml)?
            .into_iter()
            .filter(|rel| rel.is("drawing"))
            .filter_map(|rel| Some((rel.id.clone(), rel.part(&sheet_rels_part)?)))
            .collect();
        if rel_targets.is_empty() {
            None
        } else {
            let find_drawing_in_reader = |mut reader: quick_xml::NsReader<&mut dyn std::io::BufRead>| -> Result<Option<String>> {
                let mut buf = Vec::new();
                let mut skip = Vec::new();
                let mut root = false;
                loop {
                    buf.clear();
                    match reader.read_event_into(&mut buf)? {
                        quick_xml::events::Event::Start(e)
                            if !root
                                && matches!(
                                    e.local_name().as_ref(),
                                    "worksheet" | "chartsheet"
                                ) =>
                        {
                            let (ns, _) = reader.resolver().resolve_element(e.name());
                            anyhow::ensure!(
                                !matches!(ns, quick_xml::name::ResolveResult::Bound(n) if n.0 == "http://purl.oclc.org/ooxml/spreadsheetml/main"),
                                "暂不支持改写 Strict 工作表中的绘图部件"
                            );
                            root = true;
                        }
                        quick_xml::events::Event::Empty(e)
                        | quick_xml::events::Event::Start(e)
                            if root && e.local_name().as_ref() == "drawing" =>
                        {
                            let id = e
                                .attributes()
                                .flatten()
                                .find(|a| a.key.local_name().as_ref() == "id")
                                .map(|a| a.value.into_owned())
                                .ok_or_else(|| anyhow::anyhow!("绘图缺少关系标识"))?;
                            let target = rel_targets
                                .get(id.as_str())
                                .ok_or_else(|| anyhow::anyhow!("找不到工作表绘图关系"))?;
                            return Ok(Some(target.clone()));
                        }
                        quick_xml::events::Event::Start(e) if root => {
                            skip.clear();
                            reader.read_to_end_into(e.name(), &mut skip)?;
                        }
                        quick_xml::events::Event::Eof => return Ok(None),
                        _ => {}
                    }
                }
            };
            if let Some(Some(staged_sheet)) = crate::patch::staged_at(path, &sheet_path) {
                let mut cur = std::io::Cursor::new(staged_sheet);
                find_drawing_in_reader(quick_xml::NsReader::from_reader(&mut cur))?
            } else {
                let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
                let mut br = std::io::BufReader::new(zip.by_name(&sheet_path)?);
                find_drawing_in_reader(quick_xml::NsReader::from_reader(&mut br))?
            }
        }
    } else {
        None
    };

    if let Some(dpart) = existing_drawing {
        let dxml = read_part_utf8(path, &dpart)?;
        let drels_part = rels::part_for(&dpart);
        let old_rels = rels::read(path, &drels_part)?;
        let has_rels = old_rels.is_some();
        let drels = old_rels.unwrap_or_else(|| rels::document(&[]));
        let rid = rels::next_id_in(&drels);
        let docpr = max_cnvpr_id_in_drawing(&dxml) + 1;
        let anchor = anchor_xml(ch, &rid, docpr);
        let Some(new_drawing) = append_anchor_to_wsdr(&dxml, &anchor) else {
            anyhow::bail!("drawing 结构不认识，无法追加图表锚点");
        };
        let chart_rel_target = crate::fixups::relative_to(&drels_part, &chart_part);
        let new_rels = rels::append(&drels, &[rels::Rel::office(rid, "chart", chart_rel_target)])?;
        let chart_part_override = format!("/{chart_part}");
        let mut additions = vec![(
            chart_part.clone(),
            chart_xml(ch, date_system).into_bytes(),
        )];
        let dpart_c = dpart.clone();
        let drels_c = drels_part.clone();
        let new_drawing_c = new_drawing.into_bytes();
        let new_rels_c = new_rels.into_bytes();
        if !has_rels {
            additions.push((drels_part.clone(), new_rels_c.clone()));
        }
        rewrite_with_additions_pub(
            path,
            additions,
            &[&dpart, &drels_part, "[Content_Types].xml"],
            move |name, buf| {
                if name == dpart_c {
                    return new_drawing_c.clone();
                }
                if name == drels_c {
                    return new_rels_c.clone();
                }
                if name == "[Content_Types].xml" {
                    if let Ok(xml) = String::from_utf8(buf.clone()) {
                        return append_content_type_override(
                            &xml,
                            &chart_part_override,
                            "application/vnd.openxmlformats-officedocument.drawingml.chart+xml",
                        )
                        .into_bytes();
                    }
                    return buf;
                }
                buf
            },
        )?;
        return Ok((chart_part, dpart));
    }

    let chart_body = chart_xml(ch, date_system);
    let drawing_body = drawing_xml(ch, "rId1");
    let chart_link = rels::Rel::office("rId1", "chart", crate::fixups::relative_to(&drawing_rels_part, &chart_part));
    let drawing_rels = rels::document(&[chart_link]);

    let mut additions = vec![
        (chart_part.clone(), chart_body.into_bytes()),
        (drawing_part.clone(), drawing_body.into_bytes()),
        (drawing_rels_part, drawing_rels.into_bytes()),
    ];
    let drawing_link =
        rels::Rel::office(drawing_rid.as_str(), "drawing", crate::fixups::relative_to(&sheet_rels_part, &drawing_part));
    if !has_sheet_rels {
        additions.push((sheet_rels_part.clone(), rels::document(std::slice::from_ref(&drawing_link)).into_bytes()));
    }

    let sheet_path2 = sheet_path.clone();
    let sheet_rels2 = sheet_rels_part.clone();
    let chart_part_override = format!("/{chart_part}");
    let drawing_part_override = format!("/{drawing_part}");
    rewrite_with_additions_checked(
        path,
        additions,
        &[&sheet_path, &sheet_rels_part, "[Content_Types].xml"],
        move |name, buf| {
            if name == sheet_rels2 {
                let xml = crate::xlsx::patch_xml_text(&buf, name)?;
                return Ok(rels::append(&xml, std::slice::from_ref(&drawing_link))?.into_bytes());
            }
            if name == sheet_path2 {
                let xml = crate::xlsx::patch_xml_text(&buf, name)?;
                return Ok(
                    crate::textbox::insert_drawing_tag(&xml, &drawing_rid)?
                        .into_bytes(),
                );
            }
            if name == "[Content_Types].xml" {
                if let Ok(xml) = String::from_utf8(buf.clone()) {
                    let x = append_content_type_override(
                        &xml,
                        &chart_part_override,
                        "application/vnd.openxmlformats-officedocument.drawingml.chart+xml",
                    );
                    let x = append_content_type_override(
                        &x,
                        &drawing_part_override,
                        "application/vnd.openxmlformats-officedocument.drawing+xml",
                    );
                    return Ok(x.into_bytes());
                }
                return Ok(buf);
            }
            Ok(buf)
        },
    )?;
    Ok((chart_part, drawing_part))
}

/// Split a single or parenthesized union formula `(Sheet1!A1:A2,'S 2'!B4:B5)` into
/// `(sheet_name_opt, rect)` areas. Returns `None` if malformed, empty, or contains `#REF!`.
fn split_formula_areas(formula: &str) -> Option<Vec<(Option<String>, (u32, u32, u32, u32))>> {
    let text = formula.trim();
    if text.is_empty() {
        return None;
    }
    let inner = text
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(text);
    let mut quoted = false;
    let mut start = 0usize;
    let mut areas = Vec::new();
    for (i, b) in inner.bytes().chain(std::iter::once(b',')).enumerate() {
        if b == b'\'' {
            quoted = !quoted;
        }
        if b == b',' && !quoted {
            let area = inner[start..i].trim();
            if area.is_empty() || area.contains("#REF!") {
                return None;
            }
            let (sn, rect) = crate::charts::parse_ref_rect(area)?;
            if let Some(ref s) = sn
                && (s.is_empty() || s.contains('[') || s.contains(']'))
            {
                return None;
            }
            areas.push((sn, rect));
            start = i + 1;
        }
    }
    (!quoted && start == inner.len() + 1 && !areas.is_empty()).then_some(areas)
}

fn resolve_live_areas<'a>(
    wb: &'a crate::model::Workbook,
    own_sheet: &str,
    formula: &str,
) -> Option<Vec<(&'a crate::model::Sheet, (u32, u32, u32, u32))>> {
    let raw_areas = split_formula_areas(formula)?;
    let mut total_cells = 0u64;
    let mut out = Vec::with_capacity(raw_areas.len());
    for (sn, rect) in raw_areas {
        let target_name = sn.as_deref().unwrap_or(own_sheet);
        let sheet = wb
            .sheets
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(target_name))?;
        let count = (rect.2 - rect.0 + 1) as u64 * (rect.3 - rect.1 + 1) as u64;
        total_cells = total_cells.checked_add(count)?;
        if total_cells > crate::charts::MAX_SERIES_POINTS as u64 {
            return None;
        }
        out.push((sheet, rect));
    }
    Some(out)
}

/// 按系列引用重新读取缓存值（支持跨表、多区域并集 `(A1:A2,A4:A5)`、大小写不敏感表名、
/// `plot_vis_only`、空分类槽位对齐、气泡 `size_ref`、散点 X/Y 成对校验与单系列 `#REF!` 隔离）。
pub fn refresh_series_from_refs(
    wb: &crate::model::Workbook,
    sheet_name: &str,
    ch: &mut Chart,
) -> Result<()> {
    let vis_only = false; // Apply the common source mask to all dimensions below.
    // Refresh dynamic chart/axis titles first (even for PivotCharts).
    let read_title_ref = |r: &str| -> Option<String> {
        let areas = resolve_live_areas(wb, sheet_name, r)?;
        let mut parts = Vec::new();
        for (sh, (r1, c1, r2, c2)) in areas {
            for rr in r1..=r2 {
                for cc in c1..=c2 {
                    let s = crate::style::format_cell_display(sh, &wb.styles, wb.date_system, rr, cc);
                    if !s.trim().is_empty() {
                        parts.push(s);
                    }
                }
            }
        }
        Some(parts.join(" "))
    };
    let broken = |r: &str| crate::charts::chart_ref_is_broken(r, &wb.sheets);
    let refresh_title = |r: &str, title: &mut String| {
        if r.is_empty() {
            return;
        }
        match read_title_ref(r) {
            Some(text) => *title = text,
            None if broken(r) => title.clear(),
            None => {}
        }
    };
    refresh_title(&ch.title_ref, &mut ch.title);
    for ax in [&mut ch.x_axis, &mut ch.y_axis, &mut ch.y2_axis] {
        refresh_title(&ax.title_ref, &mut ax.title);
    }
    if !ch.x_axis.title_ref.is_empty() {
        ch.axis_x = ch.x_axis.title.clone();
    }
    if !ch.y_axis.title_ref.is_empty() {
        ch.axis_y = ch.y_axis.title.clone();
    }

    // 透视图在已有缓存数据时保留透视表权威数据（含稀疏 NaN 槽位、多级/日期格式化分类），
    // 避免保存时重读工作表原始矩形导致稀疏列左移或分类退化。
    if !ch.pivot_source.is_empty()
        && ch
            .series
            .iter()
            .any(|s| !s.vals.is_empty() || !s.cats.is_empty())
    {
        return Ok(());
    }
    let num = |v: &crate::model::Value| -> Option<f64> {
        match v {
            crate::model::Value::Number(n) => Some(*n),
            other => other.display().trim().parse::<f64>().ok(),
        }
    };
    fn expand_areas<'a>(
        areas: Vec<(&'a crate::model::Sheet, (u32, u32, u32, u32))>,
        vis_only: bool,
    ) -> Vec<(&'a crate::model::Sheet, u32, u32)> {
        let mut pts = Vec::new();
        for (sh, rect) in areas {
            for r in rect.0..=rect.2 {
                if vis_only && crate::charts::row_is_hidden(sh, r) {
                    continue;
                }
                for c in rect.1..=rect.3 {
                    if vis_only && sh.hidden_cols.contains(&c) {
                        continue;
                    }
                    pts.push((sh, r, c));
                }
            }
        }
        pts
    }
    let mut first_err: Option<anyhow::Error> = None;
    let mut record_err = |err: anyhow::Error| {
        if first_err.is_none() {
            first_err = Some(err);
        }
    };
    for (i, se) in ch.series.iter_mut().enumerate() {
        if !se.name_ref.trim().is_empty() {
            if let Some(txt) = read_title_ref(&se.name_ref) {
                if !txt.is_empty() {
                    se.name = txt;
                }
            } else if broken(&se.name_ref) {
                se.name.clear();
            }
        }
        // Each source owns its own positions. A blank leaves a hole, not
        // permission to shift the next point or drop another source's cache.
        let numbers = |f: &str| -> Option<Vec<f64>> {
            let cells = expand_areas(resolve_live_areas(wb, sheet_name, f)?, vis_only);
            Some(
                cells
                    .into_iter()
                    .map(|(sh, r, c)| {
                        sh.get(r, c)
                            .and_then(|cell| num(&cell.value))
                            .unwrap_or(f64::NAN)
                    })
                    .collect(),
            )
        };
        if !se.val_ref.trim().is_empty() {
            if let Some(values) = numbers(&se.val_ref) {
                se.vals = values;
                if !se.vals.iter().any(|v| v.is_finite()) {
                    record_err(anyhow::anyhow!(
                        "系列{} 的数值区域取不到任何数字：{}",
                        i + 1,
                        se.val_ref
                    ));
                }
            } else {
                if broken(&se.val_ref) {
                    se.vals.clear();
                }
                record_err(anyhow::anyhow!(
                    "系列{} 数值引用无效：{}",
                    i + 1,
                    se.val_ref
                ));
            }
        }
        let skind = se.kind.unwrap_or(ch.kind);
        if !se.cat_ref.trim().is_empty() {
            if let Some(mut areas) = resolve_live_areas(wb, sheet_name, &se.cat_ref) {
                let scatter = matches!(skind, ChartKind::Scatter | ChartKind::Bubble);
                if !scatter
                    && let [(_, (r1, c1, r2, c2))] = areas.as_mut_slice()
                    && *r1 < *r2
                    && *c1 < *c2
                {
                    // Only the leaf labels fit Series::cats. Edit other
                    // levels in the original multiLvlStrCache below.
                    if crate::charts::ref_is_horizontal(&se.val_ref) {
                        *r1 = *r2;
                    } else {
                        *c1 = *c2;
                    }
                }
                se.cats.clear();
                if scatter {
                    se.xv.clear();
                }
                for (sh, r, c) in expand_areas(areas, vis_only) {
                    se.cats.push(crate::style::format_cell_display(
                        sh,
                        &wb.styles,
                        wb.date_system,
                        r,
                        c,
                    ));
                    if scatter {
                        se.xv.push(
                            sh.get(r, c)
                                .and_then(|cell| num(&cell.value))
                                .unwrap_or(f64::NAN),
                        );
                    }
                }
            } else {
                if broken(&se.cat_ref) {
                    se.cats.clear();
                    se.xv.clear();
                }
                record_err(anyhow::anyhow!(
                    "系列{} 分类引用无效：{}",
                    i + 1,
                    se.cat_ref
                ));
            }
        }
        // An XY edit still needs a usable pair. Do not compact the point
        // indices: X or bubble size may be literal data owned by this chart.
        if matches!(skind, ChartKind::Scatter | ChartKind::Bubble)
            && !se.cat_ref.trim().is_empty()
            && !se
                .xv
                .iter()
                .zip(&se.vals)
                .any(|(x, y)| x.is_finite() && y.is_finite())
        {
            record_err(anyhow::anyhow!("系列{} 的横纵坐标取不到任何数字对", i + 1));
        }
        if skind == ChartKind::Bubble && !se.size_ref.trim().is_empty() {
            if let Some(values) = numbers(&se.size_ref) {
                se.sizes = values;
            } else {
                if broken(&se.size_ref) {
                    se.sizes.clear();
                }
                record_err(anyhow::anyhow!(
                    "系列{} 气泡大小引用无效：{}",
                    i + 1,
                    se.size_ref
                ));
            }
        }
        crate::charts::align_source_cache(se, &wb.sheets, sheet_name, ch.style.plot_vis_only);
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

/// Update exact formula nodes once per batch, stripping stale caches on patched refs.
pub fn replace_refs(path: &Path, chart_part: &str, pairs: &[(String, String)]) -> Result<()> {
    if pairs.is_empty() { return Ok(()); }
    let xml = read_part_utf8(path, chart_part)?;
    let target = |_: usize, _: &str, _: usize, old: &str| {
        pairs.iter().find(|(from, _)| {
            if from == old { return true; }
            // Some spreadsheet writers omit the optional quotes around a sheet name.
            let Some((quoted, cell)) = from.strip_prefix('\'').and_then(|f| f.rsplit_once("'!")) else {
                return false;
            };
            old.rsplit_once('!').is_some_and(|(sheet, address)| {
                cell == address && quoted.replace("''", "'") == sheet
            })
        }).map(|(_, to)| std::borrow::Cow::Borrowed(to.as_str()))
    };
    if let Some(updated) = series_refs_xml_inner(&xml, target, None, true, false, &[], false)? {
        crate::patch::append_entry(path, chart_part, updated.as_bytes())?;
    }
    Ok(())
}

/// Check whether `chart` references any sheet in `edited_sheets` (treating unqualified refs as `own_sheet`).
/// Supports single ranges, multi-area union refs `(A1:A2,A4:A5)`, custom error bars, and `c15:datalabelsRange`.
pub(crate) fn chart_references_any_sheet(
    ch: &Chart,
    own_sheet: &str,
    edited_sheets: &[&str],
) -> bool {
    if edited_sheets.is_empty() {
        return false;
    }
    let ref_hits = |r: &str| -> bool {
        let Some(areas) = split_formula_areas(r) else {
            return false;
        };
        areas.iter().any(|(sn, _)| {
            let target_sheet = sn.as_deref().unwrap_or(own_sheet);
            edited_sheets
                .iter()
                .any(|&ed| ed.eq_ignore_ascii_case(target_sheet))
        })
    };
    ref_hits(&ch.source_range)
        || ref_hits(&ch.title_ref)
        || ref_hits(&ch.x_axis.title_ref)
        || ref_hits(&ch.y_axis.title_ref)
        || ref_hits(&ch.y2_axis.title_ref)
        || ch.extra_refs.iter().any(|r| ref_hits(r))
        || ch.series.iter().any(|s| {
            ref_hits(&s.name_ref)
                || ref_hits(&s.cat_ref)
                || ref_hits(&s.val_ref)
                || ref_hits(&s.size_ref)
                || s.raw_custom_err_bars.iter().any(|raw| {
                    crate::charts::extract_xml_fragment_formulas(raw, "numRef")
                        .iter()
                        .any(|f| ref_hits(f))
                })
                || (!s.raw_ser_ext.is_empty()
                    && s.raw_ser_ext.contains("datalabelsRange")
                    && crate::charts::extract_xml_fragment_formulas(&s.raw_ser_ext, "datalabelsRange")
                        .iter()
                        .any(|f| ref_hits(f)))
        })
}

/// Patch `<cellan:meta sourceRange="..."/>` in-place when `source_range` changed on an existing chart.
fn sync_cellan_source_range_xml(xml: &str, source_range: &str) -> Result<Option<String>> {
    if !xml.contains("cellan:meta") && !xml.contains("sourceRange=") {
        return Ok(None);
    }
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return Ok(None);
    };
    let Some(meta_node) = doc.descendants().find(|n| {
        n.is_element()
            && n.tag_name().name() == "meta"
            && n.tag_name().namespace() == Some("urn:cellan:chart:v1")
    }) else {
        return Ok(None);
    };
    let current = meta_node.attribute("sourceRange").unwrap_or("");
    if current == source_range {
        return Ok(None);
    }
    let meta_range = meta_node.range();
    let raw = &xml[meta_range.clone()];
    let Some(open_end) = raw.find('>') else {
        return Ok(None);
    };
    let open_tag = &raw[..=open_end];
    if let Some(attr) = meta_node.attribute_node("sourceRange") {
        let full_attr = attr.range();
        let mut out = xml.to_owned();
        if source_range.is_empty() {
            let remove_start = if full_attr.start > 0
                && xml.as_bytes()[full_attr.start - 1].is_ascii_whitespace()
            {
                full_attr.start - 1
            } else {
                full_attr.start
            };
            out.replace_range(remove_start..full_attr.end, "");
        } else {
            out.replace_range(full_attr, &format!("sourceRange=\"{}\"", crate::xml_text::attr(source_range)));
        }
        return Ok(Some(out));
    }
    if source_range.is_empty() {
        return Ok(None);
    }
    let insert_at = if open_tag.ends_with("/>") {
        meta_range.start + open_end - 1
    } else {
        meta_range.start + open_end
    };
    let mut out = xml.to_owned();
    out.insert_str(insert_at, &format!(" sourceRange=\"{}\"", crate::xml_text::attr(source_range)));
    Ok(Some(out))
}

/// Single-pass in-place patch for an existing chart part (`!ch.content_dirty` or ChartEx/Unknown):
/// - Updates series / title / axis-title / ChartEx / custom errBars / c15:datalabelsRange formulas when `update_refs` is true;
/// - Refreshes (from live `wb`) or cleanly strips stale `<c:numCache>` / `<c:strCache>` /
///   `<cx:lvl>` / `<cx:v>` / `<c15:dlblRangeCache>` when refs change OR when linked sheet cells were edited/sorted;
/// - Updates `<cellan:meta sourceRange="..."/>` when `source_range` changed;
/// - Updates or removes `<c:pivotSource>` in place when `sync_pivot_source` is true.
#[allow(clippy::too_many_arguments)]
pub(crate) fn patch_existing_chart_in_place(
    path: &Path,
    wb: &crate::model::Workbook,
    sheet_name: &str,
    chart: &Chart,
    update_refs: bool,
    sync_pivot_source: bool,
    refresh_linked_caches: bool,
    edited_sheets: &[&str],
) -> Result<()> {
    let xml = read_part_utf8(path, &chart.part)?;
    let mut cur = xml;
    let mut changed = false;
    let unknown_chartex = chart.is_chartex && matches!(chart.kind, ChartKind::Unknown);
    if update_refs || refresh_linked_caches {
        let updated = if update_refs {
            let target = chart_field_target(chart);
            series_refs_xml_inner(
                &cur,
                target,
                Some((wb, sheet_name)),
                true,
                refresh_linked_caches,
                edited_sheets,
                unknown_chartex,
            )?
        } else {
            series_refs_xml_inner(
                &cur,
                |_, _, _, _| None,
                Some((wb, sheet_name)),
                false,
                true,
                edited_sheets,
                unknown_chartex,
            )?
        };
        if let Some(next) = updated {
            cur = next;
            changed = true;
        }
    }
    if (update_refs || sync_pivot_source)
        && let Some(next) = sync_cellan_source_range_xml(&cur, &chart.source_range)?
    {
        cur = next;
        changed = true;
    }
    if sync_pivot_source
        && let Some(next) = sync_pivot_source_xml(&cur, &chart.pivot_source)?
    {
        cur = next;
        changed = true;
    }
    if changed {
        crate::patch::append_entry(path, &chart.part, cur.as_bytes())?;
    }
    Ok(())
}

fn ref_fix_matches(from: &str, cur: &str) -> bool {
    if from == cur {
        return true;
    }
    fn norm(s: &str) -> Option<(String, &str)> {
        let (sh, addr) = s.rsplit_once('!')?;
        let unq = sh
            .strip_prefix('\'')
            .and_then(|x| x.strip_suffix('\''))
            .map(|x| x.replace("''", "'"))
            .unwrap_or_else(|| sh.to_owned());
        Some((unq, addr))
    }
    match (norm(from), norm(cur)) {
        (Some((s1, a1)), Some((s2, a2))) => s1.eq_ignore_ascii_case(&s2) && a1 == a2,
        _ => false,
    }
}

fn find_ref_fix<'a>(ref_fixes: &'a [(String, String)], old: &str) -> Option<&'a str> {
    let mut cur: Option<&'a str> = None;
    for (from, to) in ref_fixes {
        let target = cur.unwrap_or(old);
        if ref_fix_matches(from, target) {
            cur = Some(to.as_str());
        }
    }
    cur
}

/// New formula for one reference on disk. `nth` counts the custom error-bar or label ranges
/// inside a series: those are looked up by position, because mapping the old text through
/// `ref_fixes` chains neighbours (D -> E, E -> F) that moved in the same edit.
fn chart_field_target<'a>(
    chart: &'a Chart,
) -> impl Fn(usize, &str, usize, &str) -> Option<std::borrow::Cow<'a, str>> + 'a {
    use std::borrow::Cow;
    let fragments: Vec<[Vec<String>; 2]> = chart
        .series
        .iter()
        .map(|s| {
            [
                s.raw_custom_err_bars
                    .iter()
                    .flat_map(|raw| crate::charts::extract_xml_fragment_formulas(raw, "numRef"))
                    .collect(),
                crate::charts::extract_xml_fragment_formulas(&s.raw_ser_ext, "datalabelsRange"),
            ]
        })
        .collect();
    let slot = |text: &'a str| (!text.is_empty()).then_some(Cow::Borrowed(text));
    move |index: usize, field: &str, nth: usize, old: &str| {
        let fixed = || find_ref_fix(&chart.ref_fixes, old).map(Cow::Borrowed);
        match field {
            "chartTitle" => slot(&chart.title_ref),
            "xAxisTitle" => slot(&chart.x_axis.title_ref),
            "yAxisTitle" => slot(&chart.y_axis.title_ref),
            "y2AxisTitle" => slot(&chart.y2_axis.title_ref),
            "axisFallback" => fixed(),
            "errBarRef" | "datalabelsRange" => fragments
                .get(index)
                .and_then(|lists| lists[usize::from(field == "datalabelsRange")].get(nth))
                .map(|new| Cow::Owned(new.clone()))
                .or_else(fixed),
            "extra" => chart.extra_refs.get(index).and_then(|r| slot(r)).or_else(fixed),
            _ => {
                let series = chart.series.get(index)?;
                match field {
                    "tx" => slot(&series.name_ref),
                    "cat" | "xVal" | "strDim" => slot(&series.cat_ref),
                    "val" | "yVal" | "numDim" => slot(&series.val_ref),
                    "bubbleSize" => slot(&series.size_ref),
                    _ => None,
                }
            }
        }
    }
}

/// Patch or remove `<c:pivotSource>` directly under `<c:chartSpace>` without rewriting the rest
/// of a native PivotChart XML part.
pub(crate) fn sync_pivot_source_xml(xml: &str, pivot_source: &str) -> Result<Option<String>> {
    if pivot_source.is_empty() && !xml.contains("pivotSource") {
        return Ok(None);
    }
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    if root.tag_name().name() != "chartSpace" {
        return Ok(None);
    }
    let ns = root.tag_name().namespace();
    let tag = |n: roxmltree::Node, name: &str| {
        n.is_element() && n.tag_name().name() == name && n.tag_name().namespace() == ns
    };
    let ps_node = root.children().find(|n| tag(*n, "pivotSource"));
    if pivot_source.is_empty() {
        let Some(ps) = ps_node else {
            return Ok(None);
        };
        let mut out = xml.to_owned();
        out.replace_range(ps.range(), "");
        return Ok(Some(out));
    }
    let normalized = normalize_pivot_source(pivot_source);
    if let Some(ps) = ps_node {
        if let Some(name_node) = ps.children().find(|n| tag(*n, "name")) {
            let old: String = name_node
                .children()
                .filter(|c| c.is_text())
                .filter_map(|c| c.text())
                .collect();
            if old.trim() == normalized.as_ref() {
                return Ok(None);
            }
            let mut edits = Vec::new();
            collect_text_token_edits(xml, name_node, normalized.as_ref(), &mut edits)?;
            if edits.is_empty() {
                // Empty `<c:name></c:name>` or `<c:name/>`
                let pfx = node_prefix(xml, name_node);
                let mut out = xml.to_owned();
                out.replace_range(
                    name_node.range(),
                    &format!("<{pfx}name>{}</{pfx}name>", crate::xml_text::text(&normalized)),
                );
                return Ok(Some(out));
            }
            return Ok(Some(apply_byte_edits(xml, edits)));
        }
        return Ok(None);
    }
    // ECMA-376 CT_ChartSpace: `<c:pivotSource>` precedes `<c:protection>` (if present), else `<c:chart>`.
    let Some(anchor_node) = root
        .children()
        .find(|n| tag(*n, "protection"))
        .or_else(|| root.children().find(|n| tag(*n, "chart")))
    else {
        return Ok(None);
    };
    let pfx = node_prefix(xml, root);
    let insert = format!(
        "<{pfx}pivotSource><{pfx}name>{}</{pfx}name><{pfx}fmtId val=\"0\"/></{pfx}pivotSource>",
        crate::xml_text::text(&normalized)
    );
    let mut out = String::with_capacity(xml.len() + insert.len());
    out.push_str(&xml[..anchor_node.range().start]);
    out.push_str(&insert);
    out.push_str(&xml[anchor_node.range().start..]);
    Ok(Some(out))
}

fn node_prefix<'a>(xml: &'a str, node: roxmltree::Node) -> &'a str {
    crate::xml_scope::tag_prefix(&xml[node.range()])
}

use crate::xml_scope::collect_text_token_edits;

fn apply_byte_edits(xml: &str, mut edits: Vec<(std::ops::Range<usize>, String)>) -> String {
    edits.sort_unstable_by_key(|(r, _)| r.start);
    let mut out = String::with_capacity(xml.len());
    let mut pos = 0;
    for (range, replacement) in edits {
        if range.start < pos {
            continue;
        }
        out.push_str(&xml[pos..range.start]);
        out.push_str(&replacement);
        pos = range.end;
    }
    out.push_str(&xml[pos..]);
    out
}

fn aligned_cache<T>((total, points): (usize, Vec<(usize, T)>), omitted: &[usize]) -> (usize, Vec<(usize, T)>) {
    if omitted.is_empty() { return (total, points); }
    let kept = points.into_iter().filter_map(|(idx, v)| {
        omitted.binary_search(&idx).err().map(|before| (idx - before, v))
    }).collect();
    (total - omitted.partition_point(|&i| i < total), kept)
}

fn live_str_cache_points(
    wb: &crate::model::Workbook,
    own_sheet: &str,
    formula: &str,
    visible_only: bool,
) -> Option<(usize, Vec<(usize, String)>)> {
    let areas = resolve_live_areas(wb, own_sheet, formula)?;
    let mut pts = Vec::new();
    let mut total = 0usize;
    for (sheet, (r1, c1, r2, c2)) in areas {
        for r in r1..=r2 {
            if visible_only && crate::charts::row_is_hidden(sheet, r) {
                continue;
            }
            for c in c1..=c2 {
                if visible_only && sheet.hidden_cols.contains(&c) {
                    continue;
                }
                let s = crate::style::format_cell_display(sheet, &wb.styles, wb.date_system, r, c);
                if !s.is_empty() {
                    pts.push((total, s));
                }
                total += 1;
            }
        }
    }
    Some((total, pts))
}

// Resolve a single native rectangular source before touching the original
// level slots. Ambiguous, external and pivot references are not flattened.
fn update_multilevel_cache(
    xml: &str,
    cache: roxmltree::Node,
    live: (&crate::model::Workbook, &str),
    formula: &str,
    visible_only: bool,
    edits: &mut Vec<(std::ops::Range<usize>, String)>,
) -> Result<bool> {
    use crate::xml_scope::UnqualifiedAttrs;
    let (wb, own) = live;
    let Some(areas) = resolve_live_areas(wb, own, formula) else {
        return Ok(false);
    };
    let [(sh, (r1, c1, r2, c2))] = areas.as_slice() else {
        return Ok(false);
    };
    let ns = cache.tag_name().namespace();
    let tag = |n: roxmltree::Node, local: &str| {
        n.is_element() && n.tag_name().namespace() == ns && n.tag_name().name() == local
    };
    let Some(ser) = cache
        .parent_element()
        .and_then(|n| n.parent_element())
        .and_then(|n| n.parent_element())
    else {
        return Ok(false);
    };
    let levels: Vec<_> = cache.children().filter(|n| tag(*n, "lvl")).collect();
    let Some(values) = ser
        .children()
        .find(|n| tag(*n, "val") || tag(*n, "yVal"))
        .and_then(|n| n.children().find(|n| tag(*n, "numRef")))
        .and_then(|n| n.children().find(|n| tag(*n, "f")))
        .and_then(|n| n.text())
    else {
        return Ok(false);
    };
    let Some((_, (vr, vc, vr2, vc2))) = crate::charts::parse_ref_rect(values.trim()) else {
        return Ok(false);
    };
    if (vr == vr2) == (vc == vc2) {
        return Ok(false);
    }
    let horiz = vr == vr2;
    let rows: Vec<_> = (*r1..=*r2)
        .filter(|r| !visible_only || !crate::charts::row_is_hidden(sh, *r))
        .collect();
    let cols: Vec<_> = (*c1..=*c2)
        .filter(|c| !visible_only || !sh.hidden_cols.contains(c))
        .collect();
    let (labels, depth) = if horiz {
        (&cols, &rows)
    } else {
        (&rows, &cols)
    };
    if levels.len() != depth.len()
        || labels.is_empty()
        || cache
            .children()
            .find(|n| tag(*n, "ptCount"))
            .and_then(|n| n.unqualified_attr("val"))
            .and_then(|s| s.parse::<usize>().ok())
            != Some(labels.len())
    {
        return Ok(false);
    }
    let mut staged = Vec::new();
    for (layer, (lvl, &axis)) in levels.iter().zip(depth.iter().rev()).enumerate() {
        let mut used = std::collections::HashMap::new();
        for pt in lvl.children().filter(|n| tag(*n, "pt")) {
            let Some(idx) = pt
                .unqualified_attr("idx")
                .and_then(|s| s.parse::<usize>().ok())
            else {
                return Ok(false);
            };
            let mut vs = pt.children().filter(|n| tag(*n, "v"));
            let Some(v) = vs.next() else { return Ok(false) };
            if vs.next().is_some()
                || idx >= labels.len()
                || used.insert(idx, v).is_some()
                || v.children().any(|n| n.is_element())
            {
                return Ok(false);
            }
        }
        let mut previous = String::new();
        for (index, &label) in labels.iter().enumerate() {
            let (r, c) = if horiz { (axis, label) } else { (label, axis) };
            let value = crate::style::format_cell_display(sh, &wb.styles, wb.date_system, r, c);
            if let Some(&v) = used.get(&index) {
                let old = v
                    .children()
                    .filter(|n| n.is_text())
                    .filter_map(|n| n.text())
                    .collect::<String>();
                if value != old {
                    if old.is_empty() {
                        return Ok(false);
                    }
                    collect_text_token_edits(xml, v, &value, &mut staged)?;
                }
            } else if !value.is_empty() && (layer == 0 || value != previous) {
                // Adding a missing point needs an unambiguous insertion slot.
                return Ok(false);
            }
            previous = value;
        }
    }
    edits.extend(staged);
    Ok(true)
}

fn live_num_cache_points(
    wb: &crate::model::Workbook,
    own_sheet: &str,
    formula: &str,
    visible_only: bool,
) -> Option<(usize, Vec<(usize, f64)>)> {
    let areas = resolve_live_areas(wb, own_sheet, formula)?;
    let mut pts = Vec::new();
    let mut total = 0usize;
    for (sheet, (r1, c1, r2, c2)) in areas {
        for r in r1..=r2 {
            if visible_only && crate::charts::row_is_hidden(sheet, r) {
                continue;
            }
            for c in c1..=c2 {
                if visible_only && sheet.hidden_cols.contains(&c) {
                    continue;
                }
                if let Some(cell) = sheet.get_view(r, c) {
                    let val = cell.value();
                    let n = match val.as_ref() {
                        crate::model::Value::Number(v) => Some(*v),
                        crate::model::Value::Text(t) => t.trim().parse::<f64>().ok(),
                        _ => None,
                    };
                    if let Some(v) = n.filter(|v| v.is_finite()) {
                        pts.push((total, v));
                    }
                }
                total += 1;
            }
        }
    }
    Some((total, pts))
}

fn existing_str_cache_matches(
    cache_node: roxmltree::Node,
    ns: Option<&str>,
    total: usize,
    pts: &[(usize, String)],
) -> bool {
    let tag = |n: roxmltree::Node, name: &str| {
        n.is_element() && n.tag_name().name() == name && n.tag_name().namespace() == ns
    };
    let pt_count = cache_node
        .children()
        .find(|n| tag(*n, "ptCount"))
        .and_then(|n| n.attribute("val"))
        .and_then(|v| v.parse::<usize>().ok());
    if pt_count != Some(total) {
        return false;
    }
    let existing: Vec<(usize, String)> = cache_node
        .children()
        .filter(|n| tag(*n, "pt"))
        .filter_map(|pt| {
            let idx = pt.attribute("idx")?.parse::<usize>().ok()?;
            let v = pt
                .children()
                .find(|c| tag(*c, "v"))
                .map(|c| {
                    c.children()
                        .filter(|t| t.is_text())
                        .filter_map(|t| t.text())
                        .collect::<String>()
                })
                .unwrap_or_default();
            Some((idx, v))
        })
        .collect();
    existing == pts
}

fn existing_num_cache_matches(
    cache_node: roxmltree::Node,
    ns: Option<&str>,
    total: usize,
    pts: &[(usize, f64)],
) -> bool {
    let tag = |n: roxmltree::Node, name: &str| {
        n.is_element() && n.tag_name().name() == name && n.tag_name().namespace() == ns
    };
    let pt_count = cache_node
        .children()
        .find(|n| tag(*n, "ptCount"))
        .and_then(|n| n.attribute("val"))
        .and_then(|v| v.parse::<usize>().ok());
    if pt_count != Some(total) {
        return false;
    }
    let existing: Vec<(usize, f64)> = cache_node
        .children()
        .filter(|n| tag(*n, "pt"))
        .filter_map(|pt| {
            let idx = pt.attribute("idx")?.parse::<usize>().ok()?;
            let v: f64 = pt
                .children()
                .find(|c| tag(*c, "v"))
                .and_then(|c| {
                    let text: String = c
                        .children()
                        .filter(|t| t.is_text())
                        .filter_map(|t| t.text())
                        .collect();
                    text.trim().parse::<f64>().ok()
                })?;
            Some((idx, v))
        })
        .collect();
    existing.len() == pts.len()
        && existing
            .iter()
            .zip(pts)
            .all(|((i1, v1), (i2, v2))| i1 == i2 && (v1 - v2).abs() <= 1e-12)
}

fn build_str_cache_xml(pfx: &str, total: usize, pts: &[(usize, String)]) -> String {
    let mut s = format!("<{pfx}strCache><{pfx}ptCount val=\"{total}\"/>");
    for (idx, val) in pts {
        s.push_str(&format!(
            "<{pfx}pt idx=\"{idx}\"><{pfx}v>{}</{pfx}v></{pfx}pt>",
            crate::xml_text::text(val)
        ));
    }
    s.push_str(&format!("</{pfx}strCache>"));
    s
}

fn build_num_cache_xml(
    pfx: &str,
    fmt_code: &str,
    total: usize,
    pts: &[(usize, f64)],
) -> String {
    let mut s = format!(
        "<{pfx}numCache><{pfx}formatCode>{}</{pfx}formatCode><{pfx}ptCount val=\"{total}\"/>",
        crate::xml_text::text(fmt_code)
    );
    for (idx, val) in pts {
        s.push_str(&format!(
            "<{pfx}pt idx=\"{idx}\"><{pfx}v>{val}</{pfx}v></{pfx}pt>"
        ));
    }
    s.push_str(&format!("</{pfx}numCache>"));
    s
}

fn build_cx_lvl_str_xml(pfx: &str, total: usize, pts: &[(usize, String)]) -> String {
    let mut s = format!("<{pfx}lvl ptCount=\"{total}\">");
    for (idx, val) in pts {
        s.push_str(&format!("<{pfx}pt idx=\"{idx}\">{}</{pfx}pt>", crate::xml_text::text(val)));
    }
    s.push_str(&format!("</{pfx}lvl>"));
    s
}

fn build_cx_lvl_num_xml(pfx: &str, total: usize, pts: &[(usize, f64)]) -> String {
    let mut s = format!("<{pfx}lvl ptCount=\"{total}\">");
    for (idx, val) in pts {
        s.push_str(&format!("<{pfx}pt idx=\"{idx}\">{val}</{pfx}pt>"));
    }
    s.push_str(&format!("</{pfx}lvl>"));
    s
}

fn formula_hits_edited_sheet(formula: &str, own_sheet: &str, edited_sheets: &[&str]) -> bool {
    if edited_sheets.is_empty() {
        return false;
    }
    let Some(areas) = split_formula_areas(formula) else {
        return false;
    };
    areas.iter().any(|(sn, _)| {
        let target = sn.as_deref().unwrap_or(own_sheet);
        edited_sheets
            .iter()
            .any(|&ed| ed.eq_ignore_ascii_case(target))
    })
}

#[cfg(test)]
fn series_refs_xml<'a>(
    xml: &str,
    target: impl Fn(usize, &str, &str) -> Option<&'a str>,
) -> Result<Option<String>> {
    let target = |i: usize, field: &str, _: usize, old: &str| {
        target(i, field, old).map(std::borrow::Cow::Borrowed)
    };
    series_refs_xml_inner(xml, target, None, false, false, &[], false)
}

#[allow(clippy::too_many_arguments)]
fn series_refs_xml_inner<'a>(
    xml: &str,
    target: impl Fn(usize, &str, usize, &str) -> Option<std::borrow::Cow<'a, str>>,
    live_wb: Option<(&crate::model::Workbook, &str)>,
    strip_or_refresh_patched_caches: bool,
    refresh_linked_caches: bool,
    edited_sheets: &[&str],
    unknown_chartex: bool,
) -> Result<Option<String>> {
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    let ns = root.tag_name().namespace();
    let tag = |n: roxmltree::Node, name: &str| {
        n.is_element() && n.tag_name().name() == name && n.tag_name().namespace() == ns
    };
    // Hidden rows and columns are not plotted unless the chart says so, and Excel leaves them
    // out of the cache as well. A missing element means "visible only" (schema default).
    let visible_only = root
        .children()
        .find(|n| tag(*n, "chart"))
        .and_then(|n| n.children().find(|n| tag(*n, "plotVisOnly")))
        .and_then(|n| n.attribute("val"))
        .is_none_or(|v| !matches!(v, "0" | "false"));
    let mut edits = Vec::new();

    let patch_classic_ref = |edits: &mut Vec<(std::ops::Range<usize>, String)>,
                             index: usize,
                             field: &str,
                             nth: usize,
                             ref_node: roxmltree::Node,
                             f_node: roxmltree::Node|
     -> Result<()> {
        let text: String = f_node
            .children()
            .filter(|c| c.is_text())
            .filter_map(|c| c.text())
            .collect();
        let old = text.trim();
        let new_opt = target(index, field, nth, old).filter(|new| *new != old);
        let formula_changed = new_opt.is_some();
        let effective_formula = new_opt.as_deref().unwrap_or(old);
        if let Some(new) = new_opt.as_deref() {
            collect_text_token_edits(xml, f_node, new, edits)?;
        }
        let mut omitted = Vec::new();
        let mut linked_dimension_changed = false;
        if visible_only && matches!(field, "xVal" | "yVal" | "bubbleSize" | "cat" | "val")
            && let Some((wb, own)) = live_wb
            && let Some(ser) = ref_node.parent_element().and_then(|f| f.parent_element())
        {
            // Also refresh siblings when the *last* hidden row becomes visible.
            // At that point the workbook has no hidden rows to signal a prior omission.
            let mut refs = [String::new(), String::new(), String::new()];
            for dim in ser.children().filter(|n| n.is_element()) {
                let label = dim.tag_name().name();
                let slot = match label { "yVal" | "val" => 0, "xVal" | "cat" => 1, "bubbleSize" => 2, _ => continue };
                if let Some(f) = dim.descendants().find(|n| tag(*n, "f")).and_then(|n| n.text()) {
                    refs[slot] = target(index, label, 0, f).map(|v| v.into_owned()).unwrap_or_else(|| f.to_owned());
                    linked_dimension_changed |= (strip_or_refresh_patched_caches && refs[slot] != f)
                        || (refresh_linked_caches && formula_hits_edited_sheet(&refs[slot], own, edited_sheets));
                }
            }
            omitted = crate::charts::hidden_source_indices(&wb.sheets, own, [&refs[0], &refs[1], &refs[2]]).1;
        }
        let want_cache_sync = linked_dimension_changed || (formula_changed && strip_or_refresh_patched_caches)
            || (refresh_linked_caches
                && live_wb.is_some_and(|(_, own)| {
                    formula_hits_edited_sheet(effective_formula, own, edited_sheets)
                }));
        if !want_cache_sync {
            return Ok(());
        }
        let ref_kind = ref_node.tag_name().name();
        let pfx = node_prefix(xml, f_node);
        let cache_tag = match ref_kind {
            "strRef" => "strCache",
            "numRef" => "numCache",
            "multiLvlStrRef" => "multiLvlStrCache",
            _ => return Ok(()),
        };
        let cache_node = ref_node.children().find(|n| tag(*n, cache_tag));
        let Some(cache) = cache_node else {
            return Ok(());
        };
        match (ref_kind, live_wb) {
            ("multiLvlStrRef", Some(live)) => {
                if !update_multilevel_cache(
                    xml,
                    cache,
                    live,
                    effective_formula,
                    visible_only,
                    edits,
                )? && formula_changed
                {
                    edits.push((cache.range(), String::new()));
                }
            }
            ("strRef", Some((wb, own))) => {
                if let Some((total, pts)) = live_str_cache_points(wb, own, effective_formula, visible_only && omitted.is_empty()).map(|cache| aligned_cache(cache, &omitted)) {
                    if !existing_str_cache_matches(cache, ns, total, &pts) {
                        edits.push((cache.range(), build_str_cache_xml(pfx, total, &pts)));
                    }
                } else if formula_changed {
                    edits.push((cache.range(), String::new()));
                }
            }
            ("numRef", Some((wb, own))) => {
                if let Some((total, pts)) = live_num_cache_points(wb, own, effective_formula, visible_only && omitted.is_empty()).map(|cache| aligned_cache(cache, &omitted)) {
                    if !existing_num_cache_matches(cache, ns, total, &pts) {
                        let fmt_code = cache
                            .children()
                            .find(|n| tag(*n, "formatCode"))
                            .map(|n| {
                                n.children()
                                    .filter(|c| c.is_text())
                                    .filter_map(|c| c.text())
                                    .collect::<String>()
                            })
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| "General".into());
                        edits.push((
                            cache.range(),
                            build_num_cache_xml(pfx, fmt_code.trim(), total, &pts),
                        ));
                    }
                } else if formula_changed {
                    edits.push((cache.range(), String::new()));
                }
            }
            _ => {
                if formula_changed {
                    edits.push((cache.range(), String::new()));
                }
            }
        }
        Ok(())
    };

    // 1. Classic chart series: map XML `<c:ser>` nodes via `<c:order val="..."/>` using the
    //    exact same stable sort as `charts::parse_chart` (`charts.rs:4565-4569`).
    let ser_nodes: Vec<roxmltree::Node> = doc
        .descendants()
        .filter(|n| {
            // Series hidden by the chart filter are `c15:ser` in an extension. The reader counts
            // them, so they must keep their place here too.
            n.is_element()
                && n.tag_name().name() == "ser"
                && n.ancestors().any(|a| tag(a, "plotArea"))
        })
        .collect();
    let mut order_pairs: Vec<(usize, usize)> = ser_nodes
        .iter()
        .enumerate()
        .map(|(doc_idx, &ser)| {
            let ord = ser
                .children()
                .find(|c| c.is_element() && c.tag_name().name() == "order")
                .and_then(|c| c.attribute("val"))
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(doc_idx);
            (ord, doc_idx)
        })
        .collect();
    if !order_pairs.is_sorted_by_key(|(ord, _)| *ord) {
        order_pairs.sort_by_key(|(ord, _)| *ord);
    }
    for (logical_idx, &(_, doc_idx)) in order_pairs.iter().enumerate() {
        let series = ser_nodes[doc_idx];
        let (mut custom_seen, mut labels_seen) = (0usize, 0usize);
        for field in series
            .children()
            .filter(|n| n.is_element() && n.tag_name().namespace() == ns)
        {
            let label = field.tag_name().name();
            if matches!(label, "tx" | "cat" | "xVal" | "val" | "yVal" | "bubbleSize") {
                if let Some(ref_node) = field.children().find(|n| {
                    n.is_element()
                        && n.tag_name().namespace() == ns
                        && matches!(n.tag_name().name(), "strRef" | "numRef" | "multiLvlStrRef")
                }) && let Some(f) = ref_node.children().find(|n| tag(*n, "f"))
                {
                    patch_classic_ref(&mut edits, logical_idx, label, 0, ref_node, f)?;
                }
            } else if label == "errBars" {
                for side in field
                    .children()
                    .filter(|n| tag(*n, "plus") || tag(*n, "minus"))
                {
                    if let Some(ref_node) = side.children().find(|n| tag(*n, "numRef"))
                        && let Some(f) = ref_node.children().find(|n| tag(*n, "f"))
                    {
                        patch_classic_ref(
                            &mut edits,
                            logical_idx,
                            "errBarRef",
                            custom_seen,
                            ref_node,
                            f,
                        )?;
                        custom_seen += 1;
                    }
                }
            } else if label == "extLst" {
                for dlr in field
                    .descendants()
                    .filter(|n| n.is_element() && n.tag_name().name() == "datalabelsRange")
                {
                    let Some(f_node) = dlr
                        .children()
                        .find(|n| n.is_element() && n.tag_name().name() == "f")
                    else {
                        continue;
                    };
                    let text: String = f_node
                        .children()
                        .filter(|c| c.is_text())
                        .filter_map(|c| c.text())
                        .collect();
                    let old = text.trim();
                    if old.is_empty() {
                        continue;
                    }
                    let new_opt = target(logical_idx, "datalabelsRange", labels_seen, old)
                        .filter(|new| *new != old);
                    labels_seen += 1;
                    let formula_changed = new_opt.is_some();
                    let effective_formula = new_opt.as_deref().unwrap_or(old);
                    if let Some(new) = new_opt.as_deref() {
                        collect_text_token_edits(xml, f_node, new, &mut edits)?;
                    }
                    let want_cache_sync = (formula_changed && strip_or_refresh_patched_caches)
                        || (refresh_linked_caches
                            && live_wb.is_some_and(|(_, own)| {
                                formula_hits_edited_sheet(effective_formula, own, edited_sheets)
                            }));
                    if want_cache_sync
                        && let Some(cache) = dlr
                            .children()
                            .find(|n| n.is_element() && n.tag_name().name() == "dlblRangeCache")
                    {
                        let dl_pfx = node_prefix(xml, cache);
                        let c_pfx = node_prefix(xml, series);
                        if let Some((wb, own)) = live_wb
                            && let Some((total, pts)) =
                                live_str_cache_points(wb, own, effective_formula, visible_only)
                        {
                            let mut rebuilt =
                                format!("<{dl_pfx}dlblRangeCache><{c_pfx}ptCount val=\"{total}\"/>");
                            for (idx, val) in &pts {
                                rebuilt.push_str(&format!(
                                    "<{c_pfx}pt idx=\"{idx}\"><{c_pfx}v>{}</{c_pfx}v></{c_pfx}pt>",
                                    crate::xml_text::text(val)
                                ));
                            }
                            rebuilt.push_str(&format!("</{dl_pfx}dlblRangeCache>"));
                            if xml[cache.range()] != rebuilt {
                                edits.push((cache.range(), rebuilt));
                            }
                        } else if formula_changed {
                            edits.push((cache.range(), String::new()));
                        }
                    }
                }
            }
        }
    }

    // 2. Classic chart dynamic chart title & axis title `<c:title><c:tx><c:strRef><c:f>`.
    if let Some(chart_node) = root.children().find(|n| tag(*n, "chart")) {
        if let Some(title_node) = chart_node.children().find(|n| tag(*n, "title"))
            && let Some(ref_node) = title_node
                .children()
                .filter(|n| tag(*n, "tx"))
                .flat_map(|n| n.children())
                .find(|n| tag(*n, "strRef"))
            && let Some(f) = ref_node.children().find(|n| tag(*n, "f"))
        {
            patch_classic_ref(&mut edits, usize::MAX, "chartTitle", 0, ref_node, f)?;
        }
        if let Some(plot_area) = chart_node.children().find(|n| tag(*n, "plotArea")) {
            let axes: Vec<roxmltree::Node> = plot_area
                .children()
                .filter(|n| {
                    n.is_element()
                        && n.tag_name().namespace() == ns
                        && matches!(n.tag_name().name(), "catAx" | "dateAx" | "valAx" | "serAx")
                })
                .collect();
            fn ax_pos_of<'d, 'i>(ax: roxmltree::Node<'d, 'i>, ns: Option<&str>) -> &'d str {
                ax.children()
                    .find(|n| {
                        n.is_element()
                            && n.tag_name().name() == "axPos"
                            && n.tag_name().namespace() == ns
                    })
                    .and_then(|n| n.attribute("val"))
                    .unwrap_or("")
            }
            let ax_hidden = |ax: roxmltree::Node| -> bool {
                ax.children()
                    .find(|n| tag(*n, "delete"))
                    .is_some_and(|n| {
                        n.attribute("val")
                            .is_none_or(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    })
            };
            let cat_axes: Vec<(usize, roxmltree::Node)> = axes
                .iter()
                .copied()
                .enumerate()
                .filter(|&(_, a)| matches!(a.tag_name().name(), "catAx" | "dateAx"))
                .collect();
            let val_axes: Vec<(usize, roxmltree::Node)> = axes
                .iter()
                .copied()
                .enumerate()
                .filter(|&(_, a)| a.tag_name().name() == "valAx")
                .collect();
            let has_xy_plot = plot_area
                .children()
                .any(|n| tag(n, "scatterChart") || tag(n, "bubbleChart"));
            let is_xy_only = cat_axes.is_empty() && has_xy_plot;
            let has_horiz_bar = plot_area.children().any(|n| {
                (tag(n, "barChart") || tag(n, "bar3DChart"))
                    && n.children()
                        .find(|c| tag(*c, "barDir"))
                        .and_then(|c| c.attribute("val"))
                        == Some("bar")
            });
            let is_horiz = !is_xy_only
                && (has_horiz_bar
                    || (!cat_axes.is_empty()
                        && cat_axes.iter().any(|&(_, a)| !ax_hidden(a) && ax_pos_of(a, ns) == "l")
                        && !cat_axes.iter().any(|&(_, a)| !ax_hidden(a) && ax_pos_of(a, ns) == "b")));

            let x_ax_idx = if !cat_axes.is_empty() {
                let want_pos = if is_horiz { "l" } else { "b" };
                cat_axes
                    .iter()
                    .find(|&&(_, a)| !ax_hidden(a) && ax_pos_of(a, ns) == want_pos)
                    .or_else(|| {
                        cat_axes
                            .iter()
                            .find(|&&(_, a)| !ax_hidden(a) && matches!(ax_pos_of(a, ns), "b" | "l"))
                    })
                    .or_else(|| cat_axes.first())
                    .map(|&(i, _)| i)
            } else if is_xy_only {
                val_axes
                    .iter()
                    .find(|&&(_, a)| !ax_hidden(a) && ax_pos_of(a, ns) == "b")
                    .or_else(|| val_axes.iter().find(|&&(_, a)| ax_pos_of(a, ns) == "b"))
                    .or_else(|| {
                        val_axes
                            .first()
                            .filter(|&&(_, a)| !matches!(ax_pos_of(a, ns), "l" | "r"))
                    })
                    .map(|&(i, _)| i)
            } else {
                None
            };
            let primary_y_pos = if is_horiz { "b" } else { "l" };
            let secondary_y_pos = if is_horiz { "t" } else { "r" };
            let y_ax_idx = val_axes
                .iter()
                .find(|&&(i, a)| {
                    Some(i) != x_ax_idx && !ax_hidden(a) && ax_pos_of(a, ns) == primary_y_pos
                })
                .or_else(|| {
                    val_axes
                        .iter()
                        .find(|&&(i, a)| Some(i) != x_ax_idx && ax_pos_of(a, ns) != secondary_y_pos)
                })
                .map(|&(i, _)| i);
            let y2_ax_idx = val_axes
                .iter()
                .find(|&&(i, a)| {
                    Some(i) != x_ax_idx
                        && Some(i) != y_ax_idx
                        && !ax_hidden(a)
                        && ax_pos_of(a, ns) == secondary_y_pos
                })
                .map(|&(i, _)| i);

            for (i, ax) in axes.into_iter().enumerate() {
                let field_name = if Some(i) == x_ax_idx {
                    "xAxisTitle"
                } else if Some(i) == y_ax_idx {
                    "yAxisTitle"
                } else if Some(i) == y2_ax_idx {
                    "y2AxisTitle"
                } else {
                    "axisFallback"
                };
                if let Some(title_node) = ax.children().find(|n| tag(*n, "title"))
                    && let Some(ref_node) = title_node
                        .children()
                        .filter(|n| tag(*n, "tx"))
                        .flat_map(|n| n.children())
                        .find(|n| tag(*n, "strRef"))
                    && let Some(f) = ref_node.children().find(|n| tag(*n, "f"))
                {
                    patch_classic_ref(&mut edits, usize::MAX, field_name, 0, ref_node, f)?;
                }
            }
        }
    }

    // 3. ChartEx: patch ALL `<cx:strDim>`, `<cx:numDim>`, and `<cx:txData><cx:f>` formulas.
    let mut patch_cx_f = |index: usize,
                          field: &str,
                          parent_node: roxmltree::Node,
                          f_node: roxmltree::Node|
     -> Result<()> {
        let text: String = f_node
            .children()
            .filter(|c| c.is_text())
            .filter_map(|c| c.text())
            .collect();
        let old = text.trim();
        if old.is_empty() || old.starts_with("_xlchart.") {
            return Ok(());
        }
        let new_opt = target(index, field, 0, old).filter(|new| *new != old);
        let formula_changed = new_opt.is_some();
        let effective_formula = new_opt.as_deref().unwrap_or(old);
        if let Some(new) = new_opt.as_deref() {
            collect_text_token_edits(xml, f_node, new, &mut edits)?;
        }
        let want_cache_sync = (formula_changed && strip_or_refresh_patched_caches)
            || (refresh_linked_caches
                && live_wb.is_some_and(|(_, own)| {
                    formula_hits_edited_sheet(effective_formula, own, edited_sheets)
                }));
        if !want_cache_sync {
            return Ok(());
        }
        let pfx = node_prefix(xml, f_node);
        let parent_kind = parent_node.tag_name().name();
        match parent_kind {
            "strDim" => {
                let lvls: Vec<_> = parent_node.children().filter(|n| tag(*n, "lvl")).collect();
                if lvls.len() == 1 {
                    if let Some((wb, own)) = live_wb
                        && let Some((total, pts)) = live_str_cache_points(wb, own, effective_formula, visible_only)
                    {
                        let rebuilt = build_cx_lvl_str_xml(pfx, total, &pts);
                        if xml[lvls[0].range()] != rebuilt {
                            edits.push((lvls[0].range(), rebuilt));
                        }
                    } else if formula_changed {
                        edits.push((lvls[0].range(), String::new()));
                    }
                } else if formula_changed {
                    for lvl in lvls {
                        edits.push((lvl.range(), String::new()));
                    }
                }
            }
            "numDim" => {
                let lvls: Vec<_> = parent_node.children().filter(|n| tag(*n, "lvl")).collect();
                if lvls.len() == 1 {
                    if let Some((wb, own)) = live_wb
                        && let Some((total, pts)) = live_num_cache_points(wb, own, effective_formula, visible_only)
                    {
                        let rebuilt = build_cx_lvl_num_xml(pfx, total, &pts);
                        if xml[lvls[0].range()] != rebuilt {
                            edits.push((lvls[0].range(), rebuilt));
                        }
                    } else if formula_changed {
                        edits.push((lvls[0].range(), String::new()));
                    }
                } else if formula_changed {
                    for lvl in lvls {
                        edits.push((lvl.range(), String::new()));
                    }
                }
            }
            "txData" => {
                if let Some(v_node) = parent_node.children().find(|n| tag(*n, "v")) {
                    if let Some((wb, own)) = live_wb
                        && let Some((_, pts)) = live_str_cache_points(wb, own, effective_formula, visible_only)
                        && let Some((_, first)) = pts.first()
                    {
                        let rebuilt = format!("<{pfx}v>{}</{pfx}v>", crate::xml_text::text(first));
                        if xml[v_node.range()] != rebuilt {
                            edits.push((v_node.range(), rebuilt));
                        }
                    } else if formula_changed {
                        edits.push((v_node.range(), String::new()));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    };

    let cx_data_nodes: Vec<roxmltree::Node> = doc
        .descendants()
        .filter(|n| tag(*n, "data") && n.parent_element().is_some_and(|p| tag(p, "chartData")))
        .collect();
    let cx_series_nodes: Vec<roxmltree::Node> = doc
        .descendants()
        .filter(|n| tag(*n, "series"))
        .collect();
    let is_cx_xml = !cx_data_nodes.is_empty()
        || !cx_series_nodes.is_empty()
        || ns.is_some_and(|u| u.contains("chartex"));
    if is_cx_xml && unknown_chartex {
        // Mirror `charts::extract_chartex_public_refs`: walk public `<f>` under
        // `strDim | numDim | txData` in exact XML document order so `extra_refs[i]`
        // maps 1:1 to every formula (including Sunburst / RegionMap / unknown layouts).
        let mut extra_idx = 0usize;
        for f_node in doc
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name() == "f")
        {
            let Some(parent) = f_node.parent_element() else {
                continue;
            };
            if !matches!(parent.tag_name().name(), "strDim" | "numDim" | "txData") {
                continue;
            }
            let text: String = f_node
                .children()
                .filter(|c| c.is_text())
                .filter_map(|c| c.text())
                .collect();
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.starts_with("_xlchart.") {
                continue;
            }
            let cur_extra = extra_idx;
            extra_idx += 1;
            patch_cx_f(cur_extra, "extra", parent, f_node)?;
        }
    } else if !cx_data_nodes.is_empty() || !cx_series_nodes.is_empty() {
        fn cx_public_f_node<'d, 'i>(
            parent: roxmltree::Node<'d, 'i>,
            ns: Option<&str>,
        ) -> Option<roxmltree::Node<'d, 'i>> {
            parent.children().find(|n| {
                if !(n.is_element() && n.tag_name().name() == "f" && n.tag_name().namespace() == ns)
                {
                    return false;
                }
                let text: String = n
                    .children()
                    .filter(|c| c.is_text())
                    .filter_map(|c| c.text())
                    .collect();
                let trimmed = text.trim();
                !trimmed.is_empty() && !trimmed.starts_with("_xlchart.")
            })
        }
        fn cx_has_cached_pts(dim: roxmltree::Node<'_, '_>, ns: Option<&str>) -> bool {
            dim.children()
                .filter(|n| {
                    n.is_element() && n.tag_name().name() == "lvl" && n.tag_name().namespace() == ns
                })
                .any(|lvl| {
                    lvl.children().any(|pt| {
                        pt.is_element()
                            && pt.tag_name().name() == "pt"
                            && pt.tag_name().namespace() == ns
                    })
                })
        }
        fn cx_tx_public_f<'d, 'i>(
            tx_parent: roxmltree::Node<'d, 'i>,
            ns: Option<&str>,
        ) -> Option<(roxmltree::Node<'d, 'i>, roxmltree::Node<'d, 'i>)> {
            for tx in tx_parent.children().filter(|n| {
                n.is_element() && n.tag_name().name() == "tx" && n.tag_name().namespace() == ns
            }) {
                for tx_data in tx.children().filter(|n| {
                    n.is_element()
                        && n.tag_name().name() == "txData"
                        && n.tag_name().namespace() == ns
                }) {
                    if let Some(f) = cx_public_f_node(tx_data, ns) {
                        return Some((tx_data, f));
                    }
                }
            }
            None
        }
        #[allow(clippy::type_complexity)]
        fn cx_data_dim_slots<'d, 'i>(
            data_node: roxmltree::Node<'d, 'i>,
            ns: Option<&str>,
        ) -> (
            Vec<(roxmltree::Node<'d, 'i>, Option<roxmltree::Node<'d, 'i>>)>,
            Vec<(roxmltree::Node<'d, 'i>, Option<roxmltree::Node<'d, 'i>>)>,
        ) {
            let mut str_slots = Vec::new();
            let mut num_slots = Vec::new();
            for child in data_node
                .children()
                .filter(|n| n.is_element() && n.tag_name().namespace() == ns)
            {
                match child.tag_name().name() {
                    "strDim" => {
                        let f_opt = cx_public_f_node(child, ns);
                        if f_opt.is_some() || cx_has_cached_pts(child, ns) {
                            str_slots.push((child, f_opt));
                        }
                    }
                    "numDim" => {
                        let f_opt = cx_public_f_node(child, ns);
                        if f_opt.is_some() || cx_has_cached_pts(child, ns) {
                            num_slots.push((child, f_opt));
                        }
                    }
                    _ => {}
                }
            }
            (str_slots, num_slots)
        }

        let mut extra_idx = 0usize;
        // 1) Chart title & axis titles first — mirrors `parse_chartex` exact order.
        if let Some(cn) = doc.descendants().find(|n| tag(*n, "chart")) {
            if let Some(title_node) = cn.children().find(|n| tag(*n, "title"))
                && let Some((tx_data, f)) = cx_tx_public_f(title_node, ns)
            {
                patch_cx_f(usize::MAX, "chartTitle", tx_data, f)?;
            }
            let mut axis_idx = 0usize;
            for ax in cn.descendants().filter(|n| tag(*n, "axis")) {
                if let Some(ax_title) = ax.children().find(|n| tag(*n, "title"))
                    && let Some((tx_data, f)) = cx_tx_public_f(ax_title, ns)
                {
                    match axis_idx {
                        0 => patch_cx_f(usize::MAX, "xAxisTitle", tx_data, f)?,
                        1 => patch_cx_f(usize::MAX, "yAxisTitle", tx_data, f)?,
                        2 => patch_cx_f(usize::MAX, "y2AxisTitle", tx_data, f)?,
                        _ => {
                            let cur_extra = extra_idx;
                            extra_idx += 1;
                            patch_cx_f(cur_extra, "extra", tx_data, f)?;
                        }
                    }
                }
                axis_idx += 1;
            }
        }

        // 2) Series in `cx_series_nodes` order (matching `parse_chartex`), visiting each `<cx:data>`
        //    at most once on first reference: all `strDim`s (with cached-only slot-0 accounting)
        //    BEFORE all `numDim`s.
        let mut used_data = vec![false; cx_data_nodes.len()];
        if cx_series_nodes.is_empty() {
            for (di, &data_node) in cx_data_nodes.iter().enumerate() {
                used_data[di] = true;
                let (str_slots, num_slots) = cx_data_dim_slots(data_node, ns);
                for (slot_idx, (dim, f_opt)) in str_slots.into_iter().enumerate() {
                    let Some(f) = f_opt else { continue };
                    if slot_idx == 0 {
                        patch_cx_f(di, "strDim", dim, f)?;
                    } else {
                        let cur_extra = extra_idx;
                        extra_idx += 1;
                        patch_cx_f(cur_extra, "extra", dim, f)?;
                    }
                }
                for (slot_idx, (dim, f_opt)) in num_slots.into_iter().enumerate() {
                    let Some(f) = f_opt else { continue };
                    if slot_idx == 0 {
                        patch_cx_f(di, "numDim", dim, f)?;
                    } else {
                        let cur_extra = extra_idx;
                        extra_idx += 1;
                        patch_cx_f(cur_extra, "extra", dim, f)?;
                    }
                }
            }
        } else {
            for (si, ser) in cx_series_nodes.iter().enumerate() {
                if let Some((tx_data, f)) = cx_tx_public_f(*ser, ns) {
                    patch_cx_f(si, "tx", tx_data, f)?;
                }
                let data_id = ser
                    .children()
                    .find(|n| tag(*n, "dataId"))
                    .and_then(|n| n.attribute("val"));
                let data_pos = data_id
                    .and_then(|id| {
                        cx_data_nodes
                            .iter()
                            .position(|d| d.attribute("id") == Some(id))
                    })
                    .or_else(|| (si < cx_data_nodes.len()).then_some(si));
                if let Some(dp) = data_pos
                    && !used_data[dp]
                {
                    used_data[dp] = true;
                    let (str_slots, num_slots) = cx_data_dim_slots(cx_data_nodes[dp], ns);
                    for (slot_idx, (dim, f_opt)) in str_slots.into_iter().enumerate() {
                        let Some(f) = f_opt else { continue };
                        if slot_idx == 0 {
                            patch_cx_f(si, "strDim", dim, f)?;
                        } else {
                            let cur_extra = extra_idx;
                            extra_idx += 1;
                            patch_cx_f(cur_extra, "extra", dim, f)?;
                        }
                    }
                    for (slot_idx, (dim, f_opt)) in num_slots.into_iter().enumerate() {
                        let Some(f) = f_opt else { continue };
                        if slot_idx == 0 {
                            patch_cx_f(si, "numDim", dim, f)?;
                        } else {
                            let cur_extra = extra_idx;
                            extra_idx += 1;
                            patch_cx_f(cur_extra, "extra", dim, f)?;
                        }
                    }
                }
            }
        }

        // 3) Unused `<cx:data>` blocks LAST — `strDim`s before `numDim`s, matching `parse_chartex`.
        for (di, &data_node) in cx_data_nodes.iter().enumerate() {
            if used_data[di] {
                continue;
            }
            for child in data_node.children().filter(|n| tag(*n, "strDim")) {
                if let Some(f) = cx_public_f_node(child, ns) {
                    let cur_extra = extra_idx;
                    extra_idx += 1;
                    patch_cx_f(cur_extra, "extra", child, f)?;
                }
            }
            for child in data_node.children().filter(|n| tag(*n, "numDim")) {
                if let Some(f) = cx_public_f_node(child, ns) {
                    let cur_extra = extra_idx;
                    extra_idx += 1;
                    patch_cx_f(cur_extra, "extra", child, f)?;
                }
            }
        }
    }

    if edits.is_empty() {
        return Ok(None);
    }
    Ok(Some(apply_byte_edits(xml, edits)))
}

// Same reference means a reread cache is not a user edit. Compare all
// authored fields, including literal caches and secondary series, against
// the *current* owner. Do not infer a title-only change from content_dirty.
fn differs_only_in_local_title(old: &mut Chart, chart: &Chart) -> bool {
    if !old.title_ref.is_empty()
        || !chart.title_ref.is_empty()
        || !chart.ref_fixes.is_empty()
        || old.series.len() != chart.series.len()
    {
        return false;
    }
    old.uid = chart.uid;
    old.title.clone_from(&chart.title);
    for (src, live) in old.series.iter_mut().zip(&chart.series) {
        // Worksheet visibility is derived at load time. There is no matching
        // field in the native XML and it cannot turn a title edit into a rebuild.
        src.source_hidden.clone_from(&live.source_hidden);
        if !src.name_ref.is_empty() {
            src.name.clone_from(&live.name);
        }
        if !src.cat_ref.is_empty() {
            src.cats.clone_from(&live.cats);
            src.xv.clone_from(&live.xv);
        }
        if !src.val_ref.is_empty() {
            src.vals.clone_from(&live.vals);
        }
        if !src.size_ref.is_empty() {
            src.sizes.clone_from(&live.sizes);
        }
    }
    old.same_saved_content(chart)
}

// Edit only the chart's direct native title. A trendline title, axis label,
// vendor extension or another chart must not become the selected target.
fn existing_title_xml(xml: &str, title: &str) -> Result<String> {
    use crate::xml_scope::UnqualifiedAttrs;
    let doc = roxmltree::Document::parse(xml)?;
    let root = doc.root_element();
    let (cns, ans) = match root.tag_name().namespace() {
        Some(ns @ "http://schemas.openxmlformats.org/drawingml/2006/chart") => {
            (ns, crate::xml_scope::DRAWING)
        }
        Some(ns @ "http://purl.oclc.org/ooxml/drawingml/chart") => {
            (ns, "http://purl.oclc.org/ooxml/drawingml/main")
        }
        _ => anyhow::bail!("原图表的命名空间无法识别，已保留原件"),
    };
    let charts: Vec<_> = root
        .children()
        .filter(|n| n.has_tag_name((cns, "chart")))
        .collect();
    let [chart] = charts.as_slice() else {
        anyhow::bail!("无法唯一确定原图表")
    };
    let mut edits = Vec::new();
    let mut titles = chart.children().filter(|n| n.has_tag_name((cns, "title")));
    if let Some(t) = titles.next() {
        anyhow::ensure!(titles.next().is_none(), "图表有多个标题，已保留原件");
        let rich: Vec<_> = t
            .children()
            .filter(|n| n.has_tag_name((cns, "tx")))
            .flat_map(|tx| tx.children().filter(|n| n.has_tag_name((cns, "rich"))))
            .collect();
        let [body] = rich.as_slice() else {
            anyhow::bail!("无法保真修改该图表标题")
        };
        let paragraphs: Vec<_> = body
            .children()
            .filter(|n| n.has_tag_name((ans, "p")))
            .collect();
        let [p] = paragraphs.as_slice() else {
            anyhow::bail!("请先将图表标题整理为单段文字")
        };
        anyhow::ensure!(
            !p.children()
                .any(|n| n.has_tag_name((ans, "fld")) || n.has_tag_name((ans, "br"))),
            "请先移除标题中的动态域或手动换行"
        );
        let texts: Vec<_> = p
            .children()
            .filter(|n| n.has_tag_name((ans, "r")))
            .flat_map(|r| r.children().filter(|n| n.has_tag_name((ans, "t"))))
            .filter(|n| n.children().any(|k| k.is_text()))
            .collect();
        anyhow::ensure!(!texts.is_empty(), "图表标题无可编辑文字");
        let mut replacement = title.chars();
        for (i, &text) in texts.iter().enumerate() {
            anyhow::ensure!(!text.children().any(|k| k.is_element()), "标题内含未知标签");
            let old: String = text
                .children()
                .filter(|n| n.is_text())
                .filter_map(|n| n.text())
                .collect();
            let count = if i + 1 == texts.len() {
                usize::MAX
            } else {
                old.chars().count()
            };
            let new: String = replacement.by_ref().take(count).collect();
            if old != new {
                collect_text_token_edits(xml, text, &new, &mut edits)?;
            }
        }
    } else if !title.is_empty() {
        let at = crate::xml_scope::open_tag_end(xml, chart.range().start)? + 1;
        let mut body = title_xml(title, "");
        body = body.replacen(
            "<c:title>",
            &format!(r#"<c:title xmlns:c="{cns}" xmlns:a="{ans}">"#),
            1,
        );
        edits.push((at..at, body));
    }
    if let Some(flag) = chart
        .children()
        .find(|n| n.has_tag_name((cns, "autoTitleDeleted")))
    {
        let value = if title.is_empty() { "1" } else { "0" };
        if let Some(attr) = flag.unqualified_attr_node("val") {
            edits.push((attr.range_value(), value.to_owned()));
        } else {
            let at = flag.range().start + 1 + crate::xml_scope::tag_qname(&xml[flag.range()]).len();
            edits.push((at..at, format!(" val=\"{value}\"")));
        }
    }
    Ok(apply_byte_edits(xml, edits))
}

pub(crate) fn replace_edited_chart(
    path: &Path,
    wb: &crate::model::Workbook,
    sheet_name: &str,
    chart: &Chart,
    edited_sheets: &[&str],
    theme: &crate::style_theme::ThemeBook,
) -> Result<()> {
    let xml = read_part_utf8(path, &chart.part)?;
    if let Some(mut previous) = crate::charts::parse_chart_with_theme(&xml, Some(theme)) {
        let title_changed = previous.title != chart.title;
        if differs_only_in_local_title(&mut previous, chart) {
            let mut cur = if title_changed {
                existing_title_xml(&xml, &chart.title)?
            } else {
                xml
            };
            let mut changed = title_changed;
            if chart.pivot_source.is_empty()
                && !edited_sheets.is_empty()
                && chart_references_any_sheet(chart, sheet_name, edited_sheets)
                && let Some(next) = series_refs_xml_inner(
                    &cur,
                    |_, _, _, _| None,
                    Some((wb, sheet_name)),
                    false,
                    true,
                    edited_sheets,
                    false,
                )?
            {
                cur = next;
                changed = true;
            }
            if changed {
                crate::patch::append_entry(path, &chart.part, cur.as_bytes())?;
            }
            return Ok(());
        }
    }
    // A full series or style edit still uses the existing content writer.
    // The caller retains unknown chart types and ChartEx in the original package.
    let mut committed = chart.clone();
    if committed
        .series
        .iter()
        .any(|s| !s.val_ref.is_empty() || !s.cat_ref.is_empty() || !s.size_ref.is_empty())
    {
        let _ = refresh_series_from_refs(wb, sheet_name, &mut committed);
    }
    let kept = PreservedChartMeta::from_existing_xml(&xml, !committed.pivot_source.is_empty());
    let body = chart_xml_with_preserved(&committed, wb.date_system, Some(&kept));
    crate::patch::append_entry(path, &chart.part, body.as_bytes())?;
    Ok(())
}

/// 换掉已有图表的内容，保留锚点与部件路径
pub fn replace_chart(path: &Path, chart_part: &str, ch: &Chart) -> Result<()> {
    replace_chart_in(path, chart_part, ch, crate::model::DateSystem::D1900)
}

/// 换掉已有图表的内容（按指定日期体系写出 `<c:date1904/>`），保留锚点、部件路径与原生透视图/样式元数据
pub(crate) fn replace_chart_in(
    path: &Path,
    chart_part: &str,
    ch: &Chart,
    date_system: crate::model::DateSystem,
) -> Result<()> {
    if matches!(ch.kind, ChartKind::Unknown) || ch.is_chartex {
        anyhow::bail!("该图表类型不受支持，只能保留原图");
    }
    let existing = crate::patch::stage_read_part(path, chart_part)
        .and_then(|bytes| String::from_utf8(bytes).ok());
    let preserved = existing
        .as_deref()
        .map(|xml| PreservedChartMeta::from_existing_xml(xml, !ch.pivot_source.is_empty()));
    let body = chart_xml_with_preserved(ch, date_system, preserved.as_ref());
    crate::patch::append_entry(path, chart_part, body.as_bytes())?;
    Ok(())
}

/// 删除一个图表：摘掉 drawing 里的锚点（含 `<mc:AlternateContent>` 整体）、drawing rels 的条目、chart 部件本身及 Content_Types
pub fn delete_chart(path: &Path, drawing_part: &str, chart_part: &str) -> Result<()> {
    let owns_stage = !crate::patch::stage_active_for(path);
    if owns_stage {
        crate::patch::begin_stage_for(path);
    }
    let res = delete_chart_inner(path, drawing_part, chart_part);
    if owns_stage {
        match res {
            Ok(()) => {
                crate::patch::commit_stage(path)?;
                return Ok(());
            }
            Err(e) => {
                crate::patch::clear_stage();
                return Err(e);
            }
        }
    }
    res
}

fn fragment_references_chart_rid(fragment: &str, rid: &str) -> bool {
    if rid.is_empty() {
        return false;
    }
    let mut reader = quick_xml::Reader::from_str(fragment);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(e)) | Ok(quick_xml::events::Event::Empty(e))
                if e.local_name().as_ref() == "chart" =>
            {
                for a in e.attributes().flatten() {
                    let k = a.key.as_ref();
                    if (k == "r:id" || k.ends_with(":id") || k == "id")
                        && crate::model::xml_unescape(&a.value.to_string()) == rid
                    {
                        return true;
                    }
                }
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    false
}

/// Enumerate top-level anchor / `<mc:AlternateContent>` spans inside a drawing XML (`wsDr`).
fn top_level_drawing_item_spans(xml: &str) -> Vec<(usize, usize)> {
    use quick_xml::{events::Event, Reader};
    let mut reader = Reader::from_str(xml);
    let mut depth = 0usize;
    let mut has_root_wsdr = false;
    let mut item_start: Option<(usize, usize)> = None; // (byte_start, target_depth)
    let mut spans = Vec::new();
    loop {
        let pos = reader.buffer_position() as usize;
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let ln = e.local_name();
                let name = ln.as_ref();
                if depth == 0 && name == "wsDr" {
                    has_root_wsdr = true;
                    depth = 1;
                    continue;
                }
                let item_depth = usize::from(has_root_wsdr);
                if item_start.is_none()
                    && depth == item_depth
                    && matches!(
                        name,
                        "AlternateContent" | "oneCellAnchor" | "twoCellAnchor" | "absoluteAnchor"
                    )
                {
                    item_start = Some((pos, depth));
                }
                depth += 1;
            }
            Ok(Event::End(_)) => {
                if depth > 0 {
                    depth -= 1;
                }
                if let Some((start, target_d)) = item_start
                    && depth == target_d
                {
                    spans.push((start, reader.buffer_position() as usize));
                    item_start = None;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    spans
}

fn delete_chart_inner(path: &Path, drawing_part: &str, chart_part: &str) -> Result<()> {
    let drawing = crate::patch::stage_read_part(path, drawing_part)
        .context("drawing 部件不存在")
        .and_then(|b| String::from_utf8(b).context("drawing 部件编码无效"))?;
    use crate::package_rels as rels;
    let rels_part = rels::part_for(drawing_part);
    let drawing_rels = rels::read(path, &rels_part)?.unwrap_or_default();
    let rid = rels::list(&drawing_rels)
        .into_iter()
        .find(|rel| {
            (rel.is("chart") || rel.is("chartEx"))
                && rel.part(&rels_part).is_some_and(|part| part.eq_ignore_ascii_case(chart_part))
        })
        .map(|rel| rel.id)
        .filter(|rid| !rid.is_empty())
        // Chart part names can be reused by other sheets after a save.
        // Never delete a part solely because that name still exists.
        .context("未找到原绘图与待删图表的对应关系，已停止保存以保留原件")?;

    let mut drop_edits: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    for (start, end) in top_level_drawing_item_spans(&drawing) {
        if fragment_references_chart_rid(&drawing[start..end], &rid) {
            drop_edits.push((start..end, String::new()));
        }
    }
    let out = if drop_edits.is_empty() {
        drawing.clone()
    } else {
        apply_byte_edits(&drawing, drop_edits)
    };

    crate::patch::append_entry(path, drawing_part, out.as_bytes())?;
    if let Some(kept) = rels::remove(&drawing_rels, |rel| rel.id == rid)? {
        crate::patch::append_entry(path, &rels_part, kept.as_bytes())?;
    }
    let chart_rels = rels::part_for(chart_part);
    let mut removed_override_parts: Vec<String> = vec![format!("/{chart_part}")];
    let mut orphan_companions: Vec<String> = Vec::new();
    let chart_rels_xml = rels::read(path, &chart_rels)?;
    let has_chart_rels = if let Some(xml) = &chart_rels_xml {
        {
            let mut candidates: Vec<String> = Vec::new();
            for rel in rels::list(xml) {
                let Some(resolved) = rel.part(&chart_rels) else { continue };
                let fname = resolved
                    .rsplit('/')
                    .next()
                    .unwrap_or(&resolved)
                    .to_ascii_lowercase();
                let is_companion = (fname.starts_with("style") && fname.ends_with(".xml"))
                    || (fname.starts_with("colors") && fname.ends_with(".xml"))
                    || rel.is("chartStyle")
                    || rel.is("chartColorStyle");
                if is_companion && !candidates.contains(&resolved) {
                    candidates.push(resolved);
                }
            }
            if !candidates.is_empty() {
                let mut still_referenced: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                for entry in crate::patch::stage_entries(path) {
                    if !entry.ends_with(".rels") || entry == chart_rels {
                        continue;
                    }
                    if let Some(other) = rels::read(path, &entry)? {
                        still_referenced.extend(rels::list(&other).iter().filter_map(|rel| rel.part(&entry)));
                    }
                }
                for cand in candidates {
                    if !still_referenced.contains(&cand) {
                        removed_override_parts.push(format!("/{cand}"));
                        orphan_companions.push(cand);
                    }
                }
            }
        }
        true
    } else {
        false
    };
    crate::patch::remove_entry(path, chart_part)?;
    if has_chart_rels {
        crate::patch::remove_entry(path, &chart_rels)?;
    }
    for companion in &orphan_companions {
        crate::patch::remove_entry(path, companion)?;
    }
    crate::patch::rewrite_zip_where(path, |part| part == "[Content_Types].xml", |name, buf| {
        if name == "[Content_Types].xml" {
            if let Ok(xml) = String::from_utf8(buf.clone())
                && let Ok(doc) = roxmltree::Document::parse(&xml)
            {
                let edits: Vec<(std::ops::Range<usize>, String)> = doc
                    .descendants()
                    .filter(|n| n.is_element() && n.tag_name().name() == "Override")
                    .filter(|n| {
                        n.unqualified_attr("PartName").is_some_and(|pn| {
                            removed_override_parts
                                .iter()
                                .any(|rm| rm.eq_ignore_ascii_case(pn))
                        })
                    })
                    .map(|n| (n.range(), String::new()))
                    .collect();
                if !edits.is_empty() {
                    return apply_byte_edits(&xml, edits).into_bytes();
                }
            }
        }
        buf
    })?;
    Ok(())
}

/// Classify a single top-level drawing item (`<mc:AlternateContent>` or bare anchor)
/// as chart (`Some(true)`), picture (`Some(false)`), or other (`None`).
fn classify_drawing_item(fragment: &str) -> Option<bool> {
    use quick_xml::{events::Event, Reader};
    let mut reader = Reader::from_str(fragment);
    let mut mc_depth = 0usize;
    let mut in_fallback_depth: Option<usize> = None;
    let mut choice_kind: Option<bool> = None;
    let mut fallback_kind: Option<bool> = None;
    let mut has_grp_sp_choice = false;
    let mut has_grp_sp_fallback = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let ln = e.local_name();
                let name = ln.as_ref();
                match name {
                    "AlternateContent" => mc_depth += 1,
                    "Fallback" if mc_depth > 0 && in_fallback_depth.is_none() => {
                        in_fallback_depth = Some(mc_depth);
                    }
                    "chart" => {
                        if in_fallback_depth.is_some() {
                            fallback_kind = Some(true);
                        } else {
                            choice_kind = Some(true);
                        }
                    }
                    "grpSp" => {
                        if in_fallback_depth.is_some() {
                            has_grp_sp_fallback = true;
                        } else {
                            has_grp_sp_choice = true;
                        }
                    }
                    "pic" => {
                        if in_fallback_depth.is_some() {
                            if fallback_kind != Some(true) && !has_grp_sp_fallback {
                                fallback_kind = Some(false);
                            }
                        } else if choice_kind != Some(true) && !has_grp_sp_choice {
                            choice_kind = Some(false);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "chart" {
                    if in_fallback_depth.is_some() {
                        fallback_kind = Some(true);
                    } else {
                        choice_kind = Some(true);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let ln = e.local_name();
                let name = ln.as_ref();
                if name == "Fallback" && in_fallback_depth == Some(mc_depth) {
                    in_fallback_depth = None;
                } else if name == "AlternateContent" && mc_depth > 0 {
                    mc_depth -= 1;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    choice_kind.or(fallback_kind)
}

fn drawing_spans(xml: &str) -> Vec<(usize, usize, bool)> {
    top_level_drawing_item_spans(xml)
        .into_iter()
        .filter_map(|(start, end)| {
            let is_chart = classify_drawing_item(&xml[start..end])?;
            Some((start, end, is_chart))
        })
        .collect()
}

fn rewrite_single_anchor_fragment(
    old: &str,
    anchor: (u32, u32, u32, u32),
    placement: crate::charts::ChartPlacement,
    is_fallback: bool,
) -> String {
    let placement = placement.normalized();
    let (r1, c1, r2, c2) = anchor;
    let (r2, c2) = (r2.max(r1.saturating_add(1)), c2.max(c1.saturating_add(1)));
    let pre = xml_scope::tag_prefix(old);
    let local = &xml_scope::tag_qname(old)[pre.len()..];

    // Preserve `<xdr:absoluteAnchor>` on ChartSheet drawings: update `<pos>`/`<ext>` in place
    // instead of converting into twoCellAnchor / oneCellAnchor.
    let is_absolute = local == "absoluteAnchor";
    if is_absolute {
        let parsed = crate::charts::parse_drawing_anchors_full(old).into_iter().next();
        if let Some(ref p) = parsed
            && p.placement == placement
            && match placement {
                crate::charts::ChartPlacement::CellFit => p.anchor == (r1, c1, r2, c2),
                crate::charts::ChartPlacement::FreeSize { .. } => {
                    p.anchor.0 == r1 && p.anchor.1 == c1
                }
            }
        {
            return old.to_owned();
        }
        let (x_emu, y_emu, cx_emu, cy_emu) = absolute_box((r1, c1, r2, c2), placement);
        let open_tag = &old[..old.find('>').unwrap_or(0)];
        let declared: String = open_tag
            .split_whitespace()
            .filter(|part| part.starts_with("xmlns"))
            .map(|part| format!(" {part}"))
            .collect();
        let Some(payload_start) = find_anchor_payload_start(old) else {
            return old.to_owned();
        };
        let Some(frame_end) = old.rfind("</") else {
            return old.to_owned();
        };
        let payload = &old[payload_start..frame_end];
        let p = pre;
        let client_data_suffix = if payload.contains("clientData") {
            String::new()
        } else {
            format!("<{p}clientData/>")
        };
        return format!(
            "<{p}absoluteAnchor{declared}><{p}pos x=\"{x_emu}\" y=\"{y_emu}\"/><{p}ext cx=\"{cx_emu}\" cy=\"{cy_emu}\"/>{payload}{client_data_suffix}</{p}absoluteAnchor>"
        );
    }

    if !is_fallback
        && let Some(parsed) = crate::charts::parse_drawing_anchors_full(old).into_iter().next()
    {
        let already_same = parsed.placement == placement
            && match placement {
                crate::charts::ChartPlacement::CellFit => {
                    parsed.anchor == (r1, c1, r2, c2)
                        && local == "twoCellAnchor"
                }
                crate::charts::ChartPlacement::FreeSize { .. } => {
                    parsed.anchor.0 == r1
                        && parsed.anchor.1 == c1
                        && local == "oneCellAnchor"
                }
            };
        if already_same {
            return old.to_owned();
        }
        // A chart that only moved keeps its offsets inside the cells, and with them its size.
        if (parsed.placement, placement)
            == (crate::charts::ChartPlacement::CellFit, crate::charts::ChartPlacement::CellFit)
        {
            let (pr1, pc1, pr2, pc2) = parsed.anchor;
            let same_span = pr2 - pr1 == r2 - r1 && pc2 - pc1 == c2 - c1;
            let place = |(col, dx, row, dy): (u32, i64, u32, i64)| {
                Some(((col + c1).checked_sub(pc1)?, dx, (row + r1).checked_sub(pr1)?, dy))
            };
            let moved = crate::textbox::anchor_points(old)
                .filter(|_| same_span)
                .and_then(|(from, to)| {
                    let block = crate::textbox::replace_anchor_point(old, "from", place(from)?)?;
                    crate::textbox::replace_anchor_point(&block, "to", place(to)?)
                });
            if let Some(moved) = moved {
                return moved;
            }
        }
    }

    // Declarations made on the old anchor are still needed by its content.
    let open_tag = &old[..old.find('>').unwrap_or(0)];
    let declared: String = open_tag
        .split_whitespace()
        .filter(|part| part.starts_with("xmlns"))
        .map(|part| format!(" {part}"))
        .collect();
    let Some(payload_start) = find_anchor_payload_start(old) else {
        return old.to_owned();
    };
    let Some(frame_end) = old.rfind("</") else {
        return old.to_owned();
    };
    let payload = &old[payload_start..frame_end];
    let p = pre;
    let edit_as = crate::textbox::edit_as_of(old);
    let client_data_suffix = if payload.contains("clientData") {
        String::new()
    } else {
        format!("<{p}clientData/>")
    };
    match placement {
        crate::charts::ChartPlacement::FreeSize {
            col_off,
            row_off,
            width_emu,
            height_emu,
        } => format!(
            "<{p}oneCellAnchor{declared}><{p}from><{p}col>{c1}</{p}col><{p}colOff>{col_off}</{p}colOff><{p}row>{r1}</{p}row><{p}rowOff>{row_off}</{p}rowOff></{p}from><{p}ext cx=\"{width_emu}\" cy=\"{height_emu}\"/>{payload}{client_data_suffix}</{p}oneCellAnchor>"
        ),
        crate::charts::ChartPlacement::CellFit => format!(
            "<{p}twoCellAnchor{declared} editAs=\"{edit_as}\"><{p}from><{p}col>{c1}</{p}col><{p}colOff>0</{p}colOff><{p}row>{r1}</{p}row><{p}rowOff>0</{p}rowOff></{p}from><{p}to><{p}col>{c2}</{p}col><{p}colOff>0</{p}colOff><{p}row>{r2}</{p}row><{p}rowOff>0</{p}rowOff></{p}to>{payload}{client_data_suffix}</{p}twoCellAnchor>"
        ),
    }
}

/// Start of the anchored object: the first child after the position elements. Excel wraps
/// ChartEx frames in `<mc:AlternateContent>` inside the anchor, which must stay whole.
fn find_anchor_payload_start(old: &str) -> Option<usize> {
    use quick_xml::{events::Event, Reader};
    let mut reader = Reader::from_str(old);
    let mut depth = 0usize;
    loop {
        let pos = reader.buffer_position() as usize;
        let (name, nested) = match reader.read_event().ok()? {
            Event::Start(e) => (e.local_name().as_ref().to_owned(), 1),
            Event::Empty(e) => (e.local_name().as_ref().to_owned(), 0),
            Event::End(_) => {
                depth = depth.checked_sub(1)?;
                continue;
            }
            Event::Eof => return None,
            _ => continue,
        };
        if depth == 1 && !matches!(name.as_str(), "from" | "to" | "ext" | "pos") {
            return (name != "clientData").then_some(pos);
        }
        depth += nested;
    }
}

/// Find every anchor element (`oneCellAnchor` | `twoCellAnchor` | `absoluteAnchor`) inside an
/// `<mc:AlternateContent>...</mc:AlternateContent>` wrapper along with whether it belongs to `<mc:Fallback>`.
fn inner_mc_anchor_spans(mc_xml: &str) -> Vec<(usize, usize, bool)> {
    use quick_xml::{events::Event, Reader};
    let mut reader = Reader::from_str(mc_xml);
    let mut in_fallback = false;
    let mut cur: Option<(usize, bool)> = None;
    let mut out = Vec::new();
    loop {
        let pos = reader.buffer_position() as usize;
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let ln = e.local_name();
                let name = ln.as_ref();
                match name {
                    "Fallback" => in_fallback = true,
                    "Choice" => in_fallback = false,
                    "oneCellAnchor" | "twoCellAnchor" | "absoluteAnchor" if cur.is_none() => {
                        cur = Some((pos, in_fallback));
                    }
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                let ln = e.local_name();
                let name = ln.as_ref();
                match name {
                    "Fallback" => in_fallback = false,
                    "oneCellAnchor" | "twoCellAnchor" | "absoluteAnchor" => {
                        if let Some((start, fb)) = cur.take() {
                            out.push((start, reader.buffer_position() as usize, fb));
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

/// 把 drawing 里第 ordinal 个图表锚点改成指定定位模式（`CellFit` → `twoCellAnchor`，`FreeSize` → `oneCellAnchor`），
/// 原子化支持 `<mc:AlternateContent>`（同步更新 `<mc:Choice>` 与 `<mc:Fallback>` 锚点）并保留 ChartSheet `<xdr:absoluteAnchor>`。
pub fn rewrite_chart_anchor_xml(
    xml: &str,
    ordinal: usize,
    anchor: (u32, u32, u32, u32),
    placement: crate::charts::ChartPlacement,
) -> String {
    if let Ok(doc) = roxmltree::Document::parse(xml) {
        let root = doc.root_element();
        if root.tag_name().name() == "wsDr"
            && let Some(xdr) = root.tag_name().namespace()
            && xml_scope::drawing_main(xdr).is_some()
        {
            let Some((item, _)) = drawing_items(root).into_iter().filter(|(_, ch)| *ch).nth(ordinal)
            else { return xml.to_owned() };
            let mut edits = Vec::new();
            for node in chart_anchors(item, xdr) {
                if edit_chart_geometry(xml, node, anchor, placement, &mut edits).is_err() {
                    return xml.to_owned();
                }
            }
            return xml_scope::edited_fragment(xml, 0..xml.len(), edits).unwrap_or_else(|_| xml.to_owned());
        }
    }
    // 历史字符串接口还接收不含 wsDr、只含局部声明的片段。实际布局保存传入完整部件。
    let placement = placement.normalized();
    let spans: Vec<_> = drawing_spans(xml)
        .into_iter()
        .filter_map(|(a, b, ch)| ch.then_some((a, b)))
        .collect();
    let Some(&(s0, s1)) = spans.get(ordinal) else {
        return xml.to_string();
    };
    let old = &xml[s0..s1];
    let is_mc = xml_scope::tag_qname(old).rsplit(':').next() == Some("AlternateContent");
    let new = if is_mc {
        let inner = inner_mc_anchor_spans(old);
        if inner.is_empty() {
            return xml.to_string();
        }
        let edits: Vec<(std::ops::Range<usize>, String)> = inner
            .into_iter()
            .map(|(a, b, is_fb)| {
                let updated = rewrite_single_anchor_fragment(&old[a..b], anchor, placement, is_fb);
                (a..b, updated)
            })
            .collect();
        apply_byte_edits(old, edits)
    } else {
        rewrite_single_anchor_fragment(old, anchor, placement, false)
    };
    if new == old {
        return xml.to_string();
    }
    let mut out = String::with_capacity(xml.len() + new.len());
    out.push_str(&xml[..s0]);
    out.push_str(&new);
    out.push_str(&xml[s1..]);
    out
}

/// 把 drawing 里第 ordinal 个图表锚点改成单元格锚点（twoCellAnchor，单元格偏移 0）
pub fn rewrite_anchor_xml(xml: &str, ordinal: usize, anchor: (u32, u32, u32, u32)) -> String {
    rewrite_chart_anchor_xml(xml, ordinal, anchor, crate::charts::ChartPlacement::CellFit)
}

use crate::xml_scope::{self, child, Edit, MC};
use roxmltree::Node;

/// 仅穿过 MC 的包装层。不能把组合图形或扩展里的同名子元素当成当前锚点。
fn unwrapped<'a, 'i>(node: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    let mc = node.has_tag_name((MC, "AlternateContent"));
    (!mc).then_some(node).into_iter().chain(
        node.children()
            .filter(move |b| mc && (b.has_tag_name((MC, "Choice")) || b.has_tag_name((MC, "Fallback"))))
            .flat_map(|b| b.children().filter(|c| c.is_element()))
    )
}

/// 一个顶层对象对应一个排序位置。Choice 优先，Fallback 随主锚点移动。
fn chart_anchors<'a, 'i>(item: Node<'a, 'i>, xdr: &str) -> impl Iterator<Item = Node<'a, 'i>> {
    unwrapped(item).filter(move |&n| xml_scope::is_anchor(n, xdr))
}

fn chart_frames<'a, 'i>(anchor: Node<'a, 'i>) -> impl Iterator<Item = Node<'a, 'i>> {
    let xdr = anchor.tag_name().namespace().unwrap_or_default();
    anchor.children().flat_map(unwrapped).filter(move |f| {
        f.has_tag_name((xdr, "graphicFrame")) && f.descendants().any(|n| {
            n.has_tag_name(("http://schemas.openxmlformats.org/drawingml/2006/chart", "chart"))
                || n.has_tag_name(("http://purl.oclc.org/ooxml/drawingml/chart", "chart"))
                || n.has_tag_name(("http://schemas.microsoft.com/office/drawing/2014/chartex", "chart"))
        })
    })
}

fn drawing_items<'a, 'i>(root: Node<'a, 'i>) -> Vec<(Node<'a, 'i>, bool)> {
    let xdr = root.tag_name().namespace().unwrap_or_default();
    root.children().filter_map(|item| {
        let chart = chart_anchors(item, xdr).find_map(|anchor| {
            if chart_frames(anchor).next().is_some() {
                Some(true)
            } else {
                anchor.children().flat_map(unwrapped).any(|p| p.has_tag_name((xdr, "pic"))).then_some(false)
            }
        })?;
        Some((item, chart))
    }).collect()
}

fn frame_properties<'a, 'i>(frame: Node<'a, 'i>) -> Option<Node<'a, 'i>> {
    child(child(frame, "nvGraphicFramePr")?, "cNvGraphicFramePr")
}

fn frame_lock<'a, 'i>(properties: Node<'a, 'i>, main: &str) -> Option<Node<'a, 'i>> {
    properties.children().find(|n| n.has_tag_name((main, "graphicFrameLocks")))
}

pub(crate) fn chart_frame_layouts(xml: &str) -> Vec<(i32, usize, bool)> {
    let Ok(doc) = roxmltree::Document::parse(xml) else { return Vec::new() };
    let root = doc.root_element();
    let xdr = root.tag_name().namespace().unwrap_or_default();
    let Some(main) = xml_scope::drawing_main(xdr) else { return Vec::new() };
    let mut pictures = 0;
    drawing_items(root).into_iter().filter_map(|(item, chart)| {
        if !chart {
            pictures += 1;
            return None;
        }
        let frame = chart_anchors(item, xdr).flat_map(chart_frames).next()?;
        let rotation = child(frame, "xfrm")
            .and_then(|n| n.unqualified_attr("rot")?.parse().ok())
            .unwrap_or(0);
        let locked = frame_properties(frame)
            .and_then(|p| frame_lock(p, main))
            .and_then(|l| l.unqualified_attr("noChangeAspect"))
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        Some((rotation, pictures, locked))
    }).collect()
}

fn edit_frame_lock(
    xml: &str,
    frame: Node<'_, '_>,
    main: &str,
    locked: bool,
    edits: &mut Vec<Edit>,
) -> Result<()> {
    let parent = frame_properties(frame).context("图表缺少原生非可视框架属性")?;
    if let Some(lock) = frame_lock(parent, main) {
        if locked || lock.unqualified_attr("noChangeAspect").is_some() {
            xml_scope::set_number(xml, lock, "noChangeAspect", i64::from(locked), edits)?;
        }
        return Ok(());
    }
    if !locked {
        return Ok(());
    }
    // graphic 的声明可能只对它自身有效。使用锁的实际父作用域，必要时在新节点本地声明。
    let (p, declare) = xml_scope::prefix_for(parent, parent, main, "a");
    let decl = if declare { format!(r#" xmlns:{p}="{main}""#) } else { String::new() };
    let lock = format!(r#"<{p}:graphicFrameLocks{decl} noChangeAspect="1"/>"#);
    let end = xml_scope::open_tag_end(xml, parent.range().start)?;
    if xml.as_bytes()[end - 1] == b'/' {
        let name = xml_scope::tag_qname(&xml[parent.range()]);
        edits.push((end - 1..end + 1, format!(">{lock}</{name}>")));
    } else {
        edits.push((end + 1..end + 1, lock));
    }
    Ok(())
}

fn absolute_box(
    (r1, c1, r2, c2): (u32, u32, u32, u32),
    placement: crate::charts::ChartPlacement,
) -> (i64, i64, i64, i64) {
    let def_cw = crate::layout::DEFAULT_COL_W as f64;
    let def_rh = crate::layout::DEFAULT_ROW_H as f64;
    let emu_px = crate::charts::EMU_PER_PX as f64;
    match placement {
        crate::charts::ChartPlacement::FreeSize {
            col_off,
            row_off,
            width_emu,
            height_emu,
        } => (
            ((c1 as f64 * def_cw * emu_px).round() as i64).saturating_add(col_off.max(0)),
            ((r1 as f64 * def_rh * emu_px).round() as i64).saturating_add(row_off.max(0)),
            width_emu,
            height_emu,
        ),
        crate::charts::ChartPlacement::CellFit => (
            (c1 as f64 * def_cw * emu_px).round() as i64,
            (r1 as f64 * def_rh * emu_px).round() as i64,
            (((c2 - c1).max(1) as f64) * def_cw * emu_px).round() as i64,
            (((r2 - r1).max(1) as f64) * def_rh * emu_px).round() as i64,
        ),
    }
}

pub(crate) fn cell_marker(node: Node<'_, '_>, name: &str) -> Option<(u32, i64, u32, i64)> {
    let n = child(node, name)?;
    let read = |s| child(n, s)?.text()?.trim().parse::<i64>().ok();
    Some((read("col")?.try_into().ok()?, read("colOff").unwrap_or(0),
          read("row")?.try_into().ok()?, read("rowOff").unwrap_or(0)))
}

/// 只切换必要的几何类型。框架、MC、关系和两层锚点声明保持原字节位置。
pub(crate) fn edit_chart_geometry(
    xml: &str,
    node: Node<'_, '_>,
    (r1, c1, r2, c2): (u32, u32, u32, u32),
    placement: crate::charts::ChartPlacement,
    edits: &mut Vec<Edit>,
) -> Result<()> {
    use crate::charts::ChartPlacement;
    use crate::pic::{edit_pair, edit_point};
    let (r2, c2) = (r2.max(r1.saturating_add(1)), c2.max(c1.saturating_add(1)));
    let placement = placement.normalized();
    let local = node.tag_name().name();
    if local == "absoluteAnchor" {
        let (x, y, cx, cy) = absolute_box((r1, c1, r2, c2), placement);
        edit_pair(xml, node, "pos", ("x", x), ("y", y), edits)?;
        return edit_pair(xml, node, "ext", ("cx", cx), ("cy", cy), edits);
    }
    let range = node.range();
    let raw = &xml[range.clone()];
    let p = xml_scope::tag_prefix(raw);
    let next = match placement {
        ChartPlacement::CellFit => "twoCellAnchor",
        ChartPlacement::FreeSize { .. } => "oneCellAnchor",
    };
    if next != local {
        let start = range.start + 1 + p.len();
        let close = range.start + raw.rfind("</").context("图表锚点未闭合")? + 2 + p.len();
        edits.push((start..start + local.len(), next.to_owned()));
        edits.push((close..close + local.len(), next.to_owned()));
        if let Some(attr) = node.unqualified_attr_node("editAs") {
            edits.push((attr.range(), String::new()));
        }
    }
    match placement {
        ChartPlacement::FreeSize { col_off, row_off, width_emu, height_emu } => {
            edit_point(xml, node, "from", (c1, col_off, r1, row_off), edits)?;
            if local == next {
                edit_pair(xml, node, "ext", ("cx", width_emu), ("cy", height_emu), edits)?;
            } else {
                let to = child(node, "to").context("图表锚点缺少 to")?;
                edits.push((to.range(), format!(r#"<{p}ext cx="{width_emu}" cy="{height_emu}"/>"#)));
            }
        }
        ChartPlacement::CellFit if local != next => {
            edit_point(xml, node, "from", (c1, 0, r1, 0), edits)?;
            let ext = child(node, "ext").context("图表锚点缺少 ext")?;
            let at = xml_scope::open_tag_end(xml, range.start)?;
            edits.push((at..at, r#" editAs="twoCell""#.to_owned()));
            edits.push((ext.range(), format!(
                "<{p}to><{p}col>{c2}</{p}col><{p}colOff>0</{p}colOff><{p}row>{r2}</{p}row><{p}rowOff>0</{p}rowOff></{p}to>"
            )));
        }
        ChartPlacement::CellFit => {
            // 同跨度平移保留原始 EMU 偏移。部分小图两个角都落在同一单元格内。
            let (from, to) = match (cell_marker(node, "from"), cell_marker(node, "to")) {
                (Some((x, dx, y, dy)), Some((u, du, v, dv)))
                    if u.saturating_sub(x).max(1) == c2 - c1 && v.saturating_sub(y).max(1) == r2 - r1 =>
                {
                    ((c1, dx, r1, dy), (c1 + u.saturating_sub(x), du, r1 + v.saturating_sub(y), dv))
                }
                _ => ((c1, 0, r1, 0), (c2, 0, r2, 0)),
            };
            edit_point(xml, node, "from", from, edits)?;
            edit_point(xml, node, "to", to, edits)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ChartLayoutWanted<'a> {
    pub part: &'a str,
    pub anchor: (u32, u32, u32, u32),
    pub placement: crate::charts::ChartPlacement,
    pub lock_aspect: bool,
    pub rotation: i32,
    pub picture_depth: usize,
}

/// Put chart anchors into workbook order without disturbing interleaved pictures, shapes or relationships.
pub(crate) fn write_chart_layout(
    path: &Path,
    drawing: &str,
    original: &[&crate::charts::Chart],
    wanted: &[ChartLayoutWanted<'_>],
) -> Result<()> {
    anyhow::ensure!(original.len() == wanted.len(), "图表关系数量已改变");
    let raw = crate::patch::stage_read_part(path, drawing)
        .with_context(|| format!("缺少绘图部件 {drawing}"))?;
    let xml = crate::xlsx::patch_xml_text(&raw, drawing)?.into_owned();
    let doc = roxmltree::Document::parse(&xml)?;
    let root = doc.root_element();
    let xdr = root.tag_name().namespace().unwrap_or_default();
    let main = xml_scope::drawing_main(xdr).context("绘图部件的命名空间不受支持")?;
    anyhow::ensure!(root.tag_name().name() == "wsDr", "绘图根元素不是 wsDr");
    let spans = drawing_items(root);
    let chart_spans: Vec<_> = spans
        .iter()
        .filter_map(|&(item, ch)| ch.then_some(item))
        .collect();
    anyhow::ensure!(chart_spans.len() == original.len(), "图表锚点数量与关系不一致");
    let count = spans.len() - chart_spans.len();
    if original.iter().zip(wanted).all(|(a, w)| {
        a.part == w.part
            && a.anchor_matches_layout(w.anchor, w.placement)
            && a.lock_aspect == w.lock_aspect
            && a.rotation == w.rotation
            && a.picture_depth == w.picture_depth.min(count)
    }) {
        return Ok(());
    }
    let mut order = Vec::with_capacity(spans.len());
    let mut pi = 0;
    for &(item, chart) in &spans {
        if !chart {
            order.push((pi, 1, xml[item.range()].to_owned()));
            pi += 1;
        }
    }
    for w in wanted {
        let src = original
            .iter()
            .position(|ch| ch.part == w.part)
            .context("图表关系已改变")?;
        let item = chart_spans[src];
        let mut edits = Vec::new();
        for node in chart_anchors(item, xdr) {
            if !original[src].anchor_matches_layout(w.anchor, w.placement) {
                edit_chart_geometry(&xml, node, w.anchor, w.placement, &mut edits)?;
            }
            for frame in chart_frames(node) {
                if original[src].rotation != w.rotation {
                    let xfrm = child(frame, "xfrm").context("图表框架缺少变换节点")?;
                    xml_scope::set_number(&xml, xfrm, "rot", i64::from(w.rotation), &mut edits)?;
                }
                if original[src].lock_aspect != w.lock_aspect {
                    edit_frame_lock(&xml, frame, main, w.lock_aspect, &mut edits)?;
                }
            }
        }
        let fragment = xml_scope::edited_fragment(&xml, item.range(), edits)?;
        order.push((w.picture_depth.min(count), 0, fragment));
    }
    order.sort_by_key(|entry| (entry.0, entry.1));
    let mut out = String::with_capacity(xml.len());
    let mut cursor = 0;
    for ((item, _), (_, _, block)) in spans.into_iter().zip(order) {
        out.push_str(&xml[cursor..item.range().start]);
        out.push_str(&block);
        cursor = item.range().end;
    }
    out.push_str(&xml[cursor..]);
    roxmltree::Document::parse(&out).context("图表布局写回后的 XML 无效")?;
    crate::patch::append_entry(path, drawing, out.as_bytes())?;
    Ok(())
}

pub fn write_anchor(
    path: &Path,
    drawing_part: &str,
    ordinal: usize,
    anchor: (u32, u32, u32, u32),
) -> Result<()> {
    let xml = read_part_utf8(path, drawing_part)?;
    let edited = rewrite_anchor_xml(&xml, ordinal, anchor);
    if edited != xml {
        crate::patch::append_entry(path, drawing_part, edited.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod anchor_tests {
    use super::*;

    #[test]
    fn chart_lock_and_cell_fit_use_visible_namespaces_on_save_and_reopen() {
        use crate::charts::ChartPlacement;
        use crate::xml_scope::{DRAWING, XDR};
        let dir = tempfile::tempdir().unwrap();
        let part = "xl/drawings/drawing1.xml";
        let mut wb = crate::model::Workbook::new_blank();
        let mut chart = chart_from_selection(&wb.sheets[0], "Sheet1", (0, 0, 2, 1), "Sales", ChartKind::Column);
        chart.placement = ChartPlacement::default_free();
        chart.lock_aspect = false;
        wb.sheets[0].charts.push(chart);
        wb.sheets[0].charts_dirty = true;
        for mode in ["standard", "default-local", "d", "shadow"] {
            let source = dir.path().join(format!("{mode}.xlsx"));
            let locked = dir.path().join(format!("{mode}-lock.xlsx"));
            let fitted = dir.path().join(format!("{mode}-fit.xlsx"));
            crate::xlsx::save(&source, &wb).unwrap();
            let mut xml = read_part_utf8(&source, part).unwrap();
            if mode == "default-local" {
                let a = format!(r#"xmlns:a="{DRAWING}""#);
                xml = xml.replace("xmlns:xdr=", "xmlns=").replace("xdr:", "")
                    .replace(&a, "")
                    .replace("<a:graphic>", &format!("<a:graphic {a}>"))
                    .replace("<xfrm>", &format!("<xfrm {a}>"));
            } else if mode != "standard" {
                xml = xml.replace("xmlns:xdr=", "xmlns:d=").replace("xdr:", "d:");
                if mode == "shadow" {
                    xml = xml.replace("<d:cNvGraphicFramePr/>",
                        r#"<d:cNvGraphicFramePr xmlns:a='urn:other'><a:graphicFrameLocks noChangeAspect='1'/></d:cNvGraphicFramePr>"#);
                }
            }
            roxmltree::Document::parse(&xml).unwrap();
            crate::patch::append_entry(&source, part, xml.as_bytes()).unwrap();
            let mut book = crate::xlsx::load(&source).unwrap();
            let ch = &mut book.sheets[0].charts[0];
            assert!(!ch.lock_aspect && ch.placement.is_free());
            ch.lock_aspect = true;
            ch.rotation = 600_000;
            book.sheets[0].charts_dirty = true;
            book.dirty = true;
            crate::xlsx::save(&locked, &book).unwrap();
            let xml = read_part_utf8(&locked, part).unwrap();
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let lock = doc.descendants().find(|n| n.has_tag_name((DRAWING, "graphicFrameLocks"))).unwrap();
            assert_eq!(lock.attribute("noChangeAspect"), Some("1"));
            assert!(lock.parent().unwrap().has_tag_name((XDR, "cNvGraphicFramePr")));
            let mut book = crate::xlsx::load(&locked).unwrap();
            let mut ch = book.sheets[0].charts[0].clone();
            assert!(ch.lock_aspect);
            assert_eq!(ch.rotation, 600_000);
            let original_part = ch.part.clone();
            assert!(ch.switch_to_cell_fit_on_sheet(&book.sheets[0]));
            let expected = ch.anchor;
            ch.lock_aspect = false;
            book.sheets[0].charts[0] = ch;
            book.sheets[0].charts_dirty = true;
            book.dirty = true;
            crate::xlsx::save(&fitted, &book).unwrap();
            let xml = read_part_utf8(&fitted, part).unwrap();
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let node = doc.root_element().first_element_child().unwrap();
            assert!(node.has_tag_name((XDR, "twoCellAnchor")));
            for name in ["from", "to"] {
                let point = child(node, name).unwrap();
                assert!(child(point, "col").is_some() && child(point, "row").is_some());
            }
            if mode == "shadow" {
                assert!(xml.contains("<a:graphicFrameLocks noChangeAspect='1'/>"));
            }
            let saved = crate::xlsx::load(&fitted).unwrap();
            let ch = &saved.sheets[0].charts[0];
            assert!(!ch.lock_aspect && !ch.placement.is_free());
            assert_eq!((ch.anchor, &ch.part), (expected, &original_part));
        }
    }

    #[test]
    fn frame_lock_updates_unqualified_value_and_keeps_extension_spelling() {
        use crate::xml_scope::{DRAWING, XDR};
        let chart = Chart { placement: crate::charts::ChartPlacement::default_free(), ..Chart::default() };
        let one = anchor_xml(&chart, "rId9", 3).replace("<xdr:cNvGraphicFramePr/>",
            "<xdr:cNvGraphicFramePr><a:graphicFrameLocks v:noChangeAspect='0' noChangeAspect='1'/></xdr:cNvGraphicFramePr>");
        let xml = format!(r#"<xdr:wsDr xmlns:xdr="{XDR}" xmlns:a="{DRAWING}" xmlns:v="urn:vendor">{one}</xdr:wsDr>"#);
        assert_eq!(chart_frame_layouts(&xml), vec![(0, 0, true)]);
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let frame = doc.descendants().find(|n| n.has_tag_name((XDR, "graphicFrame"))).unwrap();
        let mut edits = vec![];
        edit_frame_lock(&xml, frame, DRAWING, false, &mut edits).unwrap();
        let saved = xml_scope::edited_fragment(&xml, 0..xml.len(), edits).unwrap();
        assert!(saved.contains("v:noChangeAspect='0' noChangeAspect='0'"));
        assert_eq!(chart_frame_layouts(&saved), vec![(0, 0, false)]);
    }

    #[test]
    fn chart_alias_lock_and_alternate_anchors_keep_local_bindings() {
        use crate::xml_scope::{DRAWING, XDR};
        let chart = Chart { placement: crate::charts::ChartPlacement::default_free(), ..Chart::default() };
        let one = anchor_xml(&chart, "rId9", 3).replace("xdr:", "d:").replace("a:", "m:")
            .replace("<d:cNvGraphicFramePr/>",
                "<d:cNvGraphicFramePr><m:graphicFrameLocks noChangeAspect='true'/></d:cNvGraphicFramePr>")
            .replace("<d:from>", &format!("<d:from xmlns:d = '{XDR}'>"));
        let xml = format!(r#"<d:wsDr xmlns:d="{XDR}" xmlns:m="{DRAWING}" xmlns:k="{MC}"><k:AlternateContent><k:Choice Requires="m">{one}</k:Choice><k:Fallback>{one}</k:Fallback></k:AlternateContent></d:wsDr>"#);
        assert_eq!(chart_frame_layouts(&xml), vec![(0, 0, true)]);
        let result = rewrite_anchor_xml(&xml, 0, (1, 2, 4, 5));
        let doc = roxmltree::Document::parse(&result).unwrap();
        assert_eq!(doc.descendants().filter(|n| n.has_tag_name((XDR, "twoCellAnchor"))).count(), 2);
        assert_eq!(result.matches("<d:from xmlns:d = '").count(), 2);
        assert_eq!(chart_frame_layouts(&result), vec![(0, 0, true)]);
        assert_eq!(crate::charts::parse_drawing_anchors(&result), vec![((1, 2, 4, 5), "rId9".to_owned())]);
        let inserted = append_anchor_to_wsdr(&format!(r#"<a:wsDr xmlns:a="{XDR}"/>"#), &anchor_xml(&chart, "rId2", 1)).unwrap();
        let doc = roxmltree::Document::parse(&inserted).unwrap();
        assert!(doc.descendants().any(|n| n.has_tag_name((DRAWING, "graphic"))));
        assert!(doc.descendants().any(|n| n.has_tag_name((XDR, "graphicFrame"))));
    }

    #[test]
    fn compact_chart_anchors_survive_creation_and_resize() {
        let chart = Chart { anchor: (2, 1, 6, 3), ..Chart::default() };
        let xml = anchor_xml(&chart, "rId1", 2);
        let stored = |xml: &str| crate::charts::parse_drawing_anchors(xml)[0].0;
        assert_eq!(stored(&xml), chart.anchor);
        let one_cell = (2, 1, 3, 2);
        assert_eq!(stored(&rewrite_anchor_xml(&xml, 0, one_cell)), one_cell);
    }

    #[test]
    fn a_chart_that_only_moved_keeps_its_offsets_and_declarations() {
        let chart = Chart { anchor: (2, 1, 6, 3), ..Chart::default() };
        let xml = anchor_xml(&chart, "rId1", 2)
            .replace("<xdr:rowOff>0<", "<xdr:rowOff>3175<")
            .replacen("CellAnchor", "CellAnchor xmlns:xdr=\"urn:drawing\" xmlns:a=\"urn:main\"", 1);
        let moved = rewrite_anchor_xml(&xml, 0, (4, 2, 8, 4));
        assert_eq!(moved.matches("<xdr:rowOff>3175<").count(), 2);
        assert_eq!(crate::charts::parse_drawing_anchors(&moved)[0].0, (4, 2, 8, 4));
        // A new size follows the cells, and the drawing around it may lack the prefixes.
        let resized = rewrite_anchor_xml(&moved, 0, (4, 2, 12, 4));
        assert_eq!(resized.matches("<xdr:rowOff>0<").count(), 2);
        roxmltree::Document::parse(&format!("<wsDr>{resized}</wsDr>")).unwrap();
    }

    #[test]
    fn resized_charts_and_redrawn_shapes_keep_how_they_follow_cells() {
        let chart = Chart { anchor: (2, 1, 6, 3), ..Chart::default() };
        let fixed = anchor_xml(&chart, "rId1", 2).replace("editAs=\"twoCell\"", "editAs=\"absolute\"");
        let resized = rewrite_anchor_xml(&fixed, 0, (2, 1, 12, 5));
        assert_eq!(crate::charts::parse_drawing_anchors(&resized)[0].0, (2, 1, 12, 5));
        assert!(resized.contains("editAs=\"absolute\""), "{resized}");

        let mut shape = crate::textbox::TextBox { id: 2, name: "说明".into(), ..Default::default() };
        let drawing = crate::textbox::new_drawing_xml(std::slice::from_ref(&shape))
            .replace("editAs=\"oneCell\"", "editAs=\"absolute\"");
        shape.edit_as = crate::textbox::AnchorEditAs::Absolute;
        shape.rot_deg = 30.0;
        let redrawn = crate::textbox::rewrite_drawing(&drawing, &[shape]);
        assert!(redrawn.contains("rot=") && redrawn.contains("editAs=\"absolute\""), "{redrawn}");
    }

    #[test]
    fn moving_the_second_native_chart_preserves_its_relationship() {
        let sheet = crate::model::Sheet::new("Data");
        let chart = chart_from_selection(&sheet, "Data", (0, 0, 2, 1), "Sales", ChartKind::Column);
        let first = anchor_xml(&chart, "rId1", 2);
        let second = anchor_xml(&chart, "rId7", 3);
        let xml = format!("<xdr:wsDr xmlns:xdr=\"urn:drawing\">{first}{second}</xdr:wsDr>");
        let moved = (2, 1, 12, 8);
        let after = rewrite_anchor_xml(&xml, 1, moved);
        assert!(after.contains(&first));
        let anchors = crate::charts::parse_drawing_anchors(&after);
        assert_eq!(anchors[1], (moved, "rId7".to_owned()));
    }

    #[test]
    fn rewrites_chart_anchor_and_keeps_rid() {
        let xml = r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing"><xdr:oneCellAnchor><xdr:from><xdr:col>4</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:ext cx="1" cy="1"/><xdr:graphicFrame><xdr:nvGraphicFramePr><xdr:cNvPr id="2" name="图表 1"/></xdr:nvGraphicFramePr><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart r:id="rId7"/></a:graphicData></a:graphic></xdr:graphicFrame><xdr:clientData/></xdr:oneCellAnchor></xdr:wsDr>"#;
        let out = rewrite_anchor_xml(xml, 0, (2, 3, 10, 7));
        assert!(out.contains("<xdr:twoCellAnchor"));
        assert!(out.contains("<xdr:col>3</xdr:col>"), "{out}");
        assert!(out.contains("<xdr:col>7</xdr:col>"));
        assert!(out.contains("<xdr:row>2</xdr:row>"));
        assert!(out.contains("<xdr:row>10</xdr:row>"));
        assert!(out.contains("r:id=\"rId7\""));
        assert!(out.contains("name=\"图表 1\""));
        assert!(!out.contains("<xdr:oneCellAnchor"));
    }

    #[test]
    fn leaves_other_anchors_alone() {
        let one = r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing"><xdr:oneCellAnchor><xdr:graphicFrame><a:graphic><a:graphicData><c:chart r:id="rId1"/></a:graphicData></a:graphic></xdr:graphicFrame></xdr:oneCellAnchor><xdr:oneCellAnchor><xdr:graphicFrame><a:graphic><a:graphicData><c:chart r:id="rId2"/></a:graphicData></a:graphic></xdr:graphicFrame></xdr:oneCellAnchor></xdr:wsDr>"#;
        let out = rewrite_anchor_xml(one, 1, (0, 0, 5, 5));
        assert_eq!(out.matches("<xdr:oneCellAnchor").count(), 1);
        assert_eq!(out.matches("<xdr:twoCellAnchor").count(), 1);
        assert!(out.contains("rId1"));
        assert!(out.contains("rId2"));
    }
}

#[cfg(test)]
mod series_reference_tests {
    use super::*;

    #[test]
    fn writeback_patches_each_series_field_once_and_preserves_other_xml() {
        let xml = r#"<c:chartSpace xmlns:c="urn:chart" xmlns:e="urn:extension"><c:chart>
<c:title>Data!A1</c:title><c:plotArea><c:lineChart>
<c:ser><c:tx><c:strRef><c:f>Data!A10</c:f></c:strRef></c:tx>
<c:val><c:numRef><c:f>Data!A1</c:f><c:numCache>Data!A1</c:numCache></c:numRef></c:val>
<c:extLst><e:f>Data!A1</e:f></c:extLst></c:ser>
<c:ser><c:val><c:numRef><c:f>Data!A2</c:f></c:numRef></c:val></c:ser>
<c:ser><c:val><c:numRef><c:f><![CDATA[Da]]>ta!A1<!--keep--></c:f></c:numRef></c:val></c:ser>
</c:lineChart></c:plotArea></c:chart></c:chartSpace>"#;
        let series = ["Data!A2", "Data!A3", "'R&D'!B1"];
        let out = series_refs_xml(xml, |index, field, _| (field == "val").then_some(series[index]))
            .unwrap().unwrap();
        let expected = xml.replace("<c:f>Data!A2</c:f>", "<c:f>Data!A3</c:f>")
            .replace("<c:f>Data!A1</c:f>", "<c:f>Data!A2</c:f>")
            .replace("<![CDATA[Da]]>ta!A1<!--keep-->", "'R&amp;D'!B1<!--keep-->");
        assert_eq!(out, expected);
        assert!(roxmltree::Document::parse(&out).is_ok());
    }

    #[test]
    fn chartex_only_changes_the_dimension_formulas_exposed_by_the_model() {
        let xml = r#"<cx:chartSpace xmlns:cx="urn:cx"><cx:chartData><cx:data>
<cx:strDim><cx:f>_xlchart.v1.private</cx:f></cx:strDim>
<cx:strDim><cx:f dir="col">S!A1</cx:f></cx:strDim>
<cx:strDim><cx:f>S!A10</cx:f></cx:strDim>
<cx:numDim><cx:f>S!B1</cx:f></cx:numDim>
</cx:data></cx:chartData></cx:chartSpace>"#;
        let out = series_refs_xml(xml, |_, field, _| match field {
            "strDim" => Some("S!C1"), "numDim" => Some("S!D1"), _ => None
        }).unwrap().unwrap();
        assert_eq!(out, xml.replace(">S!A1<", ">S!C1<").replace(">S!B1<", ">S!D1<"));
    }

    #[test]
    fn h4_series_refs_xml_maps_by_c_order_not_document_order() {
        let xml = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart><c:plotArea><c:barChart>
<c:ser><c:idx val="1"/><c:order val="1"/><c:val><c:numRef><c:f>Data!$C$2:$C$5</c:f></c:numRef></c:val></c:ser>
<c:ser><c:idx val="0"/><c:order val="0"/><c:val><c:numRef><c:f>Data!$B$2:$B$5</c:f></c:numRef></c:val></c:ser>
</c:barChart></c:plotArea></c:chart></c:chartSpace>"#;
        let parsed = crate::charts::parse_chart(xml).unwrap();
        assert_eq!(parsed.series[0].val_ref, "Data!$B$2:$B$5");
        assert_eq!(parsed.series[1].val_ref, "Data!$C$2:$C$5");

        let next = ["Data!$B$3:$B$6", "Data!$C$3:$C$6"];
        let out = series_refs_xml(xml, |logical_idx, field, _| {
            (field == "val").then_some(next[logical_idx])
        })
        .unwrap()
        .unwrap();
        let reparsed = crate::charts::parse_chart(&out).unwrap();
        assert_eq!(reparsed.series[0].val_ref, "Data!$B$3:$B$6");
        assert_eq!(reparsed.series[1].val_ref, "Data!$C$3:$C$6");
        assert!(
            out.contains(r#"<c:order val="1"/><c:val><c:numRef><c:f>Data!$C$3:$C$6</c:f>"#),
            "order=1 node must receive logical series[1]: {out}"
        );
        assert!(
            out.contains(r#"<c:order val="0"/><c:val><c:numRef><c:f>Data!$B$3:$B$6</c:f>"#),
            "order=0 node must receive logical series[0]: {out}"
        );
    }

    #[test]
    fn h4_series_hidden_by_the_chart_filter_keep_their_place() {
        let xml = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:c15="http://schemas.microsoft.com/office/drawing/2012/chart"><c:chart><c:plotArea><c:barChart><c:ser><c:idx val="0"/><c:order val="0"/><c:val><c:numRef><c:f>D!$A$1</c:f></c:numRef></c:val></c:ser><c:ser><c:idx val="2"/><c:order val="2"/><c:val><c:numRef><c:f>D!$C$1</c:f></c:numRef></c:val></c:ser><c:extLst><c:ext uri="{02D57815-91ED-43cb-92C2-25804820EDAC}"><c15:filteredBarSeries><c15:ser><c:idx val="1"/><c:order val="1"/><c:val><c:numRef><c:f>D!$B$1</c:f></c:numRef></c:val></c15:ser></c15:filteredBarSeries></c:ext></c:extLst></c:barChart></c:plotArea></c:chart></c:chartSpace>"#;
        let refs = ["D!$A$9", "D!$B$9", "D!$C$9"];
        let out = series_refs_xml_inner(xml, |i, _, _, _| refs.get(i).copied().map(std::borrow::Cow::Borrowed), None, true, false, &[], false)
            .unwrap()
            .unwrap();
        assert_eq!(out, xml.replace("$1<", "$9<"));
    }

    #[test]
    fn m6_cache_leaves_out_hidden_rows_unless_the_chart_plots_them() {
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].name = "D".into();
        for r in 0..3 {
            wb.sheets[0].set(r, 0, crate::model::Cell { value: crate::model::Value::Number(f64::from(r + 1)), formula: None });
        }
        wb.sheets[0].hidden_rows.insert(1);
        for (flag, want) in [("1", "<c:ptCount val=\"2\"/>"), ("0", "<c:ptCount val=\"3\"/>")] {
            let xml = format!(r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart><c:plotArea><c:barChart><c:ser><c:val><c:numRef><c:f>D!$A$1:$A$3</c:f><c:numCache><c:ptCount val="1"/></c:numCache></c:numRef></c:val></c:ser></c:barChart></c:plotArea><c:plotVisOnly val="{flag}"/></c:chart></c:chartSpace>"#);
            let out = series_refs_xml_inner(&xml, |_, _, _, _| None, Some((&wb, "D")), false, true, &["D"], false)
                .unwrap()
                .unwrap();
            assert!(out.contains(want), "{flag}: {out}");
        }
    }

    #[test]
    fn m6_typed_title_replaces_the_linked_one() {
        let mut ch = Chart { title: "Old".into(), title_ref: "D!$A$1".into(), ..Default::default() };
        ch.x_axis.title_ref = "D!$B$1".into();
        let before = ch.titles();
        ch.title = "Typed".into();
        ch.unlink_edited_titles(&before);
        assert_eq!((ch.title_ref.as_str(), ch.x_axis.title_ref.as_str()), ("", "D!$B$1"));
        assert!(title_xml(&ch.title, &ch.title_ref).contains("<a:t>Typed</a:t>"));
        // Removing a title also removes the link that would bring it back.
        let before = ch.titles();
        ch.title.clear();
        ch.unlink_edited_titles(&before);
        assert!(title_xml(&ch.title, &ch.title_ref).is_empty());
    }

    #[test]
    fn h26_normalize_pivot_source_handles_quoted_and_unquoted_empty_brackets() {
        let mut ch1 = Chart {
            kind: ChartKind::Column,
            pivot_source: "[]Sheet1!PivotTable1".into(),
            ..Default::default()
        };
        let xml1 = chart_xml_for_test(&ch1);
        assert!(xml1.contains("<c:name>[0]Sheet1!PivotTable1</c:name>"), "{xml1}");

        ch1.pivot_source = "'[]My Sheet'!PivotTable1".into();
        let xml2 = chart_xml_for_test(&ch1);
        assert!(xml2.contains("<c:name>'[0]My Sheet'!PivotTable1</c:name>"), "{xml2}");
    }

    #[test]
    fn m1_delete_chart_cleans_chart_rels_unreferenced_style_colors_and_content_types() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m1_chart_cleanup.xlsx");
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::Text("A".into()), formula: None });
        wb.sheets[0].set(0, 1, crate::model::Cell { value: crate::model::Value::Number(10.0), formula: None });
        let mut ch1 = chart_from_selection(&wb.sheets[0], "Sheet1", (0, 0, 0, 1), "C1", ChartKind::Column);
        ch1.anchor = (1, 1, 8, 5);
        let mut ch2 = chart_from_selection(&wb.sheets[0], "Sheet1", (0, 0, 0, 1), "C2", ChartKind::Line);
        ch2.anchor = (10, 1, 17, 5);
        wb.sheets[0].charts.push(ch1);
        wb.sheets[0].charts.push(ch2);
        wb.sheets[0].charts_dirty = true;
        crate::xlsx::save(&path, &wb).unwrap();

        let loaded = crate::xlsx::load(&path).unwrap();
        let drawing = loaded.sheets[0].charts[0].drawing.clone();
        let part1 = loaded.sheets[0].charts[0].part.clone();
        let part2 = loaded.sheets[0].charts[1].part.clone();
        let f1 = part1.rsplit('/').next().unwrap();
        let f2 = part2.rsplit('/').next().unwrap();
        let rels1 = format!("xl/charts/_rels/{f1}.rels");
        let rels2 = format!("xl/charts/_rels/{f2}.rels");
        let rels1_xml = r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/office/2011/relationships/chartStyle" Target="style1.xml"/><Relationship Id="rId2" Type="http://schemas.microsoft.com/office/2011/relationships/chartColorStyle" Target="colors1.xml"/><Relationship Id="rId3" Type="http://schemas.microsoft.com/office/2011/relationships/chartStyle" Target="styleShared.xml"/></Relationships>"#;
        let rels2_xml = r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.microsoft.com/office/2011/relationships/chartStyle" Target="styleShared.xml"/></Relationships>"#;
        let ct = String::from_utf8(crate::fixups::read_part(&path, "[Content_Types].xml").unwrap()).unwrap();
        let ct_ext = ct.replace(
            "</Types>",
            r#"<Override PartName="/xl/charts/style1.xml" ContentType="application/vnd.ms-office.chartstyle+xml"/><Override PartName="/xl/charts/colors1.xml" ContentType="application/vnd.ms-office.chartcolorstyle+xml"/><Override PartName="/xl/charts/styleShared.xml" ContentType="application/vnd.ms-office.chartstyle+xml"/></Types>"#,
        );
        crate::patch::append_entries(
            &path,
            &[
                (rels1.clone(), rels1_xml.as_bytes().to_vec()),
                (rels2.clone(), rels2_xml.as_bytes().to_vec()),
                ("xl/charts/style1.xml".into(), b"<cs:chartStyle/>".to_vec()),
                ("xl/charts/colors1.xml".into(), b"<cs:colorStyle/>".to_vec()),
                ("xl/charts/styleShared.xml".into(), b"<cs:chartStyle/>".to_vec()),
                ("[Content_Types].xml".into(), ct_ext.into_bytes()),
            ],
        )
        .unwrap();

        delete_chart(&path, &drawing, &part1).unwrap();

        assert!(crate::fixups::read_part(&path, &part1).is_none());
        assert!(crate::fixups::read_part(&path, &rels1).is_none());
        assert!(crate::fixups::read_part(&path, "xl/charts/style1.xml").is_none());
        assert!(crate::fixups::read_part(&path, "xl/charts/colors1.xml").is_none());
        // Shared style and surviving chart2 must remain intact.
        assert!(crate::fixups::read_part(&path, &part2).is_some());
        assert!(crate::fixups::read_part(&path, &rels2).is_some());
        assert!(crate::fixups::read_part(&path, "xl/charts/styleShared.xml").is_some());

        let ct_after = String::from_utf8(crate::fixups::read_part(&path, "[Content_Types].xml").unwrap()).unwrap();
        assert!(!ct_after.contains("/xl/charts/style1.xml"), "{ct_after}");
        assert!(!ct_after.contains("/xl/charts/colors1.xml"), "{ct_after}");
        assert!(ct_after.contains("/xl/charts/styleShared.xml"), "{ct_after}");
    }

    #[test]
    fn m6_dynamic_chart_and_axis_titles_shift_rename_and_persist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m6_dynamic_titles.xlsx");
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::Text("TitleCell".into()), formula: None });
        wb.sheets[0].set(0, 1, crate::model::Cell { value: crate::model::Value::Text("YAxisCell".into()), formula: None });
        wb.sheets[0].set(1, 0, crate::model::Cell { value: crate::model::Value::Text("Jan".into()), formula: None });
        wb.sheets[0].set(1, 1, crate::model::Cell { value: crate::model::Value::Number(10.0), formula: None });
        let mut ch = Chart {
            kind: ChartKind::Column,
            title_ref: "Data!$A$1".into(),
            anchor: (2, 3, 12, 8),
            series: vec![crate::charts::Series {
                cat_ref: "Data!$A$2:$A$2".into(),
                val_ref: "Data!$B$2:$B$2".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        ch.y_axis.title_ref = "Data!$B$1".into();
        wb.sheets[0].charts.push(ch);
        wb.sheets[0].charts_dirty = true;
        crate::xlsx::save(&path, &wb).unwrap();

        let mut loaded = crate::xlsx::load(&path).unwrap();
        assert_eq!(loaded.sheets[0].charts[0].title_ref, "Data!$A$1");
        assert_eq!(loaded.sheets[0].charts[0].y_axis.title_ref, "Data!$B$1");
        let chart_part = loaded.sheets[0].charts[0].part.clone();

        // Insert 2 rows at top (row 0) and rename sheet "Data" -> "Sales Q1".
        crate::structural::apply_structural_wb(
            &mut loaded,
            0,
            &crate::structural::Structural::InsertRows { at: 0, n: 2 },
        );
        let _ = crate::sheet_ops::rename_with_history(&mut loaded, 0, "Sales Q1").unwrap();
        assert_eq!(loaded.sheets[0].charts[0].title_ref, "'Sales Q1'!$A$3");
        assert_eq!(loaded.sheets[0].charts[0].y_axis.title_ref, "'Sales Q1'!$B$3");
        crate::xlsx::save(&path, &loaded).unwrap();

        let saved_xml = String::from_utf8(crate::fixups::read_part(&path, &chart_part).unwrap()).unwrap();
        assert!(saved_xml.contains("'Sales Q1'!$A$3"), "{saved_xml}");
        assert!(saved_xml.contains("'Sales Q1'!$B$3"), "{saved_xml}");
        let reopened = crate::xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheets[0].charts[0].title_ref, "'Sales Q1'!$A$3");
        assert_eq!(reopened.sheets[0].charts[0].y_axis.title_ref, "'Sales Q1'!$B$3");
    }

    #[test]
    fn m6_chartex_patches_all_dims_and_txdata_formulas() {
        let cx_xml = r#"<cx:chartSpace xmlns:cx="http://schemas.microsoft.com/office/drawing/2014/chartex">
<cx:chartData>
  <cx:data id="0">
    <cx:strDim type="cat"><cx:f>Data!$A$2:$A$4</cx:f><cx:lvl ptCount="1"><cx:pt idx="0">Old</cx:pt></cx:lvl></cx:strDim>
    <cx:strDim type="colorStr"><cx:f>Data!$C$2:$C$4</cx:f></cx:strDim>
    <cx:numDim type="val"><cx:f>Data!$B$2:$B$4</cx:f></cx:numDim>
  </cx:data>
  <cx:data id="1">
    <cx:strDim type="cat"><cx:f>Data!$A$2:$A$4</cx:f></cx:strDim>
    <cx:numDim type="val"><cx:f>Data!$D$2:$D$4</cx:f></cx:numDim>
  </cx:data>
</cx:chartData>
<cx:chart>
  <cx:title><cx:tx><cx:txData><cx:f>Data!$A$1</cx:f><cx:v>OldTitle</cx:v></cx:txData></cx:tx></cx:title>
  <cx:plotArea>
    <cx:plotAreaRegion>
      <cx:series layoutId="waterfall">
        <cx:tx><cx:txData><cx:f>Data!$B$1</cx:f></cx:txData></cx:tx>
        <cx:dataId val="0"/>
      </cx:series>
      <cx:series layoutId="waterfall">
        <cx:tx><cx:txData><cx:f>Data!$D$1</cx:f></cx:txData></cx:tx>
        <cx:dataId val="1"/>
      </cx:series>
    </cx:plotAreaRegion>
    <cx:axis id="1"><cx:title><cx:tx><cx:txData><cx:f>Data!$E$1</cx:f></cx:txData></cx:tx></cx:title></cx:axis>
  </cx:plotArea>
</cx:chart>
</cx:chartSpace>"#;
        let ch = crate::charts::parse_chartex(cx_xml).unwrap();
        assert!(ch.is_chartex);
        assert_eq!(ch.title_ref, "Data!$A$1");
        assert_eq!(ch.series.len(), 2);
        assert_eq!(ch.series[0].name_ref, "Data!$B$1");
        assert_eq!(ch.series[0].cat_ref, "Data!$A$2:$A$4");
        assert_eq!(ch.series[0].val_ref, "Data!$B$2:$B$4");
        assert_eq!(ch.series[1].name_ref, "Data!$D$1");
        assert_eq!(ch.series[1].val_ref, "Data!$D$2:$D$4");
        assert!(ch.extra_refs.iter().any(|r| r == "Data!$C$2:$C$4"));

        // Rename Data -> Rev across all refs in ChartEx.
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets[0].charts.push(ch);
        let _ = crate::sheet_ops::rename_with_history(&mut wb, 0, "Rev").unwrap();
        let renamed = &wb.sheets[0].charts[0];
        let patched = series_refs_xml_inner(
            cx_xml,
            chart_field_target(renamed),
            None,
            true,
            false,
            &[],
            false,
        )
        .unwrap()
        .unwrap();
        assert!(!patched.contains("Data!"), "EVERY <cx:f> must be updated: {patched}");
        assert!(!patched.contains("<cx:lvl"), "stale <cx:lvl> cache must be stripped: {patched}");
        assert!(!patched.contains("<cx:v>OldTitle</cx:v>"), "stale <cx:v> title cache must be stripped: {patched}");
        assert!(patched.contains("'Rev'!$A$1"), "{patched}");
        assert!(patched.contains("'Rev'!$B$1"), "{patched}");
        assert!(patched.contains("'Rev'!$D$1"), "{patched}");
        assert!(patched.contains("'Rev'!$E$1"), "{patched}");
        assert!(patched.contains("'Rev'!$A$2:$A$4"), "{patched}");
        assert!(patched.contains("'Rev'!$B$2:$B$4"), "{patched}");
        assert!(patched.contains("'Rev'!$C$2:$C$4"), "{patched}");
        assert!(patched.contains("'Rev'!$D$2:$D$4"), "{patched}");
    }

    #[test]
    fn m6_chart_cache_refreshes_on_linked_data_edit_and_strips_on_invalid_ref() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m6_cache_refresh.xlsx");
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::Text("Cat".into()), formula: None });
        wb.sheets[0].set(0, 1, crate::model::Cell { value: crate::model::Value::Text("Val".into()), formula: None });
        for (i, (k, v)) in [("A", 10.0), ("B", 20.0), ("C", 30.0)].into_iter().enumerate() {
            let r = (i + 1) as u32;
            wb.sheets[0].set(r, 0, crate::model::Cell { value: crate::model::Value::Text(k.into()), formula: None });
            wb.sheets[0].set(r, 1, crate::model::Cell { value: crate::model::Value::Number(v), formula: None });
        }
        let ch = chart_from_selection(&wb.sheets[0], "Sheet1", (0, 0, 3, 1), "Sales", ChartKind::Column);
        wb.sheets[0].charts.push(ch);
        wb.sheets[0].charts_dirty = true;
        crate::xlsx::save(&path, &wb).unwrap();

        // Reload -> chart is clean (content_dirty == false). Edit cell values in Sheet1 (simulating sort/edit).
        let mut loaded = crate::xlsx::load(&path).unwrap();
        let chart_part = loaded.sheets[0].charts[0].part.clone();
        assert!(!loaded.sheets[0].charts[0].content_dirty);
        loaded.sheets[0].set(1, 0, crate::model::Cell { value: crate::model::Value::Text("C".into()), formula: None });
        loaded.sheets[0].set(1, 1, crate::model::Cell { value: crate::model::Value::Number(300.0), formula: None });
        loaded.sheets[0].set(2, 1, crate::model::Cell { value: crate::model::Value::Number(200.0), formula: None });
        loaded.sheets[0].set(3, 1, crate::model::Cell { value: crate::model::Value::Number(100.0), formula: None });
        crate::xlsx::save(&path, &loaded).unwrap();

        let saved_xml = String::from_utf8(crate::fixups::read_part(&path, &chart_part).unwrap()).unwrap();
        assert!(saved_xml.contains("<c:v>300</c:v>"), "numCache must refresh to live values: {saved_xml}");
        assert!(!saved_xml.contains("<c:v>10</c:v>"), "stale numCache point must not survive: {saved_xml}");

        // Invalid ref (#REF!) must cleanly strip stale <c:numCache> / <c:strCache>.
        let stripped = series_refs_xml_inner(
            &saved_xml,
            |_, field, _, _| (field == "val").then_some("#REF!".into()),
            Some((&loaded, "Sheet1")),
            true,
            false,
            &[],
            false,
        )
        .unwrap()
        .unwrap();
        assert!(stripped.contains("<c:f>#REF!</c:f>"));
        assert!(!stripped.contains("<c:numCache"), "stale numCache must be stripped on #REF!: {stripped}");
    }

    #[test]
    fn m10_date1904_chart_xml_emits_date1904_and_formats_categories() {
        let mut ch = Chart {
            kind: ChartKind::Column,
            title: "Dates".into(),
            pivot_source: "[0]Sheet1!PT1".into(),
            series: vec![crate::charts::Series {
                cat_ref: "Sheet1!$A$1:$A$2".into(),
                val_ref: "Sheet1!$B$1:$B$2".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let xml_1900 = chart_xml_for_test_in(&ch, crate::model::DateSystem::D1900);
        assert!(!xml_1900.contains("date1904"));

        let xml_1904 = chart_xml_for_test_in(&ch, crate::model::DateSystem::D1904);
        let d_pos = xml_1904
            .find("<c:date1904 val=\"1\"/>")
            .expect("D1904 chartSpace must emit <c:date1904 val=\"1\"/>");
        let ps_pos = xml_1904.find("<c:pivotSource>").unwrap();
        let ch_pos = xml_1904.find("<c:chart>").unwrap();
        assert!(d_pos < ps_pos && ps_pos < ch_pos, "schema order: date1904 < pivotSource < chart");

        // Category cell formatting via format_cell_display respects D1904.
        let mut wb = crate::model::Workbook::new_blank();
        wb.date_system = crate::model::DateSystem::D1904;
        let date_sid = wb.styles.intern(crate::style::CellStyle {
            format: "yyyy-mm-dd".into(),
            ..Default::default()
        });
        wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::Number(0.0), formula: None });
        wb.sheets[0].set(1, 0, crate::model::Cell { value: crate::model::Value::Number(366.0), formula: None });
        wb.sheets[0].styles.insert(crate::model::CellRef { row: 0, col: 0 }, date_sid);
        wb.sheets[0].styles.insert(crate::model::CellRef { row: 1, col: 0 }, date_sid);
        wb.sheets[0].set(0, 1, crate::model::Cell { value: crate::model::Value::Number(10.0), formula: None });
        wb.sheets[0].set(1, 1, crate::model::Cell { value: crate::model::Value::Number(20.0), formula: None });
        refresh_series_from_refs(&wb, "Sheet1", &mut ch).unwrap();
        assert_eq!(ch.series[0].cats, vec!["1904-01-01", "1905-01-01"]);
    }

    #[test]
    fn m6_chartex_interleaved_dims_out_of_order_data_id_cached_only_first_dim_and_shared_data_id() {
        // Exercises all 4 parsed-ChartEx alignment edge cases:
        // (1) out-of-order <cx:data id="10">, unused <cx:data id="20">, <cx:data id="0"> shared by 2 series;
        // (2) interleaved extra <cx:numDim> preceding extra <cx:strDim>;
        // (3) cached-only first <cx:strDim> (has <cx:lvl><cx:pt> without public <cx:f>);
        // (4) axis_idx == 3 has private `_xlchart.v1.*` formula before axis_idx == 4's public formula.
        let cx_xml = r#"<cx:chartSpace xmlns:cx="http://schemas.microsoft.com/office/drawing/2014/chartex">
<cx:chartData>
  <cx:data id="10">
    <cx:numDim type="val"><cx:f>Data!$D$2:$D$4</cx:f></cx:numDim>
    <cx:numDim type="size"><cx:f>Data!$E$2:$E$4</cx:f></cx:numDim>
    <cx:strDim type="cat"><cx:lvl ptCount="1"><cx:pt idx="0">CachedOnly</cx:pt></cx:lvl></cx:strDim>
    <cx:strDim type="colorStr"><cx:f>Data!$F$2:$F$4</cx:f></cx:strDim>
  </cx:data>
  <cx:data id="20">
    <cx:numDim type="val"><cx:f>Data!$G$2:$G$4</cx:f></cx:numDim>
    <cx:strDim type="cat"><cx:f>Data!$H$2:$H$4</cx:f></cx:strDim>
  </cx:data>
  <cx:data id="0">
    <cx:strDim type="cat"><cx:f>Data!$A$2:$A$4</cx:f></cx:strDim>
    <cx:numDim type="val"><cx:f>Data!$B$2:$B$4</cx:f></cx:numDim>
    <cx:strDim type="extraStr"><cx:f>Data!$C$2:$C$4</cx:f></cx:strDim>
  </cx:data>
</cx:chartData>
<cx:chart>
  <cx:plotArea>
    <cx:plotAreaRegion>
      <cx:series layoutId="waterfall"><cx:dataId val="0"/></cx:series>
      <cx:series layoutId="waterfall"><cx:dataId val="10"/></cx:series>
      <cx:series layoutId="waterfall"><cx:dataId val="0"/></cx:series>
    </cx:plotAreaRegion>
    <cx:axis id="0"><cx:title><cx:tx><cx:txData><cx:f>Data!$A$1</cx:f></cx:txData></cx:tx></cx:title></cx:axis>
    <cx:axis id="1"><cx:title><cx:tx><cx:txData><cx:f>Data!$B$1</cx:f></cx:txData></cx:tx></cx:title></cx:axis>
    <cx:axis id="2"><cx:title><cx:tx><cx:txData><cx:f>Data!$C$1</cx:f></cx:txData></cx:tx></cx:title></cx:axis>
    <cx:axis id="3"><cx:title><cx:tx><cx:txData><cx:f>_xlchart.v1.priv</cx:f><cx:v>Priv</cx:v></cx:txData></cx:tx></cx:title></cx:axis>
    <cx:axis id="4"><cx:title><cx:tx><cx:txData><cx:f>Data!$I$1</cx:f></cx:txData></cx:tx></cx:title></cx:axis>
  </cx:plotArea>
</cx:chart>
</cx:chartSpace>"#;

        let ch = crate::charts::parse_chartex(cx_xml).unwrap();
        assert_eq!(ch.series.len(), 3);
        assert_eq!(ch.series[0].cat_ref, "Data!$A$2:$A$4");
        assert_eq!(ch.series[0].val_ref, "Data!$B$2:$B$4");
        assert_eq!(ch.series[1].cat_ref, "");
        assert_eq!(ch.series[1].val_ref, "Data!$D$2:$D$4");
        assert_eq!(
            ch.extra_refs,
            vec![
                "Data!$I$1",
                "Data!$C$2:$C$4",
                "Data!$F$2:$F$4",
                "Data!$E$2:$E$4",
                "Data!$H$2:$H$4",
                "Data!$G$2:$G$4",
            ]
        );

        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets[0].charts.push(ch);
        // Shift rows +2 at row 0 AND rename Data -> Metrics so every slot has a unique expected coordinate.
        crate::structural::apply_structural_wb(
            &mut wb,
            0,
            &crate::structural::Structural::InsertRows { at: 0, n: 2 },
        );
        let _ = crate::sheet_ops::rename_with_history(&mut wb, 0, "Metrics").unwrap();
        let updated = &wb.sheets[0].charts[0];
        let patched = series_refs_xml_inner(
            cx_xml,
            chart_field_target(updated),
            None,
            true,
            false,
            &[],
            false,
        )
        .unwrap()
        .unwrap();

        // Every single formula must map to its OWN exact shifted column (zero swapping/drift!).
        assert!(!patched.contains("Data!"), "stale Data! ref survived: {patched}");
        assert!(patched.contains(r#"<cx:numDim type="val"><cx:f>'Metrics'!$D$4:$D$6</cx:f></cx:numDim>"#), "{patched}");
        assert!(patched.contains(r#"<cx:numDim type="size"><cx:f>'Metrics'!$E$4:$E$6</cx:f></cx:numDim>"#), "{patched}");
        assert!(patched.contains(r#"<cx:strDim type="colorStr"><cx:f>'Metrics'!$F$4:$F$6</cx:f></cx:strDim>"#), "{patched}");
        assert!(patched.contains(r#"<cx:numDim type="val"><cx:f>'Metrics'!$G$4:$G$6</cx:f></cx:numDim>"#), "{patched}");
        assert!(patched.contains(r#"<cx:strDim type="cat"><cx:f>'Metrics'!$H$4:$H$6</cx:f></cx:strDim>"#), "{patched}");
        assert!(patched.contains(r#"<cx:strDim type="cat"><cx:f>'Metrics'!$A$4:$A$6</cx:f></cx:strDim>"#), "{patched}");
        assert!(patched.contains(r#"<cx:numDim type="val"><cx:f>'Metrics'!$B$4:$B$6</cx:f></cx:numDim>"#), "{patched}");
        assert!(patched.contains(r#"<cx:strDim type="extraStr"><cx:f>'Metrics'!$C$4:$C$6</cx:f></cx:strDim>"#), "{patched}");
        assert!(patched.contains(r#"<cx:axis id="0"><cx:title><cx:tx><cx:txData><cx:f>'Metrics'!$A$3</cx:f></cx:txData></cx:tx></cx:title></cx:axis>"#), "{patched}");
        assert!(patched.contains(r#"<cx:axis id="1"><cx:title><cx:tx><cx:txData><cx:f>'Metrics'!$B$3</cx:f></cx:txData></cx:tx></cx:title></cx:axis>"#), "{patched}");
        assert!(patched.contains(r#"<cx:axis id="2"><cx:title><cx:tx><cx:txData><cx:f>'Metrics'!$C$3</cx:f></cx:txData></cx:tx></cx:title></cx:axis>"#), "{patched}");
        assert!(patched.contains(r#"<cx:axis id="3"><cx:title><cx:tx><cx:txData><cx:f>_xlchart.v1.priv</cx:f><cx:v>Priv</cx:v></cx:txData></cx:tx></cx:title></cx:axis>"#), "{patched}");
        assert!(patched.contains(r#"<cx:axis id="4"><cx:title><cx:tx><cx:txData><cx:f>'Metrics'!$I$3</cx:f></cx:txData></cx:tx></cx:title></cx:axis>"#), "{patched}");
    }

    #[test]
    fn m6_chartex_unknown_sunburst_survives_sheet_rename_shift_and_live_cache_sync() {
        let sunburst_xml = r#"<cx:chartSpace xmlns:cx="http://schemas.microsoft.com/office/drawing/2014/chartex">
<cx:chartData>
  <cx:data id="0">
    <cx:strDim type="cat"><cx:f>Data!$A$2:$A$3</cx:f><cx:lvl ptCount="2"><cx:pt idx="0">OldA</cx:pt><cx:pt idx="1">OldB</cx:pt></cx:lvl></cx:strDim>
    <cx:strDim type="cat"><cx:f>Data!$B$2:$B$3</cx:f><cx:lvl ptCount="2"><cx:pt idx="0">OldSub1</cx:pt><cx:pt idx="1">OldSub2</cx:pt></cx:lvl></cx:strDim>
    <cx:numDim type="val"><cx:f>Data!$C$2:$C$3</cx:f><cx:lvl ptCount="2"><cx:pt idx="0">1</cx:pt><cx:pt idx="1">2</cx:pt></cx:lvl></cx:numDim>
  </cx:data>
</cx:chartData>
<cx:chart>
  <cx:title><cx:tx><cx:txData><cx:f>Data!$A$1</cx:f><cx:v>OldTitle</cx:v></cx:txData></cx:tx></cx:title>
  <cx:plotArea><cx:plotAreaRegion><cx:series layoutId="sunburst"><cx:dataId val="0"/></cx:series></cx:plotAreaRegion></cx:plotArea>
</cx:chart>
</cx:chartSpace>"#;

        // `parse_chartex` returns None for sunburst, so loader constructs `ChartKind::Unknown`
        // with `is_chartex = true` and `extra_refs = extract_chartex_public_refs`.
        assert!(crate::charts::parse_chartex(sunburst_xml).is_none());
        let mut wb = crate::model::Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        wb.sheets[0].set(0, 0, crate::model::Cell { value: crate::model::Value::Text("SunTitle".into()), formula: None });
        wb.sheets[0].set(1, 0, crate::model::Cell { value: crate::model::Value::Text("North".into()), formula: None });
        wb.sheets[0].set(2, 0, crate::model::Cell { value: crate::model::Value::Text("South".into()), formula: None });
        wb.sheets[0].set(1, 1, crate::model::Cell { value: crate::model::Value::Text("Q1".into()), formula: None });
        wb.sheets[0].set(2, 1, crate::model::Cell { value: crate::model::Value::Text("Q2".into()), formula: None });
        wb.sheets[0].set(1, 2, crate::model::Cell { value: crate::model::Value::Number(100.0), formula: None });
        wb.sheets[0].set(2, 2, crate::model::Cell { value: crate::model::Value::Number(250.0), formula: None });
        let extracted = crate::charts::extract_chartex_public_refs(sunburst_xml);
        assert_eq!(
            extracted,
            vec![
                "Data!$A$2:$A$3",
                "Data!$B$2:$B$3",
                "Data!$C$2:$C$3",
                "Data!$A$1",
            ]
        );
        wb.sheets[0].charts.push(Chart {
            kind: ChartKind::Unknown,
            is_chartex: true,
            extra_refs: extracted,
            ..Default::default()
        });

        crate::structural::apply_structural_wb(
            &mut wb,
            0,
            &crate::structural::Structural::InsertRows { at: 0, n: 1 },
        );
        let _ = crate::sheet_ops::rename_with_history(&mut wb, 0, "SunData").unwrap();
        let ch = &wb.sheets[0].charts[0];
        let patched = series_refs_xml_inner(
            sunburst_xml,
            chart_field_target(ch),
            Some((&wb, "SunData")),
            true,
            false,
            &[],
            true,
        )
        .unwrap()
        .unwrap();

        assert!(!patched.contains("Data!"), "stale Data! ref survived: {patched}");
        assert!(patched.contains("<cx:f>'SunData'!$A$3:$A$4</cx:f>"), "{patched}");
        assert!(patched.contains("<cx:f>'SunData'!$B$3:$B$4</cx:f>"), "{patched}");
        assert!(patched.contains("<cx:f>'SunData'!$C$3:$C$4</cx:f>"), "{patched}");
        assert!(patched.contains("<cx:f>'SunData'!$A$2</cx:f>"), "{patched}");
        // Live caches refreshed from wb (no stale OldA / OldSub1 / 1 / OldTitle)!
        assert!(patched.contains("<cx:pt idx=\"0\">North</cx:pt>"), "{patched}");
        assert!(patched.contains("<cx:pt idx=\"0\">Q1</cx:pt>"), "{patched}");
        assert!(patched.contains("<cx:pt idx=\"0\">100</cx:pt>"), "{patched}");
        assert!(patched.contains("<cx:v>SunTitle</cx:v>"), "{patched}");
        assert!(!patched.contains("OldA") && !patched.contains("OldSub1") && !patched.contains("OldTitle"), "{patched}");
    }

    #[test]
    fn h3_chart_esc_strips_xml_illegal_control_chars() {
        let raw = "标题\x00\x08\x0B\x0C\x1F\r\n\t\u{FFFE}\u{FFFF}&<>\"";
        let escaped = crate::xml_text::attr(raw);
        let xml = format!(r#"<c:tx xmlns:c="urn:c" xmlns:a="urn:a" val="{escaped}"><a:t>{escaped}</a:t></c:tx>"#);
        let doc = roxmltree::Document::parse(&xml).expect("escaped chart XML must be valid XML 1.0");
        assert!(escaped.contains("&#13;"), "{escaped}");
        assert!(!escaped.contains('\x00') && !escaped.contains('\x0B') && !escaped.contains('\x0C'));
        assert!(!escaped.contains('\u{FFFE}') && !escaped.contains('\u{FFFF}'));
        assert_eq!(doc.descendants().find(|n| n.tag_name().name() == "t").and_then(|n| n.text()), Some("标题\r\n\t&<>\""));
    }
}
