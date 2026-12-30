use super::*;
use crate::{Cell, Value};

fn amounts(columns: bool, title: (u32, u32), end: u32) -> Workbook {
    let mut wb = Workbook::new_blank();
    let s = wb.sheet_mut(0);
    for i in [0, 1, 2, 3, 19, 20, 21] {
        let (r, c) = if columns { (0, i) } else { (i, 0) };
        s.set(
            r,
            c,
            Cell {
                value: Value::Number((i + 1) as f64 * 500.),
                formula: None,
            },
        );
    }
    if columns {
        s.page.title_cols = Some(title);
        s.page.replace_print_area(Some((0, 0, 0, end)));
    } else {
        s.page.title_rows = Some(title);
        s.page.replace_print_area(Some((0, 0, end, 0)));
    }
    s.page_dirty = true;
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("titles.xlsx");
    crate::xlsx::save(&f, &wb).unwrap();
    crate::xlsx::load(&f).unwrap()
}

fn pages(wb: &Workbook) -> Layout {
    paginate(wb.sheet(0), &effective_page_setup(wb, 0))
}
fn numbers(wb: &Workbook) -> Vec<Vec<u32>> {
    let l = pages(wb);
    (0..l.pages.len())
        .map(|p| {
            page_ops(wb, 0, &l, p)
                .texts
                .into_iter()
                .filter_map(|x| x.text.parse().ok())
                .collect()
        })
        .collect()
}

fn pdf(wb: &Workbook) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("pages.pdf");
    let font = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf");
    let count = export_pdf(wb, 0, &file, &font).unwrap();
    assert_eq!(count, pages(wb).pages.len());
    std::fs::read(file).unwrap()
}

#[test]
fn m4_1275_titles_beyond_print_area_never_add_an_outside_value() {
    for cols in [true, false] {
        let w = amounts(cols, (19, 21), 1);
        assert_eq!(numbers(&w), [vec![500, 1000]]);
        let report =
            crate::pdf_import::inspect_pdf(&pdf(&w), &Default::default(), &Default::default())
                .unwrap();
        assert!(!report.preview_rows.concat().join(" ").contains("10000"));
        assert_eq!(numbers(&amounts(cols, (2, 3), 2)), [vec![500, 1000, 1500]]);
    }
}

#[test]
fn m4_1276_middle_title_keeps_leading_amounts_and_repeats_only_on_following_pages() {
    for cols in [true, false] {
        let mut w = amounts(cols, (2, 2), 3);
        assert_eq!(numbers(&w), [vec![500, 1000, 1500, 2000]]);
        let p = &mut w.sheet_mut(0).page;
        if cols {
            p.col_breaks = vec![3]
        } else {
            p.row_breaks = vec![3]
        };
        assert_eq!(numbers(&w), [vec![500, 1000, 1500], vec![1500, 2000]]);
        assert_eq!(numbers(&amounts(cols, (2, 2), 2)), [vec![500, 1000, 1500]]);
        assert_eq!(
            numbers(&amounts(cols, (0, 0), 3)),
            [vec![500, 1000, 1500, 2000]]
        );
    }
}

fn picture(rect: PrintRect) -> crate::pic::Picture {
    let bytes = include_bytes!("../../../../assets/icons/excel/Middle.png");
    crate::pic::Picture {
        rect,
        part: "xl/media/logo.png".into(),
        data: Some(std::sync::Arc::new(bytes.to_vec())),
        ..Default::default()
    }
}

#[test]
fn m4_1256_title_image_repeats_and_crossing_picture_reaches_both_pages() {
    let mut w = Workbook::new_blank();
    let s = w.sheet_mut(0);
    s.page.replace_print_area(Some((0, 0, 29, 3)));
    s.page.title_rows = Some((0, 0));
    s.page.row_breaks = vec![10, 20];
    s.pictures.push(picture((0, 0, 1, 1)));
    let l = pages(&w);
    assert_eq!(l.pages.len(), 3);
    for i in 0..3 {
        assert_eq!(page_ops(&w, 0, &l, i).images.len(), 1, "page {i}");
    }
    let b = pdf(&w);
    assert!(b.windows(15).any(|x| x == b"/Subtype /Image"));
    // Tiny image-only pages keep uncompressed content streams in this writer.
    assert_eq!(String::from_utf8_lossy(&b).matches(" Do Q").count(), 3);
    w.sheet_mut(0).pictures[0].rect = (7, 0, 13, 1);
    let counts: Vec<_> = (0..3)
        .map(|i| page_ops(&w, 0, &l, i).images.len())
        .collect();
    assert_eq!(counts, [1, 1, 0]);
    let b = pdf(&w);
    let stream = String::from_utf8_lossy(&b);
    assert_eq!(stream.matches(" Do Q").count(), 2);
    let slice = |p| {
        let ops = page_ops(&w, 0, &l, p);
        let (_, y, _, h, ..) = ops.images[0];
        let [x0, y0, cw, ch] = ops.image_transforms[0].clip.unwrap();
        assert!(stream.contains(&format!("{x0:.2} {y0:.2} {cw:.2} {ch:.2} re W n")));
        ((y0 - y) / h, (y0 + ch - y) / h)
    };
    let first = slice(0);
    let second = slice(1);
    assert!((first.1 - 1.).abs() < 0.001 && second.0.abs() < 0.001);
    assert!(
        (first.0 - second.1).abs() < 0.001,
        "image pieces overlap or have a gap"
    );
}

#[test]
fn m4_1257_oversized_explicit_areas_keep_only_in_scope_images() {
    let mut w = Workbook::new_blank();
    let s = w.sheet_mut(0);
    s.set(
        0,
        0,
        Cell {
            value: Value::Number(1.),
            formula: None,
        },
    );
    s.pictures.push(picture((2, 2, 4, 4)));
    s.pictures.push(picture((12, 7, 14, 8)));
    for end in [19, 99_999, 100_000, 1_048_575] {
        w.sheet_mut(0).page.replace_print_area(Some((0, 0, end, 4)));
        let l = pages(&w);
        assert_eq!(page_ops(&w, 0, &l, 0).images.len(), 1, "last row {end}");
        if end >= 100_000 {
            assert!(l.pages[0].rows.1 < 12);
        }
    }
    let b = pdf(&w);
    assert!(b.windows(15).any(|x| x == b"/Subtype /Image"));
    w.sheet_mut(0).pictures[0].rect = (2, 0, 4, 1);
    for end in [499_999, 500_000] {
        w.sheet_mut(0).page.replace_print_area(Some((0, 0, end, 0)));
        let l = pages(&w);
        assert_eq!(
            l.pages.last().unwrap().rows.1,
            if end == 499_999 { end } else { 4 }
        );
        assert_eq!(page_ops(&w, 0, &l, 0).images.len(), 1);
    }
    w.sheet_mut(0).page.draft = true;
    assert!(page_ops(&w, 0, &pages(&w), 0).images.is_empty());
}

#[test]
fn m4_1272_sparkline_in_empty_tail_cell_extends_default_bounds() {
    for (r, c) in [(0, 3), (1, 0)] {
        let mut w = Workbook::new_blank();
        let s = w.sheet_mut(0);
        for (i, n) in [100., 102., 101.].into_iter().enumerate() {
            s.set(
                0,
                i as u32,
                Cell {
                    value: Value::Number(n),
                    formula: None,
                },
            );
        }
        s.sparklines.push(crate::sparkline::Sparkline {
            r,
            c,
            rect: (0, 0, 0, 2),
            ..Default::default()
        });
        let pts = |wb: &Workbook| {
            page_ops(wb, 0, &pages(wb), 0)
                .stroke_polys
                .into_iter()
                .map(|p| p.pts)
                .collect::<Vec<_>>()
        };
        let auto = pts(&w);
        assert_eq!(auto.len(), 1);
        let file = pdf(&w);
        let data = String::from_utf8_lossy(&file);
        let (x, y) = auto[0][0];
        assert!(data.contains(&format!("1 J 1 j {x:.2} {y:.2} m ")));
        w.sheet_mut(0)
            .page
            .replace_print_area(Some((0, 0, r, c.max(2))));
        assert_eq!(auto, pts(&w));
        w.sheet_mut(0).page.replace_print_area(Some((0, 0, 0, 2)));
        assert!(pts(&w).is_empty());
    }
}

#[test]
fn m4_1475_imported_group_and_independent_shape_keep_separate_labels_in_pdf() {
    use crate::textbox::{self as tb, TextBox};
    let mut w = Workbook::new_blank();
    let s = w.sheet_mut(0);
    let mk = |id, row, name: &str| TextBox {
        id,
        name: name.into(),
        text: name.into(),
        from: (0, 0, row, 0),
        to: (5, 0, row + 5, 0),
        ..Default::default()
    };
    s.page.replace_print_area(Some((0, 0, 14, 6)));
    s.page_dirty = true;
    s.set(14, 6, Cell { value: Value::Number(99.), formula: None });
    s.textboxes = vec![mk(1, 0, "Other"), mk(2, 8, "Group")];
    s.textboxes_dirty = true;
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("group.xlsx");
    crate::xlsx::save(&f, &w).unwrap();
    let mut xml = tb::new_drawing_xml(&w.sheet(0).textboxes);
    let first = xml.rfind("<xdr:sp ").unwrap();
    let end = xml.rfind("<xdr:clientData").unwrap();
    let item = |id, v, label: &str| {
        format!(
            r#"<xdr:sp><xdr:nvSpPr><xdr:cNvPr id="{id}" name="S{id}"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr><a:xfrm><a:off x="{v}" y="{v}"/><a:ext cx="40" cy="40"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></xdr:spPr><xdr:txBody><a:bodyPr/><a:p><a:r><a:t>{label}</a:t></a:r></a:p></xdr:txBody></xdr:sp>"#
        )
    };
    let group = format!(
        r#"<xdr:grpSp><xdr:nvGrpSpPr><xdr:cNvPr id="2" name="G"/><xdr:cNvGrpSpPr/></xdr:nvGrpSpPr><xdr:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="100" cy="100"/><a:chOff x="0" y="0"/><a:chExt cx="100" cy="100"/></a:xfrm></xdr:grpSpPr>{}{}</xdr:grpSp>"#,
        item(3, 0, "Left25"),
        item(4, 60, "Right71")
    );
    xml.replace_range(first..end, &group);
    crate::fixups::write_parts(&f, &[("xl/drawings/drawing1.xml".into(), xml.into_bytes())])
        .unwrap();
    let w = crate::xlsx::load(&f).unwrap();
    assert_eq!(w.sheet(0).display_shapes.len(), 2);
    let o = page_ops(&w, 0, &pages(&w), 0);
    let find = |label: &str| {
        o.texts
            .iter()
            .find(|t| t.text == label)
            .unwrap_or_else(|| panic!("missing {label}"))
    };
    assert!(find("Left25").x < find("Right71").x);
    assert!(find("Other").baseline > find("Left25").baseline);
    let report =
        crate::pdf_import::inspect_pdf(&pdf(&w), &Default::default(), &Default::default()).unwrap();
    let text = report.preview_rows.concat().join(" ");
    for t in ["Other", "Left25", "Right71", "99"] {
        assert_eq!(o.texts.iter().filter(|v| v.text == t).count(), 1, "{t}");
        assert!(text.contains(t), "{text}");
    }
}
