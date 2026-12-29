use super::*;
use roxmltree::{Document, Node};
const CP: &str = "http://schemas.openxmlformats.org/officeDocument/2006/custom-properties";
const VT: &str = "http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes";
const REL: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const OFFICE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const WB: &str = "xl/workbook.xml";
const CUSTOM: &str = "docProps/custom.xml";

// Do not use attribute("name") or the production namespace helper as the oracle.
// Attributes without a prefix never inherit the element's default namespace.
fn plain<'a>(node: Node<'a, '_>, key: &str) -> Option<&'a str> {
    node.attributes()
        .find(|a| a.namespace().is_none() && a.name() == key)
        .map(|a| a.value())
}

fn one<'a, 'd>(parent: Node<'a, 'd>, uri: &str, local: &str) -> Node<'a, 'd> {
    let mut found = parent.children().filter(|n| n.has_tag_name((uri, local)));
    let first = found
        .next()
        .unwrap_or_else(|| panic!("no {local} under {}", parent.tag_name().name()));
    assert!(found.next().is_none(), "duplicate {local}");
    first
}

fn unique_part(path: &Path, prefix: &str) -> String {
    let mut names = sheetcore::fixups::parts(path)
        .into_iter()
        .filter(|p| p.starts_with(prefix) && p.ends_with(".xml"));
    let item = names.next().unwrap_or_else(|| panic!("missing {prefix}"));
    assert!(names.next().is_none(), "multiple {prefix}");
    item
}

fn string_cell(v: &str) -> Cell {
    Cell {
        formula: None,
        value: Value::Text(v.into()),
    }
}

// #256 #280
#[test]
fn native_order_ignores_foreign_and_nested_calc_and_name_sentinels() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.xlsx");
    xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
    let names = vec![("NewRate".to_string(), None, "Sheet1!$A$1".to_string())];
    for mode in ["manual", "iterate", "both", "existing", "empty"] {
        let foreign = r#"<v:calcPr calcMode="auto"/><v:definedNames/><v:extension><m:calcPr calcId="5"/><m:definedNames/></v:extension>"#;
        let existing = if mode == "existing" {
            r#"<q:definedNames/><q:calcPr calcId="8" v:iterate="0"/>"#
        } else {
            ""
        };
        let tail = if mode == "empty" {
            ""
        } else {
            r#"<q:fileRecoveryPr autoRecover="1"/><m:extLst/>"#
        };
        // Part editors only. Synthetic rIds are not resolved by opening a workbook.
        let mut raw = format!(
            r#"<m:workbook xmlns:m="{NS}" xmlns:q="{NS}" xmlns:r="{OFFICE}" xmlns:v="urn:other" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="v"><q:sheets><m:sheet name="Sheet1" sheetId="1" r:id="rId1"/></q:sheets>{foreign}<q:functionGroups builtInGroupCount="16"><m:functionGroup name="Totals"/></q:functionGroups><m:externalReferences><q:externalReference r:id="rId20"/></m:externalReferences>{existing}{tail}</m:workbook>"#
        );
        if mode != "iterate" {
            raw = sheetcore::patch::set_calc_mode(&raw, true);
        }
        if mode != "manual" {
            raw = sheetcore::patch::set_calc_iteration(&raw, true, 75, 0.002);
        }
        append_entry(&path, WB, raw.as_bytes()).unwrap();
        for _ in 0..2 {
            sheetcore::patch::write_user_names(&path, &names).unwrap();
            let after = xml(&path, WB);
            assert!(after.contains(foreign));
            let d = Document::parse(&after).unwrap();
            let root = d.root_element();
            let children: Vec<_> = root
                .children()
                .filter(|n| n.is_element() && n.tag_name().namespace() == Some(NS))
                .map(|n| n.tag_name().name())
                .collect();
            let mut want = vec![
                "sheets",
                "functionGroups",
                "externalReferences",
                "definedNames",
                "calcPr",
            ];
            if mode != "empty" {
                want.extend(["fileRecoveryPr", "extLst"]);
            }
            assert_eq!(children, want);
            let dn = one(one(root, NS, "definedNames"), NS, "definedName");
            assert_eq!(plain(dn, "name"), Some("NewRate"));
            assert_eq!(dn.text(), Some("Sheet1!$A$1"));
            let cp = one(root, NS, "calcPr");
            assert_eq!(plain(cp, "calcMode") == Some("manual"), mode != "iterate");
            assert_eq!(
                matches!(plain(cp, "iterate"), Some("1" | "true")),
                mode != "manual"
            );
            if mode == "existing" {
                assert_eq!(cp.attribute(("urn:other", "iterate")), Some("0"));
                assert_eq!(plain(cp, "calcId"), Some("8"));
            }
        }
    }
}

// #266
#[test]
fn utf16_link_reader_does_not_shift_the_second_slot_into_an_unresolved_first() {
    let dir = tempfile::tempdir().unwrap();
    for mode in ["utf8", "le", "be"] {
        let path = dir.path().join(format!("slots-{mode}.xlsx"));
        let mut w = Workbook::new_blank();
        let mut link = sheetcore::xlinks::ExternalBook {
            index: 1,
            target: "Rates.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            refreshed: true,
            ..Default::default()
        };
        link.cache.insert((0, 0, 0), Value::Number(28.));
        w.links.push(link);
        w.sheet_mut(0).set(
            0,
            0,
            Cell {
                formula: Some("=[1]Sheet1!A1".into()),
                value: Value::Number(28.),
            },
        );
        xlsx::save_atomic(&path, &w).unwrap();
        let marker = "<externalReferences>";
        let original = xml(&path, WB);
        let patched = original.replacen(
            marker,
            &format!(r#"{marker}<externalReference xmlns:r="{OFFICE}" r:id="rIdMissing"/>"#),
            1,
        );
        assert_ne!(original, patched);
        let bytes = if mode == "utf8" {
            patched.into_bytes()
        } else {
            let body = patched.split_once("?>").map_or(patched.as_str(), |(_, b)| b);
            format!("\u{feff}<?xml version='1.0' encoding='UTF-16'?>{body}")
                .encode_utf16()
                .flat_map(|n| {
                    if mode == "le" {
                        n.to_le_bytes()
                    } else {
                        n.to_be_bytes()
                    }
                })
                .collect()
        };
        append_entry(&path, WB, &bytes).unwrap();
        // A missing source relationship is a read-only fallback case.
        let links = sheetcore::xlinks::read(&path);
        assert_eq!(links.len(), 2);
        assert_eq!((links[0].index, links[1].index), (1, 2));
        assert!(links[0].target.is_empty() && links[0].cache.is_empty());
        assert_eq!(links[1].file_name(), "Rates.xlsx");
        assert_eq!(links[1].cache.get(&(0, 0, 0)), Some(&Value::Number(28.)));
    }
}

// #1312
#[test]
fn chart_reference_text_is_decoded_once_and_caches_the_intended_series() {
    use sheetcore::charts::{Chart, ChartKind, Series, refresh_chart_from_sheets};
    const C: &str = "http://schemas.openxmlformats.org/drawingml/2006/chart";
    let dir = tempfile::tempdir().unwrap();
    // Raw spelling is only used to form the input. Namespace and text are
    // independently resolved on the file that came out of the actual writer.
    for (i, (name, raw, title, similar)) in [
        ("R&D", "R&amp;D", "A&B", true),
        ("R&D", "R&#38;D", "A&B", true),
        ("R&D", "R&#x26;D", "A&B", false),
        ("R&D", "<![CDATA[R&D]]>", "A&B", true),
        ("R&D", "R<![CDATA[&]]>D", "A&B", true),
        ("R&amp;D", "R&amp;amp;D", "A&amp;B", true),
        ("R&amp;D", "<![CDATA[R&amp;D]]>", "A&amp;B", true),
        ("RD", "RD", "AB", false),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(format!("chart{i}.xlsx"));
        let mut w = Workbook::new_blank();
        for (tab, start) in [(name, 11.), ("RD", 99.), ("R&D", 199.)] {
            if start > 11. && (!similar || tab == name) {
                continue;
            }
            let mut s = Sheet::new(tab);
            for (n, label) in ["X", "Y", "Z"].into_iter().enumerate() {
                s.set(n as u32 + 1, 0, string_cell(label));
                s.set(n as u32 + 1, 1, number(start + n as f64));
            }
            w.sheets.push(s);
        }
        let chart = Chart {
            title: title.into(),
            kind: ChartKind::Column,
            series: vec![Series {
                val_ref: format!("'{name}'!$B$2:$B$4"),
                cat_ref: format!("'{name}'!$A$2:$A$4"),
                vals: vec![11., 12., 13.],
                cats: ["X", "Y", "Z"].map(str::to_owned).into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        w.sheets[0].charts.push(chart);
        w.sheets[0].charts_dirty = true;
        xlsx::save_atomic(&path, &w).unwrap();
        let part = unique_part(&path, "xl/charts/chart");
        let mut source = xml(&path, &part);
        let doc = Document::parse(&source).unwrap();
        let mut edits = vec![];
        for f in doc.descendants().filter(|n| n.has_tag_name((C, "f"))) {
            let content = f.text().unwrap();
            let Some((_, addr)) = content.split_once('!') else {
                continue;
            };
            let text = f.first_child().unwrap();
            assert!(text.is_text());
            edits.push((text.range(), format!("'{raw}'!{addr}")));
        }
        assert_eq!(edits.len(), 2);
        for (r, value) in edits.into_iter().rev() {
            source.replace_range(r, &value);
        }
        append_entry(&path, &part, source.as_bytes()).unwrap();
        let val_ref = format!("'{name}'!$B$2:$B$4");
        let cat_ref = format!("'{name}'!$A$2:$A$4");
        let check = |b: &Workbook, title: &str| {
            let mut ch = b.sheet(0).charts[0].clone();
            assert_eq!(ch.title, title);
            assert_eq!(ch.series[0].val_ref, val_ref);
            assert_eq!(ch.series[0].cat_ref, cat_ref);
            assert_eq!(ch.series[0].vals, [11., 12., 13.]);
            let target = b.sheets.iter().position(|s| s.name == name).unwrap();
            let mut tabs = b.sheets.clone();
            tabs[target].set(1, 1, number(43.));
            refresh_chart_from_sheets(&mut ch, &tabs, 0, Some(&b.styles), b.date_system);
            assert_eq!(ch.series[0].vals, [43., 12., 13.]);
        };
        let mut loaded = xlsx::load(&path).unwrap();
        check(&loaded, title);
        let sh = loaded.sheet_mut(0);
        sh.charts[0].title = "Revised & final".into();
        sh.charts[0].content_dirty = true;
        sh.charts_dirty = true;
        loaded.dirty = true;
        save(&path, &mut loaded);
        let out = xml(&path, &part);
        let saved = Document::parse(&out).unwrap();
        let series = saved.descendants().find(|n| n.has_tag_name((C, "ser"))).unwrap();
        let val = one(one(series, C, "val"), C, "numRef");
        let formula = one(val, C, "f")
            .children()
            .filter_map(|n| n.text())
            .collect::<String>();
        assert_eq!(formula, val_ref);
        let mut points = one(val, C, "numCache")
            .children()
            .filter(|n| n.has_tag_name((C, "pt")))
            .map(|n| {
                (
                    plain(n, "idx").unwrap().parse::<u32>().unwrap(),
                    one(n, C, "v").text().unwrap().parse::<f64>().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        points.sort_by_key(|p| p.0);
        assert_eq!(points, [(0, 11.), (1, 12.), (2, 13.)]);
        check(&xlsx::load(&path).unwrap(), "Revised & final");
    }
}

// #19
#[test]
fn style_scan_advances_once_for_empty_and_paired_rows() {
    for first in [r#"<row r="4"/>"#, r#"<row r="4"></row>"#] {
        for row in ["", r#" r="5""#] {
            for addr in ["", r#" r="A5""#] {
                let data = format!(
                    r#"<worksheet xmlns="{NS}"><sheetData>{first}<row{row}><c{addr} s="3"><v>42</v></c><c s="4"><v>7</v></c></row><row/><row><c s="6"><v>9</v></c></row></sheetData></worksheet>"#
                );
                let styles = sheetcore::style_theme::parse_cell_styles(&data);
                assert_eq!(styles.len(), 3);
                assert_eq!(styles.get(&(4, 0)), Some(&3));
                assert_eq!(styles.get(&(4, 1)), Some(&4));
                assert_eq!(styles.get(&(6, 0)), Some(&6));
                assert!(!styles.contains_key(&(3, 0)));
            }
        }
    }
}

// #137
#[test]
fn empty_dxf_font_cannot_consume_fill_color_or_the_next_format_index() {
    use sheetcore::cf::{Dxf, parse_dxfs};
    for font in ["<font/>", "<font></font>"] {
        for empty in ["<dxf/>", "<dxf></dxf>"] {
            let raw = format!(
                r#"<styleSheet xmlns="{NS}"><dxfs count="4">{empty}
            <dxf>{font}<fill><patternFill><bgColor rgb="FF123456"/></patternFill></fill></dxf>
            <dxf><font><color rgb="FF765432"/></font><fill/><border/></dxf>
            <dxf><border><left/><bottom style="thin"><color rgb="FF123456"/></bottom><diagonal/></border></dxf>
            </dxfs></styleSheet>"#
            );
            let values = parse_dxfs(&raw);
            assert_eq!(values.len(), 4);
            assert_eq!(values[0], Dxf::default());
            assert_eq!(values[1].color, None);
            assert_eq!(values[1].fill, Some([0x12, 0x34, 0x56]));
            assert_eq!(values[2].color, Some([0x76, 0x54, 0x32]));
            assert_eq!(values[2].fill, None);
            assert_eq!(
                values[3].border.as_ref().unwrap().sides[3],
                Some(("thin".into(), [0x12, 0x34, 0x56]))
            );
        }
    }
}

// #445
#[test]
fn empty_author_slots_keep_adjacent_names_after_a_real_note_edit() {
    use sheetcore::{
        model::CellRef,
        notes::{Note, parse_comments},
    };
    let dir = tempfile::tempdir().unwrap();
    let note = |r, name: &str, text: &str| Note {
        r,
        c: 0,
        author: name.into(),
        text: text.into(),
    };
    let put = |s: &mut Sheet, note: Note| {
        s.notes.insert(CellRef::new(note.r, note.c), note);
        s.notes_dirty = true;
    };
    let mut seed = Workbook::new_blank();
    put(seed.sheet_mut(0), note(0, "甲", "QC-A"));
    put(seed.sheet_mut(0), note(1, "乙", "QC-B"));
    for (i, (authors, first, attrs)) in [
        ("<author/><author>甲</author><author>乙</author>", 1, ""),
        ("<author></author><author>甲</author><author>乙</author>", 1, ""),
        ("<author>甲</author><author/><author>乙</author>", 0, ""),
        (
            "<v:author>Other</v:author><author/><author>甲</author><author>乙</author>",
            1,
            "",
        ),
        (
            "<author/><author>甲</author><author>乙</author>",
            1,
            r#" v:authorId="2""#,
        ),
        (
            "<author/><author>甲</author><v:author/><author>乙</author>",
            1,
            r#" v:authorId="9" v:ref="F6""#,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(format!("notes{i}.xlsx"));
        xlsx::save_atomic(&path, &seed).unwrap();
        let part = unique_part(&path, "xl/comments");
        let extra = r#"<v:meta><v:comment ref="F2">Keep</v:comment></v:meta>"#;
        let tag = if i % 2 == 0 {
            format!(r#"<comment ref="A1" authorId="{first}"{attrs}>"#)
        } else {
            format!(r#"<comment{attrs} ref="A1" authorId="{first}">"#)
        };
        let input = format!(
            r#"<comments xmlns="{NS}" xmlns:v="urn:other" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="v"><authors>{authors}</authors><commentList>
        {tag}<text><t>QC-A</t></text></comment>
        <comment ref="A2" authorId="2"><text><t>QC-B</t></text></comment>
        </commentList>{extra}</comments>"#
        );
        let parsed = parse_comments(&input);
        assert_eq!(
            parsed
                .iter()
                .map(|n| (n.r, n.author.as_str()))
                .collect::<Vec<_>>(),
            [(0, "甲"), (1, "乙")]
        );
        append_entry(&path, &part, input.as_bytes()).unwrap();
        let check = |b: &Workbook, first: &str| {
            let s = b.sheet(0);
            for (r, who, text) in [(0, "甲", first), (1, "乙", "QC-B")] {
                let n = s.notes.get(&CellRef::new(r, 0)).unwrap();
                assert_eq!(n.author, who);
                assert_eq!(n.text, text);
            }
        };
        let mut b = xlsx::load(&path).unwrap();
        check(&b, "QC-A");
        put(b.sheet_mut(0), note(0, "甲", "Revised"));
        save(&path, &mut b);
        check(&xlsx::load(&path).unwrap(), "Revised");
        let out = xml(&path, &unique_part(&path, "xl/comments"));
        assert!(out.contains(&format!("<authors>{authors}</authors>")));
        assert!(out.contains(extra));
        assert!(out.contains(&tag));
        let d = Document::parse(&out).unwrap();
        let root = d.root_element();
        let authors: Vec<_> = one(root, NS, "authors")
            .children()
            .filter(|n| n.has_tag_name((NS, "author")))
            .map(|a| a.text().unwrap_or(""))
            .collect();
        let list = one(root, NS, "commentList");
        for (address, actual) in [("A1", "甲"), ("A2", "乙")] {
            let cell = list
                .children()
                .find(|c| c.has_tag_name((NS, "comment")) && plain(*c, "ref") == Some(address))
                .unwrap();
            let id = plain(cell, "authorId").unwrap().parse::<usize>().unwrap();
            assert_eq!(authors[id], actual);
        }

        // A new author is indexed after physical native slots, excluding foreign siblings.
        let mut b = xlsx::load(&path).unwrap();
        put(b.sheet_mut(0), note(0, "丙", "Last"));
        save(&path, &mut b);
        let new_xml = xml(&path, &part);
        assert!(new_xml.contains(extra) && new_xml.contains(attrs));
        let new_doc = Document::parse(&new_xml).unwrap();
        let list = one(new_doc.root_element(), NS, "commentList");
        let first = list.children().find(|n| n.has_tag_name((NS, "comment"))).unwrap();
        assert_eq!(plain(first, "authorId"), Some("3"));
        let mut reopened = xlsx::load(&path).unwrap();
        assert_eq!(reopened.sheet(0).notes[&CellRef::new(0, 0)].author, "丙");
        assert_eq!(reopened.sheet(0).notes[&CellRef::new(1, 0)].author, "乙");

        let before = std::fs::read(&path).unwrap();
        for clear_all in [false, true] {
            let sh = reopened.sheet_mut(0);
            if clear_all {
                sh.notes.clear();
            } else {
                sh.notes.remove(&CellRef::new(0, 0));
            }
            sh.notes_dirty = true;
            reopened.dirty = true;
            assert!(xlsx::save_snapshot_with_receipt(&path, reopened.clone()).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert!(reopened.dirty && reopened.sheet(0).notes_dirty);
            assert_eq!(reopened.sheet(0).notes.len(), usize::from(!clear_all));
        }
    }
}

fn pixels(red: u8) -> Vec<u8> {
    use std::io::Write as _;
    fn chunk(out: &mut Vec<u8>, tag: &[u8], data: &[u8]) {
        let mut crc = flate2::Crc::new();
        crc.update(tag);
        crc.update(data);
        out.extend((data.len() as u32).to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(data);
        out.extend(crc.sum().to_be_bytes());
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut out, b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    z.write_all(&[0, red, 15, 20, red, 40, 60]).unwrap();
    chunk(&mut out, b"IDAT", &z.finish().unwrap());
    chunk(&mut out, b"IEND", &[]);
    out
}

#[test]
fn receipt_215_acknowledges_only_committed_removals_while_a_picture_is_restored() {
    use sheetcore::cell_images::CellImage;
    let dir = tempfile::tempdir().unwrap();
    for rebuild in [false, true] {
        let path = dir.path().join(format!("gallery-{rebuild}.xlsx"));
        let mut b = Workbook::new_blank();
        for (id, red) in [("ID_REMOVE", 11), ("ID_BACK", 66), ("ID_NEXT", 221)] {
            b.cell_image_catalog.insert(id.into());
            b.cell_images.insert(id.into(), CellImage {
                data: std::sync::Arc::new(pixels(red)),
                ext: "png".into(),
                alt: id.into(),
                width: 2, height: 1,
            });
        }
        let read = || {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
            sheetcore::cell_images::read(&mut zip).unwrap()
        };
        let retire = |b: &mut Workbook, id: &str| {
            assert!(b.cell_image_catalog.remove(id));
            assert!(b.retired_cell_images.insert(id.to_string()));
            b.cell_images.remove(id).unwrap()
        };
        let first = xlsx::save_atomic_with_receipt(&path, &b).unwrap();
        first.adopt_document(&mut b, &path, true);
        assert_eq!(read().len(), 3);

        retire(&mut b, "ID_REMOVE");
        let back = retire(&mut b, "ID_BACK");
        b.cell_images_dirty = rebuild;
        let receipt = xlsx::save_atomic_with_receipt(&path, &b).unwrap();
        let on_disk = read();
        assert_eq!(on_disk.len(), 1);
        assert_eq!(on_disk["ID_NEXT"].data.as_slice(), pixels(221));

        // Only one of the two removals is still wanted when the receipt arrives.
        b.retired_cell_images.remove("ID_BACK");
        b.cell_images.insert("ID_BACK".into(), back);
        b.cell_image_catalog.insert("ID_BACK".into());
        retire(&mut b, "ID_NEXT");
        b.cell_images_dirty = true;
        b.dirty = false;
        receipt.adopt_document(&mut b, &path, true);
        assert!(b.dirty && b.cell_images_dirty);
        assert_eq!(b.retired_cell_images, ["ID_NEXT".to_owned()].into());

        let next = xlsx::save_atomic_with_receipt(&path, &b).unwrap();
        b.dirty = false;
        next.adopt_document(&mut b, &path, true);
        assert!(b.retired_cell_images.is_empty() && !b.dirty && !b.cell_images_dirty);
        let on_disk = read();
        assert_eq!(on_disk.len(), 1);
        assert_eq!(on_disk["ID_BACK"].data.as_slice(), pixels(66));
    }
}

// #1393
#[test]
fn moving_the_second_picture_keeps_the_shape_fill_relationship_and_its_own_bytes() {
    use sheetcore::pic::Picture;
    const DRAW: &str = "xl/drawings/drawing1.xml";
    const RELS: &str = "xl/drawings/_rels/drawing1.xml.rels";
    const XDR: &str = "http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing";
    const A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
    let dir = tempfile::tempdir().unwrap();
    let mut w = Workbook::new_blank();
    for (i, row) in [(1u8, 0u32), (2, 6)] {
        let data = pixels(i);
        w.sheets[0].pictures.push(Picture {
            name: format!("pic{i}"),
            part: sheetcore::pic_write::memory_part(&data, "png"),
            ext: "png".into(),
            data: Some(std::sync::Arc::new(data)),
            rect: (row, 0, row + 2, 2),
            ..Default::default()
        });
    }
    w.sheets[0].pictures_dirty = true;
    for (i, (prefix, eq, quote, shared)) in [
        ("r", "=", '"', false),
        ("r", " = ", '"', false),
        ("e", " = ", '\'', false),
        ("e", " = ", '\'', true),
        ("r", "=", '"', true),
    ]
    .into_iter()
    .enumerate()
    {
        let input = dir.path().join(format!("shape{i}.xlsx"));
        xlsx::save_atomic(&input, &w).unwrap();
        let mut draw = xml(&input, DRAW);
        let mut rels = xml(&input, RELS);
        let rid = if shared {
            let d = Document::parse(&draw).unwrap();
            d.descendants()
                .find(|n| n.has_tag_name((A, "blip")))
                .unwrap()
                .attribute((OFFICE, "embed"))
                .unwrap()
                .to_owned()
        } else {
            rels = rels.replacen("</Relationships>",
                &format!(r#"<Relationship Id="rIdBackground" Type="{OFFICE}/image" Target="../media/background.png"/></Relationships>"#), 1);
            append_entry(&input, "xl/media/background.png", &pixels(3)).unwrap();
            "rIdBackground".into()
        };
        let shape = format!(
            r#"<xdr:twoCellAnchor xmlns:xdr="{XDR}" xmlns:a="{A}" xmlns:{prefix}="{OFFICE}">
        <xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
        <xdr:to><xdr:col>2</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>2</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
        <xdr:sp><xdr:nvSpPr><xdr:cNvPr id="99" name="cover"/><xdr:cNvSpPr/></xdr:nvSpPr>
        <xdr:spPr><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:blipFill>
        <a:blip {prefix}:embed{eq}{quote}{rid}{quote}/><a:stretch><a:fillRect/></a:stretch>
        </a:blipFill></xdr:spPr><xdr:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>approved</a:t></a:r></a:p></xdr:txBody></xdr:sp>
        <xdr:clientData/></xdr:twoCellAnchor>"#
        );
        let before = Document::parse(&draw).unwrap();
        let first_end = before
            .root_element()
            .children()
            .find(|n| n.is_element())
            .unwrap()
            .range()
            .end;
        draw.insert_str(first_end, &shape);
        sheetcore::fixups::write_parts(
            &input,
            &[(DRAW.into(), draw.into_bytes()), (RELS.into(), rels.into_bytes())],
        )
        .unwrap();

        let inspect = |path: &Path, moved: bool| {
            let draw = xml(path, DRAW);
            let rels = xml(path, RELS);
            let d = Document::parse(&draw).unwrap();
            let r = Document::parse(&rels).unwrap();
            let mut seen = vec![];
            for anchor in d.root_element().children().filter(|n| n.is_element()) {
                let Some(object) = anchor
                    .children()
                    .find(|n| n.has_tag_name((XDR, "sp")) || n.has_tag_name((XDR, "pic")))
                else {
                    continue;
                };
                let nv = object
                    .descendants()
                    .find(|n| n.has_tag_name((XDR, "cNvPr")))
                    .unwrap();
                let label = plain(nv, "name").unwrap();
                let blip = object
                    .descendants()
                    .find(|n| n.has_tag_name((A, "blip")))
                    .unwrap();
                let id = blip.attribute((OFFICE, "embed")).unwrap();
                let n = match label {
                    "pic1" => 1,
                    "pic2" => 2,
                    "cover" => {
                        assert_eq!(id, rid);
                        assert!(
                            object
                                .descendants()
                                .any(|n| n.has_tag_name((A, "t")) && n.text() == Some("approved"))
                        );
                        if shared { 1 } else { 3 }
                    }
                    _ => panic!("unknown drawing {label}"),
                };
                let links: Vec<_> = r
                    .root_element()
                    .children()
                    .filter(|n| n.has_tag_name((REL, "Relationship")) && plain(*n, "Id") == Some(id))
                    .collect();
                assert_eq!(links.len(), 1, "missing or duplicated {label} {id}");
                assert!(plain(links[0], "Type").unwrap().ends_with("/image"));
                let target = plain(links[0], "Target").unwrap();
                let media = if let Some(leaf) = target.strip_prefix("../") {
                    format!("xl/{leaf}")
                } else if let Some(absolute) = target.strip_prefix('/') {
                    absolute.to_owned()
                } else {
                    format!("xl/drawings/{target}")
                };
                assert_eq!(read_part_file(path, &media).unwrap(), pixels(n), "{label}");
                seen.push(label);
            }
            eprintln!("observed drawing order {seen:?}");
            seen.sort_unstable();
            assert_eq!(seen, ["cover", "pic1", "pic2"]);
            let b = xlsx::load(path).unwrap();
            let sh = b.sheet(0);
            assert_eq!((sh.pictures.len(), sh.textboxes.len()), (2, 1));
            assert_eq!(sh.pictures[0].rect.0, 0);
            assert_eq!(sh.pictures[1].rect.0, if moved { 8 } else { 6 });
            b
        };
        for moved in [false, true] {
            let mut b = inspect(&input, false);
            let out = dir.path().join(format!("shape{i}-move{moved}.xlsx"));
            let sh = b.sheet_mut(0);
            if moved {
                sh.pictures[1].rect = (8, 0, 10, 2);
                sh.pictures_dirty = true;
            } else {
                sh.set(12, 1, number(77.));
            }
            b.dirty = true;
            xlsx::save_atomic(&out, &b).unwrap();
            let back = inspect(&out, moved);
            if !moved {
                assert_eq!(back.sheet(0).value(12, 1), Value::Number(77.));
            }
        }
    }
}

fn report(shape: &str) -> (Workbook, sheetcore::pivot_engine::PivotTableModel) {
    use sheetcore::{
        pivot::Agg,
        pivot_engine::PivotTableModel,
        pivot_multi::{AxisField, FilterField, PivotSpec2, ShowAs, ValueField},
    };
    let mut w = Workbook::new_blank();
    let s = w.sheet_mut(0);
    s.name = "Data".into();
    for (c, label) in ["Region", "Product", "Amount"].into_iter().enumerate() {
        s.set(0, c as u32, string_cell(label));
    }
    let data = if shape == "two" {
        [("East", "Hidden", 100.), ("East", "Sold", 1.)]
    } else {
        [("East", "Pen", 100.), ("West", "Pen", 200.)]
    };
    for (i, (region, item, amount)) in data.into_iter().enumerate() {
        let r = i as u32 + 1;
        s.set(r, 0, string_cell(region));
        s.set(r, 1, string_cell(item));
        s.set(r, 2, number(amount));
    }
    let source_id = s.identity;
    w.sheets.push(Sheet::new("Report"));
    let spec = PivotSpec2 {
        source: (0, 0, 2, 2),
        rows: match shape {
            "two" => vec![AxisField::plain(0), AxisField::plain(1)],
            "column" | "page" => vec![AxisField::plain(1)],
            _ => vec![AxisField::plain(0)],
        },
        cols: if shape == "column" {
            vec![AxisField::plain(0)]
        } else {
            vec![]
        },
        filters: if shape == "page" {
            vec![FilterField {
                col: 0,
                keep: vec!["East".into()],
            }]
        } else {
            vec![]
        },
        values: vec![ValueField {
            col: 2,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        layout: Default::default(),
    };
    let mut p = PivotTableModel::new("Sales".into(), "Data".into(), Some(source_id), 1, (0, 0), spec);
    p.options.auto_refresh = false;
    p.options.auto_expand_source = false;
    p.ensure_ext_synced();
    match shape {
        "two" => p.options.row_ext[1].hidden_items.push("Hidden".into()),
        "column" => p.options.col_ext[0].hidden_items.push("West".into()),
        "page" => {}
        _ => p.options.row_ext[0].hidden_items.push("West".into()),
    }
    (w, p)
}

fn total_cell(w: &Workbook, p: &sheetcore::pivot_engine::PivotTableModel) -> Value {
    w.sheet(p.target_sheet).value(p.rect.2, p.rect.3)
}

fn refresh_and_keep(w: &mut Workbook, mut p: sheetcore::pivot_engine::PivotTableModel, expected: f64) {
    use sheetcore::pivot_engine::{compute_table_with_styles, write_table_styled};
    p.ensure_ext_synced();
    let mut result = sheetcore::formula::with_date_system(w.date_system, || {
        compute_table_with_styles(w.sheet(0), &w.styles, &p)
    });
    result.check_capacity().unwrap();
    assert_eq!(
        result.grid.rows.last().unwrap().last(),
        Some(&Value::Number(expected))
    );
    p.rect = write_table_styled(&mut w.sheets[1], &mut w.styles, p.anchor, &result, &p);
    result.meta.rect = p.rect;
    p.last_meta = result.meta;
    p.last_source_rev = w.sheet(0).cell_revision();
    p.modified = true;
    assert_eq!(total_cell(w, &p), Value::Number(expected));
    w.pivots.push(p);
}

fn paired(raw: &str, node: Node<'_, '_>) -> String {
    let mut result = raw.to_owned();
    let r = node.range();
    let start = raw[r.clone()].strip_suffix("/>").unwrap();
    let name = start
        .strip_prefix('<')
        .unwrap()
        .split_ascii_whitespace()
        .next()
        .unwrap();
    result.replace_range(r, &format!("{start}></{name}>"));
    result
}

// #1238
#[test]
fn pivot_boolean_and_event_forms_keep_row_column_and_page_members() {
    let dir = tempfile::tempdir().unwrap();
    for (shape, modes) in [
        (
            "row",
            &["base", "true", "paired", "field", "false", "0", "foreign"][..],
        ),
        ("column", &["base", "true", "paired", "field"][..]),
        ("page", &["base", "field"][..]),
    ] {
        for &mode in modes {
            let file = dir.path().join(format!("{shape}-{mode}.xlsx"));
            let (mut w, p) = report(shape);
            refresh_and_keep(&mut w, p, 100.);
            xlsx::save_atomic(&file, &w).unwrap();
            let part = unique_part(&file, "xl/pivotTables/pivotTable");
            let raw = xml(&file, &part);
            let doc = Document::parse(&raw).unwrap();
            let root = doc.root_element();
            let target = match shape {
                "page" => ("pageFields", "pageField", "fld"),
                "column" => ("colFields", "field", "x"),
                _ => ("rowFields", "field", "x"),
            };
            let field = one(root, NS, target.0)
                .children()
                .find(|n| n.has_tag_name((NS, target.1)) && plain(*n, target.2) == Some("0"))
                .unwrap();
            let edited = match mode {
                "base" => raw.clone(),
                "field" => paired(&raw, field),
                _ => {
                    let first = one(root, NS, "pivotFields")
                        .children()
                        .find(|n| n.has_tag_name((NS, "pivotField")))
                        .unwrap();
                    let hidden = one(first, NS, "items")
                        .children()
                        .find(|n| n.has_tag_name((NS, "item")) && plain(*n, "h") == Some("1"))
                        .unwrap();
                    assert_eq!(plain(hidden, "x"), Some("1"));
                    if mode == "paired" {
                        paired(&raw, hidden)
                    } else {
                        let mut result = raw.clone();
                        let h = hidden
                            .attributes()
                            .find(|a| a.namespace().is_none() && a.name() == "h")
                            .unwrap();
                        if mode == "foreign" {
                            result.insert_str(h.range().start, r#"xmlns:z="urn:other" z:h="0" "#);
                        } else {
                            result.replace_range(h.range_value(), mode);
                        }
                        result
                    }
                }
            };
            if mode != "base" {
                assert_ne!(edited, raw);
            }
            append_entry(&file, &part, edited.as_bytes()).unwrap();
            // A false/0 override intentionally changes only the definition, not the initial grid.
            let expected = if matches!(mode, "false" | "0") { 300. } else { 100. };
            for pass in 0..2 {
                let mut b = xlsx::load(&file).unwrap();
                assert_eq!(b.pivots.len(), 1);
                let p = b.pivots.remove(0);
                assert_eq!(p.spec.rows.len(), 1);
                assert_eq!(p.spec.rows[0].col, if shape == "row" { 0 } else { 1 });
                assert_eq!(
                    total_cell(&b, &p),
                    Value::Number(if pass == 0 { 100. } else { expected })
                );
                match shape {
                    "page" => {
                        assert_eq!(p.spec.filters.len(), 1);
                        assert_eq!(p.spec.filters[0].col, 0);
                        assert_eq!(p.spec.filters[0].keep, ["East"]);
                    }
                    "column" => {
                        assert_eq!(p.spec.cols.len(), 1);
                        assert_eq!(p.spec.cols[0].col, 0);
                        assert_eq!(p.options.col_ext[0].hidden_items, ["West"]);
                    }
                    _ if expected == 300. => assert!(p.options.row_ext[0].hidden_items.is_empty()),
                    _ => assert_eq!(p.options.row_ext[0].hidden_items, ["West"]),
                }
                refresh_and_keep(&mut b, p, expected);
                if pass == 0 {
                    save(&file, &mut b);
                }
            }
        }
    }
}

// #1253
#[test]
fn repeat_label_extension_never_advances_the_physical_field_cursor() {
    let dir = tempfile::tempdir().unwrap();
    for (enabled, foreign) in [(false, false), (true, false), (true, true)] {
        let file = dir.path().join(format!("repeat-{enabled}-{foreign}.xlsx"));
        let (mut w, mut p) = report("two");
        p.options.row_ext[0].repeat_labels = enabled;
        refresh_and_keep(&mut w, p, 1.);
        xlsx::save_atomic(&file, &w).unwrap();
        let repeat = enabled && !foreign;
        if foreign {
            let part = unique_part(&file, "xl/pivotTables/pivotTable");
            let raw = xml(&file, &part);
            let doc = Document::parse(&raw).unwrap();
            let first = one(doc.root_element(), NS, "pivotFields").children()
                .find(|n| n.has_tag_name((NS, "pivotField"))).unwrap();
            let ext = one(one(first, NS, "extLst"), NS, "ext");
            let id = ext.attribute_node("uri").unwrap();
            assert_eq!(id.value(), "{2946ED86-A175-432a-8AC1-64E0C546D7DE}");
            let mut changed = raw.clone();
            changed.replace_range(id.range_value(), "urn:unrelated-pivot-option");
            append_entry(&file, &part, changed.as_bytes()).unwrap();
        }
        for pass in 0..2 {
            let raw = xml(&file, &unique_part(&file, "xl/pivotTables/pivotTable"));
            let doc = Document::parse(&raw).unwrap();
            let fields: Vec<_> = one(doc.root_element(), NS, "pivotFields")
                .children()
                .filter(|n| n.has_tag_name((NS, "pivotField")))
                .collect();
            assert_eq!(fields.len(), 3);
            const X14: &str = "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main";
            let ext = fields[0].descendants().any(|n| {
                n.has_tag_name((X14, "pivotField"))
                    && matches!(plain(n, "fillDownLabels"), Some("true" | "1"))
            });
            assert_eq!(ext, repeat || (pass == 0 && foreign));
            assert!(
                one(fields[1], NS, "items")
                    .children()
                    .any(|n| n.has_tag_name((NS, "item")) && matches!(plain(n, "h"), Some("1" | "true")))
            );
            let mut b = xlsx::load(&file).unwrap();
            assert_eq!(b.pivots.len(), 1);
            let p = b.pivots.remove(0);
            assert_eq!(total_cell(&b, &p), Value::Number(1.));
            assert_eq!(p.spec.rows.iter().map(|f| f.col).collect::<Vec<_>>(), [0, 1]);
            assert_eq!(p.options.row_ext[0].repeat_labels, repeat);
            assert!(p.options.row_ext[0].hidden_items.is_empty());
            assert_eq!(p.options.row_ext[1].hidden_items, ["Hidden"]);
            refresh_and_keep(&mut b, p, 1.);
            if pass == 0 {
                save(&file, &mut b);
            }
        }
    }
}

// #1238 / #1253. A similarly named extension must not change the measure or its owner.
#[test]
fn pivot_x14_settings_belong_only_to_their_own_table_field_and_measure() {
    use sheetcore::pivot_multi::ShowAs;
    const X14: &str = "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main";
    const KIND: &str = "{E15A36E0-9728-4e99-A89B-3F7291B0FE68}";
    let tmp = tempfile::tempdir().unwrap();
    let mut failures = Vec::new();
    for (mode, expected) in [
        ("foreign", ShowAs::Normal),
        ("wrong-role", ShowAs::Normal),
        ("wrapped", ShowAs::Normal),
        ("wrong-ext", ShowAs::Normal),
        ("qualified", ShowAs::Normal),
        ("native", ShowAs::PercentOfParentRow),
        ("plain", ShowAs::PercentOfTotal),
    ] {
        let file = tmp.path().join(format!("owned-{mode}.xlsx"));
        let (mut book, pivot) = report("row");
        refresh_and_keep(&mut book, pivot, 100.);
        xlsx::save_atomic(&file, &book).unwrap();
        let part = unique_part(&file, "xl/pivotTables/pivotTable");
        let raw = xml(&file, &part);
        let doc = Document::parse(&raw).unwrap();
        let list = one(doc.root_element(), NS, "dataFields");
        let field = one(list, NS, "dataField");
        let span = field.range();
        let start = raw[span.clone()].strip_suffix("/>").unwrap();
        let payload = match mode {
            "foreign" => r#"<z:dataField pivotShowAs="percentOfTotal"/>"#,
            "wrong-role" => r#"<d:pivotField fillDownLabels="1" pivotShowAs="percentOfTotal"/><d:pivotTableDefinition hideValuesRow="true"/>"#,
            "wrapped" => r#"<z:extra><d:dataField pivotShowAs="percentOfTotal"/></z:extra>"#,
            "wrong-ext" => r#"<d:dataField pivotShowAs="percentOfTotal"/>"#,
            "qualified" => r#"<d:dataField z:pivotShowAs="percentOfTotal"/>"#,
            "native" => r#"<d:dataField pivotShowAs="percentOfParentRow"></d:dataField>"#,
            "plain" => "",
            _ => unreachable!(),
        };
        let uri = if mode == "wrong-ext" { "urn:other".to_owned() } else { KIND.to_ascii_lowercase() };
        let replacement = if mode == "plain" {
            format!(r#"{start} showDataAs="percentOfTotal"/>"#)
        } else {
            format!(r#"{start}><extLst><ext uri="{uri}" xmlns:d="{X14}" xmlns:z="urn:other">{payload}</ext></extLst></dataField>"#)
        };
        let mut text = raw.clone();
        text.replace_range(span, &replacement);
        append_entry(&file, &part, text.as_bytes()).unwrap();
        for pass in 0..2 {
            let mut actual = xlsx::load(&file).unwrap();
            assert_eq!(actual.pivots.len(), 1);
            let p = actual.pivots.remove(0);
            let setting = p.spec.values[0].show_as;
            let hide = p.options.hide_values_row;
            if setting != expected || hide || p.options.row_ext[0].repeat_labels {
                let result = sheetcore::pivot_engine::compute_table_with_styles(actual.sheet(0), &actual.styles, &p);
                let grand_total = result.grid.rows.last().unwrap().last().unwrap().clone();
                failures.push((mode, pass, setting, hide, grand_total));
                break;
            }
            assert_eq!(p.options.row_ext[0].hidden_items, ["West"]);
            if expected == ShowAs::Normal {
                refresh_and_keep(&mut actual, p, 100.);
            } else {
                let mut p = p;
                p.modified = true;
                actual.pivots.push(p);
            }
            if pass == 0 {
                save(&file, &mut actual);
            }
        }
    }
    assert!(failures.is_empty(), "unexpected pivot modes {failures:?}");
}

fn source() -> sheetcore::external::Source {
    sheetcore::external::Source {
        name: "_sc_src_1".into(),
        kind: sheetcore::external::Kind::Csv {
            path: "ledger.csv".into(),
            delim: ',',
            header: true,
        },
        at: (0, 0),
        target_sheet: Some("Sheet1".into()),
        rows: 1,
        cols: 1,
        csv_opts: None,
    }
}

// #168
#[test]
fn customer_and_revision_survive_source_add_resave_and_remove_in_both_byte_orders() {
    let dir = tempfile::tempdir().unwrap();
    let fmt = "{D5CDD505-2E9C-101B-9397-08002B2CF9AE}";
    for mode in ["utf8", "close", "le", "be", "prefix", "shadow"] {
        let path = dir.path().join(format!("props-{mode}.xlsx"));
        let mut base = Workbook::new_blank();
        base.sheet_mut(0).set(0, 0, number(5.));
        xlsx::save_atomic(&path, &base).unwrap();
        // Set up a real custom-part relationship and a content-type override.
        sheetcore::external::write_sources(&path, &[source()]).unwrap();
        let end = if mode == "close" { " " } else { "" };
        let p = if mode == "prefix" { "c:" } else { "" };
        let shadow = if mode == "shadow" {
            r#"v:name="_sc_src_1" v:pid="2" "#
        } else {
            ""
        };
        let customer = format!(
            r#"<{p}property fmtid="{fmt}" {shadow}name="Customer" pid="2"><vt:lpwstr>old metadata</vt:lpwstr></{p}property{end}>"#
        );
        let fake_pid = if mode == "shadow" { r#"v:pid="2" "# } else { "" };
        let rev = format!(
            r#"<{p}property fmtid="{fmt}" {fake_pid}pid="3" name="Revision"><vt:i4>42</vt:i4></{p}property>"#
        );
        let original = format!(
            r#"<{p}Properties xmlns="{CP}" xmlns:c="{CP}" xmlns:vt="{VT}" xmlns:v="urn:other">{customer}{rev}</{p}Properties>"#
        );
        let bytes = if matches!(mode, "le" | "be") {
            format!("\u{feff}<?xml version='1.0' encoding='UTF-16'?>{original}")
                .encode_utf16()
                .flat_map(|v| {
                    if mode == "le" {
                        v.to_le_bytes()
                    } else {
                        v.to_be_bytes()
                    }
                })
                .collect::<Vec<_>>()
        } else {
            original.as_bytes().to_vec()
        };
        append_entry(&path, CUSTOM, &bytes).unwrap();
        let verify = |raw: &str, with: bool| {
            assert!(raw.contains(&customer) && raw.contains(&rev), "{mode}: {raw}");
            let doc = Document::parse(raw).unwrap();
            let root = doc.root_element();
            assert!(root.has_tag_name((CP, "Properties")));
            let props: Vec<_> = root
                .children()
                .filter(|n| n.has_tag_name((CP, "property")))
                .collect();
            assert_eq!(props.len(), 2 + usize::from(with));
            let mut ids = std::collections::HashSet::new();
            for prop in &props {
                assert!(ids.insert(plain(*prop, "pid").unwrap().parse::<u32>().unwrap()));
            }
            for (name, id, kind, value) in [
                ("Customer", "2", "lpwstr", "old metadata"),
                ("Revision", "3", "i4", "42"),
            ] {
                let prop = *props.iter().find(|n| plain(**n, "name") == Some(name)).unwrap();
                assert_eq!(plain(prop, "pid"), Some(id));
                assert_eq!(one(prop, VT, kind).text(), Some(value));
            }
            let linked = props.iter().find(|n| plain(**n, "name") == Some("_sc_src_1"));
            assert_eq!(linked.is_some(), with);
            let rels = xml(&path, "_rels/.rels");
            let rd = Document::parse(&rels).unwrap();
            let links: Vec<_> = rd
                .root_element()
                .children()
                .filter(|n| {
                    n.has_tag_name((REL, "Relationship"))
                        && plain(*n, "Type").is_some_and(|v| v.ends_with("/custom-properties"))
                })
                .collect();
            assert_eq!(links.len(), 1);
            assert_eq!(plain(links[0], "Target").unwrap().trim_start_matches('/'), CUSTOM);
            linked.map(|n| plain(*n, "pid").unwrap().to_owned())
        };
        verify(&original, false);
        let mut w = xlsx::load(&path).unwrap();
        assert!(w.sources.is_empty());
        w.sources.push(source());
        w.sheet_mut(0).set(1, 1, number(20.));
        save(&path, &mut w);
        let pid = verify(&xml(&path, CUSTOM), true);
        assert_eq!(xlsx::load(&path).unwrap().sources, [source()]);
        w.sheet_mut(0).set(1, 1, number(21.));
        save(&path, &mut w);
        assert_eq!(verify(&xml(&path, CUSTOM), true), pid);
        w.sources.clear();
        w.sheet_mut(0).set(1, 1, number(22.));
        save(&path, &mut w);
        verify(&xml(&path, CUSTOM), false);
        let final_book = xlsx::load(&path).unwrap();
        assert!(final_book.sources.is_empty());
        assert_eq!(final_book.sheet(0).value(1, 1), Value::Number(22.));
    }
}

// #168
#[test]
fn incomplete_custom_part_is_not_treated_as_absent_during_source_creation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("partial.xlsx");
    xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
    assert!(read_part_file(&path, CUSTOM).is_none());
    sheetcore::external::write_sources(&path, &[source()]).unwrap();
    assert_eq!(sheetcore::external::read_sources(&path), [source()]);
    let raw = format!(r#"<Properties xmlns="{CP}"><property pid="2" name="Customer">"#);
    append_entry(&path, CUSTOM, raw.as_bytes()).unwrap();
    let before = std::fs::read(&path).unwrap();
    assert!(sheetcore::external::write_sources(&path, &[source()]).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

// #459
#[test]
fn attaching_csv_uses_the_declared_connections_and_keeps_each_query_on_its_source() {
    use sheetcore::qtable::attach_csv;
    const CONNECTIONS: &str = "xl/connections.xml";
    let dir = tempfile::tempdir().unwrap();
    let files = ["left.csv", "right.csv", "next.csv"].map(|name| dir.path().join(name));
    for (i, file) in files.iter().enumerate() {
        std::fs::write(file, format!("n,k\n{},2\n", 1 + 2 * i)).unwrap();
    }
    for mode in ["plain", "prefix", "spaced", "empty", "sparse", "foreign"] {
        let book = dir.path().join(format!("query-{mode}.xlsx"));
        let mut b = Workbook::new_blank();
        b.sheets[0].name = "QA".into();
        for name in ["QB", "QC"] {
            b.sheets.push(Sheet::new(name));
        }
        xlsx::save_atomic(&book, &b).unwrap();
        if mode == "empty" {
            append_entry(
                &book,
                CONNECTIONS,
                format!(r#"<m:connections xmlns:m="{NS}"/>"#).as_bytes(),
            )
            .unwrap();
        }
        let attach = |i: usize| {
            attach_csv(&book, ["QA", "QB", "QC"][i], (0, 0), 2, 2, &files[i], true, ',').unwrap();
        };
        attach(0);
        let mut original = xml(&book, CONNECTIONS);
        let foreign = r#"<v:connection xmlns:v="urn:vendor" id="99" name="Keep"/>"#;
        match mode {
            "prefix" => {
                original = original
                    .replacen("<connections ", &format!(r#"<s:connections xmlns:s="{NS}" "#), 1)
                    .replace("</connections>", "</s:connections>")
                    .replace("<connection ", "<s:connection ")
                    .replace("</connection>", "</s:connection>");
                assert!(original.contains("<s:connection "));
            }
            "spaced" => {
                original = original.replacen("</connections>", "</connections  >", 1);
                assert!(original.contains("</connections  >"));
            }
            "sparse" => {
                original = original.replacen(r#"<connection id="1""#, r#"<connection id="7""#, 1);
                assert!(original.contains(r#"<connection id="7""#));
                let qt = "xl/queryTables/queryTable1.xml";
                let patched = xml(&book, qt).replacen(r#"connectionId="1""#, r#"connectionId="7""#, 1);
                assert!(patched.contains(r#"connectionId="7""#));
                append_entry(&book, qt, patched.as_bytes()).unwrap();
            }
            "foreign" => {
                original = original
                    .replacen(
                        "<connection ",
                        r#"<connection xmlns:v="urn:vendor" v:id="90" "#,
                        1,
                    )
                    .replacen("</connections>", &format!("{foreign}</connections>"), 1);
                assert!(original.contains(foreign));
            }
            _ => {}
        }
        Document::parse(&original).unwrap();
        append_entry(&book, CONNECTIONS, original.as_bytes()).unwrap();
        let inspect = |count: usize| {
            const TYPES: &str = "http://schemas.openxmlformats.org/package/2006/content-types";
            let types = xml(&book, "[Content_Types].xml");
            let declarations = Document::parse(&types).unwrap();
            let overrides: Vec<_> = declarations.root_element().children()
                .filter(|n| n.has_tag_name((TYPES, "Override")))
                .map(|n| plain(n, "PartName").unwrap()).collect();
            assert!(!overrides.iter().any(|s| s.starts_with("//")), "{mode} {overrides:?}");
            let declared_once = |name: &str| {
                assert_eq!(overrides.iter().filter(|s| s.strip_prefix('/') == Some(name)).count(), 1,
                    "{mode} {name} {overrides:?}");
            };
            declared_once(CONNECTIONS);
            let raw = xml(&book, CONNECTIONS);
            if mode == "foreign" {
                assert!(raw.contains(foreign));
            }
            let doc = Document::parse(&raw).unwrap();
            let root = doc.root_element();
            assert!(root.has_tag_name((NS, "connections")));
            let connections: Vec<_> = root
                .children()
                .filter(|n| n.has_tag_name((NS, "connection")))
                .collect();
            assert_eq!(connections.len(), count, "{mode} {raw}");
            let mut seen = std::collections::HashSet::new();
            let sheets = sheet_targets(&book).unwrap();
            for i in 0..count {
                let qt = format!("xl/queryTables/queryTable{}.xml", i + 1);
                declared_once(&qt);
                let rel = format!(
                    "xl/worksheets/_rels/{}.rels",
                    sheets[["QA", "QB", "QC"][i]].rsplit('/').next().unwrap()
                );
                let rels = xml(&book, &rel);
                let d = Document::parse(&rels).unwrap();
                let targets: Vec<_> = d
                    .root_element()
                    .children()
                    .filter(|r| {
                        r.has_tag_name((REL, "Relationship"))
                            && plain(*r, "Type").is_some_and(|v| v.ends_with("/queryTable"))
                    })
                    .map(|r| plain(r, "Target").unwrap())
                    .collect();
                assert_eq!(targets.len(), 1);
                assert!(targets[0].ends_with(qt.strip_prefix("xl/").unwrap()));
                let raw_qt = xml(&book, &qt);
                let q = Document::parse(&raw_qt).unwrap();
                let id = plain(q.root_element(), "connectionId")
                    .unwrap()
                    .parse::<u32>()
                    .unwrap();
                assert!(seen.insert(id), "two queries use {id}");
                if mode != "sparse" {
                    assert_eq!(id, i as u32 + 1);
                }
                if mode == "sparse" && i == 0 {
                    assert_eq!(id, 7);
                }
                let c = connections
                    .iter()
                    .copied()
                    .find(|c| plain(*c, "id").unwrap().parse::<u32>().unwrap() == id)
                    .unwrap();
                let source = one(c, NS, "textPr");
                assert_eq!(
                    plain(source, "sourceFile").unwrap(),
                    files[i].to_string_lossy().replace('/', "\\")
                );
            }
        };
        inspect(1);
        attach(1);
        inspect(2);
        assert_eq!(xlsx::load(&book).unwrap().sheets.len(), 3);
        attach(2);
        inspect(3);
        attach(1);
        inspect(3);
        let mut changed = xlsx::load(&book).unwrap();
        changed.sheets[0].set(9, 3, number(77.));
        save(&book, &mut changed);
        assert_eq!(xlsx::load(&book).unwrap().sheet(0).value(9, 3), Value::Number(77.));
        inspect(3);

        // Never switch a declared target silently, or attach a new query
        // to one of two distinct connections sharing the same id.
        if mode == "plain" {
            let csv = dir.path().join("fourth.csv");
            std::fs::write(&csv, "n,k\n9,2\n").unwrap();
            let reject = || {
                let before = std::fs::read(&book).unwrap();
                assert!(attach_csv(&book, "QA", (0, 3), 2, 2, &csv, true, ',').is_err());
                assert_eq!(std::fs::read(&book).unwrap(), before);
            };
            let valid = xml(&book, CONNECTIONS);
            let duplicate = valid.replacen("id=\"2\"", "id=\"1\"", 1);
            assert_ne!(valid, duplicate);
            append_entry(&book, CONNECTIONS, duplicate.as_bytes()).unwrap();
            reject();
            append_entry(&book, CONNECTIONS, valid.as_bytes()).unwrap();
            let wr = "xl/_rels/workbook.xml.rels";
            let trusted = xml(&book, wr);
            let changed = trusted.replacen("Target=\"connections.xml\"", "Target=\"archive.xml\"", 1);
            assert_ne!(trusted, changed);
            append_entry(&book, wr, changed.as_bytes()).unwrap();
            reject();
        }
    }
}

const PRIMARY_AF: &str = r#"<autoFilter ref="A1:A3"><filterColumn colId="0"><filters><filter val="13"/></filters></filterColumn></autoFilter>"#;
const ALT_AF: &str = r#"<autoFilter ref="B1:B3"><filterColumn colId="0"><filters><filter val="55"/></filters></filterColumn></autoFilter>"#;
const ALT_GUID: &str = "{A6EAB36D-98AF-415D-AC2C-074109272DB6}";
const OTHER_AF: &str = r#"<v:autoFilter xmlns:v="urn:other" ref="F1:F3"/>"#;
const OTHER_MARGIN: &str = r#"<v:pageMargins xmlns:v="urn:other" left="8"/>"#;

fn view_source(path: &Path, primary: bool, alternate: bool, foreign: bool, rows: u32) -> String {
    let mut b = Workbook::new_blank();
    b.sheet_mut(0).set(0, 0, number(1.));
    xlsx::save_atomic(path, &b).unwrap();
    let mut book = xml(path, WB);
    if alternate {
        let at = book
            .find("<extLst")
            .unwrap_or_else(|| book.find("</workbook>").unwrap());
        book.insert_str(at, &format!(r#"<customWorkbookViews><customWorkbookView name="LastView" guid="{ALT_GUID}" activeSheetId="0"/></customWorkbookViews>"#));
        append_entry(path, WB, book.as_bytes()).unwrap();
    }
    let mut raw = format!(
        r#"<worksheet xmlns="{NS}" xmlns:v="urn:other" xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" mc:Ignorable="v"><dimension ref="A1:B{rows}"/><sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>Amount</t></is></c><c r="B1" t="inlineStr"><is><t>Class</t></is></c></row>
    <row r="2"><c r="A2"><v>12</v></c><c r="B2"><v>55</v></c></row>
    <row r="3"><c r="A3"><v>13</v></c><c r="B3"><v>66</v></c></row>"#
    );
    for r in 4..=rows {
        write!(raw, r#"<row r="{r}"><c r="A{r}"><v>{r}</v></c></row>"#).unwrap();
    }
    raw.push_str("</sheetData>");
    if primary {
        raw.push_str(PRIMARY_AF);
    }
    let page = |left: &str, header: &str| {
        format!(
            r#"<pageMargins left="{left}" right="0.7" top="0.75" bottom="0.75" header="0.3" footer="0.3"/><headerFooter><oddHeader>&amp;C{header}</oddHeader></headerFooter>"#
        )
    };
    let custom = format!(
        r#"<customSheetViews><customSheetView guid="{ALT_GUID}" filter="1">{page}{ALT_AF}</customSheetView></customSheetViews>"#,
        page = page("1.33333333333333", "SavedView")
    );
    if alternate {
        raw.push_str(&custom);
    }
    if foreign {
        raw.push_str(OTHER_AF);
        raw.push_str(OTHER_MARGIN);
    }
    raw.push_str(&page("0.888888888888889", "Primary"));
    raw.push_str("</worksheet>");
    append_entry(path, PART, raw.as_bytes()).unwrap();
    custom
}

// #259
#[test]
fn custom_filter_cannot_select_or_supply_conditions_for_the_main_filter() {
    let dir = tempfile::tempdir().unwrap();
    for (i, (primary, custom, foreign)) in [
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (false, false, true),
        (true, true, true),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(format!("filter{i}.xlsx"));
        let expected = view_source(&path, primary, custom, foreign, 3);
        let inspect = || {
            let book = xlsx::load(&path).unwrap();
            assert!(!book.load_incomplete);
            let sheet = book.sheet(0);
            assert_eq!(sheet.filter.is_some(), primary, "case {i}");
            if let Some(f) = sheet.filter.as_ref() {
                assert_eq!(f.range, (0, 0, 2, 0));
                assert_eq!(f.allows.len(), 1);
                assert_eq!(f.allows.get(&0).unwrap().len(), 1);
                assert!(f.allows.get(&0).unwrap().contains("13"));
                assert!(f.criteria.is_empty());
                let hidden = f.hidden_row_intervals_in_workbook(&book, 0);
                assert!(hidden.contains(&1) && !hidden.contains(&2));
            }
            book
        };
        let mut w = inspect();
        w.sheet_mut(0).set(0, 3, number(42.));
        save(&path, &mut w);
        assert_eq!(inspect().sheet(0).value(0, 3), Value::Number(42.));
        if custom {
            assert!(xml(&path, PART).contains(&expected));
        }
    }
}

// #260
#[test]
fn main_page_and_filter_rewrites_keep_every_saved_view_subtree() {
    let dir = tempfile::tempdir().unwrap();
    for rows in [3, 2_000] {
        for (mode, foreign) in [
            ("page", false),
            ("filter", false),
            ("cell", false),
            ("page", true),
            ("filter", true),
            ("rewrite", true),
        ] {
            let path = dir.path().join(format!("{mode}-{foreign}-{rows}.xlsx"));
            let expected = view_source(&path, true, true, foreign, rows);
            let input = xml(&path, PART);
            assert_eq!(input.len() >= 64 * 1024, rows > 3);
            let suffix = input.split_once("</sheetData>").unwrap().1;
            for s in [suffix, input.as_str()] {
                let out = sheetcore::patch::strip_auto_filter(s);
                assert!(out.contains(&expected));
                assert!(!out.contains(PRIMARY_AF));
                if foreign {
                    assert!(out.contains(OTHER_AF));
                }
            }
            let mut w = xlsx::load(&path).unwrap();
            let page_change = matches!(mode, "page" | "rewrite");
            let filter_change = matches!(mode, "filter" | "rewrite");
            let s = w.sheet_mut(0);
            if page_change {
                s.page.margins[0] = 0.5;
                s.page.header = "&CChanged".into();
                s.page_dirty = true;
            }
            if filter_change {
                s.filter = None;
                s.filter_dirty = true;
            }
            if matches!(mode, "cell" | "rewrite") {
                s.set(1, 0, number(42.));
            }
            if mode == "rewrite" {
                add_validation(s);
            }
            w.dirty = true;
            save(&path, &mut w);
            let inspect = || {
                let out = xml(&path, PART);
                assert!(out.contains(&expected), "{mode}, {rows}");
                if foreign {
                    assert!(out.contains(OTHER_AF) && out.contains(OTHER_MARGIN));
                }
                let d = Document::parse(&out).unwrap();
                let root = d.root_element();
                let filters: Vec<_> = root
                    .children()
                    .filter(|c| c.has_tag_name((NS, "autoFilter")))
                    .collect();
                assert_eq!(filters.len(), usize::from(!filter_change));
                if !filter_change {
                    assert_eq!(plain(filters[0], "ref"), Some("A1:A3"));
                }
                let margin = plain(one(root, NS, "pageMargins"), "left")
                    .unwrap()
                    .parse::<f64>()
                    .unwrap()
                    * 72.;
                let points: f64 = if page_change { 36. } else { 64. };
                assert!((margin - points).abs() < 0.01);
                let header = one(one(root, NS, "headerFooter"), NS, "oddHeader");
                assert_eq!(
                    header.text(),
                    Some(if page_change { "&CChanged" } else { "&CPrimary" })
                );
                let loaded = xlsx::load(&path).unwrap();
                assert!(!loaded.load_incomplete);
                if rows > 3 {
                    assert_eq!(loaded.sheet(0).value(rows - 1, 0), Value::Number(rows as f64));
                }
                let amount = if matches!(mode, "cell" | "rewrite") {
                    42.
                } else {
                    12.
                };
                assert_eq!(loaded.sheet(0).value(1, 0), Value::Number(amount));
            };
            inspect();
            w.sheet_mut(0).set(0, 3, number(438.));
            save(&path, &mut w);
            inspect();
            let out = path.with_extension("copy.xlsx");
            xlsx::save_atomic(&out, &xlsx::load(&path).unwrap()).unwrap();
            assert!(xml(&out, PART).contains(&expected));
        }
    }
}
