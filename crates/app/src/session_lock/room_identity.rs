//! 核对占用卡与实际应答者是不是同一间房。
//!
//! 异常退出会留下占用卡，而端口会被后来的房间重用。只凭端口能连通，会把本机刚开的房间、
//! 另一个窗口或同事机器上的其他房间误认成卡上的旧主持人。

use super::{LockInfo, local_lan_ips};
use std::collections::HashMap;
use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 房间在连通后立即发出首包。等不到就维持“在线”结论，不拖慢多网卡探活。
/// 本机回环接口与 `probe_single_sock` 一致使用更短上限，避免无首包应答者在短心跳窗口内触发租约误判。
const GREETING_WAIT: Duration = Duration::from_millis(400);
const GREETING_WAIT_LOOPBACK: Duration = Duration::from_millis(120);
const GREETING_MAX_BYTES: usize = 4096;

/// 房间在握手首包里公开的身份标记。会话号是占用卡的围栏令牌，只公开摘要。
pub(crate) fn room_tag(session: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("cellan-room-tag-v1:{session}").as_bytes());
    hex::encode(&digest[..16])
}

fn own_rooms() -> &'static Mutex<HashMap<u16, String>> {
    static ROOMS: OnceLock<Mutex<HashMap<u16, String>>> = OnceLock::new();
    ROOMS.get_or_init(Default::default)
}

/// 本进程正在监听的房间端口，随监听线程退出而注销。
pub(crate) struct OwnRoomPort {
    port: u16,
    session: String,
}

impl OwnRoomPort {
    pub(crate) fn register(port: u16, session: &str) -> Self {
        let session = session.to_owned();
        own_rooms().lock().unwrap_or_else(|e| e.into_inner()).insert(port, session.clone());
        Self { port, session }
    }
}

impl Drop for OwnRoomPort {
    fn drop(&mut self) {
        let mut rooms = own_rooms().lock().unwrap_or_else(|e| e.into_inner());
        if rooms.get(&self.port) == Some(&self.session) {
            rooms.remove(&self.port);
        }
    }
}

/// 该地址由本进程的另一间房监听，卡上的主持人不可能同时占着它。
pub(super) fn held_by_another_own_room(sock: &SocketAddr, info: &LockInfo) -> bool {
    let other = own_rooms()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&sock.port())
        .is_some_and(|session| *session != info.session);
    other
        && (sock.ip().is_loopback()
            || local_lan_ips().iter().any(|ip| ip.parse() == Ok(sock.ip())))
}

/// 占用卡声明的房间身份。
#[derive(Clone)]
pub(super) struct CardIdentity {
    tag: String,
    protocol_gen: Option<u16>,
}

impl CardIdentity {
    pub(super) fn of(info: &LockInfo) -> Self {
        Self { tag: room_tag(&info.session), protocol_gen: info.protocol_gen }
    }

    /// 读取握手首包核对身份。只有确认是另一间房才返回 `false`；对方没有应答、不发标记，
    /// 或首包无法识别时，仍按在线处理，不能据此抢占主持。
    pub(super) fn may_answer(&self, stream: &TcpStream) -> bool {
        let Some(line) = read_greeting(stream) else { return true };
        match sheetcore::sync::decode_msg_json_bounded(&line) {
            Some(sheetcore::sync::Msg::ChallengeSalt { protocol_gen, room_tag, .. }) => {
                if !room_tag.is_empty() {
                    return room_tag == self.tag;
                }
                // v2.17 及更早的房间不发标记。同一间房的代际不会变。
                protocol_gen == 0 || self.protocol_gen.is_none_or(|card| card == protocol_gen)
            }
            _ => true,
        }
    }
}

fn read_greeting(mut stream: &TcpStream) -> Option<Vec<u8>> {
    let wait = if stream.peer_addr().is_ok_and(|a| a.ip().is_loopback()) {
        GREETING_WAIT_LOOPBACK
    } else {
        GREETING_WAIT
    };
    let deadline = Instant::now() + wait;
    let mut line = Vec::new();
    let mut chunk = [0u8; 512];
    while line.len() < GREETING_MAX_BYTES {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        stream.set_read_timeout(Some(left)).ok()?;
        let n = stream.read(&mut chunk).ok().filter(|n| *n > 0)?;
        if let Some(end) = chunk[..n].iter().position(|b| *b == b'\n') {
            line.extend_from_slice(&chunk[..end]);
            return Some(line);
        }
        line.extend_from_slice(&chunk[..n]);
    }
    None
}
