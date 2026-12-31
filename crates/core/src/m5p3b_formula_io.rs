#![cfg(test)]

use std::cell::Cell as StdCell;

use crate::cfb::read_biff_container_file;
use crate::model::{Cell, Sheet, Value, Workbook};
use crate::xls_read::load_biff_fast_stream;
use crate::xls_write;
use crate::xlsx::LoadControl;

fn biff_worksheet_bytes(stream: &[u8]) -> usize {
    let mut i = 0usize;
    let mut first = stream.len();
    while i + 4 <= stream.len() {
        let typ = u16::from_le_bytes([stream[i], stream[i + 1]]);
        let len = u16::from_le_bytes([stream[i + 2], stream[i + 3]]) as usize;
        if typ == 0x0085 && i + 8 <= stream.len() {
            let bof = u32::from_le_bytes([
                stream[i + 4],
                stream[i + 5],
                stream[i + 6],
                stream[i + 7],
            ]) as usize;
            first = first.min(bof);
        }
        if typ == 0x000A {
            break;
        }
        i += 4 + len;
    }
    stream.len().saturating_sub(first)
}

fn build_biff_workbook(sheets: usize, rows: u32) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets.truncate(1);
    for idx in 1..sheets {
        wb.sheets.push(Sheet::new(format!("Sheet{}", idx + 1)));
    }
    for (si, sh) in wb.sheets.iter_mut().enumerate() {
        for r in 0..rows {
            for c in 0..2u32 {
                let n = (10_000 * si as u32 + 2 * r + c + 1) as f64;
                sh.set(
                    r,
                    c,
                    Cell {
                        value: Value::Number(n),
                        formula: None,
                    },
                );
            }
        }
    }
    wb
}

// #247: Native BIFF8 loader must observe cancellation during both parallel (>=2 sheets, >=64 KiB)
// and sequential worksheet decoding, and never return Ok after cancellation is armed.
#[test]
fn m5p3b_247_biff_parallel_and_sequential_cancel_stops_promptly() {
    let dir = tempfile::tempdir().unwrap();
    let rows = 1600u32;

    for (label, sheets, expect_parallel) in [("sequential", 1usize, false), ("parallel", 2usize, true)]
    {
        let path = dir.path().join(format!("m5p3b_247_{label}_{sheets}_{rows}.xls"));
        let wb = build_biff_workbook(sheets, rows);
        xls_write::write(&path, &wb).unwrap();
        let container = read_biff_container_file(&path, true).unwrap();
        let data = &container.stream;
        let ws_bytes = biff_worksheet_bytes(data);
        assert_eq!(
            sheets >= 2 && ws_bytes >= 64 * 1024,
            expect_parallel,
            "{label}: sheets={sheets} ws_bytes={ws_bytes}"
        );

        // Baseline: non-cancelled load succeeds with exact last-row values.
        let baseline = load_biff_fast_stream(&path, data, false, None).unwrap();
        assert_eq!(baseline.workbook.sheets.len(), sheets);
        for (si, sh) in baseline.workbook.sheets.iter().enumerate() {
            let expected = (10_000 * si as u32 + 2 * (rows - 1) + 2) as f64;
            assert_eq!(sh.value(rows - 1, 1), Value::Number(expected));
        }

        // Non-Sync callback (uses Cell<usize>) arming cancellation at calls 1..=6 must abort cleanly.
        for arm in 1..=6usize {
            let calls = StdCell::new(0usize);
            let ctrl = LoadControl::new();
            let callback = || {
                let n = calls.get() + 1;
                calls.set(n);
                let observed = ctrl.is_cancelled();
                if n == arm {
                    ctrl.cancel();
                }
                observed
            };
            let res = load_biff_fast_stream(&path, data, false, Some(&callback));
            assert!(
                ctrl.is_cancelled(),
                "{label} arm={arm}: cancellation callback only polled {} times (never reached arm)",
                calls.get()
            );
            let err = match res {
                Err(err) => err,
                Ok(_) => panic!(
                    "{label} arm={arm}: cancelled BIFF load must not return Ok (polled {} times)",
                    calls.get()
                ),
            };
            let msg = format!("{err:#}");
            assert!(
                msg.contains("已取消打开"),
                "{label} arm={arm}: expected cancel error, got {msg}"
            );
        }
    }
}
