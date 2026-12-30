//! Comprehensive regression tests for OCR chart roundtrip & OOXML defects:
//! C-3, C-4, C-5, H-4, H-5, H-6, H-7, H-8, H-9, H-10, H-11, M-1, M-2, M-4, M-8, M-9, M-10.

use sheetcore::chart_engine::switch_row_column;
use sheetcore::chart_write::{
    chart_from_selection, chart_xml_for_test, delete_chart, insert_chart,
    refresh_series_from_refs, replace_chart, rewrite_chart_anchor_xml,
};
use sheetcore::charts::{
    Chart, ChartKind, ChartPlacement, ErrorBar, ErrorBarDir, ErrorBarKind, RefLineAxis,
    RefLineMode, ReferenceLine, Series, Trendline, TrendlineKind, parse_chart,
    refresh_chart_from_sheets,
};
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::pivot_sync::{PortableChartLinkPatch, PortableChartSeries};
use sheetcore::xlsx;
use std::io::Read;
use std::path::Path;

fn read_zip_text(path: &Path, entry: &str) -> String {
    let f = std::fs::File::open(path).expect("open xlsx");
    let mut zip = zip::ZipArchive::new(f).expect("read zip");
    let mut file = zip
        .by_name(entry)
        .unwrap_or_else(|e| panic!("missing zip entry {entry}: {e}"));
    let mut s = String::new();
    file.read_to_string(&mut s).expect("utf8");
    s
}

fn zip_has_entry(path: &Path, entry: &str) -> bool {
    let f = std::fs::File::open(path).expect("open xlsx");
    let mut zip = zip::ZipArchive::new(f).expect("read zip");
    zip.by_name(entry).is_ok()
}

#[test]
fn c3_ct_dlbls_emits_strict_ecma376_child_order() {
    let mut ch = Chart {
        kind: ChartKind::Column,
        show_labels: true,
        series: vec![Series {
            name: "S1".into(),
            cats: vec!["A".into()],
            vals: vec![10.0],
            raw_dlbls: vec![r#"<c:dLbl><c:idx val="0"/><c:showVal val="1"/></c:dLbl>"#.into()],
            raw_dlbls_ext: r#"<c:extLst><c:ext uri="{CE6537A1-D6FC-4f65-9D91-7224C49458BB}"><c15:showDataLabelsRange val="1"/></c:ext></c:extLst>"#.into(),
            ..Series::default()
        }],
        ..Chart::default()
    };
    ch.label_opts.num_fmt = "#,##0".into();
    ch.label_opts.position = "outEnd".into();
    ch.label_opts.show_legend_key = true;
    ch.label_opts.show_cat = true;
    ch.label_opts.show_ser = true;
    ch.label_opts.show_pct = true;
    ch.label_opts.leader_lines = true;

    let xml = chart_xml_for_test(&ch);
    let doc = roxmltree::Document::parse(&xml).expect("valid xml");
    let dlbls = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "dLbls")
        .expect("dLbls element");
    let children: Vec<&str> = dlbls
        .children()
        .filter(|n| n.is_element())
        .map(|n| n.tag_name().name())
        .collect();
    assert_eq!(
        children,
        vec![
            "dLbl",
            "numFmt",
            "dLblPos",
            "showLegendKey",
            "showVal",
            "showCatName",
            "showSerName",
            "showPercent",
            "showLeaderLines",
            "extLst",
        ],
        "ECMA-376 CT_DLbls order violated: {xml}"
    );
}

#[test]
fn c4_chartex_mc_alternate_content_load_move_reorder_and_delete() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c4_chartex_mc.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::Text("A".into()), formula: None });
    wb.sheets[0].set(0, 1, Cell { value: Value::Number(10.0), formula: None });
    xlsx::save(&path, &wb).unwrap();

    // Inject a drawing containing:
    // (1) ChartEx wrapped in <mc:AlternateContent> with BOTH <mc:Choice> (cx:chart rId1)
    //     and <mc:Fallback> (twoCellAnchor containing fallback shape + pic).
    // (2) A real standalone picture (rIdPic) after it.
    let drawing_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing"
          xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
          xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"
          xmlns:cx="http://schemas.microsoft.com/office/drawing/2014/chartex">
  <mc:AlternateContent>
    <mc:Choice Requires="cx1" xmlns:cx1="http://schemas.microsoft.com/office/drawing/2015/9/8/chartex">
      <xdr:twoCellAnchor>
        <xdr:from><xdr:col>1</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
        <xdr:to><xdr:col>6</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>10</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
        <xdr:graphicFrame macro="">
          <xdr:nvGraphicFramePr><xdr:cNvPr id="2" name="Waterfall 1"/><xdr:cNvGraphicFramePr/></xdr:nvGraphicFramePr>
          <xdr:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/></xdr:xfrm>
          <a:graphic><a:graphicData uri="http://schemas.microsoft.com/office/drawing/2014/chartex"><cx:chart r:id="rId1"/></a:graphicData></a:graphic>
        </xdr:graphicFrame>
        <xdr:clientData/>
      </xdr:twoCellAnchor>
    </mc:Choice>
    <mc:Fallback>
      <xdr:twoCellAnchor>
        <xdr:from><xdr:col>1</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
        <xdr:to><xdr:col>6</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>10</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
        <xdr:pic><xdr:nvPicPr><xdr:cNvPr id="3" name="FallbackPic"/><xdr:cNvPicPr/></xdr:nvPicPr><xdr:blipFill><a:blip r:embed="rId2"/></xdr:blipFill><xdr:spPr/></xdr:pic>
        <xdr:clientData/>
      </xdr:twoCellAnchor>
    </mc:Fallback>
  </mc:AlternateContent>
  <xdr:twoCellAnchor>
    <xdr:from><xdr:col>8</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
    <xdr:to><xdr:col>10</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>5</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
    <xdr:pic><xdr:nvPicPr><xdr:cNvPr id="4" name="RealPic"/><xdr:cNvPicPr/></xdr:nvPicPr><xdr:blipFill><a:blip r:embed="rId2"/></xdr:blipFill><xdr:spPr/></xdr:pic>
    <xdr:clientData/>
  </xdr:twoCellAnchor>
</xdr:wsDr>"#;
    let chartex_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<cx:chartSpace xmlns:cx="http://schemas.microsoft.com/office/drawing/2014/chartex">
  <cx:chartData><cx:data id="0">
    <cx:strDim type="cat"><cx:f>Sheet1!$A$1:$A$1</cx:f><cx:lvl ptCount="1"><cx:pt idx="0">A</cx:pt></cx:lvl></cx:strDim>
    <cx:numDim type="val"><cx:f>Sheet1!$B$1:$B$1</cx:f><cx:lvl ptCount="1"><cx:pt idx="0">10</cx:pt></cx:lvl></cx:numDim>
  </cx:data></cx:chartData>
  <cx:chart><cx:plotArea><cx:plotAreaRegion><cx:series layoutId="waterfall"><cx:dataId val="0"/></cx:series></cx:plotAreaRegion></cx:plotArea></cx:chart>
</cx:chartSpace>"#;
    let drawing_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.microsoft.com/office/2014/relationships/chartEx" Target="../charts/chartEx1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/>
</Relationships>"#;
    let sheet_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing" Target="../drawings/drawing1.xml"/>
</Relationships>"#;
    let sheet_xml = read_zip_text(&path, "xl/worksheets/sheet1.xml")
        .replace("</worksheet>", r#"<drawing r:id="rId1"/></worksheet>"#);
    let ct_xml = read_zip_text(&path, "[Content_Types].xml").replace(
        "</Types>",
        r#"<Default Extension="png" ContentType="image/png"/><Override PartName="/xl/drawings/drawing1.xml" ContentType="application/vnd.openxmlformats-officedocument.drawing+xml"/><Override PartName="/xl/charts/chartEx1.xml" ContentType="application/vnd.ms-office.chartex+xml"/></Types>"#,
    );
    // Tiny valid 1x1 PNG placeholder for RealPic
    let tiny_png: Vec<u8> = vec![
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8,
        6, 0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 10, 73, 68, 65, 84, 120, 156, 99, 0, 1, 0, 0, 5, 0,
        1, 13, 10, 45, 180, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    sheetcore::patch::append_entries(
        &path,
        &[
            ("xl/worksheets/sheet1.xml".into(), sheet_xml.into_bytes()),
            ("xl/worksheets/_rels/sheet1.xml.rels".into(), sheet_rels.as_bytes().to_vec()),
            ("xl/drawings/drawing1.xml".into(), drawing_xml.as_bytes().to_vec()),
            ("xl/drawings/_rels/drawing1.xml.rels".into(), drawing_rels.as_bytes().to_vec()),
            ("xl/charts/chartEx1.xml".into(), chartex_xml.as_bytes().to_vec()),
            ("xl/media/image1.png".into(), tiny_png),
            ("[Content_Types].xml".into(), ct_xml.into_bytes()),
        ],
    )
    .unwrap();

    // 1) Load must produce exactly 1 chart (ignoring Fallback) with picture_depth == 0.
    let mut loaded = xlsx::load(&path).unwrap();
    assert_eq!(loaded.sheets[0].charts.len(), 1);
    assert!(loaded.sheets[0].charts[0].is_chartex);
    assert_eq!(loaded.sheets[0].charts[0].anchor, (1, 1, 10, 6));
    assert_eq!(loaded.sheets[0].charts[0].picture_depth, 0);

    // 2) Move + reorder chart above RealPic and save -> Choice AND Fallback synced, mc:AlternateContent atomic.
    {
        let sh = &mut loaded.sheets[0];
        sh.charts[0].anchor = (3, 2, 12, 7);
        sh.charts[0].picture_depth = 1;
        sh.charts_dirty = true;
    }
    xlsx::save(&path, &loaded).unwrap();
    let moved_xml = read_zip_text(&path, "xl/drawings/drawing1.xml");
    let doc = roxmltree::Document::parse(&moved_xml).expect("valid drawing XML after move+reorder");
    // RealPic must now come BEFORE mc:AlternateContent
    let pos_pic = moved_xml.find("RealPic").expect("RealPic survives");
    let pos_mc = moved_xml.find("<mc:AlternateContent>").expect("mc:AlternateContent survives");
    assert!(pos_pic < pos_mc, "z-order reorder must move whole mc:AlternateContent atomically:\n{moved_xml}");
    // BOTH Choice and Fallback anchors must have updated to (row=3..12, col=2..7)
    let mc_node = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "AlternateContent")
        .unwrap();
    let mc_slice = &moved_xml[mc_node.range()];
    assert_eq!(mc_slice.matches("<xdr:col>2</xdr:col>").count(), 2, "{mc_slice}");
    assert_eq!(mc_slice.matches("<xdr:row>3</xdr:row>").count(), 2, "{mc_slice}");
    assert_eq!(mc_slice.matches("<xdr:col>7</xdr:col>").count(), 2, "{mc_slice}");
    assert_eq!(mc_slice.matches("<xdr:row>12</xdr:row>").count(), 2, "{mc_slice}");

    // 3) Delete ChartEx -> entire <mc:AlternateContent>...</mc:AlternateContent> removed cleanly.
    let part = loaded.sheets[0].charts[0].part.clone();
    let drawing = loaded.sheets[0].charts[0].drawing.clone();
    delete_chart(&path, &drawing, &part).unwrap();
    let after_del = read_zip_text(&path, "xl/drawings/drawing1.xml");
    roxmltree::Document::parse(&after_del).expect("valid drawing XML after delete");
    assert!(!after_del.contains("AlternateContent"), "entire mc:AlternateContent must be deleted:\n{after_del}");
    assert!(!after_del.contains("FallbackPic"), "Fallback anchor must not leak after delete:\n{after_del}");
    assert!(after_del.contains("RealPic"), "unrelated RealPic must survive:\n{after_del}");
}

#[test]
fn c5_empty_combo_and_unknown_chart_never_emit_empty_plot_area() {
    // Empty Combo (e.g. PivotChart filtered to 0 rows) must emit minimal barChart + axes, not orphaned axes.
    let empty_combo = Chart {
        kind: ChartKind::Combo,
        title: "Empty Combo".into(),
        series: Vec::new(),
        ..Chart::default()
    };
    let xml = chart_xml_for_test(&empty_combo);
    let doc = roxmltree::Document::parse(&xml).expect("valid empty combo XML");
    let plot_area = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "plotArea")
        .expect("plotArea");
    assert!(
        plot_area.children().any(|n| n.is_element() && n.tag_name().name() == "barChart"),
        "empty Combo must emit minimal barChart fallback:\n{xml}"
    );
    assert!(plot_area.children().any(|n| n.is_element() && n.tag_name().name() == "catAx"));
    assert!(plot_area.children().any(|n| n.is_element() && n.tag_name().name() == "valAx"));

    // Saving a workbook containing an empty-part ChartKind::Unknown must NOT call insert_chart_returning.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c5_unknown_guard.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].charts.push(Chart {
        kind: ChartKind::Unknown,
        title: "CorruptUnknown".into(),
        part: String::new(),
        drawing: String::new(),
        ..Chart::default()
    });
    wb.sheets[0].charts_dirty = true;
    xlsx::save(&path, &wb).unwrap();
    assert!(
        !zip_has_entry(&path, "xl/charts/chart1.xml"),
        "empty-part ChartKind::Unknown must never be inserted as a new chart part"
    );

    // Direct insert_chart must also reject ChartKind::Unknown.
    let unknown = Chart {
        kind: ChartKind::Unknown,
        ..Chart::default()
    };
    assert!(insert_chart(&path, "Sheet1", &unknown).is_err());
}

#[test]
fn h4_classic_unsupported_charts_preserve_refs_and_pivot_source_across_edits() {
    for tag in ["stockChart", "surfaceChart", "surface3DChart", "ofPieChart"] {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"
              xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <c:pivotSource><c:name>[0]Data!Pivot1</c:name><c:fmtId val="9"/></c:pivotSource>
  <c:chart>
    <c:title><c:tx><c:strRef><c:f>Data!$A$1</c:f><c:strCache><c:ptCount val="1"/><c:pt idx="0"><c:v>T</c:v></c:pt></c:strCache></c:strRef></c:tx></c:title>
    <c:plotArea>
      <c:layout/>
      <c:{tag}>
        <c:ser>
          <c:idx val="0"/><c:order val="0"/>
          <c:tx><c:strRef><c:f>Data!$B$1</c:f></c:strRef></c:tx>
          <c:cat><c:strRef><c:f>Data!$A$2:$A$4</c:f></c:strRef></c:cat>
          <c:val><c:numRef><c:f>Data!$B$2:$B$4</c:f></c:numRef></c:val>
        </c:ser>
      </c:{tag}>
      <c:catAx><c:axId val="1"/><c:scaling/><c:delete val="0"/><c:axPos val="b"/><c:title><c:tx><c:strRef><c:f>Data!$C$1</c:f></c:strRef></c:tx></c:title><c:crossAx val="2"/></c:catAx>
      <c:valAx><c:axId val="2"/><c:scaling/><c:delete val="0"/><c:axPos val="l"/><c:crossAx val="1"/></c:valAx>
    </c:plotArea>
  </c:chart>
</c:chartSpace>"#
        );
        let parsed = parse_chart(&xml).unwrap_or_else(|| panic!("{tag} must parse as Unknown with metadata"));
        assert_eq!(parsed.kind, ChartKind::Unknown, "{tag}");
        assert_eq!(parsed.pivot_source, "[0]Data!Pivot1", "{tag}");
        assert_eq!(parsed.title_ref, "Data!$A$1", "{tag}");
        assert_eq!(parsed.x_axis.title_ref, "Data!$C$1", "{tag}");
        assert_eq!(parsed.series.len(), 1, "{tag}");
        assert_eq!(parsed.series[0].name_ref, "Data!$B$1", "{tag}");
        assert_eq!(parsed.series[0].cat_ref, "Data!$A$2:$A$4", "{tag}");
        assert_eq!(parsed.series[0].val_ref, "Data!$B$2:$B$4", "{tag}");
    }

    // End-to-end save test: stockChart in xlsx survives sheet rename + row shift + pivot_source sync.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("h4_stock_roundtrip.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    for r in 0..4 {
        wb.sheets[0].set(r, 0, Cell { value: Value::Text(format!("D{r}").into()), formula: None });
        wb.sheets[0].set(r, 1, Cell { value: Value::Number((r + 1) as f64 * 10.0), formula: None });
    }
    let seed_ch = chart_from_selection(&wb.sheets[0], "Data", (0, 0, 3, 1), "Seed", ChartKind::Column);
    wb.sheets[0].charts.push(seed_ch);
    wb.sheets[0].charts_dirty = true;
    xlsx::save(&path, &wb).unwrap();

    // Replace xl/charts/chart1.xml with a real stockChart + pivotSource.
    let stock_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"
              xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <c:pivotSource><c:name>[0]Data!Pivot1</c:name><c:fmtId val="5"/></c:pivotSource>
  <c:chart>
    <c:title><c:tx><c:strRef><c:f>Data!$A$1</c:f></c:strRef></c:tx></c:title>
    <c:plotArea>
      <c:layout/>
      <c:stockChart>
        <c:ser><c:idx val="0"/><c:order val="0"/><c:val><c:numRef><c:f>Data!$B$2:$B$4</c:f></c:numRef></c:val></c:ser>
        <c:axId val="1"/><c:axId val="2"/>
      </c:stockChart>
      <c:catAx><c:axId val="1"/><c:scaling/><c:delete val="0"/><c:axPos val="b"/><c:crossAx val="2"/></c:catAx>
      <c:valAx><c:axId val="2"/><c:scaling/><c:delete val="0"/><c:axPos val="l"/><c:crossAx val="1"/></c:valAx>
    </c:plotArea>
  </c:chart>
</c:chartSpace>"#;
    sheetcore::patch::append_entry(&path, "xl/charts/chart1.xml", stock_xml.as_bytes()).unwrap();

    let mut loaded = xlsx::load(&path).unwrap();
    assert_eq!(loaded.sheets[0].charts[0].kind, ChartKind::Unknown);
    assert_eq!(loaded.sheets[0].charts[0].pivot_source, "[0]Data!Pivot1");
    assert_eq!(loaded.sheets[0].charts[0].series[0].val_ref, "Data!$B$2:$B$4");

    // Rename sheet Data -> Market and also update content_dirty without ref_fixes to test xlsx.rs guard.
    assert!(sheetcore::sheet_ops::rename_sheet(&mut loaded, 0, "Market"));
    loaded.sheets[0].charts[0].ref_fixes.clear();
    loaded.sheets[0].charts[0].content_dirty = true;
    loaded.sheets[0].charts_dirty = true;
    xlsx::save(&path, &loaded).unwrap();

    let saved = read_zip_text(&path, "xl/charts/chart1.xml");
    assert!(saved.contains("<c:stockChart>"), "stockChart tag must be preserved:\n{saved}");
    assert!(saved.contains("'Market'!$A$1") || saved.contains("Market!$A$1"), "{saved}");
    assert!(saved.contains("'Market'!$B$2:$B$4") || saved.contains("Market!$B$2:$B$4"), "{saved}");
    assert!(saved.contains("Market!Pivot1"), "pivotSource must update on Unknown stockChart:\n{saved}");
    assert!(saved.contains(r#"<c:fmtId val="5"/>"#), "fmtId must be preserved:\n{saved}");
}

#[test]
fn h5_cross_sheet_uncached_external_ref_error_union_blank_cat_vis_and_dynamic_titles() {
    // 1) Uncached cross-sheet refs resolved from the RIGHT sheet on load.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("h5_cross_sheet.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Source".into();
    wb.sheets[0].set(0, 0, Cell { value: Value::Text("DynTitle".into()), formula: None });
    wb.sheets[0].set(0, 1, Cell { value: Value::Text("YTitle".into()), formula: None });
    wb.sheets[0].set(1, 0, Cell { value: Value::Text("Jan".into()), formula: None });
    wb.sheets[0].set(2, 0, Cell { value: Value::Text("Feb".into()), formula: None });
    wb.sheets[0].set(1, 1, Cell { value: Value::Number(111.0), formula: None });
    wb.sheets[0].set(2, 1, Cell { value: Value::Number(222.0), formula: None });
    let mut s2 = Sheet::new("Dashboard");
    s2.set(1, 0, Cell { value: Value::Text("WRONG_CAT".into()), formula: None });
    s2.set(1, 1, Cell { value: Value::Number(9999.0), formula: None });
    wb.sheets.push(s2);
    let seed = Chart {
        kind: ChartKind::Column,
        title_ref: "Source!$A$1".into(),
        series: vec![Series {
            cat_ref: "Source!$A$2:$A$3".into(),
            val_ref: "Source!$B$2:$B$3".into(),
            ..Series::default()
        }],
        ..Chart::default()
    };
    wb.sheets[1].charts.push(seed);
    wb.sheets[1].charts_dirty = true;
    xlsx::save(&path, &wb).unwrap();

    // Strip caches from chart1.xml so load MUST resolve from Source sheet (not Dashboard).
    let uncached = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart>
    <c:title><c:tx><c:strRef><c:f>Source!$A$1</c:f></c:strRef></c:tx></c:title>
    <c:plotArea><c:layout/>
      <c:barChart><c:barDir val="col"/><c:grouping val="clustered"/>
        <c:ser><c:idx val="0"/><c:order val="0"/>
          <c:cat><c:strRef><c:f>Source!$A$2:$A$3</c:f></c:strRef></c:cat>
          <c:val><c:numRef><c:f>Source!$B$2:$B$3</c:f></c:numRef></c:val>
        </c:ser>
        <c:axId val="1"/><c:axId val="2"/>
      </c:barChart>
      <c:catAx><c:axId val="1"/><c:scaling/><c:delete val="0"/><c:axPos val="b"/><c:crossAx val="2"/></c:catAx>
      <c:valAx><c:axId val="2"/><c:scaling/><c:delete val="0"/><c:axPos val="l"/><c:title><c:tx><c:strRef><c:f>Source!$B$1</c:f></c:strRef></c:tx></c:title><c:crossAx val="1"/></c:valAx>
    </c:plotArea>
  </c:chart>
</c:chartSpace>"#;
    sheetcore::patch::append_entry(&path, "xl/charts/chart1.xml", uncached.as_bytes()).unwrap();

    let mut loaded = xlsx::load(&path).unwrap();
    let ch = &loaded.sheets[1].charts[0];
    assert_eq!(ch.title, "DynTitle");
    assert_eq!(ch.y_axis.title, "YTitle");
    assert_eq!(ch.series[0].cats, vec!["Jan", "Feb"]);
    assert_eq!(ch.series[0].vals, vec![111.0, 222.0]);

    // 2) Live title_ref update in refresh_chart_from_sheets.
    loaded.sheets[0].set(0, 0, Cell { value: Value::Text("UpdatedTitle".into()), formula: None });
    loaded.sheets[0].set(0, 1, Cell { value: Value::Text("UpdatedY".into()), formula: None });
    let mut refreshed = loaded.sheets[1].charts[0].clone();
    refresh_chart_from_sheets(&mut refreshed, &loaded.sheets, 1, Some(&loaded.styles), loaded.date_system);
    assert_eq!(refreshed.title, "UpdatedTitle");
    assert_eq!(refreshed.y_axis.title, "UpdatedY");
    assert_eq!(refreshed.axis_y, "UpdatedY");

    // 3) External workbook refs must not fall back to a local sheet, but their cached points are
    //    the only data there is and must stay. Refs that are really broken clear their caches.
    let mut ext_ch = refreshed.clone();
    ext_ch.source_range = "'[1]Source'!$A$2:$B$3".into();
    assert!(
        !switch_row_column(&mut ext_ch, &loaded.sheets, 0, Some(&loaded.styles), loaded.date_system),
        "switch_row_column must reject external workbook ref"
    );
    ext_ch.series[0].val_ref = "'[1]Source'!$B$2:$B$3".into();
    ext_ch.series[0].cat_ref = "DeletedSheet!$A$2:$A$3".into();
    ext_ch.title_ref = "#REF!".into();
    refresh_chart_from_sheets(&mut ext_ch, &loaded.sheets, 0, Some(&loaded.styles), loaded.date_system);
    assert_eq!(ext_ch.series[0].vals, refreshed.series[0].vals, "external ref must keep its cached vals");
    assert!(ext_ch.series[0].cats.is_empty(), "deleted sheet ref must clear stale cats");
    assert!(ext_ch.title.is_empty(), "#REF! title_ref must clear stale title");

    // 4) refresh_series_from_refs: case-insensitive sheet, cross-sheet cat/val/size, union refs,
    //    blank category alignment, plot_vis_only, and #REF! isolation across series.
    let mut wb2 = Workbook::new_blank();
    wb2.sheets[0].name = "CatsSheet".into();
    wb2.sheets[0].set(0, 0, Cell { value: Value::Text("Q1".into()), formula: None });
    // row 1 blank category!
    wb2.sheets[0].set(2, 0, Cell { value: Value::Text("Q3".into()), formula: None });
    wb2.sheets[0].set(3, 0, Cell { value: Value::Text("HiddenRow".into()), formula: None });
    wb2.sheets[0].hidden_rows.insert(3);
    let mut vals_sh = Sheet::new("ValsSheet");
    vals_sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    vals_sh.set(1, 0, Cell { value: Value::Number(20.0), formula: None });
    vals_sh.set(2, 0, Cell { value: Value::Number(30.0), formula: None });
    vals_sh.set(3, 0, Cell { value: Value::Number(40.0), formula: None });
    vals_sh.hidden_rows.insert(3);
    wb2.sheets.push(vals_sh);

    let mut multi = Chart {
        kind: ChartKind::Column,
        series: vec![
            Series {
                name: "Broken".into(),
                cat_ref: "#REF!".into(),
                val_ref: "#REF!".into(),
                cats: vec!["STALE".into()],
                vals: vec![99.0],
                ..Series::default()
            },
            Series {
                name: "ValidCrossUnion".into(),
                cat_ref: "(catssheet!$A$1:$A$2,CATSSHEET!$A$3:$A$4)".into(),
                val_ref: "(valssheet!$A$1:$A$2,VALSSHEET!$A$3:$A$4)".into(),
                ..Series::default()
            },
        ],
        ..Chart::default()
    };
    multi.style.plot_vis_only = true;
    let res = refresh_series_from_refs(&wb2, "CatsSheet", &mut multi);
    assert!(res.is_err(), "broken series should still report error");
    assert!(multi.series[0].vals.is_empty(), "broken series stale vals cleared");
    assert_eq!(
        multi.series[1].cats,
        vec!["Q1", "", "Q3"],
        "blank category must push empty string and hidden row skipped"
    );
    assert_eq!(multi.series[1].vals, vec![10.0, 20.0, 30.0]);
}

#[test]
fn h6_radar_illegal_elements_horizontal_bar_errdir_and_nonfinite_guards() {
    // 1) Radar must NOT emit trendline, errBars, or smooth.
    let radar = Chart {
        kind: ChartKind::Radar,
        series: vec![Series {
            name: "R".into(),
            cats: vec!["A".into(), "B".into(), "C".into()],
            vals: vec![1.0, 2.0, 3.0],
            smooth: true,
            trendlines: vec![Trendline::default()],
            error_bars: Some(ErrorBar {
                kind: ErrorBarKind::Fixed(1.0),
                dir: ErrorBarDir::Both,
                color: None,
            }),
            ..Series::default()
        }],
        ..Chart::default()
    };
    let rxml = chart_xml_for_test(&radar);
    assert!(!rxml.contains("<c:trendline"), "Radar must not emit trendline:\n{rxml}");
    assert!(!rxml.contains("<c:errBars"), "Radar must not emit errBars:\n{rxml}");
    assert!(!rxml.contains("<c:smooth"), "Radar must not emit smooth:\n{rxml}");

    // 2) Area DOES allow trendline and errBars per ECMA-376.
    let area = Chart {
        kind: ChartKind::Area,
        series: vec![Series {
            name: "A".into(),
            cats: vec!["X".into(), "Y".into()],
            vals: vec![5.0, 10.0],
            trendlines: vec![Trendline::default()],
            error_bars: Some(ErrorBar {
                kind: ErrorBarKind::Percent(5.0),
                dir: ErrorBarDir::Both,
                color: None,
            }),
            ..Series::default()
        }],
        ..Chart::default()
    };
    let axml = chart_xml_for_test(&area);
    assert!(axml.contains("<c:trendline>"), "Area allows trendline:\n{axml}");
    assert!(axml.contains("<c:errBars><c:errDir val=\"y\"/>"), "Area allows errBars:\n{axml}");

    // 3) Horizontal Bar emits errDir="x".
    for hkind in [ChartKind::Bar, ChartKind::BarStacked, ChartKind::BarStacked100] {
        let hbar = Chart {
            kind: hkind,
            series: vec![Series {
                name: "B".into(),
                cats: vec!["X".into()],
                vals: vec![10.0],
                error_bars: Some(ErrorBar {
                    kind: ErrorBarKind::Fixed(2.0),
                    dir: ErrorBarDir::Both,
                    color: None,
                }),
                ..Series::default()
            }],
            ..Chart::default()
        };
        let bxml = chart_xml_for_test(&hbar);
        assert!(
            bxml.contains(r#"<c:errDir val="x"/>"#),
            "{hkind:?} must emit errDir=\"x\":\n{bxml}"
        );
    }

    // 4) Non-finite floats guarded cleanly.
    let mut bad_floats = Chart {
        kind: ChartKind::Line,
        series: vec![Series {
            name: "L".into(),
            cats: vec!["A".into()],
            vals: vec![1.0],
            trendlines: vec![Trendline {
                kind: TrendlineKind::Linear,
                forward: f64::NAN,
                backward: f64::INFINITY,
                ..Trendline::default()
            }],
            error_bars: Some(ErrorBar {
                kind: ErrorBarKind::Fixed(f64::NAN),
                dir: ErrorBarDir::Both,
                color: None,
            }),
            ..Series::default()
        }],
        ..Chart::default()
    };
    bad_floats.ref_lines.push(ReferenceLine {
        label: "Inf".into(),
        axis: RefLineAxis::YPrimary,
        mode: RefLineMode::Band { low: f64::NAN, high: f64::INFINITY },
        ..ReferenceLine::default()
    });
    let fxml = chart_xml_for_test(&bad_floats);
    assert!(!fxml.contains("NaN") && !fxml.contains("inf"), "non-finite floats leaked:\n{fxml}");
}

#[test]
fn h7_scatter_and_bubble_empty_refs_emit_numlit() {
    for kind in [ChartKind::Scatter, ChartKind::Bubble] {
        let ch = Chart {
            kind,
            series: vec![Series {
                name: "Lit".into(),
                xv: vec![1.0, 2.0],
                vals: vec![10.0, 20.0],
                sizes: vec![5.0, 8.0],
                ..Series::default()
            }],
            ..Chart::default()
        };
        let xml = chart_xml_for_test(&ch);
        assert!(xml.contains("<c:xVal><c:numLit>"), "{kind:?}: {xml}");
        assert!(xml.contains("<c:yVal><c:numLit>"), "{kind:?}: {xml}");
        assert!(!xml.contains("<c:f></c:f>"), "{kind:?} emitted empty <c:f>:\n{xml}");
        roxmltree::Document::parse(&xml).unwrap();
    }
}

#[test]
fn h8_combo_and_horizontal_bar_axis_topology() {
    // 1) Standalone horizontal Bar: catAx axPos="l", valAx axPos="b".
    let mut hbar = Chart {
        kind: ChartKind::Bar,
        series: vec![Series {
            name: "H".into(),
            cats: vec!["A".into()],
            vals: vec![10.0],
            ..Series::default()
        }],
        ..Chart::default()
    };
    hbar.x_axis.title = "Categories".into();
    hbar.y_axis.title = "Values".into();
    let hxml = chart_xml_for_test(&hbar);
    let hdoc = roxmltree::Document::parse(&hxml).unwrap();
    let cat_ax = hdoc.descendants().find(|n| n.tag_name().name() == "catAx").unwrap();
    let val_ax = hdoc.descendants().find(|n| n.tag_name().name() == "valAx").unwrap();
    assert_eq!(cat_ax.children().find(|n| n.tag_name().name() == "axPos").unwrap().attribute("val"), Some("l"));
    assert_eq!(val_ax.children().find(|n| n.tag_name().name() == "axPos").unwrap().attribute("val"), Some("b"));
    let hback = parse_chart(&hxml).unwrap();
    assert_eq!(hback.x_axis.title, "Categories");
    assert_eq!(hback.y_axis.title, "Values");

    // 2) All-secondary series: NO primary axes (axId 1 / 2) emitted.
    let all_sec = Chart {
        kind: ChartKind::Column,
        series: vec![Series {
            name: "SecOnly".into(),
            cats: vec!["A".into()],
            vals: vec![10.0],
            secondary: true,
            ..Series::default()
        }],
        ..Chart::default()
    };
    let sxml = chart_xml_for_test(&all_sec);
    assert!(!sxml.contains(r#"<c:axId val="1"/>"#), "no primary axes when all series secondary:\n{sxml}");
    assert!(!sxml.contains(r#"<c:axId val="2"/>"#), "no primary axes when all series secondary:\n{sxml}");
    assert!(sxml.contains(r#"<c:axId val="3"/>"#) && sxml.contains(r#"<c:axId val="4"/>"#));

    // 3) Primary + Secondary combo: <c:crosses val="max"/> is on valAx(4), NOT catAx(3), as Excel writes it.
    let dual = Chart {
        kind: ChartKind::Combo,
        series: vec![
            Series { name: "P".into(), cats: vec!["A".into()], vals: vec![10.0], kind: Some(ChartKind::Column), secondary: false, ..Series::default() },
            Series { name: "S".into(), cats: vec!["A".into()], vals: vec![20.0], kind: Some(ChartKind::Line), secondary: true, ..Series::default() },
        ],
        ..Chart::default()
    };
    let dxml = chart_xml_for_test(&dual);
    let ddoc = roxmltree::Document::parse(&dxml).unwrap();
    let ax3 = ddoc.descendants().find(|n| {
        n.tag_name().name() == "catAx"
            && n.children().any(|c| c.tag_name().name() == "axId" && c.attribute("val") == Some("3"))
    }).expect("catAx 3");
    let ax4 = ddoc.descendants().find(|n| {
        n.tag_name().name() == "valAx"
            && n.children().any(|c| c.tag_name().name() == "axId" && c.attribute("val") == Some("4"))
    }).expect("valAx 4");
    assert!(ax4.children().any(|c| c.tag_name().name() == "crosses" && c.attribute("val") == Some("max")), "crosses=max must be on valAx(4):\n{dxml}");
    assert!(!ax3.children().any(|c| c.tag_name().name() == "crosses" && c.attribute("val") == Some("max")), "crosses=max must NOT be on catAx(3):\n{dxml}");

    // 4) Mixed Category + XY combo: <= 4 axes, strictly symmetric crossAx pairs, no false secondary on reload.
    let mixed = Chart {
        kind: ChartKind::Combo,
        series: vec![
            Series { name: "Col".into(), cats: vec!["1".into(), "2".into()], vals: vec![10.0, 20.0], kind: Some(ChartKind::Column), secondary: false, ..Series::default() },
            Series { name: "Scat".into(), xv: vec![1.0, 2.0], vals: vec![15.0, 25.0], kind: Some(ChartKind::Scatter), secondary: false, ..Series::default() },
        ],
        ..Chart::default()
    };
    let mxml = chart_xml_for_test(&mixed);
    let mdoc = roxmltree::Document::parse(&mxml).unwrap();
    let plot_area = mdoc.descendants().find(|n| n.tag_name().name() == "plotArea").unwrap();
    let axes: Vec<(String, String)> = plot_area
        .children()
        .filter(|n| matches!(n.tag_name().name(), "catAx" | "dateAx" | "valAx"))
        .map(|ax| {
            let id = ax.children().find(|c| c.tag_name().name() == "axId").unwrap().attribute("val").unwrap().to_owned();
            let cross = ax.children().find(|c| c.tag_name().name() == "crossAx").unwrap().attribute("val").unwrap().to_owned();
            (id, cross)
        })
        .collect();
    assert!(axes.len() <= 4 && axes.len() % 2 == 0, "must emit <= 4 symmetric axes: {axes:?}\n{mxml}");
    for (id, cross) in &axes {
        assert!(
            axes.iter().any(|(oid, ocross)| oid == cross && ocross == id),
            "asymmetric crossAx ({id} -> {cross}): {axes:?}\n{mxml}"
        );
    }
    let mback = parse_chart(&mxml).unwrap();
    assert!(!mback.series[0].secondary && !mback.series[1].secondary, "primary Scatter must not turn secondary on reload");
}

#[test]
fn h9_m10_chartsheet_delete_anchor_insert_and_orphan_part_cleanup() {
    // 1) rewrite_chart_anchor_xml preserves <xdr:absoluteAnchor>.
    let abs_xml = r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><xdr:absoluteAnchor><xdr:pos x="0" y="0"/><xdr:ext cx="5000000" cy="3000000"/><xdr:graphicFrame><xdr:nvGraphicFramePr><xdr:cNvPr id="2" name="Chart 1"/><xdr:cNvGraphicFramePr/></xdr:nvGraphicFramePr><xdr:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/></xdr:xfrm><a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/chart"><c:chart r:id="rId1"/></a:graphicData></a:graphic></xdr:graphicFrame><xdr:clientData/></xdr:absoluteAnchor></xdr:wsDr>"#;
    let moved_abs = rewrite_chart_anchor_xml(
        abs_xml,
        0,
        (2, 2, 12, 8),
        ChartPlacement::FreeSize {
            col_off: 100,
            row_off: 200,
            width_emu: 6_000_000,
            height_emu: 4_000_000,
        },
    );
    assert!(moved_abs.contains("<xdr:absoluteAnchor"), "must preserve absoluteAnchor:\n{moved_abs}");
    assert!(!moved_abs.contains("oneCellAnchor") && !moved_abs.contains("twoCellAnchor"));
    assert!(moved_abs.contains(r#"cx="6000000" cy="4000000""#), "{moved_abs}");
    roxmltree::Document::parse(&moved_abs).unwrap();

    // 2) Deleting a worksheet with a chart removes orphaned drawing, chart, .rels, style companion & overrides;
    //    AND deleting a ChartSheet removes its /chartsheet relationship from workbook.xml.rels.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("h9_m10_delete.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Keep".into();
    let mut del_sh = Sheet::new("DropWithChart");
    del_sh.set(0, 0, Cell { value: Value::Text("X".into()), formula: None });
    del_sh.set(0, 1, Cell { value: Value::Number(5.0), formula: None });
    let ch = chart_from_selection(&del_sh, "DropWithChart", (0, 0, 0, 1), "DropMe", ChartKind::Column);
    del_sh.charts.push(ch);
    del_sh.charts_dirty = true;
    wb.sheets.push(del_sh);
    xlsx::save(&path, &wb).unwrap();

    // Add a synthetic ChartSheet entry into workbook.xml / workbook.xml.rels / Content_Types / chartsheets/sheet1.xml
    let wb_xml = read_zip_text(&path, "xl/workbook.xml").replace(
        "</sheets>",
        r#"<sheet name="ChartTab" sheetId="99" r:id="rIdChartSh"/></sheets>"#,
    );
    let wb_rels = read_zip_text(&path, "xl/_rels/workbook.xml.rels").replace(
        "</Relationships>",
        r#"<Relationship Id="rIdChartSh" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/chartsheet" Target="chartsheets/sheet1.xml"/></Relationships>"#,
    );
    let cs_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><chartsheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><drawing r:id="rId1"/></chartsheet>"#;
    let cs_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing" Target="../drawings/drawing99.xml"/></Relationships>"#;
    let ct_xml = read_zip_text(&path, "[Content_Types].xml").replace(
        "</Types>",
        r#"<Override PartName="/xl/chartsheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.chartsheet+xml"/><Override PartName="/xl/drawings/drawing99.xml" ContentType="application/vnd.openxmlformats-officedocument.drawing+xml"/></Types>"#,
    );
    sheetcore::patch::append_entries(
        &path,
        &[
            ("xl/workbook.xml".into(), wb_xml.into_bytes()),
            ("xl/_rels/workbook.xml.rels".into(), wb_rels.into_bytes()),
            ("xl/chartsheets/sheet1.xml".into(), cs_xml.as_bytes().to_vec()),
            ("xl/chartsheets/_rels/sheet1.xml.rels".into(), cs_rels.as_bytes().to_vec()),
            ("xl/drawings/drawing99.xml".into(), r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing"/>"#.as_bytes().to_vec()),
            ("[Content_Types].xml".into(), ct_xml.into_bytes()),
        ],
    )
    .unwrap();

    // Test H-9 insert_chart recognizes <chartsheet> root and appends to its existing self-closing drawing99.xml!
    let cs_ch = Chart {
        kind: ChartKind::Column,
        title: "OnChartSheet".into(),
        series: vec![Series { name: "S".into(), cats: vec!["A".into()], vals: vec![1.0], ..Series::default() }],
        ..Chart::default()
    };
    insert_chart(&path, "ChartTab", &cs_ch).expect("insert_chart on chartsheet with self-closing wsDr");
    let cs_draw = read_zip_text(&path, "xl/drawings/drawing99.xml");
    assert!(cs_draw.contains("</xdr:wsDr>") && cs_draw.contains("rId1"), "{cs_draw}");

    // Now load and delete BOTH DropWithChart and ChartTab, then save.
    let mut loaded = xlsx::load(&path).unwrap();
    loaded.sheets.retain(|s| s.name == "Keep");
    let out = dir.path().join("h9_m10_after_delete.xlsx");
    xlsx::save(&out, &loaded).unwrap();

    let rels_after = read_zip_text(&out, "xl/_rels/workbook.xml.rels");
    assert!(!rels_after.contains("rIdChartSh") && !rels_after.contains("/chartsheet"), "chartsheet rel must be dropped:\n{rels_after}");
    assert!(!zip_has_entry(&out, "xl/chartsheets/sheet1.xml"));
    assert!(!zip_has_entry(&out, "xl/drawings/drawing99.xml"));
    assert!(!zip_has_entry(&out, "xl/drawings/drawing1.xml"), "orphaned drawing1 must be removed");
    assert!(!zip_has_entry(&out, "xl/charts/chart1.xml"), "orphaned chart1 must be removed");
    assert!(!zip_has_entry(&out, "xl/charts/chart2.xml"), "orphaned chart2 must be removed");
    let ct_after = read_zip_text(&out, "[Content_Types].xml");
    assert!(!ct_after.contains("/xl/chartsheets/sheet1.xml"), "{ct_after}");
    assert!(!ct_after.contains("/xl/drawings/drawing1.xml"), "{ct_after}");
    assert!(!ct_after.contains("/xl/charts/chart1.xml"), "{ct_after}");
}

#[test]
fn h10_brittle_xml_and_non_self_closing_rels_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("h10_brittle_xml.xlsx");
    let wb = Workbook::new_blank();
    xlsx::save(&path, &wb).unwrap();

    // Inject existing drawing with reversed cNvPr attrs (name before id), self-closing Relationships,
    // and non-self-closing Override / Relationship elements.
    let sheet_xml = read_zip_text(&path, "xl/worksheets/sheet1.xml")
        .replace("</worksheet>", r#"<drawing r:id="rId1"/></worksheet>"#);
    let sheet_rels = r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing" Target="../drawings/drawing1.xml"></Relationship></Relationships>"#;
    let draw_xml = r#"<?xml version="1.0" encoding="UTF-8"?><xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><xdr:twoCellAnchor><xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>1</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to><xdr:sp><xdr:nvSpPr><xdr:cNvPr name="Shape1" id="42"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr/></xdr:sp><xdr:clientData/></xdr:twoCellAnchor></xdr:wsDr>"#;
    let draw_rels = r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"/>"#;
    let ct_xml = read_zip_text(&path, "[Content_Types].xml").replace(
        "</Types>",
        r#"<Override PartName="/xl/drawings/drawing1.xml" ContentType="application/vnd.openxmlformats-officedocument.drawing+xml"></Override></Types>"#,
    );
    sheetcore::patch::append_entries(
        &path,
        &[
            ("xl/worksheets/sheet1.xml".into(), sheet_xml.into_bytes()),
            ("xl/worksheets/_rels/sheet1.xml.rels".into(), sheet_rels.as_bytes().to_vec()),
            ("xl/drawings/drawing1.xml".into(), draw_xml.as_bytes().to_vec()),
            ("xl/drawings/_rels/drawing1.xml.rels".into(), draw_rels.as_bytes().to_vec()),
            ("[Content_Types].xml".into(), ct_xml.into_bytes()),
        ],
    )
    .unwrap();

    let ch = Chart {
        kind: ChartKind::Column,
        title: "H10".into(),
        series: vec![Series { name: "S".into(), cats: vec!["A".into()], vals: vec![1.0], ..Series::default() }],
        ..Chart::default()
    };
    insert_chart(&path, "Sheet1", &ch).expect("insert into drawing with self-closing rels and reversed cNvPr");
    let d_after = read_zip_text(&path, "xl/drawings/drawing1.xml");
    roxmltree::Document::parse(&d_after).unwrap();
    assert!(d_after.contains(r#"id="43""#), "cNvPr id must be max(42)+1=43:\n{d_after}");

    // Rewrite rels and Content_Types to non-self-closing elements before deleting chart1.xml.
    let rels_expanded = r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/chart" Target="../charts/chart1.xml"></Relationship></Relationships>"#;
    let ct_expanded = read_zip_text(&path, "[Content_Types].xml").replace(
        r#"<Override PartName="/xl/charts/chart1.xml" ContentType="application/vnd.openxmlformats-officedocument.drawingml.chart+xml"/>"#,
        r#"<Override PartName="/xl/charts/chart1.xml" ContentType="application/vnd.openxmlformats-officedocument.drawingml.chart+xml"></Override>"#,
    );
    sheetcore::patch::append_entries(
        &path,
        &[
            ("xl/drawings/_rels/drawing1.xml.rels".into(), rels_expanded.as_bytes().to_vec()),
            ("[Content_Types].xml".into(), ct_expanded.into_bytes()),
        ],
    )
    .unwrap();

    delete_chart(&path, "xl/drawings/drawing1.xml", "xl/charts/chart1.xml").unwrap();
    let rels_del = read_zip_text(&path, "xl/drawings/_rels/drawing1.xml.rels");
    roxmltree::Document::parse(&rels_del).expect("valid rels after deleting non-self-closing Relationship");
    assert!(!rels_del.contains("rId1"), "{rels_del}");
    let ct_del = read_zip_text(&path, "[Content_Types].xml");
    roxmltree::Document::parse(&ct_del).expect("valid Content_Types after deleting non-self-closing Override");
    assert!(!ct_del.contains("/xl/charts/chart1.xml"), "{ct_del}");
}

#[test]
fn h11_pivot_chart_native_metadata_sync_order_multilvl_and_collab_fidelity() {
    // 1) Native PivotChart metadata preserved on replace_chart (fmtId, pivotFmts, c14:pivotOptions, view3D, style, protection).
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("h11_pivot_meta.xlsx");
    let mut wb = Workbook::new_blank();
    let seed = Chart {
        kind: ChartKind::Column,
        pivot_source: "[0]Sheet1!Pivot1".into(),
        series: vec![Series {
            name: "2024 Sales".into(),
            cats: vec!["East Apple".into(), "East Pear".into()],
            vals: vec![10.0, 20.0],
            cat_ref: "'Sheet1'!$A$5:$B$6".into(),
            val_ref: "'Sheet1'!$C$5:$C$6".into(),
            ..Series::default()
        }],
        ..Chart::default()
    };
    wb.sheets[0].charts.push(seed.clone());
    wb.sheets[0].charts_dirty = true;
    xlsx::save(&path, &wb).unwrap();

    // Multi-column cat_ref must have been written as <c:multiLvlStrRef>.
    let initial_xml = read_zip_text(&path, "xl/charts/chart1.xml");
    assert!(initial_xml.contains("<c:multiLvlStrRef>"), "multi-col cat_ref must emit multiLvlStrRef:\n{initial_xml}");
    assert!(initial_xml.contains("<c:multiLvlStrCache>"), "{initial_xml}");

    // Inject native Excel PivotChart metadata into chart1.xml, then replace_chart with edited title.
    let native_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"
              xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
              xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
              xmlns:c14="http://schemas.microsoft.com/office/drawing/2007/8/2/chart">
  <c:style val="12"/>
  <c:pivotSource><c:name>[0]Sheet1!Pivot1</c:name><c:fmtId val="77"/></c:pivotSource>
  <c:protection><c:chartObject val="0"/></c:protection>
  <c:chart>
    <c:pivotFmts><c:pivotFmt><c:idx val="0"/></c:pivotFmt></c:pivotFmts>
    <c:view3D><c:rotX val="15"/><c:rotY val="20"/></c:view3D>
    <c:plotArea><c:layout/>
      <c:barChart><c:barDir val="col"/><c:grouping val="clustered"/><c:axId val="1"/><c:axId val="2"/></c:barChart>
      <c:catAx><c:axId val="1"/><c:scaling/><c:delete val="0"/><c:axPos val="b"/><c:crossAx val="2"/></c:catAx>
      <c:valAx><c:axId val="2"/><c:scaling/><c:delete val="0"/><c:axPos val="l"/><c:crossAx val="1"/></c:valAx>
    </c:plotArea>
    <c:extLst><c:ext uri="{781A3756-C4B2-4CAC-9D66-4F8BD8637D16}"><c14:pivotOptions><c14:dropZonesVisible val="1"/></c14:pivotOptions></c:ext></c:extLst>
  </c:chart>
</c:chartSpace>"#;
    sheetcore::patch::append_entry(&path, "xl/charts/chart1.xml", native_xml.as_bytes()).unwrap();

    let mut edited = seed;
    edited.title = "Updated PivotChart".into();
    replace_chart(&path, "xl/charts/chart1.xml", &edited).unwrap();
    let after_replace = read_zip_text(&path, "xl/charts/chart1.xml");
    roxmltree::Document::parse(&after_replace).expect("valid XML with preserved c14/native meta");
    assert!(after_replace.contains(r#"<c:fmtId val="77"/>"#), "{after_replace}");
    assert!(after_replace.contains("<c:style val=\"12\"/>"), "{after_replace}");
    assert!(after_replace.contains("<c:protection>"), "{after_replace}");
    assert!(after_replace.contains("<c:pivotFmts>"), "{after_replace}");
    assert!(after_replace.contains("<c:view3D>"), "{after_replace}");
    assert!(after_replace.contains("c14:pivotOptions"), "{after_replace}");
    // Schema order: style < pivotSource < protection < chart
    let p_style = after_replace.find("<c:style").unwrap();
    let p_ps = after_replace.find("<c:pivotSource>").unwrap();
    let p_prot = after_replace.find("<c:protection>").unwrap();
    let p_chart = after_replace.find("<c:chart>").unwrap();
    assert!(p_style < p_ps && p_ps < p_prot && p_prot < p_chart, "CT_ChartSpace order:\n{after_replace}");

    // 2) Re-inserting <c:pivotSource> when <c:protection> exists puts pivotSource BEFORE protection.
    let without_ps = after_replace.replace(
        "<c:pivotSource><c:name>[0]Sheet1!Pivot1</c:name><c:fmtId val=\"77\"/></c:pivotSource>",
        "",
    );
    sheetcore::patch::append_entry(&path, "xl/charts/chart1.xml", without_ps.as_bytes()).unwrap();
    let mut loaded = xlsx::load(&path).unwrap();
    loaded.sheets[0].charts[0].pivot_source = "[0]Sheet1!Pivot1".into();
    loaded.sheets[0].charts[0].content_dirty = false;
    loaded.sheets[0].charts_dirty = true;
    xlsx::save(&path, &loaded).unwrap();
    let reinserted = read_zip_text(&path, "xl/charts/chart1.xml");
    let i_ps = reinserted.find("<c:pivotSource>").expect("pivotSource reinserted");
    let i_prot = reinserted.find("<c:protection>").expect("protection");
    assert!(i_ps < i_prot, "pivotSource must precede protection:\n{reinserted}");

    // 3) Collab PortableChartSeries::from_pivot_series preserves authoritative multi-level cats & name.
    let pivot_ser = Series {
        name: "2024 Sales".into(),
        cats: vec!["East Apple".into(), "East Pear".into()],
        vals: vec![f64::NAN, 42.0],
        name_ref: "'Report'!$C$5".into(),
        cat_ref: "'Report'!$A$6:$B$7".into(),
        val_ref: "'Report'!$C$6:$C$7".into(),
        ..Series::default()
    };
    let wire = PortableChartSeries::from_pivot_series(&pivot_ser);
    assert_eq!(wire.cats, vec!["East Apple", "East Pear"]);
    assert_eq!(wire.vals, vec![None, Some(42.0)]);
    assert_eq!(wire.name, "2024 Sales");
    let round = wire.to_series();
    assert_eq!(round.cats, vec!["East Apple", "East Pear"]);
    assert!(round.vals[0].is_nan() && round.vals[1] == 42.0);
    let patch = PortableChartLinkPatch {
        hidden_categories: None,
        sheet: 0,
        chart_part: String::new(),
        chart_index: 0,
        previous_pivot_source: String::new(),
        previous_chart_digest: None,
        source_range: "'Report'!$A$5:$C$7".into(),
        pivot_source: "[0]Report!Pivot1".into(),
        series: vec![wire],
    };
    assert!(patch.valid());

    // 4) 1D horizontal row-oriented cat_ref ('$B$1:$E$1', 4 cats) must emit <c:strRef>,
    //    NOT <c:multiLvlStrRef>, while 2D multi-column PivotChart ('$A$5:$B$6') emits <c:multiLvlStrRef>.
    let row_oriented = Chart {
        kind: ChartKind::Column,
        series: vec![Series {
            name: "Q".into(),
            cats: vec!["Q1".into(), "Q2".into(), "Q3".into(), "Q4".into()],
            vals: vec![1.0, 2.0, 3.0, 4.0],
            cat_ref: "'Sheet1'!$B$1:$E$1".into(),
            val_ref: "'Sheet1'!$B$2:$E$2".into(),
            ..Series::default()
        }],
        ..Chart::default()
    };
    let row_xml = chart_xml_for_test(&row_oriented);
    assert!(
        row_xml.contains("<c:strRef><c:f>'Sheet1'!$B$1:$E$1</c:f>")
            && !row_xml.contains("<c:multiLvlStrRef>"),
        "1D horizontal row cat_ref must emit <c:strRef>, not <c:multiLvlStrRef>:\n{row_xml}"
    );
    let multi_lvl_pivot = Chart {
        kind: ChartKind::Column,
        pivot_source: "[0]Sheet1!Pivot1".into(),
        series: vec![Series {
            name: "Sales".into(),
            cats: vec!["East Apple".into(), "East Pear".into()],
            vals: vec![10.0, 20.0],
            cat_ref: "'Sheet1'!$A$5:$B$6".into(),
            val_ref: "'Sheet1'!$C$5:$C$6".into(),
            ..Series::default()
        }],
        ..Chart::default()
    };
    let multi_xml = chart_xml_for_test(&multi_lvl_pivot);
    assert!(
        multi_xml.contains("<c:multiLvlStrRef><c:f>'Sheet1'!$A$5:$B$6</c:f>"),
        "2D multi-column PivotChart must emit <c:multiLvlStrRef>:\n{multi_xml}"
    );
}

#[test]
fn m1_custom_error_bars_and_c15_datalabels_range_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m1_custom_err_dlr.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    for r in 0..4 {
        wb.sheets[0].set(r, 0, Cell { value: Value::Text(format!("Cat{r}").into()), formula: None });
        wb.sheets[0].set(r, 1, Cell { value: Value::Number((r + 1) as f64 * 10.0), formula: None });
        wb.sheets[0].set(r, 2, Cell { value: Value::Number(1.5), formula: None });
        wb.sheets[0].set(r, 3, Cell { value: Value::Number(0.5), formula: None });
        wb.sheets[0].set(r, 4, Cell { value: Value::Text(format!("Lbl{r}").into()), formula: None });
    }
    let seed = chart_from_selection(&wb.sheets[0], "Data", (0, 0, 3, 1), "M1", ChartKind::Column);
    wb.sheets[0].charts.push(seed);
    wb.sheets[0].charts_dirty = true;
    xlsx::save(&path, &wb).unwrap();

    let custom_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"
              xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
              xmlns:c15="http://schemas.microsoft.com/office/drawing/2012/chart">
  <c:chart>
    <c:plotArea><c:layout/>
      <c:barChart><c:barDir val="col"/><c:grouping val="clustered"/>
        <c:ser><c:idx val="0"/><c:order val="0"/>
          <c:errBars>
            <c:errDir val="y"/><c:errBarType val="both"/><c:errValType val="cust"/>
            <c:plus><c:numRef><c:f>Data!$C$2:$C$4</c:f><c:numCache><c:formatCode>General</c:formatCode><c:ptCount val="3"/><c:pt idx="0"><c:v>1.5</c:v></c:pt></c:numCache></c:numRef></c:plus>
            <c:minus><c:numRef><c:f>Data!$D$2:$D$4</c:f><c:numCache><c:formatCode>General</c:formatCode><c:ptCount val="3"/><c:pt idx="0"><c:v>0.5</c:v></c:pt></c:numCache></c:numRef></c:minus>
          </c:errBars>
          <c:cat><c:strRef><c:f>Data!$A$2:$A$4</c:f></c:strRef></c:cat>
          <c:val><c:numRef><c:f>Data!$B$2:$B$4</c:f></c:numRef></c:val>
          <c:extLst>
            <c:ext uri="{02D57815-91ED-43cb-92C2-25804820EDAC}">
              <c15:datalabelsRange>
                <c15:f>Data!$E$2:$E$4</c15:f>
                <c15:dlblRangeCache><c:ptCount val="3"/><c:pt idx="0"><c:v>OldLbl</c:v></c:pt></c15:dlblRangeCache>
              </c15:datalabelsRange>
            </c:ext>
          </c:extLst>
        </c:ser>
        <c:axId val="1"/><c:axId val="2"/>
      </c:barChart>
      <c:catAx><c:axId val="1"/><c:scaling/><c:delete val="0"/><c:axPos val="b"/><c:crossAx val="2"/></c:catAx>
      <c:valAx><c:axId val="2"/><c:scaling/><c:delete val="0"/><c:axPos val="l"/><c:crossAx val="1"/></c:valAx>
    </c:plotArea>
  </c:chart>
</c:chartSpace>"#;
    sheetcore::patch::append_entry(&path, "xl/charts/chart1.xml", custom_xml.as_bytes()).unwrap();

    let mut loaded = xlsx::load(&path).unwrap();
    let ser = &loaded.sheets[0].charts[0].series[0];
    assert!(ser.error_bars.is_none(), "cust errBars must NOT be misparsed as StdErr");
    assert_eq!(ser.raw_custom_err_bars.len(), 1);
    assert!(ser.raw_custom_err_bars[0].contains("Data!$C$2:$C$4"));

    // Structural row insert + sheet rename -> in-place save with receipt + adopt_document (!content_dirty).
    sheetcore::structural::apply_structural_wb(
        &mut loaded,
        0,
        &sheetcore::structural::Structural::InsertRows { at: 0, n: 2 },
    );
    assert!(sheetcore::sheet_ops::rename_sheet(&mut loaded, 0, "Metrics"));
    let receipt = xlsx::save_atomic_with_receipt(&path, &loaded).unwrap();
    receipt.adopt_document(&mut loaded, &path, true);
    assert!(loaded.sheets[0].charts[0].ref_fixes.is_empty(), "adopt_document drains ref_fixes");

    let patched = read_zip_text(&path, "xl/charts/chart1.xml");
    roxmltree::Document::parse(&patched).unwrap();
    assert!(!patched.contains("Data!"), "all refs including cust errBars & c15:f must update:\n{patched}");
    assert!(patched.contains("'Metrics'!$C$4:$C$6") || patched.contains("Metrics!$C$4:$C$6"), "{patched}");
    assert!(patched.contains("'Metrics'!$D$4:$D$6") || patched.contains("Metrics!$D$4:$D$6"), "{patched}");
    assert!(patched.contains("'Metrics'!$E$4:$E$6") || patched.contains("Metrics!$E$4:$E$6"), "{patched}");
    assert!(patched.contains("<c:v>Lbl1</c:v>") && !patched.contains("OldLbl"), "dlblRangeCache refreshed:\n{patched}");

    // Same-session (WITHOUT reloading from disk): edit title (content_dirty = true) -> save!
    // Must NOT revert custom errBars or c15:datalabelsRange back to stale "Data!".
    loaded.sheets[0].charts[0].title = "SameSessionRewrite".into();
    loaded.sheets[0].charts[0].content_dirty = true;
    loaded.sheets[0].charts_dirty = true;
    let receipt2 = xlsx::save_atomic_with_receipt(&path, &loaded).unwrap();
    receipt2.adopt_document(&mut loaded, &path, true);
    let rewritten = read_zip_text(&path, "xl/charts/chart1.xml");
    roxmltree::Document::parse(&rewritten).unwrap();
    assert!(!rewritten.contains("Data!"), "same-session full rewrite must not revert to Data!:\n{rewritten}");
    assert!(rewritten.contains(r#"<c:errValType val="cust"/>"#), "{rewritten}");
    assert!(rewritten.contains("Metrics'!$C$4:$C$6") || rewritten.contains("Metrics!$C$4:$C$6"), "{rewritten}");
    assert!(rewritten.contains("Metrics'!$D$4:$D$6") || rewritten.contains("Metrics!$D$4:$D$6"), "{rewritten}");
    assert!(rewritten.contains("c15:datalabelsRange"), "{rewritten}");
    assert!(rewritten.contains("Metrics'!$E$4:$E$6") || rewritten.contains("Metrics!$E$4:$E$6"), "{rewritten}");

    // Chained same-session rename ("Metrics" -> "KPI") + content_dirty edit -> save without reload!
    assert!(sheetcore::sheet_ops::rename_sheet(&mut loaded, 0, "KPI"));
    loaded.sheets[0].charts[0].title = "ChainedRenameRewrite".into();
    loaded.sheets[0].charts[0].content_dirty = true;
    loaded.sheets[0].charts_dirty = true;
    xlsx::save(&path, &loaded).unwrap();
    let chained = read_zip_text(&path, "xl/charts/chart1.xml");
    roxmltree::Document::parse(&chained).unwrap();
    assert!(!chained.contains("Data!") && !chained.contains("Metrics"), "chained rename must update:\n{chained}");
    assert!(chained.contains("KPI'!$C$4:$C$6") || chained.contains("KPI!$C$4:$C$6"), "{chained}");
    assert!(chained.contains("KPI'!$D$4:$D$6") || chained.contains("KPI!$D$4:$D$6"), "{chained}");
    assert!(chained.contains("KPI'!$E$4:$E$6") || chained.contains("KPI!$E$4:$E$6"), "{chained}");
}

#[test]
fn m2_serax_title_no_leak_and_axis_title_inplace_patching() {
    // 1) 3D chart with serAx title must NOT leak into chart.title or chart.title_ref.
    let xml_3d = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"
              xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
  <c:chart>
    <c:plotArea><c:layout/>
      <c:bar3DChart><c:barDir val="col"/><c:grouping val="clustered"/>
        <c:ser><c:idx val="0"/><c:order val="0"/><c:val><c:numRef><c:f>Data!$B$2:$B$3</c:f></c:numRef></c:val></c:ser>
        <c:axId val="1"/><c:axId val="2"/><c:axId val="3"/>
      </c:bar3DChart>
      <c:catAx><c:axId val="1"/><c:scaling/><c:delete val="0"/><c:axPos val="b"/><c:title><c:tx><c:strRef><c:f>Data!$A$1</c:f></c:strRef></c:tx></c:title><c:crossAx val="2"/></c:catAx>
      <c:valAx><c:axId val="2"/><c:scaling/><c:delete val="0"/><c:axPos val="l"/><c:title><c:tx><c:strRef><c:f>Data!$B$1</c:f></c:strRef></c:tx></c:title><c:crossAx val="1"/></c:valAx>
      <c:serAx><c:axId val="3"/><c:scaling/><c:delete val="0"/><c:axPos val="b"/><c:title><c:tx><c:strRef><c:f>Data!$C$1</c:f><c:strCache><c:ptCount val="1"/><c:pt idx="0"><c:v>DepthAxis</c:v></c:pt></c:strCache></c:strRef></c:tx></c:title><c:crossAx val="2"/></c:serAx>
    </c:plotArea>
  </c:chart>
</c:chartSpace>"#;
    let parsed_3d = parse_chart(xml_3d).unwrap();
    assert!(parsed_3d.title.is_empty(), "serAx title leaked into chart.title: {:?}", parsed_3d.title);
    assert!(parsed_3d.title_ref.is_empty(), "serAx title_ref leaked into chart.title_ref: {:?}", parsed_3d.title_ref);
    assert_eq!(parsed_3d.x_axis.title_ref, "Data!$A$1");
    assert_eq!(parsed_3d.y_axis.title_ref, "Data!$B$1");
    assert!(parsed_3d.extra_refs.contains(&"Data!$C$1".to_string()));

    // 2) Y-before-X Scatter chart + horizontal bar secondary valAx (axPos="t") in-place patching!
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m2_axis_patch.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    let seed = Chart {
        kind: ChartKind::Scatter,
        series: vec![Series { name: "S".into(), xv: vec![1.0], vals: vec![2.0], ..Series::default() }],
        ..Chart::default()
    };
    wb.sheets[0].charts.push(seed);
    wb.sheets[0].charts_dirty = true;
    xlsx::save(&path, &wb).unwrap();

    // Inject Y-before-X Scatter XML (valAx axPos="l" comes BEFORE valAx axPos="b"!).
    let y_first_scatter = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea><c:layout/>
    <c:scatterChart><c:scatterStyle val="lineMarker"/>
      <c:ser><c:idx val="0"/><c:order val="0"/>
        <c:xVal><c:numRef><c:f>Data!$A$2:$A$3</c:f></c:numRef></c:xVal>
        <c:yVal><c:numRef><c:f>Data!$B$2:$B$3</c:f></c:numRef></c:yVal>
      </c:ser>
      <c:axId val="2"/><c:axId val="1"/>
    </c:scatterChart>
    <c:valAx><c:axId val="2"/><c:scaling/><c:delete val="0"/><c:axPos val="l"/><c:title><c:tx><c:strRef><c:f>Data!$Y$1</c:f></c:strRef></c:tx></c:title><c:crossAx val="1"/></c:valAx>
    <c:valAx><c:axId val="1"/><c:scaling/><c:delete val="0"/><c:axPos val="b"/><c:title><c:tx><c:strRef><c:f>Data!$X$1</c:f></c:strRef></c:tx></c:title><c:crossAx val="2"/></c:valAx>
  </c:plotArea></c:chart>
</c:chartSpace>"#;
    sheetcore::patch::append_entry(&path, "xl/charts/chart1.xml", y_first_scatter.as_bytes()).unwrap();

    let mut loaded = xlsx::load(&path).unwrap();
    assert_eq!(loaded.sheets[0].charts[0].x_axis.title_ref, "Data!$X$1");
    assert_eq!(loaded.sheets[0].charts[0].y_axis.title_ref, "Data!$Y$1");
    assert!(sheetcore::sheet_ops::rename_sheet(&mut loaded, 0, "XY"));
    xlsx::save(&path, &loaded).unwrap();
    let after_xy = read_zip_text(&path, "xl/charts/chart1.xml");
    // Ensure Y axis still gets $Y$1 and X axis still gets $X$1 (no swap!).
    let doc = roxmltree::Document::parse(&after_xy).unwrap();
    let val_axes: Vec<_> = doc.descendants().filter(|n| n.tag_name().name() == "valAx").collect();
    let ax_l = &after_xy[val_axes[0].range()];
    let ax_b = &after_xy[val_axes[1].range()];
    assert!(ax_l.contains("$Y$1") && !ax_l.contains("$X$1"), "axPos=l swapped:\n{after_xy}");
    assert!(ax_b.contains("$X$1") && !ax_b.contains("$Y$1"), "axPos=b swapped:\n{after_xy}");

    // 3) Omitted val on <c:delete/> (OOXML CT_Boolean default = true) marks axis hidden on parse
    //    so a visible axis on the same side wins instead of the deleted one.
    let hidden_del_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea><c:layout/>
    <c:barChart><c:barDir val="col"/><c:grouping val="clustered"/>
      <c:ser><c:idx val="0"/><c:order val="0"/><c:val><c:numLit><c:ptCount val="1"/><c:pt idx="0"><c:v>1</c:v></c:pt></c:numLit></c:val></c:ser>
      <c:axId val="1"/><c:axId val="2"/>
    </c:barChart>
    <c:catAx><c:axId val="3"/><c:scaling/><c:delete/><c:axPos val="b"/><c:title><c:tx><c:strRef><c:f>Data!$H$1</c:f></c:strRef></c:tx></c:title><c:crossAx val="2"/></c:catAx>
    <c:catAx><c:axId val="1"/><c:scaling/><c:delete val="0"/><c:axPos val="b"/><c:title><c:tx><c:strRef><c:f>Data!$V$1</c:f></c:strRef></c:tx></c:title><c:crossAx val="2"/></c:catAx>
    <c:valAx><c:axId val="2"/><c:scaling/><c:delete val="0"/><c:axPos val="l"/><c:crossAx val="1"/></c:valAx>
  </c:plotArea></c:chart>
</c:chartSpace>"#;
    let parsed_hd = parse_chart(hidden_del_xml).unwrap();
    assert_eq!(parsed_hd.x_axis.title_ref, "Data!$V$1", "visible catAx must beat <c:delete/> hidden catAx");
    assert!(parsed_hd.extra_refs.contains(&"Data!$H$1".to_string()));
}

#[test]
fn m4_m8_m9_qualify_source_range_ct_boolean_and_apostrophe_alignment() {
    // 1) M-4: qualify_unqualified_refs_with_sheet covers title_ref, axis title_refs, and extra_refs.
    let mut qch = Chart {
        source_range: "$A$1:$B$5".into(),
        title_ref: "$A$1".into(),
        extra_refs: vec!["$D$1:$D$5".into()],
        series: vec![Series {
            name_ref: "$B$1".into(),
            cat_ref: "$A$2:$A$5".into(),
            val_ref: "$B$2:$B$5".into(),
            ..Series::default()
        }],
        ..Chart::default()
    };
    qch.x_axis.title_ref = "$C$1".into();
    qch.y_axis.title_ref = "$C$2".into();
    qch.y2_axis.title_ref = "$C$3".into();
    qch.qualify_unqualified_refs_with_sheet("Q1'25");
    assert_eq!(qch.source_range, "'Q1''25'!$A$1:$B$5");
    assert_eq!(qch.title_ref, "'Q1''25'!$A$1");
    assert_eq!(qch.x_axis.title_ref, "'Q1''25'!$C$1");
    assert_eq!(qch.y_axis.title_ref, "'Q1''25'!$C$2");
    assert_eq!(qch.y2_axis.title_ref, "'Q1''25'!$C$3");
    assert_eq!(qch.extra_refs, vec!["'Q1''25'!$D$1:$D$5"]);

    // 2) M-4: patch_existing_chart_in_place updates <cellan:meta sourceRange="..."/> on rename/shift.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m4_source_range.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "OldName".into();
    wb.sheets[0].set(0, 0, Cell { value: Value::Text("Cat".into()), formula: None });
    wb.sheets[0].set(0, 1, Cell { value: Value::Text("Val".into()), formula: None });
    wb.sheets[0].set(1, 0, Cell { value: Value::Text("A".into()), formula: None });
    wb.sheets[0].set(1, 1, Cell { value: Value::Number(10.0), formula: None });
    let ch = chart_from_selection(&wb.sheets[0], "OldName", (0, 0, 1, 1), "SR", ChartKind::Column);
    wb.sheets[0].charts.push(ch);
    wb.sheets[0].charts_dirty = true;
    xlsx::save(&path, &wb).unwrap();

    // Inject single-quoted sourceRange='OldName!$A$1:$B$2' and rename to a sheet name with space
    // ("New Name") so sync_cellan_source_range_xml must never produce malformed XML with single quotes.
    let before_sq = read_zip_text(&path, "xl/charts/chart1.xml").replace(
        "sourceRange=\"'OldName'!$A$1:$B$2\"",
        "sourceRange='OldName!$A$1:$B$2'",
    );
    sheetcore::patch::append_entry(&path, "xl/charts/chart1.xml", before_sq.as_bytes()).unwrap();

    let mut loaded = xlsx::load(&path).unwrap();
    assert!(!loaded.sheets[0].charts[0].content_dirty);
    assert!(sheetcore::sheet_ops::rename_sheet(&mut loaded, 0, "New Name"));
    xlsx::save(&path, &loaded).unwrap();
    let saved_xml = read_zip_text(&path, "xl/charts/chart1.xml");
    roxmltree::Document::parse(&saved_xml).expect("single-quoted sourceRange update must remain valid XML");
    assert!(
        saved_xml.contains(r#"sourceRange="'New Name'!$A$1:$B$2""#),
        "cellan:meta sourceRange must be updated in-place with valid double quotes:\n{saved_xml}"
    );
    assert!(!saved_xml.contains("OldName"), "{saved_xml}");

    // 2b) Live refresh of a 2D multi-column cat_ref on a non-PivotChart must keep row-concatenated labels.
    let mut sh_2d = Sheet::new("Multi2D");
    sh_2d.set(0, 0, Cell { value: Value::Text("East".into()), formula: None });
    sh_2d.set(0, 1, Cell { value: Value::Text("Apple".into()), formula: None });
    sh_2d.set(0, 2, Cell { value: Value::Number(10.0), formula: None });
    sh_2d.set(1, 0, Cell { value: Value::Text("West".into()), formula: None });
    sh_2d.set(1, 1, Cell { value: Value::Text("Pear".into()), formula: None });
    sh_2d.set(1, 2, Cell { value: Value::Number(20.0), formula: None });
    let mut ch_2d = Chart {
        kind: ChartKind::Column,
        series: vec![Series {
            cat_ref: "Multi2D!$A$1:$B$2".into(),
            val_ref: "Multi2D!$C$1:$C$2".into(),
            ..Series::default()
        }],
        ..Chart::default()
    };
    refresh_chart_from_sheets(&mut ch_2d, &[sh_2d], 0, None, sheetcore::model::DateSystem::D1900);
    assert_eq!(ch_2d.series[0].cats, vec!["East Apple", "West Pear"]);

    // 3) M-8: OOXML CT_Boolean val="true" and omitted val on all 6 data label flags.
    let ct_bool_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart">
  <c:chart><c:plotArea><c:layout/>
    <c:barChart><c:barDir val="col"/><c:grouping val="clustered"/>
      <c:ser><c:idx val="0"/><c:order val="0"/>
        <c:dLbls>
          <c:showLegendKey/>
          <c:showVal val="true"/>
          <c:showCatName/>
          <c:showSerName val="true"/>
          <c:showPercent/>
          <c:showLeaderLines val="true"/>
        </c:dLbls>
        <c:val><c:numLit><c:ptCount val="1"/><c:pt idx="0"><c:v>5</c:v></c:pt></c:numLit></c:val>
      </c:ser>
      <c:axId val="1"/><c:axId val="2"/>
    </c:barChart>
    <c:catAx><c:axId val="1"/><c:scaling/><c:delete val="0"/><c:axPos val="b"/><c:crossAx val="2"/></c:catAx>
    <c:valAx><c:axId val="2"/><c:scaling/><c:delete val="0"/><c:axPos val="l"/><c:crossAx val="1"/></c:valAx>
  </c:plotArea></c:chart>
</c:chartSpace>"#;
    let bch = parse_chart(ct_bool_xml).unwrap();
    assert!(bch.show_labels, "showVal val=\"true\"");
    assert!(bch.label_opts.show_legend_key, "omitted val on showLegendKey");
    assert!(bch.label_opts.show_cat, "omitted val on showCatName");
    assert!(bch.label_opts.show_ser, "showSerName val=\"true\"");
    assert!(bch.label_opts.show_pct, "omitted val on showPercent");
    assert!(bch.label_opts.leader_lines, "showLeaderLines val=\"true\"");

    // 4) M-9: chart_from_selection escapes apostrophes and preserves blank category & value slot alignment.
    let mut sh = Sheet::new("Q1'25");
    sh.set(0, 0, Cell { value: Value::Text("Month".into()), formula: None });
    sh.set(0, 1, Cell { value: Value::Text("Rev".into()), formula: None });
    sh.set(1, 0, Cell { value: Value::Text("Jan".into()), formula: None });
    sh.set(1, 1, Cell { value: Value::Number(10.0), formula: None });
    // row 2: blank category AND blank value
    sh.set(3, 0, Cell { value: Value::Text("Mar".into()), formula: None });
    sh.set(3, 1, Cell { value: Value::Number(30.0), formula: None });
    let sel_ch = chart_from_selection(&sh, "Q1'25", (0, 0, 3, 1), "Sales", ChartKind::Column);
    assert_eq!(sel_ch.source_range, "'Q1''25'!$A$1:$B$4");
    assert_eq!(sel_ch.series[0].name_ref, "'Q1''25'!$B$1");
    assert_eq!(sel_ch.series[0].cat_ref, "'Q1''25'!$A$2:$A$4");
    assert_eq!(sel_ch.series[0].val_ref, "'Q1''25'!$B$2:$B$4");
    assert_eq!(sel_ch.series[0].cats, vec!["Jan", "", "Mar"]);
    assert_eq!(sel_ch.series[0].vals.len(), 3);
    assert_eq!(sel_ch.series[0].vals[0], 10.0);
    assert!(sel_ch.series[0].vals[1].is_nan());
    assert_eq!(sel_ch.series[0].vals[2], 30.0);
}
