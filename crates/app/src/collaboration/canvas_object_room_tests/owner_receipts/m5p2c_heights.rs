#![cfg(test)]

use super::*;

#[test]
fn m5p2c_1476_rotated_gallery_matches_saved_grid_on_both_peers() {
    let env = TestEnv::new("rotated-gallery-grid");
    let _guard = env.chinese_controls();
    for (tag, height, last) in [("local", 18., 16), ("standard", 20., 15)] {
        let mut wb = make_chart_workbook();
        if height != 18. {
            wb.sheets[0].rows.set_default(height);
        }
        assert_eq!(wb.sheet(0).rows.default_size(), height);
        let mut pair = Pair::new(&env, tag, wb);
        let mut pics = vec![
            make_picture("xl/media/before.png", "Before", (10, 2, 11, 4)),
            make_picture("xl/media/rotated.png", "Rotated", (11, 3, 12, 5)),
        ];
        for pic in &mut pics {
            pic.ext = "png".into();
        }
        pair.add_pictures(pics);
        pair.g.a.set_canvas_focus(CanvasFocus::Picture(1));
        pair.g.a.open_image_viewer_for_floating(0, 1, 0);
        pair.wait("before", |p| viewer_index(&p.g.a) == Some(1));
        pair.h.a.pic_rotate_90(1);
        pair.wait("turned", |p| p.g.a.wb.sheet(0).pictures[1].rot_deg == 90.);
        for app in [&pair.g.a, &pair.h.a] {
            let sh = app.wb.sheet(0);
            assert_eq!(sh.rows.default_size(), height);
            assert_eq!(sh.pictures[1].shown_cells(sh), (7, 3, last, 4));
        }
        assert_eq!(viewer_index(&pair.g.a), Some(1));
        let viewer = pair.g.a.dialogs.data.image_viewer.as_ref().unwrap();
        assert_eq!(viewer.gallery[0].sort_coord, (7, 3));
        assert_eq!(viewer.gallery[1].sort_coord, (10, 2));
    }
}
