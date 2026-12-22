use sheetcore::{
    model::{Cell, Sheet, Value, Workbook},
    pivot::Agg,
    pivot_engine::{PivotTableModel, compute_table_with_styles, write_table_styled},
    pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField},
    structural::{Structural, apply_structural_wb},
    xlsx,
};

fn report(configure: impl FnOnce(&mut PivotTableModel)) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Source".into();
    wb.sheets.push(Sheet::new("Dest"));
    for (r, (region, sales, cost)) in [
        ("Region", 0., 0.),
        ("East", 100., 15.),
        ("West", 50., 12.),
        ("West", 10., 3.),
        ("East", 40., 10.),
    ]
    .into_iter()
    .enumerate()
    {
        for (col, v) in [
            Value::Text(region.into()),
            Value::Number(sales),
            Value::Number(cost),
        ]
        .into_iter()
        .enumerate()
        {
            let value = match (r, col) {
                (0, 1) => Value::Text("Sales".into()),
                (0, 2) => Value::Text("Cost".into()),
                _ => v,
            };
            wb.sheets[0].set(
                r as u32,
                col as u32,
                Cell {
                    value,
                    formula: None,
                },
            );
        }
    }
    let spec = PivotSpec2 {
        source: (0, 0, 4, 2),
        rows: vec![AxisField::plain(0)],
        cols: vec![],
        filters: vec![],
        values: vec![ValueField {
            col: 1,
            agg: Agg::Sum,
            label: Some("MySum".into()),
            show_as: ShowAs::Normal,
            base: None,
        }],
        layout: PivotLayout::default(),
    };
    let mut m = PivotTableModel::new(
        "MyPivot".into(),
        "Source".into(),
        Some(wb.sheets[0].identity),
        1,
        (2, 1),
        spec,
    );
    m.ensure_ext_synced();
    configure(&mut m);
    m.ensure_ext_synced();
    let computed = compute_table_with_styles(&wb.sheets[0], &wb.styles, &m);
    m.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, m.anchor, &computed, &m);
    m.last_meta = computed.meta;
    wb.pivots.push(m);
    wb
}

fn with_calculations(m: &mut PivotTableModel) {
    m.options.calc_fields = vec![
        ("Gross".into(), "=Sales-Cost".into()),
        ("Margin".into(), "=Gross/Sales*100".into()),
    ];
}

fn write_and_reload(path: &std::path::Path, wb: &Workbook) -> Workbook {
    xlsx::save_atomic(path, wb).unwrap();
    let out = xlsx::load(path).unwrap();
    assert!(out.biff8_source.is_some());
    out
}

fn stream(path: &std::path::Path, key: &str) -> Vec<u8> {
    use std::io::Read;
    let mut bytes = vec![];
    cfb::open(path)
        .unwrap()
        .open_stream(key)
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}

#[test]
fn native_calculated_measures_survive_source_insert_rename_move_and_delete_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("measures.xls");
    let mut wb = write_and_reload(&path, &report(with_calculations));
    let cache = stream(&path, "/_SX_DB_CUR/0001");
    let mut bytes = cache.as_slice();
    let mut tags = Vec::new();
    while !bytes.is_empty() {
        tags.push(u16::from_le_bytes([bytes[0], bytes[1]]));
        bytes = &bytes[4 + u16::from_le_bytes([bytes[2], bytes[3]]) as usize..];
    }
    assert_eq!(tags.iter().filter(|&&v| v == 0xf9).count(), 2);
    assert_eq!(tags.iter().filter(|&&v| v == 0xf6).count(), 4);
    let key = sheetcore::model::CellRef::new(11, 3);
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 1 });
    wb.sheets[1].notes.insert(
        key,
        sheetcore::notes::Note {
            r: key.row,
            c: key.col,
            text: "review".into(),
            author: "A".into(),
        },
    );
    wb.sheets[1].notes_dirty = true;
    assert!(sheetcore::sheet_ops::rename_sheet(&mut wb, 0, "Sales Data"));
    assert!(sheetcore::sheet_ops::move_sheet(&mut wb, 0, 1));
    let mut second = write_and_reload(&path, &wb);
    assert_eq!(second.pivots[0].spec.source, (1, 0, 5, 2));
    assert_eq!(second.pivots[0].source_sheet, "Sales Data");
    assert_eq!(
        second.pivots[0].source_sheet_id,
        Some(second.sheets[1].identity)
    );
    assert_eq!(second.sheets[0].notes[&key].text, "review");
    apply_structural_wb(&mut second, 1, &Structural::DeleteRows { at: 0, n: 1 });
    let third = write_and_reload(&path, &second);
    assert_eq!(third.pivots[0].spec.source, (0, 0, 4, 2));
    assert_eq!(
        third.pivots[0].options.calc_fields,
        wb.pivots[0].options.calc_fields
    );
    assert_eq!(third.sheets[0].value(5, 3), Value::Number(160.));
    assert_eq!(third.sheets[0].value(5, 4), Value::Number(80.));
}

#[test]
fn native_page_filter_and_slicer_retain_selected_items() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("page.xls");
    let mut wb = report(|m| {
        m.spec.filters.push(sheetcore::pivot_multi::FilterField {
            col: 2,
            keep: vec!["15".into(), "10".into()],
        });
        m.options
            .slicers
            .push(sheetcore::pivot_engine::PivotSlicerSpec {
                id: 10,
                col: 0,
                title: "Location".into(),
                ..Default::default()
            });
        m.options.slicer_filters.insert(0, vec!["East".into()]);
    });
    wb.pivots[0].options.slicers[0].display_sheet = Some(wb.sheets[0].identity);
    let first = write_and_reload(&path, &wb);
    let second = write_and_reload(&path, &first);
    assert_eq!(
        second.pivots[0].options.slicers[0].display_sheet,
        Some(second.sheets[0].identity)
    );
    assert_eq!(second.pivots[0].spec.filters, wb.pivots[0].spec.filters);
    assert_eq!(
        second.pivots[0].options.slicer_filters,
        wb.pivots[0].options.slicer_filters
    );
    let p = &second.pivots[0];
    assert_eq!(
        second.sheets[1].value(p.rect.2, p.rect.3),
        Value::Number(140.)
    );
    assert!(cfb::open(&path).unwrap().is_stream("/_SX_DB_CUR/0001"));
}

#[test]
fn checked_grid_keeps_non_native_calculations_and_rejects_changed_cells() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..5 {
        let path = dir.path().join(format!("checked{i}.xls"));
        let wb = report(|m| match i {
            0 => m.options.calc_items = vec![("Diff".into(), "=East-West".into())],
            1 => m.spec.values[0].agg = Agg::DistinctCount,
            2 => m.spec.values[0].agg = Agg::Median,
            3 => m.spec.values[0].show_as = ShowAs::RankDesc,
            _ => {
                m.options.slicer_filters.insert(2, vec!["15".into()]);
            }
        });
        let first = write_and_reload(&path, &wb);
        let mut second = write_and_reload(&path, &first);
        assert_eq!(xlsx::biff8_grid_report_count(&second), 1);
        assert_eq!(second.pivots[0].spec, wb.pivots[0].spec);
        assert_eq!(second.pivots[0].options, wb.pivots[0].options);
        assert!(!cfb::open(&path).unwrap().exists("/_SX_DB_CUR/0001"));
        if i == 0 {
            assert_eq!(second.sheets[1].value(5, 2), Value::Number(80.));
            // Excel counts a calculated item in the totals: 200 plus the difference of 80.
            assert_eq!(second.sheets[1].value(6, 2), Value::Number(280.));
        }
        let bytes = std::fs::read(&path).unwrap();
        second.sheets[1].set(
            3,
            2,
            Cell {
                value: Value::Number(911.),
                formula: None,
            },
        );
        assert!(xlsx::save_atomic(&path, &second).is_err());
        assert_eq!(bytes, std::fs::read(&path).unwrap());
    }
}

#[test]
fn external_cached_pivot_preserves_original_stream_until_edited_then_removes_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.xls");
    xlsx::save_atomic(&path, &report(|_| {})).unwrap();
    {
        let mut cf = cfb::open_rw(&path).unwrap();
        cf.remove_stream("/CELLAN.BIFF8").unwrap();
        cf.flush().unwrap();
    }
    let mut wb = xlsx::load(&path).unwrap();
    assert_eq!(wb.pivots.len(), 1);
    let cache = stream(&path, "/_SX_DB_CUR/0001");
    let before = std::fs::read(&path).unwrap();
    let mut changed = wb.clone();
    changed.sheets[1].set(
        3,
        2,
        Cell {
            value: Value::Number(911.),
            formula: None,
        },
    );
    assert!(xlsx::save_atomic(&path, &changed).is_err());
    assert_eq!(before, std::fs::read(&path).unwrap());
    wb.sheets[1].set(
        44,
        1,
        Cell {
            value: Value::Number(19.),
            formula: None,
        },
    );
    let mut wb = write_and_reload(&path, &wb);
    assert!(!cfb::open(&path).unwrap().exists("/CELLAN.BIFF8"));
    assert_eq!(cache, stream(&path, "/_SX_DB_CUR/0001"));
    let mut removed = wb.clone();
    removed.pivots.clear();
    let clean = dir.path().join("delete.xls");
    std::fs::copy(&path, &clean).unwrap();
    removed.path = Some(clean.clone());
    assert!(write_and_reload(&clean, &removed).pivots.is_empty());
    assert!(!cfb::open(&clean).unwrap().exists("/_SX_DB_CUR/0001"));
    wb.pivots[0].name = "Reviewed".into();
    let mut wb = write_and_reload(&path, &wb);
    assert_eq!(wb.pivots[0].name, "Reviewed");
    wb.pivots.clear();
    let wb = write_and_reload(&path, &wb);
    assert!(wb.pivots.is_empty());
    assert_eq!(wb.sheets[1].value(44, 1), Value::Number(19.));
    assert!(!cfb::open(&path).unwrap().exists("/_SX_DB_CUR/0001"));
}

#[test]
fn save_receipt_follows_tab_identity_across_inflight_rename_and_reorder() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("race.xls");
    let mut wb = write_and_reload(&path, &report(|_| {}));
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 2 });
    let receipt = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    assert!(sheetcore::sheet_ops::rename_sheet(&mut wb, 0, "Renamed"));
    assert!(sheetcore::sheet_ops::move_sheet(&mut wb, 0, 1));
    apply_structural_wb(&mut wb, 1, &Structural::InsertRows { at: 0, n: 1 });
    receipt.apply_to(&mut wb);
    assert!(wb.dirty);
    assert_eq!(wb.biff8_row_ops.len(), 1);
    assert_eq!(wb.pivot_shifts.len(), 1);
    assert_eq!(wb.pivot_shifts[0].0, "Renamed");
    let wb = write_and_reload(&path, &wb);
    assert_eq!(wb.pivots[0].spec.source, (3, 0, 7, 2));
    assert_eq!(wb.sheets[1].value(3, 1), Value::text("Sales"));
}

#[test]
fn catalog_cannot_expand_page_rows_or_remove_a_partial_view() {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("report.xls");
    let mut wb = report(|_| {});
    wb.sheets[1].set(
        0,
        1,
        Cell {
            value: Value::text("outside"),
            formula: None,
        },
    );
    xlsx::save_atomic(&src, &wb).unwrap();
    let bytes = stream(&src, "/CELLAN.BIFF8");
    let magic = b"CELLAN-BIFF8-1\n";
    for mode in 0..2 {
        let p = dir.path().join(format!("corrupt{mode}.xls"));
        std::fs::copy(&src, &p).unwrap();
        let mut data: serde_json::Value =
            serde_json::from_slice(&bytes[magic.len() + 32..]).unwrap();
        let target = &mut data["views"][0];
        if mode == 0 {
            target["len"] = serde_json::json!(0);
            target["records"] = serde_json::json!(Sha256::digest([]).to_vec());
        } else {
            target["model"]["spec"]["filters"] = serde_json::json!([{"col":2,"keep":[]}]);
            target["model"]["anchor"][0] = serde_json::json!(0);
            target["model"]["rect"][0] = serde_json::json!(0);
        }
        let payload = serde_json::to_vec(&data).unwrap();
        {
            let mut cf = cfb::open_rw(&p).unwrap();
            let mut stream = cf.create_stream("/CELLAN.BIFF8").unwrap();
            stream.write_all(magic).unwrap();
            stream.write_all(&Sha256::digest(&payload)).unwrap();
            stream.write_all(&payload).unwrap();
            stream.flush().unwrap();
        }
        let original = std::fs::read(&p).unwrap();
        let (read, diag) = xlsx::load_diag(&p).unwrap();
        assert!(diag.has_fatal() && read.biff8_source.is_none() && read.pivots.is_empty());
        assert_eq!(read.sheets[1].value(0, 1), Value::text("outside"));
        assert!(xlsx::save_atomic(&p, &read).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), original);
    }
}

#[test]
fn row_replay_allows_new_note_without_managed_reports() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.xls");
    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/office-compat/metadata.xls"
        ),
        &path,
    )
    .unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 30, n: 1 });
    let key = sheetcore::model::CellRef::new(30, 3);
    wb.sheets[0].notes.insert(
        key,
        sheetcore::notes::Note {
            r: 30,
            c: 3,
            text: "review".into(),
            author: "A".into(),
        },
    );
    wb.sheets[0].notes_dirty = true;
    let saved = write_and_reload(&path, &wb);
    assert_eq!(saved.sheets[0].notes, wb.sheets[0].notes);
}

fn discussion(row: u32, col: u32, texts: &[&str]) -> sheetcore::notes::ThreadedComment {
    sheetcore::notes::ThreadedComment {
        r: row,
        c: col,
        resolved: false,
        entries: texts
            .iter()
            .enumerate()
            .map(|(i, text)| sheetcore::notes::ThreadEntry {
                id: format!("{{00000000-0000-0000-0000-{:012}}}", i + 1),
                author: "Reviewer".into(),
                timestamp: "2026-12-17T00:00:00Z".into(),
                text: (*text).into(),
            })
            .collect(),
    }
}

/// A native report and a checked grid on one sheet.
fn mixed_reports() -> Workbook {
    let mut wb = report(|_| {});
    let mut grid = report(|m| {
        m.name = "Distinct".into();
        m.anchor = (2, 6);
        m.spec.values[0].agg = Agg::DistinctCount;
    })
    .pivots
    .remove(0);
    grid.id = wb.pivots[0].id + 1;
    grid.source_sheet_id = Some(wb.sheets[0].identity);
    let computed = compute_table_with_styles(&wb.sheets[0], &wb.styles, &grid);
    grid.rect = write_table_styled(
        &mut wb.sheets[1],
        &mut wb.styles,
        grid.anchor,
        &computed,
        &grid,
    );
    grid.last_meta = computed.meta;
    wb.pivots.push(grid);
    wb
}

#[test]
fn checked_grid_and_discussions_survive_fresh_and_incremental_saves() {
    let dir = tempfile::tempdir().unwrap();
    for mixed in [false, true] {
        let path = dir.path().join(format!("discussion{mixed}.xls"));
        let mut wb = if mixed {
            mixed_reports()
        } else {
            report(|m| m.spec.values[0].agg = Agg::Median)
        };
        let key = sheetcore::CellRef::new;
        wb.sheets[0]
            .threads
            .insert(key(1, 1), discussion(1, 1, &["Is this final?"]));
        wb.sheets[1]
            .threads
            .insert(key(20, 1), discussion(20, 1, &["Outside the report"]));
        let mut first = write_and_reload(&path, &wb);
        assert_eq!(xlsx::biff8_grid_report_count(&first), 1);
        for (saved, live) in first.sheets.iter().zip(&wb.sheets) {
            assert_eq!(saved.threads, live.threads);
            assert!(saved.notes.is_empty());
        }
        // Reply, start another discussion and edit a cell next to the reports.
        first.sheets[0]
            .threads
            .insert(key(1, 1), discussion(1, 1, &["Is this final?", "Yes"]));
        first.sheets[1]
            .threads
            .insert(key(30, 2), discussion(30, 2, &["New"]));
        for sheet in &mut first.sheets {
            sheet.threads_dirty = true;
        }
        first.sheets[1].set(
            40,
            0,
            Cell {
                value: Value::Number(7.),
                formula: None,
            },
        );
        let second = write_and_reload(&path, &first);
        let copy = dir.path().join(format!("copy{mixed}.xls"));
        xlsx::save_atomic(&copy, &second).unwrap();
        for saved in [second, xlsx::load(&copy).unwrap()] {
            assert_eq!(saved.pivots.len(), wb.pivots.len());
            for (a, b) in saved.pivots.iter().zip(&wb.pivots) {
                assert_eq!((&a.spec, a.rect), (&b.spec, b.rect));
            }
            for (a, b) in saved.sheets.iter().zip(&first.sheets) {
                assert_eq!(a.threads, b.threads);
                assert!(a.notes.is_empty());
            }
            assert_eq!(saved.sheets[1].value(40, 0), Value::Number(7.));
        }
    }
}

#[test]
fn catalog_grid_cannot_claim_other_cells_or_a_native_report() {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("mixed.xls");
    let wb = mixed_reports();
    xlsx::save_atomic(&src, &wb).unwrap();
    assert_eq!(xlsx::load(&src).unwrap().pivots.len(), 2);
    let magic = b"CELLAN-BIFF8-2\n";
    let bytes = stream(&src, "/CELLAN.BIFF8");
    let native = wb.pivots[0].rect;
    let grid = wb.pivots[1].rect;
    for mode in 0..4 {
        let p = dir.path().join(format!("claim{mode}.xls"));
        std::fs::copy(&src, &p).unwrap();
        let mut data: serde_json::Value =
            serde_json::from_slice(&bytes[magic.len() + 32..]).unwrap();
        let model = &mut data["grids"][0][1];
        match mode {
            // One more row of cells which the report never wrote.
            0 => model["rect"] = serde_json::json!([grid.0, grid.1, grid.2 + 1, grid.3]),
            // Over the neighbouring native report.
            1 => {
                model["anchor"] = serde_json::json!([native.0, native.1]);
                model["rect"] = serde_json::json!([native.0, native.1, grid.2, grid.3]);
            }
            // A different calculation than the one behind the stored values.
            2 => {
                model["spec"]["values"][0]["agg"] = serde_json::to_value(Agg::Median).unwrap();
            }
            // Relative merges beyond the stored report.
            _ => model["label_merges"] = serde_json::json!([[0, 0, 1, 0]]),
        }
        let changed = serde_json::to_vec(&data).unwrap();
        assert_ne!(changed, bytes[magic.len() + 32..], "mode {mode}");
        {
            let mut cf = cfb::open_rw(&p).unwrap();
            let mut stream = cf.create_stream("/CELLAN.BIFF8").unwrap();
            stream.write_all(magic).unwrap();
            stream.write_all(&Sha256::digest(&changed)).unwrap();
            stream.write_all(&changed).unwrap();
            stream.flush().unwrap();
        }
        let original = std::fs::read(&p).unwrap();
        let (read, diag) = xlsx::load_diag(&p).unwrap();
        assert!(
            diag.has_fatal() && read.biff8_source.is_none() && read.pivots.is_empty(),
            "mode {mode}"
        );
        assert_eq!(read.sheets[1].value(3, 2), wb.sheets[1].value(3, 2));
        assert!(xlsx::save_atomic(&p, &read).is_err());
        assert_eq!(std::fs::read(&p).unwrap(), original);
    }
}
