#![cfg(test)]
use super::*;
use crate::m5p2b_s_work as work;
use sheetcore::{
    Cell, Sheet,
    pivot_multi::{PivotLayout, PivotSpec2, ValueField},
};

fn report(ctx: &egui::Context, n: u32) -> (Box<SheetApp>, u64) {
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.doc.collab.auto_share = false;
    a.app.autosave = false;
    a.wb.sheets.truncate(1);
    a.wb.sheets.push(Sheet::new("Report"));
    a.sheet_idx = 1;
    let s = a.wb.sheet_mut(0);
    s.name = "Data".into();
    for (i, h) in ["Region", "Item", "Amount"].into_iter().enumerate() {
        s.set(
            0,
            i as u32,
            Cell {
                value: Value::text(h),
                formula: None,
            },
        );
    }
    for r in 1..=n {
        for (c, suffix) in [(0, "region"), (1, "item")] {
            let label = if r == 1 {
                "AA".to_owned()
            } else {
                format!("{suffix}{r:04}")
            };
            s.set(
                r,
                c,
                Cell {
                    value: Value::text(label),
                    formula: None,
                },
            );
        }
        s.set(
            r,
            2,
            Cell {
                value: Value::Number(r as f64),
                formula: None,
            },
        );
    }
    let spec = PivotSpec2 {
        source: (0, 0, n, 2),
        rows: vec![AxisField::plain(0), AxisField::plain(1)],
        cols: vec![],
        values: vec![ValueField {
            col: 2,
            agg: Agg::Sum,
            label: None,
            show_as: ShowAs::Normal,
            base: None,
        }],
        filters: vec![],
        layout: PivotLayout::default(),
    };
    let mut p = PivotTableModel::new(
        "Sales".into(),
        "Data".into(),
        Some(s.identity),
        1,
        (0, 0),
        spec,
    );
    p.options.auto_refresh = false;
    p.options.auto_expand_source = false;
    p.ensure_ext_synced();
    let id = p.id;
    a.wb.pivots.push(p);
    assert!(
        a.recompute_pivot_by_id_checked(id, "seed", false),
        "{}",
        a.status
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while a.pivot_ui.bg_rx.is_some() {
        assert!(std::time::Instant::now() < deadline);
        a.poll_pivot_model_bg();
        std::thread::yield_now();
    }
    (a, id)
}

#[test]
fn m5p2b_s_1488_extract_two_level_selection_without_rescanning_collapse_buttons() {
    let env = crate::test_env::TestEnv::new("s-view-members");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    for n in [64, 256] {
        let (mut a, _) = report(&ctx, n);
        let p = &a.wb.pivots[0];
        let expected = p
            .last_meta
            .collapse_buttons
            .iter()
            .filter(|b| b.is_row)
            .filter_map(|b| b.path.first().cloned())
            .collect::<HashSet<_>>();
        assert_eq!(expected.len(), n as usize);
        let button = p
            .last_meta
            .collapse_buttons
            .iter()
            .find(|b| b.is_row)
            .unwrap();
        work::take();
        let ctx = a.pivot_cell_context_at(0, button.row, button.col);
        assert!(matches!(
            ctx,
            PivotCellContext::AxisLabel {
                collapsible: true,
                ..
            }
        ));
        assert!(work::take() > 0, "context menu still needs the button");
        let end = p.rect.2 - 1;
        a.sel = (1, 0);
        a.sel_end = (end, 0);
        work::take();
        let keys = a.selected_axis_item_keys(0, true, 0);
        let inspections = work::take();
        eprintln!("parents={n}, inspected={inspections}, keys={}", keys.len());
        assert_eq!(keys.len(), expected.len());
        assert_eq!(keys.iter().cloned().collect::<HashSet<_>>(), expected);
        assert!(
            inspections <= 16 * n as usize,
            "{n} parents: {inspections} button comparisons"
        );
    }
}

#[test]
fn m5p2b_s_1469_calculated_item_window_reuses_members_and_lays_out_visible_rows() {
    let env = crate::test_env::TestEnv::new("s-view-calculated-item");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let (mut a, id) = report(&ctx, 512);
    a.open_pivot_calc_item_dialog(id);
    let time = std::cell::Cell::new(0.);
    let frame = |a: &mut SheetApp, events: Vec<egui::Event>| {
        time.set(time.get() + 1. / 60.);
        let input = egui::RawInput {
            time: Some(time.get()),
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1420., 960.),
            )),
            events,
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| a.draw_pivot_calc_item_dialog(ctx));
        assert!(a.pivot_ui.calc_item_dialog.is_some());
        output
    };
    for _ in 0..3 {
        let _ = frame(&mut a, vec![]);
    }
    for _ in 0..3 {
        work::take();
        let _ = frame(&mut a, vec![]);
        let touched = work::take();
        eprintln!("calculated item touched={touched}");
        assert!(
            (1..=64).contains(&touched),
            "copied or laid out {touched} items after warm-up"
        );
    }
    let click = |a: &mut SheetApp, label: &str| {
        fn locate(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(t) if t.galley.text() == label => {
                    Some(t.pos + t.galley.size() * 0.5)
                }
                egui::Shape::Vec(v) => v.iter().find_map(|item| locate(item, label)),
                _ => None,
            }
        }
        let output = frame(a, vec![]);
        let pos = output
            .shapes
            .iter()
            .find_map(|s| locate(&s.shape, label).filter(|p| s.clip_rect.contains(*p)))
            .unwrap_or_else(|| panic!("missing {label}"));
        let _ = frame(a, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = frame(
                a,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                }],
            );
        }
    };
    click(&mut a, "AA");
    click(&mut a, crate::i18n::pick("插入项(I)", "Insert Item"));
    assert_eq!(
        a.pivot_ui.calc_item_dialog.as_ref().unwrap().formula,
        "=Region[AA]"
    );
    a.pivot_ui.calc_item_dialog.as_mut().unwrap().formula = "=0".into();
    // Start a new double-click. Otherwise egui groups the preceding item and
    // button clicks into the same multi-click sequence.
    time.set(time.get() + 1.);
    click(&mut a, "region0002");
    assert_eq!(a.pivot_ui.calc_item_dialog.as_ref().unwrap().formula, "=0");
    click(&mut a, "region0002");
    assert_eq!(
        a.pivot_ui.calc_item_dialog.as_ref().unwrap().formula,
        "='region0002'"
    );
}
