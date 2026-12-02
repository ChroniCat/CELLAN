//! Generated BIFF8 workbooks are compared to the logical inputs and an independent reader.
use calamine::{Data, Reader, Xls};
use sheetcore::model::CellRef;
use sheetcore::style::CellStyle;
use sheetcore::{Cell, Value, Workbook, xls_read, xls_write};
use std::io::Write;
use std::path::Path;

#[path = "support/stress.rs"]
mod stress;

fn value(v: Value) -> Cell {
    Cell {
        value: v,
        formula: None,
    }
}

fn records(stream: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    let mut bytes = stream;
    std::iter::from_fn(move || {
        if bytes.len() < 4 {
            return None;
        }
        let id = u16::from_le_bytes(bytes[..2].try_into().unwrap());
        let len = usize::from(u16::from_le_bytes(bytes[2..4].try_into().unwrap()));
        let (record, rest) = bytes[4..].split_at(len);
        bytes = rest;
        Some((id, record))
    })
}

#[test]
fn generated_xls_values_formats_and_merges_match_inputs() {
    let dir = tempfile::tempdir().unwrap();
    for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 6) {
        let mut rng = stress::Rng::new(seed);
        let path = dir.path().join(format!("generated-{seed}.xls"));
        let mut wb = Workbook::new_blank();
        let mut style = CellStyle {
            size: 12.0,
            font: "Arial".into(),
            bold: true,
            italic: rng.below(2) == 0,
            strikethrough: true,
            underline: true,
            double_underline: true,
            accounting_underline: true,
            vert_align: 1 + rng.below(2) as u8,
            shrink_to_fit: true,
            indent: rng.below(15) as u8,
            rotation: [-45, 0, 45, 90][rng.below(4)],
            halign: 4 + rng.below(2) as u8,
            valign: 1 + rng.below(3) as u8,
            hidden: true,
            locked: false,
            fill: Some([50, 100, 201]),
            format: "#,##0.000".into(),
            ..Default::default()
        };
        if rng.below(3) == 0 {
            style.vertical_text = true;
            style.rotation = 0;
        }
        style.set_all_borders(1, [8, 60, 92]);
        let style_id = wb.styles.intern(style.clone());
        let inherited_size = wb.styles.intern(CellStyle {
            bold: true,
            ..Default::default()
        });
        let sheet = &mut wb.sheets[0];
        sheet.name = "核对".into();
        let row = 9 + rng.below(85) as u32;
        let col = 5 + rng.below(10) as u32;
        let prefix = "账".repeat(4105);
        let long = format!("{prefix}🧾{}-{seed}", "凭证🌿".repeat(50 + rng.below(45)));
        let cached = format!("{}🦋-{seed}", "列".repeat(4109));
        sheet.set(0, 0, value(Value::Text(long.clone().into())));
        sheet.set(1, 0, value(Value::Text(long.clone().into())));
        sheet.set(
            2,
            0,
            Cell {
                value: Value::Text(cached.clone().into()),
                formula: Some("=A5".into()),
            },
        );
        sheet.set(3, 0, value(Value::Text("杭州🌱".into())));
        sheet.set(4, 0, value(Value::Text(cached.clone().into())));
        let numbers = [
            rng.below(40000) as f64,
            -(rng.below(50000) as f64),
            12.25,
            (rng.below(5000) as f64) / 100.0,
            std::f64::consts::PI,
            -0.0,
            536_870_911.0,
        ];
        for (i, &n) in numbers.iter().enumerate() {
            sheet.set(row, i as u32, value(Value::Number(n)));
        }
        sheet.set_style(row, 1, style_id);
        sheet.set_style(row, 2, inherited_size);
        sheet.set_style(row + 7, col, style_id);
        sheet.set_row_style(row + 9, style_id);
        sheet.set_col_style(col + 1, style_id);
        let merge = (row + 11, col + 3, row + 12, col + 4);
        sheet.merges.push(merge);
        xls_write::write(&path, &wb).unwrap();

        let stream = sheetcore::cfb::read_workbook_stream_file(&path).unwrap();
        let tags: Vec<_> = records(&stream).map(|(id, _)| id).collect();
        for expected in [0xfc, 0x3c, 0xfd, 0x207, 0x27e, 0xbd, 0x203, 0x201, 0xe5] {
            assert!(
                tags.contains(&expected),
                "seed {seed} missing record {expected:#x}"
            );
        }
        let book = xls_read::load(&path).unwrap();
        let actual = book.sheet(0);
        for (r, text) in [(0, &long), (1, &long), (2, &cached)] {
            assert!(
                actual.value(r, 0) == Value::Text(text.as_str().into()),
                "seed {seed} text at row {r}"
            );
        }
        assert_eq!(actual.formula_of(2, 0), Some("=A5"));
        assert_eq!(actual.value(3, 0), Value::Text("杭州🌱".into()));
        let mut independent: Xls<_> = calamine::open_workbook(&path).unwrap();
        let grid = independent.worksheet_range("核对").unwrap();
        // Calamine reads SST continuations. Its formula STRING reader only consumes
        // the first record, so verify the independent copy of that text in A5.
        for (r, text) in [(0, &long), (4, &cached)] {
            assert!(
                matches!(grid.get_value((r, 0)), Some(Data::String(s)) if s == text),
                "independent seed {seed} text at row {r}"
            );
        }
        for (i, &n) in numbers.iter().enumerate() {
            let Value::Number(read) = actual.value(row, i as u32) else {
                panic!("seed {seed} number {i}")
            };
            assert_eq!(read.to_bits(), n.to_bits(), "seed {seed} number {i}");
            let observed = match grid.get_value((row, i as u32)).unwrap() {
                Data::Float(f) => *f,
                Data::Int(i) => *i as f64,
                other => panic!("seed {seed} number {i}: {other:?}"),
            };
            assert_eq!(
                observed.to_bits(),
                n.to_bits(),
                "independent seed {seed} number {i}"
            );
        }
        assert_eq!(actual.merges.at(merge.0, merge.1), Some(merge));
        assert_eq!(book.styles.get(actual.style_of(row, 2)).size, 11.0);
        for (r, c) in [(row, 1), (row + 7, col), (row + 9, 19), (row + 8, col + 1)] {
            assert_eq!(
                book.styles.get(actual.style_of(r, c)),
                &style,
                "seed {seed} style ({r},{c})"
            );
        }
        assert_eq!(actual.len(), 12);
    }
}

fn record(bytes: &mut Vec<u8>, tag: u16, payload: &[u8]) {
    assert!(payload.len() <= 8224);
    bytes.extend(tag.to_le_bytes());
    bytes.extend((payload.len() as u16).to_le_bytes());
    bytes.extend(payload);
}

fn wide(units: &[u16]) -> Vec<u8> {
    units.iter().flat_map(|u| u.to_le_bytes()).collect()
}

// Rich SST and note records come from an independent encoder. The fixture puts a surrogate
// at a character-data boundary, switches compression for the last two characters, and splits
// the formatting runs into their own CONTINUE. Each run's position counts UTF-16 units.
fn rich_note_fixture(path: &Path, prefix: &str, row: u16, col: u16) {
    let mut out = Vec::new();
    let mut bof = [0u8; 16];
    bof[..4].copy_from_slice(&[0, 6, 5, 0]);
    record(&mut out, 0x809, &bof);
    let mut bounds = [0u8; 9];
    bounds[6..].copy_from_slice(&[1, 0, b'S']);
    let bounds_offset = out.len() + 4;
    record(&mut out, 0x85, &bounds);
    for bold in [false, true, false, false] {
        let mut font = [0u8; 21];
        font[..2].copy_from_slice(&240u16.to_le_bytes());
        font[6..8].copy_from_slice(&(if bold { 700u16 } else { 400u16 }).to_le_bytes());
        font[14] = 5;
        font[16..].copy_from_slice(b"Arial");
        record(&mut out, 0x31, &font);
    }
    for font in [0u8, 1] {
        let mut xf = [0u8; 20];
        xf[0] = font;
        xf[4] = 1; // locked, normal XF
        record(&mut out, 0xe0, &xf);
    }
    let units: Vec<u16> = format!("{prefix}🧾éX").encode_utf16().collect();
    let cut = prefix.encode_utf16().count() + 1;
    let mut sst = [1u32, 1]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
    sst.extend((units.len() as u16).to_le_bytes());
    sst.extend([9, 2, 0]);
    sst.extend(wide(&units[..cut]));
    record(&mut out, 0xfc, &sst);
    let mut second = vec![1];
    second.extend(wide(&units[cut..cut + 1]));
    record(&mut out, 0x3c, &second);
    record(&mut out, 0x3c, &[0, 0xe9, b'X']);
    let run_positions = [0, 0, (cut + 1) as u16, 1];
    record(&mut out, 0x3c, &wide(&run_positions));
    record(&mut out, 0xa, &[]);
    let sheet_offset = (out.len() as u32).to_le_bytes();
    out[bounds_offset..bounds_offset + 4].copy_from_slice(&sheet_offset);
    bof[2] = 0x10;
    record(&mut out, 0x809, &bof);
    let row_record = wide(&[row, 0, col + 3, 270, 0, 0, 0x01c0, 1]);
    record(&mut out, 0x208, &row_record);
    record(&mut out, 0x201, &wide(&[row, col + 1, 0]));
    let mut label = wide(&[row, col, 0]);
    label.extend(0u32.to_le_bytes());
    record(&mut out, 0xfd, &label);
    let mut obj = wide(&[0x15, 18, 0x19, 7]);
    obj.resize(22, 0);
    obj.extend([0, 0, 0, 0]);
    record(&mut out, 0x5d, &obj);
    let mut txo = [0u8; 18];
    txo[10..12].copy_from_slice(&(units.len() as u16).to_le_bytes());
    txo[12..14].copy_from_slice(&16u16.to_le_bytes());
    record(&mut out, 0x1b6, &txo);
    let mut first = vec![1];
    first.extend(wide(&units[..cut]));
    record(&mut out, 0x3c, &first);
    record(&mut out, 0x3c, &second);
    record(&mut out, 0x3c, &[0, 0xe9, b'X']);
    let mut formatting = [0; 16];
    formatting[8..10].copy_from_slice(&(units.len() as u16).to_le_bytes());
    record(&mut out, 0x3c, &formatting);
    let mut note = wide(&[row, col, 0, 7, 3]);
    note.push(1);
    note.extend(wide(&"李🌱".encode_utf16().collect::<Vec<_>>()));
    note.push(0);
    record(&mut out, 0x1c, &note);
    record(&mut out, 0xa, &[]);
    let mut cf = cfb::create(path).unwrap();
    cf.create_stream("/Workbook")
        .unwrap()
        .write_all(&out)
        .unwrap();
}

#[test]
fn generated_rich_text_and_notes_preserve_continuation_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 6) {
        let mut rng = stress::Rng::new(seed);
        let prefix = "核".repeat(2200 + rng.below(1850));
        let text = format!("{prefix}🧾éX");
        let (r, c) = (rng.below(65000) as u16, rng.below(254) as u16);
        let path = dir.path().join(format!("rich-{seed}.xls"));
        rich_note_fixture(&path, &prefix, r, c);
        let wb = xls_read::load(&path).unwrap();
        let sh = wb.sheet(0);
        let (r, c) = (u32::from(r), u32::from(c));
        assert!(
            sh.value(r, c) == Value::Text(text.as_str().into()),
            "seed {seed} SST value"
        );
        assert!(
            wb.styles.get(sh.style_of(r, c + 2)).bold,
            "seed {seed} row default"
        );
        for col in [c, c + 1] {
            assert!(
                !wb.styles.get(sh.style_of(r, col)).bold,
                "seed {seed} explicit XF at {col}"
            );
        }
        let runs = &sh.rich[&(r, c)];
        assert_eq!(runs.len(), 2, "seed {seed} run count");
        assert!(
            !runs[0].bold && runs[0].text == format!("{prefix}🧾"),
            "seed {seed} first run"
        );
        assert!(
            runs[1].bold && runs[1].text == "éX",
            "seed {seed} second run"
        );
        let note = &sh.notes[&CellRef::new(r, c)];
        assert!(
            note.author == "李🌱" && note.text == text,
            "seed {seed} note"
        );
    }
}

#[test]
fn text_limit_counts_utf16_for_values_and_formula_caches_before_replacing_target() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("boundary.xls");
    let mut book = Workbook::new_blank();
    let legal = format!("{}🧾", "账".repeat(32_765));
    for (row, formula) in [(0, None), (1, Some("=A1".into()))] {
        book.sheets[0].set(
            row,
            0,
            Cell {
                value: Value::Text(legal.clone().into()),
                formula,
            },
        );
    }
    xls_write::write(&target, &book).unwrap();
    let saved = std::fs::read(&target).unwrap();
    let loaded = xls_read::load(&target).unwrap();
    for row in 0..2 {
        assert_eq!(
            loaded.sheets[0].value(row, 0),
            Value::Text(legal.clone().into())
        );
    }
    for (row, text, formula) in [
        (0, "a".repeat(65_536), None),
        (1, format!("{legal}x"), Some("=A1".into())),
    ] {
        let mut invalid = book.clone();
        invalid.sheets[0].set(
            row,
            0,
            Cell {
                value: Value::Text(text.into()),
                formula,
            },
        );
        let err = xls_write::write(&target, &invalid).unwrap_err();
        assert!(format!("{err:#}").contains("32767"), "{err:#}");
        assert_eq!(std::fs::read(&target).unwrap(), saved);
    }
}

#[test]
fn biff_formulas_reopen_at_the_model_coordinates_after_row_and_column_edits() {
    use sheetcore::structural::{Structural, apply_structural_wb};
    use sheetcore::{Sheet, formula::recalc_all_force, model::col_label};
    let dir = tempfile::tempdir().unwrap();
    for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 3) {
        let mut rng = stress::Rng::new(seed);
        let mut rows = [12u32, 14, 16, 18, 20, 22];
        let mut col = 12u32;
        let mut wb = Workbook::new_blank();
        wb.sheets[0].name = "Ledger".into();
        wb.sheets.push(Sheet::new("Report"));
        let reference = |i: usize, row: u32, col: u32| {
            let column_lock = if i % 2 == 0 { "$" } else { "" };
            let row_lock = if i % 3 == 0 { "$" } else { "" };
            format!(
                "=Ledger!{column_lock}{}{row_lock}{}+1",
                col_label(col),
                row + 1
            )
        };
        for (i, &row) in rows.iter().enumerate() {
            wb.sheets[0].set(row, col, value(Value::Number(i as f64 + 10.0)));
            wb.sheets[1].set(
                i as u32,
                0,
                Cell {
                    formula: Some(reference(i, row, col).into()),
                    ..Default::default()
                },
            );
        }
        for _ in 0..stress::count("CELLAN_STRESS_STEPS", 20) {
            let action = if rng.below(2) == 0 {
                let at = rng.below((rows[5] + 3) as usize) as u32;
                // Keep the source records alive. Insertion between them lets
                // individual rows move by different offsets.
                if rows.contains(&at) || rng.below(2) == 0 {
                    for row in &mut rows {
                        *row += u32::from(*row >= at);
                    }
                    Structural::InsertRows { at, n: 1 }
                } else {
                    for row in &mut rows {
                        *row -= u32::from(*row > at);
                    }
                    Structural::DeleteRows { at, n: 1 }
                }
            } else {
                let at = rng.below((col + 3) as usize) as u32;
                if col < 250 && (col == at || rng.below(2) == 0) {
                    col += u32::from(col >= at);
                    Structural::InsertCols { at, n: 1 }
                } else {
                    let at = if at == col { at + 1 } else { at };
                    col -= u32::from(col > at);
                    Structural::DeleteCols { at, n: 1 }
                }
            };
            apply_structural_wb(&mut wb, 0, &action);
        }
        recalc_all_force(&mut wb);
        let path = dir.path().join(format!("moved-{seed}.xls"));
        xls_write::write(&path, &wb).unwrap();
        let mut loaded = xls_read::load(&path).unwrap();
        for (i, &row) in rows.iter().enumerate() {
            assert_eq!(
                loaded.sheets[0].value(row, col),
                Value::Number(i as f64 + 10.0),
                "seed {seed}"
            );
            let decoded = loaded.sheets[1].formula_of(i as u32, 0).unwrap();
            assert_eq!(
                decoded.replace("'Ledger'!", "Ledger!"),
                reference(i, row, col),
                "seed {seed}"
            );
            assert_eq!(
                loaded.sheets[1].value(i as u32, 0),
                Value::Number(i as f64 + 11.0),
                "seed {seed}"
            );
            loaded.sheets[0].set(row, col, value(Value::Number(i as f64 - 40.0)));
        }
        recalc_all_force(&mut loaded);
        for i in 0..rows.len() {
            assert_eq!(
                loaded.sheets[1].value(i as u32, 0),
                Value::Number(i as f64 - 39.0),
                "seed {seed}"
            );
        }
    }
}
