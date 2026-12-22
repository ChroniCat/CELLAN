use sheetcore::{
    Cell, Sheet, Value, Workbook,
    formula::{FValue, eval_formula},
    wps_data::{self, text_cell},
};
use std::{collections::HashSet, io::Read, sync::Arc};

fn data(sheet: &mut Sheet, rows: &[&[&str]]) {
    for (r, row) in rows.iter().enumerate() {
        for (c, x) in row.iter().enumerate() {
            sheet.set(r as u32, c as u32, text_cell(*x));
        }
    }
}

fn split_by_column(sheet: &Sheet, col: u32, styles: &sheetcore::style::StyleTable) -> Vec<Sheet> {
    use sheetcore::sheet_split::*;
    let ctl = SplitControl::default();
    let request = SplitRequest {
        layout: detect_layout(sheet, (0, 0)).unwrap(),
        by: SplitBy::Columns(vec![SplitKey { col, part: DatePart::Value }]),
        blanks: BlankKeys::Separate,
        skip_totals: true,
        visible_only: false,
        keep_titles: true,
        keep_formulas: false,
        keep_footer: true,
    };
    let plan = plan_split(sheet, styles, Default::default(), &request, &ctl).unwrap();
    let all: Vec<usize> = (0..plan.groups.len()).collect();
    let parts = name_parts(&plan, &all, "", &sheet.name, &mut HashSet::new());
    build_sheets(sheet, &plan, &parts, &ctl).unwrap()
}

#[test]
fn combine_split_reconcile_and_index_keep_sources_and_report_duplicate_keys() {
    let mut first = Workbook::new_blank();
    first.sheets[0].name = "施工'一".into();
    data(
        &mut first.sheets[0],
        &[
            &["编号", "部门", "金额"],
            &["001", "采购", "35"],
            &["002", "采购", "0"],
        ],
    );
    let mut other = Workbook::new_blank();
    other.sheets[0].name = "年末".into();
    data(
        &mut other.sheets[0],
        &[
            &["金额", "编号", "部门"],
            &["36", "001", "采购"],
            &["42", "003", "研发/一"],
        ],
    );
    let mut styles = first.styles.clone();
    let total = wps_data::merge_tables(
        &[
            (
                "甲.xlsx",
                &first.sheets[0],
                &first.styles,
                first.date_system,
            ),
            (
                "乙.xlsx",
                &other.sheets[0],
                &other.styles,
                other.date_system,
            ),
        ],
        &mut styles,
        first.date_system,
    )
    .unwrap();
    assert_eq!(total.value(4, 1).display(), "年末");
    assert_eq!(total.value(4, 2).display(), "003");
    assert_eq!(total.value(4, 4).display(), "42");
    let parts = split_by_column(&total, 3, &styles);
    assert_eq!(parts.len(), 2);
    assert!(
        parts
            .iter()
            .any(|sh| sh.name == "研发_一" && sh.value(1, 2).display() == "003")
    );
    // 核对用同一个工作簿里的两张表；重复的编号单独列出，不影响其余记录。
    let mut pair = first.clone();
    pair.sheets.push(other.sheets[0].clone());
    let check = |pair: &Workbook| {
        use sheetcore::reconcile::{ReconcileRequest, plan_reconcile};
        let request = ReconcileRequest {
            layouts: [0, 1]
                .map(|i| sheetcore::sheet_split::detect_layout(&pair.sheets[i], (0, 0)).unwrap()),
            keys: vec![(0, 1)],
            columns: vec![(1, 2), (2, 0)],
            tolerance: 0.0,
        };
        plan_reconcile(pair, [0, 1], &request, &|| false).unwrap()
    };
    let plan = check(&pair);
    let report = &plan.reports[0];
    assert_eq!(
        (
            report.value(1, 0).display(),
            report.value(1, 2).display(),
            report.value(1, 3).display()
        ),
        ("001".into(), "35".into(), "36".into())
    );
    assert_ne!(report.style_of(1, 1), 0);
    let links = wps_data::directory(&first.sheets);
    assert_eq!(links.hyperlinks[&(1, 0)].location, "'施工''一'!A1");
    pair.sheets[1].set(2, 1, text_cell("001"));
    let plan = check(&pair);
    assert_eq!((plan.paired, plan.duplicate, plan.single), (0, [1, 2], [1, 0]));
}

#[test]
fn calendar_dates_and_elapsed_times_keep_their_meaning_across_workbook_epochs() {
    use sheetcore::model::DateSystem;
    let mut book = Workbook::new_blank();
    book.date_system = DateSystem::D1904;
    data(&mut book.sheets[0], &[&["交易日", "累计工时"]]);
    for (col, fmt, value) in [(0, "[$-0804]yyyy/mm/dd", 2.5), (1, "[h]:mm", 2.5)] {
        let id = book.styles.intern(sheetcore::style::CellStyle {
            format: fmt.into(),
            ..Default::default()
        });
        book.sheets[0].set(
            1,
            col,
            Cell {
                formula: None,
                value: Value::Number(value),
            },
        );
        book.sheets[0].set_style(1, col, id);
    }
    let mut styles = book.styles.clone();
    let total = wps_data::merge_tables(
        &[("来源", &book.sheets[0], &book.styles, book.date_system)],
        &mut styles,
        DateSystem::D1900,
    )
    .unwrap();
    assert_eq!(total.value(1, 2), Value::Number(1464.5));
    assert_eq!(total.value(1, 3), Value::Number(2.5));
}

#[test]
fn chinese_finance_and_identity_tools_validate_dates_and_keep_leading_zeroes() {
    let book = Workbook::new_blank();
    assert_eq!(
        eval_formula(&book, 0, "=NUMBERSTRING(2006,3)"),
        FValue::Text("二〇〇六".into())
    );
    assert_eq!(
        eval_formula(&book, 0, "=DATESTRING(DATE(2024,2,29))"),
        FValue::Text("二〇二四年二月二十九日".into())
    );
    assert_eq!(
        wps_data::resident_id("11010519491231002x").unwrap(),
        ("1949-12-31".into(), "女")
    );
    assert!(wps_data::resident_id("110105194912310021").is_err());
    assert!(wps_data::resident_id("110105990229001").is_err());
    assert_eq!(
        wps_data::mask("13800138000", true).as_deref(),
        Some("138****8000")
    );
    assert_eq!(
        wps_data::mask("0012 3456 7890 1234", false).as_deref(),
        Some("0012********1234")
    );
}

#[test]
fn wps_embedded_picture_package_and_image_formula_resolve_after_reopen_and_save_as() {
    use sheetcore::cell_images::{self, CellImage};
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("a.xlsx");
    let mut book = Workbook::new_blank();
    let image = CellImage {
        data: Arc::new(vec![0x89, 80, 78, 71, 1, 2, 3]),
        ext: "png".into(),
        alt: "合同 & 发票".into(),
        width: 150,
        height: 30,
    };
    book.cell_images.insert("ID_FIRST".into(), image.clone());
    book.sheets[0].set(0, 0, text_cell("ID_FIRST"));
    book.sheets[0].set(
        0,
        1,
        Cell {
            value: Value::Text(image.alt.clone().into()),
            formula: Some("_xlfn.DISPIMG(A1,1)".into()),
        },
    );
    book.sheets[0].set(1, 0, text_cell("https://example.invalid/a.png"));
    assert_eq!(
        eval_formula(&book, 0, "=_xlfn.DISPIMG(A1,1)"),
        FValue::Text(image.alt.clone().into())
    );
    assert_eq!(
        eval_formula(&book, 0, "=IMAGE(A2,\"图片说明\",3,80,400)"),
        FValue::Text("图片说明".into())
    );
    assert!(matches!(
        eval_formula(&book, 0, "=IMAGE(\"http://example.invalid/x.png\")"),
        FValue::Error(_)
    ));
    let spec = cell_images::resolve(&book, 0, 0, 1, "IMAGE(A2,\"图片说明\",3,80,400)").unwrap();
    assert_eq!(
        (spec.size, spec.width, spec.height),
        (3, Some(400.), Some(80.))
    );
    sheetcore::xlsx::save_atomic(&path, &book).unwrap();
    let mut restored = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(restored.cell_images.get("ID_FIRST"), Some(&image));
    let formula = restored.sheets[0]
        .get(0, 1)
        .unwrap()
        .formula
        .clone()
        .unwrap();
    assert_eq!(
        cell_images::resolve(&restored, 0, 0, 1, &formula)
            .unwrap()
            .source,
        "ID_FIRST"
    );
    let mut second = image.clone();
    second.alt = "附件二".into();
    restored.cell_images.insert("ID_SECOND".into(), second);
    let output = tmp.path().join("b.xlsx");
    sheetcore::xlsx::save_atomic(&output, &restored).unwrap();
    assert_eq!(sheetcore::xlsx::load(&output).unwrap().cell_images.len(), 2);
    let mut zip = zip::ZipArchive::new(std::fs::File::open(&output).unwrap()).unwrap();
    for (part, token) in [
        ("xl/_rels/workbook.xml.rels", "/cellImage"),
        (
            "[Content_Types].xml",
            "application/vnd.wps-officedocument.cellimage+xml",
        ),
        ("xl/cellimages.xml", "ID_SECOND"),
    ] {
        let mut xml = String::new();
        zip.by_name(part).unwrap().read_to_string(&mut xml).unwrap();
        assert!(xml.contains(token), "{part}");
    }
}

/// Resaved by WPS 12.1.0.29690. Personal properties and the local folder were removed.
#[test]
fn native_wps_cell_image_archive_reads_after_vendor_resave() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/wps-cell-image-resaved.xlsx");
    let wb = sheetcore::xlsx::load(&path).unwrap();
    let source =
        sheetcore::cell_images::resolve(&wb, 0, 0, 0, wb.sheets[0].formula_of(0, 0).unwrap())
            .unwrap()
            .source;
    let image = &wb.cell_images[&source];
    assert_eq!(
        (
            image.ext.as_str(),
            image.width,
            image.height,
            image.alt.as_str()
        ),
        ("png", 48, 26, "采购样图")
    );
    assert_eq!(&image.data[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(image.data.len(), 127);
}
