//! 探针：造一份带「真 pivotTable 部件」的工作簿，交给 Excel/WPS 验证能不能当可编辑透视表打开。
//!
//! 用法：`cargo run -p sheetcore --example pivot_excel_probe -- <out.xlsx>`

use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::{compute_table, write_table_styled, PivotTableModel};
use sheetcore::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use sheetcore::{Cell, Value, Workbook, pivot_xml, xlsx};

fn text(s: &str) -> Cell {
    Cell { value: Value::Text(s.into()), formula: None }
}

fn num(v: f64) -> Cell {
    Cell { value: Value::Number(v), formula: None }
}

fn main() {
    let out = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "work/probe/c12/pivot-real.xlsx".into());
    let path = std::path::PathBuf::from(&out);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok();
    }

    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    let s = &mut wb.sheets[0];
    s.set(0, 0, text("地区"));
    s.set(0, 1, text("产品"));
    s.set(0, 2, text("金额"));
    let rows = [
        ("华东", "A", 10.0),
        ("华北", "B", 20.0),
        ("华东", "A", 30.0),
        ("华北", "B", 40.0),
        ("华东", "B", 50.0),
        ("华北", "A", 60.0),
    ];
    for (i, (region, product, amount)) in rows.iter().enumerate() {
        let r = i as u32 + 1;
        s.set(r, 0, text(region));
        s.set(r, 1, text(product));
        s.set(r, 2, num(*amount));
    }

    let spec = PivotSpec2 {
        source: (0, 0, 6, 2),
        rows: vec![AxisField::plain(0)],
        cols: vec![AxisField::plain(1)],
        values: vec![ValueField {
            col: 2,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut model = PivotTableModel::new(
        "数据透视表1".into(),
        "Data".into(),
        Some(wb.sheets[0].identity),
        0,
        (8, 0),
        spec,
    );
    let computed = compute_table(&wb.sheets[0], &model);
    let rect = write_table_styled(&mut wb.sheets[0], &mut wb.styles, (8, 0), &computed, &model);
    model.rect = rect;
    model.last_meta = computed.meta;

    xlsx::save_atomic_with_receipt(&path, &wb)
        .expect("save base")
        .apply_to(&mut wb);
    wb.path = Some(path.clone());

    let id = pivot_xml::attach_model_wb(&path, &wb, &model).expect("attach pivot");
    println!("saved {out} pivot_table_id={id} rect={rect:?}");
}
