#![cfg(test)]

#[test]
fn m5p2c_1476_incremental_row_reset_restores_the_declared_default() {
    use crate::{Cell, Value, Sheet, xlsx};
    let dir = tempfile::tempdir().unwrap();
    for height in [18., 20., 24.] {
        let file = dir.path().join(format!("rows-{height}.xls"));
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/xls-m0/wps_invoice_ledger.xls");
        std::fs::copy(fixture, &file).unwrap();
        let mut wb = xlsx::load(&file).unwrap();
        let index = wb.sheets.len();
        let mut s = Sheet::new_blank("Grid");
        s.rows.set_default(if height == 24. { 20. } else { height });
        for r in 0..3 {
            s.set(r, 0, Cell { value: Value::Number(r as f64), formula: None });
        }
        s.rows.set(1, 40.);
        s.rows.set(2, 17.);
        wb.sheets.push(s);
        xlsx::save_atomic(&file, &wb).unwrap();
        if height == 24. {
            // Native insertion only accepts 18/20. Simulate a file with a custom
            // DEFAULTROWHEIGHT in the newly added sheet, without changing its rows.
            use std::io::{Read, Seek, SeekFrom, Write};
            let mut package = ::cfb::open_rw(&file).unwrap();
            let mut stream = package.open_stream("/Workbook").unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).unwrap();
            let mut target = None;
            let mut offset = 0;
            while offset + 4 <= bytes.len() {
                let code = u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap());
                let len = u16::from_le_bytes(bytes[offset + 2..offset + 4].try_into().unwrap()) as usize;
                if code == 0x0085 {
                    target = Some(u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()));
                }
                if code == 0x000a {
                    break;
                }
                offset += 4 + len;
            }
            let base = target.unwrap() as usize;
            let pos = bytes[base..].windows(8)
                .position(|r| r == [0x25, 0x02, 4, 0, 1, 0, 44, 1]).unwrap();
            stream.seek(SeekFrom::Start((base + pos + 6) as u64)).unwrap();
            stream.write_all(&360u16.to_le_bytes()).unwrap();
            stream.flush().unwrap();
        }
        let mut wb = xlsx::load(&file).unwrap();
        assert!(wb.biff8_source.is_some());
        assert_eq!(wb.sheet(index).rows.default_size(), height);
        assert_eq!(wb.sheet(index).rows.size(1), 40.);
        let before = wb.sheet(index).rows.size(2);
        assert!((before - 17.).abs() < 0.1);
        let s = wb.sheet_mut(index);
        s.rows.set(1, height);
        s.layout_dirty = true;
        wb.dirty = true;
        xlsx::save_atomic(&file, &wb).unwrap();
        let saved = xlsx::load(&file).unwrap();
        let s = saved.sheet(index);
        assert_eq!(s.rows.default_size(), height);
        assert_eq!(s.rows.size(1), height);
        assert_eq!(s.rows.custom_size_at(1), None);
        assert!(!s.auto_row_heights.contains(&1));
        assert_eq!(s.rows.size(2), before);
    }
}
