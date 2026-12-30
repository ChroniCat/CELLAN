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
            std::fs::copy(&path, std::path::Path::new(&dir).join(format!("1232-{save}-{tail}.xlsx"))).unwrap();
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
    assert!((5..=512).contains(&touched), "header coordinate visits {touched}");
}
