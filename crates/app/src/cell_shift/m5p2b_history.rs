#![cfg(test)]
use super::*;

thread_local! { pub(super) static BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[test]
fn m5p2b_650_one_delete_map_serves_local_selection_locks_and_remote_cursors() {
    let _env = crate::test_env::TestEnv::new("delete-row-map-reuse");
    for extra in [0u32, 32, 256] {
        let mut a = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let p = sheetcore::room_tx::DeleteRowIntervalsPatch::prepare(
            &a.wb,
            0,
            (0..128).map(|i| (500 + 2 * i, 500 + 2 * i)).collect(),
            None,
        )
        .unwrap();
        let names = vec![a.wb.sheet(0).name.clone()];
        a.sel = (1, 0);
        a.sel_end = (900, 3);
        a.doc.view.extra_sel = (0..extra).map(|i| (i + 2, 1, i + 2, 2)).collect();
        let unchanged = a.doc.view.extra_sel.clone();
        a.doc.collab.my_lock = Some((0, 901, 1));
        a.doc.collab.requested_lock = Some((0, 500, 1));
        a.doc
            .collab
            .remote
            .insert(44, (0, "Guest".into(), Default::default(), 900, 2, 901, 3));
        a.doc
            .collab
            .remote
            .insert(45, (0, "Guest2".into(), Default::default(), 500, 2, 901, 3));
        BUILDS.with(|c| c.set(0));
        assert!(!a.on_live_delete_row_intervals_committed(&p, &names, false, 2, 1, 1));
        let count = BUILDS.with(|c| c.replace(0));
        assert_eq!((a.sel, a.sel_end), ((1, 0), (772, 3)));
        assert_eq!(a.doc.view.extra_sel, unchanged);
        assert_eq!(a.doc.collab.my_lock, Some((0, 773, 1)));
        assert_eq!(a.doc.collab.requested_lock, None);
        assert_eq!(a.doc.collab.remote[&44].3, 772);
        assert_eq!(a.doc.collab.remote[&44].5, 773);
        assert!(!a.doc.collab.remote.contains_key(&45));
        eprintln!("extra={extra} mappings={count}");
        assert_eq!(count, 1, "extra={extra}");
    }
}
