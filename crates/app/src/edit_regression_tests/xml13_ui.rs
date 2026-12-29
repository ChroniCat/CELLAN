//! M2 package roundtrips via the isolated application test environment.
#![cfg(test)]

use super::*;

const CUSTOM_SST: &str = "xl/strings/Terms.xml";
const PIVOT: &str = "xl/pivotTables/pivotTable1.xml";
const CACHE: &str = "xl/pivotCache/pivotCacheDefinition1.xml";

fn relocated(p: &Path, read: bool) {
    use sheetcore::tx::{CellWrite, TxIntent, WorkbookTx};
    let mut w = Book::new_blank();
    let seed = TxIntent::from_cell_batch(
        0,
        vec![
            CellWrite::cell(0, 0, number(17.)),
            CellWrite::cell(0, 1, number(270.)),
        ],
    );
    WorkbookTx::execute(&mut w, seed, (0, 0, 0)).unwrap();
    xlsx::save_atomic(p, &w).unwrap();
    assert!(read_part_file(p, SST).is_none());
    let rel = part(p, WR);
    let added = r#"<Relationship Id="rId98" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="strings/Terms.xml"/></Relationships>"#;
    assert_eq!(rel.matches("</Relationships>").count(), 1);
    write(p, WR, &rel.replace("</Relationships>", added));
    let types = "[Content_Types].xml";
    let raw = part(p, types);
    let decl = r#"<Override PartName="/xl/strings/Terms.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/></Types>"#;
    assert_eq!(raw.matches("</Types>").count(), 1);
    write(p, types, &raw.replace("</Types>", decl));
    let old = if read { "East" } else { "Old" };
    write(
        p,
        CUSTOM_SST,
        &format!(r#"<sst xmlns="{NS}"><si><t>{old}</t></si></sst>"#),
    );
    if read {
        // The conventional part is present, declared, and not targeted.
        let ct = part(p, types);
        let shadow = decl.replace("/xl/strings/Terms.xml", "/xl/sharedStrings.xml");
        write(p, types, &ct.replace("</Types>", &shadow));
        write(
            p,
            SST,
            &format!(r#"<sst xmlns="{NS}"><si><t>Other</t></si></sst>"#),
        );
        let raw = part(p, WS);
        let (head, tail) = raw.split_once("<sheetData>").unwrap();
        let (_, end) = tail.split_once("</sheetData>").unwrap();
        let new = format!(
            r#"{head}<sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1"><f>IF(A1="East",270,880)</f><v>270</v></c></row></sheetData>{end}"#
        );
        write(p, WS, &new);
    }
}

#[test]
fn moved_194_f9_must_not_turn_270_into_880() {
    let env = sandbox("m13-sst-read");
    let p = env.path("terms.xlsx");
    relocated(&p, true);
    let shadow = read_part_file(&p, SST).unwrap();
    let mut app = open_sheet(&p);
    assert_eq!(app.wb.sheet(0).value(0, 0), Value::text("East"));
    full(&mut app);
    assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(270.));
    type_here(&mut app, 4, 4, "7");
    commit(&mut app);
    drop(app);
    assert_eq!(direct_value(&p, "B1").1.parse::<f64>().unwrap(), 270.);
    assert_eq!(read_part_file(&p, SST).unwrap(), shadow);
    let mut back = open_sheet(&p);
    full(&mut back);
    assert_eq!(back.wb.sheet(0).value(0, 0), Value::text("East"));
    assert_eq!(back.wb.sheet(0).value(0, 1), Value::Number(270.));
    assert_eq!(back.wb.sheet(0).value(4, 4), Value::Number(7.));
}

#[test]
fn moved_231_typed_quote_and_followup_save_do_not_fork_the_sst() {
    let env = sandbox("m13-sst-write");
    let p = env.path("quoted.xlsx");
    relocated(&p, false);
    let mut app = open_sheet(&p);
    type_here(&mut app, 0, 0, "'New");
    for pass in 0..2 {
        if pass == 1 {
            type_here(&mut app, 4, 4, "42");
        }
        commit(&mut app);
        assert!(read_part_file(&p, SST).is_none());
        assert!(part(&p, WR).contains("strings/Terms.xml"));
        assert!(part(&p, CUSTOM_SST).contains(">Old<"));
        let b = xlsx::load(&p).unwrap();
        assert_eq!(b.sheet(0).value(0, 0), Value::text("New"));
        assert!(b.styles.quote_of(b.sheet(0).style_of(0, 0)));
    }
    drop(app);
    let back = open_sheet(&p);
    assert_eq!(back.wb.sheet(0).value(0, 0), Value::text("New"));
    assert_eq!(back.wb.sheet(0).value(4, 4), Value::Number(42.));
}

fn external_pivot_case(rows: bool, interim: bool) {
    let env = sandbox("m13-pivot");
    let p = env.path("report.xlsx");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures/pivot-review/native-pivot-controls.xlsx");
    std::fs::copy(&fixture, &p).unwrap();
    let mut raw = part(&p, CACHE);
    let i = raw.find("<cacheSource ").unwrap();
    let j = raw.find("</cacheSource>").unwrap() + "</cacheSource>".len();
    raw.replace_range(i..j, r#"<cacheSource type="external" connectionId="96"/>"#);
    write(&p, CACHE, &raw);
    let original_drawing = part(&p, "xl/drawings/drawing1.xml");
    // Same historical no-endpoint fixture as qcpivot. Keep the separate
    // core test with a real package connection record and no controls.
    let mut a = open_sheet(&p);
    let verify = |w: &Book| {
        assert_eq!(w.external_pivots.len(), 1);
        assert_eq!(w.external_pivots[0].controls.len(), 2);
        assert_eq!(w.sheet(0).charts.len(), 1);
        assert!(w.external_pivots[0].contains(w.sheet(0).identity(), (6, 2)));
        assert_eq!(w.sheet(0).value(8, 5), Value::Number(140.));
        assert_eq!(
            (4..9)
                .flat_map(|r| (1..6).map(move |c| (r, c)))
                .filter(|&(r, c)| w.sheet(0).value(r, c) != Value::Empty)
                .count(),
            20
        );
    };
    verify(&a.wb);
    let previous = a.undo.depth().0;
    if rows {
        a.structural(sheetcore::structural::Structural::DeleteRows { at: 4, n: 5 });
    } else {
        a.delete_sheet(0);
        assert!(a.confirm_delete_sheet(), "{}", a.status);
    }
    assert_eq!(a.undo.depth().0, previous + 1);
    assert!(a.wb.external_pivots.is_empty());
    if interim {
        commit(&mut a);
        assert!(xlsx::load(&p).unwrap().external_pivots.is_empty());
        assert!(read_part_file(&p, PIVOT).is_none());
    }
    assert!(a.apply_undo(false), "{}", a.status);
    assert_eq!(a.undo.depth().0, previous);
    verify(&a.wb);
    if !interim {
        // After an immediate undo some hosts are already clean. Make the
        // no-interim control perform a real write without touching the report.
        type_here(&mut a, 15, 7, "888");
    }
    commit(&mut a);
    drop(a);
    let back = open_sheet(&p);
    verify(&back.wb);
    for key in [
        PIVOT,
        CACHE,
        "xl/slicers/slicer1.xml",
        "xl/timelines/timeline1.xml",
        "xl/slicerCaches/slicerCache1.xml",
        "xl/timelineCaches/timelineCache1.xml",
    ] {
        assert!(read_part_file(&p, key).is_some(), "{key}");
    }
    let draw = part(&p, "xl/drawings/drawing1.xml");
    assert_eq!(draw.matches("<sle:slicer ").count(), 1);
    assert_eq!(draw.matches("<tsle:timeslicer ").count(), 1);
    assert_eq!(draw, original_drawing, "rows={rows} interim={interim}");
    if !interim {
        assert_eq!(back.wb.sheet(0).value(15, 7), Value::Number(888.));
    }
}

#[test]
fn pivot_469_application_sheet_undo_persists_the_report() {
    external_pivot_case(false, false);
    external_pivot_case(false, true);
}

#[test]
fn pivot_469_application_row_undo_persists_the_report() {
    external_pivot_case(true, false);
    external_pivot_case(true, true);
}

#[test]
fn restored_380_ctrl_s_undo_rename_and_edit_preserve_original_extensions_and_notes() {
    let env = sandbox("m13-deleted-tab");
    let p = env.path("report.xlsx");
    let mut w = Book::new_blank();
    let key = sheetcore::model::CellRef::new(3, 2);
    let mut sh = sheetcore::Sheet::new("Report");
    sh.set(0, 0, number(77.));
    sh.notes.insert(
        key,
        sheetcore::notes::Note {
            r: 3,
            c: 2,
            author: "Tester".into(),
            text: "C4 & 18".into(),
        },
    );
    sh.notes_dirty = true;
    w.sheets.push(sh);
    xlsx::save_atomic(&p, &w).unwrap();
    let original = "xl/worksheets/sheet2.xml";
    let comments = read_part_file(&p, "xl/comments1.xml").unwrap();
    let marker = r#"<extLst><ext uri="{0B611DFD-64CE-49B9-A408-65A84F834D90}"><t:amount xmlns:t="urn:local" n='A&#32;B'><!--preserve-->777</t:amount></ext></extLst>"#;
    let raw = part(&p, original);
    write(
        &p,
        original,
        &raw.replace("</worksheet>", &format!("{marker}</worksheet>")),
    );
    let mut a = open_sheet(&p);
    let id = a.wb.sheet(1).identity();
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    ui_frame(&mut a, &ctx, vec![]);
    let persist = |a: &mut SheetApp| {
        settle(a);
        assert!(a.wb.dirty);
        ui_frame(a, &ctx, vec![ctrl_key(egui::Key::S, false)]);
        assert!(a.has_pending_save(), "{}", a.status);
        wait_save(a);
        assert!(!a.wb.dirty, "{}", a.status);
        let mut release = ctrl_key(egui::Key::S, false);
        if let egui::Event::Key { pressed, .. } = &mut release {
            *pressed = false
        }
        ui_frame(a, &ctx, vec![release]);
    };
    let depth = a.undo.depth().0;
    a.delete_sheet(1);
    assert!(a.confirm_delete_sheet(), "{}", a.status);
    assert_eq!(a.undo.depth().0, depth + 1);
    persist(&mut a);
    assert_eq!(xlsx::load(&p).unwrap().sheets.len(), 1);
    assert!(read_part_file(&p, original).is_none());
    ui_frame(&mut a, &ctx, vec![ctrl_key(egui::Key::Z, false)]);
    assert_eq!(a.undo.depth().0, depth);
    assert_eq!(a.wb.sheet(1).identity(), id);
    assert_eq!(a.wb.sheet(1).notes.get(&key).unwrap().author, "Tester");
    if a.sheet_idx != 1 {
        assert!(a.switch_sheet_view(1))
    }
    type_here(&mut a, 3, 3, "42");
    assert!(a.set_sheet_name(1, "April"));
    persist(&mut a);
    drop(a);
    let back = open_sheet(&p);
    assert_eq!(back.wb.sheet(1).name, "April");
    assert_eq!(back.wb.sheet(1).value(0, 0), Value::Number(77.));
    assert_eq!(back.wb.sheet(1).value(3, 3), Value::Number(42.));
    assert_eq!(back.wb.sheet(1).notes.get(&key).unwrap().text, "C4 & 18");
    assert_eq!(part(&p, original).matches(marker).count(), 1);
    assert_eq!(read_part_file(&p, "xl/comments1.xml").unwrap(), comments);
}
