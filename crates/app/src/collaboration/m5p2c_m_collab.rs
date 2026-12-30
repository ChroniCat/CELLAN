#![cfg(test)]
use super::*;

#[test]
fn m5p2c_1179_leave_delivery_controls_status_and_action_notice() {
    let _env = crate::test_env::TestEnv::new("m5p2c_leave_receipt");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    for (index, (outcome, warning)) in [
        (DeliveryFlushOutcome::Delivered, false),
        (DeliveryFlushOutcome::TimedOut { remaining_ops: 3 }, true),
        (DeliveryFlushOutcome::Disconnected, true),
        (DeliveryFlushOutcome::Rejected, true),
        (DeliveryFlushOutcome::NoSession, false),
    ]
    .into_iter()
    .enumerate()
    {
        let now = index as f64 + 10.;
        app.app.feedback.note_input(now);
        app.show_leave_delivery(&outcome);
        let msg = app.status.clone();
        let notice = app.app.take_action_notice(&msg, now + 0.1);
        assert_eq!(notice.is_some(), warning, "{msg}");
        if let Some(n) = notice {
            assert_eq!(n.level, crate::app_state::StatusLevel::Warn);
            assert_eq!(n.text, msg);
        }
        assert!(app.app.take_action_notice(&msg, now + 0.2).is_none());
    }
}

#[test]
fn m5p2c_694_only_same_document_port_and_success_remove_connection_hint() {
    let _env = crate::test_env::TestEnv::new("m5p2c_port_receipt");
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    let mut net = crate::net::host_for_test(33, "host", "session", "member").0;
    net.port = 7878;
    app.net = Some(net);
    for (request, actual, same, success, clear) in [
        (7878, 7878, true, true, true),
        (7878, 7878, true, false, false),
        (7878, 7878, false, true, false),
        (43999, 43999, true, true, false),
        (7878, 7879, true, true, false),
    ] {
        app.net.as_mut().unwrap().port = actual;
        app.doc.collab.fw_blocked_peer = Some("still waiting".into());
        let (tx, result) = std::sync::mpsc::channel();
        app.remember_firewall_job(crate::app_state::FirewallJob {
            doc_uid: app.doc_uid + u64::from(!same),
            path: None,
            port: request,
            result,
        });
        tx.send(Ok(success)).unwrap();
        app.poll_firewall_job();
        assert_eq!(
            app.doc.collab.fw_blocked_peer.is_none(),
            clear,
            "{}",
            app.status
        );
        if request == 43999 {
            assert!(app.status.contains("43999") && app.status.contains("未覆盖"));
        }
    }
    app.doc.collab.fw_blocked_peer = Some("new room".into());
    let (tx, result) = std::sync::mpsc::channel();
    app.remember_firewall_job(crate::app_state::FirewallJob {
        doc_uid: app.doc_uid,
        path: None,
        port: app.active_net_port(),
        result,
    });
    app.doc.collab.bump_collab_session_epoch();
    tx.send(Ok(true)).unwrap();
    app.poll_firewall_job();
    assert_eq!(app.doc.collab.fw_blocked_peer.as_deref(), Some("new room"));
}

#[cfg(windows)]
#[test]
fn m5p2c_695_nonzero_child_exit_cannot_be_reported_as_success() {
    let _env = crate::test_env::TestEnv::new("m5p2c_status_receipt");
    for (code, expected) in [("0", 0), ("17", 17), ("29", 29), ("$null", 1)] {
        let body = firewall_status_script("synthetic");
        // A local function returns a plain object. No configuration process is launched.
        let body = body.replace("Start-Process netsh", "MockResult synthetic");
        assert!(!body.contains("Start-Process") && !body.contains("netsh"));
        let script =
            format!("function MockResult {{ [pscustomobject]@{{ ExitCode = {code} }} }}\n{body}");
        let status = hidden_console_cmd("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-InputFormat",
                "None",
                "-Command",
                &script,
            ])
            .stdin(std::process::Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(expected));
    }
}
