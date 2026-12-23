//! 图表 OOXML 读写与增量写回：支持 22 种图型、趋势线、误差线、双轴、CELLAN `<c:extLst>` 无损扩展。
//!
//! - 严格遵循 OOXML Schema 子元素顺序（`CT_BarSer` / `CT_LineSer` / `CT_ScatterSer` / `CT_BubbleSer` / `CT_ValAx`）。
//! - `Waterfall` / `Funnel` / `Treemap` / `Histogram` / `BoxWhisker` 同时写出兼容回退图与 `<c:extLst>` 完整元数据，
//!   确保 Microsoft Excel 打开不报损坏且 CELLAN 重开 100% 无损还原。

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
            esc(&o.num_fmt)
        ));
    }
    // 严格按 OOXML Schema / C19.1 顺序输出：showVal -> showCatName -> showSerName -> showPercent -> showLegendKey -> showLeaderLines -> dLblPos
    s.push_str(&format!("<c:showVal val=\"{}\"/>", b(ch.show_labels)));
    s.push_str(&format!("<c:showCatName val=\"{}\"/>", b(o.show_cat)));
    s.push_str(&format!("<c:showSerName val=\"{}\"/>", b(o.show_ser)));
    s.push_str(&format!("<c:showPercent val=\"{}\"/>", b(o.show_pct)));
    s.push_str(&format!(
        "<c:showLegendKey val=\"{}\"/>",
        b(o.show_legend_key)
    ));
    if o.leader_lines {
        s.push_str("<c:showLeaderLines val=\"1\"/>");
    }
    if !o.position.is_empty() {
        s.push_str(&format!("<c:dLblPos val=\"{}\"/>", esc(&o.position)));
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

fn extra_chart_namespaces(ch: &Chart) -> String {
    let has = |needle: &str| -> bool {
        ch.label_opts.raw_dlbls.iter().any(|s| s.contains(needle))
            || ch.label_opts.raw_dlbls_ext.contains(needle)
            || ch.series.iter().any(|ser| {
                ser.raw_dpts.iter().any(|s| s.contains(needle))
                    || ser.raw_dlbls.iter().any(|s| s.contains(needle))
                    || ser.raw_dlbls_ext.contains(needle)
                    || ser.raw_ser_ext.contains(needle)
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

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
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
    let (r1, c1, mut r2, mut c2) = rect;
    if (r2.saturating_sub(r1) as u64 + 1) * (c2.saturating_sub(c1) as u64 + 1) > 100_000 {
        if let Some((_, _, ur2, uc2)) = sheet.used_bounds() {
            r2 = r2.min(ur2.max(r1));
            c2 = c2.min(uc2.max(c1));
        } else {
            r2 = r1;
            c2 = c1;
        }
    }
    c2 = c2.min(c1.saturating_add(255));
    r2 = r2.min(r1.saturating_add(50_000));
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
            if let Some(v) = cell.as_deref() {
                cats.push(v.value.display());
            }
            let y = sheet.get(r, c).and_then(|v| num(&v.value));
            if kind == ChartKind::Scatter {
                let x = cell.as_deref().and_then(|v| num(&v.value));
                if let (Some(x), Some(y)) = (x, y) {
                    xv.push(x);
                    vals.push(y);
                }
            } else if let Some(y) = y {
                vals.push(y);
            }
        }
        let range_col = crate::model::col_label(c);
        let cat_col = crate::model::col_label(c1);
        series.push(Series {
            name,
            cats,
            vals,
            name_ref: format!("'{}'!${}${}", sheet_name, range_col, r1 + 1),
            cat_ref: format!(
                "'{}'!${}${}:${}${}",
                sheet_name,
                cat_col,
                r1 + 2,
                cat_col,
                r2 + 1
            ),
            val_ref: format!(
                "'{}'!${}${}:${}${}",
                sheet_name,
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
        sheet_name,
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
            out.push_str(&format!("<c:name>{}</c:name>", esc(&tl.name)));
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
        if tl.forward > 0.0 {
            out.push_str(&format!("<c:forward val=\"{}\"/>", tl.forward));
        }
        if tl.backward > 0.0 {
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

fn error_bars_xml(s: &Series) -> String {
    let Some(eb) = &s.error_bars else {
        return String::new();
    };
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
    let mut out = format!(
        "<c:errBars><c:errDir val=\"y\"/><c:errBarType val=\"{dir}\"/><c:errValType val=\"{vtype}\"/>"
    );
    if let Some(v) = val_attr {
        out.push_str(&format!("<c:val val=\"{v}\"/>"));
    }
    out.push_str("</c:errBars>");
    out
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
    let theme = crate::chart_engine::theme_spec(ch.style.theme);
    let mut out = String::new();
    let is_line = matches!(ch.kind, ChartKind::Line | ChartKind::LineStacked | ChartKind::Radar);
    let is_pie = matches!(ch.kind, ChartKind::Pie | ChartKind::Doughnut);
    for (i0, s) in ch.series.iter().enumerate() {
        let i = indices.get(i0).copied().unwrap_or(i0);
        let color = match s.color {
            Some(c) => hex_rgb(c),
            None => hex_rgb(theme.palette[i % theme.palette.len()]),
        };
        out.push_str(&format!("<c:ser><c:idx val=\"{i}\"/><c:order val=\"{i}\"/>"));
        if !s.name_ref.is_empty() {
            out.push_str(&format!(
                "<c:tx><c:strRef><c:f>{}</c:f><c:strCache><c:ptCount val=\"1\"/><c:pt idx=\"0\"><c:v>{}</c:v></c:pt></c:strCache></c:strRef></c:tx>",
                esc(&s.name_ref),
                esc(&s.name)
            ));
        } else if !s.name.is_empty() {
            out.push_str(&format!("<c:tx><c:v>{}</c:v></c:tx>", esc(&s.name)));
        }
        if !is_pie {
            out.push_str(&series_sp_pr(&color, is_line, s));
        }
        if is_pie && ch.style.pie_explosion > 0 {
            out.push_str(&format!("<c:explosion val=\"{}\"/>", ch.style.pie_explosion));
        }
        if is_line {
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
        if !is_pie {
            out.push_str(&trendlines_xml(s));
            out.push_str(&error_bars_xml(s));
        }
        if !s.cat_ref.is_empty() || !s.cats.is_empty() {
            out.push_str("<c:cat>");
            if !s.cat_ref.is_empty() {
                out.push_str(&format!(
                    "<c:strRef><c:f>{}</c:f><c:strCache><c:ptCount val=\"{}\"/>",
                    esc(&s.cat_ref),
                    s.cats.len()
                ));
                for (k, c) in s.cats.iter().enumerate() {
                    out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{}</c:v></c:pt>", esc(c)));
                }
                out.push_str("</c:strCache></c:strRef>");
            } else {
                out.push_str(&format!("<c:strLit><c:ptCount val=\"{}\"/>", s.cats.len()));
                for (k, c) in s.cats.iter().enumerate() {
                    out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{}</c:v></c:pt>", esc(c)));
                }
                out.push_str("</c:strLit>");
            }
            out.push_str("</c:cat>");
        }
        out.push_str("<c:val>");
        if !s.val_ref.is_empty() {
            out.push_str(&format!(
                "<c:numRef><c:f>{}</c:f><c:numCache><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>",
                esc(&s.val_ref),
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
        if is_line && s.smooth {
            out.push_str("<c:smooth val=\"1\"/>");
        }
        if !s.raw_ser_ext.is_empty() {
            out.push_str(&s.raw_ser_ext);
        }
        out.push_str("</c:ser>");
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
                esc(&s.name_ref),
                esc(&s.name)
            ));
        } else if !s.name.is_empty() {
            out.push_str(&format!("<c:tx><c:v>{}</c:v></c:tx>", esc(&s.name)));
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
        out.push_str(&error_bars_xml(s));
        let xs: Vec<f64> = if !s.xv.is_empty() && s.xv.len() == s.vals.len() {
            s.xv.clone()
        } else {
            s.cats
                .iter()
                .enumerate()
                .map(|(k, c)| c.trim().parse::<f64>().unwrap_or(k as f64 + 1.0))
                .collect()
        };
        out.push_str("<c:xVal><c:numRef><c:f>");
        out.push_str(&esc(&s.cat_ref));
        out.push_str(&format!(
            "</c:f><c:numCache><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>",
            xs.len()
        ));
        for (k, &x) in xs.iter().enumerate() {
            if x.is_finite() {
                out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{x}</c:v></c:pt>"));
            }
        }
        out.push_str("</c:numCache></c:numRef></c:xVal>");
        out.push_str(&format!(
            "<c:yVal><c:numRef><c:f>{}</c:f><c:numCache><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>",
            esc(&s.val_ref),
            s.vals.len()
        ));
        for (k, &v) in s.vals.iter().enumerate() {
            if v.is_finite() {
                out.push_str(&format!("<c:pt idx=\"{k}\"><c:v>{v}</c:v></c:pt>"));
            }
        }
        out.push_str("</c:numCache></c:numRef></c:yVal>");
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
                    esc(&s.size_ref),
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

fn axis_title_xml(t: &str) -> String {
    if t.is_empty() {
        String::new()
    } else {
        format!(
            "<c:title><c:tx><c:rich><a:bodyPr/><a:p><a:r><a:t>{}</a:t></a:r></a:p></c:rich></c:tx><c:overlay val=\"0\"/></c:title>",
            esc(t)
        )
    }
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

fn cat_ax_xml(ax_id: usize, cross_ax: usize, pos: &str, ax: &AxisConfig, hidden: bool) -> String {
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
    s.push_str(&axis_title_xml(&ax.title));
    if !ax.num_fmt.is_empty() {
        s.push_str(&format!(
            "<c:numFmt formatCode=\"{}\" sourceLinked=\"0\"/>",
            esc(&ax.num_fmt)
        ));
    }
    s.push_str(&format!("<c:crossAx val=\"{cross_ax}\"/>"));
    if ax.is_date_axis {
        // ECMA-376 CT_DateAx: crossAx -> baseTimeUnit -> majorUnit -> majorTimeUnit -> minorTimeUnit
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
    s.push_str(&axis_title_xml(&ax.title));
    if !ax.num_fmt.is_empty() {
        s.push_str(&format!(
            "<c:numFmt formatCode=\"{}\" sourceLinked=\"0\"/>",
            esc(&ax.num_fmt)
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
        meta.push_str(&format!(" subtitle=\"{}\"", esc(&ch.subtitle)));
    }
    if !ch.source_range.is_empty() {
        meta.push_str(&format!(" sourceRange=\"{}\"", esc(&ch.source_range)));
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
            esc(&ch.analytics.center_kpi_title)
        ));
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
        meta.push_str(&format!(
            "<cellan:refLine label=\"{}\" axis=\"{ax}\" mode=\"{mode}\" color=\"{}\" dash=\"{}\"",
            esc(&rl.label),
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

/// 测试用：直接拿到整段 chart XML
pub fn chart_xml_for_test(ch: &Chart) -> String {
    chart_xml(ch)
}

fn chart_xml(ch: &Chart) -> String {
    use ChartKind::*;
    let x_ax = ch.effective_x_axis();
    let y_ax = ch.effective_y_axis();
    let y2_ax = &ch.y2_axis;
    let gap = ch.style.gap_width.clamp(0, 500);

    let extra_ns = extra_chart_namespaces(ch);
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n\
         <c:chartSpace xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\" \
         xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
         xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"{extra_ns}>\
         <c:chart>",
    );
    if !ch.pivot_source.is_empty() {
        let source=ch.pivot_source.strip_prefix("[]").map(|s|format!("[0]{s}"));
        let source=source.as_deref().unwrap_or(&ch.pivot_source);
        out.truncate(out.len() - "<c:chart>".len());
        out.push_str(&format!("<c:pivotSource><c:name>{}</c:name><c:fmtId val=\"0\"/></c:pivotSource><c:chart>",esc(source)));
    }
    if !ch.title.is_empty() {
        out.push_str(&format!(
            "<c:title><c:tx><c:rich><a:bodyPr/><a:p><a:r><a:t>{}</a:t></a:r></a:p></c:rich></c:tx><c:overlay val=\"0\"/></c:title>",
            esc(&ch.title)
        ));
    }
    out.push_str("<c:plotArea><c:layout/>");

    let is_multi_series_combo = matches!(ch.kind, Combo)
        || ch
            .series
            .iter()
            .any(|s| s.kind.is_some_and(|k| k != ch.kind && !matches!(k, Combo)) || s.secondary);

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
        let has_sub = groups.iter().any(|g| g.1);
        let numeric_x = |kind: ChartKind| matches!(kind, Scatter | Bubble);
        let has_category = |secondary: bool| groups.iter().any(|&(k, sub, _)| sub == secondary && !numeric_x(k));
        let has_xy = |secondary: bool| groups.iter().any(|&(k, sub, _)| sub == secondary && numeric_x(k));
        for (gk, sub, idxs) in &groups {
            let mut tmp = ch.clone();
            tmp.kind = *gk;
            tmp.series = idxs.iter().filter_map(|i| ch.series.get(*i).cloned()).collect();
            let (mut a1, a2) = if *sub { (3usize, 4usize) } else { (1usize, 2usize) };
            if numeric_x(*gk) && has_category(*sub) {
                a1 = if *sub { 6 } else { 5 };
            }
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
                    out.push_str(&format!("<c:bubbleScale val=\"100\"/><c:axId val=\"{a1}\"/><c:axId val=\"{a2}\"/></c:bubbleChart>"));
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
        for sub in [false, true] {
            if sub && !has_sub { continue; }
            let (xid, yid) = if sub { (3, 4) } else { (1, 2) };
            if has_category(sub) || !has_xy(sub) {
                out.push_str(&cat_ax_xml(xid, yid, "b", &x_ax, sub));
            }
            if has_xy(sub) {
                let xy_id = if has_category(sub) { if sub { 6 } else { 5 } } else { xid };
                let mut xy = x_ax.clone();
                xy.hidden |= sub || has_category(sub);
                out.push_str(&val_ax_xml(xy_id, yid, "b", &xy, false));
            }
            let (side, cfg) = if sub { ("r", y2_ax) } else { ("l", &y_ax) };
            out.push_str(&val_ax_xml(yid, xid, side, cfg, sub));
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
                out.push_str(&cat_ax_xml(1, 2, "b", &x_ax, false));
                out.push_str(&val_ax_xml(2, 1, "l", &y_ax, false));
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
                out.push_str(&cat_ax_xml(1, 2, "b", &x_ax, false));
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
                    let one = Chart {
                        series: ch.series.first().cloned().into_iter().collect(),
                        ..ch.clone()
                    };
                    out.push_str(&series_body(&one));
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
                out.push_str(&cat_ax_xml(1, 2, "b", &x_ax, false));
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
            Combo | Unknown => {}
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
    out.push_str("</c:chart>");
    out.push_str(&chart_space_sp_pr_xml(ch));
    out.push_str(&cellan_ext_xml(ch));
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
    insert_chart_returning(path, sheet_name, ch).map(|_| ())
}

/// 阶段感知版 `insert_chart`：直接返回新写入的 `(chart_part, drawing_part)`，
/// 让批量保存无需为每张新图重开 ZIP 调用 `charts::load_charts`。
pub(crate) fn insert_chart_returning(
    path: &Path,
    sheet_name: &str,
    ch: &Chart,
) -> Result<(String, String)> {
    let targets = crate::patch::sheet_targets(path)?;
    let Some(sheet_path) = targets.get(sheet_name).cloned() else {
        return Err(anyhow::anyhow!("找不到工作表 {sheet_name}"));
    };
    let sheet_rels_part = match sheet_path.rsplit_once('/') {
        Some((d, b)) => format!("{d}/_rels/{b}.rels"),
        None => return Err(anyhow::anyhow!("工作表路径异常")),
    };

    let entries = crate::patch::stage_entries(path);
    let chart_no = next_index_from_names(entries.iter().map(String::as_str), "xl/charts/chart");
    let drawing_no =
        next_index_from_names(entries.iter().map(String::as_str), "xl/drawings/drawing");
    let sheet_rels_xml = crate::patch::stage_read_part(path, &sheet_rels_part)
        .and_then(|b| String::from_utf8(b).ok());
    let has_sheet_rels = sheet_rels_xml.is_some();
    let mut max_rid = 0u32;
    if let Some(xml) = &sheet_rels_xml {
        for chunk in xml.split("Id=\"rId").skip(1) {
            if let Some(end) = chunk.find('"') {
                if let Ok(v) = chunk[..end].parse::<u32>() {
                    max_rid = max_rid.max(v);
                }
            }
        }
    }
    let next_rid = max_rid + 1;

    let chart_part = format!("xl/charts/chart{chart_no}.xml");
    let drawing_part = format!("xl/drawings/drawing{drawing_no}.xml");
    let drawing_rels_part = format!("xl/drawings/_rels/drawing{drawing_no}.xml.rels");

    let existing_drawing = if let Some(rels) = sheet_rels_xml.as_deref().filter(|s| !s.is_empty()) {
        let doc = roxmltree::Document::parse(rels)?;
        let rel_targets: std::collections::HashMap<_, _> = doc
            .root_element()
            .children()
            .filter(|n| {
                n.attribute("Type")
                    .is_some_and(|t| t.ends_with("/drawing"))
                    && n.attribute("TargetMode") != Some("External")
            })
            .filter_map(|n| Some((n.attribute("Id")?, n.attribute("Target")?)))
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
                            if !root && e.local_name().as_ref() == "worksheet" =>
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
                            return Ok(Some(crate::fixups::resolve_target(&sheet_rels_part, target)));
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
        let drels_part = match dpart.rsplit_once('/') {
            Some((d, b)) => format!("{d}/_rels/{b}.rels"),
            None => String::new(),
        };
        let (drels, has_rels) = match crate::patch::stage_read_part(path, &drels_part)
            .and_then(|b| String::from_utf8(b).ok())
        {
            Some(s) => (s, true),
            None => (
                "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"></Relationships>".into(),
                false,
            ),
        };
        let max_rel = drels
            .split("Id=\"rId")
            .skip(1)
            .filter_map(|c| c.split('"').next().and_then(|n| n.parse::<u32>().ok()))
            .max()
            .unwrap_or(0);
        let rid = format!("rId{}", max_rel + 1);
        let docpr = dxml
            .split("cNvPr id=\"")
            .skip(1)
            .filter_map(|c| c.split('"').next().and_then(|n| n.parse::<u32>().ok()))
            .max()
            .unwrap_or(1)
            + 1;
        let mut anchor = anchor_xml(ch, &rid, docpr);
        // openpyxl 等程序写的绘图根节点没有声明 `a` 前缀，新锚点要自带，否则 Excel 打不开。
        let root_end = dxml.find("wsDr").and_then(|i| Some(i + dxml[i..].find('>')?)).unwrap_or(0);
        if !dxml[..root_end].contains("xmlns:a=") {
            anchor = anchor.replacen(
                "CellAnchor",
                "CellAnchor xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\"",
                1,
            );
        }
        let new_drawing = if dxml.contains("</xdr:wsDr>") {
            dxml.replace("</xdr:wsDr>", &format!("{anchor}</xdr:wsDr>"))
        } else if dxml.contains("</wsDr>") {
            let unprefixed = anchor.replace("xdr:", "");
            dxml.replace("</wsDr>", &format!("{unprefixed}</wsDr>"))
        } else {
            dxml.clone()
        };
        if new_drawing == dxml {
            anyhow::bail!("drawing 结构不认识，无法追加图表锚点");
        }
        let new_rels = drels.replace(
            "</Relationships>",
            &format!("<Relationship Id=\"{rid}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/chart\" Target=\"../charts/chart{chart_no}.xml\"/></Relationships>"),
        );
        anyhow::ensure!(new_rels != drels, "无法向绘图关系清单追加图表");
        let chart_name = format!("chart{chart_no}.xml");
        let mut additions = vec![(
            chart_part.clone(),
            chart_xml(ch).into_bytes(),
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
                        let mut x = xml;
                        if !x.contains(&chart_name) {
                            x = x.replace(
                                "</Types>",
                                &format!("<Override PartName=\"/xl/charts/{chart_name}\" ContentType=\"application/vnd.openxmlformats-officedocument.drawingml.chart+xml\"/></Types>"),
                            );
                        }
                        return x.into_bytes();
                    }
                    return buf;
                }
                buf
            },
        )?;
        return Ok((chart_part, dpart));
    }

    let chart_body = chart_xml(ch);
    let drawing_body = drawing_xml(ch, "rId1");
    let drawing_rels = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/chart\" Target=\"../charts/chart{chart_no}.xml\"/></Relationships>"
    );

    let mut additions = vec![
        (chart_part.clone(), chart_body.into_bytes()),
        (drawing_part.clone(), drawing_body.into_bytes()),
        (drawing_rels_part, drawing_rels.into_bytes()),
    ];
    if !has_sheet_rels {
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId{next_rid}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing\" Target=\"../drawings/drawing{drawing_no}.xml\"/></Relationships>"
        );
        additions.push((sheet_rels_part.clone(), body.into_bytes()));
    }

    let sheet_path2 = sheet_path.clone();
    let sheet_rels2 = sheet_rels_part.clone();
    let drawing_name = format!("drawing{drawing_no}.xml");
    let chart_name = format!("chart{chart_no}.xml");
    rewrite_with_additions_checked(
        path,
        additions,
        &[&sheet_path, &sheet_rels_part, "[Content_Types].xml"],
        move |name, buf| {
            if name == sheet_rels2 {
                let xml = crate::xlsx::patch_xml_text(&buf, name)?;
                return Ok(crate::textbox::add_drawing_relationship(
                    &xml,
                    &format!("rId{next_rid}"),
                    &format!("../drawings/{drawing_name}"),
                )?
                .into_bytes());
            }
            if name == sheet_path2 {
                let xml = crate::xlsx::patch_xml_text(&buf, name)?;
                return Ok(
                    crate::textbox::insert_drawing_tag(&xml, &format!("rId{next_rid}"))?
                        .into_bytes(),
                );
            }
            if name == "[Content_Types].xml" {
                if let Ok(xml) = String::from_utf8(buf.clone()) {
                    let mut x = xml;
                    if !x.contains(&chart_name) {
                        x = x.replace(
                            "</Types>",
                            &format!("<Override PartName=\"/xl/charts/{chart_name}\" ContentType=\"application/vnd.openxmlformats-officedocument.drawingml.chart+xml\"/></Types>"),
                        );
                    }
                    if !x.contains(&drawing_name) {
                        x = x.replace(
                            "</Types>",
                            &format!("<Override PartName=\"/xl/drawings/{drawing_name}\" ContentType=\"application/vnd.openxmlformats-officedocument.drawing+xml\"/></Types>"),
                        );
                    }
                    return Ok(x.into_bytes());
                }
                return Ok(buf);
            }
            Ok(buf)
        },
    )?;
    Ok((chart_part, drawing_part))
}

/// 按系列引用重新读取缓存值（支持纵向列与横向行、气泡 size_ref、散点 X/Y 成对校验）。
pub fn refresh_series_from_refs(
    wb: &crate::model::Workbook,
    sheet_name: &str,
    ch: &mut Chart,
) -> Result<()> {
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
    let find_sheet = |name: Option<&str>| -> Result<&crate::model::Sheet> {
        let n = name.unwrap_or(sheet_name);
        wb.sheets
            .iter()
            .find(|s| s.name == n)
            .ok_or_else(|| anyhow::anyhow!("找不到工作表 {n}"))
    };
    let num = |v: &crate::model::Value| -> Option<f64> {
        match v {
            crate::model::Value::Number(n) => Some(*n),
            other => other.display().trim().parse::<f64>().ok(),
        }
    };
    let expand_cells = |rect: (u32, u32, u32, u32)| -> Vec<(u32, u32)> {
        let mut pts = Vec::new();
        for r in rect.0..=rect.2 {
            for c in rect.1..=rect.3 {
                pts.push((r, c));
            }
        }
        pts
    };
    for (i, se) in ch.series.iter_mut().enumerate() {
        let (sn, vr) = crate::sparkline::parse_ref(&se.val_ref)
            .ok_or_else(|| anyhow::anyhow!("系列{} 数值引用无效：{}", i + 1, se.val_ref))?;
        let sheet = find_sheet(sn.as_deref())?;
        let val_cells = expand_cells(vr);
        let cat_cells = if se.cat_ref.trim().is_empty() {
            None
        } else {
            let (cn, cr) = crate::sparkline::parse_ref(&se.cat_ref)
                .ok_or_else(|| anyhow::anyhow!("系列{} 分类引用无效：{}", i + 1, se.cat_ref))?;
            if cn.as_deref().map(|n| n != sheet.name).unwrap_or(false) {
                anyhow::bail!(
                    "系列{} 的分类与数值不在同一张表（{} vs {}）",
                    i + 1,
                    cn.unwrap_or_default(),
                    sheet.name
                );
            }
            Some(expand_cells(cr))
        };
        let size_cells = if se.size_ref.trim().is_empty() {
            None
        } else {
            let (_, sr) = crate::sparkline::parse_ref(&se.size_ref)
                .ok_or_else(|| anyhow::anyhow!("系列{} 气泡大小引用无效：{}", i + 1, se.size_ref))?;
            Some(expand_cells(sr))
        };
        let skind = se.kind.unwrap_or(ch.kind);
        let mut vals = Vec::new();
        let mut cats = Vec::new();
        let mut xv = Vec::new();
        let mut sizes = Vec::new();
        for (k, &(r, c)) in val_cells.iter().enumerate() {
            let y = sheet.get(r, c).and_then(|cell| num(&cell.value));
            let xcell = cat_cells
                .as_ref()
                .and_then(|list| list.get(k).or_else(|| list.last()))
                .and_then(|&(rr, cc)| sheet.get(rr, cc));
            if let Some(cell) = xcell.as_deref() {
                cats.push(cell.value.display());
            }
            if matches!(skind, ChartKind::Scatter | ChartKind::Bubble) {
                let x = xcell.as_deref().and_then(|cell| num(&cell.value));
                if let (Some(x), Some(y)) = (x, y) {
                    xv.push(x);
                    vals.push(y);
                    if skind == ChartKind::Bubble {
                        let sz = size_cells
                            .as_ref()
                            .and_then(|list| list.get(k))
                            .and_then(|&(sr, sc)| sheet.get(sr, sc))
                            .and_then(|cell| num(&cell.value))
                            .unwrap_or(10.0);
                        sizes.push(sz);
                    }
                }
            } else {
                vals.push(y.unwrap_or(f64::NAN));
            }
        }
        if !vals.iter().any(|v| v.is_finite()) {
            anyhow::bail!("系列{} 的数值区域取不到任何数字：{}", i + 1, se.val_ref);
        }
        se.cats = cats;
        se.vals = vals;
        if matches!(skind, ChartKind::Scatter | ChartKind::Bubble) {
            se.xv = xv;
        }
        if skind == ChartKind::Bubble {
            se.sizes = sizes;
        }
    }
    Ok(())
}

/// Update exact formula nodes once per batch, leaving cached values, labels and markup alone.
pub fn replace_refs(path: &Path, chart_part: &str, pairs: &[(String, String)]) -> Result<()> {
    if pairs.is_empty() { return Ok(()); }
    patch_series_refs(path, chart_part, |_, _, old| {
        pairs.iter().find(|(from, _)| {
            if from == old { return true; }
            // Some spreadsheet writers omit the optional quotes around a sheet name.
            let Some((quoted, cell)) = from.strip_prefix('\'').and_then(|f| f.rsplit_once("'!")) else {
                return false;
            };
            old.rsplit_once('!').is_some_and(|(sheet, address)| {
                cell == address && quoted.replace("''", "'") == sheet
            })
        }).map(|(_, to)| to.as_str())
    })
}

/// Use the current field of each series: a sequence of edits and undos can have
/// the same old reference in two different roles with different final values.
pub(crate) fn write_series_refs(path: &Path, chart: &Chart) -> Result<()> {
    patch_series_refs(path, &chart.part, |index, field, _| {
        let series = chart.series.get(index)?;
        let value = match field {
            "tx" => &series.name_ref,
            "cat" | "xVal" | "strDim" => &series.cat_ref,
            "val" | "yVal" | "numDim" => &series.val_ref,
            "bubbleSize" => &series.size_ref,
            _ => return None,
        };
        (!value.is_empty()).then_some(value.as_str())
    })
}

fn patch_series_refs<'a>(path: &Path, part: &str,
    target: impl Fn(usize, &str, &str) -> Option<&'a str>,
) -> Result<()> {
    let xml = read_part_utf8(path, part)?;
    if let Some(updated) = series_refs_xml(&xml, target)? {
        crate::patch::append_entry(path, part, updated.as_bytes())?;
    }
    Ok(())
}

fn series_refs_xml<'a>(xml: &str, target: impl Fn(usize, &str, &str) -> Option<&'a str>)
    -> Result<Option<String>> {
    let doc = roxmltree::Document::parse(xml)?;
    let ns = doc.root_element().tag_name().namespace();
    let tag = |n: roxmltree::Node, name: &str| {
        n.is_element() && n.tag_name().name() == name && n.tag_name().namespace() == ns
    };
    let mut edits = Vec::new();
    let mut patch = |index, field: &str, node: roxmltree::Node| -> Result<()> {
        let text: String = node.children().filter(|c| c.is_text()).filter_map(|c| c.text()).collect();
        let old = text.trim();
        if let Some(new) = target(index, field, old).filter(|new| *new != old) {
            // roxmltree coalesces adjacent text and CDATA. Use XML token byte spans
            // so character entities, split CDATA and intervening comments stay valid.
            let range = node.range();
            let mut reader = quick_xml::Reader::from_str(&xml[range.clone()]);
            let mut replacement = Some(esc(new));
            loop {
                let start = range.start + reader.buffer_position() as usize;
                match reader.read_event()? {
                    quick_xml::events::Event::Text(_) | quick_xml::events::Event::CData(_)
                    | quick_xml::events::Event::GeneralRef(_) => {
                        let end = range.start + reader.buffer_position() as usize;
                        edits.push((start..end, replacement.take().unwrap_or_default()));
                    }
                    quick_xml::events::Event::Eof => break,
                    _ => {}
                }
            }
        }
        Ok(())
    };
    // Classic chart series occur in plot order, including combo charts.
    let series = doc.descendants().filter(|n| tag(*n, "ser")
        && n.parent_element().is_some_and(|p| p.tag_name().namespace() == ns
            && p.tag_name().name().ends_with("Chart") && p.ancestors().any(|a| tag(a, "plotArea"))));
    for (i, series) in series.enumerate() {
        for field in series.children().filter(|n| n.is_element() && n.tag_name().namespace() == ns) {
            let label = field.tag_name().name();
            if !matches!(label, "tx" | "cat" | "xVal" | "val" | "yVal" | "bubbleSize") { continue; }
            if let Some(f) = field.children()
                .filter(|n| n.is_element() && n.tag_name().namespace() == ns
                    && matches!(n.tag_name().name(), "strRef" | "numRef" | "multiLvlStrRef"))
                .flat_map(|n| n.children())
                .find(|n| tag(*n, "f")) {
                patch(i, label, f)?;
            }
        }
    }
    // The chartEx model stores the first public formula of each data dimension.
    for label in ["strDim", "numDim"] {
        let f = doc.descendants().filter(|n| tag(*n, label))
            .filter(|n| n.parent_element().is_some_and(|p| tag(p, "data")))
            .flat_map(|n| n.children()).find(|n| tag(*n, "f")
                && n.text().is_some_and(|t| !t.trim().starts_with("_xlchart.")));
        if let Some(f) = f { patch(0, label, f)?; }
    }
    if edits.is_empty() { return Ok(None); }
    edits.sort_unstable_by_key(|(r, _)| r.start);
    let mut out = String::with_capacity(xml.len());
    let mut pos = 0;
    for (range, replacement) in edits {
        out.push_str(&xml[pos..range.start]);
        out.push_str(&replacement);
        pos = range.end;
    }
    out.push_str(&xml[pos..]);
    Ok(Some(out))
}

/// 换掉已有图表的内容，保留锚点与部件路径
pub fn replace_chart(path: &Path, chart_part: &str, ch: &Chart) -> Result<()> {
    if matches!(ch.kind, ChartKind::Unknown) || ch.is_chartex {
        anyhow::bail!("该图表类型不受支持，只能保留原图");
    }
    let body = chart_xml(ch);
    crate::patch::append_entry(path, chart_part, body.as_bytes())?;
    Ok(())
}

/// 删除一个图表：摘掉 drawing 里的锚点、drawing rels 的条目、chart 部件本身及 Content_Types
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

fn delete_chart_inner(path: &Path, drawing_part: &str, chart_part: &str) -> Result<()> {
    let drawing = crate::patch::stage_read_part(path, drawing_part)
        .context("drawing 部件不存在")
        .and_then(|b| String::from_utf8(b).context("drawing 部件编码无效"))?;
    let rels_part = match drawing_part.rsplit_once('/') {
        Some((d, b)) => format!("{d}/_rels/{b}.rels"),
        None => return Err(anyhow::anyhow!("drawing 路径异常")),
    };
    let rels = crate::patch::stage_read_part(path, &rels_part)
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default();
    let file_name = chart_part.rsplit('/').next().unwrap_or(chart_part);
    let mut rid = String::new();
    for chunk in rels.split("<Relationship ").skip(1) {
        let head = &chunk[..chunk.find('>').unwrap_or(chunk.len())];
        if head.contains(file_name) && head.contains("/chart") {
            if let Some(p) = head.find("Id=\"") {
                let rest = &head[p + 4..];
                if let Some(q) = rest.find('"') {
                    rid = rest[..q].to_string();
                }
            }
        }
    }
    let pre = if drawing.contains("xmlns:xdr=") {
        "xdr:"
    } else {
        ""
    };
    let mut out = String::new();
    let mut i = 0usize;
    let bytes = drawing.as_str();
    let anchor_opens = [
        format!("<{pre}oneCellAnchor"),
        format!("<{pre}twoCellAnchor"),
        format!("<{pre}absoluteAnchor"),
    ];
    while i < bytes.len() {
        let next = anchor_opens
            .iter()
            .filter_map(|tag| bytes[i..].find(tag).map(|p| (i + p, tag.as_str())))
            .min_by_key(|(p, _)| *p);
        let Some((start, open_tag)) = next else {
            out.push_str(&bytes[i..]);
            break;
        };
        out.push_str(&bytes[i..start]);
        let kind = if open_tag.ends_with("oneCellAnchor") {
            "oneCellAnchor"
        } else if open_tag.ends_with("absoluteAnchor") {
            "absoluteAnchor"
        } else {
            "twoCellAnchor"
        };
        let close = format!("</{pre}{kind}>");
        let end = bytes[start..]
            .find(&close)
            .map(|x| start + x + close.len())
            .unwrap_or(bytes.len());
        let block = &bytes[start..end];
        let keep = rid.is_empty() || !block.contains(&format!("r:id=\"{rid}\""));
        if keep {
            out.push_str(block);
        }
        i = end;
    }

    crate::patch::append_entry(path, drawing_part, out.as_bytes())?;
    if !rid.is_empty() {
        let mut new_rels = rels.clone();
        let mut k = 0usize;
        while let Some(p) = new_rels[k..].find("<Relationship ") {
            let start = k + p;
            let end = new_rels[start..]
                .find("/>")
                .map(|x| start + x + 2)
                .unwrap_or(new_rels.len());
            let block = &new_rels[start..end];
            if block.contains(&format!("Id=\"{rid}\"")) {
                new_rels.replace_range(start..end, "");
                break;
            }
            k = end;
        }
        crate::patch::append_entry(path, &rels_part, new_rels.as_bytes())?;
    }
    crate::patch::remove_entry(path, chart_part)?;
    let part_name = format!("/{chart_part}");
    crate::patch::rewrite_zip_where(path, |part| part == "[Content_Types].xml", |name, buf| {
        if name == "[Content_Types].xml" {
            if let Ok(xml) = String::from_utf8(buf.clone()) {
                let mut out = String::new();
                for chunk in xml.split("<Override ").enumerate() {
                    if chunk.0 == 0 {
                        out.push_str(chunk.1);
                        continue;
                    }
                    let end = chunk.1.find("/>").map(|p| p + 2).unwrap_or(chunk.1.len());
                    let block = &chunk.1[..end];
                    if block.contains(&part_name) {
                        out.push_str(&chunk.1[end..]);
                    } else {
                        out.push_str("<Override ");
                        out.push_str(chunk.1);
                    }
                }
                return out.into_bytes();
            }
        }
        buf
    })?;
    Ok(())
}

fn drawing_spans(xml: &str) -> Vec<(usize,usize,bool)> {
    use quick_xml::{Reader, events::Event};
    let mut reader = Reader::from_str(xml);
    let mut results = Vec::new();
    let mut anchor = None;
    let mut kind = None;
    loop {
        let start = reader.buffer_position() as usize;
        match reader.read_event() {
            Ok(Event::Start(e)) if matches!(e.local_name().as_ref(), "oneCellAnchor"|"twoCellAnchor"|"absoluteAnchor") => {
                anchor = Some(start); kind = None;
            }
            Ok(Event::Start(e)|Event::Empty(e)) if e.local_name().as_ref() == "chart" => kind = Some(true),
            Ok(Event::Start(e)) if e.local_name().as_ref() == "pic" => kind = Some(false),
            Ok(Event::End(e)) if matches!(e.local_name().as_ref(), "oneCellAnchor"|"twoCellAnchor"|"absoluteAnchor") => {
                if let (Some(start),Some(chart)) = (anchor.take(),kind.take()) {
                    results.push((start, reader.buffer_position() as usize,chart));
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    results
}

/// 把 drawing 里第 ordinal 个图表锚点改成指定定位模式（`CellFit` → `twoCellAnchor`，`FreeSize` → `oneCellAnchor`）
pub fn rewrite_chart_anchor_xml(
    xml: &str,
    ordinal: usize,
    anchor: (u32, u32, u32, u32),
    placement: crate::charts::ChartPlacement,
) -> String {
    let placement = placement.normalized();
    let (r1, c1, r2, c2) = anchor;
    let (r2, c2) = (r2.max(r1.saturating_add(1)), c2.max(c1.saturating_add(1)));
    let spans: Vec<_> = drawing_spans(xml)
        .into_iter()
        .filter_map(|(a, b, ch)| ch.then_some((a, b)))
        .collect();
    let Some(&(s0, s1)) = spans.get(ordinal) else {
        return xml.to_string();
    };
    let old = &xml[s0..s1];
    // One drawing can hold anchors with and without the prefix once an object was added to it.
    let pre = if old.starts_with("<xdr:") { "xdr:" } else { "" };
    let Some(parsed) = crate::charts::parse_drawing_anchors_full(old).into_iter().next() else {
        return xml.to_string();
    };
    let already_same = parsed.placement == placement
        && match placement {
            crate::charts::ChartPlacement::CellFit => {
                parsed.anchor == (r1, c1, r2, c2)
                    && (old.starts_with("<xdr:twoCellAnchor") || old.starts_with("<twoCellAnchor"))
            }
            crate::charts::ChartPlacement::FreeSize { .. } => {
                parsed.anchor.0 == r1
                    && parsed.anchor.1 == c1
                    && (old.starts_with("<xdr:oneCellAnchor") || old.starts_with("<oneCellAnchor"))
            }
        };
    if already_same {
        return xml.to_string();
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
        let moved = crate::textbox::anchor_points(old).filter(|_| same_span).and_then(|(from, to)| {
            let block = crate::textbox::replace_anchor_point(old, "from", place(from)?)?;
            crate::textbox::replace_anchor_point(&block, "to", place(to)?)
        });
        if let Some(moved) = moved {
            return format!("{}{moved}{}", &xml[..s0], &xml[s1..]);
        }
    }
    // Declarations made on the old anchor are still needed by its content.
    let open_tag = &old[..old.find('>').unwrap_or(0)];
    let declared: String = open_tag
        .split_whitespace()
        .filter(|part| part.starts_with("xmlns"))
        .map(|part| format!(" {part}"))
        .collect();
    // Keep the original graphic frame, relationship namespace, rotation and extension payload.
    let frame_tag = format!("<{pre}graphicFrame");
    let Some(frame_start) = old.find(&frame_tag) else {
        return xml.to_owned();
    };
    let Some(frame_end) = old.rfind("</") else {
        return xml.to_owned();
    };
    let payload = &old[frame_start..frame_end];
    let p = pre;
    let client_data_suffix = if payload.contains("clientData") {
        String::new()
    } else {
        format!("<{p}clientData/>")
    };
    let new = match placement {
        crate::charts::ChartPlacement::FreeSize {
            col_off,
            row_off,
            width_emu,
            height_emu,
        } => format!(
            "<{p}oneCellAnchor{declared}><{p}from><{p}col>{c1}</{p}col><{p}colOff>{col_off}</{p}colOff><{p}row>{r1}</{p}row><{p}rowOff>{row_off}</{p}rowOff></{p}from><{p}ext cx=\"{width_emu}\" cy=\"{height_emu}\"/>{payload}{client_data_suffix}</{p}oneCellAnchor>"
        ),
        crate::charts::ChartPlacement::CellFit => format!(
            "<{p}twoCellAnchor{declared} editAs=\"twoCell\"><{p}from><{p}col>{c1}</{p}col><{p}colOff>0</{p}colOff><{p}row>{r1}</{p}row><{p}rowOff>0</{p}rowOff></{p}from><{p}to><{p}col>{c2}</{p}col><{p}colOff>0</{p}colOff><{p}row>{r2}</{p}row><{p}rowOff>0</{p}rowOff></{p}to>{payload}{client_data_suffix}</{p}twoCellAnchor>"
        ),
    };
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

fn frame_transform_tag(fragment: &str) -> Option<std::ops::Range<usize>> {
    let open = fragment.find("<xdr:xfrm").or_else(|| fragment.find("<xfrm"))?;
    Some(open..open + fragment[open..].find('>')? + 1)
}

fn parse_frame_lock_aspect(fragment: &str) -> bool {
    let Some(open) = fragment
        .find("<a:graphicFrameLocks")
        .or_else(|| fragment.find("<graphicFrameLocks"))
    else {
        return false;
    };
    let Some(gt) = fragment[open..].find('>') else {
        return false;
    };
    let tag = &fragment[open..=open + gt];
    crate::charts::extract_attr(tag, "noChangeAspect")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

pub(crate) fn chart_frame_layouts(xml: &str) -> Vec<(i32, usize, bool)> {
    let mut pictures = 0;
    drawing_spans(xml)
        .into_iter()
        .filter_map(|(a, b, ch)| {
            if !ch {
                pictures += 1;
                return None;
            }
            let fragment = &xml[a..b];
            let rotation = frame_transform_tag(fragment)
                .and_then(|range| crate::charts::extract_attr(&fragment[range], "rot"))
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            let lock_aspect = parse_frame_lock_aspect(fragment);
            Some((rotation, pictures, lock_aspect))
        })
        .collect()
}

fn set_frame_rotation(fragment: &mut String, rotation: i32) {
    let Some(range) = frame_transform_tag(fragment) else {
        return;
    };
    let tag = &fragment[range.clone()];
    let updated = if let Some(val) = crate::charts::extract_attr(tag, "rot") {
        tag.replace(&format!("rot=\"{val}\""), &format!("rot=\"{rotation}\""))
    } else {
        let suffix = if tag.ends_with("/>") { "/>" } else { ">" };
        format!("{} rot=\"{rotation}\"{suffix}", tag.trim_end_matches(suffix))
    };
    fragment.replace_range(range, &updated);
}

fn set_frame_lock_aspect(fragment: &mut String, lock_aspect: bool) {
    if let Some(open) = fragment
        .find("<a:graphicFrameLocks")
        .or_else(|| fragment.find("<graphicFrameLocks"))
        && let Some(gt) = fragment[open..].find('>')
    {
        let range = open..open + gt + 1;
        let tag = &fragment[range.clone()];
        let val = if lock_aspect { "1" } else { "0" };
        let updated = if let Some(old) = crate::charts::extract_attr(tag, "noChangeAspect") {
            tag.replace(
                &format!("noChangeAspect=\"{old}\""),
                &format!("noChangeAspect=\"{val}\""),
            )
        } else if lock_aspect {
            let suffix = if tag.ends_with("/>") { "/>" } else { ">" };
            format!(
                "{} noChangeAspect=\"1\"{suffix}",
                tag.trim_end_matches(suffix)
            )
        } else {
            return;
        };
        fragment.replace_range(range, &updated);
        return;
    }
    if !lock_aspect {
        return;
    }
    let pre = if fragment.contains("<xdr:") { "xdr:" } else { "" };
    let empty_tag = format!("<{pre}cNvGraphicFramePr/>");
    if let Some(pos) = fragment.find(&empty_tag) {
        let repl = format!(
            "<{pre}cNvGraphicFramePr><a:graphicFrameLocks noChangeAspect=\"1\"/></{pre}cNvGraphicFramePr>"
        );
        fragment.replace_range(pos..pos + empty_tag.len(), &repl);
        return;
    }
    let open_pat = format!("<{pre}cNvGraphicFramePr");
    if let Some(pos) = fragment.find(&open_pat)
        && let Some(gt) = fragment[pos..].find('>')
    {
        let tag = &fragment[pos..=pos + gt];
        if tag.ends_with("/>") {
            let attrs = tag
                .trim_start_matches(&open_pat)
                .trim_end_matches("/>");
            let repl = format!(
                "<{pre}cNvGraphicFramePr{attrs}><a:graphicFrameLocks noChangeAspect=\"1\"/></{pre}cNvGraphicFramePr>"
            );
            fragment.replace_range(pos..=pos + gt, &repl);
        } else {
            fragment.insert_str(
                pos + gt + 1,
                "<a:graphicFrameLocks noChangeAspect=\"1\"/>",
            );
        }
    }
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
    let spans = drawing_spans(&xml);
    let chart_spans: Vec<_> = spans
        .iter()
        .filter_map(|&(a, b, ch)| ch.then_some((a, b)))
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
    for &(a, b, chart) in &spans {
        if !chart {
            order.push((pi, 1, xml[a..b].to_owned()));
            pi += 1;
        }
    }
    for w in wanted {
        let src = original
            .iter()
            .position(|ch| ch.part == w.part)
            .context("图表关系已改变")?;
        let (from, to) = chart_spans[src];
        let mut fragment = if original[src].anchor_matches_layout(w.anchor, w.placement) {
            xml[from..to].to_owned()
        } else {
            rewrite_chart_anchor_xml(&xml[from..to], 0, w.anchor, w.placement)
        };
        if original[src].rotation != w.rotation {
            set_frame_rotation(&mut fragment, w.rotation);
        }
        if original[src].lock_aspect != w.lock_aspect {
            set_frame_lock_aspect(&mut fragment, w.lock_aspect);
        }
        order.push((w.picture_depth.min(count), 0, fragment));
    }
    order.sort_by_key(|entry| (entry.0, entry.1));
    let mut out = String::with_capacity(xml.len());
    let mut cursor = 0;
    for ((start, end, _), (_, _, block)) in spans.into_iter().zip(order) {
        out.push_str(&xml[cursor..start]);
        out.push_str(&block);
        cursor = end;
    }
    out.push_str(&xml[cursor..]);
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
}
