#![cfg(test)]

use super::*;
use crate::{Cell, Value, Workbook, xlsx};
#[test]
fn m5p2d_264_scattered_link_gaps_are_absent_after_refresh_xml_and_reopen() {
    for count in [256u32, 257, 400] {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("Report.xlsx");
        let mut src = Workbook::new_blank();
        src.sheets[0].name = "Data".into();
        let mut report = Workbook::new_blank();
        report.links.push(ExternalBook {
            index: 1,
            target: "Source.xlsx".into(),
            sheets: vec!["Data".into()],
            refreshed: true,
            ..Default::default()
        });
        for i in 0..count {
            src.sheets[0].set(
                2 * i,
                0,
                Cell {
                    formula: None,
                    value: Value::Number(100. + i as f64),
                },
            );
            src.sheets[0].set(
                2 * i + 1,
                0,
                Cell {
                    formula: None,
                    value: Value::text("UNREFERENCED_GAP"),
                },
            );
            report.sheets[0].set(
                i,
                0,
                Cell {
                    value: Value::Empty,
                    formula: Some(format!("=[1]Data!A{}", 2 * i + 1).into()),
                },
            );
        }
        xlsx::save_atomic(&dir.path().join("Source.xlsx"), &src).unwrap();
        report.path = Some(p.clone());
        let filters = build_book_filters(&report);
        let mut inline = report.links[0].clone();
        assert!(sync_link_from_workbook_filtered(
            &mut inline,
            &src,
            Some(&filters[0])
        ));
        assert_eq!(refresh(&mut report).ok, 1);
        // Deliberately contaminate a copy to independently test XML projection.
        let mut stale = report.clone();
        stale.links[0]
            .cache
            .insert((0, 511, 0), Value::text("UNREFERENCED_GAP"));
        xlsx::save_atomic(&p, &stale).unwrap();
        let reopened = xlsx::load(&p).unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&p).unwrap()).unwrap();
        let xml = read_zip_part(&mut zip, &reopened.links[0].part).unwrap();
        let refs: Vec<_> = xml
            .split("<cell r=\"")
            .skip(1)
            .map(|s| s.split('"').next().unwrap().to_owned())
            .collect();
        assert_eq!(
            refs,
            (0..count)
                .map(|i| format!("A{}", 2 * i + 1))
                .collect::<Vec<_>>()
        );
        assert!(!xml.contains("UNREFERENCED_GAP"));
        for link in [&inline, &report.links[0], &reopened.links[0]] {
            assert_eq!(link.cache.len(), count as usize);
            for i in 0..count {
                assert_eq!(
                    link.cache.get(&(0, i * 2, 0)),
                    Some(&Value::Number(100. + i as f64))
                );
            }
        }
    }
}

#[test]
fn m5p2d_264_sparse_and_full_height_ranges_share_no_bounding_box() {
    let mut filter = BookFilter {
        any_ref: true,
        ..Default::default()
    };
    let mut ranges: Vec<_> = (0..1024u32).map(|i| (2 * i, i % 7, 2 * i, i % 7)).collect();
    ranges.extend([(3, 20, 15, 21), (7, 21, 73, 23), (0, 31, u32::MAX, 31)]);
    filter.by_sheet.insert("data".into(), ranges.clone());
    let mut link = ExternalBook {
        index: 1,
        target: "source.xlsx".into(),
        sheets: vec!["Data".into()],
        ..Default::default()
    };
    let mut expected = Vec::new();
    for r in [
        0u32, 3, 7, 16, 73, 74, 511, 512, 1023, 2046, 2047, 1_048_575,
    ] {
        for c in [0, 1, 2, 3, 4, 5, 6, 9, 20, 21, 22, 23, 24, 30, 31, 32] {
            link.cache.insert((0, r, c), Value::Number(7.));
            if ranges
                .iter()
                .any(|&(a, b, x, y)| (a..=x).contains(&r) && (b..=y).contains(&c))
            {
                let mut coord = String::new();
                push_col_letters(&mut coord, c);
                expected.push(format!("{coord}{}", r + 1));
            }
        }
    }
    let resolved = filter.resolve(&link.sheets, &[]);
    let xml = sheet_data_xml_filtered(&link, Some(&resolved));
    let actual: Vec<_> = xml
        .split("<cell r=\"")
        .skip(1)
        .map(|s| s.split('"').next().unwrap().to_owned())
        .collect();
    assert_eq!(actual, expected);
}
