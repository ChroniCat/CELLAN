use super::*;
use sheetcore::structural::Structural;

const DEF: &str = "xl/pivotCache/pivotCacheDefinition1.xml";
const RECORDS: &str = "xl/pivotCache/pivotCacheRecords1.xml";
const CONNECTIONS: &str = "xl/connections.xml";
const TABLE: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.pivotTable+xml";
const CACHE: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheDefinition+xml";
const ROWS: &str =
    "application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheRecords+xml";

fn bind(p: &Path, from: &str, kind: &str, dest: &str) {
    let raw = format!(
        r#"<Relationships xmlns="{PKG}"><Relationship Id="rId1" Type="{REL}/{kind}" Target="{dest}"/></Relationships>"#
    );
    assert!(read_part_file(p, &rels(from)).is_none());
    append_entry(p, &rels(from), raw.as_bytes()).unwrap();
}

fn seed_grid(sh: &mut Sheet) {
    let rows = [
        ["Sales", "列标签", "", "", ""],
        ["行标签", "2024", "2025", "2026", "总计"],
        ["East", "20", "40", "", "60"],
        ["West", "30", "", "50", "80"],
        ["总计", "50", "40", "50", "140"],
    ];
    for (i, row) in rows.into_iter().enumerate() {
        for (j, v) in row.into_iter().enumerate() {
            if v.is_empty() {
                continue;
            }
            let cell = v.parse::<f64>().map(number).unwrap_or_else(|_| Cell {
                value: Value::text(v),
                formula: None,
            });
            sh.set(4 + i as u32, 1 + j as u32, cell);
        }
    }
}

// Reuse the four-record synthetic cache, but isolate it from unrelated slicer,
// timeline and drawing support. No connection string or external refresh.
fn make(p: &Path, shared: bool) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pivot-review/native-pivot-controls.xlsx");
    let mut w = Workbook::new_blank();
    w.sheet_mut(0).name = "Report".into();
    seed_grid(w.sheet_mut(0));
    w.sheets.push(Sheet::new("Data"));
    w.sheet_mut(1).set(0, 0, number(22.));
    if shared {
        w.sheets.push(Sheet::new("Peer"));
        seed_grid(w.sheet_mut(2));
    }
    xlsx::save_atomic(p, &w).unwrap();
    let raw = xml(&fixture, DEF);
    let doc = Document::parse(&raw).unwrap();
    let source = child(doc.root_element(), NS, "cacheSource").range();
    let body = raw.replace(
        &raw[source],
        r#"<cacheSource type="external" connectionId="96"/>"#,
    );
    append_entry(p, DEF, body.as_bytes()).unwrap();
    append_entry(p, RECORDS, &read_part_file(&fixture, RECORDS).unwrap()).unwrap();
    declare(p, DEF, CACHE);
    declare(p, RECORDS, ROWS);
    bind(p, DEF, "pivotCacheRecords", "pivotCacheRecords1.xml");
    let meta = format!(
        r#"<connections xmlns="{NS}"><connection id="96" name="Offline96" type="5" refreshedVersion="6" saveData="1" refreshOnLoad="0"/></connections>"#
    );
    append_entry(p, CONNECTIONS, meta.as_bytes()).unwrap();
    declare(
        p,
        CONNECTIONS,
        "application/vnd.openxmlformats-officedocument.spreadsheetml.connections+xml",
    );
    relate_workbook(p, "rId97", "connections", "connections.xml");
    relate_workbook(
        p,
        "rId98",
        "pivotCacheDefinition",
        "pivotCache/pivotCacheDefinition1.xml",
    );
    replace(
        p,
        WB,
        "</workbook>",
        &format!(
            r#"<pivotCaches><pivotCache xmlns:r="{REL}" cacheId="5" r:id="rId98"/></pivotCaches></workbook>"#
        ),
    );
    let original = xml(&fixture, "xl/pivotTables/pivotTable1.xml");
    for (i, tab) in ["Report", "Peer"]
        .into_iter()
        .take(1 + usize::from(shared))
        .enumerate()
    {
        let n = i + 1;
        let table = format!("xl/pivotTables/pivotTable{n}.xml");
        let raw = if i == 0 {
            original.clone()
        } else {
            original.replace("SalesPivot", "PeerPivot").replace(
                "D624661D-DF67-417A-BB94-D84EF7479040",
                "EE24661D-DF67-417A-BB94-D84EF7479041",
            )
        };
        append_entry(p, &table, raw.as_bytes()).unwrap();
        declare(p, &table, TABLE);
        bind(
            p,
            &table,
            "pivotCacheDefinition",
            "../pivotCache/pivotCacheDefinition1.xml",
        );
        bind(
            p,
            &named_sheet(p, tab),
            "pivotTable",
            &format!("../pivotTables/pivotTable{n}.xml"),
        );
    }
}

// Both references must select the same cache. Looking for a filename or only
// testing the 20 displayed cells cannot establish that the pivot survived.
fn check_parts(p: &Path, tab: &str, name: &str, records: &[u8]) -> String {
    let table = related(p, &named_sheet(p, tab), "pivotTable", None);
    check_type(p, &table, TABLE);
    let body = xml(p, &table);
    let table_doc = Document::parse(&body).unwrap();
    let def = table_doc.root_element();
    assert!(def.has_tag_name((NS, "pivotTableDefinition")));
    assert_eq!(attr(def, "name"), Some(name));
    let id = attr(def, "cacheId").unwrap();
    assert_eq!(attr(child(def, NS, "location"), "ref"), Some("B5:F9"));
    let cache = related(p, &table, "pivotCacheDefinition", None);
    check_type(p, &cache, CACHE);
    let book = xml(p, WB);
    let doc = Document::parse(&book).unwrap();
    let list = child(doc.root_element(), NS, "pivotCaches");
    let slot = one(
        list.children()
            .filter(|n| n.has_tag_name((NS, "pivotCache")) && attr(*n, "cacheId") == Some(id)),
        "cacheId",
    );
    let rid = slot.attribute((REL, "id")).unwrap();
    assert_eq!(related(p, WB, "pivotCacheDefinition", Some(rid)), cache);
    let raw = xml(p, &cache);
    let doc = Document::parse(&raw).unwrap();
    let src = child(doc.root_element(), NS, "cacheSource");
    assert_eq!(attr(src, "type"), Some("external"));
    assert_eq!(attr(src, "connectionId"), Some("96"));
    let meta = xml(p, &related(p, WB, "connections", None));
    let md = Document::parse(&meta).unwrap();
    let conn = child(md.root_element(), NS, "connection");
    assert_eq!(attr(conn, "id"), Some("96"));
    assert_eq!(attr(conn, "name"), Some("Offline96"));
    let data = related(
        p,
        &cache,
        "pivotCacheRecords",
        Some(doc.root_element().attribute((REL, "id")).unwrap()),
    );
    check_type(p, &data, ROWS);
    assert_eq!(read_part_file(p, &data).unwrap(), records);
    cache
}

fn report_values(w: &Workbook) -> Vec<Value> {
    (4..9)
        .flat_map(|r| (1..6).map(move |c| w.sheet(0).value(r, c)))
        .collect()
}

fn restored(rows: bool, interim: bool, shared: bool) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("sales.xlsx");
    make(&p, shared);
    let records = read_part_file(&p, RECORDS).unwrap();
    check_parts(&p, "Report", "SalesPivot", &records);
    let mut w = checked_load(&p);
    let cells = report_values(&w);
    assert_eq!(cells.iter().filter(|v| **v != Value::Empty).count(), 20);
    assert_eq!(w.sheet(0).value(8, 5), Value::Number(140.));
    let count = 1 + usize::from(shared);
    let hit = |b: &Workbook| {
        b.external_pivots
            .iter()
            .any(|q| q.name == "SalesPivot" && q.contains(b.sheet(0).identity(), (6, 2)))
    };
    assert!(hit(&w));
    assert_eq!(w.external_pivots.len(), count);
    let intent = if rows {
        TxIntent::from_structural(0, &Structural::DeleteRows { at: 4, n: 5 })
    } else {
        TxIntent::from_sheet_tab(SheetTabIntent::Delete { index: 0 })
    };
    let mut history = UndoStack::new();
    history.push_tx(WorkbookTx::execute(&mut w, intent, (0, 4, 1)).unwrap());
    assert_eq!(w.external_pivots.len(), count - 1);
    assert!(!hit(&w));
    if interim {
        save(&p, &mut w);
        let removed = checked_load(&p);
        assert_eq!(removed.external_pivots.len(), count - 1);
        assert!(!hit(&removed));
        assert!(read_part_file(&p, "xl/pivotTables/pivotTable1.xml").is_none());
        if shared {
            check_parts(&p, "Peer", "PeerPivot", &records);
            let peer = w.sheets.iter().position(|s| s.name == "Peer").unwrap();
            w.sheet_mut(peer).set(15, 7, number(888.));
            save(&p, &mut w);
        } else {
            assert!(read_part_file(&p, DEF).is_none());
        }
    }
    history.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
    assert!(hit(&w));
    assert_eq!(report_values(&w), cells);
    save(&p, &mut w);
    let back = checked_load(&p);
    assert_eq!(report_values(&back), cells);
    assert_eq!(back.external_pivots.len(), count);
    assert!(hit(&back));
    let target = check_parts(&p, "Report", "SalesPivot", &records);
    if shared {
        assert_eq!(target, check_parts(&p, "Peer", "PeerPivot", &records));
        assert_eq!(back.sheet(2).value(15, 7), Value::Number(888.));
    }
}

#[test]
fn pivot_469_deleted_sheet_recovers_the_cache_connection_and_records() {
    restored(false, false, false);
    restored(false, true, false);
}

#[test]
fn pivot_469_deleted_rows_recover_the_object_in_addition_to_20_values() {
    restored(true, false, false);
    restored(true, true, false);
}

#[test]
fn pivot_469_undo_does_not_roll_back_a_surviving_report_using_the_same_cache() {
    restored(false, true, true);
    restored(true, true, true);
}

#[test]
fn pivot_469_immediate_row_undo_retires_only_restored_clears_before_and_after_the_touch_cap() {
    use sheetcore::model::CellRef;
    for extra in [0, 4_200] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("immediate.xlsx");
        make(&p, false);
        let mut w = checked_load(&p);
        w.sheet_mut(0).set(0, 1, number(44.));
        w.sheet_mut(0).set(1, 1, number(46.));
        for i in 0..extra {
            w.sheet_mut(0).set(i + 20, 0, number(i as f64));
        }
        save(&p, &mut w);
        let mut w = checked_load(&p);
        let original = report_values(&w);
        w.sheet_mut(0).remove(0, 1).unwrap();
        let mut history = UndoStack::new();
        let intent = TxIntent::from_structural(0, &Structural::DeleteRows { at: 4, n: 5 });
        history.push_tx(WorkbookTx::execute(&mut w, intent, (0, 4, 1)).unwrap());
        assert!(w.external_pivots.is_empty());
        history.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
        assert_eq!(w.external_pivots.len(), 1);
        assert_eq!(report_values(&w), original);
        let cleared = &w.sheet(0).cleared;
        assert!(cleared.contains(&CellRef::new(0, 1)));
        assert!(!(4..9).any(|r| (1..6).any(|c| cleared.contains(&CellRef::new(r, c)))));
        // Refill B1 and delete B2 while the older snapshot is being saved.
        let snapshot = w.clone();
        w.sheet_mut(0).set(0, 1, number(444.));
        w.sheet_mut(0).remove(1, 1).unwrap();
        w.dirty = true;
        let (receipt, _) = xlsx::save_snapshot_with_receipt(&p, snapshot).unwrap();
        receipt.adopt_document(&mut w, &p, true);
        let first = checked_load(&p);
        assert_eq!(first.sheet(0).value(0, 1), Value::Empty);
        assert_eq!(first.sheet(0).value(1, 1), Value::Number(46.));
        assert!(w.dirty && w.sheet(0).cleared.contains(&CellRef::new(1, 1)));
        w.dirty = false;
        save(&p, &mut w);
        assert!(!w.dirty && w.sheet(0).cleared.is_empty());
        let back = checked_load(&p);
        assert_eq!(back.external_pivots.len(), 1);
        assert_eq!(report_values(&back), original);
        assert_eq!(back.sheet(0).value(0, 1), Value::Number(444.));
        assert_eq!(back.sheet(0).value(1, 1), Value::Empty);
        if extra > 0 {
            assert_eq!(back.sheet(0).value(19 + extra, 0), Value::Number(4_199.));
        }
    }
}

// Use the same local no-endpoint controls fixture as the application probe.
// Anchor ordering and offsets are observed in XML, not inferred from the
// chart model (which stores two-cell coordinates without their offsets).
fn layers(xml: &str) -> Vec<(String, String)> {
    let doc = Document::parse(xml).unwrap();
    doc.root_element()
        .children()
        .filter(|n| {
            n.has_tag_name((XDR, "twoCellAnchor")) || n.has_tag_name((XDR, "oneCellAnchor"))
        })
        .map(|n| {
            let id = n
                .descendants()
                .find(|c| c.has_tag_name((XDR, "cNvPr")))
                .and_then(|c| attr(c, "id"))
                .unwrap();
            (id.to_owned(), xml[n.range()].to_owned())
        })
        .collect()
}

fn native_controls(p: &Path) -> std::path::PathBuf {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/pivot-review/native-pivot-controls.xlsx");
    fs::copy(&fixture, p).unwrap();
    let src = xml(p, DEF);
    let from = src.find("<cacheSource ").unwrap();
    let to = src.find("</cacheSource>").unwrap() + "</cacheSource>".len();
    replace(
        p,
        DEF,
        &src[from..to],
        r#"<cacheSource type="external" connectionId="96"/>"#,
    );

    fixture
}

fn restore_controls(p: &Path, order: [usize; 3]) -> (Workbook, Vec<(String, String)>) {
    native_controls(p);
    let part = drawing(p, "Report");
    let body = xml(p, &part);
    let initial = layers(&body);
    assert_eq!(initial.len(), 3);
    let original = order.map(|n| initial[n].clone()).to_vec();
    let join = |v: &[(String, String)]| v.iter().map(|x| x.1.as_str()).collect::<String>();
    if original != initial {
        replace(p, &part, &join(&initial), &join(&original));
    }
    let mut w = checked_load(p);
    let mut h = UndoStack::new();
    assert_eq!(w.external_pivots[0].controls.len(), 2);
    assert_eq!(w.sheet(0).charts[0].anchor, (7, 0, 23, 8));
    let cmd = TxIntent::from_structural(0, &Structural::DeleteRows { at: 4, n: 5 });
    h.push_tx(WorkbookTx::execute(&mut w, cmd, (0, 4, 1)).unwrap());
    save(p, &mut w);
    let mid = checked_load(p);
    assert!(mid.external_pivots.is_empty());
    assert_eq!(mid.sheet(0).charts[0].anchor, (4, 0, 18, 8));
    assert_eq!(layers(&xml(p, &part)).len(), 1);
    h.undo_workbook(&mut w, |_, _, _, _| true).unwrap();
    assert_eq!(w.sheet(0).charts[0].anchor, (7, 0, 23, 8));
    (w, original)
}

#[test]
fn pivot_469_undo_reinserts_controls_on_their_original_sides_of_the_chart() {
    for order in [[0, 1, 2], [0, 2, 1], [2, 0, 1]] {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("order.xlsx");
        let (mut w, original) = restore_controls(&p, order);
        save(&p, &mut w);
        let actual = layers(&xml(&p, &drawing(&p, "Report")));
        let ids = |v: &[(String, String)]| v.iter().map(|x| x.0.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&actual), ids(&original));
        for (n, o) in actual.iter().zip(&original) {
            if o.0 != "4" {
                assert_eq!(n, o, "control lost its original markup");
            }
        }
        let back = checked_load(&p);
        assert_eq!(back.external_pivots[0].controls.len(), 2);
        assert_eq!(back.sheet(0).value(8, 5), Value::Number(140.));
    }
}

#[test]
fn pivot_469_undo_restores_exact_original_markers_when_the_chart_returns_to_its_cells() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("position.xlsx");
    let (mut w, original) = restore_controls(&p, [0, 1, 2]);
    let part = drawing(&p, "Report");
    for step in 0..2 {
        if step == 1 {
            w.sheet_mut(0).set(29, 1, number(81.));
        }
        save(&p, &mut w);
        let actual = layers(&xml(&p, &part));
        let chart = one(actual.iter().filter(|e| e.0 == "4"), "pivot chart");
        assert_eq!(*chart, original[2], "original chart marker XML");
        assert_eq!(checked_load(&p).sheet(0).charts[0].anchor, (7, 0, 23, 8));
    }
}

#[test]
fn pivot_469_undo_preserves_a_later_chart_move_and_a_new_chart_in_front() {
    use sheetcore::charts::{Chart, ChartKind, Series};
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("moved.xlsx");
    let (mut w, _) = restore_controls(&p, [0, 1, 2]);
    // Match the original span exactly. Applying the stale markers before the
    // user move would carry the old offsets over to the new location.
    let anchor = (30, 14, 46, 22);
    let mut charts = w.sheet(0).charts.clone();
    charts[0].anchor = anchor;
    charts[0].rotation = 600000;
    charts.insert(
        0,
        Chart {
            kind: ChartKind::Column,
            title: "New only".into(),
            anchor: (45, 7, 50, 11),
            series: vec![Series {
                name: "S1".into(),
                cats: vec!["A".into()],
                vals: vec![19.],
                ..Series::default()
            }],
            ..Chart::default()
        },
    );
    w.apply_sheet_charts(0, charts);
    save(&p, &mut w);
    let back = checked_load(&p);
    assert_eq!(back.external_pivots[0].controls.len(), 2);
    let charts = back.sheet(0).charts();
    assert_eq!(charts.len(), 2);
    assert_eq!(charts[0].title, "New only");
    assert_eq!(charts[0].anchor, (45, 7, 50, 11));
    assert!(charts[1].pivot_source.ends_with("]Report!SalesPivot"));
    assert_eq!(charts[1].anchor, anchor);
    assert_eq!(charts[1].rotation, 600000);
    let actual = layers(&xml(&p, &drawing(&p, "Report")));
    let chart = one(actual.iter().filter(|e| e.0 == "4"), "pivot chart");
    zero_offsets(&chart.1);
}

// Core identity control: reuse the part, anchor and source but replace the
// runtime instance. Its new geometry may not inherit the old instance's EMUs.
#[test]
fn pivot_469_same_part_and_cells_do_not_transfer_markers_to_another_chart_instance() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("replacement.xlsx");
    let (mut w, _) = restore_controls(&p, [0, 1, 2]);
    let mut charts = w.sheet(0).charts.clone();
    let old = charts[0].uid.raw();
    charts[0].uid = sheetcore::charts::ChartUid::next();
    assert_ne!(old, charts[0].uid.raw());
    w.apply_sheet_charts(0, charts);
    save(&p, &mut w);
    let back = checked_load(&p);
    assert_eq!(back.external_pivots[0].controls.len(), 2);
    assert_eq!(back.sheet(0).charts[0].anchor, (7, 0, 23, 8));
    let actual = layers(&xml(&p, &drawing(&p, "Report")));
    let chart = one(actual.iter().filter(|e| e.0 == "4"), "pivot chart");
    zero_offsets(&chart.1);
}

const CHART: &str = "application/vnd.openxmlformats-officedocument.drawingml.chart+xml";
const C1: &str = "xl/charts/chart1.xml";
const C2: &str = "xl/charts/chart2.xml";

// Two different chart parts can legitimately point to the same pivot source.
// Give the second a distinct ID, relationship, start column and four offsets.
fn paired_chart(p: &Path, part: &str) {
    let first = layers(&xml(p, part)).pop().unwrap().1;
    let second = first
        .replace(r#"id="4" name="图表 3""#, r#"id="5" name="图表 4""#)
        .replace(
            "2A3E08D5-FB3A-F000-F78A-034DFE001D6B",
            "2A3E08D5-FB3A-F000-F78A-034DFE001D6C",
        )
        .replace(r#"r:id="rId1""#, r#"r:id="rId2""#)
        .replace("<xdr:col>0<", "<xdr:col>18<")
        .replace("<xdr:col>8<", "<xdr:col>26<")
        .replace(">152400<", ">152500<")
        .replace(">3175<", ">3199<")
        .replace(">546100<", ">546200<")
        .replace(">155575<", ">155576<");
    replace(p, part, "</xdr:wsDr>", &format!("{second}</xdr:wsDr>"));
    append_entry(p, C2, &read_part_file(p, C1).unwrap()).unwrap();
    declare(p, C2, CHART);
    replace(
        p,
        &rels(part),
        "</Relationships>",
        &format!(
            r#"<Relationship Id="rId2" Type="{REL}/chart" Target="../charts/chart2.xml"/></Relationships>"#
        ),
    );
}

fn charts_fixture(p: &Path, controls: bool, pair: bool) -> String {
    let source = native_controls(p);
    let part = drawing(p, "Report");
    if !controls {
        // Reuse the external report with an explicit connection and no controls.
        let original = xml(p, &part);
        let list = layers(&original);
        assert_eq!(list.len(), 3);
        let frame = original.replace(&list[0].1, "").replace(&list[1].1, "");
        make(p, false);
        let tab = named_sheet(p, "Report");
        replace(
            p,
            &tab,
            "</worksheet>",
            &format!(r#"<drawing xmlns:r="{REL}" r:id="rId2"/></worksheet>"#),
        );
        replace(
            p,
            &rels(&tab),
            "</Relationships>",
            &format!(
                r#"<Relationship Id="rId2" Type="{REL}/drawing" Target="../drawings/drawing1.xml"/></Relationships>"#
            ),
        );
        append_entry(p, &part, frame.as_bytes()).unwrap();
        declare(
            p,
            &part,
            "application/vnd.openxmlformats-officedocument.drawing+xml",
        );
        append_entry(p, C1, &read_part_file(&source, C1).unwrap()).unwrap();
        declare(p, C1, CHART);
        bind(p, &part, "chart", "../charts/chart1.xml");
    }
    if pair {
        paired_chart(p, &part);
    }
    assert_eq!(drawing(p, "Report"), part);
    part
}

fn recover_charts(p: &Path, controls: bool, pair: bool) -> Workbook {
    let mut w = checked_load(p);
    let count = 1 + usize::from(pair);
    assert_eq!(w.external_pivots.len(), 1);
    assert_eq!(
        w.external_pivots[0].controls.len(),
        if controls { 2 } else { 0 }
    );
    assert_eq!(w.sheet(0).charts.len(), count);
    for chart in &w.sheet(0).charts {
        assert!(chart.pivot_source.ends_with("]Report!SalesPivot"));
    }
    undo_deleted_rows(p, &mut w);
    w
}

fn undo_deleted_rows(p: &Path, w: &mut Workbook) {
    let mut undo = UndoStack::new();
    let count = w.sheet(0).charts.len();
    let cells = report_values(w);
    let delete = TxIntent::from_structural(0, &Structural::DeleteRows { at: 4, n: 5 });
    undo.push_tx(WorkbookTx::execute(w, delete, (0, 4, 1)).unwrap());
    save(p, w);
    let gone = checked_load(p);
    assert!(gone.external_pivots.is_empty());
    assert_eq!(gone.sheet(0).charts.len(), count);
    assert_eq!(gone.sheet(0).charts[0].anchor, (4, 0, 18, 8));
    undo.undo_workbook(w, |_, _, _, _| true).unwrap();
    assert_eq!(report_values(w), cells);
}

fn prove_markers(controls: bool, pair: bool) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("chart-recovery.xlsx");
    let dr = charts_fixture(&p, controls, pair);
    let original = xml(&p, &dr);
    let mut w = recover_charts(&p, controls, pair);
    save(&p, &mut w);
    let loaded = checked_load(&p);
    assert_eq!(loaded.external_pivots.len(), 1);
    assert_eq!(
        loaded.external_pivots[0].controls.len(),
        if controls { 2 } else { 0 }
    );
    assert_eq!(loaded.sheet(0).value(8, 5), Value::Number(140.));
    assert_eq!(loaded.sheet(0).charts.len(), 1 + usize::from(pair));
    assert_eq!(related(&p, &dr, "chart", Some("rId1")), C1);
    if pair {
        assert_eq!(related(&p, &dr, "chart", Some("rId2")), C2);
    }
    assert_eq!(xml(&p, &dr), original);
}

#[test]
fn pivot_469_layout_chart_and_controls_keep_exact_drawing() {
    prove_markers(true, false);
}
#[test]
fn pivot_469_layout_chart_without_controls_preserves_all_four_offsets() {
    prove_markers(false, false);
}
#[test]
fn pivot_469_layout_two_charts_with_controls_keep_independent_markers() {
    prove_markers(true, true);
}
#[test]
fn pivot_469_layout_two_charts_without_controls_keep_independent_markers() {
    prove_markers(false, true);
}

fn zero_offsets(layer: &str) {
    assert_eq!(layer.matches("<xdr:colOff>0</xdr:colOff>").count(), 2);
    assert_eq!(layer.matches("<xdr:rowOff>0</xdr:rowOff>").count(), 2);
}

#[test]
fn pivot_469_layout_reordered_pair_keeps_only_the_unmoved_chart_markers() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("reordered.xlsx");
    let dr = charts_fixture(&p, false, true);
    let old = layers(&xml(&p, &dr));
    let mut w = recover_charts(&p, false, true);
    let mut charts = w.sheet(0).charts.clone();
    charts[0].anchor = (30, 14, 46, 22);
    charts[0].rotation = 600000;
    charts.swap(0, 1);
    w.apply_sheet_charts(0, charts);
    save(&p, &mut w);
    let back = checked_load(&p);
    assert_eq!(back.external_pivots.len(), 1);
    let live = back.sheet(0).charts();
    assert_eq!(live.len(), 2);
    assert_eq!((live[0].part.as_str(), live[1].part.as_str()), (C2, C1));
    assert_eq!(live[1].anchor, (30, 14, 46, 22));
    assert_eq!(live[1].rotation, 600000);
    let got = layers(&xml(&p, &dr));
    assert_eq!(got[0], old[1]);
    assert_eq!(got[1].0, old[0].0);
    zero_offsets(&got[1].1);
}

#[test]
fn pivot_469_layout_replacement_before_delete_cannot_inherit_the_original_markers() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("replacement.xlsx");
    let dr = charts_fixture(&p, false, true);
    let old = layers(&xml(&p, &dr));
    let mut w = checked_load(&p);
    let mut live = w.sheet(0).charts.clone();
    live[0].uid = sheetcore::charts::ChartUid::next();
    w.apply_sheet_charts(0, live);
    undo_deleted_rows(&p, &mut w);
    save(&p, &mut w);
    let back = checked_load(&p);
    assert_eq!(back.external_pivots.len(), 1);
    assert_eq!(back.sheet(0).charts.len(), 2);
    let got = layers(&xml(&p, &dr));
    assert_eq!(got[1], old[1]);
    zero_offsets(&got[0].1);
}

#[test]
fn pivot_469_layout_duplicate_relation_target_cannot_lend_offsets_to_a_neighbor() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("duplicate-target.xlsx");
    let dr = charts_fixture(&p, false, true);
    let old = layers(&xml(&p, &dr));
    // A second ID for the same target. Only the first relationship is
    // referenced by a chart. Preserve the other chart's independent offsets.
    replace(
        &p,
        &rels(&dr),
        "</Relationships>",
        &format!(
            r#"<Relationship Id="rId77" Type="{REL}/chart" Target="../charts/./chart1.xml"/></Relationships>"#
        ),
    );
    let mut w = recover_charts(&p, false, true);
    save(&p, &mut w);
    let back = checked_load(&p);
    assert_eq!(back.external_pivots.len(), 1);
    assert_eq!(back.sheet(0).charts.len(), 2);
    let got = layers(&xml(&p, &dr));
    zero_offsets(&got[0].1);
    assert_eq!(got[1], old[1]);
}

#[test]
fn pivot_469_layout_two_reports_share_one_drawing_without_overwriting_controls() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("same-tab.xlsx");
    let dr = charts_fixture(&p, true, true);
    let before = xml(&p, &dr);
    let second = "xl/pivotTables/pivotTable2.xml";
    let definition = xml(&p, "xl/pivotTables/pivotTable1.xml")
        .replace("SalesPivot", "PeerPivot")
        .replace("B5:F9", "H5:L9")
        .replace(
            "D624661D-DF67-417A-BB94-D84EF7479040",
            "EE24661D-DF67-417A-BB94-D84EF7479041",
        );
    append_entry(&p, second, definition.as_bytes()).unwrap();
    declare(&p, second, TABLE);
    bind(
        &p,
        second,
        "pivotCacheDefinition",
        "../pivotCache/pivotCacheDefinition1.xml",
    );
    replace(
        &p,
        &rels(&named_sheet(&p, "Report")),
        "</Relationships>",
        &format!(
            r#"<Relationship Id="rId77" Type="{REL}/pivotTable" Target="../pivotTables/pivotTable2.xml"/></Relationships>"#
        ),
    );
    replace(&p, C2, "]Report!SalesPivot", "]Report!PeerPivot");
    let mut w = checked_load(&p);
    assert_eq!(w.external_pivots.len(), 2);
    for r in 4..9 {
        for c in 1..6 {
            let cell = w.sheet(0).value(r, c);
            if cell != Value::Empty {
                w.sheet_mut(0).set(
                    r,
                    c + 6,
                    Cell {
                        value: cell,
                        formula: None,
                    },
                );
            }
        }
    }
    undo_deleted_rows(&p, &mut w);
    save(&p, &mut w);
    let back = checked_load(&p);
    assert_eq!(back.external_pivots.len(), 2);
    let report = |name: &str| {
        one(back.external_pivots.iter().filter(|x| x.name == name), name)
            .controls
            .len()
    };
    assert_eq!((report("SalesPivot"), report("PeerPivot")), (2, 0));
    assert_eq!(back.sheet(0).value(8, 5), Value::Number(140.));
    assert_eq!(back.sheet(0).value(8, 11), Value::Number(140.));
    assert!(
        back.sheet(0).charts[1]
            .pivot_source
            .ends_with("]Report!PeerPivot")
    );
    assert_eq!(xml(&p, &dr), before);
}
