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
