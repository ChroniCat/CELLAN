#![cfg(test)]

use super::*;
#[test]
fn right_click_convert_targets_only_the_clicked_legacy_workbook() {
    let env = TestEnv::new("recent-xls-command");
    let mut probe = HomeProbe::new(1120., 740., 1.25);
    let path = env.path("总账.XlS");
    probe.entries.push(entry(path.clone(), false));
    probe.entries.push(entry(env.path("总账.xlsx"), false));
    let xlsx = probe.button("总账.xlsx").center();
    let out = probe.right_click(xlsx);
    assert!(node(&out, Role::MenuItem, "转换为 XLSX").is_none());
    probe.frame(vec![key(Key::Escape)]);
    let xls = probe.button("总账.XlS").center();
    assert!(matches!(probe.choose(xls,"转换为 XLSX"),ConvertXls(p) if p==path));
}
