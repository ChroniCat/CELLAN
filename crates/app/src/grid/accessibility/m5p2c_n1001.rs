#![cfg(test)]
use super::*;

#[test]
fn m5p2c_1001_headers_publish_both_selection_states() {
    let _env = crate::test_env::TestEnv::new("header-a11y");
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    let mut a = crate::SheetApp::new_with_context(&ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    for columns in [true, false] {
        let mut original = None;
        for active in [0u32, 1, 0] {
            a.sel = if columns { (0, active) } else { (active, 0) };
            a.sel_end = if columns {
                (sheetcore::sync::MAX_ROWS - 1, active)
            } else {
                (active, sheetcore::sync::MAX_COLS - 1)
            };
            let mut frame = eframe::Frame::_new_kittest();
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1240., 820.),
                    )),
                    ..Default::default()
                },
                |ctx| eframe::App::update(&mut *a, ctx, &mut frame),
            );
            let up = out.platform_output.accesskit_update.unwrap();
            let role = if columns {
                egui::accesskit::Role::ColumnHeader
            } else {
                egui::accesskit::Role::RowHeader
            };
            let mut headers = up
                .nodes
                .iter()
                .filter(|(_, n)| n.role() == role)
                .filter_map(|(id, n)| {
                    Some((
                        (if columns {
                            n.bounds()?.x0
                        } else {
                            n.bounds()?.y0
                        }) as i32,
                        *id,
                        n.is_selected(),
                    ))
                })
                .collect::<Vec<_>>();
            headers.sort_by_key(|h| h.0);
            assert!(headers.len() >= 2);
            assert_eq!(*original.get_or_insert(headers[0].1), headers[0].1);
            assert_eq!(headers[0].2, Some(active == 0));
            assert_eq!(headers[1].2, Some(active == 1));
        }
    }
}
