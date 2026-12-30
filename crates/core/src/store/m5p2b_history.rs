#![cfg(test)]
use super::*;

#[test]
fn m5p2b_71_forked_styles_count_distinct_page_directories() {
    use std::collections::HashSet;
    use std::sync::Arc;

    let mut previous = None;
    for width in [8, 256] {
        let mut sheet = crate::Sheet::new("Ledger");
        sheet.set_style_rect(0, 0, 4095, width - 1, 1);
        let before = sheet.styles.clone();
        assert_eq!(before.forked_payload_bytes(&before.clone()), 0);
        let old: HashSet<_> = before.iter_pages().map(|(_, p)| Arc::as_ptr(p)).collect();
        sheet.set_style_rect(0, 0, 4095, 0, 2);
        assert_eq!(sheet.style_of(4095, 0), 2);
        assert_eq!(sheet.style_of(4095, 1), 1);
        let mut seen = old;
        let floor: usize = sheet
            .styles
            .iter_pages()
            .filter(|(_, p)| seen.insert(Arc::as_ptr(p)))
            .map(|(_, p)| std::mem::size_of::<StylePage>() + p.cols.payload_bytes())
            .sum();
        assert!(floor > 0);
        let bill = before.forked_payload_bytes(&sheet.styles);
        assert_eq!(bill, sheet.styles.forked_payload_bytes(&before));
        eprintln!("width={width} billed={bill} directory_floor={floor}");
        assert!(
            bill >= floor,
            "width={width} billed={bill} directory_floor={floor}"
        );
        if let Some(narrow) = previous {
            assert!(bill > narrow);
        }
        previous = Some(bill);
    }
}
