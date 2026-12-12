use sheetcore::{Workbook, cell_shift_patch::CellShiftOverlay};

/// Undo restores the original contents. Only a host save can confirm that
/// the restored state is on disk. Keep every overlay field in the comparison.
pub fn expected_after_undo(clean: &Workbook) -> CellShiftOverlay {
    assert_eq!(CellShiftOverlay::capture(clean).host_clean(), Some(true));
    let mut pending = clean.clone();
    pending.dirty = true;
    let expected = CellShiftOverlay::capture(&pending);
    assert_eq!(expected.host_clean(), Some(false));
    expected
}
