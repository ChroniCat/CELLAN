//! Line breaks and tabs in names, comments and tooltips survive save and reopen.
//!
//! An XML parser turns a literal line break inside an attribute into a space, so these values must
//! be written as `_x000A_` (ST_Xstring attributes) or `&#10;` (every other attribute).
use sheetcore::cell_images::CellImage;
use sheetcore::hyperlinks::Hyperlink;
use sheetcore::pic::Picture;
use sheetcore::richtext::RichRun;
use sheetcore::scenarios::Scenario;
use sheetcore::sort_filter::Filter;
use sheetcore::table::Table;
use sheetcore::{xlsx, Cell, Value, Workbook};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

const PNG_1X1: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R', 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
    0, 0, 0, 0x1f, 0x15, 0xc4, 0x89, 0, 0, 0, 0x0d, b'I', b'D', b'A', b'T', 0x78, 0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0, 5, 0, 1, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
];

fn text(s: &str) -> Cell {
    Cell { value: Value::Text(s.into()), formula: None }
}

fn part(path: &Path, prefix: &str) -> String {
    let name = sheetcore::fixups::parts(path).into_iter().find(|p| p.starts_with(prefix)).unwrap();
    String::from_utf8(sheetcore::fixups::read_part(path, &name).unwrap()).unwrap()
}

fn header_table(headers: [&str; 2]) -> Workbook {
    let mut wb = Workbook::new_blank();
    let sheet = &mut wb.sheets[0];
    for (c, header) in headers.iter().enumerate() {
        sheet.set(0, c as u32, text(header));
        sheet.set(1, c as u32, Cell { value: Value::Number(1.0), formula: None });
    }
    sheet.tables.push(Table {
        name: "Data".into(),
        display: "Data".into(),
        range: (0, 0, 1, 1),
        columns: headers.iter().map(|h| h.to_string()).collect(),
        ..Table::default()
    });
    sheet.tables_dirty = true;
    wb
}

fn assert_headers_match(wb: &Workbook, headers: [&str; 2]) {
    let sheet = wb.sheet(0);
    assert_eq!(sheet.tables[0].columns, headers);
    for (c, column) in sheet.tables[0].columns.iter().enumerate() {
        assert_eq!(sheet.value(0, c as u32), Value::Text(column.as_str().into()), "header cell and column name differ");
    }
}

#[test]
fn table_headers_keep_line_breaks_through_new_and_repeated_saves() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("headers.xlsx");
    let headers = ["金额\n(元)", "数\t量"];
    let mut wb = header_table(headers);
    xlsx::save_atomic(&path, &wb).unwrap();
    let xml = part(&path, "xl/tables/");
    assert!(xml.contains("name=\"金额_x000A_(元)\"") && xml.contains("name=\"数_x0009_量\""), "{xml}");

    wb = xlsx::load(&path).unwrap();
    assert_headers_match(&wb, headers);

    // Saving over an existing package goes through the patch writer.
    let renamed = ["单价\n(元)", "数\t量"];
    wb.sheet_mut(0).set(0, 0, text(renamed[0]));
    wb.sheet_mut(0).tables[0].columns[0] = renamed[0].into();
    wb.sheet_mut(0).tables_dirty = true;
    xlsx::save_atomic(&path, &wb).unwrap();
    assert_headers_match(&xlsx::load(&path).unwrap(), renamed);
}

#[test]
fn scenario_text_keeps_line_breaks_through_new_and_repeated_saves() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scenarios.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
    let mut scenario = Scenario::new("乐观\n方案");
    scenario.comment = "第一行\n第二行\t备注".into();
    scenario.cells.push(((0, 0), "甲\n乙".into()));
    wb.sheets[0].scenarios.push(scenario.clone());
    wb.sheets[0].scenarios_dirty = true;
    xlsx::save_atomic(&path, &wb).unwrap();

    let mut wb = xlsx::load(&path).unwrap();
    let saved = &wb.sheets[0].scenarios[0];
    assert_eq!((&saved.name, &saved.comment, &saved.cells), (&scenario.name, &scenario.comment, &scenario.cells));

    // An existing record is edited in place.
    wb.sheets[0].scenarios[0].comment = "改过\n两行".into();
    wb.sheets[0].scenarios[0].cells[0].1 = "丙\n丁".into();
    wb.sheets[0].scenarios_dirty = true;
    xlsx::save_atomic(&path, &wb).unwrap();
    let saved = &xlsx::load(&path).unwrap().sheets[0].scenarios[0];
    assert_eq!((saved.comment.as_str(), saved.cells[0].1.as_str()), ("改过\n两行", "丙\n丁"));
}

#[test]
fn single_quoted_scenario_attributes_accept_line_breaks_and_quotes() {
    let xml = "<worksheet xmlns='http://schemas.openxmlformats.org/spreadsheetml/2006/main'><sheetData/>\
        <scenarios><scenario name='A' comment='旧'><inputCells r='A1' val='1'/></scenario></scenarios></worksheet>";
    let mut list = sheetcore::scenarios::parse(xml);
    list[0].comment = "it's\n\"两行\"".into();
    list[0].cells[0].1 = "'甲'\n乙".into();
    let saved = sheetcore::scenarios::parse(&sheetcore::scenarios::set_scenarios(xml, &list));
    assert_eq!((&saved[0].comment, &saved[0].cells), (&list[0].comment, &list[0].cells));
}

#[test]
fn tooltips_and_picture_text_keep_line_breaks_and_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("objects.xlsx");
    let value = "第一行\n第二行\t'A'&\"B\"";
    let mut wb = Workbook::new_blank();
    let sheet = &mut wb.sheets[0];
    sheet.set(0, 0, text("链接"));
    sheet.hyperlinks.insert(
        (0, 0),
        Hyperlink { target: "https://example.com/".into(), tooltip: value.into(), external: true, ..Default::default() },
    );
    sheet.hyperlinks_dirty = true;
    sheet.pictures.push(Picture {
        rect: (3, 3, 5, 5),
        part: sheetcore::pic_write::memory_part(PNG_1X1, "png"),
        data: Some(Arc::new(PNG_1X1.to_vec())),
        ext: "png".into(),
        name: value.into(),
        ..Default::default()
    });
    sheet.pictures_dirty = true;
    sheet.set(
        6,
        0,
        Cell { value: Value::Text("图".into()), formula: Some("=_xlfn.DISPIMG(\"ID_1\",1)".into()) },
    );
    wb.cell_images.insert(
        "ID_1".into(),
        CellImage { data: Arc::new(PNG_1X1.to_vec()), ext: "png".into(), alt: value.into(), width: 1, height: 1 },
    );
    xlsx::save_atomic(&path, &wb).unwrap();

    let wb = xlsx::load(&path).unwrap();
    assert_eq!(wb.sheets[0].hyperlinks[&(0, 0)].tooltip, value);
    assert_eq!(wb.sheets[0].pictures[0].name, value);
    assert_eq!(wb.cell_images["ID_1"].alt, value);
}

#[test]
fn filter_values_keep_line_breaks_and_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("filter.xlsx");
    let mut wb = Workbook::new_blank();
    let sheet = &mut wb.sheets[0];
    for (r, value) in ["名称", "甲\n乙", "丙\t丁"].iter().enumerate() {
        sheet.set(r as u32, 0, text(value));
    }
    let allowed: HashSet<String> = ["甲\n乙".to_string(), "丙\t丁".to_string()].into();
    sheet.filter = Some(Filter {
        range: (0, 0, 2, 0),
        allows: std::iter::once((0, allowed.clone())).collect(),
        ..Filter::default()
    });
    sheet.filter_dirty = true;
    xlsx::save_atomic(&path, &wb).unwrap();
    let wb = xlsx::load(&path).unwrap();
    assert_eq!(wb.sheets[0].filter.as_ref().unwrap().allows[&0], allowed);
}

#[test]
fn rich_text_matches_its_cell_after_new_and_repeated_saves() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rich.xlsx");
    let mut wb = Workbook::new_blank();
    // `_x0041_` is ordinary text here, and a reader must not turn it into "A".
    for value in ["第一行\n_x0041_ & <尾>\r", "改过\n_x000A_\t\"尾\""] {
        let runs = vec![RichRun { bold: true, ..RichRun::plain(value) }, RichRun::plain("普通")];
        let whole = format!("{value}普通");
        wb.sheet_mut(0).set(0, 0, text(&whole));
        wb.sheet_mut(0).rich.insert((0, 0), runs.clone());
        wb.sheet_mut(0).rich_dirty = true;
        xlsx::save_atomic(&path, &wb).unwrap();
        wb = xlsx::load(&path).unwrap();
        assert_eq!(wb.sheet(0).value(0, 0), Value::Text(whole.as_str().into()));
        assert_eq!(wb.sheet(0).rich.get(&(0, 0)), Some(&runs));
    }
}
