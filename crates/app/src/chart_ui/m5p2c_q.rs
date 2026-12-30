#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1330_change_kind_overrides_unified_and_combo_series() {
    use crate::chart_ctx_menu::ChartCtxAction as A;
    use sheetcore::charts::{ChartKind as K, Series};
    let env = crate::test_env::TestEnv::new("q-change-kind");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = eframe::egui::Context::default();
    for initial in [K::Combo, K::Column] {
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.doc.collab.auto_share = false;
        app.app.autosave = false;
        let mut chart = sheetcore::charts::Chart {
            kind: initial,
            series: vec![
                Series {
                    kind: Some(K::Column),
                    vals: vec![2., 3.],
                    ..Default::default()
                },
                Series {
                    kind: Some(K::Line),
                    vals: vec![4., 6.],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        chart.sync_axis_compat();
        app.insert_chart_in_memory(chart).unwrap();
        app.apply_chart_ctx_action(0, A::ChangeKind(K::Line));
        let check = |book: &sheetcore::Workbook| {
            let chart = &book.sheet(0).charts[0];
            assert_eq!(chart.kind, K::Line);
            assert!(
                chart
                    .series
                    .iter()
                    .all(|s| s.effective_kind(chart.kind) == K::Line)
            );
        };
        check(&app.wb);
        let path = env.path("kind.xlsx");
        sheetcore::xlsx::save_atomic(&path, &app.wb).unwrap();
        check(&sheetcore::xlsx::load(&path).unwrap());
    }
}

#[test]
fn m5p2c_q_1519_png_scaling_preserves_chart_aspect_ratio() {
    use sheetcore::{
        Cell, Value, Workbook,
        charts::{ChartKind, ChartPlacement},
    };
    let env = crate::test_env::TestEnv::new("ocr-ref09");
    env.sc("SC_AUTO_SHARE", "0");
    let book = |name: &str, source: bool| {
        let mut w = Workbook::new_blank();
        let sh = w.sheet_mut(0);
        sh.name = name.to_owned();
        for (r, (a, b)) in [("Month", 0.), ("Jan", 100.), ("Feb", 550.)].iter().enumerate() {
            sh.set(
                r as u32,
                0,
                Cell {
                    value: Value::text(*a),
                    formula: None,
                },
            );
            sh.set(
                r as u32,
                1,
                Cell {
                    value: if r == 0 {
                        Value::text(if source { "Revenue" } else { "Refunds" })
                    } else {
                        Value::Number(if source { *b } else { -b * 3. })
                    },
                    formula: None,
                },
            );
        }
        if source {
            let mut ch = sheetcore::chart_write::chart_from_selection(
                sh,
                &sh.name,
                (0, 0, 2, 1),
                "Sales by month",
                ChartKind::Column,
            );
            ch.anchor = (2, 2, 14, 7);
            sh.charts.push(ch);
            sh.charts_dirty = true;
        }
        w
    };
    let wb = book("Report", true);
    let sh = wb.sheet(0);
    for (w, l) in [
        (480., 270.),
        (2560., 1440.),
        (4000., 400.),
        (60., 120.),
        (220., 2200.),
        (180., 240.),
        (320., 120.),
    ] {
        let mut c = sh.charts[0].clone();
        c.placement = ChartPlacement::free_px(0, 0, w, l);
        let px = c.size_px_on_sheet(sh);
        let svg = sheetcore::chart_svg::render_chart_svg(&c, w as f32, l as f32, wb.date_system);
        let attr = |k: &str| {
            svg.split_once(k)
                .unwrap()
                .1
                .split('"')
                .next()
                .unwrap()
                .parse::<f64>()
                .unwrap()
        };
        let outer = attr("width=\"") / attr("height=\"");
        let view = svg
            .split_once("viewBox=\"0 0 ")
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
            .split_whitespace()
            .map(|s| s.parse::<f64>().unwrap())
            .collect::<Vec<_>>();
        assert!((outer / (w as f64 / l as f64) - 1.).abs() < 0.01);
        assert!((outer / (view[0] / view[1]) - 1.).abs() < 0.01);
        let bytes = SheetApp::render_chart_png_bytes(sh, &c, 192, wb.date_system).unwrap();
        let img = image::load_from_memory(&bytes).unwrap();
        let ratio = (img.width() as f64 / img.height() as f64) / (px.0 as f64 / px.1 as f64);
        assert!(
            (ratio - 1.).abs() < 0.012,
            "{px:?} -> {}x{}",
            img.width(),
            img.height()
        );
    }
}
