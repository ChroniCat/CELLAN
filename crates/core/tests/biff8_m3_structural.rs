//! M3 BIFF8 Structural Edits, Encryption/SHRFMLA Hardening, and Complex `.xls` Structural Tests.

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use sheetcore::cf::{CfBlock, CfKind, CfOp, CfRule, Dxf};
use sheetcore::crypto::{self, EncryptionSettings};
use sheetcore::dv::{DataValidation, DvKind, DvOp};
use sheetcore::formula::recalc_all_force;
use sheetcore::hyperlinks::Hyperlink;
use sheetcore::model::{BiffRowOp, Cell, CellRef, Sheet, Value, Workbook};
use sheetcore::notes::Note;
use sheetcore::sort_filter::{CmpOp, Criterion, Filter};
use sheetcore::structural::{Structural, apply_structural_wb};
use sheetcore::table::Table;
use sheetcore::{xls_read, xls_write, xlsx};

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

fn fml(f: &str) -> Cell {
    Cell {
        value: Value::Empty,
        formula: Some(f.into()),
    }
}

fn read_workbook_stream(path: &Path) -> Vec<u8> {
    let mut cf = cfb::open(path).expect("open cfb");
    let mut buf = Vec::new();
    let name = if cf.is_stream("/Workbook") {
        "/Workbook"
    } else {
        "/Book"
    };
    cf.open_stream(name).unwrap().read_to_end(&mut buf).unwrap();
    buf
}

fn read_first_sheet_dimensions(stream: &[u8]) -> (u32, u32, u16, u16) {
    let mut p = 0usize;
    let mut first_sheet_bof = None;
    while p + 4 <= stream.len() {
        let tag = u16::from_le_bytes([stream[p], stream[p + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[p + 2], stream[p + 3]]));
        let body = &stream[p + 4..p + 4 + len];
        if tag == 0x0085 && body.len() >= 8 && body[5] == 0 && first_sheet_bof.is_none() {
            first_sheet_bof = Some(u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize);
        }
        p += 4 + len;
        if tag == 0x000A {
            break;
        }
    }
    let mut q = first_sheet_bof.expect("first worksheet BOUNDSHEET");
    while q + 4 <= stream.len() {
        let tag = u16::from_le_bytes([stream[q], stream[q + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[q + 2], stream[q + 3]]));
        let body = &stream[q + 4..q + 4 + len];
        if tag == 0x0200 && body.len() >= 12 {
            let r1 = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
            let r2 = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            let c1 = u16::from_le_bytes([body[8], body[9]]);
            let c2 = u16::from_le_bytes([body[10], body[11]]);
            return (r1, r2, c1, c2);
        }
        q += 4 + len;
        if tag == 0x000A {
            break;
        }
    }
    panic!("DIMENSIONS record not found in first worksheet");
}

#[test]
fn m3_native_xls_structural_insert_delete_rows_cols_all_objects() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m3_native_structural.xls");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].name = "发票明细".into();
    {
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, txt("单号"));
        sh.set(0, 1, txt("类别"));
        sh.set(0, 2, txt("数量"));
        sh.set(0, 3, txt("单价"));
        sh.set(0, 4, txt("金额"));
        sh.set(0, 5, txt("税率"));

        for (i, (id, cat, qty, price)) in [
            ("INV-01", "A类", 2.0, 100.0),
            ("INV-02", "B类", 3.0, 200.0),
            ("INV-03", "A类", 4.0, 150.0),
            ("INV-04", "B类", 5.0, 80.0),
        ]
        .iter()
        .enumerate()
        {
            let r = (i + 1) as u32;
            let er = r + 1;
            sh.set(r, 0, txt(id));
            sh.set(r, 1, txt(cat));
            sh.set(r, 2, num(*qty));
            sh.set(r, 3, num(*price));
            sh.set(r, 4, fml(&format!("=C{er}*D{er}")));
            sh.set(r, 5, fml(&format!("=VLOOKUP(B{er},税率表!$A$2:$B$3,2,FALSE)")));
        }
        // Summary row at row 5 (Excel row 6)
        sh.set(5, 0, txt("合计"));
        sh.set(5, 4, fml("=SUM(E2:E5)"));
        sh.set(5, 5, fml("=SUBTOTAL(9,E2:E5)"));

        // M2 Print Area / Titles / Breaks
        sh.page.print_area = Some((0, 0, 5, 5));
        sh.page.title_rows = Some((0, 0));
        sh.page.title_cols = Some((0, 0));
        sh.page.row_breaks = vec![4];
        sh.page.col_breaks = vec![3];

        // M2 AutoFilter
        let mut flt = Filter::new(0, 0, 4, 5);
        flt.allows.insert(1, HashSet::from(["A类".to_owned()]));
        flt.criteria.insert(4, Criterion::new(CmpOp::Ge, "100"));
        sh.filter = Some(flt);

        // M2 Conditional Formatting (CellIs + Expr)
        let dxf = sh.cf.dxfs.len();
        sh.cf.dxfs.push(Dxf {
            bold: true,
            fill: Some([255, 235, 156]),
            ..Default::default()
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(1, 4, 4, 4)],
            rules: vec![
                CfRule {
                    kind: CfKind::CellIs {
                        op: CfOp::Greater,
                        a: "400".into(),
                        b: String::new(),
                        dxf,
                    },
                    stop: true,
                    priority: 1,
                },
                CfRule {
                    kind: CfKind::Expr {
                        formula: "=$E2>500".into(),
                        dxf,
                    },
                    stop: false,
                    priority: 2,
                },
            ],
            pivot: false,
        });

        // Data Validation with relative formula
        sh.dv.push(DataValidation {
            ranges: vec![(1, 2, 4, 2)],
            kind: DvKind::Custom,
            op: DvOp::Between,
            f1: "=C2>0".into(),
            ..Default::default()
        });

        // Merge, Note, Hyperlink, Freeze, custom row height below last populated row
        sh.merges.push((5, 0, 5, 1));
        sh.notes.insert(
            CellRef::new(4, 0),
            Note {
                r: 4,
                c: 0,
                author: "财务".into(),
                text: "末行备注".into(),
            },
        );
        sh.hyperlinks.insert(
            (5, 2),
            Hyperlink {
                target: "https://example.com/inv".into(),
                external: true,
                ..Default::default()
            },
        );
        sh.freeze = Some((1, 1));
        sh.rows.set(9, 30.0); // row 9 has only custom row height (no cells)
    }

    // Sheet 1: 税率表 + sheet-scoped Defined Name with unqualified range ref!
    let mut s1 = Sheet::new("税率表");
    s1.set(0, 0, txt("类别"));
    s1.set(0, 1, txt("税率"));
    s1.set(1, 0, txt("A类"));
    s1.set(1, 1, num(0.13));
    s1.set(2, 0, txt("B类"));
    s1.set(2, 1, num(0.06));
    s1.set(3, 0, txt("汇总引用"));
    s1.set(3, 1, fml("=SUM(发票明细!E2:E5)"));
    s1.set(4, 1, fml("=SUM(LocalRates)"));
    s1.set(5, 1, fml("=LocalRatesSum"));
    wb.sheets.push(s1);

    // Sheet 2: 台账表 with BIFF8 Table (`totals_row = true`)
    let mut s2 = Sheet::new("台账表");
    s2.set(0, 0, txt("合同"));
    s2.set(0, 1, txt("金额"));
    s2.set(0, 2, txt("税额"));
    s2.set(1, 0, txt("C-1"));
    s2.set(1, 1, num(1000.0));
    s2.set(1, 2, fml("=B2*0.1"));
    s2.set(2, 0, txt("C-2"));
    s2.set(2, 1, num(2000.0));
    s2.set(2, 2, fml("=B3*0.1"));
    s2.set(3, 0, txt("总计"));
    s2.set(3, 1, fml("=SUBTOTAL(109,B2:B3)"));
    s2.set(3, 2, fml("=SUBTOTAL(101,C2:C3)"));
    s2.tables.push(Table {
        name: "ContractTable".into(),
        display: "ContractTable".into(),
        range: (0, 0, 3, 2),
        columns: vec!["合同".into(), "金额".into(), "税额".into()],
        column_ids: vec![1, 2, 3],
        header_row: true,
        totals_row: true,
        style_name: "TableStyleMedium2".into(),
        totals_fns: vec![String::new(), "sum".into(), "average".into()],
        calculated_columns: BTreeMap::new(),
        filter: None,
    });
    wb.sheets.push(s2);

    // Global & Sheet-scoped Defined Names (testing xls_write.rs sheet-scoped NAME cur_sheet fix!)
    wb.names.push(("InvoiceTotal".into(), None, "发票明细!$E$6".into()));
    wb.names.push(("LocalRates".into(), Some(1), "$B$2:$B$3".into()));
    wb.names.push(("LocalRatesSum".into(), Some(1), "SUM(LocalRates)".into()));

    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[0].value(5, 4), Value::Number(1800.0)); // 200+600+600+400
    assert_eq!(wb.sheets[1].value(4, 1), Value::Number(0.19)); // 0.13 + 0.06

    // Structural edits: InsertRows (at=2, n=2) -> fill new invoice rows -> DeleteRows (at=1, n=1)
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 2, n: 2 });
    wb.sheets[0].set(2, 0, txt("INV-NEW1"));
    wb.sheets[0].set(2, 1, txt("A类"));
    wb.sheets[0].set(2, 2, num(10.0));
    wb.sheets[0].set(2, 3, num(50.0));
    wb.sheets[0].set(2, 4, fml("=C3*D3"));
    wb.sheets[0].set(2, 5, fml("=VLOOKUP(B3,税率表!$A$2:$B$3,2,FALSE)"));

    wb.sheets[0].set(3, 0, txt("INV-NEW2"));
    wb.sheets[0].set(3, 1, txt("B类"));
    wb.sheets[0].set(3, 2, num(5.0));
    wb.sheets[0].set(3, 3, num(100.0));
    wb.sheets[0].set(3, 4, fml("=C4*D4"));
    wb.sheets[0].set(3, 5, fml("=VLOOKUP(B4,税率表!$A$2:$B$3,2,FALSE)"));

    // Delete original row 1 ("INV-01", 200.0) -> net +1 row!
    apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 1, n: 1 });
    // InsertCols + DeleteCols roundtrip on Sheet 0
    apply_structural_wb(&mut wb, 0, &Structural::InsertCols { at: 1, n: 1 });
    apply_structural_wb(&mut wb, 0, &Structural::DeleteCols { at: 1, n: 1 });

    // Insert row inside Table on Sheet 2 (`totals_row = true`) + fill new row
    apply_structural_wb(&mut wb, 2, &Structural::InsertRows { at: 2, n: 1 });
    wb.sheets[2].set(2, 0, txt("C-NEW"));
    wb.sheets[2].set(2, 1, num(3000.0));
    wb.sheets[2].set(2, 2, fml("=B3*0.1"));

    // Recompute hidden_rows for updated AutoFilter + recalc
    {
        let h = wb.sheets[0].filtered_rows(&wb.styles, wb.date_system);
        wb.sheets[0].hidden_rows = h;
    }
    recalc_all_force(&mut wb);

    // Expected total on Sheet 0 row 6: 500 + 500 + 600 + 600 + 400 = 2600
    assert_eq!(wb.sheets[0].value(6, 4), Value::Number(2600.0));
    assert_eq!(wb.sheets[1].value(3, 1), Value::Number(2600.0));
    assert_eq!(wb.sheets[2].tables[0].range, (0, 0, 4, 2));
    assert_eq!(wb.sheets[2].value(4, 1), Value::Number(6000.0));

    // Native BIFF8 write & reload
    xls_write::write(&path, &wb).expect("write post-structural native .xls");
    let raw = read_workbook_stream(&path);
    let (_, r2_mac, _, _) = read_first_sheet_dimensions(&raw);
    // Original row 9 shifted +2 -1 = row 10 -> DIMENSIONS rwMac must be >= 11!
    assert!(r2_mac >= 11, "DIMENSIONS rwMac must include custom-height row 10, got {r2_mac}");

    let (mut loaded, _diag) = xlsx::load_diag(&path).expect("reload post-structural .xls");
    recalc_all_force(&mut loaded);

    // Sheet 0 shifted formulas, M2 objects, merges, note, hyperlink, freeze, breaks
    let ls0 = &loaded.sheets[0];
    assert_eq!(ls0.value(6, 4), Value::Number(2600.0));
    assert_eq!(
        ls0.get(6, 4).and_then(|c| c.formula.as_deref().map(str::to_owned)),
        Some("=SUM(E2:E6)".to_owned())
    );
    assert_eq!(ls0.page.print_area, Some((0, 0, 6, 5)));
    assert_eq!(ls0.page.title_rows, Some((0, 0)));
    assert_eq!(ls0.page.title_cols, Some((0, 0)));
    assert_eq!(ls0.page.row_breaks, vec![5]);
    assert_eq!(ls0.page.col_breaks, vec![3]);
    assert_eq!(ls0.filter.as_ref().unwrap().range, (0, 0, 5, 5));
    assert_eq!(ls0.cf.blocks[0].ranges, vec![(1, 4, 5, 4)]);
    assert_eq!(ls0.dv[0].ranges, vec![(1, 2, 5, 2)]);
    assert!(ls0.merges.contains(&(6, 0, 6, 1)));
    assert!(ls0.notes.contains_key(&CellRef::new(5, 0)));
    assert_eq!(
        ls0.hyperlinks.get(&(6, 2)).map(|h| h.target.as_str()),
        Some("https://example.com/inv")
    );
    assert_eq!(ls0.freeze, Some((1, 1)));

    // Sheet 1 cross-sheet formula AND sheet-scoped Defined Names (`LocalRates` & `LocalRatesSum`)
    assert_eq!(loaded.sheets[1].value(3, 1), Value::Number(2600.0));
    assert_eq!(
        loaded.sheets[1].value(4, 1),
        Value::Number(0.19),
        "sheet-scoped NAME LocalRates must compile against Sheet 1, not Sheet 0!"
    );
    assert_eq!(
        loaded.sheets[1].value(5, 1),
        Value::Number(0.19),
        "sheet-scoped NAME LocalRatesSum referencing sheet-scoped LocalRates must compile with cur_sheet=1!"
    );
    assert!(
        loaded.names.iter().any(|(n, s, f)| n == "InvoiceTotal" && s.is_none() && f == "发票明细!$E$7"),
        "InvoiceTotal should shift to $E$7: {:?}",
        loaded.names
    );
    assert!(
        loaded.names.iter().any(|(n, s, f)| n == "LocalRates" && *s == Some(1) && f == "税率表!$B$2:$B$3"),
        "LocalRates should encode 3D PtgArea3dR bound to Sheet 1 (税率表!$B$2:$B$3): {:?}",
        loaded.names
    );

    // Sheet 2 Table with totals_row=true after InsertRows
    let ls2 = &loaded.sheets[2];
    assert_eq!(ls2.tables.len(), 1);
    assert_eq!(ls2.tables[0].range, (0, 0, 4, 2));
    assert!(ls2.tables[0].totals_row);
    assert_eq!(ls2.value(2, 2), Value::Number(300.0));
    assert_eq!(ls2.value(4, 1), Value::Number(6000.0));

    // Overflow guard: freeze pane pushed past BIFF8 row 65535 must warn AND refuse write
    let mut overflow_wb = Workbook::new_blank();
    overflow_wb.sheets[0].freeze = Some((65535, 1));
    apply_structural_wb(&mut overflow_wb, 0, &Structural::InsertRows { at: 0, n: 2 });
    assert!(
        xls_write::compatibility_warnings(&overflow_wb)
            .iter()
            .any(|w| w.contains("65536")),
        "freeze overflow should trigger over_bounds warning"
    );
    let oob_path = dir.path().join("oob_freeze.xls");
    assert!(xls_write::write(&oob_path, &overflow_wb).is_err());
}

#[test]
fn m3_encrypted_xls_modes_with_m2_objects_and_structural_edits() {
    let dir = tempfile::tempdir().unwrap();

    // Helper: build workbook with all 4 M2 objects + structural InsertRows
    let build_m2_wb = || -> Workbook {
        let mut wb = Workbook::new_blank();
        let sh = &mut wb.sheets[0];
        sh.set(0, 0, txt("部门"));
        sh.set(0, 1, txt("金额"));
        sh.set(1, 0, txt("华东"));
        sh.set(1, 1, num(500.0));
        sh.set(2, 0, txt("华北"));
        sh.set(2, 1, num(120.0));
        sh.page.print_area = Some((0, 0, 5, 2));
        sh.page.title_rows = Some((0, 0));
        let mut flt = Filter::new(0, 0, 2, 1);
        flt.allows.insert(0, HashSet::from(["华东".to_owned()]));
        sh.filter = Some(flt);
        let dxf = sh.cf.dxfs.len();
        sh.cf.dxfs.push(Dxf {
            bold: true,
            fill: Some([255, 199, 206]),
            ..Default::default()
        });
        sh.cf.blocks.push(CfBlock {
            ranges: vec![(1, 1, 2, 1)],
            rules: vec![CfRule {
                kind: CfKind::CellIs {
                    op: CfOp::Greater,
                    a: "200".into(),
                    b: String::new(),
                    dxf,
                },
                stop: true,
                priority: 1,
            }],
            pivot: false,
        });
        let mut s2 = Sheet::new("表2");
        s2.set(0, 0, txt("项目"));
        s2.set(0, 1, txt("数额"));
        s2.set(1, 0, txt("P1"));
        s2.set(1, 1, num(900.0));
        s2.tables.push(Table {
            name: "EncTable".into(),
            display: "EncTable".into(),
            range: (0, 0, 1, 1),
            columns: vec!["项目".into(), "数额".into()],
            column_ids: vec![1, 2],
            header_row: true,
            totals_row: false,
            style_name: "TableStyleMedium2".into(),
            totals_fns: Vec::new(),
            calculated_columns: BTreeMap::new(),
            filter: None,
        });
        wb.sheets.push(s2);
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 2, n: 1 });
        wb.sheets[0].set(2, 0, txt("华东"));
        wb.sheets[0].set(2, 1, num(888.0));
        wb.sheets[0].hidden_rows = wb.sheets[0].filtered_rows(&wb.styles, wb.date_system);
        wb
    };

    // 1. 128-bit CryptoAPI RC4 with Unicode Chinese password + M2 objects + structural row insert
    let rc4_path = dir.path().join("m3_rc4_cryptoapi.xls");
    let mut wb1 = build_m2_wb();
    wb1.encryption = Some(EncryptionSettings {
        password: "财务加密密码2026".into(),
        spin: 5,
    });
    xlsx::save_atomic(&rc4_path, &wb1).expect("save CryptoAPI RC4 .xls");
    assert!(crypto::needs_password(&rc4_path));
    assert!(xlsx::load_with_password(&rc4_path, "wrong").is_err());
    let loaded1 = xlsx::load_with_password(&rc4_path, "财务加密密码2026").unwrap();
    assert_eq!(loaded1.sheets[0].value(2, 1), Value::Number(888.0));
    assert_eq!(loaded1.sheets[0].page.print_area, Some((0, 0, 6, 2)));
    assert_eq!(loaded1.sheets[0].filter.as_ref().unwrap().range, (0, 0, 3, 1));
    assert_eq!(loaded1.sheets[0].cf.blocks[0].ranges, vec![(1, 1, 3, 1)]);
    assert_eq!(loaded1.sheets[1].tables.len(), 1);
    assert_eq!(loaded1.sheets[1].tables[0].name, "EncTable");

    // 2. VelvetSweatshop default-password encryption opens transparently via load_diag!
    let vs_path = dir.path().join("m3_velvet.xls");
    let mut wb_vs = build_m2_wb();
    wb_vs.encryption = Some(EncryptionSettings {
        password: "VelvetSweatshop".into(),
        spin: 5,
    });
    xlsx::save_atomic(&vs_path, &wb_vs).expect("save VelvetSweatshop .xls");
    let (loaded_vs, diag_vs) = xlsx::load_diag(&vs_path).expect("VelvetSweatshop opens transparently");
    assert!(!diag_vs.has_fatal(), "unexpected fatal diag: {}", diag_vs.summary());
    assert_eq!(loaded_vs.sheets[0].value(2, 1), Value::Number(888.0));
    assert_eq!(loaded_vs.sheets[0].page.print_area, Some((0, 0, 6, 2)));
    assert_eq!(loaded_vs.sheets[1].tables.len(), 1);

    // 3. Legacy XOR ([0, 0] FILEPASS) upgraded seamlessly to 128-bit CryptoAPI RC4 when
    //    password exceeds 15 ASCII chars or contains non-ASCII!
    let xor_src_path = dir.path().join("m3_legacy_xor_stub.xls");
    {
        // Write a minimal CFB whose Workbook stream has a Legacy XOR FILEPASS ([0, 0]) header
        // so WriteCipher::for_workbook detects `original.starts_with(&[0, 0])`!
        let mut plain_stream = Vec::new();
        plain_stream.extend_from_slice(&0x0809u16.to_le_bytes());
        plain_stream.extend_from_slice(&16u16.to_le_bytes());
        plain_stream.extend_from_slice(&[0x00, 0x06, 0x05, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        plain_stream.extend_from_slice(&0x002Fu16.to_le_bytes()); // FILEPASS
        plain_stream.extend_from_slice(&6u16.to_le_bytes());
        plain_stream.extend_from_slice(&[0x00, 0x00, 0x12, 0x34, 0x56, 0x78]); // XOR [0, 0]
        plain_stream.extend_from_slice(&0x000Au16.to_le_bytes());
        plain_stream.extend_from_slice(&0u16.to_le_bytes());
        plain_stream.resize(4096, 0);
        let mut cf = cfb::create(&xor_src_path).unwrap();
        cf.create_stream("/Workbook").unwrap().write_all(&plain_stream).unwrap();
        cf.flush().unwrap();
    }
    let upgraded_path = dir.path().join("m3_xor_upgraded.xls");
    let mut wb_up = build_m2_wb();
    wb_up.path = Some(xor_src_path.clone());
    wb_up.encryption = Some(EncryptionSettings {
        password: "超长中文密码升级CryptoAPI_123456".into(),
        spin: 5,
    });
    xlsx::save_atomic(&upgraded_path, &wb_up)
        .expect("legacy XOR must upgrade to 128-bit CryptoAPI RC4 for >15-char/non-ASCII password");
    let loaded_up =
        xlsx::load_with_password(&upgraded_path, "超长中文密码升级CryptoAPI_123456").unwrap();
    assert_eq!(loaded_up.sheets[0].value(2, 1), Value::Number(888.0));
    assert_eq!(loaded_up.sheets[1].tables.len(), 1);
    assert_eq!(loaded_up.sheets[0].cf.blocks.len(), 1);

    // 4. Real Excel 97 Standard RC4 fixture -> load -> structural InsertRows -> save encrypted .xls
    let std_fixture = Path::new("tests/fixtures/office-compat/real.xls");
    let mut wb_std = xlsx::load_with_password(std_fixture, "test-pass").unwrap();
    apply_structural_wb(&mut wb_std, 0, &Structural::InsertRows { at: 0, n: 1 });
    wb_std.sheets[0].set(0, 0, num(99.0));
    let std_out = dir.path().join("m3_std_rc4_shifted.xls");
    xlsx::save_atomic(&std_out, &wb_std).expect("save shifted Standard RC4 .xls");
    let loaded_std = xlsx::load_with_password(&std_out, "test-pass").unwrap();
    assert_eq!(loaded_std.sheets[0].value(0, 0), Value::Number(99.0));
    assert_eq!(loaded_std.sheets[0].value(1, 0), Value::Number(17.0));
    assert_eq!(loaded_std.sheets[0].value(1, 1), Value::Number(34.0));
}

#[test]
fn m3_shrfmla_hardening_interior_ptgexp_string_orders_continue_and_malformed() {
    fn push_rec(out: &mut Vec<u8>, tag: u16, body: &[u8]) {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&(body.len() as u16).to_le_bytes());
        out.extend_from_slice(body);
    }

    fn make_formula_ptgexp(r: u16, c: u16, cached: [u8; 8], ar: u16, ac: u16) -> Vec<u8> {
        let mut b = Vec::with_capacity(27);
        b.extend_from_slice(&r.to_le_bytes());
        b.extend_from_slice(&c.to_le_bytes());
        b.extend_from_slice(&0x000Fu16.to_le_bytes()); // xf
        b.extend_from_slice(&cached);
        b.extend_from_slice(&0x0008u16.to_le_bytes()); // grbit: fShrFmla
        b.extend_from_slice(&0u32.to_le_bytes()); // chn
        b.extend_from_slice(&5u16.to_le_bytes()); // cce = 5 (PtgExp)
        b.push(0x01); // PtgExp
        b.extend_from_slice(&ar.to_le_bytes());
        b.extend_from_slice(&ac.to_le_bytes());
        b
    }

    fn make_string_rec(s: &str) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&(s.len() as u16).to_le_bytes());
        b.push(0); // 8-bit ASCII
        b.extend_from_slice(s.as_bytes());
        b
    }

    fn build_single_sheet_stream(sheet_recs: &[u8]) -> Vec<u8> {
        let mut g = Vec::new();
        // Workbook Globals BOF
        push_rec(&mut g, 0x0809, &[0x00, 0x06, 0x05, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let bs_patch = g.len() + 4;
        let mut bs = Vec::new();
        bs.extend_from_slice(&0u32.to_le_bytes());
        bs.extend_from_slice(&0u16.to_le_bytes());
        bs.push(2); // "S1"
        bs.push(0);
        bs.extend_from_slice(b"S1");
        push_rec(&mut g, 0x0085, &bs);
        push_rec(&mut g, 0x000A, &[]); // Globals EOF

        let sheet_off = g.len() as u32;
        g[bs_patch..bs_patch + 4].copy_from_slice(&sheet_off.to_le_bytes());

        // Worksheet BOF + body + EOF
        push_rec(&mut g, 0x0809, &[0x00, 0x06, 0x10, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        g.extend_from_slice(sheet_recs);
        push_rec(&mut g, 0x000A, &[]);
        g
    }

    let str_cached: [u8; 8] = [0, 0, 0, 0, 0, 0, 0xFF, 0xFF];
    // PtgRefN(0x2C, rw=0, col=rel(-1) => 0xC0FF) + PtgInt(10) + PtgAdd(0x03) -> "=A<row>+10"
    let rgce_rel_n: [u8; 9] = [0x2C, 0x00, 0x00, 0xFF, 0xC0, 0x1E, 0x0A, 0x00, 0x03];
    // Non-N PtgRef(0x24, rw=1, col=0 with row_rel=1 => 0x8000) -> "=$A2" at origin (1,1), "=$A3" at (2,1)
    let rgce_non_n: [u8; 5] = [0x24, 0x01, 0x00, 0x00, 0x80];

    // Case A: Interior PtgExp targeting (2, 1) inside SHRFMLA [1..=3, 1..=1] +
    //         detached top cell (owner=(2,1), ref_key=(1,1)) with non-N PtgRef +
    //         SHRFMLA split across CONTINUE!
    {
        let mut s = Vec::new();
        // Row 2 (0-based 2), col 1 hosts the SHRFMLA whose Ref8U is rows 1..=3, col 1..=1
        push_rec(&mut s, 0x0006, &make_formula_ptgexp(2, 1, 20.0f64.to_le_bytes(), 2, 1));
        // Split SHRFMLA across CONTINUE (first 12 bytes in SHRFMLA, remaining 3 bytes in CONTINUE)
        let mut shr_full = Vec::new();
        shr_full.extend_from_slice(&1u16.to_le_bytes()); // rwFirst = 1
        shr_full.extend_from_slice(&3u16.to_le_bytes()); // rwLast = 3
        shr_full.push(1); // colFirst = 1
        shr_full.push(1); // colLast = 1
        shr_full.extend_from_slice(&0u16.to_le_bytes());
        shr_full.extend_from_slice(&(rgce_non_n.len() as u16).to_le_bytes());
        shr_full.extend_from_slice(&rgce_non_n);
        push_rec(&mut s, 0x04BC, &shr_full[..12]);
        push_rec(&mut s, 0x003C, &shr_full[12..]);
        // Row 3 (0-based 3), col 1 has interior PtgExp pointing to (2, 1) AND another at (3, 1)
        push_rec(&mut s, 0x0006, &make_formula_ptgexp(3, 1, 30.0f64.to_le_bytes(), 3, 1));

        let stream = build_single_sheet_stream(&s);
        let res = xls_read::load_biff_fast_stream(Path::new("shrfmla_a.xls"), &stream, false, None)
            .expect("load Case A");
        assert!(res.formulas_complete, "Case A formula issues: {:?}", res.formula_issues);
        assert_eq!(
            res.workbook.sheets[0].get(2, 1).and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=$A3".to_owned())
        );
        assert_eq!(
            res.workbook.sheets[0].get(3, 1).and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=$A4".to_owned())
        );
    }

    // Case B: Both `FORMULA -> SHRFMLA -> STRING` and `FORMULA -> STRING -> SHRFMLA` record orders
    {
        let mut s = Vec::new();
        // Order 1: FORMULA -> SHRFMLA -> STRING at (0, 1)
        push_rec(&mut s, 0x0006, &make_formula_ptgexp(0, 1, str_cached, 0, 1));
        let mut shr1 = Vec::new();
        shr1.extend_from_slice(&0u16.to_le_bytes());
        shr1.extend_from_slice(&0u16.to_le_bytes());
        shr1.push(1);
        shr1.push(1);
        shr1.extend_from_slice(&0u16.to_le_bytes());
        shr1.extend_from_slice(&(rgce_rel_n.len() as u16).to_le_bytes());
        shr1.extend_from_slice(&rgce_rel_n);
        push_rec(&mut s, 0x04BC, &shr1);
        push_rec(&mut s, 0x0207, &make_string_rec("ORDER1"));

        // Order 2: FORMULA -> STRING -> SHRFMLA at (1, 1)
        push_rec(&mut s, 0x0006, &make_formula_ptgexp(1, 1, str_cached, 1, 1));
        push_rec(&mut s, 0x0207, &make_string_rec("ORDER2"));
        let mut shr2 = Vec::new();
        shr2.extend_from_slice(&1u16.to_le_bytes());
        shr2.extend_from_slice(&1u16.to_le_bytes());
        shr2.push(1);
        shr2.push(1);
        shr2.extend_from_slice(&0u16.to_le_bytes());
        shr2.extend_from_slice(&(rgce_rel_n.len() as u16).to_le_bytes());
        shr2.extend_from_slice(&rgce_rel_n);
        push_rec(&mut s, 0x04BC, &shr2);

        let stream = build_single_sheet_stream(&s);
        let res = xls_read::load_biff_fast_stream(Path::new("shrfmla_b.xls"), &stream, false, None)
            .expect("load Case B");
        assert!(res.formulas_complete, "Case B issues: {:?}", res.formula_issues);
        assert_eq!(res.workbook.sheets[0].value(0, 1), Value::Text("ORDER1".into()));
        assert_eq!(
            res.workbook.sheets[0].get(0, 1).and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=A1+10".to_owned())
        );
        assert_eq!(res.workbook.sheets[0].value(1, 1), Value::Text("ORDER2".into()));
        assert_eq!(
            res.workbook.sheets[0].get(1, 1).and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=A2+10".to_owned())
        );
    }

    // Case C: Malformed/truncated SHRFMLA (<10 bytes and cce overflow) MUST flag `formulas_complete = false`
    for bad_body in [
        vec![0u8; 6], // < 10 bytes
        {
            let mut b = vec![0u8; 10];
            b[8..10].copy_from_slice(&99u16.to_le_bytes()); // cce=99 > body len
            b
        },
    ] {
        let mut s = Vec::new();
        push_rec(&mut s, 0x04BC, &bad_body);
        let stream = build_single_sheet_stream(&s);
        let res = xls_read::load_biff_fast_stream(Path::new("shrfmla_bad.xls"), &stream, false, None)
            .expect("load Case C");
        assert!(!res.formulas_complete, "malformed SHRFMLA must set formulas_complete = false");
        assert!(!res.formula_issues.is_empty());
    }
}

fn non_workbook_streams(path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut cf = cfb::open(path).unwrap_or_else(|e| panic!("open CFB {}: {e}", path.display()));
    let paths: Vec<PathBuf> = cf
        .walk()
        .filter(|e| e.is_stream())
        .map(|e| e.path().to_owned())
        .collect();
    let mut map = BTreeMap::new();
    for p in paths {
        if p == Path::new("/Workbook") || p == Path::new("/Book") {
            continue;
        }
        let mut buf = Vec::new();
        cf.open_stream(&p).unwrap().read_to_end(&mut buf).unwrap();
        map.insert(p, buf);
    }
    map
}

fn find_dconref_ranges(stream: &[u8]) -> Vec<(u16, u16, u8, u8)> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while p + 4 <= stream.len() {
        let id = u16::from_le_bytes([stream[p], stream[p + 1]]);
        let len = usize::from(u16::from_le_bytes([stream[p + 2], stream[p + 3]]));
        let body = &stream[p + 4..p + 4 + len];
        if id == 0x0051 && body.len() >= 6 {
            let r1 = u16::from_le_bytes([body[0], body[1]]);
            let r2 = u16::from_le_bytes([body[2], body[3]]);
            let c1 = body[4];
            let c2 = body[5];
            out.push((r1, r2, c1, c2));
        }
        p += 4 + len;
        if id == 0x000A {
            break;
        }
    }
    out
}

#[test]
fn m3_biff8_native_wps_invoice_ledger_insert_row_fill_formulas_and_consecutive_saves() {
    assert!(
        !sheetcore::office_compat::enabled(),
        "M3 BIFF8 native structural tests must run in pure-Rust mode without Office COM"
    );
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("wps_invoice_ledger.xls");
    std::fs::copy(&fixture, &work).unwrap();

    let orig_siblings = non_workbook_streams(&work);
    assert!(
        orig_siblings.contains_key(Path::new("/ETExtData")),
        "fixture must contain /ETExtData"
    );
    assert!(
        orig_siblings.keys().any(|p| p.to_string_lossy().contains("_SX_DB_CUR")),
        "fixture must contain /_SX_DB_CUR/* PivotCache, got {:?}",
        orig_siblings.keys().collect::<Vec<_>>()
    );

    let (mut wb, _diag) = xlsx::load_diag(&work).expect("load wps_invoice_ledger.xls");
    assert!(wb.biff8_source.is_some(), "complex .xls must bind biff8_source");
    recalc_all_force(&mut wb);
    let orig_total = match wb.sheets[0].value(42, 7) {
        Value::Number(n) => n,
        other => panic!("expected numeric H43 total, got {other:?}"),
    };

    // 1. Insert 1 row at row 10 (Excel row 11), fill constants + standalone formulas, plus edit an existing cell
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 10, n: 1 });
    assert_eq!(wb.biff8_row_ops.len(), 1);
    wb.sheets[0].set(10, 0, txt("INV-M3-001"));
    wb.sheets[0].set(10, 1, txt("2026-04-01"));
    wb.sheets[0].set(10, 2, txt("华东"));
    wb.sheets[0].set(10, 3, num(100.0));
    wb.sheets[0].set(10, 4, num(100.0));
    wb.sheets[0].set(10, 5, fml("=D11*E11"));
    wb.sheets[0].set(10, 6, fml("=ROUND(F11*0.13,2)"));
    wb.sheets[0].set(10, 7, fml("=F11+G11"));
    wb.sheets[0].set(10, 8, txt("M3原包插行新增发票明细记录"));
    wb.sheets[0].set(5, 8, txt("M3已有行文本改写验证"));
    recalc_all_force(&mut wb);
    let expected_total = orig_total + 11300.0;
    assert_eq!(wb.sheets[0].value(43, 7), Value::Number(expected_total));

    // Save #1 (structural InsertRows + new formulas + existing scalar edit)
    let r1 = xlsx::save_atomic_with_receipt(&work, &wb)
        .expect("Save #1: biff8_native structural InsertRows must succeed");
    r1.apply_to(&mut wb);
    assert!(wb.biff8_row_ops.is_empty(), "SaveReceipt must clear biff8_row_ops");
    assert!(wb.pivot_shifts.is_empty(), "SaveReceipt must clear pivot_shifts");
    assert_eq!(
        non_workbook_streams(&work),
        orig_siblings,
        "Save #1 must preserve /ETExtData and /_SX_DB_CUR/* byte-for-byte"
    );

    // Verify DCONREF (PivotCache source range) shifted 3..41 -> 3..42 in Globals
    let stream1 = read_workbook_stream(&work);
    assert_eq!(find_dconref_ranges(&stream1), vec![(3, 42, 0, 7)]);

    // Reload from disk and verify every shifted formula & object
    let (mut reloaded1, _d1) = xlsx::load_diag(&work).expect("reload after Save #1");
    recalc_all_force(&mut reloaded1);
    let rs0 = &reloaded1.sheets[0];
    assert_eq!(rs0.value(10, 0), Value::Text("INV-M3-001".into()));
    assert_eq!(rs0.value(10, 5), Value::Number(10000.0));
    assert_eq!(rs0.value(10, 6), Value::Number(1300.0));
    assert_eq!(rs0.value(10, 7), Value::Number(11300.0));
    assert_eq!(rs0.value(10, 8), Value::Text("M3原包插行新增发票明细记录".into()));
    assert_eq!(rs0.value(5, 8), Value::Text("M3已有行文本改写验证".into()));
    assert_eq!(
        rs0.get(10, 5).and_then(|c| c.formula.as_deref().map(str::to_owned)),
        Some("=D11*E11".to_owned())
    );
    assert_eq!(
        rs0.get(10, 6).and_then(|c| c.formula.as_deref().map(str::to_owned)),
        Some("=ROUND(F11*0.13,2)".to_owned())
    );
    assert_eq!(
        rs0.get(10, 7).and_then(|c| c.formula.as_deref().map(str::to_owned)),
        Some("=F11+G11".to_owned())
    );
    assert_eq!(
        rs0.get(43, 7).and_then(|c| c.formula.as_deref().map(str::to_owned)),
        Some("=SUM(H5:H43)".to_owned())
    );
    assert_eq!(rs0.value(43, 7), Value::Number(expected_total));
    assert!(rs0.merges.contains(&(43, 0, 43, 2)));
    assert_eq!(rs0.page.row_breaks, vec![25]);
    assert!(rs0.notes.contains_key(&CellRef::new(4, 4)));

    // Save #2 (consecutive scalar edit on the newly inserted row using the live `wb`)
    wb.sheets[0].set(10, 8, txt("M3二次连续保存验证（插行后标量修改）"));
    recalc_all_force(&mut wb);
    let r2 = xlsx::save_atomic_with_receipt(&work, &wb)
        .expect("Save #2: consecutive scalar edit after structural save must succeed");
    r2.apply_to(&mut wb);
    assert_eq!(
        non_workbook_streams(&work),
        orig_siblings,
        "Save #2 must preserve all sibling streams byte-for-byte"
    );

    // Save #3 (consecutive DeleteRows removing the inserted row on the live `wb`)
    apply_structural_wb(&mut wb, 0, &Structural::DeleteRows { at: 10, n: 1 });
    recalc_all_force(&mut wb);
    let r3 = xlsx::save_atomic_with_receipt(&work, &wb)
        .expect("Save #3: consecutive DeleteRows must succeed");
    r3.apply_to(&mut wb);
    assert_eq!(
        non_workbook_streams(&work),
        orig_siblings,
        "Save #3 must preserve all sibling streams byte-for-byte"
    );
    let stream3 = read_workbook_stream(&work);
    assert_eq!(find_dconref_ranges(&stream3), vec![(3, 41, 0, 7)]);

    let (mut reloaded3, _d3) = xlsx::load_diag(&work).expect("reload after Save #3");
    recalc_all_force(&mut reloaded3);
    assert_eq!(
        reloaded3.sheets[0]
            .get(42, 7)
            .and_then(|c| c.formula.as_deref().map(str::to_owned)),
        Some("=SUM(H5:H42)".to_owned())
    );
    assert_eq!(reloaded3.sheets[0].value(42, 7), Value::Number(orig_total));
}

#[test]
fn m3_biff8_native_wps_recon_attendance_insert_row_and_table_expand_two_saves() {
    assert!(!sheetcore::office_compat::enabled());
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/xls-m0/wps_recon_attendance.xls");
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("wps_recon_attendance.xls");
    std::fs::copy(&fixture, &work).unwrap();

    let orig_siblings = non_workbook_streams(&work);
    assert!(orig_siblings.contains_key(Path::new("/ETExtData")));

    let (mut wb, _diag) = xlsx::load_diag(&work).expect("load wps_recon_attendance.xls");
    assert!(wb.biff8_source.is_some());
    assert!(wb.sheets[1].protection.is_some(), "Sheet 1 考勤表 must stay protected");
    assert_eq!(wb.sheets[3].tables.len(), 1);
    assert_eq!(wb.sheets[3].tables[0].range, (0, 0, 8, 4));

    // Multi-sheet InsertRows: Sheet 0 (对账单: AutoFilter/CF/DV/SUBTOTAL/HLINK) + Sheet 3 (合同超级表 Table)
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 10, n: 2 });
    wb.sheets[0].set(10, 0, txt("DZ-M3-01"));
    wb.sheets[0].set(10, 4, num(8888.88));
    wb.sheets[0].set(10, 7, txt("对账单插行新增备注"));

    apply_structural_wb(&mut wb, 3, &Structural::InsertRows { at: 4, n: 1 });
    wb.sheets[3].set(4, 0, txt("HT-M3-01"));
    wb.sheets[3].set(4, 2, num(500.0));
    wb.sheets[3].set(4, 3, num(120.0));
    // Table calculated-column formula `=C5-D5` was auto-filled by apply_structural_wb; confirm it!
    assert_eq!(
        wb.sheets[3]
            .get(4, 4)
            .and_then(|c| c.formula.as_deref().map(str::to_owned)),
        Some("=C5-D5".to_owned())
    );
    recalc_all_force(&mut wb);
    assert_eq!(wb.sheets[3].value(4, 4), Value::Number(380.0));

    // Save #1
    let r1 = xlsx::save_atomic_with_receipt(&work, &wb)
        .expect("Save #1: multi-sheet structural InsertRows on wps_recon_attendance must succeed");
    r1.apply_to(&mut wb);
    assert_eq!(non_workbook_streams(&work), orig_siblings);

    let (mut reloaded1, _d1) = xlsx::load_diag(&work).expect("reload Save #1");
    recalc_all_force(&mut reloaded1);
    assert_eq!(reloaded1.sheets[0].value(10, 0), Value::Text("DZ-M3-01".into()));
    assert_eq!(reloaded1.sheets[0].value(10, 4), Value::Number(8888.88));
    assert_eq!(
        reloaded1.sheets[0]
            .get(24, 4)
            .and_then(|c| c.formula.as_deref().map(str::to_owned)),
        Some("=SUBTOTAL(9,E5:E24)".to_owned())
    );
    assert_eq!(reloaded1.sheets[0].filter.as_ref().unwrap().range, (3, 0, 23, 7));
    assert_eq!(reloaded1.sheets[0].cf.blocks[0].ranges, vec![(4, 4, 23, 4)]);
    assert_eq!(reloaded1.sheets[0].dv[0].ranges, vec![(4, 2, 23, 2)]);
    assert!(reloaded1.sheets[1].protection.is_some());
    assert_eq!(reloaded1.sheets[3].tables[0].range, (0, 0, 9, 4));
    assert_eq!(
        reloaded1.sheets[3]
            .get(4, 4)
            .and_then(|c| c.formula.as_deref().map(str::to_owned)),
        Some("=C5-D5".to_owned())
    );
    assert_eq!(reloaded1.sheets[3].value(4, 4), Value::Number(380.0));
    // P1-2: inserted calculated-column cell E5 must preserve template E4 currency format (`¥#,##0.00`)
    // BOTH on disk (`reloaded1`) AND in live memory (`wb` after `r1.apply_to(&mut wb)`).
    let expected_e4_fmt = reloaded1
        .styles
        .get(reloaded1.sheets[3].style_of(3, 4))
        .format
        .clone();
    assert!(
        expected_e4_fmt.contains("#,##0.00")
            && (expected_e4_fmt.contains('¥') || expected_e4_fmt.contains('￥')),
        "expected E4 currency format, got `{expected_e4_fmt}`"
    );
    let reloaded_e5_fmt = reloaded1
        .styles
        .get(reloaded1.sheets[3].style_of(4, 4))
        .format
        .clone();
    assert_eq!(
        reloaded_e5_fmt, expected_e4_fmt,
        "reloaded E5 must preserve E4 currency format instead of downgrading to General"
    );
    let live_e5_fmt = wb
        .styles
        .get(wb.sheets[3].style_of(4, 4))
        .format
        .clone();
    assert_eq!(
        live_e5_fmt, expected_e4_fmt,
        "live wb E5 must preserve E4 currency format after r1.apply_to(&mut wb)"
    );

    // Save #2 (consecutive DeleteRows on Table + scalar edit on Sheet 0 using live `wb`)
    apply_structural_wb(&mut wb, 3, &Structural::DeleteRows { at: 4, n: 1 });
    wb.sheets[0].set(10, 4, num(9999.99));
    recalc_all_force(&mut wb);
    let r2 = xlsx::save_atomic_with_receipt(&work, &wb)
        .expect("Save #2: consecutive DeleteRows + scalar edit must succeed");
    r2.apply_to(&mut wb);
    assert_eq!(non_workbook_streams(&work), orig_siblings);

    let (reloaded2, _d2) = xlsx::load_diag(&work).expect("reload Save #2");
    assert_eq!(reloaded2.sheets[3].tables[0].range, (0, 0, 8, 4));
    assert_eq!(reloaded2.sheets[0].value(10, 4), Value::Number(9999.99));
}

#[test]
fn m3_biff8_native_structural_safety_guards_and_undo_leave_original_untouched() {
    assert!(!sheetcore::office_compat::enabled());
    let inv_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
    let recon_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/xls-m0/wps_recon_attendance.xls");
    let dir = tempfile::tempdir().unwrap();

    // Helper: copy fixture, apply mutation closure, assert save_atomic_with_receipt fails AND bytes stay identical!
    let assert_rejected_untouched = |src: &Path, name: &str, mutate: fn(&mut Workbook)| {
        let p = dir.path().join(name);
        std::fs::copy(src, &p).unwrap();
        let before = std::fs::read(&p).unwrap();
        let (mut wb, _) = xlsx::load_diag(&p).unwrap();
        mutate(&mut wb);
        let res = xlsx::save_atomic_with_receipt(&p, &wb);
        assert!(res.is_err(), "{name}: expected rejection, got Ok");
        let after = std::fs::read(&p).unwrap();
        assert_eq!(before, after, "{name}: rejected save MUST leave original file bytes untouched");
    };

    // 1. Protected sheet target (Sheet 1 考勤表)
    assert_rejected_untouched(&recon_fixture, "guard_protected.xls", |wb| {
        apply_structural_wb(wb, 1, &Structural::InsertRows { at: 5, n: 1 });
    });

    // 2. Pivot destination sheet target (Sheet 1 汇总分析 has SXVIEW)
    assert_rejected_untouched(&inv_fixture, "guard_pivot_sxview.xls", |wb| {
        apply_structural_wb(wb, 1, &Structural::InsertRows { at: 10, n: 1 });
    });

    // 3. DeleteRows intersecting NOTE row (row 4 on Sheet 0)
    assert_rejected_untouched(&inv_fixture, "guard_delete_note.xls", |wb| {
        apply_structural_wb(wb, 0, &Structural::DeleteRows { at: 4, n: 1 });
    });

    // 4. Columns of a protected sheet, and of the sheet holding the pivot table
    assert_rejected_untouched(&recon_fixture, "guard_insert_cols.xls", |wb| {
        apply_structural_wb(wb, 1, &Structural::InsertCols { at: 2, n: 1 });
    });
    assert_rejected_untouched(&inv_fixture, "guard_pivot_cols.xls", |wb| {
        apply_structural_wb(wb, 1, &Structural::InsertCols { at: 0, n: 1 });
    });

    // 5. Row op mixed with a column op that cuts through a table
    assert_rejected_untouched(&recon_fixture, "guard_row_plus_col.xls", |wb| {
        apply_structural_wb(wb, 0, &Structural::InsertRows { at: 10, n: 1 });
        apply_structural_wb(wb, 3, &Structural::InsertCols { at: 2, n: 1 });
    });

    // 6. Single Undo -> scalar edit -> Save succeeds cleanly via scalar path!
    {
        let p = dir.path().join("undo_single_then_save.xls");
        std::fs::copy(&inv_fixture, &p).unwrap();
        let orig_siblings = non_workbook_streams(&p);
        let (mut wb, _) = xlsx::load_diag(&p).unwrap();
        let mut stack = sheetcore::undo::UndoStack::default();

        let op = Structural::InsertRows { at: 10, n: 1 };
        let before = sheetcore::undo::snapshot_structure(&wb, 0, &op);
        apply_structural_wb(&mut wb, 0, &op);
        let after = before.capture_after(&wb);
        stack.push_structure("插入行", before, after, (0, 10, 0));
        assert_eq!(wb.biff8_row_ops.len(), 1);

        assert!(stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(wb.biff8_row_ops.is_empty(), "undo must restore biff8_row_ops");
        wb.sheets[0].set(5, 8, txt("撤销后标量保存成功"));
        let r = xlsx::save_atomic_with_receipt(&p, &wb)
            .expect("scalar save after undoing InsertRows must succeed");
        r.apply_to(&mut wb);
        assert_eq!(non_workbook_streams(&p), orig_siblings);
        let (reloaded, _) = xlsx::load_diag(&p).unwrap();
        assert_eq!(reloaded.sheets[0].value(5, 8), Value::Text("撤销后标量保存成功".into()));
        assert_eq!(
            reloaded.sheets[0]
                .get(42, 7)
                .and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=SUM(H5:H42)".to_owned())
        );
    }

    // 7. Partial Undo: InsertRows(10) -> InsertRows(15) -> Undo 2nd -> Save succeeds with net +1 row!
    {
        let p = dir.path().join("undo_partial_then_save.xls");
        std::fs::copy(&inv_fixture, &p).unwrap();
        let orig_siblings = non_workbook_streams(&p);
        let (mut wb, _) = xlsx::load_diag(&p).unwrap();
        let mut stack = sheetcore::undo::UndoStack::default();

        let op1 = Structural::InsertRows { at: 10, n: 1 };
        let b1 = sheetcore::undo::snapshot_structure(&wb, 0, &op1);
        apply_structural_wb(&mut wb, 0, &op1);
        let a1 = b1.capture_after(&wb);
        stack.push_structure("插入行1", b1, a1, (0, 10, 0));

        let op2 = Structural::InsertRows { at: 15, n: 1 };
        let b2 = sheetcore::undo::snapshot_structure(&wb, 0, &op2);
        apply_structural_wb(&mut wb, 0, &op2);
        let a2 = b2.capture_after(&wb);
        stack.push_structure("插入行2", b2, a2, (0, 15, 0));
        assert_eq!(wb.biff8_row_ops.len(), 2);

        // Undo only op2 -> biff8_row_ops drops back to [op1]
        assert!(stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.biff8_row_ops.len(), 1);
        wb.sheets[0].set(10, 0, txt("INV-PARTIAL-UNDO"));
        recalc_all_force(&mut wb);
        let r = xlsx::save_atomic_with_receipt(&p, &wb)
            .expect("partial undo followed by structural save must succeed");
        r.apply_to(&mut wb);
        assert_eq!(non_workbook_streams(&p), orig_siblings);

        let (reloaded, _) = xlsx::load_diag(&p).unwrap();
        assert_eq!(reloaded.sheets[0].value(10, 0), Value::Text("INV-PARTIAL-UNDO".into()));
        assert_eq!(
            reloaded.sheets[0]
                .get(43, 7)
                .and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=SUM(H5:H43)".to_owned())
        );
    }
}

#[test]
fn m4_1_p1_1a_async_save_receipt_preserves_post_snapshot_row_ops() {
    assert!(!sheetcore::office_compat::enabled());
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
    let dir = tempfile::tempdir().unwrap();

    // Variant 1: snapshot already has InsertRows(10, 1); while Save #1 is in flight, live `wb`
    // gets a post-snapshot InsertRows(15, 2). Adopting r1 must drain ONLY the committed prefix
    // and retain post-snapshot dirty flags so Save #2 succeeds cleanly.
    {
        let work = dir.path().join("async_structural_then_structural.xls");
        std::fs::copy(&fixture, &work).unwrap();
        let orig_siblings = non_workbook_streams(&work);

        let (mut wb, _diag) = xlsx::load_diag(&work).unwrap();
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 10, n: 1 });
        wb.sheets[0].set(10, 0, txt("INV-SNAP-1"));
        wb.sheets[0].set(10, 4, num(100.0));
        recalc_all_force(&mut wb);

        // Background save captures `snap`
        let snap = wb.clone();
        wb.dirty = false;

        // Post-snapshot edit on live `wb` while Save #1 is running
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 15, n: 2 });
        wb.sheets[0].set(15, 0, txt("INV-POST-2"));
        wb.sheets[0].set(15, 4, num(250.0));
        wb.dirty = true;
        recalc_all_force(&mut wb);

        // Save #1 finishes from `snap` and applies receipt to live `wb`
        let r1 = xlsx::save_atomic_with_receipt(&work, &snap)
            .expect("Save #1 from snapshot must succeed");
        r1.apply_to(&mut wb);

        assert_eq!(
            wb.biff8_row_ops,
            vec![BiffRowOp::InsertRows {
                sheet_idx: 0,
                at: 15,
                count: 2
            }],
            "r1.apply_to must drain only committed prefix and preserve post-snapshot row ops"
        );
        assert!(wb.dirty, "post-snapshot row ops must keep wb.dirty = true");
        assert!(
            wb.sheets[0].page_dirty && wb.sheets[0].freeze_dirty && wb.sheets[0].layout_dirty,
            "post-snapshot structural dirty flags must not be wiped by r1.apply_to (page={}, freeze={}, layout={})",
            wb.sheets[0].page_dirty,
            wb.sheets[0].freeze_dirty,
            wb.sheets[0].layout_dirty
        );

        // Save #2 commits the remaining post-snapshot InsertRows cleanly!
        let r2 = xlsx::save_atomic_with_receipt(&work, &wb)
            .expect("Save #2 after post-snapshot InsertRows must succeed cleanly");
        r2.apply_to(&mut wb);
        assert!(wb.biff8_row_ops.is_empty());
        assert_eq!(non_workbook_streams(&work), orig_siblings);

        let (reloaded, _) = xlsx::load_diag(&work).unwrap();
        assert_eq!(reloaded.sheets[0].value(10, 0), Value::Text("INV-SNAP-1".into()));
        assert_eq!(reloaded.sheets[0].value(15, 0), Value::Text("INV-POST-2".into()));
        // Original total row 42 shifted by +1 +2 = 45
        assert_eq!(
            reloaded.sheets[0]
                .get(45, 7)
                .and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=SUM(H5:H45)".to_owned())
        );
    }

    // Variant 2: snapshot is a pure scalar edit (`biff8_row_ops == []`); post-snapshot live `wb`
    // gets InsertRows(12, 1) -> r1.apply_to preserves it -> Save #2 succeeds!
    {
        let work = dir.path().join("async_scalar_then_structural.xls");
        std::fs::copy(&fixture, &work).unwrap();
        let orig_siblings = non_workbook_streams(&work);

        let (mut wb, _diag) = xlsx::load_diag(&work).unwrap();
        wb.sheets[0].set(5, 8, txt("异步标量快照"));
        let snap = wb.clone();
        wb.dirty = false;

        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 12, n: 1 });
        wb.sheets[0].set(12, 0, txt("INV-AFTER-SCALAR"));
        wb.dirty = true;
        recalc_all_force(&mut wb);

        let r1 = xlsx::save_atomic_with_receipt(&work, &snap).unwrap();
        r1.apply_to(&mut wb);
        assert_eq!(
            wb.biff8_row_ops,
            vec![BiffRowOp::InsertRows {
                sheet_idx: 0,
                at: 12,
                count: 1
            }]
        );
        assert!(wb.dirty);

        let r2 = xlsx::save_atomic_with_receipt(&work, &wb)
            .expect("Save #2 after scalar snapshot + post-snapshot InsertRows must succeed");
        r2.apply_to(&mut wb);
        assert!(wb.biff8_row_ops.is_empty());
        assert_eq!(non_workbook_streams(&work), orig_siblings);

        let (reloaded, _) = xlsx::load_diag(&work).unwrap();
        assert_eq!(reloaded.sheets[0].value(5, 8), Value::Text("异步标量快照".into()));
        assert_eq!(reloaded.sheets[0].value(12, 0), Value::Text("INV-AFTER-SCALAR".into()));
        assert_eq!(
            reloaded.sheets[0]
                .get(43, 7)
                .and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=SUM(H5:H43)".to_owned())
        );
    }

    // Variant 3: wps_recon_attendance.xls — verifies `cf_dirty`, `dv_dirty`, `filter_dirty`,
    // `tables_dirty` AND `E5`/`E6` `¥#,##0.00` style preservation across post-snapshot row ops!
    {
        let recon_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/xls-m0/wps_recon_attendance.xls");
        let work = dir.path().join("async_recon_cf_dv_table.xls");
        std::fs::copy(&recon_fixture, &work).unwrap();
        let orig_siblings = non_workbook_streams(&work);

        let (mut wb, _diag) = xlsx::load_diag(&work).unwrap();
        let orig_e4_fmt = wb.styles.get(wb.sheets[3].style_of(3, 4)).format.clone();
        apply_structural_wb(&mut wb, 3, &Structural::InsertRows { at: 4, n: 1 });
        wb.sheets[3].set(4, 2, num(500.0));
        wb.sheets[3].set(4, 3, num(100.0));
        recalc_all_force(&mut wb);
        let snap = wb.clone();
        wb.dirty = false;

        // Post-snapshot ops on Sheet 0 (CF/DV/AutoFilter) and Sheet 3 (Table)
        apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 10, n: 1 });
        apply_structural_wb(&mut wb, 3, &Structural::InsertRows { at: 5, n: 1 });
        wb.sheets[3].set(5, 2, num(800.0));
        wb.sheets[3].set(5, 3, num(200.0));
        wb.dirty = true;
        recalc_all_force(&mut wb);

        let r1 = xlsx::save_atomic_with_receipt(&work, &snap).unwrap();
        r1.apply_to(&mut wb);
        assert_eq!(
            wb.biff8_row_ops,
            vec![
                BiffRowOp::InsertRows {
                    sheet_idx: 0,
                    at: 10,
                    count: 1
                },
                BiffRowOp::InsertRows {
                    sheet_idx: 3,
                    at: 5,
                    count: 1
                },
            ]
        );
        assert!(wb.dirty);
        assert!(
            wb.sheets[0].cf_dirty
                && wb.sheets[0].dv_dirty
                && wb.sheets[0].filter_dirty
                && wb.sheets[3].tables_dirty,
            "post-snapshot cf/dv/filter/tables dirty flags must survive r1.apply_to"
        );

        let r2 = xlsx::save_atomic_with_receipt(&work, &wb)
            .expect("Save #2 after multi-sheet post-snapshot ops must succeed");
        r2.apply_to(&mut wb);
        assert!(wb.biff8_row_ops.is_empty());
        assert_eq!(non_workbook_streams(&work), orig_siblings);

        let (reloaded, _) = xlsx::load_diag(&work).unwrap();
        assert_eq!(reloaded.sheets[3].tables[0].range, (0, 0, 10, 4));
        assert_eq!(reloaded.styles.get(reloaded.sheets[3].style_of(4, 4)).format, orig_e4_fmt);
        assert_eq!(reloaded.styles.get(reloaded.sheets[3].style_of(5, 4)).format, orig_e4_fmt);
    }
}

#[test]
fn m4_1_p1_1b_insert_save_undo_save_redo_save_and_style_preservation() {
    assert!(!sheetcore::office_compat::enabled());
    let inv_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
    let recon_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/xls-m0/wps_recon_attendance.xls");
    let dir = tempfile::tempdir().unwrap();

    // 1. wps_invoice_ledger.xls (with PivotTable `pivot_shifts`, formulas, CF, DV, NOTE):
    //    InsertRows(10, 2) -> Save #1 -> Undo -> Save #2 -> Redo -> Save #3 -> Undo+Redo -> Save #4
    {
        let work = dir.path().join("p1_1b_invoice.xls");
        std::fs::copy(&inv_fixture, &work).unwrap();
        let orig_siblings = non_workbook_streams(&work);
        let (mut wb, _) = xlsx::load_diag(&work).unwrap();
        let mut stack = sheetcore::undo::UndoStack::default();

        let op = Structural::InsertRows { at: 10, n: 2 };
        let before = sheetcore::undo::snapshot_structure(&wb, 0, &op);
        apply_structural_wb(&mut wb, 0, &op);
        let after = before.capture_after(&wb);
        stack.push_structure("插入行", before, after, (0, 10, 0));
        recalc_all_force(&mut wb);

        // Save #1: +2 rows persisted
        let r1 = xlsx::save_atomic_with_receipt(&work, &wb)
            .expect("Save #1 (InsertRows) must succeed");
        r1.apply_to(&mut wb);
        assert!(wb.biff8_row_ops.is_empty());
        assert!(wb.pivot_shifts.is_empty());
        let (re1, _) = xlsx::load_diag(&work).unwrap();
        assert_eq!(
            re1.sheets[0]
                .get(44, 7)
                .and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=SUM(H5:H44)".to_owned())
        );

        // Undo AFTER Save #1 -> must push inverse DeleteRows(10, 2)
        assert!(
            stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some(),
            "Undo after Save #1 must succeed"
        );
        assert_eq!(
            wb.biff8_row_ops,
            vec![BiffRowOp::DeleteRows {
                sheet_idx: 0,
                at: 10,
                count: 2
            }]
        );
        recalc_all_force(&mut wb);

        // Save #2: Undo persisted (restored to original 42-row total formula!)
        let r2 = xlsx::save_atomic_with_receipt(&work, &wb)
            .expect("Save #2 (Undo -> DeleteRows) must succeed");
        r2.apply_to(&mut wb);
        assert!(wb.biff8_row_ops.is_empty());
        assert!(wb.pivot_shifts.is_empty());
        assert_eq!(non_workbook_streams(&work), orig_siblings);
        let (re2, _) = xlsx::load_diag(&work).unwrap();
        assert_eq!(
            re2.sheets[0]
                .get(42, 7)
                .and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=SUM(H5:H42)".to_owned())
        );

        // Redo AFTER Save #2 -> must push InsertRows(10, 2)
        assert!(
            stack.redo_workbook(&mut wb, |_, _, _, _| true).is_some(),
            "Redo after Save #2 must succeed"
        );
        assert_eq!(
            wb.biff8_row_ops,
            vec![BiffRowOp::InsertRows {
                sheet_idx: 0,
                at: 10,
                count: 2
            }]
        );
        recalc_all_force(&mut wb);

        // Save #3: Redo persisted (+2 rows again!)
        let r3 = xlsx::save_atomic_with_receipt(&work, &wb)
            .expect("Save #3 (Redo -> InsertRows) must succeed");
        r3.apply_to(&mut wb);
        assert!(wb.biff8_row_ops.is_empty());
        assert_eq!(non_workbook_streams(&work), orig_siblings);
        let (re3, _) = xlsx::load_diag(&work).unwrap();
        assert_eq!(
            re3.sheets[0]
                .get(44, 7)
                .and_then(|c| c.formula.as_deref().map(str::to_owned)),
            Some("=SUM(H5:H44)".to_owned())
        );

        // Undo then Redo WITHOUT saving in between -> cancels back to empty journal -> Save #4!
        assert!(stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert_eq!(wb.biff8_row_ops.len(), 1);
        assert!(stack.redo_workbook(&mut wb, |_, _, _, _| true).is_some());
        assert!(
            wb.biff8_row_ops.is_empty(),
            "Undo followed by Redo without intervening save must collapse biff8_row_ops"
        );
        assert!(wb.pivot_shifts.is_empty());
        wb.sheets[0].set(5, 8, txt("撤销重做归零后再存"));
        let r4 = xlsx::save_atomic_with_receipt(&work, &wb)
            .expect("Save #4 (scalar after Undo+Redo collapse) must succeed");
        r4.apply_to(&mut wb);
        let (re4, _) = xlsx::load_diag(&work).unwrap();
        assert_eq!(re4.sheets[0].value(5, 8), Value::Text("撤销重做归零后再存".into()));
    }

    // 2. wps_recon_attendance.xls Sheet 3 (`合同超级表` with E5 `¥#,##0.00` style):
    //    InsertRows(4, 1) -> Save #1 -> Undo -> Save #2 -> Redo -> Save #3
    {
        let work = dir.path().join("p1_1b_recon_table.xls");
        std::fs::copy(&recon_fixture, &work).unwrap();
        let orig_siblings = non_workbook_streams(&work);
        let (mut wb, _) = xlsx::load_diag(&work).unwrap();
        let mut stack = sheetcore::undo::UndoStack::default();

        let orig_e4_fmt = wb.styles.get(wb.sheets[3].style_of(3, 4)).format.clone();
        let op = Structural::InsertRows { at: 4, n: 1 };
        let before = sheetcore::undo::snapshot_structure(&wb, 3, &op);
        apply_structural_wb(&mut wb, 3, &op);
        let after = before.capture_after(&wb);
        stack.push_structure("合同表插行", before, after, (3, 4, 0));
        recalc_all_force(&mut wb);

        let r1 = xlsx::save_atomic_with_receipt(&work, &wb).expect("Table Save #1");
        r1.apply_to(&mut wb);
        assert_eq!(wb.styles.get(wb.sheets[3].style_of(4, 4)).format, orig_e4_fmt);

        // Undo works cleanly because P1-2 preserved live E5 style matching `after`!
        assert!(
            stack.undo_workbook(&mut wb, |_, _, _, _| true).is_some(),
            "Table Undo after Save #1 must succeed"
        );
        recalc_all_force(&mut wb);
        let r2 = xlsx::save_atomic_with_receipt(&work, &wb).expect("Table Save #2 (Undo)");
        r2.apply_to(&mut wb);
        let (re2, _) = xlsx::load_diag(&work).unwrap();
        assert_eq!(re2.sheets[3].tables[0].range, (0, 0, 8, 4));

        assert!(
            stack.redo_workbook(&mut wb, |_, _, _, _| true).is_some(),
            "Table Redo after Save #2 must succeed"
        );
        recalc_all_force(&mut wb);
        let r3 = xlsx::save_atomic_with_receipt(&work, &wb).expect("Table Save #3 (Redo)");
        r3.apply_to(&mut wb);
        assert_eq!(non_workbook_streams(&work), orig_siblings);
        let (re3, _) = xlsx::load_diag(&work).unwrap();
        assert_eq!(re3.sheets[3].tables[0].range, (0, 0, 9, 4));
        assert_eq!(
            re3.styles.get(re3.sheets[3].style_of(4, 4)).format,
            orig_e4_fmt,
            "Redo Save #3 must still preserve E5 currency format"
        );
    }
}
