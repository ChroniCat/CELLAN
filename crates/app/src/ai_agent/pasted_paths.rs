use std::path::{Component, Path, PathBuf};

use crate::ai_sandbox::ALLOWED_OUTPUT_EXTS;

use super::AiState;

/// Result of scanning a user prompt for locally existing Windows drive paths on the host side.
///
/// Matched non-sensitive local paths are automatically attached to the session's sandbox mounts
/// (or custom output dir when preceded by an explicit export cue) and replaced with clean virtual
/// paths in `wire_prompt` so raw host paths never leave the machine.
///
/// Security invariants:
/// - UNC / network / device paths (`\\server\share...`, `//server/share...`, `\\?\...`, `\\.\...`)
///   are NEVER probed via `std::fs::metadata` (prevents zero-confirmation SMB/NTLM credential leaks).
/// - Sensitive OS, profile, credential, and application-data roots (`C:\`, `D:\`, `C:\Users`,
///   `%USERPROFILE%`, `C:\Windows`, `C:\Program Files*`, `%LOCALAPPDATA%`, `%LOCALAPPDATA%\CELLAN`,
///   `%APPDATA%`, `.ssh`, `.aws`, `.gnupg`, `.kube`) are strictly denied for both auto-mount and `/output`.
#[derive(Debug, Clone, Default)]
pub(crate) struct PastedPathIngest {
    pub error: Option<&'static str>,
    pub wire_prompt: String,
    #[allow(dead_code)]
    pub attached_inputs: Vec<(PathBuf, String)>,
    #[allow(dead_code)]
    pub custom_output_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
enum ResolvedCandidate {
    ReadOnlyInput(PathBuf),
    OutputDir(PathBuf),
    OutputFile { dir: PathBuf, file_name: String },
}

const EXPORT_CUES: &[&str] = &[
    "导出到",
    "导出至",
    "输出到",
    "输出至",
    "保存到",
    "保存至",
    "存到",
    "存至",
    "写入到",
    "写入至",
    "另存到",
    "另存至",
    "另存为",
    "放到",
    "放至",
    "export to",
    "output to",
    "save to",
    "write to",
];

fn is_preceded_by_export_cue(prefix: &str) -> bool {
    let trimmed = prefix.trim_end_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ':' | '：' | '「' | '『' | '“' | '"' | '\'' | '(' | '（' | '[' | '【' | '`'
            )
    });
    let lower = trimmed.to_ascii_lowercase();
    EXPORT_CUES.iter().any(|cue| lower.ends_with(cue))
}

fn is_drive_root(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

fn strip_non_root_trailing_seps(raw: &str) -> &str {
    let s = raw.trim();
    if is_drive_root(s) {
        return s;
    }
    let trimmed = s.trim_end_matches(['\\', '/']);
    if trimmed.len() == 2 && trimmed.as_bytes()[0].is_ascii_alphabetic() && trimmed.as_bytes()[1] == b':' {
        // Keep drive root separator (e.g. `D:\`).
        &s[..3]
    } else {
        trimmed
    }
}

fn looks_like_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

fn looks_like_unc_or_device_prefix(s: &str) -> bool {
    s.starts_with(r"\\") || s.starts_with("//")
}

/// `\\server\share...` at the start of `s` (not a lone `\\` or a `//` comment).
fn looks_like_unc_share(s: &str) -> bool {
    let Some(rest) = s.strip_prefix(r"\\") else {
        return false;
    };
    let mut parts = rest.split('\\');
    let server_ok = parts
        .next()
        .is_some_and(|p| !p.is_empty() && !p.contains(char::is_whitespace));
    server_ok && parts.next().is_some_and(|p| !p.trim().is_empty())
}

/// Told to the model when a message names a network share, so the user learns how to attach it.
const UNC_NOT_ATTACHED_NOTE: &str = "（提示：出于安全考虑，消息中的网络共享路径不会自动附带。请告知用户点击输入框左下角的 + 按钮，手动添加该文件或文件夹。）";

fn looks_like_host_path(s: &str) -> bool {
    // Explicitly allow only local Windows drive paths; UNC / device paths are NEVER auto-probed.
    !looks_like_unc_or_device_prefix(s) && looks_like_drive_prefix(s)
}

fn contains_illegal_windows_path_chars(s: &str) -> bool {
    let skip = if looks_like_drive_prefix(s) { 2 } else { 0 };
    s[skip..].chars().any(|c| {
        matches!(c, '<' | '>' | '"' | '|' | '?' | '*' | '\0' | '\r' | '\n' | '\t' | ':')
    })
}

fn has_allowed_output_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| ALLOWED_OUTPUT_EXTS.iter().any(|ok| ok.eq_ignore_ascii_case(e)))
}

/// Lexically normalizes a Windows drive path into `(lowercase_drive, Vec<lowercase_components>)`,
/// collapsing `.` and `..` without touching the filesystem. Returns `None` for UNC / non-drive paths.
fn normalize_drive_components(path: &Path) -> Option<(char, Vec<String>)> {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    let stripped = if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        // Reject verbatim UNC (`\\?\UNC\...`) and non-drive device paths.
        if rest.len() >= 3
            && rest.as_bytes()[0].is_ascii_alphabetic()
            && rest.as_bytes()[1] == b':'
            && matches!(rest.as_bytes()[2], b'\\' | b'/')
        {
            rest
        } else {
            return None;
        }
    } else if looks_like_unc_or_device_prefix(trimmed) {
        return None;
    } else {
        trimmed
    };
    if !looks_like_drive_prefix(stripped) {
        return None;
    }
    let drive = stripped.as_bytes()[0].to_ascii_lowercase() as char;
    let mut parts: Vec<String> = Vec::new();
    for comp in Path::new(stripped).components() {
        match comp {
            Component::Prefix(_) | Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(seg) => {
                let s = seg.to_string_lossy().to_ascii_lowercase();
                if !s.is_empty() {
                    parts.push(s);
                }
            }
        }
    }
    Some((drive, parts))
}

fn normalized_is_same(a: &(char, Vec<String>), b: &(char, Vec<String>)) -> bool {
    a.0 == b.0 && a.1 == b.1
}

fn normalized_is_same_or_descendant(
    candidate: &(char, Vec<String>),
    ancestor: &(char, Vec<String>),
) -> bool {
    candidate.0 == ancestor.0
        && candidate.1.len() >= ancestor.1.len()
        && candidate.1[..ancestor.1.len()] == ancestor.1[..]
}

fn is_sensitive_or_denied_path(path: &Path) -> bool {
    let Some(cand) = normalize_drive_components(path) else {
        // Any UNC / device / malformed path is unconditionally denied.
        return true;
    };
    let (_, ref comps) = cand;

    // 1. Bare drive roots (`C:\`, `D:\`, etc.).
    if comps.is_empty() {
        return true;
    }
    // 2. Top-level `Users` directory itself (`C:\Users`).
    if comps.len() == 1 && comps[0] == "users" {
        return true;
    }
    // 3. System / program roots and everything beneath them.
    if matches!(
        comps[0].as_str(),
        "windows" | "program files" | "program files (x86)" | "programdata"
    ) {
        return true;
    }
    // 4. Sensitive credential / secret directories anywhere in the path.
    if comps.iter().any(|c| {
        matches!(
            c.as_str(),
            ".ssh" | ".aws" | ".gnupg" | ".kube"
        )
    }) {
        return true;
    }
    // 5. Standard Windows AppData subtrees (`...\AppData\Local*`, `...\AppData\Roaming*`).
    for win in comps.windows(2) {
        if win[0] == "appdata" && matches!(win[1].as_str(), "local" | "roaming" | "locallow") {
            return true;
        }
    }
    // 6. Exact-root denial for `%USERPROFILE%` / `%HOME%`.
    for env_key in ["USERPROFILE", "HOME"] {
        if let Some(val) = std::env::var_os(env_key)
            && let Some(env_norm) = normalize_drive_components(Path::new(&val))
            && normalized_is_same(&cand, &env_norm)
        {
            return true;
        }
    }
    // 7. Subtree denial for `%LOCALAPPDATA%` (including `%LOCALAPPDATA%\CELLAN`),
    //    `%APPDATA%`, `%WINDIR%`, `%SYSTEMROOT%`, `%PROGRAMFILES%`, `%PROGRAMFILES(X86)%`.
    for env_key in [
        "LOCALAPPDATA",
        "APPDATA",
        "WINDIR",
        "SYSTEMROOT",
        "PROGRAMFILES",
        "PROGRAMFILES(X86)",
    ] {
        if let Some(val) = std::env::var_os(env_key)
            && let Some(env_norm) = normalize_drive_components(Path::new(&val))
            && normalized_is_same_or_descendant(&cand, &env_norm)
        {
            return true;
        }
    }
    false
}

fn is_canonical_target_denied(path: &Path) -> bool {
    if is_sensitive_or_denied_path(path) {
        return true;
    }
    if let Ok(canon) = std::fs::canonicalize(path)
        && is_sensitive_or_denied_path(&canon)
    {
        return true;
    }
    false
}

fn classify_candidate(raw: &str, export_cue: bool) -> Option<ResolvedCandidate> {
    #[cfg(test)]
    super::m5p2b_jobs::classifying();
    let cleaned = strip_non_root_trailing_seps(raw);
    if !looks_like_host_path(cleaned) || contains_illegal_windows_path_chars(cleaned) {
        return None;
    }

    let path = PathBuf::from(cleaned);
    // Enforce denylist BEFORE touching the filesystem (never probe UNC or sensitive roots).
    if is_sensitive_or_denied_path(&path) {
        return None;
    }
    let path_meta = std::fs::metadata(&path);

    if export_cue {
        if let Ok(ref meta) = path_meta
            && meta.is_dir()
        {
            if is_canonical_target_denied(&path) {
                return None;
            }
            return Some(ResolvedCandidate::OutputDir(path));
        }
        let parent_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .filter(|p| !is_sensitive_or_denied_path(p))
            .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.is_dir()))
            .filter(|p| !is_canonical_target_denied(p));
        if has_allowed_output_ext(&path)
            && let Some(parent) = parent_dir
            && let Some(file_name) = path.file_name().and_then(|s| s.to_str())
            && !file_name.is_empty()
        {
            return Some(ResolvedCandidate::OutputFile {
                dir: parent.to_path_buf(),
                file_name: file_name.to_owned(),
            });
        }
        if path_meta.is_err()
            && parent_dir.is_some()
            && path.file_name().is_some()
        {
            return Some(ResolvedCandidate::OutputDir(path));
        }
    }
    if path_meta.is_ok() && !is_canonical_target_denied(&path) {
        return Some(ResolvedCandidate::ReadOnlyInput(path));
    }
    None
}

fn is_unquoted_hard_stop_char(c: char) -> bool {
    matches!(
        c,
        '\r' | '\n'
            | '\t'
            | '\0'
            | '"'
            | '\''
            | '`'
            | '<'
            | '>'
            | '|'
            | '*'
            | '?'
            | '，'
            | '。'
            | '；'
            | '、'
            | '（'
            | '）'
            | '【'
            | '】'
            | '「'
            | '」'
            | '『'
            | '』'
            | '《'
            | '》'
            | '“'
            | '”'
            | '！'
            | '？'
            | '：'
    )
}

fn trim_trailing_punct_end(s: &str) -> usize {
    let mut end = s.len();
    while end > 0 {
        let ch = s[..end].chars().next_back().unwrap();
        if ch.is_whitespace() || matches!(ch, ',' | ';' | '.' | ')' | ']' | '}' | '!' | '?' | ':') {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    end
}

fn find_unquoted_hard_end(rest: &str, prefix_len: usize) -> usize {
    let mut it = rest[prefix_len..].char_indices();
    while let Some((rel, ch)) = it.next() {
        let abs = prefix_len + rel;
        if is_unquoted_hard_stop_char(ch) {
            return abs;
        }
        // Stop before a subsequent Windows drive or UNC path on the same line.
        let tail = &rest[abs..];
        if looks_like_drive_prefix(tail) || looks_like_unc_or_device_prefix(tail) {
            return abs;
        }
    }
    rest.len()
}

fn resolve_unquoted_span(
    rest: &str,
    export_cue: bool,
) -> Option<(usize, ResolvedCandidate)> {
    let prefix_len = if looks_like_drive_prefix(rest) {
        3
    } else {
        return None;
    };
    let hard_end = find_unquoted_hard_end(rest, prefix_len);
    let full = &rest[..hard_end];
    let end0 = trim_trailing_punct_end(full);
    if end0 < prefix_len {
        return None;
    }

    // 1) Full trimmed span.
    if let Some(res) = classify_candidate(&full[..end0], export_cue) {
        // A prospective new folder must not swallow text following a complete filename.
        if let ResolvedCandidate::OutputDir(path) = &res
            && !path.exists()
        {
            for (cut, _) in full[..end0].rmatch_indices(char::is_whitespace) {
                if cut >= prefix_len && !full[cut..end0].contains(['\\', '/'])
                    && has_allowed_output_ext(std::path::Path::new(&full[..cut]))
                    && let Some(file @ ResolvedCandidate::OutputFile { .. }) =
                        classify_candidate(&full[..cut], export_cue)
                {
                    return Some((cut, file));
                }
            }
        }
        return Some((end0, res));
    }

    // 2) Right-to-left whitespace boundaries (never stripping a tail containing `\`, which would
    // indicate a broken multi-segment path rather than trailing prose).
    for (sp, ch) in full[..end0].char_indices().rev() {
        if sp < prefix_len {
            break;
        }
        if !ch.is_whitespace() {
            continue;
        }
        if full[sp..end0].contains('\\') {
            continue;
        }
        let cand_end = trim_trailing_punct_end(&full[..sp]);
        if cand_end >= prefix_len
            && let Some(res) = classify_candidate(&full[..cand_end], export_cue)
        {
            return Some((cand_end, res));
        }
    }

    // 3) Final-component CJK/non-ASCII boundary shrink (e.g. `把D:\设计部\1里的图片插到A列`
    // without space between the folder name and Chinese prose). Never crosses a path separator
    // and never splits inside an ASCII alphanumeric token (`123` will NOT match `1`).
    let first_sep_or_end = {
        let last_sep = full[..end0].rfind(['\\', '/']).unwrap_or(prefix_len.saturating_sub(1));
        let after_sep = &full[last_sep + 1..end0];
        match after_sep.find(char::is_whitespace) {
            Some(ws) => last_sep + 1 + ws,
            None => end0,
        }
    };
    let last_sep = full[..first_sep_or_end].rfind(['\\', '/']);
    let floor = last_sep.map_or(prefix_len, |p| p + 1);
    if first_sep_or_end > floor {
        let mut steps = 0usize;
        for (cut, ch) in full[floor..first_sep_or_end].char_indices().rev() {
            steps += 1;
            if steps > 48 {
                break;
            }
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.' {
                continue;
            }
            let cand_end = trim_trailing_punct_end(&full[..floor + cut]);
            if cand_end > floor
                && let Some(res) = classify_candidate(&full[..cand_end], export_cue)
            {
                return Some((cand_end, res));
            }
        }
    }

    None
}

fn can_start_unquoted_path(prompt: &str, pos: usize) -> bool {
    let Some(prev) = prompt[..pos].chars().next_back() else {
        return true;
    };
    !(prev.is_ascii_alphanumeric() || matches!(prev, '_' | '/' | '\\' | ':'))
}

/// Scans `prompt` for pasted local Windows drive paths (quoted or unquoted), automatically attaches
/// existing non-sensitive files/folders as read-only sandbox inputs (or updates the session output
/// dir when an explicit export cue precedes the path), and returns the sanitized `wire_prompt`
/// with raw host paths replaced by virtual paths (`/input`, `/files/<name>`, `/output`).
pub(crate) fn ingest_pasted_paths_in_prompt(
    ai: &mut AiState,
    doc_uid: u64,
    prompt: &str,
) -> PastedPathIngest {
    ai.sync_sandbox_mounts_for_doc(doc_uid);
    let mut batch = super::attachment_batch::MountBatch::new(ai);
    let result = prepare(
        &mut batch,
        prompt,
        &std::sync::atomic::AtomicBool::new(false),
    );
    if result.error.is_none() {
        if !result.attached_inputs.is_empty() {
            batch.apply(ai, doc_uid);
        }
        if let Some(dir) = &result.custom_output_dir {
            ai.set_sandbox_output_dir(doc_uid, Some(dir.clone()));
        }
    }
    result
}

pub(super) fn needs_probe(prompt: &str) -> bool {
    prompt
        .char_indices()
        .any(|(i, _)| looks_like_drive_prefix(&prompt[i..]))
}

pub(super) fn prepare(
    batch: &mut super::attachment_batch::MountBatch,
    prompt: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> PastedPathIngest {
    let mut out = String::with_capacity(prompt.len());
    let mut attached_inputs: Vec<(PathBuf, String)> = Vec::new();
    let mut custom_output_dir: Option<PathBuf> = None;
    let mut spans = Vec::new();
    let mut saw_unc = false;

    let mut pos = 0usize;
    while pos < prompt.len() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return PastedPathIngest {
                error: Some("已取消核对路径"),
                ..Default::default()
            };
        }
        let rest = &prompt[pos..];
        let mut matched: Option<(usize, ResolvedCandidate)> = None;

        // Case A: Quoted path (`"..."`, `'...'`, `“...”`) — supports spaces and Explorer Ctrl+Shift+C.
        let quote_spec = if rest.starts_with('"') {
            Some((1usize, '"'))
        } else if rest.starts_with('\'') {
            Some((1usize, '\''))
        } else if rest.starts_with('“') {
            Some(('“'.len_utf8(), '”'))
        } else {
            None
        };
        if let Some((open_len, close_ch)) = quote_spec {
            let after_open = &rest[open_len..];
            let line_end = after_open.find(['\r', '\n']).unwrap_or(after_open.len());
            if let Some(rel_close) = after_open[..line_end].find(close_ch) {
                let inner = &after_open[..rel_close];
                let export_cue = is_preceded_by_export_cue(&prompt[..pos]);
                if let Some(resolved) = classify_candidate(inner, export_cue) {
                    matched = Some((open_len + rel_close + close_ch.len_utf8(), resolved));
                } else if looks_like_drive_prefix(inner.trim()) {
                    // A quoted path is indivisible. Never attach a shorter prefix.
                    pos += open_len + rel_close + close_ch.len_utf8();
                    continue;
                }
            }
        }

        // Case B: Unquoted Windows drive path (UNC paths are never auto-probed).
        if matched.is_none()
            && can_start_unquoted_path(prompt, pos)
            && looks_like_drive_prefix(rest)
        {
            let export_cue = is_preceded_by_export_cue(&prompt[..pos]);
            matched = resolve_unquoted_span(rest, export_cue);
        }

        if let Some((span_len, resolved)) = matched {
            if let ResolvedCandidate::OutputDir(dir) | ResolvedCandidate::OutputFile { dir, .. } = &resolved {
                if custom_output_dir.as_ref().is_some_and(|prior| prior != dir) {
                    return PastedPathIngest {
                        error: Some("一次只能导出到同一目录，请分两次发送或修改输出路径。"),
                        wire_prompt: String::new(),
                        attached_inputs: Vec::new(),
                        custom_output_dir: None,
                    };
                }
                custom_output_dir = Some(dir.clone());
            }
            spans.push((pos, pos + span_len, resolved));
            pos += span_len;
        } else {
            saw_unc |= can_start_unquoted_path(prompt, pos) && looks_like_unc_share(rest);
            pos += rest.chars().next().unwrap().len_utf8();
        }
    }

    // Activate paths only once the complete prompt has been validated.
    let mut indices = std::collections::HashMap::new();
    for (_, _, resolved) in &spans {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return PastedPathIngest {
                error: Some("已取消核对路径"),
                ..Default::default()
            };
        }
        if let ResolvedCandidate::ReadOnlyInput(path) = resolved {
            indices
                .entry(path.clone())
                .or_insert_with(|| batch.add(path.clone()));
        }
    }
    if let Some(message) = batch.issue {
        return PastedPathIngest { error: Some(message), ..Default::default() };
    }
    let specs = batch.specs();
    let mut attached = std::collections::HashSet::new();
    let mut cursor = 0;
    for (start, end, resolved) in spans {
        out.push_str(&prompt[cursor..start]);
        cursor = end;
        match resolved {
            ResolvedCandidate::ReadOnlyInput(path) => {
                let idx = indices[&path];
                let vpath = &specs[idx].virtual_path;
                out.push_str(vpath);
                if attached.insert(idx) {
                    attached_inputs.push((path, vpath.clone()));
                }
            }
            ResolvedCandidate::OutputDir(_) => out.push_str("/output"),
            ResolvedCandidate::OutputFile { file_name, .. } => {
                out.push_str("/output/");
                out.push_str(&file_name);
            }
        }
    }
    out.push_str(&prompt[cursor..]);
    if saw_unc {
        out.push_str("\n\n");
        out.push_str(UNC_NOT_ATTACHED_NOTE);
    }

    PastedPathIngest {
        error: None,
        wire_prompt: out,
        attached_inputs,
        custom_output_dir,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    #[test]
    fn pasted_paths_blocks_unc_and_sensitive_roots_while_allowing_normal_work_dirs() {
        let env = TestEnv::new("pasted-paths-sec");
        let safe_dir = env.path("work_docs");
        let ssh_dir = safe_dir.join(".ssh");
        let aws_dir = safe_dir.join(".aws");
        let gnupg_dir = safe_dir.join(".gnupg");
        let kube_dir = safe_dir.join(".kube");
        let cellan_dir = env.profile().join("CELLAN");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        std::fs::create_dir_all(&aws_dir).unwrap();
        std::fs::create_dir_all(&gnupg_dir).unwrap();
        std::fs::create_dir_all(&kube_dir).unwrap();
        std::fs::create_dir_all(&cellan_dir).unwrap();
        std::fs::write(ssh_dir.join("id_rsa"), "secret").unwrap();
        std::fs::write(cellan_dir.join("ai.ini"), "api_key=x").unwrap();

        let mut ai = AiState::default();

        // 1. UNC paths (quoted and unquoted) must never be auto-mounted or probed.
        let unc_prompt = format!(
            "读取 \\\\192.0.2.1\\share\\x.xlsx 和 \"\\\\evil.example\\drop\" 并导出到 \\\\192.0.2.1\\out"
        );
        let res_unc = ingest_pasted_paths_in_prompt(&mut ai, 1, &unc_prompt);
        assert!(res_unc.attached_inputs.is_empty());
        assert!(res_unc.custom_output_dir.is_none());
        assert_eq!(res_unc.wire_prompt.matches(UNC_NOT_ATTACHED_NOTE).count(), 1);
        assert!(ai.sandbox_mounts.is_empty());
        assert!(ai.sandbox_output_dir.is_none());

        // 2. Sensitive OS/profile/credential/AppData roots & traversal tricks must be rejected.
        let mut denied_cases = vec![
            r"C:\".to_owned(),
            r"D:\".to_owned(),
            r"C:\Users".to_owned(),
            r"C:\Windows".to_owned(),
            r"C:\Windows\System32".to_owned(),
            r"C:\Program Files".to_owned(),
            r"C:\Program Files (x86)".to_owned(),
            env.profile().to_string_lossy().into_owned(),
            cellan_dir.to_string_lossy().into_owned(),
            cellan_dir.join("ai.ini").to_string_lossy().into_owned(),
            ssh_dir.to_string_lossy().into_owned(),
            ssh_dir.join("id_rsa").to_string_lossy().into_owned(),
            aws_dir.to_string_lossy().into_owned(),
            gnupg_dir.to_string_lossy().into_owned(),
            kube_dir.to_string_lossy().into_owned(),
            format!(r"{}\..\.ssh", safe_dir.join("sub").display()),
        ];
        if let Some(up) = std::env::var_os("USERPROFILE") {
            denied_cases.push(PathBuf::from(up).to_string_lossy().into_owned());
        }
        if let Some(ad) = std::env::var_os("APPDATA") {
            denied_cases.push(PathBuf::from(ad).to_string_lossy().into_owned());
        }
        for denied in &denied_cases {
            let prompt = format!("分析 \"{denied}\" 并导出到 \"{denied}\"");
            let res = ingest_pasted_paths_in_prompt(&mut ai, 1, &prompt);
            assert!(
                res.attached_inputs.is_empty() && res.custom_output_dir.is_none(),
                "sensitive path `{denied}` must NOT be auto-mounted or set as /output"
            );
        }
        assert!(ai.sandbox_mounts.is_empty());
        assert!(ai.sandbox_output_dir.is_none());

        // 3. Normal user work directory still attaches cleanly.
        let safe_prompt = format!("分析 \"{}\"", safe_dir.display());
        let res_ok = ingest_pasted_paths_in_prompt(&mut ai, 1, &safe_prompt);
        assert_eq!(res_ok.attached_inputs.len(), 1);
        assert_eq!(res_ok.attached_inputs[0].0, safe_dir);
        assert!(res_ok.wire_prompt.contains("/input"));
        assert!(!res_ok.wire_prompt.contains(UNC_NOT_ATTACHED_NOTE));
    }
}

#[cfg(test)]
mod m5p2a_r;
