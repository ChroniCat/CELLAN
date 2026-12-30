//! 出版级高清矢量 SVG 图表导出引擎（纯 Rust 零外部依赖）。
//!
//! 共享 `chart_engine` 的主题配色、Nice Ticks、回归趋势线、误差线、参考线/目标带、
//! 瀑布/漏斗/树图/直方图/箱线图与牵引线防撞排版算法，直接生成可直接嵌入 PPT / Word / 研报的高清 `.svg`。

use crate::chart_engine::{
    box_whisker_is_category_grouped, cap_funnel_stages_for_height, chart_has_visible_data_labels,
    chart_label_capabilities, compose_data_label, compute_axis_scale, compute_box_whisker,
    compute_error_bar_deltas, compute_funnel, compute_histogram, compute_insight_summary,
    compute_treemap, compute_trendline, waterfall_bars, decimate_xy_for_pixels,
    effective_label_position, format_chart_number, format_percent, layout_pie_callouts,
    pie_labels_use_callout, resolve_reference_line, series_rgb, theme_spec, ResolvedRefLine,
    WaterfallBarKind,
};
use crate::charts::{Chart, ChartKind, LineDash, RefLineAxis, Series};
use crate::model::DateSystem;
use std::fmt::Write as _;

fn hex(c: [u8; 3]) -> String {
    format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

fn contrast_hex(c: [u8; 3]) -> &'static str {
    let lum = 0.299 * c[0] as f32 + 0.587 * c[1] as f32 + 0.114 * c[2] as f32;
    if lum > 155.0 { "#0F172A" } else { "#FFFFFF" }
}

fn svg_ser_name(s: &Series, si: usize) -> String {
    if s.name.is_empty() {
        format!("系列 {}", si + 1)
    } else {
        s.name.clone()
    }
}

fn svg_cat_name(s: &Series, i: usize) -> String {
    s.cats
        .get(i)
        .filter(|c| !c.is_empty())
        .cloned()
        .unwrap_or_else(|| format!("{}", i + 1))
}

fn svg_val_fmt<'a>(chart: &'a Chart, s: &Series, raw_y1_fmt: &'a str) -> &'a str {
    if !chart.label_opts.num_fmt.is_empty() {
        chart.label_opts.num_fmt.as_str()
    } else if s.secondary {
        chart.y2_axis.num_fmt.as_str()
    } else {
        raw_y1_fmt
    }
}

fn svg_point_label_pos(x: f32, y: f32, pos_code: &str, offset: f32) -> (f32, f32, &'static str) {
    match pos_code {
        "b" | "inBase" => (x, y + offset + 7.0, "middle"),
        "l" => (x - offset, y + 3.5, "end"),
        "r" => (x + offset, y + 3.5, "start"),
        "ctr" => (x, y + 3.5, "middle"),
        _ => (x, y - offset, "middle"),
    }
}

fn dash_attr(d: LineDash) -> &'static str {
    match d {
        LineDash::Solid => "",
        LineDash::Dash => " stroke-dasharray=\"6,4\"",
        LineDash::Dot => " stroke-dasharray=\"2,3\"",
        LineDash::DashDot => " stroke-dasharray=\"6,3,2,3\"",
    }
}

/// 将任意图表导出为独立高清矢量 SVG 字符串
pub fn render_chart_svg(chart: &Chart, width: f32, height: f32, sys: DateSystem) -> String {
    let chart_cow = chart.effective_for_display();
    let chart = chart_cow.as_ref();
    let (width, height) = if width.is_finite() && height.is_finite() && width > 0. && height > 0. {
        (width.max(1.), height.max(1.))
    } else {
        (240., 180.)
    };
    let factor = (240.0 / width).max(180.0 / height).max(1.);
    let (w, h) = (width * factor, height * factor);
    let mut th = theme_spec(chart.style.theme);
    crate::chart_engine::apply_custom_style_to_theme(&mut th, &chart.style);
    let font_scale = chart.style.effective_font_scale();
    let mut out = String::with_capacity(8192);
    let _ = writeln!(
        out,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width:.0}\" height=\"{height:.0}\" viewBox=\"0 0 {w:.0} {h:.0}\" \
         style=\"font-family: 'Microsoft YaHei UI', 'PingFang SC', 'Segoe UI', sans-serif;\">"
    );
    let border_w = chart.style.effective_border_width_px();
    let show_border = !chart.style.no_border
        && (!chart.style.transparent_bg
            || chart.style.border_color.is_some()
            || chart.style.border_width_pt > 0.0);
    if !chart.style.transparent_bg || show_border {
        let fill_attr = if chart.style.transparent_bg {
            "none".to_owned()
        } else {
            hex(th.bg)
        };
        let (stroke_attr, sw_attr) = if show_border {
            (hex(th.border), format!("{border_w:.2}"))
        } else {
            ("none".to_owned(), "0".to_owned())
        };
        let _ = writeln!(
            out,
            "<rect x=\"0.5\" y=\"0.5\" width=\"{:.1}\" height=\"{:.1}\" rx=\"8\" fill=\"{fill_attr}\" stroke=\"{stroke_attr}\" stroke-width=\"{sw_attr}\"/>",
            w - 1.0,
            h - 1.0,
        );
    }

    let mut top = 16.0f32;
    if !chart.title.is_empty() {
        let fs = (15.0 * font_scale).clamp(10.0, 26.0);
        let _ = writeln!(
            out,
            "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"{fs:.1}\" font-weight=\"700\" fill=\"{}\">{}</text>",
            w * 0.5,
            top + fs * 0.93,
            hex(th.title_fg),
            crate::xml_text::text(&chart.title)
        );
        top += fs * 1.6;
    }
    if !chart.subtitle.is_empty() {
        let fs = (11.0 * font_scale).clamp(8.0, 20.0);
        let _ = writeln!(
            out,
            "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"{fs:.1}\" fill=\"{}\">{}</text>",
            w * 0.5,
            top + fs * 0.91,
            hex(th.subtitle_fg),
            crate::xml_text::text(&chart.subtitle)
        );
        top += fs * 1.63;
    }

    let mut bottom = h - 14.0;
    if chart.analytics.show_summary_bar
        && let Some(sum) = compute_insight_summary(chart, sys)
    {
        let _ = writeln!(
            out,
            "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"10\" fill=\"{}\">{}</text>",
            w * 0.5,
            bottom,
            hex(th.muted_fg),
            crate::xml_text::text(&sum.text)
        );
        bottom -= 18.0;
    }

    let vis_series: Vec<_> = chart.visible_plot_series().collect();

    // 图例（支持全部图型与 t/b/l/r 四个方位）
    let mut left_extra = 0.0f32;
    let mut right_pad = 22.0f32;
    if chart.legend && !vis_series.is_empty() && !matches!(chart.kind, ChartKind::Unknown) {
        let mut leg_entries: Vec<(String, String)> = Vec::new();
        match chart.kind {
            ChartKind::Pie | ChartKind::Doughnut => {
                if let Some((_, s)) = vis_series.first() {
                    for (i, &v) in s.vals.iter().enumerate() {
                        if !v.is_finite() || v <= 0.0 {
                            continue;
                        }
                        let lbl = s
                            .cats
                            .get(i)
                            .filter(|c| !c.is_empty())
                            .cloned()
                            .unwrap_or_else(|| format!("项 {}", i + 1));
                        leg_entries.push((lbl, hex(th.palette[i % th.palette.len()])));
                        if leg_entries.len() >= 10 {
                            break;
                        }
                    }
                }
            }
            ChartKind::Waterfall => {
                leg_entries.push(("增加".into(), hex(th.pos_color)));
                leg_entries.push(("减少".into(), hex(th.neg_color)));
                leg_entries.push(("汇总".into(), hex(th.total_color)));
            }
            ChartKind::Funnel => {
                if let Some((_, s)) = vis_series.first() {
                    for (i, st) in compute_funnel(s).into_iter().take(10).enumerate() {
                        leg_entries.push((st.label, hex(th.palette[i % th.palette.len()])));
                    }
                }
            }
            ChartKind::Treemap => {
                if let Some((_, s)) = vis_series.first() {
                    for (i, t) in compute_treemap(s, 0.0, 0.0, 100.0, 100.0).into_iter().take(10).enumerate() {
                        leg_entries.push((t.label, hex(th.palette[i % th.palette.len()])));
                    }
                }
            }
            ChartKind::Histogram => {
                if let Some((_, s)) = vis_series.first() {
                    let lbl = if s.name.is_empty() { "频数".into() } else { s.name.clone() };
                    leg_entries.push((lbl, hex(series_rgb(chart, 0))));
                    if chart.analytics.show_pareto_line {
                        leg_entries.push(("累积占比".into(), hex(th.palette[1])));
                    }
                }
            }
            _ => {
                for &(si, s) in vis_series.iter().take(10) {
                    leg_entries.push((svg_ser_name(s, si), hex(series_rgb(chart, si))));
                }
            }
        }
        if !leg_entries.is_empty() {
            match chart.legend_pos.as_str() {
                "r" => {
                    right_pad = 104.0;
                    let mut ly = top + 16.0;
                    for (name, c) in &leg_entries {
                        let _ = writeln!(
                            out,
                            "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"10\" height=\"10\" rx=\"2\" fill=\"{c}\"/>",
                            w - right_pad + 10.0,
                            ly - 8.0
                        );
                        let _ = writeln!(
                            out,
                            "<text x=\"{:.1}\" y=\"{:.1}\" font-size=\"11\" fill=\"{}\">{}</text>",
                            w - right_pad + 24.0,
                            ly + 1.0,
                            hex(th.text_fg),
                            crate::xml_text::text(name)
                        );
                        ly += 18.0;
                    }
                }
                "l" => {
                    left_extra = 96.0;
                    let mut ly = top + 16.0;
                    for (name, c) in &leg_entries {
                        let _ = writeln!(
                            out,
                            "<rect x=\"12.0\" y=\"{:.1}\" width=\"10\" height=\"10\" rx=\"2\" fill=\"{c}\"/>",
                            ly - 8.0
                        );
                        let _ = writeln!(
                            out,
                            "<text x=\"26.0\" y=\"{:.1}\" font-size=\"11\" fill=\"{}\">{}</text>",
                            ly + 1.0,
                            hex(th.text_fg),
                            crate::xml_text::text(name)
                        );
                        ly += 18.0;
                    }
                }
                "t" => {
                    let mut lx = 24.0f32;
                    let ly = top + 12.0;
                    for (name, c) in leg_entries.iter().take(8) {
                        let _ = writeln!(
                            out,
                            "<rect x=\"{lx:.1}\" y=\"{:.1}\" width=\"10\" height=\"10\" rx=\"2\" fill=\"{c}\"/>",
                            ly - 9.0
                        );
                        let _ = writeln!(
                            out,
                            "<text x=\"{:.1}\" y=\"{ly:.1}\" font-size=\"11\" fill=\"{}\">{}</text>",
                            lx + 14.0,
                            hex(th.text_fg),
                            crate::xml_text::text(name)
                        );
                        lx += 26.0 + (name.chars().count() as f32 * 9.0).min(110.0);
                        if lx > w - 60.0 {
                            break;
                        }
                    }
                    top += 22.0;
                }
                _ => {
                    let mut lx = 24.0f32;
                    let ly = bottom - 4.0;
                    for (name, c) in leg_entries.iter().take(8) {
                        let _ = writeln!(
                            out,
                            "<rect x=\"{lx:.1}\" y=\"{:.1}\" width=\"10\" height=\"10\" rx=\"2\" fill=\"{c}\"/>",
                            ly - 9.0
                        );
                        let _ = writeln!(
                            out,
                            "<text x=\"{:.1}\" y=\"{ly:.1}\" font-size=\"11\" fill=\"{}\">{}</text>",
                            lx + 14.0,
                            hex(th.text_fg),
                            crate::xml_text::text(name)
                        );
                        lx += 26.0 + (name.chars().count() as f32 * 9.0).min(110.0);
                        if lx > w - 60.0 {
                            break;
                        }
                    }
                    bottom -= 22.0;
                }
            }
        }
    }

    let has_y2 = chart.has_secondary_axis()
        && matches!(chart.kind, ChartKind::Combo | ChartKind::Column | ChartKind::Line);
    let left_pad = left_extra + if chart.kind.is_horizontal() { 82.0 } else { 58.0 };
    if has_y2 {
        right_pad = right_pad.max(56.0);
    }
    let px0 = left_pad;
    let py0 = top + 6.0;
    let pw = (w - left_pad - right_pad).max(60.0);
    let ph = (bottom - py0 - 28.0).max(50.0);

    match chart.kind {
        ChartKind::Pie | ChartKind::Doughnut => {
            render_pie_svg(&mut out, chart, &vis_series, px0, py0, pw, ph, sys);
        }
        ChartKind::Treemap => {
            if let Some((_, s)) = vis_series.first() {
                let tiles = compute_treemap(s, px0, py0, pw, ph);
                let caps = chart_label_capabilities(chart);
                let has_lbl = chart_has_visible_data_labels(chart);
                let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
                let raw_y_fmt = chart.effective_y_axis().num_fmt;
                let val_fmt = svg_val_fmt(chart, s, &raw_y_fmt);
                let ser_name = svg_ser_name(s, 0);
                for (i, t) in tiles.iter().enumerate() {
                    let col_rgb = th.palette[i % th.palette.len()];
                    let c = hex(col_rgb);
                    let fg = contrast_hex(col_rgb);
                    let _ = writeln!(
                        out,
                        "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{:.1}\" rx=\"3\" fill=\"{c}\" stroke=\"{}\" stroke-width=\"1.5\"/>",
                        t.x,
                        t.y,
                        t.w.max(1.0),
                        t.h.max(1.0),
                        hex(th.bg)
                    );
                    if has_lbl && t.w > 28.0 && t.h > 18.0 {
                        let mut l1 = Vec::new();
                        if caps.supports_series && chart.label_opts.show_ser {
                            l1.push(ser_name.as_str());
                        }
                        if caps.supports_category && chart.label_opts.show_cat && !t.label.is_empty() {
                            l1.push(t.label.as_str());
                        }
                        let line1 = l1.join(" · ");
                        let val_s = format_chart_number(t.value, val_fmt, sys);
                        let pct_s = format_percent(t.share);
                        let mut l2 = Vec::new();
                        if caps.supports_value && chart.show_labels {
                            l2.push(val_s.as_str());
                        }
                        if caps.supports_percent && chart.label_opts.show_pct {
                            l2.push(pct_s.as_str());
                        }
                        let line2 = l2.join(" · ");
                        let (y1, y2) = match pos_code {
                            "inEnd" => (t.y + 14.0, t.y + 27.0),
                            "inBase" => (t.y + t.h - 19.0, t.y + t.h - 6.0),
                            _ => (t.y + t.h * 0.5 - 2.0, t.y + t.h * 0.5 + 12.0),
                        };
                        if !line1.is_empty() && !line2.is_empty() && t.h > 32.0 {
                            let _ = writeln!(
                                out,
                                "<text x=\"{:.1}\" y=\"{y1:.1}\" text-anchor=\"middle\" font-size=\"11\" font-weight=\"600\" fill=\"{fg}\">{}</text>",
                                t.x + t.w * 0.5,
                                crate::xml_text::text(&line1)
                            );
                            let _ = writeln!(
                                out,
                                "<text x=\"{:.1}\" y=\"{y2:.1}\" text-anchor=\"middle\" font-size=\"10\" fill=\"{fg}\" fill-opacity=\"0.88\">{}</text>",
                                t.x + t.w * 0.5,
                                crate::xml_text::text(&line2)
                            );
                        } else {
                            let single = if !line1.is_empty() && !line2.is_empty() {
                                format!("{line1} · {line2}")
                            } else if !line1.is_empty() {
                                line1
                            } else {
                                line2
                            };
                            if !single.is_empty() {
                                let y = match pos_code {
                                    "inEnd" => t.y + 14.0,
                                    "inBase" => t.y + t.h - 6.0,
                                    _ => t.y + t.h * 0.5 + 4.0,
                                };
                                let _ = writeln!(
                                    out,
                                    "<text x=\"{:.1}\" y=\"{y:.1}\" text-anchor=\"middle\" font-size=\"11\" font-weight=\"600\" fill=\"{fg}\">{}</text>",
                                    t.x + t.w * 0.5,
                                    crate::xml_text::text(&single)
                                );
                            }
                        }
                    }
                }
            }
        }
        ChartKind::Funnel => {
            if let Some((_, s)) = vis_series.first() {
                let raw_stages = compute_funnel(s);
                let stages = cap_funnel_stages_for_height(&raw_stages, ph);
                let n = stages.len().max(1);
                let row_h = (ph / n as f32).min(48.0);
                let y_off = py0 + (ph - row_h * n as f32) * 0.5;
                let cx = px0 + pw * 0.5;
                let caps = chart_label_capabilities(chart);
                let has_lbl = chart_has_visible_data_labels(chart) && row_h >= 10.0;
                let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
                let raw_y_fmt = chart.effective_y_axis().num_fmt;
                let val_fmt = svg_val_fmt(chart, s, &raw_y_fmt);
                let ser_name = svg_ser_name(s, 0);
                for (i, st) in stages.iter().enumerate() {
                    let w_top = pw * 0.68 * st.width_frac as f32;
                    let w_bot = stages
                        .get(i + 1)
                        .map(|nx| pw * 0.68 * nx.width_frac as f32)
                        .unwrap_or(w_top * 0.82);
                    let y1 = y_off + i as f32 * row_h + 2.0;
                    let y2 = y1 + row_h - 4.0;
                    let col_rgb = th.palette[i % th.palette.len()];
                    let c = hex(col_rgb);
                    let _ = writeln!(
                        out,
                        "<polygon points=\"{:.1},{:.1} {:.1},{:.1} {:.1},{:.1} {:.1},{:.1}\" fill=\"{c}\"/>",
                        cx - w_top * 0.5,
                        y1,
                        cx + w_top * 0.5,
                        y1,
                        cx + w_bot * 0.5,
                        y2,
                        cx - w_bot * 0.5,
                        y2
                    );
                    if has_lbl {
                        let val_s = format_chart_number(st.value, val_fmt, sys);
                        let pct_s = st
                            .step_conv
                            .map(|cv| format!("转化 {}", format_percent(cv)))
                            .or_else(|| st.total_conv.map(format_percent));
                        let txt = compose_data_label(
                            chart,
                            caps,
                            Some(&ser_name),
                            Some(&st.label),
                            Some(&val_s),
                            pct_s.as_deref(),
                            " · ",
                        );
                        if !txt.is_empty() {
                            if pos_code == "outEnd" {
                                let _ = writeln!(
                                    out,
                                    "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"start\" font-size=\"10.5\" fill=\"{}\">{}</text>",
                                    cx + w_top.max(w_bot) * 0.5 + 8.0,
                                    (y1 + y2) * 0.5 + 3.5,
                                    hex(th.text_fg),
                                    crate::xml_text::text(&txt)
                                );
                            } else {
                                let _ = writeln!(
                                    out,
                                    "<text x=\"{cx:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"11\" font-weight=\"600\" fill=\"{}\">{}</text>",
                                    (y1 + y2) * 0.5 + 4.0,
                                    contrast_hex(col_rgb),
                                    crate::xml_text::text(&txt)
                                );
                            }
                        }
                    }
                }
            }
        }
        ChartKind::Radar => {
            render_radar_svg(&mut out, chart, &vis_series, px0, py0, pw, ph, sys);
        }
        ChartKind::Waterfall => {
            if let Some((_, s)) = vis_series.first() {
                let bars = waterfall_bars(s, &chart.analytics.waterfall_totals, &chart.analytics.waterfall_deltas);
                let mut dmin = 0.0f64;
                let mut dmax = 0.0f64;
                for b in &bars {
                    dmin = dmin.min(b.y_start).min(b.y_end);
                    dmax = dmax.max(b.y_start).max(b.y_end);
                }
                let y_ax = chart.effective_y_axis();
                let sc = compute_axis_scale(dmin, dmax, &y_ax, true, 6);
                draw_cartesian_grid_svg(&mut out, chart, &sc, px0, py0, pw, ph, sys);
                let n = bars.len().max(1);
                let slot = pw / n as f32;
                let bw = (slot * 0.62).max(6.0);
                let caps = chart_label_capabilities(chart);
                let has_lbl = chart_has_visible_data_labels(chart);
                let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
                let val_fmt = svg_val_fmt(chart, s, &y_ax.num_fmt);
                let ser_name = svg_ser_name(s, 0);
                for (i, b) in bars.iter().enumerate() {
                    let bx = px0 + i as f32 * slot + (slot - bw) * 0.5;
                    let ya = py0 + ph * (1.0 - sc.norm(b.y_start));
                    let yb = py0 + ph * (1.0 - sc.norm(b.y_end));
                    let top_y = ya.min(yb);
                    let bh = (ya - yb).abs().max(2.0);
                    let col = match b.kind {
                        WaterfallBarKind::Increase => th.pos_color,
                        WaterfallBarKind::Decrease => th.neg_color,
                        WaterfallBarKind::Total => th.total_color,
                    };
                    let rx = if chart.style.rounded_bars { 3.0 } else { 0.0 };
                    let _ = writeln!(
                        out,
                        "<rect x=\"{bx:.1}\" y=\"{top_y:.1}\" width=\"{bw:.1}\" height=\"{bh:.1}\" rx=\"{rx}\" fill=\"{}\"/>",
                        hex(col)
                    );
                    if i + 1 < bars.len() {
                        let nx = px0 + (i + 1) as f32 * slot + (slot - bw) * 0.5;
                        let _ = writeln!(
                            out,
                            "<line x1=\"{:.1}\" y1=\"{yb:.1}\" x2=\"{nx:.1}\" y2=\"{yb:.1}\" stroke=\"{}\" stroke-width=\"1\" stroke-dasharray=\"3,3\"/>",
                            bx + bw,
                            hex(th.axis_line)
                        );
                    }
                    let _ = writeln!(
                        out,
                        "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"10\" fill=\"{}\">{}</text>",
                        bx + bw * 0.5,
                        py0 + ph + 15.0,
                        hex(th.text_fg),
                        crate::xml_text::text(&b.label)
                    );
                    if has_lbl {
                        let prefix = match b.kind {
                            WaterfallBarKind::Increase if b.delta > 0.0 => "+",
                            _ => "",
                        };
                        let val_s = format!("{prefix}{}", format_chart_number(b.delta, val_fmt, sys));
                        let lbl = compose_data_label(
                            chart,
                            caps,
                            Some(&ser_name),
                            Some(&b.label),
                            Some(&val_s),
                            None,
                            " · ",
                        );
                        if !lbl.is_empty() {
                            let (ly, fill) = match pos_code {
                                "ctr" => (top_y + bh * 0.5 + 3.5, contrast_hex(col).to_string()),
                                "inEnd" => (top_y + 12.0, contrast_hex(col).to_string()),
                                "inBase" => (top_y + bh - 4.0, contrast_hex(col).to_string()),
                                _ => (
                                    if b.kind == WaterfallBarKind::Decrease {
                                        top_y + bh + 11.0
                                    } else {
                                        top_y - 4.0
                                    },
                                    hex(col),
                                ),
                            };
                            let _ = writeln!(
                                out,
                                "<text x=\"{:.1}\" y=\"{ly:.1}\" text-anchor=\"middle\" font-size=\"10\" font-weight=\"600\" fill=\"{fill}\">{}</text>",
                                bx + bw * 0.5,
                                crate::xml_text::text(&lbl)
                            );
                        }
                    }
                }
            }
        }
        ChartKind::Histogram => {
            if let Some((_, s)) = vis_series.first() {
                let bins = compute_histogram(s, chart.analytics.hist_bins, chart.analytics.show_pareto_line);
                let max_c = bins.iter().map(|b| b.count).max().unwrap_or(1) as f64;
                let total_c = bins.iter().map(|b| b.count).sum::<usize>().max(1) as f64;
                let y_ax = chart.effective_y_axis();
                let sc = compute_axis_scale(0.0, max_c, &y_ax, true, 6);
                draw_cartesian_grid_svg(&mut out, chart, &sc, px0, py0, pw, ph, sys);
                let n = bins.len().max(1);
                let slot = pw / n as f32;
                let col_rgb = series_rgb(chart, 0);
                let col = hex(col_rgb);
                let caps = chart_label_capabilities(chart);
                let has_lbl = chart_has_visible_data_labels(chart);
                let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
                let ser_name = if s.name.is_empty() { "频数".to_string() } else { s.name.clone() };
                let mut pareto_pts = String::new();
                for (i, b) in bins.iter().enumerate() {
                    let bx = px0 + i as f32 * slot + 1.5;
                    let bw = (slot - 3.0).max(2.0);
                    let vy = py0 + ph * (1.0 - sc.norm(b.count as f64));
                    let bh = (py0 + ph - vy).max(1.0);
                    let _ = writeln!(
                        out,
                        "<rect x=\"{bx:.1}\" y=\"{vy:.1}\" width=\"{bw:.1}\" height=\"{bh:.1}\" rx=\"2\" fill=\"{col}\"/>"
                    );
                    let cx = bx + bw * 0.5;
                    if has_lbl {
                        let cnt_s = b.count.to_string();
                        let pct_s = format_percent(b.count as f64 / total_c);
                        let lbl = compose_data_label(
                            chart,
                            caps,
                            Some(&ser_name),
                            Some(&b.label),
                            Some(&cnt_s),
                            Some(&pct_s),
                            " · ",
                        );
                        if !lbl.is_empty() {
                            let (ly, fill) = match pos_code {
                                "ctr" => (vy + bh * 0.5 + 3.5, contrast_hex(col_rgb).to_string()),
                                "inEnd" => (vy + 12.0, contrast_hex(col_rgb).to_string()),
                                "inBase" => (vy + bh - 4.0, contrast_hex(col_rgb).to_string()),
                                _ => (vy - 4.0, hex(th.text_fg)),
                            };
                            let _ = writeln!(
                                out,
                                "<text x=\"{cx:.1}\" y=\"{ly:.1}\" text-anchor=\"middle\" font-size=\"10\" fill=\"{fill}\">{}</text>",
                                crate::xml_text::text(&lbl)
                            );
                        }
                    }
                    if chart.analytics.show_pareto_line {
                        let py = py0 + ph * (1.0 - b.cum_pct as f32);
                        let _ = write!(pareto_pts, "{cx:.1},{py:.1} ");
                    }
                    if n <= 12 || i % (n / 10).max(1) == 0 {
                        let _ = writeln!(
                            out,
                            "<text x=\"{cx:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"9\" fill=\"{}\">{}</text>",
                            py0 + ph + 14.0,
                            hex(th.text_fg),
                            crate::xml_text::text(&b.label)
                        );
                    }
                }
                if chart.analytics.show_pareto_line && !pareto_pts.is_empty() {
                    let pcol = hex(th.palette[1]);
                    let _ = writeln!(
                        out,
                        "<polyline fill=\"none\" stroke=\"{pcol}\" stroke-width=\"2\" points=\"{pareto_pts}\"/>"
                    );
                }
            }
        }
        ChartKind::BoxWhisker => {
            let boxes = compute_box_whisker(chart);
            let mut dmin = f64::INFINITY;
            let mut dmax = f64::NEG_INFINITY;
            for b in &boxes {
                dmin = dmin.min(b.whisker_lo);
                dmax = dmax.max(b.whisker_hi);
                for &o in &b.outliers {
                    dmin = dmin.min(o);
                    dmax = dmax.max(o);
                }
            }
            let y_ax = chart.effective_y_axis();
            let sc = compute_axis_scale(dmin, dmax, &y_ax, false, 6);
            draw_cartesian_grid_svg(&mut out, chart, &sc, px0, py0, pw, ph, sys);
            let n = boxes.len().max(1);
            let slot = pw / n as f32;
            let bw = (slot * 0.44).clamp(12.0, 56.0);
            let caps = chart_label_capabilities(chart);
            let has_lbl = chart_has_visible_data_labels(chart);
            let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
            let grouped = box_whisker_is_category_grouped(chart);
            let single_ser = vis_series
                .first()
                .map(|&(si, s)| svg_ser_name(s, si))
                .unwrap_or_default();
            let val_fmt = if !chart.label_opts.num_fmt.is_empty() {
                chart.label_opts.num_fmt.as_str()
            } else {
                y_ax.num_fmt.as_str()
            };
            for (i, b) in boxes.iter().enumerate() {
                let cx = px0 + (i as f32 + 0.5) * slot;
                let y_of = |v: f64| py0 + ph * (1.0 - sc.norm(v));
                let col = hex(b
                    .series_index
                    .map_or(th.palette[i % th.palette.len()], |si| series_rgb(chart, si)));
                let y_lo = y_of(b.whisker_lo);
                let y_hi = y_of(b.whisker_hi);
                let y_q1 = y_of(b.q1);
                let y_q3 = y_of(b.q3);
                let y_med = y_of(b.median);
                let y_mean = y_of(b.mean);
                let _ = writeln!(
                    out,
                    "<line x1=\"{cx:.1}\" y1=\"{y_lo:.1}\" x2=\"{cx:.1}\" y2=\"{y_hi:.1}\" stroke=\"{col}\" stroke-width=\"1.5\"/>"
                );
                let _ = writeln!(
                    out,
                    "<line x1=\"{:.1}\" y1=\"{y_lo:.1}\" x2=\"{:.1}\" y2=\"{y_lo:.1}\" stroke=\"{col}\" stroke-width=\"1.5\"/>",
                    cx - bw * 0.3,
                    cx + bw * 0.3
                );
                let _ = writeln!(
                    out,
                    "<line x1=\"{:.1}\" y1=\"{y_hi:.1}\" x2=\"{:.1}\" y2=\"{y_hi:.1}\" stroke=\"{col}\" stroke-width=\"1.5\"/>",
                    cx - bw * 0.3,
                    cx + bw * 0.3
                );
                let _ = writeln!(
                    out,
                    "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"{bw:.1}\" height=\"{:.1}\" rx=\"2\" fill=\"{col}\" fill-opacity=\"0.25\" stroke=\"{col}\" stroke-width=\"1.6\"/>",
                    cx - bw * 0.5,
                    y_q3.min(y_q1),
                    (y_q1 - y_q3).abs().max(2.0)
                );
                let _ = writeln!(
                    out,
                    "<line x1=\"{:.1}\" y1=\"{y_med:.1}\" x2=\"{:.1}\" y2=\"{y_med:.1}\" stroke=\"{col}\" stroke-width=\"2.4\"/>",
                    cx - bw * 0.5,
                    cx + bw * 0.5
                );
                let _ = writeln!(
                    out,
                    "<circle cx=\"{cx:.1}\" cy=\"{y_mean:.1}\" r=\"3\" fill=\"#FFFFFF\" stroke=\"{col}\" stroke-width=\"1.5\"/>"
                );
                let mut seen_outlier_y: std::collections::HashSet<i32> =
                    std::collections::HashSet::new();
                for &ov in &b.outliers {
                    let yo = y_of(ov);
                    let py_bucket = yo.round() as i32;
                    if !seen_outlier_y.insert(py_bucket) {
                        continue;
                    }
                    let _ = writeln!(
                        out,
                        "<circle cx=\"{cx:.1}\" cy=\"{yo:.1}\" r=\"3\" fill=\"{col}\"/>"
                    );
                }
                if has_lbl {
                    let val_s = format_chart_number(b.median, val_fmt, sys);
                    let ser_s = if grouped { single_ser.as_str() } else { b.label.as_str() };
                    let cat_opt = grouped.then_some(b.label.as_str());
                    let lbl = compose_data_label(chart, caps, Some(ser_s), cat_opt, Some(&val_s), None, " · ");
                    if !lbl.is_empty() {
                        let (lx, ly, anchor) = match pos_code {
                            "b" => (cx, y_lo + 12.0, "middle"),
                            "l" => (cx - bw * 0.5 - 4.0, y_med + 3.5, "end"),
                            "r" => (cx + bw * 0.5 + 4.0, y_med + 3.5, "start"),
                            "ctr" => (cx, y_med + 3.5, "middle"),
                            _ => (cx, y_hi - 5.0, "middle"),
                        };
                        let _ = writeln!(
                            out,
                            "<text x=\"{lx:.1}\" y=\"{ly:.1}\" text-anchor=\"{anchor}\" font-size=\"10\" fill=\"{}\">{}</text>",
                            hex(th.text_fg),
                            crate::xml_text::text(&lbl)
                        );
                    }
                }
                let _ = writeln!(
                    out,
                    "<text x=\"{cx:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"10\" fill=\"{}\">{}</text>",
                    py0 + ph + 15.0,
                    hex(th.text_fg),
                    crate::xml_text::text(&b.label)
                );
            }
        }
        ChartKind::Scatter | ChartKind::Bubble => {
            render_scatter_bubble_svg(&mut out, chart, &vis_series, px0, py0, pw, ph, sys);
        }
        _ => {
            render_cartesian_svg(&mut out, chart, &vis_series, px0, py0, pw, ph, sys);
        }
    }

    let _ = writeln!(out, "</svg>");
    out
}

fn draw_cartesian_grid_svg(
    out: &mut String,
    chart: &Chart,
    sc: &crate::chart_engine::AxisScale,
    px0: f32,
    py0: f32,
    pw: f32,
    ph: f32,
    sys: DateSystem,
) {
    let th = theme_spec(chart.style.theme);
    let y_ax = chart.effective_y_axis();
    let _ = writeln!(
        out,
        "<rect x=\"{px0:.1}\" y=\"{py0:.1}\" width=\"{pw:.1}\" height=\"{ph:.1}\" fill=\"{}\"/>",
        hex(th.plot_bg)
    );
    for &t in &sc.ticks {
        let y = py0 + ph * (1.0 - sc.norm(t));
        if y_ax.show_major_grid {
            let _ = writeln!(
                out,
                "<line x1=\"{px0:.1}\" y1=\"{y:.1}\" x2=\"{:.1}\" y2=\"{y:.1}\" stroke=\"{}\" stroke-width=\"1\"/>",
                px0 + pw,
                hex(th.grid)
            );
        }
        if !y_ax.hidden {
            let lbl = format_chart_number(t, &y_ax.num_fmt, sys);
            let _ = writeln!(
                out,
                "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"end\" font-size=\"10\" fill=\"{}\">{}</text>",
                px0 - 6.0,
                y + 3.5,
                hex(th.muted_fg),
                crate::xml_text::text(&lbl)
            );
        }
    }
    if !chart.effective_x_axis().hidden {
        let _ = writeln!(
            out,
            "<line x1=\"{px0:.1}\" y1=\"{:.1}\" x2=\"{:.1}\" y2=\"{:.1}\" stroke=\"{}\" stroke-width=\"1.2\"/>",
            py0 + ph,
            px0 + pw,
            py0 + ph,
            hex(th.axis_line)
        );
    }
    if !y_ax.hidden && !y_ax.title.is_empty() {
        let _ = writeln!(
            out,
            "<text x=\"14\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"11\" fill=\"{}\" transform=\"rotate(-90 14 {:.1})\">{}</text>",
            py0 + ph * 0.5,
            hex(th.text_fg),
            py0 + ph * 0.5,
            crate::xml_text::text(&y_ax.title)
        );
    }
    let x_ax = chart.effective_x_axis();
    if !x_ax.hidden && !x_ax.title.is_empty() {
        let _ = writeln!(
            out,
            "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"11\" fill=\"{}\">{}</text>",
            px0 + pw * 0.5,
            py0 + ph + 26.0,
            hex(th.text_fg),
            crate::xml_text::text(&x_ax.title)
        );
    }
}

fn render_cartesian_svg(
    out: &mut String,
    chart: &Chart,
    vis: &[(usize, &Series)],
    px0: f32,
    py0: f32,
    pw: f32,
    ph: f32,
    sys: DateSystem,
) {
    if vis.is_empty() {
        return;
    }
    let th = theme_spec(chart.style.theme);
    let y_ax = chart.effective_y_axis();
    let cats: &[String] = vis.first().map(|(_, s)| s.cats.as_slice()).unwrap_or(&[]);
    let n = cats
        .len()
        .max(vis.iter().map(|(_, s)| s.vals.len()).max().unwrap_or(0))
        .max(1);

    let (dmin, dmax) = if chart.kind.is_percent_stacked() {
        crate::chart_engine::percent_stack_bounds(&vis)
    } else if chart.kind.is_stacked() {
        let mut lo = 0.0f64;
        let mut hi = 0.0f64;
        for i in 0..n {
            let mut pos = 0.0;
            let mut neg = 0.0;
            for (_, s) in vis.iter().filter(|(_, s)| !s.secondary) {
                if let Some(&v) = s.vals.get(i)
                    && v.is_finite()
                {
                    if v >= 0.0 {
                        pos += v;
                    } else {
                        neg += v;
                    }
                }
            }
            hi = hi.max(pos);
            lo = lo.min(neg);
        }
        (lo, hi)
    } else {
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for (_, s) in vis.iter().filter(|(_, s)| !s.secondary) {
            for &v in &s.vals {
                if v.is_finite() {
                    lo = lo.min(v);
                    hi = hi.max(v);
                } else if chart.kind == ChartKind::Line && chart.style.blank_policy == crate::charts::BlankPolicy::Zero {
                    // A plotted zero is part of the auto scale, even when all actual values are positive.
                    lo = lo.min(0.0);
                    hi = hi.max(0.0);
                }
            }
        }
        (lo, hi)
    };
    let mut y_ax_eff = y_ax.clone();
    if chart.kind.is_percent_stacked() && y_ax_eff.num_fmt.is_empty() {
        y_ax_eff.num_fmt = "0%".into();
    }
    let sc1 = compute_axis_scale(dmin, dmax, &y_ax_eff, !matches!(chart.kind, ChartKind::Line), 6);
    let sc2 = {
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for (_, s) in vis.iter().filter(|(_, s)| s.secondary) {
            for &v in &s.vals {
                if v.is_finite() {
                    lo = lo.min(v);
                    hi = hi.max(v);
                }
            }
        }
        compute_axis_scale(lo, hi, &chart.y2_axis, true, 6)
    };

    if chart.kind.is_horizontal() {
        let _ = writeln!(
            out,
            "<rect x=\"{px0:.1}\" y=\"{py0:.1}\" width=\"{pw:.1}\" height=\"{ph:.1}\" fill=\"{}\"/>",
            hex(th.plot_bg)
        );
        for &t in &sc1.ticks {
            let x = px0 + pw * sc1.norm(t);
            if y_ax_eff.show_major_grid {
                let _ = writeln!(
                    out,
                    "<line x1=\"{x:.1}\" y1=\"{py0:.1}\" x2=\"{x:.1}\" y2=\"{:.1}\" stroke=\"{}\" stroke-width=\"1\"/>",
                    py0 + ph,
                    hex(th.grid)
                );
            }
            if !y_ax_eff.hidden {
                let _ = writeln!(
                    out,
                    "<text x=\"{x:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"10\" fill=\"{}\">{}</text>",
                    py0 + ph + 14.0,
                    hex(th.muted_fg),
                    crate::xml_text::text(&format_chart_number(t, &y_ax_eff.num_fmt, sys))
                );
            }
        }
        let row_slot = ph / n as f32;
        let zero_x = px0 + pw * sc1.zero_norm();
        let mut pos_acc = vec![0.0f64; n];
        let mut neg_acc = vec![0.0f64; n];
        let totals: Vec<f64> = (0..n)
            .map(|i| {
                vis.iter()
                    .filter_map(|(_, s)| s.vals.get(i).copied().filter(|v| v.is_finite()))
                    .map(f64::abs)
                    .sum::<f64>()
                    .max(1e-12)
            })
            .collect();
        let caps = chart_label_capabilities(chart);
        let has_lbl = chart_has_visible_data_labels(chart);
        let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
        let lbl_stride = (n / 32).max(1);
        for (pos_i, &(si, s)) in vis.iter().enumerate() {
            let col_rgb = series_rgb(chart, si);
            let col = hex(col_rgb);
            let ser_name = svg_ser_name(s, si);
            let val_fmt = svg_val_fmt(chart, s, &y_ax.num_fmt);
            for (i, &raw) in s.vals.iter().enumerate().take(n) {
                if !raw.is_finite() {
                    continue;
                }
                let v = if chart.kind.is_percent_stacked() {
                    raw / totals[i]
                } else {
                    raw
                };
                let (bx, by, bw, bh) = if chart.kind.is_stacked() {
                    let (v0, v1) = if v >= 0.0 {
                        let a = pos_acc[i];
                        pos_acc[i] += v;
                        (a, pos_acc[i])
                    } else {
                        let a = neg_acc[i];
                        neg_acc[i] += v;
                        (neg_acc[i], a)
                    };
                    let x0 = px0 + pw * sc1.norm(v0);
                    let x1 = px0 + pw * sc1.norm(v1);
                    let bh = (row_slot * 0.68).max(2.0);
                    let y = py0 + i as f32 * row_slot + (row_slot - bh) * 0.5;
                    let x = x0.min(x1);
                    let bw = (x1 - x0).abs().max(1.0);
                    let _ = writeln!(
                        out,
                        "<rect x=\"{x:.1}\" y=\"{y:.1}\" width=\"{bw:.1}\" height=\"{bh:.1}\" fill=\"{col}\"/>"
                    );
                    (x, y, bw, bh)
                } else {
                    let bh = (row_slot * 0.76 / vis.len().max(1) as f32).max(2.0);
                    let y = py0 + i as f32 * row_slot + row_slot * 0.12 + bh * pos_i as f32;
                    let vx = px0 + pw * sc1.norm(v);
                    let x = zero_x.min(vx);
                    let bw = (vx - zero_x).abs().max(1.0);
                    let _ = writeln!(
                        out,
                        "<rect x=\"{x:.1}\" y=\"{y:.1}\" width=\"{bw:.1}\" height=\"{bh:.1}\" rx=\"2\" fill=\"{col}\"/>"
                    );
                    (x, y, bw, bh)
                };
                if has_lbl && i % lbl_stride == 0 {
                    let cat_s = svg_cat_name(s, i);
                    let val_s = format_chart_number(raw, val_fmt, sys);
                    let pct_s = chart.kind.is_stacked().then(|| format_percent(raw.abs() / totals[i]));
                    let lbl = compose_data_label(
                        chart,
                        caps,
                        Some(&ser_name),
                        Some(&cat_s),
                        Some(&val_s),
                        pct_s.as_deref(),
                        " · ",
                    );
                    if !lbl.is_empty() {
                        let eff = if pos_code.is_empty() {
                            if chart.kind.is_stacked() { "ctr" } else { "outEnd" }
                        } else {
                            pos_code
                        };
                        let (lx, anchor, fill) = match eff {
                            "ctr" => (bx + bw * 0.5, "middle", contrast_hex(col_rgb).to_string()),
                            "inEnd" => (
                                if raw >= 0.0 { bx + bw - 4.0 } else { bx + 4.0 },
                                if raw >= 0.0 { "end" } else { "start" },
                                contrast_hex(col_rgb).to_string(),
                            ),
                            "inBase" => (
                                if raw >= 0.0 { bx + 4.0 } else { bx + bw - 4.0 },
                                if raw >= 0.0 { "start" } else { "end" },
                                contrast_hex(col_rgb).to_string(),
                            ),
                            _ => (
                                if raw >= 0.0 { bx + bw + 4.0 } else { bx - 4.0 },
                                if raw >= 0.0 { "start" } else { "end" },
                                hex(th.text_fg),
                            ),
                        };
                        let _ = writeln!(
                            out,
                            "<text x=\"{lx:.1}\" y=\"{:.1}\" text-anchor=\"{anchor}\" font-size=\"10\" fill=\"{fill}\">{}</text>",
                            by + bh * 0.5 + 3.5,
                            crate::xml_text::text(&lbl)
                        );
                    }
                }
            }
        }
        if !chart.effective_x_axis().hidden {
            for (i, lbl) in cats.iter().enumerate().take(n) {
                let y = py0 + (i as f32 + 0.5) * row_slot + 3.5;
                let _ = writeln!(
                    out,
                    "<text x=\"{:.1}\" y=\"{y:.1}\" text-anchor=\"end\" font-size=\"10\" fill=\"{}\">{}</text>",
                    px0 - 6.0,
                    hex(th.text_fg),
                    crate::xml_text::text(lbl)
                );
            }
        }
        return;
    }

    draw_cartesian_grid_svg(out, chart, &sc1, px0, py0, pw, ph, sys);
    if chart.has_secondary_axis() && !chart.y2_axis.hidden {
        for &t in &sc2.ticks {
            let y = py0 + ph * (1.0 - sc2.norm(t));
            let _ = writeln!(
                out,
                "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"start\" font-size=\"10\" fill=\"{}\">{}</text>",
                px0 + pw + 6.0,
                y + 3.5,
                hex(th.muted_fg),
                crate::xml_text::text(&format_chart_number(t, &chart.y2_axis.num_fmt, sys))
            );
        }
    }

    // 参考线与目标警示带
    let all_primary_vals: Vec<f64> = vis
        .iter()
        .filter(|(_, s)| !s.secondary)
        .flat_map(|(_, s)| s.vals.iter().copied())
        .collect();
    for rl in &chart.ref_lines {
        let sc = if rl.axis == RefLineAxis::YSecondary {
            &sc2
        } else {
            &sc1
        };
        if let Some(res) = resolve_reference_line(rl, &all_primary_vals) {
            let col = hex(rl.color);
            match res {
                ResolvedRefLine::Line { value, label } => {
                    let y = py0 + ph * (1.0 - sc.norm(value));
                    let _ = writeln!(
                        out,
                        "<line x1=\"{px0:.1}\" y1=\"{y:.1}\" x2=\"{:.1}\" y2=\"{y:.1}\" stroke=\"{col}\" stroke-width=\"1.4\"{}/>",
                        px0 + pw,
                        dash_attr(rl.dash)
                    );
                    let _ = writeln!(
                        out,
                        "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"end\" font-size=\"9.5\" font-weight=\"600\" fill=\"{col}\">{}</text>",
                        px0 + pw - 4.0,
                        y - 3.0,
                        crate::xml_text::text(&label)
                    );
                }
                ResolvedRefLine::Band { low, high, label } => {
                    let y1 = py0 + ph * (1.0 - sc.norm(high));
                    let y2 = py0 + ph * (1.0 - sc.norm(low));
                    let _ = writeln!(
                        out,
                        "<rect x=\"{px0:.1}\" y=\"{:.1}\" width=\"{pw:.1}\" height=\"{:.1}\" fill=\"{col}\" fill-opacity=\"0.12\"/>",
                        y1.min(y2),
                        (y2 - y1).abs().max(1.0)
                    );
                    let _ = writeln!(
                        out,
                        "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"end\" font-size=\"9\" fill=\"{col}\">{}</text>",
                        px0 + pw - 4.0,
                        y1.min(y2) + 11.0,
                        crate::xml_text::text(&label)
                    );
                }
            }
        }
    }

    let slot = pw / n as f32;
    let bar_series: Vec<usize> = vis
        .iter()
        .enumerate()
        .filter(|(_, (_, s))| {
            let k = s.kind.unwrap_or(chart.kind);
            matches!(
                k,
                ChartKind::Column | ChartKind::ColumnStacked | ChartKind::ColumnStacked100
            )
        })
        .map(|(idx, _)| idx)
        .collect();
    let totals: Vec<f64> = (0..n)
        .map(|i| {
            vis.iter()
                .filter(|(_, s)| !s.secondary)
                .filter_map(|(_, s)| s.vals.get(i).copied().filter(|v| v.is_finite()))
                .map(f64::abs)
                .sum::<f64>()
                .max(1e-12)
        })
        .collect();
    let mut pos_acc = vec![0.0f64; n];
    let mut neg_acc = vec![0.0f64; n];

    let caps = chart_label_capabilities(chart);
    let has_lbl = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let lbl_stride = (n / 32).max(1);

    for (vis_idx, &(si, s)) in vis.iter().enumerate() {
        let skind = s.effective_kind(chart.kind);
        let sc = if s.secondary { &sc2 } else { &sc1 };
        let col_rgb = series_rgb(chart, si);
        let col = hex(col_rgb);
        let ser_name = svg_ser_name(s, si);
        let val_fmt = svg_val_fmt(chart, s, &y_ax.num_fmt);
        let y_of = |v: f64| py0 + ph * (1.0 - sc.norm(v));
        let zero_y = py0 + ph * (1.0 - sc.zero_norm());
        if matches!(skind, ChartKind::Line | ChartKind::LineStacked | ChartKind::Area | ChartKind::AreaStacked | ChartKind::AreaStacked100) {
            let mut raw_xy = Vec::with_capacity(n.min(4096));
            let mut label_pts: Vec<(usize, f32, f32, f64)> = Vec::new();
            for (i, &raw) in s.vals.iter().enumerate().take(n) {
                let raw = if raw.is_finite() { raw }
                    else if chart.style.blank_policy == crate::charts::BlankPolicy::Zero { 0.0 }
                    else { continue; };
                let v = if skind.is_percent_stacked() {
                    pos_acc[i] += raw / totals[i];
                    pos_acc[i]
                } else if skind.is_stacked() {
                    pos_acc[i] += raw;
                    pos_acc[i]
                } else {
                    raw
                };
                let x = px0 + (i as f32 + 0.5) * slot;
                let y = y_of(v);
                raw_xy.push((i, x, y, raw));
                if has_lbl && i % lbl_stride == 0 {
                    label_pts.push((i, x, y, raw));
                }
            }
            for run in crate::chart_engine::line_runs(&raw_xy, chart.style.blank_policy) {
                if run.len() < 2 { continue; }
                let points: Vec<_> = run.iter().map(|p| (p.1 as f64, p.2 as f64)).collect();
                let sampled = decimate_xy_for_pixels(&points, px0 as f64, (px0 + pw) as f64, pw);
                let decimated = crate::chart_engine::step_vertices(sampled, s.stepped);
                let mut poly = String::with_capacity(decimated.len().saturating_mul(12));
                for &(x, y) in &decimated {
                    let _ = write!(poly, "{x:.1},{y:.1} ");
                }
                if matches!(skind, ChartKind::Area | ChartKind::AreaStacked | ChartKind::AreaStacked100)
                    && decimated.len() >= 2
                {
                    let first_x = decimated[0].0;
                    let last_x = decimated[decimated.len() - 1].0;
                    let _ = writeln!(
                        out,
                        "<polygon points=\"{first_x:.1},{zero_y:.1} {poly}{last_x:.1},{zero_y:.1}\" fill=\"{col}\" fill-opacity=\"0.22\"/>"
                    );
                }
                if decimated.len() >= 2 {
                    let lw = if s.line_width > 0.0 { s.line_width } else { 2.2 };
                    let _ = writeln!(
                        out,
                        "<polyline fill=\"none\" stroke=\"{col}\" stroke-width=\"{lw:.1}\"{} points=\"{poly}\"/>",
                        dash_attr(s.dash)
                    );
                }
            }
            if s.marker != crate::charts::MarkerStyle::None && raw_xy.len() <= 40 {
                for &(_, x, y, _) in &raw_xy {
                    let _ = writeln!(
                        out,
                        "<circle cx=\"{x:.1}\" cy=\"{y:.1}\" r=\"3\" fill=\"#FFFFFF\" stroke=\"{col}\" stroke-width=\"1.8\"/>"
                    );
                }
            }
            if has_lbl {
                for &(idx, x, y, raw) in &label_pts {
                    let cat_s = svg_cat_name(s, idx);
                    let val_s = format_chart_number(raw, val_fmt, sys);
                    let pct_s = skind.is_stacked().then(|| format_percent(raw.abs() / totals[idx]));
                    let lbl = compose_data_label(
                        chart,
                        caps,
                        Some(&ser_name),
                        Some(&cat_s),
                        Some(&val_s),
                        pct_s.as_deref(),
                        " · ",
                    );
                    if !lbl.is_empty() {
                        let (lx, ly, anchor) = svg_point_label_pos(x, y, pos_code, 7.0);
                        let _ = writeln!(
                            out,
                            "<text x=\"{lx:.1}\" y=\"{ly:.1}\" text-anchor=\"{anchor}\" font-size=\"10\" fill=\"{}\">{}</text>",
                            hex(th.text_fg),
                            crate::xml_text::text(&lbl)
                        );
                    }
                }
            }
        } else {
            let b_pos = bar_series.iter().position(|&k| k == vis_idx).unwrap_or(0);
            let b_cnt = bar_series.len().max(1);
            let rx = if chart.style.rounded_bars { 2.5 } else { 0.0 };
            let bar_decimate = n > (pw.ceil() as usize * 2).max(256);
            let mut seen_bar_px: std::collections::HashSet<(i32, bool)> = if bar_decimate {
                std::collections::HashSet::with_capacity((pw.ceil() as usize).min(2048))
            } else {
                std::collections::HashSet::new()
            };
            for (i, &raw) in s.vals.iter().enumerate().take(n) {
                if !raw.is_finite() {
                    continue;
                }
                let v = if skind.is_percent_stacked() {
                    raw / totals[i]
                } else {
                    raw
                };
                let (bx, by, bw, bh) = if skind.is_stacked() {
                    let (v0, v1) = if v >= 0.0 {
                        let a = pos_acc[i];
                        pos_acc[i] += v;
                        (a, pos_acc[i])
                    } else {
                        let a = neg_acc[i];
                        neg_acc[i] += v;
                        (neg_acc[i], a)
                    };
                    let bw = (slot * 0.62).max(3.0);
                    let bx = px0 + i as f32 * slot + (slot - bw) * 0.5;
                    if bar_decimate && !seen_bar_px.insert((bx.round() as i32, v >= 0.0)) {
                        continue;
                    }
                    let y0 = y_of(v0);
                    let y1 = y_of(v1);
                    let by = y0.min(y1);
                    let bh = (y1 - y0).abs().max(1.0);
                    let _ = writeln!(
                        out,
                        "<rect x=\"{bx:.1}\" y=\"{by:.1}\" width=\"{bw:.1}\" height=\"{bh:.1}\" fill=\"{col}\"/>"
                    );
                    (bx, by, bw, bh)
                } else {
                    let bw = (slot * 0.72 / b_cnt as f32).max(2.0);
                    let bx = px0 + i as f32 * slot + slot * 0.14 + bw * b_pos as f32;
                    if bar_decimate && !seen_bar_px.insert((bx.round() as i32, v >= 0.0)) {
                        continue;
                    }
                    let vy = y_of(v);
                    let by = zero_y.min(vy);
                    let bh = (vy - zero_y).abs().max(1.0);
                    let _ = writeln!(
                        out,
                        "<rect x=\"{bx:.1}\" y=\"{by:.1}\" width=\"{bw:.1}\" height=\"{bh:.1}\" rx=\"{rx}\" fill=\"{col}\"/>"
                    );
                    (bx, by, bw, bh)
                };
                if has_lbl && i % lbl_stride == 0 {
                    let cat_s = svg_cat_name(s, i);
                    let val_s = format_chart_number(raw, val_fmt, sys);
                    let pct_s = skind.is_stacked().then(|| format_percent(raw.abs() / totals[i]));
                    let lbl = compose_data_label(
                        chart,
                        caps,
                        Some(&ser_name),
                        Some(&cat_s),
                        Some(&val_s),
                        pct_s.as_deref(),
                        " · ",
                    );
                    if !lbl.is_empty() {
                        let eff = if pos_code.is_empty() {
                            if skind.is_stacked() { "ctr" } else { "outEnd" }
                        } else {
                            pos_code
                        };
                        let (ly, fill) = match eff {
                            "ctr" => (by + bh * 0.5 + 3.5, contrast_hex(col_rgb).to_string()),
                            "inEnd" => (
                                if raw >= 0.0 { by + 11.5 } else { by + bh - 3.5 },
                                contrast_hex(col_rgb).to_string(),
                            ),
                            "inBase" => (
                                if raw >= 0.0 { by + bh - 3.5 } else { by + 11.5 },
                                contrast_hex(col_rgb).to_string(),
                            ),
                            _ => (
                                if raw >= 0.0 { by - 4.0 } else { by + bh + 11.0 },
                                hex(th.text_fg),
                            ),
                        };
                        let _ = writeln!(
                            out,
                            "<text x=\"{:.1}\" y=\"{ly:.1}\" text-anchor=\"middle\" font-size=\"10\" fill=\"{fill}\">{}</text>",
                            bx + bw * 0.5,
                            crate::xml_text::text(&lbl)
                        );
                    }
                }
            }
        }

        // 误差线（大系列按像素列抽稀，避免 100 万点生成百万条 SVG <line>）
        if let Some(eb) = &s.error_bars {
            let deltas = compute_error_bar_deltas(&s.vals, eb);
            let ecol = hex(eb.color.unwrap_or(th.axis_line));
            let eb_stride = if n > (pw.ceil() as usize).max(64) {
                (n / (pw.ceil() as usize).max(64)).max(1)
            } else {
                1
            };
            for (i, (&v, &d)) in s.vals.iter().zip(deltas.iter()).enumerate().take(n).step_by(eb_stride) {
                if !v.is_finite() || d <= 0.0 {
                    continue;
                }
                let cx = px0 + (i as f32 + 0.5) * slot;
                let y_hi = y_of(v + d);
                let y_lo = y_of(v - d);
                let _ = writeln!(
                    out,
                    "<line x1=\"{cx:.1}\" y1=\"{y_lo:.1}\" x2=\"{cx:.1}\" y2=\"{y_hi:.1}\" stroke=\"{ecol}\" stroke-width=\"1.2\"/>"
                );
            }
        }

        // 趋势线 + 方程 & R²（移动平均等长趋势线按像素宽度抽稀）
        for tl in &s.trendlines {
            let raw: Vec<(f64, f64)> = s
                .vals
                .iter()
                .enumerate()
                .map(|(i, &v)| ((i + 1) as f64, v))
                .collect();
            if let Some(comp) = compute_trendline(&raw, tl) {
                let tcol = hex(tl.color.unwrap_or(series_rgb(chart, si)));
                let dec_tl = decimate_xy_for_pixels(&comp.points, 1.0, n as f64, pw);
                let mut tpts = String::with_capacity(dec_tl.len().saturating_mul(12));
                for &(tx, ty) in &dec_tl {
                    let sx = px0 + ((tx - 0.5) as f32 / n as f32) * pw;
                    let sy = y_of(ty);
                    let _ = write!(tpts, "{sx:.1},{sy:.1} ");
                }
                let _ = writeln!(
                    out,
                    "<polyline fill=\"none\" stroke=\"{tcol}\" stroke-width=\"1.6\"{} points=\"{tpts}\"/>",
                    dash_attr(tl.dash)
                );
                if (tl.show_equation || tl.show_r2) && !comp.points.is_empty() {
                    let mut eq = String::new();
                    if tl.show_equation {
                        eq.push_str(&comp.equation);
                    }
                    if tl.show_r2
                        && let Some(r2) = comp.r_squared
                    {
                        if !eq.is_empty() {
                            eq.push_str("  ");
                        }
                        let _ = write!(eq, "R² = {r2:.4}");
                    }
                    let last = comp.points[comp.points.len() - 1];
                    let lx = (px0 + ((last.0 - 0.5) as f32 / n as f32) * pw).clamp(px0 + 40.0, px0 + pw - 6.0);
                    let ly = (y_of(last.1) - 6.0).clamp(py0 + 12.0, py0 + ph - 6.0);
                    let _ = writeln!(
                        out,
                        "<text x=\"{lx:.1}\" y=\"{ly:.1}\" text-anchor=\"end\" font-size=\"9.5\" font-weight=\"600\" fill=\"{tcol}\">{}</text>",
                        crate::xml_text::text(&eq)
                    );
                }
            }
        }
    }

    // X 轴分类标签
    if !chart.effective_x_axis().hidden {
        let step_lbl = (n / 12).max(1);
        for (i, c) in cats.iter().enumerate().take(n) {
            if i % step_lbl != 0 {
                continue;
            }
            let x = px0 + (i as f32 + 0.5) * slot;
            let _ = writeln!(
                out,
                "<text x=\"{x:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"10\" fill=\"{}\">{}</text>",
                py0 + ph + 15.0,
                hex(th.text_fg),
                crate::xml_text::text(c)
            );
        }
    }
}

fn render_scatter_bubble_svg(
    out: &mut String,
    chart: &Chart,
    vis: &[(usize, &Series)],
    px0: f32,
    py0: f32,
    pw: f32,
    ph: f32,
    sys: DateSystem,
) {
    let mut xmin = f64::INFINITY;
    let mut xmax = f64::NEG_INFINITY;
    let mut ymin = f64::INFINITY;
    let mut ymax = f64::NEG_INFINITY;
    let (mut y2min, mut y2max) = (f64::INFINITY, f64::NEG_INFINITY);
    let mut smax = 1.0f64;
    for (_, s) in vis {
        for (i, &y) in s.vals.iter().enumerate() {
            let x = s.scatter_x(i);
            if x.is_finite() && y.is_finite() {
                xmin = xmin.min(x);
                xmax = xmax.max(x);
                if s.secondary {
                    y2min = y2min.min(y);
                    y2max = y2max.max(y);
                } else {
                    ymin = ymin.min(y);
                    ymax = ymax.max(y);
                }
            }
        }
        for &sz in &s.sizes {
            if sz.is_finite() && sz > 0.0 {
                smax = smax.max(sz);
            }
        }
    }
    if !ymin.is_finite() { (ymin, ymax) = (y2min, y2max); }
    if !xmin.is_finite() || !ymin.is_finite() {
        return;
    }
    let th = theme_spec(chart.style.theme);
    let xsc = compute_axis_scale(xmin, xmax, &chart.effective_x_axis(), false, 6);
    let primary = compute_axis_scale(ymin, ymax, &chart.effective_y_axis(), false, 6);
    let secondary = compute_axis_scale(y2min, y2max, &chart.y2_axis, false, 6);
    draw_cartesian_grid_svg(out, chart, &primary, px0, py0, pw, ph, sys);
    if y2min.is_finite() && !chart.y2_axis.hidden {
        for &t in &secondary.ticks {
            let y = py0 + ph * (1.0 - secondary.norm(t));
            let _ = writeln!(out, "<text x=\"{:.1}\" y=\"{:.1}\" font-size=\"10\" fill=\"{}\">{}</text>",
                px0 + pw + 4.0, y + 3.5, hex(th.muted_fg),
                crate::xml_text::text(&format_chart_number(t, &chart.y2_axis.num_fmt, sys)));
        }
    }
    if !chart.effective_x_axis().hidden {
        for &tx in &xsc.ticks {
            let x = px0 + pw * xsc.norm(tx);
            let _ = writeln!(
                out,
                "<text x=\"{x:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"10\" fill=\"{}\">{}</text>",
                py0 + ph + 15.0,
                hex(th.muted_fg),
                crate::xml_text::text(&format_chart_number(tx, &chart.effective_x_axis().num_fmt, sys))
            );
        }
    }
    let is_bubble = chart.kind == ChartKind::Bubble;
    let caps = chart_label_capabilities(chart);
    let has_lbl = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let raw_y_fmt = chart.effective_y_axis().num_fmt;
    let x_fmt = chart.effective_x_axis().num_fmt;
    for &(si, s) in vis {
        let ysc = if s.secondary { &secondary } else { &primary };
        let mut raw = Vec::new();
        let col = hex(series_rgb(chart, si));
        let ser_name = svg_ser_name(s, si);
        let val_fmt = svg_val_fmt(chart, s, &raw_y_fmt);
        let lbl_stride = (s.vals.len() / 32).max(1);
        let dedupe_px = (2_001..=4096).contains(&s.vals.len());
        let mut seen_px = std::collections::HashSet::new();
        let mut selected = std::collections::HashSet::new();
        if s.vals.len() > 4096 {
            // Pick one stable representative per tile, reserving space for all four extremes.
            const SIDE: usize = 63;
            let mut chosen = vec![None::<(f64, f64, usize)>; SIDE * SIDE];
            let mut extrema = [None::<(f64, f64, usize)>; 4];
            let bucket = |v: f32| ((v * SIDE as f32) as usize).min(SIDE - 1);
            for (i, &y) in s.vals.iter().enumerate() {
                let x = s.scatter_x(i);
                if !xsc.contains(x) || !ysc.contains(y) {
                    continue;
                }
                let key = bucket(xsc.norm(x)) + SIDE * bucket(ysc.norm(y));
                let candidate = (x, y, i);
                if chosen[key].is_none_or(|pt| candidate < pt) {
                    chosen[key] = Some(candidate);
                }
                for (slot, value) in extrema
                    .iter_mut()
                    .zip([(x, y, i), (-x, y, i), (y, x, i), (-y, x, i)])
                {
                    if slot.is_none_or(|pt| value < pt) {
                        *slot = Some(value);
                    }
                }
            }
            selected.extend(chosen.into_iter().chain(extrema).flatten().map(|(_, _, i)| i));
        }
        for (i, &y) in s.vals.iter().enumerate() {
            let x = s.scatter_x(i);
            if !xsc.contains(x) || !ysc.contains(y) {
                continue;
            }
            if !s.trendlines.is_empty() { raw.push((x,y)); }
            let cx = px0 + pw * xsc.norm(x);
            let cy = py0 + ph * (1.0 - ysc.norm(y));
            if !selected.is_empty() && !selected.contains(&i) {
                continue;
            }
            if dedupe_px && !seen_px.insert(((cx / 2.0).round() as i32, (cy / 2.0).round() as i32)) {
                continue;
            }
            let r = if is_bubble {
                let sz = s.sizes.get(i).copied().unwrap_or(10.0).max(0.1);
                (5.0 + 22.0 * (sz / smax).sqrt() as f32).clamp(4.0, 28.0)
            } else {
                4.0
            };
            let op = if is_bubble { "0.55" } else { "0.92" };
            let _ = writeln!(
                out,
                "<circle cx=\"{cx:.1}\" cy=\"{cy:.1}\" r=\"{r:.1}\" fill=\"{col}\" fill-opacity=\"{op}\" stroke=\"{col}\" stroke-width=\"1.2\"/>"
            );
            if has_lbl && i % lbl_stride == 0 {
                let cat_s = s
                    .cats
                    .get(i)
                    .filter(|c| !c.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format_chart_number(x, &x_fmt, sys));
                let val_s = format_chart_number(y, val_fmt, sys);
                let lbl = compose_data_label(
                    chart,
                    caps,
                    Some(&ser_name),
                    Some(&cat_s),
                    Some(&val_s),
                    None,
                    " · ",
                );
                if !lbl.is_empty() {
                    let (lx, ly, anchor) = svg_point_label_pos(cx, cy, pos_code, r + 4.0);
                    let _ = writeln!(
                        out,
                        "<text x=\"{lx:.1}\" y=\"{ly:.1}\" text-anchor=\"{anchor}\" font-size=\"10\" fill=\"{}\">{}</text>",
                        hex(th.text_fg),
                        crate::xml_text::text(&lbl)
                    );
                }
            }
        }
        for tl in &s.trendlines {
            let Some(comp) = compute_trendline(&raw, tl) else { continue };
            let tcol = hex(tl.color.unwrap_or(series_rgb(chart, si)));
            let mut points = String::new();
            for (tx,ty) in decimate_xy_for_pixels(&comp.points, xsc.min, xsc.max, pw) {
                let sx = px0 + pw * xsc.norm(tx);
                let sy = py0 + ph * (1.0 - ysc.norm(ty));
                let _ = write!(points, "{sx:.1},{sy:.1} ");
            }
            let _ = writeln!(out, "<polyline fill=\"none\" stroke=\"{tcol}\" stroke-width=\"1.6\"{} points=\"{points}\"/>", dash_attr(tl.dash));
            let mut label = if tl.show_equation { comp.equation } else { String::new() };
            if tl.show_r2 && let Some(r2) = comp.r_squared {
                let _ = write!(label, "  R² = {r2:.4}");
            }
            if !label.is_empty() && let Some(&(x,y)) = comp.points.last() {
                let lx = (px0 + pw * xsc.norm(x)).max(px0 + pw * 0.5);
                let ly = (py0 + ph * (1.0 - ysc.norm(y)) - 5.0).max(py0 + 11.0);
                let _ = writeln!(out, "<text x=\"{lx:.1}\" y=\"{ly:.1}\" text-anchor=\"end\" font-size=\"9.5\" fill=\"{tcol}\">{}</text>",crate::xml_text::text(&label));
            }
        }
    }
}

fn render_pie_svg(
    out: &mut String,
    chart: &Chart,
    rings: &[(usize, &Series)],
    px0: f32,
    py0: f32,
    pw: f32,
    ph: f32,
    sys: DateSystem,
) {
    let th = theme_spec(chart.style.theme);
    let cx = px0 + pw * 0.5;
    let cy = py0 + ph * 0.5;
    let show_callout = pie_labels_use_callout(chart);
    let outer = pw.min(ph) * if show_callout { 0.34 } else { 0.40 };
    let hole = if chart.kind == ChartKind::Doughnut {
        outer * (chart.style.hole_size.clamp(15, 86) as f32 / 100.0)
    } else {
        0.0
    };
    let thickness = (outer - hole) / rings.len().max(1) as f32;
    let caps = chart_label_capabilities(chart);
    let any_label = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let inside_slice = any_label && !show_callout;
    let raw_y_fmt = chart.effective_y_axis().num_fmt;
    for (ri, &(si, s)) in rings.iter().enumerate() {
        let total = s.slice_total();
        if total <= 0.0 {
            continue;
        }
        let inner = hole + thickness * ri as f32;
        let radius = inner + thickness;
        let is_outer = ri + 1 == rings.len();
        let val_fmt = svg_val_fmt(chart, s, &raw_y_fmt);
        let ser_name = svg_ser_name(s, si);
        let mut start = -std::f32::consts::FRAC_PI_2
            + (chart.style.first_slice_ang as f32).to_radians();
        let mut callout_inputs = Vec::new();
        let mut inside_labels: Vec<(f32, f32, String, &'static str)> = Vec::new();
        for (i, &v) in s.vals.iter().enumerate() {
            if !v.is_finite() || v <= 0.0 {
                continue;
            }
            let sweep = (v / total) as f32 * std::f32::consts::TAU;
            let end = start + sweep.min(std::f32::consts::TAU - 0.001);
            let mid = start + sweep * 0.5;
            let exp_off = if rings.len() == 1 {
                radius * (chart.style.pie_explosion as f32 / 100.0) * 0.35
            } else {
                0.0
            };
            let ox = cx + exp_off * mid.cos();
            let oy = cy + exp_off * mid.sin();
            let large = if sweep > std::f32::consts::PI { 1 } else { 0 };
            let col_rgb = th.palette[i % th.palette.len()];
            let col = hex(col_rgb);
            if inner <= 0.5 {
                let x1 = ox + radius * start.cos();
                let y1 = oy + radius * start.sin();
                let x2 = ox + radius * end.cos();
                let y2 = oy + radius * end.sin();
                let _ = writeln!(
                    out,
                    "<path d=\"M {ox:.1} {oy:.1} L {x1:.1} {y1:.1} A {radius:.1} {radius:.1} 0 {large} 1 {x2:.1} {y2:.1} Z\" fill=\"{col}\" stroke=\"{}\" stroke-width=\"1.2\"/>",
                    hex(th.bg)
                );
            } else {
                let x1 = ox + radius * start.cos();
                let y1 = oy + radius * start.sin();
                let x2 = ox + radius * end.cos();
                let y2 = oy + radius * end.sin();
                let ix1 = ox + inner * end.cos();
                let iy1 = oy + inner * end.sin();
                let ix2 = ox + inner * start.cos();
                let iy2 = oy + inner * start.sin();
                let _ = writeln!(
                    out,
                    "<path d=\"M {x1:.1} {y1:.1} A {radius:.1} {radius:.1} 0 {large} 1 {x2:.1} {y2:.1} L {ix1:.1} {iy1:.1} A {inner:.1} {inner:.1} 0 {large} 0 {ix2:.1} {iy2:.1} Z\" fill=\"{col}\" stroke=\"{}\" stroke-width=\"1.2\"/>",
                    hex(th.bg)
                );
            }
            if any_label {
                let cat_s = s
                    .cats
                    .get(i)
                    .filter(|c| !c.is_empty())
                    .cloned()
                    .unwrap_or_else(|| format!("项 {}", i + 1));
                let val_s = format_chart_number(v, val_fmt, sys);
                let pct_s = format_percent(v / total);
                let lbl = compose_data_label(
                    chart,
                    caps,
                    Some(&ser_name),
                    Some(&cat_s),
                    Some(&val_s),
                    Some(&pct_s),
                    " ",
                );
                if !lbl.is_empty() {
                    if show_callout && is_outer {
                        callout_inputs.push((i, mid, lbl));
                    } else if inside_slice {
                        let r_lbl = if pos_code == "inEnd" {
                            inner + (radius - inner) * 0.76
                        } else if inner <= 0.5 {
                            radius * 0.58
                        } else {
                            (inner + radius) * 0.5
                        };
                        inside_labels.push((
                            ox + r_lbl * mid.cos(),
                            oy + r_lbl * mid.sin(),
                            lbl,
                            contrast_hex(col_rgb),
                        ));
                    }
                }
            }
            start += sweep;
        }
        for (lx, ly, txt, fg) in inside_labels {
            let _ = writeln!(
                out,
                "<text x=\"{lx:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"10\" fill=\"{fg}\">{}</text>",
                ly + 3.5,
                crate::xml_text::text(&txt)
            );
        }
        if !callout_inputs.is_empty() {
            let callouts = layout_pie_callouts(
                &callout_inputs,
                cx,
                cy,
                radius,
                py0 + 10.0,
                py0 + ph - 10.0,
                14.0,
            );
            for c in callouts {
                let lx = if chart.label_opts.leader_lines {
                    let _ = writeln!(
                        out,
                        "<polyline fill=\"none\" stroke=\"{}\" stroke-width=\"0.9\" points=\"{:.1},{:.1} {:.1},{:.1} {:.1},{:.1}\"/>",
                        hex(th.axis_line),
                        c.anchor_x,
                        c.anchor_y,
                        c.elbow_x,
                        c.elbow_y,
                        c.label_x,
                        c.label_y
                    );
                    c.label_x
                } else if c.on_right {
                    cx + radius + 6.0
                } else {
                    cx - radius - 6.0
                };
                let align = if c.on_right { "start" } else { "end" };
                let tx = if c.on_right { lx + 3.0 } else { lx - 3.0 };
                let _ = writeln!(
                    out,
                    "<text x=\"{tx:.1}\" y=\"{:.1}\" text-anchor=\"{align}\" font-size=\"10\" fill=\"{}\">{}</text>",
                    c.label_y + 3.5,
                    hex(th.text_fg),
                    crate::xml_text::text(&c.text)
                );
            }
        }
        if is_outer && chart.kind == ChartKind::Doughnut && chart.analytics.show_center_kpi {
            let kpi_val = format_chart_number(total, &raw_y_fmt, sys);
            let kpi_lbl = if chart.analytics.center_kpi_title.is_empty() {
                "总计"
            } else {
                chart.analytics.center_kpi_title.as_str()
            };
            let _ = writeln!(
                out,
                "<text x=\"{cx:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"15\" font-weight=\"700\" fill=\"{}\">{}</text>",
                cy + 2.0,
                hex(th.title_fg),
                crate::xml_text::text(&kpi_val)
            );
            let _ = writeln!(
                out,
                "<text x=\"{cx:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"10\" fill=\"{}\">{}</text>",
                cy + 16.0,
                hex(th.muted_fg),
                crate::xml_text::text(kpi_lbl)
            );
        }
    }
}

fn render_radar_svg(
    out: &mut String,
    chart: &Chart,
    vis: &[(usize, &Series)],
    px0: f32,
    py0: f32,
    pw: f32,
    ph: f32,
    sys: DateSystem,
) {
    let n = vis
        .iter()
        .map(|(_, s)| s.vals.len().max(s.cats.len()))
        .max()
        .unwrap_or(0);
    if n < 3 {
        return;
    }
    let th = theme_spec(chart.style.theme);
    let (lo, hi) = crate::chart_engine::radar_bounds(vis);
    let cx = px0 + pw * 0.5;
    let cy = py0 + ph * 0.5;
    let rad = pw.min(ph) * 0.36;
    for ring in 1..=4 {
        let r = rad * ring as f32 / 4.0;
        let mut pts = String::new();
        for k in 0..n {
            let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * k as f32 / n as f32;
            let _ = write!(pts, "{:.1},{:.1} ", cx + r * a.cos(), cy + r * a.sin());
        }
        let _ = writeln!(
            out,
            "<polygon points=\"{pts}\" fill=\"none\" stroke=\"{}\" stroke-width=\"0.8\"/>",
            hex(th.grid)
        );
    }
    let cats: &[String] = vis.first().map(|(_, s)| s.cats.as_slice()).unwrap_or(&[]);
    for k in 0..n {
        let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * k as f32 / n as f32;
        let _ = writeln!(
            out,
            "<line x1=\"{cx:.1}\" y1=\"{cy:.1}\" x2=\"{:.1}\" y2=\"{:.1}\" stroke=\"{}\" stroke-width=\"0.8\"/>",
            cx + rad * a.cos(),
            cy + rad * a.sin(),
            hex(th.grid)
        );
        if let Some(c) = cats.get(k) {
            let _ = writeln!(
                out,
                "<text x=\"{:.1}\" y=\"{:.1}\" text-anchor=\"middle\" font-size=\"10\" fill=\"{}\">{}</text>",
                cx + (rad + 14.0) * a.cos(),
                cy + (rad + 14.0) * a.sin() + 3.5,
                hex(th.text_fg),
                crate::xml_text::text(c)
            );
        }
    }
    let caps = chart_label_capabilities(chart);
    let has_lbl = chart_has_visible_data_labels(chart);
    let pos_code = effective_label_position(chart.kind, &chart.label_opts.position);
    let raw_y_fmt = chart.effective_y_axis().num_fmt;
    for &(si, s) in vis {
        let col = hex(series_rgb(chart, si));
        let ser_name = svg_ser_name(s, si);
        let val_fmt = svg_val_fmt(chart, s, &raw_y_fmt);
        let outline = crate::chart_engine::RadarOutline::new(s.vals.iter().copied(), n, chart);
        let mut lbl_pts: Vec<(f32, f32, f32, usize, f64)> = Vec::new();
        let mut pts: Vec<Option<(f32, f32)>> = Vec::with_capacity(n);
        for (k, v) in outline.points.iter().enumerate() {
            let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * k as f32 / n as f32;
            pts.push(v.map(|v| {
                let frac = ((v - lo) / (hi - lo)).clamp(0.0, 1.0) as f32;
                (cx + rad * frac * a.cos(), cy + rad * frac * a.sin())
            }));
            if has_lbl
                && let Some((px, py)) = pts[k]
                && let Some(v) = s.vals.get(k).copied().filter(|v| v.is_finite())
            {
                lbl_pts.push((px, py, a, k, v));
            }
        }
        let fill_op = if chart.radar_style == "filled" { "0.35" } else { "0.10" };
        let closed = outline.edges.len() == pts.iter().flatten().count();
        if closed {
            let mut points = String::new();
            for (px, py) in pts.iter().flatten() {
                let _ = write!(points, "{px:.1},{py:.1} ");
            }
            let _ = writeln!(
                out,
                "<polygon points=\"{points}\" fill=\"{col}\" fill-opacity=\"{fill_op}\" stroke=\"{col}\" stroke-width=\"2\"/>"
            );
        } else {
            for &(a, b) in &outline.edges {
                if let (Some(a), Some(b)) = (pts[a], pts[b]) {
                    let _ = writeln!(
                        out,
                        "<line x1=\"{:.1}\" y1=\"{:.1}\" x2=\"{:.1}\" y2=\"{:.1}\" stroke=\"{col}\" stroke-width=\"2\"/>",
                        a.0, a.1, b.0, b.1
                    );
                }
            }
            // 断开后孤立的点没有边，不标出来就完全看不到。
            for (px, py) in pts.iter().flatten() {
                let _ = writeln!(out, "<circle cx=\"{px:.1}\" cy=\"{py:.1}\" r=\"2.5\" fill=\"{col}\"/>");
            }
        }
        for (px, py, a, k, v) in lbl_pts {
            let cat_s = cats
                .get(k)
                .filter(|c| !c.is_empty())
                .cloned()
                .unwrap_or_else(|| format!("维度 {}", k + 1));
            let val_s = format_chart_number(v, val_fmt, sys);
            let lbl = compose_data_label(chart, caps, Some(&ser_name), Some(&cat_s), Some(&val_s), None, " · ");
            if !lbl.is_empty() {
                let (lx, ly, anchor) = if pos_code.is_empty() {
                    (px + 10.0 * a.cos(), py + 10.0 * a.sin() + 3.5, "middle")
                } else {
                    svg_point_label_pos(px, py, pos_code, 7.0)
                };
                let _ = writeln!(
                    out,
                    "<text x=\"{lx:.1}\" y=\"{ly:.1}\" text-anchor=\"{anchor}\" font-size=\"9.5\" fill=\"{}\">{}</text>",
                    hex(th.text_fg),
                    crate::xml_text::text(&lbl)
                );
            }
        }
    }
}

#[cfg(test)]
mod m4_18;

#[cfg(test)]
mod perf_svg_tests {
    use super::*;
    use crate::charts::{ChartKind, Trendline, TrendlineKind};

    #[test]
    fn svg_export_decimates_large_line_trendline_scatter_funnel_and_boxwhisker() {
        let n = 50_000usize;
        let mut line_ch = Chart {
            kind: ChartKind::Line,
            series: vec![Series {
                name: "S".into(),
                vals: (0..n).map(|i| ((i as f64) * 0.01).sin() * 50.0).collect(),
                trendlines: vec![Trendline {
                    kind: TrendlineKind::MovingAverage(10),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let svg_line = render_chart_svg(&line_ch, 960.0, 560.0, DateSystem::default());
        assert!(svg_line.contains("<polyline"));
        assert!(svg_line.len() < 150_000, "decimated line+MA SVG too large: {}", svg_line.len());

        line_ch.kind = ChartKind::Scatter;
        line_ch.series[0].trendlines.clear();
        line_ch.series[0].xv = (0..n).map(|i| (i % 500) as f64).collect();
        let svg_scatter = render_chart_svg(&line_ch, 960.0, 560.0, DateSystem::default());
        assert!(svg_scatter.len() < 550_000, "deduped scatter SVG too large: {}", svg_scatter.len());

        let funnel_ch = Chart {
            kind: ChartKind::Funnel,
            show_labels: true,
            series: vec![Series {
                name: "F".into(),
                vals: (1..=10_000).rev().map(|v| v as f64).collect(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let svg_funnel = render_chart_svg(&funnel_ch, 960.0, 560.0, DateSystem::default());
        assert!(svg_funnel.len() < 100_000, "capped funnel SVG too large: {}", svg_funnel.len());

        let mut bw_vals = vec![10.0; 10_000];
        bw_vals.extend(std::iter::repeat_n(500.0, 5_000));
        let bw_ch = Chart {
            kind: ChartKind::BoxWhisker,
            series: vec![Series { name: "B".into(), vals: bw_vals, ..Default::default() }],
            ..Default::default()
        };
        let svg_bw = render_chart_svg(&bw_ch, 960.0, 560.0, DateSystem::default());
        assert!(svg_bw.len() < 50_000, "deduped boxwhisker SVG too large: {}", svg_bw.len());
    }
}

#[cfg(test)]
mod m5p2c_q;
