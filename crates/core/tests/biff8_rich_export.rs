use sheetcore::richtext::{RichRun, runs_text};
use sheetcore::style::CellStyle;
use sheetcore::{Cell, Value, Workbook, xls_read, xls_write};
use std::collections::BTreeMap;

#[path = "support/stress.rs"]
mod stress;

fn put(book: &mut Workbook, row: u32, runs: Vec<RichRun>) {
    book.sheets[0].set(
        row,
        0,
        Cell {
            value: Value::Text(runs_text(&runs).into()),
            formula: None,
        },
    );
    book.sheets[0].rich.insert((row, 0), runs);
}

fn records(mut stream: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        let h = stream.get(..4)?;
        let typ = u16::from_le_bytes([h[0], h[1]]);
        let n = usize::from(u16::from_le_bytes([h[2], h[3]]));
        if typ == 0 && n == 0 {
            return None;
        }
        let body = stream.get(4..4 + n).unwrap();
        assert!(n <= 8224);
        stream = &stream[4 + n..];
        Some((typ, body))
    })
}

#[test]
fn native_sst_distinguishes_same_text_and_reads_all_run_attributes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("formats.xls");
    let mut book = Workbook::new_blank();
    let style = book.styles.intern(CellStyle {
        color: [100, 2, 34],
        font: "Arial".into(),
        size: 14.0,
        bold: true,
        ..Default::default()
    });
    let mut formatted = RichRun::plain("茶");
    formatted.italic = true;
    formatted.underline = true;
    formatted.strikethrough = true;
    formatted.vert_align = 2;
    formatted.color = Some([0, 0, 0]);
    formatted.font = Some("Inter".into());
    formatted.size = Some(13.15);
    let runs = vec![
        RichRun::plain("A🌱"),
        formatted.clone(),
        RichRun::plain("末"),
    ];
    for row in 0..3 {
        let mut variant = runs.clone();
        if row == 2 {
            variant[1].bold = true;
        }
        put(&mut book, row, variant);
        book.sheets[0].set_style(row, 0, style);
    }
    for r in [3, 4] {
        book.sheets[0].set(
            r,
            0,
            Cell {
                value: Value::Text("A🌱茶末".into()),
                formula: None,
            },
        );
    }
    xls_write::write(&path, &book).unwrap();
    let raw = sheetcore::cfb::read_workbook_stream_file(&path).unwrap();
    let ids: BTreeMap<u16, u32> = records(&raw)
        .filter(|(t, _)| *t == 0xfd)
        .map(|(_, body)| {
            (
                u16::from_le_bytes(body[..2].try_into().unwrap()),
                u32::from_le_bytes(body[6..10].try_into().unwrap()),
            )
        })
        .collect();
    assert_eq!(ids.len(), 5);
    assert_eq!(ids[&0], ids[&1]);
    assert_ne!(ids[&0], ids[&2]);
    assert_ne!(ids[&0], ids[&3]);
    assert_eq!(ids[&3], ids[&4]);
    let sst = records(&raw).find(|(t, _)| *t == 0xfc).unwrap().1;
    assert_eq!(u32::from_le_bytes(sst[..4].try_into().unwrap()), 5);
    assert_eq!(u32::from_le_bytes(sst[4..8].try_into().unwrap()), 3);
    // First rich entry uses the cell XF until the UTF-16 offset after the emoji.
    assert_eq!(ids[&0], 0);
    assert_eq!(u16_at(sst, 8), 5);
    assert_eq!(sst[10], 0x09);
    assert_eq!(u16_at(sst, 11), 2);
    let first = 13 + 2 * usize::from(u16_at(sst, 8));
    assert_eq!(u16_at(sst, first), 3);
    assert_eq!(u16_at(sst, first + 4), 4);
    let font_id = u16_at(sst, first + 2);
    assert!(font_id > 4);
    let font = records(&raw)
        .filter(|(typ, _)| *typ == 0x31)
        .nth(usize::from(font_id - 1))
        .unwrap()
        .1;
    assert_eq!(u16_at(font, 0), 263);
    assert_eq!(u16_at(font, 2) & 14, 14);
    assert_eq!(font[10], 1);
    assert_eq!(u16_at(font, 8), 2);
    let got = xls_read::load(&path).unwrap();
    let r = &got.sheets[0].rich[&(0, 0)];
    assert_eq!(r.len(), 3);
    assert_eq!(r[0], RichRun::plain("A🌱"));
    assert_eq!(r[1], formatted);
    let normal = got.styles.get(got.sheets[0].style_of(3, 0));
    assert_eq!(
        r[2],
        RichRun {
            font: Some(normal.font.clone()),
            color: Some(normal.color),
            size: Some(normal.size),
            ..RichRun::plain("末")
        }
    );
    assert!(!got.sheets[0].rich.contains_key(&(3, 0)));
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
}

fn styled(text: &str, variant: usize) -> RichRun {
    RichRun {
        text: text.into(),
        bold: variant & 1 != 0,
        italic: variant & 2 != 0,
        underline: variant & 4 != 0,
        strikethrough: variant & 8 != 0,
        vert_align: (variant % 3) as u8,
        color: Some([[0, 0, 0], [42, 15, 102], [231, 30, 2], [1, 63, 88]][variant % 4]),
        size: Some([10.0, 13.15, 15.25][variant % 3]),
        font: Some(["Arial", "Inter"][variant % 2].into()),
    }
}

#[test]
fn characters_and_format_runs_cross_separate_continue_boundaries() {
    use calamine::{Data, Reader, Xls};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("continues.xls");
    let mut book = Workbook::new_blank();
    let mut runs = vec![styled(&("茶".repeat(4104) + "🌱"), 3)];
    for i in 0..2400 {
        runs.push(styled(if i % 3 == 0 { "🌱" } else { "A" }, i % 13));
    }
    let contents = runs_text(&runs);
    put(&mut book, 0, runs.clone());
    put(&mut book, 1, runs.clone());
    xls_write::write(&path, &book).unwrap();
    let raw = sheetcore::cfb::read_workbook_stream_file(&path).unwrap();
    let mut chain = records(&raw).skip_while(|(typ, _)| *typ != 0xfc);
    let header = chain.next().unwrap().1;
    assert_eq!(u16_at(header, 8) as usize, contents.encode_utf16().count());
    assert_eq!(header[10], 0x09);
    assert_eq!(u16_at(header, 11) as usize, runs.len());
    assert!(chain.take_while(|(typ, _)| *typ == 0x003c).count() >= 2);
    let reloaded = xls_read::load(&path).unwrap();
    assert_eq!(reloaded.sheets[0].rich[&(0, 0)], runs);
    assert_eq!(reloaded.sheets[0].rich[&(1, 0)], runs);
    let mut independent: Xls<_> = calamine::open_workbook(&path).unwrap();
    let grid = independent.worksheet_range(&book.sheets[0].name).unwrap();
    assert_eq!(grid.get_value((1, 0)), Some(&Data::String(contents)));
}

#[test]
fn seeded_native_rich_workbooks_retain_each_run() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seed.xls");
    let seeds = stress::count("CELLAN_STRESS_SEEDS", 4);
    let rows = stress::count("CELLAN_STRESS_STEPS", 16);
    let words = ["中", "雨🌱", "Σ", "x", "𝄞", "📈", "甲乙"];
    for seed in 0..seeds {
        let mut rng = stress::Rng::new(seed);
        let mut book = Workbook::new_blank();
        let mut expected = Vec::new();
        for row in 0..rows {
            let runs: Vec<_> = (0..1 + rng.below(8))
                .map(|_| styled(words[rng.below(words.len())], rng.below(48)))
                .collect();
            put(&mut book, row as u32, runs.clone());
            expected.push(runs);
        }
        xls_write::write(&path, &book).unwrap_or_else(|error| panic!("seed {seed}: {error:#}"));
        let result = xls_read::load(&path).unwrap();
        for (row, runs) in expected.iter().enumerate() {
            assert_eq!(
                &result.sheets[0].rich[&(row as u32, 0)],
                runs,
                "seed {seed}, row {row}"
            );
        }
    }
}

#[test]
fn unrepresentable_rich_text_leaves_the_previous_file_intact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("existing.xls");
    let mut good = Workbook::new_blank();
    put(&mut good, 0, vec![styled("original", 1)]);
    xls_write::write(&path, &good).unwrap();
    let original = std::fs::read(&path).unwrap();
    let reject = |book: &Workbook, message: &str| {
        let error = xls_write::write(&path, book).unwrap_err();
        assert!(format!("{error:#}").contains(message), "{error:#}");
        assert_eq!(std::fs::read(&path).unwrap(), original);
    };
    let mut bad = good.clone();
    bad.sheets[0].rich.get_mut(&(0, 0)).unwrap()[0]
        .text
        .push('x');
    reject(&bad, "富文本内容");
    let mut bad = good.clone();
    bad.sheets[0]
        .rich
        .insert((1, 2), vec![styled("missing", 1)]);
    reject(&bad, "现有的纯文本");
    let mut bad = good.clone();
    bad.sheets[0].rich.get_mut(&(0, 0)).unwrap()[0].size = Some(13.123);
    reject(&bad, "1/20");
    let mut bad = good.clone();
    bad.sheets[0].rich.get_mut(&(0, 0)).unwrap()[0].font = Some("❄".repeat(32));
    reject(&bad, "31");
    let mut bad = good.clone();
    bad.sheets[0].rich.get_mut(&(0, 0)).unwrap()[0].font = Some(String::new());
    reject(&bad, "不能为空");
    let mut bad = good.clone();
    put(&mut bad, 1, vec![styled(&"🌱".repeat(16384), 1)]);
    reject(&bad, "32767");
    let mut bad = good.clone();
    put(
        &mut bad,
        1,
        (0..60)
            .map(|i| RichRun {
                color: Some([i, 2, 37]),
                ..styled("x", 1)
            })
            .collect(),
    );
    reject(&bad, "调色板");
    let mut bad = good.clone();
    put(
        &mut bad,
        1,
        (0..1023)
            .map(|i| RichRun {
                font: Some(format!("Font{i}")),
                ..styled("x", 1)
            })
            .collect(),
    );
    reject(&bad, "1022");
}

#[test]
fn sparse_run_properties_use_the_default_cell_font() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sparse-run-format.xls");
    let mut book = Workbook::new_blank();
    let base = book.styles.intern(CellStyle {
        font: "Arial".into(),
        size: 14.0,
        color: [18, 80, 12],
        italic: true,
        bold: true,
        ..Default::default()
    });
    put(
        &mut book,
        0,
        vec![
            RichRun::plain("prefix"),
            RichRun::plain("next"),
            RichRun {
                color: Some([255, 0, 0]),
                ..RichRun::plain("red")
            },
            RichRun {
                underline: true,
                ..RichRun::plain("line")
            },
            RichRun::plain("tail"),
        ],
    );
    book.sheets[0].set_style(0, 0, base);
    book.sheets[0].set(
        1,
        0,
        Cell {
            value: Value::Text("normal".into()),
            formula: None,
        },
    );
    put(
        &mut book,
        2,
        vec![RichRun::plain("plain"), RichRun::plain("only")],
    );
    put(
        &mut book,
        3,
        vec![RichRun::plain("du"), RichRun::plain("pe")],
    );
    book.sheets[0].set(
        4,
        0,
        Cell {
            value: Value::Text("dupe".into()),
            formula: None,
        },
    );
    xls_write::write(&path, &book).unwrap();
    let bytes = sheetcore::cfb::read_workbook_stream_file(&path).unwrap();
    let sst = records(&bytes).find(|(kind, _)| *kind == 0xfc).unwrap().1;
    // First entry is "prefixnextredlinetail". Its two leading plain segments
    // must both remain governed by the XF when the cell's style later changes.
    assert_eq!(sst[10], 8);
    assert_eq!(u16_at(sst, 11), 3);
    let table = 13 + usize::from(u16_at(sst, 8));
    assert_eq!(
        [
            u16_at(sst, table),
            u16_at(sst, table + 4),
            u16_at(sst, table + 8)
        ],
        [10, 13, 17]
    );
    // The shared plain duplicate has no format array; the short singleton stays inline.
    let second = table + 12;
    assert_eq!(u16_at(sst, second), 4);
    assert_eq!(sst[second + 2], 0);
    assert_eq!(&sst[second + 3..], b"dupe");
    assert!(records(&bytes).any(|(kind, b)| kind == 0x204 && u16_at(b, 0) == 2));
    let got = xls_read::load(&path).unwrap();
    let style = got.styles.get(got.sheets[0].style_of(1, 0));
    let runs = &got.sheets[0].rich[&(0, 0)];
    assert_eq!(runs.len(), 4);
    assert_eq!(runs[0], RichRun::plain("prefixnext"));
    assert!(!got.sheets[0].rich.contains_key(&(2, 0)));
    assert!(!got.sheets[0].rich.contains_key(&(3, 0)));
    for (idx, text, color, underline) in [
        (1, "red", Some([255, 0, 0]), false),
        (2, "line", None, true),
        (3, "tail", Some(style.color), false),
    ] {
        assert_eq!(
            runs[idx],
            RichRun {
                font: Some(style.font.clone()),
                size: Some(style.size),
                color,
                underline,
                ..RichRun::plain(text)
            }
        );
    }
}
