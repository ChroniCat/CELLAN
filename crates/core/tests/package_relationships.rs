//! Every writer that adds a relationship works on any legal spelling of the `.rels` part: a
//! prefixed root, single quotes, a byte order mark, UTF-16, or a root without children.
use sheetcore::audit::{generate_keypair, AuditAuthor, AuditLog};
use sheetcore::external::{write_sources_from, Kind, Source};
use sheetcore::notes::{write_sheet_threaded_comments, ThreadEntry, ThreadedComment};
use sheetcore::{fixups, vba, xlsx, Cell, Value, Workbook};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const NS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const BOOK: &str = "xl/_rels/workbook.xml.rels";
const ROOT: &str = "_rels/.rels";
const SHEET: &str = "xl/worksheets/_rels/sheet1.xml.rels";
const TYPES: &str = "[Content_Types].xml";

#[derive(Clone, Copy, Debug)]
enum Spelling {
    Plain,
    Prefixed,
    SingleQuotes,
    ByteOrderMark,
    Utf16,
}
const SPELLINGS: [Spelling; 5] =
    [Spelling::Plain, Spelling::Prefixed, Spelling::SingleQuotes, Spelling::ByteOrderMark, Spelling::Utf16];

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Rel {
    id: String,
    kind: String,
    target: String,
    external: bool,
}

fn decode(bytes: &[u8]) -> String {
    match bytes {
        [0xff, 0xfe, rest @ ..] => {
            String::from_utf16(&rest.chunks(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect::<Vec<_>>()).unwrap()
        }
        [0xef, 0xbb, 0xbf, rest @ ..] => String::from_utf8(rest.to_vec()).unwrap(),
        _ => String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

/// The relationships a conforming reader sees. Ids must be unique.
fn rels(path: &Path, part: &str) -> Vec<Rel> {
    let xml = decode(&fixups::read_part(path, part).unwrap_or_else(|| panic!("{part} missing")));
    let doc = roxmltree::Document::parse(&xml).unwrap_or_else(|e| panic!("{part}: {e}\n{xml}"));
    assert!(doc.root_element().has_tag_name((NS, "Relationships")));
    let mut out: Vec<_> = doc
        .root_element()
        .children()
        .filter(|n| n.is_element())
        .map(|n| {
            assert!(n.has_tag_name((NS, "Relationship")), "wrong namespace: {xml}");
            Rel {
                id: n.attribute("Id").unwrap().into(),
                kind: n.attribute("Type").unwrap().rsplit('/').next().unwrap().into(),
                target: n.attribute("Target").unwrap().into(),
                external: n.attribute("TargetMode") == Some("External"),
            }
        })
        .collect();
    out.sort();
    assert!(out.windows(2).all(|w| w[0].id != w[1].id), "duplicate id: {out:?}");
    out
}

fn respell(path: &Path, part: &str, how: Spelling) {
    let xml = decode(&fixups::read_part(path, part).unwrap());
    let body = match how {
        Spelling::Plain => return,
        Spelling::Prefixed => xml
            .replace("<Relationship ", "<p:Relationship ")
            .replace("<Relationships xmlns=", "<p:Relationships xmlns:p=")
            .replace("</Relationships>", "</p:Relationships>")
            .into_bytes(),
        Spelling::SingleQuotes => xml.replace('"', "'").into_bytes(),
        Spelling::ByteOrderMark => format!("\u{feff}{xml}").into_bytes(),
        Spelling::Utf16 => {
            let xml = xml.replace("UTF-8", "UTF-16");
            [0xff, 0xfe].into_iter().chain(xml.encode_utf16().flat_map(u16::to_le_bytes)).collect()
        }
    };
    fixups::write_parts(path, &[(part.into(), body)]).unwrap();
}

fn book(dir: &tempfile::TempDir, name: &str) -> (PathBuf, Workbook) {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(1.0), formula: None });
    let path = dir.path().join(format!("{name}.xlsx"));
    xlsx::save(&path, &wb).unwrap();
    (path, wb)
}

/// Runs `add` on every spelling of `part` and expects exactly one more relationship, of `kind`.
fn adds_one(part: &str, kind: &str, target: &str, add: impl Fn(&Path, &mut Workbook)) {
    let dir = tempfile::tempdir().unwrap();
    for how in SPELLINGS {
        let (path, mut wb) = book(&dir, &format!("{how:?}"));
        respell(&path, part, how);
        let before = rels(&path, part);
        add(&path, &mut wb);
        let after = rels(&path, part);
        let added: Vec<_> = after.iter().filter(|r| !before.contains(r)).collect();
        assert_eq!(after.len(), before.len() + 1, "{how:?}: {after:?}");
        assert_eq!((added[0].kind.as_str(), added[0].target.as_str()), (kind, target), "{how:?}");
        add(&path, &mut wb);
        assert_eq!(rels(&path, part), after, "{how:?}: adding twice");
    }
}

#[test]
fn restored_macros_are_always_linked() {
    adds_one(BOOK, "vbaProject", "vbaProject.bin", |path, _| vba::restore_vba(path, b"vba").unwrap());
}

#[test]
fn shared_strings_are_always_linked() {
    adds_one(BOOK, "sharedStrings", "sharedStrings.xml", |path, _| {
        if fixups::read_part(path, "xl/sharedStrings.xml").is_none() {
            let body = br#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"/>"#;
            fixups::write_parts(path, &[("xl/sharedStrings.xml".into(), body.to_vec())]).unwrap();
        }
        fixups::ensure_shared_strings_rel(path).unwrap();
    });
}

#[test]
fn data_sources_are_always_linked() {
    adds_one(ROOT, "custom-properties", "docProps/custom.xml", |path, _| {
        let source = Source {
            name: "_sc_src_1".into(),
            kind: Kind::Csv { path: "C:/a.csv".into(), delim: ',', header: true },
            at: (0, 0),
            target_sheet: None,
            rows: 1,
            cols: 1,
            csv_opts: None,
        };
        write_sources_from(path, &[source], None).unwrap();
    });
}

fn audited(wb: &mut Workbook) {
    if wb.audit.log.is_none() {
        let key = generate_keypair().unwrap();
        let author = AuditAuthor {
            display_name: "a".into(),
            pubkey_hex: key.pubkey_hex.clone(),
            ..Default::default()
        };
        wb.audit.log = Some(Arc::new(AuditLog::enable(wb, author, &key, 1).unwrap()));
    }
}

#[test]
fn audit_parts_are_always_linked_and_removed() {
    for (part, kind, target) in [
        (BOOK, "customXml", "../customXml/cellanAudit.xml"),
        (ROOT, "custom-properties", "docProps/custom.xml"),
    ] {
        adds_one(part, kind, target, |path, wb| {
            audited(wb);
            sheetcore::audit::sync_package_audit(path, wb).unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        for how in SPELLINGS {
            let (path, mut wb) = book(&dir, &format!("{how:?}"));
            let before = rels(&path, part);
            audited(&mut wb);
            sheetcore::audit::sync_package_audit(&path, &wb).unwrap();
            respell(&path, part, how);
            wb.audit.log = None;
            wb.audit.strip_on_save = true;
            sheetcore::audit::sync_package_audit(&path, &wb).unwrap();
            assert_eq!(rels(&path, part), before, "{how:?}: a clean copy must not point at removed parts");
        }
    }
}

#[test]
fn comment_authors_are_always_linked() {
    adds_one(BOOK, "person", "persons/person.xml", |path, _| {
        let entry = ThreadEntry {
            id: "{00000000-0000-4000-8000-000000000001}".into(),
            author: "a".into(),
            timestamp: "2026-01-01T00:00:00.00".into(),
            text: "t".into(),
        };
        let thread = ThreadedComment { r: 0, c: 0, resolved: false, entries: vec![entry] };
        let threads = HashMap::from([(sheetcore::model::CellRef::new(0, 0), thread)]);
        write_sheet_threaded_comments(path, "Sheet1", &threads).unwrap();
    });
}

fn attach(path: &Path) {
    sheetcore::qtable::attach_csv(path, "Sheet1", (0, 0), 1, 1, Path::new("C:/a.csv"), true, ',').unwrap();
}

#[test]
fn query_tables_are_always_linked() {
    adds_one(BOOK, "connections", "connections.xml", |path, _| attach(path));
    let dir = tempfile::tempdir().unwrap();
    let link = r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="http://a/?b=1&amp;c=2" TargetMode="External"/>"#;
    for how in SPELLINGS {
        for (children, count) in [(link, 2), ("", 1)] {
            let (path, _) = book(&dir, &format!("{how:?}{count}"));
            let xml = format!(r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="{NS}">{children}</Relationships>"#);
            let xml = if count == 1 { xml.replace("></Relationships>", "/>") } else { xml };
            fixups::write_parts(&path, &[(SHEET.into(), xml.into_bytes())]).unwrap();
            respell(&path, SHEET, how);
            attach(&path);
            let after = rels(&path, SHEET);
            assert_eq!(after.len(), count, "{how:?}: {after:?}");
            assert!(after.iter().any(|r| r.kind == "queryTable" && r.target == "../queryTables/queryTable1.xml"));
            assert_eq!(after.iter().any(|r| r.external && r.target == "http://a/?b=1&c=2"), count == 2);
        }
    }
}

/// Opening and saving through the ordinary path, with every relationship part respelled at once.
#[test]
fn workbooks_with_unusual_relationship_parts_survive_an_edited_save() {
    let dir = tempfile::tempdir().unwrap();
    for how in SPELLINGS {
        let (path, _) = book(&dir, &format!("{how:?}"));
        for part in [BOOK, ROOT] {
            respell(&path, part, how);
        }
        let mut wb = xlsx::load(&path).unwrap_or_else(|e| panic!("{how:?}: {e:#}"));
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(1.0), "{how:?}");
        wb.sheets[0].set(1, 0, Cell { value: Value::Text("b".into()), formula: None });
        audited(&mut wb);
        xlsx::save_atomic(&path, &wb).unwrap_or_else(|e| panic!("{how:?}: {e:#}"));
        assert!(rels(&path, BOOK).iter().any(|r| r.kind == "customXml"), "{how:?}");
        assert!(rels(&path, ROOT).iter().any(|r| r.kind == "custom-properties"), "{how:?}");
        let types = decode(&fixups::read_part(&path, TYPES).unwrap());
        assert_eq!(types.matches("/customXml/cellanAudit.xml").count(), 1, "{how:?}");
        let back = xlsx::load(&path).unwrap();
        assert_eq!(back.sheets[0].value(1, 0), Value::Text("b".into()), "{how:?}");
        assert!(back.audit.log.is_some(), "{how:?}");
    }
}

/// A bare `&` in a web address makes the part illegal XML. Such files still open with their
/// comments, and still save with an audit log.
#[test]
fn a_damaged_relationship_part_hides_nothing_and_blocks_no_save() {
    let dir = tempfile::tempdir().unwrap();
    for part in [SHEET, ROOT] {
        let (path, mut wb) = book(&dir, &part.replace('/', "_"));
        let note = sheetcore::notes::Note { r: 0, c: 0, text: "核对".into(), author: "a".into() };
        wb.sheets[0].notes.insert(sheetcore::model::CellRef::new(0, 0), note);
        xlsx::save_atomic(&path, &wb).unwrap();
        let link = r#"<Relationship Id="rId99" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink" Target="http://a/?b=1&c=2" TargetMode="External"/></Relationships>"#;
        let xml = decode(&fixups::read_part(&path, part).unwrap()).replace("</Relationships>", link);
        fixups::write_parts(&path, &[(part.into(), xml.into_bytes())]).unwrap();
        let mut wb = xlsx::load(&path).unwrap();
        assert_eq!(wb.sheets[0].notes.len(), 1, "{part}");
        wb.sheets[0].set(1, 0, Cell { value: Value::Number(2.0), formula: None });
        audited(&mut wb);
        xlsx::save_atomic(&path, &wb).unwrap_or_else(|e| panic!("{part}: {e:#}"));
        let back = xlsx::load(&path).unwrap();
        assert_eq!((back.sheets[0].value(1, 0), back.sheets[0].notes.len()), (Value::Number(2.0), 1), "{part}");
    }
}
