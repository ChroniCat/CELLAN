#![cfg(test)]
use super::*;

#[test]
fn m5p2b_1000_clipboard_rows_retain_only_their_own_storage() {
    for width in [2, 16, 256, 16384] {
        let mut input = "x\t".repeat(width - 1);
        input.push('x');
        input.push_str(&"\r\n\"x\ty\"".repeat(100));
        let parsed =
            SheetApp::parse_tsv_checked(&input, Default::default(), input.len(), width + 100)
                .unwrap();
        assert_eq!(parsed.rows.len(), 101);
        assert_eq!(parsed.rows[0].len(), width);
        assert!(parsed.rows[1..].iter().all(|r| r.len() == 1));
        let held: usize = parsed.rows.iter().map(Vec::capacity).sum();
        eprintln!("width {width}, live {} slots, retained {held}", width + 100);
        assert!(
            held <= (width + 100) * 2,
            "wide row amplified later rows, retained {held}"
        );
        assert!(
            SheetApp::parse_tsv_checked(&input, Default::default(), input.len(), width + 99)
                .is_err()
        );
    }
}
