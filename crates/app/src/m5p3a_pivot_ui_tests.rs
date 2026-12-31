#![cfg(test)]

use crate::SheetApp;
use crate::test_env::TestEnv;
use eframe::egui::{self, Pos2, Rect, Vec2};
use sheetcore::model::{Cell, Sheet, Value};
use sheetcore::pivot::{Agg, GroupBy};
use sheetcore::pivot_engine::{PivotFilterTarget, PivotTableModel, ReportLayout};
use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};

fn text_y_positions(out: &egui::FullOutput, wanted: &[&str]) -> Vec<(String, f32)> {
    fn walk(shape: &egui::Shape, wanted: &[&str], acc: &mut Vec<(String, f32)>) {
        match shape {
            egui::Shape::Text(t) => {
                let s = t.galley.text();
                if wanted.contains(&s) {
                    acc.push((s.to_owned(), t.pos.y));
                }
            }
            egui::Shape::Vec(v) => {
                for child in v {
                    walk(child, wanted, acc);
                }
            }
            _ => {}
        }
    }
    let mut acc = Vec::new();
    for cs in &out.shapes {
        walk(&cs.shape, wanted, &mut acc);
    }
    acc.sort_by(|a, b| a.1.total_cmp(&b.1));
    acc
}

fn check_bucket_filter_popup_order(
    tag: &str,
    values: &[f64],
    group: GroupBy,
    expected_labels: &[&str],
) {
    let _env = TestEnv::new(tag);
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let mut app = SheetApp::new_with_context(&ctx, None);
    {
        let src = app.wb.sheet_mut(0);
        src.name = "Data".into();
        src.set(
            0,
            0,
            Cell {
                value: Value::Text("Score".into()),
                formula: None,
            },
        );
        src.set(
            0,
            1,
            Cell {
                value: Value::Text("Amount".into()),
                formula: None,
            },
        );
        for (i, &v) in values.iter().enumerate() {
            let r = i as u32 + 1;
            src.set(
                r,
                0,
                Cell {
                    value: Value::Number(v),
                    formula: None,
                },
            );
            src.set(
                r,
                1,
                Cell {
                    value: Value::Number((i as f64 + 1.0) * 100.0),
                    formula: None,
                },
            );
        }
    }
    let src_id = app.wb.sheet(0).identity;
    let mut model = PivotTableModel::new(
        "BucketReport".into(),
        "Data".into(),
        Some(src_id),
        1,
        (0, 0),
        PivotSpec2 {
            source: (0, 0, values.len() as u32, 1),
            rows: vec![AxisField { col: 0, group }],
            cols: Vec::new(),
            values: vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            filters: Vec::new(),
            layout: PivotLayout::default(),
        },
    );
    model.options.report_layout = ReportLayout::Tabular;
    model.ensure_ext_synced();
    let pid = model.id;
    app.wb.sheets.push(Sheet::new("Report"));
    app.wb.pivots.push(model);
    app.load_sheet_view(1);
    app.recompute_pivot_by_id(pid, "init", false);

    // Pivot table axis rows on Report sheet (skipping header row 0 and grand total row).
    let report = app.wb.sheet(1);
    let axis_labels: Vec<String> = (1..=values.len() as u32)
        .map(|r| report.value(r, 0).display())
        .collect();
    let want: Vec<String> = expected_labels.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(axis_labels, want, "{tag}: pivot axis order mismatch");

    // Open grid filter popup and render two frames so checklist layout settles.
    app.open_pivot_grid_filter(pid, PivotFilterTarget::RowField(0), Pos2::new(40.0, 40.0));
    let mut draw = || {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                ..Default::default()
            },
            |ctx| {
                app.draw_pivot_grid_filter_popup(ctx);
            },
        )
    };
    let _ = draw();
    let out = draw();

    let rendered = text_y_positions(&out, expected_labels);
    let rendered_labels: Vec<String> = rendered.into_iter().map(|(label, _)| label).collect();
    assert_eq!(
        rendered_labels, want,
        "{tag}: grid filter checklist visual order must match pivot axis order"
    );
}

#[test]
fn m5p3a_1403_grid_filter_checklist_orders_numeric_buckets_numerically() {
    check_bucket_filter_popup_order(
        "m5p3a-1403-bounded",
        &[15.0, 10.0, 2.0, -5.0],
        GroupBy::BoundedBucket {
            start: 0.0,
            end: 12.0,
            step: 1.0,
            auto_start: false,
            auto_end: false,
        },
        &["<0", "2~3", "10~11", ">12"],
    );

    check_bucket_filter_popup_order(
        "m5p3a-1403-unbounded",
        &[10.0, 2.0, -2.0, -10.0],
        GroupBy::Bucket(1.0),
        &["-10~-9", "-2~-1", "2~3", "10~11"],
    );
}
