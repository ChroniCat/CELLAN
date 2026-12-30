#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1261_cmyk_transcodes_before_rgb_pdf_tagging() {
    use std::io::Read;
    fn solid(ids: &[u8]) -> Vec<u8> {
        // Encode one 8x8 MCU with all channels constant 128. Adobe color transform 0 for CMYK.
        fn seg(b: &mut Vec<u8>, tag: u8, data: &[u8]) {
            b.extend([255, tag]);
            b.extend(((data.len() + 2) as u16).to_be_bytes());
            b.extend_from_slice(data);
        }
        let mut b = vec![255, 216];
        let n = ids.len() as u8;
        if n == 4 {
            seg(&mut b, 238, b"Adobe\0d\0\0\0\0\0");
        }
        let mut quant = vec![0];
        quant.extend([1; 64]);
        seg(&mut b, 219, &quant);
        let mut sof = vec![8, 0, 8, 0, 8, n];
        for &c in ids {
            sof.extend([c, 17, 0]);
        }
        seg(&mut b, 192, &sof);
        for counter in [0, 16] {
            let mut h = vec![counter, 1];
            h.extend([0; 16]);
            seg(&mut b, 196, &h);
        }
        let mut sos = vec![n];
        for &c in ids {
            sos.extend([c, 0]);
        }
        sos.extend([0, 63, 0]);
        seg(&mut b, 218, &sos);
        b.push(((1u16 << (8 - 2 * n)) - 1) as u8);
        b.extend([255, 217]);
        b
    }

    for ids in [&[1u8][..], &[1, 2, 3][..], &b"CMYK"[..]] {
        let bytes = solid(ids);
        let (img, baked) = make_with_crop("Q", "jpg", &bytes, [0.; 4]).unwrap();
        assert_eq!((img.width, img.height), (8, 8));
        assert!(!baked);
        if ids.len() == 4 {
            assert!(!img.dct, "CMYK cannot use the unconverted RGB DCT path");
            assert_eq!(img.colors, 3);
            let mut v = Vec::new();
            flate2::read::ZlibDecoder::new(&img.data[..])
                .read_to_end(&mut v)
                .unwrap();
            assert_eq!(v.len(), 8 * 8 * 3);
            assert!(v.iter().all(|&x| x.abs_diff(64) <= 1), "{:?}", &v[..3]);
        } else {
            assert!(img.dct);
            assert_eq!(img.colors as usize, ids.len());
            assert_eq!(img.data, bytes);
        }
    }
}

#[test]
fn m5p2c_q_1359_png_trns_uses_full_samples_before_downconversion() {
    use std::io::{Read, Write};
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
        encode(d, t, tr, raw, 0)
    }
    fn encode(d: u8, t: u8, tr: bool, raw: &[u8], interlace: u8) -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut b, b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 1, d, t, 0, 0, interlace]);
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
    fn check_mask(bytes: &[u8]) {
        let (_, _, mask) = pdf_picture("Alpha", "png", bytes, [0.; 4]).unwrap();
        let mut opacity = Vec::new();
        let mask = mask.expect("transparent color key");
        flate2::read::ZlibDecoder::new(mask.as_slice())
            .read_to_end(&mut opacity)
            .unwrap();
        assert_eq!(opacity, [0, 255]);
    }
    for (d, t, r) in [
        (1, 0, vec![64]),
        (2, 0, vec![0x20]),
        (4, 0, vec![8]),
        (8, 0, vec![0, 128]),
        (16, 0, vec![0, 0, 128, 0]),
        (8, 2, vec![0, 0, 0, 128, 34, 56]),
        (16, 2, vec![0, 0, 0, 0, 0, 0, 128, 0, 34, 0, 56, 0]),
    ] {
        let b = png(d, t, true, &r);
        let (out, _) = make_with_crop("Q", "png", &b, [0.; 4]).unwrap();
        let mut v = Vec::new();
        flate2::read::ZlibDecoder::new(out.data.as_slice())
            .read_to_end(&mut v)
            .unwrap();
        assert_eq!(&v[..3], &[255u8; 3], "depth {d} type {t}");
        let expected = if t == 2 {
            [128, 34, 56]
        } else {
            [match d {
                1 => 255,
                2 => 170,
                4 => 136,
                _ => 128,
            }; 3]
        };
        assert_eq!(&v[3..], &expected);
        check_mask(&b);
    }
    // Valid interlaced rows each include a filter byte. Each PNG is two pixels wide.
    let interlaced = encode(8, 0, false, &[19, 0, 227], 1);
    assert_eq!(
        decode_rgb8("png", &interlaced).unwrap().2,
        [19, 19, 19, 227, 227, 227]
    );
    for raw in [vec![0], vec![0; 4096]] {
        assert!(decode_rgb8("png", &png(8, 0, false, &raw)).is_none());
    }
    let (_, _, opaque) = decode_rgb8("png", &png(1, 0, false, &[0x40])).unwrap();
    assert_eq!(opaque, [0, 0, 0, 255, 255, 255]);
    for (t, raw) in [
        (0, vec![0, 0, 0, 1]),
        (2, vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
    ] {
        let b = png(16, t, true, &raw);
        let (_, _, v) = decode_rgb8("png", &b).unwrap();
        assert_eq!(v, [255, 255, 255, 0, 0, 0]);
        check_mask(&b);
    }
}
