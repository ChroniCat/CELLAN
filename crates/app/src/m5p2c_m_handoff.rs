#![cfg(test)]
use super::*;

#[test]
fn m5p2c_1618_handoff_keeps_only_the_unacknowledged_suffix() {
    let env = crate::test_env::TestEnv::new("m5p2c_handoff");
    for accepted in [0usize, 1, 3] {
        let all = vec![env.path("a.xlsx"), env.path("b.xlsx"), env.path("c.xlsx")];
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(InstanceState {
            open_files: all[..accepted].to_vec(),
            accept_new_tab: false,
            wake_ctx: None,
        }));
        let (tx, rx) = channel();
        let connections = (accepted + 1).min(all.len());
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let end = std::time::Instant::now() + Duration::from_secs(12);
            for _ in 0..connections {
                let stream = loop {
                    match listener.accept() {
                        Ok((s, _)) => break s,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(std::time::Instant::now() < end);
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(e) => panic!("{e}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                serve_handoff(stream, &tx, &state, SERVER_LIMITS);
            }
        });
        let mut remaining = all.clone();
        let role = claim_pending_with_port(port, &mut remaining, Default::default());
        server.join().unwrap();
        assert_eq!(matches!(role, Role::FocusedExisting), accepted == all.len());
        for p in &all[..accepted] {
            assert_eq!(&rx.recv_timeout(Duration::from_secs(2)).unwrap(), p);
        }
        assert!(rx.try_recv().is_err());
        assert_eq!(remaining, all[accepted..]);
    }
}
