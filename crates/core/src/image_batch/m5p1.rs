//! A folder that was not read to the end cannot prove that a file name is unique.
#![cfg(test)]

use super::*;
use crate::model::Cell;

fn file(folder: &str, name: &str) -> IndexedImageFile {
    let path = Path::new(folder).join(name);
    IndexedImageFile {
        file_name: name.into(),
        stem: path.file_stem().unwrap().to_string_lossy().into_owned(),
        ext: "png".into(),
        size_bytes: 1,
        path,
    }
}

fn keys(rows: u32, key: &str) -> Workbook {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::text("编号"), formula: None });
    for row in 1..=rows {
        wb.sheets[0].set(row, 0, Cell { value: Value::text(key), formula: None });
    }
    wb
}

fn plan(wb: &Workbook, files: Vec<IndexedImageFile>, truncated: bool) -> MatchPlan {
    let opts = MatchInsertOptions { skip_header: true, header_row: Some(0), ..Default::default() };
    plan_match_insert(wb, 0, files, truncated, &opts, &|| false).unwrap()
}

#[test]
fn m5p1_1357_a_cut_short_scan_never_yields_an_insertable_match() {
    let wb = keys(1, "sku");
    // Both files were read: the name is ambiguous.
    let both = plan(&wb, vec![file("根", "sku.png"), file("根/子", "sku.png")], false);
    assert_eq!((both.matched_count, both.ambiguous_count), (0, 1));
    assert_eq!(both.matched_rows().count(), 0);
    // The scan stopped before the second one: nothing may be written.
    let cut = plan(&wb, vec![file("根", "sku.png")], true);
    assert_eq!(cut.matched_rows().count(), 0, "{:?}", cut.rows);
    assert_eq!(cut.matched_count, 0, "{:?}", cut.rows);
    assert_eq!((cut.unconfirmed_count, cut.missing_count), (1, 0));
    // Only the root folder was asked for, and all of it was read.
    let root = plan(&wb, vec![file("根", "sku.png")], false);
    assert_eq!((root.matched_count, root.matched_rows().count()), (1, 1));
}

#[test]
fn m5p1_1357_rows_past_the_limit_are_reported_with_their_place() {
    // Row 1 is the title, so 10000 keys end at sheet row 10001 and one more is left out.
    for (rows, left) in [(10_000, None), (10_001, Some((10_001, 1))), (10_003, Some((10_001, 3)))] {
        let plan = plan(&keys(rows, "sku"), vec![file("根", "sku.png")], false);
        assert_eq!((plan.matched_rows().count(), plan.rows_left), (MAX_MATCH_ROWS, left), "{rows}");
        assert_eq!(plan.rows.last().unwrap().row, 10_000);
    }
}
