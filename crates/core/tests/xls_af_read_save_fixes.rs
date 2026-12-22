//! Regression tests for M1-M4.1 review fixes owned by `af-read-save`:
//! - Issue 10: Custom AutoFilter `Eq "abc"` case-insensitivity across `.xls` save/reopen/reapply
//! - Sec 6.2: Dual-condition AutoFilter `>= 20 AND <= 10` must NOT invert into `[10, 20]`
//! - Issue 11: Linear O(N + M) hidden-row separation in `xls_read` on 65,535 alternating hidden rows
//! - Issue 12: Async BIFF8 `SaveReceipt::apply_to` must NOT clear metadata dirty flags or same-cell
//!   `style_edits` modified after the save snapshot was captured

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule};
use sheetcore::dv::{DataValidation, DvKind, DvOp};
use sheetcore::formula::recalc_all_force;
use sheetcore::hyperlinks::Hyperlink;
use sheetcore::model::{Cell, CellRef, Value, Workbook};
use sheetcore::sort_filter::{CmpOp, Criterion, Filter};
use sheetcore::structural::{Structural, apply_structural_wb};
use sheetcore::xlsx;

const FIXTURE_RECON: &str = "tests/fixtures/xls-m0/wps_recon_attendance.xls";
const FIXTURE_INVOICE: &str = "tests/fixtures/xls-m0/wps_invoice_ledger.xls";

fn txt(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}

#[test]
fn issue_10_custom_autofilter_eq_preserves_case_insensitivity_after_xls_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("issue10_case_eq.xls");

    // Exact repro: A1=Name, A2=ABC, A3=abc, A4=xyz, custom filter `Eq "abc"`.
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, txt("Name"));
        sh.set(1, 0, txt("ABC"));
        sh.set(2, 0, txt("abc"));
        sh.set(3, 0, txt("xyz"));

        let mut f = Filter::new(0, 0, 3, 0);
        f.criteria.insert(0, Criterion::new(CmpOp::Eq, "abc"));
        sh.filter = Some(f);
        sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);
    }

    // Before save: ABC (row 1) & abc (row 2) shown, xyz (row 3) hidden.
    assert!(!wb.sheets[0].hidden_rows.contains(&1), "ABC must be visible before save");
    assert!(!wb.sheets[0].hidden_rows.contains(&2), "abc must be visible before save");
    assert!(wb.sheets[0].hidden_rows.contains(&3), "xyz must be hidden before save");

    xlsx::save_atomic(&path, &wb).expect("save .xls with Eq abc filter");
    let (mut loaded, diag) = xlsx::load_diag(&path).expect("reload .xls");
    assert!(!diag.has_fatal(), "unexpected fatal diag: {}", diag.summary());

    // Immediately after load AND after explicit reapply of the filter:
    // ABC (row 1) & abc (row 2) MUST stay visible, xyz (row 3) MUST stay hidden!
    let reapplied = loaded.sheets[0].filtered_rows(&loaded.styles, loaded.date_system);
    assert!(!reapplied.contains(&1), "ABC must remain visible after .xls reopen & reapply");
    assert!(!reapplied.contains(&2), "abc must remain visible after .xls reopen & reapply");
    assert!(reapplied.contains(&3), "xyz must stay hidden after .xls reopen & reapply");
    assert_eq!(loaded.sheets[0].hidden_rows, reapplied);

    // Also verify two-value OR custom filter `Eq "abc" OR Eq "XYZ"` across a second save/reload.
    {
        let sh = &mut loaded.sheets[0];
        let flt = sh.filter.as_mut().unwrap();
        flt.allows.clear();
        flt.criteria.insert(
            0,
            Criterion::compound(CmpOp::Eq, "abc", false, CmpOp::Eq, "XYZ"),
        );
        sh.hidden_rows = sh.filtered_rows(&loaded.styles, loaded.date_system);
        assert!(sh.hidden_rows.is_empty(), "ABC, abc, and xyz all match Eq abc OR Eq XYZ");
    }
    xlsx::save_atomic(&path, &loaded).expect("re-save .xls with compound OR filter");
    let (reloaded, diag2) = xlsx::load_diag(&path).unwrap();
    assert!(!diag2.has_fatal(), "unexpected fatal diag: {}", diag2.summary());
    let reapplied2 = reloaded.sheets[0].filtered_rows(&reloaded.styles, reloaded.date_system);
    assert!(
        reapplied2.is_empty(),
        "ABC, abc, and xyz must all stay visible after 2-value OR .xls roundtrip & reapply: {reapplied2:?}"
    );
}

#[test]
fn numeric_custom_equality_and_checkbox_keys_stay_distinct_in_xls_and_xlsx() {
    let dir = tempfile::tempdir().unwrap();
    for ext in ["xls", "xlsx"] {
        for (case, criterion, keys, visible) in [
            ("eq", Some(Criterion::new(CmpOp::Eq, "1")), vec![], vec![1, 2, 4]),
            ("padded", Some(Criterion::new(CmpOp::Eq, "01")), vec![], vec![1, 2, 4]),
            ("exp", Some(Criterion::new(CmpOp::Eq, "1e0")), vec![], vec![1, 2, 4]),
            ("or", Some(Criterion::compound(CmpOp::Eq, "1", false, CmpOp::Eq, "2")),
                vec![], vec![1, 2, 3, 4]),
            ("mixed", Some(Criterion::compound(CmpOp::Eq, "other", false, CmpOp::Eq, "1")),
                vec![], vec![1, 2, 4, 5]),
            ("checkbox", None, vec!["1"], vec![1]),
            ("padded_checkbox", None, vec!["01"], vec![2]),
            ("two_checkboxes", None, vec!["1", "2"], vec![1, 3]),
        ] {
            let mut wb = Workbook::new_blank();
            let sh = &mut wb.sheets[0];
            for (i, cell) in [txt("Item"), num(1.0), txt("01"), num(2.0), txt("1.00"), txt("other")]
                .into_iter().enumerate()
            {
                sh.set(i as u32, 0, cell);
            }
            let mut filter = Filter::new(0, 0, 5, 0);
            if let Some(criterion) = criterion {
                filter.criteria.insert(0, criterion);
            } else {
                filter.allows.insert(0, keys.into_iter().map(str::to_owned).collect());
            }
            sh.filter = Some(filter);
            sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);
            let expected = sh.hidden_rows.clone();
            assert_eq!((1..=5).filter(|r| !expected.contains(r)).collect::<Vec<_>>(), visible);

            let other = if ext == "xls" { "xlsx" } else { "xls" };
            for (round, format) in [ext, ext, other].into_iter().enumerate() {
                let path = dir.path().join(format!("{case}-{ext}-{round}.{format}"));
                xlsx::save_atomic(&path, &wb).unwrap();
                let (loaded, diag) = xlsx::load_diag(&path).unwrap();
                assert!(!diag.has_fatal(), "{case}.{ext}: {}", diag.summary());
                let sh = &loaded.sheets[0];
                assert_eq!(sh.hidden_rows, expected, "{case}.{ext} saved rows, round {round}");
                assert_eq!(
                    sh.filtered_rows(&loaded.styles, loaded.date_system), expected,
                    "{case}.{ext} reapply, round {round}"
                );
                wb = loaded;
            }
        }
    }
}

#[test]
fn sec_6_2_inverted_dual_condition_autofilter_does_not_flip_to_between() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sec6_2_inverted_between.xls");

    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, txt("NumGeLe"));
        sh.set(0, 1, txt("NumLeGe"));
        sh.set(0, 2, txt("TextGeLe"));
        sh.set(0, 3, txt("ValidBetween"));
        for (i, &(n, t)) in [
            (5.0, "a"),
            (10.0, "m"),
            (15.0, "n"),
            (20.0, "y"),
            (25.0, "z"),
        ]
        .iter()
        .enumerate()
        {
            let r = (i + 1) as u32;
            sh.set(r, 0, num(n));
            sh.set(r, 1, num(n));
            sh.set(r, 2, txt(t));
            sh.set(r, 3, num(n));
        }

        // Test col 0 alone first: `>= 20 AND <= 10` is impossible -> hides ALL 5 data rows.
        let mut f = Filter::new(0, 0, 5, 3);
        f.criteria.insert(
            0,
            Criterion::compound(CmpOp::Ge, "20", true, CmpOp::Le, "10"),
        );
        f.criteria.insert(
            1,
            Criterion::compound(CmpOp::Le, "10", true, CmpOp::Ge, "20"),
        );
        f.criteria.insert(
            2,
            Criterion::compound(CmpOp::Ge, "z", true, CmpOp::Le, "a"),
        );
        f.criteria.insert(
            3,
            Criterion::compound(CmpOp::Ge, "10", true, CmpOp::Le, "20"),
        );
        sh.filter = Some(f);
        sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);
    }

    assert_eq!(
        wb.sheets[0].hidden_rows.len(),
        5,
        "impossible >= 20 AND <= 10 must hide all 5 data rows before save"
    );

    xlsx::save_atomic(&path, &wb).expect("save .xls with inverted Ge/Le filter");
    let (loaded, diag) = xlsx::load_diag(&path).expect("reload .xls");
    assert!(!diag.has_fatal(), "unexpected fatal diag: {}", diag.summary());

    let lf = loaded.sheets[0].filter.as_ref().expect("filter must be decoded");
    assert_eq!(
        lf.criteria.get(&0),
        Some(&Criterion::compound(CmpOp::Ge, "20", true, CmpOp::Le, "10")),
        ">= 20 AND <= 10 must NOT collapse into Between(20, 10)"
    );
    assert_eq!(
        lf.criteria.get(&1),
        Some(&Criterion::compound(CmpOp::Le, "10", true, CmpOp::Ge, "20")),
        "<= 10 AND >= 20 must NOT collapse into Between(20, 10)"
    );
    assert_eq!(
        lf.criteria.get(&2),
        Some(&Criterion::compound(CmpOp::Ge, "z", true, CmpOp::Le, "a")),
        ">= z AND <= a must NOT collapse into Between(z, a)"
    );
    assert_eq!(
        lf.criteria.get(&3),
        Some(&Criterion::between("10", "20")),
        "ordered >= 10 AND <= 20 should still decode as Between(10, 20)"
    );

    // Evaluate col 0 independently after reload: MUST hide ALL 5 rows (10, 15, 20 included!).
    let mut f_col0 = Filter::new(0, 0, 5, 0);
    f_col0.criteria.insert(0, lf.criteria[&0].clone());
    assert_eq!(
        f_col0.hidden_rows(&loaded.sheets[0]),
        HashSet::from([1, 2, 3, 4, 5]),
        "reapplied >= 20 AND <= 10 must stay empty (not invert to [10, 20])"
    );

    // Evaluate col 3 independently after reload: MUST keep 10, 15, 20 (rows 2, 3, 4) and hide 5, 25 (rows 1, 5).
    let mut f_col3 = Filter::new(0, 0, 5, 3);
    f_col3.criteria.insert(3, lf.criteria[&3].clone());
    assert_eq!(
        f_col3.hidden_rows(&loaded.sheets[0]),
        HashSet::from([1, 5]),
        "valid Between(10, 20) must keep rows 2, 3, 4 and hide rows 1, 5"
    );
}

#[test]
fn issue_11_xls_load_65535_alternating_hidden_rows_is_linear_and_exact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("issue11_65535_alternating_hidden.xls");

    // 65,535 rows total (row 0 header + rows 1..=65_534 data), producing ~32,767 alternating
    // single-row intervals in both `filtered_rows` (odd rows) and `hidden_rows_user` (rows % 4 == 2).
    // With the old O(N * M) nested loops this took ~1 billion inner iterations.
    let last_row = 65_534u32;
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, txt("Status"));
        let mut user_hidden_intervals = Vec::with_capacity(16_384);
        for r in 1..=last_row {
            let label = if r % 2 == 1 { "hide" } else { "keep" };
            sh.set(r, 0, txt(label));
            if r % 4 == 2 {
                user_hidden_intervals.push((r, r));
            }
        }
        let mut f = Filter::new(0, 0, last_row, 0);
        f.allows.insert(0, HashSet::from(["keep".to_owned()]));
        sh.filter = Some(f);
        sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);
        sh.hidden_rows_user = sheetcore::layout::HiddenIndices::from_intervals(user_hidden_intervals);
    }

    assert_eq!(wb.sheets[0].hidden_rows.len(), 32_767);
    assert_eq!(wb.sheets[0].hidden_rows_user.len(), 16_384);

    xlsx::save_atomic(&path, &wb).expect("save 65535-row alternating-hidden .xls");

    let t0 = Instant::now();
    let (loaded, diag) = xlsx::load_diag(&path).expect("load 65535-row alternating-hidden .xls");
    let elapsed = t0.elapsed();
    assert!(!diag.has_fatal(), "unexpected fatal diag: {}", diag.summary());

    let sh = &loaded.sheets[0];
    assert_eq!(
        sh.hidden_rows.len(),
        32_767,
        "all 32,767 odd filter-hidden rows must land in hidden_rows"
    );
    assert_eq!(
        sh.hidden_rows_user.len(),
        16_384,
        "all 16,384 manually hidden r%4==2 rows must remain in hidden_rows_user"
    );
    // Spot-check partition invariants: disjoint and union == on-disk hidden bit.
    for r in [1u32, 2, 3, 4, 1001, 1002, 1003, 1004, 65_531, 65_532, 65_533, 65_534] {
        let expect_filter = r % 2 == 1;
        let expect_user = r % 4 == 2;
        assert_eq!(sh.hidden_rows.contains(&r), expect_filter, "row {r} hidden_rows");
        assert_eq!(
            sh.hidden_rows_user.contains(&r),
            expect_user,
            "row {r} hidden_rows_user"
        );
    }
    assert!(
        elapsed < Duration::from_secs(10),
        "loading 65,535 alternating hidden rows took {elapsed:?} (should be linear, not quadratic)"
    );
}

#[test]
fn issue_12_async_biff8_save_receipt_preserves_post_snapshot_dv_cf_hyperlink_names_and_style_edits() {
    assert!(!sheetcore::office_compat::enabled());
    let recon_src = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE_RECON);
    let invoice_src = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE_INVOICE);
    let dir = tempfile::tempdir().unwrap();

    // Variant A (exact repro on `wps_recon_attendance.xls`):
    // InsertRows sets `dv_dirty=true` -> capture snapshot -> edit `live.sheets[0].dv` ->
    // save snapshot -> `receipt.apply_to(&mut live)` -> `dv_dirty` & `live.dirty` MUST remain true,
    // unchanged dirty flags (`cf_dirty`, `filter_dirty`, `layout_dirty`) MUST be cleared, and Save #2
    // MUST reject cleanly leaving disk bytes untouched!
    {
        let work = dir.path().join("issue12_recon_post_snapshot_dv.xls");
        std::fs::copy(&recon_src, &work).unwrap();

        let (mut live, _diag) = xlsx::load_diag(&work).unwrap();
        assert!(live.biff8_source.is_some());
        apply_structural_wb(&mut live, 0, &Structural::InsertRows { at: 10, n: 1 });
        recalc_all_force(&mut live);
        assert!(
            live.sheets[0].dv_dirty && live.sheets[0].cf_dirty && live.sheets[0].filter_dirty,
            "InsertRows on 对账单 must mark dv_dirty, cf_dirty, filter_dirty"
        );

        let snap = live.clone();
        live.dirty = false;

        // Post-snapshot edit to `live.sheets[0].dv` while async save is in flight
        live.sheets[0].dv.push(DataValidation {
            ranges: vec![(4, 2, 10, 2)],
            kind: DvKind::Whole,
            op: DvOp::Between,
            f1: "1".into(),
            f2: "9999".into(),
            ..Default::default()
        });
        live.sheets[0].dv_dirty = true;
        live.dirty = true;

        let receipt = xlsx::save_atomic_with_receipt(&work, &snap)
            .expect("Save #1 from structural snapshot must succeed");
        let saved_bytes = std::fs::read(&work).unwrap();

        receipt.apply_to(&mut live);

        assert!(live.biff8_row_ops.is_empty(), "committed row ops prefix should drain");
        assert!(
            live.sheets[0].dv_dirty,
            "post-snapshot DV edit MUST NOT be cleared by SaveReceipt::apply_to"
        );
        assert!(
            live.dirty,
            "post-snapshot DV edit MUST keep live.dirty = true after SaveReceipt::apply_to"
        );
        assert!(
            !live.sheets[0].cf_dirty,
            "unchanged cf_dirty committed in snapshot must be cleared"
        );
        assert!(
            !live.sheets[0].filter_dirty,
            "unchanged filter_dirty committed in snapshot must be cleared"
        );
        assert!(
            !live.sheets[0].layout_dirty,
            "unchanged layout_dirty committed in snapshot must be cleared"
        );

        // Save #2 MUST reject because DV changed vs disk, with `dv_dirty` STILL true for UI guidance!
        let err = xlsx::save_atomic_with_receipt(&work, &live)
            .expect_err("Save #2 with post-snapshot DV edit must reject in-place .xls writeback");
        let err_msg = format!("{err:#}");
        assert!(
            err_msg.contains("原包写回只接受")
                || err_msg.contains("原包结构写回只接受")
                || err_msg.contains("工作簿的保护、设置或对象已改变"),
            "unexpected BIFF8 DV rejection message: {err_msg}"
        );
        assert!(live.sheets[0].dv_dirty, "dv_dirty must stay true for format_save_error_detail");
        assert_eq!(
            std::fs::read(&work).unwrap(),
            saved_bytes,
            "rejected Save #2 must not alter on-disk .xls bytes"
        );
    }

    // Variant B: post-snapshot CF edit on `wps_recon_attendance.xls`
    {
        let work = dir.path().join("issue12_recon_post_snapshot_cf.xls");
        std::fs::copy(&recon_src, &work).unwrap();

        let (mut live, _) = xlsx::load_diag(&work).unwrap();
        apply_structural_wb(&mut live, 0, &Structural::InsertRows { at: 10, n: 1 });
        recalc_all_force(&mut live);
        assert!(live.sheets[0].cf_dirty && live.sheets[0].dv_dirty);

        let snap = live.clone();
        live.dirty = false;

        live.sheets[0].cf.blocks.push(CfBlock {
            ranges: vec![(4, 0, 10, 0)],
            rules: vec![CfRule {
                kind: CfKind::CellIs {
                    op: CfOp::Greater,
                    a: "100".into(),
                    b: String::new(),
                    dxf: 0,
                },
                stop: false,
                priority: 99,
            }],
            pivot: false,
        });
        live.sheets[0].cf_dirty = true;

        let receipt = xlsx::save_atomic_with_receipt(&work, &snap).unwrap();
        receipt.apply_to(&mut live);

        assert!(live.sheets[0].cf_dirty, "post-snapshot CF edit must keep cf_dirty = true");
        assert!(live.dirty, "post-snapshot CF edit must keep wb.dirty = true");
        assert!(!live.sheets[0].dv_dirty, "unchanged dv_dirty must be cleared");
        assert!(
            xlsx::save_atomic_with_receipt(&work, &live).is_err(),
            "Save #2 with post-snapshot CF edit must reject"
        );
    }

    // Variant C: post-snapshot Hyperlink edit on `wps_invoice_ledger.xls`
    {
        let work = dir.path().join("issue12_invoice_post_snapshot_hyperlink.xls");
        std::fs::copy(&invoice_src, &work).unwrap();

        let (mut live, _) = xlsx::load_diag(&work).unwrap();
        apply_structural_wb(&mut live, 0, &Structural::InsertRows { at: 10, n: 1 });
        recalc_all_force(&mut live);

        let snap = live.clone();
        live.dirty = false;

        live.sheets[0].hyperlinks.insert(
            (5, 0),
            Hyperlink {
                target: "https://example.com/post-snapshot".into(),
                tooltip: "Post Snapshot".into(),
                external: true,
                ..Default::default()
            },
        );
        live.sheets[0].hyperlinks_dirty = true;

        let receipt = xlsx::save_atomic_with_receipt(&work, &snap).unwrap();
        receipt.apply_to(&mut live);

        assert!(
            live.sheets[0].hyperlinks_dirty,
            "post-snapshot hyperlink edit must keep hyperlinks_dirty = true"
        );
        assert!(live.dirty, "post-snapshot hyperlink edit must keep wb.dirty = true");
        // HLINK records are re-encoded in place, so Save #2 must write the edit and lose no other link.
        let links = |wb: &Workbook| -> std::collections::BTreeMap<(u32, u32), Hyperlink> {
            wb.sheets[0].hyperlinks.iter().map(|(at, link)| (*at, link.clone())).collect()
        };
        let expected = links(&live);
        let receipt = xlsx::save_atomic_with_receipt(&work, &live)
            .expect("Save #2 must write the post-snapshot hyperlink in place");
        receipt.apply_to(&mut live);
        assert!(!live.sheets[0].hyperlinks_dirty, "written hyperlink edit must be acknowledged");
        assert_eq!(links(&xlsx::load(&work).unwrap()), expected);

        // A link the .xls writer cannot encode must still reject, stay dirty and leave the file alone.
        let saved_bytes = std::fs::read(&work).unwrap();
        live.sheets[0].hyperlinks.insert(
            (6, 0),
            Hyperlink { target: "\\\\server\\share\\ledger.xls".into(), external: true, ..Default::default() },
        );
        live.sheets[0].hyperlinks_dirty = true;
        let err = xlsx::save_atomic_with_receipt(&work, &live)
            .expect_err("Save #3 with an unsupported hyperlink must reject");
        assert!(format!("{err:#}").contains("超链接"), "unexpected rejection: {err:#}");
        assert!(live.sheets[0].hyperlinks_dirty, "rejected edit must stay dirty");
        assert_eq!(std::fs::read(&work).unwrap(), saved_bytes);
    }

    // Variant D: post-snapshot Defined Name edit (`wb.names_dirty`)
    {
        let work = dir.path().join("issue12_invoice_post_snapshot_names.xls");
        std::fs::copy(&invoice_src, &work).unwrap();

        let (mut live, _) = xlsx::load_diag(&work).unwrap();
        apply_structural_wb(&mut live, 0, &Structural::InsertRows { at: 10, n: 1 });
        recalc_all_force(&mut live);

        let snap = live.clone();
        live.dirty = false;

        live.names.push(("PostSnapName".into(), None, "=123".into()));
        live.names_dirty = true;

        let receipt = xlsx::save_atomic_with_receipt(&work, &snap).unwrap();
        receipt.apply_to(&mut live);

        assert!(live.names_dirty, "post-snapshot wb.names edit must keep names_dirty = true");
        assert!(live.dirty, "post-snapshot wb.names edit must keep wb.dirty = true");
        assert!(
            xlsx::save_atomic_with_receipt(&work, &live).is_err(),
            "Save #2 with post-snapshot defined name edit must reject"
        );
    }

    // Variant E: post-snapshot same-cell `style_edits` edit
    {
        let work = dir.path().join("issue12_recon_post_snapshot_style_edits.xls");
        std::fs::copy(&recon_src, &work).unwrap();

        let (mut live, _) = xlsx::load_diag(&work).unwrap();
        apply_structural_wb(&mut live, 0, &Structural::InsertRows { at: 10, n: 1 });
        recalc_all_force(&mut live);

        let target_cell = CellRef { row: 10, col: 0 };
        let untouched_cell = CellRef { row: 10, col: 1 };
        // Ensure both cells are tracked in `style_edits` at snapshot time (without altering
        // effective styles so Save #1 succeeds via BIFF8 structural writeback).
        let orig_sid0 = live.sheets[0].style_of(10, 0);
        let orig_sid1 = live.sheets[0].style_of(10, 1);
        live.sheets[0].set_style(10, 0, orig_sid0);
        live.sheets[0].set_style(10, 1, orig_sid1);
        live.sheets[0].style_edits.insert(target_cell);
        live.sheets[0].style_edits.insert(untouched_cell);
        live.sheets[0].styles_dirty = true;

        let snap = live.clone();
        live.dirty = false;

        // Post-snapshot edit changes the SAME cell `(10, 0)` to a brand-new bold style
        let bold_sid = live.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            color: [200, 0, 0],
            ..Default::default()
        });
        assert_ne!(bold_sid, orig_sid0);
        live.sheets[0].set_style(10, 0, bold_sid);
        live.sheets[0].style_edits.insert(target_cell);
        live.sheets[0].styles_dirty = true;

        let receipt = xlsx::save_atomic_with_receipt(&work, &snap).unwrap();
        receipt.apply_to(&mut live);

        assert!(
            live.sheets[0].styles_dirty,
            "post-snapshot style edit must keep styles_dirty = true"
        );
        assert!(
            live.sheets[0].style_edits.contains(&target_cell),
            "same-cell post-snapshot style edit MUST remain in style_edits"
        );
        assert!(
            !live.sheets[0].style_edits.contains(&untouched_cell),
            "untouched committed style_edits entry must be retired"
        );
        assert!(live.dirty, "post-snapshot style edit must keep wb.dirty = true");
    }

    // Variant F: clean non-divergent async save retires all committed dirty flags
    {
        let work = dir.path().join("issue12_recon_clean_async.xls");
        std::fs::copy(&recon_src, &work).unwrap();

        let (mut live, _) = xlsx::load_diag(&work).unwrap();
        apply_structural_wb(&mut live, 0, &Structural::InsertRows { at: 10, n: 1 });
        recalc_all_force(&mut live);
        let snap = live.clone();
        live.dirty = false;

        let receipt = xlsx::save_atomic_with_receipt(&work, &snap).unwrap();
        receipt.apply_to(&mut live);

        assert!(!live.dirty, "clean non-divergent async save must leave live.dirty = false");
        assert!(!live.names_dirty);
        assert!(!live.sheets[0].dv_dirty);
        assert!(!live.sheets[0].cf_dirty);
        assert!(!live.sheets[0].filter_dirty);
        assert!(!live.sheets[0].layout_dirty);
        assert!(!live.sheets[0].styles_dirty);
        assert!(live.sheets[0].style_edits.is_empty());
    }
}
