#![cfg(test)]

use super::*;
use crate::{recent, test_env::TestEnv};

#[test]
fn converting_xls_preserves_unicode_neighbors_and_their_pins() {
    let env = TestEnv::new("recent-convert-unicode");
    let nfc = "Caf\u{e9}";
    let nfd = "Cafe\u{301}";
    for (i, (source, neighbor)) in [(nfd, nfc), (nfc, nfd)].into_iter().enumerate() {
        let dir = env.path(&format!("case-{i}"));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join(format!("{source}.xls"));
        let pinned = dir.join(format!("{neighbor}.XLSX"));
        sheetcore::xls_write::write(&input, &crate::document_tests::book(12.)).unwrap();
        sheetcore::xlsx::save_atomic(&pinned, &crate::document_tests::book(98.)).unwrap();
        let original = std::fs::read(&input).unwrap();
        let other = std::fs::read(&pinned).unwrap();
        let second = dir.join(format!("{neighbor} (2).xlsx"));
        if i == 1 {
            std::fs::write(&second, b"occupied").unwrap();
        }
        recent::touch(&pinned);
        assert!(recent::toggle_pin(&pinned));
        recent::touch(&input);

        let copy = convert_xls(&input, None).unwrap();
        recent::touch(&copy);
        let rows = recent::load_entries();
        assert!(
            rows.iter().any(|row| row.path == pinned && row.pinned),
            "the original pinned workbook disappeared after converting {input:?} to {copy:?}"
        );
        assert_eq!(copy, dir.join(format!("{source} ({}).xlsx", i + 2)));
        assert!(rows.iter().any(|row| row.path == copy && !row.pinned));
        let wb = sheetcore::xlsx::load(&copy).unwrap();
        assert_eq!(wb.sheet(0).value(0, 0), sheetcore::Value::Number(12.));
        assert_eq!(std::fs::read(&input).unwrap(), original);
        assert_eq!(std::fs::read(&pinned).unwrap(), other);
        if i == 1 {
            assert_eq!(std::fs::read(&second).unwrap(), b"occupied");
        }
    }
}

#[test]
fn recent_copy_checks_the_parent_and_requires_a_complete_directory_listing() {
    let env = TestEnv::new("recent-convert-parent");
    let dir = env.path("Cafe\u{301}");
    let peer = env.path("Caf\u{e9}");
    assert!(recent_xlsx_name(&dir, "report").is_err());
    assert!(!dir.exists());

    std::fs::create_dir_all(&dir).unwrap();
    std::fs::create_dir_all(&peer).unwrap();
    let pinned = peer.join("report.xlsx");
    std::fs::write(&pinned, b"other").unwrap();
    recent::touch(&pinned);
    assert!(recent::toggle_pin(&pinned));
    for name in ["report (02).xlsx", "report (+2).xlsx", "report (2).xls", "report (3).xlsx"] {
        std::fs::write(dir.join(name), b"occupied").unwrap();
    }
    assert_eq!(recent_xlsx_name(&dir, "report").unwrap(), "report (2)");
    std::fs::create_dir(dir.join("report (2).xlsx")).unwrap();
    assert_eq!(recent_xlsx_name(&dir, "report").unwrap(), "report (4)");
    assert!(recent_xlsx_name(&pinned, "report").is_err());
    assert_eq!(std::fs::read(&pinned).unwrap(), b"other");
}
