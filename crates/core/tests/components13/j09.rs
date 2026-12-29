use super::*;
use sheetcore::{backup::vault::preview_ooxml_file, formula::recalc_all_force, style::CellStyle};

const STD: &str = "xl/sharedStrings.xml";
const MOVED: &str = "xl/strings/Terms.xml";
const MIME: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml";
const TAIL: &str = r#"<extLst><ext uri="{AF914B29-E113-4117-8E15-F3A386E77E88}"><p:info xmlns:p="urn:sheet-demo" units="cases"/></ext></extLst>"#;

fn seed(p: &Path, target: &str, old_standard: bool, items: Option<&str>, read: bool) {
    let mut w = Workbook::new_blank();
    let sh = w.sheet_mut(0);
    sh.name = "Orders".into();
    sh.set(0, 0, number(17.));
    sh.set(0, 1, number(112.));
    xlsx::save_atomic(p, &w).unwrap();
    assert!(read_part_file(p, STD).is_none());
    relate_workbook(
        p,
        "rId98",
        "sharedStrings",
        target.strip_prefix("xl/").unwrap(),
    );
    if let Some(items) = items {
        declare(p, target, MIME);
        let sst = format!(r#"<sst xmlns="{NS}">{items}{TAIL}</sst>"#);
        append_entry(p, target, sst.as_bytes()).unwrap();
    }
    if old_standard {
        assert_ne!(target, STD);
        declare(p, STD, MIME);
        let orphan = format!(r#"<sst xmlns="{NS}"><si><t>N01</t></si><si><t>N02</t></si></sst>"#);
        append_entry(p, STD, orphan.as_bytes()).unwrap();
    }
    if read {
        let part = named_sheet(p, "Orders");
        let sheet = xml(p, &part);
        let d = Document::parse(&sheet).unwrap();
        let old = child(d.root_element(), NS, "sheetData");
        let rows = r#"<sheetData><row r="1"><c r="A1" t="s"><v>1</v></c><c r="B1"><f>IF(A1="East",112,779)</f><v>112</v></c></row></sheetData>"#;
        replace(p, &part, &sheet[old.range()], rows);
    }
}

fn simple_text(n: Node<'_, '_>) -> String {
    let mut text = String::new();
    for child_node in n.children() {
        if child_node.has_tag_name((NS, "t")) {
            text.push_str(child_node.text().unwrap_or(""));
        } else if child_node.has_tag_name((NS, "r")) {
            text.push_str(child(child_node, NS, "t").text().unwrap_or(""));
        }
    }
    text
}

fn resolve_a1(p: &Path, expected_part: &str, expected: &str, first: &str) {
    let target = related(p, WB, "sharedStrings", None);
    assert_eq!(target, expected_part);
    check_type(p, &target, MIME);
    let raw = xml(p, &target);
    let d = Document::parse(&raw).unwrap();
    let root = d.root_element();
    assert!(root.has_tag_name((NS, "sst")));
    assert_eq!(
        root.children()
            .filter(|n| n.is_element())
            .next_back()
            .unwrap()
            .tag_name()
            .name(),
        "extLst"
    );
    assert_eq!(raw.matches(TAIL).count(), 1);
    let table = root
        .children()
        .filter(|n| n.has_tag_name((NS, "si")))
        .map(simple_text)
        .collect::<Vec<_>>();
    assert_eq!(table[0], first);
    let sh = xml(p, &named_sheet(p, "Orders"));
    let doc = Document::parse(&sh).unwrap();
    let grid = child(doc.root_element(), NS, "sheetData");
    let c = one(
        grid.children()
            .filter(|n| n.has_tag_name((NS, "row")))
            .flat_map(|r| r.children())
            .filter(|n| n.has_tag_name((NS, "c")) && attr(*n, "r") == Some("A1")),
        "A1",
    );
    match attr(c, "t") {
        Some("s") => {
            let index: usize = child(c, NS, "v").text().unwrap().parse().unwrap();
            assert_eq!(
                table[index], expected,
                "relationship selects {target} index {index}"
            );
            if first == expected {
                assert_eq!(index, 0, "reuse the existing slot");
            }
        }
        Some("inlineStr") => assert_eq!(simple_text(child(c, NS, "is")), expected),
        other => panic!("unexpected text encoding {other:?}"),
    }
}

fn read_case(target: &str, orphan: bool, rich: bool) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("read.xlsx");
    let items = if rich {
        "<si><t>West</t></si ><si><r><t>Ea</t></r><r><rPr><b/></rPr><t>st</t></r></si>"
    } else {
        "<si><t>West</t></si ><si><t>East</t></si>"
    };
    seed(&p, target, orphan, Some(items), true);
    let old = (target != STD).then(|| read_part_file(&p, STD));
    for pass in 0..=1 {
        resolve_a1(&p, target, "East", "West");
        if let Some(old) = &old {
            assert_eq!(&read_part_file(&p, STD), old);
        }
        let mut w = checked_load(&p);
        assert_eq!(w.sheet(0).value(0, 0), Value::text("East"));
        assert_eq!(w.sheet(0).value(0, 1), Value::Number(112.));
        recalc_all_force(&mut w);
        assert_eq!(
            w.sheet(0).value(0, 1),
            Value::Number(112.),
            "a stale cache can hide 779"
        );
        if rich {
            let runs = w.sheet(0).rich.get(&(0, 0)).unwrap();
            assert!(runs.iter().any(|r| r.bold && r.text == "st"));
        }
        if pass == 0 {
            w.sheet_mut(0).set(3, 2, number(8.));
            save(&p, &mut w);
        } else {
            assert_eq!(w.sheet(0).value(3, 2), Value::Number(8.));
        }
    }
}

#[test]
fn sst_194_moved_relationship_survives_recalc_and_unrelated_save() {
    read_case(STD, false, false);
    read_case(MOVED, false, false);
}

#[test]
fn sst_194_rich_terms_win_over_orphan_at_conventional_path() {
    read_case(STD, false, true);
    read_case(MOVED, true, true);
}

#[test]
fn sst_194_window_reads_the_linked_terms_and_limits_columns() {
    for (target, orphan) in [(STD, false), (MOVED, false), (MOVED, true)] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("preview.xlsx");
        seed(
            &p,
            target,
            orphan,
            Some("<si><t>West</t></si><si><t>East</t></si>"),
            true,
        );
        let before = fs::read(&p).unwrap();
        let result = preview_ooxml_file(&p, None, 1, 1)
            .unwrap()
            .expect("fast preview");
        assert_eq!(result[0].rows.len(), 1);
        assert_eq!(result[0].rows[0], ["East"]);
        assert_eq!(fs::read(&p).unwrap(), before);
    }
}

#[test]
fn sst_194_missing_target_must_not_admit_or_preview_a_stale_value() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("absent.xlsx");
    seed(&p, MOVED, true, None, true);
    let before = fs::read(&p).unwrap();
    let (w, diag) = xlsx::load_diag(&p).expect("preserve the C14 recovery path");
    assert!(
        w.load_incomplete && diag.has_fatal(),
        "missing SST opened without a warning"
    );
    assert_ne!(w.sheet(0).value(0, 0), Value::text("N02"));
    assert!(xlsx::save_atomic(&p, &w).is_err(), "never overwrite a partial load");
    if let Ok(Some(sheets)) = preview_ooxml_file(&p, None, 1, 1) {
        assert!(
            !sheets
                .iter()
                .flat_map(|sh| &sh.rows)
                .flatten()
                .any(|v| v == "N02")
        );
    }
    assert_eq!(fs::read(&p).unwrap(), before);
}

fn write_case(target: &str, orphan: bool, quote: bool, text: &str) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("write.xlsx");
    // No t="s" in the input. Failure here cannot be explained by the #194 read bug.
    seed(&p, target, orphan, Some("<si><t>Old</t></si>"), false);
    let old = (target != STD).then(|| read_part_file(&p, STD));
    let mut w = checked_load(&p);
    let sid = w.styles.intern_with_quote(
        CellStyle {
            bold: !quote,
            ..Default::default()
        },
        quote,
    );
    w.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::text(text),
            formula: None,
        },
    );
    w.sheet_mut(0).set_style(0, 0, sid);
    for pass in 0..2 {
        if pass == 1 {
            w.sheet_mut(0).set(3, 2, number(98.));
        }
        save(&p, &mut w);
        resolve_a1(&p, target, text, "Old");
        if let Some(old) = &old {
            assert_eq!(&read_part_file(&p, STD), old);
        }
        let back = checked_load(&p);
        assert_eq!(back.sheet(0).value(0, 0), Value::text(text));
        let style = back.sheet(0).style_of(0, 0);
        assert_eq!(back.styles.quote_of(style), quote);
        assert_eq!(back.styles.get(style).bold, !quote);
        assert_eq!(back.sheet(0).value(0, 1), Value::Number(112.));
        if pass == 1 {
            assert_eq!(back.sheet(0).value(3, 2), Value::Number(98.));
        }
    }
}

#[test]
fn sst_231_quoted_new_is_addressable_through_the_declared_relationship() {
    write_case(STD, false, true, "New");
    write_case(MOVED, false, true, "New");
}

#[test]
fn sst_231_bold_new_and_reused_slot_leave_an_unrelated_member_untouched() {
    write_case(STD, false, false, "New");
    write_case(MOVED, true, false, "New");
    write_case(MOVED, true, true, "Old");
}

#[test]
fn sst_194_231_use_the_normalized_unique_link_or_stop_before_using_an_orphan() {
    let d = tempfile::tempdir().unwrap();
    for (n, uri) in ["../xl/strings/./Terms.xml", "/xl/strings/Terms.xml"]
        .into_iter()
        .enumerate()
    {
        let p = d.path().join(format!("terms-{n}.xlsx"));
        seed(
            &p,
            MOVED,
            true,
            Some("<si><t>West</t></si><si><t>East</t></si>"),
            true,
        );
        let location = rels(WB);
        replace(
            &p,
            &location,
            r#"Target="strings/Terms.xml""#,
            &format!(r#"xmlns:m="urn:foreign" m:Target="sharedStrings.xml" Target="{uri}""#),
        );
        let mut w = checked_load(&p);
        assert_eq!(w.sheet(0).value(0, 0), Value::text("East"));
        let untouched = read_part_file(&p, STD).unwrap();
        w.sheet_mut(0).set(1, 2, number(48.));
        save(&p, &mut w);
        let loaded = checked_load(&p);
        assert_eq!(loaded.sheet(0).value(0, 0), Value::text("East"));
        assert_eq!(loaded.sheet(0).value(1, 2), Value::Number(48.));
        assert_eq!(read_part_file(&p, STD).unwrap(), untouched);
        relate_workbook(&p, "rId99", "sharedStrings", "sharedStrings.xml");
        let unchanged = fs::read(&p).unwrap();
        if let Ok((b, diag)) = xlsx::load_diag(&p) {
            assert!(b.load_incomplete && diag.has_fatal());
            assert_ne!(b.sheet(0).value(0, 0), Value::text("N02"));
        }
        assert!(preview_ooxml_file(&p, None, 1, 1).ok().flatten().is_none());
        assert_eq!(fs::read(&p).unwrap(), unchanged);
    }
}
