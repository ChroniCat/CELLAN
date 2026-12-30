#![cfg(test)]

use crate::{
    Cell, Sheet, Value, Workbook,
    pivot::{Agg, GroupBy},
    pivot_engine::*,
    pivot_multi::{AxisField, FilterField, PREVIOUS_ITEM, PivotSpec2, ShowAs, ValueField},
    xlsx,
};

fn put(w: &mut Workbook, r: u32, c: u32, value: Value) {
    w.sheets[0].set(
        r,
        c,
        Cell {
            value,
            formula: None,
        },
    );
}

fn fixture(rows: &[&[&str]], fields: &[u32], amount: u32) -> (Workbook, PivotTableModel) {
    let mut w = Workbook::new_blank();
    w.sheets[0].name = "Data".into();
    w.sheets.push(Sheet::new("Report"));
    for (r, row) in rows.iter().enumerate() {
        for (c, v) in row.iter().enumerate() {
            let value = if r == 0 {
                Value::text(*v)
            } else {
                v.parse()
                    .map(Value::Number)
                    .unwrap_or_else(|_| Value::text(*v))
            };
            put(&mut w, r as u32, c as u32, value);
        }
    }
    let spec = PivotSpec2 {
        source: w.sheet(0).used_bounds().unwrap(),
        rows: fields.iter().copied().map(AxisField::plain).collect(),
        cols: vec![],
        filters: vec![],
        layout: Default::default(),
        values: vec![ValueField {
            col: amount,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
    };
    let mut p = PivotTableModel::new(
        "SalesPivot".into(),
        "Data".into(),
        Some(w.sheet(0).identity),
        1,
        (0, 0),
        spec,
    );
    p.ensure_ext_synced();
    p.options.auto_refresh = false;
    p.options.refresh_on_load = false;
    p.options.auto_expand_source = false;
    (w, p)
}

fn compute(w: &Workbook, p: &PivotTableModel) -> ComputedPivot {
    crate::formula::with_date_system(w.date_system, || {
        compute_table_with_styles(w.sheet(0), &w.styles, p)
    })
}

fn render(w: &mut Workbook, mut p: PivotTableModel) {
    p.ensure_ext_synced();
    let mut grid = compute(w, &p);
    grid.check_capacity().unwrap();
    p.rect = write_table_styled(&mut w.sheets[1], &mut w.styles, p.anchor, &grid, &p);
    grid.meta.rect = p.rect;
    p.last_meta = grid.meta;
    p.last_source_rev = w.sheet(0).cell_revision();
    p.modified = true;
    w.pivots = vec![p];
    w.dirty = true;
}

fn reopen(w: &Workbook, suffix: &str) -> Workbook {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("test.{suffix}"));
    xlsx::save_atomic(&path, w).unwrap();
    xlsx::load(&path).unwrap()
}

fn contains(w: &Workbook, p: &PivotTableModel, value: f64) {
    let grid = compute(w, p).grid.rows;
    assert!(
        grid.iter().flatten().any(|v| *v == Value::Number(value)),
        "{value} missing from {grid:?}"
    );
}

fn total(w: &Workbook, p: &PivotTableModel) -> Value {
    compute(w, p)
        .grid
        .rows
        .last()
        .and_then(|r| r.last())
        .cloned()
        .unwrap_or_default()
}

#[test]
fn missing_difference_base_never_changes_to_first_member() {
    for basis in ["B", PREVIOUS_ITEM] {
        let (mut w, mut p) = fixture(
            &[
                &["Region", "Amount"],
                &["A", "10"],
                &["B", "20"],
                &["C", "100"],
            ],
            &[0],
            1,
        );
        p.spec.values[0].show_as = ShowAs::DifferencePrev;
        p.spec.values[0].base = Some((0, basis.into()));
        contains(&w, &p, 80.);
        put(&mut w, 2, 0, Value::text("D"));
        render(&mut w, p);
        let mut u = reopen(&w, "xlsx");
        let q = &u.pivots[0];
        assert_eq!(q.spec.values[0].base, Some((0, basis.into())));
        if basis == "B" {
            let grid = compute(&u, q);
            assert!(
                grid.grid
                    .rows
                    .iter()
                    .flatten()
                    .any(|v| v.display() == "#N/A")
            );
            assert!(
                !grid
                    .grid
                    .rows
                    .iter()
                    .flatten()
                    .any(|v| *v == Value::Number(90.))
            );
        }
        put(&mut u, 2, 0, Value::text("B"));
        contains(&u, &u.pivots[0], 80.);
    }
}

#[test]
fn default_and_explicit_parent_denominators_survive_reopen() {
    for (x, y) in [(10., 30.), (80., 20.)] {
        for base in [None, Some(0), Some(2)] {
            let (mut w, mut p) = fixture(
                &[
                    &["Area", "Store", "Staff", "Amount"],
                    &["East", "A", "Lin", "10"],
                    &["East", "B", "Yan", "30"],
                ],
                &[0, 1, 2],
                3,
            );
            put(&mut w, 1, 3, Value::Number(x));
            put(&mut w, 2, 3, Value::Number(y));
            p.spec.values[0].show_as = ShowAs::PercentOfParent;
            p.spec.values[0].base = base.map(|c| (c, PREVIOUS_ITEM.into()));
            p.options.report_layout = ReportLayout::Tabular;
            let ratios = |w: &Workbook, p: &PivotTableModel| {
                let g = compute(w, p);
                let mut observed = 0;
                for (r, row) in g.grid.rows.iter().enumerate() {
                    let i = g.meta.header_rows as usize + r;
                    if g.meta.row_kinds[i] != PivotRowKind::Detail {
                        continue;
                    }
                    observed += 1;
                    let v = match row.get(2).map(Value::display).as_deref() {
                        Some("Lin") => x,
                        Some("Yan") => y,
                        _ => panic!("unexpected detail {row:?}"),
                    };
                    assert_eq!(
                        row.last(),
                        Some(&Value::Number(if base == Some(2) {
                            1.
                        } else {
                            v / (x + y)
                        })),
                        "basis={base:?} detail={row:?}"
                    );
                }
                assert_eq!(observed, 2);
            };
            ratios(&w, &p);
            render(&mut w, p);
            let u = reopen(&w, "xlsx");
            ratios(&u, &u.pivots[0]);
        }
    }
}

#[test]
fn preserved_format_tracks_the_member_in_each_index_space() {
    for cache in [0, 1] {
        let (mut w, mut p) = fixture(
            &[&["Region", "Amount"], &["East", "100"], &["West", "200"]],
            &[0],
            1,
        );
        use crate::cf::{CfBlock, CfKind, CfOp, CfRule};
        w.sheets[1].cf.blocks.push(CfBlock {
            ranges: vec![(1, 1, 3, 1)],
            rules: vec![CfRule {
                kind: CfKind::CellIs {
                    op: CfOp::Greater,
                    a: "50".into(),
                    b: String::new(),
                    dxf: 0,
                },
                stop: false,
                priority: 2,
            }],
            pivot: true,
        });
        let area = format!(
            r#"<pivotArea cacheIndex="{cache}"><references count="1"><reference field="0" count="1"><x v="0"/></reference></references></pivotArea>"#
        );
        p.preserved_formats_xml = Some(format!(
            r#"<formats count="1"><format action="blank">{area}</format></formats>"#
        ));
        p.preserved_chart_formats_xml = Some(format!(
            r#"<chartFormats count="1"><chartFormat chart="0" format="0">{area}</chartFormat></chartFormats>"#
        ));
        p.preserved_cf_xml = Some(format!(
            r#"<conditionalFormats count="1"><conditionalFormat priority="2"><pivotAreas count="1">{area}</pivotAreas></conditionalFormat></conditionalFormats>"#
        ));
        render(&mut w, p);
        let mut u = reopen(&w, "xlsx");
        for reverse in [true, false] {
            let mut q = u.pivots[0].clone();
            q.options.row_ext[0].sort = FieldSortMode::Manual;
            q.options.row_ext[0].manual_order =
                ["East", "West"].into_iter().map(str::to_owned).collect();
            if reverse {
                q.options.row_ext[0].manual_order.reverse();
            }
            render(&mut u, q);
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("order.xlsx");
            xlsx::save_atomic(&file, &u).unwrap();
            let mut zip = zip::ZipArchive::new(std::fs::File::open(&file).unwrap()).unwrap();
            let part = zip
                .file_names()
                .flatten()
                .find(|n| n.starts_with("xl/pivotTables/pivotTable") && n.ends_with(".xml"))
                .unwrap()
                .into_owned();
            let mut xml = String::new();
            std::io::Read::read_to_string(&mut zip.by_name(&part).unwrap(), &mut xml).unwrap();
            let d = roxmltree::Document::parse(&xml).unwrap();
            for tag in ["format", "chartFormat", "conditionalFormat"] {
                let x = d
                    .descendants()
                    .find(|n| n.has_tag_name(tag))
                    .unwrap_or_else(|| panic!("missing {tag}"))
                    .descendants()
                    .find(|n| n.has_tag_name("x"))
                    .unwrap();
                assert_eq!(
                    x.attribute("v"),
                    Some(if reverse && cache == 0 { "1" } else { "0" }),
                    "{tag}"
                );
            }
            u = xlsx::load(&file).unwrap();
            assert!(
                u.pivots[0]
                    .preserved_formats_xml
                    .as_ref()
                    .unwrap()
                    .contains(r#"<x v="0""#)
            );
        }
    }
}

#[test]
fn missing_page_member_stays_filtered_then_returns() {
    let (mut w, mut p) = fixture(
        &[
            &["Region", "Store", "Amount"],
            &["East", "A", "100"],
            &["West", "B", "60"],
        ],
        &[1],
        2,
    );
    p.spec.filters.push(FilterField {
        col: 0,
        keep: vec!["East".into()],
    });
    assert_eq!(total(&w, &p), Value::Number(100.));
    put(&mut w, 1, 0, Value::text("North"));
    render(&mut w, p);
    let mut u = reopen(&w, "xlsx");
    assert_eq!(compute(&u, &u.pivots[0]).meta.matched_row_count, 0);
    put(&mut u, 1, 0, Value::text("East"));
    assert_eq!(total(&u, &u.pivots[0]), Value::Number(100.));
}

fn dates(w: &mut Workbook) {
    let style = w.styles.intern(crate::style::CellStyle {
        format: "yyyy-mm-dd".into(),
        ..Default::default()
    });
    for r in 1..=3 {
        w.sheets[0].set_style(r, 0, style);
    }
}

#[test]
fn timeline_does_not_expand_a_disjoint_page_selection() {
    for (selected, expected) in [([1, 3], 163.), ([1, 2], 423.)] {
        for before in [true, false] {
            let (mut w, mut p) = fixture(
                &[
                    &["Date", "Store", "Amount"],
                    &["45292", "A", "103"],
                    &["45323", "B", "320"],
                    &["45352", "C", "60"],
                ],
                &[1],
                2,
            );
            dates(&mut w);
            let slicer = PivotSlicerSpec {
                id: 42,
                col: 0,
                timeline: true,
                title: "Date".into(),
                ..Default::default()
            };
            if before {
                p.options.slicers.push(slicer.clone());
            }
            p.spec.filters.push(FilterField {
                col: 0,
                keep: selected
                    .into_iter()
                    .map(|r| source_member_key(w.sheet(0), &w.styles, r, 0, &GroupBy::None))
                    .collect(),
            });
            p.options.page_multiple.insert(0);
            if !before {
                p.options.slicers.push(slicer);
            }
            render(&mut w, p);
            let u = reopen(&w, "xlsx");
            assert!(u.pivots[0].options.slicers.iter().any(|s| s.timeline));
            assert_eq!(total(&u, &u.pivots[0]), Value::Number(expected));
        }
    }
}

#[test]
fn numeric_item_names_need_explicit_reference() {
    for expr in [
        "East*2",
        "Region[East]*2",
        "East*(1+1)",
        "Region[East]*Region[2]",
    ] {
        for v in [Value::Number(2.), Value::text("2")] {
            let (mut w, mut p) = fixture(
                &[&["Region", "Amount"], &["East", "10"], &["West", "100"]],
                &[0],
                1,
            );
            p.options.calc_items.push(("Double".into(), expr.into()));
            if !expr.ends_with("[2]") {
                contains(&w, &p, 20.);
            }
            put(&mut w, 2, 0, v);
            let expected = if expr.ends_with("[2]") { 1000. } else { 20. };
            contains(&w, &p, expected);
            render(&mut w, p);
            let mut u = reopen(&w, "xlsx");
            contains(&u, &u.pivots[0], expected);
            if !expr.ends_with("[2]") {
                put(&mut u, 2, 0, Value::text("West"));
                contains(&u, &u.pivots[0], 20.);
            }
        }
    }
}

#[test]
fn numeric_field_names_are_distinct_from_multipliers() {
    for (expr, expected) in [("Sales*2", 20.), ("Sales*'2'", 70.), ("Sales*[2]", 70.)] {
        let (mut w, mut p) = fixture(&[&["Region", "Sales", "2"], &["East", "10", "7"]], &[0], 1);
        p.options.calc_fields.push(("Double".into(), expr.into()));
        contains(&w, &p, expected);
        render(&mut w, p);
        let u = reopen(&w, "xlsx");
        assert_eq!(
            u.pivots[0].options.calc_fields[0].1,
            if expected == 20. {
                "Sales*2"
            } else {
                "Sales*'2'"
            }
        );
        contains(&u, &u.pivots[0], expected);
    }
}

#[test]
fn stale_report_grid_blocks_detail_until_refresh_in_both_formats() {
    for ext in ["xls", "xlsx"] {
        for (row, amount) in [(1, 100.), (1, 150.), (2, 500.)] {
            let (mut w, mut p) = fixture(
                &[&["Region", "Amount"], &["East", "100"], &["West", "50"]],
                &[0],
                1,
            );
            p.options.row_ext[0].sort = FieldSortMode::ValueDesc(0);
            render(&mut w, p);
            put(&mut w, row, 1, Value::Number(amount));
            let u = reopen(&w, ext);
            let p = &u.pivots[0];
            let r = p.anchor.0 + p.last_meta.header_rows + p.last_meta.page_filter_rows;
            assert_eq!(u.sheet(1).value(r, 1), Value::Number(100.));
            assert_eq!(
                p.last_source_rev == u.sheet(0).cell_revision(),
                amount == 100.,
                "{ext} {amount}"
            );
            assert_eq!(p.last_meta.drill_filter_at(r, 1).is_some(), amount == 100.);
        }
    }
}

fn native_pages(
    january: bool,
    in_place: bool,
    selection: &[(&str, usize)],
) -> (Workbook, PivotTableModel) {
    let (mut w, _) = fixture(
        &[
            &["Date", "Store", "Amount"],
            &["45292", "A", "10"],
            &["45748", "B", "20"],
            &["45749", "C", "8"],
        ],
        &[1],
        2,
    );
    dates(&mut w);
    let dates = if january {
        put(&mut w, 2, 0, Value::Number(45658.));
        put(&mut w, 3, 0, Value::Number(45659.));
        ["2024-01-01", "2025-01-01", "2025-01-02"]
    } else {
        ["2024-01-01", "2025-04-01", "2025-04-02"]
    };
    let raw = dates
        .iter()
        .map(|day| format!(r#"<d v="{day}T00:00:00"/>"#))
        .collect::<String>();
    let mut fields = vec![
        format!(
            r#"<cacheField name="Date"><sharedItems count="3">{raw}</sharedItems></cacheField>"#
        ),
        r#"<cacheField name="Store"/>"#.to_owned(),
        r#"<cacheField name="Amount"/>"#.to_owned(),
    ];
    let mut axes = vec![
        "<pivotField/>".into(),
        r#"<pivotField axis="axisRow"/>"#.into(),
        r#"<pivotField dataField="1"/>"#.into(),
    ];
    let mut pages = String::new();
    for &(by, idx) in selection {
        let labels: &[&str] = match by {
            "years" => &["before", "2024", "2025", "after"],
            "quarters" => &["before", "Q1", "Q2", "Q3", "Q4", "after"],
            "months" => &[
                "before", "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct",
                "Nov", "Dec", "after",
            ],
            _ => &dates,
        };
        let n = labels.len();
        let items = labels
            .iter()
            .map(|s| format!(r#"<s v="{s}"/>"#))
            .collect::<String>();
        let group = format!(
            r#"<fieldGroup base="0"><rangePr groupBy="{by}" startDate="2024-01-01" endDate="2025-12-31"/><groupItems count="{n}">{items}</groupItems></fieldGroup>"#
        );
        let fld = if by == "raw" {
            0
        } else if in_place {
            fields[0] = fields[0].replace("</cacheField>", &format!("{group}</cacheField>"));
            0
        } else {
            fields.push(format!(
                r#"<cacheField name="{by}" databaseField="0">{group}</cacheField>"#
            ));
            axes.push(String::new());
            fields.len() - 1
        };
        let indices = (0..n)
            .map(|i| format!(r#"<item x="{i}"/>"#))
            .collect::<String>();
        axes[fld] = format!(
            r#"<pivotField axis="axisPage"><items count="{n}">{indices}</items></pivotField>"#
        );
        pages.push_str(&format!(r#"<pageField fld="{fld}" item="{idx}"/>"#));
    }
    let cache = format!(
        r#"<pivotCacheDefinition><cacheSource type="worksheet"><worksheetSource sheet="Data" ref="A1:C4"/></cacheSource><cacheFields count="{}">{}</cacheFields></pivotCacheDefinition>"#,
        fields.len(),
        fields.join("")
    );
    let report = format!(
        r#"<pivotTableDefinition name="Report" cacheId="0"><location ref="A5:B9" firstHeaderRow="1" firstDataRow="1" firstDataCol="1" rowPageCount="{}" colPageCount="1"/><pivotFields count="{}">{}</pivotFields><rowFields count="1"><field x="1"/></rowFields><pageFields count="{}">{pages}</pageFields><dataFields count="1"><dataField name="Sum" fld="2"/></dataFields></pivotTableDefinition>"#,
        selection.len(),
        axes.len(),
        axes.join(""),
        selection.len()
    );
    let cache = std::sync::Arc::new(super::parse_cache_def(cache.as_bytes(), &w).unwrap());
    let p = super::parse_pivot_table_xml(
        report.as_bytes(),
        "xl/pivotTables/pivotTable1.xml",
        1,
        &w,
        [[0; 3]; 12],
        &Default::default(),
        |_| Some(cache.clone()),
    )
    .unwrap();
    (w, p)
}

#[test]
fn native_month_page_on_physical_or_derived_axis_matches_all_januaries() {
    for in_place in [true, false] {
        let (mut w, mut p) = native_pages(true, in_place, &[("months", 1)]);
        p.spec.source.2 = 2;
        assert_eq!(total(&w, &p), Value::Number(30.));
        p.spec.source.2 = 3;
        assert_eq!(total(&w, &p), Value::Number(38.));
        render(&mut w, p);
        let u = reopen(&w, "xlsx");
        assert_eq!(total(&u, &u.pivots[0]), Value::Number(38.));
    }
}

#[test]
fn native_intersection_distinguishes_no_match_from_all_and_single_day() {
    for (pages, expected) in [
        (vec![("years", 1), ("quarters", 2)], 0.),
        (vec![("years", 1), ("quarters", 2), ("months", 4)], 0.),
        (vec![("years", 2), ("quarters", 2)], 28.),
        (vec![("years", 2), ("quarters", 2), ("months", 4)], 28.),
        (vec![("raw", 1), ("years", 2)], 20.),
        (vec![("years", 2), ("raw", 2)], 8.),
    ] {
        let (mut w, mut p) = native_pages(false, false, &pages);
        let verify = |w: &Workbook, p: &PivotTableModel| {
            if expected == 0. {
                assert_eq!(compute(w, p).meta.matched_row_count, 0, "{pages:?}");
            } else {
                assert_eq!(total(w, p), Value::Number(expected), "{pages:?}");
            }
        };
        verify(&w, &p);
        if matches!(expected, 20. | 8.) {
            put(&mut w, 4, 0, Value::Number(45750.));
            put(&mut w, 4, 1, Value::text("D"));
            put(&mut w, 4, 2, Value::Number(60.));
            let style = w.styles.intern(crate::style::CellStyle {
                format: "yyyy-mm-dd".into(),
                ..Default::default()
            });
            w.sheets[0].set_style(4, 0, style);
            p.spec.source.2 = 4;
            verify(&w, &p);
        }
        p.anchor = (0, 0);
        p.imported_part = None;
        render(&mut w, p);
        let mut u = reopen(&w, "xlsx");
        verify(&u, &u.pivots[0]);
        if expected == 0. {
            // A new 2024-Q2 record must enter the intersection, but neither
            // the existing 2025-Q2 dates nor a new 2024-Q3 record should.
            let style = u.styles.intern(crate::style::CellStyle {
                format: "yyyy-mm-dd".into(),
                ..Default::default()
            });
            for (r, date) in [(4, "2024-04-01"), (5, "2024-07-01")] {
                let (serial, _) =
                    crate::clipboard_xmlss::iso_to_serial(u.date_system, date).unwrap();
                put(&mut u, r, 0, Value::Number(serial));
                u.sheets[0].set_style(r, 0, style);
                put(&mut u, r, 1, Value::text("D"));
                put(&mut u, r, 2, Value::Number(42.));
            }
            u.pivots[0].spec.source.2 = 5;
            crate::pivot_source::settle(&u.sheets[0], &u.styles, &mut u.pivots[0]);
            assert_eq!(total(&u, &u.pivots[0]), Value::Number(42.), "{pages:?}");
        }
    }
}
