#![cfg(test)]
use crate::{
    model::{Cell, Sheet, Value, Workbook},
    xlsx,
};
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
fn fill(sh: &mut Sheet, rows: &[&[&str]]) {
    for (r, row) in rows.iter().enumerate() {
        for (c, s) in row.iter().enumerate() {
            let (r, c) = (r as u32, c as u32);
            if !s.is_empty() {
                if let Ok(n) = s.parse() {
                    val(sh, r, c, n)
                } else {
                    text(sh, r, c, s)
                }
            }
        }
    }
}
pub(crate) fn form(sh: &mut Sheet, r: u32, c: u32, s: &str) {
    sh.set(
        r,
        c,
        Cell {
            value: Value::Empty,
            formula: Some(s.into()),
        },
    );
}
pub(crate) fn recalc(w: &mut Workbook) {
    crate::formula::recalc_all_force(w);
}
fn one(rows: &[&[&str]]) -> Workbook {
    let mut w = Workbook::new_blank();
    w.sheets[0].name = "明细".into();
    fill(&mut w.sheets[0], rows);
    w
}
use crate::{
    pivot::Agg,
    pivot_engine::*,
    pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField},
};
fn report(rows: &[&[&str]]) -> Workbook {
    let mut w = one(rows);
    w.sheet_mut(0).name = "Data".into();
    w.sheets.push(Sheet::new("Report"));
    w
}
pub(crate) fn standard() -> Workbook {
    report(&[
        &["Region", "Item", "Amount"],
        &["East", "Pen", "100"],
        &["West", "Pen", "200"],
    ])
}
fn valfield(col: u32) -> ValueField {
    ValueField {
        col,
        agg: Agg::Sum,
        show_as: ShowAs::Normal,
        label: None,
        base: None,
    }
}
fn fields(cols: &[u32]) -> Vec<AxisField> {
    cols.iter().map(|&c| AxisField::plain(c)).collect()
}
pub(crate) fn model(w: &Workbook, name: &str, rows: &[u32], cols: &[u32], values: &[u32]) -> PivotTableModel {
    let src = w.sheet(0);
    let mut p = PivotTableModel::new(
        name.into(),
        src.name.clone(),
        Some(src.identity),
        1,
        (0, 0),
        PivotSpec2 {
            source: src.used_bounds().unwrap(),
            rows: fields(rows),
            cols: fields(cols),
            values: values.iter().copied().map(valfield).collect(),
            filters: vec![],
            layout: PivotLayout::default(),
        },
    );
    p.ensure_ext_synced();
    p.modified = true;
    p.options.auto_refresh = false;
    p.options.auto_expand_source = false;
    p
}
fn calc(w: &Workbook, p: &PivotTableModel) -> ComputedPivot {
    crate::formula::with_date_system(w.date_system, || {
        compute_table_with_styles(w.sheet(0), &w.styles, p)
    })
}
pub(crate) fn fill_model(w: &mut Workbook, p: &mut PivotTableModel) {
    p.ensure_ext_synced();
    let mut cp = calc(w, p);
    p.rect = write_table_styled(&mut w.sheets[p.target_sheet], &mut w.styles, p.anchor, &cp, p);
    cp.meta.rect = p.rect;
    p.last_meta = cp.meta;
    p.last_source_rev = w.sheet(0).cell_revision();
    p.modified = true;
}
pub(crate) fn add(w: &mut Workbook, mut p: PivotTableModel) {
    fill_model(w, &mut p);
    w.pivots.push(p);
}
pub(crate) fn grid() -> Workbook {
    report(&[
        &["Region", "Store", "Sales", "Units"],
        &["East", "A", "100", "-1"],
        &["East", "B", "205", "2"],
        &["West", "C", "320", "3"],
    ])
}
pub(crate) fn reload(w: &Workbook, sample: Option<&str>) -> Workbook {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("report.xlsx");
    xlsx::save_atomic(&p, w).unwrap();
    if let (Some(key), Some(batch)) = (sample, std::env::var_os("CELLAN_SYNC_PIVOT_SAMPLES")) {
        use std::fs;
        let batch = batch.to_str().unwrap();
        assert!(batch.len() == 12 && batch.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f')));
        assert!(key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
        let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap();
        let target = workspace.canonicalize().unwrap().join("target");
        assert!(
            std::env::current_exe()
                .unwrap()
                .canonicalize()
                .unwrap()
                .starts_with(&target)
        );
        let mut folder = target;
        for part in ["pivot-samples", batch] {
            folder.push(part);
            if let Err(err) = fs::create_dir(&folder) {
                assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
            }
            assert_eq!(folder.canonicalize().unwrap(), folder);
        }
        let mut src = fs::File::open(&p).unwrap();
        let mut dst = fs::File::create_new(folder.join(format!("{key}.xlsx"))).unwrap();
        assert_eq!(
            std::io::copy(&mut src, &mut dst).unwrap(),
            src.metadata().unwrap().len()
        );
        dst.sync_all().unwrap();
    }
    xlsx::load(&p).unwrap()
}
