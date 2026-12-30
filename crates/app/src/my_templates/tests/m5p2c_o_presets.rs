#![cfg(test)]

use super::*;
use crate::i18n::{self, AppLang};

const ORDER: [&str; 6] = [
    "月度收支预算表",
    "费用报销单",
    "销售业绩统计表",
    "库存进销存台账",
    "项目进度计划表",
    "员工考勤统计表",
];

fn gallery(count: usize) -> Probe {
    let mut p = Probe::new();
    p.go_home();
    p.until("等后台读完自己的模板和预设", |app| {
        app.app.my_templates.items().len() == count
    });
    p.click("模板库");
    p
}

fn visible_count(p: &mut Probe, label: &str) -> usize {
    p.nodes(Role::Button)
        .iter()
        .filter(|(name, _)| name == label)
        .count()
}

fn right_click_card(p: &mut Probe, name: &str) {
    let nodes = p.nodes(Role::Button);
    let (_, pos) = nodes
        .iter()
        .find(|(label, _)| label == name)
        .expect("预设卡片");
    let _ = p.step(vec![egui::Event::PointerMoved(*pos)]);
    for pressed in [true, false] {
        let _ = p.step(vec![egui::Event::PointerButton {
            pos: *pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }]);
    }
}

#[test]
fn six_presets_require_confirmation_keep_blank_and_restore_across_restarts() {
    let env = TestEnv::new("home-preset-round-trip");
    let _controls = env.chinese_controls();
    let folder = dir(&env);
    store::save_workbook(&folder, &book(730.0), ORDER[0], &[]).unwrap();
    let private_path = folder.join("月度收支预算表.xlsx");
    let private_bytes = std::fs::read(&private_path).unwrap();
    let mut p = gallery(1);
    let initial_uid = p.app.doc_uid;
    assert_eq!(visible_count(&mut p, ORDER[0]), 2);
    assert!(!p.has("删除预设：空白工作簿"));
    assert!(!p.has("恢复预设"));
    right_click_card(&mut p, "空白工作簿");
    assert!(!p.has("删除预设…"));

    p.click("删除预设：月度收支预算表");
    assert!(p.app.app.my_templates.dialog_open());
    p.click("取消");
    assert!(!p.has("恢复预设"));
    p.click("删除预设：月度收支预算表");
    p.key(egui::Key::Escape, egui::Modifiers::NONE);
    assert!(!p.app.app.my_templates.dialog_open());
    assert!(p.has("返回主页"));
    assert_eq!(visible_count(&mut p, ORDER[0]), 2);

    for name in ORDER {
        let button = format!("删除预设：{name}");
        p.click(&button);
        assert!(p.app.app.my_templates.dialog_open());
        p.click("删除");
        p.settle();
        assert_eq!(
            crate::frame_pipeline::floating_toast_text(&p.ctx).as_deref(),
            Some("已删除预设，可在模板库恢复")
        );
        assert!(!p.has(&button));
        assert!(p.has("空白工作簿"));
        assert!(p.has("恢复预设"));
        assert_eq!(p.app.doc_uid, initial_uid, "删除按钮不能同时打开卡片");
        assert_eq!(visible_count(&mut p, name), usize::from(name == ORDER[0]));
    }
    assert_eq!(names(&folder), [ORDER[0]]);
    assert_eq!(std::fs::read(&private_path).unwrap(), private_bytes);
    drop(p);

    let mut p = Probe::new();
    p.open_page(1);
    p.until("新建页的模板列表", |app| {
        app.app.my_templates.items().len() == 1
    });
    assert!(p.has("空白工作簿"));
    for name in ORDER {
        assert_eq!(
            visible_count(&mut p, name),
            usize::from(name == ORDER[0]),
            "新建页：{name}"
        );
    }
    p.click(ORDER[0]);
    p.settle();
    assert_eq!(
        amount(&p.app.wb),
        Value::Number(730.0),
        "同名个人模板仍能用"
    );
    drop(p);

    let mut p = gallery(1);
    p.app.app.prefs.lang = AppLang::EnUs as u8;
    i18n::set_current_lang(AppLang::EnUs);
    assert!(p.has("Blank Workbook"));
    assert!(!p.has("Monthly Budget"));
    assert!(!p.has("Remove preset: Blank Workbook"));
    p.click("Restore Presets");
    p.click("Cancel");
    assert!(!p.has("Monthly Budget"));
    p.click("Restore Presets");
    p.click("Restore");
    p.settle();
    assert_eq!(
        crate::frame_pipeline::floating_toast_text(&p.ctx).as_deref(),
        Some("Presets restored")
    );
    assert!(!p.has("Restore Presets"));
    for tpl in &crate::templates::ALL[1..] {
        assert!(p.has(&format!("Remove preset: {}", tpl.display_name())));
    }
    assert_eq!(std::fs::read(&private_path).unwrap(), private_bytes);
    drop(p);
    i18n::set_current_lang(AppLang::ZhCn);
    let mut p = Probe::new();
    p.app.app.prefs.lang = AppLang::ZhCn as u8;
    i18n::set_current_lang(AppLang::ZhCn);
    p.open_page(1);
    p.until("重开后恢复", |app| {
        app.app.my_templates.items().len() == 1
    });
    for name in ORDER {
        assert_eq!(
            visible_count(&mut p, name),
            1 + usize::from(name == ORDER[0]),
            "恢复后：{name}"
        );
    }
    assert_eq!(std::fs::read(&private_path).unwrap(), private_bytes);
}

#[test]
fn preset_context_menu_keeps_original_target_when_personal_cards_reflow() {
    let env = TestEnv::new("home-preset-menu-reflow");
    let _controls = env.chinese_controls();
    let folder = dir(&env);
    for i in 0..4 {
        store::save_workbook(&folder, &book(i as f64), &format!("个人{i}"), &[]).unwrap();
    }
    let mut p = gallery(4);
    let target = "费用报销单";
    let find_y = |p: &mut Probe| {
        p.nodes(Role::Button)
            .into_iter()
            .find(|(name, _)| name == target)
            .unwrap()
            .1
            .y
    };
    let old_y = find_y(&mut p);
    right_click_card(&mut p, target);
    assert!(p.has("删除预设…"));
    let source = env.path("个人4.xlsx");
    let bytes = save(&source, &book(4.0));
    p.app
        .app
        .my_templates
        .add_files(&p.ctx, vec![source.clone()]);
    p.settle();
    assert_eq!(p.app.app.my_templates.items().len(), 5);
    assert!(find_y(&mut p) > old_y + 80., "应真实发生卡片换行");
    p.click("删除预设…");
    assert!(p.app.app.my_templates.dialog_open());
    p.click("删除");
    p.settle();
    for name in ORDER {
        assert_eq!(p.has(name), name != target, "右键菜单目标发生变化：{name}");
    }
    assert_eq!(names(&folder).len(), 5);
    assert_eq!(std::fs::read(&source).unwrap(), bytes);
}

#[test]
fn damaged_preset_settings_never_claim_success_or_damage_personal_templates() {
    let env = TestEnv::new("home-preset-bad-settings");
    let _controls = env.chinese_controls();
    let folder = dir(&env);
    store::save_workbook(&folder, &book(42.0), "月报", &[]).unwrap();
    let mut p = gallery(1);
    let settings = folder.join("hidden-presets.json");
    std::fs::write(&settings, b"{broken").unwrap();
    p.click("删除预设：费用报销单");
    p.click("删除");
    p.settle();
    assert!(
        crate::frame_pipeline::floating_toast_text(&p.ctx)
            .is_some_and(|s| s.starts_with("未更新预设"))
    );
    assert!(p.has("删除预设：费用报销单"));
    assert!(!p.has("恢复预设"));
    assert_eq!(std::fs::read(&settings).unwrap(), b"{broken");
    assert_eq!(
        amount(&store::load(&folder, "月报.xlsx").unwrap()),
        Value::Number(42.0)
    );
}

#[test]
fn loading_never_flashes_removed_cards_and_filtered_click_keeps_original_index() {
    let env = TestEnv::new("home-preset-loading");
    let _controls = env.chinese_controls();
    let folder = dir(&env);
    store::save_workbook(&folder, &book(4.0), "私人模板", &[]).unwrap();
    std::fs::write(
        folder.join("hidden-presets.json"),
        br#"{"hidden":["monthly-budget"]}"#,
    )
    .unwrap();
    let mut p = Probe::new();
    let guard = store::lock();
    p.go_home();
    p.click("模板库");
    let blank = p.has("空白工作簿");
    let flashed = p.has("月度收支预算表");
    drop(guard);
    p.until("预设加载完成", |app| {
        app.app.my_templates.items().len() == 1
    });
    assert!(blank && !flashed);
    assert!(!p.has("月度收支预算表"));
    p.click("费用报销单");
    assert!(!p.app.workspace.show_start);
    assert_eq!(p.app.wb.sheets[0].name, "费用报销单");
    assert_eq!(
        p.app.wb.sheets[0].value(0, 0),
        Value::Text("费用报销单".into())
    );
}

#[test]
fn busy_gallery_disables_add_and_removal_but_keeps_back_active() {
    let env = TestEnv::new("home-preset-busy");
    let _controls = env.chinese_controls();
    let folder = dir(&env);
    store::save_workbook(&folder, &book(5.0), "上月", &[]).unwrap();
    let mut p = gallery(1);
    let path = env.path("本月.xlsx");
    save(&path, &book(6.0));
    let guard = store::lock();
    p.app.app.my_templates.add_files(&p.ctx, vec![path]);
    let busy = p.step(vec![]).platform_output.accesskit_update.unwrap();
    let disabled = busy.nodes.iter().any(|(_, n)| {
        n.role() == Role::Button && n.label() == Some("正在处理…") && n.is_disabled()
    });
    let can_delete = p.has("删除预设：月度收支预算表");
    p.click("返回主页");
    let returned = !p.has("正在处理…");
    drop(guard);
    p.settle();
    assert!(disabled && !can_delete && returned);
    p.click("模板库");
    assert!(p.has("添加文件…") && p.has("删除预设：月度收支预算表"));
    assert_eq!(names(&folder).len(), 2);
}
