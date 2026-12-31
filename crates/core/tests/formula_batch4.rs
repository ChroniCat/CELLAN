//! 第四批函数对拍：假设检验、回归、单位换算、财务补充
//! 期望值全部由 Python 独立实现复算得出，不是「跑一遍看输出」。

use sheetcore::formula::{self, FValue};
use sheetcore::{Cell, Value, Workbook};

fn book() -> Workbook {
    let mut wb = Workbook::new_blank();
    let a = [1.0, 2.0, 3.0, 4.0, 5.0];
    let b = [1.0, 3.0, 5.0, 7.0, 9.0];
    for (i, v) in a.iter().enumerate() {
        wb.sheets[0].set(i as u32, 0, Cell { value: Value::Number(*v), formula: None });
    }
    for (i, v) in b.iter().enumerate() {
        wb.sheets[0].set(i as u32, 1, Cell { value: Value::Number(*v), formula: None });
    }
    wb
}

fn num(wb: &Workbook, f: &str) -> f64 {
    match formula::eval_formula(wb, 0, f) {
        FValue::Number(n) => n,
        FValue::Array(a) => a.data[0].to_number().unwrap_or(f64::NAN),
        other => panic!("{f} 期望数字，得到 {}", other.display()),
    }
}

fn close(a: f64, b: f64, tol: f64) {
    assert!((a - b).abs() <= tol, "{a} != {b}");
}

#[test]
fn unit_conversion() {
    let wb = book();
    close(num(&wb, "=CONVERT(1,\"mi\",\"km\")"), 1.609344, 1e-9);
    close(num(&wb, "=CONVERT(100,\"C\",\"F\")"), 212.0, 1e-9);
    close(num(&wb, "=CONVERT(2,\"hr\",\"min\")"), 120.0, 1e-9);
    close(num(&wb, "=CONVERT(1,\"lbm\",\"kg\")"), 0.45359237, 1e-12);
    close(num(&wb, "=CONVERT(1,\"gal\",\"l\")"), 3.785411784, 1e-9);
    assert_eq!(formula::eval_formula(&wb, 0, "=CONVERT(1,\"kg\",\"zz\")").display(), "#N/A");
}

#[test]
fn reference_functions() {
    let wb = book();
    assert_eq!(formula::eval_formula(&wb, 0, "=ADDRESS(1,1)").display(), "$A$1");
    assert_eq!(formula::eval_formula(&wb, 0, "=ADDRESS(2,3,4)").display(), "C2");
    assert_eq!(formula::eval_formula(&wb, 0, "=ADDRESS(2,3,3)").display(), "$C2");
    assert_eq!(num(&wb, "=ROW()"), 1.0);
    assert_eq!(num(&wb, "=COLUMN()"), 1.0);
    assert_eq!(num(&wb, "=INDIRECT(\"A2\")"), 2.0);
    assert_eq!(num(&wb, "=OFFSET(A1,1,0)"), 2.0);
    assert_eq!(num(&wb, "=SUM(OFFSET(A1,0,0,3,1))"), 6.0);
    assert_eq!(num(&wb, "=ROW(A3)"), 3.0);
}

#[test]
fn percentile_family() {
    let wb = book();
    close(num(&wb, "=PERCENTRANK(A1:A5,2.5)"), 0.375, 1e-9);
    close(num(&wb, "=QUARTILE.EXC(A1:A5,1)"), 1.5, 1e-9);
    close(num(&wb, "=PERCENTILE.EXC(A1:A5,0.5)"), 3.0, 1e-9);
    // 降序默认：最大值排第 1
    close(num(&wb, "=RANK.AVG(2,A1:A5)"), 4.0, 1e-9);
    close(num(&wb, "=RANK.AVG(2,A1:A5,1)"), 2.0, 1e-9);
}

#[test]
fn regression_family() {
    let wb = book();
    close(num(&wb, "=RSQ(A1:A5,B1:B5)"), 1.0, 1e-12);
    close(num(&wb, "=FORECAST(6,B1:B5,A1:A5)"), 11.0, 1e-9);
    close(num(&wb, "=STEYX(B1:B5,A1:A5)"), 0.0, 1e-9);
    close(num(&wb, "=TREND(B1:B5,A1:A5,6)"), 11.0, 1e-9);
    close(num(&wb, "=SLOPE(B1:B5,A1:A5)"), 2.0, 1e-9);
    close(num(&wb, "=INTERCEPT(B1:B5,A1:A5)"), -1.0, 1e-9);
    let g = formula::eval_formula(&wb, 0, "=GROWTH(B1:B5,A1:A5,6)");
    // B1:B5=[1,3,5,7,9], A1:A5=[1,2,3,4,5] -> OLS on ln(y) at x=6 gives exp(2.9427610900166415) ≈ 18.968146836665436
    let expected_growth_6 = 18.968146836665436_f64;
    let g_val = match g {
        FValue::Number(v) => v,
        FValue::Array(a) => {
            assert_eq!((a.rows, a.cols), (1, 1), "scalar GROWTH array must be 1x1");
            match a.data[0] {
                FValue::Number(v) => v,
                ref other => panic!("GROWTH array[0] must be FValue::Number, got {other:?}"),
            }
        }
        other => panic!("GROWTH(B1:B5,A1:A5,6) must return numeric FValue, got {other:?}"),
    };
    close(g_val, expected_growth_6, 1e-9);
    assert!(
        (g_val - 11.0).abs() > 1.0,
        "GROWTH must be exponential (~18.968), not linear TREND (11.0): got {g_val}"
    );
}

#[test]
fn m5p3d2_18_growth_exact_exponential_regression_scalar_array_and_domain_error() {
    let wb = book();
    // Independently compute ln-linear OLS for y=[1,3,5,7,9], x=[1,2,3,4,5]:
    let ys = [1.0_f64, 3.0, 5.0, 7.0, 9.0];
    let xs = [1.0_f64, 2.0, 3.0, 4.0, 5.0];
    let ln_y: Vec<f64> = ys.iter().map(|y| y.ln()).collect();
    let mean_x = xs.iter().sum::<f64>() / xs.len() as f64;
    let mean_ly = ln_y.iter().sum::<f64>() / ln_y.len() as f64;
    let sxx: f64 = xs.iter().map(|&x| (x - mean_x).powi(2)).sum();
    let sxy: f64 = xs
        .iter()
        .zip(&ln_y)
        .map(|(&x, &ly)| (x - mean_x) * (ly - mean_ly))
        .sum();
    let slope = sxy / sxx;
    let intercept = mean_ly - slope * mean_x;
    let expected_6 = (intercept + slope * 6.0).exp();
    let expected_7 = (intercept + slope * 7.0).exp();
    close(expected_6, 18.968146836665436, 1e-12);

    // 1. Scalar new_x returns numeric FValue matching exact exponential regression.
    match formula::eval_formula(&wb, 0, "=GROWTH(B1:B5,A1:A5,6)") {
        FValue::Number(v) => close(v, expected_6, 1e-9),
        other => panic!("scalar GROWTH must return FValue::Number, got {other:?}"),
    }

    // 2. Multi-point new_x returns FValue::Array with exact shape and numeric elements.
    match formula::eval_formula(&wb, 0, "=GROWTH(B1:B5,A1:A5,{6,7})") {
        FValue::Array(a) => {
            assert_eq!((a.rows, a.cols), (1, 2), "GROWTH array shape mismatch");
            assert_eq!(a.data.len(), 2);
            match a.data[0] {
                FValue::Number(v) => close(v, expected_6, 1e-9),
                ref other => panic!("GROWTH[0] must be Number, got {other:?}"),
            }
            match a.data[1] {
                FValue::Number(v) => close(v, expected_7, 1e-9),
                ref other => panic!("GROWTH[1] must be Number, got {other:?}"),
            }
        }
        other => panic!("array GROWTH must return FValue::Array, got {other:?}"),
    }

    // 3. Exact pure geometric series y = 2^x -> GROWTH at x=6 is exactly 64.
    let mut exp_wb = Workbook::new_blank();
    for (i, (&x, &y)) in [1.0, 2.0, 3.0, 4.0, 5.0]
        .iter()
        .zip(&[2.0, 4.0, 8.0, 16.0, 32.0])
        .enumerate()
    {
        exp_wb.sheets[0].set(i as u32, 0, Cell { value: Value::Number(x), formula: None });
        exp_wb.sheets[0].set(i as u32, 1, Cell { value: Value::Number(y), formula: None });
    }
    match formula::eval_formula(&exp_wb, 0, "=GROWTH(B1:B5,A1:A5,6)") {
        FValue::Number(v) => close(v, 64.0, 1e-9),
        other => panic!("exact exponential GROWTH must return Number(64), got {other:?}"),
    }

    // 4. Non-positive known_y must return #NUM! (not silently accepted).
    exp_wb.sheets[0].set(0, 1, Cell { value: Value::Number(0.0), formula: None });
    assert_eq!(
        formula::eval_formula(&exp_wb, 0, "=GROWTH(B1:B5,A1:A5,6)").display(),
        "#NUM!"
    );
}

#[test]
fn hypothesis_tests() {
    let wb = book();
    // 配对 t 检验：差值 0,-1,-2,-3,-4 → t=-2.8284, df=4, 双尾 p=0.0474207
    close(num(&wb, "=T.TEST(A1:A5,B1:B5,2,1)"), 0.04742066, 1e-7);
    // F 检验：方差 2.5 vs 10 → F=4, df 4/4 → 双尾 p≈0.208
    let f = num(&wb, "=F.TEST(A1:A5,B1:B5)");
    assert!((f - 0.208).abs() < 0.01, "F.TEST={f}");
    assert!(num(&wb, "=CHISQ.TEST(A1:B2,A1:B2)") > 0.99);
}

#[test]
fn financial_extras() {
    let wb = book();
    close(num(&wb, "=TBILLPRICE(45000,45200,0.05)"), 97.22222222222221, 1e-9);
    close(num(&wb, "=TBILLYIELD(45000,45200,97.22222222222221)"), 0.05142857147088968, 1e-9);
    close(num(&wb, "=TBILLEQ(45000,45200,0.05)"), 18.25 / 350.0, 1e-12);
    close(num(&wb, "=DURATION(45000,46000,0.05,0.06,2)"), 2.5533359259209494, 1e-9);
    close(num(&wb, "=MDURATION(45000,46000,0.05,0.06,2)"), 2.4789669183698537, 1e-9);
    close(num(&wb, "=VDB(10000,1000,10,0,1)"), 2000.0, 1e-9);
    close(num(&wb, "=AMORLINC(2400,45000,45200,300,1,0.15)"), 360.0, 1e-9);
}

#[test]
fn aggregate_and_text_arrays() {
    let wb = book();
    // A 列 1..5，B 列 1,3,5,7,9
    close(num(&wb, "=AVERAGEIFS(A1:A5,B1:B5,\">3\")"), 4.0, 1e-9);
    close(num(&wb, "=PROB({1,2,3},{0.2,0.3,0.5},2,3)"), 0.8, 1e-9);
    close(num(&wb, "=COVARIANCE.S(A1:A5,B1:B5)"), 5.0, 1e-9);
    close(num(&wb, "=PEARSON(A1:A5,B1:B5)"), 1.0, 1e-9);
    assert_eq!(formula::eval_formula(&wb, 0, "=ENCODEURL(\"a b&c\")").display(), "a%20b%26c");
    assert_eq!(formula::eval_formula(&wb, 0, "=HYPERLINK(\"http://x\",\"点我\")").display(), "点我");

    let t = formula::eval_formula(&wb, 0, "=TEXTSPLIT(\"a,b;c,d\",\",\",\";\")");
    match t {
        FValue::Array(a) => {
            assert_eq!((a.rows, a.cols), (2, 2));
            assert_eq!(a.data[3].to_text().unwrap(), "d");
        }
        other => panic!("TEXTSPLIT 应返回数组，得到 {}", other.display()),
    }

    let w = formula::eval_formula(&wb, 0, "=WRAPROWS({1,2,3,4,5},2)");
    match w {
        FValue::Array(a) => {
            assert_eq!((a.rows, a.cols), (3, 2));
            assert_eq!(a.data[1].to_number().unwrap(), 2.0);
            assert!(a.data[5].is_error(), "末格应补 #N/A");
        }
        other => panic!("WRAPROWS 应返回数组，得到 {}", other.display()),
    }

    let f = formula::eval_formula(&wb, 0, "=FREQUENCY({1,2,3,4},{2,4})");
    match f {
        FValue::Array(a) => {
            let v: Vec<f64> = a.data.iter().map(|x| x.to_number().unwrap()).collect();
            assert_eq!(v, vec![2.0, 2.0, 0.0]);
        }
        other => panic!("FREQUENCY 应返回数组，得到 {}", other.display()),
    }
}

#[test]
fn reference_metadata() {
    let mut wb = book();
    wb.sheets[0].set(9, 0, Cell {
        value: Value::Number(7.0),
        formula: Some("=1+6".into()),
    });
    assert_eq!(formula::eval_formula(&wb, 0, "=ISFORMULA(A10)").display(), "TRUE");
    assert_eq!(formula::eval_formula(&wb, 0, "=ISFORMULA(A1)").display(), "FALSE");
    assert_eq!(formula::eval_formula(&wb, 0, "=FORMULATEXT(A10)").display(), "=1+6");
    assert_eq!(formula::eval_formula(&wb, 0, "=FORMULATEXT(A1)").display(), "#N/A");
    assert_eq!(num(&wb, "=SHEETS()"), 1.0);
    assert_eq!(num(&wb, "=SHEET()"), 1.0);
}

#[test]
fn lambda_family() {
    let wb = book(); // A1:A5 = 1..5
    close(num(&wb, "=SUM(MAP(A1:A5,LAMBDA(x,x*2)))"), 30.0, 1e-9);
    close(num(&wb, "=REDUCE(0,A1:A5,LAMBDA(a,b,a+b))"), 15.0, 1e-9);
    // SCAN 返回累计序列 1,3,6,10,15
    close(num(&wb, "=SUM(SCAN(0,A1:A5,LAMBDA(a,b,a+b)))"), 35.0, 1e-9);
    close(num(&wb, "=SUM(BYROW(A1:A5,LAMBDA(r,SUM(r))))"), 15.0, 1e-9);
    close(num(&wb, "=SUM(BYCOL(A1:A5,LAMBDA(c,SUM(c))))"), 15.0, 1e-9);
    // MAKEARRAY(r,c,r*10+c) → 11,12,13 / 21,22,23
    close(num(&wb, "=SUM(MAKEARRAY(2,3,LAMBDA(r,c,r*10+c)))"), 102.0, 1e-9);
    close(num(&wb, "=MAP(A1:A5,LAMBDA(x,IF(x>3,x,0)))"), 0.0, 1e-9);
}

#[test]
fn lookup_fast_path_matches_generic() {
    let mut wb = Workbook::new_blank();
    for r in 0..50u32 {
        wb.sheets[0].set(r, 5, Cell { value: Value::Number((r * 3) as f64), formula: None });
        wb.sheets[0].set(r, 6, Cell { value: Value::Text(format!("n{r}").into()), formula: None });
    }
    // 字面区域 → 快速路径
    assert_eq!(formula::eval_formula(&wb, 0, "=VLOOKUP(9,F1:G50,2,FALSE)").display(), "n3");
    assert_eq!(formula::eval_formula(&wb, 0, "=VLOOKUP(147,F1:G50,2,FALSE)").display(), "n49");
    assert_eq!(formula::eval_formula(&wb, 0, "=VLOOKUP(8,F1:G50,2,FALSE)").display(), "#N/A");
    // 近似匹配取「不大于查找值的最后一个」
    assert_eq!(formula::eval_formula(&wb, 0, "=VLOOKUP(10,F1:G50,2,TRUE)").display(), "n3");
    // INDIRECT 出来的区域 → 通用路径，结果必须一致
    assert_eq!(formula::eval_formula(&wb, 0, "=VLOOKUP(9,INDIRECT(\"F1:G50\"),2,FALSE)").display(), "n3");
    assert_eq!(formula::eval_formula(&wb, 0, "=MATCH(9,F1:F50,0)").display(), "4");
    assert_eq!(formula::eval_formula(&wb, 0, "=XLOOKUP(9,F1:F50,G1:G50,\"没找到\")").display(), "n3");
    assert_eq!(formula::eval_formula(&wb, 0, "=XLOOKUP(8,F1:F50,G1:G50,\"没找到\")").display(), "没找到");
    // 横向表：H1:J2 表头 1,2,3 / 值 a,b,c
    for (i, h) in [1.0, 2.0, 3.0].iter().enumerate() {
        wb.sheets[0].set(0, 7 + i as u32, Cell { value: Value::Number(*h), formula: None });
    }
    for (i, t) in ["a", "b", "c"].iter().enumerate() {
        wb.sheets[0].set(1, 7 + i as u32, Cell { value: Value::Text((**t).into()), formula: None });
    }
    assert_eq!(formula::eval_formula(&wb, 0, "=HLOOKUP(2,H1:J2,2,FALSE)").display(), "b");
}

#[test]
fn math_text_date_extras() {
    let wb = Workbook::new_blank();
    let d = |f: &str| formula::eval_formula(&wb, 0, f).display();
    close(num(&wb, "=GAMMA(5)"), 24.0, 1e-9);
    close(num(&wb, "=GAMMA(0.5)"), std::f64::consts::PI.sqrt(), 1e-9);
    close(num(&wb, "=PHI(0)"), 0.3989422804014327, 1e-12);
    close(num(&wb, "=GAUSS(1.96)"), 0.4750021048517795, 1e-9);
    close(num(&wb, "=ACOTH(3)"), 0.3465735902799727, 1e-12);
    close(num(&wb, "=PERMUTATIONA(3,2)"), 9.0, 1e-9);
    close(num(&wb, "=BINOM.DIST.RANGE(10,0.5,3,5)"), 0.568359375, 1e-12);
    assert_eq!(d("=FIXED(1234.567,1)"), "1,234.6");
    assert_eq!(d("=DOLLAR(1234.5)"), d("=DOLLAR(1234.5,2)"));
    close(num(&wb, "=NUMBERVALUE(\"1.234,56\",\",\",\".\")"), 1234.56, 1e-9);
    assert_eq!(d("=DATEVALUE(\"2026-11-06\")"), "46332");
    assert_eq!(d("=DATEVALUE(\"2026年11月6日\")"), "46332");
    close(num(&wb, "=TIMEVALUE(\"13:30\")"), 0.5625, 1e-12);
    close(num(&wb, "=DAYS360(DATE(2026,1,31),DATE(2026,3,1))"), 31.0, 1e-9);
    // ISO 周：2026-01-01 是周四，属于第 1 周
    close(num(&wb, "=ISOWEEKNUM(DATE(2026,1,1))"), 1.0, 1e-9);
    close(num(&wb, "=ISOWEEKNUM(DATE(2026,11,6))"), 45.0, 1e-9);
    close(num(&wb, "=MDETERM({1,2;3,4})"), -2.0, 1e-9);
    // [[4,7],[2,6]] 的逆是 [[0.6,-0.7],[-0.2,0.4]]，和为 0.1
    close(num(&wb, "=SUM(MINVERSE({4,7;2,6}))"), 0.1, 1e-12);
    assert_eq!(d("=CELL(\"address\",B7)"), "$B$7");
    close(num(&wb, "=CELL(\"row\",B7)"), 7.0, 1e-9);
    close(num(&wb, "=AREAS(A1:B2)"), 1.0, 1e-9);
    assert_eq!(d("=CLEAN(\"a\"&CHAR(7)&\"b\")"), "ab");
    assert_eq!(d("=ASC(\"ＡＢＣ１２３\")"), "ABC123");
}

#[test]
fn bonds_and_regex() {
    let wb = Workbook::new_blank();
    // 2026-01-15 → 2031-01-15，票面 5%，半年付息
    let s = 46037.0;
    let m = 47863.0;
    close(num(&wb, &format!("=DISC({s},{m},96,100)")), 0.008, 1e-12);
    close(num(&wb, &format!("=PRICEDISC({s},{m},0.04,100)")), 80.0, 1e-9);
    close(num(&wb, "=PRICEDISC(45306,45671,0.05,100,3)"), 95.0, 1e-12);
    // 半年付息、5 年、票面 5%、收益率 6% → 95.73489858
    close(num(&wb, &format!("=PRICE({s},{m},0.05,0.06,100,2)")), 95.73489858161207, 1e-9);
    // 从价格反解收益率，必须回到 6%
    close(num(&wb, &format!("=YIELD({s},{m},0.05,95.73489858161207,100,2)")), 0.06, 1e-9);
    close(num(&wb, &format!("=COUPNUM({s},{m},2)")), 10.0, 1e-12);
    close(num(&wb, &format!("=COUPNCD({s},{m},2)")), 46218.0, 1e-12);
    close(num(&wb, &format!("=COUPPCD({s},{m},2)")), 46037.0, 1e-12);
    close(num(&wb, &format!("=INTRATE({s},{m},95,100)")), (100.0 - 95.0) / (95.0 * 5.0), 1e-9);
    close(num(&wb, &format!("=RECEIVED({s},{m},95,0.05)")), 95.0 / 0.75, 1e-9);

    assert_eq!(formula::eval_formula(&wb, 0, r#"=REGEXTEST("报价单2026.xlsx","\d{4}")"#).display(), "TRUE");
    assert_eq!(formula::eval_formula(&wb, 0, r#"=REGEXEXTRACT("订单号 A-1234","[A-Z]-\d+")"#).display(), "A-1234");
    assert_eq!(formula::eval_formula(&wb, 0, "=REGEXREPLACE(\"2026-11-06\",\"-\",\"/\")").display(), "2026/11/06");
    // 2026-11-02(周一) 到 11-08(周日)，周末休 → 5 个工作日
    close(num(&wb, "=NETWORKDAYS.INTL(DATE(2026,11,2),DATE(2026,11,8),1)"), 5.0, 1e-12);
    close(num(&wb, "=WORKDAY.INTL(DATE(2026,11,6),3,1)"), 46337.0, 1e-12);
}

#[test]
fn bessel_and_odd_bonds() {
    let wb = Workbook::new_blank();
    // Excel takes the continuous argument first and truncates the nonnegative order.
    close(num(&wb, "=BESSELJ(1,0)"), 0.7651976837548592, 1e-9);
    close(num(&wb, "=BESSELJ(1,1)"), 0.4400505857449335, 1e-9);
    close(num(&wb, "=BESSELJ(2.5,0)"), -0.04838377646819761, 1e-8);
    close(num(&wb, "=BESSELI(1,0)"), 1.2660658480342601, 1e-9);
    close(num(&wb, "=BESSELI(1,1)"), 0.5651590975819435, 1e-9);
    close(num(&wb, "=BESSELY(1,0)"), 0.0882569642156769, 1e-7);
    close(num(&wb, "=BESSELY(1,1)"), -0.7812128213002887, 1e-7);
    close(num(&wb, "=BESSELK(1,0)"), 0.4210244382407083, 1e-7);
    close(num(&wb, "=BESSELK(1,1)"), 0.6019072301972346, 1e-7);

    // Excel requires the issue / last interest date before settlement.
    for f in [
        "=ODDFPRICE(46037,47863,46037,46218,0.05,0.06,100,2)",
        "=ODDLPRICE(46037,47863,47679,0.05,0.06,100,2)",
        "=ODDFPRICE(45397,46583,45306,45488,0.05,0.06,100,2)",
    ] {
        assert_eq!(formula::eval_formula(&wb, 0, f).display(), "#NUM!");
    }
    let odd_price = num(&wb, "=ODDFPRICE(45397,46583,45337,45488,0.05,0.06,100,2)");
    close(odd_price, 97.0835051450678, 1e-10);
    close(num(&wb, &format!("=ODDFYIELD(45397,46583,45337,45488,0.05,{odd_price},100,2)")), 0.06, 1e-9);
    let odd_last = num(&wb, "=ODDLPRICE(45337,45366,45306,0.05,0.06,100,2)");
    close(odd_last, 99.915008291874, 1e-10);
    close(num(&wb, &format!("=ODDLYIELD(45337,45366,45306,0.05,{odd_last},100,2)")), 0.06, 1e-9);
}

#[test]
fn amordegrc_salvage_across_the_asset_life() {
    let wb = book();
    // Excel 2021 (16.0.20326) results, including the split final periods.
    for (salvage, expected) in [
        (0.0, [900, 563, 352, 220, 137, 114, 114, 0, 0]),
        (300.0, [900, 563, 352, 220, 137, 0, 0, 0, 0]),
        (2399.0, [1, 900, 0, 0, 0, 0, 0, 0, 0]),
        (2400.0, [0; 9]),
    ] {
        for (period, result) in expected.into_iter().enumerate() {
            let f = format!("=AMORDEGRC(2400,45306,45672,{salvage},{period},0.15,0)");
            assert_eq!(formula::eval_formula(&wb, 0, &f), FValue::number(result as f64), "{f}");
        }
    }
    for (salvage, result) in [(1500.0, 563.0), (2399.9, 900.0)] {
        let f = format!("=AMORDEGRC(2400,45306,45672,{salvage},1,0.15,0)");
        assert_eq!(formula::eval_formula(&wb, 0, &f), FValue::number(result), "{f}");
    }
    for f in [
        "=AMORDEGRC(0,45306,45672,0,1,0.15,0)",
        "=AMORLINC(0,45306,45672,0,1,0.15,0)",
        "=AMORDEGRC(2400,45306,45672,2400,1,0.5,0)",
        "=AMORDEGRC(2400,45306,45305,2400,1,0.15,0)",
        "=AMORDEGRC(2400,45306,45672,2400,1,0.15,2)",
    ] {
        assert_eq!(formula::eval_formula(&wb, 0, f), FValue::Error(formula::ErrKind::Num), "{f}");
    }
}

#[test]
fn financial_day_counts_depreciation_and_cashflow_boundaries() {
    let wb = Workbook::new_blank();
    for (f, expected, tolerance) in [
        ("=PRICEMAT(45397,46583,45178,0.03,0.05,1)", 94.1724703487991, 1e-10),
        ("=PRICEMAT(45900,46900,44000,0.03,0.05,0)", 93.30200138447755, 1e-10),
        ("=RATE(2,-625,1000,250,1,0.01)", 0.0, 1e-9),
        ("=NPV(0.1,{-100,110})", -1.2918958832001821e-14, 1e-18),
        ("=ACCRINTM(45306,45306,0.05,1000,0)", 0.0, 0.0),
        ("=AMORLINC(12000,45306,45672,2000,8,0.1)", 400.0, 0.0),
        ("=AMORLINC(2400,45351,45715,300,0,0.15,1)", 360.0 * 365.0 / 366.0, 1e-12),
        ("=AMORDEGRC(2400,39679,39813,300,1,0.15,1)", 776.0, 0.0),
        ("=AMORDEGRC(2400,45306,45672,300,1,0.36)", 552.0, 0.0),
        ("=AMORDEGRC(2400,45306,45306,300,1,0.4)", 576.0, 0.0),
        ("=IRR({0,-1000000000000,600000000000,600000000000})", 0.1306623862918075, 1e-12),
        ("=ODDFPRICE(45397,46583,45305,45488,0.02,0.03,100,2,2)", 96.909795, 1e-6),
    ] {
        close(num(&wb, f), expected, tolerance);
    }
    for f in [
        "=PRICEDISC(45306,45672,0.05,100,5)",
        "=XNPV(0,{-100,110},{45292,45389})",
        "=IRR({0,0,0})",
        "=IRR({-1000000000000,0,1278397431775.09},0.130662386291808)",
        "=AMORDEGRC(2400,45306,45672,300,1,0.5)",
    ] {
        assert_eq!(formula::eval_formula(&wb, 0, f).display(), "#NUM!");
    }
}

#[test]
fn forecast_ets() {
    let mut wb = Workbook::new_blank();
    // 36 个月：100 ± 10，12 期周期，无趋势
    for i in 0..36u32 {
        let v = 100.0 + if i % 12 < 6 { 10.0 } else { -10.0 };
        wb.sheets[0].set(i, 0, Cell { value: Value::Number(i as f64 + 1.0), formula: None });
        wb.sheets[0].set(i, 1, Cell { value: Value::Number(v), formula: None });
    }
    assert_eq!(num(&wb, "=FORECAST.ETS.SEASONALITY(B1:B36,A1:A36)"), 12.0);
    assert_eq!(num(&wb, "=FORECAST.ETS.STAT({8,4,6,2},{7,3,5,1},8,0)"), 2.0);
    close(num(&wb, "=FORECAST.ETS.STAT({1,2,3},{0,100,211.9},8,0)"), 100.0, 1e-10);
    close(num(&wb, "=FORECAST.ETS.STAT({1,2,3,4},{1,2,3.01,4},8,0)"), 0.99, 1e-12);
    assert_eq!(num(&wb, "=FORECAST.ETS.STAT({1,2,3,4},{1,1,2,3},8,0,1,7)"), 1.0);
    for f in [
        "=FORECAST.ETS.STAT({1,2,3},{0,100,212},8,0)",
        "=FORECAST.ETS.STAT({1,2,3,4,5},{1,2,3,5,7},8,0)",
        "=FORECAST.ETS.STAT({1,2,3,4,5},{1,2,3,4,8},8,0)",
    ] {
        assert_eq!(formula::eval_formula(&wb, 0, f).display(), "#NUM!");
    }
    close(num(&wb, "=FORECAST.ETS(11,{8,4,6,2},{7,3,5,1},0)"), 12.0, 1e-12);
    // 第 37 个点落在周期起点，应回到 +10
    close(num(&wb, "=FORECAST.ETS(37,B1:B36,A1:A36,12)"), 110.0, 1e-6);
    // 无噪声数据应完美拟合
    close(num(&wb, "=FORECAST.ETS.STAT(B1:B36,A1:A36,7,12)"), 0.0, 1e-6);
    assert!(num(&wb, "=FORECAST.ETS.CONFINT(37,B1:B36,A1:A36,0.95,12)").abs() < 1e-6);
}

#[test]
fn forecast_ets_detects_cycles_independently_of_scale_and_rejects_sparse_grids() {
    let wb = Workbook::new_blank();
    let timeline = "{0,1,2,3,4,5,6,7,8,9,10,11}";
    for (values, period) in [
        ("{5,5,5,5,5,5,5,5,5,5,5,5}", 0.0),
        ("{0,1,2,3,4,5,6,7,8,9,10,11}", 0.0),
        ("{0,2,0,2,0,2,0,2,0,2,0,2}", 2.0),
        ("{0,0,0,2E-7,0,0,0,2E-7,0,0,0,2E-7}", 4.0),
    ] {
        let f = format!("=FORECAST.ETS.SEASONALITY({values},{timeline})");
        assert_eq!(num(&wb, &f), period, "{f}");
    }
    assert_eq!(num(&wb, "=FORECAST.ETS.SEASONALITY({0,0,0,2,0,0,0,2},{0,1,2,3,4,5,6,7})"), 0.0);
    // Three missing observations on an eight-slot grid exceed the limit.
    for f in [
        "=FORECAST.ETS.SEASONALITY({1,5,2,7,3},{0,1,2,3,7})",
        "=FORECAST.ETS.STAT({1,5,2,7,3},{0,1,2,3,7},1,0)",
        "=FORECAST.ETS(8,{1,5,2,7,3},{0,1,2,3,7},0)",
        "=FORECAST.ETS.CONFINT(8,{1,5,2,7,3},{0,1,2,3,7},0.95,0)",
    ] {
        assert_eq!(formula::eval_formula(&wb, 0, f).display(), "#NUM!", "{f}");
    }
}

#[test]
fn forecast_ets_interpolates_numeric_and_calendar_timelines() {
    let wb = Workbook::new_blank();
    let y = "{10,12,14,16,18,20,22,24,26,28,30,32}";
    let yearly = "{1,366,731,1096,1461,1826,2191,2556,2921,3286,3651,4016}";
    // The three calendar intervals following this anchor span 1,096 days.
    close(num(&wb, &format!("=FORECAST.ETS(5111,{y},{yearly},0)")), 38.0 - 2.0 / 365.0, 1e-12);
    close(num(&wb, "=FORECAST.ETS(11.5,{1,3,5,7,9},{2,4,6,8,10},0)"), 10.5, 1e-12);
    close(num(&wb, "=FORECAST.ETS(5,{1,3,5,7,9},{2,4,6,8,10},0)"), 4.0, 1e-12);
    assert_eq!(formula::eval_formula(&wb, 0, "=FORECAST.ETS(1,{1,3,5,7,9},{2,4,6,8,10},0)").display(), "#NUM!");

    // Seasonality affects each of the two neighboring forecasts before interpolation.
    let periodic = "{1,1,-1,-1,1,1,-1,-1,1,1,-1,-1,1,1,-1,-1}";
    let grid = "{0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15}";
    close(num(&wb, &format!("=FORECAST.ETS(15.25,{periodic},{grid},4)")), -0.5, 1e-12);
}
