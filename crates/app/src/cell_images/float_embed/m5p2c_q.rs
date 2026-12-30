#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1394_turned_portrait_stays_in_first_and_interior_rows() {
    let e = crate::test_env::TestEnv::new("qcpicappindfit");
    let p = e.path("portrait.png");
    image::RgbaImage::from_pixel(16, 48, image::Rgba([52u8, 88, 106, 255]))
        .save(&p)
        .unwrap();
    let raw = std::fs::read(p).unwrap();
    for (j, (rot, r)) in [(90f32, 0u32), (90., 9), (0., 0), (270., 0), (270., 9), (0., 9)]
        .into_iter()
        .enumerate()
    {
        let mut w = sheetcore::Workbook::new_blank();
        let sh = w.sheet_mut(0);
        sh.cols.set(0, 64.);
        sh.rows.set(r, 20.);
        let o = PictureOrigin {
            width_emu: sheetcore::pic::px_to_emu(16.),
            height_emu: sheetcore::pic::px_to_emu(48.),
            dx_emu: 0,
            dy_emu: 0,
            placement: Default::default(),
            rot_deg: rot,
            flip_h: false,
            flip_v: false,
            crop: [0.; 4],
        };
        let em = embed(&raw, &o, "样图".into(), true, 1024 * 1024).unwrap();
        let floated = float(sh, (r, 0), &em.asset, true).unwrap();
        sh.pictures.push(floated);
        sh.pictures_dirty = true;
        let ext = |w: &sheetcore::Workbook| {
            let s = w.sheet(0);
            let pic = &s.pictures[0];
            let (x, y, u, v) = pic.bounds_px(&s.cols, &s.rows);
            let mid = (y + v) * 0.5 - s.rows.pos(r);
            let half = if pic.rot_deg.rem_euclid(180.) == 90. {
                (u - x) * 0.5
            } else {
                (v - y) * 0.5
            };
            (mid - half, mid + half, s.rows.size(r))
        };
        let f = e.path(&format!("pic{j}.xlsx"));
        sheetcore::xlsx::save_atomic(&f, &w).unwrap();
        let b = sheetcore::xlsx::load(&f).unwrap();
        for book in [&w, &b] {
            let (lo, hi, h) = ext(book);
            assert!(
                lo >= -0.1 && hi <= h + 0.1,
                "row {r} angle {rot}, visible [{lo},{hi}] row height {h}"
            );
            assert!((lo + hi - h).abs() <= 1.);
        }
    }
}
