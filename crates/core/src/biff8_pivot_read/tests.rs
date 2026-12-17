use super::*;
use crate::model::{Cell, Sheet, Value};
use crate::pivot::Agg;
use crate::pivot_engine::{compute_table_with_styles, write_table_styled};
use crate::pivot_multi::{AxisField, PivotSpec2, ShowAs, ValueField};
use std::io::Cursor;

fn fixture() -> (cfb::CompoundFile<Cursor<Vec<u8>>>, Vec<u8>, Workbook) {
    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("Report"));
    for (r, (label, value)) in [
        ("Region", Value::text("Amount")),
        ("East", Value::Number(4.0)),
        ("West", Value::Number(8.0)),
        ("East", Value::Number(10.0)),
    ]
    .into_iter()
    .enumerate()
    {
        for (c, value) in [Value::text(label), value].into_iter().enumerate() {
            wb.sheets[0].set(
                1 + r as u32,
                2 + c as u32,
                Cell {
                    value,
                    formula: None,
                },
            );
        }
    }
    let spec = PivotSpec2 {
        source: (1, 2, 4, 3),
        rows: vec![AxisField::plain(2)],
        cols: vec![],
        filters: vec![],
        values: vec![ValueField {
            col: 3,
            agg: Agg::Avg,
            label: Some("Mean".into()),
            show_as: ShowAs::Normal,
            base: None,
        }],
        layout: Default::default(),
    };
    let mut model = PivotTableModel::new(
        "Report1".into(),
        wb.sheets[0].name.clone(),
        Some(wb.sheets[0].identity),
        1,
        (3, 1),
        spec,
    );
    let table = compute_table_with_styles(&wb.sheets[0], &wb.styles, &model);
    model.rect = write_table_styled(
        &mut wb.sheets[1],
        &mut wb.styles,
        model.anchor,
        &table,
        &model,
    );
    model.last_meta = table.meta;
    wb.pivots.push(model);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("base.xls");
    crate::xlsx::save_atomic(&path, &wb).unwrap();
    let mut cf = cfb::CompoundFile::open(Cursor::new(std::fs::read(&path).unwrap())).unwrap();
    cf.remove_stream("/CELLAN.BIFF8").unwrap();
    let mut data = Vec::new();
    cf.open_stream("/Workbook")
        .unwrap()
        .read_to_end(&mut data)
        .unwrap();
    let raw = crate::xls_read::load_from_stream(&path, &data).unwrap();
    (cf, data, raw)
}

fn rec(tag: u16, b: &[u8]) -> Vec<u8> {
    [
        tag.to_le_bytes().as_slice(),
        &(b.len() as u16).to_le_bytes(),
        b,
    ]
    .concat()
}

#[test]
fn recovers_cached_report_without_cellan_stream() {
    let (mut cf, data, wb) = fixture();
    let mut reports = read(&mut cf, &data, &wb).unwrap();
    assert_eq!(reports.len(), 1);
    let report = reports.remove(0);
    let model = report.model;
    assert_eq!(model.target_sheet, 1);
    assert_eq!(model.source_sheet_id, Some(wb.sheets[0].identity));
    assert_eq!(model.spec.source, (1, 2, 4, 3));
    assert_eq!(model.spec.rows[0].col, 2);
    assert_eq!(model.spec.values[0].agg, Agg::Avg);
    assert_eq!(model.spec.values[0].label.as_deref(), Some("Mean"));
    assert_eq!(model.rect, model.last_meta.rect);
    assert_eq!(model.last_meta.header_rows, 1);
    // The classic Excel 2000/2003 compatibility extension belongs entirely
    // to this report. Do not leave behind any detached FRT when deleting it.
    let mut globals = Vec::new();
    for kind in [0, 2, 0x18, 0xff] {
        let mut b = vec![0; if kind == 2 { 28 } else { 12 }];
        b[..6].copy_from_slice(&[0x64, 8, 0, 0, 3, kind]);
        if kind == 0 {
            b[6..8].copy_from_slice(&report.stream.to_le_bytes());
        }
        globals.extend(rec(0x864, &b));
    }
    let mut qsi = vec![2, 8, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0, 8, 0, 16, 0, 7, 0, 0];
    qsi.extend_from_slice(b"Report1");
    qsi.extend_from_slice(&[0, 0]);
    let mut view = rec(0x802, &qsi);
    view.extend(rec(
        0x810,
        &[16, 8, 0, 0, 0, 0, 0, 0, 32, 0, 0, 0, 1, 0, 0, 0, 0],
    ));
    let (g, v) = (report.globals.end, report.records.end);
    let layout = WorkbookLayout::parse(&data).unwrap();
    let extended = crate::biff8_added_sheets::relocate(
        &data,
        &layout,
        vec![(g..g, globals.clone()), (v..v, view.clone())],
    )
    .unwrap();
    let imports = read(&mut cf, &extended, &wb).unwrap();
    assert_eq!(imports.len(), 1);
    assert!(extended[imports[0].globals.clone()].ends_with(&globals));
    assert!(extended[imports[0].records.clone()].ends_with(&view));
    // Deleting the two delimited blocks leaves the exact same original grid.
    let remove = |item: &Imported| {
        vec![
            (item.globals.clone(), vec![]),
            (item.records.clone(), vec![]),
        ]
    };
    let stripped = crate::biff8_added_sheets::relocate(
        &extended,
        &WorkbookLayout::parse(&extended).unwrap(),
        remove(&imports[0]),
    )
    .unwrap();
    let baseline = crate::biff8_added_sheets::relocate(
        &data,
        &layout,
        vec![(report.globals, vec![]), (report.records, vec![])],
    )
    .unwrap();
    assert_eq!(stripped, baseline);
}

#[test]
fn classic_header_alignment_is_idempotent_and_preserves_the_report_footprint() {
    let (mut cf, data, mut wb) = fixture();
    let mut m = read(&mut cf, &data, &wb).unwrap().remove(0).model;
    let before = m.last_meta.clone();
    align_imported_header(&mut m, &wb);
    assert_eq!(m.last_meta, before);
    m.rect.2 += 1;
    m.last_meta.rect = m.rect;
    align_imported_header(&mut m, &wb);
    assert_eq!(m.last_meta.header_rows, 1);
    wb.sheets[1].set(
        m.rect.0,
        m.rect.1,
        Cell {
            value: Value::text("Mean"),
            formula: None,
        },
    );
    align_imported_header(&mut m, &wb);
    align_imported_header(&mut m, &wb);
    assert_eq!(m.last_meta.header_rows, 2);
    assert_eq!(m.last_meta.rect, m.rect);
    assert_eq!(m.last_meta.row_kinds[1..], before.row_kinds);
    assert_eq!(
        m.last_meta.row_paths_by_grid_row[1..],
        before.row_paths_by_grid_row
    );
}

#[test]
fn ambiguous_native_reports_stay_opaque() {
    let (mut cf, data, mut wb) = fixture();
    let original = read(&mut cf, &data, &wb).unwrap().remove(0);
    let end = original.records.end;
    let layout = WorkbookLayout::parse(&data).unwrap();
    let mut shared = data[original.records.clone()].to_vec();
    // A disjoint second SXVIEW is still unsafe when referencing the same cache.
    for offset in [4, 6, 12, 14] {
        let n = word(&shared, offset).unwrap() + 20;
        shared[offset..offset + 2].copy_from_slice(&n.to_le_bytes());
    }
    for bytes in [
        shared,
        data[original.records.clone()].to_vec(), // overlapping views
        rec(0x864, &[0; 12]),                    // unsupported extension
        rec(0x858, &[0; 12]),                    // PivotChart link
    ] {
        let unsafe_data =
            crate::biff8_added_sheets::relocate(&data, &layout, vec![(end..end, bytes)]).unwrap();
        assert!(read(&mut cf, &unsafe_data, &wb).unwrap().is_empty());
    }
    let mut broken = data.clone();
    let at = original.globals.start + 4;
    broken[at..at + 2].copy_from_slice(&u16::MAX.to_le_bytes());
    assert!(read(&mut cf, &broken, &wb).unwrap().is_empty());
    let (_, _, last, col) = original.model.rect;
    wb.sheets[1].set(
        last,
        col,
        Cell {
            value: Value::Number(-17.),
            formula: None,
        },
    );
    assert!(read(&mut cf, &data, &wb).unwrap().is_empty());
}
