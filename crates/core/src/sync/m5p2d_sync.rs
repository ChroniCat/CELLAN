#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_645_shared_range_title_round_trips_in_request_and_result() {
    for (unit, count, ok) in [
        ("文", 85, true),
        ("文", 86, true),
        ("a", 255, true),
        ("a", 256, false),
        ("文", 255, true),
        ("🍵", 65, true),
        ("🍵", 255, true),
        ("🍵", 256, false),
    ] {
        let title = unit.repeat(count);
        assert_eq!(crate::cell_shift_patch::valid_excel_label(&title), ok);
        let req = Msg::RangeUnlockReq {
            site: 1,
            sheet: 0,
            title: title.clone(),
            password: String::new(),
        };
        let reply = Msg::RangeUnlockResult {
            sheet: 0,
            title,
            granted: false,
            reason: "denied".into(),
        };
        assert_eq!(req.is_within_limits(), ok, "{count} × {unit}");
        assert_eq!(reply.is_within_limits(), ok, "{count} × {unit}");
    }
}
