//! 名字像暂存文件的旧模板不能在改名或刷新列表时消失。
#![cfg(test)]
use super::*;

#[test]
fn m5p1_787_old_templates_with_a_staging_name_survive_renames_and_refreshes() {
    let env = TestEnv::new("m5p1-787-staging-name");
    let dir = dir(&env);
    std::fs::create_dir_all(&dir).unwrap();
    let report = dir.join("月报.xlsx");
    let bytes = save(&report, &book(11.0));
    age_template_sample(&report);

    // 改成保留前缀会被拒绝，原件留在原处。
    let error = store::rename(&dir, "月报.xlsx", ".staging-月报").unwrap_err();
    assert!(error.contains(".staging-"), "{error}");
    for _ in 0..3 {
        assert_eq!(names(&dir), ["月报"]);
    }
    assert_eq!(std::fs::read(&report).unwrap(), bytes);

    // 旧版本允许过的同前缀模板：反复刷新、再存别的模板之后仍在，能打开，也能改回普通名称。
    let old = dir.join(".staging-季报.xlsx");
    std::fs::write(&old, &bytes).unwrap();
    age_template_sample(&old);
    for round in 0..3 {
        assert!(names(&dir).contains(&".staging-季报".to_owned()), "第 {round} 次刷新");
        store::save_workbook(&dir, &book(20.0), &format!("新表{round}"), &[]).unwrap();
        assert_eq!(std::fs::read(&old).unwrap(), bytes);
    }
    assert_eq!(amount(&store::load(&dir, ".staging-季报.xlsx").unwrap()), Value::Number(11.0));
    store::rename(&dir, ".staging-季报.xlsx", "季报").unwrap();
    assert_eq!(names(&dir), ["季报", "新表0", "新表1", "新表2", "月报"]);
    assert_eq!(std::fs::read(dir.join("季报.xlsx")).unwrap(), bytes);
    // 改成普通、点号或波浪号开头的名称后都还能找到。
    for (from, to) in [("季报", ".季报"), (".季报", "~季报"), ("~季报", "年报")] {
        store::rename(&dir, &format!("{from}.xlsx"), to).unwrap();
        assert!(names(&dir).contains(&to.to_owned()), "{to}");
        assert_eq!(std::fs::read(dir.join(format!("{to}.xlsx"))).unwrap(), bytes);
    }
}
