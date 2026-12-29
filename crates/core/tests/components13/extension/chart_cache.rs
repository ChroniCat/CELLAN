//! Inspect the series XML through the anchored drawing, not a guessed chart1.xml.
use super::*;
use sheetcore::charts::{Chart, ChartKind, Series};

mod preserve;

const C: &str = "http://schemas.openxmlformats.org/drawingml/2006/chart";

fn chart_part(p: &Path) -> String {
    let owner = drawing(p, "Data");
    let raw = xml(p, &owner);
    let d = Document::parse(&raw).unwrap();
    let reference = one(
        d.descendants().filter(|x| x.has_tag_name((C, "chart"))),
        "drawing chart",
    );
    related(
        p,
        &owner,
        "chart",
        Some(reference.attribute((REL, "id")).unwrap()),
    )
}

fn series_node<'a, 'i>(root: Node<'a, 'i>) -> Node<'a, 'i> {
    one(
        root.descendants().filter(|el| el.has_tag_name((C, "ser"))),
        "chart series",
    )
}

fn points(n: Node<'_, '_>) -> Vec<(usize, String)> {
    let mut pts = n
        .children()
        .filter(|x| x.has_tag_name((C, "pt")))
        .map(|x| {
            (
                attr(x, "idx").unwrap().parse::<usize>().unwrap(),
                child(x, C, "v").text().unwrap().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    pts.sort_by_key(|p| p.0);
    pts
}

fn numeric(n: Node<'_, '_>, length: usize, values: &[(usize, f64)]) {
    assert_eq!(
        attr(child(n, C, "ptCount"), "val")
            .unwrap()
            .parse::<usize>()
            .unwrap(),
        length
    );
    let actual: Vec<_> = points(n)
        .iter()
        .map(|(k, v)| (*k, v.parse::<f64>().unwrap()))
        .collect();
    assert_eq!(actual.as_slice(), values);
}

fn put_text(s: &mut Sheet, r: u32, c: u32, v: &str) {
    s.set(
        r,
        c,
        Cell {
            value: Value::Text(v.into()),
            formula: None,
        },
    );
}

fn fixture(p: &Path, kind: ChartKind, s: Series) {
    let mut w = Workbook::new_blank();
    let sheet = w.sheet_mut(0);
    sheet.name = "Data".into();
    for (r, region, label, cost) in [(1, "East", "HZ", 10.), (2, "South", "SZ", 30.)] {
        put_text(sheet, r, 0, region);
        put_text(sheet, r, 1, label);
        sheet.set(r, 2, number(cost));
        sheet.set(r, 3, number(if r == 1 { 12. } else { 99. }));
    }
    // The carrier chart creates actual drawing and relationship parts.
    let mut carrier = Chart {
        kind: ChartKind::Column,
        title: "Start".into(),
        series: vec![Series {
            cats: vec!["A".into(), "B".into()],
            vals: vec![1., 2.],
            ..Default::default()
        }],
        ..Default::default()
    };
    sheet.charts.push(carrier.clone());
    sheet.charts_dirty = true;
    xlsx::save_atomic(p, &w).unwrap();
    carrier.kind = kind;
    carrier.series = vec![s];
    let part = chart_part(p);
    let x = sheetcore::chart_write::chart_xml_for_test(&carrier);
    Document::parse(&x).unwrap();
    append_entry(p, &part, x.as_bytes()).unwrap();
}

fn edit_title(w: &mut Workbook) {
    let sh = w.sheet_mut(0);
    assert_eq!(sh.charts.len(), 1);
    assert_eq!(sh.charts[0].title, "Start");
    sh.charts[0].title = "Edited".into();
    sh.charts[0].content_dirty = true;
    sh.charts_dirty = true;
    w.dirty = true;
}

#[test]
fn scatter_1283_preserves_literal_x_extent_when_the_final_y_point_is_blank() {
    let d = tempfile::tempdir().unwrap();
    for blank in [false, true] {
        let p = d.path().join(format!("scatter-{blank}.xlsx"));
        fixture(
            &p,
            ChartKind::Scatter,
            Series {
                xv: vec![10., 20., 100.],
                vals: vec![1., 2., if blank { f64::NAN } else { 3. }],
                ..Default::default()
            },
        );
        let verify = || {
            let raw = xml(&p, &chart_part(&p));
            let parsed = Document::parse(&raw).unwrap();
            let ser = series_node(parsed.root_element());
            numeric(
                child(child(ser, C, "xVal"), C, "numLit"),
                3,
                &[(0, 10.), (1, 20.), (2, 100.)],
            );
            let y = [(0, 1.), (1, 2.), (2, 3.)];
            numeric(
                child(child(ser, C, "yVal"), C, "numLit"),
                3,
                &y[..if blank { 2 } else { 3 }],
            );
        };
        verify();
        let mut w = checked_load(&p);
        edit_title(&mut w);
        save(&p, &mut w);
        verify();
        let reopened = checked_load(&p);
        let ch = &reopened.sheet(0).charts[0];
        assert_eq!(ch.title, "Edited");
        assert_eq!(ch.series[0].xv, vec![10., 20., 100.]);
    }
}

#[test]
fn mixed_1337_and_multilevel_1222_distinguish_title_only_data_only_and_both() {
    check_series_fields(false);
}

#[test]
fn multilevel_1222_refreshes_leaf_labels_without_dropping_other_levels() {
    check_series_fields(true);
}

fn check_series_fields(levels: bool) {
    let d = tempfile::tempdir().unwrap();
    for (title, data) in [(false, true), (true, false), (true, true)] {
        let p = d
            .path()
            .join(format!("series-{levels}-{title}-{data}.xlsx"));
        let kind = if levels {
            ChartKind::Column
        } else {
            ChartKind::Scatter
        };
        fixture(
            &p,
            kind,
            Series {
                cat_ref: if levels {
                    "Data!$A$2:$B$3".into()
                } else {
                    String::new()
                },
                val_ref: "Data!$C$2:$C$3".into(),
                cats: if levels {
                    vec!["HZ".into(), "SZ".into()]
                } else {
                    vec![]
                },
                xv: if levels { vec![] } else { vec![12., 99.] },
                vals: vec![10., 30.],
                ..Default::default()
            },
        );
        if levels {
            replace(
                &p,
                &chart_part(&p),
                "</c:lvl>",
                r#"</c:lvl><c:lvl><c:pt idx="0"><c:v>East</c:v></c:pt><c:pt idx="1"><c:v>South</c:v></c:pt></c:lvl>"#,
            );
        }
        let inspect = |changed: bool| {
            let raw = xml(&p, &chart_part(&p));
            let parsed = Document::parse(&raw).unwrap();
            let s = series_node(parsed.root_element());
            let y = child(
                child(s, C, if levels { "val" } else { "yVal" }),
                C,
                "numRef",
            );
            assert!(child(y, C, "f").text().unwrap().ends_with("!$C$2:$C$3"));
            numeric(
                child(y, C, "numCache"),
                2,
                &[(0, 10.), (1, if changed { 303. } else { 30. })],
            );
            if levels {
                let cat = child(child(s, C, "cat"), C, "multiLvlStrRef");
                assert!(child(cat, C, "f").text().unwrap().ends_with("!$A$2:$B$3"));
                let cache = child(cat, C, "multiLvlStrCache");
                assert_eq!(attr(child(cache, C, "ptCount"), "val"), Some("2"));
                let lists = cache
                    .children()
                    .filter(|n| n.has_tag_name((C, "lvl")))
                    .map(points)
                    .collect::<Vec<_>>();
                assert_eq!(lists.len(), 2);
                assert_eq!(
                    lists[0],
                    vec![
                        (0, "HZ".to_owned()),
                        (1, if changed { "GZ" } else { "SZ" }.to_owned())
                    ]
                );
                assert_eq!(
                    lists[1],
                    vec![(0, "East".to_owned()), (1, "South".to_owned())]
                );
            } else {
                numeric(
                    child(child(s, C, "xVal"), C, "numLit"),
                    2,
                    &[(0, 12.), (1, 99.)],
                );
            }
        };
        inspect(false);
        let mut w = checked_load(&p);
        if title {
            edit_title(&mut w);
        }
        if data {
            if levels {
                put_text(w.sheet_mut(0), 2, 1, "GZ");
            }
            w.sheet_mut(0).set(2, 2, number(303.));
            w.dirty = true;
        }
        for pass in 1..=2 {
            if pass == 2 {
                w.sheet_mut(0).set(6, 6, number(52.));
                w.dirty = true;
            }
            save(&p, &mut w);
            inspect(data);
            let reopened = checked_load(&p);
            assert_eq!(reopened.sheet(0).charts.len(), 1);
            let ch = &reopened.sheet(0).charts[0];
            assert_eq!(ch.title, if title { "Edited" } else { "Start" });
            assert_eq!(ch.series[0].vals, vec![10., if data { 303. } else { 30. }]);
            if !levels {
                assert_eq!(ch.series[0].xv, vec![12., 99.]);
            }
        }
    }
}

#[test]
fn mixed_1337_literal_categories_and_bubble_sizes_survive_y_refresh() {
    let d = tempfile::tempdir().unwrap();
    for (mode, kind) in [("bar", ChartKind::Column), ("bubble", ChartKind::Bubble)] {
        for (title, data) in [(true, false), (false, true), (true, true)] {
            let p = d.path().join(format!("mixed-{mode}-{title}-{data}.xlsx"));
            fixture(
                &p,
                kind,
                Series {
                    cat_ref: if mode == "bubble" {
                        "Data!$D$2:$D$3".into()
                    } else {
                        String::new()
                    },
                    val_ref: "Data!$C$2:$C$3".into(),
                    cats: vec!["Jan".into(), "Feb".into()],
                    xv: vec![12., 99.],
                    vals: vec![10., 30.],
                    sizes: vec![22., 45.],
                    ..Default::default()
                },
            );
            let check = |cost| {
                let raw = xml(&p, &chart_part(&p));
                let d = Document::parse(&raw).unwrap();
                let ser = series_node(d.root_element());
                let y = child(
                    child(ser, C, if mode == "bubble" { "yVal" } else { "val" }),
                    C,
                    "numRef",
                );
                numeric(child(y, C, "numCache"), 2, &[(0, 10.), (1, cost)]);
                if mode == "bubble" {
                    let x = child(child(ser, C, "xVal"), C, "numRef");
                    numeric(child(x, C, "numCache"), 2, &[(0, 12.), (1, 99.)]);
                    let size = child(child(ser, C, "bubbleSize"), C, "numLit");
                    numeric(size, 2, &[(0, 22.), (1, 45.)]);
                } else {
                    let cat = child(child(ser, C, "cat"), C, "strLit");
                    assert_eq!(
                        points(cat),
                        vec![(0, "Jan".to_owned()), (1, "Feb".to_owned())]
                    );
                }
            };
            check(30.);
            let mut w = checked_load(&p);
            if title {
                edit_title(&mut w);
            }
            if data {
                w.sheet_mut(0).set(2, 2, number(303.));
                w.dirty = true;
            }
            save(&p, &mut w);
            check(if data { 303. } else { 30. });
            let b = checked_load(&p);
            let series = &b.sheet(0).charts[0].series[0];
            if mode == "bubble" {
                assert_eq!(series.sizes, vec![22., 45.]);
                assert_eq!(series.xv, vec![12., 99.]);
            } else {
                assert_eq!(series.cats, ["Jan", "Feb"]);
            }
        }
    }
}
