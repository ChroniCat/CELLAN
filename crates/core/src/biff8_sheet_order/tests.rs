use super::*;
use crate::model::Cell;
use crate::sheet_ops::{delete_sheet, insert_sheet, move_sheet, rename_sheet};
use crate::xlsx::{load, save_atomic, save_atomic_with_receipt};

fn fixture(rel: &str) -> (tempfile::TempDir, std::path::PathBuf, Workbook) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("original.xls");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(rel),
        &path,
    )
    .unwrap();
    let wb = load(&path).unwrap();
    let digest = wb.biff8_source.unwrap();
    for (i, sh) in wb.sheets.iter().enumerate() {
        assert_eq!(sh.biff8_origin, Some((digest, i)));
    }
    (dir, path, wb)
}

fn save(path: &Path, wb: &mut Workbook) {
    save_atomic_with_receipt(path, wb).unwrap().apply_to(wb);
    let digest = wb.biff8_source.unwrap();
    for (i, sh) in wb.sheets.iter().enumerate() {
        assert_eq!(sh.biff8_origin, Some((digest, i)));
    }
}

fn workbook_data(path: &Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    cfb::open(path)
        .unwrap()
        .open_stream("/Workbook")
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}

#[test]
fn rename_move_and_delete_preserve_formulas_notes_and_rebind_on_receipt() {
    let (_dir, path, mut wb) = fixture("office-compat/metadata.xls");
    let original_notes = wb.sheet(0).notes.clone();
    assert!(rename_sheet(&mut wb, 0, "源数据"));
    wb.sheets[0].set(
        100,
        1,
        Cell {
            value: Value::Number(42.),
            formula: None,
        },
    );
    let mut report = Sheet::new("报表");
    report.set(
        0,
        0,
        Cell {
            value: Value::Number(42.),
            formula: Some("='源数据'!B101".into()),
        },
    );
    assert!(insert_sheet(&mut wb, 1, report));
    let mut scratch = Sheet::new("草稿");
    for (r, s) in ["private-draft-marker", "private-draft-marker"]
        .into_iter()
        .enumerate()
    {
        scratch.set(
            r as u32,
            0,
            Cell {
                value: Value::text(s),
                formula: None,
            },
        );
    }
    assert!(insert_sheet(&mut wb, 2, scratch));
    save(&path, &mut wb);
    let ids = wb.sheets.iter().map(|sh| sh.identity).collect::<Vec<_>>();
    assert!(rename_sheet(&mut wb, 0, "核对 '2026"));
    assert!(move_sheet(&mut wb, 0, 1));
    save(&path, &mut wb);
    assert_eq!(wb.sheet(0).identity, ids[1]);
    assert_eq!(wb.sheet(1).identity, ids[0]);
    let mut reopened = load(&path).unwrap();
    assert_eq!(reopened.sheet(1).name, "核对 '2026");
    assert_eq!(reopened.sheet(1).notes, original_notes);
    assert!(
        reopened
            .sheet(0)
            .formula_of(0, 0)
            .unwrap()
            .contains("核对 ''2026")
    );
    assert!(delete_sheet(&mut reopened, 2));
    save(&path, &mut reopened);
    let final_wb = load(&path).unwrap();
    assert_eq!(final_wb.sheets.len(), 2);
    assert_eq!(final_wb.sheet(1).notes, original_notes);
    assert_eq!(final_wb.sheet(0).value(0, 0), Value::Number(42.));
    assert_eq!(
        final_wb.sheet(0).formula_of(0, 0),
        reopened.sheet(0).formula_of(0, 0)
    );
    let data = workbook_data(&path);
    let marker = b"private-draft-marker";
    assert!(!data.windows(marker.len()).any(|s| s == marker));
    let wide: Vec<_> = marker.iter().flat_map(|&v| [v, 0]).collect();
    assert!(!data.windows(wide.len()).any(|s| s == wide));
}

#[test]
fn wps_rename_and_move_keep_native_pivot_and_chart_records() {
    let (_dir, path, mut wb) = fixture("xls-m0/wps_invoice_ledger.xls");
    let before = workbook_data(&path);
    let old = WorkbookLayout::parse(&before).unwrap();
    let old_name = wb.sheet(0).name.clone();
    let aux = wb.sheets.iter().position(|s| s.name == "辅助参数").unwrap();
    let old_notes = wb.sheet(0).notes.clone();
    assert!(rename_sheet(&mut wb, 0, "销售明细 2026"));
    assert!(rename_sheet(&mut wb, aux, "参数明细"));
    assert!(move_sheet(&mut wb, 0, aux));
    save(&path, &mut wb);
    let reopened = load(&path).unwrap();
    assert_eq!(reopened.sheet(aux).name, "销售明细 2026");
    assert_eq!(reopened.sheet(0).name, "参数明细");
    assert_eq!(reopened.sheet(aux).notes, old_notes);
    let data = workbook_data(&path);
    let layout = WorkbookLayout::parse(&data).unwrap();
    layout.ensure_relocatable().unwrap();
    for (a, b) in old.substreams.iter().zip(&layout.substreams) {
        let src = &before[a.range.clone()];
        let dst = &data[b.range.clone()];
        if let Some(index) = &a.index {
            let end = index.record_rel + 4 + index.body_len;
            assert_eq!(&src[..index.record_rel], &dst[..index.record_rel]);
            assert_eq!(&src[end..], &dst[end..]);
        } else {
            assert_eq!(src, dst);
        }
    }
    let mut pos = 0;
    let mut checked = false;
    while pos < layout.globals_eof_pos {
        let (tag, r) = record(&data, &mut pos).unwrap();
        if tag == 0x51 {
            let b = &data[r];
            let encoded: Vec<_> = "\u{2}销售明细 2026"
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            assert_eq!(&b[9..9 + encoded.len()], &encoded);
            checked = true;
        }
    }
    assert!(checked);
    assert!(rename_sheet(&mut wb, aux, &old_name));
    assert!(move_sheet(&mut wb, 0, aux));
    save(&path, &mut wb);
    assert_eq!(load(&path).unwrap().sheet(0).name, old_name);
}

#[test]
fn local_names_and_wps_tab_metadata_follow_the_bound_sheet() {
    let mut source = Workbook::new_blank();
    source.sheets[0].name = "原表".into();
    source.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Number(8.),
            formula: None,
        },
    );
    source.sheets.push(Sheet::new("Notes"));
    source
        .names
        .push(("LocalTotal".into(), Some(0), "$A$2".into()));
    source.names.push(("Cost".into(), None, "原表!$A$2".into()));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("names.xls");
    crate::xls_write::write_atomic_payload(&path, &source).unwrap();
    let data = workbook_data(&path);
    let layout = WorkbookLayout::parse(&data).unwrap();
    let base = crate::xls_read::load_biff_fast_stream(&path, &data, false, None)
        .unwrap()
        .workbook;
    let mut live = base.clone();
    live.biff8_source = Some([7; 32]);
    for (i, sh) in live.sheets.iter_mut().enumerate() {
        sh.biff8_origin = Some(([7; 32], i));
    }
    assert!(rename_sheet(&mut live, 0, "原表改名"));
    assert!(move_sheet(&mut live, 0, 1));
    let order = SheetOrder::plan(&live, &base).unwrap();
    let (mut saved, _, _) = order.prepare(data, layout, base, &live).unwrap();
    order.remap(&mut saved).unwrap();
    let re = crate::xls_read::load_biff_fast_stream(&path, &saved, false, None)
        .unwrap()
        .workbook;
    assert!(
        re.names
            .iter()
            .any(|(name, scope, _)| name == "LocalTotal" && *scope == Some(1))
    );
    assert!(
        re.names
            .iter()
            .any(|(name, _, formula)| name == "Cost" && formula.contains("原表改名"))
    );

    let mut cf = cfb::CompoundFile::create(Cursor::new(Vec::<u8>::new())).unwrap();
    let mut stream = cf.create_stream("/ETExtData").unwrap();
    let mut emit = |tag: u16, body: &[u8]| {
        stream.write_all(&tag.to_le_bytes()).unwrap();
        stream
            .write_all(&(body.len() as u16).to_le_bytes())
            .unwrap();
        stream.write_all(body).unwrap();
    };
    emit(0x809, &[0; 16]);
    emit(0xffb, &[0; 6]);
    for i in 0..2u8 {
        let mut body = [0u8; 12];
        body[0] = i;
        body[2] = i + 5;
        emit(0xff7, &body);
    }
    let mut body = vec![0x77, 0, 0, 0, 2, 0, 1];
    body.extend("原表".encode_utf16().flat_map(u16::to_le_bytes));
    body.extend_from_slice(&[0; 6]);
    emit(0xff6, &body);
    emit(0xa, &[]);
    drop(stream);
    order.sync_paper(&mut cf, 0).unwrap();
    let mut bytes = Vec::new();
    cf.open_stream("/ETExtData")
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    let mut p = 0;
    let mut papers = Vec::new();
    let mut meta = false;
    while p < bytes.len() {
        let (tag, r) = record(&bytes, &mut p).unwrap();
        let b = &bytes[r];
        if tag == 0xff7 {
            papers.push((b[0], b[2]));
        }
        if tag == 0xff6 {
            assert_eq!(&b[..7], &[0x77, 0, 1, 0, 4, 0, 1]);
            assert!(
                b[7..15]
                    .iter()
                    .copied()
                    .eq("原表改名".encode_utf16().flat_map(u16::to_le_bytes))
            );
            meta = true;
        }
    }
    assert!(meta);
    assert_eq!(papers, [(0, 6), (1, 5)]);
}

#[test]
fn reject_unverified_identity_ambiguous_row_replay_and_referenced_deletion() {
    let (_dir, path, wb) = fixture("xls-m0/wps_invoice_ledger.xls");
    let before = std::fs::read(&path).unwrap();
    let mut stale = wb.clone();
    stale.sheets[0].biff8_origin = Some(([1; 32], 0));
    assert!(rename_sheet(&mut stale, 0, "过期版本"));
    assert!(save_atomic(&path, &stale).is_err());
    let mut duplicate = wb.clone();
    duplicate.sheets[0].biff8_origin = duplicate.sheets[1].biff8_origin;
    assert!(save_atomic(&path, &duplicate).is_err());
    let mut missing = wb.clone();
    for sheet in &mut missing.sheets {
        sheet.biff8_origin = None;
    }
    assert!(move_sheet(&mut missing, 0, 1));
    assert!(save_atomic(&path, &missing).is_err());
    let mut referenced = wb.clone();
    let aux = wb.sheets.iter().position(|s| s.name == "辅助参数").unwrap();
    assert!(delete_sheet(&mut referenced, aux));
    assert!(save_atomic(&path, &referenced).is_err());
    let mut shifted = wb.clone();
    let op = BiffRowOp::InsertRows {
        sheet_idx: 0,
        at: 5,
        count: 1,
    };
    shifted.biff8_row_ops.push(op);
    shifted.pivot_shifts = crate::model::biff8_row_ops_to_pivot_shifts(&wb.sheets, &[op]);
    assert!(move_sheet(&mut shifted, 0, 1));
    let order = SheetOrder::plan(&shifted, &wb).unwrap();
    assert!(order.physical_copy(&shifted).is_ok());
    shifted.biff8_row_ops[0] = op;
    assert!(order.physical_copy(&shifted).is_err());
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[test]
fn structural_undo_keeps_receipt_generation_for_primary_and_extra_sheet() {
    let (_dir, path, mut wb) = fixture("office-compat/metadata.xls");
    let mut sh = Sheet::new("工作底稿");
    sh.set(
        3,
        0,
        Cell {
            value: Value::Number(42.),
            formula: None,
        },
    );
    assert!(insert_sheet(&mut wb, 1, sh));
    assert!(insert_sheet(&mut wb, 2, Sheet::new("附页")));
    save(&path, &mut wb);
    let old = wb.biff8_source.unwrap();
    let op = crate::structural::Structural::InsertRows { at: 2, n: 1 };
    let mut before = crate::undo::snapshot_structure(&wb, 1, &op);
    before.include_extra_sheet(&wb, 2);
    crate::structural::apply_structural_wb(&mut wb, 1, &op);
    let after = before.capture_after(&wb);
    let mut history = crate::undo::UndoStack::new();
    history.push_structure("插入行", before, after, (1, 2, 0));
    save(&path, &mut wb);
    let current = wb.biff8_source.unwrap();
    assert_ne!(old, current);
    // Also model a new generation of the independently validated SXVIEW tail.
    for s in &mut wb.sheets {
        s.biff8_imports = Some(std::sync::Arc::from([17u16]));
    }
    history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(wb.sheets[1].value(3, 0), Value::Number(42.));
    for (i, s) in wb.sheets.iter_mut().enumerate() {
        assert_eq!(s.biff8_origin, Some((current, i)));
        assert_eq!(s.biff8_imports.as_deref(), Some([17u16].as_slice()));
        s.biff8_imports = None;
    }
    assert!(rename_sheet(&mut wb, 2, "附页核对"));
    save(&path, &mut wb);
    assert_eq!(
        load(&path).unwrap().sheet(1).value(3, 0),
        Value::Number(42.)
    );
}

#[test]
fn changing_sheet_span_invalidates_3d_cache_and_rejects_manual_calculation() {
    let mut source = Workbook::new_blank();
    source.sheets[0].name = "Start".into();
    source
        .sheets
        .extend([Sheet::new("Middle"), Sheet::new("End"), Sheet::new("Total")]);
    source.sheets[1].set(
        0,
        0,
        Cell {
            value: Value::Number(42.),
            formula: None,
        },
    );
    source.sheets[3].set(
        0,
        0,
        Cell {
            value: Value::Number(42.),
            formula: Some("=SUM(Start:End!A1)".into()),
        },
    );
    source.mark_recalc_synced();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("span.xls");
    crate::xls_write::write_atomic_payload(&path, &source).unwrap();
    let data = workbook_data(&path);
    let layout = WorkbookLayout::parse(&data).unwrap();
    assert_ne!(&data[layout.recalc_field.clone().unwrap()], &[0; 4]);
    let mut live = source.clone();
    live.biff8_source = Some([7; 32]);
    for (i, sh) in live.sheets.iter_mut().enumerate() {
        sh.biff8_origin = Some(([7; 32], i));
    }
    assert!(move_sheet(&mut live, 1, 2));
    let order = SheetOrder::plan(&live, &source).unwrap();
    live.calc_manual = true;
    assert!(
        order
            .prepare(data.clone(), layout.clone(), source.clone(), &live)
            .is_err()
    );
    live.calc_manual = false;
    let (mut saved, layout, _) = order.prepare(data, layout, source, &live).unwrap();
    order.remap(&mut saved).unwrap();
    assert_eq!(&saved[layout.recalc_field.unwrap()], &[0; 4]);
}

#[test]
fn h19_remap_normalizes_inverted_3d_xti_to_valid_min_max_and_roundtrips() {
    let mut source = Workbook::new_blank();
    source.sheets[0].name = "Start".into();
    source
        .sheets
        .extend([Sheet::new("Mid"), Sheet::new("End"), Sheet::new("Total")]);
    source.sheets[0].set(0, 0, Cell { value: Value::Number(10.0), formula: None });
    source.sheets[1].set(0, 0, Cell { value: Value::Number(20.0), formula: None });
    source.sheets[2].set(0, 0, Cell { value: Value::Number(30.0), formula: None });
    source.sheets[3].set(
        0,
        0,
        Cell {
            value: Value::Number(60.0),
            formula: Some("=SUM(Start:End!A1)".into()),
        },
    );
    source.mark_recalc_synced();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("h19_invert_3d.xls");
    crate::xls_write::write_atomic_payload(&path, &source).unwrap();
    let data = workbook_data(&path);
    let layout = WorkbookLayout::parse(&data).unwrap();
    let base = crate::xls_read::load_biff_fast_stream(&path, &data, false, None)
        .unwrap()
        .workbook;
    let mut live = base.clone();
    live.biff8_source = Some([9; 32]);
    for (i, sh) in live.sheets.iter_mut().enumerate() {
        sh.biff8_origin = Some(([9; 32], i));
    }
    // Swap Start (0) and End (2) so raw endpoint mapping would produce (2, 0).
    assert!(move_sheet(&mut live, 0, 2));
    let order = SheetOrder::plan(&live, &base).unwrap();
    let (mut saved, _, _) = order.prepare(data, layout, base, &live).unwrap();
    order.remap(&mut saved).unwrap();

    // Inspect raw EXTERNSHEET (0x0017): every self-book Xti must satisfy first <= last.
    let mut pos = 0usize;
    let mut books = Vec::new();
    let mut checked_3d = false;
    while pos < saved.len() {
        let (tag, r) = record(&saved, &mut pos).unwrap();
        let b = &saved[r];
        match tag {
            0x0a => break,
            0x01ae => books.push(b.len() == 4 && word(b, 2).unwrap() == 0x0401),
            0x17 => {
                for xti in b[2..].chunks_exact(6) {
                    let sup = usize::from(word(xti, 0).unwrap());
                    if books.get(sup).copied().unwrap_or(false) {
                        let f = word(xti, 2).unwrap();
                        let l = word(xti, 4).unwrap();
                        if f < 0xfffe && l < 0xfffe {
                            assert!(f <= l, "remapped Xti must satisfy iTabFirst <= iTabLast: ({f}, {l})");
                            if f != l {
                                assert_eq!((f, l), (0, 2));
                                checked_3d = true;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    assert!(checked_3d, "expected normalized 3-D Xti (0, 2) in EXTERNSHEET");

    // Reloading through strict xls_formula decoder must succeed and evaluate identically.
    let mut re = crate::xls_read::load_biff_fast_stream(&path, &saved, false, None)
        .unwrap()
        .workbook;
    assert_eq!(re.sheets[3].formula_of(0, 0), Some("=SUM(End:Start!A1)"));
    crate::formula::recalc_all_force(&mut re);
    crate::formula::recalc_all_force(&mut live);
    assert_eq!(re.sheets[3].value(0, 0), live.sheets[3].value(0, 0));
    assert_eq!(re.sheets[3].value(0, 0), Value::Number(60.0));
}
