#![cfg(test)]

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::audit::{
    AuditAuthor, AuditLog, AuditSeverity, DEFAULT_MAX_EMBEDDED_BYTES, compute_net_diff,
    generate_keypair,
};
use crate::batch_convert::{
    BatchResult, BatchSummary, ConvertFormat, ConvertInput, FileRecord, FileStatus,
    build_report_sheet,
};
use crate::cf::{CfBlock, CfKind, CfRule, Dxf, TimePeriod};
use crate::fixups::{ensure_quote_prefix, ensure_shrink_to_fit, read_part_file};
use crate::formula::{ErrKind, FValue, eval_formula, functions, with_date_system};
use crate::model::{Cell, DateSystem, Sheet, Value, Workbook};
use crate::pivot::{Agg, GroupBy};
use crate::pivot_engine::{
    ComputedPivot, PivotTableModel, compute_table_with_styles,
    distinct_field_items_with_counts_and_date, distinct_field_items_with_styles,
    distinct_field_values, write_table_styled,
};
use crate::pivot_multi::{AxisField, PivotLayout, PivotSpec2, ShowAs, ValueField};
use crate::protection::ProtectedRange;
use crate::structural::delete_row_intervals_wb;
use crate::style::BorderSide;
use crate::sync::MAX_ROWS;
use crate::wps_data::remap_sheet_styles_into;

fn set_text(sheet: &mut Sheet, r: u32, c: u32, s: &str) {
    sheet.set(
        r,
        c,
        Cell {
            value: Value::Text(s.into()),
            formula: None,
        },
    );
}

fn set_num(sheet: &mut Sheet, r: u32, c: u32, n: f64) {
    sheet.set(
        r,
        c,
        Cell {
            value: Value::Number(n),
            formula: None,
        },
    );
}

fn zip_read_string(path: &Path, part: &str) -> String {
    let f = std::fs::File::open(path).unwrap();
    let mut z = zip::ZipArchive::new(f).unwrap();
    let mut out = String::new();
    z.by_name(part).unwrap().read_to_string(&mut out).unwrap();
    out
}

fn zip_part_names_with_prefix(path: &Path, prefix: &str) -> Vec<String> {
    let f = std::fs::File::open(path).unwrap();
    let z = zip::ZipArchive::new(f).unwrap();
    let mut names: Vec<String> = z
        .file_names()
        .flatten()
        .filter(|n| n.starts_with(prefix) && n.ends_with(".xml"))
        .map(|n| n.into_owned())
        .collect();
    names.sort();
    names
}

fn build_pivot_model(
    wb: &Workbook,
    name: &str,
    source: (u32, u32, u32, u32),
    rows: Vec<AxisField>,
    cols: Vec<AxisField>,
    values: Vec<ValueField>,
    anchor: (u32, u32),
) -> PivotTableModel {
    let src = wb.sheet(0);
    let mut model = PivotTableModel::new(
        name.into(),
        src.name.clone(),
        Some(src.identity),
        1,
        anchor,
        PivotSpec2 {
            source,
            rows,
            cols,
            values,
            filters: Vec::new(),
            layout: PivotLayout::default(),
        },
    );
    model.ensure_ext_synced();
    model.options.auto_refresh = false;
    model.options.auto_expand_source = false;
    model.modified = true;
    model
}

fn compute_pivot(wb: &Workbook, model: &PivotTableModel) -> ComputedPivot {
    with_date_system(wb.date_system, || {
        compute_table_with_styles(wb.sheet(0), &wb.styles, model)
    })
}

fn attach_pivot(wb: &mut Workbook, mut model: PivotTableModel) {
    model.ensure_ext_synced();
    let mut cp = compute_pivot(wb, &model);
    model.rect = write_table_styled(
        &mut wb.sheets[model.target_sheet],
        &mut wb.styles,
        model.anchor,
        &cp,
        &model,
    );
    cp.meta.rect = model.rect;
    model.last_meta = cp.meta;
    model.last_source_rev = wb.sheet(0).cell_revision();
    model.modified = true;
    wb.pivots.push(model);
}

fn grid_strings(cp: &ComputedPivot) -> Vec<Vec<String>> {
    cp.grid
        .rows
        .iter()
        .map(|row| row.iter().map(Value::display).collect())
        .collect()
}

// =========================================================================
// #372: Multi-band row delete must preserve whole-column protected_ranges
// =========================================================================

#[test]
fn m5p3a_372_multi_band_row_delete_preserves_whole_column_protected_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let seed_path = dir.path().join("seed_protected.xlsx");

    let mut seed = Workbook::new_blank();
    let sh = &mut seed.sheets[0];
    sh.protected_ranges.push(ProtectedRange::new(
        "WholeCol",
        vec![(0, 0, MAX_ROWS - 1, 0)],
        "",
    ));
    sh.protected_ranges.push(ProtectedRange::new(
        "FiniteLocal",
        vec![(0, 1, 9, 1)],
        "",
    ));
    sh.protected_ranges.push(ProtectedRange::new(
        "DeletedFinite",
        vec![(1, 2, 1, 2)],
        "",
    ));
    sh.protected_ranges.push(ProtectedRange::new(
        "Mixed",
        vec![(0, 3, MAX_ROWS - 1, 3), (2, 4, 5, 4)],
        "",
    ));
    sh.protected_ranges_dirty = true;
    crate::xlsx::save_atomic(&seed_path, &seed).unwrap();

    let sqref_of = |wb: &Workbook, title: &str| -> Option<Vec<(u32, u32, u32, u32)>> {
        wb.sheets[0]
            .protected_ranges
            .iter()
            .find(|pr| pr.title == title)
            .map(|pr| pr.sqref.clone())
    };

    // 1) Sequential single-row deletes (row 4 then row 2, 1-based => indices 3 then 1).
    let mut wb_seq = crate::xlsx::load(&seed_path).unwrap();
    delete_row_intervals_wb(&mut wb_seq, 0, &[(3, 3)]);
    delete_row_intervals_wb(&mut wb_seq, 0, &[(1, 1)]);
    let seq_out = dir.path().join("seq_out.xlsx");
    crate::xlsx::save_atomic(&seq_out, &wb_seq).unwrap();
    let wb_seq_reopened = crate::xlsx::load(&seq_out).unwrap();

    // 2) Multi-band delete of the exact same rows in one call: [(1, 1), (3, 3)].
    let mut wb_multi = crate::xlsx::load(&seed_path).unwrap();
    delete_row_intervals_wb(&mut wb_multi, 0, &[(1, 1), (3, 3)]);
    let multi_out = dir.path().join("multi_out.xlsx");
    crate::xlsx::save_atomic(&multi_out, &wb_multi).unwrap();
    let wb_multi_reopened = crate::xlsx::load(&multi_out).unwrap();

    for (label, wb) in [
        ("seq-mem", &wb_seq),
        ("seq-reopened", &wb_seq_reopened),
        ("multi-mem", &wb_multi),
        ("multi-reopened", &wb_multi_reopened),
    ] {
        assert_eq!(
            sqref_of(wb, "WholeCol"),
            Some(vec![(0, 0, MAX_ROWS - 1, 0)]),
            "{label}: whole-column A1:A1048576 must keep end row {}",
            MAX_ROWS - 1
        );
        assert_eq!(
            sqref_of(wb, "FiniteLocal"),
            Some(vec![(0, 1, 7, 1)]),
            "{label}: finite B1:B10 must shrink by 2 rows to B1:B8"
        );
        assert_eq!(
            sqref_of(wb, "DeletedFinite"),
            None,
            "{label}: fully deleted C2:C2 range must be removed"
        );
        assert_eq!(
            sqref_of(wb, "Mixed"),
            Some(vec![(0, 3, MAX_ROWS - 1, 3), (1, 4, 3, 4)]),
            "{label}: whole-column part stays full axis while finite E3:E6 shrinks to E2:E4"
        );
    }

    // 3) Contiguous multi-row delete [(1, 2)] must also preserve whole-column ranges.
    let mut wb_contig = crate::xlsx::load(&seed_path).unwrap();
    delete_row_intervals_wb(&mut wb_contig, 0, &[(1, 2)]);
    let contig_out = dir.path().join("contig_out.xlsx");
    crate::xlsx::save_atomic(&contig_out, &wb_contig).unwrap();
    let wb_contig_reopened = crate::xlsx::load(&contig_out).unwrap();
    for (label, wb) in [("contig-mem", &wb_contig), ("contig-reopened", &wb_contig_reopened)] {
        assert_eq!(sqref_of(wb, "WholeCol"), Some(vec![(0, 0, MAX_ROWS - 1, 0)]), "{label}");
        assert_eq!(sqref_of(wb, "FiniteLocal"), Some(vec![(0, 1, 7, 1)]), "{label}");
        assert_eq!(sqref_of(wb, "DeletedFinite"), None, "{label}");
        assert_eq!(
            sqref_of(wb, "Mixed"),
            Some(vec![(0, 3, MAX_ROWS - 1, 3), (1, 4, 3, 4)]),
            "{label}"
        );
    }
}

// =========================================================================
// #11: Sheet::column_span / Store::column_span must preserve row alignment
// =========================================================================

#[test]
fn m5p3a_11_column_span_preserves_row_alignment_across_empty_pages() {
    let mut sheet = Sheet::new("SpanTest");

    // 1) Reversed range returns empty.
    assert!(sheet.column_span(5, 3, 0).is_empty());
    assert!(sheet.cells().column_span(5, 3, 0).is_empty());

    // 2) Completely empty column returns r2 - r1 + 1 empty cells (both within page and across pages).
    let empty_short = sheet.column_span(0, 9, 0);
    assert_eq!(empty_short.len(), 10);
    assert!(empty_short.iter().all(|c| c.value == Value::Empty && c.formula.is_none()));

    let empty_cross = sheet.cells().column_span(100, 620, 0);
    assert_eq!(empty_cross.len(), 521);
    assert!(empty_cross.iter().all(|c| c.value == Value::Empty));

    // 3) Within-page gap + trailing empty rows beyond slab.len().
    set_num(&mut sheet, 0, 0, 10.0);
    set_num(&mut sheet, 6, 0, 50.0);
    let within = sheet.column_span(0, 10, 0);
    assert_eq!(within.len(), 11);
    assert_eq!(within[0].value, Value::Number(10.0));
    assert_eq!(within[6].value, Value::Number(50.0));
    for r in (0..=10).filter(|&r| r != 0 && r != 6) {
        assert_eq!(within[r].value, Value::Empty, "row {r} must be empty");
    }

    // 4) Cross-page boundary: A1 (row 0) and A257 (row 256) populated -> must return 257 aligned items.
    let mut cross_sheet = Sheet::new("CrossPage");
    set_num(&mut cross_sheet, 0, 0, 10.0);
    set_num(&mut cross_sheet, 256, 0, 50.0);
    let span_257 = cross_sheet.column_span(0, 256, 0);
    assert_eq!(span_257.len(), 257, "A1:A257 must return 257 row-aligned items");
    assert_eq!(span_257[0].value, Value::Number(10.0));
    assert_eq!(span_257[1].value, Value::Empty);
    assert_eq!(span_257[255].value, Value::Empty);
    assert_eq!(span_257[256].value, Value::Number(50.0));

    // 5) Skipping completely empty middle page (page 1 empty; page 0 row 0 and page 2 row 512 populated).
    let mut skip_sheet = Sheet::new("SkipEmptyPage");
    set_num(&mut skip_sheet, 0, 0, 11.0);
    set_num(&mut skip_sheet, 512, 0, 99.0);
    let span_513 = skip_sheet.cells().column_span(0, 512, 0);
    assert_eq!(span_513.len(), 513);
    assert_eq!(span_513[0].value, Value::Number(11.0));
    assert_eq!(span_513[512].value, Value::Number(99.0));
    assert!(
        span_513[1..512].iter().all(|c| c.value == Value::Empty),
        "empty rows 1..512 must remain Empty"
    );

    // 6) Existing intermediate page lacking col 0 (col 1 populated on page 1) + non-zero r1 + trailing empties.
    set_text(&mut skip_sheet, 300, 1, "col1-only");
    set_text(&mut skip_sheet, 769, 0, "end");
    let sub_span = skip_sheet.column_span(100, 775, 0);
    assert_eq!(sub_span.len(), 676);
    assert_eq!(sub_span[512 - 100].value, Value::Number(99.0));
    assert_eq!(sub_span[769 - 100].value, Value::Text("end".into()));
    assert_eq!(sub_span[300 - 100].value, Value::Empty);
    assert_eq!(sub_span[775 - 100].value, Value::Empty);

    // 7) Mixed slab types (Numbers, Values, Mixed with formula) across pages.
    let mut mixed_sheet = Sheet::new("MixedSlabs");
    set_num(&mut mixed_sheet, 0, 2, 1.5);
    set_text(&mut mixed_sheet, 256, 2, "mid");
    mixed_sheet.set(
        512,
        2,
        Cell {
            value: Value::Number(2.0),
            formula: Some("=1+1".into()),
        },
    );
    let mixed_span = mixed_sheet.column_span(0, 515, 2);
    assert_eq!(mixed_span.len(), 516);
    assert_eq!(mixed_span[0].value, Value::Number(1.5));
    assert_eq!(mixed_span[256].value, Value::Text("mid".into()));
    assert_eq!(mixed_span[512].value, Value::Number(2.0));
    assert_eq!(mixed_span[512].formula.as_deref(), Some("=1+1"));
    assert_eq!(mixed_span[515].value, Value::Empty);
}

// =========================================================================
// #26: build_report_sheet must reserve style slot 0 for default style
// =========================================================================

#[test]
fn m5p3a_26_batch_convert_report_header_style_survives_remap_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let out_dir = dir.path().join("out");
    let result = BatchResult {
        records: vec![
            FileRecord {
                input: ConvertInput::from_path(PathBuf::from("a.xls"), PathBuf::new()),
                status: FileStatus::Done {
                    outputs: vec![out_dir.join("a.xlsx")],
                    elapsed_ms: 42,
                },
            },
            FileRecord {
                input: ConvertInput::from_path(PathBuf::from("b.csv"), PathBuf::new()),
                status: FileStatus::Skipped("目标文件已存在：b.xlsx".into()),
            },
            FileRecord {
                input: ConvertInput::from_path(PathBuf::from("c.xlsx"), PathBuf::new()),
                status: FileStatus::Failed("文件已加密，需要打开密码".into()),
            },
            FileRecord {
                input: ConvertInput::from_path(PathBuf::from("d.xlsx"), PathBuf::new()),
                status: FileStatus::Pending,
            },
        ],
        summary: BatchSummary {
            total: 4,
            succeeded: 1,
            skipped: 1,
            failed: 1,
            pending: 1,
            output_files: 1,
            total_elapsed_ms: 55,
            cancelled: false,
        },
        output_dir: out_dir,
        format: ConvertFormat::Xlsx,
    };

    let (mut report_sheet, report_styles) = build_report_sheet(&result);

    // Before remap: slot 0 in report_styles must be the default unstyled entry, NOT the header style.
    let default_st = report_styles.get(0);
    assert!(!default_st.bold, "default style slot 0 must not be bold");
    assert_eq!(default_st.fill, None, "default style slot 0 must have no fill");
    assert_eq!(
        default_st.border[BorderSide::Bottom.idx()].style,
        0,
        "default style slot 0 must have no bottom border"
    );
    for col in 0..7u32 {
        let sid = report_sheet.style_of(0, col);
        assert_ne!(sid, 0, "header col {col} must not occupy default style slot 0");
        let st = report_styles.get(sid);
        assert!(st.bold);
        assert_eq!(st.fill, Some([232, 240, 250]));
        assert_ne!(st.border[BorderSide::Bottom.idx()].style, 0);
    }

    // Remap into a target workbook (matching real "插入报告工作表" flow).
    let mut wb = Workbook::new_blank();
    remap_sheet_styles_into(&mut report_sheet, &report_styles, &mut wb.styles);
    wb.sheets.push(report_sheet);

    let check_report = |book: &Workbook, stage: &str| {
        let sh = book
            .sheets
            .iter()
            .find(|s| s.name == "批量转换报告")
            .expect("report sheet present");
        for col in 0..7u32 {
            let sid = sh.style_of(0, col);
            assert_ne!(sid, 0, "{stage}: header col {col} lost non-zero style id");
            let st = book.styles.get(sid);
            assert!(st.bold, "{stage}: header col {col} must stay bold");
            assert_eq!(
                st.fill,
                Some([232, 240, 250]),
                "{stage}: header col {col} must keep light-blue fill"
            );
            assert_ne!(
                st.border[BorderSide::Bottom.idx()].style,
                0,
                "{stage}: header col {col} must keep bottom border"
            );
        }
        // Status cell D2 ("完成") keeps green badge style.
        let done_st = book.styles.get(sh.style_of(1, 3));
        assert!(done_st.bold, "{stage}: done status must be bold");
        assert_eq!(done_st.fill, Some([232, 246, 236]), "{stage}: done status fill");
        // Blank cell outside report stays default unstyled.
        let blank_st = book.styles.get(sh.style_of(10, 3));
        assert!(!blank_st.bold, "{stage}: blank cell must not inherit header bold");
        assert_eq!(blank_st.fill, None, "{stage}: blank cell must not inherit header fill");
        assert_eq!(
            blank_st.border[BorderSide::Bottom.idx()].style,
            0,
            "{stage}: blank cell must not inherit header bottom border"
        );
    };

    check_report(&wb, "after-remap");

    let path = dir.path().join("batch_report_remapped.xlsx");
    crate::xlsx::save_atomic(&path, &wb).unwrap();
    let reopened = crate::xlsx::load(&path).unwrap();
    check_report(&reopened, "after-reopen");
}

// =========================================================================
// #402: Audit compaction enforces max_embedded_bytes at 2 dense commits
// =========================================================================

#[test]
fn m5p3a_402_audit_compaction_enforces_embedded_budget_at_two_dense_commits() {
    let kp = generate_keypair().unwrap();
    let author = AuditAuthor {
        display_name: "财务甲".into(),
        os_user: "tester".into(),
        machine: "BOX".into(),
        pubkey_hex: kp.pubkey_hex.clone(),
    };

    let assert_all_history_accounted = |log: &AuditLog, wb: &Workbook, expected_head: u64| {
        let encoded = log.encode_compact_bytes().unwrap();
        let decoded = AuditLog::decode_compact_bytes(&encoded).unwrap();
        assert_eq!(decoded.commits, log.commits);
        let ver = decoded.verify_against_workbook(wb);
        assert_eq!(ver.severity, AuditSeverity::Verified, "{:?}", ver.issues);
        let mut seqs = Vec::new();
        for arch in &log.unarchived {
            let av = decoded.verify_cold_archive(arch);
            assert!(av.valid, "cold archive invalid: {}", av.summary);
            seqs.extend(arch.commits.iter().map(|c| c.seq));
        }
        seqs.extend(decoded.commits.iter().map(|c| c.seq));
        assert_eq!(seqs, (1..=expected_head).collect::<Vec<_>>());
    };

    // Sub-case A: Custom 2500-byte budget with dense decimal commits (qcaudit.log:19 pattern).
    // Two 70-cell decimal commits exceed 2500 B together, while 1 commit fits cleanly under 2500 B.
    {
        let mut wb = Workbook::new_blank();
        let mut log = AuditLog::enable(&wb, author.clone(), &kp, 1_700_000_000_000).unwrap();
        log.max_embedded_bytes = 2500;
        for step in 1..=3u32 {
            let base = wb.clone();
            for r in 0..70u32 {
                let v = ((r + 1) * (r + step) + 1) as f64 / 97.0;
                set_num(&mut wb.sheets[0], r, 0, v);
            }
            let diff = compute_net_diff(&base, &wb, &author, &HashMap::new(), &[]);
            log.append_commit(
                &wb,
                author.clone(),
                &kp,
                "保存修改",
                &diff,
                &[],
                None,
                1_700_000_000_000 + u64::from(step) * 60_000,
            )
            .unwrap();
        }
        let encoded_len = log.encoded_compact_len().unwrap();
        assert!(
            encoded_len <= 2500,
            "custom 2500 B budget must fold down to 1 detailed commit when 2 exceed budget: len={encoded_len}, commits={}",
            log.commits.len()
        );
        assert_eq!(log.commits.len(), 1);
        assert_all_history_accounted(&log, &wb, 4);
    }

    // Sub-case B: Default 512 KiB budget with 120-cell dense long-formula commits (~295 KB each)
    // plus continuous rolling across 4 steps.
    {
        let mut wb = Workbook::new_blank();
        let mut log = AuditLog::enable(&wb, author.clone(), &kp, 1_700_000_000_000).unwrap();
        let mut seed = 0x517c_c1b7_2722_0a95u64;
        let alphabet = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789ab";

        for step in 1..=4u32 {
            let base = wb.clone();
            let col = step - 1;
            for r in 0..120u32 {
                let mut terms = Vec::with_capacity(14);
                for _ in 0..14 {
                    let term: String = (0..235)
                        .map(|_| {
                            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                            alphabet[(seed >> 58) as usize] as char
                        })
                        .collect();
                    terms.push(format!("\"{term}\""));
                }
                wb.sheets[0].set(
                    r,
                    col,
                    Cell {
                        value: Value::Empty,
                        formula: Some(format!("={}", terms.join("&")).into()),
                    },
                );
            }
            let diff = compute_net_diff(&base, &wb, &author, &HashMap::new(), &[]);
            log.append_commit(
                &wb,
                author.clone(),
                &kp,
                "保存公式",
                &diff,
                &[],
                None,
                1_700_000_000_000 + u64::from(step) * 60_000,
            )
            .unwrap();
            let encoded_len = log.encoded_compact_len().unwrap();
            assert!(
                encoded_len <= DEFAULT_MAX_EMBEDDED_BYTES as usize,
                "step {step}: default 512 KiB budget exceeded (len={encoded_len}, commits={})",
                log.commits.len()
            );
            if step >= 2 {
                assert_eq!(
                    log.commits.len(),
                    1,
                    "step {step}: must fold older dense commit to stay within 512 KiB"
                );
            }
            assert_all_history_accounted(&log, &wb, u64::from(step) + 1);
        }
    }

    // Sub-case C: Ultra-dense commits (120 cells x 23 random 235-char terms, flow05.log pattern)
    // where even a single commit exceeds 512 KiB: compaction must still fold down to 1 commit
    // (not stop at 2), stay readable & Verified, and archive prior commits.
    {
        let mut wb = Workbook::new_blank();
        let mut log = AuditLog::enable(&wb, author.clone(), &kp, 1_700_000_000_000).unwrap();
        let mut seed = 1u64;
        let alphabet = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789ab";

        for step in 1..=3u32 {
            let base = wb.clone();
            let term_count = if step == 1 { 4 } else { 23 };
            for r in 0..120u32 {
                let mut terms = Vec::with_capacity(term_count);
                for _ in 0..term_count {
                    let term: String = (0..235)
                        .map(|_| {
                            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                            alphabet[(seed >> 58) as usize] as char
                        })
                        .collect();
                    terms.push(format!("\"{term}\""));
                }
                wb.sheets[0].set(
                    r,
                    0,
                    Cell {
                        value: Value::Empty,
                        formula: Some(format!("={}", terms.join("&")).into()),
                    },
                );
            }
            let diff = compute_net_diff(&base, &wb, &author, &HashMap::new(), &[]);
            log.append_commit(
                &wb,
                author.clone(),
                &kp,
                "保存大公式",
                &diff,
                &[],
                None,
                1_700_000_000_000 + u64::from(step) * 60_000,
            )
            .unwrap();
            if step >= 2 {
                assert_eq!(
                    log.commits.len(),
                    1,
                    "step {step}: over-budget ultra-dense log must fold down to minimum 1 commit"
                );
            }
            assert_all_history_accounted(&log, &wb, u64::from(step) + 1);
        }
    }
}

// =========================================================================
// #162: ensure_quote_prefix & ensure_shrink_to_fit must handle "0"/"false"
// =========================================================================

#[test]
fn m5p3a_162_fixups_quote_prefix_and_shrink_to_fit_update_false_and_zero_attrs() {
    let dir = tempfile::tempdir().unwrap();

    let make_book_with_xf0 = |name: &str, xf0: &str| -> PathBuf {
        let path = dir.path().join(name);
        let mut wb = Workbook::new_blank();
        set_text(&mut wb.sheets[0], 0, 0, "00123");
        set_text(&mut wb.sheets[0], 0, 1, "00456");
        crate::xlsx::save_atomic(&path, &wb).unwrap();

        let styles = String::from_utf8(read_part_file(&path, "xl/styles.xml").unwrap()).unwrap();
        let start = styles.find("<cellXfs").unwrap();
        let end = styles[start..].find("</cellXfs>").unwrap() + start + "</cellXfs>".len();
        let mut patched = String::new();
        patched.push_str(&styles[..start]);
        patched.push_str(&format!("<cellXfs count=\"1\">{xf0}</cellXfs>"));
        patched.push_str(&styles[end..]);
        roxmltree::Document::parse(&patched).expect("seeded styles.xml must be valid");
        crate::patch::append_entry(&path, "xl/styles.xml", patched.as_bytes()).unwrap();
        path
    };

    let cell_xfs_count = |styles_xml: &str| -> usize {
        let doc = roxmltree::Document::parse(styles_xml).expect("styles.xml must parse cleanly");
        doc.descendants()
            .find(|n| n.has_tag_name("cellXfs"))
            .unwrap()
            .children()
            .filter(|n| n.has_tag_name("xf"))
            .count()
    };

    // Part A: ensure_quote_prefix across missing, "0", and "false".
    let quote_cases = [
        (
            "quote_missing.xlsx",
            r#"<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>"#,
        ),
        (
            "quote_zero.xlsx",
            r#"<xf quotePrefix="0" numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>"#,
        ),
        (
            "quote_false.xlsx",
            r#"<xf quotePrefix="false" numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>"#,
        ),
    ];
    for (fname, xf0) in quote_cases {
        let path = make_book_with_xf0(fname, xf0);
        let changed = ensure_quote_prefix(
            &path,
            &[("xl/worksheets/sheet1.xml".to_string(), vec![(0, 0)])],
        )
        .unwrap();
        assert_eq!(changed, 1, "{fname}: expected 1 cell updated");

        let styles_after =
            String::from_utf8(read_part_file(&path, "xl/styles.xml").unwrap()).unwrap();
        let count_after = cell_xfs_count(&styles_after);
        assert_eq!(count_after, 2, "{fname}: expected cloned xf");

        let reloaded = crate::xlsx::load(&path).unwrap();
        assert!(
            reloaded.styles.quote_of(reloaded.sheets[0].style_of(0, 0)),
            "{fname}: A1 must reload with quotePrefix=true; styles={styles_after}"
        );
        assert!(
            !reloaded.styles.quote_of(reloaded.sheets[0].style_of(0, 1)),
            "{fname}: sibling B1 sharing original xf must stay quotePrefix=false"
        );

        // Idempotent re-run must not add another xf or report further changes.
        let again = ensure_quote_prefix(
            &path,
            &[("xl/worksheets/sheet1.xml".to_string(), vec![(0, 0)])],
        )
        .unwrap();
        assert_eq!(again, 0, "{fname}: second run must be idempotent");
        let styles_again =
            String::from_utf8(read_part_file(&path, "xl/styles.xml").unwrap()).unwrap();
        assert_eq!(cell_xfs_count(&styles_again), count_after, "{fname}: no extra xf");
    }

    // Part B: ensure_shrink_to_fit across missing, shrinkToFit="0", "false", applyAlignment="0"/"false".
    let shrink_cases = [
        (
            "shrink_missing.xlsx",
            r#"<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0"/>"#,
            false,
        ),
        (
            "shrink_zero.xlsx",
            r#"<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0" applyAlignment="1"><alignment shrinkToFit="0"/></xf>"#,
            false,
        ),
        (
            "shrink_false.xlsx",
            r#"<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0" applyAlignment="1"><alignment shrinkToFit="false"/></xf>"#,
            false,
        ),
        (
            "shrink_apply0.xlsx",
            r#"<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0" applyAlignment="0"><alignment horizontal="left" shrinkToFit="0"/></xf>"#,
            false,
        ),
        (
            "shrink_apply_false_on_true.xlsx",
            r#"<xf numFmtId="0" fontId="0" fillId="0" borderId="0" xfId="0" applyAlignment="false"><alignment shrinkToFit="1"/></xf>"#,
            true,
        ),
    ];
    for (fname, xf0, orig_had_shrink_one) in shrink_cases {
        let path = make_book_with_xf0(fname, xf0);
        let changed = ensure_shrink_to_fit(
            &path,
            &[("Sheet1".to_string(), vec![(0, 0)], Vec::new(), Vec::new())],
        )
        .unwrap();
        assert_eq!(changed, 1, "{fname}: expected 1 cell updated");

        let styles_after =
            String::from_utf8(read_part_file(&path, "xl/styles.xml").unwrap()).unwrap();
        let doc = roxmltree::Document::parse(&styles_after)
            .unwrap_or_else(|e| panic!("{fname}: invalid XML after ensure_shrink_to_fit: {e}\n{styles_after}"));
        let xfs: Vec<_> = doc
            .descendants()
            .find(|n| n.has_tag_name("cellXfs"))
            .unwrap()
            .children()
            .filter(|n| n.has_tag_name("xf"))
            .collect();
        let count_after = xfs.len();
        assert_eq!(count_after, 2, "{fname}: expected cloned xf");
        let new_xf = xfs[1];
        assert!(
            matches!(new_xf.attribute("applyAlignment"), Some("1" | "true")),
            "{fname}: cloned xf must have applyAlignment=\"1\": {styles_after}"
        );
        let align = new_xf
            .children()
            .find(|n| n.has_tag_name("alignment"))
            .expect("cloned xf must contain <alignment>");
        assert!(
            matches!(align.attribute("shrinkToFit"), Some("1" | "true")),
            "{fname}: cloned <alignment> must have shrinkToFit=\"1\": {styles_after}"
        );

        let reloaded = crate::xlsx::load(&path).unwrap();
        assert!(
            reloaded.styles.get(reloaded.sheets[0].style_of(0, 0)).shrink_to_fit,
            "{fname}: A1 must reload with shrink_to_fit=true"
        );
        if !orig_had_shrink_one {
            assert!(
                !reloaded.styles.get(reloaded.sheets[0].style_of(0, 1)).shrink_to_fit,
                "{fname}: sibling B1 must keep shrink_to_fit=false"
            );
        }

        // Idempotent re-run must not add another xf or report further changes.
        let again = ensure_shrink_to_fit(
            &path,
            &[("Sheet1".to_string(), vec![(0, 0)], Vec::new(), Vec::new())],
        )
        .unwrap();
        assert_eq!(again, 0, "{fname}: second run must be idempotent");
        let styles_again =
            String::from_utf8(read_part_file(&path, "xl/styles.xml").unwrap()).unwrap();
        assert_eq!(cell_xfs_count(&styles_again), count_after, "{fname}: no extra xf");
    }
}

// =========================================================================
// #258: timePeriod CF rules must write period-accurate Excel formulas
// =========================================================================

#[test]
fn m5p3a_258_time_period_cf_rules_emit_period_accurate_formulas() {
    let dir = tempfile::tempdir().unwrap();

    let add_all_periods = |wb: &mut Workbook| {
        let sh = &mut wb.sheets[0];
        sh.cf.dxfs.push(Dxf {
            fill: Some([255, 220, 220]),
            ..Default::default()
        });
        for (idx, period) in TimePeriod::ALL.into_iter().enumerate() {
            let col = idx as u32;
            set_num(sh, 0, col, 45_658.0);
            sh.cf.blocks.push(CfBlock {
                ranges: vec![(0, col, 0, col)],
                rules: vec![CfRule {
                    kind: CfKind::TimePeriod { period, dxf: 0 },
                    stop: false,
                    priority: idx as u32 + 1,
                }],
                pivot: false,
            });
        }
        sh.cf_dirty = true;
    };

    // 1) Fresh save path
    let fresh_path = dir.path().join("cf_time_period_fresh.xlsx");
    let mut fresh_wb = Workbook::new_blank();
    add_all_periods(&mut fresh_wb);
    crate::xlsx::save_atomic(&fresh_path, &fresh_wb).unwrap();

    // 2) Template / in-place patch save path
    let template_path = dir.path().join("cf_time_period_template.xlsx");
    let mut base_wb = Workbook::new_blank();
    set_num(&mut base_wb.sheets[0], 0, 0, 45_658.0);
    crate::xlsx::save_atomic(&template_path, &base_wb).unwrap();
    let mut patched_wb = crate::xlsx::load(&template_path).unwrap();
    add_all_periods(&mut patched_wb);
    crate::xlsx::save_atomic(&template_path, &patched_wb).unwrap();

    let reference_dates = [
        (2025, 1, 1),   // Wednesday, Jan 1 (year boundary for lastWeek & lastMonth)
        (2025, 3, 31),  // Monday, Mar 31 (month length 28/30 boundary for lastMonth & nextMonth)
        (2025, 12, 28), // Sunday, Dec 28 (year boundary for thisWeek & nextMonth)
    ];
    let offsets = [
        -35i64, -31, -28, -14, -8, -7, -6, -2, -1, 0, 1, 2, 6, 7, 8, 13, 14, 28, 31, 35,
    ];

    for (mode, path) in [("fresh", &fresh_path), ("template", &template_path)] {
        let sheet_xml = zip_read_string(path, "xl/worksheets/sheet1.xml");
        let doc = roxmltree::Document::parse(&sheet_xml).unwrap();
        let mut formulas_by_period: HashMap<&'static str, (u32, String)> = HashMap::new();
        for rule in doc
            .descendants()
            .filter(|n| n.has_tag_name("cfRule") && n.attribute("type") == Some("timePeriod"))
        {
            let tp = rule
                .attribute("timePeriod")
                .expect("timePeriod attr must exist");
            let period = TimePeriod::from_ooxml(tp)
                .unwrap_or_else(|| panic!("{mode}: unknown timePeriod {tp}"));
            let col = TimePeriod::ALL
                .iter()
                .position(|&p| p == period)
                .unwrap() as u32;
            let fml = rule
                .children()
                .find(|n| n.has_tag_name("formula"))
                .and_then(|n| n.text())
                .unwrap_or("")
                .trim()
                .to_owned();
            assert!(!fml.is_empty(), "{mode}: missing <formula> for {tp}");
            formulas_by_period.insert(period.as_ooxml(), (col, fml));
        }
        assert_eq!(
            formulas_by_period.len(),
            TimePeriod::ALL.len(),
            "{mode}: all 10 timePeriod rules must be written"
        );

        for (y, m, d) in reference_dates {
            let today_serial = functions::date_to_serial_in(DateSystem::D1900, y, m, d).unwrap() as i64;
            let unix_secs = (today_serial - 25_569) * 86_400 + 12 * 3600;
            functions::with_clock_at(unix_secs, 0, || {
                let mut eval_wb = Workbook::new_blank();
                for period in TimePeriod::ALL {
                    let (col, fml) = &formulas_by_period[period.as_ooxml()];
                    let expr = format!("={fml}");
                    for &delta in &offsets {
                        let serial = (today_serial + delta) as f64;
                        set_num(&mut eval_wb.sheets[0], 0, *col, serial);
                        let expected = period.matches_serial_in(serial, today_serial, DateSystem::D1900);
                        let actual = eval_formula(&eval_wb, 0, &expr);
                        assert_eq!(
                            actual,
                            FValue::Bool(expected),
                            "{mode}: period={} today={y}-{m:02}-{d:02} delta={delta} formula={fml}",
                            period.as_ooxml()
                        );
                    }
                    // Also check non-integer date-time values (fractional day timestamps).
                    for frac_serial in [today_serial as f64 + 0.75, (today_serial - 1) as f64 + 0.5] {
                        set_num(&mut eval_wb.sheets[0], 0, *col, frac_serial);
                        let expected =
                            period.matches_serial_in(frac_serial, today_serial, DateSystem::D1900);
                        let actual = eval_formula(&eval_wb, 0, &expr);
                        assert_eq!(
                            actual,
                            FValue::Bool(expected),
                            "{mode}: fractional date period={} today={y}-{m:02}-{d:02} serial={frac_serial} formula={fml}",
                            period.as_ooxml()
                        );
                    }
                }
            });
        }

        // Roundtrip reload preserves all 10 TimePeriod variants.
        let reopened = crate::xlsx::load(path).unwrap();
        let reloaded_periods: HashSet<&'static str> = reopened.sheets[0]
            .cf
            .blocks
            .iter()
            .flat_map(|b| b.rules.iter())
            .filter_map(|r| match r.kind {
                CfKind::TimePeriod { period, .. } => Some(period.as_ooxml()),
                _ => None,
            })
            .collect();
        assert_eq!(reloaded_periods.len(), TimePeriod::ALL.len(), "{mode}: reload lost periods");
    }
}

// =========================================================================
// #1237: showDropDowns="0"/"false" must survive refresh and save+reopen
// =========================================================================

#[test]
fn m5p3a_1237_pivot_show_drop_downs_false_survives_refresh_and_save_reopen() {
    let dir = tempfile::tempdir().unwrap();

    for spell in ["0", "false"] {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        set_text(&mut wb.sheets[0], 0, 0, "Region");
        set_text(&mut wb.sheets[0], 0, 1, "Item");
        set_text(&mut wb.sheets[0], 0, 2, "Amount");
        set_text(&mut wb.sheets[0], 1, 0, "East");
        set_text(&mut wb.sheets[0], 1, 1, "Pen");
        set_num(&mut wb.sheets[0], 1, 2, 100.0);
        set_text(&mut wb.sheets[0], 2, 0, "West");
        set_text(&mut wb.sheets[0], 2, 1, "Pen");
        set_num(&mut wb.sheets[0], 2, 2, 200.0);
        wb.sheets.push(Sheet::new("Report"));

        let mut p = build_pivot_model(
            &wb,
            "Sales",
            (0, 0, 2, 2),
            vec![AxisField::plain(0)],
            Vec::new(),
            vec![ValueField {
                col: 2,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            (0, 0),
        );
        p.options.row_ext[0].hidden_items.push("West".into());
        attach_pivot(&mut wb, p);

        let src_path = dir.path().join(format!("dropdown_{spell}_in.xlsx"));
        crate::xlsx::save_atomic(&src_path, &wb).unwrap();

        let pt_part = zip_part_names_with_prefix(&src_path, "xl/pivotTables/pivotTable")
            .into_iter()
            .next()
            .unwrap();
        let pt_xml = zip_read_string(&src_path, &pt_part);
        let patched_pt = pt_xml.replacen(
            "<pivotTableDefinition ",
            &format!("<pivotTableDefinition showDropDowns=\"{spell}\" "),
            1,
        );
        assert_ne!(patched_pt, pt_xml);
        crate::patch::append_entry(&src_path, &pt_part, patched_pt.as_bytes()).unwrap();

        // 1) Initial load: hidden dropdown buttons, hidden member & values intact.
        let mut loaded = crate::xlsx::load(&src_path).unwrap();
        assert_eq!(loaded.pivots.len(), 1);
        assert!(
            loaded.pivots[0].last_meta.filter_buttons.is_empty(),
            "spell={spell}: filter_buttons must be empty on initial load"
        );
        assert_eq!(
            loaded.pivots[0].options.row_ext[0].hidden_items,
            vec!["West".to_string()],
            "spell={spell}: hidden member must survive load"
        );

        // 2) Refresh via compute_table_with_styles: must keep dropdown buttons hidden AND data accurate.
        let refreshed = compute_pivot(&loaded, &loaded.pivots[0]);
        assert!(
            refreshed.meta.filter_buttons.is_empty(),
            "spell={spell}: filter_buttons must stay empty after compute_table refresh"
        );
        assert_eq!(
            grid_strings(&refreshed),
            vec![
                vec!["East".to_string(), "100".to_string()],
                vec!["总计".to_string(), "100".to_string()],
            ],
            "spell={spell}: data and hidden member must stay accurate after refresh"
        );

        // 3) Rewrite & save -> written pivotTable XML must preserve showDropDowns="0".
        let model = loaded.pivots.remove(0);
        attach_pivot(&mut loaded, model);
        let out_path = dir.path().join(format!("dropdown_{spell}_out.xlsx"));
        crate::xlsx::save_atomic(&out_path, &loaded).unwrap();

        let saved_pt_part = zip_part_names_with_prefix(&out_path, "xl/pivotTables/pivotTable")
            .into_iter()
            .next()
            .unwrap();
        let saved_pt_xml = zip_read_string(&out_path, &saved_pt_part);
        let saved_doc = roxmltree::Document::parse(&saved_pt_xml).unwrap();
        assert_eq!(
            saved_doc.root_element().attribute("showDropDowns"),
            Some("0"),
            "spell={spell}: saved pivotTable XML must preserve showDropDowns=\"0\": {saved_pt_xml}"
        );

        // 4) Reopen saved workbook: filter_buttons stay hidden both on load and after another refresh.
        let reopened = crate::xlsx::load(&out_path).unwrap();
        assert_eq!(reopened.pivots.len(), 1);
        assert!(
            reopened.pivots[0].last_meta.filter_buttons.is_empty(),
            "spell={spell}: filter_buttons must stay empty after save+reopen"
        );
        let reopened_cp = compute_pivot(&reopened, &reopened.pivots[0]);
        assert!(
            reopened_cp.meta.filter_buttons.is_empty(),
            "spell={spell}: filter_buttons must stay empty after reopen+refresh"
        );
        assert_eq!(
            grid_strings(&reopened_cp),
            vec![
                vec!["East".to_string(), "100".to_string()],
                vec!["总计".to_string(), "100".to_string()],
            ]
        );
    }
}

// =========================================================================
// #1241: ShowAs::Index must not underflow tiny non-zero values to #DIV/0!
// =========================================================================

#[test]
fn m5p3a_1241_pivot_show_as_index_handles_tiny_nonzero_without_underflow_div0() {
    let run_single = |amount: f64| -> (Value, Vec<Vec<Value>>) {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        set_text(&mut wb.sheets[0], 0, 0, "Region");
        set_text(&mut wb.sheets[0], 0, 1, "Product");
        set_text(&mut wb.sheets[0], 0, 2, "Sales");
        set_text(&mut wb.sheets[0], 1, 0, "East");
        set_text(&mut wb.sheets[0], 1, 1, "Pen");
        set_num(&mut wb.sheets[0], 1, 2, amount);
        wb.sheets.push(Sheet::new("Report"));

        let mut p = build_pivot_model(
            &wb,
            "Sales",
            (0, 0, 1, 2),
            vec![AxisField::plain(0)],
            vec![AxisField::plain(1)],
            vec![ValueField {
                col: 2,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            (0, 0),
        );
        let raw = compute_pivot(&wb, &p).grid.rows[0][1].clone();
        p.spec.values[0].show_as = ShowAs::Index;
        let idx_rows = compute_pivot(&wb, &p).grid.rows;
        (raw, idx_rows)
    };

    for amount in [1.0, 1e-130, 1e-200, 1e-300, 1e200] {
        let (raw, rows) = run_single(amount);
        assert_eq!(raw, Value::Number(amount), "normal aggregation for {amount:e}");
        for r in 0..2 {
            for c in 1..=2 {
                match rows[r][c] {
                    Value::Number(v) => assert!(
                        (v - 1.0).abs() < 1e-12,
                        "amount={amount:e} cell ({r},{c}) expected 1.0, got {v}"
                    ),
                    ref other => panic!(
                        "amount={amount:e} cell ({r},{c}) expected Number(1.0), got {other:?}"
                    ),
                }
            }
        }
    }

    // True zero must still produce #DIV/0!.
    let (raw_zero, rows_zero) = run_single(0.0);
    assert_eq!(raw_zero, Value::Number(0.0));
    for r in 0..2 {
        for c in 1..=2 {
            assert_eq!(
                rows_zero[r][c],
                Value::Error(ErrKind::Div0),
                "true zero cell ({r},{c}) must return #DIV/0!"
            );
        }
    }

    // Multi-cell tiny 2x2 table: East/Pen = 1e-200, East/Book = 3e-200, West/Pen = 2e-200, West/Book = 4e-200.
    // Grand = 10e-200, East = 4e-200, Pen = 3e-200 => Index(East, Pen) = (1 * 10) / (4 * 3) = 10/12.
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    set_text(&mut wb.sheets[0], 0, 0, "Region");
    set_text(&mut wb.sheets[0], 0, 1, "Product");
    set_text(&mut wb.sheets[0], 0, 2, "Sales");
    let entries = [
        ("East", "Book", 3e-200),
        ("East", "Pen", 1e-200),
        ("West", "Book", 4e-200),
        ("West", "Pen", 2e-200),
    ];
    for (i, (reg, prod, amt)) in entries.into_iter().enumerate() {
        let r = i as u32 + 1;
        set_text(&mut wb.sheets[0], r, 0, reg);
        set_text(&mut wb.sheets[0], r, 1, prod);
        set_num(&mut wb.sheets[0], r, 2, amt);
    }
    wb.sheets.push(Sheet::new("Report"));
    let p = build_pivot_model(
        &wb,
        "Sales2x2",
        (0, 0, 4, 2),
        vec![AxisField::plain(0)],
        vec![AxisField::plain(1)],
        vec![ValueField {
            col: 2,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Index,
            base: None,
        }],
        (0, 0),
    );
    let cp = compute_pivot(&wb, &p);
    // Columns sorted ascending: col 1 = Book, col 2 = Pen, col 3 = 总计; row 0 = East.
    match cp.grid.rows[0][2] {
        Value::Number(v) => assert!(
            (v - (10.0 / 12.0)).abs() < 1e-12,
            "2x2 tiny Index(East, Pen) expected {}, got {v}",
            10.0 / 12.0
        ),
        ref other => panic!("2x2 tiny Index(East, Pen) expected Number, got {other:?}"),
    }
}

// =========================================================================
// #1244: add_calculated_item must resolve per-cache field & item indices
// =========================================================================

#[test]
fn m5p3a_1244_add_calculated_item_resolves_per_cache_field_and_item_indices() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two_caches_calc_item.xlsx");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Data".into();
    // Source 1 (A1:B3): Region (col 0, 2 items), Sales (col 1)
    set_text(&mut wb.sheets[0], 0, 0, "Region");
    set_text(&mut wb.sheets[0], 0, 1, "Sales");
    set_text(&mut wb.sheets[0], 1, 0, "East");
    set_num(&mut wb.sheets[0], 1, 1, 10.0);
    set_text(&mut wb.sheets[0], 2, 0, "West");
    set_num(&mut wb.sheets[0], 2, 1, 100.0);

    // Source 2 (D1:F4): Product (col 3, 3 items), Region (col 4, 3 items), Sales (col 5)
    set_text(&mut wb.sheets[0], 0, 3, "Product");
    set_text(&mut wb.sheets[0], 0, 4, "Region");
    set_text(&mut wb.sheets[0], 0, 5, "Sales");
    set_text(&mut wb.sheets[0], 1, 3, "A");
    set_text(&mut wb.sheets[0], 1, 4, "East");
    set_num(&mut wb.sheets[0], 1, 5, 10.0);
    set_text(&mut wb.sheets[0], 2, 3, "B");
    set_text(&mut wb.sheets[0], 2, 4, "West");
    set_num(&mut wb.sheets[0], 2, 5, 100.0);
    set_text(&mut wb.sheets[0], 3, 3, "C");
    set_text(&mut wb.sheets[0], 3, 4, "South");
    set_num(&mut wb.sheets[0], 3, 5, 300.0);

    // Source 3 (H1:I3): Dept (col 7), Cost (col 8) — has NO Region field
    set_text(&mut wb.sheets[0], 0, 7, "Dept");
    set_text(&mut wb.sheets[0], 0, 8, "Cost");
    set_text(&mut wb.sheets[0], 1, 7, "HR");
    set_num(&mut wb.sheets[0], 1, 8, 5.0);
    set_text(&mut wb.sheets[0], 2, 7, "IT");
    set_num(&mut wb.sheets[0], 2, 8, 6.0);

    wb.sheets.push(Sheet::new("Report"));

    let p1 = build_pivot_model(
        &wb,
        "First",
        (0, 0, 2, 1),
        vec![AxisField::plain(0)],
        Vec::new(),
        vec![ValueField {
            col: 1,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        (0, 0),
    );
    attach_pivot(&mut wb, p1);

    let p2 = build_pivot_model(
        &wb,
        "Second",
        (0, 3, 3, 5),
        vec![AxisField::plain(4)],
        Vec::new(),
        vec![ValueField {
            col: 5,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        (0, 5),
    );
    attach_pivot(&mut wb, p2);

    let p3 = build_pivot_model(
        &wb,
        "Third",
        (0, 7, 2, 8),
        vec![AxisField::plain(7)],
        Vec::new(),
        vec![ValueField {
            col: 8,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        (0, 10),
    );
    attach_pivot(&mut wb, p3);

    crate::xlsx::save_atomic(&path, &wb).unwrap();

    // Call with cache-1's indices (field_idx=0, item_idx=2, pivot_field_idx=0).
    let modified =
        crate::pivot_xml::add_calculated_item(&path, "Region", "Combo", "East+West", 0, 2, 0)
            .unwrap();
    assert_eq!(modified, 4, "must modify only the 2 Region caches and their 2 pivot tables");

    let resolve_table_cache = |table_part: &str| -> String {
        let rels_part = table_part.replace("xl/pivotTables/", "xl/pivotTables/_rels/") + ".rels";
        let rels_xml = zip_read_string(&path, &rels_part);
        let rdoc = roxmltree::Document::parse(&rels_xml).unwrap();
        let target = rdoc
            .descendants()
            .find(|n| {
                n.has_tag_name("Relationship")
                    && n.attribute("Type")
                        .is_some_and(|t| t.ends_with("/pivotCacheDefinition"))
            })
            .unwrap()
            .attribute("Target")
            .unwrap();
        if let Some(stripped) = target.strip_prefix('/') {
            stripped.to_owned()
        } else {
            format!("xl/{}", target.trim_start_matches("../"))
        }
    };

    let cache_parts = zip_part_names_with_prefix(&path, "xl/pivotCache/pivotCacheDefinition");
    let table_parts = zip_part_names_with_prefix(&path, "xl/pivotTables/pivotTable");
    assert_eq!(cache_parts.len(), 3);
    assert_eq!(table_parts.len(), 3);

    let mut cache_by_ref: HashMap<String, String> = HashMap::new();
    for cp in &cache_parts {
        let xml = zip_read_string(&path, cp);
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let src_ref = doc
            .descendants()
            .find(|n| n.has_tag_name("worksheetSource"))
            .unwrap()
            .attribute("ref")
            .unwrap()
            .to_owned();
        cache_by_ref.insert(src_ref, cp.clone());
    }
    let mut table_by_cache: HashMap<String, String> = HashMap::new();
    for tp in &table_parts {
        table_by_cache.insert(resolve_table_cache(tp), tp.clone());
    }

    let assert_cache_and_table = |src_ref: &str,
                                  expected_field: Option<usize>,
                                  expected_items: &[usize],
                                  expected_shared_len: usize| {
        let cpart = &cache_by_ref[src_ref];
        let tpart = &table_by_cache[cpart];
        let cxml = zip_read_string(&path, cpart);
        let cdoc = roxmltree::Document::parse(&cxml).unwrap();
        let txml = zip_read_string(&path, tpart);
        let tdoc = roxmltree::Document::parse(&txml).unwrap();

        let refs: Vec<(String, String)> = cdoc
            .descendants()
            .filter(|n| n.has_tag_name("calculatedItem"))
            .map(|ci| {
                let rf = ci.descendants().find(|n| n.has_tag_name("reference")).unwrap();
                let x = rf.descendants().find(|n| n.has_tag_name("x")).unwrap();
                (
                    rf.attribute("field").unwrap().to_owned(),
                    x.attribute("v").unwrap().to_owned(),
                )
            })
            .collect();

        let pfs: Vec<_> = tdoc
            .descendants()
            .find(|n| n.has_tag_name("pivotFields"))
            .unwrap()
            .children()
            .filter(|n| n.has_tag_name("pivotField"))
            .collect();
        let pf_calc_map: Vec<(usize, Vec<String>)> = pfs
            .iter()
            .enumerate()
            .filter_map(|(i, pf)| {
                let xs: Vec<String> = pf
                    .descendants()
                    .filter(|n| n.has_tag_name("item") && n.attribute("f") == Some("1"))
                    .filter_map(|n| n.attribute("x").map(str::to_owned))
                    .collect();
                (!xs.is_empty()).then_some((i, xs))
            })
            .collect();

        match expected_field {
            Some(fld) => {
                let expected_refs: Vec<(String, String)> = expected_items
                    .iter()
                    .map(|ix| (fld.to_string(), ix.to_string()))
                    .collect();
                assert_eq!(refs, expected_refs, "{src_ref}: cache <reference>/<x> mismatch");

                let cfields: Vec<_> = cdoc
                    .descendants()
                    .find(|n| n.has_tag_name("cacheFields"))
                    .unwrap()
                    .children()
                    .filter(|n| n.has_tag_name("cacheField"))
                    .collect();
                let si = cfields[fld]
                    .children()
                    .find(|n| n.has_tag_name("sharedItems"))
                    .unwrap();
                assert_eq!(
                    si.children().filter(|n| n.is_element()).count(),
                    expected_shared_len,
                    "{src_ref}: Region sharedItems count mismatch"
                );
                let expected_xs: Vec<String> =
                    expected_items.iter().map(usize::to_string).collect();
                assert_eq!(
                    pf_calc_map,
                    vec![(fld, expected_xs)],
                    "{src_ref}: pivotTable calculated item must land on pivotField[{fld}] with per-cache x indices"
                );
            }
            None => {
                assert!(refs.is_empty(), "{src_ref}: unrelated cache must not gain calculatedItem");
                assert!(
                    pf_calc_map.is_empty(),
                    "{src_ref}: unrelated pivotTable must not gain calculated item"
                );
            }
        }
    };

    assert_cache_and_table("A1:B3", Some(0), &[2], 3);
    assert_cache_and_table("D1:F4", Some(1), &[3], 4);
    assert_cache_and_table("H1:I3", None, &[], 2);

    // Second calculated item call must also advance each cache's own item index independently.
    let modified2 =
        crate::pivot_xml::add_calculated_item(&path, "Region", "Combo2", "East*2", 0, 3, 0)
            .unwrap();
    assert_eq!(modified2, 4);
    assert_cache_and_table("A1:B3", Some(0), &[2, 3], 4);
    assert_cache_and_table("D1:F4", Some(1), &[3, 4], 5);
    assert_cache_and_table("H1:I3", None, &[], 2);
}

// =========================================================================
// #1403: Numeric grouped bucket checklist order must match pivot axis order
// =========================================================================

#[test]
fn m5p3a_1403_numeric_bucket_distinct_items_match_pivot_axis_order() {
    let make_wb = |vals: &[f64]| -> Workbook {
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Data".into();
        set_text(&mut wb.sheets[0], 0, 0, "Score");
        set_text(&mut wb.sheets[0], 0, 1, "Amount");
        for (i, &v) in vals.iter().enumerate() {
            let r = i as u32 + 1;
            set_num(&mut wb.sheets[0], r, 0, v);
            set_num(&mut wb.sheets[0], r, 1, (i as f64 + 1.0) * 100.0);
        }
        wb.sheets.push(Sheet::new("Report"));
        wb
    };

    let check_case = |label: &str, vals: &[f64], group: GroupBy, expected: &[&str]| {
        let wb = make_wb(vals);
        let source = (0, 0, vals.len() as u32, 1);

        let distinct_vals = distinct_field_values(wb.sheet(0), source, 0, &group);
        let distinct_styled: Vec<String> =
            distinct_field_items_with_styles(wb.sheet(0), Some(&wb.styles), source, 0, &group)
                .into_iter()
                .map(|it| it.label)
                .collect();
        let distinct_summary: Vec<String> = distinct_field_items_with_counts_and_date(
            wb.sheet(0),
            Some(&wb.styles),
            source,
            0,
            &group,
            10_000,
        )
        .items
        .iter()
        .map(|it| it.label.clone())
        .collect();

        let p = build_pivot_model(
            &wb,
            "BucketOrder",
            source,
            vec![AxisField {
                col: 0,
                group: group.clone(),
            }],
            Vec::new(),
            vec![ValueField {
                col: 1,
                agg: Agg::Sum,
                label: None,
                show_as: ShowAs::Normal,
                base: None,
            }],
            (0, 0),
        );
        let cp = compute_pivot(&wb, &p);
        let axis_labels: Vec<String> = cp
            .grid
            .rows
            .iter()
            .filter_map(|row| {
                let s = row[0].display();
                (s != "总计").then_some(s)
            })
            .collect();

        let want: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(axis_labels, want, "{label}: pivot axis order mismatch");
        assert_eq!(
            distinct_vals, want,
            "{label}: distinct_field_values must match numeric bucket order"
        );
        assert_eq!(
            distinct_styled, want,
            "{label}: distinct_field_items_with_styles must match numeric bucket order"
        );
        assert_eq!(
            distinct_summary, want,
            "{label}: distinct_field_items_with_counts_and_date must match numeric bucket order"
        );
    };

    // 1) Cross digit widths + negative numbers with unbounded Bucket(1.0).
    check_case(
        "unbounded-step1",
        &[10.0, 2.0, -2.0, -10.0, 100.0, 0.5],
        GroupBy::Bucket(1.0),
        &["-10~-9", "-2~-1", "0~1", "2~3", "10~11", "100~101"],
    );

    // 2) BoundedBucket 0..12 with under-bound, single-digit, double-digit, over-bound.
    check_case(
        "bounded-0-12",
        &[15.0, 10.0, 2.0, -5.0],
        GroupBy::BoundedBucket {
            start: 0.0,
            end: 12.0,
            step: 1.0,
            auto_start: false,
            auto_end: false,
        },
        &["<0", "2~3", "10~11", ">12"],
    );

    // 3) BoundedBucket -12..12 step 2 with negative under/in-range and positive in/over-range.
    check_case(
        "bounded-neg12-12",
        &[20.0, 10.0, 2.0, -2.0, -10.0, -20.0],
        GroupBy::BoundedBucket {
            start: -12.0,
            end: 12.0,
            step: 2.0,
            auto_start: false,
            auto_end: false,
        },
        &["<-12", "-10~-8", "-2~0", "2~4", "10~12", ">12"],
    );

    // 4) Fractional step 0.01 crossing integer vs decimal label lengths (qhpivotstyles.log:5).
    check_case(
        "decimal-step001",
        &[10_000_000.015, 10_000_000.002],
        GroupBy::Bucket(0.01),
        &["10000000~10000000.01", "10000000.01~10000000.02"],
    );
}
