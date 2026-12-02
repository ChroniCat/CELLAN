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

#[test]
fn merging_original_font_ranges_refuses_to_discard_the_special_font() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ambiguous.xls");
    fixture(&path, Source::DoubleUnderline);
    let before = std::fs::read(&path).unwrap();
    let mut book = xlsx::load(&path).unwrap();
    book.sheets[0].rich.insert(
        (0, 0),
        vec![RichRun {
            bold: true,
            ..RichRun::plain("日本")
        }],
    );
    book.sheets[0].rich_dirty = true;
    assert!(xlsx::save_atomic(&path, &book).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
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
    // Replace with identical display text via both editing APIs. Sources must travel
    // with the incoming value even when logical comparison reports equality.
    let mut reopened = xlsx::load(&path).unwrap();
    let double = reopened.sheets[1].value(0, 0);
    reopened.sheets[1].set(0, 0, cell(Value::Text("日本".into())));
    reopened.sheets[2].get_mut(0, 0).unwrap().value = double.clone();
    // B1 on Import2 was a number and had neither rich runs nor a source resource.
    reopened.sheets[3].get_mut(0, 1).unwrap().value = double;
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
