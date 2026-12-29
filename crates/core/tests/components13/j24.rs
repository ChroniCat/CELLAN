use super::*;
use sheetcore::textbox::new_drawing_xml;

fn make(p: &Path, draw: &str) {
    let mut w = Workbook::new_blank();
    let sh = w.sheet_mut(0);
    sh.name = "Budget".into();
    sh.set(0, 0, number(71.));
    sh.textboxes.push(shape(2, "Base"));
    sh.textboxes_dirty = true;
    xlsx::save_atomic(p, &w).unwrap();
    let part = drawing(p, "Budget");
    Document::parse(draw).unwrap();
    append_entry(p, &part, draw.as_bytes()).unwrap();
}

fn anchor(xml: &str) -> &str {
    let d = Document::parse(xml).unwrap();
    &xml[child(d.root_element(), XDR, "twoCellAnchor").range()]
}

fn inspect(xml: &str, expected: &[(u32, &str)], branches: usize) {
    let d = Document::parse(xml).unwrap();
    let root = d.root_element();
    assert!(root.has_tag_name((XDR, "wsDr")));
    assert_eq!(
        root.children()
            .filter(|e| e.has_tag_name((XDR, "twoCellAnchor")))
            .count(),
        expected.len()
    );
    let physical = root
        .descendants()
        .filter(|n| n.has_tag_name((XDR, "twoCellAnchor")))
        .count();
    assert_eq!(
        physical,
        expected.len() + branches,
        "an alternative was dropped or copied"
    );
    for &(id, text) in expected {
        let id = id.to_string();
        let name = format!("S{id}");
        let a = one(
            root.children().filter(|n| {
                n.has_tag_name((XDR, "twoCellAnchor"))
                    && n.descendants().any(|c| {
                        c.has_tag_name((XDR, "cNvPr"))
                            && attr(c, "id") == Some(id.as_str())
                            && attr(c, "name") == Some(name.as_str())
                    })
            }),
            text,
        );
        let t = one(a.descendants().filter(|n| n.has_tag_name((A, "t"))), text);
        assert_eq!(t.text(), Some(text));
    }
}

fn alternate(reopen: bool) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("choice.xlsx");
    let main = new_drawing_xml(&[shape(2, "Main")]);
    let a = new_drawing_xml(&[shape(3, "Choice")]);
    let b = new_drawing_xml(&[shape(4, "Fallback")]);
    let compat = format!(
        r#"<mc:AlternateContent xmlns:mc="{MC}" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main"><mc:Choice Requires="x14">{}</mc:Choice><mc:Fallback>{}</mc:Fallback></mc:AlternateContent>"#,
        anchor(&a),
        anchor(&b)
    );
    let original = main.replace("</xdr:wsDr>", &format!("{compat}</xdr:wsDr>"));
    inspect(&original, &[(2, "Main")], 2);
    make(&p, &original);
    let mut w = checked_load(&p);
    for name in ["Budget7100", "Budget7200"] {
        let sh = w.sheet_mut(0);
        let text = one(
            sh.textboxes.iter_mut().filter(|t| t.name == "S2"),
            "direct shape",
        );
        text.text = name.into();
        sh.textboxes_dirty = true;
        save(&p, &mut w);
        let raw = xml(&p, &drawing(&p, "Budget"));
        inspect(&raw, &[(2, name)], 2);
        assert_eq!(raw.matches(compat.as_str()).count(), 1);
        let back = checked_load(&p);
        assert_eq!(
            one(
                back.sheet(0).textboxes.iter().filter(|t| t.name == "S2"),
                name
            )
            .text,
            name
        );
        // Either host may choose a different compatibility branch. No asserted screen count.
        if reopen {
            w = back;
        }
    }
    let sh = w.sheet_mut(0);
    sh.textboxes.retain(|t| t.name != "S2");
    sh.textboxes_dirty = true;
    save(&p, &mut w);
    let raw = xml(&p, &drawing(&p, "Budget"));
    inspect(&raw, &[], 2);
    assert_eq!(raw.matches(compat.as_str()).count(), 1);
    assert!(
        checked_load(&p)
            .sheet(0)
            .textboxes
            .iter()
            .all(|t| t.name != "S2")
    );
}

#[test]
fn drawing_1288_edit_twice_and_delete_direct_shape_keep_both_branches_once() {
    alternate(false);
}

#[test]
fn drawing_1288_edit_after_reopen_does_not_materialize_compatibility_shapes() {
    alternate(true);
}

fn whitespace_case(from: &str, separator: &str) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("space.xlsx");
    let seed = new_drawing_xml(&[shape(2, "Budget7100"), shape(3, "Keep")]);
    assert_eq!(seed.matches("<xdr:from>").count(), 2);
    assert_eq!(seed.matches("<xdr:twoCellAnchor ").count(), 2);
    let raw = seed.replacen("<xdr:from>", from, 1).replacen(
        "<xdr:twoCellAnchor ",
        &format!("<xdr:twoCellAnchor{separator}"),
        1,
    );
    inspect(&raw, &[(2, "Budget7100"), (3, "Keep")], 0);
    make(&p, &raw);
    let mut w = checked_load(&p);
    w.sheet_mut(0).set(0, 0, number(88.));
    save(&p, &mut w);
    inspect(
        &xml(&p, &drawing(&p, "Budget")),
        &[(2, "Budget7100"), (3, "Keep")],
        0,
    );
    for (id, text) in [(8, "Append"), (9, "Third")] {
        let mut w = checked_load(&p);
        let sh = w.sheet_mut(0);
        sh.textboxes.push(shape(id, text));
        sh.textboxes_dirty = true;
        save(&p, &mut w);
        let mut expected = vec![(2, "Budget7100"), (3, "Keep"), (8, "Append")];
        if id == 9 {
            expected.push((9, "Third"));
        }
        inspect(&xml(&p, &drawing(&p, "Budget")), &expected, 0);
        let back = checked_load(&p);
        assert_eq!(back.sheet(0).value(0, 0), Value::Number(88.));
        for (id, text) in expected {
            let tb = one(back.sheet(0).textboxes.iter().filter(|t| t.id == id), text);
            let want = shape(id, text);
            assert_eq!((tb.from, tb.to), (want.from, want.to));
            assert_eq!(tb.text, text);
        }
    }
    let mut w = checked_load(&p);
    w.sheet_mut(0).textboxes.retain(|t| t.id != 2);
    w.sheet_mut(0).textboxes_dirty = true;
    save(&p, &mut w);
    inspect(
        &xml(&p, &drawing(&p, "Budget")),
        &[(3, "Keep"), (8, "Append"), (9, "Third")],
        0,
    );
}

#[test]
fn drawing_1290_from_with_whitespace_and_local_declaration_keeps_budget_on_append() {
    whitespace_case("<xdr:from>", " ");
    whitespace_case("<xdr:from >", " ");
    whitespace_case(&format!(r#"<xdr:from xmlns:xdr="{XDR}">"#), " ");
}

#[test]
fn drawing_1290_anchor_accepts_line_break_or_tab_before_edit_as() {
    whitespace_case("<xdr:from>", "\n");
    whitespace_case("<xdr:from>", "\t");
}

#[test]
fn drawing_1290_unknown_and_unreadable_anchors_survive_direct_shape_delete() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("unowned.xlsx");
    let main = new_drawing_xml(&[shape(2, "Tracked")]);
    let extra = new_drawing_xml(&[shape(3, "Other")]);
    for (i, unowned) in [
        anchor(&extra).replace("<xdr:from>", r#"<xdr:from xmlns:xdr="urn:foreign">"#),
        anchor(&extra)
            .replace("<xdr:from>", r#"<xdr:from><xdr:extra/>"#)
            .replacen("<xdr:row>", "<xdr:row>?", 1),
        anchor(&extra).replace(
            "<xdr:twoCellAnchor ",
            r#"<xdr:twoCellAnchor xmlns:xdr="urn:foreign" "#,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        assert_ne!(unowned, anchor(&extra));
        let original = main.replace("</xdr:wsDr>", &format!("{unowned}</xdr:wsDr>"));
        make(&p, &original);
        let mut w = checked_load(&p);
        assert_eq!(w.sheet(0).textboxes.len(), 1, "case {i}");
        assert_eq!(w.sheet(0).textboxes[0].text, "Tracked");
        let sh = w.sheet_mut(0);
        sh.textboxes.clear();
        sh.textboxes_dirty = true;
        save(&p, &mut w);
        let raw = xml(&p, &drawing(&p, "Budget"));
        assert_eq!(raw.matches(&unowned).count(), 1, "case {i}");
        assert!(!raw.contains("Tracked"));
        assert!(checked_load(&p).sheet(0).textboxes.is_empty());
    }
}
