#![cfg(test)]

use super::*;

fn settle(a: &mut SheetApp) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while a.pivot_ui.bg_rx.is_some() || a.pivot_ui.bg_filter_pages_rx.is_some() || a.has_pending_save() {
        a.poll_pivot_model_bg();
        crate::doc_io::save::poll_save(a);
        assert!(std::time::Instant::now() < until, "{}", a.status);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

fn total(wb: &sheetcore::Workbook, id: u64) -> Value {
    let p = wb.pivots.iter().find(|p| p.id == id).unwrap();
    wb.sheet(p.target_sheet).value(p.rect.2, p.rect.3)
}

#[test]
fn m5p1_1410_first_refresh_reads_every_appended_row() {
    let env = TestEnv::new("m5p1-1410");
    env.sc("SC_AUTO_SHARE", "0");
    for (n, auto) in [(50_000u32, true), (50_001, true), (50_001, false)] {
        let mut a = report_app(auto);
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        a.app.prefs.autorecover = false;
        let id = a.wb.pivots[0].id;
        a.wb.sheets[0].set(1, 1, number(1.));
        assert!(a.recompute_pivot_by_id_checked(id, "init", false));
        settle(&mut a);
        for r in 2..=n + 1 {
            a.wb.sheets[0].set(r, 0, text("North"));
            a.wb.sheets[0].set(r, 1, number(if r == n + 1 { 900_000. } else { 1. }));
        }
        let expected = Value::Number(f64::from(n) + 900_000.);
        if auto {
            a.tick_pivot_auto_refresh();
        } else {
            a.sheet_idx = 1;
            a.sel = (1, 1);
            a.sel_end = a.sel;
            a.refresh_pivots_modern(false);
        }
        settle(&mut a);
        assert_eq!(total(&a.wb, id), expected, "追加 {n} 行，自动刷新={auto}，首次刷新");
        let p = &a.wb.pivots[0];
        assert_eq!(p.spec.source, (0, 0, n + 1, 1));
        assert_eq!(p.last_source_rev, a.wb.sheet(0).cell_revision());
        if n == 50_000 {
            continue;
        }
        let path = env.path(&format!("grown-{auto}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&path).unwrap();
        let p = &reopened.pivots[0];
        assert_eq!(reopened.sheet(1).value(p.rect.2, p.rect.3), expected, "重开后");
        assert_eq!(p.spec.source, (0, 0, n + 1, 1));
        a.refresh_pivots_modern(true);
        settle(&mut a);
        assert_eq!(total(&a.wb, id), expected, "再次刷新不变");
    }
}

/// 2025-03-01 (20), 2025-03-02 (8) and 2024-05-01 (7), filtered on the date column by a rule the
/// file set: the year 2025, or the month of March.
fn dated_report(group: GroupBy, label: &str) -> (Box<SheetApp>, u64, Vec<String>) {
    let mut a = report_app(false);
    a.app.autosave = false;
    a.app.prefs.backup_enabled = false;
    a.app.prefs.autorecover = false;
    let style = a.wb.styles.intern(sheetcore::style::CellStyle { format: "yyyy-mm-dd".into(), ..Default::default() });
    let data = &mut a.wb.sheets[0];
    for (c, h) in ["日期", "地区", "金额"].into_iter().enumerate() {
        data.set(0, c as u32, text(h));
    }
    for (i, (day, amount)) in [(45717., 20.), (45718., 8.), (45413., 7.)].into_iter().enumerate() {
        let r = i as u32 + 1;
        data.set(r, 0, number(day));
        data.set_style(r, 0, style);
        data.set(r, 1, text("华东"));
        data.set(r, 2, number(amount));
    }
    let days: Vec<String> = [45717., 45718.]
        .map(|d| sheetcore::pivot::typed_member_key(&Value::Number(d), &GroupBy::None, true))
        .to_vec();
    let p = &mut a.wb.pivots[0];
    p.options.auto_expand_source = true;
    p.spec.source = (0, 0, 3, 2);
    p.spec.rows = vec![AxisField::plain(1)];
    p.spec.values[0].col = 2;
    p.spec.filters = vec![FilterField { col: 0, keep: days.clone() }];
    p.options.page_groups.insert(0, (group, vec![label.into()]));
    p.options.page_multiple.insert(0);
    p.ensure_ext_synced();
    let id = p.id;
    assert!(a.recompute_pivot_by_id_checked(id, "init", false), "{}", a.status);
    settle(&mut a);
    assert_eq!(total(&a.wb, id), Value::Number(28.));
    (a, id, days)
}

#[test]
fn m5p1_1413_generated_day_pages_keep_their_own_day_after_refresh() {
    let env = TestEnv::new("m5p1-1413");
    env.sc("SC_AUTO_SHARE", "0");
    for (name, group) in [("年", GroupBy::Year), ("月", GroupBy::Month)] {
        // The label the grouping itself gives the first day.
        let label = sheetcore::pivot::member_key(&Value::Number(45717.), &group);
        let (mut a, id, days) = dated_report(group, &label);
        let rule = a.wb.pivots[0].options.page_groups.clone();
        assert_eq!(rule.len(), 1);
        assert_eq!(a.show_pivot_filter_pages(id, 0).unwrap(), 2, "{name}");
        settle(&mut a);
        let pages: Vec<(u64, f64)> = days
            .iter()
            .zip([20., 8.])
            .map(|(day, amount)| {
                let p = a.wb.pivots.iter().find(|p| p.id != id && p.spec.filters[0].keep == [day.clone()]);
                (p.unwrap().id, amount)
            })
            .collect();
        let check = |a: &SheetApp, step: &str| {
            for &(page, amount) in &pages {
                assert_eq!(total(&a.wb, page), Value::Number(amount), "{name} {step}");
            }
        };
        check(&a, "生成后");
        // One page after another, then everything at once.
        for &(page, _) in &pages {
            let p = a.wb.pivots.iter().find(|p| p.id == page).unwrap();
            (a.sheet_idx, a.sel) = (p.target_sheet, p.anchor);
            a.sel_end = a.sel;
            a.refresh_pivots_modern(false);
            settle(&mut a);
            check(&a, "单页刷新");
        }
        // A later day of the same period reaches the original report only.
        a.wb.sheets.iter_mut().find(|s| s.name == "Data").unwrap().set(4, 0, number(45719.));
        let data = a.wb.sheets.iter().position(|s| s.name == "Data").unwrap();
        let style = a.wb.sheet(data).style_of(1, 0);
        a.wb.sheets[data].set_style(4, 0, style);
        a.wb.sheets[data].set(4, 1, text("华东"));
        a.wb.sheets[data].set(4, 2, number(100.));
        a.refresh_pivots_modern(true);
        settle(&mut a);
        check(&a, "全部刷新");
        assert_eq!(total(&a.wb, id), Value::Number(128.), "{name} 原表继续跟随");
        assert_eq!(a.wb.pivots.iter().find(|p| p.id == id).unwrap().options.page_groups, rule);

        let path = env.path(&format!("pages-{}.xlsx", if name == "年" { "y" } else { "m" }));
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        a.wb = sheetcore::xlsx::load(&path).unwrap();
        let by_day = |a: &SheetApp| -> Vec<Value> {
            days.iter()
                .map(|day| {
                    let p = a.wb.pivots.iter().find(|p| p.name != "Sales" && p.spec.filters[0].keep == [day.clone()]);
                    let p = p.unwrap_or_else(|| panic!("{:?}", a.wb.pivots.iter().map(|p| &p.spec.filters).collect::<Vec<_>>()));
                    a.wb.sheet(p.target_sheet).value(p.rect.2, p.rect.3)
                })
                .collect()
        };
        assert_eq!(by_day(&a), [Value::Number(20.), Value::Number(8.)], "{name} 重开后");
        a.refresh_pivots_modern(true);
        settle(&mut a);
        assert_eq!(by_day(&a), [Value::Number(20.), Value::Number(8.)], "{name} 重开后再刷新");
    }
}
