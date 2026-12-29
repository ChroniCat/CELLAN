use super::{
    CellRef, Path, TestEnv, Value, Workbook,
    vm05::{self, Seed},
    xlsx,
};

const ORIGINAL: [u32; 4] = [1, 2, 3, 0];
#[cfg(test)]
#[track_caller]
fn check_map(w: &Workbook, expected: [u32; 4]) {
    let sh = w.sheet(0);
    let actual = [0, 1, 2, 3].map(|r| sh.rich_vm.get(&CellRef::new(r, 0)).copied().unwrap_or(0));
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
#[cfg(test)]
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
#[cfg(test)]
fn copy_case(env: &TestEnv, mode: &str, row: u32, width: u32) {
    let path = env.path(&format!("{mode}-{row}-{width}.xlsx"));
    let (ctx, mut a) = vm05::app(&path, Seed::Rows);
    a.sel_end = (0, width - 1);
    let moved = matches!(mode, "cut" | "move");
    match mode {
        "drag" => a.copy_selection_by(i64::from(row), 0),
        "move" => a.move_selection_by(i64::from(row), 0),
        "copy" | "cut" => {
            a.clip_copy(moved, &ctx);
            assert_eq!(
                a.clipboard.clip.as_ref().unwrap().deferred.is_some(),
                width > 1024
            );
            let stamp = a.clipboard.clip_stamp.clone();
            a.sel = (row, 0);
            a.sel_end = a.sel;
            a.clip_paste(false, stamp);
        }
        _ => unreachable!(),
    }
    assert_eq!(a.undo.depth(), (1, 0), "{mode} {}", a.status);
    let mut changed = ORIGINAL;
    changed[row as usize] = 1;
    if moved {
        changed[0] = 0;
    }
    for (step, map) in [changed, ORIGINAL, changed].into_iter().enumerate() {
        if step > 0 {
            assert!(a.apply_undo(step == 2), "{}", a.status);
        }
        let disk = checkpoint(&path, &mut a.wb, map);
        let amount = if step != 1 {
            Value::Number(20.)
        } else if row == 1 {
            Value::Number(10.)
        } else {
            Value::Empty
        };
        assert_eq!(disk.sheet(0).value(row, 1), amount);
        let src = if moved && step != 1 {
            Value::Empty
        } else {
            Value::Number(20.)
        };
        assert_eq!(disk.sheet(0).value(0, 1), src);
        env.retain_xlsx(&format!("vm-local-{mode}-{row}-{width}-{step}"), &path);
    }
}

#[test]
fn clipboard_native_record_keeps_image_and_amount_across_the_deferred_boundary() {
    let env = TestEnv::new("vm05-copy");
    env.sc("SC_AUTO_SHARE", "0");
    copy_case(&env, "cut", 3, 2);
    for (r, n) in [(1, 2), (3, 2), (3, 1024), (3, 1025), (3, 1201)] {
        copy_case(&env, "copy", r, n);
    }
}

#[test]
fn ctrl_drag_native_record_replaces_the_binding_and_plain_move_retires_the_source() {
    let env = TestEnv::new("vm05-drag");
    env.sc("SC_AUTO_SHARE", "0");
    for (mode, r) in [("move", 3), ("drag", 1), ("drag", 3)] {
        copy_case(&env, mode, r, 2);
    }
}

#[test]
fn h14_detached_picture_stays_absent_after_structural_replay_save_and_duplicate() {
    use crate::test_env::FixtureSheets as _;
    use sheetcore::{
        Cell,
        structural::{Structural, apply_structural_wb},
        undo::{UndoStack, snapshot_structure},
    };
    let env = TestEnv::new("h14-vm-structural");
    env.sc("SC_AUTO_SHARE", "0");
    for detach in [false, true] {
        let path = env.path(&format!("structural-{detach}.xlsx"));
        let mut w = vm05::source(&path, Seed::Rows);
        let op = Structural::InsertRows { at: 1, n: 1 };
        let before = snapshot_structure(&w, 0, &op);
        apply_structural_wb(&mut w, 0, &op);
        let after = before.capture_after(&w);
        let mut history = UndoStack::new();
        history.push_structure("插入行", before, after, (0, 0, 0));
        checkpoint(&path, &mut w, [1, 0, 2, 3]);
        let error = Value::Error(sheetcore::formula::ErrKind::Value);
        if detach {
            // Two real writes detach the image and return the same error input.
            // Removing the binding must not be confused with a changed formula cache.
            let sh = w.fixture_sheet_mut(0);
            sh.set(2, 0, Cell { value: Value::Number(71.), formula: None });
            assert!(!sh.rich_vm.contains_key(&CellRef::new(2, 0)));
            sh.set(2, 0, Cell { value: error.clone(), formula: None });
        }
        let middle = if detach { 0 } else { 2 };
        let after = [1, 0, middle, 3];
        let prior = [1, middle, 3, 0];
        let disk = checkpoint(&path, &mut w, after);
        assert_eq!(disk.sheet(0).value(2, 0), error);
        assert!(history.undo_workbook(&mut w, |_, _, _, _| true).is_some());
        let disk = checkpoint(&path, &mut w, prior);
        assert_eq!(disk.sheet(0).value(1, 0), error);
        assert_eq!(disk.sheet(0).value(1, 1), Value::Number(10.));
        assert!(history.redo_workbook(&mut w, |_, _, _, _| true).is_some());
        checkpoint(&path, &mut w, after);
        assert!(sheetcore::sheet_ops::duplicate_sheet_in_workbook(&mut w, 0, 1, "Images copy"));
        assert_eq!(w.sheet(0).rich_vm, w.sheet(1).rich_vm);
        let both = checkpoint(&path, &mut w, after);
        assert_eq!(both.sheet(1).name, "Images copy");
        assert_eq!(both.sheet(0).rich_vm, both.sheet(1).rich_vm);
        assert_eq!(both.sheet(1).value(2, 0), error);
        assert_eq!(both.sheet(1).value(2, 1), Value::Number(10.));
        for (r, id) in after.into_iter().enumerate().filter(|(_, id)| *id != 0) {
            assert_eq!(vm05::rgb(&path, &both, 1, r as u32, 0), vm05::rgb_for(id as usize - 1));
        }
    }
}
