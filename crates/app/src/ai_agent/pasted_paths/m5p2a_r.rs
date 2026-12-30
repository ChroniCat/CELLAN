#![cfg(test)]

use super::*;
#[test]
fn m5p2a_858_missing_quoted_path_does_not_attach_a_prefix() {
    let env = crate::test_env::TestEnv::new("qv-attach");
    let ctx = eframe::egui::Context::default();
    let root = env.path("project");
    let old = root.join("报表");
    let one = root.join("1");
    std::fs::create_dir_all(&old).unwrap();
    std::fs::create_dir_all(&one).unwrap();
    let longer = root.join("报表新版");
    let number = root.join("123");
    for (label, prompt) in [
        (
            "missingQuoted",
            format!("请读取 \"{}\" 的内容", longer.display()),
        ),
        ("missingCJK", format!("请读取“{}”的内容", longer.display())),
        ("number", format!("请读取 \"{}\" 的内容", number.display())),
        ("glued", format!("阅读{}里的图片", old.display())),
        ("exact", format!("请读取 \"{}\"", old.display())),
    ] {
        let mut a = crate::SheetApp::new_with_context(&ctx, None);
        let r = ingest_pasted_paths_in_prompt(&mut a.ai, a.doc_uid, &prompt);
        let valid = matches!(label, "exact" | "glued");
        assert_eq!(a.ai.sandbox_mounts.contains(&old), valid, "{label}");
        if !valid {
            assert_eq!(prompt, r.wire_prompt);
        }
    }
}
#[test]
fn m5p2a_927_unquoted_export_keeps_instruction() {
    for label in ["plain", "quoted", "comma"] {
        check_export(label);
    }
}
#[test]
fn m5p2a_928_distinct_output_directories_do_not_silently_alias() {
    for label in ["same", "other"] {
        check_export(label);
    }
}
fn check_export(which: &str) {
    let env = crate::test_env::TestEnv::new("qv-ui-dest");
    let p = env.path("first");
    let q = env.path("second");
    for d in [&p, &q] {
        std::fs::create_dir_all(d).unwrap();
    }
    let file = p.join("result.xlsx").display().to_string();
    for (label, line) in [
        ("plain", format!("另存为 {file} 并列出合计")),
        ("quoted", format!("另存为 \"{file}\" 并列出合计")),
        ("comma", format!("另存为 {file}，并列出合计")),
        (
            "same",
            format!(
                "汇总导出到 {file}，明细导出到 {}",
                p.join("part.xlsx").display()
            ),
        ),
        (
            "other",
            format!(
                "汇总导出到 {file}，明细导出到 {}",
                q.join("part.xlsx").display()
            ),
        ),
    ] {
        if which != label {
            continue;
        }
        let mut ai = AiState::default();
        let ing = ingest_pasted_paths_in_prompt(&mut ai, 1, &line);
        let wire = &ing.wire_prompt;
        let d = ing.custom_output_dir.as_ref();
        if label == "other" {
            assert!(!wire.contains("/output") && d.is_none() && ai.sandbox_output_dir.is_none());
        } else {
            assert_eq!(d, Some(&p), "{label}");
            assert!(wire.contains("/output/result.xlsx"));
            if label == "same" {
                assert!(wire.contains("/output/part.xlsx"));
            } else {
                assert!(wire.contains("并列出合计"));
            }
        }
    }
}
