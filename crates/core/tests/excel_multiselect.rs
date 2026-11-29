use sheetcore::{
    Cell, Value, Workbook,
    dv::{DataValidation, DvKind},
};
use std::{io::Read, path::Path};
fn fixture(path: &Path) {
    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    sh.name = "Options'2026".into();
    for (row, col, label) in [
        (0, 3, "Red"),
        (1, 3, "Blue"),
        (2, 3, "Part; A"),
        (1, 0, "Red"),
    ] {
        sh.set(
            row,
            col,
            Cell {
                value: Value::Text(label.into()),
                formula: None,
            },
        );
    }
    let mut rule = DataValidation {
        kind: DvKind::List,
        ranges: vec![(1, 0, 7, 0)],
        f1: "$D$1:$D$3".into(),
        allow_blank: true,
        multi_select: true,
        ..Default::default()
    };
    sh.dv.push(rule.clone());
    rule.multi_select = false;
    rule.ranges = vec![(1, 1, 7, 1)];
    sh.dv.push(rule);
    sh.set(
        0,
        5,
        Cell {
            value: Value::Text("D1:D3".into()),
            formula: None,
        },
    );
    sh.dv.push(DataValidation {
        kind: DvKind::List,
        ranges: vec![(1, 4, 1, 4), (3, 6, 3, 6)],
        f1: "INDIRECT($F$1)".into(),
        multi_select: true,
        allow_blank: true,
        ..Default::default()
    });
    sh.dv_dirty = true;
    wb.names.push((
        "_CELLAN_MultiSelect_1".into(),
        Some(0),
        "'Options''2026'!$B$2:$B$8".into(),
    ));
    wb.names_dirty = true;
    sheetcore::xlsx::save_atomic(path, &wb).unwrap();
}
fn archive_xml(path: &Path, part: &str) -> String {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    let mut text = String::new();
    archive
        .by_name(part)
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    text
}

#[test]
fn excel_multiselect_hidden_names_survive_stripped_extensions_and_clear_when_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("scopes.xlsx");
    fixture(&file);
    let xml = archive_xml(&file, "xl/workbook.xml");
    let count_names = |xml: &str| {
        let doc = roxmltree::Document::parse(xml).unwrap();
        let (mut visible, mut hidden) = (0, 0);
        for name in doc.descendants().filter(|n| {
            n.is_element()
                && n.tag_name().name() == "definedName"
                && n.attribute("name")
                    .is_some_and(|s| s.starts_with("_CELLAN_MultiSelect"))
        }) {
            if matches!(name.attribute("hidden"), Some("true" | "1")) {
                hidden += 1;
            } else {
                visible += 1;
            }
        }
        (visible, hidden)
    };
    assert_eq!(count_names(&xml), (1, 3));
    assert!(xml.contains("_CELLAN_MultiSelect_2") && xml.contains("$A$2:$A$8"));
    let page = "xl/worksheets/sheet1.xml";
    let normalized = archive_xml(&file, page).replace("cln:multiSelect=\"1\"", "cln:other=\"1\"");
    sheetcore::patch::append_entries(&file, &[(page.into(), normalized.into_bytes())]).unwrap();
    let mut wb = sheetcore::xlsx::load(&file).unwrap();
    assert!(
        wb.names
            .iter()
            .any(|(n, si, _)| n == "_CELLAN_MultiSelect_1" && *si == Some(0))
    );
    assert!(
        sheetcore::dv::find(&wb.sheets[0].dv, 1, 0)
            .unwrap()
            .multi_select
    );
    assert!(
        !sheetcore::dv::find(&wb.sheets[0].dv, 1, 1)
            .unwrap()
            .multi_select
    );
    for rule in &mut wb.sheets[0].dv {
        rule.multi_select = false;
    }
    wb.sheets[0].dv_dirty = true;
    let after = dir.path().join("disabled.xlsx");
    sheetcore::xlsx::save_atomic(&after, &wb).unwrap();
    assert_eq!(count_names(&archive_xml(&after, "xl/workbook.xml")), (1, 0));
}

#[cfg(windows)]
#[test]
#[ignore = "uses installed desktop Excel in a private test instance, without registering an add-in"]
fn native_excel_multiselect_events_and_undo_roundtrip_into_cellan() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("cellan.xlsx");
    fixture(&file);
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/excel-multiselect/verify.ps1");
    let result = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(script)
        .arg("-OutputDirectory")
        .arg(dir.path())
        .arg("-InputWorkbook")
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{} {}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let output = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|p| p.path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("multi-")
        })
        .unwrap();
    let wb = sheetcore::xlsx::load(&output).unwrap();
    assert_eq!(wb.sheet(0).value(1, 0).display(), "Red; Blue; Part\\; A");
    assert!(
        sheetcore::dv::find(&wb.sheet(0).dv, 1, 0)
            .unwrap()
            .multi_select
    );
    assert!(
        !sheetcore::dv::find(&wb.sheet(0).dv, 1, 1)
            .unwrap()
            .multi_select
    );
}
