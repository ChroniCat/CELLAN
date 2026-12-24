use sheetcore::cf::{self, CfBlock, CfKind, CfOp, CfRule, Dxf};
use sheetcore::chart_write;
use sheetcore::charts::{Chart, ChartKind, Series, parse_chart, refresh_chart_from_sheets, resolve_series_in};
use sheetcore::model::{Cell, DateSystem, Sheet, Value, Workbook};
use sheetcore::patch;
use sheetcore::pivot_engine::{compute_table_with_styles, write_table_styled};
use sheetcore::style::CellStyle;
use sheetcore::xlsx;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_xlsx(tag: &str) -> PathBuf {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "cellan-pivot-chart-fidelity-{}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("{tag}.xlsx"))
}

fn pivot_fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pivot-review")
        .join(name)
}

fn read_zip_entry(path: &Path, entry: &str) -> String {
    let f = std::fs::File::open(path).expect("open saved xlsx");
    let mut zip = zip::ZipArchive::new(f).expect("read zip");
    let mut file = zip.by_name(entry).unwrap_or_else(|e| panic!("missing {entry}: {e}"));
    let mut out = String::new();
    file.read_to_string(&mut out).expect("read utf8 xml");
    out
}

#[test]
fn imported_pivot_first_refresh_preserves_manual_format_and_persists_across_save_reload() {
    let src = pivot_fixture("native-pivot-controls.xlsx");
    let mut wb = xlsx::load(&src).expect("load native-pivot-controls.xlsx");
    assert_eq!(wb.pivots.len(), 1);

    // 1) Imported pivot must immediately record written styles AND preserve native <chartFormats>
    assert!(
        !wb.pivots[0].last_meta.written_style_ids.is_empty(),
        "imported pivot must initialize written_style_ids so 1st refresh can detect user style overrides"
    );
    assert!(
        wb.pivots[0]
            .preserved_chart_formats_xml
            .as_deref()
            .is_some_and(|s| s.starts_with("<chartFormats")),
        "imported pivot must preserve <chartFormats> XML"
    );

    // 2) User applies bright yellow + bold manual formatting on cell C7 (East / 2024) BEFORE 1st refresh
    let yellow_fill = [255, 242, 0];
    let yellow_style_id = wb.styles.intern(CellStyle {
        fill: Some(yellow_fill),
        bold: true,
        ..CellStyle::default_dark()
    });
    let target_sheet = wb.pivots[0].target_sheet;
    wb.sheet_mut(target_sheet).set_style(6, 2, yellow_style_id);

    // 3) First refresh snapshots user style override and reapplies it
    let styles_snap = wb.styles.clone();
    {
        let (target_ref, pivot_mut) = (&wb.sheets[target_sheet], &mut wb.pivots[0]);
        pivot_mut.snapshot_user_style_overrides(target_ref, &styles_snap);
    }
    assert!(
        !wb.pivots[0].options.cell_style_overrides.is_empty(),
        "snapshot_user_style_overrides must capture C7 manual formatting on 1st refresh"
    );

    let source_sheet = wb
        .sheets
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(&wb.pivots[0].source_sheet))
        .expect("source sheet")
        .clone();
    let computed = compute_table_with_styles(&source_sheet, &wb.styles, &wb.pivots[0]);
    let mut model = wb.pivots[0].clone();
    let mut dst = wb.sheets[target_sheet].clone();
    let mut styles = wb.styles.clone();
    let new_rect = write_table_styled(&mut dst, &mut styles, model.anchor, &computed, &model);
    model.rect = new_rect;
    model.last_meta = computed.meta;
    model.last_meta.record_written_styles(&dst);
    model.modified = true;
    wb.sheets[target_sheet] = dst;
    wb.styles = styles;
    wb.pivots[0] = model;

    let after_refresh_style = wb.styles.get(wb.sheet(target_sheet).style_of(6, 2));
    assert_eq!(
        after_refresh_style.fill,
        Some(yellow_fill),
        "manual yellow fill on C7 must survive 1st pivot refresh"
    );
    assert!(after_refresh_style.bold);

    // 4) Save modified pivot -> pivotTable1.xml must retain <chartFormats>, chartFormat="1", and <cellan:styleOverrides>
    let out = temp_xlsx("pivot-format-persist");
    xlsx::save(&out, &wb).expect("save modified pivot workbook");
    let pt_xml = read_zip_entry(&out, "xl/pivotTables/pivotTable1.xml");
    assert!(pt_xml.contains("chartFormat=\"1\""), "missing chartFormat attr:\n{pt_xml}");
    assert!(pt_xml.contains("<chartFormats"), "missing preserved <chartFormats>:\n{pt_xml}");
    assert!(pt_xml.contains("styleOverrides"), "missing persisted styleOverrides:\n{pt_xml}");
    // Verify saved pivot XML is well-formed
    roxmltree::Document::parse(&pt_xml).expect("saved pivotTable1.xml must be well-formed XML");

    // 5) Reload and refresh again -> yellow fill MUST still survive!
    let reloaded = xlsx::load(&out).expect("reload saved workbook");
    assert_eq!(reloaded.pivots.len(), 1);
    assert!(
        !reloaded.pivots[0].options.cell_style_overrides.is_empty(),
        "reloaded pivot must restore cell_style_overrides"
    );
    assert!(
        reloaded.pivots[0]
            .preserved_chart_formats_xml
            .as_deref()
            .is_some_and(|s| s.starts_with("<chartFormats")),
        "reloaded pivot must keep preserved <chartFormats>"
    );

    let src2 = reloaded
        .sheets
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(&reloaded.pivots[0].source_sheet))
        .expect("reloaded source")
        .clone();
    let comp2 = compute_table_with_styles(&src2, &reloaded.styles, &reloaded.pivots[0]);
    let t2 = reloaded.pivots[0].target_sheet;
    let m2 = reloaded.pivots[0].clone();
    let mut dst2 = reloaded.sheets[t2].clone();
    let mut st2 = reloaded.styles.clone();
    write_table_styled(&mut dst2, &mut st2, m2.anchor, &comp2, &m2);
    let after_reload_refresh = st2.get(dst2.style_of(6, 2));
    assert_eq!(
        after_reload_refresh.fill,
        Some(yellow_fill),
        "manual yellow fill on C7 must survive save -> reload -> refresh"
    );
    assert!(after_reload_refresh.bold);
    let _ = std::fs::remove_file(&out);
}

#[test]
fn pivot_formats_cf_and_worksheet_pivot_cf_attr_roundtrip() {
    // 1) Unit roundtrip of worksheet <conditionalFormatting pivot="1">
    let xml = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
        <conditionalFormatting sqref="C7:E8" pivot="1">
            <cfRule type="cellIs" dxfId="0" priority="1" operator="greaterThan"><formula>25</formula></cfRule>
        </conditionalFormatting>
        <conditionalFormatting sqref="A1:A5">
            <cfRule type="cellIs" dxfId="0" priority="2" operator="lessThan"><formula>10</formula></cfRule>
        </conditionalFormatting>
    </worksheet>"#;
    let blocks = cf::parse_cf_blocks(xml);
    assert_eq!(blocks.len(), 2);
    assert!(blocks[0].pivot, "pivot=\"1\" must be parsed into CfBlock::pivot");
    assert!(!blocks[1].pivot, "regular CF block must have pivot=false");

    let emitted = patch::cf_blocks_xml(&blocks);
    assert!(
        emitted.contains(r#"<conditionalFormatting sqref="C7:E8" pivot="1">"#),
        "pivot=\"1\" must be re-emitted:\n{emitted}"
    );
    assert!(
        emitted.contains(r#"<conditionalFormatting sqref="A1:A5">"#),
        "non-pivot CF block must not emit pivot attr:\n{emitted}"
    );

    // 2) Full workbook roundtrip with <formats>, <conditionalFormats>, and worksheet pivot="1" CF
    let src = pivot_fixture("native-pivot-controls.xlsx");
    let mut wb = xlsx::load(&src).expect("load fixture");
    let target = wb.pivots[0].target_sheet;
    wb.pivots[0].preserved_formats_xml = Some(
        r#"<formats count="1"><format dxfId="0"><pivotArea type="data" outline="0"><references count="1"><reference field="4294967294" count="1"><x v="0"/></reference></references></pivotArea></format></formats>"#.into(),
    );
    wb.pivots[0].preserved_cf_xml = Some(
        r#"<conditionalFormats count="1"><conditionalFormat priority="1"><pivotAreas count="1"><pivotArea type="data" outline="0"/></pivotAreas></conditionalFormat></conditionalFormats>"#.into(),
    );
    wb.pivots[0].modified = true;

    let sh = wb.sheet_mut(target);
    sh.cf.dxfs.push(Dxf {
        bold: true,
        fill: Some([198, 239, 206]),
        ..Dxf::default()
    });
    sh.cf.blocks.push(CfBlock {
        ranges: vec![(6, 2, 7, 4)],
        rules: vec![CfRule {
            kind: CfKind::CellIs {
                op: CfOp::Greater,
                a: "25".into(),
                b: String::new(),
                dxf: 0,
            },
            stop: false,
            priority: 1,
        }],
        pivot: true,
    });
    sh.cf_dirty = true;

    let out = temp_xlsx("pivot-cf-roundtrip");
    xlsx::save(&out, &wb).expect("save workbook with pivot formats & CF");
    let pt_xml = read_zip_entry(&out, "xl/pivotTables/pivotTable1.xml");
    assert!(pt_xml.contains("<formats count=\"1\">"));
    assert!(pt_xml.contains("<conditionalFormats count=\"1\">"));
    let idx_data = pt_xml.find("</dataFields>").expect("dataFields");
    let idx_fmt = pt_xml.find("<formats ").expect("formats");
    let idx_cf = pt_xml.find("<conditionalFormats ").expect("conditionalFormats");
    let idx_chart_fmt = pt_xml.find("<chartFormats ").expect("chartFormats");
    let idx_style = pt_xml.find("<pivotTableStyleInfo").expect("pivotTableStyleInfo");
    assert!(
        idx_data < idx_fmt && idx_fmt < idx_cf && idx_cf < idx_chart_fmt && idx_chart_fmt < idx_style,
        "ECMA-376 child order violated in pivotTable1.xml:\n{pt_xml}"
    );
    roxmltree::Document::parse(&pt_xml).expect("valid pivot XML");

    let reloaded = xlsx::load(&out).expect("reload workbook");
    assert!(reloaded.pivots[0].preserved_formats_xml.is_some());
    assert!(reloaded.pivots[0].preserved_cf_xml.is_some());
    assert!(
        reloaded.sheet(target).cf.blocks.iter().any(|b| b.pivot),
        "reloaded worksheet must retain pivot=\"1\" on pivot CF block"
    );
    let _ = std::fs::remove_file(&out);
}

#[test]
fn pivot_chart_series_names_and_cached_data_not_clobbered_on_open() {
    let src = pivot_fixture("native-pivot-controls.xlsx");
    let wb = xlsx::load(&src).expect("load native-pivot-controls.xlsx");
    let report_idx = wb
        .sheets
        .iter()
        .position(|s| s.name == "Report")
        .expect("Report sheet");
    let mut chart = wb.sheets[report_idx].charts[0].clone();
    assert!(!chart.pivot_source.is_empty());

    // 1) refresh_chart_from_sheets must NOT clobber cached PivotChart data or inject "总计" / "列标签"
    refresh_chart_from_sheets(
        &mut chart,
        &wb.sheets,
        report_idx,
        Some(&wb.styles),
        wb.date_system,
    );
    let names: Vec<&str> = chart.series.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["2024", "2025", "2026"]);
    assert_eq!(chart.series[0].cats, vec!["East", "West"]);
    assert_eq!(chart.series[0].vals, vec![20.0, 30.0]);
    assert!(chart.series[2].vals[0].is_nan());
    assert_eq!(chart.series[2].vals[1], 50.0);

    // 2) Even if a PivotChart lacks cached names, multi-cell name_ref (Report!$C$5:$C$6 etc.)
    //    must resolve to the actual series header ("2024", "2025", "2026"), NOT "列标签" / "" / ""
    for s in &mut chart.series {
        s.name.clear();
    }
    resolve_series_in(
        &mut chart,
        &wb.sheets[report_idx],
        Some(&wb.styles),
        wb.date_system,
    );
    let resolved: Vec<&str> = chart.series.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(resolved, vec!["2024", "2025", "2026"]);

    // 3) Regular non-pivot chart with multi-cell name_ref joins non-empty header lines with a space
    let mut sh = Sheet::new("S1");
    sh.set(0, 1, Cell { value: Value::Text("Q1".into()), formula: None });
    sh.set(1, 1, Cell { value: Value::Text("Actual".into()), formula: None });
    sh.set(2, 0, Cell { value: Value::Text("A".into()), formula: None });
    sh.set(2, 1, Cell { value: Value::Number(42.0), formula: None });
    let mut regular = Chart {
        kind: ChartKind::Column,
        series: vec![Series {
            name_ref: "S1!$B$1:$B$2".into(),
            cat_ref: "S1!$A$3:$A$3".into(),
            val_ref: "S1!$B$3:$B$3".into(),
            ..Series::default()
        }],
        ..Chart::default()
    };
    refresh_chart_from_sheets(&mut regular, &[sh], 0, None, DateSystem::D1900);
    assert_eq!(regular.series[0].name, "Q1 Actual");
}

#[test]
fn multi_ring_doughnut_and_pie_legend_roundtrip() {
    let mut doughnut = Chart {
        kind: ChartKind::Doughnut,
        title: "多年份占比".into(),
        legend: true,
        legend_pos: "b".into(),
        series: vec![
            Series {
                name: "2024".into(),
                cats: vec!["华东".into(), "华北".into()],
                vals: vec![60.0, 40.0],
                ..Series::default()
            },
            Series {
                name: "2025".into(),
                cats: vec!["华东".into(), "华北".into()],
                vals: vec![70.0, 30.0],
                ..Series::default()
            },
            Series {
                name: "2026".into(),
                cats: vec!["华东".into(), "华北".into()],
                vals: vec![55.0, 45.0],
                ..Series::default()
            },
        ],
        ..Chart::default()
    };
    doughnut.style.hole_size = 45;
    let dxml = chart_write::chart_xml_for_test(&doughnut);
    roxmltree::Document::parse(&dxml).expect("valid doughnut xml");
    let parsed_d = parse_chart(&dxml).expect("parse doughnut");
    assert_eq!(parsed_d.kind, ChartKind::Doughnut);
    assert_eq!(parsed_d.series.len(), 3, "multi-ring doughnut must preserve all series");
    assert_eq!(parsed_d.series[0].name, "2024");
    assert_eq!(parsed_d.series[1].name, "2025");
    assert_eq!(parsed_d.series[2].name, "2026");
    assert_eq!(parsed_d.series[2].vals, vec![55.0, 45.0]);
    assert_eq!(parsed_d.style.hole_size, 45);

    let pie = Chart {
        kind: ChartKind::Pie,
        title: "份额".into(),
        legend: true,
        legend_pos: "b".into(),
        series: vec![Series {
            name: "2024".into(),
            cats: vec!["A".into(), "B".into()],
            vals: vec![30.0, 70.0],
            ..Series::default()
        }],
        ..Chart::default()
    };
    let pxml = chart_write::chart_xml_for_test(&pie);
    roxmltree::Document::parse(&pxml).expect("valid pie xml");
    assert!(pxml.contains("<c:legend><c:legendPos val=\"b\"/>"), "Pie must emit <c:legend> when ch.legend=true:\n{pxml}");
    let parsed_p = parse_chart(&pxml).expect("parse pie");
    assert!(parsed_p.legend);
    assert_eq!(parsed_p.legend_pos, "b");
}

#[test]
fn date_axis_dpt_dlbl_and_datalabels_range_roundtrip() {
    let raw_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<c:chartSpace xmlns:c="http://schemas.openxmlformats.org/drawingml/2006/chart"
              xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
              xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"
              xmlns:c15="http://schemas.microsoft.com/office/drawing/2012/chart">
  <c:chart>
    <c:title><c:tx><c:rich><a:bodyPr/><a:p><a:r><a:t>原始日期图</a:t></a:r></a:p></c:rich></c:tx></c:title>
    <c:plotArea>
      <c:layout/>
      <c:barChart>
        <c:barDir val="col"/>
        <c:grouping val="clustered"/>
        <c:varyColors val="0"/>
        <c:ser>
          <c:idx val="0"/>
          <c:order val="0"/>
          <c:tx><c:v>销售额</c:v></c:tx>
          <c:spPr><a:solidFill><a:srgbClr val="1F4E79"/></a:solidFill></c:spPr>
          <c:dPt><c:idx val="1"/><c:spPr><a:solidFill><a:srgbClr val="FF0000"/></a:solidFill></c:spPr></c:dPt>
          <c:dLbls>
            <c:dLbl><c:idx val="0"/><c:dLblPos val="ctr"/><c:showVal val="1"/></c:dLbl>
            <c:showVal val="0"/>
            <c:showCatName val="0"/>
            <c:showSerName val="0"/>
            <c:showPercent val="0"/>
            <c:showLegendKey val="0"/>
            <c:extLst>
              <c:ext uri="{CE6537A1-D6FC-4f65-9D91-7224C49458BB}">
                <c15:showDataLabelsRange val="1"/>
              </c:ext>
            </c:extLst>
          </c:dLbls>
          <c:cat><c:numLit><c:ptCount val="3"/><c:pt idx="0"><c:v>45292</c:v></c:pt><c:pt idx="1"><c:v>45323</c:v></c:pt><c:pt idx="2"><c:v>45352</c:v></c:pt></c:numLit></c:cat>
          <c:val><c:numLit><c:ptCount val="3"/><c:pt idx="0"><c:v>10</c:v></c:pt><c:pt idx="1"><c:v>25</c:v></c:pt><c:pt idx="2"><c:v>18</c:v></c:pt></c:numLit></c:val>
          <c:extLst>
            <c:ext uri="{02D57815-91ED-43cb-92C2-25804820EDAC}">
              <c15:datalabelsRange>
                <c15:f>Sheet1!$D$2:$D$4</c15:f>
                <c15:dlblRangeCache><c:ptCount val="3"/><c:pt idx="0"><c:v>促销</c:v></c:pt></c15:dlblRangeCache>
              </c15:datalabelsRange>
            </c:ext>
          </c:extLst>
        </c:ser>
        <c:axId val="1"/>
        <c:axId val="2"/>
      </c:barChart>
      <c:dateAx>
        <c:axId val="1"/>
        <c:scaling><c:orientation val="minMax"/></c:scaling>
        <c:delete val="0"/>
        <c:axPos val="b"/>
        <c:numFmt formatCode="yyyy-mm" sourceLinked="0"/>
        <c:crossAx val="2"/>
        <c:baseTimeUnit val="months"/>
        <c:majorUnit val="2"/>
        <c:majorTimeUnit val="months"/>
        <c:minorTimeUnit val="days"/>
      </c:dateAx>
      <c:valAx>
        <c:axId val="2"/>
        <c:scaling><c:orientation val="minMax"/></c:scaling>
        <c:delete val="0"/>
        <c:axPos val="l"/>
        <c:majorGridlines/>
        <c:crossAx val="1"/>
      </c:valAx>
    </c:plotArea>
  </c:chart>
</c:chartSpace>"#;

    let mut ch = parse_chart(raw_xml).expect("parse dateAx + dPt + datalabelsRange chart");
    assert!(ch.x_axis.is_date_axis, "must detect <c:dateAx>");
    assert_eq!(ch.x_axis.base_time_unit, "months");
    assert_eq!(ch.x_axis.major_unit, Some(2.0));
    assert_eq!(ch.x_axis.major_time_unit, "months");
    assert_eq!(ch.x_axis.minor_time_unit, "days");
    assert_eq!(
        ch.series[0].color,
        Some([0x1F, 0x4E, 0x79]),
        "direct <c:spPr> series color must not be overwritten by <c:dPt> color"
    );
    assert_eq!(ch.series[0].point_colors, vec![(1, [0xFF, 0x00, 0x00])]);
    assert_eq!(ch.series[0].raw_dpts.len(), 1);
    assert_eq!(ch.series[0].raw_dlbls.len(), 1);
    assert!(ch.series[0].raw_dlbls_ext.contains("showDataLabelsRange"));
    assert!(ch.series[0].raw_ser_ext.contains("datalabelsRange"));
    assert!(
        !ch.show_labels,
        "per-point <c:dLbl><c:showVal val=\"1\"/> must not pollute chart-level show_labels"
    );

    // Edit title and roundtrip through chart XML + real xlsx replace_chart
    ch.title = "编辑后日期图".into();
    let rewritten = chart_write::chart_xml_for_test(&ch);
    roxmltree::Document::parse(&rewritten)
        .unwrap_or_else(|e| panic!("rewritten XML must be valid (with xmlns:c15): {e}\n{rewritten}"));
    assert!(rewritten.contains("<c:dateAx>"), "must keep <c:dateAx>:\n{rewritten}");
    assert!(!rewritten.contains("<c:catAx>"), "must NOT downgrade to <c:catAx>:\n{rewritten}");
    assert!(rewritten.contains("<c:baseTimeUnit val=\"months\"/>"));
    assert!(rewritten.contains("<c:majorUnit val=\"2\"/>"));
    assert!(rewritten.contains("<c:majorTimeUnit val=\"months\"/>"));
    assert!(rewritten.contains("<c:minorTimeUnit val=\"days\"/>"));
    assert!(rewritten.contains("<c:dPt>"));
    assert!(rewritten.contains("FF0000"));
    assert!(rewritten.contains("<c:dLbl>"));
    assert!(rewritten.contains("c15:showDataLabelsRange"));
    assert!(rewritten.contains("c15:datalabelsRange"));

    // Real xlsx insert -> replace_chart -> reload roundtrip
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Sheet1".into();
    let out = temp_xlsx("chart-fidelity-replace");
    xlsx::save(&out, &wb).expect("save base xlsx");
    chart_write::insert_chart(&out, "Sheet1", &ch).expect("insert chart");
    let inserted = xlsx::load(&out).expect("load inserted chart");
    let part = inserted.sheets[0].charts[0].part.clone();
    assert!(!part.is_empty());
    ch.title = "再次编辑标题".into();
    ch.part = part;
    chart_write::replace_chart(&out, &ch.part, &ch).expect("replace chart");

    let reloaded = xlsx::load(&out).expect("reload xlsx");
    assert_eq!(reloaded.sheets[0].charts.len(), 1);
    let back = &reloaded.sheets[0].charts[0];
    assert_eq!(back.title, "再次编辑标题");
    assert!(back.x_axis.is_date_axis);
    assert_eq!(back.x_axis.base_time_unit, "months");
    assert_eq!(back.x_axis.major_unit, Some(2.0));
    assert_eq!(back.x_axis.major_time_unit, "months");
    assert_eq!(back.x_axis.minor_time_unit, "days");
    assert_eq!(back.series[0].color, Some([0x1F, 0x4E, 0x79]));
    assert_eq!(back.series[0].point_colors, vec![(1, [0xFF, 0x00, 0x00])]);
    assert_eq!(back.series[0].raw_dpts.len(), 1);
    assert_eq!(back.series[0].raw_dlbls.len(), 1);
    assert!(back.series[0].raw_dlbls_ext.contains("showDataLabelsRange"));
    assert!(back.series[0].raw_ser_ext.contains("datalabelsRange"));
    let _ = std::fs::remove_file(&out);
}

#[test]
fn edited_pivot_chart_save_reload_preserves_sparse_nan_and_names() {
    // 1) Saving a dirty/edited PivotChart (content_dirty = true -> xlsx.rs calls refresh_series_from_refs)
    //    must preserve sparse NaN slots ([NaN, 50.0] on series "2026"), formatted categories, and series names.
    let src = pivot_fixture("native-pivot-controls.xlsx");
    let mut wb = xlsx::load(&src).expect("load native-pivot-controls.xlsx");
    let report_idx = wb
        .sheets
        .iter()
        .position(|s| s.name == "Report")
        .expect("Report sheet");
    {
        let sh = wb.sheet_mut(report_idx);
        let ch = &mut sh.charts[0];
        ch.title = "编辑后透视图".into();
        ch.content_dirty = true;
        sh.charts_dirty = true;
    }
    let out = temp_xlsx("pivot-chart-sparse-save");
    xlsx::save(&out, &wb).expect("save edited PivotChart");
    let reloaded = xlsx::load(&out).expect("reload edited PivotChart");
    let back = &reloaded.sheet(report_idx).charts[0];
    let names: Vec<&str> = back.series.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["2024", "2025", "2026"]);
    assert_eq!(back.series[0].cats, vec!["East", "West"]);
    assert_eq!(back.series[0].vals, vec![20.0, 30.0]);
    assert!(
        back.series[2].vals.len() == 2 && back.series[2].vals[0].is_nan() && back.series[2].vals[1] == 50.0,
        "saving edited PivotChart must preserve sparse [NaN, 50.0] on series 2026, got {:?}",
        back.series[2].vals
    );
    let _ = std::fs::remove_file(&out);

    // 2) Regular non-pivot sparse column in refresh_series_from_refs must also keep NaN slot instead of shifting left
    let mut reg_wb = Workbook::new_blank();
    reg_wb.sheets[0].name = "S1".into();
    reg_wb.sheets[0].set(0, 0, Cell { value: Value::Text("East".into()), formula: None });
    reg_wb.sheets[0].set(1, 0, Cell { value: Value::Text("West".into()), formula: None });
    // B1 is empty; B2 = 50.0
    reg_wb.sheets[0].set(1, 1, Cell { value: Value::Number(50.0), formula: None });
    let mut reg_chart = Chart {
        kind: ChartKind::Column,
        series: vec![Series {
            name: "Sparse".into(),
            cat_ref: "S1!$A$1:$A$2".into(),
            val_ref: "S1!$B$1:$B$2".into(),
            ..Series::default()
        }],
        ..Chart::default()
    };
    chart_write::refresh_series_from_refs(&reg_wb, "S1", &mut reg_chart)
        .expect("refresh regular sparse chart");
    assert_eq!(reg_chart.series[0].vals.len(), 2);
    assert!(reg_chart.series[0].vals[0].is_nan());
    assert_eq!(reg_chart.series[0].vals[1], 50.0);
}

#[test]
fn unprefixed_chart_a14_and_pivot_xr_uid_namespaces_roundtrip() {
    // 1) Unprefixed <chartSpace xmlns="..."> (openpyxl/WPS style) with a14: inside <dPt>
    let unprefixed_chart_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<chartSpace xmlns="http://schemas.openxmlformats.org/drawingml/2006/chart"
            xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
            xmlns:a14="http://schemas.microsoft.com/office/drawing/2010/main">
  <chart>
    <plotArea>
      <layout/>
      <pieChart>
        <varyColors val="1"/>
        <ser>
          <idx val="0"/>
          <order val="0"/>
          <tx><v>份额</v></tx>
          <dPt>
            <idx val="0"/>
            <spPr>
              <a:solidFill><a:srgbClr val="112233"/></a:solidFill>
              <a:extLst><a:ext uri="{91240B29-F687-4F45-9708-019B960494DF}"><a14:m/></a:ext></a:extLst>
            </spPr>
          </dPt>
          <cat><strLit><ptCount val="2"/><pt idx="0"><v>A</v></pt><pt idx="1"><v>B</v></pt></strLit></cat>
          <val><numLit><ptCount val="2"/><pt idx="0"><v>30</v></pt><pt idx="1"><v>70</v></pt></numLit></val>
        </ser>
      </pieChart>
    </plotArea>
  </chart>
</chartSpace>"#;

    let mut ch = parse_chart(unprefixed_chart_xml).expect("parse unprefixed chartSpace");
    assert_eq!(ch.series[0].point_colors, vec![(0, [0x11, 0x22, 0x33])]);
    assert_eq!(ch.series[0].raw_dpts.len(), 1);
    ch.title = "无前缀重存".into();
    let rewritten = chart_write::chart_xml_for_test(&ch);
    let doc = roxmltree::Document::parse(&rewritten)
        .unwrap_or_else(|e| panic!("rewritten unprefixed+a14 chart XML must be valid: {e}\n{rewritten}"));
    let dpt = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "dPt")
        .expect("dPt preserved");
    assert_eq!(
        dpt.tag_name().namespace(),
        Some("http://schemas.openxmlformats.org/drawingml/2006/chart"),
        "unprefixed <dPt> must stay in DrawingML Chart namespace, not empty namespace"
    );
    assert!(rewritten.contains("xmlns:a14="), "a14 namespace must be declared:\n{rewritten}");
    let reparsed = parse_chart(&rewritten).expect("reparse rewritten chart");
    assert_eq!(reparsed.series[0].point_colors, vec![(0, [0x11, 0x22, 0x33])]);
    assert_eq!(reparsed.series[0].raw_dpts.len(), 1);

    // 2) PivotTable preserved <conditionalFormats> with xr:uid + x14: must emit valid XML with xmlns:mc/xr/x14
    let src = pivot_fixture("native-pivot-controls.xlsx");
    let mut wb = xlsx::load(&src).expect("load fixture");
    let target = wb.pivots[0].target_sheet;
    {
        let sh = wb.sheet_mut(target);
        sh.cf.dxfs.push(Dxf {
            bold: true,
            ..Dxf::default()
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(6, 2, 7, 4)],
            rules: vec![CfRule {
                kind: CfKind::CellIs {
                    op: CfOp::Greater,
                    a: "25".into(),
                    b: String::new(),
                    dxf: 0,
                },
                stop: false,
                priority: 1,
            }],
            pivot: true,
        });
        sh.cf_dirty = true;
    }
    wb.pivots[0].preserved_cf_xml = Some(
        r#"<conditionalFormats count="1"><conditionalFormat priority="1" xr:uid="{11111111-2222-3333-4444-555555555555}"><pivotAreas count="1"><pivotArea type="data" outline="0"/></pivotAreas></conditionalFormat></conditionalFormats>"#.into(),
    );
    wb.pivots[0].modified = true;

    let out = temp_xlsx("pivot-xr-uid-roundtrip");
    xlsx::save(&out, &wb).expect("save pivot with xr:uid conditionalFormats");
    let pt_xml = read_zip_entry(&out, "xl/pivotTables/pivotTable1.xml");
    assert!(pt_xml.contains("xmlns:xr="), "missing xmlns:xr:\n{pt_xml}");
    assert!(pt_xml.contains("mc:Ignorable=\"xr\""), "missing mc:Ignorable=\"xr\":\n{pt_xml}");
    let pt_doc = roxmltree::Document::parse(&pt_xml)
        .unwrap_or_else(|e| panic!("pivotTable1.xml with xr:uid must be valid XML: {e}\n{pt_xml}"));
    let cf_node = pt_doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "conditionalFormats")
        .expect("conditionalFormats present");
    assert_eq!(
        cf_node.tag_name().namespace(),
        Some("http://schemas.openxmlformats.org/spreadsheetml/2006/main")
    );
    let reloaded = xlsx::load(&out).expect("reload pivot with xr:uid");
    assert!(
        reloaded.pivots[0]
            .preserved_cf_xml
            .as_deref()
            .is_some_and(|s| s.contains("11111111-2222-3333-4444-555555555555")),
        "xr:uid in preserved conditionalFormats must survive reload"
    );
    let _ = std::fs::remove_file(&out);
}
