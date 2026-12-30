#![cfg(test)]

use crate::{SheetApp, session_lock, test_env::TestEnv};
use sheetcore::{Workbook, charts::ChartKind, tx::CanvasObjectsPatch, xlsx};
use std::time::{Duration, Instant};
fn drive(
    h: &mut SheetApp,
    g: &mut SheetApp,
    accept: bool,
    done: impl Fn(&SheetApp, &SheetApp) -> bool,
) {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        h.poll_net();
        g.poll_net();
        h.drain_collab_outbox_frame();
        g.drain_collab_outbox_frame();
        if accept {
            h.poll_save();
            g.poll_save();
        }
        if done(h, g) {
            break;
        }
        assert!(Instant::now() < until, "{} / {}", h.status, g.status);
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn objects(w: &Workbook) -> Vec<(String, String, String)> {
    w.sheet(0)
        .charts
        .iter()
        .map(|c| (c.title.clone(), c.part.clone(), c.drawing.clone()))
        .collect()
}
#[test]
fn m5p2d_627_reordered_duplicate_in_flight_and_a_late_guest_edit_reach_disk() {
    let env = TestEnv::new("627-chart");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("inflight.xlsx");
    let mut w = Workbook::new_blank();
    for i in 0..=3 {
        for j in 0..=1 {
            let value = match (i, j) {
                (0, 0) => sheetcore::Value::text("Month"),
                (0, _) => sheetcore::Value::text("Amount"),
                (_, 0) => sheetcore::Value::text(format!("M{i}")),
                _ => sheetcore::Value::Number(i as f64),
            };
            w.sheets[0].set(
                i,
                j,
                sheetcore::Cell {
                    value,
                    formula: None,
                },
            );
        }
    }
    xlsx::save_atomic(&path, &w).unwrap();
    let make = |name: &str| {
        let mut a = crate::document_tests::app();
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.app.my_name = name.into();
        a.app.autosave = false;
        a.wb = xlsx::load(&path).unwrap();
        a
    };
    let mut h = make("Host");
    h.start_host();
    session_lock::flush_io_queue_bounded();
    let info = session_lock::read(&path).unwrap();
    assert!(info.host.starts_with("127.0.0.1:"));
    let mut g = make("Guest");
    g.join_lock(&info);
    drive(&mut h, &mut g, true, |_, g| {
        g.doc.collab.joined_doc && !g.doc.collab.in_snapshot
    });
    let y = sheetcore::chart_write::chart_from_selection(
        g.wb.sheet(0),
        &g.wb.sheet(0).name,
        (0, 0, 3, 1),
        "Y",
        ChartKind::Column,
    );
    let change = CanvasObjectsPatch::prepare_charts(&g.wb, 0, &[y], &[], "insert").unwrap();
    g.submit_canvas_objects_in_room(change).unwrap();
    drive(&mut h, &mut g, true, |h, g| {
        h.wb.sheet(0).charts.len() == 1 && g.wb.sheet(0).charts.len() == 1
    });
    h.save(false);
    assert!(h.tasks.saving.is_some());
    g.duplicate_chart_at(0);
    drive(&mut h, &mut g, false, |h, g| {
        [h, g].iter().all(|a| a.wb.sheet(0).charts.len() == 2)
    });
    g.reorder_chart(1, false);
    drive(&mut h, &mut g, false, |h, g| {
        [h, g].iter().all(|a| a.wb.sheet(0).charts[1].title == "Y")
    });
    assert!(h.tasks.saving.is_some());
    drive(&mut h, &mut g, true, |h, g| {
        h.tasks.saving.is_none() && g.wb.sheet(0).charts.iter().any(|c| !c.part.is_empty())
    });
    let persisted = xlsx::load(&path).unwrap();
    assert_eq!(persisted.sheet(0).charts.len(), 1);
    assert!(h.wb.dirty && g.wb.dirty);
    for a in [&h, &g] {
        assert!(a.wb.sheet(0).charts[0].part.is_empty());
        assert_eq!(
            a.wb.sheet(0).charts[1].part,
            persisted.sheet(0).charts[0].part
        );
    }
    h.save(false);
    drive(&mut h, &mut g, true, |h, g| {
        !h.wb.dirty && !g.wb.dirty && h.tasks.saving.is_none()
    });
    assert_eq!(objects(&h.wb), objects(&g.wb));
    assert_eq!(objects(&h.wb), objects(&xlsx::load(&path).unwrap()));
    assert!(g.mutate_chart_at(0, "改标题", |c| {
        c.title = "edited".into();
        true
    }));
    drive(&mut h, &mut g, true, |h, g| {
        [h, g]
            .iter()
            .all(|a| a.wb.sheet(0).charts[0].title == "edited")
    });
    g.delete_chart_at(1);
    drive(&mut h, &mut g, true, |h, g| {
        [h, g].iter().all(|a| a.wb.sheet(0).charts.len() == 1)
    });
    h.save(false);
    drive(&mut h, &mut g, true, |h, g| {
        !h.wb.dirty && !g.wb.dirty && h.tasks.saving.is_none()
    });
    let disk = xlsx::load(&path).unwrap();
    assert_eq!(disk.sheet(0).charts.len(), 1);
    assert_eq!(disk.sheet(0).charts[0].title, "edited");
    assert_eq!(objects(&g.wb), objects(&disk));
    env.retain_xlsx("calc-627-guest", &path);
    h.leave_session();
    g.leave_session();
    session_lock::flush_io_queue_bounded();
    g.start_host();
    assert!(g.mutate_chart_at(0, "接任后改标题", |c| {
        c.title = "takeover".into();
        true
    }));
    drive(&mut h, &mut g, true, |_, g| {
        g.wb.dirty && g.wb.sheet(0).charts[0].title == "takeover"
    });
    g.save(false);
    drive(&mut h, &mut g, true, |_, g| {
        !g.wb.dirty && g.tasks.saving.is_none()
    });
    let disk = xlsx::load(&path).unwrap();
    assert_eq!(disk.sheet(0).charts.len(), 1);
    assert_eq!(disk.sheet(0).charts[0].title, "takeover");
    assert_eq!(objects(&g.wb), objects(&disk));
    g.leave_session();
}
