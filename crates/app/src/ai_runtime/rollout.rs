//! Append-only JSONL session rollout recorder for replay, audit, and recovery.
//!
//! Owned by Wave-2 worker `runtime-core`.
//!
//! Security & test-isolation invariants:
//! - Never writes API keys, bearer tokens, or secret headers into rollout files.
//! - Always respects isolated `%LOCALAPPDATA%` under `TestEnv` (never writes to
//!   the developer's real profile or repository during tests).
//! - Each line is a self-contained [`RolloutRecord`] JSON object so partial
//!   writes or crashes leave all prior lines readable.
//! - Uses a dedicated background writer thread with buffered I/O, explicit
//!   [`RolloutRecorder::flush`], bounded retention / size rotation, and clean
//!   [`RolloutRecorder::close`] / [`RolloutRecorder::stop`] teardown.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::SystemTime;

use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256};

use super::context::SessionTranscript;
use super::protocol::{
    AgentItem, ApprovalDecision, ApprovalRule, ROLLOUT_SCHEMA_VERSION, RolloutPayload,
    RolloutRecord, SessionId, TurnId, now_unix_ms,
};

/// Default per-file rotation limit (8 MiB).
pub const DEFAULT_MAX_ROLLOUT_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Default maximum number of rollout files kept per document directory.
pub const DEFAULT_MAX_SESSIONS_PER_DOC: usize = 20;
/// Default aggregate byte budget per document rollout directory (64 MiB).
pub const DEFAULT_MAX_TOTAL_BYTES_PER_DOC: u64 = 64 * 1024 * 1024;
/// Auto-flush buffer threshold inside the writer thread (8 KiB).
const WRITER_FLUSH_THRESHOLD_BYTES: usize = 8 * 1024;
/// Bounded capacity for the background rollout writer queue (F47).
const ROLLOUT_WRITER_QUEUE_CAP: usize = 256;

/// Bounded retention and file-size rotation settings for [`RolloutRecorder`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RolloutRetentionPolicy {
    pub max_file_bytes: u64,
    pub max_sessions_per_doc: usize,
    pub max_total_bytes_per_doc: u64,
}

impl Default for RolloutRetentionPolicy {
    fn default() -> Self {
        Self {
            max_file_bytes: DEFAULT_MAX_ROLLOUT_FILE_BYTES,
            max_sessions_per_doc: DEFAULT_MAX_SESSIONS_PER_DOC,
            max_total_bytes_per_doc: DEFAULT_MAX_TOTAL_BYTES_PER_DOC,
        }
    }
}

/// Reconstructed runtime state loaded from an existing JSONL rollout file.
#[derive(Clone, Debug, Default)]
pub struct ResumedSessionState {
    pub session_id: SessionId,
    pub transcript: SessionTranscript,
    /// Historical decisions for audit only. Never seed live grants from this list.
    pub approval_rules: Vec<ApprovalRule>,
    pub last_seq: u64,
    pub last_turn_id: TurnId,
    pub skipped_corrupt_lines: usize,
    /// Also true for missing rotation segments or a legacy text-only remote window.
    pub context_incomplete: bool,
}

// ============================================================================
// Path Isolation & Doc-Key Helpers
// ============================================================================

/// Sanitizes an arbitrary identifier into a safe ASCII filename/directory segment.
#[must_use]
pub fn sanitize_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for ch in raw.chars() {
        if out.len() >= 64 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "default".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Computes a stable, filesystem-safe `<doc-key>` directory name for a workbook.
#[must_use]
pub fn doc_key_for_workbook(workbook_path: Option<&Path>, doc_uid: Option<u64>) -> String {
    if let Some(path) = workbook_path {
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let normalized = abs
            .to_string_lossy()
            .replace('\\', "/")
            .to_lowercase();
        let stripped = if let Some(unc) = normalized.strip_prefix("//?/unc/") {
            format!("//{unc}")
        } else {
            normalized
                .strip_prefix("//?/")
                .unwrap_or(&normalized)
                .to_owned()
        };
        let digest = hex::encode(Sha256::digest(stripped.as_bytes()));
        return format!("wb-{}", &digest[..32]);
    }
    if let Some(uid) = doc_uid {
        // Document UIDs start over on process startup. Never auto-bind an unrelated draft.
        static PROCESS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let nonce = PROCESS.get_or_init(|| {
            sheetcore::notes::new_ooxml_guid().trim_matches(['{', '}']).to_owned()
        });
        return format!("unsaved-{nonce}-{uid:016x}");
    }
    "scratch".to_owned()
}

fn check_safe_storage_dir(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x400 != 0 {
                    return Err(format!("会话日志目录不能是重解析点: {}", path.display()));
                }
            }
            if !meta.is_dir() {
                return Err(format!("会话日志路径不是有效目录: {}", path.display()));
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("检查会话日志目录失败 {}: {e}", path.display())),
    }
}

/// Resolves `%LOCALAPPDATA%\CELLAN\ai_rollouts\<doc-key>\` strictly from the
/// live `LOCALAPPDATA` environment variable (honoring `TestEnv` isolation).
pub fn resolve_rollout_dir(doc_key: &str) -> Result<PathBuf, String> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .ok_or_else(|| "无法定位有效的 LOCALAPPDATA 目录".to_owned())?;

    let cellan_dir = local_app_data.join("CELLAN");
    let rollouts_root = cellan_dir.join("ai_rollouts");
    let doc_dir = rollouts_root.join(sanitize_path_segment(doc_key));

    for dir in [&cellan_dir, &rollouts_root, &doc_dir] {
        check_safe_storage_dir(dir)?;
    }
    fs::create_dir_all(&doc_dir)
        .map_err(|e| format!("创建会话日志目录失败 {}: {e}", doc_dir.display()))?;
    Ok(doc_dir)
}

// ============================================================================
// Credential / Secret Redaction
// ============================================================================

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "input_tokens"
            | "cached_input_tokens"
            | "output_tokens"
            | "reasoning_tokens"
            | "total_tokens"
            | "tokens_before"
            | "tokens_after"
            | "max_context_tokens"
            | "estimated_tokens_before"
            | "estimated_tokens_after"
    ) {
        return false;
    }
    [
        "api_key",
        "apikey",
        "authorization",
        "password",
        "passwd",
        "secret",
        "private_key",
        "access_token",
        "refresh_token",
        "x-api-key",
        "x_api_key",
        "set-cookie",
        "cookie",
        "bearer",
        "credential",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn scrub_prefixed_token(input: &str, prefix: &str, min_tail: usize, replacement: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(prefix) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + prefix.len()..];
        let token_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.'))
            .count();
        if token_len >= min_tail {
            out.push_str(replacement);
            rest = &after[token_len..];
        } else {
            out.push_str(prefix);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn scrub_bearer_tokens(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle = "bearer ";
    if !lower.contains(needle) {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find(needle) {
        let start = cursor + rel;
        out.push_str(&input[cursor..start]);
        let after_idx = start + needle.len();
        let after = &input[after_idx..];
        let tok_len = after
            .bytes()
            .take_while(|b| !b.is_ascii_whitespace() && !matches!(*b, b'"' | b'\'' | b',' | b'}'))
            .count();
        if tok_len >= 8 {
            out.push_str("Bearer [REDACTED]");
            cursor = after_idx + tok_len;
        } else {
            out.push_str(&input[start..after_idx]);
            cursor = after_idx;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn scrub_basic_auth_tokens(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle = "basic ";
    if !lower.contains(needle) {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find(needle) {
        let start = cursor + rel;
        out.push_str(&input[cursor..start]);
        let after_idx = start + needle.len();
        let after = &input[after_idx..];
        let tok_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(*b, b'+' | b'/' | b'=' | b'-' | b'_'))
            .count();
        let prefix_ok = start == 0
            || !input.as_bytes()[start - 1].is_ascii_alphanumeric();
        if prefix_ok && tok_len >= 8 {
            out.push_str("Basic [REDACTED]");
            cursor = after_idx + tok_len;
        } else {
            out.push_str(&input[start..after_idx]);
            cursor = after_idx;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn scrub_header_secret(input: &str, header_prefix: &str, replacement_prefix: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle = header_prefix.to_ascii_lowercase();
    if !lower.contains(&needle) {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find(&needle) {
        let start = cursor + rel;
        out.push_str(&input[cursor..start]);
        let after_prefix = start + needle.len();
        let ws_len = input[after_prefix..]
            .bytes()
            .take_while(|b| *b == b' ' || *b == b'\t')
            .count();
        let val_start = after_prefix + ws_len;
        let val_len = input[val_start..]
            .bytes()
            .take_while(|b| {
                !b.is_ascii_whitespace()
                    && !matches!(*b, b'"' | b'\'' | b',' | b'}' | b';')
            })
            .count();
        if val_len > 0 {
            out.push_str(replacement_prefix);
            out.push_str("[REDACTED]");
            cursor = val_start + val_len;
        } else {
            out.push_str(&input[start..val_start]);
            cursor = val_start;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn scrub_url_credentials(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    if !lower.contains("://") || !input.contains('@') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find("://") {
        let scheme_end = cursor + rel + 3;
        out.push_str(&input[cursor..scheme_end]);
        let rest = &input[scheme_end..];
        let auth_end = rest
            .bytes()
            .take_while(|b| {
                !b.is_ascii_whitespace()
                    && !matches!(*b, b'/' | b'?' | b'#' | b'"' | b'\'' | b',' | b'}' | b')')
            })
            .count();
        let authority = &rest[..auth_end];
        if let Some(at_pos) = authority.rfind('@')
            && authority[..at_pos].contains(':')
        {
            out.push_str("[REDACTED]@");
            out.push_str(&authority[at_pos + 1..]);
            cursor = scheme_end + auth_end;
        } else {
            cursor = scheme_end;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn scrub_inline_kv_secrets(input: &str) -> String {
    let mut result = input.to_owned();
    let mut lower = result.to_ascii_lowercase();
    for key in [
        "api_key=",
        "apikey=",
        "x-api-key=",
        "password=",
        "passwd=",
        "secret=",
        "access_token=",
        "refresh_token=",
        "token=",
    ] {
        if !lower.contains(key) {
            continue;
        }
        let mut rebuilt = String::with_capacity(result.len());
        let mut cursor = 0usize;
        let mut replaced = false;
        while let Some(rel) = lower[cursor..].find(key) {
            let start = cursor + rel;
            // Avoid matching benign counters like `total_tokens=` or `input_tokens=`
            // (which already end with `s=`, not `token=`), and avoid partial matches
            // inside identifiers when matching `token=` unless preceded by delimiter.
            let prev_is_ident = start > 0
                && (result.as_bytes()[start - 1].is_ascii_alphanumeric()
                    || result.as_bytes()[start - 1] == b'_');
            if key == "token=" && prev_is_ident {
                rebuilt.push_str(&result[cursor..start + key.len()]);
                cursor = start + key.len();
                continue;
            }
            rebuilt.push_str(&result[cursor..start + key.len()]);
            let val_start = start + key.len();
            let val_len = result[val_start..]
                .bytes()
                .take_while(|b| !b.is_ascii_whitespace() && !matches!(*b, b'&' | b'"' | b'\'' | b',' | b'}'))
                .count();
            if val_len > 0 {
                rebuilt.push_str("[REDACTED]");
                cursor = val_start + val_len;
                replaced = true;
            } else {
                cursor = val_start;
            }
        }
        if replaced {
            rebuilt.push_str(&result[cursor..]);
            result = rebuilt;
            lower = result.to_ascii_lowercase();
        }
    }
    result
}

const TRIG_BEARER: u8 = 1 << 0;
const TRIG_BASIC: u8 = 1 << 1;
const TRIG_X_API_KEY: u8 = 1 << 2;
const TRIG_URL_CRED: u8 = 1 << 3;
const TRIG_SK: u8 = 1 << 4;
const TRIG_GHP: u8 = 1 << 5;
const TRIG_AKIA: u8 = 1 << 6;
const TRIG_KV: u8 = 1 << 7;

/// Single-pass byte prefilter detecting whether `raw` could match any secret pattern.
#[inline]
fn scan_secret_triggers(bytes: &[u8]) -> u8 {
    let len = bytes.len();
    let mut mask = 0u8;
    let mut has_scheme = false;
    let mut has_at = false;
    let mut i = 0usize;
    while i < len {
        match bytes[i] {
            b'b' | b'B' => {
                if (mask & TRIG_BEARER) == 0
                    && i + 7 <= len
                    && bytes[i..i + 7].eq_ignore_ascii_case(b"bearer ")
                {
                    mask |= TRIG_BEARER;
                } else if (mask & TRIG_BASIC) == 0
                    && i + 6 <= len
                    && bytes[i..i + 6].eq_ignore_ascii_case(b"basic ")
                {
                    mask |= TRIG_BASIC;
                }
            }
            b'x' | b'X' => {
                if (mask & TRIG_X_API_KEY) == 0
                    && i + 10 <= len
                    && bytes[i..i + 10].eq_ignore_ascii_case(b"x-api-key:")
                {
                    mask |= TRIG_X_API_KEY;
                }
            }
            b':' => {
                if !has_scheme && i + 3 <= len && bytes[i + 1] == b'/' && bytes[i + 2] == b'/' {
                    has_scheme = true;
                }
            }
            b'@' => {
                has_at = true;
            }
            b's' => {
                if (mask & TRIG_SK) == 0 && i + 3 <= len && bytes[i + 1] == b'k' && bytes[i + 2] == b'-' {
                    mask |= TRIG_SK;
                }
            }
            b'g' => {
                if (mask & TRIG_GHP) == 0 && i + 4 <= len && &bytes[i..i + 4] == b"ghp_" {
                    mask |= TRIG_GHP;
                }
            }
            b'A' => {
                if (mask & TRIG_AKIA) == 0 && i + 4 <= len && &bytes[i..i + 4] == b"AKIA" {
                    mask |= TRIG_AKIA;
                }
            }
            b'=' => {
                if (mask & TRIG_KV) == 0 && i > 0 && bytes[i - 1].is_ascii_alphabetic() {
                    mask |= TRIG_KV;
                }
            }
            _ => {}
        }
        i += 1;
    }
    if has_scheme && has_at {
        mask |= TRIG_URL_CRED;
    }
    mask
}

fn redact_secrets_cow(raw: &str) -> Cow<'_, str> {
    let mask = scan_secret_triggers(raw.as_bytes());
    if mask == 0 {
        return Cow::Borrowed(raw);
    }
    let mut cur = Cow::Borrowed(raw);
    if (mask & TRIG_BEARER) != 0 {
        cur = Cow::Owned(scrub_bearer_tokens(&cur));
    }
    if (mask & TRIG_BASIC) != 0 {
        cur = Cow::Owned(scrub_basic_auth_tokens(&cur));
    }
    if (mask & TRIG_X_API_KEY) != 0 {
        cur = Cow::Owned(scrub_header_secret(&cur, "x-api-key:", "x-api-key: "));
    }
    if (mask & TRIG_URL_CRED) != 0 {
        cur = Cow::Owned(scrub_url_credentials(&cur));
    }
    if (mask & TRIG_SK) != 0 {
        let s1 = scrub_prefixed_token(&cur, "sk-proj-", 12, "sk-[REDACTED]");
        cur = Cow::Owned(scrub_prefixed_token(&s1, "sk-", 16, "sk-[REDACTED]"));
    }
    if (mask & TRIG_GHP) != 0 {
        cur = Cow::Owned(scrub_prefixed_token(&cur, "ghp_", 16, "[REDACTED]"));
    }
    if (mask & TRIG_AKIA) != 0 {
        cur = Cow::Owned(scrub_prefixed_token(&cur, "AKIA", 14, "[REDACTED]"));
    }
    if (mask & TRIG_KV) != 0 {
        cur = Cow::Owned(scrub_inline_kv_secrets(&cur));
    }
    cur
}

/// Redacts API keys, bearer/basic auth headers, inline secret query/header
/// values, and embedded URL credentials from arbitrary text before persisting
/// to rollout logs or surfacing upstream error previews.
#[must_use]
pub(crate) fn redact_secrets_in_text(raw: &str) -> String {
    redact_secrets_cow(raw).into_owned()
}

#[cfg(test)]
fn sanitize_json_value(val: &mut JsonValue) {
    match val {
        JsonValue::String(s) => {
            if let Cow::Owned(cleaned) = redact_secrets_cow(s)
                && cleaned != *s
            {
                *s = cleaned;
            }
        }
        JsonValue::Array(arr) => {
            for item in arr {
                sanitize_json_value(item);
            }
        }
        JsonValue::Object(map) => {
            for (key, child) in map.iter_mut() {
                if is_secret_key(key) {
                    *child = JsonValue::String("[REDACTED]".to_owned());
                } else {
                    sanitize_json_value(child);
                }
            }
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => {}
    }
}

/// Zero-allocation serde key probe returning `true` when a serialized map key
/// matches [`is_secret_key`].
struct SecretKeyProbe;

#[derive(Debug)]
struct KeyProbeErr;

impl std::fmt::Display for KeyProbeErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("non-string key")
    }
}

impl std::error::Error for KeyProbeErr {}

impl serde::ser::Error for KeyProbeErr {
    fn custom<T: std::fmt::Display>(_msg: T) -> Self {
        Self
    }
}

impl serde::Serializer for SecretKeyProbe {
    type Ok = bool;
    type Error = KeyProbeErr;
    type SerializeSeq = serde::ser::Impossible<bool, KeyProbeErr>;
    type SerializeTuple = serde::ser::Impossible<bool, KeyProbeErr>;
    type SerializeTupleStruct = serde::ser::Impossible<bool, KeyProbeErr>;
    type SerializeTupleVariant = serde::ser::Impossible<bool, KeyProbeErr>;
    type SerializeMap = serde::ser::Impossible<bool, KeyProbeErr>;
    type SerializeStruct = serde::ser::Impossible<bool, KeyProbeErr>;
    type SerializeStructVariant = serde::ser::Impossible<bool, KeyProbeErr>;

    fn serialize_bool(self, _v: bool) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_i8(self, _v: i8) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_i16(self, _v: i16) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_i32(self, _v: i32) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_i64(self, _v: i64) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_u8(self, _v: u8) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_u16(self, _v: u16) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_u32(self, _v: u32) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_u64(self, _v: u64) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_f32(self, _v: f32) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_f64(self, _v: f64) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_char(self, _v: char) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_str(self, v: &str) -> Result<bool, KeyProbeErr> { Ok(is_secret_key(v)) }
    fn serialize_bytes(self, _v: &[u8]) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_none(self) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_some<T: ?Sized + serde::Serialize>(self, value: &T) -> Result<bool, KeyProbeErr> {
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<bool, KeyProbeErr> { Ok(false) }
    fn serialize_unit_variant(self, _: &'static str, _: u32, _: &'static str) -> Result<bool, KeyProbeErr> {
        Ok(false)
    }
    fn serialize_newtype_struct<T: ?Sized + serde::Serialize>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<bool, KeyProbeErr> {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: ?Sized + serde::Serialize>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<bool, KeyProbeErr> {
        Ok(false)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, KeyProbeErr> { Err(KeyProbeErr) }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, KeyProbeErr> { Err(KeyProbeErr) }
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Self::SerializeTupleStruct, KeyProbeErr> {
        Err(KeyProbeErr)
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, KeyProbeErr> {
        Err(KeyProbeErr)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, KeyProbeErr> { Err(KeyProbeErr) }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self::SerializeStruct, KeyProbeErr> {
        Err(KeyProbeErr)
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, KeyProbeErr> {
        Err(KeyProbeErr)
    }
}

#[inline]
fn key_matches_secret<K: ?Sized + serde::Serialize>(key: &K) -> bool {
    key.serialize(SecretKeyProbe).unwrap_or(false)
}

/// Streaming redacting `serde::Serializer` adapter that writes sanitized JSON
/// directly to the output buffer without allocating an intermediate `JsonValue`
/// DOM tree (F47).
struct RedactingSerializer<S>(S);

struct RedactingWrap<'a, T: ?Sized>(&'a T);

impl<T: ?Sized + serde::Serialize> serde::Serialize for RedactingWrap<'_, T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(RedactingSerializer(serializer))
    }
}

struct RedactingSeq<S>(S);
struct RedactingTuple<S>(S);
struct RedactingTupleStruct<S>(S);
struct RedactingTupleVariant<S>(S);
struct RedactingStruct<S>(S);
struct RedactingStructVariant<S>(S);

struct RedactingMap<S> {
    inner: S,
    next_value_is_secret: bool,
}

impl<S: serde::ser::SerializeSeq> serde::ser::SerializeSeq for RedactingSeq<S> {
    type Ok = S::Ok;
    type Error = S::Error;

    fn serialize_element<T: ?Sized + serde::Serialize>(&mut self, value: &T) -> Result<(), S::Error> {
        self.0.serialize_element(&RedactingWrap(value))
    }

    fn end(self) -> Result<S::Ok, S::Error> {
        self.0.end()
    }
}

impl<S: serde::ser::SerializeTuple> serde::ser::SerializeTuple for RedactingTuple<S> {
    type Ok = S::Ok;
    type Error = S::Error;

    fn serialize_element<T: ?Sized + serde::Serialize>(&mut self, value: &T) -> Result<(), S::Error> {
        self.0.serialize_element(&RedactingWrap(value))
    }

    fn end(self) -> Result<S::Ok, S::Error> {
        self.0.end()
    }
}

impl<S: serde::ser::SerializeTupleStruct> serde::ser::SerializeTupleStruct for RedactingTupleStruct<S> {
    type Ok = S::Ok;
    type Error = S::Error;

    fn serialize_field<T: ?Sized + serde::Serialize>(&mut self, value: &T) -> Result<(), S::Error> {
        self.0.serialize_field(&RedactingWrap(value))
    }

    fn end(self) -> Result<S::Ok, S::Error> {
        self.0.end()
    }
}

impl<S: serde::ser::SerializeTupleVariant> serde::ser::SerializeTupleVariant for RedactingTupleVariant<S> {
    type Ok = S::Ok;
    type Error = S::Error;

    fn serialize_field<T: ?Sized + serde::Serialize>(&mut self, value: &T) -> Result<(), S::Error> {
        self.0.serialize_field(&RedactingWrap(value))
    }

    fn end(self) -> Result<S::Ok, S::Error> {
        self.0.end()
    }
}

impl<S: serde::ser::SerializeStruct> serde::ser::SerializeStruct for RedactingStruct<S> {
    type Ok = S::Ok;
    type Error = S::Error;

    fn serialize_field<T: ?Sized + serde::Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), S::Error> {
        if is_secret_key(key) {
            self.0.serialize_field(key, "[REDACTED]")
        } else {
            self.0.serialize_field(key, &RedactingWrap(value))
        }
    }

    fn end(self) -> Result<S::Ok, S::Error> {
        self.0.end()
    }
}

impl<S: serde::ser::SerializeStructVariant> serde::ser::SerializeStructVariant
    for RedactingStructVariant<S>
{
    type Ok = S::Ok;
    type Error = S::Error;

    fn serialize_field<T: ?Sized + serde::Serialize>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), S::Error> {
        if is_secret_key(key) {
            self.0.serialize_field(key, "[REDACTED]")
        } else {
            self.0.serialize_field(key, &RedactingWrap(value))
        }
    }

    fn end(self) -> Result<S::Ok, S::Error> {
        self.0.end()
    }
}

impl<S: serde::ser::SerializeMap> serde::ser::SerializeMap for RedactingMap<S> {
    type Ok = S::Ok;
    type Error = S::Error;

    fn serialize_key<T: ?Sized + serde::Serialize>(&mut self, key: &T) -> Result<(), S::Error> {
        self.next_value_is_secret = key_matches_secret(key);
        self.inner.serialize_key(key)
    }

    fn serialize_value<T: ?Sized + serde::Serialize>(&mut self, value: &T) -> Result<(), S::Error> {
        if std::mem::take(&mut self.next_value_is_secret) {
            self.inner.serialize_value("[REDACTED]")
        } else {
            self.inner.serialize_value(&RedactingWrap(value))
        }
    }

    fn serialize_entry<K: ?Sized + serde::Serialize, V: ?Sized + serde::Serialize>(
        &mut self,
        key: &K,
        value: &V,
    ) -> Result<(), S::Error> {
        if key_matches_secret(key) {
            self.inner.serialize_entry(key, "[REDACTED]")
        } else {
            self.inner.serialize_entry(key, &RedactingWrap(value))
        }
    }

    fn end(self) -> Result<S::Ok, S::Error> {
        self.inner.end()
    }
}

impl<S: serde::Serializer> serde::Serializer for RedactingSerializer<S> {
    type Ok = S::Ok;
    type Error = S::Error;
    type SerializeSeq = RedactingSeq<S::SerializeSeq>;
    type SerializeTuple = RedactingTuple<S::SerializeTuple>;
    type SerializeTupleStruct = RedactingTupleStruct<S::SerializeTupleStruct>;
    type SerializeTupleVariant = RedactingTupleVariant<S::SerializeTupleVariant>;
    type SerializeMap = RedactingMap<S::SerializeMap>;
    type SerializeStruct = RedactingStruct<S::SerializeStruct>;
    type SerializeStructVariant = RedactingStructVariant<S::SerializeStructVariant>;

    fn serialize_bool(self, v: bool) -> Result<S::Ok, S::Error> { self.0.serialize_bool(v) }
    fn serialize_i8(self, v: i8) -> Result<S::Ok, S::Error> { self.0.serialize_i8(v) }
    fn serialize_i16(self, v: i16) -> Result<S::Ok, S::Error> { self.0.serialize_i16(v) }
    fn serialize_i32(self, v: i32) -> Result<S::Ok, S::Error> { self.0.serialize_i32(v) }
    fn serialize_i64(self, v: i64) -> Result<S::Ok, S::Error> { self.0.serialize_i64(v) }
    fn serialize_i128(self, v: i128) -> Result<S::Ok, S::Error> { self.0.serialize_i128(v) }
    fn serialize_u8(self, v: u8) -> Result<S::Ok, S::Error> { self.0.serialize_u8(v) }
    fn serialize_u16(self, v: u16) -> Result<S::Ok, S::Error> { self.0.serialize_u16(v) }
    fn serialize_u32(self, v: u32) -> Result<S::Ok, S::Error> { self.0.serialize_u32(v) }
    fn serialize_u64(self, v: u64) -> Result<S::Ok, S::Error> { self.0.serialize_u64(v) }
    fn serialize_u128(self, v: u128) -> Result<S::Ok, S::Error> { self.0.serialize_u128(v) }
    fn serialize_f32(self, v: f32) -> Result<S::Ok, S::Error> { self.0.serialize_f32(v) }
    fn serialize_f64(self, v: f64) -> Result<S::Ok, S::Error> { self.0.serialize_f64(v) }
    fn serialize_char(self, v: char) -> Result<S::Ok, S::Error> { self.0.serialize_char(v) }

    fn serialize_str(self, v: &str) -> Result<S::Ok, S::Error> {
        let cleaned = redact_secrets_cow(v);
        self.0.serialize_str(&cleaned)
    }

    fn serialize_bytes(self, v: &[u8]) -> Result<S::Ok, S::Error> { self.0.serialize_bytes(v) }
    fn serialize_none(self) -> Result<S::Ok, S::Error> { self.0.serialize_none() }

    fn serialize_some<T: ?Sized + serde::Serialize>(self, value: &T) -> Result<S::Ok, S::Error> {
        self.0.serialize_some(&RedactingWrap(value))
    }

    fn serialize_unit(self) -> Result<S::Ok, S::Error> { self.0.serialize_unit() }
    fn serialize_unit_struct(self, name: &'static str) -> Result<S::Ok, S::Error> {
        self.0.serialize_unit_struct(name)
    }
    fn serialize_unit_variant(
        self,
        name: &'static str,
        variant_index: u32,
        variant: &'static str,
    ) -> Result<S::Ok, S::Error> {
        self.0.serialize_unit_variant(name, variant_index, variant)
    }

    fn serialize_newtype_struct<T: ?Sized + serde::Serialize>(
        self,
        name: &'static str,
        value: &T,
    ) -> Result<S::Ok, S::Error> {
        self.0.serialize_newtype_struct(name, &RedactingWrap(value))
    }

    fn serialize_newtype_variant<T: ?Sized + serde::Serialize>(
        self,
        name: &'static str,
        variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<S::Ok, S::Error> {
        self.0
            .serialize_newtype_variant(name, variant_index, variant, &RedactingWrap(value))
    }

    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, S::Error> {
        self.0.serialize_seq(len).map(RedactingSeq)
    }

    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, S::Error> {
        self.0.serialize_tuple(len).map(RedactingTuple)
    }

    fn serialize_tuple_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct, S::Error> {
        self.0
            .serialize_tuple_struct(name, len)
            .map(RedactingTupleStruct)
    }

    fn serialize_tuple_variant(
        self,
        name: &'static str,
        variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleVariant, S::Error> {
        self.0
            .serialize_tuple_variant(name, variant_index, variant, len)
            .map(RedactingTupleVariant)
    }

    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, S::Error> {
        self.0.serialize_map(len).map(|inner| RedactingMap {
            inner,
            next_value_is_secret: false,
        })
    }

    fn serialize_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStruct, S::Error> {
        self.0.serialize_struct(name, len).map(RedactingStruct)
    }

    fn serialize_struct_variant(
        self,
        name: &'static str,
        variant_index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStructVariant, S::Error> {
        self.0
            .serialize_struct_variant(name, variant_index, variant, len)
            .map(RedactingStructVariant)
    }
}

#[derive(serde::Serialize)]
struct BorrowedItemRecord<'a> {
    schema_version: u32,
    seq: u64,
    timestamp_ms: u64,
    session_id: &'a str,
    payload: BorrowedItemPayload<'a>,
}

#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum BorrowedItemPayload<'a> {
    Item(&'a AgentItem),
}

fn serialize_sanitized_line<T: serde::Serialize>(record: &T) -> Result<String, String> {
    let mut buf = Vec::with_capacity(512);
    let mut ser = serde_json::Serializer::new(&mut buf);
    record
        .serialize(RedactingSerializer(&mut ser))
        .map_err(|e| format!("编码 JSONL 会话日志失败: {e}"))?;
    String::from_utf8(buf).map_err(|e| format!("编码 JSONL 会话日志 UTF-8 失败: {e}"))
}

fn shrink_oversized_compaction_line(line: &str) -> Result<Option<String>, String> {
    let mut val: JsonValue =
        serde_json::from_str(line).map_err(|e| format!("解析超长压缩记录失败: {e}"))?;
    let Some(payload) = val.get_mut("payload").and_then(JsonValue::as_object_mut) else {
        return Ok(None);
    };
    if payload.get("kind").and_then(JsonValue::as_str) != Some("item") {
        return Ok(None);
    }
    let target = if payload
        .get("item")
        .and_then(JsonValue::as_object)
        .is_some_and(|it| it.get("type").and_then(JsonValue::as_str) == Some("compaction_summary"))
    {
        payload.get_mut("item").and_then(JsonValue::as_object_mut)
    } else if payload.get("type").and_then(JsonValue::as_str) == Some("compaction_summary") {
        Some(payload)
    } else {
        None
    };
    let Some(item) = target else {
        return Ok(None);
    };
    item.remove("response_window");
    item.insert(
        "summary_text".to_owned(),
        JsonValue::String("压缩结果过大，历史不完整。继续前请重新读取工作表和相关文件。".to_owned()),
    );
    let shrunk = serde_json::to_string(&val).map_err(|e| format!("编码压缩记录失败: {e}"))?;
    Ok(Some(shrunk))
}

// ============================================================================
// Background Writer Thread & Size Rotation / Retention
// ============================================================================

enum WriterCmd {
    Append {
        line: String,
        flush_now: bool,
    },
    Flush(mpsc::Sender<Result<(), String>>),
    Close(mpsc::Sender<Result<(), String>>),
}

struct RolloutWriterLoop {
    path: PathBuf,
    policy: RolloutRetentionPolicy,
    writer: BufWriter<File>,
    file_bytes: u64,
    buffered_bytes: usize,
    rotation_index: u32,
}

impl RolloutWriterLoop {
    fn open(path: PathBuf, policy: RolloutRetentionPolicy) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("创建会话日志目录失败 {}: {e}", parent.display()))?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("打开会话日志文件失败 {}: {e}", path.display()))?;
        let mut file_bytes = file.metadata().map_err(|e| format!("读取会话文件长度失败: {e}"))?.len();
        if file_bytes > 0 {
            // Preserve the final record, even a torn one, without swallowing the next entry.
            use std::io::{Read, Seek, SeekFrom};
            let mut last = [0];
            file.seek(SeekFrom::End(-1)).and_then(|_| file.read_exact(&mut last))
                .map_err(|e| format!("读取会话日志尾部失败: {e}"))?;
            if last != [b'\n'] {
                file.write_all(b"\n").map_err(|e| format!("补全会话日志换行失败: {e}"))?;
                file_bytes += 1;
            }
        }
        Ok(Self {
            path,
            policy,
            writer: BufWriter::new(file),
            file_bytes,
            buffered_bytes: 0,
            rotation_index: 0,
        })
    }

    fn write_line(&mut self, line: &str, flush_now: bool) -> Result<(), String> {
        let incoming_len = (line.len() + 1) as u64;
        if self.policy.max_file_bytes > 0
            && self.file_bytes > 0
            && self.file_bytes.saturating_add(incoming_len) > self.policy.max_file_bytes
        {
            self.rotate_file()?;
        }

        self.writer
            .write_all(line.as_bytes())
            .and_then(|()| self.writer.write_all(b"\n"))
            .map_err(|e| format!("写入会话日志失败: {e}"))?;
        self.file_bytes = self.file_bytes.saturating_add(incoming_len);
        self.buffered_bytes = self.buffered_bytes.saturating_add(line.len() + 1);

        if flush_now || self.buffered_bytes >= WRITER_FLUSH_THRESHOLD_BYTES {
            self.flush_inner()?;
        }
        Ok(())
    }

    fn flush_inner(&mut self) -> Result<(), String> {
        self.writer
            .flush()
            .map_err(|e| format!("刷新会话日志缓冲区失败: {e}"))?;
        self.buffered_bytes = 0;
        Ok(())
    }

    fn rotate_file(&mut self) -> Result<(), String> {
        self.flush_inner()?;
        let parent = self
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let stem = self
            .path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("session");
        // A restarted recorder may rotate within the very same clock tick.
        let timestamp = now_unix_ms();
        let rotated_path = loop {
            self.rotation_index = self.rotation_index.checked_add(1)
                .ok_or("会话日志轮转编号已用尽")?;
            let candidate = parent.join(format!("{stem}.rot-{timestamp}-{}.jsonl", self.rotation_index));
            if !candidate.try_exists().map_err(|e| format!("检查会话日志轮转路径失败: {e}"))? {
                break candidate;
            }
        };

        // Close current writer before renaming on Windows (open handle blocks rename).
        let placeholder_path = parent.join(format!(".{stem}.tmp-open"));
        let placeholder = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&placeholder_path)
            .map_err(|e| format!("轮转会话日志临时句柄失败: {e}"))?;
        let old_writer = std::mem::replace(&mut self.writer, BufWriter::new(placeholder));
        drop(old_writer);

        if let Err(err) = fs::rename(&self.path, &rotated_path) {
            // Re-open original file if rename failed.
            let _ = fs::remove_file(&placeholder_path);
            let reopened = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .map_err(|e| format!("轮转回退重开日志失败: {e}"))?;
            self.writer = BufWriter::new(reopened);
            return Err(format!("轮转会话日志重命名失败: {err}"));
        }

        let fresh = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| format!("创建轮转后新会话日志失败: {e}"))?;
        let old_placeholder = std::mem::replace(&mut self.writer, BufWriter::new(fresh));
        drop(old_placeholder);
        let _ = fs::remove_file(&placeholder_path);

        self.file_bytes = 0;
        self.buffered_bytes = 0;

        let _ = enforce_retention(&parent, &self.policy, Some(&self.path));
        Ok(())
    }
}

/// Enforces `max_sessions_per_doc` and `max_total_bytes_per_doc` inside `dir`,
/// deleting oldest `*.jsonl` files while preserving `preserve` (active session).
pub fn enforce_retention(
    dir: &Path,
    policy: &RolloutRetentionPolicy,
    preserve: Option<&Path>,
) -> Result<usize, String> {
    let files = RolloutRecorder::list_sessions(dir)?;
    if files.is_empty() {
        return Ok(0);
    }

    let mut total_bytes: u64 = 0;
    let mut entries: Vec<(PathBuf, u64)> = Vec::with_capacity(files.len());
    for file in files {
        let len = fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
        total_bytes = total_bytes.saturating_add(len);
        entries.push((file, len));
    }

    let mut removed = 0usize;
    let mut kept_count = entries.len();
    // `entries` is sorted newest-first, so remove from the tail (oldest first).
    while let Some((path, size)) = entries.pop() {
        let over_count =
            policy.max_sessions_per_doc > 0 && kept_count > policy.max_sessions_per_doc;
        let over_bytes =
            policy.max_total_bytes_per_doc > 0 && total_bytes > policy.max_total_bytes_per_doc;
        if !over_count && !over_bytes {
            break;
        }
        if preserve.is_some_and(|p| p == path.as_path()) {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed = removed.saturating_add(1);
            kept_count = kept_count.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(size);
        }
    }
    Ok(removed)
}

// ============================================================================
// RolloutRecorder Public API
// ============================================================================

/// Append-only buffered JSONL rollout logger bound to a single session file.
#[derive(Debug)]
pub struct RolloutRecorder {
    session_id: SessionId,
    path: PathBuf,
    next_seq: u64,
    policy: RolloutRetentionPolicy,
    tx: Option<mpsc::SyncSender<WriterCmd>>,
    worker: Option<JoinHandle<()>>,
}

impl RolloutRecorder {
    /// Opens or creates a JSONL rollout file at `path` using default retention.
    pub fn open(session_id: impl Into<SessionId>, path: PathBuf) -> Result<Self, String> {
        Self::open_with_policy(session_id, path, RolloutRetentionPolicy::default())
    }

    /// Opens or creates a JSONL rollout file at `path` with explicit retention policy.
    pub fn open_with_policy(
        session_id: impl Into<SessionId>,
        path: PathBuf,
        policy: RolloutRetentionPolicy,
    ) -> Result<Self, String> {
        let next_seq = if path.is_file() {
            Self::load_session(&path)
                .ok()
                .and_then(|recs| recs.iter().map(|r| r.seq).max())
                .map_or(1, |s| s.saturating_add(1))
        } else {
            1
        };
        Self::open_with_next_seq(session_id, path, policy, next_seq)
    }

    /// Opens or creates a JSONL rollout file when `next_seq` is already known (for example
    /// after [`Self::resume_session`] or for a brand-new session file), avoiding a redundant
    /// active-file parse and running directory retention cleanup off the caller/UI thread.
    pub fn open_with_next_seq(
        session_id: impl Into<SessionId>,
        path: PathBuf,
        policy: RolloutRetentionPolicy,
        next_seq: u64,
    ) -> Result<Self, String> {
        let session_id = session_id.into();
        let next_seq = next_seq.max(1);
        let mut writer_loop = RolloutWriterLoop::open(path.clone(), policy)?;
        let retention_path = path.clone();

        let (tx, rx) = mpsc::sync_channel::<WriterCmd>(ROLLOUT_WRITER_QUEUE_CAP);
        let worker = thread::Builder::new()
            .name(format!("cellan-rollout-{}", sanitize_path_segment(&session_id)))
            .spawn(move || {
                if let Some(parent) = retention_path.parent() {
                    let _ = enforce_retention(parent, &policy, Some(&retention_path));
                }
                let mut pending_error = None;
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        WriterCmd::Append { line, flush_now } => {
                            if let Err(error) = writer_loop.write_line(&line, flush_now) {
                                pending_error.get_or_insert(error);
                            }
                        }
                        WriterCmd::Flush(ack) => {
                            let res = pending_error.take().map_or_else(|| writer_loop.flush_inner(), Err);
                            let _ = ack.send(res);
                        }
                        WriterCmd::Close(ack) => {
                            let res = pending_error.take().map_or_else(|| writer_loop.flush_inner(), Err);
                            let _ = ack.send(res);
                            break;
                        }
                    }
                }
                let _ = writer_loop.flush_inner();
            })
            .map_err(|e| format!("启动会话日志后台写入线程失败: {e}"))?;

        Ok(Self {
            session_id,
            path,
            next_seq,
            policy,
            tx: Some(tx),
            worker: Some(worker),
        })
    }

    /// Creates a new JSONL rollout file under `%LOCALAPPDATA%\CELLAN\ai_rollouts\<doc-key>\`.
    pub fn open_for_doc(
        session_id: impl Into<SessionId>,
        doc_key: &str,
        policy: RolloutRetentionPolicy,
    ) -> Result<Self, String> {
        let session_id = session_id.into();
        let dir = resolve_rollout_dir(doc_key)?;
        let safe_session = sanitize_path_segment(&session_id);
        let file_name = format!("rollout-{}-{}.jsonl", now_unix_ms(), safe_session);
        let path = dir.join(file_name);
        Self::open_with_next_seq(session_id, path, policy, 1)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub fn retention_policy(&self) -> RolloutRetentionPolicy {
        self.policy
    }

    fn enqueue_serialized_line(
        &mut self,
        line: String,
        is_compaction_summary: bool,
        flush_now: bool,
    ) -> Result<(), String> {
        let Some(tx) = &self.tx else {
            return Err("会话日志记录器已关闭".to_owned());
        };
        tx.send(WriterCmd::Append { line, flush_now })
            .map_err(|_| "会话日志写入线程已退出".to_owned())?;
        self.next_seq = self.next_seq.saturating_add(1);
        if is_compaction_summary {
            self.flush()?;
        }
        Ok(())
    }

    fn prepare_record_line<T: serde::Serialize>(
        record: &T,
        is_compaction_summary: bool,
    ) -> Result<String, String> {
        let mut line = serialize_sanitized_line(record)?;
        if line.len().saturating_add(1) > MAX_ROLLOUT_LINE_BYTES {
            // A skipped compaction would shift the prefix consumed by every
            // subsequent compaction. Keep its boundary even if its window
            // cannot fit after JSON escaping and credential redaction.
            if is_compaction_summary
                && let Some(shrunk) = shrink_oversized_compaction_line(&line)?
            {
                line = shrunk;
            }
            if line.len().saturating_add(1) > MAX_ROLLOUT_LINE_BYTES {
                return Err("会话记录超过单条上限，已保留此前的历史。恢复后请重新核对数据。".into());
            }
        }
        Ok(line)
    }

    fn strip_item_image_payloads(item: &AgentItem) -> Option<AgentItem> {
        let AgentItem::UserMessage {
            id,
            text,
            attachments,
            images,
            steered,
        } = item
        else {
            return None;
        };
        if images.is_empty() {
            return None;
        }
        let labels: Vec<&str> = images
            .iter()
            .map(|img| {
                let lbl = img.label.trim();
                if lbl.is_empty() {
                    img.mime_type.as_str()
                } else {
                    lbl
                }
            })
            .collect();
        let note = format!("[已附加图片（未持久化图像字节）：{}]", labels.join("、"));
        let text = if text.is_empty() {
            note
        } else {
            format!("{text}\n{note}")
        };
        Some(AgentItem::UserMessage {
            id: *id,
            text,
            attachments: attachments.clone(),
            images: Vec::new(),
            steered: *steered,
        })
    }

    fn strip_payload_image_payloads(payload: RolloutPayload) -> RolloutPayload {
        match payload {
            RolloutPayload::Item(item) => {
                let cleaned = Self::strip_item_image_payloads(&item).unwrap_or(item);
                RolloutPayload::Item(cleaned)
            }
            other => other,
        }
    }

    fn record_inner(&mut self, payload: RolloutPayload) -> Result<String, String> {
        if self.tx.is_none() {
            return Err("会话日志记录器已关闭".to_owned());
        }
        let payload = Self::strip_payload_image_payloads(payload);
        let is_compaction_summary = matches!(
            &payload,
            RolloutPayload::Item(AgentItem::CompactionSummary { .. })
        );
        let flush_now = is_compaction_summary
            || matches!(
                payload,
                RolloutPayload::SessionMeta { .. }
                    | RolloutPayload::Approval { .. }
                    | RolloutPayload::PatchCommitted { .. }
                    | RolloutPayload::Compaction { .. }
                    | RolloutPayload::TurnFinished { .. }
            );
        let seq = self.next_seq;
        let raw_record =
            RolloutRecord::new(seq, now_unix_ms(), self.session_id.clone(), payload);
        let line = Self::prepare_record_line(&raw_record, is_compaction_summary)?;
        self.enqueue_serialized_line(line.clone(), is_compaction_summary, flush_now)?;
        Ok(line)
    }

    /// Appends one borrowed [`AgentItem`] without cloning it into a [`RolloutPayload`].
    pub fn record_item_entry(&mut self, item: &AgentItem) -> Result<(), String> {
        if self.tx.is_none() {
            return Err("会话日志记录器已关闭".to_owned());
        }
        let stripped = Self::strip_item_image_payloads(item);
        let item_ref = stripped.as_ref().unwrap_or(item);
        let is_compaction_summary = matches!(item_ref, AgentItem::CompactionSummary { .. });
        let seq = self.next_seq;
        let line = {
            let raw_record = BorrowedItemRecord {
                schema_version: super::protocol::ROLLOUT_SCHEMA_VERSION,
                seq,
                timestamp_ms: now_unix_ms(),
                session_id: &self.session_id,
                payload: BorrowedItemPayload::Item(item_ref),
            };
            Self::prepare_record_line(&raw_record, is_compaction_summary)?
        };
        self.enqueue_serialized_line(line, is_compaction_summary, is_compaction_summary)
    }

    /// Appends one [`RolloutPayload`] entry without paying a wasted `serde_json::from_str`
    /// round-trip when the caller does not inspect the sanitized [`RolloutRecord`].
    pub fn record_entry(&mut self, payload: RolloutPayload) -> Result<(), String> {
        if self.tx.is_none() {
            return Err("会话日志记录器已关闭".to_owned());
        }
        let payload = Self::strip_payload_image_payloads(payload);
        let is_compaction_summary = matches!(
            &payload,
            RolloutPayload::Item(AgentItem::CompactionSummary { .. })
        );
        let flush_now = is_compaction_summary
            || matches!(
                payload,
                RolloutPayload::SessionMeta { .. }
                    | RolloutPayload::Approval { .. }
                    | RolloutPayload::PatchCommitted { .. }
                    | RolloutPayload::Compaction { .. }
                    | RolloutPayload::TurnFinished { .. }
            );
        let seq = self.next_seq;
        let raw_record =
            RolloutRecord::new(seq, now_unix_ms(), self.session_id.clone(), payload);
        let line = Self::prepare_record_line(&raw_record, is_compaction_summary)?;
        self.enqueue_serialized_line(line, is_compaction_summary, flush_now)
    }

    /// Appends one [`RolloutPayload`] entry as a single sanitized JSONL line.
    pub fn record(&mut self, payload: RolloutPayload) -> Result<RolloutRecord, String> {
        let line = self.record_inner(payload)?;
        serde_json::from_str(&line).map_err(|e| format!("校验脱敏会话日志失败: {e}"))
    }

    /// Flushes all queued JSONL records synchronously to disk.
    pub fn flush(&mut self) -> Result<(), String> {
        let Some(tx) = &self.tx else {
            return Ok(());
        };
        let (ack_tx, ack_rx) = mpsc::channel();
        tx.send(WriterCmd::Flush(ack_tx))
            .map_err(|_| "会话日志写入线程已退出".to_owned())?;
        ack_rx
            .recv()
            .map_err(|_| "等待会话日志刷新回执失败".to_owned())?
    }

    /// Flushes pending lines and cleanly closes the background writer thread.
    pub fn close(&mut self) -> Result<(), String> {
        let mut flush_res = Ok(());
        if let Some(tx) = self.tx.take() {
            let (ack_tx, ack_rx) = mpsc::channel();
            flush_res = if tx.send(WriterCmd::Close(ack_tx)).is_ok() {
                ack_rx.recv().unwrap_or_else(|_| Err("等待会话日志关闭回执失败".into()))
            } else {
                Err("会话日志写入线程已退出".into())
            };
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        flush_res
    }

    /// Alias for [`Self::close`].
    pub fn stop(&mut self) -> Result<(), String> {
        self.close()
    }

    /// Loads all valid [`RolloutRecord`] entries from an existing JSONL rollout
    /// file, tolerating a truncated or corrupted trailing line after crashes.
    pub fn load_session(path: &Path) -> Result<Vec<RolloutRecord>, String> {
        let (records, _) = load_session_with_diagnostics(path)?;
        Ok(records)
    }

    /// Reconstructs transcript items and session approval rules from a JSONL
    /// rollout file for session resume.
    pub fn resume_session(path: &Path) -> Result<ResumedSessionState, String> {
        let (records, skipped_corrupt_lines) = load_session_segments(path)?;
        let mut context_incomplete = skipped_corrupt_lines > 0;
        let mut expected_seq = 1;
        let mut session_id = String::new();
        let mut replayed_items: Vec<AgentItem> = Vec::new();
        let mut approval_rules: Vec<ApprovalRule> = Vec::new();
        let mut seen_rules: HashSet<ApprovalRule> = HashSet::new();
        let mut last_seq = 0_u64;
        let mut last_turn_id = 0_u64;

        for rec in records {
            context_incomplete |= rec.seq != expected_seq;
            expected_seq = rec.seq.saturating_add(1);
            if session_id.is_empty() {
                session_id = rec.session_id.clone();
            }
            if rec.seq > last_seq {
                last_seq = rec.seq;
            }
            match rec.payload {
                RolloutPayload::TurnStarted { turn_id, .. }
                | RolloutPayload::TurnFinished { turn_id, .. }
                | RolloutPayload::PatchCommitted { turn_id, .. }
                | RolloutPayload::Compaction { turn_id, .. } => {
                    if turn_id > last_turn_id {
                        last_turn_id = turn_id;
                    }
                }
                RolloutPayload::Approval {
                    decision: ApprovalDecision::ApproveForSession { rule },
                    ..
                } => {
                    if seen_rules.insert(rule.clone()) {
                        approval_rules.push(rule);
                    }
                }
                RolloutPayload::Item(mut item) => {
                    if let AgentItem::CompactionSummary {
                        compacted_items, mode, response_window, summary_text, ..
                    } = &mut item {
                        if *mode == super::protocol::CompactionMode::RemoteResponses
                            && response_window.as_ref().is_none_or(|window| {
                                window.is_empty() || window.iter().any(|it| {
                                    !it.is_object() || it["encrypted_content"].as_str()
                                        .is_some_and(|s| s.contains("[REDACTED]"))
                                })
                            })
                        {
                            // Never send a redacted opaque token as if it were valid.
                            *response_window = None;
                            context_incomplete = true;
                            summary_text.insert_str(0, "历史压缩记录不完整，继续前请重新读取工作表和相关文件。\n");
                        }
                        context_incomplete |= *compacted_items > replayed_items.len();
                        let drop_count = (*compacted_items).min(replayed_items.len());
                        if drop_count > 0 {
                            replayed_items.drain(0..drop_count);
                        }
                        replayed_items.insert(0, item);
                    } else {
                        replayed_items.push(item);
                    }
                }
                RolloutPayload::SessionMeta { .. } | RolloutPayload::Approval { .. } => {}
            }
        }

        Ok(ResumedSessionState {
            session_id,
            transcript: SessionTranscript::from_items(replayed_items),
            approval_rules,
            last_seq,
            last_turn_id,
            skipped_corrupt_lines,
            context_incomplete,
        })
    }

    /// Lists available session rollout files inside `dir`, newest first.
    pub fn list_sessions(dir: &Path) -> Result<Vec<PathBuf>, String> {
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let read_dir = fs::read_dir(dir)
            .map_err(|e| format!("列举会话日志目录失败 {}: {e}", dir.display()))?;
        let mut found: Vec<(SystemTime, String, PathBuf)> = Vec::new();
        for entry in read_dir {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            let is_jsonl = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"));
            if !is_jsonl || !path.is_file() {
                continue;
            }
            let modified = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_owned();
            found.push((modified, name, path));
        }
        found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        Ok(found.into_iter().map(|(_, _, p)| p).collect())
    }
}

impl Drop for RolloutRecorder {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

const MAX_ROLLOUT_LINE_BYTES: usize = 8 * 1024 * 1024;

/// Reads at most `max_bytes` for a single JSONL line without unbounded allocation.
/// Returns `Ok(None)` at EOF, `Ok(Some(Ok(line)))` for a valid bounded UTF-8 line,
/// or `Ok(Some(Err(())))` when the line exceeded `max_bytes` or contained invalid UTF-8.
fn read_bounded_line(
    reader: &mut BufReader<File>,
    max_bytes: usize,
) -> io::Result<Option<Result<String, ()>>> {
    let mut buf = Vec::new();
    let mut oversized = false;
    let mut saw_any = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        saw_any = true;
        let nl_pos = available.iter().position(|&b| b == b'\n');
        let slice = match nl_pos {
            Some(pos) => &available[..=pos],
            None => available,
        };
        if !oversized {
            if buf.len().saturating_add(slice.len()) > max_bytes {
                oversized = true;
                buf.clear();
            } else {
                buf.extend_from_slice(slice);
            }
        }
        let consumed = slice.len();
        reader.consume(consumed);
        if nl_pos.is_some() {
            break;
        }
    }
    if !saw_any {
        return Ok(None);
    }
    if oversized {
        return Ok(Some(Err(())));
    }
    match String::from_utf8(buf) {
        Ok(line) => Ok(Some(Ok(line))),
        Err(_) => Ok(Some(Err(()))),
    }
}

// Rotation may put the recent, uncompacted suffix in a previous file. Load
// only contiguous segments from the same session, subject to retention limits.
// A selected older segment must never pick up a later branch of the session.
fn load_session_segments(path: &Path) -> Result<(Vec<RolloutRecord>, usize), String> {
    let (current, mut skipped) = load_session_with_diagnostics(path)?;
    let Some(first) = current.first().filter(|r| r.seq > 1) else {
        return Ok((current, skipped));
    };
    let (Some(dir), Some(stem)) = (path.parent(), path.file_stem().and_then(|s| s.to_str())) else {
        return Ok((current, skipped));
    };
    let mut next_seq = first.seq;
    let session_id = first.session_id.clone();
    let mut segments = vec![current];
    let mut budget = DEFAULT_MAX_TOTAL_BYTES_PER_DOC.saturating_sub(
        fs::metadata(path).map_or(0, |m| m.len())
    );
    let prefix = format!("{stem}.rot-");
    let mut parts = Vec::new();
    for sibling in RolloutRecorder::list_sessions(dir)? {
        if let Some(suffix) = sibling.file_stem().and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix(&prefix))
            && let Some((time, index)) = suffix.split_once('-')
            && let (Ok(time), Ok(index)) = (time.parse::<u64>(), index.parse::<u32>())
        {
            parts.push((time, index, sibling));
        }
    }
    parts.sort_unstable();
    for (_, _, file) in parts.into_iter().rev().take(DEFAULT_MAX_SESSIONS_PER_DOC - 1) {
        let Ok(meta) = file.symlink_metadata() else { break };
        if !meta.is_file() || meta.len() > budget {
            break;
        }
        budget -= meta.len();
        let Ok((records, bad)) = load_session_with_diagnostics(&file) else { break };
        if records.last().is_none_or(|r| r.seq.checked_add(1) != Some(next_seq))
            || records.iter().any(|r| r.session_id != session_id)
        {
            break;
        }
        next_seq = records[0].seq;
        skipped = skipped.saturating_add(bad);
        segments.push(records);
        if next_seq == 1 {
            break;
        }
    }
    Ok((segments.into_iter().rev().flatten().collect(), skipped))
}

fn load_session_with_diagnostics(path: &Path) -> Result<(Vec<RolloutRecord>, usize), String> {
    let file = File::open(path)
        .map_err(|e| format!("打开会话日志文件失败 {}: {e}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut records = Vec::new();
    let mut skipped_corrupt = 0usize;

    loop {
        match read_bounded_line(&mut reader, MAX_ROLLOUT_LINE_BYTES) {
            Ok(None) => break,
            Err(error) => return Err(format!("读取会话日志失败: {error}")),
            Ok(Some(Err(()))) => {
                skipped_corrupt = skipped_corrupt.saturating_add(1);
                continue;
            }
            Ok(Some(Ok(line))) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<RolloutRecord>(trimmed) {
                    Ok(mut rec) if rec.schema_version <= ROLLOUT_SCHEMA_VERSION => {
                        if let RolloutPayload::Item(AgentItem::AssistantMessage { phase, .. }) =
                            &mut rec.payload
                            && phase.as_deref().is_some_and(|p| !super::provider::message_phase(p))
                        {
                            *phase = None;
                        }
                        records.push(rec);
                    }
                    _ => {
                        skipped_corrupt = skipped_corrupt.saturating_add(1);
                    }
                }
            }
        }
    }

    Ok((records, skipped_corrupt))
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_runtime::protocol::{
        ApprovalPolicy, CompactionMode, RiskLevel, TokenUsage, ToolSource, TurnEndStatus, WireApi,
    };
    use crate::test_env::TestEnv;

    #[test]
    fn rollout_writes_flushes_reloads_and_respects_test_env_isolation() {
        let env = TestEnv::new("ai-rollout-iso");
        let doc_key = doc_key_for_workbook(Some(&env.path("books/ledger.xlsx")), Some(42));
        let mut rec = RolloutRecorder::open_for_doc(
            "sess-alpha",
            &doc_key,
            RolloutRetentionPolicy::default(),
        )
        .expect("open_for_doc");

        // Must strictly live under the isolated TestEnv LOCALAPPDATA profile!
        assert!(
            rec.path().starts_with(env.profile().join("CELLAN").join("ai_rollouts")),
            "rollout path {} must stay under TestEnv profile {}",
            rec.path().display(),
            env.profile().display()
        );

        rec.record(RolloutPayload::SessionMeta {
            doc_uid: Some(42),
            model: "gpt-5".to_owned(),
            provider_id: "openai".to_owned(),
            wire_api: WireApi::Responses,
        })
        .unwrap();
        rec.record(RolloutPayload::TurnStarted {
            turn_id: 1,
            approval_policy: ApprovalPolicy::OnRequest,
        })
        .unwrap();
        rec.record(RolloutPayload::Item(AgentItem::UserMessage {
            id: 1,
            text: "请汇总本月费用".to_owned(),
            attachments: Vec::new(),
            images: Vec::new(),
            steered: false,
        }))
        .unwrap();
        rec.record(RolloutPayload::Item(AgentItem::ToolCall {
            id: 2,
            call_id: "call_1".to_owned(),
            name: "inspect_sheet".to_owned(),
            arguments: serde_json::json!({"sheet": "Sheet1"}),
            source: ToolSource::Native,
        }))
        .unwrap();
        rec.record(RolloutPayload::Item(AgentItem::ToolOutput {
            id: 3,
            call_id: "call_1".to_owned(),
            tool_name: "inspect_sheet".to_owned(),
            ok: true,
            output: serde_json::json!({"ok": true, "rows": 12}),
            summary: "12 rows".to_owned(),
            is_denied: false,
            duration_ms: 0,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        }))
        .unwrap();
        let rule = ApprovalRule::ToolName {
            tool: "apply_workbook_patch".to_owned(),
        };
        rec.record(RolloutPayload::Approval {
            approval_id: 7,
            tool_name: "apply_workbook_patch".to_owned(),
            risk: RiskLevel::ReversibleWrite,
            decision: ApprovalDecision::ApproveForSession { rule: rule.clone() },
        })
        .unwrap();
        rec.record(RolloutPayload::TurnFinished {
            turn_id: 1,
            status: TurnEndStatus::Completed,
            usage: TokenUsage {
                input_tokens: 50,
                cached_input_tokens: 20,
                output_tokens: 15,
                reasoning_tokens: 0,
                total_tokens: 65,
            },
        })
        .unwrap();

        let path = rec.path().to_path_buf();
        rec.flush().unwrap();
        rec.close().unwrap();

        let records = RolloutRecorder::load_session(&path).unwrap();
        assert_eq!(records.len(), 7);
        assert_eq!(records[0].seq, 1);
        assert_eq!(records[6].seq, 7);

        let resumed = RolloutRecorder::resume_session(&path).unwrap();
        assert_eq!(resumed.session_id, "sess-alpha");
        assert_eq!(resumed.last_seq, 7);
        assert_eq!(resumed.last_turn_id, 1);
        assert_eq!(resumed.transcript.len(), 3);
        assert_eq!(resumed.approval_rules, vec![rule]);
        assert_eq!(resumed.skipped_corrupt_lines, 0);

        let dir = path.parent().unwrap();
        let listed = RolloutRecorder::list_sessions(dir).unwrap();
        assert_eq!(listed, vec![path]);
    }

    #[test]
    fn rollout_redacts_secrets_and_tolerates_corrupt_trailing_line() {
        let env = TestEnv::new("ai-rollout-redact");
        let path = env.path("rollouts/session.jsonl");
        let mut rec = RolloutRecorder::open("sess-sec", path.clone()).unwrap();

        rec.record(RolloutPayload::Item(AgentItem::UserMessage {
            id: 1,
            text: "Authorization: Bearer supersecret_token_987654321 and sk-1234567890abcdefghij"
                .to_owned(),
            attachments: Vec::new(),
            images: Vec::new(),
            steered: false,
        }))
        .unwrap();
        rec.record(RolloutPayload::Item(AgentItem::ToolOutput {
            id: 2,
            call_id: "c1".to_owned(),
            tool_name: "inspect_sheet".to_owned(),
            ok: true,
            output: serde_json::json!({
                "api_key": "my-live-key-value",
                "authorization": "Bearer xyz987654321",
                "total_tokens": 123,
                "normal": "safe_value"
            }),
            summary: "ok".to_owned(),
            is_denied: false,
            duration_ms: 0,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        }))
        .unwrap();
        rec.close().unwrap();

        let raw_disk = fs::read_to_string(&path).unwrap();
        assert!(!raw_disk.contains("supersecret_token_987654321"));
        assert!(!raw_disk.contains("sk-1234567890abcdefghij"));
        assert!(!raw_disk.contains("my-live-key-value"));
        assert!(!raw_disk.contains("xyz987654321"));
        assert!(raw_disk.contains("[REDACTED]"));
        assert!(raw_disk.contains("\"total_tokens\":123"));
        assert!(raw_disk.contains("safe_value"));

        // Simulate power-loss crash leaving a truncated JSON line at EOF.
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"schema_version\":1,\"seq\":99,\"trunc").unwrap();
        drop(file);

        let resumed = RolloutRecorder::resume_session(&path).unwrap();
        assert_eq!(resumed.transcript.len(), 2);
        assert_eq!(resumed.skipped_corrupt_lines, 1);
    }

    #[test]
    fn remote_compaction_windows_resume_in_order_and_redact_nested_secrets() {
        use crate::ai_runtime::{provider::build_responses_compact_body, traits::CompactionRequest};
        use serde_json::json;

        let env = TestEnv::new("ai-remote-windows");
        let path = env.path("doc_rollouts/windows.jsonl");
        let policy = RolloutRetentionPolicy {
            max_file_bytes: 320, // rotate before both compaction records
            ..Default::default()
        };
        let message = |id| RolloutPayload::Item(AgentItem::AssistantMessage {
            id,
            text: format!("text {id}"),
            phase: Some("stop".into()), // old client persisted a chat finish reason
        });
        let summary = |id, response_window| RolloutPayload::Item(AgentItem::CompactionSummary {
            id,
            summary_text: format!("UI summary {id}"),
            response_window,
            compacted_items: 2,
            estimated_tokens_before: 500,
            estimated_tokens_after: 200,
            mode: CompactionMode::RemoteResponses,
        });
        let restored_input = || {
            let state = RolloutRecorder::resume_session(&path).unwrap();
            assert!(!state.context_incomplete);
            assert!(state.transcript.items().iter().all(|item| matches!(item,
                AgentItem::CompactionSummary { .. } | AgentItem::AssistantMessage { phase: None, .. }
            )));
            let body = build_responses_compact_body(&CompactionRequest {
                config: Default::default(),
                system_prompt: String::new(),
                items: state.transcript.items().to_vec(),
                previous_response_id: None,
                custom_instructions: None,
            });
            body["input"].clone()
        };
        {
            let mut recorder = RolloutRecorder::open_with_policy("test", path.clone(), policy).unwrap();
            for id in 1..=3 {
                recorder.record(message(id)).unwrap();
            }
            recorder.record(summary(4, Some(vec![
                json!({"type":"compaction","encrypted_content":"opaque-one"}),
                json!({"type":"message","role":"assistant","phase":"commentary",
                    "content":[{"type":"output_text","text":"retained"}]}),
            ]))).unwrap();
            recorder.close().unwrap();
        }
        let first = restored_input();
        assert_eq!(first.as_array().unwrap().len(), 3);
        assert_eq!(first[0]["encrypted_content"], "opaque-one");
        assert_eq!(first[1]["phase"], "commentary");
        assert_eq!(first[2]["content"][0]["text"], "text 3");
        {
            let mut recorder = RolloutRecorder::open_with_policy("test", path.clone(), policy).unwrap();
            recorder.record(message(5)).unwrap();
            recorder.record(summary(6, Some(vec![
                json!({"type":"message","role":"user","content":"next"}),
                json!({"type":"compaction","encrypted_content":"opaque-two"}),
                json!({"type":"future_record","fields":[{"api_key":"nested-fixture",
                    "note":"Bearer inline-fixture-sensitive-value"}]}),
            ]))).unwrap();
            recorder.record(message(7)).unwrap();
            recorder.close().unwrap();
        }
        let second = restored_input();
        assert_eq!(second.as_array().unwrap().len(), 5);
        assert_eq!(second[0]["content"], "next");
        assert_eq!(second[1]["encrypted_content"], "opaque-two");
        assert_eq!(second[2]["fields"][0]["api_key"], "[REDACTED]");
        assert_eq!(second[3]["content"][0]["text"], "text 5");
        assert_eq!(second[4]["content"][0]["text"], "text 7");
        assert!(!second.to_string().contains("opaque-one"));
        for segment in RolloutRecorder::list_sessions(path.parent().unwrap()).unwrap() {
            let disk = fs::read_to_string(segment).unwrap();
            assert!(!disk.contains("nested-fixture") && !disk.contains("inline-fixture"));
        }

        // Version 1 logs contained only a remote UI summary. Resume explicitly
        // flags missing context and never invents an opaque provider token.
        let legacy = env.path("doc_rollouts/legacy.jsonl");
        let mut recorder = RolloutRecorder::open("legacy", legacy.clone()).unwrap();
        recorder.record(message(1)).unwrap();
        recorder.record(message(2)).unwrap();
        recorder.record(summary(3, None)).unwrap();
        recorder.close().unwrap();
        assert!(!fs::read_to_string(&legacy).unwrap().contains("response_window"));
        let resumed = RolloutRecorder::resume_session(&legacy).unwrap();
        assert!(resumed.context_incomplete);
        assert_eq!(resumed.skipped_corrupt_lines, 0);
        assert!(matches!(&resumed.transcript.items()[0],
            AgentItem::CompactionSummary { summary_text, response_window: None, .. }
            if summary_text.contains("重新读取") && summary_text.contains("UI summary 3")
        ));
    }

    #[test]
    fn rollout_resumes_compacted_transcript_and_enforces_rotation_retention() {
        let env = TestEnv::new("ai-rollout-rotate");
        let dir = env.path("doc_rollouts");
        let path = dir.join("active.jsonl");

        // Test compaction replay semantics.
        {
            let mut rec = RolloutRecorder::open("sess-compact", path.clone()).unwrap();
            for id in 1..=4_u64 {
                rec.record(RolloutPayload::Item(AgentItem::UserMessage {
                    id,
                    text: format!("msg {id}"),
                    attachments: Vec::new(),
                    images: Vec::new(),
                    steered: false,
                }))
                .unwrap();
            }
            rec.record(RolloutPayload::Compaction {
                turn_id: 2,
                mode: CompactionMode::DeterministicFallback,
                tokens_before: 1000,
                tokens_after: 300,
            })
            .unwrap();
            rec.record(RolloutPayload::Item(AgentItem::CompactionSummary {
                id: 5,
                summary_text: "compacted 2 oldest items".to_owned(),
                response_window: None,
                compacted_items: 2,
                estimated_tokens_before: 1000,
                estimated_tokens_after: 300,
                mode: CompactionMode::DeterministicFallback,
            }))
            .unwrap();
            rec.record(RolloutPayload::Item(AgentItem::UserMessage {
                id: 6,
                text: "msg 6".to_owned(),
                attachments: Vec::new(),
                images: Vec::new(),
                steered: true,
            }))
            .unwrap();
            rec.close().unwrap();

            let resumed = RolloutRecorder::resume_session(&path).unwrap();
            assert_eq!(resumed.transcript.len(), 4);
            assert!(matches!(
                resumed.transcript.items()[0],
                AgentItem::CompactionSummary { id: 5, .. }
            ));
            assert_eq!(resumed.transcript.items()[1].item_id(), 3);
            assert_eq!(resumed.transcript.items()[2].item_id(), 4);
            assert_eq!(resumed.transcript.items()[3].item_id(), 6);
        }

        // Test bounded size rotation & max_sessions_per_doc retention.
        let rot_dir = env.path("rot_dir");
        let rot_path = rot_dir.join("rollout-main.jsonl");
        let policy = RolloutRetentionPolicy {
            max_file_bytes: 512,
            max_sessions_per_doc: 3,
            max_total_bytes_per_doc: 4096,
        };
        let mut rec = RolloutRecorder::open_with_policy("sess-rot", rot_path.clone(), policy)
            .expect("open_with_policy");
        for i in 1..=10_u64 {
            rec.record(RolloutPayload::Item(AgentItem::UserMessage {
                id: i,
                text: format!("record-{i}-{}", "x".repeat(220)),
                attachments: Vec::new(),
                images: Vec::new(),
                steered: false,
            }))
            .unwrap();
        }
        rec.flush().unwrap();
        rec.close().unwrap();

        let files = RolloutRecorder::list_sessions(&rot_dir).unwrap();
        assert!(files.contains(&rot_path));
        assert!(
            files.len() <= policy.max_sessions_per_doc,
            "expected <= {} files after rotation/retention, got {}",
            policy.max_sessions_per_doc,
            files.len()
        );
    }

    #[test]
    fn rollout_redacts_basic_auth_x_api_key_token_url_creds_and_caps_oversized_lines() {
        let env = TestEnv::new("ai-rollout-p2");
        let raw = "Authorization: Basic dXNlcjpzZWNyZXRwYXNz x-api-key: live_key_999999 token=tok_abc123456 https://bob:mySecretPw@api.example.com/v1?access_token=xyz98765";
        let scrubbed = redact_secrets_in_text(raw);
        for secret in [
            "dXNlcjpzZWNyZXRwYXNz",
            "live_key_999999",
            "tok_abc123456",
            "bob:mySecretPw",
            "xyz98765",
        ] {
            assert!(
                !scrubbed.contains(secret),
                "redact_secrets_in_text leaked `{secret}`: {scrubbed}"
            );
        }
        assert!(scrubbed.contains("Basic [REDACTED]"));
        assert!(scrubbed.contains("x-api-key: [REDACTED]"));
        assert!(scrubbed.contains("https://[REDACTED]@api.example.com"));

        // Bounded line reader rejects oversized lines without unbounded buffering
        // and continues reading valid subsequent lines cleanly.
        let path = env.path("bounded.jsonl");
        let big = format!("{{\"oversized\":\"{}\"}}\n{{\"ok\":true}}\n", "a".repeat(200));
        fs::write(&path, big).unwrap();
        let file = File::open(&path).unwrap();
        let mut reader = BufReader::new(file);
        let first = read_bounded_line(&mut reader, 64).unwrap();
        assert!(matches!(first, Some(Err(()))), "oversized line must be rejected");
        let second = read_bounded_line(&mut reader, 64).unwrap();
        assert_eq!(second.unwrap().unwrap().trim(), "{\"ok\":true}");
        assert!(read_bounded_line(&mut reader, 64).unwrap().is_none());
    }

    #[test]
    fn perf_rollout_fast_redaction_and_open_with_next_seq() {
        let env = TestEnv::new("ai-rollout-perf-fast");
        // Fast path returns Borrowed without allocating when no trigger bytes exist.
        assert!(matches!(
            redact_secrets_cow("普通财务报表汇总 2026 Q1 金额 12345.67"),
            std::borrow::Cow::Borrowed(_)
        ));
        assert!(matches!(
            redact_secrets_cow("Bearer secret_tok_987654321"),
            std::borrow::Cow::Owned(_)
        ));

        // open_with_next_seq appends at caller-provided seq without reparsing existing lines.
        let path = env.path("rollouts/resumed.jsonl");
        let mut r1 = RolloutRecorder::open("sess-seq", path.clone()).unwrap();
        r1.record_entry(RolloutPayload::Item(AgentItem::UserMessage {
            id: 1,
            text: "first".into(),
            attachments: Vec::new(),
            images: Vec::new(),
            steered: false,
        }))
        .unwrap();
        r1.close().unwrap();

        let resumed = RolloutRecorder::resume_session(&path).unwrap();
        let mut r2 = RolloutRecorder::open_with_next_seq(
            &resumed.session_id,
            path.clone(),
            RolloutRetentionPolicy::default(),
            resumed.last_seq.saturating_add(1),
        )
        .unwrap();
        r2.record_entry(RolloutPayload::Item(AgentItem::UserMessage {
            id: 2,
            text: "second".into(),
            attachments: Vec::new(),
            images: Vec::new(),
            steered: false,
        }))
        .unwrap();
        r2.close().unwrap();

        let records = RolloutRecorder::load_session(&path).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].seq, 1);
        assert_eq!(records[1].seq, 2);
    }

    /// F47: streaming redacting serializer matches DOM sanitization semantics
    /// and bounded `sync_channel(256)` handles burst appends cleanly while
    /// preserving synchronous `MAX_ROLLOUT_LINE_BYTES`/`next_seq` enforcement.
    #[test]
    fn streaming_redacting_serializer_matches_dom_and_bounded_queue_preserves_order() {
        use serde_json::json;

        let env = TestEnv::new("ai-rollout-f47");
        let rec = RolloutRecord::new(
            7,
            1_700_000_000_000,
            "sess-f47",
            RolloutPayload::Item(AgentItem::ToolOutput {
                id: 3,
                call_id: "c1".into(),
                tool_name: "http_probe".into(),
                ok: true,
                output: json!({
                    "api_key": "raw-key-123",
                    "nested": {
                        "authorization": {"scheme": "Bearer", "val": "abc"},
                        "token_count": 42,
                        "input_tokens": 99,
                        "note": "Authorization: Bearer secret_token_1234567890 and https://u:p@host.local/x",
                        "arr": ["sk-proj-abcdefghijklmnop", "ghp_1234567890abcdef1234", {"password": 12345}]
                    }
                }),
                summary: "x-api-key: topsecretvalue1234".into(),
                is_denied: false,
                duration_ms: 12,
                undo_ids: vec![1, 2],
                exported_files: Vec::new(),
            }),
        );

        let streamed_line = serialize_sanitized_line(&rec).unwrap();
        let streamed_val: JsonValue = serde_json::from_str(&streamed_line).unwrap();
        let mut dom_val = serde_json::to_value(&rec).unwrap();
        sanitize_json_value(&mut dom_val);
        assert_eq!(streamed_val, dom_val);
        assert!(!streamed_line.contains("raw-key-123"));
        assert!(!streamed_line.contains("secret_token_1234567890"));
        assert!(!streamed_line.contains("topsecretvalue1234"));
        assert!(!streamed_line.contains("12345"));

        // Burst > ROLLOUT_WRITER_QUEUE_CAP (256) entries through bounded sync_channel.
        let path = env.path("rollouts/burst.jsonl");
        let burst = ROLLOUT_WRITER_QUEUE_CAP + 44;
        let mut recorder = RolloutRecorder::open("sess-burst", path.clone()).unwrap();
        for i in 1..=burst {
            let item = AgentItem::UserMessage {
                id: i as u64,
                text: format!("msg {i}"),
                attachments: Vec::new(),
                images: Vec::new(),
                steered: false,
            };
            recorder.record_item_entry(&item).unwrap();
        }
        // Oversized line still rejected synchronously without advancing next_seq.
        let oversized = AgentItem::UserMessage {
            id: 999_999,
            text: "x".repeat(MAX_ROLLOUT_LINE_BYTES + 16),
            attachments: Vec::new(),
            images: Vec::new(),
            steered: false,
        };
        assert!(recorder.record_item_entry(&oversized).is_err());
        let after = AgentItem::UserMessage {
            id: (burst + 1) as u64,
            text: "after-reject".into(),
            attachments: Vec::new(),
            images: Vec::new(),
            steered: false,
        };
        recorder.record_item_entry(&after).unwrap();
        recorder.close().unwrap();

        let loaded = RolloutRecorder::load_session(&path).unwrap();
        assert_eq!(loaded.len(), burst + 1);
        assert_eq!(loaded.last().unwrap().seq, (burst + 1) as u64);
    }

    #[test]
    fn rollout_strips_multimodal_image_base64_and_stays_under_line_limit() {
        let env = TestEnv::new("ai-rollout-multimodal");
        let path = env.path("rollouts/multimodal.jsonl");
        let mut recorder = RolloutRecorder::open("sess-mm", path.clone()).unwrap();

        // 4 x 3 MiB = 12 MiB of base64 image data (> 8 MiB MAX_ROLLOUT_LINE_BYTES).
        let big_b64 = "A".repeat(3 * 1024 * 1024);
        let item = AgentItem::UserMessage {
            id: 1,
            text: "请提取截图里的收支明细".into(),
            attachments: Vec::new(),
            images: (1..=4)
                .map(|i| super::super::protocol::ImageAttachment {
                    mime_type: "image/png".into(),
                    base64_data: big_b64.clone(),
                    label: format!("page_{i}.png"),
                })
                .collect(),
            steered: false,
        };
        recorder.record_item_entry(&item).unwrap();
        recorder.close().unwrap();

        let raw_jsonl = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw_jsonl.len() < 4096,
            "rollout must not persist raw base64 image bytes (got {} bytes)",
            raw_jsonl.len()
        );
        assert!(!raw_jsonl.contains("AAAAAAAAAAAA"));

        let loaded = RolloutRecorder::load_session(&path).unwrap();
        assert_eq!(loaded.len(), 1);
        match &loaded[0].payload {
            RolloutPayload::Item(AgentItem::UserMessage { text, images, .. }) => {
                assert!(images.is_empty(), "resumed rollout item must have empty images");
                assert!(text.contains("请提取截图里的收支明细"));
                assert!(text.contains("page_1.png") && text.contains("page_4.png"));
            }
            other => panic!("unexpected payload: {other:?}"),
        }
    }
}
