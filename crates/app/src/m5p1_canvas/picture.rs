#![cfg(test)]
//! 复制为图片的像素，以及浮动图片贴合、嵌入单元格的落点。

use super::*;
use sheetcore::sort_filter::Filter;
use sheetcore::style::CellStyle;

/// 当前剪贴板图片的像素。
fn copied(t: &Ui) -> Vec<u8> {
    let (_, _, png) = t.a.clipboard.clip_pic.as_ref().unwrap_or_else(|| panic!("{}", t.a.status));
    image::load_from_memory(png).unwrap().to_rgba8().into_raw()
}

fn copy_range(t: &mut Ui, from: (u32, u32), to: (u32, u32)) -> Vec<u8> {
    t.select(from, to);
    let ctx = t.ctx.clone();
    t.a.clipboard.clip_pic = None;
    t.a.copy_selection_as_picture(&ctx);
    copied(t)
}

#[test]
fn m5p1_991_filtered_rows_never_take_the_place_of_visible_ones() {
    let _env = TestEnv::new("m5p1-991");
    for hidden in [59u32, 60, 61, 200] {
        let last = hidden + 1;
        let mut t = Ui::with(|wb| {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, text("金额"));
            for r in 1..=last {
                sh.set(r, 0, num(if r == last { 999.0 } else { 100.0 }));
            }
            let mut f = Filter::new(0, 0, last, 0);
            f.allows.insert(0, ["999".into()].into_iter().collect());
            sh.filter = Some(f);
        });
        let other = copy_range(&mut t, (1, 0), (1, 0));
        t.a.recalc_filter_hidden_on(0);
        assert!(t.a.wb.sheet(0).hidden_rows.contains(&hidden));
        let alone = copy_range(&mut t, (last, 0), (last, 0));
        assert_ne!(alone, other);
        assert_eq!(copy_range(&mut t, (1, 0), (last, 0)), alone, "{hidden} hidden rows");
    }
}

#[test]
fn m5p1_991_paste_as_picture_uses_the_last_visible_cells_geometry() {
    let _env = TestEnv::new("m5p1-991-paste");
    for filtered in [true, false] {
        let mut t = Ui::with(|wb| {
            let sh = wb.sheet_mut(0);
            for r in 0..62 {
                sh.set(r, 0, num(100.0));
                if filtered {
                    sh.hidden_rows.insert(r);
                } else {
                    sh.hidden_rows_user.insert(r);
                }
            }
            sh.set(62, 0, num(999.0));
            sh.rows.set(62, 44.0);
            sh.cols.set(0, 138.0);
        });
        let alone = copy_range(&mut t, (62, 0), (62, 0));
        t.select((0, 0), (62, 0));
        let ctx = t.ctx.clone();
        t.a.clip_copy(false, &ctx);
        t.a.paste_as_picture(&ctx);
        let pic = t.a.wb.sheet(0).pictures.last().unwrap_or_else(|| panic!("{}", t.a.status));
        let pasted = image::load_from_memory(pic.data.as_ref().unwrap()).unwrap().to_rgba8().into_raw();
        assert!(pasted == alone, "filtered={filtered}, got {} bytes instead of {}", pasted.len(), alone.len());
    }
}

#[test]
fn m5p1_991_hidden_or_oversized_selections_say_so_instead_of_dropping_rows() {
    let _env = TestEnv::new("m5p1-991-limit");
    let mut t = Ui::with(|wb| {
        let sh = wb.sheet_mut(0);
        for r in 0..61 {
            sh.set(r, 0, num(f64::from(r) + 1.0));
        }
        for c in 1..31 {
            sh.set(0, c, num(f64::from(c)));
        }
        sh.hidden_rows.insert(100);
        sh.hidden_cols.insert(40);
    });
    let ctx = t.ctx.clone();
    let mut refused = |from, to, want: &str| {
        t.select(from, to);
        t.a.clipboard.clip_pic = None;
        t.a.copy_selection_as_picture(&ctx);
        assert!(t.a.clipboard.clip_pic.is_none(), "{from:?} {to:?}: {}", t.a.status);
        assert!(t.a.status.contains(want), "{}", t.a.status);
    };
    // 全部隐藏时没有可放进图片的内容。
    refused((100, 0), (100, 0), "可见");
    refused((0, 40), (3, 40), "可见");
    // 超出上限时说清上限，不悄悄丢掉末尾的行列。
    refused((0, 0), (60, 0), "60 行");
    refused((0, 0), (0, 30), "30 列");
    // 刚好到上限仍可复制。
    let all = copy_range(&mut t, (0, 0), (59, 0));
    assert_ne!(all, copy_range(&mut t, (0, 0), (58, 0)));
    copy_range(&mut t, (0, 0), (0, 29));
}

#[test]
fn m5p1_992_negative_amounts_keep_the_colour_of_their_format() {
    let _env = TestEnv::new("m5p1-992");
    let red_pixels = |px: &[u8]| px.chunks(4).filter(|p| p[0] > 200 && p[1] < 90 && p[2] < 90).count();
    for (format, red, distinct) in
        [("0;[Red]0", true, true), ("0;[Red](0)", true, true), ("0;-0", false, true), ("0;0", false, false)]
    {
        let mut t = Ui::with(|wb| {
            let id = wb.styles.intern(CellStyle { format: format.into(), ..Default::default() });
            let sh = wb.sheet_mut(0);
            for (r, v) in [(0, 100.0), (1, -100.0)] {
                sh.set(r, 0, num(v));
                sh.set_style(r, 0, id);
            }
        });
        let plus = copy_range(&mut t, (0, 0), (0, 0));
        let minus = copy_range(&mut t, (1, 0), (1, 0));
        assert_eq!(red_pixels(&plus), 0, "{format}");
        assert_eq!(red_pixels(&minus) > 20, red, "{format}: {}", red_pixels(&minus));
        assert_eq!(plus != minus, distinct, "{format}");
        assert_eq!(t.a.wb.sheet(0).value(1, 0), Value::Number(-100.0));
        // 复制的单元格粘贴为图片走同一套绘制。
        let ctx = t.ctx.clone();
        t.a.clip_copy(false, &ctx);
        t.a.paste_as_picture(&ctx);
        let pic = t.a.wb.sheet(0).pictures.last().unwrap_or_else(|| panic!("{}", t.a.status)).clone();
        let pasted = image::load_from_memory(pic.data.as_ref().unwrap()).unwrap().to_rgba8().into_raw();
        assert_eq!(red_pixels(&pasted) > 20, red, "{format}");
    }
}

/// 图片横放转 90° 后在屏幕上占的左上角单元格。
fn shown(t: &Ui) -> (u32, u32) {
    let sh = t.a.wb.sheet(0);
    let (r, c, _, _) = sh.pictures[0].shown_cells(sh);
    (r, c)
}

fn click_last(t: &mut Ui, label: &str) {
    t.idle(5);
    let pos = t.paint.iter().rev().find(|(s, _)| s == label).unwrap_or_else(|| panic!("{label}")).1;
    t.click(pos, Modifiers::NONE);
}

#[test]
fn m5p1_1577_a_turned_picture_stays_in_the_cell_it_was_fitted_to() {
    let env = TestEnv::new("m5p1-1577");
    let file = env.path("banner.png");
    image::RgbaImage::from_pixel(80, 20, image::Rgba([0, 150, 220, 255])).save(&file).unwrap();
    // 起点、隐藏行；首行首列没有可借用的上方和左方。
    for (start, hide) in [((8, 2), None), ((0, 0), None), ((8, 2), Some(5))] {
        for turns in 0..4 {
            let mut t = Ui::with(|wb| {
                let sh = wb.sheet_mut(0);
                for r in 0..20 {
                    sh.set(r, start.1, num(f64::from(1000 + r)));
                }
                if let Some(r) = hide {
                    sh.hidden_rows_user.insert(r);
                }
            });
            let case = format!("{start:?} {}° hidden {hide:?}", turns * 90);
            t.select(start, start);
            t.a.insert_picture_file(&file);
            for _ in 0..turns {
                t.a.pic_rotate_90(0);
            }
            let slot = shown(&t);
            let before = t.a.wb.sheet(0).pictures.clone();
            click_last(&mut t, "贴合单元格");
            let named = format!("{}{}", ["A", "B", "C"][slot.1 as usize], slot.0 + 1);
            assert!(t.a.status.contains(&named), "{case}: {}", t.a.status);
            assert_eq!(shown(&t), slot, "{case}");
            // 显示外框整个落在该格内，纵横比不变。
            let sh = t.a.wb.sheet(0);
            let (rows, cols) = (&sh.rows, &sh.cols);
            let (r1, c1, r2, c2) = sh.pictures[0].shown_cells(sh);
            assert_eq!((r1, c1, r2, c2), (slot.0, slot.1, slot.0, slot.1), "{case}");
            let mut vis = rows.clone();
            vis.hide_hidden(&sh.hidden_rows_user);
            let (x0, y0, x1, y1) = sh.pictures[0].bounds_px(cols, &vis);
            let (w, h) = (x1 - x0, y1 - y0);
            assert!((w / h - 4.0).abs() < 0.35, "{case}: {w} × {h}");
            let (dw, dh) = if turns % 2 == 1 { (h, w) } else { (w, h) };
            let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
            let inside = cx - dw / 2.0 >= cols.pos(slot.1) - 0.1
                && cx + dw / 2.0 <= cols.pos(slot.1) + cols.size(slot.1) + 0.1
                && cy - dh / 2.0 >= vis.pos(slot.0) - 0.1
                && cy + dh / 2.0 <= vis.pos(slot.0) + vis.size(slot.0) + 0.1;
            assert!(inside, "{case}: {:?}", (cx, cy, dw, dh));
            // 再贴合一次位置不动。
            let first = t.a.wb.sheet(0).pictures[0].clone();
            t.a.pic_fit_to_cell(0);
            assert_eq!(t.a.wb.sheet(0).pictures[0].rect, first.rect, "{case}");
            let (_, back) = reopen(&env, "fitted", &t.a.wb);
            let sh = back.sheet(0);
            assert_eq!(sh.pictures[0].shown_cells(sh), (slot.0, slot.1, slot.0, slot.1), "{case} reopened");
            while t.a.wb.sheet(0).pictures[0].rect != before[0].rect
                || t.a.wb.sheet(0).pictures[0].off != before[0].off
            {
                assert!(t.a.apply_undo(false), "{case}: undo restores the frame");
            }
            while t.a.apply_undo(true) {}
            // 嵌入写进贴合的那一格，不碰别的行。
            t.a.pic_embed_in_cell(0);
            let (_, back) = reopen(&env, "embedded", &t.a.wb);
            for wb in [&t.a.wb, &back] {
                let changed: Vec<u32> = (0..20)
                    .filter(|&r| cell(wb, 0, r, start.1).1 != (1000 + r).to_string())
                    .collect();
                assert_eq!(changed, [slot.0], "{case}: {}", t.a.status);
            }
        }
    }
}
