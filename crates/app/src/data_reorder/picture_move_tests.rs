use super::{CellRef, Path, TestEnv, Value, Workbook, vm05, xlsx};

#[cfg(test)]
mod native_moves {
    use super::{
        CellRef, Path, TestEnv, Value, Workbook,
        vm05::{self, Seed},
        xlsx,
    };
    use sheetcore::{
        band_delete::BandRowIntervals,
        band_delete_sync::DeleteBandRowsPatch,
        cell_shift_patch::{CellShiftPatch, ConditionalPastePatch},
        data_tools::{SortKey, plan_sort_multi},
        structural::CellShift,
    };

    const ORIGINAL: [u32; 4] = [1, 2, 3, 0];
    const DOWN: [u32; 4] = [0, 1, 2, 3];
    const BAND: [u32; 4] = [1, 3, 0, 0];
    const SORT: [u32; 4] = [2, 1, 3, 0];

    #[track_caller]
    fn check_map(w: &Workbook, expected: [u32; 4]) {
        let sh = w.sheet(0);
        let actual =
            [0, 1, 2, 3].map(|r| sh.rich_vm.get(&CellRef::new(r, 0)).copied().unwrap_or(0));
        assert_eq!(actual, expected);
        assert_eq!(
            sh.rich_vm.len(),
            expected.into_iter().filter(|&id| id != 0).count()
        );
        for (r, id) in expected.into_iter().enumerate() {
            if id != 0 {
                assert_eq!(
                    sh.value(r as u32, 0),
                    Value::Error(sheetcore::formula::ErrKind::Value)
                );
            }
        }
    }

    // Observe memory before a save. An unchanged old worksheet can otherwise
    // conceal a broken undo. Adopt the actual receipt before the next action.
    fn checkpoint(path: &Path, w: &mut Workbook, expected: [u32; 4]) -> Workbook {
        check_map(w, expected);
        xlsx::save_atomic_with_receipt(path, w)
            .unwrap()
            .adopt_document(w, path, true);
        check_map(w, expected);
        let disk = xlsx::load(path).unwrap();
        check_map(&disk, expected);
        for (r, id) in expected.into_iter().enumerate() {
            if id != 0 {
                assert_eq!(
                    vm05::rgb(path, &disk, 0, r as u32, 0),
                    vm05::rgb_for(id as usize - 1)
                );
            }
        }
        disk
    }

    #[test]
    fn shift_history_restores_native_ids_across_adoption() {
        let env = TestEnv::new("vm05-local");
        env.sc("SC_AUTO_SHARE", "0");
        for mid in [false, true] {
            let path = env.path(&format!("shift-{mid}.xlsx"));
            let (_, mut a) = vm05::app(&path, Seed::Rows);
            a.shift_cells(true, false);
            assert_eq!(a.undo.depth(), (1, 0), "{}", a.status);
            check_map(&a.wb, DOWN);
            if mid {
                checkpoint(&path, &mut a.wb, DOWN);
            }
            for (redo, map) in [(false, ORIGINAL), (true, DOWN)] {
                assert!(a.apply_undo(redo), "{}", a.status);
                let disk = checkpoint(&path, &mut a.wb, map);
                env.retain_xlsx(&format!("vm-shift-{mid}-{redo}"), &path);
                assert_eq!(
                    disk.sheet(0).value(if redo { 0 } else { 3 }, 0),
                    Value::Empty
                );
                assert_eq!(disk.sheet(0).value(0, 1), Value::Number(20.));
            }
        }
    }

    fn replicate<T: serde::Serialize + serde::de::DeserializeOwned>(patch: &T) -> T {
        serde_json::from_slice(&serde_json::to_vec(patch).unwrap()).unwrap()
    }

    #[test]
    fn sort_patch_moves_equal_error_rows_and_checks_native_identity() {
        use crate::test_env::FixtureSheets as _;
        let env = TestEnv::new("vm05-sort");
        let path = env.path("sort.xlsx");
        let mut w = vm05::source(&path, Seed::Rows);
        let mut after = w.clone();
        let rect = (0, 0, 2, 1);
        plan_sort_multi(w.sheet(0), 0, rect, &[SortKey::text(1, true)], false)
            .unwrap()
            .apply(after.fixture_sheet_mut(0));
        check_map(&after, SORT);
        let patch =
            replicate(&ConditionalPastePatch::between_reorder(&w, &after, 0, rect, false).unwrap());
        assert!(patch.wire_valid() && patch.matches(&w, true));
        let mut late = w.clone();
        late.fixture_sheet_mut(0)
            .rich_vm
            .insert(CellRef::new(2, 0), 1); // unswapped row, inside guard
        for (forward, ids) in [(true, SORT), (false, ORIGINAL), (true, SORT)] {
            assert!(patch.apply(&mut w, forward));
            let disk = checkpoint(&path, &mut w, ids);
            let keys = [0, 1, 2].map(|r| disk.sheet(0).value(r, 1));
            let expected = if forward {
                [10., 20., 30.]
            } else {
                [20., 10., 30.]
            };
            assert_eq!(keys, expected.map(Value::Number));
        }
        assert!(!patch.matches(&late, true), "only the image changed");
    }

    #[test]
    fn local_handles_cannot_cross_shift_sort_or_band_undo_receipts() {
        use crate::test_env::FixtureSheets as _;
        let env = TestEnv::new("vm05-no-ephemeral-patch");
        let w = vm05::source(&env.path("move.xlsx"), Seed::Rows);
        let op = CellShift::new((0, 0, 0, 0), sheetcore::cells::Shift::Vertical, true);
        let patch = CellShiftPatch::prepare(&w, 0, op).unwrap();
        assert!(patch.wire_valid());
        let mut dst = w.clone();
        for (i, key) in [(0, "before"), (1, "after")] {
            let mut v = serde_json::to_value(&patch).unwrap();
            let field = &mut v["vm"][i][key];
            assert_eq!(field.as_u64(), Some(1));
            *field = serde_json::json!(0x8000_0001u32);
            let bad: CellShiftPatch = serde_json::from_value(v).unwrap();
            assert!(!bad.wire_valid());
            assert!(!bad.apply_committed(&mut dst, true));
            check_map(&dst, ORIGINAL);
        }
        assert!(patch.apply(&mut dst, true));
        check_map(&dst, DOWN);

        let rect = (0, 0, 2, 1);
        let mut sorted = w.clone();
        plan_sort_multi(w.sheet(0), 0, rect, &[SortKey::text(1, true)], false)
            .unwrap()
            .apply(sorted.fixture_sheet_mut(0));
        let paste = ConditionalPastePatch::between_reorder(&w, &sorted, 0, rect, false).unwrap();
        let mut v = serde_json::to_value(&paste).unwrap();
        let field = &mut v["sheets"][0]["vm"][0]["after"];
        assert_eq!(field.as_u64(), Some(2));
        *field = serde_json::json!(0x8000_0002u32);
        let bad: ConditionalPastePatch = serde_json::from_value(v).unwrap();
        let mut dst = w.clone();
        assert!(!bad.wire_valid());
        assert!(!bad.apply_committed(&mut dst, true));
        check_map(&dst, ORIGINAL);
        assert!(paste.apply(&mut dst, true));
        check_map(&dst, SORT);

        let mut band = vm05::source(&env.path("bands.xlsx"), Seed::Band);
        let ranges = BandRowIntervals::from_rects(&[(1, 0, 1, 0), (3, 0, 3, 0)]);
        let patch = DeleteBandRowsPatch::prepare(&band, 0, ranges, "删除单元格").unwrap();
        assert!(patch.apply(&mut band, true));
        check_map(&band, BAND);
        let mut bad = patch.clone();
        assert_eq!(bad.removed_vm[0].2, 2);
        bad.removed_vm[0].2 = 0x8000_0002;
        assert!(!bad.wire_valid());
        assert!(!bad.apply_committed(&mut band, false));
        check_map(&band, BAND);
        assert!(patch.apply(&mut band, false));
        check_map(&band, ORIGINAL);
    }

    #[test]
    fn vertical_shift_patch_transports_bindings_through_unchanged_placeholders() {
        use crate::test_env::FixtureSheets as _;
        let env = TestEnv::new("vm05-shift");
        let path = env.path("shift.xlsx");
        let mut w = vm05::source(&path, Seed::Rows);
        let op = CellShift::new((0, 0, 0, 0), sheetcore::cells::Shift::Vertical, true);
        let request = replicate(&CellShiftPatch::prepare(&w, 0, op).unwrap());
        assert!(request.wire_valid());
        let patch = replicate(&request.canonical_forward(&w).unwrap());
        let mut late = w.clone();
        late.fixture_sheet_mut(0)
            .rich_vm
            .insert(CellRef::new(1, 0), 3);
        for (forward, ids) in [(true, DOWN), (false, ORIGINAL), (true, DOWN)] {
            assert!(patch.apply(&mut w, forward));
            let disk = checkpoint(&path, &mut w, ids);
            assert_eq!(
                disk.sheet(0).value(if forward { 0 } else { 3 }, 0),
                Value::Empty
            );
        }
        assert!(
            !patch.matches(&late, true),
            "moving ray changed before acceptance"
        );
    }

    fn check_band(mid: bool) {
        let env = TestEnv::new("vm05-bands");
        let path = env.path(&format!("bands-{mid}.xlsx"));
        let mut w = vm05::source(&path, Seed::Band);
        let bands = BandRowIntervals::from_rects(&[(1, 0, 1, 0), (3, 0, 3, 0)]);
        let patch = replicate(&DeleteBandRowsPatch::prepare(&w, 0, bands, "删除单元格").unwrap());
        assert!(patch.is_reversible() && patch.wire_valid());
        assert!(patch.apply(&mut w, true));
        check_map(&w, BAND);
        if mid {
            checkpoint(&path, &mut w, BAND);
        }
        let undone = patch.apply(&mut w, false);
        // Report both values even when the first (no mid-save) disk happens to look right.
        let state = |w: &Workbook| {
            (
                w.sheet(0).value(3, 0),
                w.sheet(0).rich_vm.get(&CellRef::new(1, 0)).copied(),
            )
        };
        let live = state(&w);
        xlsx::save_atomic_with_receipt(&path, &w)
            .unwrap()
            .adopt_document(&mut w, &path, true);
        let back = xlsx::load(&path).unwrap();
        assert!(
            undone && live == (Value::Number(88.), Some(2)) && state(&back) == live,
            "mid={mid}, memory={live:?}, disk={:?}",
            state(&back)
        );
        check_map(&back, ORIGINAL);
        assert_eq!(vm05::rgb(&path, &back, 0, 1, 0), vm05::rgb_for(1));
        assert!(patch.apply(&mut w, true));
        checkpoint(&path, &mut w, BAND);
    }

    #[test]
    fn deleted_bands_keep_native_image_in_memory_before_any_save() {
        check_band(false);
    }

    #[test]
    fn deleted_bands_restore_native_image_after_a_saved_deletion() {
        check_band(true);
    }

    #[test]
    fn shift_history_fails_closed_when_only_the_picture_changed() {
        use crate::test_env::FixtureSheets as _;
        let env = TestEnv::new("vm05-shift-conflict");
        env.sc("SC_AUTO_SHARE", "0");
        let path = env.path("changed.xlsx");
        let (_, mut a) = vm05::app(&path, Seed::Rows);
        a.shift_cells(true, false);
        check_map(&a.wb, DOWN);
        let before = a.undo.depth();
        let key = CellRef::new(1, 0);
        a.wb.fixture_sheet_mut(0).rich_vm.insert(key, 3);
        // Same literal at A2, newer binding. It must not be replaced on undo.
        a.do_undo(false);
        check_map(&a.wb, [0, 3, 2, 3]);
        assert_eq!(a.undo.depth(), before);
        a.wb.fixture_sheet_mut(0).rich_vm.insert(key, 1);
        a.do_undo(false);
        check_map(&a.wb, ORIGINAL);
    }

    #[test]
    fn removed_binding_mismatch_blocks_the_entire_band_not_only_the_picture() {
        use crate::test_env::FixtureSheets as _;
        let env = TestEnv::new("vm05-delete-baseline");
        let path = env.path("bands-before.xlsx");
        let mut w = vm05::source(&path, Seed::Band);
        let bands = BandRowIntervals::from_rects(&[(1, 0, 1, 0), (3, 0, 3, 0)]);
        let patch = replicate(&DeleteBandRowsPatch::prepare(&w, 0, bands, "删除单元格").unwrap());
        w.fixture_sheet_mut(0).rich_vm.insert(CellRef::new(1, 0), 3);
        assert!(!patch.matches(&w, true));
        assert!(patch.canonical_forward(&w).is_none());
        assert!(!patch.apply(&mut w, true));
        check_map(&w, [1, 3, 3, 0]);
        assert_eq!(w.sheet(0).value(3, 0), Value::Number(88.));
        check_map(&xlsx::load(&path).unwrap(), ORIGINAL);
    }

    #[test]
    fn sort_lww_does_not_replace_a_newer_local_literal_or_its_metadata() {
        use crate::test_env::FixtureSheets as _;
        let env = TestEnv::new("vm05-sort-lww");
        let path = env.path("lww.xlsx");
        let original = vm05::source(&path, Seed::Rows);
        let mut after = original.clone();
        let rect = (0, 0, 2, 1);
        plan_sort_multi(original.sheet(0), 0, rect, &[SortKey::text(1, true)], false)
            .unwrap()
            .apply(after.fixture_sheet_mut(0));
        let patch = replicate(
            &ConditionalPastePatch::between_reorder(&original, &after, 0, rect, false).unwrap(),
        );
        assert!(!patch.is_plain_cell_edit());
        // Metadata replay helper alone. A newer A1 remains local, every other
        // input already won its respective clock. Keep an equal placeholder at A1.
        let mut live = original.clone();
        live.fixture_sheet_mut(0)
            .rich_vm
            .insert(CellRef::new(0, 0), 3);
        patch.apply_metadata(&mut live, true, |si, r, c| (si, r, c) != (0, 0, 0));
        check_map(&live, [3, 1, 3, 0]);
    }
}
