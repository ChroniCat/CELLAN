#![cfg(test)]
use crate::formula::recalc_all_force as full;
use crate::{
    Cell, Value, Workbook as Book,
    cf::{CfBlock, CfKind, CfOp, CfRule, Dxf},
    style::CellStyle,
    xlsx,
};
use std::{
    fs::{self, File},
    io::Write,
    path::Path,
};
fn num(n: f64) -> Cell {
    Cell {
        value: Value::Number(n),
        formula: None,
    }
}
fn rec(stream: &mut Vec<u8>, id: u16, data: &[u8]) {
    if id < 128 {
        stream.push(id as u8)
    } else {
        stream.extend([(id as u8 & 127) | 128, (id >> 7) as u8]);
    }
    let mut n = data.len();
    while n > 127 {
        stream.push(n as u8 | 128);
        n >>= 7;
    }
    stream.push(n as u8);
    stream.extend_from_slice(data);
}
fn wide(s: &str) -> Vec<u8> {
    let mut v = (s.encode_utf16().count() as u32).to_le_bytes().to_vec();
    for x in s.encode_utf16() {
        v.extend(x.to_le_bytes());
    }
    v
}
fn package(p: &Path, xf0: u16, pane: bool, displayed: bool, extra: bool) {
    let mut book = vec![];
    rec(&mut book, 0x83, &[]);
    rec(&mut book, 0x8f, &[]);
    let mut b = vec![0; 4];
    b.extend(1u32.to_le_bytes());
    b.extend(wide("rId1"));
    b.extend(wide("North"));
    rec(&mut book, 0x9c, &b);
    rec(&mut book, 0x90, &[]);
    let mut calc = [0u8; 26];
    calc[..4].copy_from_slice(&190000u32.to_le_bytes());
    calc[4] = 1;
    calc[8] = 100;
    calc[12..20].copy_from_slice(&0.001f64.to_le_bytes());
    if !displayed {
        calc[24] = 8;
    }
    rec(&mut book, 0x9d, &calc);
    rec(&mut book, 0x84, &[]);
    let mut styles = vec![];
    rec(&mut styles, 0x116, &[]);
    rec(&mut styles, 0x269, &4u32.to_le_bytes());
    for id in [xf0, 10, 2, 0] {
        let mut xf = [0; 16];
        xf[2..4].copy_from_slice(&id.to_le_bytes());
        xf[12] = 16;
        xf[13] = 16;
        xf[14] = 1;
        rec(&mut styles, 0x2f, &xf);
    }
    rec(&mut styles, 0x26a, &[]);
    rec(&mut styles, 0x117, &[]);
    let mut sh = vec![];
    rec(&mut sh, 0x81, &[]);
    rec(&mut sh, 0x85, &[]);
    rec(&mut sh, 0x89, &[0; 30]);
    if pane {
        let mut pn = vec![];
        pn.extend(1f64.to_le_bytes());
        pn.extend(2f64.to_le_bytes());
        pn.extend(49u32.to_le_bytes());
        pn.extend(2u32.to_le_bytes());
        pn.extend(0u32.to_le_bytes());
        pn.push(1);
        rec(&mut sh, 0x97, &pn);
        let mut sel = [0; 16];
        sel[4] = 54;
        sel[8] = 3;
        rec(&mut sh, 0x98, &sel);
    }
    rec(&mut sh, 0x8a, &[]);
    rec(&mut sh, 0x86, &[]);
    rec(&mut sh, 0x186, &[]);
    let mut col = vec![];
    for n in [1u32, 1, 12 * 256, 1] {
        col.extend(n.to_le_bytes())
    }
    col.extend([0; 2]);
    rec(&mut sh, 0x3c, &col);
    rec(&mut sh, 0x187, &[]);
    rec(&mut sh, 0x91, &[]);
    for row in 0..2u32 {
        let mut hdr = [0; 17];
        hdr[..4].copy_from_slice(&row.to_le_bytes());
        hdr[8..10].copy_from_slice(&300u16.to_le_bytes());
        rec(&mut sh, 0, &hdr);
        for (c, xf, v) in [
            (0u32, 0u32, 0.25f64),
            (1, if row == 0 { 0 } else { 3 }, 2.),
            (2, 1, 0.25),
            (3, 2, if extra { 1.2345 } else { 1.23 }),
            (4, 3, 1.),
        ] {
            let mut data = vec![];
            data.extend(c.to_le_bytes());
            data.extend(xf.to_le_bytes());
            data.extend(v.to_le_bytes());
            rec(&mut sh, 5, &data);
        }
    }
    rec(&mut sh, 0x92, &[]);
    rec(&mut sh, 0x82, &[]);
    let types = r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/xl/workbook.bin" ContentType="application/vnd.ms-excel.sheet.binary.macroEnabled.main"/><Override PartName="/xl/styles.bin" ContentType="application/vnd.ms-excel.styles"/><Override PartName="/xl/worksheets/sheet1.bin" ContentType="application/vnd.ms-excel.worksheet"/></Types>"#;
    let root = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.bin"/></Relationships>"#;
    let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.bin"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.bin"/></Relationships>"#;
    let mut zip = zip::ZipWriter::new(File::create(p).unwrap());
    for (name, data) in [
        ("[Content_Types].xml", types.as_bytes()),
        ("_rels/.rels", root.as_bytes()),
        ("xl/_rels/workbook.bin.rels", rels.as_bytes()),
        ("xl/workbook.bin", &book),
        ("xl/styles.bin", &styles),
        ("xl/worksheets/sheet1.bin", &sh),
    ] {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap();
}

#[test]
fn m5p2a_241_binary_panes_keep_split_and_scrolled_origin() {
    let d = tempfile::tempdir().unwrap();
    for pane in [false, true] {
        let p = d.path().join("book.xlsb");
        package(&p, 0, pane, false, false);
        let mut w = xlsx::load(&p).unwrap();
        for ext in ["xlsb", "xlsx"] {
            let dest = d.path().join(format!("book.{ext}"));
            w.sheet_mut(0).set(0, 4, num(7.));
            xlsx::save_atomic(&dest, &w).unwrap();
            w = xlsx::load(&dest).unwrap();
            assert_eq!(w.sheet(0).value(0, 4), Value::Number(7.));
            assert_eq!(w.sheet(0).freeze, pane.then_some((2, 1)));
            if pane {
                assert_eq!(w.sheet(0).open_top_left, Some((49, 2)));
            }
        }
    }
}

#[test]
fn m5p2a_239_binary_precision_and_rounded_amount_saved_together() {
    let d = tempfile::tempdir().unwrap();
    for (old, new, edit) in [
        (false, false, false),
        (false, true, true),
        (false, true, false),
        (true, false, true),
    ] {
        let p = d.path().join("pad.xlsb");
        package(&p, 0, false, old, true);
        let mut w = xlsx::load(&p).unwrap();
        assert_eq!(w.precision_as_displayed, old);
        let original = w.sheet(0).value(0, 3);
        w.precision_as_displayed = new;
        if edit {
            w.sheet_mut(0).set(0, 4, num(7.));
        }
        w.dirty = true;
        xlsx::save_atomic(&p, &w).unwrap();
        let r = xlsx::load(&p).unwrap();
        assert_eq!(
            r.precision_as_displayed,
            new,
            "D1 {:?} before {:?} changed {edit}",
            r.sheet(0).value(0, 3),
            original
        );
        assert_eq!(
            r.sheet(0).value(0, 3),
            if new { Value::Number(1.23) } else { original }
        );
        assert_eq!(
            r.sheet(0).value(0, 4),
            Value::Number(if edit { 7. } else { 1. })
        );
    }
}
fn tabs(w: &Book) -> Vec<bool> {
    [(0, 0, 2, 1), (0, 3, 2, 4)]
        .into_iter()
        .map(|r| w.sheet(0).filter_for_range(r).is_some())
        .collect()
}
#[test]
fn m5p2a_235_table_filter_arrows_without_criteria_survive() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    for mode in ["first", "legacy", "none"] {
        let mut w = Book::new_blank();
        let s = w.sheet_mut(0);
        for (col, name) in [(0, "NorthData"), (3, "SouthData")] {
            for (off, head) in [(0, "Item"), (1, "Amount")] {
                s.set(
                    0,
                    col + off,
                    Cell {
                        value: Value::text(head),
                        formula: None,
                    },
                );
                s.set(1, col + off, num(11. + off as f64));
                s.set(2, col + off, num(21. + off as f64));
            }
            let f = crate::sort_filter::Filter::new(0, col, 2, col + 1);
            if mode == "legacy" && col == 0 {
                s.filter = Some(f.clone());
            }
            s.tables.push(crate::table::Table {
                name: name.into(),
                display: name.into(),
                range: (0, col, 2, col + 1),
                columns: vec!["Item".into(), "Amount".into()],
                column_ids: vec![1, 2],
                filter: (mode == "first" && col == 0).then_some(Box::new(f)),
                ..Default::default()
            });
        }

        // 向导新表默认加箭头，显式开关与实际筛选事务同样标记 filter_dirty。
        w.sheet_mut(0).filter_dirty = true;
        for ext in ["xls", "xlsx"] {
            let p = d.join(format!("table-{mode}.{ext}"));
            xlsx::save_atomic(&p, &w).unwrap();
            let mut book = xlsx::load(&p).unwrap();
            assert_eq!(tabs(&book), vec![mode != "none", false], "{mode} {ext}");
            if ext == "xls" {
                let path = d.join("converted.xlsx");
                xlsx::save_atomic(&path, &book).unwrap();
                assert_eq!(
                    tabs(&xlsx::load(&path).unwrap()),
                    tabs(&book),
                    "XLS -> XLSX {mode}"
                );
            }
            if mode == "none" {
                for i in [0, 1, 0, 1] {
                    let t = &mut book.sheet_mut(0).tables[i];
                    let (r, c, r2, c2) = t.range;
                    t.filter = t
                        .filter
                        .is_none()
                        .then(|| Box::new(crate::sort_filter::Filter::new(r, c, r2, c2)));
                    book.sheet_mut(0).filter_dirty = true;
                    let expected = tabs(&book);
                    xlsx::save_atomic(&p, &book).unwrap();
                    book = xlsx::load(&p).unwrap();
                    assert_eq!(tabs(&book), expected);
                }
            }
        }
    }
}
#[test]
fn m5p2a_209_palette_budget_includes_conditional_formats() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    for (n, ordinary) in [
        (0, false),
        (8, false),
        (40, false),
        (55, false),
        (56, false),
        (60, false),
        (60, true),
    ] {
        let mut w = Book::new_blank();
        let orange = [255, 117, 11];
        let sid = w.styles.intern(CellStyle {
            fill: Some(orange),
            ..Default::default()
        });
        w.sheet_mut(0).set(0, 0, num(7.));
        w.sheet_mut(0).set_style(0, 0, sid);
        for i in 0..n {
            let rgb = [10 + i as u8, 55, 87];
            w.sheet_mut(0).set(i, 1, num(1.));
            if ordinary {
                let id = w.styles.intern(CellStyle {
                    fill: Some(rgb),
                    ..Default::default()
                });
                w.sheet_mut(0).set_style(i, 1, id);
            } else {
                let s = w.sheet_mut(0);
                s.cf.dxfs.push(Dxf {
                    fill: Some(rgb),
                    ..Default::default()
                });
                s.cf.blocks.push(CfBlock {
                    ranges: vec![(i, 1, i, 1)],
                    rules: vec![CfRule {
                        priority: i + 1,
                        stop: false,
                        kind: CfKind::CellIs {
                            op: CfOp::Greater,
                            a: "0".into(),
                            b: String::new(),
                            dxf: i as usize,
                        },
                    }],
                    pivot: false,
                });
                s.cf_dirty = true;
            }
        }

        let warns = crate::xls_write::compatibility_warnings(&w);
        let approx = warns.iter().any(|msg| msg.contains("调色板"));
        if n < 10 {
            assert!(!approx);
        } else if n >= 56 {
            assert!(approx, "{n} ordinary {ordinary}");
        }
        let p = d.join("colour.xls");
        xlsx::save_atomic(&p, &w).unwrap();
        let book = xlsx::load(&p).unwrap();
        let fill = book.styles.get(book.sheet(0).style_of(0, 0)).fill;
        assert!(
            approx || fill == Some(orange),
            "{n} colours changed {fill:?} without warning"
        );
    }
}
#[test]
fn m5p2a_203_default_and_override_column_widths_roundtrip() {
    let d = tempfile::tempdir().unwrap();
    let mut w = Book::new_blank();
    let s = w.sheet_mut(0);
    s.set(0, 0, num(1.));
    s.cols.set_default(142.);
    s.cols.set(1, 160.);
    for name in ["width.xls", "width2.xls"] {
        let p = d.path().join(name);
        xlsx::save_atomic(&p, &w).unwrap();
        w = xlsx::load(&p).unwrap();
        let s = w.sheet(0);
        for (col, width) in [(0, 142.), (1, 160.), (2, 142.), (255, 142.)] {
            assert!(
                (s.cols.size(col) - width).abs() < 1.5,
                "{col} {}",
                s.cols.size(col)
            );
        }
    }
}
mod shared_strings {
    use super::*;
    fn rec12(dst: &mut Vec<u8>, kind: u16, v: &[u8]) {
        assert!(kind <= 160 && v.len() < 128);
        if kind < 128 {
            dst.push(kind as u8);
        } else {
            dst.extend([(kind as u8 & 127) | 128, (kind >> 7) as u8]);
        }
        dst.push(v.len() as u8);
        dst.extend(v);
    }
    fn wide(dst: &mut Vec<u8>, s: &str) {
        dst.extend((s.encode_utf16().count() as u32).to_le_bytes());
        for x in s.encode_utf16() {
            dst.extend(x.to_le_bytes());
        }
    }
    fn make_binary(p: &Path, mode: &str) {
        let mut book = vec![];
        let mut bund = vec![0; 4];
        bund.extend(1u32.to_le_bytes());
        wide(&mut bund, "rId1");
        wide(&mut bund, "Ledger");
        rec12(&mut book, 0x83, &[]);
        rec12(&mut book, 0x8f, &[]);
        rec12(&mut book, 0x9c, &bund);
        rec12(&mut book, 0x90, &[]);
        rec12(&mut book, 0x84, &[]);
        let mut sst = vec![];
        let mut item = vec![0];
        wide(&mut item, "East");
        rec12(&mut sst, 0x9f, &[1, 0, 0, 0, 1, 0, 0, 0]);
        rec12(&mut sst, 0x13, &item);
        rec12(&mut sst, 0xa0, &[]);
        let mut data = vec![];
        rec12(&mut data, 0x81, &[]);
        rec12(&mut data, 0x91, &[]);
        rec12(&mut data, 0, &[0; 17]);
        let mut label = vec![0; 8];
        if mode == "inline" {
            wide(&mut label, "East");
            rec12(&mut data, 6, &label);
        } else {
            label.extend(u32::from(mode == "unresolved").to_le_bytes());
            rec12(&mut data, 7, &label);
        }
        let mut amount = vec![1, 0, 0, 0, 0, 0, 0, 0];
        amount.extend(375f64.to_le_bytes());
        rec12(&mut data, 5, &amount);
        rec12(&mut data, 0x92, &[]);
        rec12(&mut data, 0x82, &[]);
        let types = r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/xl/workbook.bin" ContentType="application/vnd.ms-excel.sheet.binary.macroEnabled.main"/><Override PartName="/xl/worksheets/sheet1.bin" ContentType="application/vnd.ms-excel.worksheet"/></Types>"#;
        let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.bin"/></Relationships>"#;
        let root = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.bin"/></Relationships>"#;
        let links = if mode == "inline" {
            rels.to_owned()
        } else {
            rels.replace("</Relationships>",r#"<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.bin"/></Relationships>"#)
        };
        let table = matches!(mode, "full" | "unresolved");
        let ct = if table {
            types.replace("</Types>",r#"<Override PartName="/xl/sharedStrings.bin" ContentType="application/vnd.ms-excel.sharedStrings"/></Types>"#)
        } else {
            types.to_owned()
        };
        let mut z = zip::ZipWriter::new(fs::File::create_new(p).unwrap());
        let mut file = |k: &str, bytes: &[u8]| {
            z.start_file(k, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(bytes).unwrap();
        };
        file("[Content_Types].xml", ct.as_bytes());
        file("_rels/.rels", root.as_bytes());
        file("xl/_rels/workbook.bin.rels", links.as_bytes());
        file("xl/workbook.bin", &book);
        file("xl/worksheets/sheet1.bin", &data);
        if table {
            file("xl/sharedStrings.bin", &sst);
        }
        z.finish().unwrap();
    }

    #[test]
    fn m5p2a_240_binary_missing_label_blocks_silent_rewrite() {
        let d = tempfile::tempdir().unwrap();
        for mode in ["full", "inline", "absent", "unresolved"] {
            let p = d.path().join(format!("{mode}.xlsb"));
            make_binary(&p, mode);
            let res = xlsx::load_diag(&p);
            if matches!(mode, "absent" | "unresolved") {
                let err = res
                    .err()
                    .expect("unresolved SST was silently accepted")
                    .to_string();
                assert!(
                    err.contains("A1") && err.contains("Ledger") && err.contains("共享字符串"),
                    "{err}"
                );
            } else {
                let (mut w, _) = res.unwrap();
                assert_eq!(w.sheet(0).value(0, 0), Value::text("East"));
                w.sheet_mut(0).set(
                    0,
                    2,
                    Cell {
                        value: Value::Empty,
                        formula: Some("=IF(A1=\"East\",B1,0)".into()),
                    },
                );
                full(&mut w);
                let dest = d.path().join("label.xlsx");
                xlsx::save_atomic(&dest, &w).unwrap();
                let mut re = xlsx::load(&dest).unwrap();
                full(&mut re);
                assert_eq!(re.sheet(0).value(0, 2), Value::Number(375.));
            }
        }
    }
}

#[test]
fn m5p2a_279_invalid_supbook_never_rebinds_to_local_sheet() {
    let temp = tempfile::tempdir().unwrap();
    let d = temp.path();
    use crate::xls_formula::{
        DecodeContext, DecodeScratch, DecodedExternSheet as X, DecodedSupBook as S,
    };
    let ctx = DecodeContext {
        sheets: vec!["Local".into()],
        supbooks: vec![
            S::SelfBook,
            S::External {
                file: "Costs.xls".into(),
                sheets: vec!["East".into()],
            },
            S::Unknown,
        ],
        extern_sheets: vec![
            X {
                supbook: 0,
                first_sheet: 0,
                last_sheet: 0,
            },
            X {
                supbook: 1,
                first_sheet: 0,
                last_sheet: 0,
            },
            X {
                supbook: 2,
                first_sheet: 0,
                last_sheet: 0,
            },
            X {
                supbook: 3,
                first_sheet: 0,
                last_sheet: 0,
            },
            X {
                supbook: 3,
                first_sheet: 1,
                last_sheet: 1,
            },
        ],
        ..Default::default()
    };
    for (key, i) in [
        ("self", 0u8),
        ("ext", 1),
        ("unknown", 2),
        ("absent", 3),
        ("absent_no_local", 4),
        ("no_xti", 5),
    ] {
        let mut scratch = DecodeScratch::new();
        let r = ctx
            .decode_rgce(&[0x3a, i, 0, 0, 0, 0, 0], &[], (0, 1), None, &mut scratch)
            .unwrap();
        let a = ctx
            .decode_rgce(
                &[0x3b, i, 0, 0, 0, 1, 0, 0, 0, 0, 0],
                &[],
                (0, 2),
                None,
                &mut scratch,
            )
            .unwrap();
        let mut w = Book::new_blank();
        w.sheet_mut(0).name = "Local".into();
        let mut l = crate::xlinks::ExternalBook {
            index: 1,
            target: "Costs.xls".into(),
            sheets: vec!["East".into()],
            refreshed: true,
            ..Default::default()
        };
        l.cache.insert((0, 0, 0), Value::Number(13.));
        l.cache.insert((0, 1, 0), Value::Number(14.));
        w.links.push(l);
        let sh = w.sheet_mut(0);
        let add = |n| Cell {
            formula: None,
            value: Value::Number(n),
        };
        sh.set(0, 0, add(81.));
        sh.set(1, 0, add(12.));
        sh.set(
            0,
            1,
            Cell {
                formula: Some(r.clone().into()),
                value: Value::Number(13.),
            },
        );
        sh.set(
            0,
            2,
            Cell {
                formula: Some(format!("=SUM({})", a.trim_start_matches('=')).into()),
                value: Value::Number(27.),
            },
        );
        let vals = |w: &Book| (w.sheet(0).value(0, 1), w.sheet(0).value(0, 2));
        full(&mut w);
        let first = vals(&w);
        w.sheet_mut(0).set(0, 0, add(88.));
        full(&mut w);
        let out = d.join(format!("references_{key}.xlsx"));
        xlsx::save_atomic(&out, &w).unwrap();
        let disk = xlsx::load(&out).ok().map(|mut re| {
            full(&mut re);
            vals(&re)
        });

        let expected = match key {
            "self" => Some((Value::Number(88.), Value::Number(100.))),
            "ext" => Some((Value::Number(13.), Value::Number(27.))),
            _ => None,
        };
        if let Some(expected) = expected {
            assert_eq!(vals(&w), expected);
            assert_eq!(disk, Some(expected));
        } else {
            assert!(
                r.contains("#REF!") && a.contains("#REF!"),
                "{key} {r} {a} {first:?} {disk:?}"
            );
            assert!(matches!(disk, Some((Value::Error(_), Value::Error(_)))));
        }
    }
}

#[test]
fn m5p2a_235_single_table_filter_stays_bound_across_row_edits_and_excludes_totals() {
    use crate::sort_filter::Filter;
    use crate::structural::{Structural, apply_structural_wb};
    let dir = tempfile::tempdir().unwrap();
    for separate in [false, true] {
        let file = dir.path().join(format!("table-{separate}.xls"));
        let mut w = Book::new_blank();
        let sh = w.sheet_mut(0);
        for (c, header) in [(1, "Item"), (2, "Amount"), (5, "Region"), (6, "Rate")] {
            sh.set(
                1,
                c,
                Cell {
                    value: Value::text(header),
                    formula: None,
                },
            );
            for r in 2..=5 {
                sh.set(r, c, num((100 * r + c) as f64));
            }
        }
        sh.tables.push(crate::table::Table {
            name: "SalesData".into(),
            display: "SalesData".into(),
            range: (1, 1, 5, 2),
            totals_row: true,
            columns: vec!["Item".into(), "Amount".into()],
            column_ids: vec![1, 2],
            filter: Some(Box::new(Filter::new(1, 1, 4, 2))),
            ..Default::default()
        });
        if separate {
            sh.filter = Some(Filter::new(1, 5, 5, 6));
        }
        xlsx::save_atomic(&file, &w).unwrap();
        let mut live = xlsx::load(&file).unwrap();
        let check = |w: &Book, bottom: u32| {
            let sh = w.sheet(0);
            let table = &sh.tables[0];
            let range = (1, 1, bottom - 1, 2);
            assert_eq!(table.range, (1, 1, bottom, 2));
            assert_eq!(table.filter_range(), Some(range));
            assert_eq!(sh.filters().count(), 1 + usize::from(separate));
            assert_eq!(
                sh.filter.as_ref().map(|f| f.range),
                Some(if separate { (1, 5, bottom, 6) } else { range })
            );
            assert_eq!(
                table.filter.as_ref().map(|f| f.range),
                separate.then_some(range)
            );
            assert!(sh.filter_at(bottom, 1).is_none());
            assert_eq!(sh.filter_at(bottom - 1, 1).unwrap().range, range);
        };
        check(&live, 5);
        for (op, bottom) in [
            (Structural::InsertRows { at: 3, n: 1 }, 6),
            (Structural::DeleteRows { at: 3, n: 1 }, 5),
        ] {
            apply_structural_wb(&mut live, 0, &op);
            check(&live, bottom);
            xlsx::save_atomic(&file, &live).unwrap();
            live = xlsx::load(&file).unwrap();
            check(&live, bottom);
        }
        assert!(
            live.sheet_mut(0)
                .set_table_filter("SalesData", (1, 1, 4, 2), None)
        );
        xlsx::save_atomic(&file, &live).unwrap();
        let closed = xlsx::load(&file).unwrap();
        assert!(closed.sheet(0).filter_for_range((1, 1, 4, 2)).is_none());
        assert_eq!(closed.sheet(0).ordinary_filter().is_some(), separate);
    }
}

#[cfg(test)]
mod m5p2d_edits_242;
