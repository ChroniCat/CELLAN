#![cfg(test)]
//! Reproducible work and output checks. Do not compare wall clock time.
use crate::{
    Cell, Value, Workbook, capacity::expansion_cost::observe, cell_images::CellImage, xlsx,
};
use std::{collections::HashSet, io::Write as _, sync::Arc};

fn packed(bytes: &[u8]) -> Vec<u8> {
    let mut z = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::fast());
    z.write_all(bytes).unwrap();
    z.finish().unwrap()
}

fn asset(i: u32) -> CellImage {
    fn chunk(dst: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
        let mut crc = flate2::Crc::new();
        crc.update(kind);
        crc.update(data);
        dst.extend((data.len() as u32).to_be_bytes());
        dst.extend(kind);
        dst.extend(data);
        dst.extend(crc.sum().to_be_bytes());
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut png, b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
    chunk(
        &mut png,
        b"IDAT",
        &packed(&[0, (i >> 16) as u8, (i >> 8) as u8, i as u8, 78, 67, 45]),
    );
    chunk(&mut png, b"IEND", &[]);
    CellImage {
        data: Arc::new(png),
        ext: "png".into(),
        alt: format!("picture {i}"),
        width: 2,
        height: 1,
    }
}

#[test]
fn m5p2b_1294_parse_and_move_mixed_foreign_anchors_in_a_single_pass() {
    use crate::textbox::{
        TextBox, new_drawing_xml, parse_drawing, parse_foreign_anchors, patch_foreign_anchors,
        rewrite_drawing,
    };
    for n in [32u32, 128, 800] {
        let textboxes: Vec<_> = (1..=n)
            .map(|i| TextBox {
                id: i,
                name: format!("Box {i}"),
                text: format!("Tag {i}"),
                from: (0, 0, i, 0),
                to: (2, 0, i + 1, 0),
                ..Default::default()
            })
            .collect();
        let ordinary = new_drawing_xml(&textboxes);
        let parsed = parse_drawing(&ordinary);
        assert_eq!(parsed.len(), n as usize);
        assert_eq!(
            parse_drawing(&rewrite_drawing(&ordinary, &parsed)).len(),
            n as usize
        );
        let (foreign, work) = observe(None, || parse_foreign_anchors(&ordinary));
        assert!(foreign.is_empty());
        let bytes = work.get("drawing.scan_bytes");
        eprintln!(
            "ordinary anchors={n}, xml={}, visits={bytes}",
            ordinary.len()
        );
        assert!(
            (1..=ordinary.len() * 2).contains(&bytes),
            "ordinary xml={}, scans={bytes}",
            ordinary.len()
        );
        for mixed in [false, true] {
            let mut xml = String::from(
                r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing">"#,
            );
            for i in 0..n {
                let one = mixed && i % 2 == 1;
                let tag = if one {
                    "oneCellAnchor"
                } else {
                    "twoCellAnchor"
                };
                let p = if mixed && i % 3 == 0 { "" } else { "xdr:" };
                let point = |k: &str, r: u32| {
                    format!(
                        "<{p}{k}><{p}col>2</{p}col><{p}colOff>0</{p}colOff><{p}row>{r}</{p}row><{p}rowOff>0</{p}rowOff></{p}{k}>"
                    )
                };
                let tail = if one {
                    format!(r#"<{p}ext cx="80" cy="60"/>"#)
                } else {
                    point("to", i + 1)
                };
                xml.push_str(&format!(
                    "<{p}{tag}>{}{}<{p}cxnSp/><{p}clientData/></{p}{tag}>",
                    point("from", i),
                    tail
                ));
                if mixed {
                    xml.push_str("<xdr:absoluteAnchor/><xdr:other data=\"preserve\"/>");
                }
            }
            xml.push_str("</xdr:wsDr>");
            let (mut anchors, reads) = observe(None, || parse_foreign_anchors(&xml));
            assert_eq!(anchors.len(), n as usize);
            assert_eq!(patch_foreign_anchors(&xml, &anchors), xml);
            for a in &mut anchors {
                a.from.2 += 12;
                if let Some(to) = &mut a.to {
                    to.2 += 12;
                }
            }
            let (out, writes) = observe(None, || patch_foreign_anchors(&xml, &anchors));
            assert_eq!(parse_foreign_anchors(&out), anchors);
            assert_eq!(
                out.matches("<xdr:other data=\"preserve\"/>").count(),
                if mixed { n as usize } else { 0 }
            );
            for cost in [reads, writes] {
                let covered = cost.get("drawing.scan_bytes");
                eprintln!(
                    "anchors={n}, mixed={mixed}, xml={}, visits={covered}",
                    xml.len()
                );
                assert!(
                    (1..=xml.len() * 2).contains(&covered),
                    "mixed={mixed}, bytes={}, submitted={covered}",
                    xml.len()
                );
            }
        }
    }
}

fn categories(n: u32) -> Workbook {
    let mut w = Workbook::new_blank();
    w.cell_images.insert("ID_A".into(), asset(1));
    let s = w.sheet_mut(0);
    for r in 0..n {
        s.set(
            r,
            0,
            Cell {
                formula: Some("=DISPIMG(\"ID_A\",1)".into()),
                value: Value::Empty,
            },
        );
        s.set(
            r,
            1,
            Cell {
                formula: None,
                value: Value::text(if r % 2 == 0 { "Category" } else { "category" }),
            },
        );
    }
    w
}

#[test]
fn m5p2b_1355_export_avoids_repeated_filename_probes_and_keeps_the_first_free_suffix() {
    use crate::image_batch::{ExportOptions, plan_image_export};
    let existing: HashSet<String> = [
        "category.png",
        "category_1.png",
        "category_3.png",
        "category_4.jpg",
    ]
    .map(str::to_owned)
    .into();
    for n in [64u32, 256, 512] {
        let w = categories(n);
        let opts = ExportOptions {
            naming_cols: vec![1],
            ..Default::default()
        };
        let (plan, work) = observe(None, || plan_image_export(&w, 0, &[], &existing, &opts));
        assert_eq!(plan.items.len(), n as usize);
        assert_eq!(plan.dedup_count, n as usize);
        for (i, item) in plan.items.iter().enumerate() {
            let stem = if i % 2 == 0 { "Category" } else { "category" };
            let k = if i == 0 { 2 } else { i + 3 };
            assert_eq!(item.file_name, format!("{stem}_{k}.png"));
        }
        let attempts = work.get("export.suffixes");
        eprintln!("n={n}, attempts={attempts}");
        assert!(
            (n as usize..=n as usize + 2).contains(&attempts),
            "n={n}, attempts={attempts}"
        );
        let plain = plan_image_export(&w, 0, &[], &existing, &ExportOptions::default());
        assert_eq!(plain.items.len(), n as usize);
        assert_eq!(plain.dedup_count, 0);
    }
}

#[test]
fn m5p2b_1399_gallery_and_incremental_saves_append_image_relationships_in_batches() {
    use crate::package_rels;
    const RELS: &str = "xl/_rels/cellimages.xml.rels";
    let dir = tempfile::tempdir().unwrap();
    for (rebuild, reuse) in [(true, true), (true, false), (false, false)] {
        let p = dir.path().join(format!("gallery-{rebuild}-{reuse}.xlsx"));
        let mut w = Workbook::new_blank();
        for n in [8u32, 64, 800] {
            let previous = w.cell_images.len() as u32;
            for i in previous + 1..=n {
                w.cell_images
                    .insert(format!("ID_{i}"), asset(if reuse { 1 } else { i }));
                w.sheet_mut(0).set(
                    i - 1,
                    0,
                    Cell {
                        formula: Some(format!("=DISPIMG(\"ID_{i}\",1)").into()),
                        value: Value::Empty,
                    },
                );
            }
            w.cell_images_dirty = rebuild;
            let (result, work) = observe(None, || xlsx::save_atomic(&p, &w));
            result.unwrap();
            let xml = String::from_utf8(xlsx::read_part(&p, RELS).unwrap()).unwrap();
            let rels = package_rels::parse(&xml).unwrap();
            assert_eq!(rels.len(), if reuse { 1 } else { n as usize });
            let mut ids = HashSet::new();
            let mut package = zip::ZipArchive::new(std::fs::File::open(&p).unwrap()).unwrap();
            for rel in &rels {
                assert!(rel.is_office("image") && ids.insert(&rel.id));
                let media = rel.part(RELS).unwrap();
                assert!(package.by_name(&media).is_ok(), "{media}");
            }
            let loaded = xlsx::load(&p).unwrap();
            assert_eq!(loaded.cell_images.len(), w.cell_images.len());
            for (name, image) in &w.cell_images {
                assert_eq!(loaded.cell_images[name].data, image.data, "{name}");
            }
            let old = work.get("gallery.old_links");
            eprintln!("n={n} rebuild={rebuild} reuse={reuse} revisits={old}");
            if n == 64 {
                record(&p, 1399);
            }
            let expected_min = if rebuild { 0 } else { previous as usize };
            assert!(
                (expected_min..=n as usize).contains(&old),
                "n={n}, rebuild={rebuild}, reuse={reuse}, revisits={old}"
            );
            w = loaded;
        }
    }
}

fn pdf_text_fixture(keys: usize, arrays: usize, pieces: usize) -> Vec<u8> {
    use std::fmt::Write as _;
    assert_eq!(50 % (arrays * pieces), 0);
    let ranges = (0..keys)
        .step_by(256)
        .map(|i| {
            format!(
                "<{:04X}> <{:04X}> <{:04X}>",
                0x4e00 + i,
                0x4e00 + keys.min(i + 256) - 1,
                0x4e00 + i
            )
        })
        .collect::<Vec<_>>();
    let map = format!(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n{} beginbfrange\n{}\nendbfrange\nendcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n",
        ranges.len(),
        ranges.join("\n")
    );
    let segment = format!("<{}> ", "4E59".repeat(50 / arrays / pieces));
    let group = format!("[{}] TJ ", segment.repeat(pieces)).repeat(arrays);
    let mut text = String::new();
    for r in 0..10 {
        writeln!(text, "BT /F1 10 Tf 40 {} Td {group} ET", 1140 - r * 22).unwrap();
    }
    let stream = |s: &str| format!("<< /Length {} >>\nstream\n{s}\nendstream", s.len());
    let objects=[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [6 0 R] /Count 1 >>".into(),
        "<< /Type /Font /Subtype /Type0 /BaseFont /STSong-Light /Encoding /UniGB-UTF16-H /ToUnicode 4 0 R /DescendantFonts [5 0 R] >>".into(),
        stream(&map),
        "<< /Type /Font /Subtype /CIDFontType0 /BaseFont /STSong-Light /CIDSystemInfo << /Registry (Adobe) /Ordering (GB1) /Supplement 5 >> /DW 1000 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 3200 1250] /Resources << /Font << /F1 3 0 R >> >> /Contents 7 0 R >>".into(),
        stream(&text)
    ];
    let mut bytes = b"%PDF-1.5\n%\xe2\xe3\xcf\xd3\n".to_vec();
    let mut offsets = Vec::new();
    for (i, s) in objects.iter().enumerate() {
        offsets.push(bytes.len());
        writeln!(bytes, "{} 0 obj\n{s}\nendobj", i + 1).unwrap();
    }
    let start = bytes.len();
    writeln!(bytes, "xref\n0 8\n0000000000 65535 f ").unwrap();
    for offset in offsets {
        writeln!(bytes, "{offset:010} 00000 n ").unwrap();
    }
    writeln!(
        bytes,
        "trailer\n<< /Size 8 /Root 1 0 R >>\nstartxref\n{start}\n%%EOF"
    )
    .unwrap();
    bytes
}
fn inspect_pdf_groups(
    keys: usize,
    arrays: usize,
    pieces: usize,
) -> (Vec<Vec<String>>, usize, usize) {
    let bytes = pdf_text_fixture(keys, arrays, pieces);
    let (p, work) = observe(None, || {
        crate::pdf_import::inspect_pdf(&bytes, &Default::default(), &Default::default()).unwrap()
    });
    assert_eq!(p.pages.len(), 1);
    assert_eq!(p.pages[0].text_char_count, 500);
    let rows = p.pages.into_iter().next().unwrap().rows;
    assert_eq!(
        rows.iter()
            .flatten()
            .flat_map(|s| s.chars())
            .filter(|c| *c == '乙')
            .count(),
        500
    );
    (rows, work.get("pdf.map_keys"), work.get("pdf.map_copies"))
}

#[test]
fn m5p2b_1381_character_code_widths_are_collected_once_per_font() {
    for keys in [128, 4096] {
        let (one, a, _) = inspect_pdf_groups(keys, 1, 1);
        let (many, b, _) = inspect_pdf_groups(keys, 1, 50);
        eprintln!("{keys} keys, scanned {a} and {b}");
        assert_eq!(one, many);
        assert!(
            (keys..=keys * 2).contains(&a) && (keys..=keys * 2).contains(&b),
            "{keys} keys, 10 strings walked {a} keys, 500 strings walked {b}"
        );
    }
}

#[test]
fn m5p2b_1388_text_arrays_borrow_the_cached_cmap_without_copying_it() {
    for keys in [128, 4096] {
        let (one, _, a) = inspect_pdf_groups(keys, 1, 50);
        let (many, _, b) = inspect_pdf_groups(keys, 50, 1);
        eprintln!("{keys} keys, copies {a} and {b}");
        assert_eq!(one, many);
        assert_eq!(
            (a, b),
            (0, 0),
            "{keys} keys, copy counts for 10 and 500 arrays"
        );
    }
}

#[test]
fn m5p2b_1385_pdf_pages_reference_only_images_used_on_that_page() {
    use crate::pdf::{Doc, Font, PdfImage};
    let font = Font::parse_static(include_bytes!(
        "../../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf"
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    for unique in [false, true] {
        let mut sizes = Vec::new();
        for n in [12u32, 24, 48, 100, 200] {
            let p = dir.path().join(format!("images-{unique}-{n}.pdf"));
            let mut doc = Doc::new(font.clone());
            for i in 0..n {
                let id = if unique { i } else { 0 };
                let name = format!("ImCell{id:064X}");
                doc.add_image(PdfImage {
                    name: name.clone(),
                    width: 2,
                    height: 1,
                    colors: 3,
                    dct: false,
                    data: packed(&[0, 1, id as u8, 15, 0, 0]),
                });
                doc.add_page(560., 820.);
                let page = doc.page_mut();
                if i % 2 == 0 {
                    page.image(&name, 10., 20., 150., 75.);
                } else {
                    page.image_transformed(
                        &name,
                        10.,
                        20.,
                        150.,
                        75.,
                        Some([0., 0.1, 0., 0.]),
                        15.,
                        true,
                        false,
                    );
                }
                if i % 3 == 0 {
                    for _ in 0..24 {
                        page.image(&name, 10., 20., 50., 25.);
                    }
                }
                doc.finish_page();
            }
            doc.add_page(10., 10.);
            doc.finish_page();
            doc.write(&p).unwrap();
            let bytes = std::fs::read(&p).unwrap();
            sizes.push(bytes.len());
            eprintln!("n={n} unique={unique} bytes={}", bytes.len());
            if n == 48 {
                record(&p, 1385);
            }
            let pdf = String::from_utf8_lossy(&bytes);
            let pages: Vec<_> = pdf
                .lines()
                .filter(|line| line.contains("/Type /Page "))
                .collect();
            assert_eq!(pages.len(), n as usize + 1);
            assert_eq!(
                pdf.matches("/Subtype /Image ").count(),
                if unique { n as usize } else { 1 }
            );
            for (i, header) in pages.iter().enumerate() {
                if i == n as usize {
                    assert!(
                        !header.contains("/ImCell"),
                        "blank page copied the image catalog"
                    );
                } else {
                    let id = if unique { i } else { 0 };
                    assert!(header.contains(&format!("/ImCell{id:064X} ")));
                    assert_eq!(
                        header.matches("/ImCell").count(),
                        1,
                        "unique={unique}, page={i}"
                    );
                }
            }
        }
        assert!(
            sizes[4] - sizes[3] <= (sizes[3] - sizes[2]) * 3,
            "{sizes:?}"
        );
        let first = sizes[1] - sizes[0];
        let second = sizes[2] - sizes[1];
        assert!(second <= first * 3, "image resource growth: {sizes:?}");
    }
}

#[test]
fn m5p2b_1355_cancel_during_row_planning_or_a_dense_suffix_chain_returns_no_partial_plan() {
    use crate::image_batch::{ExportOptions, plan_image_export_cancellable};
    use std::cell::Cell as Counter;
    let w = categories(1024);
    let opts = ExportOptions {
        naming_cols: vec![1],
        ..Default::default()
    };
    let checks = Counter::new(0usize);
    for stop in [1, 10, 1100] {
        checks.set(0);
        let plan = plan_image_export_cancellable(&w, 0, &[], &Default::default(), &opts, &|| {
            let n = checks.get() + 1;
            checks.set(n);
            n >= stop
        });
        assert!(plan.is_none(), "stopped at {stop}");
        assert_eq!(checks.get(), stop);
    }
    let names: HashSet<_> = (1..=512)
        .map(|i| format!("category_{i}.png"))
        .chain(std::iter::once("category.png".into()))
        .collect();
    let one = categories(1);
    checks.set(0);
    let (plan, work) = observe(None, || {
        plan_image_export_cancellable(&one, 0, &[], &names, &opts, &|| {
            checks.set(checks.get() + 1);
            checks.get() >= 600
        })
    });
    assert!(plan.is_none());
    assert!((1..512).contains(&work.get("export.suffixes")));
    let ok = plan_image_export_cancellable(&one, 0, &[], &names, &opts, &|| false).unwrap();
    assert_eq!(ok.items[0].file_name, "Category_513.png");
}

#[test]
fn m5p2b_1294_anchor_edits_ignore_comment_text_and_preserve_unknown_xml() {
    use crate::textbox::{parse_foreign_anchors, patch_foreign_anchors};
    let real = "<oneCellAnchor><from><col>0</col><colOff>0</colOff><row>3</row><rowOff>0</rowOff></from><cxnSp/></oneCellAnchor>";
    let comment = format!("<!--{real}-->");
    let xml = format!("\u{feff}<wsDr>{comment}<other/>{real}<tail/></wsDr>");
    let mut records = parse_foreign_anchors(&xml);
    assert_eq!(records.len(), 1);
    records[0].from.2 = 44;
    let out = patch_foreign_anchors(&xml, &records);
    assert!(out.starts_with(&format!("\u{feff}<wsDr>{comment}<other/>")));
    assert!(out.ends_with("<tail/></wsDr>"));
    assert_eq!(parse_foreign_anchors(&out), records);
}

#[test]
fn m5p2b_1399_existing_relationship_ids_are_reserved_without_prefix_confusion() {
    use crate::package_rels::{self, Rel};
    const PART: &str = "xl/_rels/cellimages.xml.rels";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("incremental.xlsx");
    let mut w = Workbook::new_blank();
    w.cell_images.insert("ID_1".into(), asset(1));
    xlsx::save_atomic(&path, &w).unwrap();
    let read = || String::from_utf8(xlsx::read_part(&path, PART).unwrap()).unwrap();
    let src = read();
    let target = package_rels::parse(&src).unwrap()[0].target.clone();
    let reserved = [
        Rel::office("rIdCellan2", "image", &target),
        Rel::office("rIdCellan30", "image", &target),
    ];
    let adjusted = package_rels::append(&src, &reserved).unwrap();
    crate::patch::append_entry(&path, PART, adjusted.as_bytes()).unwrap();
    let mut loaded = xlsx::load(&path).unwrap();
    loaded.cell_images.insert("ID_2".into(), asset(2));
    loaded.cell_images_dirty = false;
    crate::cell_images::write_workbook(&path, &loaded).unwrap();
    let links = package_rels::parse(&read()).unwrap();
    assert_eq!(links.len(), 4);
    for rel in reserved {
        assert!(links.contains(&rel));
    }
    assert!(
        links
            .iter()
            .any(|r| r.id == "rIdCellan3" && r.target != target)
    );
    let saved = xlsx::load(&path).unwrap();
    for id in ["ID_1", "ID_2"] {
        assert_eq!(saved.cell_images[id].data, loaded.cell_images[id].data);
    }
}

fn record(p: &std::path::Path, number: u32) {
    if let Some(dir) = std::env::var_os("CELLAN_P2B_JOBS_SAMPLES") {
        let target = std::path::Path::new(&dir).join(format!(
            "{number}-{}",
            p.file_name().unwrap().to_string_lossy()
        ));
        std::fs::copy(p, target).unwrap();
    }
}

#[test]
fn m5p2b_1385_raw_page_operators_keep_image_links_before_and_after_compression() {
    use crate::pdf::{Doc, Font, PdfImage};
    let font = Font::parse_static(include_bytes!(
        "../../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf"
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inline.pdf");
    let mut doc = Doc::new(font);
    for i in 0..2 {
        doc.add_page(10., 10.);
        doc.page_mut()
            .ops
            .push_str(&format!("q /Photo{i}\n Do Q\n").repeat(if i == 0 { 1 } else { 256 }));
        doc.finish_page();
        assert_eq!(doc.page_mut().is_compressed(), i == 1);
        doc.add_image(PdfImage {
            name: format!("Photo{i}"),
            width: 1,
            height: 1,
            colors: 3,
            dct: false,
            data: packed(&[0, 0, 0]),
        });
    }
    doc.write(&path).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let text = String::from_utf8_lossy(&bytes);
    let pages: Vec<_> = text
        .lines()
        .filter(|l| l.contains("/Type /Page "))
        .collect();
    assert_eq!(pages.len(), 2);
    for (i, page) in pages.iter().enumerate() {
        assert!(page.contains(&format!("/Photo{i} ")), "{page}");
        assert_eq!(page.matches("/Photo").count(), 1);
    }
}
