//! Cross-track integration regressions wiring:
//! - H-13 `TextBox::textlink` & `macro_name` across structural shifts, multi-interval row delete,
//!   band delete, partial cell shift, cut-paste `MoveReferences`, sheet rename/delete/duplicate,
//!   same- & foreign-sheet structural Undo/Redo, collab `PortableTextBox` / `CanvasObjectsPatch` /
//!   `CellShiftPatch` / `DeleteBandRowsPatch` (`PostOpMetaDigests`), and `.xlsx` save round-trip.
//! - M-1 custom `<c:errBars>` + `<c15:datalabelsRange>` across same- & foreign-sheet structural
//!   shift + post-save Undo + Redo + Save + collab `PortableChart` / `CellShiftPatch`.
//! - H-14 `Sheet::rich_vm` across structural shift + Undo/Redo + same-workbook duplicate sheet.

use std::io::Read;
use std::path::Path;

use sheetcore::band_delete::BandRowIntervals;
use sheetcore::band_delete_sync::DeleteBandRowsPatch;
use sheetcore::canvas_sync::{CanvasObjectsPatch, PortableChart, PortableTextBox};
use sheetcore::cell_shift_patch::CellShiftPatch;
use sheetcore::cells::Shift as CellShiftDir;
use sheetcore::charts::{Chart, ChartKind, Series};
use sheetcore::model::{Cell, CellRef, Sheet, Value, Workbook};
use sheetcore::sheet_ops;
use sheetcore::structural::{CellShift, Structural, apply_structural_wb, delete_row_intervals_wb};
use sheetcore::textbox::TextBox;
use sheetcore::tx::{SheetTabIntent, TxIntent, WorkbookTx};
use sheetcore::undo::{MoveReferences, UndoStack, snapshot_structure};
use sheetcore::xlsx;

fn read_zip_text(path: &Path, entry: &str) -> String {
    let f = std::fs::File::open(path).unwrap();
    let mut zip = zip::ZipArchive::new(f).unwrap();
    let mut s = String::new();
    zip.by_name(entry).unwrap().read_to_string(&mut s).unwrap();
    s
}

fn find_sheet_drawing(path: &Path, sheet_part: &str) -> String {
    let rels_path = format!(
        "xl/worksheets/_rels/{}.rels",
        sheet_part.rsplit('/').next().unwrap()
    );
    let rels = read_zip_text(path, &rels_path);
    let doc = roxmltree::Document::parse(&rels).unwrap();
    for n in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "Relationship")
    {
        if n.attribute("Type").is_some_and(|t| t.ends_with("/drawing")) {
            let target = n.attribute("Target").unwrap();
            return format!("xl/{}", target.trim_start_matches("../").trim_start_matches('/'));
        }
    }
    panic!("no drawing relationship for {sheet_part}: {rels}");
}

#[test]
fn h13_textbox_textlink_and_macro_full_lifecycle_structural_sheet_undo_collab_and_xlsx() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("textlink_lifecycle.xlsx");

    // 1. Seed workbook with same-sheet and foreign-sheet textlink + macro_name and round-trip .xlsx.
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Summary"));
    wb.sheets[0].set(
        2,
        1,
        Cell {
            value: Value::text("LinkedTitle"),
            formula: None,
        },
    );
    wb.sheets[0].textboxes.push(TextBox {
        id: 10,
        name: "LocalShape".into(),
        text: "LinkedTitle".into(),
        textlink: "Data!$B$3".into(),
        macro_name: "OnClickLocal".into(),
        ..TextBox::default()
    });
    wb.sheets[0].textboxes_dirty = true;
    wb.sheets[1].textboxes.push(TextBox {
        id: 20,
        name: "ForeignShape".into(),
        text: "LinkedTitle".into(),
        textlink: "Data!$B$3".into(),
        macro_name: "OnClickForeign".into(),
        ..TextBox::default()
    });
    wb.sheets[1].textboxes_dirty = true;
    xlsx::save_atomic(&path, &wb).unwrap();

    let mut wb = xlsx::load(&path).unwrap();
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$B$3");
    assert_eq!(wb.sheets[0].textboxes[0].macro_name, "OnClickLocal");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$B$3");
    assert_eq!(wb.sheets[1].textboxes[0].macro_name, "OnClickForeign");

    // 2. Whole-row insert with structural Undo/Redo (same-sheet + foreign-sheet + CAS guard).
    let ins_rows = Structural::InsertRows { at: 1, n: 2 };
    let before = snapshot_structure(&wb, 0, &ins_rows);
    apply_structural_wb(&mut wb, 0, &ins_rows);
    let after = before.capture_after(&wb);
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$B$5");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$B$5");
    assert!(wb.sheets[0].textboxes_dirty && wb.sheets[1].textboxes_dirty);

    let mut stack = UndoStack::new();
    stack.push_structure("插入行", before, after, (0, 0, 0));

    // Foreign CAS guard: tampering foreign textlink blocks undo; unrelated visual edit does NOT block undo.
    let mut tampered = wb.clone();
    tampered.sheets[1].textboxes[0].textlink = "Data!$Z$99".into();
    assert!(
        stack.undo_workbook(&mut tampered, |_, _, _, _| true).is_none(),
        "mutating foreign textbox textlink must block structural undo"
    );
    wb.sheets[1].textboxes[0].text = "RetainedForeignLabel".into();
    assert!(
        stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some(),
        "structural undo must restore same-sheet and foreign-sheet textlink"
    );
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$B$3");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$B$3");
    assert_eq!(
        wb.sheets[1].textboxes[0].text, "RetainedForeignLabel",
        "foreign textbox visual text must be preserved while rolling back textlink"
    );
    assert!(stack.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$B$5");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$B$5");

    // 3. Column insert & delete shift textlink horizontally.
    apply_structural_wb(&mut wb, 0, &Structural::InsertCols { at: 0, n: 1 });
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$C$5");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$C$5");
    apply_structural_wb(&mut wb, 0, &Structural::DeleteCols { at: 0, n: 1 });
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$B$5");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$B$5");

    // 4. Multi-interval row deletion rewrites same-sheet and foreign-sheet textlink.
    delete_row_intervals_wb(&mut wb, 0, &[(0, 0), (2, 2)]);
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$B$3");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$B$3");

    // 5. Partial-band CellShift + collaborative CellShiftPatch (forward + undo + redo).
    let cs = CellShift::new((1, 1, 2, 1), CellShiftDir::Vertical, true);
    let cs_patch = CellShiftPatch::prepare(&wb, 0, cs).expect("CellShiftPatch with textlink");
    assert!(cs_patch.wire_valid());
    assert_eq!(cs_patch.textbox_links.len(), 2);
    let cs_wire: CellShiftPatch =
        serde_json::from_str(&serde_json::to_string(&cs_patch).unwrap()).unwrap();
    assert!(cs_wire.apply(&mut wb, true));
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$B$5");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$B$5");
    assert!(cs_wire.apply(&mut wb, false));
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$B$3");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$B$3");
    assert!(cs_wire.apply(&mut wb, true));
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$B$5");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$B$5");

    // 6. Band delete (DeleteBandRowsPatch) + PostOpMetaDigests CAS + Undo back to #REF! -> original.
    let bands = BandRowIntervals::from_rects(&[(4, 1, 4, 1)]);
    let bd_patch = DeleteBandRowsPatch::prepare(&wb, 0, bands, "删除单元格").unwrap();
    assert!(bd_patch.wire_valid());
    assert!(bd_patch.apply(&mut wb, true));
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!#REF!");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!#REF!");
    // Peer mutating target or foreign textbox macro_name/textlink must trip PostOpMetaDigests!
    let mut peer_target = wb.clone();
    peer_target.sheets[0].textboxes[0].macro_name = "TamperedMacro".into();
    assert!(
        !bd_patch.matches(&peer_target, false),
        "PostOpMetaDigests must detect target textbox macro_name drift"
    );
    let mut peer_foreign = wb.clone();
    peer_foreign.sheets[1].textboxes[0].textlink = "Summary!$A$1".into();
    assert!(
        !bd_patch.matches(&peer_foreign, false),
        "PostOpMetaDigests must detect foreign textbox textlink drift"
    );
    assert!(bd_patch.apply(&mut wb, false));
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$B$5");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$B$5");

    // 7. Cut-paste MoveReferences (plan + replay + undo + redo).
    let mut move_refs = MoveReferences::plan(&wb, false, true, |f, own| {
        sheetcore::refs::relocate_mapped_rows(
            f,
            own,
            "Data",
            (4, 1, 4, 1),
            "Data",
            3,
            2,
            None,
            None,
            false,
            true,
        )
    });
    assert_eq!(move_refs.textbox_edits().len(), 2);
    move_refs.replay(&mut wb, true);
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$D$8");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$D$8");
    move_refs.replay(&mut wb, false);
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$B$5");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$B$5");
    move_refs.replay(&mut wb, true);
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$D$8");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$D$8");

    // 8. Sheet duplicate, rename + undo/redo, and delete + undo!
    assert!(sheet_ops::duplicate_sheet_in_workbook(
        &mut wb,
        0,
        2,
        "Data Copy"
    ));
    assert_eq!(
        wb.sheets[2].textboxes[0].textlink, "'Data Copy'!$D$8",
        "duplicated sheet must retarget self-sheet textlink to the clone name"
    );
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$D$8");

    let mut tab_stack = UndoStack::new();
    let rename_commit = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_sheet_tab(SheetTabIntent::Rename {
            index: 0,
            name: "Sales Q1".into(),
        }),
        (0, 0, 0),
    )
    .expect("rename sheet via WorkbookTx");
    tab_stack.push_tx(rename_commit);
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "'Sales Q1'!$D$8");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "'Sales Q1'!$D$8");
    assert_eq!(wb.sheets[2].textboxes[0].textlink, "'Data Copy'!$D$8");
    assert!(tab_stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "Data!$D$8");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "Data!$D$8");
    assert!(tab_stack.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "'Sales Q1'!$D$8");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "'Sales Q1'!$D$8");

    let del_commit = WorkbookTx::execute(
        &mut wb,
        TxIntent::from_sheet_tab(SheetTabIntent::Delete { index: 0 }),
        (0, 0, 0),
    )
    .expect("delete sheet via WorkbookTx");
    assert_eq!(wb.sheets[0].name, "Summary");
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "#REF!");
    tab_stack.push_tx(del_commit);
    assert!(tab_stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheets[0].name, "Sales Q1");
    assert_eq!(wb.sheets[0].textboxes[0].textlink, "'Sales Q1'!$D$8");
    assert_eq!(wb.sheets[1].textboxes[0].textlink, "'Sales Q1'!$D$8");

    // 9. Collab PortableTextBox + CanvasObjectsPatch serde & live matching.
    let ptb = PortableTextBox::from_textbox(&wb.sheets[0].textboxes[0]);
    assert!(ptb.valid());
    assert_eq!(ptb.textlink, "'Sales Q1'!$D$8");
    assert_eq!(ptb.macro_name, "OnClickLocal");
    let round_ptb: PortableTextBox =
        serde_json::from_str(&serde_json::to_string(&ptb).unwrap()).unwrap();
    assert_eq!(round_ptb.to_textbox(), wb.sheets[0].textboxes[0]);
    // Legacy wire JSON omitting textlink/macro_name must deserialize cleanly with empty defaults.
    let mut raw_val: serde_json::Value = serde_json::to_value(&ptb).unwrap();
    raw_val.as_object_mut().unwrap().remove("textlink");
    raw_val.as_object_mut().unwrap().remove("macro_name");
    let legacy_ptb: PortableTextBox = serde_json::from_value(raw_val).unwrap();
    assert!(legacy_ptb.textlink.is_empty() && legacy_ptb.macro_name.is_empty());
    // A peer that never learnt these fields still describes the same shape; other differences count.
    assert!(legacy_ptb.matches_live(&wb.sheets[0].textboxes[0]));
    let mut moved = wb.sheets[0].textboxes[0].clone();
    moved.text.push('!');
    assert!(!legacy_ptb.matches_live(&moved));

    let mut guest = wb.clone();
    let mut edited_tbs = wb.sheets[0].textboxes.clone();
    edited_tbs[0].textlink = "'Sales Q1'!$E$9".into();
    edited_tbs[0].macro_name = "OnClickUpdated".into();
    let co_patch =
        CanvasObjectsPatch::prepare_textboxes(&wb, 0, &edited_tbs, "更新形状链接").unwrap();
    assert!(co_patch.wire_valid());
    assert!(co_patch.apply(&mut wb, true));
    assert!(co_patch.apply(&mut guest, true));
    assert_eq!(guest.sheets[0].textboxes[0].textlink, "'Sales Q1'!$E$9");
    assert_eq!(guest.sheets[0].textboxes[0].macro_name, "OnClickUpdated");
    assert!(co_patch.apply(&mut guest, false));
    assert_eq!(guest.sheets[0].textboxes[0].textlink, "'Sales Q1'!$D$8");
    assert_eq!(guest.sheets[0].textboxes[0].macro_name, "OnClickLocal");
    assert!(co_patch.apply(&mut guest, true));

    // 10. Save final workbook to .xlsx and verify XML attributes + reload parity.
    xlsx::save_atomic(&path, &wb).unwrap();
    let d1 = find_sheet_drawing(&path, "xl/worksheets/sheet1.xml");
    let d1_xml = read_zip_text(&path, &d1);
    assert!(
        d1_xml.contains(r#"textlink="'Sales Q1'!$E$9""#)
            || d1_xml.contains(r#"textlink="&apos;Sales Q1&apos;!$E$9""#),
        "saved drawing1.xml must persist updated textlink:\n{d1_xml}"
    );
    assert!(
        d1_xml.contains(r#"macro="OnClickUpdated""#),
        "saved drawing1.xml must persist updated macro:\n{d1_xml}"
    );
    let reopened = xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheets[0].textboxes[0].textlink, "'Sales Q1'!$E$9");
    assert_eq!(reopened.sheets[0].textboxes[0].macro_name, "OnClickUpdated");
    assert_eq!(reopened.sheets[1].textboxes[0].textlink, "'Sales Q1'!$D$8");
    assert_eq!(reopened.sheets[1].textboxes[0].macro_name, "OnClickForeign");
    assert_eq!(reopened.sheets[2].textboxes[0].textlink, "'Data Copy'!$D$8");
}

#[test]
fn m1_custom_error_bars_and_c15_datalabels_range_structural_undo_redo_collab_and_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m1_cross_track.xlsx");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    wb.sheets.push(Sheet::new("Dashboard"));
    for r in 1..=3u32 {
        wb.sheets[0].set(r, 0, Cell { value: Value::text(format!("Cat{r}")), formula: None });
        wb.sheets[0].set(r, 1, Cell { value: Value::Number(r as f64 * 10.0), formula: None });
        wb.sheets[0].set(r, 2, Cell { value: Value::Number(1.5), formula: None });
        wb.sheets[0].set(r, 3, Cell { value: Value::Number(0.5), formula: None });
        wb.sheets[0].set(r, 4, Cell { value: Value::text(format!("DL{r}")), formula: None });
        wb.sheets[1].set(r, 0, Cell { value: Value::text(format!("D{r}")), formula: None });
        wb.sheets[1].set(r, 1, Cell { value: Value::Number(r as f64 * 5.0), formula: None });
    }
    let seed = Chart {
        kind: ChartKind::Bar,
        series: vec![Series {
            name: "S1".into(),
            cats: vec!["A".into()],
            vals: vec![1.0],
            ..Series::default()
        }],
        ..Chart::default()
    };
    wb.sheets[0].charts.push(seed.clone());
    wb.sheets[0].charts_dirty = true;
    wb.sheets[1].charts.push(seed);
    wb.sheets[1].charts_dirty = true;
    xlsx::save_atomic(&path, &wb).unwrap();

    // Chart1 on Data references Data for values, custom errBars, and c15:datalabelsRange.
    // Chart2 on Dashboard references Dashboard for cat/val, ONLY custom errBars & c15:datalabelsRange reference Data!
    let make_chart_xml = |cat_sheet: &str| {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"
              xmlns:c15="http://schemas.microsoft.com/office/drawing/2012/chart">
  <c:chart>
    <c:plotArea><c:layout/>
      <c:barChart><c:barDir val="col"/><c:grouping val="clustered"/>
        <c:ser><c:idx val="0"/><c:order val="0"/>
          <c:errBars>
            <c:errDir val="y"/><c:errBarType val="both"/><c:errValType val="cust"/>
            <c:plus><c:numRef><c:f>Data!$C$2:$C$4</c:f><c:numCache><c:formatCode>General</c:formatCode><c:ptCount val="3"/><c:pt idx="0"><c:v>1.5</c:v></c:pt></c:numCache></c:numRef></c:plus>
            <c:minus><c:numRef><c:f>Data!$D$2:$D$4</c:f><c:numCache><c:formatCode>General</c:formatCode><c:ptCount val="3"/><c:pt idx="0"><c:v>0.5</c:v></c:pt></c:numCache></c:numRef></c:minus>
          </c:errBars>
          <c:cat><c:strRef><c:f>{cat_sheet}!$A$2:$A$4</c:f></c:strRef></c:cat>
          <c:val><c:numRef><c:f>{cat_sheet}!$B$2:$B$4</c:f></c:numRef></c:val>
          <c:extLst>
            <c:ext uri="{{02D57815-91ED-43cb-92C2-25804820EDAC}}">
              <c15:datalabelsRange>
                <c15:f>Data!$E$2:$E$4</c15:f>
                <c15:dlblRangeCache><c:ptCount val="3"/><c:pt idx="0"><c:v>Old</c:v></c:pt></c15:dlblRangeCache>
              </c15:datalabelsRange>
            </c:ext>
          </c:extLst>
        </c:ser>
        <c:axId val="1"/><c:axId val="2"/>
      </c:barChart>
      <c:catAx><c:axId val="1"/><c:scaling/><c:delete val="0"/><c:axPos val="b"/><c:crossAx val="2"/></c:catAx>
      <c:valAx><c:axId val="2"/><c:scaling/><c:delete val="0"/><c:axPos val="l"/><c:crossAx val="1"/></c:valAx>
    </c:plotArea>
  </c:chart>
</c:chartSpace>"#
        )
    };
    let loaded_init = xlsx::load(&path).unwrap();
    let part0 = loaded_init.sheets[0].charts[0].part.clone();
    let part1 = loaded_init.sheets[1].charts[0].part.clone();
    sheetcore::patch::append_entry(&path, &part0, make_chart_xml("Data").as_bytes()).unwrap();
    sheetcore::patch::append_entry(&path, &part1, make_chart_xml("Dashboard").as_bytes()).unwrap();

    let mut wb = xlsx::load(&path).unwrap();
    assert_eq!(wb.sheets[0].charts[0].series[0].raw_custom_err_bars.len(), 1);
    assert_eq!(wb.sheets[1].charts[0].series[0].raw_custom_err_bars.len(), 1);

    // 1. Structural InsertRows on Data -> saves (draining ref_fixes) -> Undo -> saves -> Redo -> saves!
    let ins = Structural::InsertRows { at: 0, n: 2 };
    let before = snapshot_structure(&wb, 0, &ins);
    apply_structural_wb(&mut wb, 0, &ins);
    let after = before.capture_after(&wb);
    let mut stack = UndoStack::new();
    stack.push_structure("插入行", before, after, (0, 0, 0));

    for si in [0usize, 1usize] {
        let ch = &wb.sheets[si].charts[0];
        assert!(ch.series[0].raw_custom_err_bars[0].contains("Data!$C$4:$C$6"), "sheet {si}");
        assert!(ch.series[0].raw_ser_ext.contains("Data!$E$4:$E$6"), "sheet {si}");
    }
    let rec1 = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    rec1.adopt_document(&mut wb, &path, true);
    for p in [&part0, &part1] {
        let xml = read_zip_text(&path, p);
        assert!(xml.contains("Data!$C$4:$C$6") && xml.contains("Data!$E$4:$E$6"), "{p}:\n{xml}");
    }

    // Undo AFTER save: both same-sheet & foreign-sheet charts MUST roll back XML fragments, extra_refs, AND disk XML!
    assert!(stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    for si in [0usize, 1usize] {
        let ch = &wb.sheets[si].charts[0];
        assert!(
            ch.series[0].raw_custom_err_bars[0].contains("Data!$C$2:$C$4"),
            "undo must restore raw_custom_err_bars on sheet {si}: {:?}",
            ch.series[0].raw_custom_err_bars
        );
        assert!(
            ch.series[0].raw_ser_ext.contains("Data!$E$2:$E$4"),
            "undo must restore raw_ser_ext on sheet {si}: {}",
            ch.series[0].raw_ser_ext
        );
        assert!(ch.extra_refs.iter().any(|r| r == "Data!$C$2:$C$4"));
        assert!(ch.extra_refs.iter().any(|r| r == "Data!$E$2:$E$4"));
    }
    let rec2 = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    rec2.adopt_document(&mut wb, &path, true);
    for p in [&part0, &part1] {
        let xml = read_zip_text(&path, p);
        roxmltree::Document::parse(&xml).unwrap();
        assert!(
            xml.contains("Data!$C$2:$C$4") && xml.contains("Data!$D$2:$D$4") && xml.contains("Data!$E$2:$E$4"),
            "post-undo save must roll back {p}:\n{xml}"
        );
        assert!(!xml.contains("$C$4:$C$6"), "stale shifted ref remained in {p}:\n{xml}");
    }

    // Redo AFTER post-undo save!
    assert!(stack.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    for si in [0usize, 1usize] {
        let ch = &wb.sheets[si].charts[0];
        assert!(ch.series[0].raw_custom_err_bars[0].contains("Data!$C$4:$C$6"), "redo sheet {si}");
        assert!(ch.series[0].raw_ser_ext.contains("Data!$E$4:$E$6"), "redo sheet {si}");
    }
    let rec3 = xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    rec3.adopt_document(&mut wb, &path, true);
    for p in [&part0, &part1] {
        let xml = read_zip_text(&path, p);
        roxmltree::Document::parse(&xml).unwrap();
        assert!(
            xml.contains("Data!$C$4:$C$6") && xml.contains("Data!$D$4:$D$6") && xml.contains("Data!$E$4:$E$6"),
            "post-redo save must re-apply shifted refs in {p}:\n{xml}"
        );
    }

    // 2. Collab PortableChart + CellShiftPatch preserve & compare raw_custom_err_bars & raw_ser_ext!
    let p_ch = PortableChart::from_chart(&wb.sheets[1].charts[0]);
    assert!(p_ch.valid());
    assert!(p_ch.matches_live(&wb.sheets[1].charts[0]));
    let mut drifted = wb.sheets[1].charts[0].clone();
    drifted.series[0].raw_custom_err_bars[0] =
        drifted.series[0].raw_custom_err_bars[0].replace("$C$4:$C$6", "$C$9:$C$11");
    assert!(
        !p_ch.matches_live(&drifted),
        "PortableChart::matches_live must detect raw_custom_err_bars drift"
    );

    // Partial CellShiftPatch shifts Col C..E on Data -> shifts both charts' custom errBars & datalabelsRange cleanly.
    let cs = CellShift::new((2, 2, 2, 4), CellShiftDir::Vertical, true);
    let cs_patch = CellShiftPatch::prepare(&wb, 0, cs).unwrap();
    assert!(cs_patch.wire_valid());
    assert_eq!(cs_patch.charts.len(), 2);
    assert!(cs_patch.apply(&mut wb, true));
    assert!(wb.sheets[1].charts[0].series[0].raw_custom_err_bars[0].contains("Data!$C$5:$C$7"));
    assert!(wb.sheets[1].charts[0].series[0].raw_ser_ext.contains("Data!$E$5:$E$7"));
    assert!(cs_patch.apply(&mut wb, false));
    assert!(wb.sheets[1].charts[0].series[0].raw_custom_err_bars[0].contains("Data!$C$4:$C$6"));
    assert!(wb.sheets[1].charts[0].series[0].raw_ser_ext.contains("Data!$E$4:$E$6"));
}

#[test]
fn h14_rich_vm_structural_undo_redo_and_same_book_duplicate() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Images".into();
    wb.sheets[0].set(
        2,
        1,
        Cell {
            value: Value::text("#VALUE!"),
            formula: None,
        },
    );
    wb.sheets[0].rich_vm.insert(CellRef::new(2, 1), 7);

    // InsertRows shifts rich_vm (2, 1) -> (4, 1); Undo restores (2, 1); Redo re-applies (4, 1).
    let op = Structural::InsertRows { at: 1, n: 2 };
    let before = snapshot_structure(&wb, 0, &op);
    apply_structural_wb(&mut wb, 0, &op);
    let after = before.capture_after(&wb);
    assert_eq!(wb.sheets[0].rich_vm.get(&CellRef::new(2, 1)), None);
    assert_eq!(wb.sheets[0].rich_vm.get(&CellRef::new(4, 1)), Some(&7));

    let mut stack = UndoStack::new();
    stack.push_structure("插入行", before, after, (0, 0, 0));

    // Losing a picture since (deleting the cell, a save) must not refuse undoing the insertion.
    let mut drifted = wb.clone();
    drifted.sheets[0].rich_vm.remove(&CellRef::new(4, 1));
    assert!(
        stack.undo_workbook(&mut drifted, |_, _, _, _| true).is_some(),
        "a changed picture binding must not block structural undo"
    );
    assert!(drifted.sheet(0).rich_vm.is_empty(), "undo must not resurrect a detached binding");
    assert!(stack.redo_workbook(&mut drifted, |_, _, _, _| true).is_some());
    assert!(drifted.sheet(0).rich_vm.is_empty(), "redo must preserve the detachment too");

    assert!(stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheets[0].rich_vm.get(&CellRef::new(2, 1)), Some(&7));
    assert_eq!(wb.sheets[0].rich_vm.get(&CellRef::new(4, 1)), None);

    assert!(stack.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheets[0].rich_vm.get(&CellRef::new(4, 1)), Some(&7));

    // Same-workbook duplicate preserves rich_vm mapping against the same xl/metadata.xml.
    assert!(sheet_ops::duplicate_sheet_in_workbook(
        &mut wb,
        0,
        1,
        "Images (2)"
    ));
    assert_eq!(wb.sheets[1].rich_vm.get(&CellRef::new(4, 1)), Some(&7));
}

#[test]
fn h14_native_binding_conflicts_keep_structure_history_for_an_exact_retry() {
    let mut wb = Workbook::new_blank();
    let image = Cell { value: Value::Error(sheetcore::formula::ErrKind::Value), formula: None };
    for row in 2..5 {
        wb.sheets[0].set(row, 1, image.clone());
    }
    wb.sheets[0].rich_vm.insert(CellRef::new(2, 1), 7);
    wb.sheets[0].rich_vm.insert(CellRef::new(3, 1), 8);
    wb.sheets[0].set(3, 2, Cell { value: Value::Number(0.), formula: Some("=1+1".into()) });
    let op = Structural::InsertRows { at: 1, n: 2 };
    let before = snapshot_structure(&wb, 0, &op);
    apply_structural_wb(&mut wb, 0, &op);
    let after = before.capture_after(&wb);
    let mut stack = UndoStack::new();
    stack.push_structure("插入行", before, after, (0, 0, 0));
    let expected = wb.sheet(0).rich_vm.clone();
    for mode in ["change", "extra", "change-and-remove", "move", "clear-input"] {
        let mut other = wb.clone();
        let sh = &mut other.sheets[0];
        let k = CellRef::new(4, 1);
        match mode {
            "change" => { sh.rich_vm.insert(k, 9); }
            "extra" => { sh.rich_vm.insert(CellRef::new(6, 1), 7); }
            "change-and-remove" => {
                sh.rich_vm.remove(&k);
                sh.rich_vm.insert(CellRef::new(5, 1), 7);
            }
            "move" => {
                sh.rich_vm.remove(&k);
                sh.rich_vm.insert(CellRef::new(6, 1), 7);
            }
            _ => sh.set(4, 1, Cell::default()),
        }
        let drift = sh.rich_vm.clone();
        let value = sh.value(4, 1);
        let epoch = other.coord_epoch();
        assert!(stack.undo_workbook(&mut other, |_, _, _, _| true).is_none(), "{mode}");
        assert_eq!(other.sheet(0).rich_vm, drift, "{mode}");
        assert_eq!(other.sheet(0).value(4, 1), value, "{mode}");
        assert_eq!(other.coord_epoch(), epoch);
        assert_eq!(stack.depth(), (1, 0), "{mode}");
    }
    // A value-only formula cache refresh does not change the picture preimage.
    wb.sheets[0].set_formula_cache(5, 2, Value::Number(2.));
    assert_eq!(wb.sheet(0).value(5, 2), Value::Number(2.));
    assert!(stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheet(0).rich_vm.get(&CellRef::new(2, 1)), Some(&7));
    assert_eq!(wb.sheet(0).rich_vm.get(&CellRef::new(3, 1)), Some(&8));
    wb.sheets[0].rich_vm.insert(CellRef::new(2, 1), 9);
    assert!(stack.redo_workbook(&mut wb, |_, _, _, _| true).is_none());
    assert_eq!(stack.depth(), (0, 1));
    assert_eq!(wb.sheet(0).rich_vm.get(&CellRef::new(2, 1)), Some(&9));
    wb.sheets[0].rich_vm.insert(CellRef::new(2, 1), 7);
    assert!(stack.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheet(0).rich_vm, expected);
}

#[test]
fn h14_absent_newly_inserted_picture_cannot_be_projected_onto_an_older_row() {
    let mut wb = Workbook::new_blank();
    let image = Cell { value: Value::Error(sheetcore::formula::ErrKind::Value), formula: None };
    let pos = CellRef::new(0, 0);
    wb.sheets[0].set(0, 0, image.clone());
    wb.sheets[0].rich_vm.insert(pos, 7);
    let op = Structural::InsertRows { at: 0, n: 1 };
    let before = snapshot_structure(&wb, 0, &op);
    apply_structural_wb(&mut wb, 0, &op);
    // A copied record uses the same slot but has no predecessor at the new row.
    wb.sheets[0].set(0, 0, image);
    wb.sheets[0].rich_vm.insert(pos, 7);
    let after = before.capture_after(&wb);
    let mut stack = UndoStack::new();
    stack.push_structure("插入复制行", before, after, (0, 0, 0));
    wb.sheets[0].rich_vm.remove(&pos);
    assert!(stack.undo_workbook(&mut wb, |_, _, _, _| true).is_none());
    assert_eq!(stack.depth(), (1, 0));
    assert_eq!(wb.sheet(0).rich_vm.get(&CellRef::new(1, 0)), Some(&7));
    wb.sheets[0].rich_vm.insert(pos, 7);
    assert!(stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
    assert_eq!(wb.sheet(0).rich_vm.len(), 1);
    assert_eq!(wb.sheet(0).rich_vm.get(&pos), Some(&7));
}
