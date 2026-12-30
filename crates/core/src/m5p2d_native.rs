#![cfg(test)]

use crate::{Cell, Value, Workbook, model::Sheet, xlsx};
use std::io::Read;
fn xml(path: &std::path::Path, prefix: &str) -> String {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let name = zip
        .file_names()
        .map(|name| name.unwrap().into_owned())
        .find(|s| s.starts_with(prefix) && s.ends_with(".xml"))
        .unwrap()
        .to_owned();
    let mut text = String::new();
    zip.by_name(&name)
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    text
}
fn put(w: &mut Workbook, r: u32, c: u32, value: Value) {
    w.sheet_mut(0).set(
        r,
        c,
        Cell {
            value,
            formula: None,
        },
    );
}

#[test]
fn m5p2d_1242_native_calculated_item_preserves_right_operand_grouping() {
    use crate::{
        pivot::{Agg, GroupBy},
        pivot_engine::PivotTableModel,
        pivot_multi::{
            AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField, eval_item_formula,
            native_item_formula, parse_item_formula,
        },
    };
    let names = ["East", "West", "North"];
    let parse = |f: &str| {
        parse_item_formula(f, &|_, name| {
            names.iter().position(|n| n.eq_ignore_ascii_case(name))
        })
        .unwrap_or_else(|| panic!("{f}"))
    };
    for f in [
        "East+(West+North)",
        "East+(West-North)",
        "East*(West*North)",
        "East*(West/North)",
    ] {
        assert_eq!(
            native_item_formula(&parse(f), 0, &|i| names[i].to_owned()),
            f
        );
    }
    for (original, expected) in [("East+(West+North)", 0.), ("(East+West)+North", 1.)] {
        let mut w = Workbook::new_blank();
        w.sheet_mut(0).name = "Data".into();
        put(&mut w, 0, 0, Value::Text("Region".into()));
        put(&mut w, 0, 1, Value::Text("Amount".into()));
        let values = [1e16, -1e16, 1.];
        for (r, name) in names.iter().enumerate() {
            put(&mut w, r as u32 + 1, 0, Value::Text((*name).into()));
            put(&mut w, r as u32 + 1, 1, Value::Number(values[r]));
        }
        w.sheets.push(Sheet::new("Report"));
        let mut p = PivotTableModel::new(
            "Sales".into(),
            "Data".into(),
            Some(w.sheet(0).identity),
            1,
            (0, 0),
            PivotSpec2 {
                source: (0, 0, 3, 1),
                rows: vec![AxisField {
                    col: 0,
                    group: GroupBy::None,
                }],
                cols: vec![],
                filters: vec![],
                values: vec![ValueField {
                    col: 1,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                layout: PivotLayout::default(),
            },
        );
        p.options.calc_items.push(("Net".into(), original.into()));
        p.ensure_ext_synced();
        p.modified = true;
        w.pivots.push(p);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("items.xlsx");
        xlsx::save_atomic(&file, &w).unwrap();
        let cache = xml(&file, "xl/pivotCache/pivotCacheDefinition");
        let doc = roxmltree::Document::parse(&cache).unwrap();
        let emitted = doc
            .descendants()
            .find(|n| n.has_tag_name("calculatedItem"))
            .unwrap()
            .attribute("formula")
            .unwrap();
        let reopened = xlsx::load(&file).unwrap();
        let private = reopened.pivots[0].options.calc_items[0].1.as_str();
        for expr in [original, emitted, private] {
            assert_eq!(
                eval_item_formula(&parse(expr), &|i| Ok(values[i])).unwrap(),
                expected,
                "{expr}"
            );
        }
    }
}

#[test]
fn m5p2d_1338_hidden_secondary_axis_keeps_series_identity_bounds_title_and_format() {
    use crate::{chart_engine::build_smart_chart, charts::ChartKind};
    for hidden in [true, false] {
        let mut w = Workbook::new_blank();
        w.sheet_mut(0).name = "First".into();
        for (i, name) in ["Group", "Revenue", "Margin"].into_iter().enumerate() {
            put(&mut w, 0, i as u32, Value::Text(name.into()));
        }
        for (i, label) in ["P", "Q", "R"].into_iter().enumerate() {
            let r = i as u32 + 1;
            put(&mut w, r, 0, Value::Text(label.into()));
            for c in [1, 2] {
                put(&mut w, r, c, Value::Number((10 * r + c) as f64));
            }
        }
        let mut ch = build_smart_chart(
            w.sheet(0),
            "First",
            (0, 0, 3, 2),
            "Demo",
            ChartKind::Combo,
            false,
            Some(&w.styles),
            w.date_system,
        );
        ch.y2_axis.title = "Edge".into();
        ch.y2_axis.min = Some(8.);
        ch.y2_axis.max = Some(42.);
        ch.y2_axis.num_fmt = "0.00".into();
        ch.y2_axis.hidden = hidden;
        let assignment = ch.series.iter().map(|s| s.secondary).collect::<Vec<_>>();
        assert!(assignment.contains(&true) && assignment.contains(&false));
        w.sheet_mut(0).charts.push(ch);
        w.sheet_mut(0).charts_dirty = true;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("axis.xlsx");
        xlsx::save_atomic(&file, &w).unwrap();
        let raw = xml(&file, "xl/charts/chart");
        let doc = roxmltree::Document::parse(&raw).unwrap();
        let axis = doc
            .descendants()
            .find(|n| {
                n.has_tag_name("valAx")
                    && n.children()
                        .any(|c| c.has_tag_name("axPos") && c.attribute("val") == Some("r"))
            })
            .unwrap();
        assert_eq!(
            axis.children()
                .any(|n| n.has_tag_name("delete") && n.attribute("val") == Some("1")),
            hidden
        );
        let copy = xlsx::load(&file).unwrap();
        let c = &copy.sheet(0).charts[0];
        assert!(c.has_secondary_axis());
        assert_eq!(
            c.series.iter().map(|s| s.secondary).collect::<Vec<_>>(),
            assignment
        );
        let axis = &c.y2_axis;
        assert_eq!(axis.hidden, hidden);
        assert_eq!(axis.title, "Edge");
        assert_eq!(axis.num_fmt, "0.00");
        assert_eq!((axis.min, axis.max), (Some(8.), Some(42.)));
    }
}
