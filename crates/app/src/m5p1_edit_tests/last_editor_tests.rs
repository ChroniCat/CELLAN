use super::*;
use sheetcore::Workbook;
use sheetcore::audit::{AuditAuthor, AuditKeyPair, AuditLog, compute_net_diff, generate_keypair};
use std::collections::HashMap;

fn person(name: &str) -> (AuditAuthor, AuditKeyPair) {
    let keys = generate_keypair().unwrap();
    let author = AuditAuthor {
        display_name: name.into(),
        os_user: name.into(),
        machine: "TEST-PC".into(),
        pubkey_hex: keys.pubkey_hex.clone(),
    };
    (author, keys)
}

fn save(log: &mut AuditLog, before: &Workbook, after: &Workbook, who: &(AuditAuthor, AuditKeyPair), ts_ms: u64) {
    let delta = compute_net_diff(before, after, &who.0, &HashMap::new(), &[]);
    log.append_commit(after, who.0.clone(), &who.1, "保存修改", &delta, &[], None, ts_ms).unwrap();
}

#[test]
fn m5p1_448_the_history_window_says_when_the_last_editor_is_unknown() {
    let env = TestEnv::new("m5p1-448");
    let ctx = egui::Context::default();
    let (jia, yi) = (person("甲同事"), person("乙同事"));
    let base = Workbook::new_blank();
    let mut log = AuditLog::enable(&base, jia.0.clone(), &jia.1, 1_000).unwrap();
    let mut one = base.clone();
    one.sheets[0].set(299, 0, number(300.0));
    save(&mut log, &base, &one, &jia, 2_000);
    let mut two = one.clone();
    for row in 0..100_500 {
        two.sheets[0].set(row, 0, number(301.0));
    }
    save(&mut log, &one, &two, &yi, 3_000);
    // The same answers after the log has been written into a workbook and read back.
    let path = env.path("history.xlsx");
    two.audit.log = Some(log.into());
    sheetcore::xlsx::save(&path, &two).unwrap();

    let mut app = super::app(&env, &ctx);
    app.wb = sheetcore::xlsx::load(&path).unwrap();
    assert!(app.wb.audit.log.is_some(), "审计记录随文件保存");
    let window = Screen::new(&ctx, |app, ctx| app.draw_audit_dialogs(ctx));
    let mut open = |row: u32| {
        app.dialogs.review.audit_blame_popup = Some(("Sheet1".into(), row, 0));
        window.texts(&mut app).into_iter().map(|(text, _)| text).collect::<Vec<_>>().join("\n")
    };
    for row in [99, 599] {
        let shown = open(row);
        assert!(shown.contains("乙同事") && !shown.contains("甲同事"), "A{}：{shown}", row + 1);
    }
    let shown = open(299);
    assert!(!shown.contains("最后修改人（持久"), "A300 不得显示较早的作者卡片：{shown}");
    assert!(shown.contains("无法确认最后修改人") && shown.contains("#3") && shown.contains("100500"), "{shown}");
    assert!(!shown.contains("Blame 仍保留最后修改人"), "{shown}");
}
