#![cfg(test)]
use super::*;
use std::io::Write;
fn objvec(objs: Vec<Vec<u8>>) -> Vec<u8> {
    use std::io::Write;
    let mut bytes = b"%PDF-1.5\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = Vec::new();
    for (i, b) in objs.iter().enumerate() {
        offsets.push(bytes.len());
        writeln!(bytes, "{} 0 obj", i + 1).unwrap();
        bytes.extend(b);
        bytes.extend(b"\nendobj\n");
    }
    let at = bytes.len();
    writeln!(bytes, "xref\n0 {}\n0000000000 65535 f ", objs.len() + 1).unwrap();
    for off in offsets {
        writeln!(bytes, "{off:010} 00000 n ").unwrap();
    }
    writeln!(
        bytes,
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{at}\n%%EOF",
        objs.len() + 1
    )
    .unwrap();
    bytes
}
fn stream(extra: &str, bytes: &[u8]) -> Vec<u8> {
    let mut v = format!("<< {extra} /Length {} >>\nstream\n", bytes.len()).into_bytes();
    v.extend(bytes);
    v.extend(b"\nendstream");
    v
}
fn scan(extra: &str, rows: Vec<Vec<u8>>) -> Vec<u8> {
    let pg = rows.len();
    let ids = (0..pg)
        .map(|i| format!("{} 0 R", 3 + 3 * i))
        .collect::<Vec<_>>()
        .join(" ");
    let mut objs = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [{ids}] /Count {pg} >>").into_bytes(),
    ];
    for (i, data) in rows.into_iter().enumerate() {
        objs.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 512 128] /Resources << /XObject << /PagePic {} 0 R >> >> /Contents {} 0 R >>",5+3*i,4+3*i).into_bytes());
        objs.push(stream("", b"q 512 0 0 128 0 0 cm /PagePic Do Q"));
        objs.push(stream(&format!("/Type /XObject /Subtype /Image /Width 128 /Height 32 /ColorSpace /DeviceGray /BitsPerComponent 1 {extra}"),&data));
    }
    objvec(objs)
}
fn make_pdf(contents: Vec<String>, page_extra: &str, stream_font: Option<(&str, &str)>) -> Vec<u8> {
    let n = contents.len();
    let first = if stream_font.is_some() { 6 } else { 4 };
    let ids = (0..n)
        .map(|i| format!("{} 0 R", first + 2 * i))
        .collect::<Vec<_>>()
        .join(" ");
    let mut objs = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [{ids}] /Count {n} >>").into_bytes(),
    ];
    if let Some((cmap, encoding)) = stream_font {
        objs.push(format!("<< /Type /Font /Subtype /Type0 /BaseFont /STSong-Light /Encoding /{encoding} /ToUnicode 4 0 R /DescendantFonts [5 0 R] >>").into_bytes());
        objs.push(stream("", cmap.as_bytes()));
        objs.push(b"<< /Type /Font /Subtype /CIDFontType0 /BaseFont /STSong-Light /CIDSystemInfo << /Registry (Adobe) /Ordering (GB1) /Supplement 5 >> /DW 1000 >>".to_vec());
    } else {
        objs.push(
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
                .to_vec(),
        );
    }
    for (i, text) in contents.into_iter().enumerate() {
        objs.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 3200 1250] {page_extra} /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",first+1+2*i).into_bytes());
        objs.push(stream("", text.as_bytes()));
    }
    objvec(objs)
}
fn text_line(x: usize, y: usize, text: &str) -> String {
    format!("BT /F1 9 Tf {x} {y} Td ({text}) Tj ET\n")
}
fn row(y: usize, id: &str, n: usize) -> String {
    text_line(50, y, id) + &text_line(150, y, &n.to_string())
}
fn import(b: &[u8], o: &PdfImportOptions) -> Result<PdfImportResult, PdfImportError> {
    import_pdf_to_sheets(b, o, DateSystem::D1900, &Default::default(), None)
}
fn inspect(b: &[u8], o: &PdfImportOptions) -> Result<PdfDocumentPreview, PdfImportError> {
    inspect_pdf(b, o, &Default::default())
}
fn pack(b: &[u8]) -> Vec<u8> {
    let mut z = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::fast());
    z.write_all(b).unwrap();
    z.finish().unwrap()
}
fn cm(inner: &str) -> String {
    format!(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n{inner}\nendcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n"
    )
}

#[test]
fn m5p2a_1382_pdf_mixed_source_code_lengths_preserve_the_name() {
    for wide in [false, true] {
        let codes = if wide {
            "3 begincodespacerange\n<0000> <D7FF>\n<E000> <FFFF>\n<D800DC00> <DBFFDFFF>"
        } else {
            "1 begincodespacerange\n<0000> <FFFF>"
        };
        let rare = if wide { "D840DC00" } else { "0011" };
        let uni = cm(&format!(
            "{codes}\nendcodespacerange\n2 beginbfchar\n<8D75> <8D75>\n<{rare}> <D840DC00>\nendbfchar"
        ));
        let b = make_pdf(
            vec![format!("BT /F1 10 Tf 40 820 Td <8D75{rare}> Tj ET")],
            "",
            Some((&uni, if wide { "UniGB-UTF16-H" } else { "Identity-H" })),
        );
        let o = PdfImportOptions::default();

        assert_eq!(inspect(&b, &o).unwrap().preview_rows[0][0], "赵𠀀");
        assert_eq!(
            import(&b, &o).unwrap().sheets[0].value(0, 0),
            Value::text("赵𠀀")
        );
    }
}

#[test]
fn m5p2a_1379_pdf_page_and_graphics_clips_exclude_invisible_transactions() {
    for (rect, control) in [
        ("", false),
        ("/CropBox [30 560 290 790]", false),
        ("form", false),
        ("", true),
    ] {
        let mut text = String::new();
        if control {
            text.push_str("q 30 560 260 230 re W n\n")
        }
        text += &text_line(50, 750, "id");
        text += &text_line(150, 750, "value");
        text += &row(680, "sale", 100);
        text += &row(460, "sale", 900);
        if control {
            text.push_str("Q\n")
        }
        text += &row(if control { 410 } else { 600 }, "sale", 300);
        let bytes = if rect == "form" {
            objvec(vec![
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [4 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 3200 1250] /Resources << /XObject << /Fm 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
                stream("",b"/Fm Do"),
                stream("/Type /XObject /Subtype /Form /BBox [30 560 290 790] /Matrix [1 0 0 1 8 16] /Resources << /Font << /F1 3 0 R >> >>", text.as_bytes()),
            ])
        } else {
            make_pdf(vec![text], rect, None)
        };
        for mode in [PdfTableMode::TextLayout, PdfTableMode::Auto] {
            let opts = PdfImportOptions {
                mode,
                ..Default::default()
            };
            let expected = if control || !rect.is_empty() {
                400.0
            } else {
                1300.0
            };
            let preview = inspect(&bytes, &opts).unwrap();
            let total: f64 = preview
                .preview_rows
                .iter()
                .filter_map(|r| r.get(1)?.parse::<f64>().ok())
                .sum();
            assert_eq!(
                total, expected,
                "{rect} {control} {:?}",
                preview.preview_rows
            );
            let result = import(&bytes, &opts).unwrap();
            let sum: f64 = (0..result.total_rows as u32)
                .filter_map(|r| match result.sheets[0].value(r, 1) {
                    Value::Number(n) => Some(n),
                    _ => None,
                })
                .sum();
            assert_eq!(sum, expected);
        }
    }
}

#[test]
fn m5p2a_1384_pdf_reports_actual_page_count_and_truncation_for_all_ranges() {
    for count in [501, 1001] {
        let bytes = make_pdf(
            (1..=count)
                .map(|n| {
                    text_line(50, 750, "id") + &text_line(150, 750, "value") + &row(700, "inv", n)
                })
                .collect(),
            "",
            None,
        );
        for range in if count == 501 {
            vec!["全部", "all", "*", "1-501", "", "501", "1-500"]
        } else {
            vec!["1001", "1000", "500-1001"]
        } {
            let opts = PdfImportOptions {
                page_range: range.into(),
                ..Default::default()
            };
            let p = inspect(&bytes, &opts).unwrap();
            let single = range.parse::<usize>().ok();
            assert_eq!(p.total_pages, count);
            let cut = single.is_none() && range != "1-500";
            assert_eq!(
                p.warnings.iter().any(|s| s.contains("500")),
                cut,
                "{range} {:?}",
                p.warnings
            );
            assert_eq!(
                p.selected_pages.len(),
                if single.is_some() { 1 } else { 500 }
            );
            let r = import(&bytes, &opts).unwrap();
            let last = p.selected_pages.last().unwrap() + 1;
            assert_eq!(
                last,
                single.unwrap_or(if range == "500-1001" { 999 } else { 500 })
            );
            assert_eq!(
                r.sheets[0].value(r.total_rows as u32 - 1, 1),
                Value::Number(last as f64)
            );
        }
    }
}

#[test]
fn m5p2a_1386_group4_raster_contains_real_pixels_and_rejects_invalid_streams() {
    // CCITT Group 4, 32 entirely white lines. Vertical zero against identical reference, then EOFB.
    let mut coded = vec![0xff; 4];
    coded.extend([0x00, 0x10, 0x01]);
    let mut fax = fax::encoder::Encoder::new(fax::VecWriter::new());
    for y in 0..32 {
        fax.encode_line(
            (0..128).map(|x| {
                if x < y {
                    fax::Color::Black
                } else {
                    fax::Color::White
                }
            }),
            128,
        )
        .unwrap();
    }
    let triangle = fax.finish().unwrap().finish();
    for (tag, params, bytes) in [
        (
            "triangle",
            "/Filter /CCF /DecodeParms << /K -1 /Columns 128 >>",
            triangle.clone(),
        ),
        (
            "inverse",
            "/Filter /CCF /Decode [1 0] /DecodeParms << /K -1 /Columns 128 /BlackIs1 true >>",
            triangle,
        ),
        ("plain", "", vec![255; 512]),
        ("deflate", "/Filter /FlateDecode", pack(&vec![255; 512])),
        (
            "ccitt",
            "/Filter /CCITTFaxDecode /DecodeParms << /Columns 128 /Rows 32 /K -1 /BlackIs1 false >>",
            coded,
        ),
    ] {
        let b = scan(params, vec![bytes]);
        assert_eq!(
            inspect(&b, &Default::default()).unwrap().scanned_pages,
            vec![0]
        );
        let r = extract_page_raster_image(&b, 0, None).unwrap();
        let mut i = 8;
        let mut pix = vec![];
        while i + 12 <= r.bytes.len() {
            let n = u32::from_be_bytes(r.bytes[i..i + 4].try_into().unwrap()) as usize;
            if &r.bytes[i + 4..i + 8] == b"IDAT" {
                pix.extend(&r.bytes[i + 8..i + 8 + n]);
            }
            i += n + 12;
        }
        let mut raw = vec![];
        flate2::read::ZlibDecoder::new(&pix[..])
            .read_to_end(&mut raw)
            .unwrap();
        assert!(raw.chunks(129).all(|line| line[0] == 0));
        let white = raw.iter().filter(|&&p| p == 255).count();

        if matches!(tag, "triangle" | "inverse") {
            assert_eq!(white, 4096 - 496);
            for (y, line) in raw.chunks_exact(129).enumerate() {
                assert!(line[1..1 + y].iter().all(|&p| p == 0));
                assert!(line[1 + y..].iter().all(|&p| p == 255));
            }
        } else {
            assert_eq!(white, 4096, "{tag}");
        }
    }
    for (params, data) in [
        ("/K -1 /Columns 128", vec![0; 2]),
        ("/K -1 /Columns 128", vec![0, 16, 1]),
        ("/K -1 /Columns 128 /EncodedByteAlign true", vec![255; 512]),
        ("/K 1 /Columns 128", vec![255; 512]),
        ("/K -1 /Columns 2000", vec![255; 512]),
    ] {
        let b = scan(
            &format!("/Filter /CCITTFaxDecode /DecodeParms << {params} /Rows 32 >>"),
            vec![data],
        );
        assert!(extract_page_raster_image(&b, 0, None).is_err(), "{params}");
    }
}

#[test]
fn m5p2a_1387_department_names_are_not_numeric_id_codes() {
    for text in [
        "财务管理中心",
        "财务管理部",
        "00000000000000000X",
        "12345678912345678x",
    ] {
        for smart in [true, false] {
            assert_eq!(
                smart_parse_pdf_cell(text, smart, DateSystem::D1900).value,
                Value::text(text)
            );
        }
    }
}
