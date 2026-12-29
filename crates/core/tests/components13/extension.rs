//! Round-trip checks using independent XML and relationship observations.
use super::*;
use sheetcore::formula::recalc_all_force;

mod chart_cache;
mod draw_order;
mod formats;
mod people;
mod sources;
mod worksheet;

// Only used to prepare new disposable fixtures, before opening them in sheetcore.
fn move_entry(p: &Path, from: &str, to: &str) {
    let raw = read_part_file(p, from).unwrap();
    assert!(!parts(p).iter().any(|s| s == to));
    sheetcore::patch::remove_entry(p, from).unwrap();
    append_entry(p, to, &raw).unwrap();
    assert!(read_part_file(p, from).is_none());
}

fn move_sheet(p: &Path, dest: &str) {
    let src = named_sheet(p, "Data");
    assert_eq!(src, "xl/worksheets/sheet1.xml");
    let from = src.strip_prefix("xl/").unwrap();
    let to = dest.strip_prefix("xl/").unwrap();
    replace(p, &rels(WB), from, to);
    replace(p, CT, &src, dest);
    if read_part_file(p, &rels(&src)).is_some() {
        move_entry(p, &rels(&src), &rels(dest));
    }
    move_entry(p, &src, dest);
    assert_eq!(named_sheet(p, "Data"), dest);
}

#[test]
fn first_picture_1392_roundtrips_by_its_owner_relationship_at_every_sheet_depth() {
    let d = tempfile::tempdir().unwrap();
    for depth in 0..=2 {
        let p = d.path().join(format!("picture-depth-{depth}.xlsx"));
        let mut w = Workbook::new_blank();
        w.sheet_mut(0).name = "Data".into();
        w.sheet_mut(0).set(1, 0, number(42.));
        xlsx::save_atomic(&p, &w).unwrap();
        if depth != 0 {
            move_sheet(
                &p,
                &format!("xl/worksheets/{}sheet1.xml", "sub/".repeat(depth)),
            );
        }
        let mut live = checked_load(&p);
        assert_eq!(live.sheet(0).value(1, 0), Value::Number(42.));
        assert!(live.sheet(0).pictures.is_empty());
        let png = add_image(live.sheet_mut(0));
        live.dirty = true;
        for pass in 1..=2 {
            if pass == 2 {
                live.sheet_mut(0).set(5, 6, number(87.));
                live.dirty = true;
            }
            save(&p, &mut live);
            check_image(&p, "Data", &png);
            let fresh = checked_load(&p);
            assert_eq!(
                fresh.sheet(0).pictures.len(),
                1,
                "depth {depth} pass {pass}"
            );
            assert_eq!(fresh.sheet(0).value(1, 0), Value::Number(42.));
            if pass == 2 {
                assert_eq!(fresh.sheet(0).value(5, 6), Value::Number(87.));
            }
        }
    }
}

#[test]
fn orders_223_moving_both_owner_and_table_keeps_the_filter_and_cost_reference() {
    use sheetcore::table::Table;
    let d = tempfile::tempdir().unwrap();
    for (sheet, table) in [(false, false), (true, false), (false, true), (true, true)] {
        let p = d.path().join(format!("sales-{sheet}-{table}.xlsx"));
        let mut w = Workbook::new_blank();
        let sh = w.sheet_mut(0);
        sh.name = "Data".into();
        for (c, heading) in [(0, "Cost"), (1, "Qty")] {
            sh.set(
                0,
                c,
                Cell {
                    value: Value::Text(heading.into()),
                    formula: None,
                },
            );
        }
        for (r, cost, qty) in [(1, 30., 4.), (2, 51., 9.)] {
            sh.set(r, 0, number(cost));
            sh.set(r, 1, number(qty));
        }
        sh.set(
            0,
            3,
            Cell {
                formula: Some("=SUM(Orders[Cost])".into()),
                ..number(81.)
            },
        );
        sh.tables.push(Table {
            name: "Orders".into(),
            display: "Orders".into(),
            range: (0, 0, 2, 1),
            columns: vec!["Cost".into(), "Qty".into()],
            header_row: true,
            filter: Some(Box::new(sheetcore::sort_filter::Filter::new(0, 0, 2, 1))),
            ..Default::default()
        });
        sh.tables_dirty = true;
        recalc_all_force(&mut w);
        assert_eq!(w.sheet(0).value(0, 3), Value::Number(81.));
        xlsx::save_atomic(&p, &w).unwrap();
        let part = "xl/tables/table1.xml";
        if table {
            let dest = "xl/tables/Orders.xml";
            replace(&p, CT, part, dest);
            replace(
                &p,
                &rels(&named_sheet(&p, "Data")),
                "table1.xml",
                "Orders.xml",
            );
            move_entry(&p, part, dest);
        }
        if sheet {
            move_sheet(&p, "xl/grid/sales.xml");
        }
        let check_graph = || {
            let owner = named_sheet(&p, "Data");
            let xml_text = xml(&p, &owner);
            let doc = Document::parse(&xml_text).unwrap();
            let table = child(child(doc.root_element(), NS, "tableParts"), NS, "tablePart");
            let entry = related(
                &p,
                &owner,
                "table",
                Some(table.attribute((REL, "id")).unwrap()),
            );
            let raw = xml(&p, &entry);
            let tab = Document::parse(&raw).unwrap();
            assert_eq!(attr(tab.root_element(), "displayName"), Some("Orders"));
            child(tab.root_element(), NS, "autoFilter");
        };
        check_graph();
        let mut live = checked_load(&p);
        let check = |b: &mut Workbook, expected: f64| {
            assert_eq!(b.sheet(0).tables.len(), 1, "owner={sheet} table={table}");
            assert_eq!(b.sheet(0).filters().count(), 1);
            assert!(b.sheet(0).formula_of(0, 3).is_some());
            recalc_all_force(b);
            assert_eq!(b.sheet(0).value(0, 3), Value::Number(expected));
        };
        check(&mut live, 81.);
        live.sheet_mut(0).set(1, 0, number(42.));
        live.dirty = true;
        check(&mut live, 93.);
        save(&p, &mut live);
        check_graph();
        let mut reopened = checked_load(&p);
        assert_eq!(reopened.sheet(0).value(0, 3), Value::Number(93.));
        check(&mut reopened, 93.);
    }
}

#[test]
fn saved_layout_200_cannot_acknowledge_a_later_manual_height_of_the_same_size() {
    let d = tempfile::tempdir().unwrap();
    for (when, new_height) in [
        ("untouched", 48.),
        ("after", 48.),
        ("before", 51.),
        ("before", 48.),
    ] {
        let p = d.path().join(format!("{when}-{new_height}.xlsx"));
        let mut w = Workbook::new_blank();
        w.sheet_mut(0).set(0, 0, number(5.));
        xlsx::save_atomic(&p, &w).unwrap();
        let mut live = checked_load(&p);
        assert_eq!(live.apply_row_height_changes(0, &[(0, 48., true)]).len(), 1);
        live.dirty = true;
        let (receipt, _written) = xlsx::save_snapshot_with_receipt(&p, live.clone()).unwrap();
        let inspect = |height: f32, auto: bool| {
            let book = checked_load(&p);
            assert_eq!(book.sheet(0).is_row_auto_height(0), auto);
            assert!((book.sheet(0).rows.size(0) - height).abs() < 0.01);
            let raw = xml(&p, &named_sheet(&p, &book.sheet(0).name));
            let doc = Document::parse(&raw).unwrap();
            let data = child(doc.root_element(), NS, "sheetData");
            let row = one(
                data.children()
                    .filter(|n| n.has_tag_name((NS, "row")) && attr(*n, "r") == Some("1")),
                "row 1",
            );
            assert_eq!(
                matches!(attr(row, "customHeight"), Some("1" | "true")),
                !auto
            );
            assert!(attr(row, "ht").is_some());
        };
        inspect(48., true);
        let manual = |book: &mut Workbook| {
            assert_eq!(
                book.apply_row_height_changes(0, &[(0, new_height, false)])
                    .len(),
                1
            );
            assert!(!book.sheet(0).is_row_auto_height(0));
            book.dirty = true;
        };
        if when == "before" {
            manual(&mut live);
        }
        receipt.adopt_document(&mut live, &p, true);
        if when == "after" {
            manual(&mut live);
        }
        if when == "untouched" {
            assert!(!live.sheet(0).layout_dirty);
            continue;
        }
        assert!(live.sheet(0).layout_dirty, "{when} {new_height}");
        assert!(!live.sheet(0).is_row_auto_height(0));
        save(&p, &mut live);
        assert!(!live.sheet(0).layout_dirty);
        inspect(new_height, false);
    }
}
