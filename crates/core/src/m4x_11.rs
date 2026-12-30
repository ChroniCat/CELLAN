#![cfg(test)]
use crate::{
    Cell, Value, Workbook,
    model::{CellRef, Sheet},
    room_tx::SheetTabPatch,
    sort_filter::Filter,
};

fn text(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn inserted(source: &Workbook) -> Option<Workbook> {
    let mut target = Workbook::new_blank();
    let patch = SheetTabPatch::prepare_insert_sheet(&target, source, source.sheet(0), 1)?;
    assert!(patch.apply(&mut target, true));
    Some(target)
}

#[test]
fn reject_unrepresentable_sheet_before_moving_axes_or_legacy_arrays() {
    let mut src = Workbook::new_blank();
    src.sheets[0].name = "Moved".into();
    src.sheets[0].set(0, 0, text("keep"));
    for axis in 0..4 {
        let mut wb = src.clone();
        let sh = wb.sheet_mut(0);
        match axis {
            0 => {
                sh.hidden_rows_user.insert(1);
            }
            1 => {
                sh.hidden_cols.insert(0);
            }
            2 => {
                sh.row_styles.insert(1, 1);
            }
            _ => {
                sh.col_styles.insert(0, 1);
            }
        }
        assert!(inserted(&wb).is_none());
        assert_eq!(wb.sheet(0).value(0, 0), Value::Text("keep".into()));
    }
    assert!(inserted(&src).is_some());
    src.sheet_mut(0)
        .arrays
        .push((CellRef::new(1, 0), (1, 0, 2, 0)));
    assert!(inserted(&src).is_none());
    src.sheet_mut(0).set(2, 0, text("tail"));
    assert!(inserted(&src).is_none());
}

#[test]
fn custom_height_limit_checks_all_rows_before_serializing_the_sheet() {
    let mut src = Workbook::new_blank();
    src.sheets[0].name = "Moved".into();
    src.sheet_mut(0)
        .rows
        .set_many((0..99_999).map(|i| (i, 42.0)));
    for count in 99_999..=100_001 {
        src.sheet_mut(0).rows.set(count - 1, 42.0);
        let out = inserted(&src);
        if count <= 100_000 {
            let wb = out.expect("within row-height limit");
            assert_eq!(wb.sheet(1).rows.size(count - 1), 42.0);
        } else {
            assert!(out.is_none());
        }
        assert_eq!(src.sheet(0).rows.size(count - 1), 42.0);
    }
}

#[test]
fn imported_filter_hides_rejected_rows_before_subtotal_recalculation() {
    let mut src = Workbook::new_blank();
    let sh = src.sheet_mut(0);
    sh.name = "Imported".into();
    let mut f = Filter::new(0, 0, 3, 0);
    f.allows.insert(0, ["keep".into()].into_iter().collect());
    sh.filter = Some(f);
    for (r, v) in ["type", "keep", "drop", "keep"].into_iter().enumerate() {
        sh.set(r as u32, 0, text(v));
    }
    sh.set(
        0,
        1,
        Cell {
            value: Value::Empty,
            formula: Some("SUBTOTAL(3,A2:A4)".into()),
        },
    );
    let mut got = inserted(&src).unwrap();
    assert_eq!(got.sheet(1).hidden_rows.intervals(), &[(2, 2)]);
    crate::formula::recalc_all_force(&mut got);
    assert_eq!(got.sheet(1).value(0, 1), Value::Number(2.0));
}

use crate::{
    cell_shift_patch::CellShiftOverlay, file_sharing::FileSharing, notes::Note, textbox::TextBox,
};

#[test]
fn complete_snapshot_restores_visible_zoom_grid_and_1900_on_same_disk() {
    let mut host = Workbook::new_blank();
    host.sheets.push(Sheet::new("Second"));
    let ov = CellShiftOverlay::capture_for_media_channel(&host);
    for adopt in [false, true] {
        let mut peer = host.clone();
        peer.date_system = crate::model::DateSystem::D1904;
        let sh = peer.sheet_mut(1);
        sh.hidden = true;
        sh.zoom_scale = 175;
        sh.show_gridlines = false;
        assert!(if adopt {
            ov.apply_to_adopting_sheets(&mut peer)
        } else {
            ov.apply_to(&mut peer)
        });
        assert_eq!(peer.date_system, crate::model::DateSystem::D1900);
        assert!(!peer.sheet(1).hidden && peer.sheet(1).show_gridlines);
        assert_eq!(peer.sheet(1).zoom_scale, 100);
    }
}

#[test]
fn complete_snapshot_never_translates_oversize_notes_or_policy_into_deletions() {
    let mut source = Workbook::new_blank();
    source.file_sharing = Some(FileSharing::new(true, "人".repeat(85), None));
    for r in 0..2 {
        source.sheet_mut(0).notes.insert(
            CellRef::new(r, 0),
            Note {
                r,
                c: 0,
                text: "记".repeat(if r == 0 { 21845 } else { 1 }),
                author: "人".repeat(85),
            },
        );
    }
    let mut peer = Workbook::new_blank();
    let ov = CellShiftOverlay::capture_for_media_channel(&source);
    assert!(ov.wire_valid());
    ov.apply_to(&mut peer);
    assert_eq!(peer.sheet(0).notes.len(), 2);
    for what in 0..3 {
        let mut bad = source.clone();
        match what {
            0 => {
                bad.sheet_mut(0)
                    .notes
                    .get_mut(&CellRef::new(0, 0))
                    .unwrap()
                    .text = "记".repeat(22000)
            }
            1 => {
                bad.sheet_mut(0)
                    .notes
                    .get_mut(&CellRef::new(0, 0))
                    .unwrap()
                    .author = "人".repeat(86)
            }
            _ => bad.file_sharing = Some(FileSharing::new(true, "人".repeat(86), None)),
        }
        let ov = CellShiftOverlay::capture_for_media_channel(&bad);
        assert!(!ov.wire_valid());
        assert!(!ov.apply_to(&mut peer));
        assert_eq!(peer.sheet(0).notes.len(), 2);
        assert_eq!(peer.file_sharing.as_ref().unwrap().user_name.len(), 255);
    }
    let empty = Workbook::new_blank();
    CellShiftOverlay::capture_for_media_channel(&empty).apply_to(&mut peer);
    assert!(peer.file_sharing.is_none() && peer.sheet(0).notes.is_empty());
}

#[test]
fn canvas_snapshot_cannot_label_a_truncated_collection_as_complete() {
    let mut host = Workbook::new_blank();
    for i in 1..=4097 {
        host.sheet_mut(0).textboxes.push(TextBox {
            id: i,
            name: format!("Box{i}"),
            from: (3, 0, i * 2, 0),
            to: (5, 0, i * 2 + 1, 0),
            text: format!("N{i}"),
            ..Default::default()
        });
        if i >= 4096 {
            let ov = CellShiftOverlay::capture_for_media_channel(&host);
            assert_eq!(ov.wire_valid(), i == 4096);
            let mut peer = host.clone();
            ov.apply_to(&mut peer);
            assert_eq!(peer.sheet(0).textboxes.len(), i as usize);
        }
    }
}

#[test]
fn conditional_axis_clear_is_compact_guarded_reversible_and_requires_style_wire_v2() {
    use crate::{cell_shift_patch::ConditionalPastePatch, style::CellStyle, sync};
    for kind in ["Hello", "Welcome"] {
        for (generation, offered, accepted) in [(14u16, 2, 1), (15, 0, 0), (15, 1, 1), (15, 2, 2), (15, 3, 2)] {
            let msg: sync::Msg = serde_json::from_value(serde_json::json!({
                "t": kind, "site": 2, "doc": "sheet", "name": "peer", "proof": "proof", "peers": [],
                "protocol_gen": generation, "min_protocol_gen": 14, "style_wire_version": offered
            })).unwrap();
            let caps = msg.effective_capabilities().unwrap();
            assert_eq!(caps.style_wire_version, accepted);
            assert_eq!(caps.supports_conditional_axis_styles(), accepted == 2);
        }
    }
    let mut book = Workbook::new_blank();
    let original = book.styles.intern(CellStyle { bold: true, ..Default::default() });
    let other = book.styles.intern(CellStyle { italic: true, ..Default::default() });
    let sheet = book.sheet_mut(0);
    sheet.set_row_styles_ranges([(1, 900_000, original)]);
    sheet.set_col_styles_ranges([(14, 20, original)]);
    sheet.set(0, 14, text("old"));
    let mut draft = book.clone();
    let sh = draft.sheet_mut(0);
    sh.set_row_styles_ranges([(2, 899_999, 0)]);
    sh.set_col_styles_ranges([(14, 14, 0)]);
    sh.remove(0, 14);
    let patch = ConditionalPastePatch::between(&book, &draft, 0, false, false).unwrap();
    assert_eq!(patch.cells.len(), 1);
    assert!(patch.affects_metadata(0, 10, 0));
    assert!(patch.affects_metadata(0, sync::MAX_ROWS - 1, 14));
    assert!(!patch.affects_metadata(0, 0, 15));
    let wire = serde_json::to_vec(&patch).unwrap();
    assert!(wire.len() < 8192, "{}", wire.len());
    let patch: ConditionalPastePatch = serde_json::from_slice(&wire).unwrap();
    let mut guarded = book.clone();
    guarded.sheet_mut(0).set_row_style(700_000, other);
    assert!(!patch.apply(&mut guarded, true));
    assert_eq!(guarded.sheet(0).value(0, 14), Value::text("old"));
    guarded = book.clone();
    guarded.sheet_mut(0).protection = Some(Default::default());
    assert!(patch.canonical_forward(&guarded).is_none());
    book.sheet_mut(0).set_col_style(17, other);
    assert!(patch.apply(&mut book, true));
    assert_eq!(book.sheet(0).style_of(1, 0), original);
    assert_eq!(book.sheet(0).style_of(2, 0), 0);
    assert_eq!(book.sheet(0).style_of(sync::MAX_ROWS - 1, 14), 0);
    assert_eq!(book.sheet(0).style_of(0, 17), other);
    guarded = book.clone();
    guarded.sheet_mut(0).set_col_style(14, other);
    assert!(!patch.apply(&mut guarded, false));
    assert_eq!(guarded.sheet(0).value(0, 14), Value::Empty);
    assert!(patch.apply(&mut book, false));
    assert_eq!(book.sheet(0).style_of(2, 0), original);
    assert_eq!(book.sheet(0).style_of(sync::MAX_ROWS - 1, 14), original);
    assert_eq!(book.sheet(0).style_of(0, 17), other);
    assert_eq!(book.sheet(0).value(0, 14), Value::text("old"));
}
