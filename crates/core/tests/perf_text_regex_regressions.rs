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

/// F01: text-growing formulas stop at Excel's 32,767 UTF-16 unit cell limit with `#VALUE!`
/// instead of doubling until an allocation failure aborts the process.
#[test]
fn text_building_chains_and_functions_stop_at_cell_limit_with_value_error() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, txt("x"));
    wb.sheets[0].set(0, 1, txt("x"));
    wb.sheets[0].set(0, 2, txt("x"));
    wb.sheets[0].set(0, 3, txt("x"));
    wb.sheets[0].set(0, 4, txt("\""));
    wb.sheets[0].set(0, 5, txt("x"));
    wb.sheets[0].set(0, 6, txt("😀"));
    for r in 1..40u32 {
        for (c, f) in [
            (0, format!("=A{r}&A{r}")),
            (1, format!("=CONCATENATE(B{r},B{r})")),
            (2, format!(r#"=SUBSTITUTE(C{r},"x","xx")"#)),
            (3, format!("=REPLACE(D{r},1,0,D{r})")),
            (4, format!("=VALUETOTEXT(E{r},1)")),
            (5, format!("=REPLACEB(F{r},1,0,F{r})")),
            (6, format!("=G{r}&G{r}")),
        ] {
            set_formula(&mut wb.sheets[0], r, c, &f, FValue::Empty);
        }
    }
    recalc_all_force(&mut wb);
    for c in [0u32, 1, 2, 3, 5] {
        // Row r (0-based) holds 2^r characters: 2^15 = 32,768 is the first one over the limit.
        assert!(matches!(wb.sheets[0].value(14, c), Value::Text(ref t) if t.len() == 16_384), "col {c}");
        for r in 15..40u32 {
            assert_eq!(wb.sheets[0].value(r, c), Value::Error(ErrKind::Value), "row {r} col {c}");
        }
    }
    // Col 6 starts with 2-unit emoji: row 13 holds 2^13 emojis = 16,384 UTF-16 units; row 14 is 32,768 -> #VALUE!.
    assert!(matches!(wb.sheets[0].value(13, 6), Value::Text(ref t) if t.encode_utf16().count() == 16_384));
    for r in 14..40u32 {
        assert_eq!(wb.sheets[0].value(r, 6), Value::Error(ErrKind::Value), "emoji row {r}");
    }
    // Col 4 (`VALUETOTEXT(...,1)`): len(r) = 3 * 2^r - 2; row 13 is 24,574, row 14 would be 49,150 -> #VALUE!.
    // Row 15 turns #VALUE! back into the literal text "#VALUE!" (Excel semantics) without panicking.
    assert!(matches!(wb.sheets[0].value(13, 4), Value::Text(ref t) if t.len() == 24_574));
    assert_eq!(wb.sheets[0].value(14, 4), Value::Error(ErrKind::Value));
    assert_eq!(wb.sheets[0].value(15, 4), Value::Text("#VALUE!".into()));

    let value = |wb: &Workbook, expr: &str| eval_formula(wb, 0, expr);
    let len = |wb: &Workbook, expr: &str| eval_formula(wb, 0, &format!("=LEN({expr})"));
    for version in [1u32, 2u32] {
        wb.compatibility_version = version;
        for (fits, expected_v1_len, over) in [
            (r#"REPT("a",32766)&"b""#, 32_767.0, r#"REPT("a",32767)&"b""#),
            (r#"REPT("甲",32766)&"乙""#, 32_767.0, r#"REPT("甲",32767)&"乙""#),
            (r#"REPT("😀",16383)&"a""#, 32_767.0, r#"REPT("😀",16383)&"ab""#),
            (r#"CONCATENATE(REPT("甲",32000),REPT("a",767))"#, 32_767.0, r#"CONCATENATE(REPT("甲",32000),REPT("a",768))"#),
            (r#"CONCAT(REPT("甲",32767))"#, 32_767.0, r#"CONCAT(REPT("甲",32767),"乙")"#),
            (r#"TEXTJOIN("-",TRUE,REPT("a",32765),"b")"#, 32_767.0, r#"TEXTJOIN("-",TRUE,REPT("a",32766),"b")"#),
            (r#"TEXTJOIN("",FALSE,REPT("😀",16000),REPT("😀",383),"a")"#, 32_767.0, r#"TEXTJOIN("",FALSE,REPT("😀",16000),REPT("😀",384))"#),
            (r#"REPT("😀",16383)"#, 32_766.0, r#"REPT("😀",16384)"#),
            (r#"REPT("甲",32767)"#, 32_767.0, r#"REPT("甲",32768)"#),
            (r#"SUBSTITUTE(REPT("甲",16383),"甲","乙乙")&"a""#, 32_767.0, r#"SUBSTITUTE(REPT("甲",16384),"甲","乙乙")"#),
            (r#"SUBSTITUTE(REPT("a",32766),"a","bc",5)"#, 32_767.0, r#"SUBSTITUTE(REPT("a",32767),"a","bc",5)"#),
            (r#"REPLACE(REPT("甲",32766),3,0,"乙")"#, 32_767.0, r#"REPLACE(REPT("甲",32767),3,0,"乙")"#),
            (r#"REPLACE(REPT("甲",32767),3,2,"乙乙")"#, 32_767.0, r#"REPLACE(REPT("甲",32767),3,1,"乙乙")"#),
            (r#"REPLACEB(REPT("a",32766),1,0,"b")"#, 32_767.0, r#"REPLACEB(REPT("a",32767),1,0,"b")"#),
            (r#"REPLACEB(REPT("甲",32766),1,0,"乙")"#, 32_767.0, r#"REPLACEB(REPT("甲",32767),1,0,"乙")"#),
            (r#"REPLACEB(REPT("甲",32767),1,2,"乙")"#, 32_767.0, r#"REPLACEB(REPT("甲",32767),1,2,"乙丙")"#),
            (r#"VALUETOTEXT(REPT("a",32765),1)"#, 32_767.0, r#"VALUETOTEXT(REPT("a",32766),1)"#),
            (r#"ARRAYTOTEXT({"甲","乙","丙"}&REPT("a",10920))"#, 32_767.0, r#"ARRAYTOTEXT({"甲","乙","丙"}&REPT("a",10921))"#),
            (r#"ARRAYTOTEXT({"甲","乙"}&REPT("a",16379),1)"#, 32_767.0, r#"ARRAYTOTEXT({"甲","乙"}&REPT("a",16380),1)"#),
        ] {
            // Version 1 counts LEN in UTF-16 units; version 2 counts characters.
            if version == 1 {
                assert_eq!(len(&wb, fits), FValue::number(expected_v1_len), "v{version} {fits}");
            } else {
                assert!(matches!(value(&wb, &format!("={fits}")), FValue::Text(_)), "v{version} {fits}");
            }
            assert_eq!(value(&wb, &format!("={over}")), FValue::Error(ErrKind::Value), "v{version} {over}");
        }
    }
}

/// F18: wildcard lookup/criteria/database functions preserve case-insensitive matching
/// for uppercase patterns and Greek final-sigma (`Σ` <-> `ς`) across linear and indexed paths.
#[test]
fn wildcard_lookups_countif_and_db_preserve_sigma_and_uppercase_semantics() {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];

    // Header row for D* database tests on A1:B101 (100 data rows triggers indexed lookup span >= 64).
    sh.set(0, 0, txt("Key"));
    sh.set(0, 1, txt("Val"));
    for r in 1..=100u32 {
        sh.set(r, 0, txt(&format!("filler_{r}")));
        sh.set(r, 1, Cell { value: Value::Number(r as f64), formula: None });
    }
    // Place special targets both in early (linear small slice A2:B10) and late (indexed A2:B101) rows.
    sh.set(2, 0, txt("σοφος_first"));
    sh.set(2, 1, Cell { value: Value::Number(10.0), formula: None });
    sh.set(3, 0, txt("ΣΟΦΟΣ"));
    sh.set(3, 1, Cell { value: Value::Number(20.0), formula: None });
    sh.set(4, 0, txt("äöü_item"));
    sh.set(4, 1, Cell { value: Value::Number(30.0), formula: None });
    sh.set(5, 0, txt("σοφος*"));
    sh.set(5, 1, Cell { value: Value::Number(40.0), formula: None });
    sh.set(6, 0, txt("alpha_mid_end"));
    sh.set(6, 1, Cell { value: Value::Number(50.0), formula: None });
    sh.set(80, 0, txt("σοφος_last"));
    sh.set(80, 1, Cell { value: Value::Number(800.0), formula: None });
    sh.set(81, 0, txt("ΣΟΦΟΣ_END"));
    sh.set(81, 1, Cell { value: Value::Number(810.0), formula: None });
    sh.set(82, 0, txt("москва_2026"));
    sh.set(82, 1, Cell { value: Value::Number(820.0), formula: None });

    // Criteria tables for DSUM/DCOUNT on D1:D2 (Sigma prefix) and E1:E2 (uppercase Unicode prefix).
    sh.set(0, 3, txt("Key"));
    sh.set(1, 3, txt("ΣΟΦΟΣ"));
    sh.set(0, 4, txt("Key"));
    sh.set(1, 4, txt("ÄÖÜ"));

    // Small linear slice (A2:B10) — exercises linear loops in XLOOKUP/XMATCH/VLOOKUP/MATCH.
    assert_eq!(eval_formula(&wb, 0, r#"=XLOOKUP("ΣΟΦΟΣ*",A2:A10,B2:B10,"miss",2,1)"#), FValue::number(10.0));
    assert_eq!(eval_formula(&wb, 0, r#"=XLOOKUP("ΣΟΦΟΣ*",A2:A10,B2:B10,"miss",2,-1)"#), FValue::number(40.0));
    assert_eq!(eval_formula(&wb, 0, r#"=XLOOKUP("ΣΟΦΟΣ~*",A2:A10,B2:B10,"miss",2,1)"#), FValue::number(40.0));
    assert_eq!(eval_formula(&wb, 0, r#"=XMATCH("*ς",A2:A10,2,1)"#), FValue::number(3.0));
    assert_eq!(eval_formula(&wb, 0, r#"=XLOOKUP("ÄÖÜ*",A2:A10,B2:B10,"miss",2,1)"#), FValue::number(30.0));
    assert_eq!(eval_formula(&wb, 0, r#"=XLOOKUP("ALPHA*END",A2:A10,B2:B10,"miss",2,1)"#), FValue::number(50.0));
    assert_eq!(eval_formula(&wb, 0, r#"=VLOOKUP("ΣΟΦΟΣ*",A2:B10,2,FALSE)"#), FValue::number(10.0));
    assert_eq!(eval_formula(&wb, 0, r#"=VLOOKUP("ΣΟΦΟΣ~*",A2:B10,2,FALSE)"#), FValue::number(40.0));
    assert_eq!(eval_formula(&wb, 0, r#"=VLOOKUP("ÄÖÜ*",A2:B10,2,FALSE)"#), FValue::number(30.0));
    assert_eq!(eval_formula(&wb, 0, r#"=MATCH("Σ?ΦΟΣ",A2:A10,0)"#), FValue::number(3.0));
    assert_eq!(eval_formula(&wb, 0, r#"=MATCH("ALPHA*END",A2:A10,0)"#), FValue::number(6.0));

    // Large indexed slice (A2:B101, span >= 64) — exercises `find_wildcard_fast` & `LookupMap::find_wildcard`.
    assert_eq!(eval_formula(&wb, 0, r#"=XLOOKUP("ΣΟΦΟΣ*",A2:A101,B2:B101,"miss",2,1)"#), FValue::number(10.0));
    assert_eq!(eval_formula(&wb, 0, r#"=XLOOKUP("ΣΟΦΟΣ*",A2:A101,B2:B101,"miss",2,-1)"#), FValue::number(810.0));
    assert_eq!(eval_formula(&wb, 0, r#"=XLOOKUP("*ΟΣ_LAST",A2:A101,B2:B101,"miss",2,1)"#), FValue::number(800.0));
    assert_eq!(eval_formula(&wb, 0, r#"=VLOOKUP("ΣΟΦΟΣ*END",A2:B101,2,FALSE)"#), FValue::number(810.0));
    assert_eq!(eval_formula(&wb, 0, r#"=VLOOKUP("МОСКВА*2026",A2:B101,2,FALSE)"#), FValue::number(820.0));
    assert_eq!(eval_formula(&wb, 0, r#"=MATCH("Σ?ΦΟΣ",A2:A101,0)"#), FValue::number(3.0));

    // COUNTIF / SUMIF with Greek sigma and uppercase patterns.
    assert_eq!(eval_formula(&wb, 0, r#"=COUNTIF(A2:A101,"ΣΟΦΟΣ*")"#), FValue::number(5.0));
    assert_eq!(eval_formula(&wb, 0, r#"=SUMIF(A2:A101,"ΣΟΦΟΣ*",B2:B101)"#), FValue::number(1680.0));
    assert_eq!(eval_formula(&wb, 0, r#"=COUNTIF(A2:A101,"*ΟΣ")"#), FValue::number(1.0));
    assert_eq!(eval_formula(&wb, 0, r#"=COUNTIF(A2:A101,"МОСКВА*")"#), FValue::number(1.0));

    // DCOUNT / DSUM (`CompiledDbMatcher`) with Greek sigma and uppercase prefix criteria.
    assert_eq!(eval_formula(&wb, 0, "=DCOUNT(A1:B101,2,D1:D2)"), FValue::number(5.0));
    assert_eq!(eval_formula(&wb, 0, "=DSUM(A1:B101,2,D1:D2)"), FValue::number(1680.0));
    assert_eq!(eval_formula(&wb, 0, "=DSUM(A1:B101,2,E1:E2)"), FValue::number(30.0));
}
