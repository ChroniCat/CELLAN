//! Regressions found when the 2.17.3 save fixes were reviewed again: what an edit copies from the
//! opened file must neither block the save nor get lost.
use sheetcore::dv::{DataValidation, DvKind};
use sheetcore::model::CellRef;
use sheetcore::notes::Note;
use sheetcore::table::Table;
use sheetcore::{Cell, Value, Workbook};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

fn text(t: &str) -> Cell {
    Cell { value: Value::Text(t.into()), formula: None }
}
fn num(n: f64) -> Cell {
    Cell { value: Value::Number(n), formula: None }
}
fn formula(f: &str) -> Cell {
    Cell { value: Value::Empty, formula: Some(f.into()) }
}
fn save(path: &Path, wb: &Workbook) {
    sheetcore::xlsx::save_atomic(path, wb).unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
}
fn load(path: &Path) -> Workbook {
    sheetcore::xlsx::load(path).unwrap()
}

type Parts = Vec<(String, String)>;

/// Every XML part of a package; these fixtures hold no binary parts.
fn parts(path: &Path) -> Parts {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
    (0..zip.len())
        .map(|i| {
            let mut entry = zip.by_index(i).unwrap();
            let mut body = Vec::new();
            entry.read_to_end(&mut body).unwrap();
            (entry.name().to_string(), String::from_utf8(body).unwrap())
        })
        .collect()
}
fn part<'a>(parts: &'a Parts, name: &str) -> &'a str {
    &parts.iter().find(|(n, _)| n == name).unwrap_or_else(|| panic!("missing {name}")).1
}
fn write_parts(path: &Path, parts: &Parts) {
    let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, body) in parts {
        zip.start_file(name.as_str(), zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
}
fn change(parts: &mut Parts, name: &str, from: &str, to: &str) {
    let body = &mut parts.iter_mut().find(|(n, _)| n == name).unwrap_or_else(|| panic!("missing {name}")).1;
    assert!(body.contains(from), "{name} has no {from}: {body}");
    *body = body.replacen(from, to, 1);
}

fn sales_table(style: &str) -> Table {
    Table {
        name: "销售".into(),
        display: "销售".into(),
        range: (0, 3, 4, 5),
        columns: vec!["地区".into(), "金额".into(), "税".into()],
        column_ids: vec![1, 2, 3],
        header_row: true,
        totals_row: true,
        style_name: style.into(),
        totals_fns: vec!["none".into(), "sum".into(), "custom".into()],
        ..Default::default()
    }
}

/// A sheet with one of each object, saved once.
fn plain_book(path: &Path) {
    let mut wb = Workbook::new_blank();
    let sheet = &mut wb.sheets[0];
    for (row, cells) in [["地区", "金额", "税"], ["甲", "10", "1"], ["乙", "20", "2"], ["丙", "30", "3"]].iter().enumerate() {
        for (col, value) in cells.iter().enumerate() {
            let cell = value.parse().map_or_else(|_| text(value), num);
            sheet.set(row as u32, col as u32 + 3, cell);
        }
    }
    sheet.set(0, 0, text("备注一"));
    sheet.set(1, 0, text("备注二"));
    sheet.set(4, 3, text("合计"));
    sheet.set(4, 4, formula("SUBTOTAL(109,销售[金额])"));
    sheet.set(4, 5, formula("SUM(销售[税])*2"));
    sheet.tables.push(sales_table("TableStyleMedium2"));
    sheet.tables_dirty = true;
    sheet.notes.insert(CellRef::new(0, 0), Note { r: 0, c: 0, text: "旧批注".into(), author: "a".into() });
    sheet.notes_dirty = true;
    sheet.dv.push(list_rule("\"是,否\""));
    sheet.dv_dirty = true;
    wb.sheets.push(sheetcore::model::Sheet::new("另一张"));
    wb.sheets[1].set(0, 0, text("第二张"));
    save(path, &wb);
}

fn list_rule(f1: &str) -> DataValidation {
    DataValidation { ranges: vec![(1, 8, 9, 8)], kind: DvKind::List, f1: f1.into(), show_error: true, show_dropdown: true, ..Default::default() }
}

#[test]
fn illegal_characters_already_in_the_file_never_block_a_save() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.xlsx");
    plain_book(&base);
    let mut poisoned = parts(&base);
    for sheet in ["xl/worksheets/sheet1.xml", "xl/worksheets/sheet2.xml"] {
        change(
            &mut poisoned,
            sheet,
            "</sheetData>",
            "<row r=\"40\"><c r=\"A40\" t=\"inlineStr\"><is><t>坏\u{1}字&#1;符&#x0B;</t></is></c><c r=\"B40\" t=\"str\"><f>\"x\u{2}\"</f><v>x\u{2}</v></c></row></sheetData>",
        );
    }
    change(&mut poisoned, "xl/sharedStrings.xml", "备注二", "备注\u{b}二&#x1F;");
    change(&mut poisoned, "xl/comments1.xml", "旧批注", "旧\u{3}批注");
    change(&mut poisoned, "xl/tables/table1.xml", "<table ", "<table comment=\"说明&#2;\" ");
    let source = dir.path().join("source.xlsx");
    write_parts(&source, &poisoned);

    type Edit = fn(&mut Workbook);
    let edits: [(&str, Edit); 17] = [
        ("cell", |wb| wb.sheets[0].set(2, 0, text("新"))),
        ("replace shared text", |wb| wb.sheets[0].set(1, 0, num(5.0))),
        ("many cells", |wb| (0..3000).for_each(|r| wb.sheets[0].set(50 + r, 1, num(f64::from(r))))),
        ("format", |wb| {
            let bold = wb.styles.intern(sheetcore::style::CellStyle { bold: true, ..Default::default() });
            wb.sheets[0].set_style(0, 0, bold);
        }),
        ("insert rows", |wb| wb.sheets[0].insert_rows(20, 2)),
        ("delete rows", |wb| wb.sheets[0].delete_rows(20, 2)),
        ("add sheet", |wb| {
            wb.sheets.push(sheetcore::model::Sheet::new("新表"));
            wb.sheets[2].set(0, 0, text("新"));
        }),
        ("remove sheet", |wb| {
            wb.sheets.remove(1);
        }),
        ("rename sheet", |wb| assert!(sheetcore::sheet_ops::rename_sheet(wb, 0, "改名"))),
        ("comment", |wb| {
            wb.sheets[0].notes.insert(CellRef::new(5, 0), Note { r: 5, c: 0, text: "新批注".into(), author: "a".into() });
            wb.sheets[0].notes_dirty = true;
        }),
        ("remove comments", |wb| {
            wb.sheets[0].notes.clear();
            wb.sheets[0].notes_dirty = true;
        }),
        ("validation", |wb| {
            wb.sheets[0].dv = vec![list_rule("\"甲,乙\"")];
            wb.sheets[0].dv_dirty = true;
        }),
        ("conditional format", |wb| {
            wb.sheets[0].cf.dxfs.push(Default::default());
            wb.sheets[0].cf.blocks.clear();
            wb.sheets[0].cf_dirty = true;
        }),
        ("link", |wb| {
            let link = sheetcore::hyperlinks::Hyperlink { location: "Sheet1!A1".into(), ..Default::default() };
            wb.sheets[0].hyperlinks.insert((6, 0), link);
            wb.sheets[0].hyperlinks_dirty = true;
        }),
        ("table", |wb| {
            wb.sheets[0].tables[0].style_name = "TableStyleMedium9".into();
            wb.sheets[0].tables_dirty = true;
        }),
        ("page and view", |wb| {
            wb.sheets[0].freeze = Some((1, 1));
            wb.sheets[0].freeze_dirty = true;
            wb.sheets[0].page.landscape = true;
            wb.sheets[0].page_dirty = true;
        }),
        ("merge", |wb| {
            wb.sheets[0].merges.push((10, 0, 10, 2));
            wb.sheets[0].merges_dirty = true;
        }),
    ];
    let mut failures = Vec::new();
    for (name, edit) in edits {
        let path = dir.path().join("edited.xlsx");
        std::fs::copy(&source, &path).unwrap();
        let mut wb = load(&path);
        edit(&mut wb);
        wb.dirty = true;
        // The second save copies from what the first one wrote.
        for round in 1..=2 {
            if let Err(e) = sheetcore::xlsx::save_atomic(&path, &wb) {
                failures.push(format!("{name}, save {round}: {e:#}"));
                break;
            }
            let back = load(&path);
            let found = back.sheets[0].cells_text_contains("坏字符");
            if !found {
                failures.push(format!("{name}, save {round}: the text next to the bad characters is gone"));
            }
            wb = back;
            wb.sheets[0].set(3, 0, num(f64::from(round)));
            wb.dirty = true;
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

trait HasText {
    fn cells_text_contains(&self, want: &str) -> bool;
}
impl HasText for sheetcore::model::Sheet {
    fn cells_text_contains(&self, want: &str) -> bool {
        (30..50).any(|r| matches!(self.value(r, 0), Value::Text(t) if t.as_ref() == want))
    }
}

fn header_picture_book(path: &Path, header_first: bool, merged: bool) {
    save(path, &Workbook::new_blank());
    let shell = |body: &str| {
        format!(r#"<xml xmlns:v="urn:schemas-microsoft-com:vml" xmlns:o="urn:schemas-microsoft-com:office:office" xmlns:x="urn:schemas-microsoft-com:office:excel">{body}</xml>"#)
    };
    let logo = r##"<v:shapetype id="_x0000_t75" coordsize="21600,21600" o:spt="75" path="m@4@5l@4@11@9@11@9@5xe"/><v:shape id="LH" o:spid="_x0000_s2049" type="#_x0000_t75" style="position:absolute;width:90pt;height:30pt"><v:imagedata o:relid="rId1" o:title="logo"/></v:shape>"##;
    let note = r##"<v:shapetype id="_x0000_t202" coordsize="21600,21600" o:spt="202" path="m,l,21600r21600,l21600,xe"/><v:shape id="_x0000_s1025" type="#_x0000_t202" style="position:absolute;visibility:hidden"><x:ClientData ObjectType="Note"><x:Row>0</x:Row><x:Column>0</x:Column></x:ClientData></v:shape>"##;
    let mut all = parts(path);
    all.retain(|(n, _)| n != "xl/worksheets/_rels/sheet1.xml.rels");
    let note_id = if merged { "rId1" } else { "rId2" };
    change(
        &mut all,
        "xl/worksheets/sheet1.xml",
        "</worksheet>",
        &format!(r#"<legacyDrawing xmlns:r="{REL}" r:id="{note_id}"/><legacyDrawingHF xmlns:r="{REL}" r:id="rId1"/></worksheet>"#),
    );
    change(
        &mut all,
        "[Content_Types].xml",
        "</Types>",
        r#"<Default Extension="vml" ContentType="application/vnd.openxmlformats-officedocument.vmlDrawing"/><Override PartName="/xl/comments1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.comments+xml"/></Types>"#,
    );
    let mut rels = vec![format!(r#"<Relationship Id="rId1" Type="{REL}/vmlDrawing" Target="../drawings/vmlDrawing1.vml"/>"#)];
    if merged {
        all.push(("xl/drawings/vmlDrawing1.vml".into(), shell(&format!("{logo}{note}"))));
    } else {
        rels.push(format!(r#"<Relationship Id="rId2" Type="{REL}/vmlDrawing" Target="../drawings/vmlDrawing2.vml"/>"#));
        all.push(("xl/drawings/vmlDrawing1.vml".into(), shell(logo)));
        all.push(("xl/drawings/vmlDrawing2.vml".into(), shell(note)));
    }
    if !header_first {
        rels.reverse();
    }
    rels.push(format!(r#"<Relationship Id="rId3" Type="{REL}/comments" Target="../comments1.xml"/>"#));
    all.push((
        "xl/worksheets/_rels/sheet1.xml.rels".into(),
        format!(r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{}</Relationships>"#, rels.concat()),
    ));
    all.push((
        "xl/comments1.xml".into(),
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><comments xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><authors><author>a</author></authors><commentList><comment ref="A1" authorId="0"><text><t>旧</t></text></comment></commentList></comments>"#.into(),
    ));
    write_parts(path, &all);
}

/// The drawing each legacy element of the sheet leads to: (comments, header picture).
fn legacy_drawings(path: &Path) -> (Option<String>, Option<String>) {
    let all = parts(path);
    let sheet = roxmltree::Document::parse(part(&all, "xl/worksheets/sheet1.xml")).unwrap();
    let rels = roxmltree::Document::parse(part(&all, "xl/worksheets/_rels/sheet1.xml.rels")).unwrap();
    let find = |tag: &str| {
        let node = sheet.root_element().children().find(|n| n.tag_name().name() == tag)?;
        let id = node.attribute((REL, "id")).unwrap();
        let rel = rels.root_element().children().find(|n| n.attribute("Id") == Some(id)).unwrap_or_else(|| panic!("{tag} points at missing {id}"));
        Some(part(&all, &rel.attribute("Target").unwrap().replace("../", "xl/")).to_string())
    };
    (find("legacyDrawing"), find("legacyDrawingHF"))
}

#[test]
fn editing_comments_keeps_the_header_picture_and_separates_merged_drawings() {
    let dir = tempfile::tempdir().unwrap();
    for (header_first, merged) in [(true, false), (false, false), (true, true)] {
        let case = format!("header first {header_first}, merged by an older version {merged}");
        let path = dir.path().join("header.xlsx");
        header_picture_book(&path, header_first, merged);
        let mut wb = load(&path);
        assert_eq!(wb.sheets[0].notes.len(), 1, "{case}");
        wb.sheets[0].notes.insert(CellRef::new(3, 3), Note { r: 3, c: 3, text: "新批注".into(), author: "a".into() });
        wb.sheets[0].set(5, 5, num(9.0));
        wb.sheets[0].notes_dirty = true;
        wb.dirty = true;
        save(&path, &wb);
        let (comments, header) = legacy_drawings(&path);
        let (comments, header) = (comments.expect(&case), header.expect(&case));
        assert!(header.contains("imagedata") && !header.contains("ClientData"), "{case}: {header}");
        assert_eq!(comments.matches("ObjectType=\"Note\"").count(), 2, "{case}: {comments}");
        assert!(!comments.contains("imagedata"), "{case}: {comments}");

        let mut wb = load(&path);
        assert_eq!(wb.sheets[0].notes.len(), 2, "{case}");
        wb.sheets[0].notes.clear();
        wb.sheets[0].notes_dirty = true;
        wb.dirty = true;
        save(&path, &wb);
        let (comments, header) = legacy_drawings(&path);
        assert!(comments.is_none(), "{case}: {comments:?}");
        assert!(header.expect(&case).contains("imagedata"), "{case}");
        assert!(load(&path).sheets[0].notes.is_empty(), "{case}");
    }
    // Clearing the comments of a merged file directly.
    let path = dir.path().join("clear.xlsx");
    header_picture_book(&path, true, true);
    let mut wb = load(&path);
    wb.sheets[0].notes.clear();
    wb.sheets[0].notes_dirty = true;
    wb.dirty = true;
    save(&path, &wb);
    let (comments, header) = legacy_drawings(&path);
    let header = header.unwrap();
    assert!(comments.is_none() && header.contains("imagedata") && !header.contains("ClientData"), "{header}");
}

/// `plain_book` with the table settings only Excel edits.
fn excel_table_book(path: &Path) -> String {
    plain_book(path);
    let mut all = parts(path);
    let name = all.iter().find(|(n, _)| n.starts_with("xl/tables/")).unwrap().0.clone();
    let id = {
        let doc = roxmltree::Document::parse(part(&all, &name)).unwrap();
        doc.root_element().attribute("id").unwrap().to_string()
    };
    let body = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><table xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main" id="{id}" name="销售" displayName="销售" ref="D1:F5" totalsRowCount="1" comment="季度表" headerRowDxfId="0"><autoFilter ref="D1:F4"/><sortState ref="D2:F4"><sortCondition descending="1" ref="E2:E4"/></sortState><tableColumns count="3"><tableColumn id="1" name="地区" totalsRowLabel="合计" dataDxfId="0"/><tableColumn id="2" name="金额" totalsRowFunction="sum"/><tableColumn id="3" name="税" totalsRowFunction="custom"><totalsRowFormula>SUM(销售[税])*2</totalsRowFormula></tableColumn></tableColumns><tableStyleInfo name="TableStyleMedium2" showFirstColumn="1" showLastColumn="1" showRowStripes="0" showColumnStripes="1"/><extLst><ext uri="{{504A1905-F514-4f6f-8877-14C23A59335A}}"><x14:table altText="替代文字"/></ext></extLst></table>"#
    );
    all.iter_mut().find(|(n, _)| *n == name).unwrap().1 = body;
    change(&mut all, "xl/styles.xml", "<dxfs", "<dxfsOld");
    let styles = &mut all.iter_mut().find(|(n, _)| n == "xl/styles.xml").unwrap().1;
    let start = styles.find("<dxfsOld").unwrap();
    let end = styles[start..].find("</dxfs>").map_or_else(
        || start + styles[start..].find("/>").unwrap() + 2,
        |at| start + at + "</dxfs>".len(),
    );
    styles.replace_range(start..end, r#"<dxfs count="1"><dxf><font><b/></font></dxf></dxfs>"#);
    write_parts(path, &all);
    name
}

fn table_xml(path: &Path, display: &str) -> String {
    let all = parts(path);
    all.iter()
        .find(|(n, b)| n.starts_with("xl/tables/") && b.contains(&format!("name=\"{display}\"")))
        .unwrap_or_else(|| panic!("no table {display}"))
        .1
        .clone()
}

#[test]
fn editing_a_table_keeps_the_settings_excel_stored_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("table.xlsx");
    type Edit = fn(&mut Workbook);
    let edits: [(&str, &str, Edit); 3] = [
        ("restyle", "销售", |wb| wb.sheets[0].tables[0].style_name = "TableStyleMedium9".into()),
        ("rename", "业绩", |wb| {
            wb.sheets[0].tables[0].name = "业绩".into();
            wb.sheets[0].tables[0].display = "业绩".into();
            wb.sheets[0].set(4, 4, formula("SUBTOTAL(109,业绩[金额])"));
            wb.sheets[0].set(4, 5, formula("SUM(业绩[税])*2"));
        }),
        // A different number of tables writes all of them again.
        ("second table", "销售", |wb| {
            wb.sheets[0].set(0, 10, text("编号"));
            wb.sheets[0].set(1, 10, num(1.0));
            wb.sheets[0].tables.push(Table {
                name: "表2".into(),
                display: "表2".into(),
                range: (0, 10, 1, 10),
                columns: vec!["编号".into()],
                column_ids: vec![1],
                header_row: true,
                ..Default::default()
            });
        }),
    ];
    for (case, name, edit) in edits {
        excel_table_book(&path);
        let mut wb = load(&path);
        edit(&mut wb);
        wb.sheets[0].tables_dirty = true;
        wb.dirty = true;
        save(&path, &wb);
        let xml = table_xml(&path, name);
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let root = doc.root_element();
        let node = |tag: &str| {
            root.descendants().find(|n| n.tag_name().name() == tag).unwrap_or_else(|| panic!("{case}: no {tag} in {xml}"))
        };
        assert_eq!(root.attribute("comment"), Some("季度表"), "{case}: {xml}");
        assert_eq!(root.attribute("headerRowDxfId"), Some("0"), "{case}: {xml}");
        assert_eq!(node("sortState").attribute("ref"), Some("D2:F4"), "{case}");
        assert_eq!(node("sortCondition").attribute("ref"), Some("E2:E4"), "{case}");
        assert_eq!(node("sortCondition").attribute("descending"), Some("1"), "{case}");
        let columns: Vec<_> = root.descendants().filter(|n| n.tag_name().name() == "tableColumn").collect();
        assert_eq!(columns[0].attribute("totalsRowLabel"), Some("合计"), "{case}: {xml}");
        assert_eq!(columns[0].attribute("dataDxfId"), Some("0"), "{case}: {xml}");
        assert_eq!(columns[1].attribute("totalsRowFunction"), Some("sum"), "{case}: {xml}");
        assert_eq!(columns[2].attribute("totalsRowFunction"), Some("custom"), "{case}: {xml}");
        let total = node("totalsRowFormula").text().unwrap();
        assert_eq!(total, format!("SUM({name}[税])*2"), "{case}: {xml}");
        let style = node("tableStyleInfo");
        let flags = ["showFirstColumn", "showLastColumn", "showRowStripes", "showColumnStripes"].map(|f| style.attribute(f).unwrap());
        assert_eq!(flags, ["1", "1", "0", "1"], "{case}: {xml}");
        assert!(xml.contains("替代文字"), "{case}: {xml}");
        // Children keep the order the schema asks for.
        let order: Vec<_> = root.children().filter(|n| n.is_element()).map(|n| n.tag_name().name()).collect();
        assert_eq!(order, ["autoFilter", "sortState", "tableColumns", "tableStyleInfo", "extLst"], "{case}");
    }

    // The label follows the cell, and a sort range follows rows added to the table.
    excel_table_book(&path);
    let mut wb = load(&path);
    wb.sheets[0].insert_rows(2, 1);
    wb.sheets[0].tables[0].range = (0, 3, 5, 5);
    wb.sheets[0].set(5, 3, text("总计\n金额"));
    wb.sheets[0].tables_dirty = true;
    wb.dirty = true;
    save(&path, &wb);
    let xml = table_xml(&path, "销售");
    assert!(xml.contains("totalsRowLabel=\"总计_x000A_金额\""), "{xml}");
    assert!(xml.contains("<sortState ref=\"D2:F5\">") && xml.contains("ref=\"E2:E5\""), "{xml}");
}

#[test]
fn a_table_whose_relationships_use_a_prefix_can_become_a_plain_range() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("prefixed.xlsx");
    plain_book(&path);
    let mut all = parts(&path);
    for (name, body) in &mut all {
        if name == "xl/worksheets/_rels/sheet1.xml.rels" {
            *body = body
                .replace("<Relationships xmlns=", "<r:Relationships xmlns:r=")
                .replace("</Relationships>", "</r:Relationships>")
                .replace("<Relationship ", "<r:Relationship ");
        } else if name == "[Content_Types].xml" {
            *body = body
                .replace("<Types xmlns=", "<ct:Types xmlns:ct=")
                .replace("</Types>", "</ct:Types>")
                .replace("<Default ", "<ct:Default ")
                .replace("<Override ", "<ct:Override ");
        }
    }
    write_parts(&path, &all);
    let mut wb = load(&path);
    assert_eq!(wb.sheets[0].tables.len(), 1);
    wb.sheets[0].tables.clear();
    wb.sheets[0].set(4, 4, num(60.0));
    wb.sheets[0].set(4, 5, num(12.0));
    wb.sheets[0].tables_dirty = true;
    wb.dirty = true;
    save(&path, &wb);
    let all = parts(&path);
    assert!(!all.iter().any(|(n, _)| n.starts_with("xl/tables/")), "the table part is still there");
    assert!(!part(&all, "[Content_Types].xml").contains("/xl/tables/"));
    assert!(!part(&all, "xl/worksheets/sheet1.xml").contains("tablePart "));
    assert!(load(&path).sheets[0].tables.is_empty());
}

fn accepts(wb: &Workbook, value: &str) -> bool {
    let rule = &wb.sheets[0].dv[0];
    let value = Value::Text(value.into());
    let one = sheetcore::dv::ListMembership::new(wb, 0, rule).contains(&value, 1, 8).unwrap();
    let all = sheetcore::dv::validate_wb(wb, 0, rule, &value, 1, 8, |_, _, _| sheetcore::formula::FValue::Empty);
    assert_eq!(one, all, "both checks agree on {value:?}");
    all
}

#[test]
fn list_choices_may_contain_quotes() {
    let dir = tempfile::tempdir().unwrap();
    // The same choices typed without quotes, with quotes, and as a formula.
    for f1 in [r#"12"管,16"管,乙"#, r#""12""管,16""管,乙""#, r#"="12""管,16""管,乙""#] {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].dv.push(list_rule(f1));
        wb.sheets[0].dv_dirty = true;
        for (stage, extension) in [("before saving", None), ("xlsx", Some("xlsx")), ("xls", Some("xls"))] {
            if let Some(extension) = extension {
                let path = dir.path().join(format!("quotes.{extension}"));
                save(&path, &wb);
                let back = load(&path);
                assert_eq!(back.sheets[0].dv[0].f1, r#""12""管,16""管,乙""#, "{f1} in {stage}");
                assert!(accepts(&back, "12\"管") && accepts(&back, "乙"), "{f1} in {stage}");
                assert!(!accepts(&back, "12\"\"管") && !accepts(&back, "12管"), "{f1} in {stage}");
                continue;
            }
            assert!(accepts(&wb, "12\"管") && accepts(&wb, "乙") && !accepts(&wb, "12\"\"管"), "{f1} {stage}");
        }
    }
    // A formula that joins texts is still not a list of choices.
    assert!(sheetcore::dv::inline_list_literal(r#"="甲"&"乙""#).is_none());
}

fn png(rgb: [u8; 3]) -> Arc<Vec<u8>> {
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend(kind);
        out.extend(data);
        let mut crc = flate2::Crc::new();
        crc.update(&out[start..]);
        out.extend(crc.sum().to_be_bytes());
    }
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    chunk(&mut out, b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&[0, rgb[0], rgb[1], rgb[2]]).unwrap();
    chunk(&mut out, b"IDAT", &encoder.finish().unwrap());
    chunk(&mut out, b"IEND", &[]);
    Arc::new(out)
}

fn picture(row: u32, data: Option<Arc<Vec<u8>>>) -> sheetcore::pic::Picture {
    sheetcore::pic::Picture { rect: (row, 0, row + 2, 2), part: "xl/media/image1.png".into(), data, ..Default::default() }
}

fn pdf_images(wb: &Workbook, path: PathBuf, whole_book: bool) -> usize {
    let font = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf");
    if whole_book {
        let pack = sheetcore::print::PdfFontPack {
            regular: sheetcore::pdf::Font::load(&font).unwrap(),
            bold: None,
            fallback: None,
            fallback_bold: None,
        };
        sheetcore::print::export_workbook_pdf_with_pack(wb, &path, pack, None).unwrap();
    } else {
        sheetcore::print::export_pdf(wb, 0, &path, &font).unwrap();
    }
    String::from_utf8_lossy(&std::fs::read(&path).unwrap()).matches("/Subtype /Image").count()
}

#[test]
fn pdf_tells_pictures_of_merged_books_apart() {
    let dir = tempfile::tempdir().unwrap();
    let (red, blue) = (png([240, 32, 32]), png([24, 64, 240]));
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, text("一"));
    wb.sheets[0].pictures.push(picture(1, Some(red.clone())));
    let saved = dir.path().join("red.xlsx");
    wb.sheets[0].pictures_dirty = true;
    save(&saved, &wb);

    // Two books each brought their own image1.png.
    let mut second = sheetcore::model::Sheet::new("二");
    second.set(0, 0, text("二"));
    second.pictures.push(picture(1, Some(blue.clone())));
    wb.sheets.push(second.clone());
    assert_eq!(pdf_images(&wb, dir.path().join("two.pdf"), true), 2);
    wb.sheets[0].pictures.push(picture(6, Some(blue.clone())));
    assert_eq!(pdf_images(&wb, dir.path().join("one-sheet.pdf"), false), 2);

    // One of them still sits in the opened file.
    let mut opened = load(&saved);
    let stored = &mut opened.sheets[0].pictures[0];
    assert!(stored.data.is_none(), "the picture is read on demand");
    second.pictures[0].part = stored.part.clone();
    opened.sheets.push(second);
    assert_eq!(pdf_images(&opened, dir.path().join("mixed.pdf"), true), 2);
    // The same picture under the same name is still stored once.
    opened.sheets[1].pictures[0].data = Some(Arc::new(red.to_vec()));
    assert_eq!(pdf_images(&opened, dir.path().join("same.pdf"), true), 1);
}
