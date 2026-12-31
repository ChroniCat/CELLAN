//! Private, on-link IPv4 release relay. This protocol carries no workbook,
//! room state, path or user identity. UDP never creates an update requirement:
//! the signed manifest must first be confirmed by a live TCP seed.

mod network;
mod transport;

use super::{
    AvailableUpdate, MAX_MANIFEST_BYTES, SignedManifest, UpdateSource, VERSION,
    is_channel_manifest, is_http_download_cancelled, is_newer, parse_signed_manifest_strict,
};
use eframe::egui;
use network::Link;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, UdpSocket};
use std::path::Path;
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use transport::Seed;

const PORT: u16 = 48_769;
const MAGIC: &[u8; 8] = b"CLNLAN01";
const BEACON_LIMIT: usize = MAGIC.len() + MAX_MANIFEST_BYTES;
const INTERVAL: Duration = Duration::from_secs(20);
const EXPIRE: Duration = Duration::from_secs(75);
const MAX_PEERS: usize = 24;
const MAX_ATTEMPTS: usize = 4;

#[derive(Clone, Debug)]
struct Source {
    endpoint: SocketAddrV4,
    local: Ipv4Addr,
    manifest: SignedManifest,
    checked: Instant,
}

#[derive(Debug, Default)]
struct Service {
    stop: AtomicBool,
    changed: AtomicBool,
    peers: Mutex<Vec<Source>>,
}

impl Service {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn peers(&self, now: Instant) -> std::sync::MutexGuard<'_, Vec<Source>> {
        let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        peers.retain(|s| now.saturating_duration_since(s.checked) < EXPIRE);
        peers
    }

    fn best(&self, now: Instant, avoid: Option<&UpdateSource>) -> Option<AvailableUpdate> {
        let peers = self.peers(now);
        let eligible = peers.iter().filter(
            |s| !matches!(avoid, Some(UpdateSource::Lan { endpoint }) if *endpoint == s.endpoint),
        );
        let source = eligible.reduce(|a, b| {
            if is_newer(&b.manifest.version, &a.manifest.version) {
                b
            } else {
                a
            }
        })?;
        Some(AvailableUpdate {
            source: UpdateSource::Lan {
                endpoint: source.endpoint,
            },
            manifest: source.manifest.clone(),
        })
    }

    fn confirm(&self, local: Ipv4Addr, endpoint: SocketAddrV4, manifest: SignedManifest) -> bool {
        if transport::probe(local, endpoint, &manifest, || self.stopped()).is_err()
            || self.stopped()
        {
            self.peers(Instant::now())
                .retain(|s| s.endpoint != endpoint || s.manifest != manifest);
            return false;
        }
        let checked = Instant::now();
        let mut peers = self.peers(checked);
        let source = Source {
            endpoint,
            local,
            manifest,
            checked,
        };
        if let Some(old) = peers.iter_mut().find(|s| s.endpoint == endpoint) {
            *old = source;
        } else {
            if peers.len() >= MAX_PEERS {
                // Keep newer releases even on a LAN with many older seeds.
                let Some((i, _)) = peers
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !is_newer(&s.manifest.version, &source.manifest.version))
                    .min_by_key(|(_, s)| s.checked)
                else {
                    return false;
                };
                peers.remove(i);
            }
            peers.push(source);
        }
        // Publish before requesting repaint. One UI read covers all peers
        // confirmed since the previous frame, including coalesced wakeups.
        self.changed.store(true, Ordering::Release);
        true
    }

    fn retrieve(
        &self,
        endpoint: SocketAddrV4,
        manifest: &SignedManifest,
        dest: &Path,
        eligible: impl Fn(&Source) -> bool,
        cancelled: impl Fn() -> bool,
        on_progress: &mut impl FnMut(u64, u64),
    ) -> Result<Option<String>, String> {
        let stop = || self.stopped() || cancelled();
        let mut peers: Vec<_> = self
            .peers(Instant::now())
            .iter()
            .filter(|s| &s.manifest == manifest)
            .cloned()
            .collect();
        peers.sort_by_key(|s| (s.endpoint != endpoint, std::cmp::Reverse(s.checked)));
        let mut file = None;
        let mut last_error = "局域网更新来源已离线，请重新检查更新".to_string();
        for source in peers
            .into_iter()
            .filter(|s| s.checked.elapsed() < EXPIRE && eligible(s))
            .take(MAX_ATTEMPTS)
        {
            if stop() {
                break;
            }
            let out = match &mut file {
                Some(f) => f,
                None => file.insert(
                    std::fs::File::create_new(dest)
                        .map_err(|e| format!("创建更新缓存失败：{e}"))?,
                ),
            };
            match transport::fetch(
                source.local,
                source.endpoint,
                manifest,
                out,
                &stop,
                on_progress,
            ) {
                Ok(hash) if !stop() => return Ok(Some(hash)),
                Err(e) if !stop() => {
                    last_error = format!("局域网更新包传输失败：{e}");
                    self.peers(Instant::now())
                        .retain(|s| s.endpoint != source.endpoint || s.checked != source.checked);
                }
                _ => break,
            }
        }
        if let Some(out) = file {
            drop(out);
            let _ = std::fs::remove_file(dest);
        }
        Err(if stop() {
            "已取消更新下载".into()
        } else {
            last_error
        })
    }
}

static ACTIVE: Mutex<Weak<Service>> = Mutex::new(Weak::new());

#[derive(Debug)]
pub(crate) struct Relay {
    service: Arc<Service>,
    worker: thread::Thread,
    _context: Arc<egui::Context>,
}

impl Relay {
    pub(crate) fn take_changed(&self) -> bool {
        self.service.changed.swap(false, Ordering::AcqRel)
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.service.stop.store(true, Ordering::Release);
        self.worker.unpark();
    }
}

pub(crate) fn start(ctx: egui::Context) -> Option<Relay> {
    if cfg!(test) || crate::headless_probes::is_headless_probe_env() {
        return None;
    }
    let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    if active.upgrade().is_some_and(|s| !s.stopped()) {
        return None;
    }
    let service = Arc::new(Service::default());
    let ctx = Arc::new(ctx);
    let weak = Arc::downgrade(&ctx);
    let background = service.clone();
    let handle = thread::Builder::new()
        .name("cellan-lan-update".into())
        .spawn(move || run(background, weak))
        .ok()?;
    *active = Arc::downgrade(&service);
    Some(Relay {
        service,
        worker: handle.thread().clone(),
        _context: ctx,
    })
}

fn active() -> Option<Arc<Service>> {
    ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .upgrade()
        .filter(|s| !s.stopped())
}

pub(crate) fn latest_except(avoid: Option<&UpdateSource>) -> Option<AvailableUpdate> {
    active()?.best(Instant::now(), avoid)
}

pub(super) fn download(
    endpoint: SocketAddrV4,
    manifest: &SignedManifest,
    dest: &Path,
    cancel_gen: u64,
    on_progress: &mut impl FnMut(u64, u64),
) -> Result<Option<String>, String> {
    if !is_newer(&manifest.version, VERSION) || !is_channel_manifest(manifest) {
        return Err("局域网更新清单无效".into());
    }
    let service = active().ok_or("局域网更新已停止")?;
    let links = network::interfaces();
    // The caller can prioritize a peer but cannot introduce an address.
    service.retrieve(
        endpoint,
        manifest,
        dest,
        |source| {
            let ip = *source.endpoint.ip();
            source.endpoint.port() == PORT
                && route(&links, ip).is_some_and(|l| l.local == source.local)
        },
        || is_http_download_cancelled(cancel_gen),
        on_progress,
    )
}

fn route(links: &[Link], ip: Ipv4Addr) -> Option<Link> {
    if links.iter().any(|l| ip == l.local) {
        return None;
    }
    links
        .iter()
        .copied()
        .find(|l| l.allows(ip) && network::direct(*l, ip))
}

fn beacon(manifest: &SignedManifest) -> Vec<u8> {
    let mut data = MAGIC.to_vec();
    data.extend_from_slice(manifest.to_manifest_text().as_bytes());
    data
}

fn parse_beacon(data: &[u8]) -> Option<SignedManifest> {
    if data.len() > BEACON_LIMIT {
        return None;
    }
    let text = std::str::from_utf8(data.strip_prefix(MAGIC)?).ok()?;
    let manifest = parse_signed_manifest_strict(text)?;
    (manifest.size >= 2
        && is_newer(&manifest.version, VERSION)
        && manifest.to_manifest_text() == text
        && is_channel_manifest(&manifest))
    .then_some(manifest)
}

#[derive(Default)]
struct Budget(Vec<(Ipv4Addr, Instant)>);

impl Budget {
    fn take(&mut self, ip: Ipv4Addr, now: Instant) -> bool {
        self.0
            .retain(|(_, t)| now.saturating_duration_since(*t) < Duration::from_secs(3));
        if self.0.len() >= 24 || self.0.iter().filter(|(addr, _)| *addr == ip).count() >= 3 {
            return false;
        }
        self.0.push((ip, now));
        true
    }
}

#[derive(Default)]
struct Workers {
    jobs: Vec<(Ipv4Addr, JoinHandle<()>)>,
    budget: Budget,
}

impl Workers {
    fn admit(&mut self, ip: Ipv4Addr, limit: usize) -> bool {
        self.jobs.retain(|(_, job)| !job.is_finished());
        self.jobs.len() < limit
            && !self.jobs.iter().any(|(addr, _)| *addr == ip)
            && self.budget.take(ip, Instant::now())
    }

    fn spawn(&mut self, ip: Ipv4Addr, work: impl FnOnce() + Send + 'static) {
        if let Ok(handle) = thread::Builder::new()
            .name("cellan-lan-peer".into())
            .spawn(work)
        {
            self.jobs.push((ip, handle));
        }
    }
}

fn receiver(links: &[Link]) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, PORT))?;
    network::restrict(&socket, links)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

fn discover(
    socket: &UdpSocket,
    destination: impl Fn(Ipv4Addr) -> Option<(Ipv4Addr, u16)>,
    probes: &mut Workers,
    service: &Arc<Service>,
    ctx: &Weak<egui::Context>,
) {
    let mut buf = [0; BEACON_LIMIT + 1];
    for _ in 0..32 {
        let Ok((n, SocketAddr::V4(sender))) = socket.recv_from(&mut buf) else {
            break;
        };
        let ip = *sender.ip();
        if !buf[..n].starts_with(MAGIC) || !probes.admit(ip, 3) {
            continue;
        }
        let Some((local, port)) = destination(ip) else {
            continue;
        };
        let Some(manifest) = parse_beacon(&buf[..n]) else {
            continue;
        };
        let endpoint = SocketAddrV4::new(ip, port);
        let now = Instant::now();
        if service.peers(now).iter().any(|s| {
            s.endpoint == endpoint
                && s.manifest == manifest
                && now.saturating_duration_since(s.checked) < INTERVAL / 2
        }) {
            continue;
        }
        let service = service.clone();
        let ctx = ctx.clone();
        probes.spawn(ip, move || {
            if service.confirm(local, endpoint, manifest)
                && let Some(ctx) = ctx.upgrade()
            {
                ctx.request_repaint();
            }
        });
    }
}

fn advertise(listener: &TcpListener, link: Link, seed: &Seed) -> io::Result<()> {
    let socket = UdpSocket::bind((link.local, 0))?;
    socket.set_broadcast(true)?;
    socket.set_ttl(1)?;
    let data = beacon(&seed.manifest);
    if seed.current() {
        socket.send_to(
            &data,
            (link.subnet_broadcast_addr(), listener.local_addr()?.port()),
        )?;
    }
    Ok(())
}

fn accept(
    listener: &TcpListener,
    link: Link,
    seed: &Arc<Seed>,
    uploads: &mut Workers,
    service: &Arc<Service>,
) {
    for _ in 0..8 {
        let Ok((stream, SocketAddr::V4(peer))) = listener.accept() else {
            break;
        };
        let ip = *peer.ip();
        if !link.allows(ip) || !uploads.admit(ip, 4) || !network::direct(link, ip) {
            continue;
        }
        let seed = seed.clone();
        let service = service.clone();
        uploads.spawn(ip, move || {
            let _ = transport::serve(stream, &seed, || service.stopped());
        });
    }
}

fn run(service: Arc<Service>, ctx: Weak<egui::Context>) {
    let mut seed: Option<Arc<Seed>> = None;
    let mut retry = transport::SeedRetry::new(Instant::now());
    let mut links = Vec::new();
    let mut socket = None;
    let mut listeners = Vec::new();
    let (mut probes, mut uploads) = (Workers::default(), Workers::default());
    let mut refresh = Instant::now();
    let mut announce = refresh;
    while !service.stopped() {
        let now = Instant::now();
        if seed.as_ref().is_some_and(|s| !s.current()) {
            seed = None;
            listeners.clear();
        }
        if now >= refresh {
            refresh = now + Duration::from_secs(10);
            let next = network::interfaces();
            if links != next {
                links = next;
                socket = None;
                listeners.clear();
                service.peers(now).clear();
                announce = now;
            }
            if socket.is_none() && !links.is_empty() {
                socket = receiver(&links).ok();
            }
            if seed.is_none() && socket.is_some() {
                seed = retry
                    .attempt(
                        now,
                        || std::env::current_exe().ok(),
                        VERSION,
                        || service.stopped(),
                    )
                    .map(Arc::new);
            }
            if seed.is_some() && socket.is_some() {
                for &link in &links {
                    if !listeners.iter().any(|(l, _)| *l == link)
                        && let Ok(server) = TcpListener::bind((link.local, PORT))
                        && server.set_nonblocking(true).is_ok()
                        && server.set_ttl(1).is_ok()
                    {
                        listeners.push((link, server));
                    }
                }
            }
        }
        if let Some(socket) = socket.as_ref() {
            discover(
                socket,
                |ip| route(&links, ip).map(|link| (link.local, PORT)),
                &mut probes,
                &service,
                &ctx,
            );
        }
        if let Some(seed) = seed.as_ref() {
            for (link, server) in &listeners {
                if now >= announce {
                    let _ = advertise(server, *link, seed);
                }
                accept(server, *link, seed, &mut uploads, &service);
            }
            if now >= announce {
                announce = now + INTERVAL;
            }
        }
        thread::park_timeout(Duration::from_millis(125));
    }
}

#[cfg(test)]
mod tests;
