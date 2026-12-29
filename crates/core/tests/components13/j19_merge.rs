use super::*;
use sheetcore::{
    merge_tables::*,
    sheet_split::{self, SplitControl},
};

fn check_shapes(p: &Path, tab: &str, text: &[&str]) {
    let draw = drawing(p, tab);
    let raw = xml(p, &draw);
    let doc = Document::parse(&raw).unwrap();
    let mut actual = doc
        .descendants()
        .filter(|n| n.has_tag_name((XDR, "sp")))
        .map(|shape| {
            one(
                shape.descendants().filter(|n| n.has_tag_name((A, "t"))),
                "shape text",
            )
            .text()
            .unwrap()
            .to_owned()
        })
        .collect::<Vec<_>>();
    actual.sort();
    assert_eq!(actual.iter().map(String::as_str).collect::<Vec<_>>(), text);
}

fn append(mode: &str, with_picture: bool) {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("Input.xlsx");
    let p = dir.path().join("Base.xlsx");
    let mut input = Workbook::new_blank();
    let sh = input.sheet_mut(0);
    sh.name = "Source".into();
    sh.set(0, 0, number(42.));
    sh.textboxes = vec![shape(2, "First"), shape(3, "Second")];
    sh.textboxes_dirty = true;
    let png = with_picture.then(|| add_image(sh));
    input.sheets.push(Sheet::new("Unselected"));
    input.sheet_mut(1).set(0, 0, number(997.));
    xlsx::save_atomic(&source, &input).unwrap();
    append_entry(
        &source,
        "xl/unused-test.xml",
        b"<private>unselected</private>",
    )
    .unwrap();
    let bytes = fs::read(&source).unwrap();
    check_shapes(&source, "Source", &["First", "Second"]);

    let mut w = Workbook::new_blank();
    w.sheet_mut(0).name = "Base".into();
    if mode == "existing" {
        let sh = w.sheet_mut(0);
        sh.set(0, 0, number(71.));
        sh.textboxes = vec![shape(2, "BaseOnly")];
        sh.textboxes_dirty = true;
    }
    if mode != "fresh" {
        xlsx::save_atomic(&p, &w).unwrap();
        w = checked_load(&p);
    }
    let ctl = SplitControl::default();
    let other = load_external_workbook(&source, &ctl).unwrap();
    assert!(!other.sheet(0).textboxes_dirty);
    let selected_sheet_ids = vec![other.sheet(0).identity()];
    let snap = MergeSnapshot {
        current_book: w.clone(),
        current_title: "Base.xlsx".into(),
        current_stem: "Base".into(),
        current_recalc: false,
        current_sheet_ids: vec![],
        external_books: vec![ExternalBookSnapshot {
            path: source.clone(),
            file_name: "Input.xlsx".into(),
            file_stem: "Input".into(),
            book: Arc::new(other),
            selected_sheet_ids,
        }],
    };
    let opts = MergeOptions {
        mode: MergeMode::CombineAsSheets,
        target: MergeTarget::CurrentWorkbook,
        sheet_name_prefix: true,
        ..Default::default()
    };
    let res = execute_on_snapshot(snap, &opts, &ctl, None).unwrap();
    let sheets = sheet_split::settle_sheets(res.sheets, &res.styles, &w.sheets, &mut w.styles);
    assert_eq!(sheets.len(), 1);
    let tx = WorkbookTx::execute(
        &mut w,
        TxIntent::from_sheet_tab(SheetTabIntent::AppendMany { sheets }),
        (0, 0, 0),
    )
    .unwrap();
    let mut stack = UndoStack::new();
    stack.push_tx(tx);
    assert_eq!(w.sheet(1).textboxes.len(), 2);
    for round in 0..2 {
        if round == 1 {
            stack.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
            save(&p, &mut w);
            assert_eq!(checked_load(&p).sheets.len(), 1);
            stack.redo_workbook(&mut w, |_, _, _, _| true).unwrap();
        }
        save(&p, &mut w);
        let back = checked_load(&p);
        assert_eq!(back.sheets.len(), 2);
        assert_eq!(back.sheet(1).name, "Input-Source");
        assert_eq!(back.sheet(1).value(0, 0), Value::Number(42.));
        assert_eq!(back.sheet(1).textboxes.len(), 2);
        check_shapes(&p, "Input-Source", &["First", "Second"]);
        if mode == "existing" {
            assert_eq!(back.sheet(0).value(0, 0), Value::Number(71.));
            check_shapes(&p, "Base", &["BaseOnly"]);
            assert_ne!(drawing(&p, "Base"), drawing(&p, "Input-Source"));
        }
        assert_eq!(back.sheet(1).pictures.len(), usize::from(with_picture));
        if let Some(data) = &png {
            check_image(&p, "Input-Source", data);
        }
        assert!(read_part_file(&p, "xl/unused-test.xml").is_none());
        assert_eq!(fs::read(&source).unwrap(), bytes);
    }
}

#[test]
fn merge_1683_existing_target_materializes_imported_shapes_with_and_without_a_picture() {
    append("existing", false);
    append("existing", true);
}

#[test]
fn merge_1683_first_save_and_resave_of_blank_target_have_the_same_shape_ownership() {
    append("fresh", false);
    append("saved-blank", false);
}
