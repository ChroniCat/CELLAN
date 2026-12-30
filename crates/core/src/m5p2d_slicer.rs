#![cfg(test)]

use crate::{
    Cell, Value, Workbook,
    model::Sheet,
    pivot::{Agg, GroupBy},
    pivot_engine::{PivotSlicerSpec, PivotTableModel, next_pivot_id},
    pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField},
    xlsx,
};
use std::{io::Read, path::Path};

fn make_slicer(custom: bool, hidden: bool) -> Workbook {
    let mut w = Workbook::new_blank();
    let src = w.sheet_mut(0);
    src.name = "Data".into();
    for (r, region) in ["Region", "East", "West"].into_iter().enumerate() {
        src.set(
            r as u32,
            0,
            Cell {
                value: Value::Text(region.into()),
                formula: None,
            },
        );
        let value = if r == 0 {
            Value::Text("Amount".into())
        } else {
            Value::Number(r as f64)
        };
        src.set(
            r as u32,
            1,
            Cell {
                value,
                formula: None,
            },
        );
    }
    w.sheets.push(Sheet::new("Report"));
    let sh = w.sheet_mut(1);
    for i in 0..20 {
        sh.cols.set(i, 64.);
        sh.rows.set(i, 20.);
    }
    let pos = if custom { [200., 60.] } else { [64., 20.] };
    sh.cols.set(0, pos[0]);
    sh.rows.set(0, pos[1]);
    if hidden {
        sh.hidden_cols.insert(1);
        sh.hidden_rows_user.insert(1);
    }
    sh.layout_dirty = true;
    let mut p = PivotTableModel::new(
        "Sales".into(),
        "Data".into(),
        Some(w.sheet(0).identity),
        1,
        (0, 0),
        PivotSpec2 {
            source: (0, 0, 2, 1),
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
    p.ensure_ext_synced();
    p.modified = true;
    p.options.slicers.push(PivotSlicerSpec {
        id: next_pivot_id(),
        col: 0,
        title: "Region".into(),
        native_name: "Slicer_Region".into(),
        cache_name: "RegionCache".into(),
        pos,
        width: 128.,
        height: 80.,
        ..Default::default()
    });
    w.pivots.push(p);
    w
}

fn drawing(file: &Path) -> (String, String) {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(file).unwrap()).unwrap();
    let path = zip
        .file_names()
        .map(|name| name.unwrap().into_owned())
        .find(|p| p.starts_with("xl/drawings/drawing") && p.ends_with(".xml"))
        .unwrap()
        .to_string();
    let mut xml = String::new();
    zip.by_name(&path)
        .unwrap()
        .read_to_string(&mut xml)
        .unwrap();
    (path, xml)
}

fn coords(xml: &str, tag: &str) -> [i64; 4] {
    let doc = roxmltree::Document::parse(xml).unwrap();
    let anchors: Vec<_> = doc
        .descendants()
        .filter(|n| n.has_tag_name("twoCellAnchor"))
        .collect();
    assert_eq!(anchors.len(), 1);
    let node = anchors[0].children().find(|n| n.has_tag_name(tag)).unwrap();
    ["col", "colOff", "row", "rowOff"].map(|k| {
        node.children()
            .find(|n| n.has_tag_name(k))
            .unwrap()
            .text()
            .unwrap()
            .parse()
            .unwrap()
    })
}

#[test]
fn m5p2d_1417_compatibility_choice_keeps_control_and_edits_real_anchor() {
    for wrapper in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("seed.xlsx");
        xlsx::save_atomic(&file, &make_slicer(false, false)).unwrap();
        let (k, raw) = drawing(&file);
        assert_eq!(coords(&raw, "from"), [1, 0, 1, 0]);
        if wrapper {
            let xml=raw.replace("<xdr:twoCellAnchor ",r#"<mc:AlternateContent xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" xmlns:sle="http://schemas.microsoft.com/office/drawing/2010/slicer"><mc:Choice Requires="sle"><xdr:twoCellAnchor "#)
                .replace("</xdr:twoCellAnchor>","</xdr:twoCellAnchor></mc:Choice><mc:Fallback/></mc:AlternateContent>");
            assert!(xml.contains("mc:Choice"));
            crate::fixups::write_parts(&file, &[(k, xml.into_bytes())]).unwrap();
        }
        let mut back = xlsx::load(&file).unwrap();
        assert_eq!(back.pivots[0].options.slicers[0].pos, [64., 20.]);
        back.pivots[0].options.slicers[0].pos = [192., 120.];
        back.pivots[0].modified = true;
        back.dirty = true;
        let out = dir.path().join("moved.xlsx");
        xlsx::save_atomic(&out, &back).unwrap();
        let (_, xml) = drawing(&out);
        assert_eq!(coords(&xml, "from"), [3, 0, 6, 0]);
        assert_eq!(coords(&xml, "to"), [5, 0, 10, 0]);
        if wrapper {
            assert!(xml.contains("mc:Choice") && xml.contains("mc:Fallback"));
        }
        let reopened = xlsx::load(&out).unwrap();
        assert_eq!(reopened.pivots[0].options.slicers.len(), 1);
        assert_eq!(reopened.pivots[0].options.slicers[0].pos, [192., 120.]);
    }
}

#[test]
fn m5p2d_1418_slicer_markers_use_actual_visible_axis_sizes_and_offsets() {
    for hidden in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("axis.xlsx");
        xlsx::save_atomic(&file, &make_slicer(true, hidden)).unwrap();
        let (_, raw) = drawing(&file);
        let from = if hidden { 2 } else { 1 };
        assert_eq!(coords(&raw, "from"), [from, 0, from, 0]);
        assert_eq!(coords(&raw, "to"), [from + 2, 0, from + 4, 0]);
        let mut back = xlsx::load(&file).unwrap();
        assert_eq!(back.pivots[0].options.slicers[0].pos, [200., 60.]);
        back.pivots[0].options.slicers[0].pos = [265., 82.];
        back.pivots[0].modified = true;
        back.dirty = true;
        let out = dir.path().join("drag.xlsx");
        xlsx::save_atomic(&out, &back).unwrap();
        let (_, xml) = drawing(&out);
        assert_eq!(coords(&xml, "from"), [from + 1, 9525, from + 1, 19050]);
        assert_eq!(coords(&xml, "to"), [from + 3, 9525, from + 5, 19050]);
        let reopened = xlsx::load(&out).unwrap();
        let slicer = &reopened.pivots[0].options.slicers[0];
        assert_eq!(slicer.pos, [265., 82.]);
        assert_eq!((slicer.width, slicer.height), (128., 80.));
    }
}

#[test]
fn m5p2d_1418_slicer_height_tracks_saved_default_and_preserves_explicit_rows() {
    use crate::layout::{Axis, DEFAULT_ROW_H};

    for (default, mixed) in [(DEFAULT_ROW_H, false), (DEFAULT_ROW_H, true), (27., true), (0., true)] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("fresh.xlsx");
        let mut book = make_slicer(false, false);
        let sheet = book.sheet_mut(1);
        sheet.rows = Axis::new(default);
        if mixed {
            sheet.rows.set(0, 60.);
            sheet.hidden_rows_user.insert(1);
            if default == 0. {
                for row in 2..24 {
                    sheet.rows.set(row, 20.);
                }
            }
        }
        let slicer = &mut book.pivots[0].options.slicers[0];
        slicer.pos = [64., 100.];
        slicer.height = 180.;
        xlsx::save_atomic(&file, &book).unwrap();
        assert_eq!(book.sheet(1).rows.default_size(), default);
        let mut back = xlsx::load(&file).unwrap();
        let saved = &back.pivots[0].options.slicers[0];
        assert_eq!(saved.pos, [64., 100.]);
        assert_eq!(saved.height, 180.);
        if mixed {
            assert_eq!(back.sheet(1).rows.size(0), 60.);
            assert!(back.sheet(1).hidden_rows_user.contains(&1));
        }
        if default != DEFAULT_ROW_H {
            assert_eq!(back.sheet(1).rows.default_size(), default);
        }
        back.pivots[0].options.slicers[0].pos[1] += 5.;
        back.pivots[0].modified = true;
        back.dirty = true;
        let moved = dir.path().join("moved.xlsx");
        xlsx::save_atomic(&moved, &back).unwrap();
        let reopened = xlsx::load(&moved).unwrap();
        let saved = &reopened.pivots[0].options.slicers[0];
        assert_eq!(saved.pos, [64., 105.]);
        assert_eq!(saved.height, 180.);
    }
}
