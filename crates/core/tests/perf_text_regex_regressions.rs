//! Regression and parity tests for Claim #2 text & regex performance fixes:
//! - 2a: Zero-FFI Windows BMP `SEARCH` equivalence table + ASCII & Unicode no-wildcard fast paths
//! - 2b: Zero-conversion UTF-8/ASCII `MID`, `REPLACE`, `MIDB`, `REPLACEB` fast paths
//! - 2c: PCRE2 JIT compilation, `PCRE2_AUTO_CALLOUT` removal, TLS scratch reuse,
//!       multi-threaded concurrency, and ReDoS / recursion-limit enforcement

use sheetcore::formula::{ErrKind, FValue, eval_formula, recalc_all_force, set_formula};
use sheetcore::model::{Cell, CellText, Value, Workbook};
use std::sync::Arc;

fn txt(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

#[test]
fn search_and_find_ascii_unicode_wildcards_and_compat_versions() {
    let mut wb = Workbook::new_blank();
    for version in [1u32, 2u32] {
        wb.compatibility_version = version;

        // Pure ASCII SEARCH without wildcards (case-insensitive, offsets, boundaries)
        for (expr, expected) in [
            (r#"=SEARCH("abc","xxABCyy")"#, FValue::number(3.0)),
            (r#"=SEARCH("ABC","xxabcyy",4)"#, FValue::Error(ErrKind::Value)),
            (r#"=SEARCH("abc","abcabc",2)"#, FValue::number(4.0)),
            (r#"=SEARCH("longneedle","short")"#, FValue::Error(ErrKind::Value)),
            (r#"=SEARCH("","abc",1)"#, FValue::number(1.0)),
            (r#"=SEARCH("","abc",3)"#, FValue::number(3.0)),
            (r#"=SEARCH("","abc",4)"#, FValue::Error(ErrKind::Value)),
            (r#"=SEARCH("","")"#, FValue::Error(ErrKind::Value)),
            (r#"=SEARCH("a","")"#, FValue::Error(ErrKind::Value)),
            // Pure ASCII SEARCH WITH wildcards (*, ?, ~, trailing ~, lone ~, >64 bytes)
            (r#"=SEARCH("a*d","xxAbCd")"#, FValue::number(3.0)),
            (r#"=SEARCH("a?c","xxAbC")"#, FValue::number(3.0)),
            (r#"=SEARCH("a~*b","xxA*B")"#, FValue::number(3.0)),
            (r#"=SEARCH("a~?b","xxA?B")"#, FValue::number(3.0)),
            (r#"=SEARCH("a~~b","xxA~B")"#, FValue::number(3.0)),
            (r#"=SEARCH("a~b","ab")"#, FValue::number(1.0)),
            (r#"=SEARCH("a~b","a~b")"#, FValue::Error(ErrKind::Value)),
            (r#"=SEARCH("a~","xxA")"#, FValue::number(3.0)),
            (r#"=SEARCH("~","abc")"#, FValue::number(1.0)),
            (r#"=SEARCH("***","abc",2)"#, FValue::number(2.0)),
            (r#"=SEARCH("*","")"#, FValue::Error(ErrKind::Value)),
            // Chinese / mixed CJK + ASCII SEARCH & FIND
            (r#"=SEARCH("收入","2026年主营业务收入明细")"#, FValue::number(10.0)),
            (r#"=SEARCH("收入","2026年主营业务成本明细")"#, FValue::Error(ErrKind::Value)),
            (r#"=SEARCH("收入","收入A收入B",2)"#, FValue::number(4.0)),
            (r#"=SEARCH("rev","2026年主营REV明细")"#, FValue::number(8.0)),
            (r#"=SEARCH("主营*明细","2026年主营业务收入明细")"#, FValue::number(6.0)),
            (r#"=SEARCH("收入?细","2026年主营业务收入明细")"#, FValue::number(10.0)),
            (r#"=FIND("收入","2026年主营业务收入明细")"#, FValue::number(10.0)),
            (r#"=FIND("收入","收入A收入B",2)"#, FValue::number(4.0)),
            (r#"=FIND("","中文",3)"#, FValue::number(3.0)),
            (r#"=FIND("","中文",4)"#, FValue::Error(ErrKind::Value)),
            (r#"=SEARCH("","中文",2)"#, FValue::number(2.0)),
            (r#"=SEARCH("","中文",3)"#, FValue::Error(ErrKind::Value)),
            // Supplementary char offset parity across v1 (UTF-16) and v2 (scalar)
            (
                r#"=SEARCH("收入","😀收入")"#,
                FValue::number(if version == 1 { 3.0 } else { 2.0 }),
            ),
            (
                r#"=FIND("收入","😀收入")"#,
                FValue::number(if version == 1 { 3.0 } else { 2.0 }),
            ),
            (
                r#"=SEARCH("收入","😀收入",2)"#,
                if version == 1 {
                    FValue::number(3.0)
                } else {
                    FValue::number(2.0)
                },
            ),
            (
                r#"=FIND("A","😀A",2)"#,
                FValue::number(if version == 1 { 3.0 } else { 2.0 }),
            ),
            (
                r#"=FIND("","😀A",2)"#,
                FValue::number(2.0),
            ),
            (
                r#"=SEARCH("","😀",2)"#,
                if version == 1 {
                    FValue::number(2.0)
                } else {
                    FValue::Error(ErrKind::Value)
                },
            ),
            // >64 byte ASCII wildcard pattern (exercises heap fallback of ascii_wildcard_position)
            (
                r#"=SEARCH("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa*z","xxAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAyyyZ")"#,
                FValue::number(3.0),
            ),
        ] {
            assert_eq!(
                eval_formula(&wb, 0, expr),
                expected,
                "v{version} failed for {expr}"
            );
        }
    }

    // Unpaired surrogate in SEARCH / FIND under v1
    wb.compatibility_version = 1;
    let hi = CellText::from_utf16(vec![0xD83D]);
    let lo = CellText::from_utf16(vec![0xDE00]);
    wb.sheets[0].set(0, 0, Cell { value: Value::Text(hi), formula: None });
    wb.sheets[0].set(1, 0, Cell { value: Value::Text(lo), formula: None });
    assert_eq!(eval_formula(&wb, 0, r#"=SEARCH(A1,"😀A")"#), FValue::number(1.0));
    assert_eq!(eval_formula(&wb, 0, r#"=SEARCH(A2,"😀A")"#), FValue::number(2.0));
    assert_eq!(eval_formula(&wb, 0, r#"=FIND(A2,"😀A")"#), FValue::number(2.0));
}

#[test]
fn search_chinese_20k_rows_batch_recalc_correctness() {
    let mut wb = Workbook::new_blank();
    let rows = 20_000u32;
    for r in 0..rows {
        let s = if r % 3 == 0 {
            format!("2026年Q{}主营业务收入-华东区-{r:05}", (r % 4) + 1)
        } else if r % 3 == 1 {
            format!("2026年Q{}销售费用明细-华北区-{r:05}", (r % 4) + 1)
        } else {
            format!("INV-2026-{r:05} 其他业务收入汇总")
        };
        wb.sheets[0].set(r, 0, txt(&s));
        set_formula(
            &mut wb.sheets[0],
            r,
            1,
            &format!(r#"=IFERROR(SEARCH("收入",A{}),0)"#, r + 1),
            FValue::Empty,
        );
    }
    recalc_all_force(&mut wb);
    for r in [0u32, 1, 2, 3, 9_999, 10_000, 10_001, 19_998, 19_999] {
        let expected = match r % 3 {
            0 => 12.0, // "2026年Q1主营业务收入..." -> '收' is 12th char (1-based)
            1 => 0.0,
            _ => 20.0, // "INV-2026-00002 其他业务收入..." -> '收' is 20th char (1-based)
        };
        assert_eq!(wb.sheets[0].value(r, 1), Value::Number(expected), "row {r}");
    }
}

#[test]
fn mid_replace_and_byte_text_ascii_unicode_and_surrogate_parity() {
    let mut wb = Workbook::new_blank();
    for version in [1u32, 2u32] {
        wb.compatibility_version = version;

        // Pure ASCII MID & REPLACE edge cases (empty, full, slice, out-of-bounds, >256 bytes)
        let long_ascii = "A".repeat(300);
        wb.sheets[0].set(0, 0, txt(&long_ascii));
        for (expr, expected) in [
            (r#"=MID("abcdef",2,3)"#, "bcd"),
            (r#"=MID("abcdef",1,6)"#, "abcdef"),
            (r#"=MID("abcdef",1,100)"#, "abcdef"),
            (r#"=MID("abcdef",2,0)"#, ""),
            (r#"=MID("abcdef",7,3)"#, ""),
            (r#"=MID("abcdef",100,3)"#, ""),
            (r#"=MID("",1,5)"#, ""),
            (r#"=REPLACE("abcdef",2,3,"XY")"#, "aXYef"),
            (r#"=REPLACE("abcdef",2,0,"")"#, "abcdef"),
            (r#"=REPLACE("abcdef",1,6,"")"#, ""),
            (r#"=REPLACE("abcdef",1,6,"Z")"#, "Z"),
            (r#"=REPLACE("abcdef",1,100,"Z")"#, "Z"),
            (r#"=REPLACE("abcdef",10,5,"Z")"#, "abcdefZ"),
            (r#"=REPLACE("",1,0,"hi")"#, "hi"),
            (r#"=REPLACE("",5,5,"")"#, ""),
            // Unicode BMP (Chinese) MID & REPLACE
            (r#"=MID("2026年主营业务收入",6,4)"#, "主营业务"),
            (r#"=MID("中文测试",1,4)"#, "中文测试"),
            (r#"=MID("中文测试",1,0)"#, ""),
            (r#"=MID("中文测试",9,2)"#, ""),
            (r#"=REPLACE("中文测试",2,2,"财务")"#, "中财务试"),
            (r#"=REPLACE("中文测试",5,0,"!")"#, "中文测试!"),
            (r#"=REPLACE("中文测试",1,4,"")"#, ""),
            // Supplementary char intact slice/replace
            (
                r#"=MID("😀AB",LEN("😀")+1,2)"#,
                "AB",
            ),
            (
                r#"=REPLACE("😀AB",LEN("😀")+1,1,"X")"#,
                "😀XB",
            ),
            (
                r#"=REPLACE("😀",LEN("😀")+1,0,"!")"#,
                "😀!",
            ),
            // ASCII byte-text functions (MIDB, REPLACEB, LEFTB, RIGHTB)
            (r#"=MIDB("abcdef",2,3)"#, "bcd"),
            (r#"=MIDB("abcdef",1,99)"#, "abcdef"),
            (r#"=MIDB("abcdef",1,0)"#, ""),
            (r#"=MIDB("abcdef",9,3)"#, ""),
            (r#"=REPLACEB("abcdef",2,3,"XY")"#, "aXYef"),
            (r#"=REPLACEB("abcdef",2,0,"")"#, "abcdef"),
            (r#"=REPLACEB("abcdef",1,6,"")"#, ""),
            (r#"=REPLACEB("abcdef",10,3,"Z")"#, "abcdefZ"),
            (r#"=REPLACEB("abcdef",2,2,"中")"#, "a中def"),
            (r#"=LEFTB("abcdef",3)"#, "abc"),
            (r#"=LEFTB("abcdef",99)"#, "abcdef"),
            (r#"=LEFTB("abcdef",0)"#, ""),
            (r#"=RIGHTB("abcdef",3)"#, "def"),
            (r#"=RIGHTB("abcdef",99)"#, "abcdef"),
            (r#"=RIGHTB("abcdef",0)"#, ""),
        ] {
            assert_eq!(
                eval_formula(&wb, 0, expr),
                FValue::text(expected),
                "v{version} failed for {expr}"
            );
        }

        // >256-byte REPLACE exercises heap String path cleanly
        let expected_long = format!("{}XYZ{}", "A".repeat(10), "A".repeat(285));
        assert_eq!(
            eval_formula(&wb, 0, r#"=REPLACE(A1,11,5,"XYZ")"#),
            FValue::text(expected_long.as_str())
        );

        // ASCII FINDB & SEARCHB edge cases (including SEARCHB trailing ~)
        assert_eq!(eval_formula(&wb, 0, r#"=FINDB("cd","abcdef")"#), FValue::number(3.0));
        assert_eq!(eval_formula(&wb, 0, r#"=FINDB("","abcdef",99)"#), FValue::number(7.0));
        assert_eq!(eval_formula(&wb, 0, r#"=SEARCHB("CD","abcdef")"#), FValue::number(3.0));
        assert_eq!(eval_formula(&wb, 0, r#"=SEARCHB("","abcdef",6)"#), FValue::number(6.0));
        assert_eq!(eval_formula(&wb, 0, r#"=SEARCHB("","abcdef",7)"#), FValue::Error(ErrKind::Value));
        assert_eq!(eval_formula(&wb, 0, r#"=SEARCHB("a~","xxA~")"#), FValue::number(3.0));
    }

    // Legacy v1 splitting a supplementary char via MID and REPLACE preserves unpaired surrogates!
    wb.compatibility_version = 1;
    let FValue::Text(mid_hi) = eval_formula(&wb, 0, r#"=MID("😀",1,1)"#) else {
        panic!("expected text");
    };
    assert_eq!(mid_hi.unpaired_units(), Some(&[0xD83D][..]));
    let FValue::Text(mid_lo) = eval_formula(&wb, 0, r#"=MID("😀",2,1)"#) else {
        panic!("expected text");
    };
    assert_eq!(mid_lo.unpaired_units(), Some(&[0xDE00][..]));
    let FValue::Text(split_ins) = eval_formula(&wb, 0, r#"=REPLACE("😀",2,0,"X")"#) else {
        panic!("expected text");
    };
    assert_eq!(split_ins.unpaired_units(), Some(&[0xD83D, b'X' as u16, 0xDE00][..]));
    // Splitting with REPLACE count=1 keeps the high surrogate intact.
    let FValue::Text(split_rep) = eval_formula(&wb, 0, r#"=REPLACE("😀",2,1,"X")"#) else {
        panic!("expected text");
    };
    assert_eq!(split_rep.unpaired_units(), Some(&[0xD83D, b'X' as u16][..]));
    // Rejoining unpaired surrogate via REPLACEB into ASCII preserves unpaired units.
    wb.sheets[0].set(1, 0, Cell { value: Value::Text(mid_lo), formula: None });
    let FValue::Text(repb_unpaired) = eval_formula(&wb, 0, r#"=REPLACEB("ab",2,0,A2)"#) else {
        panic!("expected text");
    };
    assert_eq!(
        repb_unpaired.unpaired_units(),
        Some(&[b'a' as u16, 0xDE00, b'b' as u16][..])
    );
}

#[test]
fn regex_jit_multithreaded_concurrent_matching_redos_and_edge_cases() {
    // 1. Edge cases: no-match REGEXREPLACE on Text / Number / Array, empty result, multi-pattern MRU,
    //    >32 captures followed by 0-capture pattern, deep recursion & catastrophic backtracking.
    let wb = Workbook::new_blank();
    assert_eq!(eval_formula(&wb, 0, r#"=REGEXREPLACE("abc","z","X")"#), FValue::text("abc"));
    assert_eq!(eval_formula(&wb, 0, r#"=REGEXREPLACE(12345,"z","X")"#), FValue::text("12345"));
    assert_eq!(eval_formula(&wb, 0, r#"=REGEXREPLACE(12345,"\d","X")"#), FValue::text("XXXXX"));
    assert_eq!(eval_formula(&wb, 0, r#"=REGEXREPLACE("aaa","a","")"#), FValue::text(""));
    assert_eq!(eval_formula(&wb, 0, r#"=REGEXREPLACE("","","X")"#), FValue::text("X"));
    match eval_formula(&wb, 0, r#"=REGEXREPLACE({"abc","def"},"z","X")"#) {
        FValue::Array(arr) => {
            assert_eq!((arr.rows, arr.cols), (1, 2));
            assert_eq!(arr.get(0, 0), FValue::text("abc"));
            assert_eq!(arr.get(0, 1), FValue::text("def"));
        }
        other => panic!("expected 1x2 array, got {other:?}"),
    }
    assert_eq!(eval_formula(&wb, 0, r#"=REGEXREPLACE(1/0,"a","X")"#), FValue::Error(ErrKind::Div0));
    assert_eq!(
        eval_formula(
            &wb,
            0,
            r#"=IF(REGEXTEST("INV-2026-009","^INV-\d{4}-\d{3}$"),REGEXREPLACE(REGEXEXTRACT("INV-2026-009","\d{4}-\d{3}"),"-","/"),"")"#
        ),
        FValue::text("2026/009")
    );

    // Catastrophic backtracking & deep recursion must fail fast with #VALUE! under JIT!
    let evil_a = "a".repeat(40);
    assert_eq!(
        eval_formula(&wb, 0, &format!(r#"=REGEXTEST("{evil_a}xb","(a+)+b")"#)),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval_formula(
            &wb,
            0,
            &format!(r#"=REGEXEXTRACT("{evil_a}xb","(a+)+b")"#)
        ),
        FValue::Error(ErrKind::Value)
    );
    assert_eq!(
        eval_formula(
            &wb,
            0,
            &format!(r#"=REGEXREPLACE("{evil_a}xb","(a+)+b","Z")"#)
        ),
        FValue::Error(ErrKind::Value)
    );
    // Valid recursion works; deep recursion (> 512 KiB JIT stack / depth limit) fails cleanly with #VALUE!
    assert_eq!(
        eval_formula(
            &wb,
            0,
            r#"=REGEXTEST(REPT("a",20)&REPT("b",20),"^(a(?1)?b)$")"#
        ),
        FValue::Bool(true)
    );
    assert_eq!(
        eval_formula(
            &wb,
            0,
            r#"=REGEXTEST(REPT("a",15000)&REPT("b",15000),"^(a(?1)?b)$")"#
        ),
        FValue::Error(ErrKind::Value)
    );

    // 2. Multi-threaded concurrent matching sharing the exact same Arc<Pattern> JIT executables.
    let shared_wb = Arc::new(Workbook::new_blank());
    let mut handles = Vec::new();
    for tid in 0..8usize {
        let wb_ref = Arc::clone(&shared_wb);
        handles.push(std::thread::spawn(move || {
            for iter in 0..200usize {
                let code = format!("INV-{:04}-{:03}", 2020 + (tid + iter) % 10, iter % 1000);
                let f_test = format!(r#"=REGEXTEST("{code}","^INV-\d{{4}}-\d{{3}}$")"#);
                assert_eq!(eval_formula(&wb_ref, 0, &f_test), FValue::Bool(true));

                let f_ext = format!(r#"=REGEXEXTRACT("{code}","INV-(\d{{4}})-(\d{{3}})",2)"#);
                match eval_formula(&wb_ref, 0, &f_ext) {
                    FValue::Array(arr) => {
                        assert_eq!((arr.rows, arr.cols), (1, 2));
                        assert_eq!(
                            arr.get(0, 0).display(),
                            format!("{:04}", 2020 + (tid + iter) % 10)
                        );
                        assert_eq!(arr.get(0, 1).display(), format!("{:03}", iter % 1000));
                    }
                    other => panic!("thread {tid} iter {iter}: expected 1x2 array, got {other:?}"),
                }

                let f_rep = format!(r#"=REGEXREPLACE("订单{iter}号-甲甲","(\d+)号","[$1]",-1)"#);
                assert_eq!(
                    eval_formula(&wb_ref, 0, &f_rep),
                    FValue::text(format!("订单[{iter}]-甲甲").as_str())
                );

                // Interleave caseless Unicode + ReDoS error to confirm per-thread scratch isolation.
                assert_eq!(
                    eval_formula(&wb_ref, 0, r#"=REGEXTEST("收入ABC","收入abc",1)"#),
                    FValue::Bool(true)
                );
                if iter % 50 == 0 {
                    assert_eq!(
                        eval_formula(
                            &wb_ref,
                            0,
                            r#"=REGEXTEST("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaxb","(a+)+b")"#
                        ),
                        FValue::Error(ErrKind::Value)
                    );
                }
            }
        }));
    }
    for h in handles {
        h.join().expect("worker thread must not panic");
    }

    // 3. Batch recalc of 10,000 REGEXTEST + REGEXEXTRACT + REGEXREPLACE rows (multi-core recalc).
    let mut batch_wb = Workbook::new_blank();
    for r in 0..10_000u32 {
        batch_wb.sheets[0].set(r, 0, txt(&format!("INV-2026-{r:05} 金额:{}.50元", r + 100)));
        set_formula(
            &mut batch_wb.sheets[0],
            r,
            1,
            &format!(r#"=REGEXTEST(A{},"^INV-\d{{4}}-\d{{5}}")"#, r + 1),
            FValue::Empty,
        );
        set_formula(
            &mut batch_wb.sheets[0],
            r,
            2,
            &format!(r#"=REGEXEXTRACT(A{},"\d+\.\d{{2}}")"#, r + 1),
            FValue::Empty,
        );
        set_formula(
            &mut batch_wb.sheets[0],
            r,
            3,
            &format!(r#"=REGEXREPLACE(A{},"INV-(\d{{4}})-(\d{{5}})","$1/$2")"#, r + 1),
            FValue::Empty,
        );
    }
    recalc_all_force(&mut batch_wb);
    for r in [0u32, 1, 500, 4_999, 9_999] {
        assert_eq!(batch_wb.sheets[0].value(r, 1), Value::Bool(true), "row {r} test");
        assert_eq!(
            batch_wb.sheets[0].value(r, 2),
            Value::text(format!("{}.50", r + 100)),
            "row {r} extract"
        );
        assert_eq!(
            batch_wb.sheets[0].value(r, 3),
            Value::text(format!("2026/{r:05} 金额:{}.50元", r + 100)),
            "row {r} replace"
        );
    }
}
