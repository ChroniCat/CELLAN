#![cfg(test)]

use super::*;
#[test]
fn saving_different_preferences_in_two_windows_preserves_both_edits() {
    let _env = crate::test_env::TestEnv::new("prefs-windows");
    let mut init = UiPrefs::default();
    init.autosave = true;
    init.stat_mask = 1;
    init.save();
    let mut a = UiPrefs::load();
    let mut b = a.clone();
    a.autosave = false;
    a.save();
    assert!(!UiPrefs::load().autosave);
    b.stat_mask = 3;
    b.save();
    let result = UiPrefs::load();
    assert_eq!((result.autosave, result.stat_mask), (false, 3));
    a.user_name = "Renamed".into();
    a.save();
    let c = UiPrefs::load();
    assert_eq!(
        (c.autosave, c.stat_mask, c.user_name.as_str()),
        (false, 3, "Renamed")
    );
    b.stat_mask = 1;
    b.save();
    assert_eq!(UiPrefs::load().stat_mask, 1);
}
