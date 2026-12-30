#![cfg(test)]
use super::*;

#[test]
fn m5p2c_646_auto_names_skip_holes_and_manual_duplicates_do_not_enter_plan() {
    let _env = crate::test_env::TestEnv::new("m5p2c_range_names");
    for (en, stem) in [(true, "Range"), (false, "区域")] {
        let ranges = [1, 3].map(|n| {
            sheetcore::protection::ProtectedRange::new(format!("{stem}{n}"), vec![(n, 0, n, 0)], "")
        });
        let name = editable_range_name(&ranges, " ", en).unwrap();
        assert!(!ranges.iter().any(|r| r.title == name));
        assert!(editable_range_name(&ranges, &format!(" {stem}3 "), en).is_err());
        assert_eq!(
            editable_range_name(&ranges, "  different ", en).unwrap(),
            "different"
        );
    }
}
