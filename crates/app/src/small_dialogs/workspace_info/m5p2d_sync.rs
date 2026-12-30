#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_1014_display_name_reaches_parked_room() {
    use crate::test_env::TestEnv;
    let _env = TestEnv::new("sync_info_parked_name");
    let mut my_name = "旧名字".to_string();
    let mut prefs = ui_prefs::UiPrefs::default();
    let mut collab = DocCollabState::new_blank();
    let (net, _) = crate::net::host_for_test(41, "旧名字", "doc", "test-room");
    let mut parked = crate::doc_session::DocSession::new_blank_boxed("doc".into());
    parked.state.collab.peers_list = vec![(41, "旧名字".into(), 0), (42, "other".into(), 1)];
    parked.state.collab.last_cursor = Some((0, 0, 0, 0, 0));
    parked.core.net = Some(net);
    let mut tabs = vec![TabSlot::Active, TabSlot::Parked(parked)];
    let mut profile_msg = String::new();
    let mut status = String::new();
    {
        let mut dctx = DisplayNameCtx {
            my_name: &mut my_name,
            prefs: &mut prefs,
            collab: &mut collab,
            net: None,
            wb_path: None,
            tabs: &mut tabs,
            profile_msg: &mut profile_msg,
            status: &mut status,
        };
        assert!(!apply_display_name(&mut dctx, "  \n\t "));
        assert!(!dctx.profile_msg.is_empty());
        assert!(apply_display_name(&mut dctx, "  张三\n "));
    }
    let TabSlot::Parked(parked) = &tabs[1] else {
        panic!()
    };
    let c = &parked.state.collab;
    assert_eq!(c.peers_list[0].1, "张三");
    assert!(c.last_cursor.is_none());
    assert_eq!(c.peers_list[1].1, "other");
    assert!(
        parked
            .core
            .net
            .as_ref()
            .unwrap()
            .events
            .try_iter()
            .any(|e| matches!(e,net::NetEvent::PeerRenamed(41,n) if n=="张三"))
    );
}
