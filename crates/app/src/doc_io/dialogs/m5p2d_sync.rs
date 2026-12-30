#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_636_open_form_unicode_length_agrees_on_round_trip() {
    let _env = crate::test_env::TestEnv::new("sync_open_form_length");
    use sheetcore::sync::SheetMetaKind;
    for (unit, count, expected) in [
        ("a", 255, true),
        ("文", 85, true),
        ("文", 86, true),
        ("a", 256, false),
        ("文", 255, true),
        ("🍵", 65, true),
        ("🍵", 128, false),
    ] {
        let s = unit.repeat(count);
        assert_eq!(check_open_password(&s, &s).is_ok(), expected);
        assert_eq!(
            SheetMetaKind::ClearOpenPassword { password: s }.valid(0),
            expected,
            "{count} × {unit}"
        );
    }
}
