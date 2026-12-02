//! Cross-feature export checked by calamine and, on request, a fresh read-only Excel instance.
//! Set CELLAN_TEST_EXCEL_BIFF8=1 and run cargo test --offline -p sheetcore --test biff8_export_interop.
use calamine::{Data, Reader, Xls};
use sheetcore::model::{CellRef, Sheet};
use sheetcore::notes::Note;
use sheetcore::richtext::{RichRun, runs_text};
use sheetcore::{Cell, Value, Workbook};

fn set_runs(sheet: &mut Sheet, row: u32, col: u32, runs: Vec<RichRun>) {
    let text = runs_text(&runs);
    sheet.set(
        row,
        col,
        Cell {
            value: Value::Text(text.into()),
            formula: None,
        },
    );
    sheet.rich.insert((row, col), runs);
}

fn specimen() -> Workbook {
    let mut book = Workbook::new_blank();
    book.sheets[0].name = "Ledger".into();
    book.sheets.push(Sheet::new("Totals"));
    let first = RichRun {
        bold: true,
        font: Some("Arial".into()),
        size: Some(12.0),
        color: Some([255, 0, 0]),
        ..RichRun::plain("AB🧾")
    };
    let second = RichRun {
        italic: true,
        underline: true,
        font: Some("Arial".into()),
        size: Some(14.0),
        color: Some([0, 0, 255]),
        ..RichRun::plain("中XYZ")
    };
    set_runs(
        &mut book.sheets[0],
        0,
        0,
        vec![first.clone(), second.clone()],
    );
    set_runs(
        &mut book.sheets[0],
        0,
        1,
        vec![
            RichRun {
                text: first.text.clone(),
                ..second.clone()
            },
            RichRun {
                text: second.text.clone(),
                ..first.clone()
            },
        ],
    );
    let plain = format!("{}{}", first.text, second.text);
    book.sheets[0].set(
        0,
        2,
        Cell {
            value: Value::Text(plain.into()),
            formula: None,
        },
    );
    set_runs(
        &mut book.sheets[0],
        0,
        3,
        vec![
            RichRun {
                text: format!("A{}", "账".repeat(4300)),
                ..first
            },
            RichRun {
                text: "Z末尾".into(),
                ..second
            },
        ],
    );
    let inherited = book.styles.intern(sheetcore::style::CellStyle {
        font: "Arial".into(),
        size: 14.0,
        bold: true,
        italic: true,
        color: [0, 128, 0],
        ..Default::default()
    });
    for (col, run) in [
        RichRun {
            color: Some([255, 0, 0]),
            ..RichRun::plain("R")
        },
        RichRun {
            italic: true,
            ..RichRun::plain("I")
        },
    ]
    .into_iter()
    .enumerate()
    {
        let sheet = &mut book.sheets[0];
        sheet.set_style(1, col as u32, inherited);
        set_runs(
            sheet,
            1,
            col as u32,
            vec![RichRun::plain("P"), run, RichRun::plain("T")],
        );
    }
    for (sheet, r, c, author, text) in [
        (0, 4, 3, "Mira", "收入已核".to_owned()),
        (0, 7, 5, "陆", "分录🧾\n".repeat(1300)),
        (1, 2, 1, "Kai", "Total checked".to_owned()),
        (1, 65535, 255, "Edge", String::new()),
    ] {
        book.sheets[sheet].notes.insert(
            CellRef::new(r, c),
            Note {
                r,
                c,
                author: author.into(),
                text,
            },
        );
    }
    book
}

#[test]
fn fresh_notes_and_rich_text_export_together() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("candidate.xls");
    let model = specimen();
    sheetcore::xlsx::save_atomic(&path, &model).unwrap();
    let mut oracle = Xls::new(std::fs::File::open(&path).unwrap()).unwrap();
    assert_eq!(oracle.sheet_names(), ["Ledger", "Totals"]);
    let range = oracle.worksheet_range("Ledger").unwrap();
    let values: Vec<_> = (0..4)
        .map(|col| match model.sheets[0].value(0, col) {
            Value::Text(text) => text.to_string(),
            _ => unreachable!(),
        })
        .collect();
    for (col, text) in values.iter().enumerate() {
        assert_eq!(
            range.get_value((0, col as u32)),
            Some(&Data::String(text.clone()))
        );
    }

    if std::env::var_os("CELLAN_TEST_EXCEL_BIFF8").as_deref() == Some(std::ffi::OsStr::new("1")) {
        assert!(cfg!(windows), "the Excel oracle requires Windows and Excel");
        let notes: Vec<_> = model
            .sheets
            .iter()
            .flat_map(|sheet| {
                sheet.notes.iter().map(|(_, n)| {
                    serde_json::json!({
                        "sheet": sheet.name, "addr": sheetcore::model::cell_name(n.r,n.c),
                        "text": n.text, "author": n.author,
                    })
                })
            })
            .collect();
        let expected = dir.path().join("expected.json");
        std::fs::write(
            &expected,
            serde_json::to_vec(&serde_json::json!({
                "values": values, "notes": notes,
            }))
            .unwrap(),
        )
        .unwrap();
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/support/biff8_excel_interop.ps1");
        let output = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(script)
            .arg(&path)
            .arg(expected)
            .env("TEMP", dir.path())
            .env("TMP", dir.path())
            .env("LOCALAPPDATA", dir.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        println!("{stdout}");
    }
}
