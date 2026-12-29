//! M2 BIFF8 High-Frequency Objects Integration Test Suite:
//! (A) Print Area & Print Titles (`NAME 0x0018`, Excel built-in + WPS 12.0 literal form)
//! (B) AutoFilter (`_FilterDatabase 0x0018`, `FILTERMODE 0x009B`, `AUTOFILTERINFO 0x009D`, `AUTOFILTER 0x009E`)
//! (C) Conditional Formatting (`CONDFMT 0x01B0`, `CF 0x01B1`, `CFEx 0x087B`, honest `CF12` guard)
//! (D) Table Objects (`FeatHdr11 0x0871`, `Feature11 0x0872`, `List12 0x0877`, honest calc-col/struct-ref guard)

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Cfvo, Dxf, DxfBorder};
use sheetcore::model::{Cell, Sheet, Value, Workbook};
use sheetcore::sort_filter::{CmpOp, ColorFilter, Criterion, DateGroupItem, DynamicFilter, Filter, TopFilter};
use sheetcore::table::Table;
use sheetcore::{xls_write, xlsx};

const FIXTURE_INVOICE: &str = "tests/fixtures/xls-m0/wps_invoice_ledger.xls";
const FIXTURE_RECON: &str = "tests/fixtures/xls-m0/wps_recon_attendance.xls";
const FIXTURE_FEATURES: &str = "tests/fixtures/qa01/formats/features.xls";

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
fn m2_print_area_and_titles_native_roundtrip_and_wps_fixtures() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Clean native roundtrip (print area + row-only + col-only + row+col union) with 0 diagnostics
    let path = dir.path().join("m2_print_names.xls");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "总账".into();
    wb.sheets[0].set(0, 0, txt("科目"));
    wb.sheets[0].page.print_area = Some((0, 0, 44, 8));
    wb.sheets[0].page.title_rows = Some((0, 3));

    let mut s2 = Sheet::new("明细");
    s2.set(0, 0, txt("编码"));
    s2.page.title_cols = Some((0, 1));
    wb.sheets.push(s2);

    let mut s3 = Sheet::new("汇总");
    s3.set(0, 0, txt("合计"));
    s3.page.print_area = Some((2, 1, 20, 6));
    s3.page.title_rows = Some((0, 1));
    s3.page.title_cols = Some((0, 0));
    wb.sheets.push(s3);

    assert!(
        xls_write::compatibility_warnings(&wb).is_empty(),
        "valid print names must emit zero compatibility warnings: {:?}",
        xls_write::compatibility_warnings(&wb)
    );
    xlsx::save_atomic(&path, &wb).expect("save native print names xls");

    let (mut loaded, diag) = xlsx::load_diag(&path).expect("load native print names xls");
    assert!(!diag.has_fatal(), "unexpected fatal diag: {}", diag.summary());
    assert!(loaded.names.is_empty(), "Print_Area/Titles must not leak into wb.names: {:?}", loaded.names);
    assert_eq!(loaded.sheets[0].page.print_area, Some((0, 0, 44, 8)));
    assert_eq!(loaded.sheets[0].page.title_rows, Some((0, 3)));
    assert_eq!(loaded.sheets[0].page.title_cols, None);
    assert_eq!(loaded.sheets[1].page.print_area, None);
    assert_eq!(loaded.sheets[1].page.title_rows, None);
    assert_eq!(loaded.sheets[1].page.title_cols, Some((0, 1)));
    assert_eq!(loaded.sheets[2].page.print_area, Some((2, 1, 20, 6)));
    assert_eq!(loaded.sheets[2].page.title_rows, Some((0, 1)));
    assert_eq!(loaded.sheets[2].page.title_cols, Some((0, 0)));

    // Direct edit + 2nd native save
    loaded.sheets[0].page.print_area = Some((1, 0, 30, 6));
    loaded.sheets[0].page.title_cols = Some((0, 0));
    xlsx::save_atomic(&path, &loaded).expect("re-save edited print names");
    let (reloaded, diag2) = xlsx::load_diag(&path).unwrap();
    assert!(!diag2.has_fatal(), "unexpected fatal diag after edit: {}", diag2.summary());
    assert_eq!(reloaded.sheets[0].page.print_area, Some((1, 0, 30, 6)));
    assert_eq!(reloaded.sheets[0].page.title_rows, Some((0, 3)));
    assert_eq!(reloaded.sheets[0].page.title_cols, Some((0, 0)));

    // 2. Built-in NAME records emitted AFTER user NAME records must NEVER shift PtgName indices!
    let name_path = dir.path().join("m2_print_with_user_name.xls");
    let mut wb_n = Workbook::new_blank();
    wb_n.names.push(("TaxRate".into(), None, "0.13".into()));
    wb_n.sheets[0].page.print_area = Some((0, 0, 10, 4));
    wb_n.sheets[0].page.title_rows = Some((0, 0));
    wb_n.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Number(13.0),
            formula: Some("=TaxRate*100".into()),
        },
    );
    xls_write::write(&name_path, &wb_n).expect("write xls with user name + print names");
    let (loaded_n, _) = xlsx::load_diag(&name_path).unwrap();
    assert_eq!(loaded_n.sheets[0].page.print_area, Some((0, 0, 10, 4)));
    assert_eq!(loaded_n.sheets[0].page.title_rows, Some((0, 0)));
    assert_eq!(
        loaded_n.sheets[0].get(1, 0).and_then(|c| c.formula.as_deref().map(str::to_owned)),
        Some("=TaxRate*100".to_owned())
    );
    assert_eq!(loaded_n.names.len(), 1);
    assert_eq!(loaded_n.names[0].0, "TaxRate");

    // 3. Real WPS 12.0 fixtures (grbit=0 literal UTF-16LE Print_Area / Print_Titles!)
    for fixture in [FIXTURE_INVOICE, FIXTURE_RECON] {
        let (fwb, _) = xlsx::load_diag(Path::new(fixture))
            .unwrap_or_else(|e| panic!("load {fixture}: {e:#}"));
        assert!(
            fwb.sheets[0].page.print_area.is_some(),
            "{fixture} Sheet 0 should decode WPS literal Print_Area into Sheet.page"
        );
        assert!(
            fwb.sheets[0].page.title_rows.is_some(),
            "{fixture} Sheet 0 should decode WPS literal Print_Titles into Sheet.page"
        );
        assert!(
            !fwb.names.iter().any(|(n, _, _)| n.eq_ignore_ascii_case("Print_Area")
                || n.eq_ignore_ascii_case("Print_Titles")),
            "{fixture} Print_Area/Print_Titles must NOT leak into wb.names: {:?}",
            fwb.names
        );
    }

    // 4. Out-of-bounds print area honestly warns
    let mut oob = Workbook::new_blank();
    oob.sheets[0].page.print_area = Some((0, 0, 70_000, 5));
    let warns = xls_write::compatibility_warnings(&oob);
    assert!(warns.iter().any(|w| w.contains("打印区域")), "{warns:?}");
}

#[test]
fn m2_autofilter_native_roundtrip_hidden_rows_and_wps_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m2_autofilter.xls");

    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    sh.set(0, 0, txt("状态"));
    sh.set(0, 1, txt("金额"));
    sh.set(0, 2, txt("备注"));
    sh.set(0, 3, txt("区间"));
    sh.set(0, 4, txt("排名"));

    let rows = [
        ("未对账", 50.0, "普票发票", 15.0, 10.0),
        ("已对账", 200.0, "专票发票", 25.0, 50.0),
        ("异常", 300.0, "红冲发票", 35.0, 90.0),
        ("未对账", 400.0, "普通收据", 45.0, 80.0),
        ("异常", 500.0, "红字发票", 55.0, 70.0),
    ];
    for (i, &(st, amt, note, rng, rank)) in rows.iter().enumerate() {
        let r = (i + 1) as u32;
        sh.set(r, 0, txt(st));
        sh.set(r, 1, num(amt));
        sh.set(r, 2, txt(note));
        sh.set(r, 3, num(rng));
        sh.set(r, 4, num(rank));
    }
    // Manual hidden row outside filter range
    sh.set(8, 0, txt("手动隐藏说明"));
    sh.hidden_rows_user.insert(8);

    let mut f = Filter::new(0, 0, 5, 4);
    f.allows
        .insert(0, HashSet::from(["未对账".to_owned(), "异常".to_owned()]));
    f.criteria.insert(1, Criterion::new(CmpOp::Ge, "100"));
    f.criteria.insert(2, Criterion::new(CmpOp::Contains, "发票"));
    f.criteria.insert(3, Criterion::between("10", "50"));
    f.top_filters.insert(
        4,
        TopFilter {
            top: true,
            count: 3,
            percent: false,
        },
    );
    sh.filter = Some(f.clone());
    sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);
    let expected_hidden = sh.hidden_rows.clone();
    assert!(!expected_hidden.is_empty());

    assert!(
        xls_write::compatibility_warnings(&wb).is_empty(),
        "modeled AutoFilter must emit zero warnings: {:?}",
        xls_write::compatibility_warnings(&wb)
    );
    xlsx::save_atomic(&path, &wb).expect("save native autofilter xls");

    let (mut loaded, diag) = xlsx::load_diag(&path).expect("load native autofilter xls");
    assert!(!diag.has_fatal(), "unexpected fatal diag: {}", diag.summary());
    let lf = loaded.sheets[0].filter.as_ref().expect("filter must be restored");
    assert_eq!(lf.range, f.range);
    assert_eq!(lf.allows.get(&0), f.allows.get(&0));
    assert_eq!(lf.criteria.get(&1), f.criteria.get(&1));
    assert_eq!(lf.criteria.get(&2), f.criteria.get(&2));
    assert_eq!(lf.criteria.get(&3), f.criteria.get(&3));
    assert_eq!(lf.top_filters.get(&4), f.top_filters.get(&4));
    assert_eq!(loaded.sheets[0].hidden_rows, expected_hidden);
    // P2-5 spec note: BIFF8 `ROW.fDyZero` carries only one hidden bit (unlike OOXML's
    // separate manual vs filter attributes), so rows outside the filter band stay in
    // `hidden_rows_user` while filtered rows inside the active filter band belong to `hidden_rows`.
    assert!(loaded.sheets[0].hidden_rows_user.contains(&8));
    assert!(
        !loaded.sheets[0].hidden_rows_user.contains(&1),
        "filtered rows must not stay in hidden_rows_user"
    );

    // Direct edit + 2nd native save
    {
        let sh = &mut loaded.sheets[0];
        let flt = sh.filter.as_mut().unwrap();
        flt.allows.insert(0, HashSet::from(["已对账".to_owned()]));
        flt.criteria.clear();
        flt.top_filters.clear();
        sh.hidden_rows = sh.filtered_rows(&loaded.styles, loaded.date_system);
    }
    xlsx::save_atomic(&path, &loaded).expect("re-save edited autofilter");
    let (reloaded, diag2) = xlsx::load_diag(&path).unwrap();
    assert!(!diag2.has_fatal(), "{}", diag2.summary());
    let rf = reloaded.sheets[0].filter.as_ref().unwrap();
    assert_eq!(rf.allows.get(&0), Some(&HashSet::from(["已对账".to_owned()])));
    assert!(!reloaded.sheets[0].hidden_rows.contains(&2));
    assert!(reloaded.sheets[0].hidden_rows.contains(&1));
    assert!(reloaded.sheets[0].hidden_rows_user.contains(&8));

    // Real WPS 12.0 fixture: wps_recon_attendance.xls Sheet 0 (对账单)
    let (recon, rdiag) = xlsx::load_diag(Path::new(FIXTURE_RECON)).unwrap();
    assert!(
        !rdiag.summary().contains("筛选条件"),
        "wps_recon_attendance.xls AutoFilter should be cleanly modeled: {}",
        rdiag.summary()
    );
    let rflt = recon.sheets[0]
        .filter
        .as_ref()
        .expect("对账单 AutoFilter should decode into Sheet.filter");
    assert_eq!(rflt.range, (3, 0, 21, 7));
    assert_eq!(
        rflt.allows.get(&6),
        Some(&HashSet::from(["未对账".to_owned(), "异常".to_owned()]))
    );
    assert!(!recon.sheets[0].hidden_rows.is_empty());

    // Any number of ticked values can be stored; a value over 255 characters cannot.
    let mut bad_wb = Workbook::new_blank();
    let mut f_many = Filter::new(0, 0, 5, 1);
    f_many
        .allows
        .insert(0, HashSet::from(["A".into(), "B".into(), "C".into()]));
    bad_wb.sheets[0].filter = Some(f_many.clone());
    assert!(xls_write::compatibility_warnings(&bad_wb).is_empty());

    // Unmodeled AutoFilter features MUST honestly warn
    f_many.allows.get_mut(&0).unwrap().insert("长".repeat(256));
    bad_wb.sheets[0].filter = Some(f_many);
    assert!(xls_write::compatibility_warnings(&bad_wb).iter().any(|w| w.contains("筛选")));

    let mut f_col = Filter::new(0, 0, 5, 1);
    f_col.color_filters.insert(0, ColorFilter::Fill(Some([255, 0, 0])));
    bad_wb.sheets[0].filter = Some(f_col);
    assert!(xls_write::compatibility_warnings(&bad_wb).iter().any(|w| w.contains("筛选")));

    let mut f_dg = Filter::new(0, 0, 5, 1);
    f_dg.date_groups.insert(
        0,
        vec![DateGroupItem {
            year: 2026,
            month: Some(4),
            day: None,
            clock: Default::default(),
        }],
    );
    bad_wb.sheets[0].filter = Some(f_dg.clone());
    assert!(xls_write::compatibility_warnings(&bad_wb).is_empty());
    f_dg.date_groups.insert(
        0,
        vec![DateGroupItem {
            year: 2026,
            month: None,
            day: Some(4),
            clock: Default::default(),
        }],
    );
    bad_wb.sheets[0].filter = Some(f_dg);
    assert!(xls_write::compatibility_warnings(&bad_wb).iter().any(|w| w.contains("筛选")));

    let mut f_dyn = Filter::new(0, 0, 5, 1);
    f_dyn.dynamic_filters.insert(0, DynamicFilter::AboveAverage);
    bad_wb.sheets[0].filter = Some(f_dyn);
    assert!(xls_write::compatibility_warnings(&bad_wb).iter().any(|w| w.contains("筛选")));
}

#[test]
fn m4_1_p2_4_autofilter_literal_wildcard_star_question_tilde_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m4_1_autofilter_literal_wildcards.xls");

    // Verify `*~**` (literal `*`), `*~?*` (literal `?`), `*~~*` (literal `~`) and `Contains("~*")`
    // across write -> read -> refilter -> re-save -> reload -> refilter.
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    sh.set(0, 0, txt("含星号"));
    sh.set(0, 1, txt("不含星号"));
    sh.set(0, 2, txt("含问号"));
    sh.set(0, 3, txt("含波浪"));

    // Row 1: AB12  (no literal `*` -> MUST be hidden by `*~**`)
    sh.set(1, 0, txt("AB12"));
    sh.set(1, 1, txt("AB12"));
    sh.set(1, 2, txt("AB12"));
    sh.set(1, 3, txt("AB12"));
    // Row 2: AB*12 (has literal `*` -> MUST match `*~**`, NOT match Ne `*~**`)
    sh.set(2, 0, txt("AB*12"));
    sh.set(2, 1, txt("AB*12"));
    sh.set(2, 2, txt("AB?12"));
    sh.set(2, 3, txt("AB~12"));
    // Row 3: AB*12 with clean col 1 (matches ALL 4 column criteria simultaneously!)
    sh.set(3, 0, txt("AB*12"));
    sh.set(3, 1, txt("AB12"));
    sh.set(3, 2, txt("AB?12"));
    sh.set(3, 3, txt("AB~12"));

    let mut f = Filter::new(0, 0, 3, 3);
    // Contains("~*") encodes to BIFF8 Eq `*~**`, and Eq `*~**` / Ne `*~**` / Eq `*~?*` / Eq `*~~*`
    // must keep escaped wildcards intact on reload.
    f.criteria.insert(0, Criterion::new(CmpOp::Contains, "~*"));
    f.criteria.insert(1, Criterion::new(CmpOp::Ne, "*~**"));
    f.criteria.insert(2, Criterion::new(CmpOp::Eq, "*~?*"));
    f.criteria.insert(3, Criterion::new(CmpOp::Eq, "*~~*"));
    sh.filter = Some(f);
    sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);
    assert!(sh.hidden_rows.contains(&1), "row 1 (AB12) must be hidden");
    assert!(sh.hidden_rows.contains(&2), "row 2 (col 1 AB*12 vs Ne *~**) must be hidden");
    assert!(!sh.hidden_rows.contains(&3), "row 3 matches all literal wildcard filters");

    assert!(xls_write::compatibility_warnings(&wb).is_empty());
    xlsx::save_atomic(&path, &wb).expect("save literal wildcard autofilter .xls");

    // Reload #1 -> check decoded criteria AND refilter!
    let (mut loaded1, diag1) = xlsx::load_diag(&path).expect("load #1");
    assert!(!diag1.has_fatal(), "{}", diag1.summary());
    {
        let lf = loaded1.sheets[0].filter.as_ref().unwrap();
        assert_eq!(lf.criteria.get(&0), Some(&Criterion::new(CmpOp::Eq, "*~**")));
        assert_eq!(lf.criteria.get(&1), Some(&Criterion::new(CmpOp::Ne, "*~**")));
        assert_eq!(lf.criteria.get(&2), Some(&Criterion::new(CmpOp::Eq, "*~?*")));
        assert_eq!(lf.criteria.get(&3), Some(&Criterion::new(CmpOp::Eq, "*~~*")));

        // Explicitly refilter ONLY col 0 (`*~**`) against `AB12` vs `AB*12`!
        let mut col0_only = Filter::new(0, 0, 3, 3);
        col0_only
            .criteria
            .insert(0, lf.criteria.get(&0).unwrap().clone());
        let mut probe_sh = loaded1.sheets[0].clone();
        probe_sh.filter = Some(col0_only);
        let hidden_col0 = probe_sh.filtered_rows(&loaded1.styles, loaded1.date_system);
        assert!(
            hidden_col0.contains(&1),
            "`AB12` MUST NOT match decoded `*~**` (would falsely match if `~` were stripped!)"
        );
        assert!(!hidden_col0.contains(&2), "`AB*12` MUST match decoded `*~**`");
        assert!(!hidden_col0.contains(&3), "`AB*12` MUST match decoded `*~**`");

        // Full refilter on loaded1 must match exact hidden set
        let refiltered = loaded1.sheets[0].filtered_rows(&loaded1.styles, loaded1.date_system);
        assert!(refiltered.contains(&1));
        assert!(refiltered.contains(&2));
        assert!(!refiltered.contains(&3));
        loaded1.sheets[0].hidden_rows = refiltered;
    }

    // Save #2 -> reload #2 -> verify byte-faithful roundtrip persists `*~**`, `*~?*`, `*~~*`!
    xlsx::save_atomic(&path, &loaded1).expect("re-save literal wildcard autofilter .xls");
    let (loaded2, diag2) = xlsx::load_diag(&path).expect("load #2");
    assert!(!diag2.has_fatal(), "{}", diag2.summary());
    let lf2 = loaded2.sheets[0].filter.as_ref().unwrap();
    assert_eq!(lf2.criteria.get(&0), Some(&Criterion::new(CmpOp::Eq, "*~**")));
    assert_eq!(lf2.criteria.get(&1), Some(&Criterion::new(CmpOp::Ne, "*~**")));
    assert_eq!(lf2.criteria.get(&2), Some(&Criterion::new(CmpOp::Eq, "*~?*")));
    assert_eq!(lf2.criteria.get(&3), Some(&Criterion::new(CmpOp::Eq, "*~~*")));
    let refiltered2 = loaded2.sheets[0].filtered_rows(&loaded2.styles, loaded2.date_system);
    assert!(refiltered2.contains(&1));
    assert!(refiltered2.contains(&2));
    assert!(!refiltered2.contains(&3));
}

#[test]
fn m2_conditional_formatting_native_roundtrip_and_real_fixtures() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m2_cf.xls");

    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    sh.set(0, 0, txt("项目"));
    sh.set(0, 1, txt("金额"));
    for r in 1..=5u32 {
        sh.set(r, 0, txt(&format!("行{r}")));
        sh.set(r, 1, num((r * 100) as f64));
    }

    let dxf_alert = sh.cf.dxfs.len();
    sh.cf.dxfs.push(Dxf {
        bold: true,
        italic: true,
        color: Some([156, 0, 6]),
        fill: Some([255, 199, 206]),
        border: Some(DxfBorder {
            sides: [
                Some(("thin".into(), [156, 0, 6])),
                Some(("thin".into(), [156, 0, 6])),
                Some(("medium".into(), [0, 0, 0])),
                Some(("thin".into(), [156, 0, 6])),
            ],
        }),
        ..Default::default()
    });
    let dxf_ok = sh.cf.dxfs.len();
    sh.cf.dxfs.push(Dxf {
        bold: false,
        fill: Some([198, 239, 206]),
        ..Default::default()
    });
    sh.cf.blocks.push(CfBlock {
        ranges: vec![(1, 1, 5, 1)],
        rules: vec![
            CfRule {
                kind: CfKind::CellIs {
                    op: CfOp::Greater,
                    a: "300".into(),
                    b: String::new(),
                    dxf: dxf_alert,
                },
                stop: true,
                priority: 1,
            },
            CfRule {
                kind: CfKind::CellIs {
                    op: CfOp::Between,
                    a: "100".into(),
                    b: "300".into(),
                    dxf: dxf_ok,
                },
                stop: false,
                priority: 2,
            },
        ],
        pivot: false,
    });
    sh.cf.blocks.push(CfBlock {
        ranges: vec![(1, 0, 5, 0), (1, 2, 5, 2)],
        rules: vec![CfRule {
            kind: CfKind::Expr {
                formula: "=$B2>250".into(),
                dxf: dxf_alert,
            },
            stop: false,
            priority: 3,
        }],
        pivot: false,
    });

    assert!(
        xls_write::compatibility_warnings(&wb).is_empty(),
        "modeled CF must emit zero warnings: {:?}",
        xls_write::compatibility_warnings(&wb)
    );
    xlsx::save_atomic(&path, &wb).expect("save native CF xls");

    let (mut loaded, diag) = xlsx::load_diag(&path).expect("load native CF xls");
    assert!(!diag.has_fatal(), "unexpected fatal diag: {}", diag.summary());
    assert_eq!(loaded.sheets[0].cf.blocks.len(), 2);
    assert_eq!(loaded.sheets[0].cf.blocks[0].ranges, vec![(1, 1, 5, 1)]);
    assert_eq!(loaded.sheets[0].cf.blocks[0].rules.len(), 2);
    assert!(loaded.sheets[0].cf.blocks[0].rules[0].stop);
    assert_eq!(loaded.sheets[0].cf.blocks[0].rules[0].priority, 1);
    match &loaded.sheets[0].cf.blocks[0].rules[0].kind {
        CfKind::CellIs { op, a, dxf, .. } => {
            assert_eq!(*op, CfOp::Greater);
            assert_eq!(a, "300");
            let d = &loaded.sheets[0].cf.dxfs[*dxf];
            assert!(d.bold);
            assert!(d.italic);
            assert_eq!(d.color, Some([156, 0, 6]));
            assert_eq!(d.fill, Some([255, 199, 206]));
            assert_eq!(
                d.border.as_ref().unwrap().sides[2],
                Some(("medium".into(), [0, 0, 0]))
            );
        }
        other => panic!("expected CellIs, got {other:?}"),
    }
    assert_eq!(loaded.sheets[0].cf.blocks[1].ranges, vec![(1, 0, 5, 0), (1, 2, 5, 2)]);
    match &loaded.sheets[0].cf.blocks[1].rules[0].kind {
        CfKind::Expr { formula, .. } => assert_eq!(formula.trim_start_matches('='), "$B2>250"),
        other => panic!("expected Expr, got {other:?}"),
    }

    // Direct edit + 2nd native save
    loaded.sheets[0].cf.blocks[0].rules.pop();
    xlsx::save_atomic(&path, &loaded).expect("re-save edited CF");
    let (reloaded, diag2) = xlsx::load_diag(&path).unwrap();
    assert!(!diag2.has_fatal(), "{}", diag2.summary());
    assert_eq!(reloaded.sheets[0].cf.blocks[0].rules.len(), 1);

    // Real fixtures: wps_recon_attendance.xls (modeled CF) & features.xls (CF + CF12 Scale guard)
    let (recon, rdiag) = xlsx::load_diag(Path::new(FIXTURE_RECON)).unwrap();
    assert!(
        !rdiag.summary().contains("条件格式"),
        "wps_recon_attendance.xls CF should be cleanly modeled: {}",
        rdiag.summary()
    );
    let recon_s0_rules: usize = recon.sheets[0].cf.blocks.iter().map(|b| b.rules.len()).sum();
    let recon_s1_rules: usize = recon.sheets[1].cf.blocks.iter().map(|b| b.rules.len()).sum();
    assert_eq!(recon_s0_rules, 3);
    assert_eq!(recon_s1_rules, 1);

    let (feat, fdiag) = xlsx::load_diag(Path::new(FIXTURE_FEATURES)).unwrap();
    assert!(!feat.sheets[0].cf.blocks.is_empty(), "features.xls modeled CellIs rule should load");
    assert!(feat.sheets[0].cf.unknown_ext, "features.xls CF12 ColorScale must set unknown_ext");
    assert!(
        fdiag.summary().contains("条件格式"),
        "features.xls CF12 ColorScale must keep 条件格式 diagnostic: {}",
        fdiag.summary()
    );

    // Modern CF (Scale) honestly warns
    let mut bad_wb = Workbook::new_blank();
    bad_wb.sheets[0].cf.blocks.push(CfBlock {
        ranges: vec![(0, 0, 5, 0)],
        rules: vec![CfRule {
            kind: CfKind::Scale {
                points: vec![
                    (Cfvo::min(), [255, 0, 0]),
                    (Cfvo::max(), [0, 255, 0]),
                ],
            },
            stop: false,
            priority: 1,
        }],
        pivot: false,
    });
    assert!(xls_write::compatibility_warnings(&bad_wb).iter().any(|w| w.contains("条件格式")));
}

#[test]
fn m2_table_objects_native_roundtrip_and_real_fixtures() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m2_tables.xls");

    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    sh.set(0, 0, txt("部门"));
    sh.set(0, 1, txt("收入"));
    sh.set(0, 2, txt("成本"));
    sh.set(0, 3, txt("单数"));
    sh.set(1, 0, txt("华东"));
    sh.set(1, 1, num(1000.0));
    sh.set(1, 2, num(400.0));
    sh.set(1, 3, num(5.0));
    sh.set(2, 0, txt("总计"));
    sh.set(2, 1, num(1000.0));
    sh.set(2, 2, num(400.0));
    sh.set(2, 3, num(5.0));

    let totals_fns = vec![
        String::new(),
        "sum".to_owned(),
        "average".to_owned(),
        "count".to_owned(),
    ];

    sh.tables.push(Table {
        name: "SalesTable".into(),
        display: "SalesTable".into(),
        range: (0, 0, 2, 3),
        columns: vec!["部门".into(), "收入".into(), "成本".into(), "单数".into()],
        column_ids: vec![1, 2, 3, 4],
        header_row: true,
        totals_row: true,
        style_name: "TableStyleMedium9".into(),
        totals_fns,
        calculated_columns: BTreeMap::new(),
        filter: None,
    });

    assert!(
        xls_write::compatibility_warnings(&wb).is_empty(),
        "modeled Table must emit zero warnings: {:?}",
        xls_write::compatibility_warnings(&wb)
    );
    xlsx::save_atomic(&path, &wb).expect("save native Table xls");

    let (mut loaded, diag) = xlsx::load_diag(&path).expect("load native Table xls");
    assert!(!diag.has_fatal(), "unexpected fatal diag: {}", diag.summary());
    assert_eq!(loaded.sheets[0].tables.len(), 1);
    let t = &loaded.sheets[0].tables[0];
    assert_eq!(t.name, "SalesTable");
    assert_eq!(t.display, "SalesTable");
    assert_eq!(t.range, (0, 0, 2, 3));
    assert_eq!(t.columns, vec!["部门", "收入", "成本", "单数"]);
    assert!(t.header_row);
    assert!(t.totals_row);
    assert_eq!(t.style_name, "TableStyleMedium9");
    assert_eq!(t.totals_fns.get(1).map(String::as_str), Some("sum"));
    assert_eq!(t.totals_fns.get(2).map(String::as_str), Some("average"));
    assert_eq!(t.totals_fns.get(3).map(String::as_str), Some("count"));

    // Direct edit + 2nd native save
    loaded.sheets[0].tables[0].style_name = "TableStyleLight1".into();
    loaded.sheets[0].tables[0].totals_fns[1] = "max".into();
    xlsx::save_atomic(&path, &loaded).expect("re-save edited Table");
    let (reloaded, diag2) = xlsx::load_diag(&path).unwrap();
    assert!(!diag2.has_fatal(), "{}", diag2.summary());
    assert_eq!(reloaded.sheets[0].tables[0].style_name, "TableStyleLight1");
    assert_eq!(
        reloaded.sheets[0].tables[0].totals_fns.get(1).map(String::as_str),
        Some("max")
    );

    // Real fixtures: wps_recon_attendance.xls & features.xls
    let (recon, rdiag) = xlsx::load_diag(Path::new(FIXTURE_RECON)).unwrap();
    assert!(
        !rdiag.summary().contains("表格对象"),
        "wps_recon_attendance.xls Table should decode cleanly: {}",
        rdiag.summary()
    );
    let recon_table_sheet = recon
        .sheets
        .iter()
        .find(|s| !s.tables.is_empty())
        .expect("wps_recon_attendance.xls should contain decoded 合同台账表 table");
    assert_eq!(recon_table_sheet.tables.len(), 1);
    assert_eq!(recon_table_sheet.tables[0].range, (0, 0, 8, 4));
    assert_eq!(recon_table_sheet.tables[0].columns.len(), 5);
    assert_eq!(recon_table_sheet.tables[0].style_name, "TableStylePreset3_Accent1");

    let (feat, fdiag) = xlsx::load_diag(Path::new(FIXTURE_FEATURES)).unwrap();
    assert!(
        !fdiag.summary().contains("表格对象"),
        "features.xls Table T1 should decode cleanly: {}",
        fdiag.summary()
    );
    assert_eq!(feat.sheets[0].tables.len(), 1);
    assert_eq!(feat.sheets[0].tables[0].name, "T1");
    assert_eq!(feat.sheets[0].tables[0].range, (0, 0, 4, 1));
    assert_eq!(feat.sheets[0].tables[0].style_name, "TableStyleMedium2");

    // Unmodeled Table features honestly warn
    let mut bad_wb = Workbook::new_blank();
    bad_wb.sheets[0].set(0, 0, txt("A"));
    let mut calc_cols = BTreeMap::new();
    calc_cols.insert("A".to_owned(), "=[@A]*2".to_owned());
    bad_wb.sheets[0].tables.push(Table {
        name: "CalcT".into(),
        display: "CalcT".into(),
        range: (0, 0, 2, 0),
        columns: vec!["A".into()],
        calculated_columns: calc_cols,
        ..Default::default()
    });
    assert!(xls_write::compatibility_warnings(&bad_wb).iter().any(|w| w.contains("超级表")));
}

#[test]
fn m2_all_four_objects_combined_zero_diag_and_m1_biff8_native_coexistence() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Single workbook combining Print Area + Print Titles + AutoFilter + CF + Table
    let combined_path = dir.path().join("m2_all_four.xls");
    let mut wb = Workbook::new_blank();
    {
        let sh = &mut wb.sheets[0];
        sh.name = "综合表".into();
        sh.set(0, 0, txt("部门"));
        sh.set(0, 1, txt("金额"));
        sh.set(0, 2, txt("状态"));
        sh.set(1, 0, txt("华东"));
        sh.set(1, 1, num(500.0));
        sh.set(1, 2, txt("异常"));
        sh.set(2, 0, txt("华北"));
        sh.set(2, 1, num(120.0));
        sh.set(2, 2, txt("正常"));
        sh.set(3, 0, txt("华南"));
        sh.set(3, 1, num(800.0));
        sh.set(3, 2, txt("异常"));

        sh.page.print_area = Some((0, 0, 10, 4));
        sh.page.title_rows = Some((0, 0));
        sh.page.title_cols = Some((0, 0));

        let mut flt = Filter::new(0, 0, 3, 2);
        flt.allows.insert(2, HashSet::from(["异常".to_owned()]));
        sh.filter = Some(flt);
        sh.hidden_rows = sh.filtered_rows(&wb.styles, wb.date_system);

        let dxf = sh.cf.dxfs.len();
        sh.cf.dxfs.push(Dxf {
            bold: true,
            fill: Some([255, 235, 156]),
            ..Default::default()
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(1, 1, 3, 1)],
            rules: vec![CfRule {
                kind: CfKind::CellIs {
                    op: CfOp::GreaterEq,
                    a: "500".into(),
                    b: String::new(),
                    dxf,
                },
                stop: true,
                priority: 1,
            }],
            pivot: false,
        });
    }
    {
        let mut s2 = Sheet::new("合同清单");
        s2.set(0, 0, txt("编号"));
        s2.set(0, 1, txt("金额"));
        s2.set(1, 0, txt("C-01"));
        s2.set(1, 1, num(2500.0));
        s2.tables.push(Table {
            name: "ContractList".into(),
            display: "ContractList".into(),
            range: (0, 0, 1, 1),
            columns: vec!["编号".into(), "金额".into()],
            column_ids: vec![1, 2],
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            totals_fns: Vec::new(),
            calculated_columns: BTreeMap::new(),
            filter: None,
        });
        wb.sheets.push(s2);
    }

    assert!(
        xls_write::compatibility_warnings(&wb).is_empty(),
        "combined 4-object workbook warnings: {:?}",
        xls_write::compatibility_warnings(&wb)
    );
    xlsx::save_atomic(&combined_path, &wb).expect("save combined 4-object xls");

    let (loaded, diag) = xlsx::load_diag(&combined_path).expect("load combined 4-object xls");
    assert!(!diag.has_fatal(), "combined 4-object load fatal diag: {}", diag.summary());
    assert_eq!(loaded.sheets[0].page.print_area, Some((0, 0, 10, 4)));
    assert_eq!(loaded.sheets[0].page.title_rows, Some((0, 0)));
    assert_eq!(loaded.sheets[0].page.title_cols, Some((0, 0)));
    assert_eq!(
        loaded.sheets[0].filter.as_ref().unwrap().allows.get(&2),
        Some(&HashSet::from(["异常".to_owned()]))
    );
    assert!(loaded.sheets[0].hidden_rows.contains(&2));
    assert_eq!(loaded.sheets[0].cf.blocks.len(), 1);
    assert_eq!(loaded.sheets[1].tables.len(), 1);
    assert_eq!(loaded.sheets[1].tables[0].name, "ContractList");

    // 2. Coexistence with M1 biff8_native on real WPS fixture wps_recon_attendance.xls
    assert!(!sheetcore::office_compat::enabled());
    let work = dir.path().join("recon_m2_coexist.xls");
    std::fs::copy(FIXTURE_RECON, &work).unwrap();
    let (mut rwb, _) = xlsx::load_diag(&work).unwrap();
    assert!(rwb.biff8_source.is_some(), "wps_recon_attendance must keep biff8_source for /ETExtData + drawings");
    let orig_pa = rwb.sheets[0].page.print_area;
    let orig_tr = rwb.sheets[0].page.title_rows;
    let orig_flt = rwb.sheets[0].filter.clone();
    let orig_cf_len = rwb.sheets[0].cf.blocks.len();
    let orig_tables = rwb
        .sheets
        .iter()
        .find(|s| s.name == "合同超级表")
        .expect("合同超级表")
        .tables
        .clone();
    assert_eq!(orig_tables.len(), 1);

    rwb.sheets[0].set(4, 7, txt("M2协同长文本编辑测试-保留全部对象与ETExtData"));
    rwb.sheets[0].set(4, 4, num(9876.54));
    let receipt = xlsx::save_atomic_with_receipt(&work, &rwb).expect("M1 biff8_native save on wps_recon_attendance");
    receipt.apply_to(&mut rwb);

    let (re2, _) = xlsx::load_diag(&work).unwrap();
    assert_eq!(re2.sheets[0].value(4, 7), Value::Text("M2协同长文本编辑测试-保留全部对象与ETExtData".into()));
    assert_eq!(re2.sheets[0].value(4, 4), Value::Number(9876.54));
    assert_eq!(re2.sheets[0].page.print_area, orig_pa);
    assert_eq!(re2.sheets[0].page.title_rows, orig_tr);
    assert_eq!(re2.sheets[0].filter, orig_flt);
    assert_eq!(re2.sheets[0].cf.blocks.len(), orig_cf_len);
    assert_eq!(
        re2.sheets
            .iter()
            .find(|s| s.name == "合同超级表")
            .expect("合同超级表")
            .tables,
        orig_tables
    );
    assert!(re2.sheets[1].protection.as_ref().is_some_and(|p| p.sheet));
}
