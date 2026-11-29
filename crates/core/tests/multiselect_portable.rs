use sheetcore::{
    Cell, Sheet, Value, Workbook,
    dv::{self, DataValidation, DvKind},
};

fn entry(wb: &mut Workbook, row: u32, col: u32, text: &str) {
    wb.sheet_mut(0).set(
        row,
        col,
        Cell {
            value: Value::Text(text.into()),
            formula: None,
        },
    );
}

fn sample() -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Input's".into();
    wb.sheets.push(Sheet::new("Source"));
    for (r, c, s) in [
        (0, 0, "North"),
        (1, 0, "South"),
        (0, 1, "Red"),
        (1, 1, "One"),
    ] {
        entry(&mut wb, r, c, s);
    }
    for (r, c, s) in [
        (0, 0, "Red"),
        (1, 0, "Redish"),
        (2, 0, "red"),
        (3, 0, "*?"),
        (4, 0, r#"Part; A\B"#),
        (5, 0, "%p|"),
        (0, 1, "One"),
        (1, 1, "Two"),
        (2, 1, "Three"),
    ] {
        wb.sheet_mut(1).set(
            r,
            c,
            Cell {
                value: Value::Text(s.into()),
                formula: None,
            },
        );
    }
    wb.names = vec![
        ("North".into(), None, "'Source'!$A$1:$A$6".into()),
        ("South".into(), None, "'Source'!$B$1:$B$3".into()),
        (
            "Flex".into(),
            None,
            "OFFSET('Source'!$B$1,0,0,COUNTA('Source'!$B$1:$B$3),1)".into(),
        ),
    ];
    for (rect, source, multi) in [
        ((0, 1, 1, 1), "INDIRECT(A1)", true),
        ((0, 2, 0, 2), "\"A,B,C\"", true),
        ((0, 3, 0, 3), "North", true),
        ((0, 4, 0, 4), "\"First,Last\"", false),
        ((0, 5, 0, 5), "'Source'!$A$1:$B$1", true),
        ((0, 6, 0, 6), "'Source'!$A$1:$B$2", true),
        (
            (0, 7, 0, 7),
            "OFFSET('Source'!$B$1,0,0,COUNTA('Source'!$B$1:$B$3),1)",
            true,
        ),
    ] {
        wb.sheet_mut(0).dv.push(DataValidation {
            ranges: vec![rect],
            kind: DvKind::List,
            f1: source.into(),
            multi_select: multi,
            allow_blank: true,
            show_error: true,
            ..Default::default()
        });
    }
    wb.sheet_mut(1).dv.push(DataValidation {
        ranges: vec![(0, 3, 0, 3)],
        kind: DvKind::List,
        f1: "Flex".into(),
        multi_select: true,
        allow_blank: true,
        show_error: true,
        ..Default::default()
    });
    wb
}

#[test]
fn portable_copy_preserves_source_rules_and_other_cells() {
    let mut wb = sample();
    wb.calc_manual = true;
    let (copy, n) = dv::excel_multiselect_copy(&wb).unwrap();
    assert_eq!(n, 8);
    assert!(wb.calc_manual);
    assert!(!copy.calc_manual);
    assert_eq!(wb.sheets.len(), 2);
    assert_eq!(copy.sheets.len(), 3);
    assert!(copy.sheets[2].very_hidden);
    assert_eq!(wb.sheets[0].dv[0].f1, "INDIRECT(A1)");
    assert!(wb.sheets[0].dv[0].multi_select);
    assert_eq!(copy.sheets[0].dv[4], wb.sheets[0].dv[3]);
    assert!(copy.sheets[0].dv.iter().all(|v| !v.multi_select));
    assert_ne!(copy.sheets[0].dv[0].f1, copy.sheets[0].dv[1].f1);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Portable.xlsx");
    assert_eq!(
        sheetcore::excel_multiselect_file::export(&wb, &path).unwrap(),
        8
    );
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert!(reopened.sheets[2].very_hidden);
    assert!(!reopened.sheets[0].dv[0].multi_select);
    assert_eq!(reopened.sheets[0].value(0, 1), Value::Text("Red".into()));
    let choices = dv::list_items_wb(&reopened, 0, &reopened.sheets[0].dv[0], 0, 1).unwrap();
    assert!(choices.contains(&"Red; red".to_string()), "{choices:?}");
    assert!(!choices.contains(&"One".to_string()));
    let mut reader = dv::ListMembership::new(&reopened, 0, &reopened.sheets[0].dv[0]);
    assert_eq!(
        reader.contains(&Value::Text("Red; Redish".into()), 0, 1),
        Some(true)
    );
    assert!(!dv::validate_wb(
        &reopened,
        0,
        &reopened.sheets[0].dv[0],
        &Value::Text("Unknown".into()),
        0,
        1,
        |_, _, _| unreachable!()
    ));
}

#[test]
fn reject_whole_export_when_a_rule_cannot_be_preserved() {
    let mut wb = sample();
    wb.sheet_mut(0).dv[1].f1 = "UNSUPPORTED()".into();
    let error = format!("{:#}", dv::excel_multiselect_copy(&wb).unwrap_err());
    assert!(error.contains("C1"));
    wb.sheet_mut(0).dv[1].ranges = vec![(0, 0, 1_048_575, 0)];
    assert!(format!("{:#}", dv::excel_multiselect_copy(&wb).unwrap_err()).contains("65534"));
}

#[test]
fn native_list_capacity_is_preflighted_for_ranges() {
    let mut wb = Workbook::new_blank();
    for row in 0..32_767 {
        wb.sheet_mut(0).set(
            row,
            0,
            Cell {
                value: Value::Number(f64::from(row)),
                formula: None,
            },
        );
    }
    wb.sheet_mut(0).dv.push(DataValidation {
        ranges: vec![(0, 1, 0, 1)],
        kind: DvKind::List,
        f1: "$A$1:$A$32767".into(),
        multi_select: true,
        ..Default::default()
    });
    let err = dv::excel_multiselect_copy(&wb).err().unwrap();
    assert!(format!("{err:#}").contains("32766"));
}

#[cfg(windows)]
fn native_multiselect(provider: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Portable.xlsx");
    sheetcore::excel_multiselect_file::export(&sample(), &path).unwrap();
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/portable_multiselect_excel.ps1");
    let result = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-File"])
        .arg(script)
        .arg(&path)
        .arg(provider)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let returned = sheetcore::xlsx::load(&path).unwrap();
    let rule = dv::find(&returned.sheets[0].dv, 0, 1).unwrap();
    let choices = dv::list_items_wb(&returned, 0, rule, 0, 1).unwrap();
    assert!(choices.contains(&"New; Two".to_string()), "{choices:?}");
}

#[test]
#[ignore = "requires native Excel 2021 or newer"]
#[cfg(windows)]
fn excel_2021_portable_multiselect_toggles_and_reopens() {
    native_multiselect("Excel.Application")
}

#[test]
#[ignore = "requires desktop WPS Spreadsheets"]
#[cfg(windows)]
fn wps_portable_multiselect_toggles_and_reopens() {
    native_multiselect("Ket.Application")
}
