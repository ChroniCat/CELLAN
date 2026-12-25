//! 异常退出留下的占用卡不得把本机新开的房间，或同一端口上的另一间房，误认成旧主持人。

use super::*;
use crate::test_env::TestEnv;
use std::time::{Duration, Instant};

const GONE: &str = "1993fed81fba430210a602ca5ebc6973";

/// 写一张旧卡。`proto_gen` 为旧版代际时，误认会显示“协作协议代际过旧”。
fn write_card(path: &std::path::Path, addr: &str, machine: &str, beat: u64, proto_gen: u16) {
    let card = session_lock::lock_path(path);
    std::fs::create_dir_all(card.parent().unwrap()).unwrap();
    std::fs::write(
        &card,
        format!(
            "version=2\nfile=ledger.xlsx\nhost={addr}\nuser=旧会话\nmachine={machine}\npid=4\nbeat={beat}\n\
             hosts={addr}\nsession={GONE}\nstarted_ms=1000\nsecret=x\npeers=1\n\
             proto_gen={proto_gen}\nmin_proto_gen=9\n"
        ),
    )
    .unwrap();
}

fn age_card(path: &std::path::Path) {
    let file = std::fs::OpenOptions::new().write(true).open(session_lock::lock_path(path)).unwrap();
    file.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600)).unwrap();
}

/// 共享盘首卡由后台心跳写入。旧卡的端口恰好被本机新房间占用时，新房间必须留任并换上自己的卡。
#[test]
fn new_room_on_a_leftover_cards_port_keeps_hosting_from_a_share() {
    let env = TestEnv::new("stale-card-own-port");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    for crashed_just_now in [false, true] {
        let path = env.path(if crashed_just_now { "restart/ledger.xlsx" } else { "old/ledger.xlsx" });
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"workbook").unwrap();

        // 与真实启动相同：先确认旧端口没人应答并选主，再监听；新房间恰好用上旧卡的端口。
        let port = std::net::TcpListener::bind("0.0.0.0:0").unwrap().local_addr().unwrap().port();
        let beat = if crashed_just_now { session_lock::now_secs() } else { 1 };
        write_card(&path, &format!("127.0.0.1:{port}"), &session_lock::machine_name(), beat, 10);
        if !crashed_just_now {
            age_card(&path);
        }
        let session = session_lock::new_session_id();
        assert!(session_lock::claim_election_for(&path, &session));
        let listener = std::net::TcpListener::bind(("0.0.0.0", port)).unwrap();
        let net = net::host_on_with_session(
            listener, 7, "新主持".into(), "ledger".into(), "pw".into(), session, session_lock::now_ms(),
        )
        .unwrap();

        let mut hb = HostHeartbeat::start_with_interval(
            path.clone(), net.port, "新主持".into(), net.session_id.clone(), session_lock::now_ms(),
            "sec".into(), None, Some(net.alive_flag()), None, true, Duration::from_secs(3600),
        );
        let end = Instant::now() + Duration::from_secs(10);
        while hb.beats() == 0 {
            let status = hb.take_status();
            assert!(status.conflict_winner.is_none(), "把自己误认成旧主持人：{:?}", status.conflict_winner);
            assert!(status.lease_lost.is_none(), "误停主持：{:?}", status.lease_lost);
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(5));
        }
        let card = session_lock::read(&path).unwrap();
        assert_eq!(card.session, net.session_id);
        assert_eq!(card.protocol_gen, Some(sheetcore::sync::PROTOCOL_GEN_CURRENT));
        hb.stop();
        net.shutdown();
    }
}

/// 模拟另一台机器或另一个窗口：接受连接后立即发出 `greeting`，`None` 表示一直不应答。
fn answering_room(greeting: Option<sheetcore::sync::Msg>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            if let Some(msg) = &greeting {
                use std::io::Write;
                let _ = writeln!(stream, "{}", serde_json::to_string(msg).unwrap());
            }
            held.push(stream);
        }
    });
    addr
}

fn greeting(protocol_gen: u16, room_tag: String) -> Option<sheetcore::sync::Msg> {
    Some(sheetcore::sync::Msg::ChallengeSalt {
        nonce: 1,
        salt: sheetcore::wire::b64_encode(&[1; 16]),
        room_salt: sheetcore::wire::b64_encode(&[2; 16]),
        protocol_gen,
        min_protocol_gen: protocol_gen,
        room_tag,
    })
}

/// 同事机器上的旧卡端口被另一间房重用时不得加入。身份不明的应答者仍算在线，不能抢占主持。
#[test]
fn leftover_card_is_dead_when_another_room_answers_its_port() {
    use session_lock::HostLiveness::{Dead, Reachable, UnreachableButFresh};
    let env = TestEnv::new("stale-card-other-room");
    let path = env.path("ledger.xlsx");
    std::fs::write(&path, b"workbook").unwrap();
    let probe = |card_gen: u16, room: Option<sheetcore::sync::Msg>, aged: bool| {
        write_card(&path, &answering_room(room), "同事电脑", 1, card_gen);
        if aged {
            age_card(&path);
        }
        session_lock::probe_host_for_file(&path, &session_lock::read(&path).unwrap())
    };
    let other = || session_lock::room_tag("another-session");
    let same = || session_lock::room_tag(GONE);

    assert_eq!(probe(10, greeting(13, other()), true), Dead, "旧版旧卡，端口被新版房间重用");
    assert_eq!(probe(13, greeting(13, other()), true), Dead, "同代旧卡，端口被另一间房重用");
    assert_eq!(probe(10, greeting(13, String::new()), true), Dead, "v2.17 房间不发标记，但代际不同");
    // 主持人的时钟慢，心跳看似过期，房间身份相符。
    assert_eq!(probe(13, greeting(13, same()), true), Reachable);
    assert_eq!(probe(10, greeting(10, String::new()), true), Reachable, "旧版主持人仍在线");
    assert_eq!(probe(13, None, true), Reachable, "没有应答时不能认定离线");
    // 文件仍在按时续期，只是这个地址通向别的房间：主持人还在，不得抢占。
    assert_eq!(probe(13, greeting(13, other()), false), UnreachableButFresh);
}

/// 真实房间的首包带有自己的标记，时钟偏慢的主持人不会被误判离线，关闭后立即可接任。
#[test]
fn real_room_identifies_itself_to_peers_with_skewed_clocks() {
    use session_lock::HostLiveness::{Dead, Reachable};
    let env = TestEnv::new("room-tag-real-host");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("ledger.xlsx");
    std::fs::write(&path, b"workbook").unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let net = net::host_on_with_session(
        listener, 7, "主持".into(), "ledger".into(), "pw".into(), GONE.into(), session_lock::now_ms(),
    )
    .unwrap();
    write_card(&path, &format!("127.0.0.1:{}", net.port), "同事电脑", 1, 13);
    age_card(&path);
    let card = session_lock::read(&path).unwrap();
    assert_eq!(session_lock::probe_host_for_file(&path, &card), Reachable);

    let mut greeted = String::new();
    let stream = std::net::TcpStream::connect(("127.0.0.1", net.port)).unwrap();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(stream), &mut greeted).unwrap();
    assert!(greeted.contains(&session_lock::room_tag(GONE)));
    assert!(!greeted.contains(GONE), "首包不得泄露占用卡的会话号");

    net.shutdown();
    assert_eq!(session_lock::probe_host_for_file(&path, &card), Dead);
}

/// 从界面开始共享、续期和保存前检查都不得被旧卡拦住。
#[test]
fn sharing_and_saving_continue_beside_a_leftover_card() {
    let env = TestEnv::new("stale-card-app");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let path = env.path("ledger.xlsx");
    std::fs::write(&path, b"workbook").unwrap();
    let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
    app.wb.path = Some(path.clone());
    write_card(&path, "127.0.0.1:1", &session_lock::machine_name(), 1, 10);
    age_card(&path);
    app.start_host();
    let (port, session) = {
        let net = app.net.as_ref().expect("旧主持人已离线，应能开始共享");
        assert!(net.hosting);
        (net.port, net.session_id.clone())
    };
    // 首卡尚未写到共享盘时，盘上仍是指向同一端口的旧卡。
    app.stop_host_heartbeat();
    write_card(&path, &format!("127.0.0.1:{port}"), &session_lock::machine_name(), 1, 10);
    age_card(&path);
    assert!(SheetApp::check_save_host(&path, Some(&session)).is_none(), "旧卡不得阻止保存");
    app.doc.collab.lock_beat = None;
    app.beat_lock();
    session_lock::flush_io_queue();
    assert!(app.net.as_ref().is_some_and(|n| n.hosting), "续期时不得让位给旧卡");
    assert_eq!(session_lock::read(&path).unwrap().session, session);
    assert!(app.dialogs.collab_chart_app.members_join_error.is_none());
}
