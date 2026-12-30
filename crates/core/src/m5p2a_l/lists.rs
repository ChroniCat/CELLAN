#![cfg(test)]

use super::*;
use crate::{
    cascade_dv::*,
    dv::{self, DataValidation, DvKind},
};

fn rule(f1: &str, col: u32) -> DataValidation {
    DataValidation {
        kind: DvKind::List,
        f1: f1.into(),
        ranges: vec![(0, col, 0, col)],
        show_error: true,
        ..Default::default()
    }
}

fn options(w: &Workbook, r: u32, c: u32) -> Option<Vec<String>> {
    let d = dv::find(&w.sheet(0).dv, r, c)?;
    dv::list_items_wb(w, 0, d, r, c)
}

fn cascade(
    k: &str,
    p1: &str,
    p2: &str,
    l21: &str,
    l22: &str,
    third: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut w = Workbook::new_blank();
    for (r, a, b, c) in [(0, p1, l21, "K"), (1, p2, l22, third.unwrap_or(""))] {
        put(&mut w, r, 8, Value::text(a));
        put(&mut w, r, 9, Value::text(b));
        if !c.is_empty() {
            put(&mut w, r, 10, Value::text(c));
        }
    }
    let tree = build_tree_from_detail(
        &w,
        &DetailSourceSpec {
            sheet: 0,
            rect: (0, 8, 1, 10),
            has_header: false,
            col_l1: 8,
            col_l2: 9,
            col_l3: third.map(|_| 10),
        },
    )
    .unwrap();
    assert_eq!(tree.level1_count(), 2);
    let opts = CascadeApplyOptions {
        target_sheet: 0,
        range_l1: (4, 1, 7, 1),
        range_l2: (4, 2, 7, 2),
        range_l3: third.map(|_| (4, 3, 7, 3)),
        helper: CascadeHelperPlacement::NewHiddenSheet {
            name: "List".into(),
        },
        cascade_clear: true,
        pill_style: false,
        allow_blank: true,
        show_dropdown: true,
    };
    let (intent, _) = plan_cascade_validation(&w, &tree, &opts)?;
    put(&mut w, 4, 1, Value::text(p2));
    put(&mut w, 4, 2, Value::text(l22));
    let (delta, _) = intent.apply(&mut w).unwrap();
    let col = if third.is_some() { 3 } else { 2 };
    let before = options(&w, 4, col).unwrap_or_default();
    delta.replay(&mut w, false).unwrap();
    assert!(w.sheet(0).dv.is_empty());
    delta.replay(&mut w, true).unwrap();
    assert_eq!(options(&w, 4, col).unwrap_or_default(), before);
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("cascade.xlsx");
    xlsx::save_atomic(&p, &w).unwrap();
    let reopened = xlsx::load(&p).unwrap();
    assert_eq!(options(&reopened, 4, col).unwrap_or_default(), before);
    sample(k, &p);
    Ok(before)
}
#[test]
fn m5p2a_l_409_ambiguous_parent_labels_are_rejected_before_applying() {
    assert_eq!(
        cascade("409-distinct", "ABC", "XYZ", "X", "Y", None).unwrap(),
        ["Y"]
    );
    let err = cascade("409-case", "ABC", "abc", "X", "Y", None).unwrap_err();
    assert!(err.contains("abc"), "{err}");
}
#[test]
fn m5p2a_l_411_validate_the_escaped_match_key_only_for_fallback() {
    assert_eq!(
        cascade("411-at-limit", "ABC", &"b".repeat(255), "X", "Y", None).unwrap(),
        ["Y"]
    );
    assert_eq!(
        cascade("411-direct", "ABC", &"*".repeat(130), "X", "Y", None).unwrap(),
        ["Y"]
    );
    for (a, b, third) in [
        ("b".repeat(256), "Y".into(), None),
        ("b".repeat(150), "y".repeat(120), Some("J")),
        ("?\"".repeat(86), "Y".into(), None),
    ] {
        let err = cascade("411-over-limit", "ABC", &a, "X", &b, third).unwrap_err();
        assert!(err.contains("255"), "{err}");
    }
}
#[test]
fn m5p2a_l_412_an_empty_child_group_cannot_borrow_another_groups_name() {
    assert_eq!(
        cascade("412-populated", "A_B", "A", "C", "B_C", Some("J")).unwrap(),
        ["J"]
    );
    let actual = cascade("412-empty", "A_B", "A", "C", "B_C", Some("")).unwrap();
    assert!(actual.is_empty(), "{actual:?}");
}

#[test]
fn m5p2a_l_322_portable_dropdown_counts_nonempty_source_rows_before_deduplication() {
    let dir = tempfile::tempdir().unwrap();
    let mut w = Workbook::new_blank();
    for i in 0..32767 {
        put(
            &mut w,
            i,
            0,
            Value::text(if i % 2 == 0 { "Red" } else { "Blue" }),
        );
    }
    put(&mut w, 0, 1, Value::text("Red"));
    let mut dv = rule("$A$1:$A$32767", 1);
    dv.multi_select = true;
    w.sheet_mut(0).dv.push(dv);
    w.sheet_mut(0).dv_dirty = true;
    let path = dir.path().join("multi.xlsx");
    let result = crate::excel_multiselect_file::export(&w, &path);
    assert!(
        result.is_err() && !path.exists(),
        "32767 repeated rows exported: {result:?}"
    );
    assert!(format!("{:#}", result.unwrap_err()).contains("32766"));
    put(&mut w, 1, 0, Value::Empty);
    assert_eq!(crate::excel_multiselect_file::export(&w, &path).unwrap(), 1);
    let reopened = xlsx::load(&path).unwrap();
    assert!(
        options(&reopened, 0, 1)
            .unwrap()
            .iter()
            .any(|s| s.contains("Blue"))
    );
    sample("322-at-limit", &path);
    let path = dir.path().join("small.xlsx");
    w.sheet_mut(0).dv[0].f1 = "$A$1:$A$4".into();
    crate::excel_multiselect_file::export(&w, &path).unwrap();
    sample("322-small", &path);
}
#[test]
fn m5p2a_l_427_alternating_function_and_name_cycles_are_invalid_sources() {
    let mut wb = Workbook::new_blank();
    put(&mut wb, 0, 0, Value::text("ok"));
    for (n, f) in [
        ("LoopSelf", "=SORT(LoopSelf)"),
        ("AliasFirst", "=UNIQUE(AliasSecond)"),
        ("AliasSecond", "=SORT(AliasFirst)"),
        ("Choices", "=SORT(UNIQUE($A$1:$A$2))"),
    ] {
        wb.names.push((n.into(), None, f.into()));
    }
    for name in ["=LoopSelf", "=AliasFirst", "=AliasSecond"] {
        let dv = rule(name, 1);
        assert!(dv::list_items_wb(&wb, 0, &dv, 0, 1).is_none(), "{name}");
        assert!(
            dv::cached_list_set_wb(&wb, 0, &dv, 0, 1).is_none(),
            "{name}"
        );
    }
    assert_eq!(
        dv::list_items_wb(&wb, 0, &rule("=Choices", 1), 0, 1).unwrap(),
        ["ok"]
    );
}
#[test]
fn m5p2a_l_424_bulk_list_validation_matches_percentage_and_date_input() {
    let mut wb = Workbook::new_blank();
    for (c, format, n, label) in [
        (0, "0%", 0.13, "13%"),
        (1, "yyyy-mm-dd", 45658., "2025-01-01"),
        (2, "General", 13., "13"),
    ] {
        put(&mut wb, 0, c, Value::Number(n));
        let sid = wb.styles.intern(crate::style::CellStyle {
            format: format.into(),
            ..Default::default()
        });
        wb.sheet_mut(0).set_style(0, c, sid);
        wb.sheet_mut(0)
            .dv
            .push(rule(&format!("\"{label},other\""), c));
    }
    wb.sheet_mut(0).dv_dirty = true;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("formatted.xlsx");
    xlsx::save_atomic(&path, &wb).unwrap();
    let wb = xlsx::load(&path).unwrap();
    for c in 0..3 {
        let d = dv::find(&wb.sheet(0).dv, 0, c).unwrap();
        let v = wb.sheet(0).value(0, c);
        assert!(dv::validate_wb(
            &wb,
            0,
            d,
            &v,
            0,
            c,
            |_, _, _| unreachable!()
        ));
        let mut pass = dv::ListMembership::new(&wb, 0, d);
        assert_eq!(pass.contains(&v, 0, c), Some(true), "col={c}");
        assert_eq!(pass.contains(&Value::Number(902.), 0, c), Some(false));
    }
}
#[test]
fn m5p2a_l_262_an_input_only_message_survives_unrelated_validation_changes() {
    let mut wb = Workbook::new_blank();
    let prompt = DataValidation {
        kind: DvKind::Any,
        show_prompt: true,
        prompt_title: "Budget".into(),
        prompt_msg: "Trial entry".into(),
        ranges: vec![(0, 0, 0, 0)],
        ..Default::default()
    };
    wb.sheet_mut(0).dv = vec![prompt, rule("\"A,B\"", 1)];
    wb.sheet_mut(0).dv_dirty = true;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("prompt.xlsx");
    xlsx::save_atomic(&path, &wb).unwrap();
    sample("262-prompt", &path);
    let mut wb = xlsx::load(&path).unwrap();
    let d = dv::find(&wb.sheet(0).dv, 0, 0).expect("A1 input message lost");
    assert!(d.show_prompt && d.prompt_title == "Budget" && d.prompt_msg == "Trial entry");
    wb.sheet_mut(0).dv.retain(|r| r.kind != DvKind::Any);
    wb.sheet_mut(0).dv_dirty = true;
    xlsx::save_atomic(&path, &wb).unwrap();
    assert!(dv::find(&xlsx::load(&path).unwrap().sheet(0).dv, 0, 0).is_none());
}
#[test]
fn m5p2a_l_171_mixed_validation_sources_keep_their_first_matching_rule() {
    for cross_first in [true, false] {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(Sheet::new("Options"));
        for (r, v) in [(0, "A"), (1, "B")] {
            wb.sheet_mut(1).set(
                r,
                0,
                Cell {
                    value: Value::text(v),
                    formula: None,
                },
            );
        }
        let mut rules = vec![rule("Options!$A$1:$A$2", 0), rule("\"X,Y\"", 0)];
        if !cross_first {
            rules.reverse();
        }
        rules.push(rule("\"Z,T\"", 3));
        wb.sheet_mut(0).dv = rules;
        wb.sheet_mut(0).dv_dirty = true;
        let expected = options(&wb, 0, 0).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("precedence.xlsx");
        xlsx::save_atomic(&path, &wb).unwrap();
        for _ in 0..2 {
            wb = xlsx::load(&path).unwrap();
            assert_eq!(options(&wb, 0, 0).unwrap(), expected);
            wb.sheet_mut(0).dv_dirty = true;
            xlsx::save_atomic(&path, &wb).unwrap();
        }
        sample(
            if cross_first {
                "171-first-cross"
            } else {
                "171-first-local"
            },
            &path,
        );
    }
}
