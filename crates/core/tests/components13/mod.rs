//! Child of tests/xlsx_save_baseline.rs. These small fixture readers deliberately
//! do not call the product's sheet, relationship, drawing or SST resolvers.
use super::{
    NS, add_validation, append_entry, number, put_note, read_part_file, report_seed, save, xml,
};
use roxmltree::{Document, Node};
use sheetcore::{
    Cell, Sheet, Value, Workbook,
    fixups::parts,
    pic::Picture,
    textbox::{ShapeKind, TextBox},
    tx::{SheetTabIntent, TxIntent, WorkbookTx},
    undo::UndoStack,
    xlsx,
};
use std::{fs, path::Path, sync::Arc};

mod extension;
mod j09;
mod j19_merge;
mod j19_pivot;
mod j19_restore;
mod j24;

const WB: &str = "xl/workbook.xml";
const CT: &str = "[Content_Types].xml";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const PKG: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const TYPES: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
const XDR: &str = "http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing";
const A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const MC: &str = "http://schemas.openxmlformats.org/markup-compatibility/2006";

fn attr<'a, 'i>(node: Node<'a, 'i>, name: &str) -> Option<&'a str> {
    node.attributes()
        .find(|a| a.namespace().is_none() && a.name() == name)
        .map(|a| a.value())
}

fn one<T>(mut iter: impl Iterator<Item = T>, what: &str) -> T {
    let item = iter.next().unwrap_or_else(|| panic!("missing {what}"));
    assert!(iter.next().is_none(), "duplicate {what}");
    item
}

fn child<'a, 'i>(n: Node<'a, 'i>, ns: &str, name: &str) -> Node<'a, 'i> {
    one(n.children().filter(|e| e.has_tag_name((ns, name))), name)
}

fn replace(p: &Path, part: &str, from: &str, to: &str) {
    let before = xml(p, part);
    assert_eq!(before.matches(from).count(), 1, "fixture {part} {from}");
    let after = before.replacen(from, to, 1);
    Document::parse(&after).unwrap();
    append_entry(p, part, after.as_bytes()).unwrap();
}

fn rels(owner: &str) -> String {
    let (folder, file) = owner.rsplit_once('/').unwrap();
    format!("{folder}/_rels/{file}.rels")
}

// Local, unescaped paths in these synthetic transitional OOXML files only.
fn related(p: &Path, owner: &str, kind: &str, id: Option<&str>) -> String {
    let raw = xml(p, &rels(owner));
    let doc = Document::parse(&raw).unwrap();
    let root = doc.root_element();
    assert!(root.has_tag_name((PKG, "Relationships")));
    let typ = format!("{REL}/{kind}");
    let el = one(
        root.children().filter(|e| {
            e.has_tag_name((PKG, "Relationship"))
                && attr(*e, "Type") == Some(typ.as_str())
                && id.is_none_or(|id| attr(*e, "Id") == Some(id))
        }),
        kind,
    );
    assert_eq!(attr(el, "TargetMode").unwrap_or("Internal"), "Internal");
    let dest = attr(el, "Target").unwrap();
    let mut seg: Vec<_> = if dest.starts_with('/') {
        vec![]
    } else {
        owner.rsplit_once('/').unwrap().0.split('/').collect()
    };
    for item in dest.split('/') {
        match item {
            "." | "" => {}
            ".." => {
                seg.pop().expect("outside package");
            }
            _ => seg.push(item),
        }
    }
    let name = seg.join("/");
    assert_eq!(parts(p).iter().filter(|k| *k == &name).count(), 1, "{name}");
    name
}

fn named_sheet(p: &Path, name: &str) -> String {
    let raw = xml(p, WB);
    let doc = Document::parse(&raw).unwrap();
    let sheets = child(doc.root_element(), NS, "sheets");
    let sheet = one(
        sheets
            .children()
            .filter(|e| e.has_tag_name((NS, "sheet")) && attr(*e, "name") == Some(name)),
        name,
    );
    related(
        p,
        WB,
        "worksheet",
        Some(sheet.attribute((REL, "id")).unwrap()),
    )
}

fn sheet_rel(p: &Path, owner: &str, element: &str, kind: &str) -> String {
    let raw = xml(p, owner);
    let doc = Document::parse(&raw).unwrap();
    let ref_node = child(doc.root_element(), NS, element);
    related(
        p,
        owner,
        kind,
        Some(ref_node.attribute((REL, "id")).unwrap()),
    )
}

fn drawing(p: &Path, sheet: &str) -> String {
    sheet_rel(p, &named_sheet(p, sheet), "drawing", "drawing")
}

fn check_type(p: &Path, part: &str, mime: &str) {
    let raw = xml(p, CT);
    let d = Document::parse(&raw).unwrap();
    let path = format!("/{part}");
    let n = one(
        d.root_element().children().filter(|n| {
            n.has_tag_name((TYPES, "Override")) && attr(*n, "PartName") == Some(path.as_str())
        }),
        &path,
    );
    assert_eq!(attr(n, "ContentType"), Some(mime));
}

fn declare(p: &Path, part: &str, mime: &str) {
    replace(
        p,
        CT,
        "</Types>",
        &format!(r#"<Override PartName="/{part}" ContentType="{mime}"/></Types>"#),
    );
}

fn relate_workbook(p: &Path, rid: &str, kind: &str, dest: &str) {
    replace(
        p,
        &rels(WB),
        "</Relationships>",
        &format!(
            r#"<Relationship Id="{rid}" Type="{REL}/{kind}" Target="{dest}"/></Relationships>"#
        ),
    );
}

fn checked_load(p: &Path) -> Workbook {
    let (w, diag) = xlsx::load_diag(p).unwrap();
    assert!(!w.load_incomplete && !diag.has_fatal(), "{}", p.display());
    w
}

fn shape(id: u32, text: &str) -> TextBox {
    TextBox {
        id,
        name: format!("S{id}"),
        kind: ShapeKind::Rect,
        from: (3 * id, 0, 1, 0),
        to: (3 * id + 2, 0, 4, 0),
        text: text.into(),
        ..Default::default()
    }
}

fn add_image(sh: &mut Sheet) -> Vec<u8> {
    // Same 1x1 red pixel as the M0 lazy-picture control.
    let png = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    sh.pictures.push(Picture {
        rect: (1, 1, 4, 3),
        part: sheetcore::pic_write::memory_part(&png, "png"),
        data: Some(Arc::new(png.clone())),
        ext: "png".into(),
        name: "LazyPic".into(),
        ..Default::default()
    });
    sh.pictures_dirty = true;
    png
}

fn check_image(p: &Path, name: &str, expected: &[u8]) {
    let drawing = drawing(p, name);
    let raw = xml(p, &drawing);
    let doc = Document::parse(&raw).unwrap();
    let pic = one(
        doc.descendants().filter(|n| n.has_tag_name((XDR, "pic"))),
        "picture",
    );
    let blip = one(
        pic.descendants().filter(|n| n.has_tag_name((A, "blip"))),
        "image blip",
    );
    let media = related(
        p,
        &drawing,
        "image",
        Some(blip.attribute((REL, "embed")).unwrap()),
    );
    assert_eq!(read_part_file(p, &media).unwrap(), expected);
}

mod lifecycle;
