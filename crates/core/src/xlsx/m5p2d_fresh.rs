#![cfg(test)]

use crate::{Cell, Sheet, Value, Workbook, style::CellStyle, xlsx};

#[test]
fn m5p2d_233_first_style_row_is_independent_of_the_first_styled_column() {
    let dir = tempfile::tempdir().unwrap();
    for (idx, (bottom, top, with_value)) in [
        (19, 0, None),
        (19, 0, Some(29)),
        (19, 0, Some(0)),
        (256, 0, None),
        (280, 257, None),
    ]
    .into_iter()
    .enumerate()
    {
        let mut w = Workbook::new_blank();
        let fill = Some([23, 51, 114]);
        let sid = w.styles.intern(CellStyle {
            fill,
            ..Default::default()
        });
        let sh = &mut w.sheets[0];
        sh.set_style(bottom, 0, sid);
        sh.set_style(top, 1, sid);
        if let Some(row) = with_value {
            sh.set(
                row,
                2,
                Cell {
                    value: Value::Number(2.),
                    formula: None,
                },
            );
        }
        let p = dir.path().join(format!("color-{idx}.xlsx"));
        xlsx::save_atomic(&p, &w).unwrap();
        let after = xlsx::load(&p).unwrap();
        let xml = crate::patch::stage_read_part(&p, "xl/worksheets/sheet1.xml").unwrap();
        let xml = String::from_utf8(xml).unwrap();
        for (r, c, name) in [(bottom, 0, "A"), (top, 1, "B")] {
            assert!(
                xml.contains(&format!("r=\"{name}{}\"", r + 1)),
                "{idx} {xml}"
            );
            assert_eq!(after.styles.get(after.sheet(0).style_of(r, c)).fill, fill);
            assert_eq!(after.sheet(0).value(r, c), Value::Empty);
        }
    }
}

// The current allocator already advances the suffix after every collision.
#[test]
fn m5p2d_192_scoped_source_names_survive_consecutive_fallback_collisions() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("legacy.xlsx");
    let mut w = Workbook::new_blank();
    w.sheets.push(Sheet::new("Other"));
    xlsx::save_atomic(&p, &w).unwrap();
    let mut xml =
        String::from_utf8(crate::patch::stage_read_part(&p, "xl/workbook.xml").unwrap()).unwrap();
    let mut names = String::new();
    for (i, suffix) in [4, 5, 6, 4].into_iter().enumerate() {
        names.push_str(&format!(r#"<definedName name="_sc_src_4_{suffix}" localSheetId="{}">"CSV|file{i}.csv|,|1|0|0|1|1"</definedName>"#,usize::from(i==3)));
    }
    xml = if xml.contains("</definedNames>") {
        xml.replace("</definedNames>", &format!("{names}</definedNames>"))
    } else {
        xml.replace(
            "</sheets>",
            &format!("</sheets><definedNames>{names}</definedNames>"),
        )
    };
    crate::patch::append_entry(&p, "xl/workbook.xml", xml.as_bytes()).unwrap();
    let mut orig = xlsx::load(&p).unwrap();
    assert_eq!(orig.sources.len(), 4);
    assert_eq!(orig.sources[0].name, orig.sources[3].name);
    let texts = |w: &Workbook| {
        let mut s = w
            .sources
            .iter()
            .map(|x| x.to_name_text())
            .collect::<Vec<_>>();
        s.sort();
        s
    };
    let before = texts(&orig);
    for n in 0..2 {
        orig.sheets[0].set(
            n,
            1,
            Cell {
                value: Value::Number(3.),
                formula: None,
            },
        );
        orig.dirty = true;
        xlsx::save_atomic(&p, &orig).unwrap();
        orig = xlsx::load(&p).unwrap();
        assert_eq!(texts(&orig), before);
        let names: std::collections::HashSet<_> =
            orig.sources.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names.len(), 4);
        assert!(names.contains("_sc_src_4_7"));
    }
}
