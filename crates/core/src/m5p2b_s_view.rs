#![cfg(test)]
use crate::{
    m5p2b_s_work as work,
    model::{Cell, Sheet, Value, Workbook},
    pivot::Agg,
    pivot_engine::*,
    pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField},
    xlsx,
};

fn set(s: &mut Sheet, r: u32, c: u32, value: Value) {
    s.set(
        r,
        c,
        Cell {
            value,
            formula: None,
        },
    )
}
fn report() -> Workbook {
    let mut w = Workbook::new_blank();
    w.sheets[0].name = "Data".into();
    w.sheets.push(Sheet::new("Report"));
    w
}
fn model(w: &Workbook, axes: &[u32], amount: u32) -> PivotTableModel {
    let source = w.sheet(0);
    let spec = PivotSpec2 {
        source: source.used_bounds().unwrap(),
        rows: axes.iter().map(|&c| AxisField::plain(c)).collect(),
        cols: vec![],
        values: vec![ValueField {
            col: amount,
            agg: Agg::Sum,
            show_as: ShowAs::Normal,
            label: None,
            base: None,
        }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut p = PivotTableModel::new(
        "Sales".into(),
        source.name.clone(),
        Some(source.identity),
        1,
        (0, 0),
        spec,
    );
    p.options.auto_refresh = false;
    p.options.auto_expand_source = false;
    p.modified = true;
    p.ensure_ext_synced();
    p
}

#[test]
fn m5p2b_s_1229_sparse_rank_visits_only_valid_group_members() {
    for n in [64u32, 256] {
        let mut w = report();
        let sh = w.sheet_mut(0);
        for (i, title) in ["Account", "Reference", "Amount"].into_iter().enumerate() {
            set(sh, 0, i as u32, Value::text(title));
        }
        for r in 1..=n {
            set(sh, r, 0, Value::text(format!("a{r}")));
            set(sh, r, 1, Value::text(format!("b{r}")));
            set(sh, r, 2, Value::Number(r as f64));
        }
        for axis in [1, 0] {
            for mode in [ShowAs::RankDesc, ShowAs::RankAsc] {
                let mut p = model(&w, &[0, 1], 2);
                p.options.subtotal_pos = SubtotalPos::Off;
                p.spec.values[0].show_as = mode;
                p.spec.values[0].base = Some((axis, crate::pivot_multi::PREVIOUS_ITEM.into()));
                work::take();
                let cp = compute_table_with_styles(w.sheet(0), &w.styles, &p);
                let slots = work::take();
                eprintln!("rows={n}, axis={axis}, mode={mode:?}, slots={slots}");
                let ranks = cp
                    .grid
                    .rows
                    .iter()
                    .filter(|r| r.last() == Some(&Value::Number(1.)))
                    .count();
                assert_eq!(ranks, n as usize);
                assert!(
                    (n as usize..=n as usize * 8).contains(&slots),
                    "rows {n}, base {axis}, visited {slots}"
                );
            }
        }
    }
}

#[test]
fn m5p2b_s_1232_streamed_pivot_cache_preserves_internal_blank_rows_and_record_count() {
    let dir = tempfile::tempdir().unwrap();
    let mut samples = Vec::new();
    for (save, tail) in [(false, true), (true, false), (true, true)] {
        let mut w = report();
        let n = 1024;
        let width = 48;
        let sh = w.sheet_mut(0);
        set(sh, 0, 0, Value::text("Amount"));
        for c in 1..width {
            set(sh, 0, c, Value::text(format!("f{c}")));
        }
        set(sh, 1, 0, Value::Number(7.));
        if tail {
            set(sh, n, 0, Value::Number(9.));
        }
        let mut p = model(&w, &[], 0);
        p.options.save_data = save;
        p.spec.source = (0, 0, n, width - 1);
        let mut cp = compute_table_with_styles(w.sheet(0), &w.styles, &p);
        p.rect = write_table_styled(&mut w.sheets[1], &mut w.styles, p.anchor, &cp, &p);
        cp.meta.rect = p.rect;
        p.last_meta = cp.meta;
        p.last_source_rev = w.sheet(0).cell_revision();
        w.pivots.push(p);
        let path = dir.path().join(format!("save-{save}-tail-{tail}.xlsx"));
        work::take();
        xlsx::save_atomic(&path, &w).unwrap();
        let held = work::take();
        samples.push((save, tail, held));
        eprintln!("save_data={save}, tail={tail}, held={held}");
        if let Some(dir) = std::env::var_os("CELLAN_VIEW_SAMPLES") {
            std::fs::copy(
                &path,
                std::path::Path::new(&dir).join(format!("1232-{save}-{tail}.xlsx")),
            )
            .unwrap();
        }
        let disk = xlsx::load(&path).unwrap();
        let repeated = dir.path().join(format!("second-{save}-{tail}.xlsx"));
        xlsx::save_atomic(&repeated, &disk).unwrap();
        let reopened = xlsx::load(&repeated).unwrap();
        assert_eq!(reopened.sheet(1).value(1, 0), disk.sheet(1).value(1, 0));
        assert_eq!(
            disk.sheet(1).value(1, 0),
            Value::Number(if tail { 16. } else { 7. })
        );
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let name = "xl/pivotCache/pivotCacheRecords1.xml";
        if !save {
            assert!(!zip.file_names().any(|f| f.unwrap() == name));
            continue;
        }
        let mut xml = String::new();
        std::io::Read::read_to_string(&mut zip.by_name(name).unwrap(), &mut xml).unwrap();
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let root = doc.root_element();
        let rows = root
            .children()
            .filter(|x| x.is_element())
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), if tail { n as usize } else { 1 });
        assert_eq!(
            root.attribute("count").unwrap().parse::<usize>().unwrap(),
            rows.len()
        );
        for row in &rows {
            assert_eq!(
                row.children().filter(|x| x.is_element()).count(),
                width as usize
            );
        }
        if tail {
            assert!(
                rows[1]
                    .children()
                    .find(|x| x.is_element())
                    .unwrap()
                    .has_tag_name("m")
            );
        }
    }
    // Exclusive record buffers only. ZIP size and process memory are distinct metrics.
    assert_eq!(samples[0].2, 0);
    assert!(samples[2].2 > 0);
    assert!(
        samples[2].2 <= 128 * 1024,
        "retained record bytes {samples:?}"
    );
}

#[test]
fn m5p2b_s_1467_payslip_large_header_scans_only_values_and_merge_runs() {
    let mut w = Workbook::new_blank();
    let s = w.sheet_mut(0);
    for (row, col, label) in [
        (0, 0, "姓名"),
        (0, 1, "收入"),
        (1, 1, "津贴"),
        (1, 2, "奖金"),
        (511, 0, "编号"),
        (512, 0, "甲"),
    ] {
        set(s, row, col, Value::text(label));
    }
    s.merges.merge_range(0, 1, 0, 2);
    set(s, 512, 127, Value::Number(99.));
    let layout = crate::payslip::detect_layout(w.sheet(0), &w.styles, w.date_system, (0, 0))
        .unwrap()
        .with_header_rows(0, 511);
    assert_eq!(layout.cols, (0, 127));
    work::take();
    let cols = crate::payslip::columns(w.sheet(0), &w.styles, w.date_system, &layout);
    let touched = work::take();
    eprintln!("header visits={touched}");
    let actual = cols
        .iter()
        .map(|c| (c.col, c.title.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        actual,
        vec![
            (0, "姓名 / 编号"),
            (1, "收入 / 津贴"),
            (2, "收入 / 奖金"),
            (127, "")
        ]
    );
    assert!(
        (5..=512).contains(&touched),
        "header coordinate visits {touched}"
    );
}

#[test]
fn m5p2b_s_1266_no_grid_finds_two_pages_without_testing_every_intersection() {
    let mut w = Workbook::new_blank();
    let sh = w.sheet_mut(0);
    set(sh, 0, 0, Value::text("start"));
    set(sh, 1999, 199, Value::text("end"));
    sh.page.fit_to_page = false;
    sh.page.scale = 400;
    sh.page.gridlines = false;
    sh.page.headings = false;
    for over in [true, false] {
        sh.page.page_order_over_then_down = over;
        work::take();
        let layout = crate::print::paginate(sh, &sh.page);
        let checked = work::take();
        eprintln!("over={over}, checked={checked}");
        assert_eq!(layout.total_pages(), 2);
        assert!(
            (2..=8).contains(&checked),
            "sparse preview tested {checked} page intersections"
        );
    }
}

#[test]
fn m5p2b_s_1266_preview_order_and_scale_match_materialized_regions() {
    let mut w = Workbook::new_blank();
    let sh = w.sheet_mut(0);
    set(sh, 0, 0, Value::text("start"));
    set(sh, 1999, 199, Value::text("end"));
    sh.page.fit_to_page = false;
    sh.page.scale = 400;
    let areas = [
        (0, 0, 0, 0),
        (0, 0, 1999, 199),
        (1, 1, 3, 2),
        (0, 0, 1999, 199),
        (1999, 199, 1999, 199),
    ];
    for over in [false, true] {
        sh.page.page_order_over_then_down = over;
        let regular = crate::print::paginate_regions(sh, &sh.page, &areas);
        let compact = crate::print::paginate_preview_regions(sh, &sh.page, &areas);
        eprintln!(
            "over={over}, pages={}, full={} bytes, preview={} bytes",
            regular.total_pages(),
            regular.span_storage_bytes(),
            compact.span_storage_bytes()
        );
        assert_eq!(regular.total_pages(), compact.total_pages());
        assert!(compact.span_storage_bytes() * 8 < regular.span_storage_bytes());
        for (i, span) in regular.pages.iter().enumerate() {
            assert_eq!(compact.body_page(i).as_ref(), Some(span));
            assert_eq!(compact.page_scale(i), regular.page_scale(i));
        }
        assert!(compact.body_page(regular.pages.len()).is_none());
    }
}

#[test]
fn m5p2b_s_1232_streamed_dense_records_match_direct_and_staged_packages() {
    let dir = tempfile::tempdir().unwrap();
    let mut wb = report();
    let s = wb.sheet_mut(0);
    set(s, 0, 0, Value::text("Region"));
    set(s, 0, 1, Value::text("Amount"));
    for r in 1..=511 {
        if r != 256 {
            set(
                s,
                r,
                0,
                Value::text(if r % 2 == 0 { "west" } else { "east" }),
            );
            set(s, r, 1, Value::Number(r as f64 + 0.125));
        }
    }
    let mut p = model(&wb, &[0], 1);
    p.options.save_data = true;
    let mut cp = compute_table_with_styles(wb.sheet(0), &wb.styles, &p);
    p.rect = write_table_styled(&mut wb.sheets[1], &mut wb.styles, p.anchor, &cp, &p);
    cp.meta.rect = p.rect;
    p.last_meta = cp.meta;
    let (_, records, _) =
        crate::pivot_parts2::build_model_wb(&wb, &p, 1, "Sales", "sheetcore").unwrap();
    let doc = roxmltree::Document::parse(&records).unwrap();
    let rows: Vec<_> = doc
        .root_element()
        .children()
        .filter(|x| x.is_element())
        .collect();
    assert_eq!(rows.len(), 511);
    assert_eq!(
        rows[0].last_element_child().unwrap().attribute("v"),
        Some("1.125")
    );
    assert!(rows[255].last_element_child().unwrap().has_tag_name("m"));
    assert_eq!(
        rows[510].last_element_child().unwrap().attribute("v"),
        Some("511.125")
    );
    for staged in [false, true] {
        let path = dir.path().join(format!("attach-{staged}.xlsx"));
        xlsx::save_atomic(&path, &wb).unwrap();
        if staged {
            crate::patch::begin_stage_for(&path);
        }
        let id = crate::pivot_xml::attach_model_wb(&path, &wb, &p).unwrap();
        let name = format!("xl/pivotCache/pivotCacheRecords{id}.xml");
        if staged {
            assert!(crate::patch::stage_has_part(&path, &name));
            assert_eq!(
                crate::patch::stage_read_head(&path, &name, 321).unwrap(),
                &records.as_bytes()[..321]
            );
            assert_eq!(
                crate::patch::staged_at(&path, &name).unwrap().unwrap(),
                records.as_bytes()
            );
            crate::patch::commit_stage(&path).unwrap();
        }
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let mut xml = String::new();
        std::io::Read::read_to_string(&mut zip.by_name(&name).unwrap(), &mut xml).unwrap();
        assert_eq!(records, xml);
    }
}

#[test]
fn m5p2b_s_1266_sparse_preview_skips_empty_intersections_around_ranges() {
    let mut w = Workbook::new_blank();
    let sh = w.sheet_mut(0);
    set(sh, 0, 0, Value::text("start"));
    set(sh, 99_999, 1199, Value::text("end"));
    sh.page.fit_to_page = false;
    sh.page.scale = 400;
    sh.page.gridlines = false;
    sh.page.headings = false;
    sh.merges.merge_range(0, 0, 0, 1);
    work::take();
    let first = crate::print::paginate_preview_regions(sh, &sh.page, &[]);
    let checked = work::take();
    eprintln!(
        "sparse with title: pages={}, inspected={checked}",
        first.total_pages()
    );
    assert_eq!(first.total_pages(), 2);
    assert_eq!(checked, 2);

    let mut reduced = Workbook::new_blank();
    let sh = reduced.sheet_mut(0);
    set(sh, 0, 0, Value::text("start"));
    set(sh, 1999, 199, Value::text("end"));
    sh.page.fit_to_page = false;
    sh.page.scale = 400;
    sh.page.gridlines = false;
    sh.page.headings = false;
    sh.merges.merge_range(0, 0, 0, 1);
    sh.hidden_rows_user.insert(51);
    sh.hidden_cols.insert(16);
    sh.merges.merge_range(49, 12, 89, 21);
    sh.cf.blocks.push(crate::cf::CfBlock {
        ranges: vec![(32, 4, 48, 9)],
        rules: vec![],
        pivot: false,
    });
    sh.row_styles.insert(556, 1);
    for over in [true, false] {
        sh.page.page_order_over_then_down = over;
        work::take();
        let layout = crate::print::paginate_preview_regions(sh, &sh.page, &[]);
        let checked = work::take();
        assert_eq!(layout.total_pages(), checked);
        assert!((100..180).contains(&checked));
        eprintln!("sparse with ranges: over={over}, inspected={checked}");
        let mut grid = sh.page.clone();
        grid.gridlines = true;
        let grid = crate::print::paginate_preview_regions(sh, &grid, &[]);
        let expected: Vec<_> = (0..grid.total_pages())
            .filter_map(|i| grid.body_page(i))
            .filter(|page| {
                let (r0, r1) = page.rows;
                let (c0, c1) = page.cols;
                (r0 == 0 && c0 <= 1)
                    || (r1 == 1999 && c1 == 199)
                    || (r0 <= 89 && r1 >= 49 && c0 <= 21 && c1 >= 12)
                    || (r0 <= 48 && r1 >= 32 && c0 <= 9 && c1 >= 4)
                    || (r0..=r1).contains(&556)
            })
            .collect();
        assert_eq!(layout.pages, expected);
    }
}
