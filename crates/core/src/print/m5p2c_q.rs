#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1258_inline_notes_continue_without_loss_or_duplicates() {
    use crate::{Cell, Sheet, Value, Workbook};
    fn val(sh: &mut Sheet, r: u32, c: u32, v: f64) {
        sh.set(
            r,
            c,
            Cell {
                value: Value::Number(v),
                formula: None,
            },
        );
    }
    fn pages(w: &Workbook) -> Layout {
        paginate(w.sheet(0), &effective_page_setup(w, 0))
    }
    for count in [24u32, 25, 49] {
        for mode in [2, 1] {
            let mut w = Workbook::new_blank();
            let s = w.sheet_mut(0);
            s.page.print_area = Some((0, 0, 45, 8));
            s.page.print_comments = mode;
            for i in 0..count {
                let r = i / 5 * 4;
                let c = i % 5 * 2;
                val(s, r, c, 100. + f64::from(i));
                s.notes.insert(
                    crate::CellRef::new(r, c),
                    crate::notes::Note {
                        r,
                        c,
                        text: format!("Tag{:02}", i + 1),
                        author: "Tester".into(),
                    },
                );
            }
            let l = pages(&w);
            let o = page_ops(&w, 0, &l, 0);
            let aux = comment_summary_pages(&w, 0, &l);
            let got = o
                .texts
                .iter()
                .chain(aux.iter().flat_map(|z| z.texts.iter()))
                .filter(|v| v.text.contains("Tag"))
                .map(|t| t.text.to_string())
                .collect::<Vec<_>>();
            assert_eq!(l.pages.len(), 1);
            assert_eq!(l.total_pages(), 1 + aux.len());
            for i in 1..=count {
                let tag = format!("Tag{i:02}");
                assert_eq!(
                    got.iter().filter(|v| v.contains(&tag)).count(),
                    1,
                    "mode={mode} {tag} in {got:?}"
                );
            }
            if mode == 2 && count == 24 {
                assert!(aux.is_empty());
            }
            if count == 25 {
                let s = w.sheet_mut(0);
                s.hidden_rows.insert(4);
                s.hidden_cols.insert(4);
                s.page.landscape = true;
                let l = pages(&w);
                let all = (0..l.total_pages())
                    .flat_map(|i| page_ops(&w, 0, &l, i).texts)
                    .map(|t| t.text)
                    .collect::<Vec<_>>();
                for i in 0..count {
                    let tag = format!("Tag{:02}", i + 1);
                    assert_eq!(
                        all.iter().filter(|v| v.contains(&tag)).count(),
                        usize::from(i / 5 != 1 && i % 5 != 2),
                        "{tag}"
                    );
                }
            }
        }
    }
}

#[test]
fn m5p2c_q_1265_opaque_floating_image_paints_after_grid_text() {
    use crate::pic::Picture;
    use std::{
        io::{Read, Write},
        sync::Arc,
    };
    fn font() -> crate::pdf::Font {
        crate::pdf::Font::parse_static(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf"
        )))
        .unwrap()
    }
    fn chunk(buf: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
        let mut crc = flate2::Crc::new();
        crc.update(kind);
        crc.update(data);
        buf.extend((data.len() as u32).to_be_bytes());
        buf.extend(kind);
        buf.extend(data);
        buf.extend(crc.sum().to_be_bytes());
    }
    // Construct a normal two-pixel PNG with one transparent black sample.
    fn png(d: u8, t: u8, tr: bool, raw: &[u8]) -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut b, b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 1, d, t, 0, 0, 0]);
        if tr {
            chunk(&mut b, b"tRNS", &vec![0; if t == 0 { 2 } else { 6 }]);
        }
        let mut z = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::fast());
        z.write_all(&[0]).unwrap();
        z.write_all(raw).unwrap();
        chunk(&mut b, b"IDAT", &z.finish().unwrap());
        chunk(&mut b, b"IEND", &[]);
        b
    }
    fn contents(b: &[u8]) -> String {
        let mut out = String::new();
        for (i, _) in b.windows(7).enumerate().filter(|(_, s)| *s == b"stream\n") {
            let mut s = Vec::new();
            if i == 0 || b[i - 1] != 10 {
                continue;
            }
            let t = &b[i + 7..];
            let Some(len) = t.windows(9).position(|x| x == b"endstream") else {
                continue;
            };
            let hdr = &b[i.saturating_sub(65)..i];
            if hdr.windows(12).any(|x| x == b"/FlateDecode") {
                if flate2::read::ZlibDecoder::new(t).read_to_end(&mut s).is_err() {
                    continue;
                }
            } else {
                s = t[..len].to_vec();
            }
            if let Ok(s) = String::from_utf8(s) {
                if s.contains(" m ")
                    || s.contains("BT")
                    || s.contains(" Tj")
                    || s.contains(" re ")
                    || s.contains(" Do")
                    || s.contains(" NaN ")
                {
                    out.push_str(&s);
                }
            }
        }
        out
    }
    let dir = tempfile::tempdir().unwrap();
    for (i, pixel) in [
        [255u8; 8],
        [22, 92, 190, 255, 22, 92, 190, 255],
        [220, 15, 15, 0, 220, 15, 15, 255],
        [220, 15, 15, 128, 220, 15, 15, 255],
        [220, 15, 15, 0, 220, 15, 15, 255],
    ]
    .into_iter()
    .enumerate()
    {
        let mut w = crate::Workbook::new_blank();
        let sid = w.styles.intern(crate::style::CellStyle {
            fill: Some([100, 180, 240]),
            ..Default::default()
        });
        let s = w.sheet_mut(0);
        for r in 0..=1 {
            for c in 0..=1 {
                s.set_style(r, c, sid);
            }
        }
        s.set(
            0,
            0,
            crate::Cell {
                value: crate::Value::Number(7100.),
                formula: None,
            },
        );
        s.page.print_area = Some((0, 0, 3, 2));
        let bg = png(8, 6, false, &pixel);
        let crop = if i == 4 { [0., 0., 0.5, 0.] } else { [0.; 4] };
        let (im, baked, mask) = crate::image_embed::pdf_picture("Mask", "png", &bg, crop).unwrap();
        assert_eq!(baked, i == 4);
        assert_eq!(mask.is_some(), i >= 2);
        if let Some(mask) = mask {
            let mut raw = Vec::new();
            flate2::read::ZlibDecoder::new(mask.as_slice())
                .read_to_end(&mut raw)
                .unwrap();
            let expected = if i == 4 { vec![0] } else { vec![pixel[3], 255] };
            assert_eq!(im.width as usize, expected.len());
            assert_eq!(raw, expected);
        }
        s.pictures.push(Picture {
            part: crate::pic_write::memory_part(&bg, "png"),
            ext: "png".into(),
            data: Some(Arc::new(bg)),
            crop,
            rect: (0, 0, 2, 2),
            ..Default::default()
        });
        s.pictures_dirty = true;
        let layout = paginate(w.sheet(0), &effective_page_setup(&w, 0));
        let ops = page_ops(&w, 0, &layout, 0);
        assert_eq!(ops.images.len(), 1);
        assert!(ops.texts.iter().any(|t| t.text.contains("7100")));
        let p = dir.path().join(format!("{i}.pdf"));
        export_pdf_pages_with_fonts(&w, 0, &p, font(), None, None, None).unwrap();
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(
            bytes.windows(6).filter(|&s| s == b"/SMask").count(),
            usize::from(i >= 2)
        );
        let stream = contents(&bytes);
        let drawing = stream.find(" Do").expect("picture draw");
        let amount = stream.find(" Tj").expect("amount");
        assert!(amount < drawing, "{stream}");
    }
}

#[test]
fn m5p2c_q_1270_rotated_chart_shapes_keep_outline_and_label_angle() {
    use crate::{
        Workbook,
        textbox::{ShapeKind, TextBox},
    };
    let mut paths = std::collections::HashSet::new();
    fn pages(w: &Workbook) -> Layout {
        paginate(w.sheet(0), &effective_page_setup(w, 0))
    }
    for k in [
        ShapeKind::Rect,
        ShapeKind::Ellipse,
        ShapeKind::Diamond,
        ShapeKind::RightArrow,
        ShapeKind::Line,
    ] {
        let mut w = Workbook::new_blank();
        let s = w.sheet_mut(0);
        s.page.print_area = Some((0, 0, 12, 5));
        s.textboxes.push(TextBox {
            kind: k,
            from: (0, 0, 1, 0),
            to: (3, 0, 9, 0),
            text: "OK".into(),
            rot_deg: 35.,
            fill: Some([0, 150, 250]),
            line: Some([255, 0, 0]),
            ..Default::default()
        });
        let l = pages(&w);
        let o = page_ops(&w, 0, &l, 0);
        let strokes = o.stroke_polys.iter().map(|p| &p.pts).collect::<Vec<_>>();
        let key = format!("{:?} {:?} {:?} {:?}", o.rects, o.lines, o.polys, strokes);
        assert!(paths.insert(key), "duplicate path for {k:?}");
        if k != ShapeKind::Line {
            let t = o.texts.iter().find(|op| op.text == "OK").unwrap();
            assert!((t.rotation.abs() - 35.).abs() < 0.01);
        }
    }
    assert_eq!(paths.len(), 5);
}

#[test]
fn m5p2c_q_1273_sparkline_zero_gap_connect_keep_points_inside_row() {
    use crate::sparkline::{EmptyAs, Sparkline};
    for sign in [1., -1.] {
        for empty in [EmptyAs::Zero, EmptyAs::Connect, EmptyAs::Gap] {
            let mut w = crate::Workbook::new_blank();
            let s = w.sheet_mut(0);
            for (c, v) in [(0, 100.), (2, 101.)] {
                s.set(
                    0,
                    c,
                    crate::Cell {
                        value: crate::Value::Number(sign * v),
                        formula: None,
                    },
                );
            }
            s.sparklines.push(Sparkline {
                r: 0,
                c: 3,
                rect: (0, 0, 0, 2),
                empty,
                ..Default::default()
            });
            s.page.print_area = Some((0, 0, 0, 3));
            let l = paginate(w.sheet(0), &effective_page_setup(&w, 0));
            let o = page_ops(&w, 0, &l, 0);
            let ys = o
                .stroke_polys
                .iter()
                .flat_map(|p| p.pts.iter().map(|p| p.1))
                .collect::<Vec<_>>();
            assert_eq!(
                ys.len(),
                match empty {
                    EmptyAs::Zero => 3,
                    EmptyAs::Connect => 2,
                    EmptyAs::Gap => 0,
                }
            );
            if !ys.is_empty() {
                let top = ys.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                let bot = ys.iter().copied().fold(f32::INFINITY, f32::min);
                assert!(
                    bot >= 0. && top <= l.page_size.1 && top - bot <= w.sheet(0).rows.size(0),
                    "{ys:?}"
                );
            }
        }
    }
}

#[test]
fn m5p2c_q_1476_fresh_row_height_and_page_boundary_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    for (i, h) in [None, Some(20.), Some(27.), Some(18.)].into_iter().enumerate() {
        let mut w = crate::Workbook::new_blank();
        let s = w.sheet_mut(0);
        if let Some(h) = h {
            s.rows.set_default(h);
        }
        for r in 0..52 {
            s.set(
                r,
                0,
                crate::Cell {
                    value: crate::Value::Number((r + 1) as f64),
                    formula: None,
                },
            );
        }
        let expected = h.unwrap_or(18.);
        assert_eq!(w.sheet(0).rows.default_size(), expected);
        w.sheets.push(crate::Sheet::new("Report"));
        assert_eq!(w.sheet(1).rows.default_size(), 20.);
        let before = paginate(w.sheet(0), &effective_page_setup(&w, 0));
        if i == 0 {
            assert_eq!(before.total_pages(), 1);
        }
        let p = dir.path().join(format!("rows{i}.xlsx"));
        crate::xlsx::save_atomic(&p, &w).unwrap();
        let reopened = crate::xlsx::load(&p).unwrap();
        let actual = paginate(reopened.sheet(0), &effective_page_setup(&reopened, 0));
        assert_eq!(
            w.sheet(0).rows.default_size(),
            reopened.sheet(0).rows.default_size()
        );
        assert_eq!(actual.pages, before.pages);
        assert_eq!(reopened.sheet(1).rows.default_size(), 20.);
        assert_eq!(reopened.sheet(0).rows.pos(51), 51. * expected);
        assert_eq!(reopened.sheet(0).rows.pos(1_048_575), 1_048_575. * expected);
        assert_eq!(reopened.sheet(1).rows.pos(1_048_575), 1_048_575. * 20.);
        assert!(reopened.sheet(1).rows.is_empty());
        assert!(std::fs::metadata(&p).unwrap().len() < 65536);
        let shell =
            crate::xls_write::added_worksheet_shell(w.sheet(1), &crate::sync::CalcSettings::capture(&w))
                .unwrap();
        // BIFF DEFAULTROWHEIGHT, 4 bytes, custom flag, 15 pt = 300 twips.
        assert!(
            shell
                .windows(8)
                .any(|record| record == [0x25, 0x02, 4, 0, 1, 0, 44, 1])
        );
        if expected == 18. {
            let image = crate::room_tx::PortableNewSheet::from_sheet(&w, w.sheet(0));
            assert!(image.wire_valid());
            assert!(image.row_heights.is_empty());
            let restored = image.to_sheet(&mut crate::Workbook::new_blank());
            assert_eq!(restored.rows.pos(51), 51. * expected);
            assert_eq!(restored.rows.default_size(), expected);
        }
    }
}
