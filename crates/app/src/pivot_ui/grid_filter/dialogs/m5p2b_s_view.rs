#![cfg(test)]
use super::*;
use crate::m5p2b_s_work as work;
use sheetcore::{
    Value,
    pivot::{GroupBy, typed_member_key},
};

fn draw(
    ctx: &egui::Context,
    dlg: &mut PivotRuleDialog,
    items: &[DistinctFieldItem],
    cache: &mut RulePreview,
) -> String {
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1440., 900.))),
        ..Default::default()
    };
    let out = ctx.run(input, |ctx| {
        let _ = draw_rule_dialog_cached(
            ctx,
            dlg,
            "Entries",
            items,
            cache,
            &[],
            Some(DateSystem::D1900),
            false,
        );
    });
    out.shapes
        .iter()
        .filter_map(|sh| match &sh.shape {
            egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn preview(date: bool) {
    let ctx = egui::Context::default();
    let items = (0..512)
        .map(|i| {
            let label = format!("Entry{i:06}");
            let key = if date {
                typed_member_key(&Value::Number(40_000. + i as f64), &GroupBy::None, true)
            } else {
                label.clone()
            };
            DistinctFieldItem { label, key }
        })
        .collect::<Vec<_>>();
    let field_with = |items| {
        super::super::GridFilterField::new(
            super::super::PivotFilterTarget::RowField(0),
            "Entries".into(),
            super::super::FieldFilterSettings {
                col: 0,
                group: GroupBy::None,
                items: vec![],
                page_multiple: false,
                sort: FieldSortMode::default(),
                top_n: None,
                label_filter: None,
                date_filter: None,
                value_filter: None,
            },
            items,
            Default::default(),
            Some(DateSystem::D1900),
        )
    };
    let mut field = field_with(items);
    let mut dlg = if date {
        PivotRuleDialog::Date {
            kind: DateFilterKind::OnOrAfter,
            first: "2000-01-01".into(),
            last: String::new(),
            focus_first: false,
        }
    } else {
        PivotRuleDialog::Label {
            op: CmpOp::Begins,
            inverted: false,
            val1: "Entry".into(),
            val2: String::new(),
            focus_first: false,
        }
    };
    for _ in 0..3 {
        draw(&ctx, &mut dlg, &field.items, &mut field.preview);
    }
    work::take();
    for _ in 0..3 {
        let text = draw(&ctx, &mut dlg, &field.items, &mut field.preview);
        assert!(text.contains("512/512"), "{text}");
        if !date {
            assert!(text.contains("Entry000002"));
            assert!(!text.contains("Entry000003"));
        }
    }
    let repeated = work::take();
    eprintln!("date={date}, repeated={repeated}");
    match &mut dlg {
        PivotRuleDialog::Label { val1, .. } => *val1 = "Other".into(),
        PivotRuleDialog::Date { first, .. } => *first = "2030-01-01".into(),
        _ => unreachable!(),
    }
    for _ in 0..2 {
        draw(&ctx, &mut dlg, &field.items, &mut field.preview);
    }
    let changed = draw(&ctx, &mut dlg, &field.items, &mut field.preview);
    assert!(!changed.contains("512/512"), "{changed}");
    assert_eq!(work::take(), 512);
    // Replace candidates with a different allocation but the same length.
    let mut next = field.items.clone();
    for item in &mut next {
        if date {
            item.key = typed_member_key(&Value::Number(60_000.), &GroupBy::None, true);
        } else {
            item.label = format!("Other{}", item.label);
        }
    }
    field = field_with(next);
    let text = draw(&ctx, &mut dlg, &field.items, &mut field.preview);
    assert!(text.contains("512/512"), "{text}");
    assert_eq!(work::take(), 512);
    assert_eq!(
        repeated, 0,
        "unchanged preview re-tested candidate captions or dates"
    );
}
#[test]
fn m5p2b_s_1451_label_preview_skips_unchanged_members() {
    let _env = crate::test_env::TestEnv::new("s-view-label");
    preview(false);
}
#[test]
fn m5p2b_s_1451_date_preview_skips_unchanged_members() {
    let _env = crate::test_env::TestEnv::new("s-view-date");
    preview(true);
}
