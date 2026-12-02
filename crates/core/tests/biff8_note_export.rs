use sheetcore::{Sheet, Workbook, model::CellRef, notes::Note, xls_read, xlsx};
use std::{collections::BTreeSet, io::Read, path::Path};
#[path = "support/stress.rs"]
mod stress;

fn add(sheet: &mut Sheet, row: u32, col: u32, author: &str, text: &str) {
    sheet.notes.insert(
        CellRef::new(row, col),
        Note {
            r: row,
            c: col,
            author: author.into(),
            text: text.into(),
        },
    );
}

fn word(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn dword(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn stream(path: &Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    cfb::open(path)
        .unwrap()
        .open_stream("/Workbook")
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}

fn substream(mut stream: &[u8]) -> Vec<(u16, &[u8])> {
    let mut result = Vec::new();
    loop {
        let tag = word(stream, 0);
        let len = usize::from(word(stream, 2));
        assert!(len <= 8224);
        result.push((tag, &stream[4..4 + len]));
        if tag == 10 {
            return result;
        }
        stream = &stream[4 + len..];
    }
}

// Decode the OfficeArt hierarchy independently. Container lengths are measured
// over concatenated drawing bytes, excluding the BIFF Obj, TxO and Continue records.
fn children(mut bytes: &[u8]) -> Vec<(u16, u16, &[u8])> {
    let mut result = Vec::new();
    while !bytes.is_empty() {
        let len = dword(bytes, 4) as usize;
        result.push((word(bytes, 0), word(bytes, 2), &bytes[8..8 + len]));
        bytes = &bytes[8 + len..];
    }
    result
}

#[test]
fn native_notes_match_the_model_and_officeart_object_links() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.xls");
    let mut book = Workbook::new_blank();
    book.sheets.push(Sheet::new("No notes"));
    book.sheets.push(Sheet::new("Last"));
    // Excel authors commonly prefix the body with their name and a newline.
    // Put a surrogate pair exactly where the first TxO continuation fills.
    let prefix = "作者🌳:\n";
    let text = format!(
        "{prefix}{}🌿{}\n\n",
        "界".repeat(4110 - prefix.encode_utf16().count()),
        "文".repeat(4900)
    );
    add(&mut book.sheets[0], 0, 0, " 作者🌳 ", &text);
    add(&mut book.sheets[0], 2, 3, "E", "");
    add(
        &mut book.sheets[2],
        65535,
        255,
        &"猫".repeat(54),
        "trailing spaces  ",
    );
    book.sheets[2].hidden_rows_user.insert(65535);
    book.sheets[2].hidden_cols.insert(255);
    xlsx::save_atomic(&path, &book).unwrap();
    for loaded in [xls_read::load(&path).unwrap(), xlsx::load(&path).unwrap()] {
        for (before, after) in book.sheets.iter().zip(&loaded.sheets) {
            assert_eq!(before.notes, after.notes);
        }
    }

    let file = stream(&path);
    let globals = substream(&file);
    let group = globals.iter().find(|r| r.0 == 0xeb).unwrap().1;
    let outer = children(group);
    assert_eq!((outer.len(), outer[0].0, outer[0].1), (1, 15, 0xf000));
    let group_children = children(outer[0].2);
    let fdgg = group_children.iter().find(|r| r.1 == 0xf006).unwrap().2;
    assert_eq!(
        (
            dword(fdgg, 0),
            dword(fdgg, 4),
            dword(fdgg, 8),
            dword(fdgg, 12)
        ),
        (2050, 3, 5, 2)
    );
    assert_eq!(
        (
            dword(fdgg, 16),
            dword(fdgg, 20),
            dword(fdgg, 24),
            dword(fdgg, 28)
        ),
        (1, 3, 2, 2)
    );
    let mut guids = BTreeSet::new();
    let starts = globals
        .iter()
        .filter(|r| r.0 == 0x85)
        .map(|r| dword(r.1, 0) as usize);
    for (si, start) in starts.enumerate() {
        let records = substream(&file[start..]);
        let drawings: Vec<_> = records
            .iter()
            .filter(|r| r.0 == 0xec)
            .flat_map(|r| r.1.iter().copied())
            .collect();
        let count = book.sheets[si].notes.len();
        if count == 0 {
            assert!(drawings.is_empty());
            continue;
        }
        let drawing = children(&drawings);
        assert_eq!((drawing.len(), drawing[0].1), (1, 0xf002));
        let dg = children(drawing[0].2);
        let group_id = if si == 0 { 1 } else { 2 };
        assert_eq!(
            (dg[0].0 >> 4, dg[0].1, dword(dg[0].2, 0)),
            (group_id, 0xf008, count as u32 + 1)
        );
        assert_eq!(dg[1].1, 0xf003);
        let shapes = children(dg[1].2);
        assert_eq!(shapes.len(), count + 1);
        for (i, (_, kind, body)) in shapes.iter().enumerate() {
            assert_eq!(*kind, 0xf004);
            let records = children(body);
            let shape = records.iter().find(|r| r.1 == 0xf00a).unwrap();
            assert_eq!(dword(shape.2, 0), u32::from(group_id) * 1024 + i as u32);
            if i > 0 {
                assert_eq!(shape.0 >> 4, 202);
                assert!(records.iter().any(|r| r.1 == 0xf010 && r.2.len() == 18));
                assert_eq!(
                    (records[records.len() - 2].1, records.last().unwrap().1),
                    (0xf011, 0xf00d)
                );
            }
        }
        let mut objects = BTreeSet::new();
        let mut note_ids = BTreeSet::new();
        for (i, &(typ, body)) in records.iter().enumerate() {
            if typ == 0x005d {
                assert_eq!(
                    (word(body, 0), word(body, 4), word(body, 22)),
                    (0x15, 0x19, 0x0d)
                );
                assert!(objects.insert(word(body, 6)));
                assert!(guids.insert(body[26..42].to_vec()));
                assert_eq!(records[i - 1].0, 0xec);
                assert_eq!(records[i + 1], (0xec, &[0, 0, 0x0d, 0xf0, 0, 0, 0, 0][..]));
                assert_eq!(records[i + 2].0, 0x1b6);
                let text_units = word(records[i + 2].1, 10);
                let mut parts = records[i + 3..]
                    .iter()
                    .take_while(|r| r.0 == 0x3c)
                    .map(|r| r.1)
                    .collect::<Vec<_>>();
                if text_units == 0 {
                    assert!(parts.is_empty());
                    assert_eq!(word(records[i + 2].1, 12), 0);
                } else {
                    let formatting = parts.pop().unwrap();
                    assert_eq!(
                        (formatting.len(), word(formatting, 0), word(formatting, 8)),
                        (16, 0, text_units)
                    );
                    let units: usize = parts
                        .iter()
                        .map(|part| {
                            if part[0] == 0 {
                                part.len() - 1
                            } else {
                                let units = part[1..]
                                    .chunks_exact(2)
                                    .map(|u| word(u, 0))
                                    .collect::<Vec<_>>();
                                assert!(String::from_utf16(&units).is_ok());
                                units.len()
                            }
                        })
                        .sum();
                    assert_eq!(units, usize::from(text_units));
                }
            }
            if typ == 0x1c {
                assert!(note_ids.insert(word(body, 6)));
                if si == 2 {
                    assert_eq!(word(body, 4) & 0x0180, 0x0180);
                }
            }
        }
        assert_eq!(objects, note_ids);
        assert_eq!(objects.len(), count);
    }
}

#[test]
fn drawing_shape_clusters_extend_for_large_note_collections() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("many.xls");
    let mut book = Workbook::new_blank();
    for row in 0..1025 {
        add(&mut book.sheets[0], row, 1, "A", "n");
    }
    book.sheets.push(Sheet::new("Second"));
    add(&mut book.sheets[1], 0, 0, "A", "last");
    xlsx::save_atomic(&path, &book).unwrap();
    let bytes = stream(&path);
    let globals = substream(&bytes);
    let group = globals.iter().find(|r| r.0 == 0xeb).unwrap().1;
    let fdgg = children(children(group)[0].2)[0].2;
    let values = (0..fdgg.len())
        .step_by(4)
        .map(|i| dword(fdgg, i))
        .collect::<Vec<_>>();
    assert_eq!(values, [3074, 4, 1028, 2, 1, 1024, 1, 2, 2, 2]);
    let reopened = xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheets[0].notes, book.sheets[0].notes);
    assert_eq!(reopened.sheets[1].notes, book.sheets[1].notes);
}

#[test]
fn unrepresentable_notes_leave_the_existing_target_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("original.xls");
    let mut book = Workbook::new_blank();
    xlsx::save_atomic(&path, &book).unwrap();
    let original = std::fs::read(&path).unwrap();
    for (author, text) in [
        ("".into(), "n".into()),
        ("🌿".repeat(28), "n".into()),
        ("A".into(), "界".repeat(32768)),
    ] {
        add(&mut book.sheets[0], 0, 0, &author, &text);
        assert!(xlsx::save_atomic(&path, &book).is_err());
        assert_eq!(original, std::fs::read(&path).unwrap());
    }
    add(&mut book.sheets[0], 0, 0, "A", &"x".repeat(32767));
    xlsx::save_atomic(&path, &book).unwrap();
    assert_eq!(
        xlsx::load(&path).unwrap().sheets[0].notes,
        book.sheets[0].notes
    );
}

#[test]
fn seeded_multisheet_notes_reopen_with_their_original_text_and_authors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("multisheet.xls");
    for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 6) {
        let mut rng = stress::Rng::new(seed);
        let mut book = Workbook::new_blank();
        let count = 3 + rng.below(3);
        for i in 1..count {
            book.sheets.push(Sheet::new(&format!("月份{i}")));
        }
        let blank = rng.below(count);
        for (i, sheet) in book.sheets.iter_mut().enumerate() {
            if i == blank {
                continue;
            }
            for j in 0..1 + rng.below(8) {
                let row = rng.below(65536) as u32;
                let col = rng.below(256) as u32;
                let author = ["核对人", "Reviewer 🌿", " 同事 ", "Zoë", "常\0规"][rng.below(5)];
                let text = match rng.below(8) {
                    0 => String::new(),
                    1 => " ".repeat(1 + rng.below(8)),
                    2 => format!("{author}:\n第二行\n\n"),
                    3 => format!("{}🌿终", "界".repeat(4108 + rng.below(7))),
                    4 => format!("{}é", "x".repeat(8220 + rng.below(8))),
                    5 => "保留\r\n换行\r和空格  ".into(),
                    6 => "正文\0含空字符\0".into(),
                    _ => format!("seed {seed} sheet {i} note {j}"),
                };
                add(sheet, row, col, author, &text);
            }
        }
        xlsx::save_atomic(&path, &book).unwrap_or_else(|e| panic!("seed {seed}: {e:#}"));
        let reopened = xlsx::load(&path).unwrap_or_else(|e| panic!("seed {seed}: {e:#}"));
        assert_eq!(reopened.sheets.len(), count, "seed {seed}");
        for (actual, expected) in reopened.sheets.iter().zip(&book.sheets) {
            assert_eq!(actual.name, expected.name, "seed {seed}");
            assert_eq!(actual.notes, expected.notes, "seed {seed}, {}", actual.name);
        }
    }
}
