#![cfg(test)]

use super::*;
use monty::ReplProgress;
use monty_types::{DateTimeSource, PrintWriter};

#[test]
fn m5p2a_l_851_scripts_use_the_workbook_clock_unless_a_zone_is_specified() {
    let _env = crate::test_env::TestEnv::new("script-day");
    for (unix_seconds, offset, day, hour, utc) in [
        (1767198600, 28800, "2026-01-01", 0, "2025-12-31"),
        (1767231000, -18000, "2025-12-31", 20, "2026-01-01"),
        (1767268800, 0, "2026-01-01", 12, "2026-01-01"),
    ] {
        sheetcore::formula::functions::with_clock_at(unix_seconds, offset, || {
            let mut policy = script_policy();
            policy.datetime = DateTimeSource::Fixed {
                unix_seconds,
                microsecond: 0,
            };
            for expr in [
                format!("date.today().isoformat() == '{day}'"),
                format!("datetime.now().hour == {hour}"),
                format!("datetime.now(timezone.utc).date().isoformat() == '{utc}'"),
            ] {
                let source = format!("from datetime import date, datetime, timezone\n{expr}");
                let current = match new_repl().with_os_policy(policy.clone()).feed_start(
                    &source,
                    Vec::new(),
                    PrintWriter::Disabled,
                ) {
                    Ok(ReplProgress::Complete { value, .. }) => value.as_ref().as_bool(),
                    _ => None,
                };
                assert_eq!(current, Some(true), "{offset}: {expr}");
            }
        });
    }
}
