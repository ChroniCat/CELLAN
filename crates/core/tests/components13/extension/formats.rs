//! Small files assembled independently of the styles writer.
use super::*;
use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Dxf};
use std::io::Write as _;

const STYLE_MIME: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml";

fn seed(p: &Path, styles: bool, spaced: bool, precision: bool) {
    let mut z = zip::ZipWriter::new(fs::File::create_new(p).unwrap());
    let mut add = |name: &str, raw: String| {
        Document::parse(&raw).unwrap();
        z.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(raw.as_bytes()).unwrap();
    };
    let mut extra_rel = String::new();
    let mut extra_type = String::new();
    let mut extra_cells = "";
    if styles {
        extra_rel = format!(r#"<Relationship Id="rId2" Type="{REL}/styles" Target="styles.xml"/>"#);
        extra_type = format!(r#"<Override PartName="/xl/styles.xml" ContentType="{STYLE_MIME}"/>"#);
        extra_cells =
            r#"<c r="B1" s="1"><v>123.4567</v></c><c r="C1"><f>B1+1</f><v>124.4567</v></c>"#;
        let fmt = if spaced {
            r#"numFmtId = "164""#
        } else {
            r#"numFmtId="164""#
        };
        add(
            "xl/styles.xml",
            format!(
                concat!(
                    r#"<styleSheet xmlns="{ns}"><numFmts count="1"><numFmt {fmt} formatCode="0.0000"/></numFmts>"#,
                    r#"<fonts count="1"><font><sz val="11"/><name val="Calibri"/></font></fonts>"#,
                    r#"<fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills>"#,
                    r#"<borders count="1"><border><left/><right/><top/><bottom/><diagonal/></border></borders>"#,
                    r#"<cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>"#,
                    r#"<cellXfs count="2"><xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/>"#,
                    r#"<xf {fmt} fontId="0" fillId="0" borderId="0" xfId="0" applyNumberFormat="1"/></cellXfs>"#,
                    r#"<cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles></styleSheet>"#
                ),
                ns = NS,
                fmt = fmt
            ),
        );
    }
    add(
        "_rels/.rels",
        format!(
            r#"<Relationships xmlns="{PKG}"><Relationship Id="rId1" Type="{REL}/officeDocument" Target="{WB}"/></Relationships>"#
        ),
    );
    add(
        WB,
        format!(
            r#"<workbook xmlns="{NS}" xmlns:r="{REL}"><sheets><sheet name="Data" sheetId="1" r:id="rId1"/></sheets><calcPr calcId="190000" calcMode="auto" fullPrecision="{}"/></workbook>"#,
            u8::from(!precision)
        ),
    );
    add(
        &rels(WB),
        format!(
            r#"<Relationships xmlns="{PKG}"><Relationship Id="rId1" Type="{REL}/worksheet" Target="worksheets/sheet1.xml"/>{extra_rel}</Relationships>"#
        ),
    );
    add(
        "xl/worksheets/sheet1.xml",
        format!(
            r#"<worksheet xmlns="{NS}"><sheetData><row r="1"><c r="A1"><v>0.12</v></c>{extra_cells}</row></sheetData></worksheet>"#
        ),
    );
    let mime = "application/vnd.openxmlformats-officedocument.spreadsheetml";
    add(
        CT,
        format!(
            r#"<Types xmlns="{TYPES}"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/{WB}" ContentType="{mime}.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="{mime}.worksheet+xml"/>{extra_type}</Types>"#
        ),
    );
    z.finish().unwrap();
}

fn change_a1(w: &mut Workbook, format: &str) {
    let mut style = w.styles.get(w.sheet(0).style_of(0, 0)).clone();
    style.format = format.into();
    let sid = w.styles.intern(style);
    w.sheet_mut(0).set_style(0, 0, sid);
    w.dirty = true;
}

fn styles_xml(p: &Path) -> String {
    let part = related(p, WB, "styles", None);
    check_type(p, &part, STYLE_MIME);
    xml(p, &part)
}

fn cell<'a, 'i>(root: Node<'a, 'i>, pos: &str) -> Node<'a, 'i> {
    let cells = child(root, NS, "sheetData")
        .children()
        .filter(|c| c.has_tag_name((NS, "row")))
        .flat_map(|r| r.children())
        .filter(|c| c.has_tag_name((NS, "c")) && attr(*c, "r") == Some(pos));
    one(cells, pos)
}

#[test]
fn styles_210_224_first_dxf_or_xf_creates_one_reachable_style_table() {
    verify_styles(&["c", "b", "cx", "xc"]);
}

#[test]
fn styles_224_first_number_format_reaches_the_actual_style_table() {
    verify_styles(&["x"]);
}

fn verify_styles(orders: &[&str]) {
    let d = tempfile::tempdir().unwrap();
    for existing in [false, true] {
        for &edits in orders {
            let p = d.path().join(format!("style-{existing}-{edits}.xlsx"));
            seed(&p, existing, false, false);
            let mut w = checked_load(&p);
            assert_eq!(parts(&p).iter().any(|k| k == "xl/styles.xml"), existing);
            let (mut cf, mut xf) = (false, false);
            for edit in edits.chars() {
                if matches!(edit, 'c' | 'b') {
                    let s = w.sheet_mut(0);
                    s.cf.dxfs.push(Dxf {
                        fill: Some([251, 17, 39]),
                        ..Default::default()
                    });
                    s.cf.blocks.push(CfBlock {
                        ranges: vec![(0, 0, 0, 0)],
                        rules: vec![CfRule {
                            kind: CfKind::CellIs {
                                op: CfOp::Greater,
                                a: "0".into(),
                                b: String::new(),
                                dxf: 0,
                            },
                            stop: false,
                            priority: 1,
                        }],
                        ..Default::default()
                    });
                    s.cf_dirty = true;
                    w.dirty = true;
                    cf = true;
                }
                if matches!(edit, 'x' | 'b') {
                    change_a1(&mut w, "0.00%");
                    xf = true;
                }
                save(&p, &mut w);
                let raw = styles_xml(&p);
                let doc = Document::parse(&raw).unwrap();
                let styles = doc.root_element();
                assert!(styles.has_tag_name((NS, "styleSheet")));
                let ws = xml(&p, &named_sheet(&p, "Data"));
                let grid = Document::parse(&ws).unwrap();
                let root = grid.root_element();
                let fresh = checked_load(&p);
                if xf {
                    let idx = attr(cell(root, "A1"), "s")
                        .unwrap()
                        .parse::<usize>()
                        .unwrap();
                    let target = child(styles, NS, "cellXfs")
                        .children()
                        .filter(|n| n.has_tag_name((NS, "xf")))
                        .nth(idx)
                        .expect("missing cell XF");
                    assert_ne!(attr(target, "numFmtId"), Some("0"));
                    assert_eq!(fresh.display_cell(0, 0, 0), "12.00%");
                }
                if cf {
                    let rule = child(child(root, NS, "conditionalFormatting"), NS, "cfRule");
                    let idx = attr(rule, "dxfId").unwrap().parse::<usize>().unwrap();
                    let target = child(styles, NS, "dxfs")
                        .children()
                        .filter(|n| n.has_tag_name((NS, "dxf")))
                        .nth(idx)
                        .expect("missing DXF");
                    assert!(target.descendants().any(|n| {
                        n.tag_name().namespace() == Some(NS)
                            && attr(n, "rgb")
                                .is_some_and(|c| c.to_ascii_uppercase().ends_with("FB1127"))
                    }));
                    assert_eq!(fresh.sheet(0).cf.dxfs[idx].fill, Some([251, 17, 39]));
                    assert_eq!(fresh.sheet(0).cf.blocks.len(), 1);
                }
            }
        }
    }
}

#[test]
fn style_222_setting_a1_never_reuses_b1s_custom_format_or_rounds_its_amount() {
    let d = tempfile::tempdir().unwrap();
    for precision in [false, true] {
        for (spaced, single) in [(false, false), (true, false), (true, true)] {
            let p = d
                .path()
                .join(format!("format-{precision}-{spaced}-{single}.xlsx"));
            seed(&p, true, spaced, precision);
            if single {
                let part = related(&p, WB, "styles", None);
                let changed = styles_xml(&p).replace(r#"numFmtId = "164""#, "numFmtId = '164'");
                assert_eq!(changed.matches("numFmtId = '164'").count(), 2);
                append_entry(&p, &part, changed.as_bytes()).unwrap();
            }
            let check = |w: &mut Workbook| {
                assert_eq!(w.precision_as_displayed, precision);
                assert_eq!(w.styles.get(w.sheet(0).style_of(0, 1)).format, "0.0000");
                assert!(w.sheet(0).formula_of(0, 2).is_some());
                recalc_all_force(w);
                for (col, amount) in [(1, 123.4567), (2, 124.4567)] {
                    let Value::Number(value) = w.sheet(0).value(0, col) else {
                        panic!("numeric amount required")
                    };
                    assert!((value - amount).abs() < 1e-9);
                }
            };
            let mut w = checked_load(&p);
            check(&mut w);
            change_a1(&mut w, "0.0");
            let receipt = xlsx::save_atomic_with_receipt(&p, &w).unwrap();
            eprintln!(
                "222 spaced={spaced} precision={precision} used_delta={}",
                receipt.used_cell_delta
            );
            receipt.adopt_document(&mut w, &p, true);
            let mut opened = checked_load(&p);
            for pass in 1..=2 {
                if pass == 2 {
                    opened.sheet_mut(0).set(1, 3, number(9.));
                    opened.dirty = true;
                    save(&p, &mut opened);
                    opened = checked_load(&p);
                    assert_eq!(opened.sheet(0).value(1, 3), Value::Number(9.));
                }
                let styles = styles_xml(&p);
                let doc = Document::parse(&styles).unwrap();
                let mut by_id = std::collections::HashMap::new();
                for f in child(doc.root_element(), NS, "numFmts")
                    .children()
                    .filter(|f| f.has_tag_name((NS, "numFmt")))
                {
                    let id = attr(f, "numFmtId").unwrap().parse::<u16>().unwrap();
                    assert!(
                        by_id.insert(id, attr(f, "formatCode").unwrap()).is_none(),
                        "duplicate numFmtId {id}"
                    );
                }
                let ws = xml(&p, &named_sheet(&p, "Data"));
                let sheet = Document::parse(&ws).unwrap();
                let xf = child(doc.root_element(), NS, "cellXfs");
                for (addr, expected) in [("A1", "0.0"), ("B1", "0.0000")] {
                    let idx = attr(cell(sheet.root_element(), addr), "s")
                        .unwrap()
                        .parse::<usize>()
                        .unwrap();
                    let row = xf
                        .children()
                        .filter(|n| n.has_tag_name((NS, "xf")))
                        .nth(idx)
                        .unwrap();
                    let id = attr(row, "numFmtId").unwrap().parse::<u16>().unwrap();
                    assert_eq!(
                        by_id.get(&id).copied(),
                        Some(expected),
                        "bad association at {addr}"
                    );
                }
                for (addr, expected) in [("B1", 123.4567), ("C1", 124.4567)] {
                    let v = child(cell(sheet.root_element(), addr), NS, "v")
                        .text()
                        .unwrap();
                    assert!(
                        (v.parse::<f64>().unwrap() - expected).abs() < 1e-9,
                        "{addr} pass {pass}"
                    );
                }
                check(&mut opened);
            }
        }
    }
}

#[test]
fn compact_226_unused_xfs_keep_the_live_named_style_in_both_index_spaces() {
    use sheetcore::workbook_slim::{SlimOptions, analyze_workbook_with_disk, build_slim_intent};
    let dir = tempfile::tempdir().unwrap();
    for (compact, second) in [(false, false), (true, false), (false, true), (true, true)] {
        let p = dir.path().join(format!("named-{compact}-{second}.xlsx"));
        seed(&p, true, false, false);
        // The used style may belong only to the second sheet.
        if second {
            replace(
                &p,
                WB,
                "<sheets>",
                r#"<sheets><sheet name="Cover" sheetId="2" r:id="rId3"/>"#,
            );
            relate_workbook(&p, "rId3", "worksheet", "worksheets/sheet2.xml");
            let cover = "xl/worksheets/sheet2.xml";
            declare(
                &p,
                cover,
                "application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml",
            );
            let body = format!(
                r#"<worksheet xmlns="{NS}"><sheetData><row r="1"><c r="A1"><v>72</v></c></row></sheetData></worksheet>"#
            );
            append_entry(&p, cover, body.as_bytes()).unwrap();
        }
        let styles = related(&p, WB, "styles", None);
        let part = named_sheet(&p, "Data");
        replace(
            &p,
            &part,
            r#"<c r="A1"><v>0.12</v></c>"#,
            if second {
                r#"<c r="A1" s="13"><v>0.70</v></c>"#
            } else {
                r#"<c r="A1" s="2"><v>0.70</v></c>"#
            },
        );
        // The old XF 2 is the first occurrence. Force remapping of three later
        // aliases (column, row, cell) on the non-leading worksheet as well.
        if second {
            replace(
                &p,
                &part,
                "<sheetData>",
                r#"<cols><col min="6" max="6" width="13" customWidth="1" style="11"/></cols><sheetData>"#,
            );
            replace(
                &p,
                &part,
                "</sheetData>",
                r#"<row r="5" s="12" customFormat="1"><c r="D5" s="12"><v>0.20</v></c></row></sheetData>"#,
            );
        }
        let mut style = styles_xml(&p);
        let xf = r#"<xf numFmtId="10" fontId="0" fillId="0" borderId="0"/>"#;
        let live = r#"<xf numFmtId="10" fontId="0" fillId="0" borderId="0" xfId="1" applyNumberFormat="1"/>"#;
        style = style
            .replace(r#"<cellStyleXfs count="1">"#, r#"<cellStyleXfs count="2">"#)
            .replace("</cellStyleXfs>", &format!("{xf}</cellStyleXfs>"))
            .replace(r#"<cellStyles count="1">"#, r#"<cellStyles count="2">"#)
            .replace(
                "</cellStyles>",
                r#"<cellStyle name="FinanceTotal" xfId="1"/></cellStyles>"#,
            )
            .replace(r#"<cellXfs count="2">"#, r#"<cellXfs count="14">"#)
            .replace(
                "</cellXfs>",
                &format!("{}{}{}", live, live.repeat(11), "</cellXfs>"),
            );
        append_entry(&p, &styles, style.as_bytes()).unwrap();
        let check = || {
            let raw = styles_xml(&p);
            let doc = Document::parse(&raw).unwrap();
            let base = doc.root_element();
            let parent = one(
                child(base, NS, "cellStyles").children().filter(|n| {
                    n.has_tag_name((NS, "cellStyle")) && attr(*n, "name") == Some("FinanceTotal")
                }),
                "FinanceTotal",
            );
            let idx =
                |n: Node<'_, '_>, name: &str| attr(n, name).unwrap().parse::<usize>().unwrap();
            let slot = idx(parent, "xfId");
            let named = child(base, NS, "cellStyleXfs")
                .children()
                .filter(|n| n.has_tag_name((NS, "xf")))
                .nth(slot)
                .unwrap();
            assert_eq!(idx(named, "numFmtId"), 10);
            let raw = xml(&p, &named_sheet(&p, "Data"));
            let sheet = Document::parse(&raw).unwrap();
            let ix = idx(cell(sheet.root_element(), "A1"), "s");
            let xfs = child(base, NS, "cellXfs");
            let live = xfs
                .children()
                .filter(|n| n.has_tag_name((NS, "xf")))
                .nth(ix)
                .unwrap();
            assert_eq!(idx(live, "xfId"), slot);
            assert_eq!(idx(live, "numFmtId"), 10);
            if second {
                for (k, loc, coord, style) in [
                    ("row", "r", "5", "s"),
                    ("c", "r", "D5", "s"),
                    ("col", "min", "6", "style"),
                ] {
                    let source = one(
                        sheet.descendants().filter(|n| {
                            n.has_tag_name((NS, k)) && attr(*n, loc) == Some(coord)
                        }),
                        k,
                    );
                    let alias = idx(source, style);
                    let xf = xfs
                        .children()
                        .filter(|n| n.has_tag_name((NS, "xf")))
                        .nth(alias)
                        .unwrap_or_else(|| panic!("old {k} style {alias} survived mapping"));
                    assert_eq!(idx(xf, "xfId"), slot, "{k}");
                    assert_eq!(idx(xf, "numFmtId"), 10, "{k}");
                }
            }

            let reopened = checked_load(&p);
            if second {
                assert_eq!(reopened.sheet(0).value(0, 0), Value::Number(72.));
            }
            let pos = if second { 1 } else { 0 };
            assert_eq!(reopened.sheet(pos).name, "Data");
            assert_eq!(reopened.display_cell(pos, 0, 0), "70.00%");
            let n = xfs
                .children()
                .filter(|n| n.has_tag_name((NS, "xf")))
                .count();
            assert_eq!(n, idx(xfs, "count"));
            n
        };
        assert_eq!(check(), 14);
        let mut w = checked_load(&p);
        if compact {
            let analysis = analyze_workbook_with_disk(&w);
            assert!(analysis.total_redundant_styles() > 0);
            let opts = SlimOptions {
                clean_styles: true,
                clean_ghost_ranges: false,
                compress_images: false,
                dedup_media: false,
                clean_orphan_cell_images: false,
                clean_broken_names: false,
                clean_unreferenced_names: false,
                auto_backup: false,
                ..Default::default()
            };
            let intent = build_slim_intent(&w, &analysis, &opts, &[]);
            let _commit = WorkbookTx::execute_with_label(
                &mut w,
                TxIntent::WorkbookSlim(Box::new(intent)),
                Some("合成样式清理".to_owned()),
                (0, 0, 0),
            )
            .unwrap();
            assert!(w.save_compaction.styles);
        } else {
            w.sheet_mut(0).set(1, 3, number(99.));
            w.dirty = true;
        }
        save(&p, &mut w);
        let n = check();
        if compact {
            assert!(n < 14, "compaction was reported but not applied");
        }
        w.sheet_mut(0).set(1, 3, number(101.));
        w.dirty = true;
        save(&p, &mut w);
        check();
    }
}

#[test]
fn rules_123_textual_flags_average_bounds_and_exclusive_icons_survive_local_addition() {
    use sheetcore::cf::{CfStats, compute_stats, overlay_at};
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("flags.xlsx");
    seed(&p, true, false, false);
    let style = related(&p, WB, "styles", None);
    replace(
        &p,
        &style,
        "</styleSheet>",
        concat!(
            r#"<dxfs count="1"><dxf><fill><patternFill><bgColor rgb="FFFF0011"/>"#,
            "</patternFill></fill></dxf></dxfs></styleSheet>"
        ),
    );
    let part = named_sheet(&p, "Data");
    let mut body = format!(r#"<worksheet xmlns="{NS}"><sheetData>"#);
    for r in 1..=5 {
        body.push_str(&format!(r#"<row r="{r}">"#));
        for c in 'A'..='I' {
            body.push_str(&format!(r#"<c r="{c}{r}"><v>{r}</v></c>"#));
        }
        body.push_str("</row>");
    }
    body.push_str("</sheetData>");
    for (idx, spec) in [
        r#"type="aboveAverage" aboveAverage="false""#,
        r#"type="aboveAverage" aboveAverage="0""#,
        r#"type="aboveAverage" equalAverage="1""#,
        r#"type="aboveAverage" stdDev="2""#,
        r#"type="top10" rank="20" bottom="true" percent="true""#,
        r#"type="top10" rank="20" bottom="1" percent="1""#,
    ]
    .into_iter()
    .enumerate()
    {
        let c = (b'A' + idx as u8) as char;
        body.push_str(&format!(r#"<conditionalFormatting sqref="{c}1:{c}5"><cfRule {spec} dxfId="0" priority="{}"/></conditionalFormatting>"#,idx+1));
    }
    for (c, priority, gte) in [("H", 7, 1), ("I", 8, 0)] {
        body.push_str(&format!(r#"<conditionalFormatting sqref="{c}1:{c}5"><cfRule type="iconSet" priority="{priority}"><iconSet iconSet="3Arrows"><cfvo type="num" val="1"/><cfvo type="num" val="3" gte="{gte}"/><cfvo type="num" val="5"/></iconSet></cfRule></conditionalFormatting>"#));
    }
    body.push_str("</worksheet>");
    append_entry(&p, &part, body.as_bytes()).unwrap();
    let check = |w: &Workbook| {
        let sh = w.sheet(0);
        let mut stats = CfStats::default();
        compute_stats(&sh.cf, sh, &mut stats);
        let overlay = |r, c| overlay_at(&sh.cf, &stats, sh, r, c, |_, _, _| false);
        for (c, want) in ["11000", "11000", "00111", "00000", "10000", "10000"]
            .into_iter()
            .enumerate()
        {
            let bits = (0..5)
                .map(|r| {
                    if overlay(r, c as u32).fill.is_some() {
                        '1'
                    } else {
                        '0'
                    }
                })
                .collect::<String>();
            assert_eq!(bits, want, "column {c}");
        }
        assert_eq!(overlay(2, 7).icon.unwrap().idx, 1);
        assert_eq!(overlay(2, 8).icon.unwrap().idx, 0);
    };
    let mut w = checked_load(&p);
    // Save before the first semantic assertion, so one baseline run also yields the rewritten XML.
    let prior = w.clone();
    let s = w.sheet_mut(0);
    s.cf.blocks.push(CfBlock {
        ranges: vec![(0, 10, 4, 10)],
        rules: vec![CfRule {
            kind: CfKind::CellIs {
                op: CfOp::Greater,
                a: "0".into(),
                b: String::new(),
                dxf: 0,
            },
            stop: false,
            priority: 9,
        }],
        ..Default::default()
    });
    s.cf_dirty = true;
    w.dirty = true;
    save(&p, &mut w);
    let out = xml(&p, &named_sheet(&p, "Data"));
    let d = Document::parse(&out).unwrap();
    let rule = |range: &str| {
        child(
            one(
                d.root_element().children().filter(|n| {
                    n.has_tag_name((NS, "conditionalFormatting"))
                        && attr(*n, "sqref") == Some(range)
                }),
                range,
            ),
            NS,
            "cfRule",
        )
    };
    assert_eq!(attr(rule("K1:K5"), "type"), Some("cellIs"));
    assert!(matches!(
        attr(rule("A1:A5"), "aboveAverage"),
        Some("0" | "false")
    ));
    assert!(matches!(
        attr(rule("C1:C5"), "equalAverage"),
        Some("1" | "true")
    ));
    assert_eq!(attr(rule("D1:D5"), "stdDev"), Some("2"));
    for key in ["bottom", "percent"] {
        assert!(matches!(attr(rule("E1:E5"), key), Some("1" | "true")));
    }
    let threshold = child(rule("I1:I5"), NS, "iconSet")
        .children()
        .filter(|n| n.has_tag_name((NS, "cfvo")))
        .nth(1)
        .unwrap();
    assert!(matches!(attr(threshold, "gte"), Some("0" | "false")));
    check(&prior);
    check(&checked_load(&p));
}
