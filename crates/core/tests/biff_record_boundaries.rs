use sheetcore::Value;
use sheetcore::xls_read::{load_biff_fast_stream, preflight_biff_stream};
use std::path::Path;
#[path = "support/stress.rs"]
mod stress;

fn record(stream: &mut Vec<u8>, id: u16, body: &[u8]) -> usize {
    stream.extend_from_slice(&id.to_le_bytes());
    stream.extend_from_slice(&(body.len() as u16).to_le_bytes());
    let start = stream.len();
    stream.extend_from_slice(body);
    start
}

fn workbook(row: u16, col: u8, value: u32) -> (Vec<u8>, [usize; 2], [usize; 2]) {
    let mut stream = Vec::new();
    record(&mut stream, 0x809, &[0, 6, 5, 0]);
    let mut bounds = [0; 2];
    let mut starts = [0; 2];
    for (i, name) in [b'A', b'B'].into_iter().enumerate() {
        bounds[i] = record(&mut stream, 0x85, &[0, 0, 0, 0, 0, 0, 1, 0, name]);
    }
    record(&mut stream, 0x0a, &[]);
    for i in 0..2 {
        starts[i] = stream.len();
        stream[bounds[i]..bounds[i] + 4].copy_from_slice(&(starts[i] as u32).to_le_bytes());
        record(&mut stream, 0x809, &[0, 6, 0x10, 0]);
        record(&mut stream, 0x809, &[0, 6, 0x20, 0]);
        record(&mut stream, 0x0a, &[]); // embedded chart EOF
        let mut cell = [0; 14];
        cell[..2].copy_from_slice(&row.to_le_bytes());
        cell[2] = col;
        cell[6..].copy_from_slice(&f64::from(value + i as u32).to_le_bytes());
        record(&mut stream, 0x203, &cell);
        record(&mut stream, 0x0a, &[]);
    }
    (stream, bounds, starts)
}

#[test]
fn missing_final_worksheet_eof_is_an_incomplete_document() {
    let (mut stream, _, _) = workbook(1, 2, 42);
    stream.truncate(stream.len() - 4);
    assert!(load_biff_fast_stream(Path::new("cut.xls"), &stream, false, None).is_err());
}

#[test]
fn delimited_worksheet_records_are_confined_to_their_own_stream() {
    let seeds = stress::count("CELLAN_STRESS_SEEDS", 4);
    let steps = stress::count("CELLAN_STRESS_STEPS", 24);
    for seed in 0..seeds {
        let mut rng = stress::Rng::new(seed);
        for step in 0..steps {
            let row = if step % 4 == 0 {
                u16::MAX
            } else {
                rng.next() as u16
            };
            let col = rng.next() as u8;
            let value = rng.below(5000) as u32;
            let (mut stream, bounds, starts) = workbook(row, col, value);
            let path = Path::new("sheets.xls");
            let book = load_biff_fast_stream(path, &stream, false, None)
                .unwrap()
                .workbook;
            for (i, sheet) in book.sheets.iter().enumerate() {
                assert_eq!(sheet.len(), 1);
                assert_eq!(
                    sheet.value(row.into(), col.into()),
                    Value::Number(f64::from(value + i as u32))
                );
            }
            let which = rng.below(2);
            match step % 6 {
                0 => stream.truncate(rng.below(stream.len())),
                1 => {
                    // BOUNDSHEET points outside the document.
                    let pos = (stream.len() + rng.below(100)) as u32;
                    stream[bounds[which]..bounds[which] + 4].copy_from_slice(&pos.to_le_bytes());
                }
                2 => {
                    // The first sheet's final record overlaps the second worksheet.
                    let body_len = (1 + rng.below(8)) as u16;
                    stream[starts[1] - 2..starts[1]].copy_from_slice(&body_len.to_le_bytes());
                }
                3 => {
                    // BOF at the expected address belongs to a chart.
                    stream[starts[which] + 6] = 0x20;
                }
                4 => {
                    // Two tabs cannot claim the same worksheet substream.
                    stream[bounds[1]..bounds[1] + 4]
                        .copy_from_slice(&(starts[0] as u32).to_le_bytes());
                }
                _ => {
                    // Point at an interior record, skipping the actual BOF.
                    stream[bounds[which]..bounds[which] + 4]
                        .copy_from_slice(&((starts[which] + 8) as u32).to_le_bytes());
                }
            }
            let _ = preflight_biff_stream(&stream);
            assert!(
                load_biff_fast_stream(path, &stream, false, None).is_err(),
                "incomplete sheet accepted at seed={seed}, step={step}"
            );
        }
    }
}
