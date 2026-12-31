use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use sheetcore::canvas_sync::{
    CanvasChartDiff, CanvasObjectsPatch, PortableChart, PortablePictureMeta,
};
use sheetcore::cell_images::{
    Assets, CellImage, import_cell_images_into_workbook, rewrite_formula_image_ids,
};
use sheetcore::cf::CfBlock;
use sheetcore::charts::{Chart, ChartKind, Series};
use sheetcore::dv::{DataValidation, DvKind};
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::pic::{MediaDigest, Picture};
use sheetcore::protection::SheetProtection;
use sheetcore::room_tx::{PortableNewSheet, SheetTabPatch};
use sheetcore::sparkline::Sparkline;
use sheetcore::table::Table;
use sheetcore::textbox::TextBox;
use sheetcore::tx::TxError;
use sheetcore::workbook_slim::{WorkbookSlimIntent, analyze_workbook, preflight_slim};

fn sample_png(tag: u8, len: usize) -> Vec<u8> {
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    out.resize(len.max(16), tag);
    out
}

fn val_cell(value: Value) -> Cell {
    Cell {
        value,
        formula: None,
    }
}

fn make_cell_image(tag: u8, alt: &str) -> CellImage {
    CellImage {
        data: Arc::new(sample_png(tag, 64)),
        ext: "png".into(),
        alt: alt.into(),
        width: 32,
        height: 32,
    }
}

#[test]
fn c2_portable_new_sheet_captures_multi_literal_and_computed_dispimg_and_remaps_collisions_with_undo()
{
    let mut src = Workbook::new_blank();
    src.sheet_mut(0).name = "Catalog".into();
    src.cell_images
        .insert("ID_SHARED".into(), make_cell_image(0x11, "src-shared"));
    src.cell_image_catalog.insert("ID_SHARED".into());
    src.cell_images
        .insert("ID_ALT".into(), make_cell_image(0x22, "src-alt"));
    src.cell_image_catalog.insert("ID_ALT".into());
    src.cell_images
        .insert("ID_DYN".into(), make_cell_image(0x33, "src-dyn"));
    src.cell_image_catalog.insert("ID_DYN".into());
    src.cell_images
        .insert("ID_RETIRED".into(), make_cell_image(0x44, "src-retired"));
    src.cell_image_catalog.insert("ID_RETIRED".into());

    let sh = src.sheet_mut(0);
    sh.set(0, 0, val_cell(Value::Number(1.0)));
    sh.set(
        0,
        1,
        Cell {
            value: Value::Empty,
            formula: Some(r#"=IF(A1=1,DISPIMG("ID_SHARED",1),_xlfn.DISPIMG("ID_ALT",1))"#.into()),
        },
    );
    sh.set(1, 0, val_cell(Value::text("ID_DYN")));
    sh.set(
        1,
        1,
        Cell {
            value: Value::Empty,
            formula: Some("=DISPIMG(A2,1)".into()),
        },
    );
    sh.set(
        2,
        1,
        Cell {
            value: Value::Empty,
            formula: Some(r#"=_xlfn.DISPIMG("ID_RETIRED",1)"#.into()),
        },
    );

    let captured = PortableNewSheet::capture(&src, src.sheet(0));
    let cap_has = |id: &str| captured.cell_images.iter().any(|(k, _)| k == id);
    assert!(
        cap_has("ID_SHARED"),
        "multi-literal branch 1 must be captured"
    );
    assert!(
        cap_has("ID_ALT"),
        "multi-literal branch 2 must be captured"
    );
    assert!(
        cap_has("ID_DYN"),
        "computed DISPIMG(A2,1) target must be captured"
    );
    assert!(
        cap_has("ID_RETIRED"),
        "retired-in-dest image must be captured"
    );

    // Destination workbook has DIFFERENT bytes under ID_SHARED and has ID_RETIRED in retired_cell_images.
    let mut dst = Workbook::new_blank();
    let dst_existing = make_cell_image(0x99, "dst-original");
    dst.cell_images
        .insert("ID_SHARED".into(), dst_existing.clone());
    dst.cell_image_catalog.insert("ID_SHARED".into());
    dst.retired_cell_images.insert("ID_RETIRED".into());

    let patch = SheetTabPatch::prepare_insert_sheet(&dst, &src, src.sheet(0), 1)
        .expect("prepare_insert_sheet should succeed");
    let canonical = patch
        .canonical_forward(&dst)
        .expect("canonical_forward must succeed on matching dst");
    assert!(canonical.matches(&dst, true));

    // Apply forward on both host and replica, then verify Undo matches and restores dst cleanly.
    let mut replica = dst.clone();
    canonical.apply_committed(&mut dst, true);
    canonical.apply_committed(&mut replica, true);

    assert_eq!(dst.sheets.len(), 2);
    assert_eq!(replica.sheets.len(), 2);
    // Pre-existing destination asset under ID_SHARED must remain untouched.
    assert_eq!(dst.cell_images.get("ID_SHARED"), Some(&dst_existing));
    assert_eq!(replica.cell_images.get("ID_SHARED"), Some(&dst_existing));
    // Re-introduced ID_RETIRED must be removed from retired_cell_images and registered in catalog.
    assert!(!dst.retired_cell_images.contains("ID_RETIRED"));
    assert!(dst.cell_images.contains_key("ID_RETIRED"));
    assert!(dst.cell_image_catalog.contains("ID_RETIRED"));
    // Colliding source ID_SHARED must be remapped to ID_SHARED_2 and formula rewritten.
    assert_eq!(
        dst.cell_images.get("ID_SHARED_2").map(|i| i.alt.as_str()),
        Some("src-shared")
    );
    assert!(dst.cell_image_catalog.contains("ID_SHARED_2"));
    let f_b1 = dst.sheet(1).formula_of(0, 1).expect("B1 formula");
    assert!(
        f_b1.contains(r#"DISPIMG("ID_SHARED_2",1)"#),
        "colliding ID must be rewritten in formula: {f_b1}"
    );
    assert!(
        f_b1.contains(r#"_xlfn.DISPIMG("ID_ALT",1)"#),
        "non-colliding branch must stay intact: {f_b1}"
    );
    assert_eq!(dst.sheet(1).formula_of(0, 1), replica.sheet(1).formula_of(0, 1));

    // Undo must match live contents on both peers and restore original sheet count.
    assert!(canonical.matches(&dst, false));
    assert!(canonical.matches(&replica, false));
    canonical.apply_committed(&mut dst, false);
    canonical.apply_committed(&mut replica, false);
    assert_eq!(dst.sheets.len(), 1);
    assert_eq!(replica.sheets.len(), 1);
    assert_eq!(dst.cell_images.get("ID_SHARED"), Some(&dst_existing));
}

#[test]
fn c2_portable_new_sheet_unmodeled_collab_objects_detects_all_unsupported_types() {
    let clean = Sheet::new("Clean");
    assert!(PortableNewSheet::unmodeled_collab_objects(&clean).is_empty());

    let mut sh = Sheet::new("Rich");
    sh.charts.push(Chart::default());
    sh.pictures.push(Picture::default());
    sh.textboxes.push(TextBox::default());
    sh.tables.push(Table {
        name: "T1".into(),
        display: "T1".into(),
        range: (0, 0, 2, 1),
        columns: vec!["Col1".into()],
        column_ids: vec![1],
        ..Default::default()
    });
    sh.cf.blocks.push(CfBlock {
        ranges: vec![(0, 0, 0, 0)],
        ..Default::default()
    });
    sh.dv.push(DataValidation {
        ranges: vec![(0, 0, 0, 0)],
        kind: DvKind::Whole,
        f1: "1".into(),
        f2: "10".into(),
        ..Default::default()
    });
    sh.sparklines.push(Sparkline::default());
    sh.protection = Some(SheetProtection::default());

    let unmodeled = PortableNewSheet::unmodeled_collab_objects(&sh);
    assert!(
        unmodeled.len() >= 8,
        "all unmodeled collab sheet objects must be reported: {unmodeled:?}"
    );
}

#[test]
fn c2_import_cell_images_remaps_collisions_clears_retired_and_rewrites_formulas_safely() {
    let mut dst = Workbook::new_blank();
    dst.cell_images
        .insert("IMG_A".into(), make_cell_image(0x01, "dst-a"));
    dst.cell_image_catalog.insert("IMG_A".into());
    dst.retired_cell_images.insert("IMG_B".into());

    let mut src_assets: Assets = BTreeMap::new();
    src_assets.insert("IMG_A".into(), make_cell_image(0x02, "src-a-diff"));
    src_assets.insert("IMG_B".into(), make_cell_image(0x03, "src-b"));
    let needed: HashSet<String> = ["IMG_A".into(), "IMG_B".into()].into_iter().collect();

    let (remap, added) = import_cell_images_into_workbook(&mut dst, &src_assets, &needed);
    assert_eq!(remap.get("IMG_A").map(String::as_str), Some("IMG_A_2"));
    assert!(!remap.contains_key("IMG_B"));
    assert!(added.contains(&"IMG_A_2".to_string()));
    assert!(added.contains(&"IMG_B".to_string()));
    assert!(!dst.retired_cell_images.contains("IMG_B"));
    assert!(dst.cell_image_catalog.contains("IMG_A_2"));
    assert!(dst.cell_image_catalog.contains("IMG_B"));

    // Only string-literal first arg of DISPIMG is rewritten; non-DISPIMG strings and
    // single-quoted sheet names containing `"` stay intact and never desync scanning.
    let f = r#"=IF("IMG_A"="IMG_A",_xlfn.DISPIMG("IMG_A",1),DISPIMG("IMG_B",1))"#;
    let rewritten = rewrite_formula_image_ids(f, &remap);
    assert_eq!(
        rewritten,
        r#"=IF("IMG_A"="IMG_A",_xlfn.DISPIMG("IMG_A_2",1),DISPIMG("IMG_B",1))"#
    );
    let quoted_sheet = r#"='A"B'!C1 & DISPIMG("IMG_A",1)"#;
    assert_eq!(
        rewrite_formula_image_ids(quoted_sheet, &remap),
        r#"='A"B'!C1 & DISPIMG("IMG_A_2",1)"#
    );
}

#[test]
fn h3_portable_chart_validates_and_compares_title_ref_and_extra_refs() {
    let mut ch = Chart {
        kind: ChartKind::Bar,
        title: "Sales".into(),
        title_ref: "Sheet1!$A$1".into(),
        extra_refs: vec!["Sheet1!$C$1:$C$5".into()],
        ..Chart::default()
    };
    let p1 = PortableChart::from_chart(&ch);
    assert!(p1.valid());

    // Changing title_ref must make same_chart_content false.
    ch.title_ref = "Sheet1!$A$2".into();
    let p2 = PortableChart::from_chart(&ch);
    assert!(!p1.same_chart_content(&p2));

    // Changing extra_refs must make same_chart_content false.
    let mut ch3 = Chart {
        kind: ChartKind::Bar,
        title: "Sales".into(),
        title_ref: "Sheet1!$A$1".into(),
        extra_refs: vec!["Sheet1!$D$1:$D$5".into()],
        ..Chart::default()
    };
    let p3 = PortableChart::from_chart(&ch3);
    assert!(!p1.same_chart_content(&p3));

    // Oversized title_ref must fail validation.
    ch3.title_ref = "A".repeat(70_000);
    assert!(!PortableChart::from_chart(&ch3).valid());

    // Oversized extra_refs entry must fail validation.
    let ch4 = Chart {
        extra_refs: vec!["B".repeat(70_000)],
        ..Chart::default()
    };
    assert!(!PortableChart::from_chart(&ch4).valid());
}

fn read_zip_utf8(path: &std::path::Path, entry: &str) -> String {
    use std::io::Read;
    let f = std::fs::File::open(path).expect("open xlsx");
    let mut zip = zip::ZipArchive::new(f).expect("read zip");
    let mut file = zip
        .by_name(entry)
        .unwrap_or_else(|e| panic!("missing zip entry {entry}: {e}"));
    let mut s = String::new();
    file.read_to_string(&mut s).expect("utf8");
    s
}

fn write_real_chartex_roundtrip_xlsx(path: &std::path::Path) {
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, val_cell(Value::text("OldTitle")));
        sh.set(1, 0, val_cell(Value::text("NewTitle")));
        sh.set(0, 1, val_cell(Value::Number(10.0)));
        sh.set(1, 1, val_cell(Value::Number(20.0)));
        sh.set(2, 1, val_cell(Value::Number(25.0)));
        sh.set(0, 2, val_cell(Value::Number(30.0)));
        sh.set(1, 2, val_cell(Value::Number(40.0)));
        sh.set(2, 2, val_cell(Value::Number(50.0)));
        sh.set(0, 3, val_cell(Value::text("OldXAxis")));
        sh.set(1, 3, val_cell(Value::text("NewXAxis")));
        sh.set(0, 4, val_cell(Value::text("OldYAxis")));
        sh.set(1, 4, val_cell(Value::text("NewYAxis")));
        sh.set(0, 5, val_cell(Value::text("Cat1")));
        sh.set(1, 5, val_cell(Value::text("Cat2")));
        sh.set(2, 5, val_cell(Value::text("Cat3")));
    }
    sheetcore::xlsx::save_atomic(path, &wb).unwrap();

    let drawing_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing"
          xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
          xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
          xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006"
          xmlns:cx="http://schemas.microsoft.com/office/drawing/2014/chartex">
  <mc:AlternateContent>
    <mc:Choice Requires="cx1" xmlns:cx1="http://schemas.microsoft.com/office/drawing/2015/9/8/chartex">
      <xdr:twoCellAnchor>
        <xdr:from><xdr:col>6</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
        <xdr:to><xdr:col>12</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>12</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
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
        <xdr:from><xdr:col>6</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
        <xdr:to><xdr:col>12</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>12</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
        <xdr:sp><xdr:nvSpPr><xdr:cNvPr id="3" name="Fallback1"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr/></xdr:sp>
        <xdr:clientData/>
      </xdr:twoCellAnchor>
    </mc:Fallback>
  </mc:AlternateContent>
  <mc:AlternateContent>
    <mc:Choice Requires="cx1" xmlns:cx1="http://schemas.microsoft.com/office/drawing/2015/9/8/chartex">
      <xdr:twoCellAnchor>
        <xdr:from><xdr:col>13</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
        <xdr:to><xdr:col>19</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>12</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
        <xdr:graphicFrame macro="">
          <xdr:nvGraphicFramePr><xdr:cNvPr id="4" name="RegionMap 1"/><xdr:cNvGraphicFramePr/></xdr:nvGraphicFramePr>
          <xdr:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/></xdr:xfrm>
          <a:graphic><a:graphicData uri="http://schemas.microsoft.com/office/drawing/2014/chartex"><cx:chart r:id="rId2"/></a:graphicData></a:graphic>
        </xdr:graphicFrame>
        <xdr:clientData/>
      </xdr:twoCellAnchor>
    </mc:Choice>
    <mc:Fallback>
      <xdr:twoCellAnchor>
        <xdr:from><xdr:col>13</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
        <xdr:to><xdr:col>19</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>12</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
        <xdr:sp><xdr:nvSpPr><xdr:cNvPr id="5" name="Fallback2"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr/></xdr:sp>
        <xdr:clientData/>
      </xdr:twoCellAnchor>
    </mc:Fallback>
  </mc:AlternateContent>
</xdr:wsDr>"#;

    let chartex_waterfall = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<cx:chartSpace xmlns:cx="http://schemas.microsoft.com/office/drawing/2014/chartex">
  <cx:chartData><cx:data id="0">
    <cx:strDim type="cat"><cx:f>Sheet1!$F$1:$F$2</cx:f><cx:lvl ptCount="2"><cx:pt idx="0">Cat1</cx:pt><cx:pt idx="1">Cat2</cx:pt></cx:lvl></cx:strDim>
    <cx:numDim type="val"><cx:f>Sheet1!$B$1:$B$2</cx:f><cx:lvl ptCount="2"><cx:pt idx="0">10</cx:pt><cx:pt idx="1">20</cx:pt></cx:lvl></cx:numDim>
    <cx:numDim type="val"><cx:f>Sheet1!$C$1:$C$2</cx:f><cx:lvl ptCount="2"><cx:pt idx="0">30</cx:pt><cx:pt idx="1">40</cx:pt></cx:lvl></cx:numDim>
  </cx:data></cx:chartData>
  <cx:chart>
    <cx:title><cx:tx><cx:txData><cx:f>Sheet1!$A$1</cx:f><cx:v>OldTitle</cx:v></cx:txData></cx:tx></cx:title>
    <cx:plotArea>
      <cx:plotAreaRegion><cx:series layoutId="waterfall"><cx:dataId val="0"/></cx:series></cx:plotAreaRegion>
      <cx:axis id="0"><cx:title><cx:tx><cx:txData><cx:f>Sheet1!$D$1</cx:f><cx:v>OldXAxis</cx:v></cx:txData></cx:tx></cx:title></cx:axis>
      <cx:axis id="1"><cx:title><cx:tx><cx:txData><cx:f>Sheet1!$E$1</cx:f><cx:v>OldYAxis</cx:v></cx:txData></cx:tx></cx:title></cx:axis>
    </cx:plotArea>
  </cx:chart>
</cx:chartSpace>"#;

    let chartex_unknown = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<cx:chartSpace xmlns:cx="http://schemas.microsoft.com/office/drawing/2014/chartex">
  <cx:chartData><cx:data id="0">
    <cx:strDim type="cat"><cx:f>Sheet1!$F$1:$F$2</cx:f><cx:lvl ptCount="2"><cx:pt idx="0">Cat1</cx:pt><cx:pt idx="1">Cat2</cx:pt></cx:lvl></cx:strDim>
    <cx:numDim type="val"><cx:f>Sheet1!$C$1:$C$2</cx:f><cx:lvl ptCount="2"><cx:pt idx="0">30</cx:pt><cx:pt idx="1">40</cx:pt></cx:lvl></cx:numDim>
  </cx:data></cx:chartData>
  <cx:chart>
    <cx:title><cx:tx><cx:txData><cx:f>Sheet1!$A$1</cx:f><cx:v>OldTitle</cx:v></cx:txData></cx:tx></cx:title>
    <cx:plotArea><cx:plotAreaRegion><cx:series layoutId="regionMap"><cx:dataId val="0"/></cx:series></cx:plotAreaRegion></cx:plotArea>
  </cx:chart>
</cx:chartSpace>"#;

    let drawing_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.microsoft.com/office/2014/relationships/chartEx" Target="../charts/chartEx1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.microsoft.com/office/2014/relationships/chartEx" Target="../charts/chartEx2.xml"/>
</Relationships>"#;
    let sheet_rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing" Target="../drawings/drawing1.xml"/>
</Relationships>"#;
    let sheet_xml = read_zip_utf8(path, "xl/worksheets/sheet1.xml")
        .replace("</worksheet>", r#"<drawing r:id="rId1"/></worksheet>"#);
    let ct_xml = read_zip_utf8(path, "[Content_Types].xml").replace(
        "</Types>",
        concat!(
            r#"<Override PartName="/xl/drawings/drawing1.xml" ContentType="application/vnd.openxmlformats-officedocument.drawing+xml"/>"#,
            r#"<Override PartName="/xl/charts/chartEx1.xml" ContentType="application/vnd.ms-office.chartex+xml"/>"#,
            r#"<Override PartName="/xl/charts/chartEx2.xml" ContentType="application/vnd.ms-office.chartex+xml"/>"#,
            "</Types>",
        ),
    );
    sheetcore::patch::append_entries(
        path,
        &[
            ("xl/worksheets/sheet1.xml".into(), sheet_xml.into_bytes()),
            ("xl/worksheets/_rels/sheet1.xml.rels".into(), sheet_rels.as_bytes().to_vec()),
            ("xl/drawings/drawing1.xml".into(), drawing_xml.as_bytes().to_vec()),
            ("xl/drawings/_rels/drawing1.xml.rels".into(), drawing_rels.as_bytes().to_vec()),
            ("xl/charts/chartEx1.xml".into(), chartex_waterfall.as_bytes().to_vec()),
            ("xl/charts/chartEx2.xml".into(), chartex_unknown.as_bytes().to_vec()),
            ("[Content_Types].xml".into(), ct_xml.into_bytes()),
        ],
    )
    .unwrap();
}

fn chartex_formula_texts(xml: &str) -> Vec<String> {
    let doc = roxmltree::Document::parse(xml).expect("valid chartEx XML");
    doc.descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "f")
        .map(|n| {
            n.children()
                .filter(|c| c.is_text())
                .filter_map(|c| c.text())
                .collect::<String>()
                .trim()
                .to_owned()
        })
        .collect()
}

#[test]
fn h3_canvas_chart_diff_synthesizes_ref_fixes_on_persisted_chartex_and_unknown_and_roundtrips_xlsx()
{
    let mut wb = Workbook::new_blank();
    {
        let sh = wb.sheet_mut(0);
        sh.set(0, 0, val_cell(Value::text("OldTitle")));
        sh.set(1, 0, val_cell(Value::text("NewTitle")));
        sh.set(0, 1, val_cell(Value::Number(10.0)));
        sh.set(1, 1, val_cell(Value::Number(20.0)));
        sh.set(0, 2, val_cell(Value::Number(30.0)));
        sh.set(1, 2, val_cell(Value::Number(40.0)));
    }
    let mut chart_before = Chart {
        kind: ChartKind::Unknown,
        is_chartex: true,
        part: "xl/charts/chartEx1.xml".into(),
        drawing: "xl/drawings/drawing1.xml".into(),
        title_ref: "Sheet1!$A$1".into(),
        extra_refs: vec!["Sheet1!$C$1:$C$2".into()],
        series: vec![Series {
            name: "S1".into(),
            val_ref: "Sheet1!$B$1:$B$2".into(),
            ..Series::default()
        }],
        ..Chart::default()
    };
    chart_before.x_axis.title_ref = "Sheet1!$A$1".into();
    let mut chart_after = chart_before.clone();
    chart_after.title_ref = "Sheet1!$A$2".into();
    chart_after.x_axis.title_ref = "Sheet1!$A$2".into();
    chart_after.extra_refs = vec!["Sheet1!$C$2:$C$3".into()];
    chart_after.series[0].val_ref = "Sheet1!$B$2:$B$3".into();

    wb.sheet_mut(0).charts.push(chart_before.clone());

    let diff = CanvasChartDiff::from_slices(
        std::slice::from_ref(&chart_before),
        std::slice::from_ref(&chart_after),
        &[],
        &[],
    )
    .expect("diff must be produced when refs change");
    assert!(diff.wire_valid());

    // Apply forward and check synthesized ref_fixes.
    diff.apply_committed(&mut wb, 0, true);
    let updated = &wb.sheet(0).charts[0];
    assert_eq!(updated.title_ref, "Sheet1!$A$2");
    assert_eq!(updated.extra_refs, vec!["Sheet1!$C$2:$C$3".to_string()]);
    assert!(
        updated
            .ref_fixes
            .contains(&("Sheet1!$A$1".into(), "Sheet1!$A$2".into())),
        "title_ref change must synthesize ref_fix: {:?}",
        updated.ref_fixes
    );
    assert!(
        updated
            .ref_fixes
            .contains(&("Sheet1!$C$1:$C$2".into(), "Sheet1!$C$2:$C$3".into())),
        "extra_refs change must synthesize ref_fix: {:?}",
        updated.ref_fixes
    );
    assert!(
        updated
            .ref_fixes
            .contains(&("Sheet1!$B$1:$B$2".into(), "Sheet1!$B$2:$B$3".into())),
        "series val_ref change must synthesize ref_fix: {:?}",
        updated.ref_fixes
    );

    // Apply Undo and verify reverse ref_fixes are appended cleanly.
    diff.apply_committed(&mut wb, 0, false);
    let undone = &wb.sheet(0).charts[0];
    assert_eq!(undone.title_ref, "Sheet1!$A$1");
    assert!(
        undone
            .ref_fixes
            .contains(&("Sheet1!$A$2".into(), "Sheet1!$A$1".into())),
        "undo must synthesize reverse ref_fix: {:?}",
        undone.ref_fixes
    );

    // Real XLSX roundtrip with genuine ChartEx XML parts (both known Waterfall & Unknown RegionMap).
    let dir = tempfile::tempdir().unwrap();
    let seed = dir.path().join("h3_chartex_seed.xlsx");
    write_real_chartex_roundtrip_xlsx(&seed);

    let mut real_wb = sheetcore::xlsx::load(&seed).unwrap();
    assert_eq!(real_wb.sheets[0].charts.len(), 2);
    let before_charts = real_wb.sheets[0].charts.to_vec();
    assert!(before_charts[0].is_chartex && before_charts[0].kind == ChartKind::Waterfall);
    assert!(before_charts[1].is_chartex && before_charts[1].kind == ChartKind::Unknown);

    let mut after_charts = before_charts.clone();
    after_charts[0].title_ref = "Sheet1!$A$2".into();
    after_charts[0].x_axis.title_ref = "Sheet1!$D$2".into();
    after_charts[0].y_axis.title_ref = "Sheet1!$E$2".into();
    after_charts[0].series[0].cat_ref = "Sheet1!$F$2:$F$3".into();
    after_charts[0].series[0].val_ref = "Sheet1!$B$2:$B$3".into();
    after_charts[0].extra_refs = vec!["Sheet1!$C$2:$C$3".into()];
    after_charts[1].extra_refs = vec![
        "Sheet1!$F$2:$F$3".into(),
        "Sheet1!$C$2:$C$3".into(),
        "Sheet1!$A$2".into(),
    ];

    let real_diff = CanvasChartDiff::from_slices(&before_charts, &after_charts, &[], &[])
        .expect("real chartEx diff");
    assert!(real_diff.wire_valid());

    // Forward -> Save -> Verify real <cx:f> XML + Reopen!
    real_diff.apply_committed(&mut real_wb, 0, true);
    let fwd_path = dir.path().join("h3_chartex_fwd.xlsx");
    sheetcore::xlsx::save_atomic(&fwd_path, &real_wb).unwrap();
    assert_eq!(
        chartex_formula_texts(&read_zip_utf8(&fwd_path, "xl/charts/chartEx1.xml")),
        vec![
            "Sheet1!$F$2:$F$3",
            "Sheet1!$B$2:$B$3",
            "Sheet1!$C$2:$C$3",
            "Sheet1!$A$2",
            "Sheet1!$D$2",
            "Sheet1!$E$2",
        ]
    );
    assert_eq!(
        chartex_formula_texts(&read_zip_utf8(&fwd_path, "xl/charts/chartEx2.xml")),
        vec!["Sheet1!$F$2:$F$3", "Sheet1!$C$2:$C$3", "Sheet1!$A$2"]
    );
    let mut reopened_fwd = sheetcore::xlsx::load(&fwd_path).unwrap();
    assert_eq!(reopened_fwd.sheets[0].charts[0].title_ref, "Sheet1!$A$2");
    assert_eq!(reopened_fwd.sheets[0].charts[0].x_axis.title_ref, "Sheet1!$D$2");
    assert_eq!(reopened_fwd.sheets[0].charts[0].y_axis.title_ref, "Sheet1!$E$2");
    assert_eq!(reopened_fwd.sheets[0].charts[0].series[0].cat_ref, "Sheet1!$F$2:$F$3");
    assert_eq!(reopened_fwd.sheets[0].charts[0].series[0].val_ref, "Sheet1!$B$2:$B$3");
    assert_eq!(reopened_fwd.sheets[0].charts[0].extra_refs, vec!["Sheet1!$C$2:$C$3".to_string()]);
    assert_eq!(
        reopened_fwd.sheets[0].charts[1].extra_refs,
        vec![
            "Sheet1!$F$2:$F$3".to_string(),
            "Sheet1!$C$2:$C$3".to_string(),
            "Sheet1!$A$2".to_string(),
        ]
    );

    // Undo ON reopened_fwd -> Save -> Verify real <cx:f> XML reverts + Reopen!
    real_diff.apply_committed(&mut reopened_fwd, 0, false);
    let undo_path = dir.path().join("h3_chartex_undo.xlsx");
    sheetcore::xlsx::save_atomic(&undo_path, &reopened_fwd).unwrap();
    assert_eq!(
        chartex_formula_texts(&read_zip_utf8(&undo_path, "xl/charts/chartEx1.xml")),
        vec![
            "Sheet1!$F$1:$F$2",
            "Sheet1!$B$1:$B$2",
            "Sheet1!$C$1:$C$2",
            "Sheet1!$A$1",
            "Sheet1!$D$1",
            "Sheet1!$E$1",
        ]
    );
    assert_eq!(
        chartex_formula_texts(&read_zip_utf8(&undo_path, "xl/charts/chartEx2.xml")),
        vec!["Sheet1!$F$1:$F$2", "Sheet1!$C$1:$C$2", "Sheet1!$A$1"]
    );
    let mut reopened_undo = sheetcore::xlsx::load(&undo_path).unwrap();
    assert_eq!(reopened_undo.sheets[0].charts[0].title_ref, "Sheet1!$A$1");
    assert_eq!(reopened_undo.sheets[0].charts[0].x_axis.title_ref, "Sheet1!$D$1");
    assert_eq!(reopened_undo.sheets[0].charts[0].y_axis.title_ref, "Sheet1!$E$1");
    assert_eq!(reopened_undo.sheets[0].charts[0].series[0].cat_ref, "Sheet1!$F$1:$F$2");
    assert_eq!(reopened_undo.sheets[0].charts[0].series[0].val_ref, "Sheet1!$B$1:$B$2");
    assert_eq!(reopened_undo.sheets[0].charts[0].extra_refs, vec!["Sheet1!$C$1:$C$2".to_string()]);
    assert_eq!(
        reopened_undo.sheets[0].charts[1].extra_refs,
        vec![
            "Sheet1!$F$1:$F$2".to_string(),
            "Sheet1!$C$1:$C$2".to_string(),
            "Sheet1!$A$1".to_string(),
        ]
    );

    // Redo ON reopened_undo -> Save -> Verify real <cx:f> XML re-applies + Reopen!
    real_diff.apply_committed(&mut reopened_undo, 0, true);
    let redo_path = dir.path().join("h3_chartex_redo.xlsx");
    sheetcore::xlsx::save_atomic(&redo_path, &reopened_undo).unwrap();
    assert_eq!(
        chartex_formula_texts(&read_zip_utf8(&redo_path, "xl/charts/chartEx1.xml")),
        vec![
            "Sheet1!$F$2:$F$3",
            "Sheet1!$B$2:$B$3",
            "Sheet1!$C$2:$C$3",
            "Sheet1!$A$2",
            "Sheet1!$D$2",
            "Sheet1!$E$2",
        ]
    );
    assert_eq!(
        chartex_formula_texts(&read_zip_utf8(&redo_path, "xl/charts/chartEx2.xml")),
        vec!["Sheet1!$F$2:$F$3", "Sheet1!$C$2:$C$3", "Sheet1!$A$2"]
    );
    let reopened_redo = sheetcore::xlsx::load(&redo_path).unwrap();
    assert_eq!(reopened_redo.sheets[0].charts[0].title_ref, "Sheet1!$A$2");
    assert_eq!(reopened_redo.sheets[0].charts[0].x_axis.title_ref, "Sheet1!$D$2");
    assert_eq!(reopened_redo.sheets[0].charts[0].y_axis.title_ref, "Sheet1!$E$2");
    assert_eq!(reopened_redo.sheets[0].charts[0].series[0].cat_ref, "Sheet1!$F$2:$F$3");
    assert_eq!(reopened_redo.sheets[0].charts[0].series[0].val_ref, "Sheet1!$B$2:$B$3");
    assert_eq!(reopened_redo.sheets[0].charts[0].extra_refs, vec!["Sheet1!$C$2:$C$3".to_string()]);
    assert_eq!(
        reopened_redo.sheets[0].charts[1].extra_refs,
        vec![
            "Sheet1!$F$2:$F$3".to_string(),
            "Sheet1!$C$2:$C$3".to_string(),
            "Sheet1!$A$2".to_string(),
        ]
    );
}

#[test]
fn h17_portable_picture_meta_serde_compat_and_over_8mb_delete_records_digests() {
    // 1. Backward compatibility: legacy JSON without `sha256`/`byte_len` deserializes cleanly.
    let small_pic = Picture {
        rect: (0, 0, 2, 2),
        part: "xl/media/image1.png".into(),
        data: Some(Arc::new(sample_png(0x55, 64))),
        ext: "png".into(),
        name: "Small".into(),
        ..Picture::default()
    };
    let meta = PortablePictureMeta::from_picture(&small_pic);
    assert!(meta.sha256.is_none());
    assert!(meta.byte_len.is_none());
    let json = serde_json::to_string(&meta).unwrap();
    assert!(
        !json.contains("sha256") && !json.contains("byte_len"),
        "None digest fields must be omitted for wire compatibility: {json}"
    );
    let parsed: PortablePictureMeta = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, meta);

    // 2. Deleting a >8 MiB floating picture records (sha256, byte_len) on PortablePictureMeta
    //    instead of silently dropping bytes and leaving Undo with data: None.
    let big_bytes = Arc::new(sample_png(0x7A, 9 * 1024 * 1024));
    let expected_digest = MediaDigest::of_arc(&big_bytes);
    let big_pic = Picture {
        rect: (1, 1, 5, 5),
        part: "xl/media/image_big.png".into(),
        data: Some(Arc::clone(&big_bytes)),
        ext: "png".into(),
        name: "Big9MB".into(),
        ..Picture::default()
    };
    let mut wb = Workbook::new_blank();
    wb.sheet_mut(0).pictures.push(big_pic.clone());

    let patch = CanvasObjectsPatch::prepare_pictures(&wb, 0, &[], Vec::new(), "delete big")
        .expect("patch builds cleanly");
    assert!(
        patch.picture_assets.is_empty(),
        ">8 MiB deleted picture must not be inlined in picture_assets"
    );
    let pic_diff = patch.canvas_sheets[0].pictures.as_ref().unwrap();
    assert_eq!(pic_diff.before[0].sha256, Some(expected_digest.sha256));
    assert_eq!(pic_diff.before[0].byte_len, Some(expected_digest.byte_len));
    assert!(pic_diff.wire_valid());
    // matches_live must ignore transport digest fields so live picture matches cleanly.
    assert!(pic_diff.before[0].matches_live(&big_pic));
    assert!(patch.wire_valid());
    assert_eq!(
        patch.deleted_unlined_picture_digests(),
        vec![(
            "xl/media/image_big.png".to_string(),
            expected_digest.sha256,
            expected_digest.byte_len
        )]
    );
}

#[test]
fn h17_canvas_objects_patch_batch_over_24mb_records_unlined_digests_on_canonical_forward() {
    // Four 7 MiB pictures (= 28 MiB > 24 MiB batch inline budget): each individually <= 8 MiB,
    // so first 3 (21 MiB) inline and 4th (7 MiB) spills to digest-backed Gen 9 hydration.
    let mut wb = Workbook::new_blank();
    let mut digests = Vec::new();
    for i in 0..4u8 {
        let bytes = Arc::new(sample_png(0x20 + i, 7 * 1024 * 1024));
        let d = MediaDigest::of_arc(&bytes);
        let part = format!("xl/media/batch_{i}.png");
        digests.push((part.clone(), d));
        wb.sheet_mut(0).pictures.push(Picture {
            rect: (u32::from(i), 0, u32::from(i) + 1, 1),
            part,
            data: Some(bytes),
            ext: "png".into(),
            name: format!("Batch{i}"),
            ..Picture::default()
        });
    }
    // Simulate a guest submitting a delete patch with cleared picture_assets & digests;
    // Host canonical_forward populates up to 24 MiB inline and marks overflow with digests.
    let mut patch = CanvasObjectsPatch::prepare_pictures(&wb, 0, &[], Vec::new(), "delete batch")
        .expect("prepare batch delete");
    patch.picture_assets.clear();
    if let Some(pd) = patch.canvas_sheets[0].pictures.as_mut() {
        for meta in &mut pd.before {
            meta.sha256 = None;
            meta.byte_len = None;
        }
    }
    let canonical = patch
        .canonical_forward(&wb)
        .expect("canonical_forward must succeed");
    assert_eq!(canonical.picture_assets.len(), 3, "3 * 7 MiB = 21 MiB fits inline");
    let unlined = canonical.deleted_unlined_picture_digests();
    assert_eq!(unlined.len(), 1, "4th 7 MiB picture must carry digest fallback");
    assert_eq!(unlined[0].0, digests[3].0);
    assert_eq!(unlined[0].1, digests[3].1.sha256);
    assert_eq!(unlined[0].2, digests[3].1.byte_len);
}

#[test]
fn h18_workbook_slim_default_protects_dynamic_dispimg_catalog_while_cleaning_static_orphans() {
    // 1. Dynamic lookup DISPIMG(A1,1): inactive catalog entries must NOT be flagged/deleted as orphans.
    let mut dyn_wb = Workbook::new_blank();
    dyn_wb
        .cell_images
        .insert("PROD_A".into(), make_cell_image(0xA1, "Prod A"));
    dyn_wb.cell_image_catalog.insert("PROD_A".into());
    dyn_wb
        .cell_images
        .insert("PROD_B".into(), make_cell_image(0xB2, "Prod B"));
    dyn_wb.cell_image_catalog.insert("PROD_B".into());
    dyn_wb
        .sheet_mut(0)
        .set(0, 0, val_cell(Value::text("PROD_A")));
    dyn_wb.sheet_mut(0).set(
        0,
        1,
        Cell {
            value: Value::Empty,
            formula: Some("=DISPIMG(A1,1)".into()),
        },
    );

    let report_dyn = analyze_workbook(&dyn_wb, None);
    assert!(
        report_dyn.orphan_cell_image_ids.is_empty(),
        "dynamic DISPIMG workbook must protect inactive catalog entries: {:?}",
        report_dyn.orphan_cell_image_ids
    );

    // Manual WorkbookSlimIntent attempting to delete PROD_B must also be rejected with WriteBlocked.
    let bad_intent = WorkbookSlimIntent {
        expected_coord_epoch: dyn_wb.coord_epoch(),
        sheet_patches: Vec::new(),
        next_names: None,
        cell_image_updates: Vec::new(),
        remove_orphan_cell_images: vec!["PROD_B".into()],
        save_compaction: Default::default(),
        skipped_protected_sheets: Vec::new(),
    };
    assert_eq!(
        preflight_slim(&dyn_wb, &bad_intent),
        Err(TxError::WriteBlocked)
    );

    // 2. Static-only DISPIMG("PROD_A",1): unreferenced PROD_B is still flagged as orphan.
    let mut static_wb = Workbook::new_blank();
    static_wb
        .cell_images
        .insert("PROD_A".into(), make_cell_image(0xA1, "Prod A"));
    static_wb.cell_image_catalog.insert("PROD_A".into());
    static_wb
        .cell_images
        .insert("PROD_B".into(), make_cell_image(0xB2, "Prod B"));
    static_wb.cell_image_catalog.insert("PROD_B".into());
    static_wb.sheet_mut(0).set(
        0,
        1,
        Cell {
            value: Value::Empty,
            formula: Some(r#"=DISPIMG("PROD_A",1)"#.into()),
        },
    );
    let report_static = analyze_workbook(&static_wb, None);
    assert_eq!(
        report_static.orphan_cell_image_ids,
        vec!["PROD_B".to_string()]
    );
}

#[test]
fn m11_save_receipt_adopt_document_clears_saved_retired_cell_images_and_preserves_concurrent_retirements()
{
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m11_retired.xlsx");

    let mut wb = Workbook::new_blank();
    wb.cell_images
        .insert("ID_KEEP".into(), make_cell_image(0x5A, "keep"));
    wb.cell_image_catalog.insert("ID_KEEP".into());
    wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::Empty,
            formula: Some(r#"=DISPIMG("ID_KEEP",1)"#.into()),
        },
    );
    wb.retired_cell_images.insert("ID_OLD_1".into());
    wb.retired_cell_images.insert("ID_OLD_2".into());
    wb.cell_images_dirty = true;

    let receipt = sheetcore::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();

    // Simulate a concurrent edit retiring ID_CONCURRENT while the async save was in flight.
    wb.retired_cell_images.insert("ID_CONCURRENT".into());
    wb.dirty = false;

    receipt.adopt_document(&mut wb, &path, true);
    assert!(
        !wb.retired_cell_images.contains("ID_OLD_1")
            && !wb.retired_cell_images.contains("ID_OLD_2"),
        "saved retired IDs must be cleared on adopt_document: {:?}",
        wb.retired_cell_images
    );
    assert!(
        wb.retired_cell_images.contains("ID_CONCURRENT"),
        "concurrently retired ID must survive adoption"
    );
    assert!(
        wb.dirty,
        "wb.dirty must stay true when unsaved concurrent retired IDs remain"
    );

    // Second save clears the remaining retired ID cleanly.
    let receipt2 = sheetcore::xlsx::save_atomic_with_receipt(&path, &wb).unwrap();
    wb.dirty = false;
    receipt2.adopt_document(&mut wb, &path, true);
    assert!(wb.retired_cell_images.is_empty());
    assert!(!wb.dirty);
}
