//! 保存时把 `_xlfn.` / `_xlws.` / `_xlpm.` 前缀加回去。
//!
//! 加载时 `normalize_formula` 会剥掉这些前缀，求值表里不带前缀的名字才能命中。
//! 但 OOXML 要求 2010 之后新增的函数在文件里带 `_xlfn.`：少了它，Excel 把
//! `XLOOKUP(...)` 当成未知名称，打开就是 `#NAME?`。umya 写盘不会自动加，
//! 所以任何被整表重写的工作表都会把新函数写坏——这里锁住它。

use sheetcore::{add_fn_prefixes, formula_from_ooxml, normalize_formula, Cell, Value, Workbook};
use std::io::Read;

#[test]
fn local_callbacks_with_builtin_names_roundtrip_their_binding() {
    use sheetcore::formula::{eval_formula, FValue};
    let wb = Workbook::new_blank();
    let composed = "LET(compose,LAMBDA(first,second,LAMBDA(item,first(second(item)))),f,compose(LAMBDA(x,x+1),LAMBDA(x,x*3)),f(4))";
    let composed_file = "_xlfn.LET(_xlpm.compose,_xlfn.LAMBDA(_xlpm.first,_xlpm.second,_xlfn.LAMBDA(_xlpm.item,_xlpm.first(_xlpm.second(_xlpm.item)))),_xlpm.f,_xlpm.compose(_xlfn.LAMBDA(_xlpm.x,_xlpm.x+1),_xlfn.LAMBDA(_xlpm.x,_xlpm.x*3)),_xlpm.f(4))";
    assert_eq!(add_fn_prefixes(composed), composed_file);
    assert_eq!(normalize_formula(composed_file), composed);
    assert_eq!(eval_formula(&wb, 0, composed), FValue::Number(13.0));
    for (file, expected) in [
        ("_xlfn.LAMBDA(_xlpm.second,_xlpm.second(4))(_xlfn.LAMBDA(_xlpm.x,_xlpm.x*3))", 12.0),
        ("_xlfn.LAMBDA(_xlpm.second,SECOND(4))(_xlfn.LAMBDA(_xlpm.x,_xlpm.x*3))", 0.0),
        ("_xlfn.LAMBDA(_xlpm.second,_xlpm.second(4)+SECOND(4))(_xlfn.LAMBDA(_xlpm.x,_xlpm.x*3))", 12.0),
        ("_xlfn.LAMBDA(_xlpm.max,MAX(_xlpm.max,20))(10)", 20.0),
    ] {
        let model = formula_from_ooxml(file);
        assert_eq!(add_fn_prefixes(&model), file);
        assert_eq!(formula_from_ooxml(&model), model);
        assert_eq!(eval_formula(&wb, 0, &model), FValue::Number(expected), "{model}");
    }
    // The callable comes from outside this definition. Its file binding is
    // authoritative even though there is no call site from which to infer it.
    let named = "_xlfn.LAMBDA(_xlpm.second,_xlpm.second(4))";
    let model = formula_from_ooxml(named);
    assert_eq!(add_fn_prefixes(&model), named);
    let mut wb = wb;
    wb.names.push(("ApplyCallback".into(), None, model.into()));
    assert_eq!(eval_formula(&wb, 0, "ApplyCallback(LAMBDA(x,x*3))"), FValue::Number(12.0));
    let builtin = "_xlfn.LAMBDA(_xlpm.second,SECOND(4))";
    let model = formula_from_ooxml(builtin);
    assert_eq!(add_fn_prefixes(&model), builtin);
    wb.names.push(("ApplyBuiltin".into(), None, model.into()));
    assert_eq!(eval_formula(&wb, 0, "ApplyBuiltin(LAMBDA(x,x*3))"), FValue::Number(0.0));

    let escaped_column = "_xlfn.LAMBDA(_xlpm.second,SUM(Table1[a']b])+_xlpm.second(4))(_xlfn.LAMBDA(_xlpm.x,_xlpm.x*3))";
    assert_eq!(add_fn_prefixes(&formula_from_ooxml(escaped_column)), escaped_column);
    let table = "LET(sales,1,SUM(sales[Amount])+sales)";
    assert_eq!(add_fn_prefixes(table), "_xlfn.LET(_xlpm.sales,1,SUM(sales[Amount])+_xlpm.sales)");
    let stored = "=_xlfn.LAMBDA(_xlpm.second,_xlpm.second(4)+SECOND(4))(_xlfn.LAMBDA(_xlpm.x,_xlpm.x*3))";
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(12.0), formula: Some(formula_from_ooxml(stored).into()) });
    let readable = "=LAMBDA(second,second(4)+SECOND(4))(LAMBDA(x,x*3))";
    assert_eq!(eval_formula(&wb, 0, "FORMULATEXT(A1)"), FValue::Text(readable.into()));
    let dir = std::env::temp_dir().join(format!("sheetcore-callback-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bindings.xlsx");
    sheetcore::xlsx::save(&path, &wb).unwrap();
    let back = sheetcore::xlsx::load(&path).unwrap();
    let cell = back.sheets[0].formula_of(0, 0).unwrap();
    assert_eq!(add_fn_prefixes(&cell), stored);
    assert_eq!(eval_formula(&back, 0, &cell), FValue::Number(12.0));
    assert_eq!(eval_formula(&back, 0, "ApplyBuiltin(LAMBDA(x,x*3))"), FValue::Number(0.0));
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_dir(&dir).unwrap();
    let qualified = "_xLfn.LET(_xlpm.x,1,_xlpm.second!A1+_xlpm.sales[Amount]+_xlpm.x)";
    assert_eq!(formula_from_ooxml(qualified), "LET(x,1,_xlpm.second!A1+_xlpm.sales[Amount]+x)");

}

#[test]
fn callback_arguments_can_come_from_conditional_expressions_and_aliases() {
    let wb = Workbook::new_blank();
    for (expr, want_local, value) in [
        ("LET(f,LAMBDA(second,second(4)),f(IF(TRUE,LAMBDA(x,x*3),LAMBDA(y,y))))", true, 12.0),
        ("LET(triple,LAMBDA(x,x*3),alias,triple,f,LAMBDA(second,second(4)),f(alias))", true, 12.0),
        ("LET(second,IF(TRUE,LAMBDA(x,x*3),1),second(4))", true, 12.0),
        ("LET(second,LAMBDA(x,x+1)(4),SECOND(4))", false, 0.0),
    ] {
        let encoded = add_fn_prefixes(expr);
        assert_eq!(encoded.to_ascii_lowercase().contains("_xlpm.second(4)"), want_local, "{encoded}");
        let model = formula_from_ooxml(&encoded);
        assert_eq!(add_fn_prefixes(&model), encoded);
        assert_eq!(sheetcore::formula::eval_formula(&wb, 0, &model),
            sheetcore::formula::FValue::Number(value), "{encoded}");
    }
}

#[test]
fn new_functions_get_their_file_prefixes_back() {
    let cases = [
        ("XLOOKUP(A1,B1:B9,C1:C9)", "_xlfn.XLOOKUP(A1,B1:B9,C1:C9)"),
        ("FILTER(A1:A9,B1:B9>0)", "_xlfn._xlws.FILTER(A1:A9,B1:B9>0)"),
        ("SORT(A1:A9)", "_xlfn._xlws.SORT(A1:A9)"),
        ("IFERROR(TEXTJOIN(\",\",TRUE,A1:A3),\"\")", "IFERROR(_xlfn.TEXTJOIN(\",\",TRUE,A1:A3),\"\")"),
        ("SUM(A1:A3)+IFS(A1>0,1,TRUE,2)", "SUM(A1:A3)+_xlfn.IFS(A1>0,1,TRUE,2)"),
        ("STDEV.S(A1:A9)", "_xlfn.STDEV.S(A1:A9)"),
        ("LET(x,A1*2,y,x+1,x*y)", "_xlfn.LET(_xlpm.x,A1*2,_xlpm.y,_xlpm.x+1,_xlpm.x*_xlpm.y)"),
        (
            "LET(f,LAMBDA(v,v*2),f(3))",
            "_xlfn.LET(_xlpm.f,_xlfn.LAMBDA(_xlpm.v,_xlpm.v*2),_xlpm.f(3))",
        ),
        // 老函数、引号里的文字、表名、结构化引用列名都不动
        ("VLOOKUP(A1,B1:C9,2,0)", "VLOOKUP(A1,B1:C9,2,0)"),
        ("\"XLOOKUP(1)\"&A1", "\"XLOOKUP(1)\"&A1"),
        ("'XLOOKUP'!A1+SUM(Sales[UNIQUE])", "'XLOOKUP'!A1+SUM(Sales[UNIQUE])"),
    ];
    for (model, file) in cases {
        assert_eq!(add_fn_prefixes(model), file, "保存形式：{model}");
        // 往返：文件形式读回来要还原成模型形式
        assert_eq!(normalize_formula(file), model, "读回形式：{file}");
    }
    // 只看保存形式的情况（整列引用在加载时会被展开成带行号的区域，不做逐字往返）
    for (model, file) in [
        // 已带前缀的不重复加
        ("_xlfn.XLOOKUP(1,A1:A2,B1:B2)", "_xlfn.XLOOKUP(1,A1:A2,B1:B2)"),
        ("VLOOKUP(A1,B:C,2,0)", "VLOOKUP(A1,B:C,2,0)"),
        // 名为 x 的参数不能误伤 X 列整列引用
        ("LET(x,1,SUM(x:x)+x)", "_xlfn.LET(_xlpm.x,1,SUM(x:x)+_xlpm.x)"),
    ] {
        assert_eq!(add_fn_prefixes(model), file, "保存形式：{model}");
    }
}

#[test]
fn a_local_reducer_name_only_applies_within_its_let_binding() {
    let formula = "LET(SUM,LAMBDA(x,x),GROUPBY(A1:A2,B1:B2,SUM))+GROUPBY(C1:C2,D1:D2,SUM)";
    let expected = "_xlfn.LET(_xlpm.SUM,_xlfn.LAMBDA(_xlpm.x,_xlpm.x),_xlfn.GROUPBY(A1:A2,B1:B2,_xlpm.SUM))+_xlfn.GROUPBY(C1:C2,D1:D2,_xleta.SUM)";
    assert_eq!(add_fn_prefixes(formula), expected);
    assert_eq!(add_fn_prefixes("LET(SUM,SUM(1,2),SUM)+SUM(3)"),
               "_xlfn.LET(_xlpm.SUM,SUM(1,2),_xlpm.SUM)+SUM(3)");
}

#[test]
fn saved_reducers_keep_workbook_local_and_builtin_bindings_distinct() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reducers.xlsx");
    let mut wb = Workbook::new_blank();
    wb.names.push(("SUM".into(), None, "LAMBDA(v,731)".into()));
    let formulas = [
        ("=INDEX(GROUPBY({1;1},{3;4},SUM,0,0),1,2)", 731.0),
        ("=INDEX(GROUPBY({1;1},{3;4},_xleta.SUM,0,0),1,2)", 7.0),
        ("=LET(SUM,LAMBDA(v,739),INDEX(GROUPBY({1;1},{3;4},SUM,0,0),1,2))", 739.0),
    ];
    for (row, (formula, _)) in formulas.iter().enumerate() {
        wb.sheets[0].set(row as u32, 0, Cell { value: Value::Empty, formula: Some((*formula).into()) });
    }
    sheetcore::formula::recalc_all_force(&mut wb);
    sheetcore::xlsx::save(&path, &wb).unwrap();
    let xml = String::from_utf8(sheetcore::xlsx::read_part(&path, "xl/worksheets/sheet1.xml").unwrap()).unwrap();
    for binding in ["SUM", "_xleta.SUM", "_xlpm.SUM"] {
        assert!(xml.contains(&format!("{{3;4}},{binding},0,0)")), "{binding}: {xml}");
    }
    let mut loaded = sheetcore::xlsx::load(&path).unwrap();
    sheetcore::formula::recalc_all_force(&mut loaded);
    for (row, (_, expected)) in formulas.iter().enumerate() {
        assert_eq!(loaded.sheets[0].value(row as u32, 0), Value::Number(*expected));
    }
}

#[test]
fn raw_workbook_names_do_not_capture_same_named_local_bindings() {
    use sheetcore::formula::{eval_formula, ErrKind, FValue};
    let mut wb = Workbook::new_blank();
    wb.names.push(("NamedN".into(), None, "731".into()));
    for (file, expected) in [
        ("_xlfn.LET(_xlpm.NamedN,739,NamedN)", FValue::Number(731.0)),
        ("_xlfn.LET(_xlpm.NamedN,739,_xlpm.NamedN)", FValue::Number(739.0)),
        ("_xlfn.LET(_xlpm.NamedN,739,_xlpm.NamedN)+_xlpm.NamedN", FValue::Error(ErrKind::Name)),
        ("_xlpm.NamedN", FValue::Error(ErrKind::Name)),
    ] {
        let model = formula_from_ooxml(file);
        assert_eq!(eval_formula(&wb, 0, &model), expected, "{file}");
        assert_eq!(add_fn_prefixes(&model), file);
    }
}

#[test]
fn prefix_table_is_sorted_for_binary_search() {
    // add_fn_prefixes 用二分查找；名单乱序会让部分函数漏加前缀
    let probe = ["ACOT", "BINOM.DIST.RANGE", "CONCAT", "FORECAST.ETS.STAT", "T.DIST.2T", "Z.TEST"];
    for name in probe {
        assert!(
            add_fn_prefixes(&format!("{name}(1)")).starts_with("_xlfn."),
            "{name} 应带 _xlfn. 前缀"
        );
    }
}

#[test]
fn saved_sheet_keeps_new_functions_readable_by_excel() {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    for r in 0..3u32 {
        sh.set(r, 0, Cell { value: Value::Number(r as f64 + 1.0), formula: None });
        sh.set(r, 1, Cell { value: Value::Text(format!("k{r}").into()), formula: None });
    }
    let formulas = [
        "=XLOOKUP(2,A1:A3,B1:B3)",
        "=TEXTJOIN(\",\",TRUE,B1:B3)",
        "=LET(x,A1*10,x+1)",
        "=IFS(A1>5,\"big\",TRUE,\"small\")",
    ];
    for (i, f) in formulas.iter().enumerate() {
        sh.set(i as u32, 4, Cell { value: Value::Empty, formula: Some((*f).into()) });
    }
    wb.dirty = true;

    let dir = std::env::temp_dir().join(format!("sheetcore-xlfn-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("xlfn.xlsx");
    sheetcore::xlsx::save(&path, &wb).expect("save");

    let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
    let mut xml = String::new();
    zip.by_name("xl/worksheets/sheet1.xml").unwrap().read_to_string(&mut xml).unwrap();
    for needle in ["_xlfn.XLOOKUP(", "_xlfn.TEXTJOIN(", "_xlfn.LET(_xlpm.x,", "_xlfn.IFS("] {
        assert!(xml.contains(needle), "工作表 XML 缺少 {needle}：{xml}");
    }

    let back = sheetcore::xlsx::load(&path).expect("reload");
    let got: Vec<String> = (0..formulas.len() as u32)
        .map(|r| back.sheets[0].get(r, 4).and_then(|c| c.formula.clone()).unwrap_or_default().to_string())
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    for (want, got) in formulas.iter().zip(&got) {
        assert_eq!(got, want, "读回的公式应还原成不带前缀的模型形式");
    }
}
