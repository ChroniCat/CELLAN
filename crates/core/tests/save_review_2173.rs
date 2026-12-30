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
            (entry.name().unwrap().into_owned(), String::from_utf8(body).unwrap())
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
        let root = sheet.root_element();
        let node = root.children().find(|n| n.tag_name().namespace() == root.tag_name().namespace() && n.tag_name().name() == tag)?;
        let id = node.attribute((REL, "id")).unwrap();
        let rel = rels.root_element().children().find(|n| n.attribute("Id") == Some(id)).unwrap_or_else(|| panic!("{tag} points at missing {id}"));
        Some(part(&all, &rel.attribute("Target").unwrap().replace("../", "xl/")).to_string())
    };
    (find("legacyDrawing"), find("legacyDrawingHF"))
}

fn verify_edited_drawings(path: &Path, append: bool) {
    let mut wb = load(path);
    assert_eq!(wb.sheets[0].notes.len(), 1);
    if append {
        wb.sheets[0].notes.insert(CellRef::new(3, 3), Note { r: 3, c: 3, text: "新批注".into(), author: "a".into() });
    } else {
        wb.sheets[0].notes.clear();
    }
    wb.sheets[0].notes_dirty = true;
    wb.dirty = true;
    save(path, &wb);
    let (comments, header) = legacy_drawings(path);
    let header = header.unwrap();
    assert!(header.contains("imagedata") && !header.contains("ClientData"));
    if append {
        let comments = comments.unwrap();
        assert_eq!(comments.matches("ObjectType=\"Note\"").count(), 2);
        assert!(!comments.contains("imagedata"));
    } else {
        assert!(comments.is_none());
    }
    assert_eq!(load(path).sheets[0].notes.len(), if append { 2 } else { 0 });
}

#[test]
fn extension_id_on_drawing_never_redirects_the_header_or_comment() {
    let dir = tempfile::tempdir().unwrap();
    for (header_first, merged) in [(true, false), (false, false), (true, true)] {
        for append in [false, true] {
            let path = dir.path().join("headers.xlsx");
            header_picture_book(&path, header_first, merged);
            let mut all = parts(&path);
            let sheet = "xl/worksheets/sheet1.xml";
            change(&mut all, sheet, "<legacyDrawing ", r#"<legacyDrawing xmlns:v="urn:vendor" v:id="fake-note" "#);
            change(&mut all, sheet, "<legacyDrawingHF ", r#"<legacyDrawingHF xmlns:v="urn:vendor" v:id="fake-hf" "#);
            change(&mut all, sheet, "</worksheet>", r#"<v:legacyDrawing xmlns:v="urn:vendor" v:id="extra"/></worksheet>"#);
            write_parts(&path, &all);
            verify_edited_drawings(&path, append);
            let after = parts(&path);
            let xml = part(&after, sheet);
            assert!(xml.contains("fake-hf") && xml.contains("v:legacyDrawing"));
            assert_eq!(xml.contains("fake-note"), append);
        }
    }
}

#[test]
fn note_updates_preserve_unrelated_relationship_types_and_their_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("custom-parts.xlsx");
    for append in [false, true] {
        header_picture_book(&path, true, false);
        let mut all = parts(&path);
        let rels = "xl/worksheets/_rels/sheet1.xml.rels";
        let names = ["Comments", "comments", "vmlDrawing", "threadedComment"];
        for (i, name) in names.iter().enumerate() {
            let xml = format!(r#"<Relationship Id="vendor{i}" Type="urn:vendor/{name}" Target="../customData/extra{i}.xml"/></Relationships>"#);
            change(&mut all, rels, "</Relationships>", &xml);
            all.push((format!("xl/customData/extra{i}.xml"), format!("<vendor>{i}</vendor>")));
        }
        write_parts(&path, &all);
        verify_edited_drawings(&path, append);
        let after = parts(&path);
        let doc = roxmltree::Document::parse(part(&after, rels)).unwrap();
        for (i, name) in names.iter().enumerate() {
            let id = format!("vendor{i}");
            let rel = doc.root_element().children().find(|n| n.attribute("Id") == Some(&id)).unwrap_or_else(|| panic!("missing {id}"));
            assert_eq!(rel.attribute("Type").unwrap(), format!("urn:vendor/{name}"));
            assert_eq!(rel.attribute("Target").unwrap(), format!("../customData/extra{i}.xml"));
            assert_eq!(part(&after, &format!("xl/customData/extra{i}.xml")), format!("<vendor>{i}</vendor>"));
        }
    }
}

#[test]
fn direct_note_update_does_not_consume_another_packages_raw_copy_queue() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("independent.xlsx");
    header_picture_book(&path, false, false);
    let name = load(&path).sheets[0].name.clone();
    let before = std::fs::read(&path).unwrap();
    sheetcore::patch::stage_raw_copy("xl/other.xml", "xl/copy.xml");
    let result = sheetcore::notes::clear_sheet_notes(&path, &name);
    let retained = sheetcore::patch::raw_pending();
    sheetcore::patch::clear_stage();
    assert!(retained, "unrelated pending copy was lost");
    assert!(result.is_err());
    assert!(std::fs::read(&path).unwrap() == before);
}

#[test]
fn direct_clear_rejects_ambiguous_note_binding_before_replacing_any_part() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ambiguous-note.xlsx");
    let mut wb = Workbook::new_blank();
    let sheet = &mut wb.sheets[0];
    let name = sheet.name.clone();
    sheet.notes.insert(CellRef::new(1, 1), Note { r: 1, c: 1, text: "保留".into(), author: "a".into() });
    sheet.notes_dirty = true;
    wb.dirty = true;
    save(&path, &wb);
    let mut all = parts(&path);
    assert!(!part(&all, "xl/worksheets/sheet1.xml").contains("legacyDrawingHF"));
    change(&mut all, "xl/worksheets/sheet1.xml", "<legacyDrawing ",
        r#"<legacyDrawing xmlns:q="http://purl.oclc.org/ooxml/officeDocument/relationships" q:id="other" "#);
    write_parts(&path, &all);
    let before = std::fs::read(&path).unwrap();
    let err = sheetcore::notes::clear_sheet_notes(&path, &name).unwrap_err();
    let unchanged = std::fs::read(&path).unwrap() == before;
    assert!(unchanged, "file changed after failed clear: {err:#}");
    assert_eq!(load(&path).sheets[0].notes.len(), 1);
}

#[test]
fn encoded_vml_relations_keep_header_pictures_for_both_edit_orders() {
    let dir = tempfile::tempdir().unwrap();
    for (header_first, merged) in [(true, false), (false, false), (true, true)] {
        for append in [true, false] {
            let path = dir.path().join("escaped-header.xlsx");
            header_picture_book(&path, header_first, merged);
            let mut all = parts(&path);
            let rels = all.iter_mut().find(|(n, _)| n == "xl/worksheets/_rels/sheet1.xml.rels").unwrap();
            rels.1 = rels.1.replace("/vmlDrawing\"", "/vmlDra&#119;ing\"");
            assert!(rels.1.contains("vmlDra&#119;ing"));
            rels.1 = rels.1.replace("drawings/vmlDrawing", "drawings/header");
            assert!(!rels.1.contains("/vmlDrawing"));
            for (name, _) in &mut all {
                *name = name.replace("drawings/vmlDrawing", "drawings/header");
            }
            write_parts(&path, &all);
            verify_edited_drawings(&path, append);
        }
    }
}

#[test]
fn direct_note_clear_keeps_original_and_unrelated_stage_on_rejection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("header.xlsx");
    let other = dir.path().join("second.xlsx");
    header_picture_book(&path, false, false);
    let name = load(&path).sheets[0].name.clone();
    let mut all = parts(&path);
    change(&mut all, "[Content_Types].xml", "</Types>", "</Malformed>");
    write_parts(&path, &all);
    let before = std::fs::read(&path).unwrap();
    assert!(sheetcore::notes::clear_sheet_notes(&path, &name).is_err());
    assert!(!sheetcore::patch::stage_active());
    assert!(std::fs::read(&path).unwrap() == before, "a malformed manifest must not leave a partial clear");

    header_picture_book(&path, true, false);
    let before = std::fs::read(&path).unwrap();
    sheetcore::patch::begin_stage_for(&other);
    sheetcore::patch::append_entry(&other, "xl/test.xml", b"<saved/>").unwrap();
    let result = sheetcore::notes::clear_sheet_notes(&path, &name);
    let staged = sheetcore::patch::staged_at(&other, "xl/test.xml");
    sheetcore::patch::clear_stage();
    assert!(result.is_err());
    assert_eq!(staged, Some(Some(b"<saved/>".to_vec())));
    assert!(std::fs::read(&path).unwrap() == before);
    sheetcore::notes::clear_sheet_notes(&path, &name).unwrap();
    let (comments, header) = legacy_drawings(&path);
    assert!(comments.is_none());
    assert!(header.unwrap().contains("imagedata"));
    assert!(load(&path).sheets[0].notes.is_empty());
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
            symbols: None,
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

#[test]
fn cell_ref_table_name_rewrites_all_formulas_and_roundtrips_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("table_t1.xlsx");

    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, text("名称"));
        sh.set(0, 1, text("金额"));
        sh.set(0, 2, text("税额"));
        sh.set(1, 0, text("苹果"));
        sh.set(1, 1, num(100.0));
        sh.set(1, 2, formula("T1[@金额]*0.1"));
        sh.set(2, 0, text("香蕉"));
        sh.set(2, 1, num(200.0));
        sh.set(2, 2, formula("T1[@金额]*0.1"));
        // Totals row at row 3
        sh.set(3, 0, text("总计"));
        sh.set(3, 1, formula("SUBTOTAL(109,T1[金额])"));
        sh.set(3, 2, formula("SUM(T1[税额])*2"));
        // Cell T1 (row 0, col 19) holds 7 to test mixed structured-ref + real cell T1 formula.
        sh.set(0, 19, num(7.0));
        // Formulas referencing T1 across fast-path, colon range, nested brackets, LET slow-path,
        // lowercase, mixed with cell T1, and quoted literal that must NOT be rewritten.
        sh.set(0, 4, formula("SUM(T1[金额])"));
        sh.set(1, 4, formula("SUM(T1[金额]:T1[税额])"));
        sh.set(2, 4, formula("SUM(T1[[#Data],[金额]])"));
        sh.set(3, 4, formula("SUM(T1[金额])+T1"));
        sh.set(4, 4, formula("LET(x,SUM(T1[金额]),x*2)"));
        sh.set(5, 4, formula("\"T1[金额]\""));
        sh.set(6, 4, formula("SUM(t1[金额])"));

        let mut calc_cols = std::collections::BTreeMap::new();
        calc_cols.insert("税额".to_string(), "T1[@金额]*0.1".to_string());
        sh.tables.push(Table {
            name: "T1".into(),
            display: "T1".into(),
            range: (0, 0, 3, 2),
            columns: vec!["名称".into(), "金额".into(), "税额".into()],
            column_ids: vec![1, 2, 3],
            header_row: true,
            totals_row: true,
            totals_fns: vec!["none".into(), "sum".into(), "custom".into()],
            calculated_columns: calc_cols,
            ..Default::default()
        });
        sh.tables_dirty = true;

        // Conditional formatting & data validation referencing T1[...]
        let dxf = sh.cf.dxfs.len();
        sh.cf.dxfs.push(sheetcore::cf::Dxf {
            fill: Some([255, 240, 200]),
            ..Default::default()
        });
        sh.cf.blocks.push(sheetcore::cf::CfBlock {
            ranges: vec![(0, 4, 0, 4)],
            rules: vec![sheetcore::cf::CfRule {
                priority: 1,
                stop: false,
                kind: sheetcore::cf::CfKind::Expr {
                    formula: "SUM(T1[金额])>10".into(),
                    dxf,
                },
            }],
            pivot: false,
        });
        sh.cf_dirty = true;
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(8, 0, 8, 0)],
            kind: sheetcore::dv::DvKind::List,
            f1: "T1[名称]".into(),
            ..Default::default()
        });
        sh.dv_dirty = true;
    }
    wb.names.push(("T1Total".into(), None, "SUM(T1[金额])".into()));
    wb.names_dirty = true;
    sheetcore::formula::recalc_all_force(&mut wb);
    save(&path, &wb);

    let all = parts(&path);
    let table_xml = all
        .iter()
        .find(|(n, _)| n == "xl/tables/table1.xml")
        .map(|(_, s)| s.as_str())
        .expect("table1.xml");
    let sheet_xml = all
        .iter()
        .find(|(n, _)| n == "xl/worksheets/sheet1.xml")
        .map(|(_, s)| s.as_str())
        .expect("sheet1.xml");
    let wb_xml = all
        .iter()
        .find(|(n, _)| n == "xl/workbook.xml")
        .map(|(_, s)| s.as_str())
        .expect("workbook.xml");

    assert!(table_xml.contains("displayName=\"T1_\""), "table1.xml: {table_xml}");
    assert!(
        table_xml.contains("<calculatedColumnFormula>T1_[@金额]*0.1</calculatedColumnFormula>"),
        "calculatedColumnFormula must rewrite T1 -> T1_: {table_xml}"
    );
    assert!(
        table_xml.contains("<totalsRowFormula>SUM(T1_[税额])*2</totalsRowFormula>"),
        "totalsRowFormula must rewrite T1 -> T1_: {table_xml}"
    );
    assert!(!table_xml.contains("T1["), "no raw T1[ in table1.xml: {table_xml}");

    for expected in [
        "SUM(T1_[金额])",
        "SUM(T1_[金额]:T1_[税额])",
        "SUM(T1_[[#Data],[金额]])",
        "SUM(T1_[金额])+T1<",
        "_xlfn.LET(_xlpm.x,SUM(T1_[金额]),_xlpm.x*2)",
        "<f>\"T1[金额]\"</f>",
        ">SUM(T1_[金额])&gt;10<",
        "<formula1>T1_[名称]</formula1>",
    ] {
        assert!(sheet_xml.contains(expected), "sheet1.xml missing {expected}: {sheet_xml}");
    }
    // Strip the single intentional quoted string literal `"T1[金额]"` (formula & cached value) and ensure zero raw `T1[` or `t1[` remain.
    let sheet_unquoted = sheet_xml
        .replace("<f>\"T1[金额]\"</f>", "")
        .replace("<v>T1[金额]</v>", "");
    assert!(
        !sheet_unquoted.contains("T1[") && !sheet_unquoted.contains("t1["),
        "sheet1.xml must have zero unrewritten T1[ references: {sheet_xml}"
    );
    assert!(
        wb_xml.contains("SUM(T1_[金额])") && !wb_xml.contains("T1["),
        "workbook.xml definedName must rewrite T1 -> T1_: {wb_xml}"
    );

    // Reload, recalculate, and verify every formula result matches.
    let mut reopened = load(&path);
    sheetcore::formula::recalc_all_force(&mut reopened);
    assert_eq!(reopened.sheets[0].value(0, 4), Value::Number(300.0));
    assert_eq!(reopened.sheets[0].value(1, 4), Value::Number(330.0));
    assert_eq!(reopened.sheets[0].value(2, 4), Value::Number(300.0));
    assert_eq!(reopened.sheets[0].value(3, 4), Value::Number(307.0));
    assert_eq!(reopened.sheets[0].value(4, 4), Value::Number(600.0));
    assert_eq!(reopened.sheets[0].value(5, 4), Value::Text("T1[金额]".into()));
    assert_eq!(reopened.sheets[0].value(6, 4), Value::Number(300.0));

    // Second save (after reload, where table has name="T1" and display="T1_"):
    // adding a formula that references `T1[金额]` must STILL be rewritten to `T1_[金额]`.
    reopened.sheets[0].set(7, 4, formula("SUM(T1[金额])+1"));
    reopened.dirty = true;
    save(&path, &reopened);
    let all2 = parts(&path);
    let sheet_xml2 = all2
        .iter()
        .find(|(n, _)| n == "xl/worksheets/sheet1.xml")
        .map(|(_, s)| s.as_str())
        .unwrap();
    assert!(sheet_xml2.contains("SUM(T1_[金额])+1"), "second save must rewrite T1 -> T1_: {sheet_xml2}");
    let sheet_unquoted2 = sheet_xml2
        .replace("<f>\"T1[金额]\"</f>", "")
        .replace("<v>T1[金额]</v>", "");
    assert!(!sheet_unquoted2.contains("T1["), "second save leaked raw T1[: {sheet_xml2}");

    // Collision + R1C1 case: workbook has `T1`, `T1_`, and `R1C1` tables simultaneously.
    let path_col = dir.path().join("table_t1_collision_r1c1.xlsx");
    let mut wb_col = Workbook::new_blank();
    {
        let sh = &mut wb_col.sheets[0];
        sh.set(0, 0, text("金额"));
        sh.set(1, 0, num(10.0));
        sh.set(0, 2, text("金额"));
        sh.set(1, 2, num(20.0));
        sh.set(0, 4, text("金额"));
        sh.set(1, 4, num(30.0));
        sh.set(0, 6, formula("SUM(T1[金额])+SUM(T1_[金额])"));
        sh.set(1, 6, formula("SUM(R1C1)+SUM(R1C1[金额])"));
        sh.tables.push(Table {
            name: "T1".into(),
            display: "T1".into(),
            range: (0, 0, 1, 0),
            columns: vec!["金额".into()],
            column_ids: vec![1],
            header_row: true,
            ..Default::default()
        });
        sh.tables.push(Table {
            name: "T1_".into(),
            display: "T1_".into(),
            range: (0, 2, 1, 2),
            columns: vec!["金额".into()],
            column_ids: vec![1],
            header_row: true,
            ..Default::default()
        });
        sh.tables.push(Table {
            name: "R1C1".into(),
            display: "R1C1".into(),
            range: (0, 4, 1, 4),
            columns: vec!["金额".into()],
            column_ids: vec![1],
            header_row: true,
            ..Default::default()
        });
        sh.tables_dirty = true;
    }
    sheetcore::formula::recalc_all_force(&mut wb_col);
    save(&path_col, &wb_col);
    let col_parts = parts(&path_col);
    let col_sheet = col_parts.iter().find(|(n, _)| n == "xl/worksheets/sheet1.xml").unwrap().1.as_str();
    let table_displays: Vec<&str> = col_parts
        .iter()
        .filter(|(n, _)| n.starts_with("xl/tables/table"))
        .map(|(_, s)| s.as_str())
        .collect();
    assert!(table_displays.iter().any(|x| x.contains("displayName=\"T1__\"")), "{table_displays:?}");
    assert!(table_displays.iter().any(|x| x.contains("displayName=\"T1_\"")), "{table_displays:?}");
    assert!(table_displays.iter().any(|x| x.contains("displayName=\"R1C1_\"")), "{table_displays:?}");
    assert!(
        col_sheet.contains("SUM(T1__[金额])+SUM(T1_[金额])"),
        "collision must map T1->T1__ while preserving T1_: {col_sheet}"
    );
    assert!(
        col_sheet.contains("SUM(R1C1_[])+SUM(R1C1_[金额])"),
        "R1C1 bare & structured refs must rewrite to R1C1_: {col_sheet}"
    );
    let mut reopened_col = load(&path_col);
    sheetcore::formula::recalc_all_force(&mut reopened_col);
    assert_eq!(reopened_col.sheets[0].value(0, 6), Value::Number(30.0));
    assert_eq!(reopened_col.sheets[0].value(1, 6), Value::Number(60.0));

    // Pre-existing third-party file on disk with invalid `displayName="T1"` + `<f>SUM(T1[金额])</f>`:
    // opening and saving after editing an unrelated cell must heal both table XML and untouched formula.
    let path_broken = dir.path().join("broken_t1.xlsx");
    {
        let mut raw_parts = parts(&path);
        for (name, body) in &mut raw_parts {
            if name == "xl/tables/table1.xml" {
                *body = body.replace("displayName=\"T1_\"", "displayName=\"T1\"");
            } else if name == "xl/worksheets/sheet1.xml" {
                *body = body.replace("SUM(T1_[金额])", "SUM(T1[金额])");
            }
        }
        let f = std::fs::File::create(&path_broken).unwrap();
        let mut z = zip::ZipWriter::new(f);
        let opt = zip::write::SimpleFileOptions::default();
        for (name, body) in &raw_parts {
            z.start_file(name, opt).unwrap();
            std::io::Write::write_all(&mut z, body.as_bytes()).unwrap();
        }
        z.finish().unwrap();
    }
    let mut wb_heal = load(&path_broken);
    wb_heal.sheets[0].set(10, 0, text("unrelated edit"));
    wb_heal.dirty = true;
    save(&path_broken, &wb_heal);
    let healed_parts = parts(&path_broken);
    let healed_table = healed_parts.iter().find(|(n, _)| n == "xl/tables/table1.xml").unwrap().1.as_str();
    let healed_sheet = healed_parts.iter().find(|(n, _)| n == "xl/worksheets/sheet1.xml").unwrap().1.as_str();
    assert!(healed_table.contains("displayName=\"T1_\""), "healed table1.xml: {healed_table}");
    let healed_unquoted = healed_sheet
        .replace("<f>\"T1[金额]\"</f>", "")
        .replace("<v>T1[金额]</v>", "");
    assert!(
        !healed_unquoted.contains("T1["),
        "healed sheet1.xml must rewrite untouched T1[ formulas: {healed_sheet}"
    );
}

#[cfg(test)]
mod m3x_e_sortstate {
    use super::*;

    #[test]
    fn m3x379_sort_condition_follows_the_table_column_id_on_permutation() {
        for moved in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("table.xlsx");
            excel_table_book(&p);
            let mut w = load(&p);
            if moved {
                sheetcore::structural::move_cols_wb(&mut w, 0, 4, 1, 3);
            } else {
                w.sheets[0].tables[0].style_name = "TableStyleMedium9".into();
            }
            let t = &w.sheets[0].tables[0];
            assert_eq!(t.column_ids, if moved { vec![2, 1, 3] } else { vec![1, 2, 3] });
            w.sheets[0].tables_dirty = true;
            w.dirty = true;
            save(&p, &w);
            let xml = table_xml(&p, "销售");
            let doc = roxmltree::Document::parse(&xml).unwrap();
            let n = doc
                .descendants()
                .find(|n| n.tag_name().name() == "sortCondition")
                .expect("keep prior column sort");
            assert_eq!(n.attribute("descending"), Some("1"));
            assert_eq!(n.attribute("ref"), Some(if moved { "D2:D4" } else { "E2:E4" }));
            assert!(xml.contains("替代文字"));
            assert!(xml.contains("季度表"));
        }
    }
}
