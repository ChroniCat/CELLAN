#![cfg(test)]
use super::*;
thread_local! { static PREP_JOBS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
pub(super) fn record() {
    PREP_JOBS.set(PREP_JOBS.get() + 1);
}

#[test]
fn m5p2b_1360_match_and_export_never_recalculate_in_the_dispatcher() {
    let env = crate::test_env::TestEnv::new("m5p2b_async_image_snapshot");
    let folder = env.path("images");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("1.png"), b"preview uses names only").unwrap();
    let mut wb = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None)
        .wb
        .clone();
    wb.sheet_mut(0).set(
        0,
        0,
        Cell {
            value: Value::text("id"),
            formula: None,
        },
    );
    wb.sheet_mut(0).set(
        1,
        0,
        Cell {
            value: Value::Empty,
            formula: Some("=2-1".into()),
        },
    );
    for (manual, pending, finish, expected) in [
        (false, true, true, 1),
        (false, true, false, 0),
        (true, true, true, 0),
        (false, false, true, 0),
    ] {
        wb.calc_pending = pending;
        wb.calc_manual = manual;
        PREP_JOBS.set(0);
        let m = spawn_match_preview_job(
            &wb,
            finish,
            0,
            MatchInsertOptions {
                folder: folder.clone(),
                ..Default::default()
            },
        );
        let e = spawn_export_preview_job(
            &wb,
            finish,
            0,
            vec![(0, 0, 2, 1)],
            ExportOptions {
                output_dir: folder.clone(),
                ..Default::default()
            },
        );
        let plan = m.wait().unwrap();
        e.wait().unwrap();
        assert_eq!(plan.matched_count, expected);
        assert_eq!(wb.sheet(0).value(1, 0), Value::Empty);
        assert_eq!(wb.calc_pending, pending);
        assert_eq!(
            PREP_JOBS.get(),
            0,
            "preview prepared the image snapshot on its caller"
        );
    }
}
