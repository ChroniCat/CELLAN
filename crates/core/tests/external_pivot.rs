use sheetcore::pivot_parse::external::{SourceKind, desktop_snapshot};
use sheetcore::{
    Workbook,
    structural::{Structural, apply_structural_wb},
    xlsx,
};
use std::{fs, path::Path};

fn external_fixture(dir: &Path) -> std::path::PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pivot-review/native-pivot-controls.xlsx");
    let path = dir.join("external.xlsx");
    fs::copy(source, &path).unwrap();
    sheetcore::patch::rewrite_zip_where(
        &path,
        |part| part == "xl/pivotCache/pivotCacheDefinition1.xml",
        |_, bytes| {
            let xml = String::from_utf8(bytes).unwrap();
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let pos = doc
                .root_element()
                .children()
                .find(|n| n.has_tag_name("cacheSource"))
                .unwrap()
                .range();
            let mut out = xml.clone();
            out.replace_range(pos, r#"<cacheSource type="external" connectionId="96"/>"#);
            out.into_bytes()
        },
    )
    .unwrap();
    path
}

#[test]
fn open_preserves_external_cache_and_maps_structural_moves_on_save() {
    let d = tempfile::tempdir().unwrap();
    let path = external_fixture(d.path());
    let mut wb = xlsx::load(&path).unwrap();
    let p = &wb.external_pivots[0];
    assert_eq!(p.name, "SalesPivot");
    assert_eq!(p.rect, (4, 1, 8, 5));
    assert_eq!(p.cache.kind, SourceKind::Relational);
    assert!(!p.cache.fields.is_empty());
    let slicer = p.controls.iter().find(|c| !c.timeline).unwrap();
    assert_eq!(
        slicer.members,
        vec![
            ("East".into(), "East".into()),
            ("West".into(), "West".into())
        ]
    );
    assert_eq!(slicer.selected, vec!["East", "West"]);
    assert!(p.contains(wb.sheets[0].identity(), (6, 2)));
    assert!(wb.pivots.is_empty());
    let op = Structural::InsertRows { at: 0, n: 4 };
    let before = sheetcore::undo::snapshot_structure(&wb, 0, &op);
    apply_structural_wb(&mut wb, 0, &op);
    let after = before.capture_after(&wb);
    let mut undo = sheetcore::undo::UndoStack::new();
    undo.push_structure(op.label(), before, after, (0, 0, 0));
    assert_eq!(wb.external_pivots[0].rect, (8, 1, 12, 5));
    let out = d.path().join("moved.xlsx");
    xlsx::save_atomic(&out, &wb).unwrap();
    assert_eq!(
        xlsx::load(&out).unwrap().external_pivots[0].rect,
        (8, 1, 12, 5)
    );
    undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(wb.external_pivots[0].rect, (4, 1, 8, 5));
    undo.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(wb.external_pivots[0].rect, (8, 1, 12, 5));
}

#[test]
fn desktop_result_uses_current_edits_and_keeps_original_file() {
    let d = tempfile::tempdir().unwrap();
    let path = external_fixture(d.path());
    let original = fs::read(&path).unwrap();
    let mut wb = xlsx::load(&path).unwrap();
    wb.sheets[0].set(
        21,
        0,
        sheetcore::Cell {
            value: sheetcore::Value::text("new draft"),
            formula: None,
        },
    );
    wb.dirty = true;
    let copy: Workbook = desktop_snapshot(&wb, |source, result, _| {
        let temp = xlsx::load(source)?;
        assert_eq!(temp.sheets[0].value(21, 0).display(), "new draft");
        assert_eq!(temp.external_pivots.len(), 1);
        fs::copy(source, result)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(copy.sheets[0].value(21, 0).display(), "new draft");
    assert!(copy.path.is_none() && copy.base_package.is_some() && copy.dirty);
    assert_eq!(original, fs::read(&path).unwrap());
}

#[test]
fn write_excel365_acceptance_workbook() {
    use sheetcore::{Cell, Value};
    let dir = tempfile::tempdir().unwrap();
    let destination = std::env::var_os("CELLAN_TEST_365_FIXTURE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| dir.path().join("analysis.xlsx"));
    assert!(!destination.exists(), "choose a new fixture filename");
    let mut wb = Workbook::new_blank();
    for (i, (a, b, c)) in [
        ("A", "X", 10.),
        ("A", "Y", 20.),
        ("B", "X", 30.),
        ("B", "Y", 40.),
    ]
    .into_iter()
    .enumerate()
    {
        for (j, value) in [Value::text(a), Value::text(b), Value::Number(c)]
            .into_iter()
            .enumerate()
        {
            wb.sheets[0].set(
                i as u32,
                j as u32,
                Cell {
                    value,
                    formula: None,
                },
            );
        }
    }
    for (r, f) in [
        (0, "=GROUPBY(A1:A4,C1:C4,SUM,0,0)"),
        (5, "=PIVOTBY(A1:A4,B1:B4,C1:C4,SUM,0,0,,0)"),
    ] {
        wb.sheets[0].set(
            r,
            4,
            Cell {
                formula: Some(f.into()),
                value: Value::Empty,
            },
        );
    }
    if std::env::var("CELLAN_TEST_365_IMAGE").as_deref() == Ok("1") {
        let formula = r#"=IMAGE("https://www.python.org/static/apple-touch-icon-144x144-precomposed.png","Public PNG")"#;
        wb.sheets[0].set(
            11,
            4,
            Cell {
                formula: Some(formula.into()),
                value: Value::Empty,
            },
        );
    }
    sheetcore::formula::recalc_all(&mut wb);
    assert_eq!(wb.sheets[0].value(0, 5), Value::Number(30.));
    assert_eq!(wb.sheets[0].value(6, 5), Value::Number(10.));
    xlsx::save_atomic(&destination, &wb).unwrap();
}

#[test]
fn getpivotdata_uses_external_cache_axis_positions_and_reads_the_live_visible_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = external_fixture(dir.path());
    let mut wb = xlsx::load(&path).unwrap();
    let formulas = [
        r#"=GETPIVOTDATA("Sales",B5)"#,
        r#"=GETPIVOTDATA("Sales",B5,"Region","East","Year",2024)"#,
        r#"=GETPIVOTDATA("Sales",B5,"Region","Missing")"#,
    ];
    for (i, f) in formulas.iter().enumerate() {
        wb.sheets[0].set(
            i as u32,
            9,
            sheetcore::Cell {
                value: sheetcore::Value::Empty,
                formula: Some((*f).into()),
            },
        );
    }
    sheetcore::formula::recalc_all(&mut wb);
    assert_eq!(wb.sheets[0].value(0, 9), wb.sheets[0].value(8, 5));
    assert_eq!(wb.sheets[0].value(1, 9), wb.sheets[0].value(6, 2));
    assert_eq!(wb.sheets[0].value(2, 9).display(), "#REF!");
    wb.sheets[0].set(
        6,
        2,
        sheetcore::Cell {
            value: sheetcore::Value::Number(127.),
            formula: None,
        },
    );
    sheetcore::formula::recalc_all(&mut wb);
    assert_eq!(wb.sheets[0].value(1, 9), sheetcore::Value::Number(127.));
}
