#![cfg(test)]

use super::*;
use sheetcore::xlinks::ExternalBook;

fn check_handover(mode: &str, current: bool) {
    let env = crate::test_env::TestEnv::new("metadata-takeover");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("takeover.xlsx");
    let mut base = Workbook::new_blank();
    let slot = usize::from(mode == "second");
    if matches!(mode, "link" | "second") {
        for (file, value) in [("A.xlsx", 3.), ("C.xlsx", 99.)] {
            let mut src = Workbook::new_blank();
            src.sheets[0].set(0, 0, cell_num(value));
            sheetcore::xlsx::save_atomic(&env.path(file), &src).unwrap();
        }
        if slot > 0 {
            let mut aux = Workbook::new_blank();
            aux.sheets[0].set(0, 0, cell_num(17.));
            sheetcore::xlsx::save_atomic(&env.path("B.xlsx"), &aux).unwrap();
            base.links.push(ExternalBook {
                index: 1,
                target: "B.xlsx".into(),
                sheets: vec!["Sheet1".into()],
                ..Default::default()
            });
            base.sheets[0].set(0, 1, cell_formula("=[1]Sheet1!A1"));
        }
        let mut link = ExternalBook {
            index: slot + 1,
            target: "A.xlsx".into(),
            sheets: vec!["Sheet1".into()],
            ..Default::default()
        };
        link.cache.insert((0, 0, 0), Value::Number(3.));
        base.links.push(link);
        base.sheets[0].set(0, 0, cell_formula(&format!("=[{}]Sheet1!A1*2", slot + 1)));
    }
    sheetcore::xlsx::save_atomic(&path, &base).unwrap();
    let initial = sheetcore::xlsx::load(&path).unwrap();
    let (mut old, mut guest, _) =
        connect_room(initial.clone(), "takeover.xlsx", Some(path.clone()));
    let changed = |w: &Workbook| match mode {
        "link" | "second" => w.links[slot].target.ends_with("C.xlsx")
            && (slot == 0 || w.links[0].target.ends_with("B.xlsx")),
        "manual" => w.calc_manual,
        "iterate" => w.calc_iterate && w.calc_max_iterations == 307,
        "date" => w.capture_calc_settings().date_1904,
        _ => unreachable!(),
    };
    if matches!(mode, "link" | "second") {
        assert!(
            guest
                .change_external_link_source(slot, env.path("C.xlsx"))
                .is_some()
        );
    } else {
        let before = guest.wb.capture_calc_settings();
        let mut after = before.clone();
        match mode {
            "manual" => after.calc_manual = true,
            "iterate" => {
                after.calc_iterate = true;
                after.calc_max_iterations = 307;
            }
            "date" => after.date_1904 = true,
            _ => unreachable!(),
        }
        assert_eq!(
            guest.commit_peer_eq_meta(
                0,
                "计算设置",
                SheetMetaKind::CalcSettings {
                    before: Box::new(before),
                    after: Box::new(after)
                }
            ),
            Ok(true)
        );
    }
    guest.drain_collab_outbox_all();
    poll_until(
        &mut [&mut old, &mut guest],
        8000,
        "confirmed before takeover",
        |p| {
            p.iter().all(|a| changed(&a.wb))
                && p[0]
                    .net
                    .as_ref()
                    .unwrap()
                    .current_watermark_cursor()
                    .is_some_and(|(seq, _)| {
                        p[1].net.as_ref().unwrap().received_watermark_for_test() == seq
                            && p[1]
                                .net
                                .as_ref()
                                .unwrap()
                                .save_watermark_satisfied(Some(seq))
                    })
        },
    );
    guest.wb.sheets[0].zoom_scale = 150;
    let mut snapshot = if current { old.wb.clone() } else { initial };
    snapshot.dirty = true;
    let mut host = successor(&path, snapshot, "room-b");
    old.net.take().unwrap().shutdown();
    poll_until(&mut [&mut guest], 8000, "disconnected guest", |p| {
        p[0].doc.collab.room_lost
    });
    guest.doc.collab.room_password = "b1pw".into();
    guest.join_lock(&crate::session_lock::read(&path).unwrap());
    poll_until(&mut [&mut host, &mut guest], 8000, "takeover", |p| {
        p[1].net.is_none()
            || p[1].doc.collab.shift_intro.room_id == "room-b" && p[1].is_delegated_collab_client()
    });
    assert!(changed(&guest.wb), "{mode} current={current}");
    if current {
        assert!(guest.is_delegated_collab_client());
        save_on_successor(&mut host, &mut guest);
        assert!(changed(&sheetcore::xlsx::load(&path).unwrap()));
    } else {
        assert!(guest.net.is_none() && guest.wb.dirty);
        assert!(!changed(&host.wb));
    }
    guest.leave_session();
    host.leave_session();
}

#[test]
fn m4_478_takeover_keeps_the_confirmed_link_target() {
    for current in [false, true] {
        check_handover("link", current);
        check_handover("second", current);
    }
}

#[test]
fn m4_735_takeover_keeps_calculation_settings_and_date_system() {
    for mode in ["manual", "iterate", "date"] {
        for current in [false, true] {
            check_handover(mode, current);
        }
    }
}
