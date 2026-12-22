//! 数据透视表：从真实文件算、写回、存盘
use sheetcore::pivot::Agg;
use sheetcore::pivot_engine::{compute_table, write_table_styled, PivotTableModel};
use sheetcore::pivot_multi::{AxisField, AxisSort, PivotLayout, PivotSpec2, ShowAs, ValueField};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/qa02_pivot_pdf")
        .join(name)
}

fn out_path(name: &str, ext: &str) -> PathBuf {
    std::env::current_exe()
        .expect("test executable path")
        .parent()
        .expect("test executable directory")
        .join(format!("qa02_pivot_file_{}_{}.{}", name, std::process::id(), ext))
}

fn load() -> Option<sheetcore::model::Workbook> {
    let p = fixture("table.xlsx");
    assert!(p.exists(), "required test fixture is missing: {}", p.display());
    Some(sheetcore::xlsx::load(&p).expect("读入"))
}

fn make_model(wb: &sheetcore::model::Workbook, region: (u32, u32, u32, u32), agg: Agg) -> PivotTableModel {
    let spec = PivotSpec2 {
        source: region,
        rows: vec![AxisField::plain(1)],
        cols: Vec::new(),
        values: vec![ValueField {
            col: 2,
            agg,
            label: Some("金额".into()),
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: Vec::new(),
        layout: PivotLayout {
            sort: AxisSort::Source,
            ..PivotLayout::default()
        },
    };
    PivotTableModel::new(
        "PT".into(),
        wb.sheets[0].name.clone(),
        Some(wb.sheets[0].identity),
        0,
        (0, 6),
        spec,
    )
}

#[test]
fn pivot_by_department() {
    let Some(mut wb) = load() else { return };
    // 表格：A 姓名 / B 部门 / C 金额，5 行数据（合成样本见 scripts/qa02_pivot_pdf.py）
    let region = sheetcore::sort_filter::current_region(wb.sheet(0), 1, 1);
    assert_eq!(region, (0, 0, 5, 2));
    let model = make_model(&wb, region, Agg::Sum);
    let computed = compute_table(wb.sheet(0), &model);
    assert_eq!(computed.grid.headers[0], vec!["部门", "金额"]);
    // 研发 300+200=500，销售 100+400=500，行政 50
    let get = |name: &str| -> Option<f64> {
        computed.grid.rows.iter().find(|r| r[0].display() == name).and_then(|r| {
            if let sheetcore::model::Value::Number(n) = r[1] {
                Some(n)
            } else {
                None
            }
        })
    };
    assert_eq!(get("研发"), Some(500.0));
    assert_eq!(get("销售"), Some(500.0));
    assert_eq!(get("行政"), Some(50.0));
    assert_eq!(computed.grid.rows.len(), 4, "三个部门 + 总计");
    // 总计
    let total = computed.grid.rows.last().unwrap();
    assert_eq!(total[0].display(), "总计");
    assert_eq!(total[1].display(), "1050");

    // 写到 G1 并存盘
    let rect = write_table_styled(&mut wb.sheets[0], &mut wb.styles, (0, 6), &computed, &model);
    assert_eq!(rect, (0, 6, 4, 7), "G1:H5");
    wb.dirty = true;
    let out = out_path("by_department", "xlsx");
    let _ = std::fs::remove_file(&out);
    sheetcore::xlsx::save(&out, &wb).expect("保存");

    // 读回核对
    let back = sheetcore::xlsx::load(&out).expect("重新读入");
    assert_eq!(back.sheet(0).get(0, 6).unwrap().value.display(), "部门");
    let rd_row = (1..=3)
        .find(|&r| back.sheet(0).get(r, 6).map(|c| c.value.display()).as_deref() == Some("研发"))
        .expect("应有研发行");
    assert_eq!(back.sheet(0).get(rd_row, 7).unwrap().value.display(), "500");
    assert_eq!(back.sheet(0).get(4, 6).unwrap().value.display(), "总计");
    assert_eq!(back.sheet(0).get(4, 7).unwrap().value.display(), "1050");
    assert_eq!(back.sheet(0).name, "表格", "工作表名应保持");
    let _ = std::fs::remove_file(&out);
}

#[test]
fn pivot_count_and_average() {
    let Some(wb) = load() else { return };
    let region = (0u32, 0u32, 5u32, 2u32);
    let count = compute_table(wb.sheet(0), &make_model(&wb, region, Agg::Count));
    let rd = count
        .grid
        .rows
        .iter()
        .find(|r| r[0].display() == "研发")
        .unwrap();
    assert_eq!(rd[1].display(), "2", "研发两笔");
    assert_eq!(count.grid.rows.len(), 4, "三个部门 + 总计");
    assert_eq!(count.grid.rows.last().unwrap()[1].display(), "5", "明细共五行");

    let avg = compute_table(wb.sheet(0), &make_model(&wb, region, Agg::Avg));
    let rd = avg.grid.rows.iter().find(|r| r[0].display() == "研发").unwrap();
    assert_eq!(rd[1].display(), "250", "(300+200)/2");
    assert_eq!(avg.grid.rows.last().unwrap()[1].display(), "210", "1050/5");
}
