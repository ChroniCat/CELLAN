//! One request per connection: operation + SHA-256 of the canonical manifest.
//! The reply is that exact manifest, then either the MZ header or the signed
//! executable prefix. No URLs, names, offsets, caller-chosen lengths or redirects.
//! The existing installer constructs the canonical trailer after verification.

use super::super::{
    LOCAL_BUNDLE_EPOCH, PrefixSha256, SignedManifest, TRANSFER_LIMIT, inspect_signed_exe_trailer,
    inspect_signed_exe_trailer_file, is_channel_manifest,
};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpStream};
use std::path::Path;
use std::sync::{Mutex, atomic::Ordering};
use std::time::{Duration, Instant};

const CHECK: &[u8; 8] = b"CLNCHK01";
const FETCH: &[u8; 8] = b"CLNGET01";
const CONNECT: Duration = Duration::from_millis(900);
const HANDSHAKE: Duration = Duration::from_secs(3);
const IDLE: Duration = Duration::from_secs(5);
const BLOCK: usize = 128 * 1024;
const BYTES_PER_SEC: u64 = 16 * 1024 * 1024;

pub(super) struct Seed {
    pub manifest: SignedManifest,
    file: Mutex<File>,
    epoch: u64,
}

/// Retry a transient startup file error without repeatedly reading whole
/// executables. An in-place upgrade invalidates this process as a seed.
pub(super) struct SeedRetry {
    epoch: u64,
    next: Instant,
}

impl SeedRetry {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            epoch: LOCAL_BUNDLE_EPOCH.load(Ordering::Acquire),
            next: now,
        }
    }

    pub(super) fn attempt(
        &mut self,
        now: Instant,
        running_path: impl FnOnce() -> Option<std::path::PathBuf>,
        version: &str,
        stop: impl Fn() -> bool,
    ) -> Option<Seed> {
        if now < self.next || self.epoch != LOCAL_BUNDLE_EPOCH.load(Ordering::Acquire) || stop() {
            return None;
        }
        self.next = now + Duration::from_secs(60);
        let path = running_path()?;
        // A transient miss may be cached by the room update service. Verify
        // the trailer directly, then hash only on the retained file handle.
        let manifest = inspect_signed_exe_trailer(&path)?;
        if manifest.version != version || stop() {
            return None;
        }
        Seed::open(&path, manifest, self.epoch, stop)
    }
}

impl Seed {
    // Keep the exact verified handle, not a path that could be replaced between
    // verification and a transfer. Allow the installer to rename the running exe.
    pub(super) fn open(
        path: &Path,
        manifest: SignedManifest,
        epoch: u64,
        stop: impl Fn() -> bool,
    ) -> Option<Self> {
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0x01 | 0x04); // FILE_SHARE_READ | FILE_SHARE_DELETE
        }
        let mut file = opts.open(path).ok()?;
        if !is_channel_manifest(&manifest)
            || inspect_signed_exe_trailer_file(&mut file)? != manifest
            || manifest.size < 2
        {
            return None;
        }
        let mut sha = PrefixSha256::new(manifest.size);
        let mut buf = vec![0; BLOCK];
        let mut left = manifest.size;
        while left > 0 {
            if stop() || epoch != LOCAL_BUNDLE_EPOCH.load(Ordering::Acquire) {
                return None;
            }
            let n = BLOCK.min(left as usize);
            file.read_exact(&mut buf[..n]).ok()?;
            if left == manifest.size && &buf[..2] != b"MZ" {
                return None;
            }
            sha.update(&buf[..n]);
            left -= n as u64;
        }
        if sha.finalize_hex()? != manifest.sha256 {
            return None;
        }
        file.rewind().ok()?;
        Some(Self {
            manifest,
            file: Mutex::new(file),
            epoch,
        })
    }

    pub(super) fn current(&self) -> bool {
        self.epoch == LOCAL_BUNDLE_EPOCH.load(Ordering::Acquire)
    }

    fn recheck(&self) -> bool {
        self.current()
            && self.file.lock().is_ok_and(|mut file| {
                inspect_signed_exe_trailer_file(&mut file).as_ref() == Some(&self.manifest)
            })
    }

    fn read(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        // Never block another peer's disk read while writing to a socket.
        let mut file = self.file.lock().map_err(|_| io::ErrorKind::BrokenPipe)?;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(buf)
    }
}

fn request(manifest: &SignedManifest, op: &[u8; 8]) -> [u8; 40] {
    let mut bytes = [0; 40];
    bytes[..8].copy_from_slice(op);
    bytes[8..].copy_from_slice(&Sha256::digest(manifest.to_manifest_text().as_bytes()));
    bytes
}

fn configure(stream: &TcpStream) -> io::Result<()> {
    // Winsock accepts can inherit the nonblocking mode of our poll listener.
    // Restore timed blocking IO before reading a split request or a large body.
    stream.set_nonblocking(false)?;
    stream.set_ttl(1)?;
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    stream.set_nodelay(true)
}

fn read_frame(
    stream: &mut TcpStream,
    mut buf: &mut [u8],
    expired: impl Fn() -> bool,
) -> io::Result<()> {
    while !buf.is_empty() {
        if expired() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match stream.read(buf) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => buf = &mut buf[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn expect_end(stream: &mut TcpStream) -> io::Result<()> {
    match stream.read(&mut [0])? {
        0 => Ok(()),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

pub(super) fn serve(mut stream: TcpStream, seed: &Seed, stop: impl Fn() -> bool) -> io::Result<()> {
    configure(&stream)?;
    let start = Instant::now();
    let mut req = [0; 40];
    read_frame(&mut stream, &mut req, || {
        stop() || start.elapsed() > HANDSHAKE
    })?;
    expect_end(&mut stream)?;
    let len = if req == request(&seed.manifest, CHECK) {
        2
    } else if req == request(&seed.manifest, FETCH) {
        seed.manifest.size
    } else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if stop() || !seed.recheck() {
        return Err(io::ErrorKind::ConnectionAborted.into());
    }
    stream.write_all(seed.manifest.to_manifest_text().as_bytes())?;
    let mut buf = vec![0; BLOCK.min(len as usize)];
    let mut sent = 0;
    let transfer = Instant::now();
    while sent < len {
        let n = buf.len().min((len - sent) as usize);
        seed.read(sent, &mut buf[..n])?;
        let mut chunk = &buf[..n];
        while !chunk.is_empty() {
            if stop() || !seed.current() || transfer.elapsed() >= TRANSFER_LIMIT {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            let n = stream.write(chunk)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            chunk = &chunk[n..];
            sent += n as u64;
        }
        if sent < len {
            let due = Duration::from_micros(sent * 1_000_000 / BYTES_PER_SEC);
            if let Some(wait) = due.checked_sub(transfer.elapsed()) {
                std::thread::sleep(wait);
            }
        }
    }
    stream.shutdown(Shutdown::Write)
}

fn connect(
    local: Ipv4Addr,
    endpoint: SocketAddrV4,
    manifest: &SignedManifest,
    op: &[u8; 8],
    stop: &impl Fn() -> bool,
) -> io::Result<TcpStream> {
    if stop() {
        return Err(io::ErrorKind::ConnectionAborted.into());
    }
    let mut stream = TcpStream::connect_timeout(&endpoint.into(), CONNECT)?;
    if stream.local_addr()?.ip() != local || stop() {
        return Err(io::ErrorKind::ConnectionAborted.into());
    }
    configure(&stream)?;
    stream.write_all(&request(manifest, op))?;
    stream.shutdown(Shutdown::Write)?;
    let start = Instant::now();
    let text = manifest.to_manifest_text();
    let mut reply = vec![0; text.len()];
    read_frame(&mut stream, &mut reply, || {
        stop() || start.elapsed() >= HANDSHAKE
    })?;
    if reply != text.as_bytes() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(stream)
}

pub(super) fn probe(
    local: Ipv4Addr,
    endpoint: SocketAddrV4,
    manifest: &SignedManifest,
    stop: impl Fn() -> bool,
) -> io::Result<()> {
    let mut stream = connect(local, endpoint, manifest, CHECK, &stop)?;
    let start = Instant::now();
    let mut header = [0; 2];
    read_frame(&mut stream, &mut header, || {
        stop() || start.elapsed() >= HANDSHAKE
    })?;
    if header != *b"MZ" {
        return Err(io::ErrorKind::InvalidData.into());
    }
    expect_end(&mut stream)
}

pub(super) fn fetch(
    local: Ipv4Addr,
    endpoint: SocketAddrV4,
    manifest: &SignedManifest,
    out: &mut File,
    stop: &impl Fn() -> bool,
    on_progress: &mut impl FnMut(u64, u64),
) -> io::Result<String> {
    // Discard any partial bytes from the previous peer before requesting data.
    out.set_len(0)?;
    out.rewind()?;
    let mut stream = connect(local, endpoint, manifest, FETCH, stop)?;
    let mut sha = PrefixSha256::new(manifest.size);
    let mut buf = vec![0; BLOCK];
    let mut received = 0;
    let start = Instant::now();
    on_progress(0, manifest.size);
    while received < manifest.size {
        let n = BLOCK.min((manifest.size - received) as usize);
        let block = Instant::now();
        read_frame(&mut stream, &mut buf[..n], || {
            stop() || block.elapsed() >= IDLE || start.elapsed() >= TRANSFER_LIMIT
        })?;
        if stop() || received == 0 && (n < 2 || &buf[..2] != b"MZ") {
            return Err(io::ErrorKind::InvalidData.into());
        }
        out.write_all(&buf[..n])?;
        sha.update(&buf[..n]);
        received += n as u64;
        on_progress(received, manifest.size);
    }
    expect_end(&mut stream)?;
    out.flush()?;
    sha.finalize_hex()
        .filter(|hash| hash == &manifest.sha256)
        .ok_or(io::ErrorKind::InvalidData.into())
}
