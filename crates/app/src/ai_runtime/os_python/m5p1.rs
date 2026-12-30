//! 脚本把 NaN 或无穷大写进工作簿时要报错，不能当成清空。
#![cfg(test)]
use super::tests::SimpleHost;
use super::*;
use crate::SheetApp;
use crate::ai_sandbox::host_ops::StagedWorkbookPatch;
use crate::test_env::TestEnv;
use sheetcore::model::{Cell, Value};

/// A1:A9 各 80，A10 合计 720，B1 是带公式的格。
fn book() -> Box<SheetApp> {
    let mut app = crate::document_tests::app();
    let sheet = app.wb.sheet_mut(0);
    for r in 0..9 {
        sheet.set(r, 0, Cell { value: Value::Number(80.0), formula: None });
    }
    sheet.set(9, 0, Cell { value: Value::Empty, formula: Some("SUM(A1:A9)".into()) });
    sheet.set(0, 1, Cell { value: Value::Empty, formula: Some("A1*2".into()) });
    sheetcore::formula::recalc_all_force(&mut app.wb);
    app
}

fn shown(app: &SheetApp) -> [Value; 3] {
    let sheet = app.wb.sheet(0);
    [sheet.value(0, 0), sheet.value(9, 0), sheet.value(0, 1)]
}

fn run(app: &mut SheetApp, code: &str) -> Option<CodeExecOutcome> {
    let backend = OsPythonBackend::new(OsPythonConfig::default());
    // 没装 Python 的机器跳过，与本文件其他真机用例一致。
    if !backend.is_available() {
        return None;
    }
    let host = SimpleHost::with(app.wb.clone());
    let req = CodeExecRequest {
        expected_revision: Some(host.current_revision().unwrap()),
        code: code.to_owned(),
        summary: "非有限数".to_owned(),
        backend: SandboxBackendKind::OsPython,
        mounts: Vec::new(),
        output_dir: None,
        slice: None,
        warm_session: false,
        allow_workbook_writes: true,
        allow_disk_exports: false,
        timeout_ms: Some(15_000),
        max_memory_bytes: Some(256 * 1024 * 1024),
    };
    let mut outcome = backend.execute(req, &host, &CancelToken::new(), &mut |_| {}).unwrap();
    if let Some(patch) = outcome.staged_patch.take() {
        let patch = patch.downcast::<StagedWorkbookPatch>().ok().expect("workbook patch");
        if !patch.is_empty() {
            patch.commit_to_app(app).unwrap();
            sheetcore::formula::recalc_all_force(&mut app.wb);
        }
    }
    Some(outcome)
}

const VALUES: &str = r#"
from decimal import Decimal
bad = [float('nan'), float('inf'), float('-inf'), Decimal('NaN'), Decimal('sNaN'),
       Decimal('Infinity'), Decimal('-Infinity'), Decimal('1e999')]
"#;

#[test]
fn m5p1_933_non_finite_numbers_are_refused_and_nothing_is_cleared() {
    let _env = TestEnv::new("m5p1-933-refused");
    let mut app = book();
    let before = shown(&app);
    assert_eq!(before, [Value::Number(80.0), Value::Number(720.0), Value::Number(160.0)]);
    // 脚本没有自己接住错误时整段失败，前面写的也不落地。
    for value in ["float('nan')", "float('inf')"] {
        let code = format!("wb_set_cell(3, 1, 7)\nwb_set_cell(1, 1, {value})");
        let Some(outcome) = run(&mut app, &code) else { return };
        assert_eq!((outcome.ok, shown(&app)), (false, before.clone()), "{value}");
        assert_eq!(app.undo.depth(), (0, 0));
    }
    let code = format!(
        "{VALUES}{}",
        r#"
refused = 0
kept = []
for v in bad:
    for attempt in (
        lambda: wb_set_cell(1, 1, v),
        lambda: wb_set_cell(1, 2, value=v, bold=True),
        lambda: wb_set_cells([{'row': 2, 'col': 1, 'value': 5}, {'row': 1, 'col': 1, 'value': v}]),
        lambda: wb_set_cells([{'cell': 'B1', 'value': v, 'bold': True}]),
    ):
        try:
            attempt()
            kept.append(repr(v))
        except ValueError as e:
            refused += 'NaN' in str(e)
{'refused': refused, 'kept': kept}
"#
    );
    let Some(outcome) = run(&mut app, &code) else { return };
    assert!(outcome.ok, "{:?}", outcome.error);
    assert_eq!(outcome.value, json!({"refused": 32, "kept": []}));
    assert_eq!(shown(&app), before);
    assert_eq!(app.wb.sheet(0).formula_of(0, 1), Some("A1*2"));
    assert_eq!(app.undo.depth(), (0, 0));
}

#[test]
fn m5p1_933_clearing_omitting_and_finite_numbers_keep_their_meaning() {
    let _env = TestEnv::new("m5p1-933-kept");
    let mut app = book();
    let code = r#"
from decimal import Decimal
wb_set_cell(1, 1, None)
wb_set_cell(2, 1, bold=True)
wb_set_cell(3, 1, 12.5)
wb_set_cells([
    {'cell': 'A4', 'value': Decimal('-4.25')},
    {'cell': 'A5', 'value': None},
    {'cell': 'A6', 'bold': True},
    {'cell': 'A7', 'value': 9},
])
"#;
    let Some(outcome) = run(&mut app, code) else { return };
    assert!(outcome.ok, "{:?}", outcome.error);
    let values: Vec<_> = (0..7).map(|r| app.wb.sheet(0).value(r, 0)).collect();
    assert_eq!(
        values,
        [
            Value::Empty,
            Value::Number(80.0),
            Value::Number(12.5),
            Value::Number(-4.25),
            Value::Empty,
            Value::Number(80.0),
            Value::Number(9.0),
        ]
    );
    assert_eq!(app.wb.sheet(0).value(9, 0), Value::Number(80.0 * 4.0 + 12.5 - 4.25 + 9.0));
    assert!(app.apply_undo(false));
    sheetcore::formula::recalc_all_force(&mut app.wb);
    assert_eq!(shown(&app), [Value::Number(80.0), Value::Number(720.0), Value::Number(160.0)]);
}
