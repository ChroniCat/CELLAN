#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_731_renamed_guest_reconnects_with_latest_display_name() {
    let env = crate::test_env::TestEnv::new("sync_renamed_guest");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for full in [false, true] {
        let path = env.path(if full { "full.xlsx" } else { "delta.xlsx" });
        sheetcore::xlsx::save_atomic(&path, &make_sales_workbook()).unwrap();
        let (mut h, mut g) = start_disk_room(&path);
        let site = g.net.as_ref().unwrap().site;
        assert!(g.apply_display_name("GuestNew"));
        poll_all(&mut [&mut h, &mut g], |p| {
            p[0].doc
                .collab
                .peers_list
                .iter()
                .any(|e| e.0 == site && e.1 == "GuestNew")
        });
        if full {
            g.net.as_ref().unwrap().request_snapshot_resync();
        } else {
            g.net.as_ref().unwrap().disconnect_socket_for_test();
        }
        poll_all(&mut [&mut h, &mut g], |p| p[1].doc.collab.room_lost);
        poll_all(&mut [&mut h, &mut g], |p| {
            p[1].doc.collab.joined_doc && !p[1].doc.collab.room_lost && !p[1].doc.collab.in_snapshot
        });
        assert_eq!(g.net.as_ref().unwrap().site, site);
        for view in [&h, &g] {
            let me = view.doc.collab.peers_list.iter().find(|e| e.0 == site).unwrap();
            assert_eq!(me.1, "GuestNew", "{full}");
        }
        g.leave_session();
        h.leave_session();
        session_lock::flush_io_queue();
    }
}
