#![cfg(test)]
use super::*;

#[test]
fn mixed_missing_pictures_preserve_the_excel_null_placeholder() {
    let env = crate::test_env::TestEnv::new("m4x-media-null");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    env.sc("SC_NET_PORT", "0");
    for missing in [false, true] {
        let mut a = make_app_with_wb(Workbook::new_blank(), "Host");
        for part in ["xl/NULL", "xl/media/missing.png"] {
            if !missing && part != "xl/NULL" {
                continue;
            }
            a.wb.sheets[0].pictures.push(Picture {
                part: part.into(),
                rect: (1, 1, 2, 2),
                ext: "png".into(),
                name: "missing".into(),
                data: None,
                ..Default::default()
            });
        }
        a.start_host();
        assert!(a.net.is_some(), "{}", a.status);
        assert_eq!(a.wb.sheet(0).pictures.len(), 1);
        assert_eq!(a.wb.sheet(0).pictures[0].part, "xl/NULL");
        assert_eq!(
            a.doc
                .load
                .notice
                .as_ref()
                .is_some_and(|n| n.tag == Some("collab_skipped_pictures")),
            missing
        );
        a.leave_session();
    }
}

#[test]
fn starting_a_room_cannot_strip_media_on_bind_failure_or_unreadable_package() {
    let env = crate::test_env::TestEnv::new("m4x-host-missing");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let listener = TcpListener::bind("0.0.0.0:0").unwrap();
    let path = env.path("input.xlsx");
    let temp = env.path("paused.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets[0]
        .pictures
        .push(make_picture("xl/media/one.png", "one", 1, PNG_1X1.to_vec()));
    wb.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    for missing_disk in [true, false] {
        let port = if missing_disk {
            0
        } else {
            listener.local_addr().unwrap().port()
        };
        env.sc("SC_NET_PORT", &port.to_string());
        let mut a = make_app_with_wb(sheetcore::xlsx::load(&path).unwrap(), "Host");
        if missing_disk {
            std::fs::rename(&path, &temp).unwrap();
        } else {
            a.wb.sheets[0].pictures.push(Picture {
                part: "xl/media/pending.png".into(),
                rect: (2, 1, 3, 3),
                ext: "png".into(),
                name: "pending".into(),
                data: None,
                ..Default::default()
            });
        }
        let before = (
            a.wb.sheet(0).pictures.len(),
            a.wb.sheet(0).pictures_dirty,
            a.undo.depth(),
            a.wb.dirty,
        );
        a.start_host();
        if missing_disk {
            std::fs::rename(&temp, &path).unwrap();
        }
        assert_eq!(
            (
                a.wb.sheet(0).pictures.len(),
                a.wb.sheet(0).pictures_dirty,
                a.undo.depth(),
                a.wb.dirty
            ),
            before
        );
        if !missing_disk {
            assert!(a.net.is_none());
        }
        if a.net.is_some() {
            a.leave_session();
        }
        if missing_disk {
            let copy = env.path("copy.xlsx");
            sheetcore::xlsx::save_atomic(&copy, &a.wb).unwrap();
            assert_eq!(
                sheetcore::xlsx::load(&copy)
                    .unwrap()
                    .sheet(0)
                    .pictures
                    .len(),
                1
            );
        }
    }
}
