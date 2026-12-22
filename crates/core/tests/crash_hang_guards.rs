//! 极端输入不得让进程崩溃或长时间无响应：公式栈深、大参数循环、下拉排序、迭代次数。
use sheetcore::dv::{DataValidation, DvKind, list_items_wb};
use sheetcore::formula::{FValue, parse, recalc_all_force, set_formula};
use sheetcore::{Cell, Value, Workbook};
use std::time::{Duration, Instant};

fn eval(formula: &str) -> Value {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::Empty, formula: Some(formula.into()) });
    recalc_all_force(&mut wb);
    wb.sheets[0].value(0, 0)
}

fn number(formula: &str) -> f64 {
    match eval(formula) {
        Value::Number(n) => n,
        other => panic!("{:.80} -> {other:?}", formula),
    }
}

fn assert_close(formula: &str, expected: f64, relative: f64) {
    let got = number(formula);
    assert!((got - expected).abs() <= expected.abs() * relative, "{formula}: {got} != {expected}");
}

fn assert_num_error(formula: &str) {
    match eval(formula) {
        Value::Error(e) => assert_eq!(e.to_string(), "#NUM!", "{formula}"),
        other => panic!("{:.80} -> {other:?}", formula),
    }
}

/// 正式版主线程只有 1 MiB 栈，界面调用链还会先占一部分，这里只给一半。
/// 未优化构建的栈帧大一个量级，按比例放宽；旧实现的上万层语法树在两种构建下都会溢出。
fn on_main_sized_stack(f: impl FnOnce() + Send + 'static) {
    let default_kb = if cfg!(debug_assertions) { 8 * 1024 } else { 512 };
    let kb = std::env::var("GUARD_STACK_KB").ok().and_then(|v| v.parse().ok()).unwrap_or(default_kb);
    std::thread::Builder::new().stack_size(kb * 1024).spawn(f).unwrap().join().unwrap();
}

fn nest(levels: usize, wrap: impl Fn(&str) -> String) -> String {
    (0..levels).fold("1".to_owned(), |inner, _| wrap(&inner))
}

#[test]
fn nested_parentheses_with_long_chains_stay_within_main_thread_stack() {
    on_main_sized_stack(|| {
        let add = "+1".repeat(120);
        for (levels, tail) in [(24, 120), (60, 200), (62, 200)] {
            let body = nest(levels, |s| format!("({s}{})", "+1".repeat(tail)));
            assert_eq!(number(&format!("={body}")), (1 + levels * tail) as f64);
        }
        // 其他二元运算符、函数、负号与百分号交替嵌套。
        let mul = nest(60, |s| format!("({s}{})", "*1".repeat(200)));
        assert_eq!(number(&format!("={mul}")), 1.0);
        let func = nest(60, |s| format!("SUM({s}{add})"));
        assert_eq!(number(&format!("={func}")), 7201.0);
        let negated = nest(40, |s| format!("(-{s}{add})"));
        assert_eq!(number(&format!("={negated}")), 1.0);
        let concat = nest(20, |s| format!("({s}{})", "&1".repeat(120)));
        assert_eq!(eval(&format!("=LEN({concat})")), Value::Number(2401.0));
        // 后缀链没有扁平表示，超高时拒绝而不是爆栈。
        let percent = nest(60, |s| format!("({s}{})", "%".repeat(120)));
        assert!(parse(&format!("={percent}")).is_err());

        // 编辑路径、复制与析构也走同一棵树。
        let mut wb = Workbook::new_blank();
        let body = nest(60, |s| format!("({s}{})", "+B1".repeat(200)));
        set_formula(&mut wb.sheets[0], 0, 0, &format!("={body}"), FValue::Empty);
        wb.sheets[0].set(0, 1, Cell { value: Value::Number(1.0), formula: None });
        recalc_all_force(&mut wb);
        assert_eq!(wb.sheets[0].value(0, 0), Value::Number(12001.0));
        drop(wb.clone());
    });
}

#[test]
fn flattened_nested_chains_keep_operator_order() {
    // 内层已占满高度时外层提前压平，减法与除法仍须左结合。
    let inner = nest(3, |s| format!("({s}{})", "+1-1".repeat(120)));
    assert_eq!(number(&format!("={inner}-10-3+2")), -10.0);
    assert_eq!(number(&format!("={inner}*64/4/2")), 8.0);
    assert_eq!(number(&format!("=2^({inner}+1)^2")), 16.0);
    assert_eq!(eval(&format!("={inner}=1")), Value::Bool(true));
}

#[test]
fn factorial_and_combination_functions_return_promptly_for_huge_arguments() {
    let started = Instant::now();
    for formula in [
        "=FACT(13800138000)",
        "=FACT(171)",
        "=FACTDOUBLE(13800138000)",
        "=COMBIN(1E12,5E11)",
        "=COMBINA(1E12,5E11)",
        "=PERMUT(1E12,1E11)",
        "=HYPGEOM.DIST(2E16,3E16,3E16,9E16,TRUE)",
    ] {
        assert_num_error(formula);
    }
    // 对称分布，P(X<=n/2) = (1 + P(X=n/2)) / 2。
    assert_close("=BINOM.DIST.RANGE(1000000000,0.5,0,500000000)", 0.500_012_615_662_606_9, 1e-11);
    assert_close("=BINOM.DIST.RANGE(1000000000,0.5,0,1000000000)", 1.0, 1e-12);
    assert_close(
        "=HYPGEOM.DIST(500000000,1000000000,1000000000,2000000000,TRUE)",
        0.500_017_841_241_157,
        1e-10,
    );
    assert_close("=VDB(1000000,1,1000000000,0,1000000000)", 999_999.0, 1e-9);
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
}

#[test]
fn factorial_and_combination_functions_keep_ordinary_results() {
    for (formula, expected) in [
        ("=FACT(0)", 1.0),
        ("=FACT(5)", 120.0),
        ("=FACTDOUBLE(7)", 105.0),
        ("=FACTDOUBLE(-1)", 1.0),
        ("=COMBIN(8,2)", 28.0),
        ("=COMBIN(50,48)", 1225.0),
        ("=COMBIN(5,0)", 1.0),
        ("=COMBINA(4,3)", 20.0),
        ("=COMBINA(1,9)", 1.0),
        ("=COMBINA(0,0)", 1.0),
        ("=PERMUT(100,3)", 970_200.0),
        ("=BINOM.DIST.RANGE(200000,0,0,150000)", 1.0),
        ("=BINOM.DIST.RANGE(200000,1,0,150000)", 0.0),
    ] {
        assert_eq!(number(formula), expected, "{formula}");
    }
    assert_close("=FACT(170)", 7.257_415_615_307_994e306, 1e-12);
    assert_close("=BINOM.DIST.RANGE(60,0.75,45,50)", 0.523_629_793_471_887, 1e-9);
    assert_close("=HYPGEOM.DIST(1,4,8,20,TRUE)", 0.465_428_276_573_787, 1e-9);
}

#[test]
fn large_range_algorithms_agree_with_term_by_term_results() {
    // 分界两侧（10 万项）分别走逐项累加与有界算法，拆分求和应与整体一致。
    let whole = number("=BINOM.DIST.RANGE(300000,0.5,60000,240000)");
    let split = number(
        "=BINOM.DIST.RANGE(300000,0.5,60000,149999)+BINOM.DIST.RANGE(300000,0.5,150000,240000)",
    );
    assert!((whole - split).abs() < 1e-8, "{whole} {split}");

    // VDB：长期限走闭式解，逐段（每段都从头累计）之和须等于整体，且与直接递推衔接。
    for tail in ["", ",2,TRUE", ",1.5"] {
        let args = |from: f64, to: f64| {
            if tail.is_empty() {
                format!("=VDB(900000,1000,150000,{from},{to})")
            } else {
                format!("=VDB(900000,1000,150000,{from},{to}{tail})")
            }
        };
        let short = number(&args(0.0, 99_999.5));
        let long = number(&args(0.0, 100_000.5));
        let step = number(&args(99_999.5, 100_000.5));
        assert!((long - short - step).abs() < 1e-5, "{tail}: {long} {short} {step}");
        let whole = number(&args(0.0, 150_000.0));
        assert!(whole <= 899_000.0 + 1e-6 && whole >= long, "{tail}: {whole}");
    }
}

#[test]
fn dropdown_sort_survives_nan_and_infinity_text() {
    let mut wb = Workbook::new_blank();
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let dv = DataValidation {
        kind: DvKind::List,
        f1: "SORT($A$1:$A$100)".into(),
        ..Default::default()
    };
    for _ in 0..200 {
        for row in 0..100 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let value = match seed % 10 {
                0 => Value::Text("NaN".into()),
                1 => Value::Text("inf".into()),
                _ => Value::Number((seed >> 8) as f64 % 1000.0),
            };
            wb.sheets[0].set(row, 0, Cell { value, formula: None });
        }
        let items = list_items_wb(&wb, 0, &dv, 0, 2).expect("dynamic list");
        let first_text = items.iter().position(|s| s == "NaN" || s == "inf").unwrap_or(items.len());
        assert!(items[first_text..].iter().all(|s| s == "NaN" || s == "inf"));
        let numbers: Vec<f64> = items[..first_text].iter().map(|s| s.parse().unwrap()).collect();
        assert!(numbers.is_sorted());
    }
}

#[test]
fn oversized_iteration_limit_is_capped_during_recalc() {
    let mut wb = Workbook::new_blank();
    wb.calc_iterate = true;
    wb.calc_max_iterations = u32::MAX;
    wb.calc_max_change = 0.0;
    wb.sheets[0].set(0, 0, Cell { value: Value::Empty, formula: Some("=A1+1".into()) });
    recalc_all_force(&mut wb);
    match wb.sheets[0].value(0, 0) {
        Value::Number(n) => assert!((2.0..=32_768.0).contains(&n), "{n}"),
        other => panic!("{other:?}"),
    }
}
