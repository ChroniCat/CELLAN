use sheetcore::formula::{self, FValue};
use sheetcore::{
    Cell, Value, Workbook, add_fn_prefixes, formula_from_ooxml, normalize_formula, xlsx,
};
use std::io::Read;

use sheetcore::table::Table;

fn eval(s: &str) -> FValue {
    formula::eval_formula(&Workbook::new_blank(), 0, s)
}

#[test]
fn optional_arguments_and_required_arity_are_distinct() {
    for f in [
        "=LAMBDA([x],ISOMITTED(x))()",
        "=LAMBDA(a,[b],[last],ISOMITTED(last))(1)",
        "=LAMBDA(a,[b],ISOMITTED(b))(1,)",
        "=LET(f,LAMBDA(a,[b],ISOMITTED(b)),f(1))",
        "=LAMBDA([x],LAMBDA(ISOMITTED(x)))()()",
    ] {
        assert_eq!(eval(f), FValue::Bool(true), "{f}");
    }
    assert_eq!(eval("=LAMBDA([x],ISOMITTED(x))(NA())"), FValue::Bool(false));
    assert_eq!(eval("=LAMBDA(a,[b],b)(1,7)"), FValue::Number(7.0));
    assert_eq!(eval("=LAMBDA(a,[b],b)(1,NA())").display(), "#N/A");
    for f in [
        "=LAMBDA(a,b,ISOMITTED(b))(1)",
        "=LAMBDA(a,[b],a)()",
        "=LAMBDA([a],b,42)(1,2)",
        "=LAMBDA(a,[A],42)(1)",
        "=LAMBDA([TRUE],42)()",
        "=LAMBDA([A1],42)()",
        "=MAP({1,2},LAMBDA(a,[b],a))",
        "=BYROW({1,2},LAMBDA(a,[b],SUM(a)))",
        "=REDUCE(0,{1,2},LAMBDA(a,b,[z],a+b))",
    ] {
        assert_eq!(eval(f).display(), "#VALUE!", "{f}");
    }
}

#[test]
fn optional_parameters_count_toward_the_253_parameter_limit() {
    for (n, expected) in [(253, "42"), (254, "#VALUE!")] {
        let params = (0..n)
            .map(|i| format!("[p_{i}]"))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(eval(&format!("=LAMBDA({params},42)()")).display(), expected);
    }
}

#[test]
fn optional_declarations_preserve_table_columns_and_callback_bindings() {
    let file = r#"_xlfn.LAMBDA(_xlop.b,IF(_xlfn.ISOMITTED(_xlpm.b),"[b]",Data[b]))"#;
    let display = r#"LAMBDA([b],IF(ISOMITTED(b),"[b]",Data[b]))"#;
    assert_eq!(add_fn_prefixes(display), file);
    assert_eq!(formula_from_ooxml(file), display);
    assert_eq!(normalize_formula(file), display);
    assert_eq!(
        formula_from_ooxml(r#"SUM(_xlop.b,Data[_xlop.b])"#),
        r#"SUM(_xlop.b,Data[_xlop.b])"#
    );
    assert_eq!(
        add_fn_prefixes("_xlop._xlpm.external"),
        "_xlop._xlpm.external"
    );
    let builtin = formula_from_ooxml("_xlfn.LAMBDA(_xlop.SUM,SUM(1,2))");
    assert_eq!(
        eval(&format!("={builtin}(LAMBDA(a,b,999))")),
        FValue::Number(3.0)
    );
    let collision = "_xlfn.LAMBDA(_xlop.SUM,IF(_xlfn.ISOMITTED(_xlpm.SUM),SUM(1,2),_xlpm.SUM(3)))";
    let loaded = formula_from_ooxml(collision);
    assert_eq!(add_fn_prefixes(&loaded), collision);
    assert_eq!(
        normalize_formula(&loaded),
        "LAMBDA([SUM],IF(ISOMITTED(SUM),SUM(1,2),SUM(3)))"
    );
    assert_eq!(eval(&format!("={loaded}()")), FValue::Number(3.0));
    assert_eq!(
        eval(&format!("={loaded}(LAMBDA(x,x*2))")),
        FValue::Number(6.0)
    );

    let mut wb = Workbook::new_blank();
    wb.sheets[0].tables.push(Table {
        name: "Data".into(),
        display: "Data".into(),
        range: (0, 0, 2, 1),
        columns: vec!["b".into(), "f".into()],
        column_ids: vec![1, 2],
        header_row: true,
        ..Default::default()
    });
    wb.sheets[0].set(
        1,
        0,
        Cell {
            formula: None,
            value: Value::Number(7.),
        },
    );
    wb.sheets[0].set(
        1,
        1,
        Cell {
            formula: Some("=LAMBDA([b],IF(ISOMITTED(b),SUM(Data[b]),b))()".into()),
            value: Value::Empty,
        },
    );
    wb.sheets[0].set(
        2,
        1,
        Cell {
            formula: Some("=LAMBDA([SUM],SUM(3)+INDEX(Data[b],1))(LAMBDA(x,x*2))".into()),
            value: Value::Empty,
        },
    );
    formula::recalc_all(&mut wb);
    assert_eq!(wb.sheets[0].get(1, 1).unwrap().value, Value::Number(7.0));
    assert_eq!(wb.sheets[0].get(2, 1).unwrap().value, Value::Number(13.0));
}

#[test]
fn named_and_inline_lambda_survive_fresh_file_and_reopen() {
    let mut wb = Workbook::new_blank();
    let body = "LAMBDA(a,[b],IF(ISOMITTED(b),42,b))";
    wb.names.push(("OptionalFn".into(), None, body.into()));
    for (r, f) in [
        (0, format!("={body}(1)")),
        (1, "=OptionalFn(1,7)".to_owned()),
        (2, "=OptionalFn(1)".to_owned()),
        (3, "=LAMBDA([x],x)()".to_owned()),
        (4, "=LAMBDA([x],TYPE(x))()".to_owned()),
    ] {
        wb.sheets[0].set(
            r,
            0,
            Cell {
                formula: Some(f.into()),
                value: Value::Empty,
            },
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("optional.xlsx");
    for _ in 0..2 {
        formula::recalc_all(&mut wb);
        for (r, want) in [(0, 42.), (1, 7.), (2, 42.), (3, 0.), (4, 1.)] {
            assert_eq!(wb.sheets[0].get(r, 0).unwrap().value, Value::Number(want));
        }
        xlsx::save_atomic(&path, &wb).unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        for part in ["xl/worksheets/sheet1.xml", "xl/workbook.xml"] {
            let mut xml = String::new();
            zip.by_name(part).unwrap().read_to_string(&mut xml).unwrap();
            assert!(
                xml.contains(
                    "_xlfn.LAMBDA(_xlpm.a,_xlop.b,IF(_xlfn.ISOMITTED(_xlpm.b),42,_xlpm.b))"
                ),
                "{part}"
            );
        }
        drop(zip);
        wb = xlsx::load(&path).unwrap();
        assert!(
            wb.sheets[0]
                .get(0, 0)
                .unwrap()
                .formula
                .as_ref()
                .unwrap()
                .contains("[b]")
        );
    }
}
