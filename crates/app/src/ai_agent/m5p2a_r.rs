#![cfg(test)]

use super::*;
#[test]
fn m5p2a_961_merge_prompt_uses_actual_mount_names() {
    let env = crate::test_env::TestEnv::new("qvnav-chips");
    let a = env.path("A");
    let b = env.path("B");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let table = b.join("test.csv");
    std::fs::write(&table, "total\n42").unwrap();
    std::fs::write(a.join("pic.png"), b"").unwrap();
    for set in [
        vec![table.clone()],
        vec![a.clone(), b.clone()],
        vec![b.clone()],
    ] {
        let mut state = AiState::default();
        for p in set {
            state.add_sandbox_mount(1, p);
        }
        let mounts = crate::ai_sandbox::mount_specs_from_paths(&state.sandbox_mounts);
        let expected = mounts
            .iter()
            .find(|m| m.host_path == table || m.host_path == b)
            .unwrap();
        let acts = state.sandbox_quick_actions(false);
        let act = acts
            .iter()
            .find(|a| a.label.contains("表格") && a.label.contains("合并"))
            .unwrap();
        assert!(
            act.prompt.contains(expected.virtual_path.as_str()),
            "{}",
            act.prompt
        );
    }
}
