//! 签名更新。保留原内网、共享目录和房间接力，支持独立局域网发现和 GitHub 发行包。
//!
//! 安全模型：
//! - 发版端持有本机 ECDSA P-256 私钥（`%USERPROFILE%\.cellan-release\signing-key.blob`，不进仓库），
//!   客户端内置对应公钥 [`DEFAULT_PUBKEY_HEX`]。
//! - 每次打包生成 `manifest.txt`（含 `version / exe / size / sha256 / sig / notes`），并将签名清单作为
//!   PE Overlay 尾部标记（`CLNUPD01`）直接附着在 `CELLAN.exe` 末尾。
//! - 所有来源的安装包都必须在落盘替换前通过 **ECDSA P-256 公钥验签** 与 **SHA-256 摘要校验**。
//!   未签名的本地开发调试构建不含 `CLNUPD01` 尾部，绝不会向同事广播半成品。

pub(crate) mod channels;
mod github;
pub(crate) mod lan;

use channels::{CHANNEL_TARGET, is_channel_manifest};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// 产品正式名称（标题栏、开始页、关于窗口、应用数据目录共用）
pub const APP_NAME: &str = "CELLAN";

/// 产品英文全称（关于窗口、文档与元数据展示）
pub const APP_FULL_NAME: &str = "Concurrent Engine for Local-first, Lock-free Async Networks";

/// 当前版本（全应用唯一版本常量：开始页、关于窗口、检查更新、打包元数据共用）。
pub const VERSION: &str = "2.19";

/// 完整三段式版本号（与 Cargo.toml 及 PE FileVersion 保持一致，供关于窗口明确展示）。
pub const FULL_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 内网 HTTP 发版服务默认端口（避开常见开发端口与协作端口 7878 / 单实例端口 48765）
pub const DEFAULT_UPDATE_PORT: u16 = 48_768;

/// 官方发版签名公钥（ECDSA P-256 未压缩坐标 `X || Y`，64 字节 = 128 位十六进制）。
/// 首次运行 `scripts/publish.ps1` 时自动生成密钥对并写入此处。
pub const DEFAULT_PUBKEY_HEX: &str = "f77e05d4bf68673e27454d54fbe2c881e0996e640d037c417e9729bf941a51de40359d15e20ca966f23b69c22fa25235baba56ebb3ea748edfc31d51cbcd6054";

/// 编译期注入的默认内网更新地址（由 `scripts/publish.ps1` 自动读取发版机当前内网 IP 注入）。
pub const COMPILED_UPDATE_URL: Option<&str> = option_env!("CELLAN_DEFAULT_UPDATE_URL");

/// 编译期可选覆盖公钥（便于 CI 或自定义打包注入）
pub const COMPILED_PUBKEY_HEX: Option<&str> = option_env!("CELLAN_UPDATE_PUBKEY");

/// PE Overlay 尾部魔数：标记该 `CELLAN.exe` 末尾附带了官方签名清单
pub const TRAILER_MAGIC: &[u8; 8] = b"CLNUPD01";

pub(crate) const MAX_MANIFEST_BYTES: usize = 8 * 1024;
const MAX_EXE_BYTES: u64 = 256 * 1024 * 1024;
const IO_BUF_BYTES: usize = 256 * 1024;
const MAX_HTTP_REDIRECTS: usize = 3;

static HTTP_DOWNLOAD_CANCEL_GEN: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Cooperative cancellation signal for an in-flight HTTP or shared-directory update download.
pub(crate) fn request_cancel_http_download() {
    HTTP_DOWNLOAD_CANCEL_GEN.fetch_add(1, Ordering::AcqRel);
}

#[inline]
fn is_http_download_cancelled(start_gen: u64) -> bool {
    HTTP_DOWNLOAD_CANCEL_GEN.load(Ordering::Acquire) != start_gen
}

/// The UI creates this handle before dispatch. Cancellation and installation
/// compete for a single claim; queueing a notification is not that claim.
#[derive(Clone)]
pub(crate) struct DownloadAttempt {
    generation: u64,
    open: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl DownloadAttempt {
    pub(crate) fn new() -> Self {
        Self {
            generation: HTTP_DOWNLOAD_CANCEL_GEN.load(Ordering::Acquire),
            open: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    pub(crate) fn pending(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    pub(crate) fn try_cancel(&self) -> bool {
        self.open.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn try_install(&self) -> bool {
        !is_http_download_cancelled(self.generation) && self.open.swap(false, Ordering::AcqRel)
    }
}

#[derive(Clone, Debug)]
pub struct Remote {
    pub version: String,
    pub exe: PathBuf,
}

/// 经过格式与签名校验的发版清单
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedManifest {
    pub version: String,
    pub exe: String,
    pub size: u64,
    pub sha256: String,
    pub sig: String,
    pub notes: String,
}

/// 发现的可用更新来源
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateSource {
    /// 内网 HTTP 发版源（如 `http://192.168.x.x:48768`）
    Http { base_url: String },
    /// Signed file offered by another running instance on this network.
    Lan { endpoint: std::net::SocketAddrV4 },
    GitHub,
    /// 局域网实时协作房间内持有官方签名包的成员接力供种
    CollabPeer { peer_site: u32, peer_name: String },
    /// 已配置并带有合法签名的共享盘目录
    SharedDir { dir: PathBuf },
    /// 旧式无签名共享盘（仅提示，拒绝自动执行替换）
    LegacyNoticeOnly { exe_path: PathBuf },
    /// 已知的签名版本，重启后需重新发现当前可用的下载来源。
    PendingSource,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvailableUpdate {
    pub manifest: SignedManifest,
    pub source: UpdateSource,
}

impl AvailableUpdate {
    pub fn source_label(&self) -> String {
        match &self.source {
            UpdateSource::Lan { .. } => crate::i18n::pick("局域网内的同事", "Local network peer").into(),
            UpdateSource::GitHub => "GitHub Releases".into(),
            UpdateSource::Http { base_url } => format!("内网发版服务（{base_url}）"),
            UpdateSource::CollabPeer { peer_name, .. } => {
                format!("局域网协作成员「{peer_name}」接力同步")
            }
            UpdateSource::SharedDir { dir } => format!("共享发版目录（{}）", dir.display()),
            UpdateSource::PendingSource => "等待连接更新源".into(),
            UpdateSource::LegacyNoticeOnly { exe_path } => {
                format!("共享目录未签名包（{}）", exe_path.display())
            }
        }
    }

    pub fn can_auto_install(&self) -> bool {
        !matches!(self.source, UpdateSource::LegacyNoticeOnly { .. } | UpdateSource::PendingSource)
    }
}

/// 应用级配置目录 `%LOCALAPPDATA%\CELLAN`。
/// 首次升级时若 `%LOCALAPPDATA%\CELLAN` 尚未建立，按先后顺序从旧目录 `LANCell` 或 `SheetsNative`
/// 自动拷贝已有配置与最近文件列表，老用户的显示名与最近记录无缝保留。
pub fn app_dir_in(base: &Path) -> PathBuf {
    let d = base.join(APP_NAME);
    if !d.exists() {
        let _ = std::fs::create_dir_all(&d);
        for legacy_name in ["LANCell", "SheetsNative"] {
            let legacy = base.join(legacy_name);
            if legacy.is_dir() {
                for name in [
                    "ui.ini",
                    "recent.txt",
                    "update.txt",
                    "roots.txt",
                    "fnrecent.txt",
                    "cmdusage.txt",
                    "errorcheck.ini",
                ] {
                    let src = legacy.join(name);
                    let dst = d.join(name);
                    if src.is_file() && !dst.exists() {
                        let _ = std::fs::copy(&src, &dst);
                    }
                }
            }
        }
    } else {
        let _ = std::fs::create_dir_all(&d);
    }
    d
}

pub fn app_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    app_dir_in(Path::new(&base))
}

pub fn app_dir_opt() -> Option<PathBuf> {
    let base = std::env::var("LOCALAPPDATA").ok()?;
    Some(app_dir_in(Path::new(&base)))
}

fn settings() -> PathBuf {
    app_dir().join("update.txt")
}

#[derive(Default)]
struct SavedSettings {
    dir: Option<PathBuf>,
    url: Option<String>,
}

fn load_saved_settings() -> SavedSettings {
    let mut out = SavedSettings::default();
    let Ok(text) = std::fs::read_to_string(settings()) else {
        return out;
    };
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("dir=") {
            let v = v.trim();
            if !v.is_empty() {
                out.dir = Some(PathBuf::from(v));
            }
        } else if let Some(v) = line.strip_prefix("url=") {
            let v = v.trim();
            if !v.is_empty() {
                out.url = Some(v.to_string());
            }
        }
    }
    out
}

fn write_saved_settings(st: &SavedSettings) -> std::io::Result<()> {
    let p = settings();
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut f = std::fs::File::create(p)?;
    if let Some(url) = &st.url {
        writeln!(f, "url={url}")?;
    }
    if let Some(dir) = &st.dir {
        writeln!(f, "dir={}", dir.display())?;
    }
    Ok(())
}

/// 记住发版目录（兼容旧接口）
#[allow(dead_code)]
pub fn set_dir(dir: &Path) -> std::io::Result<()> {
    let mut st = load_saved_settings();
    st.dir = Some(dir.to_path_buf());
    write_saved_settings(&st)
}

/// 记住曾成功验签连通的内网 HTTP 更新地址
pub fn remember_http_url(url: &str) {
    let trimmed = url.trim().trim_end_matches('/').to_string();
    if trimmed.is_empty() {
        return;
    }
    let mut st = load_saved_settings();
    if st.url.as_deref() == Some(trimmed.as_str()) {
        return;
    }
    st.url = Some(trimmed);
    let _ = write_saved_settings(&st);
}

pub fn dir() -> Option<PathBuf> {
    if let Ok(v) = std::env::var("SC_UPDATE_DIR") {
        let t = v.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    // 避免在 UI 主线程同步对可能离线的 SMB 共享路径执行 `is_dir()` 阻塞；
    // 真正的可达性检查推迟到后台线程的 `probe_all_sources()` 中执行。
    load_saved_settings().dir
}

/// 按优先级汇总候选 HTTP 更新地址（去重）：
/// 1. `SC_UPDATE_URL` 环境变量（正式版仅追加候选地址，测试和调试构建可覆盖默认源）
/// 2. 编译期自动打入的发版机地址 `CELLAN_DEFAULT_UPDATE_URL`
/// 3. `%LOCALAPPDATA%\CELLAN\update.txt` 中记录的 `url=`
pub fn candidate_http_urls() -> Vec<String> {
    let mut urls = Vec::new();
    let mut push_unique = |raw: &str| {
        let clean = raw.trim().trim_end_matches('/').to_string();
        if !clean.is_empty()
            && (clean.starts_with("http://") || clean.starts_with("https://"))
            && !urls.contains(&clean)
        {
            urls.push(clean);
        }
    };
    // 正式客户端始终检查编译时配置的发版服务。
    if let Ok(env_url) = std::env::var("SC_UPDATE_URL") {
        let t = env_url.trim();
        for part in t.split(',') {
            push_unique(part);
        }
        if cfg!(any(test, debug_assertions)) {
            return urls;
        }
    }
    if let Some(compiled) = COMPILED_UPDATE_URL {
        push_unique(compiled);
    }
    if let Some(saved) = load_saved_settings().url {
        push_unique(&saved);
    }
    urls
}

/// 当前生效的发版公钥（128 位十六进制）
pub fn active_pubkey_hex() -> Option<String> {
    #[cfg(any(test, debug_assertions))]
    if let Ok(v) = std::env::var("SC_UPDATE_PUBKEY") {
        let t = v.trim().to_ascii_lowercase();
        if is_valid_hex(&t, 128) {
            return Some(t);
        }
        if t == "off" || t == "none" {
            return None;
        }
    }
    if let Some(v) = COMPILED_PUBKEY_HEX {
        let t = v.trim().to_ascii_lowercase();
        if is_valid_hex(&t, 128) {
            return Some(t);
        }
    }
    let t = DEFAULT_PUBKEY_HEX.trim().to_ascii_lowercase();
    if is_valid_hex(&t, 128) {
        Some(t)
    } else {
        None
    }
}

fn is_valid_hex(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len && s.chars().all(|c| c.is_ascii_hexdigit())
}

pub fn sanitize_notes(raw: &str) -> String {
    let joined = raw.replace("\r\n", "\n").replace('\r', "\n");
    let parts: Vec<&str> = joined
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let single = parts.join("；");
    let clipped: String = single
        .chars()
        .filter(|c| !c.is_control())
        .take(500)
        .collect();
    clipped.trim().to_string()
}

pub fn is_valid_version_str(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 32
        && version.chars().all(|c| c.is_ascii_digit() || c == '.')
        && version
            .split('.')
            .all(|seg| !seg.is_empty() && seg.len() <= 9 && seg.parse::<u64>().is_ok())
}

pub fn is_safe_exe_filename(exe: &str) -> bool {
    !exe.is_empty()
        && exe.len() <= 128
        && exe.len() > 4
        && !exe.starts_with('.')
        && !exe.contains("..")
        && exe
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && exe.to_ascii_lowercase().ends_with(".exe")
}

/// 构造待签名的规范字节串（Rust 端与 `scripts/publish.ps1` 严格字节级一致）
pub fn canonical_signing_bytes(version: &str, size: u64, sha256: &str, notes: &str) -> Vec<u8> {
    let clean_notes = sanitize_notes(notes);
    format!(
        "CELLAN-RELEASE-V1\nversion={}\nsize={}\nsha256={}\nnotes={}\n",
        version.trim(),
        size,
        sha256.trim().to_ascii_lowercase(),
        clean_notes
    )
    .into_bytes()
}

impl SignedManifest {
    pub fn to_manifest_text(&self) -> String {
        let clean_notes = sanitize_notes(&self.notes);
        format!(
            "version={}\nexe={}\nsize={}\nsha256={}\nsig={}\nnotes={}\n",
            self.version.trim(),
            self.exe.trim(),
            self.size,
            self.sha256.trim().to_ascii_lowercase(),
            self.sig.trim().to_ascii_lowercase(),
            clean_notes
        )
    }
}

/// Only the signed release metadata survives a restart. Never trust a cached
/// download URL, peer identity, or executable path as an installation source.
pub(crate) fn required_manifest() -> Option<SignedManifest> {
    let path = app_dir().join("required-update.txt");
    if std::fs::metadata(&path).ok()?.len() > MAX_MANIFEST_BYTES as u64 {
        return None;
    }
    let manifest = parse_signed_manifest(&std::fs::read_to_string(path).ok()?)?;
    (is_newer(&manifest.version, VERSION) && verify_manifest_sig(&manifest)).then_some(manifest)
}

pub(crate) fn remember_required_manifest(manifest: &SignedManifest) {
    let path = app_dir().join("required-update.txt");
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    if std::fs::write(&tmp, manifest.to_manifest_text()).and_then(|_| std::fs::rename(&tmp, path)).is_err() {
        let _ = std::fs::remove_file(tmp);
    }
}

/// 解析新版带签名的 `manifest.txt`
pub fn parse_signed_manifest(text: &str) -> Option<SignedManifest> {
    let text = text.trim_start_matches('\u{feff}');
    let mut version = None;
    let mut exe = None;
    let mut size: Option<u64> = None;
    let mut sha256 = None;
    let mut sig = None;
    let mut notes = String::new();
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(v) = line.strip_prefix("notes=") {
            notes = sanitize_notes(v);
            continue;
        }
        if line.contains('\r') {
            return None;
        }
        if let Some(v) = line.strip_prefix("version=") {
            version = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("exe=") {
            exe = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("size=") {
            size = v.trim().parse::<u64>().ok();
        } else if let Some(v) = line.strip_prefix("sha256=") {
            sha256 = Some(v.trim().to_ascii_lowercase());
        } else if let Some(v) = line.strip_prefix("sig=") {
            sig = Some(v.trim().to_ascii_lowercase());
        }
    }
    let version = version?;
    let exe = exe.unwrap_or_else(|| "CELLAN.exe".to_string());
    let size = size?;
    let sha256 = sha256?;
    let sig = sig?;
    if !is_valid_version_str(&version)
        || !is_safe_exe_filename(&exe)
        || size == 0
        || size > MAX_EXE_BYTES
        || !is_valid_hex(&sha256, 64)
        || !is_valid_hex(&sig, 128)
    {
        return None;
    }
    Some(SignedManifest {
        version,
        exe,
        size,
        sha256,
        sig,
        notes,
    })
}

/// 严格解析 `CLNUPD01` PE Overlay 尾部清单：禁止 BOM、空行、`#` 注释、未知键、重复键与未规范化 `notes`，
/// 防止未签名载荷夹带进入已安装可执行文件尾部。
fn parse_signed_manifest_strict(text: &str) -> Option<SignedManifest> {
    if text.is_empty() || text.starts_with('\u{feff}') {
        return None;
    }
    let mut version = None;
    let mut exe = None;
    let mut size: Option<u64> = None;
    let mut sha256 = None;
    let mut sig = None;
    let mut notes: Option<String> = None;
    let body = text.strip_suffix('\n').unwrap_or(text);
    for raw_line in body.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() || line.starts_with('#') || line.contains('\r') {
            return None;
        }
        if let Some(v) = line.strip_prefix("version=") {
            if version.is_some() || v != v.trim() {
                return None;
            }
            version = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("exe=") {
            if exe.is_some() || v != v.trim() {
                return None;
            }
            exe = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("size=") {
            if size.is_some() || v != v.trim() {
                return None;
            }
            size = v.parse::<u64>().ok();
        } else if let Some(v) = line.strip_prefix("sha256=") {
            if sha256.is_some() || v != v.trim() {
                return None;
            }
            sha256 = Some(v.to_ascii_lowercase());
        } else if let Some(v) = line.strip_prefix("sig=") {
            if sig.is_some() || v != v.trim() {
                return None;
            }
            sig = Some(v.to_ascii_lowercase());
        } else if let Some(v) = line.strip_prefix("notes=") {
            if notes.is_some() || v != sanitize_notes(v) {
                return None;
            }
            notes = Some(v.to_string());
        } else {
            return None;
        }
    }
    let version = version?;
    let exe = exe?;
    let size = size?;
    let sha256 = sha256?;
    let sig = sig?;
    let notes = notes.unwrap_or_default();
    if !is_valid_version_str(&version)
        || !is_safe_exe_filename(&exe)
        || size == 0
        || size > MAX_EXE_BYTES
        || !is_valid_hex(&sha256, 64)
        || !is_valid_hex(&sig, 128)
    {
        return None;
    }
    Some(SignedManifest {
        version,
        exe,
        size,
        sha256,
        sig,
        notes,
    })
}

/// 兼容旧版 3 字段 `manifest.txt`（仅用于旧测试和无签名共享盘提示）
fn parse_manifest(text: &str) -> Option<(String, String, String)> {
    let text = text.trim_start_matches('\u{feff}');
    let mut version = None;
    let mut exe = None;
    let mut sha = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("version=") {
            version = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("exe=") {
            exe = Some(v.trim().to_string());
        } else if let Some(v) = line.strip_prefix("sha256=") {
            sha = Some(v.trim().to_lowercase());
        }
    }
    let (version, exe, sha) = (version?, exe?, sha?);
    let version_ok = is_valid_version_str(&version);
    let exe_ok = is_safe_exe_filename(&exe);
    let sha_ok = is_valid_hex(&sha, 64);
    (version_ok && exe_ok && sha_ok).then_some((version, exe, sha))
}

/// 版本号比较：按点分段，数值比大小（"1.10" 比 "1.9" 新）；任意段解析溢出或非数字时返回 false。
pub fn is_newer(remote: &str, local: &str) -> bool {
    let Ok(a) = remote
        .split('.')
        .map(|x| x.parse::<u64>())
        .collect::<Result<Vec<u64>, _>>()
    else {
        return false;
    };
    let Ok(b) = local
        .split('.')
        .map(|x| x.parse::<u64>())
        .collect::<Result<Vec<u64>, _>>()
    else {
        return false;
    };
    if a.is_empty() || b.is_empty() {
        return false;
    }
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        if x != y {
            return x > y;
        }
    }
    false
}

/// 旧共享目录检查接口（兼容保留）：若无有效签名，仅提示版本号与位置，不自动安装。
pub fn check(dir: &Path) -> std::io::Result<Option<Remote>> {
    let text = std::fs::read_to_string(dir.join("manifest.txt"))?;
    let Some((version, exe, _sha256)) = parse_manifest(&text) else {
        return Err(std::io::Error::other(
            "共享目录中的更新信息格式无效，请联系管理员重新发布",
        ));
    };
    if !is_newer(&version, VERSION) {
        return Ok(None);
    }
    let exe_path = dir.join(exe);
    if !exe_path.is_file() {
        let name = exe_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("CELLAN.exe");
        return Err(std::io::Error::other(format!(
            "共享目录中缺少安装包（{name}），请联系管理员重新发布"
        )));
    }
    Ok(Some(Remote {
        version,
        exe: exe_path,
    }))
}

// ---------------------------------------------------------------------------
// 纯 Rust ECDSA P-256 验签（委托 sheetcore::p256_ecdsa，跨平台一致且兼容历史 CNG 签名）
// ---------------------------------------------------------------------------

pub(crate) mod cng {
    pub fn verify_p256_sha256(pubkey_xy: &[u8; 64], digest: &[u8; 32], sig_rs: &[u8; 64]) -> bool {
        sheetcore::p256_ecdsa::verify_prehash(pubkey_xy, digest, sig_rs)
    }

    #[cfg(test)]
    pub struct TestKeyPair {
        priv_blob: [u8; 96],
        pub pubkey_hex: String,
    }

    #[cfg(test)]
    impl TestKeyPair {
        pub fn generate() -> Self {
            let priv_blob = sheetcore::p256_ecdsa::generate_keypair_blob()
                .expect("生成测试 ECDSA P-256 密钥对");
            let pubkey_hex = hex::encode(&priv_blob[0..64]);
            Self {
                priv_blob,
                pubkey_hex,
            }
        }

        pub fn sign_digest(&self, digest: &[u8; 32]) -> String {
            let sig = sheetcore::p256_ecdsa::sign_prehash(&self.priv_blob, digest)
                .expect("ECDSA P-256 测试签名失败");
            hex::encode(sig)
        }
    }
}

/// 校验 `SignedManifest` 的 ECDSA P-256 数字签名（使用指定公钥十六进制串）
pub fn verify_manifest_sig_with_pubkey(manifest: &SignedManifest, pubkey_hex: &str) -> bool {
    if !channels::compatible_manifest(manifest)
        || !is_valid_version_str(&manifest.version)
        || !is_safe_exe_filename(&manifest.exe)
        || manifest.size == 0
        || manifest.size > MAX_EXE_BYTES
        || !is_valid_hex(&manifest.sha256, 64)
        || !is_valid_hex(&manifest.sig, 128)
        || manifest.notes != sanitize_notes(&manifest.notes)
    {
        return false;
    }
    let Ok(pub_vec) = hex::decode(pubkey_hex.trim()) else {
        return false;
    };
    let Ok(pubkey_xy): Result<[u8; 64], _> = pub_vec.try_into() else {
        return false;
    };
    let Ok(sig_vec) = hex::decode(manifest.sig.trim()) else {
        return false;
    };
    let Ok(sig_rs): Result<[u8; 64], _> = sig_vec.try_into() else {
        return false;
    };
    let msg = canonical_signing_bytes(
        &manifest.version,
        manifest.size,
        &manifest.sha256,
        &manifest.notes,
    );
    let mut hasher = Sha256::new();
    hasher.update(&msg);
    let digest_ga = hasher.finalize();
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&digest_ga);

    cng::verify_p256_sha256(&pubkey_xy, &digest, &sig_rs)
}

/// 用客户端当前生效的官方公钥校验发版清单签名
pub fn verify_manifest_sig(manifest: &SignedManifest) -> bool {
    let Some(pk) = active_pubkey_hex() else {
        return false;
    };
    verify_manifest_sig_with_pubkey(manifest, &pk)
}

// ---------------------------------------------------------------------------
// PE Overlay 尾部清单读写与流式文件完整性校验
// ---------------------------------------------------------------------------

/// 生成附着在 `CELLAN.exe` 末尾的 `CLNUPD01` 尾部字节块
pub fn build_trailer_bytes(manifest: &SignedManifest) -> Vec<u8> {
    let text = manifest.to_manifest_text();
    let body = text.as_bytes();
    let len = body.len() as u32;
    let mut out = Vec::with_capacity(body.len() + 12);
    out.extend_from_slice(body);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(TRAILER_MAGIC);
    out
}

fn sha256_prefix_of_file(path: &Path, byte_count: u64) -> Result<String, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("打开更新文件失败：{e}"))?;
    let total_len = f
        .metadata()
        .map_err(|e| format!("读取文件大小失败：{e}"))?
        .len();
    if total_len < byte_count {
        return Err(format!(
            "安装包不完整（预期至少 {} 字节，实际 {} 字节）",
            byte_count, total_len
        ));
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; IO_BUF_BYTES];
    let mut remaining = byte_count;
    while remaining > 0 {
        let to_read = (remaining as usize).min(buf.len());
        let n = f
            .read(&mut buf[..to_read])
            .map_err(|e| format!("读取更新文件失败：{e}"))?;
        if n == 0 {
            return Err("读取更新文件时意外遇到文件末尾".into());
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(hex::encode(hasher.finalize()))
}

/// 边写盘边累加前 `expected_prefix_len` 字节的 SHA-256，消除下载落盘后的整包重读哈希。
pub struct PrefixSha256 {
    hasher: Sha256,
    remaining: u64,
}

impl PrefixSha256 {
    pub fn new(expected_prefix_len: u64) -> Self {
        Self {
            hasher: Sha256::new(),
            remaining: expected_prefix_len,
        }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        if self.remaining == 0 || bytes.is_empty() {
            return;
        }
        let take = (bytes.len() as u64).min(self.remaining) as usize;
        self.hasher.update(&bytes[..take]);
        self.remaining -= take as u64;
    }

    pub fn finalize_hex(self) -> Option<String> {
        (self.remaining == 0).then(|| hex::encode(self.hasher.finalize()))
    }
}

/// 仅校验已打开文件句柄末尾的 `CLNUPD01` 签名清单与文件长度自洽性（严格校验、无未知键/注释），并回卷文件游标至 0。
pub(crate) fn inspect_signed_exe_trailer_file(f: &mut std::fs::File) -> Option<SignedManifest> {
    let file_len = f.metadata().ok()?.len();
    if file_len < 16 {
        return None;
    }
    f.seek(SeekFrom::End(-12)).ok()?;
    let mut tail = [0u8; 12];
    f.read_exact(&mut tail).ok()?;
    if &tail[4..12] != TRAILER_MAGIC {
        return None;
    }
    let manifest_len = u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]) as usize;
    if manifest_len == 0 || manifest_len > MAX_MANIFEST_BYTES {
        return None;
    }
    let trailer_total = (manifest_len + 12) as u64;
    if file_len <= trailer_total {
        return None;
    }
    f.seek(SeekFrom::End(-(trailer_total as i64))).ok()?;
    let mut raw = vec![0u8; manifest_len];
    f.read_exact(&mut raw).ok()?;
    let text = std::str::from_utf8(&raw).ok()?;
    let manifest = parse_signed_manifest_strict(text)?;
    if file_len != manifest.size.saturating_add(trailer_total) {
        return None;
    }
    if !verify_manifest_sig(&manifest) {
        return None;
    }
    f.seek(SeekFrom::Start(0)).ok()?;
    Some(manifest)
}

/// 仅校验可执行文件末尾的 `CLNUPD01` 签名清单与文件长度自洽性（只读末尾 <= 8 KB，不做全文件哈希）。
pub fn inspect_signed_exe_trailer(exe_path: &Path) -> Option<SignedManifest> {
    let mut f = std::fs::File::open(exe_path).ok()?;
    inspect_signed_exe_trailer_file(&mut f)
}

/// 检查任意一个 `CELLAN.exe` 是否带有合法且自洽的官方签名尾部（`CLNUPD01`），并校验全文件 SHA-256。
pub fn inspect_signed_exe(exe_path: &Path) -> Option<SignedManifest> {
    let manifest = inspect_signed_exe_trailer(exe_path)?;
    let got_sha = sha256_prefix_of_file(exe_path, manifest.size).ok()?;
    if !got_sha.eq_ignore_ascii_case(&manifest.sha256) {
        return None;
    }
    Some(manifest)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ExeDiskStamp {
    path: PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

fn exe_disk_stamp(path: &Path) -> Option<ExeDiskStamp> {
    let md = std::fs::metadata(path).ok()?;
    Some(ExeDiskStamp {
        path: path.to_path_buf(),
        len: md.len(),
        modified: md.modified().ok(),
    })
}

#[derive(Clone)]
struct LocalBundleCacheEntry {
    epoch: u64,
    stamp: Option<ExeDiskStamp>,
    bundle: Option<(PathBuf, SignedManifest)>,
}

struct LocalBundleCacheState {
    entry: Option<LocalBundleCacheEntry>,
    warming_epoch: Option<u64>,
}

impl LocalBundleCacheState {
    const fn new() -> Self {
        Self {
            entry: None,
            warming_epoch: None,
        }
    }

    fn invalidate(&mut self) {
        self.entry = None;
        self.warming_epoch = None;
    }

    fn get_fresh(
        &mut self,
        epoch: u64,
        cur_stamp: &Option<ExeDiskStamp>,
    ) -> Option<Option<(PathBuf, SignedManifest)>> {
        if let Some(entry) = &self.entry {
            if entry.epoch == epoch && &entry.stamp == cur_stamp {
                return Some(entry.bundle.clone());
            }
            // Disk executable changed (e.g., replaced in place); discard stale cached manifest.
            self.entry = None;
            self.warming_epoch = None;
        }
        None
    }

    fn store_if_current(
        &mut self,
        start_epoch: u64,
        live_epoch: u64,
        stamp: Option<ExeDiskStamp>,
        live_stamp: Option<ExeDiskStamp>,
        bundle: Option<(PathBuf, SignedManifest)>,
    ) -> Option<(PathBuf, SignedManifest)> {
        if self.warming_epoch == Some(start_epoch) {
            self.warming_epoch = None;
        }
        if start_epoch == live_epoch && stamp == live_stamp {
            self.entry = Some(LocalBundleCacheEntry {
                epoch: start_epoch,
                stamp,
                bundle: bundle.clone(),
            });
            bundle
        } else {
            None
        }
    }
}

static LOCAL_BUNDLE_CACHE: std::sync::Mutex<LocalBundleCacheState> =
    std::sync::Mutex::new(LocalBundleCacheState::new());
static LOCAL_BUNDLE_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 主动失效本机签名安装包缓存（如 `install_in_place` 原地替换磁盘 exe 后立即调用，
/// 防止未重启进程用旧版本清单继续对外供种新版字节）。
pub(crate) fn invalidate_local_signed_bundle_cache() {
    LOCAL_BUNDLE_EPOCH.fetch_add(1, Ordering::AcqRel);
    let mut g = LOCAL_BUNDLE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    g.invalidate();
}

fn compute_local_signed_bundle_for(
    exe: &Path,
    expected_version: &str,
) -> (Option<ExeDiskStamp>, Option<(PathBuf, SignedManifest)>) {
    let stamp = exe_disk_stamp(exe);
    let bundle = inspect_signed_exe(exe)
        .filter(|m| m.version == expected_version)
        .map(|m| (exe.to_path_buf(), m));
    (stamp, bundle)
}

fn compute_local_signed_bundle() -> Option<(PathBuf, SignedManifest)> {
    let exe = std::env::current_exe().ok()?;
    compute_local_signed_bundle_for(&exe, VERSION).1
}

fn compute_and_cache_local_signed_bundle() -> Option<(PathBuf, SignedManifest)> {
    let start_epoch = LOCAL_BUNDLE_EPOCH.load(Ordering::Acquire);
    let exe = std::env::current_exe().ok();
    let (stamp, bundle) = match exe.as_deref() {
        Some(path) => compute_local_signed_bundle_for(path, VERSION),
        None => (None, None),
    };
    let live_epoch = LOCAL_BUNDLE_EPOCH.load(Ordering::Acquire);
    let live_stamp = exe.as_deref().and_then(exe_disk_stamp);
    let mut g = LOCAL_BUNDLE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    g.store_if_current(start_epoch, live_epoch, stamp, live_stamp, bundle)
}

/// 触发后台异步预热 `local_signed_bundle()` 缓存（立即返回，绝不阻塞调用线程）；
/// 若缓存已就绪且磁盘 exe 未变化则直接返回克隆。
pub fn try_cached_local_signed_bundle() -> Option<(PathBuf, SignedManifest)> {
    if cfg!(test) {
        return compute_local_signed_bundle();
    }
    let epoch = LOCAL_BUNDLE_EPOCH.load(Ordering::Acquire);
    let cur_stamp = std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(exe_disk_stamp);
    let need_spawn = {
        let mut g = LOCAL_BUNDLE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = g.get_fresh(epoch, &cur_stamp) {
            return cached;
        }
        if g.warming_epoch != Some(epoch) {
            g.warming_epoch = Some(epoch);
            true
        } else {
            false
        }
    };
    if need_spawn {
        crate::bg_gate::spawn_named("cellan-update", || {
            let _ = compute_and_cache_local_signed_bundle();
        });
    }
    None
}

/// 异步获取本机已签名安装包：若缓存已热且磁盘 exe 未变化则当场回调，否则放入后台线程校验后再回调，避免 UI 主线程同步算 60 MB SHA-256。
pub fn warm_local_signed_bundle_async(
    on_ready: impl FnOnce(Option<(PathBuf, SignedManifest)>) + Send + 'static,
) {
    let epoch = LOCAL_BUNDLE_EPOCH.load(Ordering::Acquire);
    let cur_stamp = std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(exe_disk_stamp);
    {
        let mut g = LOCAL_BUNDLE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = g.get_fresh(epoch, &cur_stamp) {
            drop(g);
            on_ready(cached);
            return;
        }
    }
    crate::bg_gate::spawn_named("cellan-update", move || {
        let val = compute_and_cache_local_signed_bundle();
        on_ready(val);
    });
}

/// 若当前正在运行的 `CELLAN.exe` 是经过官方签名的正式发行版，返回 `(自身路径, 签名清单)`。
/// 本地 `cargo run` / `cargo test` 未签名开发版返回 `None`，不会对外接力广播。
pub fn local_signed_bundle() -> Option<(PathBuf, SignedManifest)> {
    if cfg!(test) {
        return compute_local_signed_bundle();
    }
    let epoch = LOCAL_BUNDLE_EPOCH.load(Ordering::Acquire);
    let cur_stamp = std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(exe_disk_stamp);
    {
        let mut g = LOCAL_BUNDLE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = g.get_fresh(epoch, &cur_stamp) {
            return cached;
        }
    }
    compute_and_cache_local_signed_bundle()
}

/// 对下载落盘的临时文件执行严格的「公钥验签 + SHA-256 全量校验 + 尾部补全」。
/// 若调用方已在流式写盘时计算完前 `expected.size` 字节的 SHA-256，传入 `precomputed_sha256` 可彻底省去落盘后的全文件重读；
/// 若文件已带 `CLNUPD01` 尾部，仅校验尾部清单与元信息，不再重读整包做第二遍 SHA-256。
pub fn verify_and_finalize_staged_exe_with_sha(
    staged_path: &Path,
    expected: &SignedManifest,
    precomputed_sha256: Option<&str>,
) -> Result<(), String> {
    if !is_newer(&expected.version, VERSION) {
        return Err(format!(
            "更新包版本（v{}）不高于当前版本（v{}），已拒绝安装",
            expected.version, VERSION
        ));
    }
    if !verify_manifest_sig(expected) {
        return Err("更新包数字签名校验未通过，已拒绝安装".into());
    }
    let file_len = std::fs::metadata(staged_path)
        .map_err(|e| format!("无法读取已下载安装包信息：{e}"))?
        .len();
    if file_len < expected.size {
        return Err(format!(
            "下载文件不完整（预期 {} 字节，已接收 {} 字节）",
            expected.size, file_len
        ));
    }
    match precomputed_sha256 {
        Some(got_sha) => {
            if !got_sha.eq_ignore_ascii_case(&expected.sha256) {
                return Err("更新包 SHA-256 摘要不匹配（文件损坏或被篡改），已拒绝安装".into());
            }
        }
        None => {
            let got_sha = sha256_prefix_of_file(staged_path, expected.size)?;
            if !got_sha.eq_ignore_ascii_case(&expected.sha256) {
                return Err("更新包 SHA-256 摘要不匹配（文件损坏或被篡改），已拒绝安装".into());
            }
        }
    }

    if file_len == expected.size {
        let trailer = build_trailer_bytes(expected);
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(staged_path)
            .map_err(|e| format!("写入签名尾部失败：{e}"))?;
        f.write_all(&trailer)
            .and_then(|_| f.flush())
            .map_err(|e| format!("刷新签名尾部失败：{e}"))?;
        return Ok(());
    }

    // 文件已带尾部：前面已验证主体前 `expected.size` 字节的 SHA-256 与 expected 一致，
    // 这里严格验证末尾 `CLNUPD01` 尾部清单（禁止注释/未知键）、签名与总长度严格匹配，彻底避免第二遍 60 MB 哈希。
    let Some(embedded) = inspect_signed_exe_trailer(staged_path) else {
        return Err("更新包附加数据异常，已拒绝安装".into());
    };
    if embedded.version != expected.version
        || embedded.exe != expected.exe
        || embedded.size != expected.size
        || !embedded.sha256.eq_ignore_ascii_case(&expected.sha256)
        || !embedded.sig.eq_ignore_ascii_case(&expected.sig)
        || embedded.notes != expected.notes
    {
        return Err("更新包内嵌签名清单与通告不一致，已拒绝安装".into());
    }
    Ok(())
}

/// 对下载落盘的临时文件执行严格的「公钥验签 + SHA-256 全量校验 + 尾部补全」
#[allow(dead_code)]
pub fn verify_and_finalize_staged_exe(
    staged_path: &Path,
    expected: &SignedManifest,
) -> Result<(), String> {
    verify_and_finalize_staged_exe_with_sha(staged_path, expected, None)
}

// ---------------------------------------------------------------------------
// 轻量内网直连 HTTP 客户端（绕过企业系统代理直连内网 IP，防 502 与长阻塞）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct ParsedHttpBase {
    host_header: String,
    connect_host: String,
    port: u16,
    prefix: String,
}

#[derive(Clone, Debug)]
struct ParsedHttpTarget {
    base: ParsedHttpBase,
    req_path: String,
}

fn parse_http_base(raw: &str) -> Result<ParsedHttpBase, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| format!("仅支持内网 http:// 更新源：{trimmed}"))?;
    let (authority, path_part) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err("更新地址缺少主机名或 IP".into());
    }
    let (connect_host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let end = after_bracket
            .find(']')
            .ok_or_else(|| "IPv6 地址格式错误".to_string())?;
        let h = &after_bracket[..end];
        let tail = &after_bracket[end + 1..];
        let p = if let Some(ps) = tail.strip_prefix(':') {
            ps.parse::<u16>().map_err(|_| "端口号无效".to_string())?
        } else {
            80
        };
        (h.to_string(), p)
    } else if let Some((h, ps)) = authority.rsplit_once(':') {
        let p = ps.parse::<u16>().map_err(|_| "端口号无效".to_string())?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), 80)
    };
    if connect_host.is_empty() || port == 0 {
        return Err("更新地址主机或端口无效".into());
    }
    Ok(ParsedHttpBase {
        host_header: authority.to_string(),
        connect_host,
        port,
        prefix: path_part.trim_end_matches('/').to_string(),
    })
}

fn parse_http_target(raw_url: &str) -> Result<ParsedHttpTarget, String> {
    let no_frag = raw_url.trim().split('#').next().unwrap_or("");
    if no_frag.is_empty()
        || no_frag.len() > 2048
        || no_frag.bytes().any(|b| b <= 0x20 || b == 0x7F)
    {
        return Err("更新源地址格式异常，请联系管理员检查更新源".into());
    }
    let rest = if no_frag.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("http://")) {
        &no_frag[7..]
    } else {
        return Err("更新源仅支持内网明文地址重定向，请联系管理员检查更新源".into());
    };
    let split_idx = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..split_idx];
    let tail = &rest[split_idx..];
    let base = parse_http_base(&format!("http://{authority}"))?;
    let req_path = if tail.is_empty() {
        "/".to_string()
    } else if tail.starts_with('?') {
        format!("/{tail}")
    } else {
        tail.to_string()
    };
    Ok(ParsedHttpTarget { base, req_path })
}

fn resolve_redirect_target(
    current: &ParsedHttpTarget,
    location: &str,
) -> Result<ParsedHttpTarget, String> {
    let loc = location.trim().split('#').next().unwrap_or("");
    if loc.is_empty() || loc.len() > 2048 || loc.bytes().any(|b| b <= 0x20 || b == 0x7F) {
        return Err("更新源重定向地址无效，请联系管理员检查更新源".into());
    }
    if loc.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("http://")) {
        return parse_http_target(loc);
    }
    if let Some(after_slashes) = loc.strip_prefix("//") {
        return parse_http_target(&format!("http://{after_slashes}"));
    }
    let first_delim = loc.find(['/', '?']).unwrap_or(loc.len());
    if loc[..first_delim].contains(':') {
        return Err("更新源重定向到不受支持的协议，已拒绝，请联系管理员检查更新源".into());
    }
    let req_path = if loc.starts_with('/') {
        loc.to_string()
    } else if loc.starts_with('?') {
        let base_path = current.req_path.split('?').next().unwrap_or("/");
        let base_path = if base_path.is_empty() { "/" } else { base_path };
        format!("{base_path}{loc}")
    } else {
        let base_path = current.req_path.split('?').next().unwrap_or("/");
        let dir_prefix = match base_path.rfind('/') {
            Some(pos) => &base_path[..=pos],
            None => "/",
        };
        format!("{dir_prefix}{loc}")
    };
    Ok(ParsedHttpTarget {
        base: ParsedHttpBase {
            host_header: current.base.host_header.clone(),
            connect_host: current.base.connect_host.clone(),
            port: current.base.port,
            prefix: String::new(),
        },
        req_path,
    })
}

#[inline]
fn is_redirect_status(code: u16) -> bool {
    matches!(code, 301 | 302 | 303 | 307 | 308)
}

fn connect_http_direct(base: &ParsedHttpBase, timeout: Duration) -> Result<TcpStream, String> {
    let addrs: Vec<SocketAddr> = (base.connect_host.as_str(), base.port)
        .to_socket_addrs()
        .map_err(|e| format!("解析更新源地址失败：{e}"))?
        .collect();
    if addrs.is_empty() {
        return Err("无法解析更新源地址".into());
    }
    let deadline = std::time::Instant::now() + timeout;
    let mut last_err = None;
    for (idx, addr) in addrs.iter().enumerate() {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        let left = (addrs.len() - idx) as u32;
        let per_attempt = if left <= 1 {
            remaining
        } else {
            (remaining / left)
                .max(Duration::from_millis(500))
                .min(remaining)
        };
        match TcpStream::connect_timeout(addr, per_attempt) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(match last_err {
        Some(_) => "连接内网更新服务超时或暂未在线，请稍后重试".into(),
        None => "连接内网更新服务超时或暂未在线，请稍后重试".into(),
    })
}

const MAX_HTTP_LINE_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HttpLineErr {
    Timeout,
    Io,
    TooLong,
    InvalidUtf8,
}

impl HttpLineErr {
    fn client_message(self) -> String {
        match self {
            Self::Timeout => "检查更新超时，请稍后重试".into(),
            Self::Io => "检查更新时网络连接中断，请稍后重试".into(),
            Self::TooLong | Self::InvalidUtf8 => {
                "更新服务响应格式异常，请联系管理员检查更新源".into()
            }
        }
    }
}

fn read_bounded_http_line_typed(
    reader: &mut BufReader<TcpStream>,
    max_len: usize,
    deadline: std::time::Instant,
) -> Result<Option<String>, HttpLineErr> {
    let mut buf = Vec::new();
    let n = loop {
        let before = buf.len();
        let rem_cap = (max_len as u64).saturating_add(1).saturating_sub(before as u64);
        match crate::read_deadline::DeadlineReader::new(reader, deadline)
            .take(rem_cap)
            .read_until(b'\n', &mut buf)
        {
            Ok(n) => break before + n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Err(HttpLineErr::Timeout);
            }
            Err(_) => return Err(HttpLineErr::Io),
        }
    };
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_len {
        return Err(HttpLineErr::TooLong);
    }
    let line = String::from_utf8(buf).map_err(|_| HttpLineErr::InvalidUtf8)?;
    Ok(Some(line))
}

fn read_bounded_http_line(
    reader: &mut BufReader<TcpStream>,
    max_len: usize,
    deadline: std::time::Instant,
) -> Result<Option<String>, String> {
    read_bounded_http_line_typed(reader, max_len, deadline).map_err(HttpLineErr::client_message)
}

struct HttpResponseHead {
    code: u16,
    content_len: Option<u64>,
    /// `Content-Range: bytes <start>-<end>/<total>` 的起点、终点与总长。
    range: Option<(u64, u64, u64)>,
    chunked: bool,
    location: Option<String>,
}

fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let trimmed = value.trim();
    if !trimmed.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("bytes ")) {
        return None;
    }
    let (span, total) = trimmed[6..].trim_start().split_once('/')?;
    let (start, end) = span.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    let total: u64 = total.trim().parse().ok()?;
    (start <= end && end < total).then_some((start, end, total))
}

fn read_http_response_head(
    reader: &mut BufReader<TcpStream>,
    deadline: std::time::Instant,
) -> Result<HttpResponseHead, String> {
    let Some(status_line) = read_bounded_http_line(reader, MAX_HTTP_LINE_BYTES, deadline)? else {
        return Err("更新服务提前关闭了连接".into());
    };
    let mut parts = status_line.split_whitespace();
    let _http_ver = parts.next().unwrap_or("");
    let code: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "更新服务响应格式异常，请联系管理员检查更新源".to_string())?;
    let mut content_len: Option<u64> = None;
    let mut range = None;
    let mut chunked = false;
    let mut location = None;
    let mut header_bytes = 0usize;
    let mut saw_end = false;
    loop {
        let Some(line) = read_bounded_http_line(reader, MAX_HTTP_LINE_BYTES, deadline)? else {
            break;
        };
        if line == "\r\n" || line == "\n" {
            saw_end = true;
            break;
        }
        header_bytes += line.len();
        if header_bytes > 16 * 1024 {
            return Err("更新服务响应格式异常，请联系管理员检查更新源".into());
        }
        if let Some((name, val)) = line.split_once(':') {
            let name = name.trim();
            if name.eq_ignore_ascii_case("content-length") {
                let parsed = val
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| "更新服务响应格式异常，请联系管理员检查更新源".to_string())?;
                if let Some(prev) = content_len
                    && prev != parsed
                {
                    return Err("更新服务响应格式异常，请联系管理员检查更新源".into());
                }
                content_len = Some(parsed);
            } else if name.eq_ignore_ascii_case("content-range") {
                range = parse_content_range(val);
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                for tok in val.split(',') {
                    let tok = tok.trim();
                    if tok.is_empty() || tok.eq_ignore_ascii_case("identity") {
                        continue;
                    }
                    if tok.eq_ignore_ascii_case("chunked") {
                        chunked = true;
                    } else {
                        return Err("更新服务响应格式异常，请联系管理员检查更新源".into());
                    }
                }
            } else if name.eq_ignore_ascii_case("location") && location.is_none() {
                let loc = val.trim();
                if !loc.is_empty() {
                    location = Some(loc.to_string());
                }
            }
        }
    }
    if !saw_end {
        return Err("更新服务提前关闭了连接".into());
    }
    if chunked {
        content_len = None;
    }
    Ok(HttpResponseHead {
        code,
        content_len,
        range,
        chunked,
        location,
    })
}

enum ChunkedReadErr {
    Retry(String),
    Fatal(String),
}

fn read_chunked_body(
    reader: &mut BufReader<TcpStream>,
    deadline: std::time::Instant,
    stall_timeout: Duration,
    max_total_bytes: u64,
    cancel_gen: Option<u64>,
    buf: &mut [u8],
    mut on_bytes: impl FnMut(&[u8]) -> Result<(), ChunkedReadErr>,
) -> Result<(), ChunkedReadErr> {
    use ChunkedReadErr::{Fatal, Retry};
    let bad_chunk = || "更新服务响应格式异常，请联系管理员检查更新源".to_string();
    let mut total_read = 0u64;
    loop {
        if let Some(cgen) = cancel_gen
            && is_http_download_cancelled(cgen)
        {
            return Err(Fatal("已取消更新下载".into()));
        }
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return Err(Fatal("检查或下载更新超时，请稍后重试".into()));
        };
        if remaining.is_zero() {
            return Err(Fatal("检查或下载更新超时，请稍后重试".into()));
        }
        let line_deadline = std::time::Instant::now() + remaining.min(stall_timeout);
        let size_line = match read_bounded_http_line_typed(reader, MAX_HTTP_LINE_BYTES, line_deadline)
        {
            Ok(Some(line)) => line,
            Ok(None) => return Err(Retry("更新服务提前关闭了连接".into())),
            Err(HttpLineErr::Timeout | HttpLineErr::Io) => {
                return Err(Retry("下载中断：网络连接异常".into()));
            }
            Err(HttpLineErr::TooLong | HttpLineErr::InvalidUtf8) => return Err(Fatal(bad_chunk())),
        };
        let size_token = size_line
            .trim_end_matches(['\r', '\n'])
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        if size_token.is_empty() || size_token.len() > 16 {
            return Err(Fatal(bad_chunk()));
        }
        let chunk_size = u64::from_str_radix(size_token, 16).map_err(|_| Fatal(bad_chunk()))?;
        if chunk_size == 0 {
            let mut trailer_bytes = 0usize;
            loop {
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    return Err(Fatal("检查或下载更新超时，请稍后重试".into()));
                };
                if rem.is_zero() {
                    return Err(Fatal("检查或下载更新超时，请稍后重试".into()));
                }
                let tr_deadline = std::time::Instant::now() + rem.min(stall_timeout);
                let line = match read_bounded_http_line_typed(
                    reader,
                    MAX_HTTP_LINE_BYTES,
                    tr_deadline,
                ) {
                    Ok(Some(line)) => line,
                    Ok(None) => return Err(Retry("更新服务提前关闭了连接".into())),
                    Err(HttpLineErr::Timeout | HttpLineErr::Io) => {
                        return Err(Retry("下载中断：网络连接异常".into()));
                    }
                    Err(HttpLineErr::TooLong | HttpLineErr::InvalidUtf8) => {
                        return Err(Fatal(bad_chunk()));
                    }
                };
                if line == "\r\n" || line == "\n" {
                    return Ok(());
                }
                trailer_bytes += line.len();
                if trailer_bytes > 16 * 1024 {
                    return Err(Fatal(bad_chunk()));
                }
            }
        }
        if chunk_size > max_total_bytes.saturating_sub(total_read) {
            return Err(Fatal("下载数据超过大小上限".into()));
        }
        let mut left = chunk_size;
        while left > 0 {
            if let Some(cgen) = cancel_gen
                && is_http_download_cancelled(cgen)
            {
                return Err(Fatal("已取消更新下载".into()));
            }
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return Err(Fatal("检查或下载更新超时，请稍后重试".into()));
            };
            if rem.is_zero() {
                return Err(Fatal("检查或下载更新超时，请稍后重试".into()));
            }
            let _ = reader
                .get_ref()
                .set_read_timeout(Some(rem.min(stall_timeout)));
            let to_read = (left as usize).min(buf.len());
            let n = match reader.read(&mut buf[..to_read]) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(Retry(format!("下载中断：{e}"))),
            };
            if n == 0 {
                return Err(Retry("下载中断：更新服务提前关闭了连接".into()));
            }
            total_read += n as u64;
            left -= n as u64;
            on_bytes(&buf[..n])?;
        }
        let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return Err(Fatal("检查或下载更新超时，请稍后重试".into()));
        };
        if rem.is_zero() {
            return Err(Fatal("检查或下载更新超时，请稍后重试".into()));
        }
        let term_deadline = std::time::Instant::now() + rem.min(stall_timeout);
        match read_bounded_http_line_typed(reader, 2, term_deadline) {
            Ok(Some(line)) if line == "\r\n" || line == "\n" => {}
            Ok(None) => return Err(Retry("更新服务提前关闭了连接".into())),
            Err(HttpLineErr::Timeout | HttpLineErr::Io) => {
                return Err(Retry("下载中断：网络连接异常".into()));
            }
            _ => return Err(Fatal(bad_chunk())),
        }
    }
}

fn check_http_with_pubkey(
    base_url: &str,
    pubkey_hex: Option<&str>,
) -> Result<(Option<AvailableUpdate>, String), String> {
    let parsed = parse_http_base(base_url)?;
    let mut target = ParsedHttpTarget {
        req_path: format!("{}/manifest.txt", parsed.prefix),
        base: parsed,
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let mut redirects = 0usize;
    let (mut reader, head) = loop {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return Err("检查更新超时，请稍后重试或联系管理员检查网络".into());
        };
        if remaining.is_zero() {
            return Err("检查更新超时，请稍后重试或联系管理员检查网络".into());
        }
        let mut stream =
            connect_http_direct(&target.base, remaining.min(Duration::from_millis(2_200)))?;
        let _ = stream.set_write_timeout(Some(remaining.min(Duration::from_secs(3))));
        let _ = stream.set_read_timeout(Some(remaining.min(Duration::from_secs(4))));
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: CELLAN/{VERSION}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n",
            target.req_path, target.base.host_header
        );
        stream
            .write_all(req.as_bytes())
            .and_then(|_| stream.flush())
            .map_err(|_| "连接更新服务失败，请检查网络连接后重试".to_string())?;

        let mut reader = BufReader::new(stream);
        let head = read_http_response_head(&mut reader, deadline)?;
        if is_redirect_status(head.code) {
            if redirects >= MAX_HTTP_REDIRECTS {
                return Err("更新源重定向次数过多，请联系管理员检查更新源".into());
            }
            let Some(loc) = head.location.as_deref() else {
                return Err("更新服务响应异常，请稍后重试或联系管理员检查更新源".into());
            };
            target = resolve_redirect_target(&target, loc)?;
            redirects += 1;
            continue;
        }
        break (reader, head);
    };

    if head.code != 200 {
        return Err(match head.code {
            404 => "更新服务暂未发布安装包，请联系管理员检查更新源".into(),
            401 | 403 => "无权访问内网更新源，请联系管理员检查访问权限".into(),
            500..=599 => "内网更新服务暂时不可用，请稍后重试或联系管理员".into(),
            _ => "更新服务响应异常，请稍后重试或联系管理员检查更新源".into(),
        });
    }
    if let Some(len) = head.content_len {
        if len > MAX_MANIFEST_BYTES as u64 {
            return Err("更新服务返回的更新信息异常，已忽略此更新源，请联系管理员重新发布".into());
        }
    }
    let mut body = Vec::new();
    let mut chunk = [0u8; 4096];
    if head.chunked {
        read_chunked_body(
            &mut reader,
            deadline,
            Duration::from_secs(4),
            MAX_MANIFEST_BYTES as u64,
            None,
            &mut chunk,
            |bytes| {
                body.extend_from_slice(bytes);
                Ok(())
            },
        )
        .map_err(|e| -> String {
            match e {
                ChunkedReadErr::Retry(_) => "读取更新信息失败，请检查网络连接后重试".into(),
                ChunkedReadErr::Fatal(_) => {
                    "更新服务返回的更新信息异常，已忽略此更新源，请联系管理员重新发布".into()
                }
            }
        })?;
    } else if let Some(len) = head.content_len {
        let target_len = len as usize;
        body.reserve(target_len.min(MAX_MANIFEST_BYTES));
        while body.len() < target_len {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return Err("检查更新超时，请稍后重试或联系管理员检查网络".into());
            };
            if remaining.is_zero() {
                return Err("检查更新超时，请稍后重试或联系管理员检查网络".into());
            }
            let _ = reader.get_ref().set_read_timeout(Some(remaining));
            let want = (target_len - body.len()).min(chunk.len());
            let n = match reader.read(&mut chunk[..want]) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Err("读取更新信息失败，请检查网络连接后重试".into()),
            };
            if n == 0 {
                return Err("更新服务提前关闭了连接，请稍后重试".into());
            }
            body.extend_from_slice(&chunk[..n]);
        }
    } else {
        loop {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return Err("检查更新超时，请稍后重试或联系管理员检查网络".into());
            };
            if remaining.is_zero() {
                return Err("检查更新超时，请稍后重试或联系管理员检查网络".into());
            }
            let _ = reader.get_ref().set_read_timeout(Some(remaining));
            let n = match reader.read(&mut chunk) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Err("读取更新信息失败，请检查网络连接后重试".into()),
            };
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
            if body.len() > MAX_MANIFEST_BYTES {
                return Err("更新服务返回的更新信息异常，已忽略此更新源，请联系管理员重新发布".into());
            }
        }
    }
    let text = String::from_utf8(body)
        .map_err(|_| "更新包信息格式无效，已忽略此更新源，请联系管理员重新发布".to_string())?;
    let manifest = parse_signed_manifest(&text)
        .ok_or_else(|| "更新包缺少安全签名或格式无效，已忽略此更新源，请联系管理员重新发布".to_string())?;
    let sig_ok = pubkey_hex.is_some_and(|pk| verify_manifest_sig_with_pubkey(&manifest, pk));
    if !sig_ok {
        return Err("更新包安全校验未通过，已忽略此更新源，请联系管理员重新发布".into());
    }
    let clean_url = if redirects > 0 {
        let path_no_q = target.req_path.split('?').next().unwrap_or("");
        if let Some(dir_prefix) = path_no_q.strip_suffix("/manifest.txt") {
            format!("http://{}{}", target.base.host_header, dir_prefix)
        } else {
            base_url.trim().trim_end_matches('/').to_string()
        }
    } else {
        base_url.trim().trim_end_matches('/').to_string()
    };
    if !is_newer(&manifest.version, VERSION) {
        return Ok((None, clean_url));
    }
    Ok((
        Some(AvailableUpdate {
            manifest,
            source: UpdateSource::Http {
                base_url: clean_url.clone(),
            },
        }),
        clean_url,
    ))
}

/// 检查单个内网 HTTP 更新源是否有经过合法签名的新版本
pub fn check_http(base_url: &str) -> Result<Option<AvailableUpdate>, String> {
    let pk = active_pubkey_hex();
    let (avail, clean_url) = check_http_with_pubkey(base_url, pk.as_deref())?;
    remember_http_url(&clean_url);
    Ok(avail)
}

fn check_shared_dir_with_pubkey(
    dir: &Path,
    pubkey_hex: Option<&str>,
) -> Result<Option<AvailableUpdate>, String> {
    let text = std::fs::read_to_string(dir.join("manifest.txt"))
        .map_err(|_| "无法读取共享目录中的更新信息，请确认共享路径可访问或联系管理员".to_string())?;
    if let Some(signed) = parse_signed_manifest(&text) {
        let sig_ok = pubkey_hex.is_some_and(|pk| verify_manifest_sig_with_pubkey(&signed, pk));
        if !sig_ok {
            return Err("共享目录中的更新包安全校验未通过，已忽略，请联系管理员重新发布".into());
        }
        if !is_newer(&signed.version, VERSION) {
            return Ok(None);
        }
        let exe_path = dir.join(&signed.exe);
        if !exe_path.is_file() {
            return Err(format!(
                "共享目录中缺少安装包（{}），请联系管理员重新发布",
                signed.exe
            ));
        }
        return Ok(Some(AvailableUpdate {
            manifest: signed,
            source: UpdateSource::SharedDir {
                dir: dir.to_path_buf(),
            },
        }));
    }
    match check(dir) {
        Ok(Some(remote)) => Ok(Some(AvailableUpdate {
            manifest: SignedManifest {
                version: remote.version,
                exe: "CELLAN.exe".into(),
                size: 0,
                sha256: String::new(),
                sig: String::new(),
                notes: String::new(),
            },
            source: UpdateSource::LegacyNoticeOnly {
                exe_path: remote.exe,
            },
        })),
        Ok(None) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// 检查共享目录（若包含合法签名清单则支持一键自动更新；若为旧式无签名清单则仅提示）
pub fn check_shared_dir(dir: &Path) -> Result<Option<AvailableUpdate>, String> {
    let pk = active_pubkey_hex();
    check_shared_dir_with_pubkey(dir, pk.as_deref())
}

fn is_unc_network_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.starts_with(r"\\") || s.starts_with("//")
}

/// 并行探测所有已配置 HTTP 更新源，回退检查共享目录（UNC 共享带 3 秒超时保护，防离线卡死）
pub fn probe_all_sources() -> Result<Option<AvailableUpdate>, String> {
    probe_sources_at_least(None)
}

pub(crate) fn probe_sources_at_least(current: Option<&str>) -> Result<Option<AvailableUpdate>, String> {
    probe_configured_sources(current, None)
}

fn probe_configured_sources(
    current: Option<&str>,
    avoid: Option<&UpdateSource>,
) -> Result<Option<AvailableUpdate>, String> {
    let cached = required_manifest();
    let acceptable = |offer: &AvailableUpdate| {
        if avoid == Some(&offer.source) && current == Some(offer.manifest.version.as_str()) {
            return false;
        }
        current.into_iter().chain(cached.as_ref().map(|m| m.version.as_str()))
            .all(|floor| offer.manifest.version == floor || is_newer(&offer.manifest.version, floor))
    };
    let urls = candidate_http_urls();
    let raw_shared = dir();
    if urls.is_empty() && raw_shared.is_none() {
        return Err("尚未配置更新源（将在与新版其他用户协作时自动同步）".into());
    }
    let pk = active_pubkey_hex();
    let mut last_err: Option<String> = None;
    let mut any_reachable = false;

    if urls.len() == 1 {
        match check_http_with_pubkey(&urls[0], pk.as_deref()) {
            Ok((Some(avail), clean_url)) if acceptable(&avail) => {
                remember_http_url(&clean_url);
                return Ok(Some(avail));
            }
            Ok((Some(_), _)) => any_reachable = true,
            Ok((None, clean_url)) => {
                remember_http_url(&clean_url);
                any_reachable = true;
            }
            Err(e) => last_err = Some(e),
        }
    } else if urls.len() > 1 {
        let (tx, rx) = std::sync::mpsc::channel();
        let total = urls.len();
        for (idx, u) in urls.into_iter().enumerate() {
            let tx_i = tx.clone();
            let pk_i = pk.clone();
            crate::bg_gate::spawn_named("cellan-update", move || {
                let res = check_http_with_pubkey(&u, pk_i.as_deref());
                let _ = tx_i.send((idx, res));
            });
        }
        drop(tx);
        for _ in 0..total {
            let Ok((_idx, res)) = rx.recv() else { break };
            match res {
                Ok((Some(avail), clean_url)) if acceptable(&avail) => {
                    remember_http_url(&clean_url);
                    return Ok(Some(avail));
                }
                Ok((Some(_), _)) => any_reachable = true,
                Ok((None, clean_url)) => {
                    remember_http_url(&clean_url);
                    any_reachable = true;
                }
                Err(e) => last_err = Some(e),
            }
        }
    }

    if let Some(d) = raw_shared {
        if is_unc_network_path(&d) {
            let (tx, rx) = std::sync::mpsc::channel();
            let pk_s = pk.clone();
            crate::bg_gate::spawn_named("cellan-update", move || {
                let res = if d.is_dir() {
                    Some(check_shared_dir_with_pubkey(&d, pk_s.as_deref()))
                } else {
                    None
                };
                let _ = tx.send(res);
            });
            match rx.recv_timeout(Duration::from_secs(3)) {
                Ok(Some(Ok(Some(avail)))) if acceptable(&avail) => return Ok(Some(avail)),
                Ok(Some(Ok(Some(_)))) => any_reachable = true,
                Ok(Some(Ok(None))) => any_reachable = true,
                Ok(Some(Err(e))) => last_err = Some(e),
                Ok(None) => {}
                Err(_) => {
                    if last_err.is_none() {
                        last_err = Some("共享盘更新目录响应超时".into());
                    }
                }
            }
        } else if d.is_dir() {
            match check_shared_dir_with_pubkey(&d, pk.as_deref()) {
                Ok(Some(avail)) if acceptable(&avail) => return Ok(Some(avail)),
                Ok(Some(_)) => any_reachable = true,
                Ok(None) => any_reachable = true,
                Err(e) => last_err = Some(e),
            }
        }
    }

    if any_reachable {
        Ok(None)
    } else {
        Err(last_err.unwrap_or_else(|| "更新服务暂未在线".into()))
    }
}

/// 准备一个位于 `%LOCALAPPDATA%\CELLAN\updates` 下的临时下载路径
pub fn staging_file_path(version: &str, suffix: &str) -> std::io::Result<PathBuf> {
    let dir = app_dir().join("updates");
    std::fs::create_dir_all(&dir)?;
    let safe_ver: String = version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.')
        .collect();
    Ok(dir.join(format!(
        "CELLAN-{safe_ver}-{}.{suffix}",
        std::process::id()
    )))
}

/// 为单次下载尝试生成带任务序号的 `.part` 与 `.verified.exe` 暂存路径。
fn attempt_staging_paths(version: &str, attempt: u64) -> Result<(PathBuf, PathBuf), String> {
    let part_path = staging_file_path(version, &format!("{attempt}.part"))
        .map_err(|e| format!("创建缓存目录失败：{e}"))?;
    let verified_path = staging_file_path(version, &format!("{attempt}.verified.exe"))
        .map_err(|e| format!("创建验证文件路径失败：{e}"))?;
    Ok((part_path, verified_path))
}

/// 从内网 HTTP 源或签名共享目录流式拉取新版，完成验签与完整性核验后返回已就绪文件路径
pub fn download_and_verify(
    avail: &AvailableUpdate,
    on_progress: impl FnMut(u64, u64),
) -> Result<PathBuf, String> {
    download_for_attempt(avail, &DownloadAttempt::new(), on_progress)
}

pub(crate) fn download_for_attempt(
    avail: &AvailableUpdate,
    attempt: &DownloadAttempt,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<PathBuf, String> {
    let cancel_gen = attempt.generation;
    if !attempt.pending() || is_http_download_cancelled(cancel_gen) {
        return Err("已取消更新下载".into());
    }
    if !is_newer(&avail.manifest.version, VERSION) {
        return Err(format!(
            "更新包版本（v{}）不高于当前版本（v{}），已拒绝安装",
            avail.manifest.version, VERSION
        ));
    }
    if !channels::valid_for_source(avail) {
        return Err("更新清单缺少有效官方签名，无法自动安装".into());
    }
    // A cancelled download may still be winding down when the next one starts.
    static ATTEMPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let attempt = ATTEMPT.fetch_add(1, Ordering::Relaxed);
    let (part_path, verified_path) = attempt_staging_paths(&avail.manifest.version, attempt)?;
    let _ = std::fs::remove_file(&part_path);
    let _ = std::fs::remove_file(&verified_path);

    let res: Result<Option<String>, String> = match &avail.source {
        UpdateSource::Lan { endpoint } => lan::download(
            *endpoint, &avail.manifest, &part_path, cancel_gen, &mut on_progress,
        ),
        UpdateSource::GitHub => github::download(
            &avail.manifest, &part_path, cancel_gen, &mut on_progress,
        ),
        UpdateSource::Http { base_url } => download_from_http(
            base_url,
            &avail.manifest,
            &part_path,
            cancel_gen,
            &mut on_progress,
        ),
        UpdateSource::SharedDir { dir } => copy_from_shared_dir(
            &dir.join(&avail.manifest.exe),
            &avail.manifest,
            &part_path,
            cancel_gen,
            &mut on_progress,
        ),
        UpdateSource::CollabPeer { .. } => {
            Err("协作节点更新通过实时协作连接直接传输".into())
        }
        UpdateSource::PendingSource => Err("请先连接更新源".into()),
        UpdateSource::LegacyNoticeOnly { .. } => {
            Err("未签名的共享目录包不支持自动安装".into())
        }
    };
    let streamed_sha = match res {
        Ok(sha) => sha,
        Err(e) => {
            let _ = std::fs::remove_file(&part_path);
            return Err(e);
        }
    };
    if is_http_download_cancelled(cancel_gen) {
        let _ = std::fs::remove_file(&part_path);
        return Err("已取消更新下载".into());
    }
    if let Err(e) =
        verify_and_finalize_staged_exe_with_sha(&part_path, &avail.manifest, streamed_sha.as_deref())
    {
        let _ = std::fs::remove_file(&part_path);
        return Err(e);
    }
    if is_http_download_cancelled(cancel_gen) {
        let _ = std::fs::remove_file(&part_path);
        return Err("已取消更新下载".into());
    }
    if let Err(e) = std::fs::rename(&part_path, &verified_path) {
        let _ = std::fs::remove_file(&part_path);
        return Err(format!("归档已验证安装包失败：{e}"));
    }
    Ok(verified_path)
}

/// 单次连接里多久收不到任何数据就算断开。
const DOWNLOAD_STALL: Duration = Duration::from_secs(30);
/// 整个传输的宽松上限，只用来兜底极慢的连接；正常下载靠 [`DOWNLOAD_STALL`] 判断是否卡住。
const TRANSFER_LIMIT: Duration = Duration::from_secs(30 * 60);
/// 连续多少次重连都没有新增数据才放弃。
const DOWNLOAD_MAX_IDLE_RETRIES: u32 = 5;
/// 旧版更新服务不支持续传，每次都从头发送；最多从头再来这么多次。
const DOWNLOAD_MAX_RESTARTS: u32 = 3;

enum DownloadError {
    /// 连接中断或服务繁忙，可重连续传。
    Retry(String),
    Fatal(String),
}

struct DownloadSink<'a> {
    out: std::fs::File,
    hash: PrefixSha256,
    received: u64,
    total: Option<u64>,
    restarts: u32,
    manifest: &'a SignedManifest,
}

impl DownloadSink<'_> {
    fn restart(&mut self) -> Result<(), DownloadError> {
        use std::io::Seek;
        self.restarts += 1;
        if self.restarts > DOWNLOAD_MAX_RESTARTS {
            return Err(DownloadError::Fatal("下载更新包多次中断，请稍后重试".into()));
        }
        self.out
            .set_len(0)
            .and_then(|_| self.out.rewind())
            .map_err(|e| DownloadError::Fatal(format!("重置临时安装包失败：{e}")))?;
        self.hash = PrefixSha256::new(self.manifest.size);
        self.received = 0;
        self.total = None;
        Ok(())
    }
}

/// 下载安装包。中途断线时从已收到的位置继续；完整性仍由调用方按签名清单核验。
fn download_from_http(
    base_url: &str,
    manifest: &SignedManifest,
    dest: &Path,
    cancel_gen: u64,
    on_progress: &mut impl FnMut(u64, u64),
) -> Result<Option<String>, String> {
    let parsed = parse_http_base(base_url)?;
    if !is_safe_exe_filename(&manifest.exe) {
        return Err("非法可执行文件名".into());
    }
    let mut target = ParsedHttpTarget {
        req_path: format!("{}/{}", parsed.prefix, manifest.exe),
        base: parsed,
    };
    let deadline = std::time::Instant::now() + TRANSFER_LIMIT;
    let mut stream = connect_http_direct(&target.base, Duration::from_secs(4))?;
    let mut sink = DownloadSink {
        out: std::fs::File::create(dest).map_err(|e| format!("创建临时安装包失败：{e}"))?,
        hash: PrefixSha256::new(manifest.size),
        received: 0,
        total: None,
        restarts: 0,
        manifest,
    };
    let mut best = 0u64;
    let mut idle = 0u32;
    loop {
        if is_http_download_cancelled(cancel_gen) {
            return Err("已取消更新下载".into());
        }
        let err = match fetch_http_part(
            stream,
            &mut target,
            &mut sink,
            deadline,
            cancel_gen,
            on_progress,
        ) {
            Ok(()) => break,
            Err(DownloadError::Fatal(e)) => return Err(e),
            Err(DownloadError::Retry(e)) => e,
        };
        if sink.received > best {
            best = sink.received;
            idle = 0;
        }
        // 重连；连不上也计入无进展次数。
        stream = loop {
            if is_http_download_cancelled(cancel_gen) {
                return Err("已取消更新下载".into());
            }
            idle += 1;
            if idle > DOWNLOAD_MAX_IDLE_RETRIES || std::time::Instant::now() >= deadline {
                return Err(err);
            }
            let wait_ms = 500u64 << (idle - 1);
            let wait_until = std::time::Instant::now() + Duration::from_millis(wait_ms);
            while std::time::Instant::now() < wait_until {
                if is_http_download_cancelled(cancel_gen) {
                    return Err("已取消更新下载".into());
                }
                std::thread::sleep(Duration::from_millis(50).min(
                    wait_until.saturating_duration_since(std::time::Instant::now()),
                ));
            }
            if let Ok(stream) = connect_http_direct(&target.base, Duration::from_secs(4)) {
                break stream;
            }
        };
    }
    sink.out
        .flush()
        .map_err(|e| format!("刷新临时安装包失败：{e}"))?;
    let _ = sink.out.sync_all();
    Ok(sink.hash.finalize_hex())
}

/// 用一条连接从 `sink.received` 处接着下载，直到收完或连接中断。
fn fetch_http_part(
    mut stream: TcpStream,
    target: &mut ParsedHttpTarget,
    sink: &mut DownloadSink<'_>,
    deadline: std::time::Instant,
    cancel_gen: u64,
    on_progress: &mut impl FnMut(u64, u64),
) -> Result<(), DownloadError> {
    use DownloadError::{Fatal, Retry};
    let bad_response =
        || "下载更新包失败，更新服务响应异常，请稍后重试或联系管理员".to_string();
    let mut redirects = 0usize;
    let (mut reader, head) = loop {
        if is_http_download_cancelled(cancel_gen) {
            return Err(Fatal("已取消更新下载".into()));
        }
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_read_timeout(Some(DOWNLOAD_STALL));
        let range = if sink.received > 0 {
            format!("Range: bytes={}-\r\n", sink.received)
        } else {
            String::new()
        };
        let req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: CELLAN/{VERSION}\r\nAccept-Encoding: identity\r\n{range}Connection: close\r\n\r\n",
            target.req_path, target.base.host_header
        );
        stream
            .write_all(req.as_bytes())
            .and_then(|_| stream.flush())
            .map_err(|e| Retry(format!("请求下载更新包失败：{e}")))?;

        let head_deadline = (std::time::Instant::now() + Duration::from_secs(15)).min(deadline);
        let mut reader = BufReader::new(stream);
        let head = read_http_response_head(&mut reader, head_deadline).map_err(Retry)?;
        if is_redirect_status(head.code) {
            if redirects >= MAX_HTTP_REDIRECTS {
                return Err(Fatal("下载更新包失败：重定向次数过多，请联系管理员检查更新源".into()));
            }
            let Some(loc) = head.location.as_deref() else {
                return Err(Fatal(bad_response()));
            };
            let next_target = resolve_redirect_target(target, loc).map_err(Fatal)?;
            *target = next_target;
            redirects += 1;
            stream = connect_http_direct(&target.base, Duration::from_secs(4)).map_err(Retry)?;
            continue;
        }
        break (reader, head);
    };

    let max_bytes = MAX_EXE_BYTES + (MAX_MANIFEST_BYTES as u64) + 64;
    let full_len = match head.code {
        200 => {
            if sink.received > 0 {
                sink.restart()?;
            }
            head.content_len
        }
        206 if sink.received > 0 => match head.range {
            // 总长变了说明服务器已换成另一个安装包，不能拼接；若上次采用分块/未知长度，校验起点、终点与总长边界后可安全续传。
            Some((start, end, total))
                if start == sink.received
                    && end.saturating_add(1) == total
                    && total >= sink.manifest.size
                    && total <= max_bytes
                    && sink.total.is_none_or(|prev| prev == total)
                    && head.content_len.is_none_or(|cl| start.saturating_add(cl) == total) =>
            {
                Some(total)
            }
            _ => return Err(Fatal("更新包在下载期间发生变化，请重新检查更新".into())),
        },
        416 => return Err(Fatal("更新包在下载期间发生变化，请重新检查更新".into())),
        500..=599 => return Err(Retry(bad_response())),
        _ => return Err(Fatal(bad_response())),
    };
    sink.total = full_len;
    let total = full_len.unwrap_or(sink.manifest.size).max(sink.manifest.size);
    if total > max_bytes {
        return Err(Fatal("远端更新包大小超出安全上限".into()));
    }
    let mut buf = vec![0u8; IO_BUF_BYTES];
    on_progress(sink.received.min(total), total);
    if head.chunked {
        let max_chunk_total = full_len
            .map(|len| len.saturating_sub(sink.received))
            .unwrap_or_else(|| max_bytes.saturating_sub(sink.received));
        read_chunked_body(
            &mut reader,
            deadline,
            DOWNLOAD_STALL,
            max_chunk_total,
            Some(cancel_gen),
            &mut buf,
            |bytes| {
                if sink.received + bytes.len() as u64 > max_bytes {
                    return Err(ChunkedReadErr::Fatal("下载数据超过大小上限".into()));
                }
                sink.out
                    .write_all(bytes)
                    .map_err(|e| ChunkedReadErr::Fatal(format!("写入临时安装包失败：{e}")))?;
                sink.hash.update(bytes);
                sink.received += bytes.len() as u64;
                on_progress(sink.received.min(total), total);
                Ok(())
            },
        )
        .map_err(|e| match e {
            ChunkedReadErr::Retry(m) => Retry(m),
            ChunkedReadErr::Fatal(m) => Fatal(m),
        })?;
        if let Some(len) = full_len
            && sink.received != len
        {
            return Err(Retry("下载中断：更新服务提前关闭了连接".into()));
        }
        return Ok(());
    }
    while full_len.is_none_or(|len| sink.received < len) {
        if is_http_download_cancelled(cancel_gen) {
            return Err(Fatal("已取消更新下载".into()));
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(Fatal("下载更新包总耗时超时".into()));
        }
        let _ = reader
            .get_ref()
            .set_read_timeout(Some(remaining.min(DOWNLOAD_STALL)));
        let max_read = match full_len {
            Some(len) => (len - sink.received).min(buf.len() as u64) as usize,
            None => buf.len(),
        };
        let n = match reader.read(&mut buf[..max_read]) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Retry(format!("下载中断：{e}"))),
        };
        if n == 0 {
            if full_len.is_some() {
                return Err(Retry("下载中断：更新服务提前关闭了连接".into()));
            }
            break;
        }
        if sink.received + n as u64 > max_bytes {
            return Err(Fatal("下载数据超过大小上限".into()));
        }
        sink.out
            .write_all(&buf[..n])
            .map_err(|e| Fatal(format!("写入临时安装包失败：{e}")))?;
        sink.hash.update(&buf[..n]);
        sink.received += n as u64;
        on_progress(sink.received.min(total), total);
    }
    Ok(())
}

fn copy_from_shared_dir(
    src_exe: &Path,
    manifest: &SignedManifest,
    dest: &Path,
    cancel_gen: u64,
    on_progress: &mut impl FnMut(u64, u64),
) -> Result<Option<String>, String> {
    let mut src = std::fs::File::open(src_exe).map_err(|e| format!("打开共享盘更新包失败：{e}"))?;
    let total = src
        .metadata()
        .map(|m| m.len())
        .unwrap_or(manifest.size)
        .max(manifest.size);
    if total > MAX_EXE_BYTES + (MAX_MANIFEST_BYTES as u64) + 64 {
        return Err("共享盘更新包大小超出安全上限".into());
    }
    let mut out = std::fs::File::create(dest).map_err(|e| format!("创建本地缓存文件失败：{e}"))?;
    let mut buf = vec![0u8; IO_BUF_BYTES];
    let mut prefix_hash = PrefixSha256::new(manifest.size);
    let mut received = 0u64;
    on_progress(0, total);
    loop {
        if is_http_download_cancelled(cancel_gen) {
            return Err("已取消更新下载".into());
        }
        let n = src
            .read(&mut buf)
            .map_err(|e| format!("从共享盘读取失败：{e}"))?;
        if n == 0 {
            break;
        }
        received += n as u64;
        prefix_hash.update(&buf[..n]);
        out.write_all(&buf[..n])
            .map_err(|e| format!("写入本地缓存失败：{e}"))?;
        on_progress(received.min(total), total);
    }
    out.flush()
        .map_err(|e| format!("刷新本地缓存失败：{e}"))?;
    Ok(prefix_hash.finalize_hex())
}

// ---------------------------------------------------------------------------
// Windows 原地原子替换与无缝重启清理
// ---------------------------------------------------------------------------

/// 将已验签通过的 `verified_exe` 原地原子替换到 `target_exe`：
/// 1. 同卷优先原子 `rename` 到与 `target_exe` 同目录的临时文件（零 60 MB 磁盘拷贝），跨卷或重命名失败时回退 `copy`；
/// 2. 将正在运行的 `target_exe` 重命名为 `.old`（Windows 允许对运行中进程执行同目录 rename）；
/// 3. 将同目录新文件原子重命名为 `target_exe`，失败则立即回滚 `.old`。
pub fn install_to_target(verified_exe: &Path, target_exe: &Path) -> Result<(), String> {
    let parent = target_exe
        .parent()
        .ok_or_else(|| "无法定位当前程序所在目录".to_string())?;
    let file_name = target_exe
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "CELLAN.exe".into());
    let pid = std::process::id();
    use crate::doc_io::tabs::rename_file_no_overwrite;
    let choose = |prefix: &str, suffix: &str| -> Result<PathBuf, String> {
        for seq in 0..128 {
            let path = parent.join(format!("{prefix}{file_name}.{pid}.{seq}.{suffix}"));
            if !path.try_exists().map_err(|e| e.to_string())? {
                return Ok(path);
            }
        }
        Err("安装目录中已有同名临时文件，请稍后重试".into())
    };
    let primary_old = parent.join(format!("{file_name}.old"));
    let backup_old = if primary_old.try_exists().map_err(|e| e.to_string())? {
        choose("", "old")?
    } else {
        primary_old
    };
    let had_old = target_exe.try_exists().map_err(|e| e.to_string())?;
    let staged_same_vol = choose(".", "new")?;
    let moved_in_place = rename_file_no_overwrite(verified_exe, &staged_same_vol, false).is_ok();
    if !moved_in_place {
        let mut source = std::fs::File::open(verified_exe).map_err(|e| e.to_string())?;
        let mut staged = std::fs::File::create_new(&staged_same_vol)
            .map_err(|e| format!("无法在安装目录创建临时文件：{e}"))?;
        if let Err(e) = std::io::copy(&mut source, &mut staged).and_then(|_| staged.sync_all()) {
            drop(staged);
            let _ = std::fs::remove_file(&staged_same_vol);
            return Err(format!("无法写入更新副本：{e}"));
        }
    }
    let put_back = || {
        if moved_in_place {
            let _ = rename_file_no_overwrite(&staged_same_vol, verified_exe, false);
        } else {
            let _ = std::fs::remove_file(&staged_same_vol);
        }
    };
    if had_old && let Err(e) = rename_file_no_overwrite(target_exe, &backup_old, false) {
        put_back();
        return Err(format!("重命名当前运行程序失败：{e}"));
    }
    if let Err(e) = rename_file_no_overwrite(&staged_same_vol, target_exe, false) {
        let rolled_back = had_old && rename_file_no_overwrite(&backup_old, target_exe, false).is_ok();
        put_back();
        return Err(if rolled_back {
            format!("替换新版可执行文件失败（已回滚原版本）：{e}")
        } else if !had_old {
            format!("安装程序失败：{e}")
        } else {
            format!("替换新版可执行文件失败且自动回滚失败（原备份位于 {}）：{e}", backup_old.display())
        });
    }
    if had_old {
        install_cleanup::register(target_exe, &backup_old);
    }
    if !moved_in_place {
        let _ = std::fs::remove_file(verified_exe);
    }
    Ok(())
}

/// 将已验签的更新包原地替换当前正在运行的 `CELLAN.exe`
pub fn install_in_place(verified_exe: &Path) -> Result<PathBuf, String> {
    let current = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径：{e}"))?;
    install_to_target(verified_exe, &current)?;
    invalidate_local_signed_bundle_cache();
    Ok(current)
}

/// 拉起替换后的新版 `CELLAN.exe`（传入 `--after-update=<当前PID>` 以便新进程等待旧进程释放单实例端口并清理 `.old`）
pub fn spawn_restarted_process(reopen_file: Option<&Path>, session: Option<&str>) -> Result<(), String> {
    let current = std::env::current_exe().map_err(|e| format!("无法获取程序路径：{e}"))?;
    let mut cmd = std::process::Command::new(&current);
    cmd.arg(format!("--after-update={}", std::process::id()));
    cmd.arg(restart_session_arg(session));
    if let Some(f) = reopen_file.filter(|_| session.is_none()) {
        if f.is_file() {
            cmd.arg(f);
        }
    }
    cmd.spawn()
        .map_err(|e| format!("启动新版本进程失败：{e}"))?;
    Ok(())
}

// Explicitly distinguish an empty session from launchers using the legacy shared file.
pub(crate) fn restart_session_arg(session: Option<&str>) -> String {
    format!("--restart-session={}", session.unwrap_or("none"))
}

fn finished_update_pid(raw: &str, my_pid: u32) -> bool {
    raw.parse::<u32>().is_ok_and(|pid| {
        pid != 0 && pid != my_pid && pid.to_string() == raw
            && !sheetcore::xlsx::is_process_alive(pid)
    })
}

mod install_cleanup;

/// 只清理成功安装时登记的旧程序和完整旧版回滚组，逐项核对文件身份。
pub fn cleanup_old_exe_for_target(target_exe: &Path, my_pid: u32) {
    install_cleanup::cleanup(target_exe, my_pid);
}

pub fn cleanup_old_exe() {
    let my_pid = std::process::id();
    if let Ok(current) = std::env::current_exe() {
        cleanup_old_exe_for_target(&current, my_pid);
    }
    cleanup_stale_update_cache(my_pid);
}

fn has_any_old_exe(target_exe: &Path) -> bool {
    install_cleanup::pending(target_exe)
}

fn cleanup_stale_update_cache(my_pid: u32) {
    let dir = app_dir().join("updates");
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let cutoff = std::time::SystemTime::now()
        .checked_sub(Duration::from_secs(600))
        .unwrap_or(std::time::UNIX_EPOCH);
    for entry in rd.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        let Some((version, tail)) = fname.strip_prefix("CELLAN-")
            .and_then(|s| s.strip_suffix(".part").or_else(|| s.strip_suffix(".verified.exe")))
            .and_then(|s| s.split_once('-'))
        else { continue };
        let Some((pid, attempt)) = tail.split_once('.') else { continue };
        if version.is_empty() || !version.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
            || attempt.parse::<u64>().is_err() || !finished_update_pid(pid, my_pid)
            || !entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|t| t < cutoff)
            .unwrap_or(false);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// 新进程收到 `--after-update=<old_pid>` 时调用：等待旧进程退出释放单实例端口并清理 `.old` / 残留临时文件。
pub fn wait_for_old_process_and_cleanup(old_pid: Option<u32>) {
    #[cfg(windows)]
    if let Some(pid) = old_pid {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(
                dw_desired_access: u32,
                b_inherit_handle: i32,
                dw_process_id: u32,
            ) -> *mut core::ffi::c_void;
            fn WaitForSingleObject(h_handle: *mut core::ffi::c_void, dw_milliseconds: u32) -> u32;
            fn CloseHandle(h_object: *mut core::ffi::c_void) -> i32;
        }
        const SYNCHRONIZE: u32 = 0x0010_0000;
        unsafe {
            let h = OpenProcess(SYNCHRONIZE, 0, pid);
            if !h.is_null() {
                let _ = WaitForSingleObject(h, 5_000);
                let _ = CloseHandle(h);
            }
        }
    }
    #[cfg(not(windows))]
    if old_pid.is_some() {
        std::thread::sleep(Duration::from_millis(250));
    }
    for _ in 0..8 {
        cleanup_old_exe();
        let Ok(current) = std::env::current_exe() else {
            break;
        };
        if !has_any_old_exe(&current) {
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

// ---------------------------------------------------------------------------
// 内置静默 HTTP 静态发版服务（`CELLAN.exe --serve-updates <dir> [--port=48768]`）
// 只读暴露 `manifest.txt` 与其指向的 `.exe`，零控制台弹窗、每次请求按需读盘无需重启
// ---------------------------------------------------------------------------

const SERVER_MAX_CONNS: usize = 64;
const SERVER_MAX_CONNS_PER_IP: usize = 4;

struct ConnPermit {
    active: Arc<AtomicUsize>,
    per_ip: Arc<std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, usize>>>,
    ip: std::net::IpAddr,
}

impl Drop for ConnPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
        let mut map = self.per_ip.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cnt) = map.get_mut(&self.ip) {
            if *cnt <= 1 {
                map.remove(&self.ip);
            } else {
                *cnt -= 1;
            }
        }
    }
}

fn is_update_server_alive(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(400)) else {
        return false;
    };
    let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
    let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
    if s.write_all(b"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut resp = String::new();
    let _ = s.read_to_string(&mut resp);
    resp.contains("CELLAN-UPDATE-OK")
}

pub fn serve_updates_blocking(dir: &Path, port: u16) -> std::io::Result<()> {
    let listener = match TcpListener::bind(("0.0.0.0", port)) {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && is_update_server_alive(port) => {
            // 本机后台发版服务已在运行，新发布的 manifest.txt / CELLAN.exe 直接热生效
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    serve_updates_on_listener(listener, dir.to_path_buf(), None)
}

#[derive(Default)]
struct ServerManifestCache {
    raw_bytes: Vec<u8>,
    allowed_exe: Option<String>,
}

pub fn serve_updates_on_listener(
    listener: TcpListener,
    dir: PathBuf,
    stop_flag: Option<Arc< std::sync::atomic::AtomicBool >>,
) -> std::io::Result<()> {
    if stop_flag.is_some() {
        listener.set_nonblocking(true)?;
    }
    let active = Arc::new(AtomicUsize::new(0));
    let per_ip = Arc::new(std::sync::Mutex::new(
        std::collections::HashMap::<std::net::IpAddr, usize>::new(),
    ));
    let manifest_cache = Arc::new(std::sync::Mutex::new(ServerManifestCache::default()));
    loop {
        if stop_flag
            .as_ref()
            .is_some_and(|f| !f.load(Ordering::Acquire))
        {
            break;
        }
        let (stream, peer) = match listener.accept() {
            Ok(pair) => pair,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        if active.load(Ordering::Relaxed) >= SERVER_MAX_CONNS {
            drop(stream);
            continue;
        }
        let ip = peer.ip();
        let ip_limit = if ip.is_loopback() {
            SERVER_MAX_CONNS
        } else {
            SERVER_MAX_CONNS_PER_IP
        };
        {
            let mut map = per_ip.lock().unwrap_or_else(|e| e.into_inner());
            let cnt = map.entry(ip).or_insert(0);
            if *cnt >= ip_limit {
                drop(stream);
                continue;
            }
            *cnt += 1;
        }
        active.fetch_add(1, Ordering::Relaxed);
        let permit = ConnPermit {
            active: active.clone(),
            per_ip: per_ip.clone(),
            ip,
        };
        let dir_clone = dir.clone();
        let cache_clone = manifest_cache.clone();
        crate::bg_gate::spawn_named("cellan-update", move || {
            let _permit = permit;
            let _ = stream.set_nonblocking(false);
            let _ = handle_update_http_conn(stream, &dir_clone, &cache_clone);
        });
    }
    Ok(())
}

fn resolve_allowed_exe_cached(
    dir: &Path,
    cache: &std::sync::Mutex<ServerManifestCache>,
) -> Option<String> {
    let bytes = std::fs::read(dir.join("manifest.txt")).ok()?;
    if let Ok(guard) = cache.lock()
        && guard.raw_bytes == bytes
    {
        return guard.allowed_exe.clone();
    }
    let text = std::str::from_utf8(&bytes).ok()?;
    let allowed = parse_signed_manifest(text)
        .map(|m| m.exe)
        .or_else(|| parse_manifest(text).map(|(_, e, _)| e));
    if let Ok(mut guard) = cache.lock() {
        guard.raw_bytes = bytes;
        guard.allowed_exe = allowed.clone();
    }
    allowed
}

/// 只支持续传用的 `bytes=<起点>-`；其他写法按规范忽略，返回整个文件。
fn parse_range_start(value: &str) -> Option<u64> {
    let trimmed = value.trim();
    if !trimmed.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("bytes=")) {
        return None;
    }
    trimmed[6..].strip_suffix('-')?.trim().parse().ok()
}

fn handle_update_http_conn(
    stream: TcpStream,
    dir: &Path,
    cache: &std::sync::Mutex<ServerManifestCache>,
) -> std::io::Result<()> {
    handle_update_http_conn_with_head_timeout(stream, dir, cache, Duration::from_secs(10))
}

fn handle_update_http_conn_with_head_timeout(
    mut stream: TcpStream,
    dir: &Path,
    cache: &std::sync::Mutex<ServerManifestCache>,
    head_timeout: Duration,
) -> std::io::Result<()> {
    let head_deadline = std::time::Instant::now() + head_timeout;
    // 卡住的连接由下面 30 秒的写超时清走；总时限只兜底，不能按安装包大小和人数去猜。
    let transfer_deadline = std::time::Instant::now() + TRANSFER_LIMIT;
    let _ = stream.set_read_timeout(Some(head_timeout.min(Duration::from_secs(5))));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    let mut reader = BufReader::new(stream.try_clone()?);
    let req_line = match read_bounded_http_line_typed(&mut reader, MAX_HTTP_LINE_BYTES, head_deadline)
    {
        Ok(Some(line)) => line,
        Ok(None) | Err(HttpLineErr::Timeout | HttpLineErr::Io) => return Ok(()),
        Err(HttpLineErr::TooLong) => {
            return write_simple_http(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                b"request line too large",
            );
        }
        Err(HttpLineErr::InvalidUtf8) => {
            return write_simple_http(&mut stream, 400, "Bad Request", b"bad request");
        }
    };
    // 消费剩余请求头（受总字节数、单行上限与总截止时间三重约束；超时/超长/非 UTF-8/提前 EOF 一律中止，绝不继续吐出 exe）
    let mut hdr_bytes = 0usize;
    let mut range_start = None;
    loop {
        let line = match read_bounded_http_line_typed(&mut reader, MAX_HTTP_LINE_BYTES, head_deadline)
        {
            Ok(Some(line)) => line,
            Ok(None) | Err(HttpLineErr::Timeout | HttpLineErr::Io) => return Ok(()),
            Err(HttpLineErr::TooLong) => {
                return write_simple_http(
                    &mut stream,
                    431,
                    "Request Header Fields Too Large",
                    b"header line too large",
                );
            }
            Err(HttpLineErr::InvalidUtf8) => {
                return write_simple_http(&mut stream, 400, "Bad Request", b"bad request");
            }
        };
        if line == "\r\n" || line == "\n" {
            break;
        }
        hdr_bytes += line.len();
        if hdr_bytes > 16 * 1024 {
            return write_simple_http(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                b"headers too large",
            );
        }
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("range")
        {
            range_start = parse_range_start(val);
        }
    }

    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("");
    let path_only = raw_path.split('?').next().unwrap_or("");

    if method != "GET" && method != "HEAD" {
        return write_simple_http(&mut stream, 405, "Method Not Allowed", b"method not allowed");
    }

    if path_only == "/healthz" {
        // `resume` 供 publish.ps1 判断正在运行的服务是否已支持续传。
        let body = b"CELLAN-UPDATE-OK resume\n";
        return write_http_bytes(&mut stream, 200, "OK", "text/plain; charset=utf-8", body, method == "HEAD");
    }

    if path_only == "/manifest.txt" {
        let Ok(bytes) = std::fs::read(dir.join("manifest.txt")) else {
            return write_simple_http(&mut stream, 404, "Not Found", b"manifest not found");
        };
        return write_http_bytes(
            &mut stream,
            200,
            "OK",
            "text/plain; charset=utf-8",
            &bytes,
            method == "HEAD",
        );
    }

    // 仅允许下载当前 manifest.txt 中显式指明的那个 .exe 文件，彻底杜绝任意文件读取
    let requested_name = path_only.trim_start_matches('/');
    if !is_safe_exe_filename(requested_name) {
        return write_simple_http(&mut stream, 404, "Not Found", b"not found");
    }
    let Some(allowed_exe) = resolve_allowed_exe_cached(dir, cache) else {
        return write_simple_http(&mut stream, 404, "Not Found", b"manifest missing");
    };
    if !allowed_exe.eq_ignore_ascii_case(requested_name) {
        return write_simple_http(&mut stream, 404, "Not Found", b"not found");
    }

    let exe_path = dir.join(requested_name);
    let Ok(mut f) = std::fs::File::open(&exe_path) else {
        return write_simple_http(&mut stream, 404, "Not Found", b"exe missing");
    };
    let len = f.metadata()?.len();
    let start = range_start.unwrap_or(0);
    if range_start.is_some() && start >= len {
        let header = format!(
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(header.as_bytes())?;
        return stream.flush();
    }
    let status = if range_start.is_some() {
        format!("206 Partial Content\r\nContent-Range: bytes {start}-{}/{len}", len - 1)
    } else {
        "200 OK".to_string()
    };
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        len - start
    );
    std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(start))?;
    stream.write_all(header.as_bytes())?;
    if method != "HEAD" {
        let mut buf = vec![0u8; IO_BUF_BYTES];
        loop {
            let Some(remaining) = transfer_deadline.checked_duration_since(std::time::Instant::now())
            else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "update response transfer deadline exceeded",
                ));
            };
            if remaining.is_zero() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "update response transfer deadline exceeded",
                ));
            }
            let _ = stream.set_write_timeout(Some(remaining.min(Duration::from_secs(30))));
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            stream.write_all(&buf[..n])?;
        }
    }
    stream.flush()
}

fn write_http_bytes(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn write_simple_http(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    body: &[u8],
) -> std::io::Result<()> {
    write_http_bytes(stream, code, reason, "text/plain; charset=utf-8", body, false)
}

#[cfg(test)]
pub(crate) fn make_test_signed_release(
    kp: &cng::TestKeyPair,
    version: &str,
    raw_exe: &[u8],
    notes: &str,
) -> (SignedManifest, Vec<u8>) {
    let mut h = Sha256::new();
    h.update(raw_exe);
    let sha256 = hex::encode(h.finalize());
    let msg = canonical_signing_bytes(version, raw_exe.len() as u64, &sha256, notes);
    let mut mh = Sha256::new();
    mh.update(&msg);
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&mh.finalize());
    let sig = kp.sign_digest(&digest);
    let manifest = SignedManifest {
        version: version.to_string(),
        exe: "CELLAN.exe".to_string(),
        size: raw_exe.len() as u64,
        sha256,
        sig,
        notes: sanitize_notes(notes),
    };
    let mut full = raw_exe.to_vec();
    full.extend_from_slice(&build_trailer_bytes(&manifest));
    (manifest, full)
}

#[cfg(test)]
pub(crate) fn resolve_redirect_target_for_test(
    current_url: &str,
    location: &str,
) -> Result<(String, String), String> {
    let current = parse_http_target(current_url)?;
    let resolved = resolve_redirect_target(&current, location)?;
    Ok((resolved.base.host_header, resolved.req_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare() {
        assert!(is_newer("1.38", "1.37"));
        assert!(is_newer("1.10", "1.9"));
        assert!(!is_newer("1.37", "1.37"));
        assert!(!is_newer("1.2", "1.37"));
        assert!(is_valid_version_str("2.13.1"));
        assert!(is_newer("2.13.1", "2.13"));
        assert!(is_newer("2.13.2", "2.13.1"));
        assert!(is_newer("2.14", "2.13.1"));
        assert!(!is_newer("2.13", "2.13.1"));
    }

    #[test]
    fn manifest_parsing() {
        let sha = "AB".repeat(32);
        let text = format!("version=1.38\nexe=a.exe\nsha256={sha}\n");
        let (v, e, s) = parse_manifest(&text).unwrap();
        assert_eq!(
            (v.as_str(), e.as_str(), s.as_str()),
            ("1.38", "a.exe", "ab".repeat(32).as_str())
        );
        assert!(parse_manifest("version=1.0").is_none(), "缺字段应当拒绝");
    }

    #[test]
    fn manifest_from_the_share_cannot_point_outside_the_release_folder() {
        let sha = "0".repeat(64);
        let bad = [
            format!("version=1.99\nexe=..\\..\\Windows\\evil.exe\nsha256={sha}"),
            format!("version=1.99\nexe=C:\\evil.exe\nsha256={sha}"),
            format!("version=1.99\nexe=\\\\host\\share\\evil.exe\nsha256={sha}"),
            format!("version=1.99\nexe=sub/evil.exe\nsha256={sha}"),
            format!("version=1.99\nexe=evil.cmd\nsha256={sha}"),
            format!("version=1.99;calc\nexe=a.exe\nsha256={sha}"),
            "version=1.99\nexe=a.exe\nsha256=短".to_string(),
        ];
        for text in bad {
            assert!(parse_manifest(&text).is_none(), "应拒绝：{text}");
        }
    }

    #[test]
    fn newer_version_is_reported_but_nothing_is_installed() {
        let dir = crate::test_env::scratch("update-notice-only");
        std::fs::write(dir.join("CELLAN-9.0.exe"), b"not really an exe").unwrap();
        std::fs::write(
            dir.join("manifest.txt"),
            format!("version=9.0\nexe=CELLAN-9.0.exe\nsha256={}\n", "0".repeat(64)),
        )
        .unwrap();
        let remote = check(&dir).unwrap().expect("应发现新版本");
        assert_eq!(remote.version, "9.0");
        assert_eq!(remote.exe, dir.join("CELLAN-9.0.exe"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_matches_cargo_package_and_migrates_legacy_profile() {
        assert_eq!(APP_NAME, "CELLAN");
        assert_eq!(
            APP_FULL_NAME,
            "Concurrent Engine for Local-first, Lock-free Async Networks"
        );
        let pkg = env!("CARGO_PKG_VERSION");
        assert_eq!(FULL_VERSION, pkg);
        assert!(is_valid_version_str(FULL_VERSION));
        assert!(
            pkg == VERSION || pkg.starts_with(&format!("{VERSION}.")),
            "Cargo.toml version ({pkg}) 必须与 update::VERSION ({VERSION}) 对齐"
        );
        let root = crate::test_env::scratch("cellan-migrate");
        let legacy = root.join("SheetsNative");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("ui.ini"), "user_name=王五\n").unwrap();
        let migrated = app_dir_in(&root);
        assert_eq!(migrated, root.join("CELLAN"));
        assert_eq!(
            std::fs::read_to_string(migrated.join("ui.ini")).unwrap(),
            "user_name=王五\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 读掉请求头，返回其中的 `Range` 值。
    #[cfg(windows)]
    fn read_test_request(stream: &TcpStream) -> Option<String> {
        let mut range = None;
        for line in BufReader::new(stream).lines() {
            let line = line.unwrap();
            if line.is_empty() {
                break;
            }
            if let Some(v) = line.strip_prefix("Range: ") {
                range = Some(v.to_string());
            }
        }
        range
    }

    #[cfg(windows)]
    #[test]
    fn interrupted_update_download_resumes_where_it_stopped() {
        let env = crate::test_env::TestEnv::new("update-resume");
        let kp = cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);
        let payload: Vec<u8> = (0..900_000u32).map(|i| (i % 251) as u8).collect();
        let (manifest, full) = make_test_signed_release(&kp, "99.1", &payload, "续传");
        let serve_dir = env.path("publish-server");
        std::fs::create_dir_all(&serve_dir).unwrap();
        std::fs::write(serve_dir.join("manifest.txt"), manifest.to_manifest_text()).unwrap();
        std::fs::write(serve_dir.join("CELLAN.exe"), &full).unwrap();

        // 第一条连接只发一半就断开，之后交给真正的更新服务续传。
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let half = full.len() / 2;
        let bytes = full.clone();
        let ranges = std::thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let first_range = read_test_request(&first);
            write!(first, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", bytes.len()).unwrap();
            first.write_all(&bytes[..half]).unwrap();
            drop(first);
            let (second, _) = listener.accept().unwrap();
            let mut peek = [0u8; 1024];
            std::thread::sleep(Duration::from_millis(100));
            let n = second.peek(&mut peek).unwrap();
            let second_head = String::from_utf8_lossy(&peek[..n]).into_owned();
            let cache = std::sync::Mutex::new(ServerManifestCache::default());
            handle_update_http_conn(second, &serve_dir, &cache).unwrap();
            (first_range, second_head)
        });
        let avail = AvailableUpdate {
            manifest,
            source: UpdateSource::Http { base_url },
        };
        let mut seen = Vec::new();
        let path = download_and_verify(&avail, |done, _| seen.push(done)).expect("断线后应续传成功");
        let (first_range, second_head) = ranges.join().unwrap();
        assert_eq!(first_range, None);
        assert!(second_head.contains(&format!("Range: bytes={half}-")), "{second_head}");
        assert_eq!(std::fs::read(path).unwrap(), full);
        assert!(seen.is_sorted(), "续传时进度不应回退");
    }

    #[cfg(windows)]
    #[test]
    fn update_download_restarts_cleanly_on_servers_without_resume() {
        let env = crate::test_env::TestEnv::new("update-legacy-server");
        let kp = cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);
        let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 241) as u8).collect();
        let (manifest, full) = make_test_signed_release(&kp, "99.1", &payload, "旧服务");
        // `complete_on`：第几条连接才发完整文件；旧服务始终忽略 Range、返回 200。
        let run = |complete_on: usize| {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let bytes = full.clone();
            let served = Arc::new(AtomicUsize::new(0));
            let served_bg = served.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let nth = served_bg.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = read_test_request(&stream);
                    let end = if nth >= complete_on { bytes.len() } else { bytes.len() / 2 };
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", bytes.len());
                    let _ = stream.write_all(&bytes[..end]);
                }
            });
            let avail = AvailableUpdate {
                manifest: manifest.clone(),
                source: UpdateSource::Http { base_url },
            };
            let result = download_and_verify(&avail, |_, _| {});
            (result, served.load(Ordering::SeqCst))
        };
        let (ok, served) = run(2);
        assert_eq!(std::fs::read(ok.expect("从头重下应成功")).unwrap(), full);
        assert_eq!(served, 2);
        let (failed, served) = run(usize::MAX);
        assert!(failed.is_err());
        // 首次 + 允许的重下次数；最后一条连接只读到响应头就放弃。
        assert_eq!(served as u32, DOWNLOAD_MAX_RESTARTS + 2, "不能无限从头重下");
    }

    #[cfg(windows)]
    #[test]
    fn mandatory_update_cache_rechecks_signature_and_ignores_installed_versions() {
        let env = crate::test_env::TestEnv::new("mandatory-update-cache");
        let kp = cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);
        let (manifest, _) = make_test_signed_release(&kp, "99.1", b"MZ", "Update");
        remember_required_manifest(&manifest);
        assert_eq!(required_manifest(), Some(manifest.clone()));
        let path = app_dir().join("required-update.txt");
        std::fs::write(&path, manifest.to_manifest_text().replace("99.1", "99.2")).unwrap();
        assert!(required_manifest().is_none());
        let (installed, _) = make_test_signed_release(&kp, VERSION, b"MZ", "Installed");
        std::fs::write(path, installed.to_manifest_text()).unwrap();
        assert!(required_manifest().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn signed_http_update_downloads_verifies_replaces_and_rejects_tampering() {
        let env = crate::test_env::TestEnv::new("signed-http-update");
        let kp = cng::TestKeyPair::generate();
        let attacker_kp = cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);

        let raw_payload = b"MZ-fake-cellan-binary-payload-for-update-verification-test";
        let (manifest, full_exe) =
            make_test_signed_release(&kp, "99.1", raw_payload, "新增内网一键无感更新");

        let serve_dir = env.path("publish-server");
        std::fs::create_dir_all(&serve_dir).unwrap();
        std::fs::write(serve_dir.join("manifest.txt"), manifest.to_manifest_text()).unwrap();
        std::fs::write(serve_dir.join("CELLAN.exe"), &full_exe).unwrap();
        std::fs::write(serve_dir.join("secret.txt"), b"should-not-be-served").unwrap();

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let running_bg = running.clone();
        let dir_bg = serve_dir.clone();
        let handle = std::thread::spawn(move || {
            let _ = serve_updates_on_listener(listener, dir_bg, Some(running_bg));
        });

        let url = format!("http://127.0.0.1:{port}");
        env.sc("SC_UPDATE_URL", &url);

        // 1. 探测发现合法新版本
        let avail = probe_all_sources().unwrap().expect("应发现签名新版本");
        assert_eq!(avail.manifest.version, "99.1");
        assert_eq!(avail.manifest.notes, "新增内网一键无感更新");

        // 2. 流式拉取并验签
        let mut saw_progress = false;
        let verified_path = download_and_verify(&avail, |done, total| {
            if done == total && total > 0 {
                saw_progress = true;
            }
        })
        .expect("下载与验签应成功");
        assert!(saw_progress);
        assert!(
            inspect_signed_exe(&verified_path).is_some(),
            "验证后的安装包必须保留合法 CLNUPD01 签名尾部以支持接力供种"
        );

        // 3. 原地原子替换目标 exe，旧版重命名为 .old
        let target_exe = env.path("desktop").join("CELLAN.exe");
        std::fs::create_dir_all(target_exe.parent().unwrap()).unwrap();
        std::fs::write(&target_exe, b"old-binary").unwrap();
        install_to_target(&verified_path, &target_exe).expect("原地替换应成功");
        assert_eq!(std::fs::read(&target_exe).unwrap(), full_exe);
        assert_eq!(
            std::fs::read(env.path("desktop").join("CELLAN.exe.old")).unwrap(),
            b"old-binary"
        );

        // 4. 攻击者用非官方私钥重签替换服务器上的包 → 客户端必须拒绝
        let (evil_manifest, evil_exe) =
            make_test_signed_release(&attacker_kp, "99.9", b"malware", "伪造更新");
        std::fs::write(
            serve_dir.join("manifest.txt"),
            evil_manifest.to_manifest_text(),
        )
        .unwrap();
        std::fs::write(serve_dir.join("CELLAN.exe"), &evil_exe).unwrap();
        assert!(
            check_http(&url).is_err(),
            "非官方私钥签名的 manifest 必须被拒绝"
        );

        // 5. 合法 manifest 但二进制内容被篡改 1 字节 → 下载阶段 SHA-256 校验必须拦截
        std::fs::write(serve_dir.join("manifest.txt"), manifest.to_manifest_text()).unwrap();
        let mut tampered = full_exe.clone();
        tampered[0] ^= 0xFF;
        std::fs::write(serve_dir.join("CELLAN.exe"), &tampered).unwrap();
        let avail2 = check_http(&url).unwrap().unwrap();
        assert!(
            download_and_verify(&avail2, |_, _| {}).is_err(),
            "篡改 1 字节的 exe 必须在落盘前被拒绝"
        );

        running.store(false, Ordering::Release);
        let _ = handle.join();
    }

    #[cfg(windows)]
    #[test]
    fn powershell_ecdsa_signing_interoperates_with_rust_verifier() {
        let env = crate::test_env::TestEnv::new("ps-ecdsa-interop");
        let exe_path = env.path("CELLAN.exe");
        let pub_path = env.path("pub.txt");
        std::fs::write(&exe_path, b"MZ-powershell-signed-binary-test-payload").unwrap();

        let ps_script = format!(
            "$ErrorActionPreference='Stop'; \
             $utf8 = New-Object System.Text.UTF8Encoding($false); \
             $ec = New-Object System.Security.Cryptography.ECDsaCng(256); \
             $ec.HashAlgorithm = [System.Security.Cryptography.CngAlgorithm]::Sha256; \
             $pub = $ec.Key.Export([System.Security.Cryptography.CngKeyBlobFormat]::EccPublicBlob); \
             $pubHex = ([BitConverter]::ToString($pub, 8, 64).Replace('-', '')).ToLowerInvariant(); \
             [System.IO.File]::WriteAllText('{}', $pubHex, $utf8); \
             $raw = [System.IO.File]::ReadAllBytes('{}'); \
             $size = [uint64]$raw.LongLength; \
             $sha = ([BitConverter]::ToString([System.Security.Cryptography.SHA256]::Create().ComputeHash($raw)).Replace('-', '')).ToLowerInvariant(); \
             $canon = \"CELLAN-RELEASE-V1`nversion=99.5`nsize=$size`nsha256=$sha`nnotes=PSInterop`n\"; \
             $sig = ([BitConverter]::ToString($ec.SignData($utf8.GetBytes($canon))).Replace('-', '')).ToLowerInvariant(); \
             $man = \"version=99.5`nexe=CELLAN.exe`nsize=$size`nsha256=$sha`nsig=$sig`nnotes=PSInterop`n\"; \
             $manBytes = $utf8.GetBytes($man); \
             $lenBytes = [BitConverter]::GetBytes([uint32]$manBytes.Length); \
             $magic = [System.Text.Encoding]::ASCII.GetBytes('CLNUPD01'); \
             $fs = [System.IO.File]::Open('{}', [System.IO.FileMode]::Append, [System.IO.FileAccess]::Write); \
             $fs.Write($manBytes, 0, $manBytes.Length); \
             $fs.Write($lenBytes, 0, 4); \
             $fs.Write($magic, 0, 8); \
             $fs.Dispose()",
            pub_path.display().to_string().replace('\'', "''"),
            exe_path.display().to_string().replace('\'', "''"),
            exe_path.display().to_string().replace('\'', "''"),
        );

        let status = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-InputFormat",
                "None",
                "-Command",
                &ps_script,
            ])
            .stdin(std::process::Stdio::null())
            .status()
            .expect("应能调用 powershell.exe");
        assert!(status.success(), "PowerShell 签名脚本应成功退出");

        let pub_hex = std::fs::read_to_string(&pub_path).unwrap();
        env.sc("SC_UPDATE_PUBKEY", pub_hex.trim());
        let verified = inspect_signed_exe(&exe_path)
            .expect("PowerShell ECDsaCng 签出的 CLNUPD01 安装包必须通过 Rust 端验签");
        assert_eq!(verified.version, "99.5");
        assert_eq!(verified.notes, "PSInterop");
    }

    #[cfg(windows)]
    #[test]
    fn streaming_prefix_sha_verifies_signed_and_raw_staged_exe_and_rejects_bad_trailer() {
        let env = crate::test_env::TestEnv::new("update-streaming-sha");
        let kp = cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);

        let raw = b"MZ-streaming-prefix-sha256-payload-data-0123456789";
        let (manifest, full_exe) = make_test_signed_release(&kp, "99.7", raw, "流式单遍校验");

        // 1. Streaming hash across chunk boundaries matches manifest.sha256
        let mut h = PrefixSha256::new(manifest.size);
        for chunk in full_exe.chunks(11) {
            h.update(chunk);
        }
        let sha = h.finalize_hex().expect("complete prefix");
        assert_eq!(sha, manifest.sha256);

        // 2. Signed exe with CLNUPD01 trailer passes trailer-only check + precomputed sha
        let signed_path = env.path("signed.part");
        std::fs::write(&signed_path, &full_exe).unwrap();
        assert_eq!(inspect_signed_exe_trailer(&signed_path), Some(manifest.clone()));
        verify_and_finalize_staged_exe_with_sha(&signed_path, &manifest, Some(&sha)).unwrap();

        // 3. Raw exe without trailer gets trailer appended cleanly
        let raw_path = env.path("raw.part");
        std::fs::write(&raw_path, raw).unwrap();
        verify_and_finalize_staged_exe_with_sha(&raw_path, &manifest, Some(&sha)).unwrap();
        assert_eq!(std::fs::read(&raw_path).unwrap(), full_exe);

        // 4. Corrupted trailer is rejected even when precomputed prefix sha matches
        let mut bad_trailer = full_exe.clone();
        let last = bad_trailer.len() - 1;
        bad_trailer[last] ^= 0xFF;
        let bad_path = env.path("bad_trailer.part");
        std::fs::write(&bad_path, &bad_trailer).unwrap();
        assert!(
            verify_and_finalize_staged_exe_with_sha(&bad_path, &manifest, Some(&sha)).is_err()
        );
    }

    #[test]
    fn version_overflow_is_rejected_and_downgrade_manifest_blocked() {
        assert!(!is_valid_version_str("99999999999999999999999999.1"));
        assert!(!is_newer("99999999999999999999999999.1", "1.82"));
        assert!(!is_newer("1.0", VERSION));
        assert!(!is_newer(VERSION, VERSION));

        #[cfg(windows)]
        {
            let env = crate::test_env::TestEnv::new("update-downgrade-block");
            let kp = cng::TestKeyPair::generate();
            env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);
            let raw = b"MZ-old-version-payload";
            let (old_manifest, full_exe) = make_test_signed_release(&kp, "1.0", raw, "old");
            let staged = env.path("old.part");
            std::fs::write(&staged, &full_exe).unwrap();
            assert!(
                verify_and_finalize_staged_exe_with_sha(&staged, &old_manifest, None).is_err(),
                "downgrade signed manifest must be rejected by verifier"
            );
        }
    }

    #[test]
    fn http_header_deadline_covers_every_fragment_of_a_line() {
        let _env = crate::test_env::TestEnv::new("slow-http-header");
        let (mut reader, deadline, writer) = crate::read_deadline::slow_line();
        let result = read_bounded_http_line(&mut reader, MAX_HTTP_LINE_BYTES, deadline);
        writer.join().unwrap();
        assert!(result.unwrap_err().contains("超时"));
    }

    #[test]
    fn http_update_errors_use_plain_chinese_without_developer_jargon() {
        let cases: &[(&str, Vec<u8>)] = &[
            (
                "404",
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nNot Found"
                    .to_vec(),
            ),
            (
                "non-utf8",
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n\xFF\xFE\xFD\xFC"
                    .to_vec(),
            ),
            (
                "unsigned",
                b"HTTP/1.1 200 OK\r\nContent-Length: 16\r\nConnection: close\r\n\r\nversion=99.0\n"
                    .to_vec(),
            ),
            (
                "bad-sig",
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nversion=99.0\nexe=CELLAN.exe\nsize=10\nsha256={}\nsig={}\n",
                    "a".repeat(64),
                    "b".repeat(128)
                )
                .into_bytes(),
            ),
        ];
        for (name, resp) in cases {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let payload = resp.clone();
            let h = std::thread::spawn(move || {
                if let Ok((mut s, _)) = listener.accept() {
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf);
                    let _ = s.write_all(&payload);
                    let _ = s.flush();
                }
            });
            let url = format!("http://127.0.0.1:{port}");
            let err = check_http_with_pubkey(&url, Some(&"0".repeat(128))).unwrap_err();
            let _ = h.join();
            assert!(!err.contains("manifest.txt"), "{name}: 不应暴露 manifest.txt：{err}");
            assert!(!err.contains("UTF-8"), "{name}: 不应暴露 UTF-8：{err}");
            assert!(!err.contains("HTTP "), "{name}: 不应暴露原始 HTTP 码：{err}");
            assert!(!err.contains("签名发版脚本"), "{name}: 不应暴露发版脚本术语：{err}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn update_cleanup_removes_old_and_legacy_prev_files() {
        let env = crate::test_env::TestEnv::new("update-cleanup-no-prev");
        let kp = cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);

        let (_m_v1, full_v1) = make_test_signed_release(&kp, "99.1", b"MZ-v1-good-binary", "v1");
        let (_m_v2, full_v2) = make_test_signed_release(&kp, "99.2", b"MZ-v2-new-binary", "v2");

        let dir = env.path("install_dir");
        std::fs::create_dir_all(&dir).unwrap();
        let target_exe = dir.join("CELLAN.exe");
        let staged_v2 = dir.join("staged_v2.exe");
        let legacy_prev = dir.join("CELLAN.exe.prev");
        let legacy_rollback_old = dir.join("CELLAN.exe.99999.rollback.old");
        let stale_new = dir.join(".CELLAN.exe.99999.new");
        std::fs::write(&target_exe, &full_v1).unwrap();
        std::fs::write(&staged_v2, &full_v2).unwrap();
        std::fs::write(&legacy_prev, &full_v1).unwrap();
        std::fs::write(&legacy_rollback_old, b"old").unwrap();
        std::fs::write(&stale_new, b"stale").unwrap();

        install_to_target(&staged_v2, &target_exe).unwrap();
        assert_eq!(std::fs::read(&target_exe).unwrap(), full_v2);
        assert!(dir.join("CELLAN.exe.old").exists());

        cleanup_old_exe_for_target(&target_exe, std::process::id());
        assert!(!dir.join("CELLAN.exe.old").exists(), ".old 应直接清理");
        assert!(!legacy_prev.exists(), "历史 .prev 备份文件也应清理");
        assert!(!legacy_rollback_old.exists(), "历史 .rollback.old 应清理");
        assert!(!stale_new.exists(), "过期 .new 临时文件应清理");
        assert_eq!(std::fs::read(&target_exe).unwrap(), full_v2);
    }

    #[test]
    fn pure_rust_p256_manifest_signature_verifies_and_rejects_tampering() {
        let kp = cng::TestKeyPair::generate();
        let other = cng::TestKeyPair::generate();
        let (manifest, _full) = make_test_signed_release(&kp, "99.9", b"payload", "pure-rust");

        assert!(verify_manifest_sig_with_pubkey(&manifest, &kp.pubkey_hex));
        assert!(!verify_manifest_sig_with_pubkey(&manifest, &other.pubkey_hex));
        assert!(!verify_manifest_sig_with_pubkey(&manifest, "not-valid-hex"));

        let mut bad_notes = manifest.clone();
        bad_notes.notes = "tampered".into();
        assert!(!verify_manifest_sig_with_pubkey(&bad_notes, &kp.pubkey_hex));

        let mut bad_ver = manifest.clone();
        bad_ver.version = "99.10".into();
        assert!(!verify_manifest_sig_with_pubkey(&bad_ver, &kp.pubkey_hex));

        let mut bad_sig = manifest.clone();
        let mut sig_bytes = hex::decode(&bad_sig.sig).unwrap();
        sig_bytes[0] ^= 0x01;
        bad_sig.sig = hex::encode(sig_bytes);
        assert!(!verify_manifest_sig_with_pubkey(&bad_sig, &kp.pubkey_hex));
    }

    #[cfg(windows)]
    fn encode_http_chunked(data: &[u8], chunk_size: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in data.chunks(chunk_size.max(1)) {
            out.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
            out.extend_from_slice(chunk);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"0\r\n\r\n");
        out
    }

    #[cfg(windows)]
    #[test]
    fn m3_http_client_handles_chunked_redirects_eof_retry_content_length_bounds_and_keepalive() {
        let env = crate::test_env::TestEnv::new("update-m3-http11");
        let kp = cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);

        let raw_payload: Vec<u8> = (0..180_000u32).map(|i| (i % 251) as u8).collect();
        let (manifest, full) = make_test_signed_release(&kp, "99.31", &raw_payload, "HTTP/1.1 M3");
        let man_text = manifest.to_manifest_text();

        // 1. Transfer-Encoding: chunked for BOTH manifest.txt and CELLAN.exe + 302/307 redirects!
        let final_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let final_addr = final_listener.local_addr().unwrap();
        let man_chunked = encode_http_chunked(man_text.as_bytes(), 37);
        let exe_chunked = encode_http_chunked(&full, 19_000);
        let final_srv = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut s, _) = final_listener.accept().unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap() == 0 || h == "\r\n" || h == "\n" {
                        break;
                    }
                }
                if req_line.contains("/v2/manifest.txt") {
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                    );
                    let _ = s.write_all(&man_chunked);
                } else if req_line.contains("/v2/CELLAN.exe") {
                    let _ = s.write_all(
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                    );
                    let _ = s.write_all(&exe_chunked);
                }
                let _ = s.flush();
            }
        });
        let redir_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let redir_url = format!("http://{}", redir_listener.local_addr().unwrap());
        let redir_srv = std::thread::spawn(move || {
            let (mut s, _) = redir_listener.accept().unwrap();
            let _ = read_test_request(&s);
            let _ = write!(
                s,
                "HTTP/1.1 302 Found\r\nLocation: http://{final_addr}/v2/manifest.txt\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = s.flush();
        });
        let avail = check_http(&redir_url)
            .expect("302 + chunked manifest must succeed")
            .expect("newer release");
        assert_eq!(avail.manifest.version, "99.31");
        let verified = download_and_verify(&avail, |_, _| {}).expect("chunked exe download must succeed");
        assert_eq!(std::fs::read(&verified).unwrap(), full);
        redir_srv.join().unwrap();
        final_srv.join().unwrap();

        // 2. Redirect loop (>3 hops) and non-http scheme redirects must be rejected cleanly.
        let loop_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let loop_addr = loop_listener.local_addr().unwrap();
        let loop_srv = std::thread::spawn(move || {
            for _ in 0..4 {
                let (mut s, _) = loop_listener.accept().unwrap();
                let _ = read_test_request(&s);
                let _ = write!(
                    s,
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{loop_addr}/manifest.txt\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = s.flush();
            }
        });
        assert!(check_http(&format!("http://{loop_addr}")).is_err());
        loop_srv.join().unwrap();

        let https_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let https_addr = https_listener.local_addr().unwrap();
        let https_srv = std::thread::spawn(move || {
            let (mut s, _) = https_listener.accept().unwrap();
            let _ = read_test_request(&s);
            let _ = s.write_all(
                b"HTTP/1.1 301 Moved Permanently\r\nLocation: https://example.invalid/manifest.txt\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            let _ = s.flush();
        });
        assert!(check_http(&format!("http://{https_addr}")).is_err());
        https_srv.join().unwrap();

        // 3. Premature EOF before blank line in response headers triggers retry (NOT Ok(200, None)),
        //    trailing garbage past Content-Length is never written, and keep-alive stops immediately at Content-Length.
        let ka_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let ka_url = format!("http://{}", ka_listener.local_addr().unwrap());
        let man_bytes = man_text.clone().into_bytes();
        let ka_hold = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let ka_hold_bg = Arc::clone(&ka_hold);
        let ka_srv = std::thread::spawn(move || {
            let (mut s, _) = ka_listener.accept().unwrap();
            let _ = read_test_request(&s);
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                man_bytes.len()
            );
            let _ = s.write_all(&man_bytes);
            let _ = s.flush();
            // Deliberately keep TCP socket open (no FIN) until client finishes!
            while ka_hold_bg.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let ka_t0 = std::time::Instant::now();
        let ka_avail = check_http(&ka_url).unwrap().unwrap();
        assert!(
            ka_t0.elapsed() < Duration::from_secs(2),
            "keep-alive response must return immediately at Content-Length without waiting 8s for FIN ({:?})",
            ka_t0.elapsed()
        );
        ka_hold.store(false, Ordering::Release);
        ka_srv.join().unwrap();

        // 4. Premature header EOF -> retries -> trailing bytes past Content-Length ignored!
        let eof_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let eof_url = format!("http://{}", eof_listener.local_addr().unwrap());
        let full_bg = full.clone();
        let eof_srv = std::thread::spawn(move || {
            // Attempt 1: premature EOF inside response headers (no \r\n\r\n)
            let (mut s1, _) = eof_listener.accept().unwrap();
            let _ = read_test_request(&s1);
            let _ = s1.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 999999\r\n");
            let _ = s1.flush();
            drop(s1);
            // Attempt 2: valid Content-Length + extra trailing bytes that MUST NOT be written to .part
            let (mut s2, _) = eof_listener.accept().unwrap();
            let _ = read_test_request(&s2);
            let _ = write!(
                s2,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                full_bg.len()
            );
            let _ = s2.write_all(&full_bg);
            let _ = s2.write_all(b"TRAILING-GARBAGE-PAST-CONTENT-LENGTH");
            let _ = s2.flush();
        });
        let eof_avail = AvailableUpdate {
            manifest: ka_avail.manifest.clone(),
            source: UpdateSource::Http { base_url: eof_url },
        };
        let eof_path = download_and_verify(&eof_avail, |_, _| {})
            .expect("premature header EOF must retry and cap body strictly to Content-Length");
        assert_eq!(std::fs::read(&eof_path).unwrap(), full);
        eof_srv.join().unwrap();

        // 5. Conflicting duplicate Content-Length headers must be rejected.
        let dup_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let dup_url = format!("http://{}", dup_listener.local_addr().unwrap());
        let dup_srv = std::thread::spawn(move || {
            let (mut s, _) = dup_listener.accept().unwrap();
            let _ = read_test_request(&s);
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nContent-Length: 20\r\nConnection: close\r\n\r\n0123456789",
            );
            let _ = s.flush();
        });
        assert!(check_http(&dup_url).is_err());
        dup_srv.join().unwrap();

        // 6. Case-insensitive Content-Range ("Bytes ...") + 206 resume when attempt 1 had total == None (chunked).
        assert_eq!(parse_content_range("Bytes 100-199/200"), Some((100, 199, 200)));
        assert_eq!(parse_content_range("BYTES 0-9/10"), Some((0, 9, 10)));
        assert_eq!(parse_content_range("bytes 20-10/30"), None);

        let cr_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let cr_url = format!("http://{}", cr_listener.local_addr().unwrap());
        let half = full.len() / 2;
        let full_bg2 = full.clone();
        let cr_srv = std::thread::spawn(move || {
            // Attempt 1: chunked (so sink.total == None), drops right after sending `half` bytes.
            let (mut s1, _) = cr_listener.accept().unwrap();
            let _ = read_test_request(&s1);
            let _ = s1.write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            let _ = write!(s1, "{:x}\r\n", half);
            let _ = s1.write_all(&full_bg2[..half]);
            let _ = s1.write_all(b"\r\n");
            let _ = s1.flush();
            drop(s1);
            // Attempt 2: 206 Partial Content with uppercase "Bytes" unit and remaining bytes.
            let (mut s2, _) = cr_listener.accept().unwrap();
            let range = read_test_request(&s2);
            assert_eq!(range.as_deref(), Some(format!("bytes={half}-").as_str()));
            let rem = full_bg2.len() - half;
            let _ = write!(
                s2,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: Bytes {half}-{}/{}\r\nContent-Length: {rem}\r\nConnection: close\r\n\r\n",
                full_bg2.len() - 1,
                full_bg2.len()
            );
            let _ = s2.write_all(&full_bg2[half..]);
            let _ = s2.flush();
        });
        let cr_avail = AvailableUpdate {
            manifest,
            source: UpdateSource::Http { base_url: cr_url },
        };
        let cr_path = download_and_verify(&cr_avail, |_, _| {})
            .expect("206 resume after chunked (total=None) with case-insensitive Bytes must succeed");
        assert_eq!(std::fs::read(&cr_path).unwrap(), full);
        cr_srv.join().unwrap();

        // 7. 307 redirect on CELLAN.exe preserves Range header on resume.
        let exe_dst = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let exe_dst_addr = exe_dst.local_addr().unwrap();
        let full_bg3 = full.clone();
        let dst_srv = std::thread::spawn(move || {
            let (mut s, _) = exe_dst.accept().unwrap();
            let range = read_test_request(&s);
            assert_eq!(range.as_deref(), Some(format!("bytes={half}-").as_str()));
            let rem = full_bg3.len() - half;
            let _ = write!(
                s,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {half}-{}/{}\r\nContent-Length: {rem}\r\nConnection: close\r\n\r\n",
                full_bg3.len() - 1,
                full_bg3.len()
            );
            let _ = s.write_all(&full_bg3[half..]);
            let _ = s.flush();
        });
        let exe_src = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let exe_src_url = format!("http://{}", exe_src.local_addr().unwrap());
        let full_bg4 = full.clone();
        let src_srv = std::thread::spawn(move || {
            // Attempt 1: send first half then close.
            let (mut s1, _) = exe_src.accept().unwrap();
            let _ = read_test_request(&s1);
            let _ = write!(
                s1,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                full_bg4.len()
            );
            let _ = s1.write_all(&full_bg4[..half]);
            let _ = s1.flush();
            drop(s1);
            // Attempt 2: 307 Temporary Redirect to exe_dst; client must preserve Range!
            let (mut s2, _) = exe_src.accept().unwrap();
            let _ = read_test_request(&s2);
            let _ = write!(
                s2,
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{exe_dst_addr}/rel/CELLAN.exe\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = s2.flush();
        });
        let r307_avail = AvailableUpdate {
            manifest: ka_avail.manifest,
            source: UpdateSource::Http {
                base_url: exe_src_url,
            },
        };
        let r307_path = download_and_verify(&r307_avail, |_, _| {})
            .expect("307 redirect on exe resume must preserve Range and succeed");
        assert_eq!(std::fs::read(&r307_path).unwrap(), full);
        src_srv.join().unwrap();
        dst_srv.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn m4_embedded_http_server_aborts_on_bad_or_timed_out_headers_without_streaming_exe() {
        let env = crate::test_env::TestEnv::new("update-m4-server-headers");
        let kp = cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);
        let payload = vec![0xABu8; 64 * 1024];
        let (manifest, full) = make_test_signed_release(&kp, "99.4", &payload, "M4");
        let serve_dir = env.path("serve");
        std::fs::create_dir_all(&serve_dir).unwrap();
        std::fs::write(serve_dir.join("manifest.txt"), manifest.to_manifest_text()).unwrap();
        std::fs::write(serve_dir.join("CELLAN.exe"), &full).unwrap();

        let run_case = |raw_req: Vec<u8>, half_close: bool, head_timeout: Duration| -> Vec<u8> {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let addr = listener.local_addr().unwrap();
            let dir_bg = serve_dir.clone();
            let srv = std::thread::spawn(move || {
                let (s, _) = listener.accept().unwrap();
                let cache = std::sync::Mutex::new(ServerManifestCache::default());
                let _ = handle_update_http_conn_with_head_timeout(s, &dir_bg, &cache, head_timeout);
            });
            let mut client = TcpStream::connect(addr).unwrap();
            let _ = client.set_read_timeout(Some(Duration::from_secs(2)));
            client.write_all(&raw_req).unwrap();
            client.flush().unwrap();
            if half_close {
                let _ = client.shutdown(std::net::Shutdown::Write);
            }
            let mut resp = Vec::new();
            let _ = client.read_to_end(&mut resp);
            srv.join().unwrap();
            resp
        };

        // 1. Premature EOF before blank line: server closes with 0 bytes (must NOT send 200 + exe!).
        let r_eof = run_case(
            b"GET /CELLAN.exe HTTP/1.1\r\nHost: 127.0.0.1\r\n".to_vec(),
            true,
            Duration::from_secs(2),
        );
        assert!(r_eof.is_empty(), "premature header EOF must not stream exe (got {} bytes)", r_eof.len());

        // 2. Oversized single header line (>4096 B): server returns 431 and closes (no exe bytes).
        let mut oversized = b"GET /CELLAN.exe HTTP/1.1\r\nX-Big: ".to_vec();
        oversized.extend(std::iter::repeat_n(b'A', 5000));
        oversized.extend_from_slice(b"\r\n\r\n");
        let r_big = run_case(oversized, true, Duration::from_secs(2));
        let r_big_str = String::from_utf8_lossy(&r_big);
        assert!(r_big_str.starts_with("HTTP/1.1 431"), "expected 431, got: {r_big_str}");
        assert!(r_big.len() < 512);

        // 3. Invalid UTF-8 in header line: server returns 400 and closes (no exe bytes).
        let r_utf8 = run_case(
            b"GET /CELLAN.exe HTTP/1.1\r\nX-Bad: \xFF\xFE\r\n\r\n".to_vec(),
            true,
            Duration::from_secs(2),
        );
        let r_utf8_str = String::from_utf8_lossy(&r_utf8);
        assert!(r_utf8_str.starts_with("HTTP/1.1 400"), "expected 400, got: {r_utf8_str}");
        assert!(r_utf8.len() < 512);

        // 4. Stalled header timeout (no final \r\n\r\n): server closes with 0 bytes (never streams exe).
        let r_to = run_case(
            b"GET /CELLAN.exe HTTP/1.1\r\nHost: 127.0.0.1\r\n".to_vec(),
            false,
            Duration::from_millis(120),
        );
        assert!(r_to.is_empty(), "header timeout must not stream exe (got {} bytes)", r_to.len());
    }

    #[cfg(windows)]
    #[test]
    fn m5_signing_canonicalization_blocks_unsafe_exe_unsanitized_notes_and_trailer_smuggling() {
        let env = crate::test_env::TestEnv::new("update-m5-canonical");
        let kp = cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);

        // 1. Strict `is_safe_exe_filename` allowlist.
        assert!(is_safe_exe_filename("CELLAN.exe"));
        assert!(is_safe_exe_filename("CELLAN-2.18_rc1.exe"));
        for bad in [
            "",
            ".exe",
            "..exe",
            "CELLAN.exe\rX-Injected: 1",
            "CELLAN.exe HTTP/1.1",
            "CELLAN.exe?foo=bar",
            "CELLAN.exe#frag",
            "CELLAN .exe",
            "sub/CELLAN.exe",
            "sub\\CELLAN.exe",
            "C:CELLAN.exe",
            "CELLAN.bat",
            "中文.exe",
        ] {
            assert!(!is_safe_exe_filename(bad), "must reject unsafe exe filename: {bad:?}");
        }

        // 2. `verify_manifest_sig_with_pubkey` rejects unsanitized notes even when canonical sig matches.
        let raw = b"MZ-m5-canonical-test-payload";
        let (manifest, _full) = make_test_signed_release(&kp, "99.5", raw, "clean notes");
        assert!(verify_manifest_sig_with_pubkey(&manifest, &kp.pubkey_hex));

        let mut unsanitized = manifest.clone();
        unsanitized.notes = "  clean notes\r\n".into();
        assert!(
            !verify_manifest_sig_with_pubkey(&unsanitized, &kp.pubkey_hex),
            "unsanitized notes with whitespace/CRLF must fail verify_manifest_sig"
        );
        let mut bad_exe = manifest.clone();
        bad_exe.exe = "CELLAN.exe\rX-Evil: 1".into();
        assert!(
            !verify_manifest_sig_with_pubkey(&bad_exe, &kp.pubkey_hex),
            "unsafe exe filename must fail verify_manifest_sig"
        );

        // 3. `inspect_signed_exe_trailer` and `verify_and_finalize_staged_exe_with_sha` reject
        //    CLNUPD01 PE overlay smuggling `# comments`, unknown keys, or duplicate keys!
        let smuggled_cases = [
            format!("{}# smuggled comment payload\n", manifest.to_manifest_text()),
            format!("{}evil_key=unsigned_7kb_payload\n", manifest.to_manifest_text()),
            format!("{}notes=clean notes\n", manifest.to_manifest_text()),
        ];
        for (idx, smuggled_text) in smuggled_cases.into_iter().enumerate() {
            let mut exe = raw.to_vec();
            let body = smuggled_text.as_bytes();
            exe.extend_from_slice(body);
            exe.extend_from_slice(&(body.len() as u32).to_le_bytes());
            exe.extend_from_slice(TRAILER_MAGIC);
            let p = env.path(&format!("smuggled-{idx}.part"));
            std::fs::write(&p, &exe).unwrap();
            assert!(
                inspect_signed_exe_trailer(&p).is_none(),
                "case {idx}: strict trailer inspection must reject smuggled overlay"
            );
            assert!(
                verify_and_finalize_staged_exe_with_sha(&p, &manifest, None).is_err(),
                "case {idx}: finalize must reject smuggled CLNUPD01 trailer"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn l6_local_bundle_cache_invalidates_on_disk_swap_and_explicit_invalidate() {
        let env = crate::test_env::TestEnv::new("update-l6-bundle-cache");
        let kp = cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);

        let (m_v1, full_v1) = make_test_signed_release(&kp, "99.1", b"MZ-v1-exe-bytes", "v1");
        let (_m_v2, full_v2) =
            make_test_signed_release(&kp, "99.2", b"MZ-v2-new-exe-bytes-longer", "v2");

        let exe = env.path("CELLAN.exe");
        std::fs::write(&exe, &full_v1).unwrap();

        let mut cache = LocalBundleCacheState::new();
        let (stamp_v1, bundle_v1) = compute_local_signed_bundle_for(&exe, "99.1");
        assert!(bundle_v1.is_some());
        cache.store_if_current(1, 1, stamp_v1.clone(), stamp_v1.clone(), bundle_v1);
        assert_eq!(
            cache
                .get_fresh(1, &stamp_v1)
                .flatten()
                .map(|(_, m)| m.version),
            Some("99.1".to_string())
        );

        // Swap exe on disk to v2 (simulating `install_in_place` before process restart).
        let staged_v2 = env.path("v2.verified.exe");
        std::fs::write(&staged_v2, &full_v2).unwrap();
        install_to_target(&staged_v2, &exe).unwrap();

        // Disk stamp changed -> cache MUST miss instead of serving v2 bytes under v1 manifest!
        let stamp_v2 = exe_disk_stamp(&exe);
        assert_ne!(stamp_v1, stamp_v2);
        assert!(cache.get_fresh(1, &stamp_v2).is_none());
        let (_, recomputed_for_v1) = compute_local_signed_bundle_for(&exe, "99.1");
        assert!(
            recomputed_for_v1.is_none(),
            "running v1 process must return None once disk exe has been swapped to v2"
        );

        // Explicit epoch invalidation also prevents an in-flight v1 compute from poisoning cache.
        cache.invalidate();
        assert!(cache
            .store_if_current(1, 2, stamp_v1.clone(), stamp_v1.clone(), Some((exe.clone(), m_v1)))
            .is_none());
        assert!(cache.get_fresh(2, &stamp_v1).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn h18_http_download_cooperative_cancel_aborts_cleanly_and_cleans_part() {
        let env = crate::test_env::TestEnv::new("update-h18-http-cancel");
        let kp = cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);

        let payload = vec![0x77u8; 512 * 1024];
        let (manifest, full) = make_test_signed_release(&kp, "99.82", &payload, "cancel test");
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let full_bg = full.clone();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = read_test_request(&s);
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                full_bg.len()
            );
            let first_chunk = full_bg.len().min(4096);
            if s.write_all(&full_bg[..first_chunk]).is_ok() {
                let _ = s.flush();
                // Keep the connection paused in-flight until the test verifies the `.part` file
                // on disk and triggers cooperative cancellation.
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            }
        });

        let avail = AvailableUpdate {
            manifest,
            source: UpdateSource::Http { base_url },
        };
        let updates_dir = app_dir().join("updates");
        let expected_prefix = format!("CELLAN-99.82-{}.", std::process::id());
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let observed_paths: std::sync::Mutex<Option<(PathBuf, PathBuf)>> =
            std::sync::Mutex::new(None);
        let res = download_and_verify(&avail, |done, _| {
            if done > 0 && !cancelled.swap(true, Ordering::AcqRel) {
                let matching_parts: Vec<PathBuf> = std::fs::read_dir(&updates_dir)
                    .expect("updates staging dir must exist during in-flight download")
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|name| {
                                name.starts_with(&expected_prefix) && name.ends_with(".part")
                            })
                    })
                    .collect();
                assert_eq!(
                    matching_parts.len(),
                    1,
                    "expected exactly one in-flight task-numbered .part file under {:?}, found {:?}",
                    updates_dir,
                    matching_parts
                );
                let in_flight_part = matching_parts[0].clone();
                let fname = in_flight_part.file_name().unwrap().to_str().unwrap();
                let attempt_str = fname
                    .strip_prefix(&expected_prefix)
                    .and_then(|s| s.strip_suffix(".part"))
                    .expect("in-flight .part must carry numeric task attempt suffix");
                let attempt: u64 = attempt_str
                    .parse()
                    .expect("task attempt suffix must be a valid u64");
                let (expected_part, expected_verified) =
                    attempt_staging_paths("99.82", attempt).unwrap();
                assert_eq!(
                    in_flight_part, expected_part,
                    "in-flight .part path must match attempt_staging_paths helper"
                );
                assert!(
                    expected_part.is_file(),
                    "task-numbered .part file must exist on disk while download is paused in-flight"
                );
                let written_len = std::fs::metadata(&expected_part)
                    .expect("stat in-flight .part")
                    .len();
                assert!(
                    written_len >= done,
                    "in-flight .part ({written_len} bytes) must reflect received progress ({done} bytes)"
                );
                *observed_paths.lock().unwrap() = Some((expected_part, expected_verified));

                request_cancel_http_download();
                let _ = release_tx.send(());
            }
        });
        // Ensure server thread always unblocks even if download failed before progress fired.
        let _ = release_tx.send(());
        let err = res.expect_err("cancelled HTTP download must abort");
        assert!(err.contains("已取消"), "unexpected error: {err}");

        let (part_path, verified_path) = observed_paths
            .into_inner()
            .unwrap()
            .expect("progress callback must have observed the in-flight task-numbered .part file");
        assert!(
            !part_path.exists(),
            "cancelled HTTP download must remove exact task-numbered .part ({})",
            part_path.display()
        );
        assert!(
            !verified_path.exists(),
            "cancelled HTTP download must not leave task-numbered .verified.exe ({})",
            verified_path.display()
        );
        let leftovers: Vec<PathBuf> = std::fs::read_dir(&updates_dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| name.starts_with(&expected_prefix))
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "no task-numbered .part or .verified staging files may remain after cancel: {:?}",
            leftovers
        );
        srv.join().expect("mock HTTP server thread must exit cleanly");
    }

    #[cfg(windows)]
    #[test]
    fn m5p3d1_1663_query_only_redirects_preserve_manifest_and_installer_paths_end_to_end() {
        let env = crate::test_env::TestEnv::new("update-1663-query-redirect-e2e");
        let kp = cng::TestKeyPair::generate();
        env.sc("SC_UPDATE_PUBKEY", &kp.pubkey_hex);

        let payload: Vec<u8> = (0..64_000u32).map(|i| ((i * 13) % 251) as u8).collect();
        let (manifest, full) = make_test_signed_release(&kp, "99.91", &payload, "query redirect");
        let man_bytes = manifest.to_manifest_text().into_bytes();

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}/r");
        let full_bg = full.clone();
        let srv = std::thread::spawn(move || {
            let mut seen_paths = Vec::new();
            for step in 0..5 {
                let (mut s, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap() == 0 || h == "\r\n" || h == "\n" {
                        break;
                    }
                }
                let path = req_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                seen_paths.push(path.clone());
                match step {
                    0 => {
                        assert_eq!(path, "/r/manifest.txt");
                        let _ = s.write_all(
                            b"HTTP/1.1 302 Found\r\nLocation: ?v=219\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                    1 => {
                        assert_eq!(path, "/r/manifest.txt?v=219");
                        let _ = write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            man_bytes.len()
                        );
                        let _ = s.write_all(&man_bytes);
                    }
                    2 => {
                        assert_eq!(path, "/r/CELLAN.exe");
                        let _ = s.write_all(
                            b"HTTP/1.1 307 Temporary Redirect\r\nLocation: ?old=1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                    3 => {
                        assert_eq!(path, "/r/CELLAN.exe?old=1");
                        let _ = s.write_all(
                            b"HTTP/1.1 302 Found\r\nLocation: ?v=219#frag\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                    }
                    _ => {
                        assert_eq!(path, "/r/CELLAN.exe?v=219");
                        let _ = write!(
                            s,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            full_bg.len()
                        );
                        let _ = s.write_all(&full_bg);
                    }
                }
                let _ = s.flush();
            }
            seen_paths
        });

        let avail = check_http(&base_url)
            .expect("query-only redirect on manifest.txt must succeed")
            .expect("newer release");
        assert_eq!(avail.manifest.version, "99.91");
        assert!(
            matches!(&avail.source, UpdateSource::Http { base_url: u } if u == &base_url),
            "clean_url must preserve /r prefix after query-only redirect, got {:?}",
            avail.source
        );
        let downloaded = download_and_verify(&avail, |_, _| {})
            .expect("chained query-only redirects on CELLAN.exe must preserve filename");
        assert_eq!(std::fs::read(&downloaded).unwrap(), full);

        let seen = srv.join().unwrap();
        let seen_refs: Vec<&str> = seen.iter().map(String::as_str).collect();
        assert_eq!(
            seen_refs,
            vec![
                "/r/manifest.txt",
                "/r/manifest.txt?v=219",
                "/r/CELLAN.exe",
                "/r/CELLAN.exe?old=1",
                "/r/CELLAN.exe?v=219",
            ]
        );
    }
}

#[cfg(test)]
mod m5p2c_o_update_cleanup;

#[cfg(test)]
mod m5p2d_qa_requirement;
