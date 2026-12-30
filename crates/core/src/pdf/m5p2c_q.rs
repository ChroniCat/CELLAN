#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1389_glyph_aliases_keep_distinct_unicode_on_every_export() {
    fn font() -> crate::pdf::Font {
        crate::pdf::Font::parse_static(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf"
        )))
        .unwrap()
    }
    let dir = tempfile::tempdir().unwrap();
    for i in 0..4 {
        let f = font();
        assert!(f.has_char('·') && f.has_char('・'));
        assert_eq!(f.gid('·'), f.gid('・'));
        let mut d = Doc::new(f);
        d.add_page(560., 820.);
        let ordered = if i % 2 == 0 {
            ["Q·Z", "Q・Z", "Q·・Z"]
        } else {
            ["Q・Z", "Q·Z", "Q・·Z"]
        };
        for (j, v) in ordered.iter().enumerate() {
            d.draw_text_auto(50., 700. - j as f32 * 80., 10., v, [0; 3], false, false, 0., 1.);
        }
        let path = dir.path().join(format!("{i}.pdf"));
        d.write(&path).unwrap();
        let bytes = std::fs::read(path).unwrap();
        let preview = crate::pdf_import::inspect_pdf(&bytes, &Default::default(), &Default::default()).unwrap();
        let all = preview.preview_rows.into_iter().flatten().collect::<String>();
        for expected in ordered {
            assert!(all.contains(expected), "{expected:?} in {all:?}");
        }
    }
}
