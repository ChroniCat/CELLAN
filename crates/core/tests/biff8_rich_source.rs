//! Original-file saves must preserve BIFF8 character data outside RichRun's model.
use sheetcore::{Cell, Value, Workbook, richtext::RichRun, xls_write, xlsx};
use std::{io::Write, path::Path};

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
            // Excel-generated SST for 日本 with the phonetic reading にほん,
            // using FONT 0 in the fixture's font table. No formatting runs.
            let sst = [
                1, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0x05, 20, 0, 0, 0, 0xe5, 0x65, 0x2c, 0x67, 1, 0, 16,
                0, 0, 0, 0x37, 0, 0, 0, 3, 0, 3, 0, 0x6b, 0x30, 0x7b, 0x30, 0x93, 0x30,
            ];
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
    let mut container = cfb::open_rw(path).unwrap();
    let mut stream = container.create_stream("/Workbook").unwrap();
    stream.write_all(&bytes).unwrap();
}

fn character_records(path: &Path) -> Vec<(u16, Vec<u8>)> {
    records(&workbook_stream(path))
        .filter(|r| matches!(r.1, FONT | SST | RSTRING | LABELSST | 0x3c))
        .map(|(_, tag, body)| (tag, body.to_vec()))
        .collect()
}

fn check_original(source: Source) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("original.xls");
    fixture(&path, source);
    let mut book = xlsx::load(&path).unwrap();
    assert_eq!(book.sheets[0].value(0, 0), Value::Text("日本".into()));
    let original = std::fs::read(&path).unwrap();
    let mut edited = book.clone();
    edited.sheets[0].rich.insert(
        (0, 0),
        vec![RichRun {
            bold: true,
            ..RichRun::plain("日本")
        }],
    );
    edited.sheets[0].rich_dirty = true;
    assert!(
        xlsx::save_atomic(&path, &edited).is_err(),
        "{source:?}: lossy rewrite accepted"
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);

    let expected = character_records(&path);
    book.sheets[0].set(0, 1, cell(Value::Number(43.0)));
    xlsx::save_atomic(&path, &book).unwrap();
    assert_eq!(
        character_records(&path),
        expected,
        "{source:?}: character records changed"
    );
    assert_eq!(
        xlsx::load(&path).unwrap().sheets[0].value(0, 1),
        Value::Number(43.0)
    );
}

#[test]
fn double_underline_survives_an_original_file_numeric_patch() {
    check_original(Source::DoubleUnderline)
}

#[test]
fn phonetic_only_sst_survives_an_original_file_numeric_patch() {
    check_original(Source::Phonetic)
}

#[test]
fn inline_rstring_survives_an_original_file_numeric_patch() {
    check_original(Source::InlineRich)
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
    assert_eq!(reopened.sheets[0].rich[&(0, 0)], book.sheets[0].rich[&(0, 0)]);
}
