#![cfg(test)]

use super::*;
#[test]
fn m5p2a_l_507_color_switch_resets_large_list_counters() {
    let _env = crate::test_env::TestEnv::new("ocr-fcolor");
    let ctx = egui::Context::default();
    let text = |s: &str| Cell {
        value: Value::text(s),
        formula: None,
    };
    for n in [3, 100000, 100001] {
        let mut w = sheetcore::Workbook::new_blank();
        let sid = w.styles.intern(sheetcore::style::CellStyle {
            fill: Some([228, 0, 0]),
            ..Default::default()
        });
        let sh = w.sheet_mut(0);
        sh.set(0, 0, text("Code"));
        sh.set(1, 0, text("ΟΣ"));
        sh.set_style(1, 0, sid);
        sh.set(2, 0, text("ABC"));
        sh.set(n, 0, text("ΟΣΟ"));
        sh.filter = Some(Filter::new(0, 0, n, 0));
        let mut st = FilterPopup::open_for_range_in_workbook(
            &w,
            0,
            0,
            (0, 0, n, 0),
            0,
            egui::pos2(60., 60.),
            Some(ctx.clone()),
        )
        .unwrap();
        let wait = |st: &mut FilterPopup| {
            if let Some(rx) = st.loading.take() {
                st.list = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            }
            if let Some(rx) = st.meta_loading.take() {
                let _ = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            }
        };
        wait(&mut st);
        st.list
            .apply_choice_action(ChoiceAction::SelectAll, &mut st.changed_choices);
        println!(
            "cancel all n={n} checked={} total={} actual={}",
            st.list.checked,
            st.list.checked_total,
            (0..st.list.items.len())
                .filter(|&i| st.list.item_checked(i))
                .count()
        );
        st.selection_touched = false;
        st.changed_choices = Default::default();
        st.list.clear_drafts_for_color_switch();
        st.date_draft = Default::default();
        let mut f = w.sheet(0).filter.clone().unwrap();
        f.set_col_colors(
            0,
            vec![sheetcore::sort_filter::ColorFilter::Fill(Some([228, 0, 0]))],
        );
        assert!(w.apply_filter_for_range(0, (0, 0, n, 0), Some(f)).is_some());
        assert!(st.refresh_source_in_workbook(&w, 0, 1));
        wait(&mut st);
        let actual = (0..st.list.items.len())
            .filter(|&i| st.list.item_checked(i))
            .count();
        assert!(actual > 0);
        assert_eq!(st.list.checked, actual, "range={n}");
        assert_eq!(st.list.checked_total, actual);
        assert_eq!(st.list.checked_rows_total, n as u64);
    }
}
