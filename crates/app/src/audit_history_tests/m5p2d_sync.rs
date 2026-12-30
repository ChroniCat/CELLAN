#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_404_blocked_spill_and_audit_use_same_snapshot() {
    use sheetcore::audit::AuditSeverity;
    let env = crate::test_env::TestEnv::new("sync_audit_spill");
    env.sc("SC_AUTO_SHARE", "0");
    for (n, manual) in [(2, true), (3, true), (3, false)] {
        let mut a = audited(&env, &format!("audit-{n}-{manual}.xlsx"), 0);
        a.app.autosave = false;
        a.doc.collab.auto_share = false;
        assert!(a.net.is_none());
        let ctx = egui::Context::default();
        let path = a.wb.path.clone().unwrap();
        type_in(&mut a, 0, 0, &format!("=SEQUENCE({n})"));
        wait(
            &mut a,
            "calculate",
            |a| a.tasks.recalc_pending(),
            |a| {
                a.poll_silent_recalc();
                a.start_silent_recalc(&ctx);
            },
        );
        save(&mut a);
        if n == 3 {
            assert_eq!(a.wb.sheet(0).value(2, 0), Value::Number(3.));
        }
        if manual {
            a.ribbon_action("CalcManual", &ctx);
        }
        assert_eq!(a.wb.calc_manual, manual);
        type_in(&mut a, 1, 0, "99");
        for pass in 0..2 {
            save(&mut a);
            let b = sheetcore::xlsx::load(&path).unwrap();
            assert_eq!(b.sheet(0).value(1, 0), Value::Number(99.));
            assert_eq!(b.sheet(0).value(2, 0), Value::Empty);
            let log = b.audit.log.as_ref().unwrap();
            let ver = log.verify_against_workbook(&b);
            assert_eq!(
                ver.severity,
                AuditSeverity::Verified,
                "{n} pass {pass}: {:?}",
                ver.issues
            );
            let last = log.commits.last().unwrap();
            assert!(!last.cells.iter().any(|change| change.row == 2
                && change.col == 0
                && matches!(change.after,sheetcore::audit::AuditSnap::Num(v) if v==3.)));
        }
    }
}
