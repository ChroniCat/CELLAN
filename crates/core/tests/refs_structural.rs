//! 结构性改动后的三处引用：定义名、图表系列、透视表源区域
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::structural::Structural;

#[test]
fn defined_names_shift() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "数据".into();
    wb.names.push(("销售额".into(), None, "数据!$B$2:$B$9".into()));
    wb.names.push(("本表格".into(), Some(0), "$A$1".into()));
    sheetcore::structural::apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 2 });
    assert_eq!(wb.names[0].2, "数据!$B$4:$B$11", "带表名的名称要跟着搬");
    assert!(wb.names_dirty);
}

#[test]
fn chart_series_refs_shift_and_are_written_back() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/qa02_refs_filter/table.xlsx");
    assert!(src.exists(), "required test fixture is missing: {}", src.display());
    let mut wb = sheetcore::xlsx::load(&src).unwrap();
    let name = wb.sheet(0).name.clone();
    let region = sheetcore::sort_filter::current_region(wb.sheet(0), 1, 1);
    let ch = sheetcore::chart_write::chart_from_selection(
        wb.sheet(0),
        &name,
        region,
        "测试",
        sheetcore::charts::ChartKind::Column,
    );
    wb.sheet_mut(0).charts.push(ch.clone());
    let out = std::env::current_exe()
        .expect("test exe")
        .parent()
        .expect("test dir")
        .join(format!("refshift_{}.xlsx", std::process::id()));
    let _ = std::fs::remove_file(&out);
    sheetcore::xlsx::save(&out, &wb).unwrap();
    sheetcore::chart_write::insert_chart(&out, &name, &ch).unwrap();

    // 重新读入（图表带部件路径），插两行，存盘
    let mut wb2 = sheetcore::xlsx::load(&out).unwrap();
    assert!(!wb2.sheet(0).charts.is_empty(), "先要读到图表");
    let before = wb2.sheet(0).charts[0].series[0].val_ref.clone();
    sheetcore::structural::apply_structural_wb(&mut wb2, 0, &Structural::InsertRows { at: 0, n: 2 });
    let after = wb2.sheet(0).charts[0].series[0].val_ref.clone();
    assert_ne!(before, after, "系列引用应被改写: {before} -> {after}");
    assert!(wb2.sheet(0).charts_dirty);
    sheetcore::xlsx::save(&out, &wb2).unwrap();

    // 文件里的 chart 部件也应换成新引用
    let zip = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
    let mut z = zip;
    let mut part = String::new();
    let names: Vec<String> = (0..z.len()).map(|i| z.name_for_index(i).unwrap().unwrap().into_owned()).collect();
    let cp = names.iter().find(|n| n.starts_with("xl/charts/chart")).unwrap().clone();
    use std::io::Read;
    z.by_name(&cp).unwrap().read_to_string(&mut part).unwrap();
    assert!(part.contains(&after), "chart 部件里没有新引用 {after}\n{part}");
    let _ = std::fs::remove_file(&out);
}

#[test]
fn pending_pivot_source_shifts() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "S".into();
    for r in 0..5u32 {
        wb.sheet_mut(0).set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        wb.sheet_mut(0).set(r, 1, Cell { value: Value::Number(1.0), formula: None });
    }
    let spec = sheetcore::pivot_multi::PivotSpec2 {
        source: (0, 0, 4, 1),
        rows: vec![sheetcore::pivot_multi::AxisField::plain(0)],
        cols: Vec::new(),
        values: vec![sheetcore::pivot_multi::ValueField {
            col: 1,
            agg: sheetcore::pivot::Agg::Sum,
            label: None,
            show_as: sheetcore::pivot_multi::ShowAs::Normal,
            base: None,
        }],
        filters: Vec::new(),
        layout: sheetcore::pivot_multi::PivotLayout::default(),
    };
    let mut model = sheetcore::pivot_engine::PivotTableModel::new(
        "P1".into(),
        "S".into(),
        Some(wb.sheets[0].identity),
        0,
        (0, 4),
        spec,
    );
    let computed = sheetcore::pivot_engine::compute_table(wb.sheet(0), &model);
    model.rect = (0, 4, 0, 5);
    model.last_meta = computed.meta;
    wb.pivots.push(model);
    sheetcore::structural::apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 3 });
    assert_eq!(wb.pivots[0].spec.source, (3, 0, 7, 1), "透视表源区域要跟着下移");
    assert_eq!(wb.pivot_shifts.len(), 1, "要给保存留一条记录");
}

#[test]
fn saving_keeps_chart_parts() {
    // 回归：umya 只写它懂的部件，图表曾在「读入→保存」后整份消失
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/qa02_refs_filter/chart.xlsx");
    assert!(src.exists(), "required test fixture is missing: {}", src.display());
    let wb = sheetcore::xlsx::load(&src).unwrap();
    let out = std::env::current_exe()
        .expect("test exe")
        .parent()
        .expect("test dir")
        .join(format!("keepparts_{}.xlsx", std::process::id()));
    let _ = std::fs::remove_file(&out);
    sheetcore::xlsx::save(&out, &wb).unwrap();
    let z = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
    let names: Vec<String> = (0..z.len()).map(|i| z.name_for_index(i).unwrap().unwrap().into_owned()).collect();
    assert!(names.iter().any(|n| n.starts_with("xl/charts/chart")), "图表部件丢了：{names:?}");
    assert!(names.iter().any(|n| n.contains("drawings/_rels")), "drawing 关系丢了");
    // drawing 里的锚点也还在（否则图表有部件但显示不出来）
    let mut z = zip::ZipArchive::new(std::fs::File::open(&out).unwrap()).unwrap();
    let mut drawing = String::new();
    use std::io::Read;
    z.by_name("xl/drawings/drawing1.xml").unwrap().read_to_string(&mut drawing).unwrap();
    assert!(drawing.contains("CellAnchor"), "锚点丢了: {drawing}");
    // 读回来时图表还在（曾经因为 drawing 被写成空壳而丢失）
    let back = sheetcore::xlsx::load(&out).unwrap();
    assert!(
        !back.sheet(0).charts.is_empty(),
        "保存后重开应该还能读到图表"
    );
    let _ = std::fs::remove_file(&out);
}

#[test]
fn foreign_charts_survive_round_trip() {
    // 别人做的图表（openpyxl 两个图）保存后必须还在，且能读回来
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/qa02_refs_filter/chart.xlsx");
    assert!(src.exists(), "required test fixture is missing: {}", src.display());
    let wb = sheetcore::xlsx::load(&src).unwrap();
    let n_before = wb.sheet(0).charts.len();
    assert!(n_before > 0);
    let out = std::env::current_exe()
        .expect("test exe")
        .parent()
        .expect("test dir")
        .join(format!("foreign_{}.xlsx", std::process::id()));
    let _ = std::fs::remove_file(&out);
    sheetcore::xlsx::save(&out, &wb).unwrap();
    let back = sheetcore::xlsx::load(&out).unwrap();
    assert_eq!(back.sheet(0).charts.len(), n_before, "保存后图表数量变了");
    let _ = std::fs::remove_file(&out);
}
