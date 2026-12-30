#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_1227_year_number_and_date_resolve_independently() {
    use crate::{
        model::{Cell, Sheet, Value, Workbook},
        xlsx,
    };
    use std::{io::Read, path::Path};
    fn text(sh: &mut Sheet, r: u32, c: u32, v: &str) {
        sh.set(
            r,
            c,
            Cell {
                value: Value::Text(v.into()),
                formula: None,
            },
        );
    }
    fn val(sh: &mut Sheet, r: u32, c: u32, v: f64) {
        sh.set(
            r,
            c,
            Cell {
                value: Value::Number(v),
                formula: None,
            },
        );
    }
    fn read(p: &Path, part: &str) -> String {
        let mut z = zip::ZipArchive::new(std::fs::File::open(p).unwrap()).unwrap();
        let mut xml = String::new();
        z.by_name(part).unwrap().read_to_string(&mut xml).unwrap();
        xml
    }
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("ext.xlsx");
    let mut w = Workbook::new_blank();
    let sh = &mut w.sheets[0];
    text(sh, 0, 0, "Year");
    text(sh, 0, 1, "2024-01-02");
    val(sh, 1, 0, 2024.);
    val(sh, 1, 1, 10.);
    xlsx::save(&p, &w).unwrap();
    let n = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
    let rel = |kind: &str, path: &str| {
        format!(
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/{kind}" Target="{path}"/></Relationships>"#
        )
    };
    let tbl = format!(
        r#"<pivotTableDefinition xmlns="{n}" name="AmountTable" cacheId="1" dataCaption="Data"><location ref="A1:B2" firstHeaderRow="0" firstDataRow="1" firstDataCol="1"/><pivotFields count="3"><pivotField axis="axisRow"><items count="1"><item x="0"/></items></pivotField><pivotField axis="axisCol"><items count="1"><item x="0"/></items></pivotField><pivotField dataField="1"/></pivotFields><rowFields count="1"><field x="0"/></rowFields><rowItems count="1"><i><x v="0"/></i></rowItems><colFields count="1"><field x="1"/></colFields><colItems count="1"><i><x v="0"/></i></colItems><dataFields count="1"><dataField fld="2" name="Sales" subtotal="sum"/></dataFields></pivotTableDefinition>"#
    );
    let cache = format!(
        r#"<pivotCacheDefinition xmlns="{n}"><cacheSource type="external" connectionId="1"/><cacheFields count="3"><cacheField name="Year"><sharedItems count="1" containsNumber="1"><n v="2024"/></sharedItems></cacheField><cacheField name="ShipDate"><sharedItems count="1" containsDate="1"><d v="2024-01-02T00:00:00"/></sharedItems></cacheField><cacheField name="Sales"/></cacheFields></pivotCacheDefinition>"#
    );
    let types=read(&p,"[Content_Types].xml").replace("</Types>",r#"<Override PartName="/xl/pivotTables/pivotTable1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.pivotTable+xml"/><Override PartName="/xl/pivotCache/pivotCacheDefinition1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.pivotCacheDefinition+xml"/></Types>"#);
    for (k, v) in [
        (
            "xl/worksheets/_rels/sheet1.xml.rels",
            rel("pivotTable", "../pivotTables/pivotTable1.xml"),
        ),
        ("xl/pivotTables/pivotTable1.xml", tbl),
        (
            "xl/pivotTables/_rels/pivotTable1.xml.rels",
            rel("pivotCacheDefinition", "../pivotCache/pivotCacheDefinition1.xml"),
        ),
        ("xl/pivotCache/pivotCacheDefinition1.xml", cache),
        ("[Content_Types].xml", types),
    ] {
        crate::patch::append_entry(&p, k, v.as_bytes()).unwrap();
    }
    let mut mismatch = Vec::new();
    for ms in [false, true] {
        if ms {
            let part = "xl/pivotCache/pivotCacheDefinition1.xml";
            let xml = read(&p, part).replace("00:00:00", "00:00:00.000");
            crate::patch::append_entry(&p, part, xml.as_bytes()).unwrap();
        }
        let mut w = xlsx::load(&p).unwrap();
        println!(
            "ms={ms} external={} shown={:?}",
            w.external_pivots.len(),
            w.sheets[0].value(1, 1)
        );
        for (i, (y, d)) in [
            ("2024", r#""2024-01-02T00:00:00""#),
            ("2024", r#""2024-01-02T00:00:00.000""#),
            ("2024", "DATE(2024,1,2)"),
            (r#""2024""#, "DATE(2024,1,2)"),
        ]
        .into_iter()
        .enumerate()
        {
            let f = format!(r#"=GETPIVOTDATA("Sales",A1,"Year",{y},"ShipDate",{d})"#);
            w.sheets[0].set(
                i as u32,
                4,
                Cell {
                    value: Value::Empty,
                    formula: Some(f.clone().into()),
                },
            );
            crate::formula::recalc_all_force(&mut w);
            let value = w.sheets[0].value(i as u32, 4);
            if value != Value::Number(10.) {
                mismatch.push((ms, f, value));
            }
        }
    }
    assert!(mismatch.is_empty(), "expected 10, got {mismatch:?}");
}

#[test]
fn m5p2d_sync_1470_alias_is_not_a_manual_group() {
    use crate::Value;
    use crate::m5p2d_sync::*;
    use crate::pivot::GroupBy;
    for caption in ["East", "East side"] {
        let mut w = standard();
        let mut p = model(&w, "Sales", &[0], &[], &[2]);
        if caption != "East" {
            p.options.row_ext[0]
                .item_captions
                .insert("East".into(), caption.into());
        }
        add(&mut w, p);
        for (r, k) in [(9, caption), (10, "West"), (11, "East")] {
            form(
                w.sheet_mut(1),
                r,
                4,
                &format!("GETPIVOTDATA(\"求和项:Amount\",$A$1,\"Region\",\"{k}\")"),
            );
        }
        recalc(&mut w);
        for round in 0..2 {
            assert_eq!(w.sheet(1).value(9, 4), Value::Number(100.));
            assert_eq!(w.sheet(1).value(10, 4), Value::Number(200.));
            assert_eq!(w.sheet(1).value(11, 4), Value::Number(100.));
            w = reload(&w, (round == 1 && caption != "East").then_some("1470-alias"));
            recalc(&mut w);
            assert_eq!(
                w.sheet(1).value(9, 4),
                Value::Number(100.),
                "after reopening {caption}"
            );
            assert!(matches!(w.pivots[0].spec.rows[0].group, GroupBy::None));
        }
    }
}
