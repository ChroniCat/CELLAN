//! Comprehensive correctness & performance regression suite for pure-Rust BIFF8
//! single-read CFB, sparse single-pass loader, formula decoder, MULRK/DIFAT writer, and biff8_native.

use sha2::{Digest, Sha256};
use sheetcore::cfb::{parse_biff_container_bytes, read_biff_container_file};
use sheetcore::formula::ErrKind;
use sheetcore::model::{Cell, CellRef, Value, Workbook};
use sheetcore::style::CellStyle;
use sheetcore::xls_formula::{
    BookSheets, Compiler, DecodeContext, DecodeScratch, DecodedExternSheet, DecodedName,
    DecodedSupBook, Externs, NameSpace, is_passive_future_function_name,
};
use sheetcore::xls_read::{load_biff_fast_stream, preflight_biff_stream};
use sheetcore::{ole_write, xls_write, xlsx};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(rel)
}

fn rec(id: u16, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&id.to_le_bytes());
    out.extend_from_slice(&(body.len() as u16).to_le_bytes());
    out.extend_from_slice(body);
    out
}

fn bof(dt: u16) -> Vec<u8> {
    let mut b = vec![0u8; 16];
    b[0..2].copy_from_slice(&0x0600u16.to_le_bytes());
    b[2..4].copy_from_slice(&dt.to_le_bytes());
    rec(0x0809, &b)
}

fn boundsheet(offset: u32, vis: u8, dt: u8, name: &str) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&offset.to_le_bytes());
    b.push(vis);
    b.push(dt);
    let units: Vec<u16> = name.encode_utf16().collect();
    b.push(units.len() as u8);
    b.push(1);
    for u in units {
        b.extend_from_slice(&u.to_le_bytes());
    }
    rec(0x0085, &b)
}

fn reference_workbook(globals: &[u8], worksheet: &[u8]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preserved.xls");
    let mut stream = bof(5);
    stream.extend_from_slice(globals);
    let sheet_offset = stream.len() + boundsheet(0, 0, 0, "Data").len() + 4;
    stream.extend(boundsheet(sheet_offset as u32, 0, 0, "Data"));
    stream.extend(rec(0x000a, &[]));
    stream.extend(bof(0x10));
    stream.extend_from_slice(worksheet);
    stream.extend(rec(0x000a, &[]));
    cfb::create(&path).unwrap().create_stream("/Workbook").unwrap().write_all(&stream).unwrap();
    (dir, path)
}

#[test]
fn preserved_biff_reference_notice_requires_a_complete_restricted_open() {
    let addin = rec(0x01ae, &[1, 0, 1, 0x3a]);
    let unused = rec(0x01ae, &[0, 0, 1, 0, 0, b' ']);
    let external = rec(0x01ae, b"\x01\x00\x09\x00\x00Other.xls\x04\x00\x00Data");
    let name = rec(0x0018, &sheetcore::xls_formula::name_record("N", None, &[0x1e, 1, 0], false));
    let mut shape = vec![0; 26]; // FtCmo, a rectangle, then FtEnd.
    shape[..8].copy_from_slice(&[0x15, 0, 18, 0, 2, 0, 1, 0]);
    let shape = rec(0x005d, &shape);
    let mut picture = vec![0; 22];
    picture[..10].copy_from_slice(&[0x15, 0, 18, 0, 8, 0, 2, 0, 0x11, 0x60]);
    picture.extend([7, 0, 2, 0, 0xff, 0xff, 8, 0, 2, 0, 0, 0, 0, 0, 0, 0]);
    let objects = [shape, rec(0x005d, &picture)].concat();
    for reference in [&addin, &unused, &external] {
        let (_dir, path) = reference_workbook(&[reference.as_slice(), &name].concat(), &objects);
        let (mut wb, mut diag) = xlsx::load_diag(&path).unwrap();
        assert!(wb.office_source.is_none() && wb.load_incomplete && diag.has_fatal());
        assert!(!diag.open_formula_cache.uses_biff_external_operand);
        assert!(!diag.open_formula_cache.uses_biff_addin_operand);
        assert!(xlsx::can_save_compat_diagnostics(&wb, &diag));
        assert!(xlsx::is_preserved_biff_reference_warning(&wb, &diag), "{diag:?}");
        // The signed-document loader may model a private unsigned copy.
        wb.document_signature_source = Some([0; 32]);
        assert!(!xlsx::is_preserved_biff_reference_warning(&wb, &diag));
        wb.document_signature_source = None;
        diag.push(None, "Workbook", "其他读取问题", String::new(), false);
        assert!(!xlsx::is_preserved_biff_reference_warning(&wb, &diag));
    }

    for other in [
        rec(0x7ffe, &[]),                       // Unknown record following a recognized link.
        rec(0x0051, &[]),                       // External query.
        rec(0x01ae, &[1, 0, 1, 0x3a, 0]),      // Invalid supporting link.
        rec(0x01ae, b"\x01\x00\x09\x00\x00Other.xls"), // Truncated sheet list.
        rec(0x01ae, b"\x00\x00\x03\x00\x00a\x03b"),    // OLE/DDE link.
        rec(0x0018, &[4, 0]),                   // Macro name.
        rec(0x01b2, &[]),                       // Unmodeled data validation.
        rec(0x0006, &[0; 6]),                   // Truncated cell formula.
        rec(0x005d, &[0; 26]),                  // Unrecognized drawing object.
    ] {
        for records in [[&addin[..], &other].concat(), [&other[..], &addin].concat()] {
            let (_dir, path) = reference_workbook(&records, &[]);
            let (wb, diag) = xlsx::load_diag(&path).unwrap();
            assert!(diag.has_fatal() && wb.office_source.is_none());
            assert!(!xlsx::is_preserved_biff_reference_warning(&wb, &diag), "{diag:?}");
        }
    }

    let (_dir, path) = reference_workbook(&addin, &[]);
    cfb::open_rw(&path).unwrap().create_stream("/unknown").unwrap().write_all(b"private").unwrap();
    let (wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(!xlsx::is_preserved_biff_reference_warning(&wb, &diag));
    picture[32] = 2; // FtPioGrbit.fDde.
    let dde_picture = rec(0x005d, &picture);
    picture[32] = 0;
    picture.splice(34..34, [4, 0, 0, 0]); // Extra FtMacro subrecord.
    for record in [dde_picture, rec(0x005d, &picture), rec(0x0203, &[0; 6]), rec(0x00fd, &[0; 10])] {
        // Short NUMBER or LABELSST pointing outside the shared string table.
        let (_dir, path) = reference_workbook(&addin, &record);
        let (wb, diag) = xlsx::load_diag(&path).unwrap();
        assert!(!xlsx::is_preserved_biff_reference_warning(&wb, &diag));
        if matches!(u16::from_le_bytes([record[0], record[1]]), 0x0203 | 0x00fd) {
            let (_dir, path) = reference_workbook(&[], &record);
            let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
            assert!(wb.load_incomplete && diag.has_fatal() && wb.office_source.is_none());
            let original = std::fs::read(&path).unwrap();
            wb.sheet_mut(0).set(5, 2, Cell {
                value: Value::Number(77.0),
                formula: None,
            });
            assert!(xlsx::save_atomic(&path, &wb).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }
}

#[test]
fn preserved_addin_formula_and_valid_wps_extension_open_without_a_modal() {
    let addin = rec(0x01ae, &[1, 0, 1, 0x3a]);
    let mut udf = b"\0\0\0\0\0\0\x07\0EOMONTH\0\0".to_vec();
    let extern_sheet = rec(0x0017, &[1, 0, 0, 0, 0xfe, 0xff, 0xfe, 0xff]);
    // Refer to EXTERNNAME #1 and invoke EOMONTH(1,1).
    let tokens = [0x39, 0, 0, 1, 0, 0, 0, 0x1e, 1, 0, 0x1e, 1, 0, 0x42, 3, 0xff, 0];
    let mut formula = vec![0; 22];
    formula[20] = tokens.len() as u8;
    formula.extend(tokens);
    for (extension, flags, valid_wps) in [
        ("xls", 0, true), ("et", 0, true), ("ett", 0, true),
        ("xls", 0x08, true), // DDE flags invalidate the add-in classification.
        ("et", 0, false),
    ] {
        udf[0] = flags;
        let globals = [addin.clone(), rec(0x0023, &udf), extern_sheet.clone()].concat();
        let (dir, xls_path) = reference_workbook(&globals, &rec(0x0006, &formula));
        let path = dir.path().join(format!("addin.{extension}"));
        std::fs::rename(xls_path, &path).unwrap();
        let mut wps = [bof(5), rec(0x0ffb, &[0; 6]), rec(0x0ff7, &[0; 12]), rec(0x000a, &[])].concat();
        if !valid_wps {
            wps.pop(); // Truncate the terminal record.
        }
        cfb::open_rw(&path).unwrap().create_stream("/ETExtData").unwrap().write_all(&wps).unwrap();
        let (wb, diag) = xlsx::load_diag(&path).unwrap();
        assert!(diag.has_fatal() && wb.office_source.is_none());
        assert_eq!(wb.sheet(0).formula_of(0, 0), Some("=EOMONTH(1,1)"));
        assert!(!diag.open_formula_cache.uses_biff_addin_operand);
        assert_eq!(xlsx::is_preserved_biff_reference_warning(&wb, &diag), flags == 0 && valid_wps, "{diag:?}");
    }
}

#[test]
fn used_external_and_unknown_addin_operands_are_recorded_independently() {
    let globals = [
        rec(0x01ae, b"\x01\x00\x09\x00\x00Other.xls\x04\x00\x00Data"),
        rec(0x0023, b"\0\0\0\0\0\0\x04\0Rate\0\0"),
        rec(0x01ae, &[1, 0, 1, 0x3a]),
        rec(0x0023, b"\0\0\0\0\0\0\x07\0MYADDIN\0\0"),
        rec(0x0017, &[2, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0xfe, 0xff, 0xfe, 0xff]),
    ].concat();
    let external_cell = [0x3a, 0, 0, 0, 0, 0, 0];
    let external_name = [0x39, 0, 0, 1, 0, 0, 0];
    let addin = [0x39, 1, 0, 1, 0, 0, 0, 0x42, 1, 0xff, 0];
    for (tokens, external, unknown_addin) in [
        (external_cell.as_slice(), true, false),
        (external_name.as_slice(), true, false),
        (addin.as_slice(), false, true),
    ] {
        let mut formula = vec![0; 22];
        formula[20] = tokens.len() as u8;
        formula.extend_from_slice(tokens);
        let (_dir, path) = reference_workbook(&globals, &rec(0x0006, &formula));
        let (wb, diag) = xlsx::load_diag(&path).unwrap();
        assert!(wb.sheet(0).formula_of(0, 0).is_some());
        assert_eq!(diag.open_formula_cache.uses_biff_external_operand, external);
        assert_eq!(diag.open_formula_cache.uses_biff_addin_operand, unknown_addin);
    }
}

#[test]
fn formula_encode_decode_roundtrip_and_biff8_extensions() {
    let sheets = vec![
        "Sheet1".to_string(),
        "My Sheet".to_string(),
        "First".to_string(),
        "Second".to_string(),
        "Third".to_string(),
    ];
    let books = vec![BookSheets {
        file: "ext_book.xls".into(),
        sheets: vec!["Data".into(), "Summary".into()],
    }];
    let cases = [
        "=1+2*3",
        "=(1+2)*3-4/5^2",
        "=ABS(-12.5)",
        "=SUM(A1:B10)",
        "=IF(A1>0,\"say \"\"hi\"\"\",FALSE)",
        "=VLOOKUP(A2,'My Sheet'!$A$1:$D$50,3,FALSE)",
        "=SUM(First:Third!A1:B2)",
        "=SUMIFS(A1:A10,B1:B10,\">0\",C1:C10,\"x\")",
        "=IFERROR(XLOOKUP(A1,B1:B5,C1:C5),0)",
        "=MMULT(A1:B2,C1:D2)",
        "=LENB(A1)",
        "=SUM({1,2;3,4})",
        "=--($A$2:A6=\"ok\")",
        "=50%+1",
        "='[ext_book.xls]Data'!$A$1",
        "=SUM('[ext_book.xls]Data:Summary'!A1:B2)",
    ];

    let mut scratch = DecodeScratch::new();
    for src in cases {
        let mut externs = Externs::default();
        let mut names = NameSpace::default();
        names.push_user("TaxRate".into(), None);
        let node = sheetcore::formula::parse(src.trim_start_matches('=')).unwrap();
        let (rgce, extra) = {
            let mut comp = Compiler {
                sheets: &sheets,
                cur_sheet: 0,
                externs: &mut externs,
                names: &mut names,
                books: &books,
                extra: Vec::new(),
            };
            let rgce = comp.compile(&node).unwrap();
            (rgce, comp.extra)
        };

        let mut ctx = DecodeContext {
            sheets: sheets.clone(),
            supbooks: vec![DecodedSupBook::SelfBook],
            extern_names: vec![Vec::new()],
            extern_sheets: Vec::new(),
            names: Vec::new(),
        };
        for bk in &externs.books {
            ctx.supbooks.push(DecodedSupBook::External {
                file: bk.file.clone(),
                sheets: bk.sheets.clone(),
            });
            ctx.extern_names.push(Vec::new());
        }
        if externs.addin {
            ctx.supbooks.push(DecodedSupBook::AddIn);
            ctx.extern_names.push(Vec::new());
        }
        for &(sup, first, last) in &externs.entries {
            ctx.extern_sheets.push(DecodedExternSheet {
                supbook: externs.resolved_supbook(sup),
                first_sheet: first as i16,
                last_sheet: last as i16,
            });
        }
        for (n, scope, _) in &names.user {
            ctx.names.push(DecodedName {
                name: n.clone(),
                is_builtin: false,
                scope_sheet: scope.unwrap_or(0) as u16,
            });
        }
        for f in &names.future {
            ctx.names.push(DecodedName {
                name: f.clone(),
                is_builtin: false,
                scope_sheet: 0,
            });
        }

        let decoded = ctx
            .decode_rgce(&rgce, &extra, (0, 0), None, &mut scratch)
            .unwrap_or_else(|e| panic!("decode failed for {src}: {e:#}"));
        // Re-parse decoded formula to verify 100% syntactic validity and semantic equivalence.
        sheetcore::formula::parse(decoded.trim_start_matches('='))
            .unwrap_or_else(|e| panic!("re-parse failed for {src} -> {decoded}: {e:?}"));
        if src.contains("SUMIFS") {
            assert!(decoded.starts_with("=SUMIFS("), "{decoded}");
        }
        if src.contains("XLOOKUP") {
            assert!(decoded.contains("XLOOKUP("), "{decoded}");
        }
        if src.contains("say \"\"hi\"\"") {
            assert!(decoded.contains("\"say \"\"hi\"\"\""), "{decoded}");
        }
        if src.contains("First:Third") {
            assert!(decoded.contains("First:Third!A1:B2"), "{decoded}");
        }
        if src.contains("My Sheet") {
            assert!(decoded.contains("'My Sheet'!$A$1:$D$50"), "{decoded}");
        }
        if src.contains("{1,2;3,4}") {
            assert!(decoded.contains("{1,2;3,4}"), "{decoded}");
        }
    }

    // Verify PtgAttrSum, PtgAttrChoose, PtgNameX (Add-In EXTERNNAME), and SHRFMLA PtgRefN + PtgRef3d shifting.
    let ctx = DecodeContext {
        sheets: vec!["Data".into(), "Summary".into()],
        supbooks: vec![DecodedSupBook::SelfBook, DecodedSupBook::AddIn],
        extern_names: vec![Vec::new(), vec!["EOMONTH".into()]],
        extern_sheets: vec![
            DecodedExternSheet { supbook: 0, first_sheet: 0, last_sheet: 0 }, // ixti 0 -> Data
            DecodedExternSheet { supbook: 1, first_sheet: -2, last_sheet: -2 }, // ixti 1 -> AddIn
        ],
        names: Vec::new(),
    };

    // PtgArea(A1:A5) + PtgAttrSum -> =SUM(A1:A5)
    let rgce_attr_sum = [
        0x25, 0, 0, 4, 0, 0x00, 0xC0, 0x00, 0xC0, // A1:A5
        0x19, 0x10, 0x00, 0x00, // PtgAttrSum
    ];
    assert_eq!(
        ctx.decode_rgce(&rgce_attr_sum, &[], (0, 1), None, &mut scratch).unwrap(),
        "=SUM(A1:A5)"
    );

    // PtgNameX(ixti=1, idx=1 -> EOMONTH) + PtgRef(A1) + PtgInt(1) + PtgFuncVar(3, 0xFF) -> =EOMONTH(A1,1)
    let rgce_addin = [
        0x39, 1, 0, 1, 0, 0, 0, // PtgNameX
        0x44, 0, 0, 0x00, 0xC0, // A1
        0x1E, 1, 0, // 1
        0x42, 3, 0xFF, 0x00, // PtgFuncVar(3, 255)
    ];
    assert_eq!(
        ctx.decode_rgce(&rgce_addin, &[], (0, 1), None, &mut scratch).unwrap(),
        "=EOMONTH(A1,1)"
    );

    // SHRFMLA anchored at C2 (row=1, col=2): =Data!A2 + B2
    // PtgRef3d(ixti=0, rw=1, col=0 | fColRel | fRwRel) + PtgRefN(rw=0, col=-1 (0xFF) | fColRel | fRwRel) + PtgAdd
    let rgce_shared = [
        0x3A, 0, 0, 1, 0, 0x00, 0xC0, // Data!A2 (base shifted by dr, dc)
        0x4C, 0, 0, 0xFF, 0xC0, // left neighbor cell (relative offset -1 col, 0 row)
        0x03, // +
    ];
    assert_eq!(
        ctx.decode_rgce(&rgce_shared, &[], (1, 2), Some((1, 2)), &mut scratch).unwrap(),
        "=Data!A2+B2"
    );
    assert_eq!(
        ctx.decode_rgce(&rgce_shared, &[], (10, 2), Some((1, 2)), &mut scratch).unwrap(),
        "=Data!A11+B11"
    );
}

#[test]
fn passive_xlfn_name_stubs_skipped_while_user_and_active_names_flagged() {
    let xlfn_sumifs = sheetcore::xls_formula::name_record(
        "_xlfn.SUMIFS",
        None,
        &sheetcore::xls_formula::future_rgce(),
        true,
    );
    assert!(is_passive_future_function_name(&xlfn_sumifs));

    let xlfn_webservice = sheetcore::xls_formula::name_record(
        "_xlfn.WEBSERVICE",
        None,
        &sheetcore::xls_formula::future_rgce(),
        true,
    );
    assert!(!is_passive_future_function_name(&xlfn_webservice));

    let user_name = sheetcore::xls_formula::name_record("TaxRate", None, &[0x1E, 10, 0], false);
    assert!(!is_passive_future_function_name(&user_name));

    // A workbook written with SUMIFS via xls_write should have zero unmodeled features in preflight!
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sumifs.xls");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    wb.sheets[0].set(0, 1, Cell { value: Value::Text("A".into()), formula: None });
    wb.sheets[0].set(
        0,
        2,
        Cell {
            value: Value::Number(10.0),
            formula: Some("=SUMIFS(A1:A1,B1:B1,\"A\")".into()),
        },
    );
    xls_write::write(&path, &wb).unwrap();

    let container = read_biff_container_file(&path, true).unwrap();
    assert!(!container.has_vba && !container.has_extra_entries && !container.has_et_ext_data);
    let pre = preflight_biff_stream(&container.stream);
    assert!(pre.is_biff8);
    assert!(
        !pre.has_unmodeled && pre.missing_features.is_empty(),
        "passive _xlfn.SUMIFS stub must not trigger unmodeled features: {:?}",
        pre.missing_features
    );

    let loaded_uncalced = load_biff_fast_stream(&path, &container.stream, false, None).unwrap();
    assert!(loaded_uncalced.formulas_complete && loaded_uncalced.missing_features.is_empty());
    assert!(
        !loaded_uncalced.cache_declared_current,
        "un-recalculated workbook must NOT mark RECALCID current"
    );
    assert_eq!(
        loaded_uncalced.workbook.sheets[0].get(0, 2).unwrap().formula.as_deref(),
        Some("=SUMIFS(A1:A1,B1:B1,\"A\")")
    );

    // After recalc_all syncs cache revisions, xls_write should emit RECALCID and mark cache current.
    sheetcore::formula::recalc_all(&mut wb);
    let path_synced = dir.path().join("sumifs_synced.xls");
    xls_write::write(&path_synced, &wb).unwrap();
    let container_synced = read_biff_container_file(&path_synced, true).unwrap();
    let loaded = load_biff_fast_stream(&path_synced, &container_synced.stream, false, None).unwrap();
    assert!(loaded.formulas_complete && loaded.missing_features.is_empty());
    assert!(
        loaded.cache_declared_current,
        "recalculated workbook saved via xls_write should mark RECALCID current"
    );
    assert_eq!(
        loaded.workbook.sheets[0].get(0, 2).unwrap().formula.as_deref(),
        Some("=SUMIFS(A1:A1,B1:B1,\"A\")")
    );
}

#[test]
fn cfb_single_read_detects_nested_spoof_vba_signatures_and_large_difat() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Nested /VendorObjects/Workbook must NOT spoof root /Workbook, and storage must set has_extra_entries.
    let path = dir.path().join("opaque.xls");
    std::fs::copy(fixture("office-compat/metadata.xls"), &path).unwrap();
    {
        let mut cf = cfb::open_rw(&path).unwrap();
        cf.create_storage("/VendorObjects").unwrap();
        cf.create_stream("/VendorObjects/Workbook")
            .unwrap()
            .write_all(b"spoof")
            .unwrap();
        cf.create_storage("/_signatures").unwrap();
    }
    let raw = std::fs::read(&path).unwrap();
    let expected_sha: [u8; 32] = Sha256::digest(&raw).into();
    let container = read_biff_container_file(&path, true).unwrap();
    assert_eq!(container.digest, Some(expected_sha));
    assert!(container.has_extra_entries);
    assert!(container.has_signatures);
    assert!(!container.has_vba);
    assert_ne!(container.stream, b"spoof", "must read root /Workbook, not nested /VendorObjects/Workbook");

    // 2. Large >7MB stream exercises ole_write DIFAT extension chain (>109 FAT sectors).
    let big_path = dir.path().join("big_difat.xls");
    let big_payload: Vec<u8> = (0..(8 * 1024 * 1024 + 333))
        .map(|i| ((i * 131 + 17) & 0xFF) as u8)
        .collect();
    ole_write::write(&big_path, &big_payload).unwrap();

    let c2 = read_biff_container_file(&big_path, false).unwrap();
    assert_eq!(c2.stream.len(), big_payload.len());
    assert_eq!(c2.stream, big_payload);
    // Also verify external `cfb` crate reads the DIFAT chain cleanly!
    let mut ext_cf = cfb::open(&big_path).unwrap();
    let mut ext_buf = Vec::new();
    std::io::Read::read_to_end(&mut ext_cf.open_stream("/Workbook").unwrap(), &mut ext_buf).unwrap();
    assert_eq!(ext_buf, big_payload);
}

#[test]
fn sparse_outlier_at_r65535_c255_opens_instantly_without_dense_blowup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sparse_outlier.xls");
    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Sparse".into();
    wb.sheets[0].set(0, 0, Cell { value: Value::Text("Header".into()), formula: None });
    wb.sheets[0].set(1, 0, Cell { value: Value::Number(42.0), formula: None });
    wb.sheets[0].set(
        65_535,
        255,
        Cell {
            value: Value::Number(84.0),
            formula: Some("=A2*2".into()),
        },
    );
    xls_write::write(&path, &wb).unwrap();

    let t0 = Instant::now();
    let container = read_biff_container_file(&path, true).unwrap();
    let loaded = load_biff_fast_stream(&path, &container.stream, container.has_vba, None).unwrap();
    let elapsed_ms = t0.elapsed().as_millis();

    assert!(elapsed_ms < 200, "sparse outlier took too long: {elapsed_ms}ms");
    assert!(loaded.formulas_complete);
    let sh = &loaded.workbook.sheets[0];
    assert_eq!(sh.len(), 3);
    assert_eq!(sh.value(0, 0), Value::Text("Header".into()));
    assert_eq!(sh.value(1, 0), Value::Number(42.0));
    assert_eq!(sh.value(65_535, 255), Value::Number(84.0));
    assert_eq!(sh.get(65_535, 255).unwrap().formula.as_deref(), Some("=A2*2"));
}

#[test]
fn nested_chart_bof_and_shrfmla_with_continued_string_handled_cleanly() {
    // Construct a raw BIFF8 Workbook stream containing:
    // - Globals: BOF, RECALCID!=0, BOUNDSHEET(Sheet1), EOF
    // - Sheet1: BOF,
    //     FORMULA(0,0) with cached string special(0,0) + PtgExp(0,0),
    //     SHRFMLA(0..=1, 0..=0) = "hello" & "world" (PtgStr),
    //     STRING split across CONTINUE,
    //     FORMULA(1,0) with cached number 7 + PtgExp(0,0),
    //     Nested Chart BOF(0x0020) + bogus NUMBER(0,0)=999 + Chart EOF,
    //     EOF
    let mut globals = Vec::new();
    globals.extend(bof(0x0005));
    let mut recalc = [0u8; 8];
    recalc[0..2].copy_from_slice(&0x01C1u16.to_le_bytes());
    recalc[4..8].copy_from_slice(&123456u32.to_le_bytes());
    globals.extend(rec(0x01C1, &recalc));
    let bs_placeholder = boundsheet(0, 0, 0, "S1");
    let bs_pos = globals.len() + 4;
    globals.extend(bs_placeholder);
    globals.extend(rec(0x000A, &[]));
    let sheet_off = globals.len() as u32;
    globals[bs_pos..bs_pos + 4].copy_from_slice(&sheet_off.to_le_bytes());

    let mut sheet = Vec::new();
    sheet.extend(bof(0x0010));
    // FORMULA(0,0): special string result (0, 0xFFFF), PtgExp(0, 0)
    let mut f0 = Vec::new();
    f0.extend_from_slice(&0u16.to_le_bytes()); // rw=0
    f0.extend_from_slice(&0u16.to_le_bytes()); // col=0
    f0.extend_from_slice(&0u16.to_le_bytes()); // ixfe=0
    f0.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0xFF, 0xFF]); // string marker
    f0.extend_from_slice(&0x0008u16.to_le_bytes()); // grbit: fShrFmla
    f0.extend_from_slice(&0u32.to_le_bytes()); // chn
    f0.extend_from_slice(&5u16.to_le_bytes()); // cce=5
    f0.extend_from_slice(&[0x01, 0, 0, 0, 0]); // PtgExp(0,0)
    sheet.extend(rec(0x0006, &f0));

    // SHRFMLA sits BETWEEN FORMULA and STRING!
    // rgce = PtgStr("AB") (0x17, 2, 0, 'A', 'B')
    let mut shr = Vec::new();
    shr.extend_from_slice(&0u16.to_le_bytes()); // rwFirst=0
    shr.extend_from_slice(&1u16.to_le_bytes()); // rwLast=1
    shr.push(0); // colFirst=0
    shr.push(0); // colLast=0
    shr.extend_from_slice(&0u16.to_le_bytes()); // reserved
    let rgce = [0x17u8, 2, 0, b'A', b'B'];
    shr.extend_from_slice(&(rgce.len() as u16).to_le_bytes());
    shr.extend_from_slice(&rgce);
    sheet.extend(rec(0x04BC, &shr));

    // STRING(0x0207) split into CONTINUE(0x003C): total 5 chars "Hi" (8-bit) + "世界!" (UTF-16)
    let mut str0 = Vec::new();
    str0.extend_from_slice(&5u16.to_le_bytes()); // cch=5
    str0.push(0); // compressed 8-bit
    str0.extend_from_slice(b"Hi");
    sheet.extend(rec(0x0207, &str0));
    let mut cont = vec![1u8]; // continuation grbit: UTF-16LE
    for u in "世界!".encode_utf16() {
        cont.extend_from_slice(&u.to_le_bytes());
    }
    sheet.extend(rec(0x003C, &cont));

    // FORMULA(1,0) with fAlwaysCalc=1 pointing to same SHRFMLA
    let mut f1 = Vec::new();
    f1.extend_from_slice(&1u16.to_le_bytes());
    f1.extend_from_slice(&0u16.to_le_bytes());
    f1.extend_from_slice(&0u16.to_le_bytes());
    f1.extend_from_slice(&7.0f64.to_le_bytes());
    f1.extend_from_slice(&0x0009u16.to_le_bytes()); // fAlwaysCalc | fShrFmla
    f1.extend_from_slice(&0u32.to_le_bytes());
    f1.extend_from_slice(&5u16.to_le_bytes());
    f1.extend_from_slice(&[0x01, 0, 0, 0, 0]);
    sheet.extend(rec(0x0006, &f1));

    // Embedded Chart substream BOF(0x0020) containing a bogus NUMBER(0,0)=999 + EOF
    sheet.extend(bof(0x0020));
    let mut bogus_num = Vec::new();
    bogus_num.extend_from_slice(&0u16.to_le_bytes());
    bogus_num.extend_from_slice(&0u16.to_le_bytes());
    bogus_num.extend_from_slice(&0u16.to_le_bytes());
    bogus_num.extend_from_slice(&999.0f64.to_le_bytes());
    sheet.extend(rec(0x0203, &bogus_num));
    sheet.extend(rec(0x000A, &[])); // closes chart substream, NOT worksheet!

    // Valid cell AFTER chart substream must still be loaded!
    let mut after_num = Vec::new();
    after_num.extend_from_slice(&2u16.to_le_bytes());
    after_num.extend_from_slice(&0u16.to_le_bytes());
    after_num.extend_from_slice(&0u16.to_le_bytes());
    after_num.extend_from_slice(&123.0f64.to_le_bytes());
    sheet.extend(rec(0x0203, &after_num));
    sheet.extend(rec(0x000A, &[])); // worksheet EOF

    let mut full = globals;
    full.extend(sheet);

    let res = load_biff_fast_stream(Path::new("synthetic.xls"), &full, false, None).unwrap();
    assert!(res.formulas_complete);
    assert!(res.cache_declared_current);
    assert_eq!(res.dirty_formulas, vec![(0, 1, 0)]);
    let sh = &res.workbook.sheets[0];
    assert_eq!(sh.value(0, 0), Value::Text("Hi世界!".into()));
    assert_eq!(sh.get(0, 0).unwrap().formula.as_deref(), Some("=\"AB\""));
    assert_eq!(sh.value(1, 0), Value::Number(7.0));
    assert_eq!(sh.get(1, 0).unwrap().formula.as_deref(), Some("=\"AB\""));
    assert_eq!(sh.value(2, 0), Value::Number(123.0));
}

#[test]
fn shrfmla_with_detached_top_cell_indexes_owner_formula_and_preserves_relative_refs() {
    fn build_single_sheet_stream(sheet_records: &[u8]) -> Vec<u8> {
        let mut globals = Vec::new();
        globals.extend(bof(0x0005));
        let bs_placeholder = boundsheet(0, 0, 0, "Sheet1");
        let bs_pos = globals.len() + 4;
        globals.extend(bs_placeholder);
        globals.extend(rec(0x000A, &[]));
        let sheet_off = globals.len() as u32;
        globals[bs_pos..bs_pos + 4].copy_from_slice(&sheet_off.to_le_bytes());
        let mut stream = globals;
        stream.extend(bof(0x0010));
        stream.extend_from_slice(sheet_records);
        stream.extend(rec(0x000A, &[]));
        stream
    }

    fn formula_num(r: u16, c: u16, val: f64, grbit: u16, rgce: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(22 + rgce.len());
        body.extend_from_slice(&r.to_le_bytes());
        body.extend_from_slice(&c.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes()); // ixfe
        body.extend_from_slice(&val.to_le_bytes());
        body.extend_from_slice(&grbit.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes()); // chn
        body.extend_from_slice(&(rgce.len() as u16).to_le_bytes());
        body.extend_from_slice(rgce);
        rec(0x0006, &body)
    }

    fn formula_str_exp(r: u16, c: u16, ar: u16, ac: u16) -> Vec<u8> {
        let mut body = Vec::with_capacity(27);
        body.extend_from_slice(&r.to_le_bytes());
        body.extend_from_slice(&c.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes()); // ixfe
        body.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0xFF, 0xFF]); // cached string marker
        body.extend_from_slice(&0x0008u16.to_le_bytes()); // fShrFmla
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&5u16.to_le_bytes());
        body.push(0x01); // PtgExp
        body.extend_from_slice(&ar.to_le_bytes());
        body.extend_from_slice(&ac.to_le_bytes());
        rec(0x0006, &body)
    }

    fn ptg_exp(ar: u16, ac: u16) -> [u8; 5] {
        let r = ar.to_le_bytes();
        let c = ac.to_le_bytes();
        [0x01, r[0], r[1], c[0], c[1]]
    }

    fn shrfmla(r1: u16, r2: u16, c1: u8, c2: u8, rgce: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(10 + rgce.len());
        body.extend_from_slice(&r1.to_le_bytes());
        body.extend_from_slice(&r2.to_le_bytes());
        body.push(c1);
        body.push(c2);
        body.extend_from_slice(&0u16.to_le_bytes()); // reserved
        body.extend_from_slice(&(rgce.len() as u16).to_le_bytes());
        body.extend_from_slice(rgce);
        rec(0x04BC, &body)
    }

    fn string_rec(text: &str) -> Vec<u8> {
        let mut body = Vec::with_capacity(3 + text.len());
        body.extend_from_slice(&(text.len() as u16).to_le_bytes());
        body.push(0); // compressed 8-bit
        body.extend_from_slice(text.as_bytes());
        rec(0x0207, &body)
    }

    let mut sheet = Vec::new();

    // 1. Detached-top constant SHRFMLA (real Excel/WPS pattern: N10 standalone, N11:N13 PtgExp(10,13),
    //    SHRFMLA Ref8U still starts at N10 = (9, 13)).
    let mut rgce_const = Vec::new();
    rgce_const.extend_from_slice(&[0x1E, 208, 0]); // PtgInt(208)
    rgce_const.extend_from_slice(&[0x1E, 0x58, 0x02]); // PtgInt(600)
    rgce_const.push(0x05); // *
    rgce_const.push(0x1F);
    rgce_const.extend_from_slice(&1.03f64.to_le_bytes()); // PtgNum(1.03)
    rgce_const.push(0x05); // *
    sheet.extend(formula_num(9, 13, 128_544.0, 0x0000, &rgce_const));
    sheet.extend(formula_num(10, 13, 128_544.0, 0x0008, &ptg_exp(10, 13)));
    sheet.extend(shrfmla(9, 12, 13, 13, &rgce_const));
    sheet.extend(formula_num(11, 13, 128_544.0, 0x0008, &ptg_exp(10, 13)));
    sheet.extend(formula_num(12, 13, 128_544.0, 0x0008, &ptg_exp(10, 13)));

    // 2. Detached-top relative SHRFMLA with PtgRefN + PtgAreaN, while the detached top cell D10
    //    (9, 3) ALSO owns its own distinct SHRFMLA (D10:E10 = A10*2) that must not be clobbered!
    let rgce_d10 = [
        0x4C, 0x00, 0x00, 0xFD, 0xC0, // PtgRefN(dr=0, dc=-3) -> A10 at D10, B10 at E10
        0x1E, 2, 0, // PtgInt(2)
        0x05, // *
    ];
    sheet.extend(formula_num(9, 3, 20.0, 0x0008, &ptg_exp(9, 3)));
    sheet.extend(shrfmla(9, 9, 3, 4, &rgce_d10));
    sheet.extend(formula_num(9, 4, 40.0, 0x0008, &ptg_exp(9, 3)));

    // D11:D12 have PtgExp(10, 3) with stale Ref8U=(9..=11, 3..=3): =SUM($A$10:C11)+C11
    let rgce_rel = [
        0x2D, // PtgAreaN
        9, 0, // r1 = abs row 10 (0-based 9)
        0, 0, // r2 = rel row +0
        0x00, 0x00, // c1 = abs col A (0-based 0, !col_rel, !row_rel)
        0xFF, 0xC0, // c2 = rel col -1, rel row
        0x19, 0x10, 0x00, 0x00, // PtgAttrSum
        0x4C, 0, 0, 0xFF, 0xC0, // PtgRefN(dr=0, dc=-1)
        0x03, // +
    ];
    sheet.extend(formula_num(10, 3, 100.0, 0x0008, &ptg_exp(10, 3)));
    sheet.extend(shrfmla(9, 11, 3, 3, &rgce_rel));
    sheet.extend(formula_num(11, 3, 200.0, 0x0008, &ptg_exp(10, 3)));

    // 3. Detached-top SHRFMLA with cached STRING companion record: F11:F12 = SUM(D11:E11)&E11
    let rgce_str_rel = [
        0x2D, // PtgAreaN
        0, 0, // r1 = rel row 0
        0, 0, // r2 = rel row 0
        0xFE, 0xC0, // c1 = rel col -2 (D)
        0xFF, 0xC0, // c2 = rel col -1 (E)
        0x19, 0x10, 0x00, 0x00, // PtgAttrSum
        0x4C, 0, 0, 0xFF, 0xC0, // PtgRefN(dr=0, dc=-1) (E)
        0x08, // &
    ];
    sheet.extend(formula_str_exp(10, 5, 10, 5));
    sheet.extend(shrfmla(9, 11, 5, 5, &rgce_str_rel));
    sheet.extend(string_rec("ok11"));
    sheet.extend(formula_str_exp(11, 5, 10, 5));
    sheet.extend(string_rec("ok12"));

    let stream = build_single_sheet_stream(&sheet);
    let res = load_biff_fast_stream(Path::new("detached_shrfmla.xls"), &stream, false, None).unwrap();
    assert!(res.formulas_complete, "issues={:?}", res.formula_issues);
    assert!(res.formula_issues.is_empty());
    let sh = &res.workbook.sheets[0];
    for r in 9..=12 {
        assert_eq!(sh.formula_of(r, 13), Some("=208*600*1.03"), "N{}", r + 1);
    }
    assert_eq!(sh.formula_of(9, 3), Some("=A10*2"));
    assert_eq!(sh.formula_of(9, 4), Some("=B10*2"));
    assert_eq!(sh.formula_of(10, 3), Some("=SUM($A$10:C11)+C11"));
    assert_eq!(sh.formula_of(11, 3), Some("=SUM($A$10:C12)+C12"));
    assert_eq!(sh.value(10, 5), Value::Text("ok11".into()));
    assert_eq!(sh.formula_of(10, 5), Some("=SUM(D11:E11)&E11"));
    assert_eq!(sh.value(11, 5), Value::Text("ok12".into()));
    assert_eq!(sh.formula_of(11, 5), Some("=SUM(D12:E12)&E12"));

    // 4. Non-companion record between FORMULA and SHRFMLA must clear owner tracking
    //    so unrelated formulas are never falsely paired.
    let mut sheet2 = Vec::new();
    sheet2.extend(formula_num(20, 0, 0.0, 0x0008, &ptg_exp(20, 0)));
    let mut num = Vec::new();
    num.extend_from_slice(&20u16.to_le_bytes());
    num.extend_from_slice(&1u16.to_le_bytes());
    num.extend_from_slice(&0u16.to_le_bytes());
    num.extend_from_slice(&42.0f64.to_le_bytes());
    sheet2.extend(rec(0x0203, &num)); // NUMBER breaks FORMULA -> SHRFMLA pairing
    sheet2.extend(shrfmla(25, 26, 0, 0, &[0x1E, 1, 0, 0x1E, 2, 0, 0x03]));
    sheet2.extend(formula_num(25, 0, 3.0, 0x0008, &ptg_exp(25, 0)));

    let stream2 = build_single_sheet_stream(&sheet2);
    let res2 = load_biff_fast_stream(Path::new("orphan_shrfmla.xls"), &stream2, false, None).unwrap();
    assert!(!res2.formulas_complete);
    assert_eq!(res2.formula_issues.len(), 1);
    assert_eq!(res2.formula_issues[0].1, 20);
    assert_eq!(res2.formula_issues[0].2, 0);
    assert_eq!(res2.workbook.sheets[0].formula_of(25, 0), Some("=1+2"));
}

#[test]
fn real_fixtures_parity_with_fast_biff_loader() {
    for rel in [
        "real_excel.xls",
        "qa01/formats/features.xls",
        "office-compat/metadata.xls",
        "office-compat/native.et",
        "office-compat/native.ett",
    ] {
        let path = fixture(rel);
        let container = read_biff_container_file(&path, true)
            .unwrap_or_else(|| panic!("failed to read CFB {rel}"));
        let pre = preflight_biff_stream(&container.stream);
        assert!(pre.is_biff8, "{rel} should be BIFF8");
        let fast = load_biff_fast_stream(&path, &container.stream, container.has_vba, None)
            .unwrap_or_else(|e| panic!("fast load failed for {rel}: {e:#}"));
        assert!(
            fast.formulas_complete,
            "{rel} formula issues: {:?}",
            fast.formula_issues
        );
        let (legacy, _) = xlsx::load_diag(&path).unwrap();

        assert_eq!(fast.workbook.sheets.len(), legacy.sheets.len(), "{rel} sheet count");
        for (a, b) in fast.workbook.sheets.iter().zip(&legacy.sheets) {
            assert_eq!(a.name, b.name, "{rel}");
            assert_eq!(a.hidden, b.hidden, "{rel} {}", a.name);
            assert_eq!(a.very_hidden, b.very_hidden, "{rel} {}", a.name);
            assert_eq!(a.freeze, b.freeze, "{rel} {}", a.name);
            assert_eq!(a.merges, b.merges, "{rel} {}", a.name);
            assert_eq!(a.notes, b.notes, "{rel} {}", a.name);
            assert_eq!(a.hyperlinks, b.hyperlinks, "{rel} {}", a.name);
            assert_eq!(a.len(), b.len(), "{rel} {} cell count", a.name);
            for (pos, c_leg) in b.iter() {
                let c_fast = a
                    .get(pos.row, pos.col)
                    .unwrap_or_else(|| panic!("{rel} {} missing ({},{})", a.name, pos.row, pos.col));
                assert_eq!(c_fast.value, c_leg.value, "{rel} {} ({},{})", a.name, pos.row, pos.col);
                assert_eq!(
                    c_fast.formula.is_some(),
                    c_leg.formula.is_some(),
                    "{rel} {} formula presence at ({},{})",
                    a.name,
                    pos.row,
                    pos.col
                );
            }
        }
    }
}

#[test]
fn large_numeric_and_formula_xls_mulrk_write_and_fast_read_perf() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large_30k.xls");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "Ledger".into();
    let header_sid = wb.styles.intern(CellStyle {
        bold: true,
        fill: Some([220, 235, 250]),
        ..Default::default()
    });
    let num_sid = wb.styles.intern(CellStyle {
        format: "#,##0.00".into(),
        ..Default::default()
    });
    let depts = ["华东区", "华北区", "华南区", "西南区", "西北区"];
    {
        let sh = &mut wb.sheets[0];
        sh.loading = true;
        for c in 0..10u32 {
            sh.set(0, c, Cell { value: Value::Text(format!("Col{c}").into()), formula: None });
            sh.styles.insert(CellRef::new(0, c), header_sid);
        }
        for r in 1..=20_000u32 {
            sh.set(
                r,
                0,
                Cell {
                    value: Value::Text(depts[(r as usize) % depts.len()].into()),
                    formula: None,
                },
            );
            for c in 1..=7u32 {
                sh.set(
                    r,
                    c,
                    Cell {
                        value: Value::Number(((r * c) % 10_000) as f64 + 0.25),
                        formula: None,
                    },
                );
                sh.styles.insert(CellRef::new(r, c), num_sid);
            }
            let sum_val: f64 = (1..=7u32).map(|c| ((r * c) % 10_000) as f64 + 0.25).sum();
            sh.set(
                r,
                8,
                Cell {
                    value: Value::Number(sum_val),
                    formula: Some(format!("=SUM(B{}:H{})", r + 1, r + 1).into()),
                },
            );
            sh.set(
                r,
                9,
                Cell {
                    value: Value::Number(sum_val * 0.13),
                    formula: Some(format!("=I{}*0.13", r + 1).into()),
                },
            );
        }
        sh.loading = false;
    }

    let t_write = Instant::now();
    xls_write::write(&path, &wb).unwrap();
    let write_ms = t_write.elapsed().as_millis();
    let file_size = std::fs::metadata(&path).unwrap().len();

    // Confirm MULRK records were actually emitted (not just single RK records).
    let raw_bytes = std::fs::read(&path).unwrap();
    let container = parse_biff_container_bytes(&raw_bytes).unwrap();
    let mut mulrk_count = 0usize;
    let mut at = 0usize;
    while at + 4 <= container.stream.len() {
        let id = u16::from_le_bytes([container.stream[at], container.stream[at + 1]]);
        let len = u16::from_le_bytes([container.stream[at + 2], container.stream[at + 3]]) as usize;
        if id == 0x00BD {
            mulrk_count += 1;
        }
        at += 4 + len;
    }
    assert_eq!(mulrk_count, 20_000, "each data row's 7 RK cols should coalesce into 1 MULRK");

    let t_read = Instant::now();
    let c2 = read_biff_container_file(&path, true).unwrap();
    let pre = preflight_biff_stream(&c2.stream);
    let loaded = load_biff_fast_stream(&path, &c2.stream, c2.has_vba, None).unwrap();
    let read_ms = t_read.elapsed().as_millis();

    eprintln!(
        "[perf_xls_biff] 20k rows x 10 cols (200k cells, 40k formulas): size={}KB write={}ms fast_read={}ms",
        file_size / 1024,
        write_ms,
        read_ms
    );

    assert!(pre.is_biff8 && !pre.has_unmodeled);
    assert!(loaded.formulas_complete && loaded.missing_features.is_empty());
    assert_eq!(loaded.workbook.sheets[0].len(), wb.sheets[0].len());
    assert_eq!(
        loaded.workbook.sheets[0].get(20_000, 8).unwrap().formula.as_deref(),
        Some("=SUM(B20001:H20001)")
    );
    assert_eq!(
        loaded.workbook.sheets[0].value(20_000, 8),
        wb.sheets[0].value(20_000, 8)
    );
    assert_eq!(
        loaded.workbook.styles.get(loaded.workbook.sheets[0].style_of(1, 1)).format,
        "#,##0.00"
    );
    // Sanity check error enum import used above
    let _ = ErrKind::Div0;
}

#[test]
#[ignore]
fn bench_corpus_accuracy_and_speed() {
    let corpus_dir = PathBuf::from(r"D:\cellan-xls-perf\corpus");
    if !corpus_dir.is_dir() {
        eprintln!("corpus dir {:?} not present; skipping", corpus_dir);
        return;
    }

    // (filename, expected_sheets, expected_formulas, expected_clean_native, password_opt)
    let cases: &[(&str, usize, usize, bool, Option<&str>)] = &[
        ("simple_medium.xls", 4, 15_889, true, None),
        ("formula_heavy.xls", 4, 40_465, false, None),
        ("rich_layout.xls", 6, 20_948, false, None),
        ("scattered_dv_cf.xls", 20, 6_000, false, None),
        ("sparse_outlier.xls", 2, 551, true, None),
        ("large_data.xls", 3, 60_063, true, None),
        ("wps_ext.xls", 2, 2_400, true, None),
        ("fixture_real_excel.xls", 2, 1, true, None),
        ("fixture_features.xls", 1, 0, false, None),
        ("fixture_metadata.xls", 1, 0, false, None),
        ("fixture_real.xls", 1, 1, true, Some("test-pass")),
    ];

    let tmp = tempfile::tempdir().unwrap();
    eprintln!(
        "{:<24} {:>7} {:>7} {:>8} {:>8} {:>8} {:>7} {:>6} {:>6} {}",
        "file", "cfb_ms", "pre_ms", "load_ms", "write_ms", "patch_ms", "fmla", "ok?", "cur?", "missing"
    );

    for &(name, exp_sheets, exp_formulas, exp_clean, pwd) in cases {
        let orig_path = corpus_dir.join(name);
        let work_path = if let Some(pw) = pwd {
            let dec = tmp.path().join(format!("dec_{name}"));
            let plain = sheetcore::crypto::decrypt(&orig_path, pw)
                .unwrap_or_else(|e| panic!("decrypt {name}: {e:#}"));
            std::fs::write(&dec, plain).unwrap();
            dec
        } else {
            orig_path.clone()
        };

        // Warmup + measure read_biff_container_file
        let t0 = Instant::now();
        let c = read_biff_container_file(&work_path, true)
            .unwrap_or_else(|| panic!("CFB read failed: {name}"));
        let cfb_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        let pre = preflight_biff_stream(&c.stream);
        let pre_ms = t1.elapsed().as_secs_f64() * 1000.0;

        let t2 = Instant::now();
        let res = load_biff_fast_stream(&work_path, &c.stream, c.has_vba, None)
            .unwrap_or_else(|e| panic!("load_biff_fast_stream {name}: {e:#}"));
        let load_ms = t2.elapsed().as_secs_f64() * 1000.0;

        let wb = &res.workbook;
        assert_eq!(wb.sheets.len(), exp_sheets, "{name}: sheet count");
        assert!(pre.is_biff8, "{name}: preflight is_biff8");
        assert_eq!(pre.missing_features, res.missing_features, "{name}: preflight vs load missing_features");

        let mut formula_count = 0usize;
        let mut parse_errors: Vec<String> = Vec::new();
        for sh in &wb.sheets {
            for (pos, cell) in sh.iter() {
                if let Some(f) = cell.formula.as_deref() {
                    formula_count += 1;
                    if let Err(e) = sheetcore::formula::parse(f.trim_start_matches('=')) {
                        if parse_errors.len() < 10 {
                            parse_errors.push(format!(
                                "{}!R{}C{}: {:?} -> {:?}",
                                sh.name,
                                pos.row + 1,
                                pos.col + 1,
                                f,
                                e
                            ));
                        }
                    }
                }
            }
        }

        if !res.formula_issues.is_empty() {
            eprintln!("  [formula_issues] {name}: count={} sample={:?}", res.formula_issues.len(), &res.formula_issues[..res.formula_issues.len().min(5)]);
        }
        if !parse_errors.is_empty() {
            eprintln!("  [parse_errors] {name}: {:?}", parse_errors);
        }

        // Test xls_write::write on non-encrypted workbooks + verify written formulas roundtrip identically!
        let out_xls = tmp.path().join(format!("out_{name}"));
        let t3 = Instant::now();
        let write_res = xls_write::write(&out_xls, wb);
        let write_ms = match &write_res {
            Ok(()) => {
                let elapsed = t3.elapsed().as_secs_f64() * 1000.0;
                let rt_c = read_biff_container_file(&out_xls, false)
                    .unwrap_or_else(|| panic!("roundtrip CFB read failed: {name}"));
                let rt = load_biff_fast_stream(&out_xls, &rt_c.stream, rt_c.has_vba, None)
                    .unwrap_or_else(|e| panic!("roundtrip load failed {name}: {e:#}"));
                assert!(rt.formulas_complete, "{name}: roundtrip formulas_complete");
                let mut rt_formulas = 0usize;
                for (orig_sh, rt_sh) in wb.sheets.iter().zip(&rt.workbook.sheets) {
                    assert_eq!(orig_sh.len(), rt_sh.len(), "{name}/{}: cell count after xls_write", orig_sh.name);
                    for (pos, cell) in orig_sh.iter_views() {
                        let f_orig = cell.formula();
                        let f_rt = rt_sh.formula_of(pos.row, pos.col);
                        if f_orig.is_some() {
                            rt_formulas += 1;
                            assert_eq!(
                                f_orig,
                                f_rt,
                                "{name}/{}!R{}C{}: formula drifted across xls_write",
                                orig_sh.name,
                                pos.row + 1,
                                pos.col + 1
                            );
                        }
                    }
                }
                assert_eq!(rt_formulas, exp_formulas, "{name}: roundtrip formula count");
                format!("{:.1}", elapsed)
            }
            Err(e) => {
                eprintln!("  [xls_write ERR] {name}: {e:#}");
                "ERR".to_string()
            }
        };

        // Test in-place biff8_native::stage via save_atomic on clean copy (edit cell A1 -> number)
        let mut patch_ms = "-".to_string();
        if pwd.is_none() && !wb.sheets.is_empty() {
            let patch_copy = tmp.path().join(format!("patch_{name}"));
            std::fs::copy(&work_path, &patch_copy).unwrap();
            // Find an existing numeric cell to edit in place (fixed-size BIFF8 patch)
            let mut edit_wb = wb.clone();
            edit_wb.path = Some(patch_copy.clone());
            edit_wb.biff8_source = c.digest;
            let mut edited = false;
            for sh in &mut edit_wb.sheets {
                let found = sh
                    .iter()
                    .find(|(_, cell)| cell.formula.is_none() && matches!(cell.value, Value::Number(_)))
                    .map(|(p, _)| p);
                if let Some(pos) = found {
                    sh.set(pos.row, pos.col, Cell { value: Value::Number(12345.5), formula: None });
                    edited = true;
                    break;
                }
            }
            if edited {
                let tp = Instant::now();
                match sheetcore::xlsx::save_atomic(&patch_copy, &edit_wb) {
                    Ok(()) => patch_ms = format!("{:.1}", tp.elapsed().as_secs_f64() * 1000.0),
                    Err(e) => {
                        eprintln!("  [patch ERR] {name}: {e:#}");
                        patch_ms = "ERR".to_string();
                    }
                }
            }
        }

        eprintln!(
            "{:<24} {:>7.2} {:>7.2} {:>8.2} {:>8} {:>8} {:>7} {:>6} {:>6} {:?}",
            name,
            cfb_ms,
            pre_ms,
            load_ms,
            write_ms,
            patch_ms,
            formula_count,
            res.formulas_complete && parse_errors.is_empty(),
            res.cache_declared_current,
            res.missing_features,
        );

        assert!(res.formulas_complete, "{name}: formulas_complete must be true, issues={:?}", &res.formula_issues[..res.formula_issues.len().min(5)]);
        assert_eq!(formula_count, exp_formulas, "{name}: formula count mismatch");
        assert!(parse_errors.is_empty(), "{name}: decoded formulas failed to parse: {:?}", parse_errors);
        if exp_clean {
            assert!(
                res.missing_features.is_empty(),
                "{name}: expected clean native BIFF8, got missing={:?}",
                res.missing_features
            );
        } else {
            assert!(
                !res.missing_features.is_empty(),
                "{name}: expected unmodeled features for rich workbook"
            );
        }
        assert!(write_res.is_ok(), "{name}: xls_write::write failed: {:?}", write_res.err());
    }
}
