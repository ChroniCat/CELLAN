//! GitHub 的公开稳定版。清单和同版本 EXE 使用精确的平台文件名。
//! 不从清单或用户输入读取 URL。失联、缺包与验证失败均视为未发现新版。

use super::{AvailableUpdate, CHANNEL_TARGET, PrefixSha256, SignedManifest, UpdateSource};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(all(windows, target_arch = "x86_64"))]
mod transport;

const GITHUB: &str = "github.com";
const ASSETS: &str = "release-assets.githubusercontent.com";
const REPO: &str = "/ChroniCat/CELLAN/releases";
// The numeric repository ID is stable across releases. A new owner or CDN
// layout requires review; never follow a redirect to an arbitrary origin.
const ASSET_PREFIX: &str = "/github-production-release-asset/1455076445/";
const PROBE_LIMIT: Duration = Duration::from_secs(12);
const BAD_REPLY: &str = "GitHub 更新响应异常，请稍后重试";
const WRONG_SIZE: &str = "GitHub 更新包大小与签名清单不符";
const TIMEOUT: &str = "连接 GitHub 更新服务超时，请稍后重试";
const CANCELLED: &str = "已取消更新下载";

struct Budget {
    end: Instant,
    cancel: Option<u64>,
}

impl Budget {
    fn remaining(&self) -> Result<Duration, String> {
        if self.cancel.is_some_and(super::is_http_download_cancelled) {
            return Err(CANCELLED.into());
        }
        self.end
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| TIMEOUT.into())
    }
}

struct Endpoint {
    host: &'static str,
    path: String,
}

struct Response<B> {
    status: u16,
    location: Option<String>,
    length: Option<u64>,
    range: Option<String>,
    body: B,
}

trait Body {
    fn read(&mut self, max: usize, budget: &Budget) -> Result<&[u8], String>;
}

fn release_version(version: &str) -> bool {
    super::is_valid_version_str(version) && matches!(version.split('.').count(), 2 | 3)
}

fn eligible(m: &SignedManifest) -> bool {
    release_version(&m.version)
        && super::is_newer(&m.version, super::VERSION)
        && m.exe == "CELLAN.exe"
        && (2..=super::MAX_EXE_BYTES).contains(&m.size)
        && super::is_channel_manifest(m)
}

// The only allowed transitions are latest -> vX.Y[.Z] -> the release CDN.
// Validate the raw authority and path before handing them to WinHTTP. Leave
// the CDN query string opaque and never include it in errors or persisted data.
fn redirect(location: &str, file: &str, tag: &mut Option<String>) -> Option<Endpoint> {
    if location.len() > 8192
        || !location
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'\\' | b'#'))
    {
        return None;
    }
    let (host, tail) = location.strip_prefix("https://")?.split_once('/')?;
    let path = format!("/{tail}");
    if tag.is_none() && host == GITHUB {
        let (version, name) = path
            .strip_prefix(REPO)?
            .strip_prefix("/download/v")?
            .split_once('/')?;
        if name == file && release_version(version) {
            *tag = Some(version.to_owned());
            return Some(Endpoint { host: GITHUB, path });
        }
    } else if tag.is_some() && host == ASSETS {
        let id = path.strip_prefix(ASSET_PREFIX)?.split('?').next()?;
        if !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
            return Some(Endpoint { host: ASSETS, path });
        }
    }
    None
}

fn request<B: Body>(
    version: Option<&str>,
    peek: bool,
    budget: &Budget,
    open: &mut impl FnMut(&Endpoint, bool, &Budget) -> Result<Response<B>, String>,
) -> Result<(Response<B>, Option<String>), String> {
    let suffix = if version.is_some() {
        "exe"
    } else {
        "manifest.txt"
    };
    let file = format!("CELLAN-{CHANNEL_TARGET}.{suffix}");
    let path = match version {
        Some(v) if release_version(v) => format!("{REPO}/download/v{v}/{file}"),
        Some(_) => return Err(BAD_REPLY.into()),
        None => format!("{REPO}/latest/download/{file}"),
    };
    let mut target = Endpoint { host: GITHUB, path };
    let mut tag = version.map(str::to_owned);
    for _ in 0..=2 {
        budget.remaining()?;
        let response = open(&target, peek, budget)?;
        budget.remaining()?;
        if !super::is_redirect_status(response.status) {
            return Ok((response, tag));
        }
        if target.host != GITHUB {
            break;
        }
        target = response
            .location
            .as_deref()
            .and_then(|s| redirect(s, &file, &mut tag))
            .ok_or(BAD_REPLY)?;
    }
    Err(BAD_REPLY.into())
}

// The parent verifies and appends a trailer to a raw PE, or authenticates the
// trailer already present. No other body length is valid for a GitHub bundle.
fn bundle_length(m: &SignedManifest, n: u64) -> bool {
    n == m.size || n == m.size + super::build_trailer_bytes(m).len() as u64
}

fn probe_with<B: Body>(
    open: &mut impl FnMut(&Endpoint, bool, &Budget) -> Result<Response<B>, String>,
) -> Option<AvailableUpdate> {
    let budget = Budget {
        end: Instant::now() + PROBE_LIMIT,
        cancel: None,
    };
    let (mut manifest, tag) = request(None, false, &budget, open).ok()?;
    let limit = super::MAX_MANIFEST_BYTES;
    if manifest.status != 200
        || manifest.range.is_some()
        || manifest.length.is_some_and(|n| n == 0 || n > limit as u64)
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(limit);
    loop {
        budget.remaining().ok()?;
        let chunk = manifest.body.read(limit + 1 - bytes.len(), &budget).ok()?;
        if chunk.is_empty() {
            break;
        }
        if chunk.len() > limit - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(chunk);
    }
    if manifest.length.is_some_and(|n| n != bytes.len() as u64) {
        return None;
    }
    drop(manifest);
    let m = super::parse_signed_manifest_strict(std::str::from_utf8(&bytes).ok()?)?;
    if tag.is_some_and(|v| v != m.version) || !eligible(&m) {
        return None;
    }

    // A reachable manifest is insufficient for a mandatory upgrade. Some
    // networks block only executable assets. Never drain a full 200 response.
    let (mut exe, _) = request(Some(&m.version), true, &budget, open).ok()?;
    match exe.status {
        206 => {
            let (start, end, total) = super::parse_content_range(exe.range.as_deref()?)?;
            if (start, end) != (0, 1)
                || !bundle_length(&m, total)
                || exe.length.is_some_and(|n| n != 2)
            {
                return None;
            }
        }
        200 if exe.range.is_none() && exe.length.is_none_or(|n| bundle_length(&m, n)) => {}
        _ => return None,
    }
    let mut expected: &[u8] = b"MZ";
    while !expected.is_empty() {
        budget.remaining().ok()?;
        let part = exe.body.read(expected.len(), &budget).ok()?;
        if part.is_empty() {
            return None;
        }
        expected = expected.strip_prefix(part)?;
    }
    budget.remaining().ok()?;
    Some(AvailableUpdate {
        manifest: m,
        source: UpdateSource::GitHub,
    })
}

pub(super) fn probe() -> Option<AvailableUpdate> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    return probe_with(&mut transport::open);
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    None
}

fn download_with<B: Body>(
    manifest: &SignedManifest,
    dest: &Path,
    budget: &Budget,
    on_progress: &mut impl FnMut(u64, u64),
    open: &mut impl FnMut(&Endpoint, bool, &Budget) -> Result<Response<B>, String>,
) -> Result<Option<String>, String> {
    budget.remaining()?;
    if !eligible(manifest) {
        return Err("GitHub 更新版本、平台或签名无效".into());
    }
    let (mut exe, _) = request(Some(&manifest.version), false, budget, open)?;
    if exe.status != 200 || exe.range.is_some() {
        return Err(format!(
            "无法从 GitHub 下载更新包（HTTP {}），请稍后重试",
            exe.status
        ));
    }
    if exe.length.is_some_and(|n| !bundle_length(manifest, n)) {
        return Err(WRONG_SIZE.into());
    }
    let cap = exe
        .length
        .unwrap_or_else(|| manifest.size + super::build_trailer_bytes(manifest).len() as u64);
    let total = exe.length.unwrap_or(manifest.size);
    let mut hash = PrefixSha256::new(manifest.size);
    let mut received = 0u64;
    let mut output = std::fs::File::create_new(dest).map_err(|_| "无法创建 GitHub 更新临时文件")?;
    loop {
        budget.remaining()?;
        let amount = (cap - received + 1).min(super::IO_BUF_BYTES as u64);
        let part = exe.body.read(amount as usize, budget)?;
        budget.remaining()?;
        if part.is_empty() {
            break;
        }
        if part.len() as u64 > cap - received {
            return Err(WRONG_SIZE.into());
        }
        output
            .write_all(part)
            .map_err(|_| "写入 GitHub 更新临时文件失败")?;
        hash.update(part);
        received += part.len() as u64;
        on_progress(received.min(total), total);
    }
    if !bundle_length(manifest, received) || exe.length.is_some_and(|n| received != n) {
        return Err(WRONG_SIZE.into());
    }
    output.flush().map_err(|_| "刷新 GitHub 更新临时文件失败")?;
    // The parent checks cancellation again before verification and installation.
    Ok(hash.finalize_hex())
}

pub(super) fn download(
    manifest: &SignedManifest,
    dest: &Path,
    cancel_gen: u64,
    on_progress: &mut impl FnMut(u64, u64),
) -> Result<Option<String>, String> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let budget = Budget {
            end: Instant::now() + super::TRANSFER_LIMIT,
            cancel: Some(cancel_gen),
        };
        download_with(manifest, dest, &budget, on_progress, &mut transport::open)
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        let _ = (manifest, dest, cancel_gen, on_progress);
        Err("此平台尚未提供 GitHub 自动更新".into())
    }
}

#[cfg(test)]
mod tests;
