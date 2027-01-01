//! 会话发现：同目录的工作簿共用隐藏目录 .~CELLAN，旧版放在工作簿旁的卡片仍可发现。
//!
//! 为什么用文件而不是广播：用户的实际场景是 Z: 盘上的共享工作簿，
//! 两个人在不同网段、甚至广播被交换机拦掉，UDP 都到不了；但两个人都能
//! 读写同一个目录，所以把"谁在编辑、地址是多少"写进目录里最可靠。
//!
//! 目录内卡片名 `.~sheetflow-<文件名>.lock`，内容是 key=value 行，每 5 秒刷新一次
//! 心跳。超时后结合服务器文件时间和 TCP 探活判断能否接任。

mod room_identity;
mod sidecars;
pub(crate) use room_identity::{OwnRoomPort, room_tag};
use sidecars::*;
pub(crate) use sidecars::ensure_sidecar_dir;

use std::io::Write;
use std::path::{Path, PathBuf};

/// 心跳多久算新鲜
pub const STALE_SECS: u64 = 20;

#[derive(Clone, Debug, PartialEq)]
pub struct LockInfo {
    /// 由实际读取位置决定，不接受卡片正文指定的路径。
    pub(crate) legacy_path: bool,
    pub file: String,
    pub host: String,
    /// 宿主机器全部候选局域网地址（`ip:port`），兼容多网卡/虚拟网卡环境自动寻址
    pub hosts: Vec<String>,
    pub user: String,
    pub machine: String,
    pub pid: u32,
    pub beat: u64,
    /// 宿主会话唯一标识（围栏令牌）：防止其他宿主误删或无条件覆盖占用卡
    pub session: String,
    /// 宿主建房时的毫秒时间戳，用于双宿主冲突时的确定性主从裁决
    pub started_ms: u64,
    /// 自动协作的房间密钥（宿主开房时随机生成）。只有能读到这个共享目录的人
    /// 才拿得到它，等于把「谁能入房」收紧到「谁能读这个文件夹」。
    /// 设了房间口令或工作簿有打开密码时为空，此时入房必须知道口令。
    pub secret: String,
    /// 宿主当前在线成员数（含宿主自身）；旧版 v1.95 占用卡未写此键时为 `None`
    pub peer_count: Option<u32>,
    /// 宿主宣告的协作协议代际（旧版 v1.99 及更早占用卡未写此键时为 `None`）
    pub protocol_gen: Option<u16>,
    /// 宿主强制要求的最低协作协议代际（旧版占用卡未写此键时为 `None`）
    pub min_protocol_gen: Option<u16>,
}

/// 生成自动协作用的随机房间密钥（256 位，十六进制）
pub fn new_room_secret() -> std::io::Result<String> {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).map_err(|e| std::io::Error::other(format!("系统随机数不可用：{e}")))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// 生成单文件手动共享用的 12 位清晰随机邀请口令（60 位 CSPRNG 熵，排除 0/O/1/I 易混字符；配合 20 万轮 PBKDF2 加密通道）。
pub fn new_invite_code() -> std::io::Result<String> {
    const ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    let mut raw = [0u8; 12];
    getrandom::fill(&mut raw).map_err(|e| std::io::Error::other(format!("系统随机数不可用：{e}")))?;
    let mut out = String::with_capacity(12);
    for byte in raw {
        out.push(ALPHABET[(byte & 31) as usize] as char);
    }
    Ok(out)
}

fn is_chat_token_end_punct(c: char) -> bool {
    matches!(
        c,
        '。' | '，' | '；' | '！' | '？' | '）' | '】' | '》' | '"' | '\'' | ')' | ']' | '>' | ',' | ';'
    )
}

fn secret_needs_link_encoding(secret: &str) -> bool {
    secret.chars().any(char::is_whitespace)
        || secret.chars().last().is_some_and(is_chat_token_end_punct)
}

fn encode_share_secret(secret: &str) -> String {
    let mut out = String::with_capacity(secret.len());
    for b in secret.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'~') {
            out.push(*b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn decode_share_secret(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_string())
}

/// 组装 `cellan://IP:端口#口令`（或含空格/句末标点时用 `cellan://IP:端口?kp=编码口令`）一键邀请链接。
/// - 普通中文/ASCII/含 `%` 等无需转义的口令（如 `财务部`、`%41`、`7K9M2PX4Q8NR`）直接走原样 `#口令`，与 1.90 旧版双向互通；
/// - 含空白、`#`、`?` 或以聊天句末标点结尾的口令（如 `财务 二组`、`财务。`）改走 `?kp=` 百分号编码，避免聊天软件截断。
pub fn format_share_link(addr: &str, secret: &str) -> String {
    let addr = addr.trim();
    let secret = secret.trim();
    if secret.is_empty() {
        format!("cellan://{addr}")
    } else if secret_needs_link_encoding(secret) {
        format!("cellan://{addr}?kp={}", encode_share_secret(secret))
    } else {
        format!("cellan://{addr}#{secret}")
    }
}

/// 组装对外转发的单文件协作邀请文案（含可直接一键粘贴识别的 `cellan://` 邀请码）。
pub fn format_share_invite_message(doc_title: &str, addr: &str, secret: &str) -> String {
    let title = if doc_title.trim().is_empty() {
        "未命名表格"
    } else {
        doc_title.trim()
    };
    let link = format_share_link(addr, secret);
    format!(
        "邀请你实时协作「{title}」（仅共享此文件，不共享本地文件夹）\n在 CELLAN「共享」或首页「局域网协作」里点「粘贴并加入」即可：{link}"
    )
}

/// 校验主机名标签序列（仅允许 ASCII 字母/数字/连字符与点号，禁止空标签与首尾点/连字符）。
fn is_valid_hostname_label_seq(host: &str, require_qualified: bool) -> bool {
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') {
        return false;
    }
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        return false;
    }
    if !host.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.bytes().any(|b| b.is_ascii_alphanumeric())
    }) {
        return false;
    }
    if require_qualified {
        host.eq_ignore_ascii_case("localhost") || host.contains('.')
    } else {
        true
    }
}

/// 统一规范化单个协作连接目标（邀请文本与实际连接共用）：
/// - 统一拒绝 `0` 端口（IPv4、IPv6、主机名一视同仁）；
/// - 裸 IPv6（如 `::1`、`2001:db8::abcd`、`2001:db8::1234`）与无端口方括号 IPv6（如 `[::1]`）
///   均规范化为 `[ipv6]:default_port`；
/// - 拒绝非法方括号形式（如 `[foo]:7878`、`[127.0.0.1]:7878`、`[::1`、`::1]`）及多冒号非 IPv6。
pub(crate) fn normalize_single_join_target(
    part: &str,
    default_port: u16,
    require_qualified_bare_host: bool,
) -> std::io::Result<(String, u16)> {
    let s = part.trim();
    let invalid = |msg: String| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg);
    if s.is_empty() || !s.is_ascii() || s.contains("://") {
        return Err(invalid(format!("地址格式不对：{part}")));
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-' | b'[' | b']'))
    {
        return Err(invalid(format!("地址格式不对：{part}")));
    }
    if let Ok(sa) = s.parse::<std::net::SocketAddr>() {
        if sa.port() == 0 {
            return Err(invalid(format!("地址端口不能为 0：{part}")));
        }
        return Ok((sa.to_string(), sa.port()));
    }
    if let Ok(ip) = s.parse::<std::net::IpAddr>() {
        let sa = std::net::SocketAddr::new(ip, default_port);
        return Ok((sa.to_string(), default_port));
    }
    if s.contains('[') || s.contains(']') {
        if let Some(inner) = s.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            if let Ok(v6) = inner.parse::<std::net::Ipv6Addr>() {
                let sa = std::net::SocketAddr::from((v6, default_port));
                return Ok((sa.to_string(), default_port));
            }
        }
        return Err(invalid(format!("地址格式不对：{part}")));
    }
    if let Some((host, p)) = s.rsplit_once(':') {
        let host = host.trim();
        let port_str = p.trim();
        if host.is_empty() || host.contains(':') || !is_valid_hostname_label_seq(host, false) {
            return Err(invalid(format!("地址格式不对：{part}")));
        }
        let port: u16 = port_str
            .parse()
            .map_err(|_| invalid(format!("地址端口格式不对：{part}")))?;
        if port == 0 {
            return Err(invalid(format!("地址端口不能为 0：{part}")));
        }
        return Ok((format!("{host}:{port}"), port));
    }
    if !is_valid_hostname_label_seq(s, require_qualified_bare_host) {
        return Err(invalid(format!("地址格式不对：{part}")));
    }
    Ok((format!("{s}:{default_port}"), default_port))
}

/// 统一规范化逗号分隔的协作目标地址列表，供 `parse_share_invite` 与 `net::parse_join_targets` 共用。
pub(crate) fn normalize_join_targets(
    raw: &str,
    default_port: u16,
    require_qualified_bare_host: bool,
) -> std::io::Result<(String, u16, Vec<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "请填写协作地址",
        ));
    }
    let mut targets = Vec::new();
    let mut first_port = default_port;
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("地址格式不对：{raw}"),
            ));
        }
        let (normalized, port) =
            normalize_single_join_target(part, default_port, require_qualified_bare_host)?;
        if targets.is_empty() {
            first_port = port;
        }
        if !targets.contains(&normalized) {
            targets.push(normalized);
        }
    }
    let display_addr = targets[0].clone();
    Ok((display_addr, first_port, targets))
}

/// 智能解析其他用户发来的邀请内容：
/// - 含 `cellan://IP:端口#口令`、`cellan://IP:端口?kp=编码口令` 或 `?k=口令` 的整段聊天消息；
/// - 裸 `cellan://IP:端口#口令`、`IP:端口#口令`、`IP#口令`；
/// - 普通 `IP:端口`、`[IPv6]:端口`、裸 IPv4/IPv6 或逗号分隔多地址。
pub fn parse_share_invite(raw: &str) -> Option<(String, Option<String>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    fn trim_token_end(s: &str, allow_close_bracket: bool) -> &str {
        s.trim_end_matches(|c: char| is_chat_token_end_punct(c) && (allow_close_bracket || c != ']'))
    }
    fn split_addr_and_secret(s: &str) -> (&str, Option<&str>, bool) {
        // 地址段本身不含 `#` 或 `?`，取最早出现的分隔符，确保 `addr#team#2`、`addr#Q?3`、
        // `addr#a?kp=1` 均与 1.90 旧版一致按 `#` 原文解析，仅以 `?kp=` 开头的参数做百分号解码。
        let hash_pos = s.find('#');
        let kp_pos = s.find("?kp=");
        let k_pos = s.find("?k=");
        let best = [
            hash_pos.map(|i| (i, 1usize, false)),
            kp_pos.map(|i| (i, 4usize, true)),
            k_pos.map(|i| (i, 3usize, false)),
        ]
        .into_iter()
        .flatten()
        .min_by_key(|(i, _, _)| *i);
        match best {
            Some((pos, delim_len, pct)) => (&s[..pos], Some(&s[pos + delim_len..]), pct),
            None => (s, None, false),
        }
    }
    let (addr_raw, sec_raw, sec_is_pct_encoded) = if let Some(idx) = trimmed.find("cellan://").or_else(|| {
        trimmed
            .to_ascii_lowercase()
            .find("cellan://")
    }) {
        let rest = &trimmed[idx + "cellan://".len()..];
        let token = rest
            .split(|c: char| c.is_whitespace())
            .next()
            .unwrap_or("");
        let allow_close_bracket = idx > 0 && trimmed[..idx].ends_with('[');
        let candidate = trim_token_end(token, allow_close_bracket);
        if candidate.is_empty() {
            return None;
        }
        split_addr_and_secret(candidate)
    } else {
        let (a, s, pct) = split_addr_and_secret(trimmed);
        if s.is_some() {
            (a, s, pct)
        } else {
            (trim_token_end(trimmed, false), None, false)
        }
    };
    let addr = addr_raw.trim().trim_end_matches('/');
    let (_, _, targets) = normalize_join_targets(addr, crate::net::DEFAULT_PORT, true).ok()?;
    let secret = sec_raw
        .map(|s| {
            if sec_is_pct_encoded {
                decode_share_secret(s)
            } else {
                s.to_string()
            }
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some((targets.join(","), secret))
}

impl LockInfo {
    /// 宿主是否为自动协作写了房间密钥（旧版本宿主不写）
    pub fn has_secret(&self) -> bool {
        !self.secret.trim().is_empty()
    }

    /// 若占用卡已显式宣告宿主协议代际，则在建立 TCP 连接前提前评估互操作结论；
    /// 未携带 `proto_gen` 的历史过渡卡片返回 `None`，交由 TCP 握手阶段的 `ChallengeSalt`/`Welcome` 统一判定。
    pub fn negotiate_protocol(&self) -> Option<sheetcore::sync::ProtocolNegotiation> {
        let peer_gen = self.protocol_gen?;
        let peer_min = self.min_protocol_gen.unwrap_or_else(|| peer_gen.min(1));
        Some(sheetcore::sync::negotiate_with_current(peer_gen, peer_min))
    }

    pub fn candidate_addrs(&self) -> Vec<String> {
        let mut out = Vec::new();
        if !self.host.trim().is_empty() {
            out.push(self.host.trim().to_string());
        }
        for h in &self.hosts {
            let h = h.trim();
            if !h.is_empty() && !out.iter().any(|x| x == h) {
                out.push(h.to_string());
            }
        }
        out
    }

    pub fn join_spec(&self) -> String {
        self.candidate_addrs().join(",")
    }

    pub fn matches_addr(&self, addr_spec: &str) -> bool {
        let cands = self.candidate_addrs();
        addr_spec
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .any(|s| cands.iter().any(|c| c == s))
    }

    /// 判断卡片上的宿主地址是否相对 `prev_addr_spec` 发生了需要重新拨号的变化：
    /// - 两者候选地址完全无交集（`!matches_addr`）；或
    /// - 原首选地址已不在新卡片候选中，且新卡片的首选地址未出现在旧地址列表里
    ///   （兼容宿主机保留不变的 VirtualBox/VMware 副网卡、但主局域网 IP 已切换的场景）。
    pub fn addr_changed_from(&self, prev_addr_spec: &str) -> bool {
        let prev: Vec<&str> = prev_addr_spec
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if prev.is_empty() {
            return false;
        }
        let cands = self.candidate_addrs();
        if cands.is_empty() {
            return false;
        }
        if !prev.iter().any(|p| cands.iter().any(|c| c == p)) {
            return true;
        }
        let prev_primary = prev[0];
        let new_primary = cands[0].as_str();
        !cands.iter().any(|c| c == prev_primary) && !prev.contains(&new_primary)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostLiveness {
    /// TCP 探测可达，宿主明确在线
    Reachable,
    /// TCP 暂不可达（如跨网段或防火墙拦截），但共享目录心跳仍新鲜
    UnreachableButFresh,
    /// 端口明确拒绝连接（RST）或心跳已超时，原宿主已离线
    Dead,
}

/// 纯路径计算，供后台写队列和读缓存统一识别同一工作簿。
pub fn lock_path(file: &Path) -> PathBuf {
    sidecar_path(file, "lock")
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn new_session_id() -> String {
    let mut raw = [0u8; 16];
    if getrandom::fill(&mut raw).is_ok() {
        hex::encode(raw)
    } else {
        format!("{:08x}{:016x}", std::process::id(), now_ms())
    }
}

pub fn machine_name() -> String {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "unknown".into())
    })
    .clone()
}

#[cfg(windows)]
fn set_win_attrs(path: &Path, attrs: u32) {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileAttributesW(name: *const u16, attrs: u32) -> i32;
    }
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let _ = SetFileAttributesW(wide.as_ptr(), attrs);
    }
}

fn hide_sidecar(path: &Path) {
    #[cfg(windows)]
    set_win_attrs(path, 0x02); // FILE_ATTRIBUTE_HIDDEN
    #[cfg(not(windows))]
    let _ = path;
}

fn unhide_before_replace(path: &Path) {
    #[cfg(windows)]
    set_win_attrs(path, 0x80); // FILE_ATTRIBUTE_NORMAL，无条件清除 HIDDEN/READONLY，规避 SMB 存在性缓存与 MoveFileExW 拒绝访问
    #[cfg(not(windows))]
    let _ = path;
}

fn is_transient_fs_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(windows)]
    if let Some(code) = err.raw_os_error() {
        // 5 = ERROR_ACCESS_DENIED, 32 = ERROR_SHARING_VIOLATION,
        // 33 = ERROR_LOCK_VIOLATION, 303 = ERROR_DELETE_PENDING
        if matches!(code, 5 | 32 | 33 | 303) {
            return true;
        }
    }
    false
}

fn remove_file_retry(path: &Path) -> std::io::Result<()> {
    const DELAYS_MS: [u64; 4] = [15, 30, 50, 80];
    for attempt in 0..=DELAYS_MS.len() {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if is_transient_fs_error(&e) && attempt < DELAYS_MS.len() => {
                unhide_before_replace(path);
                std::thread::sleep(std::time::Duration::from_millis(DELAYS_MS[attempt]));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn create_new_normal(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.share_mode(0x01 | 0x02 | 0x04);
    }
    opts.open(path)
}

fn create_new_hidden(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.attributes(0x02).share_mode(0x01 | 0x02 | 0x04); // FILE_ATTRIBUTE_HIDDEN
    }
    opts.open(path)
}

fn atomic_write_text(target: &Path, content: &str) -> std::io::Result<()> {
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // 临时文件不带 HIDDEN 属性，避免部分 Samba/NAS 对带 HIDDEN 的 MoveFileExW 报拒绝访问
    let mut tmp = PathBuf::new();
    let mut created = None;
    let mut last_create_err = None;
    for _ in 0..3 {
        let nonce = getrandom::u64().unwrap_or_else(|_| now_ms());
        let cand = dir.join(format!(".~sf-{}-{nonce:016x}.tmp", std::process::id()));
        match create_new_normal(&cand) {
            Ok(f) => {
                tmp = cand;
                created = Some(f);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_create_err = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    let mut f = match created {
        Some(f) => f,
        None => {
            return Err(last_create_err.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::AlreadyExists, "临时锁文件名冲突")
            }))
        }
    };
    let write_res = (|| {
        f.write_all(content.as_bytes())?;
        f.flush()?;
        Ok::<(), std::io::Error>(())
    })();
    drop(f);
    if let Err(e) = write_res {
        let _ = remove_file_retry(&tmp);
        return Err(e);
    }

    // Windows SMB/NAS 上对端正在读取或杀软扫描时 rename 可能短暂返回 PermissionDenied / 共享冲突，退避重试
    const DELAYS_MS: [u64; 5] = [15, 30, 50, 80, 120];
    let mut last_err = None;
    for attempt in 0..=DELAYS_MS.len() {
        unhide_before_replace(target);
        match std::fs::rename(&tmp, target) {
            Ok(()) => {
                hide_sidecar(target);
                return Ok(());
            }
            Err(e) if is_transient_fs_error(&e) => {
                last_err = Some(e);
                if attempt < DELAYS_MS.len() {
                    std::thread::sleep(std::time::Duration::from_millis(DELAYS_MS[attempt]));
                }
            }
            Err(e) => {
                let _ = remove_file_retry(&tmp);
                return Err(e);
            }
        }
    }

    // 若目标文件已存在但 NAS 禁止原子 rename 覆盖（持续 PermissionDenied），回退为就地覆盖写并清理临时文件
    if target.exists() {
        unhide_before_replace(target);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).truncate(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0x01 | 0x02 | 0x04);
        }
        if let Ok(mut tf) = opts.open(target) {
            let direct_res = (|| {
                tf.write_all(content.as_bytes())?;
                tf.flush()?;
                Ok::<(), std::io::Error>(())
            })();
            drop(tf);
            if direct_res.is_ok() {
                let _ = remove_file_retry(&tmp);
                hide_sidecar(target);
                return Ok(());
            }
        }
    }

    let _ = remove_file_retry(&tmp);
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::PermissionDenied, "原子替换锁文件失败")
    }))
}

/// 写占用卡。失败不致命（只读目录里就是发现不了，不影响正常编辑）
pub fn write(file: &Path, host: &str, user: &str) -> std::io::Result<()> {
    write_session(file, host, user, "", 0)
}

pub fn write_session(
    file: &Path,
    host: &str,
    user: &str,
    session: &str,
    started_ms: u64,
) -> std::io::Result<()> {
    write_session_with_hosts(file, host, &[], user, session, started_ms, "")
}

const MAX_LOCK_FILE_BYTES: u64 = 16 * 1024;

/// 校验会话令牌：仅允许 1..=64 位单段 ASCII 安全字符，防止 `.dead-<session>` 路径穿越。
fn is_valid_session_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// 单行锁文件字段清洗：剥离 CR/LF 防止换行注入其他键值对。
fn sanitize_single_line(s: &str) -> String {
    s.chars().filter(|&c| c != '\r' && c != '\n').collect()
}

/// 有界读取锁文件文本（上限 16 KiB，防止共享目录恶意超大锁文件耗尽内存）。
/// 对 Windows SMB 并发替换时的瞬时共享冲突和刚创建尚未刷盘的 0 字节文件做短暂退避重试；
/// 文件确实不存在（`NotFound`）时零等待立即返回 `None`。
fn read_bounded_text(path: &Path) -> Option<String> {
    use std::io::Read;
    const DELAYS_MS: [u64; 4] = [15, 25, 40, 60];
    let mut saw_empty = false;
    for attempt in 0..=DELAYS_MS.len() {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.share_mode(0x01 | 0x02 | 0x04);
        }
        match opts.open(path) {
            Ok(f) => {
                let mut buf = Vec::new();
                match f.take(MAX_LOCK_FILE_BYTES + 1).read_to_end(&mut buf) {
                    Ok(_) => {
                        if buf.len() as u64 > MAX_LOCK_FILE_BYTES {
                            return None;
                        }
                        if buf.is_empty() {
                            saw_empty = true;
                            if attempt < DELAYS_MS.len() {
                                std::thread::sleep(std::time::Duration::from_millis(
                                    DELAYS_MS[attempt],
                                ));
                                continue;
                            }
                            return Some(String::new());
                        }
                        return String::from_utf8(buf).ok();
                    }
                    Err(e) if is_transient_fs_error(&e) && attempt < DELAYS_MS.len() => {
                        std::thread::sleep(std::time::Duration::from_millis(DELAYS_MS[attempt]));
                    }
                    Err(_) => return None,
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) if is_transient_fs_error(&e) && attempt < DELAYS_MS.len() => {
                std::thread::sleep(std::time::Duration::from_millis(DELAYS_MS[attempt]));
            }
            Err(_) => return None,
        }
    }
    if saw_empty {
        Some(String::new())
    } else {
        None
    }
}

/// 通过在协作目录创建并删除极小探针文件，测量目标文件在**同一文件系统 / SMB 服务器时钟**下的真实年龄（秒）。
/// 仅用于心跳/选主看似过期或不可读的慢路径，彻底消除跨机墙钟偏差及本机与 NAS 时钟差。
fn fs_file_age_secs(path: &Path) -> Option<u64> {
    let target_mtime = std::fs::metadata(path).ok()?.modified().ok()?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // 检查旧卡也不能把时钟探针散落在工作簿旁。仅在确实需要采样时暂建目录。
    let legacy = dir.file_name().is_none_or(|n| n != SIDECAR_DIR);
    let temporary_dir = legacy && !has_sidecar_dir(path).ok()?;
    if temporary_dir {
        ensure_sidecar_dir(path).ok()?;
    }
    let dir = if legacy { sidecar_dir(path) } else { dir.to_path_buf() };
    let nonce = getrandom::u64().unwrap_or_else(|_| now_ms());
    let probe = dir.join(format!(".~sf-clk-{}-{nonce:016x}.tmp", std::process::id()));
    let probe_mtime = (|| -> std::io::Result<std::time::SystemTime> {
        let mut f = create_new_hidden(&probe)?;
        f.write_all(b"t")?;
        f.flush()?;
        drop(f);
        std::fs::metadata(&probe)?.modified()
    })();
    let _ = remove_file_retry(&probe);
    if temporary_dir {
        prune_empty_dir(path);
    }
    let fs_now = probe_mtime.ok()?;
    Some(
        fs_now
            .duration_since(target_mtime)
            .unwrap_or(std::time::Duration::ZERO)
            .as_secs(),
    )
}

/// 原子回收过期锁文件：先重命名为唯一墓碑名，仅抢占成功的一方删除墓碑并继续创建新文件，
/// 消除 `remove_file` -> `create_new` 的双宿主竞态。
fn claim_stale_file_via_tombstone(path: &Path) -> bool {
    let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
        return false;
    };
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let nonce = new_session_id();
    let tombstone = dir.join(format!("{name}.reclaim-{}-{nonce}", std::process::id()));
    const DELAYS_MS: [u64; 3] = [15, 30, 50];
    for attempt in 0..=DELAYS_MS.len() {
        unhide_before_replace(path);
        match std::fs::rename(path, &tombstone) {
            Ok(()) => {
                let _ = remove_file_retry(&tombstone);
                return true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(e) if is_transient_fs_error(&e) && attempt < DELAYS_MS.len() => {
                std::thread::sleep(std::time::Duration::from_millis(DELAYS_MS[attempt]));
            }
            Err(_) => return false,
        }
    }
    false
}

pub fn write_session_with_hosts(
    file: &Path,
    host: &str,
    hosts: &[String],
    user: &str,
    session: &str,
    started_ms: u64,
    secret: &str,
) -> std::io::Result<()> {
    write_session_full(file, host, hosts, user, session, started_ms, secret, None)
}

/// 写出完整占用卡（含可选的在线成员数 `peers=`，完全向后兼容 v1.95 读取）。
pub fn write_session_full(
    file: &Path,
    host: &str,
    hosts: &[String],
    user: &str,
    session: &str,
    started_ms: u64,
    secret: &str,
    peer_count: Option<u32>,
) -> std::io::Result<()> {
    publish_session_card(
        file, host, hosts, user, session, started_ms, secret, peer_count, DiscoveryWrite::Publish,
        &mut ProbeCache::new(),
    )
}

#[derive(Clone, Copy)]
pub(crate) enum DiscoveryWrite<'a> {
    Publish,
    // The caller probed this card and completed any live-room tiebreak.
    Heartbeat { observed: Option<&'a LockInfo>, won_tiebreak: bool },
}

pub(crate) fn publish_session_card(
    file: &Path,
    host: &str,
    hosts: &[String],
    user: &str,
    session: &str,
    started_ms: u64,
    secret: &str,
    peer_count: Option<u32>,
    intent: DiscoveryWrite<'_>,
    probe_cache: &mut ProbeCache,
) -> std::io::Result<()> {
    let busy = || std::io::Error::from(std::io::ErrorKind::WouldBlock);
    // 不在占用卡守卫内等待 TCP。复用本轮已经实测的旧卡，获取守卫后复核它没有变化。
    if let DiscoveryWrite::Heartbeat {
        observed: Some(card),
        won_tiebreak: false,
    } = intent
    {
        if !is_owned_by_session(card, Some(session))
            && probe_cache.probe_host_for_file(file, card) != HostLiveness::Dead
        {
            return Err(busy());
        }
    }
    let old = read_card(file, true);
    if let Some(info) = &old
        && probe_cache.probe_host_for_file(file, info) != HostLiveness::Dead
    {
        return Err(busy());
    }
    ensure_sidecar_dir(file)?;
    // 另一个工作簿可能在本次建目录和创建守卫之间退出并删掉了空目录；
    // 使用有界重试守卫避免对端瞬时持锁导致本次心跳漏写 `.lock`。
    let _guard = match discovery_guard_retry(file) {
        Err(_) if !has_sidecar_dir(file)? => {
            ensure_sidecar_dir(file)?;
            discovery_guard_retry(file)?
        }
        result => result?,
    };
    let observed = match intent {
        DiscoveryWrite::Publish => None,
        DiscoveryWrite::Heartbeat { observed: expected, won_tiebreak } => {
            if read(file).as_ref() != expected
                || (expected.is_none() && !discovery_absent_or_expired(file))
            {
                return Err(busy());
            }
            expected.filter(|_| won_tiebreak)
        }
    };
    if !absent_or_expired(&legacy_path(file, "elect"))
        || match old {
            Some(info) => read_card(file, true).as_ref() != Some(&info),
            None => !absent_or_expired(&legacy_path(file, "lock")),
        }
    {
        return Err(busy());
    }
    let elect = read_election_with_retry(file);
    if let Some(ref owner) = elect {
        // A deliberate, observed tiebreak may replace the incumbent's card.
        // An old heartbeat which never observed that incumbent may not.
        if !owns_election(owner, session)
            && !observed.is_some_and(|card| election_record_matches_card(owner, card))
        {
            return Err(busy());
        }
    } else if elect_path(file).try_exists()? {
        return Err(busy());
    }
    let p = lock_path(file);
    let fname = sheetcore::path_norm::file_name_lossy_nfc(file)
        .map(|s| sanitize_single_line(&s))
        .unwrap_or_default();
    let mut info = format!(
        "version=2\nfile={}\nhost={}\nuser={}\nmachine={}\npid={}\nbeat={}\n",
        fname,
        sanitize_single_line(host),
        sanitize_single_line(user),
        sanitize_single_line(&machine_name()),
        std::process::id(),
        now_secs()
    );
    if !hosts.is_empty() {
        let clean_hosts: Vec<String> = hosts.iter().map(|h| sanitize_single_line(h)).collect();
        info.push_str(&format!("hosts={}\n", clean_hosts.join(",")));
    }
    let clean_session = sanitize_single_line(session);
    if !clean_session.is_empty() {
        info.push_str(&format!("session={clean_session}\n"));
    }
    if started_ms > 0 {
        info.push_str(&format!("started_ms={started_ms}\n"));
    }
    let clean_secret = sanitize_single_line(secret.trim());
    if !clean_secret.is_empty() {
        info.push_str(&format!("secret={clean_secret}\n"));
    }
    if let Some(n) = peer_count.filter(|&n| n > 0) {
        info.push_str(&format!("peers={n}\n"));
    }
    info.push_str(&format!(
        "proto_gen={}\nmin_proto_gen={}\n",
        sheetcore::sync::PROTOCOL_GEN_CURRENT,
        sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED
    ));
    atomic_write_text(&p, &info)?;
    if observed.is_some() {
        let ep = elect_path(file);
        let body = format_election(session);
        match elect {
            Some(ref owner) if !owns_election(owner, session) => {
                let _ = change_election_if_current(file, Some(owner), || {
                    atomic_write_text(&ep, &body).is_ok()
                });
            }
            None => {
                if let Ok(mut f) = create_new_hidden(&ep) {
                    let ok = f.write_all(body.as_bytes()).and_then(|()| f.flush()).is_ok();
                    drop(f);
                    if !ok {
                        let _ = remove_file_retry(&ep);
                    }
                }
            }
            Some(_) => {}
        }
    }
    Ok(())
}

pub fn remove(file: &Path) {
    if !has_sidecar_dir(file).unwrap_or(false) {
        return;
    }
    let Ok(_guard) = discovery_guard(file) else { return };
    let _ = remove_file_retry(&lock_path(file));
    cleanup_stale_aux_files(file);
}

/// 仅当占用卡确实归属当前宿主会话时才删除，绝不误删其他宿主的活跃占用卡
pub fn remove_for_session(file: &Path, session: &str) {
    if !has_sidecar_dir(file).unwrap_or(false) {
        return;
    }
    let Ok(guard) = discovery_guard_retry(file) else { return };
    if let Some(info) = read_card(file, false)
        && is_owned_by_session(&info, Some(session))
        && remove_file_retry(&lock_path(file)).is_ok()
    {
        cleanup_stale_aux_files(file);
        drop(guard);
        prune_empty_dir(file);
    }
}

/// 宿主优雅退场撤卡：先释放本会话 `.elect`，再撤除本会话 `.lock`（及辅助文件）。
/// 严格按 `session` 令牌隔离，绝不误删同进程其他标签或其他宿主的活跃卡片；
/// 配合「先撤卡 -> 再发 `HostClosing` 并 flush -> `shutdown()`」消除存活成员读到旧卡的竞态窗口。
pub fn withdraw_host_session(file: &Path, session: &str) {
    release_election_for(file, session);
    remove_for_session(file, session);
}

// Called only after parsing the discovery card returned None. A sharing
// violation does not establish that the host disappeared or its lease expired.
fn discovery_absent_or_expired(file: &Path) -> bool {
    match has_sidecar_dir(file) {
        Ok(false) => (),
        Ok(true) if absent_or_expired(&lock_path(file)) => (),
        _ => return false,
    }
    absent_or_expired(&legacy_path(file, "lock"))
}

fn absent_or_expired(card: &Path) -> bool {
    match card.try_exists() {
        Ok(false) => true,
        Ok(true) => std::fs::File::open(card).is_ok()
            && fs_file_age_secs(card).is_some_and(|age| age > STALE_SECS),
        Err(_) => false,
    }
}

pub fn read(file: &Path) -> Option<LockInfo> {
    flush_pending_writes_for_non_worker_read(file);
    read_card(file, false).or_else(|| read_card(file, true))
}

fn card_path(file: &Path, legacy: bool) -> PathBuf {
    if legacy { legacy_path(file, "lock") } else { lock_path(file) }
}

fn read_card(file: &Path, legacy_path: bool) -> Option<LockInfo> {
    if !legacy_path && !has_sidecar_dir(file).ok()? {
        return None;
    }
    let text = read_bounded_text(&card_path(file, legacy_path))?;
    let mut info = LockInfo {
        legacy_path,
        file: String::new(),
        host: String::new(),
        hosts: Vec::new(),
        user: String::new(),
        machine: String::new(),
        pid: 0,
        beat: 0,
        session: String::new(),
        started_ms: 0,
        secret: String::new(),
        peer_count: None,
        protocol_gen: None,
        min_protocol_gen: None,
    };
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        match k.trim() {
            "file" => info.file = v.trim().to_string(),
            "host" => info.host = v.trim().to_string(),
            "hosts" => {
                info.hosts = v
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            "user" => info.user = v.trim().to_string(),
            "machine" => info.machine = v.trim().to_string(),
            "pid" => info.pid = v.trim().parse().unwrap_or(0),
            "beat" => info.beat = v.trim().parse().unwrap_or(0),
            "session" => {
                let s = v.trim();
                if !s.is_empty() {
                    if !is_valid_session_id(s) {
                        return None;
                    }
                    info.session = s.to_string();
                }
            }
            "started_ms" => info.started_ms = v.trim().parse().unwrap_or(0),
            "secret" => info.secret = v.trim().to_string(),
            "peers" => {
                if let Ok(n) = v.trim().parse::<u32>() {
                    if n > 0 {
                        info.peer_count = Some(n);
                    }
                }
            }
            "proto_gen" => {
                if let Ok(g) = v.trim().parse::<u16>() {
                    if g > 0 {
                        info.protocol_gen = Some(g);
                    }
                }
            }
            "min_proto_gen" => {
                if let Ok(g) = v.trim().parse::<u16>() {
                    if g > 0 {
                        info.min_protocol_gen = Some(g);
                    }
                }
            }
            _ => {}
        }
    }
    if info.host.is_empty() {
        return None;
    }
    if info.hosts.is_empty() {
        info.hosts.push(info.host.clone());
    }
    Some(info)
}

/// 只在本来就需要探活的协作路径判定两处卡片的优先级。普通 UI 读取不发 TCP。
pub(crate) fn read_for_coordination(file: &Path, cache: &mut ProbeCache) -> Option<LockInfo> {
    flush_pending_writes_for_non_worker_read(file);
    let current = read_card(file, false);
    if let Some(old) = read_card(file, true)
        && (current.is_none() || cache.probe_host_for_file(file, &old) != HostLiveness::Dead)
    {
        return Some(old);
    }
    current
}

/// 旧版只认识原目录。只读探测旧位置，绝不覆盖、移动或撤除旧客户端的卡片。
/// 看见旧版正在选主、卡片暂不可读或主机尚未确认退出时，禁止独立建房。
fn legacy_allows_hosting(file: &Path, cache: &mut ProbeCache) -> bool {
    if !absent_or_expired(&legacy_path(file, "elect")) {
        return false;
    }
    match read_card(file, true) {
        Some(old) => cache.probe_host_for_file(file, &old) == HostLiveness::Dead,
        None => absent_or_expired(&legacy_path(file, "lock")),
    }
}

const SAVE_HOST_BUSY_MSG: &str =
    "无法确认工作簿的协作状态，已阻止覆盖原文件，请稍后重试或另存为副本";

fn classify_save_host_io_err(err: &std::io::Error) -> String {
    let raw = err.raw_os_error();
    if err.kind() == std::io::ErrorKind::PermissionDenied || raw == Some(5) {
        return "没有共享目录访问权限，已阻止保存，请检查权限或另存为副本".to_owned();
    }
    if err.kind() == std::io::ErrorKind::NotFound
        || matches!(raw, Some(2 | 3 | 53 | 64 | 67 | 1231))
    {
        return "无法访问共享盘路径（网络断开或目录不可用），已阻止保存，请检查网络连接或另存为副本"
            .to_owned();
    }
    SAVE_HOST_BUSY_MSG.to_owned()
}

fn check_absent_or_expired_for_save(card: &Path) -> Result<(), String> {
    match card.try_exists() {
        Ok(false) => Ok(()),
        Ok(true) => {
            if std::fs::File::open(card).is_ok()
                && fs_file_age_secs(card).is_some_and(|age| age > STALE_SECS)
            {
                Ok(())
            } else {
                Err(SAVE_HOST_BUSY_MSG.to_owned())
            }
        }
        Err(e) => Err(classify_save_host_io_err(&e)),
    }
}

/// 保存前必须同时核对两处。自己的卡片不能掩盖另一处的活跃宿主，且现代 `.~CELLAN/*.elect` 选主窗口同样受保护。
pub(crate) fn foreign_save_host(
    file: &Path,
    my_session: Option<&str>,
) -> Result<Option<LockInfo>, String> {
    flush_pending_writes_for_non_worker_read(file);
    if let Some(parent) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Err(e) = std::fs::metadata(parent) {
            let is_not_found = e.kind() == std::io::ErrorKind::NotFound
                || matches!(e.raw_os_error(), Some(2 | 3));
            let is_missing_drive_root = extract_drive_letter_for_remote_check(file).is_some_and(
                |drive| {
                    let root = format!("{}:\\", drive as char);
                    std::fs::metadata(&root).is_err()
                },
            );
            if !is_not_found || is_remote_network_share(file) || is_missing_drive_root {
                return Err(classify_save_host_io_err(&e));
            }
        }
    }
    let current_dir = has_sidecar_dir(file).map_err(|e| classify_save_host_io_err(&e))?;
    for legacy in [true, false] {
        if !legacy && !current_dir {
            continue;
        }
        if let Some(info) = read_card(file, legacy) {
            if !is_owned_by_session(&info, my_session)
                && probe_host_for_save_check(file, &info) != HostLiveness::Dead
            {
                return Ok(Some(info));
            }
        } else {
            check_absent_or_expired_for_save(&card_path(file, legacy))?;
        }
    }
    check_absent_or_expired_for_save(&legacy_path(file, "elect"))?;
    if current_dir {
        let ep = elect_path(file);
        match ep.try_exists() {
            Ok(false) => {}
            Ok(true) => {
                let my_sess = my_session.unwrap_or("");
                let owned = read_election_with_retry(file)
                    .is_some_and(|record| owns_election(&record, my_sess));
                if !owned {
                    let mut probe_cache = ProbeCache::new();
                    if !election_is_stale_inner(file, my_session, &mut probe_cache)
                        && ep.try_exists().map_err(|e| classify_save_host_io_err(&e))?
                    {
                        return Err(SAVE_HOST_BUSY_MSG.to_owned());
                    }
                }
            }
            Err(e) => return Err(classify_save_host_io_err(&e)),
        }
    }
    Ok(None)
}

/// 允许的未来墙钟偏差上限（秒），与 `read_join_blocked_hint` 保持一致；
/// 超出上界的未来心跳不得单凭墙钟判新鲜，须交由 TCP 房间身份探活或同文件系统时钟裁定。
pub const MAX_FUTURE_SKEW_SECS: u64 = 10;

/// 心跳还新鲜吗（对方是不是还活着）
pub fn is_fresh(info: &LockInfo) -> bool {
    let now = now_secs();
    info.beat > 0
        && now.saturating_sub(info.beat) <= STALE_SECS
        && info.beat <= now.saturating_add(MAX_FUTURE_SKEW_SECS)
}

/// 这张卡是不是当前进程写的（兼容未带 session 的旧卡片）
pub fn is_mine(info: &LockInfo) -> bool {
    info.machine == machine_name() && info.pid == std::process::id()
}

/// 按宿主会话令牌精确判定卡片归属（严格隔离同进程多标签）：
/// - 调用方提供非空 `my_session` 时，仅当卡片 `info.session == ms` 才视为己有（同 PID 的其他标签或无 `session` 旧卡均不误判）；
/// - 调用方未提供 `my_session`（`None` 或空串）时，仅兼容匹配同进程写下的无 `session` 旧卡。
pub fn is_owned_by_session(info: &LockInfo, my_session: Option<&str>) -> bool {
    if info.legacy_path {
        return false;
    }
    match my_session.filter(|s| !s.is_empty()) {
        Some(ms) => !info.session.is_empty() && info.session == ms,
        None => info.session.is_empty() && is_mine(info),
    }
}

/// `card` 非空时还要核对应答者的房间身份。确认是另一间房则按“此地址找不到主持人”处理。
fn probe_single_sock(
    sock: &std::net::SocketAddr,
    card: Option<&room_identity::CardIdentity>,
) -> Result<(), std::io::ErrorKind> {
    let timeout = if sock.ip().is_loopback() {
        std::time::Duration::from_millis(200)
    } else {
        // 兼容冷 ARP / 办公 Wi-Fi 首次建连延迟；配合多网卡并行 channel 首通即返回，正常局域网 1-5ms 即返回
        std::time::Duration::from_millis(1200)
    };
    // 测试用 10.255.255.0/24 表示“无人应答”。本机 VPN 会代答任意外网地址，因此测试里直接等满超时，不走真实网络。
    #[cfg(test)]
    if matches!(sock.ip(), std::net::IpAddr::V4(v4) if v4.octets()[..3] == [10, 255, 255]) {
        std::thread::sleep(timeout);
        return Err(std::io::ErrorKind::TimedOut);
    }
    match std::net::TcpStream::connect_timeout(sock, timeout) {
        Ok(stream) => match card {
            Some(card) if !card.may_answer(&stream) => Err(std::io::ErrorKind::NotFound),
            _ => Ok(()),
        },
        Err(e) => {
            if sock.ip().is_loopback() {
                // 本机回环接口不存在路由器丢包；200ms 未应答即代表无监听进程（规避 Windows 回环 2s SYN 重试停顿）
                Err(std::io::ErrorKind::ConnectionRefused)
            } else {
                Err(e.kind())
            }
        }
    }
}

fn parse_probe_sock(part: &str) -> Option<std::net::SocketAddr> {
    let p = part.trim();
    if p.is_empty() {
        return None;
    }
    if let Ok(sock) = p.parse::<std::net::SocketAddr>() {
        return (sock.port() > 0).then_some(sock);
    }
    if let Some((host, port)) = p.rsplit_once(':') {
        if host.eq_ignore_ascii_case("localhost") {
            if let Ok(port_num) = port.parse::<u16>() {
                if port_num > 0 {
                    return Some(std::net::SocketAddr::from(([127, 0, 0, 1], port_num)));
                }
            }
        }
    }
    None
}

enum ParallelProbeOutcome {
    Reachable,
    Refused,
    TimedOutOrOther,
    NoAddrs,
}

/// 并行探测多个候选地址：
/// - 任一地址连通即立刻返回 `Reachable`（不等待其他死虚拟网卡超时）；
/// - 只有卡片原主地址明确拒绝并且其余地址均不可达才立即判为 Refused。
fn probe_socks_parallel(
    primary: Option<std::net::SocketAddr>,
    socks: Vec<std::net::SocketAddr>,
    card: Option<room_identity::CardIdentity>,
) -> ParallelProbeOutcome {
    let mut uniq = Vec::with_capacity(socks.len().min(8));
    for s in socks {
        if !uniq.contains(&s) {
            uniq.push(s);
            if uniq.len() >= 8 {
                break;
            }
        }
    }
    if uniq.is_empty() {
        return ParallelProbeOutcome::NoAddrs;
    }
    if uniq.len() == 1 {
        return match probe_single_sock(&uniq[0], card.as_ref()) {
            Ok(()) => ParallelProbeOutcome::Reachable,
            Err(std::io::ErrorKind::ConnectionRefused) if primary == Some(uniq[0]) => ParallelProbeOutcome::Refused,
            Err(_) => ParallelProbeOutcome::TimedOutOrOther,
        };
    }
    let total = uniq.len();
    let (tx, rx) = std::sync::mpsc::channel();
    for sock in uniq {
        let tx = tx.clone();
        let card = card.clone();
        crate::bg_gate::spawn_named("cellan-session-lock", move || {
            let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
            let _ = tx.send((Some(sock) == primary, probe_single_sock(&sock, card.as_ref())));
        });
    }
    drop(tx);
    combine_host_outcomes(rx.into_iter().take(total))
}

fn combine_host_outcomes(
    outcomes: impl IntoIterator<Item = (bool, Result<(), std::io::ErrorKind>)>,
) -> ParallelProbeOutcome {
    let mut primary_refused = false;
    for (primary, outcome) in outcomes {
        match outcome {
            Ok(()) => return ParallelProbeOutcome::Reachable,
            Err(std::io::ErrorKind::ConnectionRefused) if primary => primary_refused = true,
            Err(_) => {}
        }
    }
    if primary_refused {
        ParallelProbeOutcome::Refused
    } else {
        ParallelProbeOutcome::TimedOutOrOther
    }
}

fn collect_probe_socks<'a>(addrs: impl IntoIterator<Item = &'a str>) -> Vec<std::net::SocketAddr> {
    let all: Vec<std::net::SocketAddr> = addrs.into_iter().filter_map(parse_probe_sock).collect();
    // 若同时存在真实局域网/回环候选地址，剔除 198.18.0.0/15 代理 TUN 虚地址，
    // 防止本机同样开启代理 TUN 时由本地 TUN 虚握成功造成“死宿主误判 Reachable”！
    let has_non_tun = all.iter().any(|s| match s.ip() {
        std::net::IpAddr::V4(v4) => !is_tun_ipv4(&v4),
        std::net::IpAddr::V6(_) => true,
    });
    if has_non_tun {
        all.into_iter()
            .filter(|s| match s.ip() {
                std::net::IpAddr::V4(v4) => !is_tun_ipv4(&v4),
                std::net::IpAddr::V6(_) => true,
            })
            .collect()
    } else {
        all
    }
}

fn collect_probe_socks_for_lock(info: &LockInfo) -> Vec<std::net::SocketAddr> {
    let cands = info.candidate_addrs();
    let socks = collect_probe_socks(cands.iter().map(String::as_str));
    // 探测远端机器时，若候选列表中混有与本机完全相同的非回环虚拟网关 IP（例如双方均装了 VirtualBox 192.168.56.1
    // 或 VMware 192.168.80.1），且存在其他候选地址，则剔除撞车地址，防止误探本机端口产生假 Reachable 或假 RST。
    if socks.len() > 1
        && !info.machine.is_empty()
        && !info.machine.eq_ignore_ascii_case(&machine_name())
    {
        let local_ips: Vec<std::net::IpAddr> = local_lan_ips()
            .into_iter()
            .filter_map(|s| s.parse::<std::net::IpAddr>().ok())
            .filter(|ip| !ip.is_loopback())
            .collect();
        if !local_ips.is_empty() {
            let filtered: Vec<std::net::SocketAddr> = socks
                .iter()
                .copied()
                .filter(|s| s.ip().is_loopback() || !local_ips.contains(&s.ip()))
                .collect();
            if !filtered.is_empty() {
                return filtered;
            }
        }
    }
    socks
}

pub fn probe_addr(addr: &str) -> bool {
    let socks = collect_probe_socks(addr.split(','));
    matches!(probe_socks_parallel(socks.first().copied(), socks, None), ParallelProbeOutcome::Reachable)
}

/// 探测卡上的主持人。端口可能已被后来的房间重用，所以排除本进程自己的其他房间，
/// 并始终携带 `CardIdentity` 核对应答者的房间身份（`room_tag`），杜绝正向时钟偏差或刚崩溃后的端口复用误判存活。
fn probe_card_host(info: &LockInfo) -> ParallelProbeOutcome {
    let all = collect_probe_socks_for_lock(info);
    let had_addrs = !all.is_empty();
    let socks: Vec<_> =
        all.into_iter().filter(|s| !room_identity::held_by_another_own_room(s, info)).collect();
    if had_addrs && socks.is_empty() {
        // 本机的旧进程不可能再占着这些端口。其他机器的卡仍由心跳新鲜度决定。
        return if info.machine.eq_ignore_ascii_case(&machine_name()) {
            ParallelProbeOutcome::Refused
        } else {
            ParallelProbeOutcome::NoAddrs
        };
    }
    let card = Some(room_identity::CardIdentity::of(info));
    probe_socks_parallel(parse_probe_sock(info.host.trim()), socks, card)
}

/// 综合多网卡并行 TCP 探活与心跳判断占用卡对应宿主是否仍在线：
/// - 任一候选地址可达 → 立刻返回 `Reachable`（不受墙钟偏差影响，也不等待其他虚拟网卡超时）；
/// - 无候选地址可达且原主地址明确拒绝连接 → 立即判 Dead；
/// - 全部端口超时无 RST（可能跨网段/防火墙）→ 心跳仍新鲜则判 `UnreachableButFresh`，否则 `Dead`。
pub fn probe_host(info: &LockInfo) -> HostLiveness {
    match probe_card_host(info) {
        ParallelProbeOutcome::Reachable => HostLiveness::Reachable,
        ParallelProbeOutcome::Refused => HostLiveness::Dead,
        ParallelProbeOutcome::TimedOutOrOther | ParallelProbeOutcome::NoAddrs => {
            if is_fresh(info) {
                HostLiveness::UnreachableButFresh
            } else {
                HostLiveness::Dead
            }
        }
    }
}

/// 结合目标文件路径的宿主探活：在 TCP 超时分支优先使用同文件系统时钟判断 `.lock` 真实新鲜度，
/// 避免防火墙拦截 + 跨机墙钟偏差导致误判活跃宿主为死亡。
pub fn probe_host_for_file(file: &Path, info: &LockInfo) -> HostLiveness {
    match probe_card_host(info) {
        ParallelProbeOutcome::Reachable => HostLiveness::Reachable,
        ParallelProbeOutcome::Refused => HostLiveness::Dead,
        ParallelProbeOutcome::TimedOutOrOther | ParallelProbeOutcome::NoAddrs => {
            let fresh = match fs_file_age_secs(&card_path(file, info.legacy_path)) {
                Some(age) => age <= STALE_SECS,
                None => is_fresh(info),
            };
            if fresh {
                HostLiveness::UnreachableButFresh
            } else {
                HostLiveness::Dead
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static SAVE_CHECK_PROBE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SAVE_CHECK_FS_AGE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_save_check_probe_calls_for_test() {
    SAVE_CHECK_PROBE_CALLS.with(|c| c.set(0));
    SAVE_CHECK_FS_AGE_CALLS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn save_check_probe_calls_for_test() -> usize {
    SAVE_CHECK_PROBE_CALLS.with(|c| c.get())
}

#[cfg(test)]
pub(crate) fn save_check_fs_age_calls_for_test() -> usize {
    SAVE_CHECK_FS_AGE_CALLS.with(|c| c.get())
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct DeadSaveProbeKey {
    lock_key: String,
    session: String,
    join_spec: String,
    beat: u64,
    pid: u32,
    mtime_ns: u128,
}

fn dead_save_probe_cache(
) -> &'static std::sync::Mutex<std::collections::HashMap<DeadSaveProbeKey, std::time::Instant>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<DeadSaveProbeKey, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn lock_file_mtime_ns(card: &Path) -> u128 {
    std::fs::metadata(card)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn lock_card_is_stale_for_dead_cache(card: &Path, info: &LockInfo) -> bool {
    if is_fresh(info) {
        return false;
    }
    #[cfg(test)]
    SAVE_CHECK_FS_AGE_CALLS.with(|c| c.set(c.get().saturating_add(1)));
    // Fail closed (M10): cache `Dead` ONLY when filesystem-clock staleness is affirmatively
    // verified (`Some(age) && age > STALE_SECS`); a failed probe (`None`) must never cache `Dead`.
    fs_file_age_secs(card).is_some_and(|age| age > STALE_SECS)
}

/// 保存前外主探活：对已确认失效且心跳已过期的同一份僵尸 `.lock` 卡片（精确匹配路径、会话、
/// 地址集、心跳、PID 与文件修改时间）在 15 秒内复用 `Dead` 结论，避免每次自动保存重复承受
/// 1.2 秒 TCP SYN 超时或重复写 `.~sf-clk-*.tmp` 探针文件；只要外部宿主接管、续期或改写
/// `.lock`（任意键变化）立即缓存未命中并实测探活，绝不缓存活跃结果，100% 保持 M10 外部
/// 接管阻断安全性。
pub(crate) fn probe_host_for_save_check(file: &Path, info: &LockInfo) -> HostLiveness {
    const DEAD_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(15);
    const DEAD_CACHE_MAX_ENTRIES: usize = 64;
    let card = card_path(file, info.legacy_path);
    let mtime_ns = lock_file_mtime_ns(&card);
    // Pure read-only lookup key (zero temp-file writes on cache hit or clock-skewed live host).
    let cache_key = (mtime_ns != 0 && !is_fresh(info)).then(|| DeadSaveProbeKey {
        lock_key: pending_write_key_for_lock_path(&card),
        session: info.session.clone(),
        join_spec: info.join_spec(),
        beat: info.beat,
        pid: info.pid,
        mtime_ns,
    });
    if let Some(ref key) = cache_key
        && let Ok(cache) = dead_save_probe_cache().lock()
        && let Some(cached_at) = cache.get(key)
        && cached_at.elapsed() < DEAD_CACHE_TTL
    {
        return HostLiveness::Dead;
    }
    #[cfg(test)]
    SAVE_CHECK_PROBE_CALLS.with(|c| c.set(c.get().saturating_add(1)));
    let liveness = probe_host_for_file(file, info);
    // Only run the filesystem-clock staleness check on cache miss AFTER `probe_host_for_file`
    // confirms `Dead`; an unchanged card that was affirmatively stale stays stale.
    if liveness == HostLiveness::Dead
        && let Some(key) = cache_key
        && lock_card_is_stale_for_dead_cache(&card, info)
        && let Ok(mut cache) = dead_save_probe_cache().lock()
    {
        let now = std::time::Instant::now();
        cache.retain(|_, ts| now.saturating_duration_since(*ts) < DEAD_CACHE_TTL);
        if cache.len() >= DEAD_CACHE_MAX_ENTRIES {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, ts)| *ts)
                .map(|(k, _)| k.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(key, now);
    }
    liveness
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ProbeCacheKey {
    legacy_path: bool,
    session: String,
    join_spec: String,
    beat: u64,
    pid: u32,
}

impl ProbeCacheKey {
    fn from_lock(info: &LockInfo) -> Self {
        Self {
            legacy_path: info.legacy_path,
            session: info.session.clone(),
            join_spec: info.join_spec(),
            beat: info.beat,
            pid: info.pid,
        }
    }
}

/// 单次启动/接任/自动发现尝试内的探活结果缓存，以 `(session, join_spec, beat, pid)` 为键：
/// - 消除同一轮次内 pre-check -> `claim_election_takeover` -> post-check 对同一过期/受阻占用卡的重复 1.2s TCP 超时；
/// - 只要磁盘占用卡切换为新会话、新地址集或续期心跳，立即缓存未命中并重新实测探活，100% 保持双宿主防脑裂语义。
#[derive(Clone, Debug, Default)]
pub struct ProbeCache {
    entries: std::collections::HashMap<ProbeCacheKey, HostLiveness>,
    #[cfg(test)]
    probe_calls: usize,
}

impl ProbeCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// 旧版卡片可能在崩溃后留下。避免本机重用其中的端口，让旧卡的 TCP 探活误连自己。
    pub(crate) fn legacy_ports(&self) -> Vec<u16> {
        let mut ports = Vec::new();
        for key in self.entries.keys().filter(|k| k.legacy_path) {
            for addr in key.join_spec.split(',').filter_map(parse_probe_sock) {
                if !ports.contains(&addr.port()) {
                    ports.push(addr.port());
                }
            }
        }
        ports
    }

    pub fn probe_host_for_file(&mut self, file: &Path, info: &LockInfo) -> HostLiveness {
        let key = ProbeCacheKey::from_lock(info);
        if let Some(&cached) = self.entries.get(&key) {
            return cached;
        }
        #[cfg(test)]
        {
            self.probe_calls += 1;
        }
        let liveness = probe_host_for_file(file, info);
        self.entries.insert(key, liveness);
        liveness
    }

    #[cfg(test)]
    pub fn probe_calls(&self) -> usize {
        self.probe_calls
    }
}

#[cfg(any(windows, test))]
#[repr(C)]
struct WinSockAddrIn {
    sin_family: u16,
    sin_port: u16,
    sin_addr: [u8; 4],
    sin_zero: [u8; 8],
}

#[cfg(any(windows, test))]
#[repr(C)]
struct WinSocketAddress {
    lp_sockaddr: *const WinSockAddrIn,
    i_sockaddr_length: i32,
}

#[cfg(any(windows, test))]
#[repr(C)]
struct WinSocketAddressList {
    i_address_count: i32,
    address: [WinSocketAddress; 1],
}

/// 纯指针边界安全解析 `SIO_ADDRESS_LIST_QUERY` 输出缓冲：
/// 不构造覆盖 1 元素数组的 `&WinSocketAddressList` 或超界 `from_raw_parts`，
/// 全程基于 `buf.as_ptr()` + `offset_of!` 计算指针，校验 `bytes_ret`、有符号 `i_sockaddr_length`
/// 与 `lp_sockaddr` 位于 `buf[..bytes_ret]` 内后用 `ptr::read_unaligned` 读取。
#[cfg(any(windows, test))]
fn parse_winsock_address_list(buf: &[u64], bytes_ret: usize) -> Vec<std::net::Ipv4Addr> {
    const AF_INET: u16 = 2;
    let buf_bytes = buf.len().saturating_mul(core::mem::size_of::<u64>());
    if bytes_ret > buf_bytes {
        return Vec::new();
    }
    let count_offset = core::mem::offset_of!(WinSocketAddressList, i_address_count);
    let addr_offset = core::mem::offset_of!(WinSocketAddressList, address);
    if bytes_ret < addr_offset || bytes_ret < count_offset + core::mem::size_of::<i32>() {
        return Vec::new();
    }
    let base = buf.as_ptr() as *const u8;
    let base_addr = base as usize;
    let Some(end_addr) = base_addr.checked_add(bytes_ret) else {
        return Vec::new();
    };
    // SAFETY: `bytes_ret <= buf_bytes` and `count_offset + size_of::<i32>() <= bytes_ret`.
    let raw_count = unsafe { core::ptr::read_unaligned(base.add(count_offset) as *const i32) };
    if raw_count <= 0 {
        return Vec::new();
    }
    let item_size = core::mem::size_of::<WinSocketAddress>();
    let max_items = (bytes_ret - addr_offset) / item_size;
    let count = (raw_count as usize).min(64).min(max_items);
    let sa_min_len = core::mem::size_of::<WinSockAddrIn>();

    let mut out = Vec::new();
    for idx in 0..count {
        let item_off = addr_offset + idx * item_size;
        // SAFETY: `item_off + item_size <= bytes_ret <= buf_bytes`, derived from `base` (full `buf` provenance).
        let item = unsafe {
            core::ptr::read_unaligned(base.add(item_off) as *const WinSocketAddress)
        };
        if item.lp_sockaddr.is_null() || item.i_sockaddr_length < sa_min_len as i32 {
            continue;
        }
        let sa_len = item.i_sockaddr_length as usize;
        let sa_addr = item.lp_sockaddr as usize;
        let Some(sa_end) = sa_addr.checked_add(sa_len) else {
            continue;
        };
        if sa_addr < base_addr || sa_end > end_addr {
            continue;
        }
        let sa_off = sa_addr - base_addr;
        // SAFETY: `sa_off + sa_min_len <= sa_off + sa_len <= bytes_ret <= buf_bytes`.
        let sa = unsafe { core::ptr::read_unaligned(base.add(sa_off) as *const WinSockAddrIn) };
        if sa.sin_family == AF_INET {
            let ip = std::net::Ipv4Addr::from(sa.sin_addr);
            if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() {
                out.push(ip);
            }
        }
    }
    out
}

#[cfg(windows)]
fn winsock_local_ipv4s() -> Vec<std::net::Ipv4Addr> {
    use std::os::windows::io::AsRawSocket;
    const SIO_ADDRESS_LIST_QUERY: u32 = 0x4800_0016;
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAIoctl(
            s: usize,
            dw_io_control_code: u32,
            lpv_in_buffer: *const core::ffi::c_void,
            cb_in_buffer: u32,
            lpv_out_buffer: *mut core::ffi::c_void,
            cb_out_buffer: u32,
            lpcb_bytes_returned: *mut u32,
            lp_overlapped: *mut core::ffi::c_void,
            lp_completion_routine: *const core::ffi::c_void,
        ) -> i32;
    }
    let Ok(udp) = std::net::UdpSocket::bind("0.0.0.0:0") else {
        return Vec::new();
    };
    let mut buf = vec![0u64; 512];
    let mut bytes_ret = 0u32;
    let rc = unsafe {
        WSAIoctl(
            udp.as_raw_socket() as usize,
            SIO_ADDRESS_LIST_QUERY,
            core::ptr::null(),
            0,
            buf.as_mut_ptr() as *mut core::ffi::c_void,
            (buf.len() * 8) as u32,
            &mut bytes_ret,
            core::ptr::null_mut(),
            core::ptr::null(),
        )
    };
    if rc != 0 {
        return Vec::new();
    }
    parse_winsock_address_list(&buf, bytes_ret as usize)
}

fn is_tun_ipv4(v4: &std::net::Ipv4Addr) -> bool {
    let oct = v4.octets();
    // 198.18.0.0/15：Clash / Mihomo / 代理 TUN 虚拟网段（不可被局域网其他机器直连）
    oct[0] == 198 && (oct[1] == 18 || oct[1] == 19)
}

fn is_overlay_ipv4(v4: &std::net::Ipv4Addr) -> bool {
    let oct = v4.octets();
    // 100.64.0.0/10：CGNAT / Tailscale / ZeroTier 等叠加网段
    oct[0] == 100 && (64..=127).contains(&oct[1])
}

fn is_likely_virtual_host_only_ipv4(v4: &std::net::Ipv4Addr) -> bool {
    let oct = v4.octets();
    // VirtualBox Host-Only 默认网段 192.168.56.x，或常见 VMware/WSL/Hyper-V 仅主机虚拟网关 *.1
    (oct[0] == 192 && oct[1] == 168 && oct[2] == 56)
        || (oct[3] == 1
            && ((oct[0] == 192 && oct[1] == 168)
                || (oct[0] == 172 && (16..=31).contains(&oct[1]))))
}

fn ipv4_priority(v4: &std::net::Ipv4Addr) -> u8 {
    let oct = v4.octets();
    if oct[0] == 198 && (oct[1] == 18 || oct[1] == 19) {
        return 6; // 代理 TUN 虚拟网段排最后
    }
    if oct[0] == 100 && (64..=127).contains(&oct[1]) {
        return 5; // CGNAT / Tailscale 叠加网段
    }
    if oct[0] == 192 && oct[1] == 168 {
        if oct[2] == 56 {
            return 3; // VirtualBox Host-Only 常见默认段，排在真实局域网后面
        }
        return 0;
    }
    if oct[0] == 10 {
        return 1;
    }
    if oct[0] == 172 && (16..=31).contains(&oct[1]) {
        return 2; // 兼容企业 172 段，同时排在 192.168/10 之后以降低 WSL/Hyper-V 误选概率
    }
    4
}

/// 候选局域网 IPv4 排序：
/// 1. 优先保留操作系统真实默认路由网卡（`routed`），防止 VMware/VirtualBox/WSL 虚拟网卡（如 `192.168.x.1`）抢占企业 `10.x`/`172.x` 主局域网地址；
/// 2. 代理 TUN（`198.18.0.0/15`）与叠加网（`100.64.0.0/10`）统一后置；
/// 3. 未参与默认路由的其余网卡附在后面供对端并行探活兜底，其中虚拟网关 `*.1` 与 `192.168.56.*` 靠后。
fn sort_candidate_ipv4s(
    routed: Vec<std::net::Ipv4Addr>,
    extra: Vec<std::net::Ipv4Addr>,
) -> Vec<std::net::Ipv4Addr> {
    let mut tagged: Vec<(std::net::Ipv4Addr, bool)> = Vec::new();
    for ip in routed {
        if !tagged.iter().any(|(x, _)| *x == ip) {
            tagged.push((ip, true));
        }
    }
    for ip in extra {
        if !tagged.iter().any(|(x, _)| *x == ip) {
            tagged.push((ip, false));
        }
    }
    tagged.sort_by_key(|(ip, is_routed)| {
        let tier = if is_tun_ipv4(ip) {
            3u8
        } else if is_overlay_ipv4(ip) {
            2u8
        } else {
            0u8
        };
        (
            tier,
            if *is_routed { 0u8 } else { 1u8 },
            if !*is_routed && is_likely_virtual_host_only_ipv4(ip) {
                1u8
            } else {
                0u8
            },
            ipv4_priority(ip),
        )
    });
    tagged.into_iter().map(|(ip, _)| ip).collect()
}

/// 枚举本机全部可用于局域网连接的 IPv4 地址（首选路由物理网段排第一，附带其余活动网卡供对端并行寻址；结果缓存 15 秒）
pub fn local_lan_ips() -> Vec<String> {
    if let Ok(v) = std::env::var("SC_HOST_ADDR") {
        let v = v.trim();
        if !v.is_empty() {
            let ip = v.split(':').next().unwrap_or(v).to_string();
            return vec![ip];
        }
    }
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<Option<(std::time::Instant, Vec<String>)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((at, cached)) = guard.as_ref() {
            if at.elapsed().as_secs() < 15 && !cached.is_empty() {
                return cached.clone();
            }
        }
    }
    use std::net::{IpAddr, Ipv4Addr, UdpSocket};
    let mut routed: Vec<Ipv4Addr> = Vec::new();
    for target in [
        "192.168.1.1:80",
        "192.168.0.1:80",
        "192.168.31.1:80",
        "10.0.0.1:80",
        "172.16.0.1:80",
        "223.5.5.5:80",
        "8.8.8.8:80",
    ] {
        if let Ok(s) = UdpSocket::bind("0.0.0.0:0") {
            if s.connect(target).is_ok() {
                if let Ok(a) = s.local_addr() {
                    if let IpAddr::V4(v4) = a.ip() {
                        if !v4.is_loopback()
                            && !v4.is_unspecified()
                            && !v4.is_link_local()
                            && !routed.contains(&v4)
                        {
                            routed.push(v4);
                        }
                    }
                }
            }
        }
    }
    #[cfg(windows)]
    let extra = winsock_local_ipv4s();
    #[cfg(not(windows))]
    let extra: Vec<Ipv4Addr> = Vec::new();
    let mut ordered = sort_candidate_ipv4s(routed, extra);
    // 若存在真实局域网/叠加网地址，不将 198.18.0.0/15 代理 TUN 虚地址写入占用卡，防止对端开启同类代理时误连自身 TUN
    if ordered.iter().any(|ip| !is_tun_ipv4(ip)) {
        ordered.retain(|ip| !is_tun_ipv4(ip));
    }
    let res: Vec<String> = if ordered.is_empty() {
        vec!["127.0.0.1".into()]
    } else {
        ordered.into_iter().map(|ip| ip.to_string()).collect()
    };
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((std::time::Instant::now(), res.clone()));
    }
    res
}

/// 双宿主同时存活时的确定性主从裁决：建房时间更早（相同则按 `session` 字典序更小）的宿主胜出。
pub fn wins_tiebreak(my_started_ms: u64, my_session: &str, other: &LockInfo) -> bool {
    let a = (if my_started_ms == 0 { u64::MAX } else { my_started_ms }, my_session);
    let b = (
        if other.started_ms == 0 { u64::MAX } else { other.started_ms },
        other.session.as_str(),
    );
    a < b
}

/// 双宿主冲突裁决（在线成员数优先，同时与旧版 v1.95 保持严格反对称）：
/// - 仅当双方均提供有效 `peer_count`（`Some(n)` 且 `n > 0`）且人数不等时，人数更多的一方胜出；
/// - 任一方缺失人数（如 v1.95 旧版卡片）或双方人数相等时，严格回退至 `wins_tiebreak`，确保双方结果必然互补、绝不死锁。
pub fn wins_tiebreak_with_peers(
    my_started_ms: u64,
    my_session: &str,
    my_peer_count: Option<u32>,
    other: &LockInfo,
) -> bool {
    // 旧版无法看到新目录中的占用卡，不能期望它主动让位。
    if other.legacy_path {
        return false;
    }
    let mine = my_peer_count.filter(|&n| n > 0);
    let theirs = other.peer_count.filter(|&n| n > 0);
    if let (Some(m), Some(o)) = (mine, theirs) {
        if m != o {
            return m > o;
        }
    }
    wins_tiebreak(my_started_ms, my_session, other)
}

/// 选主文件：谁先创建成功谁当宿主，避免两个人同时打开或同时接任时开出两个房间
pub fn elect_path(file: &Path) -> PathBuf {
    sidecar_path(file, "elect")
}

fn format_election(session: &str) -> String {
    let mut s = format!(
        "machine={}\npid={}\nbeat={}\n",
        sanitize_single_line(&machine_name()),
        std::process::id(),
        now_secs()
    );
    let clean = sanitize_single_line(session);
    if !clean.is_empty() {
        s.push_str(&format!("session={clean}\n"));
    }
    s
}

type ElectionRecord = (String, String, u32, u64);

fn read_election(file: &Path) -> Option<ElectionRecord> {
    if !has_sidecar_dir(file).ok()? {
        return None;
    }
    let text = read_bounded_text(&elect_path(file))?;
    let mut session = String::new();
    let mut machine = String::new();
    let mut pid = 0u32;
    let mut beat = 0u64;
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        match k.trim() {
            "session" => {
                let s = v.trim();
                if !s.is_empty() {
                    if !is_valid_session_id(s) {
                        return None;
                    }
                    session = s.to_string();
                }
            }
            "machine" => machine = v.trim().to_string(),
            "pid" => pid = v.trim().parse().unwrap_or(0),
            "beat" => beat = v.trim().parse().unwrap_or(0),
            _ => {}
        }
    }
    Some((session, machine, pid, beat))
}

/// 带短暂重试的 `.elect` 读取：规避对端刚 `create_new_hidden` 尚未写完正文（`beat == 0`）或 SMB 瞬时共享冲突窗口。
fn read_election_with_retry(file: &Path) -> Option<ElectionRecord> {
    const DELAYS_MS: [u64; 3] = [20, 30, 40];
    let p = elect_path(file);
    let mut last = None;
    for attempt in 0..=DELAYS_MS.len() {
        if let Some(parsed) = read_election(file) {
            if parsed.3 > 0 {
                return Some(parsed);
            }
            last = Some(parsed);
        } else if !p.exists() {
            return None;
        }
        if attempt < DELAYS_MS.len() {
            std::thread::sleep(std::time::Duration::from_millis(DELAYS_MS[attempt]));
        }
    }
    last
}

fn election_is_stale_inner(
    file: &Path,
    my_session: Option<&str>,
    probe_cache: &mut ProbeCache,
) -> bool {
    if !has_sidecar_dir(file).unwrap_or(false) {
        return false;
    }
    let p = elect_path(file);
    let elect = read_election_with_retry(file);
    let fs_age = fs_file_age_secs(&p);

    // 1. 同文件系统 / SMB 服务器时钟下 .elect 仍在 STALE_SECS 内：直接判新鲜（免疫 +/- 墙钟偏差与刚创建的 0 字节竞态）
    if let Some(age) = fs_age {
        if age <= STALE_SECS {
            return false;
        }
    }

    // 2. 只要存在其他活宿主的占用卡（TCP 可达），无论 .elect 的 beat / mtime 多旧都绝不判过期
    let lock = read_for_coordination(file, probe_cache);
    if let Some(ref li) = lock {
        let is_self = match my_session {
            Some(ms) => is_owned_by_session(li, Some(ms)),
            None => false,
        };
        if !is_self {
            let liveness = probe_cache.probe_host_for_file(file, li);
            if liveness == HostLiveness::Reachable {
                return false;
            }
            // 若 .elect 正归属该宿主且其占用卡在文件系统时钟下仍在活跃续期，同样不可抢占
            if let Some((ref esess, _, _, _)) = elect {
                if !esess.is_empty() && li.session == *esess && liveness != HostLiveness::Dead {
                    return false;
                }
            }
        }
    }

    // 3. 文件系统时钟可采样且确认已超过 STALE_SECS（免疫崩溃宿主时钟比本机快导致 beat 长期在未来的问题）
    if let Some(age) = fs_age {
        return age > STALE_SECS;
    }

    // 4. 无法采样文件系统时钟（例如只读目录）时的兜底逻辑
    if let Some((_, _, _, beat)) = elect {
        if beat > 0 {
            return now_secs().saturating_sub(beat) > STALE_SECS;
        }
    }
    if let Ok(md) = std::fs::metadata(&p) {
        let age = md
            .modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        return age > STALE_SECS;
    }
    false
}

fn dead_claim_path(file: &Path, dead_session: &str) -> Option<PathBuf> {
    if !is_valid_session_id(dead_session) {
        return None;
    }
    Some(sidecar_path(file, &format!("dead-{dead_session}")))
}

struct ReclaimGuard {
    #[cfg(windows)]
    _file: Option<std::fs::File>,
    #[cfg(windows)]
    unlink_on_drop: Option<PathBuf>,
    #[cfg(not(windows))]
    path: PathBuf,
}

impl Drop for ReclaimGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            self._file = None;
            if let Some(path) = self.unlink_on_drop.take() {
                let _ = remove_file_retry(&path);
            }
        }
        #[cfg(not(windows))]
        {
            let _ = remove_file_retry(&self.path);
        }
    }
}

fn try_claim_dead_session(file: &Path, dead_session: &str) -> Option<ReclaimGuard> {
    if !has_sidecar_dir(file).ok()? {
        return None;
    }
    claim_marker(dead_claim_path(file, dead_session)?)
}

// Serialize the ownership check and the final rename/unlink across hosts.
// Keep the marker independent of either session, including legacy .lock-only hosts.
fn discovery_guard(file: &Path) -> std::io::Result<ReclaimGuard> {
    let path = lock_path(file).with_extension("lock.guard");
    claim_marker(path).ok_or_else(|| std::io::ErrorKind::WouldBlock.into())
}

/// 退出撤卡与心跳续卡共用有界重试守卫（上限 ~48ms），避免对端瞬时持锁导致漏删或漏写 `.lock`。
fn discovery_guard_retry(file: &Path) -> std::io::Result<ReclaimGuard> {
    const DELAYS_MS: [u64; 3] = [8, 16, 24];
    for attempt in 0..=DELAYS_MS.len() {
        match discovery_guard(file) {
            Ok(guard) => return Ok(guard),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && attempt < DELAYS_MS.len() => {
                std::thread::sleep(std::time::Duration::from_millis(DELAYS_MS[attempt]));
            }
            Err(e) => return Err(e),
        }
    }
    Err(std::io::ErrorKind::WouldBlock.into())
}

pub(super) fn marker_file_is_stale(path: &Path) -> bool {
    match fs_file_age_secs(path) {
        Some(age) => age > STALE_SECS,
        None => std::fs::metadata(path)
            .ok()
            .and_then(|md| md.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .map(|d| d.as_secs() > STALE_SECS)
            .unwrap_or(false),
    }
}

/// Windows NTFS/SMB 下表示锁标记已被对端持有或正处于 `DELETE_ON_CLOSE` 关闭竞态的错误码；
/// 不可误判为「共享不支持 `DELETE_ON_CLOSE`」而退化打开。
#[cfg(any(windows, test))]
fn is_claim_marker_contention_error(err: &std::io::Error) -> bool {
    // 32 = ERROR_SHARING_VIOLATION, 33 = ERROR_LOCK_VIOLATION, 80 = ERROR_FILE_EXISTS,
    // 183 = ERROR_ALREADY_EXISTS, 303 = ERROR_DELETE_PENDING.
    // 5 (ERROR_ACCESS_DENIED) is not among them: some NAS shares answer `DELETE_ON_CLOSE` with it.
    // For a marker that another member holds, the plain `create_new` fails as well.
    err.kind() == std::io::ErrorKind::AlreadyExists
        || matches!(err.raw_os_error(), Some(32 | 33 | 80 | 183 | 303))
}

fn claim_marker(claim: PathBuf) -> Option<ReclaimGuard> {
    let acquire = || {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Hold the server's exclusive handle throughout the handoff.
            // DELETE_ON_CLOSE removes our own claim even after a process exit.
            // Some NAS/Samba shares reject FILE_FLAG_DELETE_ON_CLOSE or hidden
            // exclusive opens with InvalidInput/Unsupported; fall back to atomic
            // `create_new` + `.share_mode(0)` + explicit unlink on drop while
            // treating `AlreadyExists` and transient NTFS/SMB contention errors
            // (`32`, `33`, `80`, `183`, `303`) strictly as lock contention.
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .attributes(0x02)
                .share_mode(0)
                .custom_flags(0x0400_0000)
                .open(&claim)
            {
                Ok(file) => Some(ReclaimGuard {
                    _file: Some(file),
                    unlink_on_drop: None,
                }),
                Err(e) if !is_claim_marker_contention_error(&e) => {
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .share_mode(0)
                        .open(&claim)
                        .ok()
                        .map(|file| ReclaimGuard {
                            _file: Some(file),
                            unlink_on_drop: Some(claim.clone()),
                        })
                }
                Err(_) => None,
            }
        }
        #[cfg(not(windows))]
        {
            create_new_hidden(&claim).ok().map(|_| ReclaimGuard { path: claim.clone() })
        }
    };
    if let Some(guard) = acquire() {
        return Some(guard);
    }
    if marker_file_is_stale(&claim) && claim_stale_file_via_tombstone(&claim) {
        return acquire();
    }
    None
}

// Renewal, takeover and release must all use the same generation fence.
// A session that paused after reading the old file cannot write the successor's card.
fn change_election_if_current(
    file: &Path, observed: Option<&ElectionRecord>, change: impl FnOnce() -> bool,
) -> bool {
    let token = observed.map(|e| e.0.as_str()).filter(|s| is_valid_session_id(s))
        .unwrap_or("legacy-election");
    let Some(_guard) = try_claim_dead_session(file, token) else { return false };
    read_election_with_retry(file).as_ref() == observed && change()
}

fn owns_election(record: &ElectionRecord, session: &str) -> bool {
    if session.is_empty() {
        record.0.is_empty() && record.1 == machine_name() && record.2 == std::process::id()
    } else {
        !record.0.is_empty() && record.0 == session
    }
}

fn election_record_matches_card(owner: &ElectionRecord, card: &LockInfo) -> bool {
    if owner.0.is_empty() {
        card.session.is_empty() && card.machine == owner.1 && card.pid == owner.2
    } else {
        card.session == owner.0
    }
}

/// 判断共享目录中的 `.elect`（若存在且可读）是否归属指定占用卡对应的宿主。
pub(crate) fn election_owned_by_card(file: &Path, card: &LockInfo) -> bool {
    if card.legacy_path {
        return !absent_or_expired(&legacy_path(file, "elect"));
    }
    read_election_with_retry(file)
        .is_some_and(|owner| election_record_matches_card(&owner, card))
}

/// 判断是否已存在尚未过期的选主文件（供 `SessionMonitor` 在同事刚赢得 `.elect`、
/// 尚未写出 `.lock` 的窗口内退避等待，避免在 UI 线程反复触发无效选主与 SMB I/O）。
pub fn has_fresh_election(file: &Path) -> bool {
    if !absent_or_expired(&legacy_path(file, "elect")) {
        return true;
    }
    let p = elect_path(file);
    if !p.exists() {
        return false;
    }
    let mut probe_cache = ProbeCache::new();
    !election_is_stale_inner(file, None, &mut probe_cache) && p.exists()
}

/// 尝试当选宿主；已有新鲜的选主文件或活跃 TCP 宿主就返回 false
pub fn claim_election(file: &Path) -> bool {
    claim_election_for(file, "")
}

pub fn claim_election_for(file: &Path, session: &str) -> bool {
    claim_election_takeover(file, session, None)
}

pub fn claim_election_takeover(
    file: &Path,
    session: &str,
    expected_dead: Option<&str>,
) -> bool {
    let mut probe_cache = ProbeCache::new();
    claim_election_takeover_with_cache(file, session, expected_dead, &mut probe_cache)
}

pub fn claim_election_takeover_with_cache(
    file: &Path,
    session: &str,
    expected_dead: Option<&str>,
    probe_cache: &mut ProbeCache,
) -> bool {
    if !legacy_allows_hosting(file, probe_cache) || ensure_sidecar_dir(file).is_err() {
        return false;
    }
    let won = claim_current_election(file, session, expected_dead, probe_cache);
    // 旧客户端可能在新目录选主期间开始建房。只撤回自己尚未发布的选主卡。
    if won && !legacy_allows_hosting(file, probe_cache) {
        release_election_for(file, session);
        return false;
    }
    won
}

fn finish_new_election_file(
    path: &Path,
    mut file: std::fs::File,
    write_fn: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let res = write_fn(&mut file);
    drop(file);
    if res.is_err() {
        let _ = remove_file_retry(path);
    }
    res
}

fn claim_current_election(
    file: &Path,
    session: &str,
    expected_dead: Option<&str>,
    probe_cache: &mut ProbeCache,
) -> bool {
    let p = elect_path(file);
    let body = format_election(session);
    let create = || {
        let opened = match create_new_hidden(&p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                ensure_sidecar_dir(file).and_then(|_| create_new_hidden(&p))
            }
            result => result,
        };
        opened.and_then(|f| {
            finish_new_election_file(&p, f, |file| {
                file.write_all(body.as_bytes())?;
                file.flush()
            })
        })
    };
    let elect_info = read_election_with_retry(file);
    if !session.is_empty() {
        if let Some((ref esess, _, _, _)) = elect_info {
            if esess == session {
                return change_election_if_current(file, elect_info.as_ref(), || {
                    atomic_write_text(&p, &body).is_ok()
                });
            }
        }
    }

    // 活宿主硬保护（位于一切回收与过期判断之前）：
    // 只要目录里存在外部宿主的占用卡且 TCP 探测可达，无论墙钟偏移多严重或心跳多旧，绝不抢占 `.elect`！
    let my_sess = (!session.is_empty()).then_some(session);
    // Legacy hosts and a host between heartbeats can have a discovery card
    // without an election file. Check it before the first create_new as well.
    flush_pending_writes_for_non_worker_read(file);
    let lock = read_card(file, false);
    if lock.is_none() && !absent_or_expired(&lock_path(file)) {
        return false;
    }
    let foreign_lock = lock.filter(|li| !is_owned_by_session(li, my_sess));
    if let Some(ref li) = foreign_lock {
        let liveness = probe_cache.probe_host_for_file(file, li);
        match liveness {
            HostLiveness::Reachable => return false,
            HostLiveness::UnreachableButFresh => {
                let is_expected = !li.session.is_empty()
                    && expected_dead == Some(li.session.as_str());
                if !is_expected {
                    return false;
                }
            }
            HostLiveness::Dead => {}
        }

        // 原宿主异常退出或断电但选主心跳尚未满 20 秒：
        // 若其占用卡端口明确 Dead，或属于刚优雅退场的原宿主且不可达，
        // 通过 `.dead-<esess>` 独占锁保证只有一个接任者能回收旧选主卡并当选。
        if let Some((ref esess, _, _, _)) = elect_info {
            if is_valid_session_id(esess) && li.session == *esess {
                let is_dead_target = liveness == HostLiveness::Dead
                    || (expected_dead == Some(esess.as_str())
                        && liveness != HostLiveness::Reachable);
                if is_dead_target {
                    return change_election_if_current(file, elect_info.as_ref(), || {
                        remove_file_retry(&p).is_ok() && create().is_ok()
                    });
                }
            }
        }
    } else if let Some(dead_sess) = expected_dead.filter(|s| is_valid_session_id(s)) {
        // 原宿主已删掉 `.lock`（无占用卡），但 `.elect` 仍残留其旧会话：原子回收避免干等 20 秒。
        if let Some((ref esess, _, _, _)) = elect_info {
            if esess == dead_sess {
                return change_election_if_current(file, elect_info.as_ref(), || {
                    remove_file_retry(&p).is_ok() && create().is_ok()
                });
            }
        }
    }

    // 探测期间若原宿主正好正常退出并删除了 `.elect`，直接重试创建
    if !p.exists() && create().is_ok() {
        return true;
    }

    if !election_is_stale_inner(file, my_sess, probe_cache) {
        return false;
    }
    // Several clients can observe the same expired lease. Serialize reclamation
    // of this generation, then ensure the observed owner and lease are still
    // stale. Renaming a path alone cannot distinguish a newly elected owner.
    change_election_if_current(file, elect_info.as_ref(), || {
        election_is_stale_inner(file, my_sess, probe_cache)
            && claim_stale_file_via_tombstone(&p)
            && create().is_ok()
    })
}

/// 宿主运行期伴随心跳续期选主文件，并返回本次续期/回收后是否成功持有本会话的 `.elect`。
pub(crate) fn refresh_election_checked(file: &Path, session: &str) -> bool {
    let p = elect_path(file);
    match p.try_exists() {
        Ok(false) => return claim_election_for(file, session),
        Err(_) => return false,
        Ok(true) => {}
    }
    if let Some(record) = read_election(file)
        && owns_election(&record, session)
    {
        return change_election_if_current(file, Some(&record), || {
            atomic_write_text(&p, &format_election(session)).is_ok()
        });
    }
    match p.try_exists() {
        Ok(false) => return claim_election_for(file, session),
        Err(_) => return false,
        Ok(true) => {}
    }
    let my_sess = (!session.is_empty()).then_some(session);
    let mut probe_cache = ProbeCache::new();
    if election_is_stale_inner(file, my_sess, &mut probe_cache) {
        return claim_election_takeover_with_cache(file, session, None, &mut probe_cache);
    }
    false
}

/// 宿主运行期伴随心跳续期选主文件，防止 20 秒后选主卡失效被误抢占；
/// 若磁盘上残留已过期的外部崩溃选主卡，也安全回收并重建为当前宿主。
pub fn refresh_election(file: &Path, session: &str) {
    let _ = refresh_election_checked(file, session);
}

pub fn release_election(file: &Path) {
    release_election_for(file, "");
}

pub fn release_election_for(file: &Path, session: &str) {
    const DELAYS_MS: [u64; 3] = [8, 16, 24];
    for attempt in 0..=DELAYS_MS.len() {
        let Some(record) = read_election(file) else {
            return;
        };
        if !owns_election(&record, session) {
            return;
        }
        if change_election_if_current(file, Some(&record), || {
            remove_file_retry(&elect_path(file)).is_ok()
        }) {
            prune_empty_dir(file);
            return;
        }
        if attempt < DELAYS_MS.len() {
            std::thread::sleep(std::time::Duration::from_millis(DELAYS_MS[attempt]));
        }
    }
}

/// 共享盘宿主退出/断开后的快速故障转移探测结论（适合在后台线程或 `SessionMonitor` 中调用，绝不阻塞 UI）。
#[derive(Clone, Debug, PartialEq)]
pub enum FailoverProbe {
    /// 可以立即原子抢占选主并接任宿主。
    /// - 仅在原宿主明确优雅退场（`host_closed_gracefully == true`）或 TCP 探测明确 `Dead`（RST / 已过新鲜期）时返回；
    /// - `expected_dead` 供下游调用 `claim_election_takeover_with_cache(file, new_session, expected_dead.as_deref(), &mut cache)`；
    /// - 对纯 TCP 超时（无 RST、无 `HostClosing`）绝不返回此分支，严格防止防火墙拦截或单成员断网脑裂。
    PromoteNow { expected_dead: Option<String> },
    /// 已有其他存活成员抢占了新鲜 `.elect`（尚未写出 `.lock`）或 `.lock` 处于写入过渡期；
    /// 调用方应短退避（建议 100~200ms）后快速复查，避免无效抢主。
    WaitElection,
    /// 磁盘已出现新的可达宿主（与原断开房间不同），调用方应立即转连新宿主。
    JoinNewHost(LockInfo),
    /// 原宿主仍在线（TCP 可达）或卡片已归属本会话，绝不抢主。
    OldHostAlive(LockInfo),
    /// 存在新鲜占用卡但全部候选地址超时无 RST（跨网段防火墙拦截或本端临时断网），保留防脑裂等待。
    UnreachableButFresh(LockInfo),
}

fn other_peer_holds_fresh_election(
    file: &Path,
    my_sess: Option<&str>,
    dead_lock_session: &str,
    probe_cache: &mut ProbeCache,
) -> bool {
    if !absent_or_expired(&legacy_path(file, "elect")) {
        return true;
    }
    let ep = elect_path(file);
    if !ep.exists() {
        return false;
    }
    if let Some((ref esess, _, _, _)) = read_election_with_retry(file) {
        let same_dead_elect = !dead_lock_session.is_empty() && esess == dead_lock_session;
        let is_my_elect = my_sess.is_some_and(|ms| !esess.is_empty() && esess == ms);
        if !same_dead_elect
            && !is_my_elect
            && !election_is_stale_inner(file, my_sess, probe_cache)
            && ep.exists()
        {
            return true;
        }
    }
    false
}

/// 共享盘宿主退出/断开后的快速故障转移探测（复用 `probe_host_for_file` 与选主状态判断）：
/// - 宿主优雅退出已撤卡（`host_closed_gracefully == true`）→ 毫秒级返回 `PromoteNow` / `WaitElection` / `JoinNewHost`；
/// - 宿主异常崩溃强杀（`.lock` 仍在 20 秒内但 TCP 明确 RST 判 `Dead`）→ 立即返回 `PromoteNow { expected_dead }`，不再干等 20 秒；
/// - 宿主或访客纯网络超时（无 RST 且未收到 `HostClosing`）→ 严格返回 `UnreachableButFresh`，防止防火墙/瞬断脑裂。
pub fn probe_failover(
    file: &Path,
    my_session: Option<&str>,
    prev_host_session: Option<&str>,
    prev_host_addr: &str,
    host_closed_gracefully: bool,
) -> FailoverProbe {
    let mut cache = ProbeCache::new();
    probe_failover_with_cache(
        file,
        my_session,
        prev_host_session,
        prev_host_addr,
        host_closed_gracefully,
        &mut cache,
    )
}

pub fn probe_failover_with_cache(
    file: &Path,
    my_session: Option<&str>,
    prev_host_session: Option<&str>,
    prev_host_addr: &str,
    host_closed_gracefully: bool,
    probe_cache: &mut ProbeCache,
) -> FailoverProbe {
    let prev_sess = prev_host_session.map(str::trim).filter(|s| !s.is_empty());
    let my_sess = my_session.map(str::trim).filter(|s| !s.is_empty());
    let lock = read_for_coordination(file, probe_cache);
    if let Some(ref info) = lock {
        if is_owned_by_session(info, my_sess) {
            return FailoverProbe::OldHostAlive(info.clone());
        }
    }
    match lock {
        None => {
            if !discovery_absent_or_expired(file) || !absent_or_expired(&legacy_path(file, "elect")) {
                return FailoverProbe::WaitElection;
            }
            let ep = elect_path(file);
            if ep.exists() {
                if let Some((ref esess, _, _, _)) = read_election_with_retry(file) {
                    if host_closed_gracefully
                        && prev_sess.is_some_and(|ps| !esess.is_empty() && esess == ps)
                    {
                        return FailoverProbe::PromoteNow {
                            expected_dead: Some(esess.clone()),
                        };
                    }
                    if my_sess.is_some_and(|ms| !esess.is_empty() && esess == ms) {
                        return FailoverProbe::PromoteNow { expected_dead: None };
                    }
                }
                if !election_is_stale_inner(file, my_sess, probe_cache) && ep.exists() {
                    return FailoverProbe::WaitElection;
                }
            }
            FailoverProbe::PromoteNow { expected_dead: None }
        }
        Some(info) => {
            let is_same_old_host = if let Some(ps) = prev_sess {
                if !info.session.is_empty() {
                    info.session == ps
                } else {
                    !prev_host_addr.is_empty() && info.matches_addr(prev_host_addr)
                }
            } else {
                !prev_host_addr.is_empty() && info.matches_addr(prev_host_addr)
            };
            match probe_cache.probe_host_for_file(file, &info) {
                HostLiveness::Reachable => {
                    if is_same_old_host && !info.addr_changed_from(prev_host_addr) {
                        FailoverProbe::OldHostAlive(info)
                    } else {
                        FailoverProbe::JoinNewHost(info)
                    }
                }
                HostLiveness::Dead => {
                    if other_peer_holds_fresh_election(file, my_sess, &info.session, probe_cache) {
                        return FailoverProbe::WaitElection;
                    }
                    FailoverProbe::PromoteNow {
                        expected_dead: (!info.session.is_empty()).then(|| info.session.clone()),
                    }
                }
                HostLiveness::UnreachableButFresh => {
                    if host_closed_gracefully && is_same_old_host {
                        if other_peer_holds_fresh_election(
                            file,
                            my_sess,
                            &info.session,
                            probe_cache,
                        ) {
                            return FailoverProbe::WaitElection;
                        }
                        FailoverProbe::PromoteNow {
                            expected_dead: (!info.session.is_empty()).then(|| info.session.clone()),
                        }
                    } else {
                        FailoverProbe::UnreachableButFresh(info)
                    }
                }
            }
        }
    }
}

pub const SHARED_MARKER: &str = ".cellan-share";

/// 判断文件所在目录（或上一级目录）是否已显式标记为局域网协同目录
pub fn is_dir_marked_shared(file: &Path) -> bool {
    let Some(dir) = file.parent() else {
        return false;
    };
    if dir.join(SHARED_MARKER).exists() {
        return true;
    }
    dir.parent()
        .map(|p| p.join(SHARED_MARKER).exists())
        .unwrap_or(false)
}

/// 将当前文件所在目录显式标记/取消标记为局域网协同共享目录（支持本机共享盘符或自定义同步盘）
pub fn set_dir_marked_shared(file: &Path, enabled: bool) -> std::io::Result<()> {
    let dir = file.parent().unwrap_or_else(|| Path::new("."));
    if !enabled && dir.parent().is_some_and(|parent| parent.join(SHARED_MARKER).exists()) {
        return Err(std::io::Error::other(crate::i18n::pick(
            "此文件夹继承了上级目录的共享标记，无法在此单独取消",
            "This folder inherits the sharing setting of its parent",
        )));
    }
    let marker = dir.join(SHARED_MARKER);
    let res = if enabled {
        unhide_before_replace(&marker);
        let mut f = std::fs::File::create(&marker)?;
        let _ = f.write_all(b"cellan-lan-share=1\n");
        drop(f);
        hide_sidecar(&marker);
        Ok(())
    } else {
        remove_file_retry(&marker)
    };
    invalidate_network_path_cache();
    res
}

/// 剥离 Windows 扩展长度路径前缀（`\\?\` / `\\.\`），同时区分真正的 UNC 网络路径（`\\server\share` / `\\?\UNC\server\share`）。
/// 返回 `(剥离前缀后的文本, 是否为 UNC 网络路径)`。
fn normalize_win_verbatim(text: &str) -> (&str, bool) {
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        if rest
            .as_bytes()
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(br"UNC\"))
        {
            return (&rest[4..], true);
        }
        return (rest, false);
    }
    if let Some(rest) = text.strip_prefix(r"\\.\") {
        return (rest, false);
    }
    if text.starts_with(r"\\") || text.starts_with("//") {
        return (text, true);
    }
    (text, false)
}

/// 判断路径是否为 UNC 网络共享路径（支持 `\\server\share`、`//server/share` 及大小写 `\\?\UNC\server\share`，
/// 并排除本地扩展路径 `\\?\C:\...` 与设备路径 `\\.\...`）。
pub fn is_unc_path(file: &Path) -> bool {
    normalize_win_verbatim(&file.to_string_lossy()).1
}

fn extract_drive_letter_for_remote_check(file: &Path) -> Option<u8> {
    let text = file.to_string_lossy();
    if text.starts_with(r"\\.\") {
        return None;
    }
    let (stripped, is_unc) = normalize_win_verbatim(&text);
    if is_unc {
        return None;
    }
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(bytes[0].to_ascii_uppercase())
    } else {
        None
    }
}

fn drive_remote_cache(
) -> &'static std::sync::Mutex<[Option<(std::time::Instant, bool)>; 26]> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<[Option<(std::time::Instant, bool)>; 26]>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new([None; 26]))
}

#[cfg(windows)]
fn query_drive_is_remote(drive_upper: u8) -> bool {
    // DRIVE_REMOTE = 4（映射的局域网 SMB/WebDAV 驱动器）
    const DRIVE_REMOTE: u32 = 4;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
    }
    let wide: [u16; 4] = [drive_upper as u16, b':' as u16, b'\\' as u16, 0];
    unsafe { GetDriveTypeW(wide.as_ptr()) == DRIVE_REMOTE }
}

#[cfg(not(windows))]
fn query_drive_is_remote(_drive_upper: u8) -> bool {
    false
}

fn is_remote_drive_cached(drive_upper: u8) -> bool {
    const TTL: std::time::Duration = std::time::Duration::from_secs(30);
    if !drive_upper.is_ascii_uppercase() {
        return false;
    }
    let idx = (drive_upper - b'A') as usize;
    if let Ok(guard) = drive_remote_cache().lock() {
        if let Some((at, val)) = guard[idx] {
            if at.elapsed() < TTL {
                return val;
            }
        }
    }
    let val = query_drive_is_remote(drive_upper);
    if let Ok(mut guard) = drive_remote_cache().lock() {
        guard[idx] = Some((std::time::Instant::now(), val));
    }
    val
}

/// 判断路径是否位于 Windows 映射网络驱动器（`GetDriveTypeW == DRIVE_REMOTE`，按盘符缓存 30 秒，零子进程）。
pub fn is_mapped_network_drive(file: &Path) -> bool {
    extract_drive_letter_for_remote_check(file).is_some_and(is_remote_drive_cached)
}

fn is_remote_network_share_with(file: &Path, probe_drive: impl FnOnce(u8) -> bool) -> bool {
    if is_unc_path(file) {
        return true;
    }
    extract_drive_letter_for_remote_check(file).is_some_and(probe_drive)
}

/// 判断路径是否为远端网络共享文件系统（UNC 路径或 Windows 映射网络驱动器 `DRIVE_REMOTE`）：
/// 与 `is_unc_path` 一致用于把高延迟 SMB/WebDAV 上的 `.lock`/`.elect` 首卡写入与回收移出 UI 线程。
pub fn is_remote_network_share(file: &Path) -> bool {
    is_remote_network_share_with(file, is_remote_drive_cached)
}

#[cfg(any(windows, test))]
fn path_matches_smb_share_list(file: &Path, shares: &[String]) -> bool {
    if shares.is_empty() {
        return false;
    }
    let raw = file.to_string_lossy();
    let (stripped, is_unc) = normalize_win_verbatim(&raw);
    if is_unc {
        return false;
    }
    let norm = stripped
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase();
    shares.iter().any(|sh| {
        norm == *sh
            || (norm.len() > sh.len()
                && norm.starts_with(sh.as_str())
                && norm.as_bytes().get(sh.len()) == Some(&b'\\'))
    })
}

/// 检测本机路径是否位于已开启 Windows 局域网文件共享（LanmanServer\Shares）的文件夹内，
/// 使共享发起机直接从本地盘符打开文件时也能自动进入实时协同（结果缓存 15 秒，零子进程开销）。
#[cfg(windows)]
fn is_local_windows_smb_share(file: &Path) -> bool {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<Option<(std::time::Instant, Vec<String>)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let shares: Vec<String> = {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, list)) = guard.as_ref() {
            if at.elapsed().as_secs() < 15 {
                list.clone()
            } else {
                let fresh = query_lanman_share_paths();
                *guard = Some((std::time::Instant::now(), fresh.clone()));
                fresh
            }
        } else {
            let fresh = query_lanman_share_paths();
            *guard = Some((std::time::Instant::now(), fresh.clone()));
            fresh
        }
    };
    path_matches_smb_share_list(file, &shares)
}

#[cfg(windows)]
fn query_lanman_share_paths() -> Vec<String> {
    const HKEY_LOCAL_MACHINE: usize = 0x8000_0002;
    const KEY_READ: u32 = 0x0002_0019;
    const REG_MULTI_SZ: u32 = 7;
    const ERROR_MORE_DATA: i32 = 234;
    const ERROR_NO_MORE_ITEMS: i32 = 259;
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            hkey: usize,
            subkey: *const u16,
            options: u32,
            sam: u32,
            result: *mut usize,
        ) -> i32;
        fn RegEnumValueW(
            hkey: usize,
            index: u32,
            value_name: *mut u16,
            value_name_len: *mut u32,
            reserved: *const u32,
            reg_type: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> i32;
        fn RegCloseKey(hkey: usize) -> i32;
    }
    let subkey: Vec<u16> = "SYSTEM\\CurrentControlSet\\Services\\LanmanServer\\Shares"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut hkey: usize = 0;
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_READ, &mut hkey) } != 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut idx = 0u32;
    while idx < 4096 {
        let mut name_cap = 260usize;
        let mut data_cap = 2048usize;
        let mut name_buf = vec![0u16; name_cap];
        let mut data_buf = vec![0u16; data_cap];
        let mut name_len = name_buf.len() as u32;
        let mut reg_type = 0u32;
        let mut data_bytes = (data_buf.len() * 2) as u32;
        let mut rc = 0i32;
        for _retry in 0..3 {
            name_len = name_buf.len() as u32;
            data_bytes = (data_buf.len() * 2) as u32;
            rc = unsafe {
                RegEnumValueW(
                    hkey,
                    idx,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    core::ptr::null(),
                    &mut reg_type,
                    data_buf.as_mut_ptr() as *mut u8,
                    &mut data_bytes,
                )
            };
            if rc != ERROR_MORE_DATA {
                break;
            }
            let needed_u16 = ((data_bytes as usize) + 1) / 2 + 16;
            if needed_u16 > data_cap && needed_u16 <= 65536 {
                data_cap = needed_u16;
                data_buf.resize(data_cap, 0);
            } else if name_cap < 4096 {
                name_cap = (name_cap * 2).min(4096);
                name_buf.resize(name_cap, 0);
            } else {
                break;
            }
        }
        if rc == ERROR_NO_MORE_ITEMS {
            break;
        }
        idx += 1;
        if rc != 0 {
            continue;
        }
        let clamped_name_len = (name_len as usize).min(name_buf.len());
        let share_name = String::from_utf16_lossy(&name_buf[..clamped_name_len]);
        // 排除 C$/D$/ADMIN$/IPC$ 等隐藏管理共享
        if share_name.ends_with('$') {
            continue;
        }
        if reg_type == REG_MULTI_SZ && data_bytes >= 2 {
            let u16_len = ((data_bytes as usize) / 2).min(data_buf.len());
            for entry in data_buf[..u16_len].split(|&ch| ch == 0) {
                if entry.is_empty() {
                    continue;
                }
                let s = String::from_utf16_lossy(entry);
                if let Some((k, v)) = s.split_once('=') {
                    if k.trim().eq_ignore_ascii_case("Path") {
                        let p = v
                            .trim()
                            .replace('/', "\\")
                            .trim_end_matches('\\')
                            .to_lowercase();
                        // 排除整盘根目录共享误伤系统目录，但保留子目录共享（或显式整盘非系统盘）
                        if p.len() >= 2 && !out.contains(&p) {
                            out.push(p);
                        }
                    }
                }
            }
        }
    }
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    out
}

fn network_path_cache(
) -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, (std::time::Instant, bool)>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, (std::time::Instant, bool)>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub fn invalidate_network_path_cache() {
    if let Ok(mut guard) = network_path_cache().lock() {
        guard.clear();
    }
    if let Ok(mut guard) = drive_remote_cache().lock() {
        *guard = [None; 26];
    }
}

/// 路径是不是网盘/共享目录：支持 UNC、SMB 映射网络盘、本机已开启 Windows 共享的文件夹、主流企业云盘/同步盘及显式标记的协同目录。
/// 结果按路径缓存 30 秒（最多 64 项），消除热路径重复磁盘/驱动器/注册表探测；`set_dir_marked_shared` 自动失效缓存。
pub fn is_network_path(file: &Path) -> bool {
    const TTL: std::time::Duration = std::time::Duration::from_secs(30);
    if let Ok(guard) = network_path_cache().lock() {
        if let Some(&(at, val)) = guard.get(file) {
            if at.elapsed() < TTL {
                return val;
            }
        }
    }
    let val = is_network_path_uncached(file);
    if let Ok(mut guard) = network_path_cache().lock() {
        if guard.len() >= 64 {
            guard.clear();
        }
        guard.insert(file.to_path_buf(), (std::time::Instant::now(), val));
    }
    val
}

fn is_network_path_uncached(file: &Path) -> bool {
    let text = file.to_string_lossy();
    let (stripped, is_unc) = normalize_win_verbatim(&text);
    if is_unc {
        return true;
    }
    if is_dir_marked_shared(file) {
        return true;
    }
    // 排除系统临时目录与单测隔离目录（单测/UI 回归沙箱下运行，避免未标记时误触发静默建房）
    let lower = stripped.to_lowercase();
    if lower.contains("\\appdata\\local\\temp\\")
        || lower.contains("/appdata/local/temp/")
        || lower.contains("\\target\\test-tmp\\")
        || lower.contains("/target/test-tmp/")
        || lower.contains("sheets-native-")
    {
        return false;
    }
    #[cfg(windows)]
    {
        if is_mapped_network_drive(file) {
            return true;
        }
        if is_local_windows_smb_share(file) {
            return true;
        }
    }
    // Windows Cloud Filter / 同步盘重解析点与脱机占位属性检测
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const CLOUD_MASK: u32 = 0x0000_0400 // FILE_ATTRIBUTE_REPARSE_POINT
            | 0x0004_0000 // FILE_ATTRIBUTE_RECALL_ON_OPEN
            | 0x0008_0000 // FILE_ATTRIBUTE_PINNED
            | 0x0010_0000 // FILE_ATTRIBUTE_UNPINNED
            | 0x0040_0000; // FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        if let Ok(md) = std::fs::symlink_metadata(file) {
            if md.file_attributes() & CLOUD_MASK != 0 {
                return true;
            }
        }
        if let Some(parent) = file.parent() {
            if let Ok(md) = std::fs::symlink_metadata(parent) {
                if md.file_attributes() & CLOUD_MASK != 0 {
                    return true;
                }
            }
        }
    }
    // 主流企业网盘 / 局域网同步盘目录特征匹配
    const CLOUD_TOKENS: &[&str] = &[
        "onedrive",
        "synologydrive",
        "synology",
        "seafile",
        "nextcloud",
        "owncloud",
        "nutstore",
        "坚果云",
        "wpscloud",
        "wps网盘",
        "weiyun",
        "wedrive",
        "微盘",
        "企业微盘",
        "baidunetdisk",
        "企业网盘",
        "同步盘",
        "共享盘",
        "dropbox",
        "iclouddrive",
        "feishu",
        "dingtalk",
        "resilio",
        "syncthing",
    ];
    for comp in file.parent().into_iter().flat_map(Path::components) {
        let seg = comp.as_os_str().to_string_lossy().to_lowercase();
        if CLOUD_TOKENS.iter().any(|tok| seg.contains(tok)) {
            return true;
        }
    }
    false
}

/// 计算磁盘工作簿文件的流式 SHA-256 指纹（仅对 ≤128MB 文件计算，供双方打开同一共享文件时走 0 冗余增量握手）。
pub fn file_base_hash(file: &Path) -> String {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let Ok(meta) = std::fs::metadata(file) else {
        return String::new();
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > 128 * 1024 * 1024 {
        return String::new();
    }
    let Ok(mut f) = std::fs::File::open(file) else {
        return String::new();
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.update(&buf[..n]),
            Err(_) => return String::new(),
        }
    }
    hex::encode(hasher.finalize())
}

fn fw_hint_path(file: &Path) -> PathBuf {
    sidecar_path(file, "fw")
}

/// 客户端发现新鲜占用卡却因 TCP 超时连不进去时，向共享目录写入一条轻量受阻提示，
/// 让宿主机器直接在界面顶部弹出「一键放行防火墙」提示条。
pub fn write_join_blocked_hint(file: &Path, client_user: &str) {
    let body = format!(
        "user={}\nbeat={}\n",
        sanitize_single_line(client_user.trim()),
        now_secs()
    );
    if ensure_sidecar_dir(file).is_ok() {
        let _ = atomic_write_text(&fw_hint_path(file), &body);
    }
}

pub fn read_join_blocked_hint(file: &Path) -> Option<String> {
    if !has_sidecar_dir(file).ok()? {
        return None;
    }
    let p = fw_hint_path(file);
    let text = read_bounded_text(&p)?;
    let mut user = String::new();
    let mut beat = 0u64;
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        match k.trim() {
            "user" => user = v.trim().to_string(),
            "beat" => beat = v.trim().parse().unwrap_or(0),
            _ => {}
        }
    }
    let now = now_secs();
    let fresh = if beat > 0
        && now.saturating_sub(beat) <= 35
        && beat <= now.saturating_add(10)
    {
        true
    } else {
        fs_file_age_secs(&p).is_some_and(|age| age <= 35)
    };
    if fresh {
        Some(if user.is_empty() { "其他用户".into() } else { user })
    } else {
        None
    }
}

pub fn clear_join_blocked_hint(file: &Path) {
    if has_sidecar_dir(file).unwrap_or(false) {
        let _ = remove_file_retry(&fw_hint_path(file));
    }
}

// ============================================================================
// Serialized Background I/O Worker & Non-Blocking Lock Read Cache (P0-13)
// ============================================================================

const LOCK_READ_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(2);
const LOCK_READ_CACHE_MAX_ENTRIES: usize = 64;

struct LockReadCacheEntry {
    updated_at: Option<std::time::Instant>,
    info: Option<LockInfo>,
    in_flight: bool,
    generation: u64,
    #[cfg(test)]
    disk_reads: u64,
}

enum LockIoOp {
    WriteSessionFull {
        file: PathBuf,
        host: String,
        hosts: Vec<String>,
        user: String,
        session: String,
        started_ms: u64,
        secret: String,
        peer_count: Option<u32>,
        refresh_election: bool,
    },
    WithdrawHostSession {
        file: PathBuf,
        session: String,
        after: Option<Box<dyn FnOnce() + Send>>,
    },
    ReleaseElectionFor {
        file: PathBuf,
        session: String,
    },
    SetDirMarkedShared {
        doc_uid: u64,
        file: PathBuf,
        enabled: bool,
        wake: Option<eframe::egui::Context>,
    },
    RefreshReadCache {
        file: PathBuf,
        generation: u64,
        wake: Option<eframe::egui::Context>,
    },
    WriteJoinBlockedHint {
        file: PathBuf,
        client_user: String,
    },
    ClearJoinBlockedHint {
        file: PathBuf,
    },
    Flush(std::sync::mpsc::Sender<()>),
    #[cfg(test)]
    TestBlock {
        entered: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    },
}

type DirShareResult = (u64, PathBuf, bool, std::io::Result<()>);

static LOCK_READ_CACHE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static LOCK_READ_CACHE_POPULATED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static DIR_SHARE_RESULTS_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static LOCK_IO_PENDING_WRITES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn pending_write_key_for_lock_path(card: &Path) -> String {
    let raw_lossy = card.to_string_lossy();
    let raw = sheetcore::path_norm::normalize_nfc(&raw_lossy);
    #[cfg(windows)]
    {
        let mut s = raw.replace('/', "\\");
        let unc = if s
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("\\\\?\\UNC\\"))
        {
            s = format!("\\\\{}", &s[8..]);
            true
        } else {
            if s.starts_with("\\\\?\\") || s.starts_with("\\\\.\\") {
                s = s[4..].to_string();
            }
            s.starts_with("\\\\")
        };
        let body = if unc { &s[2..] } else { s.as_str() };
        let mut norm = String::with_capacity(s.len());
        if unc {
            norm.push_str("\\\\");
        }
        let mut prev_sep = false;
        for ch in body.chars() {
            if ch == '\\' {
                if !prev_sep {
                    norm.push('\\');
                    prev_sep = true;
                }
            } else {
                for lc in ch.to_lowercase() {
                    norm.push(lc);
                }
                prev_sep = false;
            }
        }
        let min_len = if unc { 2 } else { 3 };
        while norm.len() > min_len && norm.ends_with('\\') {
            norm.pop();
        }
        norm
    }
    #[cfg(not(windows))]
    {
        raw.into_owned()
    }
}

fn pending_write_lock_paths(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, usize>> {
    static PATHS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, usize>>,
    > = std::sync::OnceLock::new();
    PATHS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn register_pending_write_path(key: &str) {
    if let Ok(mut map) = pending_write_lock_paths().lock() {
        *map.entry(key.to_owned()).or_insert(0) += 1;
    }
}

fn unregister_pending_write_path(key: &str) {
    if let Ok(mut map) = pending_write_lock_paths().lock() {
        if let Some(cnt) = map.get_mut(key) {
            if *cnt <= 1 {
                map.remove(key);
            } else {
                *cnt -= 1;
            }
        }
    }
}

thread_local! {
    static IN_LOCK_IO_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn lock_io_root_key(file: &Path) -> String {
    let raw_lossy = file.to_string_lossy();
    let raw = sheetcore::path_norm::normalize_nfc(&raw_lossy);
    #[cfg(windows)]
    {
        let s = raw.replace('/', "\\");
        let (body, is_unc) = if s
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("\\\\?\\UNC\\"))
        {
            (&s[8..], true)
        } else if let Some(rest) = s
            .strip_prefix("\\\\?\\")
            .or_else(|| s.strip_prefix("\\\\.\\"))
        {
            (rest, false)
        } else if let Some(rest) = s.strip_prefix("\\\\") {
            (rest, true)
        } else {
            (s.as_str(), false)
        };
        if is_unc {
            let mut parts = body.split('\\').filter(|p| !p.is_empty());
            let server = parts.next().unwrap_or_default().to_lowercase();
            let share = parts.next().unwrap_or_default().to_lowercase();
            if !server.is_empty() && !share.is_empty() {
                return format!("\\\\{server}\\{share}");
            }
            if !server.is_empty() {
                return format!("\\\\{server}");
            }
            return "\\\\unc".to_string();
        }
        let bytes = body.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return format!("{}:\\", (bytes[0] as char).to_ascii_lowercase());
        }
        "default".to_string()
    }
    #[cfg(not(windows))]
    {
        let mut comps = Path::new(raw.as_ref()).components();
        match (comps.next(), comps.next()) {
            (Some(std::path::Component::RootDir), Some(std::path::Component::Normal(first))) => {
                format!("/{}", first.to_string_lossy())
            }
            (Some(std::path::Component::RootDir), _) => "/".to_string(),
            _ => "default".to_string(),
        }
    }
}

fn lock_io_op_root_key(op: &LockIoOp) -> Option<String> {
    match op {
        LockIoOp::WriteSessionFull { file, .. }
        | LockIoOp::WithdrawHostSession { file, .. }
        | LockIoOp::ReleaseElectionFor { file, .. }
        | LockIoOp::SetDirMarkedShared { file, .. }
        | LockIoOp::RefreshReadCache { file, .. }
        | LockIoOp::WriteJoinBlockedHint { file, .. }
        | LockIoOp::ClearJoinBlockedHint { file } => Some(lock_io_root_key(file)),
        LockIoOp::Flush(_) => None,
        #[cfg(test)]
        LockIoOp::TestBlock { .. } => None,
    }
}

fn flush_pending_writes_for_non_worker_read(file: &Path) {
    if LOCK_IO_PENDING_WRITES.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return;
    }
    if IN_LOCK_IO_WORKER.with(|f| f.get()) {
        return;
    }
    // Only flush THIS file's own share/volume root worker when THIS file's `.lock` card
    // has an in-flight write/withdraw; unrelated shares' hung SMB calls never stall reads here.
    let key = pending_write_key_for_lock_path(&lock_path(file));
    let has_pending_for_file = pending_write_lock_paths()
        .lock()
        .map(|map| map.contains_key(&key))
        .unwrap_or(true);
    if !has_pending_for_file {
        return;
    }
    let _ = flush_io_queue_for_path_timeout(file, std::time::Duration::from_secs(2));
}

fn lock_read_cache(
) -> &'static std::sync::Mutex<std::collections::HashMap<PathBuf, LockReadCacheEntry>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, LockReadCacheEntry>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn dir_share_results() -> &'static std::sync::Mutex<Vec<(std::time::Instant, DirShareResult)>> {
    static RESULTS: std::sync::OnceLock<
        std::sync::Mutex<Vec<(std::time::Instant, DirShareResult)>>,
    > = std::sync::OnceLock::new();
    RESULTS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

const MAX_LOCK_IO_WORKERS: usize = 16;

struct LockIoJob {
    op: LockIoOp,
    root_pending: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
}

struct LockIoWorker {
    tx: std::sync::mpsc::Sender<LockIoJob>,
    in_flight: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stalled: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    last_used_seq: std::sync::atomic::AtomicU64,
}

impl LockIoWorker {
    fn spawn(seq: u64) -> Option<std::sync::Arc<Self>> {
        let (tx, rx) = std::sync::mpsc::channel::<LockIoJob>();
        let in_flight = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let worker_in_flight = std::sync::Arc::clone(&in_flight);
        std::thread::Builder::new()
            .name("cellan-session-lock-io".into())
            .spawn(move || {
                struct WorkerInFlightGuard {
                    worker: std::sync::Arc<std::sync::atomic::AtomicUsize>,
                    root: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
                }
                impl Drop for WorkerInFlightGuard {
                    fn drop(&mut self) {
                        if let Some(root) = self.root.take() {
                            root.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                        }
                        self.worker
                            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                    }
                }
                IN_LOCK_IO_WORKER.with(|f| f.set(true));
                let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
                while let Ok(first) = rx.recv() {
                    {
                        let _done = WorkerInFlightGuard {
                            worker: std::sync::Arc::clone(&worker_in_flight),
                            root: first.root_pending,
                        };
                        execute_lock_io_op(first.op);
                    }
                    while let Ok(next) = rx.try_recv() {
                        let _done = WorkerInFlightGuard {
                            worker: std::sync::Arc::clone(&worker_in_flight),
                            root: next.root_pending,
                        };
                        execute_lock_io_op(next.op);
                    }
                    crate::recalc_sched::collect_current_thread_heap();
                }
            })
            .ok()?;
        Some(std::sync::Arc::new(Self {
            tx,
            in_flight,
            stalled: std::sync::Mutex::new(None),
            last_used_seq: std::sync::atomic::AtomicU64::new(seq),
        }))
    }

    fn send(&self, op: LockIoOp) -> Result<(), LockIoOp> {
        self.send_with_root(op, None)
    }

    fn send_with_root(
        &self,
        op: LockIoOp,
        root_pending: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    ) -> Result<(), LockIoOp> {
        self.in_flight
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if let Some(ref rp) = root_pending {
            rp.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        match self.tx.send(LockIoJob { op, root_pending }) {
            Ok(()) => Ok(()),
            Err(std::sync::mpsc::SendError(unsent)) => {
                if let Some(rp) = unsent.root_pending {
                    rp.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                }
                self.in_flight
                    .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                Err(unsent.op)
            }
        }
    }

    fn is_stalled_now(&self) -> bool {
        let Ok(mut stalled) = self.stalled.lock() else {
            return false;
        };
        if let Some(pending) = stalled.as_ref() {
            match pending.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return true,
                Ok(()) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    *stalled = None;
                }
            }
        }
        false
    }
}

const MAX_LOCK_IO_OVERFLOW_ROUTES: usize = 128;

struct OverflowRoute {
    worker: std::sync::Weak<LockIoWorker>,
    pending: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Default)]
struct LockIoPool {
    workers: std::collections::HashMap<String, std::sync::Arc<LockIoWorker>>,
    overflow_routes: std::collections::HashMap<String, OverflowRoute>,
    next_seq: u64,
}

impl LockIoPool {
    fn dispatch_to_root(pool_mutex: &std::sync::Mutex<Self>, root_key: &str, op: LockIoOp) {
        let send_res = {
            let Ok(mut pool) = pool_mutex.lock() else {
                execute_lock_io_op(op);
                return;
            };
            pool.next_seq = pool.next_seq.wrapping_add(1);
            let seq = pool.next_seq;
            if let Some(worker) = pool.workers.get(root_key).cloned() {
                pool.overflow_routes.remove(root_key);
                worker
                    .last_used_seq
                    .store(seq, std::sync::atomic::Ordering::Relaxed);
                worker.send(op)
            } else if let Some((worker, pending)) =
                pool.overflow_routes.get(root_key).and_then(|route| {
                    let worker = route.worker.upgrade()?;
                    let has_root_pending =
                        route.pending.load(std::sync::atomic::Ordering::Acquire) > 0;
                    // While earlier ops for this root are still queued/running on the old overflow
                    // worker, keep routing to it even if marked stalled after a bounded flush
                    // timeout so later ops for the same root can never overtake earlier ones.
                    // Once `pending == 0`, the root may migrate off a stalled worker or promote.
                    let keep_route = has_root_pending
                        || (!worker.is_stalled_now()
                            && (worker.in_flight.load(std::sync::atomic::Ordering::Acquire) > 0
                                || pool.workers.len() >= MAX_LOCK_IO_WORKERS));
                    keep_route.then(|| (worker, std::sync::Arc::clone(&route.pending)))
                })
            {
                worker
                    .last_used_seq
                    .store(seq, std::sync::atomic::Ordering::Relaxed);
                worker.send_with_root(op, Some(pending))
            } else {
                pool.overflow_routes.remove(root_key);
                if pool.workers.len() >= MAX_LOCK_IO_WORKERS {
                    // Evict the least-recently-used completely idle, non-stalled worker so thread count
                    // stays bounded while preserving strict per-path FIFO ordering.
                    let evict_key = pool
                        .workers
                        .iter()
                        .filter(|(_, w)| {
                            std::sync::Arc::strong_count(w) == 1
                                && w.in_flight.load(std::sync::atomic::Ordering::Acquire) == 0
                                && !w.is_stalled_now()
                        })
                        .min_by_key(|(_, w)| {
                            w.last_used_seq.load(std::sync::atomic::Ordering::Relaxed)
                        })
                        .map(|(k, _)| k.clone());
                    if let Some(k) = evict_key {
                        pool.workers.remove(&k);
                        pool.overflow_routes
                            .retain(|_, route| route.worker.strong_count() > 0);
                    }
                }
                if pool.workers.len() < MAX_LOCK_IO_WORKERS {
                    if let Some(worker) = LockIoWorker::spawn(seq) {
                        let res = worker.send(op);
                        pool.workers.insert(root_key.to_owned(), worker);
                        res
                    } else {
                        Err(op)
                    }
                } else {
                    // All MAX_LOCK_IO_WORKERS roots are simultaneously busy/stalled: deterministically
                    // share a non-stalled worker (never spawning unbounded threads) and record the
                    // route with per-root pending tracking so FIFO order holds across timeouts.
                    let mut healthy: Vec<(String, std::sync::Arc<LockIoWorker>)> = pool
                        .workers
                        .iter()
                        .filter(|(_, w)| !w.is_stalled_now())
                        .map(|(k, w)| (k.clone(), std::sync::Arc::clone(w)))
                        .collect();
                    if healthy.is_empty() {
                        healthy = pool
                            .workers
                            .iter()
                            .map(|(k, w)| (k.clone(), std::sync::Arc::clone(w)))
                            .collect();
                    }
                    healthy.sort_by(|(a, _), (b, _)| a.cmp(b));
                    if let Some((_, worker)) = healthy.get(hash_root_key(root_key) % healthy.len())
                    {
                        if pool.overflow_routes.len() >= MAX_LOCK_IO_OVERFLOW_ROUTES {
                            pool.overflow_routes.retain(|_, route| {
                                route.worker.upgrade().is_some_and(|arc| {
                                    route.pending.load(std::sync::atomic::Ordering::Acquire) > 0
                                        || arc.in_flight.load(std::sync::atomic::Ordering::Acquire)
                                            > 0
                                })
                            });
                        }
                        let pending = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
                        pool.overflow_routes.insert(
                            root_key.to_owned(),
                            OverflowRoute {
                                worker: std::sync::Arc::downgrade(worker),
                                pending: std::sync::Arc::clone(&pending),
                            },
                        );
                        worker
                            .last_used_seq
                            .store(seq, std::sync::atomic::Ordering::Relaxed);
                        worker.send_with_root(op, Some(pending))
                    } else {
                        Err(op)
                    }
                }
            }
        };
        if let Err(unsent) = send_res {
            execute_lock_io_op(unsent);
        }
    }

    fn collect_all(pool_mutex: &std::sync::Mutex<Self>) -> Vec<std::sync::Arc<LockIoWorker>> {
        let Ok(pool) = pool_mutex.lock() else {
            return Vec::new();
        };
        pool.workers.values().cloned().collect()
    }

    fn collect_for_path(
        pool_mutex: &std::sync::Mutex<Self>,
        file: &Path,
    ) -> Vec<std::sync::Arc<LockIoWorker>> {
        let root_key = lock_io_root_key(file);
        let Ok(pool) = pool_mutex.lock() else {
            return Vec::new();
        };
        if let Some(worker) = pool.workers.get(&root_key) {
            return vec![std::sync::Arc::clone(worker)];
        }
        if let Some(worker) = pool
            .overflow_routes
            .get(&root_key)
            .and_then(|route| route.worker.upgrade())
        {
            return vec![worker];
        }
        if pool.workers.len() >= MAX_LOCK_IO_WORKERS {
            let healthy: Vec<_> = pool
                .workers
                .values()
                .filter(|w| !w.is_stalled_now())
                .cloned()
                .collect();
            return if healthy.is_empty() {
                pool.workers.values().cloned().collect()
            } else {
                healthy
            };
        }
        Vec::new()
    }
}

fn lock_io_pool() -> &'static std::sync::Mutex<LockIoPool> {
    static POOL: std::sync::OnceLock<std::sync::Mutex<LockIoPool>> = std::sync::OnceLock::new();
    POOL.get_or_init(|| std::sync::Mutex::new(LockIoPool::default()))
}

fn hash_root_key(key: &str) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in key.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h as usize
}

fn dispatch_lock_io_to_root(root_key: &str, op: LockIoOp) {
    LockIoPool::dispatch_to_root(lock_io_pool(), root_key, op);
}

fn collect_all_lock_io_workers() -> Vec<std::sync::Arc<LockIoWorker>> {
    LockIoPool::collect_all(lock_io_pool())
}

fn collect_lock_io_worker_for_path(file: &Path) -> Vec<std::sync::Arc<LockIoWorker>> {
    LockIoPool::collect_for_path(lock_io_pool(), file)
}

fn execute_lock_io_op(op: LockIoOp) {
    struct PendingWriteGuard {
        tracked: bool,
        path_key: Option<String>,
    }
    impl PendingWriteGuard {
        fn for_lock_file(file: &Path) -> Self {
            Self {
                tracked: true,
                path_key: Some(pending_write_key_for_lock_path(&lock_path(file))),
            }
        }
        fn untargeted() -> Self {
            Self {
                tracked: true,
                path_key: None,
            }
        }
    }
    impl Drop for PendingWriteGuard {
        fn drop(&mut self) {
            if let Some(key) = self.path_key.take() {
                unregister_pending_write_path(&key);
            }
            if self.tracked {
                LOCK_IO_PENDING_WRITES.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            }
        }
    }
    match op {
        LockIoOp::WriteSessionFull {
            file,
            host,
            hosts,
            user,
            session,
            started_ms,
            secret,
            peer_count,
            refresh_election: do_refresh,
        } => {
            let _done = PendingWriteGuard::for_lock_file(&file);
            let _ = write_session_full(
                &file,
                &host,
                &hosts,
                &user,
                &session,
                started_ms,
                &secret,
                peer_count,
            );
            if do_refresh {
                refresh_election(&file, &session);
            }
            invalidate_read_cache(&file);
        }
        LockIoOp::WithdrawHostSession {
            file,
            session,
            after,
        } => {
            let _done = PendingWriteGuard::for_lock_file(&file);
            withdraw_host_session(&file, &session);
            invalidate_read_cache(&file);
            if let Some(cb) = after {
                cb();
            }
        }
        LockIoOp::ReleaseElectionFor { file, session } => {
            let _done = PendingWriteGuard::for_lock_file(&file);
            release_election_for(&file, &session);
            invalidate_read_cache(&file);
        }
        LockIoOp::SetDirMarkedShared {
            doc_uid,
            file,
            enabled,
            wake,
        } => {
            let _done = PendingWriteGuard::untargeted();
            let res = set_dir_marked_shared(&file, enabled);
            invalidate_read_cache(&file);
            if let Ok(mut guard) = dir_share_results().lock() {
                let now = std::time::Instant::now();
                guard.retain(|(at, _)| now.saturating_duration_since(*at) < std::time::Duration::from_secs(30));
                if guard.len() >= 64 {
                    let _ = guard.remove(0);
                }
                guard.push((now, (doc_uid, file, enabled, res)));
                DIR_SHARE_RESULTS_PENDING.store(true, std::sync::atomic::Ordering::Release);
            }
            if let Some(ctx) = wake {
                ctx.request_repaint();
            }
        }
        LockIoOp::RefreshReadCache {
            file,
            generation,
            wake,
        } => {
            let info = read(&file);
            let mut updated = false;
            if let Ok(mut cache) = lock_read_cache().lock() {
                if let Some(entry) = cache.get_mut(&file) {
                    #[cfg(test)]
                    {
                        entry.disk_reads = entry.disk_reads.saturating_add(1);
                    }
                    if entry.generation == generation {
                        entry.info = info;
                        entry.updated_at = Some(std::time::Instant::now());
                        entry.in_flight = false;
                        updated = true;
                    }
                }
            }
            if updated {
                if let Some(ctx) = wake {
                    ctx.request_repaint();
                }
            }
        }
        LockIoOp::WriteJoinBlockedHint { file, client_user } => {
            write_join_blocked_hint(&file, &client_user);
        }
        LockIoOp::ClearJoinBlockedHint { file } => {
            clear_join_blocked_hint(&file);
        }
        LockIoOp::Flush(ack) => {
            let _ = ack.send(());
        }
        #[cfg(test)]
        LockIoOp::TestBlock { entered, release } => {
            let _ = entered.send(());
            let _ = release.recv();
        }
    }
}

fn dispatch_lock_io(op: LockIoOp) {
    let lock_file_key = match &op {
        LockIoOp::WriteSessionFull { file, .. }
        | LockIoOp::WithdrawHostSession { file, .. }
        | LockIoOp::ReleaseElectionFor { file, .. } => {
            Some(pending_write_key_for_lock_path(&lock_path(file)))
        }
        _ => None,
    };
    let tracks_write = lock_file_key.is_some()
        || matches!(op, LockIoOp::SetDirMarkedShared { .. });
    if let Some(ref key) = lock_file_key {
        register_pending_write_path(key);
    }
    if tracks_write {
        LOCK_IO_PENDING_WRITES.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
    let root_key = lock_io_op_root_key(&op).unwrap_or_else(|| "default".to_string());
    dispatch_lock_io_to_root(&root_key, op);
}

/// Immediately invalidate cached `session_lock::read` data for `file` and fence any
/// older in-flight background refresh so stale results can never repopulate the cache.
pub(crate) fn invalidate_read_cache(file: &Path) {
    if !LOCK_READ_CACHE_POPULATED.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let next_gen = LOCK_READ_CACHE_GEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    if let Ok(mut cache) = lock_read_cache().lock() {
        if let Some(entry) = cache.get_mut(file) {
            entry.generation = next_gen;
            entry.updated_at = None;
            entry.info = None;
            entry.in_flight = false;
        }
    }
}

/// Non-blocking cached `session_lock::read` for UI threads:
/// - Never performs disk/SMB I/O on the calling thread;
/// - Serves fresh cached entries within 2 seconds;
/// - Schedules at most one in-flight background refresh per path on the serialized
///   `cellan-session-lock-io` worker and requests an egui repaint when fresh data arrives.
pub(crate) fn read_cached_nonblocking(
    file: &Path,
    wake: Option<&eframe::egui::Context>,
) -> Option<LockInfo> {
    let mut trigger_gen: Option<u64> = None;
    let cached_info = {
        let Ok(mut cache) = lock_read_cache().lock() else {
            return None;
        };
        if let Some(entry) = cache.get_mut(file) {
            let fresh = entry
                .updated_at
                .is_some_and(|t| t.elapsed() < LOCK_READ_CACHE_TTL);
            if !fresh && !entry.in_flight {
                let generation =
                    LOCK_READ_CACHE_GEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                entry.generation = generation;
                entry.in_flight = true;
                trigger_gen = Some(generation);
            }
            entry.info.clone()
        } else {
            if cache.len() >= LOCK_READ_CACHE_MAX_ENTRIES {
                if let Some(evict_key) = cache
                    .iter()
                    .min_by_key(|(_, e)| e.updated_at)
                    .map(|(k, _)| k.clone())
                {
                    cache.remove(&evict_key);
                }
            }
            let generation =
                LOCK_READ_CACHE_GEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            cache.insert(
                file.to_path_buf(),
                LockReadCacheEntry {
                    updated_at: None,
                    info: None,
                    in_flight: true,
                    generation,
                    #[cfg(test)]
                    disk_reads: 0,
                },
            );
            LOCK_READ_CACHE_POPULATED.store(true, std::sync::atomic::Ordering::Release);
            trigger_gen = Some(generation);
            None
        }
    };
    if let Some(generation) = trigger_gen {
        dispatch_lock_io(LockIoOp::RefreshReadCache {
            file: file.to_path_buf(),
            generation,
            wake: wake.cloned(),
        });
    }
    cached_info
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn enqueue_write_session_full(
    file: PathBuf,
    host: String,
    hosts: Vec<String>,
    user: String,
    session: String,
    started_ms: u64,
    secret: String,
    peer_count: Option<u32>,
    refresh_election: bool,
) {
    invalidate_read_cache(&file);
    dispatch_lock_io(LockIoOp::WriteSessionFull {
        file,
        host,
        hosts,
        user,
        session,
        started_ms,
        secret,
        peer_count,
        refresh_election,
    });
}

pub(crate) fn enqueue_withdraw_host_session(file: PathBuf, session: String) {
    invalidate_read_cache(&file);
    dispatch_lock_io(LockIoOp::WithdrawHostSession {
        file,
        session,
        after: None,
    });
}

pub(crate) fn enqueue_withdraw_host_session_then(
    file: PathBuf,
    session: String,
    after: Box<dyn FnOnce() + Send>,
) {
    invalidate_read_cache(&file);
    dispatch_lock_io(LockIoOp::WithdrawHostSession {
        file,
        session,
        after: Some(after),
    });
}

pub(crate) fn enqueue_release_election_for(file: PathBuf, session: String) {
    invalidate_read_cache(&file);
    dispatch_lock_io(LockIoOp::ReleaseElectionFor { file, session });
}

pub(crate) fn enqueue_set_dir_marked_shared(
    doc_uid: u64,
    file: PathBuf,
    enabled: bool,
    wake: Option<eframe::egui::Context>,
) {
    invalidate_read_cache(&file);
    dispatch_lock_io(LockIoOp::SetDirMarkedShared {
        doc_uid,
        file,
        enabled,
        wake,
    });
}

pub(crate) fn has_pending_dir_share_results() -> bool {
    DIR_SHARE_RESULTS_PENDING.load(std::sync::atomic::Ordering::Acquire)
}

pub(crate) fn take_dir_share_results_matching(
    matches_doc: impl Fn(u64) -> bool,
) -> Vec<DirShareResult> {
    if !has_pending_dir_share_results() {
        return Vec::new();
    }
    let Ok(mut guard) = dir_share_results().lock() else {
        return Vec::new();
    };
    if guard.is_empty() {
        DIR_SHARE_RESULTS_PENDING.store(false, std::sync::atomic::Ordering::Release);
        return Vec::new();
    }
    let now = std::time::Instant::now();
    let mut out = Vec::new();
    let mut remaining = Vec::with_capacity(guard.len());
    for (at, item) in guard.drain(..) {
        if matches_doc(item.0) {
            out.push(item);
        } else if now.saturating_duration_since(at) < std::time::Duration::from_secs(30) {
            remaining.push((at, item));
        }
    }
    DIR_SHARE_RESULTS_PENDING.store(!remaining.is_empty(), std::sync::atomic::Ordering::Release);
    *guard = remaining;
    out
}

pub(crate) fn enqueue_write_join_blocked_hint(file: PathBuf, client_user: String) {
    dispatch_lock_io(LockIoOp::WriteJoinBlockedHint { file, client_user });
}

pub(crate) fn enqueue_clear_join_blocked_hint(file: PathBuf) {
    dispatch_lock_io(LockIoOp::ClearJoinBlockedHint { file });
}

/// Longest a UI-thread caller waits for queued lock-file I/O.
const UI_FLUSH_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

fn flush_workers_bounded(workers: &[std::sync::Arc<LockIoWorker>]) -> bool {
    if workers.is_empty() {
        return true;
    }
    let mut all_flushed = true;
    let mut waiting = Vec::with_capacity(workers.len());
    for worker in workers {
        if worker.is_stalled_now() {
            all_flushed = false;
            continue;
        }
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        if worker.send(LockIoOp::Flush(ack_tx)).is_ok() {
            waiting.push((std::sync::Arc::clone(worker), ack_rx));
        }
    }
    if waiting.is_empty() {
        return all_flushed;
    }
    let deadline = std::time::Instant::now() + UI_FLUSH_WAIT;
    for (worker, ack_rx) in waiting {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = ack_rx.recv_timeout(rem) {
            if let Ok(mut stalled) = worker.stalled.lock() {
                if stalled.is_none() {
                    *stalled = Some(ack_rx);
                }
            }
            all_flushed = false;
        }
    }
    all_flushed
}

fn flush_workers_timeout(
    workers: &[std::sync::Arc<LockIoWorker>],
    timeout: std::time::Duration,
) -> bool {
    if workers.is_empty() {
        return true;
    }
    let mut waiting = Vec::with_capacity(workers.len());
    for worker in workers {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        if worker.send(LockIoOp::Flush(ack_tx)).is_ok() {
            waiting.push(ack_rx);
        }
    }
    let deadline = std::time::Instant::now() + timeout;
    let mut all_ok = true;
    for ack_rx in waiting {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = ack_rx.recv_timeout(rem) {
            all_ok = false;
        }
    }
    all_ok
}

/// UI-thread variant of [`flush_io_queue_timeout`]. A disconnected share can block its own
/// per-root worker inside a system call for minutes. After one timed-out wait, that root is marked
/// stalled so later calls do not repeat the wait, while every healthy share/volume root continues
/// to flush cleanly in parallel.
pub(crate) fn flush_io_queue_bounded() -> bool {
    let workers = collect_all_lock_io_workers();
    flush_workers_bounded(&workers)
}

/// Flush only the `LOCK_IO` worker owning `file`'s share/volume root with UI-bounded timeout,
/// so a stalled SMB share on another tab never blocks or delays flushing a healthy workbook.
pub(crate) fn flush_io_queue_bounded_for_path(file: &Path) -> bool {
    let workers = collect_lock_io_worker_for_path(file);
    flush_workers_bounded(&workers)
}

/// Wait up to `timeout` for previously enqueued `session_lock` I/O on `file`'s share/volume root.
pub(crate) fn flush_io_queue_for_path_timeout(
    file: &Path,
    timeout: std::time::Duration,
) -> bool {
    let workers = collect_lock_io_worker_for_path(file);
    flush_workers_timeout(&workers, timeout)
}

/// Wait until all previously enqueued `session_lock` background I/O operations across all roots
/// have finished. Unbounded, so tests only: production code must use a bounded variant.
#[cfg(test)]
pub(crate) fn flush_io_queue() {
    let workers = collect_all_lock_io_workers();
    let mut waiting = Vec::with_capacity(workers.len());
    for worker in workers {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        if worker.send(LockIoOp::Flush(ack_tx)).is_ok() {
            waiting.push(ack_rx);
        }
    }
    for ack_rx in waiting {
        let _ = ack_rx.recv();
    }
}

/// Wait up to `timeout` for all previously enqueued `session_lock` background I/O operations
/// to complete. Returns `true` if flushed (or no worker started), `false` on timeout.
pub(crate) fn flush_io_queue_timeout(timeout: std::time::Duration) -> bool {
    let workers = collect_all_lock_io_workers();
    flush_workers_timeout(&workers, timeout)
}

#[cfg(test)]
pub(crate) fn read_cache_disk_reads_for_path_for_test(file: &Path) -> u64 {
    lock_read_cache()
        .lock()
        .ok()
        .and_then(|c| c.get(file).map(|e| e.disk_reads))
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) fn clear_read_cache_for_test(file: &Path) {
    if let Ok(mut cache) = lock_read_cache().lock() {
        cache.remove(file);
    }
}

#[cfg(test)]
mod election_state_machine;

#[cfg(test)]
mod sidecar_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = crate::test_env::scratch("lock-test");
        std::fs::create_dir_all(&d).unwrap();
        d.join(name)
    }

    #[test]
    fn lock_path_sits_next_to_workbook() {
        let p = lock_path(Path::new("Z:/共享/月度.xlsx"));
        assert_eq!(p.file_name().unwrap().to_string_lossy(), ".~sheetflow-月度.xlsx.lock");
        assert_eq!(p.parent().unwrap(), Path::new("Z:/共享/.~CELLAN"));
    }

    #[test]
    fn write_then_read_roundtrip() {
        let f = tmp("book.xlsx");
        std::fs::write(&f, b"x").unwrap();
        write(&f, "192.168.1.5:7878", "张三").unwrap();
        let info = read(&f).expect("读得到");
        assert_eq!(info.host, "192.168.1.5:7878");
        assert_eq!(info.user, "张三");
        assert_eq!(info.file, "book.xlsx");
        assert!(is_fresh(&info), "刚写的心跳应该是新鲜的");
        assert!(is_mine(&info), "自己写的卡应当认得出");
        remove(&f);
        assert!(read(&f).is_none(), "撤卡后读不到");
    }

    #[test]
    fn stale_beat_is_not_fresh() {
        let f = tmp("old.xlsx");
        std::fs::write(&f, b"x").unwrap();
        ensure_sidecar_dir(&f).unwrap();
        let text = format!(
            "version=1
file=old.xlsx
host=10.0.0.2:7878
user=李四
machine=X
pid=1
beat={}
",
            now_secs().saturating_sub(STALE_SECS + 5)
        );
        std::fs::write(lock_path(&f), text).unwrap();
        let info = read(&f).unwrap();
        assert!(!is_fresh(&info), "超过 {} 秒就不该再去找这个地址", STALE_SECS);
        remove(&f);
    }

    #[test]
    fn election_is_exclusive_and_releasable() {
        let f = tmp("elect.xlsx");
        std::fs::write(&f, b"x").unwrap();
        let _ = release_election(&f);
        assert!(claim_election(&f), "第一个客户端应抢到选主");
        assert!(!claim_election(&f), "第二个客户端不应再抢到");
        release_election(&f);
        assert!(claim_election(&f), "释放后可以重新抢");
        release_election(&f);
    }

    #[test]
    fn network_and_cloud_sync_paths_detected_and_share_marker_works() {
        assert!(is_network_path(Path::new(r"\\NAS01\财务部\2026预算.xlsx")));
        assert!(is_network_path(Path::new("C:/Users/Alice/OneDrive/预算.xlsx")));
        assert!(is_network_path(Path::new("D:/SynologyDrive/部门台账/回款.xlsx")));
        assert!(is_network_path(Path::new("E:/我的坚果云/协同表.xlsx")));
        assert!(is_network_path(Path::new("E:/WPS网盘/项目排期.xlsx")));
        assert!(!is_network_path(Path::new("D:/本地个人文档/草稿.xlsx")));

        let sub = crate::test_env::scratch("share-marker-test");
        std::fs::create_dir_all(&sub).unwrap();
        let f = sub.join("team.xlsx");
        std::fs::write(&f, b"x").unwrap();
        set_dir_marked_shared(&f, false).unwrap();
        assert!(!is_dir_marked_shared(&f));
        set_dir_marked_shared(&f, true).unwrap();
        assert!(is_dir_marked_shared(&f));
        assert!(is_network_path(&f), "标记了 .cellan-share 的目录必须被识别为协同目录");
        set_dir_marked_shared(&f, false).unwrap();
        assert!(!is_dir_marked_shared(&f));
    }

    #[test]
    fn session_id_validation_blocks_path_traversal_and_crlf_injection() {
        let dir = crate::test_env::scratch("session-lock-sec");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("doc.xlsx");
        std::fs::write(&f, b"x").unwrap();
        ensure_sidecar_dir(&f).unwrap();

        // Malicious session id with path traversal in lock file must be rejected
        let evil = format!(
            "version=1\nfile=doc.xlsx\nhost=127.0.0.1:7878\nuser=evil\nmachine=M\npid=1\nbeat={}\nsession=../../outside\n",
            now_secs()
        );
        std::fs::write(lock_path(&f), evil).unwrap();
        assert!(read(&f).is_none(), "path traversal session id must be rejected");

        // try_claim_dead_session with traversal session id must NOT create files outside dir
        assert!(try_claim_dead_session(&f, "../../outside_dead").is_none());
        assert!(!dir.parent().unwrap().join("outside_dead").exists());

        // Oversized lock file must be rejected cleanly
        std::fs::write(lock_path(&f), "a".repeat(32 * 1024)).unwrap();
        assert!(read(&f).is_none(), "oversized lock file must be rejected");

        // CR/LF injection in user/host must be sanitized on write
        let _ = std::fs::remove_file(lock_path(&f));
        write_session(&f, "127.0.0.1:7878\nhost=evil:9999", "张三\nuser=冒充", "sess_ok_1", 100).unwrap();
        let info = read(&f).expect("sanitized lock must parse");
        assert!(!info.host.contains('\n'));
        assert!(!info.user.contains('\n'));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn share_invite_code_format_and_smart_parser_handle_chat_messages_and_plain_ips() {
        let code = new_invite_code().unwrap();
        assert_eq!(code.len(), 12);
        assert!(code.chars().all(|c| !"0O1I".contains(c) && c.is_ascii_alphanumeric()));

        let msg = format_share_invite_message("报价表.xlsx", "192.168.3.232:7878", &code);
        assert!(msg.contains("报价表.xlsx"));
        assert!(msg.contains("不共享本地文件夹"));
        assert!(!msg.contains("同事"));
        let parsed = parse_share_invite(&msg).expect("should extract invite from full Chinese chat message");
        assert_eq!(parsed, ("192.168.3.232:7878".to_string(), Some(code.clone())));

        assert_eq!(
            parse_share_invite("邀请链接：CELLAN://192.168.1.9:7880#ABC987。"),
            Some(("192.168.1.9:7880".to_string(), Some("ABC987".to_string())))
        );
        assert_eq!(
            parse_share_invite("cellan://10.0.0.5:7878?k=PASS42"),
            Some(("10.0.0.5:7878".to_string(), Some("PASS42".to_string())))
        );
        assert_eq!(
            parse_share_invite("192.168.3.232:7878#MYCODE"),
            Some(("192.168.3.232:7878".to_string(), Some("MYCODE".to_string())))
        );
        assert_eq!(
            parse_share_invite("192.168.3.232:7878"),
            Some(("192.168.3.232:7878".to_string(), None))
        );
        assert_eq!(parse_share_invite("   "), None);
        assert_eq!(parse_share_invite("不是合法邀请"), None);
        assert_eq!(parse_share_invite("hello world"), None);
        assert_eq!(parse_share_invite("https://example.com"), None);
    }

    #[test]
    fn share_invite_roundtrips_passwords_with_spaces_and_trailing_punctuation() {
        // 纯 ASCII、普通中文及字面量 %41 均保持原样 #口令格式，确保与 1.90 旧版双向互通
        assert_eq!(
            format_share_link("192.168.1.20:7878", "7K9M2PX4Q8NR"),
            "cellan://192.168.1.20:7878#7K9M2PX4Q8NR"
        );
        assert_eq!(
            format_share_link("192.168.1.20:7878", "财务部"),
            "cellan://192.168.1.20:7878#财务部"
        );
        assert_eq!(
            format_share_link("192.168.1.20:7878", "%41"),
            "cellan://192.168.1.20:7878#%41"
        );
        assert_eq!(
            format_share_link("192.168.1.20:7878", "team#2"),
            "cellan://192.168.1.20:7878#team#2"
        );
        assert_eq!(
            format_share_link("192.168.1.20:7878", "Q?3"),
            "cellan://192.168.1.20:7878#Q?3"
        );
        assert_eq!(
            format_share_link("192.168.1.20:7878", "a?kp=1"),
            "cellan://192.168.1.20:7878#a?kp=1"
        );
        // 旧版 1.90 发出的 #口令 / ?k=口令 不会被误做百分号解码，且含 #/? 同样双向兼容
        assert_eq!(
            parse_share_invite("cellan://192.168.1.20:7878#%41"),
            Some(("192.168.1.20:7878".to_string(), Some("%41".to_string())))
        );
        assert_eq!(
            parse_share_invite("cellan://192.168.1.20:7878?k=%41"),
            Some(("192.168.1.20:7878".to_string(), Some("%41".to_string())))
        );
        assert_eq!(
            parse_share_invite("cellan://192.168.1.20:7878#team#2"),
            Some(("192.168.1.20:7878".to_string(), Some("team#2".to_string())))
        );
        assert_eq!(
            parse_share_invite("cellan://192.168.1.20:7878#Q?3"),
            Some(("192.168.1.20:7878".to_string(), Some("Q?3".to_string())))
        );
        assert_eq!(
            parse_share_invite("cellan://192.168.1.20:7878#a?kp=1"),
            Some(("192.168.1.20:7878".to_string(), Some("a?kp=1".to_string())))
        );
        assert_eq!(
            parse_share_invite("邀请你协作：cellan://192.168.1.20:7878#财务部。"),
            Some(("192.168.1.20:7878".to_string(), Some("财务部".to_string())))
        );

        for pw in [
            "财务 二组",
            "财务。",
            "2026 Q4（审定）。",
            "a%41 b",
            "a%20b#c)?！",
            "pass with   spaces!",
        ] {
            let link = format_share_link("192.168.3.10:7878", pw);
            assert!(
                link.contains("?kp="),
                "含空白/特殊字符/句末标点的口令 {pw:?} 应走 ?kp= 编码，实际：{link}"
            );
            let msg = format_share_invite_message("资产负债表.xlsx", "192.168.3.10:7878", pw);
            let parsed = parse_share_invite(&msg)
                .unwrap_or_else(|| panic!("应成功解析包含口令 {pw:?} 的邀请消息：{msg}"));
            assert_eq!(
                parsed,
                ("192.168.3.10:7878".to_string(), Some(pw.to_string())),
                "口令 {pw:?} 往返后不得被截断或改写"
            );

            // 聊天软件在链接末尾紧贴中文句号时仍应准确还原原口令
            let wrapped = format!("请加入：{link}。");
            assert_eq!(
                parse_share_invite(&wrapped),
                Some(("192.168.3.10:7878".to_string(), Some(pw.to_string())))
            );
        }

        // 手工直接输入裸 IP:端口#口令（含空格、中文句号或 %41）同样原样保留
        assert_eq!(
            parse_share_invite("192.168.3.10:7878#财务 二组"),
            Some(("192.168.3.10:7878".to_string(), Some("财务 二组".to_string())))
        );
        assert_eq!(
            parse_share_invite("192.168.3.10:7878#财务。"),
            Some(("192.168.3.10:7878".to_string(), Some("财务。".to_string())))
        );
        assert_eq!(
            parse_share_invite("192.168.3.10:7878#%41"),
            Some(("192.168.3.10:7878".to_string(), Some("%41".to_string())))
        );
    }

    fn backdate_mtime(path: &Path, secs: u64) {
        unhide_before_replace(path);
        let past = std::time::SystemTime::now()
            .checked_sub(std::time::Duration::from_secs(secs))
            .unwrap_or(std::time::UNIX_EPOCH);
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(past).unwrap();
        drop(f);
        hide_sidecar(path);
    }

    #[test]
    fn live_host_election_never_stolen_despite_stale_beat_and_old_mtime() {
        let dir = crate::test_env::scratch("lock-live-protect");
        let f = dir.join("shared.xlsx");
        std::fs::write(&f, b"x").unwrap();
        ensure_sidecar_dir(&f).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let stale_beat = now_secs().saturating_sub(STALE_SECS + 45);

        // 模拟 +60s 墙钟偏差或宿主切标签休眠导致 .lock / .elect 心跳与 mtime 均已超时
        let lock_body = format!(
            "version=2\nfile=shared.xlsx\nhost={addr}\nuser=张三\nmachine=HOSTA\npid=42\nbeat={stale_beat}\nsession=sess-A\nstarted_ms=1000\npeers=2\n"
        );
        std::fs::write(lock_path(&f), lock_body).unwrap();
        backdate_mtime(&lock_path(&f), STALE_SECS + 45);

        let elect_body = format!("machine=HOSTA\npid=42\nbeat={stale_beat}\nsession=sess-A\n");
        std::fs::write(elect_path(&f), elect_body).unwrap();
        backdate_mtime(&elect_path(&f), STALE_SECS + 45);

        let info = read(&f).expect("应可读到旧心跳占用卡");
        assert!(!is_fresh(&info), "墙钟比对下该占用卡看起来已过期");
        assert_eq!(
            probe_host(&info),
            HostLiveness::Reachable,
            "TCP 可达的活宿主必须判定 Reachable（不受墙钟偏移影响）"
        );

        assert!(
            !claim_election_takeover(&f, "sess-C", None),
            "绝不能从 TCP 可达的活宿主手里抢走 .elect"
        );
        assert!(
            !claim_election_takeover(&f, "sess-C", Some("sess-A")),
            "即使调用方误以为原宿主已死，只要 TCP 可达也绝不能抢走 .elect"
        );
        assert_eq!(
            read_election(&f).map(|e| e.0),
            Some("sess-A".to_string()),
            ".elect 归属必须保持为活宿主 sess-A"
        );

        // 即使 .elect 残留了另一个过期会话，只要当前 .lock 对应活宿主可达，也绝不能抢占开第二个房间
        let old_elect = format!("machine=OLD\npid=1\nbeat={stale_beat}\nsession=sess-old\n");
        std::fs::write(elect_path(&f), old_elect).unwrap();
        backdate_mtime(&elect_path(&f), STALE_SECS + 45);
        assert!(
            !claim_election_takeover(&f, "sess-C", None),
            "目录中存在 TCP 可达活宿主时，即使 .elect 会话号不同也不得抢占"
        );

        // 恢复为 sess-A 并让活宿主真正下线（释放 TCP 监听），验证接任者能够立即正常接管
        let elect_a = format!("machine=HOSTA\npid=42\nbeat={stale_beat}\nsession=sess-A\n");
        std::fs::write(elect_path(&f), elect_a).unwrap();
        drop(listener);
        assert_eq!(
            probe_host(&info),
            HostLiveness::Dead,
            "宿主关闭端口后应立即识别为 Dead"
        );
        assert!(
            claim_election_takeover(&f, "sess-C", Some("sess-A")),
            "原宿主真正死亡后应允许接任者抢占 .elect"
        );
        assert_eq!(read_election(&f).map(|e| e.0), Some("sess-C".to_string()));
        assert!(
            !dead_claim_path(&f, "sess-A").unwrap().exists(),
            "接任完成后应清理 .dead 临时锁文件"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clock_skew_plus_minus_60s_and_empty_elect_race_handled_via_fs_clock() {
        let dir = crate::test_env::scratch("lock-clock-skew");
        let f = dir.join("race.xlsx");
        std::fs::write(&f, b"x").unwrap();
        ensure_sidecar_dir(&f).unwrap();

        // 1. 宿主 A 时钟慢 60 秒刚创建 .elect（尚未写出 .lock）：文件系统年龄为 0s，绝不可被抢占
        let slow_beat = now_secs().saturating_sub(60);
        std::fs::write(
            elect_path(&f),
            format!("machine=SLOW\npid=10\nbeat={slow_beat}\nsession=sess-slow\n"),
        )
        .unwrap();
        assert!(
            !claim_election_takeover(&f, "sess-fast", None),
            "刚创建的 .elect 即使 beat 落后本机 60s（慢时钟）也绝不能被抢占"
        );
        assert_eq!(
            read_election(&f).map(|e| e.0),
            Some("sess-slow".to_string())
        );

        // 2. 并发 create_new_hidden 刚落地 0 字节尚未写完正文：同样不可被误判过期抢占
        std::fs::write(elect_path(&f), b"").unwrap();
        assert!(
            !claim_election_takeover(&f, "sess-fast", None),
            "刚创建的 0 字节 .elect 不可被立即抢占"
        );

        // 3. 宿主时钟快 60 秒（beat 在未来）但 30 秒前已崩溃：文件系统年龄 > STALE_SECS，应能及时回收
        let future_beat = now_secs().saturating_add(60);
        std::fs::write(
            elect_path(&f),
            format!("machine=FAST\npid=11\nbeat={future_beat}\nsession=sess-fast-dead\n"),
        )
        .unwrap();
        backdate_mtime(&elect_path(&f), STALE_SECS + 10);
        assert!(
            claim_election_takeover(&f, "sess-new", None),
            "崩溃宿主即使墙钟快 60s，超过 STALE_SECS 未续期后也应按文件系统时钟及时回收"
        );
        assert_eq!(
            read_election(&f).map(|e| e.0),
            Some("sess-new".to_string())
        );

        // The next scenario starts a separate live room. Close the freshly
        // elected session from case 3 before publishing the case-4 fixture.
        release_election_for(&f, "sess-new");
        // 4. refresh_election：若 .lock 归属本宿主但 .elect 残留已过期外部崩溃会话，应自动回收重建
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        write_session_full(&f, &addr, &[], "宿主A", "sess-live", 1000, "", Some(2)).unwrap();
        std::fs::write(
            elect_path(&f),
            format!("machine=CRASH\npid=99\nbeat={slow_beat}\nsession=sess-crashed\n"),
        )
        .unwrap();
        backdate_mtime(&elect_path(&f), STALE_SECS + 15);
        refresh_election(&f, "sess-live");
        assert_eq!(
            read_election(&f).map(|e| e.0),
            Some("sess-live".to_string()),
            "活宿主 refresh_election 应回收已过期的外部崩溃 .elect"
        );
        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_multi_nic_probe_returns_fast_despite_dead_virtual_nics() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = listener.local_addr().unwrap().to_string();
        // 前面放 2 个 RFC1918 不可达黑洞地址（绕开本机代理 TUN，顺序探测将等待 2400ms），末尾放可达地址
        let info = LockInfo {
            legacy_path: false,
            file: "book.xlsx".into(),
            host: "10.255.255.1:7878".into(),
            hosts: vec![
                "10.255.255.1:7878".into(),
                "10.255.255.2:7878".into(),
                live_addr.clone(),
            ],
            user: "李四".into(),
            machine: "M".into(),
            pid: 1,
            beat: now_secs().saturating_sub(STALE_SECS + 60), // 故意制造过期 beat
            session: "s-multi".into(),
            started_ms: 1000,
            secret: String::new(),
            peer_count: Some(2),
            protocol_gen: None,
            min_protocol_gen: None,
        };

        let t0 = std::time::Instant::now();
        assert_eq!(probe_host(&info), HostLiveness::Reachable);
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(700),
            "并行探活应首通即返回，实际耗时 {:?}",
            t0.elapsed()
        );

        let spec = info.join_spec();
        let t1 = std::time::Instant::now();
        assert!(probe_addr(&spec));
        assert!(
            t1.elapsed() < std::time::Duration::from_millis(700),
            "probe_addr 并行探活应首通即返回，实际耗时 {:?}",
            t1.elapsed()
        );

        // 释放监听后：即使混有代理 TUN 虚拟地址 198.18.0.1，也必须忽略 TUN 并立刻判 Dead
        drop(listener);
        let dead_info = LockInfo {
            host: live_addr.clone(),
            hosts: vec![live_addr, "198.18.0.1:7878".into()],
            beat: now_secs(),
            ..info
        };
        assert_eq!(probe_host(&dead_info), HostLiveness::Dead);
    }

    #[test]
    fn sort_candidate_ipv4s_prefers_routed_lan_over_virtual_and_tun_adapters() {
        use std::net::Ipv4Addr;
        // 1. 企业 10.x 路由局域网 + VMware 192.168.126.1 / VirtualBox 192.168.56.1 / WSL 172.24.160.1
        let ordered = sort_candidate_ipv4s(
            vec![Ipv4Addr::new(10, 10, 2, 50)],
            vec![
                Ipv4Addr::new(192, 168, 126, 1),
                Ipv4Addr::new(192, 168, 56, 1),
                Ipv4Addr::new(172, 24, 160, 1),
                Ipv4Addr::new(10, 10, 2, 50),
            ],
        );
        assert_eq!(ordered[0], Ipv4Addr::new(10, 10, 2, 50));

        // 2. 192.168.1.50 路由局域网 + Clash TUN 198.18.0.1（即便 TUN 也命中默认路由，仍须排最后）
        let ordered = sort_candidate_ipv4s(
            vec![Ipv4Addr::new(198, 18, 0, 1), Ipv4Addr::new(192, 168, 1, 50)],
            vec![Ipv4Addr::new(100, 88, 1, 2)],
        );
        assert_eq!(ordered[0], Ipv4Addr::new(192, 168, 1, 50));
        assert_eq!(*ordered.last().unwrap(), Ipv4Addr::new(198, 18, 0, 1));

        // 3. 双物理网卡 + VMware 虚拟网关：主路由第一、副物理网段第二、虚拟 .1 靠后
        let ordered = sort_candidate_ipv4s(
            vec![Ipv4Addr::new(192, 168, 1, 50)],
            vec![
                Ipv4Addr::new(192, 168, 80, 1),
                Ipv4Addr::new(192, 168, 2, 50),
            ],
        );
        assert_eq!(
            ordered,
            vec![
                Ipv4Addr::new(192, 168, 1, 50),
                Ipv4Addr::new(192, 168, 2, 50),
                Ipv4Addr::new(192, 168, 80, 1),
            ]
        );
    }

    #[test]
    fn tiebreak_with_peers_prefers_larger_room_and_stays_antisymmetric_with_v195() {
        let make_lock = |started_ms: u64, session: &str, peer_count: Option<u32>| LockInfo {
            legacy_path: false,
            file: "book.xlsx".into(),
            host: "127.0.0.1:7878".into(),
            hosts: vec!["127.0.0.1:7878".into()],
            user: "U".into(),
            machine: "M".into(),
            pid: 1,
            beat: now_secs(),
            session: session.into(),
            started_ms,
            secret: String::new(),
            peer_count,
            protocol_gen: None,
            min_protocol_gen: None,
        };

        // 双方均为新版：2 人房（即使时钟快导致 started_ms 更大）必胜 1 人房，且严格反对称
        let room_2 = make_lock(2000, "sess-b", Some(2));
        let room_1 = make_lock(1000, "sess-a", Some(1));
        assert!(wins_tiebreak_with_peers(2000, "sess-b", Some(2), &room_1));
        assert!(!wins_tiebreak_with_peers(1000, "sess-a", Some(1), &room_2));

        // 双方人数相等：退回 (started_ms, session) 严格全序
        let equal_a = make_lock(1000, "sess-b", Some(2));
        let equal_b = make_lock(2000, "sess-a", Some(2));
        assert!(wins_tiebreak_with_peers(1000, "sess-b", Some(2), &equal_b));
        assert!(!wins_tiebreak_with_peers(2000, "sess-a", Some(2), &equal_a));

        // 与 v1.95 互通（对端 peer_count == None）：严格退回 wins_tiebreak，确保与 v1.95 裁决互补绝不死锁
        let legacy_earlier = make_lock(1000, "sess-legacy", None);
        let new_later = make_lock(2000, "sess-new", Some(3));
        let new_wins = wins_tiebreak_with_peers(2000, "sess-new", Some(3), &legacy_earlier);
        let legacy_wins = wins_tiebreak(1000, "sess-legacy", &new_later);
        assert!(!new_wins);
        assert!(legacy_wins);
        assert_ne!(new_wins, legacy_wins, "新版与 v1.95 裁决必须严格互补");

        // Some(0) 归一化为 None，同样回退 wins_tiebreak
        let zero_peers = make_lock(1000, "sess-z", Some(0));
        assert!(!wins_tiebreak_with_peers(2000, "sess-new", Some(2), &zero_peers));
        assert!(wins_tiebreak_with_peers(1000, "sess-z", Some(0), &new_later));
    }

    #[test]
    fn lock_format_backwards_compatible_with_v195_and_optional_peers() {
        let dir = crate::test_env::scratch("lock-v195-compat");
        let f = dir.join("compat.xlsx");
        std::fs::write(&f, b"x").unwrap();
        ensure_sidecar_dir(&f).unwrap();

        // 1. 解析纯 v1.95 卡片（无 peers= 键）
        let v195_text = format!(
            "version=2\nfile=compat.xlsx\nhost=192.168.1.8:7878\nuser=老版本\nmachine=PC1\npid=123\nbeat={}\nhosts=192.168.1.8:7878,10.0.0.8:7878\nsession=sess-v195\nstarted_ms=5555\nsecret=abc123\n",
            now_secs()
        );
        std::fs::write(lock_path(&f), v195_text).unwrap();
        let parsed = read(&f).expect("v1.95 占用卡应完整解析");
        assert_eq!(parsed.host, "192.168.1.8:7878");
        assert_eq!(parsed.hosts.len(), 2);
        assert_eq!(parsed.session, "sess-v195");
        assert_eq!(parsed.started_ms, 5555);
        assert_eq!(parsed.secret, "abc123");
        assert_eq!(parsed.peer_count, None);

        // 2. 新版 write_session_full 写出 peers=3，保留全部 v1.95 既有键且可往返读取
        write_session_full(
            &f,
            "192.168.1.9:7878",
            &["192.168.1.9:7878".into(), "10.0.0.9:7878".into()],
            "新版本",
            "sess-new",
            6666,
            "sec999",
            Some(3),
        )
        .unwrap();
        let raw = std::fs::read_to_string(lock_path(&f)).unwrap();
        for expected in [
            "version=2\n",
            "file=compat.xlsx\n",
            "host=192.168.1.9:7878\n",
            "hosts=192.168.1.9:7878,10.0.0.9:7878\n",
            "session=sess-new\n",
            "started_ms=6666\n",
            "secret=sec999\n",
            "peers=3\n",
        ] {
            assert!(raw.contains(expected), "缺少键 {expected:?}，原文：\n{raw}");
        }
        let roundtrip = read(&f).unwrap();
        assert_eq!(roundtrip.peer_count, Some(3));

        // 3. write_session_with_hosts（兼容入口）不写 peers=，读回 None
        write_session_with_hosts(
            &f,
            "192.168.1.9:7878",
            &["192.168.1.9:7878".into()],
            "兼容",
            "sess-compat",
            7777,
            "",
        )
        .unwrap();
        let raw2 = std::fs::read_to_string(lock_path(&f)).unwrap();
        assert!(!raw2.contains("peers="));
        assert_eq!(read(&f).unwrap().peer_count, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn smb_atomic_write_and_read_retry_through_transient_sharing_violations() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = crate::test_env::scratch("lock-smb-retry");
        let f = dir.join("busy.xlsx");
        std::fs::write(&f, b"x").unwrap();
        write_session_full(&f, "127.0.0.1:7878", &[], "初始", "sess-1", 100, "", Some(1)).unwrap();

        // 1. 模拟 Windows SMB 对端短暂独占锁住 .lock（60ms 后释放），atomic_write_text 应重试成功且不残留 .tmp
        let lp = lock_path(&f);
        let exclusive = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&lp)
            .unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            drop(exclusive);
        });
        write_session_full(&f, "127.0.0.1:7879", &[], "更新后", "sess-1", 100, "", Some(3))
            .expect("短暂共享冲突后 atomic_write_text 应重试成功");
        releaser.join().unwrap();

        let info = read(&f).expect("更新后应可读");
        assert_eq!(info.host, "127.0.0.1:7879");
        assert_eq!(info.user, "更新后");
        assert_eq!(info.peer_count, Some(3));
        let leftover_tmps: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .chain(std::fs::read_dir(sidecar_dir(&f)).unwrap())
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmps.is_empty(), "不应残留任何 .tmp 文件：{leftover_tmps:?}");

        // 2. 模拟写入瞬间短暂独占（50ms 后释放），read() 应重试成功而非误判 None
        let exclusive2 = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&lp)
            .unwrap();
        let releaser2 = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(exclusive2);
        });
        let info2 = read(&f).expect("短暂共享冲突后 read 应重试成功而非返回 None");
        releaser2.join().unwrap();
        assert_eq!(info2.host, "127.0.0.1:7879");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_verbatim_paths_and_smb_share_matching_and_fw_hint_clock_skew() {
        // Verbatim UNC 应识别为网络路径；Verbatim 本地路径与无盘符相对路径绝不误判为网络路径
        assert!(is_network_path(Path::new(r"\\?\UNC\NAS01\财务部\2026预算.xlsx")));
        assert!(!is_network_path(Path::new(r"\\?\D:\本地个人文档\草稿.xlsx")));
        assert!(!is_network_path(Path::new("budget.xlsx")));

        let shares = vec![r"d:\shared".to_string(), r"e:".to_string()];
        assert!(path_matches_smb_share_list(
            Path::new(r"\\?\D:\Shared\sub\book.xlsx"),
            &shares
        ));
        assert!(path_matches_smb_share_list(
            Path::new("d:/shared/book.xlsx"),
            &shares
        ));
        assert!(!path_matches_smb_share_list(
            Path::new(r"D:\Shared2\book.xlsx"),
            &shares
        ));
        assert!(path_matches_smb_share_list(
            Path::new(r"E:\root.xlsx"),
            &shares
        ));

        // .fw 防火墙提示在跨机时钟偏移下也应按文件系统时钟准确判定新鲜/过期
        let dir = crate::test_env::scratch("lock-fw-skew");
        let f = dir.join("fw.xlsx");
        std::fs::write(&f, b"x").unwrap();
        ensure_sidecar_dir(&f).unwrap();
        std::fs::write(
            fw_hint_path(&f),
            format!("user=王五\nbeat={}\n", now_secs().saturating_sub(60)),
        )
        .unwrap();
        assert_eq!(
            read_join_blocked_hint(&f),
            Some("王五".to_string()),
            "刚写出的 .fw 即使对端慢 60s 也应被宿主读到"
        );
        std::fs::write(
            fw_hint_path(&f),
            format!("user=王五\nbeat={}\n", now_secs().saturating_add(60)),
        )
        .unwrap();
        backdate_mtime(&fw_hint_path(&f), 50);
        assert_eq!(
            read_join_blocked_hint(&f),
            None,
            "已过期 50s 的 .fw 即使 beat 在未来也不应继续弹窗"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_host_for_file_is_unc_path_and_has_fresh_election() {
        // 1. is_unc_path 覆盖标准 UNC、大小写 \\?\UNC\、本地扩展路径 \\?\ 与设备路径 \\.\
        assert!(is_unc_path(Path::new(r"\\NAS01\财务部\预算.xlsx")));
        assert!(is_unc_path(Path::new("//nas01/share/book.xlsx")));
        assert!(is_unc_path(Path::new(r"\\?\UNC\NAS01\Share\book.xlsx")));
        assert!(is_unc_path(Path::new(r"\\?\unc\NAS01\Share\book.xlsx")));
        assert!(!is_unc_path(Path::new(r"\\?\C:\本地目录\book.xlsx")));
        assert!(!is_unc_path(Path::new(r"\\.\C:\book.xlsx")));
        assert!(!is_unc_path(Path::new(r"Z:\book.xlsx")));
        assert!(!is_unc_path(Path::new("book.xlsx")));

        // 2. probe_host_for_file：防火墙超时（使用绕开代理 TUN 的 RFC1918 黑洞地址 10.255.255.1）
        //    + -60s 墙钟偏差 + 新鲜 mtime => UnreachableButFresh；
        //    回拨 mtime 过期（即使 beat 在未来 +60s）=> Dead
        let dir = crate::test_env::scratch("lock-probe-for-file");
        let f = dir.join("fw_host.xlsx");
        std::fs::write(&f, b"x").unwrap();
        ensure_sidecar_dir(&f).unwrap();

        let skewed_behind = now_secs().saturating_sub(60);
        std::fs::write(
            lock_path(&f),
            format!(
                "version=2\nfile=fw_host.xlsx\nhost=10.255.255.1:7878\nuser=防火墙宿主\nmachine=FW\npid=7\nbeat={skewed_behind}\nsession=sess-fw\nstarted_ms=1000\n"
            ),
        )
        .unwrap();
        let info = read(&f).unwrap();
        assert!(!is_fresh(&info), "墙钟比对下 -60s beat 看起来已过期");
        assert_eq!(
            probe_host_for_file(&f, &info),
            HostLiveness::UnreachableButFresh,
            "防火墙超时但 .lock mtime 新鲜时，probe_host_for_file 必须判为 UnreachableButFresh"
        );

        let skewed_ahead = now_secs().saturating_add(60);
        std::fs::write(
            lock_path(&f),
            format!(
                "version=2\nfile=fw_host.xlsx\nhost=10.255.255.1:7878\nuser=死宿主\nmachine=FW\npid=7\nbeat={skewed_ahead}\nsession=sess-fw\nstarted_ms=1000\n"
            ),
        )
        .unwrap();
        backdate_mtime(&lock_path(&f), STALE_SECS + 15);
        let dead_info = read(&f).unwrap();
        assert_eq!(
            probe_host_for_file(&f, &dead_info),
            HostLiveness::Dead,
            "超时且 .lock mtime 已过 STALE_SECS 时，即使 beat 在未来 +60s 也必须判为 Dead"
        );
        remove(&f);

        // 3. has_fresh_election：无 .elect => false；新鲜 .elect（即便 -60s beat）=> true；
        //    过期 .elect（即便 +60s beat）=> false；过期 .elect 但有活 TCP .lock => true
        assert!(!has_fresh_election(&f));
        std::fs::write(
            elect_path(&f),
            format!("machine=SLOW\npid=1\nbeat={skewed_behind}\nsession=sess-e1\n"),
        )
        .unwrap();
        assert!(has_fresh_election(&f), "刚创建的 .elect 即使 beat 慢 60s 也应返回 true");

        std::fs::write(
            elect_path(&f),
            format!("machine=FAST\npid=2\nbeat={skewed_ahead}\nsession=sess-e2\n"),
        )
        .unwrap();
        backdate_mtime(&elect_path(&f), STALE_SECS + 15);
        assert!(!has_fresh_election(&f), "mtime 已过期且无活宿主时应返回 false");

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        write_session_full(&f, &addr, &[], "活宿主", "sess-e2", 1000, "", Some(2)).unwrap();
        assert!(has_fresh_election(&f), "存在可达活宿主时 has_fresh_election 应返回 true");
        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_lock_protocol_gen_roundtrip_legacy_compat_and_negotiation() {
        let dir = crate::test_env::scratch("lock-proto-gen");
        let f = dir.join("proto.xlsx");
        std::fs::write(&f, b"x").unwrap();

        // 1. Current publish writes proto_gen & min_proto_gen and negotiates Compatible.
        write_session_full(&f, "127.0.0.1:7878", &[], "Host", "sess-gen3", 1000, "sec", Some(2))
            .unwrap();
        let info = read(&f).expect("read written lock card");
        assert_eq!(info.protocol_gen, Some(sheetcore::sync::PROTOCOL_GEN_CURRENT));
        assert_eq!(
            info.min_protocol_gen,
            Some(sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED)
        );
        assert_eq!(
            info.negotiate_protocol(),
            Some(sheetcore::sync::ProtocolNegotiation::Compatible {
                local_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
                peer_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
            })
        );

        // 2. Legacy v1.95/v1.99 lock card without proto_gen parses cleanly as None (delegated to TCP handshake).
        std::fs::write(
            lock_path(&f),
            format!(
                "version=2\nfile=proto.xlsx\nhost=127.0.0.1:7878\nuser=OldHost\nmachine=PC\npid=9\nbeat={}\nsession=sess-old\nstarted_ms=1000\n",
                now_secs()
            ),
        )
        .unwrap();
        let legacy = read(&f).expect("read legacy lock card");
        assert_eq!(legacy.protocol_gen, None);
        assert_eq!(legacy.min_protocol_gen, None);
        assert_eq!(legacy.negotiate_protocol(), None);

        // 3. Adjacent N - 1 lock card negotiates UpgradeRecommended (allowed).
        let prev_gen = sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED;
        let prev_min = prev_gen.saturating_sub(1).max(1);
        std::fs::write(
            lock_path(&f),
            format!(
                "version=2\nfile=proto.xlsx\nhost=127.0.0.1:7878\nuser=PrevGenHost\nmachine=PC\npid=9\nbeat={}\nsession=sess-prev\nstarted_ms=1000\nproto_gen={prev_gen}\nmin_proto_gen={prev_min}\n",
                now_secs()
            ),
        )
        .unwrap();
        let prev = read(&f).expect("read prev-gen lock card");
        assert!(prev.negotiate_protocol().unwrap().is_upgrade_recommended());

        // 4. Too-old Gen 1 lock card negotiates RejectedTooOld with host-upgrade guidance.
        std::fs::write(
            lock_path(&f),
            format!(
                "version=2\nfile=proto.xlsx\nhost=127.0.0.1:7878\nuser=Gen1Host\nmachine=PC\npid=9\nbeat={}\nsession=sess-g1\nstarted_ms=1000\nproto_gen=1\nmin_proto_gen=1\n",
                now_secs()
            ),
        )
        .unwrap();
        let gen1 = read(&f).expect("read gen1 lock card");
        let neg1 = gen1.negotiate_protocol().unwrap();
        assert!(neg1.is_rejected());
        assert!(
            neg1.denial_message(sheetcore::sync::ProtocolRole::Guest)
                .unwrap()
                .contains("升级宿主")
        );

        // 5. Future Gen N+2 (min N+1) lock card negotiates RejectedTooOld with client-upgrade guidance.
        let future_gen = sheetcore::sync::PROTOCOL_GEN_CURRENT + 2;
        let future_min = sheetcore::sync::PROTOCOL_GEN_CURRENT + 1;
        std::fs::write(
            lock_path(&f),
            format!(
                "version=2\nfile=proto.xlsx\nhost=127.0.0.1:7878\nuser=FutureHost\nmachine=PC\npid=9\nbeat={}\nsession=sess-future\nstarted_ms=1000\nproto_gen={future_gen}\nmin_proto_gen={future_min}\n",
                now_secs()
            ),
        )
        .unwrap();
        let future = read(&f).expect("read future lock card");
        let neg_future = future.negotiate_protocol().unwrap();
        assert!(neg_future.is_rejected());
        assert!(
            neg_future.denial_message(sheetcore::sync::ProtocolRole::Guest)
                .unwrap()
                .contains("升级客户端")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_network_share_detects_unc_and_mapped_drives_and_probe_cache_deduplicates() {
        // 1. is_remote_network_share_with 识别 UNC 与映射网络驱动器（DRIVE_REMOTE），同时不改变 is_unc_path 语义
        let is_z_remote = |drive: u8| drive == b'Z';
        assert!(is_remote_network_share_with(Path::new(r"\\NAS01\Share\book.xlsx"), is_z_remote));
        assert!(is_remote_network_share_with(Path::new("//nas01/share/book.xlsx"), is_z_remote));
        assert!(is_remote_network_share_with(Path::new(r"\\?\UNC\NAS01\Share\book.xlsx"), is_z_remote));
        assert!(is_remote_network_share_with(Path::new(r"\\?\unc\NAS01\Share\book.xlsx"), is_z_remote));
        assert!(is_remote_network_share_with(Path::new(r"Z:\财务部\book.xlsx"), is_z_remote));
        assert!(is_remote_network_share_with(Path::new("z:/财务部/book.xlsx"), is_z_remote));
        assert!(is_remote_network_share_with(Path::new(r"\\?\Z:\财务部\book.xlsx"), is_z_remote));
        assert!(!is_remote_network_share_with(Path::new(r"C:\local\book.xlsx"), is_z_remote));
        assert!(!is_remote_network_share_with(Path::new(r"\\?\C:\local\book.xlsx"), is_z_remote));
        assert!(!is_remote_network_share_with(Path::new(r"\\.\Z:\book.xlsx"), is_z_remote));
        assert!(!is_remote_network_share_with(Path::new("book.xlsx"), is_z_remote));
        assert!(!is_unc_path(Path::new(r"Z:\book.xlsx")));

        // 验证盘符缓存命中与失效路径不崩溃且返回一致结果
        invalidate_network_path_cache();
        let first_c = is_mapped_network_drive(Path::new(r"C:\local\book.xlsx"));
        let second_c = is_mapped_network_drive(Path::new(r"c:/other/book.xlsx"));
        assert_eq!(first_c, second_c);
        invalidate_network_path_cache();

        // 2. ProbeCache 消除 pre-check -> claim_election_takeover_with_cache -> post-check 对同一过期占用卡的重复探活
        let dir = crate::test_env::scratch("lock-probe-cache-dedup");
        let f = dir.join("dedup.xlsx");
        std::fs::write(&f, b"x").unwrap();
        ensure_sidecar_dir(&f).unwrap();

        let stale_beat = now_secs().saturating_sub(STALE_SECS + 30);
        let dead_lock = format!(
            "version=2\nfile=dedup.xlsx\nhost=10.255.255.1:7878\nhosts=10.255.255.1:7878\nuser=旧宿主\nmachine=OLD\npid=11\nbeat={stale_beat}\nsession=sess-dead-1\nstarted_ms=1000\n"
        );
        let dead_elect = format!("machine=OLD\npid=11\nbeat={stale_beat}\nsession=sess-dead-1\n");
        std::fs::write(lock_path(&f), dead_lock).unwrap();
        backdate_mtime(&lock_path(&f), STALE_SECS + 30);
        std::fs::write(elect_path(&f), dead_elect).unwrap();
        backdate_mtime(&elect_path(&f), STALE_SECS + 30);

        let info = read(&f).expect("read stale lock");
        let mut cache = ProbeCache::new();
        assert_eq!(cache.probe_host_for_file(&f, &info), HostLiveness::Dead);
        assert_eq!(cache.probe_calls(), 1);
        assert!(
            claim_election_takeover_with_cache(&f, "sess-new-1", None, &mut cache),
            "过期死宿主选主应被成功接管"
        );
        assert_eq!(cache.probe_host_for_file(&f, &info), HostLiveness::Dead);
        assert_eq!(
            cache.probe_calls(),
            1,
            "同一 (session, join_spec, beat, pid) 在 pre-check + claim_election + post-check 中只应探活 1 次"
        );
        assert_eq!(read_election(&f).map(|e| e.0), Some("sess-new-1".to_string()));
        release_election_for(&f, "sess-new-1");

        // 3. 当磁盘 .lock 切换为新活宿主时，ProbeCache 立即未命中并重新实测探活，保持防脑裂硬保护
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = listener.local_addr().unwrap().to_string();
        write_session_full(&f, &live_addr, &[], "活宿主", "sess-live-2", 2000, "", Some(2)).unwrap();
        let live_info = read(&f).expect("read live lock");
        assert_eq!(cache.probe_host_for_file(&f, &live_info), HostLiveness::Reachable);
        assert_eq!(cache.probe_calls(), 2, "新会话占用卡必须触发重新探活");
        assert!(
            !claim_election_takeover_with_cache(&f, "sess-rogue", None, &mut cache),
            "存在可达活宿主时绝不可抢占选主"
        );
        assert_eq!(cache.probe_calls(), 2, "同次内已确认 Reachable 无需重复探测");
        drop(listener);
        remove(&f);

        // 4. expected_dead 接任防火墙超时且 mtime 新鲜的旧宿主：同样只探测 1 次并原子回收 .elect
        let fw_beat = now_secs();
        let fw_lock = format!(
            "version=2\nfile=dedup.xlsx\nhost=10.255.255.1:7878\nhosts=10.255.255.1:7878\nuser=断网原宿主\nmachine=FW\npid=22\nbeat={fw_beat}\nsession=sess-fw-dead\nstarted_ms=3000\n"
        );
        let fw_elect = format!("machine=FW\npid=22\nbeat={fw_beat}\nsession=sess-fw-dead\n");
        std::fs::write(lock_path(&f), fw_lock).unwrap();
        std::fs::write(elect_path(&f), fw_elect).unwrap();
        let fw_info = read(&f).expect("read fw lock");
        let mut fw_cache = ProbeCache::new();
        assert_eq!(
            fw_cache.probe_host_for_file(&f, &fw_info),
            HostLiveness::UnreachableButFresh
        );
        assert!(
            claim_election_takeover_with_cache(&f, "sess-promoter", Some("sess-fw-dead"), &mut fw_cache),
            "expected_dead 接任应复用缓存探活结果并原子回收 .elect"
        );
        assert_eq!(
            fw_cache.probe_host_for_file(&f, &fw_info),
            HostLiveness::UnreachableButFresh
        );
        assert_eq!(
            fw_cache.probe_calls(),
            1,
            "expected_dead 接任全流程对同一占用卡只应执行 1 次 TCP 探测"
        );
        assert_eq!(read_election(&f).map(|e| e.0), Some("sess-promoter".to_string()));
        release_election_for(&f, "sess-promoter");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn same_process_multi_tab_session_isolation_never_cross_deletes_or_misidentifies() {
        let dir = crate::test_env::scratch("lock-multi-tab-isolation");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("shared_tabs.xlsx");
        std::fs::write(&f, b"x").unwrap();

        // Tab A claims election and publishes a live lock card in the current process.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        assert!(claim_election_for(&f, "sess-tab-a"));
        write_session_full(&f, &addr, &[addr.clone()], "TabA", "sess-tab-a", 1000, "sec-a", Some(1))
            .unwrap();

        let info = read(&f).expect("read Tab A lock");
        assert!(is_mine(&info), "same PID/machine process check");
        assert!(is_owned_by_session(&info, Some("sess-tab-a")));
        assert!(!is_owned_by_session(&info, Some("sess-tab-b")));
        assert!(!is_owned_by_session(&info, None), "unhosted sibling tab must treat Tab A card as foreign");
        assert!(!is_owned_by_session(&info, Some("")));

        // Tab B (same PID, different session) or sessionless callers must NOT delete Tab A's .lock or .elect.
        remove_for_session(&f, "sess-tab-b");
        release_election_for(&f, "sess-tab-b");
        withdraw_host_session(&f, "sess-tab-b");
        remove_for_session(&f, "");
        release_election(&f);
        assert_eq!(read(&f).map(|i| i.session), Some("sess-tab-a".to_string()));
        assert_eq!(read_election(&f).map(|e| e.0), Some("sess-tab-a".to_string()));

        // A sessionless claim_election() in the same PID must also respect Tab A's live card and NOT steal .elect.
        backdate_mtime(&elect_path(&f), STALE_SECS + 30);
        assert!(
            !claim_election(&f),
            "empty-session claim_election in same PID must treat sess-tab-a as foreign live host"
        );
        assert_eq!(read_election(&f).map(|e| e.0), Some("sess-tab-a".to_string()));

        // Tab A withdraws its own session cleanly.
        withdraw_host_session(&f, "sess-tab-a");
        assert!(read(&f).is_none());
        assert!(!elect_path(&f).exists());
        drop(listener);

        // Legacy sessionless card in the same PID: only sessionless caller owns/removes it, NOT a named session.
        write(&f, "127.0.0.1:7878", "Legacy").unwrap();
        assert!(claim_election(&f));
        let legacy = read(&f).unwrap();
        assert!(is_owned_by_session(&legacy, None));
        assert!(!is_owned_by_session(&legacy, Some("sess-tab-b")));
        withdraw_host_session(&f, "sess-tab-b");
        assert!(read(&f).is_some(), "named session must not delete legacy sessionless lock");
        assert!(elect_path(&f).exists(), "named session must not delete legacy sessionless election");
        withdraw_host_session(&f, "");
        assert!(read(&f).is_none());
        assert!(!elect_path(&f).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_nic_rst_with_dead_virtual_nic_timeout_reports_dead_while_all_timeout_stays_fresh() {
        let dir = crate::test_env::scratch("lock-multi-nic-rst");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("multi_nic.xlsx");
        std::fs::write(&f, b"x").unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = listener.local_addr().unwrap().to_string();
        assert!(claim_election_for(&f, "sess-multi-crash"));
        write_session_full(
            &f,
            &live_addr,
            &[live_addr.clone(), "10.255.255.1:7878".into()],
            "HostA",
            "sess-multi-crash",
            1000,
            "",
            Some(2),
        )
        .unwrap();

        // While live: Reachable fast despite unreachable secondary virtual NIC.
        let info = read(&f).unwrap();
        assert_eq!(probe_host_for_file(&f, &info), HostLiveness::Reachable);
        assert_eq!(
            probe_failover(&f, None, Some("sess-multi-crash"), &live_addr, false),
            FailoverProbe::OldHostAlive(info.clone())
        );

        // Simulate host crash/kill: primary port closes (RST), secondary virtual NIC times out,
        // and .lock/.elect are still < 20s fresh! Must immediately report Dead & PromoteNow.
        drop(listener);
        assert_eq!(
            probe_host_for_file(&f, &info),
            HostLiveness::Dead,
            "any non-TUN RST with no Reachable candidate must classify crashed multi-NIC host as Dead"
        );
        let mut cache = ProbeCache::new();
        assert_eq!(
            probe_failover_with_cache(&f, None, Some("sess-multi-crash"), &live_addr, false, &mut cache),
            FailoverProbe::PromoteNow {
                expected_dead: Some("sess-multi-crash".to_string()),
            }
        );
        assert!(
            claim_election_takeover_with_cache(&f, "sess-survivor", Some("sess-multi-crash"), &mut cache),
            "survivor must atomically reclaim fresh .elect right after RST Dead without waiting 20s"
        );
        assert_eq!(read_election(&f).map(|e| e.0), Some("sess-survivor".to_string()));
        withdraw_host_session(&f, "sess-survivor");
        remove(&f);

        // Pure timeout on ALL candidates (firewall / single-guest Wi-Fi glitch) with fresh mtime & no HostClosing:
        // MUST stay UnreachableButFresh and NEVER authorize auto-takeover!
        assert!(claim_election_for(&f, "sess-firewalled"));
        write_session_full(
            &f,
            "10.255.255.1:7878",
            &["10.255.255.1:7878".into(), "10.255.255.2:7878".into()],
            "FwHost",
            "sess-firewalled",
            2000,
            "",
            Some(3),
        )
        .unwrap();
        let fw_info = read(&f).unwrap();
        assert_eq!(probe_host_for_file(&f, &fw_info), HostLiveness::UnreachableButFresh);
        assert_eq!(
            probe_failover(&f, None, Some("sess-firewalled"), "10.255.255.1:7878", false),
            FailoverProbe::UnreachableButFresh(fw_info.clone()),
            "pure timeout without RST or HostClosing must NEVER return PromoteNow"
        );
        assert!(
            !claim_election_takeover(&f, "sess-rogue", None),
            "firewall-protected host election must not be stolen without Dead or explicit HostClosing"
        );

        // If authenticated HostClosing WAS received for that same host session, failover IS allowed.
        assert_eq!(
            probe_failover(&f, None, Some("sess-firewalled"), "10.255.255.1:7878", true),
            FailoverProbe::PromoteNow {
                expected_dead: Some("sess-firewalled".to_string()),
            }
        );
        withdraw_host_session(&f, "sess-firewalled");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_failover_graceful_close_concurrent_election_and_new_host_join() {
        let dir = crate::test_env::scratch("lock-failover-probe");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("failover.xlsx");
        std::fs::write(&f, b"x").unwrap();

        // 1. Graceful close with withdraw_host_session -> instant PromoteNow (no stale .lock/.elect).
        assert!(claim_election_for(&f, "sess-graceful"));
        write_session_full(&f, "127.0.0.1:7878", &[], "HostA", "sess-graceful", 1000, "", Some(2))
            .unwrap();
        withdraw_host_session(&f, "sess-graceful");
        assert_eq!(
            probe_failover(&f, None, Some("sess-graceful"), "127.0.0.1:7878", true),
            FailoverProbe::PromoteNow { expected_dead: None }
        );

        // 2. Graceful close where .lock disappeared while old .elect lingered -> reclaimable immediately,
        //    and a second peer arriving after winner takes .elect sees WaitElection.
        assert!(claim_election_for(&f, "sess-lingering"));
        assert_eq!(
            probe_failover(&f, None, Some("sess-lingering"), "127.0.0.1:7878", true),
            FailoverProbe::PromoteNow {
                expected_dead: Some("sess-lingering".to_string()),
            }
        );
        assert!(claim_election_takeover(&f, "sess-winner-b", Some("sess-lingering")));
        assert_eq!(
            probe_failover(&f, Some("sess-peer-c"), Some("sess-lingering"), "127.0.0.1:7878", true),
            FailoverProbe::WaitElection,
            "second survivor must defer while winner holds fresh .elect before writing .lock"
        );
        release_election_for(&f, "sess-winner-b");

        // 3. Crash with 4 concurrent contenders: only 1 wins .elect, then others see JoinNewHost.
        let dead_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_addr = dead_listener.local_addr().unwrap().to_string();
        assert!(claim_election_for(&f, "sess-crashed"));
        write_session_full(&f, &dead_addr, &[], "DeadHost", "sess-crashed", 1000, "", Some(4))
            .unwrap();
        drop(dead_listener);

        let barrier = std::sync::Barrier::new(4);
        let winners: Vec<String> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for idx in 0..4 {
                let f_ref = &f;
                let b_ref = &barrier;
                let dead_addr_ref = &dead_addr;
                handles.push(scope.spawn(move || {
                    let my_sess = format!("sess-contender-{idx}");
                    let mut cache = ProbeCache::new();
                    b_ref.wait();
                    match probe_failover_with_cache(
                        f_ref,
                        None,
                        Some("sess-crashed"),
                        dead_addr_ref,
                        false,
                        &mut cache,
                    ) {
                        FailoverProbe::PromoteNow { expected_dead } => {
                            claim_election_takeover_with_cache(
                                f_ref,
                                &my_sess,
                                expected_dead.as_deref(),
                                &mut cache,
                            )
                            .then_some(my_sess)
                        }
                        _ => None,
                    }
                }));
            }
            handles.into_iter().filter_map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(winners.len(), 1, "exactly 1 survivor must win crash election: {winners:?}");
        let winner = &winners[0];

        // While winner hasn't written .lock yet, late contender sees WaitElection (not PromoteNow).
        assert_eq!(
            probe_failover(&f, None, Some("sess-crashed"), &dead_addr, false),
            FailoverProbe::WaitElection
        );

        // Once winner publishes its live .lock, survivors discover JoinNewHost immediately.
        let new_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let new_addr = new_listener.local_addr().unwrap().to_string();
        write_session_full(&f, &new_addr, &[], "Winner", winner, 2000, "newsec", Some(1)).unwrap();
        match probe_failover(&f, None, Some("sess-crashed"), &dead_addr, false) {
            FailoverProbe::JoinNewHost(info) => {
                assert_eq!(info.session, *winner);
                assert_eq!(info.host, new_addr);
            }
            other => panic!("expected JoinNewHost, got {other:?}"),
        }
        drop(new_listener);
        withdraw_host_session(&f, winner);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn withdraw_host_session_retries_through_transient_guard_contention() {
        let dir = crate::test_env::scratch("lock-withdraw-retry");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("busy_withdraw.xlsx");
        std::fs::write(&f, b"x").unwrap();

        assert!(claim_election_for(&f, "sess-busy"));
        write_session_full(&f, "127.0.0.1:7878", &[], "Host", "sess-busy", 1000, "", Some(1))
            .unwrap();
        let guard = discovery_guard(&f).unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(12));
            drop(guard);
        });
        withdraw_host_session(&f, "sess-busy");
        releaser.join().unwrap();
        assert!(read(&f).is_none(), "transient guard contention must not leak .lock on exit");
        assert!(!elect_path(&f).exists(), ".elect must also be removed cleanly");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serialized_lock_io_queue_preserves_fifo_order_off_ui_thread() {
        use std::sync::{Arc, Mutex};
        let dir = crate::test_env::scratch("lock-io-fifo-order");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("fifo_queue.xlsx");
        std::fs::write(&f, b"x").unwrap();

        let caller_tid = std::thread::current().id();
        let events: Arc<Mutex<Vec<(String, std::thread::ThreadId)>>> =
            Arc::new(Mutex::new(Vec::new()));

        // Seed election for sess-1, then enqueue strict FIFO sequence:
        // 1. write_session_full(sess-1, refresh_election=true)
        // 2. withdraw_host_session_then(sess-1, callback verifying clean disk before sess-2)
        // 3. write_session_full(sess-2, refresh_election=true)
        // 4. release_election_for(sess-2)
        assert!(claim_election_for(&f, "sess-fifo-1"));
        enqueue_write_session_full(
            f.clone(),
            "127.0.0.1:7801".into(),
            vec!["127.0.0.1:7801".into()],
            "Host1".into(),
            "sess-fifo-1".into(),
            1000,
            "sec1".into(),
            Some(1),
            true,
        );
        let f_cb = f.clone();
        let events_cb = events.clone();
        enqueue_withdraw_host_session_then(
            f.clone(),
            "sess-fifo-1".into(),
            Box::new(move || {
                // Must observe sess-1 completely withdrawn before sess-2 write executes!
                assert!(
                    read(&f_cb).is_none(),
                    "withdraw must remove sess-1 .lock before callback / next FIFO op"
                );
                assert!(
                    !elect_path(&f_cb).exists(),
                    "withdraw must remove sess-1 .elect before callback / next FIFO op"
                );
                assert!(claim_election_for(&f_cb, "sess-fifo-2"));
                events_cb
                    .lock()
                    .unwrap()
                    .push(("after-withdraw-1".into(), std::thread::current().id()));
            }),
        );
        enqueue_write_session_full(
            f.clone(),
            "127.0.0.1:7802".into(),
            vec!["127.0.0.1:7802".into()],
            "Host2".into(),
            "sess-fifo-2".into(),
            2000,
            "sec2".into(),
            Some(2),
            true,
        );
        enqueue_release_election_for(f.clone(), "sess-fifo-2".into());

        // Drain deterministically and verify exact FIFO outcome + off-UI-thread execution.
        flush_io_queue();

        let recorded = events.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, "after-withdraw-1");
        assert_ne!(
            recorded[0].1, caller_tid,
            "LockIoWorker must execute on background thread, never blocking caller/UI thread"
        );
        let final_lock = read(&f).expect("sess-2 .lock must remain after FIFO write");
        assert_eq!(final_lock.session, "sess-fifo-2");
        assert_eq!(final_lock.host, "127.0.0.1:7802");
        assert!(
            !elect_path(&f).exists(),
            "FIFO release_election_for(sess-2) must execute after sess-2 write"
        );

        // Final withdraw cleans up cleanly in FIFO order.
        enqueue_withdraw_host_session(f.clone(), "sess-fifo-2".into());
        flush_io_queue();
        assert!(read(&f).is_none());
        assert!(!elect_path(&f).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn pending_write_path_key_normalizes_separators_case_and_verbatim_prefixes() {
        let a = pending_write_key_for_lock_path(Path::new(r"D:\Finance\Team\.~sheetflow-A.xlsx.lock"));
        let b = pending_write_key_for_lock_path(Path::new(r"d:/finance/team/.~sheetflow-a.xlsx.lock"));
        let c = pending_write_key_for_lock_path(Path::new(r"\\?\D:\Finance\Team\.~sheetflow-A.xlsx.lock"));
        let d = pending_write_key_for_lock_path(Path::new(r"\\?\d:\finance\\team\.~sheetflow-a.xlsx.lock"));
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_eq!(a, d);

        let u1 = pending_write_key_for_lock_path(Path::new(r"\\Server\Share\Dept\.~sheetflow-B.xlsx.lock"));
        let u2 = pending_write_key_for_lock_path(Path::new(r"\\?\UNC\SERVER\share\dept\.~sheetflow-b.xlsx.lock"));
        let u3 = pending_write_key_for_lock_path(Path::new(r"\\?\unc\server\share/dept//.~sheetflow-B.xlsx.lock"));
        assert_eq!(u1, u2);
        assert_eq!(u1, u3);
        assert!(u1.starts_with(r"\\server\share\"));

        // Ensure an async write registered under a normal path is flushed when `read()` is called
        // using forward-slash or `\\?\` verbatim spelling of the same file.
        let dir = crate::test_env::scratch("lock-norm-key");
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("NormKey.xlsx");
        std::fs::write(&f, b"x").unwrap();
        enqueue_write_session_full(
            f.clone(),
            "127.0.0.1:7899".into(),
            vec!["127.0.0.1:7899".into()],
            "tester".into(),
            "sess-norm-key".into(),
            1234,
            String::new(),
            Some(1),
            false,
        );
        let slash_spelling = PathBuf::from(f.to_string_lossy().replace('\\', "/"));
        let canonical_spelling = std::fs::canonicalize(&f).unwrap_or_else(|_| f.clone());
        let got_slash = read(&slash_spelling).expect("read via forward-slash spelling must flush own write");
        assert_eq!(got_slash.session, "sess-norm-key");
        let got_canon = read(&canonical_spelling).expect("read via canonical verbatim spelling must succeed");
        assert_eq!(got_canon.session, "sess-norm-key");
        enqueue_withdraw_host_session(f.clone(), "sess-norm-key".into());
        assert!(
            read(&canonical_spelling).is_none(),
            "read via canonical verbatim spelling must flush own pending withdraw"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sidecar_paths_and_pending_lock_keys_unify_macos_nfd_and_windows_nfc() {
        let base = Path::new("/Volumes/SharedNAS/財務");
        let nfc_file = base.join("レポート_が_Café.xlsx");
        let nfd_file = base.join("レホ\u{309A}ート_か\u{3099}_Cafe\u{0301}.xlsx");
        assert_eq!(lock_path(&nfc_file), lock_path(&nfd_file));
        assert_eq!(elect_path(&nfc_file), elect_path(&nfd_file));
        assert_eq!(
            sidecars::sidecar_path(&nfc_file, "fw"),
            sidecars::sidecar_path(&nfd_file, "fw")
        );
        assert_eq!(
            pending_write_key_for_lock_path(&lock_path(&nfc_file)),
            pending_write_key_for_lock_path(&lock_path(&nfd_file))
        );
    }

    #[test]
    fn h2_per_root_lock_io_isolates_stalled_share_from_healthy_share_and_preserves_fifo() {
        #[cfg(windows)]
        {
            assert_eq!(
                lock_io_root_key(Path::new(r"\\NAS01\Finance\2026\a.xlsx")),
                r"\\nas01\finance"
            );
            assert_eq!(
                lock_io_root_key(Path::new(r"\\?\UNC\nas01\FINANCE\sub\b.xlsx")),
                r"\\nas01\finance"
            );
            assert_eq!(
                lock_io_root_key(Path::new("//NAS01/HR/c.xlsx")),
                r"\\nas01\hr"
            );
            assert_ne!(
                lock_io_root_key(Path::new(r"\\NAS01\Finance\a.xlsx")),
                lock_io_root_key(Path::new(r"\\NAS01\HR\b.xlsx"))
            );
            assert_eq!(lock_io_root_key(Path::new(r"Z:\team\a.xlsx")), r"z:\");
            assert_eq!(lock_io_root_key(Path::new(r"\\?\z:/team/b.xlsx")), r"z:\");
            assert_ne!(
                lock_io_root_key(Path::new(r"Z:\team\a.xlsx")),
                lock_io_root_key(Path::new(r"C:\local\b.xlsx"))
            );
        }

        let dir = crate::test_env::scratch("h2-per-root-lock-io");
        std::fs::create_dir_all(&dir).unwrap();
        let healthy_file = dir.join("healthy.xlsx");
        std::fs::write(&healthy_file, b"x").unwrap();

        // Use an isolated LockIoPool instance exercising the exact production dispatch/flush
        // code paths without blocking global pool tests running in parallel.
        let pool = std::sync::Mutex::new(LockIoPool::default());
        let hung_root = r"\\mock-hung-nas\share1";
        let healthy_root = lock_io_root_key(&healthy_file);
        assert_ne!(hung_root, healthy_root);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        struct UnblockGuard(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for UnblockGuard {
            fn drop(&mut self) {
                self.0.take();
            }
        }
        let mut guard = UnblockGuard(Some(release_tx));

        LockIoPool::dispatch_to_root(
            &pool,
            hung_root,
            LockIoOp::TestBlock {
                entered: entered_tx,
                release: release_rx,
            },
        );
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("mock hung root worker must enter TestBlock");

        // 1. While hung_root is completely stalled, healthy_root completes write -> withdraw -> callback
        //    in FIFO order with zero head-of-line blocking!
        assert!(claim_election_for(&healthy_file, "sess-h2-ok"));
        let cb_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cb_done_clone = std::sync::Arc::clone(&cb_done);
        let t0 = std::time::Instant::now();
        // Register pending-write accounting to mirror `dispatch_lock_io`.
        let key = pending_write_key_for_lock_path(&lock_path(&healthy_file));
        register_pending_write_path(&key);
        LOCK_IO_PENDING_WRITES.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        LockIoPool::dispatch_to_root(
            &pool,
            &healthy_root,
            LockIoOp::WriteSessionFull {
                file: healthy_file.clone(),
                host: "127.0.0.1:7878".into(),
                hosts: vec!["127.0.0.1:7878".into()],
                user: "Host2".into(),
                session: "sess-h2-ok".into(),
                started_ms: 1000,
                secret: String::new(),
                peer_count: Some(1),
                refresh_election: true,
            },
        );
        register_pending_write_path(&key);
        LOCK_IO_PENDING_WRITES.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        LockIoPool::dispatch_to_root(
            &pool,
            &healthy_root,
            LockIoOp::WithdrawHostSession {
                file: healthy_file.clone(),
                session: "sess-h2-ok".into(),
                after: Some(Box::new(move || {
                    cb_done_clone.store(true, std::sync::atomic::Ordering::Release);
                })),
            },
        );
        let healthy_workers = LockIoPool::collect_for_path(&pool, &healthy_file);
        assert!(
            flush_workers_bounded(&healthy_workers),
            "per-path bounded flush on healthy share must succeed immediately despite stalled share"
        );
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(800),
            "healthy share took too long: {:?}",
            t0.elapsed()
        );
        assert!(cb_done.load(std::sync::atomic::Ordering::Acquire));
        assert!(read(&healthy_file).is_none());
        assert!(!elect_path(&healthy_file).exists());

        // 2. Global bounded flush across all roots: marks hung_root stalled and returns false,
        //    yet STILL flushes a newly enqueued write on healthy_root!
        assert!(claim_election_for(&healthy_file, "sess-h2-ok2"));
        register_pending_write_path(&key);
        LOCK_IO_PENDING_WRITES.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        LockIoPool::dispatch_to_root(
            &pool,
            &healthy_root,
            LockIoOp::WriteSessionFull {
                file: healthy_file.clone(),
                host: "127.0.0.1:7879".into(),
                hosts: vec!["127.0.0.1:7879".into()],
                user: "Host2".into(),
                session: "sess-h2-ok2".into(),
                started_ms: 2000,
                secret: String::new(),
                peer_count: Some(1),
                refresh_election: true,
            },
        );
        let all_workers = LockIoPool::collect_all(&pool);
        assert!(!flush_workers_bounded(&all_workers));
        assert_eq!(
            read(&healthy_file).map(|i| i.session),
            Some("sess-h2-ok2".to_string()),
            "healthy root must be flushed even when another root times out"
        );

        // 3. Subsequent global bounded flush skips already-stalled hung_root immediately (< 500ms)
        //    while still flushing another withdraw on healthy_root!
        register_pending_write_path(&key);
        LOCK_IO_PENDING_WRITES.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        LockIoPool::dispatch_to_root(
            &pool,
            &healthy_root,
            LockIoOp::WithdrawHostSession {
                file: healthy_file.clone(),
                session: "sess-h2-ok2".into(),
                after: None,
            },
        );
        let t1 = std::time::Instant::now();
        assert!(!flush_workers_bounded(&all_workers));
        assert!(
            t1.elapsed() < std::time::Duration::from_millis(500),
            "subsequent flush must skip already-stalled root without waiting again: {:?}",
            t1.elapsed()
        );
        assert!(
            read(&healthy_file).is_none(),
            "healthy root withdraw must complete even when hung_root is already marked stalled"
        );

        // 4. Once hung_root unblocks, bounded flush recovers and returns true.
        guard.0.take();
        assert!(flush_workers_timeout(
            &all_workers,
            std::time::Duration::from_secs(5)
        ));
        assert!(flush_workers_bounded(&all_workers));

        // 5. Overflow routing (> MAX_LOCK_IO_WORKERS simultaneously busy roots):
        //    root #17 shares a healthy worker AND `collect_for_path` MUST still find & flush it!
        let ov_pool = std::sync::Mutex::new(LockIoPool::default());
        let mut ov_releases = Vec::new();
        let mut ov_entered = Vec::new();
        // Occupy slots 0..MAX_LOCK_IO_WORKERS-1 with blocked workers, leaving slot MAX-1 healthy & busy briefly.
        for i in 0..MAX_LOCK_IO_WORKERS {
            let root = format!(r"\\mock-busy-{i}\share");
            let (etx, erx) = std::sync::mpsc::channel();
            let (rtx, rrx) = std::sync::mpsc::channel();
            LockIoPool::dispatch_to_root(
                &ov_pool,
                &root,
                LockIoOp::TestBlock {
                    entered: etx,
                    release: rrx,
                },
            );
            ov_entered.push(erx);
            ov_releases.push(rtx);
        }
        for erx in ov_entered {
            erx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        }
        // Unblock the last slot only AFTER verifying it is still counted as a busy worker? Better:
        // keep 15 blocked and 1 running a callback that finishes once we check, OR unblock all right
        // after dispatching root #17 so root #17 definitely hits the overflow branch (`workers.len() == 16`).
        assert!(claim_election_for(&healthy_file, "sess-h2-overflow"));
        register_pending_write_path(&key);
        LOCK_IO_PENDING_WRITES.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        LockIoPool::dispatch_to_root(
            &ov_pool,
            &healthy_root,
            LockIoOp::WriteSessionFull {
                file: healthy_file.clone(),
                host: "127.0.0.1:7880".into(),
                hosts: vec!["127.0.0.1:7880".into()],
                user: "OverflowHost".into(),
                session: "sess-h2-overflow".into(),
                started_ms: 3000,
                secret: String::new(),
                peer_count: Some(1),
                refresh_election: true,
            },
        );
        let ov_for_path = LockIoPool::collect_for_path(&ov_pool, &healthy_file);
        assert!(
            !ov_for_path.is_empty(),
            "collect_for_path MUST return the shared worker for overflow root #17"
        );
        // Unblock the 16 busy roots and verify flushing `ov_for_path` commits root #17 to disk.
        drop(ov_releases);
        assert!(flush_workers_timeout(
            &ov_for_path,
            std::time::Duration::from_secs(5)
        ));
        assert_eq!(
            read(&healthy_file).map(|i| i.session),
            Some("sess-h2-overflow".to_string()),
            "overflow root #17 write must be flushed via collect_for_path"
        );
        withdraw_host_session(&healthy_file, "sess-h2-overflow");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn h3_probe_failover_detects_same_session_host_ip_change() {
        let dir = crate::test_env::scratch("h3-same-session-ip-change");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("ip_move.xlsx");
        std::fs::write(&f, b"x").unwrap();

        let new_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let new_addr = new_listener.local_addr().unwrap().to_string();
        assert!(claim_election_for(&f, "sess-same-host"));
        write_session_full(
            &f,
            &new_addr,
            &[new_addr.clone(), "192.168.56.1:7878".into()],
            "HostA",
            "sess-same-host",
            1000,
            "sec",
            Some(2),
        )
        .unwrap();

        // 1. Disjoint old IP -> JoinNewHost even though session_id is identical!
        match probe_failover(
            &f,
            None,
            Some("sess-same-host"),
            "192.168.1.99:7878",
            false,
        ) {
            FailoverProbe::JoinNewHost(info) => {
                assert_eq!(info.session, "sess-same-host");
                assert_eq!(info.host, new_addr);
            }
            other => panic!("expected JoinNewHost on host IP change, got {other:?}"),
        }

        // 2. Primary LAN IP changed while secondary VirtualBox virtual NIC stayed in both lists -> JoinNewHost!
        match probe_failover(
            &f,
            None,
            Some("sess-same-host"),
            "192.168.1.99:7878,192.168.56.1:7878",
            false,
        ) {
            FailoverProbe::JoinNewHost(info) => {
                assert_eq!(info.session, "sess-same-host");
                assert_eq!(info.host, new_addr);
            }
            other => panic!(
                "expected JoinNewHost when primary IP changed alongside shared virtual NIC, got {other:?}"
            ),
        }

        // 3. Same primary IP -> OldHostAlive (no spurious reconnect loop).
        match probe_failover(&f, None, Some("sess-same-host"), &new_addr, false) {
            FailoverProbe::OldHostAlive(info) => {
                assert_eq!(info.session, "sess-same-host");
            }
            other => panic!("expected OldHostAlive when address matches, got {other:?}"),
        }

        drop(new_listener);
        withdraw_host_session(&f, "sess-same-host");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn h4_is_fresh_rejects_future_clock_skew_and_probe_checks_room_tag_even_when_fresh() {
        let dir = crate::test_env::scratch("h4-future-skew-and-room-tag");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("skew.xlsx");
        std::fs::write(&f, b"x").unwrap();
        ensure_sidecar_dir(&f).unwrap();

        let make_card = |addr: &str, beat: u64, session: &str| {
            let body = format!(
                "version=2\nfile=skew.xlsx\nhost={addr}\nhosts={addr}\nuser=SkewHost\nmachine=REMOTE\npid=77\nbeat={beat}\nsession={session}\nstarted_ms=1000\nproto_gen={}\nmin_proto_gen={}\n",
                sheetcore::sync::PROTOCOL_GEN_CURRENT,
                sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            );
            std::fs::write(lock_path(&f), body).unwrap();
        };

        // Start a stoppable mock room answering with a DIFFERENT room_tag (reused port!).
        let other_tag = room_tag("sess-other-room");
        let greeting = serde_json::to_string(&sheetcore::sync::Msg::ChallengeSalt {
            nonce: 1,
            salt: sheetcore::wire::b64_encode(&[1; 16]),
            room_salt: sheetcore::wire::b64_encode(&[2; 16]),
            protocol_gen: sheetcore::sync::PROTOCOL_GEN_CURRENT,
            min_protocol_gen: sheetcore::sync::PROTOCOL_GEN_MIN_SUPPORTED,
            room_tag: other_tag,
        })
        .unwrap();
        let mock_room = super::test_mock_room::MockRoomListener::start(greeting);
        let reused_sock = mock_room.socket_addr();
        let reused_addr = mock_room.addr_string();
        let mock_exited = mock_room.exited_flag();

        // 1. Small forward skew within MAX_FUTURE_SKEW_SECS is still fresh,
        //    large forward skew (+1 hour) is rejected by `is_fresh`.
        make_card(&reused_addr, now_secs() + 5, "sess-crashed-old");
        let small_skew = read(&f).unwrap();
        assert!(is_fresh(&small_skew));

        make_card(&reused_addr, now_secs() + 3600, "sess-crashed-old");
        let future_skew = read(&f).unwrap();
        assert!(
            !is_fresh(&future_skew),
            "future timestamp beyond MAX_FUTURE_SKEW_SECS must NOT be considered fresh"
        );
        assert_eq!(
            probe_host(&future_skew),
            HostLiveness::Dead,
            "future-skewed card on port reused by another room must be Dead"
        );

        // 2. Aged file + future-skewed beat + port reused by another room -> Dead (NOT Reachable).
        backdate_mtime(&lock_path(&f), STALE_SECS + 60);
        assert_eq!(
            probe_host_for_file(&f, &future_skew),
            HostLiveness::Dead,
            "aged lock card with future clock skew on reused port must be Dead"
        );

        // 3. Even a freshly-written card (`is_fresh == true`) MUST still verify `CardIdentity`
        //    and NEVER report `Reachable` when a different room answers the port!
        make_card(&reused_addr, now_secs(), "sess-crashed-old");
        let fresh_wrong_port = read(&f).unwrap();
        assert!(is_fresh(&fresh_wrong_port));
        assert_eq!(
            probe_host_for_file(&f, &fresh_wrong_port),
            HostLiveness::UnreachableButFresh,
            "fresh card pointing to another room on reused port must NEVER be Reachable"
        );
        backdate_mtime(&lock_path(&f), STALE_SECS + 60);
        assert_eq!(
            probe_host_for_file(&f, &fresh_wrong_port),
            HostLiveness::Dead,
            "aged card with fresh-looking beat on reused port must be Dead"
        );

        drop(mock_room);
        assert!(
            mock_exited.load(std::sync::atomic::Ordering::Acquire),
            "mock room listener thread must exit cleanly on drop"
        );
        assert!(
            std::net::TcpStream::connect_timeout(
                &reused_sock,
                std::time::Duration::from_millis(200),
            )
            .is_err(),
            "mock room listener port must be released on drop"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m1_parse_winsock_address_list_handles_multi_addr_and_rejects_malformed_bounds() {
        const AF_INET: u16 = 2;
        let addr_off = core::mem::offset_of!(WinSocketAddressList, address);
        let item_sz = core::mem::size_of::<WinSocketAddress>();
        let sa_sz = core::mem::size_of::<WinSockAddrIn>();

        // Build a synthetic buffer with 4 entries:
        // [0] 192.168.10.5 (valid LAN)
        // [1] 127.0.0.1    (loopback -> filtered)
        // [2] 169.254.1.9  (link-local -> filtered)
        // [3] 10.20.30.40  (valid LAN, intentionally stored at an unaligned byte offset!)
        let mut buf = vec![0u64; 64];
        let base = buf.as_mut_ptr() as *mut u8;
        let sa_start = addr_off + 4 * item_sz;
        let sa_offsets = [sa_start, sa_start + sa_sz, sa_start + 2 * sa_sz, sa_start + 3 * sa_sz + 1];
        let addrs: [[u8; 4]; 4] = [
            [192, 168, 10, 5],
            [127, 0, 0, 1],
            [169, 254, 1, 9],
            [10, 20, 30, 40],
        ];
        let total_bytes = sa_offsets[3] + sa_sz;
        unsafe {
            core::ptr::write_unaligned(base as *mut i32, 4i32);
            for i in 0..4 {
                let sa_ptr = base.add(sa_offsets[i]);
                let sa = WinSockAddrIn {
                    sin_family: AF_INET,
                    sin_port: 0,
                    sin_addr: addrs[i],
                    sin_zero: [0; 8],
                };
                core::ptr::write_unaligned(sa_ptr as *mut WinSockAddrIn, sa);
                let item = WinSocketAddress {
                    lp_sockaddr: sa_ptr as *const WinSockAddrIn,
                    i_sockaddr_length: sa_sz as i32,
                };
                core::ptr::write_unaligned(
                    base.add(addr_off + i * item_sz) as *mut WinSocketAddress,
                    item,
                );
            }
        }
        assert_eq!(
            parse_winsock_address_list(&buf, total_bytes),
            vec![
                std::net::Ipv4Addr::new(192, 168, 10, 5),
                std::net::Ipv4Addr::new(10, 20, 30, 40),
            ]
        );

        // Truncated bytes_ret cuts off entry 3's sockaddr -> only entry 0 survives.
        assert_eq!(
            parse_winsock_address_list(&buf, sa_offsets[3] + sa_sz - 1),
            vec![std::net::Ipv4Addr::new(192, 168, 10, 5)]
        );
        // bytes_ret larger than buffer -> empty.
        assert!(parse_winsock_address_list(&buf, buf.len() * 8 + 1).is_empty());
        // bytes_ret smaller than header -> empty.
        assert!(parse_winsock_address_list(&buf, 2).is_empty());

        // Negative i_sockaddr_length and out-of-bounds lp_sockaddr must be ignored safely.
        unsafe {
            let bad_neg = WinSocketAddress {
                lp_sockaddr: base.add(sa_offsets[0]) as *const WinSockAddrIn,
                i_sockaddr_length: -1,
            };
            core::ptr::write_unaligned(
                base.add(addr_off) as *mut WinSocketAddress,
                bad_neg,
            );
            let bad_oob = WinSocketAddress {
                lp_sockaddr: base.add(total_bytes + 64) as *const WinSockAddrIn,
                i_sockaddr_length: sa_sz as i32,
            };
            core::ptr::write_unaligned(
                base.add(addr_off + 3 * item_sz) as *mut WinSocketAddress,
                bad_oob,
            );
        }
        assert!(parse_winsock_address_list(&buf, total_bytes).is_empty());

        // Negative i_address_count -> empty.
        unsafe {
            core::ptr::write_unaligned(base as *mut i32, -5i32);
        }
        assert!(parse_winsock_address_list(&buf, total_bytes).is_empty());
    }

    #[test]
    fn m2_claim_marker_contention_errors_and_stale_only_dead_cleanup() {
        // 303 (ERROR_DELETE_PENDING) must be classified as lock contention.
        for code in [32, 33, 80, 183, 303] {
            let err = std::io::Error::from_raw_os_error(code);
            assert!(
                is_claim_marker_contention_error(&err),
                "OS error {code} must be treated as lock contention"
            );
        }
        assert!(is_claim_marker_contention_error(&std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "exists"
        )));
        // A share that denies `DELETE_ON_CLOSE` (5) must still get the plain marker.
        for non_contention in [1, 5, 50, 87] {
            let err = std::io::Error::from_raw_os_error(non_contention);
            assert!(
                !is_claim_marker_contention_error(&err),
                "OS error {non_contention} should allow fallback"
            );
        }

        // cleanup_stale_aux_files deletes only `.dead-*` older than STALE_SECS, preserving fresh ones.
        let dir = crate::test_env::scratch("m2-dead-cleanup-age");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("aux.xlsx");
        std::fs::write(&f, b"x").unwrap();
        ensure_sidecar_dir(&f).unwrap();

        let fresh_dead = dead_claim_path(&f, "active-contender").unwrap();
        let stale_dead = dead_claim_path(&f, "abandoned-old").unwrap();
        std::fs::write(&fresh_dead, b"").unwrap();
        std::fs::write(&stale_dead, b"").unwrap();
        backdate_mtime(&stale_dead, STALE_SECS + 30);

        cleanup_stale_aux_files(&f);
        assert!(
            fresh_dead.exists(),
            "fresh active .dead-* marker must survive cleanup_stale_aux_files"
        );
        assert!(
            !stale_dead.exists(),
            "stale .dead-* marker older than STALE_SECS must be deleted"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn l2_finish_new_election_file_removes_empty_elect_on_write_error() {
        let dir = crate::test_env::scratch("l2-elect-write-fail");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("elect_fail.xlsx");
        std::fs::write(&f, b"x").unwrap();
        ensure_sidecar_dir(&f).unwrap();

        let ep = elect_path(&f);
        let created = create_new_hidden(&ep).unwrap();
        assert!(ep.exists());
        let res = finish_new_election_file(&ep, created, |_file| {
            Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "simulated disk full",
            ))
        });
        assert!(res.is_err());
        assert!(
            !ep.exists(),
            "newly created 0-byte .elect must be unlinked when write/flush fails"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
pub(crate) mod test_mock_room {
    use std::io::Write;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;
    use std::time::Duration;

    /// RAII-guarded mock TCP listener for collaboration room-identity tests.
    /// Dropping the guard flips the stop flag, wakes `accept()` with a loopback
    /// connect, and joins the worker thread so sockets and threads never leak.
    pub(crate) struct MockRoomListener {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        exited: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockRoomListener {
        pub(crate) fn start(greeting: String) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock room listener");
            let addr = listener.local_addr().expect("mock room local_addr");
            let stop = Arc::new(AtomicBool::new(false));
            let exited = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let exited_bg = Arc::clone(&exited);
            let handle = std::thread::spawn(move || {
                let mut held = Vec::new();
                for incoming in listener.incoming() {
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                    if let Ok(mut stream) = incoming {
                        let _ = writeln!(stream, "{greeting}");
                        let _ = stream.flush();
                        held.push(stream);
                    }
                    if stop_bg.load(Ordering::Acquire) {
                        break;
                    }
                }
                drop(held);
                drop(listener);
                exited_bg.store(true, Ordering::Release);
            });
            Self {
                addr,
                stop,
                exited,
                handle: Some(handle),
            }
        }

        pub(crate) fn addr_string(&self) -> String {
            self.addr.to_string()
        }

        pub(crate) fn socket_addr(&self) -> SocketAddr {
            self.addr
        }

        pub(crate) fn exited_flag(&self) -> Arc<AtomicBool> {
            Arc::clone(&self.exited)
        }
    }

    impl Drop for MockRoomListener {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            // Drop the wake-up client stream immediately before joining so the
            // client side initiates FIN and the listener releases cleanly.
            drop(TcpStream::connect_timeout(
                &self.addr,
                Duration::from_millis(500),
            ));
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(test)]
mod m5p2d_sync;

#[cfg(test)]
mod m5p3b_tests {
    #[test]
    fn m5p3b_681_overflow_timeout_migration_preserves_per_path_fifo_order() {
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        let env = crate::test_env::TestEnv::new("m5p3b-681-overflow-fifo");
        let target_file = env.path("shared-root").join("ledger.xlsx");
        let target_key = super::lock_io_root_key(&target_file);
        let pool = Mutex::new(super::LockIoPool::default());

        struct ReleaseGuard(Vec<Option<mpsc::Sender<()>>>);
        impl Drop for ReleaseGuard {
            fn drop(&mut self) {
                self.0.clear();
            }
        }

        let mut busy_roots = Vec::with_capacity(super::MAX_LOCK_IO_WORKERS);
        let mut releases = ReleaseGuard(Vec::with_capacity(super::MAX_LOCK_IO_WORKERS));
        for i in 0..super::MAX_LOCK_IO_WORKERS {
            let (etx, erx) = mpsc::channel();
            let (rtx, rrx) = mpsc::channel();
            let root = format!(r"\\mock-m5p3b-681-{i:02}\share");
            super::LockIoPool::dispatch_to_root(
                &pool,
                &root,
                super::LockIoOp::TestBlock {
                    entered: etx,
                    release: rrx,
                },
            );
            erx.recv_timeout(Duration::from_secs(5))
                .expect("busy worker must enter TestBlock");
            busy_roots.push(root);
            releases.0.push(Some(rtx));
        }

        let calls = Arc::new(Mutex::new(Vec::<u32>::new()));
        let submit = |num: u32| {
            let log = Arc::clone(&calls);
            let op_file = env.path(&format!("no-card-{num}.xlsx"));
            let pending_key = super::pending_write_key_for_lock_path(&super::lock_path(&op_file));
            super::register_pending_write_path(&pending_key);
            super::LOCK_IO_PENDING_WRITES.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            super::LockIoPool::dispatch_to_root(
                &pool,
                &target_key,
                super::LockIoOp::WithdrawHostSession {
                    file: op_file,
                    session: format!("m5p3b-681-{num}"),
                    after: Some(Box::new(move || {
                        log.lock().unwrap().push(num);
                    })),
                },
            );
        };

        // 1. Dispatch op #1 for root #17 while all 16 worker slots are busy -> overflow route.
        submit(1);
        let before = super::LockIoPool::collect_for_path(&pool, &target_file);
        assert_eq!(before.len(), 1, "overflow root must map to one worker");

        // 2. Bounded UI flush times out and marks that overflow worker stalled.
        assert!(
            !super::flush_workers_bounded(&before),
            "blocked overflow worker must time out and enter stalled state"
        );

        // 3. Free a DIFFERENT worker slot so eviction could migrate root #17 away from `before[0]`.
        let (other_idx, other_worker) = {
            let guard = pool.lock().unwrap();
            let idx = busy_roots
                .iter()
                .position(|k| {
                    guard
                        .workers
                        .get(k)
                        .is_some_and(|w| !Arc::ptr_eq(&before[0], w))
                })
                .expect("must have another busy worker distinct from overflow target");
            let w = Arc::clone(guard.workers.get(&busy_roots[idx]).unwrap());
            (idx, w)
        };
        releases.0[other_idx].take();
        assert!(
            super::flush_workers_timeout(&[Arc::clone(&other_worker)], Duration::from_secs(2)),
            "released other worker must drain before op #2"
        );
        let idle_dl = Instant::now() + Duration::from_secs(2);
        while other_worker
            .in_flight
            .load(std::sync::atomic::Ordering::Acquire)
            != 0
        {
            assert!(Instant::now() < idle_dl, "other worker never became idle");
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(other_worker);

        // 4. Dispatch op #2 on the same root #17 while op #1 is still blocked on `before[0]`.
        submit(2);
        let after_submit2 = super::LockIoPool::collect_for_path(&pool, &target_file);
        assert_eq!(after_submit2.len(), 1);
        assert!(
            Arc::ptr_eq(&before[0], &after_submit2[0]),
            "#681: root #17 must stay pinned to its original overflow worker while op #1 is pending"
        );
        let flushed_while_blocked =
            super::flush_workers_timeout(&after_submit2, Duration::from_millis(150));
        let done_while_blocked = calls.lock().unwrap().clone();

        // 5. Release ONLY the original overflow worker (`wa_idx`) and confirm ops #1 and #2
        //    recover in strict FIFO order [1, 2].
        let wa_idx = {
            let guard = pool.lock().unwrap();
            busy_roots
                .iter()
                .position(|k| {
                    guard
                        .workers
                        .get(k)
                        .is_some_and(|w| Arc::ptr_eq(&before[0], w))
                })
                .expect("original overflow worker must belong to one of the 16 busy roots")
        };
        releases.0[wa_idx].take();
        assert!(
            super::flush_workers_timeout(&after_submit2, Duration::from_secs(5)),
            "#681: per-path flush must succeed once original overflow worker recovers"
        );
        let recovered_order = calls.lock().unwrap().clone();
        assert!(
            !flushed_while_blocked,
            "#681: per-path flush must not report success while op #1 is still blocked (done={done_while_blocked:?})"
        );
        assert!(
            done_while_blocked.is_empty(),
            "#681: op #2 must not overtake blocked op #1 on the same root (done={done_while_blocked:?})"
        );
        assert_eq!(
            recovered_order,
            vec![1, 2],
            "#681: per-path FIFO order must remain [1, 2] after overflow worker timeout and recovery"
        );
        // Ensure `before[0]` finishes clearing `pending` and `stalled` before Step 6.
        let drain_dl = Instant::now() + Duration::from_secs(2);
        while before[0]
            .in_flight
            .load(std::sync::atomic::Ordering::Acquire)
            != 0
        {
            assert!(Instant::now() < drain_dl, "recovered worker never reached idle");
            std::thread::sleep(Duration::from_millis(2));
        }

        // 6. Post-drain migration: now that root #17 has 0 pending ops on `before[0]`, re-blocking
        //    and stalling `before[0]` on its primary mock root must allow root #17's op #3 to
        //    cleanly migrate to a fresh healthy slot without blocking on `before[0]`.
        let (etx3, erx3) = mpsc::channel();
        let (rtx3, rrx3) = mpsc::channel();
        super::LockIoPool::dispatch_to_root(
            &pool,
            &busy_roots[wa_idx],
            super::LockIoOp::TestBlock {
                entered: etx3,
                release: rrx3,
            },
        );
        erx3.recv_timeout(Duration::from_secs(5))
            .expect("primary root worker must re-enter TestBlock");
        releases.0.push(Some(rtx3));
        assert!(
            !super::flush_workers_bounded(&before),
            "re-blocked overflow worker must time out and enter stalled state again"
        );
        submit(3);
        let after_migrate = super::LockIoPool::collect_for_path(&pool, &target_file);
        assert_eq!(after_migrate.len(), 1);
        assert!(
            !Arc::ptr_eq(&before[0], &after_migrate[0]),
            "#681: once prior ops drained, root #17 must migrate away from a newly stalled overflow worker"
        );
        assert!(
            super::flush_workers_timeout(&after_migrate, Duration::from_secs(2)),
            "#681: migrated op #3 must complete immediately without waiting on stalled overflow worker"
        );
        let migrated_order = calls.lock().unwrap().clone();

        // Release all remaining blocked workers and wait for full drain before final assertion.
        releases.0.clear();
        let all_workers = super::LockIoPool::collect_all(&pool);
        assert!(
            super::flush_workers_timeout(&all_workers, Duration::from_secs(5)),
            "all workers must drain after releasing test blocks"
        );
        assert_eq!(
            migrated_order,
            vec![1, 2, 3],
            "#681: post-drain migration must execute op #3 cleanly after [1, 2]"
        );
    }
}
