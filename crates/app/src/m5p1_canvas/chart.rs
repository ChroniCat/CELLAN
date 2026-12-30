#![cfg(test)]
//! 图表样式模板不搬运数据标签的文字；雷达图空点在画布上的画法。

use super::*;
use crate::chart_ctx_menu::ChartCtxAction;
use sheetcore::charts::{BlankPolicy, Chart, ChartKind, Series};

/// 一个写死文字的逐点标签。
fn point_label(text: &str) -> String {
    format!(
        "<c:dLbl><c:idx val=\"0\"/><c:tx><c:rich><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>{text}</a:t></a:r></a:p></c:rich></c:tx><c:showVal val=\"1\"/></c:dLbl>"
    )
}

fn label_ext(text: &str) -> String {
    format!(
        "<c:extLst><c:ext uri=\"{{CE6537A1-D6FC-4f65-9D91-7224C49458BB}}\" xmlns:c15=\"http://schemas.microsoft.com/office/drawing/2012/chart\"><c15:showDataLabelsRange val=\"0\"/><!--{text}--></c:ext></c:extLst>"
    )
}

/// `plot` 写在整个绘图区的标签里，`series` 写在系列自己的标签里。
fn book(plot: Option<&str>, series: Option<&str>) -> Workbook {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    for (r, (name, v)) in [("Jan", 115.0), ("Feb", 218.0), ("Mar", 53.0)].into_iter().enumerate() {
        sh.set(r as u32, 0, text(name));
        sh.set(r as u32, 1, num(v));
    }
    let mut chart = Chart {
        kind: ChartKind::Column,
        title: "Monthly".into(),
        anchor: (0, 3, 14, 10),
        series: vec![Series {
            name: "Revenue".into(),
            cats: vec!["Jan".into(), "Feb".into(), "Mar".into()],
            vals: vec![115.0, 218.0, 53.0],
            cat_ref: "Sheet1!$A$1:$A$3".into(),
            val_ref: "Sheet1!$B$1:$B$3".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    if let Some(s) = plot {
        chart.label_opts.raw_dlbls = vec![point_label(s)];
        chart.label_opts.raw_dlbls_ext = label_ext(s);
    }
    if let Some(s) = series {
        chart.series[0].raw_dlbls = vec![point_label(s)];
    }
    sh.charts.push(chart);
    wb
}

fn chart_window(wb: &Workbook) -> Ui {
    Ui::with(|w| {
        w.sheets = wb.sheets.clone();
        w.sheet_mut(0).charts_dirty = true;
    })
}

/// 图里所有写死的标签文字，内存和文件通用。
fn labels(wb: &Workbook) -> Vec<&'static str> {
    let ch = &wb.sheet(0).charts[0];
    let raw = ch
        .label_opts
        .raw_dlbls
        .iter()
        .chain([&ch.label_opts.raw_dlbls_ext])
        .chain(&ch.series[0].raw_dlbls)
        .chain([&ch.series[0].raw_dlbls_ext])
        .cloned()
        .collect::<String>();
    ["ITEM-A", "ITEM-B", "ITEM-D"].into_iter().filter(|t| raw.contains(t)).collect()
}

fn stored(env: &TestEnv) -> String {
    std::fs::read_to_string(env.profile().join("CELLAN").join("chart-templates.json")).unwrap()
}

#[test]
fn m5p1_1592_a_chart_template_never_carries_or_clears_label_text() {
    let env = TestEnv::new("m5p1-1592");
    let sources =
        [("plot", book(Some("ITEM-A"), None)), ("series", book(None, Some("ITEM-D"))), ("none", book(None, None))];
    for (name, source) in &sources {
        let mut t = chart_window(source);
        t.a.set_canvas_focus(crate::app_state::CanvasFocus::Chart(0));
        t.a.wb.sheet_mut(0).charts[0].style.bg_color = Some([15, 23, 42]);
        t.a.wb.sheet_mut(0).charts[0].label_opts.show_cat = true;
        t.a.apply_chart_ctx_action(0, ChartCtxAction::OpenSaveTemplateModal);
        t.a.chart_studio.template_save_modal.as_mut().unwrap().name = (*name).into();
        t.idle(4);
        t.click_text("保存模板", Modifiers::NONE);
        let json = stored(&env);
        assert!(json.contains(&format!("\"{name}\"")), "{}", t.a.status);
        assert!(!json.contains("ITEM-"), "{name}: {json}");
        // 源图自己的文字不受影响。
        assert_eq!(labels(&t.a.wb), labels(source));
    }
    for (name, _) in &sources {
        for target in [book(Some("ITEM-B"), None), book(None, Some("ITEM-B")), book(None, None)] {
            let want = labels(&target);
            let mut t = chart_window(&target);
            t.a.apply_chart_ctx_action(0, ChartCtxAction::ApplyTemplate((*name).into()));
            let ch = &t.a.wb.sheet(0).charts[0];
            assert_eq!(ch.style.bg_color, Some([15, 23, 42]), "{}", t.a.status);
            assert!(ch.label_opts.show_cat);
            assert_eq!(labels(&t.a.wb), want, "{name}");
            let (path, back) = reopen(&env, "applied", &t.a.wb);
            assert_eq!(labels(&back), want, "{name} reopened");
            let xml = String::from_utf8(xlsx::read_part(&path, "xl/charts/chart1.xml").unwrap()).unwrap();
            assert_eq!(xml.matches("ITEM-B").count() > 0, !want.is_empty(), "{name}");
            assert!(!xml.contains("ITEM-A") && !xml.contains("ITEM-D"));
            assert!(t.a.apply_undo(false));
            assert_eq!(labels(&t.a.wb), want);
            assert_eq!(t.a.wb.sheet(0).charts[0].style.bg_color, None);
            assert!(t.a.apply_undo(true));
            assert_eq!(labels(&t.a.wb), want);
        }
    }
}

#[test]
fn m5p1_1592_templates_saved_by_an_older_version_bring_no_text_either() {
    let env = TestEnv::new("m5p1-1592-old");
    let mut t = chart_window(&book(None, None));
    // A visual difference makes applying the old template observable even after its text is ignored.
    t.a.wb.sheet_mut(0).charts[0].style.bg_color = Some([15, 23, 42]);
    t.a.apply_chart_ctx_action(0, ChartCtxAction::OpenSaveTemplateModal);
    t.a.chart_studio.template_save_modal.as_mut().unwrap().name = "old".into();
    t.idle(4);
    t.click_text("保存模板", Modifiers::NONE);
    let path = env.profile().join("CELLAN").join("chart-templates.json");
    let mut json: serde_json::Value = serde_json::from_str(&stored(&env)).unwrap();
    json[0]["label_opts"]["raw_dlbls"] = serde_json::json!([point_label("ITEM-A")]);
    json[0]["label_opts"]["raw_dlbls_ext"] = serde_json::json!(label_ext("ITEM-A"));
    std::fs::write(&path, json.to_string()).unwrap();
    for target in [book(Some("ITEM-B"), None), book(None, None)] {
        let want = labels(&target);
        let mut t = chart_window(&target);
        t.a.apply_chart_ctx_action(0, ChartCtxAction::ApplyTemplate("old".into()));
        assert!(t.a.status.contains("old"), "{}", t.a.status);
        assert_eq!(t.a.wb.sheet(0).charts[0].style.bg_color, Some([15, 23, 42]));
        assert_eq!(labels(&t.a.wb), want);
    }
}

/// 雷达图里系列颜色的圆点数和折线顶点。
fn radar(blank: BlankPolicy, style: &str, second: f64) -> (usize, Vec<Vec<Pos2>>) {
    let mut chart = Chart {
        kind: ChartKind::Radar,
        // Count only the outline and markers. The legend has its own line and marker.
        legend: false,
        radar_style: style.into(),
        series: vec![Series {
            name: "S".into(),
            cats: ["a", "b", "c", "d"].map(String::from).to_vec(),
            vals: vec![5.0, second, 8.0, 3.0],
            color: Some([190, 11, 43]),
            ..Default::default()
        }],
        ..Default::default()
    };
    chart.style.blank_policy = blank;
    let ctx = Context::default();
    crate::install_fonts(&ctx);
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(500.0, 400.0))),
        ..Default::default()
    };
    let out = ctx.run(input, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let rect = ui.max_rect();
            crate::chart_view::paint_chart(ui.painter(), rect, &chart);
        });
    });
    let ink = egui::Color32::from_rgb(190, 11, 43);
    let (mut dots, mut lines) = (0, Vec::new());
    fn walk(s: &Shape, ink: egui::Color32, dots: &mut usize, lines: &mut Vec<Vec<Pos2>>) {
        match s {
            Shape::Vec(all) => all.iter().for_each(|s| walk(s, ink, dots, lines)),
            Shape::Circle(c) if c.stroke.color == ink => *dots += 1,
            Shape::Path(p) if p.stroke.color == egui::epaint::ColorMode::Solid(ink) => {
                lines.push(p.points.clone())
            }
            Shape::LineSegment { points, stroke } if stroke.color == ink => lines.push(points.to_vec()),
            _ => {}
        }
    }
    out.shapes.iter().for_each(|s| walk(&s.shape, ink, &mut dots, &mut lines));
    (dots, lines)
}

#[test]
fn m5p1_1268_radar_gap_on_the_canvas_matches_the_printed_one() {
    let _env = TestEnv::new("m5p1-1268");
    let edges = |lines: &[Vec<Pos2>]| lines.iter().map(|l| l.len() - 1).sum::<usize>();
    let (dots, lines) = radar(BlankPolicy::Gap, "marker", f64::NAN);
    assert_eq!((dots, edges(&lines)), (3, 2), "a gap leaves the outline open");
    let (dots, lines) = radar(BlankPolicy::Gap, "marker", 6.0);
    assert_eq!((dots, edges(&lines)), (4, 4));
    let (dots, lines) = radar(BlankPolicy::Zero, "marker", f64::NAN);
    assert_eq!((dots, edges(&lines)), (4, 4));
    let (dots, lines) = radar(BlankPolicy::Span, "marker", f64::NAN);
    assert_eq!((dots, edges(&lines)), (3, 3));
    for (blank, want) in [(BlankPolicy::Gap, 4), (BlankPolicy::Span, 3)] {
        let (_, lines) = radar(blank, "filled", f64::NAN);
        assert_eq!(edges(&lines), want, "{blank:?}");
    }
}
