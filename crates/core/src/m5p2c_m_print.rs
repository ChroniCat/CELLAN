#![cfg(test)]
use super::*;

#[test]
fn m5p2c_1259_close_crops_keep_their_own_boundary_in_either_order() {
    let mut rgb = vec![0u8; 4000 * 3];
    rgb[400 * 3] = 255;
    rgb[402 * 3 + 2] = 255;
    for order in [[0.1_f32, 0.1004], [0.1004, 0.1]] {
        let mut resources = std::collections::HashMap::new();
        for left in order {
            let pic = crate::pic::Picture {
                part: "xl/media/pattern.png".into(),
                ext: "png".into(),
                crop: [left, 0., 0., 0.],
                rect: (0, 0, 2, 2),
                ..Default::default()
            };
            let key = pdf_picture_xobject_name(&pic);
            let got = resources
                .entry(key)
                .or_insert_with(|| crate::image_embed::crop_rgb8(4000, 1, &rgb, pic.crop));
            let expected = if left == 0.1 {
                (3600, [255, 0, 0])
            } else {
                (3598, [0, 0, 255])
            };
            assert_eq!(got.0, expected.0, "left={left}");
            assert_eq!(&got.2[..3], &expected.1);
        }
        assert_eq!(resources.len(), 2);
    }
}

fn striped_png() -> Vec<u8> {
    use std::io::Write;
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        let mut crc = flate2::Crc::new();
        crc.update(kind);
        crc.update(data);
        out.extend((data.len() as u32).to_be_bytes());
        out.extend(kind);
        out.extend(data);
        out.extend(crc.sum().to_be_bytes());
    }
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(
        &mut out,
        b"IHDR",
        &[0, 0, 15, 160, 0, 0, 0, 1, 8, 2, 0, 0, 0],
    );
    let mut row = vec![0u8];
    for i in 0..4000 {
        row.extend(if (400..402).contains(&i) {
            [255, 0, 0]
        } else {
            [0, 80, 255]
        });
    }
    let mut z = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::fast());
    z.write_all(&row).unwrap();
    chunk(&mut out, b"IDAT", &z.finish().unwrap());
    chunk(&mut out, b"IEND", &[]);
    out
}

#[test]
fn m5p2c_1259_xlsx_preview_and_pdf_retain_both_crops() {
    use std::io::Read;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("print.xlsx");
    let pdf = path.with_extension("pdf");
    let font = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf");
    let png = std::sync::Arc::new(striped_png());
    for left in [[0.1_f32, 0.1004], [0.1004, 0.1], [0.1, 0.101]] {
        let mut w = Workbook::new_blank();
        let s = w.sheet_mut(0);
        s.set(
            0,
            0,
            crate::Cell {
                value: crate::Value::Number(1.),
                formula: None,
            },
        );
        s.pictures_dirty = true;
        s.page.print_area = Some((0, 0, 11, 5));
        for (i, f) in left.iter().enumerate() {
            let y = i as u32 * 4;
            s.pictures.push(crate::pic::Picture {
                part: crate::pic_write::memory_part(&png, "png"),
                data: Some(png.clone()),
                ext: "png".into(),
                rect: (y, 0, y + 3, 5),
                name: format!("N{i}"),
                crop: [*f, 0., 0., 0.],
                ..Default::default()
            });
        }
        crate::xlsx::save_atomic(&path, &w).unwrap();
        let w = crate::xlsx::load(&path).unwrap();
        assert_eq!(
            w.sheet(0)
                .pictures
                .iter()
                .map(|pic| pic.crop[0])
                .collect::<Vec<_>>(),
            left
        );
        let layout = paginate(w.sheet(0), &effective_page_setup(&w, 0));
        let ops = page_ops(&w, 0, &layout, 0);
        assert_eq!(ops.images.len(), 2);
        export_pdf(&w, 0, &pdf, &font).unwrap();
        let data = std::fs::read(&pdf).unwrap();
        let mut got = Vec::new();
        let image = b"/Subtype /Image";
        for (i, _) in data
            .windows(image.len())
            .enumerate()
            .filter(|(_, chunk)| *chunk == image)
        {
            let tail = &data[i..];
            let start = tail.windows(7).position(|p| p == b"stream\n").unwrap();
            let header = std::str::from_utf8(&tail[..start]).unwrap();
            let width = header
                .split_once("/Width ")
                .unwrap()
                .1
                .split_whitespace()
                .next()
                .unwrap()
                .parse::<u32>()
                .unwrap();
            let mut rgb = Vec::new();
            flate2::read::ZlibDecoder::new(&tail[start + 7..])
                .read_to_end(&mut rgb)
                .unwrap();
            got.push((width, rgb[..3].to_vec()));
        }
        got.sort_unstable();
        let blue_width = if left.contains(&0.101) { 3596 } else { 3598 };
        assert_eq!(
            got,
            [(blue_width, vec![0, 80, 255]), (3600, vec![255, 0, 0])],
            "{left:?}"
        );
        assert_ne!(ops.images[0].4, ops.images[1].4);
    }
}
