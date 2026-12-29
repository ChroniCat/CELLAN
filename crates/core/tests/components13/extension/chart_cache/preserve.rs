use super::*;

fn stage(p: &Path, body: &str) {
    Document::parse(body).unwrap();
    append_entry(p, &chart_part(p), body.as_bytes()).unwrap();
}

fn roundtrip(p: &Path, title: bool, check: impl Fn(&Workbook, &str)) {
    let mut w = checked_load(p);
    check(&w, &xml(p, &chart_part(p)));
    let c = &mut w.sheet_mut(0).charts[0];
    let locked = c.lock_aspect;
    if title {
        c.title = "New revenue".into();
        c.content_dirty = true;
    } else {
        c.lock_aspect = !locked;
    }
    w.sheet_mut(0).charts_dirty = true;
    w.dirty = true;
    save(p, &mut w);
    let mut disk = checked_load(p);
    if title {
        assert_eq!(disk.sheet(0).charts[0].title, "New revenue");
    } else {
        assert_eq!(disk.sheet(0).charts[0].lock_aspect, !locked);
    }
    check(&disk, &xml(p, &chart_part(p)));
    disk.sheet_mut(0).set(8, 8, number(82.));
    disk.dirty = true;
    save(p, &mut disk);
    let again = checked_load(p);
    assert_eq!(again.sheet(0).value(8, 8), Value::Number(82.));
    check(&again, &xml(p, &chart_part(p)));
}

fn carrier(p: &Path) {
    fixture(
        p,
        ChartKind::Line,
        Series {
            cats: vec!["East".into(), "South".into()],
            vals: vec![10., 30.],
            ..Default::default()
        },
    );
}

#[test]
fn depth_1310_chart_title_never_flattens_a_three_axis_column_chart() {
    let d = tempfile::tempdir().unwrap();
    for title in [false, true] {
        let p = d.path().join(format!("3d-{title}.xlsx"));
        carrier(&p);
        let xml = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart><c:view3D><c:rotX val="15"/><c:rotY val="25"/></c:view3D><c:plotArea><c:bar3DChart><c:barDir val="col"/><c:grouping val="clustered"/><c:ser><c:idx val="0"/><c:order val="0"/><c:val><c:numRef><c:f>Data!$C$2:$C$3</c:f></c:numRef></c:val></c:ser><c:gapDepth val="160"/><c:axId val="1"/><c:axId val="2"/><c:axId val="3"/></c:bar3DChart><c:catAx><c:axId val="1"/><c:scaling/><c:axPos val="b"/><c:crossAx val="2"/></c:catAx><c:valAx><c:axId val="2"/><c:scaling/><c:axPos val="l"/><c:crossAx val="1"/></c:valAx><c:serAx><c:axId val="3"/><c:scaling/><c:axPos val="b"/><c:crossAx val="2"/></c:serAx></c:plotArea></c:chart></c:chartSpace>"#;
        stage(&p, xml);
        roundtrip(&p, title, |_, raw| {
            let doc = Document::parse(raw).unwrap();
            let chart = child(doc.root_element(), C, "chart");
            let view = child(chart, C, "view3D");
            assert_eq!(attr(child(view, C, "rotX"), "val"), Some("15"));
            assert_eq!(attr(child(view, C, "rotY"), "val"), Some("25"));
            let plot = child(chart, C, "plotArea");
            let bar = child(plot, C, "bar3DChart");
            assert!(!plot.children().any(|e| e.has_tag_name((C, "barChart"))));
            assert_eq!(attr(child(bar, C, "gapDepth"), "val"), Some("160"));
            let depth = attr(child(child(plot, C, "serAx"), C, "axId"), "val").unwrap();
            assert!(
                bar.children()
                    .any(|n| n.has_tag_name((C, "axId")) && attr(n, "val") == Some(depth))
            );
            let values = child(child(series_node(bar), C, "val"), C, "numRef");
            assert_eq!(child(values, C, "f").text(), Some("Data!$C$2:$C$3"));
        });
    }
}

#[test]
fn embedded_1314_title_keeps_the_package_and_chart_shape_references_reachable() {
    let d = tempfile::tempdir().unwrap();
    for title in [false, true] {
        let p = d.path().join(format!("memo-{title}.xlsx"));
        carrier(&p);
        let extra = d.path().join(format!("embed-{title}.xlsx"));
        let mut inner = Workbook::new_blank();
        inner.sheet_mut(0).set(0, 0, number(441.));
        xlsx::save_atomic(&extra, &inner).unwrap();
        let bytes = fs::read(&extra).unwrap();
        let part = chart_part(&p);
        let mut raw = xml(&p, &part);
        let end = raw.rfind("</c:chartSpace>").unwrap();
        let after_chart = raw.rfind("</c:chart>").unwrap();
        let pos = raw
            .rfind("<c:extLst>")
            .filter(|&i| i > after_chart)
            .unwrap_or(end);
        raw.insert_str(pos,r#"<c:externalData r:id="rId1"><c:autoUpdate val="0"/></c:externalData><c:userShapes r:id="rId2"/>"#);
        stage(&p, &raw);
        let shapes = r#"<cdr:userShapes xmlns:cdr="http://schemas.openxmlformats.org/drawingml/2006/chartDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><cdr:relSizeAnchor><cdr:from><cdr:x>0.25</cdr:x><cdr:y>0.25</cdr:y></cdr:from><cdr:to><cdr:x>0.6</cdr:x><cdr:y>0.6</cdr:y></cdr:to><cdr:sp><cdr:nvSpPr><cdr:cNvPr id="3" name="Peak"/><cdr:cNvSpPr/></cdr:nvSpPr><cdr:spPr><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></cdr:spPr><cdr:txBody><a:bodyPr/><a:p><a:r><a:t>Memo</a:t></a:r></a:p></cdr:txBody></cdr:sp></cdr:relSizeAnchor></cdr:userShapes>"#;
        let obj = "xl/embeddings/data.xlsx";
        let drawing = "xl/drawings/user1.xml";
        let obj_type = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
        let sh_type = "application/vnd.openxmlformats-officedocument.drawingml.chartshapes+xml";
        let rels_body = format!(
            r#"<Relationships xmlns="{PKG}"><Relationship Id="rId1" Type="{REL}/package" Target="../embeddings/data.xlsx"/><Relationship Id="rId2" Type="{REL}/chartUserShapes" Target="../drawings/user1.xml"/></Relationships>"#
        );
        append_entry(&p, &rels(&part), rels_body.as_bytes()).unwrap();
        append_entry(&p, obj, &bytes).unwrap();
        append_entry(&p, drawing, shapes.as_bytes()).unwrap();
        declare(&p, obj, obj_type);
        declare(&p, drawing, sh_type);
        roundtrip(&p, title, |_, raw| {
            let doc = Document::parse(raw).unwrap();
            let root = doc.root_element();
            let data = child(root, C, "externalData");
            let note = child(root, C, "userShapes");
            let owner = chart_part(&p);
            let target = related(
                &p,
                &owner,
                "package",
                Some(data.attribute((REL, "id")).unwrap()),
            );
            let memo = related(
                &p,
                &owner,
                "chartUserShapes",
                Some(note.attribute((REL, "id")).unwrap()),
            );
            check_type(&p, &target, obj_type);
            check_type(&p, &memo, sh_type);
            assert_eq!(attr(child(data, C, "autoUpdate"), "val"), Some("0"));
            assert_eq!(read_part_file(&p, &target).unwrap(), bytes);
            assert_eq!(xml(&p, &memo), shapes);
        });
    }
}

#[test]
fn filtered_1316_series_stays_out_of_the_two_visible_amounts_after_open_and_rename() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("filtered.xlsx");
    carrier(&p);
    let mut w = checked_load(&p);
    for (i, v) in [10., 700., 30.].into_iter().enumerate() {
        w.sheet_mut(0).set(0, i as u32, number(v));
    }
    w.dirty = true;
    save(&p, &mut w);
    drop(w);
    let hidden = r#"<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:c15="http://schemas.microsoft.com/office/drawing/2012/chart"><c:chart><c:plotArea><c:barChart><c:barDir val="col"/><c:ser><c:idx val="0"/><c:order val="0"/><c:val><c:numRef><c:f>Data!$A$1</c:f></c:numRef></c:val></c:ser><c:ser><c:idx val="2"/><c:order val="2"/><c:val><c:numRef><c:f>Data!$C$1</c:f></c:numRef></c:val></c:ser><c:extLst><c:ext uri="{02D57815-91ED-43cb-92C2-25804820EDAC}"><c15:filteredBarSeries><c15:ser><c:idx val="1"/><c:order val="1"/><c:val><c:numRef><c:f>Data!$B$1</c:f></c:numRef></c:val></c15:ser></c15:filteredBarSeries></c:ext></c:extLst></c:barChart></c:plotArea></c:chart></c:chartSpace>"#;
    stage(&p, hidden);
    roundtrip(&p, true, |w, raw| {
        let doc = Document::parse(raw).unwrap();
        let bar = one(
            doc.descendants()
                .filter(|e| e.has_tag_name((C, "barChart"))),
            "bar chart",
        );
        let ordinary = bar
            .children()
            .filter(|e| e.has_tag_name((C, "ser")))
            .collect::<Vec<_>>();
        assert_eq!(ordinary.len(), 2);
        let c15 = "http://schemas.microsoft.com/office/drawing/2012/chart";
        let filtered = one(
            bar.descendants()
                .filter(|e| e.has_tag_name((c15, "filteredBarSeries"))),
            "filtered",
        );
        let third = child(filtered, c15, "ser");
        assert_eq!(attr(child(third, C, "idx"), "val"), Some("1"));
        assert_eq!(
            child(child(child(third, C, "val"), C, "numRef"), C, "f").text(),
            Some("Data!$B$1")
        );
        let visible = |c: &Chart| {
            c.effective_for_display()
                .series
                .iter()
                .filter(|s| !s.hidden)
                .flat_map(|s| s.vals.iter().copied())
                .collect::<Vec<_>>()
        };
        let mut chart = w.sheet(0).charts[0].clone();
        assert_eq!(visible(&chart), vec![10., 30.]);
        sheetcore::charts::refresh_chart_from_sheets(
            &mut chart,
            &w.sheets,
            0,
            Some(&w.styles),
            w.date_system,
        );
        assert_eq!(visible(&chart), vec![10., 30.]);
    });
}

#[test]
fn scatter_1313_direction_value_and_line_mode_survive_unrelated_title_edits() {
    let d = tempfile::tempdir().unwrap();
    for style in ["lineMarker", "marker", "smoothMarker"] {
        for title in [false, true] {
            let p = d.path().join(format!("scatter-{style}-{title}.xlsx"));
            fixture(
                &p,
                ChartKind::Scatter,
                Series {
                    xv: vec![2., 4., 8.],
                    vals: vec![3., 4., 6.],
                    ..Default::default()
                },
            );
            let mut raw = xml(&p, &chart_part(&p)).replace(
                r#"<c:scatterStyle val="lineMarker"/>"#,
                &format!(r#"<c:scatterStyle val="{style}"/>"#),
            );
            if style == "marker" {
                let doc = Document::parse(&raw).unwrap();
                let ser = series_node(doc.root_element());
                let fragment = r#"<c:spPr><a:ln><a:noFill/></a:ln></c:spPr>"#;
                let slice = ser
                    .children()
                    .find(|e| e.has_tag_name((C, "spPr")))
                    .map(|n| n.range())
                    .unwrap_or_else(|| {
                        let x = ser
                            .children()
                            .find(|e| e.has_tag_name((C, "marker")) || e.has_tag_name((C, "xVal")))
                            .unwrap()
                            .range()
                            .start;
                        x..x
                    });
                raw.replace_range(slice, fragment);
            }
            raw=raw.replace("<c:xVal>",r#"<c:errBars><c:errDir val="x"/><c:errBarType val="both"/><c:errValType val="fixedVal"/><c:val val="5"/></c:errBars><c:errBars><c:errDir val="y"/><c:errBarType val="both"/><c:errValType val="percentage"/><c:val val="2"/></c:errBars><c:xVal>"#);
            stage(&p, &raw);
            roundtrip(&p, title, |_, raw| {
                let doc = Document::parse(raw).unwrap();
                let scatter = one(
                    doc.descendants()
                        .filter(|n| n.has_tag_name((C, "scatterChart"))),
                    "scatter",
                );
                assert_eq!(attr(child(scatter, C, "scatterStyle"), "val"), Some(style));
                let ser = series_node(scatter);
                if style == "marker" {
                    child(child(child(ser, C, "spPr"), A, "ln"), A, "noFill");
                }
                let items = ser
                    .children()
                    .filter(|n| n.has_tag_name((C, "errBars")))
                    .collect::<Vec<_>>();
                assert_eq!(items.len(), 2);
                for (axis, kind, value) in [("x", "fixedVal", "5"), ("y", "percentage", "2")] {
                    let e = one(
                        items
                            .iter()
                            .copied()
                            .filter(|e| attr(child(*e, C, "errDir"), "val") == Some(axis)),
                        axis,
                    );
                    assert_eq!(attr(child(e, C, "errValType"), "val"), Some(kind));
                    assert_eq!(attr(child(e, C, "val"), "val"), Some(value));
                }
            });
        }
    }
}

#[test]
fn trend_1333_name_and_count_roundtrip_in_default_and_prefixed_charts() {
    let d = tempfile::tempdir().unwrap();
    for default_ns in [false, true] {
        let p = d.path().join(format!("trend-{default_ns}.xlsx"));
        fixture(
            &p,
            ChartKind::Line,
            Series {
                vals: vec![10., 22., 33.],
                trendlines: vec![sheetcore::charts::Trendline {
                    name: "Peak".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        if default_ns {
            let body = xml(&p, &chart_part(&p))
                .replace("xmlns:c=", "xmlns=")
                .replace("<c:", "<")
                .replace("</c:", "</");
            stage(&p, &body);
        }
        roundtrip(&p, true, |w, raw| {
            let s = &w.sheet(0).charts[0].series[0];
            assert_eq!(s.trendlines.len(), 1);
            assert_eq!(s.trendlines[0].name, "Peak");
            let doc = Document::parse(raw).unwrap();
            let tl = child(series_node(doc.root_element()), C, "trendline");
            assert_eq!(child(tl, C, "name").text(), Some("Peak"));
        });
    }
}
