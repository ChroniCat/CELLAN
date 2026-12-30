#![cfg(test)]

// The Excel COM smoke test runs separately on a Windows machine with Office.
// Pin the guards and its two independently runnable cases in ordinary CI.
const ADDIN: &str = include_str!("../../../tools/excel-multiselect/CellanExcelMultiSelect.cs");
const SMOKE: &str = include_str!("../../../tools/excel-multiselect/verify-m5p2d.ps1");

fn method(name: &str) -> &str {
    ADDIN
        .split_once(name)
        .unwrap()
        .1
        .split("private ")
        .next()
        .unwrap()
}

#[test]
fn m5p2d_180_excel_rejects_overflow_before_writing_and_keeps_prior_undo() {
    let changed = method("void Changed(");
    let (reject, _) = changed.split_once("Write(target,previousValue,").unwrap();
    let (_, guard) = reject.split_once("if(!FitsLiteral(encoded))").unwrap();
    assert!(guard.contains("SetValue(target,previousValue)"));
    assert!(guard.contains("Capture(target)"));
    assert!(guard.contains("return;"));
    assert!(!guard.contains("history."));
    assert!(ADDIN.contains("CellLimit=32767"));
    assert!(SMOKE.contains("install.ps1 -BuildOnly"));
    assert!(SMOKE.contains("$Case -eq 180"));
    assert!(SMOKE.contains("Exact boundary restore truncated"));
    assert!(SMOKE.contains("Rejected append lost selections or warning"));
    assert!(SMOKE.contains("Full literal undo failed"));
    assert!(SMOKE.contains("Recovery view truncated original"));
    assert!(SMOKE.contains("Recovery leaked to another workbook"));
    assert!(method("void Picker(").contains("RecoveryText(pending.Original)"));
    assert!(method("void BookClosing(").contains("recoveries.RemoveAll"));
}

#[test]
fn m5p2d_181_excel_checks_formula_before_picker_after_confirmation_and_before_write() {
    let picker = method("void Picker(");
    let (before, after) = picker.split_once("f.ShowDialog()").unwrap();
    assert!(before.contains("cell.HasFormula"));
    assert!(
        after
            .split_once("Write(cell,")
            .unwrap()
            .0
            .contains("cell.HasFormula")
    );
    let write = method("void Write(");
    assert!(
        write
            .split_once("SetValue(target,text)")
            .unwrap()
            .0
            .contains("target.HasFormula")
    );
    assert!(SMOKE.contains("install.ps1 -BuildOnly"));
    assert!(SMOKE.contains("$Case -eq 181"));
    assert!(SMOKE.contains("Ribbon must protect the original formula"));
    assert!(SMOKE.contains("Double-click must protect the original formula"));
}
