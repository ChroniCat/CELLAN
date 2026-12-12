// Included only by test-stability-interop.ps1 in each exported net.rs.
// A port number and a completion signal are the only file-based coordination.
// All workbook contents and protocol information must come through the real peers.
use crate::SheetApp;
use sheetcore::model::{Cell, Value};
use sheetcore::sync::{Cursor, Peer, PROTOCOL_GEN_CURRENT, PROTOCOL_GEN_MIN_SUPPORTED};
use std::time::{Duration, Instant};

fn until(app: &mut SheetApp, stage: &str, done: impl Fn(&SheetApp) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        app.poll_net();
        if done(app) {
            return;
        }
        assert!(Instant::now() < deadline, "{stage} timed out, status={}", app.status);
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn edit(app: &mut SheetApp, col: u32, n: i32) {
    app.sel = (0, col);
    app.sel_end = app.sel;
    app.begin_edit(Some(n.to_string()));
    assert!(app.commit_edit(None), "edit failed, status={}", app.status);
    assert_eq!(app.wb.sheet(0).value(0, col), Value::Number(f64::from(n)));
}

#[test]
fn exchange() {
    let env = crate::test_env::TestEnv::new("stability-interop");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let dir = std::path::PathBuf::from(std::env::var_os("CELLAN_INTEROP_DIR").unwrap());
    let role = std::env::var("CELLAN_INTEROP_ROLE").unwrap();
    let generation = std::env::var("CELLAN_INTEROP_GEN").unwrap().parse::<u16>().unwrap();
    let expected = match generation {
        6 => 7,
        7 => 6,
        _ => panic!("unexpected protocol generation {generation}"),
    };
    assert_eq!(PROTOCOL_GEN_CURRENT, generation);
    assert_eq!(PROTOCOL_GEN_MIN_SUPPORTED, generation - 1);

    let mut app = SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app.app.autosave = false;
    app.app.my_name = role.clone();
    app.wb = sheetcore::Workbook::new_blank();
    let doc = "interop.xlsx";
    let port_file = dir.join("port");
    let received = dir.join("guest-received");
    let observed = match role.as_str() {
        "host" => {
            app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Number(11.), formula: None });
            let sheet = app.wb.sheet_mut(0);
            for (row, n) in [(0, 9.), (1, 2.)] {
                sheet.set(row, 3, Cell { value: Value::Number(n), formula: None });
            }
            if generation == 6 {
                // An old host must still accept a value sort on formatted cells.
                use sheetcore::cf::{CfBlock, CfKind, CfRule, Dxf};
                sheet.cf.dxfs.push(Dxf { fill: Some([230, 10, 20]), ..Default::default() });
                sheet.cf.blocks.push(CfBlock {
                    ranges: vec![(0, 3, 1, 3)],
                    rules: vec![CfRule { priority: 1, stop: true,
                        kind: CfKind::Expr { formula: "D1>5".into(), dxf: 0 } }],
                    pivot: false,
                });
            }
            app.recalc_all_and_deps_adaptive();
            let (net, port) = super::host_for_test(1, "host", doc, "interop-test");
            let mut peer = Peer::new(1);
            peer.seed_workbook(&app.wb);
            net.seed_snapshot(&peer, &app.wb, Cursor {
                site: 1, name: role.clone(), color: 1, sheet: 0, row: 0, col: 0,
                end_row: None, end_col: None,
            });
            app.net = Some(net);
            app.doc.collab.peer = Some(peer);
            app.doc.collab.joined_doc = true;
            app.undo.begin_host_history(1);
            std::fs::write(dir.join("port.pending"), port.to_string()).unwrap();
            std::fs::rename(dir.join("port.pending"), &port_file).unwrap();

            until(&mut app, "guest edit B1", |a| a.wb.sheet(0).value(0, 1) == Value::Number(42.));
            let net = app.net.as_ref().unwrap();
            assert!(net.supports_peer_eq_meta() && net.supports_sheet_filter_sync());
            let actual = {
                let host = net.shift_host.as_ref().unwrap();
                let roster = super::lock_unpoison(&host.roster);
                let (connection, caps) = roster.peer_caps.get(&2).expect("guest capabilities");
                assert_eq!(*connection, roster.peers.get(&2).unwrap().0);
                caps.protocol_gen
            };
            assert_eq!(actual, expected);
            edit(&mut app, 2, 84);
            until(&mut app, "sorted D1:D2", |a| a.wb.sheet(0).value(0, 3) == Value::Number(2.));
            until(&mut app, "guest received C1", |_| received.is_file());
            actual
        }
        "guest" => {
            until(&mut app, "loopback port", |_| port_file.is_file());
            let port = std::fs::read_to_string(port_file).unwrap().parse::<u16>().unwrap();
            app.net = Some(super::join(2, role.clone(), doc.into(),
                &format!("127.0.0.1:{port}"), "interop-test".into()).unwrap());
            app.doc.collab.peer = Some(Peer::new(2));
            app.doc.collab.in_snapshot = true;
            app.undo.set_site(2);
            until(&mut app, "host snapshot A1", |a| {
                a.doc.collab.joined_doc && !a.doc.collab.in_snapshot
                    && a.wb.sheet(0).value(0, 0) == Value::Number(11.)
            });
            let net = app.net.as_ref().unwrap();
            let negotiation = net.protocol_negotiation().expect("host protocol negotiation");
            assert!(negotiation.is_allowed() && negotiation.is_upgrade_recommended());
            assert_eq!(negotiation.peer_gen(), expected);
            assert!(net.supports_peer_eq_meta() && net.supports_sheet_filter_sync());
            edit(&mut app, 1, 42);
            until(&mut app, "host edit C1", |a| a.wb.sheet(0).value(0, 2) == Value::Number(84.));
            assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(9.));
            if expected == 6 {
                assert_eq!(app.wb.sheet(0).cf.blocks.len(), 1);
            }
            app.sel = (0, 3);
            app.sel_end = (1, 3);
            app.run_sort(&crate::DataDlg { keys: vec![(3, true, true)], ..Default::default() });
            until(&mut app, "guest sort confirmation", |a| {
                !a.net.as_ref().unwrap().pending_structure()
                    && a.wb.sheet(0).value(0, 3) == Value::Number(2.)
            });
            negotiation.peer_gen()
        }
        _ => panic!("unexpected peer role {role}"),
    };
    for (col, n) in [(0, 11.), (1, 42.), (2, 84.)] {
        assert_eq!(app.wb.sheet(0).value(0, col), Value::Number(n));
    }
    assert_eq!(app.wb.sheet(0).value(0, 3), Value::Number(2.));
    assert_eq!(app.wb.sheet(0).value(1, 3), Value::Number(9.));
    if role == "guest" {
        std::fs::write(&received, b"ok").unwrap();
    }
    if let Some(net) = app.net.take() {
        net.shutdown();
    }
    println!("INTEROP_OK role={role} local={generation} peer={observed} A1=11 B1=42 C1=84 D1=2 D2=9");
}
