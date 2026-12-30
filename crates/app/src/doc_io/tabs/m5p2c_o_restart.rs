#![cfg(test)]

use super::*;
#[test]
fn independent_restarts_only_consume_their_own_tab_lists() {
    let env = crate::test_env::TestEnv::new("two-restarts");
    let mut sessions = Vec::new();
    std::fs::create_dir_all(debug_flags::app_dir()).unwrap();
    for (which, name) in ["First", "Second"].iter().enumerate() {
        let mut a = crate::document_tests::app();
        a.workspace.has_open_workbook = true;
        a.workspace.show_start = false;
        for i in 0..2 {
            if i > 0 {
                a.open_in_new_tab(PathBuf::new());
            }
            let p = env.path(&format!("{name}{i}.xlsx"));
            a.wb.path = Some(p.clone());
            sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
        }
        if which == 0 {
            a.switch_tab(0);
        }
        sessions.push(prepare_restart_session(&*a).unwrap().unwrap());
    }
    assert_ne!(sessions[0], sessions[1]);
    let mut cold = crate::document_tests::app();
    assert!(!restore_restart_session(&mut *cold));
    let legacy = debug_flags::app_dir().join("restart-session.txt");
    std::fs::copy(debug_flags::app_dir().join(&sessions[0]), &legacy).unwrap();
    let arg = update::restart_session_arg(None);
    let name = arg.strip_prefix("--restart-session=").unwrap();
    assert!(!restore_session_file(&mut *cold, name));
    assert!(legacy.is_file());
    for (i, name) in ["First", "Second"].iter().enumerate().rev() {
        let file = debug_flags::app_dir().join(&sessions[i]);
        let s = std::fs::read_to_string(&file).unwrap();
        assert_eq!(s.lines().filter(|l| l.contains(name)).count(), 2);
        assert!(s.contains(&format!("active={i}")));
        let mut a = crate::document_tests::app();
        assert!(restore_session_file(&mut *a, &sessions[i]));
        assert_eq!(a.workspace.tabs.len(), 2);
        assert_eq!(a.workspace.active_tab, i);
        assert!(!file.exists());
        assert!(!restore_session_file(&mut *a, &sessions[i]));
    }
}
