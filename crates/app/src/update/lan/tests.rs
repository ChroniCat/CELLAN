#![cfg(test)]

use super::*;
use crate::test_env::TestEnv;
use crate::update::{self, cng::TestKeyPair, make_test_signed_release};
use std::cell::Cell;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};

const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;
const NOTES: &str = "[CELLAN:windows-x86_64-v3] 接力测试";
const WAIT: Duration = Duration::from_secs(6);

struct Fixture {
    env: TestEnv,
    key: TestKeyPair,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let env = TestEnv::new(tag);
        let key = TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &key.pubkey_hex);
        Self { env, key }
    }

    fn signed(&self, raw: &[u8]) -> (SignedManifest, Vec<u8>) {
        make_test_signed_release(&self.key, "99.1", raw, NOTES)
    }

    fn seed(&self, raw: &[u8]) -> Seed {
        let (manifest, bytes) = self.signed(raw);
        let path = self.env.path("current.exe");
        std::fs::write(&path, bytes).unwrap();
        Seed::open(&path, manifest, epoch(), || false).unwrap()
    }
}

fn epoch() -> u64 {
    update::LOCAL_BUNDLE_EPOCH.load(Ordering::Acquire)
}

fn listener() -> (TcpListener, SocketAddrV4) {
    let server = TcpListener::bind((LOCAL, 0)).unwrap();
    server.set_nonblocking(true).unwrap();
    server.set_ttl(1).unwrap();
    let SocketAddr::V4(addr) = server.local_addr().unwrap() else {
        unreachable!()
    };
    (server, addr)
}

fn incoming(server: &TcpListener) -> TcpStream {
    let start = Instant::now();
    loop {
        match server.accept() {
            Ok((stream, addr)) => {
                assert_eq!(addr.ip(), LOCAL);
                // Set explicitly so the inherited listener mode is tested on all hosts.
                stream.set_nonblocking(true).unwrap();
                return stream;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && start.elapsed() < WAIT => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(e) => panic!("missing loopback connection: {e}"),
        }
    }
}

#[test]
fn lan_loopback_beacon_probe_download_and_finalize() {
    let f = Fixture::new("lan_discover");
    let mut raw = vec![42; 300_000];
    raw[..2].copy_from_slice(b"MZ");
    let seed = f.seed(&raw);
    let (server, endpoint) = listener();
    let service = Arc::new(Service::default());
    let udp = UdpSocket::bind((LOCAL, 0)).unwrap();
    #[cfg(windows)]
    {
        // Exercise the same Windows receive-list option without broadcasting
        // or joining a real network. Only the loopback interface is admitted.
        let mut index = 0;
        // SAFETY: GetBestInterface writes one supplied u32.
        let result = unsafe {
            windows_sys::Win32::NetworkManagement::IpHelper::GetBestInterface(
                u32::from_ne_bytes(LOCAL.octets()),
                &mut index,
            )
        };
        assert_eq!(result, 0);
        network::restrict(
            &udp,
            &[Link::new(Ipv4Addr::new(10, 0, 0, 1), 24, index).unwrap()],
        )
        .unwrap();
    }
    udp.set_read_timeout(Some(WAIT)).unwrap();
    let sender = UdpSocket::bind((LOCAL, 0)).unwrap();
    let data = beacon(&seed.manifest);
    sender.send_to(&data, udp.local_addr().unwrap()).unwrap();
    assert_eq!(udp.peek_from(&mut [0; BEACON_LIMIT]).unwrap().0, data.len());
    udp.set_nonblocking(true).unwrap();

    let dest = f.env.path("download.part");
    let mut progress = Vec::new();
    let hash = thread::scope(|scope| {
        let server_job = scope.spawn(|| {
            for _ in 0..2 {
                transport::serve(incoming(&server), &seed, || false).unwrap();
            }
        });
        let relay = Relay {
            service: service.clone(),
            worker: server_job.thread().clone(),
            _context: Arc::new(egui::Context::default()),
        };
        assert!(!relay.take_changed());
        let mut workers = Workers::default();
        discover(
            &udp,
            |ip| (ip == LOCAL).then_some((LOCAL, endpoint.port())),
            &mut workers,
            &service,
            &Arc::downgrade(&relay._context),
        );
        assert_eq!(workers.jobs.len(), 1);
        workers.jobs.pop().unwrap().1.join().unwrap();
        assert!(relay.take_changed());
        assert!(!relay.take_changed());
        let update = service.best(Instant::now(), None).unwrap();
        assert_eq!(update.source, UpdateSource::Lan { endpoint });
        assert!(service.best(Instant::now(), Some(&update.source)).is_none());
        assert_eq!(update.manifest, seed.manifest);
        service
            .retrieve(
                endpoint,
                &seed.manifest,
                &dest,
                |_| true,
                || false,
                &mut |read, size| progress.push((read, size)),
            )
            .unwrap()
            .unwrap()
    });
    assert!(progress.len() >= 4);
    assert_eq!(progress.first(), Some(&(0, raw.len() as u64)));
    assert_eq!(progress.last(), Some(&(raw.len() as u64, raw.len() as u64)));
    assert_eq!(std::fs::read(&dest).unwrap(), raw);
    update::verify_and_finalize_staged_exe_with_sha(&dest, &seed.manifest, Some(&hash)).unwrap();
    assert_eq!(update::inspect_signed_exe(&dest), Some(seed.manifest));
    assert!(service.best(Instant::now() + EXPIRE, None).is_none());
}

#[test]
fn lan_rejects_replays_spoofed_headers_and_unsafe_sources() {
    let f = Fixture::new("lan_spoof");
    let link = Link::new(Ipv4Addr::new(172, 16, 1, 18), 24, 1).unwrap();
    assert_eq!(link.subnet_broadcast_addr(), Ipv4Addr::new(172, 16, 1, 255));
    assert!(link.allows(Ipv4Addr::new(172, 16, 1, 10)));
    for ip in [
        "172.16.1.0",
        "172.16.1.255",
        "172.16.1.18",
        "172.16.2.4",
        "192.168.1.2",
        "127.0.0.1",
        "203.0.113.4",
    ] {
        assert!(!link.allows(ip.parse().unwrap()));
    }
    for (ip, prefix) in [
        ("10.0.0.2", 7),
        ("192.168.1.1", 15),
        ("172.32.0.1", 24),
        ("10.0.0.5", 31),
        ("127.0.0.1", 8),
        ("169.254.1.2", 16),
    ] {
        assert!(Link::new(ip.parse().unwrap(), prefix, 1).is_none());
    }

    let manifest = f.signed(b"MZgood").0;
    assert_eq!(parse_beacon(&beacon(&manifest)), Some(manifest.clone()));
    for (version, notes) in [
        (VERSION, NOTES),
        ("1.0", NOTES),
        ("99.1", "untagged"),
        ("99.1", "[CELLAN:linux] x"),
    ] {
        let (bad, _) = make_test_signed_release(&f.key, version, b"MZ", notes);
        assert!(parse_beacon(&beacon(&bad)).is_none());
    }
    let mut forged = manifest.clone();
    forged.version = "100.1".into();
    assert!(parse_beacon(&beacon(&forged)).is_none());
    for exe in ["Other.exe", "../CELLAN.exe", "http://localhost/CELLAN.exe"] {
        let mut bad = manifest.clone();
        bad.exe = exe.into();
        assert!(parse_beacon(&beacon(&bad)).is_none());
    }
    let mut data = beacon(&manifest);
    data.extend_from_slice(b"source=http://127.0.0.1\n");
    assert!(parse_beacon(&data).is_none());
    data.resize(BEACON_LIMIT + 1, 0);
    assert!(parse_beacon(&data).is_none());

    // A real announcement replayed by a host serving a redirect, an empty
    // manifest or a missing payload must not reach the user.
    let service = Service::default();
    for reply in [
        b"HTTP/1.1 302 Found\r\nLocation: file:///x\r\n\r\n".to_vec(),
        manifest.to_manifest_text().into_bytes(),
    ] {
        let (server, endpoint) = listener();
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut stream = incoming(&server);
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(WAIT)).unwrap();
                stream.read_exact(&mut [0; 40]).unwrap();
                stream.write_all(&reply).unwrap();
            });
            assert!(!service.confirm(LOCAL, endpoint, manifest.clone()));
        });
        assert!(service.best(Instant::now(), None).is_none());
    }
}

#[test]
fn lan_stream_fails_over_only_between_identical_signed_packages() {
    let f = Fixture::new("lan_fallback");
    let seed = f.seed(b"MZright");
    let (bad, preferred) = listener();
    let (partial, interrupted) = listener();
    let (good, backup) = listener();
    let service = Service::default();
    let dest = f.env.path("fallback.part");
    let other = f.signed(b"MZother").0;
    let unrelated = SocketAddrV4::new(LOCAL, 1);
    let mut received = vec![];
    thread::scope(|scope| {
        for (server, payload) in [
            (&bad, b"MZwrong".as_slice()),
            (&partial, b"MZri".as_slice()),
        ] {
            let seed = &seed;
            scope.spawn(move || {
                transport::serve(incoming(server), seed, || false).unwrap();
                let mut stream = incoming(server);
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(WAIT)).unwrap();
                stream.read_exact(&mut [0; 40]).unwrap();
                stream
                    .write_all(seed.manifest.to_manifest_text().as_bytes())
                    .unwrap();
                stream.write_all(payload).unwrap();
            });
        }
        scope.spawn(|| {
            for _ in 0..2 {
                transport::serve(incoming(&good), &seed, || false).unwrap();
            }
            // A cancelled retry need not finish sending to the closing socket.
            let _ = transport::serve(incoming(&good), &seed, || false);
        });
        assert!(service.confirm(LOCAL, preferred, seed.manifest.clone()));
        assert!(service.confirm(LOCAL, backup, seed.manifest.clone()));
        let first = service.best(Instant::now(), None).unwrap();
        assert_eq!(
            first.source,
            UpdateSource::Lan {
                endpoint: preferred
            }
        );
        let second = service.best(Instant::now(), Some(&first.source)).unwrap();
        assert_eq!(second.source, UpdateSource::Lan { endpoint: backup });
        assert_eq!(first.manifest, second.manifest);
        assert!(service.confirm(LOCAL, interrupted, seed.manifest.clone()));
        // This same-version, different-hash candidate is the freshest alternate.
        // It must be excluded before even checking its address.
        service.peers(Instant::now()).insert(
            0,
            Source {
                endpoint: unrelated,
                local: LOCAL,
                manifest: other,
                checked: Instant::now(),
            },
        );
        let hash = service
            .retrieve(
                preferred,
                &seed.manifest,
                &dest,
                |source| {
                    assert_ne!(source.endpoint, unrelated);
                    true
                },
                || false,
                &mut |n, _| received.push(n),
            )
            .unwrap();
        assert_eq!(hash.as_ref(), Some(&seed.manifest.sha256));
        assert_eq!(received, vec![0, 7, 0, 0, 7]);
        assert_eq!(std::fs::read(&dest).unwrap(), b"MZright");
        assert!(
            !service
                .peers(Instant::now())
                .iter()
                .any(|s| s.endpoint == preferred || s.endpoint == interrupted)
        );
        let cancel = Cell::new(false);
        let part = f.env.path("cancel.part");
        let error = service
            .retrieve(
                backup,
                &seed.manifest,
                &part,
                |_| true,
                || cancel.get(),
                &mut |_, _| cancel.set(true),
            )
            .unwrap_err();
        assert!(error.contains("取消"));
        assert!(!part.exists());
    });
}

#[test]
fn lan_seed_handles_replacement_and_rejects_non_protocol_requests() {
    let f = Fixture::new("lan_replace");
    let seed = f.seed(b"MZold");
    let path = f.env.path("current.exe");
    std::fs::rename(&path, f.env.path("renamed.old")).unwrap();
    let (next, mut bytes) = f.signed(b"MZnew");
    std::fs::write(&path, &bytes).unwrap();
    assert!(Seed::open(&path, seed.manifest.clone(), epoch(), || false).is_none());
    assert!(Seed::open(&path, next.clone(), epoch().wrapping_sub(1), || false).is_none());
    bytes[2] ^= 1;
    std::fs::write(&path, bytes).unwrap();
    assert_eq!(
        update::inspect_signed_exe_trailer(&path),
        Some(next.clone())
    );
    assert!(Seed::open(&path, next, epoch(), || false).is_none());
    let (server, endpoint) = listener();
    thread::scope(|scope| {
        scope.spawn(|| {
            assert!(transport::serve(incoming(&server), &seed, || false).is_err());
            transport::serve(incoming(&server), &seed, || false).unwrap();
        });
        let mut client = TcpStream::connect(endpoint).unwrap();
        client.set_read_timeout(Some(WAIT)).unwrap();
        client
            .write_all(b"GET /../../confidential.xlsx HTTP/1.1\r\n\r\n")
            .unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut reply = Vec::new();
        let _ = client.read_to_end(&mut reply);
        assert!(reply.is_empty());
        let dest = f.env.path("kept.part");
        let mut out = std::fs::File::create_new(&dest).unwrap();
        transport::fetch(
            LOCAL,
            endpoint,
            &seed.manifest,
            &mut out,
            &|| false,
            &mut |_, _| {},
        )
        .unwrap();
        assert_eq!(std::fs::read(dest).unwrap(), b"MZold");
    });
}

#[test]
fn lan_limits_and_shutdown_release_background_resources() {
    let _env = TestEnv::new("lan_shutdown");
    let now = Instant::now();
    let mut budget = Budget::default();
    for i in 1..=8 {
        let ip = Ipv4Addr::new(10, 1, 2, i);
        for _ in 0..3 {
            assert!(budget.take(ip, now));
        }
        assert!(!budget.take(ip, now));
    }
    let peer = Ipv4Addr::new(10, 1, 2, 9);
    assert!(!budget.take(peer, now));
    assert!(budget.take(peer, now + Duration::from_secs(3)));
    assert!(start(egui::Context::default()).is_none());
    let service = Arc::new(Service::default());
    let mut workers = Workers::default();
    let stopped = service.clone();
    let (ready, started) = std::sync::mpsc::channel();
    workers.spawn(peer, move || {
        let udp = UdpSocket::bind((LOCAL, 0)).unwrap();
        ready.send(udp.local_addr().unwrap()).unwrap();
        thread::park_timeout(WAIT);
        assert!(stopped.stopped());
    });
    let addr = started.recv_timeout(WAIT).unwrap();
    assert!(!workers.admit(peer, 2));
    assert!(!workers.admit(Ipv4Addr::new(10, 1, 2, 10), 1));
    let ctx = Arc::new(egui::Context::default());
    let weak = Arc::downgrade(&ctx);
    let (_, handle) = workers.jobs.pop().unwrap();
    let relay = Relay {
        service,
        worker: handle.thread().clone(),
        _context: ctx,
    };
    drop(relay);
    handle.join().unwrap();
    assert!(weak.upgrade().is_none());
    assert!(UdpSocket::bind(addr).is_ok());
}

#[test]
fn lan_seed_retries_transient_startup_failure_without_serving_a_replacement() {
    let f = Fixture::new("lan_seed_retry");
    let (manifest, bytes) = f.signed(b"MZnew");
    let path = f.env.path("delayed.exe");
    let start = Instant::now();
    let mut retry = transport::SeedRetry::new(start);
    let current = || Some(path.clone());
    let version = &manifest.version;
    assert!(retry.attempt(start, current, version, || false).is_none());
    std::fs::write(&path, bytes).unwrap();
    let later = start + Duration::from_secs(60);
    assert!(
        retry
            .attempt(start, || panic!("retry too early"), version, || false)
            .is_none()
    );
    assert!(retry.attempt(later, current, version, || true).is_none());
    let seed = retry.attempt(later, current, version, || false).unwrap();
    assert_eq!(seed.manifest, manifest);
    drop(seed);
    assert!(
        retry
            .attempt(later + Duration::from_secs(60), current, "99.2", || false)
            .is_none()
    );
    let mut stale = transport::SeedRetry::new(start);
    update::invalidate_local_signed_bundle_cache();
    assert!(
        stale
            .attempt(later, || panic!("already replaced"), version, || false)
            .is_none()
    );
}
