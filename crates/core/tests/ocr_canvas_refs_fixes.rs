use std::sync::Arc;

use sheetcore::axis_structural_sync::{AxisStructuralPatch, SubtotalIntent, SubtotalPatch};
use sheetcore::band_delete::BandRowIntervals;
use sheetcore::band_delete_sync::DeleteBandRowsPatch;
use sheetcore::cell_images::CellImage;
use sheetcore::cell_shift_patch::CellShiftOverlay;
use sheetcore::cell_shift_patch::CellShiftPatch;
use sheetcore::charts::{Chart, ChartKind, ChartPlacement, Series};
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::pic::Picture;
use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::PivotTableModel;
use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use sheetcore::sheet_ops::{
    delete_sheet, duplicate_sheet_in_workbook, move_sheet, rename_sheet, reorder_sheet,
};
use sheetcore::structural::{
    CellShift, Structural, apply_structural_wb, delete_row_intervals_wb, move_rows_wb,
};
use sheetcore::subtotal::{SubFn, SubtotalOpts};
use sheetcore::textbox::{AnchorEditAs, DisplayShape, ForeignAnchor, ShapeKind, TextBox};
use sheetcore::tx::{SheetTabIntent, TxIntent, WorkbookTx};
use sheetcore::undo::{UndoStack, snapshot_structure};

fn sample_png_bytes() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
        0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
        0x00, 0x90, 0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08,
        0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D,
        0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]
}

fn num_cell(v: f64) -> Cell {
    Cell {
        value: Value::Number(v),
        formula: None,
    }
}

fn text_cell(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn make_pivot_model(wb: &Workbook, name: &str, target_sheet: usize) -> PivotTableModel {
    PivotTableModel::new(
        name.into(),
        wb.sheets[target_sheet].name.clone(),
        Some(wb.sheets[target_sheet].identity),
        target_sheet,
        (10, 0),
        PivotSpec2 {
            source: (0, 0, 5, 2),
            rows: vec![AxisField::plain(0)],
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
    )
}

#[test]
fn c1_structural_undo_restores_chart_title_axis_and_extra_refs_same_and_foreign_sheet() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    let mut dash = Sheet::new("Dash");
    dash.identity = wb.sheets[0].identity.wrapping_add(1);
    wb.sheets.push(dash);

    // Same-sheet chart with title/axis/extra refs on Data.
    let mut local_chart = Chart::default();
    local_chart.part = "xl/charts/chart1.xml".into();
    local_chart.title_ref = "Data!$A$5".into();
    local_chart.x_axis.title_ref = "Data!$B$5".into();
    local_chart.y_axis.title_ref = "Data!$C$5".into();
    local_chart.y2_axis.title_ref = "Data!$D$5".into();
    local_chart.extra_refs = vec!["Data!$E$5:$E$8".into(), "Data!$F$6".into()];
    local_chart.series.push(Series {
        name_ref: "Data!$A$1".into(),
        cat_ref: "Data!$A$2:$A$3".into(),
        val_ref: "Data!$B$2:$B$3".into(),
        ..Default::default()
    });
    wb.sheets[0].charts.push(local_chart);

    // Foreign-sheet chart that references Data ONLY via title_ref, axis title_refs, and extra_refs
    // (series refs point strictly to Dash so foreign-sheet capture MUST visit title/axis/extra refs!).
    let mut foreign_chart = Chart::default();
    foreign_chart.part = "xl/charts/chart2.xml".into();
    foreign_chart.title_ref = "Data!$A$5".into();
    foreign_chart.x_axis.title_ref = "Data!$B$5".into();
    foreign_chart.y_axis.title_ref = "Data!$C$5".into();
    foreign_chart.y2_axis.title_ref = "Data!$D$5".into();
    foreign_chart.extra_refs = vec!["Data!$E$5:$E$8".into()];
    foreign_chart.series.push(Series {
        name_ref: "Dash!$A$1".into(),
        cat_ref: "Dash!$A$2:$A$3".into(),
        val_ref: "Dash!$B$2:$B$3".into(),
        ..Default::default()
    });
    wb.sheets[1].charts.push(foreign_chart);

    // Test both InsertRows and DeleteRows (deleting row 4 -> 0-based row 4 is row 5 -> #REF!).
    for op in [
        Structural::InsertRows { at: 3, n: 2 },
        Structural::DeleteRows { at: 4, n: 1 },
    ] {
        let mut live = wb.clone();
        let before = snapshot_structure(&live, 0, &op);
        apply_structural_wb(&mut live, 0, &op);
        let after = before.capture_after(&live);

        // Clear ref_fixes to simulate an intermediate save before Undo.
        live.sheets[0].charts[0].ref_fixes.clear();
        live.sheets[1].charts[0].ref_fixes.clear();

        let mut stack = UndoStack::new();
        stack.push_structure("struct", before, after, (0, 0, 0));

        // Guard test: adding an untracked foreign chart referencing Data via title_ref/extra_refs
        // after the structural op MUST block Undo!
        let mut tampered_title = live.clone();
        let mut extra_ch = Chart::default();
        extra_ch.title_ref = "Data!$A$20".into();
        tampered_title.sheets[1].charts.push(extra_ch);
        assert!(
            stack
                .undo_workbook(&mut tampered_title, |_, _, _, _| true)
                .is_none(),
            "{op:?}: untracked foreign chart title_ref must block structural undo"
        );

        let mut tampered_extra = live.clone();
        let mut extra_ch2 = Chart::default();
        extra_ch2.extra_refs = vec!["Data!$E$20".into()];
        tampered_extra.sheets[1].charts.push(extra_ch2);
        assert!(
            stack
                .undo_workbook(&mut tampered_extra, |_, _, _, _| true)
                .is_none(),
            "{op:?}: untracked foreign chart extra_refs must block structural undo"
        );

        // Undo must restore ALL title/axis/extra refs on BOTH target and foreign sheets
        // AND push (from, to) entries into ref_fixes!
        assert!(
            stack.undo_workbook(&mut live, |_, _, _, _| true).is_some(),
            "{op:?}: undo must succeed"
        );
        for si in [0usize, 1usize] {
            let ch = &live.sheets[si].charts[0];
            assert_eq!(ch.title_ref, "Data!$A$5", "{op:?} s{si} title_ref");
            assert_eq!(ch.x_axis.title_ref, "Data!$B$5", "{op:?} s{si} x_axis");
            assert_eq!(ch.y_axis.title_ref, "Data!$C$5", "{op:?} s{si} y_axis");
            assert_eq!(ch.y2_axis.title_ref, "Data!$D$5", "{op:?} s{si} y2_axis");
            assert_eq!(ch.extra_refs[0], "Data!$E$5:$E$8", "{op:?} s{si} extra[0]");
            assert!(
                ch.ref_fixes.iter().any(|(_, to)| to == "Data!$A$5"),
                "{op:?} s{si}: undo must record title_ref in ref_fixes: {:?}",
                ch.ref_fixes
            );
            assert!(
                ch.ref_fixes.iter().any(|(_, to)| to == "Data!$B$5")
                    && ch.ref_fixes.iter().any(|(_, to)| to == "Data!$C$5")
                    && ch.ref_fixes.iter().any(|(_, to)| to == "Data!$D$5")
                    && ch.ref_fixes.iter().any(|(_, to)| to == "Data!$E$5:$E$8"),
                "{op:?} s{si}: undo must record axis & extra refs in ref_fixes: {:?}",
                ch.ref_fixes
            );
        }

        // Redo must re-apply cleanly and also populate ref_fixes.
        live.sheets[0].charts[0].ref_fixes.clear();
        live.sheets[1].charts[0].ref_fixes.clear();
        assert!(
            stack.redo_workbook(&mut live, |_, _, _, _| true).is_some(),
            "{op:?}: redo must succeed"
        );
        for si in [0usize, 1usize] {
            let ch = &live.sheets[si].charts[0];
            assert_ne!(ch.title_ref, "Data!$A$5", "{op:?} s{si} redo title_ref");
            assert!(!ch.ref_fixes.is_empty(), "{op:?} s{si} redo ref_fixes");
        }
    }
}

#[test]
fn h1_delete_row_intervals_coalesces_chart_title_axis_and_extra_refs() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    let mut ch = Chart::default();
    // Series only mentions row 1 (above all deleted intervals); title/axis/extra refs span rows
    // between and below the disjoint deleted intervals [(1, 1), (4, 4), (7, 7)] (rows 2, 5, 8 in 1-based).
    ch.series.push(Series {
        name_ref: "Data!$A$1".into(),
        cat_ref: "Data!$A$1:$A$1".into(),
        val_ref: "Data!$B$1:$B$1".into(),
        ..Default::default()
    });
    ch.title_ref = "Data!$A$3".into(); // row index 2 -> shifts by -1 -> $A$2
    ch.x_axis.title_ref = "Data!$B$6".into(); // row index 5 -> shifts by -2 -> $B$4
    ch.y_axis.title_ref = "Data!$C$9".into(); // row index 8 -> shifts by -3 -> $C$6
    ch.y2_axis.title_ref = "Data!$D$4:$D$7".into(); // rows 3..=6, deletes row 4 -> $D$3:$D$5
    ch.extra_refs = vec![
        "Data!$E$3:$E$9".into(), // spans rows 2..=8, deletes rows 4 & 7 -> $E$2:$E$6
        "Data!$F$5".into(),      // row index 4 (deleted!) -> #REF!
    ];
    wb.sheets[0].charts.push(ch);

    let intervals = [(1u32, 1u32), (4, 4), (7, 7)];
    let mut actual = wb.clone();
    delete_row_intervals_wb(&mut actual, 0, &intervals);

    // Oracle: sequential bottom-up single-interval deletes.
    let mut oracle = wb;
    for &(lo, hi) in intervals.iter().rev() {
        apply_structural_wb(
            &mut oracle,
            0,
            &Structural::DeleteRows {
                at: lo,
                n: hi - lo + 1,
            },
        );
    }

    let got = &actual.sheets[0].charts[0];
    let want = &oracle.sheets[0].charts[0];
    assert_eq!(got.title_ref, want.title_ref);
    assert_eq!(got.x_axis.title_ref, want.x_axis.title_ref);
    assert_eq!(got.y_axis.title_ref, want.y_axis.title_ref);
    assert_eq!(got.y2_axis.title_ref, want.y2_axis.title_ref);
    assert_eq!(got.extra_refs, want.extra_refs);
    assert_eq!(got.title_ref, "Data!$A$2");
    assert_eq!(got.x_axis.title_ref, "Data!$B$4");
    assert_eq!(got.y_axis.title_ref, "Data!$C$6");
    assert_eq!(got.y2_axis.title_ref, "Data!$D$3:$D$5");
    assert_eq!(got.extra_refs[0], "Data!$E$2:$E$6");
    assert!(got.extra_refs[1].contains("#REF!"));
}

#[test]
fn h2_post_save_chart_part_assignment_survives_local_and_collab_structural_undo() {
    let mut base = Workbook::new_blank();
    base.sheets[0].name = "Sheet1".into();
    for r in 0..8u32 {
        base.sheets[0].set(r, 0, num_cell((r + 1) as f64));
        base.sheets[0].set(r, 1, num_cell((r + 1) as f64 * 10.0));
    }
    // Unsaved chart (part == "", drawing == "").
    let mut ch = Chart::default();
    ch.anchor = (1, 4, 8, 9);
    ch.title_ref = "Sheet1!$A$4".into();
    ch.series.push(Series {
        cat_ref: "Sheet1!$A$2:$A$6".into(),
        val_ref: "Sheet1!$B$2:$B$6".into(),
        ..Default::default()
    });
    base.sheets[0].charts.push(ch);

    // 1. Local StructureSnapshot undo across save ("" -> "xl/charts/chart1.xml").
    {
        let mut wb = base.clone();
        let op = Structural::DeleteRows { at: 3, n: 1 };
        let before = snapshot_structure(&wb, 0, &op);
        apply_structural_wb(&mut wb, 0, &op);
        let after = before.capture_after(&wb);
        let mut stack = UndoStack::new();
        stack.push_structure("del", before, after, (0, 0, 0));

        // Simulate save assigning part & drawing on the live chart.
        wb.sheets[0].charts[0].part = "xl/charts/chart1.xml".into();
        wb.sheets[0].charts[0].drawing = "xl/drawings/drawing1.xml".into();
        wb.sheets[0].charts[0].ref_fixes.clear();

        assert!(
            stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some(),
            "local structural undo must tolerate post-save chart part assignment"
        );
        assert_eq!(wb.sheets[0].charts[0].part, "xl/charts/chart1.xml");
        assert_eq!(wb.sheets[0].charts[0].title_ref, "Sheet1!$A$4");
        assert_eq!(wb.sheets[0].charts[0].series[0].val_ref, "Sheet1!$B$2:$B$6");
        assert!(!wb.sheets[0].charts[0].ref_fixes.is_empty());

        // Exact non-empty part mismatch must still reject!
        let mut mismatched = base.clone();
        mismatched.sheets[0].charts[0].part = "xl/charts/chart1.xml".into();
        let b2 = snapshot_structure(&mismatched, 0, &op);
        apply_structural_wb(&mut mismatched, 0, &op);
        let a2 = b2.capture_after(&mismatched);
        let mut s2 = UndoStack::new();
        s2.push_structure("del2", b2, a2, (0, 0, 0));
        mismatched.sheets[0].charts[0].part = "xl/charts/chart2.xml".into();
        assert!(
            s2.undo_workbook(&mut mismatched, |_, _, _, _| true).is_none(),
            "exact non-empty part mismatch must still reject local structural undo"
        );
    }

    // 2. CellShiftPatch undo across save.
    {
        let mut wb = base.clone();
        let shift = CellShift::new((3, 0, 3, 1), sheetcore::cells::Shift::Vertical, false);
        let patch = CellShiftPatch::prepare(&wb, 0, shift).expect("prepare cell shift");
        assert!(patch.apply(&mut wb, true));

        // Simulate post-save part assignment.
        wb.sheets[0].charts[0].part = "xl/charts/chart1.xml".into();
        wb.sheets[0].charts[0].drawing = "xl/drawings/drawing1.xml".into();
        wb.sheets[0].charts[0].ref_fixes.clear();

        assert!(
            patch.matches(&wb, false),
            "CellShiftPatch undo must tolerate post-save chart part assignment"
        );
        assert!(patch.apply(&mut wb, false));
        assert_eq!(wb.sheets[0].charts[0].part, "xl/charts/chart1.xml");
        assert_eq!(wb.sheets[0].charts[0].title_ref, "Sheet1!$A$4");
        assert_eq!(wb.sheets[0].charts[0].series[0].val_ref, "Sheet1!$B$2:$B$6");

        // Exact non-empty part mismatch must still reject!
        let mut wb2 = base.clone();
        wb2.sheets[0].charts[0].part = "xl/charts/chart1.xml".into();
        let p2 = CellShiftPatch::prepare(&wb2, 0, shift).expect("prepare cell shift 2");
        assert!(p2.apply(&mut wb2, true));
        wb2.sheets[0].charts[0].part = "xl/charts/chart2.xml".into();
        assert!(
            !p2.matches(&wb2, false),
            "CellShiftPatch must reject exact non-empty part mismatch"
        );
    }

    // 3. AxisStructuralPatch undo across save.
    {
        let mut wb = base.clone();
        let op = Structural::DeleteRows { at: 3, n: 1 };
        let patch = AxisStructuralPatch::prepare(&wb, 0, op).expect("prepare axis structural");
        assert!(patch.apply(&mut wb, true));

        // Simulate post-save part assignment + recalc cache refresh.
        wb.sheets[0].charts[0].part = "xl/charts/chart1.xml".into();
        wb.sheets[0].charts[0].drawing = "xl/drawings/drawing1.xml".into();
        wb.sheets[0].charts[0].title = "Refreshed Title".into();
        wb.sheets[0].charts[0].series[0].vals = vec![99.0];
        wb.sheets[0].charts[0].ref_fixes.clear();

        assert!(
            patch.matches(&wb, false),
            "AxisStructuralPatch undo must tolerate post-save chart part assignment & cache refresh"
        );
        assert!(patch.apply(&mut wb, false));
        assert_eq!(wb.sheets[0].charts[0].part, "xl/charts/chart1.xml");
        assert_eq!(wb.sheets[0].charts[0].title_ref, "Sheet1!$A$4");
        assert_eq!(wb.sheets[0].charts[0].series[0].val_ref, "Sheet1!$B$2:$B$6");
        assert_eq!(wb.sheets[0].charts[0].anchor, (1, 4, 8, 9));
    }
}

#[test]
fn h2_post_op_meta_digests_blocks_concurrent_canvas_edits_and_survives_save() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    for r in 0..8u32 {
        wb.sheets[0].set(r, 0, num_cell((r + 1) as f64));
        wb.sheets[0].set(r, 1, num_cell((r + 1) as f64 * 10.0));
    }
    // Chart whose title_ref hits row 3 (index 2) so deleting row 2 puts it into undo.charts.
    let mut ch = Chart::default();
    ch.anchor = (1, 5, 5, 9);
    ch.title_ref = "Data!$A$3".into();
    ch.series.push(Series {
        cat_ref: "Data!$A$2:$A$5".into(),
        val_ref: "Data!$B$2:$B$5".into(),
        ..Default::default()
    });
    wb.sheets[0].charts.push(ch);

    // TextBox & Picture whose bottom edge is on deleted row 2 (collapsed -> enters undo.textboxes/pictures).
    wb.sheets[0].textboxes.push(TextBox {
        id: 2,
        name: "Box1".into(),
        from: (2, 0, 2, 100_000),
        to: (4, 0, 3, 20_000),
        text: "Note".into(),
        ..Default::default()
    });
    wb.sheets[0].pictures.push(Picture {
        rect: (2, 6, 3, 8),
        off: [0, 100_000, 0, 20_000],
        part: "xl/media/sc1.png".into(),
        data: Some(Arc::new(sample_png_bytes())),
        ext: "png".into(),
        name: "Pic1".into(),
        rot_deg: 0.0,
        crop: [0.0; 4],
        ..Default::default()
    });

    // 1. AxisStructuralPatch: DeleteRows { at: 2, n: 2 } touches chart, textbox, picture!
    let patch = AxisStructuralPatch::prepare(&wb, 0, Structural::DeleteRows { at: 2, n: 2 })
        .expect("prepare axis delete");
    assert!(!patch.undo.charts.is_empty());
    assert!(!patch.undo.textboxes.is_empty());
    assert!(!patch.undo.pictures.is_empty());
    assert!(patch.undo.post_op_meta_digests.is_some());

    let mut after = wb.clone();
    assert!(patch.apply(&mut after, true));
    assert!(patch.matches(&after, false));

    // Save bookkeeping (chart part/drawing, picture part reassignment) must NOT block undo!
    let mut saved = after.clone();
    saved.sheets[0].charts[0].part = "xl/charts/chart9.xml".into();
    saved.sheets[0].charts[0].drawing = "xl/drawings/drawing9.xml".into();
    saved.sheets[0].pictures[0].part = "xl/media/image9.png".into();
    saved.sheets[0].pictures[0].data = None;
    assert!(
        patch.matches(&saved, false),
        "save bookkeeping on chart/picture must not trigger false PostOpMetaDigests mismatch"
    );

    // Concurrent peer edits to charts, textboxes, or pictures MUST block undo!
    let mut peer_chart = after.clone();
    peer_chart.sheets[0].charts[0].anchor = (0, 5, 4, 9);
    assert!(
        !patch.matches(&peer_chart, false),
        "concurrent peer chart move must block structural undo"
    );

    let mut peer_tb = after.clone();
    peer_tb.sheets[0].textboxes[0].text = "Peer edited".into();
    assert!(
        !patch.matches(&peer_tb, false),
        "concurrent peer textbox edit must block structural undo"
    );

    let mut peer_pic = after.clone();
    peer_pic.sheets[0].pictures[0].rect = (0, 6, 1, 8);
    assert!(
        !patch.matches(&peer_pic, false),
        "concurrent peer picture move must block structural undo"
    );

    // 2. DeleteBandRowsPatch with chart refs: peer chart edit blocks undo, save survives!
    let bands = BandRowIntervals::from_rects(&[(2, 0, 2, 1)]);
    let band_patch = DeleteBandRowsPatch::prepare(&wb, 0, bands, "del band").unwrap();
    assert!(!band_patch.undo.as_ref().unwrap().charts.is_empty());
    let mut after_band = wb.clone();
    assert!(band_patch.apply(&mut after_band, true));

    let mut band_saved = after_band.clone();
    band_saved.sheets[0].charts[0].part = "xl/charts/chart3.xml".into();
    assert!(band_patch.matches(&band_saved, false));

    let mut band_peer_chart = after_band.clone();
    band_peer_chart.sheets[0].charts[0].title_ref = "Data!$A$1".into();
    assert!(
        !band_patch.matches(&band_peer_chart, false),
        "DeleteBandRowsPatch undo must block on concurrent peer chart edit"
    );

    // 3. SubtotalPatch with chart refs: concurrent peer chart edit blocks undo.
    let mut sub_wb = Workbook::new_blank();
    sub_wb.sheets[0].name = "Sales".into();
    sub_wb.sheets[0].set(0, 0, text_cell("Grp"));
    sub_wb.sheets[0].set(0, 1, text_cell("Amt"));
    sub_wb.sheets[0].set(1, 0, text_cell("A"));
    sub_wb.sheets[0].set(1, 1, num_cell(10.0));
    sub_wb.sheets[0].set(2, 0, text_cell("B"));
    sub_wb.sheets[0].set(2, 1, num_cell(20.0));
    let mut sub_ch = Chart::default();
    sub_ch.anchor = (1, 4, 2, 7);
    sub_ch.series.push(Series {
        cat_ref: "Sales!$A$2:$A$3".into(),
        val_ref: "Sales!$B$2:$B$3".into(),
        ..Default::default()
    });
    sub_wb.sheets[0].charts.push(sub_ch);
    let intent = SubtotalIntent::Apply {
        sheet: 0,
        region: (0, 0, 2, 1),
        key_col: 0,
        value_cols: vec![1],
        func: SubFn::Sum,
        opts: SubtotalOpts {
            replace_existing: false,
            page_break_between_groups: false,
            summary_below: true,
        },
    };
    let sub_patch = SubtotalPatch::prepare(&sub_wb, &intent).expect("prepare subtotal");
    let mut after_sub = sub_wb.clone();
    assert!(sub_patch.apply(&mut after_sub, true));
    assert!(sub_patch.matches(&after_sub, false));
    if !sub_patch.undo.charts.is_empty() {
        let mut sub_peer_chart = after_sub.clone();
        sub_peer_chart.sheets[0].charts[0].anchor = (0, 4, 4, 7);
        assert!(
            !sub_patch.matches(&sub_peer_chart, false),
            "SubtotalPatch undo must block on concurrent peer chart edit"
        );
    }
}

#[test]
fn h3_overlay_apply_synthesizes_ref_fixes_for_persisted_chartex_and_unknown() {
    let mut host = Workbook::new_blank();
    host.sheets[0].name = "Data".into();
    let mut chartex = Chart::default();
    chartex.kind = ChartKind::Waterfall;
    chartex.is_chartex = true;
    chartex.part = "xl/charts/chartEx1.xml".into();
    chartex.drawing = "xl/drawings/drawing1.xml".into();
    chartex.title_ref = "Data!$A$1".into();
    chartex.x_axis.title_ref = "Data!$B$1".into();
    chartex.y_axis.title_ref = "Data!$C$1".into();
    chartex.y2_axis.title_ref = "Data!$D$1".into();
    chartex.extra_refs = vec!["Data!$E$2:$E$5".into()];
    chartex.series.push(Series {
        name_ref: "Data!$B$2".into(),
        cat_ref: "Data!$A$3:$A$6".into(),
        val_ref: "Data!$B$3:$B$6".into(),
        size_ref: "Data!$C$3:$C$6".into(),
        ..Default::default()
    });
    host.sheets[0].charts.push(chartex);

    let mut guest = host.clone();
    // Seed a prior unsaved ref_fix on guest to verify it is preserved alongside newly synthesized ones.
    guest.sheets[0].charts[0]
        .ref_fixes
        .push(("Data!$Z$1".into(), "Data!$A$1".into()));

    // Host updates title_ref, axis title_refs, series refs, and extra_refs on the persisted ChartEx.
    {
        let ch = &mut host.sheets[0].charts[0];
        ch.title_ref = "Data!$A$2".into();
        ch.x_axis.title_ref = "Data!$B$2".into();
        ch.y_axis.title_ref = "Data!$C$2".into();
        ch.y2_axis.title_ref = "Data!$D$2".into();
        ch.extra_refs = vec!["Data!$E$3:$E$6".into()];
        ch.series[0].name_ref = "Data!$B$3".into();
        ch.series[0].cat_ref = "Data!$A$4:$A$7".into();
        ch.series[0].val_ref = "Data!$B$4:$B$7".into();
        ch.series[0].size_ref = "Data!$C$4:$C$7".into();
    }

    let overlay = CellShiftOverlay::capture(&host);
    assert!(overlay.apply_to(&mut guest));

    let gch = &guest.sheets[0].charts[0];
    assert!(guest.sheets[0].charts_dirty);
    assert_eq!(gch.title_ref, "Data!$A$2");
    assert_eq!(gch.x_axis.title_ref, "Data!$B$2");
    assert_eq!(gch.y_axis.title_ref, "Data!$C$2");
    assert_eq!(gch.y2_axis.title_ref, "Data!$D$2");
    assert_eq!(gch.extra_refs, vec!["Data!$E$3:$E$6".to_string()]);
    for expected_pair in [
        ("Data!$Z$1", "Data!$A$1"),
        ("Data!$A$1", "Data!$A$2"),
        ("Data!$B$1", "Data!$B$2"),
        ("Data!$C$1", "Data!$C$2"),
        ("Data!$D$1", "Data!$D$2"),
        ("Data!$B$2", "Data!$B$3"),
        ("Data!$A$3:$A$6", "Data!$A$4:$A$7"),
        ("Data!$B$3:$B$6", "Data!$B$4:$B$7"),
        ("Data!$C$3:$C$6", "Data!$C$4:$C$7"),
        ("Data!$E$2:$E$5", "Data!$E$3:$E$6"),
    ] {
        assert!(
            gch.ref_fixes
                .iter()
                .any(|(from, to)| from == expected_pair.0 && to == expected_pair.1),
            "missing ref_fix {expected_pair:?} in {:?}",
            gch.ref_fixes
        );
    }

    // Also test a title_ref-only update on a persisted Unknown chart!
    let mut host_u = Workbook::new_blank();
    host_u.sheets[0].charts.push(Chart {
        kind: ChartKind::Unknown,
        part: "xl/charts/chart1.xml".into(),
        drawing: "xl/drawings/drawing1.xml".into(),
        title_ref: "Sheet1!$A$1".into(),
        extra_refs: vec!["Sheet1!$B$1".into()],
        ..Default::default()
    });
    let mut guest_u = host_u.clone();
    host_u.sheets[0].charts[0].title_ref = "Sheet1!$A$9".into();
    host_u.sheets[0].charts[0].extra_refs = vec!["Sheet1!$B$9".into()];
    let ov_u = CellShiftOverlay::capture(&host_u);
    assert!(ov_u.apply_to(&mut guest_u));
    assert_eq!(guest_u.sheets[0].charts[0].title_ref, "Sheet1!$A$9");
    assert_eq!(guest_u.sheets[0].charts[0].extra_refs, vec!["Sheet1!$B$9".to_string()]);
    assert!(
        guest_u.sheets[0].charts[0]
            .ref_fixes
            .contains(&("Sheet1!$A$1".into(), "Sheet1!$A$9".into()))
    );
    assert!(
        guest_u.sheets[0].charts[0]
            .ref_fixes
            .contains(&("Sheet1!$B$1".into(), "Sheet1!$B$9".into()))
    );
}

#[test]
fn m11_overlay_apply_unretires_reintroduced_cell_images_inline_and_deferred() {
    let png = Arc::new(sample_png_bytes());
    let img = CellImage {
        data: png.clone(),
        ext: "png".into(),
        alt: "Logo".into(),
        width: 1,
        height: 1,
    };

    let mut host = Workbook::new_blank();
    host.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Empty,
            formula: Some(Arc::from("=_xlfn.DISPIMG(\"ID_REINTRO\",1)")),
        },
    );
    host.cell_images.insert("ID_REINTRO".into(), img.clone());
    host.cell_image_catalog.insert("ID_REINTRO".into());

    // 1. Inline overlay (CellShiftOverlay::capture)
    let inline_ov = CellShiftOverlay::capture(&host);
    let mut guest_inline = Workbook::new_blank();
    guest_inline.retired_cell_images.insert("ID_REINTRO".into());
    assert!(inline_ov.apply_to(&mut guest_inline));
    assert!(
        !guest_inline.retired_cell_images.contains("ID_REINTRO"),
        "inline overlay must remove re-introduced image ID from retired_cell_images"
    );
    assert!(guest_inline.cell_image_catalog.contains("ID_REINTRO"));
    assert!(guest_inline.cell_images.contains_key("ID_REINTRO"));

    // Saving & reloading must NOT prune the re-introduced image!
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m11_reintro.xlsx");
    sheetcore::xlsx::save_atomic(&path, &guest_inline).unwrap();
    sheetcore::xlsx::verify_saved_package(&path).unwrap();
    let reloaded = sheetcore::xlsx::load(&path).unwrap();
    assert!(reloaded.cell_images.contains_key("ID_REINTRO"));

    // 2. Gen 9 deferred media-channel overlay (cell_image_metas)
    let deferred_ov = CellShiftOverlay::capture_for_media_channel(&host);
    let mut guest_deferred = Workbook::new_blank();
    guest_deferred.cell_images.insert("ID_REINTRO".into(), img);
    guest_deferred.cell_image_catalog.insert("ID_REINTRO".into());
    guest_deferred.retired_cell_images.insert("ID_REINTRO".into());
    assert!(deferred_ov.apply_to(&mut guest_deferred));
    assert!(
        !guest_deferred.retired_cell_images.contains("ID_REINTRO"),
        "deferred media overlay must remove live image ID from retired_cell_images"
    );
    assert!(guest_deferred.cell_image_catalog.contains("ID_REINTRO"));
}

#[test]
fn c5_duplicate_sheet_clears_chartex_and_drops_unknown_charts_safely() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Orig".into();
    wb.sheets[0].set(0, 0, text_cell("Cat"));
    wb.sheets[0].set(0, 1, text_cell("Val"));
    wb.sheets[0].set(1, 0, text_cell("A"));
    wb.sheets[0].set(1, 1, num_cell(10.0));
    wb.sheets[0].set(2, 0, text_cell("B"));
    wb.sheets[0].set(2, 1, num_cell(20.0));

    // 1. Modeled ChartEx (Waterfall)
    wb.sheets[0].charts.push(Chart {
        kind: ChartKind::Waterfall,
        is_chartex: true,
        part: "xl/charts/chartEx1.xml".into(),
        drawing: "xl/drawings/drawing1.xml".into(),
        anchor: (1, 3, 10, 8),
        series: vec![Series {
            name: "Profit".into(),
            cat_ref: "Orig!$A$2:$A$3".into(),
            val_ref: "Orig!$B$2:$B$3".into(),
            cats: vec!["A".into(), "B".into()],
            vals: vec![10.0, 20.0],
            ..Default::default()
        }],
        ..Default::default()
    });
    // 2. Uncloneable Unknown chart
    wb.sheets[0].charts.push(Chart {
        kind: ChartKind::Unknown,
        is_chartex: false,
        part: "xl/charts/chart1.xml".into(),
        drawing: "xl/drawings/drawing1.xml".into(),
        anchor: (12, 3, 20, 8),
        ..Default::default()
    });
    // 3. Regular Column chart
    wb.sheets[0].charts.push(Chart {
        kind: ChartKind::Column,
        part: "xl/charts/chart2.xml".into(),
        drawing: "xl/drawings/drawing1.xml".into(),
        anchor: (22, 3, 30, 8),
        series: vec![Series {
            name: "Sales".into(),
            cat_ref: "Orig!$A$2:$A$3".into(),
            val_ref: "Orig!$B$2:$B$3".into(),
            cats: vec!["A".into(), "B".into()],
            vals: vec![10.0, 20.0],
            ..Default::default()
        }],
        ..Default::default()
    });
    wb.sheets[0]
        .deleted_charts
        .push(("xl/drawings/drawing1.xml".into(), "xl/charts/old.xml".into()));

    assert!(duplicate_sheet_in_workbook(&mut wb, 0, 1, "Copy"));
    let copy = &wb.sheets[1];
    assert!(copy.deleted_charts.is_empty(), "cloned sheet must not inherit deleted_charts");
    assert_eq!(
        copy.charts.len(),
        2,
        "Unknown chart must be dropped from duplicated sheet while modeled charts survive"
    );
    assert_eq!(copy.charts[0].kind, ChartKind::Waterfall);
    assert!(!copy.charts[0].is_chartex, "cloned ChartEx must clear is_chartex for classic fallback save");
    assert!(copy.charts[0].part.is_empty());
    assert!(copy.charts[0].drawing.is_empty());
    assert_eq!(copy.charts[0].series[0].val_ref, "Copy!$B$2:$B$3");
    assert_eq!(copy.charts[1].kind, ChartKind::Column);
    assert_eq!(copy.charts[1].series[0].val_ref, "Copy!$B$2:$B$3");

    // Remove the synthetic part-backed charts on Orig so save_atomic tests saving the duplicated sheet end-to-end.
    wb.sheets[0].charts.clear();
    wb.sheets[0].deleted_charts.clear();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c5_dup.xlsx");
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    sheetcore::xlsx::verify_saved_package(&path).unwrap();
    let reloaded = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reloaded.sheets[1].charts.len(), 2);
    assert_eq!(reloaded.sheets[1].charts[0].kind, ChartKind::Waterfall);
    assert!(!reloaded.sheets[1].charts[0].is_chartex);
    assert_eq!(reloaded.sheets[1].charts[1].kind, ChartKind::Column);
}

#[test]
fn h16_delete_sheet_hydrates_lazy_pictures_for_slim_save_undo_save_roundtrip() {
    let png = sample_png_bytes();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("h16_del_pic.xlsx");

    let mut init = Workbook::new_blank();
    init.sheets[0].name = "Keep".into();
    let mut pic_sheet = Sheet::new("WithPic");
    let part = sheetcore::pic_write::memory_part(&png, "png");
    pic_sheet.pictures.push(Picture {
        rect: (1, 1, 4, 3),
        off: [0; 4],
        part: part.clone(),
        data: Some(Arc::new(png.clone())),
        ext: "png".into(),
        name: "LazyPic".into(),
        rot_deg: 0.0,
        crop: [0.0; 4],
        ..Default::default()
    });
    pic_sheet.pictures_dirty = true;
    init.sheets.push(pic_sheet);
    sheetcore::xlsx::save_atomic(&path, &init).unwrap();

    // Reload so the picture on sheet 1 is lazy (data == None, backed only by zip part).
    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(wb.sheets.len(), 2);
    assert_eq!(wb.sheets[1].pictures.len(), 1);
    assert!(
        wb.sheets[1].pictures[0].data.is_none(),
        "reloaded disk picture must start lazy (data == None)"
    );
    let saved_part = wb.sheets[1].pictures[0].part.clone();

    // Delete sheet 1 via WorkbookTx + UndoStack (which invokes sheet_ops::delete_with_history).
    let mut stack = UndoStack::new();
    let commit = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_sheet_tab(SheetTabIntent::Delete { index: 1 }),
        (1, 0, 0),
    )
    .expect("delete sheet with lazy picture");
    stack.push_tx(commit);
    assert_eq!(wb.sheets.len(), 1);

    // Save a clean 1-sheet package without the deleted sheet's orphaned drawing/media parts,
    // adopt it onto `wb`, and delete the original file so nothing on disk holds `saved_part`.
    let path2 = dir.path().join("h16_after_delete.xlsx");
    let mut clean_one_sheet = Workbook::new_blank();
    clean_one_sheet.sheets[0].name = "Keep".into();
    let receipt = sheetcore::xlsx::save_atomic_with_receipt(&path2, &clean_one_sheet).unwrap();
    receipt.adopt_document(&mut wb, &path2, true);
    std::fs::remove_file(&path).unwrap();
    assert!(
        sheetcore::fixups::read_part(&path2, &saved_part).is_none(),
        "orphan picture part must be absent from disk after slim & save"
    );

    // Undo sheet deletion and save again -> picture MUST survive with exact PNG bytes!
    assert!(
        stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some(),
        "undo sheet delete must succeed"
    );
    assert_eq!(wb.sheets.len(), 2);
    assert_eq!(wb.sheets[1].pictures.len(), 1);
    assert!(
        wb.sheets[1].pictures[0].data.is_some(),
        "hydrated picture bytes must be present after undo"
    );

    let receipt2 = sheetcore::xlsx::save_atomic_with_receipt(&path2, &wb).unwrap();
    receipt2.adopt_document(&mut wb, &path2, true);
    sheetcore::xlsx::verify_saved_package(&path2).unwrap();

    let reloaded = sheetcore::xlsx::load(&path2).unwrap();
    assert_eq!(reloaded.sheets.len(), 2);
    assert_eq!(reloaded.sheets[1].pictures.len(), 1);
    assert_eq!(
        reloaded.read_picture_bytes(&reloaded.sheets[1].pictures[0]),
        Some(png)
    );
}

#[test]
fn m3_collapsed_two_cell_anchors_clamp_offsets_and_respect_edit_as() {
    let make_wb = || {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        // Picture spanning rows 2..5, cols 1..4 with dy1 > dy2 and dx1 > dx2.
        sh.pictures.push(Picture {
            rect: (2, 1, 5, 4),
            off: [300_000, 500_000, 100_000, 120_000],
            part: "xl/media/image1.png".into(),
            data: Some(Arc::new(sample_png_bytes())),
            ext: "png".into(),
            name: "Pic".into(),
            rot_deg: 0.0,
            crop: [0.0; 4],
            ..Default::default()
        });
        // TextBox spanning rows 2..5, cols 1..4 with dy1 > dy2 and dx1 > dx2.
        sh.textboxes.push(TextBox {
            id: 2,
            name: "Box".into(),
            from: (1, 300_000, 2, 500_000),
            to: (4, 100_000, 5, 120_000),
            text: "hi".into(),
            edit_as: AnchorEditAs::TwoCell,
            ..Default::default()
        });
        // ForeignAnchor TwoCell, OneCell, Absolute.
        sh.foreign_anchors.push(ForeignAnchor {
            edit_as: AnchorEditAs::TwoCell,
            is_one_cell: false,
            from: (1, 300_000, 2, 500_000),
            to: Some((4, 100_000, 5, 120_000)),
        });
        sh.foreign_anchors.push(ForeignAnchor {
            edit_as: AnchorEditAs::OneCell,
            is_one_cell: false,
            from: (1, 300_000, 2, 500_000),
            to: Some((4, 100_000, 5, 120_000)),
        });
        sh.foreign_anchors.push(ForeignAnchor {
            edit_as: AnchorEditAs::Absolute,
            is_one_cell: false,
            from: (1, 300_000, 2, 500_000),
            to: Some((4, 100_000, 5, 120_000)),
        });
        sh.display_shapes.push(DisplayShape {
            name: "Conn".into(),
            kind: ShapeKind::Line,
            edit_as: AnchorEditAs::TwoCell,
            from: (1, 300_000, 2, 500_000),
            to: (4, 100_000, 5, 120_000),
            sub_rect: None,
            is_connector: true,
            flip_h: false,
            flip_v: false,
            head_arrow: false,
            tail_arrow: false,
            text: String::new(),
            size: 11.0,
            bold: false,
            italic: false,
            color: [0, 0, 0],
            fill: None,
            line: None,
            line_width_px: 1.0,
            align: 0,
        });
        // FreeSize chart with single-row anchor (2, 1, 2, 4) to ensure unrelated shifts don't bloat r2!
        sh.charts.push(Chart {
            anchor: (2, 1, 2, 4),
            placement: ChartPlacement::default_free(),
            ..Default::default()
        });
        wb
    };

    // 1. DeleteRows collapsing rows 2..=5 -> nr1 == nr2 == 2, dy2 clamped to dy1 (500_000).
    let mut wb_r = make_wb();
    apply_structural_wb(&mut wb_r, 0, &Structural::DeleteRows { at: 2, n: 4 });
    assert_eq!(wb_r.sheets[0].pictures[0].rect, (2, 1, 2, 4));
    assert_eq!(wb_r.sheets[0].pictures[0].off[3], 500_000);
    assert_eq!(wb_r.sheets[0].textboxes[0].from.2, 2);
    assert_eq!(wb_r.sheets[0].textboxes[0].to.2, 2);
    assert_eq!(wb_r.sheets[0].textboxes[0].to.3, 500_000);
    // ForeignAnchor TwoCell collapsed + clamped.
    assert_eq!(wb_r.sheets[0].foreign_anchors[0].from.2, 2);
    assert_eq!(wb_r.sheets[0].foreign_anchors[0].to.unwrap().2, 2);
    assert_eq!(wb_r.sheets[0].foreign_anchors[0].to.unwrap().3, 500_000);
    // ForeignAnchor OneCell keeps row span 3 without collapsing!
    assert_eq!(wb_r.sheets[0].foreign_anchors[1].from.2, 2);
    assert_eq!(wb_r.sheets[0].foreign_anchors[1].to.unwrap().2, 5);
    assert_eq!(wb_r.sheets[0].foreign_anchors[1].to.unwrap().3, 120_000);
    // ForeignAnchor Absolute stays completely unchanged!
    assert_eq!(wb_r.sheets[0].foreign_anchors[2].from, (1, 300_000, 2, 500_000));
    assert_eq!(wb_r.sheets[0].foreign_anchors[2].to, Some((4, 100_000, 5, 120_000)));
    // DisplayShape TwoCell collapsed + clamped.
    assert_eq!(wb_r.sheets[0].display_shapes[0].to.2, 2);
    assert_eq!(wb_r.sheets[0].display_shapes[0].to.3, 500_000);

    // 2. DeleteCols collapsing cols 1..=4 -> nc1 == nc2 == 1, dx2 clamped to dx1 (300_000).
    let mut wb_c = make_wb();
    apply_structural_wb(&mut wb_c, 0, &Structural::DeleteCols { at: 1, n: 4 });
    assert_eq!(wb_c.sheets[0].pictures[0].rect, (2, 1, 5, 1));
    assert_eq!(wb_c.sheets[0].pictures[0].off[2], 300_000);
    assert_eq!(wb_c.sheets[0].textboxes[0].from.0, 1);
    assert_eq!(wb_c.sheets[0].textboxes[0].to.0, 1);
    assert_eq!(wb_c.sheets[0].textboxes[0].to.1, 300_000);
    assert_eq!(wb_c.sheets[0].foreign_anchors[0].to.unwrap().0, 1);
    assert_eq!(wb_c.sheets[0].foreign_anchors[0].to.unwrap().1, 300_000);
    assert_eq!(wb_c.sheets[0].foreign_anchors[1].to.unwrap().0, 4);
    assert_eq!(wb_c.sheets[0].foreign_anchors[2].from.0, 1);
    assert_eq!(wb_c.sheets[0].display_shapes[0].to.1, 300_000);

    // 3. Multi-interval delete_row_intervals_wb collapsing rows 2..=5 -> dy2 clamped to dy1.
    let mut wb_mi = make_wb();
    delete_row_intervals_wb(&mut wb_mi, 0, &[(2, 3), (4, 5)]);
    assert_eq!(wb_mi.sheets[0].pictures[0].rect, (2, 1, 2, 4));
    assert_eq!(wb_mi.sheets[0].pictures[0].off[3], 500_000);
    assert_eq!(wb_mi.sheets[0].textboxes[0].to.2, 2);
    assert_eq!(wb_mi.sheets[0].textboxes[0].to.3, 500_000);
    assert_eq!(wb_mi.sheets[0].foreign_anchors[0].to.unwrap().3, 500_000);
    assert_eq!(wb_mi.sheets[0].foreign_anchors[1].to.unwrap().2, 5);
    assert_eq!(wb_mi.sheets[0].foreign_anchors[2].to.unwrap().2, 5);
    assert_eq!(wb_mi.sheets[0].display_shapes[0].to.3, 500_000);

    // 4. Unrelated InsertRows below a single-row FreeSize chart must NOT inflate anchor r2!
    let mut wb_free = make_wb();
    apply_structural_wb(&mut wb_free, 0, &Structural::InsertRows { at: 10, n: 2 });
    assert_eq!(wb_free.sheets[0].charts[0].anchor, (2, 1, 2, 4));
    assert!(!wb_free.sheets[0].charts_dirty);

    // 5. AxisPermute moving rows strictly below FreeSize chart must NOT inflate anchor r2!
    let mut wb_perm = make_wb();
    move_rows_wb(&mut wb_perm, 0, 10, 2, 15);
    assert_eq!(wb_perm.sheets[0].charts[0].anchor, (2, 1, 2, 4));
}

#[test]
fn m4_pivot_source_duplicate_rename_delete_quoting_and_calc_pending_sheets() {
    // 1. Duplicate sheet: verify pivot_source prefix matching, external book skip, and complete quoting.
    {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Orig".into();
        wb.sheets.push(Sheet::new("Other"));
        wb.pivots.push(make_pivot_model(&wb, "Pivot1", 0));
        wb.pivots.push(make_pivot_model(&wb, "Pivot1", 1));
        wb.links.push(sheetcore::xlinks::ExternalBook { index: 1, target: "External.xlsx".into(), ..Default::default() });

        // Chart 0: local sheet matches Orig -> MUST rebind & quote properly.
        wb.sheets[0].charts.push(Chart {
            pivot_source: "[0]Orig!Pivot1".into(),
            ..Default::default()
        });
        // Chart 1: points to Other!Pivot1 -> MUST NOT rebind to duplicated sheet!
        wb.sheets[0].charts.push(Chart {
            pivot_source: "Other!Pivot1".into(),
            ..Default::default()
        });
        // Chart 2: external workbook [External.xlsx]Orig!Pivot1 -> MUST NOT rebind!
        wb.sheets[0].charts.push(Chart {
            pivot_source: "[External.xlsx]Orig!Pivot1".into(),
            ..Default::default()
        });
        // Chart 3: external workbook index [1]Orig!Pivot1 -> MUST NOT rebind!
        wb.sheets[0].charts.push(Chart {
            pivot_source: "[1]Orig!Pivot1".into(),
            ..Default::default()
        });

        for target_name in ["Q2-Sales", "A1", "2026Data", "A&B", "Q1", "Sales(1)"] {
            let mut copy_wb = wb.clone();
            assert!(duplicate_sheet_in_workbook(&mut copy_wb, 0, 2, target_name));
            let dup = &copy_wb.sheets[2];
            let new_pivot = copy_wb.pivots.last().unwrap().name.as_str();
            assert_eq!(
                dup.charts[0].pivot_source,
                format!("'{target_name}'!{new_pivot}"),
                "sheet name '{target_name}' must be quoted in pivot_source"
            );
            assert_eq!(
                dup.charts[1].pivot_source, "Other!Pivot1",
                "pivot_source pointing to another sheet must not be rebound"
            );
            assert_eq!(
                dup.charts[2].pivot_source, "[External.xlsx]Orig!Pivot1",
                "external [External.xlsx] pivot_source must not be rebound"
            );
            assert_eq!(
                dup.charts[3].pivot_source, "[1]Orig!Pivot1",
                "external [1] pivot_source must not be rebound"
            );
        }
    }

    // 2. Rename & Delete sheet: external [book] skip, complete quoting, sheetless unlink + Undo!
    {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "PivotSheet".into();
        wb.sheets.push(Sheet::new("Dash"));
        wb.links.push(sheetcore::xlinks::ExternalBook { index: 1, target: "OtherBook.xlsx".into(), ..Default::default() });
        wb.pivots.push(make_pivot_model(&wb, "PivotDel", 0));
        wb.pivots.push(make_pivot_model(&wb, "PivotKeep", 1));

        // Local qualified pivot_source
        wb.sheets[1].charts.push(Chart {
            pivot_source: "[0]PivotSheet!PivotDel".into(),
            ..Default::default()
        });
        // External workbook pivot_sources (must NOT be touched by local rename OR delete!)
        wb.sheets[1].charts.push(Chart {
            pivot_source: "[OtherBook.xlsx]PivotSheet!PivotDel".into(),
            ..Default::default()
        });
        wb.sheets[1].charts.push(Chart {
            pivot_source: "'[OtherBook.xlsx]PivotSheet'!PivotDel".into(),
            ..Default::default()
        });
        wb.sheets[1].charts.push(Chart {
            pivot_source: "[1]PivotSheet!PivotDel".into(),
            ..Default::default()
        });
        // Sheetless local pivot_sources referencing the deleted sheet's pivot
        wb.sheets[1].charts.push(Chart {
            pivot_source: "[]!PivotDel".into(),
            ..Default::default()
        });
        wb.sheets[1].charts.push(Chart {
            pivot_source: "PivotDel".into(),
            ..Default::default()
        });
        // Sheetless local pivot_source referencing a SURVIVING sheet's pivot (must NOT be unlinked!)
        wb.sheets[1].charts.push(Chart {
            pivot_source: "[]!PivotKeep".into(),
            ..Default::default()
        });

        // Rename to a name requiring complete Excel quoting (hyphen & leading digit).
        assert!(rename_sheet(&mut wb, 0, "2026-Q1"));
        assert_eq!(wb.sheets[1].charts[0].pivot_source, "'[0]2026-Q1'!PivotDel");
        assert_eq!(wb.sheets[1].charts[1].pivot_source, "[OtherBook.xlsx]PivotSheet!PivotDel");
        assert_eq!(wb.sheets[1].charts[2].pivot_source, "'[OtherBook.xlsx]PivotSheet'!PivotDel");
        assert_eq!(wb.sheets[1].charts[3].pivot_source, "[1]PivotSheet!PivotDel");
        assert_eq!(wb.sheets[1].charts[4].pivot_source, "[]!PivotDel");
        assert_eq!(wb.sheets[1].charts[5].pivot_source, "PivotDel");
        assert_eq!(wb.sheets[1].charts[6].pivot_source, "[]!PivotKeep");

        // Rename to cell-like name `A1` -> must also stay quoted!
        assert!(rename_sheet(&mut wb, 0, "A1"));
        assert_eq!(wb.sheets[1].charts[0].pivot_source, "'[0]A1'!PivotDel");

        // Rename back to simple unquoted sheet name `PivotSheet` via fresh chart to test unquoted -> quoted on `A+B`.
        let mut wb_q = Workbook::new_blank();
        wb_q.sheets[0].name = "Raw".into();
        wb_q.sheets.push(Sheet::new("Dash"));
        wb_q.sheets[1].charts.push(Chart {
            pivot_source: "Raw!Pivot1".into(),
            ..Default::default()
        });
        assert!(rename_sheet(&mut wb_q, 0, "A+B"));
        assert_eq!(wb_q.sheets[1].charts[0].pivot_source, "'A+B'!Pivot1");

        // Delete sheet 0 (`A1`) via WorkbookTx + UndoStack:
        let mut stack = UndoStack::new();
        let commit = WorkbookTx::execute(
            &mut wb,
            TxIntent::from_sheet_tab(SheetTabIntent::Delete { index: 0 }),
            (0, 0, 0),
        )
        .expect("delete sheet 0");
        stack.push_tx(commit);

        assert!(wb.sheets[0].charts[0].pivot_source.is_empty(), "qualified local pivot_source unlinked");
        assert_eq!(
            wb.sheets[0].charts[1].pivot_source, "[OtherBook.xlsx]PivotSheet!PivotDel",
            "external [OtherBook.xlsx] must stay intact on delete"
        );
        assert_eq!(
            wb.sheets[0].charts[2].pivot_source, "'[OtherBook.xlsx]PivotSheet'!PivotDel",
            "quoted external [OtherBook.xlsx] must stay intact on delete"
        );
        assert_eq!(
            wb.sheets[0].charts[3].pivot_source, "[1]PivotSheet!PivotDel",
            "external [1] must stay intact on delete"
        );
        assert!(
            wb.sheets[0].charts[4].pivot_source.is_empty(),
            "sheetless []!PivotDel belonging to deleted sheet must be unlinked"
        );
        assert!(
            wb.sheets[0].charts[5].pivot_source.is_empty(),
            "sheetless PivotDel belonging to deleted sheet must be unlinked"
        );
        assert_eq!(
            wb.sheets[0].charts[6].pivot_source, "[]!PivotKeep",
            "sheetless []!PivotKeep belonging to surviving sheet must stay intact"
        );

        // Undo sheet deletion must restore both qualified and sheetless pivot_source!
        assert!(stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.sheets[1].charts[0].pivot_source, "'[0]A1'!PivotDel");
        assert_eq!(wb.sheets[1].charts[4].pivot_source, "[]!PivotDel");
        assert_eq!(wb.sheets[1].charts[5].pivot_source, "PivotDel");
        assert_eq!(wb.sheets[1].charts[6].pivot_source, "[]!PivotKeep");
    }

    // 3. calc_pending_sheets remapping on delete_sheet, move_sheet, and reorder_sheet.
    {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "S0".into();
        wb.sheets.push(Sheet::new("S1"));
        wb.sheets.push(Sheet::new("S2"));
        wb.sheets.push(Sheet::new("S3"));
        wb.calc_pending_sheets.insert(0);
        wb.calc_pending_sheets.insert(1);
        wb.calc_pending_sheets.insert(3);

        // Delete S1 (index 1): 0 stays 0, 1 is removed, 3 shifts to 2!
        assert!(delete_sheet(&mut wb, 1));
        assert_eq!(
            wb.calc_pending_sheets.iter().copied().collect::<Vec<_>>(),
            vec![0, 2]
        );

        // Swap S0 (0) and S2 (1): 0 -> 1, 2 stays 2!
        assert!(move_sheet(&mut wb, 0, 1));
        assert_eq!(
            wb.calc_pending_sheets.iter().copied().collect::<Vec<_>>(),
            vec![1, 2]
        );

        // Reorder index 2 ("S3") to index 0: 1 -> 2, 2 -> 0!
        assert!(reorder_sheet(&mut wb, 2, 0));
        assert_eq!(
            wb.calc_pending_sheets.iter().copied().collect::<Vec<_>>(),
            vec![0, 2]
        );
    }
}
