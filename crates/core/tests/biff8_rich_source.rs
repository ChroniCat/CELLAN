//! Original-file saves must preserve BIFF8 character data outside RichRun's model.
use sheetcore::{
    Cell, Value, Workbook, richtext::RichRun, sheet_ops, structural, undo, xls_write, xlsx,
};
use std::{collections::BTreeMap, io::Write, path::Path};
#[path = "support/stress.rs"]
mod stress;

const FONT: u16 = 0x31;
const BOUNDSHEET: u16 = 0x85;
const SST: u16 = 0xfc;
const LABELSST: u16 = 0xfd;
const RSTRING: u16 = 0xd6;

fn cell(value: Value) -> Cell {
    Cell {
        value,
        formula: None,
    }
}

// A rich clipboard transfer includes the editable runs alongside the cell value.
fn copy_cell(sheet: &sheetcore::Sheet, pos: (u16, u16)) -> (Cell, Option<Vec<RichRun>>) {
    let (r, c) = (u32::from(pos.0), u32::from(pos.1));
    (
        sheet.get(r, c).unwrap().into_owned(),
        sheet.rich.get(&(r, c)).cloned(),
    )
}

fn paste_cell(
    sheet: &mut sheetcore::Sheet,
    pos: (u16, u16),
    (cell, runs): (Cell, Option<Vec<RichRun>>),
) {
    let (r, c) = (u32::from(pos.0), u32::from(pos.1));
    sheet.set(r, c, cell);
    if let Some(runs) = runs {
        sheet.rich.insert((r, c), runs);
    } else {
        sheet.rich.remove(&(r, c));
    }
}

fn word(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}

fn records(bytes: &[u8]) -> impl Iterator<Item = (usize, u16, &[u8])> {
    let mut at = 0;
    std::iter::from_fn(move || {
        if at + 4 > bytes.len() {
            return None;
        }
        let tag = word(bytes, at);
        let len = usize::from(word(bytes, at + 2));
        if tag == 0 && len == 0 {
            return None;
        }
        let start = at;
        at += 4 + len;
        Some((start, tag, &bytes[start + 4..at]))
    })
}

fn first(bytes: &[u8], tag: u16) -> (usize, &[u8]) {
    let (at, _, body) = records(bytes).find(|r| r.1 == tag).unwrap();
    (at, body)
}

// The single generated sheet has no Index/DBCell records. Only its BoundSheet8
// offset changes when replacing an SST record in the globals.
fn replace_record(bytes: &mut Vec<u8>, old_tag: u16, new_tag: u16, body: &[u8]) {
    let (at, old_body) = first(bytes, old_tag);
    let old_len = old_body.len();
    let (bound, bound_body) = first(bytes, BOUNDSHEET);
    let offset = u32::from_le_bytes(bound_body[..4].try_into().unwrap()) as usize;
    if at < offset {
        let new_offset = (offset - old_len + body.len()) as u32;
        bytes[bound + 4..bound + 8].copy_from_slice(&new_offset.to_le_bytes());
    }
    bytes.splice(
        at..at + 4 + old_len,
        new_tag
            .to_le_bytes()
            .into_iter()
            .chain((body.len() as u16).to_le_bytes())
            .chain(body.iter().copied()),
    );
}

#[derive(Copy, Clone, Debug)]
enum Source {
    NativeRich,
    DoubleUnderline,
    Phonetic,
    InlineRich,
}

fn workbook_stream(path: &Path) -> Vec<u8> {
    sheetcore::cfb::read_workbook_stream_file(path).unwrap()
}

fn fixture(path: &Path, source: Source) {
    let mut book = Workbook::new_blank();
    book.sheets[0].set(0, 0, cell(Value::Text("日本".into())));
    book.sheets[0].set(0, 1, cell(Value::Number(42.0)));
    let underlined = RichRun {
        underline: true,
        font: Some("Arial".into()),
        ..RichRun::plain("本")
    };
    book.sheets[0]
        .rich
        .insert((0, 0), vec![RichRun::plain("日"), underlined]);
    xls_write::write(path, &book).unwrap();
    let mut bytes = workbook_stream(path);
    let (_, sst) = first(&bytes, SST);
    assert_eq!(sst[10], 0x09);
    let ifnt = word(sst, sst.len() - 2); // last FormatRun covers 本
    match source {
        Source::NativeRich => return,
        Source::DoubleUnderline => {
            // The logical font table skips index 4.
            let index = usize::from(ifnt) - usize::from(ifnt >= 5);
            let (at, _, font) = records(&bytes).filter(|r| r.1 == FONT).nth(index).unwrap();
            assert_eq!(font[10], 1);
            bytes[at + 4 + 10] = 2; // Excel's legal double underline (ulsDouble)
        }
        Source::Phonetic => {
            // Excel-generated SST with two explicit guides: 日→に and 本→ほん.
            // The phonetic font uses the fixture's actual underlined Arial FONT.
            let mut sst = [
                1, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0x05, 32, 0, 0, 0, 0xe5, 0x65, 0x2c, 0x67, 1, 0, 28,
                0, 0, 0, 0x37, 0, 2, 0, 3, 0, 3, 0, 0x6b, 0x30, 0x7b, 0x30, 0x93, 0x30, 0, 0, 0, 0,
                1, 0, 1, 0, 1, 0, 1, 0,
            ];
            sst[23..25].copy_from_slice(&ifnt.to_le_bytes());
            replace_record(&mut bytes, SST, SST, &sst);
        }
        Source::InlineRich => {
            // RSTRING uses a trailing run count/array after the Unicode string.
            let mut body = first(&bytes, LABELSST).1[..6].to_vec();
            body.extend([2, 0, 1, 0xe5, 0x65, 0x2c, 0x67, 1, 0, 1, 0]);
            body.extend(ifnt.to_le_bytes());
            replace_record(&mut bytes, LABELSST, RSTRING, &body);
            replace_record(&mut bytes, SST, SST, &[0; 8]);
        }
    }
    store_stream(path, &bytes);
}

fn store_stream(path: &Path, bytes: &[u8]) {
    cfb::open_rw(path)
        .unwrap()
        .create_stream("/Workbook")
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

// Resolve the coordinates, shared strings and font indices independently of sheetcore.
// These short fixtures fit in a single SST record. RSTRING and LABELSST are equivalent
// when their character ranges and resolved FONT records have the same properties.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Text {
    value: String,
    // Per UTF-16 code unit, so equivalent run boundaries compare equal.
    styles: Vec<(u8, bool)>,
    phonetic: Option<(Vec<u8>, Vec<u8>)>, // format/ranges with ifnt cleared, resolved FONT
}

fn take<'a>(data: &mut &'a [u8], n: usize) -> &'a [u8] {
    let (value, rest) = data.split_at(n);
    *data = rest;
    value
}

fn read_word(data: &mut &[u8]) -> usize {
    usize::from(word(take(data, 2), 0))
}

fn dword(data: &[u8]) -> usize {
    u32::from_le_bytes(data[..4].try_into().unwrap()) as usize
}

fn read_text(data: &mut &[u8], fonts: &[&[u8]], inline: bool) -> Text {
    let font = |index| fonts[index - usize::from(index >= 5)];
    let count = read_word(data);
    let flags = take(data, 1)[0];
    let mut runs = if flags & 8 != 0 { read_word(data) } else { 0 };
    let ext_len = if flags & 4 != 0 {
        dword(take(data, 4))
    } else {
        0
    };
    let value = if flags & 1 == 0 {
        take(data, count).iter().map(|&b| char::from(b)).collect()
    } else {
        String::from_utf16(
            &take(data, 2 * count)
                .chunks_exact(2)
                .map(|b| word(b, 0))
                .collect::<Vec<_>>(),
        )
        .unwrap()
    };
    if inline {
        runs = read_word(data);
    }
    let mut styles = vec![(0, false); count];
    for _ in 0..runs {
        let start = read_word(data);
        let f = font(read_word(data));
        styles[start..].fill((f[10], word(f, 6) >= 700));
    }
    let phonetic = (ext_len != 0).then(|| {
        let mut ext = take(data, ext_len).to_vec();
        let f = font(usize::from(word(&ext, 4))).to_vec();
        ext[4..6].fill(0);
        (ext, f)
    });
    Text {
        value,
        styles,
        phonetic,
    }
}

fn texts(path: &Path, sheet: usize) -> BTreeMap<(u16, u16), Text> {
    let stream = workbook_stream(path);
    let globals: Vec<_> = records(&stream).take_while(|r| r.1 != 10).collect();
    let fonts: Vec<_> = globals
        .iter()
        .filter(|r| r.1 == FONT)
        .map(|r| r.2)
        .collect();
    let offset = dword(
        globals
            .iter()
            .filter(|r| r.1 == BOUNDSHEET)
            .nth(sheet)
            .unwrap()
            .2,
    );
    let mut sst = Vec::new();
    if let Some(r) = globals.iter().find(|r| r.1 == SST) {
        let mut data = &r.2[8..];
        for _ in 0..dword(&r.2[4..]) {
            sst.push(read_text(&mut data, &fonts, false));
        }
    }
    records(&stream[offset..])
        .take_while(|r| r.1 != 10)
        .filter_map(|(_, tag, b)| {
            let text = match tag {
                0x0204 => read_text(&mut &b[6..], &fonts, false), // unique inline LABEL
                LABELSST => sst[dword(&b[6..])].clone(),
                RSTRING => read_text(&mut &b[6..], &fonts, true),
                _ => return None,
            };
            Some(((word(b, 0), word(b, 2)), text))
        })
        .collect()
}

fn check_original(source: Source) {
    use structural::Structural::{InsertCols, InsertRows};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("original.xls");
    fixture(&path, source);
    let expected = texts(&path, 0)[&(0, 0)].clone();
    let (mut book, diagnostics) = xlsx::load_diag(&path).unwrap();
    assert!(
        !diagnostics.has_fatal(),
        "{source:?}: {}",
        diagnostics.summary()
    );
    // 42 was stored as an RK. PI needs a full NUMBER and the inserts also change layout.
    book.sheets[0].set(0, 1, cell(Value::Number(std::f64::consts::PI)));
    structural::apply_structural_wb(&mut book, 0, &InsertCols { at: 0, n: 2 });
    let op = InsertRows { at: 0, n: 3 };
    let before = undo::snapshot_structure(&book, 0, &op);
    structural::apply_structural_wb(&mut book, 0, &op);
    let after = before.capture_after(&book);
    let mut history = undo::UndoStack::new();
    history.push_structure("insert rows", before, after, (0, 0, 0));
    let inserted = dir.path().join("inserted.xls");
    xlsx::save_atomic(&inserted, &book).unwrap();
    assert_eq!(
        texts(&inserted, 0)[&(3, 2)],
        expected,
        "{source:?} after insert"
    );
    history.undo_workbook(&mut book, |_, _, _, _| true).unwrap();
    xlsx::save_atomic(&path, &book).unwrap();
    assert_eq!(texts(&path, 0)[&(0, 2)], expected, "{source:?} after undo");
    // Reopen after the first full rewrite, then move a live source cell and Save As.
    let mut book = xlsx::load(&path).unwrap();
    structural::move_rows_wb(&mut book, 0, 0, 1, 5);
    let copy = dir.path().join("copy.xls");
    let original = std::fs::read(&path).unwrap();
    xlsx::save_atomic(&copy, &book).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), original);
    assert_eq!(texts(&copy, 0)[&(4, 2)], expected, "{source:?} after move");
    let mut reopened = xlsx::load(&copy).unwrap();
    assert_eq!(
        reopened.sheets[0].value(4, 3),
        Value::Number(std::f64::consts::PI)
    );
    reopened.sheets[0].set(
        70,
        8,
        cell(Value::Text("longer than the source record".into())),
    );
    xlsx::save_atomic(&copy, &reopened).unwrap();
    assert_eq!(
        texts(&copy, 0)[&(4, 2)],
        expected,
        "{source:?} after second rewrite"
    );
    check_excel(&copy, &format!("{source:?}"));
}

#[test]
fn rebuilding_after_structural_edits_preserves_each_original_character_format() {
    for source in [
        Source::DoubleUnderline,
        Source::Phonetic,
        Source::InlineRich,
    ] {
        check_original(source);
    }
}

#[test]
fn authored_bold_over_a_phonetic_string_preserves_both_guides() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("guides.xls");
    fixture(&path, Source::Phonetic);
    let expected = texts(&path, 0)[&(0, 0)].phonetic.clone().unwrap();
    let mut book = xlsx::load(&path).unwrap();
    book.sheets[0].rich.insert(
        (0, 0),
        vec![
            RichRun::plain("日"),
            RichRun {
                bold: true,
                ..RichRun::plain("本")
            },
        ],
    );
    book.sheets[0].rich_dirty = true;
    xlsx::save_atomic(&path, &book).unwrap();
    let actual = &texts(&path, 0)[&(0, 0)];
    assert_eq!(actual.styles, [(0, false), (0, true)]);
    assert_eq!(actual.phonetic.as_ref(), Some(&expected));
    check_excel(&path, "StyledPhonetic");
}

#[test]
fn editing_bold_on_the_same_source_run_preserves_its_double_underline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("double.xls");
    fixture(&path, Source::DoubleUnderline);
    let mut book = xlsx::load(&path).unwrap();
    // Editing the neighboring first run is unambiguous and must succeed.
    book.sheets[0].rich.get_mut(&(0, 0)).unwrap()[0].bold = true;
    book.sheets[0].rich_dirty = true;
    xlsx::save_atomic(&path, &book).unwrap();
    assert_eq!(texts(&path, 0)[&(0, 0)].styles, [(0, true), (2, false)]);

    let mut book = xlsx::load(&path).unwrap();
    let run = &mut book.sheets[0].rich.get_mut(&(0, 0)).unwrap()[1];
    run.bold = true;
    run.italic = true;
    run.strikethrough = true;
    book.sheets[0].rich_dirty = true;
    xlsx::save_atomic(&path, &book).unwrap();
    assert_eq!(texts(&path, 0)[&(0, 0)].styles, [(0, true), (2, true)]);
    let saved = xlsx::load(&path).unwrap();
    let runs = &saved.sheets[0].rich[&(0, 0)];
    assert!(!runs[0].italic && !runs[0].strikethrough);
    assert!(runs[1].italic && runs[1].strikethrough);
    check_excel(&path, "EditedDouble");
}

/// Resolve every FormatRun in the first (short, non-phonetic) SST entry without
/// using sheetcore's text reader. The FONT bytes retain charset, font options
/// and underline detail that RichRun itself cannot express.
fn first_format_fonts(path: &Path) -> Vec<(u16, Vec<u8>)> {
    let stream = workbook_stream(path);
    let fonts: Vec<_> = records(&stream)
        .take_while(|r| r.1 != 10)
        .filter(|r| r.1 == FONT)
        .map(|r| r.2)
        .collect();
    let sst = first(&stream, SST).1;
    let flags = sst[10];
    assert_eq!(flags & 12, 8);
    let count = usize::from(word(sst, 8));
    let nr = usize::from(word(sst, 11));
    let offset = 13 + count * (1 + usize::from(flags & 1));
    sst[offset..offset + 4 * nr]
        .chunks_exact(4)
        .map(|run| {
            let idx = usize::from(word(run, 2));
            (word(run, 0), fonts[idx - usize::from(idx > 4)].to_vec())
        })
        .collect()
}

#[test]
fn merging_original_font_ranges_preserves_the_special_font_in_its_own_range() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("merged.xls");
    fixture(&path, Source::DoubleUnderline);
    let original = first_format_fonts(&path);
    let mut book = xlsx::load(&path).unwrap();
    book.sheets[0].rich.insert(
        (0, 0),
        vec![RichRun {
            bold: true,
            ..RichRun::plain("日本")
        }],
    );
    book.sheets[0].rich_dirty = true;
    xlsx::save_atomic(&path, &book).unwrap();
    assert_eq!(texts(&path, 0)[&(0, 0)].styles, [(0, true), (2, true)]);
    let actual = first_format_fonts(&path);
    assert_eq!(actual.iter().map(|r| r.0).collect::<Vec<_>>(), [0, 1]);
    let mut expected = original[0].1.clone();
    expected[6..8].copy_from_slice(&700u16.to_le_bytes());
    assert_eq!(actual[1].1, expected);
}

#[test]
fn a_merged_style_spans_two_distinct_hidden_fonts_without_reassigning_either() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two-original-fonts.xls");
    let mut book = Workbook::new_blank();
    book.sheets[0].set(0, 0, cell(Value::text("🌱甲乙丙")));
    let mut runs = Vec::new();
    for (name, text) in [("Arial", "🌱甲"), ("等线", "乙丙")] {
        runs.push(RichRun {
            font: Some(name.into()),
            underline: true,
            ..RichRun::plain(text)
        });
    }
    book.sheets[0].rich.insert((0, 0), runs);
    xls_write::write(&path, &book).unwrap();
    let mut bytes = workbook_stream(&path);
    let (_, sst) = first(&bytes, SST);
    assert_eq!(word(sst, 11), 2);
    let font_ids = [word(sst, sst.len() - 6), word(sst, sst.len() - 2)];
    for (i, id) in font_ids.into_iter().enumerate() {
        let physical = usize::from(id) - usize::from(id > 4);
        let at = records(&bytes)
            .filter(|r| r.1 == FONT)
            .nth(physical)
            .unwrap()
            .0
            + 4;
        bytes[at + 10] = [2, 0x21][i];
        bytes[at + 12] = [0x80, 0x86][i];
    }
    store_stream(&path, &bytes);
    let mut expected = first_format_fonts(&path);
    assert_eq!(expected.iter().map(|r| r.0).collect::<Vec<_>>(), [0, 3]);
    assert_ne!(expected[0].1, expected[1].1);
    for (_, font) in &mut expected {
        font[2] |= 2;
    }
    let mut book = xlsx::load(&path).unwrap();
    book.sheets[0].rich.insert(
        (0, 0),
        vec![RichRun {
            italic: true,
            ..RichRun::plain("🌱甲乙丙")
        }],
    );
    book.sheets[0].rich_dirty = true;
    xlsx::save_atomic(&path, &book).unwrap();
    assert_eq!(first_format_fonts(&path), expected);
}

#[test]
fn explicit_weight_edits_and_undo_preserve_adjacent_nonstandard_fonts() {
    use sheetcore::tx::{CellRichDelta, TxCommit};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("weights.xls");
    let word_text = "甲𠀋乙";
    let mut book = Workbook::new_blank();
    book.sheets[0].set(0, 0, cell(Value::text(word_text)));
    let runs = [("甲", "Arial"), ("𠀋", "等线"), ("乙", "Arial")].map(|(text, name)| RichRun {
        font: Some(name.into()),
        underline: true,
        ..RichRun::plain(text)
    });
    book.sheets[0].rich.insert((0, 0), runs.to_vec());
    xls_write::write(&path, &book).unwrap();

    let mut bytes = workbook_stream(&path);
    let (_, sst) = first(&bytes, SST);
    assert_eq!(word(sst, 11), 3);
    let ids = [word(sst, sst.len() - 10), word(sst, sst.len() - 6)];
    assert_eq!(ids[0], word(sst, sst.len() - 2));
    for (id, weight) in ids.into_iter().zip([500u16, 800]) {
        let slot = usize::from(id) - usize::from(id > 4);
        let at = records(&bytes).filter(|r| r.1 == FONT).nth(slot).unwrap().0 + 4;
        bytes[at + 6..at + 8].copy_from_slice(&weight.to_le_bytes());
        bytes[at + 10] = 2;
        bytes[at + 12] = 0x86;
    }
    store_stream(&path, &bytes);
    let original = first_format_fonts(&path);
    assert_eq!(
        original
            .iter()
            .map(|(i, f)| (*i, word(f, 6)))
            .collect::<Vec<_>>(),
        [(0, 500), (1, 800), (3, 500)]
    );
    let donor = xlsx::load(&path).unwrap();
    let original_runs = &donor.sheets[0].rich[&(0, 0)];
    assert_eq!(
        original_runs.iter().map(|r| r.bold).collect::<Vec<_>>(),
        [false, true, false]
    );

    for (i, weight) in [(0, 700u16), (1, 400)] {
        let mut book = donor.clone();
        let sh = &mut book.sheets[0];
        let runs = sh.rich.get_mut(&(0, 0)).unwrap();
        runs[i].bold = !runs[i].bold;
        let after = runs.clone();
        sh.rich_dirty = true;
        let value = sh.get(0, 0).unwrap().into_owned();
        let mut history = undo::UndoStack::new();
        history.push_tx(
            TxCommit::from_cell_batch(
                "粗体",
                (0, 0, 0),
                Vec::new(),
                vec![(0, sh.identity)],
                vec![CellRichDelta {
                    sheet: 0,
                    row: 0,
                    col: 0,
                    before_cell: value.clone(),
                    after_cell: value,
                    before_runs: Some(original_runs.clone()),
                    after_runs: Some(after),
                }],
                Vec::new(),
                false,
            )
            .with_effects(Default::default()),
        );
        let output = dir.path().join(format!("edited-{i}.xls"));
        xlsx::save_atomic(&output, &book).unwrap();
        let mut expected = original.clone();
        expected[i].1[6..8].copy_from_slice(&weight.to_le_bytes());
        assert_eq!(first_format_fonts(&output), expected);
        history.undo_workbook(&mut book, |_, _, _, _| true).unwrap();
        let reverted = dir.path().join(format!("undo-{i}.xls"));
        xlsx::save_atomic(&reverted, &book).unwrap();
        assert_eq!(first_format_fonts(&reverted), original);
        history.redo_workbook(&mut book, |_, _, _, _| true).unwrap();
        let reapplied = dir.path().join(format!("redo-{i}.xls"));
        xlsx::save_atomic(&reapplied, &book).unwrap();
        assert_eq!(first_format_fonts(&reapplied), expected);
    }
    for bold in [false, true] {
        let mut book = donor.clone();
        book.sheets[0].rich.insert(
            (0, 0),
            vec![RichRun {
                italic: true,
                bold,
                ..RichRun::plain(word_text)
            }],
        );
        book.sheets[0].rich_dirty = true;
        let output = dir.path().join(format!("merged-{bold}.xls"));
        xlsx::save_atomic(&output, &book).unwrap();
        let mut expected = original.clone();
        for (_, font) in &mut expected {
            font[2] |= 2;
        }
        assert_eq!(first_format_fonts(&output), expected);
    }
}

#[test]
fn cow_paste_undo_preserves_authored_source_runs_and_rejects_same_cell_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("donor.xls");
    for kind in [Source::DoubleUnderline, Source::Phonetic] {
        fixture(&path, kind);
        let donor = xlsx::load(&path).unwrap();
        let source = donor.sheet(0).get(0, 0).unwrap().into_owned();
        let plain = cell(source.value.without_character_formatting());
        let mut book = Workbook::new_blank();
        let sh = book.sheet_mut(0);
        let pos = (1, 1);
        sh.set(1, 1, source.clone());
        if let Some(runs) = sh.rich.get_mut(&pos) {
            runs.last_mut().unwrap().italic = true;
        }
        let authored = sh.rich.get(&pos).cloned();
        let before = sh.clone();
        sh.set(1, 1, plain.clone());
        sh.dv.push(sheetcore::dv::DataValidation {
            ranges: vec![(1, 1, 1, 1)], ..Default::default()
        });
        let after_validations = sh.dv.clone();
        let mut undo = undo::UndoStack::new();
        undo.push_cow_batch("paste", 0, &before, sh, (0, 1, 1));

        let foreign = vec![RichRun { bold: true, ..RichRun::plain("日本") }];
        sh.rich.insert(pos, foreign.clone());
        assert!(undo.undo_workbook(&mut book, |_, _, _, _| true).is_none());
        assert_eq!(book.sheet(0).rich.get(&pos), Some(&foreign));
        assert!(book.sheet(0).get(1, 1).unwrap().same_input(&plain));
        assert_eq!(book.sheet(0).dv, after_validations);
        book.sheet_mut(0).rich.remove(&pos);

        // Changing a different cell forces the per-cell setter path.
        book.sheet_mut(0).set(200, 5, cell(Value::Number(14.)));
        assert_eq!(undo.undo_workbook(&mut book, |_, _, _, _| true).unwrap().skipped, 0);
        assert!(book.sheet(0).get(1, 1).unwrap().same_input(&source));
        assert_eq!(book.sheet(0).rich.get(&pos), authored.as_ref());
        assert!(book.sheet(0).dv.is_empty());

        book.sheet_mut(0).rich.insert(pos, foreign.clone());
        assert!(undo.redo_workbook(&mut book, |_, _, _, _| true).is_none());
        assert_eq!(book.sheet(0).rich.get(&pos), Some(&foreign));
        assert!(book.sheet(0).get(1, 1).unwrap().same_input(&source));
        assert!(book.sheet(0).dv.is_empty());
        let sh = book.sheet_mut(0);
        if let Some(runs) = authored { sh.rich.insert(pos, runs); } else { sh.rich.remove(&pos); }
        assert_eq!(undo.redo_workbook(&mut book, |_, _, _, _| true).unwrap().skipped, 0);
        assert_eq!(book.sheet(0).value(200, 5), Value::Number(14.));
        assert!(book.sheet(0).get(1, 1).unwrap().same_input(&plain));
        assert!(book.sheet(0).rich.get(&pos).is_none());
        assert_eq!(book.sheet(0).dv, after_validations);

        // Without the validation dependency, an independent numeric cell can
        // still replay; a conflict excludes both input and runs on the first.
        let sh = book.sheet_mut(0);
        *sh = before;
        let undo_before = sh.clone();
        sh.set(1, 1, plain.clone());
        sh.set(2, 1, cell(Value::Number(7.)));
        let mut undo = undo::UndoStack::new();
        undo.push_cow_batch("paste cells", 0, &undo_before, sh, (0, 1, 1));
        sh.rich.insert(pos, foreign.clone());
        assert_eq!(undo.undo_workbook(&mut book, |_, _, _, _| true).unwrap().skipped, 1);
        assert_eq!(book.sheet(0).value(2, 1), Value::Empty);
        assert!(book.sheet(0).get(1, 1).unwrap().same_input(&plain));
        assert_eq!(book.sheet(0).rich.get(&pos), Some(&foreign));
        undo.redo_workbook(&mut book, |_, _, _, _| true).unwrap();
        assert_eq!(book.sheet(0).value(2, 1), Value::Number(7.));
        assert!(book.sheet(0).get(1, 1).unwrap().same_input(&plain));
        assert_eq!(book.sheet(0).rich.get(&pos), Some(&foreign));

        let sh = book.sheet_mut(0);
        *sh = undo_before.clone();
        sh.set(1, 1, plain.clone());
        let mut undo = undo::UndoStack::new();
        undo.push_cow_batch("one cell", 0, &undo_before, sh, (0, 1, 1));
        sh.rich.insert(pos, foreign.clone());
        assert_eq!(undo.undo_workbook(&mut book, |_, _, _, _| true).unwrap().skipped, 1);
        assert!(!undo.can_redo());
        assert!(book.sheet(0).get(1, 1).unwrap().same_input(&plain));
        assert_eq!(book.sheet(0).rich.get(&pos), Some(&foreign));
    }
}

#[test]
fn cow_format_only_history_guards_source_identity_when_projected_runs_match() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fonts.xls");
    fixture(&path, Source::DoubleUnderline);
    let original = xlsx::load(&path).unwrap();
    let mut stream = workbook_stream(&path);
    let (_, sst) = first(&stream, SST);
    let id = usize::from(word(sst, sst.len() - 2));
    let (at, _, _) = records(&stream).filter(|r| r.1 == FONT).nth(id - usize::from(id > 4)).unwrap();
    stream[at + 4 + 12] = if stream[at + 4 + 12] == 0x80 { 0x86 } else { 0x80 };
    store_stream(&path, &stream);
    let other = xlsx::load(&path).unwrap();
    let foreign = other.sheet(0).get(0, 0).unwrap().into_owned();
    let source = original.sheet(0).get(0, 0).unwrap().into_owned();
    assert!(!source.same_input(&foreign));
    assert_eq!(original.sheet(0).rich.get(&(0, 0)), other.sheet(0).rich.get(&(0, 0)));
    for (mixed, redo, replace_source, overwrite_number) in [
        (false, false, true, false), (true, false, true, false),
        (false, true, true, false), (true, true, true, false),
        (true, false, true, true), (true, true, true, true),
        (true, false, false, true), (true, true, false, true),
    ] {
        let mut book = original.clone();
        let sh = book.sheet_mut(0);
        let pos = (0, 0);
        sh.rich.get_mut(&pos).unwrap().last_mut().unwrap().bold = true;
        let before = sh.clone();
        sh.rich.get_mut(&pos).unwrap().last_mut().unwrap().bold = false;
        if mixed { sh.set(1, 1, cell(Value::Number(3.))); }
        let mut undo = undo::UndoStack::new();
        undo.push_cow_batch("font", 0, &before, sh, (0, 0, 0));
        if redo { undo.undo_workbook(&mut book, |_, _, _, _| true).unwrap(); }
        let sh = book.sheet_mut(0);
        let expected = sh.rich[&pos].clone();
        if replace_source {
            sh.set(0, 0, foreign.clone());
            sh.rich.insert(pos, expected.clone());
        }
        if overwrite_number { sh.set(1, 1, cell(Value::Number(8.))); }
        let result = if redo { undo.redo_workbook(&mut book, |_, _, _, _| true) }
                     else { undo.undo_workbook(&mut book, |_, _, _, _| true) };
        assert_eq!(result.unwrap().skipped, usize::from(replace_source) + usize::from(overwrite_number));
        if replace_source {
            assert!(book.sheet(0).get(0, 0).unwrap().same_input(&foreign));
            assert_eq!(book.sheet(0).rich.get(&pos), Some(&expected));
        } else {
            assert!(book.sheet(0).get(0, 0).unwrap().same_input(&source));
            let mut restored = expected;
            restored.last_mut().unwrap().bold = !redo;
            assert_eq!(book.sheet(0).rich.get(&pos), Some(&restored));
        }
        if mixed {
            let number = if overwrite_number { Value::Number(8.) } else if redo { Value::Number(3.) } else { Value::Empty };
            assert_eq!(book.sheet(0).value(1, 1), number);
        }
        if replace_source && (!mixed || overwrite_number) && !redo {
            assert!(!undo.can_redo());
        }
    }
}

#[test]
fn clearing_the_only_special_underline_can_reopen_as_an_ordinary_run() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("removed-double.xls");
    fixture(&path, Source::DoubleUnderline);
    let original = first_format_fonts(&path)[0].1.clone();
    let mut book = xlsx::load(&path).unwrap();
    book.sheets[0].rich.get_mut(&(0, 0)).unwrap()[1].underline = false;
    book.sheets[0].rich_dirty = true;
    xlsx::save_atomic(&path, &book).unwrap();
    let mut expected = original;
    expected[2] &= !0x04;
    expected[10] = 0;
    assert_eq!(first_format_fonts(&path), vec![(1, expected)]);
    assert_eq!(texts(&path, 0)[&(0, 0)].styles, [(0, false), (0, false)]);
    let saved = xlsx::load(&path).unwrap();
    assert!(!saved.sheets[0].rich[&(0, 0)][1].underline);
}

#[test]
fn splitting_a_special_font_preserves_its_raw_bits_and_utf16_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("split.xls");
    let mut book = Workbook::new_blank();
    book.sheets[0].set(0, 0, cell(Value::text("🌱日𠀋本")));
    book.sheets[0].rich.insert(
        (0, 0),
        vec![
            RichRun::plain("🌱"),
            RichRun {
                underline: true,
                font: Some("Arial".into()),
                ..RichRun::plain("日𠀋本")
            },
        ],
    );
    xls_write::write(&path, &book).unwrap();
    let mut raw = workbook_stream(&path);
    let (_, sst) = first(&raw, SST);
    let index = usize::from(word(sst, sst.len() - 2));
    let at = records(&raw)
        .filter(|r| r.1 == FONT)
        .nth(index - usize::from(index > 4))
        .unwrap()
        .0
        + 4;
    raw[at + 2] |= 0x10; // outline
    raw[at + 10] = 0x22; // double accounting underline
    raw[at + 12] = 0x80; // Shift-JIS charset
    store_stream(&path, &raw);
    let source_font = first_format_fonts(&path)[0].1.clone();
    let model = xlsx::load(&path).unwrap();
    for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 6) {
        let mut rng = stress::Rng::new(seed);
        let mut book = model.clone();
        let runs = book.sheets[0].rich.get_mut(&(0, 0)).unwrap();
        let source = runs.pop().unwrap();
        let rgb = [rng.next() as u8, rng.next() as u8, rng.next() as u8];
        let size = 12.0 + rng.below(60) as f32 * 0.25;
        let name = if rng.below(2) == 0 {
            "Arial Unicode MS"
        } else {
            "等线"
        };
        let vertical = 1 + rng.below(2) as u8;
        runs.push(RichRun {
            text: "日".into(),
            ..source.clone()
        });
        runs.push(RichRun {
            text: "𠀋".into(),
            bold: true,
            italic: true,
            strikethrough: true,
            vert_align: vertical,
            color: Some(rgb),
            size: Some(size),
            font: Some(name.into()),
            ..source.clone()
        });
        runs.push(RichRun {
            text: "本".into(),
            ..source
        });
        book.sheets[0].rich_dirty = true;
        let output = dir.path().join("written.xls");
        xls_write::write(&output, &book).unwrap();
        let actual = first_format_fonts(&output);
        assert_eq!(
            actual.iter().map(|r| r.0).collect::<Vec<_>>(),
            [2, 3, 5],
            "seed {seed}"
        );
        assert_eq!(actual[0].1, source_font);
        assert_eq!(actual[2].1, source_font);
        let b = &actual[1].1;
        assert_eq!(word(b, 0), (size * 20.) as u16);
        assert_eq!(b[2], source_font[2] | 0x0a);
        assert_eq!(b[3], source_font[3]);
        assert_eq!(word(b, 6), 700);
        assert_eq!(word(b, 8), u16::from(vertical));
        assert_eq!(&b[10..14], &source_font[10..14]);
        let bytes = workbook_stream(&output);
        let palette = first(&bytes, 0x92).1;
        let offset = 2 + 4 * (usize::from(word(b, 4)) - 8);
        assert_eq!(&palette[offset..offset + 3], &rgb);
        let actual_name = if b[15] == 0 {
            b[16..].iter().map(|&c| char::from(c)).collect()
        } else {
            String::from_utf16(
                &b[16..]
                    .chunks_exact(2)
                    .map(|c| word(c, 0))
                    .collect::<Vec<_>>(),
            )
            .unwrap()
        };
        assert_eq!(actual_name, name);
        let loaded = xlsx::load(&output).unwrap();
        let authored = &loaded.sheets[0].rich[&(0, 0)][2];
        assert_eq!(authored.text, "𠀋");
        assert_eq!(authored.color, Some(rgb));
        assert_eq!(authored.size, Some(size));
        if seed == 0 {
            xlsx::save_atomic(&path, &book).unwrap();
            assert_eq!(first_format_fonts(&path), actual);
        }
    }
}

#[test]
fn source_fonts_cannot_be_assigned_to_replacement_text_of_the_same_length() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("different.xls");
    fixture(&path, Source::DoubleUnderline);
    let initial = std::fs::read(&path).unwrap();
    let mut book = xlsx::load(&path).unwrap();
    book.sheets[0].rich.get_mut(&(0, 0)).unwrap()[1].text = "木".into();
    book.sheets[0].rich_dirty = true;
    assert!(xlsx::save_atomic(&path, &book).is_err());
    assert_eq!(std::fs::read(path).unwrap(), initial);
}

#[test]
fn dictionary_and_sheet_copies_keep_equal_text_with_distinct_source_fonts_and_guides() {
    let dir = tempfile::tempdir().unwrap();
    let mut target = Workbook::new_blank();
    let mut expected = Vec::new();
    for (i, kind) in [
        Source::DoubleUnderline,
        Source::NativeRich,
        Source::Phonetic,
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.path().join(format!("source-{i}.xls"));
        fixture(&path, kind);
        let donor = xlsx::load(&path).unwrap();
        let mut copy = donor.sheets[0].clone();
        copy.name = format!("Import{i}");
        assert!(sheet_ops::insert_sheet(&mut target, i + 1, copy));
        expected.push(texts(&path, 0)[&(0, 0)].clone());
    }
    let plain = Text {
        value: "日本".into(),
        styles: vec![(0, false); 2],
        phonetic: None,
    };
    // Exceed the 32-row sparse text threshold in a single column of a single page.
    for row in 0u32..80 {
        let kind = row as usize % 4;
        if kind == 3 {
            target.sheets[0].set(row, 0, cell(Value::Text("日本".into())));
        } else {
            let copied = copy_cell(&target.sheets[kind + 1], (0, 0));
            paste_cell(&mut target.sheets[0], (row as u16, 0), copied);
        }
    }
    let path = dir.path().join("combined.xls");
    xlsx::save_atomic(&path, &target).unwrap();
    let seen = texts(&path, 0);
    for row in 0..80 {
        assert_eq!(
            &seen[&(row, 0)],
            expected.get(row as usize % 4).unwrap_or(&plain),
            "row {row}"
        );
    }
    // Replace with identical display text via controlled editing API. Sources must travel
    // with the incoming value even when logical comparison reports equality.
    let mut reopened = xlsx::load(&path).unwrap();
    let double = reopened.sheets[1].value(0, 0);
    reopened.sheets[1].set(0, 0, cell(Value::Text("日本".into())));
    assert!(!reopened.sheets[1].rich.contains_key(&(0, 0)));
    assert!(reopened.sheets[1].rich_dirty);
    reopened.sheets[2].set(0, 0, cell(double.clone()));
    assert!(reopened.sheets[2].rich.contains_key(&(0, 0)));
    assert!(reopened.sheets[2].edited);
    // B1 on Import2 was a number and had neither rich runs nor a source resource.
    reopened.sheets[3].set(0, 1, cell(double));
    assert!(reopened.sheets[3].rich.contains_key(&(0, 1)));
    assert!(reopened.sheets[3].rich_dirty);
    assert_eq!(reopened.sheets[2].rich.get(&(0, 0)), reopened.sheets[3].rich.get(&(0, 1)));
    xlsx::save_atomic(&path, &reopened).unwrap();
    assert_eq!(texts(&path, 0), seen);
    assert_eq!(texts(&path, 1)[&(0, 0)], plain);
    assert_eq!(texts(&path, 2)[&(0, 0)], expected[0]);
    assert_eq!(texts(&path, 3)[&(0, 0)], expected[2]);
    assert_eq!(texts(&path, 3)[&(0, 1)], expected[0]);
    check_excel(&path, "Combined");
}

fn check_excel(path: &Path, scenario: &str) {
    if std::env::var("CELLAN_TEST_EXCEL_BIFF8").as_deref() != Ok("1") {
        return;
    }
    let isolated = path.parent().unwrap();
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/biff8_rich_source_excel.ps1");
    let output = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(script)
        .arg(path)
        .arg(scenario)
        .env("TEMP", isolated)
        .env("TMP", isolated)
        .env("LOCALAPPDATA", isolated)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "Excel {scenario}: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    println!("{}", String::from_utf8_lossy(&output.stdout));
}

#[test]
fn externally_replaced_rich_original_is_never_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("original.xls");
    fixture(&path, Source::DoubleUnderline);
    let mut stale = xlsx::load(&path).unwrap();
    stale.sheets[0].set(9, 3, cell(Value::Number(14.5)));
    let changed = dir.path().join("new-version.xls");
    fixture(&changed, Source::Phonetic);
    let bytes = std::fs::read(&changed).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    assert!(xlsx::save_atomic(&path, &stale).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn an_inline_run_with_a_missing_font_keeps_the_original_file_protected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing-font.xls");
    fixture(&path, Source::InlineRich);
    let mut bytes = workbook_stream(&path);
    let (at, body) = first(&bytes, RSTRING);
    let ifnt = at + 4 + body.len() - 2;
    // Simulate a lost FONT in a recoverable workbook, leaving all record lengths intact.
    bytes[ifnt..ifnt + 2].copy_from_slice(&255u16.to_le_bytes());
    store_stream(&path, &bytes);
    let original = std::fs::read(&path).unwrap();
    if let Ok((mut book, diag)) = xlsx::load_diag(&path) {
        assert!(diag.has_fatal(), "{}", diag.summary());
        structural::apply_structural_wb(
            &mut book,
            0,
            &structural::Structural::InsertRows { at: 0, n: 1 },
        );
        assert!(xlsx::save_atomic(&path, &book).is_err());
    }
    assert_eq!(std::fs::read(&path).unwrap(), original);
}

#[test]
fn seeded_cross_sheet_edits_retain_the_character_format_at_each_coordinate() {
    let dir = tempfile::tempdir().unwrap();
    let mut donors = Vec::new();
    let mut formats = Vec::new();
    for source in [
        Source::DoubleUnderline,
        Source::InlineRich,
        Source::Phonetic,
    ] {
        let path = dir.path().join(format!("{source:?}.xls"));
        fixture(&path, source);
        let book = xlsx::load(&path).unwrap();
        donors.push(copy_cell(&book.sheets[0], (0, 0)));
        formats.push(texts(&path, 0)[&(0, 0)].clone());
    }
    donors.push((cell(Value::Text("日本".into())), None));
    formats.push(Text {
        value: "日本".into(),
        styles: vec![(0, false); 2],
        phonetic: None,
    });
    for seed in 0..stress::count("CELLAN_STRESS_SEEDS", 4) {
        let mut rng = stress::Rng::new(seed);
        let mut book = Workbook::new_blank();
        book.sheets.push(sheetcore::Sheet::new("Copy"));
        let mut expected = [BTreeMap::new(), BTreeMap::new()];
        for (kind, donor) in donors.iter().enumerate() {
            let pos = (kind as u16, 0u16);
            paste_cell(&mut book.sheets[0], pos, donor.clone());
            expected[0].insert(pos, kind);
        }
        let steps = 7 + rng.below(7);
        for step in 0..steps {
            let sheet = rng.below(2);
            let dest = (rng.below(9) as u16, rng.below(4) as u16);
            match rng.below(4) {
                0 if !expected[1 - sheet].is_empty() => {
                    let from = 1 - sheet;
                    let (&pos, &kind) = expected[from]
                        .iter()
                        .nth(rng.below(expected[from].len()))
                        .unwrap();
                    let copied = copy_cell(&book.sheets[from], pos);
                    paste_cell(&mut book.sheets[sheet], dest, copied);
                    expected[sheet].insert(dest, kind);
                }
                1 => {
                    structural::apply_structural_wb(
                        &mut book,
                        sheet,
                        &structural::Structural::InsertRows {
                            at: dest.0.into(),
                            n: 1,
                        },
                    );
                    expected[sheet] = std::mem::take(&mut expected[sheet])
                        .into_iter()
                        .map(|((r, c), kind)| ((r + u16::from(r >= dest.0), c), kind))
                        .collect();
                }
                2 => {
                    book.sheets[sheet].set(
                        dest.0.into(),
                        dest.1.into(),
                        cell(Value::Number(step as f64 + 0.125)),
                    );
                    expected[sheet].remove(&dest);
                }
                _ => {
                    let kind = rng.below(donors.len());
                    paste_cell(&mut book.sheets[sheet], dest, donors[kind].clone());
                    expected[sheet].insert(dest, kind);
                }
            }
            if step == steps / 2 || step + 1 == steps {
                let path = dir.path().join(format!("case-{seed}-{step}.xls"));
                xlsx::save_atomic(&path, &book)
                    .unwrap_or_else(|e| panic!("seed {seed}, step {step}: {e:#}"));
                for (i, sheet) in expected.iter().enumerate() {
                    let actual = texts(&path, i);
                    assert_eq!(
                        actual.len(),
                        sheet.len(),
                        "seed {seed}, step {step}, sheet {i}"
                    );
                    for (pos, &kind) in sheet {
                        assert_eq!(
                            &actual[pos], &formats[kind],
                            "seed {seed}, step {step}, sheet {i}, {pos:?}"
                        );
                    }
                }
                book = xlsx::load(&path).unwrap();
            }
        }
    }
}

#[cfg(windows)]
#[test]
#[ignore = "isolated test process for the Office-enabled desktop configuration"]
fn enabling_office_still_opens_supported_character_formats_natively() {
    sheetcore::office_compat::enable();
    let dir = tempfile::tempdir().unwrap();
    for source in [
        Source::DoubleUnderline,
        Source::Phonetic,
        Source::InlineRich,
    ] {
        let path = dir.path().join(format!("{source:?}.xls"));
        fixture(&path, source);
        let book = xlsx::load(&path).unwrap();
        assert!(
            book.office_source
                .as_ref()
                .is_some_and(|s| s.is_fast_native()),
            "{source:?}"
        );
    }
}

#[test]
fn newly_exported_supported_runs_remain_editable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.xls");
    fixture(&path, Source::NativeRich);
    let (mut book, diag) = xlsx::load_diag(&path).unwrap();
    assert!(!diag.has_fatal(), "{}", diag.summary());
    let runs = &book.sheets[0].rich[&(0, 0)];
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0], RichRun::plain("日"));
    assert_eq!(runs[1].text, "本");
    assert!(runs[1].underline);
    book.sheets[0].rich.get_mut(&(0, 0)).unwrap()[1].italic = true;
    book.sheets[0].rich_dirty = true;
    xlsx::save_atomic(&path, &book).unwrap();
    let reopened = xlsx::load(&path).unwrap();
    assert_eq!(
        reopened.sheets[0].rich[&(0, 0)],
        book.sheets[0].rich[&(0, 0)]
    );
}

#[test]
fn duplicate_offset_format_runs_load_cleanly_and_roundtrip_without_diagnostics() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dup-runs.xls");
    let mut book = Workbook::new_blank();
    book.sheets[0].set(0, 0, cell(Value::Text("ABCDEFGHI".into())));
    book.sheets[0].set(1, 0, cell(Value::Text("0123456789ABCDEFG".into())));
    book.sheets[0].set(2, 0, cell(Value::Text("XYZ123456".into())));
    let bold_run = RichRun {
        bold: true,
        font: Some("Arial".into()),
        ..RichRun::plain("ABCDEF")
    };
    let under_run = RichRun {
        underline: true,
        font: Some("Arial".into()),
        ..RichRun::plain("GHI")
    };
    book.sheets[0]
        .rich
        .insert((0, 0), vec![bold_run.clone(), under_run.clone()]);
    book.sheets[0].rich.insert(
        (1, 0),
        vec![
            RichRun::plain("012345678"),
            RichRun {
                text: "9ABCDEFG".into(),
                ..under_run
            },
        ],
    );
    book.sheets[0].rich.insert(
        (2, 0),
        vec![
            RichRun::plain("XYZ123"),
            RichRun {
                text: "456".into(),
                ..bold_run
            },
        ],
    );
    xls_write::write(&path, &book).unwrap();

    // Extract the bold and underlined FONT indices, upgrade the underlined font to
    // unmodeled double underline (ulsDouble=2), and rewrite SST with consecutive
    // duplicate-offset FormatRuns matching real Excel/WPS files.
    let mut bytes = workbook_stream(&path);
    let sst_orig = first(&bytes, SST).1.to_vec();
    let mut cursor = &sst_orig[8..];
    let mut read_runs = || {
        let cch = read_word(&mut cursor);
        let flags = take(&mut cursor, 1)[0];
        let nruns = if flags & 8 != 0 { read_word(&mut cursor) } else { 0 };
        let stride = 1 + usize::from(flags & 1);
        let _chars = take(&mut cursor, cch * stride);
        (0..nruns)
            .map(|_| (read_word(&mut cursor) as u16, read_word(&mut cursor) as u16))
            .collect::<Vec<_>>()
    };
    let s0_runs = read_runs();
    let _s1_runs = read_runs();
    let _s2_runs = read_runs();
    let ifnt_bold = s0_runs[0].1;
    let ifnt_double = s0_runs[1].1;
    let double_slot = usize::from(ifnt_double) - usize::from(ifnt_double > 4);
    let double_at = records(&bytes)
        .filter(|r| r.1 == FONT)
        .nth(double_slot)
        .unwrap()
        .0
        + 4;
    bytes[double_at + 10] = 2; // ulsDouble (unmodeled BIFF8 attribute)

    fn push_sst_entry(out: &mut Vec<u8>, text: &str, runs: &[(u16, u16)]) {
        out.extend((text.len() as u16).to_le_bytes());
        out.push(0x08); // compressed 8-bit + fRichSt
        out.extend((runs.len() as u16).to_le_bytes());
        out.extend(text.as_bytes());
        for &(ich, ifnt) in runs {
            out.extend(ich.to_le_bytes());
            out.extend(ifnt.to_le_bytes());
        }
    }

    let mut patched_sst = Vec::new();
    patched_sst.extend(3u32.to_le_bytes()); // cstTotal
    patched_sst.extend(3u32.to_le_bytes()); // cstUnique
    // Offset 0 duplicated with two different fonts: last run (ifnt_bold) must win.
    push_sst_entry(
        &mut patched_sst,
        "ABCDEFGHI",
        &[(0, 0), (0, ifnt_bold), (6, ifnt_double)],
    );
    // Real-world pattern [(9, f), (9, f)].
    push_sst_entry(
        &mut patched_sst,
        "0123456789ABCDEFG",
        &[(9, ifnt_double), (9, ifnt_double)],
    );
    // Real-world pattern [(0, 0), (0, 0), (6, f)].
    push_sst_entry(
        &mut patched_sst,
        "XYZ123456",
        &[(0, 0), (0, 0), (6, ifnt_bold)],
    );
    replace_record(&mut bytes, SST, SST, &patched_sst);
    store_stream(&path, &bytes);

    let expected = texts(&path, 0);
    let container = sheetcore::cfb::read_biff_container_file(&path, true).unwrap();
    let fast = sheetcore::xls_read::load_biff_fast_stream(&path, &container.stream, false, None)
        .unwrap();
    assert!(
        fast.missing_features.is_empty(),
        "duplicate FormatRun offsets must not emit diagnostics: {:?}",
        fast.missing_features
    );

    let (mut loaded, diag) = xlsx::load_diag(&path).unwrap();
    assert!(!diag.has_fatal(), "{}", diag.summary());
    let r0 = &loaded.sheets[0].rich[&(0, 0)];
    assert_eq!(r0.len(), 2);
    assert_eq!(r0[0].text, "ABCDEF");
    assert!(r0[0].bold);
    assert_eq!(r0[1].text, "GHI");
    assert!(r0[1].underline);

    // Edit and save back natively: BiffText preservation & save verification must pass
    // with deduplicated strictly-increasing runs and identical visual semantics.
    loaded.sheets[0].rich.get_mut(&(0, 0)).unwrap()[1].italic = true;
    loaded.sheets[0].rich_dirty = true;
    loaded.sheets[0].set(5, 0, cell(Value::Number(123.5)));
    xlsx::save_atomic(&path, &loaded).unwrap();
    assert_eq!(texts(&path, 0)[&(0, 0)], expected[&(0, 0)]);
    assert_eq!(texts(&path, 0)[&(1, 0)], expected[&(1, 0)]);
    assert_eq!(texts(&path, 0)[&(2, 0)], expected[&(2, 0)]);
    let (reopened, diag2) = xlsx::load_diag(&path).unwrap();
    assert!(!diag2.has_fatal(), "{}", diag2.summary());
    assert!(reopened.sheets[0].rich[&(0, 0)][1].italic);

    // Strictly decreasing offsets must STILL be rejected with "无效的字符格式范围".
    let bad_path = dir.path().join("decreasing-runs.xls");
    std::fs::copy(&path, &bad_path).unwrap();
    let mut bad_bytes = workbook_stream(&bad_path);
    let mut bad_sst = Vec::new();
    bad_sst.extend(3u32.to_le_bytes());
    bad_sst.extend(3u32.to_le_bytes());
    push_sst_entry(&mut bad_sst, "ABCDEFGHI", &[(6, ifnt_double), (0, ifnt_bold)]);
    push_sst_entry(&mut bad_sst, "0123456789ABCDEFG", &[(9, ifnt_double)]);
    push_sst_entry(&mut bad_sst, "XYZ123456", &[(6, ifnt_bold)]);
    replace_record(&mut bad_bytes, SST, SST, &bad_sst);
    store_stream(&bad_path, &bad_bytes);
    let bad_c = sheetcore::cfb::read_biff_container_file(&bad_path, true).unwrap();
    let bad_res =
        sheetcore::xls_read::load_biff_fast_stream(&bad_path, &bad_c.stream, false, None).unwrap();
    assert!(
        bad_res.missing_features.contains(&"无效的字符格式范围"),
        "decreasing FormatRuns must still be rejected: {:?}",
        bad_res.missing_features
    );
}

#[test]
fn trim_whitespace_preserves_biff8_fonts_phonetics_and_drops_blank_ext_rst_roundtrip() {
    use sheetcore::tx::{CellBatchIntent, CellWrite, WorkbookTx};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trim-biff-source.xls");
    let mut book = Workbook::new_blank();
    let sh = &mut book.sheets[0];
    sh.set(0, 0, cell(Value::Text("  日本  ".into())));
    sh.set(1, 0, cell(Value::Text("  日本  ".into())));
    sh.set(2, 0, cell(Value::Text("  华东  ".into())));
    sh.set(3, 0, cell(Value::Text("   ".into())));
    let under_run = RichRun {
        underline: true,
        font: Some("Arial".into()),
        ..RichRun::plain("本  ")
    };
    sh.rich.insert((0, 0), vec![RichRun::plain("  日"), under_run.clone()]);
    sh.rich.insert((1, 0), vec![RichRun::plain("  日"), under_run.clone()]);
    sh.rich.insert((2, 0), vec![RichRun { text: "  华东  ".into(), ..under_run.clone() }]);
    sh.rich.insert((3, 0), vec![RichRun { text: "   ".into(), ..under_run }]);
    xls_write::write(&path, &book).unwrap();

    // Patch SST so:
    // - SST[0]: "  日本  " with unmodeled ulsDouble font on offset 3 ("本  ")
    // - SST[1]: "  日本  " with explicit ExtRst phonetic guides (日@2 -> に, 本@3 -> ほん)
    // - SST[2]: "  华东  " with Excel's 16-byte blank phonetic header (runs=0, chars=0)
    // - SST[3]: "   " with Excel's 16-byte blank phonetic header
    let mut bytes = workbook_stream(&path);
    let orig_sst = first(&bytes, SST).1.to_vec();
    let mut cur = &orig_sst[8..];
    let cch0 = read_word(&mut cur);
    let flags0 = take(&mut cur, 1)[0];
    let nruns0 = read_word(&mut cur);
    assert_eq!(nruns0, 1);
    let _chars0 = take(&mut cur, cch0 * (1 + usize::from(flags0 & 1)));
    let _off0 = read_word(&mut cur);
    let ifnt_double = read_word(&mut cur) as u16;
    let slot = usize::from(ifnt_double) - usize::from(ifnt_double >= 5);
    let font_at = records(&bytes).filter(|r| r.1 == FONT).nth(slot).unwrap().0 + 4;
    bytes[font_at + 10] = 2; // ulsDouble (unmodeled BIFF8 attribute)

    fn push_wide_sst(out: &mut Vec<u8>, text: &str, runs: &[(u16, u16)], ext: Option<&[u8]>) {
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut flags = 0x01u8; // fHighByte (UTF-16LE)
        if !runs.is_empty() {
            flags |= 0x08;
        }
        if ext.is_some() {
            flags |= 0x04;
        }
        out.extend((units.len() as u16).to_le_bytes());
        out.push(flags);
        if !runs.is_empty() {
            out.extend((runs.len() as u16).to_le_bytes());
        }
        if let Some(ext) = ext {
            out.extend((ext.len() as u32).to_le_bytes());
        }
        for u in units {
            out.extend(u.to_le_bytes());
        }
        for &(off, f) in runs {
            out.extend(off.to_le_bytes());
            out.extend(f.to_le_bytes());
        }
        if let Some(ext) = ext {
            out.extend_from_slice(ext);
        }
    }

    let mut phonetic_ext = Vec::new();
    for w in [1u16, 28, ifnt_double, 0x37, 2, 3, 3] {
        phonetic_ext.extend(w.to_le_bytes());
    }
    for w in "にほん".encode_utf16().chain([0, 2, 1, 1, 3, 1]) {
        phonetic_ext.extend(w.to_le_bytes());
    }
    let blank_ext: Vec<u8> = [1u16, 12, ifnt_double, 0x37, 0, 0, 0, 0]
        .into_iter()
        .flat_map(u16::to_le_bytes)
        .collect();

    let mut new_sst = Vec::new();
    new_sst.extend(4u32.to_le_bytes());
    new_sst.extend(4u32.to_le_bytes());
    push_wide_sst(&mut new_sst, "  日本  ", &[(3, ifnt_double)], None);
    push_wide_sst(&mut new_sst, "  日本  ", &[], Some(&phonetic_ext));
    push_wide_sst(&mut new_sst, "  华东  ", &[], Some(&blank_ext));
    push_wide_sst(&mut new_sst, "   ", &[], Some(&blank_ext));
    replace_record(&mut bytes, SST, SST, &new_sst);
    // Point LABELSST rows 0..4 to SST indices 0..4.
    let mut row_idx = 0u32;
    let label_positions: Vec<usize> = records(&bytes)
        .filter(|&(_, tag, _)| tag == LABELSST)
        .map(|(at, _, _)| at)
        .collect();
    assert_eq!(label_positions.len(), 4);
    for at in label_positions {
        bytes[at + 4 + 6..at + 4 + 10].copy_from_slice(&row_idx.to_le_bytes());
        row_idx += 1;
    }
    store_stream(&path, &bytes);

    let original_texts = texts(&path, 0);
    let (mut wb, diag) = xlsx::load_diag(&path).unwrap();
    assert!(!diag.has_fatal(), "{}", diag.summary());
    for row in 0..4 {
        assert!(
            wb.sheets[0].has_source_character_data(row, 0),
            "row {row} should carry source BiffText before trim"
        );
    }

    // Plan and commit trim across all four BIFF8 cells in one transaction.
    let mut writes = Vec::new();
    let mut rich_updates = Vec::new();
    for row in 0..4 {
        let style = wb.styles.get(wb.sheets[0].style_of(row, 0));
        let (next_cell, next_rich) = wb.sheets[0]
            .plan_trim_whitespace_cell(row, 0, style)
            .expect("whitespace BIFF8 cell must be trimmable");
        if next_rich.is_some() || wb.sheets[0].rich.contains_key(&(row, 0)) {
            rich_updates.push((row, 0, next_rich));
        }
        writes.push(CellWrite::cell(row, 0, next_cell));
    }
    let commit = WorkbookTx::execute_cell_batch_with_rich(
        &mut wb,
        CellBatchIntent::new(0, writes),
        &rich_updates,
        "清除前后空字符串",
        (0, 0, 0),
    )
    .unwrap();
    let mut history = undo::UndoStack::new();
    assert!(history.push_tx(commit) > 0);

    let trimmed_path = dir.path().join("trimmed.xls");
    xlsx::save_atomic(&trimmed_path, &wb).unwrap();
    let trimmed_texts = texts(&trimmed_path, 0);
    // A1: "日本" with exact ulsDouble font shifted to UTF-16 offset 1 ("本").
    assert_eq!(trimmed_texts[&(0, 0)].value, "日本");
    assert_eq!(trimmed_texts[&(0, 0)].styles, vec![(0, false), (2, false)]);
    // A2: "日本" with shifted phonetic guides (日@0 -> に, 本@1 -> ほん).
    assert_eq!(trimmed_texts[&(1, 0)].value, "日本");
    let ph_saved = trimmed_texts[&(1, 0)].phonetic.as_ref().expect("phonetics preserved");
    assert_eq!(word(&ph_saved.0, 22), 0);
    assert_eq!(word(&ph_saved.0, 28), 1);
    // A3: "华东" with blank 16-byte ExtRst cleanly dropped.
    assert_eq!(trimmed_texts[&(2, 0)].value, "华东");
    assert!(trimmed_texts[&(2, 0)].phonetic.is_none());
    // A4: whitespace-only cell becomes blank.
    assert!(!trimmed_texts.contains_key(&(3, 0)));

    let reopened = xlsx::load(&trimmed_path).unwrap();
    assert_eq!(reopened.sheets[0].value(0, 0), Value::text("日本"));
    assert!(reopened.sheets[0].has_source_character_data(0, 0));
    assert_eq!(reopened.sheets[0].value(1, 0), Value::text("日本"));
    assert!(reopened.sheets[0].has_source_character_data(1, 0));
    assert_eq!(reopened.sheets[0].value(2, 0), Value::text("华东"));
    assert!(!reopened.sheets[0].has_source_character_data(2, 0));
    assert!(reopened.sheets[0].value(3, 0).is_empty());

    // Undo restores all four cells, original fonts, and original phonetic offsets.
    history.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    let undo_path = dir.path().join("undone.xls");
    xlsx::save_atomic(&undo_path, &wb).unwrap();
    assert_eq!(texts(&undo_path, 0), original_texts);

    // Redo reapplies trimmed state identically.
    history.redo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    let redo_path = dir.path().join("redone.xls");
    xlsx::save_atomic(&redo_path, &wb).unwrap();
    assert_eq!(texts(&redo_path, 0), trimmed_texts);
}
