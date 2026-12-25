use sheetcore::Workbook;
use sheetcore::formula::{FValue, eval_formula};

fn eval(formula: &str) -> FValue {
    eval_formula(&Workbook::new_blank(), 0, formula)
}

fn array(rows: usize, cols: usize, formula: &str) -> Vec<String> {
    let FValue::Array(array) = eval(formula) else {
        panic!("expected an array from {formula}");
    };
    assert_eq!((array.rows, array.cols), (rows, cols), "{formula}");
    array.data.iter().map(FValue::display).collect()
}

#[test]
fn assertions_and_backreferences_in_all_three_functions() {
    for (subject, pattern, extracted, replaced) in [
        ("xxfoo", "(?<=xx)foo", "foo", "xx#"),
        ("fooBAR", "foo(?=BAR)", "foo", "#BAR"),
        ("fooBAR", "foo(?!baz)", "foo", "#BAR"),
        ("abcabc", r"(abc)\1", "abcabc", "#"),
    ] {
        let args = format!(r#""{subject}","{pattern}""#);
        assert_eq!(eval(&format!("=REGEXTEST({args})")), FValue::Bool(true));
        assert_eq!(eval(&format!("=REGEXEXTRACT({args})")).display(), extracted);
        assert_eq!(
            eval(&format!("=REGEXREPLACE({args},\"#\")")).display(),
            replaced
        );
    }
    let formula = r#"=LET(actual,TOROW(REGEXEXTRACT("7kg 8m 19kg","[0-9]+(?=kg)",1,0)),IF(AND(ROWS(actual)=1,COLUMNS(actual)=2),SUMPRODUCT(--(actual={"7","19"})),-1))"#;
    assert_eq!(eval(formula), FValue::Number(2.0));
}

#[test]
fn utf_captures_case_and_replacement_occurrence() {
    assert_eq!(
        array(
            1,
            2,
            r#"=REGEXEXTRACT("甲甲 蓝","(?<word>\p{Han})\k<word>(Z)?",2)"#
        ),
        ["甲", ""]
    );
    assert_eq!(eval(r#"=REGEXTEST("a","(*UTF)^A$",1)"#), FValue::Bool(true));
    assert_eq!(eval(r#"=REGEXTEST("a","(*UTF)^A$")"#), FValue::Bool(false));
    assert_eq!(
        eval(r#"=REGEXTEST("abcac","(abc)\1")"#),
        FValue::Bool(false)
    );
    assert_eq!(
        eval(r#"=REGEXEXTRACT("foobaz","foo(?!baz)")"#).display(),
        "#N/A"
    );
    assert_eq!(
        eval(r#"=REGEXREPLACE("a1b2c3","([a-z])(\d)","$2$1",2)"#).display(),
        "a12bc3"
    );
    assert_eq!(
        eval(r#"=REGEXREPLACE("a1b2c3","(?<letter>[a-z])(\d)","$2${letter}",-2)"#).display(),
        "a12bc3"
    );
    assert_eq!(
        eval(r#"=REGEXREPLACE("abcabc","(abc)\1","$$-$1-$0")"#).display(),
        "$-abc-abcabc"
    );
    assert_eq!(
        eval(r#"=REGEXREPLACE("aba","a","X",-1E25)"#).display(),
        "aba"
    );
    assert_eq!(eval(r#"=REGEXREPLACE("aba","x","X",-1)"#).display(), "aba");
}

#[test]
fn empty_matches_advance_on_unicode_boundaries_and_retry_nonempty_alternatives() {
    // Excel 365 REGEXEXTRACT return_mode=1 spills all matches horizontally across columns (1×N).
    assert_eq!(
        array(1, 2, r#"=REGEXEXTRACT("DylanWilliams","[A-Z][a-z]+",1)"#),
        ["Dylan", "Williams"]
    );
    assert_eq!(array(1, 2, r#"=REGEXEXTRACT("aa","a\K",1)"#), ["", ""]);
    assert_eq!(
        array(1, 3, r#"=REGEXEXTRACT("🙂","(?=.)|.|$",1)"#),
        ["", "🙂", ""]
    );
    assert_eq!(
        eval(r#"=REGEXREPLACE("🙂","(?=.)|.|$","X")"#).display(),
        "XXX"
    );
    assert_eq!(
        eval(r#"=REGEXREPLACE("🙂","(?=.)|.|$","X",2)"#).display(),
        "X"
    );
    assert_eq!(
        eval(r#"=REGEXREPLACE("🙂","(?=.)|.|$","X",-1)"#).display(),
        "🙂X"
    );
    assert_eq!(eval(r#"=REGEXREPLACE("🙂z","","|")"#).display(), "|🙂|z|");
    assert_eq!(
        array(1, 2, "=REGEXEXTRACT(CHAR(13)&CHAR(10),\"(*CRLF)(?=)\",1)"),
        ["", ""]
    );
}

#[test]
fn malformed_patterns_and_bounded_runtime_and_output() {
    for formula in [
        r#"=REGEXTEST("a","(")"#,
        r#"=REGEXEXTRACT("a","(")"#,
        r#"=REGEXREPLACE("a","(","x")"#,
    ] {
        assert_eq!(eval(formula).display(), "#VALUE!");
    }
    let pattern = "(*NO_START_OPT)(*NO_AUTO_POSSESS)^(a|aa)+$";
    let subject = format!("{}b", "a".repeat(40));
    for formula in [
        format!(r#"=REGEXTEST("{subject}","{pattern}")"#),
        format!(r#"=REGEXEXTRACT("{subject}","{pattern}")"#),
        format!(r#"=REGEXREPLACE("{subject}","{pattern}","x")"#),
    ] {
        assert_eq!(eval(&formula).display(), "#VALUE!");
    }
    assert_eq!(
        eval(r#"=REGEXREPLACE(REPT("a",1000),"a",REPT("b",40))"#).display(),
        "#VALUE!"
    );
    assert_eq!(
        eval(r#"=LEN(REGEXREPLACE(REPT("a",1000),"a","bb"))"#),
        FValue::Number(2000.0)
    );
    // A capture splitting one UTF-8 character cannot be a spreadsheet string.
    assert_eq!(eval(r#"=REGEXEXTRACT("🙂","\C")"#).display(), "#VALUE!");
    assert_eq!(eval(r#"=REGEXREPLACE("🙂","\C","x")"#).display(), "#VALUE!");
    assert_eq!(eval(r#"=REGEXREPLACE("🙂","\C{4}","x")"#).display(), "x");
    // Every individual lookahead succeeds within its own backtracking limit.
    // The shared evaluation budget also covers the entire global search.
    assert_eq!(
        eval(r#"=REGEXREPLACE(REPT("a",10000),"(?=(?:a(?C)){250})","x")"#).display(),
        "#VALUE!"
    );
}
