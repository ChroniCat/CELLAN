#![cfg(test)]

use super::*;
use crate::{cf::*, print};

fn block(col: u32, priority: u32, kind: CfKind) -> CfBlock {
    CfBlock {
        ranges: vec![(0, col, 1, col)],
        rules: vec![CfRule {
            kind,
            priority,
            stop: false,
        }],
        pivot: false,
    }
}

fn overlay(w: &Workbook, r: u32, c: u32) -> Overlay {
    let s = w.sheet(0);
    let mut st = CfStats::default();
    compute_stats(&s.cf, s, &mut st);
    overlay_at_with_eval_in(
        &s.cf,
        &st,
        s,
        r,
        c,
        |f, _, _| match f.trim_start_matches('=') {
            "$B$1" => Some(s.value(0, 1)),
            "$B$2" => Some(s.value(1, 1)),
            _ => None,
        },
        w.date_system,
    )
}
fn base() -> Workbook {
    let mut w = Workbook::new_blank();
    w.sheet_mut(0).cf.dxfs.push(Dxf {
        fill: Some([255, 0, 0]),
        ..Default::default()
    });
    w.sheet_mut(0).cf_dirty = true;
    w
}
#[test]
fn m5p2a_l_124_text_conditions_consider_numeric_values() {
    for (kind, want) in [
        (
            CfKind::Text {
                contains: "2".into(),
                dxf: 0,
            },
            true,
        ),
        (
            CfKind::TextMatch {
                op: TextOp::NotContains,
                text: "2".into(),
                dxf: 0,
            },
            false,
        ),
        (
            CfKind::TextMatch {
                op: TextOp::NotContains,
                text: "8".into(),
                dxf: 0,
            },
            true,
        ),
    ] {
        let mut w = base();
        put(&mut w, 0, 0, Value::Number(125.));
        w.sheet_mut(0).cf.blocks.push(block(0, 1, kind));
        assert_eq!(overlay(&w, 0, 0).fill.is_some(), want);
    }
}
#[test]
fn m5p2a_l_127_print_uses_conditional_number_format_without_changing_the_number() {
    let mut w = base();
    put(&mut w, 0, 0, Value::Number(0.25));
    put(&mut w, 1, 0, Value::Number(-0.25));
    w.sheet_mut(0).cf.dxfs[0] = Dxf {
        num_fmt: Some("0.0%".into()),
        ..Default::default()
    };
    w.sheet_mut(0).cf.blocks.push(block(
        0,
        1,
        CfKind::CellIs {
            op: CfOp::Greater,
            a: "0".into(),
            b: String::new(),
            dxf: 0,
        },
    ));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("number.xlsx");
    xlsx::save_atomic(&path, &w).unwrap();
    sample("127-conditional-number", &path);
    let w = xlsx::load(&path).unwrap();
    let layout = print::paginate(w.sheet(0), &print::effective_page_setup(&w, 0));
    let out = print::page_ops(&w, 0, &layout, 0);
    let texts = out
        .texts
        .iter()
        .map(|t| t.text.as_str())
        .collect::<Vec<_>>();
    assert!(
        texts.contains(&"25.0%") && texts.contains(&"-0.25"),
        "{texts:?}"
    );
    assert_eq!(w.sheet(0).value(0, 0), Value::Number(0.25));
    let mut w = w;
    let cf = &mut w.sheet_mut(0).cf;
    cf.dxfs.push(Dxf {
        num_fmt: Some("0.00".into()),
        ..Default::default()
    });
    cf.blocks.push(block(
        0,
        2,
        CfKind::Blanks {
            blank: false,
            dxf: 1,
        },
    ));
    let effective = |w: &Workbook, row| {
        overlay(w, row, 0)
            .number_format(&w.sheet(0).cf)
            .map(str::to_owned)
    };
    assert_eq!(effective(&w, 0).as_deref(), Some("0.0%"));
    assert_eq!(effective(&w, 1).as_deref(), Some("0.00"));
    w.sheet_mut(0).cf.blocks[0].rules[0].stop = true;
    assert_eq!(effective(&w, 0).as_deref(), Some("0.0%"));
    w.sheet_mut(0).cf.dxfs[0].num_fmt = None;
    assert_eq!(effective(&w, 0), None);
    assert_eq!(effective(&w, 1).as_deref(), Some("0.00"));
}
fn bar(color: [u8; 3], neg_color: Option<[u8; 3]>, show_value: bool) -> CfKind {
    CfKind::Bar {
        color,
        neg_color,
        min: Cfvo::min(),
        max: Cfvo::max(),
        show_value,
    }
}
#[test]
fn m5p2a_l_128_bar_and_icon_each_retain_the_highest_priority() {
    let mut w = base();
    put(&mut w, 0, 0, Value::Number(3.));
    put(&mut w, 1, 0, Value::Number(8.));
    let icon = |set: &str, show_value| CfKind::IconSet {
        set: set.into(),
        reverse: false,
        thresholds: [0., 33., 67.]
            .map(|v| Cfvo::new(CfvoKind::Percent, v))
            .to_vec(),
        show_value,
    };
    w.sheet_mut(0).cf.blocks = vec![
        block(0, 7, bar([0, 0, 255], None, true)),
        block(0, 8, bar([0, 255, 0], None, false)),
        block(0, 9, icon("3Arrows", true)),
        block(0, 10, icon("3Flags", false)),
    ];
    for _ in 0..2 {
        let o = overlay(&w, 0, 0);
        let b = o.bar_ext.unwrap();
        assert_eq!(o.bar.unwrap().1, b.color);
        let i = o.icon.unwrap();
        assert_eq!((b.color, b.show_value), ([0, 0, 255], true));
        assert_eq!((i.style, i.show_value), (IconStyle::Arrows, true));
        w.sheet_mut(0).cf.blocks.reverse();
    }
    w.sheet_mut(0).cf.blocks[1].rules[0].priority = 1;
    w.sheet_mut(0).cf.blocks[3].rules[0].priority = 2;
    let o = overlay(&w, 0, 0);
    let b = o.bar_ext.unwrap();
    assert_eq!((b.color, b.show_value), ([0, 255, 0], false));
    assert_eq!(o.bar.unwrap().1, b.color);
    assert!(!o.icon.unwrap().show_value);
}
#[test]
fn m5p2a_l_129_between_includes_reversed_literal_and_referenced_limits() {
    for (a, b) in [("8", "2"), ("2", "8"), ("$B$1", "$B$2")] {
        for op in [CfOp::Between, CfOp::NotBetween] {
            let mut w = base();
            put(&mut w, 0, 1, Value::Number(8.));
            put(&mut w, 1, 1, Value::Number(2.));
            w.sheet_mut(0).cf.blocks.push(block(
                0,
                1,
                CfKind::CellIs {
                    op,
                    a: a.into(),
                    b: b.into(),
                    dxf: 0,
                },
            ));
            for n in [1., 2., 5., 8., 9.] {
                put(&mut w, 0, 0, Value::Number(n));
                assert_eq!(
                    overlay(&w, 0, 0).fill.is_some(),
                    (2.0..=8.).contains(&n) == (op == CfOp::Between),
                    "{a} {b} {op:?} {n}"
                );
            }
        }
    }
}
#[test]
fn m5p2a_l_1696_numeric_duplicate_keys_match_text_consistently() {
    for (n, t) in [
        (1. / 3., "0.333333333333333"),
        (42., "42"),
        (42., "042"),
        (-0., "0"),
    ] {
        let mut w = base();
        put(&mut w, 0, 0, Value::Number(n));
        put(&mut w, 1, 0, Value::text(t));
        for unique in [false, true] {
            w.sheet_mut(0).cf.blocks = vec![block(0, 1, CfKind::Dup { unique, dxf: 0 })];
            let sh = w.sheet(0);
            let uncached = [0, 1].map(|r| {
                overlay_at(&sh.cf, &CfStats::default(), sh, r, 0, |_, _, _| false)
                    .fill
                    .is_some()
            });
            assert_eq!(uncached[0], uncached[1]);
            assert_eq!(
                [0, 1].map(|r| overlay(&w, r, 0).fill.is_some()),
                uncached,
                "{n} {t}"
            );
        }
    }
}
#[test]
fn m5p2a_l_281_custom_and_disabled_negative_bar_colors_roundtrip() {
    for fresh in [false, true] {
        let mut w = Workbook::new_blank();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bars.xlsx");
        for col in 0..3 {
            put(&mut w, 0, col, Value::Number(15.));
            put(&mut w, 1, col, Value::Number(-30.));
        }
        if !fresh {
            xlsx::save_atomic(&path, &w).unwrap();
            w = xlsx::load(&path).unwrap();
        }
        let colors = [Some([12, 88, 233]), Some([220, 53, 69]), None];
        for (i, neg) in colors.into_iter().enumerate() {
            w.sheet_mut(0).cf.blocks.push(block(
                i as u32,
                i as u32 + 1,
                bar([30, 90, 140], neg, false),
            ));
        }
        w.sheet_mut(0).cf_dirty = true;
        for _ in 0..2 {
            xlsx::save_atomic(&path, &w).unwrap();
            w = xlsx::load(&path).unwrap();
            sample("281-bars", &path);
            let part = xlsx::read_part(&path, "xl/worksheets/sheet1.xml").unwrap();
            let xml = std::str::from_utf8(&part).unwrap();
            assert_eq!(xml.matches("<x14:cfRule ").count(), 3);
            assert_eq!(xml.matches("<x14:id ").count(), 3);
            assert!(!xml.contains("urn:cellan:bar"));
            for (i, neg) in colors.into_iter().enumerate() {
                let CfKind::Bar {
                    neg_color,
                    color,
                    show_value,
                    ..
                } = w.sheet(0).cf.blocks[i].rules[0].kind
                else {
                    panic!()
                };
                assert_eq!(
                    (color, neg_color, show_value),
                    ([30, 90, 140], neg, false),
                    "column {i}"
                );
                assert_eq!(
                    overlay(&w, 1, i as u32).bar_ext.unwrap().color,
                    neg.unwrap_or(color)
                );
            }
            w.sheet_mut(0).cf_dirty = true;
        }
        for (i, neg) in [None, Some([40, 50, 60]), Some([70, 80, 90])]
            .into_iter()
            .enumerate()
        {
            w.sheet_mut(0).cf.blocks[i].rules[0].kind = bar([30, 90, 140], neg, true);
        }
        xlsx::save_atomic(&path, &w).unwrap();
        let w = xlsx::load(&path).unwrap();
        for (i, expected) in [[30, 90, 140], [40, 50, 60], [70, 80, 90]]
            .into_iter()
            .enumerate()
        {
            let rendered = overlay(&w, 1, i as u32).bar_ext.unwrap();
            assert_eq!(rendered.color, expected);
            assert!(rendered.show_value);
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("edit-bars.xlsx");
    let mut w = Workbook::new_blank();
    put(&mut w, 0, 0, Value::Number(50.));
    put(&mut w, 1, 0, Value::Number(-20.));
    for (lo, hi) in [(0., 100.), (-50., 200.)] {
        let rule = CfKind::Bar {
            color: [10, 120, 30],
            neg_color: Some([12, 88, 233]),
            show_value: true,
            min: Cfvo::new(CfvoKind::Num, lo),
            max: Cfvo::new(CfvoKind::Num, hi),
        };
        w.sheet_mut(0).cf.blocks = vec![block(0, 1, rule)];
        w.sheet_mut(0).cf_dirty = true;
        xlsx::save_atomic(&path, &w).unwrap();
        let part = xlsx::read_part(&path, "xl/worksheets/sheet1.xml").unwrap();
        let doc = roxmltree::Document::parse(std::str::from_utf8(&part).unwrap()).unwrap();
        let classic: Vec<_> = doc
            .descendants()
            .filter(|n| n.tag_name().name() == "cfvo")
            .filter_map(|n| n.attribute("val"))
            .map(|s| s.parse::<f64>().unwrap())
            .collect();
        let extended: Vec<_> = doc
            .descendants()
            .filter(|n| {
                n.has_tag_name(("http://schemas.microsoft.com/office/excel/2006/main", "f"))
            })
            .map(|n| n.text().unwrap().parse::<f64>().unwrap())
            .collect();
        assert_eq!(classic, [lo, hi]);
        assert_eq!(extended, classic);
        w = xlsx::load(&path).unwrap();
    }
    sample("281-edit-limits", &path);
}
#[test]
fn m5p2a_l_295_removing_a_bar_preserves_the_surviving_guid_and_negative_color() {
    let mut w = Workbook::new_blank();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("two.xlsx");
    for col in 0..2 {
        put(&mut w, 0, col, Value::Number(15.));
        put(&mut w, 1, col, Value::Number(-30.));
    }
    xlsx::save_atomic(&path, &w).unwrap();
    let part = "xl/worksheets/sheet1.xml";
    let xml = String::from_utf8(xlsx::read_part(&path, part).unwrap()).unwrap();
    let (mut bases, mut extensions) = (String::new(), String::new());
    let ids = [
        "{12345678-0001-0001-0001-000000000001}",
        "{12345678-0002-0002-0002-000000000002}",
    ];
    for (i, (col, positive, negative)) in [("A", "112233", "AB1223"), ("B", "556677", "0C58E9")]
        .into_iter()
        .enumerate()
    {
        let id = ids[i];
        let priority = i + 1;
        bases.push_str(&format!(r#"<conditionalFormatting sqref="{col}1:{col}2"><cfRule type="dataBar" priority="{priority}"><dataBar><cfvo type="min"/><cfvo type="max"/><color rgb="FF{positive}"/></dataBar><extLst><ext uri="{{B025F937-C7B1-47D3-B67F-A62EFF666E3E}}"><x14:id xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main">{id}</x14:id></ext></extLst></cfRule></conditionalFormatting>"#));
        extensions.push_str(&format!(r#"<x14:conditionalFormatting><x14:cfRule type="dataBar" id="{id}"><x14:dataBar><x14:cfvo type="min"/><x14:cfvo type="max"/><x14:negativeFillColor rgb="FF{negative}"/></x14:dataBar></x14:cfRule><xm:sqref>{col}1:{col}2</xm:sqref></x14:conditionalFormatting>"#));
    }
    let xml=xml.replace("</sheetData>",&format!("</sheetData>{bases}")).replace("</worksheet>",&format!(r#"<extLst><ext uri="{{78C0D931-6437-407d-A8EE-F0AAD7539E65}}" xmlns:x14="http://schemas.microsoft.com/office/spreadsheetml/2009/9/main" xmlns:xm="http://schemas.microsoft.com/office/excel/2006/main"><x14:conditionalFormattings>{extensions}</x14:conditionalFormattings></ext></extLst></worksheet>"#));
    crate::patch::append_entry(&path, part, xml.as_bytes()).unwrap();
    w = xlsx::load(&path).unwrap();
    assert_eq!(w.sheet(0).cf.blocks.len(), 2);
    w.sheet_mut(0).cf.blocks.remove(0);
    for prio in [2, 1] {
        w.sheet_mut(0).cf.blocks[0].rules[0].priority = prio;
        w.sheet_mut(0).cf_dirty = true;
        xlsx::save_atomic(&path, &w).unwrap();
        let xml = String::from_utf8(xlsx::read_part(&path, part).unwrap()).unwrap();
        assert!(xml.contains(ids[1]) && !xml.contains(ids[0]), "{xml}");
        w = xlsx::load(&path).unwrap();
        assert_eq!(overlay(&w, 1, 1).bar_ext.unwrap().color, [12, 88, 233]);
    }
    sample("295-remaining", &path);
}
