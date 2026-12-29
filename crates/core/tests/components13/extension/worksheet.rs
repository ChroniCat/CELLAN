//! Hand-built worksheet parts, no application I/O for source data, no print jobs.
use super::*;

fn shell(p: &Path) -> String {
    let mut w = Workbook::new_blank();
    w.sheet_mut(0).name = "Data".into();
    w.sheet_mut(0).set(0, 0, number(42.));
    xlsx::save_atomic(p, &w).unwrap();
    named_sheet(p, "Data")
}

fn put(p: &Path, part: &str, s: &str) {
    Document::parse(s).unwrap();
    append_entry(p, part, s.as_bytes()).unwrap();
}

#[test]
fn ignored_272_addition_leaves_the_prior_full_range_and_error_kind_intact() {
    let d = tempfile::tempdir().unwrap();
    for n in [4096, 4097, 4100] {
        for add in [false, true] {
            let p = d.path().join(format!("ignore-{n}-{add}.xlsx"));
            let part = shell(&p);
            let sqref = format!("B1:B{n}");
            put(
                &p,
                &part,
                &format!(
                    concat!(
                        r#"<worksheet xmlns="{}"><sheetData><row r="2"><c r="E2" t="inlineStr"><is><t>002893</t></is></c></row></sheetData>"#,
                        r#"<ignoredErrors><ignoredError sqref="{}" formulaRange="1"/></ignoredErrors></worksheet>"#
                    ),
                    NS, sqref
                ),
            );
            let mut w = checked_load(&p);
            assert!(w.sheet(0).ignored_errors.contains(&(0, 1)));
            if add {
                let sh = w.sheet_mut(0);
                sh.ignored_errors.insert((1, 4));
                sh.ignored_errors_dirty = true;
            }
            for v in [11., 12.] {
                w.sheet_mut(0).set(7, 8, number(v));
                w.dirty = true;
                save(&p, &mut w);
                let raw = xml(&p, &named_sheet(&p, "Data"));
                let doc = Document::parse(&raw).unwrap();
                let root = child(doc.root_element(), NS, "ignoredErrors");
                let n = one(
                    root.children().filter(|n| {
                        n.has_tag_name((NS, "ignoredError"))
                            && attr(*n, "sqref") == Some(sqref.as_str())
                    }),
                    "old ignored range",
                );
                assert!(matches!(attr(n, "formulaRange"), Some("1" | "true")));
                for kind in [
                    "numberStoredAsText",
                    "evalError",
                    "formula",
                    "emptyCellReference",
                ] {
                    assert!(
                        matches!(attr(n, kind), None | Some("0" | "false")),
                        "wrong kind {kind}"
                    );
                }
                let saved = checked_load(&p);
                assert_eq!(saved.sheet(0).ignored_errors.contains(&(1, 4)), add);
                assert_eq!(saved.sheet(0).value(7, 8), Value::Number(v));
                w = saved;
            }
        }
    }
}

#[test]
fn append_1298_sparkline_preserves_group_theme_colors_direction_and_custom_bounds() {
    use sheetcore::sparkline::{SparkKind, Sparkline};
    const X14: &str = "http://schemas.microsoft.com/office/spreadsheetml/2009/9/main";
    const XM: &str = "http://schemas.microsoft.com/office/excel/2006/main";
    let d = tempfile::tempdir().unwrap();
    for add in [false, true] {
        let p = d.path().join(format!("sparks-{add}.xlsx"));
        let mut w = Workbook::new_blank();
        let sh = w.sheet_mut(0);
        sh.name = "Data".into();
        for r in 0..2 {
            for c in 0..3 {
                sh.set(r, c, number(((r * 9 + 1) * (c + 1)) as f64));
            }
            sh.sparklines.push(Sparkline {
                r,
                c: 3,
                rect: (r, 0, r, 2),
                negative: true,
                high: true,
                ..Default::default()
            });
        }
        sh.sparklines_dirty = true;
        xlsx::save_atomic(&p, &w).unwrap();
        let part = named_sheet(&p, "Data");
        let template=xml(&p,&part)
          .replace("<x14:sparklineGroup ",r#"<x14:sparklineGroup manualMin="0" manualMax="100" minAxisType="custom" maxAxisType="custom" rightToLeft="1" "#)
          .replace(r#"colorSeries rgb="FF376092""#,r#"colorSeries theme="4""#)
          .replace(r#"colorNegative rgb="FFD00000""#,r#"colorNegative rgb="FF00FF00""#)
          .replace(r#"colorHigh rgb="FFD00000""#,r#"colorHigh rgb="FF0000FF""#);
        put(&p, &part, &template);
        let old_group = || {
            let raw = xml(&p, &named_sheet(&p, "Data"));
            let doc = Document::parse(&raw).unwrap();
            let g = one(
                doc.descendants().filter(|g| {
                    g.has_tag_name((X14, "sparklineGroup"))
                        && g.descendants()
                            .any(|m| m.has_tag_name((XM, "sqref")) && m.text() == Some("D1"))
                }),
                "group holding D1",
            );
            for (key, want) in [
                ("manualMin", "0"),
                ("manualMax", "100"),
                ("minAxisType", "custom"),
                ("maxAxisType", "custom"),
                ("rightToLeft", "1"),
            ] {
                assert_eq!(attr(g, key), Some(want));
            }
            assert_eq!(attr(child(g, X14, "colorSeries"), "theme"), Some("4"));
            assert_eq!(attr(child(g, X14, "colorHigh"), "rgb"), Some("FF0000FF"));
            assert_eq!(
                attr(child(g, X14, "colorNegative"), "rgb"),
                Some("FF00FF00")
            );
            let anchors = g
                .descendants()
                .filter(|n| n.has_tag_name((XM, "sqref")))
                .map(|n| n.text().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(anchors, ["D1", "D2"]);
            raw[g.range()].to_string()
        };
        let before = old_group();
        let mut w = checked_load(&p);
        assert_eq!(w.sheet(0).sparklines.len(), 2);
        if add {
            let s = w.sheet_mut(0);
            s.sparklines.push(Sparkline {
                r: 0,
                c: 7,
                rect: (0, 0, 0, 2),
                kind: SparkKind::Column,
                ..Default::default()
            });
            s.sparklines_dirty = true;
        }
        w.sheet_mut(0).set(0, 0, number(8.));
        w.dirty = true;
        save(&p, &mut w);
        assert_eq!(old_group(), before);
        let saved = checked_load(&p);
        assert_eq!(saved.sheet(0).sparklines.len(), 2 + usize::from(add));
        assert_eq!(saved.sheet(0).value(0, 0), Value::Number(8.));
    }
}

#[test]
fn page_1372_landscape_does_not_rewrite_automatic_or_prefixed_manual_breaks() {
    let d = tempfile::tempdir().unwrap();
    for (pre, decl) in [("", ""), ("x:", ":x")] {
        for man in [0, 1] {
            let p = d.path().join(format!("br-{}-{man}.xlsx", pre.len()));
            let part = shell(&p);
            let mut body = format!(
                r#"<{pre}worksheet xmlns{decl}="{NS}"><{pre}sheetData><{pre}row r="1"><{pre}c r="A1"><{pre}v>42</{pre}v></{pre}c></{pre}row></{pre}sheetData>"#
            );
            for (k, id, end) in [("rowBreaks", 3, 16383), ("colBreaks", 2, 1048575)] {
                body.push_str(&format!(r#"<{pre}{k} count="1" manualBreakCount="{man}"><{pre}brk id="{id}" min="0" max="{end}" man="{man}"/></{pre}{k}>"#));
            }
            body.push_str(&format!("</{pre}worksheet>"));
            put(&p, &part, &body);
            let mut w = checked_load(&p);
            let view = |w: &Workbook| {
                let s = &w.sheet(0).page;
                assert_eq!(s.row_breaks.contains(&3), man == 1);
                assert_eq!(s.col_breaks.contains(&2), man == 1);
            };
            view(&w);
            let sh = w.sheet_mut(0);
            sh.page.landscape = true;
            sh.page_dirty = true;
            w.dirty = true;
            save(&p, &mut w);
            let raw = xml(&p, &named_sheet(&p, "Data"));
            let d = Document::parse(&raw).unwrap();
            for (k, id, end) in [("rowBreaks", "3", "16383"), ("colBreaks", "2", "1048575")] {
                let group = child(d.root_element(), NS, k);
                assert_eq!(
                    attr(group, "manualBreakCount"),
                    Some(if man == 1 { "1" } else { "0" })
                );
                let b = child(group, NS, "brk");
                assert_eq!(attr(b, "id"), Some(id));
                assert_eq!(attr(b, "min"), Some("0"));
                assert_eq!(attr(b, "max"), Some(end));
                assert_eq!(matches!(attr(b, "man"), Some("1" | "true")), man == 1);
            }
            let b = checked_load(&p);
            view(&b);
            assert!(b.sheet(0).page.landscape);
        }
    }
}

#[test]
fn paper_286_changes_do_not_drop_print_area_union_members_or_local_scope() {
    let d = tempfile::tempdir().unwrap();
    for union in [false, true] {
        for mode in ["value", "width", "landscape"] {
            let p = d.path().join(format!("areas-{union}-{mode}.xlsx"));
            let part = shell(&p);
            let mut w = checked_load(&p);
            w.sheet_mut(0)
                .set(0, 0, sheetcore::wps_data::text_cell("North"));
            w.sheet_mut(0)
                .set(3, 4, sheetcore::wps_data::text_cell("South"));
            w.dirty = true;
            save(&p, &mut w);
            drop(w);
            let other = if union { ",'Data'!$D$3:$E$4" } else { "" };
            let name = format!(
                r#"<definedName name="_xlnm.Print_Area" localSheetId="0">'Data'!$A$1:$B$2{other}</definedName>"#
            );
            if xml(&p, WB).contains("</definedNames>") {
                replace(&p, WB, "</definedNames>", &format!("{name}</definedNames>"));
            } else {
                replace(
                    &p,
                    WB,
                    "</sheets>",
                    &format!("</sheets><definedNames>{name}</definedNames>"),
                );
            }
            let check = || {
                let raw = xml(&p, WB);
                let doc = Document::parse(&raw).unwrap();
                let n = one(
                    doc.descendants().filter(|n| {
                        n.has_tag_name((NS, "definedName"))
                            && attr(*n, "name") == Some("_xlnm.Print_Area")
                            && attr(*n, "localSheetId") == Some("0")
                    }),
                    "Print_Area",
                );
                assert_eq!(
                    n.text().unwrap().replace('\'', ""),
                    format!("Data!$A$1:$B$2{other}").replace('\'', "")
                );
            };
            check();
            let mut w = checked_load(&p);
            let sh = w.sheet_mut(0);
            if mode == "value" {
                sh.set(7, 8, number(18.));
            } else {
                if mode == "width" {
                    sh.page.margins[0] = 0.825;
                } else {
                    sh.page.landscape = true;
                }
                sh.page_dirty = true;
            }
            w.dirty = true;
            save(&p, &mut w);
            check();
            let after = checked_load(&p);
            match mode {
                "width" => assert!((after.sheet(0).page.margins[0] - 0.825).abs() < 0.0001),
                "landscape" => assert!(after.sheet(0).page.landscape),
                _ => assert_eq!(after.sheet(0).value(7, 8), Value::Number(18.)),
            }
            assert_eq!(named_sheet(&p, "Data"), part);
        }
    }
}

// Separate cross-check for the display projection. A pass on Print_Area alone
// must not be used as a substitute for the page layout actually visited.
#[test]
fn print_286_both_members_are_visible_in_the_in_memory_page_plan() {
    use sheetcore::print::{effective_page_setup, page_ops, paginate};
    let d = tempfile::tempdir().unwrap();
    for pair in [false, true] {
        let p = d.path().join(format!("layout-{pair}.xlsx"));
        let mut w = Workbook::new_blank();
        let sh = w.sheet_mut(0);
        sh.name = "Data".into();
        for (r, c, s) in [(0, 0, "North"), (3, 4, "South"), (1, 2, "Skipped")] {
            sh.set(r, c, sheetcore::wps_data::text_cell(s));
        }
        xlsx::save_atomic(&p, &w).unwrap();
        let second = if pair { ",'Data'!$D$3:$E$4" } else { "" };
        let def = format!(
            r#"<definedName name="_xlnm.Print_Area" localSheetId="0">'Data'!$A$1:$B$2{second}</definedName>"#
        );
        if xml(&p, WB).contains("</definedNames>") {
            replace(&p, WB, "</definedNames>", &format!("{def}</definedNames>"));
        } else {
            replace(
                &p,
                WB,
                "</sheets>",
                &format!("</sheets><definedNames>{def}</definedNames>"),
            );
        }
        let check = |b: &Workbook| {
            let layout = paginate(b.sheet(0), &effective_page_setup(b, 0));
            let mut seen = Vec::new();
            for idx in 0..layout.pages.len() {
                for text in &page_ops(b, 0, &layout, idx).texts {
                    if ["North", "South", "Skipped"]
                        .iter()
                        .any(|s| *s == text.text)
                    {
                        seen.push(text.text.clone());
                    }
                }
            }
            assert_eq!(
                seen,
                if pair {
                    vec!["North", "South"]
                } else {
                    vec!["North"]
                }
            );
        };
        let mut w = checked_load(&p);
        check(&w);
        w.sheet_mut(0).page.landscape = true;
        w.sheet_mut(0).page_dirty = true;
        w.dirty = true;
        save(&p, &mut w);
        check(&checked_load(&p));
    }
}

#[test]
fn verify_244_requires_legal_entities_within_the_root_in_saved_parts() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("entities.xlsx");
    let part = shell(&path);
    for (name, before, content, after, valid) in [
        ("mixed", "", "&amp;&#65;&#x41;", "", true),
        ("literal", "", "<![CDATA[&Other;]]>", "", true),
        ("before", "&amp;", "", "", false),
        ("after", "", "", "&#65;", false),
        ("undeclared", "", "&Other;", "", false),
    ] {
        let source = format!(
            r#"{before}<worksheet xmlns="{NS}"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>{content}</t></is></c></row></sheetData></worksheet>{after}"#
        );
        assert_eq!(Document::parse(&source).is_ok(), valid, "{name}");
        append_entry(&path, &part, source.as_bytes()).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let result = xlsx::verify_saved_package(&path);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(result.is_ok(), valid, "{name}: {result:?}");
    }

    // External hyperlink targets sometimes mix escaped and bare query separators.
    // These are inert strings in synthetic XML. Never open the hyperlink.
    let mixed = "https://example.invalid/?b=1&amp;c=2&d=3";
    let valid = "https://example.invalid/?b=1&amp;c=2&amp;d=3";
    for (case, kind, raw, expect) in [
        ("bare", "hyperlink", mixed, true),
        ("valid", "hyperlink", valid, true),
        ("other", "other", mixed, false),
        ("entity", "hyperlink", "https://example.invalid/?b=1&Unknown;", false),
    ] {
        let path = d.path().join(format!("old-link-{case}.xlsx"));
        shell(&path);
        let root = "_rels/.rels";
        let rel = xml(&path, root);
        let close = "</Relationships>";
        let target = format!(
            r#"<Relationship Id="rId99" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/{kind}" Target="{raw}" TargetMode="External"/>{close}"#
        );
        assert!(rel.contains(close));
        append_entry(&path, root, rel.replace(close, &target).as_bytes()).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert_eq!(xlsx::verify_saved_package(&path).is_ok(), case == "valid");
        let mut w = xlsx::load(&path).unwrap();
        w.sheet_mut(0).set(8, 3, number(91.));
        w.dirty = true;
        let result = xlsx::save_atomic(&path, &w);
        assert_eq!(result.is_ok(), expect, "{case}: {result:?}");
        if !expect {
            assert_eq!(std::fs::read(&path).unwrap(), before);
            assert_eq!(w.sheet(0).value(8, 3), Value::Number(91.));
            assert!(w.dirty);
            continue;
        }
        let after = xml(&path, root);
        let doc = Document::parse(&after).unwrap();
        let link = doc.descendants().find(|n| attr(*n, "Id") == Some("rId99")).unwrap();
        assert_eq!(attr(link, "Target"), Some("https://example.invalid/?b=1&c=2&d=3"));
        assert!(after.contains(valid));
        assert_eq!(checked_load(&path).sheet(0).value(8, 3), Value::Number(91.));
    }
}

#[test]
fn print_286_shifts_all_members_and_rejects_a_stale_single_area_edit() {
    use sheetcore::page::PageSetup;
    use sheetcore::sync::SheetMetaKind;
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("area-shifts.xlsx");
    let mut w = Workbook::new_blank();
    w.sheet_mut(0).name = "Data & O'Brien, North".into();
    let first = (0, 0, 1, 1);
    let second = (4, 3, 5, 5);
    let sh = w.sheet_mut(0);
    sh.set(0, 0, number(1.));
    sh.set(4, 3, number(2.));
    sh.page.print_area = Some(first);
    sh.page.print_area_union = vec![first, second];
    sh.page_dirty = true;
    xlsx::save_atomic(&p, &w).unwrap();
    let mut w = checked_load(&p);
    let page = w.sheet(0).page.clone();
    assert_eq!(page.print_areas(), &[first, second]);

    // Prior peers omit the optional list. Their first-only CAS cannot replace
    // an area list the host has changed, even if the first rectangle matches.
    let mut json = serde_json::to_value(&page).unwrap();
    json.as_object_mut()
        .unwrap()
        .remove("print_area_union")
        .unwrap();
    let legacy: PageSetup = serde_json::from_value(json).unwrap();
    assert_eq!(legacy.print_areas(), &[first]);
    let stale = SheetMetaKind::PageSetup {
        before: Box::new(legacy.clone()),
        after: Box::new(PageSetup {
            landscape: true,
            ..legacy
        }),
    };
    assert!(w.sheet_meta_admission(0, &stale).is_err());
    // A canonical state *from* a legacy host contains only that primary.
    // Replaying it and saving must not revive the discarded tail.
    let legacy_bytes = serde_json::to_string(&stale).unwrap();
    assert!(!legacy_bytes.contains("print_area_union"));
    let mut replica = w.clone();
    let single: SheetMetaKind = serde_json::from_str(&legacy_bytes).unwrap();
    assert_eq!(replica.apply_remote_peer_eq_meta(0, &single), (true, false));
    assert_eq!(replica.apply_remote_peer_eq_meta(0, &single), (false, false));
    assert_eq!(replica.sheet(0).page.print_areas(), &[first]);
    assert!(replica.sheet(0).page.print_area_union.is_empty());
    let only = d.path().join("old-primary.xlsx");
    save(&only, &mut replica);
    assert_eq!(checked_load(&only).sheet(0).page.print_areas(), &[first]);
    let exact = SheetMetaKind::PageSetup {
        before: Box::new(page.clone()),
        after: Box::new(PageSetup {
            landscape: true,
            ..page.clone()
        }),
    };
    let exact: SheetMetaKind =
        serde_json::from_slice(&serde_json::to_vec(&exact).unwrap()).unwrap();
    w.sheet_meta_admission(0, &exact).unwrap();
    assert!(w.apply_local_sheet_meta(0, &exact).is_some());
    w.sheet_mut(0).insert_rows(3, 2);
    assert_eq!(w.sheet(0).page.print_areas(), &[first, (6, 3, 7, 5)]);
    save(&p, &mut w);
    let mut w = checked_load(&p);
    assert!(w.sheet(0).page.landscape);
    assert_eq!(w.sheet(0).page.print_areas(), &[first, (6, 3, 7, 5)]);
    w.sheet_mut(0).delete_row_intervals(&[(0, 1)]);
    w.dirty = true;
    assert_eq!(w.sheet(0).page.print_areas(), &[second]);
    assert!(w.sheet(0).page.print_area_union.is_empty());
    save(&p, &mut w);
    let mut w = checked_load(&p);
    assert_eq!(w.sheet(0).page.print_areas(), &[second]);
    assert_eq!(w.sheet(0).value(4, 3), Value::Number(2.));
    let sh = w.sheet_mut(0);
    sh.page = page;
    sh.page.replace_print_area(Some(first));
    sh.page_dirty = true;
    w.dirty = true;
    save(&p, &mut w);
    let mut w = checked_load(&p);
    assert_eq!(w.sheet(0).page.print_areas(), &[first]);
    w.sheet_mut(0).page.replace_print_area(None);
    w.sheet_mut(0).page_dirty = true;
    w.dirty = true;
    save(&p, &mut w);
    assert!(checked_load(&p).sheet(0).page.print_areas().is_empty());
}
